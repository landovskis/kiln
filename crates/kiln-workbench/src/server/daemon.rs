//! Reading the daemon's own records: when it started (`daemon_meta`), each loop's last run and sweep (`daemon_loops`),
//! the wake-ups not yet done (`wakeups`) and each webhook source (`hook_sources`). A database no daemon ever opened
//! lacks these tables and reads as empty.

use rusqlite::params;

use crate::server::reader::{ReadError, Reader};

/// The daemon's facts about itself, from `daemon_meta`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DaemonMeta {
    pub started_at: Option<i64>,
    pub pid: Option<String>,
    pub version: Option<String>,
}

/// One loop's row of `daemon_loops`.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopRow {
    pub kind: String,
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
                    "started_at" => meta.started_at = v.parse().ok(),
                    "pid" => meta.pid = Some(v),
                    "version" => meta.version = Some(v),
                    _ => {}
                }
            }
            Ok(meta)
        })
    }

    /// Every loop the daemon has a row for, by name.
    pub fn daemon_loops(&self) -> Result<Vec<LoopRow>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare("SELECT kind, last_run_ended, last_outcome, last_sweep, backoff_until FROM daemon_loops ORDER BY kind")?;
            let rows = stmt.query_map([], |r| {
                Ok(LoopRow { kind: r.get(0)?, last_run_ended: r.get(1)?, last_outcome: r.get(2)?, last_sweep: r.get(3)?, backoff_until: r.get(4)? })
            })?;
            rows.collect()
        })
    }

    /// The wake-ups not done yet, oldest first, at most `limit`.
    pub fn pending_wakeups(&self, limit: usize) -> Result<Vec<WakeRow>, ReadError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            let mut stmt =
                db.prepare("SELECT kind, project, issue, reason, not_before, taken_at FROM wakeups WHERE done_at IS NULL ORDER BY not_before, id LIMIT ?1")?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(WakeRow { kind: r.get(0)?, project: r.get(1)?, issue: r.get(2)?, reason: r.get(3)?, not_before: r.get(4)?, taken_at: r.get(5)? })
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
mod tests {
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
