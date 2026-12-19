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
    crate::state::atomic_write(script_path, BUNDLED_SCRIPT.as_bytes(), None)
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
        let Ok(live) = series::series_in_root(
            &expanded,
            &tracked_root_real_paths,
            &config.roots.video_extensions,
        ) else {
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
/// forgotten. A title listed twice is still there, so it isn't stale.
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
        TokenStatus::NetworkError(reason) if reason == crate::http::CURL_MISSING => {
            CheckResult::warn(
                "MyAnimeList",
                "could not verify sign-in (curl not installed)",
            )
            .with_action("install curl")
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
    use crate::testutil::tempdir;
    use std::fs as std_fs;
    use std::time::Duration;

    fn ok(l: &'static str, m: &str) -> CheckResult {
        CheckResult::ok(l, m)
    }
    fn warn(l: &'static str, m: &str) -> CheckResult {
        CheckResult::warn(l, m)
    }
    fn fail(l: &'static str, m: &str) -> CheckResult {
        CheckResult::fail(l, m)
    }
    fn sec(label: &'static str, headline: CheckResult, issues: Vec<CheckResult>) -> Section {
        Section {
            label,
            headline,
            issues,
        }
    }

    struct Case<I, E> {
        name: &'static str,
        input: I,
        expected: E,
    }

    #[test]
    fn summary_line_counts_shown_fails_and_warns_at_each_boundary() {
        let (o, w, f) = (|| ok("x", "."), || warn("x", "."), || fail("x", "."));
        let one = |issues| vec![sec("mpv", o(), issues)];
        let cases = [
            Case {
                name: "nothing",
                input: vec![],
                expected: "Everything works.",
            },
            Case {
                name: "one warn",
                input: one(vec![w()]),
                expected: "Everything works · 1 to review.",
            },
            Case {
                name: "one fail",
                input: one(vec![f()]),
                expected: "1 problem needs fixing.",
            },
            Case {
                name: "two fails pluralise",
                input: one(vec![f(), f()]),
                expected: "2 problems need fixing.",
            },
            Case {
                name: "headlines count too, across sections",
                input: vec![sec("a", f(), vec![]), sec("b", w(), vec![w()])],
                expected: "1 problem needs fixing · 2 to review.",
            },
        ];
        for c in cases {
            assert_eq!(summary_line(&c.input), c.expected, "{}", c.name);
        }
    }

    const fn inst(native: bool, flatpak: bool) -> Installed {
        Installed { native, flatpak }
    }
    const NONE: Installed = inst(false, false);
    const NATIVE: Installed = inst(true, false);
    const FLATPAK: Installed = inst(false, true);
    const BOTH: Installed = inst(true, true);
    const ALL: [Installed; 4] = [NONE, NATIVE, FLATPAK, BOTH];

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
    fn mpv_target_cases_report_the_pick_and_only_auto_names_the_other_install() {
        struct Case {
            name: &'static str,
            resolved: Result<Target, ResolveError>,
            installs: &'static [Installed],
            custom_resolves: bool,
            expected: CheckResult,
        }
        let pin = |kind| Ok(target(kind, ChosenBy::Pinned, None));
        let auto = |kind| Ok(target(kind, ChosenBy::Auto, None));
        let not_found = "install mpv, or set [mpv] install = \"custom\" and command in config.toml";
        let cases = [
            Case {
                name: "auto native alone",
                resolved: auto(Kind::Native),
                installs: &[NATIVE],
                custom_resolves: false,
                expected: ok("mpv", "native"),
            },
            Case {
                name: "pinned custom that resolves",
                resolved: pin(Kind::Custom),
                installs: &ALL,
                custom_resolves: true,
                expected: ok("mpv", "custom"),
            },
            Case {
                name: "nothing found",
                resolved: Err(ResolveError::NotFound),
                installs: &[NONE],
                custom_resolves: false,
                expected: fail("mpv", "not found").with_action(not_found),
            },
            Case {
                name: "pinned flatpak but not installed",
                resolved: Err(ResolveError::NotInstalled(Kind::Flatpak)),
                installs: &[NATIVE],
                custom_resolves: false,
                expected: fail(
                    "mpv",
                    "[mpv] install is \"flatpak\" but it is not installed",
                )
                .with_action("install it, or change [mpv] install in config.toml"),
            },
            Case {
                name: "custom with an empty command",
                resolved: Err(ResolveError::NoCustomCommand),
                installs: &[BOTH],
                custom_resolves: true,
                expected: fail("mpv", "[mpv] install is \"custom\" but command is empty")
                    .with_action("set [mpv] command in config.toml"),
            },
        ];
        for c in cases {
            for &installed in c.installs {
                let got = check_mpv_target(&c.resolved, installed, c.custom_resolves);
                assert_eq!(got, c.expected, "{} ({installed:?})", c.name);
            }
        }
    }

    #[test]
    fn custom_command_resolves_checks_path_names_and_absolute_paths() {
        assert!(custom_command_resolves("true"));
        assert!(!custom_command_resolves("tsuzuki-not-a-real-binary"));
        assert!(!custom_command_resolves("/definitely/not/here/mpv"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempdir().unwrap();
            let fake = dir.path().join("fake-mpv");
            std_fs::write(&fake, b"#!/bin/sh\n").unwrap();
            std_fs::set_permissions(&fake, std_fs::Permissions::from_mode(0o755)).unwrap();
            assert!(custom_command_resolves(&fake.to_string_lossy()));
        }
    }

    #[test]
    fn flatpak_probe_paths_keeps_roots_then_targets_with_files_probed_by_parent_dir() {
        let dir = tempdir().unwrap();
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
    fn flatpak_access_cases_name_only_hidden_roots_and_never_guess() {
        struct Case {
            name: &'static str,
            cli_found: bool,
            probes: Vec<(String, Option<String>)>,
            expected: CheckResult,
        }
        let p = |root: &str, answer: Option<&str>| (root.to_string(), answer.map(str::to_string));
        let unverified = || {
            warn("mpv permissions", "folder access not verified")
                .with_action("flatpak info --file-access=<root> io.mpv.Mpv")
        };
        let cases = [
            Case {
                name: "names only the hidden roots",
                cli_found: true,
                probes: vec![
                    p("/a", Some("read-only")),
                    p("/b", Some("hidden")),
                    p("/c", Some("hidden")),
                ],
                expected: warn("mpv permissions", "can't see: /b, /c")
                    .with_action("flatpak override --user --filesystem=/b:ro io.mpv.Mpv"),
            },
            Case {
                name: "an empty answer beats a known hidden one",
                cli_found: true,
                probes: vec![p("/a", Some("hidden")), p("/b", Some(""))],
                expected: unverified(),
            },
            Case {
                name: "a missing answer beats a known hidden one",
                cli_found: true,
                probes: vec![p("/a", Some("hidden")), p("/b", None)],
                expected: unverified(),
            },
            Case {
                name: "flatpak CLI not found",
                cli_found: false,
                probes: vec![p("/a", Some("read-only"))],
                expected: warn(
                    "mpv permissions",
                    "folder access not verified (flatpak CLI not found)",
                ),
            },
        ];
        for c in cases {
            let got = check_flatpak_access(c.cli_found, &c.probes);
            assert_eq!(got, c.expected, "{}", c.name);
        }
    }

    #[test]
    fn tsuzuki_lua_cases_report_script_state_and_whether_fix_applies() {
        struct Case {
            name: &'static str,
            kind: Kind,
            has_path: bool,
            content: Option<&'static str>,
            expected: CheckResult,
            needs_fix: bool,
        }
        let fix = "tsuzuki doctor --fix";
        let missing = || fail("mpv script", "script not installed").with_action(fix);
        let cases = [
            Case {
                name: "matches the bundled script",
                kind: Kind::Flatpak,
                has_path: true,
                content: Some(BUNDLED_SCRIPT),
                expected: ok("mpv script", "script up to date"),
                needs_fix: false,
            },
            Case {
                name: "stale content",
                kind: Kind::Custom,
                has_path: true,
                content: Some("-- old\n"),
                expected: fail("mpv script", "script out of date").with_action(fix),
                needs_fix: true,
            },
            Case {
                name: "blank content counts as not installed",
                kind: Kind::Native,
                has_path: true,
                content: Some(" \n\t\n"),
                expected: missing(),
                needs_fix: true,
            },
            Case {
                name: "native with an unknown script folder",
                kind: Kind::Native,
                has_path: false,
                content: None,
                expected: fail("mpv script", "script folder unknown").with_action(
                    "set [mpv] install = \"custom\" with command and script_path in config.toml",
                ),
                needs_fix: false,
            },
        ];
        for c in cases {
            let dir = tempdir().unwrap();
            let script = dir.path().join("scripts").join("tsuzuki.lua");
            if let Some(content) = c.content {
                std_fs::create_dir_all(script.parent().unwrap()).unwrap();
                std_fs::write(&script, content).unwrap();
            }
            let path = c.has_path.then(|| script.clone());
            let outcome = check_tsuzuki_lua(&target(c.kind, ChosenBy::Auto, path));
            assert_eq!(outcome.result, c.expected, "{}", c.name);
            assert_eq!(
                outcome.needs_fix,
                c.needs_fix.then_some(script),
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn install_script_cases_write_bundled_content_without_stray_files() {
        for stale in [None, Some("-- stale\n")] {
            let dir = tempdir().unwrap();
            let scripts = dir.path().join("does").join("not").join("exist");
            let script = scripts.join("tsuzuki.lua");
            if let Some(stale) = stale {
                std_fs::create_dir_all(&scripts).unwrap();
                std_fs::write(&script, stale).unwrap();
            }

            install_script(&script).unwrap();

            assert_eq!(std_fs::read_to_string(&script).unwrap(), BUNDLED_SCRIPT);
            let names: Vec<_> = std_fs::read_dir(&scripts)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, vec![std::ffi::OsString::from("tsuzuki.lua")]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_script_symlink_cases_update_the_target_and_keep_the_link() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("tsuzuki.lua");

        // Live link: the linked file is updated, the link stays.
        let real = dir.path().join("dotfiles.lua");
        std_fs::write(&real, "-- stale\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        install_script(&link).unwrap();
        assert_eq!(std_fs::read_link(&link).unwrap(), real);
        assert_eq!(std_fs::read_to_string(&real).unwrap(), BUNDLED_SCRIPT);
        std_fs::remove_file(&link).unwrap();

        // Dangling link: errors and is left untouched.
        let gone = dir.path().join("gone.lua");
        std::os::unix::fs::symlink(&gone, &link).unwrap();
        assert!(install_script(&link).is_err());
        assert_eq!(std_fs::read_link(&link).unwrap(), gone);
        assert!(!gone.exists());
    }

    #[cfg(unix)]
    #[test]
    fn mpv_log_dirs_cases_tell_missing_readable_and_unreadable_apart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let existing = dir.path().join("mpv-log");
        std_fs::create_dir_all(&existing).unwrap();
        let readable = dir.path().join("readable");
        std_fs::create_dir_all(&readable).unwrap();
        let missing = dir.path().join("never-created");
        std_fs::set_permissions(&existing, std_fs::Permissions::from_mode(0o000)).unwrap();

        let results = check_mpv_log_dirs(&[missing, readable, existing.clone()]);

        // Restore so tempdir cleanup can remove it.
        std_fs::set_permissions(&existing, std_fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            results,
            vec![
                ok("mpv log", "log folder not created yet"),
                ok("mpv log", "log folder readable"),
                fail("mpv log", "log folder unreadable")
                    .with_action(format!("check permissions on {}", existing.display())),
            ]
        );
    }

    #[test]
    fn summarize_tracked_roots_cases_name_every_unreachable_root() {
        let rc = |r: &str, valid| RootCheck {
            root: r.to_string(),
            valid,
        };
        let cases = [
            Case {
                name: "none configured is ok, not absent",
                input: vec![],
                expected: ok("library", "no folders yet").with_action("tsuzuki add <path>"),
            },
            Case {
                name: "one folder, singular",
                input: vec![rc("~/A", true)],
                expected: ok("library", "1 folder"),
            },
            Case {
                name: "two folders, plural",
                input: vec![rc("~/A", true), rc("~/A/B", true)],
                expected: ok("library", "2 folders"),
            },
            Case {
                name: "names every unreachable root, not just the first",
                input: vec![rc("~/A", false), rc("~/M", false), rc("~/Ok", true)],
                expected: fail("library", "can't reach: ~/A, ~/M"),
            },
        ];
        for c in cases {
            assert_eq!(summarize_tracked_roots(&c.input), c.expected, "{}", c.name);
        }
    }

    fn orphan_record(root: &str, name: &str) -> SeriesRecord {
        SeriesRecord {
            root: root.to_string(),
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

    fn orphan(root: &str, name: &str) -> Orphan {
        Orphan {
            root: root.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn find_orphans_cases_flag_only_records_missing_from_reachable_roots() {
        type Pairs = &'static [(&'static str, &'static str)];
        struct Case {
            name: &'static str,
            dirs: &'static [&'static str],
            roots: &'static [&'static str],
            reachable: &'static [&'static str],
            records: Pairs,
            orphans: Pairs,
        }
        let cases = [
            Case {
                name: "an unreachable root is skipped, not read as all its series gone",
                dirs: &[],
                roots: &["U"],
                reachable: &[],
                records: &[("U", "Monster")],
                orphans: &[],
            },
            Case {
                name: "a nested root is not its parent's series, so that record is stale",
                dirs: &["A/Rewatch/Bleach", "A/Monster"],
                roots: &["A", "A/Rewatch"],
                reachable: &["A", "A/Rewatch"],
                records: &[("A", "Rewatch"), ("A", "Monster"), ("A/Rewatch", "Bleach")],
                orphans: &[("A", "Rewatch")],
            },
        ];
        for c in cases {
            let dir = tempdir().unwrap();
            for d in c.dirs {
                std_fs::create_dir_all(dir.path().join(d)).unwrap();
            }
            let abs = |p: &str| dir.path().join(p).to_string_lossy().into_owned();
            let mut config = Config::default();
            config.roots.paths = c.roots.iter().map(|r| abs(r)).collect();
            let state = State {
                series: c
                    .records
                    .iter()
                    .map(|(r, n)| orphan_record(&abs(r), n))
                    .collect(),
                mal_links: Vec::new(),
            };
            let reachable: Vec<String> = c.reachable.iter().map(|r| abs(r)).collect();
            let expected: Vec<Orphan> = c.orphans.iter().map(|(r, n)| orphan(&abs(r), n)).collect();
            assert_eq!(
                find_orphans(&config, &state, &reachable, None),
                expected,
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn orphan_check_result_counts_orphans_with_the_exact_forget_command() {
        let stale = |msg: &str| {
            warn("stale records", msg).with_action("tsuzuki doctor --fix --forget-orphans")
        };
        let cases = [
            Case {
                name: "none",
                input: vec![],
                expected: ok("stale records", "none found"),
            },
            Case {
                name: "two, plural",
                input: vec![orphan("~/A", "Monster"), orphan("~/A", "One Piece")],
                expected: stale("2 shows no longer on disk"),
            },
        ];
        for c in cases {
            assert_eq!(orphan_check_result(&c.input), c.expected, "{}", c.name);
        }
    }

    #[test]
    fn check_mal_auth_cases_map_every_token_status() {
        use crate::mal::TokenStatus;
        let (a, login) = ("MyAnimeList", "tsuzuki sync login");
        let set_up = "set [mal] client_id in config.toml, then run `tsuzuki sync login`";
        let cases = [
            Case {
                name: "not configured",
                input: TokenStatus::NotConfigured,
                expected: warn(a, "not configured").with_action(set_up),
            },
            Case {
                name: "valid token",
                input: TokenStatus::Valid {
                    expires_in_secs: 1800,
                },
                expected: ok(a, "signed in"),
            },
            Case {
                name: "refreshed token",
                input: TokenStatus::Refreshed {
                    expires_in_secs: 3600,
                },
                expected: ok(a, "signed in"),
            },
            Case {
                name: "refresh rejected",
                input: TokenStatus::RefreshRejected("invalid_grant".to_string()),
                expected: fail(a, "sign-in expired").with_action(login),
            },
            Case {
                name: "network error from a missing curl",
                input: TokenStatus::NetworkError(crate::http::CURL_MISSING.to_string()),
                expected: warn(a, "could not verify sign-in (curl not installed)")
                    .with_action("install curl"),
            },
            Case {
                name: "other network errors warn, never fail",
                input: TokenStatus::NetworkError("timed out".to_string()),
                expected: warn(a, "could not verify sign-in (network error)"),
            },
        ];
        for c in cases {
            assert_eq!(check_mal_auth(&c.input), c.expected, "{}", c.name);
        }
    }

    #[test]
    fn entry_timestamps_cases_count_only_entries_dated_after_now() {
        let now = SystemTime::now();
        let at = |secs: i64| {
            if secs >= 0 {
                now + Duration::from_secs(secs as u64)
            } else {
                now - Duration::from_secs(-secs as u64)
            }
        };
        let future =
            |msg: &str| Some(warn("mpv timestamps", msg).with_action("check the system clock"));
        let cases = [
            Case {
                name: "at or before now is silent",
                input: vec![-1, 0],
                expected: None,
            },
            Case {
                name: "counts only the future ones among mixed entries",
                input: vec![-60, 60, 86_400],
                expected: future(
                    "2 log entries dated in the future, which can reactivate dropped series",
                ),
            },
        ];
        for c in cases {
            let mtimes: Vec<_> = c.input.iter().map(|&s| at(s)).collect();
            assert_eq!(
                check_entry_timestamps(&mtimes, now),
                c.expected,
                "{}",
                c.name
            );
        }
    }

    fn hist(titles: &[&str]) -> History {
        History::parse(
            &titles
                .iter()
                .enumerate()
                .map(|(i, t)| format!("1\tid-{i}\t{t}\n"))
                .collect::<String>(),
        )
    }

    fn ani_record(name: &str) -> SeriesRecord {
        SeriesRecord {
            current_relative_path: String::new(),
            position_seconds: 300.0,
            episode_number: Some(9),
            ..orphan_record(ani_cli::ROOT, name)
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
            stale: &[],
        }
    }

    #[test]
    fn check_ani_cli_cases_report_each_problem_where_it_belongs() {
        struct Case {
            name: &'static str,
            mutate: fn(&mut AniCliFacts),
            expected: Section,
        }
        let ready = || ok("ani-cli", "ready");
        let cases = [
            Case {
                name: "a missing menu alone is the failing headline, never ready",
                mutate: |f| {
                    f.menu = "rofi";
                    f.menu_resolves = false;
                },
                expected: sec(
                    "ani-cli",
                    fail("ani-cli menu", "menu `rofi` not found").with_action(
                        "install it (ani-cli needs a menu program), or set ANI_CLI_MENU",
                    ),
                    vec![],
                ),
            },
            Case {
                name: "a player other than mpv warns under ready",
                mutate: |f| f.player_env = Some("vlc"),
                expected: sec(
                    "ani-cli",
                    ready(),
                    vec![
                        warn(
                            "ani-cli player",
                            "ANI_CLI_PLAYER is vlc; only mpv is tracked",
                        )
                        .with_action(
                            "unset ANI_CLI_PLAYER, or use mpv, to have your watching recorded",
                        ),
                    ],
                ),
            },
            Case {
                name: "mpv as the player is fine",
                mutate: |f| f.player_env = Some("mpv"),
                expected: sec("ani-cli", ready(), vec![]),
            },
            Case {
                name: "skipped fractional entries are counted",
                mutate: |f| f.decimal_skipped = 2,
                expected: sec(
                    "ani-cli",
                    ready(),
                    vec![warn(
                        "ani-cli entries",
                        "2 for fractional episodes aren't tracked",
                    )],
                ),
            },
        ];
        for c in cases {
            let history = hist(&["Blue Lock"]);
            let mut facts = healthy(&history, Path::new("/h/ani-hsts"));
            (c.mutate)(&mut facts);
            assert_eq!(check_ani_cli(&facts), c.expected, "{}", c.name);
        }
    }

    #[test]
    fn find_ani_cli_orphans_flags_only_records_whose_title_left_history() {
        let state = State {
            series: vec![
                ani_record("Blue Lock"),
                ani_record("Gone Show"),
                ani_record("Twin"),
                SeriesRecord {
                    root: "~/Anime".to_string(),
                    ..ani_record("Folder Show")
                },
            ],
            mal_links: Vec::new(),
        };
        let gone = |name| orphan(ani_cli::ROOT, name);

        assert_eq!(
            find_ani_cli_orphans(&state, &hist(&["Blue Lock", "Twin", "Twin"])),
            vec![gone("Gone Show")]
        );
        // An empty history leaves every ani-cli record stale, never a folder record.
        assert_eq!(
            find_ani_cli_orphans(&state, &hist(&[])),
            vec![gone("Blue Lock"), gone("Gone Show"), gone("Twin")]
        );
    }
}
