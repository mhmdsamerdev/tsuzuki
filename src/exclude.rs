//! `tsuzuki exclude <path> [--root <root>]`: resolves a relative path against
//! tracked roots and records it. Bare `tsuzuki exclude` lists
//! Anitomy-suggested candidates.
//!
//! Only mutates the in-memory `Config`; the caller writes it to disk.

use std::fmt;
use std::path::{Path, PathBuf};

use tsuzuki_anitomy::ElementKind;

use crate::config::{Config, Exclusion};
use crate::roots::{expand_tilde, normalize, tracked_real_paths};
use crate::series;

/// One tracked root under which the requested relative path was found to
/// exist on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// The root as stored (e.g. `~/Anime`), never a resolved absolute path.
    pub root: String,
    /// The expanded, joined path. For display and validation only.
    pub resolved: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExcludeOutcome {
    /// Appended to `config.exclusions`; the caller must persist `Config`.
    Excluded { root: String, relative_path: String },
    /// Already in `config.exclusions`; not an error.
    AlreadyExcluded { root: String, relative_path: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExcludeError {
    /// The path doesn't exist under any tracked root, or under the given
    /// `--root`.
    NotFound(PathBuf),
    /// `--root` doesn't match any tracked root.
    RootNotFound(String),
    /// The path exists under more than one tracked root and no `--root` was
    /// given.
    Ambiguous {
        relative_path: String,
        matches: Vec<Match>,
    },
    /// The path is a depth-1 directory or video file, i.e. a whole series;
    /// untrack or drop it instead.
    WholeSeries { relative_path: String },
    /// The path is a depth-1 directory that is itself a tracked root.
    TrackedRoot { relative_path: String },
    /// The path lies inside a tracked root nested under the chosen root. An
    /// exclusion only applies through the root that owns it.
    InsideNestedRoot {
        relative_path: String,
        nested_root: String,
    },
    /// The path is absolute. Checked before any `join`, which would discard
    /// the root and resolve against the filesystem root.
    NotRelative(PathBuf),
}

impl fmt::Display for ExcludeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExcludeError::NotFound(p) => {
                write!(
                    f,
                    "path does not exist under any tracked root: {}",
                    p.display()
                )
            }
            ExcludeError::RootNotFound(r) => write!(f, "not a tracked root: {r}"),
            ExcludeError::WholeSeries { relative_path } => write!(
                f,
                "cannot exclude \"{relative_path}\" — it's an entire series (a depth-1 \
                 directory or video file). To set it aside, use `tsuzuki drop`; to skip files inside it, exclude those paths instead."
            ),
            ExcludeError::TrackedRoot { relative_path } => write!(
                f,
                "cannot exclude \"{relative_path}\" — it's a tracked root. To untrack it, remove it from [roots] paths in config.toml."
            ),
            ExcludeError::InsideNestedRoot {
                relative_path,
                nested_root,
            } => write!(
                f,
                "cannot exclude \"{relative_path}\" — it's inside the tracked root {nested_root}. \
                 Use --root {nested_root} with the path relative to it."
            ),
            ExcludeError::NotRelative(p) => write!(
                f,
                "path must be relative to a tracked root, not absolute: {}",
                p.display()
            ),
            // The CLI renders this variant via the shared `print_ambiguous`;
            // this text is the fallback for other callers.
            ExcludeError::Ambiguous {
                relative_path,
                matches,
            } => {
                writeln!(
                    f,
                    "Ambiguous: \"{relative_path}\" exists under more than one tracked root:"
                )?;
                writeln!(f)?;
                for (i, m) in matches.iter().enumerate() {
                    writeln!(f, "  {}. {}", i + 1, m.resolved.display())?;
                }
                writeln!(f)?;
                writeln!(f, "Re-run with --root to specify which one:")?;
                for (i, m) in matches.iter().enumerate() {
                    write!(f, "  tsuzuki exclude \"{relative_path}\" --root {}", m.root)?;
                    if i + 1 < matches.len() {
                        writeln!(f)?;
                    }
                }
                Ok(())
            }
        }
    }
}

/// Resolves `relative_path` against tracked roots and records the exclusion
/// in `config`.
pub fn exclude(
    config: &mut Config,
    relative_path: &Path,
    root_arg: Option<&Path>,
) -> Result<ExcludeOutcome, ExcludeError> {
    exclude_with_home(config, relative_path, root_arg, dirs::home_dir().as_deref())
}

fn exclude_with_home(
    config: &mut Config,
    relative_path: &Path,
    root_arg: Option<&Path>,
    home: Option<&Path>,
) -> Result<ExcludeOutcome, ExcludeError> {
    // Must precede every `join` with `relative_path`.
    if relative_path.is_absolute() {
        return Err(ExcludeError::NotRelative(relative_path.to_path_buf()));
    }

    let chosen_root = match root_arg {
        Some(root_arg) => find_tracked_root(config, root_arg, home)
            .ok_or_else(|| ExcludeError::RootNotFound(root_arg.to_string_lossy().into_owned()))?,
        None => {
            let matches = find_matches(config, relative_path, home);
            match matches.len() {
                0 => return Err(ExcludeError::NotFound(relative_path.to_path_buf())),
                1 => matches.into_iter().next().unwrap().root,
                _ => {
                    return Err(ExcludeError::Ambiguous {
                        relative_path: relative_path.to_string_lossy().into_owned(),
                        matches,
                    });
                }
            }
        }
    };

    // Only check on the `--root` path; redundant after `find_matches`.
    let expanded_root = expand_tilde(Path::new(&chosen_root), home);
    let resolved = expanded_root.join(relative_path);
    if !resolved.exists() {
        return Err(ExcludeError::NotFound(relative_path.to_path_buf()));
    }

    let relative_str = relative_path.to_string_lossy().into_owned();

    if relative_path.components().count() == 1
        && !series::is_series_dir(
            &resolved,
            &tracked_real_paths(config, home),
            &config.roots.video_extensions,
        )
        && resolved.is_dir()
    {
        return Err(ExcludeError::TrackedRoot {
            relative_path: relative_str,
        });
    }

    let real_resolved = normalize(&resolved, home);
    let real_chosen = normalize(&expanded_root, home);
    let nested_owner = config.roots.paths.iter().find(|root| {
        let real = normalize(Path::new(root), home);
        real != real_chosen && real.starts_with(&real_chosen) && real_resolved.starts_with(&real)
    });
    if let Some(nested_root) = nested_owner {
        return Err(ExcludeError::InsideNestedRoot {
            relative_path: relative_str,
            nested_root: nested_root.clone(),
        });
    }

    if is_whole_series_exclusion(relative_path, &resolved, &config.roots.video_extensions) {
        return Err(ExcludeError::WholeSeries {
            relative_path: relative_str,
        });
    }

    // Compare normalized paths, as `add` does, so a trailing slash, `..` or
    // symlink alias counts as the same exclusion.
    let new_normalized = normalize(&resolved, home);
    let already_excluded = config
        .exclusions
        .iter()
        .any(|e| normalize(&Path::new(&e.root).join(&e.path), home) == new_normalized);
    if already_excluded {
        return Ok(ExcludeOutcome::AlreadyExcluded {
            root: chosen_root,
            relative_path: relative_str,
        });
    }

    config.exclusions.push(Exclusion {
        root: chosen_root.clone(),
        path: relative_str.clone(),
    });
    Ok(ExcludeOutcome::Excluded {
        root: chosen_root,
        relative_path: relative_str,
    })
}

/// True for a depth-1 directory or video file, which is a whole series.
fn is_whole_series_exclusion(
    relative_path: &Path,
    resolved: &Path,
    video_extensions: &[String],
) -> bool {
    relative_path.components().count() == 1
        && (resolved.is_dir() || series::is_video_file(resolved, video_extensions))
}

/// Every tracked root under which `relative_path` exists on disk, following
/// symlinks.
fn find_matches(config: &Config, relative_path: &Path, home: Option<&Path>) -> Vec<Match> {
    let mut matches = Vec::new();
    for root in &config.roots.paths {
        let expanded_root = expand_tilde(Path::new(root), home);
        let candidate = expanded_root.join(relative_path);
        if candidate.exists() {
            matches.push(Match {
                root: root.clone(),
                resolved: candidate,
            });
        }
    }
    matches
}

/// Finds the tracked root (as stored) that `root_arg` refers to, comparing
/// normalized paths so `~/Anime` and `/home/user/Anime` match.
fn find_tracked_root(config: &Config, root_arg: &Path, home: Option<&Path>) -> Option<String> {
    let target = normalize(root_arg, home);
    config
        .roots
        .paths
        .iter()
        .find(|r| normalize(Path::new(r), home) == target)
        .cloned()
}

/// Every stored exclusion under `root`, expanded to a filesystem path for
/// `series::ordered_episodes_excluding`.
pub fn excluded_paths_for_root(config: &Config, root: &str, home: Option<&Path>) -> Vec<PathBuf> {
    config
        .exclusions
        .iter()
        .filter(|e| e.root == root)
        .map(|e| expand_tilde(Path::new(root), home).join(&e.path))
        .collect()
}

/// [`excluded_paths_for_root`] without the exclusions inside a series that
/// `reach` leaves out, since comparing them resolves their real path.
pub fn excluded_paths_within(
    config: &Config,
    root: &str,
    home: Option<&Path>,
    reach: series::Reach,
) -> Vec<PathBuf> {
    let mut excluded = excluded_paths_for_root(config, root, home);
    if reach != series::Reach::Everything {
        let expanded_root = expand_tilde(Path::new(root), home);
        excluded.retain(|path| {
            path.strip_prefix(&expanded_root)
                .ok()
                .and_then(|rel| rel.components().next())
                .is_some_and(|first| !series::is_linked(&expanded_root.join(first)))
        });
    }
    excluded
}

/// Anitomy `Type` values worth suggesting for exclusion, matched
/// case-insensitively because Anitomy keeps the filename's casing.
///
/// `"TV"` is left out (mainline broadcast) and so is `"SP"`, which collides
/// with ordinary titles like "Yumeiro Patissiere SP Professional".
const SUGGEST_WORTHY_TYPES: &[&str] = &[
    "OVA",
    "Special",
    "Specials",
    "Movie",
    "Gekijouban",
    "ONA",
    "OAD",
    "OAV",
];

/// A not-yet-excluded file whose filename parses as an OVA, special, movie
/// or similar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The root as stored (e.g. `~/Anime`).
    pub root: String,
    /// Relative to `root`, ready to hand straight to `exclude`.
    pub relative_path: String,
}

/// Returns every non-excluded file under the tracked roots whose filename
/// parses a suggest-worthy `Type`. Unreadable roots and series are skipped.
pub fn suggest_candidates(config: &Config, home: Option<&Path>) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    let tracked_root_real_paths: Vec<_> = config
        .roots
        .paths
        .iter()
        .map(|r| normalize(Path::new(r), home))
        .collect();

    for root in &config.roots.paths {
        let expanded_root = expand_tilde(Path::new(root), home);
        let Ok(series_list) = series::series_in_root(
            &expanded_root,
            &tracked_root_real_paths,
            &config.roots.video_extensions,
        ) else {
            continue;
        };
        let excluded = excluded_paths_for_root(config, root, home);

        for s in series_list {
            let Ok(files) = series::ordered_episodes_excluding(
                &s.path,
                &config.roots.video_extensions,
                &excluded,
            ) else {
                continue;
            };

            for file in files {
                if !is_suggest_worthy(&file) {
                    continue;
                }
                let Ok(relative) = file.strip_prefix(&expanded_root) else {
                    continue;
                };
                candidates.push(Candidate {
                    root: root.clone(),
                    relative_path: relative.to_string_lossy().into_owned(),
                });
            }
        }
    }

    candidates
}

/// True if the filename (never the full path) parses a `Type` in
/// `SUGGEST_WORTHY_TYPES`.
fn is_suggest_worthy(path: &Path) -> bool {
    let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
        return false;
    };
    tsuzuki_anitomy::parse(filename).into_iter().any(|element| {
        element.kind() == ElementKind::Type
            && SUGGEST_WORTHY_TYPES
                .iter()
                .any(|t| t.eq_ignore_ascii_case(element.value()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, tempdir};
    use std::fs;

    /// Builds files, symlinks (`link -> target`, both relative to the temp dir)
    /// and tracked roots (`~/..` is under the temp dir, used as home). `None`
    /// when symlinks are needed but unsupported.
    fn build(files: &[&str], links: &[(&str, &str)], roots: &[&str]) -> Option<(TempDir, Config)> {
        if cfg!(not(unix)) && !links.is_empty() {
            return None;
        }
        let dir = tempdir().unwrap();
        let home = dir.path();
        for r in roots {
            fs::create_dir_all(home.join(r.trim_start_matches("~/"))).unwrap();
        }
        for f in files {
            let p = home.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::File::create(p).unwrap();
        }
        #[cfg(unix)]
        for (link, target) in links {
            fs::create_dir_all(home.join(link).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(home.join(target), home.join(link)).unwrap();
        }
        let mut config = Config::default();
        config.roots.paths = roots.iter().map(|r| r.to_string()).collect();
        config.roots.video_extensions = vec!["mkv".to_string()];
        Some((dir, config))
    }

    /// `@x` in `root` is the absolute path of `x` under `home`.
    fn run(
        config: &mut Config,
        home: &Path,
        path: &str,
        root: Option<&str>,
    ) -> Result<ExcludeOutcome, ExcludeError> {
        let root = root.map(|r| match r.strip_prefix('@') {
            Some(abs) => home.join(abs),
            None => PathBuf::from(r),
        });
        exclude_with_home(config, Path::new(path), root.as_deref(), Some(home))
    }

    fn excluded(root: &str, rel: &str) -> Result<ExcludeOutcome, ExcludeError> {
        Ok(ExcludeOutcome::Excluded {
            root: root.into(),
            relative_path: rel.into(),
        })
    }

    fn already(root: &str, rel: &str) -> Result<ExcludeOutcome, ExcludeError> {
        Ok(ExcludeOutcome::AlreadyExcluded {
            root: root.into(),
            relative_path: rel.into(),
        })
    }

    fn whole_series(rel: &str) -> Result<ExcludeOutcome, ExcludeError> {
        Err(ExcludeError::WholeSeries {
            relative_path: rel.into(),
        })
    }

    fn not_found(rel: &str) -> Result<ExcludeOutcome, ExcludeError> {
        Err(ExcludeError::NotFound(PathBuf::from(rel)))
    }

    struct Case {
        name: &'static str,
        files: &'static [&'static str],
        links: &'static [(&'static str, &'static str)],
        roots: &'static [&'static str],
        /// Paths excluded first, without `--root`.
        prior: &'static [&'static str],
        path: &'static str,
        root_arg: Option<&'static str>,
        want: Result<ExcludeOutcome, ExcludeError>,
        /// Final `(root, path)` exclusions.
        exclusions: &'static [(&'static str, &'static str)],
    }

    const A: &str = "~/Anime";
    const SP: &str = "Anime/One Piece/Specials/sp01.mkv";
    const SP_ALT: &str = "AltAnime/One Piece/Specials/sp01.mkv";
    const NESTED: &[&str] = &["Anime/One Piece/ep01.mkv", "Anime/Rewatch/Bleach/ep01.mkv"];
    const NESTED_ROOTS: &[&str] = &[A, "~/Anime/Rewatch"];
    const SPECIALS: (&str, &str) = (A, "One Piece/Specials");
    const SP_FILE: (&str, &str) = (A, "One Piece/Specials/sp01.mkv");

    /// Single root `~/Anime`, nothing else; every row sets `name`, `path` and `want`.
    impl Default for Case {
        fn default() -> Self {
            Case {
                name: "",
                files: &[],
                links: &[],
                roots: &[A],
                prior: &[],
                path: "",
                root_arg: None,
                want: not_found(""),
                exclusions: &[],
            }
        }
    }

    #[test]
    fn exclude_path_and_root_arg_resolve_to_the_expected_outcome() {
        let sp = || excluded(A, "One Piece/Specials");
        let cases = vec![
            Case {
                name: "subdirectory",
                files: &[SP],
                path: "One Piece/Specials",
                want: sp(),
                exclusions: &[SPECIALS],
                ..Case::default()
            },
            Case {
                name: "loose video at depth 1 is a whole series",
                files: &["Anime/loose-clip.mkv"],
                path: "loose-clip.mkv",
                want: whole_series("loose-clip.mkv"),
                ..Case::default()
            },
            Case {
                name: "loose non-video file at depth 1 is a plain path exclusion",
                files: &["Anime/notes.txt"],
                path: "notes.txt",
                want: excluded(A, "notes.txt"),
                exclusions: &[(A, "notes.txt")],
                ..Case::default()
            },
            Case {
                name: "repeat is idempotent",
                files: &[SP],
                prior: &["One Piece/Specials"],
                path: "One Piece/Specials",
                want: already(A, "One Piece/Specials"),
                exclusions: &[SPECIALS],
                ..Case::default()
            },
            Case {
                name: "trailing slash counts as the same exclusion",
                files: &[SP],
                prior: &["One Piece/Specials"],
                path: "One Piece/Specials/",
                want: already(A, "One Piece/Specials/"),
                exclusions: &[SPECIALS],
                ..Case::default()
            },
            Case {
                name: "file under an excluded dir stays a separate entry",
                files: &[SP],
                prior: &["One Piece/Specials"],
                path: "One Piece/Specials/sp01.mkv",
                want: excluded(A, "One Piece/Specials/sp01.mkv"),
                exclusions: &[SPECIALS, SP_FILE],
                ..Case::default()
            },
            Case {
                name: "nonexistent path",
                path: "Nope/Nothing",
                want: not_found("Nope/Nothing"),
                ..Case::default()
            },
            Case {
                name: "whole series directory",
                files: &["Anime/One Piece/ep01.mkv"],
                path: "One Piece",
                want: whole_series("One Piece"),
                ..Case::default()
            },
            Case {
                name: "symlinked depth-1 entry is a whole series",
                files: &["real/Monster/ep01.mkv"],
                links: &[("Anime/Monster", "real/Monster")],
                path: "Monster",
                want: whole_series("Monster"),
                ..Case::default()
            },
            Case {
                name: "symlinked directory below depth 1 is excluded",
                files: &["real/Specials/sp01.mkv", "Anime/One Piece/ep01.mkv"],
                links: &[("Anime/One Piece/Specials", "real/Specials")],
                path: "One Piece/Specials",
                want: sp(),
                exclusions: &[SPECIALS],
                ..Case::default()
            },
            Case {
                name: "tracked root is not a series",
                files: NESTED,
                roots: NESTED_ROOTS,
                path: "Rewatch",
                want: Err(ExcludeError::TrackedRoot {
                    relative_path: "Rewatch".into(),
                }),
                ..Case::default()
            },
            Case {
                name: "path inside a nested root points to that root",
                files: NESTED,
                roots: NESTED_ROOTS,
                path: "Rewatch/Bleach/ep01.mkv",
                root_arg: Some(A),
                want: Err(ExcludeError::InsideNestedRoot {
                    relative_path: "Rewatch/Bleach/ep01.mkv".into(),
                    nested_root: "~/Anime/Rewatch".into(),
                }),
                ..Case::default()
            },
            Case {
                name: "nested path accepted through its owning root",
                files: NESTED,
                roots: NESTED_ROOTS,
                path: "Bleach/ep01.mkv",
                root_arg: Some("~/Anime/Rewatch"),
                want: excluded("~/Anime/Rewatch", "Bleach/ep01.mkv"),
                exclusions: &[("~/Anime/Rewatch", "Bleach/ep01.mkv")],
                ..Case::default()
            },
            Case {
                name: "parent root's own file accepted beside a nested root",
                files: NESTED,
                roots: NESTED_ROOTS,
                path: "One Piece/ep01.mkv",
                root_arg: Some(A),
                want: excluded(A, "One Piece/ep01.mkv"),
                exclusions: &[(A, "One Piece/ep01.mkv")],
                ..Case::default()
            },
            Case {
                name: "root flag picks the named root of two",
                files: &[SP, SP_ALT],
                roots: &[A, "~/AltAnime"],
                path: "One Piece/Specials",
                root_arg: Some("~/AltAnime"),
                want: excluded("~/AltAnime", "One Piece/Specials"),
                exclusions: &[("~/AltAnime", "One Piece/Specials")],
                ..Case::default()
            },
            Case {
                name: "root flag in absolute form keeps the stored tilde root",
                files: &[SP],
                path: "One Piece/Specials",
                root_arg: Some("@Anime"),
                want: sp(),
                exclusions: &[SPECIALS],
                ..Case::default()
            },
            Case {
                name: "root flag not tracked",
                files: &["Anime/One Piece/ep01.mkv", "NotTracked/x.mkv"],
                path: "One Piece",
                root_arg: Some("~/NotTracked"),
                want: Err(ExcludeError::RootNotFound("~/NotTracked".into())),
                ..Case::default()
            },
            Case {
                name: "root flag tracked but lacking the path",
                files: &["Anime/One Piece/ep01.mkv", "AltAnime/Monster/ep01.mkv"],
                roots: &[A, "~/AltAnime"],
                path: "Monster",
                root_arg: Some(A),
                want: not_found("Monster"),
                ..Case::default()
            },
            // An absolute path must not reach `join`, which would resolve it against `/`.
            Case {
                name: "absolute path",
                roots: &[A, "~/AltAnime"],
                path: "/etc",
                want: Err(ExcludeError::NotRelative(PathBuf::from("/etc"))),
                ..Case::default()
            },
        ];
        for c in cases {
            let Some((dir, mut config)) = build(c.files, c.links, c.roots) else {
                continue;
            };
            for p in c.prior {
                run(&mut config, dir.path(), p, None).unwrap();
            }
            assert_eq!(
                run(&mut config, dir.path(), c.path, c.root_arg),
                c.want,
                "{}",
                c.name
            );
            let got: Vec<(&str, &str)> = config
                .exclusions
                .iter()
                .map(|e| (e.root.as_str(), e.path.as_str()))
                .collect();
            assert_eq!(got, c.exclusions, "{}", c.name);
        }
    }

    #[test]
    fn exclude_path_under_two_roots_without_root_flag_is_ambiguous() {
        let (dir, mut config) = build(&[SP, SP_ALT], &[], &[A, "~/AltAnime"]).unwrap();
        let home = dir.path();
        assert_eq!(
            run(&mut config, home, "One Piece/Specials", None),
            Err(ExcludeError::Ambiguous {
                relative_path: "One Piece/Specials".into(),
                matches: vec![
                    Match {
                        root: "~/Anime".into(),
                        resolved: home.join("Anime/One Piece/Specials"),
                    },
                    Match {
                        root: "~/AltAnime".into(),
                        resolved: home.join("AltAnime/One Piece/Specials"),
                    },
                ],
            })
        );
        assert!(config.exclusions.is_empty());
    }

    #[test]
    fn exclude_error_display_renders_the_user_facing_text() {
        let ambiguous = ExcludeError::Ambiguous {
            relative_path: "One Piece/Specials".into(),
            matches: vec![
                Match {
                    root: "~/Anime".into(),
                    resolved: PathBuf::from("/home/user/Anime/One Piece/Specials"),
                },
                Match {
                    root: "~/AltAnime".into(),
                    resolved: PathBuf::from("/home/user/AltAnime/One Piece/Specials"),
                },
            ],
        };
        let rows = [
            (
                ambiguous,
                "Ambiguous: \"One Piece/Specials\" exists under more than one tracked root:\n\
                 \n\
                 \x20\x201. /home/user/Anime/One Piece/Specials\n\
                 \x20\x202. /home/user/AltAnime/One Piece/Specials\n\
                 \n\
                 Re-run with --root to specify which one:\n\
                 \x20\x20tsuzuki exclude \"One Piece/Specials\" --root ~/Anime\n\
                 \x20\x20tsuzuki exclude \"One Piece/Specials\" --root ~/AltAnime",
            ),
            (
                ExcludeError::TrackedRoot {
                    relative_path: "Rewatch".into(),
                },
                "cannot exclude \"Rewatch\" — it's a tracked root. To untrack it, remove it from [roots] paths in config.toml.",
            ),
        ];
        for (err, want) in rows {
            assert_eq!(err.to_string(), want);
        }
    }

    #[test]
    fn excluded_paths_for_root_expands_only_entries_of_that_root() {
        let home = tempdir().unwrap();
        let mut config = Config::default();
        for (root, path) in [
            ("~/Anime", "One Piece/Specials"),
            ("~/AltAnime", "Monster/stray.mkv"),
        ] {
            config.exclusions.push(Exclusion {
                root: root.into(),
                path: path.into(),
            });
        }
        let rows = [
            (
                "~/Anime",
                vec![home.path().join("Anime/One Piece/Specials")],
            ),
            ("~/Other", vec![]),
        ];
        for (root, want) in rows {
            assert_eq!(
                excluded_paths_for_root(&config, root, Some(home.path())),
                want,
                "{root}"
            );
        }
    }

    struct Suggest {
        name: &'static str,
        files: &'static [&'static str],
        links: &'static [(&'static str, &'static str)],
        /// Excluded first through `exclude`, as the suggested command would.
        exclude: &'static [&'static str],
        /// Expected relative paths under `~/Anime`.
        want: &'static [&'static str],
    }

    #[test]
    fn suggest_candidates_lists_only_suggest_worthy_unexcluded_files() {
        const EP: &str = "Anime/One Piece/[Group] One Piece - 05 [1080p].mkv";
        const OVA: &str = "Anime/One Piece/Specials/[Group] One Piece - OVA 1 [1080p].mkv";
        const MOVIE: &str = "Anime/One Piece/One Piece Movie 01.mkv";
        const REAL_MOVIE: &str = "real/Specials/One Piece Movie 01.mkv";
        const LINK: &[(&str, &str)] = &[("Anime/One Piece/Specials", "real/Specials")];
        let case = |name, files, links, exclude, want| Suggest {
            name,
            files,
            links,
            exclude,
            want,
        };
        let cases = [
            case(
                "ova and movie yes, regular episode no",
                &[EP, OVA, MOVIE][..],
                &[][..],
                &[][..],
                &[
                    "One Piece/Specials/[Group] One Piece - OVA 1 [1080p].mkv",
                    "One Piece/One Piece Movie 01.mkv",
                ][..],
            ),
            case(
                "excluded directory is not suggested",
                &[EP, OVA],
                &[],
                &["One Piece/Specials"],
                &[],
            ),
            case(
                "found several directories deep",
                &["Anime/One Piece/Extras/Bonus/Deep/One Piece Movie 01.mkv"],
                &[],
                &[],
                &["One Piece/Extras/Bonus/Deep/One Piece Movie 01.mkv"],
            ),
            case(
                "type without an episode number",
                &["Anime/One Piece/One Piece - OVA [1080p].mkv"],
                &[],
                &[],
                &["One Piece/One Piece - OVA [1080p].mkv"],
            ),
            case(
                "type match is case-insensitive",
                &[
                    "Anime/Show/[Group] Show - ova 1 [1080p].mkv",
                    "Anime/Show/[Group] Show - Ova 2 [1080p].mkv",
                ],
                &[],
                &[],
                &[
                    "Show/[Group] Show - ova 1 [1080p].mkv",
                    "Show/[Group] Show - Ova 2 [1080p].mkv",
                ],
            ),
            case(
                "folder name alone is not a type",
                &["Anime/One Piece/Specials/[Group] One Piece - 01 [1080p].mkv"],
                &[],
                &[],
                &[],
            ),
            case(
                "TV and SP types are never suggested",
                &[
                    "Anime/Show/[Group] Show TV - 05 [1080p].mkv",
                    "Anime/Show/[Group] Show - SP01.mkv",
                ],
                &[],
                &[],
                &[],
            ),
            case(
                "reached through a symlinked directory",
                &[REAL_MOVIE, "Anime/One Piece/ep01.mkv"],
                LINK,
                &[],
                &["One Piece/Specials/One Piece Movie 01.mkv"],
            ),
            case(
                "excluded symlinked directory is not suggested",
                &[REAL_MOVIE, "Anime/One Piece/ep01.mkv"],
                LINK,
                &["One Piece/Specials"],
                &[],
            ),
        ];
        for c in cases {
            let Some((dir, mut config)) = build(c.files, c.links, &[A]) else {
                continue;
            };
            for p in c.exclude {
                run(&mut config, dir.path(), p, None).unwrap();
            }
            let mut got: Vec<(String, String)> = suggest_candidates(&config, Some(dir.path()))
                .into_iter()
                .map(|c| (c.root, c.relative_path))
                .collect();
            let mut want: Vec<(String, String)> = c
                .want
                .iter()
                .map(|p| (A.to_string(), p.to_string()))
                .collect();
            got.sort();
            want.sort();
            assert_eq!(got, want, "{}", c.name);
        }
    }
}
