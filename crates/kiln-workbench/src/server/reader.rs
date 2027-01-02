//! Reads the coordinator's SQLite store. Every call opens the file read-only, so a file that is not there yet is an
//! empty state, and nothing here creates it or changes what was committed. The one exception to read-only: a killed
//! writer's journal is rolled back, see `Reader::connect`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_api::store::{ATTEMPT_OUTCOME, NEWEST_ACTIONS};
pub use kiln_api::{Owner, PlaceName, PrRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, ffi, params};

/// How long a read waits for a writer's lock before it says the store is busy.
const BUSY_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// A writer held the store for longer than the busy timeout.
    Busy,
    /// Anything else: the file is not a database, or a column is not there.
    Broken(String),
}

/// A decision as stored: the issue's latest placement, or one of its history.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRow {
    /// The repository that recorded it.
    pub repo: String,
    pub project_id: String,
    pub identifier: String,
    pub title: Option<String>,
    pub state: Option<String>,
    pub place: PlaceName,
    pub owner: Owner,
    pub pr: Option<PrRef>,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRow {
    pub id: i64,
    pub repo: String,
    pub issue: String,
    pub station: String,
    pub provider: String,
    pub model: Option<String>,
    pub sandbox: String,
    pub outcome: String,
    pub detail: String,
    pub started_at: i64,
    pub ended_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployRow {
    pub repo: String,
    pub identifier: String,
    pub merge_sha: String,
    pub action: String,
    pub detail: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakePassRow {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub taken: i64,
    pub planned: i64,
    pub handed_back: i64,
    pub stopped_on: Option<String>,
}

/// One row of `plan_passes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPassRow {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub planned: i64,
    pub handed_back: i64,
    pub stopped_on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePassRow {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub outcome: String,
    pub dispatched: bool,
    pub merged: i64,
    pub records: i64,
    pub handed_back: i64,
    pub errors: i64,
    pub stopped_on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopRow {
    /// Empty on a stop from before stops named their repository.
    pub repo: String,
    pub id: i64,
    pub step: String,
    pub reason: String,
    pub integration_pr: Option<u64>,
    pub head: Option<String>,
    pub at: i64,
    pub cleared_at: Option<i64>,
}

/// A station run noted as running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub repo: String,
    pub issue: String,
    pub station: String,
    pub started_at: i64,
}

/// A gate or build step's lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRow {
    pub issue: String,
    pub step: String,
    pub started_at: i64,
    /// The file the step writes its exit status to.
    pub verdict_path: Option<String>,
}

/// One run's row of `station_feeds`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedRow {
    pub withheld: bool,
    pub capped: bool,
    pub last_action_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAction {
    pub seq: u32,
    pub at: i64,
    pub tool: String,
    pub text: String,
}

/// What the store holds of one station run, read at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRun {
    pub feed: Option<FeedRow>,
    /// When the run's note expires.
    pub noted_until: Option<i64>,
    /// The outcome of the run's attempt, as stored.
    pub outcome: Option<String>,
    /// The newest actions, oldest first; none of a withheld feed.
    pub actions: Vec<StoredAction>,
    /// How many actions the store holds, shown or not.
    pub total_actions: u32,
}

pub struct Reader {
    path: PathBuf,
}

fn classify(e: rusqlite::Error) -> ReadError {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    match &e {
        rusqlite::Error::SqliteFailure(f, _) if matches!(f.code, DatabaseBusy | DatabaseLocked) => ReadError::Busy,
        _ => ReadError::Broken(e.to_string()),
    }
}

fn missing_table(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m.contains("no such table"))
}

/// Reads the schema, the smallest read that notices a journal left to roll back.
fn probe(db: &Connection) -> rusqlite::Result<()> {
    db.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()))
}

/// The repositories as one parameter, for `repo IN (SELECT value FROM json_each(?))`.
pub(crate) fn repo_list(repos: &[String]) -> String {
    serde_json::to_string(repos).unwrap_or_default()
}

/// A missing table reads as nothing, so that it does not hide what the other tables hold.
fn or_nothing<T: Default>(result: rusqlite::Result<T>) -> rusqlite::Result<T> {
    match result {
        Err(e) if missing_table(&e) => Ok(T::default()),
        other => other,
    }
}

fn feed_row(db: &Connection, repo: &str, issue: &str, station: &str, started_at: i64) -> rusqlite::Result<Option<FeedRow>> {
    db.query_row(
        "SELECT withheld, capped, last_action_at FROM station_feeds WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4",
        params![repo, issue, station, started_at],
        |r| Ok(FeedRow { withheld: r.get(0)?, capped: r.get(1)?, last_action_at: r.get(2)? }),
    )
    .optional()
}

/// The run's newest `limit` actions, oldest first, and how many it has in all. Call inside a transaction, so that the
/// two agree.
fn newest_actions(db: &Connection, repo: &str, issue: &str, station: &str, started_at: i64, limit: u32) -> rusqlite::Result<(Vec<StoredAction>, u32)> {
    let mut stmt = db.prepare(NEWEST_ACTIONS)?;
    let mut actions = stmt
        .query_map(params![repo, issue, station, started_at, limit], |r| Ok(StoredAction { seq: r.get(0)?, at: r.get(1)?, tool: r.get(2)?, text: r.get(3)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    actions.reverse();
    // Counted on its own: the key's index answers it without reading an action.
    let total = db.query_row(
        "SELECT COUNT(*) FROM station_actions WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND run_started_at = ?4",
        params![repo, issue, station, started_at],
        |r| r.get(0),
    )?;
    Ok((actions, total))
}

fn pr_of(number: Option<i64>, head: Option<String>) -> Option<PrRef> {
    let number = u64::try_from(number?).ok()?;
    Some(PrRef { number, head: head.unwrap_or_default() })
}

/// The newest row of each issue in the repositories of `?1`. `decisions` keeps every pass and is never trimmed, so this
/// steps from issue to issue of each repository through `decisions_by_repo_issue`, reading neither the history nor a
/// repository not asked for, then keeps the newest of an issue's rows across repositories.
const NEWEST: &str = "(WITH RECURSIVE heads(source, name) AS (
        SELECT value, (SELECT MIN(identifier) FROM decisions WHERE repo = value) FROM json_each(?1)
        UNION ALL
        SELECT source, (SELECT MIN(identifier) FROM decisions WHERE repo = source AND identifier > name)
        FROM heads WHERE name IS NOT NULL
    ),
    newest(id) AS (
        SELECT (SELECT rowid FROM decisions WHERE repo = source AND identifier = name ORDER BY at DESC, rowid DESC LIMIT 1)
        FROM heads WHERE name IS NOT NULL
    )
    SELECT * FROM (
        SELECT n.*, ROW_NUMBER() OVER (PARTITION BY n.identifier ORDER BY n.at DESC, n.rowid DESC) AS place_in_issue
        FROM newest CROSS JOIN decisions n ON n.rowid = newest.id
    ) WHERE place_in_issue = 1)";

/// Both seek one issue's rows through `decisions_by_repo_issue`, in the repositories of `?1`, and not the history.
const LAST_OPEN_SQL: &str = "SELECT MAX(at) FROM decisions WHERE repo IN (SELECT value FROM json_each(?1)) AND identifier = ?2 AND place <> 'Closed'";
const FIRST_CLOSED_SQL: &str = "SELECT MIN(at) FROM decisions WHERE repo IN (SELECT value FROM json_each(?1)) AND identifier = ?2 AND at > ?3";

impl Reader {
    /// Remembers the path; nothing is opened until a read, and the file need not exist.
    pub fn open(path: &Path) -> Reader {
        Reader { path: path.to_path_buf() }
    }

    /// The database's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A read-only connection, or `None` when the file is not there. Only when a writer died mid-commit is the file
    /// first opened for writing, so that SQLite can roll that writer's journal back, which a read-only connection cannot.
    pub(crate) fn connect(&self) -> Result<Option<Connection>, ReadError> {
        if !self.path.exists() {
            return Ok(None);
        }
        let db = self.open_with(OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(classify)?;
        match probe(&db) {
            Err(e) if e.sqlite_error().is_some_and(|e| e.extended_code == ffi::SQLITE_READONLY_ROLLBACK) => {
                // Without `CREATE`: a file removed since the check above is an error, not a new empty database.
                self.open_with(OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|writer| probe(&writer)).map_err(classify)?;
            }
            // Any other failure is the read's to report.
            _ => {}
        }
        Ok(Some(db))
    }

    fn open_with(&self, access: OpenFlags) -> rusqlite::Result<Connection> {
        let db = Connection::open_with_flags(&self.path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        Ok(db)
    }

    /// Runs one read; a missing file or table gives `T::default()`.
    pub(crate) fn read<T: Default>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, ReadError> {
        let Some(db) = self.connect()? else {
            return Ok(T::default());
        };
        match f(&db) {
            Ok(v) => Ok(v),
            Err(e) if missing_table(&e) => Ok(T::default()),
            Err(e) => Err(classify(e)),
        }
    }

    /// The decisions' select list: a database made before a column existed reads it as NULL.
    fn decision_columns(db: &Connection) -> rusqlite::Result<Option<String>> {
        let mut stmt = db.prepare("SELECT name FROM pragma_table_info('decisions')")?;
        let names = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if names.is_empty() {
            return Ok(None);
        }
        let col = |n: &str| {
            if names.iter().any(|x| x == n) { n.to_string() } else { format!("NULL AS {n}") }
        };
        Ok(Some(format!("project_id, identifier, {}, {}, place, owner, {}, {}, at, repo", col("title"), col("state"), col("pr_number"), col("pr_head"))))
    }

    /// `from` is the table, or a query of it; it is read as `d`.
    fn decisions(db: &Connection, from: &str, tail: &str, binds: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<Vec<DecisionRow>> {
        let Some(cols) = Self::decision_columns(db)? else {
            return Ok(Vec::new());
        };
        let mut stmt = db.prepare(&format!("SELECT {cols} FROM {from} d {tail}"))?;
        let rows = stmt.query_map(binds, |r| {
            let place: String = r.get(4)?;
            let owner: String = r.get(5)?;
            Ok(DecisionRow {
                repo: r.get(9)?,
                project_id: r.get(0)?,
                identifier: r.get(1)?,
                title: r.get(2)?,
                state: r.get(3)?,
                place: PlaceName::parse(&place),
                owner: Owner::of_place(&owner, &PlaceName::parse(&place)),
                pr: pr_of(r.get(6)?, r.get(7)?),
                at: r.get(8)?,
            })
        })?;
        rows.collect()
    }

    /// The newest row of each issue across `repos`, whichever of them or of the projects it was recorded under.
    pub fn latest_decisions(&self, repos: &[String]) -> Result<Vec<DecisionRow>, ReadError> {
        // No catalog means no repositories, and possibly a store from before the index.
        if repos.is_empty() {
            return Ok(Vec::new());
        }
        self.read(|db| Self::decisions(db, NEWEST, "ORDER BY d.project_id, d.identifier", &[&repo_list(repos)]))
    }

    /// Every row of one issue in `repos`, oldest first.
    pub fn decision_history(&self, repos: &[String], key: &str) -> Result<Vec<DecisionRow>, ReadError> {
        self.read(|db| {
            let tail = "WHERE d.repo IN (SELECT value FROM json_each(?1)) AND d.identifier = ?2 ORDER BY d.at, d.project_id";
            Self::decisions(db, "decisions", tail, &[&repo_list(repos), &key])
        })
    }

    /// When each of `issues` was done: the first `Closed` decision since it was last anywhere else, in any of `repos`.
    /// One only ever seen `Closed` is left out, as when it was done is not known, and so is one that is not `Closed` now.
    pub fn completed_at(&self, repos: &[String], issues: &[&str]) -> Result<BTreeMap<String, i64>, ReadError> {
        if issues.is_empty() {
            return Ok(BTreeMap::new());
        }
        let repos = repo_list(repos);
        self.read(|db| {
            let mut last_open = db.prepare(LAST_OPEN_SQL)?;
            let mut first_closed = db.prepare(FIRST_CLOSED_SQL)?;
            let mut done = BTreeMap::new();
            for identifier in issues {
                let Some(open) = last_open.query_row(params![repos, identifier], |r| r.get::<_, Option<i64>>(0))? else { continue };
                if let Some(at) = first_closed.query_row(params![repos, identifier, open], |r| r.get::<_, Option<i64>>(0))? {
                    done.insert(identifier.to_string(), at);
                }
            }
            Ok(done)
        })
    }

    /// The monthly figures `kiln-runtime metrics` stored for `repos`, oldest month first. A month two repositories have is
    /// the one computed last; a row that does not read is skipped, as it cannot be told from one a newer build wrote.
    pub fn metrics_months(&self, repos: &[String]) -> Result<Vec<kiln_api::MetricsRow>, ReadError> {
        if repos.is_empty() {
            return Ok(Vec::new());
        }
        self.read(|db| {
            let mut stmt =
                db.prepare("SELECT month, json FROM metrics_months WHERE repo IN (SELECT value FROM json_each(?1)) ORDER BY month, computed_at, repo")?;
            let rows = stmt.query_map([repo_list(repos)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut months: Vec<kiln_api::MetricsRow> = Vec::new();
            for row in rows {
                let (month, json) = row?;
                let Ok(figures) = serde_json::from_str::<kiln_api::MetricsRow>(&json) else { continue };
                match months.last_mut().filter(|last| last.month == month) {
                    Some(last) => *last = figures,
                    None => months.push(figures),
                }
            }
            Ok(months)
        })
    }

    pub fn attempts(&self, repos: &[String], key: &str) -> Result<Vec<AttemptRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT id, repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at \
                 FROM station_attempts WHERE repo IN (SELECT value FROM json_each(?1)) AND issue = ?2 ORDER BY started_at, id",
            )?;
            let rows = stmt.query_map(params![repo_list(repos), key], |r| {
                Ok(AttemptRow {
                    id: r.get(0)?,
                    repo: r.get(1)?,
                    issue: r.get(2)?,
                    station: r.get(3)?,
                    provider: r.get(4)?,
                    model: r.get(5)?,
                    sandbox: r.get(6)?,
                    outcome: r.get(7)?,
                    detail: r.get(8)?,
                    started_at: r.get(9)?,
                    ended_at: r.get(10)?,
                })
            })?;
            rows.collect()
        })
    }

    /// How the issue's attempt that started last ended.
    pub fn latest_outcome(&self, repos: &[String], key: &str) -> Result<Option<String>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT outcome FROM station_attempts WHERE repo IN (SELECT value FROM json_each(?1)) AND issue = ?2 ORDER BY started_at DESC, id DESC LIMIT 1",
            )?;
            let mut rows = stmt.query_map(params![repo_list(repos), key], |r| r.get(0))?;
            rows.next().transpose()
        })
    }

    pub fn last_implementation(&self) -> Result<Option<kiln_api::ImplementationPass>, ReadError> {
        self.read(|db| {
            db.query_row("SELECT ended_at, advanced, handed_back, stopped_on FROM implement_passes ORDER BY ended_at DESC, id DESC LIMIT 1", [], |r| {
                Ok(kiln_api::ImplementationPass { ended_at: r.get(0)?, advanced: r.get(1)?, handed_back: r.get(2)?, stopped_on: r.get(3)? })
            })
            .optional()
        })
    }

    /// Scope history to active issues so a busy neighbour cannot truncate a failure streak.
    pub fn active_attempts(&self, repos: &[String], issues: &[&str]) -> Result<Vec<AttemptRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT id, repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at \
                 FROM station_attempts WHERE repo IN (SELECT value FROM json_each(?1)) AND issue IN (SELECT value FROM json_each(?2)) \
                 ORDER BY ended_at DESC, id DESC",
            )?;
            let rows = stmt.query_map(params![repo_list(repos), serde_json::to_string(issues).unwrap_or_default()], |r| {
                Ok(AttemptRow {
                    id: r.get(0)?,
                    repo: r.get(1)?,
                    issue: r.get(2)?,
                    station: r.get(3)?,
                    provider: r.get(4)?,
                    model: r.get(5)?,
                    sandbox: r.get(6)?,
                    outcome: r.get(7)?,
                    detail: r.get(8)?,
                    started_at: r.get(9)?,
                    ended_at: r.get(10)?,
                })
            })?;
            rows.collect()
        })
    }

    /// The stations running now for `repo`: each note not yet expired at `now`, oldest first. A note whose run already has
    /// its attempt row was left behind by a failed clearing, and is skipped.
    pub fn running_stations(&self, repos: &[String], now: i64) -> Result<Vec<RunRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT issue, station, started_at, repo FROM station_runs r WHERE repo IN (SELECT value FROM json_each(?1)) AND expires_at > ?2 AND NOT EXISTS \
                 (SELECT 1 FROM station_attempts a WHERE a.repo = r.repo AND a.issue = r.issue AND a.station = r.station AND a.started_at = r.started_at) \
                 ORDER BY started_at",
            )?;
            let rows = stmt.query_map(params![repo_list(repos), now], |r| Ok(RunRow { repo: r.get(3)?, issue: r.get(0)?, station: r.get(1)?, started_at: r.get(2)? }))?;
            rows.collect()
        })
    }

    /// The gates running now: each lease not yet expired at `now`, oldest first. A database without the table reads as
    /// none.
    pub fn running_steps(&self, now: i64) -> Result<Vec<StepRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare("SELECT issue, step, started_at, verdict_path FROM steps WHERE expires_at > ?1 ORDER BY started_at")?;
            let rows = stmt.query_map(params![now], |r| Ok(StepRow { issue: r.get(0)?, step: r.get(1)?, started_at: r.get(2)?, verdict_path: r.get(3)? }))?;
            rows.collect()
        })
    }

    /// The feed of one run. A database from before the feeds has none.
    pub fn feed(&self, repo: &str, issue: &str, station: &str, started_at: i64) -> Result<Option<FeedRow>, ReadError> {
        self.read(|db| feed_row(db, repo, issue, station, started_at))
    }

    /// One run with its newest `limit` actions; `None` when there is no feed, note or attempt of it.
    pub fn agent_run(&self, repo: &str, issue: &str, station: &str, started_at: i64, limit: u32) -> Result<Option<AgentRun>, ReadError> {
        self.read(|db| {
            // One transaction, so that a run ending between two of the reads is not seen as neither running nor ended.
            let db = db.unchecked_transaction()?;
            let run = params![repo, issue, station, started_at];
            let feed = or_nothing(feed_row(&db, repo, issue, station, started_at))?;
            let noted_until = or_nothing(
                db.query_row("SELECT expires_at FROM station_runs WHERE repo = ?1 AND issue = ?2 AND station = ?3 AND started_at = ?4", run, |r| r.get(0))
                    .optional(),
            )?;
            let outcome = or_nothing(db.query_row(ATTEMPT_OUTCOME, run, |r| r.get(0)).optional())?;
            if feed.is_none() && noted_until.is_none() && outcome.is_none() {
                return Ok(None);
            }
            let (actions, total_actions) = match feed {
                Some(f) if f.withheld => (Vec::new(), 0),
                _ => or_nothing(newest_actions(&db, repo, issue, station, started_at, limit))?,
            };
            Ok(Some(AgentRun { feed, noted_until, outcome, actions, total_actions }))
        })
    }

    pub fn deploy_actions(&self, repos: &[String], key: &str) -> Result<Vec<DeployRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db
                .prepare("SELECT repo, identifier, merge_sha, action, detail, at FROM deploy_actions WHERE repo IN (SELECT value FROM json_each(?1)) AND identifier = ?2 ORDER BY at, rowid")?;
            let rows = stmt.query_map(params![repo_list(repos), key], |r| {
                Ok(DeployRow { repo: r.get(0)?, identifier: r.get(1)?, merge_sha: r.get(2)?, action: r.get(3)?, detail: r.get(4)?, at: r.get(5)? })
            })?;
            rows.collect()
        })
    }

    /// The newest `limit` intake passes, newest first.
    pub fn intake_passes(&self, limit: usize) -> Result<Vec<IntakePassRow>, ReadError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            let mut stmt =
                db.prepare("SELECT id, started_at, ended_at, taken, planned, handed_back, stopped_on FROM intake_passes ORDER BY id DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(IntakePassRow {
                    id: r.get(0)?,
                    started_at: r.get(1)?,
                    ended_at: r.get(2)?,
                    taken: r.get(3)?,
                    planned: r.get(4)?,
                    handed_back: r.get(5)?,
                    stopped_on: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }

    /// The newest `limit` plan passes, newest first. A database from before the plan loop has no table: none.
    pub fn plan_passes(&self, limit: usize) -> Result<Vec<PlanPassRow>, ReadError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            let mut stmt = db.prepare("SELECT id, started_at, ended_at, planned, handed_back, stopped_on FROM plan_passes ORDER BY id DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(PlanPassRow { id: r.get(0)?, started_at: r.get(1)?, ended_at: r.get(2)?, planned: r.get(3)?, handed_back: r.get(4)?, stopped_on: r.get(5)? })
            })?;
            rows.collect()
        })
    }

    /// The newest `limit` merge passes, newest first.
    pub fn merge_passes(&self, limit: usize) -> Result<Vec<MergePassRow>, ReadError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT id, started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on \
                 FROM merge_passes ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(MergePassRow {
                    id: r.get(0)?,
                    started_at: r.get(1)?,
                    ended_at: r.get(2)?,
                    outcome: r.get(3)?,
                    dispatched: r.get::<_, i64>(4)? != 0,
                    merged: r.get(5)?,
                    records: r.get(6)?,
                    handed_back: r.get(7)?,
                    errors: r.get(8)?,
                    stopped_on: r.get(9)?,
                })
            })?;
            rows.collect()
        })
    }

    /// The merge loop's open stops in `repos`, at most one each, newest first. A stop from before stops named their
    /// repository has `repo` empty and is listed too.
    pub fn open_merge_stops(&self, repos: &[String]) -> Result<Vec<StopRow>, ReadError> {
        // No catalog means no repositories, and possibly a store whose stops have no `repo` column yet.
        if repos.is_empty() {
            return Ok(Vec::new());
        }
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT id, step, reason, integration_pr, head, at, cleared_at, repo FROM merge_stops \
                 WHERE cleared_at IS NULL AND (repo = '' OR repo IN (SELECT value FROM json_each(?1))) ORDER BY id DESC",
            )?;
            let rows = stmt.query_map(params![repo_list(repos)], |r| {
                let pr: Option<i64> = r.get(3)?;
                Ok(StopRow {
                    id: r.get(0)?,
                    step: r.get(1)?,
                    reason: r.get(2)?,
                    integration_pr: pr.and_then(|n| u64::try_from(n).ok()),
                    head: r.get(4)?,
                    at: r.get(5)?,
                    cleared_at: r.get(6)?,
                    repo: r.get(7)?,
                })
            })?;
            rows.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testdb::{self, TempDir};

    fn metrics_row(month: &str, requests: u32) -> kiln_api::MetricsRow {
        kiln_api::MetricsRow {
            month: month.into(),
            requests,
            lead_median_s: 3600,
            lead_p90_s: 7200,
            features: 0,
            feature_lead_median_s: 0,
            human_wait_share: 0.5,
            change_failure_rate: Some(0.25),
            batches: 4,
            failed_batches: 1,
            built_line: 2,
            past_work: 1,
            hand_backs: 1,
            hand_back_reasons: vec![("tests fail".into(), 1)],
            left_out: 2,
            explore: Default::default(),
        }
    }

    fn store_month(db: &Connection, repo: &str, row: &kiln_api::MetricsRow, computed_at: i64) {
        db.execute(
            "INSERT INTO metrics_months (repo, month, json, computed_at) VALUES (?1, ?2, ?3, ?4)",
            params![repo, row.month, serde_json::to_string(row).unwrap(), computed_at],
        )
        .unwrap();
    }

    #[test]
    fn metrics_months_reads_what_the_command_wrote() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        store_month(&db, "o/r", &metrics_row("2026-12", 4), 100);
        store_month(&db, "o/r", &metrics_row("2026-11", 3), 100);
        store_month(&db, "o/other", &metrics_row("2026-10", 9), 100);
        // The same month from two repositories of the list: the newer computation is the one shown.
        store_month(&db, "o/two", &metrics_row("2026-12", 5), 200);
        db.execute("INSERT INTO metrics_months (repo, month, json, computed_at) VALUES ('o/r', '2026-09', 'not json', 1)", []).unwrap();
        let repos = ["o/r".to_string(), "o/two".to_string()];
        let got = Reader::open(&dir.db()).metrics_months(&repos).unwrap();
        assert_eq!(got, [metrics_row("2026-11", 3), metrics_row("2026-12", 5)]);
        assert_eq!(Reader::open(&dir.db()).metrics_months(&[]), Ok(vec![]));
    }

    #[test]
    fn a_missing_table_reads_as_empty() {
        let dir = TempDir::new();
        testdb::old(&dir.db());
        assert_eq!(Reader::open(&dir.db()).metrics_months(&["o/r".to_string()]), Ok(vec![]));
        assert_eq!(Reader::open(&dir.path().join("nothing").join("t.db")).metrics_months(&["o/r".to_string()]), Ok(vec![]));
    }

    #[test]
    fn a_missing_file_reads_as_empty_and_is_not_created() {
        let dir = TempDir::new();
        let path = dir.path().join("nothing").join("t.db");
        let reader = Reader::open(&path);
        assert_eq!(reader.latest_decisions(&["o/r".to_string()]), Ok(vec![]));
        assert_eq!(reader.decision_history(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.attempts(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.deploy_actions(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.active_attempts(&["o/r".to_string()], &["CLM-1"]), Ok(vec![]));
        assert_eq!(reader.intake_passes(5), Ok(vec![]));
        assert_eq!(reader.plan_passes(5), Ok(vec![]));
        assert_eq!(reader.merge_passes(5), Ok(vec![]));
        assert_eq!(reader.open_merge_stops(&["o/r".to_string()]), Ok(vec![]));
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn an_empty_database_with_no_tables_reads_as_empty() {
        let dir = TempDir::new();
        drop(Connection::open(dir.db()).unwrap());
        rusqlite::Connection::open(dir.db()).unwrap().execute_batch("PRAGMA user_version = 1").unwrap();
        let reader = Reader::open(&dir.db());
        assert_eq!(reader.latest_decisions(&["o/r".to_string()]), Ok(vec![]));
        assert_eq!(reader.attempts(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.deploy_actions(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.intake_passes(5), Ok(vec![]));
        assert_eq!(reader.plan_passes(5), Ok(vec![]));
        assert_eq!(reader.merge_passes(5), Ok(vec![]));
        assert_eq!(reader.open_merge_stops(&["o/r".to_string()]), Ok(vec![]));
    }

    #[test]
    fn latest_outcome_is_that_of_the_attempt_started_last_in_these_repos() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        let reader = Reader::open(&dir.db());
        assert_eq!(reader.latest_outcome(&repos(&["o/r"]), "CLM-1"), Ok(None));
        for (repo, outcome, started) in [("o/r", "failed", 10), ("o/r", "limit_reached", 30), ("o/r", "succeeded", 20), ("x/y", "failed", 40)] {
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) \
                 VALUES (?1, 'CLM-1', 'implement', 'p', 'x', ?2, 'd', ?3, ?3)",
                rusqlite::params![repo, outcome, started],
            )
            .unwrap();
        }
        assert_eq!(reader.latest_outcome(&repos(&["o/r"]), "CLM-1"), Ok(Some("limit_reached".to_string())));
        assert_eq!(reader.latest_outcome(&repos(&["o/r", "x/y"]), "CLM-1"), Ok(Some("failed".to_string())), "x/y's started last");
        // Of two that started in the same second, the one recorded later.
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) \
             VALUES ('o/r', 'CLM-1', 'implement', 'p', 'x', 'failed', 'd', 30, 31)",
            [],
        )
        .unwrap();
        assert_eq!(reader.latest_outcome(&repos(&["o/r"]), "CLM-1"), Ok(Some("failed".to_string())));
    }

    #[test]
    fn a_killed_writers_journal_is_rolled_back_and_the_committed_rows_are_read() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        // Enough rows, each long, to fill far more pages than the writer below may cache.
        for n in 0..2000 {
            testdb::decision(&db, "o/r", &format!("CLM-{n:0>500}"), "Plan", "intake", 100);
        }
        // A writer that has spilled into the file but not committed; copying both files now is what a kill leaves.
        db.execute_batch("PRAGMA cache_size = 10; PRAGMA cache_spill = 10; BEGIN IMMEDIATE; UPDATE decisions SET at = 200").unwrap();
        let copy = dir.path().join("copy.db");
        std::fs::copy(dir.db(), &copy).unwrap();
        std::fs::copy(dir.path().join("t.db-journal"), dir.path().join("copy.db-journal")).unwrap();

        // A file that may not be written cannot be rolled back, and is not read as it stands.
        let writable = std::fs::metadata(&copy).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&copy, read_only).unwrap();
        let refused = Reader::open(&copy).latest_decisions(&repos(&["o/r"]));
        assert!(matches!(refused, Err(ReadError::Broken(_))), "{refused:?}");
        std::fs::set_permissions(&copy, writable).unwrap();

        let rows = Reader::open(&copy).latest_decisions(&repos(&["o/r"])).unwrap();
        assert_eq!(rows.len(), 2000);
        assert!(rows.iter().all(|r| r.at == 100), "the uncommitted change is not seen");
    }

    #[test]
    fn latest_decisions_keeps_the_newest_row_per_issue() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        testdb::decision(&db, "o/r", "CLM-1", "InReview", "merge", 300);
        testdb::decision(&db, "o/r", "CLM-1", "Review", "implement", 200);
        testdb::decision(&db, "o/r", "CLM-2", "TriageQueue", "intake", 50);
        db.execute("UPDATE decisions SET pr_number = 9, pr_head = 'abc' WHERE at = 300", []).unwrap();
        let rows = Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].identifier, "CLM-1");
        assert_eq!(rows[0].at, 300);
        assert_eq!(rows[0].place, PlaceName::InReview);
        assert_eq!(rows[0].owner, Owner::Merge);
        assert_eq!(rows[0].title.as_deref(), Some("a title"));
        assert_eq!(rows[0].state.as_deref(), Some("Todo"));
        assert_eq!(rows[0].pr, Some(PrRef { number: 9, head: "abc".into() }));
        assert_eq!(rows[1].identifier, "CLM-2");
        assert_eq!(rows[1].pr, None);
    }

    #[test]
    fn completed_at_is_the_first_closed_time_of_the_latest_closed_run() {
        let dir = TempDir::new();
        let issues = ["CLM-1", "CLM-2", "CLM-3", "CLM-4", "CLM-5"];
        let repos = ["o/r".to_string(), "o/two".to_string()];
        assert_eq!(Reader::open(&dir.db()).completed_at(&repos, &issues), Ok(Default::default()));
        let db = testdb::full(&dir.db());
        for (issue, place, at) in [
            ("CLM-1", "Plan", 10),
            ("CLM-1", "Closed", 20),
            ("CLM-1", "Closed", 30),
            ("CLM-2", "Closed", 10),
            ("CLM-2", "Plan", 20),
            ("CLM-2", "Closed", 40),
            ("CLM-2", "Closed", 50),
            ("CLM-3", "Closed", 10),
            ("CLM-3", "Plan", 20),
        ] {
            testdb::decision(&db, "o/r", issue, place, "—", at);
        }
        // Done before the store first saw it, then read again after an edit: when it was done is not known.
        testdb::decision(&db, "o/r", "CLM-4", "Closed", "—", 60);
        testdb::decision(&db, "o/r", "CLM-4", "Closed", "—", 70);
        // Open in one repository and project, done after it moved to another.
        testdb::decision(&db, "o/r", "CLM-5", "Plan", "—", 80);
        db.execute("INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES ('o/two', 'p2', 'CLM-5', 'Closed', '—', 90)", []).unwrap();
        testdb::decision(&db, "o/other", "CLM-1", "Plan", "—", 25);
        let got = Reader::open(&dir.db()).completed_at(&repos, &issues).unwrap();
        assert_eq!(got.into_iter().collect::<Vec<_>>(), [("CLM-1".to_string(), 20), ("CLM-2".to_string(), 40), ("CLM-5".to_string(), 90)]);
    }

    /// The table grows with every pass and the Overview asks every few seconds: only the asked issue's rows may be read.
    #[test]
    fn completion_times_are_sought_by_issue_and_do_not_scan_the_history() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        for sql in [LAST_OPEN_SQL, FIRST_CLOSED_SQL] {
            let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let binds = vec![rusqlite::types::Value::Null; stmt.parameter_count()];
            let plan: Vec<String> = stmt.query_map(rusqlite::params_from_iter(binds), |r| r.get(3)).unwrap().map(Result::unwrap).collect();
            assert!(
                plan.iter().filter(|step| step.contains("decisions")).all(|step| step.contains("decisions_by_repo_issue (repo=? AND identifier=?")),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn active_attempts_are_newest_first_and_scoped_to_issues_and_repos() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        for (repo, issue, ended) in [("o/r", "CLM-1", 10), ("o/r", "CLM-2", 30), ("o/r", "CLM-1", 20), ("o/other", "CLM-9", 99)] {
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) VALUES (?1, ?2, 's', 'p', 'x', 'succeeded', 'd', 1, ?3)",
                params![repo, issue, ended],
            )
            .unwrap();
        }
        let reader = Reader::open(&dir.db());
        let attempts = reader.active_attempts(&["o/r".to_string()], &["CLM-1", "CLM-9"]).unwrap();
        assert_eq!(attempts.iter().map(|a| a.ended_at).collect::<Vec<_>>(), vec![20, 10]);
    }

    /// A poll holds the writers' lock out while it reads, so the newest actions must come straight off the key's index:
    /// a sort or a window over the whole feed reads every action's text first.
    #[test]
    fn the_newest_actions_are_read_without_going_through_the_whole_feed() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {NEWEST_ACTIONS}")).unwrap();
        let plan: Vec<String> = stmt.query_map(params!["o/r", "CLM-1", "implement", 1, 500], |r| r.get(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert!(plan[0].starts_with("SEARCH station_actions USING INDEX"), "{plan:?}");
    }

    #[test]
    fn history_is_oldest_first() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "InReview", "merge", 300);
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        testdb::decision(&db, "o/r", "CLM-1", "Review", "implement", 200);
        testdb::decision(&db, "o/r", "CLM-2", "Plan", "intake", 150);
        let rows = Reader::open(&dir.db()).decision_history(&["o/r".to_string()], "CLM-1").unwrap();
        assert_eq!(rows.iter().map(|r| r.at).collect::<Vec<_>>(), vec![100, 200, 300]);
    }

    #[test]
    fn rows_of_another_repo_are_not_returned() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        testdb::decision(&db, "o/other", "CLM-1", "Review", "implement", 200);
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) VALUES ('o/other', 'CLM-1', 's', 'p', 'x', 'failed', 'd', 1, 2)",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO deploy_actions (repo, identifier, merge_sha, action, detail, at) VALUES ('o/other', 'CLM-1', 'sha', 'deployed', 'd', 1)", [])
            .unwrap();
        let reader = Reader::open(&dir.db());
        assert_eq!(reader.latest_decisions(&["o/r".to_string()]).unwrap().len(), 1);
        assert_eq!(reader.latest_decisions(&["o/r".to_string()]).unwrap()[0].at, 100);
        assert_eq!(reader.decision_history(&["o/r".to_string()], "CLM-1").unwrap().len(), 1);
        assert_eq!(reader.attempts(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
        assert_eq!(reader.deploy_actions(&["o/r".to_string()], "CLM-1"), Ok(vec![]));
    }

    #[test]
    fn an_old_database_without_the_new_columns_reads_with_none() {
        let dir = TempDir::new();
        let db = testdb::old(&dir.db());
        db.execute("INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES ('o/r', 'p1', 'CLM-1', 'Plan', 'intake', 100)", []).unwrap();
        let rows = Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].title.clone(), rows[0].state.clone(), rows[0].pr.clone()), (None, None, None));
        assert_eq!(rows[0].place, PlaceName::Plan);
    }

    #[test]
    fn a_write_lock_gives_busy_after_the_timeout() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        // An exclusive lock keeps even a reader out in rollback-journal mode.
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let started = std::time::Instant::now();
        let result = Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]);
        assert_eq!(result, Err(ReadError::Busy));
        assert!(started.elapsed() >= Duration::from_millis(1500), "waited {:?}", started.elapsed());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]).unwrap().len(), 1);
    }

    #[test]
    fn a_place_or_owner_this_build_does_not_know_is_kept_not_guessed() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Bogus", "somebody", 100);
        let rows = Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]).unwrap();
        assert_eq!(rows[0].place, PlaceName::Unknown("Bogus".into()));
        assert_eq!(rows[0].owner, Owner::None);
    }

    #[test]
    fn the_reader_cannot_write() {
        let dir = TempDir::new();
        testdb::full(&dir.db());
        let db = Reader::open(&dir.db()).connect().unwrap().unwrap();
        let err = db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 2, 0, 0, 0)", []).unwrap_err();
        assert!(err.to_string().contains("readonly"), "{err}");
    }

    fn repos(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_newest_row_per_identifier_wins_across_repositories_and_projects() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/a", "CLM-1", "Plan", "intake", 100);
        testdb::decision(&db, "o/b", "CLM-1", "InReview", "merge", 200);
        db.execute("UPDATE decisions SET project_id = 'p2' WHERE repo = 'o/b'", []).unwrap();
        let rows = Reader::open(&dir.db()).latest_decisions(&repos(&["o/a", "o/b"])).unwrap();
        assert_eq!(rows.iter().map(|r| (r.repo.as_str(), r.project_id.as_str(), r.at)).collect::<Vec<_>>(), [("o/b", "p2", 200)]);
    }

    #[test]
    fn history_attempts_and_deploys_merge_the_repositories_asked_for_in_time_order() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        for (repo, at) in [("o/b", 200), ("o/a", 100), ("o/other", 150)] {
            testdb::decision(&db, repo, "CLM-1", "Plan", "intake", at);
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) \
                 VALUES (?1, 'CLM-1', 's', 'p', 'm', 'x', 'succeeded', '', ?2, ?2)",
                params![repo, at],
            )
            .unwrap();
            db.execute("INSERT INTO deploy_actions VALUES (?1, 'CLM-1', 'sha', 'Wait', '', ?2)", params![repo, at]).unwrap();
        }
        let reader = Reader::open(&dir.db());
        let both = repos(&["o/a", "o/b"]);
        assert_eq!(reader.decision_history(&both, "CLM-1").unwrap().iter().map(|r| r.at).collect::<Vec<_>>(), [100, 200]);
        assert_eq!(reader.attempts(&both, "CLM-1").unwrap().iter().map(|r| r.started_at).collect::<Vec<_>>(), [100, 200]);
        assert_eq!(reader.deploy_actions(&both, "CLM-1").unwrap().iter().map(|r| r.at).collect::<Vec<_>>(), [100, 200]);
        assert_eq!(reader.active_attempts(&both, &["CLM-1"]).unwrap().iter().map(|r| r.started_at).collect::<Vec<_>>(), [200, 100]);
        assert_eq!(reader.latest_decisions(&[]), Ok(vec![]));
    }

    #[test]
    fn the_newest_rows_are_read_through_the_issue_index_without_reading_the_history() {
        let dir = TempDir::new();
        crate::server::testdb::full(&dir.db());
        let db = rusqlite::Connection::open(dir.db()).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN SELECT * FROM {NEWEST} d");
        let mut stmt = db.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt.query_map(["[\"o/r\"]"], |r| r.get(3)).unwrap().collect::<Result<_, _>>().unwrap();
        let reads: Vec<&String> = plan.iter().filter(|step| step.contains("decisions")).collect();
        assert!(!reads.is_empty() && reads.iter().all(|step| step.starts_with("SEARCH") && step.contains("decisions_by_repo_issue")), "{plan:#?}");
        assert!(plan.iter().all(|step| !step.starts_with("SCAN n")), "{plan:#?}");
        assert!(reads.iter().all(|step| step.contains("(repo=?")), "another repository's history is never walked: {plan:#?}");
    }

    #[test]
    fn a_newer_row_in_a_repository_not_asked_for_hides_nothing() {
        let dir = TempDir::new();
        let db = crate::server::testdb::full(&dir.db());
        crate::server::testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        crate::server::testdb::decision(&db, "o/gone", "CLM-1", "Done", "none", 300);
        crate::server::testdb::decision(&db, "o/gone", "CLM-2", "Plan", "intake", 300);
        let rows = Reader::open(&dir.db()).latest_decisions(&["o/r".to_string()]).unwrap();
        assert_eq!(rows.iter().map(|r| (r.identifier.as_str(), r.at)).collect::<Vec<_>>(), [("CLM-1", 100)]);
    }
}
