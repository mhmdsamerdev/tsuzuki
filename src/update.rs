//! `tsuzuki update`: version check against GitHub and installer invocation.
//!
//! The GitHub "latest release" lookup is the only network call here, made
//! only from [`check_for_update`]; `doctor` and startup never reach it.

use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::http::{HttpResponse, Method, Request, send};

/// The compiled-in crate version. Shared with `doctor`'s version banner.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Owner and name from `Cargo.toml`'s `repository` field.
struct GithubRepo {
    owner: String,
    name: String,
}

/// Parses `https://github.com/<owner>/<name>`, allowing a trailing slash or
/// `.git`. Returns `None` for any other host or path shape.
fn parse_repository_url(url: &str) -> Option<GithubRepo> {
    let rest = url.strip_prefix("https://github.com/")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut segments = rest.split('/');
    let owner = segments.next()?;
    let name = segments.next()?;
    if owner.is_empty() || name.is_empty() || segments.next().is_some() {
        return None;
    }
    Some(GithubRepo {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// Parses the compile-time repository URL. A failure means `Cargo.toml` is
/// wrong; `github_repo_matches_the_real_cargo_toml` catches it in tests.
fn github_repo() -> GithubRepo {
    parse_repository_url(env!("CARGO_PKG_REPOSITORY")).expect(
        "Cargo.toml's repository field must be a github.com URL of the form https://github.com/<owner>/<repo>",
    )
}

impl GithubRepo {
    /// Redirects to `.../releases/tag/<tag>`. Unlike the REST API it has no
    /// 60-requests-an-hour limit per IP.
    fn latest_release_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/releases/latest",
            self.owner, self.name
        )
    }

    fn install_script_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/releases/latest/download/tsuzuki-installer.sh",
            self.owner, self.name
        )
    }
}

/// GitHub can reject requests without a `User-Agent` header.
fn user_agent() -> String {
    format!(
        "tsuzuki/{} (+https://github.com/{}/{})",
        current_version(),
        github_repo().owner,
        github_repo().name
    )
}

/// Parses `vX.Y.Z` (the `v` is optional). Anything else, such as
/// `v1.2.3-beta` or `v1.2`, returns `None` rather than a guess.
fn parse_semver_tag(tag: &str) -> Option<(u32, u32, u32)> {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = rest.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// The running version compared against the latest release tag.
#[derive(Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate,
    UpdateAvailable {
        latest: String,
    },
    /// Newer than the latest release (a source build or an unfinished
    /// release); neither ok nor a problem, so it gets no symbol.
    Ahead {
        latest: String,
    },
}

impl UpdateStatus {
    /// The install follows `UpdateAvailable` immediately.
    pub fn render(&self, current: &str) -> String {
        match self {
            UpdateStatus::UpToDate => format!("✓ up to date — v{current}"),
            UpdateStatus::UpdateAvailable { latest } => {
                format!("Updating v{current} → {latest}...")
            }
            UpdateStatus::Ahead { latest } => {
                format!("v{current} is ahead of the latest published release ({latest})")
            }
        }
    }
}

/// `Transport`: GitHub was never reached. `Rejected`: non-2xx response.
/// `NoRelease`: no release page, or a tag that isn't a version.
#[derive(Debug)]
pub enum UpdateCheckError {
    Transport(String),
    Rejected(u16),
    NoRelease,
}

impl fmt::Display for UpdateCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpdateCheckError::Transport(reason) => write!(f, "{reason}"),
            UpdateCheckError::Rejected(status) => {
                write!(f, "GitHub returned HTTP {status}, try again later")
            }
            UpdateCheckError::NoRelease => write!(f, "no release found on GitHub"),
        }
    }
}

/// GETs the latest-release page, which redirects to the newest published
/// release (drafts and pre-releases excluded).
fn fetch_latest_release(repo: &GithubRepo) -> Result<HttpResponse, UpdateCheckError> {
    let user_agent = user_agent();
    send(&Request {
        method: Method::Get,
        url: &repo.latest_release_url(),
        headers: &[("User-Agent", &user_agent)],
        form: &[],
    })
    .map_err(|e| UpdateCheckError::Transport(e.to_string()))
}

/// Checks the status, then takes the tag from the redirect's final URL. A
/// repo without releases doesn't redirect, so it has no `/releases/tag/`.
fn parse_latest_release_tag(resp: &HttpResponse) -> Result<String, UpdateCheckError> {
    if !(200..300).contains(&resp.status) {
        return Err(UpdateCheckError::Rejected(resp.status));
    }
    let path = resp.final_url.split(['?', '#']).next().unwrap_or_default();
    path.rsplit_once("/releases/tag/")
        .map(|(_, tag)| tag)
        .filter(|tag| !tag.is_empty() && !tag.contains('/'))
        .map(str::to_string)
        .ok_or(UpdateCheckError::NoRelease)
}

fn compare_to_latest_tag(
    current: (u32, u32, u32),
    latest_tag: &str,
) -> Result<UpdateStatus, UpdateCheckError> {
    let latest = parse_semver_tag(latest_tag).ok_or(UpdateCheckError::NoRelease)?;
    Ok(match current.cmp(&latest) {
        std::cmp::Ordering::Less => UpdateStatus::UpdateAvailable {
            latest: latest_tag.to_string(),
        },
        std::cmp::Ordering::Equal => UpdateStatus::UpToDate,
        std::cmp::Ordering::Greater => UpdateStatus::Ahead {
            latest: latest_tag.to_string(),
        },
    })
}

/// Compares [`current_version`] against GitHub's latest release.
pub fn check_for_update() -> Result<UpdateStatus, UpdateCheckError> {
    let repo = github_repo();
    let resp = fetch_latest_release(&repo)?;
    let tag = parse_latest_release_tag(&resp)?;
    let current = parse_semver_tag(current_version())
        .expect("our own Cargo.toml version is always plain X.Y.Z");
    compare_to_latest_tag(current, &tag)
}

/// `Download`: the installer never arrived, so it never ran. `Failed` holds
/// what the installer wrote to stderr.
#[derive(Debug)]
pub enum InstallError {
    Spawn(std::io::Error),
    Download,
    Failed(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstallError::Spawn(e) => write!(f, "could not run the installer: {e}"),
            InstallError::Download => {
                write!(f, "could not download the installer, nothing was changed")
            }
            InstallError::Failed(stderr) if stderr.is_empty() => {
                write!(f, "the installer stopped with an error")
            }
            InstallError::Failed(stderr) => write!(f, "the installer reported:\n{stderr}"),
        }
    }
}

/// Downloads the installer, then runs it through `sh`. They are not piped
/// together, as that would hide a failed download.
pub fn run_install() -> Result<(), InstallError> {
    let script = Command::new("curl")
        .args(["-LsSf", &github_repo().install_script_url()])
        .output()
        .map_err(InstallError::Spawn)?;
    if !script.status.success() {
        return Err(InstallError::Download);
    }

    let mut sh = Command::new("sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(InstallError::Spawn)?;
    if let Some(mut stdin) = sh.stdin.take() {
        // A script that exits early closes the pipe; its exit status says so.
        let _ = stdin.write_all(&script.stdout);
    }

    let output = sh.wait_with_output().map_err(InstallError::Spawn)?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(InstallError::Failed(stderr.trim_end().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_plain_repository_url() {
        let repo = parse_repository_url("https://github.com/mhmdsamerdev/tsuzuki").unwrap();
        assert_eq!(repo.owner, "mhmdsamerdev");
        assert_eq!(repo.name, "tsuzuki");
    }

    #[test]
    fn parses_a_repository_url_with_trailing_slash() {
        let repo = parse_repository_url("https://github.com/mhmdsamerdev/tsuzuki/").unwrap();
        assert_eq!(repo.owner, "mhmdsamerdev");
        assert_eq!(repo.name, "tsuzuki");
    }

    #[test]
    fn parses_a_repository_url_with_git_suffix() {
        let repo = parse_repository_url("https://github.com/mhmdsamerdev/tsuzuki.git").unwrap();
        assert_eq!(repo.owner, "mhmdsamerdev");
        assert_eq!(repo.name, "tsuzuki");
    }

    #[test]
    fn rejects_a_non_github_host() {
        assert!(parse_repository_url("https://gitlab.com/mhmdsamerdev/tsuzuki").is_none());
    }

    #[test]
    fn rejects_the_wrong_segment_count() {
        assert!(parse_repository_url("https://github.com/mhmdsamerdev").is_none());
        assert!(parse_repository_url("https://github.com/mhmdsamerdev/tsuzuki/extra").is_none());
    }

    #[test]
    fn github_repo_matches_the_real_cargo_toml() {
        let repo = github_repo();
        assert_eq!(repo.owner, "mhmdsamerdev");
        assert_eq!(repo.name, "tsuzuki");
    }

    #[test]
    fn builds_the_expected_urls() {
        let repo = GithubRepo {
            owner: "someone".to_string(),
            name: "project".to_string(),
        };
        assert_eq!(
            repo.latest_release_url(),
            "https://github.com/someone/project/releases/latest"
        );
        assert_eq!(
            repo.install_script_url(),
            "https://github.com/someone/project/releases/latest/download/tsuzuki-installer.sh"
        );
    }

    #[test]
    fn parses_semver_tags() {
        assert_eq!(parse_semver_tag("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver_tag("1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver_tag("v1.2"), None);
        assert_eq!(parse_semver_tag("v1.2.3.4"), None);
        assert_eq!(parse_semver_tag("v1.2.3-beta"), None);
        assert_eq!(parse_semver_tag("garbage"), None);
    }

    #[test]
    fn latest_release_tag_comes_from_the_final_url() {
        let base = "https://github.com/o/r";
        let cases: [(u16, &str, Result<&str, &str>); 7] = [
            (
                200,
                "https://github.com/o/r/releases/tag/v9.9.9",
                Ok("v9.9.9"),
            ),
            (
                200,
                "https://github.com/o/r/releases/tag/v1.0.0?x=1#y",
                Ok("v1.0.0"),
            ),
            // A repo without releases doesn't redirect.
            (200, "https://github.com/o/r/releases", Err("parse")),
            (200, "https://github.com/o/r/releases/tag/", Err("parse")),
            (
                200,
                "https://github.com/o/r/releases/tag/v1/extra",
                Err("parse"),
            ),
            (
                404,
                "https://github.com/o/r/releases/latest",
                Err("rejected"),
            ),
            (
                429,
                "https://github.com/o/r/releases/tag/v9.9.9",
                Err("rejected"),
            ),
        ];
        for (status, final_url, expected) in cases {
            let resp = HttpResponse {
                status,
                body: "<html>ignored</html>".to_string(),
                final_url: final_url.to_string(),
            };
            let got = parse_latest_release_tag(&resp);
            match (got, expected) {
                (Ok(tag), Ok(want)) => assert_eq!(tag, want, "{base} {final_url}"),
                (Err(UpdateCheckError::NoRelease), Err("parse")) => {}
                (Err(UpdateCheckError::Rejected(s)), Err("rejected")) => assert_eq!(s, status),
                (got, want) => panic!("{final_url}: got {got:?}, want {want:?}"),
            }
        }
    }

    #[test]
    fn rejected_display_never_leaks_the_raw_response_body() {
        let rendered = UpdateCheckError::Rejected(404).to_string();
        assert_eq!(rendered, "GitHub returned HTTP 404, try again later");
        assert!(!rendered.contains('{'), "must not echo a raw JSON body");
    }

    #[test]
    fn compares_versions() {
        assert_eq!(
            compare_to_latest_tag((0, 1, 0), "v0.2.0").unwrap(),
            UpdateStatus::UpdateAvailable {
                latest: "v0.2.0".to_string()
            }
        );
        assert_eq!(
            compare_to_latest_tag((0, 2, 0), "v0.2.0").unwrap(),
            UpdateStatus::UpToDate
        );
        assert_eq!(
            compare_to_latest_tag((0, 3, 0), "v0.2.0").unwrap(),
            UpdateStatus::Ahead {
                latest: "v0.2.0".to_string()
            }
        );
        assert!(matches!(
            compare_to_latest_tag((0, 1, 0), "not-a-version"),
            Err(UpdateCheckError::NoRelease)
        ));
    }

    #[test]
    fn renders_each_status() {
        assert_eq!(
            UpdateStatus::UpToDate.render("0.1.1"),
            "✓ up to date — v0.1.1"
        );
        assert_eq!(
            UpdateStatus::UpdateAvailable {
                latest: "v0.2.0".to_string()
            }
            .render("0.1.1"),
            "Updating v0.1.1 → v0.2.0..."
        );
        assert_eq!(
            UpdateStatus::Ahead {
                latest: "v0.1.0".to_string()
            }
            .render("0.1.1"),
            "v0.1.1 is ahead of the latest published release (v0.1.0)"
        );
    }
}
