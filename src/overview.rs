//! Per-series display data shared by `list`, `status`, `start` and the resume
//! picker.
//!
//! Built from a live directory walk of every tracked root cross-referenced
//! with `state.toml`, so a deleted series never appears. ani-cli series have
//! no folder and come from their records alone.

use std::cmp::Ordering;
use std::path::Path;

use crate::ani_cli;
use crate::anitomy;
use crate::config::Config;
use crate::exclude;
use crate::roots::{Normalizer, expand_tilde, normalize};
use crate::series::{self, Reach};
use crate::state::{SeriesRecord, State, Status};

/// One tracked series' display state. `status: None` means never started
/// (no record in `state.toml`).
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesOverview {
    pub root: String,
    pub name: String,
    pub status: Option<Status>,
    pub episode_number: Option<u32>,
    pub season_number: Option<u32>,
    pub position_seconds: Option<f64>,
    pub file_count: usize,
    /// The series is a video file directly under its root.
    pub loose_video: bool,
}

impl SeriesOverview {
    /// `ep. 1`, or `S02E01` past season 1; `None` without an episode or for a
    /// loose video, which is the whole series.
    pub fn episode_label(&self) -> Option<String> {
        if self.loose_video {
            return None;
        }
        self.episode_number
            .map(|ep| anitomy::episode_label(self.season_number, ep))
    }

    /// What follows the name in a listing: the file count, or `ani-cli` for a
    /// series that has no files; `None` for a loose video.
    pub fn size_label(&self) -> Option<String> {
        if self.loose_video {
            None
        } else if self.root == ani_cli::ROOT {
            Some(ani_cli::SOURCE_ARG.to_string())
        } else {
            Some(format!("{} files", self.file_count))
        }
    }
}

/// Every series under every tracked root, matched against `state`.
/// A root that can't be read (unmounted, permission denied) is skipped.
/// Series folders are walked for `file_count` only when `count_files`; callers
/// that never show it pass `false` and get 0. Series outside `reach` are left out
/// without being looked up.
pub fn all_series(
    config: &Config,
    state: &State,
    home: Option<&Path>,
    count_files: bool,
    reach: Reach,
) -> Vec<SeriesOverview> {
    let mut overviews = Vec::new();
    let roots = roots_within(config, reach);
    let tracked_root_real_paths: Vec<_> = roots
        .iter()
        .map(|r| normalize(Path::new(r), home))
        .collect();

    for root in roots {
        let expanded_root = expand_tilde(Path::new(root), home);
        let Ok(series_list) = series::series_in_root_where(
            &expanded_root,
            &tracked_root_real_paths,
            &config.roots.video_extensions,
            |path| reach == Reach::Everything || !series::is_linked(path),
        ) else {
            continue;
        };
        let excluded = exclude::excluded_paths_within(config, root, home, reach);

        for s in series_list {
            let files = if count_files {
                series::ordered_episodes_excluding(
                    &s.path,
                    &config.roots.video_extensions,
                    &excluded,
                )
                .unwrap_or_default()
            } else {
                Vec::new()
            };

            let record = state.find(root, &s.name);
            let loose_video = files == [s.path.clone()]
                || record.is_some_and(|r| r.current_relative_path == s.name);
            overviews.push(overview_for(
                root,
                &s.name,
                record,
                files.len(),
                loose_video,
            ));
        }
    }

    if config.ani_cli.enabled {
        for record in state.series.iter().filter(|r| r.root == ani_cli::ROOT) {
            overviews.push(overview_for(
                ani_cli::ROOT,
                &record.name,
                Some(record),
                0,
                false,
            ));
        }
    }

    overviews
}

/// The tracked roots `reach` may look into.
fn roots_within(config: &Config, reach: Reach) -> &[String] {
    match reach {
        Reach::AniCli => &[],
        Reach::Unlinked | Reach::Everything => &config.roots.paths,
    }
}

fn overview_for(
    root: &str,
    name: &str,
    record: Option<&SeriesRecord>,
    file_count: usize,
    loose_video: bool,
) -> SeriesOverview {
    match record {
        Some(r) => SeriesOverview {
            root: root.to_string(),
            name: name.to_string(),
            status: Some(r.status),
            episode_number: r.episode_number,
            season_number: r.season_number,
            position_seconds: Some(r.position_seconds),
            file_count,
            loose_video,
        },
        None => SeriesOverview {
            root: root.to_string(),
            name: name.to_string(),
            status: None,
            episode_number: None,
            season_number: None,
            position_seconds: None,
            file_count,
            loose_video,
        },
    }
}

/// Group rank for `list`: in progress, paused, dropped, completed, never started.
fn status_rank(status: Option<Status>) -> u8 {
    match status {
        Some(Status::InProgress) => 0,
        Some(Status::Paused) => 1,
        Some(Status::Dropped) => 2,
        Some(Status::Completed) => 3,
        None => 4,
    }
}

/// Natural, case-insensitive name order; names differing only in case still
/// get a fixed order.
fn by_name(a: &str, b: &str) -> Ordering {
    natord::compare_ignore_case(a, b).then_with(|| a.cmp(b))
}

/// `list` order: by status rank, then series name, then root.
pub fn sorted_for_list(mut overviews: Vec<SeriesOverview>) -> Vec<SeriesOverview> {
    overviews.sort_by(|a, b| {
        status_rank(a.status)
            .cmp(&status_rank(b.status))
            .then_with(|| by_name(&a.name, &b.name))
            .then_with(|| a.root.cmp(&b.root))
    });
    overviews
}

/// The in-progress series of [`all_series`], by name within each root, found
/// from the records alone: each is checked on disk with
/// [`series::is_series_dir_with`] instead of listing every series folder, so a
/// library on a sleeping drive is only touched for the series being resumed.
/// Series outside `reach` are left out without being looked up.
pub fn in_progress_series(
    config: &Config,
    state: &State,
    home: Option<&Path>,
    reach: Reach,
) -> Vec<SeriesOverview> {
    let roots = roots_within(config, reach);
    let tracked_root_real_paths: Vec<_> = roots
        .iter()
        .map(|root| normalize(Path::new(root), home))
        .collect();
    let mut normalizer = Normalizer::new(home);
    let mut overviews = Vec::new();

    for root in roots {
        let expanded_root = expand_tilde(Path::new(root), home);
        let mut records: Vec<&SeriesRecord> = state
            .series
            .iter()
            .filter(|r| r.root == *root && r.status == Status::InProgress)
            .collect();
        records.sort_by(|a, b| by_name(&a.name, &b.name));
        for record in records {
            let path = expanded_root.join(&record.name);
            if (reach == Reach::Everything || !series::is_linked(&path))
                && series::is_series_dir_with(
                    &path,
                    &tracked_root_real_paths,
                    &config.roots.video_extensions,
                    &mut normalizer,
                )
            {
                overviews.push(overview_for(
                    root,
                    &record.name,
                    Some(record),
                    0,
                    record.current_relative_path == record.name,
                ));
            }
        }
    }

    if config.ani_cli.enabled {
        let mut records: Vec<&SeriesRecord> = state
            .series
            .iter()
            .filter(|r| r.root == ani_cli::ROOT && r.status == Status::InProgress)
            .collect();
        records.sort_by(|a, b| by_name(&a.name, &b.name));
        for record in records {
            overviews.push(overview_for(
                ani_cli::ROOT,
                &record.name,
                Some(record),
                0,
                false,
            ));
        }
    }

    overviews
}

/// Stable-sorts `overviews` so each root's series are contiguous, roots in
/// the order of `roots` (the config's); a root not in `roots` sorts last.
pub fn group_by_root(mut overviews: Vec<SeriesOverview>, roots: &[String]) -> Vec<SeriesOverview> {
    overviews.sort_by_key(|o| {
        roots
            .iter()
            .position(|r| *r == o.root)
            .unwrap_or(roots.len())
    });
    overviews
}

/// True when `routes` holds at least two distinct routes.
pub fn is_multi_route<'a>(routes: impl IntoIterator<Item = &'a str>) -> bool {
    let mut routes = routes.into_iter();
    match routes.next() {
        Some(first) => routes.any(|r| r != first),
        None => false,
    }
}

/// The short name shown for each route (parallel to `routes`): the root's
/// own folder name. Distinct routes that share a folder name keep their
/// full stored string instead, so two rows never look the same.
pub fn route_display(routes: &[&str]) -> Vec<String> {
    let short = |r: &str| {
        if r == ani_cli::ROOT {
            return ani_cli::SOURCE_ARG.to_string();
        }
        crate::roots::root_folder_name(r).unwrap_or_else(|| r.to_string())
    };
    routes
        .iter()
        .map(|r| {
            let name = short(r);
            let clash = routes.iter().any(|o| o != r && short(o) == name);
            if clash { r.to_string() } else { name }
        })
        .collect()
}

/// Appends an aligned `[route]` tag to each label; `labels` and `routes` are
/// parallel.
pub fn tag_with_routes(labels: &[String], routes: &[&str]) -> Vec<String> {
    let width = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    labels
        .iter()
        .zip(route_display(routes))
        .map(|(l, r)| format!("{l:<width$}  [{r}]"))
        .collect()
}

/// `start`'s display word: never started -> `"Start"`, paused -> `"Resume"`,
/// dropped or completed -> `"Rewatch?"`.
/// `in_progress` series belong to the resume picker, not `start`'s listing;
/// they map to `"Resume"` so the function stays total.
pub fn start_display_word(status: Option<Status>) -> &'static str {
    match status {
        None => "Start",
        Some(Status::Paused) => "Resume",
        Some(Status::Dropped | Status::Completed) => "Rewatch?",
        Some(Status::InProgress) => "Resume",
    }
}

/// Series offered by `start`: everything not `in_progress`. An ani-cli show
/// has no never-started state and is offered only while paused; dropped and
/// completed ones stay hidden.
pub fn eligible_for_start(overviews: &[SeriesOverview]) -> Vec<SeriesOverview> {
    overviews
        .iter()
        .filter(|o| {
            if o.root == ani_cli::ROOT {
                match o.status {
                    Some(Status::Paused) => true,
                    Some(Status::InProgress | Status::Dropped | Status::Completed) | None => false,
                }
            } else {
                o.status != Some(Status::InProgress)
            }
        })
        .cloned()
        .collect()
}

/// One `start` listing line, e.g. `"Monster — Resume (ep. 9, 74 files)"` or
/// `"Apothecary Diaries — Start (12 files)"`.
pub fn start_line(overview: &SeriesOverview) -> String {
    let word = start_display_word(overview.status);
    let ep = overview
        .episode_label()
        .filter(|_| overview.status == Some(Status::Paused));
    let detail: Vec<String> = [ep, overview.size_label()].into_iter().flatten().collect();
    if detail.is_empty() {
        format!("{} — {}", overview.name, word)
    } else {
        format!("{} — {} ({})", overview.name, word, detail.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overview(name: &str, status: Option<Status>) -> SeriesOverview {
        SeriesOverview {
            root: "~/Anime".to_string(),
            name: name.to_string(),
            status,
            episode_number: None,
            season_number: None,
            position_seconds: None,
            file_count: 1,
            loose_video: false,
        }
    }

    #[test]
    fn paused_start_line_shows_season_past_season_one() {
        let mut o = overview("Bakuman", Some(Status::Paused));
        o.episode_number = Some(1);
        o.season_number = Some(2);
        assert_eq!(start_line(&o), "Bakuman — Resume (S02E01, 1 files)");
    }

    #[test]
    fn paused_start_line_without_season_keeps_ep_form() {
        let mut o = overview("Bakuman", Some(Status::Paused));
        o.episode_number = Some(9);
        assert_eq!(start_line(&o), "Bakuman — Resume (ep. 9, 1 files)");
    }

    #[test]
    fn overview_for_passes_the_stored_season_through() {
        let record = SeriesRecord {
            root: "~/Anime".to_string(),
            name: "Bakuman".to_string(),
            status: Status::InProgress,
            current_relative_path: "Bakuman/S02/e.mkv".to_string(),
            position_seconds: 5.0,
            episode_number: Some(1),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: Some(2),
        };
        let o = overview_for("~/Anime", "Bakuman", Some(&record), 3, false);
        assert_eq!(o.season_number, Some(2));
        assert_eq!(o.episode_label(), Some("S02E01".to_string()));
    }

    #[test]
    fn start_display_word_is_start_for_never_started() {
        assert_eq!(start_display_word(None), "Start");
    }

    #[test]
    fn start_display_word_is_resume_for_paused() {
        assert_eq!(start_display_word(Some(Status::Paused)), "Resume");
    }

    #[test]
    fn start_display_word_is_rewatch_for_dropped() {
        assert_eq!(start_display_word(Some(Status::Dropped)), "Rewatch?");
    }

    #[test]
    fn start_display_word_is_rewatch_for_completed() {
        assert_eq!(start_display_word(Some(Status::Completed)), "Rewatch?");
    }

    #[test]
    fn paused_display_word_never_contains_rewatch() {
        // A paused series must never be labeled "Rewatch?".
        let word = start_display_word(Some(Status::Paused));
        assert!(!word.contains("Rewatch"));
    }

    #[test]
    fn paused_start_line_never_contains_rewatch() {
        let mut o = overview("Monster", Some(Status::Paused));
        o.episode_number = Some(9);
        let line = start_line(&o);
        assert!(!line.contains("Rewatch"));
        assert!(line.contains("Resume"));
    }

    #[test]
    fn all_four_real_states_produce_correct_and_distinct_words_together() {
        // Asserted together so two states can't silently share a word.
        let never_started = start_display_word(None);
        let paused = start_display_word(Some(Status::Paused));
        let dropped = start_display_word(Some(Status::Dropped));
        let in_progress = start_display_word(Some(Status::InProgress));

        assert_eq!(never_started, "Start");
        assert_eq!(paused, "Resume");
        assert_eq!(dropped, "Rewatch?");
        // in_progress is filtered out by eligible_for_start; the word is a total fallback.
        assert_eq!(in_progress, "Resume");

        let words = [never_started, paused, dropped];
        for i in 0..words.len() {
            for j in (i + 1)..words.len() {
                assert_ne!(
                    words[i], words[j],
                    "the three real start-listing states must never share a display word"
                );
            }
        }
    }

    #[test]
    fn eligible_for_start_excludes_in_progress() {
        let overviews = vec![
            overview("A", Some(Status::InProgress)),
            overview("B", Some(Status::Paused)),
            overview("C", None),
        ];
        let eligible = eligible_for_start(&overviews);
        let names: Vec<_> = eligible.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["B", "C"]);
    }

    #[test]
    fn sorted_for_list_groups_by_status_then_alphabetical_within_group() {
        let overviews = vec![
            overview("Zeta", None),
            overview("Beta", Some(Status::Dropped)),
            overview("Alpha", Some(Status::InProgress)),
            overview("Delta", Some(Status::Paused)),
            overview("Charlie", Some(Status::InProgress)),
        ];
        let sorted = sorted_for_list(overviews);
        let names: Vec<_> = sorted.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Charlie", "Delta", "Beta", "Zeta"]);
    }

    #[test]
    fn sorted_for_list_places_completed_after_dropped_and_before_never_started() {
        let sorted = sorted_for_list(vec![
            overview("Zeta", None),
            overview("Alpha", Some(Status::Completed)),
            overview("Omega", Some(Status::Dropped)),
            overview("Delta", Some(Status::Paused)),
            overview("Yankee", Some(Status::InProgress)),
        ]);
        let names: Vec<_> = sorted.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["Yankee", "Delta", "Omega", "Alpha", "Zeta"]);
    }

    #[test]
    fn all_series_counts_files_only_when_asked() {
        use crate::testutil::tempdir;
        use std::fs;

        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        fs::create_dir_all(root.join("Monster")).unwrap();
        fs::File::create(root.join("Monster").join("ep01.mkv")).unwrap();
        fs::File::create(root.join("Monster").join("ep02.mkv")).unwrap();
        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());

        let counted = |count_files| {
            all_series(
                &config,
                &State::default(),
                None,
                count_files,
                Reach::Everything,
            )
            .iter()
            .map(|o| (o.name.clone(), o.file_count))
            .collect::<Vec<_>>()
        };
        assert_eq!(counted(true), vec![("Monster".to_string(), 2)]);
        assert_eq!(counted(false), vec![("Monster".to_string(), 0)]);
    }

    #[test]
    fn sorted_for_list_breaks_name_ties_by_root() {
        let mut a = overview("Monster", Some(Status::InProgress));
        a.root = "~/AltAnime".to_string();
        let mut b = overview("Monster", Some(Status::InProgress));
        b.root = "~/Anime".to_string();

        let sorted = sorted_for_list(vec![a.clone(), b.clone()]);
        assert_eq!(sorted[0].root, "~/AltAnime");
        assert_eq!(sorted[1].root, "~/Anime");
    }

    #[test]
    fn all_series_enumerates_across_tracked_roots_and_cross_references_state() {
        use crate::state::SeriesRecord;
        use crate::testutil::tempdir;
        use std::fs;

        let dir = tempdir().unwrap();
        let root = dir.path().join("Anime");
        fs::create_dir_all(root.join("Monster")).unwrap();
        fs::File::create(root.join("Monster").join("ep01.mkv")).unwrap();
        fs::create_dir_all(root.join("Fresh Show")).unwrap();
        fs::File::create(root.join("Fresh Show").join("ep01.mkv")).unwrap();

        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());

        let state = State {
            series: vec![SeriesRecord {
                root: root.to_string_lossy().into_owned(),
                name: "Monster".to_string(),
                status: Status::InProgress,
                current_relative_path: "Monster/ep01.mkv".to_string(),
                position_seconds: 100.0,
                episode_number: Some(1),
                updated_at: 1,
                mal_episode_awareness: None,
                season_number: None,
            }],

            mal_links: Vec::new(),
        };

        let overviews = all_series(&config, &state, None, true, Reach::Everything);
        assert_eq!(overviews.len(), 2);

        let monster = overviews.iter().find(|o| o.name == "Monster").unwrap();
        assert_eq!(monster.status, Some(Status::InProgress));
        assert_eq!(monster.file_count, 1);

        let fresh = overviews.iter().find(|o| o.name == "Fresh Show").unwrap();
        assert_eq!(fresh.status, None);
        assert_eq!(fresh.file_count, 1);
    }

    #[test]
    fn in_progress_series_lists_only_live_in_progress_series_in_all_series_order() {
        use crate::testutil::tempdir;
        use std::fs;

        let dir = tempdir().unwrap();
        let anime = dir.path().join("Anime");
        let rewatches = anime.join("Rewatches");
        for series in ["Zed", "Alpha", "Napping"] {
            fs::create_dir_all(anime.join(series)).unwrap();
        }
        fs::create_dir_all(rewatches.join("Bebop")).unwrap();

        let mut config = Config::default();
        for root in [&anime, &rewatches] {
            config.roots.paths.push(root.to_string_lossy().into_owned());
        }
        let record = |root: &Path, name: &str, status| SeriesRecord {
            root: root.to_string_lossy().into_owned(),
            name: name.to_string(),
            status,
            current_relative_path: format!("{name}/ep01.mkv"),
            position_seconds: 100.0,
            episode_number: Some(1),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        };
        let state = State {
            series: vec![
                record(&rewatches, "Bebop", Status::InProgress),
                record(&anime, "Zed", Status::InProgress),
                record(&anime, "Alpha", Status::InProgress),
                record(&anime, "Napping", Status::Paused),
                // Folder gone: the record is inert.
                record(&anime, "Moved", Status::InProgress),
                // A tracked root is never a series of its parent.
                record(&anime, "Rewatches", Status::InProgress),
            ],
            mal_links: Vec::new(),
        };

        let live = |root: &Path, name: &str| SeriesOverview {
            root: root.to_string_lossy().into_owned(),
            name: name.to_string(),
            status: Some(Status::InProgress),
            episode_number: Some(1),
            season_number: None,
            position_seconds: Some(100.0),
            file_count: 0,
            loose_video: false,
        };
        assert_eq!(
            in_progress_series(&config, &state, None, Reach::Everything),
            vec![
                live(&anime, "Alpha"),
                live(&anime, "Zed"),
                live(&rewatches, "Bebop")
            ]
        );
    }

    #[test]
    fn a_nested_tracked_root_does_not_also_appear_as_a_series_of_its_parent_root() {
        // With `Anime` and `Anime/Rewatches` both tracked, `Rewatches` is a
        // root, not a series of `Anime`.
        use crate::testutil::tempdir;
        use std::fs;

        let dir = tempdir().unwrap();
        let anime_root = dir.path().join("Anime");
        let rewatches_root = anime_root.join("Rewatches");
        fs::create_dir_all(anime_root.join("Monster")).unwrap();
        fs::create_dir_all(rewatches_root.join("Cowboy Bebop")).unwrap();

        let mut config = Config::default();
        config
            .roots
            .paths
            .push(anime_root.to_string_lossy().into_owned());
        config
            .roots
            .paths
            .push(rewatches_root.to_string_lossy().into_owned());

        let state = State {
            series: vec![],
            mal_links: Vec::new(),
        };
        let overviews = all_series(&config, &state, None, true, Reach::Everything);

        let names: Vec<_> = overviews.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names.iter().filter(|n| **n == "Rewatches").count(), 0);
        assert!(names.contains(&"Monster"));
        assert!(names.contains(&"Cowboy Bebop"));
        assert_eq!(overviews.len(), 2);
    }

    #[test]
    fn episode_number_falls_back_to_ordinal_when_anitomy_cannot_parse() {
        // The stored episode_number is surfaced verbatim, with no re-parsing.
        let record = SeriesRecord {
            root: "~/Anime".to_string(),
            name: "No Numbers".to_string(),
            status: Status::InProgress,
            current_relative_path: "No Numbers/beta.mkv".to_string(),
            position_seconds: 200.0,
            episode_number: Some(2), // ordinal fallback position, not a parsed number
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        };
        let o = overview_for("~/Anime", "No Numbers", Some(&record), 3, false);
        assert_eq!(o.episode_number, Some(2));
    }

    #[test]
    fn start_word_for_every_status_matches_the_hand_written_table() {
        // No wildcard: a new `Status` variant must be added here.
        fn expected(status: Status) -> &'static str {
            match status {
                Status::InProgress => "Resume",
                Status::Paused => "Resume",
                Status::Dropped => "Rewatch?",
                Status::Completed => "Rewatch?",
            }
        }
        for status in [
            Status::InProgress,
            Status::Paused,
            Status::Dropped,
            Status::Completed,
        ] {
            assert_eq!(
                start_display_word(Some(status)),
                expected(status),
                "{status:?}"
            );
        }
    }

    fn in_root(root: &str, name: &str) -> SeriesOverview {
        SeriesOverview {
            root: root.to_string(),
            ..overview(name, None)
        }
    }

    #[test]
    fn group_by_root_makes_roots_contiguous_in_config_order_keeping_inner_order() {
        let roots = vec!["~/Anime".to_string(), "/mnt/nas/Shows".to_string()];
        let input = vec![
            in_root("/mnt/nas/Shows", "Frieren"),
            in_root("~/Anime", "Monster"),
            in_root("/mnt/nas/Shows", "Nana"),
            in_root("~/Anime", "Naruto"),
        ];

        let got: Vec<(String, String)> = group_by_root(input, &roots)
            .into_iter()
            .map(|o| (o.root, o.name))
            .collect();

        let want = [
            ("~/Anime", "Monster"),
            ("~/Anime", "Naruto"),
            ("/mnt/nas/Shows", "Frieren"),
            ("/mnt/nas/Shows", "Nana"),
        ];
        let want: Vec<(String, String)> = want
            .iter()
            .map(|(r, n)| (r.to_string(), n.to_string()))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn group_by_root_puts_unknown_roots_last_and_handles_empty_input() {
        let roots = vec!["~/Anime".to_string()];
        let got = group_by_root(vec![in_root("/gone", "A"), in_root("~/Anime", "B")], &roots);
        let names: Vec<&str> = got.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["B", "A"]);
        assert_eq!(group_by_root(Vec::new(), &roots), Vec::new());
    }

    #[test]
    fn is_multi_route_needs_two_distinct_routes() {
        assert!(!is_multi_route([]));
        assert!(!is_multi_route(["~/Anime"]));
        assert!(!is_multi_route(["~/Anime", "~/Anime"]));
        assert!(is_multi_route(["~/Anime", "/mnt"]));
        assert!(is_multi_route(["~/Anime", "~/Anime", "/mnt"]));
    }

    #[test]
    fn tag_with_routes_pads_to_the_longest_label_plus_two_spaces() {
        let labels = vec!["ab".to_string(), "abcd".to_string()];
        assert_eq!(
            tag_with_routes(&labels, &["~/A", "/b"]),
            vec!["ab    [A]".to_string(), "abcd  [b]".to_string()]
        );
        assert_eq!(tag_with_routes(&[], &[]), Vec::<String>::new());
    }

    #[test]
    fn route_display_uses_the_root_folder_name() {
        assert_eq!(
            route_display(&["~/Anime", "/mnt/nas/Shows/", "Library"]),
            vec!["Anime", "Shows", "Library"]
        );
    }

    #[test]
    fn route_display_keeps_the_full_root_only_for_routes_sharing_a_folder_name() {
        assert_eq!(
            route_display(&["~/Anime", "/mnt/Anime", "/mnt/Shows"]),
            vec!["~/Anime", "/mnt/Anime", "Shows"]
        );
    }

    #[test]
    fn route_display_falls_back_to_the_stored_string_without_a_folder_name() {
        assert_eq!(route_display(&["/", "/mnt/Shows"]), vec!["/", "Shows"]);
        assert_eq!(route_display(&[]), Vec::<String>::new());
    }

    // --- ani-cli series ---

    fn ani_record(name: &str, status: Status) -> SeriesRecord {
        SeriesRecord {
            root: ani_cli::ROOT.to_string(),
            name: name.to_string(),
            status,
            current_relative_path: String::new(),
            position_seconds: 300.0,
            episode_number: Some(9),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        }
    }

    fn ani_overview(name: &str, status: Status) -> SeriesOverview {
        SeriesOverview {
            root: ani_cli::ROOT.to_string(),
            name: name.to_string(),
            status: Some(status),
            episode_number: Some(9),
            season_number: None,
            position_seconds: Some(300.0),
            file_count: 0,
            loose_video: false,
        }
    }

    #[test]
    fn all_series_lists_ani_cli_records_only_when_the_source_is_enabled() {
        let state = State {
            series: vec![ani_record("Blue Lock", Status::Paused)],
            mal_links: Vec::new(),
        };
        let mut config = Config::default();

        assert_eq!(
            all_series(&config, &state, None, true, Reach::Everything),
            Vec::new()
        );

        config.ani_cli.enabled = true;
        assert_eq!(
            all_series(&config, &state, None, true, Reach::Everything),
            vec![ani_overview("Blue Lock", Status::Paused)]
        );
    }

    #[test]
    fn all_series_never_invents_a_never_started_ani_cli_show() {
        let mut config = Config::default();
        config.ani_cli.enabled = true;

        assert_eq!(
            all_series(&config, &State::default(), None, true, Reach::Everything),
            Vec::new()
        );
    }

    #[test]
    fn eligible_for_start_offers_an_ani_cli_show_only_when_paused() {
        for status in [
            Status::InProgress,
            Status::Paused,
            Status::Dropped,
            Status::Completed,
        ] {
            let mut show = ani_overview("Blue Lock", status);
            show.episode_number = Some(9);
            show.position_seconds = Some(312.5);
            let expected = match status {
                Status::Paused => vec![show.clone()],
                Status::InProgress | Status::Dropped | Status::Completed => Vec::new(),
            };
            assert_eq!(eligible_for_start(&[show]), expected, "{status:?}");
        }
        let folder = overview("Monster", Some(Status::Paused));
        assert_eq!(
            eligible_for_start(&[ani_overview("Blue Lock", Status::Dropped), folder.clone()]),
            vec![folder]
        );
    }

    #[test]
    fn start_line_for_a_paused_ani_cli_show_ends_with_ani_cli_not_a_file_count() {
        let mut show = ani_overview("Blue Lock", Status::Paused);
        show.episode_number = Some(9);
        assert_eq!(start_line(&show), "Blue Lock — Resume (ep. 9, ani-cli)");
    }

    #[test]
    fn loose_video_has_no_episode_label_or_size_in_its_start_line() {
        let mut movie = overview("Movie.mkv", Some(Status::Paused));
        movie.episode_number = Some(1);
        movie.loose_video = true;
        assert_eq!(movie.episode_label(), None);
        assert_eq!(movie.size_label(), None);
        assert_eq!(start_line(&movie), "Movie.mkv — Resume");
        movie.status = None;
        assert_eq!(start_line(&movie), "Movie.mkv — Start");
    }

    #[test]
    fn size_label_is_the_file_count_for_folders_and_ani_cli_for_streams() {
        let mut folder = overview("Monster", None);
        folder.file_count = 74;

        assert_eq!(folder.size_label(), Some("74 files".to_string()));
        assert_eq!(
            ani_overview("Blue Lock", Status::Paused).size_label(),
            Some("ani-cli".to_string())
        );
    }

    #[test]
    fn route_display_names_the_ani_cli_source_and_keeps_full_strings_on_a_folder_clash() {
        assert_eq!(
            route_display(&[ani_cli::ROOT, "~/Anime"]),
            vec!["ani-cli".to_string(), "Anime".to_string()]
        );
        assert_eq!(
            route_display(&[ani_cli::ROOT, "~/ani-cli"]),
            vec!["ani-cli://".to_string(), "~/ani-cli".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn listings_leave_out_series_beyond_their_reach() {
        use crate::testutil::tempdir;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let (root, storage) = (dir.path().join("Anime"), dir.path().join("Storage"));
        for folder in [
            root.join("Plain"),
            root.join("Linked Season"),
            storage.join("S"),
        ] {
            fs::create_dir_all(&folder).unwrap();
            fs::File::create(folder.join("ep01.mkv")).unwrap();
        }
        symlink(storage.join("S"), root.join("Linked")).unwrap();
        symlink(storage.join("S"), root.join("Linked Season/S01")).unwrap();
        symlink(storage.join("gone"), root.join("Dead")).unwrap();

        let mut config = Config::default();
        config.roots.paths.push(root.to_string_lossy().into_owned());
        config.ani_cli.enabled = true;
        let record = |root: &str, name: &str| SeriesRecord {
            root: root.to_string(),
            name: name.to_string(),
            status: Status::InProgress,
            current_relative_path: format!("{name}/ep01.mkv"),
            position_seconds: 100.0,
            episode_number: Some(1),
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        };
        let mut state = State::default();
        for name in ["Dead", "Linked", "Linked Season", "Plain"] {
            state.series.push(record(&config.roots.paths[0], name));
        }
        state.series.push(record(ani_cli::ROOT, "Show"));

        let cases: [(Reach, &[&str]); 3] = [
            (Reach::AniCli, &["Show"]),
            (Reach::Unlinked, &["Plain", "Show"]),
            (
                Reach::Everything,
                &["Linked", "Linked Season", "Plain", "Show"],
            ),
        ];
        for (reach, want) in cases {
            for listed in [
                in_progress_series(&config, &state, None, reach),
                all_series(&config, &state, None, true, reach),
            ] {
                let names: Vec<_> = listed.iter().map(|o| o.name.as_str()).collect();
                assert_eq!(names, want, "{reach:?}");
            }
        }
    }

    #[test]
    fn series_names_order_is_natural_and_ignores_case() {
        use crate::testutil::tempdir;
        use std::fs;

        // `list` once sorted byte-wise and `status` case-sensitively.
        let names = ["Zeta", "Show 10", "apple", "Show 2"];
        let want = ["apple", "Show 2", "Show 10", "Zeta"];

        let dir = tempdir().unwrap();
        let mut config = Config::default();
        config
            .roots
            .paths
            .push(dir.path().to_string_lossy().into_owned());
        config.ani_cli.enabled = true;
        let mut state = State::default();
        for name in names {
            fs::create_dir(dir.path().join(name)).unwrap();
            for root in [config.roots.paths[0].as_str(), ani_cli::ROOT] {
                state.series.push(SeriesRecord {
                    root: root.to_string(),
                    name: name.to_string(),
                    status: Status::InProgress,
                    current_relative_path: String::new(),
                    position_seconds: 100.0,
                    episode_number: Some(1),
                    updated_at: 1,
                    mal_episode_awareness: None,
                    season_number: None,
                });
            }
        }

        let listed = sorted_for_list(names.map(|n| overview(n, None)).to_vec());
        let listed: Vec<_> = listed.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(listed, want);

        let resumable = in_progress_series(&config, &state, None, Reach::Everything);
        let resumable: Vec<_> = resumable.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(resumable, [want, want].concat());
    }
}
