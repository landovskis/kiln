//! Records what a station's agent does while it runs, for the workbench: the actions read from its output, and the lease that
//! keeps the run listed. It only watches. A write that fails never changes the run: it is reported on stderr and tried
//! again, and it waits only briefly for the database lock (`store::feed`).
//!
//! It is called on the thread that checks the run's deadline (`Watch`), so it writes at most once a second.

use std::fmt::Display;

use kiln_core::activity::{Action, actions_in};
use kiln_core::sandbox::Watch;

use crate::store::feed::RunKey;
use crate::store::{Store, StoreError};

/// The most actions a run keeps; the feed says when more were left out.
const MAX_ACTIONS: usize = 5000;
/// How often the run's lease is renewed, in seconds.
const RENEW_SECS: u64 = 60;
/// How often a write at the run's end is tried: each try waits only briefly, and there is no later one.
const FINAL_TRIES: u32 = 5;

/// Not `Debug`: it holds the run's secrets.
pub(crate) struct Recorder<'a> {
    store: &'a Store,
    key: RunKey<'a>,
    secrets: Vec<String>,
    lease_secs: i64,
    now: &'a dyn Fn() -> i64,
    /// Whether the run's feed has its row. No action is stored without one.
    begun: bool,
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
            begun: false,
            pending: Vec::new(),
            taken: 0,
            capped: false,
            cap_unwritten: false,
            written_at: None,
            renewed_at: None,
            reported: false,
        };
        if let Err(e) = recorder.begin() {
            recorder.report("its actions are not stored yet and will be tried again", &e);
        }
        recorder
    }

    /// Masks `secrets` too, from here on.
    pub(crate) fn mask_too(&mut self, secrets: &[String]) {
        self.secrets.extend_from_slice(secrets);
    }

    /// What is said on stderr about a failed write: the run, so that its feed can be found, and nothing it did.
    fn message(&self, what: &str, error: &dyn Display) -> String {
        let RunKey { repo, issue, station, started_at } = self.key;
        format!("kiln: the run of {repo} {issue} {station} started at {started_at}: {what}: {error}")
    }

    /// Reports the run's first failed write on stderr; the later ones are not repeated.
    pub(crate) fn report(&mut self, what: &str, error: &StoreError) {
        if !self.reported {
            self.reported = true;
            eprintln!("{}", self.message(what, error));
        }
    }

    /// Stores what is pending. With `withhold`, drops it instead and deletes what was stored. Nothing is added after this.
    /// What cannot be written here is lost, so each write is tried several times and its failure always reported.
    pub(crate) fn finish(mut self, withhold: bool) {
        if !withhold {
            self.store_the_rest();
            return;
        }
        self.pending.clear();
        for attempt in 1..=FINAL_TRIES {
            match self.withhold() {
                Ok(()) => return,
                Err(e) if attempt == FINAL_TRIES => {
                    // Without a row nothing was stored, so nothing can be shown.
                    let what = if self.begun {
                        "its actions could not be withheld and may still be shown"
                    } else {
                        "that its actions are withheld could not be recorded"
                    };
                    eprintln!("{}", self.message(what, &e));
                }
                Err(_) => {}
            }
        }
    }

    /// Deletes what was stored and marks the feed withheld. The row is what says why there is nothing, so a feed never
    /// begun is begun first.
    fn withhold(&mut self) -> Result<(), StoreError> {
        if !self.begun {
            self.begin()?;
        }
        self.store.withhold_feed(&self.key)
    }

    fn store_the_rest(&mut self) {
        for attempt in 1..=FINAL_TRIES {
            match self.flush() {
                Ok(()) => return,
                Err(e) if attempt == FINAL_TRIES => {
                    eprintln!("{}", self.message("its last actions were not stored", &e));
                    return;
                }
                Err(_) => {}
            }
        }
    }

    fn begin(&mut self) -> Result<(), StoreError> {
        self.store.begin_feed(&self.key, self.key.started_at)?;
        self.begun = true;
        Ok(())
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
    fn flush(&mut self) -> Result<(), StoreError> {
        if !self.has_unwritten() {
            return Ok(());
        }
        if !self.begun {
            self.begin()?;
        }
        self.store.add_actions(&self.key, &self.pending, self.capped)?;
        self.pending.clear();
        self.cap_unwritten = false;
        Ok(())
    }
}

impl Watch for Recorder<'_> {
    fn line(&mut self, line: &str) {
        if self.capped {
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
        if let Err(e) = self.flush() {
            self.report("its actions are not stored yet and will be tried again", &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::thread;
    use std::time::Duration;

    use kiln_core::sandbox::Watch;
    use rusqlite::Connection;

    use super::{MAX_ACTIONS, Recorder};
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
    fn a_feed_that_could_not_be_begun_is_tried_again_at_most_once_a_second() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("first"));
        recorder.tick();
        clock.set(1001);
        recorder.line(&line("second"));
        recorder.tick();
        lock.execute_batch("ROLLBACK").unwrap();
        // The same second: nothing is tried yet.
        recorder.tick();
        assert!(withheld(&other(&dir)).is_empty());
        clock.set(1002);
        recorder.tick();
        assert_eq!(texts(&other(&dir)), ["first", "second"]);
    }

    #[test]
    fn a_feed_never_begun_keeps_no_more_than_a_run_keeps() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let now = || 1000;
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        for _ in 0..=MAX_ACTIONS {
            recorder.line(&line("x"));
        }
        recorder.tick();
        assert_eq!(recorder.pending.len(), MAX_ACTIONS);
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.finish(false);
        assert_eq!(texts(&other(&dir)).len(), MAX_ACTIONS);
        let capped: bool = other(&dir).query_row("SELECT capped FROM station_feeds", [], |r| r.get(0)).unwrap();
        assert!(capped);
    }

    #[test]
    fn a_feed_withheld_after_failed_writes_stores_nothing() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let clock = Cell::new(1000);
        let now = || clock.get();
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("first"));
        recorder.tick();
        clock.set(1001);
        recorder.tick();
        lock.execute_batch("ROLLBACK").unwrap();
        recorder.finish(true);
        assert!(texts(&other(&dir)).is_empty());
        assert_eq!(withheld(&other(&dir)), [true]);
    }

    #[test]
    fn a_message_says_which_run_it_is_about_and_nothing_the_run_did() {
        let (_dir, store) = new_store();
        let now = || 1000;
        let secrets = ["s3cr3t-value".to_string()];
        let mut recorder = Recorder::new(&store, KEY, &secrets, LEASE, &now);
        recorder.line(&line("rm -rf build"));
        let message = recorder.message("its actions could not be withheld and may still be shown", &"the database is locked");
        assert_eq!(
            message,
            "kiln: the run of o/r CLM-1 implement started at 1000: its actions could not be withheld and may still be shown: the database is locked"
        );
    }

    #[test]
    fn the_last_batch_is_tried_again_until_it_is_stored() {
        let (dir, store) = new_store();
        let now = || 1000;
        let mut recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        recorder.line(&line("last"));
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(450));
            lock.execute_batch("ROLLBACK").unwrap();
        });
        recorder.finish(false);
        release.join().unwrap();
        assert_eq!(texts(&other(&dir)), ["last"]);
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
    fn a_feed_never_begun_is_tried_again_at_the_end_until_it_says_it_is_withheld() {
        let (dir, store) = new_store();
        let lock = other(&dir);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let now = || 1000;
        let recorder = Recorder::new(&store, KEY, &[], LEASE, &now);
        // Longer than one brief write waits, shorter than all the tries together.
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(450));
            lock.execute_batch("ROLLBACK").unwrap();
        });
        recorder.finish(true);
        release.join().unwrap();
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
