//! Reads the mpv mpv script's log directory, tsuzuki's only view of mpv.
//!
//! `contrib/mpv/tsuzuki.lua` atomically writes one text file per played path
//! to `$XDG_DATA_HOME/tsuzuki/mpv-log`, named by an 8-hex-char djb2 hash of
//! the path:
//!
//! ```text
//! # <original path>
//! duration=<float or empty>
//! position=<float or empty>
//! reason=<eof|stop|quit|error|redirect|unknown>
//! ```
//!
//! The comment-line path is the identity check; the hash is never trusted.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::roots::{Normalizer, expand_tilde, normalize};
use crate::series;

/// A script-log directory besides the native one, tagged with the OS it
/// applies to (`std::env::consts::OS`).
struct FlatpakCandidate {
    os: &'static str,
    /// Joined onto the user's home directory.
    relative: &'static str,
}

/// Flatpak mpv runs with `XDG_DATA_HOME` set to its per-app data dir, so the
/// script logs here instead of the native path. Linux-only; Snap isn't
/// supported (see `mpv`).
const FLATPAK_CANDIDATES: &[FlatpakCandidate] = &[FlatpakCandidate {
    os: "linux",
    relative: ".var/app/io.mpv.Mpv/data/tsuzuki/mpv-log",
}];

/// One parsed script-log entry under a tracked root.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptLogEntry {
    /// The file the entry is for, as written in the comment line.
    pub source_path: PathBuf,
    /// `None` when the `duration=` line was empty.
    pub duration: Option<f64>,
    /// `None` when the `position=` line was empty.
    pub position: Option<f64>,
    /// One of `eof`/`stop`/`quit`/`error`/`unknown`; redirects never get an entry.
    pub reason: String,
    /// The `title=` line: mpv's media title, written for stream URLs only.
    pub title: Option<String>,
    /// The entry file's mtime: when playback of this file last ended.
    pub mtime: SystemTime,
}

/// Native `$XDG_DATA_HOME/tsuzuki/mpv-log`, next to `state.toml`. Correct for
/// native mpv, not Flatpak (see [`mpv_log_dirs`]).
fn native_mpv_log_dir() -> io::Result<PathBuf> {
    let base = dirs::data_dir().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "could not resolve data directory")
    })?;
    Ok(base.join("tsuzuki").join("mpv-log"))
}

/// Every directory that might hold script-log entries: the native one (if
/// it resolves) plus the Flatpak remap when `home` is known. Independent of
/// the mpv target on purpose, so entries from any mpv the user ran are read.
pub fn mpv_log_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(native) = native_mpv_log_dir() {
        dirs.push(native);
    }
    if let Some(home) = home {
        dirs.extend(
            FLATPAK_CANDIDATES
                .iter()
                .filter(|c| c.os == std::env::consts::OS)
                .map(|c| home.join(c.relative)),
        );
    }
    dirs
}

/// Parses one entry file. `None` for `reason=redirect` entries and for
/// malformed ones (missing or empty path line, missing `reason=`, unparseable
/// `duration=`/`position=`, unreadable mtime).
fn parse_entry_file(path: &Path) -> Option<ScriptLogEntry> {
    let mut file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    // One exact-size read: `read_to_string` would add a seek, a stat and an EOF read.
    let mut bytes = vec![0; usize::try_from(metadata.len()).ok()?];
    io::Read::read_exact(&mut file, &mut bytes).ok()?;
    let contents = String::from_utf8(bytes).ok()?;
    let mut lines = contents.lines();

    let first_line = lines.next()?;
    let source_str = first_line.strip_prefix("# ")?;
    if source_str.is_empty() {
        return None;
    }
    let source_path = PathBuf::from(source_str);

    let mut duration: Option<f64> = None;
    let mut position: Option<f64> = None;
    let mut reason: Option<String> = None;
    let mut title: Option<String> = None;

    for line in lines {
        if let Some(rest) = line.strip_prefix("duration=") {
            if !rest.is_empty() {
                duration = Some(rest.trim().parse::<f64>().ok()?);
            }
        } else if let Some(rest) = line.strip_prefix("position=") {
            if !rest.is_empty() {
                position = Some(rest.trim().parse::<f64>().ok()?);
            }
        } else if let Some(rest) = line.strip_prefix("title=") {
            if !rest.is_empty() {
                title = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("reason=") {
            reason = Some(rest.trim().to_string());
        }
    }

    let reason = reason?;
    if reason.is_empty() || reason == "redirect" {
        return None;
    }

    let mtime = metadata.modified().ok()?;

    Some(ScriptLogEntry {
        source_path,
        duration,
        position,
        reason,
        title,
        mtime,
    })
}

/// What one pass over the script-log directories yields.
pub(crate) struct ScriptLogScan {
    /// Local-file entries under a tracked root, keyed by canonical path.
    pub files: BTreeMap<PathBuf, ScriptLogEntry>,
    /// Stream entries (those with a `title=` line), the freshest per title.
    pub streams: Vec<ScriptLogEntry>,
}

/// Parses every entry file in `dirs`, drops redirects and malformed files,
/// keeps the freshest entry per source path, and filters to entries under
/// `tracked_roots`. Keyed by the source path's canonical form, resolved once
/// here. Missing directories are skipped.
#[cfg(test)]
pub fn scan_script_log(
    dirs: &[PathBuf],
    tracked_roots: &[String],
    home: Option<&Path>,
) -> BTreeMap<PathBuf, ScriptLogEntry> {
    scan_script_log_full(
        dirs,
        &resolve_roots(
            tracked_roots,
            &crate::config::Config::default().roots.video_extensions,
            home,
        ),
        home,
        &|_| true,
    )
    .files
}

/// [`scan_script_log`] against roots the caller already resolved, also
/// returning the stream entries. A file entry `keep` rejects is dropped before
/// any disk lookup of its path.
pub(crate) fn scan_script_log_full(
    dirs: &[PathBuf],
    resolved: &[ResolvedRoot],
    home: Option<&Path>,
    keep: &(dyn Fn(&ScriptLogEntry) -> bool + Sync),
) -> ScriptLogScan {
    let paths: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|read_dir| read_dir.flatten().map(|entry| entry.path()))
        .collect();

    let mut files = Vec::new();
    let mut streams = Vec::new();
    for (key, entry) in read_entries(&paths, resolved, home, keep) {
        match key {
            Some(key) => files.push((key, entry)),
            None => streams.push(entry),
        }
    }

    let mut files = merge_freshest_wins(files);
    files.retain(|real_source, entry| {
        logged_series(resolved, &entry.source_path).is_some()
            || is_under_a_tracked_root(real_source, resolved)
    });
    ScriptLogScan {
        files,
        streams: merge_streams_freshest_wins(streams),
    }
}

/// A tracked root resolved once per run, so matching log entries never
/// rescans the root.
pub(crate) struct ResolvedRoot {
    /// The root as stored in `config.toml`.
    pub root: String,
    /// The root with `~` expanded, symlinks not resolved: the prefix a logged
    /// path carries.
    pub expanded_root: PathBuf,
    pub real_root: PathBuf,
    outside_children: std::sync::OnceLock<Vec<(String, PathBuf)>>,
    link_targets: std::sync::OnceLock<Vec<(String, PathBuf)>>,
    tracked_real_roots: std::sync::Arc<Vec<PathBuf>>,
    video_extensions: std::sync::Arc<Vec<String>>,
    home: Option<PathBuf>,
}

impl ResolvedRoot {
    /// `(series name, where it points)` for the root's symlinked children, read from the links alone
    /// and cleaned of `.` and `..` without touching the target's disk. Only a
    /// hint for [`may_belong_to_a_root`]: a link through another symlink can
    /// still resolve elsewhere, which `outside_children` settles exactly.
    fn link_targets(&self) -> &[(String, PathBuf)] {
        self.link_targets.get_or_init(|| {
            let Ok(entries) = fs::read_dir(&self.expanded_root) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
                .filter_map(|e| {
                    let target = fs::read_link(e.path()).ok()?;
                    let name = e.file_name().to_string_lossy().into_owned();
                    Some((name, lexically_clean(&self.expanded_root.join(target))))
                })
                .collect()
        })
    }

    /// `(series name, canonical series path)` for series folders that resolve
    /// outside `real_root` (symlinked out): the only ones a prefix match on
    /// `real_root` can't see. Empty when the root can't be read. Looked up on
    /// first use: it stats every symlink target, which wakes a sleeping drive,
    /// and most runs never need it.
    pub fn outside_children(&self) -> &[(String, PathBuf)] {
        self.outside_children.get_or_init(|| {
            let mut normalizer = Normalizer::new(self.home.as_deref());
            series::series_in_root(
                &self.expanded_root,
                &self.tracked_real_roots,
                &self.video_extensions,
            )
            .map(|list| {
                list.into_iter()
                    .map(|child| {
                        let real_child = normalizer.normalize(&child.path);
                        (child.name, real_child)
                    })
                    .filter(|(_, real_child)| !real_child.starts_with(&self.real_root))
                    .collect()
            })
            .unwrap_or_default()
        })
    }
}

/// Resolves every tracked root and its series folders.
pub(crate) fn resolve_roots(
    tracked_roots: &[String],
    video_extensions: &[String],
    home: Option<&Path>,
) -> Vec<ResolvedRoot> {
    let tracked_root_real_paths: Vec<_> = tracked_roots
        .iter()
        .map(|r| normalize(Path::new(r), home))
        .collect();

    let tracked_real_roots = std::sync::Arc::new(tracked_root_real_paths);
    let video_extensions = std::sync::Arc::new(video_extensions.to_vec());
    tracked_roots
        .iter()
        .zip(tracked_real_roots.iter())
        .map(|(root, real_root)| ResolvedRoot {
            root: root.clone(),
            expanded_root: expand_tilde(Path::new(root), home),
            real_root: real_root.clone(),
            outside_children: std::sync::OnceLock::new(),
            link_targets: std::sync::OnceLock::new(),
            tracked_real_roots: tracked_real_roots.clone(),
            video_extensions: video_extensions.clone(),
            home: home.map(Path::to_path_buf),
        })
        .collect()
}

/// True when `parts`, a path below a series' parent, reaches `depth` components
/// or is a lone video file name: a loose video is a series of its own.
fn names_series(parts: &[Component], depth: usize, video_extensions: &[String]) -> bool {
    parts.len() >= depth
        || (parts.len() == 1
            && series::is_video_file(Path::new(parts[0].as_os_str()), video_extensions))
}

/// The `(root, series name)` a logged path belongs to by where it sits under a
/// tracked root as typed, before symlinks resolve. It catches files reached
/// through symlinks below the series folder, which resolve outside every root.
/// The series name is the depth-1 directory, or the file itself for a loose
/// video; the match is a claim only, since reconcile still requires the file in
/// that series' own walk. The most specific root wins. Paths with `..`, or with
/// neither a directory nor a video file directly under the root, never match.
pub(crate) fn logged_series(resolved: &[ResolvedRoot], logged: &Path) -> Option<(String, String)> {
    let mut best: Option<(&ResolvedRoot, String)> = None;
    for r in resolved {
        let Ok(rel) = logged.strip_prefix(&r.expanded_root) else {
            continue;
        };
        let parts: Vec<_> = rel.components().collect();
        if !names_series(&parts, 2, &r.video_extensions)
            || !parts.iter().all(|c| matches!(c, Component::Normal(_)))
        {
            continue;
        }
        let name = parts[0].as_os_str().to_string_lossy().into_owned();
        let more_specific = best.as_ref().is_none_or(|(b, _)| {
            r.expanded_root.as_os_str().len() > b.expanded_root.as_os_str().len()
        });
        if more_specific {
            best = Some((r, name));
        }
    }
    best.map(|(r, name)| (r.root.clone(), name))
}

/// [`logged_series`], else the series a path logged by its real location sits
/// in: under a root's real path, or under where one of its symlinked series
/// points. Judged from the path alone, longest match first; `None` when no
/// match is certain.
pub(crate) fn textual_series(resolved: &[ResolvedRoot], logged: &Path) -> Option<(String, String)> {
    if let Some(found) = logged_series(resolved, logged) {
        return Some(found);
    }
    let mut best: Option<(usize, String, String)> = None;
    // `depth`: path components needed below `prefix` to name a file in a series.
    let mut consider = |prefix: &Path, root: &ResolvedRoot, name: Option<&str>, depth: usize| {
        let Ok(rel) = logged.strip_prefix(prefix) else {
            return;
        };
        let parts: Vec<_> = rel.components().collect();
        if !names_series(&parts, depth, &root.video_extensions)
            || !parts.iter().all(|c| matches!(c, Component::Normal(_)))
        {
            return;
        }
        let name = name.map_or_else(
            || parts[0].as_os_str().to_string_lossy().into_owned(),
            str::to_string,
        );
        let len = prefix.as_os_str().len();
        if best.as_ref().is_none_or(|(b, _, _)| len > *b) {
            best = Some((len, root.root.clone(), name));
        }
    };
    for r in resolved {
        consider(&r.real_root, r, None, 2);
        for (name, target) in r.link_targets() {
            consider(target, r, Some(name), 1);
        }
    }
    best.map(|(_, root, name)| (root, name))
}

/// True if the canonical `real_source` is under any tracked root. Tries a
/// whole-root prefix match first, then falls back to the series folders
/// symlinked outside the root, whose entries the prefix match never sees.
pub(crate) fn is_under_a_tracked_root(real_source: &Path, resolved: &[ResolvedRoot]) -> bool {
    // Every root's own prefix first: `outside_children` stats link targets.
    resolved
        .iter()
        .any(|r| real_source.starts_with(&r.real_root))
        || resolved.iter().any(|r| {
            r.outside_children()
                .iter()
                .any(|(_, real_child)| real_source.starts_with(real_child))
        })
}

/// Keeps one entry per canonical source path: the one whose file has the
/// newest mtime.
fn merge_freshest_wins(
    entries: Vec<(PathBuf, ScriptLogEntry)>,
) -> BTreeMap<PathBuf, ScriptLogEntry> {
    let mut by_path: BTreeMap<PathBuf, ScriptLogEntry> = BTreeMap::new();
    for (key, entry) in entries {
        match by_path.get(&key) {
            Some(existing)
                if (existing.mtime, &existing.source_path) >= (entry.mtime, &entry.source_path) => {
            }
            _ => {
                by_path.insert(key, entry);
            }
        }
    }
    by_path
}

/// Entry files below this count are read on the calling thread.
const PARALLEL_READ_MIN: usize = 128;
/// Reads wait on the disk, not the CPU, so this doesn't follow the core count.
const READ_THREADS: usize = 8;

/// `path` without `.` components and with each `..` cancelling the component before it.
fn lexically_clean(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !clean.pop() {
                    clean.push(component);
                }
            }
            other => clean.push(other),
        }
    }
    clean
}

/// Whether a logged file could belong to a tracked root, judged by its path
/// alone, with no disk access to the series: it sits under a root as typed,
/// under a root's real path, or under where a symlinked series folder points. A path with
/// `.` or `..` can lead anywhere, so it always counts. Anything else, even
/// reached through a symlink into a root, is not followed.
fn may_belong_to_a_root(logged: &Path, resolved: &[ResolvedRoot]) -> bool {
    if logged
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return true;
    }
    resolved
        .iter()
        .any(|r| logged.starts_with(&r.expanded_root) || logged.starts_with(&r.real_root))
        || resolved
            .iter()
            .any(|r| r.link_targets().iter().any(|(_, t)| logged.starts_with(t)))
}

/// Parses each entry file; a stream entry (with a title) comes back with no
/// key, a file entry with its canonical source path. Before any disk lookup of
/// a file entry's path it is dropped if it is not the freshest for its logged
/// path, if `keep` rejects it, or if it can't belong to a root: a library on a
/// spun-down HDD would otherwise wake for every file ever played. Large logs
/// are split across threads: a cold disk serves overlapping small reads far
/// faster than one after another.
fn read_entries(
    paths: &[PathBuf],
    resolved: &[ResolvedRoot],
    home: Option<&Path>,
    keep: &(dyn Fn(&ScriptLogEntry) -> bool + Sync),
) -> Vec<(Option<PathBuf>, ScriptLogEntry)> {
    let parsed = in_chunks(paths, |chunk| {
        chunk
            .iter()
            .filter_map(|path| parse_entry_file(path))
            .collect()
    });

    let mut newest: HashMap<&OsStr, SystemTime> = HashMap::new();
    for entry in parsed.iter().filter(|e| e.title.is_none()) {
        let slot = newest
            .entry(entry.source_path.as_os_str())
            .or_insert(entry.mtime);
        *slot = (*slot).max(entry.mtime);
    }
    let (streams, files): (Vec<_>, Vec<_>) = parsed.iter().partition(|e| e.title.is_some());
    let files: Vec<&ScriptLogEntry> = files
        .into_iter()
        .filter(|e| newest[e.source_path.as_os_str()] == e.mtime)
        .collect();

    let mut keyed = in_chunks(&files, |chunk| {
        let mut normalizer = Normalizer::new(home);
        chunk
            .iter()
            .filter_map(|entry| {
                let logged = expand_tilde(&entry.source_path, home);
                if !may_belong_to_a_root(&logged, resolved) || !keep(entry) {
                    return None;
                }
                Some((Some(normalizer.normalize(&logged)), (*entry).clone()))
            })
            .collect()
    });
    keyed.extend(streams.into_iter().map(|e| (None, e.clone())));
    keyed
}

/// Maps `items` through `read`, on several threads when there are many.
fn in_chunks<T: Sync, R: Send>(items: &[T], read: impl Fn(&[T]) -> Vec<R> + Sync) -> Vec<R> {
    if items.len() < PARALLEL_READ_MIN {
        return read(items);
    }
    let chunk_size = items.len().div_ceil(READ_THREADS);
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(|| read(chunk)))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Keeps one stream entry per title: the one whose file has the newest mtime.
/// Equal mtimes go to the greater source path, so the choice never depends on
/// the order the log directories were read.
fn merge_streams_freshest_wins(entries: Vec<ScriptLogEntry>) -> Vec<ScriptLogEntry> {
    let mut by_title: BTreeMap<String, ScriptLogEntry> = BTreeMap::new();
    for entry in entries {
        let Some(title) = entry.title.clone() else {
            continue;
        };
        match by_title.get(&title) {
            Some(existing)
                if (existing.mtime, &existing.source_path) >= (entry.mtime, &entry.source_path) => {
            }
            _ => {
                by_title.insert(title, entry);
            }
        }
    }
    by_title.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, tempdir};
    use std::fs::File;
    use std::time::Duration;

    /// A second-aligned mtime, `secs` after a fixed base.
    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    fn write(path: &Path, text: &str, mtime: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(at(mtime)).unwrap();
    }

    /// A temp dir holding empty `touch` files and `(target, link)` symlinks,
    /// all relative to it.
    fn layout(touch: &[&str], links: &[(&str, &str)]) -> TempDir {
        let dir = tempdir().unwrap();
        for rel in touch {
            write(&dir.path().join(rel), "", 0);
        }
        for (target, link) in links {
            let link = dir.path().join(link);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(dir.path().join(target), link).unwrap();
        }
        dir
    }

    fn roots_in(dir: &TempDir, roots: &[&str]) -> Vec<String> {
        let abs = |r: &&str| dir.path().join(r).to_string_lossy().into_owned();
        roots.iter().map(abs).collect()
    }

    #[derive(Default)]
    struct Fields {
        duration: Option<f64>,
        position: Option<f64>,
        reason: &'static str,
        title: Option<&'static str>,
    }

    struct ParseCase {
        name: &'static str,
        /// The lines after the path line.
        tail: &'static str,
        want: Option<Fields>,
    }

    #[test]
    fn parse_entry_file_reads_fields_and_skips_redirect_and_malformed() {
        let cases = [
            ParseCase {
                name: "full",
                tail: "duration=1420.5\nposition=1418.25\nreason=eof",
                want: Some(Fields {
                    duration: Some(1420.5),
                    position: Some(1418.25),
                    reason: "eof",
                    title: None,
                }),
            },
            ParseCase {
                name: "empty_values_are_none",
                tail: "duration=\nposition=\nreason=quit",
                want: Some(Fields {
                    reason: "quit",
                    ..Default::default()
                }),
            },
            ParseCase {
                name: "title_kept_verbatim",
                tail: "title=Blue Lock Episode 9\nreason=quit",
                want: Some(Fields {
                    reason: "quit",
                    title: Some("Blue Lock Episode 9"),
                    ..Default::default()
                }),
            },
            ParseCase {
                name: "empty_title_is_none",
                tail: "title=\nreason=quit",
                want: Some(Fields {
                    reason: "quit",
                    ..Default::default()
                }),
            },
        ];
        let dir = tempdir().unwrap();
        for case in cases {
            let path = dir.path().join(case.name);
            write(&path, &format!("# /a/ep.mkv\n{}\n", case.tail), 0);
            let want = case.want.map(|f| ScriptLogEntry {
                source_path: PathBuf::from("/a/ep.mkv"),
                duration: f.duration,
                position: f.position,
                reason: f.reason.to_string(),
                title: f.title.map(String::from),
                mtime: at(0),
            });
            assert_eq!(parse_entry_file(&path), want, "{}", case.name);
        }
        // Redirect and malformed entries yield nothing.
        for (name, text) in [
            ("redirect", "# /a/ep.mkv\nposition=9.0\nreason=redirect\n"),
            (
                "missing_reason",
                "# /a/ep.mkv\nduration=5.0\nposition=5.0\n",
            ),
            ("empty_reason", "# /a/ep.mkv\nreason=\n"),
            ("bad_duration", "# /a/ep.mkv\nduration=nope\nreason=eof\n"),
            ("bad_position", "# /a/ep.mkv\nposition=abc\nreason=eof\n"),
            ("no_comment", "garbage\nreason=eof\n"),
            ("empty_path", "# \nreason=eof\n"),
        ] {
            let path = dir.path().join(name);
            write(&path, text, 0);
            assert_eq!(parse_entry_file(&path), None, "{name}");
        }
    }

    /// A local-file quit entry for `src` under the temp dir (`@`).
    fn q(src: &str, pos: &str) -> String {
        format!("# @/{src}\nduration=\nposition={pos}\nreason=quit\n")
    }

    /// A stream entry.
    fn st(url: &str, title: &str, pos: &str, reason: &str) -> String {
        format!("# {url}\ntitle={title}\nposition={pos}\nreason={reason}\n")
    }

    #[derive(Default)]
    struct ScanCase {
        name: &'static str,
        touch: &'static [&'static str],
        /// `(target, link)`.
        links: &'static [(&'static str, &'static str)],
        roots: &'static [&'static str],
        /// `(log dir, file name, text, mtime)`.
        logged: Vec<(&'static str, &'static str, String, u64)>,
        /// `(canonical key, source path, position, mtime)`, relative to the temp dir.
        files: &'static [(&'static str, &'static str, Option<f64>, u64)],
        /// `(title, source, position)`, ordered by title.
        streams: &'static [(&'static str, &'static str, Option<f64>)],
    }

    #[test]
    fn scan_script_log_full_keeps_tracked_entries_and_the_freshest_per_path_and_title() {
        const EP1: &str = "Anime/Show/ep01.mkv";
        const EP_Y: &str = "Anime/Show/y.mkv";
        let cases = [
            // a malformed or redirect file must not abort the scan or survive it
            ScanCase {
                name: "bad_entries_skipped_valid_kept",
                touch: &[EP1],
                roots: &["Anime"],
                logged: vec![
                    ("log", "ok", q(EP1, "990.0"), 0),
                    ("log", "bad", "garbage\n".into(), 0),
                    (
                        "log",
                        "rd",
                        "# @/Anime/Show/ep02.mkv\nreason=redirect\n".into(),
                        0,
                    ),
                ],
                files: &[(EP1, EP1, Some(990.0), 0)],
                ..Default::default()
            },
            ScanCase {
                name: "outside_every_root_dropped_incl_prefix_sibling",
                touch: &[EP1, "Anime2/Show/ep01.mkv"],
                roots: &["Anime"],
                logged: vec![
                    ("log", "a", q("Elsewhere/clip.mkv", "1.0"), 0),
                    ("log", "b", q("Anime2/Show/ep01.mkv", "1.0"), 0),
                ],
                ..Default::default()
            },
            // a symlink outside every root is never followed into one
            ScanCase {
                name: "symlink_from_outside_into_a_root_not_followed",
                touch: &[EP1],
                links: &[(EP1, "Elsewhere/link.mkv")],
                roots: &["Anime"],
                logged: vec![("log", "a", q("Elsewhere/link.mkv", "1.0"), 0)],
                ..Default::default()
            },
            // `..` can lead into a root from anywhere, so it is resolved
            ScanCase {
                name: "dotdot_path_into_a_root_resolved",
                touch: &[EP1, "Elsewhere/x.mkv"],
                roots: &["Anime"],
                logged: vec![("log", "a", q("Elsewhere/../Anime/Show/ep01.mkv", "5.0"), 0)],
                files: &[(EP1, "Elsewhere/../Anime/Show/ep01.mkv", Some(5.0), 0)],
                ..Default::default()
            },
            // a fresher duplicate of x must not drop the undisputed y
            ScanCase {
                name: "freshest_per_path_across_dirs",
                touch: &[EP1, EP_Y],
                roots: &["Anime"],
                logged: vec![
                    ("a", "x", q(EP1, "10.0"), 0),
                    ("a", "y", q(EP_Y, "20.0"), 0),
                    ("b", "x", q(EP1, "99.0"), 120),
                ],
                files: &[(EP1, EP1, Some(99.0), 120), (EP_Y, EP_Y, Some(20.0), 0)],
                ..Default::default()
            },
            ScanCase {
                name: "symlinked_root_and_real_path_share_one_key",
                touch: &["disk/Anime/Show/ep01.mkv"],
                links: &[("disk/Anime", "Anime")],
                roots: &["Anime"],
                logged: vec![
                    ("native", "e", q("disk/Anime/Show/ep01.mkv", "100.0"), 0),
                    ("flatpak", "e", q(EP1, "200.0"), 60),
                ],
                files: &[("disk/Anime/Show/ep01.mkv", EP1, Some(200.0), 60)],
                ..Default::default()
            },
            ScanCase {
                name: "symlinked_season_and_episode_kept_stray_dropped",
                touch: &[
                    "storage/Lupin S02/ep01.mkv",
                    "storage/ep02.mkv",
                    "storage/stray.mkv",
                ],
                links: &[
                    ("storage/Lupin S02", "tv/Lupin/Lupin S02"),
                    ("storage/ep02.mkv", "tv/Show/ep02.mkv"),
                ],
                roots: &["tv"],
                logged: vec![
                    ("log", "a", q("tv/Lupin/Lupin S02/ep01.mkv", "5.0"), 0),
                    ("log", "b", q("tv/Show/ep02.mkv", "6.0"), 0),
                    ("log", "c", q("storage/stray.mkv", "7.0"), 0),
                ],
                files: &[
                    (
                        "storage/Lupin S02/ep01.mkv",
                        "tv/Lupin/Lupin S02/ep01.mkv",
                        Some(5.0),
                        0,
                    ),
                    ("storage/ep02.mkv", "tv/Show/ep02.mkv", Some(6.0), 0),
                ],
                ..Default::default()
            },
            // the greater source path wins an mtime tie, whichever dir is read first
            ScanCase {
                name: "streams_freshest_per_title_split_from_files",
                touch: &[EP1],
                roots: &["Anime"],
                logged: vec![
                    ("native", "l", q(EP1, ""), 0),
                    (
                        "native",
                        "s9",
                        st("https://x/old", "Ep 9", "100.0", "quit"),
                        0,
                    ),
                    (
                        "flatpak",
                        "s9",
                        st("https://x/new", "Ep 9", "900.0", "quit"),
                        60,
                    ),
                    ("flatpak", "s10", st("https://x/o", "Ep 10", "", "eof"), 0),
                    ("native", "s8", st("https://x/a", "Ep 8", "1.0", "quit"), 0),
                    ("flatpak", "s8", st("https://x/b", "Ep 8", "2.0", "quit"), 0),
                ],
                files: &[(EP1, EP1, None, 0)],
                streams: &[
                    ("Ep 10", "https://x/o", None),
                    ("Ep 8", "https://x/b", Some(2.0)),
                    ("Ep 9", "https://x/new", Some(900.0)),
                ],
                ..Default::default()
            },
            ScanCase {
                name: "stream_redirect_and_malformed_skipped_good_kept",
                logged: vec![
                    ("log", "r", st("https://x/r", "Ep 1", "9.0", "redirect"), 0),
                    ("log", "m", st("https://x/m", "Ep 2", "abc", "quit"), 0),
                    ("log", "g", st("https://x/g", "Ep 3", "60.0", "quit"), 0),
                ],
                streams: &[("Ep 3", "https://x/g", Some(60.0))],
                ..Default::default()
            },
        ];
        for case in cases {
            if !cfg!(unix) && !case.links.is_empty() {
                continue;
            }
            let dir = layout(case.touch, case.links);
            let tmp = dir.path().to_string_lossy().into_owned();
            let mut log_dirs: Vec<&str> = Vec::new();
            for (d, name, text, mtime) in &case.logged {
                write(
                    &dir.path().join(d).join(name),
                    &text.replace('@', &tmp),
                    *mtime,
                );
                if !log_dirs.contains(d) {
                    log_dirs.push(d);
                }
            }
            // A missing dir is skipped wherever it sits in the read order.
            log_dirs.push("missing-log");
            let roots = roots_in(&dir, case.roots);
            let resolved = resolve_roots(
                &roots,
                &crate::config::Config::default().roots.video_extensions,
                None,
            );

            let want_files: BTreeMap<PathBuf, ScriptLogEntry> = case
                .files
                .iter()
                .map(|&(key, source, position, mtime)| {
                    let entry = ScriptLogEntry {
                        source_path: dir.path().join(source),
                        duration: None,
                        position,
                        reason: "quit".to_string(),
                        title: None,
                        mtime: at(mtime),
                    };
                    (fs::canonicalize(dir.path().join(key)).unwrap(), entry)
                })
                .collect();
            let want_streams: Vec<_> = case
                .streams
                .iter()
                .map(|&(title, url, pos)| (title.to_string(), PathBuf::from(url), pos))
                .collect();

            for reversed in [false, true] {
                let mut order: Vec<PathBuf> = log_dirs.iter().map(|d| dir.path().join(d)).collect();
                if reversed {
                    order.reverse();
                }
                let files = scan_script_log(&order, &roots, None);
                let scan = scan_script_log_full(&order, &resolved, None, &|_| true);
                let streams: Vec<_> = scan
                    .streams
                    .into_iter()
                    .map(|e| (e.title.unwrap(), e.source_path, e.position))
                    .collect();
                assert_eq!(files, want_files, "{} files reversed={reversed}", case.name);
                assert_eq!(
                    scan.files, want_files,
                    "{} full reversed={reversed}",
                    case.name
                );
                assert_eq!(
                    streams, want_streams,
                    "{} streams reversed={reversed}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn scan_script_log_full_reads_a_large_log_across_threads_like_a_small_one() {
        let episodes: Vec<String> = (0..400)
            .map(|n| format!("Anime/Show/ep{n:03}.mkv"))
            .collect();
        let touch: Vec<&str> = episodes.iter().map(String::as_str).collect();
        let dir = layout(&touch, &[]);
        let tmp = dir.path().to_string_lossy().into_owned();
        let log = dir.path().join("log");
        for (n, ep) in episodes.iter().enumerate() {
            write(
                &log.join(format!("e{n:03}")),
                &q(ep, "100.0").replace('@', &tmp),
                0,
            );
        }
        // A fresher duplicate of ep007, a stream, a redirect and a malformed file.
        write(
            &log.join("dup"),
            &q(&episodes[7], "555.0").replace('@', &tmp),
            90,
        );
        write(
            &log.join("stream"),
            &st("http://x/1", "Show 1", "5.0", "quit"),
            0,
        );
        write(&log.join("rd"), "# /x\nreason=redirect\n", 0);
        write(&log.join("bad"), "garbage\n", 0);

        let roots = roots_in(&dir, &["Anime"]);
        let scan = scan_script_log_full(
            &[log],
            &resolve_roots(
                &roots,
                &crate::config::Config::default().roots.video_extensions,
                None,
            ),
            None,
            &|_| true,
        );

        let positions: BTreeMap<PathBuf, (Option<f64>, SystemTime)> = scan
            .files
            .into_iter()
            .map(|(key, e)| (key, (e.position, e.mtime)))
            .collect();
        let want: BTreeMap<PathBuf, (Option<f64>, SystemTime)> = episodes
            .iter()
            .enumerate()
            .map(|(n, ep)| {
                let value = if n == 7 {
                    (Some(555.0), at(90))
                } else {
                    (Some(100.0), at(0))
                };
                (fs::canonicalize(dir.path().join(ep)).unwrap(), value)
            })
            .collect();
        assert_eq!(positions, want);
        assert_eq!(
            scan.streams
                .iter()
                .map(|e| e.title.clone())
                .collect::<Vec<_>>(),
            vec![Some("Show 1".to_string())]
        );
    }

    struct UnderCase {
        name: &'static str,
        touch: &'static [&'static str],
        /// `(target, link)`.
        links: &'static [(&'static str, &'static str)],
        file: &'static str,
        want: bool,
    }

    #[test]
    fn is_under_a_tracked_root_matches_by_prefix_or_symlinked_series() {
        let cases = [
            UnderCase {
                name: "sibling_prefix_rejected",
                touch: &["Anime2/S/e.mkv"],
                links: &[],
                file: "Anime2/S/e.mkv",
                want: false,
            },
            // neither the root nor the file exists on disk
            UnderCase {
                name: "missing_paths_match_by_prefix",
                touch: &[],
                links: &[],
                file: "Anime/S/e.mkv",
                want: true,
            },
            // the file resolves outside the root, so only the series fallback matches
            UnderCase {
                name: "symlinked_series_folder",
                touch: &["real/S/e.mkv"],
                links: &[("real/S", "Anime/S")],
                file: "Anime/S/e.mkv",
                want: true,
            },
        ];
        for case in cases {
            if !cfg!(unix) && !case.links.is_empty() {
                continue;
            }
            let dir = layout(case.touch, case.links);
            let resolved = resolve_roots(
                &roots_in(&dir, &["Anime"]),
                &crate::config::Config::default().roots.video_extensions,
                None,
            );
            let real = normalize(&dir.path().join(case.file), None);
            assert_eq!(
                is_under_a_tracked_root(&real, &resolved),
                case.want,
                "{}",
                case.name
            );
        }
    }

    struct SeriesCase {
        name: &'static str,
        roots: &'static [&'static str],
        logged: &'static str,
        /// `(root as typed, series)`.
        want: Option<(&'static str, &'static str)>,
    }

    #[test]
    fn logged_series_names_the_depth_one_dir_under_the_most_specific_root() {
        let cases = [
            SeriesCase {
                name: "outer",
                roots: &["/m/A", "/m/A/R"],
                logged: "/m/A/Lupin/S02/e.mkv",
                want: Some(("/m/A", "Lupin")),
            },
            SeriesCase {
                name: "nested_wins",
                roots: &["/m/A", "/m/A/R"],
                logged: "/m/A/R/Monster/e.mkv",
                want: Some(("/m/A/R", "Monster")),
            },
            SeriesCase {
                name: "loose_video_is_its_own_series",
                roots: &["/m/A"],
                logged: "/m/A/loose.mkv",
                want: Some(("/m/A", "loose.mkv")),
            },
            SeriesCase {
                name: "loose_non_video_file",
                roots: &["/m/A"],
                logged: "/m/A/readme.txt",
                want: None,
            },
            SeriesCase {
                name: "dotdot_out",
                roots: &["/m/A"],
                logged: "/m/A/../O/e.mkv",
                want: None,
            },
            SeriesCase {
                name: "dotdot_inside",
                roots: &["/m/A"],
                logged: "/m/A/S/../e.mkv",
                want: None,
            },
            SeriesCase {
                name: "prefix_sibling",
                roots: &["/m/A"],
                logged: "/m/A2/S/e.mkv",
                want: None,
            },
            SeriesCase {
                name: "first_spelling_wins",
                roots: &["~/A", "/home/u/A"],
                logged: "/home/u/A/S/e.mkv",
                want: Some(("~/A", "S")),
            },
            SeriesCase {
                name: "tilde_trailing_slash",
                roots: &["~/A/"],
                logged: "/home/u/A/S/e.mkv",
                want: Some(("~/A/", "S")),
            },
        ];
        for case in cases {
            let roots: Vec<String> = case.roots.iter().map(|r| r.to_string()).collect();
            let resolved = resolve_roots(
                &roots,
                &crate::config::Config::default().roots.video_extensions,
                Some(Path::new("/home/u")),
            );
            let want = case
                .want
                .map(|(root, series)| (root.to_string(), series.to_string()));
            assert_eq!(
                logged_series(&resolved, Path::new(case.logged)),
                want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn mpv_log_dirs_lists_native_and_the_flatpak_remap_only_when_home_is_known() {
        // Flatpak mpv writes under its own XDG_DATA_HOME, so its dir is listed
        // whenever home is known, even if the native dir fails to resolve.
        let native: Vec<PathBuf> = dirs::data_dir()
            .map(|d| d.join("tsuzuki").join("mpv-log"))
            .into_iter()
            .collect();
        assert_eq!(mpv_log_dirs(None), native);

        let home = PathBuf::from("/home/user");
        let mut want = native;
        if std::env::consts::OS == "linux" {
            want.push(home.join(".var/app/io.mpv.Mpv/data/tsuzuki/mpv-log"));
        }
        assert_eq!(mpv_log_dirs(Some(&home)), want);
    }
}
