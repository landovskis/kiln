//! What the silent-source warning and `kiln status` keep in the database: each webhook source's quiet state
//! (`hook_sources`), the daemon's own facts (`daemon_meta`) and the count of unfinished wake-ups. Nothing here holds
//! a payload, a secret or a webhook address.

use std::path::Path;

use kiln_core::hooks::Source;
use kiln_core::wake::LoopKind;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::store::{Store, StoreError};

/// One `hook_sources` row: `None` fields were never set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HookSourceRow {
    pub last_delivery: Option<i64>,
    pub last_warned: Option<i64>,
    /// Silent as of the last sweep: a sweep that found nothing clears it (`last_warned` is left alone).
    pub silent: bool,
}

impl Store {
    /// Opens an existing database for reading only: it creates no folder or file, does no schema work and cannot
    /// write. A missing file is an error. `kiln status` uses it, so it changes nothing, running daemon or not.
    pub fn open_read_only(path: &Path) -> Result<Store, StoreError> {
        if !path.is_file() {
            return Err(StoreError::new(format!(
                "no daemon database at {}",
                path.display()
            )));
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(crate::store::BUSY_TIMEOUT)?;
        Ok(Store {
            db,
            repo: String::new(),
        })
    }

    /// The source's row; the default (never heard, never warned, not silent) when it has none.
    pub fn hook_source(&self, source: Source) -> Result<HookSourceRow, StoreError> {
        let row = self
            .db
            .query_row(
                "SELECT last_delivery, last_warned, silent FROM hook_sources WHERE source = ?1",
                [source.name()],
                |r| {
                    Ok(HookSourceRow {
                        last_delivery: r.get(0)?,
                        last_warned: r.get(1)?,
                        silent: r.get::<_, i64>(2)? != 0,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    /// Sets the source's `silent` flag, and `last_warned` when one is given (`None` leaves it as it was).
    pub fn set_hook_source_silence(
        &self,
        source: Source,
        silent: bool,
        warned_at: Option<i64>,
    ) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO hook_sources (source, silent, last_warned) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET silent = excluded.silent, last_warned = COALESCE(excluded.last_warned, last_warned)",
            params![source.name(), i64::from(silent), warned_at],
        )?;
        Ok(())
    }

    /// Stores one of the daemon's own facts (`daemon_meta`).
    pub fn set_daemon_meta(&self, k: &str, v: &str) -> Result<(), StoreError> {
        self.db.execute("INSERT INTO daemon_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", params![k, v])?;
        Ok(())
    }

    /// One of the daemon's own facts; `None` when it was never stored.
    pub fn get_daemon_meta(&self, k: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .db
            .query_row("SELECT v FROM daemon_meta WHERE k = ?1", [k], |r| r.get(0))
            .optional()?)
    }

    /// Notes that a daemon started: when (epoch seconds), which version, and its process id.
    pub fn record_daemon_start(
        &self,
        started_at: i64,
        version: &str,
        pid: u32,
    ) -> Result<(), StoreError> {
        self.set_daemon_meta("started_at", &started_at.to_string())?;
        self.set_daemon_meta("version", version)?;
        self.set_daemon_meta("pid", &pid.to_string())
    }

    /// How many wake-ups of `kind` are not finished: queued, or taken and still running.
    pub fn unfinished_wakeups(&self, kind: LoopKind) -> Result<u32, StoreError> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) FROM wakeups WHERE kind = ?1 AND done_at IS NULL",
            [kind.name()],
            |r| r.get(0),
        )?)
    }
}
