//! Fixture databases for the reader's tests, made from the schema in `kiln_api::store`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use kiln_api::store;
use rusqlite::{Connection, params};

/// A folder under the system's temporary one, removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("kiln-workbench-reader-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn db(&self) -> PathBuf {
        self.0.join("t.db")
    }
}

impl Default for TempDir {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The decisions table as it was before it kept title, state and PR: six columns.
const DECISIONS_OLD: &str = "CREATE TABLE decisions (
    repo TEXT NOT NULL,
    project_id TEXT NOT NULL,
    identifier TEXT NOT NULL,
    place TEXT NOT NULL,
    owner TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (repo, project_id, identifier, at)
);";

/// The catalog's tables, for a database made without them.
pub fn add_catalog(db: &Connection) {
    db.execute_batch(store::CATALOG).unwrap();
}

pub fn catalog_repo(db: &Connection, repo: &str, primary: bool, caps: (u32, u32), recorded_at: Option<i64>) {
    db.execute("INSERT OR REPLACE INTO catalog_repos VALUES (?1, ?2, ?3, ?4, ?5, NULL)", params![repo, primary, caps.0, caps.1, recorded_at]).unwrap();
}

/// A paired repository no pass has reached: only its product is known.
pub fn unrecorded_repo(db: &Connection, repo: &str, product: &str) {
    db.execute("INSERT INTO catalog_repos VALUES (?1, 0, 0, 0, NULL, ?2)", params![repo, product]).unwrap();
}

pub fn catalog_project(db: &Connection, repo: &str, project_id: &str, product: &str, name: &str, paused: bool) {
    db.execute("INSERT OR REPLACE INTO catalog_projects VALUES (?1, ?2, ?3, ?4, ?5)", params![repo, project_id, product, name, paused]).unwrap();
}

/// A database with every table, the decisions table with its newest columns.
pub fn full(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    for batch in store::ALL {
        db.execute_batch(batch).unwrap();
    }
    db
}

/// A loop run's row; returns its id. `end` is `(ended, task, gate, guard, check_kind, phrase, why)`.
/// A loop run's end columns, as `loop_runs` stores them: ended, task, gate, guard, check, phrase, why.
#[allow(clippy::type_complexity)]
pub type End<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>, Option<&'a str>, Option<&'a str>, Option<&'a str>);

pub fn loop_run(db: &Connection, repo: &str, phase: &str, item: &str, at: i64, end: End<'_>) -> i64 {
    db.execute(
        "INSERT INTO loop_runs (repo, phase, item, at, ended, task, gate, guard, check_kind, phrase, why) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![repo, phase, item, at, end.0, end.1, end.2, end.3, end.4, end.5, end.6],
    )
    .unwrap();
    db.last_insert_rowid()
}

/// A finished loop run's end, for `loop_run`.
pub const FINISHED: End<'static> = ("finished", None, None, None, None, None, None);

/// A database with every table, the decisions table with its original six columns.
pub fn old(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(DECISIONS_OLD).unwrap();
    db.execute_batch(store::PIPELINE).unwrap();
    db.execute_batch(store::FEEDS).unwrap();
    db
}

/// A decision of the full schema, with a title, a state and no PR.
pub fn decision(db: &Connection, repo: &str, identifier: &str, place: &str, owner: &str, at: i64) {
    db.execute(
        "INSERT INTO decisions (repo, project_id, identifier, place, owner, at, title, state) VALUES (?1, 'p1', ?2, ?3, ?4, ?5, 'a title', 'Todo')",
        params![repo, identifier, place, owner, at],
    )
    .unwrap();
}
