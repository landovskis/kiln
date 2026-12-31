//! The daemon's own SIGTERM and SIGINT handling. The first signal stops the workers taking rows and lets a run in
//! progress finish; a second signal, or the end of the grace period, asks the passes to clean up as for Ctrl-C.
//! The process exits 0 once no run is left.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::daemon::worker::Notify;
use crate::sandbox;

/// Signals received since [`install`].
static SIGNALS: AtomicU32 = AtomicU32::new(0);

/// The handler: only an atomic increment (async-signal-safe).
extern "C" fn on_signal(_signal: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

/// Registers the handler for SIGINT and SIGTERM. Safe to call again.
pub fn install() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: installs a handler that only increments an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
}

/// How many stop signals have arrived.
pub fn signals() -> u32 {
    SIGNALS.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Running,
    /// No new rows; runs in progress finish.
    Stopping,
    /// Passes in progress are asked to clean up and stop.
    Interrupting,
}

/// Where shutdown stands, from the signal count and the time since the first one.
pub fn phase(signals: u32, since_first: Option<Duration>, grace: Duration) -> Phase {
    if signals == 0 {
        Phase::Running
    } else if signals >= 2 || since_first.is_some_and(|t| t >= grace) {
        Phase::Interrupting
    } else {
        Phase::Stopping
    }
}

/// Watches the signal count every 100 ms and carries the phases out: `stop` and `notify` on the first signal,
/// `sandbox::request_interrupt` when interrupting, and `exit(0)` once `drained` says no run is left.
pub fn spawn_supervisor(
    stop: Arc<AtomicBool>,
    notify: Arc<Notify>,
    grace: Duration,
    exit: Box<dyn Fn(i32) + Send>,
    signals: fn() -> u32,
    drained: Arc<dyn Fn() -> bool + Send + Sync>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut first: Option<Instant> = None;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let count = signals();
            if count > 0 && first.is_none() {
                first = Some(Instant::now());
            }
            let current = phase(count, first.map(|t| t.elapsed()), grace);
            if current == Phase::Running {
                continue;
            }
            if !stop.swap(true, Ordering::SeqCst) {
                notify.notify();
            }
            if current == Phase::Interrupting {
                sandbox::request_interrupt();
            }
            if drained() {
                exit(0);
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Runs `body` in a child copy of this test binary, for tests that set the process-wide interrupt flag or raise
    /// real signals: in the shared test process the flag would fail unrelated tests that read it. The parent fails
    /// unless the child ran the test and it passed.
    fn in_own_process(name: &str, body: impl FnOnce()) {
        const CHILD: &str = "KILN_TEST_OWN_PROCESS";
        if std::env::var_os(CHILD).is_some() {
            body();
            return;
        }
        let path = format!("daemon::shutdown::tests::{name}");
        let out =
            std::process::Command::new(std::env::current_exe().unwrap()).args([path.as_str(), "--exact", "--test-threads=1"]).env(CHILD, "1").output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "child test {path} did not pass:\n{text}");
    }

    type Calls = Arc<Mutex<Vec<i32>>>;

    fn recorder() -> (Calls, Box<dyn Fn(i32) + Send>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        (calls, Box::new(move |code| c.lock().unwrap().push(code)))
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn phase_table() {
        let grace = Duration::from_secs(30);
        let s = |n| Some(Duration::from_secs(n));
        assert_eq!(phase(0, None, grace), Phase::Running);
        assert_eq!(phase(1, s(0), grace), Phase::Stopping);
        assert_eq!(phase(1, s(29), grace), Phase::Stopping);
        assert_eq!(phase(1, s(30), grace), Phase::Interrupting);
        assert_eq!(phase(2, s(0), grace), Phase::Interrupting);
        assert_eq!(phase(5, None, grace), Phase::Interrupting);
        assert_eq!(phase(1, None, grace), Phase::Stopping);
    }

    #[test]
    fn stopping_stops_taking_rows_but_lets_a_run_finish() {
        static SIG: AtomicU32 = AtomicU32::new(0);
        let inflight = crate::daemon::worker::InFlight::new();
        let guard = inflight.guard();
        let stop = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let (calls, exit) = recorder();
        let i2 = inflight.clone();
        let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || i2.count() == 0);
        let handle = spawn_supervisor(stop.clone(), notify.clone(), Duration::from_secs(3600), exit, || SIG.load(Ordering::SeqCst), drained);
        std::thread::sleep(Duration::from_millis(250));
        assert!(!stop.load(Ordering::SeqCst), "nothing happens before a signal");
        SIG.store(1, Ordering::SeqCst);
        wait_until("stop", || stop.load(Ordering::SeqCst));
        assert_eq!(notify.epoch(), 1, "idle workers are woken to see it");
        std::thread::sleep(Duration::from_millis(300));
        assert!(calls.lock().unwrap().is_empty(), "the run in progress is not cut short");
        assert!(!sandbox::interrupted(), "one signal does not interrupt");
        drop(guard);
        handle.join().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![0]);
    }

    #[test]
    fn a_second_signal_sets_the_interrupt_flag() {
        in_own_process("a_second_signal_sets_the_interrupt_flag", || {
            static SIG: AtomicU32 = AtomicU32::new(1);
            let (calls, exit) = recorder();
            let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
            let _handle = spawn_supervisor(
                Arc::new(AtomicBool::new(false)),
                Arc::new(Notify::new()),
                Duration::from_secs(3600),
                exit,
                || SIG.load(Ordering::SeqCst),
                drained,
            );
            std::thread::sleep(Duration::from_millis(350));
            assert!(!sandbox::interrupted());
            SIG.store(2, Ordering::SeqCst);
            wait_until("interrupt", sandbox::interrupted);
            assert!(calls.lock().unwrap().is_empty(), "it waits for the runs to drain");
        });
    }

    #[test]
    fn grace_expiry_sets_the_interrupt_flag() {
        in_own_process("grace_expiry_sets_the_interrupt_flag", || {
            let (_calls, exit) = recorder();
            let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
            let _handle = spawn_supervisor(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()), Duration::from_millis(400), exit, || 1, drained);
            std::thread::sleep(Duration::from_millis(250));
            assert!(!sandbox::interrupted(), "still within the grace period");
            wait_until("interrupt", sandbox::interrupted);
        });
    }

    #[test]
    fn a_clean_stop_exits_zero_once_the_runs_have_drained() {
        let (calls, exit) = recorder();
        let stop = Arc::new(AtomicBool::new(false));
        let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| true);
        let handle = spawn_supervisor(stop.clone(), Arc::new(Notify::new()), Duration::from_secs(3600), exit, || 1, drained);
        handle.join().unwrap(); // ends by itself
        assert_eq!(*calls.lock().unwrap(), vec![0]);
        assert!(stop.load(Ordering::SeqCst));
        assert!(!sandbox::interrupted(), "a clean stop never interrupts");
    }

    #[test]
    fn a_clean_stop_waits_for_the_guard_not_just_the_slot() {
        use crate::daemon::worker::{InFlight, new_slots};
        let slots = new_slots(); // every slot is empty throughout
        let inflight = InFlight::new();
        let guard = inflight.guard();
        let (calls, exit) = recorder();
        let i2 = inflight.clone();
        let s2 = slots.clone();
        let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            let _ = &s2; // the slots are not what drained reads
            i2.count() == 0
        });
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn_supervisor(stop.clone(), Arc::new(Notify::new()), Duration::from_secs(3600), exit, || 1, drained);
        wait_until("stop", || stop.load(Ordering::SeqCst));
        std::thread::sleep(Duration::from_millis(350));
        assert!(slots.lock().unwrap().is_empty());
        assert!(calls.lock().unwrap().is_empty(), "a run is in flight, so the process stays");
        drop(guard);
        handle.join().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![0]);
    }

    #[test]
    fn a_clean_stop_waits_for_every_products_run() {
        use crate::config::daemon::DaemonConfig;
        use crate::daemon::units::every_loop;
        use crate::daemon::worker::product_worker::spawn_workers;
        use crate::daemon::worker::{InFlight, Runner, new_slots};
        use crate::loops::LoopOutcome;
        use crate::store::Store;
        use kiln_core::wake::{LoopKind, Reason, Wake, Window};
        use std::sync::mpsc::{Receiver, Sender, channel};

        /// Says which product began, then holds the run until that product is released.
        struct Held {
            began: Mutex<Sender<String>>,
            a: Mutex<Receiver<()>>,
            b: Mutex<Receiver<()>>,
        }
        impl Runner for Held {
            fn run(&self, _: LoopKind, wake: &Wake) -> LoopOutcome {
                self.began.lock().unwrap().send(wake.product.clone()).unwrap();
                let gate = if wake.product == "a" { &self.a } else { &self.b };
                let _ = gate.lock().unwrap().recv(); // a failed test drops the sender, which ends the wait too
                LoopOutcome::Ok { changed: false }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        let store = Store::open(&db).unwrap();
        for product in ["a", "b"] {
            let wake = Wake { kind: LoopKind::Merge, project: None, issue: None, product: product.to_string(), reason: Reason::Sweep };
            store.enqueue(wake, 0, Window { delay: 0, cap: 0 }).unwrap();
        }
        let (began_tx, began) = channel();
        let (release_a, a) = channel();
        let (release_b, b) = channel();
        let runner = Arc::new(Held { began: Mutex::new(began_tx), a: Mutex::new(a), b: Mutex::new(b) });
        let (stop, notify, inflight) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()), InFlight::new());
        let workers = spawn_workers(
            db,
            &every_loop(&[LoopKind::Merge], &["a", "b"]),
            runner,
            DaemonConfig::default(),
            notify.clone(),
            stop.clone(),
            new_slots(),
            inflight.clone(),
            || 100,
            || 0,
        );
        let mut both: Vec<String> = (0..2).map(|_| began.recv_timeout(Duration::from_secs(10)).expect("both products' runs are in progress at once")).collect();
        both.sort();
        assert_eq!(both, ["a", "b"]);

        // The supervisor starts with one signal already in; `looks` counts how often it asked whether the runs are gone.
        let (calls, exit) = recorder();
        let looks = Arc::new(AtomicU32::new(0));
        let l2 = looks.clone();
        let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            l2.fetch_add(1, Ordering::SeqCst);
            inflight.count() == 0
        });
        let supervisor = spawn_supervisor(stop, notify, Duration::from_secs(3600), exit, || 1, drained);
        wait_until("the supervisor to look", || looks.load(Ordering::SeqCst) >= 1);

        release_a.send(()).unwrap();
        wait_until("a's worker to end", || workers.iter().any(|w| w.is_finished()));
        let seen = looks.load(Ordering::SeqCst);
        wait_until("the supervisor to look twice more", || looks.load(Ordering::SeqCst) >= seen + 2);
        assert!(calls.lock().unwrap().is_empty(), "b's run is in progress, so the process stays");

        release_b.send(()).unwrap();
        supervisor.join().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![0]);
        for w in workers {
            w.join().unwrap();
        }
        for product in ["a", "b"] {
            assert_eq!(store.loop_state(LoopKind::Merge, product).unwrap().unwrap().last_outcome.as_deref(), Some("ok"), "{product}'s run was recorded");
        }
    }

    #[test]
    fn nothing_exits_without_a_signal() {
        let (calls, exit) = recorder();
        let stop = Arc::new(AtomicBool::new(false));
        let drained: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| true);
        let _handle = spawn_supervisor(stop.clone(), Arc::new(Notify::new()), Duration::from_secs(3600), exit, || 0, drained);
        std::thread::sleep(Duration::from_millis(350));
        assert!(calls.lock().unwrap().is_empty());
        assert!(!stop.load(Ordering::SeqCst));
    }

    #[test]
    fn the_installed_handler_counts_real_signals() {
        in_own_process("the_installed_handler_counts_real_signals", || {
            install();
            install();
            assert_eq!(signals(), 0);
            for (i, signal) in [libc::SIGTERM, libc::SIGINT].into_iter().enumerate() {
                // SAFETY: raise(3) to this child process, whose handler only increments an atomic.
                unsafe { libc::raise(signal) };
                assert_eq!(signals(), u32::try_from(i).unwrap() + 1);
            }
        });
    }
}
