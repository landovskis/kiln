//! End-state equivalence and kill tests for the daemon (phase 3, task 17).
//!
//! These drive the real assembly (`daemon::cmd::assemble`: receiver, queue, scheduler and workers) with a fake `Runner`
//! over a fake world, on real SQLite files and loopback ports. Nothing here runs a real loop or leaves the machine.
//!
//! Why this is an in-crate module and not `kiln/tests/daemon_equivalence.rs`: `kiln` is a binary crate with no lib
//! target, so an integration test cannot import `daemon::cmd`; the tests live here, mounted from `main.rs`.
//!
//! The fake world: events change *facts* (a PR is open, a review came in, checks went green, a Linear issue changed); a
//! pass reads the facts and makes its idempotent writes (read the marker, write only when it is missing, as the real
//! passes read GitHub and Linear before they write). The harness sets a fact when it "sends" the event, whether or not
//! the webhook for it is then delivered; only a delivery or a sweep wakes the pass that acts on it. The world lives in
//! files, so it outlives a killed daemon process.
//!
//! What rests on unit tests, not on this module: that the receiver records a delivery id only after it has queued the
//! wake-ups (`receiver::tests::a_store_error_is_500_and_the_id_is_not_recorded`), and the lock-busy requeue (a busy
//! loop lock puts the row back, 30 s later, at most 20 times: `worker::tests::lock_busy_requeues_30s_and_drops_after_20`,
//! and `daemon::cmd::tests::daemon_and_a_running_once_command_never_run_a_loop_twice` for the daemon beside a `once`).
//!
//! The idempotence assumption: the fake world is idempotent because every fake pass reads state before it writes. The
//! real passes' own kill-safety is proved by their per-pass kill-sweep tests, not re-proved here; these tests prove what
//! the daemon adds (no wake-up lost, none run forever, a taken row requeued once, the same end state as a clean run).

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use kiln_core::wake::{LoopKind, Reason, Wake, Window};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use sha2::Sha256;

use crate::config::daemon::{DaemonConfig, HooksConfig};
use crate::daemon::cmd::{AssembleOpts, Daemon, HooksSetup, assemble, status_text};
use crate::daemon::scheduler::{self, SystemClock};
use crate::daemon::worker::Runner;
use crate::loops::LoopOutcome;
use crate::store::Store;

const ALL: [LoopKind; 4] = [
    LoopKind::Deploy,
    LoopKind::Merge,
    LoopKind::Implement,
    LoopKind::Intake,
];

const GH_PR: &str = include_str!("../../tests/fixtures/hooks/github_pull_request.json");
const GH_CHECK: &str = include_str!("../../tests/fixtures/hooks/github_check_suite.json");
const LIN_ISSUE: &str = include_str!("../../tests/fixtures/hooks/linear_issue_update.json");

const PROJECT: &str = "proj-1";
const ISSUE: &str = "CLM-12";

fn real_now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn no_signals() -> u32 {
    0
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The fake world and its passes

/// Facts, the writes made on them, and every pass called, all in files under one folder.
struct World {
    dir: PathBuf,
}

impl World {
    fn new(dir: &Path) -> Arc<World> {
        std::fs::create_dir_all(dir.join("facts")).unwrap();
        std::fs::create_dir_all(dir.join("marks")).unwrap();
        Arc::new(World {
            dir: dir.to_path_buf(),
        })
    }

    fn set_fact(&self, name: &str) {
        File::create(self.dir.join("facts").join(name)).unwrap();
    }

    fn fact(&self, name: &str) -> bool {
        self.dir.join("facts").join(name).exists()
    }

    fn append(&self, file: &str, line: &str) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file))
            .unwrap();
        // One `write` call per line, so two threads never interleave one.
        f.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn lines(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.join(file))
            .map(|t| t.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    /// An idempotent write: read the marker, and write (and record the write) only when it is missing. A second
    /// call for the same key is a no-op, which is what makes a repeated pass harmless.
    fn write(&self, key: &str) -> bool {
        let mark = self.dir.join("marks").join(key);
        if mark.exists() {
            return false;
        }
        self.append("writes.log", key);
        File::create(mark).unwrap();
        true
    }

    /// Every write that was made, in order.
    fn writes(&self) -> Vec<String> {
        self.lines("writes.log")
    }

    /// Every pass that was called, as `kind project issue` (`-` for none), in order.
    fn calls(&self) -> Vec<String> {
        self.lines("calls.log")
    }

    fn runs_of(&self, kind: LoopKind) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with(kind.name()))
            .count()
    }
}

/// Where a test kills the daemon process from inside a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kill {
    /// Between the implement pass's two writes.
    MidRun,
    /// The pass is done and has returned to the worker, which has recorded nothing yet.
    AfterRunner,
}

/// The fake `Runner`: it records the call and makes the pass's writes from the facts.
struct PassRunner {
    world: Arc<World>,
    kill: Option<Kill>,
}

impl PassRunner {
    fn new(world: &Arc<World>, kill: Option<Kill>) -> Arc<PassRunner> {
        Arc::new(PassRunner {
            world: world.clone(),
            kill,
        })
    }

    /// The process ends here, at once, as a SIGKILL ends it: no destructor, no flush, no handler.
    fn die_at(&self, here: Kill) {
        if self.kill == Some(here) {
            // SAFETY: `_exit` ends the process without running anything; that is the point.
            unsafe { libc::_exit(137) }
        }
    }
}

impl Runner for PassRunner {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        let w = &self.world;
        w.append(
            "calls.log",
            &format!(
                "{} {} {}",
                kind.name(),
                wake.project.as_deref().unwrap_or("-"),
                wake.issue.as_deref().unwrap_or("-")
            ),
        );
        let in_scope = wake.project.as_deref().is_none_or(|p| p == PROJECT)
            && wake.issue.as_deref().is_none_or(|i| i == ISSUE);
        let mut changed = false;
        if in_scope {
            match kind {
                LoopKind::Intake if w.fact("linear_updated") => changed |= w.write("intake:CLM-12"),
                LoopKind::Implement if w.fact("pr_open") && w.fact("review") => {
                    changed |= w.write("implement:branch:CLM-12");
                    self.die_at(Kill::MidRun);
                    changed |= w.write("implement:pr:CLM-12");
                }
                LoopKind::Merge if w.fact("pr_open") && w.fact("checks_green") => {
                    changed |= w.write("merge:#42")
                }
                LoopKind::Deploy if w.fact("checks_green") => changed |= w.write("deploy:main"),
                _ => {}
            }
        }
        self.die_at(Kill::AfterRunner);
        LoopOutcome::Ok { changed }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The rig: one daemon on a temp folder

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hooks {
    /// `[hooks]` not configured: no receiver.
    Off,
    /// Configured and the secret files are good: the receiver listens.
    On { capture: bool },
    /// Configured, but a secret file has the wrong mode: the receiver does not start.
    BadSecret,
}

struct Rig {
    dir: tempfile::TempDir,
    world: Arc<World>,
    lines: Arc<Mutex<Vec<String>>>,
    exits: Arc<Mutex<Vec<i32>>>,
    github_secret: String,
    linear_secret: String,
}

struct Booted {
    daemon: Daemon,
    addr: Option<SocketAddr>,
}

fn base_opts(
    db: PathBuf,
    kinds: &[LoopKind],
    hooks: Option<HooksSetup>,
    runner: Arc<dyn Runner>,
    lines: &Arc<Mutex<Vec<String>>>,
    exits: &Arc<Mutex<Vec<i32>>>,
) -> AssembleOpts {
    let (sink, exit_sink) = (lines.clone(), exits.clone());
    AssembleOpts {
        db_path: db,
        kinds: kinds.to_vec(),
        // A window of 0: a wake-up is due at once, so a test drains the queue in milliseconds, not seconds.
        daemon: DaemonConfig {
            grace_secs: 1,
            lock_retry_secs: 1,
            merge_window_secs: 0,
            merge_window_cap_secs: 0,
            ..DaemonConfig::default()
        },
        hooks,
        runner,
        clock: Arc::new(SystemClock::new()),
        now: real_now,
        mono: crate::daemon::worker::real_mono_ms,
        exit: Arc::new(move |code| exit_sink.lock().unwrap().push(code)),
        signals: no_signals,
        version: "9.9.9".to_string(),
        pid: 4242,
        log: Arc::new(move |l| sink.lock().unwrap().push(l.to_string())),
    }
}

impl Rig {
    fn new() -> Rig {
        Rig::with_secrets("gh-secret-0001", "lin-secret-0002")
    }

    fn with_secrets(github: &str, linear: &str) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let world = World::new(&dir.path().join("world"));
        std::fs::create_dir_all(dir.path().join("secrets")).unwrap();
        Rig {
            dir,
            world,
            lines: Arc::default(),
            exits: Arc::default(),
            github_secret: github.to_string(),
            linear_secret: linear.to_string(),
        }
    }

    fn db(&self) -> PathBuf {
        self.dir.path().join("state").join("kiln.db")
    }

    fn secret_file(&self, name: &str, text: &str, mode: u32) -> PathBuf {
        let path = self.dir.path().join("secrets").join(name);
        std::fs::write(&path, format!("{text}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn boot(&self, kinds: &[LoopKind], hooks: Hooks) -> Booted {
        self.boot_with(kinds, hooks, PassRunner::new(&self.world, None))
    }

    fn boot_with(&self, kinds: &[LoopKind], hooks: Hooks, runner: Arc<dyn Runner>) -> Booted {
        let setup = match hooks {
            Hooks::Off => None,
            Hooks::On { .. } | Hooks::BadSecret => {
                let mode = if hooks == Hooks::BadSecret {
                    0o644
                } else {
                    0o600
                };
                let capture = matches!(hooks, Hooks::On { capture: true });
                Some(HooksSetup {
                    cfg: HooksConfig {
                        listen_port: 0,
                        public_host: "hooks.example.com".into(),
                        github_secret_file: self.secret_file("github", &self.github_secret, mode),
                        linear_secret_file: self.secret_file("linear", &self.linear_secret, mode),
                        linear_org: "org-1".into(),
                        default_branch: "main".into(),
                        // Far longer than any test: the silent-source check never fires.
                        silent_secs: 86_400,
                        capture,
                    },
                    repos: vec!["landovskis/cityloom".into()],
                    linear_projects: vec![PROJECT.to_string()],
                })
            }
        };
        let daemon = match assemble(base_opts(
            self.db(),
            kinds,
            setup,
            runner,
            &self.lines,
            &self.exits,
        )) {
            Ok(d) => d,
            Err(e) => panic!("the daemon did not start: {e:?}"),
        };
        let addr = self.log().lines().find_map(|l| {
            l.strip_prefix("the webhook receiver listens on ")?
                .parse()
                .ok()
        });
        Booted { daemon, addr }
    }

    fn log(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }

    fn store(&self) -> Store {
        Store::open_read_only(&self.db()).unwrap()
    }

    fn unfinished(&self, kinds: &[LoopKind]) -> u32 {
        let store = self.store();
        kinds
            .iter()
            .map(|k| store.unfinished_wakeups(*k).unwrap())
            .sum()
    }

    /// Waits until every wake-up of `kinds` is done.
    fn drain(&self, kinds: &[LoopKind]) {
        wait_until("the queue to drain", || self.unfinished(kinds) == 0);
    }

    /// Waits for the start-up sweep: every loop has been swept, run, and its wake-up is done.
    fn settle_start(&self, kinds: &[LoopKind]) {
        wait_until("the start sweep to run every loop", || {
            let store = self.store();
            kinds
                .iter()
                .all(|k| store.last_sweep(*k).unwrap().is_some())
        });
        self.drain(kinds);
    }

    fn no_exit(&self) {
        assert!(
            self.exits.lock().unwrap().is_empty(),
            "the daemon asked to exit: {:?}",
            self.exits.lock().unwrap()
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Signed deliveries

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum From {
    Github,
    Linear,
}

#[derive(Clone)]
struct Delivery {
    from: From,
    event: &'static str,
    id: &'static str,
    body: String,
    /// The fact that this event sets in the world.
    fact: &'static str,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    hex(&mac.finalize().into_bytes())
}

/// The recorded sequence: a PR is opened, it is reviewed, its checks finish, and the Linear issue changes. When
/// `note` is given it is added to each body as free text, which the receiver must never copy anywhere.
fn sequence(note: Option<&str>) -> Vec<Delivery> {
    let with_note = |raw: &str, at: &[&str]| {
        let mut v: serde_json::Value = serde_json::from_str(raw).unwrap();
        if let Some(note) = note {
            let mut node = &mut v;
            for key in at {
                node = node.get_mut(*key).unwrap();
            }
            node["free_text"] = serde_json::Value::String(note.to_string());
        }
        serde_json::to_string(&v).unwrap()
    };
    vec![
        Delivery {
            from: From::Github,
            event: "pull_request",
            id: "gh-1-pr-opened",
            body: with_note(GH_PR, &["pull_request"]),
            fact: "pr_open",
        },
        Delivery {
            from: From::Github,
            event: "pull_request_review",
            id: "gh-2-review",
            body: with_note(GH_PR, &["pull_request"]),
            fact: "review",
        },
        Delivery {
            from: From::Github,
            event: "check_suite",
            id: "gh-3-check-suite",
            body: with_note(GH_CHECK, &["check_suite"]),
            fact: "checks_green",
        },
        Delivery {
            from: From::Linear,
            event: "Issue",
            id: "lin-4-issue-update",
            body: with_note(LIN_ISSUE, &["data"]),
            fact: "linear_updated",
        },
    ]
}

impl Rig {
    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into()
    }

    fn post(addr: SocketAddr, path: &str, headers: &[(&str, &str)], body: &[u8]) -> u16 {
        let mut req = ureq::http::Request::builder()
            .method("POST")
            .uri(format!("http://{addr}{path}"));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        Rig::agent()
            .run(req.body(body.to_vec()).unwrap())
            .unwrap()
            .status()
            .as_u16()
    }

    /// Posts a delivery signed with `secret` (the rig's own for a good one). A Linear body gets the time of now, which
    /// the receiver checks for freshness.
    fn send_signed(&self, addr: SocketAddr, d: &Delivery, secret: Option<&str>) -> u16 {
        match d.from {
            From::Github => {
                let sig = format!(
                    "sha256={}",
                    sign(secret.unwrap_or(&self.github_secret), d.body.as_bytes())
                );
                Rig::post(
                    addr,
                    "/hooks/github",
                    &[
                        ("X-GitHub-Event", d.event),
                        ("X-GitHub-Delivery", d.id),
                        ("X-Hub-Signature-256", &sig),
                    ],
                    d.body.as_bytes(),
                )
            }
            From::Linear => {
                let mut v: serde_json::Value = serde_json::from_str(&d.body).unwrap();
                v["webhookTimestamp"] = serde_json::json!(real_now() * 1000);
                let body = serde_json::to_string(&v).unwrap();
                let sig = sign(secret.unwrap_or(&self.linear_secret), body.as_bytes());
                Rig::post(
                    addr,
                    "/hooks/linear",
                    &[("Linear-Delivery", d.id), ("Linear-Signature", &sig)],
                    body.as_bytes(),
                )
            }
        }
    }

    fn send(&self, addr: SocketAddr, d: &Delivery) -> u16 {
        self.send_signed(addr, d, None)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The end state

/// What two runs must share: the writes the world took, the passes that ran (as a set, so a repeat is one), whether
/// every queue row is done, and how each loop's last run ended.
#[derive(Debug, PartialEq, Eq)]
struct End {
    writes: BTreeSet<String>,
    passes: BTreeSet<String>,
    rows_not_done: u32,
    loops: Vec<String>,
}

/// An end state, and the facts a test checks on their own: the writes in order (a repeated write shows twice), the
/// number of runs, and the deliveries the store took.
struct Seen {
    end: End,
    writes_in_order: Vec<String>,
    runs: usize,
    delivered: BTreeSet<String>,
}

impl Rig {
    fn seen(&self, kinds: &[LoopKind]) -> Seen {
        let store = Store::open(&self.db()).unwrap();
        let loops = kinds
            .iter()
            .map(|k| match store.loop_state(*k).unwrap() {
                Some(s) => format!(
                    "{} {} timeouts={} panics={} backed-off={}",
                    k.name(),
                    s.last_outcome.unwrap_or_default(),
                    s.consecutive_timeouts,
                    s.consecutive_panics,
                    s.backoff_until.is_some()
                ),
                None => format!("{} never ran", k.name()),
            })
            .collect();
        let db = Connection::open_with_flags(self.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let rows_not_done: u32 = db
            .query_row(
                "SELECT COUNT(*) FROM wakeups WHERE done_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let mut stmt = db
            .prepare("SELECT source || ':' || id FROM deliveries")
            .unwrap();
        let delivered = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let writes_in_order = self.world.writes();
        let calls = self.world.calls();
        Seen {
            end: End {
                writes: writes_in_order.iter().cloned().collect(),
                passes: calls.iter().cloned().collect(),
                rows_not_done,
                loops,
            },
            writes_in_order,
            runs: calls.len(),
            delivered,
        }
    }
}

enum Mode {
    /// Every delivery once.
    Once,
    /// Every delivery twice (the second is a repeat of the first).
    Twice,
    /// The deliveries at these positions of the sequence never arrive (their events still happen); after the rest
    /// a sweep runs.
    Dropped(Vec<usize>),
}

/// Replays `sequence()` in `order` through the receiver, the queue and the workers of a fresh daemon, one delivery at
/// a time, and lets the queue drain after each so a pass sees the world as it was when its wake-up came.
fn replay(order: &[usize], mode: &Mode) -> Seen {
    let rig = Rig::new();
    let booted = rig.boot(&ALL, Hooks::On { capture: false });
    let addr = booted.addr.expect("the receiver listens");
    rig.settle_start(&ALL);
    let seq = sequence(None);
    for &i in order {
        let d = &seq[i];
        rig.world.set_fact(d.fact);
        if matches!(mode, Mode::Dropped(gone) if gone.contains(&i)) {
            continue;
        }
        assert_eq!(rig.send(addr, d), 200);
        if matches!(mode, Mode::Twice) {
            assert_eq!(rig.send(addr, d), 200, "a repeat is answered 200");
        }
        rig.drain(&ALL);
    }
    if matches!(mode, Mode::Dropped(_)) {
        let store = Store::open(&rig.db()).unwrap();
        scheduler::sweep(
            &store,
            &ALL,
            real_now(),
            Window { delay: 0, cap: 0 },
            Reason::Sweep,
        )
        .unwrap();
        rig.drain(&ALL);
    }
    rig.no_exit();
    booted.daemon.stop_and_join();
    rig.seen(&ALL)
}

/// The passes `replay` must have run, whatever the order or the copies: every loop once for the start sweep, then
/// the ones the deliveries woke by name.
fn expected_passes() -> BTreeSet<String> {
    [
        "deploy - -",
        "merge - -",
        "intake - -",
        "implement - -",
        "implement - CLM-12",
        "implement proj-1 CLM-12",
        "intake proj-1 CLM-12",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn expected_writes() -> BTreeSet<String> {
    [
        "intake:CLM-12",
        "implement:branch:CLM-12",
        "implement:pr:CLM-12",
        "merge:#42",
        "deploy:main",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn no_repeated_write(seen: &Seen, what: &str) {
    assert_eq!(
        seen.writes_in_order.len(),
        seen.end.writes.len(),
        "{what}: a write was made twice: {:?}",
        seen.writes_in_order
    );
}

fn ids(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// Tests

#[test]
fn clean_duplicated_and_dropped_deliveries_reach_the_same_end_state() {
    let all = [0, 1, 2, 3];
    let once = replay(&all, &Mode::Once);
    let twice = replay(&all, &Mode::Twice);
    // The check suite (the only delivery that wakes deploy) and the review are lost; the sweep makes them up.
    let dropped = replay(&all, &Mode::Dropped(vec![1, 2]));

    // The same final rows and the same passes, three ways.
    assert_eq!(once.end, twice.end, "every delivery twice");
    assert_eq!(
        once.end, dropped.end,
        "two deliveries dropped, then a sweep"
    );
    assert_eq!(once.end.writes, expected_writes());
    assert_eq!(once.end.passes, expected_passes());
    assert_eq!(once.end.rows_not_done, 0, "every queue row is done");
    assert_eq!(
        once.end.loops,
        ALL.iter()
            .map(|k| format!("{} ok timeouts=0 panics=0 backed-off=false", k.name()))
            .collect::<Vec<_>>()
    );
    for (what, seen) in [("once", &once), ("twice", &twice), ("dropped", &dropped)] {
        no_repeated_write(seen, what);
    }

    // The deliveries table is what each way delivered, a repeat adding nothing.
    let every = ids(&[
        "github:gh-1-pr-opened",
        "github:gh-2-review",
        "github:gh-3-check-suite",
        "linear:lin-4-issue-update",
    ]);
    assert_eq!(once.delivered, every);
    assert_eq!(twice.delivered, every, "a repeated id is one row");
    assert_eq!(
        dropped.delivered,
        ids(&["github:gh-1-pr-opened", "linear:lin-4-issue-update"])
    );

    // A repeat wakes nothing: the same number of runs as sending once (4 start + 2 + 2 + 3 + 2).
    assert_eq!(once.runs, 13);
    assert_eq!(twice.runs, once.runs);
    // Dropped: 4 start + 2 (the PR) + 2 (Linear) + 4 for the sweep.
    assert_eq!(dropped.runs, 12);

    // A loop the daemon does not run (skill-owned) is never woken: the receiver queues nothing for it, and the loops
    // that do run reach the same end state without it.
    let rig = Rig::new();
    let kinds = [LoopKind::Merge, LoopKind::Implement, LoopKind::Intake];
    let booted = rig.boot(&kinds, Hooks::On { capture: false });
    let addr = booted.addr.unwrap();
    rig.settle_start(&kinds);
    for d in sequence(None) {
        rig.world.set_fact(d.fact);
        assert_eq!(rig.send(addr, &d), 200);
        rig.drain(&kinds);
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        rig.world.runs_of(LoopKind::Deploy),
        0,
        "a loop without a worker never runs"
    );
    assert_eq!(
        rig.store().unfinished_wakeups(LoopKind::Deploy).unwrap(),
        0,
        "no row is queued for it"
    );
    assert!(!rig.world.writes().contains(&"deploy:main".to_string()));
    let mut want = expected_writes();
    want.remove("deploy:main");
    assert_eq!(rig.seen(&kinds).end.writes, want);
    rig.no_exit();
    booted.daemon.stop_and_join();
}

#[test]
fn reordered_deliveries_reach_the_same_end_state() {
    let base = replay(&[0, 1, 2, 3], &Mode::Once);
    for order in [[3, 2, 1, 0], [2, 0, 3, 1], [1, 3, 0, 2]] {
        let seen = replay(&order, &Mode::Once);
        assert_eq!(seen.end, base.end, "order {order:?}");
        assert_eq!(seen.end.writes, expected_writes(), "order {order:?}");
        assert_eq!(seen.end.passes, expected_passes(), "order {order:?}");
        assert_eq!(seen.runs, base.runs, "order {order:?}");
        no_repeated_write(&seen, &format!("order {order:?}"));
    }
}

#[test]
fn with_the_receiver_off_and_the_tunnel_down_the_sweep_moves_an_issue() {
    // The end state a webhook-driven run reaches.
    let webhook_driven = replay(&[0, 1, 2, 3], &Mode::Once).end.writes;
    assert_eq!(webhook_driven, expected_writes());

    // The world has changed (every event happened), and no delivery ever arrives: no receiver at all, a receiver
    // that is up but never reached (the tunnel is down; to the daemon that is the same as the receiver being off, since
    // nothing ever arrives, so this also covers a tunnel outage), and a receiver that could not start (a bad secret file).
    for (what, hooks) in [
        ("no [hooks]", Hooks::Off),
        ("receiver up, tunnel down", Hooks::On { capture: false }),
        ("receiver refused its secret", Hooks::BadSecret),
    ] {
        let rig = Rig::new();
        for d in sequence(None) {
            rig.world.set_fact(d.fact);
        }
        let booted = rig.boot(&ALL, hooks);
        match hooks {
            Hooks::On { .. } => assert!(booted.addr.is_some(), "{what}"),
            Hooks::Off => assert!(
                !rig.log().contains("webhook receiver"),
                "{what}: {}",
                rig.log()
            ),
            Hooks::BadSecret => assert!(
                rig.log().contains("the webhook receiver is not started"),
                "{what}: {}",
                rig.log()
            ),
        }
        // Only the start-up sweep wakes anything.
        rig.settle_start(&ALL);
        let seen = rig.seen(&ALL);
        assert_eq!(seen.end.writes, webhook_driven, "{what}");
        assert_eq!(
            seen.end.passes,
            ids(&["deploy - -", "merge - -", "intake - -", "implement - -"]),
            "{what}: only whole-loop sweep runs"
        );
        assert_eq!(seen.end.rows_not_done, 0, "{what}");
        assert!(seen.delivered.is_empty(), "{what}");
        assert_eq!(seen.runs, 4, "{what}");
        no_repeated_write(&seen, what);
        rig.no_exit();
        booted.daemon.stop_and_join();
    }
}

// --- the kill test

/// Where a daemon process is killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    /// The worker has taken the row (`take_due`) and nothing else.
    AfterTake,
    /// It has also recorded the run's start (`record_run_start`); the pass has not been called.
    AfterRunStart,
    /// Inside the pass, between its two writes.
    MidRun,
    /// The pass has returned; the worker has recorded no outcome and not finished the row.
    AfterRunner,
    /// The pass returned and the worker recorded the outcome (`record_run_end`); the row is not finished.
    AfterRunEnd,
    /// The row is finished.
    AfterFinish,
}

/// Kills its child process when dropped (also while a panic unwinds), so a failed test never leaves a daemon holding
/// the database and its locks.
struct Guarded(std::process::Child);

impl Drop for Guarded {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const CHILD: &str = "KILN_EQUIV_KILL_CHILD";

/// The daemon process the parent kills: one implement worker, the fake pass, and (for the two in-run points) a pass
/// that ends the process itself. For `AfterFinish` it just runs until the parent kills it.
fn kill_child(spec: &str) {
    let (point, dir) = spec.split_once('|').unwrap();
    let dir = PathBuf::from(dir);
    let kill = match point {
        "MidRun" => Some(Kill::MidRun),
        "AfterRunner" => Some(Kill::AfterRunner),
        _ => None,
    };
    let world = World::new(&dir.join("world"));
    let (lines, exits) = (Arc::default(), Arc::default());
    let opts = base_opts(
        dir.join("state").join("kiln.db"),
        &[LoopKind::Implement],
        None,
        PassRunner::new(&world, kill),
        &lines,
        &exits,
    );
    let _daemon = assemble(opts).expect("the child daemon starts");
    loop {
        std::thread::park();
    }
}

/// Starts the daemon on `rig`'s database, and waits for its start sweep and the queue to be quiet.
fn run_to_quiet(rig: &Rig) {
    // A restarted database already holds the dead daemon's sweep time, so wait for this daemon's own run instead.
    let before = rig.world.calls().len();
    let booted = rig.boot(&[LoopKind::Implement], Hooks::Off);
    wait_until("a run after the start", || rig.world.calls().len() > before);
    rig.drain(&[LoopKind::Implement]);
    // The start sweep may land just after a requeued row ran; let it, and run it, before the daemon stops.
    std::thread::sleep(Duration::from_millis(300));
    rig.drain(&[LoopKind::Implement]);
    rig.no_exit();
    booted.daemon.stop_and_join();
}

fn restarts_max(rig: &Rig) -> i64 {
    let db = Connection::open_with_flags(rig.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.query_row("SELECT COALESCE(MAX(restarts), 0) FROM wakeups", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// Leaves the database and the world as a daemon killed at `point` leaves them.
fn kill_at(rig: &Rig, point: Point) {
    let w = Window { delay: 0, cap: 0 };
    match point {
        // The state is the whole of what a process leaves behind (its memory is gone), and the worker's steps up to
        // the pass are store calls: nothing is observable between them, so the rows are made with the same calls.
        Point::AfterTake | Point::AfterRunStart | Point::AfterRunEnd => {
            let store = Store::open(&rig.db()).unwrap();
            let now = real_now();
            store
                .enqueue(
                    Wake {
                        kind: LoopKind::Implement,
                        project: None,
                        issue: None,
                        reason: Reason::Start,
                    },
                    now,
                    w,
                )
                .unwrap();
            assert!(store.take_due(LoopKind::Implement, now).unwrap().is_some());
            if matches!(point, Point::AfterRunStart | Point::AfterRunEnd) {
                store.record_run_start(LoopKind::Implement, now).unwrap();
            }
            if point == Point::AfterRunEnd {
                // The pass ran to its end (its writes are in the world) and the outcome was recorded; `finish` was not.
                let wake = Wake {
                    kind: LoopKind::Implement,
                    project: None,
                    issue: None,
                    reason: Reason::Start,
                };
                PassRunner::new(&rig.world, None).run(LoopKind::Implement, &wake);
                store
                    .record_run_end(LoopKind::Implement, now, crate::store::loops::Recorded::Ok)
                    .unwrap();
            }
            assert_eq!(
                store.unfinished_wakeups(LoopKind::Implement).unwrap(),
                1,
                "left taken"
            );
        }
        // A real process, killed for real (`_exit` from inside the pass; SIGKILL from here).
        Point::MidRun | Point::AfterRunner | Point::AfterFinish => {
            let mut child = Guarded(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["daemon::equivalence_tests::a_daemon_killed_at_every_point_of_a_run_repeats_no_write", "--exact", "--test-threads=1", "--nocapture"])
                    .env(CHILD, format!("{point:?}|{}", rig.dir.path().display()))
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            if point == Point::AfterFinish {
                wait_until("the child's row to be done", || {
                    // The child is still creating the database: any error here means not yet.
                    let Ok(store) = Store::open_read_only(&rig.db()) else {
                        return false;
                    };
                    store
                        .last_sweep(LoopKind::Implement)
                        .ok()
                        .flatten()
                        .is_some()
                        && store.unfinished_wakeups(LoopKind::Implement).ok() == Some(0)
                });
                child.0.kill().unwrap();
                child.0.wait().unwrap();
            } else {
                let started = Instant::now();
                let status = loop {
                    if let Some(s) = child.0.try_wait().unwrap() {
                        break s;
                    }
                    if started.elapsed() > Duration::from_secs(30) {
                        panic!("the child daemon never reached {point:?}");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                assert_eq!(
                    status.code(),
                    Some(137),
                    "the child ended at {point:?}, not by its own kill"
                );
            }
        }
    }
}

#[test]
fn a_daemon_killed_at_every_point_of_a_run_repeats_no_write() {
    if let Ok(spec) = std::env::var(CHILD) {
        kill_child(&spec);
        return;
    }
    let facts = |rig: &Rig| {
        for f in ["pr_open", "review"] {
            rig.world.set_fact(f);
        }
    };

    // Golden: one clean run of the same pass, never killed.
    let golden_rig = Rig::new();
    facts(&golden_rig);
    run_to_quiet(&golden_rig);
    let golden = golden_rig.seen(&[LoopKind::Implement]);
    assert_eq!(
        golden.writes_in_order,
        ["implement:branch:CLM-12", "implement:pr:CLM-12"]
    );
    assert_eq!(golden.runs, 1);

    // The design is at-least-once: a run is repeated when the daemon dies after the pass began and before the row was
    // finished (MidRun, AfterRunner: the restart requeues the taken row once). Every other repeat is the restart's own
    // start sweep, which wakes the loop whole again and finds nothing to write. No window may repeat a WRITE: the
    // passes read before they write, so a pass run again finds its work done. A kill before the pass was called
    // (AfterTake, AfterRunStart) loses nothing: the row is requeued and runs. AfterRunEnd (outcome recorded, row not
    // finished) is a repeat too: the row is taken, so it is requeued. The ranges are for the cases that restart with a
    // requeued row: the start sweep may merge into it (one run) or arrive after the worker took it (a second run),
    // and which happens is a race. AfterFinish has no requeued row, so only the start sweep runs: exactly one more.
    let cases: [(Point, std::ops::RangeInclusive<usize>, i64); 6] = [
        (Point::AfterTake, 1..=2, 1),
        (Point::AfterRunStart, 1..=2, 1),
        (Point::MidRun, 2..=3, 1),
        (Point::AfterRunner, 2..=3, 1),
        (Point::AfterRunEnd, 2..=3, 1),
        (Point::AfterFinish, 2..=2, 0),
    ];
    for (point, runs, restarts) in cases {
        let rig = Rig::new();
        facts(&rig);
        kill_at(&rig, point);

        // What the dead daemon left in the world.
        let at_death = rig.world.writes();
        match point {
            Point::AfterTake | Point::AfterRunStart => assert!(
                at_death.is_empty() && rig.world.calls().is_empty(),
                "{point:?}: the pass had not run"
            ),
            Point::MidRun => assert_eq!(
                at_death,
                ["implement:branch:CLM-12"],
                "killed between the two writes"
            ),
            Point::AfterRunner | Point::AfterRunEnd | Point::AfterFinish => {
                assert_eq!(
                    at_death, golden.writes_in_order,
                    "{point:?}: the pass had finished its writes"
                )
            }
        }

        // The restart: a new assembly on the same database.
        run_to_quiet(&rig);
        let seen = rig.seen(&[LoopKind::Implement]);
        assert_eq!(
            seen.writes_in_order, golden.writes_in_order,
            "{point:?}: the writes after the restart are the clean run's, none twice"
        );
        assert_eq!(
            seen.end, golden.end,
            "{point:?}: the same end state as a clean run"
        );
        assert!(
            runs.contains(&seen.runs),
            "{point:?}: {} runs of the pass, expected {runs:?}",
            seen.runs
        );
        assert_eq!(
            restarts_max(&rig),
            restarts,
            "{point:?}: a taken row is requeued at most once"
        );
        assert!(
            rig.log()
                .contains("wake-up(s) a stopped daemon had taken run again, once")
                == (restarts == 1),
            "{point:?}: {}",
            rig.log()
        );
    }
}

// --- the secret test

const GH_SECRET: &str = "GHSECRET-7d3f9a41c6e2b058";
const LIN_SECRET: &str = "LINSECRET-0e8b5c2a9d4f7163";
const PAYLOAD: &str = "PAYLOADTEXT-4b1e7c93a0d5f862";

/// Every text and blob value of every table of the database at `db`, as `(table.column, value)`, and how many rows
/// were read.
fn table_values(db: &Path) -> (Vec<(String, Vec<u8>)>, usize) {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let (mut values, mut rows) = (Vec::new(), 0);
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
        let mut q = stmt.query([]).unwrap();
        while let Some(row) = q.next().unwrap() {
            rows += 1;
            for (i, column) in columns.iter().enumerate() {
                match row.get_ref(i).unwrap() {
                    ValueRef::Text(t) | ValueRef::Blob(t) => {
                        values.push((format!("{table}.{column}"), t.to_vec()))
                    }
                    _ => {}
                }
            }
        }
    }
    (values, rows)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// Every file under `dir`: its path and bytes.
fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.push((path, bytes));
        }
    }
    out
}

#[test]
fn no_secret_appears_in_any_table_log_or_status() {
    let rig = Rig::with_secrets(GH_SECRET, LIN_SECRET);
    let booted = rig.boot(&ALL, Hooks::On { capture: true });
    let addr = booted.addr.unwrap();
    rig.settle_start(&ALL);

    // The whole sequence, with free text in every body; a repeat; a delivery signed with the wrong secret; a stale one.
    let seq = sequence(Some(PAYLOAD));
    for d in &seq {
        rig.world.set_fact(d.fact);
        assert_eq!(rig.send(addr, d), 200);
        assert_eq!(rig.send(addr, d), 200, "a repeat");
        rig.drain(&ALL);
    }
    assert_eq!(rig.send_signed(addr, &seq[0], Some("not-the-secret")), 401);
    assert_eq!(rig.send_signed(addr, &seq[3], Some("not-the-secret")), 401);
    rig.drain(&ALL);
    assert_eq!(
        rig.world.writes().len(),
        5,
        "the passes ran: {:?}",
        rig.world.writes()
    );
    rig.no_exit();

    let secrets = [GH_SECRET, LIN_SECRET];
    let db = rig.db();

    // Every table of the database.
    let (values, rows) = table_values(&db);
    assert!(rows > 10, "the scan read {rows} rows");
    assert!(
        values.iter().any(|(c, _)| c == "deliveries.id"),
        "the deliveries table was scanned"
    );
    for (column, value) in &values {
        for secret in secrets.iter().chain([&PAYLOAD]) {
            assert!(!contains(value, secret), "{secret} is in {column}");
        }
    }

    // Every file of the state folder but the capture folder (the database, its journal, the locks): neither the secret
    // nor the payload text.
    let state = db.parent().unwrap();
    let capture_dir = state.join("hook-capture");
    for (path, bytes) in files_under(state)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(&capture_dir))
    {
        for secret in secrets.iter().chain([&PAYLOAD]) {
            assert!(
                !contains(&bytes, secret),
                "{secret} is in {}",
                path.display()
            );
        }
    }

    // The logs: the daemon's (the receiver's lines are among them) and what the passes recorded.
    let log = rig.log();
    assert!(
        log.contains("hook github pull_request gh-1-pr-opened -> queued")
            && log.contains("-> bad signature"),
        "the receiver's lines are in the log: {log}"
    );
    let recorded = rig.world.calls().join("\n");
    assert!(!recorded.is_empty());
    for text in [&log, &recorded] {
        for secret in secrets.iter().chain([&PAYLOAD]) {
            assert!(!text.contains(secret), "{secret} is in a log");
        }
    }

    // The status, as text and as JSON.
    let (text, ok) = status_text(&db, real_now());
    assert!(ok && text.contains("webhook sources:"), "{text}");
    let status = crate::daemon::status::read_status(&rig.store()).unwrap();
    let json = serde_json::to_string(&status).unwrap();
    assert!(json.contains("\"queue_depth\""), "{json}");
    for shown in [&text, &json] {
        for secret in secrets.iter().chain([&PAYLOAD]) {
            assert!(!shown.contains(secret), "{secret} is in the status");
        }
    }

    // The capture folder holds the raw bodies: the payload text is there (that is what capture is for), a secret never.
    let captured = files_under(&capture_dir);
    assert!(
        captured.len() >= 4,
        "capture wrote {} files",
        captured.len()
    );
    assert!(
        captured.iter().any(|(_, b)| contains(b, PAYLOAD)),
        "capture holds the raw body"
    );
    for (path, bytes) in &captured {
        for secret in secrets {
            assert!(
                !contains(bytes, secret),
                "{secret} is in {}",
                path.display()
            );
        }
    }
    booted.daemon.stop_and_join();
}

#[test]
fn a_failed_parent_does_not_orphan_the_child() {
    let pid = std::sync::atomic::AtomicI32::new(0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = Guarded(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap(),
        );
        pid.store(
            i32::try_from(child.0.id()).unwrap(),
            std::sync::atomic::Ordering::SeqCst,
        );
        panic!("the parent fails while its child runs");
    }));
    assert!(result.is_err());
    let pid = pid.load(std::sync::atomic::Ordering::SeqCst);
    assert!(pid > 0);
    let gone = (0..200).any(|_| {
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if alive {
            std::thread::sleep(Duration::from_millis(10));
        }
        !alive
    });
    assert!(gone, "the child {pid} outlived the failed parent");
}
