//! Each work item's network, and each container's network state.
//!
//! Every work item gets an internal Docker network (`kiln-net-<slug>-<hash>`) that holds its sandbox containers, the proxy
//! and, while a sandbox there needs it, the database; a container without a work item gets a network of its own
//! (`kiln-net-c-<container>`). Each network carries a label naming its owner, and a network of the right name whose labels
//! say otherwise is never used. Nothing on such a network reaches outside, nor the Docker host, which has no address on it:
//! the only way out is the proxy. Which way through the proxy a container may take (its state: `Registries`, `Provider` or
//! `None`) is its registration with the proxy, changed through the proxy's admin API.
//!
//! Nothing is remembered between calls: gate runs are processes of their own, so everything is read back from Docker (the
//! network a container was created on, whether it is on it now, its `kiln.database` label) and the proxy.
//!
//! Every state change is proven from inside the container, with `curl` run as root (fail closed). A change that fails, or
//! whose proof fails, is an error, and the container is put back in `None` (and, without a database, off its network).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::docker::{NetworkControl, check_name, daemon_says, failure, label_value, strings};
use super::{CommandRunner, ExecOutput, Network, QUICK_TIMEOUT, SandboxError};
use crate::proxy::client::ProxyClient;
use crate::proxy::registry::{Registration, State};
use crate::proxy::{DEFAULT_PROVIDER_PORT, DEFAULT_TUNNEL_PORT};
use kiln_core::sandbox::Swept;
use kiln_core::sandbox::{Caller, CallerRole};

/// The proxy's container: the name the sandboxes reach it by on their network.
pub(crate) const PROXY_CONTAINER: &str = "kiln-proxy";
/// The database's container, on the network of every work item with a sandbox that needs it.
pub(crate) const POSTGRES_CONTAINER: &str = "kiln-postgres";

const NETWORK_PREFIX: &str = "kiln-net-";
const CONTAINER_NETWORK_PREFIX: &str = "kiln-net-c-";
const WORK_ITEM_LABEL: &str = "kiln.work_item";
const CONTAINER_LABEL: &str = "kiln.container";
const DATABASE_LABEL: &str = "kiln.database";
/// The longest network name Kiln makes.
const MAX_NETWORK_NAME: usize = 63;
/// The most of a work item's network name its slug takes; the hash of the work item follows it.
const MAX_SLUG: usize = 40;
const HASH_DIGITS: usize = 10;
/// How old a network must be before the sweep removes it.
const SWEEP_MIN_AGE_SECS: i64 = 3600;

/// The bridge driver's option, and its value, that leaves the network's bridge without an address on the Docker host. An
/// internal network's bridge has one otherwise, and a container reaches there whatever the host serves on every address
/// (on Docker Desktop, its VM's own services). Docker Engine 28 or newer: 27 refuses the create, and 26 and older ignore
/// the option but repeat it in `docker network inspect`. So `infra::ensure` refuses an older engine, and every proof
/// checks that the address belongs to a container by Docker's own list (usually the proxy, and then nothing is probed), or
/// else, from inside, that no machine answers there (`bridge_answer`).
const GATEWAY_MODE: (&str, &str) = ("com.docker.network.bridge.gateway_mode_ipv4", "isolated");

/// What `docker network inspect` reads of a network: whether it is internal, has IPv6, its labels and its driver's options.
const NETWORK_FORMAT: &str = r#"{"internal":{{json .Internal}},"ipv6":{{json .EnableIPv6}},"labels":{{json .Labels}},"options":{{json .Options}}}"#;
/// What `docker inspect` reads of a container: the network it was created on (kept after a disconnect), its labels and the
/// networks it is on now.
const CONTAINER_FORMAT: &str = r#"{"mode":{{json .HostConfig.NetworkMode}},"labels":{{json .Config.Labels}},"networks":{{json .NetworkSettings.Networks}}}"#;
/// What `docker network inspect` reads of a network's addresses: its ranges and its running containers.
const ADDRESSES_FORMAT: &str = r#"{"ranges":{{json .IPAM.Config}},"containers":{{json .Containers}}}"#;
const MEMBERS_FORMAT: &str = "{{range .Containers}}{{.Name}} {{end}}";

/// One proof command; curl's own `--max-time` ends it well before.
const PROOF_TIMEOUT: Duration = Duration::from_secs(30);
/// A host no policy allows (and that never resolves).
const CANARY: &str = "kiln-canary.invalid";
/// What a caller in `ProviderAndCrates` must be able to download from (`crate_hosts` in the policy's data).
const CRATE_HOSTS: [&str; 2] = ["index.crates.io", "static.crates.io"];
/// One of the fetch step's hosts that such a caller must not reach.
const UPLOAD_HOST: &str = "github.com";
/// The policy refuses this path on the provider port only for a caller in `Provider`; any other state gets the
/// forwarder's own refusal first (`proxy/forward.rs`).
const PROVIDER_PROOF_URL_PATH: &str = "/kiln-proof";

// The refusals the proofs tell apart, as the proxy (`proxy/tunnel.rs`, `proxy/forward.rs`) and the policy (`kiln.rego`)
// word them.
/// The policy's refusal of the canary: the caller is in `Registries`.
const TUNNEL_POLICY_REFUSAL: &str = "host not in registries";
/// The tunnel's refusal of a caller not in `Registries`.
const TUNNEL_STATE_REFUSAL: &str = "the caller may not reach registries now";
/// The policy's refusal of the proof path: the caller is in `Provider`.
const PROVIDER_POLICY_REFUSAL: &str = "provider request not allowed";
/// The forwarder's refusal of a caller not in `Provider`.
const PROVIDER_STATE_REFUSAL: &str = "the caller may not reach the provider now";
/// Both endpoints' refusal of an address no container is registered on.
const NOT_REGISTERED: &str = "the caller is not registered";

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

/// A CONNECT for `host` sent to the tunnel as a plain request, so that the refusal's body (its reason) is printed, then a
/// line with the status. (`curl -x` never shows the body of a refused CONNECT.)
fn connect_probe(host: &str) -> Vec<String> {
    let url = format!("http://{PROXY_CONTAINER}:{DEFAULT_TUNNEL_PORT}/");
    let target = if host.contains(':') { host.to_string() } else { format!("{host}:443") };
    strings(&["curl", "-sS", "--max-time", "5", "--noproxy", "*", "-X", "CONNECT", "--request-target", &target, "-w", "\n%{http_code}", &url])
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

/// A connection to the address the network's bridge would have on the Docker host, telling in words (on stderr) why it
/// failed: curl's exit status is the same for a refused connection, which means that a machine is there.
fn bridge_probe(address: IpAddr) -> Vec<String> {
    let url = format!("http://{address}/");
    strings(&["curl", "-v", "-sS", "-o", "/dev/null", "--max-time", "10", "--noproxy", "*", &url])
}

/// The machines the container's kernel has found, or not, at the addresses of its network.
fn neighbours_probe() -> Vec<String> {
    strings(&["cat", "/proc/net/arp"])
}

/// The proxy's admin API as the networks use it; `ProxyClient` in production, a fake in tests.
pub(crate) trait ProxyAdmin {
    fn register(&self, registration: &Registration) -> Result<(), String>;
    fn set_state(&self, container: &str, state: State, registries: &[String]) -> Result<(), String>;
    fn unregister(&self, container: &str) -> Result<(), String>;
    fn list(&self) -> Result<Vec<Registration>, String>;
    fn work_item_tokens(&self, id: &str) -> Result<u64, String>;
}

impl<P: ProxyAdmin + ?Sized> ProxyAdmin for &P {
    fn register(&self, registration: &Registration) -> Result<(), String> {
        (**self).register(registration)
    }
    fn set_state(&self, container: &str, state: State, registries: &[String]) -> Result<(), String> {
        (**self).set_state(container, state, registries)
    }
    fn unregister(&self, container: &str) -> Result<(), String> {
        (**self).unregister(container)
    }
    fn list(&self) -> Result<Vec<Registration>, String> {
        (**self).list()
    }
    fn work_item_tokens(&self, id: &str) -> Result<u64, String> {
        (**self).work_item_tokens(id)
    }
}

impl ProxyAdmin for ProxyClient {
    fn register(&self, registration: &Registration) -> Result<(), String> {
        ProxyClient::register(self, registration)
    }
    fn set_state(&self, container: &str, state: State, registries: &[String]) -> Result<(), String> {
        ProxyClient::set_state(self, container, state, registries)
    }
    fn unregister(&self, container: &str) -> Result<(), String> {
        ProxyClient::unregister(self, container)
    }
    fn list(&self) -> Result<Vec<Registration>, String> {
        ProxyClient::list(self)
    }
    fn work_item_tokens(&self, id: &str) -> Result<u64, String> {
        ProxyClient::work_item_tokens(self, id)
    }
}

/// `NetworkControl` over Docker networks and the proxy's admin API.
pub(crate) struct DockerNetworks<R: CommandRunner, P: ProxyAdmin = ProxyClient> {
    runner: R,
    proxy: P,
}

/// Who a network belongs to, as its labels say.
enum Owner<'a> {
    WorkItem(&'a str),
    Container(&'a str),
}

/// A network as `NETWORK_FORMAT` reads it.
#[derive(serde::Deserialize)]
struct NetworkFacts {
    internal: bool,
    ipv6: bool,
    labels: Option<HashMap<String, String>>,
    options: Option<HashMap<String, String>>,
}

/// A network's addresses as `ADDRESSES_FORMAT` reads them.
#[derive(serde::Deserialize)]
struct Addresses {
    ranges: Option<Vec<Range>>,
    containers: Option<HashMap<String, Member>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Range {
    subnet: String,
    gateway: Option<String>,
}

#[derive(serde::Deserialize)]
struct Member {
    /// With the range's prefix length: `172.30.0.2/16`.
    #[serde(rename = "IPv4Address")]
    address: String,
}

/// A container as `CONTAINER_FORMAT` reads it, and what Kiln takes from that.
struct Container {
    /// The network it was created on.
    network: String,
    needs_db: bool,
    /// Its address on that network, when it is on it.
    address: Option<IpAddr>,
    caller: Caller,
}

/// What came back from a probe that prints a body and a status.
#[derive(Debug, PartialEq)]
enum Reply {
    /// A 403 with this reason.
    Refused(String),
    /// No connection to the proxy was made.
    Unreached,
    Other(String),
}

impl<R: CommandRunner, P: ProxyAdmin> DockerNetworks<R, P> {
    pub(crate) fn new(runner: R, proxy: P) -> DockerNetworks<R, P> {
        DockerNetworks { runner, proxy }
    }

    /// Removes `network` if it is one of Kiln's (by its name and labels) and nothing but the proxy and the database is on
    /// it, taking those off first. Whether it was removed. For a caller that knows no prepare of it is under way: the sweep, and
    /// `forget` for a container's own network.
    pub(crate) fn remove_if_idle(&self, network: &str) -> Result<bool, SandboxError> {
        let Some(facts) = self.network_facts(network)? else { return Ok(false) };
        let labels = facts.labels.unwrap_or_default();
        if !network.starts_with(NETWORK_PREFIX) || !(labels.contains_key(WORK_ITEM_LABEL) || labels.contains_key(CONTAINER_LABEL)) {
            return Ok(false);
        }
        let Some(members) = self.members(network)? else { return Ok(false) };
        if !members.iter().all(|m| m == PROXY_CONTAINER || m == POSTGRES_CONTAINER) {
            return Ok(false);
        }
        for infrastructure in [PROXY_CONTAINER, POSTGRES_CONTAINER] {
            if members.iter().any(|m| m == infrastructure) {
                self.leave(network, infrastructure)?;
            }
        }
        let output = self.docker(&strings(&["network", "rm", network]))?;
        if output.status == 0 || daemon_says(&output, &["not found"]) { Ok(true) } else { Err(SandboxError::Failed(failure("network rm", &output))) }
    }

    /// Removes every network of Kiln's that nothing but the proxy and the database is on (`remove_if_idle`) and that is at
    /// least an hour old: a younger one may be another process's, prepared a moment ago for a container it is about to
    /// create. `now` is in seconds since the epoch. `Err` is a listing that failed: nothing was removed.
    ///
    /// The hour guards a network just made, not one in use: a work item's network lives as long as the work item, so the
    /// network of an active item, between two of its sandboxes, is usually older than an hour and idle. Such a network can
    /// be removed between another process's `prepare` (which found it there) and its `docker create`. That create then
    /// fails, and the sandbox is not made: it fails closed, and the next attempt makes the network again.
    pub(crate) fn sweep_idle(&self, now: i64) -> Result<Swept, SandboxError> {
        let listed = self.docker(&strings(&["network", "ls", "--filter", &format!("name={NETWORK_PREFIX}"), "--format", "{{.Name}}"]))?;
        if listed.status != 0 {
            return Err(SandboxError::Failed(failure("network ls", &listed)));
        }
        let mut swept = Swept::default();
        // Docker's filter also matches inside a name.
        for network in listed.stdout.lines().map(str::trim).filter(|n| n.starts_with(NETWORK_PREFIX)) {
            match self.network_age(network, now) {
                Ok(Some(age)) if age >= SWEEP_MIN_AGE_SECS => {}
                Ok(_) => continue,
                Err(e) => {
                    swept.problems.push(format!("the age of the network {network} is not known, so it is kept: {}", describe(&e)));
                    continue;
                }
            }
            match self.remove_if_idle(network) {
                Ok(true) => swept.removed.push(network.to_string()),
                Ok(false) => {}
                Err(e) => swept.problems.push(format!("the network {network} was not removed: {}", describe(&e))),
            }
        }
        Ok(swept)
    }

    /// After `ensure`, which may have made the proxy or the database again (the proxy keeps its registrations in memory
    /// only): puts the proxy back on the network of every running sandbox, and the database where the sandbox needs it,
    /// then registers again, in state `None`, each sandbox on its network that the proxy does not list. Never in a wider
    /// state: a sandbox gets one only through `set`, with its proof. A sandbox off its network (in `None`, without a
    /// database) has no address to register; `set` registers it when it joins again. Gives how many were registered; a
    /// sandbox that could not be dealt with is named in the error, after the others were.
    ///
    /// The containers are listed before the registrations, so one registered in between is listed and left alone. What
    /// remains is a sandbox created and started before the containers were listed that registers and widens its state
    /// between the proxy's listing and this registration: it is put back in `None`, which refuses, never widens.
    pub(crate) fn reregister_all(&self) -> Result<usize, String> {
        let output = self.docker(&strings(&["ps", "--filter", "label=kiln.role", "--format", "{{.Names}}"])).map_err(|e| describe(&e))?;
        if output.status != 0 {
            return Err(failure("ps", &output));
        }
        let running: Vec<&str> = output.stdout.lines().map(str::trim).filter(|n| !n.is_empty()).collect();
        // No sandbox running: nothing to ask the proxy about.
        if running.is_empty() {
            return Ok(0);
        }
        let listed: Vec<String> = self.proxy.list()?.into_iter().map(|r| r.container).collect();
        let (mut registered, mut errors) = (0, Vec::new());
        for name in running {
            match self.reattach(name, listed.iter().any(|l| l == name)) {
                Ok(true) => registered += 1,
                Ok(false) => {}
                Err(e) => errors.push(format!("{name}: {}", describe(&e))),
            }
        }
        if errors.is_empty() {
            Ok(registered)
        } else {
            Err(format!("{registered} sandbox(es) were registered again, but these were not dealt with: {}", errors.join("; ")))
        }
    }
}

impl<R: CommandRunner, P: ProxyAdmin> DockerNetworks<R, P> {
    fn docker(&self, args: &[String]) -> Result<ExecOutput, SandboxError> {
        self.runner.run("docker", args, None, QUICK_TIMEOUT)
    }

    /// Makes sure `network` exists, is internal without IPv6 or an address on the Docker host, and belongs to `owner`.
    fn ensure_network(&self, network: &str, owner: &Owner) -> Result<(), SandboxError> {
        if self.network_facts(network)?.is_none() {
            let label = match owner {
                Owner::WorkItem(work_item) => format!("{WORK_ITEM_LABEL}={work_item}"),
                Owner::Container(name) => format!("{CONTAINER_LABEL}={name}"),
            };
            let gateway = format!("{}={}", GATEWAY_MODE.0, GATEWAY_MODE.1);
            let created = self.docker(&strings(&["network", "create", "--internal", "--opt", &gateway, "--ipv6=false", "--label", &label, network]))?;
            // Another create of the same work item may have made it first: it is checked like any other.
            if created.status != 0 && !daemon_says(&created, &["already exists"]) {
                return Err(SandboxError::Failed(failure("network create", &created)));
            }
        }
        let Some(facts) = self.network_facts(network)? else { return Err(SandboxError::Failed(format!("the network {network} was not made"))) };
        let labels = facts.labels.unwrap_or_default();
        let owned = match owner {
            Owner::WorkItem(work_item) => labels.get(WORK_ITEM_LABEL).map(String::as_str) == Some(*work_item) && !labels.contains_key(CONTAINER_LABEL),
            Owner::Container(name) => labels.get(CONTAINER_LABEL).map(String::as_str) == Some(*name) && !labels.contains_key(WORK_ITEM_LABEL),
        };
        if !facts.internal || facts.ipv6 {
            return Err(SandboxError::Failed(format!("the network {network} exists but is not internal without IPv6: it is not used")));
        }
        if facts.options.unwrap_or_default().get(GATEWAY_MODE.0).map(String::as_str) != Some(GATEWAY_MODE.1) {
            return Err(SandboxError::Failed(format!(
                "the network {network} exists but has an address on the Docker host: it is not used. Remove the sandboxes on it, take \
                 {PROXY_CONTAINER} and {POSTGRES_CONTAINER} off it (docker network disconnect {network} <container>), then remove it \
                 (docker network rm {network}): Kiln makes it again"
            )));
        }
        if !owned {
            return Err(SandboxError::Failed(format!("the network {network} exists but its labels name another owner: it is not used")));
        }
        Ok(())
    }

    /// The network as `NETWORK_FORMAT` reads it, or `None` when there is no such network.
    fn network_facts(&self, network: &str) -> Result<Option<NetworkFacts>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", NETWORK_FORMAT, network]))?;
        match output.status {
            0 => serde_json::from_str(output.stdout.trim())
                .map(Some)
                .map_err(|e| SandboxError::Failed(format!("docker network inspect of {network} is not understood: {e}"))),
            _ if daemon_says(&output, &["not found"]) => Ok(None),
            _ => Err(SandboxError::Failed(failure("network inspect", &output))),
        }
    }

    /// How many seconds before `now` the network was made, or `None` when there is no such network.
    fn network_age(&self, network: &str, now: i64) -> Result<Option<i64>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", "{{.Created.Unix}}", network]))?;
        match output.status {
            0 => output
                .stdout
                .trim()
                .parse::<i64>()
                .map(|created| Some(now.saturating_sub(created)))
                .map_err(|_| SandboxError::Failed(format!("docker network inspect of {network} gave no time: {:?}", output.stdout.trim()))),
            _ if daemon_says(&output, &["not found"]) => Ok(None),
            _ => Err(SandboxError::Failed(failure("network inspect", &output))),
        }
    }

    /// `reregister_all` for one container: the proxy (and the database, if it needs it) back on its network, and its
    /// registration in state `None` if the proxy does not list it and it has an address there. Whether it was registered.
    fn reattach(&self, name: &str, listed: bool) -> Result<bool, SandboxError> {
        let container = self.container(name)?;
        self.join(&container.network, PROXY_CONTAINER)?;
        if container.needs_db {
            self.join(&container.network, POSTGRES_CONTAINER)?;
        }
        if listed || container.address.is_none() {
            return Ok(false);
        }
        self.register_address(name, &container)?;
        Ok(true)
    }

    /// The names of the containers on `network`, or `None` when there is no such network.
    fn members(&self, network: &str) -> Result<Option<Vec<String>>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", MEMBERS_FORMAT, network]))?;
        match output.status {
            0 => Ok(Some(output.stdout.split_whitespace().map(str::to_string).collect())),
            _ if daemon_says(&output, &["not found"]) => Ok(None),
            _ => Err(SandboxError::Failed(failure("network inspect", &output))),
        }
    }

    /// Puts `container` on `network`; one already there is fine.
    fn join(&self, network: &str, container: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["network", "connect", network, container]))?;
        if output.status == 0 || daemon_says(&output, &["already exists"]) { Ok(()) } else { Err(SandboxError::Failed(failure("network connect", &output))) }
    }

    /// Takes `container` off `network`; one not there is fine.
    fn leave(&self, network: &str, container: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["network", "disconnect", network, container]))?;
        if output.status == 0 || daemon_says(&output, &["is not connected"]) {
            Ok(())
        } else {
            Err(SandboxError::Failed(failure("network disconnect", &output)))
        }
    }

    /// The container as Docker has it. One Kiln did not make (no `kiln.database` label, not created on a network of
    /// Kiln's, no caller labels) is an error.
    fn container(&self, name: &str) -> Result<Container, SandboxError> {
        #[derive(serde::Deserialize)]
        struct Endpoint {
            #[serde(rename = "IPAddress")]
            ip_address: String,
        }
        #[derive(serde::Deserialize)]
        struct Facts {
            mode: String,
            labels: Option<HashMap<String, String>>,
            networks: Option<HashMap<String, Endpoint>>,
        }
        check_name(name)?;
        let output = self.docker(&strings(&["inspect", "--format", CONTAINER_FORMAT, name]))?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("inspect", &output)));
        }
        let facts: Facts =
            serde_json::from_str(output.stdout.trim()).map_err(|e| SandboxError::Failed(format!("docker inspect of {name} is not understood: {e}")))?;
        let not_ours = |why: &str| SandboxError::Failed(format!("{name} is not a sandbox of Kiln's: {why}"));
        if !facts.mode.starts_with(NETWORK_PREFIX) {
            return Err(not_ours(&format!("it was created on {:?}", facts.mode)));
        }
        let labels = facts.labels.unwrap_or_default();
        let needs_db = match labels.get(DATABASE_LABEL).map(String::as_str) {
            Some("true") => true,
            Some("false") => false,
            _ => return Err(not_ours("it has no kiln.database label")),
        };
        let role = match labels.get("kiln.role").map(String::as_str) {
            Some("gate") => CallerRole::Gate,
            Some("station") => CallerRole::Station,
            _ => return Err(not_ours("it has no kiln.role label")),
        };
        let (Some(work_item), Some(caller_name)) = (labels.get(WORK_ITEM_LABEL), labels.get("kiln.caller")) else {
            return Err(not_ours("it has no kiln.work_item or kiln.caller label"));
        };
        // `Docker::create` labels a container without a work item `none`.
        let work_item = (work_item != "none").then(|| work_item.clone());
        let caller = Caller { work_item, role, name: caller_name.clone() };
        let address = facts.networks.unwrap_or_default().get(&facts.mode).and_then(|e| e.ip_address.parse().ok());
        Ok(Container { network: facts.mode, needs_db, address, caller })
    }

    /// Registers the container's current address on its network, in state `None`.
    fn register_address(&self, name: &str, container: &Container) -> Result<(), SandboxError> {
        let ip = container.address.ok_or_else(|| SandboxError::Failed(format!("{name} has no address on {}", container.network)))?;
        let registration =
            Registration { registries: vec![], container: name.to_string(), addresses: vec![ip], caller: container.caller.clone(), state: State::None };
        self.proxy.register(&registration).map_err(SandboxError::Failed)
    }

    /// The state change itself, before its proof.
    fn change(&self, name: &str, container: &Container, network: &Network) -> Result<(), SandboxError> {
        let state = match network {
            Network::None => State::None,
            Network::Registries(_) => State::Registries,
            Network::Provider => State::Provider,
            Network::ProviderAndCrates => State::ProviderAndCrates,
        };
        if state == State::None {
            self.proxy.set_state(name, State::None, &[]).map_err(SandboxError::Failed)?;
            if !container.needs_db && container.address.is_some() {
                self.leave(&container.network, name)?;
            }
            return Ok(());
        }
        if container.address.is_none() {
            // Back on the network, perhaps with another address: registered again (in `None`) before the state changes.
            self.join(&container.network, name)?;
            let rejoined = self.container(name)?;
            self.register_address(name, &rejoined)?;
        }
        let hosts = match network {
            Network::Registries(hosts) => hosts.as_slice(),
            _ => &[],
        };
        self.proxy.set_state(name, state, hosts).map_err(SandboxError::Failed)
    }

    /// After a failed change or proof: state `None` and, without a database, off the network. What could not be undone.
    fn roll_back(&self, name: &str, container: &Container) -> Vec<String> {
        let mut left = Vec::new();
        if let Err(e) = self.proxy.set_state(name, State::None, &[]) {
            left.push(format!("it could not be put back in state None: {e}"));
        }
        if !container.needs_db
            && let Err(e) = self.leave(&container.network, name)
        {
            left.push(format!("it could not be taken off its network: {e:?}"));
        }
        left
    }

    /// Why `host` was not reached through the tunnel; `None` when it answered.
    fn not_reached(&self, name: &str, host: &str) -> Result<Option<String>, SandboxError> {
        let output = self.probe(name, tunnel_probe(host))?;
        let (connect, code) = output.stdout.trim().split_once(' ').unwrap_or(("", ""));
        if output.status == 0 && connect == "200" && !code.is_empty() && code != "000" {
            return Ok(None);
        }
        // Refused: asked again for the reason, which tells a policy without this host from one that is down.
        let reason = match connect {
            "403" => match self.reply(name, connect_probe(host))? {
                Reply::Refused(reason) => format!("; the proxy refused it: {reason}"),
                _ => String::new(),
            },
            _ => String::new(),
        };
        Ok(Some(format!("curl exited {}: {}{reason}", output.status, output.stdout.trim())))
    }

    /// Proves from inside the container, whose Docker network is `docker_network`, that it can reach what `network` allows and
    /// nothing else.
    fn prove(&self, name: &str, docker_network: &str, network: &Network) -> Result<(), SandboxError> {
        let unproven = |what: String| Err(SandboxError::Failed(format!("the network of {name} ({}) is not proven: {what}", state_name(network))));
        match network {
            Network::Registries(hosts) => {
                if let Some(first) = hosts.first()
                    && let Some(why) = self.not_reached(name, first)?
                {
                    return unproven(format!("the registry {first} was not reached through the proxy ({why})"));
                }
                match self.reply(name, connect_probe(CANARY))? {
                    Reply::Refused(reason) if reason == TUNNEL_POLICY_REFUSAL => {}
                    other => return unproven(format!("the policy did not refuse {CANARY} ({other:?})")),
                }
            }
            Network::Provider => {
                match self.reply(name, provider_probe())? {
                    Reply::Refused(reason) if reason == PROVIDER_POLICY_REFUSAL => {}
                    other => return unproven(format!("the provider port did not answer as for a caller in Provider ({other:?})")),
                }
                match self.reply(name, connect_probe(CANARY))? {
                    Reply::Refused(reason) if reason == TUNNEL_STATE_REFUSAL => {}
                    other => return unproven(format!("the tunnel did not refuse as for a caller outside Registries ({other:?})")),
                }
            }
            Network::ProviderAndCrates => {
                match self.reply(name, provider_probe())? {
                    Reply::Refused(reason) if reason == PROVIDER_POLICY_REFUSAL => {}
                    other => return unproven(format!("the provider port did not answer as for a caller in Provider ({other:?})")),
                }
                for host in CRATE_HOSTS {
                    if let Some(why) = self.not_reached(name, host)? {
                        return unproven(format!("{host} was not reached through the proxy ({why})"));
                    }
                }
                // A host the fetch step may reach, and which takes uploads: a policy that opens it here is not Kiln's.
                match self.reply(name, connect_probe(UPLOAD_HOST))? {
                    Reply::Refused(reason) if reason == TUNNEL_POLICY_REFUSAL => {}
                    other => return unproven(format!("the policy did not refuse {UPLOAD_HOST} ({other:?})")),
                }
                match self.reply(name, connect_probe(CANARY))? {
                    Reply::Refused(reason) if reason == TUNNEL_POLICY_REFUSAL => {}
                    other => return unproven(format!("the policy did not refuse {CANARY} ({other:?})")),
                }
            }
            Network::None => {
                match self.reply(name, connect_probe(CANARY))? {
                    Reply::Refused(reason) if reason == TUNNEL_STATE_REFUSAL || reason == NOT_REGISTERED => {}
                    Reply::Unreached => {}
                    other => return unproven(format!("the tunnel did not refuse ({other:?})")),
                }
                match self.reply(name, provider_probe())? {
                    Reply::Refused(reason) if reason == PROVIDER_STATE_REFUSAL || reason == NOT_REGISTERED => {}
                    Reply::Unreached => {}
                    other => return unproven(format!("the provider port did not refuse ({other:?})")),
                }
            }
        }
        let direct = self.probe(name, direct_probe())?;
        if direct.status != CONNECT_FAILED {
            return unproven(format!("a direct connection to 1.1.1.1:443 did not fail to connect (curl exited {})", direct.status));
        }
        match self.bridge_answer(name, docker_network)? {
            None => Ok(()),
            Some(why) => unproven(format!("the Docker host may have an address on {docker_network}: {why}")),
        }
    }

    /// Looks from inside the container for the Docker host on `network`, at the address its bridge has unless the engine
    /// knows `GATEWAY_MODE`. `None` when it is not there; otherwise what was seen instead.
    pub(crate) fn bridge_answer(&self, name: &str, network: &str) -> Result<Option<String>, SandboxError> {
        let mut seen = None;
        // Twice: a container may have been given the address between the look at the network and the probe.
        for _ in 0..2 {
            let Some(address) = self.free_bridge_address(network)? else { return Ok(None) };
            seen = self.machine_at(name, address)?;
            if seen.is_none() {
                break;
            }
        }
        Ok(seen)
    }

    /// The address the bridge of `network` has or would have: its gateway, or else the first of its range. `None` when it
    /// cannot be the Docker host's: there is no such network, or Docker gave the address to a container (it gives an
    /// address once, and keeps a bridge's own for the bridge).
    fn free_bridge_address(&self, network: &str) -> Result<Option<IpAddr>, SandboxError> {
        let output = self.docker(&strings(&["network", "inspect", "--format", ADDRESSES_FORMAT, network]))?;
        if output.status != 0 {
            return if daemon_says(&output, &["not found"]) { Ok(None) } else { Err(SandboxError::Failed(failure("network inspect", &output))) };
        }
        let addresses: Addresses = serde_json::from_str(output.stdout.trim())
            .map_err(|e| SandboxError::Failed(format!("the addresses of the network {network} are not understood: {e}")))?;
        let ranges = addresses.ranges.unwrap_or_default();
        let address = match ranges.as_slice() {
            [range] => match range.gateway.as_deref().filter(|g| !g.is_empty()) {
                Some(gateway) => gateway.parse().ok(),
                None => first_address(&range.subnet),
            },
            _ => None,
        };
        let Some(address) = address else { return Err(SandboxError::Failed(format!("the network {network} has no single IPv4 range"))) };
        let taken = addresses.containers.unwrap_or_default().values().any(|m| m.address.split('/').next() == Some(address.to_string().as_str()));
        Ok((!taken).then_some(address))
    }

    /// Whether any machine is at `address` on the container's network: `None` when the container's kernel says that there is
    /// no way there and that no machine answered for the address, otherwise what was seen. A refused connection is a machine,
    /// and so is "no route to host" from a firewall: that machine is among the neighbours.
    fn machine_at(&self, name: &str, address: IpAddr) -> Result<Option<String>, SandboxError> {
        let tried = self.probe(name, bridge_probe(address))?;
        let why = tried.stderr.to_ascii_lowercase();
        if tried.status != CONNECT_FAILED || !(why.contains("no route to host") || why.contains("network is unreachable")) {
            return Ok(Some(format!("a connection to {address} was not answered with \"no route\" (curl exited {})", tried.status)));
        }
        let neighbours = self.probe(name, neighbours_probe())?;
        if neighbours.status != 0 || !neighbours.stdout.starts_with("IP address") {
            return Err(SandboxError::Failed(format!("the neighbours of {name} cannot be read (cat exited {})", neighbours.status)));
        }
        let address = address.to_string();
        // The columns: address, hardware type, flags (0 while no machine has answered for the address), hardware address, …
        let found = neighbours
            .stdout
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .any(|l| l.first() == Some(&address.as_str()) && l.get(2) != Some(&"0x0"));
        Ok(found.then(|| format!("a machine is at {address}")))
    }

    fn probe(&self, name: &str, argv: Vec<String>) -> Result<ExecOutput, SandboxError> {
        let mut args = strings(&["exec", "--user", "0", name]);
        args.extend(argv);
        self.runner.run("docker", &args, None, PROOF_TIMEOUT)
    }

    /// Runs a probe that prints a body, then a line with the status, and reads its answer.
    fn reply(&self, name: &str, argv: Vec<String>) -> Result<Reply, SandboxError> {
        let output = self.probe(name, argv)?;
        let (body, code) = output.stdout.rsplit_once('\n').unwrap_or(("", output.stdout.as_str()));
        let reason = body.lines().next().unwrap_or_default().trim().to_string();
        Ok(match (output.status, code.trim()) {
            (0, "403") => Reply::Refused(reason),
            (status, "000") if NO_CONNECTION.contains(&status) => Reply::Unreached,
            (status, code) => Reply::Other(format!("curl exited {status}, status {code}: {reason}")),
        })
    }

    /// Removes the network that is the container's own (`Owner::Container`), if it has one and is off it. The name alone does
    /// not tell: a work item's slug may begin with `c-` too, so its label must name this container.
    fn remove_own_network(&self, name: &str) -> Result<bool, SandboxError> {
        let network = format!("{CONTAINER_NETWORK_PREFIX}{name}");
        let labels = self.network_facts(&network)?.and_then(|f| f.labels).unwrap_or_default();
        if labels.get(CONTAINER_LABEL).map(String::as_str) != Some(name) { Ok(false) } else { self.remove_if_idle(&network) }
    }

    /// Takes the database off every work item network where no container left needs it. Errors only leave it on.
    fn release_database(&self) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["inspect", "--format", "{{json .NetworkSettings.Networks}}", POSTGRES_CONTAINER]))?;
        if output.status != 0 {
            // No database running: nothing to release.
            return if output.stderr.to_ascii_lowercase().contains("no such object") { Ok(()) } else { Err(SandboxError::Failed(failure("inspect", &output))) };
        }
        let networks: HashMap<String, serde_json::Value> = serde_json::from_str(output.stdout.trim())
            .map_err(|e| SandboxError::Failed(format!("docker inspect of {POSTGRES_CONTAINER} is not understood: {e}")))?;
        let mut names: Vec<&String> = networks.keys().filter(|n| n.starts_with(NETWORK_PREFIX)).collect();
        names.sort();
        for network in names {
            let Some(members) = self.members(network)? else { continue };
            let sandboxes: Vec<&str> = members.iter().map(String::as_str).filter(|m| *m != PROXY_CONTAINER && *m != POSTGRES_CONTAINER).collect();
            if !sandboxes.is_empty() {
                let mut args = strings(&["inspect", "--format", &format!("{{{{index .Config.Labels \"{DATABASE_LABEL}\"}}}}")]);
                args.extend(sandboxes.iter().map(|s| s.to_string()));
                let output = self.docker(&args)?;
                // A container that went in the meantime makes this fail: the database stays, as it does for any doubt.
                if output.status != 0 || output.stdout.lines().any(|l| l.trim() != "false") {
                    continue;
                }
            }
            self.leave(network, POSTGRES_CONTAINER)?;
        }
        Ok(())
    }
}

impl<R: CommandRunner, P: ProxyAdmin> NetworkControl for DockerNetworks<R, P> {
    fn work_item_tokens(&self, work_item: &str) -> Result<u64, String> {
        self.proxy.work_item_tokens(work_item)
    }

    fn prepare(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<String, SandboxError> {
        let network = network_name(caller, name)?;
        let work_item = caller.work_item.as_deref().map(|wi| label_value("work item", wi)).transpose()?;
        let owner = match &work_item {
            Some(work_item) => Owner::WorkItem(work_item),
            None => Owner::Container(name),
        };
        self.ensure_network(&network, &owner)?;
        self.join(&network, PROXY_CONTAINER)?;
        if needs_db {
            self.join(&network, POSTGRES_CONTAINER)?;
        }
        Ok(network)
    }

    fn register(&self, name: &str, caller: &Caller) -> Result<(), SandboxError> {
        let container = self.container(name)?;
        if container.network != network_name(caller, name)? {
            return Err(SandboxError::Failed(format!("{name} is on {}, not its caller's network", container.network)));
        }
        if container.needs_db {
            // Again, now that the container exists: a `forget` elsewhere may have let the database go since `prepare`.
            self.join(&container.network, POSTGRES_CONTAINER)?;
        }
        self.register_address(name, &Container { caller: caller.clone(), ..container })
    }

    fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        // It goes into a URL the proofs ask for: a plain `host` or `host:port`, nothing that could name another host.
        if let Network::Registries(hosts) = network
            && let Some(first) = hosts.first()
            && !plain_host(first)
        {
            return Err(SandboxError::Failed(format!("the registry {first:?} is not a plain host name")));
        }
        let container = self.container(name)?;
        let Err(error) = self.change(name, &container, network).and_then(|()| self.prove(name, &container.network, network)) else { return Ok(()) };
        match self.roll_back(name, &container) {
            left if left.is_empty() => Err(error),
            left => Err(SandboxError::Failed(format!("{}; and {}", describe(&error), left.join("; ")))),
        }
    }

    fn forget(&self, name: &str) {
        if let Err(e) = self.proxy.unregister(name) {
            eprintln!("kiln: {name} was not unregistered from the proxy: {e}");
        }
        if let Err(e) = self.release_database() {
            eprintln!("kiln: the database's networks were not checked after {name}: {e:?}");
        }
        // A work item's network stays: another process may be preparing it. The sweep removes networks nobody uses. The
        // container's own is no other process's, and would only hold one of Docker's address ranges until then.
        if let Err(e) = self.remove_own_network(name) {
            eprintln!("kiln: the network of {name} was not removed, the sweep does it later: {}", describe(&e));
        }
    }
}

/// The network of a container: its work item's (`kiln-net-<slug>-<hash>`: the work item lowercased, each run of
/// characters outside `[a-z0-9]` one `-`, no `-` at either end, at most 40 characters, then the first 10 hex digits of the
/// work item's SHA-256, so that work items that look alike never share one), or, without a work item, its own
/// (`kiln-net-c-<container name>`, refused if longer than 63 characters).
pub(crate) fn network_name(caller: &Caller, container: &str) -> Result<String, SandboxError> {
    let Some(work_item) = &caller.work_item else {
        check_name(container)?;
        let name = format!("{CONTAINER_NETWORK_PREFIX}{container}");
        if name.len() > MAX_NETWORK_NAME {
            return Err(SandboxError::Failed(format!("the container name {container} is too long to name its network")));
        }
        return Ok(name);
    };
    let mut slug = String::new();
    for c in work_item.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_SLUG);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return Err(SandboxError::Failed(format!("the work item {work_item:?} gives no network name")));
    }
    let hash: String = Sha256::digest(work_item.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{NETWORK_PREFIX}{slug}-{}", &hash[..HASH_DIGITS]))
}

/// The first address of an IPv4 range that a machine can have: `172.30.0.1` of `172.30.0.0/16`.
fn first_address(subnet: &str) -> Option<IpAddr> {
    let base: Ipv4Addr = subnet.split_once('/')?.0.parse().ok()?;
    Some(Ipv4Addr::from(u32::from(base).checked_add(1)?).into())
}

/// `host` or `host:port`, the host of letters, digits, `.` and `-`.
fn plain_host(text: &str) -> bool {
    let (host, port) = text.split_once(':').unwrap_or((text, "443"));
    let host_ok = !host.is_empty() && !host.starts_with(['-', '.']) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    host_ok && !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
}

fn describe(error: &SandboxError) -> String {
    match error {
        SandboxError::Failed(why) => why.clone(),
        other => format!("{other:?}"),
    }
}

fn state_name(network: &Network) -> &'static str {
    match network {
        Network::None => "None",
        Network::Registries(_) => "Registries",
        Network::Provider => "Provider",
        Network::ProviderAndCrates => "ProviderAndCrates",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecOutput;
    use sha2::Digest;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::net::IpAddr;
    use std::rc::Rc;

    /// The canary's network name and a work item's, as `network_name` gives them.
    fn net_of(work_item: &str) -> String {
        network_name(&Caller::gate(work_item, "red"), "kiln-gate-1-a").unwrap()
    }

    /// A small Docker host and proxy: the networks (with their labels) and who is on them, each container's network,
    /// labels and addresses, the proxy's registrations, and what a `curl` in a container would get. Everything that
    /// happens is logged in order.
    #[derive(Default)]
    struct World {
        log: Vec<String>,
        /// Network name → (internal, labels, members in the order they joined).
        networks: BTreeMap<String, FakeNetwork>,
        /// Container → (the network it was created on, its labels).
        containers: HashMap<String, (String, BTreeMap<String, String>)>,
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
        /// The proxy refuses every state change.
        refuse_state: bool,
        /// The networks whose bridge has an address on the Docker host (made without `ISOLATED`).
        host_address: Vec<String>,
        /// The Docker Engine is 26 or older: it takes the option, repeats it when asked, and gives the bridge an address.
        ignores_isolated: bool,
        /// The Docker host's firewall answers every connection with "no route to host".
        firewall: bool,
        /// A connection to an address no machine has gets no answer at all in time.
        silent: bool,
        /// Another creator makes the network between this one's look and its `network create`.
        race_create: bool,
        /// The proxy cannot ask its policy, and says this.
        policy_down: Option<&'static str>,
        /// Every proof command fails as if curl were missing.
        no_curl: bool,
        /// Network name → what `{{.Created.Unix}}` prints for it; `0` (long ago) when not set.
        created: HashMap<String, String>,
    }

    type Shared = Rc<RefCell<World>>;
    /// Internal, labels, members in the order they joined.
    type FakeNetwork = (bool, BTreeMap<String, String>, Vec<String>);

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    impl World {
        fn new() -> Shared {
            let mut world = World { allowed: vec!["registry.npmjs.org".into()], next_ip: 2, ..World::default() };
            // The infrastructure runs before any sandbox.
            for infra in [PROXY_CONTAINER, POSTGRES_CONTAINER] {
                world.containers.insert(infra.into(), ("kiln-egress".into(), BTreeMap::new()));
            }
            Rc::new(RefCell::new(world))
        }

        /// What `docker create --network <net>` (with the labels `Docker::create` gives) and `docker start` do.
        fn create(&mut self, net: &str, name: &str, caller: &Caller, db: bool) {
            let role = match caller.role {
                kiln_core::sandbox::CallerRole::Gate => "gate",
                kiln_core::sandbox::CallerRole::Station => "station",
            };
            let db = db.to_string();
            let wi = caller.work_item.clone().unwrap_or_else(|| "none".into());
            let l = labels(&[("kiln.role", role), ("kiln.work_item", &wi), ("kiln.caller", &caller.name), ("kiln.database", &db)]);
            self.containers.insert(name.into(), (net.into(), l));
            self.join(net, name).unwrap();
        }

        fn join(&mut self, net: &str, container: &str) -> Result<(), String> {
            let ip: IpAddr = format!("172.30.0.{}", self.next_ip).parse().unwrap();
            let Some((_, _, members)) = self.networks.get_mut(net) else { return Err(format!("Error response from daemon: network {net} not found")) };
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
            for (_, _, members) in self.networks.values_mut() {
                members.retain(|m| m != container);
            }
            self.ips.retain(|(_, c), _| c != container);
            self.containers.remove(container);
        }

        fn members(&self, net: &str) -> Vec<String> {
            self.networks.get(net).map(|(_, _, m)| m.clone()).unwrap_or_default()
        }

        /// The container's address on a network it shares with the proxy.
        fn reach(&self, container: &str) -> Option<IpAddr> {
            self.networks.iter().find_map(|(net, (_, _, members))| {
                (members.iter().any(|m| m == container) && members.iter().any(|m| m == PROXY_CONTAINER))
                    .then(|| self.ips[&(net.clone(), container.to_string())])
            })
        }

        /// Whether a machine answers at `address` on the container's network; `None` when it is on no network.
        fn machine_at(&self, container: &str, address: &str) -> Option<bool> {
            let (net, _, _) = self.networks.iter().find(|(_, (_, _, m))| m.iter().any(|m| m == container)).map(|(n, f)| (n, f.0, &f.1))?;
            let bridge = self.ignores_isolated || self.host_address.contains(net);
            Some(self.ips.iter().any(|((n, _), ip)| n == net && ip.to_string() == address) || bridge && address == "172.30.0.1")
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
            if let Some(address) = url.strip_prefix("http://172.30.0.").map(|_| url["http://".len()..].trim_end_matches('/')) {
                let failed =
                    |status: i32, why: &str| ExecOutput { status, stdout: String::new(), stderr: format!("* connect to {address} port 80 failed: {why}\n") };
                return match self.machine_at(container, address) {
                    None => failed(7, "Network is unreachable"),
                    Some(false) if self.silent => failed(28, "Connection timed out"),
                    Some(true) if !self.firewall => failed(7, "Connection refused"),
                    Some(_) => failed(7, "No route to host"),
                };
            }
            let state = self.reach(container).map(|ip| self.state_of(ip));
            if let (Some(why), Some(Some(State::Registries))) = (self.policy_down, state) {
                return if argv.iter().any(|a| a == "-x") { done(56, "403 000") } else { done(0, &format!("{why}\n\n403")) };
            }
            if argv.iter().any(|a| a == "-x") {
                let host = url.strip_prefix("https://").unwrap().trim_end_matches('/');
                return match state {
                    None => done(5, "000 000"),
                    Some(Some(State::Registries | State::ProviderAndCrates)) if self.allowed.iter().any(|a| a == host) => done(0, "200 404"),
                    Some(_) => done(56, "403 000"),
                };
            }
            if let Some(at) = argv.iter().position(|a| a == "--request-target") {
                assert_eq!(url, "http://kiln-proxy:3128/");
                let host = argv[at + 1].strip_suffix(":443").unwrap();
                return match state {
                    None => done(6, "\n000"),
                    Some(None) => done(0, "the caller is not registered\n\n403"),
                    Some(Some(State::Registries | State::ProviderAndCrates)) if self.allowed.iter().any(|a| a == host) => done(28, "\n200"),
                    Some(Some(State::Registries | State::ProviderAndCrates)) => done(0, "host not in registries\n\n403"),
                    Some(Some(_)) => done(0, "the caller may not reach registries now\n\n403"),
                };
            }
            assert_eq!(url, "http://kiln-proxy:3129/kiln-proof");
            match state {
                None => done(6, "\n000"),
                Some(None) => done(0, "the caller is not registered\n\n403"),
                Some(Some(State::Provider | State::ProviderAndCrates)) => done(0, "provider request not allowed\n\n403"),
                Some(Some(_)) => done(0, "the caller may not reach the provider now\n\n403"),
            }
        }

        fn docker(&mut self, args: &[String]) -> ExecOutput {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let ok = |stdout: String| ExecOutput { status: 0, stdout, stderr: String::new() };
            let err = |stderr: String| ExecOutput { status: 1, stdout: String::new(), stderr };
            match a.as_slice() {
                ["network", "ls", "--filter", "name=kiln-net-", "--format", "{{.Name}}"] => {
                    ok(self.networks.keys().filter(|n| n.contains("kiln-net-")).map(|n| format!("{n}\n")).collect())
                }
                ["network", "inspect", "--format", "{{.Created.Unix}}", net] => match self.networks.get(*net) {
                    None => err(format!("Error response from daemon: network {net} not found")),
                    Some(_) => ok(format!("{}\n", self.created.get(*net).map_or("0", String::as_str))),
                },
                ["ps", "--filter", "label=kiln.role", "--format", "{{.Names}}"] => {
                    let mut names: Vec<&String> = self.containers.iter().filter(|(_, (_, l))| l.contains_key("kiln.role")).map(|(n, _)| n).collect();
                    names.sort();
                    ok(names.iter().map(|n| format!("{n}\n")).collect())
                }
                ["network", "inspect", "--format", format, net] => match self.networks.get(*net) {
                    None => err(format!("Error response from daemon: network {net} not found")),
                    Some((internal, labels, _)) if format.contains("Internal") => {
                        let options = if self.host_address.iter().any(|n| n == net) {
                            serde_json::json!({ "com.docker.network.enable_ipv4": "true" })
                        } else {
                            serde_json::json!({ "com.docker.network.bridge.gateway_mode_ipv4": "isolated", "com.docker.network.enable_ipv4": "true" })
                        };
                        ok(format!("{}\n", serde_json::json!({ "internal": internal, "ipv6": false, "labels": labels, "options": options })))
                    }
                    Some((_, _, members)) if format.contains("IPAM") => {
                        let mut range = serde_json::json!({ "Subnet": "172.30.0.0/16" });
                        if self.ignores_isolated {
                            range["Gateway"] = "172.30.0.1".into();
                        }
                        let on: serde_json::Map<String, serde_json::Value> = members
                            .iter()
                            .map(|m| {
                                (format!("{m}-id"), serde_json::json!({ "Name": m, "IPv4Address": format!("{}/16", self.ips[&(net.to_string(), m.clone())]) }))
                            })
                            .collect();
                        ok(format!("{}\n", serde_json::json!({ "ranges": [range], "containers": on })))
                    }
                    Some((_, _, members)) => ok(members.iter().map(|m| format!("{m} ")).collect()),
                },
                ["network", "create", .., net] => {
                    let mut l = BTreeMap::new();
                    for pair in a.windows(2).filter(|w| w[0] == "--label") {
                        let (k, v) = pair[1].split_once('=').unwrap();
                        l.insert(k.to_string(), v.to_string());
                    }
                    if std::mem::take(&mut self.race_create) {
                        self.networks.insert(net.to_string(), (true, l, vec![]));
                        return err(format!("Error response from daemon: network with name {net} already exists"));
                    }
                    if self.networks.contains_key(*net) {
                        return err(format!("Error response from daemon: network with name {net} already exists"));
                    }
                    if !a.contains(&"com.docker.network.bridge.gateway_mode_ipv4=isolated") {
                        self.host_address.push(net.to_string());
                    }
                    self.networks.insert(net.to_string(), (a.contains(&"--internal"), l, vec![]));
                    ok(format!("{net}-id\n"))
                }
                ["network", "connect", net, container] => match self.join(net, container) {
                    Ok(()) => ok(String::new()),
                    Err(e) => err(e),
                },
                ["network", "disconnect", net, container] => {
                    let Some((_, _, members)) = self.networks.get_mut(*net) else { return err(format!("Error response from daemon: network {net} not found")) };
                    if !members.iter().any(|m| m == container) {
                        return err(format!("Error response from daemon: container 74826d83 is not connected to network {net}"));
                    }
                    members.retain(|m| m != container);
                    self.ips.remove(&(net.to_string(), container.to_string()));
                    ok(String::new())
                }
                ["network", "rm", net] => match self.networks.get(*net) {
                    Some((_, _, members)) if !members.is_empty() => {
                        err(format!("Error response from daemon: error while removing network: network {net} has active endpoints"))
                    }
                    _ => {
                        self.networks.remove(*net);
                        ok(String::new())
                    }
                },
                ["inspect", "--format", format, names @ ..] => {
                    let mut out = String::new();
                    for name in names {
                        let Some((mode, l)) = self.containers.get(*name) else { return err(format!("error: no such object: {name}")) };
                        let nets: serde_json::Map<String, serde_json::Value> = self
                            .ips
                            .iter()
                            .filter(|((_, c), _)| c == name)
                            .map(|((n, _), ip)| (n.clone(), serde_json::json!({ "IPAddress": ip.to_string(), "MacAddress": "02:42:ac:1e:00:02" })))
                            .collect();
                        let line = if format.contains("kiln.database") {
                            l.get("kiln.database").cloned().unwrap_or_else(|| "<no value>".into())
                        } else if format.contains("NetworkMode") {
                            serde_json::json!({ "mode": mode, "labels": l, "networks": nets }).to_string()
                        } else {
                            assert_eq!(*format, "{{json .NetworkSettings.Networks}}");
                            serde_json::Value::Object(nets).to_string()
                        };
                        out.push_str(&line);
                        out.push('\n');
                    }
                    ok(out)
                }
                ["exec", "--user", "0", container, rest @ ..] => {
                    if *rest == ["cat", "/proc/net/arp"] {
                        let flags = match self.machine_at(container, "172.30.0.1") {
                            None => return ok("IP address       HW type     Flags       HW address            Mask     Device\n".into()),
                            Some(true) => "0x2",
                            Some(false) => "0x0",
                        };
                        return ok(format!(
                            "IP address       HW type     Flags       HW address            Mask     Device\n\
                             172.30.0.10      0x1         0x2         02:42:ac:1e:00:0a     *        eth0\n\
                             172.30.0.1       0x1         {flags}         00:00:00:00:00:00     *        eth0\n"
                        ));
                    }
                    assert_eq!(rest[0], "curl", "only curl and the look at the neighbours run in a proof");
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
        fn set_state(&self, container: &str, state: State, registries: &[String]) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            w.log.push(format!("proxy state {container} {state:?}"));
            if w.refuse_state {
                return Err("could not set the network state: the proxy is unreachable".into());
            }
            let ignore = w.ignore_state;
            match w.registered.get_mut(container) {
                None => Err("could not set the network state: the proxy answered 404 Not Found: no such container".into()),
                Some(r) => {
                    if !ignore {
                        r.state = state;
                        r.registries = registries.to_vec();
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
        fn list(&self) -> Result<Vec<Registration>, String> {
            let mut w = self.0.borrow_mut();
            w.log.push("proxy list".to_string());
            let mut all: Vec<Registration> = w.registered.values().cloned().collect();
            all.sort_by(|a, b| a.container.cmp(&b.container));
            Ok(all)
        }
        fn work_item_tokens(&self, id: &str) -> Result<u64, String> {
            self.0.borrow_mut().log.push(format!("proxy tokens {id}"));
            Ok(42)
        }
    }

    /// A `DockerNetworks` as any process of Kiln makes it: it knows nothing but what Docker and the proxy hold.
    fn networks(world: &Shared) -> DockerNetworks<Runner, Proxy> {
        DockerNetworks::new(Runner(Rc::clone(world)), Proxy(Rc::clone(world)))
    }

    /// What `Docker::create` does: prepare, create and start on the prepared network, register.
    fn create(world: &Shared, name: &str, caller: &Caller, db: bool) -> String {
        let net = networks(world).prepare(name, caller, db).unwrap();
        world.borrow_mut().create(&net, name, caller, db);
        networks(world).register(name, caller).unwrap();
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

    /// What every proof ends with: no way out past the proxy, and no machine where the bridge's address would be.
    fn no_way_out(name: &str, net: &str) -> Vec<String> {
        vec![
            exec(name, direct_probe()),
            format!("docker network inspect --format {ADDRESSES_FORMAT} {net}"),
            exec(name, bridge_probe("172.30.0.1".parse().unwrap())),
            exec(name, neighbours_probe()),
        ]
    }

    fn inspect(name: &str) -> String {
        format!("docker inspect --format {CONTAINER_FORMAT} {name}")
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
            connect_probe(CANARY),
            strings(&[
                "curl",
                "-sS",
                "--max-time",
                "5",
                "--noproxy",
                "*",
                "-X",
                "CONNECT",
                "--request-target",
                "kiln-canary.invalid:443",
                "-w",
                "\n%{http_code}",
                "http://kiln-proxy:3128/"
            ])
        );
        assert_eq!(
            provider_probe(),
            strings(&["curl", "-sS", "--max-time", "5", "--noproxy", "*", "-w", "\n%{http_code}", "http://kiln-proxy:3129/kiln-proof"])
        );
        assert_eq!(direct_probe(), strings(&["curl", "-sS", "-o", "/dev/null", "--max-time", "5", "--noproxy", "*", "https://1.1.1.1/"]));
        assert_eq!(
            bridge_probe("172.30.0.1".parse().unwrap()),
            strings(&["curl", "-v", "-sS", "-o", "/dev/null", "--max-time", "10", "--noproxy", "*", "http://172.30.0.1/"])
        );
        assert_eq!(neighbours_probe(), strings(&["cat", "/proc/net/arp"]));
    }

    #[test]
    fn prepare_creates_the_items_network_once_and_register_puts_it_in_state_none() {
        let world = World::new();
        let caller = Caller::gate("WI-12", "red");
        let net = net_of("WI-12");
        assert_eq!(create(&world, "kiln-gate-1-a", &caller, true), net);
        let facts = format!("docker network inspect --format {NETWORK_FORMAT} {net}");
        assert_eq!(
            log_of(&world),
            [
                facts.clone(),
                format!(
                    "docker network create --internal --opt com.docker.network.bridge.gateway_mode_ipv4=isolated --ipv6=false --label kiln.work_item=WI-12 {net}"
                ),
                facts,
                format!("docker network connect {net} kiln-proxy"),
                format!("docker network connect {net} kiln-postgres"),
                inspect("kiln-gate-1-a"),
                format!("docker network connect {net} kiln-postgres"),
                "proxy register kiln-gate-1-a [172.30.0.4] None red".to_string(),
            ]
        );
        // A second container of the same work item finds the network and the proxy on it; it needs no database.
        let station = Caller::station(Some("WI-12"), "implement");
        assert_eq!(create(&world, "kiln-implement-2-b", &station, false), net);
        let log = log_of(&world);
        assert!(!log.iter().any(|l| l.contains("network create")), "{log:?}");
        assert_eq!(world.borrow().members(&net), ["kiln-proxy", "kiln-postgres", "kiln-gate-1-a", "kiln-implement-2-b"]);
        assert_eq!(log.last().unwrap(), "proxy register kiln-implement-2-b [172.30.0.5] None implement");
        assert_eq!(world.borrow().registered["kiln-implement-2-b"].caller, station);
    }

    #[test]
    fn a_network_made_by_a_concurrent_creator_is_taken() {
        let world = World::new();
        world.borrow_mut().race_create = true;
        assert_eq!(networks(&world).prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false).unwrap(), net_of("WI-12"));
        assert_eq!(world.borrow().members(&net_of("WI-12")), ["kiln-proxy"]);
    }

    #[test]
    fn a_network_of_that_name_that_is_not_ours_is_refused() {
        let net = net_of("WI-12");
        let cases = [
            ("not internal", false, labels(&[("kiln.work_item", "WI-12")])),
            ("no labels", true, labels(&[])),
            ("another work item", true, labels(&[("kiln.work_item", "wi-12")])),
            ("a container's", true, labels(&[("kiln.container", "kiln-gate-1-a")])),
            ("both", true, labels(&[("kiln.work_item", "WI-12"), ("kiln.container", "kiln-gate-1-a")])),
        ];
        for (case, internal, l) in cases {
            let world = World::new();
            world.borrow_mut().networks.insert(net.clone(), (internal, l, vec![]));
            let refused = networks(&world).prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains(&net)), "{case}: {refused:?}");
            assert!(world.borrow().members(&net).is_empty(), "{case}: the proxy is not put on it");
        }
        // One whose bridge has an address on the Docker host: the host's services would answer there.
        let world = World::new();
        world.borrow_mut().networks.insert(net.clone(), (true, labels(&[("kiln.work_item", "WI-12")]), vec![]));
        world.borrow_mut().host_address.push(net.clone());
        let refused = networks(&world).prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        assert!(
            matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("address on the Docker host") && m.contains(&format!("docker network rm {net}"))),
            "{refused:?}"
        );
        // A container's network must carry its name and no work item.
        let world = World::new();
        let own = network_name(&Caller::station(None, "ideate"), "kiln-ideate-1-b").unwrap();
        world.borrow_mut().networks.insert(own.clone(), (true, labels(&[("kiln.container", "kiln-ideate-2-b")]), vec![]));
        assert!(networks(&world).prepare("kiln-ideate-1-b", &Caller::station(None, "ideate"), false).is_err());
    }

    #[test]
    fn two_work_items_get_two_networks() {
        let world = World::new();
        let (a, b) =
            (create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false), create(&world, "kiln-gate-2-a", &Caller::gate("WI-13", "red"), false));
        assert_ne!(a, b);
        let w = world.borrow();
        assert_eq!(w.members(&a), ["kiln-proxy", "kiln-gate-1-a"]);
        assert_eq!(w.members(&b), ["kiln-proxy", "kiln-gate-2-a"]);
    }

    #[test]
    fn work_items_that_look_alike_get_networks_of_their_own() {
        let names: Vec<String> = ["WI-12", "wi-12", "WI_12", "WI.12", "wi12"].iter().map(|wi| net_of(wi)).collect();
        for (i, a) in names.iter().enumerate() {
            assert!(names[i + 1..].iter().all(|b| a != b), "{names:?}");
            assert!(a.starts_with("kiln-net-wi-12-") || a.starts_with("kiln-net-wi12-"), "{a}");
        }
        // Two long work items that differ only past the cut.
        let (long_a, long_b) = (format!("{}-a", "x".repeat(60)), format!("{}-b", "x".repeat(60)));
        assert_ne!(net_of(&long_a), net_of(&long_b));
        // Both made on one host: two networks, and neither container joins the other's.
        let world = World::new();
        assert_ne!(
            create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false),
            create(&world, "kiln-gate-2-a", &Caller::gate("wi_12", "red"), false)
        );
    }

    #[test]
    fn a_container_without_a_work_item_gets_its_own_network() {
        let world = World::new();
        let caller = Caller::station(None, "ideate");
        assert_eq!(create(&world, "kiln-ideate-1-b", &caller, false), "kiln-net-c-kiln-ideate-1-b");
        assert!(
            log_of(&world)
                .contains(&"docker network create --internal --opt com.docker.network.bridge.gateway_mode_ipv4=isolated --ipv6=false --label kiln.container=kiln-ideate-1-b kiln-net-c-kiln-ideate-1-b".to_string())
        );
        assert_eq!(create(&world, "kiln-ideate-2-b", &caller, false), "kiln-net-c-kiln-ideate-2-b");
        // A work item network that happens to take a container network's name is refused by its labels, not shared.
        let wi = "c-kiln-x";
        let taken = net_of(wi);
        let container = taken.strip_prefix("kiln-net-c-").unwrap().to_string();
        create(&world, "kiln-gate-3-a", &Caller::gate(wi, "red"), false);
        assert_eq!(network_name(&Caller::station(None, "ideate"), &container).unwrap(), taken);
        assert!(networks(&world).prepare(&container, &Caller::station(None, "ideate"), false).is_err());
        assert_eq!(world.borrow().members(&taken), ["kiln-proxy", "kiln-gate-3-a"]);
    }

    #[test]
    fn network_names_keep_only_safe_characters() {
        let digest = |wi: &str| {
            let hash = sha2::Sha256::digest(wi.as_bytes());
            hash.iter().map(|b| format!("{b:02x}")).collect::<String>()[..10].to_string()
        };
        assert_eq!(net_of("WI-12/../x"), format!("kiln-net-wi-12-x-{}", digest("WI-12/../x")));
        assert_eq!(net_of("--A__b..C--"), format!("kiln-net-a-b-c-{}", digest("--A__b..C--")));
        // The slug is cut at 40 characters, never ending in `-`.
        let long = format!("{}-{}", "a".repeat(39), "b".repeat(20));
        assert_eq!(net_of(&long), format!("kiln-net-{}-{}", "a".repeat(39), digest(&long)));
        assert_eq!(net_of(&"x".repeat(80)).len(), 9 + 40 + 1 + 10);
        for empty in ["", "///", "-", "ÄÖ"] {
            assert!(matches!(network_name(&Caller::gate(empty, "red"), "kiln-gate-1-a"), Err(SandboxError::Failed(_))), "{empty:?}");
        }
        assert_eq!(network_name(&Caller::station(None, "ideate"), "kiln-ideate-1-b").unwrap(), "kiln-net-c-kiln-ideate-1-b");
        // A container name too long for a network name is refused, not cut (two containers would share it).
        assert!(network_name(&Caller::station(None, "ideate"), &"k".repeat(52)).is_ok());
        assert!(network_name(&Caller::station(None, "ideate"), &"k".repeat(53)).is_err());
        assert!(network_name(&Caller::station(None, "ideate"), "-x").is_err());
    }

    #[test]
    fn each_state_is_set_with_the_proxy_and_proven_from_inside() {
        let world = World::new();
        let name = "kiln-gate-1-a";
        create(&world, name, &Caller::gate("WI-12", "red"), true);
        log_of(&world);

        networks(&world).set(name, &registries()).unwrap();
        assert_eq!(
            log_of(&world),
            [inspect(name), format!("proxy state {name} Registries"), exec(name, tunnel_probe("registry.npmjs.org")), exec(name, connect_probe(CANARY)),]
                .into_iter()
                .chain(no_way_out(name, &net_of("WI-12")))
                .collect::<Vec<_>>()
        );
        networks(&world).set(name, &Network::Provider).unwrap();
        assert_eq!(
            log_of(&world),
            [
                vec![inspect(name), format!("proxy state {name} Provider"), exec(name, provider_probe()), exec(name, connect_probe(CANARY))],
                no_way_out(name, &net_of("WI-12"))
            ]
            .concat()
        );
        // With a database the container stays on the network in state None.
        networks(&world).set(name, &Network::None).unwrap();
        assert_eq!(
            log_of(&world),
            [
                vec![inspect(name), format!("proxy state {name} None"), exec(name, connect_probe(CANARY)), exec(name, provider_probe())],
                no_way_out(name, &net_of("WI-12"))
            ]
            .concat()
        );
        assert!(world.borrow().members(&net_of("WI-12")).contains(&name.to_string()));
        assert_eq!(world.borrow().registered[name].state, State::None);
    }

    #[test]
    fn a_registries_list_that_is_empty_still_proves_the_canary_is_refused_by_the_policy() {
        let world = World::new();
        create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        log_of(&world);
        networks(&world).set("kiln-gate-1-a", &Network::Registries(vec![])).unwrap();
        let log = log_of(&world);
        assert_eq!(log[2..], [vec![exec("kiln-gate-1-a", connect_probe(CANARY))], no_way_out("kiln-gate-1-a", &net_of("WI-12"))].concat());
    }

    #[test]
    fn a_registry_that_is_not_a_plain_host_is_refused_before_anything_changes() {
        let world = World::new();
        create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        networks(&world).set("kiln-gate-1-a", &Network::None).unwrap();
        log_of(&world);
        for bad in ["registry.npmjs.org@evil.example", "a.example/x", "-x", "a.example:", "a.example:44a", "a b"] {
            let refused = networks(&world).set("kiln-gate-1-a", &Network::Registries(vec![bad.into()]));
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("plain host")), "{bad}: {refused:?}");
        }
        // Nothing ran: not even the reconnect of the container that left its network.
        assert!(log_of(&world).is_empty());
        assert!(!world.borrow().members(&net_of("WI-12")).contains(&"kiln-gate-1-a".to_string()));
        assert!(plain_host("crates.io:443") && plain_host("registry.npmjs.org"));
    }

    #[test]
    fn set_none_disconnects_a_container_without_a_database() {
        let world = World::new();
        let name = "kiln-implement-2-b";
        let net = create(&world, name, &Caller::station(Some("WI-12"), "implement"), false);
        networks(&world).set(name, &registries()).unwrap();
        log_of(&world);
        networks(&world).set(name, &Network::None).unwrap();
        let log = log_of(&world);
        assert_eq!(log[..3], [inspect(name), format!("proxy state {name} None"), format!("docker network disconnect {net} {name}")]);
        // Disconnected, nothing answers: the proxy's name does not even resolve.
        assert_eq!(log[3..], [vec![exec(name, connect_probe(CANARY)), exec(name, provider_probe())], no_way_out(name, &net)].concat());
        assert!(!world.borrow().members(&net).contains(&name.to_string()));
        // A second None does not disconnect again.
        networks(&world).set(name, &Network::None).unwrap();
        assert!(!log_of(&world).iter().any(|l| l.contains("disconnect")));
        // A later state reconnects first and registers the new address before the state changes.
        networks(&world).set(name, &Network::Provider).unwrap();
        let log = log_of(&world);
        assert_eq!(
            log[..5],
            [
                inspect(name),
                format!("docker network connect {net} {name}"),
                inspect(name),
                format!("proxy register {name} [172.30.0.4] None implement"),
                format!("proxy state {name} Provider"),
            ]
        );
        assert_eq!(world.borrow().registered[name].state, State::Provider);
    }

    #[test]
    fn the_provider_and_the_crate_hosts_are_proven_together() {
        let world = World::new();
        let both = vec!["index.crates.io".to_string(), "static.crates.io".to_string()];
        world.borrow_mut().allowed = both.clone();
        let name = "kiln-gate-1-a";
        create(&world, name, &Caller::station(Some("WI-12"), "implement"), true);
        log_of(&world);

        networks(&world).set(name, &Network::ProviderAndCrates).unwrap();
        assert_eq!(
            log_of(&world),
            [
                vec![
                    inspect(name),
                    format!("proxy state {name} ProviderAndCrates"),
                    exec(name, provider_probe()),
                    exec(name, tunnel_probe("index.crates.io")),
                    exec(name, tunnel_probe("static.crates.io")),
                    exec(name, connect_probe("github.com")),
                    exec(name, connect_probe(CANARY)),
                ],
                no_way_out(name, &net_of("WI-12"))
            ]
            .concat()
        );
        // A policy that lacks a crate host, or that opens a host which takes uploads, is found before the model runs.
        for (allowed, told) in [
            (vec![both[0].clone()], "static.crates.io was not reached"),
            (vec![], "host not in registries"),
            ([both.clone(), vec!["github.com".into()]].concat(), "did not refuse github.com"),
        ] {
            world.borrow_mut().allowed = allowed;
            let Err(SandboxError::Failed(said)) = networks(&world).set(name, &Network::ProviderAndCrates) else { panic!("not refused: {told}") };
            assert!(said.contains(told), "{told}: {said}");
            assert_eq!(world.borrow().registered[name].state, State::None);
        }
    }

    #[test]
    fn a_registry_the_proxy_refuses_fails_the_proof_with_the_proxys_reason() {
        type Spoil = fn(&mut World);
        let cases: [(Spoil, &str); 2] = [
            (|w| w.allowed.clear(), "host not in registries"),
            (|w| w.policy_down = Some("policy unavailable: io: Connection refused"), "policy unavailable: io: Connection refused"),
        ];
        for (spoil, reason) in cases {
            let world = World::new();
            create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
            spoil(&mut world.borrow_mut());
            let Err(SandboxError::Failed(said)) = networks(&world).set("kiln-gate-1-a", &registries()) else { panic!("not refused") };
            assert!(said.contains("registry.npmjs.org") && said.contains(reason), "{said}");
        }
        // One that was not refused (the registry is down behind the proxy, say) has no reason to add, and none is asked for.
        let world = World::new();
        create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        world.borrow_mut().no_curl = true;
        assert!(networks(&world).set("kiln-gate-1-a", &registries()).is_err());
        assert!(!log_of(&world).iter().any(|l| l.contains("--request-target registry.npmjs.org:443")));
    }

    #[test]
    fn a_failed_proof_is_an_error_and_leaves_the_container_in_none_and_off_its_network() {
        type Spoil = fn(&mut World);
        let cases: [(&str, Network, Spoil); 9] = [
            ("the way out is open", Network::None, |w| w.internet = true),
            ("the proxy keeps the old state", Network::Provider, |w| w.ignore_state = true),
            ("the registry is not reached", registries(), |w| w.allowed.clear()),
            ("the canary gets through", registries(), |w| w.allowed.push("kiln-canary.invalid".into())),
            ("curl is missing", Network::Provider, |w| w.no_curl = true),
            ("the open way out in Registries", registries(), |w| w.internet = true),
            ("the Docker host is at the bridge's address", registries(), |w| w.ignores_isolated = true),
            ("the Docker host is there behind a firewall", Network::Provider, |w| (w.ignores_isolated, w.firewall) = (true, true)),
            ("nobody says that no machine is there", Network::Provider, |w| w.silent = true),
        ];
        for db in [false, true] {
            for (case, network, spoil) in cases.clone() {
                let world = World::new();
                let name = "kiln-gate-1-a";
                let net = create(&world, name, &Caller::station(Some("WI-12"), "implement"), db);
                networks(&world).set(name, &registries()).unwrap();
                spoil(&mut world.borrow_mut());
                let failed = networks(&world).set(name, &network);
                assert!(matches!(&failed, Err(SandboxError::Failed(m)) if m.contains(name) && !m.contains("put back")), "{case}: {failed:?}");
                let log = log_of(&world);
                if !world.borrow().ignore_state {
                    assert_eq!(world.borrow().registered[name].state, State::None, "{case}");
                }
                assert!(log.contains(&format!("proxy state {name} None")), "{case}: {log:?}");
                // Without a database it is off its network; with one it stays.
                assert_eq!(world.borrow().members(&net).contains(&name.to_string()), db, "{case} db={db}");
            }
        }
        // The proxy refuses the state change: no proof is tried, and the error says the container could not be put back.
        let world = World::new();
        let net = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        world.borrow_mut().refuse_state = true;
        log_of(&world);
        let failed = networks(&world).set("kiln-gate-1-a", &Network::Provider);
        assert!(matches!(&failed, Err(SandboxError::Failed(m)) if m.contains("unreachable") && m.contains("put back in state None")), "{failed:?}");
        let log = log_of(&world);
        assert!(!log.iter().any(|l| l.contains("exec")), "{log:?}");
        assert!(!world.borrow().members(&net).contains(&"kiln-gate-1-a".to_string()), "still taken off its network");
    }

    #[test]
    fn the_bridges_address_given_to_a_container_is_not_the_docker_hosts() {
        // Without an address of its own on the bridge, Docker may give the first one of the range to any container: here the
        // proxy (`next_ip` 1), then the sandbox itself (0, the proxy having come before it).
        for next_ip in [1, 0] {
            let world = World::new();
            world.borrow_mut().next_ip = next_ip;
            let name = "kiln-gate-1-a";
            let net = create(&world, name, &Caller::gate("WI-12", "red"), false);
            let holder = if next_ip == 1 { PROXY_CONTAINER } else { name };
            assert_eq!(world.borrow().ips[&(net, holder.to_string())].to_string(), "172.30.0.1");
            networks(&world).set(name, &Network::Provider).unwrap();
        }
    }

    #[test]
    fn a_container_kiln_did_not_make_has_no_state_to_set() {
        let world = World::new();
        assert!(matches!(networks(&world).set("kiln-gate-1-a", &Network::None), Err(SandboxError::Failed(_))));
        // One without the database label, or not on a network of Kiln's.
        world.borrow_mut().containers.insert("kiln-gate-1-a".into(), (net_of("WI-12"), labels(&[("kiln.role", "gate")])));
        world.borrow_mut().containers.insert("kiln-gate-2-a".into(), ("bridge".into(), labels(&[("kiln.database", "false")])));
        for name in ["kiln-gate-1-a", "kiln-gate-2-a"] {
            assert!(matches!(networks(&world).set(name, &Network::None), Err(SandboxError::Failed(_))), "{name}");
        }
        assert!(!log_of(&world).iter().any(|l| l.starts_with("proxy")));
    }

    #[test]
    fn a_work_items_tokens_are_the_proxys_answer() {
        let world = World::new();
        assert_eq!(networks(&world).work_item_tokens("WI-12"), Ok(42));
        assert_eq!(log_of(&world), ["proxy tokens WI-12"]);
    }

    #[test]
    fn forget_unregisters_and_lets_the_database_go_when_no_container_there_needs_it() {
        let world = World::new();
        let net = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        create(&world, "kiln-gate-2-a", &Caller::gate("WI-12", "blue"), true);
        create(&world, "kiln-implement-3-b", &Caller::station(Some("WI-12"), "implement"), false);
        let postgres_networks = "docker inspect --format {{json .NetworkSettings.Networks}} kiln-postgres".to_string();
        let members = format!("docker network inspect --format {{{{range .Containers}}}}{{{{.Name}}}} {{{{end}}}} {net}");
        // One with a database goes: another still needs it.
        world.borrow_mut().remove_container("kiln-gate-1-a");
        log_of(&world);
        networks(&world).forget("kiln-gate-1-a");
        let looked_for_its_own = |name: &str| format!("docker network inspect --format {NETWORK_FORMAT} kiln-net-c-{name}");
        assert_eq!(
            log_of(&world),
            [
                "proxy unregister kiln-gate-1-a".to_string(),
                postgres_networks.clone(),
                members.clone(),
                "docker inspect --format {{index .Config.Labels \"kiln.database\"}} kiln-gate-2-a kiln-implement-3-b".to_string(),
                looked_for_its_own("kiln-gate-1-a"),
            ]
        );
        // The last with a database goes: the database leaves; the network stays for the station and is never removed here.
        world.borrow_mut().remove_container("kiln-gate-2-a");
        networks(&world).forget("kiln-gate-2-a");
        let log = log_of(&world);
        assert_eq!(log[log.len() - 2..], [format!("docker network disconnect {net} kiln-postgres"), looked_for_its_own("kiln-gate-2-a")]);
        assert_eq!(world.borrow().members(&net), ["kiln-proxy", "kiln-implement-3-b"]);
        // The last container goes: unregistered, the network kept (the sweep removes it).
        world.borrow_mut().remove_container("kiln-implement-3-b");
        networks(&world).forget("kiln-implement-3-b");
        assert_eq!(log_of(&world), ["proxy unregister kiln-implement-3-b".to_string(), postgres_networks, looked_for_its_own("kiln-implement-3-b")]);
        assert_eq!(world.borrow().members(&net), ["kiln-proxy"]);
        assert!(world.borrow().registered.is_empty());
        // No database at all: only the registration goes.
        let world = World::new();
        world.borrow_mut().containers.remove(POSTGRES_CONTAINER);
        networks(&world).forget("kiln-unknown");
        assert_eq!(log_of(&world)[0], "proxy unregister kiln-unknown");
    }

    #[test]
    fn forget_removes_a_containers_own_network_and_never_a_work_items() {
        let world = World::new();
        let own = create(&world, "kiln-selfcheck-1-a", &Caller::station(None, "selfcheck"), true);
        let work_item = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        assert_eq!(own, "kiln-net-c-kiln-selfcheck-1-a");
        // Not while the container is on it (its removal failed).
        networks(&world).forget("kiln-selfcheck-1-a");
        assert!(world.borrow().networks.contains_key(&own));
        world.borrow_mut().remove_container("kiln-selfcheck-1-a");
        networks(&world).forget("kiln-selfcheck-1-a");
        assert!(!world.borrow().networks.contains_key(&own), "nothing else uses it, so it does not wait for the sweep");
        world.borrow_mut().remove_container("kiln-gate-1-a");
        networks(&world).forget("kiln-gate-1-a");
        assert!(world.borrow().networks.contains_key(&work_item), "another process may be preparing it");
        // A network of that name which is a work item's (its slug can begin with `c-`), or another container's: kept.
        for owner in [("kiln.work_item", "c-kiln-gate-2-a"), ("kiln.container", "kiln-gate-3-a")] {
            world.borrow_mut().networks.insert("kiln-net-c-kiln-gate-2-a".into(), (true, labels(&[owner]), vec![]));
            networks(&world).forget("kiln-gate-2-a");
            assert!(world.borrow().networks.contains_key("kiln-net-c-kiln-gate-2-a"), "{owner:?}");
        }
    }

    #[test]
    fn an_idle_network_of_ours_can_be_removed_and_nothing_else() {
        let world = World::new();
        let net = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        let nets = networks(&world);
        // A container on it: kept.
        assert_eq!(nets.remove_if_idle(&net), Ok(false));
        world.borrow_mut().remove_container("kiln-gate-1-a");
        log_of(&world);
        assert_eq!(nets.remove_if_idle(&net), Ok(true));
        let log = log_of(&world);
        assert_eq!(
            log[2..],
            [
                format!("docker network disconnect {net} kiln-proxy"),
                format!("docker network disconnect {net} kiln-postgres"),
                format!("docker network rm {net}")
            ]
        );
        assert!(world.borrow().networks.is_empty());
        assert_eq!(nets.remove_if_idle(&net), Ok(false), "gone already");
        // A network that is not ours, whatever its name: kept.
        world.borrow_mut().networks.insert("kiln-net-x".into(), (true, labels(&[]), vec![]));
        world.borrow_mut().networks.insert("other".into(), (true, labels(&[("kiln.work_item", "WI-12")]), vec![]));
        assert_eq!(nets.remove_if_idle("kiln-net-x"), Ok(false));
        assert_eq!(nets.remove_if_idle("other"), Ok(false));
        assert_eq!(world.borrow().networks.len(), 2);
    }

    /// What `ensure` leaves after it made the proxy and the database again: no registration, and neither of them on any
    /// work item's network.
    fn infrastructure_made_again(world: &Shared) {
        let mut w = world.borrow_mut();
        w.registered.clear();
        for (_, _, members) in w.networks.values_mut() {
            members.retain(|m| m != PROXY_CONTAINER && m != POSTGRES_CONTAINER);
        }
        w.ips.retain(|(_, c), _| c != PROXY_CONTAINER && c != POSTGRES_CONTAINER);
    }

    #[test]
    fn reregister_restores_missing_registrations_in_state_none() {
        let world = World::new();
        let gate = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        networks(&world).set("kiln-gate-1-a", &registries()).unwrap();
        let station = create(&world, "kiln-ideate-1-b", &Caller::station(None, "ideate"), false);
        // In state None without a database: off its network, so it has no address to register.
        let off = create(&world, "kiln-triage-1-c", &Caller::station(Some("WI-13"), "triage"), false);
        networks(&world).set("kiln-triage-1-c", &Network::None).unwrap();
        infrastructure_made_again(&world);
        log_of(&world);

        assert_eq!(networks(&world).reregister_all(), Ok(2));
        let log = log_of(&world);
        assert!(!log.iter().any(|l| l.starts_with("proxy state")), "no state is ever set, least of all a wider one: {log:?}");
        let w = world.borrow();
        assert_eq!(w.members(&gate), ["kiln-gate-1-a", "kiln-proxy", "kiln-postgres"], "the database is back where a sandbox needs it");
        assert_eq!(w.members(&station), ["kiln-ideate-1-b", "kiln-proxy"]);
        assert_eq!(w.members(&off), ["kiln-proxy"]);
        for (name, net, caller) in [("kiln-gate-1-a", &gate, Caller::gate("WI-12", "red")), ("kiln-ideate-1-b", &station, Caller::station(None, "ideate"))] {
            let r = &w.registered[name];
            assert_eq!((r.state, &r.caller, &r.addresses), (State::None, &caller, &vec![w.ips[&(net.clone(), name.to_string())]]), "{name}");
        }
        assert!(!w.registered.contains_key("kiln-triage-1-c"));
        drop(w);

        // A labelled container that is not a sandbox of Kiln's is named in the error; the others are still done.
        infrastructure_made_again(&world);
        world.borrow_mut().containers.insert("kiln-stray".into(), ("bridge".into(), labels(&[("kiln.role", "gate")])));
        let err = networks(&world).reregister_all().unwrap_err();
        assert!(err.contains("kiln-stray") && err.contains("not a sandbox of Kiln's"), "{err}");
        assert_eq!(world.borrow().registered.len(), 2);
    }

    #[test]
    fn reregister_leaves_registered_containers_alone() {
        let world = World::new();
        let gate = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        networks(&world).set("kiln-gate-1-a", &registries()).unwrap();
        let before = world.borrow().registered["kiln-gate-1-a"].clone();
        log_of(&world);
        assert_eq!(networks(&world).reregister_all(), Ok(0));
        let log = log_of(&world);
        assert_eq!(log.iter().filter(|l| l.starts_with("proxy")).collect::<Vec<_>>(), ["proxy list"], "{log:?}");
        assert_eq!(world.borrow().registered["kiln-gate-1-a"], before);
        assert_eq!(world.borrow().registered["kiln-gate-1-a"].state, State::Registries);
        assert_eq!(world.borrow().members(&gate), ["kiln-proxy", "kiln-postgres", "kiln-gate-1-a"]);
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn the_sweep_removes_networks_without_sandboxes() {
        let world = World::new();
        let busy = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), true);
        let idle = create(&world, "kiln-gate-1-b", &Caller::gate("WI-13", "red"), true);
        world.borrow_mut().remove_container("kiln-gate-1-b");
        let own = create(&world, "kiln-ideate-1-c", &Caller::station(None, "ideate"), false);
        world.borrow_mut().remove_container("kiln-ideate-1-c");
        // Named like ours without our labels, and ours by label without our prefix: kept.
        world.borrow_mut().networks.insert("kiln-net-x".into(), (true, labels(&[]), vec![]));
        world.borrow_mut().networks.insert("my-kiln-net-y".into(), (true, labels(&[("kiln.work_item", "WI-14")]), vec![]));
        log_of(&world);

        let swept = networks(&world).sweep_idle(NOW).unwrap();
        let mut removed = vec![idle.clone(), own.clone()];
        removed.sort();
        assert_eq!(swept.removed, removed);
        assert!(swept.problems.is_empty(), "{:?}", swept.problems);
        let left: Vec<String> = world.borrow().networks.keys().cloned().collect();
        assert_eq!(left, [busy.clone(), "kiln-net-x".to_string(), "my-kiln-net-y".to_string()]);
        assert!(log_of(&world).contains(&format!("docker network disconnect {idle} kiln-postgres")));
    }

    #[test]
    fn the_sweep_keeps_networks_younger_than_an_hour() {
        let world = World::new();
        let young = create(&world, "kiln-gate-1-a", &Caller::gate("WI-12", "red"), false);
        let old = create(&world, "kiln-gate-1-b", &Caller::gate("WI-13", "red"), false);
        let unknown = create(&world, "kiln-gate-1-c", &Caller::gate("WI-14", "red"), false);
        for name in ["kiln-gate-1-a", "kiln-gate-1-b", "kiln-gate-1-c"] {
            world.borrow_mut().remove_container(name);
        }
        {
            let mut w = world.borrow_mut();
            w.created.insert(young.clone(), (NOW - 3599).to_string());
            w.created.insert(old.clone(), (NOW - 3600).to_string());
            w.created.insert(unknown.clone(), "<no value>".into());
        }
        let swept = networks(&world).sweep_idle(NOW).unwrap();
        assert_eq!(swept.removed, [old]);
        assert_eq!(swept.problems.len(), 1, "{:?}", swept.problems);
        assert!(swept.problems[0].contains(&unknown), "{:?}", swept.problems);
        let w = world.borrow();
        assert!(w.networks.contains_key(&young) && w.networks.contains_key(&unknown));
        assert_eq!(w.members(&young), ["kiln-proxy"], "a young network is not touched at all");
    }

    #[test]
    fn daemon_errors_count_only_with_the_daemons_prefix() {
        let world = World::new();
        world.borrow_mut().networks.insert(net_of("WI-12"), (true, labels(&[("kiln.work_item", "WI-12")]), vec![]));
        // A connect that fails for another reason, its words in no daemon error: an error.
        struct Says(Shared);
        impl CommandRunner for Says {
            fn run(&self, _: &str, args: &[String], _: Option<&str>, _: Duration) -> Result<ExecOutput, SandboxError> {
                if args[..2] == ["network".to_string(), "connect".to_string()] {
                    return Ok(ExecOutput { status: 1, stdout: "already exists".into(), stderr: "boom: already exists".into() });
                }
                Ok(self.0.borrow_mut().docker(args))
            }
        }
        let nets = DockerNetworks::new(Says(Rc::clone(&world)), Proxy(Rc::clone(&world)));
        assert!(matches!(nets.prepare("kiln-gate-1-a", &Caller::gate("WI-12", "red"), false), Err(SandboxError::Failed(m)) if m.contains("boom")));
    }

    /// Needs Docker, network access, `kiln-toolchain:3`, `openpolicyagent/opa:1.23.3`, `postgres:18.7` and a proxy image (`KILN_LIVE_PROXY_IMAGE`,
    /// default `kiln-proxy:<this commit>` from `build-proxy-image.sh`), and no containers named `kiln-proxy` or `kiln-postgres`:
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker_net::tests::each_state_is_proven_against_a_real_proxy_live --ignored --nocapture`.
    /// A real proxy with the default policy, sandboxes made by `Docker::create` through `DockerNetworks`, each state set and
    /// proven from inside, a state the policy does not grant failing its proof and rolled back, the database let go with
    /// the last sandbox that needs it, and the idle network removed as the sweep would.
    #[test]
    #[ignore]
    fn each_state_is_proven_against_a_real_proxy_live() {
        use crate::sandbox::docker::Docker;
        use crate::sandbox::live_testkit::{LiveRig, host_docker, must};
        use crate::sandbox::{Process, Sandbox, SandboxSpec};

        let pid = std::process::id();
        let work_item = format!("WI-LIVE-{pid}");
        let station = Caller::station(Some(&work_item), "implement");
        let item_network = network_name(&station, "unused").unwrap();
        let names = [format!("live-net-{pid}"), format!("live-net-db-{pid}"), format!("live-net-own-{pid}")];
        let own_network = network_name(&Caller::station(None, "selfcheck"), &names[2]).unwrap();
        let rig = LiveRig::start(&names, &[item_network.clone(), own_network.clone()]);
        let client = || rig.client();
        let state = |name: &str| client().list().unwrap().into_iter().find(|r| r.container == name).map(|r| r.state);
        let members = || must(&["network", "inspect", "--format", MEMBERS_FORMAT, &item_network]);

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&repo).status().unwrap().success());
        // Each a process of its own as far as the networks know: nothing is shared but Docker and the proxy.
        let docker =
            || Docker::new(Process, Box::new(DockerNetworks::new(Process, client())), crate::sandbox::live_testkit::toolchain_image()).with_db(rig.db());
        let databases = || must(&["exec", "-u", "postgres", POSTGRES_CONTAINER, "psql", "-X", "-At", "-c", "SELECT datname FROM pg_database"]);
        let spec = |name: &str, database: bool| SandboxSpec {
            name: name.to_string(),
            source_repo: repo.clone(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::Registries(vec!["registry.npmjs.org".into()]),
            read_only_mounts: vec![],
            image: None,
            caller: station.clone(),
            database,
        };
        let [plain, with_db, own] = &names;
        // Created in Registries, proven by `create`.
        docker().create(&spec(plain, false)).unwrap();
        docker().create(&spec(with_db, true)).unwrap();
        assert_eq!(state(plain), Some(State::Registries));
        assert_eq!(must(&["network", "inspect", "--format", "{{.Internal}} {{index .Labels \"kiln.work_item\"}}", &item_network]), format!("true {work_item}"));
        assert!(members().contains(POSTGRES_CONTAINER));
        let database = crate::sandbox::db::database_name(with_db).unwrap();
        assert!(databases().lines().any(|d| d == database), "{}", databases());
        for name in [plain, with_db] {
            for network in [Network::Provider, Network::None, Network::Registries(vec!["registry.npmjs.org".into()]), Network::None, Network::Provider] {
                let result = docker().set_network(name, &network);
                println!("{name} {network:?}: {result:?}");
                result.unwrap();
            }
            assert_eq!(state(name), Some(State::Provider));
        }
        // A registry the policy does not allow fails the proof: back in None, and without a database off the network.
        for name in [plain, with_db] {
            let refused = docker().set_network(name, &Network::Registries(vec!["example.org".into()]));
            println!("{name} Registries([example.org]): {refused:?}");
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("example.org") && m.ends_with(TUNNEL_POLICY_REFUSAL)), "{refused:?}");
            assert_eq!(state(name), Some(State::None));
        }
        assert!(!members().contains(plain.as_str()) && members().contains(with_db.as_str()), "{}", members());
        docker().set_network(plain, &Network::Provider).unwrap();
        // The check before a gate or a model runs: the database answers, and not once it is off the network.
        use crate::gates::sandbox::must_reach_database;
        assert_eq!(must_reach_database(&docker(), with_db), Ok(()));
        must(&["network", "disconnect", &item_network, POSTGRES_CONTAINER]);
        let gone = must_reach_database(&docker(), with_db).unwrap_err().to_string();
        assert_eq!(gone, "the sandbox's database cannot be reached: pg_isready exited 2");
        must(&["network", "connect", &item_network, POSTGRES_CONTAINER]);
        // A sandbox without a work item takes its own network with it.
        docker().create(&SandboxSpec { caller: Caller::station(None, "selfcheck"), ..spec(own, false) }).unwrap();
        assert_eq!(host_docker(&["network", "inspect", &own_network]).0, 0);
        docker().remove(own).unwrap();
        assert_ne!(host_docker(&["network", "inspect", &own_network]).0, 0, "its own network is removed with it");
        // The sandbox with the database goes: so do its registration and the database; the network stays.
        docker().remove(with_db).unwrap();
        assert_eq!(state(with_db), None);
        assert!(!databases().lines().any(|d| d == database), "{}", databases());
        assert!(!members().contains(POSTGRES_CONTAINER), "{}", members());
        docker().remove(plain).unwrap();
        assert_eq!(state(plain), None);
        // The sweep's helper removes it now that only the proxy is on it.
        assert_eq!(members(), PROXY_CONTAINER);
        assert_eq!(DockerNetworks::new(Process, client()).remove_if_idle(&item_network), Ok(true));
        assert_ne!(host_docker(&["network", "inspect", &item_network]).0, 0, "the network is removed");
        drop(rig);
    }
}
