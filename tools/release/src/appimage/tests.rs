//! The AppImage without packing one: the AppDir as it is written, the command line, and what is
//! checked before anything is read or downloaded. Packing itself needs the release binaries and
//! the pinned downloads; the release workflow does it (docs/releasing.md, *The AppImage*).

use super::*;
use std::os::unix::fs::PermissionsExt;

/// The command line of `appimage`, as the binary gets it.
fn cli(args: &[&str]) -> Result<(), String> {
    main(args.iter().map(|arg| (*arg).to_owned()))
}

/// A folder of its own under the temporary folder, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("release-appimage-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create a test folder");
        Temp(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A file that starts as an ELF executable of a machine (`0x3e` is x86_64).
fn elf(path: &Path, machine: u8, bytes: &[u8]) -> PathBuf {
    let mut header = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    header.extend_from_slice(&[2, 0, machine, 0]);
    header.extend_from_slice(bytes);
    fs::write(path, header).expect("write a test binary");
    path.to_path_buf()
}

/// The permission bits of `path`.
fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("the path is there")
        .permissions()
        .mode()
        & 0o777
}

/// Two x86_64 "release binaries" in `dir`, where a release build would have put them.
fn release_binaries(dir: &Path) -> [PathBuf; 2] {
    fs::create_dir_all(dir).expect("create the release folder");
    [
        elf(&dir.join("visioncraft"), 0x3e, b"window"),
        elf(&dir.join("visioncraft-cli"), 0x3e, b"cli"),
    ]
}

#[test]
fn a_tag_names_the_file_and_a_strange_one_is_refused() {
    for tag in ["v0.1.1", "v0.1.1-rc.1", "v0.1.1_showcase.8", "1.2.3"] {
        check_tag(tag).unwrap_or_else(|error| panic!("{tag} was refused: {error}"));
    }
    assert_eq!(file_name("v0.1.1"), "visioncraft-v0.1.1-x86_64.AppImage");
    for tag in ["", "-v0.1.1", ".v0.1.1", "v0.1.1/x", "v0 1", "v0.1.1\n"] {
        let err = check_tag(tag).expect_err("the tag was taken");
        assert!(
            err.contains(tag.trim()),
            "the error does not name the tag: {err}"
        );
    }
    assert!(
        check_tag(&"v".repeat(65)).is_err(),
        "a tag of 65 characters was taken"
    );
}

#[test]
fn the_binaries_are_looked_for_where_cargo_put_them() {
    let target = Path::new("/build/target");
    assert_eq!(
        release_dir(target, None),
        PathBuf::from("/build/target/release")
    );
    assert_eq!(
        release_dir(target, Some("x86_64-unknown-linux-gnu")),
        PathBuf::from("/build/target/x86_64-unknown-linux-gnu/release")
    );
}

#[test]
fn the_target_folder_is_read_from_cargo_metadata() {
    let metadata = r#"{"packages":[],"workspace_root":"/w","target_directory":"/w/target"}"#;
    assert_eq!(
        parse_target_directory(metadata).unwrap(),
        PathBuf::from("/w/target")
    );
    assert_eq!(
        parse_target_directory(r#"{"target_directory":"a/b"}"#).unwrap(),
        PathBuf::from("a/b")
    );
    for text in [r#"{"workspace_root":"/w"}"#, "not json", ""] {
        assert!(parse_target_directory(text).is_err(), "`{text}` was taken");
    }
}

#[test]
fn the_elf_header_tells_the_architecture() {
    let temp = Temp::new("elf");
    let x86_64 = elf(&temp.path().join("x86_64"), 0x3e, b"window");
    let aarch64 = elf(&temp.path().join("aarch64"), 0xb7, b"window");
    let script = temp.path().join("script");
    fs::write(&script, b"#!/bin/sh\n").unwrap();
    let short = temp.path().join("short");
    fs::write(&short, b"\x7fELF").unwrap();
    let missing = temp.path().join("missing");
    check_x86_64_elf(&x86_64).unwrap();
    for path in [aarch64, script, short, missing] {
        let err = check_x86_64_elf(&path).expect_err("the file was taken");
        assert!(
            err.contains(path.to_str().unwrap()),
            "the error does not name the file: {err}"
        );
    }
}

#[test]
fn the_appdir_holds_the_window_the_cli_the_launcher_the_desktop_file_the_icon_and_the_licences() {
    let temp = Temp::new("appdir");
    let binaries = release_binaries(&temp.path().join("release"));
    let [window, cli] = &binaries;
    let appdir = temp.path().join("visioncraft.AppDir");
    write_appdir(&appdir, &binaries).unwrap();

    assert_eq!(
        fs::read(appdir.join("usr/bin/visioncraft")).unwrap(),
        fs::read(window).unwrap()
    );
    assert_eq!(
        fs::read(appdir.join("usr/bin/visioncraft-cli")).unwrap(),
        fs::read(cli).unwrap()
    );
    for program in ["usr/bin/visioncraft", "usr/bin/visioncraft-cli", "AppRun"] {
        assert_eq!(
            mode(&appdir.join(program)),
            0o755,
            "{program} is not a program for everyone"
        );
    }
    // Whatever the build machine's umask: a file of an AppImage is read-only, a folder of it is
    // not writable by group or others.
    for file in [
        "visioncraft.desktop",
        "visioncraft.png",
        "usr/share/licenses/visioncraft/LICENSE",
        "usr/share/licenses/type2-runtime/LICENSE",
        "usr/share/doc/visioncraft/README.md",
        "usr/share/doc/visioncraft/ATTRIBUTION.md",
    ] {
        assert_eq!(mode(&appdir.join(file)), 0o644, "{file} is writable");
    }
    for folder in [
        "usr",
        "usr/bin",
        "usr/share",
        "usr/share/licenses",
        "usr/share/licenses/visioncraft",
        "usr/share/licenses/type2-runtime",
        "usr/share/doc",
        "usr/share/doc/visioncraft",
    ] {
        assert_eq!(mode(&appdir.join(folder)), 0o755, "{folder} is writable");
    }

    let run = fs::read_to_string(appdir.join("AppRun")).unwrap();
    assert!(
        run.starts_with("#!/bin/sh\n"),
        "AppRun is not a shell script: {run}"
    );
    assert!(run.contains("\"$here/usr/bin/visioncraft-cli\""), "{run}");
    assert!(run.contains("\"$here/usr/bin/visioncraft\""), "{run}");

    let desktop = fs::read_to_string(appdir.join("visioncraft.desktop")).unwrap();
    for line in [
        "[Desktop Entry]",
        "Type=Application",
        "Name=VisionCraft",
        "Exec=visioncraft %F",
        "Icon=visioncraft",
        "Terminal=false",
        "Categories=Graphics;3DGraphics;",
    ] {
        assert!(
            desktop.lines().any(|l| l == line),
            "the desktop file has no `{line}`:\n{desktop}"
        );
    }
    assert_eq!(
        fs::read_link(appdir.join(".DirIcon")).unwrap(),
        Path::new("visioncraft.png")
    );

    let icon = fs::read(appdir.join("visioncraft.png")).unwrap();
    assert_eq!(&icon[..8], b"\x89PNG\r\n\x1a\n", "the icon is not a PNG");
    let width = u32::from_be_bytes(icon[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(icon[20..24].try_into().unwrap());
    assert_eq!(
        (width, height),
        (256, 256),
        "the icon is {width} x {height}"
    );

    let licences = appdir.join("usr/share/licenses");
    assert!(
        fs::read_to_string(licences.join("visioncraft/LICENSE"))
            .unwrap()
            .starts_with("MIT License")
    );
    assert!(
        fs::read_to_string(licences.join("type2-runtime/LICENSE"))
            .unwrap()
            .contains("Copyright (c) 2004-23 probonopd")
    );
    let docs = appdir.join("usr/share/doc/visioncraft");
    assert!(
        fs::read_to_string(docs.join("README.md"))
            .unwrap()
            .starts_with("# VisionCraft")
    );
    assert!(
        fs::read_to_string(docs.join("ATTRIBUTION.md"))
            .unwrap()
            .starts_with("# Code attribution")
    );
}

#[test]
fn apprun_runs_the_cli_for_cli_and_for_a_link_named_visioncraft_cli() {
    assert!(
        APPRUN.contains("if [ \"${1-}\" = --cli ]; then\n  shift\n  exec \"$here/usr/bin/visioncraft-cli\" \"$@\""),
        "AppRun does not hand `--cli` to the CLI:\n{APPRUN}"
    );
    assert!(
        APPRUN.contains("case \"${ARGV0-$0}\" in\n  visioncraft-cli | */visioncraft-cli) exec \"$here/usr/bin/visioncraft-cli\" \"$@\" ;;"),
        "AppRun does not run the CLI for a link named visioncraft-cli:\n{APPRUN}"
    );
    // The window is last, so that it gets everything the CLI did not take.
    assert!(
        APPRUN
            .trim_end()
            .ends_with("exec \"$here/usr/bin/visioncraft\" \"$@\""),
        "AppRun does not end by starting the window:\n{APPRUN}"
    );
    // The folder of the AppDir as the runtime mounts it, else the folder of this script.
    assert!(
        APPRUN.contains("here=\"${APPDIR:-$(dirname \"$0\")}\""),
        "AppRun does not find its folder:\n{APPRUN}"
    );
}

#[test]
fn the_desktop_file_passes_desktop_file_validate() {
    assert!(
        DESKTOP_FILE.starts_with("[Desktop Entry]"),
        "there is no desktop file: {DESKTOP_FILE:?}"
    );
    let Some(validate) = find_program("desktop-file-validate") else {
        eprintln!("desktop-file-validate is not on PATH: skipped");
        return;
    };
    let temp = Temp::new("validate");
    let path = temp.path().join("visioncraft.desktop");
    fs::write(&path, DESKTOP_FILE).unwrap();
    let out = Command::new(validate).arg(&path).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_hash_is_read_from_the_first_field_of_sha256sum() {
    assert_eq!(
        parse_sha256sum("BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  file\n")
            .unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    for text in [
        "",
        "sha256sum: file: No such file\n",
        "ba78 file\n",
        "ba7816bf8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015ADG  file\n",
    ] {
        assert!(
            parse_sha256sum(text).is_err(),
            "`{text}` was taken as a hash"
        );
    }
    if find_program("sha256sum").is_none() {
        eprintln!("sha256sum is not on PATH: the rest is skipped");
        return;
    }
    let temp = Temp::new("sha256");
    let path = temp.path().join("abc");
    fs::write(&path, b"abc").unwrap();
    assert_eq!(
        sha256(&path).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let missing = temp.path().join("missing");
    assert!(sha256(&missing).is_err());
}

#[test]
fn a_file_of_another_hash_is_refused() {
    if find_program("sha256sum").is_none() {
        eprintln!("sha256sum is not on PATH: skipped");
        return;
    }
    let temp = Temp::new("pinned");
    let path = temp.path().join("abc");
    fs::write(&path, b"abc").unwrap();
    let pinned = Pinned {
        file: "abc",
        url: "https://example.invalid/abc",
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        env: "RELEASE_TEST",
    };
    pinned.check(&path).unwrap();
    fs::write(&path, b"abd").unwrap();
    let err = pinned.check(&path).expect_err("another content was taken");
    assert!(
        err.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        "{err}"
    );
    assert!(
        err.contains("a52d159f262b2c6ddb724a61840befc36eb30c88877a4030b65cbe86298449c9"),
        "{err}"
    );
    assert!(err.contains("https://example.invalid/abc"), "{err}");
}

#[test]
fn the_command_line_needs_a_tag_and_a_folder() {
    let err = cli(&[]).expect_err("no arguments were taken");
    assert!(
        err.starts_with("usage: cargo xtask appimage --tag <tag> --out <dir>"),
        "{err}"
    );
    assert!(err.contains("the tag is missing"), "{err}");
    let err = cli(&["--tag"]).expect_err("a tag without a value was taken");
    assert!(err.contains("`--tag` needs a value"), "{err}");
    let err = cli(&["--out", "dist"]).expect_err("a command without a tag was taken");
    assert!(err.contains("the tag is missing"), "{err}");
    let err = cli(&["--tag", "v0.1.1"]).expect_err("a command without a folder was taken");
    assert!(err.contains("the output folder is missing"), "{err}");
    let err = cli(&["--tag", "v0.1.1", "--out", "dist", "--target"])
        .expect_err("a target without a value was taken");
    assert!(err.contains("`--target` needs a value"), "{err}");
    let err = cli(&["--tag", "v0.1.1", "--out", "dist", "--sign"])
        .expect_err("an unknown option was taken");
    assert!(err.contains("unknown option `--sign`"), "{err}");
    let err = cli(&["v0.1.1"]).expect_err("a bare tag was taken");
    assert!(err.contains("`v0.1.1` is neither"), "{err}");
    // Help is not an error, and prints the same text.
    cli(&["--help"]).unwrap();
    cli(&["-h"]).unwrap();
}

#[test]
fn a_strange_tag_is_refused_before_a_file_is_read() {
    let err = run("../v0.1.1", None, "dist").expect_err("a path was taken as a tag");
    assert!(err.contains("not a name for the AppImage"), "{err}");
}

#[test]
fn a_strange_target_is_refused_before_a_file_is_read() {
    let err =
        run("v0.1.1", Some("../elsewhere"), "dist").expect_err("a path was taken as a target");
    assert!(
        err.contains("`--target ../elsewhere` is not a target"),
        "{err}"
    );
}

#[test]
fn a_missing_binary_says_how_it_is_built() {
    let temp = Temp::new("missing-binary");
    let err = binaries(temp.path()).expect_err("binaries without a build were found");
    assert!(
        err.contains("cargo build --locked --release -p visioncraft-cli -p visioncraft"),
        "{err}"
    );
    // A file that is not an x86_64 program says so too.
    let release = temp.path().join("release");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("visioncraft"), b"#!/bin/sh\n").unwrap();
    fs::write(release.join("visioncraft-cli"), b"\x7fELF").unwrap();
    let err = binaries(&release).expect_err("scripts were taken for binaries");
    assert!(err.contains("visioncraft-cli"), "{err}");
    assert!(err.contains("x86_64 ELF"), "{err}");
}

#[test]
fn a_program_of_the_path_is_found_and_another_is_not() {
    assert!(find_program("sh").is_some(), "`sh` was not found on PATH");
    assert!(find_program("visioncraft-no-such-program").is_none());
}

#[test]
fn a_missing_program_names_its_package() {
    let err = need("visioncraft-no-such-program", "some-package")
        .expect_err("a missing program was found");
    assert!(
        err.contains("`visioncraft-no-such-program` is not on PATH"),
        "{err}"
    );
    assert!(err.contains("some-package"), "{err}");
}

#[test]
fn the_packer_is_told_the_architecture_the_version_and_the_runtime() {
    let command = pack_command(
        Path::new("/cache/appimagetool"),
        Path::new("/cache/runtime"),
        Path::new("/target/appimage/visioncraft.AppDir"),
        Path::new("/repo/dist/visioncraft-v0.1.1-x86_64.AppImage"),
        "v0.1.1",
    );
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        args,
        [
            "--appimage-extract-and-run",
            "--no-appstream",
            "--mksquashfs-opt",
            "-no-xattrs",
            "--runtime-file",
            "/cache/runtime",
            "/target/appimage/visioncraft.AppDir",
            "/repo/dist/visioncraft-v0.1.1-x86_64.AppImage",
        ]
    );
    for (key, value) in [("ARCH", "x86_64"), ("VERSION", "v0.1.1")] {
        assert_eq!(
            command
                .get_envs()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned())),
            Some(Some(value.into())),
            "{key}"
        );
    }
    assert_eq!(command.get_program(), "/cache/appimagetool");
}
