//! `cargo xtask` through its binary: the commands it knows, and the command line of `appimage`,
//! checked before a file is read or anything is downloaded.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `cargo xtask <args>` in an empty folder of its own: its exit code (0 success, 1 failure,
/// 2 a wrong command line), what it printed, and the folder, which a refused command must not
/// have filled. One folder per call, not per test: the tests run in parallel and two name a
/// call `unknown`, and a call removes its folder when it ends, which took the folder from under
/// the other test's call that had just made it (the program then failed to start: `NotFound`).
fn xtask(name: &str, args: &[&str]) -> (Option<i32>, String, String, PathBuf) {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "release-xtask-{}-{call}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create a test folder");
    let out = Command::new(
        // At run time first: from a nextest archive the compile-time path does not exist.
        std::env::var_os("CARGO_BIN_EXE_release").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_release")),
            PathBuf::from,
        ),
    )
    .args(args)
    .current_dir(&dir)
    .output()
    .expect("run the release tool");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.code(), stdout, stderr, dir)
}

#[test]
fn without_a_command_it_says_what_it_has() {
    let (code, stdout, stderr, _) = xtask("no-command", &[]);
    assert_eq!(code, Some(2));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("usage: cargo xtask <notes|appimage>"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cargo xtask notes [--previous TAG] [REF]"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cargo xtask appimage --tag <tag> --out <dir> [--target <triple>]"),
        "{stderr}"
    );

    let (code, _, stderr, _) = xtask("unknown", &["sign"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("unknown command `sign`"), "{stderr}");

    // An option where a command belongs points at the command it is an option of.
    let (code, _, stderr, _) = xtask("option", &["--previous", "v0.1.0", "HEAD"]);
    assert_eq!(code, Some(2));
    assert!(
        stderr.contains(
            "`--previous` is an option of a command, as in `cargo xtask notes --previous ...`"
        ),
        "{stderr}"
    );

    // Help is not an error, and prints the same text.
    let (code, stdout, stderr, _) = xtask("help", &["--help"]);
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty(), "{stderr}");
    assert!(
        stdout.contains("usage: cargo xtask <notes|appimage>"),
        "{stdout}"
    );
    let (code, stdout, _, _) = xtask("notes-help", &["notes", "--help"]);
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains("usage: cargo xtask notes [--previous TAG] [REF]"),
        "{stdout}"
    );
}

#[test]
fn the_tag_and_the_out_folder_are_needed() {
    let (code, _, stderr, _) = xtask("no-arguments", &["appimage"]);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("usage: cargo xtask appimage --tag <tag> --out <dir>"),
        "{stderr}"
    );
    assert!(stderr.contains("the tag is missing"), "{stderr}");

    let (code, _, stderr, _) = xtask("no-out", &["appimage", "--tag", "v0.1.1"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("the output folder is missing"), "{stderr}");

    let (code, _, stderr, _) = xtask(
        "unknown",
        &["appimage", "--tag", "v0.1.1", "--out", "dist", "--sign"],
    );
    assert_eq!(code, Some(1));
    assert!(stderr.contains("unknown option `--sign`"), "{stderr}");
}

#[test]
fn a_strange_tag_is_refused_and_nothing_is_made() {
    let (code, stdout, stderr, dir) = xtask(
        "strange-tag",
        &["appimage", "--tag", "v0.1.1/..", "--out", "dist"],
    );
    assert_eq!(code, Some(1));
    assert!(
        !stdout.contains("downloading"),
        "something was downloaded: {stdout}"
    );
    assert!(stderr.contains("not a name for the AppImage"), "{stderr}");
    assert!(
        !dir.join("dist").exists(),
        "the out folder was made for a refused tag"
    );
}
