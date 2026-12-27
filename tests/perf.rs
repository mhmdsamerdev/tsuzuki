//! Opt-in speed benchmark: everyday commands against a large library and a
//! large mpv-log, timed on the real release binary. Warm and cold-cache runs
//! are separate tests with separate budgets, so a regression names which grew.
//!
//! A third test, `perf_access`, counts no time: it lists the paths each command
//! touches (via `strace`) and fails on any lookup of a file that command has no
//! business with. Wall time on a fast disk can't see that cost, but a library
//! or play history on a spun-down HDD, NAS or autofs mount pays for each lookup.
//!
//! Warm: `cargo test --release --test perf perf_warm -- --ignored --nocapture`
//! Cold: `sudo -v && cargo test --release --test perf perf_cold -- --ignored --nocapture`
//! (the cold test drops the OS caches through `sudo -n`).
//! Access: `cargo test --release --test perf perf_access -- --ignored --nocapture`

#[path = "../src/testutil.rs"]
mod testutil;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Upper bound for every warm command's median. The slowest measured was
/// ~57 ms (`list`, NVMe laptop, btrfs); the same machine drifted up to ~1.75×
/// between runs on unchanged code, so this leaves that much headroom while
/// still failing on the older ~80-220 ms behavior.
const WARM_BUDGET: Duration = Duration::from_millis(100);

/// Upper bound for every cold-cache command's median, on the project's disk.
/// The slowest measured was ~185 ms; the code before the log was read in
/// parallel and outside-root entries skipped measured 317-367 ms. This
/// fixture is NVMe: a library on a spun-down HDD is dominated by wake-up and
/// seeks, which this test can't show.
const COLD_BUDGET: Duration = Duration::from_millis(250);

const WARM_RUNS: usize = 9;
const COLD_RUNS: usize = 5;

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tsuzuki"))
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

/// Runs `tsuzuki <args>` and asserts its exit code.
fn run_expecting(home: &Path, args: &[&str], code: i32) -> Output {
    let output = run(home, args);
    assert_eq!(
        output.status.code(),
        Some(code),
        "`tsuzuki {}`\nstdout: {}\nstderr: {}",
        args.join(" "),
        stdout_of(&output),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn touch(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::File::create(path).unwrap();
}

/// A series folder of `ep01.mkv` .. `ep24.mkv`.
fn series(dir: &Path) {
    for ep in 1..=24 {
        touch(&dir.join(format!("ep{ep:02}.mkv")));
    }
}

/// Pins `[mpv]` to a custom `true` with no script to check, so `resume`/`start`
/// never spawn a real mpv.
fn bypass_real_mpv(home: &Path) {
    let path = home.join(".config/tsuzuki/config.toml");
    let original = fs::read_to_string(&path).unwrap();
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

/// One `tsuzuki.lua` quit entry (no duration) at `position_seconds`, in the
/// native log dir.
fn quit_entry(home: &Path, entry_name: &str, source_file: &Path, position_seconds: f64) {
    quit_entry_in(
        &home.join(".local/share/tsuzuki/mpv-log"),
        entry_name,
        source_file,
        position_seconds,
    );
}

fn quit_entry_in(dir: &Path, entry_name: &str, source_file: &Path, position_seconds: f64) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(entry_name);
    fs::write(
        &path,
        format!(
            "# {}\nduration=\nposition={position_seconds:.6}\nreason=quit\n",
            source_file.display()
        ),
    )
    .unwrap();
    // An hour old: an entry from the second its record is written counts as new
    // again, so every later command would look its file up.
    let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(an_hour_ago).unwrap();
}

/// Where Flatpak mpv logs.
const FLATPAK_LOG: &str = ".var/app/io.mpv.Mpv/data/tsuzuki/mpv-log";

/// Two tracked roots (`Anime`, added with a trailing slash, and the nested
/// `Anime/[RE]`), 173 series of 24 files (one symlinked in from outside, one
/// with symlinked season folders, one with symlinked episode files), and 5 300
/// mpv-log entries, 1 000 of them in the Flatpak log dir. 3 800 are for files
/// outside every root: 3 500 in a deep `Archive` tree (the files exist, like a
/// play history on another disk) and 300 under `Unplugged`, which doesn't
/// exist (a drive that is gone). 68 series end up in progress.
fn large_library(home: &Path) {
    let anime = home.join("Anime");
    let rewatches = anime.join("[RE]");
    for i in 1..=150 {
        series(&anime.join(format!("Series {i:03}")));
    }
    for i in 1..=20 {
        series(&rewatches.join(format!("Rewatch {i:02}")));
    }
    let outside = home.join("Elsewhere/Linked Show");
    series(&outside);
    std::os::unix::fs::symlink(&outside, anime.join("Linked Show")).unwrap();

    // A real series folder holding a symlinked season folder, and one whose
    // episode files are symlinks, both into storage outside every root.
    let storage = home.join("Storage");
    series(&storage.join("Season Links S01"));
    fs::create_dir_all(anime.join("Season Links")).unwrap();
    std::os::unix::fs::symlink(
        storage.join("Season Links S01"),
        anime.join("Season Links/S01"),
    )
    .unwrap();
    series(&storage.join("Episode Links"));
    fs::create_dir_all(anime.join("Episode Links")).unwrap();
    for ep in 1..=24 {
        let name = format!("ep{ep:02}.mkv");
        std::os::unix::fs::symlink(
            storage.join("Episode Links").join(&name),
            anime.join("Episode Links").join(&name),
        )
        .unwrap();
    }

    let anime_with_slash = format!("{}/", anime.display());
    run_expecting(home, &["add", &anime_with_slash], 0);
    run_expecting(home, &["add", rewatches.to_str().unwrap()], 0);
    bypass_real_mpv(home);

    // Series 001-060 are watched to ep. 10; 061-150 only have noise readings.
    for i in 1..=150 {
        let position = if i <= 60 { 300.0 } else { 30.0 };
        for ep in 1..=10 {
            let file = anime.join(format!("Series {i:03}/ep{ep:02}.mkv"));
            quit_entry(home, &format!("s{i:03}e{ep:02}"), &file, position);
        }
    }
    quit_entry(home, "linked", &anime.join("Linked Show/ep03.mkv"), 300.0);
    quit_entry(
        home,
        "season",
        &anime.join("Season Links/S01/ep04.mkv"),
        300.0,
    );
    quit_entry(
        home,
        "episode",
        &anime.join("Episode Links/ep05.mkv"),
        300.0,
    );
    for i in 1..=5 {
        let file = rewatches.join(format!("Rewatch {i:02}/ep02.mkv"));
        quit_entry(home, &format!("r{i:02}"), &file, 300.0);
    }
    for n in 0..3_494 {
        let file = home.join(format!(
            "Archive/Home/Trip {:02}/Videos/clip{n:04}.mkv",
            n / 100
        ));
        touch(&file);
        let entry = format!("u{n:04}");
        if n < 1_000 {
            let dir = home.join(FLATPAK_LOG);
            quit_entry_in(&dir, &entry, &file, 300.0);
        } else {
            quit_entry(home, &entry, &file, 300.0);
        }
    }
    for n in 0..300 {
        let file = home.join(format!("Unplugged/Disk/old{n:03}.mkv"));
        quit_entry(home, &format!("g{n:03}"), &file, 300.0);
    }
}

/// The measured commands and their exit codes.
const COMMANDS: [(&[&str], i32); 7] = [
    (&["list"], 0),
    (&["status"], 0),
    // Several in progress and no TTY: lists them and exits non-zero.
    (&[], 1),
    (&["resume", "Series 003"], 0),
    (&["start", "Series 100"], 0),
    (&["pause", "Series 001"], 0),
    (&["drop", "Series 002"], 0),
];

fn label(args: &[&str]) -> String {
    if args.is_empty() {
        "tsuzuki".to_string()
    } else {
        args.join(" ")
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// Median wall time of `WARM_RUNS` runs after one warm-up.
fn warm_median_time(home: &Path, args: &[&str], code: i32) -> Duration {
    run_expecting(home, args, code);
    median(
        (0..WARM_RUNS)
            .map(|_| {
                let start = Instant::now();
                run_expecting(home, args, code);
                start.elapsed()
            })
            .collect(),
    )
}

/// Drops the page, dentry and inode caches, so the next run starts cold.
fn drop_caches() {
    let status = Command::new("sudo")
        .args(["-n", "sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"])
        .status()
        .expect("failed to spawn sudo");
    assert!(
        status.success(),
        "dropping caches needs passwordless sudo; run `sudo -v` first"
    );
}

/// Median wall time of `COLD_RUNS` runs, each right after a cache drop.
fn cold_median_time(home: &Path, args: &[&str], code: i32) -> Duration {
    median(
        (0..COLD_RUNS)
            .map(|_| {
                drop_caches();
                let start = Instant::now();
                run_expecting(home, args, code);
                start.elapsed()
            })
            .collect(),
    )
}

/// The large library under the project's target dir: a real disk, unlike
/// `/tmp` (tmpfs), so dropped caches make the next run truly cold.
fn large_library_fixture() -> testutil::TempDir {
    if cfg!(debug_assertions) {
        panic!("debug timings are meaningless; run with --release");
    }
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(base).unwrap();
    let home_dir = testutil::tempdir_in(base).unwrap();
    let home = home_dir.path();
    large_library(home);

    let mut expected = String::from(
        "Episode Links — ep. 5 (05:00)\nLinked Show — ep. 3 (05:00)\nSeason Links — ep. 4 (05:00)\n",
    );
    for i in 1..=60 {
        expected.push_str(&format!("Series {i:03} — ep. 10 (05:00)\n"));
    }
    for i in 1..=5 {
        expected.push_str(&format!("Rewatch {i:02} — ep. 2 (05:00)\n"));
    }
    expected.push_str("\nRunning `tsuzuki` bare will prompt among these.\n");
    assert_eq!(stdout_of(&run_expecting(home, &["status"], 0)), expected);
    home_dir
}

/// Prints one `kind` table and asserts every median is within `budget`.
fn assert_within_budget(
    kind: &str,
    home: &Path,
    budget: Duration,
    time: fn(&Path, &[&str], i32) -> Duration,
) {
    let mut over = Vec::new();
    for (args, code) in COMMANDS {
        let median = time(home, args, code);
        let label = label(args);
        println!(
            "{kind:<5} {label:<20} {:>8.1} ms  (budget {} ms)",
            median.as_secs_f64() * 1000.0,
            budget.as_millis()
        );
        if median > budget {
            over.push(format!("{label}: {median:?}"));
        }
    }
    assert!(
        over.is_empty(),
        "{kind} over the {budget:?} budget: {over:?}"
    );
}

#[test]
#[ignore = "timing; run in release: cargo test --release --test perf perf_warm -- --ignored --nocapture"]
fn perf_warm_large_library_every_command_stays_under_budget() {
    let home_dir = large_library_fixture();
    assert_within_budget("warm", home_dir.path(), WARM_BUDGET, warm_median_time);
}

#[test]
#[ignore = "timing, drops OS caches via sudo; run in release: sudo -v && cargo test --release --test perf perf_cold -- --ignored --nocapture"]
fn perf_cold_large_library_every_command_stays_under_budget() {
    let home_dir = large_library_fixture();
    assert_within_budget("cold", home_dir.path(), COLD_BUDGET, cold_median_time);
}

/// A `tsuzuki <args>` run under `strace`, with every path it looked up and the
/// trace line of that lookup. Programs in `home/bin` come first on `PATH`.
#[cfg(target_os = "linux")]
fn traced(home: &Path, args: &[&str]) -> (Output, Vec<(std::path::PathBuf, String)>) {
    let trace = home.join("strace.out");
    let mut path = home.join("bin").into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let output = Command::new("strace")
        .args(["-f", "-e", "trace=%file", "-o"])
        .arg(&trace)
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_tsuzuki"))
        .args(args)
        .env("HOME", home)
        .env("PATH", path)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .expect("failed to spawn strace; run inside nix-shell");
    assert!(
        output.status.code().is_some(),
        "strace failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = fs::read_to_string(&trace).unwrap();
    let lookups = text
        .lines()
        .filter_map(|line| {
            let rest = &line[line.find('"')? + 1..];
            let path = std::path::PathBuf::from(&rest[..rest.find('"')?]);
            Some((path, line.to_string()))
        })
        .collect();
    (output, lookups)
}

/// Every path a `tsuzuki <args>` run looked up.
#[cfg(target_os = "linux")]
fn touched_paths(home: &Path, args: &[&str]) -> Vec<std::path::PathBuf> {
    let (_, lookups) = traced(home, args);
    lookups.into_iter().map(|(path, _)| path).collect()
}

#[test]
#[ignore = "needs strace; run in release: cargo test --release --test perf perf_access -- --ignored --nocapture"]
#[cfg(target_os = "linux")]
fn perf_access_commands_touch_only_what_they_need() {
    let home_dir = large_library_fixture();
    let home = home_dir.path();

    // Play history from outside every root, on a disk that may be asleep, over
    // the network or gone, must cost no lookup at all.
    let outside = [home.join("Archive"), home.join("Unplugged")];
    // Episodes of a series nothing was played in and no state names: only
    // `list` and `start` show file counts, so no other command walks them.
    let unwalked: Vec<_> = (100..=150)
        .flat_map(|i| (11..=24).map(move |ep| format!("Anime/Series {i:03}/ep{ep:02}.mkv")))
        .map(|rel| home.join(rel))
        .collect();

    let mut failures = std::collections::BTreeSet::new();
    for (args, _) in COMMANDS {
        let touched = touched_paths(home, args);
        let label = label(args);
        let counts_files = matches!(args.first(), Some(&"list" | &"start"));
        for path in &touched {
            if outside.iter().any(|dir| path.starts_with(dir)) {
                failures.insert(format!("{label}: looked up outside-root history {path:?}"));
            }
            if !counts_files && unwalked.contains(path) {
                failures.insert(format!("{label}: walked an unplayed series {path:?}"));
            }
            // Series symlinked out to another disk: their episodes are only
            // looked up by the commands that count files.
            if !counts_files
                && path.extension().is_some_and(|e| e == "mkv")
                && ["Elsewhere", "Storage"]
                    .iter()
                    .any(|dir| path.starts_with(home.join(dir)))
            {
                failures.insert(format!("{label}: walked a symlinked-out series {path:?}"));
            }
        }
        println!("access {label:<20} {:>6} lookups", touched.len());
    }
    assert!(
        failures.is_empty(),
        "{} unneeded lookups, first: {:?}",
        failures.len(),
        failures.iter().take(5).collect::<Vec<_>>()
    );
}

/// A `sync` that finds MAL already up to date must not follow a symlinked
/// series: the drive it points to may be asleep.
#[test]
#[ignore = "needs strace; run in release: cargo test --release --test perf perf_access -- --ignored --nocapture"]
#[cfg(target_os = "linux")]
fn perf_access_sync_with_nothing_to_change_never_follows_a_symlinked_series() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home_dir = testutil::tempdir().unwrap();
    let home = home_dir.path();
    let (anime, storage) = (home.join("Anime"), home.join("Storage"));
    series(&storage.join("Linked Show"));
    fs::create_dir_all(&anime).unwrap();
    let link = anime.join("Linked Show");
    symlink(storage.join("Linked Show"), &link).unwrap();
    run_expecting(home, &["add", anime.to_str().unwrap()], 0);
    quit_entry(home, "linked", &link.join("ep03.mkv"), 300.0);
    assert_eq!(
        stdout_of(&run_expecting(home, &["status"], 0)),
        "Linked Show — ep. 3 (05:00)\n"
    );

    let data = home.join(".local/share/tsuzuki");
    let saved = fs::read_to_string(data.join("state.toml")).unwrap();
    let mut state = saved.replace("mal_links = []\n", "");
    assert_ne!(state, saved, "state.toml must hold an empty mal_links");
    state.push_str(&format!(
        "\n[[mal_links]]\nroot = \"{}\"\nname = \"Linked Show\"\nmal_id = 42\ntotal_episodes = 24\n",
        anime.display()
    ));
    fs::write(data.join("state.toml"), state).unwrap();
    fs::write(
        data.join("mal_token.toml"),
        "access_token = \"a\"\nrefresh_token = \"r\"\nexpires_at = 99999999999\n",
    )
    .unwrap();
    // Stands in for MAL: 2 watched, the same as a cursor on episode 3.
    let curl = home.join("bin/curl");
    fs::create_dir_all(home.join("bin")).unwrap();
    fs::write(
        &curl,
        r#"#!/bin/sh
[ "$1" = --version ] && exit 0
while read -r _; do :; done
printf '%s\nhttps://mal.invalid\n200' '{"id":42,"title":"T","num_episodes":24,"my_list_status":{"status":"watching","num_episodes_watched":2}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();

    let (output, lookups) = traced(home, &["sync"]);

    assert_eq!(
        stdout_of(&output),
        "Sync complete: already up to date\n",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let followed: Vec<_> = lookups
        .iter()
        .filter(|(path, line)| {
            path.starts_with(&storage)
                || (path.starts_with(&link) && *path != link)
                || (*path == link && !line.contains("NOFOLLOW") && !line.contains("readlink"))
        })
        .collect();
    assert!(followed.is_empty(), "followed the link: {followed:#?}");
}
