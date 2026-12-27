//! Multi-command user sessions against the real binary, with hand-made mpv files and no network.

#[path = "../src/testutil.rs"]
mod testutil;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn tsuzuki_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tsuzuki")
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(tsuzuki_bin())
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("failed to spawn the tsuzuki binary")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `tsuzuki <args>`, asserts success, and returns stdout.
fn run_ok(home: &Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(
        output.status.success(),
        "`tsuzuki {}` should have succeeded\nstdout: {}\nstderr: {}",
        args.join(" "),
        stdout_of(&output),
        stderr_of(&output),
    );
    stdout_of(&output)
}

fn config_path(home: &Path) -> PathBuf {
    home.join(".config").join("tsuzuki").join("config.toml")
}

fn state_path(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join("tsuzuki")
        .join("state.toml")
}

fn touch(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::File::create(path).unwrap();
}

/// Registers `root` (an absolute path under `home`) as a tracked root, with
/// mpv pinned to the stand-in from [`bypass_real_mpv`].
fn add_root(home: &Path, root: &Path) {
    run_ok(home, &["add", root.to_str().unwrap()]);
    bypass_real_mpv(home);
}

/// Pins `[mpv]` to a custom `true` with no script to check, so `resume`/`start`
/// never spawn a real mpv.
fn bypass_real_mpv(home: &Path) {
    let path = config_path(home);
    let original = fs::read_to_string(&path).unwrap();
    if original.contains("command = \"true\"") {
        return;
    }
    let patched = original.replace(
        "install = \"auto\"\ncommand = \"\"",
        "install = \"custom\"\ncommand = \"true\"",
    );
    assert_ne!(
        patched, original,
        "config.toml must hold the default [mpv] keys"
    );
    fs::write(&path, patched).unwrap();
}

/// Fabricates one `tsuzuki.lua` quit entry (no duration) at `position_seconds`.
/// `entry_name` only needs to be unique within the log directory.
fn write_quit_entry(home: &Path, entry_name: &str, source_file: &Path, position_seconds: f64) {
    write_script_log(
        home,
        entry_name,
        source_file,
        None,
        Some(position_seconds),
        "quit",
    );
}

/// Fabricates one `tsuzuki.lua` log entry at `~/.local/share/tsuzuki/mpv-log`.
fn write_script_log(
    home: &Path,
    entry_name: &str,
    source_file: &Path,
    duration_seconds: Option<f64>,
    position_seconds: Option<f64>,
    reason: &str,
) {
    let dir = home.join(".local/share/tsuzuki/mpv-log");
    fs::create_dir_all(&dir).unwrap();
    let duration = duration_seconds
        .map(|d| format!("{d:.6}"))
        .unwrap_or_default();
    let position = position_seconds
        .map(|p| format!("{p:.6}"))
        .unwrap_or_default();
    fs::write(
        dir.join(entry_name),
        format!(
            "# {}\nduration={duration}\nposition={position}\nreason={reason}\n",
            source_file.display()
        ),
    )
    .unwrap();
}

/// Rewrites the single `state.toml` record's `updated_at` to `seconds_ago` in the past.
/// Only valid for a single-record `state.toml`.
fn backdate_only_updated_at(home: &Path, seconds_ago: u64) {
    let path = state_path(home);
    let contents = fs::read_to_string(&path).unwrap();
    let marker = "updated_at = ";
    let start = contents
        .find(marker)
        .expect("state.toml must contain updated_at")
        + marker.len();
    let rest = &contents[start..];
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let old_value: u64 = rest[..digits_end].parse().unwrap();
    let new_value = old_value.saturating_sub(seconds_ago);
    let patched = format!("{}{new_value}{}", &contents[..start], &rest[digits_end..]);
    fs::write(&path, patched).unwrap();
}

/// Moves every existing script-log entry back ten seconds, so anything written next is strictly fresher.
fn age_earlier_entries(home: &Path) {
    let Ok(entries) = fs::read_dir(home.join(".local/share/tsuzuki/mpv-log")) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let file = fs::File::options().write(true).open(&path).unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        file.set_modified(mtime - Duration::from_secs(10)).unwrap();
    }
}

// --- shared checks ---

/// Runs `tsuzuki <args>` and compares success, stdout and stderr exactly.
fn check(home: &Path, args: &[&str], ok: bool, stdout: &str, stderr: &str) {
    let out = run(home, args);
    let label = args.join(" ");
    assert_eq!(out.status.success(), ok, "`tsuzuki {label}` exit");
    assert_eq!(stdout_of(&out), stdout, "`tsuzuki {label}` stdout");
    assert_eq!(stderr_of(&out), stderr, "`tsuzuki {label}` stderr");
}

/// `config.toml` and `state.toml` as they are on disk.
fn snapshot(home: &Path) -> (String, String) {
    (
        fs::read_to_string(config_path(home)).unwrap(),
        fs::read_to_string(state_path(home)).unwrap_or_default(),
    )
}

/// One root per `(folder, series)` pair under `home`, each series holding
/// `ep01.mkv`; returns the stored roots in order.
fn library(home: &Path, roots: &[(&str, &[&str])]) -> Vec<String> {
    roots
        .iter()
        .map(|(folder, series)| {
            let root = home.join(folder);
            fs::create_dir_all(&root).unwrap();
            for name in *series {
                touch(&root.join(name).join("ep01.mkv"));
            }
            add_root(home, &root);
            root.to_str().unwrap().to_string()
        })
        .collect()
}

/// Marks `<root>/<series>/ep01.mkv` in progress at `position` seconds via a `list` run.
fn watch(home: &Path, entry: &str, root: &str, series: &str, position: f64) {
    write_quit_entry(
        home,
        entry,
        &Path::new(root).join(series).join("ep01.mkv"),
        position,
    );
    run_ok(home, &["list"]);
}

/// `Anime/{names}` with one episode each, every one saved in progress at 300s.
fn start_series(home: &Path, names: &[&str]) -> PathBuf {
    let anime_root = home.join("Anime");
    for (i, name) in names.iter().enumerate() {
        let file = anime_root.join(name).join("ep01.mkv");
        touch(&file);
        if i == 0 {
            add_root(home, &anime_root);
        }
        write_quit_entry(home, &format!("entry-{i}"), &file, 300.0);
    }
    run_ok(home, &["list"]);
    anime_root
}

fn count_status(home: &Path, status: &str) -> usize {
    fs::read_to_string(state_path(home))
        .unwrap()
        .matches(&format!("status = \"{status}\""))
        .count()
}

/// Runs the binary with a `PATH` that holds no programs, so `curl` is missing.
fn run_without_curl(home: &Path, args: &[&str]) -> Output {
    let empty_path = testutil::tempdir().unwrap();
    Command::new(tsuzuki_bin())
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("PATH", empty_path.path())
        .output()
        .expect("failed to spawn the tsuzuki binary")
}

fn eof(home: &Path, entry: &str, file: &Path) {
    write_script_log(home, entry, file, Some(1420.0), Some(1415.0), "eof");
}

const START_TAIL: &str = "\nRun `tsuzuki start <series>` to pick one.\n";
const RESUME_TAIL: &str = "\nRun `tsuzuki resume <series>` to pick one.\n";
const NO_LOGIN: &str = "not logged in to MyAnimeList";

// --- whole sessions ---

#[test]
fn first_time_onboarding_lists_then_starts_a_series() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let anime_root = home.join("Anime");
    touch(&anime_root.join("Monster/ep01.mkv"));
    touch(&anime_root.join("Monster/ep02.mkv"));
    touch(&anime_root.join("Naruto/ep01.mkv"));
    add_root(home, &anime_root);

    // Nothing watched: no record exists yet.
    assert_eq!(
        run_ok(home, &["list"]),
        "Never started:\n  Monster (2 files)\n  Naruto (1 files)\n"
    );
    assert!(!state_path(home).exists());
    assert!(run_ok(home, &["status"]).contains("Nothing in progress."));

    // A non-TTY picker lists 1-based choices and exits non-zero instead of hanging.
    check(
        home,
        &["start"],
        false,
        &format!(
            "Available to start:\n\n  1. Monster — Start (2 files)\n  2. Naruto — Start (1 files)\n{START_TAIL}"
        ),
        "",
    );

    check(
        home,
        &["start", "Monster"],
        true,
        "→ Starting \"Monster\" — episode 1 (00:00)\n  → ep01.mkv\n",
        "",
    );
}

#[test]
fn natural_sort_orders_seasons_anitomy_only_annotates_and_a_binge_completes() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let series_dir = home.join("Anime/Test Show");
    // Parsed numbers contradict natural order: Season 1's file parses as 3, Season 2's as 5.
    let season1 = series_dir.join("Season 1/[Group] Test Show - 03 [1080p].mkv");
    let season2 = series_dir.join("Season 2/[Group] Test Show - 05 [1080p].mkv");
    touch(&season1);
    touch(&season2);
    add_root(home, &home.join("Anime"));

    write_quit_entry(home, "entry-1", &season1, 560.0);
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Test Show — ep. 3 (09:20) (2 files)\n"
    );

    // `eof` on the first file moves the cursor to the next one at position 0.
    age_earlier_entries(home);
    write_script_log(home, "log-1", &season1, Some(1420.0), Some(1415.0), "eof");
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Test Show — ep. 5 (2 files)\n"
    );

    // The last file finishing completes the series; it persists as completed.
    age_earlier_entries(home);
    write_script_log(home, "log-2", &season2, Some(1380.0), Some(1375.0), "eof");
    assert_eq!(
        run_ok(home, &["list"]),
        "Completed:\n  Test Show (2 files)\n"
    );
    assert!(
        fs::read_to_string(state_path(home))
            .unwrap()
            .contains("status = \"completed\"")
    );
    assert!(stdout_of(&run(home, &["start"])).contains("Test Show — Rewatch?"));
}

#[test]
fn exclusion_workflow_suggests_excludes_and_is_idempotent() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let anime_root = home.join("Anime");
    let series_dir = anime_root.join("One Piece");
    touch(&series_dir.join("[Group] One Piece - 01 [1080p].mkv"));
    touch(&series_dir.join("[Group] One Piece - 02 [1080p].mkv"));
    touch(&series_dir.join("[Group] One Piece - OVA 1 [1080p].mkv"));
    add_root(home, &anime_root);
    assert_eq!(
        run_ok(home, &["list"]),
        "Never started:\n  One Piece (3 files)\n"
    );

    let suggested = run_ok(home, &["exclude"]);
    assert!(suggested.contains("Likely specials, OVAs or movies (not yet excluded):"));
    assert!(suggested.contains("One Piece - OVA 1 [1080p].mkv"));
    assert!(
        suggested.contains("tsuzuki exclude \""),
        "ready-to-run command: {suggested}"
    );

    let ova = "One Piece/[Group] One Piece - OVA 1 [1080p].mkv";
    assert!(run_ok(home, &["exclude", ova]).contains("excluded"));
    assert_eq!(
        run_ok(home, &["exclude"]),
        "No likely specials, OVAs or movies found under any tracked root.\n"
    );
    // Exclusion applies before ordering: the count drops.
    assert_eq!(
        run_ok(home, &["list"]),
        "Never started:\n  One Piece (2 files)\n"
    );
    assert!(run_ok(home, &["exclude", ova]).contains("already excluded"));
}

#[test]
fn exclude_takes_many_paths_and_rejects_only_the_bad_one() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let anime_root = home.join("Anime");
    for rel in ["Show/ova1.mkv", "Show/ova2.mkv", "Show/ep01.mkv"] {
        touch(&anime_root.join(rel));
    }
    add_root(home, &anime_root);
    let root_s = anime_root.to_str().unwrap();

    let out = run(
        home,
        &["exclude", "Show/ova1.mkv", "/abs/path.mkv", "Show/ova2.mkv"],
    );
    assert!(!out.status.success());
    assert_eq!(
        stdout_of(&out),
        format!(
            "✓ \"Show/ova1.mkv\" — excluded (under {root_s})\n✓ \"Show/ova2.mkv\" — excluded (under {root_s})\n"
        )
    );
    assert!(
        stderr_of(&out).starts_with("error: "),
        "{}",
        stderr_of(&out)
    );
    let config = fs::read_to_string(config_path(home)).unwrap();
    assert!(config.contains("Show/ova1.mkv") && config.contains("Show/ova2.mkv"));
    assert!(!config.contains("/abs/path.mkv"));

    check(
        home,
        &["exclude", "Show/ova1.mkv", "Show/ova2.mkv"],
        true,
        &format!(
            "✓ \"Show/ova1.mkv\" — already excluded (under {root_s})\n✓ \"Show/ova2.mkv\" — already excluded (under {root_s})\n"
        ),
        "",
    );
}

#[test]
fn add_takes_many_paths_tracks_each_as_typed_and_skips_a_missing_one() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (a, b, missing) = (home.join("A"), home.join("B"), home.join("Missing"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let (a_s, b_s) = (a.to_str().unwrap(), b.to_str().unwrap());
    let added = format!(
        "✓ {a_s} — added (no series found)\n✓ {b_s} — added (no series found)\n→ tsuzuki\n"
    );

    let out = run(home, &["add", a_s, missing.to_str().unwrap(), b_s]);
    assert!(!out.status.success());
    assert_eq!(stdout_of(&out), added);
    assert!(stderr_of(&out).starts_with("error: "));
    let config = fs::read_to_string(config_path(home)).unwrap();
    assert!(config.contains(a_s) && config.contains(b_s) && !config.contains("Missing"));

    check(
        home,
        &["add", a_s, b_s],
        true,
        &format!("✓ {a_s} — already tracked\n✓ {b_s} — already tracked\n"),
        "",
    );
}

// --- pause and drop ---

#[test]
fn pause_drop_lifecycle_regroups_the_list_and_rejects_an_illegal_transition() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let file = home.join("Anime/Monster/ep01.mkv");
    touch(&file);
    add_root(home, &home.join("Anime"));
    write_quit_entry(home, "entry", &file, 300.0);
    run_ok(home, &["list"]);

    assert!(run_ok(home, &["pause", "Monster"]).contains("\"Monster\" — paused"));
    assert_eq!(
        run_ok(home, &["list"]),
        "Paused:\n  Monster — ep. 1 (05:00) (1 files)\n"
    );
    assert!(run_ok(home, &["pause", "Monster"]).contains("already paused"));

    assert!(run_ok(home, &["drop", "Monster"]).contains("\"Monster\" — dropped"));
    assert_eq!(
        run_ok(home, &["list"]),
        "Dropped:\n  Monster — ep. 1 (1 files)\n",
        "a dropped series keeps its episode number"
    );

    // Dropped -> paused is illegal: rejected, state untouched.
    let before = snapshot(home);
    let out = run(home, &["pause", "Monster"]);
    assert!(!out.status.success());
    assert!(
        stderr_of(&out).contains("currently dropped"),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(snapshot(home), before);

    assert!(stdout_of(&run(home, &["start"])).contains("Monster — Rewatch?"));
    assert!(run_ok(home, &["drop", "Monster"]).contains("already dropped"));
}

#[test]
fn pause_and_drop_take_many_series_and_report_each() {
    // pause: an unknown name does not stop the rest.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    start_series(home, &["Alpha", "Beta"]);
    check(
        home,
        &["pause", "Alpha", "Nope", "Beta"],
        false,
        "✓ \"Alpha\" — paused\n✓ \"Beta\" — paused\n",
        "error: no tracked series named \"Nope\" — run `tsuzuki list` to see tracked series\n",
    );
    assert_eq!(count_status(home, "paused"), 2);
    check(
        home,
        &["pause", "Alpha", "Beta"],
        true,
        "✓ \"Alpha\" — already paused\n✓ \"Beta\" — already paused\n",
        "",
    );

    // drop: a never-started series is rejected, the rest are dropped.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let anime_root = start_series(home, &["Alpha", "Beta"]);
    touch(&anime_root.join("Fresh/ep01.mkv"));
    check(
        home,
        &["drop", "Alpha", "Fresh", "Beta"],
        false,
        "✓ \"Alpha\" — dropped\n✓ \"Beta\" — dropped\n",
        "error: \"Fresh\": no progress to act on — it was never started\n",
    );
    assert_eq!(count_status(home, "dropped"), 2);

    // pause: an already-dropped series is rejected and keeps its position.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    start_series(home, &["Alpha", "Beta"]);
    run_ok(home, &["drop", "Alpha"]);
    let positions = |home: &Path| snapshot(home).1.matches("300").count();
    let before = positions(home);
    check(
        home,
        &["pause", "Alpha", "Beta"],
        false,
        "✓ \"Beta\" — paused\n",
        "error: \"Alpha\": cannot pause a series that's currently dropped\n",
    );
    assert_eq!(
        (count_status(home, "dropped"), count_status(home, "paused")),
        (1, 1)
    );
    assert_eq!(positions(home), before);

    // Naming nothing is a usage error.
    assert_eq!(run(home, &["pause"]).status.code(), Some(2));
}

#[test]
fn pause_and_drop_reject_a_completed_series() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let file = home.join("Anime/Monster/ep01.mkv");
    touch(&file);
    add_root(home, &home.join("Anime"));
    eof(home, "log-1", &file);
    run_ok(home, &["list"]);
    let before = snapshot(home);
    assert!(before.1.contains("status = \"completed\""));

    for action in ["pause", "drop"] {
        let out = run(home, &[action, "Monster"]);
        assert!(!out.status.success(), "{action}");
        assert!(stderr_of(&out).contains("currently completed"), "{action}");
    }
    assert_eq!(snapshot(home), before);
}

#[test]
fn an_ambiguous_name_needs_root_and_a_partial_failure_still_pauses_the_rest() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (root_a, root_b) = (home.join("Anime"), home.join("MoreAnime"));
    let overlap_a = root_a.join("Overlap/ep01.mkv");
    let overlap_b = root_b.join("Overlap/ep01.mkv");
    let solo = root_a.join("Solo/ep01.mkv");
    [&overlap_a, &overlap_b, &solo]
        .iter()
        .for_each(|f| touch(f));
    add_root(home, &root_a);
    add_root(home, &root_b);
    write_quit_entry(home, "entry-a", &overlap_a, 300.0);
    write_quit_entry(home, "entry-b", &overlap_b, 400.0);
    write_quit_entry(home, "entry-c", &solo, 500.0);
    run_ok(home, &["list"]);

    // Alone, the ambiguous name changes nothing and prints both re-invocations.
    let before = snapshot(home);
    let out = run(home, &["pause", "Overlap"]);
    assert!(!out.status.success());
    let stderr = stderr_of(&out);
    assert!(stderr.contains("is ambiguous"), "{stderr}");
    assert!(
        stderr.contains(&format!("--root {}", root_a.display()))
            || stderr.contains("--root ~/Anime")
    );
    assert!(
        stderr.contains(&format!("--root {}", root_b.display()))
            || stderr.contains("--root ~/MoreAnime")
    );
    assert_eq!(snapshot(home), before);

    // Next to a good name, only the good one is paused.
    let out = run(home, &["pause", "Overlap", "Solo"]);
    assert!(!out.status.success());
    assert_eq!(stdout_of(&out), "✓ \"Solo\" — paused\n");
    assert!(stderr_of(&out).starts_with("✗ \"Overlap\" is ambiguous — tracked under 2 roots\n"));
    assert_eq!(
        (
            count_status(home, "paused"),
            count_status(home, "in_progress")
        ),
        (1, 2)
    );

    // `--root` pauses only the named one.
    assert!(
        run_ok(
            home,
            &["pause", "Overlap", "--root", root_a.to_str().unwrap()]
        )
        .contains("paused")
    );
    assert_eq!(
        (
            count_status(home, "paused"),
            count_status(home, "in_progress")
        ),
        (2, 1)
    );
}

// --- mpv log readings through the binary ---

#[test]
fn log_readings_freshest_wins_noise_is_ignored_and_an_old_bookmark_never_reactivates() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let series = home.join("Anime/Monster");
    let (ep1, ep2) = (series.join("ep01.mkv"), series.join("ep02.mkv"));
    touch(&ep1);
    touch(&ep2);
    add_root(home, &home.join("Anime"));

    // For one file the freshest entry wins.
    write_quit_entry(home, "old", &ep1, 300.0);
    age_earlier_entries(home);
    write_script_log(home, "new", &ep1, Some(2000.0), Some(900.0), "quit");
    run_ok(home, &["list"]);
    let state = snapshot(home).1;
    assert!(state.contains("900") && !state.contains("300.0"), "{state}");

    // An unchanged entry is not new activity on a later run.
    run_ok(home, &["list"]);
    assert_eq!(snapshot(home).1, state);

    // A fresher reading below resume_seconds never overwrites it.
    age_earlier_entries(home);
    write_quit_entry(home, "noise", &ep1, 45.0);
    run_ok(home, &["list"]);
    assert_eq!(snapshot(home).1, state);

    // Progress on ep2, paused; then an earlier bookmark on ep1 never reactivates it.
    age_earlier_entries(home);
    write_quit_entry(home, "ep2", &ep2, 500.0);
    run_ok(home, &["list"]);
    run_ok(home, &["pause", "Monster"]);
    age_earlier_entries(home);
    write_quit_entry(home, "ep1-again", &ep1, 200.0);
    let list = run_ok(home, &["list"]);
    assert!(list.starts_with("Paused:"), "{list}");
    assert!(snapshot(home).1.contains("ep02.mkv"));
}

// --- sync without a network ---

#[test]
fn network_commands_fail_up_front_without_curl_and_only_when_they_need_it() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();

    // Nothing eligible: no curl needed.
    let out = run_without_curl(home, &["sync"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "Nothing eligible to sync.\n");

    for (args, command) in [
        (vec!["update"], "update"),
        (vec!["sync", "login"], "sync login"),
    ] {
        let out = run_without_curl(home, &args);
        assert!(!out.status.success());
        assert_eq!(stdout_of(&out), "", "{command}");
        assert_eq!(
            stderr_of(&out),
            format!("error: curl is not installed — `tsuzuki {command}` needs it\n")
        );
    }

    // With progress to sync: one failure, not one per series.
    let file = home.join("Anime/Monster/ep01.mkv");
    touch(&file);
    add_root(home, &home.join("Anime"));
    write_quit_entry(home, "entry", &file, 300.0);
    run_ok(home, &["list"]);
    let out = run_without_curl(home, &["sync"]);
    assert!(!out.status.success());
    assert_eq!(stdout_of(&out), "");
    assert_eq!(
        stderr_of(&out),
        "error: curl is not installed — `tsuzuki sync` needs it\n"
    );

    // `sync link` reports a bad series name before the missing curl.
    let unknown = run_without_curl(home, &["sync", "link", "No Such Show", "--mal-id", "19"]);
    assert!(!unknown.status.success() && !stderr_of(&unknown).contains("curl"));
    let known = run_without_curl(home, &["sync", "link", "Monster", "--mal-id", "19"]);
    assert_eq!(
        stderr_of(&known),
        "error: curl is not installed — `tsuzuki sync link` needs it\n"
    );
}

#[test]
fn sync_without_a_login_fails_cleanly_and_only_for_eligible_series() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let root = home.join("Anime");
    let files = ["Paused", "Dropped", "Orphan", "Finished"].map(|n| root.join(n).join("ep01.mkv"));
    files.iter().for_each(|f| touch(f));
    touch(&root.join("Dropped/ep02.mkv"));
    add_root(home, &root);
    for (i, file) in files.iter().take(3).enumerate() {
        write_quit_entry(home, &format!("e{i}"), file, 120.0 + i as f64 * 100.0);
    }
    run_ok(home, &["list"]);
    run_ok(home, &["pause", "Paused"]);
    run_ok(home, &["drop", "Dropped"]);
    fs::remove_dir_all(root.join("Orphan")).unwrap();
    let before = snapshot(home);

    // Paused, dropped and orphaned series are never targets: no login needed, no change.
    let out = run_ok(home, &["sync"]);
    assert_eq!(out.trim(), "Nothing eligible to sync.");
    assert!(!out.contains("Orphan"));
    assert_eq!(snapshot(home), before);

    // A finished one-episode series is a target, and fails at authentication.
    eof(home, "log-finished", &files[3]);
    let out = run(home, &["sync"]);
    assert!(!out.status.success());
    let stderr = stderr_of(&out);
    assert!(stderr.contains(NO_LOGIN), "{stderr}");
    assert!(
        stderr.contains("tsuzuki sync login"),
        "must name the next step: {stderr}"
    );
}

/// The fake `curl` answers like MAL and logs each request, so nothing leaves the machine.
#[test]
#[cfg(unix)]
fn sync_status_shows_the_pending_changes_that_only_sync_then_makes() {
    use std::os::unix::fs::PermissionsExt;

    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let file = home.join("Anime/Monster/ep03.mkv");
    touch(&file);
    add_root(home, &home.join("Anime"));
    write_quit_entry(home, "entry", &file, 300.0);
    run_ok(home, &["list"]);
    fs::write(
        state_path(home).with_file_name("mal_token.toml"),
        "access_token = \"a\"\nrefresh_token = \"r\"\nexpires_at = 99999999999\n",
    )
    .unwrap();

    let (curl, requests) = (home.join("bin/curl"), home.join("requests"));
    fs::create_dir_all(home.join("bin")).unwrap();
    fs::write(
        &curl,
        r#"#!/bin/sh
[ "$1" = --version ] && exit 0
while read -r line; do printf '%s\n' "$line" >> "$HOME/requests"; done
printf '%s\nhttps://mal.invalid\n200' '{"data":[{"node":{"id":19,"title":"Monster","num_episodes":74},"list_status":{"status":"plan_to_watch","num_episodes_watched":1}}]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = home.join("bin").into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let run_online = |args: &[&str]| {
        let out = Command::new(tsuzuki_bin())
            .args(args)
            .env("HOME", home)
            .env("PATH", &path)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr_of(&out));
        stdout_of(&out)
    };
    let patches = || {
        fs::read_to_string(&requests)
            .unwrap()
            .matches("PATCH")
            .count()
    };
    let before = snapshot(home);

    assert_eq!(
        run_online(&["sync", "status"]),
        "Monster — will link to MAL #19; MAL will be set to episode 2, Watching\n\n\
         Sync status: 1 to sync\n"
    );
    assert_eq!(patches(), 0);
    assert_eq!(snapshot(home), before);

    assert_eq!(
        run_online(&["sync"]),
        "✓ Monster — MAL updated to episode 2, now Watching\n\nSync complete: 1 synced\n"
    );
    assert_eq!(patches(), 1);
    assert_ne!(snapshot(home), before);
}

#[test]
fn a_series_dropped_at_any_depth_is_never_synced() {
    // Dropped mid ep1; right after ep1 finished; mid the last episode.
    for name in ["MidFirst", "AfterFirst", "MidLast"] {
        let home_dir = testutil::tempdir().unwrap();
        let home = home_dir.path();
        let root = home.join("Anime");
        let (ep1, ep2) = (
            root.join(name).join("ep01.mkv"),
            root.join(name).join("ep02.mkv"),
        );
        touch(&ep1);
        touch(&ep2);
        add_root(home, &root);
        match name {
            "MidFirst" => write_quit_entry(home, "e1", &ep1, 120.0),
            "AfterFirst" => eof(home, "l1", &ep1),
            _ => {
                eof(home, "l1", &ep1);
                run_ok(home, &["list"]);
                age_earlier_entries(home);
                write_quit_entry(home, "e2", &ep2, 700.0);
            }
        }
        run_ok(home, &["list"]);
        run_ok(home, &["drop", name]);
        let before = snapshot(home);
        assert_eq!(
            run_ok(home, &["sync"]).trim(),
            "Nothing eligible to sync.",
            "{name}"
        );
        assert_eq!(snapshot(home), before, "{name}");
    }
}

#[test]
fn auto_pause_days_is_off_by_default_and_pauses_an_idle_series_once_opted_in() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let file = home.join("Anime/Monster/ep01.mkv");
    touch(&file);
    add_root(home, &home.join("Anime"));
    write_quit_entry(home, "entry", &file, 300.0);
    run_ok(home, &["list"]);

    // Default 0 never pauses, however idle. (`list` doesn't bump `updated_at`,
    // so backdating is how time passes.)
    backdate_only_updated_at(home, 365 * 86_400);
    assert!(run_ok(home, &["list"]).starts_with("In progress:"));

    let cfg = config_path(home);
    let patched = fs::read_to_string(&cfg)
        .unwrap()
        .replace("auto_pause_days = 0", "auto_pause_days = 1");
    fs::write(&cfg, patched).unwrap();

    // Fresh activity refreshes `updated_at`: still in progress.
    age_earlier_entries(home);
    write_quit_entry(home, "entry", &file, 600.0);
    assert!(run_ok(home, &["list"]).starts_with("In progress:"));

    // Idle past the threshold: paused (never dropped), position and episode kept.
    backdate_only_updated_at(home, 2 * 86_400);
    assert!(run_ok(home, &["list"]).starts_with("Paused:"));
    let state = snapshot(home).1;
    assert!(
        state.contains("600") && state.contains("ep01.mkv"),
        "{state}"
    );
}

// --- listings and the argument resolver ---

#[test]
fn list_tags_rows_with_their_root_only_when_there_are_several() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (anime, shows) = (home.join("Anime"), home.join("Shows"));
    touch(&anime.join("Monster/ep01.mkv"));
    touch(&shows.join("Frieren/ep01.mkv"));
    touch(&shows.join("Monster/ep01.mkv"));
    add_root(home, &anime);
    // One root: plain rows.
    let single_dir = testutil::tempdir().unwrap();
    touch(&single_dir.path().join("Anime/Monster/ep01.mkv"));
    add_root(single_dir.path(), &single_dir.path().join("Anime"));
    assert_eq!(
        run_ok(single_dir.path(), &["list"]),
        "Never started:\n  Monster (1 files)\n"
    );

    add_root(home, &shows);
    assert_eq!(
        run_ok(home, &["list"]),
        "Never started:\n  Frieren (1 files)  [Shows]\n  Monster (1 files)  [Anime]\n  Monster (1 files)  [Shows]\n"
    );
    check(
        home,
        &["start"],
        false,
        &format!(
            "Available to start:\n\nAnime\n  1. Monster — Start (1 files)\n\nShows\n  2. Frieren — Start (1 files)\n  3. Monster — Start (1 files)\n{START_TAIL}"
        ),
        "",
    );

    write_quit_entry(home, "entry-a", &anime.join("Monster/ep01.mkv"), 300.0);
    write_quit_entry(home, "entry-b", &shows.join("Frieren/ep01.mkv"), 400.0);
    run_ok(home, &["list"]);
    check(
        home,
        &["resume"],
        false,
        &format!(
            "Anime\n  1. Monster — ep. 1 (05:00)\n\nShows\n  2. Frieren — ep. 1 (06:40)\n{RESUME_TAIL}"
        ),
        "",
    );
}

#[test]
fn list_and_resume_show_positions_and_seasons_like_status() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let root = home.join("Anime");
    let files = [
        root.join("Bleach/Bleach S02E05.mkv"),
        root.join("Dark/Dark - 01.mkv"),
        root.join("Frieren/Frieren - 01.mkv"),
        root.join("Monster/Monster - 01.mkv"),
        root.join("Naruto/Naruto - 01.mkv"),
    ];
    files.iter().for_each(|f| touch(f));
    add_root(home, &root);
    write_quit_entry(home, "e1", &files[0], 190.0); // in progress, S02
    write_quit_entry(home, "e2", &files[1], 754.0); // paused
    write_quit_entry(home, "e3", &files[2], 400.0); // dropped
    write_quit_entry(home, "e4", &files[3], 3725.0); // in progress, over an hour
    run_ok(home, &["list"]);
    run_ok(home, &["pause", "Dark"]);
    run_ok(home, &["drop", "Frieren"]);

    // Position shows for in-progress and paused only.
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Bleach — S02E05 (03:10) (1 files)\n  Monster — ep. 1 (1:02:05) (1 files)\n\nPaused:\n  Dark — ep. 1 (12:34) (1 files)\n\nDropped:\n  Frieren — ep. 1 (1 files)\n\nNever started:\n  Naruto (1 files)\n"
    );
    check(
        home,
        &["resume"],
        false,
        &format!("  1. Bleach — S02E05 (03:10)\n  2. Monster — ep. 1 (1:02:05)\n{RESUME_TAIL}"),
        "",
    );
}

#[test]
fn episode_labels_show_the_season_only_past_season_one() {
    // (file under the series, status line, resume line)
    let cases = [
        (
            "[Judas] Bakuman - S02E01.mkv",
            "Bakuman — S02E01 (03:44)\n",
            "→ Resuming \"Bakuman\" — Season 2, Episode 1 (03:44)\n  → [Judas] Bakuman - S02E01.mkv\n",
        ),
        (
            "[Judas] Bakuman - S01E01.mkv",
            "Bakuman — ep. 1 (03:44)\n",
            "→ Resuming \"Bakuman\" — episode 1 (03:44)\n  → [Judas] Bakuman - S01E01.mkv\n",
        ),
        (
            "[Judas] Bakuman - 01.mkv",
            "Bakuman — ep. 1 (03:44)\n",
            "→ Resuming \"Bakuman\" — episode 1 (03:44)\n  → [Judas] Bakuman - 01.mkv\n",
        ),
        (
            "Season 1/Bakuman - 05.mkv",
            "Bakuman — ep. 5 (03:44)\n",
            "→ Resuming \"Bakuman\" — episode 5 (03:44)\n  → Season 1/Bakuman - 05.mkv\n",
        ),
    ];
    for (file, status, resume) in cases {
        let home_dir = testutil::tempdir().unwrap();
        let home = home_dir.path();
        let path = home.join("Anime/Bakuman").join(file);
        touch(&path);
        add_root(home, &home.join("Anime"));
        write_quit_entry(home, "entry-1", &path, 224.0);
        assert_eq!(run_ok(home, &["status"]), status, "{file}");
        assert_eq!(run_ok(home, &["resume", "Bakuman"]), resume, "{file}");
    }
}

#[test]
fn start_and_resume_resolve_names_roots_and_flags() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(
        home,
        &[
            ("anime", &["Monster", "Naruto"]),
            ("re", &["Bleach"]),
            ("tv-series", &["Dark"]),
            ("empty", &[]),
        ],
    );
    let start_re = format!("Available to start:\n\n  1. Bleach — Start (1 files)\n{START_TAIL}");
    let start_one = "→ Starting \"Bleach\" — episode 1 (00:00)\n  → ep01.mkv\n";
    let before = snapshot(home);

    // A root's folder name (or `--root`, as typed or with `~`) scopes the listing without tags.
    check(home, &["start", "re"], false, &start_re, "");
    check(home, &["start", "--root", &roots[1]], false, &start_re, "");
    check(home, &["start", "--root", "~/re"], false, &start_re, "");
    // A series name that is no root's folder still plays the series.
    check(home, &["start", "Bleach"], true, start_one, "");
    assert_eq!(snapshot(home), before);
}

#[test]
fn start_and_resume_report_unresolvable_scopes_and_change_nothing() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(
        home,
        &[("anime", &["Monster"]), ("re", &["Bleach"]), ("empty", &[])],
    );
    watch(home, "e1", &roots[0], "Monster", 300.0);
    let before = snapshot(home);
    let unknown = "error: no tracked series or root named \"nope\" — run `tsuzuki list` to see tracked series\n";

    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec!["start", "--root", "/nowhere"], "error: not a tracked root: /nowhere\n".into()),
        (vec!["start", "nope"], unknown.into()),
        (vec!["resume", "nope"], unknown.into()),
        // Case-sensitive.
        (
            vec!["start", "RE"],
            "error: no tracked series or root named \"RE\" — run `tsuzuki list` to see tracked series\n".into(),
        ),
        (vec!["start", "empty"], "error: nothing to start in empty\n".into()),
        // Never falls through to `start`.
        (vec!["resume", "re"], "error: nothing in progress in re\n".into()),
    ];
    for (args, stderr) in cases {
        check(home, &args, false, "", &stderr);
        assert_eq!(snapshot(home), before, "{args:?}");
    }

    // Nothing to do is not an error without an argument.
    let home_dir = testutil::tempdir().unwrap();
    library(home_dir.path(), &[("empty", &[])]);
    check(home_dir.path(), &["start"], true, "Nothing to start.\n", "");
}

#[test]
fn a_root_in_progress_everywhere_errors_and_a_single_resume_plays_without_a_prompt() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(
        home,
        &[("anime", &["Monster", "Naruto"]), ("re", &["Bleach"])],
    );
    watch(home, "e1", &roots[0], "Monster", 300.0);
    watch(home, "e2", &roots[0], "Naruto", 310.0);
    watch(home, "e3", &roots[1], "Bleach", 320.0);
    let before = snapshot(home);

    check(
        home,
        &["start", "re"],
        false,
        "",
        "error: nothing to start in re\n",
    );
    assert_eq!(snapshot(home), before);

    // A root with several in progress lists them; with exactly one it plays it.
    check(
        home,
        &["resume", "anime"],
        false,
        &format!("  1. Monster — ep. 1 (05:00)\n  2. Naruto — ep. 1 (05:10)\n{RESUME_TAIL}"),
        "",
    );
    let bleach = "→ Resuming \"Bleach\" — episode 1 (05:20)\n  → ep01.mkv\n";
    check(home, &["resume", "re"], true, bleach, "");
    check(home, &["resume", "--root", &roots[1]], true, bleach, "");
}

#[test]
fn a_name_shared_by_a_series_and_a_root_or_by_two_roots_is_ambiguous_until_scoped() {
    // A series and a root folder share the name "re".
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(home, &[("anime", &["re", "Monster"]), ("re", &["Bleach"])]);
    let before = snapshot(home);
    for verb in ["start", "resume"] {
        check(
            home,
            &[verb, "re"],
            false,
            "",
            &format!(
                "✗ \"re\" is both a series and a root folder name\n  → tsuzuki {verb} --root {}\n  → tsuzuki {verb} \"re\" --root {}\n",
                roots[1], roots[0]
            ),
        );
    }
    assert_eq!(snapshot(home), before);
    // Each printed re-invocation does what it says.
    check(
        home,
        &["start", "--root", &roots[1]],
        false,
        &format!("Available to start:\n\n  1. Bleach — Start (1 files)\n{START_TAIL}"),
        "",
    );
    check(
        home,
        &["start", "re", "--root", &roots[0]],
        true,
        "→ Starting \"re\" — episode 1 (00:00)\n  → ep01.mkv\n",
        "",
    );

    // Two roots share a folder name.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(home, &[("a/anime", &["Monster"]), ("b/anime", &["Naruto"])]);
    let before = snapshot(home);
    check(
        home,
        &["start", "anime"],
        false,
        "",
        &format!(
            "✗ \"anime\" is ambiguous — 2 tracked roots share that folder name\n  → tsuzuki start --root {}\n  → tsuzuki start --root {}\n",
            roots[0], roots[1]
        ),
    );
    assert_eq!(snapshot(home), before);
    check(
        home,
        &["start", "--root", &roots[1]],
        false,
        &format!("Available to start:\n\n  1. Naruto — Start (1 files)\n{START_TAIL}"),
        "",
    );
    // A series name under two roots plays with `--root`.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(home, &[("a", &["Monster"]), ("b", &["Monster"])]);
    check(
        home,
        &["start", "Monster", "--root", &roots[1]],
        true,
        "→ Starting \"Monster\" — episode 1 (00:00)\n  → ep01.mkv\n",
        "",
    );
}

#[test]
fn bare_resume_falls_through_to_start_and_a_non_tty_picker_never_hangs() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    library(home, &[("anime", &["Monster", "Naruto"])]);
    // Nothing in progress: `resume` offers what can be started.
    check(
        home,
        &["resume"],
        false,
        &format!(
            "Available to start:\n\n  1. Monster — Start (1 files)\n  2. Naruto — Start (1 files)\n{START_TAIL}"
        ),
        "",
    );
    // Several in progress: it lists them and exits non-zero rather than pick one.
    let root = home.join("anime");
    watch(home, "a", root.to_str().unwrap(), "Monster", 300.0);
    watch(home, "b", root.to_str().unwrap(), "Naruto", 400.0);
    let before = snapshot(home);
    check(
        home,
        &["resume"],
        false,
        &format!("  1. Monster — ep. 1 (05:00)\n  2. Naruto — ep. 1 (06:40)\n{RESUME_TAIL}"),
        "",
    );
    assert_eq!(snapshot(home), before);
}

// --- root layouts ---

#[test]
fn a_root_nested_in_another_is_only_ever_a_root() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let roots = library(
        home,
        &[("anime", &["Monster"]), ("anime/rewatch", &["Bleach"])],
    );
    touch(&home.join("anime/rewatch/Bleach/ep02.mkv"));
    let before = snapshot(home);
    let no_series =
        "error: no tracked series named \"rewatch\" — run `tsuzuki list` to see tracked series\n";

    // start/resume scope to it; never "both a series and a root".
    check(
        home,
        &["start", "rewatch"],
        false,
        &format!("Available to start:\n\n  1. Bleach — Start (2 files)\n{START_TAIL}"),
        "",
    );
    assert!(!stdout_of(&run(home, &["start"])).contains("rewatch —"));
    // pause, drop and sync link never see it as a series, with or without --root.
    for args in [
        vec!["pause", "rewatch"],
        vec!["pause", "rewatch", "--root", &roots[0]],
        vec!["drop", "rewatch"],
        vec!["drop", "rewatch", "--root", &roots[0]],
        vec!["sync", "link", "rewatch", "--mal-id", "1"],
        vec![
            "sync", "link", "rewatch", "--mal-id", "1", "--root", &roots[0],
        ],
    ] {
        check(home, &args, false, "", no_series);
    }
    check(
        home,
        &["exclude", "rewatch", "--root", &roots[0]],
        false,
        "",
        "error: cannot exclude \"rewatch\" — it's a tracked root. To untrack it, remove it from [roots] paths in config.toml.\n",
    );
    // A path inside the nested root is excluded through it, not its parent.
    check(
        home,
        &["exclude", "rewatch/Bleach/ep01.mkv", "--root", &roots[0]],
        false,
        "",
        &format!(
            "error: cannot exclude \"rewatch/Bleach/ep01.mkv\" — it's inside the tracked root {r}. Use --root {r} with the path relative to it.\n",
            r = roots[1]
        ),
    );
    assert_eq!(snapshot(home), before);

    run_ok(home, &["exclude", "Bleach/ep01.mkv", "--root", &roots[1]]);
    check(
        home,
        &["start", "rewatch"],
        false,
        &format!("Available to start:\n\n  1. Bleach — Start (1 files)\n{START_TAIL}"),
        "",
    );
}

#[test]
fn a_played_file_is_attributed_to_its_root_under_every_root_layout() {
    let played = |home: &Path, roots: &[String], file: &Path| -> String {
        for root in roots {
            run_ok(home, &["add", root]);
        }
        write_quit_entry(home, "entry", file, 300.0);
        run_ok(home, &["list"])
    };
    let one_in_progress = "In progress:\n  Monster — ep. 1 (05:00) (1 files)\n";

    // Added child-first, nested: each series is listed under its own root.
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("anime/Monster/ep01.mkv"));
    touch(&home.join("anime/rewatch/Bleach/ep01.mkv"));
    let roots =
        [home.join("anime/rewatch"), home.join("anime")].map(|r| r.to_str().unwrap().to_string());
    assert_eq!(
        played(home, &roots, &home.join("anime/rewatch/Bleach/ep01.mkv")),
        "In progress:\n  Bleach — ep. 1 (05:00) (1 files)  [rewatch]\n\nNever started:\n  Monster (1 files)  [anime]\n"
    );

    // A root stored through a symlink matches the real path mpv logs. The
    // reverse is not followed: a symlink outside every root is never resolved,
    // so a stored real root does not match a play logged through an alias of it.
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("real/Monster/ep01.mkv"));
    std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
    let link = home.join("link").to_str().unwrap().to_string();
    assert_eq!(
        played(home, &[link], &home.join("real/Monster/ep01.mkv")),
        one_in_progress
    );
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("real/Monster/ep01.mkv"));
    std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
    let real = home.join("real").to_str().unwrap().to_string();
    assert_eq!(
        played(home, &[real], &home.join("link/Monster/ep01.mkv")),
        "Never started:\n  Monster (1 files)\n"
    );

    // A root stored with a trailing slash.
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("a/Monster/ep01.mkv"));
    let slash = format!("{}/", home.join("a").display());
    assert_eq!(
        played(home, &[slash], &home.join("a/Monster/ep01.mkv")),
        one_in_progress
    );

    // A symlinked series folder is tracked like a real one.
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    let anime = home.join("Anime");
    touch(&anime.join("RealShow/ep01.mkv"));
    touch(&home.join("Storage/LinkedReal/ep01.mkv"));
    std::os::unix::fs::symlink(home.join("Storage/LinkedReal"), anime.join("LinkedShow")).unwrap();
    add_root(home, &anime);
    let list = run_ok(home, &["list"]);
    assert!(
        list.contains("RealShow") && list.contains("LinkedShow"),
        "{list}"
    );
    write_quit_entry(home, "entry", &anime.join("LinkedShow/ep01.mkv"), 400.0);
    assert!(run_ok(home, &["list"]).starts_with("In progress:\n  LinkedShow"));
}

#[test]
fn commands_skip_a_vanished_root_and_a_dangling_series_link_and_keep_the_rest() {
    // A drive that is unplugged or unmounted, and a series link whose target is gone.
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("Anime/Monster/ep01.mkv"));
    std::os::unix::fs::symlink(home.join("Unplugged/Gone"), home.join("Anime/Gone")).unwrap();
    touch(&home.join("Away/Bleach/ep01.mkv"));
    add_root(home, &home.join("Anime"));
    run_ok(home, &["add", home.join("Away").to_str().unwrap()]);
    write_quit_entry(home, "gone", &home.join("Unplugged/Gone/ep01.mkv"), 300.0);
    write_quit_entry(home, "monster", &home.join("Anime/Monster/ep01.mkv"), 300.0);
    fs::remove_dir_all(home.join("Away")).unwrap();

    assert_eq!(run_ok(home, &["status"]), "Monster — ep. 1 (05:00)\n");
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Monster — ep. 1 (05:00) (1 files)\n"
    );
}

#[test]
fn an_eof_completes_only_the_played_series_under_every_root_layout() {
    let finished = |home: &Path, roots: &[String], file: &Path| -> String {
        for root in roots {
            run_ok(home, &["add", root]);
        }
        eof(home, "log-1", file);
        run_ok(home, &["list"])
    };

    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("anime/Monster/ep01.mkv"));
    touch(&home.join("anime/rewatch/Bleach/ep01.mkv"));
    let roots =
        [home.join("anime"), home.join("anime/rewatch")].map(|r| r.to_str().unwrap().to_string());
    assert_eq!(
        finished(home, &roots, &home.join("anime/rewatch/Bleach/ep01.mkv")),
        "Completed:\n  Bleach (1 files)  [rewatch]\n\nNever started:\n  Monster (1 files)  [anime]\n"
    );

    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("real/Monster/ep01.mkv"));
    std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
    let link = home.join("link").to_str().unwrap().to_string();
    assert_eq!(
        finished(home, &[link], &home.join("real/Monster/ep01.mkv")),
        "Completed:\n  Monster (1 files)\n"
    );

    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    touch(&home.join("a/Monster/ep01.mkv"));
    let slash = format!("{}/", home.join("a").display());
    assert_eq!(
        finished(home, &[slash], &home.join("a/Monster/ep01.mkv")),
        "Completed:\n  Monster (1 files)\n"
    );
}

// --- sync exclude ---

#[test]
fn sync_exclude_keeps_series_and_roots_out_of_sync_without_touching_tracking() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (root_a, root_b) = (home.join("Anime"), home.join("Movies"));
    let files = [
        root_a.join("Monster/ep01.mkv"),
        root_a.join("Naruto/ep01.mkv"),
        root_b.join("Akira/ep01.mkv"),
    ];
    files.iter().for_each(|f| touch(f));
    add_root(home, &root_a);
    add_root(home, &root_b);
    for (i, f) in files.iter().enumerate() {
        write_quit_entry(home, &format!("e{i}"), f, 300.0);
    }
    let tracking = run_ok(home, &["list"]);
    let state = snapshot(home).1;

    let reaches_login = |home: &Path| stderr_of(&run(home, &["sync"])).contains(NO_LOGIN);
    check(
        home,
        &["sync", "exclude", "Monster"],
        true,
        "✓ \"Monster\" — excluded from sync\n",
        "",
    );
    check(
        home,
        &["sync", "exclude", "Monster"],
        true,
        "✓ \"Monster\" — already excluded from sync\n",
        "",
    );
    assert!(reaches_login(home), "Naruto and Akira are still eligible");
    check(
        home,
        &["sync", "exclude", "Anime"],
        true,
        "✓ Anime (root) — excluded from sync\n",
        "",
    );
    assert!(
        reaches_login(home),
        "Movies is a different root: Akira stays eligible"
    );
    run_ok(home, &["sync", "exclude", "Movies"]);
    assert_eq!(run_ok(home, &["sync"]).trim(), "Nothing eligible to sync.");

    // Local tracking is untouched, and the config records exactly the three entries.
    assert_eq!(run_ok(home, &["list"]), tracking);
    assert_eq!(snapshot(home).1, state);
    let expected = format!(
        "[[sync_exclusions]]\nroot = \"{a}\"\nseries = \"Monster\"\n\n[[sync_exclusions]]\nroot = \"{a}\"\n\n[[sync_exclusions]]\nroot = \"{b}\"\n",
        a = root_a.display(),
        b = root_b.display()
    );
    assert!(snapshot(home).0.contains(&expected));
}

#[test]
fn sync_exclude_errors_change_nothing_and_do_not_block_the_good_targets() {
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (root_a, root_b) = (home.join("Anime"), home.join("More/Anime"));
    touch(&root_a.join("Overlap/ep01.mkv"));
    touch(&root_b.join("Overlap/ep01.mkv"));
    touch(&root_a.join("Monster/ep01.mkv"));
    add_root(home, &root_a);
    add_root(home, &root_b);
    let before = snapshot(home);

    let ambiguous = run(home, &["sync", "exclude", "Overlap"]);
    assert!(!ambiguous.status.success());
    assert!(stderr_of(&ambiguous).contains("is ambiguous"));
    assert!(stderr_of(&ambiguous).contains("tsuzuki sync exclude \"Overlap\" --root"));
    let shared = run(home, &["sync", "exclude", "Anime"]);
    assert!(!shared.status.success());
    assert!(stderr_of(&shared).contains("2 tracked roots share that folder name"));
    check(
        home,
        &["sync", "exclude", "Nope"],
        false,
        "",
        "error: no tracked series or root named \"Nope\" — run `tsuzuki list` to see tracked series\n",
    );
    check(
        home,
        &["sync", "exclude", "--root", "/nowhere"],
        false,
        "",
        "error: not a tracked root: /nowhere\n",
    );
    let usage = run(home, &["sync", "exclude"]);
    assert!(!usage.status.success() && stderr_of(&usage).contains("Usage"));
    assert_eq!(snapshot(home), before);

    // One bad target fails the run; the good one is still recorded.
    let mixed = run(home, &["sync", "exclude", "Nope", "Monster"]);
    assert!(!mixed.status.success());
    assert_eq!(stdout_of(&mixed), "✓ \"Monster\" — excluded from sync\n");
    // `--root` picks one of two same-named series; bare `--root` excludes the root.
    check(
        home,
        &[
            "sync",
            "exclude",
            "Overlap",
            "--root",
            root_b.to_str().unwrap(),
        ],
        true,
        "✓ \"Overlap\" — excluded from sync\n",
        "",
    );
    check(
        home,
        &["sync", "exclude", "--root", root_a.to_str().unwrap()],
        true,
        "✓ Anime (root) — excluded from sync\n",
        "",
    );
    let expected = format!(
        "[[sync_exclusions]]\nroot = \"{a}\"\nseries = \"Monster\"\n\n[[sync_exclusions]]\nroot = \"{b}\"\nseries = \"Overlap\"\n\n[[sync_exclusions]]\nroot = \"{a}\"\n",
        a = root_a.display(),
        b = root_b.display()
    );
    assert!(snapshot(home).0.contains(&expected));
}

#[test]
fn sync_exclude_resolves_nested_symlinked_and_name_clashing_roots_as_a_root() {
    // A nested root is excluded as a root, never as a series of its parent.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (outer, nested) = (home.join("Anime"), home.join("Anime/Specials"));
    touch(&outer.join("Monster/ep01.mkv"));
    touch(&nested.join("Gintama/ep01.mkv"));
    add_root(home, &outer);
    add_root(home, &nested);
    let before = snapshot(home);
    check(
        home,
        &[
            "sync",
            "exclude",
            "Specials",
            "--root",
            outer.to_str().unwrap(),
        ],
        false,
        "",
        "error: no tracked series named \"Specials\" — run `tsuzuki list` to see tracked series\n",
    );
    assert_eq!(snapshot(home), before);
    check(
        home,
        &["sync", "exclude", "Specials"],
        true,
        "✓ Specials (root) — excluded from sync\n",
        "",
    );
    let config = snapshot(home).0;
    assert!(config.contains(&format!(
        "[[sync_exclusions]]\nroot = \"{}\"\n",
        nested.display()
    )));
    assert!(!config.contains("series ="));

    // A series entry after its root's entry records both.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    touch(&home.join("Anime/Monster/ep01.mkv"));
    add_root(home, &home.join("Anime"));
    run_ok(home, &["sync", "exclude", "Anime"]);
    run_ok(home, &["sync", "exclude", "Monster"]);
    assert_eq!(snapshot(home).0.matches("[[sync_exclusions]]").count(), 2);

    // Through a symlinked root: stored as typed, and it matches that root's records.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (real, link) = (home.join("real"), home.join("Shows"));
    touch(&real.join("Monster/ep01.mkv"));
    std::os::unix::fs::symlink(&real, &link).unwrap();
    add_root(home, &link);
    write_quit_entry(home, "m", &link.join("Monster/ep01.mkv"), 300.0);
    run_ok(home, &["list"]);
    check(
        home,
        &[
            "sync",
            "exclude",
            "Monster",
            "--root",
            real.to_str().unwrap(),
        ],
        true,
        "✓ \"Monster\" — excluded from sync\n",
        "",
    );
    assert!(snapshot(home).0.contains(&format!(
        "[[sync_exclusions]]\nroot = \"{}\"\nseries = \"Monster\"\n",
        link.display()
    )));
    assert_eq!(run_ok(home, &["sync"]).trim(), "Nothing eligible to sync.");

    // A name shared by a series and a root gets scoped hints.
    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (root_a, root_b) = (home.join("Anime"), home.join("Other/Monster"));
    touch(&root_a.join("Monster/ep01.mkv"));
    touch(&root_b.join("Show/ep01.mkv"));
    add_root(home, &root_a);
    add_root(home, &root_b);
    let before = snapshot(home);
    let out = run(home, &["sync", "exclude", "Monster"]);
    assert!(!out.status.success());
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("\"Monster\" is both a series and a root folder name"),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("tsuzuki sync exclude --root {}", root_b.display())));
    assert!(stderr.contains(&format!(
        "tsuzuki sync exclude \"Monster\" --root {}",
        root_a.display()
    )));
    assert_eq!(snapshot(home), before);
}

#[test]
fn a_loose_video_under_a_root_is_a_one_episode_series_that_lists_and_resumes() {
    let dir = testutil::tempdir().unwrap();
    let home = dir.path();
    let anime = home.join("anime");
    touch(&anime.join("Show/ep01.mkv"));
    touch(&anime.join("Movie.mkv"));
    touch(&anime.join("Other.mkv"));
    touch(&anime.join("notes.txt"));
    touch(&home.join("storage/Real.mkv"));
    std::os::unix::fs::symlink(home.join("storage/Real.mkv"), anime.join("Linked.mkv")).unwrap();
    add_root(home, &anime);

    // A video file is a series named verbatim; other files are not.
    assert_eq!(
        run_ok(home, &["list"]),
        "Never started:\n  Linked.mkv\n  Movie.mkv\n  Other.mkv\n  Show (1 files)\n"
    );

    // mpv logged the file as typed, through the link and directly.
    write_quit_entry(home, "e1", &anime.join("Linked.mkv"), 300.0);
    write_quit_entry(home, "e2", &anime.join("Movie.mkv"), 600.0);
    write_quit_entry(home, "e3", &anime.join("notes.txt"), 600.0);
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Linked.mkv (05:00)\n  Movie.mkv (10:00)\n\nNever started:\n  Other.mkv\n  Show (1 files)\n"
    );
    assert_eq!(
        run_ok(home, &["resume", "Movie.mkv"]),
        "→ Resuming \"Movie.mkv\" (10:00)\n"
    );
    assert_eq!(
        run_ok(home, &["start", "Other.mkv"]),
        "→ Starting \"Other.mkv\" (00:00)\n"
    );
    run_ok(home, &["pause", "Movie.mkv"]);
    assert_eq!(
        run_ok(home, &["list"]),
        "In progress:\n  Linked.mkv (05:00)\n\nPaused:\n  Movie.mkv (10:00)\n\nNever started:\n  Other.mkv\n  Show (1 files)\n"
    );
}
