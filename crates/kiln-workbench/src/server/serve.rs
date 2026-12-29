//! A small blocking HTTP server for the pure `http` types: one request a connection, one thread a connection. Every
//! read has a deadline and nothing is sized by what a request claims, so a client can stall or lie only to itself.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::server::http::{Guard, Req, Resp, fixed, harden};

/// The longest `POST` body taken, in bytes: a pause state is far shorter.
const MAX_BODY: u64 = 1024;

/// The longest request line and headers taken: a browser sends every cookie of `localhost`, whatever port set it.
const HEAD_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct Limits {
    /// How long a client has to send its whole request.
    deadline: Duration,
    /// Connections served at once; one more is closed unanswered.
    max_connections: usize,
}

const LIMITS: Limits = Limits { deadline: Duration::from_secs(10), max_connections: 64 };

/// Why the server could not start.
#[derive(Debug)]
pub struct ServeError(pub String);

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServeError {}

/// A running server, for tests to stop.
pub struct Handle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Handle {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// The address the listener is bound to.
    pub fn addr(&self) -> Option<SocketAddr> {
        Some(self.addr)
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop; without that it would not see the flag, so do not wait for it.
        if TcpStream::connect(self.addr).is_ok() {
            let _ = self.thread.join();
        }
    }
}

/// Binds `addr` (loopback only) and answers requests on threads of its own.
pub fn serve_on(addr: SocketAddr, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Result<Handle, ServeError> {
    serve_with(addr, handler, LIMITS)
}

fn serve_with(addr: SocketAddr, handler: impl Fn(Req) -> Resp + Send + Sync + 'static, limits: Limits) -> Result<Handle, ServeError> {
    if !addr.ip().is_loopback() {
        return Err(ServeError("refusing to bind a non-loopback address".into()));
    }
    let listener = TcpListener::bind(addr).map_err(|e| ServeError(e.to_string()))?;
    let addr = listener.local_addr().map_err(|e| ServeError(e.to_string()))?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || accept(&listener, &stop, Arc::new((Guard { port: addr.port() }, handler)), limits))
    };
    Ok(Handle { addr, stop, thread })
}

/// Binds `addr` (loopback only) and serves until the process ends.
pub fn serve(addr: SocketAddr, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Result<(), ServeError> {
    let handle = serve_on(addr, handler)?;
    let _ = handle.thread.join();
    Ok(())
}

fn accept<H: Fn(Req) -> Resp + Send + Sync + 'static>(listener: &TcpListener, stop: &AtomicBool, app: Arc<(Guard, H)>, limits: Limits) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else {
            // Out of descriptors, for one: wait rather than spin.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        // Every connection's thread holds one `app`, and drops it however it ends.
        if Arc::strong_count(&app) > limits.max_connections {
            continue;
        }
        let app = Arc::clone(&app);
        // A thread that cannot be started drops its connection; the server goes on.
        let _ = std::thread::Builder::new().spawn(move || connection(stream, &app.0, &app.1, limits.deadline));
    }
}

/// Reads one request, answers it and closes.
fn connection(stream: TcpStream, guard: &Guard, handler: &impl Fn(Req) -> Resp, deadline: Duration) {
    if stream.set_write_timeout(Some(Duration::from_secs(5))).is_err() {
        return;
    }
    let mut reader = BufReader::new(Timed { stream: &stream, until: Instant::now() + deadline });
    // A client that sends no whole request, in time or at all, gets no answer.
    let Ok(head) = read_head(&mut reader) else {
        return;
    };
    let (head_only, resp) = match head {
        Some(head) => (head.req.method == "HEAD", answer(guard, handler, head, &mut reader, &stream)),
        None => (false, bad_request()),
    };
    // The one place every response passes, whoever built it.
    if write_response(&stream, &harden(resp), head_only).is_ok() {
        close(&stream);
    }
}

fn bad_request() -> Resp {
    fixed(400, "bad request", &[])
}

/// A socket that gives up at `until`, however slowly the bytes come.
struct Timed<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

struct Head {
    req: Req,
    /// The declared `Content-Length`; `u64::MAX` for one too large to hold.
    length: u64,
    transfer_encoding: Option<String>,
    expects_continue: bool,
}

/// The request line and headers; `None` when they are not ones this server can use.
fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut bytes = Vec::new();
    let mut limited = reader.take(HEAD_LIMIT as u64);
    loop {
        let start = bytes.len();
        if limited.read_until(b'\n', &mut bytes)? == 0 {
            return match limited.limit() {
                0 => Ok(None),
                _ => Err(io::ErrorKind::UnexpectedEof.into()),
            };
        }
        if matches!(&bytes[start..], b"\r\n" | b"\n") {
            return Ok(parse_head(&bytes));
        }
    }
}

fn parse_head(bytes: &[u8]) -> Option<Head> {
    let mut headers = [httparse::EMPTY_HEADER; 100];
    let mut parsed = httparse::Request::new(&mut headers);
    if !parsed.parse(bytes).ok()?.is_complete() {
        return None;
    }
    // The first header of a name wins (names are case-insensitive). That is safe because the handler sees only the
    // reduced `Req`, never the raw headers.
    let all = |name: &'static str| parsed.headers.iter().filter(move |h| h.name.eq_ignore_ascii_case(name));
    // Lossy: a value that is not text must still count as there, and match nothing.
    let text = |value: &[u8]| String::from_utf8_lossy(value).into_owned();
    let header = |name: &'static str| all(name).next().map(|h| text(h.value));
    let mut length = None;
    for h in all("Content-Length") {
        let digits = Some(text(h.value)).filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))?;
        let n = digits.parse().unwrap_or(u64::MAX);
        if length.replace(n).is_some_and(|other| other != n) {
            return None;
        }
    }
    Some(Head {
        req: Req {
            method: parsed.method?.to_string(),
            path: parsed.path?.to_string(),
            host: header("Host"),
            origin: header("Origin"),
            authorization: header("Authorization"),
            content_type: header("Content-Type"),
            body: Vec::new(),
        },
        length: length.unwrap_or(0),
        transfer_encoding: header("Transfer-Encoding"),
        expects_continue: header("Expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")),
    })
}

fn answer(guard: &Guard, handler: &impl Fn(Req) -> Resp, mut head: Head, reader: &mut impl BufRead, stream: &TcpStream) -> Resp {
    match guard.check(&head.req).and_then(|()| read_body(&mut head, reader, stream)) {
        Ok(()) => handler(head.req),
        Err(resp) => resp,
    }
}

/// Puts a `POST`'s body in the request. Called only for a request the guard let through, so a refused one's body is
/// neither asked for nor kept.
fn read_body(head: &mut Head, reader: &mut impl BufRead, mut stream: &TcpStream) -> Result<(), Resp> {
    if head.req.method != "POST" {
        return Ok(());
    }
    let chunked = match &head.transfer_encoding {
        Some(coding) if coding.eq_ignore_ascii_case("chunked") => true,
        Some(_) => return Err(bad_request()),
        None => false,
    };
    if !chunked && head.length > MAX_BODY {
        return Err(too_large());
    }
    if head.expects_continue {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").map_err(|_| bad_request())?;
    }
    if chunked { read_chunks(reader, &mut head.req.body) } else { read_exactly(reader, head.length, &mut head.req.body) }
}

fn too_large() -> Resp {
    fixed(413, "payload too large", &[])
}

/// Appends the next `n` bytes to `body`; `n` is at most `MAX_BODY`.
fn read_exactly(reader: &mut impl BufRead, n: u64, body: &mut Vec<u8>) -> Result<(), Resp> {
    match reader.take(n).read_to_end(body) {
        Ok(read) if read as u64 == n => Ok(()),
        _ => Err(bad_request()),
    }
}

/// The daemon's webhook receiver (`kiln-runtime`, `daemon/request.rs`) reads chunked bodies much the same way: a fix to
/// the framing here probably belongs there too.
fn read_chunks(reader: &mut impl BufRead, body: &mut Vec<u8>) -> Result<(), Resp> {
    loop {
        let line = read_line(reader)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).map_err(|_| bad_request())?;
        if size == 0 {
            // Trailers, if any, say nothing we use.
            return Ok(());
        }
        if size > MAX_BODY - body.len() as u64 {
            return Err(too_large());
        }
        read_exactly(reader, size, body)?;
        if !read_line(reader)?.is_empty() {
            return Err(bad_request());
        }
    }
}

/// One `CRLF`-ended line of a chunked body, without its ending.
fn read_line(reader: &mut impl BufRead) -> Result<String, Resp> {
    let mut line = String::new();
    reader.take(128).read_line(&mut line).map_err(|_| bad_request())?;
    line.strip_suffix("\r\n").map(str::to_string).ok_or_else(bad_request)
}

fn write_response(mut stream: &TcpStream, resp: &Resp, head_only: bool) -> io::Result<()> {
    let mut out = format!("HTTP/1.1 {} \r\nContent-Length: {}\r\nConnection: close\r\n", resp.status, resp.body.len()).into_bytes();
    for (name, value) in &resp.headers {
        // A line break would end the header early.
        if !name.contains(['\r', '\n']) && !value.contains(['\r', '\n']) {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
    }
    out.extend_from_slice(b"\r\n");
    if !head_only {
        out.extend_from_slice(&resp.body);
    }
    stream.write_all(&out)
}

/// Says we are done, then discards what the client is still sending: closing on unread bytes resets the connection,
/// which can lose the answer on its way.
fn close(stream: &TcpStream) {
    if stream.shutdown(Shutdown::Write).is_ok() {
        let rest = Timed { stream, until: Instant::now() + Duration::from_secs(1) };
        let _ = io::copy(&mut rest.take(HEAD_LIMIT as u64), &mut io::sink());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::reader::Reader;
    use crate::server::router::{App, WorkbenchConfig};
    use crate::server::testdb::{self, TempDir};
    use std::io::Write;
    use std::net::TcpStream;

    fn ok(_: Req) -> Resp {
        Resp { status: 200, headers: vec![], body: b"hello".to_vec() }
    }

    #[test]
    fn serve_refuses_a_non_loopback_address() {
        // serve_on only: serve would block forever if the check regressed.
        assert!(serve_on("0.0.0.0:0".parse().unwrap(), ok).is_err());
        assert!(serve_on("192.168.1.10:0".parse().unwrap(), ok).is_err());
    }

    fn raw(port: u16, request: &str) -> String {
        let mut s = send(port, request);
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap_or_else(|e| panic!("no answer to {request:?}: {e}"));
        out
    }

    /// Sends `request` and leaves the connection open; a read on it gives up after two seconds.
    fn send(port: u16, request: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        s
    }

    fn get(port: u16, host: &str) -> String {
        raw(port, &format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"))
    }

    #[test]
    fn a_real_request_is_guarded_by_host() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let port = h.port();
        let bad = get(port, "evil.test");
        assert!(bad.starts_with("HTTP/1.1 403"), "{bad}");
        assert!(!bad.contains("evil"));
        let good = get(port, &format!("127.0.0.1:{port}"));
        assert!(good.starts_with("HTTP/1.1 200"), "{good}");
        assert!(good.ends_with("hello"));
        h.stop();
    }

    #[test]
    fn every_response_of_a_real_server_forbids_framing() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let host = format!("localhost:{p}");
        let responses = [
            ("200", get(p, &host)),
            ("403", get(p, "evil.test")),
            ("405", raw(p, &format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"))),
        ];
        for (what, r) in responses {
            let head = r.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
            assert!(head.contains("x-frame-options: deny"), "{what}: {head}");
            assert!(head.contains("content-security-policy: frame-ancestors 'none'"), "{what}: {head}");
        }
        h.stop();
    }

    #[test]
    fn socket_level_header_cases() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let host = format!("localhost:{p}");

        let r = raw(p, &format!("GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: https://evil.test\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        assert!(!r.contains("evil"));

        let r = raw(p, &format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 405"), "{r}");
        assert!(r.to_ascii_lowercase().contains("allow: get"), "{r}");

        let r = raw(p, "GET / HTTP/1.0\r\n\r\n");
        assert!(r.starts_with("HTTP/1.0 403") || r.starts_with("HTTP/1.1 403"), "{r}");

        let r = raw(p, &format!("GET / HTTP/1.1\r\nhost: {host}\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");

        // Duplicate Host: the first wins (current behaviour).
        let r = raw(p, &format!("GET / HTTP/1.1\r\nHost: {host}\r\nHost: evil.test\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        h.stop();
    }

    /// The workbench's app over a store with one project, served; the connection sees what it wrote.
    fn pausing(dir: &TempDir) -> (Handle, u16, rusqlite::Connection) {
        let db = testdb::full(&dir.db());
        testdb::catalog_project(&db, "o/r", "p1", "Cityloom", "cityloom", false);
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = WorkbenchConfig { stale_after_secs: 1800, heavy_builds: None, hidden_token_file: None };
        let app = App::new(Reader::open(&dir.db()), config, port, Box::new(|| 100));
        let h = serve_on(([127, 0, 0, 1], port).into(), move |req| app.handle(&req)).unwrap();
        (h, port, db)
    }

    /// A pause request: `headers` follow `Host`, and `rest` is the length header, the blank line and the body.
    fn pause(port: u16, headers: &str, rest: &str) -> String {
        raw(port, &format!("POST /api/project/p1/pause HTTP/1.1\r\nHost: localhost:{port}\r\n{headers}Connection: close\r\n{rest}"))
    }

    fn sized(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    fn ours(port: u16) -> String {
        format!("Origin: http://localhost:{port}\r\nContent-Type: application/json\r\n")
    }

    fn pauses(db: &rusqlite::Connection) -> i64 {
        db.query_row("SELECT COUNT(*) FROM project_pauses", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_pause_request_arrives_with_its_body() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        let r = pause(port, &ours(port), &sized(r#"{"paused":true}"#));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.ends_with(r#"{"paused":true}"#), "{r}");
        assert_eq!(pauses(&db), 1);
        h.stop();
    }

    #[test]
    fn a_body_over_1024_bytes_is_413_and_writes_nothing() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        // JSON allows the padding, so only its length is wrong.
        let body = format!("{{\"paused\":true{}}}", " ".repeat(1025 - 15));
        assert_eq!(body.len(), 1025);
        let chunked = format!("Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        for rest in [sized(&body), chunked] {
            let r = pause(port, &ours(port), &rest);
            assert!(r.starts_with("HTTP/1.1 413"), "{r}");
            assert!(r.to_ascii_lowercase().contains("x-frame-options: deny"), "{r}");
        }
        assert_eq!(pauses(&db), 0);
        // One byte less is taken.
        let r = pause(port, &ours(port), &sized(&body.replacen(' ', "", 1)));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        h.stop();
    }

    /// Closing on bytes not yet read would reset the connection, and could lose the answer with it.
    #[test]
    fn a_refusal_reaches_a_client_that_sent_more_than_was_read() {
        let dir = TempDir::new();
        let (h, port, _db) = pausing(&dir);
        let body = sized(&" ".repeat(48 * 1024));
        for _ in 0..20 {
            let r = pause(port, &ours(port), &body);
            assert!(r.starts_with("HTTP/1.1 413"), "{r}");
        }
        h.stop();
    }

    #[test]
    fn a_malformed_chunked_body_is_400_and_writes_nothing() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        let r = pause(port, &ours(port), "Transfer-Encoding: chunked\r\n\r\nnot a size\r\n");
        assert!(r.starts_with("HTTP/1.1 400"), "{r}");
        assert_eq!(pauses(&db), 0);
        h.stop();
    }

    #[test]
    fn a_chunked_body_is_put_together() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        // One chunk, then two with an extension and a trailer.
        for chunks in ["f\r\n{\"paused\":true}\r\n0\r\n\r\n", "5;a=b\r\n{\"pau\r\nA\r\nsed\":true}\r\n0\r\nX-T: 1\r\n\r\n"] {
            let r = pause(port, &ours(port), &format!("Transfer-Encoding: chunked\r\n\r\n{chunks}"));
            assert!(r.starts_with("HTTP/1.1 200"), "{chunks:?}: {r}");
            assert!(r.ends_with(r#"{"paused":true}"#), "{chunks:?}: {r}");
        }
        assert_eq!(pauses(&db), 1);
        h.stop();
    }

    #[test]
    fn a_body_the_server_cannot_take_writes_nothing() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        let chunked = |chunks: &str| format!("Transfer-Encoding: chunked\r\n\r\n{chunks}");
        let many = format!("{}0\r\n\r\n", format!("200\r\n{}\r\n", " ".repeat(512)).repeat(3));
        for (rest, status) in [
            (chunked(&many), "413"),
            (chunked("10000000000000000\r\n"), "400"),
            (chunked("2\r\n{}0\r\n\r\n"), "400"),
            (chunked("f\r\n{\"pau"), "400"),
            ("Transfer-Encoding: gzip\r\n\r\n".to_string(), "400"),
            ("Content-Length: 20\r\n\r\n{\"paused\":true}".to_string(), "400"),
        ] {
            let s = send(port, &format!("POST /api/project/p1/pause HTTP/1.1\r\nHost: localhost:{port}\r\n{}{rest}", ours(port)));
            // Nothing more is coming.
            s.shutdown(std::net::Shutdown::Write).unwrap();
            let r = until_closed(s);
            assert!(r.starts_with(&format!("HTTP/1.1 {status}")), "{rest:.60?}: {r}");
        }
        assert_eq!(pauses(&db), 0);
        h.stop();
    }

    #[test]
    fn a_pause_the_guard_refuses_writes_nothing() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        let body = sized(r#"{"paused":true}"#);
        for (headers, status) in [
            ("Content-Type: application/json\r\n".to_string(), "403"),
            ("Origin: http://evil.test\r\nContent-Type: application/json\r\n".to_string(), "403"),
            (format!("Origin: http://localhost:{port}\r\nContent-Type: text/plain\r\n"), "415"),
        ] {
            let r = pause(port, &headers, &body);
            assert!(r.starts_with(&format!("HTTP/1.1 {status}")), "{headers}: {r}");
        }
        assert_eq!(pauses(&db), 0);
        h.stop();
    }

    /// With `Expect` the client sends its body when told to; a refused request is not told to.
    #[test]
    fn only_a_post_the_guard_let_through_is_asked_for_its_body() {
        let dir = TempDir::new();
        let (h, port, db) = pausing(&dir);
        let r = pause(port, "Content-Type: application/json\r\nExpect: 100-continue\r\n", "Content-Length: 15\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        let r = pause(port, &format!("{}Expect: 100-continue\r\n", ours(port)), &sized(r#"{"paused":true}"#));
        assert!(r.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200"), "{r}");
        assert_eq!(pauses(&db), 1);
        h.stop();
    }

    /// A length no body has: the server must neither allocate it nor die of it.
    fn survives_a_declared_length(length: &str) {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let host = format!("localhost:{p}");
        for method in ["GET", "POST"] {
            let mut s = send(p, &format!("{method} / HTTP/1.1\r\nHost: {host}\r\nContent-Length: {length}\r\n\r\n"));
            s.shutdown(std::net::Shutdown::Write).unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            assert!(get(p, &host).starts_with("HTTP/1.1 200"), "after {method} with {length}");
        }
        h.stop();
    }

    #[test]
    fn the_largest_content_length_does_not_stop_the_server() {
        survives_a_declared_length("18446744073709551615");
    }

    #[test]
    fn a_content_length_no_allocation_can_hold_does_not_stop_the_server() {
        survives_a_declared_length("4611686018427387904");
    }

    #[test]
    fn a_body_that_never_arrives_blocks_no_other_request() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let host = format!("localhost:{p}");
        // Refused and allowed, sized and chunked: in none does the body come.
        let stalled: Vec<_> = [
            "POST / HTTP/1.1\r\nHost: evil.test\r\nContent-Length: 2000\r\n\r\n".to_string(),
            format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 2000\r\n\r\n"),
            format!("GET / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 2000\r\n\r\n"),
        ]
        .iter()
        .map(|r| send(p, r))
        .collect();
        assert!(get(p, &host).starts_with("HTTP/1.1 200"));
        drop(stalled);
        h.stop();
    }

    #[test]
    fn an_allowed_body_that_never_arrives_blocks_no_other_request() {
        let dir = TempDir::new();
        let (h, port, _db) = pausing(&dir);
        let head = format!("POST /api/project/p1/pause HTTP/1.1\r\nHost: localhost:{port}\r\n{}", ours(port));
        let stalled = [send(port, &format!("{head}Content-Length: 1025\r\n\r\n")), send(port, &format!("{head}Transfer-Encoding: chunked\r\n\r\n"))];
        // Give the server time to start on them.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let r = pause(port, &ours(port), &sized(r#"{"paused":true}"#));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        drop(stalled);
        h.stop();
    }

    fn limited(deadline_ms: u64, max_connections: usize, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Handle {
        let limits = Limits { deadline: std::time::Duration::from_millis(deadline_ms), max_connections };
        serve_with("127.0.0.1:0".parse().unwrap(), handler, limits).unwrap()
    }

    /// What the server sends before it closes; empty when it closes without a word.
    fn until_closed(mut s: TcpStream) -> String {
        let mut out = String::new();
        if let Err(e) = s.read_to_string(&mut out) {
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "left open: {e}");
        }
        out
    }

    #[test]
    fn a_request_that_stalls_is_closed_at_the_deadline() {
        let h = limited(200, 8, ok);
        let p = h.port();
        for half in ["GET / HT".to_string(), format!("POST / HTTP/1.1\r\nHost: localhost:{p}\r\nContent-Length: 9\r\n\r\n")] {
            let answer = until_closed(send(p, &half));
            assert!(!answer.starts_with("HTTP/1.1 200"), "{half}: {answer}");
        }
        h.stop();
    }

    /// The deadline is for the whole request, so a byte now and then does not put it off.
    #[test]
    fn a_request_that_trickles_is_closed_at_the_deadline() {
        let h = limited(300, 8, ok);
        let mut s = send(h.port(), "GET / HTTP/1.1\r\nX: ");
        let started = std::time::Instant::now();
        while s.write_all(b"a").is_ok() {
            assert!(started.elapsed() < std::time::Duration::from_secs(2), "still open");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        h.stop();
    }

    #[test]
    fn a_connection_over_the_cap_is_closed_unanswered() {
        let h = limited(5000, 1, ok);
        let p = h.port();
        let host = format!("localhost:{p}");
        let held = send(p, "GET / HT");
        assert_eq!(until_closed(send(p, &format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n"))), "");
        drop(held);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(get(p, &host).starts_with("HTTP/1.1 200"), "the place is free again");
        h.stop();
    }

    #[test]
    fn a_head_the_server_cannot_use_is_400() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let start = format!("POST / HTTP/1.1\r\nHost: localhost:{p}\r\n");
        for request in [
            "not http\r\n\r\n".to_string(),
            format!("{start}Content-Length: -1\r\n\r\n"),
            format!("{start}Content-Length: 1\r\nContent-Length: 2\r\n\r\n"),
            format!("{start}X: {}", "a".repeat(HEAD_LIMIT)),
            format!("{start}{}\r\n", "X: a\r\n".repeat(100)),
        ] {
            let r = until_closed(send(p, &request));
            assert!(r.starts_with("HTTP/1.1 400"), "{:.80}: {r}", request);
            assert!(r.to_ascii_lowercase().contains("x-frame-options: deny"), "{r}");
        }
        h.stop();
    }

    /// Read as absent, an `Origin` that is not text would pass the guard.
    #[test]
    fn an_origin_that_is_not_text_is_refused() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let mut s = send(p, &format!("GET / HTTP/1.1\r\nHost: localhost:{p}\r\nOrigin: "));
        s.write_all(b"http://\xff\r\n\r\n").unwrap();
        let r = until_closed(s);
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        h.stop();
    }

    #[test]
    fn a_header_with_a_line_break_is_left_out() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), |req| {
            let headers = vec![("X-Ok".to_string(), "1".to_string()), ("X-Bad".to_string(), "1\r\nX-Added: 1".to_string())];
            Resp { headers, ..ok(req) }
        })
        .unwrap();
        let r = get(h.port(), &format!("localhost:{}", h.port()));
        assert!(r.contains("X-Ok: 1"), "{r}");
        assert!(!r.contains("X-Bad") && !r.contains("X-Added"), "{r}");
        h.stop();
    }

    #[test]
    fn a_head_request_is_answered_without_a_body() {
        let h = serve_on("127.0.0.1:0".parse().unwrap(), ok).unwrap();
        let p = h.port();
        let r = raw(p, &format!("HEAD / HTTP/1.1\r\nHost: localhost:{p}\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 405"), "{r}");
        assert!(r.ends_with("\r\n\r\n"), "{r}");
        h.stop();
    }

    #[test]
    fn a_handler_that_panics_costs_only_its_own_request() {
        let h = limited(5000, 1, |req| {
            assert_ne!(req.path, "/boom", "injected fault");
            ok(req)
        });
        let p = h.port();
        let host = format!("localhost:{p}");
        assert_eq!(until_closed(send(p, &format!("GET /boom HTTP/1.1\r\nHost: {host}\r\n\r\n"))), "");
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(get(p, &host).starts_with("HTTP/1.1 200"));
        h.stop();
    }
}
