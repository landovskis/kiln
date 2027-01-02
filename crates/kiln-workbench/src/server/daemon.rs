//! Reading the daemon's own records: when it started (`daemon_meta`), each loop's and product's last run and sweep (`daemon_unit_loops`),
//! the wake-ups not yet done (`wakeups`) and each webhook source (`hook_sources`). A database no daemon ever opened
//! lacks these tables and reads as empty.

use rusqlite::params;

use crate::server::reader::{ReadError, Reader};

/// The daemon's facts about itself, from `daemon_meta`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DaemonMeta {
    pub heartbeat_at: Option<i64>,
    pub stopped_at: Option<i64>,
    pub started_at: Option<i64>,
    pub pid: Option<String>,
    pub version: Option<String>,
}

/// One loop's row of `daemon_unit_loops`: a loop kind for one product (the root repository when there are no products).
#[derive(Debug, Clone, PartialEq)]
pub struct LoopRow {
    pub kind: String,
    pub product: String,
    pub last_run_ended: Option<i64>,
    pub last_outcome: Option<String>,
    pub last_sweep: Option<i64>,
    pub backoff_until: Option<i64>,
}

/// A wake-up not done yet: queued, or taken and running.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeRow {
    pub kind: String,
    pub project: Option<String>,
    /// The product whose loop it wakes; `None` for a row written before the column existed.
    pub product: Option<String>,
    pub issue: Option<String>,
    pub reason: String,
    pub not_before: i64,
    pub taken_at: Option<i64>,
}

/// One webhook source's row of `hook_sources`.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceRow {
    pub source: String,
    pub last_delivery: Option<i64>,
    pub silent: bool,
}

impl Reader {
    pub fn daemon_meta(&self) -> Result<DaemonMeta, ReadError> {
        self.read(|db| {
            let mut meta = DaemonMeta::default();
            let mut stmt = db.prepare("SELECT k, v FROM daemon_meta")?;
            for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (k, v) = row?;
                match k.as_str() {
                    "heartbeat_at" => meta.heartbeat_at = v.parse().ok(),
                    "stopped_at" => meta.stopped_at = v.parse().ok(),
                    "started_at" => meta.started_at = v.parse().ok(),
                    "pid" => meta.pid = Some(v),
                    "version" => meta.version = Some(v),
                    _ => {}
                }
            }
            Ok(meta)
        })
    }

    /// Every loop and product the daemon has a row for, by loop name then product.
    pub fn daemon_loops(&self) -> Result<Vec<LoopRow>, ReadError> {
        self.read(|db| {
            let mut stmt =
                db.prepare("SELECT kind, product, last_run_ended, last_outcome, last_sweep, backoff_until FROM daemon_unit_loops ORDER BY kind, product")?;
            let rows = stmt.query_map([], |r| {
                Ok(LoopRow {
                    kind: r.get(0)?,
                    product: r.get(1)?,
                    last_run_ended: r.get(2)?,
                    last_outcome: r.get(3)?,
                    last_sweep: r.get(4)?,
                    backoff_until: r.get(5)?,
                })
            })?;
            rows.collect()
        })
    }

    /// The wake-ups not done yet, oldest first, at most `limit`.
    pub fn pending_wakeups(&self, limit: usize) -> Result<Vec<WakeRow>, ReadError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            // A database from before `product` existed reads it as NULL, until the daemon next opens it and adds the column.
            let has_product: bool =
                db.query_row("SELECT COUNT(*) FROM pragma_table_info('wakeups') WHERE name = 'product'", [], |r| Ok(r.get::<_, i64>(0)? > 0))?;
            let product = if has_product { "product" } else { "NULL AS product" };
            let mut stmt = db.prepare(&format!(
                "SELECT kind, project, {product}, issue, reason, not_before, taken_at FROM wakeups WHERE done_at IS NULL ORDER BY not_before, id LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(WakeRow {
                    kind: r.get(0)?,
                    project: r.get(1)?,
                    product: r.get(2)?,
                    issue: r.get(3)?,
                    reason: r.get(4)?,
                    not_before: r.get(5)?,
                    taken_at: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn hook_sources(&self) -> Result<Vec<SourceRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare("SELECT source, last_delivery, silent FROM hook_sources ORDER BY source")?;
            let rows = stmt.query_map([], |r| Ok(SourceRow { source: r.get(0)?, last_delivery: r.get(1)?, silent: r.get::<_, i64>(2)? != 0 }))?;
            rows.collect()
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::server::testdb::{self, TempDir};

    #[test]
    fn a_database_no_daemon_opened_reads_as_empty() {
        let dir = TempDir::new();
        let db = rusqlite::Connection::open(dir.db()).unwrap();
        db.execute_batch("CREATE TABLE decisions (x INTEGER)").unwrap();
        let reader = Reader::open(&dir.db());
        assert_eq!(reader.daemon_meta().unwrap(), DaemonMeta::default());
        assert!(reader.daemon_loops().unwrap().is_empty());
        assert!(reader.pending_wakeups(10).unwrap().is_empty());
        assert!(reader.hook_sources().unwrap().is_empty());
    }

    #[test]
    fn pending_wakeups_carry_their_product() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        db.execute_batch(
            "INSERT INTO wakeups (kind, product, reason, queued_at, not_before) VALUES ('merge', 'alpha', 'sweep', 1, 5);
             INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('merge', 'sweep', 1, 6);",
        )
        .unwrap();
        let got: Vec<_> = Reader::open(&dir.db()).pending_wakeups(10).unwrap().into_iter().map(|w| w.product).collect();
        assert_eq!(got, [Some("alpha".to_string()), None], "a row written before the column existed has no product");
    }

    /// `wakeups` as it was before the `product` column.
    pub(crate) const OLD_WAKEUPS: &str = "DROP TABLE wakeups;
        CREATE TABLE wakeups (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            project TEXT,
            issue TEXT,
            reason TEXT NOT NULL,
            queued_at INTEGER NOT NULL,
            not_before INTEGER NOT NULL,
            taken_at INTEGER,
            done_at INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            restarts INTEGER NOT NULL DEFAULT 0
        );";

    #[test]
    fn a_wakeups_table_from_before_the_product_column_reads_with_no_product() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        db.execute_batch(OLD_WAKEUPS).unwrap();
        db.execute("INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('merge', 'sweep', 1, 5)", []).unwrap();
        let got = Reader::open(&dir.db()).pending_wakeups(10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].product, None);
    }

    #[test]
    fn the_old_daemon_loops_table_alone_reads_as_no_loops() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        db.execute_batch(
            "DROP TABLE daemon_unit_loops;
             INSERT INTO daemon_loops (kind, last_sweep) VALUES ('merge', 9);",
        )
        .unwrap();
        assert!(Reader::open(&dir.db()).daemon_loops().unwrap().is_empty());
    }

    #[test]
    fn the_pending_wake_ups_are_the_ones_not_done_oldest_first() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        db.execute_batch(
            "INSERT INTO wakeups (kind, reason, queued_at, not_before, done_at) VALUES ('deploy', 'sweep', 1, 5, 9);
             INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('merge', 'github', 1, 30);
             INSERT INTO wakeups (kind, reason, queued_at, not_before, taken_at) VALUES ('deploy', 'start', 1, 20, 21);",
        )
        .unwrap();
        let got: Vec<_> = Reader::open(&dir.db()).pending_wakeups(10).unwrap().into_iter().map(|w| (w.kind, w.not_before)).collect();
        assert_eq!(got, [("deploy".to_string(), 20), ("merge".to_string(), 30)]);
    }
}
