//! Which projects are paused. `kiln.toml` gives a project's starting value; the database then decides.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{BUSY_TIMEOUT, Store, StoreError};
use crate::config::ProjectConfig;

impl Store {
    /// Gives each project that has no row yet its configured value, set at `now`; a row already there is left alone.
    pub fn seed_pauses(&self, projects: &[ProjectConfig], now: i64) -> Result<(), StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        for p in projects {
            tx.execute(
                "INSERT OR IGNORE INTO project_pauses (project_id, paused, changed_at) VALUES (?1, ?2, ?3)",
                params![p.tracker_project_id, p.paused, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Each stored project id and whether it is paused. It creates and writes nothing. A missing file, or a database made
/// before there were pauses, holds none; a database that cannot be read is an error, never "nothing is paused".
pub fn read_pauses(db_path: &Path) -> Result<HashMap<String, bool>, StoreError> {
    let failed = |e: &dyn std::fmt::Display| StoreError::new(format!("the pauses in {} cannot be read: {e}", db_path.display()));
    if !db_path.try_exists().map_err(|e| failed(&e))? {
        return Ok(HashMap::new());
    }
    let read = || -> rusqlite::Result<HashMap<String, bool>> {
        let db = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        if !db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_pauses'")?.exists([])? {
            return Ok(HashMap::new());
        }
        db.prepare("SELECT project_id, paused FROM project_pauses")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    };
    read().map_err(|e| failed(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::project;

    #[test]
    fn seeding_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open(&path).unwrap();
        store.seed_pauses(&[project("p1", true)], 1).unwrap();
        store.seed_pauses(&[project("p1", false)], 2).unwrap();
        assert_eq!(read_pauses(&path).unwrap(), HashMap::from([("p1".to_string(), true)]));
    }

    #[test]
    fn no_database_and_no_table_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(read_pauses(&missing).unwrap().is_empty());
        assert!(!missing.exists(), "reading creates nothing");
        let empty = dir.path().join("empty.db");
        rusqlite::Connection::open(&empty).unwrap().execute_batch("VACUUM").unwrap();
        assert!(read_pauses(&empty).unwrap().is_empty());
    }

    #[test]
    fn a_file_that_is_not_a_database_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.db");
        std::fs::write(&path, b"not a database").unwrap();
        assert!(read_pauses(&path).is_err());
    }
}
