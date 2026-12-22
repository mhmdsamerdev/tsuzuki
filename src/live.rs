//! Shows the series that are ready while a slow drive is still being read.
//!
//! The full lookup runs in the background exactly as it would in the
//! foreground. Only if it outlasts [`GRACE`] does a second lookup collect the
//! series that need no link followed, so there is something correct to show.
//! A series is shown only once its lookup is done, never as a placeholder.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console::{Term, truncate_str};

use crate::overview::SeriesOverview;
use crate::picker::{self, Row, Updates};
use crate::series::{Reach, is_linked};
use crate::state::{self, State};

/// How long a lookup may take before anything is shown about it.
pub const GRACE: Duration = Duration::from_millis(150);

const NOTICE: &str = "Waiting for the drive…";

/// The reconciled state and the series to show, as far as `reach` goes.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub state: State,
    pub items: Vec<SeriesOverview>,
    pub reach: Reach,
}

type Lookup = Arc<dyn Fn(Reach) -> Snapshot + Send + Sync>;

/// A lookup that may still be running, with the best result so far.
pub struct Loading {
    latest: Snapshot,
    /// Snapshots still to come; `None` when the lookup ran in the foreground.
    rest: Option<Receiver<Snapshot>>,
    /// Limits the items to one stored root.
    scope: Option<String>,
    /// Items are on screen: later ones are only added below them.
    shown: bool,
    /// What `state.toml` holds.
    saved: State,
    state_path: PathBuf,
    save_error: Option<io::Error>,
}

impl Loading {
    /// Runs `lookup`. With `live` it returns after about [`GRACE`] with
    /// whatever is ready, else only when everything is.
    pub fn start(lookup: Lookup, saved: State, state_path: &Path, live: bool) -> Self {
        Self::start_with(lookup, saved, state_path, live.then_some(GRACE))
    }

    fn start_with(
        lookup: Lookup,
        saved: State,
        state_path: &Path,
        grace: Option<Duration>,
    ) -> Self {
        let mut loading = Self {
            latest: Snapshot {
                state: saved.clone(),
                items: Vec::new(),
                reach: Reach::AniCli,
            },
            rest: None,
            scope: None,
            shown: false,
            saved,
            state_path: state_path.to_path_buf(),
            save_error: None,
        };
        let Some(grace) = grace else {
            loading.absorb(lookup(Reach::Everything));
            return loading;
        };

        let (tx, rx) = mpsc::channel();
        spawn_lookup(&lookup, &tx, &[Reach::Everything]);
        match rx.recv_timeout(grace) {
            Ok(full) => {
                loading.absorb(full);
                return loading;
            }
            Err(RecvTimeoutError::Timeout) => {
                spawn_lookup(&lookup, &tx, &[Reach::AniCli, Reach::Unlinked]);
            }
            Err(RecvTimeoutError::Disconnected) => {}
        }
        drop(tx);
        let deadline = Instant::now() + grace;
        while loading.latest.reach == Reach::AniCli {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(snapshot) => loading.absorb(snapshot),
                Err(_) => break,
            }
        }
        loading.rest = Some(rx);
        loading
    }

    pub fn is_complete(&self) -> bool {
        self.latest.reach == Reach::Everything
    }

    pub fn state(&self) -> &State {
        &self.latest.state
    }

    pub fn items(&self) -> &[SeriesOverview] {
        &self.latest.items
    }

    /// Keeps only the series of `scope`, a stored root, now and later.
    pub fn limit_to(&mut self, scope: Option<String>) {
        self.scope = scope;
        let scope = &self.scope;
        self.latest.items.retain(|o| in_scope(scope, o));
    }

    /// Takes in a newer snapshot; the final one is saved at once. Shown items
    /// keep their place, so the row under the cursor never changes.
    fn absorb(&mut self, mut snapshot: Snapshot) {
        let scope = &self.scope;
        snapshot.items.retain(|o| in_scope(scope, o));
        if self.shown {
            let mut items = std::mem::take(&mut self.latest.items);
            for fresh in snapshot.items {
                match items
                    .iter_mut()
                    .find(|o| o.root == fresh.root && o.name == fresh.name)
                {
                    Some(shown) => *shown = fresh,
                    None => items.push(fresh),
                }
            }
            snapshot.items = items;
        }
        self.latest = snapshot;
        if self.is_complete() {
            self.save();
        }
    }

    /// Writes the reconciled state if it differs from `state.toml`.
    pub fn save(&mut self) {
        if self.latest.state == self.saved {
            return;
        }
        match state::write(&self.state_path, &self.latest.state) {
            Ok(()) => self.saved = self.latest.state.clone(),
            Err(e) => self.save_error = Some(e),
        }
    }

    /// The error of the last failed [`Self::save`].
    pub fn take_save_error(&mut self) -> Option<io::Error> {
        self.save_error.take()
    }

    /// Blocks for the next snapshot.
    fn step(&mut self) {
        let next = self.rest.as_ref().and_then(|rest| rest.recv().ok());
        self.absorb(next.expect("the library lookup ended without a result"));
    }

    fn wait_until(&mut self, ready: impl Fn(&Self) -> bool) {
        if self.is_complete() || ready(self) {
            return;
        }
        let _notice = Notice::after(Duration::ZERO);
        while !self.is_complete() && !ready(self) {
            self.step();
        }
    }

    /// Waits until there is something to show, or nothing more to come.
    pub fn wait_for_any(&mut self) {
        self.wait_until(|l| !l.latest.items.is_empty());
    }

    /// Waits until the roots are readable and, if `series` is linked under any
    /// of `expanded_roots`, until everything is done: only then is its own
    /// record up to date.
    pub fn wait_for_target(&mut self, series: Option<&str>, expanded_roots: &[PathBuf]) {
        self.wait_until(|l| l.latest.reach != Reach::AniCli);
        let linked = series.is_some_and(|name| {
            expanded_roots
                .iter()
                .any(|root| is_linked(&root.join(name)))
        });
        if linked {
            self.wait_until(|_| false);
        }
    }

    /// Opens the picker on the ready series and adds the rest as they come.
    /// Returns the state to act on (saved) and the pick, `None` if cancelled.
    /// With `many_sources` rows are tagged from the start, so tags don't pop up
    /// when a row of another root arrives.
    pub fn pick(
        mut self,
        prompt: &str,
        many_sources: bool,
        label: fn(&SeriesOverview) -> String,
        select: impl FnOnce(&str, &[Row], Updates) -> Option<usize>,
    ) -> (Self, Option<SeriesOverview>) {
        self.shown = true;
        let always_tag = many_sources && self.scope.is_none();
        let to_rows = move |items: &[SeriesOverview]| {
            picker::rows(items, label, |o| o.root.as_str(), always_tag)
        };
        let rows = to_rows(&self.latest.items);
        let rest = self.rest.take();
        let shared = Arc::new(Mutex::new(Some(self)));

        let theirs = Arc::clone(&shared);
        let updates = Box::new(move || {
            let snapshot = rest.as_ref()?.recv().ok()?;
            let mut guard = theirs.lock().unwrap_or_else(PoisonError::into_inner);
            // Taken back below: the picker is closed.
            let loading = guard.as_mut()?;
            loading.absorb(snapshot);
            Some((to_rows(&loading.latest.items), loading.is_complete()))
        });
        let picked = select(prompt, &rows, updates);

        let mut loading = shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("only taken here");
        loading.save();
        let picked = picked.map(|index| loading.latest.items[index].clone());
        (loading, picked)
    }

    /// Waits for everything, drawing `lines` of what is ready on `term` in the
    /// meantime. The drawing is erased before returning.
    pub fn preview(&mut self, term: &Term, lines: impl Fn(&[SeriesOverview]) -> Vec<String>) {
        while !self.is_complete() {
            let (rows, cols) = term.size();
            let frame = preview_frame(lines(&self.latest.items), rows.into(), cols.into());
            let _ = term.write_str(&format!("{}\n", frame.join("\n")));
            self.step();
            let _ = term.clear_last_lines(frame.len());
        }
    }
}

fn in_scope(scope: &Option<String>, o: &SeriesOverview) -> bool {
    scope.as_deref().is_none_or(|root| root == o.root)
}

/// Sends one snapshot per reach, in order, from a thread of its own.
fn spawn_lookup(lookup: &Lookup, tx: &Sender<Snapshot>, reaches: &'static [Reach]) {
    let (lookup, tx) = (Arc::clone(lookup), tx.clone());
    std::thread::spawn(move || {
        for &reach in reaches {
            if tx.send(lookup(reach)).is_err() {
                return;
            }
        }
    });
}

/// `lines` and the waiting line, cut so nothing wraps or scrolls: only then
/// can it be erased cleanly.
fn preview_frame(mut lines: Vec<String>, term_rows: usize, term_cols: usize) -> Vec<String> {
    lines.truncate(term_rows.saturating_sub(2));
    lines.push(NOTICE.to_string());
    let width = term_cols.saturating_sub(1).max(1);
    lines
        .iter()
        .map(|line| truncate_str(line, width, "…").into_owned())
        .collect()
}

/// Shows [`NOTICE`] on a terminal's stderr if it lives longer than its delay,
/// and erases it when dropped.
pub struct Notice(Option<(Sender<()>, JoinHandle<()>)>);

impl Notice {
    pub fn after(delay: Duration) -> Self {
        let term = Term::stderr();
        if !term.is_term() {
            return Self(None);
        }
        let (tx, rx) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            if rx.recv_timeout(delay) == Err(RecvTimeoutError::Timeout) {
                let _ = term.write_str(NOTICE);
                let _ = rx.recv();
                let _ = term.clear_line();
            }
        });
        Self(Some((tx, thread)))
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if let Some((tx, thread)) = self.0.take() {
            drop(tx);
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ani_cli;
    use crate::state::{SeriesRecord, Status};
    use crate::testutil::{TempDir, tempdir};

    const ROOT: &str = "/Anime";
    /// Long enough that only a missing snapshot could run it out.
    const LONG: Duration = Duration::from_secs(20);

    fn item(root: &str, name: &str, episode: u32) -> SeriesOverview {
        SeriesOverview {
            root: root.to_string(),
            name: name.to_string(),
            status: Some(Status::InProgress),
            episode_number: Some(episode),
            season_number: None,
            position_seconds: Some(0.0),
            file_count: 0,
            loose_video: false,
        }
    }

    /// A snapshot whose state holds one record per item.
    fn snapshot(reach: Reach, items: &[SeriesOverview]) -> Snapshot {
        let series = items.iter().map(|o| SeriesRecord {
            root: o.root.clone(),
            name: o.name.clone(),
            status: Status::InProgress,
            current_relative_path: String::new(),
            position_seconds: 0.0,
            episode_number: o.episode_number,
            updated_at: 1,
            mal_episode_awareness: None,
            season_number: None,
        });
        Snapshot {
            state: State {
                series: series.collect(),
                mal_links: Vec::new(),
            },
            items: items.to_vec(),
            reach,
        }
    }

    /// A library whose full lookup blocks until `wake` is called.
    struct SlowDrive {
        dir: TempDir,
        gate: Sender<()>,
        lookup: Lookup,
        full: Snapshot,
    }

    impl SlowDrive {
        fn new(early: &[SeriesOverview], full: &[SeriesOverview]) -> Self {
            let ani: Vec<_> = early
                .iter()
                .filter(|o| o.root == ani_cli::ROOT)
                .cloned()
                .collect();
            let (ani, early, full) = (
                snapshot(Reach::AniCli, &ani),
                snapshot(Reach::Unlinked, early),
                snapshot(Reach::Everything, full),
            );
            let (gate, blocked) = mpsc::channel();
            let blocked = Mutex::new(blocked);
            let result = full.clone();
            let lookup: Lookup = Arc::new(move |reach| match reach {
                Reach::AniCli => ani.clone(),
                Reach::Unlinked => early.clone(),
                Reach::Everything => {
                    let _ = blocked.lock().unwrap().recv();
                    result.clone()
                }
            });
            Self {
                dir: tempdir().unwrap(),
                gate,
                lookup,
                full,
            }
        }

        fn state_path(&self) -> PathBuf {
            self.dir.path().join("state.toml")
        }

        /// Starts with the drive asleep and takes in the early snapshots.
        fn start(&self) -> Loading {
            let mut loading = Loading::start_with(
                Arc::clone(&self.lookup),
                State::default(),
                &self.state_path(),
                Some(Duration::ZERO),
            );
            while loading.latest.reach == Reach::AniCli {
                loading.step();
            }
            loading
        }

        fn wake(&self) {
            self.gate.send(()).unwrap();
        }

        fn stored(&self) -> State {
            state::read(&self.state_path()).unwrap()
        }
    }

    fn label(o: &SeriesOverview) -> String {
        format!("{} {}", o.name, o.episode_number.unwrap())
    }

    fn labels(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.label.as_str()).collect()
    }

    #[test]
    fn start_returns_only_the_full_result_when_it_is_quick_or_not_live() {
        let items = [item(ROOT, "Linked", 1), item(ROOT, "Plain", 2)];
        for grace in [None, Some(LONG)] {
            let drive = SlowDrive::new(&items[1..], &items);
            drive.wake();
            let loading = Loading::start_with(
                Arc::clone(&drive.lookup),
                State::default(),
                &drive.state_path(),
                grace,
            );
            assert_eq!(loading.latest, drive.full, "{grace:?}");
            assert_eq!(drive.stored(), drive.full.state, "{grace:?}");
        }
    }

    #[test]
    fn pick_before_the_drive_answers_saves_only_what_was_ready() {
        let early = [item(ani_cli::ROOT, "Show", 9), item(ROOT, "Plain", 2)];
        let full = [early[1].clone(), item(ROOT, "Linked", 4), early[0].clone()];
        for (choice, want) in [(Some(0), Some(early[0].clone())), (None, None)] {
            let drive = SlowDrive::new(&early, &full);
            let (loading, picked) = drive.start().pick("P", true, label, |_, rows, _| {
                assert_eq!(labels(rows), ["Show 9", "Plain 2"]);
                choice
            });
            assert_eq!(picked, want);
            let ready = snapshot(Reach::Unlinked, &early).state;
            assert_eq!(*loading.state(), ready);
            assert_eq!(drive.stored(), ready);
        }
    }

    #[test]
    fn pick_adds_late_series_below_and_keeps_every_shown_row_in_place() {
        let early = [item(ani_cli::ROOT, "Show", 9), item(ROOT, "Plain", 2)];
        // (what the full lookup finds, rows afterwards)
        let cases: [(&[SeriesOverview], &[&str]); 2] = [
            (
                &[
                    item(ROOT, "Linked", 4),
                    early[1].clone(),
                    item("/TV", "Plain", 7),
                    early[0].clone(),
                ],
                &["Show 9", "Plain 2", "Linked 4", "Plain 7"],
            ),
            // The linked series turned out finished: nothing is added.
            (
                &[early[1].clone(), early[0].clone()],
                &["Show 9", "Plain 2"],
            ),
        ];
        for (full, want) in cases {
            let drive = SlowDrive::new(&early, full);
            let last = want.len() - 1;
            let (_, picked) = drive.start().pick("P", true, label, |_, _, mut updates| {
                drive.wake();
                let (rows, done) = updates().unwrap();
                assert_eq!(labels(&rows), want);
                assert!(done);
                Some(last)
            });
            assert_eq!(picked.map(|o| label(&o)).as_deref(), want.last().copied());
            assert_eq!(drive.stored(), drive.full.state);
        }
    }

    #[test]
    fn wait_for_any_skips_early_results_with_nothing_to_show() {
        let full = [item(ROOT, "Linked", 4), item("/TV", "Other", 1)];
        for (found, want) in [(&full[..], &full[..1]), (&[], &[])] {
            let drive = SlowDrive::new(&[item("/TV", "Plain", 1)], found);
            let mut loading = drive.start();
            loading.limit_to(Some(ROOT.to_string()));
            drive.wake();
            loading.wait_for_any();
            assert!(loading.is_complete());
            assert_eq!(loading.items(), want);
        }
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_target_waits_for_the_drive_only_when_the_series_is_linked() {
        let drive = SlowDrive::new(&[], &[]);
        let root = drive.dir.path().join("Anime");
        std::fs::create_dir_all(root.join("Plain")).unwrap();
        std::os::unix::fs::symlink("/nowhere", root.join("Linked")).unwrap();
        let roots = [root];

        let mut loading = drive.start();
        for series in [None, Some("Plain"), Some("Unknown")] {
            loading.wait_for_target(series, &roots);
            assert!(!loading.is_complete(), "{series:?}");
        }
        drive.wake();
        loading.wait_for_target(Some("Linked"), &roots);
        assert!(loading.is_complete());
    }

    #[test]
    fn preview_frame_never_fills_or_wraps_the_terminal() {
        let lines: Vec<String> = ["In progress:", "  Monster — ep. 9"]
            .map(String::from)
            .to_vec();
        let cases: [(usize, usize, &[&str]); 3] = [
            (24, 80, &["In progress:", "  Monster — ep. 9", NOTICE]),
            (3, 80, &["In progress:", NOTICE]),
            (24, 11, &["In progre…", "  Monster…", "Waiting f…"]),
        ];
        for (rows, cols, want) in cases {
            assert_eq!(preview_frame(lines.clone(), rows, cols), want);
        }
    }
}
