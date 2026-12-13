//! The persisted state of each daemon loop (`daemon_loops`): its last run, its panic and timeout streaks and its
//! back-off. A row is created by the first write; no row means the loop never ran. Nothing here holds a panic
//! payload: an outcome is one of a fixed set of words.

use kiln_core::wake::{LoopKind, backoff_secs};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::store::{Store, StoreError};

/// How a run ended, as the loop's state records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Ok,
    Errors,
    Refused,
    LockBusy,
    Panic,
}

impl Recorded {
    pub fn name(self) -> &'static str {
        match self {
            Recorded::Ok => "ok",
            Recorded::Errors => "errors",
            Recorded::Refused => "refused",
            Recorded::LockBusy => "lock_busy",
            Recorded::Panic => "panic",
        }
    }
}

/// One `daemon_loops` row; `None` fields were never set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopState {
    pub consecutive_timeouts: u32,
    pub consecutive_panics: u32,
    pub backoff_until: Option<i64>,
    pub last_run_started: Option<i64>,
    pub last_run_ended: Option<i64>,
    pub last_outcome: Option<String>,
    pub last_sweep: Option<i64>,
}

fn until(now: i64, streak: u32) -> i64 {
    now.saturating_add(i64::try_from(backoff_secs(streak)).unwrap_or(i64::MAX))
}

impl Store {
    /// The loop's persisted state, or `None` when it never ran.
    pub fn loop_state(&self, kind: LoopKind) -> Result<Option<LoopState>, StoreError> {
        let state = self
            .db
            .query_row(
                "SELECT consecutive_timeouts, consecutive_panics, backoff_until, last_run_started, last_run_ended, last_outcome, last_sweep
                 FROM daemon_loops WHERE kind = ?1",
                [kind.name()],
                |r| {
                    Ok(LoopState {
                        consecutive_timeouts: r.get(0)?,
                        consecutive_panics: r.get(1)?,
                        backoff_until: r.get(2)?,
                        last_run_started: r.get(3)?,
                        last_run_ended: r.get(4)?,
                        last_outcome: r.get(5)?,
                        last_sweep: r.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(state)
    }

    /// Notes that `kind` was swept at `now`.
    pub fn record_sweep(&self, kind: LoopKind, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO daemon_loops (kind, last_sweep) VALUES (?1, ?2)
             ON CONFLICT (kind) DO UPDATE SET last_sweep = excluded.last_sweep",
            params![kind.name(), now],
        )?;
        Ok(())
    }

    /// When `kind` was last swept; `None` until the first sweep.
    pub fn last_sweep(&self, kind: LoopKind) -> Result<Option<i64>, StoreError> {
        let last = self
            .db
            .query_row(
                "SELECT last_sweep FROM daemon_loops WHERE kind = ?1",
                [kind.name()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(last.flatten())
    }

    /// Notes that a run of `kind` began at `now`.
    pub fn record_run_start(&self, kind: LoopKind, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO daemon_loops (kind, last_run_started) VALUES (?1, ?2)
             ON CONFLICT (kind) DO UPDATE SET last_run_started = excluded.last_run_started",
            params![kind.name(), now],
        )?;
        Ok(())
    }

    /// Notes that a run of `kind` ended at `now`. A clean run (`Ok`, `Errors`, `Refused`) resets both streaks and
    /// clears the back-off; a panic extends the panic streak and backs the loop off; a busy lock changes neither.
    pub fn record_run_end(
        &self,
        kind: LoopKind,
        now: i64,
        how: Recorded,
    ) -> Result<(), StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO daemon_loops (kind) VALUES (?1)",
            [kind.name()],
        )?;
        match how {
            Recorded::Panic => {
                let panics: u32 = tx.query_row(
                    "SELECT consecutive_panics FROM daemon_loops WHERE kind = ?1",
                    [kind.name()],
                    |r| r.get(0),
                )?;
                let panics = panics.saturating_add(1);
                tx.execute(
                    "UPDATE daemon_loops SET consecutive_panics = ?1, backoff_until = ?2, last_run_ended = ?3, last_outcome = ?4 WHERE kind = ?5",
                    params![panics, until(now, panics), now, how.name(), kind.name()],
                )?;
            }
            Recorded::LockBusy => {
                tx.execute("UPDATE daemon_loops SET last_run_ended = ?1, last_outcome = ?2 WHERE kind = ?3", params![now, how.name(), kind.name()])?;
            }
            Recorded::Ok | Recorded::Errors | Recorded::Refused => {
                tx.execute(
                    "UPDATE daemon_loops SET consecutive_panics = 0, consecutive_timeouts = 0, backoff_until = NULL, last_run_ended = ?1, last_outcome = ?2
                     WHERE kind = ?3",
                    params![now, how.name(), kind.name()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Counts one more timeout in a row for `kind` and backs it off. Returns the streak. The watchdog calls it
    /// before the daemon exits, so the next start still knows.
    pub fn bump_timeouts(&self, kind: LoopKind, now: i64) -> Result<u32, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO daemon_loops (kind) VALUES (?1)",
            [kind.name()],
        )?;
        let streak: u32 = tx.query_row(
            "SELECT consecutive_timeouts FROM daemon_loops WHERE kind = ?1",
            [kind.name()],
            |r| r.get(0),
        )?;
        let streak = streak.saturating_add(1);
        tx.execute(
            "UPDATE daemon_loops SET consecutive_timeouts = ?1, backoff_until = ?2 WHERE kind = ?3",
            params![streak, until(now, streak), kind.name()],
        )?;
        tx.commit()?;
        Ok(streak)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("l.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn a_loop_that_never_ran_has_no_state() {
        let (_d, s) = open();
        assert_eq!(s.loop_state(LoopKind::Merge).unwrap(), None);
    }

    #[test]
    fn a_run_start_creates_the_row() {
        let (_d, s) = open();
        s.record_run_start(LoopKind::Merge, 100).unwrap();
        let st = s.loop_state(LoopKind::Merge).unwrap().unwrap();
        assert_eq!(st.last_run_started, Some(100));
        assert_eq!(
            (st.last_run_ended, st.last_outcome, st.backoff_until),
            (None, None, None)
        );
        assert_eq!((st.consecutive_panics, st.consecutive_timeouts), (0, 0));
    }

    #[test]
    fn a_panic_backs_off_and_a_clean_run_clears_it() {
        let (_d, s) = open();
        s.record_run_end(LoopKind::Deploy, 100, Recorded::Panic)
            .unwrap();
        s.record_run_end(LoopKind::Deploy, 200, Recorded::Panic)
            .unwrap();
        let st = s.loop_state(LoopKind::Deploy).unwrap().unwrap();
        assert_eq!(
            (
                st.consecutive_panics,
                st.backoff_until,
                st.last_outcome.as_deref()
            ),
            (2, Some(320), Some("panic"))
        );
        s.record_run_end(LoopKind::Deploy, 400, Recorded::Errors)
            .unwrap();
        let st = s.loop_state(LoopKind::Deploy).unwrap().unwrap();
        assert_eq!(
            (
                st.consecutive_panics,
                st.consecutive_timeouts,
                st.backoff_until
            ),
            (0, 0, None)
        );
        assert_eq!(
            (st.last_outcome.as_deref(), st.last_run_ended),
            (Some("errors"), Some(400))
        );
    }

    #[test]
    fn refused_and_ok_are_clean_runs() {
        let (_d, s) = open();
        for (how, name) in [(Recorded::Ok, "ok"), (Recorded::Refused, "refused")] {
            s.record_run_end(LoopKind::Intake, 10, Recorded::Panic)
                .unwrap();
            s.record_run_end(LoopKind::Intake, 20, how).unwrap();
            let st = s.loop_state(LoopKind::Intake).unwrap().unwrap();
            assert_eq!(
                (
                    st.consecutive_panics,
                    st.backoff_until,
                    st.last_outcome.as_deref()
                ),
                (0, None, Some(name))
            );
        }
    }

    #[test]
    fn a_busy_lock_neither_sets_nor_clears_the_back_off() {
        let (_d, s) = open();
        s.record_run_end(LoopKind::Merge, 100, Recorded::Panic)
            .unwrap();
        s.record_run_end(LoopKind::Merge, 110, Recorded::LockBusy)
            .unwrap();
        let st = s.loop_state(LoopKind::Merge).unwrap().unwrap();
        assert_eq!(
            (
                st.consecutive_panics,
                st.backoff_until,
                st.last_outcome.as_deref(),
                st.last_run_ended
            ),
            (1, Some(160), Some("lock_busy"), Some(110))
        );

        s.record_run_end(LoopKind::Intake, 100, Recorded::LockBusy)
            .unwrap();
        let st = s.loop_state(LoopKind::Intake).unwrap().unwrap();
        assert_eq!((st.consecutive_panics, st.backoff_until), (0, None));
    }

    #[test]
    fn timeouts_count_up_and_back_off_up_to_ten_minutes() {
        let (_d, s) = open();
        let got: Vec<u32> = (0..7)
            .map(|i| s.bump_timeouts(LoopKind::Implement, 1000 + i).unwrap())
            .collect();
        assert_eq!(got, [1, 2, 3, 4, 5, 6, 7]);
        let st = s.loop_state(LoopKind::Implement).unwrap().unwrap();
        assert_eq!(
            (st.consecutive_timeouts, st.backoff_until),
            (7, Some(1006 + 600))
        );
    }

    #[test]
    fn loops_keep_separate_state() {
        let (_d, s) = open();
        s.record_run_end(LoopKind::Merge, 100, Recorded::Panic)
            .unwrap();
        assert_eq!(s.loop_state(LoopKind::Deploy).unwrap(), None);
    }
}
