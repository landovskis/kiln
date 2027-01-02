use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use kiln_core::wake::LoopKind;

use super::{InFlight, Notify, Ran, Runner, Slots, run_one, store_error_line};
use crate::config::daemon::DaemonConfig;
use crate::daemon::units::UnitLoop;
use crate::store::Store;

/// How long a worker rests after a store error, and between polls of an empty queue.
const ERROR_PAUSE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(1);

/// Starts one worker thread for each distinct loop and unit in `loops`; a pair not listed has no worker, so its rows are
/// never taken, and one listed twice still has one, so a product's loop never overlaps itself. Each worker has its own database connection and runs until `stop` is set.
#[allow(clippy::too_many_arguments)]
pub fn spawn_workers(
    db_path: PathBuf,
    loops: &[UnitLoop],
    runner: Arc<dyn Runner>,
    cfg: DaemonConfig,
    notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
    slots: Slots,
    inflight: InFlight,
    now: fn() -> i64,
    mono: fn() -> u64,
) -> Vec<JoinHandle<()>> {
    let mut distinct: Vec<&UnitLoop> = Vec::new();
    for pair in loops {
        if !distinct.contains(&pair) {
            distinct.push(pair);
        }
    }
    distinct
        .into_iter()
        .map(|(kind, product)| {
            let worker = ProductWorker {
                kind: *kind,
                product: product.clone(),
                db_path: db_path.clone(),
                runner: runner.clone(),
                cfg: cfg.clone(),
                notify: notify.clone(),
                stop: stop.clone(),
                slots: slots.clone(),
                inflight: inflight.clone(),
                now,
                mono,
            };
            std::thread::spawn(move || worker.run())
        })
        .collect()
}

/// Runs one loop for one product, keeping its database connection on the worker thread.
struct ProductWorker {
    kind: LoopKind,
    product: String,
    db_path: PathBuf,
    runner: Arc<dyn Runner>,
    cfg: DaemonConfig,
    notify: Arc<Notify>,
    stop: Arc<AtomicBool>,
    slots: Slots,
    inflight: InFlight,
    now: fn() -> i64,
    mono: fn() -> u64,
}

impl ProductWorker {
    fn run(self) {
        let mut store: Option<Store> = None;
        loop {
            // Counted before `stop` is read: the supervisor sets `stop` and then reads the count, so a worker that saw
            // `stop` unset is already counted when the supervisor looks.
            let attempt = self.inflight.guard();
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            // Read before the queue is looked at: a notify that lands during a run makes the next wait return at once.
            let seen = self.notify.epoch();
            let result = match &store {
                Some(s) => run_one(s, &*self.runner, self.kind, &self.product, (self.now)(), &self.cfg, &self.slots, &self.inflight, &self.now, (self.mono)()),
                None => match Store::open(&self.db_path) {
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
                    self.notify.wait_since(seen, POLL);
                }
                Ok(_) => {}
                Err(e) => {
                    // The error text names the store, never a wake-up's contents.
                    eprintln!("{}", store_error_line(self.kind, &self.product, &e));
                    pause(&self.stop, ERROR_PAUSE);
                }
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
