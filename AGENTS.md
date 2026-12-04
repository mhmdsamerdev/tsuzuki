**Editing this file: KEEP IT SHORT. No logs, no diff notes, no change history. It only tells a new AI session how the maintainer works and what this project is and its key architecture. Don't update it unless the maintainer asks.**

# Tsuzuki

Local-first Rust CLI (続き). It remembers what you were watching in mpv (local files, and ani-cli streams) and resumes it with `tsuzuki`.
Not a player, library manager, or MAL replacement. Maintenance mode: fixes, small enhancements, dependency upkeep. Product pitch: `README.md`. Commands and dev setup: `CONTRIBUTING.md`.
`README.md` is for general users: don't document niche setups there (custom mpv, Snap).

## How to work
- Read this file fully before touching code.
- Check a change against "Hard invariants" first. Most "obvious improvements" here are the heuristics this project rejects.
- If behavior is unspecified, stop and ask. Don't guess.
- Gate before proposing a change: tests pass, `cargo fmt -p tsuzuki --check`, and `cargo clippy -p tsuzuki --no-deps --all-targets -- -D warnings` are clean.
- Everything runs inside `nix-shell`. Missing tooling goes in `shell.nix`, never on the host.
- Don't add dependencies without asking.

## Hard invariants
- Never modify or rename user files.
- For local files the filesystem is the library. Never add labels, tags, or a library database; the folder layout on disk is the only source of what exists and how it's grouped. ani-cli shows are the one exception (see "ani-cli source").
- Never guess. Every tracked or excluded path is explicit.
- Tsuzuki doesn't launch mpv itself or hold an IPC socket to observe playback.
- MAL sync only ever writes a higher episode number, never a lower one, even on retries or partial failures.
- For local files, natural sort is the only authority for episode order. Anitomy only labels identity for MAL sync.
- Absence of an mpv-script log entry proves nothing. Only a real position or a `Completed` reading moves state.
- MAL sync is completely optional. No feature may rely on it alone.

## Engineering choices
- Local-first. No network at startup; only `sync` and `update` touch it, through `crate::http`. No async runtime.
- State is one flat TOML, separate from the hand-edited `config.toml`. Every state write goes through the single atomic temp-file-then-rename helper. `config.toml` is a hand-edited file written only by `add`/`exclude` with a plain write.
- mpv is read-only: the only input is the `contrib/mpv/tsuzuki.lua` script's log (required; freshest entry per file wins). No IPC. Resuming spawns mpv fire-and-forget.
- One resolver (`mpv::resolve`, from `[mpv] install`) picks the mpv target. Launch, the script check, `doctor` and `--fix` use only it; nothing else detects mpv. Log reading deliberately merges every known log dir (native, Flatpak) regardless of target.
- The mpv script is enforced only by `tsuzuki`/`start` (refuse to launch when the target's script file is missing) and `doctor`. No runtime warnings anywhere else. Snap isn't supported (its paths can't be known); Snap users use `custom`.
- Commands must feel instant, and their cost must not grow with history or library size. Do each filesystem lookup or scan once per command and reuse it. Don't trade correctness or the invariants above for speed, and don't add caches or dependencies for it.
- Every command pays for `resolve_roots`, the script-log scan and reconcile. Their cost may scale with root count, depth-1 series and mpv-log entries, never with episode files or directory depth. Walk a series' files only for the one series being acted on; `doctor` may walk deeper.
- Pure Rust only, no C/C++ dependencies. `vendor/anitomy` is read-only (edit only for a reproduced, blocking parsing bug). Distribution is prebuilt binaries via cargo-dist only.

## Architecture
- A series is the depth-1 directory under a tracked root. Its name is the directory name verbatim. Odd layouts become their own root.
- Thresholds are flat seconds (`resume_seconds`, `completion_remaining_seconds`), never percentages. Every tunable has a config field.
- A moved or deleted series folder is a new series. The old record stays inert until `doctor --fix --forget-orphans`. No rename detection.
- `Completed` is set only by reconcile when the final episode finishes, or for ani-cli shows by `resume` when ani-cli reports `Invalid episode!` (see "ani-cli source"); `pause`/`drop` reject it. Paused and dropped series are excluded from sync. `pause`/`drop` never zero the stored position.
- Every state-touching command reconciles with mpv through the one shared function, then acts.
- Series-ness is decided only by `series::is_series_dir`. No ad-hoc `join(..).is_dir()` for series.
- Symlinks are followed everywhere, with cycle protection. Roots are stored as the user typed them.
- `mal::DEFAULT_CLIENT_ID` is public on purpose (PKCE, no secret). Never redact or remove it.

## ani-cli source
- Opt-in: `tsuzuki add ani-cli` enables `[ani_cli]`. Before that nothing is tracked, read or checked.
- Tsuzuki never starts, lists or imports an ani-cli show. A record exists only because an mpv-script log entry exactly matched a title in ani-cli's history. History is read-only and never evidence of watching.
- Series = show title under the reserved root `ani-cli://`. The episode number comes from the logged title: no ordering, no Anitomy.
- Resume runs ani-cli itself via its search path, never `-c`. It waits only until ani-cli is past its early failures (`Invalid episode!`, exit, or `links fetched`), then leaves it playing; its output goes to `ani-cli-launch.log`. Tsuzuki never writes ani-cli's history and makes no network requests itself.
- `Completed` never relies on sync alone: the MAL `total_episodes` saved by `sync` (unknown or 0 never completes), or ani-cli's own `Invalid episode!` for the episode just after a finished one.
- A record whose title leaves ani-cli's history is inert until `doctor --fix --forget-orphans`. Only mpv is tracked.

## Code style
- Match the surrounding code: naming, idiom, comment density.
- Errors are plain messages and a non-zero exit, never panics. Warnings go to stderr, real output to stdout.
- Output symbols: `✓` ok, `⚠` needs attention, `✗` failed. One line per item; show changes and required actions, not unchanged items.

## Testing rules
Few tests you can trust beat many you can't. A failing test must mean something, and a passing suite must mean the invariants hold.

**Writing**
- One test per behavior, not per scenario. Several cases of one rule are rows of one table-driven test over a small harness (a fixture builder plus a compact case spec), never copy-pasted functions with their own setup.
- A bug fix adds a row to the table that owns that behavior, with a one-line comment naming the bug. Write it first and confirm it fails on the unfixed code. A new function is added only when no table fits.
- Before adding a test, find the existing test of that behavior. If a case is already covered, don't add it. If a test only re-checks a rule another test owns, delete it.
- Test at the lowest level where the rule lives (pure function, then module, then binary). Don't re-test one rule through every caller.
- Expected values are hand-written from the spec. Never compute them by calling the code under test or re-implementing it in the test.
- Behavior change: update or delete every test of the old behavior in the same change. A test must fail if the behavior is reverted.
- Name: `{subject}_{scenario}_{expected}`. Never `test_x` or `it_works`.
- Assert whole values (`SeriesRecord`, enums, rendered lines), not single fields. `is_ok()` or `is_some()` alone is banned.
- Never infer a status from incidental fields (position, mtime). Build records through the real command or reconcile, not only by hand-setting `status`.
- Status and threshold predicates: one table with an exhaustive `match` on status (no `_`), covering below, at and above the boundary. Don't repeat it per caller.
- Layouts (nested roots, a root that is also a child of another root, symlinked roots, series folders, season folders and files, same-named sibling roots) are a list the behavior tests loop over once. Don't write a test per layout.
- Unit tests stay inline (`#[cfg(test)] mod tests`). Integration tests go in `tests/`.

**Isolation**
- Filesystem work uses `testutil::tempdir` only. Never the real `$HOME`, real mpv, or the network.
- Never `std::env::set_var` in-process. Integration tests pass `HOME`/`XDG_*` to the child process.
- No `sleep` as synchronization. Set mtimes explicitly with `File::set_modified`. Poll with a deadline only when waiting on a child process.
- Compare collections order-independently or use `BTreeMap`. Never `HashMap` in assertions.
- Live-network tests are `#[ignore = "reason"]`.

**Real binary**
- Anything that reads or writes `config.toml`, `state.toml` or `mpv-log` has at least one test that runs the real binary (`env!("CARGO_BIN_EXE_tsuzuki")`) against a temp `HOME`/XDG. One per area, not per flag.

**Invariants that must always have a test** (add one if missing)
- Topology: a directory equal to a tracked root (canonical path) is never a series, at every site that decides series-ness (pickers, positional/`--root` resolution, pause/drop, sync, reconcile, exclude).
- Ordering: directories before a level's loose files; numbered natural sort; exclusions applied before sort; symlink cycle terminates.
- Script-log parsing: redirect entries skipped; malformed entries skipped without aborting; a missing or outdated mpv script reported by `doctor`.
- mpv target: every `install` value; auto order (native, then Flatpak); pinned-but-missing errors, never falls back; `/snap/bin` mpv is not native. `tsuzuki`/`start` block on a missing target script and never spawn mpv; other commands stay silent; doctor checks and fixes only the target; logs merge regardless of target.
- Thresholds: a position below `resume_seconds` never creates or overwrites state; the position check wins over completion on short files; script `eof` is `Completed`; absence alone never moves state.
- MAL: never write a lower episode; paused and dropped excluded; push count is the watched count (cursor - 1, or the cursor for `Completed`); only `Completed` marks a MAL entry finished; status moves forward only.
- `exclude`/`pause`/`drop`: legal transitions only; no-record error; idempotent repeat; absolute exclude path rejected; `pause`/`drop` keep the stored position.
- State: write is atomic (no partial file); unchanged script-log entries don't bump `updated_at`.

**Verification**
- Gate: `cargo test`, `cargo fmt -p tsuzuki --check`, `cargo clippy -p tsuzuki --no-deps --all-targets -- -D warnings`.
- Perf is mandatory. After touching anything that reads the filesystem or the mpv-log, run `cargo test --release --test perf -- --ignored --nocapture` and compare with the same run on the previous commit. Report both numbers. A slowdown over about 20% needs a fix or an explicit reason. A change that adds a layout adds it to `tests/perf.rs` too.
- `cargo mutants --in-diff <diff>` is for changes to reconcile, state, sync or mpv resolution. Report survivors or say why they're equivalent. Skip it elsewhere. Run it before and after any test cleanup, and the surviving set must not grow.
- Grep every site that decides the same concept as the change, and confirm each is covered by a row of the table that owns it.

## Code comments
- Short, clear, focused; explain only the code they sit on. No diff/change notes ("added", "now", "was").

## Git
- After any change, suggest a commit message.
- Only commit when asked. Messages short, focused, conventional-style (`feat:`, `fix:`, `docs:`), never mention AI or add co-author lines.
- NEVER `git tag`. Tags trigger GitHub/PyPI releases; the maintainer does that manually.

## CHANGELOG.md
Every user-visible change gets one very short bullet under `## [Unreleased]`.
