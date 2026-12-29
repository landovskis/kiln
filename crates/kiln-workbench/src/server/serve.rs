//! A thin blocking adapter between `tiny_http` and the pure `http` types.

use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::server::http::{Guard, Req, Resp, fixed, harden};

/// The longest `POST` body taken, in bytes: a pause state is far shorter.
const MAX_BODY: u64 = 1024;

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
    server: Arc<tiny_http::Server>,
    port: u16,
    thread: std::thread::JoinHandle<()>,
}

impl Handle {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address the listener is bound to.
    pub fn addr(&self) -> Option<SocketAddr> {
        self.server.server_addr().to_ip()
    }

    pub fn stop(self) {
        self.server.unblock();
        let _ = self.thread.join();
    }
}

/// Binds `addr` (loopback only) and answers requests on a thread.
pub fn serve_on(addr: SocketAddr, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Result<Handle, ServeError> {
    if !addr.ip().is_loopback() {
        return Err(ServeError("refusing to bind a non-loopback address".into()));
    }
    let server = tiny_http::Server::http(addr).map_err(|e| ServeError(e.to_string()))?;
    let port = server.server_addr().to_ip().ok_or_else(|| ServeError("no IP address bound".into()))?.port();
    let server = Arc::new(server);
    let guard = Guard { port };
    let thread = {
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let resp = handle(&guard, &handler, &mut request);
                let _ = request.respond(to_tiny(resp));
            }
        })
    };
    Ok(Handle { server, port, thread })
}

/// Binds `addr` (loopback only) and serves until the process ends.
pub fn serve(addr: SocketAddr, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Result<(), ServeError> {
    let handle = serve_on(addr, handler)?;
    let _ = handle.thread.join();
    Ok(())
}

/// The first header of that name wins (names are case-insensitive). That is
/// safe because the handler sees only the reduced `Req`, never the raw headers.
fn header(request: &tiny_http::Request, name: &'static str) -> Option<String> {
    request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_string())
}

fn handle(guard: &Guard, handler: &impl Fn(Req) -> Resp, request: &mut tiny_http::Request) -> Resp {
    let mut req = Req {
        method: request.method().as_str().to_string(),
        path: request.url().to_string(),
        host: header(request, "Host"),
        origin: header(request, "Origin"),
        authorization: header(request, "Authorization"),
        content_type: header(request, "Content-Type"),
        body: Vec::new(),
    };
    // The one place every response passes, whoever built it.
    harden(match guard.check(&req).and_then(|()| read_body(&mut req, request)) {
        Ok(()) => handler(req),
        Err(resp) => resp,
    })
}

/// Puts a `POST`'s body in `req`. Called only for a request the guard let through, so we never read a refused one's body.
/// `tiny_http` still takes it off the socket: a body declared at 1024 bytes or less before we see the request, the rest of
/// a longer one when the request is dropped, on the handler thread.
fn read_body(req: &mut Req, request: &mut tiny_http::Request) -> Result<(), Resp> {
    if req.method != "POST" {
        return Ok(());
    }
    // One byte past the limit tells a body that is too long from one that just fits, whatever length it claims.
    request.as_reader().take(MAX_BODY + 1).read_to_end(&mut req.body).map_err(|_| fixed(400, "bad request", &[]))?;
    if req.body.len() as u64 > MAX_BODY {
        return Err(fixed(413, "payload too large", &[]));
    }
    Ok(())
}

fn to_tiny(resp: Resp) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let mut out = tiny_http::Response::from_data(resp.body).with_status_code(resp.status);
    for (k, v) in resp.headers {
        if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            out.add_header(h);
        }
    }
    out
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
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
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

    /// With `Expect` the server asks for a body only when we read it, so a refused request gets no `100 Continue`. With
    /// `Content-Length: 0` this shows nothing about a body that is sent: `tiny_http` drains a declared body over 1024 bytes
    /// when the request is dropped, on the handler thread.
    #[test]
    fn a_refused_post_is_not_asked_for_its_body() {
        let dir = TempDir::new();
        let (h, port, _db) = pausing(&dir);
        let r = pause(port, "Content-Type: application/json\r\nExpect: 100-continue\r\n", "Content-Length: 0\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        h.stop();
    }
}
