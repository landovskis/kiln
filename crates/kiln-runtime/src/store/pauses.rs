//! Which projects are paused. `kiln.toml` gives a project's starting value; the database then decides.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, ffi, params};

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

/// Each stored project id and whether it is paused. It creates nothing and writes nothing of its own; only when a
/// writer died mid-commit does it open for writing, so that SQLite can roll that writer's journal back, which a
/// read-only connection cannot. A missing file, or a database made before there were pauses, holds none; a database
/// that cannot be read is an error, never "nothing is paused".
pub fn read_pauses(db_path: &Path) -> Result<HashMap<String, bool>, StoreError> {
    let failed = |e: &dyn std::fmt::Display| StoreError::new(format!("the pauses in {} cannot be read: {e}", db_path.display()));
    if !db_path.try_exists().map_err(|e| failed(&e))? {
        return Ok(HashMap::new());
    }
    match select_pauses(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Err(e) if e.sqlite_error().is_some_and(|e| e.extended_code == ffi::SQLITE_READONLY_ROLLBACK) => {
            select_pauses(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        }
        read => read,
    }
    .map_err(|e| failed(&e))
}

fn select_pauses(db_path: &Path, access: OpenFlags) -> rusqlite::Result<HashMap<String, bool>> {
    let db = Connection::open_with_flags(db_path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    if !db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_pauses'")?.exists([])? {
        return Ok(HashMap::new());
    }
    db.prepare("SELECT project_id, paused FROM project_pauses")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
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

    #[test]
    fn a_hot_journal_is_rolled_back_and_the_committed_pauses_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        // Enough rows, each long, to fill far more pages than the writer below may cache.
        let projects: Vec<_> = (0..2000).map(|n| project(&format!("p{n:0>500}"), true)).collect();
        let store = Store::open(&path).unwrap();
        store.seed_pauses(&projects, 1).unwrap();
        // A writer that has spilled into the file but not committed; copying both files now is what a kill leaves.
        store.db.execute_batch("PRAGMA cache_size = 10; PRAGMA cache_spill = 10; BEGIN IMMEDIATE; UPDATE project_pauses SET paused = 0").unwrap();
        let copy = dir.path().join("copy.db");
        std::fs::copy(&path, &copy).unwrap();
        std::fs::copy(dir.path().join("t.db-journal"), dir.path().join("copy.db-journal")).unwrap();

        let db = rusqlite::Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let refused = db.query_row("SELECT COUNT(*) FROM project_pauses", [], |r| r.get::<_, i64>(0)).unwrap_err();
        assert_eq!(refused.sqlite_error().map(|e| e.extended_code), Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK), "the journal is hot");
        drop(db);

        let pauses = read_pauses(&copy).unwrap();
        assert_eq!(pauses.len(), 2000);
        assert!(pauses.values().all(|paused| *paused), "the uncommitted change is not seen");
    }
}
