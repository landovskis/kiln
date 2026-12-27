//! Fixture databases for the reader's tests: the same `CREATE TABLE` statements as `Store::open` in the
//! `kiln` crate (the drift test over there fails when the two part ways).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::{Connection, params};

/// A folder under the system's temporary one, removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("kiln-gui-reader-{}-{n}", std::process::id()));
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
);
CREATE INDEX decisions_by_repo_issue ON decisions (repo, identifier, at);";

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
CREATE TABLE plan_passes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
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
    cleared_at INTEGER,
    repo TEXT NOT NULL DEFAULT ''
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
);
CREATE TABLE station_feeds (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, withheld INTEGER NOT NULL, capped INTEGER NOT NULL, last_action_at INTEGER,
    PRIMARY KEY (repo, issue, station, run_started_at));
CREATE TABLE station_actions (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, seq INTEGER NOT NULL, at INTEGER NOT NULL, tool TEXT NOT NULL,
    text TEXT NOT NULL, PRIMARY KEY (repo, issue, station, run_started_at, seq));";

/// The catalog, as `kiln`'s store makes it.
const CATALOG_TABLES: &str = "CREATE TABLE catalog_repos (
    repo TEXT PRIMARY KEY COLLATE NOCASE, is_primary INTEGER NOT NULL, cap_in_flight INTEGER NOT NULL,
    cap_awaiting_approval INTEGER NOT NULL, recorded_at INTEGER, product TEXT
);
CREATE TABLE catalog_projects (
    repo TEXT NOT NULL COLLATE NOCASE, project_id TEXT NOT NULL, product TEXT NOT NULL, project TEXT NOT NULL,
    paused INTEGER NOT NULL, PRIMARY KEY (repo, project_id)
);";

/// The catalog's tables, for a database made without them.
pub fn add_catalog(db: &Connection) {
    db.execute_batch(CATALOG_TABLES).unwrap();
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

/// The task runner's tables, as `kiln/src/store/runs.rs` makes them.
/// The daemon's tables, as `kiln`'s store makes them.
const DAEMON_TABLES: &str = "CREATE TABLE wakeups (
    id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, project TEXT, issue TEXT, reason TEXT NOT NULL,
    queued_at INTEGER NOT NULL, not_before INTEGER NOT NULL, taken_at INTEGER, done_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0, restarts INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE deliveries (source TEXT NOT NULL, id TEXT NOT NULL, received_at INTEGER NOT NULL, PRIMARY KEY (source, id));
CREATE TABLE daemon_loops (
    kind TEXT PRIMARY KEY, consecutive_timeouts INTEGER NOT NULL DEFAULT 0, consecutive_panics INTEGER NOT NULL DEFAULT 0,
    backoff_until INTEGER, last_run_started INTEGER, last_run_ended INTEGER, last_outcome TEXT, last_sweep INTEGER
);
CREATE TABLE hook_sources (source TEXT PRIMARY KEY, last_delivery INTEGER, last_warned INTEGER, silent INTEGER NOT NULL DEFAULT 0);
CREATE TABLE daemon_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);";

const RUN_TABLES: &str = "CREATE TABLE loop_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    phase TEXT NOT NULL,
    item TEXT NOT NULL,
    at INTEGER NOT NULL,
    ended TEXT NOT NULL,
    task TEXT,
    gate TEXT,
    guard TEXT,
    check_kind TEXT,
    phrase TEXT,
    why TEXT
);
CREATE TABLE task_runs (run_id INTEGER NOT NULL, seq INTEGER NOT NULL, task TEXT NOT NULL, PRIMARY KEY (run_id, seq));
CREATE TABLE task_rounds (
    run_id INTEGER NOT NULL, seq INTEGER NOT NULL, round INTEGER NOT NULL, outcome TEXT NOT NULL, detail TEXT NOT NULL,
    PRIMARY KEY (run_id, seq, round)
);
CREATE TABLE gate_runs (
    run_id INTEGER NOT NULL, seq INTEGER NOT NULL, n INTEGER NOT NULL, gate TEXT NOT NULL, round INTEGER NOT NULL,
    check_kind TEXT NOT NULL, why TEXT, PRIMARY KEY (run_id, seq, n)
);
CREATE TABLE guard_runs (
    run_id INTEGER NOT NULL, seq INTEGER NOT NULL, n INTEGER NOT NULL, guard TEXT NOT NULL, round INTEGER NOT NULL,
    verdict TEXT NOT NULL, why TEXT, PRIMARY KEY (run_id, seq, n)
);";

/// A database with every table, the decisions table with its newest columns.
pub fn full(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(DECISIONS_NEW).unwrap();
    db.execute_batch(OTHER_TABLES).unwrap();
    db.execute_batch(RUN_TABLES).unwrap();
    db.execute_batch(DAEMON_TABLES).unwrap();
    db.execute_batch(CATALOG_TABLES).unwrap();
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
