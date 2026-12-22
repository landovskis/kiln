//! `kiln-runtime proxy`: three listeners (the registry tunnel, the provider forwarder and the admin API), a thread per
//! connection, at most 256 connections at once across all three; the rest are answered 503.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::PROXY_VERSION;
use super::admin::{Cidr, serve_admin};
use super::decide::{Decider, Opa};
use super::forward::{Upstream, serve_provider};
use super::registry::Registry;
use super::tunnel::{Dns, Target, serve_connect};
use super::usage::Usage;
use crate::shared::source::SecretString;

pub(crate) const USAGE: &str = "usage: kiln-runtime proxy --key-file <file> --admin-token-file <file> --opa <url> --usage-file <file>
         [--tunnel-port 3128] [--provider-port 3129] [--admin-port 3130] --admin-from <cidr>

  --key-file          the provider API key (mode 0600)
  --admin-token-file  the bearer token of the admin API (mode 0600)
  --opa               the OPA server's base URL, e.g. http://kiln-opa:8181
  --usage-file        where usage counts are kept (its folder must be writable)
  --admin-from        the only address range served on the admin port";

/// The provider every forwarded request goes to; the policy is asked about its host.
const PROVIDER: &str = "https://api.anthropic.com";
const MAX_CONNECTIONS: usize = 256;

#[derive(Debug, PartialEq, Eq)]
struct Options {
    key_file: PathBuf,
    admin_token_file: PathBuf,
    opa: String,
    usage_file: PathBuf,
    tunnel_port: u16,
    provider_port: u16,
    admin_port: u16,
    admin_from: Cidr,
}

/// The options after `proxy`; `None` for `--help`.
fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let (mut key_file, mut admin_token_file, mut opa, mut usage_file, mut admin_from) = (None, None, None, None, None);
    let (mut tunnel_port, mut provider_port, mut admin_port) = (3128u16, 3129u16, 3130u16);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || rest.next().cloned().ok_or_else(|| format!("{arg} needs a value\n{USAGE}"));
        let port = |v: String| v.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("{arg} must be a port number, not {v}"));
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--key-file" => key_file = Some(PathBuf::from(value()?)),
            "--admin-token-file" => admin_token_file = Some(PathBuf::from(value()?)),
            "--opa" => opa = Some(value()?),
            "--usage-file" => usage_file = Some(PathBuf::from(value()?)),
            "--admin-from" => admin_from = Some(Cidr::parse(&value()?)?),
            "--tunnel-port" => tunnel_port = port(value()?)?,
            "--provider-port" => provider_port = port(value()?)?,
            "--admin-port" => admin_port = port(value()?)?,
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let missing = |name: &str| format!("{name} is required\n{USAGE}");
    let opa = opa.ok_or_else(|| missing("--opa"))?;
    if !(opa.starts_with("http://") || opa.starts_with("https://")) {
        return Err(format!("--opa must be an http:// or https:// URL, not {opa}"));
    }
    if tunnel_port == provider_port || tunnel_port == admin_port || provider_port == admin_port {
        return Err("the tunnel, provider and admin ports must differ".to_string());
    }
    Ok(Some(Options {
        key_file: key_file.ok_or_else(|| missing("--key-file"))?,
        admin_token_file: admin_token_file.ok_or_else(|| missing("--admin-token-file"))?,
        opa,
        usage_file: usage_file.ok_or_else(|| missing("--usage-file"))?,
        tunnel_port,
        provider_port,
        admin_port,
        admin_from: admin_from.ok_or_else(|| missing("--admin-from"))?,
    }))
}

/// Reads a secret that only its owner may reach; a file group or others can reach is refused. Errors name the path,
/// never the contents.
fn read_secret(path: &Path) -> Result<SecretString, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("secret file {} cannot be read: {e}", path.display()))?;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!("secret file {} must have mode 0600, not {mode:04o}", path.display()));
    }
    SecretString::from_file(path).map_err(|e| e.to_string())
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)).unwrap_or(0)
}

/// Everything a connection's handler needs.
pub(crate) struct Shared {
    pub registry: Registry,
    pub usage: Usage,
    pub decider: Box<dyn Decider>,
    pub target: Box<dyn Target>,
    pub key: SecretString,
    pub upstream: Upstream,
    pub token: SecretString,
    pub admin_from: Cidr,
}

/// What a listener serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Tunnel,
    Provider,
    Admin,
}

/// How many connections are being served, across every listener, and how many may be.
pub(crate) struct Slots {
    used: AtomicUsize,
    limit: usize,
}

impl Slots {
    fn take(self: &Arc<Slots>) -> Option<Slot> {
        if self.used.fetch_add(1, Ordering::SeqCst) >= self.limit {
            self.used.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(Arc::clone(self)))
    }

    #[cfg(test)]
    pub fn in_use(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }
}

/// One connection's place; given back when dropped, a panicking handler included.
struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Starts an accept loop per listener; at most `limit` connections are served at once across all of them.
pub(crate) fn serve(listeners: Vec<(Kind, TcpListener)>, shared: Arc<Shared>, limit: usize) -> (Vec<JoinHandle<()>>, Arc<Slots>) {
    let slots = Arc::new(Slots { used: AtomicUsize::new(0), limit });
    let handles = listeners
        .into_iter()
        .map(|(kind, listener)| {
            let (shared, slots) = (Arc::clone(&shared), Arc::clone(&slots));
            std::thread::spawn(move || accept_loop(kind, &listener, &shared, &slots))
        })
        .collect();
    (handles, slots)
}

fn accept_loop(kind: Kind, listener: &TcpListener, shared: &Arc<Shared>, slots: &Arc<Slots>) {
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(stream) => stream,
            Err(e) => {
                // Out of descriptors, or the like: wait a moment instead of spinning.
                eprintln!("kiln-proxy: accepting on the {kind:?} port failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let Some(slot) = slots.take() else {
            busy(stream);
            continue;
        };
        let shared = Arc::clone(shared);
        let spawned = std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            handle(kind, stream, &shared);
        });
        if let Err(e) = spawned {
            // The closure, and with it the connection and its slot, is dropped.
            eprintln!("kiln-proxy: no thread for a connection: {e}");
        }
    }
}

fn handle(kind: Kind, stream: TcpStream, s: &Shared) {
    let now = unix_now;
    match kind {
        Kind::Tunnel => serve_connect(stream, &s.registry, &s.usage, s.decider.as_ref(), s.target.as_ref(), &now),
        Kind::Provider => serve_provider(stream, &s.key, &s.upstream, &s.registry, &s.usage, s.decider.as_ref(), &now),
        Kind::Admin => serve_admin(stream, &s.registry, &s.token, &s.admin_from),
    }
}

/// Answers 503 on the accepting thread without blocking it for long. What the client has already sent is read first,
/// so that closing does not reset the connection under the answer.
fn busy(mut stream: TcpStream) {
    let mut sink = [0u8; 16 * 1024];
    if stream.set_nonblocking(true).is_ok() {
        let _ = stream.read(&mut sink);
    }
    let body = "the proxy is busy; try again\n";
    let response = format!(
        "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nRetry-After: 1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    if stream.set_nonblocking(false).is_ok() && stream.set_write_timeout(Some(Duration::from_secs(1))).is_ok() {
        let _ = stream.write_all(response.as_bytes());
    }
    let _ = stream.shutdown(Shutdown::Write);
}

/// `kiln-runtime proxy …`: runs until killed.
pub(crate) fn run(args: &[String]) -> Result<bool, String> {
    let Some(o) = parse(args)? else {
        println!("{USAGE}");
        return Ok(true);
    };
    let key = read_secret(&o.key_file)?;
    let token = read_secret(&o.admin_token_file)?;
    let usage = Usage::open(&o.usage_file, unix_now())?;
    let shared = Arc::new(Shared {
        registry: Registry::new(),
        usage,
        decider: Box::new(Opa::new(&o.opa)),
        target: Box::new(Dns),
        key,
        upstream: Upstream::new(PROVIDER)?,
        token,
        admin_from: o.admin_from,
    });
    let bind = |port: u16| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|e| format!("port {port} cannot be listened on: {e}"));
    let listeners = vec![(Kind::Tunnel, bind(o.tunnel_port)?), (Kind::Provider, bind(o.provider_port)?), (Kind::Admin, bind(o.admin_port)?)];
    eprintln!(
        "kiln-proxy {PROXY_VERSION}: tunnel on {}, provider on {}, admin on {} for {}; policy at {}",
        o.tunnel_port, o.provider_port, o.admin_port, o.admin_from, o.opa
    );
    let (handles, _slots) = serve(listeners, shared, MAX_CONNECTIONS);
    for handle in handles {
        let _ = handle.join();
    }
    Err("kiln-proxy: the listeners stopped".to_string())
}

#[cfg(test)]
pub(crate) mod testing {
    //! A proxy on ephemeral ports for the tests of this module and its neighbours.

    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;

    use super::super::decide::{Decider, Decision, Request};
    use super::super::registry::{Registration, Registry};
    use super::super::usage::UsageInput;
    use super::*;

    pub(crate) const TOKEN: &str = "made-up-admin-token-0123456789abcdef";

    /// Allows everything.
    pub(crate) struct Allow;

    impl Decider for Allow {
        fn decide(&self, _reg: &Registration, _req: &Request, _usage: &UsageInput) -> Decision {
            Decision { allow: true, reason: "allowed".into() }
        }
    }

    /// Every name resolves to a port nothing listens on.
    pub(crate) struct Nowhere(SocketAddr);

    impl Target for Nowhere {
        fn allowed_port(&self) -> u16 {
            443
        }
        fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            Ok(vec![self.0])
        }
    }

    pub(crate) fn shared(admin_from: &str) -> (Arc<Shared>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let shared = Shared {
            registry: Registry::new(),
            usage: Usage::open(&dir.path().join("usage.json"), unix_now()).unwrap(),
            decider: Box::new(Allow),
            target: Box::new(Nowhere(closed)),
            key: SecretString::new("sk-made-up-key".into()),
            upstream: Upstream { base: format!("http://{closed}"), policy_host: "api.example.test".into() },
            token: SecretString::new(TOKEN.into()),
            admin_from: Cidr::parse(admin_from).unwrap(),
        };
        (Arc::new(shared), dir)
    }

    pub(crate) struct Ports {
        pub tunnel: SocketAddr,
        pub provider: SocketAddr,
        pub admin: SocketAddr,
    }

    /// Serves `shared` on three ephemeral ports of 127.0.0.1, at most `limit` connections at once.
    pub(crate) fn start(shared: Arc<Shared>, limit: usize) -> (Ports, Arc<Slots>) {
        let bind = || TcpListener::bind("127.0.0.1:0").unwrap();
        let (tunnel, provider, admin) = (bind(), bind(), bind());
        let ports = Ports { tunnel: tunnel.local_addr().unwrap(), provider: provider.local_addr().unwrap(), admin: admin.local_addr().unwrap() };
        let (_handles, slots) = serve(vec![(Kind::Tunnel, tunnel), (Kind::Provider, provider), (Kind::Admin, admin)], shared, limit);
        (ports, slots)
    }

    /// Sends `request` and returns everything answered until the connection closes.
    pub(crate) fn exchange(addr: SocketAddr, request: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(20))).unwrap();
        s.write_all(request).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8(out).unwrap()
    }

    pub(crate) fn status_of(response: &str) -> &str {
        response.split("\r\n").next().unwrap_or_default()
    }

    pub(crate) fn body_of(response: &str) -> &str {
        response.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::testing::{self, status_of};
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn one_listener_per_port_and_each_serves_only_its_kind() {
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        let (ports, _) = testing::start(shared, 16);
        let connect = b"CONNECT registry.example.test:443 HTTP/1.1\r\n\r\n";
        let post = b"POST /v1/messages HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        let health = b"GET /health HTTP/1.1\r\n\r\n";

        assert_eq!(status_of(&testing::exchange(ports.provider, connect)), "HTTP/1.1 405 Method Not Allowed");
        assert_eq!(status_of(&testing::exchange(ports.tunnel, post)), "HTTP/1.1 405 Method Not Allowed");
        assert_eq!(status_of(&testing::exchange(ports.tunnel, health)), "HTTP/1.1 405 Method Not Allowed");
        // The provider port refuses an unregistered caller rather than answering for the admin API.
        assert_eq!(status_of(&testing::exchange(ports.provider, health)), "HTTP/1.1 403 Forbidden");
        assert_eq!(status_of(&testing::exchange(ports.admin, health)), "HTTP/1.1 200 OK");
        assert_eq!(status_of(&testing::exchange(ports.admin, connect)), "HTTP/1.1 401 Unauthorized");
        // An unregistered CONNECT on its own port is refused, not tunnelled.
        assert_eq!(status_of(&testing::exchange(ports.tunnel, connect)), "HTTP/1.1 403 Forbidden");
    }

    #[test]
    fn connections_over_the_limit_get_503() {
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        let (ports, slots) = testing::start(shared, 2);
        // Two connections that send nothing hold both places.
        let held: Vec<TcpStream> = (0..2).map(|_| TcpStream::connect(ports.tunnel).unwrap()).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        while slots.in_use() < 2 {
            assert!(Instant::now() < deadline, "the held connections were never served");
            std::thread::sleep(Duration::from_millis(10));
        }
        for port in [ports.provider, ports.admin, ports.tunnel] {
            let mut s = TcpStream::connect(port).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut answer = String::new();
            s.read_to_string(&mut answer).unwrap();
            assert_eq!(status_of(&answer), "HTTP/1.1 503 Service Unavailable", "{port}");
        }
        assert_eq!(slots.in_use(), 2);

        // Once they go, their places are free again.
        drop(held);
        while slots.in_use() > 0 {
            assert!(Instant::now() < deadline, "the places were never given back");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status_of(&testing::exchange(ports.admin, b"GET /health HTTP/1.1\r\n\r\n")), "HTTP/1.1 200 OK");
    }

    #[test]
    fn the_command_needs_its_files_the_policy_and_the_admin_range() {
        let full = v(&["--key-file", "k", "--admin-token-file", "t", "--opa", "http://kiln-opa:8181", "--usage-file", "u", "--admin-from", "172.30.0.0/16"]);
        let o = parse(&full).unwrap().unwrap();
        assert_eq!((o.tunnel_port, o.provider_port, o.admin_port), (3128, 3129, 3130));
        assert_eq!(o.admin_from, Cidr::parse("172.30.0.0/16").unwrap());
        for flag in ["--key-file", "--admin-token-file", "--opa", "--usage-file", "--admin-from"] {
            let i = full.iter().position(|a| a == flag).unwrap();
            let mut without = full.clone();
            without.drain(i..i + 2);
            assert!(parse(&without).unwrap_err().contains(&format!("{flag} is required")), "{flag}");
        }
        let mut ports = full.clone();
        ports.extend(v(&["--tunnel-port", "4128", "--provider-port", "4129", "--admin-port", "4130"]));
        let o = parse(&ports).unwrap().unwrap();
        assert_eq!((o.tunnel_port, o.provider_port, o.admin_port), (4128, 4129, 4130));
        for bad in [
            &["--admin-port", "3128"][..],
            &["--admin-port", "0"],
            &["--admin-port", "x"],
            &["--admin-from", "nope"],
            &["--opa", "kiln-opa:8181"],
            &["--bogus"],
        ] {
            let mut args = full.clone();
            args.extend(v(bad));
            assert!(parse(&args).is_err(), "{bad:?}");
        }
        assert_eq!(parse(&v(&["--help"])).unwrap(), None);
    }

    #[test]
    fn a_secret_others_can_reach_is_refused_and_its_contents_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "sk-made-up-secret\n").unwrap();
        for mode in [0o644, 0o640, 0o604, 0o660] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = read_secret(&path).unwrap_err();
            assert!(err.contains("must have mode 0600"), "{err}");
            assert!(!err.contains("sk-made-up-secret"), "{err}");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_secret(&path).unwrap().expose(), "sk-made-up-secret");
        assert!(read_secret(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn the_command_refuses_to_start_with_a_readable_key() {
        let dir = tempfile::tempdir().unwrap();
        let (key, token) = (dir.path().join("key"), dir.path().join("token"));
        std::fs::write(&key, "sk-made-up-secret\n").unwrap();
        std::fs::write(&token, "made-up-token\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let usage = dir.path().join("usage.json");
        let args = v(&[
            "--key-file",
            key.to_str().unwrap(),
            "--admin-token-file",
            token.to_str().unwrap(),
            "--opa",
            "http://127.0.0.1:9",
            "--usage-file",
            usage.to_str().unwrap(),
            "--admin-from",
            "127.0.0.0/8",
        ]);
        let err = run(&args).unwrap_err();
        assert!(err.contains("must have mode 0600"), "{err}");
        assert!(!err.contains("sk-made-up-secret"), "{err}");
    }
}
