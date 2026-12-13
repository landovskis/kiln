//! The watchdog: a run that outlives its loop's deadline cannot be stopped from inside (it may be stuck in a
//! syscall), so the process records the timeout and exits; the service manager restarts it and the loop starts
//! backed off.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use kiln_core::wake::LoopKind;

use crate::config::daemon::Deadlines;
use crate::daemon::worker::{Running, Slots};
use crate::store::Store;

/// The exit status after a run overran its deadline (EX_SOFTWARE).
pub const EXIT_DEADLINE: i32 = 70;

fn deadline(kind: LoopKind, d: &Deadlines) -> u64 {
    match kind {
        LoopKind::Deploy => d.deploy,
        LoopKind::Merge => d.merge,
        LoopKind::Intake => d.intake,
        LoopKind::Implement => d.implement,
    }
}

/// The first running loop whose run has lasted longer than its own deadline. `mono_ms` is the monotonic clock now: the
/// age is measured on it, never on the wall clock, which jumps forward over a sleep and would fail a healthy run.
pub fn overdue(running: &[Option<Running>], mono_ms: u64, d: &Deadlines) -> Option<LoopKind> {
    running
        .iter()
        .flatten()
        .find(|r| mono_ms.saturating_sub(r.started_mono) / 1000 > deadline(r.kind, d))
        .map(|r| r.kind)
}

/// Checks the slots every second. `disarm` ends the watchdog without an exit: it is a flag SEPARATE from the shutdown
/// stop flag, set only by tests and final teardown, never by the signal supervisor, so a hung run during the
/// shutdown drain is still killed. On an overdue run it records the timeout (so the next start is backed off), logs
/// the loop's name only, calls `exit(EXIT_DEADLINE)` once and ends.
pub fn spawn_watchdog(
    db_path: PathBuf,
    slots: Slots,
    d: Deadlines,
    now: fn() -> i64,
    mono: fn() -> u64,
    disarm: Arc<AtomicBool>,
    exit: Box<dyn Fn(i32) + Send>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        loop {
            for _ in 0..10 {
                if disarm.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let overdue = {
                let guard = slots.lock().unwrap_or_else(|e| e.into_inner());
                overdue(&*guard, mono(), &d)
            };
            let Some(kind) = overdue else { continue };
            // Record first so the next start is backed off; if that fails the exit still happens.
            let _ = Store::open(&db_path).and_then(|store| store.bump_timeouts(kind, now()));
            eprintln!(
                "kiln daemon: loop {} exceeded its deadline; exiting",
                kind.name()
            );
            exit(EXIT_DEADLINE);
            return;
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;
    use crate::daemon::worker::new_slots;

    const D: Deadlines = Deadlines {
        deploy: 10,
        merge: 20,
        intake: 30,
        implement: 40,
    };

    fn running(kind: LoopKind, started: i64) -> Option<Running> {
        Some(Running {
            kind,
            started,
            started_mono: u64::try_from(started).unwrap_or(0) * 1000,
        })
    }

    #[test]
    fn a_run_past_its_deadline_is_overdue_and_one_within_is_not() {
        assert_eq!(
            overdue(&[running(LoopKind::Deploy, 100)], 111_000, &D),
            Some(LoopKind::Deploy)
        );
        assert_eq!(
            overdue(&[running(LoopKind::Deploy, 100)], 110_000, &D),
            None
        );
        assert_eq!(overdue(&[None, None], 1_000_000_000, &D), None);
        assert_eq!(
            overdue(&[running(LoopKind::Deploy, 100)], 50_000, &D),
            None,
            "a clock that went back is not overdue"
        );
        assert_eq!(
            overdue(
                &[Some(Running {
                    kind: LoopKind::Deploy,
                    started: i64::MIN,
                    started_mono: 0
                })],
                u64::MAX,
                &D
            ),
            Some(LoopKind::Deploy),
            "no overflow"
        );
    }

    #[test]
    fn overdue_uses_monotonic_elapsed_not_wall_clock() {
        // The wall clock jumped 10 hours over a sleep; the monotonic clock says the run is 5 s old.
        let run = Some(Running {
            kind: LoopKind::Deploy,
            started: 1_000,
            started_mono: 100_000,
        });
        assert_eq!(overdue(&[run], 105_000, &D), None);
        // The same run judged by wall time (10 h later) would be far past its deadline: that is the bug this prevents.
        let wall_age = 36_000_i64;
        assert!(wall_age > i64::try_from(D.deploy).unwrap());
        assert_eq!(
            overdue(&[run], 100_000 + 36_000_000, &D),
            Some(LoopKind::Deploy),
            "and the same age on the monotonic clock is overdue"
        );
    }

    #[test]
    fn a_run_past_its_deadline_on_the_monotonic_clock_is_overdue() {
        let run = Some(Running {
            kind: LoopKind::Deploy,
            started: 1_000,
            started_mono: 100_000,
        });
        assert_eq!(
            overdue(&[run], 110_000, &D),
            None,
            "exactly the deadline is not past it"
        );
        assert_eq!(overdue(&[run], 111_000, &D), Some(LoopKind::Deploy));
    }

    #[test]
    fn the_overdue_check_uses_each_loops_own_deadline() {
        let all = [
            running(LoopKind::Deploy, 0),
            running(LoopKind::Merge, 0),
            running(LoopKind::Intake, 0),
            running(LoopKind::Implement, 0),
        ];
        assert_eq!(overdue(&all, 10_000, &D), None);
        assert_eq!(overdue(&all, 11_000, &D), Some(LoopKind::Deploy));
        assert_eq!(overdue(&all[1..], 20_000, &D), None);
        assert_eq!(overdue(&all[1..], 21_000, &D), Some(LoopKind::Merge));
        assert_eq!(overdue(&all[2..], 31_000, &D), Some(LoopKind::Intake));
        assert_eq!(overdue(&all[3..], 40_000, &D), None);
        assert_eq!(overdue(&all[3..], 41_000, &D), Some(LoopKind::Implement));
    }

    type Calls = Arc<Mutex<Vec<i32>>>;

    fn recorder() -> (Calls, Box<dyn Fn(i32) + Send>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        (calls, Box::new(move |code| c.lock().unwrap().push(code)))
    }

    fn now() -> i64 {
        1_000_000
    }

    fn mono() -> u64 {
        1_000_000_000
    }

    #[test]
    fn the_watchdog_calls_exit_70_and_records_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let store = Store::open(&db).unwrap();
        let slots = new_slots();
        slots.lock().unwrap()[crate::daemon::worker::slot(LoopKind::Merge)] =
            running(LoopKind::Merge, 0);
        let (calls, exit) = recorder();
        let handle = spawn_watchdog(
            db,
            slots,
            D,
            now,
            mono,
            Arc::new(AtomicBool::new(false)),
            exit,
        );
        handle.join().unwrap(); // it ends by itself after the exit
        assert_eq!(*calls.lock().unwrap(), vec![70]);
        assert_eq!(
            store
                .loop_state(LoopKind::Merge)
                .unwrap()
                .unwrap()
                .consecutive_timeouts,
            1
        );
    }

    #[test]
    fn the_watchdog_does_not_exit_for_a_run_within_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let _store = Store::open(&db).unwrap();
        let slots = new_slots();
        slots.lock().unwrap()[0] = running(LoopKind::Deploy, now());
        let (calls, exit) = recorder();
        let disarm = Arc::new(AtomicBool::new(false));
        let handle = spawn_watchdog(db, slots, D, now, mono, disarm.clone(), exit);
        std::thread::sleep(Duration::from_millis(1300)); // one full check has happened
        let began = Instant::now();
        disarm.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        assert!(
            began.elapsed() < Duration::from_millis(500),
            "disarm is prompt"
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_shutdown_stop_flag_does_not_disarm_the_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let _store = Store::open(&db).unwrap();
        let slots = new_slots();
        slots.lock().unwrap()[crate::daemon::worker::slot(LoopKind::Implement)] =
            running(LoopKind::Implement, 0);
        let shutdown_stop = Arc::new(AtomicBool::new(false));
        shutdown_stop.store(true, Ordering::SeqCst); // the first SIGTERM already arrived
        let (calls, exit) = recorder();
        let handle = spawn_watchdog(
            db,
            slots,
            D,
            now,
            mono,
            Arc::new(AtomicBool::new(false)),
            exit,
        );
        handle.join().unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![70],
            "a hung run during the drain is still killed"
        );
        assert!(shutdown_stop.load(Ordering::SeqCst));
    }
}
