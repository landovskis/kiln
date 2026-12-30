//! The daemon's tables: the wakeup queue, the webhook delivery keys, the persisted loop state and the hook-source state.
//! All additive (`CREATE TABLE IF NOT EXISTS`), so an older database gains them on open and keeps every row it had.
//! No table holds a webhook payload or a secret: a delivery is only its source, its id and when it arrived.

use kiln_core::hooks::Source;
use kiln_core::wake::{LoopKind, Merge, Pending, Reason, Wake, Window, merge_into};
use rusqlite::{Connection, OptionalExtension, ToSql, TransactionBehavior, params, params_from_iter};

use crate::store::{Store, StoreError};

/// Creates the daemon tables and their indexes when they are missing.
pub(crate) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(kiln_api::store::DAEMON)?;
    // `restarts` arrived after the first daemon build: a table made without it gains it here.
    let has_restarts = db.prepare("SELECT 1 FROM pragma_table_info('wakeups') WHERE name = 'restarts'")?.exists([])?;
    if !has_restarts {
        db.execute_batch("ALTER TABLE wakeups ADD COLUMN restarts INTEGER NOT NULL DEFAULT 0")?;
    }
    // `product` arrived with a worker per product: an older table gains it, its rows keep a NULL product.
    let has_product = db.prepare("SELECT 1 FROM pragma_table_info('wakeups') WHERE name = 'product'")?.exists([])?;
    if !has_product {
        db.execute_batch("ALTER TABLE wakeups ADD COLUMN product TEXT")?;
    }
    Ok(())
}

fn reason_name(r: Reason) -> &'static str {
    match r {
        Reason::Sweep => "sweep",
        Reason::Linear => "linear",
        Reason::Github => "github",
        Reason::Start => "start",
        Reason::Manual => "manual",
    }
}

fn parse_reason(s: &str) -> Result<Reason, StoreError> {
    Ok(match s {
        "sweep" => Reason::Sweep,
        "linear" => Reason::Linear,
        "github" => Reason::Github,
        "start" => Reason::Start,
        "manual" => Reason::Manual,
        other => {
            return Err(StoreError::new(format!("a queued wake-up has the unknown reason {other:?}")));
        }
    })
}

/// Queue operations. Accounting on `wakeups`: `attempts` counts busy requeues (`requeue_busy`); `restarts` counts
/// start-up requeues (`requeue_taken_at_start`), so one never reads as the other.
impl Store {
    /// Queues `wake`, merging it with the queued rows of its kind (see `merge_into`) and writing the result back
    /// in one immediate transaction, so the receiver and the scheduler cannot interleave.
    pub fn enqueue(&self, wake: Wake, now: i64, w: Window) -> Result<Merge, StoreError> {
        let wake = wake.normalised();
        let kind = wake.kind;
        let product = wake.product.clone();
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        // The queued rows with their ids; `Pending` carries none.
        let mut old: Vec<(i64, Pending)> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, project, issue, reason, queued_at, not_before FROM wakeups
                 WHERE kind = ?1 AND product = ?2 AND taken_at IS NULL AND done_at IS NULL ORDER BY queued_at, id",
            )?;
            let rows = stmt.query_map(params![kind.name(), product], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            for row in rows {
                let (id, project, issue, reason, queued_at, not_before) = row?;
                old.push((
                    id,
                    Pending { wake: Wake { kind, project, issue, product: product.clone(), reason: parse_reason(&reason)? }, queued_at, not_before },
                ));
            }
        }
        let before: Vec<Pending> = old.iter().map(|(_, p)| p.clone()).collect();
        let (after, merge) = merge_into(&before, wake, now, w);

        // Match each returned row to the row it came from by key; the rest are new.
        let mut unmatched: Vec<Option<(i64, Pending)>> = old.into_iter().map(Some).collect();
        for p in &after {
            let found = unmatched
                .iter_mut()
                .find(|o| o.as_ref().is_some_and(|(_, q)| q.wake.project == p.wake.project && q.wake.issue == p.wake.issue))
                .and_then(Option::take);
            match found {
                Some((id, q)) if q.not_before != p.not_before => {
                    tx.execute("UPDATE wakeups SET not_before = ?1 WHERE id = ?2", params![p.not_before, id])?;
                }
                Some(_) => {}
                None => {
                    tx.execute(
                        "INSERT INTO wakeups (kind, project, issue, product, reason, queued_at, not_before) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![kind.name(), p.wake.project, p.wake.issue, product, reason_name(p.wake.reason), p.queued_at, p.not_before],
                    )?;
                }
            }
        }
        for (id, _) in unmatched.into_iter().flatten() {
            tx.execute("DELETE FROM wakeups WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(merge)
    }

    /// Takes the oldest-queued due row of `kind` for `product` and marks it taken. One immediate transaction, so two workers
    /// never take the same row.
    pub fn take_due(&self, kind: LoopKind, product: &str, now: i64) -> Result<Option<(i64, Wake)>, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT id, project, issue, reason FROM wakeups
                 WHERE kind = ?1 AND product = ?2 AND taken_at IS NULL AND done_at IS NULL AND not_before <= ?3
                 ORDER BY queued_at, id LIMIT 1",
                params![kind.name(), product, now],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)),
            )
            .optional()?;
        let Some((id, project, issue, reason)) = row else {
            return Ok(None);
        };
        let wake = Wake { kind, project, issue, product: product.to_string(), reason: parse_reason(&reason)? };
        tx.execute("UPDATE wakeups SET taken_at = ?1 WHERE id = ?2", params![now, id])?;
        tx.commit()?;
        Ok(Some((id, wake)))
    }

    /// Marks a taken row done.
    pub fn finish(&self, id: i64, now: i64) -> Result<(), StoreError> {
        self.db.execute("UPDATE wakeups SET done_at = ?1 WHERE id = ?2", params![now, id])?;
        Ok(())
    }

    /// Puts a taken row back, to run `retry_secs` from `now`, because the loop's lock was busy. Returns `false`,
    /// with the row done, when this would be the `max`th attempt.
    pub fn requeue_busy(&self, id: i64, now: i64, retry_secs: u64, max: u32) -> Result<bool, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let attempts: i64 = tx.query_row("SELECT attempts FROM wakeups WHERE id = ?1", [id], |r| r.get(0))?;
        let requeued = attempts + 1 < i64::from(max);
        if requeued {
            let not_before = now.saturating_add(i64::try_from(retry_secs).unwrap_or(i64::MAX));
            tx.execute("UPDATE wakeups SET taken_at = NULL, not_before = ?1, attempts = attempts + 1 WHERE id = ?2", params![not_before, id])?;
        } else {
            tx.execute("UPDATE wakeups SET done_at = ?1, attempts = attempts + 1 WHERE id = ?2", params![now, id])?;
        }
        tx.commit()?;
        Ok(requeued)
    }

    /// At daemon start: each row a dead daemon had taken but not finished runs again once, at once. A row already
    /// requeued by an earlier start-up (`restarts` >= 1) is marked done instead. Returns how many were requeued.
    pub fn requeue_taken_at_start(&self, now: i64) -> Result<u32, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        tx.execute("UPDATE wakeups SET done_at = ?1 WHERE taken_at IS NOT NULL AND done_at IS NULL AND restarts >= 1", [now])?;
        let requeued =
            tx.execute("UPDATE wakeups SET taken_at = NULL, not_before = ?1, restarts = restarts + 1 WHERE taken_at IS NOT NULL AND done_at IS NULL", [now])?;
        tx.commit()?;
        Ok(u32::try_from(requeued).unwrap_or(u32::MAX))
    }

    /// At daemon start: marks done every unfinished row (queued or taken) of the loops the daemon does not run, such as
    /// one whose owner went back to the skill, so it is never run or woken. Other kinds' rows are untouched. Returns
    /// how many were retired.
    pub fn retire_unrun(&self, run: &[LoopKind], now: i64) -> Result<u32, StoreError> {
        let mut retired = 0usize;
        for kind in [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Implement] {
            if !run.contains(&kind) {
                retired += self.db.execute("UPDATE wakeups SET done_at = ?1 WHERE kind = ?2 AND done_at IS NULL", params![now, kind.name()])?;
            }
        }
        Ok(u32::try_from(retired).unwrap_or(u32::MAX))
    }

    /// At daemon start: marks done every unfinished row (queued or taken) that names a product not in `units`, such as one
    /// removed from or renamed in `kiln.toml`: no worker would ever take it. A row that names no product is left to
    /// [`Store::close_wakes_without_product`]. The loop state of those products (`daemon_unit_loops`) is deleted with them,
    /// or the health page would show it for ever. Returns how many wake-ups were retired.
    pub fn retire_unserved(&self, units: &[String], now: i64) -> Result<u32, StoreError> {
        let marks = vec!["?"; units.len()].join(", ");
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let sql = format!("UPDATE wakeups SET done_at = ? WHERE done_at IS NULL AND product IS NOT NULL AND product NOT IN ({marks})");
        let values = std::iter::once(&now as &dyn ToSql).chain(units.iter().map(|u| u as &dyn ToSql));
        let retired = tx.execute(&sql, params_from_iter(values))?;
        tx.execute(&format!("DELETE FROM daemon_unit_loops WHERE product NOT IN ({marks})"), params_from_iter(units))?;
        tx.commit()?;
        Ok(u32::try_from(retired).unwrap_or(u32::MAX))
    }

    /// At daemon start: marks done every unfinished row, queued or taken, that names no product: the rows an older
    /// daemon wrote, which no worker of a product would ever take. Returns how many were closed; a second call finds none.
    pub fn close_wakes_without_product(&self, now: i64) -> Result<u32, StoreError> {
        let closed = self.db.execute("UPDATE wakeups SET done_at = ?1 WHERE product IS NULL AND done_at IS NULL", [now])?;
        Ok(u32::try_from(closed).unwrap_or(u32::MAX))
    }

    /// Deletes done wake-ups finished, and delivery keys received, before `cutoff`. Returns the rows deleted.
    pub fn purge_older_than(&self, cutoff: i64) -> Result<u32, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let wakeups = tx.execute("DELETE FROM wakeups WHERE done_at IS NOT NULL AND done_at < ?1", [cutoff])?;
        let deliveries = tx.execute("DELETE FROM deliveries WHERE received_at < ?1", [cutoff])?;
        tx.commit()?;
        Ok(u32::try_from(wakeups + deliveries).unwrap_or(u32::MAX))
    }

    /// Whether `source` has already delivered `id` (read-only: the receiver records the id only after it has queued the
    /// wake-ups, so a failed attempt leaves the sender's retry free to succeed).
    pub fn has_delivery(&self, source: Source, id: &str) -> Result<bool, StoreError> {
        Ok(self.db.prepare("SELECT 1 FROM deliveries WHERE source = ?1 AND id = ?2")?.exists(params![source.name(), id])?)
    }

    /// Notes that `source` delivered something at `now` (`hook_sources.last_delivery`).
    pub fn touch_hook_source(&self, source: Source, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO hook_sources (source, last_delivery) VALUES (?1, ?2) ON CONFLICT(source) DO UPDATE SET last_delivery = excluded.last_delivery",
            params![source.name(), now],
        )?;
        Ok(())
    }

    /// Notes a webhook delivery; `true` when it is new, `false` when the source sent that id before.
    pub fn record_delivery(&self, source: Source, id: &str, now: i64) -> Result<bool, StoreError> {
        let changed = self.db.execute("INSERT OR IGNORE INTO deliveries (source, id, received_at) VALUES (?1, ?2, ?3)", params![source.name(), id, now])?;
        Ok(changed == 1)
    }
}

#[cfg(test)]
mod tests {
    const UNIT: &str = "a";
    use crate::store::Store;
    use rusqlite::Connection;

    fn has_table(path: &std::path::Path, name: &str) -> bool {
        let db = Connection::open(path).unwrap();
        db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1").unwrap().exists([name]).unwrap()
    }

    const TABLES: [&str; 5] = ["wakeups", "deliveries", "daemon_loops", "hook_sources", "daemon_meta"];

    #[test]
    fn a_fresh_database_has_the_daemon_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Store::open(&path).unwrap();
        for t in TABLES {
            assert!(has_table(&path, t), "{t} is missing");
        }
        // Opening again changes nothing.
        Store::open(&path).unwrap();
        for t in TABLES {
            assert!(has_table(&path, t), "{t} is missing after a second open");
        }
    }

    #[test]
    fn an_existing_phase2f_database_migrates_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // The schema 2f left: the implement tables, none of the daemon ones.
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE implement_passes (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, advanced INTEGER NOT NULL, handed_back INTEGER NOT NULL, stopped_on TEXT);
                 INSERT INTO implement_passes (started_at, ended_at, advanced, handed_back, stopped_on) VALUES (10, 20, 3, 1, 'the interrupt');
                 CREATE TABLE ports (issue TEXT PRIMARY KEY, port INTEGER NOT NULL);
                 INSERT INTO ports (issue, port) VALUES ('CLM-7', 20007)",
            )
            .unwrap();
            assert!(!has_table(&path, "wakeups"));
        }
        let mut store = Store::open(&path).unwrap();
        for t in TABLES {
            assert!(has_table(&path, t), "{t} is missing");
        }
        let pass = store.last_implement_pass().unwrap().unwrap();
        assert_eq!((pass.started_at, pass.ended_at, pass.advanced, pass.handed_back), (10, 20, 3, 1));
        assert_eq!(store.port_for("CLM-7", 20000, &|_| Ok(false)).unwrap(), 20007);
    }

    #[test]
    fn the_delivery_key_is_per_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Store::open(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let insert = |source: &str, id: &str| db.execute("INSERT INTO deliveries (source, id, received_at) VALUES (?1, ?2, 1)", [source, id]);
        insert("github", "abc").unwrap();
        // The same id from another source is a different delivery; the same id from the same source is a replay.
        insert("linear", "abc").unwrap();
        assert!(insert("github", "abc").is_err());
    }

    // --- queue operations ---

    use kiln_core::hooks::Source;
    use kiln_core::wake::{LoopKind, Merge, Reason, Wake, Window};

    const W: Window = Window { delay: 3, cap: 30 };

    fn wake(kind: LoopKind, project: Option<&str>, issue: Option<&str>) -> Wake {
        Wake { kind, project: project.map(String::from), issue: issue.map(String::from), product: UNIT.to_string(), reason: Reason::Linear }
    }

    fn open() -> (tempfile::TempDir, std::path::PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.db");
        let store = Store::open(&path).unwrap();
        (dir, path, store)
    }

    fn count(path: &std::path::Path, sql: &str) -> i64 {
        Connection::open(path).unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn enqueue_applies_the_merge_window() {
        let (_d, path, s) = open();
        let w = wake(LoopKind::Implement, Some("p"), Some("CLM-1"));
        assert!(matches!(s.enqueue(w.clone(), 100, W).unwrap(), Merge::Added(p) if p.not_before == 103));
        // Same key again: the row moves, it is not duplicated.
        assert!(matches!(s.enqueue(w.clone(), 102, W).unwrap(), Merge::Updated(p) if p.not_before == 105 && p.queued_at == 100));
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups"), 1);
        assert_eq!(count(&path, "SELECT not_before FROM wakeups"), 105);
        // Never past the cap from the first queueing.
        s.enqueue(w.clone(), 200, W).unwrap();
        assert_eq!(count(&path, "SELECT not_before FROM wakeups"), 130);
        // A whole-project wake covers the issue wake of that project.
        assert!(matches!(s.enqueue(wake(LoopKind::Implement, Some("p"), None), 300, W).unwrap(), Merge::Absorbed));
        assert!(matches!(s.enqueue(w, 301, W).unwrap(), Merge::Dropped));
    }

    #[test]
    fn enqueue_absorbing_rows_leaves_exactly_the_returned_queue() {
        let (_d, path, s) = open();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("A")), 10, W).unwrap();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("B")), 11, W).unwrap();
        s.enqueue(wake(LoopKind::Implement, Some("q"), Some("C")), 12, W).unwrap();
        s.enqueue(wake(LoopKind::Intake, Some("p"), None), 12, W).unwrap();
        assert!(matches!(s.enqueue(wake(LoopKind::Implement, Some("p"), None), 20, W).unwrap(), Merge::Absorbed));
        let db = Connection::open(&path).unwrap();
        let mut stmt = db.prepare("SELECT kind, project, issue, queued_at, not_before FROM wakeups WHERE done_at IS NULL ORDER BY id").unwrap();
        type Row = (String, Option<String>, Option<String>, i64, i64);
        let rows: Vec<Row> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(
            rows,
            vec![
                ("implement".to_string(), Some("q".to_string()), Some("C".to_string()), 12, 15),
                ("intake".to_string(), Some("p".to_string()), None, 12, 15),
                ("implement".to_string(), Some("p".to_string()), None, 20, 23),
            ]
        );
    }

    #[test]
    fn two_connections_enqueueing_the_same_wake_leave_one_row() {
        let (_d, path, a) = open();
        let b = Store::open(&path).unwrap();
        let w = wake(LoopKind::Implement, Some("p"), Some("CLM-1"));
        let t1 = std::thread::spawn({
            let w = w.clone();
            move || (0..50).for_each(|i| drop(a.enqueue(w.clone(), 100 + i, W).unwrap()))
        });
        let t2 = std::thread::spawn(move || (0..50).for_each(|i| drop(b.enqueue(w.clone(), 100 + i, W).unwrap())));
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups"), 1);
    }

    #[test]
    fn take_due_is_oldest_first_and_per_kind() {
        let (_d, _p, s) = open();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("B")), 20, W).unwrap();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("A")), 10, W).unwrap();
        s.enqueue(wake(LoopKind::Intake, Some("p"), None), 5, W).unwrap();
        // Nothing is due before its delay has passed.
        assert!(s.take_due(LoopKind::Implement, UNIT, 12).unwrap().is_none());
        let (_, first) = s.take_due(LoopKind::Implement, UNIT, 100).unwrap().unwrap();
        assert_eq!(first.issue.as_deref(), Some("A"));
        assert_eq!(first.reason, Reason::Linear);
        let (_, second) = s.take_due(LoopKind::Implement, UNIT, 100).unwrap().unwrap();
        assert_eq!(second.issue.as_deref(), Some("B"));
        assert!(s.take_due(LoopKind::Implement, UNIT, 100).unwrap().is_none());
        assert_eq!(s.take_due(LoopKind::Intake, UNIT, 100).unwrap().unwrap().1.kind, LoopKind::Intake);
        assert!(s.take_due(LoopKind::Deploy, UNIT, 100).unwrap().is_none());
    }

    #[test]
    fn take_due_never_hands_one_row_to_two_takers() {
        let (_d, path, s) = open();
        for i in 0..40 {
            s.enqueue(wake(LoopKind::Implement, Some("p"), Some(&format!("I{i}"))), 10, W).unwrap();
        }
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let store = Store::open(&path).unwrap();
                std::thread::spawn(move || {
                    let mut ids = Vec::new();
                    while let Some((id, _)) = store.take_due(LoopKind::Implement, UNIT, 100).unwrap() {
                        ids.push(id);
                    }
                    ids
                })
            })
            .collect();
        let mut all: Vec<i64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        assert_eq!(all.len(), 40);
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 40, "a row was taken twice");
    }

    #[test]
    fn finish_marks_done() {
        let (_d, path, s) = open();
        s.enqueue(wake(LoopKind::Merge, None, None), 10, W).unwrap();
        let (id, _) = s.take_due(LoopKind::Merge, UNIT, 50).unwrap().unwrap();
        s.finish(id, 60).unwrap();
        assert_eq!(count(&path, "SELECT done_at FROM wakeups"), 60);
        // A finished row is neither due again nor merged into.
        assert!(s.take_due(LoopKind::Merge, UNIT, 100).unwrap().is_none());
        assert!(matches!(s.enqueue(wake(LoopKind::Merge, None, None), 100, W).unwrap(), Merge::Added(_)));
    }

    #[test]
    fn busy_requeue_delays_30s_and_drops_after_20() {
        let (_d, path, s) = open();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("A")), 0, W).unwrap();
        let mut now = 10;
        let (id, _) = s.take_due(LoopKind::Implement, UNIT, now).unwrap().unwrap();
        for n in 1..20 {
            assert!(s.requeue_busy(id, now, 30, 20).unwrap(), "attempt {n} is requeued");
            assert_eq!(count(&path, "SELECT not_before FROM wakeups"), now + 30);
            assert!(s.take_due(LoopKind::Implement, UNIT, now + 29).unwrap().is_none());
            now += 30;
            assert_eq!(s.take_due(LoopKind::Implement, UNIT, now).unwrap().unwrap().0, id);
        }
        assert!(!s.requeue_busy(id, now, 30, 20).unwrap());
        assert_eq!(count(&path, "SELECT done_at FROM wakeups"), now);
        assert!(s.take_due(LoopKind::Implement, UNIT, now + 1000).unwrap().is_none());
    }

    #[test]
    fn taken_rows_are_requeued_once_at_start_up() {
        let (_d, path, s) = open();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("A")), 0, W).unwrap();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("B")), 1, W).unwrap();
        s.take_due(LoopKind::Implement, UNIT, 10).unwrap().unwrap();
        assert_eq!(s.requeue_taken_at_start(20).unwrap(), 1);
        // The row runs again, and dies again: the next start-up gives up on it.
        let (_, again) = s.take_due(LoopKind::Implement, UNIT, 20).unwrap().unwrap();
        assert_eq!(again.issue.as_deref(), Some("A"));
        assert_eq!(s.requeue_taken_at_start(30).unwrap(), 0);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE done_at = 30"), 1);
        // The untouched queued row stays queued.
        assert_eq!(s.take_due(LoopKind::Implement, UNIT, 40).unwrap().unwrap().1.issue.as_deref(), Some("B"));
    }

    #[test]
    fn a_busy_requeued_row_is_not_mistaken_for_a_start_up_requeue() {
        let (_d, _p, s) = open();
        s.enqueue(wake(LoopKind::Implement, Some("p"), Some("A")), 0, W).unwrap();
        let (id, _) = s.take_due(LoopKind::Implement, UNIT, 10).unwrap().unwrap();
        s.requeue_busy(id, 10, 30, 20).unwrap();
        s.take_due(LoopKind::Implement, UNIT, 40).unwrap().unwrap();
        assert_eq!(s.requeue_taken_at_start(50).unwrap(), 1);
    }

    #[test]
    fn a_repeat_delivery_is_reported_old() {
        let (_d, _p, s) = open();
        assert!(s.record_delivery(Source::Github, "abc", 1).unwrap());
        assert!(!s.record_delivery(Source::Github, "abc", 2).unwrap());
        assert!(s.record_delivery(Source::Linear, "abc", 3).unwrap());
    }

    #[test]
    fn purge_removes_only_old_rows() {
        let (_d, path, s) = open();
        s.enqueue(wake(LoopKind::Merge, None, None), 0, W).unwrap();
        let (old_done, _) = s.take_due(LoopKind::Merge, UNIT, 5).unwrap().unwrap();
        s.finish(old_done, 10).unwrap();
        s.enqueue(wake(LoopKind::Deploy, None, None), 0, W).unwrap();
        let (new_done, _) = s.take_due(LoopKind::Deploy, UNIT, 5).unwrap().unwrap();
        s.finish(new_done, 100).unwrap();
        s.enqueue(wake(LoopKind::Intake, Some("p"), None), 0, W).unwrap(); // queued, never done
        s.record_delivery(Source::Github, "old", 10).unwrap();
        s.record_delivery(Source::Github, "new", 100).unwrap();
        assert_eq!(s.purge_older_than(50).unwrap(), 2);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups"), 2);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM deliveries"), 1);
        assert!(!s.record_delivery(Source::Github, "new", 101).unwrap());
        assert!(s.record_delivery(Source::Github, "old", 101).unwrap());
    }

    // --- the product ---

    fn wake_of(product: &str, kind: LoopKind, project: &str, issue: &str) -> Wake {
        Wake { product: product.to_string(), ..wake(kind, Some(project), Some(issue)) }
    }

    #[test]
    fn queued_wakes_of_two_products_are_kept_apart() {
        let (_d, path, s) = open();
        // The same key in two products: two rows, not one merged row.
        s.enqueue(wake_of("alpha", LoopKind::Implement, "p", "CLM-1"), 100, W).unwrap();
        assert!(matches!(s.enqueue(wake_of("beta", LoopKind::Implement, "p", "CLM-1"), 101, W).unwrap(), Merge::Added(_)));
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups"), 2);
        // A whole-project wake of one product does not absorb the other's issue wake.
        let whole = Wake { issue: None, ..wake_of("alpha", LoopKind::Implement, "p", "") };
        assert!(matches!(s.enqueue(whole, 102, W).unwrap(), Merge::Absorbed));
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product = 'beta' AND issue = 'CLM-1'"), 1);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product = 'alpha'"), 1);
        // The same key in the same product still merges.
        assert!(matches!(s.enqueue(wake_of("beta", LoopKind::Implement, "p", "CLM-1"), 103, W).unwrap(), Merge::Updated(_)));
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product = 'beta'"), 1);
    }

    #[test]
    fn take_due_takes_only_the_asked_products_row() {
        let (_d, _p, s) = open();
        s.enqueue(wake_of("alpha", LoopKind::Implement, "p", "A"), 10, W).unwrap();
        s.enqueue(wake_of("beta", LoopKind::Implement, "p", "B"), 11, W).unwrap();
        assert!(s.take_due(LoopKind::Implement, "gamma", 100).unwrap().is_none());
        let (_, got) = s.take_due(LoopKind::Implement, "beta", 100).unwrap().unwrap();
        assert_eq!((got.product.as_str(), got.issue.as_deref()), ("beta", Some("B")));
        assert!(s.take_due(LoopKind::Implement, "beta", 100).unwrap().is_none(), "beta has no second row");
        let (_, got) = s.take_due(LoopKind::Implement, "alpha", 100).unwrap().unwrap();
        assert_eq!((got.product.as_str(), got.issue.as_deref()), ("alpha", Some("A")));
    }

    #[test]
    fn rows_without_a_product_are_closed_and_rows_with_one_are_not() {
        let (_d, path, s) = open();
        s.enqueue(wake_of("alpha", LoopKind::Implement, "p", "A"), 10, W).unwrap();
        let db = Connection::open(&path).unwrap();
        // Rows an older daemon wrote: no product, one queued and one already taken.
        db.execute_batch(
            "INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('deploy', 'sweep', 1, 2);
             INSERT INTO wakeups (kind, reason, queued_at, not_before, taken_at) VALUES ('merge', 'sweep', 1, 2, 3);
             INSERT INTO wakeups (kind, reason, queued_at, not_before, done_at) VALUES ('intake', 'sweep', 1, 2, 4)",
        )
        .unwrap();
        assert_eq!(s.close_wakes_without_product(50).unwrap(), 2);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product IS NULL AND done_at = 50"), 2);
        assert_eq!(count(&path, "SELECT done_at FROM wakeups WHERE kind = 'intake'"), 4, "an already finished row keeps its time");
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product = 'alpha' AND done_at IS NULL"), 1);
        assert_eq!(s.close_wakes_without_product(60).unwrap(), 0);
    }

    #[test]
    fn retiring_products_not_served_removes_their_loop_state_and_keeps_the_others() {
        let (_d, path, s) = open();
        for product in ["kept", "Kept", "old name"] {
            s.record_sweep(LoopKind::Merge, product, 10).unwrap();
            s.record_run_end(LoopKind::Deploy, product, 20, crate::store::loops::Recorded::Panic).unwrap();
        }
        assert_eq!(s.retire_unserved(&["kept".to_string()], 50).unwrap(), 0, "only wake-ups are counted");
        assert_eq!(count(&path, "SELECT COUNT(*) FROM daemon_unit_loops WHERE product <> 'kept'"), 0);
        assert_eq!(s.last_sweep(LoopKind::Merge, "kept").unwrap(), Some(10));
        assert!(s.loop_state(LoopKind::Deploy, "kept").unwrap().unwrap().backoff_until.is_some(), "a served product's back-off is kept");
    }

    #[test]
    fn an_old_wakeups_table_gains_the_product_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE wakeups (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, project TEXT, issue TEXT, reason TEXT NOT NULL,
                    queued_at INTEGER NOT NULL, not_before INTEGER NOT NULL, taken_at INTEGER, done_at INTEGER,
                    attempts INTEGER NOT NULL DEFAULT 0, restarts INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('deploy', 'sweep', 1, 2)",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(count(&path, "SELECT COUNT(*) FROM wakeups WHERE product IS NULL"), 1, "the old row is kept, without a product");
        s.enqueue(wake_of("alpha", LoopKind::Implement, "p", "A"), 10, W).unwrap();
        let (_, got) = s.take_due(LoopKind::Implement, "alpha", 100).unwrap().unwrap();
        assert_eq!(got.product, "alpha");
        // Opening again is harmless.
        Store::open(&path).unwrap();
    }
}
