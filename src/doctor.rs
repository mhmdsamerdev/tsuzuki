//! `tsuzuki doctor [--fix] [--forget-orphans]`: environment health checks.
//!
//! Every check is a pure function over already-resolved inputs (booleans,
//! paths, file contents); the real detection (`dirs::config_dir()`, the
//! `flatpak` subprocess, MAL token refresh) happens in the caller, so checks
//! are testable against a fabricated environment.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::ani_cli::{self, History, TitleProblem};
use crate::config::Config;
use crate::mpv::{self, ChosenBy, Installed, Kind, ResolveError, Target};
use crate::roots;
use crate::series;
use crate::state::State;

/// The mpv script embedded at compile time, so `--fix` can install it
/// from a distributed binary and detect drift against it.
pub const BUNDLED_SCRIPT: &str = include_str!("../contrib/mpv/tsuzuki.lua");

/// A check's severity. `Warn` is informational; `Fail` is actionable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

/// One check's result: a short label, a level and message, and an optional
/// `action` (the single next step that resolves the check). No implementation
/// detail such as paths or counts.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckResult {
    pub label: String,
    pub level: Level,
    pub message: String,
    pub action: Option<String>,
}

impl CheckResult {
    pub fn ok(label: impl Into<String>, message: impl Into<String>) -> Self {
        CheckResult {
            label: label.into(),
            level: Level::Ok,
            message: message.into(),
            action: None,
        }
    }
    pub fn warn(label: impl Into<String>, message: impl Into<String>) -> Self {
        CheckResult {
            label: label.into(),
            level: Level::Warn,
            message: message.into(),
            action: None,
        }
    }
    pub fn fail(label: impl Into<String>, message: impl Into<String>) -> Self {
        CheckResult {
            label: label.into(),
            level: Level::Fail,
            message: message.into(),
            action: None,
        }
    }

    /// Attaches the one next step that resolves this check.
    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }
}

impl Level {
    fn symbol(self) -> &'static str {
        match self {
            Level::Ok => "✓",
            Level::Warn => "⚠",
            Level::Fail => "✗",
        }
    }
}

/// One part of the report (mpv, Library, ani-cli, MyAnimeList): a headline
/// always shown, then only the issues that aren't `Ok`.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub label: &'static str,
    pub headline: CheckResult,
    pub issues: Vec<CheckResult>,
}

impl Section {
    /// The rows that are printed: the headline, then every non-`Ok` issue.
    pub fn shown(&self) -> impl Iterator<Item = &CheckResult> {
        std::iter::once(&self.headline).chain(self.issues.iter().filter(|r| r.level != Level::Ok))
    }
}

/// The sections as an aligned block: each label padded to the longest one,
/// with every shown row's symbol and action in one column under it.
pub fn render_sections(sections: &[Section]) -> String {
    let width = sections.iter().map(|s| s.label.len()).max().unwrap_or(0) + 2;
    let indent = " ".repeat(width);
    let mut lines = Vec::new();
    for section in sections {
        for (i, row) in section.shown().enumerate() {
            let lead = if i == 0 {
                format!("{:width$}", section.label)
            } else {
                indent.clone()
            };
            lines.push(format!("{lead}{} {}", row.level.symbol(), row.message));
            if let Some(action) = &row.action {
                lines.push(format!("{indent}  → {action}"));
            }
        }
    }
    lines.join("\n")
}

/// The closing verdict: `Fail` rows are problems, `Warn` rows are to review.
pub fn summary_line(sections: &[Section]) -> String {
    let count = |level| {
        sections
            .iter()
            .flat_map(Section::shown)
            .filter(|r| r.level == level)
            .count()
    };
    let (fails, warns) = (count(Level::Fail), count(Level::Warn));
    let mut out = match fails {
        0 => "Everything works".to_string(),
        1 => "1 problem needs fixing".to_string(),
        n => format!("{n} problems need fixing"),
    };
    if warns > 0 {
        out.push_str(&format!(" · {warns} to review"));
    }
    out.push('.');
    out
}

/// The mpv section: the target as headline, folding a current script into it
/// ("Flatpak, script up to date"); anything else about the script, the log
/// folders, Flatpak access or timestamps is an issue under it.
pub fn mpv_section(
    target: CheckResult,
    script: Option<CheckResult>,
    others: Vec<CheckResult>,
) -> Section {
    let mut headline = target;
    let mut issues = Vec::new();
    if let Some(script) = script {
        if headline.level == Level::Ok && script.level == Level::Ok {
            headline.message = format!("{}, {}", headline.message, script.message);
        } else {
            issues.push(script);
        }
    }
    issues.extend(others);
    Section {
        label: "mpv",
        headline,
        issues,
    }
}

// --- 1a. mpv target ---

/// Reports the mpv `mpv::resolve` picked. A custom target's program
/// must exist (`custom_resolves`). When the pick was automatic, another
/// detected install becomes one `→` line saying how to pin it; a pinned
/// target is the user's choice and names nothing else.
pub fn check_mpv_target(
    target: &Result<Target, ResolveError>,
    installed: Installed,
    custom_resolves: bool,
) -> CheckResult {
    let target = match target {
        Ok(target) => target,
        Err(ResolveError::NotFound) => {
            return CheckResult::fail("mpv", "not found").with_action(
                "install mpv, or set [mpv] install = \"custom\" and command in config.toml",
            );
        }
        Err(ResolveError::NotInstalled(kind)) => {
            return CheckResult::fail(
                "mpv",
                format!(
                    "[mpv] install is \"{}\" but it is not installed",
                    install_key(*kind)
                ),
            )
            .with_action("install it, or change [mpv] install in config.toml");
        }
        Err(ResolveError::NoCustomCommand) => {
            return CheckResult::fail("mpv", "[mpv] install is \"custom\" but command is empty")
                .with_action("set [mpv] command in config.toml");
        }
    };

    if target.kind == Kind::Custom && !custom_resolves {
        return CheckResult::fail("mpv", "custom command not found")
            .with_action("check [mpv] command in config.toml");
    }

    let result = CheckResult::ok("mpv", target.kind.label());
    if target.chosen_by != ChosenBy::Auto {
        return result;
    }

    // Auto picks native first, so the only other install it can skip is Flatpak.
    match target.kind {
        Kind::Native if installed.flatpak => result.with_action(format!(
            "also found: {} mpv; to use it, set [mpv] install = \"{}\"",
            Kind::Flatpak.label(),
            install_key(Kind::Flatpak)
        )),
        _ => result,
    }
}

/// The `[mpv] install` value that pins `kind`.
fn install_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Native => "native",
        Kind::Flatpak => "flatpak",
        Kind::Custom => "custom",
    }
}

/// Whether a custom target's program is an executable path (if it contains
/// `/`) or a program on `$PATH`.
pub fn custom_command_resolves(program: &str) -> bool {
    if program.contains('/') {
        mpv::is_executable_file(Path::new(program))
    } else {
        mpv::program_on_path(program)
    }
}

// --- 1c. entry timestamps ---

/// Warns when any tracked-root script-log entry (`mtimes`) is dated after `now`;
/// `None` when none is. Report only: reconcile treats such an entry like any other, so a clock that
/// ran ahead can make a `drop` look undone until the clock catches up.
pub fn check_entry_timestamps(mtimes: &[SystemTime], now: SystemTime) -> Option<CheckResult> {
    let future = mtimes.iter().filter(|&&mtime| mtime > now).count();
    if future == 0 {
        return None;
    }
    let noun = if future == 1 { "entry" } else { "entries" };
    Some(
        CheckResult::warn(
            "mpv timestamps",
            format!("{future} log {noun} dated in the future, which can reactivate dropped series"),
        )
        .with_action("check the system clock"),
    )
}

// --- 1d. Flatpak filesystem-permission gap ---

/// The paths to ask Flatpak about: the tracked roots, then the folders mpv must
/// also open because series symlink into them. A file target is probed through
/// its folder. Nested paths are kept, since a folder inside a hidden one can be
/// granted on its own. Order is kept and repeats dropped.
pub fn flatpak_probe_paths(roots: &[PathBuf], symlink_targets: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let targets = symlink_targets.iter().filter_map(|target| {
        if target.is_file() {
            target.parent().map(Path::to_path_buf)
        } else {
            Some(target.clone())
        }
    });
    for path in roots.iter().cloned().chain(targets) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Whether Flatpak mpv can read each tracked root, from `flatpak info
/// --file-access=<root>` answers (`hidden`, `read-only`, `read-write`) paired
/// with the probed root; `None` is a failed probe. Never fails: sandbox
/// permissions are the user's call.
pub fn check_flatpak_access(
    flatpak_cli_present: bool,
    probes: &[(String, Option<String>)],
) -> CheckResult {
    if !flatpak_cli_present {
        return CheckResult::warn(
            "mpv permissions",
            "folder access not verified (flatpak CLI not found)",
        );
    }
    let mut hidden = Vec::new();
    for (root, answer) in probes {
        match answer.as_deref().map(str::trim) {
            Some("read-only" | "read-write") => {}
            Some("hidden") => hidden.push(root.as_str()),
            _ => {
                return CheckResult::warn("mpv permissions", "folder access not verified")
                    .with_action("flatpak info --file-access=<root> io.mpv.Mpv");
            }
        }
    }
    let Some(first) = hidden.first() else {
        return CheckResult::ok("mpv permissions", "folders accessible");
    };
    CheckResult::warn(
        "mpv permissions",
        format!("can't see: {}", hidden.join(", ")),
    )
    .with_action(format!(
        "flatpak override --user --filesystem={first}:ro io.mpv.Mpv"
    ))
}

// --- 1e. tsuzuki.lua mpv script (required) ---

pub struct ScriptCheckOutcome {
    pub result: CheckResult,
    /// The script file `--fix` should install, if any.
    pub needs_fix: Option<PathBuf>,
}

/// Compares the target's `tsuzuki.lua` byte-for-byte with the bundled copy; a
/// blank file counts as not installed. Only a `custom` target may lack a
/// script path (warned, not verified); native and Flatpak without one fail.
pub fn check_tsuzuki_lua(target: &Target) -> ScriptCheckOutcome {
    let Some(script_path) = &target.script_path else {
        let result = if target.kind == Kind::Custom {
            CheckResult::warn("mpv script", "script not verified")
                .with_action("set [mpv] script_path in config.toml")
        } else {
            CheckResult::fail("mpv script", "script folder unknown").with_action(
                "set [mpv] install = \"custom\" with command and script_path in config.toml",
            )
        };
        return ScriptCheckOutcome {
            result,
            needs_fix: None,
        };
    };

    match fs::read(script_path) {
        Ok(bytes) if bytes == BUNDLED_SCRIPT.as_bytes() => ScriptCheckOutcome {
            result: CheckResult::ok("mpv script", "script up to date"),
            needs_fix: None,
        },
        Ok(bytes) if !mpv::is_blank_script(&bytes) => ScriptCheckOutcome {
            result: CheckResult::fail("mpv script", "script out of date")
                .with_action("tsuzuki doctor --fix"),
            needs_fix: Some(script_path.clone()),
        },
        _ => ScriptCheckOutcome {
            result: CheckResult::fail("mpv script", "script not installed")
                .with_action("tsuzuki doctor --fix"),
            needs_fix: Some(script_path.clone()),
        },
    }
}

/// Installs or updates the script at `script_path` atomically (temp file in
/// the same directory, then rename). A symlinked script is written through, so
/// the user's link survives; a dangling link is an error.
pub fn install_script(script_path: &Path) -> io::Result<()> {
    let script_path = &match fs::symlink_metadata(script_path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(script_path)?,
        _ => script_path.to_path_buf(),
    };
    let dir = script_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "script path has no parent directory",
        )
    })?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(&mut temp, BUNDLED_SCRIPT.as_bytes())?;
    temp.persist(script_path).map_err(|e| e.error)?;
    Ok(())
}

// --- 1f. mpv-log directory reachability ---

/// Checks every candidate script-log directory. A missing one is `Ok` (mpv
/// hasn't logged yet); an existing but unreadable one fails.
pub fn check_mpv_log_dirs(dirs: &[PathBuf]) -> Vec<CheckResult> {
    dirs.iter()
        .map(|d| {
            if !d.exists() {
                CheckResult::ok("mpv log", "log folder not created yet")
            } else {
                match fs::read_dir(d) {
                    Ok(_) => CheckResult::ok("mpv log", "log folder readable"),
                    Err(_) => CheckResult::fail("mpv log", "log folder unreadable")
                        .with_action(format!("check permissions on {}", d.display())),
                }
            }
        })
        .collect()
}

// --- 1g. tracked-root validity ---

/// One tracked root's reachability. Orphan detection (1h) must skip invalid
/// roots rather than read their absence as missing series.
pub struct RootCheck {
    pub root: String,
    pub valid: bool,
}

pub fn check_tracked_roots(config: &Config, home: Option<&Path>) -> Vec<RootCheck> {
    config
        .roots
        .paths
        .iter()
        .map(|root| {
            let expanded = roots::expand_tilde(Path::new(root), home);
            RootCheck {
                root: root.clone(),
                valid: expanded.is_dir(),
            }
        })
        .collect()
}

/// Folds root reachability into the Library headline, naming every
/// unreachable root. No tracked roots is `Ok`.
pub fn summarize_tracked_roots(checks: &[RootCheck]) -> CheckResult {
    if checks.is_empty() {
        return CheckResult::ok("library", "no folders yet").with_action("tsuzuki add <path>");
    }
    let unreachable: Vec<&str> = checks
        .iter()
        .filter(|c| !c.valid)
        .map(|c| c.root.as_str())
        .collect();
    if unreachable.is_empty() {
        let n = checks.len();
        let noun = if n == 1 { "folder" } else { "folders" };
        CheckResult::ok("library", format!("{n} {noun}"))
    } else {
        CheckResult::fail(
            "library",
            format!("can't reach: {}", unreachable.join(", ")),
        )
    }
}

// --- 1h. orphaned per-series state.toml records ---

#[derive(Debug, Clone, PartialEq)]
pub struct Orphan {
    pub root: String,
    pub name: String,
}

/// The command that clears confirmed orphans, shared by the report and hints.
pub const FORGET_ORPHANS_COMMAND: &str = "tsuzuki doctor --fix --forget-orphans";

/// Finds `state.toml` records whose series folder is gone from its root,
/// only under roots in `valid_roots`. An unreachable root (e.g. unplugged
/// drive) is skipped, never read as all its series being gone.
pub fn find_orphans(
    config: &Config,
    state: &State,
    valid_roots: &[String],
    home: Option<&Path>,
) -> Vec<Orphan> {
    let tracked_root_real_paths: Vec<_> = config
        .roots
        .paths
        .iter()
        .map(|r| roots::normalize(Path::new(r), home))
        .collect();

    let mut orphans = Vec::new();
    for root in valid_roots {
        let expanded = roots::expand_tilde(Path::new(root), home);
        let Ok(live) = series::series_in_root(&expanded, &tracked_root_real_paths) else {
            continue;
        };
        let live_names: HashSet<String> = live.into_iter().map(|s| s.name).collect();

        for record in &state.series {
            if &record.root == root && !live_names.contains(&record.name) {
                orphans.push(Orphan {
                    root: record.root.clone(),
                    name: record.name.clone(),
                });
            }
        }
    }
    orphans
}

pub fn orphan_check_result(orphans: &[Orphan]) -> CheckResult {
    match orphans.len() {
        0 => CheckResult::ok("stale records", "none found"),
        1 => CheckResult::warn("stale records", "1 show no longer on disk")
            .with_action(FORGET_ORPHANS_COMMAND),
        n => CheckResult::warn("stale records", format!("{n} shows no longer on disk"))
            .with_action(FORGET_ORPHANS_COMMAND),
    }
}

/// Removes every record in `orphans` from `state.series`. The caller prints
/// what is deleted first and persists `state` afterward.
pub fn forget_orphans(state: &mut State, orphans: &[Orphan]) {
    state
        .series
        .retain(|r| !orphans.iter().any(|o| o.root == r.root && o.name == r.name));
}

// --- 1h. ani-cli source ---

/// ani-cli records whose title is no longer in its history: inert until
/// forgotten. A title listed twice is still there (just ambiguous), so it
/// isn't stale.
pub fn find_ani_cli_orphans(state: &State, history: &History) -> Vec<Orphan> {
    state
        .series
        .iter()
        .filter(|r| {
            r.root == ani_cli::ROOT && history.unique(&r.name) == Err(TitleProblem::Missing)
        })
        .map(|r| Orphan {
            root: r.root.clone(),
            name: r.name.clone(),
        })
        .collect()
}

/// What [`check_ani_cli`] judges, all resolved by the caller.
pub struct AniCliFacts<'a> {
    pub command: &'a str,
    pub command_resolves: bool,
    /// The menu program ani-cli needs at startup (`ANI_CLI_MENU`, else `fzf`).
    pub menu: &'a str,
    pub menu_resolves: bool,
    pub history_path: Option<&'a Path>,
    /// `None` when the history file couldn't be read.
    pub history: Option<&'a History>,
    /// `ANI_CLI_PLAYER` from the environment, if set.
    pub player_env: Option<&'a str>,
    /// Log entries skipped for a fractional episode number.
    pub decimal_skipped: usize,
    /// Titles skipped because history lists them more than once.
    pub ambiguous: &'a [String],
    pub stale: &'a [Orphan],
}

/// The ani-cli section: the first missing program (ani-cli, then its menu) as
/// a failing headline, else "ready"; then the history and anything that keeps
/// watched shows from being tracked. Only runs while the source is on.
pub fn check_ani_cli(facts: &AniCliFacts) -> Section {
    let mut issues = Vec::new();
    if !facts.command_resolves {
        issues.push(
            CheckResult::fail("ani-cli", format!("`{}` not found", facts.command))
                .with_action("install ani-cli, or set [ani_cli] command in config.toml"),
        );
    }
    if !facts.menu_resolves {
        issues.push(
            CheckResult::fail("ani-cli menu", format!("menu `{}` not found", facts.menu))
                .with_action("install it (ani-cli needs a menu program), or set ANI_CLI_MENU"),
        );
    }
    let headline = if issues.is_empty() {
        CheckResult::ok("ani-cli", "ready")
    } else {
        issues.remove(0)
    };

    match (facts.history_path, facts.history) {
        (_, Some(_)) => {}
        (Some(path), None) => issues.push(
            CheckResult::warn(
                "ani-cli history",
                format!("history not readable at {}", path.display()),
            )
            .with_action("watch something with ani-cli, or set [ani_cli] history_path"),
        ),
        (None, None) => issues.push(
            CheckResult::warn("ani-cli history", "history location unknown")
                .with_action("set [ani_cli] history_path in config.toml"),
        ),
    }

    if let Some(player) = facts.player_env.filter(|p| !p.contains("mpv")) {
        issues.push(
            CheckResult::warn(
                "ani-cli player",
                format!("ANI_CLI_PLAYER is {player}; only mpv is tracked"),
            )
            .with_action("unset ANI_CLI_PLAYER, or use mpv, to have your watching recorded"),
        );
    }

    if facts.decimal_skipped > 0 {
        issues.push(CheckResult::warn(
            "ani-cli entries",
            format!(
                "{} for fractional episodes aren't tracked",
                facts.decimal_skipped
            ),
        ));
    }
    match facts.ambiguous.len() {
        0 => {}
        1 => issues.push(CheckResult::warn(
            "ani-cli titles",
            "1 show listed twice in history, not tracked",
        )),
        n => issues.push(CheckResult::warn(
            "ani-cli titles",
            format!("{n} shows listed twice in history, not tracked"),
        )),
    }

    match facts.stale.len() {
        0 => {}
        1 => issues.push(
            CheckResult::warn("ani-cli stale records", "1 show no longer in history")
                .with_action(FORGET_ORPHANS_COMMAND),
        ),
        n => issues.push(
            CheckResult::warn(
                "ani-cli stale records",
                format!("{n} shows no longer in history"),
            )
            .with_action(FORGET_ORPHANS_COMMAND),
        ),
    }

    Section {
        label: "ani-cli",
        headline,
        issues,
    }
}

// --- 1i. MAL auth status ---

/// Maps a resolved [`crate::mal::TokenStatus`] to a `CheckResult`. No
/// `--fix`: `sync login` opens a browser, so the user runs it.
///
/// - Not configured warns; not logged in is fine, since MAL sync is optional.
/// - A rejected refresh fails: the stored token is dead.
/// - A network error warns: offline says nothing about the token.
pub fn check_mal_auth(status: &crate::mal::TokenStatus) -> CheckResult {
    use crate::mal::TokenStatus;
    match status {
        TokenStatus::NotConfigured => CheckResult::warn("MyAnimeList", "not configured")
            .with_action("set [mal] client_id in config.toml, then run `tsuzuki sync login`"),
        TokenStatus::NotLoggedIn => CheckResult::ok("MyAnimeList", "not set up (optional)")
            .with_action("tsuzuki sync login"),
        TokenStatus::Valid { .. } => CheckResult::ok("MyAnimeList", "signed in"),
        TokenStatus::Refreshed { .. } => CheckResult::ok("MyAnimeList", "signed in"),
        TokenStatus::RefreshRejected(_) => {
            CheckResult::fail("MyAnimeList", "sign-in expired").with_action("tsuzuki sync login")
        }
        TokenStatus::NetworkError(_) => {
            CheckResult::warn("MyAnimeList", "could not verify sign-in (network error)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{SeriesRecord, Status};
    use std::fs as std_fs;
    use std::time::Duration;
    use tempfile::tempdir;

    // --- Section rendering ---

    fn section(label: &'static str, headline: CheckResult, issues: Vec<CheckResult>) -> Section {
        Section {
            label,
            headline,
            issues,
        }
    }

    #[test]
    fn render_sections_all_ok_is_one_aligned_line_per_section() {
        let sections = [
            section(
                "mpv",
                CheckResult::ok("mpv", "Flatpak, script up to date"),
                vec![CheckResult::ok("mpv log", "log folder readable")],
            ),
            section("Library", CheckResult::ok("library", "3 folders"), vec![]),
            section(
                "MyAnimeList",
                CheckResult::ok("MyAnimeList", "signed in"),
                vec![],
            ),
        ];
        assert_eq!(
            render_sections(&sections),
            "mpv          ✓ Flatpak, script up to date\n\
             Library      ✓ 3 folders\n\
             MyAnimeList  ✓ signed in"
        );
    }

    #[test]
    fn render_sections_lists_only_non_ok_issues_under_the_headline_with_actions() {
        let sections = [section(
            "mpv",
            CheckResult::ok("mpv", "Flatpak"),
            vec![
                CheckResult::fail("mpv script", "script out of date")
                    .with_action("tsuzuki doctor --fix"),
                CheckResult::ok("mpv log", "log folder readable"),
                CheckResult::warn("mpv permissions", "can't see: /mnt/a"),
            ],
        )];
        assert_eq!(
            render_sections(&sections),
            "mpv  ✓ Flatpak\n\
             \x20    ✗ script out of date\n\
             \x20      → tsuzuki doctor --fix\n\
             \x20    ⚠ can't see: /mnt/a"
        );
    }

    #[test]
    fn render_sections_shows_a_headline_action_and_a_failing_headline() {
        let sections = [
            section(
                "Library",
                CheckResult::fail("library", "can't reach: ~/Anime"),
                vec![],
            ),
            section(
                "ani-cli",
                CheckResult::ok("MyAnimeList", "not set up (optional)")
                    .with_action("tsuzuki sync login"),
                vec![],
            ),
        ];
        assert_eq!(
            render_sections(&sections),
            "Library  ✗ can't reach: ~/Anime\n\
             ani-cli  ✓ not set up (optional)\n\
             \x20          → tsuzuki sync login"
        );
    }

    #[test]
    fn render_sections_with_no_sections_is_empty() {
        assert_eq!(render_sections(&[]), "");
    }

    #[test]
    fn summary_line_counts_shown_fails_and_warns_at_each_boundary() {
        let ok = || CheckResult::ok("x", "fine");
        let warn = || CheckResult::warn("x", "hmm");
        let fail = || CheckResult::fail("x", "broken");
        let cases = [
            (vec![], "Everything works."),
            (vec![ok()], "Everything works."),
            (vec![warn()], "Everything works · 1 to review."),
            (vec![warn(), warn()], "Everything works · 2 to review."),
            (vec![fail()], "1 problem needs fixing."),
            (vec![fail(), fail()], "2 problems need fixing."),
            (
                vec![fail(), warn(), ok()],
                "1 problem needs fixing · 1 to review.",
            ),
        ];
        for (issues, expected) in cases {
            let sections = [section("mpv", ok(), issues.clone())];
            assert_eq!(summary_line(&sections), expected, "{issues:?}");
        }
        // The headline counts too, across sections.
        assert_eq!(
            summary_line(&[
                section("mpv", fail(), vec![]),
                section("Library", warn(), vec![warn()]),
            ]),
            "1 problem needs fixing · 2 to review."
        );
    }

    #[test]
    fn mpv_section_folds_a_current_script_into_an_ok_target_headline() {
        assert_eq!(
            mpv_section(
                CheckResult::ok("mpv", "Flatpak"),
                Some(CheckResult::ok("mpv script", "script up to date")),
                vec![CheckResult::ok("mpv log", "log folder readable")],
            ),
            section(
                "mpv",
                CheckResult::ok("mpv", "Flatpak, script up to date"),
                vec![CheckResult::ok("mpv log", "log folder readable")],
            )
        );
    }

    #[test]
    fn mpv_section_keeps_a_script_problem_as_an_issue_before_the_others() {
        let script = CheckResult::fail("mpv script", "script out of date")
            .with_action("tsuzuki doctor --fix");
        let other = CheckResult::warn("mpv permissions", "can't see: /mnt/a");
        assert_eq!(
            mpv_section(
                CheckResult::ok("mpv", "native"),
                Some(script.clone()),
                vec![other.clone()],
            ),
            section("mpv", CheckResult::ok("mpv", "native"), vec![script, other])
        );
    }

    #[test]
    fn mpv_section_does_not_fold_an_ok_script_into_a_failing_target() {
        let target = CheckResult::fail("mpv", "custom command not found");
        let script = CheckResult::ok("mpv script", "script up to date");
        assert_eq!(
            mpv_section(target.clone(), Some(script.clone()), vec![]),
            section("mpv", target, vec![script])
        );
    }

    #[test]
    fn mpv_section_without_a_target_has_no_script_row() {
        let target = CheckResult::fail("mpv", "not found");
        assert_eq!(
            mpv_section(target.clone(), None, vec![]),
            section("mpv", target, vec![])
        );
    }

    // --- 1a: mpv target ---

    const NONE: Installed = Installed {
        native: false,
        flatpak: false,
    };
    const NATIVE: Installed = Installed {
        native: true,
        flatpak: false,
    };
    const FLATPAK: Installed = Installed {
        native: false,
        flatpak: true,
    };
    const BOTH: Installed = Installed {
        native: true,
        flatpak: true,
    };

    fn target(kind: Kind, chosen_by: ChosenBy, script_path: Option<PathBuf>) -> Target {
        Target {
            kind,
            chosen_by,
            program: "mpv".to_string(),
            base_args: Vec::new(),
            script_path,
        }
    }

    #[test]
    fn mpv_target_auto_native_alone_is_ok_with_no_also_found_line() {
        let t = Ok(target(Kind::Native, ChosenBy::Auto, None));
        assert_eq!(
            check_mpv_target(&t, NATIVE, false),
            CheckResult::ok("mpv", "native")
        );
    }

    #[test]
    fn mpv_target_auto_native_with_flatpak_present_names_how_to_pin_flatpak() {
        let t = Ok(target(Kind::Native, ChosenBy::Auto, None));
        assert_eq!(
            check_mpv_target(&t, BOTH, false),
            CheckResult::ok("mpv", "native")
                .with_action("also found: Flatpak mpv; to use it, set [mpv] install = \"flatpak\"")
        );
    }

    #[test]
    fn mpv_target_auto_flatpak_alone_is_ok_with_no_also_found_line() {
        let t = Ok(target(Kind::Flatpak, ChosenBy::Auto, None));
        assert_eq!(
            check_mpv_target(&t, FLATPAK, false),
            CheckResult::ok("mpv", "Flatpak")
        );
    }

    #[test]
    fn mpv_target_pinned_never_names_the_other_installs() {
        for (kind, label, custom_resolves) in [
            (Kind::Native, "native", false),
            (Kind::Flatpak, "Flatpak", false),
            (Kind::Custom, "custom", true),
        ] {
            let t = Ok(target(kind, ChosenBy::Pinned, None));
            for installed in [NONE, NATIVE, FLATPAK, BOTH] {
                assert_eq!(
                    check_mpv_target(&t, installed, custom_resolves),
                    CheckResult::ok("mpv", label),
                    "{kind:?} {installed:?}"
                );
            }
        }
    }

    #[test]
    fn mpv_target_custom_not_resolving_fails_whatever_is_installed() {
        let t = Ok(target(Kind::Custom, ChosenBy::Pinned, None));
        for installed in [NONE, NATIVE, FLATPAK, BOTH] {
            assert_eq!(
                check_mpv_target(&t, installed, false),
                CheckResult::fail("mpv", "custom command not found")
                    .with_action("check [mpv] command in config.toml")
            );
        }
    }

    #[test]
    fn mpv_target_resolve_errors_fail_with_the_next_step() {
        assert_eq!(
            check_mpv_target(&Err(ResolveError::NotFound), NONE, false),
            CheckResult::fail("mpv", "not found").with_action(
                "install mpv, or set [mpv] install = \"custom\" and command in config.toml"
            )
        );
        assert_eq!(
            check_mpv_target(
                &Err(ResolveError::NotInstalled(Kind::Flatpak)),
                NATIVE,
                false
            ),
            CheckResult::fail(
                "mpv",
                "[mpv] install is \"flatpak\" but it is not installed"
            )
            .with_action("install it, or change [mpv] install in config.toml")
        );
        assert_eq!(
            check_mpv_target(&Err(ResolveError::NoCustomCommand), BOTH, true),
            CheckResult::fail("mpv", "[mpv] install is \"custom\" but command is empty")
                .with_action("set [mpv] command in config.toml")
        );
    }

    #[test]
    fn custom_command_resolves_checks_a_bare_name_on_path() {
        assert!(custom_command_resolves("true"));
        assert!(!custom_command_resolves(
            "tsuzuki-definitely-not-a-real-binary"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn custom_command_resolves_checks_an_absolute_path_directly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let fake = dir.path().join("fake-mpv");
        std_fs::write(&fake, b"#!/bin/sh\n").unwrap();
        std_fs::set_permissions(&fake, std_fs::Permissions::from_mode(0o755)).unwrap();

        assert!(custom_command_resolves(&fake.to_string_lossy()));
        assert!(!custom_command_resolves("/definitely/not/here/mpv"));
    }

    // --- 1d: Flatpak filesystem-permission gap ---

    fn probe(root: &str, answer: Option<&str>) -> (String, Option<String>) {
        (root.to_string(), answer.map(str::to_string))
    }

    #[test]
    fn flatpak_probe_paths_keeps_roots_then_targets_with_files_probed_by_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        std_fs::create_dir_all(storage.join("season")).unwrap();
        std_fs::File::create(storage.join("ep01.mkv")).unwrap();
        std_fs::File::create(storage.join("ep02.mkv")).unwrap();
        let root = dir.path().join("Anime");

        let probes = flatpak_probe_paths(
            std::slice::from_ref(&root),
            &[
                storage.join("ep01.mkv"),
                storage.join("season"),
                storage.join("ep02.mkv"),
                root.clone(),
            ],
        );

        // Nested paths stay: a child of a hidden dir can be granted on its own.
        assert_eq!(probes, vec![root, storage.clone(), storage.join("season")]);
    }

    #[test]
    fn flatpak_probe_paths_with_no_targets_is_just_the_roots() {
        let roots = [PathBuf::from("/a"), PathBuf::from("/b")];
        assert_eq!(flatpak_probe_paths(&roots, &[]), roots.to_vec());
        assert_eq!(flatpak_probe_paths(&[], &[]), Vec::<PathBuf>::new());
    }

    #[test]
    fn flatpak_access_ok_when_every_root_is_readable() {
        let r = check_flatpak_access(
            true,
            &[
                probe("/mnt/a", Some("read-only")),
                probe("/mnt/b", Some("read-write\n")),
            ],
        );
        assert_eq!(r, CheckResult::ok("mpv permissions", "folders accessible"));
    }

    #[test]
    fn flatpak_access_ok_with_no_roots() {
        let r = check_flatpak_access(true, &[]);
        assert_eq!(r, CheckResult::ok("mpv permissions", "folders accessible"));
    }

    #[test]
    fn flatpak_access_names_only_the_hidden_roots() {
        let r = check_flatpak_access(
            true,
            &[
                probe("/mnt/a", Some("read-only")),
                probe("/mnt/b", Some("hidden")),
                probe("/mnt/c", Some("hidden")),
            ],
        );
        assert_eq!(
            r,
            CheckResult::warn("mpv permissions", "can't see: /mnt/b, /mnt/c")
                .with_action("flatpak override --user --filesystem=/mnt/b:ro io.mpv.Mpv")
        );
    }

    #[test]
    fn flatpak_access_warns_could_not_verify_on_unknown_answer() {
        for answer in [Some(""), Some("garbage"), None] {
            let r = check_flatpak_access(
                true,
                &[probe("/mnt/a", Some("hidden")), probe("/mnt/b", answer)],
            );
            assert_eq!(
                r,
                CheckResult::warn("mpv permissions", "folder access not verified")
                    .with_action("flatpak info --file-access=<root> io.mpv.Mpv"),
                "answer {answer:?}"
            );
        }
    }

    #[test]
    fn flatpak_access_warns_when_cli_missing() {
        let r = check_flatpak_access(false, &[probe("/mnt/a", Some("read-only"))]);
        assert_eq!(
            r,
            CheckResult::warn(
                "mpv permissions",
                "folder access not verified (flatpak CLI not found)"
            )
        );
    }

    // --- 1e: tsuzuki.lua mpv script ---

    #[test]
    fn tsuzuki_lua_missing_fails_and_needs_fix_at_the_target_path() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("scripts").join("tsuzuki.lua");
        let outcome =
            check_tsuzuki_lua(&target(Kind::Native, ChosenBy::Auto, Some(script.clone())));
        assert_eq!(
            outcome.result,
            CheckResult::fail("mpv script", "script not installed")
                .with_action("tsuzuki doctor --fix")
        );
        assert_eq!(outcome.needs_fix, Some(script));
    }

    #[test]
    fn tsuzuki_lua_matching_bundled_is_ok_and_needs_no_fix() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("tsuzuki.lua");
        std_fs::write(&script, BUNDLED_SCRIPT).unwrap();

        let outcome = check_tsuzuki_lua(&target(Kind::Flatpak, ChosenBy::Auto, Some(script)));
        assert_eq!(
            outcome.result,
            CheckResult::ok("mpv script", "script up to date")
        );
        assert_eq!(outcome.needs_fix, None);
    }

    #[test]
    fn tsuzuki_lua_stale_content_fails_and_needs_fix() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("tsuzuki.lua");
        std_fs::write(&script, "-- an old version\n").unwrap();

        let outcome = check_tsuzuki_lua(&target(
            Kind::Custom,
            ChosenBy::Pinned,
            Some(script.clone()),
        ));
        assert_eq!(
            outcome.result,
            CheckResult::fail("mpv script", "script out of date")
                .with_action("tsuzuki doctor --fix")
        );
        assert_eq!(outcome.needs_fix, Some(script));
    }

    #[test]
    fn tsuzuki_lua_custom_without_script_path_warns_not_verified_and_needs_no_fix() {
        let outcome = check_tsuzuki_lua(&target(Kind::Custom, ChosenBy::Pinned, None));
        assert_eq!(
            outcome.result,
            CheckResult::warn("mpv script", "script not verified")
                .with_action("set [mpv] script_path in config.toml")
        );
        assert_eq!(outcome.needs_fix, None);
    }

    #[test]
    fn tsuzuki_lua_native_or_flatpak_with_unknown_path_fails_and_needs_no_fix() {
        for kind in [Kind::Native, Kind::Flatpak] {
            let outcome = check_tsuzuki_lua(&target(kind, ChosenBy::Auto, None));
            assert_eq!(
                outcome.result,
                CheckResult::fail("mpv script", "script folder unknown").with_action(
                    "set [mpv] install = \"custom\" with command and script_path in config.toml"
                ),
                "{kind:?}"
            );
            assert_eq!(outcome.needs_fix, None);
        }
    }

    #[test]
    fn tsuzuki_lua_blank_content_is_not_installed_and_needs_fix() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("tsuzuki.lua");
        for contents in ["", " \n\t\n"] {
            std_fs::write(&script, contents).unwrap();

            let outcome =
                check_tsuzuki_lua(&target(Kind::Native, ChosenBy::Auto, Some(script.clone())));

            assert_eq!(
                outcome.result,
                CheckResult::fail("mpv script", "script not installed")
                    .with_action("tsuzuki doctor --fix"),
                "{contents:?}"
            );
            assert_eq!(outcome.needs_fix, Some(script.clone()), "{contents:?}");
        }
    }

    #[test]
    fn install_script_writes_the_bundled_content_and_creates_the_directory() {
        let dir = tempdir().unwrap();
        let script = dir
            .path()
            .join("does")
            .join("not")
            .join("exist")
            .join("tsuzuki.lua");

        install_script(&script).unwrap();

        assert_eq!(std_fs::read_to_string(&script).unwrap(), BUNDLED_SCRIPT);
        let outcome = check_tsuzuki_lua(&target(Kind::Native, ChosenBy::Auto, Some(script)));
        assert_eq!(
            outcome.result,
            CheckResult::ok("mpv script", "script up to date")
        );
    }

    #[test]
    fn install_script_overwrites_stale_content() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("tsuzuki.lua");
        std_fs::write(&script, "-- stale\n").unwrap();

        install_script(&script).unwrap();

        assert_eq!(std_fs::read_to_string(&script).unwrap(), BUNDLED_SCRIPT);
    }

    #[cfg(unix)]
    #[test]
    fn install_script_through_a_symlink_updates_the_linked_file_and_keeps_the_link() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("dotfiles.lua");
        let link = dir.path().join("tsuzuki.lua");
        std_fs::write(&real, "-- stale\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        install_script(&link).unwrap();

        assert_eq!(std_fs::read_link(&link).unwrap(), real);
        assert_eq!(std_fs::read_to_string(&real).unwrap(), BUNDLED_SCRIPT);
    }

    #[cfg(unix)]
    #[test]
    fn install_script_through_a_dangling_symlink_errors_and_leaves_the_link() {
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.lua");
        let link = dir.path().join("tsuzuki.lua");
        std::os::unix::fs::symlink(&gone, &link).unwrap();

        assert!(install_script(&link).is_err());

        assert_eq!(std_fs::read_link(&link).unwrap(), gone);
        assert!(!gone.exists());
    }

    #[cfg(unix)]
    #[test]
    fn install_script_leaves_no_stray_temp_files() {
        let dir = tempdir().unwrap();
        let scripts_dir = dir.path().join("scripts");
        install_script(&scripts_dir.join("tsuzuki.lua")).unwrap();

        let names: Vec<_> = std_fs::read_dir(&scripts_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("tsuzuki.lua")]);
    }

    // --- 1f: mpv-log directory reachability ---

    #[test]
    fn mpv_log_missing_directory_is_ok() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("never-created");
        let results = check_mpv_log_dirs(&[missing]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].level, Level::Ok);
    }

    #[test]
    fn mpv_log_existing_readable_directory_is_ok() {
        let dir = tempdir().unwrap();
        let existing = dir.path().join("mpv-log");
        std_fs::create_dir_all(&existing).unwrap();
        let results = check_mpv_log_dirs(&[existing]);
        assert_eq!(results[0].level, Level::Ok);
    }

    #[cfg(unix)]
    #[test]
    fn mpv_log_existing_unreadable_directory_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let existing = dir.path().join("mpv-log");
        std_fs::create_dir_all(&existing).unwrap();
        std_fs::set_permissions(&existing, std_fs::Permissions::from_mode(0o000)).unwrap();

        let results = check_mpv_log_dirs(std::slice::from_ref(&existing));
        assert_eq!(results[0].level, Level::Fail);

        // Restore permissions so tempdir cleanup can actually remove it.
        std_fs::set_permissions(&existing, std_fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn mpv_log_missing_and_unreadable_are_distinguished_not_conflated() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing");
        let results = check_mpv_log_dirs(&[missing]);
        assert_eq!(results[0].level, Level::Ok, "missing must be OK, not FAIL");
    }

    // --- 1g: tracked-root validity ---

    #[test]
    fn tracked_root_reachable_is_ok() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        std_fs::create_dir_all(&root).unwrap();
        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());

        let checks = check_tracked_roots(&config, None);
        assert_eq!(checks.len(), 1);
        assert!(checks[0].valid);
    }

    #[test]
    fn tracked_root_missing_is_fail() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("GoneAnime");
        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());

        let checks = check_tracked_roots(&config, None);
        assert!(!checks[0].valid);
    }

    #[test]
    fn summarize_tracked_roots_with_none_configured_is_ok_not_absent() {
        assert_eq!(
            summarize_tracked_roots(&[]),
            CheckResult::ok("library", "no folders yet").with_action("tsuzuki add <path>")
        );
    }

    #[test]
    fn summarize_tracked_roots_counts_reachable_folders_singular_and_plural() {
        let root = |r: &str| RootCheck {
            root: r.to_string(),
            valid: true,
        };
        assert_eq!(
            summarize_tracked_roots(&[root("~/Anime")]),
            CheckResult::ok("library", "1 folder")
        );
        assert_eq!(
            summarize_tracked_roots(&[root("~/Anime"), root("~/Anime/Rewatch")]),
            CheckResult::ok("library", "2 folders")
        );
    }

    #[test]
    fn summarize_tracked_roots_names_every_unreachable_root_not_just_the_first() {
        let checks = [
            RootCheck {
                root: "~/Anime".to_string(),
                valid: false,
            },
            RootCheck {
                root: "~/Manga".to_string(),
                valid: false,
            },
        ];
        assert_eq!(
            summarize_tracked_roots(&checks),
            CheckResult::fail("library", "can't reach: ~/Anime, ~/Manga")
        );
    }

    // --- 1h: orphaned records ---

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std_fs::create_dir_all(parent).unwrap();
        }
        std_fs::File::create(path).unwrap();
    }

    fn orphan_record(root: &Path, name: &str) -> SeriesRecord {
        SeriesRecord {
            root: root.to_string_lossy().into_owned(),
            name: name.to_string(),
            status: Status::InProgress,
            current_relative_path: format!("{name}/ep01.mkv"),
            position_seconds: 100.0,
            episode_number: Some(1),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    #[test]
    fn a_record_whose_series_folder_is_gone_is_an_orphan() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        std_fs::create_dir_all(&root).unwrap(); // root exists, but "Monster" under it doesn't

        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        let state = State {
            series: vec![orphan_record(&root, "Monster")],

            mal_links: Vec::new(),
        };

        let orphans = find_orphans(
            &config,
            &state,
            &[root.to_string_lossy().into_owned()],
            None,
        );
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].name, "Monster");
    }

    #[test]
    fn a_record_whose_series_folder_still_exists_is_not_an_orphan() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        touch(&root.join("Monster").join("ep01.mkv"));

        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        let state = State {
            series: vec![orphan_record(&root, "Monster")],

            mal_links: Vec::new(),
        };

        let orphans = find_orphans(
            &config,
            &state,
            &[root.to_string_lossy().into_owned()],
            None,
        );
        assert!(orphans.is_empty());
    }

    #[test]
    fn a_record_under_an_unreachable_root_is_never_flagged_as_an_orphan() {
        // An unreachable root is skipped, not read as all its series gone.
        let dir = tempdir().unwrap();
        let root = dir.path().join("UnmountedAnime"); // deliberately never created

        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        let state = State {
            series: vec![orphan_record(&root, "Monster")],

            mal_links: Vec::new(),
        };

        // An invalid root is excluded from valid_roots.
        let orphans = find_orphans(&config, &state, &[], None);
        assert!(
            orphans.is_empty(),
            "a record under a currently-unreachable root must not be reported as an orphan"
        );
    }

    #[test]
    fn orphan_check_result_counts_orphans_with_the_exact_forget_command() {
        let orphan = |name: &str| Orphan {
            root: "~/Anime".to_string(),
            name: name.to_string(),
        };
        assert_eq!(
            orphan_check_result(&[orphan("Monster")]),
            CheckResult::warn("stale records", "1 show no longer on disk")
                .with_action("tsuzuki doctor --fix --forget-orphans")
        );
        assert_eq!(
            orphan_check_result(&[orphan("Monster"), orphan("One Piece")]),
            CheckResult::warn("stale records", "2 shows no longer on disk")
                .with_action("tsuzuki doctor --fix --forget-orphans")
        );
    }

    #[test]
    fn orphan_check_result_with_no_orphans_is_ok() {
        assert_eq!(
            orphan_check_result(&[]),
            CheckResult::ok("stale records", "none found")
        );
    }

    #[test]
    fn forget_orphans_removes_only_the_confirmed_orphans() {
        let mut state = State {
            series: vec![
                orphan_record(Path::new("~/Anime"), "Monster"),
                orphan_record(Path::new("~/Anime"), "One Piece"),
            ],

            mal_links: Vec::new(),
        };
        let orphans = vec![Orphan {
            root: "~/Anime".to_string(),
            name: "Monster".to_string(),
        }];

        forget_orphans(&mut state, &orphans);

        assert_eq!(state.series.len(), 1);
        assert_eq!(state.series[0].name, "One Piece");
    }

    // --- 1i: MAL auth status ---

    use crate::mal::TokenStatus;

    #[test]
    fn mal_auth_not_configured_is_warn() {
        let r = check_mal_auth(&TokenStatus::NotConfigured);
        assert_eq!(r.level, Level::Warn);
    }

    #[test]
    fn mal_auth_not_logged_in_is_an_ok_optional_row_with_the_login_action() {
        let r = check_mal_auth(&TokenStatus::NotLoggedIn);
        assert_eq!(
            r,
            CheckResult::ok("MyAnimeList", "not set up (optional)")
                .with_action("tsuzuki sync login")
        );
    }

    #[test]
    fn mal_auth_valid_token_is_ok() {
        let r = check_mal_auth(&TokenStatus::Valid {
            expires_in_secs: 1800,
        });
        assert_eq!(r.level, Level::Ok);
    }

    #[test]
    fn mal_auth_refreshed_token_is_ok() {
        let r = check_mal_auth(&TokenStatus::Refreshed {
            expires_in_secs: 3600,
        });
        assert_eq!(r.level, Level::Ok);
    }

    #[test]
    fn mal_auth_refresh_rejected_is_fail() {
        let r = check_mal_auth(&TokenStatus::RefreshRejected("invalid_grant".to_string()));
        assert_eq!(r.level, Level::Fail);
        assert_eq!(r.action.as_deref(), Some("tsuzuki sync login"));
    }

    #[test]
    fn mal_auth_network_error_is_warn_not_fail() {
        // Connectivity noise must not fail the run.
        let r = check_mal_auth(&TokenStatus::NetworkError("connection refused".to_string()));
        assert_eq!(r.level, Level::Warn);
    }

    #[test]
    fn a_record_for_a_nested_root_as_its_parents_series_is_an_orphan() {
        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let rewatch = anime.join("Rewatch");
        std_fs::create_dir_all(rewatch.join("Bleach")).unwrap();
        std_fs::create_dir_all(anime.join("Monster")).unwrap();

        let mut config = Config::default();
        config
            .roots
            .paths
            .push(anime.to_string_lossy().into_owned());
        config
            .roots
            .paths
            .push(rewatch.to_string_lossy().into_owned());
        let state = State {
            series: vec![
                orphan_record(&anime, "Rewatch"),
                orphan_record(&anime, "Monster"),
                orphan_record(&rewatch, "Bleach"),
            ],
            mal_links: Vec::new(),
        };
        let valid = [
            anime.to_string_lossy().into_owned(),
            rewatch.to_string_lossy().into_owned(),
        ];

        let orphans = find_orphans(&config, &state, &valid, None);
        assert_eq!(
            orphans,
            vec![Orphan {
                root: anime.to_string_lossy().into_owned(),
                name: "Rewatch".to_string(),
            }]
        );
    }

    // --- 1c-bis: entry timestamps ---

    #[test]
    fn entry_timestamps_with_no_entries_is_silent() {
        let now = SystemTime::now();
        assert_eq!(check_entry_timestamps(&[], now), None);
    }

    #[test]
    fn entry_timestamps_at_or_before_now_is_silent() {
        let now = SystemTime::now();
        let past = now - Duration::from_secs(1);
        assert_eq!(check_entry_timestamps(&[past, now], now), None);
    }

    #[test]
    fn entry_timestamps_one_second_after_now_warns_with_the_clock_action() {
        let now = SystemTime::now();
        let r = check_entry_timestamps(&[now + Duration::from_secs(1)], now);
        assert_eq!(
            r,
            Some(
                CheckResult::warn(
                    "mpv timestamps",
                    "1 log entry dated in the future, which can reactivate dropped series"
                )
                .with_action("check the system clock")
            )
        );
    }

    #[test]
    fn entry_timestamps_counts_only_the_future_ones_among_mixed_entries() {
        let now = SystemTime::now();
        let mtimes = [
            now - Duration::from_secs(60),
            now + Duration::from_secs(60),
            now + Duration::from_secs(86_400),
        ];
        let r = check_entry_timestamps(&mtimes, now);
        assert_eq!(
            r,
            Some(
                CheckResult::warn(
                    "mpv timestamps",
                    "2 log entries dated in the future, which can reactivate dropped series"
                )
                .with_action("check the system clock")
            )
        );
    }

    // --- 1h: ani-cli ---

    fn hist(titles: &[&str]) -> History {
        History::parse(
            &titles
                .iter()
                .enumerate()
                .map(|(i, t)| format!("1\tid-{i}\t{t}\n"))
                .collect::<String>(),
        )
    }

    fn ani_record(name: &str) -> crate::state::SeriesRecord {
        crate::state::SeriesRecord {
            root: ani_cli::ROOT.to_string(),
            name: name.to_string(),
            status: crate::state::Status::InProgress,
            current_relative_path: String::new(),
            position_seconds: 300.0,
            episode_number: Some(9),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    fn healthy<'a>(history: &'a History, path: &'a Path) -> AniCliFacts<'a> {
        AniCliFacts {
            command: "ani-cli",
            command_resolves: true,
            menu: "fzf",
            menu_resolves: true,
            history_path: Some(path),
            history: Some(history),
            player_env: None,
            decimal_skipped: 0,
            ambiguous: &[],
            stale: &[],
        }
    }

    fn ani_section(headline: CheckResult, issues: Vec<CheckResult>) -> Section {
        Section {
            label: "ani-cli",
            headline,
            issues,
        }
    }

    #[test]
    fn ani_cli_checks_for_a_healthy_setup_are_ready_whatever_the_history_size() {
        let two = hist(&["Blue Lock", "Yasuke"]);
        let one = hist(&["Blue Lock"]);
        let none = hist(&[]);

        for history in [&two, &one, &none] {
            assert_eq!(
                check_ani_cli(&healthy(history, Path::new("/h/ani-hsts"))),
                ani_section(CheckResult::ok("ani-cli", "ready"), vec![])
            );
        }
    }

    #[test]
    fn ani_cli_checks_a_missing_program_is_the_failing_headline_above_the_other_issues() {
        let history = hist(&["Blue Lock"]);
        let mut facts = healthy(&history, Path::new("/h/ani-hsts"));
        facts.command_resolves = false;
        facts.menu_resolves = false;
        facts.menu = "rofi";
        facts.history = None;

        assert_eq!(
            check_ani_cli(&facts),
            ani_section(
                CheckResult::fail("ani-cli", "`ani-cli` not found")
                    .with_action("install ani-cli, or set [ani_cli] command in config.toml"),
                vec![
                    CheckResult::fail("ani-cli menu", "menu `rofi` not found").with_action(
                        "install it (ani-cli needs a menu program), or set ANI_CLI_MENU"
                    ),
                    CheckResult::warn("ani-cli history", "history not readable at /h/ani-hsts")
                        .with_action("watch something with ani-cli, or set [ani_cli] history_path"),
                ]
            )
        );
    }

    #[test]
    fn ani_cli_checks_a_missing_menu_alone_is_the_failing_headline_never_ready() {
        let history = hist(&["Blue Lock"]);
        let mut facts = healthy(&history, Path::new("/h/ani-hsts"));
        facts.menu_resolves = false;
        facts.menu = "rofi";

        assert_eq!(
            check_ani_cli(&facts),
            ani_section(
                CheckResult::fail("ani-cli menu", "menu `rofi` not found")
                    .with_action("install it (ani-cli needs a menu program), or set ANI_CLI_MENU"),
                vec![]
            )
        );
    }

    #[test]
    fn ani_cli_checks_an_unreadable_history_is_a_warning_under_ready() {
        let history = hist(&[]);
        let mut facts = healthy(&history, Path::new("/h/ani-hsts"));
        facts.history = None;
        assert_eq!(
            check_ani_cli(&facts),
            ani_section(
                CheckResult::ok("ani-cli", "ready"),
                vec![
                    CheckResult::warn("ani-cli history", "history not readable at /h/ani-hsts")
                        .with_action("watch something with ani-cli, or set [ani_cli] history_path"),
                ]
            )
        );

        facts.history_path = None;
        assert_eq!(
            check_ani_cli(&facts),
            ani_section(
                CheckResult::ok("ani-cli", "ready"),
                vec![
                    CheckResult::warn("ani-cli history", "history location unknown")
                        .with_action("set [ani_cli] history_path in config.toml"),
                ]
            )
        );
    }

    #[test]
    fn ani_cli_checks_warn_about_a_player_other_than_mpv_only() {
        let history = hist(&[]);
        for (player, warns) in [
            (None, false),
            (Some("mpv"), false),
            (Some("flatpak run io.mpv.Mpv"), false),
            (Some("vlc"), true),
        ] {
            let mut facts = healthy(&history, Path::new("/h"));
            facts.player_env = player;

            let expected = if warns {
                vec![
                    CheckResult::warn(
                        "ani-cli player",
                        "ANI_CLI_PLAYER is vlc; only mpv is tracked",
                    )
                    .with_action(
                        "unset ANI_CLI_PLAYER, or use mpv, to have your watching recorded",
                    ),
                ]
            } else {
                vec![]
            };
            assert_eq!(check_ani_cli(&facts).issues, expected, "{player:?}");
        }
    }

    #[test]
    fn ani_cli_checks_count_skipped_entries_ambiguous_titles_and_stale_records() {
        let history = hist(&["Blue Lock"]);
        let gone = |name: &str| Orphan {
            root: ani_cli::ROOT.to_string(),
            name: name.to_string(),
        };

        let one_ambiguous = vec!["Twin".to_string()];
        let one_stale = vec![gone("Gone Show")];
        let mut facts = healthy(&history, Path::new("/h"));
        facts.decimal_skipped = 2;
        facts.ambiguous = &one_ambiguous;
        facts.stale = &one_stale;
        assert_eq!(
            check_ani_cli(&facts).issues,
            vec![
                CheckResult::warn(
                    "ani-cli entries",
                    "2 for fractional episodes aren't tracked"
                ),
                CheckResult::warn(
                    "ani-cli titles",
                    "1 show listed twice in history, not tracked"
                ),
                CheckResult::warn("ani-cli stale records", "1 show no longer in history")
                    .with_action("tsuzuki doctor --fix --forget-orphans"),
            ]
        );

        let two_ambiguous = vec!["Twin".to_string(), "Other Twin".to_string()];
        let two_stale = vec![gone("Gone Show"), gone("Also Gone")];
        facts.decimal_skipped = 0;
        facts.ambiguous = &two_ambiguous;
        facts.stale = &two_stale;
        assert_eq!(
            check_ani_cli(&facts).issues,
            vec![
                CheckResult::warn(
                    "ani-cli titles",
                    "2 shows listed twice in history, not tracked"
                ),
                CheckResult::warn("ani-cli stale records", "2 shows no longer in history")
                    .with_action("tsuzuki doctor --fix --forget-orphans"),
            ]
        );
    }

    #[test]
    fn find_ani_cli_orphans_flags_only_records_whose_title_left_history() {
        let state = State {
            series: vec![
                ani_record("Blue Lock"),
                ani_record("Gone Show"),
                ani_record("Twin"),
                crate::state::SeriesRecord {
                    root: "~/Anime".to_string(),
                    ..ani_record("Folder Show")
                },
            ],
            mal_links: Vec::new(),
        };

        assert_eq!(
            find_ani_cli_orphans(&state, &hist(&["Blue Lock", "Twin", "Twin"])),
            vec![Orphan {
                root: ani_cli::ROOT.to_string(),
                name: "Gone Show".to_string(),
            },]
        );
        assert_eq!(
            find_ani_cli_orphans(&state, &hist(&[])).len(),
            3,
            "an empty history leaves every ani-cli record stale, and never a folder record"
        );
    }
}
