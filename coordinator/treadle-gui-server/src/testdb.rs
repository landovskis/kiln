//! Fixture databases for the reader's tests: the same `CREATE TABLE` statements as `Store::open` in the
//! `treadle` crate (the drift test over there fails when the two part ways).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::{Connection, params};

/// A folder under the system's temporary one, removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("treadle-gui-reader-{}-{n}", std::process::id()));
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

const DECISIONS_NEW: &str = "CREATE TABLE decisions (
    repo TEXT NOT NULL,
    project_id TEXT NOT NULL,
    identifier TEXT NOT NULL,
    place TEXT NOT NULL,
    owner TEXT NOT NULL,
    at INTEGER NOT NULL,
    title TEXT,
    state TEXT,
    pr_number INTEGER,
    pr_head TEXT,
    PRIMARY KEY (repo, project_id, identifier, at)
);";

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

const OTHER_TABLES: &str = "CREATE TABLE deploy_actions (
    repo TEXT NOT NULL,
    identifier TEXT NOT NULL,
    merge_sha TEXT NOT NULL,
    action TEXT NOT NULL,
    detail TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE station_attempts (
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
CREATE TABLE station_runs (
    repo TEXT NOT NULL,
    issue TEXT NOT NULL,
    station TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (repo, issue, station)
);
CREATE TABLE steps (
    issue TEXT NOT NULL,
    step TEXT NOT NULL,
    head TEXT NOT NULL,
    pid INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    heavy INTEGER NOT NULL,
    verdict_path TEXT,
    PRIMARY KEY (issue, step)
);
CREATE TABLE intake_passes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    taken INTEGER NOT NULL,
    planned INTEGER NOT NULL,
    handed_back INTEGER NOT NULL,
    stopped_on TEXT
);
CREATE TABLE merge_stops (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    step TEXT NOT NULL,
    reason TEXT NOT NULL,
    integration_pr INTEGER,
    head TEXT,
    at INTEGER NOT NULL,
    cleared_at INTEGER
);
CREATE TABLE merge_passes (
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
);";

/// A database with every table, the decisions table with its newest columns.
pub fn full(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(DECISIONS_NEW).unwrap();
    db.execute_batch(OTHER_TABLES).unwrap();
    db
}

/// A database with every table, the decisions table with its original six columns.
pub fn old(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(DECISIONS_OLD).unwrap();
    db.execute_batch(OTHER_TABLES).unwrap();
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
