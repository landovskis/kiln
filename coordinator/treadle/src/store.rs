//! The only thing Treadle writes: its own decisions, in SQLite. Where an issue
//! stands is never read back from here; losing the file changes no placement.

use std::fmt;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};
use treadle_core::facts::IssueKey;
use treadle_core::place::{Loop, Place};

use crate::status::loop_name;

/// One placement, made at `at` (seconds since the Unix epoch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The Linear project id.
    pub project: String,
    pub key: IssueKey,
    pub title: String,
    /// The Linear state the issue was in.
    pub state: String,
    pub place: Place,
    pub owner: Loop,
    pub at: i64,
}

/// One thing the deploy pass did to an issue (or tried to), at `at` (seconds
/// since the Unix epoch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployAction {
    pub repo: String,
    pub identifier: String,
    pub merge_sha: String,
    /// `deployed`, `nothing_to_deploy`, `handed_back` or `finished`.
    pub action: String,
    /// What was done, or the step that failed and why.
    pub detail: String,
    pub at: i64,
}

/// The most characters of `stopped_on` the store keeps.
const STOPPED_ON_LIMIT: usize = 200;

/// One station run in a sandbox, written once when it ends. It never holds the
/// prompt or the model's output: `detail` is a short, redacted reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StationAttempt {
    pub repo: String,
    pub issue: String,
    pub station: String,
    pub provider: String,
    /// The model the run reported, when it reported one.
    pub model: Option<String>,
    pub sandbox: String,
    /// `succeeded`, `limit_reached`, `login_error` or `failed`.
    pub outcome: String,
    pub detail: String,
    pub started_at: i64,
    pub ended_at: i64,
}

/// One intake pass, written once when it ends. It holds only counts, times and
/// a short fixed-phrase reason; never an issue's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakePass {
    pub started_at: i64,
    pub ended_at: i64,
    pub taken: u32,
    pub planned: u32,
    pub handed_back: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

/// One batch lineage: the first integration PR's number and what has been spent
/// on it since. Every PR a rebuild opens joins the lineage of the one it replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lineage {
    pub first_pr: u64,
    pub rebuilds: u32,
    pub began_at: i64,
    /// Whether the one infrastructure re-run of this batch has been used.
    pub rerun_used: bool,
    /// When the re-run was noted (CI patience restarts then); `None` when none, or when an older
    /// database noted it without a time.
    pub rerun_at: Option<i64>,
}

/// One stop of the merge loop: while it is open, a pass dispatches nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeStop {
    /// The row's id; ignored by `record_stop`, which assigns it.
    pub id: i64,
    pub step: String,
    /// Already redacted by the caller; cut to 200 characters on storing.
    pub reason: String,
    pub integration_pr: Option<u64>,
    /// The integration PR's head when the stop was written.
    pub head: Option<String>,
    pub at: i64,
    /// `None` while open; ignored by `record_stop`.
    pub cleared_at: Option<i64>,
}

/// One merge pass, written once when it ends. Counts, times and short fixed
/// phrases only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePass {
    pub started_at: i64,
    pub ended_at: i64,
    pub outcome: String,
    pub dispatched: bool,
    pub merged: u32,
    pub records: u32,
    pub handed_back: u32,
    pub errors: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the decision store failed: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> StoreError {
        StoreError(e.to_string())
    }
}

pub struct Store {
    db: Connection,
}

/// How long a write waits for a lock another pass holds (rusqlite's own default is 5 s; this is set on purpose).
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(10_000);

impl Store {
    /// Opens the database, creating it (and its folder) when it is missing.
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| StoreError(format!("{} cannot be created: {e}", parent.display())))?;
        }
        let db = Connection::open(path)?;
        // The intake and deploy passes share this file: wait for the other's write instead of failing at once.
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS decisions (
                repo TEXT NOT NULL,
                project_id TEXT NOT NULL,
                identifier TEXT NOT NULL,
                place TEXT NOT NULL,
                owner TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (repo, project_id, identifier, at)
            );
            CREATE TABLE IF NOT EXISTS deploy_actions (
                repo TEXT NOT NULL,
                identifier TEXT NOT NULL,
                merge_sha TEXT NOT NULL,
                action TEXT NOT NULL,
                detail TEXT NOT NULL,
                at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS station_attempts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                issue TEXT NOT NULL,
                station TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                sandbox TEXT NOT NULL,
                outcome TEXT NOT NULL,
                detail TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS intake_passes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                taken INTEGER NOT NULL,
                planned INTEGER NOT NULL,
                handed_back INTEGER NOT NULL,
                stopped_on TEXT
            );
            -- One row per integration PR; every PR of a lineage carries the lineage's counters, kept in step by first_pr.
            CREATE TABLE IF NOT EXISTS merge_batches (
                pr INTEGER PRIMARY KEY,
                first_pr INTEGER NOT NULL,
                rebuilds INTEGER NOT NULL,
                began_at INTEGER NOT NULL,
                rerun_used INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS merge_stops (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                step TEXT NOT NULL,
                reason TEXT NOT NULL,
                integration_pr INTEGER,
                head TEXT,
                at INTEGER NOT NULL,
                cleared_at INTEGER
            );
            -- At most one open stop at a time.
            CREATE UNIQUE INDEX IF NOT EXISTS merge_stops_one_open ON merge_stops ((1)) WHERE cleared_at IS NULL;
            CREATE TABLE IF NOT EXISTS merge_passes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                outcome TEXT NOT NULL,
                dispatched INTEGER NOT NULL,
                merged INTEGER NOT NULL,
                records INTEGER NOT NULL,
                handed_back INTEGER NOT NULL,
                errors INTEGER NOT NULL,
                stopped_on TEXT
            )",
        )?;
        // Additive: a database made before `rerun_at` existed gets the column; one that has it is left alone.
        let has_rerun_at = db.prepare("SELECT 1 FROM pragma_table_info('merge_batches') WHERE name = 'rerun_at'")?.exists([])?;
        if !has_rerun_at {
            db.execute_batch("ALTER TABLE merge_batches ADD COLUMN rerun_at INTEGER")?;
        }
        Ok(Store { db })
    }

    /// Records one decision. This is the only write the program makes.
    pub fn record(&self, d: &Decision) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR REPLACE INTO decisions (repo, project_id, identifier, place, owner, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![d.key.repo, d.project, d.key.identifier, format!("{:?}", d.place), loop_name(d.owner), d.at],
        )?;
        Ok(())
    }

    /// Records one deploy action; every pass's action is a row of its own.
    pub fn record_deploy_action(&self, a: &DeployAction) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO deploy_actions (repo, identifier, merge_sha, action, detail, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![a.repo, a.identifier, a.merge_sha, a.action, a.detail, a.at],
        )?;
        Ok(())
    }

    /// Records one station run; every run is a row of its own. Returns the row's id.
    pub fn record_attempt(&self, a: &StationAttempt) -> Result<i64, StoreError> {
        self.db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![a.repo, a.issue, a.station, a.provider, a.model, a.sandbox, a.outcome, a.detail, a.started_at, a.ended_at],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Records one intake pass; every pass is a row of its own. Returns the row's id.
    pub fn record_intake_pass(&self, p: &IntakePass) -> Result<i64, StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![p.started_at, p.ended_at, p.taken, p.planned, p.handed_back, stopped_on],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// The most recent intake pass, if any.
    pub fn last_intake_pass(&self) -> Result<Option<IntakePass>, StoreError> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, taken, planned, handed_back, stopped_on FROM intake_passes ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(IntakePass { started_at: r.get(0)?, ended_at: r.get(1)?, taken: r.get(2)?, planned: r.get(3)?, handed_back: r.get(4)?, stopped_on: r.get(5)? })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The lineage `pr` belongs to (as its first PR or a later rebuild of it), if any.
    pub fn lineage_for(&self, pr: u64) -> Result<Option<Lineage>, StoreError> {
        lineage_of(&self.db, pr)
    }

    /// Starts a lineage at `first_pr`. A PR already in a lineage is left as it is.
    pub fn begin_lineage(&self, first_pr: u64, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR IGNORE INTO merge_batches (pr, first_pr, rebuilds, began_at, rerun_used) VALUES (?1, ?1, 0, ?2, 0)",
            params![pr_to_sql(first_pr)?, now],
        )?;
        Ok(())
    }

    /// Counts one rebuild against `old_pr`'s lineage and joins `new_pr` to it; returns the count now.
    /// Replaying a pair already recorded returns the count without counting again. The store only counts: the cap is the caller's rule. A lineage the store has lost (`old_pr`
    /// unknown) starts again at `old_pr`, as the spec's lost-database case says.
    pub fn note_rebuild(&mut self, old_pr: u64, new_pr: u64, now: i64) -> Result<u32, StoreError> {
        let (old_sql, new_sql) = (pr_to_sql(old_pr)?, pr_to_sql(new_pr)?);
        // Immediate: the read below is followed by writes, and a deferred transaction that lost the race to another
        // writer fails with SQLITE_BUSY_SNAPSHOT, which `busy_timeout` does not retry.
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lineage = match lineage_of(&tx, old_pr)? {
            // A replay: `new_pr` already joined this lineage, so it is not counted again.
            Some(l) if lineage_of(&tx, new_pr)?.is_some_and(|n| n.first_pr == l.first_pr) => return Ok(l.rebuilds),
            Some(l) => l,
            None => {
                tx.execute("INSERT INTO merge_batches (pr, first_pr, rebuilds, began_at, rerun_used) VALUES (?1, ?1, 0, ?2, 0)", params![old_sql, now])?;
                Lineage { first_pr: old_pr, rebuilds: 0, began_at: now, rerun_used: false, rerun_at: None }
            }
        };
        let rebuilds = lineage.rebuilds + 1;
        tx.execute("UPDATE merge_batches SET rebuilds = ?2 WHERE first_pr = ?1", params![pr_to_sql(lineage.first_pr)?, rebuilds])?;
        tx.execute(
            "INSERT OR REPLACE INTO merge_batches (pr, first_pr, rebuilds, began_at, rerun_used, rerun_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![new_sql, pr_to_sql(lineage.first_pr)?, rebuilds, lineage.began_at, lineage.rerun_used, lineage.rerun_at],
        )?;
        tx.commit()?;
        Ok(rebuilds)
    }

    /// Marks the lineage of `pr` as having used its one re-run, at `now`. False when `pr` is in no lineage (nothing is marked).
    pub fn note_rerun(&self, pr: u64, now: i64) -> Result<bool, StoreError> {
        let n = self.db.execute(
            "UPDATE merge_batches SET rerun_used = 1, rerun_at = ?2 WHERE first_pr = (SELECT first_pr FROM merge_batches WHERE pr = ?1)",
            params![pr_to_sql(pr)?, now],
        )?;
        Ok(n > 0)
    }

    /// The open stop, if there is one.
    pub fn open_stop(&self) -> Result<Option<MergeStop>, StoreError> {
        let mut stmt = self.db.prepare("SELECT id, step, reason, integration_pr, head, at, cleared_at FROM merge_stops WHERE cleared_at IS NULL")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(MergeStop {
                id: r.get(0)?,
                step: r.get(1)?,
                reason: r.get(2)?,
                integration_pr: r.get::<_, Option<i64>>(3)?.map(pr_from_sql).transpose()?,
                head: r.get(4)?,
                at: r.get(5)?,
                cleared_at: r.get(6)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Opens a stop and returns its id. `id` and `cleared_at` of `s` are ignored. It is an error while
    /// another stop is open: a stop halts dispatch, so a second one means a caller skipped `open_stop`.
    pub fn record_stop(&self, s: &MergeStop) -> Result<i64, StoreError> {
        let reason: String = s.reason.chars().take(STOPPED_ON_LIMIT).collect();
        self.db.execute(
            "INSERT INTO merge_stops (step, reason, integration_pr, head, at, cleared_at) VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![s.step, reason, s.integration_pr.map(pr_to_sql).transpose()?, s.head, s.at],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Closes the open stop at `now`; false when none was open.
    pub fn clear_stop(&self, now: i64) -> Result<bool, StoreError> {
        let n = self.db.execute("UPDATE merge_stops SET cleared_at = ?1 WHERE cleared_at IS NULL", params![now])?;
        Ok(n > 0)
    }

    /// Records one merge pass; every pass is a row of its own. Returns the row's id.
    pub fn record_merge_pass(&self, p: &MergePass) -> Result<i64, StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![p.started_at, p.ended_at, p.outcome, p.dispatched, p.merged, p.records, p.handed_back, p.errors, stopped_on],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// The most recent merge pass, if any.
    pub fn last_merge_pass(&self) -> Result<Option<MergePass>, StoreError> {
        let mut stmt = self.db.prepare(
            "SELECT started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on FROM merge_passes ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([], |r| {
            Ok(MergePass {
                started_at: r.get(0)?,
                ended_at: r.get(1)?,
                outcome: r.get(2)?,
                dispatched: r.get(3)?,
                merged: r.get(4)?,
                records: r.get(5)?,
                handed_back: r.get(6)?,
                errors: r.get(7)?,
                stopped_on: r.get(8)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The stored intake passes, oldest first.
    #[cfg(test)]
    pub fn intake_passes(&self) -> Vec<IntakePass> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, taken, planned, handed_back, stopped_on FROM intake_passes ORDER BY id").unwrap();
        stmt.query_map([], |r| {
            Ok(IntakePass { started_at: r.get(0)?, ended_at: r.get(1)?, taken: r.get(2)?, planned: r.get(3)?, handed_back: r.get(4)?, stopped_on: r.get(5)? })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The stored station attempts, oldest first.
    #[cfg(test)]
    pub fn attempts(&self) -> Vec<StationAttempt> {
        let mut stmt = self
            .db
            .prepare("SELECT repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at FROM station_attempts ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| {
            Ok(StationAttempt {
                repo: r.get(0)?,
                issue: r.get(1)?,
                station: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                sandbox: r.get(5)?,
                outcome: r.get(6)?,
                detail: r.get(7)?,
                started_at: r.get(8)?,
                ended_at: r.get(9)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The stored deploy actions, oldest first.
    #[cfg(test)]
    pub fn deploy_actions(&self) -> Vec<DeployAction> {
        let mut stmt = self.db.prepare("SELECT repo, identifier, merge_sha, action, detail, at FROM deploy_actions ORDER BY rowid").unwrap();
        stmt.query_map([], |r| {
            Ok(DeployAction { repo: r.get(0)?, identifier: r.get(1)?, merge_sha: r.get(2)?, action: r.get(3)?, detail: r.get(4)?, at: r.get(5)? })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The stored rows as `(project_id, identifier, place, owner, at)`, oldest first.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<(String, String, String, String, i64)> {
        let mut stmt = self.db.prepare("SELECT project_id, identifier, place, owner, at FROM decisions ORDER BY at, identifier").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(Result::unwrap).collect()
    }
}

/// A PR number as SQLite stores it (rusqlite has no `u64`).
fn pr_to_sql(pr: u64) -> Result<i64, StoreError> {
    i64::try_from(pr).map_err(|_| StoreError(format!("PR number {pr} is out of range")))
}

/// A stored PR number back to what the code uses.
fn pr_from_sql(n: i64) -> rusqlite::Result<u64> {
    u64::try_from(n).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Integer, Box::new(e)))
}

/// The lineage `pr` is in, read on a connection or inside a transaction.
fn lineage_of(db: &Connection, pr: u64) -> Result<Option<Lineage>, StoreError> {
    let mut stmt = db.prepare("SELECT first_pr, rebuilds, began_at, rerun_used, rerun_at FROM merge_batches WHERE pr = ?1")?;
    let mut rows = stmt.query_map(params![pr_to_sql(pr)?], |r| {
        Ok(Lineage { first_pr: pr_from_sql(r.get(0)?)?, rebuilds: r.get(1)?, began_at: r.get(2)?, rerun_used: r.get(3)?, rerun_at: r.get(4)? })
    })?;
    Ok(rows.next().transpose()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_waits_ten_seconds_for_a_lock_another_pass_holds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let ms: i64 = store.db.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(ms, 10_000);
    }

    fn decision(n: u32, at: i64) -> Decision {
        Decision {
            project: "p1".into(),
            key: IssueKey { repo: "o/r".into(), identifier: format!("CLM-{n}") },
            title: "t".into(),
            state: "Todo".into(),
            place: Place::Plan,
            owner: Loop::Intake,
            at,
        }
    }

    #[test]
    fn a_decision_is_stored_by_repo_project_and_full_identifier() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sub").join("t.db")).unwrap();
        store.record(&decision(7, 100)).unwrap();
        assert_eq!(store.rows(), vec![("p1".to_string(), "CLM-7".to_string(), "Plan".to_string(), "intake".to_string(), 100)]);
    }

    #[test]
    fn a_second_decision_at_another_time_is_a_second_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record(&decision(7, 100)).unwrap();
        store.record(&decision(7, 200)).unwrap();
        assert_eq!(store.rows().len(), 2);
    }

    #[test]
    fn a_deploy_action_is_stored_and_a_repeat_is_a_second_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let action = DeployAction {
            repo: "o/r".into(),
            identifier: "CLM-7".into(),
            merge_sha: "abc".into(),
            action: "deployed".into(),
            detail: "posted, closed".into(),
            at: 100,
        };
        store.record_deploy_action(&action).unwrap();
        store.record_deploy_action(&DeployAction { at: 200, ..action.clone() }).unwrap();
        assert_eq!(store.deploy_actions(), vec![action.clone(), DeployAction { at: 200, ..action }]);
        // The decisions table is untouched.
        assert!(store.rows().is_empty());
    }

    #[test]
    fn a_database_from_before_the_attempts_table_gains_it_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE deploy_actions (repo TEXT NOT NULL, identifier TEXT NOT NULL, merge_sha TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL, at INTEGER NOT NULL)",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let attempt = StationAttempt {
            repo: "o/r".into(),
            issue: "CLM-7".into(),
            station: "triage".into(),
            provider: "claude".into(),
            model: None,
            sandbox: "treadle-triage-clm-7-0123abcd".into(),
            outcome: "failed".into(),
            detail: "why".into(),
            started_at: 1,
            ended_at: 2,
        };
        store.record_attempt(&attempt).unwrap();
        store.record_attempt(&attempt).unwrap();
        assert_eq!(store.attempts(), vec![attempt.clone(), attempt]);
    }

    fn pass() -> IntakePass {
        IntakePass { started_at: 10, ended_at: 20, taken: 3, planned: 2, handed_back: 1, stopped_on: Some("limit reached".into()) }
    }

    #[test]
    fn a_pass_row_is_stored_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let first = store.record_intake_pass(&pass()).unwrap();
        let none = IntakePass { stopped_on: None, ..pass() };
        let second = store.record_intake_pass(&none).unwrap();
        assert!(second > first);
        assert_eq!(store.intake_passes(), vec![pass(), none]);
    }

    #[test]
    fn the_last_pass_is_the_newest_row_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.last_intake_pass().unwrap(), None);
        let first = pass();
        store.record_intake_pass(&first).unwrap();
        let second = IntakePass { taken: 9, ..pass() };
        store.record_intake_pass(&second).unwrap();
        assert_eq!(store.last_intake_pass().unwrap(), Some(second));
    }

    #[test]
    fn a_pass_stopped_on_is_cut_to_200_characters() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_intake_pass(&IntakePass { stopped_on: Some("é".repeat(500)), ..pass() }).unwrap();
        assert_eq!(store.intake_passes()[0].stopped_on, Some("é".repeat(200)));
    }

    #[test]
    fn a_database_from_before_the_pass_table_gains_it_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE deploy_actions (repo TEXT NOT NULL, identifier TEXT NOT NULL, merge_sha TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL, at INTEGER NOT NULL);
                 INSERT INTO deploy_actions VALUES ('o/r', 'CLM-7', 'abc', 'deployed', 'ok', 5)",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        store.record_intake_pass(&pass()).unwrap();
        assert_eq!(store.intake_passes(), vec![pass()]);
        assert_eq!(store.deploy_actions().len(), 1);
    }

    fn stop(at: i64) -> MergeStop {
        MergeStop { id: 0, step: "5.1".into(), reason: "just db failed".into(), integration_pr: Some(42), head: Some("abc".into()), at, cleared_at: None }
    }

    fn merge_pass() -> MergePass {
        MergePass {
            started_at: 10,
            ended_at: 20,
            outcome: "merged".into(),
            dispatched: true,
            merged: 2,
            records: 2,
            handed_back: 0,
            errors: 0,
            stopped_on: Some("ci".into()),
        }
    }

    #[test]
    fn an_older_database_without_the_rerun_time_opens_and_keeps_its_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE merge_batches (pr INTEGER PRIMARY KEY, first_pr INTEGER NOT NULL, rebuilds INTEGER NOT NULL, began_at INTEGER NOT NULL, rerun_used INTEGER NOT NULL);
                 INSERT INTO merge_batches VALUES (10, 10, 0, 100, 1), (20, 20, 0, 100, 0);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 0, began_at: 100, rerun_used: true, rerun_at: None }));
        assert!(store.note_rerun(20, 555).unwrap());
        assert_eq!(store.lineage_for(20).unwrap().unwrap().rerun_at, Some(555));
        // Opened again, with the column there already.
        let again = Store::open(&path).unwrap();
        assert_eq!(again.lineage_for(20).unwrap().unwrap().rerun_at, Some(555));
    }

    #[test]
    fn a_rebuild_extends_the_lineage_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), None);
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 0, began_at: 100, rerun_used: false, rerun_at: None }));
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 12, 300).unwrap(), 2);
        // Every PR of the lineage reads the same lineage, which keeps its first PR and start.
        let want = Lineage { first_pr: 10, rebuilds: 2, began_at: 100, rerun_used: false, rerun_at: None };
        for pr in [10, 11, 12] {
            assert_eq!(store.lineage_for(pr).unwrap(), Some(want.clone()), "PR {pr}");
        }
        // A re-run noted on the newest PR is the lineage's.
        assert!(store.note_rerun(12, 400).unwrap());
        assert_eq!(store.lineage_for(10).unwrap().unwrap().rerun_at, Some(400));
        assert!(store.lineage_for(10).unwrap().unwrap().rerun_used);
        assert_eq!(store.lineage_for(99).unwrap(), None);
        assert!(!store.note_rerun(99, 400).unwrap());
    }

    #[test]
    fn beginning_a_known_lineage_again_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        store.note_rebuild(10, 11, 200).unwrap();
        store.begin_lineage(10, 900).unwrap();
        store.begin_lineage(11, 900).unwrap();
        assert_eq!(store.lineage_for(11).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 1, began_at: 100, rerun_used: false, rerun_at: None }));
    }

    #[test]
    fn a_rebuild_of_a_lost_lineage_starts_one_at_the_old_pr() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.lineage_for(11).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 1, began_at: 200, rerun_used: false, rerun_at: None }));
    }

    #[test]
    fn the_fourth_rebuild_is_reported_by_the_count_not_refused_by_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        let counts: Vec<u32> = (0..4).map(|i| store.note_rebuild(10 + i, 11 + i, 200 + i as i64).unwrap()).collect();
        assert_eq!(counts, vec![1, 2, 3, 4]);
        assert_eq!(store.lineage_for(14).unwrap().unwrap().rebuilds, 4);
    }

    #[test]
    fn a_stop_row_stays_open_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.open_stop().unwrap(), None);
        let id = store.record_stop(&stop(100)).unwrap();
        let open = store.open_stop().unwrap().unwrap();
        assert_eq!(open, MergeStop { id, ..stop(100) });
        // Reading does not close it, and a second stop cannot open beside it.
        assert_eq!(store.open_stop().unwrap().unwrap().id, id);
        assert!(store.record_stop(&stop(150)).is_err());
        assert!(store.clear_stop(200).unwrap());
        assert_eq!(store.open_stop().unwrap(), None);
        // After clearing, a new stop may open.
        let next = store.record_stop(&stop(300)).unwrap();
        assert!(next > id);
        assert_eq!(store.open_stop().unwrap().unwrap().id, next);
    }

    #[test]
    fn clearing_with_no_open_stop_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert!(!store.clear_stop(1).unwrap());
        store.record_stop(&stop(100)).unwrap();
        assert!(store.clear_stop(2).unwrap());
        assert!(!store.clear_stop(3).unwrap());
    }

    #[test]
    fn a_merge_pass_is_stored_and_the_last_is_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.last_merge_pass().unwrap(), None);
        store.record_merge_pass(&merge_pass()).unwrap();
        let second = MergePass { merged: 0, dispatched: false, stopped_on: None, ..merge_pass() };
        store.record_merge_pass(&second).unwrap();
        assert_eq!(store.last_merge_pass().unwrap(), Some(second));
    }

    #[test]
    fn an_older_database_gets_the_new_tables_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // The schema before the merge tables: everything up to intake_passes.
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE intake_passes (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, taken INTEGER NOT NULL, planned INTEGER NOT NULL, handed_back INTEGER NOT NULL, stopped_on TEXT);
                 INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 2, 3, 2, 1)",
            )
            .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        store.record_stop(&stop(100)).unwrap();
        store.record_merge_pass(&merge_pass()).unwrap();
        assert!(store.open_stop().unwrap().is_some());
        assert_eq!(store.last_merge_pass().unwrap(), Some(merge_pass()));
        assert_eq!(store.intake_passes().len(), 1);
        // Opening again changes nothing.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lineage_for(11).unwrap().unwrap().rebuilds, 1);
    }

    #[test]
    fn long_text_is_cut_to_200() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_stop(&MergeStop { reason: "é".repeat(500), ..stop(1) }).unwrap();
        assert_eq!(store.open_stop().unwrap().unwrap().reason, "é".repeat(200));
        store.record_merge_pass(&MergePass { stopped_on: Some("é".repeat(500)), ..merge_pass() }).unwrap();
        assert_eq!(store.last_merge_pass().unwrap().unwrap().stopped_on, Some("é".repeat(200)));
    }

    #[test]
    fn a_rebuild_waits_for_another_connections_write_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut b = Store::open(&path).unwrap();
        b.begin_lineage(10, 100).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let other = path.clone();
        let a = std::thread::spawn(move || {
            let mut a = Store::open(&other).unwrap();
            let tx = a.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx.execute("INSERT INTO merge_batches (pr, first_pr, rebuilds, began_at, rerun_used) VALUES (500, 500, 0, 1, 0)", []).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            tx.commit().unwrap();
        });
        held_rx.recv().unwrap();
        // A deferred transaction would read, then fail at once on its first write; an immediate one waits its turn.
        assert_eq!(b.note_rebuild(10, 11, 200).unwrap(), 1);
        a.join().unwrap();
        assert_eq!(b.lineage_for(500).unwrap().unwrap().first_pr, 500);
    }

    #[test]
    fn replaying_a_rebuild_does_not_count_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.note_rebuild(10, 11, 300).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 11, 400).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 12, 500).unwrap(), 2);
        assert_eq!(store.lineage_for(10).unwrap().unwrap().rebuilds, 2);
    }

    #[test]
    fn a_second_open_stop_is_refused_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let a = Store::open(&path).unwrap();
        let b = Store::open(&path).unwrap();
        let id = a.record_stop(&stop(100)).unwrap();
        assert!(b.record_stop(&stop(150)).is_err());
        assert_eq!(b.open_stop().unwrap().unwrap().id, id);
        assert!(b.clear_stop(200).unwrap());
        assert!(a.record_stop(&stop(300)).is_ok());
    }
}
