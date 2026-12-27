//! MyAnimeList linking and the two-way episode-progress merge.
//!
//! Series → MAL-id links live in `state.toml` (`state::MalLink`), since
//! Tsuzuki writes them itself. The local side of the merge is
//! [`local_effective_episode`], never the raw `episode_number`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::Deserialize;

use crate::ani_cli;
use crate::anitomy;
use crate::config::{Config, SyncExclusion};
use crate::exclude;
use crate::mal::{HttpResponse, MalHttpClient};
use crate::roots::{expand_tilde, normalize, tracked_real_paths};
use crate::series::{self, is_series_dir};
use crate::state::{MalLink, SeriesRecord, State, Status, now_unix};

pub const API_BASE: &str = "https://api.myanimelist.net/v2";

/// Minimum time between the starts of consecutive series' MAL calls within one
/// `sync` run. Not a config field; tests pass `Duration::ZERO`.
pub const API_CALL_DELAY: Duration = Duration::from_millis(300);

/// Fewest linked series for which one list fetch replaces a lookup each. The
/// list is a much larger response, and a changed series is still looked up.
const LIST_FETCH_MIN_TARGETS: usize = 3;

/// Waits until `delay` has passed since the previous call started, then marks
/// this call's start in `last_start` (`None` before the first call).
fn throttle(last_start: &mut Option<Instant>, delay: Duration) {
    if let Some(start) = *last_start {
        std::thread::sleep(remaining_wait(start.elapsed(), delay));
    }
    *last_start = Some(Instant::now());
}

fn remaining_wait(since_last_start: Duration, delay: Duration) -> Duration {
    delay.saturating_sub(since_last_start)
}

// --- Title normalization, exact-match linking, similarity ranking ---

/// Strips bracketed content, lowercases, and collapses whitespace so local
/// folder names and MAL titles compare equal.
pub fn normalize_title(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth: i32 = 0;
    for c in input.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimeTitles {
    pub main: String,
    pub en: String,
    pub ja: String,
    pub synonyms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimeListEntry {
    pub id: u32,
    pub titles: AnimeTitles,
    pub num_episodes_watched: u32,
    pub num_episodes: u32,
    pub status: MalListStatus,
}

/// MAL's anime-list statuses. `Unknown` absorbs unrecognized API values,
/// which sync leaves untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MalListStatus {
    Watching,
    Completed,
    OnHold,
    Dropped,
    PlanToWatch,
    #[default]
    #[serde(other)]
    Unknown,
}

impl MalListStatus {
    fn api_value(self) -> Option<&'static str> {
        match self {
            MalListStatus::Watching => Some("watching"),
            MalListStatus::Completed => Some("completed"),
            MalListStatus::OnHold => Some("on_hold"),
            MalListStatus::Dropped => Some("dropped"),
            MalListStatus::PlanToWatch => Some("plan_to_watch"),
            MalListStatus::Unknown => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            MalListStatus::Watching => "Watching",
            MalListStatus::Completed => "Completed",
            MalListStatus::OnHold => "On Hold",
            MalListStatus::Dropped => "Dropped",
            MalListStatus::PlanToWatch => "Plan to Watch",
            MalListStatus::Unknown => "Unknown",
        }
    }
}

/// Every known title of an entry: main, English, Japanese (when present),
/// and synonyms.
fn candidate_titles(entry: &AnimeListEntry) -> Vec<&str> {
    let mut titles = vec![entry.titles.main.as_str()];
    if !entry.titles.en.is_empty() {
        titles.push(&entry.titles.en);
    }
    if !entry.titles.ja.is_empty() {
        titles.push(&entry.titles.ja);
    }
    titles.extend(entry.titles.synonyms.iter().map(|s| s.as_str()));
    titles
}

/// The entry with a title equal to `local_name` after normalization. Never
/// fuzzy.
pub fn find_exact_match<'a>(
    local_name: &str,
    entries: &'a [AnimeListEntry],
) -> Option<&'a AnimeListEntry> {
    let target = normalize_title(local_name);
    entries.iter().find(|e| {
        candidate_titles(e)
            .iter()
            .any(|t| normalize_title(t) == target)
    })
}

/// Character-based Levenshtein distance. Only ranks displayed candidates.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

/// Normalized similarity in `[0.0, 1.0]` (`1.0` = identical after
/// normalization), for ranking display candidates only.
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (normalize_title(a), normalize_title(b));
    let max_len = a.chars().count().max(b.chars().count());
    if max_len == 0 {
        return 1.0;
    }
    1.0 - (levenshtein(&a, &b) as f64 / max_len as f64)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub mal_id: u32,
    pub title: String,
    pub similarity: f64,
}

/// The `top_n` entries closest to `local_name` by title similarity.
/// Display-only; never decides a link.
pub fn rank_candidates(
    local_name: &str,
    entries: &[AnimeListEntry],
    top_n: usize,
) -> Vec<Candidate> {
    let mut scored: Vec<Candidate> = entries
        .iter()
        .map(|e| {
            let similarity = candidate_titles(e)
                .iter()
                .map(|t| title_similarity(local_name, t))
                .fold(0.0_f64, f64::max);
            Candidate {
                mal_id: e.id,
                title: e.titles.main.clone(),
                similarity,
            }
        })
        .collect();
    scored.sort_by(|a, b| b.similarity.partial_cmp(&a.similarity).unwrap());
    scored.truncate(top_n);
    scored
}

/// The closest candidate, only if its similarity reaches
/// `fuzzy_match_threshold`. A display-only suggestion; `find_exact_match`
/// alone decides links.
pub fn best_candidate(
    local_name: &str,
    entries: &[AnimeListEntry],
    fuzzy_match_threshold: f64,
) -> Option<Candidate> {
    rank_candidates(local_name, entries, 1)
        .into_iter()
        .next()
        .filter(|c| c.similarity >= fuzzy_match_threshold)
}

// --- MAL data API: fetch list, fetch one anime's status, push a count ---

#[derive(Debug)]
pub enum SyncApiError {
    /// Could not reach MAL at all.
    Transport(String),
    /// MAL responded, but rejected the request (non-2xx).
    Rejected(String),
    /// MAL responded 2xx but the body wasn't the JSON shape expected.
    Parse(String),
}

impl fmt::Display for SyncApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncApiError::Transport(m) => write!(f, "can't reach MyAnimeList: {m}"),
            SyncApiError::Rejected(m) => write!(f, "MyAnimeList rejected the request: {m}"),
            SyncApiError::Parse(m) => write!(f, "could not parse MyAnimeList's response: {m}"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct AlternativeTitlesJson {
    #[serde(default)]
    en: String,
    #[serde(default)]
    ja: String,
    #[serde(default)]
    synonyms: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MyListStatusJson {
    #[serde(default)]
    status: MalListStatus,
    #[serde(default)]
    num_episodes_watched: u32,
}

#[derive(Debug, Deserialize)]
struct AnimeNodeJson {
    id: u32,
    title: String,
    #[serde(default)]
    alternative_titles: Option<AlternativeTitlesJson>,
    #[serde(default)]
    my_list_status: Option<MyListStatusJson>,
    #[serde(default)]
    num_episodes: u32,
}

#[derive(Debug, Deserialize)]
struct AnimeListEntryJson {
    node: AnimeNodeJson,
    /// The user-list endpoint returns this beside `node`; the single-anime
    /// endpoint instead returns `my_list_status` inside the anime object.
    #[serde(default)]
    list_status: Option<MyListStatusJson>,
}

#[derive(Debug, Deserialize)]
struct PagingJson {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnimeListResponseJson {
    data: Vec<AnimeListEntryJson>,
    #[serde(default)]
    paging: Option<PagingJson>,
}

fn to_anime_list_entry(entry: AnimeListEntryJson) -> AnimeListEntry {
    let node = entry.node;
    let (en, ja, synonyms) = match node.alternative_titles {
        Some(t) => (t.en, t.ja, t.synonyms),
        None => (String::new(), String::new(), Vec::new()),
    };
    let (num_episodes_watched, status) = entry
        .list_status
        .or(node.my_list_status)
        .map(|s| (s.num_episodes_watched, s.status))
        .unwrap_or((0, MalListStatus::Unknown));
    AnimeListEntry {
        id: node.id,
        titles: AnimeTitles {
            main: node.title,
            en,
            ja,
            synonyms,
        },
        num_episodes_watched,
        num_episodes: node.num_episodes,
        status,
    }
}

/// Page cap against a looping `paging.next` chain.
const MAX_LIST_PAGES: usize = 200;

/// Fetches the user's full anime list, following `paging.next`. The requested
/// fields cover linking, merging and status transitions, so a freshly linked
/// or unchanged series needs no lookup of its own.
pub fn fetch_anime_list(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    last_start: &mut Option<Instant>,
    delay: Duration,
) -> Result<Vec<AnimeListEntry>, SyncApiError> {
    let mut entries = Vec::new();
    let mut url = format!("{API_BASE}/users/@me/animelist");
    let mut query: Vec<(&str, &str)> = vec![
        ("fields", "alternative_titles,num_episodes,list_status"),
        ("limit", "1000"),
        ("nsfw", "true"),
    ];

    for _ in 0..MAX_LIST_PAGES {
        throttle(last_start, delay);
        let resp = client
            .get(&url, bearer_token, &query)
            .map_err(|e| SyncApiError::Transport(e.to_string()))?;
        require_success(&resp)?;
        let parsed: AnimeListResponseJson =
            serde_json::from_str(&resp.body).map_err(|e| SyncApiError::Parse(e.to_string()))?;

        for item in parsed.data {
            entries.push(to_anime_list_entry(item));
        }

        match parsed.paging.and_then(|p| p.next) {
            Some(next) if next != url => {
                url = next;
                query = Vec::new(); // the next URL already embeds every query param
            }
            _ => break,
        }
    }

    Ok(entries)
}

fn require_success(resp: &HttpResponse) -> Result<(), SyncApiError> {
    if !(200..300).contains(&resp.status) {
        return Err(SyncApiError::Rejected(format!(
            "HTTP {}: {}",
            resp.status, resp.body
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimeStatus {
    /// Whether `my_list_status` was present, i.e. the anime is on the user's
    /// list.
    pub on_list: bool,
    pub num_episodes_watched: u32,
    pub num_episodes: u32,
    pub status: MalListStatus,
}

impl From<&AnimeListEntry> for AnimeStatus {
    fn from(entry: &AnimeListEntry) -> Self {
        AnimeStatus {
            on_list: true,
            num_episodes_watched: entry.num_episodes_watched,
            num_episodes: entry.num_episodes,
            status: entry.status,
        }
    }
}

/// One anime's list status by ID. Validates `sync link --mal-id` and reads
/// MAL's current progress for a linked series.
pub fn fetch_anime_status(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    mal_id: u32,
) -> Result<AnimeStatus, SyncApiError> {
    let url = format!("{API_BASE}/anime/{mal_id}");
    let resp = client
        .get(
            &url,
            bearer_token,
            &[("fields", "num_episodes,my_list_status")],
        )
        .map_err(|e| SyncApiError::Transport(e.to_string()))?;
    require_success(&resp)?;
    let parsed: AnimeNodeJson =
        serde_json::from_str(&resp.body).map_err(|e| SyncApiError::Parse(e.to_string()))?;
    let on_list = parsed.my_list_status.is_some();
    let (num_episodes_watched, status) = parsed
        .my_list_status
        .map(|s| (s.num_episodes_watched, s.status))
        .unwrap_or((0, MalListStatus::Unknown));
    Ok(AnimeStatus {
        on_list,
        num_episodes_watched,
        num_episodes: parsed.num_episodes,
        status,
    })
}

/// Updates MAL via `PATCH /v2/anime/{id}/my_list_status`.
///
/// The request field is `num_watched_episodes`, while responses report
/// `num_episodes_watched`; MAL silently ignores the wrong name. Episode count,
/// status and dates go in one request so a failure can't apply half. Dates are
/// sent only with a forward status transition.
fn update_mal_entry(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    mal_id: u32,
    num_watched_episodes: Option<u32>,
    status: Option<MalListStatus>,
    start_date: Option<&str>,
    finish_date: Option<&str>,
) -> Result<(), SyncApiError> {
    let url = format!("{API_BASE}/anime/{mal_id}/my_list_status");
    let episode_value = num_watched_episodes.map(|value| value.to_string());
    let mut params = Vec::new();
    if let Some(value) = episode_value.as_deref() {
        params.push(("num_watched_episodes", value));
    }
    if let Some(value) = status.and_then(MalListStatus::api_value) {
        params.push(("status", value));
    }
    if let Some(value) = start_date {
        params.push(("start_date", value));
    }
    if let Some(value) = finish_date {
        params.push(("finish_date", value));
    }
    if params.is_empty() {
        return Ok(());
    }
    let resp = client
        .patch_form(&url, bearer_token, &params)
        .map_err(|e| SyncApiError::Transport(e.to_string()))?;
    require_success(&resp)?;
    Ok(())
}

// --- Merge decision ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAction {
    /// Local is ahead — push this number to MAL.
    Push(u32),
    /// MAL is ahead — update local awareness only, to this number.
    Pull(u32),
    /// Episode counts already agree, but MAL's list status changed.
    RemoteStatus(MalListStatus),
    NoOp,
}

/// Takes the higher number in either direction; never overwrites down.
pub fn decide_merge(local: u32, mal: u32) -> MergeAction {
    match local.cmp(&mal) {
        std::cmp::Ordering::Greater => MergeAction::Push(local),
        std::cmp::Ordering::Less => MergeAction::Pull(mal),
        std::cmp::Ordering::Equal => MergeAction::NoOp,
    }
}

/// The automatic forward status transition, if any. Never changes
/// `on_hold`/`dropped` or moves a status backward. Finished means MAL's total
/// is reached or the local series is `Completed`.
fn desired_status(
    current: MalListStatus,
    watched: u32,
    total_episodes: u32,
    local_finished: bool,
) -> Option<MalListStatus> {
    if watched == 0 {
        return None;
    }
    let finished = local_finished || (total_episodes > 0 && watched >= total_episodes);
    match (current, finished) {
        (MalListStatus::PlanToWatch, true) | (MalListStatus::Watching, true) => {
            Some(MalListStatus::Completed)
        }
        (MalListStatus::PlanToWatch, false) => Some(MalListStatus::Watching),
        _ => None,
    }
}

/// Start/finish dates for a forward status transition, using the local date
/// captured once per run. A series completed in one run gets both.
fn transition_dates(
    current: MalListStatus,
    next: Option<MalListStatus>,
    sync_date: &str,
) -> (Option<&str>, Option<&str>) {
    match (current, next) {
        (MalListStatus::PlanToWatch, Some(MalListStatus::Watching)) => (Some(sync_date), None),
        (MalListStatus::Watching, Some(MalListStatus::Completed)) => (None, Some(sync_date)),
        (MalListStatus::PlanToWatch, Some(MalListStatus::Completed)) => {
            (Some(sync_date), Some(sync_date))
        }
        _ => (None, None),
    }
}

/// Watched-episode count on the local side of the merge, including
/// `mal_episode_awareness`.
///
/// `episode_number` is a cursor: the episode being watched or just advanced
/// to, not yet finished. MAL counts watched episodes, so the count is
/// `episode_number - 1`. A `Completed` record's cursor stays on the finished
/// finale, so there it is the count itself.
pub fn local_effective_episode(record: &SeriesRecord) -> u32 {
    let cursor = record.episode_number.unwrap_or(0);
    let watched = if record.status == Status::Completed {
        cursor
    } else {
        cursor.saturating_sub(1)
    };
    watched.max(record.mal_episode_awareness.unwrap_or(0))
}

/// An ani-cli show has no files to walk: when MAL has watched at least the
/// cursor episode, the cursor moves to the episode after MAL's count, at 0.
fn advance_ani_cli_cursor(record: &mut SeriesRecord, watched_episodes: u32) -> bool {
    let Some(cursor) = record.episode_number else {
        return false;
    };
    let next = watched_episodes.saturating_add(1);
    if next <= cursor {
        return false;
    }
    record.position_seconds = 0.0;
    record.episode_number = Some(next);
    record.season_number = None;
    record.updated_at = now_unix();
    true
}

/// Moves the local cursor to the first on-disk episode after
/// `watched_episodes`, at position zero.
///
/// The ordered file list is authoritative; anitomy only finds the first entry
/// numbered above the watched count. The cursor never moves backward. Dropped
/// and completed records are left alone. With no such entry, the record is
/// completed if [`is_whole_run`]; otherwise the next episode isn't on disk yet
/// (`mal_episode_awareness` lets a later sync retry).
fn advance_local_cursor(
    config: &Config,
    state: &mut State,
    root: &str,
    name: &str,
    watched_episodes: u32,
    home: Option<&Path>,
) -> bool {
    let Some(record_index) = state
        .series
        .iter()
        .position(|record| record.root == root && record.name == name)
    else {
        return false;
    };
    if matches!(
        state.series[record_index].status,
        Status::Dropped | Status::Completed
    ) {
        return false;
    }

    if root == ani_cli::ROOT {
        return advance_ani_cli_cursor(&mut state.series[record_index], watched_episodes);
    }
    // The current file is already numbered above the watched count, so nothing
    // can move and the folder, maybe on a sleeping drive, isn't read.
    if state.series[record_index]
        .episode_number
        .is_some_and(|cursor| cursor > watched_episodes)
    {
        return false;
    }

    let expanded_root = expand_tilde(Path::new(root), home);
    let series_path = expanded_root.join(name);
    let excluded = exclude::excluded_paths_for_root(config, root, home);
    let Ok(ordered) =
        series::ordered_episodes_excluding(&series_path, &config.roots.video_extensions, &excluded)
    else {
        return false;
    };

    let current_path = expanded_root.join(&state.series[record_index].current_relative_path);
    let current_real = normalize(&current_path, home);
    let Some(current_index) = ordered
        .iter()
        .position(|path| normalize(path, home) == current_real)
    else {
        return false;
    };

    let identities = anitomy::episode_identity(&ordered);
    let next = identities
        .iter()
        .position(|identity| identity.episode_number > watched_episodes);
    let total = state
        .find_mal_link(root, name)
        .and_then(|link| link.total_episodes);
    let (next_index, finished) = match next {
        Some(index) if index > current_index => (index, false),
        None if total.is_some_and(|t| is_whole_run(&identities, watched_episodes, t)) => {
            (identities.len() - 1, true)
        }
        _ => return false,
    };

    let next_relative = ordered[next_index]
        .strip_prefix(&expanded_root)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| name.to_string());
    let record = &mut state.series[record_index];
    if finished {
        record.status = Status::Completed;
    }
    record.current_relative_path = next_relative;
    record.position_seconds = 0.0;
    record.episode_number = Some(identities[next_index].episode_number);
    record.season_number = identities[next_index].season;
    record.updated_at = now_unix();
    true
}

/// Whether `watched` covers MAL's `total` and the files are that same run: one
/// season, ending on episode `total` with none numbered above it.
fn is_whole_run(identities: &[anitomy::EpisodeIdentity], watched: u32, total: u32) -> bool {
    let Some(last) = identities.last() else {
        return false;
    };
    watched >= total
        && last.episode_number == total
        && identities
            .iter()
            .all(|i| i.episode_number <= total && i.season == last.season)
}

/// Advances the local cursor for every merged outcome and returns
/// `(root, name, watched)` for each cursor that moved.
///
/// `NoOp` and `RemoteStatus` are included so state left by an older release
/// (awareness raised, cursor not advanced) is repaired.
pub fn apply_synced_progress(
    config: &Config,
    state: &mut State,
    outcomes: &[SeriesOutcome],
    home: Option<&Path>,
) -> Vec<(String, String, u32)> {
    let mut advanced = Vec::new();
    for outcome in outcomes {
        let OutcomeKind::Merged { action, .. } = &outcome.kind else {
            continue;
        };
        let watched_episodes = match *action {
            MergeAction::Push(n) | MergeAction::Pull(n) => n,
            MergeAction::RemoteStatus(_) | MergeAction::NoOp => state
                .find(&outcome.root, &outcome.name)
                .map(local_effective_episode)
                .unwrap_or(0),
        };
        if advance_local_cursor(
            config,
            state,
            &outcome.root,
            &outcome.name,
            watched_episodes,
            home,
        ) {
            advanced.push((outcome.root.clone(), outcome.name.clone(), watched_episodes));
        }
    }
    advanced
}

/// Whether [`merge_and_maybe_update`] would change anything on either side.
fn has_changes(local: u32, remote: &AnimeStatus, local_finished: bool) -> bool {
    let agreed = local.max(remote.num_episodes_watched);
    decide_merge(local, remote.num_episodes_watched) != MergeAction::NoOp
        || desired_status(remote.status, agreed, remote.num_episodes, local_finished).is_some()
}

/// Decides the merge and sends one PATCH covering any episode push and status
/// change. `Pull` and `NoOp` send no episode count.
fn merge_and_maybe_update(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    mal_id: u32,
    local: u32,
    remote: &AnimeStatus,
    local_finished: bool,
    sync_date: &str,
) -> Result<(MergeAction, Option<MalListStatus>), SyncApiError> {
    let merge_action = decide_merge(local, remote.num_episodes_watched);
    let agreed = local.max(remote.num_episodes_watched);
    let status_update = desired_status(remote.status, agreed, remote.num_episodes, local_finished);
    let (start_date, finish_date) = transition_dates(remote.status, status_update, sync_date);
    let episode_update = match merge_action {
        MergeAction::Push(n) => Some(n),
        _ => None,
    };
    update_mal_entry(
        client,
        bearer_token,
        mal_id,
        episode_update,
        status_update,
        start_date,
        finish_date,
    )?;
    if merge_action == MergeAction::NoOp
        && let Some(status) = status_update
    {
        return Ok((MergeAction::RemoteStatus(status), status_update));
    }
    Ok((merge_action, status_update))
}

/// Records the agreed episode count in `mal_episode_awareness` for
/// `Push`/`Pull`, leaving `updated_at` alone. Other actions leave state
/// untouched. Cursor movement is [`advance_local_cursor`]'s job.
fn apply_merge_result(state: &mut State, root: &str, name: &str, action: MergeAction) {
    let new_awareness = match action {
        MergeAction::Push(n) | MergeAction::Pull(n) => n,
        MergeAction::RemoteStatus(_) | MergeAction::NoOp => return,
    };
    if let Some(record) = state.find_mut(root, name) {
        record.mal_episode_awareness = Some(new_awareness);
    }
}

// --- Manual link: `tsuzuki sync link <series> --mal-id <id>` ---

#[derive(Debug)]
pub enum ManualLinkError {
    /// The given ID doesn't appear on the user's own MAL list at all.
    NotOnList,
    Api(SyncApiError),
}

impl fmt::Display for ManualLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManualLinkError::NotOnList => write!(
                f,
                "that MAL id is not on your MyAnimeList list — add it on MAL first, or double-check the id"
            ),
            ManualLinkError::Api(e) => write!(f, "{e}"),
        }
    }
}

/// Saves MAL's episode count on the link; 0 (MAL doesn't know it yet, as for a
/// show that is still airing) clears it.
fn store_total(state: &mut State, root: &str, name: &str, num_episodes: u32) {
    if let Some(link) = state.find_mal_link_mut(root, name) {
        link.total_episodes = (num_episodes > 0).then_some(num_episodes);
    }
}

/// Links `name` to `mal_id` after checking the id is on the user's MAL list,
/// so a mistyped id is rejected here instead of failing later or patching an
/// unrelated anime.
pub fn manual_link(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    state: &mut State,
    root: &str,
    name: &str,
    mal_id: u32,
) -> Result<(), ManualLinkError> {
    let status = fetch_anime_status(client, bearer_token, mal_id).map_err(ManualLinkError::Api)?;
    if !status.on_list {
        return Err(ManualLinkError::NotOnList);
    }
    upsert_link(state, root, name, mal_id);
    store_total(state, root, name, status.num_episodes);
    Ok(())
}

fn upsert_link(state: &mut State, root: &str, name: &str, mal_id: u32) {
    if let Some(link) = state.find_mal_link_mut(root, name) {
        if link.mal_id != mal_id {
            link.mal_id = mal_id;
            link.total_episodes = None;
        }
    } else {
        state.mal_links.push(MalLink {
            root: root.to_string(),
            name: name.to_string(),
            mal_id,
            total_episodes: None,
        });
    }
}

// --- Bare `tsuzuki sync`: link-if-needed then merge, per tracked series ---

#[derive(Debug, Clone, PartialEq)]
pub enum OutcomeKind {
    /// Linked (just now, or already) and merged.
    Merged {
        mal_id: u32,
        action: MergeAction,
        /// The list status this run set on MAL.
        status: Option<MalListStatus>,
    },
    /// Not yet linked, and no exact title match was found. `suggestion` is set
    /// only when the best candidate cleared `fuzzy_match_threshold`.
    NoExactMatch { suggestion: Option<Candidate> },
    /// Not yet linked, and the user's MAL list is completely empty.
    EmptyList,
    /// A loose video whose MAL entry doesn't have exactly one episode, so the
    /// file can't be told to be the whole entry. Nothing was pushed.
    NotSingleEpisode,
    /// Something was to be synced, but the series is gone from disk. Nothing
    /// was written.
    Missing,
    /// Any failure for this series; the rest of the run continues.
    Failed(String),
    /// MAL could not be reached (the reason is URL-free). The run stops here,
    /// so later series have no outcome.
    Unreachable(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeriesOutcome {
    pub root: String,
    pub name: String,
    pub kind: OutcomeKind,
}

/// Outcome of `add_sync_exclusion`.
#[derive(Debug, PartialEq, Eq)]
pub enum SyncExclusionOutcome {
    Added,
    AlreadyExcluded,
}

/// Records that `series` (or, with `None`, the whole `root`) is kept out of
/// MAL sync. `root` is the stored form. Repeating is a no-op.
pub fn add_sync_exclusion(
    config: &mut Config,
    root: &str,
    series: Option<&str>,
) -> SyncExclusionOutcome {
    let entry = SyncExclusion {
        root: root.to_string(),
        series: series.map(str::to_string),
    };
    if config.sync_exclusions.contains(&entry) {
        return SyncExclusionOutcome::AlreadyExcluded;
    }
    config.sync_exclusions.push(entry);
    SyncExclusionOutcome::Added
}

/// True when `name` under `root` (stored form) is excluded directly or
/// through its whole root.
pub fn is_sync_excluded(config: &Config, root: &str, name: &str) -> bool {
    config
        .sync_exclusions
        .iter()
        .any(|e| e.root == root && e.series.as_deref().is_none_or(|s| s == name))
}

/// The MAL title of a loose video series: its file name without the video
/// extension. `None` for any other series (a root-level video is named with its
/// extension; a directory series is not).
fn loose_video_title<'a>(
    root: &str,
    name: &'a str,
    video_extensions: &[String],
) -> Option<&'a str> {
    if root == ani_cli::ROOT || !series::is_video_file(Path::new(name), video_extensions) {
        return None;
    }
    Path::new(name).file_stem().and_then(|s| s.to_str())
}

/// Whether `name` is a series under `root` right now. Follows a symlinked
/// series, which can wake the drive it points to. An ani-cli show has no files.
pub fn is_on_disk(config: &Config, root: &str, name: &str, home: Option<&Path>) -> bool {
    root == ani_cli::ROOT
        || is_series_under(config, &tracked_real_paths(config, home), root, name, home)
}

/// [`is_on_disk`] for a folder series, with the roots' real paths resolved.
fn is_series_under(
    config: &Config,
    real_roots: &[PathBuf],
    root: &str,
    name: &str,
    home: Option<&Path>,
) -> bool {
    is_series_dir(
        &expand_tilde(Path::new(root), home).join(name),
        real_roots,
        &config.roots.video_extensions,
    )
}

/// Records eligible for a MAL merge: not paused or dropped, not sync-excluded,
/// and either a folder series (root still tracked, directory or video file present) or an
/// ani-cli show while that source is on. Completed records are included so
/// they reach MAL.
/// A loose video is included only once finished.
///
/// A symlinked series with a MAL link is included unchecked, so its drive can
/// stay asleep; [`run_sync`] checks it before it writes anything.
pub fn eligible_targets(
    state: &State,
    config: &Config,
    home: Option<&Path>,
) -> Vec<(String, String)> {
    let real_roots = tracked_real_paths(config, home);
    state
        .series
        .iter()
        .filter(|record| {
            !matches!(record.status, Status::Paused | Status::Dropped)
                // A loose video only ever syncs once finished.
                && (record.status == Status::Completed
                    || loose_video_title(&record.root, &record.name, &config.roots.video_extensions)
                        .is_none())
                && !is_sync_excluded(config, &record.root, &record.name)
                && if record.root == ani_cli::ROOT {
                    config.ani_cli.enabled
                } else {
                    config.roots.paths.contains(&record.root)
                        && (state.find_mal_link(&record.root, &record.name).is_some()
                            && expand_tilde(Path::new(&record.root), home)
                                .join(&record.name)
                                .is_symlink()
                            || is_series_under(
                                config,
                                &real_roots,
                                &record.root,
                                &record.name,
                                home,
                            ))
                }
        })
        .map(|record| (record.root.clone(), record.name.clone()))
        .collect()
}

/// Links (if needed) and merges each `(root, name)` in `targets`; one series
/// failing doesn't abort the rest. `targets` should come from
/// [`eligible_targets`].
///
/// The bulk list is fetched at most once per run, if some target is unlinked or
/// there are at least `LIST_FETCH_MIN_TARGETS`. A linked series it shows to be
/// up to date needs no call of its own; any other is read again right before it
/// is merged, unless `client` sends no updates. If MAL rejects the list, every
/// unlinked series fails with its error and linked ones are looked up one by one.
///
/// `on_disk` is asked about an already linked series only once MAL's answer
/// shows there is something to sync.
#[allow(clippy::too_many_arguments)]
pub fn run_sync(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    state: &mut State,
    targets: &[(String, String)],
    on_disk: &dyn Fn(&str, &str) -> bool,
    delay: Duration,
    fuzzy_match_threshold: f64,
    video_extensions: &[String],
) -> Vec<SeriesOutcome> {
    let sync_date = Local::now().format("%Y-%m-%d").to_string();
    run_sync_on_date(
        client,
        bearer_token,
        state,
        targets,
        on_disk,
        delay,
        fuzzy_match_threshold,
        video_extensions,
        &sync_date,
    )
}

/// The outcome for a series whose MAL call failed with `e`.
fn failure_outcome(root: &str, name: &str, e: &SyncApiError) -> SeriesOutcome {
    let kind = match e {
        SyncApiError::Transport(reason) => OutcomeKind::Unreachable(reason.clone()),
        _ => OutcomeKind::Failed(e.to_string()),
    };
    SeriesOutcome {
        root: root.to_string(),
        name: name.to_string(),
        kind,
    }
}

/// [`run_sync`] with the date injected for tests.
#[allow(clippy::too_many_arguments)]
fn run_sync_on_date(
    client: &dyn MalHttpClient,
    bearer_token: &str,
    state: &mut State,
    targets: &[(String, String)],
    on_disk: &dyn Fn(&str, &str) -> bool,
    delay: Duration,
    fuzzy_match_threshold: f64,
    video_extensions: &[String],
    sync_date: &str,
) -> Vec<SeriesOutcome> {
    if targets.is_empty() {
        return Vec::new();
    }

    let mut last_start = None;
    let needs_list = targets.len() >= LIST_FETCH_MIN_TARGETS
        || targets
            .iter()
            .any(|(root, name)| state.find_mal_link(root, name).is_none());
    let list: Option<Result<Vec<AnimeListEntry>, SyncApiError>> = if needs_list {
        Some(fetch_anime_list(
            client,
            bearer_token,
            &mut last_start,
            delay,
        ))
    } else {
        None
    };

    if let Some(Err(e @ SyncApiError::Transport(_))) = &list {
        let (root, name) = &targets[0];
        return vec![failure_outcome(root, name, e)];
    }

    let mut outcomes = Vec::with_capacity(targets.len());

    for (root, name) in targets {
        // A loose video that reaches here is finished, and finishing it is the
        // one episode it can account for.
        let loose_title = loose_video_title(root, name, video_extensions);
        let title = loose_title.unwrap_or(name);
        let local = if loose_title.is_some() {
            1
        } else {
            state
                .find(root, name)
                .map(local_effective_episode)
                .unwrap_or(0)
        };
        let local_finished = state
            .find(root, name)
            .is_some_and(|record| record.status == Status::Completed);

        let mal_id = match state.find_mal_link(root, name).map(|l| l.mal_id) {
            Some(id) => id,
            None => match &list {
                Some(Ok(entries)) => {
                    if entries.is_empty() {
                        outcomes.push(SeriesOutcome {
                            root: root.clone(),
                            name: name.clone(),
                            kind: OutcomeKind::EmptyList,
                        });
                        continue;
                    }
                    match find_exact_match(title, entries) {
                        Some(entry) if loose_title.is_some() && entry.num_episodes != 1 => {
                            outcomes.push(SeriesOutcome {
                                root: root.clone(),
                                name: name.clone(),
                                kind: OutcomeKind::NotSingleEpisode,
                            });
                            continue;
                        }
                        Some(entry) => {
                            let id = entry.id;
                            upsert_link(state, root, name, id);
                            store_total(state, root, name, entry.num_episodes);
                            // The list entry already carries the watched
                            // count; no extra GET.
                            let remote = AnimeStatus::from(entry);
                            if client.sends_updates() && has_changes(local, &remote, local_finished)
                            {
                                throttle(&mut last_start, delay);
                            }
                            match merge_and_maybe_update(
                                client,
                                bearer_token,
                                id,
                                local,
                                &remote,
                                local_finished,
                                sync_date,
                            ) {
                                Ok((action, status)) => {
                                    apply_merge_result(state, root, name, action);
                                    outcomes.push(SeriesOutcome {
                                        root: root.clone(),
                                        name: name.clone(),
                                        kind: OutcomeKind::Merged {
                                            mal_id: id,
                                            action,
                                            status,
                                        },
                                    });
                                }
                                Err(e) => {
                                    let outcome = failure_outcome(root, name, &e);
                                    let unreachable =
                                        matches!(outcome.kind, OutcomeKind::Unreachable(_));
                                    outcomes.push(outcome);
                                    if unreachable {
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        None => {
                            outcomes.push(SeriesOutcome {
                                root: root.clone(),
                                name: name.clone(),
                                kind: OutcomeKind::NoExactMatch {
                                    suggestion: best_candidate(
                                        title,
                                        entries,
                                        fuzzy_match_threshold,
                                    ),
                                },
                            });
                            continue;
                        }
                    }
                }
                Some(Err(e)) => {
                    outcomes.push(failure_outcome(root, name, e));
                    continue;
                }
                None => unreachable!(
                    "needs_list is true whenever any target is unlinked, so `list` is Some here"
                ),
            },
        };

        // Already linked: the list is enough when it leaves nothing to write.
        // Otherwise read MAL's current progress for this one anime.
        let is_not_single =
            |status: &AnimeStatus| loose_title.is_some() && status.num_episodes != 1;
        let listed = match &list {
            Some(Ok(entries)) => entries.iter().find(|entry| entry.id == mal_id),
            _ => None,
        }
        .map(AnimeStatus::from)
        .filter(|status| {
            !client.sends_updates()
                || is_not_single(status)
                || !has_changes(local, status, local_finished)
        });
        let current = match listed {
            Some(status) => Ok(status),
            None => {
                throttle(&mut last_start, delay);
                fetch_anime_status(client, bearer_token, mal_id)
            }
        };
        let result = current.and_then(|status| {
            let not_single = is_not_single(&status);
            if !not_single && has_changes(local, &status, local_finished) && !on_disk(root, name) {
                return Ok(Err(OutcomeKind::Missing));
            }
            store_total(state, root, name, status.num_episodes);
            if not_single {
                return Ok(Err(OutcomeKind::NotSingleEpisode));
            }
            merge_and_maybe_update(
                client,
                bearer_token,
                mal_id,
                local,
                &status,
                local_finished,
                sync_date,
            )
            .map(Ok)
        });
        match result {
            Ok(Err(kind)) => outcomes.push(SeriesOutcome {
                root: root.clone(),
                name: name.clone(),
                kind,
            }),
            Ok(Ok((action, status))) => {
                apply_merge_result(state, root, name, action);
                outcomes.push(SeriesOutcome {
                    root: root.clone(),
                    name: name.clone(),
                    kind: OutcomeKind::Merged {
                        mal_id,
                        action,
                        status,
                    },
                });
            }
            Err(e) => {
                let outcome = failure_outcome(root, name, &e);
                let unreachable = matches!(outcome.kind, OutcomeKind::Unreachable(_));
                outcomes.push(outcome);
                if unreachable {
                    break;
                }
            }
        }
    }

    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mal::HttpError;
    use crate::testutil::tempdir;
    use std::cell::RefCell;
    use std::fs;

    const THRESHOLD: f64 = 0.8;

    fn video_exts() -> Vec<String> {
        Config::default().roots.video_extensions
    }
    const DATE: &str = "2026-09-23";
    const ANIME: &str = "~/Anime";

    // --- Fakeable HTTP client for this module's own tests ---

    /// Queue-based fake: each `push_*_response` queues one response for the
    /// next matching call. Records every call so tests can assert call counts
    /// and PATCH bodies.
    struct FakeClient {
        get_responses: RefCell<Vec<(u16, String)>>,
        get_calls: RefCell<Vec<String>>,
        patch_calls: RefCell<Vec<(String, String)>>,
        patch_status: std::cell::Cell<u16>,
        /// When set, a GET with no queued response fails like a dropped connection.
        offline_when_empty: std::cell::Cell<bool>,
    }

    impl FakeClient {
        fn new() -> Self {
            FakeClient {
                get_responses: RefCell::new(Vec::new()),
                get_calls: RefCell::new(Vec::new()),
                patch_calls: RefCell::new(Vec::new()),
                patch_status: std::cell::Cell::new(200),
                offline_when_empty: std::cell::Cell::new(false),
            }
        }

        fn push_list_response(&self, status: u16, body: &str) {
            self.get_responses
                .borrow_mut()
                .push((status, body.to_string()));
        }

        fn push_status_response(&self, status: u16, body: &str) {
            self.get_responses
                .borrow_mut()
                .push((status, body.to_string()));
        }
    }

    impl MalHttpClient for FakeClient {
        fn post_form(
            &self,
            _url: &str,
            _params: &[(&str, &str)],
        ) -> Result<HttpResponse, HttpError> {
            unimplemented!("sync.rs never calls post_form — that's mal.rs's OAuth token endpoint")
        }

        fn get(
            &self,
            url: &str,
            _bearer_token: &str,
            _query: &[(&str, &str)],
        ) -> Result<HttpResponse, HttpError> {
            self.get_calls.borrow_mut().push(url.to_string());
            let mut responses = self.get_responses.borrow_mut();
            if responses.is_empty() && self.offline_when_empty.get() {
                return Err(HttpError(
                    "no internet connection (DNS lookup failed)".into(),
                ));
            }
            if responses.is_empty() {
                panic!("FakeClient: no queued response for get({url})");
            }
            let (status, body) = responses.remove(0);
            Ok(HttpResponse {
                status,
                body,
                final_url: url.to_string(),
            })
        }

        fn patch_form(
            &self,
            url: &str,
            _bearer_token: &str,
            params: &[(&str, &str)],
        ) -> Result<HttpResponse, HttpError> {
            let body = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            self.patch_calls.borrow_mut().push((url.to_string(), body));
            Ok(HttpResponse {
                status: self.patch_status.get(),
                body: "{}".to_string(),
                final_url: url.to_string(),
            })
        }
    }

    // --- fixtures ---

    fn base_record() -> SeriesRecord {
        SeriesRecord {
            root: ANIME.to_string(),
            name: "One Piece".to_string(),
            status: Status::InProgress,
            current_relative_path: "One Piece/ep09.mkv".to_string(),
            position_seconds: 100.0,
            episode_number: Some(9),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    fn record_with(status: Status, cursor: u32, position_seconds: f64) -> SeriesRecord {
        SeriesRecord {
            status,
            episode_number: Some(cursor),
            position_seconds,
            ..base_record()
        }
    }

    /// An in-progress `One Piece` record at `cursor` with the given awareness.
    fn rec(status: Status, cursor: u32, awareness: Option<u32>) -> SeriesRecord {
        SeriesRecord {
            mal_episode_awareness: awareness,
            ..record_with(status, cursor, 100.0)
        }
    }

    /// Every `Status`, with a wildcard-free `match` so a new variant fails to
    /// compile until it is added here and given an expectation below.
    fn all_statuses() -> [Status; 4] {
        fn guard(status: Status) {
            match status {
                Status::InProgress | Status::Paused | Status::Dropped | Status::Completed => {}
            }
        }
        let all = [
            Status::InProgress,
            Status::Paused,
            Status::Dropped,
            Status::Completed,
        ];
        all.into_iter().for_each(guard);
        all
    }

    const IRRELEVANT_POSITIONS: [f64; 4] = [0.0, 1.0, 120.0, 1380.0];
    const CURSORS: [u32; 3] = [1, 5, 12];

    fn link(name: &str, mal_id: u32, total_episodes: Option<u32>) -> MalLink {
        MalLink {
            root: ANIME.to_string(),
            name: name.to_string(),
            mal_id,
            total_episodes,
        }
    }

    fn state_of(series: Vec<SeriesRecord>, mal_links: Vec<MalLink>) -> State {
        State { series, mal_links }
    }

    fn linked_state(record: SeriesRecord) -> State {
        state_of(vec![record], vec![link("One Piece", 42, None)])
    }

    fn target(name: &str) -> (String, String) {
        (ANIME.to_string(), name.to_string())
    }

    /// Shows A, B and C, each linked (ids 1 to 3) with cursor 9.
    fn three_linked() -> State {
        let names = ["Show A", "Show B", "Show C"];
        state_of(
            names
                .map(|name| SeriesRecord {
                    name: name.to_string(),
                    ..base_record()
                })
                .to_vec(),
            names
                .iter()
                .zip(1..)
                .map(|(n, id)| link(n, id, None))
                .collect(),
        )
    }

    /// `GET /anime/{id}` as MAL returns it.
    fn status_json(id: u32, status: &str, watched: u32, total: Option<u32>) -> String {
        let total = total.map_or(String::new(), |t| format!(r#","num_episodes":{t}"#));
        format!(
            r#"{{"id":{id},"title":"T"{total},"my_list_status":{{"status":"{status}","num_episodes_watched":{watched}}}}}"#
        )
    }

    /// The one-entry `GET /users/@me/animelist` page.
    fn list_json(title: &str, id: u32, watched: u32, total: u32) -> String {
        format!(
            r#"{{"data":[{{"node":{{"id":{id},"title":"{title}","num_episodes":{total},"alternative_titles":{{"en":"","ja":"","synonyms":[]}}}},"list_status":{{"status":"watching","num_episodes_watched":{watched}}}}}]}}"#
        )
    }

    fn run_all(
        client: &FakeClient,
        state: &mut State,
        targets: &[(String, String)],
    ) -> Vec<SeriesOutcome> {
        run_sync_on_date(
            client,
            "token",
            state,
            targets,
            &|_, _| true,
            Duration::ZERO,
            THRESHOLD,
            &video_exts(),
            DATE,
        )
    }

    fn run_one_linked(client: &FakeClient, state: &mut State) -> Vec<SeriesOutcome> {
        run_all(client, state, &[target("One Piece")])
    }

    fn merged(mal_id: u32, action: MergeAction) -> OutcomeKind {
        OutcomeKind::Merged {
            mal_id,
            action,
            status: None,
        }
    }

    fn moved(mal_id: u32, action: MergeAction, status: MalListStatus) -> OutcomeKind {
        OutcomeKind::Merged {
            mal_id,
            action,
            status: Some(status),
        }
    }

    fn patch(mal_id: u32, body: &str) -> (String, String) {
        (
            format!("{API_BASE}/anime/{mal_id}/my_list_status"),
            body.to_string(),
        )
    }

    fn pushed_count(body: &str) -> Option<u32> {
        let rest = body.strip_prefix("num_watched_episodes=")?;
        rest.split('&').next()?.parse().ok()
    }

    // --- titles ---

    fn entry(id: u32, main: &str, en: &str, ja: &str, synonyms: &[&str]) -> AnimeListEntry {
        AnimeListEntry {
            id,
            titles: AnimeTitles {
                main: main.to_string(),
                en: en.to_string(),
                ja: ja.to_string(),
                synonyms: synonyms.iter().map(|s| s.to_string()).collect(),
            },
            num_episodes_watched: 0,
            num_episodes: 0,
            status: MalListStatus::Unknown,
        }
    }

    #[test]
    fn normalize_title_strips_brackets_case_and_whitespace_and_survives_stray_brackets() {
        let cases = [
            ("One Piece", "one piece"),
            ("  One   Piece  ", "one piece"),
            ("ONE PIECE", "one piece"),
            ("One Piece (1999)", "one piece"),
            ("[SubsPlease] One Piece", "one piece"),
            ("One Piece {TV}", "one piece"),
            ("One (nested (deep) stuff) Piece", "one piece"),
            ("One Piece)", "one piece"),
            ("(One Piece", ""),
        ];
        for (raw, expected) in cases {
            assert_eq!(normalize_title(raw), expected, "{raw}");
        }
    }

    #[test]
    fn find_exact_match_matches_any_title_form_and_never_guesses() {
        let entries = [
            entry(1, "One Piece", "", "ワンピース", &[]),
            entry(2, "Shingeki no Kyojin", "Attack on Titan", "", &[]),
            entry(3, "Cowboy Bebop", "", "", &["Kaubōi Bibappu"]),
        ];
        let cases: [(&str, Option<u32>); 8] = [
            ("  ONE piece ", Some(1)),
            ("[Erai-raws] One Piece (2023)", Some(1)),
            ("ワンピース", Some(1)),
            ("Attack on Titan", Some(2)),
            ("Kaubōi Bibappu", Some(3)),
            ("One Piece: Special", None),
            ("Two Piece", None),
            ("", None),
        ];
        for (local, expected) in cases {
            assert_eq!(
                find_exact_match(local, &entries).map(|e| e.id),
                expected,
                "{local}"
            );
        }
    }

    #[test]
    fn candidates_rank_by_similarity_and_only_clear_the_threshold_inclusively() {
        assert_eq!(title_similarity("One Piece", "one piece"), 1.0);

        let entries = vec![
            entry(1, "One Piece", "", "", &[]),
            entry(2, "One Punch Man", "", "", &[]),
            entry(3, "Totally Unrelated Show", "", "", &[]),
        ];
        let ranked = rank_candidates("One Piece:", &entries, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].mal_id, 1);
        assert!(ranked[0].similarity > ranked[1].similarity);

        // 1 edit in 5 chars is exactly 0.8: it passes a threshold of 0.8.
        assert_eq!(title_similarity("abcd", "abcde"), 0.8);
        let cases: [(&str, &str, bool); 3] = [
            ("Totally Unrelated Show", "One Piece", false),
            ("One Piece!", "One Piece", true),
            ("abcde", "abcd", true),
        ];
        for (title, local, suggested) in cases {
            let best = best_candidate(local, &[entry(1, title, "", "", &[])], 0.8);
            assert_eq!(best.is_some(), suggested, "{title}");
        }
    }

    // --- merge decisions ---

    #[test]
    fn decide_merge_pushes_the_higher_side_and_ignores_a_tie() {
        let cases = [
            (10, 5, MergeAction::Push(10)),
            (1, 0, MergeAction::Push(1)),
            (5, 10, MergeAction::Pull(10)),
            (0, 1, MergeAction::Pull(1)),
            (0, 0, MergeAction::NoOp),
            (42, 42, MergeAction::NoOp),
            (u32::MAX, u32::MAX - 1, MergeAction::Push(u32::MAX)),
            (u32::MAX - 1, u32::MAX, MergeAction::Pull(u32::MAX)),
            (u32::MAX, u32::MAX, MergeAction::NoOp),
        ];
        for (local, mal, expected) in cases {
            assert_eq!(decide_merge(local, mal), expected, "{local} vs {mal}");
        }
    }

    #[test]
    fn mal_status_moves_forward_only_and_stamps_the_dates_it_crosses() {
        use MalListStatus::{Completed, Dropped, OnHold, PlanToWatch, Unknown, Watching};
        // (current, watched, total, confirmed finale) -> desired
        let cases = [
            (PlanToWatch, 1, 12, false, Some(Watching)),
            (PlanToWatch, 3, 12, false, Some(Watching)),
            (PlanToWatch, 0, 12, false, None),
            (Watching, 11, 12, false, None),
            (Watching, 12, 12, false, Some(Completed)),
            (Watching, 13, 12, false, Some(Completed)),
            (PlanToWatch, 12, 12, false, Some(Completed)),
            // The finale signal works when MAL's total is unknown.
            (Watching, 3, 0, true, Some(Completed)),
            (Watching, 3, 12, false, None),
            (OnHold, 12, 12, true, None),
            (Dropped, 12, 12, true, None),
            (Completed, 12, 12, true, None),
            (Unknown, 12, 12, true, None),
            (OnHold, 3, 12, false, None),
            (Dropped, 3, 12, false, None),
        ];
        for (current, watched, total, finale, expected) in cases {
            assert_eq!(
                desired_status(current, watched, total, finale),
                expected,
                "{current:?} {watched}/{total} finale={finale}"
            );
        }

        let dates = [
            (PlanToWatch, Some(Watching), (Some(DATE), None)),
            (Watching, Some(Completed), (None, Some(DATE))),
            (PlanToWatch, Some(Completed), (Some(DATE), Some(DATE))),
            (Watching, None, (None, None)),
        ];
        for (from, to, expected) in dates {
            assert_eq!(
                transition_dates(from, to, DATE),
                expected,
                "{from:?} -> {to:?}"
            );
        }
    }

    // --- what counts as locally watched ---

    #[test]
    fn local_effective_episode_follows_status_cursor_and_mal_awareness() {
        // Position never matters; only a completed finale counts its own cursor.
        for status in all_statuses() {
            for cursor in CURSORS {
                let expected = match status {
                    Status::Completed => cursor,
                    Status::InProgress | Status::Paused | Status::Dropped => cursor - 1,
                };
                for position in IRRELEVANT_POSITIONS {
                    assert_eq!(
                        local_effective_episode(&record_with(status, cursor, position)),
                        expected,
                        "{status:?} cursor {cursor} position {position}"
                    );
                }
            }
        }
        // A prior MAL pull is never forgotten, even rewatching from episode 1.
        let cases = [
            (rec(Status::InProgress, 9, None), 8),
            (rec(Status::InProgress, 9, Some(20)), 20),
            (rec(Status::InProgress, 15, Some(20)), 20),
            (rec(Status::InProgress, 1, Some(12)), 12),
            (rec(Status::Paused, 9, None), 8),
            (rec(Status::Completed, 9, None), 9),
        ];
        for (record, expected) in cases {
            assert_eq!(local_effective_episode(&record), expected, "{record:?}");
        }
    }

    #[test]
    fn a_stale_local_read_below_awareness_never_lowers_what_is_pushed() {
        let effective = local_effective_episode(&rec(Status::InProgress, 15, Some(20)));
        assert_eq!(decide_merge(effective, 18), MergeAction::Push(20));
        assert_eq!(decide_merge(effective, 20), MergeAction::NoOp);
        assert_eq!(decide_merge(effective, 25), MergeAction::Pull(25));
    }

    // --- run_sync against a linked series ---

    #[test]
    #[allow(clippy::type_complexity)]
    fn a_linked_series_merges_by_progress_awareness_and_status() {
        // (label, record, MAL (status, watched, total), action, PATCH body, awareness after)
        let cases: Vec<(
            &str,
            SeriesRecord,
            (&str, u32, Option<u32>),
            MergeAction,
            Option<&str>,
            Option<u32>,
        )> = vec![
            (
                "MAL ahead pulls and never writes",
                rec(Status::InProgress, 15, None),
                ("watching", 18, None),
                MergeAction::Pull(18),
                None,
                Some(18),
            ),
            (
                "a planned title with progress becomes watching in the same patch",
                rec(Status::InProgress, 9, None),
                ("plan_to_watch", 0, Some(12)),
                MergeAction::Push(8),
                Some("num_watched_episodes=8&status=watching&start_date=2026-09-23"),
                Some(8),
            ),
            (
                "a status-only change is a real remote change",
                rec(Status::InProgress, 9, None),
                ("plan_to_watch", 8, Some(12)),
                MergeAction::RemoteStatus(MalListStatus::Watching),
                Some("status=watching&start_date=2026-09-23"),
                None,
            ),
            (
                "reaching MAL's total completes a watching entry",
                rec(Status::InProgress, 13, None),
                ("watching", 11, Some(12)),
                MergeAction::Push(12),
                Some("num_watched_episodes=12&status=completed&finish_date=2026-09-23"),
                Some(12),
            ),
            (
                "completing a planned entry sets both dates",
                rec(Status::InProgress, 13, None),
                ("plan_to_watch", 0, Some(12)),
                MergeAction::Push(12),
                Some(
                    "num_watched_episodes=12&status=completed&start_date=2026-09-23&finish_date=2026-09-23",
                ),
                Some(12),
            ),
            (
                "a stale cursor below awareness pushes the awareness",
                rec(Status::InProgress, 15, Some(20)),
                ("watching", 18, None),
                MergeAction::Push(20),
                Some("num_watched_episodes=20"),
                Some(20),
            ),
            (
                "a completed finale pushes the cursor and completes the entry",
                rec(Status::Completed, 12, None),
                ("watching", 5, None),
                MergeAction::Push(12),
                Some("num_watched_episodes=12&status=completed&finish_date=2026-09-23"),
                Some(12),
            ),
            (
                "dropped mid episode 1 never completes or pushes",
                rec(Status::Dropped, 1, None),
                ("plan_to_watch", 0, Some(12)),
                MergeAction::NoOp,
                None,
                None,
            ),
            (
                "an equal count touches nothing",
                rec(Status::InProgress, 10, Some(3)),
                ("watching", 9, None),
                MergeAction::NoOp,
                None,
                Some(3),
            ),
        ];
        for (label, record, (mal_status, watched, total), action, body, awareness) in cases {
            let client = FakeClient::new();
            client.push_status_response(200, &status_json(42, mal_status, watched, total));
            let before = record.clone();
            let mut state = linked_state(record);

            let outcomes = run_one_linked(&client, &mut state);

            let set = |status: &str| body.is_some_and(|b| b.contains(&format!("status={status}")));
            let expected = if set("watching") {
                moved(42, action, MalListStatus::Watching)
            } else if set("completed") {
                moved(42, action, MalListStatus::Completed)
            } else {
                merged(42, action)
            };
            assert_eq!(outcomes[0].kind, expected, "{label}");
            let expected_patches: Vec<_> = body.map(|b| patch(42, b)).into_iter().collect();
            assert_eq!(*client.patch_calls.borrow(), expected_patches, "{label}");
            assert_eq!(state.series[0].mal_episode_awareness, awareness, "{label}");
            if action == MergeAction::NoOp {
                assert_eq!(
                    state.series[0], before,
                    "{label}: a no-op leaves the record as it was"
                );
            }
        }
    }

    #[test]
    fn a_linked_series_is_looked_up_on_disk_only_when_something_would_change() {
        // Cursor 9 means 8 watched. (MAL status, watched, action, status set, PATCH body)
        let cases = [
            // Bug: every sync woke the drive of a symlinked series.
            ("watching", 8, MergeAction::NoOp, None, None),
            (
                "watching",
                5,
                MergeAction::Push(8),
                None,
                Some("num_watched_episodes=8"),
            ),
            ("watching", 10, MergeAction::Pull(10), None, None),
            (
                "plan_to_watch",
                8,
                MergeAction::RemoteStatus(MalListStatus::Watching),
                Some(MalListStatus::Watching),
                Some("status=watching&start_date=2026-09-23"),
            ),
        ];
        for (mal_status, watched, action, status, body) in cases {
            for present in [true, false] {
                let label = format!("{mal_status} {watched}, present: {present}");
                let client = FakeClient::new();
                client.push_status_response(200, &status_json(42, mal_status, watched, Some(12)));
                let mut state = linked_state(rec(Status::InProgress, 9, None));
                let before = state.clone();
                let asked = RefCell::new(Vec::new());

                let outcomes = run_sync_on_date(
                    &client,
                    "token",
                    &mut state,
                    &[target("One Piece")],
                    &|root, name| {
                        asked
                            .borrow_mut()
                            .push((root.to_string(), name.to_string()));
                        present
                    },
                    Duration::ZERO,
                    THRESHOLD,
                    &video_exts(),
                    DATE,
                );

                let changes = action != MergeAction::NoOp;
                let missing = changes && !present;
                let expected = if missing {
                    OutcomeKind::Missing
                } else {
                    OutcomeKind::Merged {
                        mal_id: 42,
                        action,
                        status,
                    }
                };
                assert_eq!(outcomes.len(), 1, "{label}");
                assert_eq!(outcomes[0].kind, expected, "{label}");
                let lookups = if changes {
                    vec![target("One Piece")]
                } else {
                    vec![]
                };
                assert_eq!(*asked.borrow(), lookups, "{label}");
                let patches: Vec<_> = body
                    .filter(|_| !missing)
                    .map(|b| patch(42, b))
                    .into_iter()
                    .collect();
                assert_eq!(*client.patch_calls.borrow(), patches, "{label}");
                if missing {
                    assert_eq!(state, before, "{label}");
                }
            }
        }
    }

    #[test]
    fn only_a_completed_record_ever_completes_or_reaches_its_cursor_on_mal() {
        let mal_states = [
            status_json(42, "plan_to_watch", 0, Some(12)),
            status_json(42, "watching", 5, Some(12)),
        ];
        for status in all_statuses() {
            for cursor in CURSORS {
                for position in IRRELEVANT_POSITIONS {
                    for mal in &mal_states {
                        let client = FakeClient::new();
                        client.push_status_response(200, mal);
                        let mut state = linked_state(record_with(status, cursor, position));
                        run_one_linked(&client, &mut state);
                        for (_, body) in client.patch_calls.borrow().iter() {
                            let context =
                                format!("{status:?} cursor {cursor} pos {position}: {body}");
                            if status != Status::Completed {
                                assert!(!body.contains("status=completed"), "{context}");
                                assert!(pushed_count(body).unwrap_or(0) < cursor, "{context}");
                            }
                        }
                    }
                }
            }
        }
        // Control: a completed record does complete, at every position.
        for position in IRRELEVANT_POSITIONS {
            let client = FakeClient::new();
            client.push_status_response(200, &mal_states[1]);
            let mut state = linked_state(record_with(Status::Completed, 12, position));
            run_one_linked(&client, &mut state);
            assert_eq!(
                *client.patch_calls.borrow(),
                vec![patch(
                    42,
                    "num_watched_episodes=12&status=completed&finish_date=2026-09-23"
                )],
                "position {position}"
            );
        }
    }

    #[test]
    fn a_rejected_patch_leaves_awareness_unset_and_a_retry_pushes_the_same_number() {
        let client = FakeClient::new();
        client.push_status_response(200, &status_json(42, "watching", 18, None));
        client.patch_status.set(500);
        let record = rec(Status::InProgress, 21, None);
        let mut state = linked_state(record.clone());

        let outcomes = run_one_linked(&client, &mut state);
        assert_eq!(
            outcomes[0].kind,
            OutcomeKind::Failed("MyAnimeList rejected the request: HTTP 500: {}".to_string())
        );
        assert_eq!(state.series[0], record);

        client.push_status_response(200, &status_json(42, "watching", 18, None));
        client.patch_status.set(200);
        let outcomes = run_one_linked(&client, &mut state);
        assert_eq!(outcomes[0].kind, merged(42, MergeAction::Push(20)));
        assert_eq!(
            *client.patch_calls.borrow(),
            vec![patch(42, "num_watched_episodes=20"); 2]
        );
        assert_eq!(state.series[0].mal_episode_awareness, Some(20));
    }

    #[test]
    fn apply_merge_result_push_records_awareness_without_touching_updated_at() {
        // `updated_at` is the reconcile cutoff and the idle-pause clock.
        for status in all_statuses() {
            let mut record = rec(status, 9, None);
            record.updated_at = 5;
            let mut expected = record.clone();
            expected.mal_episode_awareness = Some(12);
            let mut state = state_of(vec![record], Vec::new());

            apply_merge_result(&mut state, ANIME, "One Piece", MergeAction::Push(12));

            assert_eq!(state.series[0], expected, "{status:?}");
        }
    }

    // --- linking ---

    #[test]
    fn auto_link_needs_an_exact_title_and_never_acts_on_a_suggestion() {
        let cases = [
            (r#"{"data":[]}"#.to_string(), "empty list"),
            // Scores ~0.53, under the threshold: no suggestion.
            (list_json("One Piece Special", 5, 0, 0), "no suggestion"),
            // Scores 0.9: suggested, but never linked.
            (list_json("One Piece!", 5, 0, 0), "suggest 5 One Piece!"),
        ];
        for (body, expected) in cases {
            let client = FakeClient::new();
            client.push_list_response(200, &body);
            let mut state = state_of(vec![base_record()], Vec::new());

            let outcomes = run_sync(
                &client,
                "token",
                &mut state,
                &[target("One Piece")],
                &|_, _| true,
                Duration::ZERO,
                THRESHOLD,
                &video_exts(),
            );

            let label = match &outcomes[0].kind {
                OutcomeKind::EmptyList => "empty list".to_string(),
                OutcomeKind::NoExactMatch { suggestion: None } => "no suggestion".to_string(),
                OutcomeKind::NoExactMatch {
                    suggestion: Some(s),
                } => {
                    format!("suggest {} {}", s.mal_id, s.title)
                }
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!((outcomes.len(), label.as_str()), (1, expected));
            assert_eq!(state.mal_links, Vec::new(), "{expected}");
        }
    }

    #[test]
    fn an_exact_title_links_and_merges_from_the_same_list_fetch() {
        let client = FakeClient::new();
        client.push_list_response(200, &list_json("One Piece", 7, 3, 12));
        let mut state = state_of(vec![base_record()], Vec::new());

        let outcomes = run_sync(
            &client,
            "token",
            &mut state,
            &[target("One Piece")],
            &|_, _| true,
            Duration::ZERO,
            THRESHOLD,
            &video_exts(),
        );

        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].kind, merged(7, MergeAction::Push(8)));
        assert_eq!(state.mal_links, vec![link("One Piece", 7, Some(12))]);
        // The list fetch only: no per-anime GET for a series linked this run.
        assert_eq!(client.get_calls.borrow().len(), 1);
        assert_eq!(client.patch_calls.borrow().len(), 1);
    }

    #[test]
    fn the_total_follows_what_mal_reports_on_link_relink_and_every_sync() {
        // Auto-link: saved, and 0 is stored as unknown.
        for (reported, expected) in [(12, Some(12)), (0, None)] {
            let client = FakeClient::new();
            client.push_list_response(200, &list_json("One Piece", 7, 3, reported));
            let mut state = state_of(vec![base_record()], Vec::new());
            run_sync(
                &client,
                "token",
                &mut state,
                &[target("One Piece")],
                &|_, _| true,
                Duration::ZERO,
                THRESHOLD,
                &video_exts(),
            );
            assert_eq!(
                state.mal_links,
                vec![link("One Piece", 7, expected)],
                "linked at {reported}"
            );
        }
        // An already-linked series refreshes its total.
        for (previous, reported, expected) in [(None, 24, Some(24)), (Some(12), 0, None)] {
            let client = FakeClient::new();
            client.push_status_response(200, &status_json(42, "watching", 3, Some(reported)));
            let mut state = state_of(vec![base_record()], vec![link("One Piece", 42, previous)]);
            run_sync(
                &client,
                "token",
                &mut state,
                &[target("One Piece")],
                &|_, _| true,
                Duration::ZERO,
                THRESHOLD,
                &video_exts(),
            );
            assert_eq!(
                state.mal_links,
                vec![link("One Piece", 42, expected)],
                "{previous:?} -> {reported}"
            );
        }
    }

    #[test]
    fn manual_link_persists_only_ids_on_the_users_list_and_replaces_in_place() {
        let on_list = |id: u32, total: Option<u32>| status_json(id, "watching", 3, total);

        let client = FakeClient::new();
        client.push_status_response(200, &on_list(100, Some(12)));
        let mut state = State::default();
        manual_link(&client, "token", &mut state, ANIME, "Monster", 100).unwrap();
        assert_eq!(state.mal_links, vec![link("Monster", 100, Some(12))]);

        // Relinking replaces the old total, even when MAL reports none.
        for (response, expected) in [
            (on_list(200, Some(24)), Some(24)),
            (on_list(200, None), None),
        ] {
            let client = FakeClient::new();
            client.push_status_response(200, &response);
            let mut state = state_of(Vec::new(), vec![link("Monster", 100, Some(12))]);
            manual_link(&client, "token", &mut state, ANIME, "Monster", 200).unwrap();
            assert_eq!(state.mal_links, vec![link("Monster", 200, expected)]);
        }

        // An id with no list entry is rejected and never persisted.
        let client = FakeClient::new();
        client.push_status_response(200, r#"{"id":999,"title":"Some Anime"}"#);
        let mut state = State::default();
        let result = manual_link(&client, "token", &mut state, ANIME, "Monster", 999);
        assert!(matches!(result, Err(ManualLinkError::NotOnList)));
        assert_eq!(state.mal_links, Vec::new());
    }

    // --- how many requests a run makes ---

    #[test]
    fn remaining_wait_is_only_what_is_left_of_the_delay() {
        let ms = Duration::from_millis;
        for (since, expected) in [(0, 300), (299, 1), (300, 0), (301, 0)] {
            assert_eq!(
                remaining_wait(ms(since), ms(300)),
                ms(expected),
                "{since} ms"
            );
        }
    }

    /// `sync status` once waited out the request gap for updates it never sends.
    #[test]
    fn a_read_only_run_fetches_only_the_list_and_never_waits() {
        let client = FakeClient::new();
        client.push_list_response(
            200,
            r#"{"data":[
                {"node":{"id":1,"title":"Show A","num_episodes":12},"list_status":{"status":"watching","num_episodes_watched":5}},
                {"node":{"id":2,"title":"Show B","num_episodes":12},"list_status":{"status":"watching","num_episodes_watched":5}}
            ]}"#,
        );
        let mut state = three_linked();
        state.series.truncate(2);
        state.mal_links.truncate(1);
        let delay = Duration::from_secs(5);
        let started = Instant::now();

        let outcomes = run_sync_on_date(
            &crate::mal::ReadOnlyClient(&client),
            "token",
            &mut state,
            &[target("Show A"), target("Show B")],
            &|_, _| true,
            delay,
            THRESHOLD,
            &video_exts(),
            DATE,
        );

        assert!(started.elapsed() < delay, "waited for an unsent update");
        let kinds: Vec<_> = outcomes.into_iter().map(|o| o.kind).collect();
        assert_eq!(
            kinds,
            [1, 2].map(|id| merged(id, MergeAction::Push(8))).to_vec()
        );
        assert_eq!(client.get_calls.borrow().len(), 1);
        assert!(client.patch_calls.borrow().is_empty());
    }

    /// Shows A to C are at 8 watched locally. `listed` is MAL's watched count
    /// per id on the list (`None`: MAL rejects the list request), `fresh` the
    /// answers to the single-anime GETs in call order. `gets` names the calls:
    /// `list` or the id.
    struct RequestCase {
        name: &'static str,
        targets: usize,
        linked: usize,
        listed: Option<&'static [(u32, u32)]>,
        fresh: &'static [(u32, u32)],
        gets: &'static [&'static str],
        patches: &'static [(u32, &'static str)],
        kinds: Vec<OutcomeKind>,
    }

    #[test]
    fn a_run_reads_mal_once_unless_a_series_changed_or_the_list_cannot_tell() {
        let same = |id| merged(id, MergeAction::NoOp);
        let cases = [
            RequestCase {
                name: "two linked are cheaper to read one by one",
                targets: 2,
                linked: 2,
                listed: None,
                fresh: &[(1, 8), (2, 8)],
                gets: &["1", "2"],
                patches: &[],
                kinds: vec![same(1), same(2)],
            },
            RequestCase {
                name: "three linked, up to date",
                targets: 3,
                linked: 3,
                listed: Some(&[(1, 8), (2, 8), (3, 8)]),
                fresh: &[],
                gets: &["list"],
                patches: &[],
                kinds: vec![same(1), same(2), same(3)],
            },
            RequestCase {
                name: "one linked, one unlinked without a match",
                targets: 2,
                linked: 1,
                listed: Some(&[(1, 8)]),
                fresh: &[],
                gets: &["list"],
                patches: &[],
                kinds: vec![same(1), OutcomeKind::NoExactMatch { suggestion: None }],
            },
            RequestCase {
                name: "a changed series is read again before the write",
                targets: 3,
                linked: 3,
                listed: Some(&[(1, 8), (2, 5), (3, 8)]),
                fresh: &[(2, 5)],
                gets: &["list", "2"],
                patches: &[(2, "num_watched_episodes=8")],
                kinds: vec![same(1), merged(2, MergeAction::Push(8)), same(3)],
            },
            RequestCase {
                name: "a list behind the fresh count never lowers MAL",
                targets: 3,
                linked: 3,
                listed: Some(&[(1, 8), (2, 5), (3, 8)]),
                fresh: &[(2, 20)],
                gets: &["list", "2"],
                patches: &[],
                kinds: vec![same(1), merged(2, MergeAction::Pull(20)), same(3)],
            },
            RequestCase {
                name: "a linked series missing from the list",
                targets: 3,
                linked: 3,
                listed: Some(&[(1, 8), (2, 8)]),
                fresh: &[(3, 8)],
                gets: &["list", "3"],
                patches: &[],
                kinds: vec![same(1), same(2), same(3)],
            },
            RequestCase {
                name: "the list request is rejected",
                targets: 3,
                linked: 3,
                listed: None,
                fresh: &[(1, 8), (2, 8), (3, 8)],
                gets: &["list", "1", "2", "3"],
                patches: &[],
                kinds: vec![same(1), same(2), same(3)],
            },
        ];
        for case in cases {
            let client = FakeClient::new();
            client.offline_when_empty.set(true);
            match case.listed {
                Some(entries) => {
                    let data: Vec<String> = entries
                        .iter()
                        .map(|(id, watched)| {
                            format!(
                                r#"{{"node":{{"id":{id},"title":"T","num_episodes":24}},"list_status":{{"status":"watching","num_episodes_watched":{watched}}}}}"#
                            )
                        })
                        .collect();
                    client.push_list_response(200, &format!(r#"{{"data":[{}]}}"#, data.join(",")));
                }
                None if case.gets[0] == "list" => client.push_list_response(500, "boom"),
                None => {}
            }
            for (id, watched) in case.fresh {
                client.push_status_response(200, &status_json(*id, "watching", *watched, Some(24)));
            }
            let mut state = three_linked();
            state.mal_links.truncate(case.linked);
            let targets = ["Show A", "Show B", "Show C"].map(target);

            let outcomes = run_all(&client, &mut state, &targets[..case.targets]);

            let gets: Vec<String> = client
                .get_calls
                .borrow()
                .iter()
                .map(|url| url.rsplit('/').next().unwrap().replace("animelist", "list"))
                .collect();
            assert_eq!(gets, case.gets, "{}", case.name);
            let patches: Vec<_> = case.patches.iter().map(|(id, b)| patch(*id, b)).collect();
            assert_eq!(*client.patch_calls.borrow(), patches, "{}", case.name);
            let kinds: Vec<_> = outcomes.into_iter().map(|o| o.kind).collect();
            assert_eq!(kinds, case.kinds, "{}", case.name);
            let synced = case.linked.min(case.targets);
            assert!(
                state.mal_links[..synced]
                    .iter()
                    .all(|l| l.total_episodes == Some(24)),
                "{}: {:?}",
                case.name,
                state.mal_links
            );
        }
    }

    // --- failures ---

    #[test]
    fn a_failing_series_does_not_stop_or_corrupt_the_rest_of_the_run() {
        let client = FakeClient::new();
        client.push_status_response(500, "boom");
        client.push_status_response(200, &status_json(2, "watching", 50, None));
        let mut state = three_linked();

        let outcomes = run_all(&client, &mut state, &[target("Show A"), target("Show B")]);

        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[0].kind, OutcomeKind::Failed(_)));
        assert_eq!(outcomes[1].kind, merged(2, MergeAction::Pull(50)));
        assert_eq!(
            state.find(ANIME, "Show A").unwrap().mal_episode_awareness,
            None
        );
        assert_eq!(
            state.find(ANIME, "Show B").unwrap().mal_episode_awareness,
            Some(50)
        );

        // Rejected responses everywhere: every series is still reported.
        let client = FakeClient::new();
        (0..4).for_each(|_| client.push_status_response(500, "boom")); // the list, then each
        let mut state = three_linked();
        let all = [target("Show A"), target("Show B"), target("Show C")];
        let outcomes = run_all(&client, &mut state, &all);
        assert!(
            outcomes
                .iter()
                .all(|o| matches!(o.kind, OutcomeKind::Failed(_)))
        );
        assert_eq!(outcomes.len(), 3);
    }

    #[test]
    fn a_transport_error_stops_the_run_where_it_happens() {
        let offline =
            || OutcomeKind::Unreachable("no internet connection (DNS lookup failed)".to_string());
        let all = [target("Show A"), target("Show B"), target("Show C")];

        // Mid-run: Show A syncs, Show B is unreachable, Show C is never tried.
        let client = FakeClient::new();
        client.offline_when_empty.set(true);
        client.push_list_response(200, r#"{"data":[]}"#);
        client.push_status_response(200, &status_json(1, "watching", 0, None));
        let mut state = three_linked();
        let outcomes = run_all(&client, &mut state, &all);
        assert_eq!(
            outcomes
                .iter()
                .map(|o| (o.name.as_str(), o.kind.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("Show A", merged(1, MergeAction::Push(8))),
                ("Show B", offline()),
            ]
        );
        assert_eq!(client.get_calls.borrow().len(), 3);

        // The list fetch itself: nothing after it is attempted.
        let client = FakeClient::new();
        client.offline_when_empty.set(true);
        let mut state = three_linked();
        state.mal_links.truncate(1);
        let outcomes = run_all(&client, &mut state, &all);
        assert_eq!(
            outcomes,
            vec![SeriesOutcome {
                root: ANIME.to_string(),
                name: "Show A".to_string(),
                kind: offline(),
            }]
        );
        assert_eq!(client.get_calls.borrow().len(), 1);
    }

    #[test]
    fn a_failed_list_fetch_fails_unlinked_series_but_still_syncs_linked_ones() {
        let client = FakeClient::new();
        client.push_list_response(500, "server error");
        client.push_status_response(200, &status_json(9, "watching", 7, None));
        let unlinked = SeriesRecord {
            name: "Unlinked Show".to_string(),
            ..base_record()
        };
        let linked = SeriesRecord {
            name: "Linked Show".to_string(),
            ..rec(Status::InProgress, 2, None)
        };
        let mut state = state_of(vec![unlinked, linked], vec![link("Linked Show", 9, None)]);

        let outcomes = run_all(
            &client,
            &mut state,
            &[target("Unlinked Show"), target("Linked Show")],
        );

        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[0].kind, OutcomeKind::Failed(_)));
        assert_eq!(outcomes[1].kind, merged(9, MergeAction::Pull(7)));
        assert_eq!(state.mal_links, vec![link("Linked Show", 9, None)]);
        assert_eq!(
            state
                .find(ANIME, "Linked Show")
                .unwrap()
                .mal_episode_awareness,
            Some(7)
        );
    }

    #[test]
    fn syncing_no_targets_makes_no_network_call() {
        let client = FakeClient::new();
        let outcomes = run_sync(
            &client,
            "token",
            &mut State::default(),
            &[],
            &|_, _| true,
            Duration::ZERO,
            THRESHOLD,
            &video_exts(),
        );
        assert_eq!(outcomes, Vec::new());
        assert_eq!(*client.get_calls.borrow(), Vec::<String>::new());
    }

    // --- which series are synced ---

    /// `root/{name}` directories under a fresh temp dir, and a config tracking
    /// `roots`.
    fn tracked(dirs: &[&str], roots: &[&str]) -> (crate::testutil::TempDir, Config) {
        let dir = tempdir().unwrap();
        for d in dirs {
            fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let mut config = Config::default();
        config.roots.paths = roots
            .iter()
            .map(|r| dir.path().join(r).to_string_lossy().into_owned())
            .collect();
        (dir, config)
    }

    fn at(dir: &Path, rel: &str) -> String {
        dir.join(rel).to_string_lossy().into_owned()
    }

    fn series_at(root: &str, name: &str, status: Status) -> SeriesRecord {
        SeriesRecord {
            root: root.to_string(),
            name: name.to_string(),
            ..record_with(status, 3, 120.0)
        }
    }

    fn sorted(mut targets: Vec<(String, String)>) -> Vec<(String, String)> {
        targets.sort();
        targets
    }

    #[test]
    fn eligible_targets_follow_status_and_skip_orphans_exclusions_and_tracked_roots() {
        let (dir, mut config) = tracked(
            &[
                "Anime/Watching",
                "Anime/Local Rewatch",
                "Anime/Abandoned",
                "Anime/Finished",
                "Anime/Rewatch/Bleach",
                "Movies/Monster",
                "Anime/Naruto",
            ],
            &["Anime", "Anime/Rewatch", "Movies"],
        );
        let anime = at(dir.path(), "Anime");
        let rewatch = at(dir.path(), "Anime/Rewatch");
        let movies = at(dir.path(), "Movies");
        add_sync_exclusion(&mut config, &anime, Some("Naruto"));
        add_sync_exclusion(&mut config, &movies, None);

        for status in all_statuses() {
            let state = state_of(
                vec![
                    series_at(&anime, "Watching", status),
                    // No directory: an orphaned record.
                    series_at(&anime, "Deleted", status),
                    series_at(&anime, "Naruto", status),
                    series_at(&movies, "Monster", status),
                    // A directory that is itself a tracked root is never a series.
                    series_at(&anime, "Rewatch", status),
                    series_at(&rewatch, "Bleach", status),
                ],
                Vec::new(),
            );
            let expected = match status {
                Status::InProgress | Status::Completed => vec![
                    (anime.clone(), "Watching".to_string()),
                    (rewatch.clone(), "Bleach".to_string()),
                ],
                Status::Paused | Status::Dropped => Vec::new(),
            };
            assert_eq!(
                eligible_targets(&state, &config, Some(dir.path())),
                expected,
                "{status:?}"
            );
        }
    }

    #[test]
    fn eligible_targets_honour_exclusions_by_stored_root_under_aliased_roots() {
        let (dir, mut config) = tracked(
            &[
                "real/Monster",
                "real/Naruto",
                "anime/Monster",
                "anime/rewatch/Monster",
            ],
            &["real", "anime", "anime/rewatch"],
        );
        let home = dir.path();
        std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
        let (real, link_root) = (at(home, "real"), at(home, "link"));
        let (anime, nested) = (at(home, "anime"), at(home, "anime/rewatch"));
        config.roots.paths.push(link_root.clone());
        // One series excluded under the symlink root, a whole nested root excluded.
        add_sync_exclusion(&mut config, &link_root, Some("Monster"));
        add_sync_exclusion(&mut config, &nested, None);
        let state = state_of(
            [
                (&real, "Monster"),
                (&real, "Naruto"),
                (&link_root, "Monster"),
                (&link_root, "Naruto"),
                (&anime, "Monster"),
                (&nested, "Monster"),
            ]
            .map(|(root, name)| series_at(root, name, Status::InProgress))
            .to_vec(),
            Vec::new(),
        );

        assert_eq!(
            sorted(eligible_targets(&state, &config, Some(home))),
            sorted(vec![
                (real.clone(), "Monster".to_string()),
                (real, "Naruto".to_string()),
                (link_root, "Naruto".to_string()),
                (anime, "Monster".to_string()),
            ])
        );
    }

    #[test]
    fn eligible_targets_follow_the_stored_root_under_every_root_layout() {
        let (dir, mut config) = tracked(
            &[
                "real/Monster",
                "anime/Monster",
                "anime/rewatch/Monster",
                "tilde/Monster",
                "target_root/Other",
            ],
            &[],
        );
        let home = dir.path();
        std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
        std::os::unix::fs::symlink(home.join("target_root"), home.join("anime/Aliased")).unwrap();
        let stored = [
            format!("{}/", home.join("real").display()),
            at(home, "link"),
            at(home, "anime"),
            at(home, "anime/rewatch"),
            "~/tilde".to_string(),
            at(home, "target_root"),
        ];
        config.roots.paths.extend(stored.iter().cloned());
        let state = state_of(
            [
                (&stored[0], "Monster"),
                (&stored[1], "Monster"),
                (&stored[2], "Monster"),
                (&stored[3], "Monster"),
                (&stored[4], "Monster"),
                // Tracked roots and symlinked-in roots are not series of the parent.
                (&stored[2], "rewatch"),
                (&stored[2], "Aliased"),
                (&stored[5], "Other"),
            ]
            .map(|(root, name)| series_at(root, name, Status::InProgress))
            .to_vec(),
            Vec::new(),
        );

        assert_eq!(
            sorted(eligible_targets(&state, &config, Some(home))),
            sorted(vec![
                (stored[0].clone(), "Monster".to_string()),
                (stored[1].clone(), "Monster".to_string()),
                (stored[2].clone(), "Monster".to_string()),
                (stored[3].clone(), "Monster".to_string()),
                (stored[4].clone(), "Monster".to_string()),
                (stored[5].clone(), "Other".to_string()),
            ])
        );
    }

    #[test]
    fn eligible_targets_defer_the_disk_check_only_for_a_symlinked_series_with_a_mal_link() {
        let (dir, config) = tracked(&["Anime"], &["Anime"]);
        let root = at(dir.path(), "Anime");
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("Anime/Dangling"))
            .unwrap();
        // (name, has a MAL link, eligible)
        for (name, linked, eligible) in [
            ("Dangling", true, true),
            ("Dangling", false, false),
            ("Deleted", true, false),
        ] {
            let mal_link = MalLink {
                root: root.clone(),
                ..link(name, 42, None)
            };
            let state = state_of(
                vec![series_at(&root, name, Status::InProgress)],
                linked.then_some(mal_link).into_iter().collect(),
            );
            let expected: Vec<_> = eligible
                .then(|| (root.clone(), name.to_string()))
                .into_iter()
                .collect();
            assert_eq!(
                eligible_targets(&state, &config, Some(dir.path())),
                expected,
                "{name}, linked: {linked}"
            );
            assert!(
                !is_on_disk(&config, &root, name, Some(dir.path())),
                "{name}"
            );
        }
    }

    #[test]
    fn a_series_dropped_by_the_real_command_is_never_a_target_and_counts_nothing() {
        let (dir, config) = tracked(&["Anime/One Piece"], &["Anime"]);
        let root = at(dir.path(), "Anime");
        for position in IRRELEVANT_POSITIONS {
            let mut state = state_of(
                vec![series_at(&root, "One Piece", Status::InProgress)],
                Vec::new(),
            );
            state.series[0].episode_number = Some(1);
            state.series[0].position_seconds = position;

            crate::pause_drop::drop_series(&mut state, &root, "One Piece").unwrap();

            assert_eq!(
                eligible_targets(&state, &config, Some(dir.path())),
                Vec::new(),
                "{position}"
            );
            assert_eq!(local_effective_episode(&state.series[0]), 0);
        }
    }

    #[test]
    fn sync_exclusions_match_the_stored_root_and_are_added_once() {
        let mut config = Config::default();
        assert_eq!(
            add_sync_exclusion(&mut config, ANIME, Some("Monster")),
            SyncExclusionOutcome::Added
        );
        assert_eq!(
            add_sync_exclusion(&mut config, ANIME, Some("Monster")),
            SyncExclusionOutcome::AlreadyExcluded
        );
        assert_eq!(
            add_sync_exclusion(&mut config, "~/Movies", None),
            SyncExclusionOutcome::Added
        );
        assert_eq!(
            add_sync_exclusion(&mut config, "~/Movies", None),
            SyncExclusionOutcome::AlreadyExcluded
        );
        assert_eq!(
            config.sync_exclusions,
            vec![
                SyncExclusion {
                    root: ANIME.to_string(),
                    series: Some("Monster".to_string())
                },
                SyncExclusion {
                    root: "~/Movies".to_string(),
                    series: None
                },
            ]
        );
        let cases = [
            (ANIME, "Monster", true),
            (ANIME, "Naruto", false),
            ("~/Anime/", "Monster", false),
            ("~/Other", "Monster", false),
            ("~/Movies", "Akira", true),
            ("~/Movies", "Monster", true),
            ("~/Movie", "Akira", false),
        ];
        for (root, name, expected) in cases {
            assert_eq!(
                is_sync_excluded(&config, root, name),
                expected,
                "{root} {name}"
            );
        }
        // A series entry and a whole-root entry for one root stay distinct.
        add_sync_exclusion(&mut config, ANIME, None);
        assert_eq!(config.sync_exclusions.len(), 3);
    }

    // --- pulling MAL progress back into the local cursor ---

    #[test]
    fn synced_mal_progress_advances_the_local_cursor_and_never_moves_it_back() {
        let (dir, config) = tracked(&["Anime/Virgin Road"], &["Anime"]);
        let series_dir = dir.path().join("Anime/Virgin Road");
        for episode in 1..=12 {
            fs::File::create(series_dir.join(format!("Virgin Road - S01E{episode:02}.mkv")))
                .unwrap();
        }
        let root = at(dir.path(), "Anime");
        let mut record = series_at(&root, "Virgin Road", Status::InProgress);
        record.current_relative_path = "Virgin Road/Virgin Road - S01E07.mkv".to_string();
        record.position_seconds = 600.0;
        record.episode_number = Some(7);
        // Awareness is 9 but the cursor stayed on 7, as an older release left it.
        record.mal_episode_awareness = Some(9);
        let mut state = state_of(vec![record], Vec::new());
        let outcomes = vec![SeriesOutcome {
            root: root.clone(),
            name: "Virgin Road".to_string(),
            kind: merged(42, MergeAction::NoOp),
        }];

        let advanced = apply_synced_progress(&config, &mut state, &outcomes, Some(dir.path()));

        assert_eq!(advanced, vec![(root.clone(), "Virgin Road".to_string(), 9)]);
        let record = &state.series[0];
        assert_eq!(
            record.current_relative_path,
            "Virgin Road/Virgin Road - S01E10.mkv"
        );
        assert_eq!(record.position_seconds, 0.0);
        assert_eq!(record.episode_number, Some(10));
        assert_eq!(record.status, Status::InProgress);
        assert_eq!(record.mal_episode_awareness, Some(9));

        // MAL behind the cursor: nothing moves.
        let before = state.clone();
        assert!(!advance_local_cursor(
            &config,
            &mut state,
            &root,
            "Virgin Road",
            5,
            Some(dir.path())
        ));
        assert_eq!(state, before);
    }

    #[test]
    fn synced_mal_progress_completes_a_series_only_when_total_and_files_agree() {
        use Status::{Completed, Dropped, InProgress};
        let full: &[&str] = &["S01E01", "S01E02", "S01E03"];
        // (label, files, MAL total, watched, status, position, completes)
        type Case<'a> = (&'a str, &'a [&'a str], Option<u32>, u32, Status, f64, bool);
        let cases: [Case; 8] = [
            // Bug: MAL at 3/3 left the series in progress on its finale.
            ("on the finale", full, Some(3), 3, InProgress, 0.0, true),
            ("mid-finale", full, Some(3), 3, InProgress, 600.0, true),
            ("below total", full, Some(3), 2, InProgress, 600.0, false),
            (
                "folder short of total",
                full,
                Some(4),
                4,
                InProgress,
                0.0,
                false,
            ),
            (
                "files above total",
                full,
                Some(2),
                3,
                InProgress,
                0.0,
                false,
            ),
            (
                "mixed seasons",
                &["S01E01", "S01E02", "S02E03"],
                Some(3),
                3,
                InProgress,
                0.0,
                false,
            ),
            ("unknown total", full, None, 3, InProgress, 0.0, false),
            ("dropped", full, Some(3), 3, Dropped, 0.0, false),
        ];
        for (label, files, total, watched, status, position, completes) in cases {
            let (dir, config) = tracked(&["Anime/Yomi"], &["Anime"]);
            for file in files {
                fs::File::create(dir.path().join(format!("Anime/Yomi/Yomi - {file}.mkv"))).unwrap();
            }
            let root = at(dir.path(), "Anime");
            let mut record = series_at(&root, "Yomi", status);
            record.current_relative_path = format!("Yomi/Yomi - {}.mkv", files[2]);
            record.episode_number = Some(3);
            record.position_seconds = position;
            record.mal_episode_awareness = Some(watched);
            let mut expected = record.clone();
            let mut state = state_of(
                vec![record],
                vec![MalLink {
                    root: root.clone(),
                    ..link("Yomi", 42, total)
                }],
            );
            let outcomes = vec![SeriesOutcome {
                root: root.clone(),
                name: "Yomi".to_string(),
                kind: merged(42, MergeAction::NoOp),
            }];

            let advanced = apply_synced_progress(&config, &mut state, &outcomes, Some(dir.path()));

            if completes {
                assert!(state.series[0].updated_at > expected.updated_at, "{label}");
                expected.status = Completed;
                expected.position_seconds = 0.0;
                expected.season_number = Some(1);
                expected.updated_at = state.series[0].updated_at;
            }
            assert_eq!(state.series, vec![expected], "{label}");
            assert_eq!(advanced.len(), usize::from(completes), "{label}");
        }
    }

    // --- ani-cli series ---

    fn ani_config(enabled: bool) -> Config {
        let mut config = Config::default();
        config.ani_cli.enabled = enabled;
        config
    }

    fn ani_record(name: &str, status: Status, cursor: u32, position: f64) -> SeriesRecord {
        SeriesRecord {
            root: ani_cli::ROOT.to_string(),
            name: name.to_string(),
            current_relative_path: String::new(),
            ..record_with(status, cursor, position)
        }
    }

    fn ani_target(name: &str) -> (String, String) {
        (ani_cli::ROOT.to_string(), name.to_string())
    }

    #[test]
    fn ani_cli_shows_are_targets_by_status_only_while_the_source_is_on_and_not_excluded() {
        for status in all_statuses() {
            for position in IRRELEVANT_POSITIONS {
                let state = state_of(
                    vec![ani_record("Blue Lock", status, 5, position)],
                    Vec::new(),
                );
                let on = match status {
                    Status::InProgress | Status::Completed => vec![ani_target("Blue Lock")],
                    Status::Paused | Status::Dropped => Vec::new(),
                };
                assert_eq!(
                    eligible_targets(&state, &ani_config(true), None),
                    on,
                    "{status:?} {position}"
                );
                assert_eq!(
                    eligible_targets(&state, &ani_config(false), None),
                    Vec::new(),
                    "{status:?} off"
                );
            }
        }

        let state = state_of(
            vec![
                ani_record("Blue Lock", Status::InProgress, 5, 0.0),
                ani_record("Chained Soldier", Status::InProgress, 5, 0.0),
            ],
            Vec::new(),
        );
        let mut by_show = ani_config(true);
        add_sync_exclusion(&mut by_show, ani_cli::ROOT, Some("Blue Lock"));
        assert_eq!(
            eligible_targets(&state, &by_show, None),
            vec![ani_target("Chained Soldier")]
        );
        let mut whole = ani_config(true);
        add_sync_exclusion(&mut whole, ani_cli::ROOT, None);
        assert_eq!(eligible_targets(&state, &whole, None), Vec::new());
    }

    #[test]
    fn an_ani_cli_show_needs_no_directory_even_beside_a_folder_series_of_the_same_name() {
        let (dir, mut config) = tracked(&["Anime/Blue Lock"], &["Anime"]);
        config.ani_cli.enabled = true;
        let root = at(dir.path(), "Anime");
        let state = state_of(
            vec![
                series_at(&root, "Blue Lock", Status::InProgress),
                ani_record("Blue Lock", Status::InProgress, 5, 0.0),
            ],
            Vec::new(),
        );

        assert_eq!(
            sorted(eligible_targets(&state, &config, Some(dir.path()))),
            sorted(vec![
                (root, "Blue Lock".to_string()),
                ani_target("Blue Lock")
            ])
        );
    }

    #[test]
    fn an_ani_cli_cursor_moves_past_mal_only_when_mal_is_ahead_and_the_show_is_active() {
        // Cursor 5 means 4 watched: (MAL's count, moved, cursor after).
        for (watched, moved, cursor) in [(3, false, 5), (4, false, 5), (5, true, 6), (9, true, 10)]
        {
            let mut state = state_of(
                vec![ani_record("Blue Lock", Status::InProgress, 5, 700.0)],
                Vec::new(),
            );
            let did = advance_local_cursor(
                &ani_config(true),
                &mut state,
                ani_cli::ROOT,
                "Blue Lock",
                watched,
                None,
            );
            assert_eq!(did, moved, "watched {watched}");
            let record = &state.series[0];
            assert_eq!(record.episode_number, Some(cursor), "watched {watched}");
            assert_eq!(
                record.position_seconds,
                if moved { 0.0 } else { 700.0 },
                "watched {watched}"
            );
            assert_eq!(record.updated_at > 1, moved, "watched {watched}");
        }
        let mut episodeless = ani_record("Blue Lock", Status::InProgress, 5, 0.0);
        episodeless.episode_number = None;
        let untouched = [
            ani_record("Blue Lock", Status::Dropped, 5, 700.0),
            ani_record("Blue Lock", Status::Completed, 5, 700.0),
            episodeless,
        ];
        for record in untouched {
            let mut state = state_of(vec![record], Vec::new());
            let before = state.clone();
            assert!(!advance_local_cursor(
                &ani_config(true),
                &mut state,
                ani_cli::ROOT,
                "Blue Lock",
                20,
                None
            ));
            assert_eq!(state, before);
        }
    }

    #[test]
    fn an_ani_cli_show_links_by_exact_title_and_syncs_like_a_folder_series() {
        // Linked by title; pushes the watched count and saves MAL's total.
        let client = FakeClient::new();
        client.push_list_response(200, &list_json("Blue Lock", 7, 3, 24));
        let mut state = state_of(
            vec![ani_record("Blue Lock", Status::InProgress, 9, 100.0)],
            Vec::new(),
        );
        let outcomes = run_sync(
            &client,
            "token",
            &mut state,
            &[ani_target("Blue Lock")],
            &|_, _| true,
            Duration::ZERO,
            THRESHOLD,
            &video_exts(),
        );
        assert_eq!(outcomes[0].kind, merged(7, MergeAction::Push(8)));
        assert_eq!(
            state.mal_links,
            vec![MalLink {
                root: ani_cli::ROOT.to_string(),
                name: "Blue Lock".to_string(),
                mal_id: 7,
                total_episodes: Some(24)
            }]
        );
        let patches = client.patch_calls.borrow();
        assert_eq!(patches.len(), 1);
        assert_eq!(pushed_count(&patches[0].1), Some(8));
        drop(patches);

        // MAL ahead: nothing written, the cursor is pulled to the episode after.
        let client = FakeClient::new();
        client.push_list_response(200, &list_json("Blue Lock", 7, 18, 24));
        let mut state = state_of(
            vec![ani_record("Blue Lock", Status::InProgress, 3, 100.0)],
            Vec::new(),
        );
        let outcomes = run_sync(
            &client,
            "token",
            &mut state,
            &[ani_target("Blue Lock")],
            &|_, _| true,
            Duration::ZERO,
            THRESHOLD,
            &video_exts(),
        );
        let advanced = apply_synced_progress(&ani_config(true), &mut state, &outcomes, None);
        assert_eq!(outcomes[0].kind, merged(7, MergeAction::Pull(18)));
        assert_eq!(*client.patch_calls.borrow(), Vec::new());
        assert_eq!(
            advanced,
            vec![(ani_cli::ROOT.to_string(), "Blue Lock".to_string(), 18)]
        );
        assert_eq!(
            (
                state.series[0].episode_number,
                state.series[0].position_seconds
            ),
            (Some(19), 0.0)
        );

        // A completed show pushes the full count and completes the entry.
        let client = FakeClient::new();
        client.push_status_response(200, &status_json(7, "watching", 5, Some(12)));
        let mut state = state_of(
            vec![ani_record("Blue Lock", Status::Completed, 12, 0.0)],
            vec![MalLink {
                root: ani_cli::ROOT.to_string(),
                name: "Blue Lock".to_string(),
                mal_id: 7,
                total_episodes: None,
            }],
        );
        run_all(&client, &mut state, &[ani_target("Blue Lock")]);
        assert_eq!(
            *client.patch_calls.borrow(),
            vec![patch(
                7,
                "num_watched_episodes=12&status=completed&finish_date=2026-09-23"
            )]
        );
    }

    #[test]
    fn a_loose_video_syncs_only_to_a_single_episode_mal_entry() {
        /// Where the MAL entry comes from, with its episode total.
        #[derive(Clone, Copy)]
        enum Mal {
            /// Found by title on the user's list.
            Listed(u32),
            /// Already linked, read by id.
            Linked(u32),
            /// Already linked, read from the list.
            LinkedAndListed(u32),
        }
        let loose = SeriesRecord {
            name: "Movie.mkv".to_string(),
            current_relative_path: "Movie.mkv".to_string(),
            // An episode number above 1 must not leak into what is pushed.
            ..record_with(Status::Completed, 5, 0.0)
        };
        let pushed = || {
            vec![patch(
                7,
                "num_watched_episodes=1&status=completed&finish_date=2026-09-23",
            )]
        };
        let skipped = OutcomeKind::NotSingleEpisode;
        // (mal, outcome, patches, links kept)
        let cases = [
            (
                Mal::Listed(1),
                moved(7, MergeAction::Push(1), MalListStatus::Completed),
                pushed(),
                vec![link("Movie.mkv", 7, Some(1))],
            ),
            (Mal::Listed(12), skipped.clone(), vec![], vec![]),
            (Mal::Listed(0), skipped.clone(), vec![], vec![]),
            (
                Mal::Linked(1),
                moved(7, MergeAction::Push(1), MalListStatus::Completed),
                pushed(),
                vec![link("Movie.mkv", 7, Some(1))],
            ),
            (
                Mal::Linked(12),
                skipped.clone(),
                vec![],
                vec![link("Movie.mkv", 7, Some(12))],
            ),
            (
                Mal::Linked(0),
                skipped.clone(),
                vec![],
                vec![link("Movie.mkv", 7, None)],
            ),
            (
                Mal::LinkedAndListed(12),
                skipped,
                vec![],
                vec![link("Movie.mkv", 7, Some(12))],
            ),
        ];
        for (i, (mal, outcome, patches, links)) in cases.into_iter().enumerate() {
            let client = FakeClient::new();
            let mut state = match mal {
                Mal::Listed(total) => {
                    client.push_list_response(200, &list_json("Movie", 7, 0, total));
                    state_of(vec![loose.clone()], vec![])
                }
                Mal::LinkedAndListed(total) => {
                    client.push_list_response(200, &list_json("Movie", 7, 0, total));
                    state_of(vec![loose.clone()], vec![link("Movie.mkv", 7, None)])
                }
                Mal::Linked(total) => {
                    let total = (total > 0).then_some(total);
                    client.push_status_response(200, &status_json(7, "watching", 0, total));
                    state_of(vec![loose.clone()], vec![link("Movie.mkv", 7, None)])
                }
            };

            // An unlinked target beside it makes the run fetch the list.
            let targets = match mal {
                Mal::LinkedAndListed(_) => vec![target("Movie.mkv"), target("Unlinked Show")],
                Mal::Listed(_) | Mal::Linked(_) => vec![target("Movie.mkv")],
            };
            let got = run_all(&client, &mut state, &targets);

            assert_eq!(got[0].kind, outcome, "case {i}");
            assert_eq!(*client.patch_calls.borrow(), patches, "case {i}");
            assert_eq!(state.mal_links, links, "case {i}");
        }
    }

    #[test]
    fn eligible_targets_include_a_loose_video_only_once_it_is_finished() {
        let (dir, config) = tracked(&["Anime"], &["Anime"]);
        let anime = at(dir.path(), "Anime");
        fs::File::create(dir.path().join("Anime/Movie.mkv")).unwrap();
        for status in all_statuses() {
            let state = state_of(vec![series_at(&anime, "Movie.mkv", status)], Vec::new());
            let expected = match status {
                Status::Completed => vec![(anime.clone(), "Movie.mkv".to_string())],
                Status::InProgress | Status::Paused | Status::Dropped => Vec::new(),
            };
            assert_eq!(
                eligible_targets(&state, &config, Some(dir.path())),
                expected,
                "{status:?}"
            );
        }
    }
}
