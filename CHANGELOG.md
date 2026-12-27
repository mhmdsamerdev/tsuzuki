# Changelog

All notable changes to Tsuzuki are documented here.

## [Unreleased]

- Resuming an ani-cli show no longer prints the log path once playback starts.
- `update` no longer fails with HTTP 403 when GitHub's API rate limit is reached.
- A video file directly under a root (or a symlink to one) is now a one-episode series, tracked and resumable like any other. It syncs to MyAnimeList only when the matched entry has exactly one episode.
- Commands wake a sleeping drive less often.
- `tsuzuki`, `start`, `status` and `list` show what is ready at once and add the rest when a sleeping drive answers.
<<<<<<< HEAD
- Series are listed in the same order everywhere: natural and case-insensitive.
=======
- `sync` marks a series completed when MyAnimeList shows you've watched its whole run.
<<<<<<< HEAD
>>>>>>> f6db557 (fix(sync): complete a series when MAL confirms the whole run)
=======
- `sync` output now says whether MAL or your resume point changed, and shows MAL status changes.
<<<<<<< HEAD
>>>>>>> afd90af (fix(sync): say which side each sync line changed)
=======
- `sync` is faster and makes fewer MyAnimeList requests.
>>>>>>> 080ca33 (fix(sync): stop repeating MAL requests and waits)

## [v0.3.1]

- Faster commands on large libraries: `status` and `resume` no longer walk every series, and mpv-log paths resolve with far fewer filesystem calls.
- Much faster first launch after a reboot or cache flush on big libraries: the mpv log is read in parallel, and files played from outside every tracked folder are no longer looked up on disk (a play logged through a symlink that sits outside all tracked folders is no longer matched).

## [v0.3.0]

- Smaller binary (about 2 MB less) and faster builds: filename parsing no longer pulls in `regex`.
- `sync` and `update` now use the system `curl` instead of a built-in HTTP client (smaller, pure-Rust build). A missing `curl` is reported up front; `sync login` checks before opening the browser.
- ani-cli shows listed more than once in its history (e.g. after an ani-cli update) are tracked and resume normally.
- `doctor` groups its report into mpv, Library, ani-cli and MyAnimeList, shows only what needs attention, and counts stale records instead of listing them.
- `doctor` shows ani-cli as "ready" instead of a history count, puts a missing ani-cli or menu first, and names other mpv installs only when mpv wasn't pinned.

## [v0.2.1]

- `start`/`resume` show the episode file relative to its series folder instead of the full path.
- Resuming a series whose saved episode file is gone warns and resets its record to the first episode.
- `doctor` runs its Flatpak access checks in parallel, so it finishes much faster with Flatpak mpv.

## [v0.2.0]

- `start`, `status` and `list` point to `tsuzuki add <path>` when nothing is tracked, and `list` tells an empty root from no roots.
- `add` shows how many series it found and the next step.
- `pause`/`drop` errors name the series; unknown names point to `tsuzuki list`.
- `doctor` no longer counts a missing MyAnimeList login as an issue, and `doctor --fix` says when mpv isn't found.
- `--help` shows the first-run order; clearer `exclude` messages and consistent `✓`/`⚠` wording.

## [v0.1.10]

- Fix the `resume`/`start` pickers garbling the screen when the terminal is small or resized.
- Fix progress not updating when a later episode is finished after an earlier one was stopped mid-way.

## [v0.1.9]

- The `resume` picker shows the episode and saved position like `status`: `Name — ep. 9 (12:34)`.
- `list` shows the saved position for in-progress and paused series.
- Resuming an ani-cli show returns to the shell once playback starts, and its next episode no longer starts at the resumed position.
- `start` now offers paused ani-cli shows.
- An ani-cli show completes when ani-cli has no next episode, instead of failing on resume.

## [v0.1.8]

- Fix progress not updating when a series contains symlinked season folders or episode files.
- `doctor` warns when Flatpak mpv can't see a folder your symlinks point to.

## [v0.1.7]

- `status` shows the saved position when it is past 0:00.
- ani-cli support: `tsuzuki add ani-cli`, then `tsuzuki` resumes what you watched through ani-cli. 

## [v0.1.6]

- Faster commands with a large mpv-log.
- The install script now installs to `~/.local/bin` instead of `~/.cargo/bin`.

## [v0.1.5]

- Breaking: mpv's `watch_later` data support is dropped, the mpv script is required. Install it with `tsuzuki doctor --fix`; `tsuzuki`/`start` refuse to launch without it.
- New `[mpv] install` setting (`auto`, `native`, `flatpak`, `custom`) picks which mpv to use; `custom` takes `command` and `script_path`.
- `doctor` checks and fixes only the mpv in use, explains why it was chosen, and warns about future-dated mpv entries.
- mpv's output goes to `mpv-launch.log` next to `state.toml`; the launch line starts with `→` instead of `✓`.
- Watching a dropped or completed series again reactivates it.
- `sync exclude <series|root>` keeps a series, or a whole root, out of MAL sync.
- `sync` refreshes the MAL token on 401, and stops with one short message when MAL is unreachable.
- `doctor` asks Flatpak whether mpv can see each tracked root, fixing a false permissions warning (e.g. with `host:ro`).
- `doctor` reports moved or deleted series as a `⚠ stale records` warning with one name per line (first 3, then "… and N more"); `--forget-orphans` lists every record it removes.
- Faster, leaner build: rustls instead of OpenSSL, ureq 3 (~45 fewer crates); `sync login` opens the browser with `xdg-open`.

## [v0.1.4]

- `start` and `resume` accept a root's folder name to narrow the picker to that root.
- Episodes past season 1 show their season (`S02E01`, `Season 2, Episode 1`) when the filename names one.
- A folder that is both a root and a folder inside another root is no longer treated as a series of the other root.

## [v0.1.3]

- `start`/`resume` choices are grouped by root, and `list` tags each series with its root, when several roots are tracked.
- `add`, `exclude`, `pause` and `drop` accept multiple arguments.
- Fixed `sync` marking a manually dropped series Completed on MAL; dropped series are now skipped.
- A series whose final episode finishes is now `completed` (own group in `list`, "Rewatch?" in `start`) instead of `dropped`; earlier ones stay `dropped`.

## [v0.1.2]

- Fixed correct episode_number when a completion chain spans multiple watched episodes.
- `tsuzuki doctor` now prints the tool's own version.
- Added `tsuzuki update`, which checks GitHub for a newer release and
  installs it directly (via the existing install script) when one is found.

## [v0.1.1]

- Fixed MAL sync pulls leaving Tsuzuki's local resume cursor on an older episode.
- Paused series are now excluded from MAL progress sync.
- Deleted or otherwise unavailable series folders are now excluded from MAL sync.
- Unchanged series are omitted from sync output so real actions and warnings stand out.
- MAL entries now move from Plan to Watch to Watching on progress and to Completed when finished, recording the transition dates.

## [v0.1.0]

- Tracked roots, natural-sort episode ordering, and exclusions.
- mpv `watch_later` tracking, with an optional companion script
  (`contrib/mpv/tsuzuki.lua`) for exact completion detection.
- The `in_progress`/`paused`/`dropped` state machine, including
  `auto_pause_days` idle auto-pause.
- `tsuzuki doctor` environment health checks.
- Two-way, non-destructive MyAnimeList sync.
- Prebuilt-binary distribution via a one-line install script.
