//! The loopback webhook receiver: verifies a delivery, de-duplicates it, maps it to wake-ups and queues them.
//! It never takes a pass lock and never waits on a worker; it only reads configuration and writes `deliveries`,
//! `wakeups` and `hook_sources`. Nothing from a payload (and no secret or signature) reaches a log line or a row.

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver as Queue, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiln_core::hooks::{Expect, ProjectUnit, Reject, Source, map_github, map_linear, verify_github, verify_linear};
use kiln_core::wake::{Reason, Window};

use crate::config::daemon::HooksConfig;
use crate::daemon::request;
use crate::daemon::scheduler::Clock;
use crate::daemon::units::{Unit, UnitLoop};
use crate::daemon::worker::Notify;
use crate::proxy::http::{Head, answer, remaining};
use crate::store::Store;

/// The two webhook secrets. Debug-printing never shows them.
pub struct Secrets {
    pub github: Vec<u8>,
    pub linear: Vec<u8>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets { github: <redacted>, linear: <redacted> }")
    }
}

/// What the receiver accepts beyond `[hooks]`: the units (each one's repositories and Linear projects, which come from
/// the configuration), and the merge window the queued wake-ups use.
pub struct Accept {
    pub units: Vec<Unit>,
    pub window: Window,
    /// The loops the daemon runs, each for one unit. A wake-up for any other is dropped: it has no worker to take it.
    pub loops: Vec<UnitLoop>,
}

/// Where the receiver's one line per delivery goes. The daemon passes its own log, so a test can read every line.
pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

/// Threads that act on deliveries, each with its own database connection.
const HANDLERS: usize = 4;
/// The limits put on a connection.
#[derive(Clone, Copy)]
struct Limits {
    /// Longest wait for one read.
    read: Duration,
    /// How long a connection has, from being accepted to being answered.
    lifetime: Duration,
    /// Connections served at once; more are dropped unanswered.
    max_conns: usize,
}

impl Limits {
    /// Deliveries are tiny, so ten seconds is generous.
    const DEFAULT: Limits = Limits { read: Duration::from_secs(5), lifetime: Duration::from_secs(10), max_conns: 64 };
}

/// A running receiver. Dropping it (or `stop`) ends its threads.
pub struct Receiver {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    #[cfg(test)]
    ctx: Arc<Ctx>,
}

impl Receiver {
    #[cfg_attr(not(test), expect(dead_code))] // the daemon drops it; only the tests stop it by name
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Receiver {
    /// Sets the stop flag and joins the front door and the handlers. An idle one sees the flag within a few hundred
    /// milliseconds; a handler acting on a delivery finishes it first, which the database's busy timeout bounds. Queued
    /// deliveries are dropped. The connection threads are not joined: each ends by itself shortly after its lifetime.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Starts the receiver on 127.0.0.1 only.
///
/// Design notes. Each connection has its own thread, which reads one request (see `request`), queues it for the
/// `HANDLERS` threads, waits for the outcome and closes. A client that stalls or lies holds only its own thread, and
/// only until its lifetime ends.
///
/// Order of work for a delivery: size, signature, freshness (Linear), delivery id, map, then queue each wake-up and
/// only then record the delivery id and `hook_sources.last_delivery`. The id is checked first without being
/// recorded, so a store error answers 500 with the id still unseen and the sender's retry succeeds; a repeat after
/// success is a 200 that does nothing. (Queueing is idempotent under the merge window, so two racing copies of one
/// delivery only collapse into one row.)
pub fn start(
    cfg: &HooksConfig,
    secrets: Secrets,
    store_path: &Path,
    notify: Arc<Notify>,
    clock: Arc<dyn Clock>,
    accept: Accept,
    log: LogFn,
) -> Result<Receiver, String> {
    start_with(cfg, secrets, store_path, notify, clock, accept, log, Limits::DEFAULT)
}

struct Ctx {
    public_host: String,
    tracker_org: String,
    default_branch: String,
    capture_dir: Option<PathBuf>,
    secrets: Secrets,
    accept: Accept,
    notify: Arc<Notify>,
    clock: Arc<dyn Clock>,
    log: LogFn,
    /// Test-only fault switch: the next request panics inside `process`.
    #[cfg(test)]
    panic_next: AtomicBool,
}

#[allow(clippy::too_many_arguments)]
fn start_with(
    cfg: &HooksConfig,
    secrets: Secrets,
    store_path: &Path,
    notify: Arc<Notify>,
    clock: Arc<dyn Clock>,
    accept: Accept,
    log: LogFn,
    limits: Limits,
) -> Result<Receiver, String> {
    let front = TcpListener::bind(("127.0.0.1", cfg.listen_port)).map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", cfg.listen_port))?;
    let addr = front.local_addr().map_err(|e| format!("cannot read the listening address: {e}"))?;
    let capture_dir = cfg.capture.then(|| store_path.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf).join("hook-capture"));
    let ctx = Arc::new(Ctx {
        public_host: cfg.public_host.clone(),
        tracker_org: cfg.tracker_org.clone(),
        default_branch: cfg.default_branch.clone(),
        capture_dir,
        secrets,
        accept,
        notify,
        clock,
        log,
        #[cfg(test)]
        panic_next: AtomicBool::new(false),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let (jobs, queue) = sync_channel::<Job>(limits.max_conns);
    let queue = Arc::new(Mutex::new(queue));
    let mut threads = Vec::new();
    for _ in 0..HANDLERS {
        // Each handler has its own connection; open them here so a bad database path fails the start.
        let store = Store::open(store_path).map_err(|e| e.to_string())?;
        let (ctx, queue, stop) = (ctx.clone(), queue.clone(), stop.clone());
        threads.push(std::thread::spawn(move || handler_loop(&ctx, &store, &queue, &stop)));
    }
    let (front_ctx, front_stop) = (ctx.clone(), stop.clone());
    threads.push(std::thread::spawn(move || {
        front_door(&front, &front_ctx, &jobs, &front_stop, limits);
    }));
    Ok(Receiver {
        addr,
        stop,
        threads,
        #[cfg(test)]
        ctx,
    })
}

/// A request for a hook route, read whole.
struct Delivery {
    source: Source,
    head: Head,
    body: Vec<u8>,
}

/// A delivery for a handler, and where its status goes.
struct Job {
    delivery: Delivery,
    reply: SyncSender<u16>,
}

fn handler_loop(ctx: &Ctx, store: &Store, queue: &Mutex<Queue<Job>>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        // The lock is held only while waiting for a job, never while acting on one.
        let job = queue.lock().unwrap_or_else(PoisonError::into_inner).recv_timeout(Duration::from_millis(100));
        match job {
            // The client may have given up: the delivery is taken all the same.
            Ok(job) => drop(job.reply.send(handle(ctx, store, &job.delivery))),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // What is still queued will not be taken: name it, so that it can be sent again.
    let queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
    while let Ok(job) = queue.try_recv() {
        dropped(ctx, &job.delivery, "shutting down, dropped");
    }
}

/// Accepts connections and serves each on its own thread. The listener is non-blocking and polled, so `stop` is seen
/// within a tick and an accept error (e.g. out of descriptors) cannot spin.
fn front_door(listener: &TcpListener, ctx: &Arc<Ctx>, jobs: &SyncSender<Job>, stop: &AtomicBool, limits: Limits) {
    // Every connection's thread holds one `live`, and drops it however it ends.
    let live = Arc::new(());
    let (mut full, mut cannot_spawn) = (false, false);
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        let client = match listener.accept() {
            Ok((client, _)) => client,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        // Some systems hand on the listener's non-blocking mode.
        if client.set_nonblocking(false).is_err() {
            continue;
        }
        let open = Arc::strong_count(&live) - 1;
        if first_of_a_spell(&mut full, open >= limits.max_conns) {
            (ctx.log)(format!("kiln-runtime daemon: hook connections are being dropped: {open} already open"));
        }
        if full {
            continue; // closed without an answer
        }
        let (slot, ctx, jobs) = (live.clone(), ctx.clone(), jobs.clone());
        let log = ctx.log.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            connection(client, &ctx, &jobs, limits);
        });
        if first_of_a_spell(&mut cannot_spawn, spawned.is_err())
            && let Err(e) = spawned
        {
            log(format!("kiln-runtime daemon: hook connections are being dropped: {e}"));
        }
    }
}

/// Reads one request, answers it and closes. Every connection serves one request, and the answer says so: a client that
/// pools connections (cloudflared does) could otherwise send a delivery on one this side had just closed, get a 502,
/// and the sender would not redeliver.
fn connection(mut client: TcpStream, ctx: &Ctx, jobs: &SyncSender<Job>, limits: Limits) {
    let deadline = Instant::now() + limits.lifetime;
    if client.set_write_timeout(Some(Duration::from_secs(5))).is_err() {
        return;
    }
    // Set once the request is a delivery, so that one refused while its body is read still shows in the log. A scanner's
    // requests never get that far.
    let mut routed = None;
    let read = request::read(&mut client, limits.read, deadline, |head| route(ctx, head).inspect(|source| routed = Some((*source, names(*source, head)))));
    if let (Err(refused), Some((source, (event, id)))) = (&read, routed) {
        let outcome = refused.map_or_else(|| "no whole body".to_string(), |status| format!("refused {status}"));
        (ctx.log)(hook_line(source, &event, &id, &outcome));
    }
    let status = match read {
        Ok((source, head, body)) => {
            let (reply, outcome) = sync_channel(1);
            if let Err(refused) = jobs.try_send(Job { delivery: Delivery { source, head, body }, reply }) {
                let (job, why) = match refused {
                    TrySendError::Full(job) => (job, "queue full, dropped"),
                    TrySendError::Disconnected(job) => (job, "shutting down, dropped"),
                };
                dropped(ctx, &job.delivery, why);
                return;
            }
            let Some(status) = remaining(deadline).and_then(|left| outcome.recv_timeout(left).ok()) else {
                return;
            };
            status
        }
        Err(Some(status)) => status,
        Err(None) => return,
    };
    answer(client, status, status_text(status), "", "text/plain; charset=utf-8", status_text(status).as_bytes());
}

/// Whether a request is a delivery, from its headers alone: the source it is from, or the status that refuses it.
fn route(ctx: &Ctx, head: &Head) -> Result<Source, u16> {
    let source = match head.target.as_str() {
        "/hooks/github" => Source::Github,
        "/hooks/linear" => Source::Linear,
        _ => return Err(404),
    };
    let host = header(head, "Host").map(host_of);
    if !host.is_some_and(|h| h.eq_ignore_ascii_case(&ctx.public_host) || matches!(h, "127.0.0.1" | "localhost" | "[::1]")) {
        return Err(404);
    }
    if head.method != "POST" {
        return Err(405);
    }
    Ok(source)
}

/// One delivery's outcome: the status, and the words for the log line.
struct Answer {
    status: u16,
    event: String,
    id: String,
    outcome: &'static str,
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "ok",
        400 => "bad request",
        401 => "unauthorized",
        404 => "not found",
        405 => "method not allowed",
        411 => "length required",
        413 => "payload too large",
        _ => "error",
    }
}

/// The first value of the header `name`, if it is text.
fn header<'a>(head: &'a Head, name: &'a str) -> Option<&'a str> {
    head.values(name).next().and_then(|v| std::str::from_utf8(v).ok())
}

/// The host part of a `Host` header value, without a port.
fn host_of(value: &str) -> &str {
    if value.starts_with('[') { value.split_once(']').map_or(value, |(h, _)| &value[..=h.len()]) } else { value.split(':').next().unwrap_or(value) }
}

/// Letters, digits, `_` and `-`, at most 40 of them; anything else is `unknown`.
fn clean_event(s: Option<&str>) -> String {
    match s {
        Some(e) if !e.is_empty() && e.len() <= 40 && e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') => e.to_string(),
        _ => "unknown".to_string(),
    }
}

/// A delivery id: at most 64 characters of letters, digits and `-`.
fn clean_id(s: Option<&str>) -> Option<&str> {
    s.filter(|i| !i.is_empty() && i.len() <= 64 && i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn handle(ctx: &Ctx, store: &Store, delivery: &Delivery) -> u16 {
    // A panic on hostile input must not take the handler thread with it: answer 500 and say only that it happened.
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(ctx, store, delivery))).unwrap_or_else(|_| Answer {
        status: 500,
        event: "?".to_string(),
        id: "?".to_string(),
        outcome: "panic",
    });
    let Answer { status, event, id, outcome } = answer;
    (ctx.log)(hook_line(delivery.source, &event, &id, outcome));
    status
}

/// The delivery id of a request from `source`, if it has a usable one.
fn delivery_id(source: Source, head: &Head) -> Option<&str> {
    clean_id(header(head, if source == Source::Github { "X-GitHub-Delivery" } else { "Linear-Delivery" }))
}

/// The one line per delivery, whether or not a handler took it. `event` and `id` are cleaned, and `?` when not known.
fn hook_line(source: Source, event: &str, id: &str, outcome: &str) -> String {
    format!("kiln-runtime daemon: hook {} {event} {id} -> {outcome}", source.name())
}

/// The event and delivery id as the headers name them, cleaned: what a line says of a delivery no handler read.
/// Linear's event is in the body, which only a handler reads.
fn names(source: Source, head: &Head) -> (String, String) {
    let named = header(head, "X-GitHub-Event").filter(|_| source == Source::Github);
    let event = named.map_or_else(|| "?".to_string(), |e| clean_event(Some(e)));
    (event, delivery_id(source, head).unwrap_or("?").to_string())
}

/// Logs a delivery that was read whole and will not be acted on.
fn dropped(ctx: &Ctx, delivery: &Delivery, why: &str) {
    let (event, id) = names(delivery.source, &delivery.head);
    (ctx.log)(hook_line(delivery.source, &event, &id, why));
}

/// Whether this is the first failure since the last success: a lasting trouble is logged once, not once a connection.
fn first_of_a_spell(said: &mut bool, failing: bool) -> bool {
    let first = failing && !*said;
    *said = failing;
    first
}

/// What the daemon accepts for one repository of the unit `product`; `projects` and `products` are those of every unit.
fn expect_for<'a>(ctx: &'a Ctx, repo: &'a str, product: &'a str, units: &'a [ProjectUnit], products: &'a [String]) -> Expect<'a> {
    Expect { repo, product, products, tracker_org: &ctx.tracker_org, linear_projects: units, default_branch: &ctx.default_branch }
}

fn process(ctx: &Ctx, store: &Store, delivery: &Delivery) -> Answer {
    #[cfg(test)]
    if ctx.panic_next.swap(false, Ordering::SeqCst) {
        panic!("injected fault");
    }
    let Delivery { source, ref head, ref body } = *delivery;
    let now = ctx.clock.wall();
    let sig_header = header(head, if source == Source::Github { "X-Hub-Signature-256" } else { "Linear-Signature" });
    let github_event = header(head, "X-GitHub-Event");
    let id_for_log = delivery_id(source, head).unwrap_or("?").to_string();
    let refuse = |status: u16, event: &str, outcome: &'static str| Answer { status, event: event.to_string(), id: id_for_log.clone(), outcome };

    let verified = match source {
        Source::Github => verify_github(&ctx.secrets.github, body, sig_header),
        Source::Linear => verify_linear(&ctx.secrets.linear, body, sig_header, now.saturating_mul(1000)),
    };
    match verified {
        Ok(()) => {}
        Err(Reject::MissingSignature) => return refuse(401, "?", "no signature"),
        Err(Reject::BadSignature) => return refuse(401, "?", "bad signature"),
        Err(Reject::Stale) => return refuse(401, "?", "stale"),
        Err(Reject::BadBody) => return refuse(400, "?", "bad body"),
    }
    // Only now, with the signature good, is the body parsed.
    let event = match source {
        Source::Github => clean_event(github_event),
        Source::Linear => clean_event(serde_json::from_slice::<serde_json::Value>(body).ok().as_ref().and_then(|v| v.get("type")).and_then(|t| t.as_str())),
    };
    if let Some(dir) = &ctx.capture_dir
        && capture(dir, source, &event, body).is_err()
    {
        (ctx.log)(format!("kiln-runtime daemon: hook {} {event} {id_for_log} -> capture failed", source.name()));
    }
    let Some(id) = delivery_id(source, head) else {
        return refuse(400, &event, "no delivery id");
    };
    match store.has_delivery(source, id) {
        Ok(true) => return refuse(200, &event, "duplicate"),
        Ok(false) => {}
        Err(_) => return refuse(500, &event, "store error"),
    }
    let products: Vec<String> = ctx.accept.units.iter().map(|u| u.name.clone()).collect();
    let projects: Vec<ProjectUnit> =
        ctx.accept.units.iter().flat_map(|u| u.projects.iter().map(|project| ProjectUnit { project: project.clone(), product: u.name.clone() })).collect();
    let wakes = match source {
        // A delivery names one repository; it is accepted when a unit lists it, compared exactly, and wakes that unit.
        Source::Github => ctx
            .accept
            .units
            .iter()
            .flat_map(|u| u.repos.iter().map(move |repo| (repo, &u.name)))
            .flat_map(|(repo, product)| map_github(github_event.unwrap_or(""), body, &expect_for(ctx, repo, product, &projects, &products)))
            .collect(),
        // Linear's mapping never reads the repository.
        Source::Linear => map_linear(body, &expect_for(ctx, "", "", &projects, &products)),
    };
    let reason = if source == Source::Github { Reason::Github } else { Reason::Linear };
    // Still a 200 with the delivery recorded: only the wake-ups of loops this daemon does not run for the unit are dropped.
    let wakes: Vec<_> = wakes.into_iter().filter(|w| ctx.accept.loops.iter().any(|(kind, unit)| *kind == w.kind && *unit == w.product)).collect();
    let queued = !wakes.is_empty();
    let stored = wakes
        .into_iter()
        .try_for_each(|w| store.enqueue(kiln_core::wake::Wake { reason, ..w }, now, ctx.accept.window).map(drop))
        .and_then(|()| store.touch_hook_source(source, now))
        .and_then(|()| store.record_delivery(source, id, now).map(drop));
    if stored.is_err() {
        return refuse(500, &event, "store error");
    }
    if queued {
        ctx.notify.notify();
    }
    refuse(200, &event, if queued { "queued" } else { "nothing to queue" })
}

/// Writes the verified raw body to `<dir>/<source>-<event>.json`, mode 0600, in a 0700 folder.
fn capture(dir: &Path, source: Source, event: &str, body: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?; // a folder that already existed too
    let path = dir.join(format!("{}-{event}.json", source.name()));
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(body)
}

#[cfg(test)]
mod tests {
    use kiln_core::wake::LoopKind;

    use super::*;
    use crate::daemon::units::every_loop;
    use crate::proxy::http::MAX_HEAD;
    use hmac::{Hmac, KeyInit, Mac};
    use kiln_core::hooks::Source;
    use rusqlite::Connection;
    use sha2::Sha256;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::AtomicI64;

    const GH_SECRET: &[u8] = b"gh-secret-value-1";
    const LIN_SECRET: &[u8] = b"lin-secret-value-2";
    const NOW: i64 = 1_796_904_000; // the fixtures' webhookTimestamp, in seconds
    const W: Window = Window { delay: 3, cap: 30 };

    const ALL: [LoopKind; 4] = [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Implement];
    const PUSH_MAIN: &str = include_str!("../../tests/fixtures/hooks/github_push_main.json");
    const PR: &str = include_str!("../../tests/fixtures/hooks/github_pull_request.json");
    const L_COMMENT: &str = include_str!("../../tests/fixtures/hooks/linear_comment_create.json");
    const L_OTHER_ORG: &str = include_str!("../../tests/fixtures/hooks/linear_other_org.json");

    struct FakeClock(AtomicI64);

    impl Clock for FakeClock {
        fn wall(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
        fn mono_ms(&self) -> u64 {
            0
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        hex(&mac.finalize().into_bytes())
    }

    fn unit(name: &str, repos: &[&str], projects: &[&str]) -> Unit {
        Unit { name: name.to_string(), repos: repos.iter().map(|r| r.to_string()).collect(), projects: projects.iter().map(|p| p.to_string()).collect() }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        rx: Option<Receiver>,
        clock: Arc<FakeClock>,
        notify: Arc<Notify>,
        logs: Arc<Mutex<Vec<String>>>,
        agent: ureq::Agent,
    }

    impl Harness {
        fn new(capture: bool) -> Harness {
            Harness::with_limits(capture, Limits::DEFAULT)
        }

        fn with_limits(capture: bool, limits: Limits) -> Harness {
            Harness::with_setup(capture, limits, ALL.to_vec())
        }

        fn with_setup(capture: bool, limits: Limits, kinds: Vec<LoopKind>) -> Harness {
            Harness::with_units(capture, limits, kinds, vec![unit("a", &["landovskis/cityloom"], &["proj-1"])])
        }

        fn with_units(capture: bool, limits: Limits, kinds: Vec<LoopKind>, units: Vec<Unit>) -> Harness {
            let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
            let loops = every_loop(&kinds, &names);
            Harness::with_loops(capture, limits, loops, units)
        }

        fn with_loops(capture: bool, limits: Limits, loops: Vec<UnitLoop>, units: Vec<Unit>) -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("state").join("t.db");
            crate::store::Store::open(&db).unwrap();
            let cfg = HooksConfig {
                listen_port: 0,
                public_host: "hooks.example.com".to_string(),
                code_host_secret_file: "unused".into(),
                tracker_secret_file: "unused".into(),
                tracker_org: "org-1".to_string(),
                default_branch: "main".to_string(),
                silent_secs: 1800,
                capture,
            };
            let clock = Arc::new(FakeClock(AtomicI64::new(NOW)));
            let notify = Arc::new(Notify::new());
            let logs = Arc::new(Mutex::new(Vec::new()));
            let sink = logs.clone();
            let log: LogFn = Arc::new(move |l| sink.lock().unwrap().push(l));
            let accept = Accept { units, window: W, loops };
            let secrets = Secrets { github: GH_SECRET.to_vec(), linear: LIN_SECRET.to_vec() };
            let rx = start_with(&cfg, secrets, &db, notify.clone(), clock.clone(), accept, log, limits).unwrap();
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            Harness { _dir: dir, db, rx: Some(rx), clock, notify, logs, agent }
        }

        fn addr(&self) -> SocketAddr {
            self.rx.as_ref().unwrap().addr
        }

        fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> u16 {
            let url = format!("http://{}{path}", self.addr());
            let mut req = ureq::http::Request::builder().method(method).uri(url);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let resp = self.agent.run(req.body(body.to_vec()).unwrap()).unwrap();
            resp.status().as_u16()
        }

        fn github(&self, event: &str, id: &str, body: &str) -> u16 {
            let sig = format!("sha256={}", sign(GH_SECRET, body.as_bytes()));
            self.send("POST", "/hooks/github", &[("X-GitHub-Event", event), ("X-GitHub-Delivery", id), ("X-Hub-Signature-256", &sig)], body.as_bytes())
        }

        fn linear(&self, id: &str, body: &str) -> u16 {
            let sig = sign(LIN_SECRET, body.as_bytes());
            self.send("POST", "/hooks/linear", &[("Linear-Delivery", id), ("Linear-Signature", &sig)], body.as_bytes())
        }

        fn count(&self, table: &str) -> i64 {
            Connection::open(&self.db).unwrap().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
        }

        /// Every queued wake-up as `(kind, product)`, sorted.
        fn wakes(&self) -> Vec<(String, String)> {
            let db = Connection::open(&self.db).unwrap();
            let mut stmt = db.prepare("SELECT kind, product FROM wakeups ORDER BY kind, product").unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        }

        fn log_lines(&self) -> Vec<String> {
            self.logs.lock().unwrap().clone()
        }
    }

    #[test]
    fn good_github_delivery_queues_wakes_and_answers_200() {
        let h = Harness::new(false);
        let seen = h.notify.epoch();
        assert_eq!(h.github("push", "11111111-aaaa", PUSH_MAIN), 200);
        // A push to the default branch wakes merge, deploy and the whole implement loop.
        assert_eq!(h.count("wakeups"), 3);
        assert_eq!(h.count("deliveries"), 1);
        let db = Connection::open(&h.db).unwrap();
        let last: i64 = db.query_row("SELECT last_delivery FROM hook_sources WHERE source = 'github'", [], |r| r.get(0)).unwrap();
        assert_eq!(last, NOW);
        let reasons: i64 = db.query_row("SELECT COUNT(*) FROM wakeups WHERE reason = 'github' AND not_before = ?1", [NOW + 3], |r| r.get(0)).unwrap();
        assert_eq!(reasons, 3);
        assert!(h.notify.epoch() > seen, "the workers are told");
        assert_eq!(h.log_lines(), vec!["kiln-runtime daemon: hook github push 11111111-aaaa -> queued".to_string()]);
    }

    #[test]
    fn bad_signature_is_401_and_leaves_no_rows() {
        let h = Harness::new(false);
        let body = PUSH_MAIN.as_bytes();
        let wrong = format!("sha256={}", sign(b"not-the-secret", body));
        assert_eq!(h.send("POST", "/hooks/github", &[("X-GitHub-Event", "push"), ("X-GitHub-Delivery", "d1"), ("X-Hub-Signature-256", &wrong)], body), 401);
        assert_eq!(h.send("POST", "/hooks/github", &[("X-GitHub-Event", "push"), ("X-GitHub-Delivery", "d1")], body), 401, "no signature header");
        assert_eq!(h.send("POST", "/hooks/linear", &[("Linear-Delivery", "d2"), ("Linear-Signature", "00")], L_COMMENT.as_bytes()), 401);
        for t in ["wakeups", "deliveries", "hook_sources"] {
            assert_eq!(h.count(t), 0, "{t}");
        }
    }

    #[test]
    fn stale_linear_timestamp_is_401() {
        let h = Harness::new(false);
        assert_eq!(h.linear("l1", L_COMMENT), 200);
        h.clock.0.store(NOW + 120, Ordering::SeqCst);
        assert_eq!(h.linear("l2", L_COMMENT), 401);
        assert_eq!(h.count("deliveries"), 1);
        assert_eq!(h.count("wakeups"), 2);
    }

    #[test]
    fn a_repeat_delivery_is_200_and_queues_nothing_more() {
        let h = Harness::new(false);
        assert_eq!(h.github("push", "same-id", PUSH_MAIN), 200);
        let before = h.count("wakeups");
        let seen = h.notify.epoch();
        assert_eq!(h.github("push", "same-id", PUSH_MAIN), 200);
        assert_eq!(h.count("wakeups"), before);
        assert_eq!(h.count("deliveries"), 1);
        assert_eq!(h.notify.epoch(), seen);
        assert!(h.log_lines()[1].ends_with("-> duplicate"));
    }

    #[test]
    fn a_wake_for_a_loop_not_run_is_dropped_but_the_delivery_is_recorded() {
        // A push to main wakes merge, deploy and implement; this daemon runs only merge.
        let h = Harness::with_setup(false, Limits::DEFAULT, vec![LoopKind::Merge]);
        assert_eq!(h.github("push", "d-1", PUSH_MAIN), 200);
        assert_eq!(h.count("deliveries"), 1);
        let kinds: Vec<String> =
            Connection::open(&h.db).unwrap().prepare("SELECT kind FROM wakeups").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(kinds, vec!["merge".to_string()], "only the loop the daemon runs was woken");
        // A delivery that wakes only loops not run queues nothing, still 200 and recorded.
        let h = Harness::with_setup(false, Limits::DEFAULT, vec![LoopKind::Deploy]);
        let seen = h.notify.epoch();
        assert_eq!(h.linear("l-1", L_COMMENT), 200);
        assert_eq!(h.count("wakeups"), 0);
        assert_eq!(h.count("deliveries"), 1);
        assert_eq!(h.notify.epoch(), seen, "nothing to wake");
        assert!(h.log_lines().last().unwrap().ends_with("-> nothing to queue"));
    }

    #[test]
    fn the_same_id_from_the_other_source_is_a_new_delivery() {
        let h = Harness::new(false);
        assert_eq!(h.github("push", "shared-id", PUSH_MAIN), 200);
        assert_eq!(h.linear("shared-id", L_COMMENT), 200);
        assert_eq!(h.count("deliveries"), 2);
        // github: merge, deploy and the whole implement loop; linear: intake, and an implement wake the whole loop covers
        assert_eq!(h.count("wakeups"), 4);
    }

    #[test]
    fn other_paths_methods_and_hosts_are_refused() {
        let h = Harness::new(false);
        let sig = format!("sha256={}", sign(GH_SECRET, PUSH_MAIN.as_bytes()));
        let good = [("X-GitHub-Event", "push"), ("X-GitHub-Delivery", "d1"), ("X-Hub-Signature-256", sig.as_str())];
        let body = PUSH_MAIN.as_bytes();
        assert_eq!(h.send("POST", "/", &good, body), 404);
        assert_eq!(h.send("POST", "/hooks/other", &good, body), 404);
        assert_eq!(h.send("POST", "/hooks/github/", &good, body), 404);
        assert_eq!(h.send("GET", "/hooks/github", &[], b""), 405);
        assert_eq!(h.send("PUT", "/hooks/linear", &[], b""), 405);
        assert_eq!(h.send("DELETE", "/hooks/github", &[], b""), 405);
        let mut evil = good.to_vec();
        evil.push(("Host", "evil.example.com"));
        assert_eq!(h.send("POST", "/hooks/github", &evil, body), 404);
        let mut loopback_name = good.to_vec();
        loopback_name.push(("Host", "localhost:8731"));
        assert_eq!(h.send("POST", "/hooks/github", &loopback_name, body), 200);
        let mut public = good.to_vec();
        public.push(("Host", "Hooks.Example.com"));
        assert_eq!(h.send("POST", "/hooks/github", &public, body), 200, "the public host, with any case");
        assert_eq!(h.count("deliveries"), 1, "only the two good ones were taken, and they share an id");
    }

    #[test]
    fn an_oversized_body_is_413() {
        let h = Harness::new(false);
        let big = vec![b'a'; 1024 * 1024 + 1];
        // The connection now closes right after the 413, so a client still sending its megabyte may see a reset
        // instead of the answer: either way nothing was taken.
        let request = ureq::http::Request::builder()
            .method("POST")
            .uri(format!("http://{}/hooks/github", h.addr()))
            .header("X-GitHub-Event", "push")
            .header("X-GitHub-Delivery", "d1")
            .body(big)
            .unwrap();
        if let Ok(resp) = h.agent.run(request) {
            assert_eq!(resp.status().as_u16(), 413);
        }
        assert_eq!(h.count("deliveries"), 0);
        // A lying Content-Length cannot get past the cap either: the read itself is bounded.
        let mut s = TcpStream::connect(h.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(s, "POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..17 {
            if write!(s, "{:x}\r\n", chunk.len()).is_err() || s.write_all(&chunk).is_err() || s.write_all(b"\r\n").is_err() {
                break; // the receiver already refused and closed
            }
        }
        let mut reply = String::new();
        let _ = s.read_to_string(&mut reply);
        assert!(reply.starts_with("HTTP/1.1 413"), "{reply:?}");
    }

    #[test]
    fn every_answer_closes_the_connection() {
        let h = Harness::new(false);
        let raw = |head: &str, body: &str| -> String {
            let mut s = TcpStream::connect(h.addr()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            write!(s, "{head}Host: hooks.example.com\r\nContent-Length: {}\r\n\r\n{body}", if body.is_empty() { 2_000_000 } else { body.len() }).unwrap();
            let mut reply = String::new();
            let _ = s.read_to_string(&mut reply);
            reply
        };
        let sig = format!("sha256={}", sign(GH_SECRET, PUSH_MAIN.as_bytes()));
        let ok = raw(&format!("POST /hooks/github HTTP/1.1\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: c-1\r\nX-Hub-Signature-256: {sig}\r\n"), PUSH_MAIN);
        let bad = raw("POST /hooks/github HTTP/1.1\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: c-2\r\nX-Hub-Signature-256: sha256=00\r\n", "{}");
        let missing = raw("POST /nope HTTP/1.1\r\n", "{}");
        let big = raw("POST /hooks/github HTTP/1.1\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: c-3\r\n", "");
        for (reply, status) in [(ok, "200"), (bad, "401"), (missing, "404"), (big, "413")] {
            assert!(reply.starts_with(&format!("HTTP/1.1 {status}")), "{reply:?}");
            assert!(reply.to_ascii_lowercase().contains("connection: close"), "{status} does not close the connection: {reply:?}");
        }
    }

    /// Writes each part (with a pause between), then reads until the receiver ends the connection. Returns what came
    /// back, how long it took, and whether the read ended by EOF (not by a timeout or an error).
    fn exchange(h: &Harness, parts: &[&[u8]]) -> (String, Duration, bool) {
        let started = Instant::now();
        let mut s = TcpStream::connect(h.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        for part in parts {
            let _ = s.write_all(part);
            std::thread::sleep(Duration::from_millis(200));
        }
        let (mut reply, mut buf, mut eof) = (Vec::new(), [0u8; 4096], false);
        loop {
            match s.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => reply.extend_from_slice(&buf[..n]),
                // A reset after the answer is the peer closing: the answer is what counts.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                    eof = true;
                    break;
                }
                Err(_) => break,
            }
        }
        (String::from_utf8_lossy(&reply).to_string(), started.elapsed(), eof)
    }

    /// A signed `POST /hooks/github` for delivery `id`, with `extra` header lines (each ending in CRLF).
    fn signed_post(id: &str, extra: &str) -> Vec<u8> {
        let sig = format!("sha256={}", sign(GH_SECRET, PUSH_MAIN.as_bytes()));
        format!(
            "POST /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: {id}\r\nX-Hub-Signature-256: {sig}\r\n{extra}Content-Length: {}\r\n\r\n{PUSH_MAIN}",
            PUSH_MAIN.len()
        )
        .into_bytes()
    }

    fn answers(reply: &str) -> usize {
        reply.matches("HTTP/1.1 ").count()
    }

    /// A length no body has, on a request that need not be signed: the receiver must neither allocate it nor die of
    /// it. More of them than there are handlers, so that one lost to each would leave none.
    fn survives_a_declared_length(length: &str) {
        let h = Harness::new(false);
        let hostile = format!("POST /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\nContent-Length: {length}\r\n\r\n");
        for _ in 0..=HANDLERS {
            let (reply, _, eof) = exchange(&h, &[hostile.as_bytes()]);
            assert!(reply.starts_with("HTTP/1.1 413"), "{reply:?}");
            assert!(eof);
        }
        let (reply, _, _) = exchange(&h, &[&signed_post("after-hostile", "")]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
    }

    #[test]
    fn the_largest_content_length_does_not_stop_the_receiver() {
        survives_a_declared_length("18446744073709551615");
    }

    #[test]
    fn a_content_length_no_allocation_can_hold_does_not_stop_the_receiver() {
        survives_a_declared_length("4611686018427387904");
    }

    #[test]
    fn a_client_sent_keep_alive_or_upgrade_cannot_keep_the_connection_open() {
        let h = Harness::new(false);
        for (id, extra) in [("k-1", "Connection: keep-alive\r\n"), ("k-2", "Upgrade: websocket\r\nConnection: Upgrade\r\n")] {
            let (reply, took, eof) = exchange(&h, &[&signed_post(id, extra)]);
            assert!(reply.starts_with("HTTP/1.1 200"), "{extra:?}: {reply:?}");
            assert!(reply.to_ascii_lowercase().contains("connection: close"), "{extra:?}: {reply:?}");
            assert!(eof && took < Duration::from_secs(3), "{extra:?}: ended by eof={eof} after {took:?}");
        }
        assert_eq!(h.count("deliveries"), 2);
    }

    #[test]
    fn two_pipelined_requests_get_exactly_one_answer() {
        let h = Harness::new(false);
        let mut both = signed_post("p-1", "");
        both.extend(signed_post("p-2", ""));
        let (reply, took, eof) = exchange(&h, &[&both]);
        assert_eq!(answers(&reply), 1, "{reply:?}");
        assert!(eof && took < Duration::from_secs(3), "eof={eof} after {took:?}");
        assert_eq!(h.count("deliveries"), 1, "the second request was served");
    }

    #[test]
    fn a_bare_lf_request_is_closed_unanswered() {
        let h = Harness::new(false);
        let lf = "POST /hooks/github HTTP/1.1\nHost: hooks.example.com\nX-GitHub-Event: push\nX-GitHub-Delivery: lf-1\nContent-Length: 2\n\n{}";
        let (reply, took, eof) = exchange(&h, &[lf.as_bytes()]);
        assert_eq!(answers(&reply), 0, "a bare-LF request was answered: {reply:?}");
        assert!(eof && took < Duration::from_secs(3), "eof={eof} after {took:?}");
        assert_eq!((h.count("deliveries"), h.count("wakeups")), (0, 0));
        // The same without any CR in the first chunk but a body that holds a CRLF: still not taken.
        let sneaky = "POST /hooks/github HTTP/1.1\nHost: x\n\nbody\r\n";
        let (reply, _, eof) = exchange(&h, &[sneaky.as_bytes()]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof);
        assert_eq!(h.count("deliveries"), 0);
    }

    #[test]
    fn a_request_line_split_across_writes_still_closes() {
        let h = Harness::new(false);
        let whole = signed_post("s-1", "");
        let (first, rest) = whole.split_at(14); // inside the request line
        let (reply, took, eof) = exchange(&h, &[first, rest]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
        assert_eq!(answers(&reply), 1);
        assert!(reply.to_ascii_lowercase().contains("connection: close"), "{reply:?}");
        assert!(eof && took < Duration::from_secs(3), "eof={eof} after {took:?}");
        assert_eq!(h.count("deliveries"), 1);
    }

    #[test]
    fn a_request_line_that_never_ends_is_closed_unanswered() {
        let h = Harness::new(false);
        let (reply, took, eof) = exchange(&h, &[&vec![b'a'; MAX_HEAD + 1]]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof && took < Duration::from_secs(3), "eof={eof} after {took:?}");
    }

    #[test]
    fn an_unconfigured_project_is_200_and_queues_nothing() {
        let h = Harness::new(false);
        assert_eq!(h.linear("l1", L_OTHER_ORG), 200);
        assert_eq!(h.count("wakeups"), 0);
        assert_eq!(h.count("deliveries"), 1, "it was a good delivery, only it reaches nothing");
        assert_eq!(h.github("pull_request", "g1", &PR.replace("landovskis/cityloom", "someone/else")), 200);
        assert_eq!(h.count("wakeups"), 0);
        assert_eq!(h.github("ping", "g2", "{}"), 200, "an unknown event");
        assert_eq!(h.count("wakeups"), 0);
    }

    #[test]
    fn a_delivery_for_any_listed_repository_is_accepted_and_others_are_dropped() {
        let units = vec![unit("a", &["a/x"], &[]), unit("b", &["b/y"], &[])];
        let h = Harness::with_units(false, Limits::DEFAULT, ALL.to_vec(), units);
        for (i, repo) in ["a/x", "b/y"].into_iter().enumerate() {
            assert_eq!(h.github("pull_request", &format!("m{i}"), &PR.replace("landovskis/cityloom", repo)), 200);
            assert!(h.log_lines().last().unwrap().ends_with("-> queued"), "{repo}: {:?}", h.log_lines());
        }
        assert_eq!(h.github("pull_request", "m9", &PR.replace("landovskis/cityloom", "c/z")), 200);
        assert!(h.log_lines().last().unwrap().ends_with("-> nothing to queue"), "c/z is not a paired repository");
    }

    fn products_of(wakes: &[(String, String)]) -> Vec<&str> {
        wakes.iter().map(|(_, p)| p.as_str()).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
    }

    #[test]
    fn a_github_delivery_queues_wakes_for_the_product_that_lists_its_repository() {
        let units = vec![unit("a", &["a/x"], &[]), unit("b", &["b/y", "b/z"], &[])];
        let h = Harness::with_units(false, Limits::DEFAULT, ALL.to_vec(), units);
        assert_eq!(h.github("pull_request", "m1", &PR.replace("landovskis/cityloom", "b/z")), 200);
        let wakes = h.wakes();
        assert!(!wakes.is_empty());
        assert_eq!(products_of(&wakes), ["b"], "{wakes:?}");
        assert_eq!(h.github("pull_request", "m2", &PR.replace("landovskis/cityloom", "a/x")), 200);
        assert_eq!(products_of(&h.wakes()), ["a", "b"]);
    }

    #[test]
    fn a_linear_delivery_with_a_project_queues_wakes_for_that_products_loops_only() {
        let units = vec![unit("a", &[], &["proj-0"]), unit("b", &[], &["proj-1"])];
        let h = Harness::with_units(false, Limits::DEFAULT, ALL.to_vec(), units);
        assert_eq!(h.linear("l1", L_COMMENT), 200);
        let wakes = h.wakes();
        assert!(!wakes.is_empty());
        assert_eq!(products_of(&wakes), ["b"], "{wakes:?}");
    }

    #[test]
    fn a_linear_delivery_without_a_project_queues_wakes_for_every_product() {
        let units = vec![unit("a", &[], &["proj-0"]), unit("b", &[], &["proj-1"])];
        let h = Harness::with_units(false, Limits::DEFAULT, ALL.to_vec(), units);
        let body = L_COMMENT.replace("\"projectId\": \"proj-1\",", "");
        assert_ne!(body, L_COMMENT, "the project id is in the fixture");
        assert_eq!(h.linear("l1", &body), 200);
        assert_eq!(products_of(&h.wakes()), ["a", "b"]);
    }

    #[test]
    fn a_wake_is_dropped_for_the_unit_the_loop_does_not_run_for_and_queued_for_the_other() {
        let units = vec![unit("a", &["a/x"], &["proj-0"]), unit("b", &["b/y"], &["proj-1"])];
        let mut loops = every_loop(&ALL, &["a", "b"]);
        loops.retain(|l| *l != (LoopKind::Implement, "b".to_string()));
        let h = Harness::with_loops(false, Limits::DEFAULT, loops, units);
        // GitHub: a push to each one's default branch; Linear: a delivery without a project, for both.
        for (id, repo) in [("g1", "a/x"), ("g2", "b/y")] {
            assert_eq!(h.github("push", id, &PUSH_MAIN.replace("landovskis/cityloom", repo)), 200);
        }
        assert_eq!(h.linear("l1", &L_COMMENT.replace("\"projectId\": \"proj-1\",", "")), 200);
        let wakes = h.wakes();
        let of = |product: &str| wakes.iter().filter(|(_, p)| p == product).map(|(k, _)| k.as_str()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(of("a"), ["deploy", "implement", "intake", "merge"].into());
        assert_eq!(of("b"), ["deploy", "intake", "merge"].into());
    }

    #[test]
    fn a_linear_delivery_for_a_project_no_product_has_is_dropped() {
        let units = vec![unit("a", &[], &["proj-0"]), unit("b", &[], &["proj-2"])];
        let h = Harness::with_units(false, Limits::DEFAULT, ALL.to_vec(), units);
        assert_eq!(h.linear("l1", L_COMMENT), 200);
        assert_eq!(h.count("wakeups"), 0);
        assert_eq!(h.count("deliveries"), 1);
    }

    #[test]
    fn a_store_error_is_500_and_the_id_is_not_recorded() {
        let h = Harness::new(false);
        Connection::open(&h.db).unwrap().execute_batch("DROP TABLE wakeups").unwrap();
        assert_eq!(h.github("push", "retry-me", PUSH_MAIN), 500);
        assert_eq!(h.count("deliveries"), 0);
        assert_eq!(h.count("hook_sources"), 0);
        // The sender retries once the store is back: the same id is then a new delivery.
        crate::store::Store::open(&h.db).unwrap();
        assert_eq!(h.github("push", "retry-me", PUSH_MAIN), 200);
        assert_eq!(h.count("wakeups"), 3);
        assert_eq!(h.count("deliveries"), 1);
        assert!(h.log_lines()[0].ends_with("-> store error"));
    }

    #[test]
    fn a_slow_client_is_cut_off_and_does_not_block_the_next() {
        let h = Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime: Duration::from_secs(5), max_conns: 64 });
        // One client stops in the middle of its headers, another in the middle of its body.
        let mut a = TcpStream::connect(h.addr()).unwrap();
        a.write_all(b"POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nX-GitHub-Ev").unwrap();
        let mut b = TcpStream::connect(h.addr()).unwrap();
        b.write_all(b"POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 500\r\n\r\n{\"half\":").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(h.github("push", "good-1", PUSH_MAIN), 200);
        // Both are closed by the receiver within a few timeouts, not held open.
        for s in [&mut a, &mut b] {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let started = std::time::Instant::now();
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
            assert!(started.elapsed() < Duration::from_secs(4), "still open after {:?}", started.elapsed());
        }
        assert_eq!(h.github("push", "good-2", PUSH_MAIN), 200);
    }

    /// Another writer takes the database for `held`, so no handler can answer until it lets go.
    fn hold_database(h: &Harness, held: Duration) -> std::thread::JoinHandle<()> {
        let db = Connection::open(&h.db).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(held);
            db.execute_batch("COMMIT").unwrap();
        })
    }

    fn short_read(lifetime: Duration) -> Harness {
        Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime, max_conns: 64 })
    }

    #[test]
    fn an_answer_slower_than_the_read_timeout_still_reaches_the_client() {
        let h = short_read(Duration::from_secs(8));
        let writer = hold_database(&h, Duration::from_millis(1200));
        assert_eq!(h.github("push", "slow-answer", PUSH_MAIN), 200);
        writer.join().unwrap();
    }

    #[test]
    fn an_answer_slower_than_five_seconds_still_reaches_the_client() {
        let h = short_read(Duration::from_secs(9));
        let writer = hold_database(&h, Duration::from_millis(5500));
        assert_eq!(h.github("push", "very-slow-answer", PUSH_MAIN), 200);
        writer.join().unwrap();
    }

    #[test]
    fn a_body_sent_after_its_headers_also_waits_for_a_slow_answer() {
        // A longer read timeout than the others: the gap between the two writes must stay inside it on a loaded machine.
        let h = Harness::with_limits(false, Limits { read: Duration::from_secs(2), lifetime: Duration::from_secs(8), max_conns: 64 });
        let writer = hold_database(&h, Duration::from_secs(3));
        let request = signed_post("late-body", "");
        let (head, body) = request.split_at(request.len() - PUSH_MAIN.len());
        let (reply, _, _) = exchange(&h, &[head, body]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
        writer.join().unwrap();
    }

    #[test]
    fn a_whole_request_with_no_answer_is_closed_at_the_lifetime() {
        let h = short_read(Duration::from_millis(1500));
        let writer = hold_database(&h, Duration::from_secs(4));
        let (reply, took, eof) = exchange(&h, &[&signed_post("no-answer", "")]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof && took >= Duration::from_millis(1400) && took < Duration::from_secs(3), "eof={eof} after {took:?}");
        writer.join().unwrap();
    }

    /// A signed push sent chunked, in two chunks, with an extension on one.
    fn chunked_post(id: &str) -> String {
        let sig = format!("sha256={}", sign(GH_SECRET, PUSH_MAIN.as_bytes()));
        let (a, b) = PUSH_MAIN.split_at(PUSH_MAIN.len() / 2);
        format!(
            "POST /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: {id}\r\nX-Hub-Signature-256: {sig}\r\nTransfer-Encoding: Chunked\r\n\r\n{:x}\r\n{a}\r\n{:X};x=y\r\n{b}\r\n0\r\n\r\n",
            a.len(),
            b.len()
        )
    }

    #[test]
    fn a_chunked_request_waits_for_a_slow_answer_like_any_other() {
        let h = short_read(Duration::from_secs(8));
        let writer = hold_database(&h, Duration::from_millis(1200));
        let (reply, _, _) = exchange(&h, &[chunked_post("chunked").as_bytes()]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
        assert_eq!(h.count("deliveries"), 1);
        writer.join().unwrap();
    }

    /// Requests whose framing is read one way or not at all. Each is refused, and the receiver goes on.
    #[test]
    fn a_request_with_doubtful_framing_is_refused() {
        let h = Harness::new(false);
        let huge = "4611686018427387904";
        let start = "POST /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\n";
        for (rest, status) in [
            (format!("cOnTeNt-LeNgTh: {huge}\r\n\r\n"), "413"),
            (format!(" Content-Length: {huge}\r\n\r\n"), "400"),
            (format!("\tContent-Length: {huge}\r\n\r\n"), "400"),
            (format!("Content-Length : {huge}\r\n\r\n"), "400"),
            (format!("Content-Length: 0\r\nContent-Length: {huge}\r\n\r\n"), "400"),
            (format!("Content-Length: {huge}\r\nContent-Length: 0\r\n\r\n"), "400"),
            ("Content-Length: +2\r\n\r\n{}".to_string(), "400"),
            ("Content-Length: 18446744073709551616\r\n\r\n".to_string(), "400"),
            (format!("Content-Length: {huge}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"), "400"),
            ("Transfer-Encoding: gzip\r\n\r\n".to_string(), "400"),
            ("Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_string(), "400"),
            ("Transfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n".to_string(), "413"),
            ("Transfer-Encoding: chunked\r\n\r\n10000000000000000\r\n".to_string(), "400"),
            ("Transfer-Encoding: chunked\r\n\r\n+2\r\n{}\r\n0\r\n\r\n".to_string(), "400"),
            ("Transfer-Encoding: chunked\r\n\r\n2\r\n{}0\r\n\r\n".to_string(), "400"),
            ("\r\n".to_string(), "411"),
        ] {
            let (reply, _, eof) = exchange(&h, &[format!("{start}{rest}").as_bytes()]);
            assert!(reply.starts_with(&format!("HTTP/1.1 {status}")), "{rest:?}: {reply:?}");
            assert!(eof, "{rest:?}");
        }
        // A version this receiver does not speak ends the connection; what follows it is never read as a request.
        let mut smuggled = b"GET / HTTP/2.0\r\nHost: hooks.example.com\r\n\r\n".to_vec();
        smuggled.extend_from_slice(format!("{start}Content-Length: {huge}\r\n\r\n").as_bytes());
        let (reply, _, eof) = exchange(&h, &[&smuggled]);
        assert_eq!(answers(&reply), 1, "{reply:?}");
        assert!(reply.starts_with("HTTP/1.1 400") && eof, "{reply:?}");
        assert_eq!(h.count("deliveries"), 0);
        let (reply, _, _) = exchange(&h, &[&signed_post("after-doubt", "")]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
    }

    #[test]
    fn a_client_that_expects_continue_is_asked_for_its_body() {
        let h = Harness::new(false);
        let request = signed_post("expect", "Expect: 100-continue\r\n");
        let (head, body) = request.split_at(request.len() - PUSH_MAIN.len());
        let mut s = TcpStream::connect(h.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(head).unwrap();
        let mut asked = [0u8; 25];
        s.read_exact(&mut asked).unwrap();
        assert_eq!(&asked, b"HTTP/1.1 100 Continue\r\n\r\n");
        s.write_all(body).unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
        // A refused one is not asked.
        let (reply, _, _) = exchange(&h, &[b"POST /nope HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n"]);
        assert!(reply.starts_with("HTTP/1.1 404"), "{reply:?}");
    }

    /// A connection that gives up leaves its job queued, so a stalled database can fill the queue.
    #[test]
    fn a_delivery_dropped_for_a_full_queue_is_logged() {
        let h = Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime: Duration::from_millis(300), max_conns: 1 });
        let writer = hold_database(&h, Duration::from_secs(5));
        // One each for the handlers, one to wait in the queue, and one too many.
        for i in 0..(HANDLERS + 2) {
            let (reply, _, _) = exchange(&h, &[&signed_post(&format!("q-{i}"), "")]);
            assert_eq!(answers(&reply), 0, "{reply:?}");
        }
        // It names the lost delivery, so that it can be sent again.
        assert_eq!(h.log_lines(), vec![format!("kiln-runtime daemon: hook github push q-{} -> queue full, dropped", HANDLERS + 1)]);
        writer.join().unwrap();
    }

    /// The line is written before the signature is checked, so what a sender puts in it is cleaned first.
    #[test]
    fn the_line_for_a_dropped_delivery_holds_only_clean_names() {
        let h = Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime: Duration::from_millis(300), max_conns: 1 });
        let writer = hold_database(&h, Duration::from_secs(5));
        for i in 0..=HANDLERS {
            exchange(&h, &[&signed_post(&format!("q-{i}"), "")]);
        }
        let post = |path: &str, headers: &str| format!("POST {path} HTTP/1.1\r\nHost: hooks.example.com\r\n{headers}Content-Length: 14\r\n\r\nPAYLOAD-MARKER");
        exchange(&h, &[post("/hooks/linear", "Linear-Delivery: l-1\r\n").as_bytes()]);
        exchange(&h, &[post("/hooks/github", "X-GitHub-Event: a b\r\nX-GitHub-Delivery: bad id!\r\n").as_bytes()]);
        exchange(&h, &[post("/hooks/linear", "").as_bytes()]);
        let dropped = |what: &str| format!("kiln-runtime daemon: hook {what} -> queue full, dropped");
        assert_eq!(h.log_lines(), vec![dropped("linear ? l-1"), dropped("github unknown ?"), dropped("linear ? ?")]);
        writer.join().unwrap();
    }

    #[test]
    fn deliveries_still_queued_at_shutdown_are_logged() {
        let mut h = Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime: Duration::from_millis(300), max_conns: 1 });
        let writer = hold_database(&h, Duration::from_secs(3));
        for i in 0..=HANDLERS {
            exchange(&h, &[&signed_post(&format!("s-{i}"), "")]);
        }
        h.rx.take().unwrap().stop();
        let dropped = format!("kiln-runtime daemon: hook github push s-{HANDLERS} -> shutting down, dropped");
        assert!(h.log_lines().contains(&dropped), "{:?}", h.log_lines());
        writer.join().unwrap();
    }

    #[test]
    fn a_spell_of_trouble_is_said_once() {
        let mut said = false;
        let heard: Vec<bool> = [true, true, false, true].into_iter().map(|failing| first_of_a_spell(&mut said, failing)).collect();
        assert_eq!(heard, [true, false, false, true]);
    }

    #[test]
    fn a_connection_over_the_cap_is_closed_unanswered() {
        let h = Harness::with_limits(false, Limits { read: Duration::from_secs(3), lifetime: Duration::from_secs(5), max_conns: 1 });
        let held = TcpStream::connect(h.addr()).unwrap();
        let (reply, took, eof) = exchange(&h, &[&signed_post("over", "")]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof && took < Duration::from_secs(2), "eof={eof} after {took:?}");
        exchange(&h, &[&signed_post("over-again", "")]);
        assert_eq!(h.log_lines(), vec!["kiln-runtime daemon: hook connections are being dropped: 1 already open".to_string()]);
        drop(held);
        std::thread::sleep(Duration::from_millis(200));
        let (reply, _, _) = exchange(&h, &[&signed_post("freed", "")]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
    }

    /// Sends `request`, then finishes sending, and returns all that comes back.
    fn send_and_finish(h: &Harness, request: &[u8]) -> String {
        let mut s = TcpStream::connect(h.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(request).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).unwrap();
        reply
    }

    const PUBLIC_POST: &str = "POST /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\n";

    #[test]
    fn a_body_that_ends_early_or_is_badly_chunked_is_400() {
        let h = Harness::new(false);
        let chunked = |chunks: &str| format!("Transfer-Encoding: chunked\r\n\r\n{chunks}");
        for rest in [
            "Content-Length: 9\r\n\r\n{}".to_string(),
            chunked("9\r\n{}"),
            chunked("2\r\n{}\r\n"),
            chunked(&format!("2;{}\r\n{{}}\r\n0\r\n\r\n", "x".repeat(200))),
            chunked("\r\n"),
            chunked("2\n{}\r\n0\r\n\r\n"),
            chunked("2\r\n{}\n0\r\n\r\n"),
        ] {
            let reply = send_and_finish(&h, format!("{PUBLIC_POST}{rest}").as_bytes());
            assert!(reply.starts_with("HTTP/1.1 400"), "{rest:?}: {reply:?}");
        }
        assert_eq!(h.log_lines(), vec!["kiln-runtime daemon: hook github ? ? -> refused 400".to_string(); 7]);
    }

    #[test]
    fn a_chunked_body_that_stalls_is_closed_unanswered() {
        let h = short_read(Duration::from_secs(8));
        let request = format!("{PUBLIC_POST}Transfer-Encoding: chunked\r\n\r\n9\r\n{{}}");
        let (reply, took, eof) = exchange(&h, &[request.as_bytes()]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof && took < Duration::from_secs(2), "eof={eof} after {took:?}");
    }

    /// A sender whose deliveries are refused before they are verified must still show in the log.
    #[test]
    fn a_hook_request_refused_while_being_read_is_logged() {
        let h = short_read(Duration::from_secs(8));
        send_and_finish(&h, format!("{PUBLIC_POST}X-GitHub-Event: push\r\nX-GitHub-Delivery: lost-1\r\n\r\n").as_bytes());
        send_and_finish(&h, format!("{PUBLIC_POST}Content-Length: 2000000\r\n\r\n").as_bytes());
        exchange(&h, &[format!("{PUBLIC_POST}Content-Length: 9\r\n\r\n{{}}").as_bytes()]);
        // Not a delivery at all: a scanner's requests add no lines.
        send_and_finish(&h, b"POST /nope HTTP/1.1\r\nHost: hooks.example.com\r\n\r\n");
        send_and_finish(&h, b"GET /hooks/github HTTP/1.1\r\nHost: hooks.example.com\r\n\r\n");
        let line = |outcome: &str| format!("kiln-runtime daemon: hook github ? ? -> {outcome}");
        send_and_finish(&h, b"POST /hooks/linear HTTP/1.1\r\nHost: hooks.example.com\r\nContent-Length: +1\r\n\r\nPAYLOAD-MARKER");
        let linear = "kiln-runtime daemon: hook linear ? ? -> refused 400".to_string();
        let named = "kiln-runtime daemon: hook github push lost-1 -> refused 411".to_string();
        assert_eq!(h.log_lines(), vec![named, line("refused 413"), line("no whole body"), linear]);
    }

    #[test]
    fn a_head_over_a_limit_is_closed_unanswered() {
        let h = Harness::new(false);
        for extra in ["X: a\r\n".repeat(65), format!("X-Long: {}\r\n", "a".repeat(MAX_HEAD))] {
            let (reply, _, eof) = exchange(&h, &[&signed_post("too-much-head", &extra)]);
            assert_eq!(answers(&reply), 0, "{reply:?}");
            assert!(eof);
        }
        assert_eq!(h.count("deliveries"), 0);
        assert!(h.log_lines().is_empty(), "{:?}", h.log_lines());
    }

    #[test]
    fn a_body_of_exactly_the_limit_is_taken_sized_or_chunked() {
        let h = Harness::new(false);
        // JSON allows the padding, so only the length is in question.
        let body = format!("{PUSH_MAIN}{}", " ".repeat(request::BODY_LIMIT - PUSH_MAIN.len()));
        assert_eq!(h.github("push", "sized-at-limit", &body), 200);
        let sig = format!("sha256={}", sign(GH_SECRET, body.as_bytes()));
        let (a, b) = body.split_at(request::BODY_LIMIT / 2);
        let chunked = format!(
            "{PUBLIC_POST}X-GitHub-Event: push\r\nX-GitHub-Delivery: chunked-at-limit\r\nX-Hub-Signature-256: {sig}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\nX-Trailer: 1\r\n\r\n",
            a.len(),
            b.len()
        );
        let (reply, _, _) = exchange(&h, &[chunked.as_bytes()]);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
        assert_eq!(h.count("deliveries"), 2);
    }

    #[test]
    fn a_body_is_not_asked_for_when_its_framing_is_refused() {
        let h = Harness::new(false);
        for (rest, status) in [("Content-Length: 2000000\r\n", "413"), ("Content-Length: +2\r\n", "400"), ("Transfer-Encoding: gzip\r\n", "400"), ("", "411")] {
            let reply = send_and_finish(&h, format!("{PUBLIC_POST}Expect: 100-continue\r\n{rest}\r\n").as_bytes());
            assert!(reply.starts_with(&format!("HTTP/1.1 {status}")), "{rest:?}: {reply:?}");
        }
    }

    #[test]
    fn capture_writes_a_0600_file_only_when_enabled() {
        use std::os::unix::fs::PermissionsExt;
        let off = Harness::new(false);
        assert_eq!(off.github("push", "c0", PUSH_MAIN), 200);
        assert!(!off.db.parent().unwrap().join("hook-capture").exists());

        let on = Harness::new(true);
        assert_eq!(on.github("push", "c1", PUSH_MAIN), 200);
        assert_eq!(on.linear("c2", L_COMMENT), 200);
        assert_eq!(on.github("pull_request", "c3", PR), 200);
        let dir = on.db.parent().unwrap().join("hook-capture");
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let file = dir.join("github-push.json");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), PUSH_MAIN);
        assert_eq!(std::fs::read_to_string(dir.join("linear-Comment.json")).unwrap(), L_COMMENT);
        assert!(dir.join("github-pull_request.json").exists());
        // An unverified delivery is never captured.
        assert_eq!(
            on.send("POST", "/hooks/github", &[("X-GitHub-Event", "evil"), ("X-GitHub-Delivery", "c4"), ("X-Hub-Signature-256", "sha256=00")], b"{}"),
            401
        );
        assert!(!dir.join("github-evil.json").exists());
        // A hostile event name is not a file name.
        assert_eq!(on.github("../../etc/x", "c5", "{}"), 200);
        assert!(dir.join("github-unknown.json").exists());
    }

    #[test]
    fn logs_and_rows_hold_no_payload_text_or_secret() {
        let h = Harness::new(true);
        let marker = "PAYLOAD-TEXT-MARKER";
        let body = PUSH_MAIN.replace("\"commits\": []", &format!("\"commits\": [], \"note\": \"{marker}\""));
        assert!(body.contains(marker));
        assert_eq!(h.github("push", "log-1", &body), 200);
        let sig = format!("sha256={}", sign(GH_SECRET, body.as_bytes()));
        assert_eq!(
            h.send(
                "POST",
                "/hooks/github",
                &[("X-GitHub-Event", "push"), ("X-GitHub-Delivery", "log-2"), ("X-Hub-Signature-256", "sha256=ab")],
                body.as_bytes()
            ),
            401
        );
        assert_eq!(
            h.send("POST", "/hooks/github", &[("X-GitHub-Event", "push"), ("X-GitHub-Delivery", "bad id!"), ("X-Hub-Signature-256", &sig)], body.as_bytes()),
            400
        );
        assert_eq!(h.linear("log-3", L_COMMENT), 200);
        let lines = h.log_lines();
        assert_eq!(lines.len(), 4);
        for l in &lines {
            assert!(l.starts_with("kiln-runtime daemon: hook "), "{l}");
            for bad in [marker, "gh-secret", "lin-secret", "sha256", sig.as_str(), "landovskis", "proj-1", "CLM-12"] {
                assert!(!l.contains(bad), "{l} holds {bad}");
            }
        }
        assert!(lines[2].contains(" ? -> "), "an unusable delivery id is logged as ?: {}", lines[2]);
        // The database holds ids, kinds and times only.
        let db = Connection::open(&h.db).unwrap();
        let mut dump = String::new();
        for table in ["wakeups", "deliveries", "hook_sources"] {
            let mut stmt = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let n = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                for i in 0..n {
                    dump.push_str(&format!("{:?} ", r.get_ref(i).unwrap()));
                }
            }
        }
        for bad in [marker, "gh-secret", "lin-secret", "sha256"] {
            assert!(!dump.contains(bad), "the rows hold {bad}");
        }
    }

    /// Opens a connection whose request has complete headers (a body of 100 bytes) and then trickles the body.
    /// Returns how long the receiver let it go on, giving up after ten seconds.
    fn trickler(addr: SocketAddr) -> std::thread::JoinHandle<Duration> {
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(b"POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\n").unwrap();
            while started.elapsed() < Duration::from_secs(10) && s.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(300));
            }
            started.elapsed()
        })
    }

    #[test]
    fn trickling_clients_are_cut_off_at_the_lifetime_and_block_nobody() {
        // Each byte arrives well inside the read timeout, so only the lifetime can end these connections. They reach no
        // handler, so the push is answered at once.
        let h = Harness::with_limits(false, Limits { read: Duration::from_secs(3), lifetime: Duration::from_secs(5), max_conns: 64 });
        let tricklers: Vec<_> = (0..HANDLERS).map(|_| trickler(h.addr())).collect();
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        assert_eq!(h.github("push", "after-trickle", PUSH_MAIN), 200);
        assert!(started.elapsed() < Duration::from_secs(3), "answered after {:?}", started.elapsed());
        for t in tricklers {
            let lasted = t.join().unwrap();
            assert!(lasted >= Duration::from_millis(4500) && lasted < Duration::from_secs(8), "cut off after {lasted:?}");
        }
    }

    #[test]
    fn a_panic_in_the_handler_answers_500_and_the_receiver_keeps_serving() {
        let h = Harness::new(false);
        h.rx.as_ref().unwrap().ctx.panic_next.store(true, Ordering::SeqCst);
        assert_eq!(h.github("push", "boom", PUSH_MAIN), 500);
        assert_eq!(h.log_lines(), vec!["kiln-runtime daemon: hook github ? ? -> panic".to_string()]);
        assert_eq!(h.count("deliveries"), 0);
        // All four handlers still work: more requests than handlers, in a row.
        for i in 0..(HANDLERS * 2) {
            assert_eq!(h.github("push", &format!("ok-{i}"), PUSH_MAIN), 200);
        }
    }

    #[test]
    fn stop_returns_promptly_even_with_a_stalled_client() {
        let h = Harness::with_limits(false, Limits { read: Duration::from_millis(400), lifetime: Duration::from_secs(30), max_conns: 64 });
        let mut stalled = TcpStream::connect(h.addr()).unwrap();
        stalled.write_all(b"POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 500\r\n\r\n{").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let mut h = h;
        let rx = h.rx.take().unwrap();
        let started = Instant::now();
        rx.stop();
        assert!(started.elapsed() < Duration::from_secs(5), "stop took {:?}", started.elapsed());
        drop(stalled);
    }

    #[test]
    fn an_existing_capture_folder_with_a_loose_mode_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cap = dir.path().join("hook-capture");
        std::fs::create_dir(&cap).unwrap();
        std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o755)).unwrap();
        capture(&cap, Source::Github, "push", b"{}").unwrap();
        assert_eq!(std::fs::metadata(&cap).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn start_listens_on_loopback_and_stop_frees_the_port() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let cfg = HooksConfig {
            listen_port: 0,
            public_host: "hooks.example.com".to_string(),
            code_host_secret_file: "unused".into(),
            tracker_secret_file: "unused".into(),
            tracker_org: "org-1".to_string(),
            default_branch: "main".to_string(),
            silent_secs: 1800,
            capture: false,
        };
        let accept = Accept { units: vec![unit("a", &["a/b"], &[])], window: W, loops: every_loop(&ALL, &["a"]) };
        let secrets = Secrets { github: b"g".to_vec(), linear: b"l".to_vec() };
        let rx = start(&cfg, secrets, &db, Arc::new(Notify::new()), Arc::new(FakeClock(AtomicI64::new(NOW))), accept, Arc::new(|_| {})).unwrap();
        let addr = rx.addr;
        assert!(addr.ip().is_loopback() && addr.port() != 0);
        assert!(TcpStream::connect(addr).is_ok());
        rx.stop();
        assert!(TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn the_secrets_are_redacted_in_debug() {
        let s = Secrets { github: b"topsecret".to_vec(), linear: b"alsosecret".to_vec() };
        let shown = format!("{s:?}");
        assert!(!shown.contains("secret") || shown.contains("redacted"));
        assert!(!shown.contains("topsecret") && !shown.contains("alsosecret"));
        let _ = Source::Github;
    }
}
