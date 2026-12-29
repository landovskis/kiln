//! The loopback webhook receiver: verifies a delivery, de-duplicates it, maps it to wake-ups and queues them.
//! It never takes a pass lock and never waits on a worker; it only reads configuration and writes `deliveries`,
//! `wakeups` and `hook_sources`. Nothing from a payload (and no secret or signature) reaches a log line or a row.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiln_core::hooks::{Expect, Reject, Source, map_github, map_linear, verify_github, verify_linear};
use kiln_core::wake::{LoopKind, Reason, Window};

use crate::config::daemon::HooksConfig;
use crate::daemon::scheduler::Clock;
use crate::daemon::worker::Notify;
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

/// What the receiver accepts beyond `[hooks]`: the configured repository and Linear projects (they come from the
/// project table), and the merge window the queued wake-ups use.
pub struct Accept {
    pub repos: Vec<String>,
    pub linear_projects: Vec<String>,
    pub window: Window,
    /// The loops the daemon runs. A wake-up for any other loop (a skill-owned one) is dropped: it is never woken.
    pub kinds: Vec<LoopKind>,
}

/// Where the receiver's one line per delivery goes. The daemon passes its own log, so a test can read every line.
pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

/// The longest body taken.
const BODY_LIMIT: usize = 1024 * 1024;
/// Handler threads behind the front door.
const HANDLERS: usize = 4;
/// The limits the front door puts on a connection.
#[derive(Clone, Copy)]
struct Limits {
    /// Longest wait for one read.
    read: Duration,
    /// The whole connection, both directions, is closed after this however it behaves.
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
    /// Sets the stop flag and joins. Nothing here blocks on the network: the front door polls a non-blocking listener,
    /// every relay loop checks the flag at each read tick (at most `Limits::read`; the client read of a whole request
    /// waits longer, and is woken when the answer loop closes the socket), and a handler stuck on a stalled
    /// client is freed when that client's relay closes. Worst case: one read timeout (5 s), and never past the
    /// connection lifetime (10 s).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Starts the receiver on 127.0.0.1 only.
///
/// Design notes. `tiny_http` has no read timeout of its own, so a front door sits on the public loopback port: it
/// accepts each connection, gives it a read timeout and a lifetime, and passes the bytes to the `tiny_http` server on
/// a second, ephemeral loopback port, where `HANDLERS` threads serve the requests. A client that stalls is closed
/// by the front door, which frees whatever `tiny_http` held for it.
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
    let inner = Arc::new(tiny_http::Server::http(("127.0.0.1", 0)).map_err(|e| format!("cannot start the HTTP server: {e}"))?);
    let inner_addr = inner.server_addr().to_ip().ok_or("the HTTP server has no address")?;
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
    let mut threads = Vec::new();
    for _ in 0..HANDLERS {
        // Each handler has its own connection; open them here so a bad database path fails the start.
        let store = Store::open(store_path).map_err(|e| e.to_string())?;
        let (ctx, inner, stop) = (ctx.clone(), inner.clone(), stop.clone());
        threads.push(std::thread::spawn(move || handler_loop(&ctx, &store, &inner, &stop)));
    }
    let front_stop = stop.clone();
    threads.push(std::thread::spawn(move || {
        front_door(&front, inner_addr, &front_stop, limits);
    }));
    Ok(Receiver {
        addr,
        stop,
        threads,
        #[cfg(test)]
        ctx,
    })
}

fn handler_loop(ctx: &Ctx, store: &Store, server: &tiny_http::Server, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match server.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(request)) => handle(ctx, store, request),
            Ok(None) => {}
            Err(_) => break,
        }
    }
}

/// Accepts connections and serves each on its own thread. The listener is non-blocking and polled, so `stop` is seen
/// within a tick and an accept error (e.g. out of descriptors) cannot spin.
fn front_door(listener: &TcpListener, inner: SocketAddr, stop: &Arc<AtomicBool>, limits: Limits) {
    let live = Arc::new(AtomicUsize::new(0));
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
        if live.fetch_add(1, Ordering::SeqCst) >= limits.max_conns {
            live.fetch_sub(1, Ordering::SeqCst);
            continue; // dropped: closed without an answer
        }
        let (live, stop) = (live.clone(), stop.clone());
        std::thread::spawn(move || {
            relay(client, inner, &stop, limits);
            live.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

enum Got {
    Data(usize),
    /// The peer finished sending.
    Eof,
    /// Nothing came within the read's wait.
    Quiet,
    /// An error, the deadline or the stop flag: the connection ends.
    Cut,
}

/// Reads once with a timeout of `read` or what is left of the lifetime, whichever is shorter.
fn read_within(from: &mut TcpStream, buf: &mut [u8], read: Duration, deadline: Instant, stop: &AtomicBool) -> Got {
    let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
        return Got::Cut;
    };
    if stop.load(Ordering::SeqCst) || from.set_read_timeout(Some(read.min(left))).is_err() {
        return Got::Cut;
    }
    match from.read(buf) {
        Ok(0) => Got::Eof,
        Ok(n) => Got::Data(n),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Got::Quiet,
        Err(_) => Got::Cut,
    }
}

/// The most the first line of a request may take before the front door gives up on it. Also the most its headers may
/// take for `Framing` to call it whole.
const HEAD_LIMIT: usize = 8192;

/// Whether `head` has a line ended by LF alone: such a request is refused, never forwarded.
fn bare_lf(head: &[u8]) -> bool {
    head.iter().position(|b| *b == b'\n').is_some_and(|i| i == 0 || head[i - 1] != b'\r')
}

/// `head` with a `Connection: close` header line added after its first line (the request line or the status line); `None`
/// when that line is not complete in `head`, which is then passed on unchanged.
fn with_connection_close(head: &[u8]) -> Option<Vec<u8>> {
    let end = head.windows(2).position(|w| w == b"\r\n")? + 2;
    let mut out = Vec::with_capacity(head.len() + 19);
    out.extend_from_slice(&head[..end]);
    out.extend_from_slice(b"Connection: close\r\n");
    out.extend_from_slice(&head[end..]);
    Some(out)
}

/// Follows a request as it is forwarded, to tell when all of it has arrived: the headers, then `Content-Length` bytes
/// of body. A chunked request, one with two `Content-Length`s that differ, or one with more than `HEAD_LIMIT` bytes of
/// headers is never called whole.
#[derive(Default)]
struct Framing {
    /// The header bytes seen, until the blank line that ends them.
    head: Vec<u8>,
    /// The body bytes still to come, once the headers are complete.
    left: Option<usize>,
}

impl Framing {
    /// Takes the next bytes of the request and says whether it is now whole.
    fn take(&mut self, bytes: &[u8]) -> bool {
        if let Some(left) = &mut self.left {
            *left = left.saturating_sub(bytes.len());
        } else if self.head.len() <= HEAD_LIMIT {
            self.head.extend_from_slice(bytes);
            if let Some(end) = self.head.windows(4).position(|w| w == b"\r\n\r\n").filter(|end| end + 4 <= HEAD_LIMIT) {
                let body = self.head.len() - (end + 4);
                self.left = body_length(&self.head[..end]).map(|n| n.saturating_sub(body));
            }
        }
        self.left == Some(0)
    }
}

/// The body length the headers announce: 0 when they name none, `None` when it cannot be told (chunked, or not a
/// number).
fn body_length(head: &[u8]) -> Option<usize> {
    let mut length = None;
    for line in String::from_utf8_lossy(head).lines().skip(1) {
        let Some((name, value)) = line.trim().split_once(':') else { continue };
        if name.eq_ignore_ascii_case("Transfer-Encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            let n = value.trim().parse().ok()?;
            if length.replace(n).is_some_and(|before| before != n) {
                return None;
            }
        }
    }
    Some(length.unwrap_or(0))
}

/// Copies one connection to the HTTP server and back. Every connection serves one request: the request gets a
/// `Connection: close` header, which makes `tiny_http` close after answering (it ignores the header on a response), and
/// so does the answer, which tells the client. Otherwise a client that pools connections (cloudflared does) could send
/// a delivery on one this side had just closed, get a 502 and the sender would not redeliver. Every read has `limits.read`
/// (except of a client whose request is whole: it is silent because it waits for the answer), every write 5 s, and the whole
/// connection (both directions, the response included) `limits.lifetime`. Any end closes both sockets, which
/// unblocks the server's read of a stalled client.
fn relay(client: TcpStream, inner: SocketAddr, stop: &Arc<AtomicBool>, limits: Limits) {
    let Ok(upstream) = TcpStream::connect_timeout(&inner, Duration::from_secs(1)) else {
        return;
    };
    let write_timeout = Some(Duration::from_secs(5));
    let _ = client.set_write_timeout(write_timeout);
    let _ = upstream.set_write_timeout(write_timeout);
    let deadline = Instant::now() + limits.lifetime;
    let (Ok(mut client_r), Ok(mut upstream_w), Ok(client_w), Ok(upstream_r)) =
        (client.try_clone(), upstream.try_clone(), client.try_clone(), upstream.try_clone())
    else {
        return;
    };
    // Client to server on a helper thread. A client that finishes sending only half-closes the server's side.
    let (inward_stop, read) = (stop.clone(), limits.read);
    let inward = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // The request line is held back until it is whole (at most `HEAD_LIMIT` bytes, within the read timeout), so
        // `Connection: close` is always injected after it. A client that sends none, or an LF without its CR, is cut
        // off with nothing forwarded.
        let mut head: Vec<u8> = Vec::new();
        let mut injected = false;
        let mut framing = Framing::default();
        let mut whole = false;
        loop {
            // Once the request is whole, only the lifetime (or the answer's end) ends the wait for more.
            let wait = if whole { limits.lifetime } else { read };
            match read_within(&mut client_r, &mut buf, wait, deadline, &inward_stop) {
                Got::Data(n) if injected => {
                    whole = framing.take(&buf[..n]);
                    if upstream_w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Got::Data(n) => {
                    head.extend_from_slice(&buf[..n]);
                    if bare_lf(&head) {
                        break;
                    }
                    match with_connection_close(&head) {
                        Some(out) => {
                            if upstream_w.write_all(&out).is_err() {
                                break;
                            }
                            injected = true;
                            whole = framing.take(&head);
                            head = Vec::new();
                        }
                        None if head.len() >= HEAD_LIMIT => break,
                        None => {}
                    }
                }
                Got::Eof if injected => {
                    let _ = upstream_w.shutdown(Shutdown::Write); // the response path stays open
                    return;
                }
                _ => break,
            }
        }
        let _ = upstream_w.shutdown(Shutdown::Both);
        let _ = client_r.shutdown(Shutdown::Both);
    });
    // Server to client. The answer may take as long as the lifetime allows: a quiet read only looks at the stop flag and
    // the deadline again. A request that stalls is ended by the other direction, which closes the server's side.
    let (mut from, mut to) = (upstream_r, client_w);
    let mut buf = [0u8; 8192];
    let mut first = true;
    loop {
        let n = match read_within(&mut from, &mut buf, limits.read, deadline, stop) {
            Got::Data(n) => n,
            Got::Quiet => continue,
            Got::Eof | Got::Cut => break,
        };
        let chunk = if std::mem::take(&mut first) { with_connection_close(&buf[..n]) } else { None };
        if to.write_all(chunk.as_deref().unwrap_or(&buf[..n])).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
    let _ = inward.join();
}

/// One request's outcome: the status, and for a hook route the words for the log line.
struct Answer {
    status: u16,
    log: Option<(Source, String, String, &'static str)>, // source, event, delivery id, outcome
}

fn plain(status: u16) -> Answer {
    Answer { status, log: None }
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "ok",
        400 => "bad request",
        401 => "unauthorized",
        404 => "not found",
        405 => "method not allowed",
        413 => "payload too large",
        _ => "error",
    }
}

fn header<'a>(req: &'a tiny_http::Request, name: &str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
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

fn handle(ctx: &Ctx, store: &Store, mut req: tiny_http::Request) {
    let source = if req.url() == "/hooks/linear" { Source::Linear } else { Source::Github };
    // A panic on hostile input must not take the handler thread with it: answer 500 and say only that it happened.
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(ctx, store, &mut req)))
        .unwrap_or_else(|_| Answer { status: 500, log: Some((source, "?".to_string(), "?".to_string(), "panic")) });
    if let Some((source, event, id, outcome)) = &answer.log {
        (ctx.log)(format!("kiln-runtime daemon: hook {} {event} {id} -> {outcome}", source.name()));
    }
    let response = tiny_http::Response::from_string(status_text(answer.status)).with_status_code(answer.status);
    // (tiny_http ignores a `Connection` header set on a response: the front door adds it, see `relay`.)
    let _ = req.respond(response);
}

/// What the daemon accepts for one paired repository.
fn expect_for<'a>(ctx: &'a Ctx, repo: &'a str) -> Expect<'a> {
    Expect { repo, tracker_org: &ctx.tracker_org, linear_projects: &ctx.accept.linear_projects, default_branch: &ctx.default_branch }
}

fn process(ctx: &Ctx, store: &Store, req: &mut tiny_http::Request) -> Answer {
    #[cfg(test)]
    if ctx.panic_next.swap(false, Ordering::SeqCst) {
        panic!("injected fault");
    }
    let host = header(req, "Host").map(host_of);
    let host_ok = host.is_some_and(|h| h.eq_ignore_ascii_case(&ctx.public_host) || matches!(h, "127.0.0.1" | "localhost" | "[::1]"));
    let source = match req.url() {
        "/hooks/github" => Source::Github,
        "/hooks/linear" => Source::Linear,
        _ => return plain(404),
    };
    if !host_ok {
        return plain(404);
    }
    if *req.method() != tiny_http::Method::Post {
        return plain(405);
    }
    let too_big = plain(413);
    if req.body_length().is_some_and(|n| n > BODY_LIMIT) {
        return too_big;
    }
    let mut body = Vec::new();
    if req.as_reader().take(BODY_LIMIT as u64 + 1).read_to_end(&mut body).is_err() {
        return plain(400);
    }
    if body.len() > BODY_LIMIT {
        return too_big;
    }
    let now = ctx.clock.wall();
    let id_header = header(req, if source == Source::Github { "X-GitHub-Delivery" } else { "Linear-Delivery" });
    let sig_header = header(req, if source == Source::Github { "X-Hub-Signature-256" } else { "Linear-Signature" });
    let github_event = header(req, "X-GitHub-Event");
    let id_for_log = clean_id(id_header).unwrap_or("?").to_string();
    let refuse = |status: u16, event: &str, outcome: &'static str| Answer { status, log: Some((source, event.to_string(), id_for_log.clone(), outcome)) };

    let verified = match source {
        Source::Github => verify_github(&ctx.secrets.github, &body, sig_header),
        Source::Linear => verify_linear(&ctx.secrets.linear, &body, sig_header, now.saturating_mul(1000)),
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
        Source::Linear => clean_event(serde_json::from_slice::<serde_json::Value>(&body).ok().as_ref().and_then(|v| v.get("type")).and_then(|t| t.as_str())),
    };
    if let Some(dir) = &ctx.capture_dir
        && capture(dir, source, &event, &body).is_err()
    {
        (ctx.log)(format!("kiln-runtime daemon: hook {} {event} {id_for_log} -> capture failed", source.name()));
    }
    let Some(id) = clean_id(id_header) else {
        return refuse(400, &event, "no delivery id");
    };
    match store.has_delivery(source, id) {
        Ok(true) => return refuse(200, &event, "duplicate"),
        Ok(false) => {}
        Err(_) => return refuse(500, &event, "store error"),
    }
    let wakes = match source {
        // A delivery names one repository; it is accepted when that is any of the paired ones, compared exactly.
        Source::Github => ctx.accept.repos.iter().flat_map(|repo| map_github(github_event.unwrap_or(""), &body, &expect_for(ctx, repo))).collect(),
        // Linear's mapping never reads the repository.
        Source::Linear => map_linear(&body, &expect_for(ctx, "")),
    };
    let reason = if source == Source::Github { Reason::Github } else { Reason::Linear };
    // Still a 200 with the delivery recorded: only the wake-ups of loops this daemon does not run are dropped.
    let wakes: Vec<_> = wakes.into_iter().filter(|w| ctx.accept.kinds.contains(&w.kind)).collect();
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
    use super::*;
    use hmac::{Hmac, KeyInit, Mac};
    use kiln_core::hooks::Source;
    use rusqlite::Connection;
    use sha2::Sha256;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Mutex;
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
            Harness::with_repos(capture, limits, kinds, vec!["landovskis/cityloom".to_string()])
        }

        fn with_repos(capture: bool, limits: Limits, kinds: Vec<LoopKind>, repos: Vec<String>) -> Harness {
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
            let accept = Accept { repos, linear_projects: vec!["proj-1".to_string()], window: W, kinds };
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
    fn a_bare_lf_request_is_refused_or_closed_without_injecting_into_the_body() {
        let h = Harness::new(false);
        let lf = "POST /hooks/github HTTP/1.1\nHost: hooks.example.com\nX-GitHub-Event: push\nX-GitHub-Delivery: lf-1\nContent-Length: 2\n\n{}";
        let (reply, took, eof) = exchange(&h, &[lf.as_bytes()]);
        assert_eq!(answers(&reply), 0, "a bare-LF request was forwarded: {reply:?}");
        assert!(eof && took < Duration::from_secs(3), "eof={eof} after {took:?}");
        assert_eq!((h.count("deliveries"), h.count("wakeups")), (0, 0));
        // The same without any CR in the first chunk but a body that holds a CRLF: still not forwarded.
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
    fn a_request_line_that_never_ends_is_cut_off_with_nothing_forwarded() {
        let h = Harness::new(false);
        let (reply, took, eof) = exchange(&h, &[&vec![b'a'; HEAD_LIMIT + 1]]);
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
        let repos = vec!["a/x".to_string(), "b/y".to_string()];
        let h = Harness::with_repos(false, Limits::DEFAULT, ALL.to_vec(), repos);
        for (i, repo) in ["a/x", "b/y"].into_iter().enumerate() {
            assert_eq!(h.github("pull_request", &format!("m{i}"), &PR.replace("landovskis/cityloom", repo)), 200);
            assert!(h.log_lines().last().unwrap().ends_with("-> queued"), "{repo}: {:?}", h.log_lines());
        }
        assert_eq!(h.github("pull_request", "m9", &PR.replace("landovskis/cityloom", "c/z")), 200);
        assert!(h.log_lines().last().unwrap().ends_with("-> nothing to queue"), "c/z is not a paired repository");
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

    /// The end of a chunked body is not tracked, so its sender's silence still counts against the read timeout.
    #[test]
    fn a_chunked_request_is_still_cut_off_at_the_read_timeout() {
        let h = short_read(Duration::from_secs(8));
        let writer = hold_database(&h, Duration::from_secs(3));
        let sig = format!("sha256={}", sign(GH_SECRET, PUSH_MAIN.as_bytes()));
        let request = format!(
            "POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nX-GitHub-Event: push\r\nX-GitHub-Delivery: chunked\r\nX-Hub-Signature-256: {sig}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{PUSH_MAIN}\r\n0\r\n\r\n",
            PUSH_MAIN.len()
        );
        let (reply, took, eof) = exchange(&h, &[request.as_bytes()]);
        assert_eq!(answers(&reply), 0, "{reply:?}");
        assert!(eof && took < Duration::from_secs(2), "eof={eof} after {took:?}");
        writer.join().unwrap();
    }

    #[test]
    fn a_request_is_whole_once_its_headers_and_announced_body_have_arrived() {
        let mut f = Framing::default();
        assert!(!f.take(b"POST / HTTP/1.1\r\nContent-Le"));
        assert!(!f.take(b"ngth: 4\r\n\r"));
        assert!(!f.take(b"\nab"));
        assert!(f.take(b"cd"));
        assert!(Framing::default().take(b"GET / HTTP/1.1\r\n\r\n"), "no body announced");
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"));
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\nContent-Length: many\r\n\r\n"));
    }

    #[test]
    fn header_names_are_read_in_any_case_and_extra_bytes_are_ignored() {
        let mut f = Framing::default();
        assert!(f.take(b"POST / HTTP/1.1\r\ncontent-length: 2\r\n\r\nabcd"));
        assert!(f.take(b"more"));
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n"));
    }

    #[test]
    fn two_content_lengths_that_differ_are_never_called_whole() {
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\nContent-Length: 9\r\nContent-Length: 0\r\n\r\n"));
    }

    /// `tiny_http` trims a header line, so it waits for this body: the request is not whole without it.
    #[test]
    fn an_indented_header_line_counts() {
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\n Content-Length: 9\r\n\r\n"));
        assert!(!Framing::default().take(b"POST / HTTP/1.1\r\n\tTransfer-Encoding: chunked\r\n\r\n"));
    }

    #[test]
    fn headers_over_the_limit_are_never_called_whole() {
        let long = format!("GET / HTTP/1.1\r\nX-Long: {}\r\n\r\n", "a".repeat(HEAD_LIMIT));
        assert!(!Framing::default().take(long.as_bytes()));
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
    fn trickler(addr: SocketAddr, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let Ok(mut s) = TcpStream::connect(addr) else {
                return;
            };
            if s.write_all(b"POST /hooks/github HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\n").is_err() {
                return;
            }
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(300));
                if s.write_all(b"x").is_err() {
                    return; // cut off by the receiver
                }
            }
        })
    }

    #[test]
    fn a_trickling_client_is_cut_off_at_the_lifetime_and_frees_the_handler() {
        // Each byte arrives well inside the read timeout, so only the lifetime can end these connections. The push below has
        // the same lifetime, and waits for theirs to end: it is answered if they started enough before it. So the wait
        // between them is half the lifetime: 2.5 s for a slow machine to start them, and as much to answer.
        let h = Harness::with_limits(false, Limits { read: Duration::from_secs(3), lifetime: Duration::from_secs(5), max_conns: 64 });
        let done = Arc::new(AtomicBool::new(false));
        let tricklers: Vec<_> = (0..HANDLERS).map(|_| trickler(h.addr(), done.clone())).collect();
        std::thread::sleep(Duration::from_millis(2500)); // all four handlers are now waiting on a body
        let started = Instant::now();
        assert_eq!(h.github("push", "after-trickle", PUSH_MAIN), 200);
        assert!(started.elapsed() < Duration::from_secs(15), "answered after {:?}", started.elapsed());
        done.store(true, Ordering::SeqCst);
        for t in tricklers {
            t.join().unwrap();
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
        let accept = Accept { repos: vec!["a/b".to_string()], linear_projects: vec![], window: W, kinds: ALL.to_vec() };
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
