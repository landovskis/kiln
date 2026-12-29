//! The one write the workbench makes: whether a project is paused, in `project_pauses`. It never creates the database,
//! and writes no other table.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

/// How long the write waits for another process's lock before it says the store is busy.
const BUSY_TIMEOUT: Duration = Duration::from_millis(2000);

/// Why a pause was not set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// There is no database, or it was made before there were pauses: no recording pass has run yet.
    NotRecorded,
    /// The catalog holds no project with this id.
    UnknownProject,
    /// Another process held the store for longer than the busy timeout.
    Busy,
    /// Anything else: the file is not a database, or cannot be written.
    Broken(String),
}

/// Sets whether the project is paused, as of `now`.
pub fn set_pause(db: &Path, project_id: &str, paused: bool, now: i64) -> Result<(), WriteError> {
    if !db.try_exists().map_err(|e| WriteError::Broken(e.to_string()))? {
        return Err(WriteError::NotRecorded);
    }
    // Without `CREATE`: a file removed since the check above is an error, not a new empty database. Opened for
    // writing, SQLite also rolls back the journal a killed writer left.
    let mut db = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(classify)?;
    db.busy_timeout(BUSY_TIMEOUT).map_err(classify)?;
    // Immediate: the checks and the write see the same store.
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(classify)?;
    if !holds(&tx, "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", "project_pauses")? {
        return Err(WriteError::NotRecorded);
    }
    if !holds(&tx, "SELECT 1 FROM catalog_projects WHERE project_id = ?1", project_id)? {
        return Err(WriteError::UnknownProject);
    }
    tx.execute(
        "INSERT INTO project_pauses (project_id, paused, changed_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(project_id) DO UPDATE SET paused = ?2, changed_at = ?3",
        params![project_id, paused, now],
    )
    .map_err(classify)?;
    tx.commit().map_err(classify)
}

/// Whether `query`, with `value` bound, finds a row.
fn holds(db: &Connection, query: &str, value: &str) -> Result<bool, WriteError> {
    db.prepare(query).and_then(|mut s| s.exists([value])).map_err(classify)
}

fn classify(e: rusqlite::Error) -> WriteError {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    match &e {
        rusqlite::Error::SqliteFailure(f, _) if matches!(f.code, DatabaseBusy | DatabaseLocked) => WriteError::Busy,
        _ => WriteError::Broken(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, OpenFlags};

    use super::*;
    use crate::server::testdb::{self, TempDir, catalog_project};

    fn db(dir: &TempDir) -> Connection {
        let db = testdb::full(&dir.db());
        catalog_project(&db, "o/r", "p1", "Cityloom", "cityloom", false);
        db
    }

    fn rows(db: &Connection) -> Vec<(String, bool, i64)> {
        db.prepare("SELECT project_id, paused, changed_at FROM project_pauses ORDER BY project_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn sets_and_replaces_a_pause() {
        let dir = TempDir::new();
        let db = db(&dir);
        set_pause(&dir.db(), "p1", true, 100).unwrap();
        assert_eq!(rows(&db), [("p1".to_string(), true, 100)]);
        set_pause(&dir.db(), "p1", false, 200).unwrap();
        assert_eq!(rows(&db), [("p1".to_string(), false, 200)]);
    }

    #[test]
    fn an_unknown_project_writes_nothing() {
        let dir = TempDir::new();
        let db = db(&dir);
        assert_eq!(set_pause(&dir.db(), "p2", true, 100), Err(WriteError::UnknownProject));
        assert_eq!(rows(&db), []);
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let dir = TempDir::new();
        assert_eq!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::NotRecorded));
        assert!(!dir.db().exists());
    }

    #[test]
    fn a_database_without_the_table_is_not_recorded() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch("DROP TABLE project_pauses").unwrap();
        assert_eq!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::NotRecorded));
        let made: i64 = db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'project_pauses'", [], |r| r.get(0)).unwrap();
        assert_eq!(made, 0, "the table is not made");
    }

    #[test]
    fn a_locked_database_is_busy() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert_eq!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::Busy));
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(rows(&db), []);
    }

    #[test]
    fn a_reader_that_holds_off_the_commit_makes_it_busy() {
        let dir = TempDir::new();
        let db = db(&dir);
        // An open read transaction: the write begins, but cannot commit.
        db.execute_batch("BEGIN").unwrap();
        assert_eq!(rows(&db), []);
        assert_eq!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::Busy));
        db.execute_batch("COMMIT").unwrap();
        assert_eq!(rows(&db), []);
    }

    #[test]
    fn a_read_only_file_is_broken() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let db = db(&dir);
        std::fs::set_permissions(dir.db(), std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(matches!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::Broken(_))));
        assert_eq!(rows(&db), []);
    }

    #[test]
    fn a_file_that_is_not_a_database_is_broken() {
        let dir = TempDir::new();
        std::fs::write(dir.db(), "this is not a database, and it is long enough to be read as one").unwrap();
        assert!(matches!(set_pause(&dir.db(), "p1", true, 100), Err(WriteError::Broken(_))));
    }

    #[test]
    fn a_killed_writers_journal_is_rolled_back_before_the_pause_is_set() {
        let dir = TempDir::new();
        let db = db(&dir);
        // Enough rows, each long, to fill far more pages than the writer below may cache.
        for n in 0..2000 {
            db.execute("INSERT INTO project_pauses VALUES (?1, 1, 1)", [format!("x{n:0>500}")]).unwrap();
        }
        // A writer that has spilled into the file but not committed; copying both files now is what a kill leaves.
        db.execute_batch("PRAGMA cache_size = 10; PRAGMA cache_spill = 10; BEGIN IMMEDIATE; UPDATE project_pauses SET paused = 0").unwrap();
        let copy = dir.path().join("copy.db");
        std::fs::copy(dir.db(), &copy).unwrap();
        std::fs::copy(dir.path().join("t.db-journal"), dir.path().join("copy.db-journal")).unwrap();
        let reader = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let refused = reader.query_row("SELECT COUNT(*) FROM project_pauses", [], |r| r.get::<_, i64>(0)).unwrap_err();
        assert_eq!(refused.sqlite_error().map(|e| e.extended_code), Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK), "the journal is hot");
        drop(reader);

        set_pause(&copy, "p1", true, 100).unwrap();

        let healed = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let paused: i64 = healed.query_row("SELECT COUNT(*) FROM project_pauses WHERE paused", [], |r| r.get(0)).unwrap();
        assert_eq!(paused, 2001, "the uncommitted change is gone and the new pause is there");
    }
}
