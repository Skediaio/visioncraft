//! `release`, the release tool of the workspace, run as `cargo xtask` (the alias in
//! `.cargo/config.toml`): `notes` prints the notes of a release (see [`release::notes`]) and
//! `appimage` packs its AppImage (see [`release::appimage`]).

use std::{
    env, fs,
    path::Path,
    process::{self, Command},
};

use release::appimage;
use release::{
    Commit, Pin, manifest_paths, notes, parse_log, pins, previous_tag, workspace_version,
};

const USAGE: &str = "\
usage: cargo xtask <notes|appimage>

  cargo xtask notes [--previous TAG] [REF]
      Prints the notes of REF, a tag or any commit (the default is HEAD), as Markdown: the
      Conventional Commits since the previous release tag, the git tags the workspace pins and
      the files of the release. Run it inside a checkout of the repository.

  cargo xtask appimage --tag <tag> --out <dir> [--target <triple>]
      Packs the release binaries into <dir>/visioncraft-<tag>-x86_64.AppImage: one file that
      runs the window and the CLI on a Linux desktop (docs/releasing.md, The AppImage).

Exit codes: 0 success, 1 failure, 2 a wrong command line.";

const NOTES_USAGE: &str = "\
usage: cargo xtask notes [--previous TAG] [REF]

Prints the notes of REF, a tag or any commit (the default is HEAD), as Markdown: the
Conventional Commits since the previous release tag, the git tags the workspace pins and the
files of the release. Run it inside a checkout of the repository.

  --previous TAG   The tag the notes start after. By default the highest release tag
                   reachable from REF; a pre-release tag is not one, so its notes cover the
                   whole cycle since the release before it.";

fn main() {
    process::exit(run(env::args().skip(1)));
}

/// The command line, without the program's name: the exit code (0 success, 1 failure, 2 a wrong
/// command line).
fn run<I: IntoIterator<Item = String>>(args: I) -> i32 {
    let mut args = args.into_iter();
    let command = args.next();
    let rest = args;
    let result = match command.as_deref() {
        Some("notes") => notes_command(rest),
        Some("appimage") => appimage::main(rest),
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return 0;
        }
        Some(other) => {
            eprintln!("{USAGE}");
            if other.starts_with('-') {
                eprintln!(
                    "\n`{other}` is an option of a command, as in `cargo xtask notes {other} ...`"
                );
            } else {
                eprintln!("\nunknown command `{other}`");
            }
            return 2;
        }
        None => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("release: {error}");
            1
        }
    }
}

/// `notes [--previous TAG] [REF]`: the notes of REF (see [`notes`]), printed.
fn notes_command<I: IntoIterator<Item = String>>(args: I) -> Result<(), String> {
    let mut previous = None;
    let mut reference = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{NOTES_USAGE}");
                return Ok(());
            }
            "--previous" => {
                previous = Some(
                    args.next()
                        .ok_or_else(|| format!("`--previous` needs a tag\n\n{NOTES_USAGE}"))?,
                );
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown option {option}\n\n{NOTES_USAGE}"));
            }
            other => reference = Some(other.to_owned()),
        }
    }

    let root = git(&["rev-parse", "--show-toplevel"])?;
    env::set_current_dir(root.trim())
        .map_err(|error| format!("cannot enter the checkout: {error}"))?;

    let reference = reference.unwrap_or_else(|| "HEAD".to_owned());
    let commit = git(&["rev-parse", "--verify", &format!("{reference}^{{commit}}")])?;
    let commit = commit.trim();
    // REF is the tag being released when a tag of that name exists: it is not its own predecessor.
    let is_tag = git(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/tags/{reference}"),
    ])
    .is_ok();
    let tags = git(&["tag", "--merged", commit, "--list", "v*"])?;
    let previous = match previous {
        Some(previous) => Some(previous),
        None => previous_tag(tags.lines(), if is_tag { reference.as_str() } else { "" }),
    };
    let range = previous.as_deref().map_or_else(
        || commit.to_owned(),
        |previous| format!("{previous}..{commit}"),
    );

    let log = git(&["log", "--no-merges", "--format=%s%x1f%b%x1e", &range])?;
    let commits: Vec<Commit> = parse_log(&log);
    let manifests = manifest_paths(Path::new("."));
    let found: Vec<Pin> = pins(
        manifests
            .iter()
            .filter_map(|path| fs::read_to_string(path).ok()),
    );
    // The files of a release are named after the version: the tag's when REF is a tag (a release
    // tag is `v` and the workspace version), else the workspace's, in the root manifest.
    let version = is_tag
        .then_some(reference.as_str())
        .and_then(|tag| tag.strip_prefix('v'))
        .map(str::to_owned)
        .or_else(|| {
            fs::read_to_string("Cargo.toml")
                .ok()
                .and_then(|manifest| workspace_version(&manifest).map(str::to_owned))
        })
        .ok_or_else(|| {
            "cannot read the version in [workspace.package] of Cargo.toml, which names the \
             files of the release"
                .to_owned()
        })?;
    print!("{}", notes(&commits, previous.as_deref(), &found, &version));
    Ok(())
}

/// Runs git here and returns what it printed; its complaint when it fails.
fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|error| format!("cannot start git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
