//! The only thing Kiln writes: its own decisions and records, in SQLite. Where an issue
//! stands is never read back from here; losing the file changes no placement. Which projects are paused is read
//! back (`pauses`): losing the file loses every change made to that since `kiln.toml` gave it.

pub(crate) mod daemon;
pub(crate) mod feed;
pub(crate) mod loops;
pub(crate) mod metrics;
pub(crate) mod pauses;
pub(crate) mod runs;
pub(crate) mod status;

use std::fmt;
use std::path::Path;

use kiln_core::facts::IssueKey;
use kiln_core::place::{Loop, Place};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::feature::failures::FailedSteps;
use crate::merge::bisect::BisectState;
use crate::shadow::status::loop_name;

mod catalog;
pub use catalog::{CatalogEntry, CatalogProjectEntry};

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
    /// The issue's open PR as `(number, head)`; `None` when it has none open.
    pub pr: Option<(u64, String)>,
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

/// One plan pass, written once when it ends: counts, times and a short fixed-phrase reason, never an issue's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPass {
    pub started_at: i64,
    pub ended_at: i64,
    pub planned: u32,
    pub handed_back: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

/// One product's ideate pass, written once when it ends. Counts, times and a short fixed-phrase reason; never an
/// issue's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdeatePass {
    pub started_at: i64,
    pub ended_at: i64,
    pub product: String,
    /// Issues created in `Proposed`.
    pub proposed: u32,
    /// Proposals Kiln did not write.
    pub dropped: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

/// One batch lineage: the first integration PR's number and what has been spent
/// on it since. Every PR a rebuild opens joins the lineage of the one it replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lineage {
    pub first_pr: u64,
    pub rebuilds: u32,
    pub began_at: i64,
    /// Whether the one infrastructure re-run of this batch has been used.
    pub rerun_used: bool,
    /// When the re-run was noted (CI patience restarts then); `None` when none, or when an older
    /// database noted it without a time.
    pub rerun_at: Option<i64>,
}

/// One stop of the merge loop: while it is open, a pass dispatches nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeStop {
    /// The row's id; ignored by `record_stop`, which assigns it.
    pub id: i64,
    pub step: String,
    /// Already redacted by the caller; cut to 200 characters on storing.
    pub reason: String,
    pub integration_pr: Option<u64>,
    /// The integration PR's head when the stop was written.
    pub head: Option<String>,
    pub at: i64,
    /// `None` while open; ignored by `record_stop`.
    pub cleared_at: Option<i64>,
}

/// One merge pass, written once when it ends. Counts, times and short fixed
/// phrases only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePass {
    pub started_at: i64,
    pub ended_at: i64,
    pub outcome: String,
    pub dispatched: bool,
    pub merged: u32,
    pub records: u32,
    pub handed_back: u32,
    pub errors: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

/// One implement pass, written once when it ends. Counts, times and a short fixed phrase only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementPass {
    pub started_at: i64,
    pub ended_at: i64,
    pub advanced: u32,
    pub handed_back: u32,
    /// Why the pass stopped early, when it did; cut to 200 characters on storing.
    pub stopped_on: Option<String>,
}

/// The lease on one step of one issue (a gate, a capture, a setup command). A lease is live until it is
/// finished or its `expires_at` (seconds since the Unix epoch) passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// The issue's full identifier, `CLM-<n>`.
    pub issue: String,
    pub step: String,
    /// The worktree head the step runs against.
    pub head: String,
    pub pid: u32,
    pub started_at: i64,
    pub expires_at: i64,
    /// Whether the step counts against the limit on heavy steps.
    pub heavy: bool,
    /// Where the step leaves its verdict, when it leaves one.
    pub verdict_path: Option<String>,
}

#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the decision store failed: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

impl StoreError {
    /// An error that did not come from SQLite: a row the daemon cannot read back.
    pub(crate) fn new(message: impl Into<String>) -> StoreError {
        StoreError(message.into())
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> StoreError {
        StoreError(e.to_string())
    }
}

/// One row per integration PR of a repository; every PR of a lineage carries the lineage's counters, kept in step by
/// first_pr.
const MERGE_BATCHES_TABLE: &str = "CREATE TABLE merge_batches (
    repo TEXT NOT NULL DEFAULT '',
    pr INTEGER NOT NULL,
    first_pr INTEGER NOT NULL,
    rebuilds INTEGER NOT NULL,
    began_at INTEGER NOT NULL,
    rerun_used INTEGER NOT NULL,
    rerun_at INTEGER,
    PRIMARY KEY (repo, pr)
)";

pub struct Store {
    pub(crate) db: Connection,
    /// The repository the merge records (lineages and stops) belong to; empty for a store not scoped to one.
    pub(crate) repo: String,
}

/// How long a write waits for a lock another pass holds (rusqlite's own default is 5 s; this is set on purpose).
pub(crate) const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(10_000);

impl Store {
    /// Opens the database, creating it (and its folder) when it is missing.
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| StoreError(format!("{} cannot be created: {e}", parent.display())))?;
        }
        let db = Connection::open(path)?;
        // The intake and deploy passes share this file: wait for the other's write instead of failing at once.
        db.busy_timeout(BUSY_TIMEOUT)?;
        for shared in [kiln_api::store::CATALOG, kiln_api::store::DECISIONS, kiln_api::store::PIPELINE] {
            db.execute_batch(shared)?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS ideate_passes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                product TEXT NOT NULL,
                proposed INTEGER NOT NULL,
                dropped INTEGER NOT NULL,
                stopped_on TEXT
            );
            CREATE TABLE IF NOT EXISTS implement_passes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                advanced INTEGER NOT NULL,
                handed_back INTEGER NOT NULL,
                stopped_on TEXT
            );
            CREATE INDEX IF NOT EXISTS implement_passes_by_end ON implement_passes(ended_at, id);
            -- One port per issue, for life; no two issues share one.
            CREATE TABLE IF NOT EXISTS ports (
                issue TEXT PRIMARY KEY,
                port INTEGER NOT NULL UNIQUE
            );
            -- The steps in a row that failed on a feature item, since the person's move that began its stay (null when none
            -- did), and why the newest one failed: one line, redacted and cut.
            CREATE TABLE IF NOT EXISTS feature_failures (
                item TEXT PRIMARY KEY,
                count INTEGER NOT NULL,
                since INTEGER,
                cause TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS implement_rounds (
                issue TEXT NOT NULL,
                kind TEXT NOT NULL,
                count INTEGER NOT NULL,
                PRIMARY KEY (issue, kind)
            );
            -- A moment the implement pass remembers per issue and kind (when a head was first prepared, which person's
            -- comment already reset the counters, which head's evidence went up).
            CREATE TABLE IF NOT EXISTS implement_marks (
                issue TEXT NOT NULL,
                kind TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (issue, kind)
            )",
        )?;
        // The state of a search for the work item that breaks CI: one open search per repository.
        db.execute_batch("CREATE TABLE IF NOT EXISTS merge_bisects (repo TEXT PRIMARY KEY, state TEXT NOT NULL)")?;
        // The integration pull requests a bisect closed on purpose: the recovery of a lost red report leaves them alone.
        db.execute_batch("CREATE TABLE IF NOT EXISTS merge_bisected (repo TEXT NOT NULL, pr INTEGER NOT NULL, PRIMARY KEY (repo, pr))")?;
        // The integration pull requests merged over a red `main` as the fix of its failed deploy, noted before the merge: the
        // merge commit is filled in once it is known.
        db.execute_batch("CREATE TABLE IF NOT EXISTS merge_over_red (repo TEXT NOT NULL, pr INTEGER NOT NULL, merge_sha TEXT, PRIMARY KEY (repo, pr))")?;
        db.execute_batch(&MERGE_BATCHES_TABLE.replacen("CREATE TABLE", "CREATE TABLE IF NOT EXISTS", 1))?;
        // Additive: a database made before `rerun_at` existed gets the column; one that has it is left alone.
        let has_rerun_at = db.prepare("SELECT 1 FROM pragma_table_info('merge_batches') WHERE name = 'rerun_at'")?.exists([])?;
        if !has_rerun_at {
            db.execute_batch("ALTER TABLE merge_batches ADD COLUMN rerun_at INTEGER")?;
        }
        // A database made before the merge records were kept per repository: its rows get the empty repository, which
        // `scoped` hands to the first repository that asks. `merge_batches` is keyed by (repo, pr) now, which SQLite
        // cannot add to a key in place, so the table is made again and its rows copied.
        let has_repo = db.prepare("SELECT 1 FROM pragma_table_info('merge_batches') WHERE name = 'repo'")?.exists([])?;
        if !has_repo {
            db.execute_batch(&format!(
                "BEGIN;
                 ALTER TABLE merge_batches RENAME TO merge_batches_old;
                 {MERGE_BATCHES_TABLE};
                 INSERT INTO merge_batches (repo, pr, first_pr, rebuilds, began_at, rerun_used, rerun_at)
                     SELECT '', pr, first_pr, rebuilds, began_at, rerun_used, rerun_at FROM merge_batches_old;
                 DROP TABLE merge_batches_old;
                 COMMIT;"
            ))?;
        }
        let has_stop_repo = db.prepare("SELECT 1 FROM pragma_table_info('merge_stops') WHERE name = 'repo'")?.exists([])?;
        if !has_stop_repo {
            db.execute_batch("ALTER TABLE merge_stops ADD COLUMN repo TEXT NOT NULL DEFAULT ''")?;
        }
        // At most one open stop per repository.
        db.execute_batch(
            "DROP INDEX IF EXISTS merge_stops_one_open;
             CREATE UNIQUE INDEX IF NOT EXISTS merge_stops_one_open_per_repo ON merge_stops (repo) WHERE cleared_at IS NULL;",
        )?;
        // Additive: a database made before the decisions kept their title, state and open PR gets those columns.
        for (name, sql_type) in [("title", "TEXT"), ("state", "TEXT"), ("pr_number", "INTEGER"), ("pr_head", "TEXT")] {
            let has = db.prepare("SELECT 1 FROM pragma_table_info('decisions') WHERE name = ?1")?.exists([name])?;
            if !has {
                db.execute_batch(&format!("ALTER TABLE decisions ADD COLUMN {name} {sql_type}"))?;
            }
        }
        crate::store::daemon::create_tables(&db)?;
        crate::store::runs::create_tables(&db)?;
        crate::store::feed::create_tables(&db)?;
        crate::store::metrics::create_tables(&db)?;
        Ok(Store { db, repo: String::new() })
    }

    /// The same store with its merge records (lineages and stops) scoped to `repo`.
    /// Merge records made before they were kept per repository (empty repository) become the first scoped repository's.
    pub fn scoped(mut self, repo: &str) -> Result<Store, StoreError> {
        if !repo.is_empty() {
            let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("UPDATE OR IGNORE merge_batches SET repo = ?1 WHERE repo = ''", params![repo])?;
            tx.execute("UPDATE OR IGNORE merge_stops SET repo = ?1 WHERE repo = ''", params![repo])?;
            tx.commit()?;
        }
        self.repo = repo.to_string();
        Ok(self)
    }

    /// Records one decision. This is the only write the program makes.
    pub fn record(&self, d: &Decision) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR REPLACE INTO decisions (repo, project_id, identifier, place, owner, at, title, state, pr_number, pr_head) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                d.key.repo,
                d.project,
                d.key.identifier,
                format!("{:?}", d.place),
                loop_name(d.owner),
                d.at,
                d.title,
                d.state,
                d.pr.as_ref().map(|(n, _)| pr_to_sql(*n)).transpose()?,
                d.pr.as_ref().map(|(_, h)| h.as_str()),
            ],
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

    /// Notes that a station is running for an issue, until `expires_at` (a run that dies without ending leaves its row, which
    /// readers ignore once it has expired). The workbench reads it to show the task in progress.
    pub fn begin_run(&self, repo: &str, issue: &str, station: &str, started_at: i64, expires_at: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR REPLACE INTO station_runs (repo, issue, station, started_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, issue, station, started_at, expires_at],
        )?;
        Ok(())
    }

    /// Removes the note of a station's run, when it ends.
    pub fn end_run(&self, repo: &str, issue: &str, station: &str) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM station_runs WHERE repo = ?1 AND issue = ?2 AND station = ?3", params![repo, issue, station])?;
        Ok(())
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

    /// Records one plan pass; every pass is a row of its own.
    pub fn record_plan_pass(&self, p: &PlanPass) -> Result<(), StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO plan_passes (started_at, ended_at, planned, handed_back, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![p.started_at, p.ended_at, p.planned, p.handed_back, stopped_on],
        )?;
        Ok(())
    }

    /// The most recent plan pass, if any.
    pub fn last_plan_pass(&self) -> Result<Option<PlanPass>, StoreError> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, planned, handed_back, stopped_on FROM plan_passes ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(PlanPass { started_at: r.get(0)?, ended_at: r.get(1)?, planned: r.get(2)?, handed_back: r.get(3)?, stopped_on: r.get(4)? })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Records one product's ideate pass; every pass is a row of its own.
    pub fn record_ideate_pass(&self, p: &IdeatePass) -> Result<(), StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO ideate_passes (started_at, ended_at, product, proposed, dropped, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![p.started_at, p.ended_at, p.product, p.proposed, p.dropped, stopped_on],
        )?;
        Ok(())
    }

    /// When the latest ideate pass of `product` ended, if any ran.
    pub fn last_ideate_pass_end(&self, product: &str) -> Result<Option<i64>, StoreError> {
        Ok(self.db.query_row("SELECT MAX(ended_at) FROM ideate_passes WHERE product = ?1", [product], |r| r.get(0))?)
    }

    /// The most recent intake pass, if any.
    pub fn last_intake_pass(&self) -> Result<Option<IntakePass>, StoreError> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, taken, planned, handed_back, stopped_on FROM intake_passes ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(IntakePass { started_at: r.get(0)?, ended_at: r.get(1)?, taken: r.get(2)?, planned: r.get(3)?, handed_back: r.get(4)?, stopped_on: r.get(5)? })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The lineage `pr` belongs to (as its first PR or a later rebuild of it), if any.
    pub fn lineage_for(&self, pr: u64) -> Result<Option<Lineage>, StoreError> {
        lineage_of(&self.db, &self.repo, pr)
    }

    /// Starts a lineage at `first_pr`. A PR already in a lineage is left as it is.
    pub fn begin_lineage(&self, first_pr: u64, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR IGNORE INTO merge_batches (repo, pr, first_pr, rebuilds, began_at, rerun_used) VALUES (?3, ?1, ?1, 0, ?2, 0)",
            params![pr_to_sql(first_pr)?, now, self.repo],
        )?;
        Ok(())
    }

    /// Counts one rebuild against `old_pr`'s lineage and joins `new_pr` to it; returns the count now.
    /// Replaying a pair already recorded returns the count without counting again. The store only counts: the cap is the caller's rule. A lineage the store has lost (`old_pr`
    /// unknown) starts again at `old_pr`, as the spec's lost-database case says.
    pub fn note_rebuild(&mut self, old_pr: u64, new_pr: u64, now: i64) -> Result<u32, StoreError> {
        let (old_sql, new_sql) = (pr_to_sql(old_pr)?, pr_to_sql(new_pr)?);
        // Immediate: the read below is followed by writes, and a deferred transaction that lost the race to another
        // writer fails with SQLITE_BUSY_SNAPSHOT, which `busy_timeout` does not retry.
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let repo = self.repo.as_str();
        let lineage = match lineage_of(&tx, repo, old_pr)? {
            // A replay: `new_pr` already joined this lineage, so it is not counted again.
            Some(l) if lineage_of(&tx, repo, new_pr)?.is_some_and(|n| n.first_pr == l.first_pr) => {
                return Ok(l.rebuilds);
            }
            Some(l) => l,
            None => {
                tx.execute(
                    "INSERT INTO merge_batches (repo, pr, first_pr, rebuilds, began_at, rerun_used) VALUES (?3, ?1, ?1, 0, ?2, 0)",
                    params![old_sql, now, repo],
                )?;
                Lineage { first_pr: old_pr, rebuilds: 0, began_at: now, rerun_used: false, rerun_at: None }
            }
        };
        let rebuilds = lineage.rebuilds + 1;
        tx.execute("UPDATE merge_batches SET rebuilds = ?2 WHERE first_pr = ?1 AND repo = ?3", params![pr_to_sql(lineage.first_pr)?, rebuilds, repo])?;
        tx.execute(
            "INSERT OR REPLACE INTO merge_batches (repo, pr, first_pr, rebuilds, began_at, rerun_used, rerun_at) VALUES (?7, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![new_sql, pr_to_sql(lineage.first_pr)?, rebuilds, lineage.began_at, lineage.rerun_used, lineage.rerun_at, repo],
        )?;
        tx.commit()?;
        Ok(rebuilds)
    }

    /// Marks the lineage of `pr` as having used its one re-run, at `now`. False when `pr` is in no lineage (nothing is marked).
    pub fn note_rerun(&self, pr: u64, now: i64) -> Result<bool, StoreError> {
        let n = self.db.execute(
            "UPDATE merge_batches SET rerun_used = 1, rerun_at = ?2 WHERE repo = ?3 AND first_pr = (SELECT first_pr FROM merge_batches WHERE pr = ?1 AND repo = ?3)",
            params![pr_to_sql(pr)?, now, self.repo],
        )?;
        Ok(n > 0)
    }

    /// The open stop, if there is one.
    pub fn open_stop(&self) -> Result<Option<MergeStop>, StoreError> {
        let mut stmt =
            self.db.prepare("SELECT id, step, reason, integration_pr, head, at, cleared_at FROM merge_stops WHERE cleared_at IS NULL AND repo = ?1")?;
        let mut rows = stmt.query_map(params![self.repo], |r| {
            Ok(MergeStop {
                id: r.get(0)?,
                step: r.get(1)?,
                reason: r.get(2)?,
                integration_pr: r.get::<_, Option<i64>>(3)?.map(pr_from_sql).transpose()?,
                head: r.get(4)?,
                at: r.get(5)?,
                cleared_at: r.get(6)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Opens a stop and returns its id. `id` and `cleared_at` of `s` are ignored. It is an error while
    /// another stop is open: a stop halts dispatch, so a second one means a caller skipped `open_stop`.
    pub fn record_stop(&self, s: &MergeStop) -> Result<i64, StoreError> {
        let reason: String = s.reason.chars().take(STOPPED_ON_LIMIT).collect();
        self.db.execute(
            "INSERT INTO merge_stops (step, reason, integration_pr, head, at, cleared_at, repo) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![s.step, reason, s.integration_pr.map(pr_to_sql).transpose()?, s.head, s.at, self.repo],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Closes the open stop at `now`; false when none was open.
    /// The tests' stand-in for the person who closes a stop in the database (docs/guide/loops/merge.md, "Clearing a stop").
    #[cfg(test)]
    pub fn clear_stop(&self, now: i64) -> Result<bool, StoreError> {
        let n = self.db.execute("UPDATE merge_stops SET cleared_at = ?1 WHERE cleared_at IS NULL AND repo = ?2", params![now, self.repo])?;
        Ok(n > 0)
    }

    /// The open search for the work item that breaks CI, if there is one. A row that cannot be read back is an error:
    /// the caller treats it as no search (and clears it).
    pub fn bisect_state(&self) -> Result<Option<BisectState>, StoreError> {
        let mut stmt = self.db.prepare("SELECT state FROM merge_bisects WHERE repo = ?1")?;
        let mut rows = stmt.query_map(params![self.repo], |r| r.get::<_, String>(0))?;
        match rows.next().transpose()? {
            None => Ok(None),
            Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| StoreError::new(format!("the saved bisect cannot be read: {e}"))),
        }
    }

    /// Saves the search, replacing the repository's earlier one.
    pub fn save_bisect(&self, s: &BisectState) -> Result<(), StoreError> {
        let text = serde_json::to_string(s).map_err(|e| StoreError::new(e.to_string()))?;
        self.db.execute("INSERT OR REPLACE INTO merge_bisects (repo, state) VALUES (?1, ?2)", params![self.repo, text])?;
        Ok(())
    }

    /// Notes that a search closed the integration PR `pr` on purpose, so that its work items were not all handed back.
    pub fn note_bisected(&self, pr: u64) -> Result<(), StoreError> {
        self.db.execute("INSERT OR IGNORE INTO merge_bisected (repo, pr) VALUES (?1, ?2)", params![self.repo, pr_to_sql(pr)?])?;
        Ok(())
    }

    /// Whether a search closed the integration PR `pr` on purpose.
    pub fn was_bisected(&self, pr: u64) -> Result<bool, StoreError> {
        Ok(self.db.prepare("SELECT 1 FROM merge_bisected WHERE repo = ?1 AND pr = ?2")?.exists(params![self.repo, pr_to_sql(pr)?])?)
    }

    /// Notes that the integration PR `pr` is about to be merged over a red `main`. One noted before is left as it is.
    pub fn note_over_red(&self, pr: u64) -> Result<(), StoreError> {
        self.db.execute("INSERT OR IGNORE INTO merge_over_red (repo, pr) VALUES (?1, ?2)", params![self.repo, pr_to_sql(pr)?])?;
        Ok(())
    }

    /// The merge commit of the noted `pr`; nothing when it was not noted.
    pub fn note_over_red_merged(&self, pr: u64, merge_sha: &str) -> Result<(), StoreError> {
        self.db.execute("UPDATE merge_over_red SET merge_sha = ?3 WHERE repo = ?1 AND pr = ?2", params![self.repo, pr_to_sql(pr)?, merge_sha])?;
        Ok(())
    }

    /// Takes back the note of a `pr` that was not merged over the red `main` after all. One with a merge commit stays.
    pub fn forget_over_red(&self, pr: u64) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM merge_over_red WHERE repo = ?1 AND pr = ?2 AND merge_sha IS NULL", params![self.repo, pr_to_sql(pr)?])?;
        Ok(())
    }

    /// Every integration PR noted, with its merge commit where that is known.
    pub fn over_red(&self) -> Result<Vec<(u64, Option<String>)>, StoreError> {
        let mut stmt = self.db.prepare("SELECT pr, merge_sha FROM merge_over_red WHERE repo = ?1 ORDER BY pr")?;
        let rows = stmt.query_map(params![self.repo], |r| Ok((r.get::<_, i64>(0)?.unsigned_abs(), r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Ends the search; nothing when there is none.
    pub fn clear_bisect(&self) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM merge_bisects WHERE repo = ?1", params![self.repo])?;
        Ok(())
    }

    /// Records one merge pass; every pass is a row of its own. Returns the row's id.
    pub fn record_merge_pass(&self, p: &MergePass) -> Result<i64, StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![p.started_at, p.ended_at, p.outcome, p.dispatched, p.merged, p.records, p.handed_back, p.errors, stopped_on],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// The most recent merge pass, if any.
    pub fn last_merge_pass(&self) -> Result<Option<MergePass>, StoreError> {
        let mut stmt = self.db.prepare(
            "SELECT started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on FROM merge_passes ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([], |r| {
            Ok(MergePass {
                started_at: r.get(0)?,
                ended_at: r.get(1)?,
                outcome: r.get(2)?,
                dispatched: r.get(3)?,
                merged: r.get(4)?,
                records: r.get(5)?,
                handed_back: r.get(6)?,
                errors: r.get(7)?,
                stopped_on: r.get(8)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The stored ideate passes, oldest first.
    #[cfg(test)]
    pub fn ideate_passes(&self) -> Vec<IdeatePass> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, product, proposed, dropped, stopped_on FROM ideate_passes ORDER BY id").unwrap();
        stmt.query_map([], |r| {
            Ok(IdeatePass { started_at: r.get(0)?, ended_at: r.get(1)?, product: r.get(2)?, proposed: r.get(3)?, dropped: r.get(4)?, stopped_on: r.get(5)? })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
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

    /// Each stored row's `(identifier, title, state, open PR)`, oldest first.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub fn decision_details(&self) -> Vec<(String, Option<String>, Option<String>, Option<(u64, String)>)> {
        let mut stmt = self.db.prepare("SELECT identifier, title, state, pr_number, pr_head FROM decisions ORDER BY at, identifier").unwrap();
        stmt.query_map([], |r| {
            let number: Option<i64> = r.get(3)?;
            let head: Option<String> = r.get(4)?;
            let pr = match (number, head) {
                (Some(n), Some(h)) => Some((pr_from_sql(n)?, h)),
                _ => None,
            };
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, pr))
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

/// A PR number as SQLite stores it (rusqlite has no `u64`).
// The implement loop's tables; the implement pass is their caller.
impl Store {
    /// Records one implement pass; every pass is a row of its own. Returns the row's id.
    pub fn record_implement_pass(&self, p: &ImplementPass) -> Result<i64, StoreError> {
        let stopped_on = p.stopped_on.as_ref().map(|s| s.chars().take(STOPPED_ON_LIMIT).collect::<String>());
        self.db.execute(
            "INSERT INTO implement_passes (started_at, ended_at, advanced, handed_back, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![p.started_at, p.ended_at, p.advanced, p.handed_back, stopped_on],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// The most recent implement pass, if any.
    pub fn last_implement_pass(&self) -> Result<Option<ImplementPass>, StoreError> {
        let mut stmt = self.db.prepare("SELECT started_at, ended_at, advanced, handed_back, stopped_on FROM implement_passes ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(ImplementPass { started_at: r.get(0)?, ended_at: r.get(1)?, advanced: r.get(2)?, handed_back: r.get(3)?, stopped_on: r.get(4)? })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The port the issue's workspace serves on: `base` plus the issue's number, or the next port after it that
    /// `taken` does not report in use and no other issue holds. Once allocated it is kept for the issue's life: a
    /// second call returns it without asking `taken`. `taken` answers `Err` when it cannot tell (the error aborts the
    /// transaction: no port is recorded). Errors when the issue has no number or the ports run past 65535.
    pub fn port_for(&mut self, issue: &str, base: u16, taken: &dyn Fn(u16) -> Result<bool, String>) -> Result<u16, StoreError> {
        // Immediate: the lookup is followed by a write, and two passes must not both pick the same free port.
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kept: Option<i64> = tx.query_row("SELECT port FROM ports WHERE issue = ?1", params![issue], |r| r.get(0)).optional()?;
        if let Some(port) = kept {
            return u16::try_from(port).map_err(|_| StoreError(format!("the stored port {port} for {issue} is out of range")));
        }
        let number = issue
            .rsplit('-')
            .next()
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or_else(|| StoreError(format!("{issue} has no issue number to derive a port from")))?;
        let out_of_range = || StoreError(format!("no free port for {issue} between {base}+{number} and 65535"));
        let mut port = u16::try_from(u32::from(base) + number).map_err(|_| out_of_range())?;
        loop {
            let held = tx.prepare("SELECT 1 FROM ports WHERE port = ?1")?.exists(params![port])?;
            if !held && !taken(port).map_err(StoreError)? {
                break;
            }
            port = port.checked_add(1).ok_or_else(out_of_range)?;
        }
        tx.execute("INSERT INTO ports (issue, port) VALUES (?1, ?2)", params![issue, port])?;
        tx.commit()?;
        Ok(port)
    }

    /// Records the lease on a step as it begins, replacing an earlier lease of the same issue and step.
    pub fn begin_step(&self, s: &Step) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR REPLACE INTO steps (issue, step, head, pid, started_at, expires_at, heavy, verdict_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![s.issue, s.step, s.head, s.pid, s.started_at, s.expires_at, s.heavy, s.verdict_path],
        )?;
        Ok(())
    }

    /// Releases the lease; false when there was none (finished already, or swept as expired).
    pub fn finish_step(&self, issue: &str, step: &str) -> Result<bool, StoreError> {
        Ok(self.db.execute("DELETE FROM steps WHERE issue = ?1 AND step = ?2", params![issue, step])? > 0)
    }

    /// The lease on the issue's step, expired or not.
    pub fn step(&self, issue: &str, step: &str) -> Result<Option<Step>, StoreError> {
        let mut stmt =
            self.db.prepare("SELECT issue, step, head, pid, started_at, expires_at, heavy, verdict_path FROM steps WHERE issue = ?1 AND step = ?2")?;
        let mut rows = stmt.query_map(params![issue, step], step_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// How many heavy steps hold a live lease at `now`; a lease expires at its `expires_at`.
    pub fn running_heavy(&self, now: i64) -> Result<u32, StoreError> {
        Ok(self.db.query_row("SELECT COUNT(*) FROM steps WHERE heavy = 1 AND expires_at > ?1", params![now], |r| r.get(0))?)
    }

    /// The leases that have expired at `now`, oldest start first, and leaves them where they are: the caller stops what each
    /// one started and only then releases it (`finish_step`): deleting first would lose the pid of a process that may still run.
    pub fn expired_steps(&self, now: i64) -> Result<Vec<Step>, StoreError> {
        let mut stmt = self.db.prepare(
            "SELECT issue, step, head, pid, started_at, expires_at, heavy, verdict_path FROM steps WHERE expires_at <= ?1 ORDER BY started_at, issue, step",
        )?;
        Ok(stmt.query_map(params![now], step_from_row)?.collect::<Result<Vec<_>, _>>()?)
    }

    /// Counts one more round of `kind` for the issue; returns the count now.
    pub fn bump_round(&self, issue: &str, kind: &str) -> Result<u32, StoreError> {
        Ok(self.db.query_row(
            "INSERT INTO implement_rounds (issue, kind, count) VALUES (?1, ?2, 1) ON CONFLICT (issue, kind) DO UPDATE SET count = count + 1 RETURNING count",
            params![issue, kind],
            |r| r.get(0),
        )?)
    }

    /// The rounds of `kind` counted for the issue; 0 when none.
    pub fn round(&self, issue: &str, kind: &str) -> Result<u32, StoreError> {
        let count: Option<u32> =
            self.db.query_row("SELECT count FROM implement_rounds WHERE issue = ?1 AND kind = ?2", params![issue, kind], |r| r.get(0)).optional()?;
        Ok(count.unwrap_or(0))
    }

    /// The moment (seconds, or any whole number the caller chose) remembered for the issue's `kind`.
    pub fn mark(&self, issue: &str, kind: &str) -> Result<Option<i64>, StoreError> {
        Ok(self.db.query_row("SELECT at FROM implement_marks WHERE issue = ?1 AND kind = ?2", params![issue, kind], |r| r.get(0)).optional()?)
    }

    /// Whether the issue has a mark whose kind starts with `prefix` (for any head).
    pub fn has_mark_with_prefix(&self, issue: &str, prefix: &str) -> Result<bool, StoreError> {
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM implement_marks WHERE issue = ?1 AND substr(kind, 1, length(?2)) = ?2)",
            params![issue, prefix],
            |r| r.get(0),
        )?)
    }

    /// Remembers `at` for the issue's `kind`, replacing what was there.
    pub fn set_mark(&self, issue: &str, kind: &str, at: i64) -> Result<(), StoreError> {
        self.db.execute("INSERT OR REPLACE INTO implement_marks (issue, kind, at) VALUES (?1, ?2, ?3)", params![issue, kind, at])?;
        Ok(())
    }

    /// Remembers `at` unless a moment is already kept for the issue's `kind`; answers the one now kept.
    pub fn mark_once(&self, issue: &str, kind: &str, at: i64) -> Result<i64, StoreError> {
        Ok(self.db.query_row(
            "INSERT INTO implement_marks (issue, kind, at) VALUES (?1, ?2, ?3) ON CONFLICT (issue, kind) DO UPDATE SET at = at RETURNING at",
            params![issue, kind, at],
            |r| r.get(0),
        )?)
    }

    /// Sets the issue's count of `kind` back to 0.
    pub fn reset_round(&self, issue: &str, kind: &str) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM implement_rounds WHERE issue = ?1 AND kind = ?2", params![issue, kind])?;
        Ok(())
    }

    /// The failed steps in a row of the feature item, if any.
    pub fn feature_failures(&self, item: &str) -> Result<Option<FailedSteps>, StoreError> {
        let row = |r: &rusqlite::Row<'_>| Ok(FailedSteps { count: r.get(0)?, since: r.get(1)?, cause: r.get(2)? });
        Ok(self.db.query_row("SELECT count, since, cause FROM feature_failures WHERE item = ?1", params![item], row).optional()?)
    }

    pub fn set_feature_failures(&self, item: &str, failed: &FailedSteps) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT OR REPLACE INTO feature_failures (item, count, since, cause) VALUES (?1, ?2, ?3, ?4)",
            params![item, failed.count, failed.since, failed.cause],
        )?;
        Ok(())
    }

    pub fn clear_feature_failures(&self, item: &str) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM feature_failures WHERE item = ?1", params![item])?;
        Ok(())
    }
}

fn step_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Step> {
    Ok(Step {
        issue: r.get(0)?,
        step: r.get(1)?,
        head: r.get(2)?,
        pid: r.get(3)?,
        started_at: r.get(4)?,
        expires_at: r.get(5)?,
        heavy: r.get(6)?,
        verdict_path: r.get(7)?,
    })
}

fn pr_to_sql(pr: u64) -> Result<i64, StoreError> {
    i64::try_from(pr).map_err(|_| StoreError(format!("PR number {pr} is out of range")))
}

/// A stored PR number back to what the code uses.
fn pr_from_sql(n: i64) -> rusqlite::Result<u64> {
    u64::try_from(n).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Integer, Box::new(e)))
}

/// The lineage `pr` is in, read on a connection or inside a transaction.
fn lineage_of(db: &Connection, repo: &str, pr: u64) -> Result<Option<Lineage>, StoreError> {
    let mut stmt = db.prepare("SELECT first_pr, rebuilds, began_at, rerun_used, rerun_at FROM merge_batches WHERE pr = ?1 AND repo = ?2")?;
    let mut rows = stmt.query_map(params![pr_to_sql(pr)?, repo], |r| {
        Ok(Lineage { first_pr: pr_from_sql(r.get(0)?)?, rebuilds: r.get(1)?, began_at: r.get(2)?, rerun_used: r.get(3)?, rerun_at: r.get(4)? })
    })?;
    Ok(rows.next().transpose()?)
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
            pr: None,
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
    fn a_running_station_is_noted_once_and_cleared_when_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let count = |store: &Store| -> i64 { store.db.query_row("SELECT COUNT(*) FROM station_runs", [], |r| r.get(0)).unwrap() };
        store.begin_run("o/r", "CLM-1", "testwriter", 10, 400).unwrap();
        store.begin_run("o/r", "CLM-1", "testwriter", 20, 500).unwrap();
        assert_eq!(count(&store), 1, "a second note of the same run replaces the first");
        store.begin_run("o/r", "CLM-2", "implement", 20, 500).unwrap();
        store.end_run("o/r", "CLM-1", "testwriter").unwrap();
        assert_eq!(count(&store), 1);
        store.end_run("o/r", "CLM-1", "testwriter").unwrap();
        assert_eq!(count(&store), 1, "ending a run that is not noted is no error");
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
            sandbox: "kiln-triage-clm-7-0123abcd".into(),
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
    fn a_plan_pass_row_is_stored_apart_from_intake_and_the_newest_is_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.last_plan_pass().unwrap(), None);
        let first = PlanPass { started_at: 10, ended_at: 20, planned: 2, handed_back: 1, stopped_on: None };
        store.record_plan_pass(&first).unwrap();
        let second = PlanPass { planned: 4, stopped_on: Some("é".repeat(500)), ..first.clone() };
        store.record_plan_pass(&second).unwrap();
        assert_eq!(store.last_plan_pass().unwrap(), Some(PlanPass { stopped_on: Some("é".repeat(200)), ..second }));
        assert_eq!(store.last_intake_pass().unwrap(), None, "a plan pass is not an intake pass");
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

    fn ideate_pass() -> IdeatePass {
        IdeatePass { started_at: 10, ended_at: 20, product: "Cityloom".into(), proposed: 3, dropped: 1, stopped_on: Some("limit reached".into()) }
    }

    #[test]
    fn an_ideate_pass_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.last_ideate_pass_end(&ideate_pass().product).unwrap(), None);
        let none = IdeatePass { stopped_on: None, ended_at: 30, ..ideate_pass() };
        store.record_ideate_pass(&ideate_pass()).unwrap();
        store.record_ideate_pass(&none).unwrap();
        assert_eq!(store.ideate_passes(), vec![ideate_pass(), none]);
        assert_eq!(store.last_ideate_pass_end(&ideate_pass().product).unwrap(), Some(30));
    }

    #[test]
    fn the_last_ideate_pass_end_is_the_latest_end_not_the_last_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_ideate_pass(&IdeatePass { ended_at: 50, ..ideate_pass() }).unwrap();
        store.record_ideate_pass(&IdeatePass { ended_at: 40, ..ideate_pass() }).unwrap();
        assert_eq!(store.last_ideate_pass_end(&ideate_pass().product).unwrap(), Some(50));
    }

    #[test]
    fn the_last_ideate_pass_end_is_that_of_the_named_product() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_ideate_pass(&IdeatePass { product: "a".into(), ended_at: 40, ..ideate_pass() }).unwrap();
        store.record_ideate_pass(&IdeatePass { product: "b".into(), ended_at: 50, ..ideate_pass() }).unwrap();
        assert_eq!(store.last_ideate_pass_end("a").unwrap(), Some(40));
        assert_eq!(store.last_ideate_pass_end("b").unwrap(), Some(50));
        assert_eq!(store.last_ideate_pass_end("c").unwrap(), None);
    }

    #[test]
    fn an_ideate_stopped_on_is_cut_to_200_characters() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_ideate_pass(&IdeatePass { stopped_on: Some("é".repeat(500)), ..ideate_pass() }).unwrap();
        assert_eq!(store.ideate_passes()[0].stopped_on, Some("é".repeat(200)));
    }

    #[test]
    fn an_existing_database_gains_the_ideate_table() {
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
        store.record_ideate_pass(&ideate_pass()).unwrap();
        assert_eq!(store.ideate_passes(), vec![ideate_pass()]);
        assert_eq!(store.deploy_actions().len(), 1);
    }

    fn stop(at: i64) -> MergeStop {
        MergeStop { id: 0, step: "5.1".into(), reason: "just db failed".into(), integration_pr: Some(42), head: Some("abc".into()), at, cleared_at: None }
    }

    fn merge_pass() -> MergePass {
        MergePass {
            started_at: 10,
            ended_at: 20,
            outcome: "merged".into(),
            dispatched: true,
            merged: 2,
            records: 2,
            handed_back: 0,
            errors: 0,
            stopped_on: Some("ci".into()),
        }
    }

    #[test]
    fn an_older_database_without_the_rerun_time_opens_and_keeps_its_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE merge_batches (pr INTEGER PRIMARY KEY, first_pr INTEGER NOT NULL, rebuilds INTEGER NOT NULL, began_at INTEGER NOT NULL, rerun_used INTEGER NOT NULL);
                 INSERT INTO merge_batches VALUES (10, 10, 0, 100, 1), (20, 20, 0, 100, 0);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 0, began_at: 100, rerun_used: true, rerun_at: None }));
        assert!(store.note_rerun(20, 555).unwrap());
        assert_eq!(store.lineage_for(20).unwrap().unwrap().rerun_at, Some(555));
        // Opened again, with the column there already.
        let again = Store::open(&path).unwrap();
        assert_eq!(again.lineage_for(20).unwrap().unwrap().rerun_at, Some(555));
    }

    #[test]
    fn an_old_decisions_table_gains_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE decisions (repo TEXT NOT NULL, project_id TEXT NOT NULL, identifier TEXT NOT NULL, place TEXT NOT NULL, owner TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (repo, project_id, identifier, at));
                 INSERT INTO decisions VALUES ('o/r', 'p1', 'CLM-1', 'Plan', 'intake', 100);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.decision_details(), vec![("CLM-1".to_string(), None, None, None)]);
        let again = Store::open(&path).unwrap();
        assert_eq!(again.decision_details(), vec![("CLM-1".to_string(), None, None, None)]);
    }

    #[test]
    fn a_decision_keeps_its_title_state_and_pr() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let mut d = decision(1, 100);
        d.title = "Sample".into();
        d.state = "In Review".into();
        d.pr = Some((1001, "4be19c2".into()));
        store.record(&d).unwrap();
        assert_eq!(
            store.decision_details(),
            vec![("CLM-1".to_string(), Some("Sample".to_string()), Some("In Review".to_string()), Some((1001, "4be19c2".to_string())))]
        );
    }

    #[test]
    fn a_rebuild_extends_the_lineage_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), None);
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.lineage_for(10).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 0, began_at: 100, rerun_used: false, rerun_at: None }));
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 12, 300).unwrap(), 2);
        // Every PR of the lineage reads the same lineage, which keeps its first PR and start.
        let want = Lineage { first_pr: 10, rebuilds: 2, began_at: 100, rerun_used: false, rerun_at: None };
        for pr in [10, 11, 12] {
            assert_eq!(store.lineage_for(pr).unwrap(), Some(want.clone()), "PR {pr}");
        }
        // A re-run noted on the newest PR is the lineage's.
        assert!(store.note_rerun(12, 400).unwrap());
        assert_eq!(store.lineage_for(10).unwrap().unwrap().rerun_at, Some(400));
        assert!(store.lineage_for(10).unwrap().unwrap().rerun_used);
        assert_eq!(store.lineage_for(99).unwrap(), None);
        assert!(!store.note_rerun(99, 400).unwrap());
    }

    #[test]
    fn beginning_a_known_lineage_again_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        store.note_rebuild(10, 11, 200).unwrap();
        store.begin_lineage(10, 900).unwrap();
        store.begin_lineage(11, 900).unwrap();
        assert_eq!(store.lineage_for(11).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 1, began_at: 100, rerun_used: false, rerun_at: None }));
    }

    #[test]
    fn a_rebuild_of_a_lost_lineage_starts_one_at_the_old_pr() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.lineage_for(11).unwrap(), Some(Lineage { first_pr: 10, rebuilds: 1, began_at: 200, rerun_used: false, rerun_at: None }));
    }

    #[test]
    fn the_fourth_rebuild_is_reported_by_the_count_not_refused_by_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        let counts: Vec<u32> = (0..4).map(|i| store.note_rebuild(10 + i, 11 + i, 200 + i as i64).unwrap()).collect();
        assert_eq!(counts, vec![1, 2, 3, 4]);
        assert_eq!(store.lineage_for(14).unwrap().unwrap().rebuilds, 4);
    }

    fn scoped_store(path: &Path, repo: &str) -> Store {
        Store::open(path).unwrap().scoped(repo).unwrap()
    }

    /// docs/guide/loops/merge.md, "Clearing a stop": the statement a person runs. The daemon has no command for it.
    #[test]
    fn the_documented_statement_closes_one_repositorys_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let a = scoped_store(&path, "o/a");
        let b = scoped_store(&path, "o/b");
        a.record_stop(&stop(100)).unwrap();
        b.record_stop(&stop(100)).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("UPDATE merge_stops SET cleared_at = unixepoch() WHERE cleared_at IS NULL AND repo = 'o/a';")
            .unwrap();
        assert!(a.open_stop().unwrap().is_none());
        assert!(b.open_stop().unwrap().is_some());
    }

    #[test]
    fn two_repositories_with_the_same_pr_number_do_not_share_counters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut a = scoped_store(&path, "o/a");
        let mut b = scoped_store(&path, "o/b");
        a.begin_lineage(50, 100).unwrap();
        assert_eq!(a.note_rebuild(50, 51, 110).unwrap(), 1);
        assert!(a.note_rerun(50, 120).unwrap());
        assert_eq!(b.lineage_for(50).unwrap(), None);
        assert!(!b.note_rerun(50, 130).unwrap(), "B has no lineage of #50 to mark");
        b.begin_lineage(50, 200).unwrap();
        assert_eq!(b.lineage_for(50).unwrap(), Some(Lineage { first_pr: 50, rebuilds: 0, began_at: 200, rerun_used: false, rerun_at: None }));
        assert_eq!(b.note_rebuild(50, 52, 210).unwrap(), 1, "B counts from zero");
        let a_now = a.lineage_for(50).unwrap().unwrap();
        assert_eq!((a_now.rebuilds, a_now.rerun_used, a_now.began_at), (1, true, 100));
        assert_eq!(a.lineage_for(52).unwrap(), None);
    }

    #[test]
    fn a_stop_in_one_repository_leaves_the_other_free_and_clear_is_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let a = scoped_store(&path, "o/a");
        let b = scoped_store(&path, "o/b");
        a.record_stop(&stop(100)).unwrap();
        assert_eq!(b.open_stop().unwrap(), None);
        b.record_stop(&stop(110)).unwrap();
        assert!(a.record_stop(&stop(120)).is_err(), "still one open stop per repository");
        assert!(b.clear_stop(200).unwrap());
        assert!(a.open_stop().unwrap().is_some(), "clearing B leaves A's stop open");
        assert_eq!(b.open_stop().unwrap(), None);
        assert!(!b.clear_stop(210).unwrap());
        assert!(a.clear_stop(220).unwrap());
    }

    #[test]
    fn a_database_from_before_the_repository_column_serves_the_configured_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE merge_batches (pr INTEGER PRIMARY KEY, first_pr INTEGER NOT NULL, rebuilds INTEGER NOT NULL, began_at INTEGER NOT NULL, rerun_used INTEGER NOT NULL, rerun_at INTEGER);
                 INSERT INTO merge_batches VALUES (10, 10, 2, 100, 1, 150);
                 CREATE TABLE merge_stops (id INTEGER PRIMARY KEY AUTOINCREMENT, step TEXT NOT NULL, reason TEXT NOT NULL, integration_pr INTEGER, head TEXT, at INTEGER NOT NULL, cleared_at INTEGER);
                 CREATE UNIQUE INDEX merge_stops_one_open ON merge_stops ((1)) WHERE cleared_at IS NULL;
                 INSERT INTO merge_stops (step, reason, at) VALUES ('old step', 'old reason', 90);",
            )
            .unwrap();
        }
        let mut a = scoped_store(&path, "o/a");
        assert_eq!(a.lineage_for(10).unwrap().unwrap().rebuilds, 2);
        assert_eq!(a.open_stop().unwrap().unwrap().step, "old step");
        assert_eq!(a.note_rebuild(10, 11, 300).unwrap(), 3, "the old counters carry on");
        assert!(a.clear_stop(400).unwrap());
        a.record_stop(&stop(500)).unwrap();
        let b = scoped_store(&path, "o/b");
        assert_eq!(b.lineage_for(10).unwrap(), None);
        assert_eq!(b.open_stop().unwrap(), None);
        let n: i64 = a.db.query_row("SELECT COUNT(*) FROM merge_stops WHERE repo = 'o/a'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "writes store the configured repository");
    }

    #[test]
    fn a_stop_row_stays_open_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.open_stop().unwrap(), None);
        let id = store.record_stop(&stop(100)).unwrap();
        let open = store.open_stop().unwrap().unwrap();
        assert_eq!(open, MergeStop { id, ..stop(100) });
        // Reading does not close it, and a second stop cannot open beside it.
        assert_eq!(store.open_stop().unwrap().unwrap().id, id);
        assert!(store.record_stop(&stop(150)).is_err());
        assert!(store.clear_stop(200).unwrap());
        assert_eq!(store.open_stop().unwrap(), None);
        // After clearing, a new stop may open.
        let next = store.record_stop(&stop(300)).unwrap();
        assert!(next > id);
        assert_eq!(store.open_stop().unwrap().unwrap().id, next);
    }

    #[test]
    fn clearing_with_no_open_stop_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert!(!store.clear_stop(1).unwrap());
        store.record_stop(&stop(100)).unwrap();
        assert!(store.clear_stop(2).unwrap());
        assert!(!store.clear_stop(3).unwrap());
    }

    #[test]
    fn a_merge_pass_is_stored_and_the_last_is_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.last_merge_pass().unwrap(), None);
        store.record_merge_pass(&merge_pass()).unwrap();
        let second = MergePass { merged: 0, dispatched: false, stopped_on: None, ..merge_pass() };
        store.record_merge_pass(&second).unwrap();
        assert_eq!(store.last_merge_pass().unwrap(), Some(second));
    }

    #[test]
    fn an_older_database_gets_the_new_tables_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // The schema before the merge tables: everything up to intake_passes.
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE intake_passes (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, taken INTEGER NOT NULL, planned INTEGER NOT NULL, handed_back INTEGER NOT NULL, stopped_on TEXT);
                 INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 2, 3, 2, 1)",
            )
            .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        store.record_stop(&stop(100)).unwrap();
        store.record_merge_pass(&merge_pass()).unwrap();
        assert!(store.open_stop().unwrap().is_some());
        assert_eq!(store.last_merge_pass().unwrap(), Some(merge_pass()));
        assert_eq!(store.intake_passes().len(), 1);
        // Opening again changes nothing.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lineage_for(11).unwrap().unwrap().rebuilds, 1);
    }

    #[test]
    fn a_bisect_is_saved_per_repository_replaced_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (a, b) = (Store::open(&path).unwrap().scoped("o/a").unwrap(), Store::open(&path).unwrap().scoped("o/b").unwrap());
        assert_eq!(a.bisect_state().unwrap(), None);
        let s = BisectState { origin_pr: 5, runs_spent: 1, pending: vec![vec![1, 2]], culprits: vec![] };
        a.save_bisect(&s).unwrap();
        assert_eq!(a.bisect_state().unwrap(), Some(s.clone()));
        assert_eq!(b.bisect_state().unwrap(), None, "another repository has its own");
        let s2 = BisectState { runs_spent: 2, ..s };
        a.save_bisect(&s2).unwrap();
        assert_eq!(a.bisect_state().unwrap(), Some(s2));
        a.clear_bisect().unwrap();
        assert_eq!(a.bisect_state().unwrap(), None);
        a.clear_bisect().unwrap();
    }

    #[test]
    fn a_bisected_integration_pr_is_remembered_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (a, b) = (Store::open(&path).unwrap().scoped("o/a").unwrap(), Store::open(&path).unwrap().scoped("o/b").unwrap());
        assert!(!a.was_bisected(50).unwrap());
        a.note_bisected(50).unwrap();
        a.note_bisected(50).unwrap();
        assert!(a.was_bisected(50).unwrap());
        assert!(!a.was_bisected(51).unwrap() && !b.was_bisected(50).unwrap());
    }

    #[test]
    fn a_merge_over_a_red_main_is_remembered_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let open = |repo: &str| Store::open(&path).unwrap().scoped(repo).unwrap();
        let (a, b) = (open("o/a"), open("o/b"));
        assert_eq!(a.over_red().unwrap(), []);
        a.note_over_red(50).unwrap();
        a.note_over_red(51).unwrap();
        a.note_over_red_merged(50, "abc").unwrap();
        a.note_over_red_merged(52, "def").unwrap();
        // Noted again, and by a database opened again: the commit stays.
        a.note_over_red(50).unwrap();
        assert_eq!(open("o/a").over_red().unwrap(), [(50, Some("abc".to_string())), (51, None)]);
        assert_eq!(b.over_red().unwrap(), []);
        // Only what never merged is taken back, and only in its own repository.
        b.forget_over_red(51).unwrap();
        a.forget_over_red(50).unwrap();
        assert_eq!(a.over_red().unwrap().len(), 2);
        a.forget_over_red(51).unwrap();
        assert_eq!(a.over_red().unwrap(), [(50, Some("abc".to_string()))]);
    }

    #[test]
    fn a_bisect_row_that_cannot_be_read_is_an_error_and_clearing_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.db.execute("INSERT INTO merge_bisects (repo, state) VALUES ('', 'not json')", []).unwrap();
        assert!(store.bisect_state().is_err());
        store.clear_bisect().unwrap();
        assert_eq!(store.bisect_state().unwrap(), None);
    }

    #[test]
    fn long_text_is_cut_to_200() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_stop(&MergeStop { reason: "é".repeat(500), ..stop(1) }).unwrap();
        assert_eq!(store.open_stop().unwrap().unwrap().reason, "é".repeat(200));
        store.record_merge_pass(&MergePass { stopped_on: Some("é".repeat(500)), ..merge_pass() }).unwrap();
        assert_eq!(store.last_merge_pass().unwrap().unwrap().stopped_on, Some("é".repeat(200)));
    }

    #[test]
    fn a_rebuild_waits_for_another_connections_write_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut b = Store::open(&path).unwrap();
        b.begin_lineage(10, 100).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let other = path.clone();
        let a = std::thread::spawn(move || {
            let mut a = Store::open(&other).unwrap();
            let tx = a.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx.execute("INSERT INTO merge_batches (pr, first_pr, rebuilds, began_at, rerun_used) VALUES (500, 500, 0, 1, 0)", []).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            tx.commit().unwrap();
        });
        held_rx.recv().unwrap();
        // A deferred transaction would read, then fail at once on its first write; an immediate one waits its turn.
        assert_eq!(b.note_rebuild(10, 11, 200).unwrap(), 1);
        a.join().unwrap();
        assert_eq!(b.lineage_for(500).unwrap().unwrap().first_pr, 500);
    }

    #[test]
    fn replaying_a_rebuild_does_not_count_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_lineage(10, 100).unwrap();
        assert_eq!(store.note_rebuild(10, 11, 200).unwrap(), 1);
        assert_eq!(store.note_rebuild(10, 11, 300).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 11, 400).unwrap(), 1);
        assert_eq!(store.note_rebuild(11, 12, 500).unwrap(), 2);
        assert_eq!(store.lineage_for(10).unwrap().unwrap().rebuilds, 2);
    }

    #[test]
    fn a_second_open_stop_is_refused_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let a = Store::open(&path).unwrap();
        let b = Store::open(&path).unwrap();
        let id = a.record_stop(&stop(100)).unwrap();
        assert!(b.record_stop(&stop(150)).is_err());
        assert_eq!(b.open_stop().unwrap().unwrap().id, id);
        assert!(b.clear_stop(200).unwrap());
        assert!(a.record_stop(&stop(300)).is_ok());
    }

    #[test]
    fn the_store_makes_the_tables_kiln_api_declares() {
        type Column = (String, String, i64, Option<String>, i64);
        fn columns(db: &Connection, table: &str) -> Vec<Column> {
            let mut statement = db.prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1)").unwrap();
            let rows = statement.query_map([table], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
            rows.map(Result::unwrap).collect()
        }
        let declared = Connection::open_in_memory().unwrap();
        for batch in kiln_api::store::ALL {
            declared.execute_batch(batch).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let mut statement = declared.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'").unwrap();
        let tables: Vec<String> = statement.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert!(tables.len() >= 20, "{tables:?}");
        for table in tables {
            assert_eq!(columns(&store.db, &table), columns(&declared, &table), "{table}");
        }
    }

    #[test]
    fn the_feeds_are_stored_as_the_workbench_reads_them() {
        use kiln_api::store::NEWEST_ACTIONS;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open(&path).unwrap();
        let key = feed::RunKey { repo: "o/r", issue: "CLM-7", station: "implement", started_at: 100 };
        store.begin_feed(&key, 100).unwrap();
        store.add_actions(&key, &[(101, kiln_core::activity::Action { tool: "Bash".into(), text: "ls".into() })], true).unwrap();
        store.begin_run("o/r", "CLM-7", "implement", 100, 500).unwrap();

        assert_eq!(rows(&store.db, "SELECT repo, issue, station, started_at, expires_at FROM station_runs"), [["o/r", "CLM-7", "implement", "100", "500"]]);
        assert_eq!(
            rows(&store.db, "SELECT repo, issue, station, run_started_at, withheld, capped, last_action_at FROM station_feeds"),
            [["o/r", "CLM-7", "implement", "100", "0", "1", "101"]]
        );
        assert_eq!(rows(&store.db, "SELECT seq, at, tool, text FROM station_actions"), [["1", "101", "Bash", "ls"]]);

        let db = Connection::open(&path).unwrap();
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {NEWEST_ACTIONS}")).unwrap();
        let plan: Vec<String> = statement.query_map(params!["o/r", "CLM-7", "implement", 100, 500], |r| r.get(3)).unwrap().map(Result::unwrap).collect();
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert!(plan[0].starts_with("SEARCH station_actions USING INDEX"), "{plan:?}");
    }

    /// Every row of `sql`, each value as text; `NULL` is "NULL".
    fn rows(db: &Connection, sql: &str) -> Vec<Vec<String>> {
        use rusqlite::types::ValueRef;
        let mut statement = db.prepare(sql).unwrap();
        let columns = statement.column_count();
        let rows = statement.query_map([], |r| {
            (0..columns)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => "NULL".to_string(),
                        ValueRef::Integer(n) => n.to_string(),
                        ValueRef::Real(n) => n.to_string(),
                        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned(),
                    })
                })
                .collect()
        });
        rows.unwrap().map(Result::unwrap).collect()
    }

    /// The workbench reads these with its own SQL; a value written differently fails here.
    #[test]
    fn the_store_writes_the_values_the_workbench_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open(&path).unwrap();
        let mut d = decision(7, 100);
        d.place = Place::InReview;
        d.owner = Loop::Merge;
        d.pr = Some((12, "abc".into()));
        store.record(&d).unwrap();
        store
            .record_deploy_action(&DeployAction {
                repo: "o/r".into(),
                identifier: "CLM-7".into(),
                merge_sha: "sha".into(),
                action: "deployed".into(),
                detail: "ok".into(),
                at: 110,
            })
            .unwrap();
        store
            .record_attempt(&StationAttempt {
                repo: "o/r".into(),
                issue: "CLM-7".into(),
                station: "build".into(),
                provider: "claude".into(),
                model: Some("m".into()),
                sandbox: "sb".into(),
                outcome: "succeeded".into(),
                detail: "d".into(),
                started_at: 1,
                ended_at: 2,
            })
            .unwrap();
        store.record_intake_pass(&IntakePass { started_at: 1, ended_at: 2, taken: 3, planned: 2, handed_back: 1, stopped_on: None }).unwrap();
        store.record_plan_pass(&PlanPass { started_at: 3, ended_at: 4, planned: 2, handed_back: 1, stopped_on: Some("interrupted".into()) }).unwrap();
        store
            .record_merge_pass(&MergePass {
                started_at: 1,
                ended_at: 2,
                outcome: "merged".into(),
                dispatched: true,
                merged: 2,
                records: 1,
                handed_back: 0,
                errors: 0,
                stopped_on: None,
            })
            .unwrap();
        store.record_stop(&stop(120)).unwrap();

        let read = |sql: &str| rows(&store.db, sql);
        assert_eq!(
            read("SELECT repo, identifier, place, owner, title, state, at, pr_number, pr_head FROM decisions"),
            [["o/r", "CLM-7", "InReview", "merge", "t", "Todo", "100", "12", "abc"]]
        );
        assert_eq!(
            read("SELECT repo, issue, station, provider, model, sandbox, outcome, started_at, ended_at FROM station_attempts"),
            [["o/r", "CLM-7", "build", "claude", "m", "sb", "succeeded", "1", "2"]]
        );
        assert_eq!(read("SELECT repo, identifier, merge_sha, action, detail, at FROM deploy_actions"), [["o/r", "CLM-7", "sha", "deployed", "ok", "110"]]);
        assert_eq!(read("SELECT taken, planned, handed_back, stopped_on FROM intake_passes"), [["3", "2", "1", "NULL"]]);
        assert_eq!(read("SELECT ended_at, planned, handed_back, stopped_on FROM plan_passes"), [["4", "2", "1", "interrupted"]]);
        assert_eq!(read("SELECT outcome, dispatched, merged, records FROM merge_passes"), [["merged", "1", "2", "1"]]);
        assert_eq!(read("SELECT step, reason, integration_pr, head, at, cleared_at FROM merge_stops"), [["5.1", "just db failed", "42", "abc", "120", "NULL"]]);
    }

    fn lease(issue: &str, step: &str, heavy: bool, expires_at: i64) -> Step {
        Step {
            issue: issue.into(),
            step: step.into(),
            head: "abc123".into(),
            pid: 4242,
            started_at: 100,
            expires_at,
            heavy,
            verdict_path: Some("/scratch/verdict.json".into()),
        }
    }

    fn implement_pass() -> ImplementPass {
        ImplementPass { started_at: 10, ended_at: 20, advanced: 3, handed_back: 1, stopped_on: Some("the interrupt".into()) }
    }

    #[test]
    fn a_database_from_before_the_implement_tables_gains_them_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // The schema 2d left: the merge tables, none of the implement ones.
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE merge_passes (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, outcome TEXT NOT NULL, dispatched INTEGER NOT NULL, merged INTEGER NOT NULL, records INTEGER NOT NULL, handed_back INTEGER NOT NULL, errors INTEGER NOT NULL, stopped_on TEXT);
                 INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors) VALUES (1, 2, 'idle', 0, 0, 0, 0, 0)",
            )
            .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.last_implement_pass().unwrap(), None);
        store.record_implement_pass(&implement_pass()).unwrap();
        assert_eq!(store.last_implement_pass().unwrap(), Some(implement_pass()));
        assert_eq!(store.port_for("CLM-7", 20000, &|_| Ok(false)).unwrap(), 20007);
        store.begin_step(&lease("CLM-7", "gate", true, 500)).unwrap();
        assert!(store.step("CLM-7", "gate").unwrap().is_some());
        assert_eq!(store.bump_round("CLM-7", "green").unwrap(), 1);
        assert!(store.last_merge_pass().unwrap().is_some());
        // Opening again changes nothing.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.round("CLM-7", "green").unwrap(), 1);
        assert_eq!(store.step("CLM-7", "gate").unwrap(), Some(lease("CLM-7", "gate", true, 500)));
    }

    #[test]
    fn the_last_implement_pass_is_the_newest_and_its_stopped_on_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.record_implement_pass(&implement_pass()).unwrap();
        let second = ImplementPass { advanced: 0, stopped_on: Some("é".repeat(500)), ..implement_pass() };
        store.record_implement_pass(&second).unwrap();
        assert_eq!(store.last_implement_pass().unwrap(), Some(ImplementPass { stopped_on: Some("é".repeat(200)), ..second }));
    }

    #[test]
    fn a_port_is_kept_for_the_issue_and_never_shared() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.port_for("CLM-12", 20000, &|_| Ok(false)).unwrap(), 20012);
        // Kept for life, even when something else now listens on it.
        assert_eq!(store.port_for("CLM-12", 20000, &|p| Ok(p == 20012)).unwrap(), 20012);
        // Another issue whose own number collides never gets it.
        assert_eq!(store.port_for("OTH-12", 20000, &|_| Ok(false)).unwrap(), 20013);
        assert_eq!(store.port_for("OTH-13", 20000, &|_| Ok(false)).unwrap(), 20014);
        assert_eq!(store.port_for("CLM-13", 20000, &|_| Ok(false)).unwrap(), 20015);
    }

    #[test]
    fn a_probe_that_cannot_tell_records_no_port() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let err = store.port_for("CLM-7", 20000, &|_| Err("lsof is missing".to_string())).unwrap_err();
        assert!(err.to_string().contains("lsof is missing"), "{err}");
        // Had 20007 been recorded, it would be returned now whatever the probe says.
        assert_eq!(store.port_for("CLM-7", 20000, &|p| Ok(p == 20007)).unwrap(), 20008);
    }

    #[test]
    fn a_taken_port_moves_to_the_next_free() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.port_for("CLM-5", 20000, &|p| Ok(p == 20005 || p == 20006)).unwrap(), 20007);
        // The sum past the top of the range is an error, not a wrap or a panic.
        assert!(store.port_for("CLM-60000", 20000, &|_| Ok(false)).is_err());
        assert!(store.port_for("CLM-1", 65535, &|_| Ok(true)).is_err());
        // An identifier with no number cannot be given a port.
        assert!(store.port_for("nonsense", 20000, &|_| Ok(false)).is_err());
        // A failed allocation leaves nothing behind.
        assert_eq!(store.port_for("CLM-1", 20000, &|_| Ok(false)).unwrap(), 20001);
    }

    #[test]
    fn expired_steps_are_listed_and_left_in_place_for_the_caller_to_stop_and_release() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_step(&Step { pid: 41, started_at: 20, ..lease("CLM-2", "docs", true, 200) }).unwrap();
        store.begin_step(&Step { pid: 42, started_at: 10, ..lease("CLM-1", "docs", true, 150) }).unwrap();
        store.begin_step(&lease("CLM-3", "docs", true, 1000)).unwrap();
        let expired = store.expired_steps(200).unwrap();
        assert_eq!(expired.iter().map(|s| (s.issue.as_str(), s.pid)).collect::<Vec<_>>(), vec![("CLM-1", 42), ("CLM-2", 41)]);
        // Nothing was deleted: the pids are still there to be stopped.
        assert!(store.step("CLM-1", "docs").unwrap().is_some() && store.step("CLM-2", "docs").unwrap().is_some());
        assert!(store.finish_step("CLM-1", "docs").unwrap());
        assert_eq!(store.expired_steps(200).unwrap().len(), 1);
    }

    #[test]
    fn heavy_steps_are_counted_and_an_expired_lease_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_step(&lease("CLM-1", "gate", true, 1000)).unwrap();
        store.begin_step(&lease("CLM-2", "gate", true, 200)).unwrap();
        store.begin_step(&lease("CLM-3", "capture", false, 1000)).unwrap();
        store.begin_step(&lease("CLM-4", "capture", true, 1000)).unwrap();
        assert_eq!(store.running_heavy(150).unwrap(), 3);
        // A lease is expired from its `expires_at` on.
        assert_eq!(store.running_heavy(200).unwrap(), 2);
        // Finishing releases the lease; finishing twice says so.
        assert!(store.finish_step("CLM-4", "capture").unwrap());
        assert!(!store.finish_step("CLM-4", "capture").unwrap());
        assert_eq!(store.running_heavy(150).unwrap(), 2);
        // An expired lease is listed and stays until it is finished; nothing else is listed.
        assert_eq!(store.expired_steps(200).unwrap(), vec![lease("CLM-2", "gate", true, 200)]);
        assert!(store.step("CLM-2", "gate").unwrap().is_some());
        assert!(store.finish_step("CLM-2", "gate").unwrap());
        assert!(store.step("CLM-2", "gate").unwrap().is_none());
        assert!(store.step("CLM-1", "gate").unwrap().is_some());
        assert!(store.expired_steps(200).unwrap().is_empty());
        // Beginning the same step again replaces its lease.
        store.begin_step(&Step { pid: 7, ..lease("CLM-1", "gate", true, 2000) }).unwrap();
        assert_eq!(store.step("CLM-1", "gate").unwrap().unwrap().pid, 7);
        assert_eq!(store.running_heavy(150).unwrap(), 1);
    }

    #[test]
    fn a_round_counter_resets_and_bumps() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.round("CLM-1", "green").unwrap(), 0);
        assert_eq!(store.bump_round("CLM-1", "green").unwrap(), 1);
        assert_eq!(store.bump_round("CLM-1", "green").unwrap(), 2);
        assert_eq!(store.bump_round("CLM-1", "evidence").unwrap(), 1);
        assert_eq!(store.bump_round("CLM-2", "green").unwrap(), 1);
        store.reset_round("CLM-1", "green").unwrap();
        assert_eq!(store.round("CLM-1", "green").unwrap(), 0);
        assert_eq!(store.round("CLM-1", "evidence").unwrap(), 1);
        assert_eq!(store.round("CLM-2", "green").unwrap(), 1);
        assert_eq!(store.bump_round("CLM-1", "green").unwrap(), 1);
        // Resetting what is not there is fine.
        store.reset_round("CLM-9", "green").unwrap();
    }

    #[test]
    fn two_connections_see_each_others_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut a = Store::open(&path).unwrap();
        let mut b = Store::open(&path).unwrap();
        a.begin_step(&lease("CLM-1", "gate", true, 1000)).unwrap();
        assert_eq!(b.running_heavy(150).unwrap(), 1);
        assert_eq!(b.step("CLM-1", "gate").unwrap(), Some(lease("CLM-1", "gate", true, 1000)));
        assert_eq!(a.bump_round("CLM-1", "green").unwrap(), 1);
        assert_eq!(b.bump_round("CLM-1", "green").unwrap(), 2);
        // Ports allocated through different connections never collide.
        assert_eq!(a.port_for("CLM-3", 20000, &|_| Ok(false)).unwrap(), 20003);
        assert_eq!(b.port_for("OTH-3", 20000, &|_| Ok(false)).unwrap(), 20004);
        assert!(b.finish_step("CLM-1", "gate").unwrap());
        assert!(a.step("CLM-1", "gate").unwrap().is_none());
        assert_eq!(a.running_heavy(150).unwrap(), 0);
    }

    #[test]
    fn a_mark_is_kept_per_issue_and_kind_and_mark_once_keeps_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(s.mark("CLM-1", "prepared:abc").unwrap(), None);
        assert_eq!(s.mark_once("CLM-1", "prepared:abc", 100).unwrap(), 100);
        assert_eq!(s.mark_once("CLM-1", "prepared:abc", 500).unwrap(), 100);
        assert_eq!(s.mark("CLM-1", "prepared:abc").unwrap(), Some(100));
        assert_eq!(s.mark("CLM-2", "prepared:abc").unwrap(), None);
        s.set_mark("CLM-1", "prepared:abc", 7).unwrap();
        assert_eq!(s.mark("CLM-1", "prepared:abc").unwrap(), Some(7));
    }

    #[test]
    fn a_write_waits_for_another_connections_implement_write_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut b = Store::open(&path).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let other = path.clone();
        let a = std::thread::spawn(move || {
            let mut a = Store::open(&other).unwrap();
            let tx = a.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx.execute("INSERT INTO ports (issue, port) VALUES ('CLM-500', 20500)", []).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            tx.commit().unwrap();
        });
        held_rx.recv().unwrap();
        // The allocation reads, then writes: it must wait for the lock, then see the other's row.
        assert_eq!(b.port_for("OTH-500", 20000, &|_| Ok(false)).unwrap(), 20501);
        a.join().unwrap();
    }

    #[test]
    fn the_decisions_are_indexed_by_issue_for_the_workbench() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Store::open(&path).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        let columns: Vec<String> = db
            .prepare("SELECT name FROM pragma_index_info('decisions_by_repo_issue') ORDER BY seqno")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(columns, ["repo", "identifier", "at"]);
    }

    #[test]
    fn the_catalog_is_stored_as_the_workbench_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let project = CatalogProjectEntry { project_id: "p1".into(), product: "Shop".into(), name: "web".into(), paused: true };
        let entry = CatalogEntry { repo: "o/r".into(), primary: true, cap_in_flight: 4, cap_awaiting_approval: 2, projects: vec![project] };
        Store::open(&path).unwrap().replace_catalog(&entry, Some(7)).unwrap();
        let db = Connection::open(&path).unwrap();
        assert_eq!(rows(&db, "SELECT repo, is_primary, cap_in_flight, cap_awaiting_approval, recorded_at FROM catalog_repos"), [["o/r", "1", "4", "2", "7"]]);
        assert_eq!(rows(&db, "SELECT repo, project_id, product, project, paused FROM catalog_projects"), [["o/r", "p1", "Shop", "web", "1"]]);
    }
}
