//! The admin API, through which the Kiln daemon registers containers and sets their network state.
//!
//! JSON over HTTP/1.1, one request per connection. Only a peer inside `--admin-from` is served (anyone else gets 403
//! before a byte is read), and every route but `GET /health` needs `Authorization: Bearer <token>` (else 401).
//!
//! - `PUT /containers/{name}`, body a [`Registration`] naming the same container: registers it (204).
//! - `PUT /containers/{name}/state`, body `{"state": "Registries" | "Provider" | "ProviderAndCrates" | "None"}`: 204, or 404 when unknown.
//! - `DELETE /containers/{name}`: forgets it (204, known or not).
//! - `GET /containers`: every registration, as a JSON list.
//! - `GET /work-items/{id}/usage`: `{"tokens": N}`, what the work item has spent over its whole life (0 when unknown).
//! - `GET /health`: `{"version": "<commit>"}`, no token needed.
//!
//! Why `--admin-from` is the egress network's subnet: the admin port is published on the host's loopback only, and Docker
//! hands a connection from the host to the container from the egress network's gateway address. Sandboxes sit on the
//! work items' networks, so their addresses are outside that subnet and they are refused even with the token.

use std::fmt;
use std::net::{IpAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::PROXY_VERSION;
use super::http::{BodyError, Head, HeadError, answer, body_length, read_body, read_head, refuse, refuse_with};
use super::registry::{Registration, Registry, State};
use super::usage::Usage;
use crate::shared::source::SecretString;

const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY: u64 = 64 * 1024;

/// An address range, `address/prefix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(text: &str) -> Result<Cidr, String> {
        let bad = || format!("{text} is not an address range such as 172.30.0.0/16");
        let (addr, prefix) = text.split_once('/').ok_or_else(bad)?;
        let net: IpAddr = addr.parse().map_err(|_| bad())?;
        let prefix: u8 = prefix.parse().map_err(|_| bad())?;
        let bits = if net.is_ipv4() { 32 } else { 128 };
        if prefix > bits {
            return Err(bad());
        }
        let cidr = Cidr { net, prefix };
        if cidr.masked(net) != net {
            return Err(format!("{text} has bits set past its prefix"));
        }
        // A peer's address is compared in its canonical form, so an IPv4-mapped range becomes its IPv4 range.
        let cidr = match net {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) if prefix >= 96 => Cidr { net: IpAddr::V4(v4), prefix: prefix - 96 },
                Some(_) => return Err(format!("{text} reaches past the IPv4-mapped addresses")),
                None => cidr,
            },
            IpAddr::V4(_) => cidr,
        };
        if cidr.prefix == 0 {
            return Err(format!("{text} is every address, which would serve the admin API to anyone"));
        }
        Ok(cidr)
    }

    /// Whether `ip` is in the range; an IPv4-mapped IPv6 address counts as its IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_ipv4() == self.net.is_ipv4() && self.masked(ip) == self.net
    }

    /// `ip` with the bits past the prefix cleared; `ip` must be of the range's family.
    fn masked(&self, ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V4(v4) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                IpAddr::V4((u32::from(v4) & mask).into())
            }
            IpAddr::V6(v6) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                IpAddr::V6((u128::from(v6) & mask).into())
            }
        }
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.net, self.prefix)
    }
}

/// A container name as Docker allows it: a letter or digit, then letters, digits, `_`, `.` and `-`; at most 128.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128 && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric()) && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Whether `given` equals `expected`, taking a time that depends on the two lengths only, never on where they differ.
fn same_secret(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = given.len() ^ expected.len();
    for (i, e) in expected.iter().enumerate() {
        diff |= usize::from(given.get(i).copied().unwrap_or(0) ^ e);
    }
    std::hint::black_box(diff) == 0
}

/// Whether the request carries exactly one `Authorization: Bearer <token>` with the right token.
fn authorized(head: &Head, token: &SecretString) -> bool {
    let mut values = head.values("authorization");
    let (Some(value), None) = (values.next(), values.next()) else { return false };
    match value.split_at_checked(7) {
        Some((scheme, given)) if scheme.eq_ignore_ascii_case(b"Bearer ") => same_secret(given, token.expose().as_bytes()),
        _ => false,
    }
}

enum Route<'a> {
    Health,
    Containers,
    Container(&'a str),
    State(&'a str),
    WorkItemUsage(&'a str),
}

/// The route a request target names, or `None` for any other.
fn route(target: &str) -> Option<Route<'_>> {
    match target {
        "/health" => return Some(Route::Health),
        "/containers" => return Some(Route::Containers),
        _ => {}
    }
    if let Some(id) = target.strip_prefix("/work-items/").and_then(|rest| rest.strip_suffix("/usage")) {
        return Some(Route::WorkItemUsage(id));
    }
    let rest = target.strip_prefix("/containers/")?;
    match rest.split_once('/') {
        None => Some(Route::Container(rest)),
        Some((name, "state")) => Some(Route::State(name)),
        Some(_) => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateBody {
    #[serde(default)]
    registries: Vec<String>,
    state: State,
}

pub(crate) fn serve_admin(mut stream: TcpStream, registry: &Registry, usage: &Usage, token: &SecretString, from: &Cidr) {
    let Ok(peer) = stream.peer_addr() else { return };
    if !from.contains(peer.ip()) {
        return refuse(stream, 403, "Forbidden", "the admin API is not served to this address");
    }
    let mut buf = Vec::new();
    let head = match read_head(&mut stream, &mut buf, Instant::now() + HEAD_TIMEOUT) {
        Ok(head) => head,
        Err(HeadError::Gone) => return,
        Err(HeadError::TooLarge) => return refuse(stream, 431, "Request Header Fields Too Large", "the request header is too large"),
        Err(HeadError::Bad) => return refuse(stream, 400, "Bad Request", "the request is malformed"),
    };
    let Some(route) = route(&head.target) else {
        if !authorized(&head, token) {
            return unauthorized(stream);
        }
        return refuse(stream, 404, "Not Found", "no such route");
    };
    if let Route::Health = route {
        return match head.method.as_str() {
            "GET" => json(stream, 200, "OK", &serde_json::json!({ "version": PROXY_VERSION })),
            _ => not_allowed(stream, "GET"),
        };
    }
    if !authorized(&head, token) {
        return unauthorized(stream);
    }
    match (route, head.method.as_str()) {
        (Route::Health, _) => unreachable!("answered above"),
        (Route::Containers, "GET") => json(stream, 200, "OK", &registry.all()),
        (Route::Containers, _) => not_allowed(stream, "GET"),
        (Route::WorkItemUsage(id), _) if !valid_name(id) => refuse(stream, 400, "Bad Request", "the work item is not a valid name"),
        (Route::WorkItemUsage(id), "GET") => json(stream, 200, "OK", &serde_json::json!({ "tokens": usage.work_item_total(id) })),
        (Route::WorkItemUsage(_), _) => not_allowed(stream, "GET"),
        (Route::Container(name) | Route::State(name), _) if !valid_name(name) => refuse(stream, 400, "Bad Request", "the container name is not a valid name"),
        (Route::Container(name), "PUT") => {
            let Some(registration) = body::<Registration>(&mut stream, &head, &buf) else { return };
            if registration.container != name {
                return refuse(stream, 400, "Bad Request", "the body names another container than the path");
            }
            eprintln!("kiln-proxy: registered {name} at {:?} in state {:?}", registration.addresses, registration.state);
            registry.put(registration);
            no_content(stream)
        }
        (Route::Container(name), "DELETE") => {
            eprintln!("kiln-proxy: forgot {name}");
            registry.remove(name);
            no_content(stream)
        }
        (Route::Container(_), _) => not_allowed(stream, "PUT, DELETE"),
        (Route::State(name), "PUT") => {
            let Some(StateBody { state, registries }) = body::<StateBody>(&mut stream, &head, &buf) else { return };
            if !registry.set_state(name, state, &registries) {
                return refuse(stream, 404, "Not Found", "no such container is registered");
            }
            eprintln!("kiln-proxy: {name} is now in state {state:?}");
            no_content(stream)
        }
        (Route::State(_), _) => not_allowed(stream, "PUT"),
    }
}

/// The request's JSON body as a `T`; `None` once the request has been answered with the reason it is not one.
fn body<T: serde::de::DeserializeOwned>(stream: &mut TcpStream, head: &Head, buf: &[u8]) -> Option<T> {
    let refused = |stream: &TcpStream, code, text, reason: &str| {
        if let Ok(stream) = stream.try_clone() {
            refuse(stream, code, text, reason);
        }
        None
    };
    let length = match body_length(head, MAX_BODY, "the request body is over 64 KiB") {
        Ok(0) => return refused(stream, 411, "Length Required", "the request needs a JSON body"),
        Ok(length) => length,
        Err((code, text, reason)) => return refused(stream, code, text, reason),
    };
    let bytes = match read_body(stream, &buf[head.len..], length, Instant::now() + BODY_TIMEOUT) {
        Ok(bytes) => bytes,
        Err(BodyError::Gone) => return None,
        Err(BodyError::Late) => return refused(stream, 408, "Request Timeout", "the request body did not arrive in time"),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Some(value),
        Err(e) => refused(stream, 400, "Bad Request", &format!("the body is not understood: {e}")),
    }
}

fn json(stream: TcpStream, code: u16, text: &str, value: &impl serde::Serialize) {
    match serde_json::to_vec(value) {
        Ok(body) => answer(stream, code, text, "", "application/json", &body),
        Err(_) => refuse(stream, 500, "Internal Server Error", "the answer could not be written"),
    }
}

fn no_content(stream: TcpStream) {
    answer(stream, 204, "No Content", "", "", b"")
}

fn unauthorized(stream: TcpStream) {
    refuse_with(stream, 401, "Unauthorized", "the admin token is missing or wrong", "WWW-Authenticate: Bearer\r\n")
}

fn not_allowed(stream: TcpStream, allow: &str) {
    refuse_with(stream, 405, "Method Not Allowed", "the method is not served on this route", &format!("Allow: {allow}\r\n"))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use kiln_core::sandbox::Caller;

    use super::super::server::testing::{self, TOKEN};
    use super::*;

    /// Runs `serve_admin` on one connection from 127.0.0.1 and returns what it answered to `request`.
    fn ask(registry: &Registry, from: &str, request: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        ask_with(registry, &Usage::open(&dir.path().join("usage.json"), 0).unwrap(), from, request)
    }

    fn ask_with(registry: &Registry, usage: &Usage, from: &str, request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let from = Cidr::parse(from).unwrap();
        let token = SecretString::new(TOKEN.to_string());
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (stream, _) = listener.accept().unwrap();
                serve_admin(stream, registry, usage, &token, &from);
            });
            let answer = testing::exchange(addr, request.as_bytes());
            server.join().unwrap();
            answer
        })
    }

    fn registration(container: &str, ip: &str, state: State) -> Registration {
        Registration { registries: vec![], container: container.into(), addresses: vec![ip.parse().unwrap()], caller: Caller::gate("WI-12", "red"), state }
    }

    fn put(path: &str, auth: Option<&str>, body: &str) -> String {
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        format!("PUT {path} HTTP/1.1\r\nHost: proxy\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    fn get(path: &str, auth: Option<&str>) -> String {
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        format!("GET {path} HTTP/1.1\r\nHost: proxy\r\n{auth}\r\n")
    }

    fn bearer() -> String {
        format!("Bearer {TOKEN}")
    }

    fn reg_json(r: &Registration) -> String {
        serde_json::to_string(r).unwrap()
    }

    #[test]
    fn registration_needs_the_token() {
        let registry = Registry::new();
        let r = registration("kiln-gate-x", "172.20.0.5", State::None);
        let wrong_length = format!("Bearer {TOKEN}x");
        let wrong_byte = format!("Bearer {}X", &TOKEN[..TOKEN.len() - 1]);
        for auth in [None, Some("Bearer"), Some("Bearer "), Some(wrong_length.as_str()), Some(wrong_byte.as_str()), Some(TOKEN), Some("Basic eDp5")] {
            let answer = ask(&registry, "127.0.0.0/8", &put("/containers/kiln-gate-x", auth, &reg_json(&r)));
            assert_eq!(testing::status_of(&answer), "HTTP/1.1 401 Unauthorized", "{auth:?}");
            assert!(answer.contains("WWW-Authenticate: Bearer\r\n"), "{answer}");
            assert!(!answer.contains(TOKEN), "{answer}");
            assert!(registry.all().is_empty(), "{auth:?}");
        }
        // Two Authorization fields, one of them right, are refused too.
        let twice = put("/containers/kiln-gate-x", Some("Bearer nope"), &reg_json(&r)).replacen("\r\n", &format!("\r\nAuthorization: Bearer {TOKEN}\r\n"), 1);
        assert_eq!(testing::status_of(&ask(&registry, "127.0.0.0/8", &twice)), "HTTP/1.1 401 Unauthorized");
        // Reading other routes needs it as well.
        assert_eq!(testing::status_of(&ask(&registry, "127.0.0.0/8", &get("/containers", None))), "HTTP/1.1 401 Unauthorized");
        assert_eq!(testing::status_of(&ask(&registry, "127.0.0.0/8", &get("/elsewhere", None))), "HTTP/1.1 401 Unauthorized");

        let answer = ask(&registry, "127.0.0.0/8", &put("/containers/kiln-gate-x", Some(&bearer()), &reg_json(&r)));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 204 No Content", "{answer}");
        assert_eq!(registry.all(), vec![r.clone()]);
        // The scheme's case does not matter.
        let lower = format!("bearer {TOKEN}");
        let answer = ask(&registry, "127.0.0.0/8", &get("/containers", Some(&lower)));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 200 OK");
        assert_eq!(serde_json::from_str::<Vec<Registration>>(testing::body_of(&answer)).unwrap(), vec![r]);
    }

    #[test]
    fn usage_needs_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let usage = Usage::open(&dir.path().join("usage.json"), 0).unwrap();
        usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-x", 1, 700, 0);
        let registry = Registry::new();
        let wrong = format!("Bearer {TOKEN}x");
        for auth in [None, Some("Bearer"), Some(wrong.as_str()), Some(TOKEN), Some("Basic eDp5")] {
            let answer = ask_with(&registry, &usage, "127.0.0.0/8", &get("/work-items/WI-12/usage", auth));
            assert_eq!(testing::status_of(&answer), "HTTP/1.1 401 Unauthorized", "{auth:?}");
            assert!(!answer.contains("700"), "{answer}");
        }
        let answer = ask_with(&registry, &usage, "127.0.0.0/8", &get("/work-items/WI-12/usage", Some(&bearer())));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 200 OK", "{answer}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(testing::body_of(&answer)).unwrap(), serde_json::json!({"tokens": 700}));
        // Only GET is served, and a name that is no name is refused.
        let answer = ask_with(&registry, &usage, "127.0.0.0/8", &put("/work-items/WI-12/usage", Some(&bearer()), "{}"));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 405 Method Not Allowed", "{answer}");
        let answer = ask_with(&registry, &usage, "127.0.0.0/8", &get("/work-items/a%2Fb/usage", Some(&bearer())));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 400 Bad Request", "{answer}");
    }

    #[test]
    fn usage_of_an_unknown_work_item_is_zero() {
        let answer = ask(&Registry::new(), "127.0.0.0/8", &get("/work-items/WI-404/usage", Some(&bearer())));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 200 OK", "{answer}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(testing::body_of(&answer)).unwrap(), serde_json::json!({"tokens": 0}));
    }

    #[test]
    fn registration_from_outside_the_admin_network_is_refused() {
        let registry = Registry::new();
        let r = registration("kiln-gate-x", "172.20.0.5", State::Registries);
        for request in [put("/containers/kiln-gate-x", Some(&bearer()), &reg_json(&r)), get("/containers", Some(&bearer())), get("/health", None)] {
            let answer = ask(&registry, "10.99.0.0/16", &request);
            assert_eq!(testing::status_of(&answer), "HTTP/1.1 403 Forbidden", "{request}");
            assert!(registry.all().is_empty());
        }
    }

    #[test]
    fn state_changes_take_effect_on_the_next_request() {
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        let ports = testing::start(shared.clone(), 8).0;
        let connect = b"CONNECT registry.example.test:443 HTTP/1.1\r\n\r\n";
        let mut r = registration("kiln-gate-x", "127.0.0.1", State::Registries);
        r.registries.push("registry.example.test".into());

        // Unregistered: refused before the policy is asked.
        assert_eq!(testing::status_of(&testing::exchange(ports.tunnel, connect)), "HTTP/1.1 403 Forbidden");
        let answer = testing::exchange(ports.admin, put("/containers/kiln-gate-x", Some(&bearer()), &reg_json(&r)).as_bytes());
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 204 No Content");
        // Registries: the policy allows, and the (unreachable) registry is tried.
        assert_eq!(testing::status_of(&testing::exchange(ports.tunnel, connect)), "HTTP/1.1 502 Bad Gateway");

        for (state, tunnel) in [("None", "HTTP/1.1 403 Forbidden"), ("Provider", "HTTP/1.1 403 Forbidden"), ("Registries", "HTTP/1.1 502 Bad Gateway")] {
            let hosts = if state == "Registries" { r.registries.as_slice() } else { &[] };
            let body = serde_json::json!({"state": state, "registries":hosts}).to_string();
            let answer = testing::exchange(ports.admin, put("/containers/kiln-gate-x/state", Some(&bearer()), &body).as_bytes());
            assert_eq!(testing::status_of(&answer), "HTTP/1.1 204 No Content", "{answer}");
            assert_eq!(testing::status_of(&testing::exchange(ports.tunnel, connect)), tunnel, "{state}");
        }

        let answer = testing::exchange(ports.admin, put("/containers/kiln-nobody/state", Some(&bearer()), r#"{"state":"None"}"#).as_bytes());
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 404 Not Found");

        let delete = format!("DELETE /containers/kiln-gate-x HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        assert_eq!(testing::status_of(&testing::exchange(ports.admin, delete.as_bytes())), "HTTP/1.1 204 No Content");
        assert_eq!(testing::status_of(&testing::exchange(ports.tunnel, connect)), "HTTP/1.1 403 Forbidden");
        assert!(shared.registry.all().is_empty());
    }

    #[test]
    fn health_reports_the_version() {
        let registry = Registry::new();
        let answer = ask(&registry, "127.0.0.0/8", &get("/health", None));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 200 OK");
        assert!(answer.contains("Content-Type: application/json\r\n"), "{answer}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(testing::body_of(&answer)).unwrap(), serde_json::json!({ "version": PROXY_VERSION }));
        assert!(!PROXY_VERSION.is_empty());
        let answer = ask(&registry, "127.0.0.0/8", &put("/health", Some(&bearer()), "{}"));
        assert_eq!(testing::status_of(&answer), "HTTP/1.1 405 Method Not Allowed");
    }

    #[test]
    fn a_bad_body_or_name_is_refused_and_changes_nothing() {
        let registry = Registry::new();
        let r = registration("kiln-gate-x", "172.20.0.5", State::None);
        let big = format!(r#"{{"pad":"{}"}}"#, "a".repeat(70 * 1024));
        for (request, status) in [
            (put("/containers/kiln-gate-y", Some(&bearer()), &reg_json(&r)), "HTTP/1.1 400 Bad Request"),
            (put("/containers/kiln-gate-x", Some(&bearer()), "not json"), "HTTP/1.1 400 Bad Request"),
            (put("/containers/kiln-gate-x", Some(&bearer()), ""), "HTTP/1.1 411 Length Required"),
            (put("/containers/kiln-gate-x", Some(&bearer()), &big), "HTTP/1.1 413 Content Too Large"),
            (put("/containers/..", Some(&bearer()), &reg_json(&r)), "HTTP/1.1 400 Bad Request"),
            (put("/containers/-x/state", Some(&bearer()), r#"{"state":"None"}"#), "HTTP/1.1 400 Bad Request"),
            (put("/containers/kiln-gate-x/state", Some(&bearer()), r#"{"state":"Everything"}"#), "HTTP/1.1 400 Bad Request"),
            (put("/containers/kiln-gate-x/other", Some(&bearer()), "{}"), "HTTP/1.1 404 Not Found"),
            (put("/containers", Some(&bearer()), "[]"), "HTTP/1.1 405 Method Not Allowed"),
            (format!("CONNECT kiln-proxy:3130 HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"), "HTTP/1.1 404 Not Found"),
        ] {
            let answer = ask(&registry, "127.0.0.0/8", &request);
            assert_eq!(testing::status_of(&answer), status, "{}", &request[..request.len().min(80)]);
            assert!(registry.all().is_empty());
        }
    }

    #[test]
    fn address_ranges_hold_what_they_say() {
        let range = Cidr::parse("172.30.0.0/16").unwrap();
        assert!(range.contains("172.30.0.1".parse().unwrap()));
        assert!(range.contains("172.30.255.254".parse().unwrap()));
        assert!(range.contains("::ffff:172.30.4.5".parse().unwrap()));
        assert!(!range.contains("172.31.0.1".parse().unwrap()));
        assert!(!range.contains("::1".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.7/32").unwrap().contains("10.0.0.7".parse().unwrap()));
        assert!(Cidr::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        for bad in ["172.30.0.0", "172.30.0.0/33", "172.30.0.1/16", "nope/8", "::/129", "172.30.0.0/x", "0.0.0.0/0", "::/0", "::ffff:0.0.0.0/95"] {
            assert!(Cidr::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(range.to_string(), "172.30.0.0/16");
    }

    #[test]
    fn a_range_written_as_mapped_ipv6_is_its_ipv4_range() {
        let mapped = Cidr::parse("::ffff:172.30.0.0/112").unwrap();
        assert_eq!(mapped, Cidr::parse("172.30.0.0/16").unwrap());
        assert!(mapped.contains("172.30.1.2".parse().unwrap()));
        assert!(mapped.contains("::ffff:172.30.1.2".parse().unwrap()));
        assert!(!mapped.contains("172.31.1.2".parse().unwrap()));
        assert_eq!(mapped.to_string(), "172.30.0.0/16");
    }

    #[test]
    fn a_range_of_every_address_is_refused() {
        for all in ["0.0.0.0/0", "::/0", "::ffff:0.0.0.0/96"] {
            let err = Cidr::parse(all).unwrap_err();
            assert!(err.contains("every address"), "{all}: {err}");
        }
    }

    #[test]
    fn the_token_comparison_needs_every_byte() {
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abd", b"abc"));
        assert!(!same_secret(b"ab", b"abc"));
        assert!(!same_secret(b"abcd", b"abc"));
        assert!(!same_secret(b"", b"abc"));
        assert!(!same_secret(b"ab\0", b"ab"));
    }
}
