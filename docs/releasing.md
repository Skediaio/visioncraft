# Cutting a release

A release is a git tag. The tags follow the convention VisionCraft shares with GameCraft and
Salvo: `vMAJOR.MINOR.PATCH` is a release, `vMAJOR.MINOR.PATCH-<label>.<n>` (for example
`v0.2.0-rc.1`) is a pre-release, and the tag is annotated, with the release title as its
message. Below 1.0 a MINOR bump may break; a PATCH never does.

The pipeline is [`.github/workflows/release.yml`](../.github/workflows/release.yml). It runs when
a `v*` tag is pushed. Creating or pushing a tag and publishing a release are outward actions:
each needs the owner's go.

## The steps

1. **Bump the version** in `[workspace.package] version` of the root `Cargo.toml`. Every crate
   inherits it with `version.workspace = true`; the pipeline fails when a package disagrees.
   `Cargo.lock` carries the version of every package, so run `cargo update -w` and commit both
   files. (The release builds with `--locked`: a stale lock file stops them.)

2. **Commit** as `chore(release): vX.Y.Z`.

3. **Get the commit onto `main`**, through a pull request that passes CI.

4. **Rehearse.** In Actions, run the "release" workflow on `main`, leave `tag` empty and
   `dry_run` on (the default). It verifies that commit, requires a green CI run of it (a pull request run counts in a
   rehearsal) and builds every
   archive and the AppImage under the workspace version. The archives, the AppImage,
   `SHA256SUMS` and the notes are kept as workflow artifacts; nothing is published. Fix and
   repeat until it is green. No tag exists yet at this point, so nothing can be published by
   accident.

5. **Check and tag the commit** on `main`:

   ```
   git fetch origin
   git tag -a vX.Y.Z -m "<title>" <commit on main>
   tools/release/verify-tag.sh vX.Y.Z
   ```

   The message is the release title. Annotated tags only: a lightweight tag has no title, and
   the pipeline rejects it. The script runs the pipeline's checks on the tag; it prints what
   the release will be called.

6. **Push the tag**: `git push origin vX.Y.Z`. That push is the go. The pipeline verifies the
   tag, requires the green CI run of that commit (waiting for it if it is still running), builds, checksums, writes the notes and publishes.

7. **Look at the release page**: the title, the notes, three archives, the AppImage and
   `SHA256SUMS`.

A tag is never moved. A wrong one is deleted together with its release, and cut again under a
new patch version.

## Pre-releases

A pre-release is the same, with `X.Y.Z-rc.1` as the version in `Cargo.toml` and
`vX.Y.Z-rc.1` as the tag. It may be on any branch; a release tag must be reachable from
`origin/main`. GitHub shows it as a pre-release. Its notes cover everything since the previous
release, the same as the notes of the release that follows it: a pre-release tag is never "the
previous release".

## What the pipeline does

| Job | What it does |
|---|---|
| `verify` | `tools/release/verify-tag.sh`: the tag exists and is annotated, is named `v<workspace version>`, and a release tag is on `main`. Fails before anything is built. |
| `gate` | `tools/release/wait-for-ci.sh`: requires a green run of `.github/workflows/ci.yml` (fmt, clippy, tests, the wasm32 check, cargo-deny) for exactly the tagged commit, and does not run it again. A run still queued or running is waited for (polled every minute, at most 90 minutes); a commit with no run after 10 minutes, or with only failed runs, fails the job. Any green run of that commit is enough, even when a re-run is going or failed. Counted: `push` runs on `main`, and in a rehearsal `pull_request` runs too. It runs next to the build jobs; `checksums`, and so `publish`, need it. The `workflow_call` trigger of `ci.yml` is not used by the release. |
| `build-desktop`, `build-web`, `build-source` | The three archives, below. `build-desktop` also packs the AppImage from the binaries it built. |
| `checksums` | `SHA256SUMS` over the three archives and the AppImage. |
| `notes` | `tools/release` (the crate `release`, run as `cargo xtask`): the notes, below. |
| `publish` | `gh release create`, only when every job before it succeeded. |

Every job after `verify` checks out the commit that `verify` verified. The workflow can also be
started by hand (`workflow_dispatch`) with a `tag`: with `dry_run` on it rehearses an existing
tag; with `dry_run` off it builds and publishes again, which is the way to recover when
publishing failed after a correct tag push (GitHub refuses to create a release that exists).

## The archives

Each is `visioncraft-<what>-<version>-<target>.tar.gz` with one top-level directory of the same
name:

- `visioncraft-desktop-<version>-x86_64-unknown-linux-gnu.tar.gz`: `visioncraft` (the desktop
  window) and `visioncraft-cli`, with `LICENSE`, `README.md` and `ATTRIBUTION.md`. Built on the
  CI runner's Ubuntu, so it needs that glibc or newer.
- `visioncraft-web-<version>-wasm32-unknown-unknown.tar.gz`: the Trunk build of
  `apps/visioncraft`, to serve from a directory.
- `visioncraft-source-<version>-any.tar.gz`: `git archive` of the tagged commit, without
  `assets/`.

The AppImage is not an archive; it has its own section below. The asset library is in none of
them, nor in the AppImage (see below).

## The AppImage

A release has one file that runs the window and the CLI without an install:
`visioncraft-<tag>-x86_64.AppImage`, packed in the `build-desktop` job by
`cargo xtask appimage` (the crate `release` in `tools/release`, from the same release binaries
as the desktop archive). It holds the two Linux x86_64 programs, a desktop entry, an icon and
the licence, and nothing of a system: no C library, no Vulkan loader, no graphics driver, no
asset library. So, like the plain window binary, **it needs a Vulkan driver** (on Debian and
Ubuntu `mesa-vulkan-drivers`, or the driver of the GPU), and it runs where the plain binaries
run: on the glibc of the CI runner or newer.

1. Make it executable, once: `chmod +x visioncraft-v0.1.1-x86_64.AppImage`.
2. Double-click it, or run it: the window opens. A project file is an argument,
   `./visioncraft-v0.1.1-x86_64.AppImage garden.visioncraft`; the window's own options
   (`--assets <dir>`, `--control [PORT]`) are passed on unchanged.
3. The command line is behind `--cli`, the first argument; everything after it goes to
   `visioncraft-cli` unchanged:

   ```sh
   ./visioncraft-v0.1.1-x86_64.AppImage --cli --version
   ./visioncraft-v0.1.1-x86_64.AppImage --cli render garden.visioncraft --out garden.png
   ./visioncraft-v0.1.1-x86_64.AppImage --cli mcp
   ```

   A link to the AppImage named `visioncraft-cli` is the command line too, which is how a
   plain `visioncraft-cli` gets onto `PATH`:

   ```sh
   ln -s /path/to/visioncraft-v0.1.1-x86_64.AppImage ~/.local/bin/visioncraft-cli
   visioncraft-cli --version
   ```

   `--cli` is reserved as the first word of the command line.

The file is mounted through FUSE when it starts, which needs the `fusermount` program (the
package `fuse3` on Debian, Ubuntu and Fedora). Where FUSE is missing or not allowed, extract
and run instead:

```sh
./visioncraft-v0.1.1-x86_64.AppImage --appimage-extract-and-run
```

Without the asset library the window starts, with objects and library materials unavailable,
and its notice lists the folders it looked in (the order is under *The asset library* below).
Two easy setups: put `assets/` beside the `.AppImage` file, or at
`~/.local/share/visioncraft/assets`. Otherwise point the window at one with `--assets <dir>`,
set `VISIONCRAFT_ASSETS`, or run it from a folder that has `assets/`.
In an X11 session the window needs xkbcommon's X11 library (`libxkbcommon-x11-0` on Debian and
Ubuntu, `libxkbcommon-x11` on Fedora), which KDE and most X11 desktops install; in a Wayland
session it does not.

Building one by hand needs the release binaries and the packer's programs (`file`,
`desktop-file-validate`, `sha256sum`, and `curl` for the first download):

```sh
cargo build --locked --release -p visioncraft-cli -p visioncraft
cargo xtask appimage --tag vX.Y.Z --out dist
```

The packer (appimagetool 1.9.1) and the runtime it embeds (the type 2 runtime of 20251108) are
downloaded once, checked against the sha256 pinned in `tools/release/src/appimage.rs` and kept
in `$XDG_CACHE_HOME/visioncraft`. `VISIONCRAFT_APPIMAGETOOL` and `VISIONCRAFT_APPIMAGE_RUNTIME`
name copies of the two files instead.

## Release notes

`cargo xtask notes vX.Y.Z` prints what the release will say; run it before pushing the tag. The
notes are:

- the Conventional Commits since the previous release tag, newest first: breaking changes (`!`
  or a `BREAKING CHANGE:` footer), then `feat`, `fix` and `perf`, each as
  `- **scope:** description`; every other commit is folded away under "Other changes";
- the git tags the manifests pin (`Pins`);
- the files of the release (`Files`): the three archives, the AppImage and `SHA256SUMS`, named
  after the version;
- how to get the asset library.

A commit outside the Conventional Commits scheme (`Curved houses: ...`) lands under "Other
changes" with its subject as is, so a feature that should be listed needs a `feat:` subject.
`--previous TAG` overrides where the notes start.

## The asset library

`assets/` is far too large to ship (about 890 MB built) and is rebuilt from its CC0 and CC-BY
sources anyway: build it from a source checkout with `tools/visioncraft-assets` (see "Assets" in
the README). The desktop application takes the directory with `--assets <dir>`, or the folder in
`VISIONCRAFT_ASSETS`. Without either, the window takes the first of these folders that has a
`catalog.json`:

1. `./assets`, the working directory;
2. for an AppImage, `assets` beside the `.AppImage` file (its runtime sets `APPIMAGE`; inside
   the mount the executable is in a read-only squashfs, so nothing goes beside it);
3. `assets` beside the executable;
4. on Linux, `$XDG_DATA_HOME/visioncraft/assets`, or `~/.local/share/visioncraft/assets` when
   `XDG_DATA_HOME` is not set.

When none has one the window runs without the library, and its notice lists the folders it
looked in. The AppImage passes `--assets` on, to the window and to the CLI behind `--cli`; the
CLI looks for the folder with `--assets <dir>`, `VISIONCRAFT_ASSETS` and `./assets` only. The
web build loads it from `assets/` beside the page.

## Pinning a release from another project

The crates are not on crates.io (`publish = false`): depend on them by git, by tag. GameCraft
pins the renderer and the plant generator in the root `Cargo.toml`:

```toml
visioncraft-render = { git = "https://github.com/Skediaio/visioncraft", tag = "v0.1.0" }
visioncraft-flora  = { git = "https://github.com/Skediaio/visioncraft", tag = "v0.1.0" }
```

One tag for both. To move to a newer release, change the tag of both lines: the next cargo
command fetches it and rewrites the entry in `Cargo.lock`, which is committed with the change.
A tag can only be pinned once it is pushed, so VisionCraft releases first and GameCraft follows.
`rev = "<commit>"` pins a commit instead; use it only for a change that is not released yet.
