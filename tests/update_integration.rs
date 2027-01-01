//! Real-binary tests for `tsuzuki update`. A fake `curl` stands in for the network.

#[path = "../src/testutil.rs"]
mod testutil;

use std::path::Path;
use std::process::Command;

fn tsuzuki_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tsuzuki")
}

fn run(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tsuzuki_bin())
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("failed to spawn the tsuzuki binary")
}

#[test]
fn update_help_describes_the_command() {
    // clap short-circuits --help before any dispatch or network code runs.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();

    let output = run(home, &["update", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("newer published GitHub release"),
        "expected update --help to describe the command, got:\n{stdout}"
    );
}

/// Answers the version check from `$TAG`, `$STATUS` and `$CHECK_EXIT`, and the
/// installer download from `$INSTALL`.
const FAKE_CURL: &str = r#"#!/bin/sh
case "$1" in
  --version) ;;
  -LsSf)
    case "$INSTALL" in
      ok) echo 'echo downloading; echo done' ;;
      broken) echo 'echo downloading; echo "ERROR: checksum mismatch" >&2; exit 1' ;;
      offline) echo 'curl: (22) error: 404' >&2; exit 22 ;;
    esac ;;
  *)
    cat > /dev/null
    [ -n "$CHECK_EXIT" ] && exit "$CHECK_EXIT"
    printf 'x\nhttps://github.com/o/r/releases%s\n%s' "$TAG" "${STATUS:-200}" ;;
esac
"#;

/// Written by a child process, so no test thread can hold it open while it runs.
fn write_fake_curl(dir: &Path) {
    let status = Command::new("sh")
        .args(["-c", r#"printf '%s' "$1" > "$2" && chmod +x "$2""#, "sh"])
        .arg(FAKE_CURL)
        .arg(dir.join("curl"))
        .status()
        .unwrap();
    assert!(status.success());
}

/// Environment for the fake `curl`, then the expected stdout and stderr.
type Case<'a> = (Vec<(&'a str, &'a str)>, String, String);

#[test]
fn update_each_outcome_prints_what_happened() {
    let dir = testutil::tempdir().unwrap();
    write_fake_curl(dir.path());
    let path = format!("{}:/usr/bin:/bin", dir.path().display());

    let v = env!("CARGO_PKG_VERSION");
    let updating = format!("Updating v{v} → v999.0.0...\n");
    let current = format!("/tag/v{v}");
    let new = "/tag/v999.0.0";
    let check = |reason: &str| format!("error: could not check for updates: {reason}\n");

    let cases: Vec<Case> = vec![
        (
            vec![("TAG", current.as_str())],
            format!("✓ up to date — v{v}\n"),
            String::new(),
        ),
        (
            vec![("TAG", "/tag/v0.0.1")],
            format!("v{v} is ahead of the latest published release (v0.0.1)\n"),
            String::new(),
        ),
        (
            vec![("TAG", new), ("INSTALL", "ok")],
            format!("{updating}✓ updated to v999.0.0\n"),
            String::new(),
        ),
        (
            vec![("TAG", new), ("INSTALL", "broken")],
            updating.clone(),
            "error: update failed: the installer reported:\nERROR: checksum mismatch\n".into(),
        ),
        // Bug: a failed download was reported as a successful update.
        (
            vec![("TAG", new), ("INSTALL", "offline")],
            updating.clone(),
            "error: update failed: could not download the installer, nothing was changed\n".into(),
        ),
        (
            vec![("CHECK_EXIT", "6")],
            String::new(),
            check("no internet connection"),
        ),
        (
            vec![("CHECK_EXIT", "28")],
            String::new(),
            check("timed out"),
        ),
        (
            vec![("TAG", new), ("STATUS", "429")],
            String::new(),
            check("GitHub returned HTTP 429, try again later"),
        ),
        (
            vec![("TAG", "")],
            String::new(),
            check("no release found on GitHub"),
        ),
        (
            vec![("TAG", "/tag/nightly")],
            String::new(),
            check("no release found on GitHub"),
        ),
    ];

    for (env, stdout, stderr) in cases {
        let output = Command::new(tsuzuki_bin())
            .arg("update")
            .env("HOME", dir.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env("PATH", &path)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_eq!(
            (
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
                output.status.success(),
            ),
            (stdout, stderr.clone(), stderr.is_empty()),
            "{env:?}"
        );
    }
}

#[test]
#[ignore = "hits the real GitHub API"]
fn update_check_against_real_github() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();

    let output = run(home, &["update"]);
    assert!(
        output.status.success(),
        "expected a successful check against the real GitHub API: {output:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "expected the current version to appear in the output, got:\n{stdout}"
    );
    assert!(
        stdout.contains("up to date") || stdout.contains("Updating") || stdout.contains("ahead of"),
        "expected one of the three known status phrases, got:\n{stdout}"
    );
}
