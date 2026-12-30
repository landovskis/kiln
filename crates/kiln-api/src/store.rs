//! The store's tables, as the coordinator writes them and the workbench server reads them: both make them from here.
//! These are the tables the server reads, with the few only the coordinator reads that belong in a batch with them
//! (such as `deliveries`). Each batch is safe to run on a database that has the tables already. Columns added to older
//! databases are the coordinator's to migrate.

/// What the line is made of: repositories and projects.
pub const CATALOG: &str = "CREATE TABLE IF NOT EXISTS catalog_repos (
    repo TEXT PRIMARY KEY COLLATE NOCASE,
    is_primary INTEGER NOT NULL,
    cap_in_flight INTEGER NOT NULL,
    cap_awaiting_approval INTEGER NOT NULL,
    recorded_at INTEGER,
    product TEXT
);
CREATE TABLE IF NOT EXISTS catalog_projects (
    repo TEXT NOT NULL COLLATE NOCASE,
    project_id TEXT NOT NULL,
    product TEXT NOT NULL,
    project TEXT NOT NULL,
    paused INTEGER NOT NULL,
    PRIMARY KEY (repo, project_id)
);
-- Whether each project is paused, and when that was last set. Unlike the catalog, no pass writes over a row.
CREATE TABLE IF NOT EXISTS project_pauses (
    project_id TEXT PRIMARY KEY,
    paused INTEGER NOT NULL,
    changed_at INTEGER NOT NULL
);";

/// Where every issue was, each time it was recorded.
pub const DECISIONS: &str = "CREATE TABLE IF NOT EXISTS decisions (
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
CREATE INDEX IF NOT EXISTS decisions_by_repo_issue ON decisions (repo, identifier, at);";

/// Deploys, station runs and attempts, the passes of the loops, merge stops and the running steps.
pub const PIPELINE: &str = "CREATE TABLE IF NOT EXISTS deploy_actions (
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
-- The workbench looks up one run's attempt on every poll.
CREATE INDEX IF NOT EXISTS station_attempts_by_run ON station_attempts (repo, issue, station, started_at);
CREATE TABLE IF NOT EXISTS station_runs (
    repo TEXT NOT NULL,
    issue TEXT NOT NULL,
    station TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (repo, issue, station)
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
CREATE TABLE IF NOT EXISTS plan_passes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    planned INTEGER NOT NULL,
    handed_back INTEGER NOT NULL,
    stopped_on TEXT
);
CREATE TABLE IF NOT EXISTS merge_stops (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    step TEXT NOT NULL,
    reason TEXT NOT NULL,
    integration_pr INTEGER,
    head TEXT,
    at INTEGER NOT NULL,
    cleared_at INTEGER,
    repo TEXT NOT NULL DEFAULT ''
);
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
);
-- One live lease per issue and step; finishing or expiring a step removes its row.
CREATE TABLE IF NOT EXISTS steps (
    issue TEXT NOT NULL,
    step TEXT NOT NULL,
    head TEXT NOT NULL,
    pid INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    heavy INTEGER NOT NULL,
    verdict_path TEXT,
    PRIMARY KEY (issue, step)
);";

/// What each station run's agent did.
pub const FEEDS: &str = "CREATE TABLE IF NOT EXISTS station_feeds (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, withheld INTEGER NOT NULL, capped INTEGER NOT NULL, last_action_at INTEGER,
    PRIMARY KEY (repo, issue, station, run_started_at));
CREATE TABLE IF NOT EXISTS station_actions (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, seq INTEGER NOT NULL, at INTEGER NOT NULL, tool TEXT NOT NULL,
    text TEXT NOT NULL, PRIMARY KEY (repo, issue, station, run_started_at, seq));
-- Old feeds are deleted by age while the write lock is held.
CREATE INDEX IF NOT EXISTS station_actions_by_start ON station_actions (run_started_at);";

/// The task runner's runs, rounds, gates and guards.
pub const RUNS: &str = "CREATE TABLE IF NOT EXISTS loop_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    phase TEXT NOT NULL,
    item TEXT NOT NULL,
    at INTEGER NOT NULL,
    -- finished, blocked, failed, refused or stopped
    ended TEXT NOT NULL,
    task TEXT,
    gate TEXT,
    guard TEXT,
    check_kind TEXT,
    phrase TEXT,
    why TEXT
);
CREATE INDEX IF NOT EXISTS loop_runs_item ON loop_runs (repo, item, at);
CREATE TABLE IF NOT EXISTS task_runs (
    run_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    task TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);
CREATE TABLE IF NOT EXISTS task_rounds (
    run_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    round INTEGER NOT NULL,
    -- ran, failed, refused or stop
    outcome TEXT NOT NULL,
    detail TEXT NOT NULL,
    PRIMARY KEY (run_id, seq, round)
);
CREATE TABLE IF NOT EXISTS gate_runs (
    run_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    n INTEGER NOT NULL,
    gate TEXT NOT NULL,
    round INTEGER NOT NULL,
    -- passed, not_passed, running or hand_back
    check_kind TEXT NOT NULL,
    why TEXT,
    PRIMARY KEY (run_id, seq, n)
);
CREATE TABLE IF NOT EXISTS guard_runs (
    run_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    n INTEGER NOT NULL,
    guard TEXT NOT NULL,
    round INTEGER NOT NULL,
    -- allow, refuse or retry
    verdict TEXT NOT NULL,
    why TEXT,
    PRIMARY KEY (run_id, seq, n)
);";

/// The daemon's queue and the state of its loops.
pub const DAEMON: &str = "CREATE TABLE IF NOT EXISTS wakeups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    project TEXT,
    issue TEXT,
    product TEXT,
    reason TEXT NOT NULL,
    queued_at INTEGER NOT NULL,
    not_before INTEGER NOT NULL,
    taken_at INTEGER,
    done_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    restarts INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS wakeups_kind ON wakeups (kind, done_at, taken_at);
CREATE INDEX IF NOT EXISTS wakeups_due ON wakeups (not_before) WHERE done_at IS NULL;
CREATE TABLE IF NOT EXISTS deliveries (
    source TEXT NOT NULL,
    id TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (source, id)
);
CREATE TABLE IF NOT EXISTS daemon_loops (
    kind TEXT PRIMARY KEY,
    consecutive_timeouts INTEGER NOT NULL DEFAULT 0,
    consecutive_panics INTEGER NOT NULL DEFAULT 0,
    backoff_until INTEGER,
    last_run_started INTEGER,
    last_run_ended INTEGER,
    last_outcome TEXT,
    last_sweep INTEGER
);
CREATE TABLE IF NOT EXISTS daemon_unit_loops (
    kind TEXT NOT NULL,
    product TEXT NOT NULL,
    consecutive_timeouts INTEGER NOT NULL DEFAULT 0,
    consecutive_panics INTEGER NOT NULL DEFAULT 0,
    backoff_until INTEGER,
    last_run_started INTEGER,
    last_run_ended INTEGER,
    last_outcome TEXT,
    last_sweep INTEGER,
    PRIMARY KEY (kind, product)
);
CREATE TABLE IF NOT EXISTS hook_sources (
    source TEXT PRIMARY KEY,
    last_delivery INTEGER,
    last_warned INTEGER,
    silent INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS daemon_meta (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);";

/// The monthly delivery figures `kiln-runtime metrics` writes and the overview reads. `json` is a `MetricsRow`; the
/// workbench never reaches the tracker, so the command stores what it computed here.
pub const METRICS: &str = "CREATE TABLE IF NOT EXISTS metrics_months (
    repo TEXT NOT NULL,
    month TEXT NOT NULL,
    json TEXT NOT NULL,
    computed_at INTEGER NOT NULL,
    feature_lead_median_s INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, month)
);";

/// Adds `metrics_months.feature_lead_median_s` to a database made before it, which keeps its rows: guarded by
/// `pragma_table_info`, so running it again does nothing.
pub const METRICS_FEATURE_COLUMN_PRESENT: &str = "SELECT COUNT(*) FROM pragma_table_info('metrics_months') WHERE name = 'feature_lead_median_s'";
pub const METRICS_ADD_FEATURE_COLUMN: &str = "ALTER TABLE metrics_months ADD COLUMN feature_lead_median_s INTEGER NOT NULL DEFAULT 0";

/// Every batch.
pub const ALL: [&str; 7] = [CATALOG, DECISIONS, PIPELINE, FEEDS, RUNS, DAEMON, METRICS];

/// The outcome of the run's newest attempt. Here so that `kiln-runtime`'s store tests and the reader use the same SQL.
pub const ATTEMPT_OUTCOME: &str = "SELECT outcome FROM station_attempts \
    WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND started_at = ?4 ORDER BY id DESC LIMIT 1";

/// Here so that `kiln-runtime`'s store tests can check its plan against the real tables.
pub const NEWEST_ACTIONS: &str = "SELECT seq, at, tool, text FROM station_actions \
    WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4 ORDER BY seq DESC LIMIT ?5";
