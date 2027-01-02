//! The daemon's scheduler: the sweep that wakes every loop whole for every unit (a product), at start-up, every `sweep_secs`, and at once when
//! the machine wakes from sleep. The sweep is the safety net under the webhooks: a missed or dropped delivery is
//! made up at the next one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiln_core::wake::{Reason, Wake, Window, sweep_due, woke_from_sleep};

use crate::config::daemon::DaemonConfig;
use crate::daemon::units::UnitLoop;
use crate::daemon::worker::Notify;
use crate::store::{Store, StoreError};

/// The two clocks the scheduler reads. Tests set both by hand.
pub trait Clock: Send + Sync {
    /// Wall-clock seconds since the Unix epoch.
    fn wall(&self) -> i64;
    /// Milliseconds on a monotonic clock that does not count system sleep.
    fn mono_ms(&self) -> u64;
    /// Both readings as one pair. The scheduler uses this, so a clock that can read them together never shows it
    /// a wall time and a monotonic time from different moments.
    fn now_pair(&self) -> (i64, u64) {
        (self.wall(), self.mono_ms())
    }
}

/// The real clocks. `Instant` is the monotonic clock that does not advance while the machine sleeps (on macOS it
/// counts uptime, not sleep; on Linux `CLOCK_MONOTONIC` stops during suspend). That is exactly what
/// `woke_from_sleep` needs: after a sleep the wall clock has moved on and this one has not.
pub struct SystemClock {
    start: std::time::Instant,
}

impl SystemClock {
    pub fn new() -> SystemClock {
        SystemClock { start: std::time::Instant::now() }
    }
}

impl Clock for SystemClock {
    fn wall(&self) -> i64 {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        i64::try_from(secs).unwrap_or(i64::MAX)
    }

    fn mono_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Queues one whole-loop wake (no project, no issue) for each loop and unit in `loops`, and records each sweep's time.
pub fn sweep(store: &Store, loops: &[UnitLoop], now: i64, w: Window, reason: Reason) -> Result<(), StoreError> {
    for (kind, unit) in loops {
        store.enqueue(Wake { kind: *kind, project: None, issue: None, product: unit.clone(), reason }, now, w)?;
        store.record_sweep(*kind, unit, now)?;
    }
    Ok(())
}

/// How often the scheduler looks at the clocks; also the longest a stop waits.
const TICK: Duration = Duration::from_secs(1);
/// How long it rests after a store error.
const ERROR_PAUSE: Duration = Duration::from_secs(5);
/// Wall time the monotonic clock may lag by before a gap counts as a sleep.
const SLEEP_SLACK_SECS: u64 = 60;

/// Starts the scheduler thread. It has its own database connection and runs until `stop` is set.
pub fn spawn_scheduler(
    db_path: PathBuf,
    loops: Vec<UnitLoop>,
    cfg: DaemonConfig,
    clock: Arc<dyn Clock>,
    notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let mut distinct: Vec<UnitLoop> = Vec::new();
    for k in loops {
        if !distinct.contains(&k) {
            distinct.push(k);
        }
    }
    std::thread::spawn(move || schedule(&db_path, &distinct, &cfg, &*clock, &notify, &stop))
}

fn schedule(db_path: &Path, loops: &[UnitLoop], cfg: &DaemonConfig, clock: &dyn Clock, notify: &Notify, stop: &AtomicBool) {
    let window = Window { delay: i64::try_from(cfg.merge_window_secs).unwrap_or(i64::MAX), cap: i64::try_from(cfg.merge_window_cap_secs).unwrap_or(i64::MAX) };
    let mut store: Option<Store> = None;
    let mut started = false;
    let mut prev = clock.now_pair();
    let mut heartbeat = None;
    while !stop.load(Ordering::SeqCst) {
        let Some(s) = &store else {
            match Store::open(db_path) {
                Ok(s) => store = Some(s),
                Err(e) => fail(loops, &e, stop),
            }
            continue;
        };
        let now = clock.now_pair();
        let result = if started { tick(s, loops, cfg, now, prev, window) } else { sweep(s, loops, now.0, window, Reason::Start).map(|()| true) };
        match result {
            Ok(swept) => {
                if swept {
                    notify.notify();
                }
                if heartbeat.is_none_or(|last| now.0.abs_diff(last) >= 15) {
                    match s.set_daemon_meta("heartbeat_at", &now.0.to_string()) {
                        Ok(()) => heartbeat = Some(now.0),
                        Err(e) => eprintln!("kiln: could not record heartbeat: {e}"),
                    }
                }
                started = true;
                prev = now; // a failed tick leaves it, so the next one still sees the sleep
                pause(stop, TICK);
            }
            Err(e) => {
                // A sweep that failed part-way still queued some rows; tell the workers.
                notify.notify();
                fail(loops, &e, stop);
            }
        }
    }
}

/// Logs a store error (the loops' and their units' names and the store's own message, never a wake-up's contents) and rests.
fn fail(loops: &[UnitLoop], e: &StoreError, stop: &AtomicBool) {
    let names: Vec<String> = loops.iter().map(|(kind, unit)| format!("{} ({unit})", kind.name())).collect();
    eprintln!("kiln-runtime daemon: the scheduler hit a store error (loops: {}): {e}", names.join(", "));
    pause(stop, ERROR_PAUSE);
}

/// One look at the clocks (`now` and `prev` are wall seconds and monotonic milliseconds): a wake from sleep sweeps
/// every loop of every unit; otherwise each one whose own sweep is due is swept alone. Whether anything was queued.
fn tick(store: &Store, loops: &[UnitLoop], cfg: &DaemonConfig, now: (i64, u64), prev: (i64, u64), window: Window) -> Result<bool, StoreError> {
    if woke_from_sleep(prev.0, prev.1, now.0, now.1, SLEEP_SLACK_SECS) {
        sweep(store, loops, now.0, window, Reason::Sweep)?;
        return Ok(true);
    }
    let mut swept = false;
    for one in loops {
        if sweep_due(store.last_sweep(one.0, &one.1)?, now.0, cfg.sweep_secs) {
            sweep(store, std::slice::from_ref(one), now.0, window, Reason::Sweep)?;
            swept = true;
        }
    }
    Ok(swept)
}

/// Sleeps up to `total`, in short steps so a stop is noticed.
fn pause(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(100);
    let mut slept = Duration::ZERO;
    while slept < total && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(step);
        slept += step;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use kiln_core::wake::LoopKind;

    use super::*;
    use crate::daemon::units::every_loop;
    use crate::daemon::worker::product_worker::spawn_workers;
    use crate::daemon::worker::{InFlight, Runner, new_slots};
    use crate::loops::LoopOutcome;

    /// The one unit of the tests that need no other.
    const UNIT: &str = "alpha";

    const NOW: Window = Window { delay: 0, cap: 0 };

    /// Wall and monotonic time under one lock, so a tick never sees one moved without the other.
    struct FakeClock(Mutex<(i64, u64)>);

    impl FakeClock {
        fn new(wall: i64) -> Arc<FakeClock> {
            Arc::new(FakeClock(Mutex::new((wall, 0))))
        }

        /// Time passes normally: both clocks move.
        fn advance(&self, secs: i64) {
            let mut t = self.0.lock().unwrap();
            t.0 += secs;
            t.1 += u64::try_from(secs).unwrap() * 1000;
        }

        /// The machine slept: only the wall clock moves.
        fn sleep(&self, secs: i64) {
            self.0.lock().unwrap().0 += secs;
        }
    }

    impl Clock for FakeClock {
        fn wall(&self) -> i64 {
            self.0.lock().unwrap().0
        }

        fn mono_ms(&self) -> u64 {
            self.0.lock().unwrap().1
        }

        fn now_pair(&self) -> (i64, u64) {
            *self.0.lock().unwrap()
        }
    }

    fn open() -> (tempfile::TempDir, PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let store = Store::open(&path).unwrap();
        (dir, path, store)
    }

    fn cfg() -> DaemonConfig {
        DaemonConfig { merge_window_secs: 0, merge_window_cap_secs: 0, ..DaemonConfig::default() }
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct Running {
        handle: JoinHandle<()>,
        stop: Arc<AtomicBool>,
        notify: Arc<Notify>,
    }

    impl Running {
        fn start(path: &std::path::Path, loops: &[LoopKind], clock: Arc<dyn Clock>) -> Running {
            Running::start_units(path, loops, &[UNIT], clock)
        }

        fn start_units(path: &std::path::Path, loops: &[LoopKind], unit_names: &[&str], clock: Arc<dyn Clock>) -> Running {
            let (stop, notify) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
            let handle = spawn_scheduler(path.to_path_buf(), every_loop(loops, unit_names), cfg(), clock, notify.clone(), stop.clone());
            Running { handle, stop, notify }
        }

        fn stop(self) {
            self.stop.store(true, Ordering::SeqCst);
            self.handle.join().unwrap();
        }
    }

    #[test]
    fn sweep_enqueues_one_whole_loop_row_per_eligible_loop() {
        let (_d, _p, s) = open();
        sweep(&s, &every_loop(&[LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake], &[UNIT]), 100, NOW, Reason::Sweep).unwrap();
        for kind in [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake] {
            let (_, wake) = s.take_due(kind, UNIT, 100).unwrap().unwrap_or_else(|| panic!("no row for {}", kind.name()));
            assert_eq!(wake, Wake { kind, project: None, issue: None, product: UNIT.to_string(), reason: Reason::Sweep });
            assert!(s.take_due(kind, UNIT, 100).unwrap().is_none(), "one row per loop");
            assert_eq!(s.last_sweep(kind, UNIT).unwrap(), Some(100));
        }
        assert!(s.take_due(LoopKind::Implement, UNIT, 100).unwrap().is_none());
        assert_eq!(s.last_sweep(LoopKind::Implement, UNIT).unwrap(), None);
    }

    #[test]
    fn the_scheduler_queues_one_whole_loop_wake_per_loop_and_product() {
        let (_d, path, s) = open();
        let loops = [LoopKind::Merge, LoopKind::Intake];
        let (stop, notify) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let handle = spawn_scheduler(path, every_loop(&loops, &["a", "b"]), cfg(), FakeClock::new(5000), notify.clone(), stop.clone());
        wait_until("the start-up sweep", || notify.epoch() >= 1);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        for kind in loops {
            for product in ["a", "b"] {
                let (_, wake) = s.take_due(kind, product, 5000).unwrap().unwrap_or_else(|| panic!("no {} row for {product}", kind.name()));
                assert_eq!(wake, Wake { kind, project: None, issue: None, product: product.to_string(), reason: Reason::Start });
                assert!(s.take_due(kind, product, 5000).unwrap().is_none(), "one row per loop and product");
            }
        }
    }

    #[test]
    fn last_sweep_is_kept_per_product() {
        let (_d, _p, s) = open();
        let cfg = cfg(); // a sweep is due after 600 s
        s.record_sweep(LoopKind::Merge, "a", 1000).unwrap();
        s.record_sweep(LoopKind::Merge, "b", 1650).unwrap();
        // b first: a check that read only the first unit's sweep would find nothing due.
        let swept = tick(&s, &every_loop(&[LoopKind::Merge], &["b", "a"]), &cfg, (1700, 1000), (1699, 0), NOW).unwrap();
        assert!(swept);
        assert_eq!(s.last_sweep(LoopKind::Merge, "a").unwrap(), Some(1700));
        assert_eq!(s.last_sweep(LoopKind::Merge, "b").unwrap(), Some(1650), "b was swept 50 s ago");
        assert!(s.take_due(LoopKind::Merge, "a", 1700).unwrap().is_some());
        assert!(s.take_due(LoopKind::Merge, "b", 1700).unwrap().is_none());
    }

    #[test]
    fn a_second_sweep_merges_into_the_queued_row() {
        let (_d, _p, s) = open();
        sweep(&s, &every_loop(&[LoopKind::Intake], &[UNIT]), 100, Window { delay: 3, cap: 30 }, Reason::Start).unwrap();
        sweep(&s, &every_loop(&[LoopKind::Intake], &[UNIT]), 110, Window { delay: 3, cap: 30 }, Reason::Sweep).unwrap();
        assert!(s.take_due(LoopKind::Intake, UNIT, 1000).unwrap().is_some());
        assert!(s.take_due(LoopKind::Intake, UNIT, 1000).unwrap().is_none(), "no duplicate row");
        assert_eq!(s.last_sweep(LoopKind::Intake, UNIT).unwrap(), Some(110));
    }

    #[test]
    fn a_sweep_at_start_up_runs_with_an_empty_queue() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(5000);
        let r = Running::start(&path, &[LoopKind::Merge, LoopKind::Intake], clock);
        wait_until("the start-up sweep", || s.last_sweep(LoopKind::Intake, UNIT).unwrap().is_some() && s.last_sweep(LoopKind::Merge, UNIT).unwrap().is_some());
        assert_eq!(s.last_sweep(LoopKind::Merge, UNIT).unwrap(), Some(5000));
        wait_until("the workers were told", || r.notify.epoch() >= 1);
        r.stop();
        let (_, wake) = s.take_due(LoopKind::Intake, UNIT, 5000).unwrap().unwrap();
        assert_eq!(wake.reason, Reason::Start);
        assert!(s.take_due(LoopKind::Merge, UNIT, 5000).unwrap().is_some());
    }

    #[test]
    fn the_scheduler_never_enqueues_for_a_loop_not_in_the_list() {
        let (_d, path, s) = open();
        let r = Running::start(&path, &[LoopKind::Merge], FakeClock::new(5000));
        wait_until("the start-up sweep", || s.last_sweep(LoopKind::Merge, UNIT).unwrap().is_some());
        std::thread::sleep(Duration::from_millis(1300)); // at least one tick
        r.stop();
        for kind in [LoopKind::Deploy, LoopKind::Intake, LoopKind::Implement] {
            assert!(s.take_due(kind, UNIT, 1_000_000).unwrap().is_none(), "{} was enqueued", kind.name());
            assert_eq!(s.last_sweep(kind, UNIT).unwrap(), None);
        }
    }

    #[test]
    fn the_heartbeat_advances_between_sweeps() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(1000);
        let r = Running::start(&path, &[LoopKind::Merge], clock.clone());
        let beat = || s.get_daemon_meta("heartbeat_at").unwrap();
        wait_until("initial heartbeat", || beat().as_deref() == Some("1000"));
        clock.advance(15);
        wait_until("next heartbeat", || beat().as_deref() == Some("1015"));
        assert_eq!(s.last_sweep(LoopKind::Merge, UNIT).unwrap(), Some(1000));
        r.stop();
    }

    #[test]
    fn a_wake_from_sleep_triggers_an_immediate_sweep() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(1000);
        let r = Running::start(&path, &[LoopKind::Merge], clock.clone());
        wait_until("the start-up sweep", || s.last_sweep(LoopKind::Merge, UNIT).unwrap() == Some(1000));
        let (_, first) = s.take_due(LoopKind::Merge, UNIT, 1000).unwrap().unwrap();
        assert_eq!(first.reason, Reason::Start);
        // 300 s of wall time with no monotonic time: past the 60 s slack, short of the 600 s interval.
        clock.sleep(300);
        wait_until("the wake sweep", || s.last_sweep(LoopKind::Merge, UNIT).unwrap() == Some(1300));
        r.stop();
        let (_, woken) = s.take_due(LoopKind::Merge, UNIT, 1300).unwrap().unwrap();
        assert_eq!(woken.reason, Reason::Sweep);
    }

    #[test]
    fn a_wake_from_sleep_sweeps_every_unit() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(1000);
        let r = Running::start_units(&path, &[LoopKind::Merge], &["alpha", "beta"], clock.clone());
        for unit in ["alpha", "beta"] {
            wait_until("the start-up sweep", || s.last_sweep(LoopKind::Merge, unit).unwrap() == Some(1000));
        }
        // 300 s of wall time with no monotonic time: past the 60 s slack, short of the 600 s interval.
        clock.sleep(300);
        for unit in ["alpha", "beta"] {
            wait_until("the wake sweep", || s.last_sweep(LoopKind::Merge, unit).unwrap() == Some(1300));
        }
        r.stop();
        for unit in ["alpha", "beta"] {
            let (_, first) = s.take_due(LoopKind::Merge, unit, 1300).unwrap().unwrap();
            assert_eq!(first.reason, Reason::Start, "{unit}'s start-up wake, merged with the sweep's, keeps its first reason");
        }
    }

    #[test]
    fn one_wake_from_sleep_sweeps_once_not_every_tick() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(1000);
        let r = Running::start(&path, &[LoopKind::Merge], clock.clone());
        wait_until("the start-up sweep", || r.notify.epoch() >= 1);
        clock.sleep(300);
        wait_until("the wake sweep", || r.notify.epoch() >= 2 && s.last_sweep(LoopKind::Merge, UNIT).unwrap() == Some(1300));
        std::thread::sleep(Duration::from_millis(3500)); // several ticks with the clocks steady
        assert_eq!(r.notify.epoch(), 2, "start-up and the one wake, nothing since");
        r.stop();
    }

    #[test]
    fn a_loop_with_an_old_sweep_is_swept_alone() {
        let (_d, path, s) = open();
        let clock = FakeClock::new(1000);
        let r = Running::start(&path, &[LoopKind::Merge, LoopKind::Intake], clock.clone());
        wait_until("the start-up sweep", || {
            s.last_sweep(LoopKind::Merge, UNIT).unwrap() == Some(1000) && s.last_sweep(LoopKind::Intake, UNIT).unwrap() == Some(1000)
        });
        s.record_sweep(LoopKind::Intake, UNIT, 1650).unwrap(); // another sweep of intake just ran
        clock.advance(700);
        wait_until("merge's sweep", || s.last_sweep(LoopKind::Merge, UNIT).unwrap() == Some(1700));
        assert_eq!(s.last_sweep(LoopKind::Intake, UNIT).unwrap(), Some(1650), "intake was swept 50 s ago");
        r.stop();
    }

    #[test]
    fn stop_ends_the_scheduler_promptly() {
        let (_d, path, s) = open();
        let r = Running::start(&path, &[LoopKind::Merge], FakeClock::new(1000));
        wait_until("the start-up sweep", || s.last_sweep(LoopKind::Merge, UNIT).unwrap().is_some());
        let start = Instant::now();
        r.stop();
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    }

    type Call = (LoopKind, Option<String>, Option<String>);

    struct Recorder(Mutex<Vec<Call>>);

    impl Runner for Recorder {
        fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
            self.0.lock().unwrap().push((kind, wake.project.clone(), wake.issue.clone()));
            LoopOutcome::Ok { changed: false }
        }
    }

    fn real_now() -> i64 {
        i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).unwrap()
    }

    #[test]
    fn the_sweep_alone_moves_a_fake_issue_through_a_pass() {
        let (_d, path, _s) = open();
        let loops = [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake];
        let runner = Arc::new(Recorder(Mutex::new(Vec::new())));
        let (stop, notify) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let workers = spawn_workers(
            path.clone(),
            &every_loop(&loops, &[UNIT]),
            runner.clone(),
            cfg(),
            notify.clone(),
            stop.clone(),
            new_slots(),
            InFlight::new(),
            real_now,
            crate::daemon::worker::real_mono_ms,
        );
        let scheduler = spawn_scheduler(path, every_loop(&loops, &[UNIT]), cfg(), Arc::new(SystemClock::new()), notify.clone(), stop.clone());

        wait_until("a run of every loop", || runner.0.lock().unwrap().len() >= 3);
        std::thread::sleep(Duration::from_millis(1300)); // a tick or more: no second sweep is due
        stop.store(true, Ordering::SeqCst);
        notify.notify();
        scheduler.join().unwrap();
        for w in workers {
            w.join().unwrap();
        }
        let mut ran = runner.0.lock().unwrap().clone();
        ran.sort_by_key(|(k, _, _)| k.name());
        assert_eq!(ran, [(LoopKind::Deploy, None, None), (LoopKind::Intake, None, None), (LoopKind::Merge, None, None)]);
    }

    #[test]
    fn the_system_clock_reads_real_time() {
        let c = SystemClock::new();
        assert!((c.wall() - real_now()).abs() <= 1);
        let a = c.mono_ms();
        std::thread::sleep(Duration::from_millis(20));
        assert!(c.mono_ms() >= a + 15);
    }
}
