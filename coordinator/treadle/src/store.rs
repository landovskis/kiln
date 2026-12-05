//! The only thing Treadle writes: its own decisions, in SQLite. Where an issue
//! stands is never read back from here; losing the file changes no placement.

use std::fmt;
use std::path::Path;

use rusqlite::{Connection, params};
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
            )",
        )?;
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
}
