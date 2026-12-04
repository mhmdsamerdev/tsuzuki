//! Series identity and episode ordering. Pure filesystem logic: no mpv, no network.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::roots::Normalizer;

/// A series: the immediate child of a tracked root, named verbatim after its directory.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Series {
    pub name: String,
    pub path: PathBuf,
}

/// Lists the depth-1 directories of `root` as series, naturally sorted by name.
/// Symlinked directories count; loose files are ignored.
///
/// A child whose real path is in `tracked_root_real_paths` is skipped: it is its own
/// root and contributes its series independently.
#[allow(dead_code)]
pub fn series_in_root(root: &Path, tracked_root_real_paths: &[PathBuf]) -> io::Result<Vec<Series>> {
    let mut series = Vec::new();
    let mut normalizer = Normalizer::new(None);
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if is_series_dir_with(&path, tracked_root_real_paths, &mut normalizer) {
            let name = entry.file_name().to_string_lossy().into_owned();
            series.push(Series { path, name });
        }
    }
    series.sort_by(|a, b| natord::compare(&a.name, &b.name));
    Ok(series)
}

/// True for a directory (symlinks followed) that is not itself a tracked root.
pub fn is_series_dir(path: &Path, tracked_root_real_paths: &[PathBuf]) -> bool {
    is_series_dir_with(path, tracked_root_real_paths, &mut Normalizer::new(None))
}

/// [`is_series_dir`] sharing one [`Normalizer`] across many paths.
pub fn is_series_dir_with(
    path: &Path,
    tracked_root_real_paths: &[PathBuf],
    normalizer: &mut Normalizer,
) -> bool {
    is_dir_following_symlinks(path)
        && !tracked_root_real_paths.contains(&normalizer.normalize(path))
}

/// Episodes of a series in natural order: at each level, subdirectories (depth-first)
/// come before that level's own video files.
/// Only files matching `video_extensions` (case-insensitive) are listed. Symlinks are
/// followed; a directory whose real path was already visited is not entered again.
#[allow(dead_code)]
pub fn ordered_episodes(
    series_path: &Path,
    video_extensions: &[String],
) -> io::Result<Vec<PathBuf>> {
    ordered_episodes_excluding(series_path, video_extensions, &[])
}

/// Like [`ordered_episodes`], but paths in `excluded` (files or directories) are
/// dropped before sorting. Excluding a directory drops everything under it.
#[allow(dead_code)]
pub fn ordered_episodes_excluding(
    series_path: &Path,
    video_extensions: &[String],
    excluded: &[PathBuf],
) -> io::Result<Vec<PathBuf>> {
    let excluded_real: HashSet<PathBuf> = excluded
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();

    let mut episodes = Vec::new();
    let mut visited = HashSet::new();
    // Seed with the root so a symlink back to it is not walked as a second copy.
    if let Ok(real_root) = fs::canonicalize(series_path) {
        visited.insert(real_root);
    }
    walk(
        series_path,
        video_extensions,
        &excluded_real,
        &mut episodes,
        &mut visited,
    )?;
    Ok(episodes)
}

/// Real paths of the symlinked directories and files under `series_path` that
/// resolve outside `real_base`. A directory is returned whole and not entered,
/// since everything below it shares its prefix; a file is returned exactly.
/// Real directories and symlinks that stay inside `real_base` are entered, and
/// a directory whose real path was already visited is not entered again.
pub fn paths_outside(series_path: &Path, real_base: &Path) -> Vec<PathBuf> {
    let mut outside = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(fs::canonicalize(series_path).unwrap_or_else(|_| series_path.to_path_buf()));
    collect_outside(series_path, real_base, &mut outside, &mut visited);
    outside
}

/// Real paths beyond `real_root` that the series of `root` reach through
/// symlinks: series folders linked out, and directories and files linked out
/// from inside any series. Children that are tracked roots are skipped, as in
/// [`series_in_root`]. Empty when `root` can't be read.
pub fn outside_targets(
    root: &Path,
    real_root: &Path,
    tracked_root_real_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let Ok(children) = series_in_root(root, tracked_root_real_paths) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for child in children {
        let real_child = fs::canonicalize(&child.path).unwrap_or_else(|_| child.path.clone());
        let base = if real_child.starts_with(real_root) {
            real_root
        } else {
            targets.push(real_child.clone());
            &real_child
        };
        targets.extend(paths_outside(&child.path, base));
    }
    targets
}

fn collect_outside(
    dir: &Path,
    real_base: &Path,
    outside: &mut Vec<PathBuf>,
    visited: &mut HashSet<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_symlink() {
            // Broken links fail to canonicalize and are skipped.
            let Ok(real) = fs::canonicalize(&path) else {
                continue;
            };
            if real.is_dir() {
                if !visited.insert(real.clone()) {
                    continue;
                }
                if real.starts_with(real_base) {
                    collect_outside(&path, real_base, outside, visited);
                } else {
                    outside.push(real);
                }
            } else if !real.starts_with(real_base) {
                outside.push(real);
            }
        } else if file_type.is_dir() {
            let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if visited.insert(real) {
                collect_outside(&path, real_base, outside, visited);
            }
        }
    }
}

fn walk(
    dir: &Path,
    video_extensions: &[String],
    excluded: &HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
    visited: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    let mut subdirs = Vec::new();
    let mut files = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Follows symlinks; broken links and unreadable entries are skipped.
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };

        // Checked on the resolved path so a symlink into excluded content is caught too.
        if !excluded.is_empty() {
            let real_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if is_excluded(&real_path, excluded) {
                continue;
            }
        }

        if metadata.is_dir() {
            subdirs.push(path);
        } else if metadata.is_file() && is_video_file(&path, video_extensions) {
            files.push(path);
        }
    }

    subdirs.sort_by(|a, b| natord::compare(&entry_name(a), &entry_name(b)));
    files.sort_by(|a, b| natord::compare(&entry_name(a), &entry_name(b)));

    for subdir in &subdirs {
        // Cycle protection; also dedupes aliases of the same real directory.
        let real_path = fs::canonicalize(subdir).unwrap_or_else(|_| subdir.clone());
        if visited.insert(real_path) {
            walk(subdir, video_extensions, excluded, out, visited)?;
        }
    }
    out.extend(files);

    Ok(())
}

/// True if `real_path` is an excluded path or lies under one.
fn is_excluded(real_path: &Path, excluded: &HashSet<PathBuf>) -> bool {
    excluded
        .iter()
        .any(|e| real_path == e || real_path.starts_with(e))
}

fn is_dir_following_symlinks(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

fn entry_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_video_file(path: &Path, video_extensions: &[String]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| video_extensions.iter().any(|v| v.eq_ignore_ascii_case(ext)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, tempdir};
    use std::time::Duration;

    type Links = &'static [(&'static str, &'static str)];
    type Strs = &'static [&'static str];

    /// Builds dirs, files and symlinks (`link -> target`) relative to a temp dir.
    /// `None` when symlinks are needed but unsupported.
    fn build(prefix: &str, dirs: Strs, files: Strs, links: Links) -> Option<TempDir> {
        if cfg!(not(unix)) && !links.is_empty() {
            return None;
        }
        let dir = tempdir().unwrap();
        let base = &dir.path().join(prefix);
        for d in dirs {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in files {
            fs::create_dir_all(base.join(f).parent().unwrap()).unwrap();
            fs::File::create(base.join(f)).unwrap();
        }
        #[cfg(unix)]
        for (link, target) in links {
            fs::create_dir_all(base.join(link).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(base.join(target), base.join(link)).unwrap();
        }
        Some(dir)
    }

    /// Canonical paths of `rels` under `base`, sorted.
    fn reals(base: &Path, rels: &[&str]) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = rels
            .iter()
            .map(|r| fs::canonicalize(base.join(r)).unwrap())
            .collect();
        v.sort();
        v
    }

    #[derive(Default)]
    struct SeriesCase {
        name: &'static str,
        dirs: Strs,
        files: Strs,
        links: Links,
        root: &'static str,
        tracked: Strs,
        want: Strs,
    }

    #[test]
    fn series_in_root_layouts_list_expected_series() {
        const REWATCH: Strs = &["Anime/Monster", "Anime/Rewatches/Monster"];
        let cases = [
            SeriesCase {
                name: "depth-1 dirs verbatim, loose files ignored",
                dirs: &["Anime/Monster", "Anime/One Piece"],
                files: &["Anime/readme.txt"],
                root: "Anime",
                want: &["Monster", "One Piece"],
                ..Default::default()
            },
            SeriesCase {
                name: "unpadded numbers sort naturally",
                dirs: &["Anime/Show 10", "Anime/Show 2", "Anime/Show 1"],
                root: "Anime",
                want: &["Show 1", "Show 2", "Show 10"],
                ..Default::default()
            },
            SeriesCase {
                name: "nested dir not tracked is a series",
                dirs: REWATCH,
                root: "Anime",
                want: &["Monster", "Rewatches"],
                ..Default::default()
            },
            SeriesCase {
                name: "nested dir tracked as a root is skipped by the parent",
                dirs: REWATCH,
                root: "Anime",
                tracked: &["Anime", "Anime/Rewatches"],
                want: &["Monster"],
                ..Default::default()
            },
            SeriesCase {
                name: "nested tracked root lists its own series",
                dirs: REWATCH,
                root: "Anime/Rewatches",
                tracked: &["Anime", "Anime/Rewatches"],
                want: &["Monster"],
                ..Default::default()
            },
            SeriesCase {
                name: "symlinked dir is a series",
                dirs: &["Anime", "storage/Monster"],
                links: &[("Anime/Monster", "storage/Monster")],
                root: "Anime",
                want: &["Monster"],
                ..Default::default()
            },
            SeriesCase {
                name: "symlink to a tracked root is skipped",
                dirs: &["Anime/Show", "other"],
                links: &[("Anime/Alias", "other")],
                root: "Anime",
                tracked: &["other"],
                want: &["Show"],
                ..Default::default()
            },
        ];
        for c in cases {
            let Some(dir) = build("", c.dirs, c.files, c.links) else {
                continue;
            };
            let base = dir.path();
            let want: Vec<Series> = c
                .want
                .iter()
                .map(|n| Series {
                    name: n.to_string(),
                    path: base.join(c.root).join(n),
                })
                .collect();
            let got = series_in_root(&base.join(c.root), &reals(base, c.tracked)).unwrap();
            assert_eq!(got, want, "{}", c.name);
        }
    }

    #[test]
    fn is_series_dir_decides_per_path_kind() {
        let dir = build("", &["plain", "root"], &["file.mkv"], &[("link", "root")]);
        let Some(dir) = dir else { return };
        let base = dir.path();
        let tracked = reals(base, &["root"]);
        let cases = [
            ("plain", true),
            ("root", false),
            ("link", false),
            ("file.mkv", false),
            ("missing", false),
        ];
        for (rel, want) in cases {
            assert_eq!(is_series_dir(&base.join(rel), &tracked), want, "{rel}");
        }
    }

    /// Runs the walk on a thread so a symlink cycle fails instead of hanging.
    fn walk(series: &Path, exts: &[&str], excluded: Vec<PathBuf>) -> Vec<PathBuf> {
        let (tx, rx) = std::sync::mpsc::channel();
        let series = series.to_path_buf();
        let exts: Vec<String> = exts.iter().map(|e| e.to_string()).collect();
        std::thread::spawn(move || {
            let _ = tx.send(ordered_episodes_excluding(&series, &exts, &excluded));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("walk did not return: likely infinite recursion on a symlink cycle")
            .unwrap()
    }

    #[derive(Default)]
    struct EpisodeCase {
        name: &'static str,
        dirs: Strs,
        files: Strs,
        links: Links,
        exts: Strs,
        excluded: Strs,
        /// Relative to `Show`.
        want: Strs,
    }

    const VIDEO: Strs = &["mkv", "mp4", "avi"];

    #[test]
    fn ordered_episodes_layouts_list_expected_order() {
        let cases = [
            EpisodeCase {
                name: "season dirs in natural order",
                files: &["Season 2/e1.mkv", "Season 1/e2.mkv", "Season 1/e1.mkv"],
                exts: VIDEO,
                want: &["Season 1/e1.mkv", "Season 1/e2.mkv", "Season 2/e1.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "non-numeric names alphabetical, numbering gaps kept",
                files: &["beta.mkv", "alpha.mkv", "ep05.mkv", "ep03.mkv"],
                exts: VIDEO,
                want: &["alpha.mkv", "beta.mkv", "ep03.mkv", "ep05.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "sidecars and non-video files are not episodes; extension case ignored",
                files: &["ep01.MKV", "ep01.srt", "series.nfo", "cover.jpg"],
                exts: VIDEO,
                want: &["ep01.MKV"],
                ..Default::default()
            },
            EpisodeCase {
                name: "empty extension list matches nothing",
                files: &["ep01.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "leading dot in extension is compared literally",
                files: &["ep01.mkv"],
                exts: &[".mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "recurses deep; a dir named like a video is entered",
                files: &["A/B/C/ep01.mkv", "A/B/D/ep02.mkv", "A/ep03.mkv/n.mkv"],
                exts: VIDEO,
                want: &["A/B/C/ep01.mkv", "A/B/D/ep02.mkv", "A/ep03.mkv/n.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "directories come before loose files",
                files: &["Aaa OVA.mkv", "Season 1/e1.mkv", "Zzz OVA.mkv"],
                exts: VIDEO,
                want: &["Season 1/e1.mkv", "Aaa OVA.mkv", "Zzz OVA.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "unpadded numbers sort naturally for files and dirs",
                files: &["ep10.mkv", "ep2.mkv", "Season 10/e1.mkv", "Season 2/e1.mkv"],
                exts: VIDEO,
                want: &["Season 2/e1.mkv", "Season 10/e1.mkv", "ep2.mkv", "ep10.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "symlinked episode file is included",
                files: &["ep01.mkv", "../storage/ep02.mkv"],
                links: &[("ep02.mkv", "../storage/ep02.mkv")],
                exts: VIDEO,
                want: &["ep01.mkv", "ep02.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "symlink back to the series root terminates",
                files: &["ep01.mkv"],
                dirs: &["nested"],
                links: &[("nested/back", ".")],
                exts: VIDEO,
                want: &["ep01.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "sibling symlink cycle lists each episode once",
                files: &["a/ep01.mkv", "b/ep02.mkv"],
                links: &[("a/to_b", "b"), ("b/to_a", "a")],
                exts: VIDEO,
                want: &["a/to_b/ep02.mkv", "a/ep01.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "two aliases of one directory list it once",
                files: &["real/ep01.mkv"],
                links: &[("alias", "real")],
                exts: VIDEO,
                want: &["alias/ep01.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "excluded directory drops everything under it",
                files: &["Season 1/e1.mkv", "Specials/s1.mkv", "Specials/s2.mkv"],
                exts: VIDEO,
                excluded: &["Specials"],
                want: &["Season 1/e1.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "excluded file drops only that file",
                files: &["ep01.mkv", "stray.mkv"],
                exts: VIDEO,
                excluded: &["stray.mkv"],
                want: &["ep01.mkv"],
                ..Default::default()
            },
            EpisodeCase {
                name: "symlink inside an excluded dir is never reached",
                files: &["Real/ep02.mkv"],
                dirs: &["Specials"],
                links: &[("Specials/out", "Real")],
                exts: VIDEO,
                excluded: &["Specials"],
                want: &["Real/ep02.mkv"],
            },
            EpisodeCase {
                name: "symlink alias into excluded content is excluded",
                files: &["Specials/s1.mkv", "Season 1/e1.mkv"],
                links: &[("Season 1/alias.mkv", "Specials/s1.mkv")],
                exts: VIDEO,
                excluded: &["Specials"],
                want: &["Season 1/e1.mkv"],
                ..Default::default()
            },
        ];
        for c in cases {
            let Some(dir) = build("Show", c.dirs, c.files, c.links) else {
                continue;
            };
            let show = dir.path().join("Show");
            let excluded = c.excluded.iter().map(|e| show.join(e)).collect();
            let got: Vec<String> = walk(&show, c.exts, excluded)
                .iter()
                .map(|p| {
                    p.strip_prefix(&show)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            assert_eq!(got, c.want, "{}", c.name);
        }
    }

    #[derive(Default)]
    struct OutsideCase {
        name: &'static str,
        dirs: Strs,
        files: Strs,
        links: Links,
        series: &'static str,
        /// Expected real paths; the base is always `tv`.
        want: Strs,
    }

    #[test]
    fn paths_outside_layouts_list_expected_targets() {
        let cases = [
            OutsideCase {
                name: "symlinked dirs at any depth, cycles terminate, real subfolder stays inside",
                dirs: &["tv/Lupin/extras", "storage/S02", "storage/S03"],
                links: &[
                    ("tv/Lupin/S02", "storage/S02"),
                    ("tv/Lupin/extras/S03", "storage/S03"),
                    ("tv/Lupin/extras/loop", "tv/Lupin"),
                    ("storage/S02/back", "tv/Lupin"),
                ],
                series: "tv/Lupin",
                want: &["storage/S02", "storage/S03"],
                ..Default::default()
            },
            OutsideCase {
                name: "only inside dirs gives none",
                dirs: &["tv/Show/S01"],
                series: "tv/Show",
                ..Default::default()
            },
            OutsideCase {
                name: "missing series gives none",
                dirs: &["tv"],
                series: "tv/missing",
                ..Default::default()
            },
            OutsideCase {
                name: "symlinked files exact; regular, inside and broken ones skipped",
                files: &[
                    "tv/Show/S01/in.mkv",
                    "tv/Show/reg.mkv",
                    "storage/e1.mkv",
                    "storage/e2.mkv",
                ],
                links: &[
                    ("tv/Show/e1.mkv", "storage/e1.mkv"),
                    ("tv/Show/S01/e2.mkv", "storage/e2.mkv"),
                    ("tv/Show/alias.mkv", "tv/Show/S01/in.mkv"),
                    ("tv/Show/broken.mkv", "storage/none.mkv"),
                ],
                series: "tv/Show",
                want: &["storage/e1.mkv", "storage/e2.mkv"],
                ..Default::default()
            },
        ];
        for c in cases {
            let Some(dir) = build("", c.dirs, c.files, c.links) else {
                continue;
            };
            let base = dir.path();
            let mut got = paths_outside(&base.join(c.series), &reals(base, &["tv"])[0]);
            got.sort();
            assert_eq!(got, reals(base, c.want), "{}", c.name);
        }
    }

    #[test]
    fn outside_targets_collects_links_beyond_root_per_series() {
        // A series symlinked out whose season link points elsewhere again, an episode
        // link, an all-inside series, and a child that is itself a tracked root.
        let dir = build(
            "",
            &["tv", "storage/Linked", "elsewhere/S02", "other"],
            &["storage/e1.mkv", "tv/Plain/e2.mkv", "tv/Inside/e1.mkv"],
            &[
                ("tv/Linked", "storage/Linked"),
                ("storage/Linked/S02", "elsewhere/S02"),
                ("tv/Plain/e1.mkv", "storage/e1.mkv"),
                ("tv/OtherRoot", "other"),
            ],
        );
        let Some(dir) = dir else { return };
        let base = dir.path();
        let root = reals(base, &["tv"]).remove(0);
        let tracked = reals(base, &["tv", "other"]);
        let mut got = outside_targets(&base.join("tv"), &root, &tracked);
        got.sort();
        let want = reals(base, &["storage/Linked", "elsewhere/S02", "storage/e1.mkv"]);
        assert_eq!(got, want);

        // An unreadable root yields nothing.
        let missing = base.join("gone");
        assert_eq!(
            outside_targets(&missing, &missing, &[]),
            Vec::<PathBuf>::new()
        );
    }
}
