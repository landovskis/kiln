//! The watchdog: a run that outlives its loop's deadline cannot be stopped from inside (it may be stuck in a
//! syscall), so the process records the timeout and exits; the service manager restarts it and that
//! product's loop, and no other, starts backed off.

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
        LoopKind::Plan => d.plan,
        LoopKind::Implement => d.implement,
        LoopKind::Ideate => d.ideate,
        LoopKind::Feature => d.feature,
        LoopKind::Explore => d.explore,
    }
}

/// The loop and product of the first run that has lasted longer than its loop's deadline. `mono_ms` is the monotonic clock now: the
/// age is measured on it, never on the wall clock, which jumps forward over a sleep and would fail a healthy run.
pub fn overdue(running: &[Running], mono_ms: u64, d: &Deadlines) -> Option<(LoopKind, String)> {
    running.iter().find(|r| mono_ms.saturating_sub(r.started_mono) / 1000 > deadline(r.kind, d)).map(|r| (r.kind, r.product.clone()))
}

/// Checks the slots every second. `disarm` ends the watchdog without an exit: it is a flag SEPARATE from the shutdown
/// stop flag, set only by tests and final teardown, never by the signal supervisor, so a hung run during the
/// shutdown drain is still killed. On an overdue run it records the timeout (so the next start is backed off), logs
/// the loop's and the product's names only, calls `exit(EXIT_DEADLINE)` once and ends.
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
                overdue(&guard, mono(), &d)
            };
            let Some((kind, product)) = overdue else { continue };
            // Record first so the next start is backed off; if that fails the exit still happens.
            let _ = Store::open(&db_path).and_then(|store| store.bump_timeouts(kind, &product, now()));
            eprintln!("kiln-runtime daemon: loop {} ({product}) exceeded its deadline; exiting", kind.name());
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

    const D: Deadlines = Deadlines { deploy: 10, merge: 20, intake: 30, plan: 35, implement: 40, ideate: 50, feature: 60, explore: 70 };

    /// The one unit of the tests that need no other.
    const UNIT: &str = "alpha";

    fn running(kind: LoopKind, started: i64) -> Running {
        running_for(kind, UNIT, started)
    }

    fn running_for(kind: LoopKind, product: &str, started: i64) -> Running {
        Running { kind, product: product.to_string(), started, started_mono: u64::try_from(started).unwrap_or(0) * 1000 }
    }

    fn late(kind: LoopKind) -> Option<(LoopKind, String)> {
        Some((kind, UNIT.to_string()))
    }

    #[test]
    fn a_run_past_its_deadline_is_overdue_and_one_within_is_not() {
        assert_eq!(overdue(&[running(LoopKind::Deploy, 100)], 111_000, &D), late(LoopKind::Deploy));
        assert_eq!(overdue(&[running(LoopKind::Deploy, 100)], 110_000, &D), None);
        assert_eq!(overdue(&[], 1_000_000_000, &D), None);
        assert_eq!(overdue(&[running(LoopKind::Deploy, 100)], 50_000, &D), None, "a clock that went back is not overdue");
        assert_eq!(
            overdue(&[Running { kind: LoopKind::Deploy, product: UNIT.to_string(), started: i64::MIN, started_mono: 0 }], u64::MAX, &D),
            late(LoopKind::Deploy),
            "no overflow"
        );
    }

    #[test]
    fn the_explore_loop_has_a_deadline_of_its_own() {
        assert_eq!(overdue(&[running(LoopKind::Explore, 100)], 170_000, &D), None);
        assert_eq!(overdue(&[running(LoopKind::Explore, 100)], 171_000, &D), late(LoopKind::Explore));
    }

    #[test]
    fn the_feature_loop_has_a_deadline_of_its_own() {
        assert_eq!(overdue(&[running(LoopKind::Feature, 100)], 160_000, &D), None);
        assert_eq!(overdue(&[running(LoopKind::Feature, 100)], 161_000, &D), late(LoopKind::Feature));
    }

    #[test]
    fn overdue_uses_monotonic_elapsed_not_wall_clock() {
        // The wall clock jumped 10 hours over a sleep; the monotonic clock says the run is 5 s old.
        let run = [Running { kind: LoopKind::Deploy, product: UNIT.to_string(), started: 1_000, started_mono: 100_000 }];
        assert_eq!(overdue(&run, 105_000, &D), None);
        // The same run judged by wall time (10 h later) would be far past its deadline: that is the bug this prevents.
        let wall_age = 36_000_i64;
        assert!(wall_age > i64::try_from(D.deploy).unwrap());
        assert_eq!(overdue(&run, 100_000 + 36_000_000, &D), late(LoopKind::Deploy), "and the same age on the monotonic clock is overdue");
    }

    #[test]
    fn a_run_past_its_deadline_on_the_monotonic_clock_is_overdue() {
        let run = [Running { kind: LoopKind::Deploy, product: UNIT.to_string(), started: 1_000, started_mono: 100_000 }];
        assert_eq!(overdue(&run, 110_000, &D), None, "exactly the deadline is not past it");
        assert_eq!(overdue(&run, 111_000, &D), late(LoopKind::Deploy));
    }

    #[test]
    fn the_overdue_check_uses_each_loops_own_deadline() {
        let all = [running(LoopKind::Deploy, 0), running(LoopKind::Merge, 0), running(LoopKind::Intake, 0), running(LoopKind::Implement, 0)];
        assert_eq!(overdue(&all, 10_000, &D), None);
        assert_eq!(overdue(&all, 11_000, &D), late(LoopKind::Deploy));
        assert_eq!(overdue(&all[1..], 20_000, &D), None);
        assert_eq!(overdue(&all[1..], 21_000, &D), late(LoopKind::Merge));
        assert_eq!(overdue(&all[2..], 31_000, &D), late(LoopKind::Intake));
        assert_eq!(overdue(&all[3..], 40_000, &D), None);
        assert_eq!(overdue(&all[3..], 41_000, &D), late(LoopKind::Implement));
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
        slots.lock().unwrap().push(running(LoopKind::Merge, 0));
        let (calls, exit) = recorder();
        let handle = spawn_watchdog(db, slots, D, now, mono, Arc::new(AtomicBool::new(false)), exit);
        handle.join().unwrap(); // it ends by itself after the exit
        assert_eq!(*calls.lock().unwrap(), vec![70]);
        assert_eq!(store.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap().consecutive_timeouts, 1);
    }

    #[test]
    fn a_timeout_is_recorded_against_the_overdue_product_alone() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let store = Store::open(&db).unwrap();
        let slots = new_slots();
        // Two runs of one loop: b's is within its deadline, a's is not.
        slots.lock().unwrap().extend([running_for(LoopKind::Merge, "b", now()), running_for(LoopKind::Merge, "a", 0)]);
        let (calls, exit) = recorder();
        spawn_watchdog(db, slots, D, now, mono, Arc::new(AtomicBool::new(false)), exit).join().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![70]);
        let a = store.loop_state(LoopKind::Merge, "a").unwrap().unwrap();
        assert_eq!(a.consecutive_timeouts, 1);
        assert!(a.backoff_until.is_some_and(|until| until > now()), "a starts backed off");
        assert_eq!(store.loop_state(LoopKind::Merge, "b").unwrap(), None, "b is not held back");
    }

    #[test]
    fn the_watchdog_does_not_exit_for_a_run_within_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let _store = Store::open(&db).unwrap();
        let slots = new_slots();
        slots.lock().unwrap().push(running(LoopKind::Deploy, now()));
        let (calls, exit) = recorder();
        let disarm = Arc::new(AtomicBool::new(false));
        let handle = spawn_watchdog(db, slots, D, now, mono, disarm.clone(), exit);
        std::thread::sleep(Duration::from_millis(1300)); // one full check has happened
        let began = Instant::now();
        disarm.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        assert!(began.elapsed() < Duration::from_millis(500), "disarm is prompt");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_shutdown_stop_flag_does_not_disarm_the_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let _store = Store::open(&db).unwrap();
        let slots = new_slots();
        slots.lock().unwrap().push(running(LoopKind::Implement, 0));
        let shutdown_stop = Arc::new(AtomicBool::new(false));
        shutdown_stop.store(true, Ordering::SeqCst); // the first SIGTERM already arrived
        let (calls, exit) = recorder();
        let handle = spawn_watchdog(db, slots, D, now, mono, Arc::new(AtomicBool::new(false)), exit);
        handle.join().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![70], "a hung run during the drain is still killed");
        assert!(shutdown_stop.load(Ordering::SeqCst));
    }
}
