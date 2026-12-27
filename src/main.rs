mod ani_cli;
mod anitomy;
mod cli;
mod config;
mod doctor;
mod exclude;
mod http;
mod launch;
mod live;
mod mal;
mod mpv;
mod overview;
mod pause_drop;
mod picker;
mod reconcile;
mod roots;
mod script_log;
mod series;
mod state;
mod sync;
mod target;
#[cfg(test)]
mod testutil;
mod update;

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;

use cli::{Cli, Command, ConfigCommand, SyncCommand};
use config::Config;
use overview::SeriesOverview;
use series::Reach;
use state::{SeriesRecord, State, Status};

fn main() -> ExitCode {
    let cli = Cli::parse();

    let config_path = match config::config_path() {
        Ok(path) => path,
        Err(e) => return fail(&format!("could not resolve config path: {e}")),
    };
    let mut config = match config::read(&config_path) {
        Ok(config) => config,
        Err(e) => {
            return fail(&format!(
                "could not read config at {}: {e}",
                config_path.display()
            ));
        }
    };

    let state_path = match state::state_path() {
        Ok(path) => path,
        Err(e) => return fail(&format!("could not resolve state path: {e}")),
    };

    let home = dirs::home_dir();
    let is_tty = picker::stdin_is_tty();

    dispatch(
        cli.command.unwrap_or(Command::Resume {
            series: None,
            root: None,
        }),
        &mut config,
        &config_path,
        &state_path,
        home.as_deref(),
        is_tty,
    )
}

/// `is_tty` is resolved once in `main` and passed down as a plain `bool`, so
/// tests can force it.
fn dispatch(
    command: Command,
    config: &mut Config,
    config_path: &Path,
    state_path: &Path,
    home: Option<&Path>,
    is_tty: bool,
) -> ExitCode {
    match command {
        Command::Resume { series, root } => {
            resume_command(series, root, config, state_path, home, is_tty)
        }
        Command::Status => status_command(config, state_path, home),
        Command::List => list_command(config, state_path, home),
        Command::Add { paths } => add_command(&paths, config, config_path, home),
        Command::Start { series, root } => {
            start_command(series, root, config, state_path, home, is_tty)
        }
        Command::Pause { series, root } => {
            pause_command(&series, root.as_deref(), config, state_path, home)
        }
        Command::Drop { series, root } => {
            drop_command(&series, root.as_deref(), config, state_path, home)
        }
        Command::Exclude { paths, .. } if paths.is_empty() => {
            suggest_candidates_command(config);
            ExitCode::SUCCESS
        }
        Command::Exclude { paths, root } => {
            exclude_command(&paths, root.as_deref(), config, config_path)
        }
        Command::Sync { action } => match action {
            None => sync_command(false, config, state_path, home),
            Some(SyncCommand::Status) => sync_command(true, config, state_path, home),
            Some(SyncCommand::Login) => sync_login_command(config),
            Some(SyncCommand::Link {
                series,
                mal_id,
                root,
            }) => sync_link_command(&series, mal_id, root.as_deref(), config, state_path, home),
            Some(SyncCommand::Exclude { targets, root }) => sync_exclude_command(
                &targets,
                root.as_deref(),
                config,
                config_path,
                state_path,
                home,
            ),
        },
        Command::Config { action } => match action {
            None => config_show_command(config, config_path),
            Some(ConfigCommand::Edit) => config_edit_command(config_path),
        },
        Command::Doctor {
            fix,
            forget_orphans,
        } => doctor_command(fix, forget_orphans, config, state_path, home),
        Command::Update => update_command(),
    }
}

/// `tsuzuki add <path>...`: validates and persists new tracked roots. A
/// failing path doesn't stop the rest; config is written once, and the
/// per-path lines are printed only after that write succeeds.
fn add_command(
    paths: &[PathBuf],
    config: &mut Config,
    config_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    let mut lines: Vec<(String, String)> = Vec::new();
    let mut changed = false;
    let mut failed = false;
    let mut added_ani_cli = false;
    let mut added_roots: Vec<PathBuf> = Vec::new();
    for path in paths {
        if path == Path::new(ani_cli::SOURCE_ARG) {
            if config.ani_cli.enabled {
                lines.push((ani_cli::SOURCE_ARG.to_string(), "already tracked".into()));
            } else {
                config.ani_cli.enabled = true;
                changed = true;
                added_ani_cli = true;
                lines.push((ani_cli::SOURCE_ARG.to_string(), "added".into()));
            }
            continue;
        }
        match roots::add_root(config, path) {
            Ok(roots::AddOutcome::AlreadyTracked(as_typed)) => {
                lines.push((as_typed.display().to_string(), "already tracked".into()));
            }
            Ok(roots::AddOutcome::Added(as_typed)) => {
                changed = true;
                added_roots.push(as_typed.clone());
                lines.push((as_typed.display().to_string(), "added".into()));
            }
            Err(e) => {
                let _ = fail(&e.to_string());
                failed = true;
            }
        }
    }
    if changed && let Err(e) = config::write(config_path, config) {
        return fail(&format!(
            "could not write config at {}: {e}",
            config_path.display()
        ));
    }
    // Counted after the write, so a root that is also a child of another root
    // is treated as the root it now is. Depth-1 only: cost scales with series.
    let tracked = roots::tracked_real_paths(config, home);
    for (subject, result) in &mut lines {
        if let Some(root) = added_roots
            .iter()
            .find(|r| r.display().to_string() == *subject)
        {
            let expanded = roots::expand_tilde(root, home);
            let count = series::series_in_root(&expanded, &tracked, &config.roots.video_extensions)
                .map_or(0, |s| s.len());
            *result = match count {
                0 => "added (no series found)".to_string(),
                1 => "added (1 series)".to_string(),
                n => format!("added ({n} series)"),
            };
        }
    }
    for (subject, result) in &lines {
        confirm(subject, result);
    }
    if !added_roots.is_empty() {
        println!("→ tsuzuki");
    } else if added_ani_cli {
        println!("→ tsuzuki doctor");
    }
    exit_code(failed)
}

/// True before anything is tracked: no root and ani-cli not enabled.
fn has_no_sources(config: &Config) -> bool {
    config.roots.paths.is_empty() && !config.ani_cli.enabled
}

fn exit_code(failed: bool) -> ExitCode {
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `tsuzuki exclude <path>... [--root <root>]`: resolves each path against
/// tracked roots and persists the exclusions. A failing path doesn't stop
/// the rest; config is written once, and the per-path lines are printed only
/// after that write succeeds.
fn exclude_command(
    paths: &[String],
    root: Option<&Path>,
    config: &mut Config,
    config_path: &Path,
) -> ExitCode {
    let mut lines = Vec::new();
    let mut changed = false;
    let mut failed = false;
    for path in paths {
        match exclude::exclude(config, Path::new(path), root) {
            Ok(exclude::ExcludeOutcome::AlreadyExcluded {
                root,
                relative_path,
            }) => {
                lines.push((
                    format!("\"{relative_path}\""),
                    format!("already excluded (under {root})"),
                ));
            }
            Ok(exclude::ExcludeOutcome::Excluded {
                root,
                relative_path,
            }) => {
                changed = true;
                lines.push((
                    format!("\"{relative_path}\""),
                    format!("excluded (under {root})"),
                ));
            }
            Err(exclude::ExcludeError::Ambiguous {
                relative_path,
                matches,
            }) => {
                let roots: Vec<String> = matches.into_iter().map(|m| m.root).collect();
                let _ = print_ambiguous(&relative_path, "exclude", &roots);
                failed = true;
            }
            Err(e) => {
                let _ = fail(&e.to_string());
                failed = true;
            }
        }
    }
    if changed && let Err(e) = config::write(config_path, config) {
        return fail(&format!(
            "could not write config at {}: {e}",
            config_path.display()
        ));
    }
    for (subject, result) in &lines {
        confirm(subject, result);
    }
    exit_code(failed)
}

/// `tsuzuki sync exclude [target]... [--root <root>]`: keeps each series, or
/// each named root's series, out of MAL sync. A bare `--root` excludes that
/// root; with targets, `--root` picks the root a series name lives under. A
/// failing target doesn't stop the rest; config is written once, and the lines
/// are printed only after that write succeeds.
fn sync_exclude_command(
    targets: &[String],
    root_arg: Option<&Path>,
    config: &mut Config,
    config_path: &Path,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    const COMMAND: &str = "sync exclude";
    // ani-cli shows exist only in state, so naming one needs it.
    let state = if config.ani_cli.enabled {
        match state::read(state_path) {
            Ok(state) => state,
            Err(e) => {
                return fail(&format!(
                    "could not read state at {}: {e}",
                    state_path.display()
                ));
            }
        }
    } else {
        State::default()
    };
    let mut lines = Vec::new();
    let mut changed = false;
    let mut failed = false;
    let mut record = |config: &mut Config, subject: String, root: &str, series: Option<&str>| {
        let result = match sync::add_sync_exclusion(config, root, series) {
            sync::SyncExclusionOutcome::Added => {
                changed = true;
                "excluded from sync"
            }
            sync::SyncExclusionOutcome::AlreadyExcluded => "already excluded from sync",
        };
        lines.push((subject, result));
    };
    if targets.is_empty() {
        match root_arg.map(|r| target::resolve_scope_root(config, r, home)) {
            Some(Some(root)) => record(
                config,
                format!("{} (root)", scope_label(&root)),
                &root,
                None,
            ),
            Some(None) => {
                let _ = print_target_error(
                    &target::TargetError::RootNotFound(
                        root_arg.unwrap().to_string_lossy().into_owned(),
                    ),
                    COMMAND,
                );
                failed = true;
            }
            None => {}
        }
    }
    for name in targets {
        let resolved = match root_arg {
            Some(_) => target::resolve_series_root(config, &state, name, root_arg, home)
                .map(target::Resolved::Series)
                .map_err(|e| print_target_error(&e, COMMAND)),
            None => target::resolve_positional(config, &state, name, home)
                .map_err(|e| print_positional_error(&e, COMMAND)),
        };
        match resolved {
            Ok(target::Resolved::Series(root)) => {
                record(config, format!("\"{name}\""), &root, Some(name));
            }
            Ok(target::Resolved::Root(root)) => {
                record(
                    config,
                    format!("{} (root)", scope_label(&root)),
                    &root,
                    None,
                );
            }
            Err(_) => failed = true,
        }
    }
    if changed && let Err(e) = config::write(config_path, config) {
        return fail(&format!(
            "could not write config at {}: {e}",
            config_path.display()
        ));
    }
    for (subject, result) in &lines {
        confirm(subject, result);
    }
    exit_code(failed)
}

/// Bare `tsuzuki exclude`: lists suggested OVA/Special/Movie
/// candidates with the `exclude` command for each. Never excludes anything
/// itself.
fn suggest_candidates_command(config: &Config) {
    let candidates = exclude::suggest_candidates(config, dirs::home_dir().as_deref());

    if candidates.is_empty() {
        println!("No likely specials, OVAs or movies found under any tracked root.");
        if has_no_sources(config) {
            println!("→ tsuzuki add <path>");
        }
        return;
    }

    println!("Likely specials, OVAs or movies (not yet excluded):");
    println!();
    for candidate in &candidates {
        println!("⚠ {}", candidate.relative_path);
        println!("  → tsuzuki exclude \"{}\"", candidate.relative_path);
    }
}

/// Bare `tsuzuki config`: prints the config path as a `#` comment header,
/// then the resolved config (defaults filled in for anything missing on
/// disk), then a pointer to `config edit`.
fn config_show_command(config: &Config, config_path: &Path) -> ExitCode {
    println!("# {}", config_path.display());
    println!();
    print!(
        "{}",
        toml::to_string_pretty(config).expect("Config always serializes")
    );
    println!();
    println!("→ tsuzuki config edit");
    ExitCode::SUCCESS
}

/// `tsuzuki config edit`: opens config.toml in `$EDITOR` and waits for it to
/// exit. No fallback editor is guessed if `$EDITOR` is unset. Re-reads the
/// file afterwards so a syntax error surfaces immediately.
fn config_edit_command(config_path: &Path) -> ExitCode {
    let editor = match std::env::var("EDITOR") {
        Ok(e) if !e.is_empty() => e,
        _ => {
            return fail("$EDITOR is not set — set it to open config.toml, e.g. export EDITOR=vim");
        }
    };

    if let Err(e) = std::process::Command::new(&editor)
        .arg(config_path)
        .status()
    {
        return fail(&format!("could not launch $EDITOR (\"{editor}\"): {e}"));
    }

    match config::read(config_path) {
        Ok(_) => {
            println!("✓ config saved");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("config.toml now has a syntax error: {e}")),
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::FAILURE
}

/// Fails before any work when `curl` is missing, for the commands that reach
/// the network.
fn require_curl(command: &str) -> Result<(), ExitCode> {
    if http::curl_available() {
        Ok(())
    } else {
        Err(fail(&format!(
            "{} — `{command}` needs it",
            http::CURL_MISSING
        )))
    }
}

/// `✓ <subject> — <result>`, the confirmation line shared by `add`,
/// `exclude`, `pause`, `drop`, and `sync link`.
fn confirm(subject: &str, result: &str) {
    println!("✓ {subject} — {result}");
}

/// Reads `state.toml`, runs the shared `reconcile` pass, and persists the
/// result only if it changed.
fn reconcile_state(
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> Result<State, ExitCode> {
    let mut state = read_state(state_path)?;

    let before = state.clone();
    {
        let _notice = live::Notice::after(live::GRACE);
        reconcile::reconcile(config, &mut state, home, Reach::Everything);
    }

    if state != before {
        state::write(state_path, &state).map_err(|e| write_failed(state_path, &e))?;
    }

    Ok(state)
}

fn read_state(state_path: &Path) -> Result<State, ExitCode> {
    state::read(state_path).map_err(|e| {
        fail(&format!(
            "could not read state at {}: {e}",
            state_path.display()
        ))
    })
}

fn write_failed(state_path: &Path, e: &std::io::Error) -> ExitCode {
    fail(&format!(
        "could not write state at {}: {e}",
        state_path.display()
    ))
}

/// The series a command shows, from reconciled state, as far as `Reach` goes.
type Listing = fn(&Config, &State, Option<&Path>, Reach) -> Vec<SeriesOverview>;

/// [`reconcile_state`] plus the command's `listing`. With `live` it returns
/// early with what is ready when the rest waits on a slow drive.
fn load(
    listing: Listing,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    live: bool,
) -> Result<live::Loading, ExitCode> {
    let saved = read_state(state_path)?;
    let (config, home, before) = (config.clone(), home.map(Path::to_path_buf), saved.clone());
    let lookup = move |reach| {
        let mut state = before.clone();
        reconcile::reconcile(&config, &mut state, home.as_deref(), reach);
        let items = listing(&config, &state, home.as_deref(), reach);
        live::Snapshot {
            state,
            items,
            reach,
        }
    };
    let mut loading = live::Loading::start(Arc::new(lookup), saved, state_path, live);
    check_saved(&mut loading, state_path)?;
    Ok(loading)
}

/// Fails if the last write of the reconciled state did.
fn check_saved(loading: &mut live::Loading, state_path: &Path) -> Result<(), ExitCode> {
    match loading.take_save_error() {
        Some(e) => Err(write_failed(state_path, &e)),
        None => Ok(()),
    }
}

/// What `resume` and `start` do differently in [`play_command`].
struct PlayCommand {
    name: &'static str,
    /// The verb for a series named on the command line.
    named_verb: &'static str,
    verb: fn(&SeriesOverview) -> &'static str,
    listing: Listing,
    prompt: &'static str,
    label: fn(&SeriesOverview) -> String,
}

/// Loads the series of `command`, plays the one named by `series`/`root`, or
/// picks from a list that is still growing. `Continue` hands over the finished
/// list and its scope when nothing had to be shown early.
fn play_command(
    command: &PlayCommand,
    series: Option<String>,
    root: Option<&Path>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    is_tty: bool,
) -> ControlFlow<ExitCode, (live::Loading, launch::Launch, Option<String>)> {
    let live = is_tty && console::Term::stderr().is_term();
    let has_target = series.is_some() || root.is_some();
    // A named series is played without showing the list, unless the name is a root's.
    let may_list = series.as_deref().is_none_or(|name| {
        root.is_none()
            && (name == ani_cli::SOURCE_ARG
                || config
                    .roots
                    .paths
                    .iter()
                    .any(|r| roots::root_folder_name(r).as_deref() == Some(name)))
    });
    let listing: Listing = if may_list {
        command.listing
    } else {
        |_, _, _, _| Vec::new()
    };
    let ready = load(listing, config, state_path, home, live).and_then(|mut loading| {
        if has_target {
            let roots: Vec<PathBuf> = config
                .roots
                .paths
                .iter()
                .map(|r| roots::expand_tilde(Path::new(r), home))
                .collect();
            loading.wait_for_target(series.as_deref(), &roots);
            loading.save();
            check_saved(&mut loading, state_path)?;
        }
        Ok((loading, launch_target(config, state_path, home)?))
    });
    let (mut loading, mpv) = match ready {
        Ok(v) => v,
        Err(code) => return ControlFlow::Break(code),
    };

    let scope = resolve_scope(
        series,
        root,
        config,
        loading.state(),
        state_path,
        &mpv,
        home,
        command.name,
        command.named_verb,
    )?;
    loading.limit_to(scope.clone());
    loading.wait_for_any();
    if let Err(code) = check_saved(&mut loading, state_path) {
        return ControlFlow::Break(code);
    }
    if loading.is_complete() {
        return ControlFlow::Continue((loading, mpv, scope));
    }

    let many_sources = config.roots.paths.len() + usize::from(config.ani_cli.enabled) > 1;
    let (mut loading, picked) = loading.pick(
        command.prompt,
        many_sources,
        command.label,
        |prompt, rows, updates| picker::interactive_select(prompt, rows, Some(updates)),
    );
    if let Err(code) = check_saved(&mut loading, state_path) {
        return ControlFlow::Break(code);
    }
    ControlFlow::Break(match picked {
        Some(o) => play_series(
            config,
            loading.state(),
            state_path,
            &mpv,
            &o.root,
            &o.name,
            home,
            (command.verb)(&o),
        ),
        None => ExitCode::FAILURE,
    })
}

/// Resolves the mpv `resume`/`start` launch and refuses when its
/// `tsuzuki.lua` is missing or blank, since nothing watched would be tracked.
/// A script that differs from the bundled one still launches; `doctor`
/// reports it.
fn launch_target(
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> Result<launch::Launch, ExitCode> {
    let target = mpv::resolve_here(&config.mpv, home).map_err(|e| fail(&e.to_string()))?;
    mpv::require_script(&target).map_err(|e| fail(&e.to_string()))?;
    Ok(launch::Launch {
        target,
        log_path: launch::log_path(state_path),
    })
}

/// Opens `url` with `program` (`xdg-open`), fire-and-forget; an `Err` means it
/// could not be started.
fn open_in_browser(program: &str, url: &str) -> std::io::Result<()> {
    std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// The resolved file, starting position, and episode number to play.
struct PlaybackTarget {
    file: PathBuf,
    position_seconds: f64,
    episode_number: u32,
    season: Option<u32>,
    /// A live record's saved file is gone, so playback restarts at the first episode.
    record_lost: bool,
}

/// Resolves the file and position to play for a series. An `in_progress` or
/// `paused` record resumes at its saved position; a `dropped` or `completed`
/// record, or no record, starts at the first episode at 0. `None` means the
/// series has no video files.
///
/// The episode number comes from `anitomy::episode_identity`, not
/// `record.episode_number`, since the start-fresh case has no usable record.
fn playback_target(
    config: &Config,
    home: Option<&Path>,
    root: &str,
    name: &str,
    record: Option<&SeriesRecord>,
) -> Option<PlaybackTarget> {
    let expanded_root = roots::expand_tilde(Path::new(root), home);
    let series_path = expanded_root.join(name);
    let excluded = exclude::excluded_paths_for_root(config, root, home);
    let ordered =
        series::ordered_episodes_excluding(&series_path, &config.roots.video_extensions, &excluded)
            .ok()?;
    if ordered.is_empty() {
        return None;
    }

    // `Some((idx, position))` only when the record's file is found in the
    // current ordering; index and position resolve together or not at all.
    let resolved = record
        .filter(|r| !matches!(r.status, Status::Dropped | Status::Completed))
        .and_then(|r| {
            let target = expanded_root.join(&r.current_relative_path);
            let real_target = roots::normalize(&target, home);
            ordered
                .iter()
                .position(|p| roots::normalize(p, home) == real_target)
                .map(|idx| (idx, r.position_seconds))
        });
    let record_lost = resolved.is_none()
        && record.is_some_and(|r| !matches!(r.status, Status::Dropped | Status::Completed));
    let (index, position_seconds) = resolved.unwrap_or((0, 0.0));

    let identities = anitomy::episode_identity(&ordered);
    let episode_number = identities
        .get(index)
        .map(|id| id.episode_number)
        .unwrap_or((index + 1) as u32);
    let season = identities.get(index).and_then(|id| id.season);

    Some(PlaybackTarget {
        file: ordered[index].clone(),
        position_seconds,
        episode_number,
        season,
        record_lost,
    })
}

/// `mm:ss`, or `h:mm:ss` past an hour.
fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// Launches `name` under `root` and prints a confirmation line. Every path
/// that plays a series ends here.
#[allow(clippy::too_many_arguments)]
fn play_series(
    config: &Config,
    state: &State,
    state_path: &Path,
    mpv: &launch::Launch,
    root: &str,
    name: &str,
    home: Option<&Path>,
    verb: &str,
) -> ExitCode {
    if root == ani_cli::ROOT {
        return play_ani_cli(config, state, state_path, mpv, name, home, verb);
    }
    let record = state.find(root, name);
    match playback_target(config, home, root, name, record) {
        Some(target) => {
            let lost = record.filter(|_| target.record_lost);
            if let Some(lost) = lost {
                eprintln!(
                    "⚠ \"{name}\": saved episode {} is gone (moved or renamed?)",
                    lost.current_relative_path
                );
            }
            match launch::resume_playback(mpv, &target.file, target.position_seconds) {
                Ok(()) => {
                    let series_dir = roots::expand_tilde(Path::new(root), home).join(name);
                    let timestamp = format_timestamp(target.position_seconds);
                    if target.file == series_dir {
                        println!("→ {verb} \"{name}\" ({timestamp})");
                    } else {
                        let line = if lost.is_some() {
                            format!("→ Starting \"{name}\" from the first episode")
                        } else {
                            format!("→ {verb} \"{name}\"")
                        };
                        let episode = anitomy::episode_phrase(target.season, target.episode_number);
                        println!("{line} — {episode} ({timestamp})");
                        println!("  → {}", relative_to_series(&target.file, &series_dir));
                    }
                    match lost {
                        Some(_) => reset_lost_record(state, state_path, root, name, &target, home),
                        None => ExitCode::SUCCESS,
                    }
                }
                Err(e) => fail(&format!("failed to launch mpv: {e}")),
            }
        }
        None => fail(&format!("no episodes found for \"{name}\"")),
    }
}

/// `file` relative to its series folder, or the bare file name if it isn't under
/// it or is the series itself (a loose video).
fn relative_to_series(file: &Path, series_dir: &Path) -> String {
    file.strip_prefix(series_dir)
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .or_else(|| file.file_name().map(Path::new))
        .unwrap_or(file)
        .display()
        .to_string()
}

/// Moves a lost record to the episode just launched, so `status` and later reconciles match what is on disk.
fn reset_lost_record(
    state: &State,
    state_path: &Path,
    root: &str,
    name: &str,
    target: &PlaybackTarget,
    home: Option<&Path>,
) -> ExitCode {
    let expanded_root = roots::expand_tilde(Path::new(root), home);
    let mut updated = state.clone();
    if let Some(record) = updated.find_mut(root, name) {
        record.current_relative_path = target
            .file
            .strip_prefix(&expanded_root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| name.to_string());
        record.position_seconds = 0.0;
        record.episode_number = Some(target.episode_number);
        record.season_number = target.season;
        record.updated_at = state::now_unix();
    }
    match state::write(state_path, &updated) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&format!(
            "could not write state at {}: {e}",
            state_path.display()
        )),
    }
}

/// Resumes an ani-cli show: the stored episode at the stored position, played
/// by ani-cli itself in the foreground. Refuses before launching when the
/// title can't be told in ani-cli's history, and warns afterwards if ani-cli
/// played something else or failed. When ani-cli says the episode isn't in
/// its list, a cursor right after a finished episode completes the show.
#[allow(clippy::too_many_arguments)]
fn play_ani_cli(
    config: &Config,
    state: &State,
    state_path: &Path,
    mpv: &launch::Launch,
    name: &str,
    home: Option<&Path>,
    verb: &str,
) -> ExitCode {
    let Some(record) = state.find(ani_cli::ROOT, name) else {
        return fail(&format!("no ani-cli record for \"{name}\""));
    };
    let Some(episode) = record.episode_number else {
        return fail(&format!("no episode stored for \"{name}\""));
    };
    let Some(history_path) = ani_cli::history_path_here(&config.ani_cli, home) else {
        return fail("could not resolve ani-cli's history file");
    };
    let history = match ani_cli::read_history(&history_path) {
        Ok(h) => h,
        Err(e) => {
            return fail(&format!(
                "could not read ani-cli history at {}: {e}",
                history_path.display()
            ));
        }
    };
    if !history.entries.iter().any(|e| e.title == name) {
        return fail(&format!("\"{name}\" is no longer in ani-cli's history"));
    }
    // With several lines for the title there is no single id to compare after.
    let before = history.unique(name).ok().cloned();

    println!(
        "→ {verb} \"{name}\" — {} ({})",
        anitomy::episode_phrase(None, episode),
        format_timestamp(record.position_seconds),
    );
    let command = launch::ani_cli_command(
        mpv,
        &config.ani_cli,
        name,
        episode,
        record.position_seconds,
        std::env::var("ANI_CLI_PLAYER_FLAGS").ok().as_deref(),
    );
    let log = launch::ani_cli_log_path(mpv);
    match launch::start_ani_cli(command, &log, launch::ANI_CLI_START_WAIT) {
        Ok(launch::AniCliRun::Finished) => {}
        Ok(launch::AniCliRun::Playing) => return ExitCode::SUCCESS,
        Ok(launch::AniCliRun::TimedOut) => {
            eprintln!("⚠ ani-cli is still starting; output: {}", log.display());
            return ExitCode::SUCCESS;
        }
        Ok(run) => {
            if run == launch::AniCliRun::InvalidEpisode {
                let mut updated = state.clone();
                if reconcile::complete_ani_cli_show(&mut updated, name, episode) {
                    return match state::write(state_path, &updated) {
                        Ok(()) => {
                            println!(
                                "✓ \"{name}\" — ani-cli has no episode {episode}; marked completed"
                            );
                            ExitCode::SUCCESS
                        }
                        Err(e) => fail(&format!(
                            "could not write state at {}: {e}",
                            state_path.display()
                        )),
                    };
                }
            }
            eprintln!(
                "⚠ ani-cli failed to play episode {episode}; output: {}",
                log.display()
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            return fail(&format!("failed to run {}: {e}", config.ani_cli.command));
        }
    }

    let still_same_show = before.as_ref().is_none_or(|before| {
        ani_cli::read_history(&history_path)
            .is_ok_and(|after| ani_cli::same_show_after(before, &after))
    });
    if !still_same_show {
        eprintln!("⚠ ani-cli may have played a different show titled \"{name}\"");
    }
    ExitCode::SUCCESS
}

/// Resolves an explicit `series [--root]` argument and plays it, bypassing
/// the picker whether or not there is a TTY.
#[allow(clippy::too_many_arguments)]
fn explicit_play(
    series: &str,
    root_arg: Option<&Path>,
    config: &Config,
    state: &State,
    state_path: &Path,
    mpv: &launch::Launch,
    home: Option<&Path>,
    command_name: &str,
    verb: &str,
) -> ExitCode {
    match target::resolve_series_root(config, state, series, root_arg, home) {
        Ok(root) => play_series(config, state, state_path, mpv, &root, series, home, verb),
        Err(e) => print_target_error(&e, command_name),
    }
}

/// Narrows `start`/`resume`'s picker. `Break` ends the command (a series
/// was played, or the arguments were rejected); `Continue(Some(root))` limits
/// the picker to that stored root. A bare `series` is a series first, else a
/// root's folder name (both is an error); `--root` alone is that root.
#[allow(clippy::too_many_arguments)]
fn resolve_scope(
    series: Option<String>,
    root_arg: Option<&Path>,
    config: &Config,
    state: &State,
    state_path: &Path,
    mpv: &launch::Launch,
    home: Option<&Path>,
    command_name: &str,
    verb: &str,
) -> ControlFlow<ExitCode, Option<String>> {
    match (series, root_arg) {
        (Some(series), Some(_)) => ControlFlow::Break(explicit_play(
            &series,
            root_arg,
            config,
            state,
            state_path,
            mpv,
            home,
            command_name,
            verb,
        )),
        (Some(arg), None) => match target::resolve_positional(config, state, &arg, home) {
            Ok(target::Resolved::Series(root)) => ControlFlow::Break(play_series(
                config, state, state_path, mpv, &root, &arg, home, verb,
            )),
            Ok(target::Resolved::Root(root)) => ControlFlow::Continue(Some(root)),
            Err(e) => ControlFlow::Break(print_positional_error(&e, command_name)),
        },
        (None, Some(root_arg)) => match target::resolve_scope_root(config, root_arg, home) {
            Some(root) => ControlFlow::Continue(Some(root)),
            None => ControlFlow::Break(print_target_error(
                &target::TargetError::RootNotFound(root_arg.to_string_lossy().into_owned()),
                command_name,
            )),
        },
        (None, None) => ControlFlow::Continue(None),
    }
}

/// A scoped root as shown in messages: its folder name.
fn scope_label(root: &str) -> String {
    overview::route_display(&[root]).remove(0)
}

fn print_positional_error(err: &target::PositionalError, command_name: &str) -> ExitCode {
    match err {
        target::PositionalError::NotFound(arg) => fail(&format!(
            "no tracked series or root named \"{arg}\" — run `tsuzuki list` to see tracked series"
        )),
        target::PositionalError::AmbiguousSeries { series, roots } => {
            print_ambiguous(series, command_name, roots)
        }
        target::PositionalError::AmbiguousRoot { name, roots } => {
            eprintln!(
                "✗ \"{name}\" is ambiguous — {} tracked roots share that folder name",
                roots.len()
            );
            for r in roots {
                eprintln!("  → tsuzuki {command_name} --root {r}");
            }
            ExitCode::FAILURE
        }
        target::PositionalError::Collision {
            name,
            series_roots,
            roots,
        } => {
            eprintln!("✗ \"{name}\" is both a series and a root folder name");
            for r in roots {
                eprintln!("  → tsuzuki {command_name} --root {r}");
            }
            for r in series_roots {
                eprintln!("  → tsuzuki {command_name} \"{name}\" --root {r}");
            }
            ExitCode::FAILURE
        }
    }
}

fn print_target_error(err: &target::TargetError, command_name: &str) -> ExitCode {
    match err {
        target::TargetError::NotFound(name) => fail(&format!(
            "no tracked series named \"{name}\" — run `tsuzuki list` to see tracked series"
        )),
        target::TargetError::RootNotFound(r) => fail(&format!("not a tracked root: {r}")),
        target::TargetError::Ambiguous { series, roots } => {
            print_ambiguous(series, command_name, roots)
        }
    }
}

/// Renders "`subject` exists under more than one tracked root" with the
/// exact `--root` re-invocation for each root.
fn print_ambiguous(subject: &str, command_name: &str, roots: &[String]) -> ExitCode {
    eprintln!(
        "✗ \"{subject}\" is ambiguous — tracked under {} roots",
        roots.len()
    );
    for r in roots {
        let r = if r == ani_cli::ROOT {
            ani_cli::SOURCE_ARG
        } else {
            r
        };
        eprintln!("  → tsuzuki {command_name} \"{subject}\" --root {r}");
    }
    ExitCode::FAILURE
}

/// `tsuzuki` / `tsuzuki resume [series] [--root <root>]`: with no explicit
/// series, resumes the only `in_progress` series or picks among several.
fn resume_command(
    series: Option<String>,
    root: Option<PathBuf>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    is_tty: bool,
) -> ExitCode {
    let command = PlayCommand {
        name: "resume",
        named_verb: "Resuming",
        verb: |_| "Resuming",
        listing: in_progress_listing,
        prompt: "Resume which series?",
        label: status_line,
    };
    let (loading, mpv, scope) = match play_command(
        &command,
        series,
        root.as_deref(),
        config,
        state_path,
        home,
        is_tty,
    ) {
        ControlFlow::Break(code) => return code,
        ControlFlow::Continue(v) => v,
    };
    let (state, in_progress) = (loading.state(), loading.items());

    match in_progress.len() {
        // Nothing in progress falls through to `start`, unless a root was asked for.
        0 => match &scope {
            Some(root) => fail(&format!("nothing in progress in {}", scope_label(root))),
            None => start_command(None, None, config, state_path, home, is_tty),
        },
        1 => {
            let o = &in_progress[0];
            play_series(
                config, state, state_path, &mpv, &o.root, &o.name, home, "Resuming",
            )
        }
        _ => {
            let outcome = picker::pick(
                in_progress,
                command.label,
                |o| o.root.as_str(),
                is_tty,
                command.prompt,
                |line| println!("{line}"),
                |prompt, rows| picker::interactive_select(prompt, rows, None),
            );
            match outcome {
                picker::PickerOutcome::Selected(o) => play_series(
                    config, state, state_path, &mpv, &o.root, &o.name, home, "Resuming",
                ),
                picker::PickerOutcome::Listed => {
                    println!();
                    println!("Run `tsuzuki resume <series>` to pick one.");
                    ExitCode::FAILURE
                }
                picker::PickerOutcome::Cancelled => ExitCode::FAILURE,
            }
        }
    }
}

/// ` (mm:ss)` when the saved position is past 0:00, else empty.
fn position_suffix(o: &overview::SeriesOverview) -> String {
    match o.position_seconds.map(format_timestamp) {
        Some(ts) if ts != "00:00" => format!(" ({ts})"),
        _ => String::new(),
    }
}

/// `Name — ep. 9` (just `Name` for a loose video), plus ` (mm:ss)` when the saved position is past 0:00.
fn status_line(o: &overview::SeriesOverview) -> String {
    if o.loose_video {
        return format!("{}{}", o.name, position_suffix(o));
    }
    let ep = o
        .episode_label()
        .unwrap_or_else(|| "unknown episode".to_string());
    format!("{} — {ep}{}", o.name, position_suffix(o))
}

/// Every `in_progress` series, grouped by root.
fn in_progress_listing(
    config: &Config,
    state: &State,
    home: Option<&Path>,
    reach: Reach,
) -> Vec<SeriesOverview> {
    overview::group_by_root(
        overview::in_progress_series(config, state, home, reach),
        &config.roots.paths,
    )
}

/// Loads `listing` for a command that only prints it. On a terminal, `lines`
/// of the ready series are drawn while a slow drive holds up the rest.
fn load_to_print(
    listing: Listing,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    lines: impl Fn(&[SeriesOverview]) -> Vec<String>,
) -> Result<live::Loading, ExitCode> {
    let term = console::Term::stdout();
    let mut loading = load(listing, config, state_path, home, term.is_term())?;
    loading.preview(&term, lines);
    check_saved(&mut loading, state_path)?;
    Ok(loading)
}

/// `tsuzuki status`: every `in_progress` series.
fn status_command(config: &Config, state_path: &Path, home: Option<&Path>) -> ExitCode {
    let loading = match load_to_print(in_progress_listing, config, state_path, home, |items| {
        items.iter().map(status_line).collect()
    }) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let in_progress = loading.items();

    if in_progress.is_empty() {
        println!("Nothing in progress.");
        if has_no_sources(config) {
            println!("→ tsuzuki add <path>");
        } else {
            println!("→ tsuzuki start");
        }
        return ExitCode::SUCCESS;
    }

    for o in in_progress {
        println!("{}", status_line(o));
    }
    if in_progress.len() > 1 {
        println!();
        println!("Running `tsuzuki` bare will prompt among these.");
    }
    ExitCode::SUCCESS
}

/// `tsuzuki list`: every tracked series, grouped by status.
fn list_command(config: &Config, state_path: &Path, home: Option<&Path>) -> ExitCode {
    let listing: Listing = |config, state, home, reach| {
        overview::sorted_for_list(overview::all_series(config, state, home, true, reach))
    };
    let loading = match load_to_print(listing, config, state_path, home, list_lines) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let overviews = loading.items();
    if overviews.is_empty() {
        if has_no_sources(config) {
            println!("No tracked folders.");
            println!("→ tsuzuki add <path>");
        } else {
            println!("No series found under your tracked folders.");
        }
        return ExitCode::SUCCESS;
    }

    for line in list_lines(overviews) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

/// The lines of `list`: `overviews` under a header per status.
fn list_lines(overviews: &[SeriesOverview]) -> Vec<String> {
    const GROUPS: [(Option<Status>, &str); 5] = [
        (Some(Status::InProgress), "In progress"),
        (Some(Status::Paused), "Paused"),
        (Some(Status::Dropped), "Dropped"),
        (Some(Status::Completed), "Completed"),
        (None, "Never started"),
    ];

    let multi_route = overview::is_multi_route(overviews.iter().map(|o| o.root.as_str()));

    let mut lines = Vec::new();
    for (status, header) in GROUPS {
        let items: Vec<_> = overviews.iter().filter(|o| o.status == status).collect();
        if items.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("{header}:"));
        let mut rows: Vec<String> = items
            .iter()
            .map(|o| {
                let ep = o
                    .episode_label()
                    .filter(|_| o.status != Some(Status::Completed))
                    .map(|label| format!(" — {label}"))
                    .unwrap_or_default();
                let pos = match o.status {
                    Some(Status::InProgress | Status::Paused) => position_suffix(o),
                    Some(Status::Dropped | Status::Completed) | None => String::new(),
                };
                let size = o
                    .size_label()
                    .map(|size| format!(" ({size})"))
                    .unwrap_or_default();
                format!("  {}{ep}{pos}{size}", o.name)
            })
            .collect();
        if multi_route {
            let routes: Vec<&str> = items.iter().map(|o| o.root.as_str()).collect();
            rows = overview::tag_with_routes(&rows, &routes);
        }
        lines.extend(rows);
    }
    lines
}

/// The progress verb `start` prints for a picked series.
fn start_verb(status: Option<Status>) -> &'static str {
    match status {
        Some(Status::Paused) => "Resuming",
        Some(Status::Dropped | Status::Completed) => "Rewatching",
        _ => "Starting",
    }
}

/// Every series `start` offers, grouped by root.
fn start_listing(
    config: &Config,
    state: &State,
    home: Option<&Path>,
    reach: Reach,
) -> Vec<SeriesOverview> {
    let overviews = overview::all_series(config, state, home, true, reach);
    overview::group_by_root(
        overview::sorted_for_list(overview::eligible_for_start(&overviews)),
        &config.roots.paths,
    )
}

/// `tsuzuki start [series] [--root <root>]`: lists or picks among every
/// series not currently `in_progress`.
fn start_command(
    series: Option<String>,
    root: Option<PathBuf>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    is_tty: bool,
) -> ExitCode {
    let command = PlayCommand {
        name: "start",
        named_verb: "Starting",
        verb: |o| start_verb(o.status),
        listing: start_listing,
        prompt: "Start which one?",
        label: overview::start_line,
    };
    let (loading, mpv, scope) = match play_command(
        &command,
        series,
        root.as_deref(),
        config,
        state_path,
        home,
        is_tty,
    ) {
        ControlFlow::Break(code) => return code,
        ControlFlow::Continue(v) => v,
    };
    let (state, eligible) = (loading.state(), loading.items());

    if eligible.is_empty() {
        return match &scope {
            Some(root) => fail(&format!("nothing to start in {}", scope_label(root))),
            None => {
                println!("Nothing to start.");
                if has_no_sources(config) {
                    println!("→ tsuzuki add <path>");
                }
                ExitCode::SUCCESS
            }
        };
    }

    println!("Available to start:");
    println!();

    let outcome = picker::pick(
        eligible,
        command.label,
        |o| o.root.as_str(),
        is_tty,
        command.prompt,
        |line| println!("{line}"),
        |prompt, rows| picker::interactive_select(prompt, rows, None),
    );
    match outcome {
        picker::PickerOutcome::Selected(o) => play_series(
            config,
            state,
            state_path,
            &mpv,
            &o.root,
            &o.name,
            home,
            start_verb(o.status),
        ),
        picker::PickerOutcome::Listed => {
            println!();
            println!("Run `tsuzuki start <series>` to pick one.");
            ExitCode::FAILURE
        }
        picker::PickerOutcome::Cancelled => ExitCode::FAILURE,
    }
}

/// `tsuzuki pause <series>... [--root <root>]`.
fn pause_command(
    series: &[String],
    root_arg: Option<&Path>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    transition_series(
        series,
        root_arg,
        config,
        state_path,
        home,
        &Transition {
            command_name: "pause",
            apply: pause_drop::pause,
            changed: "paused",
            already: "already paused",
        },
    )
}

/// `tsuzuki drop <series>... [--root <root>]`.
fn drop_command(
    series: &[String],
    root_arg: Option<&Path>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    transition_series(
        series,
        root_arg,
        config,
        state_path,
        home,
        &Transition {
            command_name: "drop",
            apply: pause_drop::drop_series,
            changed: "dropped",
            already: "already dropped",
        },
    )
}

/// What distinguishes `pause` from `drop` for `transition_series`.
struct Transition {
    command_name: &'static str,
    apply: fn(&mut State, &str, &str) -> Result<pause_drop::Outcome, pause_drop::ActionError>,
    changed: &'static str,
    already: &'static str,
}

/// Reconciles once, applies `transition` to each series in turn, then writes
/// state once if any changed. A failing series doesn't stop the rest; the
/// per-series lines are printed only after that write succeeds.
fn transition_series(
    series: &[String],
    root_arg: Option<&Path>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
    transition: &Transition,
) -> ExitCode {
    let mut state = match reconcile_state(config, state_path, home) {
        Ok(v) => v,
        Err(code) => return code,
    };

    let mut lines = Vec::new();
    let mut changed = false;
    let mut failed = false;
    for name in series {
        let root = match target::resolve_series_root(config, &state, name, root_arg, home) {
            Ok(r) => r,
            Err(e) => {
                let _ = print_target_error(&e, transition.command_name);
                failed = true;
                continue;
            }
        };
        match (transition.apply)(&mut state, &root, name) {
            Ok(pause_drop::Outcome::Changed) => {
                changed = true;
                lines.push((name, transition.changed));
            }
            Ok(pause_drop::Outcome::NoOp) => lines.push((name, transition.already)),
            Err(e) => {
                let _ = fail(&format!("\"{name}\": {e}"));
                failed = true;
            }
        }
    }

    if changed && let Err(e) = state::write(state_path, &state) {
        return fail(&format!(
            "could not write state at {}: {e}",
            state_path.display()
        ));
    }
    for (name, result) in lines {
        confirm(&format!("\"{name}\""), result);
    }
    exit_code(failed)
}

/// `tsuzuki sync login`: one-time OAuth authorization (Authorization Code
/// grant with PKCE; MAL only supports `code_challenge_method=plain`).
fn sync_login_command(config: &Config) -> ExitCode {
    // Before the browser opens, so a missing curl isn't found after the user approves.
    if let Err(code) = require_curl("tsuzuki sync login") {
        return code;
    }
    let client_id = mal::resolve_client_id(config);

    let token_path = match mal::mal_token_path() {
        Ok(p) => p,
        Err(e) => return fail(&format!("could not resolve MAL token path: {e}")),
    };

    let (pkce, state) = match (mal::generate_pkce(), mal::generate_state()) {
        (Ok(p), Ok(s)) => (p, s),
        (Err(e), _) | (_, Err(e)) => {
            return fail(&format!("could not generate login secrets: {e}"));
        }
    };
    let port = config.mal.redirect_port;

    let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            return fail(&format!(
                "could not bind local callback listener on 127.0.0.1:{port}: {e} — is another \
                 process using this port? [mal] redirect_port in config.toml can be changed"
            ));
        }
    };

    let url = mal::authorize_url(client_id, port, &pkce.code_challenge, &state);
    println!("Open this URL to authorize Tsuzuki with MyAnimeList:");
    println!();
    println!("  {url}");
    println!();
    match open_in_browser("xdg-open", &url) {
        Ok(()) => println!("(opening in your browser...)"),
        Err(_) => {
            println!("(could not open a browser automatically — open the URL above manually)")
        }
    }
    println!(
        "Waiting for the callback (up to {}s)...",
        mal::LOGIN_TIMEOUT.as_secs()
    );

    let code = match mal::listen_for_callback(&listener, &state, mal::LOGIN_TIMEOUT) {
        Ok(mal::CallbackOutcome::Code(code)) => code,
        Ok(mal::CallbackOutcome::Denied(reason)) => {
            return fail(&format!("authorization was not granted: {reason}"));
        }
        Err(e) => return fail(&e.to_string()),
    };

    let client = mal::CurlClient;
    let now = state::now_unix();
    let token = match mal::exchange_code(&client, client_id, &code, &pkce.code_verifier, port, now)
    {
        Ok(t) => t,
        Err(e) => return fail(&e.to_string()),
    };

    if let Err(e) = mal::write_token(&token_path, &token) {
        return fail(&format!(
            "authorized, but could not save the token to {}: {e}",
            token_path.display()
        ));
    }

    println!("✓ logged in to MyAnimeList");
    ExitCode::SUCCESS
}

/// Resolves a usable bearer token for `sync`/`sync link`. Failing here
/// aborts before any series is touched.
fn ensure_sync_access_token(
    client: &dyn mal::MalHttpClient,
    config: &Config,
) -> Result<String, ExitCode> {
    let token_path = mal::mal_token_path()
        .map_err(|e| fail(&format!("could not resolve MAL token path: {e}")))?;
    mal::ensure_access_token(
        client,
        &token_path,
        mal::resolve_client_id(config),
        state::now_unix(),
    )
    .map_err(|e| fail(&e.to_string()))
}

/// Wraps `inner` so a 401 mid-run refreshes the token once and retries.
fn refreshing_client<'a>(
    inner: &'a dyn mal::MalHttpClient,
    config: &Config,
) -> Result<mal::RefreshOn401Client<'a>, ExitCode> {
    let token_path = mal::mal_token_path()
        .map_err(|e| fail(&format!("could not resolve MAL token path: {e}")))?;
    Ok(mal::RefreshOn401Client::new(
        inner,
        token_path,
        mal::resolve_client_id(config),
    ))
}

/// `tsuzuki sync` (bare): links each eligible series if not yet linked, then
/// merges progress. Paused and orphaned records are filtered before MAL
/// authentication, so nothing eligible means no network work. One series
/// failing never aborts the run.
///
/// `preview` is `tsuzuki sync status`: the same run on the in-memory state, with
/// nothing sent to MAL and the result printed instead of saved.
fn sync_command(
    preview: bool,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    let mut state = match reconcile_state(config, state_path, home) {
        Ok(v) => v,
        Err(code) => return code,
    };

    let targets = {
        let _notice = live::Notice::after(live::GRACE);
        sync::eligible_targets(&state, config, home)
    };

    if targets.is_empty() {
        println!("Nothing eligible to sync.");
        return ExitCode::SUCCESS;
    }

    let command = if preview {
        "tsuzuki sync status"
    } else {
        "tsuzuki sync"
    };
    if let Err(code) = require_curl(command) {
        return code;
    }

    let curl_client = mal::CurlClient;
    let access_token = match ensure_sync_access_token(&curl_client, config) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let client = match refreshing_client(&curl_client, config) {
        Ok(c) => c,
        Err(code) => return code,
    };

    let read_only = mal::ReadOnlyClient(&client);
    let sync_client: &dyn mal::MalHttpClient = if preview { &read_only } else { &client };

    let before = state.clone();
    let outcomes = sync::run_sync(
        sync_client,
        &access_token,
        &mut state,
        &targets,
        &|root, name| {
            let _notice = live::Notice::after(live::GRACE);
            sync::is_on_disk(config, root, name, home)
        },
        sync::API_CALL_DELAY,
        config.mal.fuzzy_match_threshold,
        &config.roots.video_extensions,
    );

    // The totals just saved can finish an ani-cli show; no folder is read.
    reconcile::reconcile(config, &mut state, home, Reach::AniCli);

    let local_advances = {
        let _notice = live::Notice::after(live::GRACE);
        sync::apply_synced_progress(config, &mut state, &outcomes, home)
    };

    if !preview
        && state != before
        && let Err(e) = state::write(state_path, &state)
    {
        return fail(&format!(
            "could not write state at {}: {e}",
            state_path.display()
        ));
    }

    let mut failed = 0;
    let mut needs_linking = 0;
    let mut synced = 0;
    let mut detail_lines = Vec::new();
    for outcome in &outcomes {
        let record = state.find(&outcome.root, &outcome.name);
        let local_advance = local_advances
            .iter()
            .find(|(root, name, _)| root == &outcome.root && name == &outcome.name)
            .and_then(|(_, _, watched)| {
                let record = record?;
                let label = anitomy::episode_label(record.season_number, record.episode_number?);
                Some((*watched, label))
            });
        // The advance skips completed records, so one that advanced and is now
        // completed was completed by it.
        let completed = local_advance.is_some()
            && record.is_some_and(|record| record.status == Status::Completed);
        let advance = local_advance
            .as_ref()
            .map(|(watched, label)| (*watched, label.as_str()));
        let will_link = preview && before.find_mal_link(&outcome.root, &outcome.name).is_none();
        detail_lines.extend(if preview {
            sync_status_lines(outcome, advance, completed, will_link)
        } else {
            sync_outcome_lines(outcome, advance, completed)
        });
        match &outcome.kind {
            sync::OutcomeKind::Merged {
                action: sync::MergeAction::Push(_) | sync::MergeAction::Pull(_),
                ..
            } => synced += 1,
            sync::OutcomeKind::Merged {
                action: sync::MergeAction::RemoteStatus(_),
                ..
            } => synced += 1,
            sync::OutcomeKind::Merged {
                action: sync::MergeAction::NoOp,
                ..
            } if local_advance.is_some() || will_link => synced += 1,
            sync::OutcomeKind::Merged {
                action: sync::MergeAction::NoOp,
                ..
            } => {}
            sync::OutcomeKind::NoExactMatch { .. } | sync::OutcomeKind::EmptyList => {
                needs_linking += 1;
            }
            sync::OutcomeKind::NotSingleEpisode | sync::OutcomeKind::Missing => {}
            sync::OutcomeKind::Failed(_) | sync::OutcomeKind::Unreachable(_) => failed += 1,
        }
    }
    if let Some(line) = sync_skipped_line(targets.len(), outcomes.len()) {
        detail_lines.push(line);
    }

    for line in &detail_lines {
        println!("{line}");
    }
    if !detail_lines.is_empty() {
        println!();
    }
    let (heading, verb) = if preview {
        ("Sync status", "to sync")
    } else {
        ("Sync complete", "synced")
    };
    println!(
        "{heading}: {}",
        sync_summary_line(synced, verb, needs_linking, failed)
    );
    if client.refresh_failed() {
        eprintln!("⚠ MyAnimeList rejected the stored token — run `tsuzuki sync login` again");
    }

    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Comma-joined summary with zero-count categories omitted, e.g.
/// "1 synced, 2 need manual linking". `synced` counts only real changes, and
/// `verb` names them.
fn sync_summary_line(synced: u32, verb: &str, needs_linking: u32, failed: u32) -> String {
    let mut parts = Vec::new();
    if synced > 0 {
        parts.push(format!("{synced} {verb}"));
    }
    if needs_linking > 0 {
        parts.push(format!("{needs_linking} need manual linking"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if parts.is_empty() {
        "already up to date".to_string()
    } else {
        parts.join(", ")
    }
}

/// Note that an unreachable MAL cut the run short; `None` when nothing was skipped.
fn sync_skipped_line(targets: usize, reported: usize) -> Option<String> {
    let skipped = targets.saturating_sub(reported);
    (skipped > 0).then(|| format!("  {skipped} more skipped — try again when online"))
}

/// Output lines for one series. A no-op produces none. `✓` says which side
/// changed, `⚠` needs user action, `✗` is a failure. `local_advance` is the
/// watched count and the label of the episode the resume point moved to.
fn sync_outcome_lines(
    outcome: &sync::SeriesOutcome,
    local_advance: Option<(u32, &str)>,
    completed: bool,
) -> Vec<String> {
    let name = &outcome.name;
    if completed {
        return vec![format!("✓ {name} — completed (from MAL)")];
    }
    let from_mal = |watched: u32, rest: String, status: &Option<sync::MalListStatus>| {
        let set = status
            .map(|s| format!("; MAL status set to {}", s.display_name()))
            .unwrap_or_default();
        vec![format!(
            "✓ {name} — MAL is at episode {watched}, {rest}{set}"
        )]
    };
    let resume_moved = |label: &str| format!("resume moved to {label}");
    match &outcome.kind {
        sync::OutcomeKind::Merged {
            action: sync::MergeAction::Push(n),
            status,
            ..
        } => {
            let now = status
                .map(|s| format!(", now {}", s.display_name()))
                .unwrap_or_default();
            vec![format!("✓ {name} — MAL updated to episode {n}{now}")]
        }
        sync::OutcomeKind::Merged {
            action: sync::MergeAction::Pull(n),
            status,
            ..
        } => {
            let rest = local_advance.map_or_else(
                || "nothing newer to resume".to_string(),
                |(_, label)| resume_moved(label),
            );
            from_mal(*n, rest, status)
        }
        sync::OutcomeKind::Merged {
            action: sync::MergeAction::NoOp,
            ..
        } => local_advance
            .map(|(watched, label)| from_mal(watched, resume_moved(label), &None))
            .unwrap_or_default(),
        sync::OutcomeKind::Merged {
            action: sync::MergeAction::RemoteStatus(status),
            ..
        } => match local_advance {
            Some((watched, label)) => from_mal(watched, resume_moved(label), &Some(*status)),
            None => vec![format!(
                "✓ {name} — MAL status set to {}",
                status.display_name()
            )],
        },
        sync::OutcomeKind::NoExactMatch {
            suggestion: Some(c),
        } => vec![
            format!(
                "⚠ {name} — did you mean \"{}\" (MAL #{})?",
                c.title, c.mal_id
            ),
            format!("  → tsuzuki sync link \"{name}\" --mal-id {}", c.mal_id),
        ],
        sync::OutcomeKind::NoExactMatch { suggestion: None } => {
            vec![format!("⚠ {name} — no matching series found")]
        }
        sync::OutcomeKind::EmptyList => {
            vec![format!("⚠ {name} — your MyAnimeList list is empty")]
        }
        sync::OutcomeKind::NotSingleEpisode => {
            vec![format!(
                "⚠ {name} — not a single-episode MyAnimeList entry, not synced"
            )]
        }
        sync::OutcomeKind::Missing => Vec::new(),
        sync::OutcomeKind::Failed(msg) => vec![format!("✗ {name} — sync failed: {msg}")],
        sync::OutcomeKind::Unreachable(reason) => {
            vec![format!("✗ {name} — can't reach MyAnimeList: {reason}")]
        }
    }
}

/// [`sync_outcome_lines`] for `sync status`: changes read as pending and carry
/// no `✓`. `will_link` is whether `sync` would also save a new MAL link.
fn sync_status_lines(
    outcome: &sync::SeriesOutcome,
    local_advance: Option<(u32, &str)>,
    completed: bool,
    will_link: bool,
) -> Vec<String> {
    let sync::OutcomeKind::Merged {
        mal_id,
        action,
        status,
    } = &outcome.kind
    else {
        return sync_outcome_lines(outcome, local_advance, completed);
    };
    let mut parts = Vec::new();
    if will_link {
        parts.push(format!("will link to MAL #{mal_id}"));
    }
    if let sync::MergeAction::Push(n) = action {
        let status = status
            .map(|s| format!(", {}", s.display_name()))
            .unwrap_or_default();
        parts.push(format!("MAL will be set to episode {n}{status}"));
    }
    if completed {
        parts.push("will be completed (from MAL)".to_string());
    }
    match (action, local_advance) {
        (sync::MergeAction::Push(_), _) => {}
        (_, Some((watched, label))) if !completed => parts.push(format!(
            "MAL is at episode {watched}, resume will move to {label}"
        )),
        (sync::MergeAction::Pull(n), None) => {
            parts.push(format!("MAL is at episode {n}, nothing newer to resume"));
        }
        _ => {}
    }
    if let (false, Some(status)) = (matches!(action, sync::MergeAction::Push(_)), status) {
        parts.push(format!(
            "MAL status will be set to {}",
            status.display_name()
        ));
    }
    if parts.is_empty() {
        return Vec::new();
    }
    vec![format!("{} — {}", outcome.name, parts.join("; "))]
}

/// `tsuzuki sync link <series> --mal-id <id> [--root <root>]`: manual link
/// for when exact-title matching fails. Verifies `mal_id` is on the user's
/// MAL list before persisting.
fn sync_link_command(
    series: &str,
    mal_id: u32,
    root_arg: Option<&Path>,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    let mut state = match reconcile_state(config, state_path, home) {
        Ok(v) => v,
        Err(code) => return code,
    };

    // Resolve locally first so a bad or ambiguous name fails with no network call.
    let root = match target::resolve_series_root(config, &state, series, root_arg, home) {
        Ok(r) => r,
        Err(e) => return print_target_error(&e, "sync link"),
    };

    if let Err(code) = require_curl("tsuzuki sync link") {
        return code;
    }

    let curl_client = mal::CurlClient;
    let access_token = match ensure_sync_access_token(&curl_client, config) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let client = match refreshing_client(&curl_client, config) {
        Ok(c) => c,
        Err(code) => return code,
    };

    match sync::manual_link(&client, &access_token, &mut state, &root, series, mal_id) {
        Ok(()) => {
            if let Err(e) = state::write(state_path, &state) {
                return fail(&format!(
                    "could not write state at {}: {e}",
                    state_path.display()
                ));
            }
            confirm(
                &format!("\"{series}\""),
                &format!("linked to MAL #{mal_id}"),
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e.to_string()),
    }
}

/// `tsuzuki doctor [--fix] [--forget-orphans]`: reconciles first, then
/// prints one section per part (mpv, Library, ani-cli, MyAnimeList) to stdout. mpv checks and `--fix`
/// cover only the target `mpv::resolve` picks; a check with nothing to check
/// against is omitted. Exits non-zero only if a check still FAILs after any
/// fixes, never on WARN alone.
fn doctor_command(
    fix: bool,
    forget_orphans: bool,
    config: &Config,
    state_path: &Path,
    home: Option<&Path>,
) -> ExitCode {
    // Local only, never `update::check_for_update()`; the version lets a pasted
    // report name the build it came from.
    println!("Tsuzuki v{}", update::current_version());
    println!();

    let mut state = match reconcile_state(config, state_path, home) {
        Ok(v) => v,
        Err(code) => return code,
    };

    let installed = mpv::detect(home);
    let target = mpv::resolve(
        &config.mpv,
        installed,
        mpv::native_config_dir().as_deref(),
        home,
    );
    let custom_resolves = target
        .as_ref()
        .is_ok_and(|t| doctor::custom_command_resolves(&t.program));
    let target_row = doctor::check_mpv_target(&target, installed, custom_resolves);
    // Set once a `--fix` notice is printed, so the report starts on its own block.
    let mut noticed = false;
    let mut script_row = None;
    let mut mpv_issues = Vec::new();

    let scan = script_log::scan_script_log_full(
        &script_log::mpv_log_dirs(home),
        &script_log::resolve_roots(&config.roots.paths, &config.roots.video_extensions, home),
        home,
        &|_| true,
    );
    let entry_mtimes: Vec<std::time::SystemTime> = scan.files.values().map(|e| e.mtime).collect();
    mpv_issues.extend(doctor::check_entry_timestamps(
        &entry_mtimes,
        std::time::SystemTime::now(),
    ));

    if let Ok(target) = &target {
        if target.kind == mpv::Kind::Flatpak {
            let flatpak_cli_present = mpv::program_on_path("flatpak");
            let probes: Vec<(String, Option<String>)> = if flatpak_cli_present {
                let tracked = roots::tracked_real_paths(config, home);
                let mut roots_real = Vec::new();
                let mut symlink_targets = Vec::new();
                for (root, real_root) in config.roots.paths.iter().zip(&tracked) {
                    let expanded = roots::expand_tilde(Path::new(root), home);
                    symlink_targets.extend(series::outside_targets(
                        &expanded,
                        real_root,
                        &tracked,
                        &config.roots.video_extensions,
                    ));
                    roots_real.push(real_root.clone());
                }
                let probed = doctor::flatpak_probe_paths(&roots_real, &symlink_targets);
                // Each `flatpak info` is a slow fork; run them side by side.
                std::thread::scope(|s| {
                    let handles: Vec<_> = probed
                        .iter()
                        .map(|probed| {
                            s.spawn(move || {
                                std::process::Command::new("flatpak")
                                    .arg("info")
                                    .arg(format!("--file-access={}", probed.display()))
                                    .arg("io.mpv.Mpv")
                                    .output()
                                    .ok()
                                    .filter(|o| o.status.success())
                                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                            })
                        })
                        .collect();
                    probed
                        .iter()
                        .zip(handles)
                        .map(|(probed, h)| (probed.display().to_string(), h.join().unwrap_or(None)))
                        .collect()
                })
            } else {
                Vec::new()
            };
            mpv_issues.push(doctor::check_flatpak_access(flatpak_cli_present, &probes));
        }

        let mut outcome = doctor::check_tsuzuki_lua(target);
        if fix && let Some(script_path) = &outcome.needs_fix {
            let label = target.kind.label();
            match doctor::install_script(script_path) {
                Ok(()) => {
                    println!("✓ fixed: mpv script installed for {label} mpv");
                    noticed = true;
                    outcome = doctor::check_tsuzuki_lua(target);
                }
                Err(e) => {
                    eprintln!("⚠ could not install the mpv script for {label} mpv: {e}");
                }
            }
        }
        script_row = Some(outcome.result);
        mpv_issues.extend(doctor::check_mpv_log_dirs(&script_log::mpv_log_dirs(home)));
    } else if fix {
        println!("⚠ nothing to fix — mpv not found");
        noticed = true;
    }
    let mut sections = vec![doctor::mpv_section(target_row, script_row, mpv_issues)];

    let root_checks = doctor::check_tracked_roots(config, home);
    let valid_roots: Vec<String> = root_checks
        .iter()
        .filter(|c| c.valid)
        .map(|c| c.root.clone())
        .collect();
    let library_headline = doctor::summarize_tracked_roots(&root_checks);

    let mut orphans = doctor::find_orphans(config, &state, &valid_roots, home);
    let folder_orphan_count = orphans.len();

    let mut ani_cli_section = None;
    if config.ani_cli.enabled {
        let history_path = ani_cli::history_path_here(&config.ani_cli, home);
        let history = history_path
            .as_deref()
            .and_then(|path| ani_cli::read_history(path).ok());
        let claims = history
            .as_ref()
            .map(|h| ani_cli::claim_all(&scan.streams, h))
            .unwrap_or_default();
        let stale = history
            .as_ref()
            .map(|h| doctor::find_ani_cli_orphans(&state, h))
            .unwrap_or_default();
        let menu = std::env::var("ANI_CLI_MENU")
            .ok()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "fzf".to_string());
        ani_cli_section = Some(doctor::check_ani_cli(&doctor::AniCliFacts {
            command: &config.ani_cli.command,
            command_resolves: doctor::custom_command_resolves(&config.ani_cli.command),
            menu: &menu,
            menu_resolves: doctor::custom_command_resolves(&menu),
            history_path: history_path.as_deref(),
            history: history.as_ref(),
            player_env: std::env::var("ANI_CLI_PLAYER").ok().as_deref(),
            decimal_skipped: claims.decimal,
            // A forget run reports what it removes instead.
            stale: if forget_orphans { &[] } else { &stale },
        }));
        orphans.extend(stale);
    }

    // A forget run reports what it removes instead.
    let library_issues = if forget_orphans {
        Vec::new()
    } else {
        vec![doctor::orphan_check_result(&orphans[..folder_orphan_count])]
    };
    sections.push(doctor::Section {
        label: "Library",
        headline: library_headline,
        issues: library_issues,
    });
    sections.extend(ani_cli_section);

    if forget_orphans && !orphans.is_empty() {
        let names: Vec<&str> = orphans.iter().map(|o| o.name.as_str()).collect();
        let noun = if names.len() == 1 {
            "record"
        } else {
            "records"
        };
        println!("✓ removed {} stale {noun}", names.len());
        for name in &names {
            println!("    {name}");
        }
        noticed = true;
        doctor::forget_orphans(&mut state, &orphans);
        if let Err(e) = state::write(state_path, &state) {
            return fail(&format!(
                "could not write state at {}: {e}",
                state_path.display()
            ));
        }
    }

    let mal_headline = match mal::mal_token_path() {
        Ok(token_path) => {
            let mal_client = mal::CurlClient;
            let status = mal::token_status(
                &mal_client,
                &token_path,
                mal::resolve_client_id(config),
                state::now_unix(),
            );
            doctor::check_mal_auth(&status)
        }
        Err(e) => {
            doctor::CheckResult::fail("MyAnimeList", format!("could not resolve token path: {e}"))
        }
    };
    sections.push(doctor::Section {
        label: "MyAnimeList",
        headline: mal_headline,
        issues: Vec::new(),
    });

    if noticed {
        println!();
    }
    println!("{}", doctor::render_sections(&sections));
    println!();
    println!("{}", doctor::summary_line(&sections));

    if sections
        .iter()
        .flat_map(doctor::Section::shown)
        .any(|r| r.level == doctor::Level::Fail)
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `tsuzuki update`: checks for a newer release and installs it. Needs no
/// config or state.
fn update_command() -> ExitCode {
    if let Err(code) = require_curl("tsuzuki update") {
        return code;
    }
    let current = update::current_version();
    let status = match update::check_for_update() {
        Ok(status) => status,
        // Don't run the installer when the check itself failed.
        Err(e) => return fail(&format!("could not check for updates: {e}")),
    };
    println!("{}", status.render(current));

    let update::UpdateStatus::UpdateAvailable { latest } = status else {
        return ExitCode::SUCCESS;
    };

    println!("Installing {latest}...");
    match update::run_install() {
        Ok(()) => {
            println!("✓ updated to {latest}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("install failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, tempdir};
    use std::fs;
    use std::time::{Duration, Instant};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::File::create(path).unwrap();
    }

    fn tracked_config(roots: &[&Path]) -> Config {
        let mut config = Config::default();
        for root in roots {
            config.roots.paths.push(root.to_string_lossy().into_owned());
        }
        // A custom `true` exits immediately and has no script to check, so
        // tests that reach `play_series` never spawn a real mpv.
        config.mpv.install = config::Install::Custom;
        config.mpv.command = "true".to_string();
        config
    }

    /// The launch `tracked_config` resolves to, logging under `dir`.
    fn true_launch(dir: &Path) -> launch::Launch {
        launch::Launch {
            target: mpv::Target {
                kind: mpv::Kind::Custom,
                chosen_by: mpv::ChosenBy::Pinned,
                program: "true".to_string(),
                base_args: Vec::new(),
                script_path: None,
            },
            log_path: dir.join("mpv-launch.log"),
        }
    }

    fn record(root: &Path, name: &str, status: Status) -> SeriesRecord {
        SeriesRecord {
            root: root.to_string_lossy().into_owned(),
            name: name.to_string(),
            status,
            current_relative_path: format!("{name}/ep01.mkv"),
            position_seconds: 200.0,
            episode_number: Some(1),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    // --- rendering ---

    fn status_overview(episode: Option<u32>, position: Option<f64>) -> overview::SeriesOverview {
        overview::SeriesOverview {
            root: "/anime".to_string(),
            name: "Monster".to_string(),
            status: Some(Status::InProgress),
            episode_number: episode,
            season_number: None,
            position_seconds: position,
            file_count: 74,
            loose_video: false,
        }
    }

    #[test]
    fn status_lines_show_the_position_only_once_it_rounds_past_zero() {
        let cases = [
            (None, "", "Monster — ep. 9"),
            (Some(0.0), "", "Monster — ep. 9"),
            (Some(0.4), "", "Monster — ep. 9"),
            (Some(0.5), " (00:01)", "Monster — ep. 9 (00:01)"),
            (Some(400.0), " (06:40)", "Monster — ep. 9 (06:40)"),
            (Some(3725.0), " (1:02:05)", "Monster — ep. 9 (1:02:05)"),
        ];
        for (position, suffix, line) in cases {
            let overview = status_overview(Some(9), position);
            assert_eq!(position_suffix(&overview), suffix, "{position:?}");
            assert_eq!(status_line(&overview), line, "{position:?}");
        }
        assert_eq!(
            status_line(&status_overview(None, Some(90.0))),
            "Monster — unknown episode (01:30)"
        );
        // A loose video is the whole series: no episode label.
        let mut movie = status_overview(Some(1), Some(600.0));
        movie.name = "Movie.mkv".to_string();
        movie.loose_video = true;
        assert_eq!(status_line(&movie), "Movie.mkv (10:00)");
    }

    #[test]
    fn start_verb_matches_each_status() {
        assert_eq!(
            [
                start_verb(Some(Status::Paused)),
                start_verb(Some(Status::Dropped)),
                start_verb(Some(Status::Completed)),
                start_verb(None),
            ],
            ["Resuming", "Rewatching", "Rewatching", "Starting"]
        );
    }

    #[test]
    fn sync_output_is_silent_when_unchanged_and_one_short_line_per_change() {
        use sync::{MalListStatus::*, MergeAction::*, OutcomeKind};
        let outcome = |name: &str, kind| sync::SeriesOutcome {
            root: "~/Anime".to_string(),
            name: name.to_string(),
            kind,
        };
        let merged = |action, status| OutcomeKind::Merged {
            mal_id: 36_207,
            action,
            status,
        };

        // (action, status set on MAL, (watched, resume label), completed, line, pending line)
        let cases = [
            (NoOp, None, None, false, "", ""),
            (
                Push(5),
                None,
                None,
                false,
                "MAL updated to episode 5",
                "MAL will be set to episode 5",
            ),
            (
                Push(5),
                Some(Watching),
                None,
                false,
                "MAL updated to episode 5, now Watching",
                "MAL will be set to episode 5, Watching",
            ),
            (
                Push(28),
                Some(Completed),
                None,
                false,
                "MAL updated to episode 28, now Completed",
                "MAL will be set to episode 28, Completed",
            ),
            // Push and pull once printed the same line.
            (
                Pull(12),
                None,
                Some((12, "ep. 13")),
                false,
                "MAL is at episode 12, resume moved to ep. 13",
                "MAL is at episode 12, resume will move to ep. 13",
            ),
            (
                Pull(12),
                None,
                Some((12, "S02E01")),
                false,
                "MAL is at episode 12, resume moved to S02E01",
                "MAL is at episode 12, resume will move to S02E01",
            ),
            (
                Pull(12),
                None,
                None,
                false,
                "MAL is at episode 12, nothing newer to resume",
                "MAL is at episode 12, nothing newer to resume",
            ),
            (
                Pull(12),
                Some(Completed),
                None,
                false,
                "MAL is at episode 12, nothing newer to resume; MAL status set to Completed",
                "MAL is at episode 12, nothing newer to resume; MAL status will be set to Completed",
            ),
            (
                NoOp,
                None,
                Some((9, "ep. 10")),
                false,
                "MAL is at episode 9, resume moved to ep. 10",
                "MAL is at episode 9, resume will move to ep. 10",
            ),
            (
                NoOp,
                None,
                Some((12, "ep. 12")),
                true,
                "completed (from MAL)",
                "will be completed (from MAL)",
            ),
            (
                RemoteStatus(Watching),
                Some(Watching),
                None,
                false,
                "MAL status set to Watching",
                "MAL status will be set to Watching",
            ),
            (
                RemoteStatus(Watching),
                Some(Watching),
                Some((9, "ep. 10")),
                false,
                "MAL is at episode 9, resume moved to ep. 10; MAL status set to Watching",
                "MAL is at episode 9, resume will move to ep. 10; MAL status will be set to Watching",
            ),
        ];
        for (action, status, advance, completed, line, pending) in cases {
            let expected: Vec<String> = Some(line)
                .filter(|line| !line.is_empty())
                .map(|line| format!("✓ Hinamatsuri — {line}"))
                .into_iter()
                .collect();
            assert_eq!(
                sync_outcome_lines(
                    &outcome("Hinamatsuri", merged(action, status)),
                    advance,
                    completed
                ),
                expected,
                "{action:?} {status:?} {advance:?}"
            );

            let hinamatsuri = outcome("Hinamatsuri", merged(action, status));
            for (will_link, link) in [(false, ""), (true, "will link to MAL #36207")] {
                let line = [link, pending]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ");
                let expected: Vec<String> = Some(line)
                    .filter(|line| !line.is_empty())
                    .map(|line| format!("Hinamatsuri — {line}"))
                    .into_iter()
                    .collect();
                assert_eq!(
                    sync_status_lines(&hinamatsuri, advance, completed, will_link),
                    expected,
                    "{action:?} {status:?} {advance:?} link: {will_link}"
                );
            }
        }

        let offline = outcome(
            "Gurren Lagann",
            OutcomeKind::Unreachable("no internet connection (DNS lookup failed)".to_string()),
        );
        assert_eq!(
            sync_outcome_lines(&offline, None, false),
            vec![
                "✗ Gurren Lagann — can't reach MyAnimeList: no internet connection (DNS lookup failed)"
            ]
        );
        assert_eq!(
            sync_skipped_line(5, 2),
            Some("  3 more skipped — try again when online".to_string())
        );
        assert_eq!(sync_skipped_line(2, 2), None);
        assert_eq!(sync_summary_line(0, "synced", 0, 0), "already up to date");
        assert_eq!(sync_summary_line(1, "synced", 0, 1), "1 synced, 1 failed");
    }

    #[test]
    fn open_in_browser_reports_a_missing_program_and_accepts_a_startable_one() {
        let err = open_in_browser("/definitely/not/here/xdg-open", "https://example.com")
            .expect_err("a missing program cannot start");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        open_in_browser("true", "https://example.com").unwrap();
    }

    // --- `--root` between identically named series ---

    /// `Monster` under two tracked roots, both in progress.
    struct TwoRoots {
        _dir: TempDir,
        root_a: PathBuf,
        root_b: PathBuf,
        config: Config,
        state_path: PathBuf,
        state: State,
    }

    fn two_roots() -> TwoRoots {
        let dir = tempdir().unwrap();
        let root_a = dir.path().join("Anime");
        let root_b = dir.path().join("AltAnime");
        touch(&root_a.join("Monster/ep01.mkv"));
        touch(&root_b.join("Monster/ep01.mkv"));
        let config = tracked_config(&[&root_a, &root_b]);
        let state_path = dir.path().join("state.toml");
        let state = State {
            series: vec![
                record(&root_a, "Monster", Status::InProgress),
                record(&root_b, "Monster", Status::InProgress),
            ],
            mal_links: Vec::new(),
        };
        state::write(&state_path, &state).unwrap();
        TwoRoots {
            _dir: dir,
            root_a,
            root_b,
            config,
            state_path,
            state,
        }
    }

    #[test]
    fn pause_and_drop_with_root_touch_only_that_roots_series() {
        let monster = ["Monster".to_string()];
        for (verb, expected) in [("pause", Status::Paused), ("drop", Status::Dropped)] {
            let t = two_roots();
            let exit = match verb {
                "pause" => pause_command(&monster, Some(&t.root_b), &t.config, &t.state_path, None),
                _ => drop_command(&monster, Some(&t.root_b), &t.config, &t.state_path, None),
            };
            assert_eq!(exit, ExitCode::SUCCESS, "{verb}");

            let after = state::read(&t.state_path).unwrap();
            let status = |root: &Path| {
                after
                    .find(&root.to_string_lossy(), "Monster")
                    .unwrap()
                    .status
            };
            assert_eq!(status(&t.root_b), expected, "{verb}: the --root series");
            assert_eq!(
                status(&t.root_a),
                Status::InProgress,
                "{verb}: the other root's series"
            );
        }
    }

    #[test]
    fn pause_and_sync_link_without_root_on_a_real_collision_are_ambiguous_and_change_nothing() {
        let t = two_roots();
        let exit = pause_command(
            &["Monster".to_string()],
            None,
            &t.config,
            &t.state_path,
            None,
        );
        assert_eq!(exit, ExitCode::FAILURE);
        assert_eq!(state::read(&t.state_path).unwrap(), t.state);

        // `--root` is resolved before any network call.
        let exit = sync_link_command("Monster", 42, None, &t.config, &t.state_path, None);
        assert_eq!(exit, ExitCode::FAILURE);
        assert_eq!(state::read(&t.state_path).unwrap(), t.state);
    }

    #[test]
    fn explicit_play_root_reaches_the_series_under_that_root() {
        let dir = tempdir().unwrap();
        let root_a = dir.path().join("Anime");
        let root_b = dir.path().join("AltAnime");
        // Only root_b's Monster has an episode, so the exit code shows which was reached.
        fs::create_dir_all(root_a.join("Monster")).unwrap();
        touch(&root_b.join("Monster/ep01.mkv"));
        let config = tracked_config(&[&root_a, &root_b]);
        let state = State::default();
        let play = |root: &Path| {
            explicit_play(
                "Monster",
                Some(root),
                &config,
                &state,
                &dir.path().join("state.toml"),
                &true_launch(dir.path()),
                None,
                "resume",
                "Resuming",
            )
        };

        assert_eq!(play(&root_a), ExitCode::FAILURE);
        assert_eq!(play(&root_b), ExitCode::SUCCESS);
    }

    #[test]
    fn resume_with_an_explicit_series_bypasses_the_picker_even_on_a_tty() {
        // Two in-progress series and `is_tty: true`: the bare path would reach the
        // picker. A timeout turns a regression into a failure instead of a hang.
        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        touch(&root.join("Monster/ep01.mkv"));
        touch(&root.join("One Piece/ep01.mkv"));
        let config = tracked_config(&[&root]);
        let state_path = dir.path().join("state.toml");
        let state = State {
            series: vec![
                record(&root, "Monster", Status::InProgress),
                record(&root, "One Piece", Status::InProgress),
            ],
            mal_links: Vec::new(),
        };
        state::write(&state_path, &state).unwrap();
        let series = Some("Monster".to_string());

        let exit = wait_with_timeout(
            move || resume_command(series, None, &config, &state_path, None, true),
            Duration::from_secs(5),
        )
        .expect("resume with an explicit series did not return: it reached the picker");

        assert_eq!(exit, ExitCode::SUCCESS);
    }

    /// Runs `f` on a background thread and returns `None` if it doesn't finish
    /// within `timeout`.
    fn wait_with_timeout<T: Send + 'static>(
        f: impl FnOnce() -> T + Send + 'static,
        timeout: Duration,
    ) -> Option<T> {
        let handle = std::thread::spawn(f);
        let start = Instant::now();
        loop {
            if handle.is_finished() {
                return handle.join().ok();
            }
            if start.elapsed() > timeout {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // --- doctor wiring: the individual checks are tested in `doctor.rs` ---

    #[test]
    fn doctor_forgets_orphans_only_with_fix_and_forget_orphans_together() {
        // (fix, forget_orphans, names left in state)
        let cases: [(bool, bool, &[&str]); 3] = [
            (false, false, &["GoneSeries", "StillHere"]),
            (true, false, &["GoneSeries", "StillHere"]),
            (true, true, &["StillHere"]),
        ];
        for (fix, forget, expected) in cases {
            let dir = tempdir().unwrap();
            let home = dir.path().join("home");
            let root = home.join("Anime");
            touch(&root.join("StillHere/ep01.mkv"));
            // "GoneSeries" is tracked in state but has no folder on disk.
            let config = tracked_config(&[&root]);
            let state_path = dir.path().join("state.toml");
            let before = State {
                series: vec![
                    record(&root, "GoneSeries", Status::InProgress),
                    record(&root, "StillHere", Status::InProgress),
                ],
                mal_links: Vec::new(),
            };
            state::write(&state_path, &before).unwrap();

            // The exit code is not asserted: unrelated mpv checks may fail on this home.
            let _ = doctor_command(fix, forget, &config, &state_path, Some(&home));

            let names: Vec<String> = state::read(&state_path)
                .unwrap()
                .series
                .into_iter()
                .map(|r| r.name)
                .collect();
            assert_eq!(names, expected, "fix={fix} forget={forget}");
        }

        // With no orphans, even the destructive flags leave state as it was.
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let root = home.join("Anime");
        touch(&root.join("Monster/ep01.mkv"));
        let config = tracked_config(&[&root]);
        let state_path = dir.path().join("state.toml");
        let before = State {
            series: vec![record(&root, "Monster", Status::InProgress)],
            mal_links: Vec::new(),
        };
        state::write(&state_path, &before).unwrap();
        let _ = doctor_command(true, true, &config, &state_path, Some(&home));
        assert_eq!(state::read(&state_path).unwrap(), before);
    }

    // --- playback ---

    #[test]
    fn playback_target_flags_a_lost_record_only_for_live_statuses_with_a_missing_file() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("Ajin/S01/ep01.mkv"));
        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        let root_str = root.to_string_lossy().into_owned();
        let flagged = |status: Status, path: &str| {
            let mut r = record(root, "Ajin", status);
            r.current_relative_path = path.to_string();
            playback_target(&config, None, &root_str, "Ajin", Some(&r))
                .unwrap()
                .record_lost
        };
        for status in [
            Status::InProgress,
            Status::Paused,
            Status::Dropped,
            Status::Completed,
        ] {
            let expected = match status {
                Status::InProgress | Status::Paused => true,
                Status::Dropped | Status::Completed => false,
            };
            assert_eq!(flagged(status, "Ajin/ep12.mkv"), expected, "{status:?}");
            assert!(!flagged(status, "Ajin/S01/ep01.mkv"), "{status:?} present");
        }
        let none = playback_target(&config, None, &root_str, "Ajin", None).unwrap();
        assert!(!none.record_lost);
    }
}
