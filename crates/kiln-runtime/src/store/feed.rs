//! What each station run's agent did, kept for the GUI to show while it runs: one row per run (`station_feeds`) and one
//! per action (`station_actions`). A run is (repo, issue, station, started_at), which `station_runs` and
//! `station_attempts` already carry. Every write here waits only briefly for the database lock, so that showing a run
//! never holds it up.

use std::time::Duration;

use kiln_core::activity::Action;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::store::{BUSY_TIMEOUT, Store, StoreError};

/// The longest a feed or lease write waits for the database lock.
const BRIEF_TIMEOUT: Duration = Duration::from_millis(200);

/// Feeds of runs that started longer ago than this, in seconds, are deleted when a run starts.
const KEPT_SECONDS: i64 = 7 * 24 * 60 * 60;

pub(crate) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS station_feeds (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
            run_started_at INTEGER NOT NULL, withheld INTEGER NOT NULL, capped INTEGER NOT NULL, last_action_at INTEGER,
            PRIMARY KEY (repo, issue, station, run_started_at));
        CREATE TABLE IF NOT EXISTS station_actions (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
            run_started_at INTEGER NOT NULL, seq INTEGER NOT NULL, at INTEGER NOT NULL, tool TEXT NOT NULL,
            text TEXT NOT NULL, PRIMARY KEY (repo, issue, station, run_started_at, seq));
        -- Old feeds are deleted by age while the write lock is held.
        CREATE INDEX IF NOT EXISTS station_actions_by_start ON station_actions (run_started_at);",
    )
}

/// The run a feed belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunKey<'a> {
    pub repo: &'a str,
    pub issue: &'a str,
    pub station: &'a str,
    pub started_at: i64,
}

/// Puts the usual busy timeout back when dropped.
struct RestoreTimeout<'a>(&'a Connection);

impl Drop for RestoreTimeout<'_> {
    fn drop(&mut self) {
        // It fails only on a connection that is closed already, and there is nothing to restore on one.
        let _ = self.0.busy_timeout(BUSY_TIMEOUT);
    }
}

const THIS_RUN: &str = "repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4";

impl Store {
    /// Runs `write` waiting at most `BRIEF_TIMEOUT` for each lock it needs.
    fn briefly<T>(&self, write: impl FnOnce() -> Result<T, StoreError>) -> Result<T, StoreError> {
        let _restore = RestoreTimeout(&self.db);
        self.db.busy_timeout(BRIEF_TIMEOUT)?;
        write()
    }

    /// `write` in one transaction that holds the write lock from its start, briefly.
    fn write_briefly(&self, write: impl FnOnce(&Connection) -> rusqlite::Result<()>) -> Result<(), StoreError> {
        self.briefly(|| {
            let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
            write(&tx)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Starts the run's feed, empty, and deletes the feeds older than seven days at `now`.
    pub fn begin_feed(&self, key: &RunKey, now: i64) -> Result<(), StoreError> {
        let run = params![key.repo, key.issue, key.station, key.started_at];
        let oldest = now.saturating_sub(KEPT_SECONDS);
        self.write_briefly(|db| {
            for table in ["station_actions", "station_feeds"] {
                db.execute(&format!("DELETE FROM {table} WHERE run_started_at < ?1"), [oldest])?;
                db.execute(&format!("DELETE FROM {table} WHERE {THIS_RUN}"), run)?;
            }
            db.execute("INSERT INTO station_feeds (repo, issue, station, run_started_at, withheld, capped) VALUES (?1, ?2, ?3, ?4, 0, 0)", run)?;
            Ok(())
        })
    }

    /// Adds `(at, action)` pairs to the run's feed, numbered on from its last. `capped` says that actions are being left
    /// out from here on; once said, it stays.
    pub fn add_actions(&self, key: &RunKey, actions: &[(i64, Action)], capped: bool) -> Result<(), StoreError> {
        let run = params![key.repo, key.issue, key.station, key.started_at];
        self.write_briefly(|db| {
            let last: i64 = db.query_row(&format!("SELECT COALESCE(MAX(seq), 0) FROM station_actions WHERE {THIS_RUN}"), run, |r| r.get(0))?;
            let mut insert = db.prepare(
                "INSERT INTO station_actions (repo, issue, station, run_started_at, seq, at, tool, text) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (seq, (at, action)) in (last + 1..).zip(actions) {
                insert.execute(params![key.repo, key.issue, key.station, key.started_at, seq, at, action.tool, action.text])?;
            }
            // The batch's last action is the newest; an empty one leaves the time as it is.
            let newest = actions.last().map(|(at, _)| *at);
            db.execute(
                &format!("UPDATE station_feeds SET capped = capped OR ?5, last_action_at = COALESCE(?6, last_action_at) WHERE {THIS_RUN}"),
                params![key.repo, key.issue, key.station, key.started_at, capped, newest],
            )?;
            Ok(())
        })
    }

    /// Deletes the run's actions and notes that they are withheld.
    pub fn withhold_feed(&self, key: &RunKey) -> Result<(), StoreError> {
        let run = params![key.repo, key.issue, key.station, key.started_at];
        self.write_briefly(|db| {
            db.execute(&format!("DELETE FROM station_actions WHERE {THIS_RUN}"), run)?;
            db.execute(&format!("UPDATE station_feeds SET withheld = 1 WHERE {THIS_RUN}"), run)?;
            Ok(())
        })
    }

    /// `begin_run`, waiting only briefly for the lock.
    pub fn begin_run_briefly(&self, repo: &str, issue: &str, station: &str, started_at: i64, expires_at: i64) -> Result<(), StoreError> {
        self.briefly(|| self.begin_run(repo, issue, station, started_at, expires_at))
    }
}

#[cfg(test)]
mod tests {
    use kiln_gui_server::reader::ATTEMPT_OUTCOME;
    use std::time::{Duration, Instant};

    use kiln_core::activity::Action;
    use rusqlite::Connection;

    use super::RunKey;
    use crate::store::{BUSY_TIMEOUT, Store, StoreError};

    const NOW: i64 = 10_000_000;

    fn key(issue: &str, started_at: i64) -> RunKey<'_> {
        RunKey { repo: "o/r", issue, station: "implement", started_at }
    }

    fn action(at: i64, text: &str) -> (i64, Action) {
        (at, Action { tool: "Bash".into(), text: text.into() })
    }

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    /// The run's actions as `(seq, at, tool, text)`, in order.
    fn actions(store: &Store, k: &RunKey) -> Vec<(i64, i64, String, String)> {
        let mut statement = store
            .db
            .prepare(
                "SELECT seq, at, tool, text FROM station_actions \
                 WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4 ORDER BY seq",
            )
            .unwrap();
        let rows = statement.query_map((k.repo, k.issue, k.station, k.started_at), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn seqs(store: &Store, k: &RunKey) -> Vec<i64> {
        actions(store, k).into_iter().map(|a| a.0).collect()
    }

    /// The run's `(withheld, capped, last_action_at)`.
    fn feed(store: &Store, k: &RunKey) -> (bool, bool, Option<i64>) {
        store
            .db
            .query_row(
                "SELECT withheld, capped, last_action_at FROM station_feeds \
                 WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4",
                (k.repo, k.issue, k.station, k.started_at),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    fn count(store: &Store, table: &str) -> i64 {
        store.db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
    }

    fn busy_timeout(store: &Store) -> Duration {
        Duration::from_millis(store.db.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0)).unwrap().try_into().unwrap())
    }

    #[test]
    fn actions_are_numbered_across_batches() {
        let (_dir, store) = open();
        let k = key("CLM-1", NOW);
        store.begin_feed(&k, NOW).unwrap();
        assert_eq!(feed(&store, &k), (false, false, None));
        store.add_actions(&k, &[action(NOW + 1, "a"), action(NOW + 2, "b")], false).unwrap();
        store.add_actions(&k, &[action(NOW + 5, "c")], false).unwrap();
        assert_eq!(
            actions(&store, &k),
            vec![(1, NOW + 1, "Bash".into(), "a".into()), (2, NOW + 2, "Bash".into(), "b".into()), (3, NOW + 5, "Bash".into(), "c".into())]
        );
        assert_eq!(feed(&store, &k), (false, false, Some(NOW + 5)));
    }

    #[test]
    fn a_capped_feed_stays_capped_and_keeps_its_last_action() {
        let (_dir, store) = open();
        let k = key("CLM-1", NOW);
        store.begin_feed(&k, NOW).unwrap();
        store.add_actions(&k, &[action(NOW + 1, "a")], false).unwrap();
        store.add_actions(&k, &[], true).unwrap();
        assert_eq!(feed(&store, &k), (false, true, Some(NOW + 1)));
        store.add_actions(&k, &[], false).unwrap();
        assert_eq!(feed(&store, &k), (false, true, Some(NOW + 1)));
    }

    #[test]
    fn the_last_action_time_is_the_newest_batchs() {
        let (_dir, store) = open();
        let k = key("CLM-1", NOW);
        store.begin_feed(&k, NOW).unwrap();
        store.add_actions(&k, &[action(NOW + 9, "a")], false).unwrap();
        // The host's clock was set back: the newest batch still says when the run last acted.
        store.add_actions(&k, &[action(NOW + 2, "b"), action(NOW + 3, "c")], false).unwrap();
        assert_eq!(feed(&store, &k).2, Some(NOW + 3));
    }

    /// The plan SQLite makes for `sql`, its lines joined.
    fn plan(store: &Store, sql: &str) -> String {
        let mut statement = store.db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        // Its parameters stay unbound: the plan does not depend on their values.
        let mut rows = statement.raw_query();
        let mut lines = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            lines.push(row.get::<_, String>(3).unwrap());
        }
        lines.join("; ")
    }

    /// Both run while the write lock is held, or while a writer waits on the reader: neither may go through the table.
    #[test]
    fn old_actions_and_a_run_s_attempt_are_found_by_an_index() {
        let (dir, store) = open();
        let delete = "DELETE FROM station_actions WHERE run_started_at < 1";
        let check = |store: &Store| {
            let (delete, attempt) = (plan(store, delete), plan(store, ATTEMPT_OUTCOME));
            assert!(delete.contains("INDEX station_actions_by_start"), "{delete}");
            assert!(attempt.contains("INDEX station_attempts_by_run"), "{attempt}");
        };
        check(&store);
        // A database made before the indexes gets them when it is next opened.
        store.db.execute_batch("DROP INDEX station_actions_by_start; DROP INDEX station_attempts_by_run").unwrap();
        drop(store);
        check(&Store::open(&dir.path().join("t.db")).unwrap());
    }

    #[test]
    fn withholding_deletes_the_actions_and_says_so() {
        let (_dir, store) = open();
        let k = key("CLM-1", NOW);
        let other = key("CLM-2", NOW);
        for k in [&k, &other] {
            store.begin_feed(k, NOW).unwrap();
            store.add_actions(k, &[action(NOW + 1, "a")], false).unwrap();
        }
        store.withhold_feed(&k).unwrap();
        assert!(actions(&store, &k).is_empty());
        assert_eq!(feed(&store, &k), (true, false, Some(NOW + 1)));
        assert_eq!(seqs(&store, &other), vec![1], "another run's feed is left alone");
        assert!(!feed(&store, &other).0);
    }

    #[test]
    fn beginning_the_same_key_again_starts_the_feed_over() {
        let (_dir, store) = open();
        let k = key("CLM-1", NOW);
        store.begin_feed(&k, NOW).unwrap();
        store.add_actions(&k, &[action(NOW + 1, "a")], true).unwrap();
        store.withhold_feed(&k).unwrap();
        store.add_actions(&k, &[action(NOW + 2, "b")], false).unwrap();
        store.begin_feed(&k, NOW).unwrap();
        assert!(actions(&store, &k).is_empty());
        assert_eq!(feed(&store, &k), (false, false, None));
        store.add_actions(&k, &[action(NOW + 3, "c")], false).unwrap();
        assert_eq!(seqs(&store, &k), vec![1]);
    }

    #[test]
    fn beginning_a_feed_drops_what_is_older_than_seven_days() {
        let (_dir, store) = open();
        let old = key("CLM-1", NOW - 604_801);
        let kept = key("CLM-2", NOW - 604_800);
        for k in [&old, &kept] {
            store.begin_feed(k, k.started_at).unwrap();
            store.add_actions(k, &[action(k.started_at, "a")], false).unwrap();
        }
        store.begin_feed(&key("CLM-3", NOW), NOW).unwrap();
        assert!(actions(&store, &old).is_empty());
        assert_eq!(seqs(&store, &kept), vec![1]);
        assert_eq!(count(&store, "station_feeds"), 2);
    }

    /// Runs `write` while another connection holds the lock `take` gets: it must fail within a second and leave the
    /// connection out of any transaction, with its usual busy timeout.
    fn fails_fast(take: &str, write: impl Fn(&Store) -> Result<(), StoreError>) {
        let (dir, store) = open();
        store.begin_feed(&key("CLM-1", NOW), NOW).unwrap();
        store.begin_run("o/r", "CLM-1", "implement", NOW, NOW + 60).unwrap();
        let other = Connection::open(dir.path().join("t.db")).unwrap();
        other.execute_batch(take).unwrap();
        let start = Instant::now();
        assert!(write(&store).is_err());
        assert!(start.elapsed() < Duration::from_secs(1), "waited {:?}", start.elapsed());
        assert_eq!(busy_timeout(&store), BUSY_TIMEOUT);
        assert!(store.db.is_autocommit());
        other.execute_batch("ROLLBACK").unwrap();
        write(&store).unwrap();
        assert_eq!(busy_timeout(&store), BUSY_TIMEOUT);
    }

    /// Another writer's lock: the write cannot start.
    const WRITER: &str = "BEGIN IMMEDIATE";
    /// A reader's lock: the write starts and cannot commit.
    const READER: &str = "BEGIN; SELECT COUNT(*) FROM station_feeds";

    #[test]
    fn a_locked_database_fails_within_a_second() {
        for take in [WRITER, READER] {
            fails_fast(take, |s| s.add_actions(&key("CLM-1", NOW), &[action(NOW, "a")], false));
            fails_fast(take, |s| s.begin_feed(&key("CLM-2", NOW), NOW));
            fails_fast(take, |s| s.withhold_feed(&key("CLM-1", NOW)));
        }
    }

    #[test]
    fn noting_a_run_briefly_fails_within_a_second_too() {
        for take in [WRITER, READER] {
            fails_fast(take, |s| s.begin_run_briefly("o/r", "CLM-2", "implement", NOW, NOW + 60));
        }
    }

    #[test]
    fn a_run_noted_briefly_is_noted() {
        let (_dir, store) = open();
        store.begin_run_briefly("o/r", "CLM-1", "implement", 10, 400).unwrap();
        store.begin_run_briefly("o/r", "CLM-1", "implement", 20, 500).unwrap();
        let row: (i64, i64) = store.db.query_row("SELECT started_at, expires_at FROM station_runs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, (20, 500));
        assert_eq!(busy_timeout(&store), BUSY_TIMEOUT);
    }
}
