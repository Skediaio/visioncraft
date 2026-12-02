#!/usr/bin/env bash
# Requires a green CI run (workflow ci.yml) for exactly one commit, and waits for it while it
# is queued or running. The release does not run the gate again: CI already runs on the commit
# when it lands on main, and the tag is pushed with it.
#
# Usage: GH_REPO=owner/name COMMIT=<sha> tools/release/wait-for-ci.sh      needs `gh` and `jq`
#
# Environment:
#   GH_TOKEN         token for `gh` (the workflow's github.token: actions: read)
#   ALLOW_PR=true    a rehearsal also accepts a pull_request run of that commit (default false)
#   WAIT_NO_RUN      seconds to wait for a run to appear at all (default 600)
#   POLL_INTERVAL    seconds between two queries (default 60: keep it, API rate limits)
#   WAIT_MAX         seconds to wait in total (default 5400, the job has its own timeout too)
#
# Runs counted: event push on main, plus pull_request when ALLOW_PR is true. The rule over
# those runs, in order:
# - any run completed with conclusion success: pass (a success is enough, even when a later
#   re-run is still going or failed: the commit was green);
# - else any run still queued or in progress: wait for it;
# - else (all completed, none green): fail, re-run ci for that commit;
# - no run at all: wait WAIT_NO_RUN seconds, then fail.
set -euo pipefail

fail() {
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    echo "::error::$*" >&2
  else
    echo "error: $*" >&2
  fi
  exit 1
}

repo="${GH_REPO:?GH_REPO is not set}"
commit="${COMMIT:?COMMIT is not set}"
allow_pr="${ALLOW_PR:-false}"
wait_no_run="${WAIT_NO_RUN:-600}"
interval="${POLL_INTERVAL:-60}"
wait_max="${WAIT_MAX:-5400}"

start=$SECONDS
while true; do
  runs="$(gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$commit&per_page=100" |
    jq -c --argjson pr "$([ "$allow_pr" = true ] && echo true || echo false)" \
      '[.workflow_runs[] | select((.event == "push" and .head_branch == "main") or ($pr and .event == "pull_request")) | {id, url: .html_url, status, conclusion, event}]')" ||
    fail "could not query the CI runs of $commit in $repo"

  green="$(jq -r '[.[] | select(.status == "completed" and .conclusion == "success")] | first | .url // empty' <<<"$runs")"
  if [ -n "$green" ]; then
    echo "CI is green for $commit: $green"
    exit 0
  fi

  count="$(jq 'length' <<<"$runs")"
  pending="$(jq '[.[] | select(.status != "completed")] | length' <<<"$runs")"
  elapsed=$((SECONDS - start))

  if [ "$count" -eq 0 ]; then
    [ "$elapsed" -lt "$wait_no_run" ] ||
      fail "no ci.yml run found for commit $commit after ${elapsed}s: push that commit to main (or re-run ci) and run the release again"
    echo "No ci.yml run for $commit yet (${elapsed}s), waiting"
  elif [ "$pending" -eq 0 ]; then
    summary="$(jq -r 'map("\(.url) \(.conclusion)") | join(", ")' <<<"$runs")"
    fail "ci.yml did not succeed for commit $commit ($summary): fix it and push to main, or re-run the failed ci run, then release again"
  else
    echo "CI for $commit is still running ($pending of $count runs, ${elapsed}s), waiting"
  fi

  [ "$elapsed" -lt "$wait_max" ] || fail "gave up waiting for ci.yml on commit $commit after ${elapsed}s: re-run the release once CI has finished"
  sleep "$interval"
done
