//! Resolves `state.toml` against current mpv reality; every state-touching
//! command runs it first. Readings below `resume_seconds` are noise, and
//! absence of an entry is never evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::ani_cli;
use crate::anitomy;
use crate::config::Config;
use crate::exclude;
use crate::roots::{Normalizer, expand_tilde};
use crate::script_log::{self, ScriptLogEntry};
use crate::series::{self, Reach};
use crate::state::{SeriesRecord, State, Status, now_unix};

/// What a reading says about an episode.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PlaybackAction {
    /// At or above `resume_seconds`, and not within `completion_remaining_seconds` of the end.
    Resume(f64),
    /// A script `eof`, or within `completion_remaining_seconds` of the end.
    Completed,
}

/// Classifies one script-log reading. `None` for a reading below
/// `resume_seconds` or a non-`eof` one with no position: the scan treats that
/// like no entry. The position check comes first, so a short file never reads
/// as `Completed` from a position below it. Without a duration the completion
/// check is skipped.
fn classify_entry(
    entry: &ScriptLogEntry,
    resume_seconds: u64,
    completion_remaining_seconds: u64,
) -> Option<PlaybackAction> {
    if entry.reason == "eof" {
        return Some(PlaybackAction::Completed);
    }
    let position = entry.position?;
    if position < resume_seconds as f64 {
        return None;
    }
    match entry.duration {
        Some(total) if total - position <= completion_remaining_seconds as f64 => {
            Some(PlaybackAction::Completed)
        }
        _ => Some(PlaybackAction::Resume(position)),
    }
}

/// The reading for `key`. With a `cutoff` (unix seconds), a reading whose
/// entry file is not strictly newer is a leftover and counts as absent.
fn fresh_candidate<'a>(
    candidates: &'a BTreeMap<PathBuf, ScriptLogEntry>,
    key: &Path,
    cutoff: Option<u64>,
) -> Option<&'a ScriptLogEntry> {
    let candidate = candidates.get(key)?;
    is_newer_than(candidate, cutoff).then_some(candidate)
}

/// True without a `cutoff`, else when the entry file's mtime is strictly
/// newer than it (unix seconds).
fn is_newer_than(entry: &ScriptLogEntry, cutoff: Option<u64>) -> bool {
    let Some(cutoff) = cutoff else {
        return true;
    };
    mtime_seconds(entry) > cutoff
}

/// The entry file's mtime in unix seconds.
fn mtime_seconds(entry: &ScriptLogEntry) -> u64 {
    entry
        .mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Reconciles every series that has a record or real activity under a tracked
/// root. Mutates `state` in place; persisting it is the caller's job. Series
/// outside `reach` keep their record as it is, and their log entries stay new
/// for the next run.
pub fn reconcile(config: &Config, state: &mut State, home: Option<&Path>, reach: Reach) {
    let script_log_dirs = script_log::mpv_log_dirs(home);
    // An unreadable history claims nothing; ani-cli records stay as they are.
    let history = if config.ani_cli.enabled {
        ani_cli::history_path_here(&config.ani_cli, home)
            .and_then(|path| ani_cli::read_history(&path).ok())
            .unwrap_or_default()
    } else {
        ani_cli::History::default()
    };
    reconcile_with_inputs(config, state, home, &script_log_dirs, &history, reach);
}

/// [`reconcile_with_inputs`] with no ani-cli history, for the local-folder
/// tests.
#[cfg(test)]
fn reconcile_with_script_log_dirs(
    config: &Config,
    state: &mut State,
    home: Option<&Path>,
    script_log_dirs: &[PathBuf],
) {
    reconcile_with_inputs(
        config,
        state,
        home,
        script_log_dirs,
        &ani_cli::History::default(),
        Reach::Everything,
    );
}

/// [`reconcile`] with the script-log directories and ani-cli history
/// injected, since they have no config field for tests to override.
fn reconcile_with_inputs(
    config: &Config,
    state: &mut State,
    home: Option<&Path>,
    script_log_dirs: &[PathBuf],
    history: &ani_cli::History,
    reach: Reach,
) {
    let resume_seconds = config.thresholds.resume_seconds;
    let completion_remaining_seconds = config.thresholds.completion_remaining_seconds;

    // Records changed below are stamped with this moment, before the log is
    // read: an entry written while the run is walking a slow disk then still
    // counts as new next time.
    let scan_started = now_unix();
    let stamps_before: BTreeMap<(String, String), u64> = state
        .series
        .iter()
        .map(|r| ((r.root.clone(), r.name.clone()), r.updated_at))
        .collect();
    let roots: &[String] = match reach {
        Reach::AniCli => &[],
        Reach::Unlinked | Reach::Everything => &config.roots.paths,
    };
    let resolved = script_log::resolve_roots(roots, &config.roots.video_extensions, home);
    // An entry from before its series' record last changed was already
    // applied, so it costs no lookup of its file. The whole second of the
    // update still counts as new: a wrong guess then only costs a walk.
    let updated_at: BTreeMap<(&str, &str), u64> = state
        .series
        .iter()
        .map(|r| ((r.root.as_str(), r.name.as_str()), r.updated_at))
        .collect();
    let linked = std::sync::Mutex::new(BTreeMap::<(String, String), bool>::new());
    let in_reach = |entry: &ScriptLogEntry| {
        if reach == Reach::Everything {
            return true;
        }
        let logged = expand_tilde(&entry.source_path, home);
        let Some(pair) = script_log::textual_series(&resolved, &logged) else {
            return false;
        };
        !*linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(pair)
            .or_insert_with_key(|(root, name)| {
                series::is_linked(&expand_tilde(Path::new(root), home).join(name))
            })
    };
    let folder_exists = std::sync::Mutex::new(BTreeMap::<(String, String), bool>::new());
    let already_applied = |entry: &ScriptLogEntry| {
        let logged = expand_tilde(&entry.source_path, home);
        let Some((root, name)) = script_log::textual_series(&resolved, &logged) else {
            return false;
        };
        if updated_at
            .get(&(root.as_str(), name.as_str()))
            .is_some_and(|&at| mtime_seconds(entry) < at)
        {
            return true;
        }
        // A series folder that is gone leaves its record inert, so its
        // entries can change nothing.
        let exists = *folder_exists
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((root.clone(), name.clone()))
            .or_insert_with(|| {
                fs::metadata(expand_tilde(Path::new(&root), home).join(&name)).is_ok()
            });
        !exists
    };
    // An entry below the thresholds changes nothing, so its file is never looked up.
    let scan = script_log::scan_script_log_full(script_log_dirs, &resolved, home, &|entry| {
        classify_entry(entry, resume_seconds, completion_remaining_seconds).is_some()
            && in_reach(entry)
            && !already_applied(entry)
    });
    let candidates = scan.files;

    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (real_source, candidate) in &candidates {
        if classify_entry(candidate, resume_seconds, completion_remaining_seconds).is_none() {
            continue;
        }
        let pair = if reach == Reach::Everything {
            classify_root_and_series(&resolved, real_source)
                .or_else(|| script_log::logged_series(&resolved, &candidate.source_path))
        } else {
            // `classify_root_and_series` may look up every link of a root.
            script_log::textual_series(&resolved, &expand_tilde(&candidate.source_path, home))
        };
        if let Some(pair) = pair {
            pairs.insert(pair);
        }
    }

    let tracked_real_roots: Vec<PathBuf> = resolved.iter().map(|r| r.real_root.clone()).collect();
    let mut normalizer = Normalizer::new(home);
    for (root, name) in pairs {
        reconcile_one_series(
            config,
            state,
            &root,
            &name,
            &candidates,
            resume_seconds,
            completion_remaining_seconds,
            home,
            &tracked_real_roots,
            &mut normalizer,
            reach,
        );
    }

    if config.ani_cli.enabled {
        let claims = ani_cli::claim_all(&scan.streams, history);
        reconcile_ani_cli(state, &claims, resume_seconds, completion_remaining_seconds);
    }

    apply_idle_auto_pause(
        state,
        config.thresholds.auto_pause_days,
        now_unix(),
        |record| match reach {
            Reach::Everything => true,
            _ if record.root == ani_cli::ROOT => true,
            Reach::AniCli => false,
            Reach::Unlinked => {
                !series::is_linked(&expand_tilde(Path::new(&record.root), home).join(&record.name))
            }
        },
    );

    for record in &mut state.series {
        let unchanged = stamps_before.get(&(record.root.clone(), record.name.clone()))
            == Some(&record.updated_at);
        if !unchanged && record.updated_at > scan_started {
            record.updated_at = scan_started;
        }
    }
}

/// Reconciles every ani-cli show that has a claimed reading. A show without
/// one is untouched: absence proves nothing.
fn reconcile_ani_cli(
    state: &mut State,
    claims: &ani_cli::Claims,
    resume_seconds: u64,
    completion_remaining_seconds: u64,
) {
    let mut by_title: BTreeMap<&str, BTreeMap<u32, &ScriptLogEntry>> = BTreeMap::new();
    for (claim, entry) in &claims.claimed {
        by_title
            .entry(&claim.title)
            .or_default()
            .insert(claim.episode, entry);
    }
    for (title, episodes) in by_title {
        let total = state
            .find_mal_link(ani_cli::ROOT, title)
            .and_then(|link| link.total_episodes)
            .filter(|&total| total > 0);
        reconcile_ani_cli_title(
            state,
            title,
            total,
            &episodes,
            resume_seconds,
            completion_remaining_seconds,
        );
    }
}

/// Reconciles one show from its readings, keyed by episode number. The
/// furthest episode with a usable reading decides: a `Resume` lands on that
/// episode at that position, a `Completed` lands on the next episode at 0.
/// A `Completed` reading of the final episode, `total` (MAL's count), makes
/// the show `Completed` instead; a reading above `total`, or an unknown
/// `total`, never does.
/// Like a folder series, a dropped or completed record reacts only to readings
/// newer than it, and an active one ignores episodes before its cursor.
fn reconcile_ani_cli_title(
    state: &mut State,
    title: &str,
    total: Option<u32>,
    episodes: &BTreeMap<u32, &ScriptLogEntry>,
    resume_seconds: u64,
    completion_remaining_seconds: u64,
) {
    let existing = state
        .series
        .iter()
        .position(|r| r.root == ani_cli::ROOT && r.name == title);

    let (cutoff, start_episode) = match existing.map(|i| &state.series[i]) {
        Some(r) if matches!(r.status, Status::Dropped | Status::Completed) => {
            (Some(r.updated_at), 0)
        }
        // An active record sits one past the final episode right after that
        // episode finished, so the scan reaches back to it.
        Some(r) => {
            let cursor = r.episode_number.unwrap_or(0);
            (None, total.map_or(cursor, |t| cursor.min(t)))
        }
        None => (None, 0),
    };

    let mut furthest: Option<(u32, PlaybackAction)> = None;
    for (&episode, entry) in episodes.range(start_episode..) {
        if !is_newer_than(entry, cutoff) {
            continue;
        }
        if let Some(action) = classify_entry(entry, resume_seconds, completion_remaining_seconds) {
            furthest = Some((episode, action));
        }
    }
    let Some((episode, action)) = furthest else {
        return;
    };
    let stored_position = existing.map_or(0.0, |i| state.series[i].position_seconds);
    let (episode, position, finished) = match action {
        PlaybackAction::Resume(position) => (episode, position, false),
        PlaybackAction::Completed if total == Some(episode) => (episode, stored_position, true),
        PlaybackAction::Completed => (episode.saturating_add(1), 0.0, false),
    };
    let status = if finished {
        Status::Completed
    } else {
        Status::InProgress
    };

    // Readings that pass the cutoff are newer than the record, so even an
    // identical one is new watching.
    let changed = match existing.map(|i| &state.series[i]) {
        Some(r) => {
            cutoff.is_some()
                || finished
                || r.episode_number != Some(episode)
                || (r.position_seconds - position).abs() > f64::EPSILON
        }
        None => true,
    };
    if !changed {
        return;
    }

    let now = now_unix();
    match existing {
        Some(i) => {
            let record = &mut state.series[i];
            record.status = status;
            record.position_seconds = position;
            record.episode_number = Some(episode);
            record.season_number = None;
            record.updated_at = now;
        }
        None => state.series.push(SeriesRecord {
            root: ani_cli::ROOT.to_string(),
            name: title.to_string(),
            status,
            current_relative_path: String::new(),
            position_seconds: position,
            episode_number: Some(episode),
            updated_at: now,
            mal_episode_awareness: None,
            season_number: None,
        }),
    }
}

/// Completes an ani-cli show after ani-cli itself reported `episode` (the
/// stored cursor) missing from its episode list. Only a cursor sitting right
/// after a finished episode (position 0) qualifies, and the record keeps the
/// last finished episode, as when the MAL total completes it. Returns whether
/// anything changed.
pub fn complete_ani_cli_show(state: &mut State, title: &str, episode: u32) -> bool {
    let Some(finished) = episode.checked_sub(1) else {
        return false;
    };
    let Some(record) = state
        .series
        .iter_mut()
        .find(|r| r.root == ani_cli::ROOT && r.name == title)
    else {
        return false;
    };
    let eligible = match record.status {
        Status::InProgress | Status::Paused => true,
        Status::Completed | Status::Dropped => false,
    };
    if !eligible || record.episode_number != Some(episode) || record.position_seconds != 0.0 {
        return false;
    }
    record.status = Status::Completed;
    record.episode_number = Some(finished);
    record.updated_at = now_unix();
    true
}

/// Auto-pauses every `in_progress` record idle for at least `auto_pause_days`
/// days. 0 disables it. Runs after the per-series pass, so a series touched in
/// this same call (`updated_at == now`) can't idle-pause itself. A record
/// `in_reach` rejects may have unread activity, so it is left alone.
fn apply_idle_auto_pause(
    state: &mut State,
    auto_pause_days: u64,
    now: u64,
    in_reach: impl Fn(&SeriesRecord) -> bool,
) {
    if auto_pause_days == 0 {
        return;
    }
    let idle_threshold_seconds = auto_pause_days.saturating_mul(86_400);
    for record in &mut state.series {
        if record.status == Status::InProgress
            && now.saturating_sub(record.updated_at) >= idle_threshold_seconds
            && in_reach(record)
        {
            record.status = Status::Paused;
            record.updated_at = now;
        }
    }
}

/// Finds the tracked root the canonical `real_source` falls under and its
/// series name (the root's depth-1 directory). With nested roots (`~/Anime` and
/// `~/Anime/Rewatches`) the most specific match wins.
///
/// Tries a whole-root prefix match first. If that fails, matches against the
/// series folders symlinked outside the root, since `normalize` resolves their
/// files to a location outside it.
fn classify_root_and_series(
    resolved: &[script_log::ResolvedRoot],
    real_source: &Path,
) -> Option<(String, String)> {
    let mut best: Option<(PathBuf, String, String)> = None;
    for r in resolved {
        if let Ok(rel) = real_source.strip_prefix(&r.real_root) {
            if let Some(first) = rel.components().next() {
                let name = first.as_os_str().to_string_lossy().into_owned();
                consider_match(&mut best, r.real_root.clone(), &r.root, &name);
            }
            // The child fallback below only applies when the prefix match fails.
            continue;
        }

        for (name, real_child) in r.outside_children() {
            if real_source.starts_with(real_child) {
                consider_match(&mut best, real_child.clone(), &r.root, name);
            }
        }
    }
    best.map(|(_, root, name)| (root, name))
}

/// Replaces `best` when `matched_prefix` is longer than its current prefix.
fn consider_match(
    best: &mut Option<(PathBuf, String, String)>,
    matched_prefix: PathBuf,
    root: &str,
    name: &str,
) {
    let is_more_specific = match best {
        Some((best_prefix, _, _)) => {
            matched_prefix.as_os_str().len() > best_prefix.as_os_str().len()
        }
        None => true,
    };
    if is_more_specific {
        *best = Some((matched_prefix, root.to_string(), name.to_string()));
    }
}

/// Reconciles one (root, series name) pair.
#[allow(clippy::too_many_arguments)]
fn reconcile_one_series(
    config: &Config,
    state: &mut State,
    root: &str,
    name: &str,
    candidates: &BTreeMap<PathBuf, ScriptLogEntry>,
    resume_seconds: u64,
    completion_remaining_seconds: u64,
    home: Option<&Path>,
    tracked_real_roots: &[PathBuf],
    normalizer: &mut Normalizer,
    reach: Reach,
) {
    let expanded_root = expand_tilde(Path::new(root), home);
    let series_path = expanded_root.join(name);
    // A moved or deleted folder leaves its record untouched.
    if !series::is_series_dir_with(
        &series_path,
        tracked_real_roots,
        &config.roots.video_extensions,
        normalizer,
    ) {
        return;
    }

    let excluded = exclude::excluded_paths_within(config, root, home, reach);
    let Ok(ordered) =
        series::ordered_episodes_excluding(&series_path, &config.roots.video_extensions, &excluded)
    else {
        return;
    };
    if ordered.is_empty() {
        return;
    }

    let existing_index = state
        .series
        .iter()
        .position(|r| r.root == root && r.name == name);

    // A dropped or completed record only reacts to readings written after it
    // last changed; older entries are leftovers from the earlier watching.
    let cutoff = existing_index.and_then(|i| {
        let record = &state.series[i];
        matches!(record.status, Status::Dropped | Status::Completed).then_some(record.updated_at)
    });

    let start_index = match existing_index {
        Some(i) => {
            let record = &state.series[i];
            if matches!(record.status, Status::Dropped | Status::Completed) {
                // Any episode, including the first, counts as new activity.
                0
            } else {
                let target = expanded_root.join(&record.current_relative_path);
                let real_target = normalizer.normalize(&target);
                match ordered
                    .iter()
                    .position(|p| normalizer.normalize(p) == real_target)
                {
                    Some(idx) => idx,
                    // The tracked file is gone or excluded; skip rather than
                    // guess where "forward" starts.
                    None => return,
                }
            }
        }
        None => 0,
    };

    // Forward scan from `start_index`. Only `Resume` is a landing candidate,
    // and a later one overwrites an earlier one. A `Completed` reading
    // supersedes the landing `Resume` only when it is on a later episode and
    // its entry is strictly newer; otherwise it counts only when no `Resume`
    // exists at all.
    //
    // `any_completed_found` covers the whole range, not just `start_index`.
    // A missing entry proves nothing: an episode may simply not have been
    // opened since the script was installed. A `Completed` reading comes from
    // a real entry, so it is enough on its own.
    let mut best: Option<(usize, f64, SystemTime)> = None;
    let mut completed: Vec<(usize, SystemTime)> = Vec::new();
    for (idx, file) in ordered.iter().enumerate().skip(start_index) {
        let real_file = normalizer.normalize(file);
        let Some(candidate) = fresh_candidate(candidates, &real_file, cutoff) else {
            continue;
        };
        let Some(action) = classify_entry(candidate, resume_seconds, completion_remaining_seconds)
        else {
            continue;
        };
        match action {
            PlaybackAction::Completed => completed.push((idx, candidate.mtime)),
            PlaybackAction::Resume(pos) => best = Some((idx, pos, candidate.mtime)),
        }
    }

    // Where the completion walk starts, if a `Completed` reading decides the
    // outcome: the start of the range when no `Resume` exists, else the
    // landing `Resume` when a later episode was finished after it.
    let completion_start = match best {
        None => (!completed.is_empty()).then_some(start_index),
        Some((found_index, _, resume_mtime)) => completed
            .iter()
            .any(|&(idx, mtime)| idx > found_index && mtime > resume_mtime)
            .then_some(found_index),
    };

    if let Some(walk_start) = completion_start {
        // A never-tracked series gets a placeholder record at the walk's
        // first episode for `apply_completion_advance` to overwrite.
        let index = match existing_index {
            Some(i) => i,
            None => {
                let identities = anitomy::episode_identity(&ordered);
                let start_identity = identities.get(walk_start);
                state.series.push(SeriesRecord {
                    root: root.to_string(),
                    name: name.to_string(),
                    status: Status::InProgress,
                    current_relative_path: ordered[walk_start]
                        .strip_prefix(&expanded_root)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| name.to_string()),
                    position_seconds: 0.0,
                    episode_number: start_identity.map(|id| id.episode_number),
                    updated_at: now_unix(),
                    mal_episode_awareness: None,
                    season_number: start_identity.and_then(|id| id.season),
                });
                state.series.len() - 1
            }
        };
        apply_completion_advance(
            state,
            index,
            name,
            &expanded_root,
            &ordered,
            candidates,
            walk_start,
            cutoff,
            resume_seconds,
            completion_remaining_seconds,
            normalizer,
        );
        return;
    }

    let Some((found_index, position, _)) = best else {
        return;
    };

    let new_relative = ordered[found_index]
        .strip_prefix(&expanded_root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| name.to_string());

    // Readings that reach here for a dropped or completed record are already
    // newer than it, so even an identical one is new watching.
    let changed = match existing_index {
        Some(i) => {
            let record = &state.series[i];
            cutoff.is_some()
                || record.current_relative_path != new_relative
                || (record.position_seconds - position).abs() > f64::EPSILON
        }
        None => true,
    };
    if !changed {
        return;
    }

    let identities = anitomy::episode_identity(&ordered);
    let episode_number = identities.get(found_index).map(|id| id.episode_number);
    let season_number = identities.get(found_index).and_then(|id| id.season);
    let now = now_unix();

    match existing_index {
        Some(i) => {
            let record = &mut state.series[i];
            record.status = Status::InProgress;
            record.current_relative_path = new_relative;
            record.position_seconds = position;
            record.episode_number = episode_number;
            record.season_number = season_number;
            record.updated_at = now;
        }
        None => {
            state.series.push(SeriesRecord {
                root: root.to_string(),
                name: name.to_string(),
                status: Status::InProgress,
                current_relative_path: new_relative,
                position_seconds: position,
                episode_number,
                updated_at: now,
                mal_episode_awareness: None,
                season_number,
            });
        }
    }
}

/// Advances the cursor of `state.series[i]` once its tracked episode is
/// confirmed complete, with no `Resume` ahead or none newer than the finish.
/// Skips every consecutive episode that also reads `Completed` and lands at position 0 of the first
/// one that doesn't. If the walk runs out of episodes, the record becomes
/// `Completed`: the path and position stay as they were, but `episode_number`
/// is set to the final episode's.
#[allow(clippy::too_many_arguments)]
fn apply_completion_advance(
    state: &mut State,
    i: usize,
    name: &str,
    expanded_root: &Path,
    ordered: &[PathBuf],
    candidates: &BTreeMap<PathBuf, ScriptLogEntry>,
    start_index: usize,
    cutoff: Option<u64>,
    resume_seconds: u64,
    completion_remaining_seconds: u64,
    normalizer: &mut Normalizer,
) {
    let mut cursor = start_index;
    let identities = anitomy::episode_identity(ordered);
    loop {
        if cursor + 1 >= ordered.len() {
            let episode_number = identities.get(cursor).map(|id| id.episode_number);
            let season_number = identities.get(cursor).and_then(|id| id.season);
            let record = &mut state.series[i];
            record.status = Status::Completed;
            record.episode_number = episode_number;
            record.season_number = season_number;
            record.updated_at = now_unix();
            return;
        }
        cursor += 1;

        let real_file = normalizer.normalize(&ordered[cursor]);
        let still_completed = match fresh_candidate(candidates, &real_file, cutoff) {
            Some(candidate) => matches!(
                classify_entry(candidate, resume_seconds, completion_remaining_seconds),
                Some(PlaybackAction::Completed)
            ),
            // No entry is not completion evidence, so the walk stops.
            None => false,
        };

        if !still_completed {
            let new_relative = ordered[cursor]
                .strip_prefix(expanded_root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| name.to_string());
            let episode_number = identities.get(cursor).map(|id| id.episode_number);
            let season_number = identities.get(cursor).and_then(|id| id.season);
            let record = &mut state.series[i];
            record.status = Status::InProgress;
            record.current_relative_path = new_relative;
            record.position_seconds = 0.0;
            record.episode_number = episode_number;
            record.season_number = season_number;
            record.updated_at = now_unix();
            return;
        }
        // Completed too; keep walking.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Exclusion};
    use crate::roots::normalize;
    use crate::testutil::{TempDir, tempdir};
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A mid-2026 `updated_at`; readings are aged relative to it.
    const CUTOFF: u64 = 1_790_000_000;
    const FRESH: u64 = CUTOFF + 60;
    const STALE: u64 = CUTOFF - 60;

    fn at(unix: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(unix)
    }

    fn default_config(root: &Path) -> Config {
        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        config
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::File::create(path).unwrap();
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(when).unwrap();
    }

    /// A script-log entry for `source`, its file mtime stamped `mtime_unix`.
    fn script_entry_at(
        log_dir: &Path,
        entry_name: &str,
        source: &Path,
        (duration, position, reason): (Option<f64>, Option<f64>, &str),
        mtime_unix: u64,
    ) {
        fs::create_dir_all(log_dir).unwrap();
        fs::write(
            log_dir.join(entry_name),
            format!(
                "# {}\nduration={}\nposition={}\nreason={reason}\n",
                source.display(),
                duration.map(|d| d.to_string()).unwrap_or_default(),
                position.map(|p| p.to_string()).unwrap_or_default(),
            ),
        )
        .unwrap();
        set_mtime(&log_dir.join(entry_name), at(mtime_unix));
    }

    /// A quit at `position_seconds`, no known duration, fresh.
    fn write_entry(log_dir: &Path, entry_name: &str, source: &Path, position_seconds: f64) {
        script_entry_at(
            log_dir,
            entry_name,
            source,
            (None, Some(position_seconds), "quit"),
            FRESH,
        );
    }

    fn run_reconcile(config: &Config, state: &mut State, log_dir: &Path) {
        reconcile_with_script_log_dirs(config, state, None, &[log_dir.to_path_buf()]);
    }

    fn record_at(
        root: &Path,
        name: &str,
        status: Status,
        relative: &str,
        position_seconds: f64,
        episode_number: u32,
    ) -> SeriesRecord {
        SeriesRecord {
            root: root.to_string_lossy().into_owned(),
            name: name.to_string(),
            status,
            current_relative_path: relative.to_string(),
            position_seconds,
            episode_number: Some(episode_number),
            updated_at: CUTOFF,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    // --- harness: one `Monster` series under `Anime`, readings planted per file ---

    /// What mpv logged for one episode file.
    #[derive(Clone, Copy)]
    enum Rd {
        /// Played to the end of a 1420s file.
        Eof,
        /// Quit at the position of a 2400s file.
        Quit(f64),
        /// Quit at the position, duration unknown.
        NoDuration(f64),
        /// Quit 20s before the end of a 1420s file, inside the completion window.
        NearEnd,
    }

    impl Rd {
        fn fields(self) -> (Option<f64>, Option<f64>, &'static str) {
            match self {
                Rd::Eof => (Some(1420.0), Some(1415.0), "eof"),
                Rd::Quit(p) => (Some(2400.0), Some(p), "quit"),
                Rd::NoDuration(p) => (None, Some(p), "quit"),
                Rd::NearEnd => (Some(1420.0), Some(1400.0), "quit"),
            }
        }
    }

    /// A stored record on `Monster`: status, relative path, position, episode.
    type Stored = (Status, &'static str, f64, u32);
    /// A planted reading: episode file, what was logged, entry mtime.
    type Planted = (&'static str, Rd, u64);
    type Row = (Status, String, f64, Option<u32>);

    fn row(status: Status, relative: &str, position: f64, episode: u32) -> Row {
        (status, relative.to_string(), position, Some(episode))
    }

    fn rows(state: &State) -> Vec<Row> {
        state
            .series
            .iter()
            .map(|r| {
                (
                    r.status,
                    r.current_relative_path.clone(),
                    r.position_seconds,
                    r.episode_number,
                )
            })
            .collect()
    }

    struct Lib {
        _dir: TempDir,
        root: PathBuf,
        log_dir: PathBuf,
        config: Config,
        planted: usize,
    }

    impl Lib {
        fn new(files: &[&str]) -> Lib {
            let dir = tempdir().unwrap();
            let root = dir.path().join("Anime");
            for file in files {
                touch(&root.join("Monster").join(file));
            }
            let config = default_config(&root);
            let log_dir = dir.path().join("mpv-log");
            Lib {
                _dir: dir,
                root,
                log_dir,
                config,
                planted: 0,
            }
        }

        fn plant(&mut self, file: &str, reading: Rd, mtime: u64) {
            self.planted += 1;
            script_entry_at(
                &self.log_dir,
                &format!("e{}", self.planted),
                &self.root.join("Monster").join(file),
                reading.fields(),
                mtime,
            );
        }

        fn stored(&self, (status, relative, position, episode): Stored) -> SeriesRecord {
            record_at(&self.root, "Monster", status, relative, position, episode)
        }

        fn reconcile(&self, state: &mut State) {
            run_reconcile(&self.config, state, &self.log_dir);
        }
    }

    /// One reconcile over `files` with `reads` planted and `stored` on disk
    /// beforehand. Returns the records before and the state after.
    fn run(
        files: &[&str],
        reads: &[Planted],
        stored: Option<Stored>,
    ) -> (Vec<SeriesRecord>, State) {
        let mut lib = Lib::new(files);
        for &(file, reading, mtime) in reads {
            lib.plant(file, reading, mtime);
        }
        let before: Vec<SeriesRecord> = stored.map(|s| lib.stored(s)).into_iter().collect();
        let mut state = State {
            series: before.clone(),
            mal_links: Vec::new(),
        };
        lib.reconcile(&mut state);
        (before, state)
    }

    const ALL_STATUSES: [Status; 4] = [
        Status::InProgress,
        Status::Paused,
        Status::Dropped,
        Status::Completed,
    ];
    const ON_EP1: Stored = (Status::InProgress, "Monster/ep01.mkv", 900.0, 1);
    const TWO: [&str; 2] = ["ep01.mkv", "ep02.mkv"];
    const THREE: [&str; 3] = ["ep01.mkv", "ep02.mkv", "ep03.mkv"];

    // --- reading classification ---

    fn reading(duration: Option<f64>, position: Option<f64>, reason: &str) -> ScriptLogEntry {
        ScriptLogEntry {
            source_path: PathBuf::from("/Anime/Show/ep01.mkv"),
            duration,
            position,
            reason: reason.to_string(),
            title: None,
            mtime: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn classify_entry_follows_position_then_completion_window() {
        use PlaybackAction::{Completed, Resume};
        // resume_seconds 120, completion_remaining_seconds 60.
        let cases: &[(Option<f64>, Option<f64>, &str, Option<PlaybackAction>)] = &[
            // eof always finishes, whatever the position or duration.
            (None, None, "eof", Some(Completed)),
            (Some(1000.0), Some(5.0), "eof", Some(Completed)),
            // Below, at and above resume_seconds; no position is no signal.
            (None, Some(119.0), "quit", None),
            (None, Some(120.0), "quit", Some(Resume(120.0))),
            (None, None, "quit", None),
            // No duration: position alone never completes.
            (None, Some(5000.0), "quit", Some(Resume(5000.0))),
            // Remaining above, at and below the window.
            (Some(1000.0), Some(939.0), "quit", Some(Resume(939.0))),
            (Some(1000.0), Some(940.0), "quit", Some(Completed)),
            (Some(1000.0), Some(941.0), "quit", Some(Completed)),
            // A short file: the position check wins over the window.
            (Some(100.0), Some(50.0), "quit", None),
        ];
        for &(duration, position, reason, expected) in cases {
            assert_eq!(
                classify_entry(&reading(duration, position, reason), 120, 60),
                expected,
                "{duration:?} {position:?} {reason}"
            );
        }
        // Every non-eof reason classifies the same way.
        for reason in ["quit", "stop", "error", "unknown"] {
            assert_eq!(
                classify_entry(&reading(Some(1000.0), Some(940.0), reason), 120, 60),
                Some(Completed),
                "{reason}"
            );
        }
    }

    // --- readings that move nothing ---

    #[test]
    #[allow(clippy::type_complexity)]
    fn readings_that_prove_nothing_leave_state_untouched() {
        let cases: &[(&str, &[&str], &[Planted], Option<Stored>)] = &[
            (
                "below resume_seconds, no record",
                &TWO,
                &[("ep01.mkv", Rd::NoDuration(119.0), FRESH)],
                None,
            ),
            (
                "noise over a real position",
                &TWO,
                &[("ep01.mkv", Rd::NoDuration(45.0), FRESH)],
                Some(ON_EP1),
            ),
            ("no entries, no record", &TWO, &[], None),
            ("no entries, record", &TWO, &[], Some(ON_EP1)),
            (
                "noise on the next episode does not corroborate",
                &TWO,
                &[("ep02.mkv", Rd::NoDuration(60.0), FRESH)],
                Some(ON_EP1),
            ),
            ("series folder gone", &[], &[], Some(ON_EP1)),
        ];
        for &(label, files, reads, stored) in cases {
            let (before, state) = run(files, reads, stored);
            assert_eq!(state.series, before, "{label}");
        }
    }

    #[test]
    fn a_reading_at_resume_seconds_creates_a_record_and_rerunning_changes_nothing() {
        let mut lib = Lib::new(&TWO);
        lib.plant("ep02.mkv", Rd::NoDuration(120.0), FRESH);
        let mut state = State::default();

        lib.reconcile(&mut state);
        assert_eq!(
            rows(&state),
            vec![row(Status::InProgress, "Monster/ep02.mkv", 120.0, 2)]
        );

        state.series[0].updated_at = 1;
        let after_first = state.series.clone();
        lib.reconcile(&mut state);
        assert_eq!(state.series, after_first);
    }

    // --- the forward scan ---

    #[test]
    fn the_scan_lands_on_the_furthest_real_reading_and_reactivates_a_paused_record() {
        let cases: &[(&[Planted], Row)] = &[
            // No entry for ep01 or ep02: one pass reaches ep03.
            (
                &[("ep03.mkv", Rd::Quit(300.0), FRESH)],
                row(Status::InProgress, "Monster/ep03.mkv", 300.0, 3),
            ),
            // The next episode's own position, never 0.
            (
                &[("ep02.mkv", Rd::NoDuration(700.0), FRESH)],
                row(Status::InProgress, "Monster/ep02.mkv", 700.0, 2),
            ),
            // A finished ep02 does not hide the real position on ep03.
            (
                &[
                    ("ep02.mkv", Rd::Eof, FRESH),
                    ("ep03.mkv", Rd::Quit(300.0), FRESH),
                ],
                row(Status::InProgress, "Monster/ep03.mkv", 300.0, 3),
            ),
        ];
        for status in [Status::InProgress, Status::Paused] {
            for (reads, expected) in cases {
                let stored = Some((status, "Monster/ep01.mkv", 1100.0, 1));
                let (_, state) = run(&THREE, reads, stored);
                assert_eq!(rows(&state), vec![expected.clone()], "{status:?}");
            }
        }
    }

    // --- the completion walk ---

    #[test]
    #[allow(clippy::type_complexity)]
    fn a_finished_episode_moves_the_cursor_on_or_completes_the_series() {
        let eof = |file| (file, Rd::Eof, FRESH);
        let five = ["ep01.mkv", "ep02.mkv", "ep03.mkv", "ep04.mkv", "ep05.mkv"];
        let cases: Vec<(&str, &[&str], Vec<Planted>, Option<Stored>, Row)> = vec![
            (
                "single episode, never tracked",
                &["ep01.mkv"],
                vec![eof("ep01.mkv")],
                None,
                row(Status::Completed, "Monster/ep01.mkv", 0.0, 1),
            ),
            (
                "single episode finished inside the window",
                &["ep01.mkv"],
                vec![("ep01.mkv", Rd::NearEnd, FRESH)],
                None,
                row(Status::Completed, "Monster/ep01.mkv", 0.0, 1),
            ),
            (
                "non-last episode, never tracked",
                &THREE,
                vec![eof("ep01.mkv")],
                None,
                row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2),
            ),
            (
                "two finished in a row, never tracked",
                &THREE,
                vec![eof("ep01.mkv"), eof("ep02.mkv")],
                None,
                row(Status::InProgress, "Monster/ep03.mkv", 0.0, 3),
            ),
            (
                "every episode finished, never tracked",
                &THREE,
                vec![eof("ep01.mkv"), eof("ep02.mkv"), eof("ep03.mkv")],
                None,
                row(Status::Completed, "Monster/ep01.mkv", 0.0, 3),
            ),
            (
                "tracked non-last episode",
                &THREE,
                vec![eof("ep01.mkv")],
                Some((Status::InProgress, "Monster/ep01.mkv", 1100.0, 1)),
                row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2),
            ),
            (
                "tracked last episode keeps its path and position",
                &TWO,
                vec![eof("ep02.mkv")],
                Some((Status::InProgress, "Monster/ep02.mkv", 900.0, 2)),
                row(Status::Completed, "Monster/ep02.mkv", 900.0, 2),
            ),
            (
                "a long chain lands on the true final episode number",
                &five,
                vec![
                    eof("ep02.mkv"),
                    eof("ep03.mkv"),
                    eof("ep04.mkv"),
                    eof("ep05.mkv"),
                ],
                Some((Status::InProgress, "Monster/ep02.mkv", 1200.0, 2)),
                row(Status::Completed, "Monster/ep02.mkv", 1200.0, 5),
            ),
        ];
        for (label, files, reads, stored, expected) in cases {
            let (_, state) = run(files, &reads, stored);
            assert_eq!(rows(&state), vec![expected], "{label}");
        }
    }

    #[test]
    fn a_finish_supersedes_an_earlier_resume_only_when_newer_and_on_a_later_episode() {
        // Past the wall-clock `updated_at` the first reconcile stamps, so every
        // reading counts as new activity and only the mtime order decides.
        const BASE: u64 = 4_000_000_000;
        let resume = ("ep01.mkv", Rd::NoDuration(300.0), BASE + 100);
        let cases: &[(&str, &[&str], u64, Row)] = &[
            (
                "newer finish of the last episode completes",
                &TWO,
                BASE + 160,
                row(Status::Completed, "Monster/ep01.mkv", 300.0, 2),
            ),
            (
                "newer finish of a middle episode advances past it",
                &THREE,
                BASE + 160,
                row(Status::InProgress, "Monster/ep03.mkv", 0.0, 3),
            ),
            (
                "an equal mtime loses to the resume",
                &TWO,
                BASE + 100,
                row(Status::InProgress, "Monster/ep01.mkv", 300.0, 1),
            ),
            (
                "an older finish loses to the resume",
                &TWO,
                BASE + 40,
                row(Status::InProgress, "Monster/ep01.mkv", 300.0, 1),
            ),
        ];
        for &(label, files, finished_at, ref expected) in cases {
            // The resume is reconciled first; the finish shows up afterwards.
            let mut lib = Lib::new(files);
            let mut state = State::default();
            lib.plant(resume.0, resume.1, resume.2);
            lib.reconcile(&mut state);
            lib.plant("ep02.mkv", Rd::Eof, finished_at);
            lib.reconcile(&mut state);
            assert_eq!(rows(&state), vec![expected.clone()], "{label}");
        }
    }

    // --- records the user dropped, completed or paused ---

    #[test]
    fn each_status_reacts_to_a_reading_by_kind_and_freshness() {
        #[derive(Clone, Copy)]
        enum Kind {
            Same,
            Moved,
            Done,
        }
        for status in ALL_STATUSES {
            for (kind, rd) in [
                (Kind::Same, Rd::NoDuration(300.0)),
                (Kind::Moved, Rd::NoDuration(900.0)),
                (Kind::Done, Rd::Eof),
            ] {
                // At the cutoff, a second after it, and dated in the future.
                for mtime in [STALE, CUTOFF, CUTOFF + 1, CUTOFF + 14 * 86_400] {
                    let stored = Some((status, "Monster/ep01.mkv", 300.0, 1));
                    let (before, state) = run(&THREE, &[("ep01.mkv", rd, mtime)], stored);

                    // An active record skips readings from before its last
                    // update; dropped and completed ones also skip the same second.
                    let sees_it = match status {
                        Status::InProgress | Status::Paused => mtime >= CUTOFF,
                        Status::Dropped | Status::Completed => mtime > CUTOFF,
                    };
                    let label = format!("{status:?} {mtime}");
                    match (sees_it, kind) {
                        (false, _) => assert_eq!(state.series, before, "{label}"),
                        // An active record already sits there: nothing changed.
                        (true, Kind::Same)
                            if matches!(status, Status::InProgress | Status::Paused) =>
                        {
                            assert_eq!(state.series, before, "{label}");
                        }
                        (true, Kind::Same) => assert_eq!(
                            rows(&state),
                            vec![row(Status::InProgress, "Monster/ep01.mkv", 300.0, 1)],
                            "{label}"
                        ),
                        (true, Kind::Moved) => assert_eq!(
                            rows(&state),
                            vec![row(Status::InProgress, "Monster/ep01.mkv", 900.0, 1)],
                            "{label}"
                        ),
                        (true, Kind::Done) => assert_eq!(
                            rows(&state),
                            vec![row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2)],
                            "{label}"
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn a_dropped_or_completed_record_sees_only_readings_newer_than_itself() {
        let dropped = Some((Status::Dropped, "Monster/ep01.mkv", 139.994, 1));
        // A stale bookmark on a later episode does not revive it.
        let (before, state) = run(&THREE, &[("ep03.mkv", Rd::Quit(500.0), STALE)], dropped);
        assert_eq!(state.series, before);

        // Rewatching a finished series from ep01 ignores the old finishes.
        let five = ["ep01.mkv", "ep02.mkv", "ep03.mkv", "ep04.mkv", "ep05.mkv"];
        let mut reads: Vec<Planted> = ["ep02.mkv", "ep03.mkv", "ep04.mkv", "ep05.mkv"]
            .into_iter()
            .map(|file| (file, Rd::Eof, CUTOFF - 86_400))
            .collect();
        reads.push(("ep01.mkv", Rd::Eof, CUTOFF + 86_400));
        let completed = Some((Status::Completed, "Monster/ep05.mkv", 1400.0, 5));
        let (_, state) = run(&five, &reads, completed);
        assert_eq!(
            rows(&state),
            vec![row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2)]
        );

        // A finished lone episode completes the dropped series.
        let (_, state) = run(&["ep01.mkv"], &[("ep01.mkv", Rd::Eof, FRESH)], dropped);
        assert_eq!(
            rows(&state),
            vec![row(Status::Completed, "Monster/ep01.mkv", 139.994, 1)]
        );
    }

    #[test]
    fn a_reading_on_a_dropped_record_counts_as_a_finish_only_with_a_duration_or_eof() {
        let dropped = Some((Status::Dropped, "Monster/ep01.mkv", 139.994, 1));
        let (_, state) = run(&TWO, &[("ep01.mkv", Rd::NearEnd, FRESH)], dropped);
        assert_eq!(
            rows(&state),
            vec![row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2)]
        );
        // Same position, duration unknown: only a resume.
        let (_, state) = run(
            &TWO,
            &[("ep01.mkv", Rd::NoDuration(1454.0), FRESH)],
            dropped,
        );
        assert_eq!(
            rows(&state),
            vec![row(Status::InProgress, "Monster/ep01.mkv", 1454.0, 1)]
        );
    }

    #[test]
    fn a_fresh_reading_on_an_excluded_episode_changes_nothing() {
        let mut lib = Lib::new(&TWO);
        lib.config.exclusions.push(Exclusion {
            root: lib.root.to_string_lossy().into_owned(),
            path: "Monster/ep02.mkv".to_string(),
        });
        lib.plant("ep02.mkv", Rd::Eof, FRESH);
        let original = lib.stored((Status::Dropped, "Monster/ep01.mkv", 139.994, 1));
        let mut state = State {
            series: vec![original.clone()],
            mal_links: Vec::new(),
        };

        lib.reconcile(&mut state);

        assert_eq!(state.series, vec![original]);
    }

    // --- loose video files ---

    #[test]
    fn a_loose_video_under_a_root_is_a_one_episode_series() {
        // (file under the root, whether it is a symlink to a file elsewhere,
        // what mpv logged, expected rows). The link is logged as typed.
        let cases: [(&str, bool, Rd, Vec<Row>); 6] = [
            (
                "Movie.mkv",
                false,
                Rd::Quit(600.0),
                vec![row(Status::InProgress, "Movie.mkv", 600.0, 1)],
            ),
            (
                "Movie.mkv",
                false,
                Rd::NearEnd,
                vec![row(Status::Completed, "Movie.mkv", 0.0, 1)],
            ),
            ("Movie.mkv", false, Rd::Quit(5.0), vec![]),
            (
                "Link.MKV",
                true,
                Rd::Quit(600.0),
                vec![row(Status::InProgress, "Link.MKV", 600.0, 1)],
            ),
            ("notes.txt", false, Rd::Quit(600.0), vec![]),
            ("Movie.mkv", false, Rd::NoDuration(0.0), vec![]),
        ];
        for (file, linked, reading, want) in cases {
            let dir = tempdir().unwrap();
            let root = dir.path().join("Anime");
            let logged = if linked {
                #[cfg(not(unix))]
                continue;
                #[cfg(unix)]
                {
                    let real = dir.path().join("storage/Real.mkv");
                    touch(&real);
                    fs::create_dir_all(&root).unwrap();
                    std::os::unix::fs::symlink(&real, root.join(file)).unwrap();
                }
                root.join(file)
            } else {
                touch(&root.join(file));
                root.join(file)
            };
            let log_dir = dir.path().join("mpv-log");
            script_entry_at(&log_dir, "e1", &logged, reading.fields(), FRESH);
            let mut state = State::default();

            run_reconcile(&default_config(&root), &mut state, &log_dir);

            assert_eq!(rows(&state), want, "{file} linked={linked}");
        }
    }

    // --- idle auto-pause ---

    #[test]
    fn idle_auto_pause_pauses_only_active_records_idle_for_the_whole_window() {
        let now = 100 * 86_400;
        for status in ALL_STATUSES {
            for (days, idle) in [
                (0, 99 * 86_400),
                (30, 30 * 86_400 - 1),
                (30, 30 * 86_400),
                (30, 31 * 86_400),
            ] {
                let mut record =
                    record_at(Path::new("/r"), "Monster", status, "Monster/a.mkv", 0.0, 1);
                record.updated_at = now - idle;
                let mut state = State {
                    series: vec![record.clone()],
                    mal_links: Vec::new(),
                };

                apply_idle_auto_pause(&mut state, days, now, |_| true);

                let pauses = status == Status::InProgress && days > 0 && idle >= days * 86_400;
                let expected = if pauses {
                    SeriesRecord {
                        status: Status::Paused,
                        updated_at: now,
                        ..record
                    }
                } else {
                    record
                };
                assert_eq!(
                    state.series,
                    vec![expected],
                    "{status:?} {days}d idle {idle}"
                );
            }
        }
    }

    #[test]
    fn a_record_reactivated_by_this_reconcile_is_not_idle_paused_in_it() {
        let mut lib = Lib::new(&TWO);
        lib.config.thresholds.auto_pause_days = 1;
        lib.plant("ep01.mkv", Rd::Eof, FRESH);
        let mut state = State {
            series: vec![lib.stored((Status::Dropped, "Monster/ep01.mkv", 300.0, 1))],
            mal_links: Vec::new(),
        };

        lib.reconcile(&mut state);

        assert_eq!(
            rows(&state),
            vec![row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2)]
        );
    }

    // --- every layout resolves to the same behavior ---

    /// A tracked root and the series `Monster` in it, as laid out on disk.
    /// `rels` are the two episodes in order; `logged` is how mpv names them.
    struct Layout {
        config: Config,
        root: PathBuf,
        rels: [&'static str; 2],
        logged: [PathBuf; 2],
        log_dir: PathBuf,
    }

    fn layouts(dir: &Path) -> Vec<(&'static str, Layout)> {
        let mut out = Vec::new();
        let mut add = |label: &'static str,
                       base: PathBuf,
                       root: PathBuf,
                       rels: [&'static str; 2],
                       logged_under: PathBuf| {
            out.push((
                label,
                Layout {
                    config: default_config(&root),
                    logged: rels.map(|rel| logged_under.join(rel)),
                    log_dir: base.join("mpv-log"),
                    root,
                    rels,
                },
            ));
        };
        let plain = ["Monster/ep01.mkv", "Monster/ep02.mkv"];

        let base = dir.join("plain");
        let root = base.join("Anime");
        plain.iter().for_each(|rel| touch(&root.join(rel)));
        add("plain", base, root.clone(), plain, root);

        let base = dir.join("seasons");
        let root = base.join("Anime");
        let seasons = ["Monster/Season 1/ep01.mkv", "Monster/Season 2/ep01.mkv"];
        seasons.iter().for_each(|rel| touch(&root.join(rel)));
        add("seasons", base, root.clone(), seasons, root);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // The root itself is a symlink; mpv logs the real path.
            let base = dir.join("link-root");
            let real = base.join("real");
            plain.iter().for_each(|rel| touch(&real.join(rel)));
            let root = base.join("Anime");
            symlink(&real, &root).unwrap();
            add("symlinked root", base, root, plain, real);

            // The series folder is a symlink to another disk.
            let base = dir.join("link-series");
            let root = base.join("Anime");
            fs::create_dir_all(&root).unwrap();
            let storage = base.join("storage/Monster");
            ["Rel/ep01.mkv", "Rel/ep02.mkv"]
                .iter()
                .for_each(|rel| touch(&storage.join(rel)));
            symlink(&storage, root.join("Monster")).unwrap();
            let rels = ["Monster/Rel/ep01.mkv", "Monster/Rel/ep02.mkv"];
            add("symlinked series folder", base, root.clone(), rels, root);

            // A season folder inside a real series is a symlink.
            let base = dir.join("link-season");
            let root = base.join("tv");
            fs::create_dir_all(root.join("Monster")).unwrap();
            let storage = base.join("storage/Monster S02");
            TWO.iter().for_each(|f| touch(&storage.join(f)));
            symlink(&storage, root.join("Monster/Monster S02")).unwrap();
            let rels = [
                "Monster/Monster S02/ep01.mkv",
                "Monster/Monster S02/ep02.mkv",
            ];
            add("symlinked season", base, root.clone(), rels, root);

            // The episode files are symlinks.
            let base = dir.join("link-files");
            let root = base.join("tv");
            fs::create_dir_all(root.join("Monster")).unwrap();
            for f in TWO {
                let target = base.join("storage").join(f);
                touch(&target);
                symlink(&target, root.join("Monster").join(f)).unwrap();
            }
            add("symlinked files", base, root.clone(), plain, root);
        }
        out
    }

    #[test]
    fn every_layout_reacts_to_fresh_readings_and_ignores_stale_ones() {
        let dir = tempdir().unwrap();
        for (label, layout) in layouts(dir.path()) {
            let dropped = record_at(
                &layout.root,
                "Monster",
                Status::Dropped,
                layout.rels[0],
                139.994,
                1,
            );
            let run_with = |kind: Rd, on: usize, mtime: u64, stored: Option<&SeriesRecord>| {
                // A fresh log dir per run, so readings never leak across runs.
                let log_dir = layout.log_dir.join(format!("{on}-{mtime}"));
                let (duration, position, reason) = kind.fields();
                script_entry_at(
                    &log_dir,
                    "e",
                    &layout.logged[on],
                    (duration, position, reason),
                    mtime,
                );
                let mut state = State {
                    series: stored.cloned().into_iter().collect(),
                    mal_links: Vec::new(),
                };
                run_reconcile(&layout.config, &mut state, &log_dir);
                state
            };
            let core = |state: &State| -> Vec<(Status, String, f64)> {
                state
                    .series
                    .iter()
                    .map(|r| {
                        (
                            r.status,
                            r.current_relative_path.clone(),
                            r.position_seconds,
                        )
                    })
                    .collect()
            };

            let state = run_with(Rd::Eof, 0, FRESH, Some(&dropped));
            assert_eq!(
                core(&state),
                vec![(Status::InProgress, layout.rels[1].to_string(), 0.0)],
                "{label}: fresh eof advances"
            );
            let state = run_with(Rd::Quit(500.0), 1, FRESH, Some(&dropped));
            assert_eq!(
                core(&state),
                vec![(Status::InProgress, layout.rels[1].to_string(), 500.0)],
                "{label}: fresh quit resumes"
            );
            let state = run_with(Rd::Eof, 0, STALE, Some(&dropped));
            assert_eq!(
                state.series,
                vec![dropped.clone()],
                "{label}: stale eof ignored"
            );
            let state = run_with(Rd::Quit(500.0), 1, FRESH, None);
            assert_eq!(
                core(&state),
                vec![(Status::InProgress, layout.rels[1].to_string(), 500.0)],
                "{label}: never-tracked series is created"
            );
        }
    }

    #[test]
    fn nested_roots_keep_the_same_named_series_apart() {
        let dir = tempdir().unwrap();
        let outer = dir.path().join("Anime");
        let inner = outer.join("Rewatch");
        for series in [outer.join("Monster"), inner.join("Monster")] {
            TWO.iter().for_each(|f| touch(&series.join(f)));
        }
        let mut config = default_config(&outer);
        config
            .roots
            .paths
            .push(inner.to_string_lossy().into_owned());
        let log_dir = dir.path().join("mpv-log");
        script_entry_at(
            &log_dir,
            "e1",
            &inner.join("Monster/ep01.mkv"),
            Rd::Eof.fields(),
            FRESH,
        );
        let outer_record = record_at(
            &outer,
            "Monster",
            Status::Dropped,
            "Monster/ep01.mkv",
            139.994,
            1,
        );
        let mut state = State {
            series: vec![
                outer_record.clone(),
                record_at(
                    &inner,
                    "Monster",
                    Status::Dropped,
                    "Monster/ep01.mkv",
                    139.994,
                    1,
                ),
            ],
            mal_links: Vec::new(),
        };

        run_reconcile(&config, &mut state, &log_dir);

        assert_eq!(state.series[0], outer_record);
        assert_eq!(
            rows(&state)[1],
            row(Status::InProgress, "Monster/ep02.mkv", 0.0, 2)
        );
    }

    #[test]
    fn a_stale_record_for_a_nested_root_as_its_parents_series_is_left_untouched() {
        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let rewatches = anime.join("Rewatches");
        touch(&rewatches.join("Monster/ep01.mkv"));
        let mut config = default_config(&anime);
        config
            .roots
            .paths
            .push(rewatches.to_string_lossy().into_owned());
        let log_dir = dir.path().join("mpv-log");
        write_entry(&log_dir, "e1", &rewatches.join("Monster/ep01.mkv"), 300.0);
        let mut stale = record_at(
            &anime,
            "Rewatches",
            Status::InProgress,
            "Rewatches/Monster/ep01.mkv",
            10.0,
            1,
        );
        stale.updated_at = 5;
        let mut state = State {
            series: vec![stale.clone()],
            mal_links: Vec::new(),
        };

        run_reconcile(&config, &mut state, &log_dir);

        assert_eq!(state.series.len(), 2);
        assert_eq!(state.series[0], stale);
        assert_eq!(state.series[1].root, rewatches.to_string_lossy());
        assert_eq!(state.series[1].name, "Monster");
    }

    // --- which root and series a file belongs to ---

    /// `(root, name)` as `classify_root_and_series` returns it.
    fn pair(root: &Path, name: &str) -> Option<(String, String)> {
        Some((root.to_string_lossy().into_owned(), name.to_string()))
    }

    fn roots_of(paths: &[&Path]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn classify_root_and_series_picks_the_most_specific_of_nested_roots() {
        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let rewatches = anime.join("Rewatches");
        touch(&anime.join("Monster").join("ep01.mkv"));
        touch(&rewatches.join("Monster").join("ep01.mkv"));
        let resolved = script_log::resolve_roots(
            &roots_of(&[&anime, &rewatches]),
            &crate::config::Config::default().roots.video_extensions,
            None,
        );

        assert_eq!(
            classify_root_and_series(
                &resolved,
                &normalize(&rewatches.join("Monster/ep01.mkv"), None)
            ),
            pair(&rewatches, "Monster")
        );
        assert_eq!(
            classify_root_and_series(&resolved, &normalize(&anime.join("Monster/ep01.mkv"), None)),
            pair(&anime, "Monster")
        );
    }

    #[test]
    fn classify_root_and_series_keeps_same_named_sibling_roots_apart() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("A").join("Anime");
        let b = dir.path().join("B").join("Anime");
        touch(&a.join("Show").join("ep01.mkv"));
        touch(&b.join("Show").join("ep01.mkv"));
        let resolved = script_log::resolve_roots(
            &roots_of(&[&a, &b]),
            &crate::config::Config::default().roots.video_extensions,
            None,
        );

        assert_eq!(
            classify_root_and_series(&resolved, &normalize(&b.join("Show/ep01.mkv"), None)),
            pair(&b, "Show")
        );
        assert_eq!(
            classify_root_and_series(&resolved, &normalize(&a.join("Show/ep01.mkv"), None)),
            pair(&a, "Show")
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_root_and_series_matches_a_symlinked_series_folder_under_a_nested_root() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let rewatches = anime.join("Rewatches");
        fs::create_dir_all(&rewatches).unwrap();
        let storage = dir.path().join("storage").join("Monster");
        touch(&storage.join("ep01.mkv"));
        symlink(&storage, rewatches.join("Monster")).unwrap();
        let resolved = script_log::resolve_roots(
            &roots_of(&[&anime, &rewatches]),
            &crate::config::Config::default().roots.video_extensions,
            None,
        );

        assert_eq!(
            classify_root_and_series(
                &resolved,
                &normalize(&rewatches.join("Monster/ep01.mkv"), None)
            ),
            pair(&rewatches, "Monster")
        );
    }

    #[test]
    fn classify_root_and_series_is_none_outside_every_root_and_matches_a_missing_root_by_prefix() {
        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let missing = dir.path().join("Unmounted");
        touch(&anime.join("Show").join("ep01.mkv"));
        touch(&dir.path().join("Downloads").join("clip.mkv"));
        let resolved = script_log::resolve_roots(
            &roots_of(&[&anime, &missing]),
            &crate::config::Config::default().roots.video_extensions,
            None,
        );

        assert_eq!(
            classify_root_and_series(
                &resolved,
                &normalize(&dir.path().join("Downloads/clip.mkv"), None)
            ),
            None
        );
        assert_eq!(
            classify_root_and_series(&resolved, &normalize(&missing.join("Show/ep01.mkv"), None)),
            pair(&missing, "Show")
        );
    }

    // --- ani-cli ---

    fn ani_config() -> Config {
        let mut config = Config::default();
        config.ani_cli.enabled = true;
        config
    }

    fn history_of(titles: &[&str]) -> ani_cli::History {
        ani_cli::History::parse(
            &titles
                .iter()
                .enumerate()
                .map(|(i, t)| format!("1\tid-{i}\t{t}\n"))
                .collect::<String>(),
        )
    }

    /// Writes a stream entry for `title` ("<show> Episode <n>"), named by the
    /// title like the script does, with its file mtime set to `mtime`.
    fn write_stream(
        log_dir: &Path,
        title: &str,
        duration: Option<f64>,
        position: Option<f64>,
        reason: &str,
        mtime: SystemTime,
    ) {
        fs::create_dir_all(log_dir).unwrap();
        let path = log_dir.join(title.replace(' ', "_"));
        fs::write(
            &path,
            format!(
                "# https://cdn.example/{}/index.m3u8?token=abc\ntitle={title}\nduration={}\nposition={}\nreason={reason}\n",
                title.replace(' ', "-"),
                duration.map(|d| d.to_string()).unwrap_or_default(),
                position.map(|p| p.to_string()).unwrap_or_default(),
            ),
        )
        .unwrap();
        set_mtime(&path, mtime);
    }

    fn run_ani(config: &Config, state: &mut State, log_dir: &Path, history: &ani_cli::History) {
        reconcile_with_inputs(
            config,
            state,
            None,
            &[log_dir.to_path_buf()],
            history,
            Reach::Everything,
        );
    }

    /// An ani-cli record with a whole-value `updated_at` of `updated_at`.
    fn ani_record(
        status: Status,
        title: &str,
        position_seconds: f64,
        episode_number: u32,
        updated_at: u64,
    ) -> SeriesRecord {
        SeriesRecord {
            root: ani_cli::ROOT.to_string(),
            name: title.to_string(),
            status,
            current_relative_path: String::new(),
            position_seconds,
            episode_number: Some(episode_number),
            updated_at,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    /// `Blue Lock`, tracked through ani-cli, with its streams in one log dir.
    struct Ani {
        _dir: TempDir,
        log: PathBuf,
        history: ani_cli::History,
        state: State,
    }

    impl Ani {
        fn new() -> Ani {
            let dir = tempdir().unwrap();
            let log = dir.path().join("mpv-log");
            Ani {
                _dir: dir,
                log,
                history: history_of(&["Blue Lock"]),
                state: State::default(),
            }
        }

        /// A quit at `position` of a 1400s episode.
        fn quit(&self, episode: u32, position: f64, mtime: u64) {
            let title = format!("Blue Lock Episode {episode}");
            write_stream(
                &self.log,
                &title,
                Some(1400.0),
                Some(position),
                "quit",
                at(mtime),
            );
        }

        fn eof(&self, episode: u32, mtime: u64) {
            let title = format!("Blue Lock Episode {episode}");
            write_stream(
                &self.log,
                &title,
                Some(1400.0),
                Some(1399.0),
                "eof",
                at(mtime),
            );
        }

        fn total(&mut self, title: &str, total: Option<u32>) {
            self.state.mal_links.push(crate::state::MalLink {
                root: ani_cli::ROOT.to_string(),
                name: title.to_string(),
                mal_id: 7,
                total_episodes: total,
            });
        }

        /// Replaces the stored record, as if an earlier pass had left it so.
        fn store(&mut self, status: Status, position: f64, episode: u32, updated_at: u64) {
            self.state.series = vec![ani_record(
                status,
                "Blue Lock",
                position,
                episode,
                updated_at,
            )];
        }

        fn run(&mut self) {
            run_ani(&ani_config(), &mut self.state, &self.log, &self.history);
        }

        /// The records with `updated_at` blanked, for whole-value comparison.
        fn records(&self) -> Vec<SeriesRecord> {
            self.state
                .series
                .iter()
                .map(|r| SeriesRecord {
                    updated_at: 0,
                    ..r.clone()
                })
                .collect()
        }
    }

    fn blue(status: Status, position: f64, episode: u32) -> Vec<SeriesRecord> {
        vec![ani_record(status, "Blue Lock", position, episode, 0)]
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn ani_cli_readings_create_records_only_when_ani_cli_owns_the_title() {
        // (title, duration, position, reason), history, enabled -> records.
        type Stream = (&'static str, Option<f64>, Option<f64>, &'static str);
        let quit = |title, position| -> Stream { (title, Some(1400.0), Some(position), "quit") };
        let cases: Vec<(&str, Stream, &[&str], bool, Vec<SeriesRecord>)> = vec![
            (
                "resume",
                quit("Blue Lock Episode 9", 300.0),
                &["Blue Lock"],
                true,
                blue(Status::InProgress, 300.0, 9),
            ),
            (
                "just below resume_seconds",
                quit("Blue Lock Episode 9", 119.9),
                &["Blue Lock"],
                true,
                vec![],
            ),
            (
                "at resume_seconds",
                quit("Blue Lock Episode 9", 120.0),
                &["Blue Lock"],
                true,
                blue(Status::InProgress, 120.0, 9),
            ),
            (
                "eof moves to the next episode at 0",
                ("Blue Lock Episode 9", Some(1400.0), Some(1399.0), "eof"),
                &["Blue Lock"],
                true,
                blue(Status::InProgress, 0.0, 10),
            ),
            (
                "remaining equal to the window finishes",
                quit("Blue Lock Episode 9", 1220.0),
                &["Blue Lock"],
                true,
                blue(Status::InProgress, 0.0, 10),
            ),
            (
                "one second outside the window resumes",
                quit("Blue Lock Episode 9", 1219.0),
                &["Blue Lock"],
                true,
                blue(Status::InProgress, 1219.0, 9),
            ),
            (
                "a short stream is not completed by the window",
                ("Blue Lock Episode 9", Some(60.0), Some(45.0), "quit"),
                &["Blue Lock"],
                true,
                vec![],
            ),
            (
                "title missing from history",
                quit("Some Video Episode 3", 500.0),
                &["Blue Lock"],
                true,
                vec![],
            ),
            (
                "source not enabled",
                quit("Blue Lock Episode 9", 300.0),
                &["Blue Lock"],
                false,
                vec![],
            ),
            (
                "fractional episode",
                quit("Blue Lock Episode 12.5", 500.0),
                &["Blue Lock"],
                true,
                vec![],
            ),
            (
                "title listed twice in history",
                quit("Twin Episode 2", 500.0),
                &["Twin", "Twin"],
                true,
                vec![ani_record(Status::InProgress, "Twin", 500.0, 2, 0)],
            ),
        ];
        for (label, (title, duration, position, reason), history, enabled, expected) in cases {
            let dir = tempdir().unwrap();
            let log = dir.path().join("mpv-log");
            write_stream(&log, title, duration, position, reason, at(CUTOFF));
            let config = if enabled {
                ani_config()
            } else {
                Config::default()
            };
            let mut state = State::default();

            run_ani(&config, &mut state, &log, &history_of(history));

            for record in &mut state.series {
                record.updated_at = 0;
            }
            assert_eq!(state.series, expected, "{label}");
        }
    }

    #[test]
    fn ani_cli_the_furthest_usable_episode_decides_and_gaps_do_not_block() {
        let mut ani = Ani::new();
        ani.quit(3, 300.0, CUTOFF);
        ani.quit(5, 700.0, CUTOFF);
        ani.quit(4, 200.0, CUTOFF);
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 700.0, 5));

        let mut ani = Ani::new();
        (1..=3).for_each(|ep| ani.eof(ep, CUTOFF));
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 0.0, 4));

        let mut ani = Ani::new();
        ani.quit(3, 300.0, CUTOFF);
        ani.eof(7, CUTOFF);
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 0.0, 8));
    }

    #[test]
    fn ani_cli_an_unchanged_reading_does_not_bump_updated_at() {
        let mut ani = Ani::new();
        ani.quit(9, 300.0, CUTOFF);
        ani.run();
        ani.state.series[0].updated_at = 5;
        ani.run();
        assert_eq!(
            ani.state.series,
            vec![ani_record(Status::InProgress, "Blue Lock", 300.0, 9, 5)]
        );
    }

    #[test]
    fn ani_cli_an_absent_stream_leaves_the_record_alone_even_when_history_lost_it() {
        let mut ani = Ani::new();
        ani.store(Status::InProgress, 300.0, 5, 5);
        ani.history = ani_cli::History::default();
        ani.run();
        assert_eq!(
            ani.state.series,
            vec![ani_record(Status::InProgress, "Blue Lock", 300.0, 5, 5)]
        );
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn ani_cli_each_status_reacts_to_a_reading_by_kind_and_freshness() {
        // Stored: episode 5 at 300s, updated at CUTOFF.
        for status in ALL_STATUSES {
            let active = matches!(status, Status::InProgress | Status::Paused);
            for mtime in [CUTOFF - 1, CUTOFF, CUTOFF + 1] {
                let sees_it = active || mtime > CUTOFF;
                // (reading, what an active record, and a record that sees it, becomes)
                let cases: [(&str, Box<dyn Fn(&Ani)>, Vec<SeriesRecord>); 3] = [
                    (
                        "same episode, moved",
                        Box::new(move |a| a.quit(5, 900.0, mtime)),
                        blue(Status::InProgress, 900.0, 5),
                    ),
                    (
                        "an earlier episode",
                        Box::new(move |a| a.quit(2, 400.0, mtime)),
                        // Only a dropped or completed record counts it as new watching.
                        if active {
                            blue(status, 300.0, 5)
                        } else {
                            blue(Status::InProgress, 400.0, 2)
                        },
                    ),
                    (
                        "same episode, finished",
                        Box::new(move |a| a.eof(5, mtime)),
                        blue(Status::InProgress, 0.0, 6),
                    ),
                ];
                for (label, plant, reacts) in cases {
                    let mut ani = Ani::new();
                    ani.store(status, 300.0, 5, CUTOFF);
                    plant(&ani);
                    ani.run();
                    let expected = if sees_it {
                        reacts
                    } else {
                        blue(status, 300.0, 5)
                    };
                    assert_eq!(ani.records(), expected, "{status:?} {label} at {mtime}");
                }
            }
        }
    }

    #[test]
    fn ani_cli_active_record_updates_when_only_the_episode_or_only_the_position_changes() {
        for (episode, position) in [(6, 300.0), (5, 900.0)] {
            let mut ani = Ani::new();
            ani.store(Status::InProgress, 300.0, 5, 5);
            ani.quit(episode, position, CUTOFF + 10);
            ani.run();
            assert_eq!(
                ani.records(),
                blue(Status::InProgress, position, episode),
                "episode {episode} position {position}"
            );
        }
    }

    #[test]
    fn ani_cli_and_folder_series_with_the_same_name_keep_separate_records() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        let folder_ep = root.join("Blue Lock").join("ep01.mkv");
        touch(&folder_ep);
        touch(&root.join("Blue Lock").join("ep02.mkv"));
        let log = dir.path().join("mpv-log");
        write_entry(&log, "folder", &folder_ep, 500.0);
        write_stream(
            &log,
            "Blue Lock Episode 9",
            Some(1400.0),
            Some(300.0),
            "quit",
            at(CUTOFF),
        );
        let mut config = default_config(&root);
        config.ani_cli.enabled = true;
        let mut state = State::default();

        run_ani(&config, &mut state, &log, &history_of(&["Blue Lock"]));

        let mut records: Vec<(String, String, Option<u32>, f64)> = state
            .series
            .iter()
            .map(|r| {
                (
                    r.root.clone(),
                    r.name.clone(),
                    r.episode_number,
                    r.position_seconds,
                )
            })
            .collect();
        records.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            records,
            vec![
                (
                    root.to_string_lossy().into_owned(),
                    "Blue Lock".to_string(),
                    Some(1),
                    500.0
                ),
                (
                    ani_cli::ROOT.to_string(),
                    "Blue Lock".to_string(),
                    Some(9),
                    300.0
                ),
            ]
        );
    }

    #[test]
    fn ani_cli_records_are_subject_to_idle_auto_pause() {
        let mut ani = Ani::new();
        ani.quit(5, 300.0, CUTOFF);
        ani.run();
        ani.state.series[0].updated_at = 1;
        let mut config = ani_config();
        config.thresholds.auto_pause_days = 1;
        run_ani(&config, &mut ani.state, &ani.log, &ani.history);
        assert_eq!(ani.state.series[0].status, Status::Paused);
    }

    // --- ani-cli: completion from MAL's total ---

    #[test]
    fn ani_cli_finishing_an_episode_completes_only_at_exactly_a_known_total() {
        // (total for this title, title the total belongs to, finished episode) -> record.
        let cases: &[(Option<u32>, &str, u32, Status, u32)] = &[
            (Some(12), "Blue Lock", 11, Status::InProgress, 12),
            (Some(12), "Blue Lock", 12, Status::Completed, 12),
            (Some(12), "Blue Lock", 13, Status::InProgress, 14),
            // An unknown or zero total never completes.
            (None, "Blue Lock", 12, Status::InProgress, 13),
            (Some(0), "Blue Lock", 0, Status::InProgress, 1),
            // Another show's total says nothing about this one.
            (Some(12), "Chained Soldier", 12, Status::InProgress, 13),
        ];
        for &(total, title, episode, status, expected_episode) in cases {
            let mut ani = Ani::new();
            ani.eof(episode, CUTOFF);
            ani.total(title, total);
            ani.run();
            assert_eq!(
                ani.records(),
                blue(status, 0.0, expected_episode),
                "{title} total {total:?} finished {episode}"
            );
        }
    }

    #[test]
    fn ani_cli_a_resume_on_the_final_episode_stays_in_progress_there() {
        let mut ani = Ani::new();
        ani.quit(12, 300.0, CUTOFF);
        ani.total("Blue Lock", Some(12));
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 300.0, 12));
    }

    #[test]
    fn ani_cli_a_total_learned_later_completes_a_cursor_already_past_the_last_episode() {
        let mut ani = Ani::new();
        ani.eof(12, CUTOFF);
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 0.0, 13));

        ani.total("Blue Lock", Some(12));
        ani.run();
        assert_eq!(ani.records(), blue(Status::Completed, 0.0, 12));
    }

    #[test]
    fn ani_cli_finishing_the_final_episode_completes_a_paused_record_keeping_its_position() {
        let mut ani = Ani::new();
        ani.total("Blue Lock", Some(12));
        ani.store(Status::Paused, 300.0, 12, 5);
        ani.eof(12, CUTOFF + 10);
        ani.run();
        assert_eq!(ani.records(), blue(Status::Completed, 300.0, 12));
    }

    #[test]
    fn ani_cli_a_completed_show_ignores_its_old_final_reading_and_reactivates_on_newer_playback() {
        let mut ani = Ani::new();
        ani.total("Blue Lock", Some(12));
        ani.eof(12, CUTOFF);
        ani.run();
        ani.state.series[0].updated_at = CUTOFF + 100;
        ani.run();
        assert_eq!(
            ani.state.series,
            vec![ani_record(
                Status::Completed,
                "Blue Lock",
                0.0,
                12,
                CUTOFF + 100
            )]
        );

        ani.quit(3, 500.0, CUTOFF + 200);
        ani.run();
        assert_eq!(ani.records(), blue(Status::InProgress, 500.0, 3));
    }

    // --- ani-cli: completion from ani-cli's own "Invalid episode!" ---

    #[test]
    fn complete_ani_cli_show_completes_only_a_cursor_just_past_a_finished_episode() {
        // (status, position, cursor episode, episode ani-cli rejected, title)
        let cases: &[(Status, f64, u32, u32, &str, bool)] = &[
            (Status::InProgress, 0.0, 13, 13, "Blue Lock", true),
            (Status::Paused, 0.0, 13, 13, "Blue Lock", true),
            (Status::Completed, 0.0, 13, 13, "Blue Lock", false),
            (Status::Dropped, 0.0, 13, 13, "Blue Lock", false),
            // Mid-episode, another episode, another show, or no finished episode.
            (Status::InProgress, 300.0, 13, 13, "Blue Lock", false),
            (Status::InProgress, 0.0, 13, 12, "Blue Lock", false),
            (Status::InProgress, 0.0, 13, 14, "Blue Lock", false),
            (Status::InProgress, 0.0, 13, 13, "Other Show", false),
            (Status::InProgress, 0.0, 0, 0, "Blue Lock", false),
        ];
        for &(status, position, cursor, rejected, title, completes) in cases {
            let original = ani_record(status, "Blue Lock", position, cursor, 0);
            let mut state = State {
                series: vec![original.clone()],
                mal_links: Vec::new(),
            };

            let changed = complete_ani_cli_show(&mut state, title, rejected);

            let label = format!("{status:?} {position} {cursor} {rejected} {title}");
            assert_eq!(changed, completes, "{label}");
            if completes {
                // The record keeps the last finished episode.
                assert_eq!(state.series[0].status, Status::Completed, "{label}");
                assert_eq!(state.series[0].episode_number, Some(cursor - 1), "{label}");
                assert!(state.series[0].updated_at >= now_unix() - 5, "{label}");
            } else {
                assert_eq!(state.series, vec![original], "{label}");
            }
        }
        assert!(!complete_ani_cli_show(
            &mut State::default(),
            "Blue Lock",
            13
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_reach_leaves_linked_series_for_the_full_run() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let (root, storage) = (dir.path().join("Anime"), dir.path().join("Storage"));
        let log = dir.path().join("log");
        for folder in [
            root.join("Plain"),
            storage.join("Linked"),
            storage.join("S01"),
        ] {
            for ep in ["ep01.mkv", "ep02.mkv"] {
                touch(&folder.join(ep));
            }
        }
        fs::create_dir_all(root.join("Season")).unwrap();
        symlink(storage.join("Linked"), root.join("Linked")).unwrap();
        symlink(storage.join("S01"), root.join("Season/S01")).unwrap();
        // Idle long enough to auto-pause, unless its log entry is read first.
        let old = now_unix() - 30 * 86_400;
        let mut config = default_config(&root);
        config.thresholds.auto_pause_days = 7;

        let row = |name: &str, status, episode: &str, updated_at| {
            (
                name.to_string(),
                status,
                format!("{name}/{episode}"),
                updated_at,
            )
        };
        let mut state = State::default();
        for (name, first) in [
            ("Plain", "ep01.mkv"),
            ("Linked", "ep01.mkv"),
            ("Season", "S01/ep01.mkv"),
            ("Season Idle", "ep01.mkv"),
        ] {
            state.series.push(SeriesRecord {
                root: root.to_string_lossy().into_owned(),
                name: name.to_string(),
                status: Status::InProgress,
                current_relative_path: format!("{name}/{first}"),
                position_seconds: 0.0,
                episode_number: Some(1),
                updated_at: old,
                mal_episode_awareness: None,
                season_number: None,
            });
        }
        for (entry, file) in [
            ("a", root.join("Plain/ep01.mkv")),
            // Logged by its real path, as when opened from a file manager.
            ("b", storage.join("Linked/ep01.mkv")),
            ("c", root.join("Season/S01/ep01.mkv")),
        ] {
            script_entry_at(
                &log,
                entry,
                &file,
                (Some(1420.0), Some(1420.0), "eof"),
                old + 60,
            );
        }

        let run = |mut state: State, reach| {
            reconcile_with_inputs(
                &config,
                &mut state,
                None,
                std::slice::from_ref(&log),
                &ani_cli::History::default(),
                reach,
            );
            state
        };
        // `true` for a record this run changed.
        let rows = |state: &State| -> Vec<_> {
            state
                .series
                .iter()
                .map(|r| {
                    (
                        r.name.clone(),
                        r.status,
                        r.current_relative_path.clone(),
                        r.updated_at != old,
                    )
                })
                .collect()
        };

        assert_eq!(run(state.clone(), Reach::AniCli), state);

        let partial = run(state.clone(), Reach::Unlinked);
        assert_eq!(
            rows(&partial),
            [
                row("Plain", Status::InProgress, "ep02.mkv", true),
                row("Linked", Status::InProgress, "ep01.mkv", false),
                row("Season", Status::InProgress, "S01/ep01.mkv", false),
                row("Season Idle", Status::Paused, "ep01.mkv", true),
            ]
        );
        let full = [
            row("Plain", Status::InProgress, "ep02.mkv", true),
            row("Linked", Status::InProgress, "ep02.mkv", true),
            row("Season", Status::InProgress, "S01/ep02.mkv", true),
            row("Season Idle", Status::Paused, "ep01.mkv", true),
        ];
        assert_eq!(rows(&run(state, Reach::Everything)), full);
        assert_eq!(rows(&run(partial, Reach::Everything)), full);
    }
}
