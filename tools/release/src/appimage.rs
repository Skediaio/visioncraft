//! `cargo xtask appimage --tag <tag> --out <dir> [--target <triple>]`: the AppImage of a release,
//! one file that runs the window and the CLI on a Linux desktop (docs/releasing.md, *The
//! AppImage*).
//!
//! The AppDir is built here, from the release binaries of the workspace. The packer (appimagetool)
//! and the runtime it embeds are downloaded from their releases once, checked against the
//! sha256 pinned here and run: the release workflow and a local run pack the same way. The design
//! is GameCraft's (its `xtask/src/appimage.rs`), as it is proven.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::icon;

/// The usage, as the error of a missing or unknown argument prints it.
const USAGE: &str = "\
usage: cargo xtask appimage --tag <tag> --out <dir> [--target <triple>]
  --tag <tag>        the release tag, as in the workflow: v0.1.1; it names the file
  --out <dir>        the folder for visioncraft-<tag>-x86_64.AppImage, dist/ in the workflow
  --target <triple>  where `cargo build --target <triple>` put the release binaries, as in the
                      workflow: x86_64-unknown-linux-gnu. Without it they are looked for in
                      <target>/release, where a build for the host puts them

Needs the release binaries of this workspace
(`cargo build --locked --release -p visioncraft-cli -p visioncraft`), `file`,
`desktop-file-validate` and `sha256sum`; `curl` for the first download. The downloads are kept
in `$XDG_CACHE_HOME/visioncraft`; VISIONCRAFT_APPIMAGETOOL and VISIONCRAFT_APPIMAGE_RUNTIME
name copies of the two files instead.";

/// The architecture of the AppImage: the label of the file, the machine of the binaries and of
/// the pinned packer and runtime.
const ARCH: &str = "x86_64";

/// The packer, appimagetool 1.9.1 for x86_64 (AppImage/appimagetool, MIT). It is an AppImage
/// itself, with its own squashfs tools; `file` and `desktop-file-validate` it runs on the system.
const TOOL: Pinned = Pinned {
    file: "appimagetool-1.9.1-x86_64.AppImage",
    url: "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage",
    sha256: "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0",
    env: "VISIONCRAFT_APPIMAGETOOL",
};

/// The runtime the AppImage starts with, the type 2 runtime of release 20251108
/// (AppImage/type2-runtime, MIT). appimagetool would fetch the moving `continuous` build of it
/// and check nothing: this one is pinned, and given to the tool with `--runtime-file`.
const RUNTIME: Pinned = Pinned {
    file: "type2-runtime-20251108-x86_64",
    url: "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64",
    sha256: "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d",
    env: "VISIONCRAFT_APPIMAGE_RUNTIME",
};

/// What appimagetool runs on the system (`file`, `desktop-file-validate`) and this command reads
/// a hash with (`sha256sum`), with the package that holds each on Debian, Ubuntu and Fedora.
const PROGRAMS: [(&str, &str); 3] = [
    ("file", "file"),
    ("desktop-file-validate", "desktop-file-utils"),
    ("sha256sum", "coreutils"),
];

/// `AppRun`, the entry point of the AppImage: `--cli` as the first argument runs the command
/// line beside the window, and so does a link to the AppImage named `visioncraft-cli` (the
/// runtime passes the name it was called by as `ARGV0`); anything else runs the window
/// (docs/releasing.md, *The AppImage*).
const APPRUN: &str = "\
#!/bin/sh
# AppRun of the VisionCraft AppImage: the window and the command line in one file.
#   ./visioncraft-<tag>-x86_64.AppImage [PROJECT]          the window, a project file
#   ./visioncraft-<tag>-x86_64.AppImage --cli COMMAND ...  the command line (visioncraft-cli --help)
# A link to the AppImage named visioncraft-cli runs the command line too.
here=\"${APPDIR:-$(dirname \"$0\")}\"
if [ \"${1-}\" = --cli ]; then
  shift
  exec \"$here/usr/bin/visioncraft-cli\" \"$@\"
fi
case \"${ARGV0-$0}\" in
  visioncraft-cli | */visioncraft-cli) exec \"$here/usr/bin/visioncraft-cli\" \"$@\" ;;
esac
exec \"$here/usr/bin/visioncraft\" \"$@\"
";

/// The desktop entry at the root of the AppDir: what a desktop environment shows and runs. The
/// window opens the project file it is given.
const DESKTOP_FILE: &str = "\
[Desktop Entry]
Type=Application
Name=VisionCraft
Comment=Draw and walk through houses and gardens in 3D
Exec=visioncraft %F
Icon=visioncraft
Terminal=false
Categories=Graphics;3DGraphics;
";

/// The command line of `appimage`: `--tag <tag> --out <dir> [--target <triple>]`.
pub fn main<I: IntoIterator<Item = String>>(args: I) -> Result<(), String> {
    let mut tag = None;
    let mut out = None;
    let mut triple = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--tag" => tag = Some(argument(&mut args, "--tag")?),
            "--out" => out = Some(argument(&mut args, "--out")?),
            "--target" => triple = Some(argument(&mut args, "--target")?),
            other if other.starts_with('-') => {
                return Err(format!("{USAGE}\nunknown option `{other}`"));
            }
            other => {
                return Err(format!(
                    "{USAGE}\n`{other}` is neither `--tag` nor `--out`; the tag is given as `--tag {other}`"
                ));
            }
        }
    }
    let tag = tag.ok_or_else(|| format!("{USAGE}\nthe tag is missing, as in `--tag v0.1.1`"))?;
    let out =
        out.ok_or_else(|| format!("{USAGE}\nthe output folder is missing, as in `--out dist`"))?;
    run(&tag, triple.as_deref(), &out)
}

/// The value of the flag just read; the error names the flag.
fn argument(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("{USAGE}\n`{flag}` needs a value"))
}

/// Packs the release binaries of this workspace into `out/visioncraft-<tag>-x86_64.AppImage`.
/// The binaries are looked for under cargo's target folder, in `release/` or, for a `--target`,
/// in `<triple>/release/`.
pub fn run(tag: &str, triple: Option<&str>, out: &str) -> Result<(), String> {
    check_tag(tag)?;
    if let Some(triple) = triple.filter(|triple| !is_name(triple)) {
        return Err(format!(
            "`--target {triple}` is not a target: give the triple `cargo build --target` was \
                 given, as in `--target x86_64-unknown-linux-gnu` (letters, digits, `.`, `-` and \
                 `_`, starting with a letter or a digit)."
        ));
    }
    if std::env::consts::OS != "linux" {
        return Err(
            "The AppImage is a Linux format, and the pinned packer and runtime are x86_64 Linux \
             programs: run `cargo xtask appimage` on Linux."
                .to_owned(),
        );
    }
    for (program, package) in PROGRAMS {
        need(program, package)?;
    }
    let target = target_dir()?;
    let binaries = binaries(&release_dir(&target, triple))?;
    let scratch = Scratch::new(&target)?;
    let appdir = scratch.path().join("visioncraft.AppDir");
    write_appdir(&appdir, &binaries)?;
    let out = absolute(Path::new(out))?;
    create_dir_all(&out)?;
    let output = out.join(file_name(tag));
    // The image of an earlier run is not packed over: the new one is this run's alone.
    if output.is_file() {
        fs::remove_file(&output).map_err(|error| {
            format!(
                "Could not remove the `{}` of an earlier run: {error}.",
                output.display()
            )
        })?;
    }
    let tool = TOOL.file()?;
    let runtime = RUNTIME.file()?;
    println!("appimage: {} into {}", appdir.display(), output.display());
    let mut command = pack_command(&tool, &runtime, &appdir, &output, tag);
    let status = command
        .status()
        .map_err(|error| format!("Could not start `{}`: {error}.", tool.display()))?;
    if !status.success() {
        return Err(format!(
            "appimagetool failed ({status}); the AppDir it was given is in `{}`.",
            scratch.path().display()
        ));
    }
    let bytes = fs::metadata(&output)
        .map_err(|error| {
            format!(
                "appimagetool ended well, but `{}` is not there to read: {error}.",
                output.display()
            )
        })?
        .len();
    println!(
        "appimage: wrote {} ({} MB)",
        output.display(),
        megabytes(bytes)
    );
    fs::remove_dir_all(scratch.path()).map_err(|error| {
        format!(
            "The AppImage is written, but the AppDir `{}` could not be removed: {error}.",
            scratch.path().display()
        )
    })?;
    Ok(())
}

/// Whether `value` can be part of a file name this command writes: one to sixty-four letters,
/// digits, `.`, `-` or `_`, starting with a letter or a digit.
fn is_name(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// The tag names the file, so it is kept to what a file name holds ([`is_name`]).
fn check_tag(tag: &str) -> Result<(), String> {
    if is_name(tag) {
        Ok(())
    } else {
        Err(format!(
            "`--tag {tag}` is not a name for the AppImage: give the release tag, as in `--tag \
             v0.1.1` (letters, digits, `.`, `-` and `_`, starting with a letter or a digit)."
        ))
    }
}

/// The file: `visioncraft-<tag>-x86_64.AppImage`, lowercase as the machine names are.
fn file_name(tag: &str) -> String {
    format!("visioncraft-{tag}-{ARCH}.AppImage")
}

/// Where `cargo build --release [--target <triple>]` put the binaries, under cargo's target
/// folder.
fn release_dir(target: &Path, triple: Option<&str>) -> PathBuf {
    match triple {
        Some(triple) => target.join(triple).join("release"),
        None => target.join("release"),
    }
}

/// Where cargo puts what it builds, as `cargo metadata` says: `target/` unless `CARGO_TARGET_DIR`
/// or the configuration says otherwise.
fn target_dir() -> Result<PathBuf, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let out = Command::new(&cargo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|error| format!("Could not start `{cargo} metadata`: {error}."))?;
    if !out.status.success() {
        return Err(format!(
            "`{cargo} metadata` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_target_directory(&String::from_utf8_lossy(&out.stdout))
}

/// The `target_directory` of the JSON `cargo metadata` prints.
fn parse_target_directory(metadata: &str) -> Result<PathBuf, String> {
    let json: serde_json::Value = serde_json::from_str(metadata)
        .map_err(|error| format!("`cargo metadata` did not print valid JSON: {error}."))?;
    let dir = json
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "`cargo metadata` printed no target_directory.".to_owned())?;
    Ok(PathBuf::from(dir))
}

/// The release binaries, `visioncraft` and `visioncraft-cli`, in the release folder.
fn binaries(release: &Path) -> Result<[PathBuf; 2], String> {
    let paths = [release.join("visioncraft"), release.join("visioncraft-cli")];
    for path in &paths {
        if !path.is_file() {
            return Err(format!(
                "`{}` is not there. Build the release binaries first, with `cargo build --locked \
                 --release -p visioncraft-cli -p visioncraft` in this workspace (and say \
                 `--target <triple>` here when the build was given it too).",
                path.display()
            ));
        }
        check_x86_64_elf(path)?;
    }
    Ok(paths)
}

/// Whether `path` starts as a 64-bit little-endian ELF program for x86_64: the file says so, as
/// the label of the AppImage and the pinned runtime do.
fn check_x86_64_elf(path: &Path) -> Result<(), String> {
    let not = || {
        format!(
            "`{}` does not start as an x86_64 ELF program. The AppImage holds the Linux x86_64 \
             release binaries: build them with `cargo build --locked --release -p \
             visioncraft-cli -p visioncraft` in this workspace.",
            path.display()
        )
    };
    let mut file = File::open(path)
        .map_err(|error| format!("Could not read `{}`: {error}.", path.display()))?;
    let mut header = [0u8; 20];
    if file.read_exact(&mut header).is_err() {
        return Err(not());
    }
    let is = header.starts_with(&[0x7f, b'E', b'L', b'F'])
        && header.get(4) == Some(&2)
        && header.get(5) == Some(&1)
        && header.get(18) == Some(&0x3e)
        && header.get(19) == Some(&0);
    if is { Ok(()) } else { Err(not()) }
}

/// Builds the AppDir in `dir`: the window and the CLI in `usr/bin`, `AppRun`, the desktop file,
/// the icon with its `.DirIcon` link, the licence of the window and of the runtime, and the readme
/// and the attribution of the workspace.
fn write_appdir(dir: &Path, binaries: &[PathBuf; 2]) -> Result<(), String> {
    let [window, cli] = binaries;
    let bin = dir.join("usr").join("bin");
    create_dir_all(&bin)?;
    copy_binary(window, &bin.join("visioncraft"))?;
    copy_binary(cli, &bin.join("visioncraft-cli"))?;
    write_file(&dir.join("AppRun"), APPRUN)?;
    executable(&dir.join("AppRun"))?;
    write_file(&dir.join("visioncraft.desktop"), DESKTOP_FILE)?;
    write_file(&dir.join("visioncraft.png"), icon::icon()?)?;
    link(&dir.join(".DirIcon"), "visioncraft.png")?;
    let share = dir.join("usr").join("share");
    let licences = share.join("licenses");
    create_dir_all(&licences.join("visioncraft"))?;
    create_dir_all(&licences.join("type2-runtime"))?;
    write_file(
        &licences.join("visioncraft").join("LICENSE"),
        include_str!("../../../LICENSE"),
    )?;
    write_file(
        &licences.join("type2-runtime").join("LICENSE"),
        include_str!("../licenses/type2-runtime.LICENSE"),
    )?;
    // What the desktop archive ships beside the binaries.
    let docs = share.join("doc").join("visioncraft");
    create_dir_all(&docs)?;
    write_file(&docs.join("README.md"), include_str!("../../../README.md"))?;
    write_file(
        &docs.join("ATTRIBUTION.md"),
        include_str!("../../../ATTRIBUTION.md"),
    )?;
    Ok(())
}

/// The command that runs appimagetool on the AppDir.
fn pack_command(tool: &Path, runtime: &Path, appdir: &Path, output: &Path, tag: &str) -> Command {
    let mut command = Command::new(tool);
    command
        // The tool is an AppImage: this runs it from a temporary extraction, where FUSE is
        // missing too (a container, a build server).
        .arg("--appimage-extract-and-run")
        // There is no AppStream metadata; the tool would only warn.
        .arg("--no-appstream")
        // An AppImage keeps no extended attributes: the labels and access lists of the build
        // machine's filesystem (SELinux, POSIX ACLs) are not the application's.
        .arg("--mksquashfs-opt")
        .arg("-no-xattrs")
        // The pinned runtime, not the one the tool would fetch.
        .arg("--runtime-file")
        .arg(runtime)
        .arg(appdir)
        .arg(output)
        // The tool reads the architecture from the shared libraries of an AppDir, and this one
        // bundles none: it is told.
        .env("ARCH", ARCH)
        // Written into the desktop file as X-AppImage-Version.
        .env("VERSION", tag);
    command
}

/// A pinned download: a release asset, its sha256, and the name it is kept under between runs.
struct Pinned {
    /// Its file name in the cache.
    file: &'static str,
    /// The release asset.
    url: &'static str,
    /// Its sha256: a file that has another one is not used.
    sha256: &'static str,
    /// The environment variable that names a copy of the file instead of the cached download.
    env: &'static str,
}

impl Pinned {
    /// The file: the copy the environment variable names, else the cached download, fetched the
    /// first time. Either has the pinned sha256 when it is returned.
    fn file(&self) -> Result<PathBuf, String> {
        let path = match std::env::var_os(self.env) {
            Some(path) => {
                let path = PathBuf::from(path);
                self.check(&path)?;
                path
            }
            None => {
                let path = cache()?.join(self.file);
                if path.is_file() {
                    self.check(&path).map_err(|error| {
                        format!(
                            "{error}\nDelete `{}` and run again to download it anew.",
                            path.display()
                        )
                    })?;
                } else {
                    self.download(&path)?;
                }
                path
            }
        };
        executable(&path)?;
        Ok(path)
    }

    /// Downloads the asset into `path` with curl, kept only when it has the pinned sha256.
    fn download(&self, path: &Path) -> Result<(), String> {
        need("curl", "curl")?;
        if let Some(dir) = path.parent() {
            create_dir_all(dir)?;
        }
        let partial = path.with_extension("partial");
        println!("appimage: downloading {}", self.url);
        let status = Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--retry",
                "3",
                "--output",
            ])
            .arg(&partial)
            .arg(self.url)
            .status()
            .map_err(|error| format!("Could not start `curl`: {error}."))?;
        if !status.success() {
            let _ = fs::remove_file(&partial);
            return Err(format!(
                "`curl` could not download {} ({status}). Download it yourself and point {} at \
                 the file.",
                self.url, self.env
            ));
        }
        if let Err(error) = self.check(&partial) {
            let _ = fs::remove_file(&partial);
            return Err(format!(
                "{error}\nThe download was deleted. Check the pin in tools/release/src/appimage.rs, \
                 or download the file yourself and point {} at it.",
                self.env
            ));
        }
        fs::rename(&partial, path).map_err(|error| {
            format!(
                "Could not move `{}` to `{}`: {error}.",
                partial.display(),
                path.display()
            )
        })
    }

    /// Whether `path` has the pinned sha256.
    fn check(&self, path: &Path) -> Result<(), String> {
        let found = sha256(path)?;
        if found == self.sha256 {
            Ok(())
        } else {
            Err(format!(
                "`{}` has sha256 {found}, not the pinned {} of {} ({}). The download is corrupt, \
                 or the file is another program: it was not used.",
                path.display(),
                self.sha256,
                self.file,
                self.url
            ))
        }
    }
}

/// The folder the downloads are kept in: `$XDG_CACHE_HOME/visioncraft`, else
/// `$HOME/.cache/visioncraft`.
fn cache() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        });
    match base {
        Some(base) => Ok(base.join("visioncraft")),
        None => Err(format!(
            "Neither XDG_CACHE_HOME nor HOME is set, so there is no folder for the downloads. \
             Download {} and {} yourself and point {} and {} at them.",
            TOOL.url, RUNTIME.url, TOOL.env, RUNTIME.env
        )),
    }
}

/// The sha256 of `path`, read from `sha256sum`.
fn sha256(path: &Path) -> Result<String, String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|error| format!("Could not start `sha256sum`: {error}."))?;
    if !out.status.success() {
        return Err(format!(
            "`sha256sum {}` failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_sha256sum(&String::from_utf8_lossy(&out.stdout))
}

/// The hash in the one line `sha256sum` prints for a file: `<64 hex digits>  <file>`.
fn parse_sha256sum(line: &str) -> Result<String, String> {
    let first = line.split_whitespace().next().unwrap_or("");
    if first.len() == 64 && first.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(first.to_ascii_lowercase())
    } else {
        Err(format!(
            "`sha256sum` did not print a hash first, but: {}",
            line.trim()
        ))
    }
}

/// Whether `program` is on `PATH`; the error names the package that holds it.
fn need(program: &str, package: &str) -> Result<(), String> {
    find_program(program).map(|_| ()).ok_or_else(|| {
        format!(
            "`{program}` is not on PATH. Install it (`sudo apt install {package}` on Debian and \
             Ubuntu, `sudo dnf install {package}` on Fedora), or put it on PATH."
        )
    })
}

/// Where a program is on `PATH`; `None` when it is not there.
fn find_program(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|file| is_executable(file))
}

/// Whether `path` is a file that can be run.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The folder the AppDir is built in: `<target>/appimage`, emptied at the start of a run and at
/// the end of a successful one. A failed run leaves it, to be looked at.
struct Scratch(PathBuf);

impl Scratch {
    /// The folder, new and empty, whatever an earlier run left.
    fn new(target: &Path) -> Result<Self, String> {
        let dir = target.join("appimage");
        match fs::remove_dir_all(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "Could not remove what an earlier run left in `{}`: {error}.",
                    dir.display()
                ));
            }
            _ => {}
        }
        create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

/// `path` made absolute: the packer runs from an extraction of its own, and a relative AppDir or
/// output would then be looked for in the wrong place.
fn absolute(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("Could not read the current directory: {error}."))?;
    Ok(cwd.join(path))
}

/// `bytes` in megabytes with two decimals.
fn megabytes(bytes: u64) -> String {
    format!("{}.{:02}", bytes / 1_000_000, (bytes % 1_000_000) / 10_000)
}

/// The mode of a program in an AppImage, of a folder and of a file: fixed, so that the image
/// does not depend on the umask or the access lists of the machine it is built on.
const PROGRAM_MODE: u32 = 0o755;
const FOLDER_MODE: u32 = 0o755;
const FILE_MODE: u32 = 0o644;

/// Creates `dir` and the parents it needs, each with [`FOLDER_MODE`]. Folders that are there
/// already (the build folder, its parents) are left as they are.
fn create_dir_all(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        create_dir_all(parent)?;
    }
    match fs::create_dir(dir) {
        Ok(()) => set_mode(dir, FOLDER_MODE),
        // Made in the meantime, or there as a file: a folder now is good, a file is not.
        Err(_) if dir.is_dir() => set_mode(dir, FOLDER_MODE),
        Err(error) => Err(format!("Could not create `{}`: {error}.", dir.display())),
    }
}

/// Writes `bytes` to `path`, a read-only file ([`FILE_MODE`]).
fn write_file(path: &Path, bytes: impl AsRef<[u8]>) -> Result<(), String> {
    fs::write(path, bytes)
        .map_err(|error| format!("Could not write `{}`: {error}.", path.display()))?;
    set_mode(path, FILE_MODE)
}

/// Copies a release binary into the AppDir, executable by everyone.
fn copy_binary(from: &Path, to: &Path) -> Result<(), String> {
    fs::copy(from, to).map_err(|error| {
        format!(
            "Could not copy `{}` to `{}`: {error}.",
            from.display(),
            to.display()
        )
    })?;
    set_mode(to, PROGRAM_MODE)
}

/// Sets the permission bits of `path` to `mode`.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
        format!(
            "Could not set the permissions of `{}` to {mode:o}: {error}.",
            path.display()
        )
    })
}

/// Nothing to set: not a Unix system, and the AppImage is not built on one.
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), String> {
    Ok(())
}

/// Marks `path` a program for everyone ([`PROGRAM_MODE`]).
fn executable(path: &Path) -> Result<(), String> {
    set_mode(path, PROGRAM_MODE)
}

/// Makes `link` a symbolic link to `target`, a name beside it.
#[cfg(unix)]
fn link(link: &Path, target: &str) -> Result<(), String> {
    std::os::unix::fs::symlink(target, link).map_err(|error| {
        format!(
            "Could not link `{}` to `{target}`: {error}.",
            link.display()
        )
    })
}

/// No symbolic links: not a Unix system, and the AppImage is not built on one.
#[cfg(not(unix))]
fn link(_link: &Path, _target: &str) -> Result<(), String> {
    Err("A .DirIcon link needs a Unix system.".to_owned())
}

#[cfg(test)]
mod tests;
