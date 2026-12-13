//! What `kiln status` shows about the daemon, read from the database alone, so it works on a stopped daemon.

use kiln_core::hooks::Source;
use kiln_core::wake::LoopKind;
use serde::Serialize;

use crate::store::{Store, StoreError};

const KINDS: [LoopKind; 4] = [
    LoopKind::Deploy,
    LoopKind::Merge,
    LoopKind::Implement,
    LoopKind::Intake,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoopStatus {
    pub kind: String,
    pub last_run_started: Option<i64>,
    pub last_run_ended: Option<i64>,
    pub last_outcome: Option<String>,
    pub consecutive_timeouts: u32,
    pub consecutive_panics: u32,
    pub backoff_until: Option<i64>,
    pub last_sweep: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceStatus {
    pub source: String,
    pub last_delivery: Option<i64>,
    /// Silent as of the last sweep: a sweep that found nothing clears it (`last_warned` is left alone).
    pub silent: bool,
    pub last_warned: Option<i64>,
}

/// The daemon's state: plain data, serialisable. No secret, payload text or webhook address is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonStatus {
    pub started_at: Option<i64>,
    pub version: Option<String>,
    pub pid: Option<u32>,
    pub loops: Vec<LoopStatus>,
    pub sources: Vec<SourceStatus>,
    /// Unfinished wake-ups (queued and taken) per loop kind name; every kind is present.
    pub queue_depth: Vec<(String, u32)>,
}

/// Reads the status. It only reads: it never writes, and it does not start or need a daemon. Callers should open the
/// `Store` with `Store::open_read_only`, which creates and migrates nothing; a database from an older build that lacks
/// a table this needs gives an error, never a panic or a write.
pub fn read_status(store: &Store) -> Result<DaemonStatus, StoreError> {
    let meta_number = |k: &str| -> Result<Option<i64>, StoreError> {
        Ok(store.get_daemon_meta(k)?.and_then(|v| v.parse().ok()))
    };
    let mut loops = Vec::new();
    let mut queue_depth = Vec::new();
    for kind in KINDS {
        let s = store.loop_state(kind)?;
        loops.push(match s {
            Some(s) => LoopStatus {
                kind: kind.name().to_string(),
                last_run_started: s.last_run_started,
                last_run_ended: s.last_run_ended,
                last_outcome: s.last_outcome,
                consecutive_timeouts: s.consecutive_timeouts,
                consecutive_panics: s.consecutive_panics,
                backoff_until: s.backoff_until,
                last_sweep: s.last_sweep,
            },
            None => LoopStatus {
                kind: kind.name().to_string(),
                last_run_started: None,
                last_run_ended: None,
                last_outcome: None,
                consecutive_timeouts: 0,
                consecutive_panics: 0,
                backoff_until: None,
                last_sweep: None,
            },
        });
        queue_depth.push((kind.name().to_string(), store.unfinished_wakeups(kind)?));
    }
    let mut sources = Vec::new();
    for source in [Source::Github, Source::Linear] {
        let row = store.hook_source(source)?;
        sources.push(SourceStatus {
            source: source.name().to_string(),
            last_delivery: row.last_delivery,
            silent: row.silent,
            last_warned: row.last_warned,
        });
    }
    Ok(DaemonStatus {
        started_at: meta_number("started_at")?,
        version: store.get_daemon_meta("version")?,
        pid: meta_number("pid")?.and_then(|p| u32::try_from(p).ok()),
        loops,
        sources,
        queue_depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::wake::{Reason, Wake, Window};

    use crate::store::loops::Recorded;

    fn open() -> (tempfile::TempDir, std::path::PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let store = Store::open(&path).unwrap();
        (dir, path, store)
    }

    fn wake(kind: LoopKind, issue: &str) -> Wake {
        Wake {
            kind,
            project: None,
            issue: Some(issue.into()),
            reason: Reason::Github,
        }
    }

    fn write_state(store: &Store) {
        store.record_daemon_start(1_000, "0.1.0", 4242).unwrap();
        store.record_run_start(LoopKind::Merge, 1_100).unwrap();
        store
            .record_run_end(LoopKind::Merge, 1_110, Recorded::Panic)
            .unwrap();
        store.record_sweep(LoopKind::Intake, 1_200).unwrap();
        store.touch_hook_source(Source::Github, 1_300).unwrap();
        store
            .set_hook_source_silence(Source::Linear, true, Some(1_400))
            .unwrap();
        let w = Window { delay: 0, cap: 0 };
        store
            .enqueue(wake(LoopKind::Implement, "A-1"), 1_000, w)
            .unwrap();
        store
            .enqueue(wake(LoopKind::Implement, "A-2"), 1_000, w)
            .unwrap();
        store.take_due(LoopKind::Implement, 2_000).unwrap();
    }

    fn check(s: &DaemonStatus) {
        assert_eq!(
            (s.started_at, s.version.as_deref(), s.pid),
            (Some(1_000), Some("0.1.0"), Some(4242))
        );
        let kinds: Vec<&str> = s.loops.iter().map(|l| l.kind.as_str()).collect();
        assert_eq!(kinds, ["deploy", "merge", "implement", "intake"]);
        let merge = &s.loops[1];
        assert_eq!(
            (
                merge.last_run_started,
                merge.last_run_ended,
                merge.consecutive_panics
            ),
            (Some(1_100), Some(1_110), 1)
        );
        assert_eq!(merge.last_outcome.as_deref(), Some("panic"));
        assert!(merge.backoff_until.is_some());
        assert_eq!(
            s.loops[0],
            LoopStatus {
                kind: "deploy".into(),
                last_run_started: None,
                last_run_ended: None,
                last_outcome: None,
                consecutive_timeouts: 0,
                consecutive_panics: 0,
                backoff_until: None,
                last_sweep: None
            }
        );
        assert_eq!(s.loops[3].last_sweep, Some(1_200));
        assert_eq!(s.sources.len(), 2);
        assert_eq!(
            s.sources[0],
            SourceStatus {
                source: "github".into(),
                last_delivery: Some(1_300),
                silent: false,
                last_warned: None
            }
        );
        assert_eq!(
            s.sources[1],
            SourceStatus {
                source: "linear".into(),
                last_delivery: None,
                silent: true,
                last_warned: Some(1_400)
            }
        );
        let depth: Vec<(&str, u32)> = s
            .queue_depth
            .iter()
            .map(|(k, n)| (k.as_str(), *n))
            .collect();
        assert_eq!(
            depth,
            [("deploy", 0), ("merge", 0), ("implement", 2), ("intake", 0)]
        );
    }

    #[test]
    fn status_reads_back_what_the_daemon_wrote() {
        let (_d, _p, store) = open();
        write_state(&store);
        check(&read_status(&store).unwrap());
    }

    #[test]
    fn status_works_with_the_daemon_stopped() {
        let (_d, path, store) = open();
        write_state(&store);
        drop(store);
        let fresh = Store::open(&path).unwrap();
        check(&read_status(&fresh).unwrap());
        // An empty database reads as defaults.
        let (_d2, _p2, empty) = open();
        let s = read_status(&empty).unwrap();
        assert_eq!((s.started_at, s.version, s.pid), (None, None, None));
        assert_eq!(
            (s.loops.len(), s.sources.len(), s.queue_depth.len()),
            (4, 2, 4)
        );
    }

    fn bytes_and_mtime(p: &std::path::Path) -> (Vec<u8>, std::time::SystemTime) {
        (
            std::fs::read(p).unwrap(),
            std::fs::metadata(p).unwrap().modified().unwrap(),
        )
    }

    #[test]
    fn status_does_not_modify_the_database() {
        let (_d, path, store) = open();
        write_state(&store);
        drop(store);
        let before = bytes_and_mtime(&path);
        let ro = Store::open_read_only(&path).unwrap();
        check(&read_status(&ro).unwrap());
        drop(ro);
        assert_eq!(bytes_and_mtime(&path), before);
        let listing: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(listing.len(), 1, "no journal or side file: {listing:?}");
    }

    #[test]
    fn status_on_a_missing_database_errors_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("absent");
        let path = folder.join("t.db");
        let err = Store::open_read_only(&path)
            .err()
            .expect("a missing database is an error");
        assert!(err.to_string().contains("no daemon database"), "{err}");
        assert!(!path.exists() && !folder.exists());
    }

    #[test]
    fn a_read_only_store_cannot_write() {
        let (_d, path, store) = open();
        write_state(&store);
        drop(store);
        let ro = Store::open_read_only(&path).unwrap();
        assert!(ro.touch_hook_source(Source::Github, 9).is_err());
        assert!(ro.record_daemon_start(1, "x", 1).is_err());
    }

    #[test]
    fn an_old_database_without_the_daemon_tables_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE decisions (x INTEGER)")
            .unwrap();
        let ro = Store::open_read_only(&path).unwrap();
        assert!(read_status(&ro).is_err());
    }

    #[test]
    fn status_json_holds_no_payload_text() {
        let (_d, _p, store) = open();
        write_state(&store);
        let v = serde_json::to_value(read_status(&store).unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "loops",
                "pid",
                "queue_depth",
                "sources",
                "started_at",
                "version"
            ]
        );
        let mut loop_keys: Vec<&str> = v["loops"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        loop_keys.sort_unstable();
        assert_eq!(
            loop_keys,
            [
                "backoff_until",
                "consecutive_panics",
                "consecutive_timeouts",
                "kind",
                "last_outcome",
                "last_run_ended",
                "last_run_started",
                "last_sweep"
            ]
        );
        let mut src_keys: Vec<&str> = v["sources"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        src_keys.sort_unstable();
        assert_eq!(
            src_keys,
            ["last_delivery", "last_warned", "silent", "source"]
        );
        let text = v.to_string();
        assert!(
            !text.contains("A-1") && !text.contains("A-2"),
            "issue ids are not status: {text}"
        );
    }
}
