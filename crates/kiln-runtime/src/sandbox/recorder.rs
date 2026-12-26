//! Records what a station's agent does while it runs, for the GUI: the actions read from its output, and the lease that
//! keeps the run listed. It only watches. A write that fails never changes the run: it is reported on stderr and tried
//! again, and it waits only briefly for the database lock (`store::feed`).
//!
//! It is called on the thread that checks the run's deadline (`Watch`), so it writes at most once a second.

use kiln_core::activity::{Action, actions_in};
use kiln_core::sandbox::Watch;

use crate::store::feed::RunKey;
use crate::store::{Store, StoreError};

/// The most actions a run keeps; the feed says when more were left out.
const MAX_ACTIONS: usize = 5000;
/// How often the run's lease is renewed, in seconds.
const RENEW_SECS: u64 = 60;
/// How often deleting a withheld feed is tried: each try waits only briefly, and what stays would be shown.
const WITHHOLD_TRIES: u32 = 5;

/// Whether the run's feed has its row. No action is stored without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feed {
    NotBegun,
    Begun,
    /// It could not be begun twice: nothing is recorded.
    Off,
}

/// Not `Debug`: it holds the run's secrets.
pub(crate) struct Recorder<'a> {
    store: &'a Store,
    key: RunKey<'a>,
    secrets: Vec<String>,
    lease_secs: i64,
    now: &'a dyn Fn() -> i64,
    feed: Feed,
    /// Actions not yet stored, each with when it was seen.
    pending: Vec<(i64, Action)>,
    /// How many actions were taken, stored or pending.
    taken: usize,
    capped: bool,
    /// The feed does not say yet that it is capped.
    cap_unwritten: bool,
    /// The second of the last writes.
    written_at: Option<i64>,
    renewed_at: Option<i64>,
    reported: bool,
}

impl<'a> Recorder<'a> {
    /// Begins the run's feed. `secrets` are masked in every action; the lease is renewed to `lease_secs` from then on.
    pub(crate) fn new(store: &'a Store, key: RunKey<'a>, secrets: &[String], lease_secs: i64, now: &'a dyn Fn() -> i64) -> Recorder<'a> {
        let mut recorder = Recorder {
            store,
            key,
            secrets: secrets.to_vec(),
            lease_secs,
            now,
            feed: Feed::NotBegun,
            pending: Vec::new(),
            taken: 0,
            capped: false,
            cap_unwritten: false,
            written_at: None,
            renewed_at: None,
            reported: false,
        };
        recorder.begin();
        recorder
    }

    /// Masks `secrets` too, from here on.
    pub(crate) fn mask_too(&mut self, secrets: &[String]) {
        self.secrets.extend_from_slice(secrets);
    }

    /// Reports the run's first failed write on stderr; the later ones are not repeated.
    pub(crate) fn report(&mut self, what: &str, error: &StoreError) {
        if !self.reported {
            self.reported = true;
            eprintln!("kiln: the run of {}: {what}: {error}", self.key.issue);
        }
    }

    /// Stores what is pending. With `withhold`, drops it instead and deletes what was stored. Nothing is added after this.
    pub(crate) fn finish(mut self, withhold: bool) {
        if !withhold {
            self.flush();
            return;
        }
        self.pending.clear();
        // Without a row nothing was stored, and the row is what says why there is nothing.
        if self.feed != Feed::Begun && !self.begin() {
            return;
        }
        for attempt in 1..=WITHHOLD_TRIES {
            match self.store.withhold_feed(&self.key) {
                Ok(()) => return,
                Err(e) if attempt == WITHHOLD_TRIES => {
                    eprintln!("kiln: the run of {}: its actions could not be withheld and may still be shown: {e}", self.key.issue);
                }
                Err(_) => {}
            }
        }
    }

    fn begin(&mut self) -> bool {
        match self.store.begin_feed(&self.key, self.key.started_at) {
            Ok(()) => {
                self.feed = Feed::Begun;
                true
            }
            Err(e) => {
                self.report("its actions were not stored", &e);
                false
            }
        }
    }

    /// Whether there is anything the feed does not hold yet.
    fn has_unwritten(&self) -> bool {
        !self.pending.is_empty() || self.cap_unwritten
    }

    fn renew_lease(&mut self, now: i64) {
        let RunKey { repo, issue, station, started_at } = self.key;
        match self.store.begin_run_briefly(repo, issue, station, started_at, now.saturating_add(self.lease_secs)) {
            Ok(()) => self.renewed_at = Some(now),
            Err(e) => self.report("its lease was not renewed", &e),
        }
    }

    /// Stores the pending actions; what cannot be stored stays for the next try.
    fn flush(&mut self) {
        if !self.has_unwritten() {
            return;
        }
        if self.feed == Feed::NotBegun && !self.begin() {
            self.feed = Feed::Off;
            self.pending.clear();
        }
        if self.feed != Feed::Begun {
            return;
        }
        match self.store.add_actions(&self.key, &self.pending, self.capped) {
            Ok(()) => {
                self.pending.clear();
                self.cap_unwritten = false;
            }
            Err(e) => self.report("its actions were not stored", &e),
        }
    }
}

impl Watch for Recorder<'_> {
    fn line(&mut self, line: &str) {
        if self.capped || self.feed == Feed::Off {
            return;
        }
        let actions = actions_in(line, &self.secrets);
        if actions.is_empty() {
            return;
        }
        let at = (self.now)();
        for action in actions {
            if self.taken == MAX_ACTIONS {
                self.capped = true;
                self.cap_unwritten = true;
                break;
            }
            self.taken += 1;
            self.pending.push((at, action));
        }
    }

    fn tick(&mut self) {
        let now = (self.now)();
        let renew = self.renewed_at.is_none_or(|at| now.abs_diff(at) >= RENEW_SECS);
        if self.written_at == Some(now) || (!renew && !self.has_unwritten()) {
            return;
        }
        self.written_at = Some(now);
        if renew {
            self.renew_lease(now);
        }
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::thread;
    use std::time::Duration;

    use kiln_core::sandbox::Watch;
    use rusqlite::Connection;

    use super::Recorder;
    use crate::sandbox::runner_testkit::{new_store, tool_line};
    use crate::store::feed::RunKey;

    const KEY: RunKey<'static> = RunKey { repo: "o/r", issue: "CLM-1", station: "implement", started_at: 1000 };
    const LEASE: i64 = 1200;

    fn line(command: &str) -> String {
        tool_line("Bash", &serde_json::json!({ "command": command }))
    }

    fn other(dir: &tempfile::TempDir) -> Connection {
        Connection::open(dir.path().join("t.db")).unwrap()
    }

    /// The stored action texts, in order.
    fn texts(db: &Connection) -> Vec<String> {
        let mut statement = db.prepare("SELECT text FROM station_actions ORDER BY seq").unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    /// Each feed's `withheld`.
    fn withheld(db: &Connection) -> Vec<bool> {
        let mut statement = db.prepare("SELECT withheld FROM station_feeds").unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn actions_are_written_at_most_once_a_second() {
        let (dir, store) = new_store();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("first"));
        recorder.tick();
        recorder.line(&line("second"));
        recorder.tick();
        assert_eq!(texts(&other(&dir)), ["first"]);
        clock.set(1001);
        recorder.tick();
        assert_eq!(texts(&other(&dir)), ["first", "second"]);
    }

    #[test]
    fn a_batch_that_could_not_be_written_goes_with_the_next() {
        let (dir, store) = new_store();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        recorder.line(&line("first"));
        recorder.tick();
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.line(&line("second"));
        clock.set(1001);
        recorder.tick();
        assert_eq!(texts(&other(&dir)), ["first", "second"]);
    }

    #[test]
    fn a_feed_that_could_not_be_begun_is_begun_before_the_first_add() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let now = || 1000;
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.line(&line("first"));
        recorder.finish(false);
        assert_eq!(texts(&other(&dir)), ["first"]);
        assert_eq!(withheld(&other(&dir)), [false]);
    }

    #[test]
    fn a_feed_that_cannot_be_begun_twice_records_nothing() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("first"));
        recorder.tick();
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.line(&line("second"));
        clock.set(1001);
        recorder.tick();
        recorder.finish(false);
        assert!(texts(&other(&dir)).is_empty());
        assert!(withheld(&other(&dir)).is_empty());
    }

    #[test]
    fn withholding_drops_what_is_pending_and_tries_again_until_it_is_done() {
        let (dir, store) = new_store();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("stored"));
        recorder.tick();
        recorder.line(&line("pending"));
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Longer than one brief write waits, shorter than all the tries together.
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(450));
            lock.execute_batch("ROLLBACK").unwrap();
        });
        recorder.finish(true);
        release.join().unwrap();
        assert!(texts(&other(&dir)).is_empty());
        assert_eq!(withheld(&other(&dir)), [true]);
    }

    #[test]
    fn a_withheld_run_whose_feed_was_never_begun_still_says_so() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let now = || 1000;
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.line(&line("first"));
        recorder.finish(true);
        assert!(texts(&other(&dir)).is_empty());
        assert_eq!(withheld(&other(&dir)), [true]);
    }
}
