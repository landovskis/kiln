//! The provider forwarder: plain HTTP in from a station, TLS out to the provider with the real key.
//!
//! The caller is named by its connection's source address and must be registered in state `Provider`. The policy is
//! asked with the method and the path (without its query string). The caller's own credentials are dropped and the key
//! added; the answer streams back as it arrives, and the tokens it reports are counted. One request per connection: the
//! answer carries `Connection: close`. The key never appears in an answer, an error or a log line.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::http::{self, HeaderName, HeaderValue, Method, Response};

use super::decide::{Decider, Request};
use super::http::{BodyError, Head, HeadError, body_length, read_body, read_head, refuse, refuse_with};
use super::registry::{Registry, State};
use super::usage::Usage;
use crate::shared::source::SecretString;
use crate::shared::tls::trusted;

const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// The most a request body may take, and the most of a JSON answer kept to read its usage.
const MAX_BODY: u64 = 32 * 1024 * 1024;
/// The longest an SSE line may be and still be read for usage.
const MAX_LINE: usize = 1024 * 1024;
const PROVIDER_PORT: u16 = 443;

/// Where requests go, and the host the policy is asked about.
pub(crate) struct Upstream {
    /// Scheme and authority, no trailing slash: the request target is appended as received.
    pub base: String,
    pub policy_host: String,
}

impl Upstream {
    /// The provider at `base`; the policy is asked about `base`'s own host.
    pub fn new(base: &str) -> Result<Upstream, String> {
        let base = base.trim_end_matches('/');
        let uri: http::Uri = base.parse().map_err(|_| "the provider URL is malformed".to_string())?;
        let host = uri.host().filter(|_| uri.scheme().is_some()).ok_or("the provider URL has no scheme or host")?;
        Ok(Upstream { base: base.to_string(), policy_host: host.to_ascii_lowercase() })
    }
}

/// How long the forwarder waits on either end.
struct Limits {
    /// The longest the whole request body may take to arrive.
    body: Duration,
    /// The longest one write of the answer to the client may block.
    client_write: Duration,
    agent: ureq::Agent,
}

impl Limits {
    fn new(body: Duration, client_write: Duration, upstream_read: Duration) -> Limits {
        Limits { body, client_write, agent: agent(upstream_read) }
    }
}

static PRODUCTION: LazyLock<Limits> = LazyLock::new(|| Limits::new(Duration::from_secs(120), Duration::from_secs(120), Duration::from_secs(15 * 60)));

/// The agent for every request: no redirects, no proxy, upstream errors handed back as answers, no compression asked
/// for (the answer streams through as sent and its usage stays readable), and a read may wait `read` (a long answer
/// streams slowly). Nothing is added to what the caller sent but the key. It trusts the roots Kiln's other HTTPS clients
/// trust (`shared::tls`): the built-in ones, unless `SSL_CERT_FILE` names a bundle. No setting of Kiln's puts that
/// variable in the proxy's container (`sandbox::infra`); only its image can, as the live tests' does.
fn agent(read: Duration) -> ureq::Agent {
    trusted(ureq::Agent::config_builder())
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .user_agent("")
        .accept("")
        .accept_encoding("")
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_per_read(Some(read))
        .build()
        .into()
}

pub(crate) fn serve_provider(
    stream: TcpStream,
    key: &SecretString,
    upstream: &Upstream,
    registry: &Registry,
    usage: &Usage,
    decider: &dyn Decider,
    now: &dyn Fn() -> i64,
) {
    serve(stream, key, upstream, registry, usage, decider, now, &PRODUCTION, &|line| eprintln!("kiln-proxy: {line}"));
}

#[allow(clippy::too_many_arguments)]
fn serve(
    mut stream: TcpStream,
    key: &SecretString,
    upstream: &Upstream,
    registry: &Registry,
    usage: &Usage,
    decider: &dyn Decider,
    now: &dyn Fn() -> i64,
    limits: &Limits,
    log: &dyn Fn(&str),
) {
    let Ok(peer) = stream.peer_addr() else { return };
    let mut buf = Vec::new();
    let head = match read_head(&mut stream, &mut buf, Instant::now() + HEAD_TIMEOUT) {
        Ok(head) => head,
        Err(HeadError::Gone) => return,
        Err(HeadError::TooLarge) => return refuse(stream, 431, "Request Header Fields Too Large", "the request header is too large"),
        Err(HeadError::Bad) => return refuse(stream, 400, "Bad Request", "the request is malformed"),
    };
    // A tunnel is asked of the tunnel port; this one only forwards.
    if head.method == "CONNECT" {
        return refuse_with(
            stream,
            405,
            "Method Not Allowed",
            "CONNECT is served on the tunnel port",
            "Allow: GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS\r\n",
        );
    }
    let Some(reg) = registry.by_address(peer.ip()) else {
        return refuse(stream, 403, "Forbidden", "the caller is not registered");
    };
    if !matches!(reg.state, State::Provider | State::ProviderAndCrates) {
        return refuse(stream, 403, "Forbidden", "the caller may not reach the provider now");
    }
    if !head.target.starts_with('/') {
        return refuse(stream, 400, "Bad Request", "the target must be a path");
    }
    let length = match body_length(&head, MAX_BODY, "the request body is over 32 MiB") {
        Ok(length) => length,
        Err((code, text, reason)) => return refuse(stream, code, text, reason),
    };
    let path = head.target.split('?').next().unwrap_or_default().to_string();
    let snapshot = usage.snapshot(&reg.caller, &reg.container, now());
    let request = Request { state: reg.state, host: upstream.policy_host.clone(), port: PROVIDER_PORT, method: head.method.clone(), path: Some(path) };
    let decision = decider.decide(&reg, &request, &snapshot);
    if !decision.allow {
        return refuse(stream, 403, "Forbidden", &decision.reason);
    }
    if head.values("expect").any(|v| v.eq_ignore_ascii_case(b"100-continue")) && stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
        return;
    }
    let body = match read_body(&mut stream, &buf[head.len..], length, Instant::now() + limits.body) {
        Ok(body) => body,
        Err(BodyError::Gone) => return,
        Err(BodyError::Late) => return refuse(stream, 408, "Request Timeout", "the request body did not arrive in time"),
    };
    // `SecretString::from_file` has refused a key that is not a header value; this only catches one built otherwise.
    let Ok(mut credential) = HeaderValue::from_bytes(key.expose().as_bytes()) else {
        log("the provider key is not a valid header value");
        return refuse(stream, 500, "Internal Server Error", "the proxy's provider key is unusable");
    };
    credential.set_sensitive(true);
    let outgoing = match build(&head, body, credential, upstream) {
        Ok(outgoing) => outgoing,
        Err(()) => return refuse(stream, 400, "Bad Request", "the request has a header that cannot be forwarded"),
    };
    let response = match send(&limits.agent, outgoing) {
        Ok(response) => response,
        Err(error) => {
            let why = failure(&error);
            log(&format!("{}: provider request {} {} failed: {why}", reg.container, request.method, request.path.as_deref().unwrap_or_default()));
            return refuse(stream, 502, "Bad Gateway", why);
        }
    };
    // A client that stops reading is treated as one that hung up once a write has blocked this long.
    if stream.set_write_timeout(Some(limits.client_write)).is_err() {
        return;
    }
    let tokens = relay(&mut stream, response);
    usage.add(&reg.caller, &reg.container, 1, tokens, now());
    let _ = stream.shutdown(Shutdown::Write);
}

/// Header fields that belong to one connection (RFC 9110 §7.6.1), never passed on in either direction.
const HOP_BY_HOP: [&str; 7] = ["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];

/// The caller's header fields the provider must not see: its credentials, its view of the host, framing the proxy
/// sets itself, and compression, which would hide the usage the proxy counts.
const DROPPED: [&str; 7] = ["x-api-key", "authorization", "proxy-authorization", "host", "content-length", "expect", "accept-encoding"];

/// The field names a `Connection` header lists, lowercased.
fn listed_in_connection<'a>(fields: impl Iterator<Item = (&'a str, &'a [u8])>) -> Vec<String> {
    fields
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| String::from_utf8_lossy(value).split(',').map(|v| v.trim().to_ascii_lowercase()).collect::<Vec<_>>())
        .filter(|v| !v.is_empty())
        .collect()
}

fn hop_by_hop(name: &str, listed: &[String]) -> bool {
    HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h)) || listed.iter().any(|l| name.eq_ignore_ascii_case(l))
}

/// The request for the provider: same method and target, the caller's header fields less the dropped ones, and the key.
fn build(head: &Head, body: Vec<u8>, credential: HeaderValue, upstream: &Upstream) -> Result<http::Request<Vec<u8>>, ()> {
    let method = Method::from_bytes(head.method.as_bytes()).map_err(|_| ())?;
    let mut request = http::Request::builder().method(method).uri(format!("{}{}", upstream.base, head.target));
    let listed = listed_in_connection(head.headers.iter().map(|(n, v)| (n.as_str(), v.as_slice())));
    for (name, value) in &head.headers {
        if hop_by_hop(name, &listed) || DROPPED.iter().any(|d| name.eq_ignore_ascii_case(d)) {
            continue;
        }
        request = request.header(HeaderName::from_bytes(name.as_bytes()).map_err(|_| ())?, HeaderValue::from_bytes(value).map_err(|_| ())?);
    }
    request.header("x-api-key", credential).body(body).map_err(|_| ())
}

/// Sends the request; a request without a body goes without one.
fn send(agent: &ureq::Agent, request: http::Request<Vec<u8>>) -> Result<Response<ureq::Body>, ureq::Error> {
    if request.body().is_empty() && !matches!(*request.method(), Method::POST | Method::PUT | Method::PATCH) {
        let (parts, _) = request.into_parts();
        agent.run(http::Request::from_parts(parts, ()))
    } else {
        agent.run(request)
    }
}

/// A short reason for a failed exchange with the provider: fixed text only, so neither the key nor the URL can slip in.
fn failure(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => "the provider did not answer in time",
        ureq::Error::HostNotFound => "the provider's name does not resolve",
        ureq::Error::ConnectionFailed | ureq::Error::Io(_) => "the provider could not be reached",
        _ => "the request to the provider failed",
    }
}

/// Writes the answer's status and header, then copies its body as it arrives. Returns the tokens it reported. Stops
/// when the provider ends the body, fails, or the client stops reading.
fn relay(stream: &mut TcpStream, response: Response<ureq::Body>) -> u64 {
    let (parts, body) = response.into_parts();
    let status = parts.status;
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or("Unknown")).into_bytes();
    let listed = listed_in_connection(parts.headers.iter().map(|(n, v)| (n.as_str(), v.as_bytes())));
    for (name, value) in &parts.headers {
        if hop_by_hop(name.as_str(), &listed) {
            continue;
        }
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    let content_type = parts.headers.get(http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let mut meter = Meter::for_content_type(content_type);
    let _ = stream.set_nodelay(true);
    if stream.write_all(&head).is_err() {
        return 0;
    }
    let mut reader = body.into_reader();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        meter.feed(&chunk[..n]);
        if stream.write_all(&chunk[..n]).and_then(|()| stream.flush()).is_err() {
            break;
        }
    }
    // Dropping the reader closes the provider's connection when the body was not read to its end.
    drop(reader);
    meter.tokens()
}

/// The token counts an answer reports. Each field keeps the last value seen: `message_delta` counts are cumulative.
#[derive(Default)]
struct Tokens {
    input: u64,
    cache_creation: u64,
    cache_read: u64,
    output: u64,
}

impl Tokens {
    fn take(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage else { return };
        let fields = [
            ("input_tokens", &mut self.input),
            ("cache_creation_input_tokens", &mut self.cache_creation),
            ("cache_read_input_tokens", &mut self.cache_read),
            ("output_tokens", &mut self.output),
        ];
        for (name, slot) in fields {
            if let Some(n) = usage.get(name).and_then(Value::as_u64) {
                *slot = n;
            }
        }
    }

    fn total(&self) -> u64 {
        self.input.saturating_add(self.cache_creation).saturating_add(self.cache_read).saturating_add(self.output)
    }
}

/// Reads usage from an answer as it streams past, holding at most one SSE line or one bounded JSON body.
enum Meter {
    /// `text/event-stream`: the line being read, and whether it grew too long to read.
    Events {
        line: Vec<u8>,
        overlong: bool,
        tokens: Tokens,
    },
    /// JSON: the body so far, or `None` once it is over the bound.
    Json(Option<Vec<u8>>),
    Other,
}

impl Meter {
    fn for_content_type(content_type: &str) -> Meter {
        let essence = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if essence == "text/event-stream" {
            Meter::Events { line: Vec::new(), overlong: false, tokens: Tokens::default() }
        } else if essence == "application/json" || essence.ends_with("+json") {
            Meter::Json(Some(Vec::new()))
        } else {
            Meter::Other
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        match self {
            Meter::Events { line, overlong, tokens } => {
                while !data.is_empty() {
                    let (part, ended) = match data.iter().position(|&b| b == b'\n') {
                        Some(i) => (&data[..i], true),
                        None => (data, false),
                    };
                    data = if ended { &data[part.len() + 1..] } else { &[] };
                    if !*overlong {
                        line.extend_from_slice(part);
                        if line.len() > MAX_LINE {
                            *overlong = true;
                            *line = Vec::new();
                        }
                    }
                    if ended {
                        if !*overlong {
                            event_line(line, tokens);
                        }
                        line.clear();
                        *overlong = false;
                    }
                }
            }
            Meter::Json(kept) => {
                if let Some(body) = kept {
                    if (body.len() + data.len()) as u64 > MAX_BODY {
                        *kept = None;
                    } else {
                        body.extend_from_slice(data);
                    }
                }
            }
            Meter::Other => {}
        }
    }

    fn tokens(self) -> u64 {
        match self {
            Meter::Events { tokens, .. } => tokens.total(),
            Meter::Json(Some(body)) => {
                let mut tokens = Tokens::default();
                if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                    tokens.take(value.get("usage"));
                }
                tokens.total()
            }
            Meter::Json(None) | Meter::Other => 0,
        }
    }
}

/// Takes the usage from one SSE line when it is the data of a `message_start` or `message_delta` event.
fn event_line(line: &[u8], tokens: &mut Tokens) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(data) = line.strip_prefix(b"data:") else { return };
    let data = data.strip_prefix(b" ").unwrap_or(data);
    let Ok(event) = serde_json::from_slice::<Value>(data) else { return };
    match event.get("type").and_then(Value::as_str) {
        Some("message_start") => tokens.take(event.get("message").and_then(|m| m.get("usage"))),
        Some("message_delta") => tokens.take(event.get("usage")),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use kiln_core::sandbox::Caller;

    use super::super::decide::{Decision, Request};
    use super::super::registry::{Registration, State};
    use super::super::usage::{Counts, UsageInput};
    use super::*;

    const NOW: i64 = 1_797_849_000;
    const KEY: &str = "sk-made-up-real-key-0123456789";
    const PLACEHOLDER: &str = "placeholder-key";
    const PROVIDER: &str = "api.anthropic.com";
    const CONTAINER: &str = "kiln-station-x";

    /// Records what it was asked and answers the same every time.
    struct Fake {
        allow: bool,
        reason: &'static str,
        asked: Mutex<Vec<Request>>,
    }

    impl Fake {
        fn allowing() -> Fake {
            Fake { allow: true, reason: "allowed", asked: Mutex::new(vec![]) }
        }
        fn refusing(reason: &'static str) -> Fake {
            Fake { allow: false, reason, asked: Mutex::new(vec![]) }
        }
        fn asked(&self) -> Vec<Request> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl Decider for Fake {
        fn decide(&self, _reg: &Registration, req: &Request, _usage: &UsageInput) -> Decision {
            self.asked.lock().unwrap().push(req.clone());
            Decision { allow: self.allow, reason: self.reason.to_string() }
        }
    }

    fn station() -> Caller {
        Caller::station(Some("WI-12"), "implement")
    }

    fn registry_of(caller: Caller, state: State) -> Registry {
        let registry = Registry::new();
        registry.put(Registration { registries: vec![], container: CONTAINER.into(), addresses: vec!["127.0.0.1".parse().unwrap()], caller, state });
        registry
    }

    fn registry(state: State) -> Registry {
        registry_of(station(), state)
    }

    fn counts(usage: &Usage, caller: &Caller) -> Counts {
        usage.snapshot(caller, CONTAINER, NOW).container
    }

    fn upstream(addr: SocketAddr) -> Upstream {
        Upstream { base: format!("http://{addr}"), policy_host: PROVIDER.into() }
    }

    /// What the stub provider received.
    #[derive(Debug, Default)]
    struct Recorded {
        method: String,
        target: String,
        /// Lowercased names, in order.
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Recorded {
        fn all(&self, name: &str) -> Vec<&str> {
            self.headers.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str()).collect()
        }
    }

    /// A provider on loopback that takes one request, records it, and lets `answer` write the raw response. A raw
    /// socket rather than `tiny_http`, whose chunked writer buffers: the streaming tests must control when each byte
    /// leaves.
    fn stub(answer: impl FnOnce(TcpStream) + Send + 'static) -> (SocketAddr, std::thread::JoinHandle<Recorded>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (mut recorded, len) = loop {
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0, "the proxy closed before sending a whole header");
                buf.extend_from_slice(&chunk[..n]);
                let mut headers = [httparse::EMPTY_HEADER; 64];
                let mut req = httparse::Request::new(&mut headers);
                if let httparse::Status::Complete(len) = req.parse(&buf).unwrap() {
                    let headers = req.headers.iter().map(|h| (h.name.to_ascii_lowercase(), String::from_utf8(h.value.to_vec()).unwrap())).collect::<Vec<_>>();
                    break (Recorded { method: req.method.unwrap().into(), target: req.path.unwrap().into(), headers, body: vec![] }, len);
                }
            };
            let length: usize = recorded.all("content-length").first().map_or(0, |v| v.parse().unwrap());
            assert!(recorded.all("transfer-encoding").is_empty(), "the body is sent with a length");
            recorded.body = buf[len..].to_vec();
            while recorded.body.len() < length {
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0);
                recorded.body.extend_from_slice(&chunk[..n]);
            }
            answer(s);
            recorded
        });
        (addr, handle)
    }

    /// A port with nobody behind it.
    fn closed_port() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    /// A listener that must never be connected to.
    fn untouched() -> TcpListener {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        l
    }

    fn assert_untouched(l: &TcpListener) {
        assert_eq!(l.accept().map(|_| ()).unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "upstream was called");
    }

    fn chunk(s: &mut TcpStream, data: &str) -> std::io::Result<()> {
        s.write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())?;
        s.flush()
    }

    const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n";

    /// How long the handler may take to return after its client left. Not at once: it counts the request's tokens before it
    /// returns, which writes the usage file to the disk itself (`Usage`), and that takes seconds while other programs write
    /// a lot. A handler that did not notice would take the 20 s of the limits these tests set.
    const LET_GO: Duration = Duration::from_secs(15);

    struct Outcome {
        usage: Usage,
        log: Vec<String>,
        /// From the moment `client` returned until the handler did.
        after_client: Duration,
    }

    /// Runs the forwarder on one accepted connection while `client` talks to it, with limits no test should reach.
    fn run(registry: &Registry, decider: &Fake, upstream: &Upstream, client: impl FnOnce(TcpStream)) -> Outcome {
        let ample = Duration::from_secs(20);
        run_with(&Limits::new(ample, ample, ample), registry, decider, upstream, client)
    }

    fn run_with(limits: &Limits, registry: &Registry, decider: &Fake, upstream: &Upstream, client: impl FnOnce(TcpStream)) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage::open(&dir.path().join("usage.json"), NOW).unwrap();
        let log = Mutex::new(Vec::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let key = SecretString::new(KEY.to_string());
        let after_client = std::thread::scope(|scope| {
            let (usage, log, key) = (&usage, &log, &key);
            let (done_tx, done_rx) = mpsc::channel();
            let server = scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                serve(stream, key, upstream, registry, usage, decider, &|| NOW, limits, &|line| log.lock().unwrap().push(line.to_string()));
                done_tx.send(Instant::now()).unwrap();
            });
            let stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            client(stream);
            let returned = Instant::now();
            let done = done_rx.recv_timeout(Duration::from_secs(20)).expect("the handler never returned");
            server.join().unwrap();
            done.saturating_duration_since(returned)
        });
        Outcome { usage, log: log.into_inner().unwrap(), after_client }
    }

    fn read_all(mut s: TcpStream) -> String {
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn ask(registry: &Registry, decider: &Fake, upstream: &Upstream, request: &[u8]) -> (String, Outcome) {
        let mut answer = String::new();
        let outcome = run(registry, decider, upstream, |mut s| {
            s.write_all(request).unwrap();
            answer = read_all(s);
        });
        (answer, outcome)
    }

    fn status_of(response: &str) -> &str {
        response.split("\r\n").next().unwrap()
    }

    fn head_of(response: &str) -> &str {
        response.split_once("\r\n\r\n").unwrap().0
    }

    fn body_of(response: &str) -> &str {
        response.split_once("\r\n\r\n").unwrap().1
    }

    fn post(path: &str, extra: &str, body: &str) -> Vec<u8> {
        format!(
            "POST {path} HTTP/1.1\r\nHost: proxy.example.test:8080\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn json_answer(body: &str) -> impl FnOnce(TcpStream) + Send + 'static {
        let body = body.to_string();
        move |mut s| {
            s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
        }
    }

    #[test]
    fn the_key_is_added_and_the_callers_key_is_dropped() {
        let body = r#"{"model":"made-up-model","max_tokens":5}"#;
        let (addr, provider) = stub(json_answer(r#"{"id":"msg_1","usage":{"input_tokens":1,"output_tokens":1}}"#));
        let decider = Fake::allowing();
        let extra = format!(
            "x-api-key: {PLACEHOLDER}\r\nAuthorization: Bearer {PLACEHOLDER}\r\nProxy-Authorization: Basic eDp5\r\nanthropic-version: 2023-06-01\r\n\
             anthropic-beta: made-up-beta\r\nAccept: application/json\r\nConnection: keep-alive, X-Hop\r\nX-Hop: gone\r\nKeep-Alive: timeout=5\r\nTE: trailers\r\n"
        );
        let (answer, outcome) = ask(&registry(State::Provider), &decider, &upstream(addr), &post("/v1/messages?beta=true", &extra, body));
        let seen = provider.join().unwrap();

        assert_eq!(seen.method, "POST");
        assert_eq!(seen.target, "/v1/messages?beta=true", "the query string reaches the provider");
        assert_eq!(seen.all("x-api-key"), vec![KEY]);
        assert!(seen.all("authorization").is_empty());
        assert!(seen.all("proxy-authorization").is_empty());
        for hop in ["x-hop", "keep-alive", "te", "connection"] {
            assert!(seen.all(hop).is_empty(), "{hop} was passed on");
        }
        assert!(!seen.all("host").contains(&"proxy.example.test:8080"), "the caller's Host is not passed on");
        assert_eq!(seen.all("anthropic-version"), vec!["2023-06-01"]);
        assert_eq!(seen.all("anthropic-beta"), vec!["made-up-beta"]);
        assert_eq!(seen.all("content-type"), vec!["application/json"]);
        assert_eq!(seen.all("accept"), vec!["application/json"]);
        assert_eq!(seen.body, body.as_bytes());

        assert_eq!(status_of(&answer), "HTTP/1.1 200 OK");
        assert!(head_of(&answer).contains("\r\nConnection: close"), "{answer}");
        assert_eq!(body_of(&answer), r#"{"id":"msg_1","usage":{"input_tokens":1,"output_tokens":1}}"#);
        assert_eq!(
            decider.asked(),
            vec![Request { state: State::Provider, host: PROVIDER.into(), port: 443, method: "POST".into(), path: Some("/v1/messages".into()) }]
        );
        assert!(!answer.contains(KEY));
        assert!(outcome.log.iter().all(|l| !l.contains(KEY)));
    }

    #[test]
    fn a_streamed_answer_arrives_event_by_event() {
        let second_sent = Arc::new(AtomicBool::new(false));
        let (got_first_tx, got_first_rx) = mpsc::channel::<()>();
        let flag = second_sent.clone();
        let (addr, provider) = stub(move |mut s| {
            s.write_all(SSE_HEAD.as_bytes()).unwrap();
            chunk(&mut s, "event: ping\ndata: {\"type\":\"ping\",\"n\":1}\n\n").unwrap();
            // Waits until the client has the first event, or 5 s at most; the client checks which came first.
            let _ = got_first_rx.recv_timeout(Duration::from_secs(5));
            flag.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(200));
            chunk(&mut s, "event: ping\ndata: {\"type\":\"ping\",\"n\":2}\n\n").unwrap();
            s.write_all(b"0\r\n\r\n").unwrap();
        });
        let decider = Fake::allowing();
        let mut rest = String::new();
        run(&registry(State::Provider), &decider, &upstream(addr), |mut s| {
            s.write_all(&post("/v1/messages", "", "{}")).unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !String::from_utf8_lossy(&seen).contains("\"n\":1}") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "closed before the first event: {}", String::from_utf8_lossy(&seen));
                seen.extend_from_slice(&buf[..n]);
            }
            assert!(!second_sent.load(Ordering::SeqCst), "the first event arrived only after the second was sent");
            got_first_tx.send(()).unwrap();
            s.read_to_end(&mut seen).unwrap();
            rest = String::from_utf8(seen).unwrap();
        });
        provider.join().unwrap();
        assert_eq!(status_of(&rest), "HTTP/1.1 200 OK");
        let head = head_of(&rest).to_ascii_lowercase();
        assert!(head.contains("content-type: text/event-stream"), "{rest}");
        assert!(!head.contains("transfer-encoding"), "the body is sent to the client unchunked: {rest}");
        assert!(!head.contains("keep-alive"), "{rest}");
        assert_eq!(body_of(&rest), "event: ping\ndata: {\"type\":\"ping\",\"n\":1}\n\nevent: ping\ndata: {\"type\":\"ping\",\"n\":2}\n\n");
    }

    #[test]
    fn tokens_are_counted_from_a_streamed_answer() {
        let (addr, provider) = stub(|mut s| {
            s.write_all(SSE_HEAD.as_bytes()).unwrap();
            let start = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10,\
                         \"cache_creation_input_tokens\":3,\"cache_read_input_tokens\":2,\"output_tokens\":1}}}\r\n\r\n";
            // A data line split across two writes.
            let (a, b) = start.split_at(60);
            chunk(&mut s, a).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            chunk(&mut s, b).unwrap();
            chunk(&mut s, "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"usage\"}}\n\n").unwrap();
            chunk(&mut s, "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n").unwrap();
            chunk(&mut s, "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":15}}\n\n").unwrap();
            chunk(&mut s, "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n").unwrap();
            s.write_all(b"0\r\n\r\n").unwrap();
        });
        let decider = Fake::allowing();
        let (answer, outcome) = ask(&registry(State::Provider), &decider, &upstream(addr), &post("/v1/messages", "", "{}"));
        provider.join().unwrap();
        assert_eq!(status_of(&answer), "HTTP/1.1 200 OK");
        // 10 in + 3 cache creation + 2 cache read + 15 out (the last cumulative count).
        assert_eq!(counts(&outcome.usage, &station()), Counts { requests_hour: 1, tokens_day: 30 });
    }

    #[test]
    fn tokens_are_counted_from_a_json_answer() {
        let reply = r#"{"id":"msg_2","type":"message","usage":{"input_tokens":12,"output_tokens":30}}"#;
        let (addr, provider) = stub(json_answer(reply));
        let decider = Fake::allowing();
        let (answer, outcome) = ask(&registry(State::Provider), &decider, &upstream(addr), &post("/v1/messages", "", "{}"));
        provider.join().unwrap();
        assert_eq!(body_of(&answer), reply);
        assert!(head_of(&answer).to_ascii_lowercase().contains(&format!("content-length: {}", reply.len())), "{answer}");
        assert_eq!(counts(&outcome.usage, &station()), Counts { requests_hour: 1, tokens_day: 42 });
    }

    #[test]
    fn a_gate_is_refused_with_403_and_upstream_never_called() {
        let provider = untouched();
        let decider = Fake::refusing("provider not allowed for a gate");
        let gate = Caller::gate("WI-12", "red");
        let (answer, outcome) =
            ask(&registry_of(gate.clone(), State::Provider), &decider, &upstream(provider.local_addr().unwrap()), &post("/v1/messages", "", "{}"));
        assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden");
        assert!(head_of(&answer).contains("Connection: close"));
        assert_eq!(body_of(&answer).trim_end(), "provider not allowed for a gate");
        assert_eq!(decider.asked().len(), 1);
        assert_untouched(&provider);
        assert_eq!(counts(&outcome.usage, &gate), Counts::default());
    }

    #[test]
    fn a_caller_in_provider_and_crates_reaches_the_provider_as_the_policy_says() {
        let provider = closed_port();
        let decider = Fake::allowing();
        ask(&registry(State::ProviderAndCrates), &decider, &upstream(provider), &post("/v1/messages", "", "{}"));
        assert_eq!(decider.asked().iter().map(|r| r.state).collect::<Vec<_>>(), [State::ProviderAndCrates]);
    }

    #[test]
    fn a_caller_not_in_state_provider_is_refused_without_asking_the_policy() {
        let unregistered = Registry::new();
        let cases = [(&unregistered, "unregistered"), (&registry(State::Registries), "registries"), (&registry(State::None), "none")];
        for (registry, case) in cases {
            let provider = untouched();
            let decider = Fake::allowing();
            let (answer, outcome) = ask(registry, &decider, &upstream(provider.local_addr().unwrap()), &post("/v1/messages", "", "{}"));
            assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden", "{case}");
            assert!(decider.asked().is_empty(), "{case}");
            assert_untouched(&provider);
            assert_eq!(counts(&outcome.usage, &station()), Counts::default(), "{case}");
        }
    }

    #[test]
    fn a_client_that_hangs_up_mid_stream_frees_the_thread() {
        let (addr, provider) = stub(|mut s| {
            s.write_all(SSE_HEAD.as_bytes()).unwrap();
            chunk(&mut s, "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n")
                .unwrap();
            chunk(&mut s, "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n\n").unwrap();
            // Keeps the stream alive for a long time; stops once the proxy has let go.
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(50));
                if chunk(&mut s, "event: ping\ndata: {\"type\":\"ping\"}\n\n").is_err() {
                    return;
                }
            }
            panic!("the proxy never let go of the provider");
        });
        let decider = Fake::allowing();
        let outcome = run(&registry(State::Provider), &decider, &upstream(addr), |mut s| {
            s.write_all(&post("/v1/messages", "", "{}")).unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !String::from_utf8_lossy(&seen).contains("message_delta\",") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0);
                seen.extend_from_slice(&buf[..n]);
            }
            drop(s);
        });
        assert!(outcome.after_client < LET_GO, "the handler took {:?} after the client left", outcome.after_client);
        assert_eq!(counts(&outcome.usage, &station()), Counts { requests_hour: 1, tokens_day: 9 });
        provider.join().unwrap();
    }

    #[test]
    fn the_key_never_appears_in_an_error_or_log() {
        assert!(!format!("{:?}", SecretString::new(KEY.into())).contains(KEY));
        let decider = Fake::allowing();
        let (answer, outcome) = ask(&registry(State::Provider), &decider, &upstream(closed_port()), &post("/v1/messages", "", "{}"));
        assert_eq!(status_of(&answer), "HTTP/1.1 502 Bad Gateway");
        assert!(!body_of(&answer).trim().is_empty(), "a 502 says why");
        assert!(!outcome.log.is_empty(), "an upstream failure is logged");
        assert!(!answer.contains(KEY), "{answer}");
        for line in &outcome.log {
            assert!(!line.contains(KEY), "{line}");
        }
        assert_eq!(counts(&outcome.usage, &station()), Counts::default());
    }

    #[test]
    fn an_upstream_error_passes_through_unchanged() {
        let reply = r#"{"type":"error","error":{"type":"rate_limit_error","message":"made up"}}"#;
        let (addr, provider) = stub(move |mut s| {
            s.write_all(
                format!("HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 7\r\nContent-Length: {}\r\n\r\n{reply}", reply.len())
                    .as_bytes(),
            )
            .unwrap();
        });
        let decider = Fake::allowing();
        let (answer, outcome) = ask(&registry(State::Provider), &decider, &upstream(addr), &post("/v1/messages", "", "{}"));
        provider.join().unwrap();
        assert_eq!(status_of(&answer), "HTTP/1.1 429 Too Many Requests");
        assert!(head_of(&answer).to_ascii_lowercase().contains("retry-after: 7"), "{answer}");
        assert_eq!(body_of(&answer), reply);
        assert_eq!(counts(&outcome.usage, &station()).requests_hour, 1);
    }

    #[test]
    fn a_redirect_is_passed_back_not_followed() {
        let (addr, provider) = stub(|mut s| {
            s.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://elsewhere.example.test/\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let decider = Fake::allowing();
        let (answer, _) = ask(&registry(State::Provider), &decider, &upstream(addr), &post("/v1/messages", "", "{}"));
        provider.join().unwrap();
        assert_eq!(status_of(&answer), "HTTP/1.1 307 Temporary Redirect");
        assert!(head_of(&answer).to_ascii_lowercase().contains("location: http://elsewhere.example.test/"), "{answer}");
    }

    #[test]
    fn a_get_without_a_body_is_forwarded() {
        let (addr, provider) = stub(json_answer(r#"{"data":[]}"#));
        let decider = Fake::allowing();
        let (answer, _) = ask(
            &registry(State::Provider),
            &decider,
            &upstream(addr),
            format!("GET /v1/models?limit=5 HTTP/1.1\r\nx-api-key: {PLACEHOLDER}\r\n\r\n").as_bytes(),
        );
        let seen = provider.join().unwrap();
        assert_eq!(status_of(&answer), "HTTP/1.1 200 OK");
        assert_eq!((seen.method.as_str(), seen.target.as_str()), ("GET", "/v1/models?limit=5"));
        assert_eq!(seen.all("x-api-key"), vec![KEY]);
        assert_eq!(decider.asked()[0].path.as_deref(), Some("/v1/models"));
        assert_eq!(decider.asked()[0].method, "GET");
    }

    #[test]
    fn a_request_body_without_a_length_is_refused_with_411() {
        let chunked = b"POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n".to_vec();
        let no_length = b"POST /v1/messages HTTP/1.1\r\nContent-Type: application/json\r\n\r\n".to_vec();
        for request in [chunked, no_length] {
            let provider = untouched();
            let decider = Fake::allowing();
            let (answer, _) = ask(&registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), &request);
            assert_eq!(status_of(&answer), "HTTP/1.1 411 Length Required", "{}", String::from_utf8_lossy(&request));
            assert_untouched(&provider);
        }
    }

    #[test]
    fn a_body_over_32_mib_is_refused_with_413() {
        let provider = untouched();
        let decider = Fake::allowing();
        let request = format!("POST /v1/messages HTTP/1.1\r\nContent-Length: {}\r\n\r\n", 32 * 1024 * 1024 + 1);
        let (answer, _) = ask(&registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), request.as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 413 Content Too Large");
        assert_untouched(&provider);
    }

    #[test]
    fn a_connect_is_refused_with_405_before_anything_else() {
        let provider = untouched();
        for registry in [Registry::new(), registry(State::Provider)] {
            let decider = Fake::allowing();
            let (answer, outcome) = ask(&registry, &decider, &upstream(provider.local_addr().unwrap()), b"CONNECT registry.example.test:443 HTTP/1.1\r\n\r\n");
            assert_eq!(status_of(&answer), "HTTP/1.1 405 Method Not Allowed");
            assert!(head_of(&answer).contains("\r\nAllow: "), "{answer}");
            assert!(!head_of(&answer).contains("CONNECT"), "{answer}");
            assert!(decider.asked().is_empty());
            assert_eq!(counts(&outcome.usage, &station()), Counts::default());
        }
        assert_untouched(&provider);
    }

    #[test]
    fn a_target_that_is_not_a_path_is_refused_with_400() {
        let provider = untouched();
        let decider = Fake::allowing();
        let (answer, _) =
            ask(&registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), &post("http://elsewhere.example.test/v1/messages", "", "{}"));
        assert_eq!(status_of(&answer), "HTTP/1.1 400 Bad Request");
        assert!(decider.asked().is_empty());
        assert_untouched(&provider);
    }

    const QUICK: Duration = Duration::from_millis(300);
    const AMPLE: Duration = Duration::from_secs(20);

    #[test]
    fn a_client_that_stops_reading_frees_the_thread() {
        let (let_go_tx, let_go_rx) = mpsc::channel::<()>();
        let (addr, provider) = stub(move |mut s| {
            s.write_all(SSE_HEAD.as_bytes()).unwrap();
            chunk(&mut s, "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n").unwrap();
            // Far more than the socket buffers hold, until the proxy lets go.
            let ping = "event: ping\ndata: {\"type\":\"ping\"}\n\n".repeat(2000);
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until {
                if chunk(&mut s, &ping).is_err() {
                    let_go_tx.send(()).unwrap();
                    return;
                }
            }
        });
        let decider = Fake::allowing();
        let outcome = run_with(&Limits::new(AMPLE, QUICK, AMPLE), &registry(State::Provider), &decider, &upstream(addr), |mut s| {
            s.write_all(&post("/v1/messages", "", "{}")).unwrap();
            // Reads nothing and keeps the connection open until the proxy has let go of the provider.
            let let_go = let_go_rx.recv_timeout(Duration::from_secs(10));
            drop(s);
            let_go.expect("the proxy kept writing to a client that does not read");
        });
        provider.join().unwrap();
        assert!(outcome.after_client < LET_GO, "{:?}", outcome.after_client);
        assert_eq!(counts(&outcome.usage, &station()), Counts { requests_hour: 1, tokens_day: 5 });
    }

    #[test]
    fn a_body_that_trickles_past_its_deadline_gets_408() {
        let provider = untouched();
        let decider = Fake::allowing();
        let mut answer = Vec::new();
        let outcome = run_with(&Limits::new(QUICK, AMPLE, AMPLE), &registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), |mut s| {
            s.write_all(b"POST /v1/messages HTTP/1.1\r\nContent-Length: 100\r\n\r\n{").unwrap();
            let mut writer = s.try_clone().unwrap();
            // One byte every 100 ms: never idle for long, and never done in time.
            let trickle = std::thread::spawn(move || {
                for _ in 0..30 {
                    std::thread::sleep(Duration::from_millis(100));
                    if writer.write_all(b" ").is_err() {
                        return;
                    }
                }
            });
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = s.read(&mut buf) {
                answer.extend_from_slice(&buf[..n]);
            }
            trickle.join().unwrap();
        });
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 408 Request Timeout\r\n"), "{answer:?}");
        assert!(outcome.after_client < Duration::from_secs(2));
        assert_untouched(&provider);
        assert_eq!(counts(&outcome.usage, &station()), Counts::default());
    }

    #[test]
    fn a_provider_that_does_not_answer_in_time_gets_502() {
        let (addr, provider) = stub(|_s| std::thread::sleep(Duration::from_millis(1500)));
        let decider = Fake::allowing();
        let mut answer = String::new();
        let outcome = run_with(&Limits::new(AMPLE, AMPLE, QUICK), &registry(State::Provider), &decider, &upstream(addr), |mut s| {
            s.write_all(&post("/v1/messages", "", "{}")).unwrap();
            answer = read_all(s);
        });
        provider.join().unwrap();
        assert_eq!(status_of(&answer), "HTTP/1.1 502 Bad Gateway");
        assert_eq!(body_of(&answer).trim_end(), "the provider did not answer in time");
        assert_eq!(outcome.log.len(), 1, "{:?}", outcome.log);
        assert_eq!(counts(&outcome.usage, &station()), Counts::default());
    }

    #[test]
    fn a_body_framed_both_ways_gets_411() {
        let provider = untouched();
        let decider = Fake::allowing();
        let request = b"POST /v1/messages HTTP/1.1\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let (answer, _) = ask(&registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), request);
        assert_eq!(status_of(&answer), "HTTP/1.1 411 Length Required");
        assert_untouched(&provider);
    }

    #[test]
    fn two_different_lengths_get_400() {
        let provider = untouched();
        let decider = Fake::allowing();
        let request = b"POST /v1/messages HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n{}";
        let (answer, _) = ask(&registry(State::Provider), &decider, &upstream(provider.local_addr().unwrap()), request);
        assert_eq!(status_of(&answer), "HTTP/1.1 400 Bad Request");
        assert!(decider.asked().is_empty());
        assert_untouched(&provider);
    }

    #[test]
    fn the_production_upstream_asks_the_policy_about_its_own_host() {
        let up = Upstream::new("https://api.anthropic.com/").unwrap();
        assert_eq!(up.policy_host, PROVIDER);
        assert_eq!(up.base, "https://api.anthropic.com");
        assert!(Upstream::new("not a url").is_err());
    }

    /// The built-in roots, or the bundle `SSL_CERT_FILE` names, as Kiln's other HTTPS clients. In a process of its own: the
    /// variable is the whole process's.
    #[test]
    fn the_agent_trusts_the_bundle_ssl_cert_file_names() {
        const CHILD: &str = "KILN_TEST_OWN_PROCESS";
        let trusts_a_bundle = || matches!(agent(Duration::from_secs(1)).config().tls_config().root_certs(), ureq::tls::RootCerts::Specific(_));
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(trusts_a_bundle(), std::env::var_os("SSL_CERT_FILE").is_some());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("root.pem");
        std::fs::write(&bundle, crate::shared::tls::tests::ROOT).unwrap();
        for bundle in [None, Some(&bundle)] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["proxy::forward::tests::the_agent_trusts_the_bundle_ssl_cert_file_names", "--exact"]).env(CHILD, "1").env_remove("SSL_CERT_FILE");
            if let Some(bundle) = bundle {
                child.env("SSL_CERT_FILE", bundle);
            }
            let out = child.output().unwrap();
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && text.contains("1 passed"), "with {bundle:?}:\n{text}");
        }
    }
}
