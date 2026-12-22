//! The registry tunnel: an HTTP CONNECT endpoint that opens a byte pipe to a registry the policy allows.
//!
//! The caller is named by its connection's source address. Anything doubtful is a refusal, and a refusal never
//! reaches the network: the caller must be registered in state `Registries`, the target must be a plain host name on
//! the allowed port, and the policy must say yes.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use super::decide::{Decider, Request};
use super::registry::{Registry, State};
use super::usage::Usage;

/// The most a request header may take.
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a tunnel may go: which port, and how a host name becomes an address.
pub(crate) trait Target: Send + Sync {
    fn allowed_port(&self) -> u16;
    fn resolve(&self, host: &str, port: u16) -> io::Result<SocketAddr>;
}

/// Production: names are resolved by DNS on the proxy and only port 443 is allowed.
pub(crate) struct Dns;

impl Target for Dns {
    fn allowed_port(&self) -> u16 {
        443
    }

    fn resolve(&self, host: &str, port: u16) -> io::Result<SocketAddr> {
        (host, port).to_socket_addrs()?.next().ok_or_else(|| io::Error::other("the name has no address"))
    }
}

/// What the request line said.
struct Head {
    method: String,
    authority: String,
    /// Bytes of the header, including the blank line.
    len: usize,
}

enum HeadError {
    /// The client went away or stalled; nobody to answer.
    Gone,
    TooLarge,
    Bad,
}

fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Head, HeadError> {
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(buf) {
            Ok(httparse::Status::Complete(len)) => {
                if len > MAX_HEAD {
                    return Err(HeadError::TooLarge);
                }
                return match (req.method, req.path) {
                    (Some(method), Some(path)) => Ok(Head { method: method.to_string(), authority: path.to_string(), len }),
                    _ => Err(HeadError::Bad),
                };
            }
            Ok(httparse::Status::Partial) if buf.len() >= MAX_HEAD => return Err(HeadError::TooLarge),
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooLarge),
            Err(_) => return Err(HeadError::Bad),
        }
        match stream.read(&mut chunk) {
            Ok(0) if buf.is_empty() => return Err(HeadError::Gone),
            Ok(0) => return Err(HeadError::Bad),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(HeadError::Gone),
        }
    }
}

/// Answers a refusal: the reason as one line, then closes. Whatever the client still sends is read for a moment so
/// that closing does not reset the connection before the client has read the answer.
fn refuse(mut stream: TcpStream, code: u16, text: &str, reason: &str) {
    let reason: String = reason.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let body = format!("{reason}\n");
    let allow = if code == 405 { "Allow: CONNECT\r\n" } else { "" };
    let response = format!(
        "HTTP/1.1 {code} {text}\r\n{allow}Connection: close\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(response.as_bytes()).is_err() {
        return;
    }
    let _ = stream.shutdown(Shutdown::Write);
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut sink = [0u8; 4096];
    let mut drained = 0usize;
    while drained < 64 * 1024 {
        let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
        if stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

/// Why a `host:port` is not a target the proxy will consider.
enum Authority {
    Malformed,
    Refused(&'static str),
}

/// Splits `host:port`, normalizes the host (lowercase, one trailing dot dropped) and refuses anything but a plain name.
fn parse_authority(authority: &str) -> Result<(String, u16), Authority> {
    let (host, port) = authority.rsplit_once(':').ok_or(Authority::Malformed)?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Authority::Malformed);
    }
    let port: u16 = port.parse().map_err(|_| Authority::Malformed)?;
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() {
        return Err(Authority::Refused("the target has no host"));
    }
    if !host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-') {
        // Also catches `[::1]` and bare IPv6, which carry brackets or colons.
        return Err(Authority::Refused("the target host is not a plain name"));
    }
    if host.len() > 253 || host.split('.').any(str::is_empty) {
        return Err(Authority::Refused("the target host is not a plain name"));
    }
    // An address in any spelling: a parsed one, or a last label no name can have (all digits, as in `127.1` and
    // `2130706433`, or `0x…`, which resolvers read as a number).
    let last = host.rsplit('.').next().unwrap_or(host);
    if host.parse::<IpAddr>().is_ok() || last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x") {
        return Err(Authority::Refused("the target is an address, not a name"));
    }
    Ok((host.to_string(), port))
}

pub(crate) fn serve_connect(mut stream: TcpStream, registry: &Registry, usage: &Usage, decider: &dyn Decider, target: &dyn Target, now: &dyn Fn() -> i64) {
    let Ok(peer) = stream.peer_addr() else { return };
    if stream.set_read_timeout(Some(HEAD_TIMEOUT)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    let head = match read_head(&mut stream, &mut buf) {
        Ok(head) => head,
        Err(HeadError::Gone) => return,
        Err(HeadError::TooLarge) => return refuse(stream, 431, "Request Header Fields Too Large", "the request header is too large"),
        Err(HeadError::Bad) => return refuse(stream, 400, "Bad Request", "the request is malformed"),
    };
    // The header is read; the relay waits as long as the two ends do.
    if stream.set_read_timeout(None).is_err() {
        return;
    }
    // Method names are case-sensitive.
    if head.method != "CONNECT" {
        return refuse(stream, 405, "Method Not Allowed", "only CONNECT is served");
    }
    let (host, port) = match parse_authority(&head.authority) {
        Ok(target) => target,
        Err(Authority::Malformed) => return refuse(stream, 400, "Bad Request", "the target must be host:port"),
        Err(Authority::Refused(why)) => return refuse(stream, 403, "Forbidden", why),
    };
    if port != target.allowed_port() {
        return refuse(stream, 403, "Forbidden", &format!("port {port} is not allowed"));
    }
    let Some(reg) = registry.by_address(peer.ip()) else {
        return refuse(stream, 403, "Forbidden", "the caller is not registered");
    };
    if reg.state != State::Registries {
        return refuse(stream, 403, "Forbidden", "the caller may not reach registries now");
    }
    let snapshot = usage.snapshot(&reg.caller, &reg.container, now());
    let request = Request { state: reg.state, host: host.clone(), port, method: "CONNECT".to_string(), path: None };
    let decision = decider.decide(&reg, &request, &snapshot);
    if !decision.allow {
        return refuse(stream, 403, "Forbidden", &decision.reason);
    }
    let upstream = match target.resolve(&host, port).and_then(|addr| TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)) {
        Ok(upstream) => upstream,
        Err(_) => return refuse(stream, 502, "Bad Gateway", "the registry could not be reached"),
    };
    if stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() {
        return;
    }
    usage.add(&reg.caller, &reg.container, 1, 0, now());
    relay(stream, upstream, &buf[head.len..]);
}

/// Copies both ways until both are done. When one direction ends its peer's write half is shut down, so the other
/// end sees EOF.
fn relay(client: TcpStream, mut upstream: TcpStream, early: &[u8]) {
    let (Ok(mut client_in), Ok(mut upstream_out)) = (client.try_clone(), upstream.try_clone()) else { return };
    let mut client_out = client;
    // What the client sent behind its header belongs to the registry.
    if !early.is_empty() && upstream.write_all(early).is_err() {
        return;
    }
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = io::copy(&mut client_in, &mut upstream);
            let _ = upstream.shutdown(Shutdown::Write);
        });
        let _ = io::copy(&mut upstream_out, &mut client_out);
        let _ = client_out.shutdown(Shutdown::Write);
    });
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use kiln_core::sandbox::Caller;

    use super::super::decide::{Decision, Request};
    use super::super::registry::{Registration, State};
    use super::super::usage::{Counts, UsageInput};
    use super::*;

    const NOW: i64 = 1_797_849_000;
    const HOST: &str = "registry.example.test";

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

    /// Port 443 like production, but every host is at `addr`.
    struct Fixed(SocketAddr);

    impl Target for Fixed {
        fn allowed_port(&self) -> u16 {
            443
        }
        fn resolve(&self, host: &str, _port: u16) -> io::Result<SocketAddr> {
            assert_eq!(host, HOST, "the policy and the resolver see the normalized host");
            Ok(self.0)
        }
    }

    fn registry(state: State) -> Registry {
        let registry = Registry::new();
        registry.put(Registration {
            container: "kiln-gate-x".into(),
            addresses: vec!["127.0.0.1".parse().unwrap()],
            caller: Caller::gate("WI-12", "red"),
            state,
        });
        registry
    }

    fn requests(usage: &Usage) -> u64 {
        usage.snapshot(&Caller::gate("WI-12", "red"), "kiln-gate-x", NOW).container.requests_hour
    }

    fn echo_listener() -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut w = s.try_clone().unwrap();
            io::copy(&mut s, &mut w).unwrap();
        });
        (addr, handle)
    }

    /// Runs `serve_connect` on one accepted connection while `client` talks to it; returns the usage for inspection.
    fn run(registry: &Registry, decider: &Fake, target: &dyn Target, client: impl FnOnce(TcpStream)) -> Usage {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage::open(&dir.path().join("usage.json"), NOW).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let usage = &usage;
            let server = scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                serve_connect(stream, registry, usage, decider, target, &|| NOW);
            });
            let stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(20))).unwrap();
            client(stream);
            server.join().unwrap();
        });
        // The tempdir may go; the counts live in memory.
        usage
    }

    fn read_all(mut s: TcpStream) -> String {
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn status_of(response: &str) -> &str {
        response.split("\r\n").next().unwrap()
    }

    fn body_of(response: &str) -> &str {
        response.split_once("\r\n\r\n").unwrap().1
    }

    /// Sends `head` and returns what the proxy answers until it closes.
    fn ask(registry: &Registry, decider: &Fake, target: &dyn Target, head: &[u8]) -> (String, Usage) {
        let mut answer = String::new();
        let usage = run(registry, decider, target, |mut s| {
            s.write_all(head).unwrap();
            answer = read_all(s);
        });
        (answer, usage)
    }

    fn unreachable_target() -> Fixed {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        Fixed(l.local_addr().unwrap())
    }

    #[test]
    fn an_allowed_registry_is_tunnelled_byte_for_byte() {
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        let sent: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut received = Vec::new();
        let usage = run(&registry(State::Registries), &decider, &Fixed(echo), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n").as_bytes()).unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            assert_eq!(String::from_utf8(head).unwrap(), "HTTP/1.1 200 Connection established\r\n\r\n");
            let mut writer = s.try_clone().unwrap();
            let data = sent.clone();
            let w = std::thread::spawn(move || {
                writer.write_all(&data).unwrap();
                writer.shutdown(std::net::Shutdown::Write).unwrap();
            });
            s.read_to_end(&mut received).unwrap();
            w.join().unwrap();
        });
        echo_thread.join().unwrap();
        assert_eq!(received, sent);
        assert_eq!(decider.asked(), vec![Request { state: State::Registries, host: HOST.into(), port: 443, method: "CONNECT".into(), path: None }]);
        assert_eq!(requests(&usage), 1);
        assert_eq!(usage.snapshot(&Caller::gate("WI-12", "red"), "kiln-gate-x", NOW).container, Counts { requests_hour: 1, tokens_day: 0 });
    }

    #[test]
    fn bytes_sent_right_behind_the_header_reach_the_registry() {
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        let mut received = Vec::new();
        run(&registry(State::Registries), &decider, &Fixed(echo), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\nhello").as_bytes()).unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            s.read_to_end(&mut received).unwrap();
        });
        echo_thread.join().unwrap();
        assert!(received.ends_with(b"\r\n\r\nhello"), "{:?}", String::from_utf8_lossy(&received));
    }

    #[test]
    fn the_host_is_lowercased_and_loses_one_trailing_dot_before_anything_else() {
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        run(&registry(State::Registries), &decider, &Fixed(echo), |mut s| {
            s.write_all(b"CONNECT Registry.Example.TEST.:443 HTTP/1.1\r\n\r\n").unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            read_all(s);
        });
        echo_thread.join().unwrap();
        assert_eq!(decider.asked().len(), 1);
        assert_eq!(decider.asked()[0].host, HOST);
    }

    #[test]
    fn an_unregistered_caller_gets_403_without_asking_the_policy() {
        let decider = Fake::allowing();
        let (answer, usage) = ask(&Registry::new(), &decider, &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden");
        assert!(decider.asked().is_empty());
        assert_eq!(requests(&usage), 0);
    }

    #[test]
    fn a_caller_in_state_provider_gets_403() {
        for state in [State::Provider, State::None] {
            let decider = Fake::allowing();
            let (answer, usage) = ask(&registry(state), &decider, &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden", "{state:?}");
            assert!(decider.asked().is_empty());
            assert_eq!(requests(&usage), 0);
        }
    }

    #[test]
    fn a_refusal_carries_the_policy_reason() {
        let decider = Fake::refusing("host not on the registry list");
        let (answer, usage) = ask(&registry(State::Registries), &decider, &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden");
        assert!(answer.contains("Connection: close\r\n"), "{answer}");
        assert_eq!(body_of(&answer).trim_end(), "host not on the registry list");
        assert_eq!(decider.asked().len(), 1);
        assert_eq!(requests(&usage), 0);
    }

    #[test]
    fn a_reason_with_line_breaks_stays_one_line() {
        let decider = Fake::refusing("one\r\ntwo");
        let (answer, _) = ask(&registry(State::Registries), &decider, &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(body_of(&answer).trim_end(), "one two");
    }

    #[test]
    fn an_ip_literal_target_is_refused() {
        for authority in ["127.0.0.1:443", "10.0.0.1:443", "[::1]:443", "[::ffff:10.0.0.1]:443", "1.2.3.4.:443", "0x7f.1:443", "2130706433:443", "127.1:443"] {
            let decider = Fake::allowing();
            let (answer, usage) =
                ask(&registry(State::Registries), &decider, &unreachable_target(), format!("CONNECT {authority} HTTP/1.1\r\n\r\n").as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden", "{authority}");
            assert!(decider.asked().is_empty(), "{authority}");
            assert_eq!(requests(&usage), 0);
        }
    }

    #[test]
    fn a_host_with_odd_characters_or_labels_is_refused() {
        for authority in
            ["reg_istry.test:443", "registry..test:443", ".registry.test:443", "regis%74ry.test:443", "registry.test.:443x", ":443", "registry.test..:443"]
        {
            let decider = Fake::allowing();
            let (answer, _) = ask(&registry(State::Registries), &decider, &unreachable_target(), format!("CONNECT {authority} HTTP/1.1\r\n\r\n").as_bytes());
            assert!(status_of(&answer).starts_with("HTTP/1.1 403") || status_of(&answer).starts_with("HTTP/1.1 400"), "{authority}: {answer}");
            assert!(decider.asked().is_empty(), "{authority}");
        }
    }

    #[test]
    fn only_the_allowed_port_is_tunnelled() {
        // The production target: DNS and port 443 only. Nothing here reaches the network.
        for port in [80, 8443, 22, 65535] {
            let decider = Fake::allowing();
            let (answer, usage) = ask(&registry(State::Registries), &decider, &Dns, format!("CONNECT {HOST}:{port} HTTP/1.1\r\n\r\n").as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden", "{port}");
            assert!(decider.asked().is_empty(), "{port}");
            assert_eq!(requests(&usage), 0);
        }
        assert_eq!(Dns.allowed_port(), 443);
    }

    #[test]
    fn production_refuses_ip_literals_too() {
        let decider = Fake::allowing();
        let (answer, _) = ask(&registry(State::Registries), &decider, &Dns, b"CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n");
        assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden");
        assert!(decider.asked().is_empty());
    }

    #[test]
    fn a_request_that_is_not_connect_is_refused_with_405() {
        for head in
            ["GET / HTTP/1.1\r\nHost: x\r\n\r\n", "GET http://registry.example.test/ HTTP/1.1\r\n\r\n", "connect registry.example.test:443 HTTP/1.1\r\n\r\n"]
        {
            let decider = Fake::allowing();
            let (answer, usage) = ask(&registry(State::Registries), &decider, &unreachable_target(), head.as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 405 Method Not Allowed", "{head}");
            assert!(answer.contains("Allow: CONNECT\r\n"));
            assert!(decider.asked().is_empty());
            assert_eq!(requests(&usage), 0);
        }
    }

    #[test]
    fn a_malformed_request_gets_400() {
        for head in
            ["CONNECT\r\n\r\n", "CONNECT registry.example.test HTTP/1.1\r\n\r\n", "CONNECT registry.example.test:abc HTTP/1.1\r\n\r\n", "\x01\x02\r\n\r\n"]
        {
            let decider = Fake::allowing();
            let (answer, _) = ask(&registry(State::Registries), &decider, &unreachable_target(), head.as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 400 Bad Request", "{head:?}");
            assert!(decider.asked().is_empty());
        }
    }

    #[test]
    fn a_header_over_16_kib_gets_431() {
        let decider = Fake::allowing();
        let mut head = format!("CONNECT {HOST}:443 HTTP/1.1\r\nX-Fill: ").into_bytes();
        head.extend(std::iter::repeat_n(b'a', 20 * 1024));
        head.extend_from_slice(b"\r\n\r\n");
        let (answer, usage) = ask(&registry(State::Registries), &decider, &unreachable_target(), &head);
        assert_eq!(status_of(&answer), "HTTP/1.1 431 Request Header Fields Too Large");
        assert!(decider.asked().is_empty());
        assert_eq!(requests(&usage), 0);
    }

    #[test]
    fn an_unreachable_registry_gets_502_and_is_not_counted() {
        let decider = Fake::allowing();
        let (answer, usage) = ask(&registry(State::Registries), &decider, &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 502 Bad Gateway");
        assert_eq!(requests(&usage), 0);
    }
}
