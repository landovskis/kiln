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

impl Store {
    /// Opens the database, creating it (and its folder) when it is missing.
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| StoreError(format!("{} cannot be created: {e}", parent.display())))?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS decisions (
                repo TEXT NOT NULL,
                project_id TEXT NOT NULL,
                identifier TEXT NOT NULL,
                place TEXT NOT NULL,
                owner TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (repo, project_id, identifier, at)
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
}
