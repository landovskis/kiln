//! The daemon's workers: one thread for each loop the daemon owns and each unit (a product), taking the oldest due row
//! of its loop and product from the queue and running it, so a slow product holds up no other. A panic in a run is
//! contained and backs that product's loop off; a busy lock puts the row back.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use kiln_core::wake::{LoopKind, Wake};

use crate::config::daemon::DaemonConfig;
use crate::loops::LoopOutcome;
use crate::store::loops::Recorded;
use crate::store::{Store, StoreError};

/// Runs one wake-up of a loop. The real one maps to the `run_*_loop` functions; tests script it.
pub trait Runner: Send + Sync {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome;
}

/// A run in progress, for the watchdog: which loop, for which product, and when it began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub kind: LoopKind,
    pub product: String,
    /// Wall-clock seconds when it began (for status and records).
    pub started: i64,
    /// Milliseconds on the monotonic clock when it began. The watchdog judges the deadline on this, because the wall
    /// clock jumps when the machine sleeps and a healthy run would look overdue.
    pub started_mono: u64,
}

/// The real monotonic clock in milliseconds: it does not count system sleep (see `scheduler::SystemClock`).
pub fn real_mono_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    u64::try_from(START.get_or_init(std::time::Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// How many worker attempts are in flight, from before a row is taken until its outcome is written. The shutdown
/// supervisor exits only when this is zero, so the process never stops between taking a row and finishing it.
#[derive(Debug, Clone, Default)]
pub struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    pub fn new() -> InFlight {
        InFlight::default()
    }

    /// Counts one attempt until the guard is dropped (also when unwinding).
    pub fn guard(&self) -> InFlightGuard {
        self.0.fetch_add(1, Ordering::SeqCst);
        InFlightGuard(self.0.clone())
    }

    pub fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The runs in progress: at most one for each loop and product, present only while it runs.
pub type Slots = Arc<Mutex<Vec<Running>>>;

pub fn new_slots() -> Slots {
    Slots::default()
}

/// Wakes idle workers: the receiver and the scheduler `notify`, workers `wait_since` (with a timeout as the
/// fallback). An epoch counter, not a flag: every waiter sees every notification, and none is lost while a worker
/// is busy running.
pub struct Notify {
    epoch: Mutex<u64>,
    cv: Condvar,
}

impl Notify {
    pub fn new() -> Notify {
        Notify { epoch: Mutex::new(0), cv: Condvar::new() }
    }

    pub fn notify(&self) {
        *lock(&self.epoch) += 1;
        self.cv.notify_all();
    }

    /// The number of notifications so far. A worker reads it before it looks at the queue.
    pub fn epoch(&self) -> u64 {
        *lock(&self.epoch)
    }

    /// Returns at once when the epoch is already past `seen`; otherwise waits for a notification or `timeout`.
    /// Returns the current epoch, to pass as `seen` next time.
    pub fn wait_since(&self, seen: u64, timeout: Duration) -> u64 {
        let guard = lock(&self.epoch);
        let (guard, _) = self.cv.wait_timeout_while(guard, timeout, |epoch| *epoch <= seen).unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

/// What one `run_one` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran {
    /// No row was due.
    Idle,
    /// A row ran and finished (the loop's own errors are `Failed`).
    Done,
    Failed,
    /// The run panicked; the product's loop is backed off.
    Panicked,
    /// The loop's lock was busy; the row was put back (or dropped after too many tries).
    Busy,
    /// The product's loop is backed off; no row was taken.
    BackedOff,
}

/// The log line for a wake-up dropped because the product's loop lock stayed busy.
fn lock_busy_line(kind: LoopKind, product: &str, tries: u32) -> String {
    format!("kiln-runtime daemon: the {} loop ({product}) found its lock busy; its wake-up was dropped after {tries} tries", kind.name())
}

/// The log line for a store error in a product's worker. The text names the store, never a wake-up's contents.
fn store_error_line(kind: LoopKind, product: &str, e: &StoreError) -> String {
    format!("kiln-runtime daemon: the {} loop ({product}) worker hit a store error: {e}", kind.name())
}

/// Takes the oldest due row of `kind` for `product` and runs it. `now` is when the attempt starts; `clock` gives the
/// time a run ended. While that product's loop is backed off no row is taken; another product's back-off is not looked
/// at. A panic in the run is caught; its payload is dropped unread, so nothing the run held reaches the store or a log.
/// The panicked row is finished, not requeued: the same wake would panic again, and the sweep brings the work back once
/// the back-off ends.
#[allow(clippy::too_many_arguments)]
pub fn run_one(
    store: &Store,
    runner: &dyn Runner,
    kind: LoopKind,
    product: &str,
    now: i64,
    cfg: &DaemonConfig,
    slots: &Slots,
    inflight: &InFlight,
    clock: &dyn Fn() -> i64,
    mono_ms: u64,
) -> Result<Ran, StoreError> {
    // Held over the whole attempt: from before the row is taken until its outcome is written (or an error returns).
    let _attempt = inflight.guard();
    if store.loop_state(kind, product)?.and_then(|s| s.backoff_until).is_some_and(|until| until > now) {
        return Ok(Ran::BackedOff);
    }
    let Some((id, wake)) = store.take_due(kind, product, now)? else {
        return Ok(Ran::Idle);
    };
    store.record_run_start(kind, product, now)?;
    lock(slots).push(Running { kind, product: product.to_string(), started: now, started_mono: mono_ms });
    let result = catch_unwind(AssertUnwindSafe(|| runner.run(kind, &wake)));
    lock(slots).retain(|r| !(r.kind == kind && r.product == product));
    let ended = clock();
    match result {
        Ok(LoopOutcome::Ok { .. }) => {
            store.record_run_end(kind, product, ended, Recorded::Ok)?;
            store.finish(id, ended)?;
            Ok(Ran::Done)
        }
        Ok(LoopOutcome::Errors { .. }) => {
            store.record_run_end(kind, product, ended, Recorded::Errors)?;
            store.finish(id, ended)?;
            Ok(Ran::Failed)
        }
        Ok(LoopOutcome::Refused(_)) => {
            store.record_run_end(kind, product, ended, Recorded::Refused)?;
            store.finish(id, ended)?;
            Ok(Ran::Done)
        }
        Ok(LoopOutcome::LockBusy) => {
            store.record_run_end(kind, product, ended, Recorded::LockBusy)?;
            if !store.requeue_busy(id, ended, cfg.lock_retry_secs, cfg.lock_retry_max)? {
                eprintln!("{}", lock_busy_line(kind, product, cfg.lock_retry_max));
            }
            Ok(Ran::Busy)
        }
        Err(_) => {
            store.record_run_end(kind, product, ended, Recorded::Panic)?;
            store.finish(id, ended)?;
            Ok(Ran::Panicked)
        }
    }
}

/// How long a worker rests after a store error, and between polls of an empty queue.
const ERROR_PAUSE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(1);

/// Starts one worker thread for each distinct pair of a kind in `kinds` and a unit in `units`; a kind or unit not listed
/// has no worker, so its rows are never taken, and one listed twice still has one, so a product's loop never overlaps
/// itself. Each worker has its own database connection and runs until `stop` is set.
#[allow(clippy::too_many_arguments)]
pub fn spawn_workers(
    db_path: PathBuf,
    kinds: &[LoopKind],
    units: &[String],
    runner: Arc<dyn Runner>,
    cfg: DaemonConfig,
    notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
    slots: Slots,
    inflight: InFlight,
    now: fn() -> i64,
    mono: fn() -> u64,
) -> Vec<JoinHandle<()>> {
    let mut distinct: Vec<(LoopKind, &String)> = Vec::new();
    for pair in kinds.iter().flat_map(|&kind| units.iter().map(move |unit| (kind, unit))) {
        if !distinct.contains(&pair) {
            distinct.push(pair);
        }
    }
    distinct
        .into_iter()
        .map(|(kind, unit)| {
            let unit = unit.clone();
            let (db_path, runner, cfg, notify, stop, slots, inflight) =
                (db_path.clone(), runner.clone(), cfg.clone(), notify.clone(), stop.clone(), slots.clone(), inflight.clone());
            std::thread::spawn(move || work(&db_path, kind, &unit, &*runner, &cfg, &notify, &stop, &slots, &inflight, now, mono))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn work(
    db_path: &std::path::Path,
    kind: LoopKind,
    unit: &str,
    runner: &dyn Runner,
    cfg: &DaemonConfig,
    notify: &Notify,
    stop: &AtomicBool,
    slots: &Slots,
    inflight: &InFlight,
    now: fn() -> i64,
    mono: fn() -> u64,
) {
    let mut store: Option<Store> = None;
    loop {
        // Counted before `stop` is read: the supervisor sets `stop` and then reads the count, so a worker that saw
        // `stop` unset is already counted when the supervisor looks.
        let attempt = inflight.guard();
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // Read before the queue is looked at: a notify that lands during a run makes the next wait return at once.
        let seen = notify.epoch();
        let result = match &store {
            Some(s) => run_one(s, runner, kind, unit, now(), cfg, slots, inflight, &now, mono()),
            None => match Store::open(db_path) {
                Ok(s) => {
                    store = Some(s);
                    continue;
                }
                Err(e) => Err(e),
            },
        };
        drop(attempt);
        match result {
            Ok(Ran::Idle | Ran::BackedOff) => {
                notify.wait_since(seen, POLL);
            }
            Ok(_) => {}
            Err(e) => {
                // The error text names the store, never a wake-up's contents.
                eprintln!("{}", store_error_line(kind, unit, &e));
                pause(stop, ERROR_PAUSE);
            }
        }
    }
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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use kiln_core::wake::{Reason, Window};

    use super::*;

    type Script = dyn Fn(LoopKind, &Wake) -> LoopOutcome + Send + Sync;

    struct Fake(Box<Script>);

    impl Runner for Fake {
        fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
            (self.0)(kind, wake)
        }
    }

    fn fake(f: impl Fn(LoopKind, &Wake) -> LoopOutcome + Send + Sync + 'static) -> Fake {
        Fake(Box::new(f))
    }

    /// The one unit of the tests that need no other.
    const UNIT: &str = "alpha";

    const NOW_WINDOW: Window = Window { delay: 0, cap: 0 };

    fn open() -> (tempfile::TempDir, PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.db");
        let store = Store::open(&path).unwrap();
        (dir, path, store)
    }

    fn wake(kind: LoopKind, project: Option<&str>) -> Wake {
        Wake { kind, project: project.map(String::from), issue: None, product: UNIT.to_string(), reason: Reason::Sweep }
    }

    fn enqueue(store: &Store, kind: LoopKind, project: Option<&str>, now: i64) {
        store.enqueue(wake(kind, project), now, NOW_WINDOW).unwrap();
    }

    fn enqueue_for(store: &Store, kind: LoopKind, product: &str, now: i64) {
        store.enqueue(Wake { product: product.to_string(), ..wake(kind, None) }, now, NOW_WINDOW).unwrap();
    }

    fn queued(store: &Store, kind: LoopKind, now: i64) -> bool {
        // take_due marks the row taken, so this is only for the end of a test.
        store.take_due(kind, UNIT, now).unwrap().is_some()
    }

    fn step(store: &Store, r: &dyn Runner, kind: LoopKind, now: i64, slots: &Slots) -> Ran {
        step_for(store, r, kind, UNIT, now, slots)
    }

    fn step_for(store: &Store, r: &dyn Runner, kind: LoopKind, product: &str, now: i64, slots: &Slots) -> Ran {
        run_one(store, r, kind, product, now, &DaemonConfig::default(), slots, &InFlight::new(), &|| now, 7).unwrap()
    }

    fn real_now() -> i64 {
        i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap()
    }

    #[test]
    fn an_idle_queue_returns_idle() {
        let (_d, _p, s) = open();
        let r = fake(|_, _| panic!("no row, no run"));
        assert_eq!(step(&s, &r, LoopKind::Merge, 100, &new_slots()), Ran::Idle);
        assert_eq!(s.loop_state(LoopKind::Merge, UNIT).unwrap(), None);
    }

    #[test]
    fn outcomes_map_to_ran_and_finish_the_row() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        let cases = [
            (LoopOutcome::Ok { changed: true }, Ran::Done, "ok"),
            (LoopOutcome::Errors { changed: false }, Ran::Failed, "errors"),
            (LoopOutcome::Refused("no".into()), Ran::Done, "refused"),
        ];
        for (i, (outcome, ran, word)) in cases.into_iter().enumerate() {
            let now = 100 + i64::try_from(i).unwrap();
            enqueue(&s, LoopKind::Merge, None, now);
            let r = fake(move |_, _| outcome.clone());
            assert_eq!(step(&s, &r, LoopKind::Merge, now, &slots), ran);
            let st = s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap();
            assert_eq!((st.last_outcome.as_deref(), st.last_run_started, st.last_run_ended, st.backoff_until), (Some(word), Some(now), Some(now), None));
            assert!(!queued(&s, LoopKind::Merge, now + 1000), "the row is finished");
        }
    }

    #[test]
    fn the_slot_is_set_while_a_run_is_in_progress_and_cleared_after() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        enqueue(&s, LoopKind::Intake, Some("p"), 50);
        let seen = Arc::new(Mutex::new(None));
        let (seen2, slots2) = (seen.clone(), slots.clone());
        let r = fake(move |_, _| {
            *lock(&seen2) = Some(lock(&slots2).clone());
            LoopOutcome::Ok { changed: false }
        });
        step(&s, &r, LoopKind::Intake, 50, &slots);
        assert_eq!(*lock(&seen), Some(vec![Running { kind: LoopKind::Intake, product: UNIT.to_string(), started: 50, started_mono: 7 }]));
        assert!(lock(&slots).is_empty());
    }

    #[test]
    fn a_panic_is_recorded_and_other_loops_still_run() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        enqueue(&s, LoopKind::Merge, None, 100);
        enqueue(&s, LoopKind::Deploy, None, 100);
        let r = fake(|kind, _| if kind == LoopKind::Merge { panic!("boom") } else { LoopOutcome::Ok { changed: true } });

        assert_eq!(step(&s, &r, LoopKind::Merge, 100, &slots), Ran::Panicked);
        let st = s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap();
        assert_eq!((st.consecutive_panics, st.last_outcome.as_deref(), st.backoff_until), (1, Some("panic"), Some(160)));
        assert!(lock(&slots).is_empty(), "a panic clears the slot");
        assert!(!queued(&s, LoopKind::Merge, 10_000), "the panicked row is not requeued");

        assert_eq!(step(&s, &r, LoopKind::Deploy, 100, &slots), Ran::Done);
        assert_eq!(s.loop_state(LoopKind::Deploy, UNIT).unwrap().unwrap().last_outcome.as_deref(), Some("ok"));
    }

    #[test]
    fn a_panic_backs_off_only_its_own_product() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        let r = fake(|_, wake| if wake.product == "a" { panic!("boom") } else { LoopOutcome::Ok { changed: true } });
        enqueue_for(&s, LoopKind::Merge, "a", 100);
        enqueue_for(&s, LoopKind::Merge, "b", 100);
        assert_eq!(step_for(&s, &r, LoopKind::Merge, "a", 100, &slots), Ran::Panicked);

        enqueue_for(&s, LoopKind::Merge, "a", 101);
        assert_eq!(step_for(&s, &r, LoopKind::Merge, "a", 101, &slots), Ran::BackedOff);
        assert_eq!(step_for(&s, &r, LoopKind::Merge, "b", 101, &slots), Ran::Done, "b runs while a is backed off");

        let state = |product| s.loop_state(LoopKind::Merge, product).unwrap().unwrap();
        assert_eq!((state("a").consecutive_panics, state("a").backoff_until), (1, Some(160)));
        assert_eq!((state("b").consecutive_panics, state("b").backoff_until, state("b").last_outcome.as_deref()), (0, None, Some("ok")));
    }

    #[test]
    fn backoff_doubles_to_ten_minutes_and_resets_on_success() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        let panics = Arc::new(AtomicBool::new(true));
        let p2 = panics.clone();
        let r = fake(move |_, _| if p2.load(Ordering::SeqCst) { panic!("x") } else { LoopOutcome::Ok { changed: false } });

        let mut now = 1000;
        for want in [60, 120, 240, 480, 600, 600] {
            enqueue(&s, LoopKind::Merge, None, now);
            assert_eq!(step(&s, &r, LoopKind::Merge, now, &slots), Ran::Panicked);
            let st = s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap();
            assert_eq!(st.backoff_until, Some(now + want));
            now += want;
        }
        panics.store(false, Ordering::SeqCst);
        enqueue(&s, LoopKind::Merge, None, now);
        assert_eq!(step(&s, &r, LoopKind::Merge, now, &slots), Ran::Done);
        let st = s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap();
        assert_eq!((st.consecutive_panics, st.backoff_until), (0, None));

        panics.store(true, Ordering::SeqCst);
        enqueue(&s, LoopKind::Merge, None, now);
        step(&s, &r, LoopKind::Merge, now, &slots);
        assert_eq!(s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap().backoff_until, Some(now + 60), "the streak starts again");
    }

    #[test]
    fn a_backed_off_loop_takes_no_row_until_the_time_passes() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        s.record_run_end(LoopKind::Merge, UNIT, 100, Recorded::Panic).unwrap();
        enqueue(&s, LoopKind::Merge, None, 100);
        let r = fake(|_, _| LoopOutcome::Ok { changed: false });
        assert_eq!(step(&s, &r, LoopKind::Merge, 159, &slots), Ran::BackedOff);
        assert_eq!(s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap().last_run_started, None);
        assert_eq!(step(&s, &r, LoopKind::Merge, 160, &slots), Ran::Done);
    }

    #[test]
    fn lock_busy_requeues_30s_and_drops_after_20() {
        let (_d, _p, s) = open();
        let slots = new_slots();
        let runs = Arc::new(AtomicUsize::new(0));
        let runs2 = runs.clone();
        let r = fake(move |_, _| {
            runs2.fetch_add(1, Ordering::SeqCst);
            LoopOutcome::LockBusy
        });
        enqueue(&s, LoopKind::Merge, None, 0);
        for i in 0..20 {
            let now = 30 * i;
            if i > 0 {
                assert_eq!(step(&s, &r, LoopKind::Merge, now - 1, &slots), Ran::Idle, "not due 1 s early");
            }
            assert_eq!(step(&s, &r, LoopKind::Merge, now, &slots), Ran::Busy);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 20);
        assert_eq!(step(&s, &r, LoopKind::Merge, 30 * 40, &slots), Ran::Idle, "dropped after 20 tries");
        let st = s.loop_state(LoopKind::Merge, UNIT).unwrap().unwrap();
        assert_eq!((st.last_outcome.as_deref(), st.backoff_until, st.consecutive_panics), (Some("lock_busy"), None, 0));
    }

    #[test]
    fn the_panic_payload_never_reaches_the_store() {
        let (dir, _p, s) = open();
        enqueue(&s, LoopKind::Merge, None, 100);
        let r = fake(|_, _| panic!("{}", "SECRET-TOKEN-1234"));
        assert_eq!(step(&s, &r, LoopKind::Merge, 100, &new_slots()), Ran::Panicked);
        drop(s);
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(6).any(|w| w == b"SECRET"), "the payload text is in the database files");
        }
    }

    struct Spawned {
        handles: Vec<JoinHandle<()>>,
        stop: Arc<AtomicBool>,
        notify: Arc<Notify>,
        slots: Slots,
    }

    impl Spawned {
        fn start(path: PathBuf, kinds: &[LoopKind], runner: Arc<dyn Runner>) -> Spawned {
            Spawned::start_units(path, kinds, &[UNIT], runner)
        }

        fn start_units(path: PathBuf, kinds: &[LoopKind], units: &[&str], runner: Arc<dyn Runner>) -> Spawned {
            let units: Vec<String> = units.iter().map(|u| u.to_string()).collect();
            let slots = new_slots();
            let (stop, notify) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
            let handles = spawn_workers(
                path,
                kinds,
                &units,
                runner,
                DaemonConfig::default(),
                notify.clone(),
                stop.clone(),
                slots.clone(),
                InFlight::new(),
                real_now,
                real_mono_ms,
            );
            Spawned { handles, stop, notify, slots }
        }

        fn stop(self) {
            self.stop.store(true, Ordering::SeqCst);
            self.notify.notify();
            for h in self.handles {
                h.join().unwrap();
            }
        }
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn no_two_runs_of_one_loop_overlap() {
        let (_d, path, s) = open();
        for p in ["a", "b", "c", "d"] {
            enqueue(&s, LoopKind::Intake, Some(p), real_now());
        }
        let (active, peak, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (a, p, d) = (active.clone(), peak.clone(), done.clone());
        let r = Arc::new(fake(move |_, _| {
            let now = a.fetch_add(1, Ordering::SeqCst) + 1;
            p.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            a.fetch_sub(1, Ordering::SeqCst);
            d.fetch_add(1, Ordering::SeqCst);
            LoopOutcome::Ok { changed: false }
        }));
        let w = Spawned::start(path, &[LoopKind::Intake, LoopKind::Intake], r);
        assert_eq!(w.handles.len(), 1, "one worker per kind, however often the kind is listed");
        wait_until("all four runs", || done.load(Ordering::SeqCst) == 4);
        w.stop();
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn there_is_one_worker_for_each_distinct_loop_and_unit() {
        let (_d, path, _s) = open();
        let r = Arc::new(fake(|_, _| LoopOutcome::Ok { changed: false }));
        let w = Spawned::start_units(path, &[LoopKind::Intake, LoopKind::Merge, LoopKind::Intake], &["a", "b", "a"], r);
        assert_eq!(w.handles.len(), 4);
        w.stop();
    }

    #[test]
    fn a_slow_run_of_one_product_does_not_hold_up_another_products_run_of_the_same_loop() {
        let (_d, path, s) = open();
        enqueue_for(&s, LoopKind::Implement, "a", real_now());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let r = Arc::new(fake(move |_, wake| {
            if wake.product == "a" {
                // Until the test releases it (a failed test drops the sender, which ends the wait too).
                let _ = lock(&held).recv();
            }
            LoopOutcome::Ok { changed: false }
        }));
        let w = Spawned::start_units(path, &[LoopKind::Implement], &["a", "b"], r);
        let ended = |product| s.loop_state(LoopKind::Implement, product).unwrap().and_then(|st| st.last_outcome);
        let running = || lock(&w.slots).iter().map(|r| r.product.clone()).collect::<Vec<_>>();

        wait_until("a's run to be in progress", || running() == ["a"]);
        // Queued only now, so b's whole run falls inside a's.
        enqueue_for(&s, LoopKind::Implement, "b", real_now());
        w.notify.notify();
        wait_until("b's run to finish and a's to be the one in progress", || ended("b").as_deref() == Some("ok") && running() == ["a"]);
        assert_eq!(ended("a"), None, "a is still running");

        release.send(()).unwrap();
        wait_until("a's run to finish", || ended("a").as_deref() == Some("ok"));
        assert!(running().is_empty());
        w.stop();
    }

    #[test]
    fn a_row_for_a_skill_owned_loop_is_never_taken() {
        let (_d, path, s) = open();
        enqueue(&s, LoopKind::Implement, None, 0);
        enqueue(&s, LoopKind::Merge, None, 0);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let ran2 = ran.clone();
        let r = Arc::new(fake(move |kind, _| {
            lock(&ran2).push(kind);
            LoopOutcome::Ok { changed: false }
        }));
        let w = Spawned::start(path, &[LoopKind::Merge], r);
        assert_eq!(w.handles.len(), 1);
        wait_until("the merge run", || !lock(&ran).is_empty());
        std::thread::sleep(Duration::from_millis(200));
        w.stop();
        assert_eq!(*lock(&ran), [LoopKind::Merge]);
        assert!(queued(&s, LoopKind::Implement, real_now()), "the skill-owned row is still queued");
    }

    #[test]
    fn a_stopped_worker_takes_no_more_rows() {
        let (_d, path, s) = open();
        enqueue(&s, LoopKind::Merge, None, 0);
        let r = Arc::new(fake(|_, _| panic!("a stopped worker must not run")));
        let (stop, notify) = (Arc::new(AtomicBool::new(true)), Arc::new(Notify::new()));
        let handles = spawn_workers(
            path,
            &[LoopKind::Merge],
            &[UNIT.to_string()],
            r,
            DaemonConfig::default(),
            notify,
            stop,
            new_slots(),
            InFlight::new(),
            real_now,
            real_mono_ms,
        );
        for h in handles {
            h.join().unwrap();
        }
        assert!(queued(&s, LoopKind::Merge, real_now()));
    }

    #[test]
    fn wait_since_times_out_without_a_notify() {
        let n = Notify::new();
        let start = Instant::now();
        assert_eq!(n.wait_since(0, Duration::from_millis(50)), 0);
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn a_notify_before_the_wait_is_remembered() {
        let n = Notify::new();
        n.notify();
        let start = Instant::now();
        assert_eq!(n.wait_since(0, Duration::from_secs(5)), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_notify_during_a_run_is_not_lost() {
        let n = Notify::new();
        let seen = n.epoch();
        n.notify(); // lands after the worker read `seen`, before it waits
        let start = Instant::now();
        assert_eq!(n.wait_since(seen, Duration::from_secs(5)), seen + 1);
        assert!(start.elapsed() < Duration::from_secs(1));
        // having caught up, the next wait does wait
        let start = Instant::now();
        n.wait_since(seen + 1, Duration::from_millis(50));
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn a_notify_wakes_every_waiter_not_just_one() {
        let n = Arc::new(Notify::new());
        let start = Instant::now();
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let n = n.clone();
                std::thread::spawn(move || n.wait_since(0, Duration::from_secs(5)))
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        n.notify();
        for w in waiters {
            assert_eq!(w.join().unwrap(), 1);
        }
        assert!(start.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn stopping_wakes_idle_workers_promptly() {
        let (_d, path, _s) = open();
        let r = Arc::new(fake(|_, _| LoopOutcome::Ok { changed: false }));
        let w = Spawned::start(path, &[LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Implement], r);
        std::thread::sleep(Duration::from_millis(200)); // every worker is now waiting on an empty queue
        let start = Instant::now();
        w.stop();
        assert!(start.elapsed() < Duration::from_millis(300), "{:?}", start.elapsed());
    }

    fn attempt(store: &Store, r: &dyn Runner, inflight: &InFlight) -> Result<Ran, StoreError> {
        run_one(store, r, LoopKind::Merge, UNIT, 100, &DaemonConfig::default(), &new_slots(), inflight, &|| 100, 0)
    }

    #[test]
    fn the_in_flight_guard_covers_take_through_finish() {
        let (_d, _p, s) = open();
        let inflight = InFlight::new();
        assert_eq!(inflight.count(), 0);

        // During the run, and back to zero once run_one returns.
        enqueue(&s, LoopKind::Merge, None, 100);
        let (during, i2) = (Arc::new(AtomicUsize::new(99)), inflight.clone());
        let d2 = during.clone();
        let r = fake(move |_, _| {
            d2.store(i2.count(), Ordering::SeqCst);
            LoopOutcome::Ok { changed: false }
        });
        assert_eq!(attempt(&s, &r, &inflight).unwrap(), Ran::Done);
        assert_eq!(during.load(Ordering::SeqCst), 1);
        assert_eq!(inflight.count(), 0);

        // After a panicking run.
        enqueue(&s, LoopKind::Merge, None, 100);
        let r = fake(|_, _| panic!("boom"));
        assert_eq!(attempt(&s, &r, &inflight).unwrap(), Ran::Panicked);
        assert_eq!(inflight.count(), 0);

        // After a store error while recording the outcome: the runner breaks the table the outcome is written to.
        // (A fresh store: the panic above backed the loop off.)
        let (_d2, path, s) = open();
        enqueue(&s, LoopKind::Merge, None, 100);
        let r = fake(move |_, _| {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch("ALTER TABLE daemon_unit_loops RENAME TO daemon_unit_loops_gone").unwrap();
            LoopOutcome::Ok { changed: false }
        });
        assert!(attempt(&s, &r, &inflight).is_err());
        assert_eq!(inflight.count(), 0, "an error path releases the guard");
    }

    #[test]
    fn the_lock_busy_and_store_error_lines_name_the_product() {
        let busy = lock_busy_line(LoopKind::Merge, "alpha", 3);
        assert_eq!(busy, "kiln-runtime daemon: the merge loop (alpha) found its lock busy; its wake-up was dropped after 3 tries");
        let (_d, path, _s) = open();
        let db = rusqlite::Connection::open(&path).unwrap();
        let e = db.execute_batch("DROP TABLE no_such_table").map_err(StoreError::from).unwrap_err();
        let line = store_error_line(LoopKind::Plan, "beta", &e);
        assert!(line.starts_with("kiln-runtime daemon: the plan loop (beta) worker hit a store error: "), "{line}");
    }

    #[test]
    fn an_idle_worker_does_not_hold_the_guard_for_long() {
        let (_d, _p, s) = open();
        let inflight = InFlight::new();
        let r = fake(|_, _| panic!("no row, no run"));
        assert_eq!(attempt(&s, &r, &inflight).unwrap(), Ran::Idle);
        assert_eq!(inflight.count(), 0);
        // And a worker thread that is waiting on an empty queue holds nothing.
        let (_d2, path, _s2) = open();
        let (stop, inflight) = (Arc::new(AtomicBool::new(false)), InFlight::new());
        let handles = spawn_workers(
            path,
            &[LoopKind::Merge],
            &[UNIT.to_string()],
            Arc::new(fake(|_, _| LoopOutcome::Ok { changed: false })),
            DaemonConfig::default(),
            Arc::new(Notify::new()),
            stop.clone(),
            new_slots(),
            inflight.clone(),
            real_now,
            real_mono_ms,
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(inflight.count(), 0);
        stop.store(true, Ordering::SeqCst);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(inflight.count(), 0);
    }
}
