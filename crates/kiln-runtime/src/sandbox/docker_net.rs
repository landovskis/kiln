//! Each work item's network, and each container's network state.
//!
//! Every work item gets an internal Docker network (`kiln-net-<slug>`) that holds its sandbox containers, the proxy and,
//! when a sandbox needs one, the database; a container without a work item gets a network of its own. Nothing on such a
//! network reaches outside: the only way out is the proxy. Which way through the proxy a container may take (its state:
//! `Registries`, `Provider` or `None`) is its registration with the proxy, changed through the proxy's admin API.
//!
//! Every state change is proven from inside the container, with `curl` run as root (fail closed): a state whose proof
//! fails is an error, and the container is put back in `None`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use super::docker::{NetworkControl, check_name, failure, label_value, strings};
use super::{CommandRunner, ExecOutput, Network, QUICK_TIMEOUT, SandboxError};
use crate::proxy::client::ProxyClient;
use crate::proxy::registry::{Registration, State};
use crate::proxy::{DEFAULT_PROVIDER_PORT, DEFAULT_TUNNEL_PORT};
use kiln_core::sandbox::Caller;

/// The proxy's container: the name the sandboxes reach it by on their network.
pub(crate) const PROXY_CONTAINER: &str = "kiln-proxy";
/// The database's container, on the network of every work item with a sandbox that needs it.
pub(crate) const POSTGRES_CONTAINER: &str = "kiln-postgres";

const NETWORK_PREFIX: &str = "kiln-net-";
/// The longest network name Kiln makes.
const MAX_NETWORK_NAME: usize = 63;
/// One proof command; curl's own `--max-time` ends it well before.
const PROOF_TIMEOUT: Duration = Duration::from_secs(30);
/// A host no policy allows (and that never resolves): the tunnel must refuse it in every state.
const CANARY: &str = "kiln-canary.invalid";
/// The policy refuses this path on the provider port only for a caller in `Provider`; any other state gets the
/// forwarder's own refusal first (`proxy/forward.rs`).
const PROVIDER_PROOF_URL_PATH: &str = "/kiln-proof";
const PROVIDER_POLICY_REFUSAL: &str = "provider request not allowed";
/// The forwarder's refusals of a caller that is not in `Provider`.
const PROVIDER_STATE_REFUSALS: [&str; 2] = ["the caller may not reach the provider now", "the caller is not registered"];
/// curl's exit statuses for a connection never made: the proxy's name (5) or the host's (6) did not resolve, the
/// connection failed (7) or timed out (28).
const NO_CONNECTION: [i32; 4] = [5, 6, 7, 28];
/// curl's exit status for a connection that failed: the only proof that the direct way out is closed (a timeout could
/// have come after the connection was made).
const CONNECT_FAILED: i32 = 7;

/// The proof commands, in one place. Each runs in the container as root, with short timeouts.
///
/// A CONNECT through the tunnel to `https://<host>/`: prints the proxy's answer to the CONNECT, then the HTTP status of
/// whatever answered behind it (`000` for none).
fn tunnel_probe(host: &str) -> Vec<String> {
    let proxy = format!("http://{PROXY_CONTAINER}:{DEFAULT_TUNNEL_PORT}");
    let url = format!("https://{host}/");
    strings(&["curl", "-sS", "-o", "/dev/null", "-w", "%{http_connect} %{http_code}", "--max-time", "10", "-x", &proxy, &url])
}

/// A GET on the provider port: prints the body, then a line with the status.
fn provider_probe() -> Vec<String> {
    let url = format!("http://{PROXY_CONTAINER}:{DEFAULT_PROVIDER_PORT}{PROVIDER_PROOF_URL_PATH}");
    strings(&["curl", "-sS", "--max-time", "5", "--noproxy", "*", "-w", "\n%{http_code}", &url])
}

/// A direct connection out, past the proxy.
fn direct_probe() -> Vec<String> {
    strings(&["curl", "-sS", "-o", "/dev/null", "--max-time", "5", "--noproxy", "*", "https://1.1.1.1/"])
}

/// The proxy's admin API as the networks use it; `ProxyClient` in production, a fake in tests.
pub(crate) trait ProxyAdmin {
    fn register(&self, registration: &Registration) -> Result<(), String>;
    fn set_state(&self, container: &str, state: State) -> Result<(), String>;
    fn unregister(&self, container: &str) -> Result<(), String>;
}

impl ProxyAdmin for ProxyClient {
    fn register(&self, registration: &Registration) -> Result<(), String> {
        ProxyClient::register(self, registration)
    }
    fn set_state(&self, container: &str, state: State) -> Result<(), String> {
        ProxyClient::set_state(self, container, state)
    }
    fn unregister(&self, container: &str) -> Result<(), String> {
        ProxyClient::unregister(self, container)
    }
}

/// What Kiln knows of a prepared container.
#[derive(Clone)]
struct Entry {
    network: String,
    caller: Caller,
    needs_db: bool,
    /// Whether the container is on its network: one without a database leaves it in state `None`.
    connected: bool,
    /// The first registry of the container's last `Registries`, which the tunnel must refuse in the other states.
    registry: Option<String>,
}

/// `NetworkControl` over Docker networks and the proxy's admin API.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 builds it"))]
pub(crate) struct DockerNetworks<R: CommandRunner, P: ProxyAdmin = ProxyClient> {
    runner: R,
    proxy: P,
    /// Every prepared container not yet forgotten. Held across `prepare` and `forget`, so that one never removes a
    /// network the other is filling.
    containers: Mutex<HashMap<String, Entry>>,
}

/// What came back from a tunnel probe.
#[derive(Debug, PartialEq)]
enum Tunnel {
    /// The CONNECT was let through and something answered HTTPS behind it.
    Open,
    /// The proxy refused the CONNECT with 403.
    Refused,
    /// No connection to the proxy was made.
    Unreached,
    Other(String),
}

/// What came back from the provider probe.
#[derive(Debug, PartialEq)]
enum Provider {
    /// The policy's refusal: the caller is registered and in `Provider`.
    PolicyRefusal,
    /// The forwarder's refusal of a caller not in `Provider`.
    StateRefusal,
    Unreached,
    Other(String),
}

#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 builds it"))]
impl<R: CommandRunner, P: ProxyAdmin> DockerNetworks<R, P> {
    pub(crate) fn new(runner: R, proxy: P) -> DockerNetworks<R, P> {
        DockerNetworks { runner, proxy, containers: Mutex::default() }
    }
}

impl<R: CommandRunner, P: ProxyAdmin> DockerNetworks<R, P> {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.containers.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn entry(&self, name: &str) -> Result<Entry, SandboxError> {
        self.lock().get(name).cloned().ok_or_else(|| SandboxError::Failed(format!("the network of {name} was never prepared")))
    }

    fn docker(&self, args: &[String]) -> Result<ExecOutput, SandboxError> {
        self.runner.run("docker", args, None, QUICK_TIMEOUT)
    }

    /// Makes sure `network` exists and is internal, without IPv6.
    fn ensure_network(&self, network: &str, work_item: &str) -> Result<(), SandboxError> {
        if self.network_flags(network)?.is_none() {
            let label = format!("kiln.work_item={work_item}");
            let created = self.docker(&strings(&["network", "create", "--internal", "--ipv6=false", "--label", &label, network]))?;
            // Another create of the same work item may have made it first: it is checked like any other.
            if created.status != 0 && !created.stderr.contains("already exists") {
                return Err(SandboxError::Failed(failure("network create", &created)));
            }
        }
        match self.network_flags(network)?.as_deref() {
            Some("true false") => Ok(()),
            Some(_) => Err(SandboxError::Failed(format!("the network {network} exists but is not internal without IPv6: it is not used"))),
            None => Err(SandboxError::Failed(format!("the network {network} was not made"))),
        }
    }

    /// The network's `Internal` and `EnableIPv6`, or `None` when there is no such network.
    fn network_flags(&self, network: &str) -> Result<Option<String>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", "{{.Internal}} {{.EnableIPv6}}", network]))?;
        match output.status {
            0 => Ok(Some(output.stdout.trim().to_string())),
            _ if no_such_network(&output) => Ok(None),
            _ => Err(SandboxError::Failed(failure("network inspect", &output))),
        }
    }

    /// The names of the containers on `network`, or `None` when there is no such network.
    fn members(&self, network: &str) -> Result<Option<Vec<String>>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", "{{range .Containers}}{{.Name}} {{end}}", network]))?;
        match output.status {
            0 => Ok(Some(output.stdout.split_whitespace().map(str::to_string).collect())),
            _ if no_such_network(&output) => Ok(None),
            _ => Err(SandboxError::Failed(failure("network inspect", &output))),
        }
    }

    /// Puts `container` on `network`; one already there is fine.
    fn join(&self, network: &str, container: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["network", "connect", network, container]))?;
        if output.status == 0 || output.stderr.contains("already exists") { Ok(()) } else { Err(SandboxError::Failed(failure("network connect", &output))) }
    }

    /// Takes `container` off `network`; one not there is fine.
    fn leave(&self, network: &str, container: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["network", "disconnect", network, container]))?;
        if output.status == 0 || output.stderr.contains("is not connected") {
            Ok(())
        } else {
            Err(SandboxError::Failed(failure("network disconnect", &output)))
        }
    }

    /// Registers the container's current address on its network, in state `None`.
    fn register_address(&self, name: &str, entry: &Entry) -> Result<(), SandboxError> {
        let ip = self.address(name, &entry.network)?;
        let registration = Registration { container: name.to_string(), addresses: vec![ip], caller: entry.caller.clone(), state: State::None };
        self.proxy.register(&registration).map_err(SandboxError::Failed)
    }

    /// The container's address on `network`.
    fn address(&self, name: &str, network: &str) -> Result<IpAddr, SandboxError> {
        let output = self.docker(&strings(&["inspect", "--format", "{{json .NetworkSettings.Networks}}", name]))?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("inspect", &output)));
        }
        let networks: serde_json::Value = serde_json::from_str(output.stdout.trim())
            .map_err(|e| SandboxError::Failed(format!("docker inspect of {name} gave networks that are not understood: {e}")))?;
        let address = networks.get(network).and_then(|n| n.get("IPAddress")).and_then(|a| a.as_str()).unwrap_or_default();
        address.parse().map_err(|_| SandboxError::Failed(format!("{name} has no address on {network}")))
    }

    /// The state change itself, before its proof.
    fn change(&self, name: &str, entry: &Entry, network: &Network) -> Result<(), SandboxError> {
        let state = match network {
            Network::None => State::None,
            Network::Registries(_) => State::Registries,
            Network::Provider => State::Provider,
        };
        if state == State::None {
            self.proxy.set_state(name, State::None).map_err(SandboxError::Failed)?;
            if !entry.needs_db && entry.connected {
                self.leave(&entry.network, name)?;
                self.mark(name, |e| e.connected = false);
            }
            return Ok(());
        }
        if !entry.connected {
            // Back on the network, perhaps with another address: registered again (in `None`) before the state changes.
            self.join(&entry.network, name)?;
            self.mark(name, |e| e.connected = true);
            self.register_address(name, entry)?;
        }
        if let Network::Registries(hosts) = network
            && let Some(first) = hosts.first()
        {
            // It goes into a URL the proofs ask for: a plain `host` or `host:port`, nothing that could name another host.
            if !plain_host(first) {
                return Err(SandboxError::Failed(format!("the registry {first:?} is not a plain host name")));
            }
            let first = first.clone();
            self.mark(name, |e| e.registry = Some(first));
        }
        self.proxy.set_state(name, state).map_err(SandboxError::Failed)
    }

    fn mark(&self, name: &str, change: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.lock().get_mut(name) {
            change(entry);
        }
    }

    /// Proves from inside the container that it can reach what `network` allows and nothing else.
    fn prove(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        let registry = self.entry(name)?.registry.unwrap_or_else(|| CANARY.to_string());
        let unproven = |what: String| Err(SandboxError::Failed(format!("the network of {name} ({}) is not proven: {what}", state_name(network))));
        match network {
            Network::Registries(hosts) => {
                if let Some(first) = hosts.first() {
                    match self.tunnel(name, first)? {
                        Tunnel::Open => {}
                        other => return unproven(format!("the registry {first} was not reached through the proxy ({other:?})")),
                    }
                }
                match self.tunnel(name, CANARY)? {
                    Tunnel::Refused => {}
                    other => return unproven(format!("the proxy did not refuse {CANARY} with 403 ({other:?})")),
                }
            }
            Network::Provider => {
                match self.provider(name)? {
                    Provider::PolicyRefusal => {}
                    other => return unproven(format!("the provider port did not answer as for a caller in Provider ({other:?})")),
                }
                match self.tunnel(name, &registry)? {
                    Tunnel::Refused => {}
                    other => return unproven(format!("the proxy did not refuse {registry} with 403 ({other:?})")),
                }
            }
            Network::None => {
                match self.tunnel(name, &registry)? {
                    Tunnel::Refused | Tunnel::Unreached => {}
                    other => return unproven(format!("the tunnel did not refuse {registry} ({other:?})")),
                }
                match self.provider(name)? {
                    Provider::StateRefusal | Provider::Unreached => {}
                    other => return unproven(format!("the provider port did not refuse ({other:?})")),
                }
            }
        }
        let direct = self.probe(name, direct_probe())?;
        if direct.status != CONNECT_FAILED {
            return unproven(format!("a direct connection to 1.1.1.1:443 did not fail to connect (curl exited {})", direct.status));
        }
        Ok(())
    }

    fn probe(&self, name: &str, argv: Vec<String>) -> Result<ExecOutput, SandboxError> {
        let mut args = strings(&["exec", "--user", "0", name]);
        args.extend(argv);
        self.runner.run("docker", &args, None, PROOF_TIMEOUT)
    }

    fn tunnel(&self, name: &str, host: &str) -> Result<Tunnel, SandboxError> {
        let output = self.probe(name, tunnel_probe(host))?;
        let (connect, code) = output.stdout.trim().split_once(' ').unwrap_or(("", ""));
        Ok(match (output.status, connect, code) {
            (0, "200", code) if code != "000" && !code.is_empty() => Tunnel::Open,
            (_, "403", _) => Tunnel::Refused,
            (status, "000", _) if NO_CONNECTION.contains(&status) => Tunnel::Unreached,
            (status, _, _) => Tunnel::Other(format!("curl exited {status}: {}", output.stdout.trim())),
        })
    }

    fn provider(&self, name: &str) -> Result<Provider, SandboxError> {
        let output = self.probe(name, provider_probe())?;
        let (body, code) = output.stdout.rsplit_once('\n').unwrap_or(("", output.stdout.as_str()));
        let reason = body.lines().next().unwrap_or_default().trim();
        Ok(match (output.status, code.trim()) {
            (0, "403") if reason == PROVIDER_POLICY_REFUSAL => Provider::PolicyRefusal,
            (0, "403") if PROVIDER_STATE_REFUSALS.contains(&reason) => Provider::StateRefusal,
            (status, "000") if NO_CONNECTION.contains(&status) => Provider::Unreached,
            (status, code) => Provider::Other(format!("curl exited {status}, status {code}: {reason}")),
        })
    }
}

impl<R: CommandRunner, P: ProxyAdmin> NetworkControl for DockerNetworks<R, P> {
    fn prepare(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<String, SandboxError> {
        let network = network_name(caller, name)?;
        let work_item = label_value("work item", caller.work_item.as_deref().unwrap_or("none"))?;
        let mut containers = self.lock();
        // Remembered first, so that a `forget` after a failure here removes what was made.
        let entry = Entry { network: network.clone(), caller: caller.clone(), needs_db, connected: true, registry: None };
        containers.insert(name.to_string(), entry);
        self.ensure_network(&network, &work_item)?;
        self.join(&network, PROXY_CONTAINER)?;
        if needs_db {
            self.join(&network, POSTGRES_CONTAINER)?;
        }
        Ok(network)
    }

    fn register(&self, name: &str, caller: &Caller) -> Result<(), SandboxError> {
        let entry = self.entry(name)?;
        self.register_address(name, &Entry { caller: caller.clone(), ..entry })
    }

    fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        let entry = self.entry(name)?;
        self.change(name, &entry, network)?;
        let proven = self.prove(name, network);
        if proven.is_err()
            && *network != Network::None
            && let Err(e) = self.proxy.set_state(name, State::None)
        {
            eprintln!("kiln: {name} could not be put back in state None after a failed proof: {e}");
        }
        proven
    }

    fn forget(&self, name: &str) {
        let mut containers = self.lock();
        let entry = containers.remove(name);
        if let Err(e) = self.proxy.unregister(name) {
            eprintln!("kiln: {name} was not unregistered from the proxy: {e}");
        }
        let Some(entry) = entry else { return };
        if containers.values().any(|other| other.network == entry.network) {
            return;
        }
        let network = entry.network;
        // Only the infrastructure left: it leaves and the network goes. Anything else on it keeps it.
        let members = match self.members(&network) {
            Ok(Some(members)) => members,
            Ok(None) => return,
            Err(e) => return eprintln!("kiln: the network {network} was not removed: {e:?}"),
        };
        if !members.iter().all(|m| m == PROXY_CONTAINER || m == POSTGRES_CONTAINER) {
            return;
        }
        for infrastructure in [PROXY_CONTAINER, POSTGRES_CONTAINER] {
            if members.iter().any(|m| m == infrastructure)
                && let Err(e) = self.leave(&network, infrastructure)
            {
                return eprintln!("kiln: the network {network} was not removed: {e:?}");
            }
        }
        match self.docker(&strings(&["network", "rm", &network])) {
            Ok(output) if output.status == 0 || no_such_network(&output) => {}
            Ok(output) => eprintln!("kiln: the network {network} was not removed: {}", failure("network rm", &output)),
            Err(e) => eprintln!("kiln: the network {network} was not removed: {e:?}"),
        }
    }
}

/// The network of a container: its work item's (`kiln-net-<slug>`: the work item lowercased, each run of characters
/// outside `[a-z0-9]` one `-`, no `-` at either end, cut so the name stays within 63 characters), or, without a work
/// item, its own (`kiln-net-<container name>`).
pub(crate) fn network_name(caller: &Caller, container: &str) -> Result<String, SandboxError> {
    let room = MAX_NETWORK_NAME - NETWORK_PREFIX.len();
    let Some(work_item) = &caller.work_item else {
        check_name(container)?;
        if container.len() > room {
            return Err(SandboxError::Failed(format!("the container name {container} is too long to name its network")));
        }
        return Ok(format!("{NETWORK_PREFIX}{container}"));
    };
    let mut slug = String::new();
    for c in work_item.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(room);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return Err(SandboxError::Failed(format!("the work item {work_item:?} gives no network name")));
    }
    Ok(format!("{NETWORK_PREFIX}{slug}"))
}

/// Whether a `docker network` verb failed because there is no such network.
fn no_such_network(output: &ExecOutput) -> bool {
    output.stderr.contains("not found") || output.stderr.contains("No such network")
}

/// `host` or `host:port`, the host of letters, digits, `.` and `-`.
fn plain_host(text: &str) -> bool {
    let (host, port) = text.split_once(':').unwrap_or((text, "443"));
    let host_ok = !host.is_empty() && !host.starts_with(['-', '.']) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    host_ok && !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
}

fn state_name(network: &Network) -> &'static str {
    match network {
        Network::None => "None",
        Network::Registries(_) => "Registries",
        Network::Provider => "Provider",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecOutput;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::net::IpAddr;
    use std::rc::Rc;

    /// A small Docker host and proxy: the networks and who is on them, each container's addresses, the proxy's
    /// registrations, and what a `curl` in a container would get. Everything that happens is logged in order.
    #[derive(Default)]
    struct World {
        log: Vec<String>,
        /// Network name → (internal, members in the order they joined).
        networks: BTreeMap<String, (bool, Vec<String>)>,
        /// (network, container) → address.
        ips: HashMap<(String, String), IpAddr>,
        next_ip: u8,
        registered: HashMap<String, Registration>,
        /// The registries the proxy's policy allows.
        allowed: Vec<String>,
        /// A direct connection out of the container gets through.
        internet: bool,
        /// The proxy accepts a state change but keeps the old state.
        ignore_state: bool,
        /// Another creator makes the network between this one's look and its `network create`.
        race_create: bool,
        /// Every proof command fails as if curl were missing.
        no_curl: bool,
    }

    type Shared = Rc<RefCell<World>>;

    impl World {
        fn new() -> Shared {
            let world = World { allowed: vec!["registry.npmjs.org".into()], next_ip: 2, ..World::default() };
            Rc::new(RefCell::new(world))
        }

        /// What `docker create --network <net>` and `docker start` do to the network.
        fn join(&mut self, net: &str, container: &str) -> Result<(), String> {
            let ip: IpAddr = format!("172.30.0.{}", self.next_ip).parse().unwrap();
            let Some((_, members)) = self.networks.get_mut(net) else { return Err(format!("Error response from daemon: network {net} not found")) };
            if members.iter().any(|m| m == container) {
                return Err(format!("Error response from daemon: endpoint with name {container} already exists in network {net}"));
            }
            members.push(container.to_string());
            self.next_ip += 1;
            self.ips.insert((net.to_string(), container.to_string()), ip);
            Ok(())
        }

        /// What `docker rm --force` does.
        fn remove_container(&mut self, container: &str) {
            for (_, members) in self.networks.values_mut() {
                members.retain(|m| m != container);
            }
            self.ips.retain(|(_, c), _| c != container);
        }

        fn members(&self, net: &str) -> Vec<String> {
            self.networks.get(net).map(|(_, m)| m.clone()).unwrap_or_default()
        }

        /// The container's address on a network it shares with the proxy.
        fn reach(&self, container: &str) -> Option<IpAddr> {
            self.networks.iter().find_map(|(net, (_, members))| {
                (members.iter().any(|m| m == container) && members.iter().any(|m| m == PROXY_CONTAINER))
                    .then(|| self.ips[&(net.clone(), container.to_string())])
            })
        }

        /// The proxy names a caller by its source address alone.
        fn state_of(&self, ip: IpAddr) -> Option<State> {
            self.registered.values().find(|r| r.addresses.contains(&ip)).map(|r| r.state)
        }

        fn curl(&self, container: &str, argv: &[String]) -> ExecOutput {
            let done = |status: i32, stdout: &str| ExecOutput { status, stdout: stdout.into(), stderr: String::new() };
            if self.no_curl {
                return ExecOutput { status: 127, stdout: String::new(), stderr: "exec: \"curl\": executable file not found in $PATH".into() };
            }
            let url = argv.last().unwrap().as_str();
            if url == "https://1.1.1.1/" {
                return if self.internet { done(0, "") } else { done(7, "") };
            }
            let reach = self.reach(container);
            if argv.iter().any(|a| a == "-x") {
                let host = url.strip_prefix("https://").unwrap().trim_end_matches('/');
                return match reach.map(|ip| self.state_of(ip)) {
                    None => done(5, "000 000"),
                    Some(Some(State::Registries)) if self.allowed.iter().any(|a| a == host) => done(0, "200 404"),
                    Some(_) => done(56, "403 000"),
                };
            }
            assert_eq!(url, "http://kiln-proxy:3129/kiln-proof");
            match reach.map(|ip| self.state_of(ip)) {
                None => done(6, "\n000"),
                Some(None) => done(0, "the caller is not registered\n\n403"),
                Some(Some(State::Provider)) => done(0, "provider request not allowed\n\n403"),
                Some(Some(_)) => done(0, "the caller may not reach the provider now\n\n403"),
            }
        }

        fn docker(&mut self, args: &[String]) -> ExecOutput {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let ok = |stdout: String| ExecOutput { status: 0, stdout, stderr: String::new() };
            let err = |stderr: String| ExecOutput { status: 1, stdout: String::new(), stderr };
            match a.as_slice() {
                ["network", "inspect", "--format", format, net] => match self.networks.get(*net) {
                    None => err(format!("Error response from daemon: network {net} not found")),
                    Some((internal, _)) if format.contains("Internal") => ok(format!("{internal} false\n")),
                    Some((_, members)) => ok(members.iter().map(|m| format!("{m} ")).collect()),
                },
                ["network", "create", .., net] => {
                    if std::mem::take(&mut self.race_create) {
                        self.networks.insert(net.to_string(), (true, vec![]));
                        return err(format!("Error response from daemon: network with name {net} already exists"));
                    }
                    self.networks.insert(net.to_string(), (a.contains(&"--internal"), vec![]));
                    ok(format!("{net}-id\n"))
                }
                ["network", "connect", net, container] => match self.join(net, container) {
                    Ok(()) => ok(String::new()),
                    Err(e) => err(e),
                },
                ["network", "disconnect", net, container] => {
                    if let Some((_, members)) = self.networks.get_mut(*net) {
                        members.retain(|m| m != container);
                    }
                    self.ips.remove(&(net.to_string(), container.to_string()));
                    ok(String::new())
                }
                ["network", "rm", net] => match self.networks.get(*net) {
                    Some((_, members)) if !members.is_empty() => {
                        err(format!("Error response from daemon: error while removing network: network {net} has active endpoints"))
                    }
                    _ => {
                        self.networks.remove(*net);
                        ok(String::new())
                    }
                },
                ["inspect", "--format", "{{json .NetworkSettings.Networks}}", container] => {
                    let nets: serde_json::Map<String, serde_json::Value> = self
                        .ips
                        .iter()
                        .filter(|((_, c), _)| c == container)
                        .map(|((n, _), ip)| (n.clone(), serde_json::json!({ "IPAddress": ip.to_string(), "MacAddress": "02:42:ac:1e:00:02" })))
                        .collect();
                    ok(format!("{}\n", serde_json::Value::Object(nets)))
                }
                ["exec", "--user", "0", container, rest @ ..] => {
                    assert_eq!(rest[0], "curl", "only curl runs in a proof");
                    self.curl(container, args[4..].as_ref())
                }
                other => panic!("an unexpected docker call: {other:?}"),
            }
        }
    }

    struct Runner(Shared);

    impl CommandRunner for Runner {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!((program, stdin), ("docker", None));
            self.0.borrow_mut().log.push(format!("docker {}", args.join(" ")));
            let answer = self.0.borrow_mut().docker(args);
            Ok(answer)
        }
    }

    struct Proxy(Shared);

    impl ProxyAdmin for Proxy {
        fn register(&self, r: &Registration) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            w.log.push(format!("proxy register {} {:?} {:?} {}", r.container, r.addresses, r.state, r.caller.name));
            w.registered.insert(r.container.clone(), r.clone());
            Ok(())
        }
        fn set_state(&self, container: &str, state: State) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            w.log.push(format!("proxy state {container} {state:?}"));
            let ignore = w.ignore_state;
            match w.registered.get_mut(container) {
                None => Err("the proxy answered 404 Not Found: no such container".into()),
                Some(r) => {
                    if !ignore {
                        r.state = state;
                    }
                    Ok(())
                }
            }
        }
        fn unregister(&self, container: &str) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            w.log.push(format!("proxy unregister {container}"));
            w.registered.remove(container);
            Ok(())
        }
    }

    fn networks(world: &Shared) -> DockerNetworks<Runner, Proxy> {
        DockerNetworks::new(Runner(Rc::clone(world)), Proxy(Rc::clone(world)))
    }

    /// What `Docker::create` does: prepare, create and start on the prepared network, register.
    fn create(nets: &DockerNetworks<Runner, Proxy>, world: &Shared, name: &str, caller: &Caller, db: bool) -> String {
        let net = nets.prepare(name, caller, db).unwrap();
        world.borrow_mut().join(&net, name).unwrap();
        nets.register(name, caller).unwrap();
        net
    }

    fn log_of(world: &Shared) -> Vec<String> {
        std::mem::take(&mut world.borrow_mut().log)
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn registries() -> Network {
        Network::Registries(vec!["registry.npmjs.org".into(), "crates.io".into()])
    }

    fn exec(name: &str, probe: Vec<String>) -> String {
        format!("docker exec --user 0 {name} {}", probe.join(" "))
    }

    #[test]
    fn the_proof_commands_are_these() {
        assert_eq!(
            tunnel_probe("registry.npmjs.org"),
            strings(&[
                "curl",
                "-sS",
                "-o",
                "/dev/null",
                "-w",
                "%{http_connect} %{http_code}",
                "--max-time",
                "10",
                "-x",
                "http://kiln-proxy:3128",
                "https://registry.npmjs.org/"
            ])
        );
        assert_eq!(
            provider_probe(),
            strings(&["curl", "-sS", "--max-time", "5", "--noproxy", "*", "-w", "\n%{http_code}", "http://kiln-proxy:3129/kiln-proof"])
        );
        assert_eq!(direct_probe(), strings(&["curl", "-sS", "-o", "/dev/null", "--max-time", "5", "--noproxy", "*", "https://1.1.1.1/"]));
    }

    #[test]
    fn prepare_creates_the_items_network_once_and_register_puts_it_in_state_none() {
        let world = World::new();
        let nets = networks(&world);
        let caller = Caller::gate("WI-12", "red");
        assert_eq!(create(&nets, &world, "kiln-gate-1-a", &caller, true), "kiln-net-wi-12");
        let log = log_of(&world);
        assert_eq!(
            log,
            [
                "docker network inspect --format {{.Internal}} {{.EnableIPv6}} kiln-net-wi-12",
                "docker network create --internal --ipv6=false --label kiln.work_item=WI-12 kiln-net-wi-12",
                "docker network inspect --format {{.Internal}} {{.EnableIPv6}} kiln-net-wi-12",
                "docker network connect kiln-net-wi-12 kiln-proxy",
                "docker network connect kiln-net-wi-12 kiln-postgres",
                "docker inspect --format {{json .NetworkSettings.Networks}} kiln-gate-1-a",
                "proxy register kiln-gate-1-a [172.30.0.4] None red",
            ]
        );
        // A second container of the same work item finds the network and the proxy on it; it needs no database.
        let station = Caller::station(Some("WI-12"), "implement");
        assert_eq!(create(&nets, &world, "kiln-implement-2-b", &station, false), "kiln-net-wi-12");
        let log = log_of(&world);
        assert!(!log.iter().any(|l| l.contains("network create")), "{log:?}");
        assert_eq!(world.borrow().members("kiln-net-wi-12"), ["kiln-proxy", "kiln-postgres", "kiln-gate-1-a", "kiln-implement-2-b"]);
        assert_eq!(log.last().unwrap(), "proxy register kiln-implement-2-b [172.30.0.5] None implement");
        assert_eq!(world.borrow().registered["kiln-implement-2-b"].caller, station);
    }

    #[test]
    fn a_network_made_by_a_concurrent_creator_is_taken() {
        let world = World::new();
        world.borrow_mut().race_create = true;
        let nets = networks(&world);
        assert_eq!(nets.prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false).unwrap(), "kiln-net-wi-12");
        assert_eq!(world.borrow().members("kiln-net-wi-12"), ["kiln-proxy"]);
    }

    #[test]
    fn a_network_of_that_name_that_is_not_internal_is_refused() {
        let world = World::new();
        world.borrow_mut().networks.insert("kiln-net-wi-12".into(), (false, vec![]));
        let nets = networks(&world);
        let refused = nets.prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("kiln-net-wi-12") && m.contains("internal")), "{refused:?}");
        assert!(world.borrow().members("kiln-net-wi-12").is_empty(), "the proxy is not put on it");
    }

    #[test]
    fn two_work_items_get_two_networks() {
        let world = World::new();
        let nets = networks(&world);
        assert_eq!(create(&nets, &world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false), "kiln-net-wi-12");
        assert_eq!(create(&nets, &world, "kiln-gate-2-a", &Caller::gate("WI-13", "red"), false), "kiln-net-wi-13");
        let w = world.borrow();
        assert_eq!(w.members("kiln-net-wi-12"), ["kiln-proxy", "kiln-gate-1-a"]);
        assert_eq!(w.members("kiln-net-wi-13"), ["kiln-proxy", "kiln-gate-2-a"]);
    }

    #[test]
    fn a_container_without_a_work_item_gets_its_own_network() {
        let world = World::new();
        let nets = networks(&world);
        let caller = Caller::station(None, "ideate");
        assert_eq!(create(&nets, &world, "kiln-ideate-1-b", &caller, false), "kiln-net-kiln-ideate-1-b");
        assert!(log_of(&world).contains(&"docker network create --internal --ipv6=false --label kiln.work_item=none kiln-net-kiln-ideate-1-b".to_string()));
        assert_eq!(create(&nets, &world, "kiln-ideate-2-b", &caller, false), "kiln-net-kiln-ideate-2-b");
    }

    #[test]
    fn network_names_keep_only_safe_characters() {
        let item = |wi: &str| network_name(&Caller::gate(wi, "red"), "kiln-gate-1-a");
        assert_eq!(item("WI-12/../x").unwrap(), "kiln-net-wi-12-x");
        assert_eq!(item("WI-12").unwrap(), "kiln-net-wi-12");
        assert_eq!(item("--A__b..C--").unwrap(), "kiln-net-a-b-c");
        // At most 63 characters, never ending in `-`.
        let long = item(&format!("{}-{}", "a".repeat(53), "b".repeat(20))).unwrap();
        assert_eq!(long, format!("kiln-net-{}", "a".repeat(53)));
        assert_eq!(item(&"x".repeat(80)).unwrap().len(), 63);
        for empty in ["", "///", "-", "ÄÖ"] {
            assert!(matches!(item(empty), Err(SandboxError::Failed(_))), "{empty:?}");
        }
        assert_eq!(network_name(&Caller::station(None, "ideate"), "kiln-ideate-1-b").unwrap(), "kiln-net-kiln-ideate-1-b");
        // A container name too long for a network name is refused, not cut (two containers would share it).
        assert!(network_name(&Caller::station(None, "ideate"), &"k".repeat(55)).is_err());
        assert!(network_name(&Caller::station(None, "ideate"), "-x").is_err());
    }

    #[test]
    fn each_state_is_set_with_the_proxy_and_proven_from_inside() {
        let world = World::new();
        let nets = networks(&world);
        let name = "kiln-gate-1-a";
        create(&nets, &world, name, &Caller::gate("WI-12", "red"), true);
        log_of(&world);

        nets.set(name, &registries()).unwrap();
        assert_eq!(
            log_of(&world),
            [
                format!("proxy state {name} Registries"),
                exec(name, tunnel_probe("registry.npmjs.org")),
                exec(name, tunnel_probe("kiln-canary.invalid")),
                exec(name, direct_probe()),
            ]
        );
        nets.set(name, &Network::Provider).unwrap();
        // The tunnel is tried with the registry the container last had.
        assert_eq!(
            log_of(&world),
            [format!("proxy state {name} Provider"), exec(name, provider_probe()), exec(name, tunnel_probe("registry.npmjs.org")), exec(name, direct_probe()),]
        );
        // With a database the container stays on the network in state None.
        nets.set(name, &Network::None).unwrap();
        assert_eq!(
            log_of(&world),
            [format!("proxy state {name} None"), exec(name, tunnel_probe("registry.npmjs.org")), exec(name, provider_probe()), exec(name, direct_probe()),]
        );
        assert!(world.borrow().members("kiln-net-wi-12").contains(&name.to_string()));
        assert_eq!(world.borrow().registered[name].state, State::None);
    }

    #[test]
    fn a_registries_list_that_is_empty_still_proves_the_canary_is_refused() {
        let world = World::new();
        let nets = networks(&world);
        create(&nets, &world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        log_of(&world);
        nets.set("kiln-gate-1-a", &Network::Registries(vec![])).unwrap();
        let log = log_of(&world);
        assert_eq!(log[1..], [exec("kiln-gate-1-a", tunnel_probe("kiln-canary.invalid")), exec("kiln-gate-1-a", direct_probe())]);
        // With no registry known, the other states try the canary.
        nets.set("kiln-gate-1-a", &Network::Provider).unwrap();
        assert!(log_of(&world).contains(&exec("kiln-gate-1-a", tunnel_probe("kiln-canary.invalid"))));
    }

    #[test]
    fn a_registry_that_is_not_a_plain_host_is_refused_before_the_state_changes() {
        let world = World::new();
        let nets = networks(&world);
        create(&nets, &world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        log_of(&world);
        for bad in ["registry.npmjs.org@evil.example", "a.example/x", "-x", "a.example:", "a.example:44a", "a b"] {
            let refused = nets.set("kiln-gate-1-a", &Network::Registries(vec![bad.into()]));
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("plain host")), "{bad}: {refused:?}");
        }
        assert!(log_of(&world).is_empty());
        assert_eq!(world.borrow().registered["kiln-gate-1-a"].state, State::None);
        assert!(plain_host("crates.io:443") && plain_host("registry.npmjs.org"));
    }

    #[test]
    fn set_none_disconnects_a_container_without_a_database() {
        let world = World::new();
        let nets = networks(&world);
        let name = "kiln-implement-2-b";
        create(&nets, &world, name, &Caller::station(Some("WI-12"), "implement"), false);
        nets.set(name, &registries()).unwrap();
        log_of(&world);
        nets.set(name, &Network::None).unwrap();
        let log = log_of(&world);
        assert_eq!(log[..2], [format!("proxy state {name} None"), format!("docker network disconnect kiln-net-wi-12 {name}")]);
        // Disconnected, nothing answers: the proxy's name does not even resolve.
        assert_eq!(log[2..], [exec(name, tunnel_probe("registry.npmjs.org")), exec(name, provider_probe()), exec(name, direct_probe())]);
        assert!(!world.borrow().members("kiln-net-wi-12").contains(&name.to_string()));
        // A second None does not disconnect again.
        nets.set(name, &Network::None).unwrap();
        assert!(!log_of(&world).iter().any(|l| l.contains("disconnect")));
        // A later state reconnects first and registers the new address before the state changes.
        nets.set(name, &Network::Provider).unwrap();
        let log = log_of(&world);
        assert_eq!(
            log[..4],
            [
                format!("docker network connect kiln-net-wi-12 {name}"),
                format!("docker inspect --format {{{{json .NetworkSettings.Networks}}}} {name}"),
                format!("proxy register {name} [172.30.0.4] None implement"),
                format!("proxy state {name} Provider"),
            ]
        );
        assert_eq!(world.borrow().registered[name].state, State::Provider);
    }

    #[test]
    fn a_failed_proof_is_an_error() {
        type Spoil = fn(&mut World);
        let cases: [(&str, Network, Spoil); 6] = [
            ("the way out is open", Network::None, |w| w.internet = true),
            ("the proxy keeps the old state", Network::Provider, |w| w.ignore_state = true),
            ("the registry is not reached", registries(), |w| w.allowed.clear()),
            ("the canary gets through", registries(), |w| w.allowed.push("kiln-canary.invalid".into())),
            ("curl is missing", Network::None, |w| w.no_curl = true),
            ("the open way out in Registries", registries(), |w| w.internet = true),
        ];
        for (case, network, spoil) in cases {
            let world = World::new();
            let nets = networks(&world);
            let name = "kiln-gate-1-a";
            create(&nets, &world, name, &Caller::station(Some("WI-12"), "implement"), true);
            nets.set(name, &registries()).unwrap();
            spoil(&mut world.borrow_mut());
            let failed = nets.set(name, &network);
            assert!(matches!(&failed, Err(SandboxError::Failed(m)) if m.contains(name)), "{case}: {failed:?}");
            // A state that could not be proven falls back to None.
            if network != Network::None && !world.borrow().ignore_state {
                assert_eq!(world.borrow().registered[name].state, State::None, "{case}");
                assert_eq!(log_of(&world).last().unwrap(), &format!("proxy state {name} None"), "{case}");
            }
        }
        // The proxy refuses the state change: no proof is tried.
        let world = World::new();
        let nets = networks(&world);
        create(&nets, &world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        world.borrow_mut().registered.clear();
        log_of(&world);
        let failed = nets.set("kiln-gate-1-a", &Network::Provider);
        assert!(matches!(&failed, Err(SandboxError::Failed(m)) if m.contains("404")), "{failed:?}");
        assert!(!log_of(&world).iter().any(|l| l.contains("exec")));
    }

    #[test]
    fn a_container_that_was_never_prepared_has_no_state_to_set() {
        let world = World::new();
        let nets = networks(&world);
        assert!(matches!(nets.set("kiln-gate-1-a", &Network::None), Err(SandboxError::Failed(_))));
        assert!(matches!(nets.register("kiln-gate-1-a", &Caller::gate("WI-12", "red")), Err(SandboxError::Failed(_))));
        assert!(log_of(&world).is_empty());
    }

    #[test]
    fn forget_removes_the_network_with_its_last_container() {
        let world = World::new();
        let nets = networks(&world);
        create(&nets, &world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        create(&nets, &world, "kiln-implement-2-b", &Caller::station(Some("WI-12"), "implement"), false);
        // The first container goes: the network stays for the other.
        world.borrow_mut().remove_container("kiln-gate-1-a");
        log_of(&world);
        nets.forget("kiln-gate-1-a");
        assert_eq!(log_of(&world), ["proxy unregister kiln-gate-1-a"]);
        // The last goes: the proxy and the database leave and the network is removed.
        world.borrow_mut().remove_container("kiln-implement-2-b");
        nets.forget("kiln-implement-2-b");
        assert_eq!(
            log_of(&world),
            [
                "proxy unregister kiln-implement-2-b",
                "docker network inspect --format {{range .Containers}}{{.Name}} {{end}} kiln-net-wi-12",
                "docker network disconnect kiln-net-wi-12 kiln-proxy",
                "docker network disconnect kiln-net-wi-12 kiln-postgres",
                "docker network rm kiln-net-wi-12",
            ]
        );
        assert!(world.borrow().networks.is_empty());
        assert!(world.borrow().registered.is_empty());
        // A network with a container Kiln does not know of stays.
        create(&nets, &world, "kiln-gate-3-a", &Caller::gate("WI-14", "red"), false);
        world.borrow_mut().join("kiln-net-wi-14", "stranger").unwrap();
        world.borrow_mut().remove_container("kiln-gate-3-a");
        nets.forget("kiln-gate-3-a");
        assert!(!log_of(&world).iter().any(|l| l.contains("network rm") || l.contains("disconnect")));
        // A forget of a failed prepare cleans up what it made; one of a name never seen only unregisters.
        let world = World::new();
        let nets = networks(&world);
        nets.prepare("kiln-gate-4-a", &Caller::gate("WI-15", "red"), false).unwrap();
        nets.forget("kiln-gate-4-a");
        assert!(world.borrow().networks.is_empty());
        log_of(&world);
        nets.forget("kiln-unknown");
        assert_eq!(log_of(&world), ["proxy unregister kiln-unknown"]);
    }

    /// Runs `docker` on the host; the status, stdout and stderr.
    fn host_docker(args: &[&str]) -> (i32, String, String) {
        let out = std::process::Command::new("docker").args(args).stdin(std::process::Stdio::null()).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).trim().to_string())
    }

    fn must(args: &[&str]) -> String {
        let (status, stdout, stderr) = host_docker(args);
        assert_eq!(status, 0, "docker {args:?}: {stderr}");
        stdout
    }

    /// Everything the live test starts, removed however it ends.
    struct LiveRig {
        egress: String,
        opa: String,
        volume: String,
        item_network: String,
        sandbox: String,
    }

    impl Drop for LiveRig {
        fn drop(&mut self) {
            for container in [self.sandbox.as_str(), PROXY_CONTAINER, self.opa.as_str()] {
                host_docker(&["rm", "--force", container]);
            }
            for network in [self.item_network.as_str(), self.egress.as_str()] {
                host_docker(&["network", "rm", network]);
            }
            host_docker(&["volume", "rm", &self.volume]);
        }
    }

    /// Needs Docker, network access, `kiln-toolchain:2`, `openpolicyagent/opa:1.23.3` and a proxy image (`KILN_LIVE_PROXY_IMAGE`,
    /// default `kiln-proxy:<this commit>` from `build-proxy-image.sh`), and no container named `kiln-proxy`:
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker_net::tests::each_state_is_proven_against_a_real_proxy_live --ignored --nocapture`.
    /// A real proxy with the default policy, a sandbox made by `Docker::create` through `DockerNetworks`, each state set
    /// and proven from inside it, a state the policy does not grant failing its proof, and everything cleaned up.
    #[test]
    #[ignore]
    fn each_state_is_proven_against_a_real_proxy_live() {
        use crate::proxy::PROXY_VERSION;
        use crate::sandbox::docker::Docker;
        use crate::sandbox::{Process, Sandbox, SandboxSpec};
        use crate::shared::source::SecretString;

        assert_ne!(host_docker(&["inspect", PROXY_CONTAINER]).0, 0, "a container named {PROXY_CONTAINER} exists already; this test would replace it");
        let image = std::env::var("KILN_LIVE_PROXY_IMAGE").unwrap_or_else(|_| format!("kiln-proxy:{PROXY_VERSION}"));
        let pid = std::process::id();
        let work_item = format!("WI-LIVE-{pid}");
        let rig = LiveRig {
            egress: format!("live-egress-{pid}"),
            opa: format!("live-opa-{pid}"),
            volume: format!("live-proxy-{pid}"),
            item_network: format!("kiln-net-wi-live-{pid}"),
            sandbox: format!("live-net-{pid}"),
        };
        const TOKEN: &str = "made-up-live-admin-token-0123456789";
        must(&["network", "create", &rig.egress]);
        let subnet = must(&["network", "inspect", "--format", "{{(index .IPAM.Config 0).Subnet}}", &rig.egress]);
        let policy = concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy");
        must(&[
            "run",
            "-d",
            "--name",
            &rig.opa,
            "--network",
            &rig.egress,
            "-v",
            &format!("{policy}:/policy:ro"),
            "openpolicyagent/opa:1.23.3",
            "run",
            "--server",
            "--addr",
            ":8181",
            "/policy",
        ]);
        // The proxy's secrets, 0600 and its own, in a volume.
        let secrets =
            format!("printf %s made-up-provider-key > /s/key && printf %s {TOKEN} > /s/token && chown -R 10001:10001 /s && chmod 600 /s/key /s/token");
        must(&["run", "--rm", "--user", "0", "-v", &format!("{}:/s", rig.volume), "kiln-toolchain:2", "sh", "-c", &secrets]);
        must(&[
            "run",
            "-d",
            "--name",
            PROXY_CONTAINER,
            "--network",
            &rig.egress,
            "-p",
            "127.0.0.1::3130",
            "-v",
            &format!("{}:/s", rig.volume),
            &image,
            "proxy",
            "--key-file",
            "/s/key",
            "--admin-token-file",
            "/s/token",
            "--opa",
            &format!("http://{}:8181", rig.opa),
            "--usage-file",
            "/s/usage.json",
            "--admin-from",
            &subnet,
        ]);
        let admin = must(&["port", PROXY_CONTAINER, "3130"]);
        let admin = admin.lines().next().unwrap().to_string();
        let client = ProxyClient::new(&format!("http://{admin}"), SecretString::new(TOKEN.into()));
        let started = std::time::Instant::now();
        while client.list().is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the proxy did not come up: {:?} {:?}",
                client.list(),
                host_docker(&["logs", PROXY_CONTAINER])
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        // The client the test keeps, to look at the registrations.
        let watcher = ProxyClient::new(&format!("http://{admin}"), SecretString::new(TOKEN.into()));
        let state = || watcher.list().unwrap().into_iter().find(|r| r.container == rig.sandbox).map(|r| r.state);

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&repo).status().unwrap().success());
        let docker = Docker::new(Process, Box::new(DockerNetworks::new(Process, client)), "kiln-toolchain:2".into());
        let spec = SandboxSpec {
            name: rig.sandbox.clone(),
            source_repo: repo.clone(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::Registries(vec!["registry.npmjs.org".into()]),
            read_only_mounts: vec![],
            image: None,
            caller: Caller::station(Some(&work_item), "implement"),
            database: false,
        };
        // Created in Registries, proven by `create`.
        docker.create(&spec).unwrap();
        assert_eq!(state(), Some(State::Registries));
        assert_eq!(must(&["network", "inspect", "--format", "{{.Internal}}", &rig.item_network]), "true");
        let report = |what: &str, result: &Result<(), SandboxError>| println!("{what}: {result:?}");
        for network in [Network::Provider, Network::None, Network::Registries(vec!["registry.npmjs.org".into()]), Network::None, Network::Provider] {
            let result = docker.set_network(&rig.sandbox, &network);
            report(&format!("{network:?}"), &result);
            result.unwrap();
        }
        assert_eq!(state(), Some(State::Provider));
        // A registry the policy does not allow fails the proof, and the container falls back to None.
        let refused = docker.set_network(&rig.sandbox, &Network::Registries(vec!["example.org".into()]));
        report("Registries([example.org])", &refused);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("example.org")), "{refused:?}");
        assert_eq!(state(), Some(State::None));
        docker.set_network(&rig.sandbox, &Network::Provider).unwrap();
        // The sandbox goes, and with it its registration and its network.
        docker.remove(&rig.sandbox).unwrap();
        assert_eq!(state(), None);
        assert_ne!(host_docker(&["network", "inspect", &rig.item_network]).0, 0, "the network is removed");
        drop(rig);
    }
}
