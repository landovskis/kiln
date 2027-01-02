//! The registry tunnel: an HTTP CONNECT endpoint that opens a byte pipe to a registry the policy allows.
//!
//! The caller is named by its connection's source address. Anything doubtful is a refusal, and a refusal never
//! reaches the network: the caller must be registered in state `Registries` or `ProviderAndCrates`, the target must be
//! a plain host name on the allowed port, and the policy must say yes. A tunnel ends as soon as either end is done, after ten minutes without a
//! byte either way, or when its caller is no longer registered in the state it was opened in: looked at before any byte is passed
//! on, and every few seconds while there is none.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::decide::{Decider, Request};
use super::http::{HeadError, read_head, refuse, refuse_with, remaining};
use super::registry::{Registry, State};
use super::usage::Usage;

const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A tunnel with no bytes either way for this long is closed.
const IDLE: Duration = Duration::from_secs(10 * 60);

/// Where a tunnel may go: which port, and how a host name becomes an address.
pub(crate) trait Target: Send + Sync {
    fn allowed_port(&self) -> u16;
    /// Every address the name has, in the resolver's order.
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

/// Production: names are resolved by DNS on the proxy and only port 443 is allowed.
pub(crate) struct Dns;

impl Target for Dns {
    fn allowed_port(&self) -> u16 {
        443
    }

    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok((host, port).to_socket_addrs()?.collect())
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
    // A single label (`localhost`, `kiln-postgres`) names something on the proxy's own networks, never a registry.
    if !host.contains('.') {
        return Err(Authority::Refused("the target host is not a full name"));
    }
    // An address in any spelling: a parsed one, or a last label no name can have (all digits, as in `127.1` and
    // `2130706433`, or `0x…`, which resolvers read as a number).
    let last = host.rsplit('.').next().unwrap_or(host);
    if host.parse::<IpAddr>().is_ok() || last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x") {
        return Err(Authority::Refused("the target is an address, not a name"));
    }
    Ok((host.to_string(), port))
}

pub(crate) fn serve_connect(stream: TcpStream, registry: &Registry, usage: &Usage, decider: &dyn Decider, target: &dyn Target, now: &dyn Fn() -> i64) {
    serve(stream, registry, usage, decider, target, now, IDLE)
}

fn serve(mut stream: TcpStream, registry: &Registry, usage: &Usage, decider: &dyn Decider, target: &dyn Target, now: &dyn Fn() -> i64, idle: Duration) {
    let Ok(peer) = stream.peer_addr() else { return };
    let mut buf = Vec::new();
    let head = match read_head(&mut stream, &mut buf, Instant::now() + HEAD_TIMEOUT) {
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
        return refuse_with(stream, 405, "Method Not Allowed", "only CONNECT is served", "Allow: CONNECT\r\n");
    }
    let (host, port) = match parse_authority(&head.target) {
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
    // The policy says which hosts each of the two states reaches.
    if !matches!(reg.state, State::Registries | State::ProviderAndCrates) {
        return refuse(stream, 403, "Forbidden", "the caller may not reach registries now");
    }
    let snapshot = usage.snapshot(&reg.caller, &reg.container, now());
    let request = Request { state: reg.state, host: host.clone(), port, method: "CONNECT".to_string(), path: None };
    let decision = decider.decide(&reg, &request, &snapshot);
    if !decision.allow {
        return refuse(stream, 403, "Forbidden", &decision.reason);
    }
    if !reg.allows_host(&host) {
        return refuse(stream, 403, "Forbidden", "host excluded by product registry list");
    }
    let upstream = match target.resolve(&host, port).and_then(|addrs| connect_any(&addrs, Instant::now() + CONNECT_TIMEOUT)) {
        Ok(upstream) => upstream,
        Err(_) => return refuse(stream, 502, "Bad Gateway", "the registry could not be reached"),
    };
    if stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() {
        return;
    }
    usage.add(&reg.caller, &reg.container, 1, 0, now());
    relay(stream, upstream, &buf[head.len..], idle, &|| registry.tunnel_allowed(peer.ip(), &reg, &host));
}

/// Connects to the first of `addrs` that answers, trying each in turn until `deadline`.
fn connect_any(addrs: &[SocketAddr], deadline: Instant) -> io::Result<TcpStream> {
    let mut last = io::Error::other("the name has no address");
    for addr in addrs {
        let Some(left) = remaining(deadline) else { return Err(io::Error::new(io::ErrorKind::TimedOut, "no address answered in time")) };
        match TcpStream::connect_timeout(addr, left) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Copies both ways. When either direction ends (end of stream, an error, or `idle` without a byte either way), both
/// sockets are shut down so the other direction ends too: a half-closed tunnel is not kept open. So it is when `allowed`, the
/// caller's right to the tunnel, no longer holds.
fn relay(client: TcpStream, mut upstream: TcpStream, early: &[u8], idle: Duration, allowed: &(dyn Fn() -> bool + Sync)) {
    let (Ok(mut client_in), Ok(mut upstream_in)) = (client.try_clone(), upstream.try_clone()) else { return };
    let mut client_out = client;
    // What the client sent behind its header belongs to the registry.
    if !early.is_empty() && (!allowed() || upstream.write_all(early).is_err()) {
        return;
    }
    // A read wakes this often to see whether the tunnel has gone idle or lost its right; a write blocked for `idle` has made no progress.
    let tick = (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(5));
    for s in [&client_out, &upstream] {
        if s.set_read_timeout(Some(tick)).is_err() || s.set_write_timeout(Some(idle)).is_err() {
            return;
        }
    }
    let activity = Activity::new();
    let close_both = |a: &TcpStream, b: &TcpStream| {
        let _ = a.shutdown(Shutdown::Both);
        let _ = b.shutdown(Shutdown::Both);
    };
    std::thread::scope(|scope| {
        let activity = &activity;
        scope.spawn(move || {
            pump(&mut client_in, &mut upstream, activity, idle, allowed);
            close_both(&client_in, &upstream);
        });
        pump(&mut upstream_in, &mut client_out, activity, idle, allowed);
        close_both(&upstream_in, &client_out);
    });
}

/// When either direction of a tunnel last moved a byte.
struct Activity {
    start: Instant,
    /// Milliseconds since `start`.
    last: AtomicU64,
}

impl Activity {
    fn new() -> Activity {
        Activity { start: Instant::now(), last: AtomicU64::new(0) }
    }

    fn touch(&self) {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.fetch_max(now, Ordering::Relaxed);
    }

    fn quiet_for(&self) -> Duration {
        self.start.elapsed().saturating_sub(Duration::from_millis(self.last.load(Ordering::Relaxed)))
    }
}

/// Copies `from` to `to` until `from` ends, either fails, the tunnel has been quiet for `idle`, or `allowed` does not hold.
fn pump(from: &mut TcpStream, to: &mut TcpStream, activity: &Activity, idle: Duration, allowed: &(dyn Fn() -> bool + Sync)) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                activity.touch();
                if !allowed() || to.write_all(&buf[..n]).is_err() {
                    return;
                }
                activity.touch();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if activity.quiet_for() >= idle || !allowed() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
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
    const ESTABLISHED: &str = "HTTP/1.1 200 Connection established\r\n\r\n";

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
        fn resolve(&self, host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
            assert_eq!(host, HOST, "the policy and the resolver see the normalized host");
            Ok(vec![self.0])
        }
    }

    fn registry(state: State) -> Registry {
        let registry = Registry::new();
        registry.put(Registration {
            registries: vec![HOST.to_string()],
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
            // The proxy closes both ways once the client is done; whatever is still in flight may fail.
            let _ = io::copy(&mut s, &mut w);
        });
        (addr, handle)
    }

    /// Runs `serve_connect` on one accepted connection while `client` talks to it; returns the usage for inspection.
    fn run(registry: &Registry, decider: &Fake, target: &dyn Target, client: impl FnOnce(TcpStream)) -> Usage {
        run_idle(registry, decider, target, IDLE, client)
    }

    /// As [`run`], closing a tunnel idle for `idle`.
    fn run_idle(registry: &Registry, decider: &Fake, target: &dyn Target, idle: Duration, client: impl FnOnce(TcpStream)) -> Usage {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage::open(&dir.path().join("usage.json"), NOW).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let usage = &usage;
            let server = scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                serve(stream, registry, usage, decider, target, &|| NOW, idle);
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
            let w = std::thread::spawn(move || writer.write_all(&data).unwrap());
            received = vec![0u8; sent.len()];
            s.read_exact(&mut received).unwrap();
            w.join().unwrap();
        });
        echo_thread.join().unwrap();
        assert_eq!(received, sent);
        assert_eq!(decider.asked(), vec![Request { state: State::Registries, host: HOST.into(), port: 443, method: "CONNECT".into(), path: None }]);
        assert_eq!(requests(&usage), 1);
        assert_eq!(usage.snapshot(&Caller::gate("WI-12", "red"), "kiln-gate-x", NOW).container, Counts { requests_hour: 1, tokens_day: 0 });
    }

    #[test]
    fn a_caller_in_provider_and_crates_is_tunnelled_as_the_policy_says() {
        // The policy refuses, so nothing is relayed: what matters is that it was asked.
        let decider = Fake::refusing("host not in registries");
        run(&registry(State::ProviderAndCrates), &decider, &Fixed("127.0.0.1:1".parse().unwrap()), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
            read_all(s);
        });
        assert_eq!(decider.asked().iter().map(|r| r.state).collect::<Vec<_>>(), [State::ProviderAndCrates]);
    }

    #[test]
    fn a_tunnel_in_provider_and_crates_carries_bytes() {
        let (echo, echo_thread) = echo_listener();
        let mut received = Vec::new();
        run(&registry(State::ProviderAndCrates), &Fake::allowing(), &Fixed(echo), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\nhello").as_bytes()).unwrap();
            received = vec![0u8; ESTABLISHED.len() + 5];
            s.read_exact(&mut received).unwrap();
        });
        echo_thread.join().unwrap();
        assert_eq!(String::from_utf8_lossy(&received), format!("{ESTABLISHED}hello"));
    }

    #[test]
    fn bytes_sent_right_behind_the_header_reach_the_registry() {
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        let mut received = Vec::new();
        run(&registry(State::Registries), &decider, &Fixed(echo), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\nhello").as_bytes()).unwrap();
            received = vec![0u8; ESTABLISHED.len() + 5];
            s.read_exact(&mut received).unwrap();
        });
        echo_thread.join().unwrap();
        assert_eq!(String::from_utf8_lossy(&received), format!("{ESTABLISHED}hello"));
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
    fn a_policy_allowed_host_absent_from_the_product_list_is_refused() {
        let registry = registry(State::Registries);
        assert!(registry.set_state("kiln-gate-x", State::Registries, &["other.example.test".into()]));
        let (answer, usage) = ask(&registry, &Fake::allowing(), &unreachable_target(), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden");
        assert!(answer.contains("host excluded by product registry list"));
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

    /// Tries each address in turn, as DNS would give them.
    struct Several(Vec<SocketAddr>);

    impl Target for Several {
        fn allowed_port(&self) -> u16 {
            443
        }
        fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
            Ok(self.0.clone())
        }
    }

    /// Reads the proxy's answer to a CONNECT, byte by byte so nothing behind it is taken.
    fn read_established(s: &mut TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            if s.read(&mut b).unwrap() == 0 {
                break;
            }
            head.push(b[0]);
        }
        String::from_utf8(head).unwrap()
    }

    #[test]
    fn a_single_label_host_is_refused() {
        for authority in ["kiln-postgres:443", "localhost:443", "localhost.:443", "registry:443"] {
            let decider = Fake::allowing();
            let (answer, usage) = ask(&registry(State::Registries), &decider, &Dns, format!("CONNECT {authority} HTTP/1.1\r\n\r\n").as_bytes());
            assert_eq!(status_of(&answer), "HTTP/1.1 403 Forbidden", "{authority}");
            assert!(decider.asked().is_empty(), "{authority}");
            assert_eq!(requests(&usage), 0);
        }
    }

    #[test]
    fn every_resolved_address_is_tried_in_turn() {
        let dead = unreachable_target().0;
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        let mut answer = String::new();
        run(&registry(State::Registries), &decider, &Several(vec![dead, dead, echo]), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\nping").as_bytes()).unwrap();
            answer = read_established(&mut s);
            let mut back = [0u8; 4];
            s.read_exact(&mut back).unwrap();
            assert_eq!(&back, b"ping");
        });
        echo_thread.join().unwrap();
        assert_eq!(answer, ESTABLISHED);
    }

    #[test]
    fn no_address_at_all_gets_502() {
        let decider = Fake::allowing();
        let (answer, usage) = ask(&registry(State::Registries), &decider, &Several(vec![]), format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes());
        assert_eq!(status_of(&answer), "HTTP/1.1 502 Bad Gateway");
        assert_eq!(requests(&usage), 0);
    }

    /// A registry that accepts, then holds its end open (reading, never answering) until told to let go.
    fn holding_registry() -> (SocketAddr, std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // Reading to the end does not close this end: only letting go does.
            let _ = io::copy(&mut s, &mut io::sink());
            let _ = rx.recv_timeout(Duration::from_secs(30));
            drop(s);
        });
        (addr, tx, handle)
    }

    #[test]
    fn a_client_that_closes_frees_the_handler_while_the_registry_stays_open() {
        let (addr, let_go, registry_thread) = holding_registry();
        let decider = Fake::allowing();
        let started = Instant::now();
        run(&registry(State::Registries), &decider, &Fixed(addr), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
            assert_eq!(read_established(&mut s), ESTABLISHED);
            drop(s);
        });
        let took = started.elapsed();
        let _ = let_go.send(());
        registry_thread.join().unwrap();
        assert!(took < Duration::from_secs(5), "the handler took {took:?} after the client left");
    }

    #[test]
    fn a_tunnel_idle_in_both_directions_is_closed() {
        let (addr, let_go, registry_thread) = holding_registry();
        let decider = Fake::allowing();
        let started = Instant::now();
        let mut rest = Vec::new();
        run_idle(&registry(State::Registries), &decider, &Fixed(addr), Duration::from_millis(300), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
            assert_eq!(read_established(&mut s), ESTABLISHED);
            // Neither end sends anything; the proxy must close the tunnel on its own.
            let _ = s.read_to_end(&mut rest);
        });
        let took = started.elapsed();
        let _ = let_go.send(());
        registry_thread.join().unwrap();
        assert!(rest.is_empty());
        assert!(took < Duration::from_secs(5), "an idle tunnel stayed open {took:?}");
    }

    /// A registry that sends back what it gets, and afterwards says all that it got.
    fn recording_echo() -> (SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let (mut got, mut buf) = (Vec::new(), [0u8; 1024]);
            while let Ok(n @ 1..) = s.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
                let _ = s.write_all(&buf[..n]);
            }
            got
        });
        (addr, handle)
    }

    type Withdraw = fn(&Registry);

    /// What takes the caller of `registry(Registries)` its way to the registries, each with its name.
    fn withdrawals() -> [(&'static str, Withdraw); 5] {
        [
            ("put in None", |r| assert!(r.set_state("kiln-gate-x", State::None, &[]))),
            ("put in Provider", |r| assert!(r.set_state("kiln-gate-x", State::Provider, &[]))),
            ("host removed from product registry list", |r| assert!(r.set_state("kiln-gate-x", State::Registries, &["other.example.test".into()]))),
            ("unregistered", |r| r.remove("kiln-gate-x")),
            ("its address given to another", |r| {
                let addresses = vec!["127.0.0.1".parse().unwrap()];
                r.put(Registration {
                    registries: vec![],
                    container: "kiln-gate-y".into(),
                    addresses,
                    caller: Caller::gate("WI-13", "red"),
                    state: State::Registries,
                });
            }),
        ]
    }

    #[test]
    fn nothing_more_goes_through_an_open_tunnel_once_its_caller_may_not_reach_registries() {
        for (what, withdraw) in withdrawals() {
            let (echo, echo_thread) = recording_echo();
            let registry = registry(State::Registries);
            let mut rest = Vec::new();
            run(&registry, &Fake::allowing(), &Fixed(echo), |mut s| {
                s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
                assert_eq!(read_established(&mut s), ESTABLISHED);
                s.write_all(b"before").unwrap();
                let mut back = [0u8; 6];
                s.read_exact(&mut back).unwrap();
                withdraw(&registry);
                s.write_all(b"after").unwrap();
                let _ = s.shutdown(Shutdown::Write);
                let _ = s.read_to_end(&mut rest);
            });
            assert_eq!(echo_thread.join().unwrap(), b"before", "{what}");
            assert!(rest.is_empty(), "{what}");
        }
    }

    #[test]
    fn a_quiet_tunnel_is_closed_soon_after_its_caller_may_not_reach_registries() {
        // Looked at every 3 s (a quarter of the idle limit), long before the limit itself.
        let idle = Duration::from_secs(12);
        std::thread::scope(|scope| {
            for (what, withdraw) in withdrawals() {
                scope.spawn(move || {
                    let (addr, let_go, registry_thread) = holding_registry();
                    let registry = registry(State::Registries);
                    let mut took = Duration::MAX;
                    run_idle(&registry, &Fake::allowing(), &Fixed(addr), idle, |mut s| {
                        s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
                        assert_eq!(read_established(&mut s), ESTABLISHED);
                        let started = Instant::now();
                        withdraw(&registry);
                        let _ = s.read_to_end(&mut Vec::new());
                        took = started.elapsed();
                    });
                    let _ = let_go.send(());
                    registry_thread.join().unwrap();
                    assert!(took < Duration::from_secs(10), "{what}: still open after {took:?}");
                });
            }
        });
    }

    #[test]
    fn a_busy_tunnel_is_not_closed_as_idle() {
        let (echo, echo_thread) = echo_listener();
        let decider = Fake::allowing();
        run_idle(&registry(State::Registries), &decider, &Fixed(echo), Duration::from_millis(300), |mut s| {
            s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
            assert_eq!(read_established(&mut s), ESTABLISHED);
            // Longer than the idle limit in all, but never quiet that long.
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(100));
                s.write_all(b"x").unwrap();
                let mut b = [0u8; 1];
                s.read_exact(&mut b).unwrap();
            }
        });
        echo_thread.join().unwrap();
    }
}
