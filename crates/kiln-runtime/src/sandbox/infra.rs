//! The long-lived containers the sandboxes rely on: `kiln-proxy`, `kiln-opa` and `kiln-postgres`.
//!
//! `ensure` makes sure, under a lock file in `state_dir`, that each exists, runs, and is the one this Kiln expects; it is
//! safe to call at every start and before every pass. A container is current when its image reference and its
//! `kiln.version` label are what Kiln would run now (and, for the proxy, `GET /health` reports this Kiln's commit). The
//! label is the image's tag and a hash of the whole `docker run` argument vector, so a changed setting (the admin port,
//! the policy folder, the daemon's user, the egress subnet) recreates the container just as a new image does. OPA's covers
//! the policy's files too, which OPA reads only when it starts. The proxy reads the API key only when it starts as well,
//! but a label is no place for anything made from a key: a corrected key takes `KEY_REFUSED`'s restart. A container
//! that is not current is removed and made again; the database's named volume (`kiln-postgres-data`) is kept, and so is
//! the proxy's usage folder. A current container that is stopped is started.
//!
//! - `kiln-opa` and `kiln-proxy` share `kiln-egress`, a network with a route out; the proxy reaches OPA as
//!   `http://kiln-opa:8181`. OPA publishes no port.
//! - `kiln-postgres` is on `kiln-db`, an internal network of its own (it needs no route out), and joins the work items'
//!   networks through `docker_net`. It publishes no port; Kiln's own SQL goes through `docker exec`.
//! - `kiln-proxy` publishes its admin port on the host's loopback only, and serves the admin API only to the egress
//!   network's subnet: see `admin_from`.
//!
//! No secret is ever in an argument vector: the proxy reads the key and the admin token from files mounted read-only, and
//! Postgres its superuser's password from a file (`POSTGRES_PASSWORD_FILE`).

use rustix::process::{getgid, getuid};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::db::{Db, superuser_password};
use super::docker::{daemon_says, failure, log_limits, strings};
use super::docker_net::{DockerNetworks, POSTGRES_CONTAINER, PROXY_CONTAINER};
use super::stale::sweep_roles;
use super::{CREATE_TIMEOUT, CommandRunner, ExecOutput, Process, QUICK_TIMEOUT};
use crate::config::SandboxConfig;
use crate::proxy::PROXY_VERSION;
use crate::proxy::admin::Cidr;
use crate::proxy::client::ProxyClient;
use crate::shared::lock::{PassLock, try_lock};
use crate::shared::source::SecretString;

/// The network the proxy and OPA share, with a route out.
pub(crate) const EGRESS_NETWORK: &str = "kiln-egress";
/// The database's own network, internal: it needs no route out, and joins the work items' networks.
pub(crate) const DB_NETWORK: &str = "kiln-db";
pub(crate) const OPA_CONTAINER: &str = "kiln-opa";
/// The database's data, kept when its container is recreated.
pub(crate) const POSTGRES_VOLUME: &str = "kiln-postgres-data";

const OPA_IMAGE: &str = "openpolicyagent/opa:1.23.3";
const POSTGRES_IMAGE: &str = "postgres:18.7";
/// Every infrastructure container and network carries it; one of the right name without it is not Kiln's.
const INFRA_LABEL: &str = "kiln.infra";
const VERSION_LABEL: &str = "kiln.version";
/// The proxy's admin port inside its container (its default).
const PROXY_ADMIN_PORT: u16 = 3130;
const OPA_PORT: u16 = 8181;
/// Where the proxy finds its files.
const KEY_PATH: &str = "/run/kiln/api-key";
const TOKEN_PATH: &str = "/run/kiln/admin-token";
const USAGE_DIR: &str = "/var/lib/kiln-proxy";
/// Where Postgres finds its superuser's password.
const PASSWORD_PATH: &str = "/run/kiln/postgres-password";
/// What the Postgres image's entrypoint needs as root, before it drops to `postgres` with gosu: to own its data and
/// socket folders (`CHOWN`, `FOWNER`), read the password file and a data folder made by another user (`DAC_OVERRIDE`),
/// and switch users (`SETUID`, `SETGID`).
const POSTGRES_CAPABILITIES: [&str; 5] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID"];
/// The script that builds `kiln-proxy:<commit>`.
const BUILD_SCRIPT: &str = "crates/kiln-runtime/sandbox/build-proxy-image.sh";
/// How much of its log Docker keeps for each infrastructure container (250 MB in all). OPA's holds every decision: it is
/// the record of what the sandboxes were allowed and refused.
const LOG_MAX_SIZE: &str = "50m";
const LOG_MAX_FILES: &str = "5";
/// How long `ensure` waits for another process's `ensure` to finish.
const LOCK_WAIT: Duration = Duration::from_secs(600);
/// How often a readiness check is repeated.
const POLL: Duration = Duration::from_millis(250);

/// What `docker network inspect` reads of a network.
const NETWORK_FORMAT: &str = r#"{"internal":{{json .Internal}},"ipv6":{{json .EnableIPv6}},"labels":{{json .Labels}},"ipam":{{json .IPAM.Config}}}"#;
/// What `docker container inspect` reads of a container.
const CONTAINER_FORMAT: &str =
    r#"{"image":{{json .Config.Image}},"labels":{{json .Config.Labels}},"running":{{json .State.Running}},"restarting":{{json .State.Restarting}}}"#;

/// What `ensure` hands the daemon: the proxy's admin API and the database's administrator.
pub(crate) struct Infra {
    pub proxy: ProxyClient,
    pub db: Db<Process>,
    /// Whether `ensure` made, made again or started anything (a network or a container). A proxy made again has lost
    /// its registrations, and a database made again its networks.
    pub changed: bool,
}

/// What to do about a key the provider refused. The proxy reads the key when it starts, and forgets its registrations when
/// it is restarted: a station that is running then is refused everything until its run ends.
pub(crate) const KEY_REFUSED: &str = "the provider refused the API key: correct the file [sandbox].api_key_file names, then, between runs (a running station loses its access), docker restart kiln-proxy";

/// The names of everything `ensure` keeps; Kiln's own, others only in the live test.
struct Names {
    egress: String,
    db_network: String,
    opa: String,
    postgres: String,
    proxy: String,
    volume: String,
}

impl Names {
    fn kiln() -> Names {
        Names {
            egress: EGRESS_NETWORK.into(),
            db_network: DB_NETWORK.into(),
            opa: OPA_CONTAINER.into(),
            postgres: POSTGRES_CONTAINER.into(),
            proxy: PROXY_CONTAINER.into(),
            volume: POSTGRES_VOLUME.into(),
        }
    }
}

#[cfg(test)]
impl Names {
    /// Names of their own, so that a live test never touches Kiln's.
    fn prefixed(prefix: &str) -> Names {
        Names {
            egress: format!("{prefix}-egress"),
            db_network: format!("{prefix}-db"),
            opa: format!("{prefix}-opa"),
            postgres: format!("{prefix}-postgres"),
            proxy: format!("{prefix}-proxy"),
            volume: format!("{prefix}-postgres-data"),
        }
    }
}

/// The infrastructure of the live tests (`live_testkit`): what `ensure` makes, throwaway.
#[cfg(test)]
pub(crate) struct LiveInfra {
    pub cfg: SandboxConfig,
    plan: Plan,
}

#[cfg(test)]
impl LiveInfra {
    /// The proxy and the database keep Kiln's own names, which are the ones the sandboxes know them by; everything else
    /// starts with `prefix`. `proxy_version` is what the image's proxy must report.
    pub(crate) fn new(prefix: &str, cfg: SandboxConfig, proxy_image: String, proxy_version: String) -> LiveInfra {
        let names = Names { postgres: POSTGRES_CONTAINER.into(), proxy: PROXY_CONTAINER.into(), ..Names::prefixed(prefix) };
        LiveInfra { cfg, plan: Plan { names, proxy_image, proxy_version, ..Plan::kiln() } }
    }

    pub(crate) fn ensure(&self) -> Result<Infra, String> {
        ensure_with(&Process, &self.cfg, &self.plan, &ProxyClient::health)
    }

    /// The proxy, OPA and Postgres.
    pub(crate) fn containers(&self) -> [&str; 3] {
        [&self.plan.names.proxy, &self.plan.names.opa, &self.plan.names.postgres]
    }

    /// The egress network, then the database's.
    pub(crate) fn networks(&self) -> [&str; 2] {
        [&self.plan.names.egress, &self.plan.names.db_network]
    }

    pub(crate) fn volume(&self) -> &str {
        &self.plan.names.volume
    }
}

/// What `ensure` runs, beyond `[sandbox]`.
struct Plan {
    names: Names,
    /// `kiln-proxy:<PROXY_VERSION>`.
    proxy_image: String,
    /// What the proxy's `/health` must report.
    proxy_version: String,
    /// The user the proxy runs as: the daemon's own, so that it can read the owner-only key and token files and write
    /// its usage folder on Linux as on Docker Desktop. (The image's own user, 10001, is for running it by hand.)
    user: (u32, u32),
    /// How long Postgres and the proxy may take to answer.
    ready: Duration,
}

impl Plan {
    fn kiln() -> Plan {
        let user = (getuid().as_raw(), getgid().as_raw());
        Plan {
            names: Names::kiln(),
            proxy_image: format!("kiln-proxy:{PROXY_VERSION}"),
            proxy_version: PROXY_VERSION.into(),
            user,
            ready: Duration::from_secs(90),
        }
    }
}

/// One container as Kiln runs it: `docker run --detach --name <name> <labels> <options> <image> <command>`.
struct Spec {
    name: String,
    image: String,
    options: Vec<String>,
    command: Vec<String>,
    /// A hash of the files it reads only when it starts (`policy_hash`), or empty. Never of a secret: it ends up in a label.
    contents: String,
}

impl Spec {
    /// The `kiln.version` label: the image's tag, then the first 12 hex digits of the SHA-256 of everything else `run`
    /// passes and of `contents`, so that any change to how Kiln runs the container makes it out of date.
    fn version(&self) -> String {
        let mut hash = Sha256::new();
        let none = String::new();
        for part in [&self.name, &self.image].into_iter().chain(&self.options).chain([&none]).chain(&self.command).chain([&none, &self.contents]) {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let tag = self.image.rsplit_once(':').map_or("latest", |(_, tag)| tag);
        format!("{tag}-{}", &digest[..12])
    }

    fn run_args(&self) -> Vec<String> {
        let mut args = strings(&["run", "--detach", "--name", &self.name, "--label", &format!("{INFRA_LABEL}=true")]);
        args.extend(["--label".to_string(), format!("{VERSION_LABEL}={}", self.version())]);
        args.extend(self.options.iter().cloned());
        args.push(self.image.clone());
        args.extend(self.command.iter().cloned());
        args
    }
}

/// A network as `NETWORK_FORMAT` reads it.
#[derive(serde::Deserialize)]
struct NetworkFacts {
    internal: bool,
    ipv6: bool,
    labels: Option<HashMap<String, String>>,
    ipam: Option<Vec<Ipam>>,
}

#[derive(serde::Deserialize)]
struct Ipam {
    #[serde(rename = "Subnet")]
    subnet: Option<String>,
}

/// A container as `CONTAINER_FORMAT` reads it.
#[derive(serde::Deserialize)]
struct ContainerFacts {
    image: String,
    labels: Option<HashMap<String, String>>,
    running: bool,
    restarting: bool,
}

impl ContainerFacts {
    fn label(&self, key: &str) -> Option<&str> {
        self.labels.as_ref().and_then(|l| l.get(key)).map(String::as_str)
    }
}

/// What `ensure_container` did.
#[derive(Debug, PartialEq)]
enum Done {
    LeftAlone,
    Started,
    Created,
}

/// The first Docker Engine that makes a bridge without an address on the Docker host.
const OLDEST_ENGINE: u32 = 28;

/// The proxy's admin API as `[sandbox]` describes it: its port on the host's loopback, and the admin token.
pub(crate) fn proxy_client(cfg: &SandboxConfig) -> Result<ProxyClient, String> {
    let token = SecretString::from_owner_only_file(&cfg.admin_token_file)?;
    Ok(ProxyClient::new(&format!("http://127.0.0.1:{}", cfg.admin_port), token))
}

/// Makes sure the proxy, OPA and Postgres run, at the version this Kiln expects, and gives the clients the daemon drives
/// them with. Any doubt is an error: no sandbox is made without them.
pub(crate) fn ensure(runner: &dyn CommandRunner, cfg: &SandboxConfig) -> Result<Infra, String> {
    ensure_with(runner, cfg, &Plan::kiln(), &ProxyClient::health)
}

fn ensure_with(runner: &dyn CommandRunner, cfg: &SandboxConfig, plan: &Plan, health: &dyn Fn(&ProxyClient) -> Result<String, String>) -> Result<Infra, String> {
    // Every secret file is checked (owner only, not empty) before anything changes: the proxy would refuse them anyway.
    SecretString::from_owner_only_file(&cfg.api_key_file)?;
    let client = proxy_client(cfg)?;
    let db = Db::from_config(Process, cfg)?.in_container(&plan.names.postgres);
    let db_secret = SecretString::from_owner_only_file(&cfg.db_secret_file)?;
    let policy = policy_hash(&cfg.policy_dir)?;
    check_engine(runner)?;

    private_dir(&cfg.state_dir, false)?;
    let _lock = wait_for_lock(&cfg.state_dir.join("infra.lock"))?;
    let infra = Infrastructure { runner, cfg, plan, health, changed: Cell::new(false) };
    infra.check_proxy_image()?;
    infra.ensure_network(&plan.names.egress, false)?;
    infra.ensure_network(&plan.names.db_network, true)?;
    let subnet = infra.admin_from()?;
    let password = write_postgres_password(&cfg.state_dir, &db_secret)?;
    let usage = cfg.state_dir.join("usage");
    private_dir(&usage, true)?;

    infra.ensure_container(&infra.opa_spec(policy)?)?;
    infra.ensure_container(&infra.postgres_spec(&password)?)?;
    infra.await_postgres()?;
    infra.ensure_proxy(&infra.proxy_spec(&usage, &subnet)?, &client)?;
    // OPA has no shell or client to ask it with (its image is distroless), and the proxy's health does not ask it. By now
    // it has had Postgres's start-up to load the policy: one that does not compile has made it exit, and Docker shows
    // it restarting.
    infra.check_running(&plan.names.opa)?;
    Ok(Infra { proxy: client, db, changed: infra.changed.get() })
}

/// Refuses a Docker Engine that cannot keep a sandbox's network off the Docker host (`docker_net::GATEWAY_MODE`), or that does
/// not say which it is. It must be asked: 26 and older take the option that does it and ignore it.
fn check_engine(runner: &dyn CommandRunner) -> Result<(), String> {
    let needs = format!("the sandboxes need Docker Engine {OLDEST_ENGINE} or newer");
    let output = runner
        .run("docker", &strings(&["version", "--format", "{{.Server.Version}}"]), None, QUICK_TIMEOUT)
        .map_err(|e| format!("{needs}, and its version could not be read: {e:?}"))?;
    if output.status != 0 {
        return Err(format!("{needs}, and its version could not be read: {}", failure("version", &output)));
    }
    let version = output.stdout.trim();
    match version.split_once('.').and_then(|(major, _)| major.parse::<u32>().ok()) {
        Some(major) if major >= OLDEST_ENGINE => Ok(()),
        Some(_) => Err(format!("{needs}: this one is {version}")),
        None => Err(format!("{needs}, and its version {version:?} is not understood")),
    }
}

/// After `ensure`, which may have made the proxy or the database again (the proxy keeps its registrations in memory only):
/// puts both back on the networks of the running sandboxes and registers again, in state `None`, each one the proxy does
/// not list (`DockerNetworks::reregister_all`). Gives how many were registered.
pub(crate) fn reregister(infra: &Infra, runner: &dyn CommandRunner) -> Result<usize, String> {
    DockerNetworks::new(runner, &infra.proxy).reregister_all()
}

/// What `backend` makes sure of before it makes sandboxes: `ensure`, and `reregister` when `ensure` changed anything, so
/// that a command or gate job that made the proxy again does not leave the running sandboxes unregistered until the
/// daemon's next pass.
pub(crate) fn ensure_for_backend(cfg: &SandboxConfig) -> Result<Infra, String> {
    ensure_for_backend_with(&Process, cfg, &Plan::kiln(), &ProxyClient::health)
}

fn ensure_for_backend_with(
    runner: &dyn CommandRunner,
    cfg: &SandboxConfig,
    plan: &Plan,
    health: &dyn Fn(&ProxyClient) -> Result<String, String>,
) -> Result<Infra, String> {
    let infra = ensure_with(runner, cfg, plan, health)?;
    if infra.changed {
        report_reregistered(reregister(&infra, runner));
    }
    Ok(infra)
}

/// What the daemon does at start-up and before each pass that makes sandboxes: `ensure`, `reregister`, then the sweep of
/// the database roles of work items with no worktree in any of `worktree_folders` (`stale::sweep_roles`, the only place
/// it runs). A sandbox that could not be registered again, and a sweep that failed, are told on standard error and do not
/// stop the pass: unregistered, every request a sandbox makes is refused, and a role not swept is swept next time. `Err`
/// is an `ensure` that failed.
pub(crate) fn prepare_pass(cfg: &SandboxConfig, worktree_folders: &dyn Fn() -> Result<Vec<PathBuf>, String>) -> Result<(), String> {
    let infra = ensure(&Process, cfg)?;
    report_reregistered(reregister(&infra, &Process));
    let swept = sweep_roles(&infra.db, worktree_folders);
    for problem in &swept.problems {
        eprintln!("kiln: {problem}");
    }
    if !swept.removed.is_empty() {
        eprintln!("kiln: stale database roles and databases dropped: {}", swept.removed.join(", "));
    }
    Ok(())
}

fn report_reregistered(result: Result<usize, String>) {
    match result {
        Ok(0) => {}
        Ok(registered) => eprintln!("kiln: {registered} running sandbox(es) registered with the proxy again, in state None"),
        Err(e) => eprintln!("kiln: the running sandboxes were not all registered with the proxy again: {e}"),
    }
}

/// `ensure`'s view of Docker and its settings.
struct Infrastructure<'a> {
    runner: &'a dyn CommandRunner,
    cfg: &'a SandboxConfig,
    plan: &'a Plan,
    health: &'a dyn Fn(&ProxyClient) -> Result<String, String>,
    /// Set when anything is made, made again or started.
    changed: Cell<bool>,
}

impl Infrastructure<'_> {
    fn docker(&self, args: &[String], timeout: Duration) -> Result<ExecOutput, String> {
        self.runner.run("docker", args, None, timeout).map_err(|e| format!("docker {} cannot be run: {e:?}", args.first().map_or("", String::as_str)))
    }

    fn check_proxy_image(&self) -> Result<(), String> {
        let image = &self.plan.proxy_image;
        let output = self.docker(&strings(&["image", "inspect", "--format", "{{.Id}}", image]), QUICK_TIMEOUT)?;
        match output.status {
            0 => Ok(()),
            _ if daemon_says(&output, &["No such image"]) => Err(format!("the proxy image {image} is missing; build it from this commit with {BUILD_SCRIPT}")),
            _ => Err(failure("image inspect", &output)),
        }
    }

    /// Makes sure `network` exists, is Kiln's (its `kiln.infra` label), internal or not as asked, without IPv6.
    fn ensure_network(&self, network: &str, internal: bool) -> Result<NetworkFacts, String> {
        if self.network_facts(network)?.is_none() {
            let mut args = strings(&["network", "create"]);
            if internal {
                args.push("--internal".into());
            }
            args.extend(strings(&["--ipv6=false", "--label", &format!("{INFRA_LABEL}=true"), network]));
            let created = self.docker(&args, QUICK_TIMEOUT)?;
            // Another process may have made it first: it is checked like any other.
            if created.status != 0 && !daemon_says(&created, &["already exists"]) {
                return Err(failure("network create", &created));
            }
            self.changed.set(true);
        }
        let facts = self.network_facts(network)?.ok_or_else(|| format!("the network {network} was not made"))?;
        if facts.labels.as_ref().and_then(|l| l.get(INFRA_LABEL)).map(String::as_str) != Some("true") {
            return Err(format!("a network named {network} exists without the label {INFRA_LABEL}=true: Kiln did not make it, and does not use it"));
        }
        if facts.internal != internal || facts.ipv6 {
            let wanted = if internal { "internal" } else { "not internal" };
            return Err(format!("the network {network} must be {wanted} and without IPv6; remove it and Kiln makes it again"));
        }
        Ok(facts)
    }

    fn network_facts(&self, network: &str) -> Result<Option<NetworkFacts>, String> {
        let output = self.docker(&strings(&["network", "inspect", "--format", NETWORK_FORMAT, network]), QUICK_TIMEOUT)?;
        match output.status {
            0 => serde_json::from_str(output.stdout.trim()).map(Some).map_err(|e| format!("docker network inspect of {network} is not understood: {e}")),
            _ if daemon_says(&output, &["not found"]) => Ok(None),
            _ => Err(failure("network inspect", &output)),
        }
    }

    /// The range the proxy serves its admin API to: the egress network's IPv4 subnet.
    ///
    /// The admin port is published on the host's loopback only, and Docker hands a connection from the host to the
    /// container from the egress network's gateway address, which is in that subnet. Checked on Docker Desktop (29.x):
    /// a connection to `127.0.0.1:<published port>` arrives from the gateway (`x.x.0.1`), also while the container is on
    /// internal networks as well. On Linux, Docker's userland proxy connects from the gateway too; with the userland
    /// proxy disabled, the host's `127.0.0.1` reaches the container through NAT that masquerades it as the gateway. The
    /// sandboxes are on the work items' networks, outside this subnet, and are refused even with the token; on the egress
    /// network there is only OPA.
    fn admin_from(&self) -> Result<String, String> {
        let network = &self.plan.names.egress;
        let facts = self.network_facts(network)?.ok_or_else(|| format!("the network {network} is gone"))?;
        let subnet = facts
            .ipam
            .unwrap_or_default()
            .into_iter()
            .filter_map(|ipam| ipam.subnet)
            .find(|subnet| subnet.contains('.'))
            .ok_or_else(|| format!("the network {network} has no IPv4 subnet"))?;
        // Refuses anything that is not a range, and every-address ranges.
        Cidr::parse(&subnet)?;
        Ok(subnet)
    }

    /// OPA, which loads the policy when it starts and does not watch it: `policy_hash` makes it again when the policy changes.
    fn opa_spec(&self, policy_hash: String) -> Result<Spec, String> {
        let names = &self.plan.names;
        let policy = mount_source(&self.cfg.policy_dir)?;
        let mut options = hardened(&names.egress);
        options.extend(strings(&["--read-only", "--tmpfs", "/tmp", "-v", &format!("{policy}:/policy:ro")]));
        let addr = format!(":{OPA_PORT}");
        // OPA otherwise calls out to check for a newer version.
        let command =
            strings(&["run", "--server", "--disable-telemetry", "--addr", &addr, "--log-level", "info", "--set", "decision_logs.console=true", "/policy"]);
        Ok(Spec { name: names.opa.clone(), image: OPA_IMAGE.into(), options, command, contents: policy_hash })
    }

    /// Postgres, read-only but for its volume and the folders its entrypoint and server write (`/run/postgresql`,
    /// `/tmp`). The password file is read by the entrypoint as root, before it drops to `postgres`.
    fn postgres_spec(&self, password: &Path) -> Result<Spec, String> {
        let names = &self.plan.names;
        let password = mount_source(password)?;
        let mut options = hardened(&names.db_network);
        for capability in POSTGRES_CAPABILITIES {
            options.extend(strings(&["--cap-add", capability]));
        }
        options.extend(strings(&[
            "--read-only",
            "--tmpfs",
            "/run/postgresql",
            "--tmpfs",
            "/tmp",
            "-v",
            &format!("{}:/var/lib/postgresql", names.volume),
            "-v",
            &format!("{password}:{PASSWORD_PATH}:ro"),
            "--env",
            &format!("POSTGRES_PASSWORD_FILE={PASSWORD_PATH}"),
        ]));
        Ok(Spec { name: names.postgres.clone(), image: POSTGRES_IMAGE.into(), options, command: vec![], contents: String::new() })
    }

    fn proxy_spec(&self, usage: &Path, admin_from: &str) -> Result<Spec, String> {
        let names = &self.plan.names;
        let (uid, gid) = self.plan.user;
        let (key, token, usage) = (mount_source(&self.cfg.api_key_file)?, mount_source(&self.cfg.admin_token_file)?, mount_source(usage)?);
        let mut options = hardened(&names.egress);
        options.extend(strings(&[
            "--user",
            &format!("{uid}:{gid}"),
            "--read-only",
            "--tmpfs",
            "/tmp",
            "-p",
            &format!("127.0.0.1:{}:{PROXY_ADMIN_PORT}", self.cfg.admin_port),
            "-v",
            &format!("{key}:{KEY_PATH}:ro"),
            "-v",
            &format!("{token}:{TOKEN_PATH}:ro"),
            "-v",
            &format!("{usage}:{USAGE_DIR}"),
        ]));
        let opa = format!("http://{}:{OPA_PORT}", names.opa);
        let usage_file = format!("{USAGE_DIR}/usage.json");
        let command = strings(&[
            "proxy",
            "--key-file",
            KEY_PATH,
            "--admin-token-file",
            TOKEN_PATH,
            "--opa",
            &opa,
            "--usage-file",
            &usage_file,
            "--admin-from",
            admin_from,
        ]);
        Ok(Spec { name: names.proxy.clone(), image: self.plan.proxy_image.clone(), options, command, contents: String::new() })
    }

    /// Makes sure the container runs as `spec` says: left alone when it is current and running, started when it is
    /// current and stopped (made again if it will not start), and made again when it is of another image or version.
    fn ensure_container(&self, spec: &Spec) -> Result<Done, String> {
        let Some(facts) = self.container_facts(&spec.name)? else {
            self.create(spec)?;
            return Ok(Done::Created);
        };
        if facts.label(INFRA_LABEL) != Some("true") {
            return Err(format!("a container named {} exists without the label {INFRA_LABEL}=true: Kiln did not make it, and leaves it alone", spec.name));
        }
        if facts.image != spec.image || facts.label(VERSION_LABEL) != Some(spec.version().as_str()) {
            self.recreate(spec)?;
            return Ok(Done::Created);
        }
        if facts.running {
            return Ok(Done::LeftAlone);
        }
        let started = self.docker(&strings(&["start", &spec.name]), QUICK_TIMEOUT)?;
        if started.status == 0 {
            self.changed.set(true);
            return Ok(Done::Started);
        }
        eprintln!("kiln: {} would not start ({}); making it again", spec.name, failure("start", &started));
        self.recreate(spec)?;
        Ok(Done::Created)
    }

    fn container_facts(&self, name: &str) -> Result<Option<ContainerFacts>, String> {
        let output = self.docker(&strings(&["container", "inspect", "--format", CONTAINER_FORMAT, name]), QUICK_TIMEOUT)?;
        match output.status {
            0 => serde_json::from_str(output.stdout.trim()).map(Some).map_err(|e| format!("docker container inspect of {name} is not understood: {e}")),
            _ if daemon_says(&output, &["No such container"]) => Ok(None),
            _ => Err(failure("container inspect", &output)),
        }
    }

    /// Removes the container (never its volumes: `rm` without `--volumes`) and makes it again.
    fn recreate(&self, spec: &Spec) -> Result<(), String> {
        let removed = self.docker(&strings(&["rm", "--force", &spec.name]), QUICK_TIMEOUT)?;
        if removed.status != 0 && !daemon_says(&removed, &["No such container"]) {
            return Err(failure("rm", &removed));
        }
        self.create(spec)
    }

    /// `docker run`, which may pull the image first.
    fn create(&self, spec: &Spec) -> Result<(), String> {
        let output = self.docker(&spec.run_args(), CREATE_TIMEOUT)?;
        // A failed `docker run` may have left a container behind: counted as a change all the same.
        self.changed.set(true);
        if output.status == 0 { Ok(()) } else { Err(format!("{} could not be started: {}", spec.name, failure("run", &output))) }
    }

    /// Waits until Postgres answers over TCP: the server the entrypoint starts to initialise a new volume listens on its
    /// socket only.
    fn await_postgres(&self) -> Result<(), String> {
        let name = &self.plan.names.postgres;
        let args = strings(&["exec", name, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]);
        let deadline = Instant::now() + self.plan.ready;
        loop {
            let output = self.docker(&args, QUICK_TIMEOUT)?;
            if output.status == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{name} is not ready after {}s ({}); see docker logs {name}",
                    self.plan.ready.as_secs(),
                    failure("exec pg_isready", &output)
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Makes sure the proxy runs and reports this Kiln's version; one that reports another is made again, once.
    fn ensure_proxy(&self, spec: &Spec, client: &ProxyClient) -> Result<(), String> {
        let mut done = self.ensure_container(spec)?;
        loop {
            let version = self.await_health(client)?;
            if version == self.plan.proxy_version {
                return Ok(());
            }
            if done == Done::Created {
                return Err(format!("{} reports version {version}, not {}", spec.name, self.plan.proxy_version));
            }
            eprintln!("kiln: {} reports version {version}, not {}; making it again", spec.name, self.plan.proxy_version);
            self.recreate(spec)?;
            done = Done::Created;
        }
    }

    /// The version the proxy reports, once it answers.
    fn await_health(&self, client: &ProxyClient) -> Result<String, String> {
        let deadline = Instant::now() + self.plan.ready;
        loop {
            match (self.health)(client) {
                Ok(version) => return Ok(version),
                Err(e) if Instant::now() >= deadline => {
                    let name = &self.plan.names.proxy;
                    return Err(format!("{name} does not answer after {}s: {e}; see docker logs {name}", self.plan.ready.as_secs()));
                }
                Err(_) => std::thread::sleep(POLL),
            }
        }
    }

    fn check_running(&self, name: &str) -> Result<(), String> {
        match self.container_facts(name)? {
            Some(facts) if facts.running && !facts.restarting => Ok(()),
            Some(_) => Err(format!("{name} is not running steadily; see docker logs {name}")),
            None => Err(format!("{name} is gone")),
        }
    }
}

/// The options every infrastructure container is run with.
fn hardened(network: &str) -> Vec<String> {
    let mut options = strings(&["--restart", "unless-stopped", "--network", network, "--cap-drop", "ALL", "--security-opt", "no-new-privileges"]);
    options.extend(log_limits(LOG_MAX_SIZE, LOG_MAX_FILES));
    options
}

/// A SHA-256 over the name and contents of every file OPA loads from the policy folder: the ones it knows by their ending,
/// in the folder and any below it, links followed as OPA follows them. Anything that cannot be read is an error.
fn policy_hash(dir: &Path) -> Result<String, String> {
    fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
        let unread = |path: &Path, e: std::io::Error| format!("the policy {} cannot be read: {e}", path.display());
        for entry in fs::read_dir(dir).map_err(|e| unread(dir, e))? {
            let path = entry.map_err(|e| unread(dir, e))?.path();
            let name = path.to_string_lossy();
            let loaded = [".rego", ".json", ".yaml", ".yml", ".tar.gz"].iter().any(|ending| name.ends_with(ending));
            match fs::metadata(&path) {
                Ok(facts) if facts.is_dir() => collect(&path, files)?,
                Err(e) if loaded => return Err(unread(&path, e)),
                _ if loaded => files.push(path),
                _ => {}
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    collect(dir, &mut files)?;
    files.sort();
    let mut all = Sha256::new();
    for path in files {
        let contents = fs::read(&path).map_err(|e| format!("the policy {} cannot be read: {e}", path.display()))?;
        let name = path.strip_prefix(dir).unwrap_or(&path).as_os_str().as_encoded_bytes();
        // Two digests of a fixed length each: no name or contents can pass for another file's.
        all.update(Sha256::digest(name));
        all.update(Sha256::digest(&contents));
    }
    Ok(all.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// A host path as `-v` takes it: absolute, and without the `:` and `,` that `-v` would read as separators.
fn mount_source(path: &Path) -> Result<String, String> {
    match path.to_str() {
        Some(text) if path.is_absolute() && !text.contains([':', ',']) => Ok(text.to_string()),
        _ => Err(format!("{} cannot be mounted into a container: it must be an absolute path without ':' or ','", path.display())),
    }
}

/// Makes the folder (and its parents) with mode 0700 when missing; `enforce` also sets 0700 on one already there.
fn private_dir(path: &Path, enforce: bool) -> Result<(), String> {
    DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|e| format!("{} cannot be made: {e}", path.display()))?;
    if enforce {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{} cannot be made private: {e}", path.display()))?;
    }
    Ok(())
}

/// Takes the lock on `path`, waiting while another process's `ensure` holds it.
fn wait_for_lock(path: &Path) -> Result<PassLock, String> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        if let Some(lock) = try_lock(path)? {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            return Err(format!("{} is still held after {}s by another Kiln setting up the infrastructure", path.display(), LOCK_WAIT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Writes the Postgres superuser's password to `<state_dir>/postgres/password` (0600, in a 0700 folder), atomically and
/// only when it differs; gives the file's path. The image's entrypoint reads it as root (with `DAC_OVERRIDE`) before it
/// drops to `postgres`, and only when it initialises a new volume.
fn write_postgres_password(state_dir: &Path, secret: &SecretString) -> Result<PathBuf, String> {
    let dir = state_dir.join("postgres");
    private_dir(&dir, true)?;
    let path = dir.join("password");
    let password = superuser_password(secret);
    let shown = path.display();
    if fs::read(&path).is_ok_and(|text| text == password.as_bytes()) {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| format!("{shown} cannot be made private: {e}"))?;
        return Ok(path);
    }
    // Created 0600, then renamed over the old file: a reader sees one or the other.
    let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(|e| format!("{shown} cannot be written: {e}"))?;
    file.write_all(password.as_bytes()).and_then(|()| file.as_file().sync_all()).map_err(|e| format!("{shown} cannot be written: {e}"))?;
    file.persist(&path).map_err(|e| format!("{shown} cannot be written: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::super::{ExecOutput, SandboxError};
    use super::*;
    use crate::sandbox::db::superuser_password;
    use crate::shared::source::SecretString;

    const KEY: &str = "made-up-provider-key-0123456789";
    const TOKEN: &str = "made-up-admin-token-0123456789";
    const DB_SECRET: &str = "made-up-db-secret-0123456789";

    struct FakeContainer {
        image: String,
        labels: BTreeMap<String, String>,
        running: bool,
        args: Vec<String>,
    }

    struct FakeNetwork {
        internal: bool,
        labels: BTreeMap<String, String>,
        subnet: String,
    }

    /// A Docker daemon in memory, and every command it was given.
    #[derive(Default)]
    struct World {
        images: BTreeSet<String>,
        networks: BTreeMap<String, FakeNetwork>,
        containers: BTreeMap<String, FakeContainer>,
        volumes: BTreeSet<String>,
        /// What `docker version` prints for the server.
        version: String,
        log: Vec<Vec<String>>,
    }

    struct Fake(RefCell<World>);

    fn ok(stdout: &str) -> ExecOutput {
        ExecOutput { status: 0, stdout: stdout.into(), stderr: String::new() }
    }

    fn daemon_error(text: &str) -> ExecOutput {
        ExecOutput { status: 1, stdout: String::new(), stderr: format!("Error response from daemon: {text}\n") }
    }

    impl World {
        fn docker(&mut self, args: &[String]) -> ExecOutput {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            match a.as_slice() {
                ["version", "--format", "{{.Server.Version}}"] => match self.version.as_str() {
                    "" => ExecOutput { status: 1, stdout: String::new(), stderr: "Cannot connect to the Docker daemon\n".into() },
                    version => ok(&format!("{version}\n")),
                },
                ["image", "inspect", "--format", _, image] => {
                    if self.images.contains(*image) {
                        ok("sha256:0123\n")
                    } else {
                        daemon_error(&format!("No such image: {image}"))
                    }
                }
                ["network", "inspect", "--format", _, name] => match self.networks.get(*name) {
                    Some(n) => ok(&format!(
                        "{}\n",
                        serde_json::json!({"internal": n.internal, "ipv6": false, "labels": n.labels, "ipam": [{"Subnet": n.subnet, "Gateway": "x"}]})
                    )),
                    None => daemon_error(&format!("network {name} not found")),
                },
                ["network", "create", rest @ ..] => {
                    let name = rest.last().unwrap().to_string();
                    let mut labels = BTreeMap::new();
                    for pair in rest.windows(2).filter(|w| w[0] == "--label") {
                        let (k, v) = pair[1].split_once('=').unwrap();
                        labels.insert(k.to_string(), v.to_string());
                    }
                    let subnet = format!("172.30.{}.0/24", self.networks.len());
                    self.networks.insert(name, FakeNetwork { internal: rest.contains(&"--internal"), labels, subnet });
                    ok("id\n")
                }
                ["container", "inspect", "--format", _, name] => match self.containers.get(*name) {
                    Some(c) => ok(&format!("{}\n", serde_json::json!({"image": c.image, "labels": c.labels, "running": c.running, "restarting": false}))),
                    None => daemon_error(&format!("No such container: {name}")),
                },
                ["run", "--detach", "--name", name, ..] => {
                    let at = a.iter().position(|x| self.images.contains(*x)).expect("an image this world has");
                    let mut labels = BTreeMap::new();
                    for pair in a[..at].windows(2).filter(|w| w[0] == "--label") {
                        let (k, v) = pair[1].split_once('=').unwrap();
                        labels.insert(k.to_string(), v.to_string());
                    }
                    for pair in a[..at].windows(2).filter(|w| w[0] == "-v") {
                        let source = pair[1].split(':').next().unwrap();
                        if !source.starts_with('/') {
                            self.volumes.insert(source.to_string());
                        }
                    }
                    if self.containers.contains_key(*name) {
                        return daemon_error("Conflict. The container name is already in use");
                    }
                    let c = FakeContainer { image: a[at].to_string(), labels, running: true, args: args.to_vec() };
                    self.containers.insert(name.to_string(), c);
                    ok("id\n")
                }
                ["rm", "--force", name] => {
                    self.containers.remove(*name);
                    ok("")
                }
                ["start", name] => match self.containers.get_mut(*name) {
                    Some(c) => {
                        c.running = true;
                        ok("")
                    }
                    None => daemon_error(&format!("No such container: {name}")),
                },
                ["exec", _, "pg_isready", ..] => ok(""),
                // No sandbox is running.
                ["ps", "--filter", "label=kiln.role", "--format", "{{.Names}}"] => ok(""),
                other => panic!("unexpected docker {other:?}"),
            }
        }
    }

    impl CommandRunner for Fake {
        fn run(&self, program: &str, args: &[String], _stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!(program, "docker");
            let mut world = self.0.borrow_mut();
            world.log.push(args.to_vec());
            Ok(world.docker(args))
        }
    }

    fn fake() -> Fake {
        let mut world = World { version: "29.10.2".into(), ..World::default() };
        for image in [format!("kiln-proxy:{PROXY_VERSION}"), "openpolicyagent/opa:1.23.3".into(), "postgres:18.7".into()] {
            world.images.insert(image);
        }
        Fake(RefCell::new(world))
    }

    fn secret_file(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn config(dir: &Path) -> SandboxConfig {
        std::fs::create_dir_all(dir.join("policy")).unwrap();
        SandboxConfig {
            image: "kiln-toolchain:2".into(),
            api_key_file: secret_file(dir, "key", KEY),
            admin_token_file: secret_file(dir, "token", TOKEN),
            db_secret_file: secret_file(dir, "db-secret", DB_SECRET),
            policy_dir: dir.join("policy"),
            state_dir: dir.join("state"),
            admin_port: 47830,
            db_connection_limit: 20,
            db_statement_timeout_secs: 600,
        }
    }

    fn plan() -> Plan {
        Plan { ready: Duration::from_millis(200), ..Plan::kiln() }
    }

    fn healthy(_: &ProxyClient) -> Result<String, String> {
        Ok(PROXY_VERSION.to_string())
    }

    fn ensure_in(fake: &Fake, cfg: &SandboxConfig) -> Result<Infra, String> {
        ensure_with(fake, cfg, &plan(), &healthy)
    }

    /// The commands of the log that change something.
    fn changes(fake: &Fake) -> Vec<String> {
        let log = &fake.0.borrow().log;
        log.iter()
            .filter(|a| !a.contains(&"inspect".to_string()) && !["exec", "version"].contains(&a[0].as_str()))
            .map(|a| a[..a.len().min(4)].join(" "))
            .collect()
    }

    fn run_args(fake: &Fake, name: &str) -> Vec<String> {
        fake.0.borrow().containers.get(name).unwrap_or_else(|| panic!("{name} is not running")).args.clone()
    }

    /// The value after each `flag` in `args`.
    fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect()
    }

    fn published(args: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            if arg == "-p" || arg == "--publish" {
                out.push(args[i + 1].clone());
            } else if arg.starts_with("--publish") || arg == "-P" || arg.starts_with("-p") && arg.len() > 2 {
                out.push(arg.clone());
            }
        }
        out
    }

    #[test]
    fn a_missing_container_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();

        let world = fake.0.borrow();
        let egress = &world.networks["kiln-egress"];
        assert!(!egress.internal && egress.labels.get("kiln.infra").map(String::as_str) == Some("true"));
        let db_net = &world.networks["kiln-db"];
        assert!(db_net.internal && db_net.labels.get("kiln.infra").map(String::as_str) == Some("true"));
        for name in ["kiln-opa", "kiln-postgres", "kiln-proxy"] {
            let c = &world.containers[name];
            assert!(c.running);
            assert_eq!(c.labels.get("kiln.infra").map(String::as_str), Some("true"), "{name}");
            assert!(c.labels.get("kiln.version").is_some_and(|v| !v.is_empty()), "{name}");
            for (flag, value) in [("--restart", "unless-stopped"), ("--cap-drop", "ALL"), ("--security-opt", "no-new-privileges")] {
                assert_eq!(values(&c.args, flag), [value], "{name} {flag}");
            }
            // The options are json-file's: named, so that a daemon with another default does not refuse them.
            assert_eq!(values(&c.args, "--log-driver"), ["json-file"], "{name}");
            assert_eq!(values(&c.args, "--log-opt"), ["max-size=50m", "max-file=5"], "{name}");
        }
        drop(world);

        let opa = run_args(&fake, "kiln-opa");
        let policy = format!("{}:/policy:ro", cfg.policy_dir.display());
        assert_eq!(values(&opa, "--network"), ["kiln-egress"]);
        assert_eq!(values(&opa, "-v"), [policy.as_str()]);
        assert!(opa.contains(&"--read-only".to_string()));
        let at = opa.iter().position(|a| a == "openpolicyagent/opa:1.23.3").unwrap();
        assert_eq!(opa[at + 1..].join(" "), "run --server --disable-telemetry --addr :8181 --log-level info --set decision_logs.console=true /policy");

        let postgres = run_args(&fake, "kiln-postgres");
        assert_eq!(values(&postgres, "--network"), ["kiln-db"]);
        let password = cfg.state_dir.join("postgres/password");
        let mounts = values(&postgres, "-v");
        assert!(mounts.contains(&"kiln-postgres-data:/var/lib/postgresql"), "{mounts:?}");
        assert!(mounts.contains(&format!("{}:/run/kiln/postgres-password:ro", password.display()).as_str()), "{mounts:?}");
        assert_eq!(values(&postgres, "--env"), ["POSTGRES_PASSWORD_FILE=/run/kiln/postgres-password"]);
        assert_eq!(values(&postgres, "--cap-add"), ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID"]);
        assert_eq!(postgres.last().unwrap(), "postgres:18.7");
        // The password, derived from the database secret, 0600 in a 0700 folder; Postgres reads it as root.
        let expected = superuser_password(&SecretString::new(DB_SECRET.into()));
        assert_eq!(std::fs::read_to_string(&password).unwrap(), expected);
        assert_eq!(std::fs::metadata(&password).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(password.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        let ready = fake.0.borrow().log.iter().any(|a| a[..3] == ["exec", "kiln-postgres", "pg_isready"]);
        assert!(ready, "Postgres is asked whether it is ready");

        let proxy = run_args(&fake, "kiln-proxy");
        assert_eq!(values(&proxy, "--network"), ["kiln-egress"]);
        let mounts = values(&proxy, "-v");
        let usage = cfg.state_dir.join("usage");
        assert_eq!(
            mounts,
            [
                format!("{}:/run/kiln/api-key:ro", cfg.api_key_file.display()),
                format!("{}:/run/kiln/admin-token:ro", cfg.admin_token_file.display()),
                format!("{}:/var/lib/kiln-proxy", usage.display()),
            ]
        );
        assert_eq!(std::fs::metadata(&usage).unwrap().permissions().mode() & 0o777, 0o700);
        let at = proxy.iter().position(|a| a == &format!("kiln-proxy:{PROXY_VERSION}")).unwrap();
        let command = proxy[at + 1..].join(" ");
        assert!(command.starts_with("proxy --key-file /run/kiln/api-key --admin-token-file /run/kiln/admin-token --opa http://kiln-opa:8181 --usage-file /var/lib/kiln-proxy/usage.json --admin-from "), "{command}");
        assert!(cfg.state_dir.join("infra.lock").exists());

        // No secret is ever in an argument vector.
        for args in &fake.0.borrow().log {
            for secret in [KEY, TOKEN, DB_SECRET, expected.as_str()] {
                assert!(!args.iter().any(|a| a.contains(secret)), "{args:?}");
            }
        }
    }

    #[test]
    fn ensure_says_whether_it_changed_anything() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        assert!(ensure_in(&fake, &cfg).unwrap().changed, "everything was made");
        assert!(!ensure_in(&fake, &cfg).unwrap().changed, "everything was left alone");
        fake.0.borrow_mut().containers.get_mut("kiln-proxy").unwrap().running = false;
        assert!(ensure_in(&fake, &cfg).unwrap().changed, "the proxy was started");
        fake.0.borrow_mut().containers.remove("kiln-postgres");
        assert!(ensure_in(&fake, &cfg).unwrap().changed, "the database was made again");
    }

    #[test]
    fn the_backends_ensure_registers_the_running_sandboxes_again_only_when_it_changed_something() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        let asked = |fake: &Fake| fake.0.borrow().log.iter().filter(|a| a[0] == "ps").count();
        ensure_for_backend_with(&fake, &cfg, &plan(), &healthy).unwrap();
        assert_eq!(asked(&fake), 1, "the proxy was made: the running sandboxes are looked for");
        ensure_for_backend_with(&fake, &cfg, &plan(), &healthy).unwrap();
        assert_eq!(asked(&fake), 1, "nothing changed: nothing to register again");
    }

    #[test]
    fn a_running_current_container_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        fake.0.borrow_mut().log.clear();
        ensure_in(&fake, &cfg).unwrap();
        assert_eq!(changes(&fake), Vec::<String>::new());
    }

    #[test]
    fn a_stopped_current_container_is_started() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        fake.0.borrow_mut().containers.get_mut("kiln-opa").unwrap().running = false;
        fake.0.borrow_mut().log.clear();
        ensure_in(&fake, &cfg).unwrap();
        assert_eq!(changes(&fake), ["start kiln-opa"]);
    }

    #[test]
    fn a_container_of_another_version_is_recreated_and_its_volume_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        {
            let mut world = fake.0.borrow_mut();
            world.containers.get_mut("kiln-postgres").unwrap().labels.insert("kiln.version".into(), "older".into());
            world.images.insert("openpolicyagent/opa:1.0.0".into());
            world.containers.get_mut("kiln-opa").unwrap().image = "openpolicyagent/opa:1.0.0".into();
            world.log.clear();
        }
        ensure_in(&fake, &cfg).unwrap();
        assert_eq!(changes(&fake), ["rm --force kiln-opa", "run --detach --name kiln-opa", "rm --force kiln-postgres", "run --detach --name kiln-postgres"]);
        let world = fake.0.borrow();
        assert_eq!(world.containers["kiln-opa"].image, "openpolicyagent/opa:1.23.3");
        assert_ne!(world.containers["kiln-postgres"].labels["kiln.version"], "older");
        assert!(values(&world.containers["kiln-postgres"].args, "-v").contains(&"kiln-postgres-data:/var/lib/postgresql"));
        assert!(world.volumes.contains("kiln-postgres-data"));
        assert!(!world.log.iter().any(|a| a[0] == "volume"), "the volume is never touched");
    }

    #[test]
    fn a_changed_policy_makes_opa_again_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        std::fs::write(cfg.policy_dir.join("kiln.rego"), "package kiln\n").unwrap();
        std::fs::write(cfg.policy_dir.join("data.json"), r#"{"registries": []}"#).unwrap();
        std::fs::create_dir(cfg.policy_dir.join("more")).unwrap();
        std::fs::write(cfg.policy_dir.join("more/extra.yaml"), "a: 1\n").unwrap();
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        let ensured = |what: &str, expected: &[&str]| {
            fake.0.borrow_mut().log.clear();
            ensure_in(&fake, &cfg).unwrap();
            assert_eq!(changes(&fake), expected, "{what}");
        };
        ensured("nothing changed", &[]);
        // What OPA does not load does not count: Finder's own file, a note.
        std::fs::write(cfg.policy_dir.join(".DS_Store"), "x").unwrap();
        std::fs::write(cfg.policy_dir.join("README.md"), "x").unwrap();
        ensured("files OPA does not load", &[]);
        let again = ["rm --force kiln-opa", "run --detach --name kiln-opa"];
        std::fs::write(cfg.policy_dir.join("data.json"), r#"{"registries": ["registry.example.test"]}"#).unwrap();
        ensured("the data", &again);
        std::fs::write(cfg.policy_dir.join("kiln.rego"), "package kiln\n\ndefault x := 1\n").unwrap();
        ensured("the policy", &again);
        std::fs::write(cfg.policy_dir.join("more/extra.yaml"), "a: 2\n").unwrap();
        ensured("a file in a folder below", &again);
        std::fs::rename(cfg.policy_dir.join("more/extra.yaml"), cfg.policy_dir.join("more/other.yaml")).unwrap();
        ensured("another name", &again);
        std::fs::remove_file(cfg.policy_dir.join("more/other.yaml")).unwrap();
        ensured("a file gone", &again);
        ensured("nothing changed since", &[]);
    }

    #[test]
    fn a_policy_that_cannot_be_read_is_an_error_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        // A link to nothing, which no user can read (root, too, may run the tests).
        std::os::unix::fs::symlink(dir.path().join("missing"), cfg.policy_dir.join("kiln.rego")).unwrap();
        let fake = fake();
        let err = ensure_in(&fake, &cfg).err().unwrap();
        assert!(err.contains("kiln.rego"), "{err}");
        assert!(fake.0.borrow().log.is_empty() && !cfg.state_dir.exists(), "nothing was made or asked");
        // No folder at all.
        std::fs::remove_dir_all(&cfg.policy_dir).unwrap();
        let err = ensure_in(&fake, &cfg).err().unwrap();
        assert!(err.contains(&cfg.policy_dir.display().to_string()), "{err}");
        assert!(fake.0.borrow().log.is_empty());
    }

    #[test]
    fn a_proxy_that_reports_another_version_is_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        fake.0.borrow_mut().log.clear();
        let asked = RefCell::new(0);
        let stale_then_current = |_: &ProxyClient| {
            *asked.borrow_mut() += 1;
            Ok(if *asked.borrow() == 1 { "0000000".to_string() } else { PROXY_VERSION.to_string() })
        };
        ensure_with(&fake, &cfg, &plan(), &stale_then_current).unwrap();
        assert_eq!(changes(&fake), ["rm --force kiln-proxy", "run --detach --name kiln-proxy"]);
        // A proxy that keeps reporting another version is an error.
        let stale = |_: &ProxyClient| Ok("0000000".to_string());
        let err = ensure_with(&fake, &cfg, &plan(), &stale).err().unwrap();
        assert!(err.contains("0000000") && err.contains(PROXY_VERSION), "{err}");
    }

    #[test]
    fn opa_and_postgres_publish_no_port() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        ensure_in(&fake, &cfg).unwrap();
        for name in ["kiln-opa", "kiln-postgres"] {
            assert_eq!(published(&run_args(&fake, name)), Vec::<String>::new(), "{name}");
        }
        assert!(!values(&run_args(&fake, "kiln-postgres"), "--network").contains(&"kiln-egress"), "Postgres has no route out");
    }

    #[test]
    fn the_proxy_admin_port_is_published_on_loopback_only() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        let infra = ensure_in(&fake, &cfg).unwrap();
        let proxy = run_args(&fake, "kiln-proxy");
        assert_eq!(published(&proxy), ["127.0.0.1:47830:3130"]);
        // Only the egress network's own range (where Docker hands the host's connections from) is served the admin API.
        let subnet = fake.0.borrow().networks["kiln-egress"].subnet.clone();
        assert_eq!(values(&proxy, "--admin-from"), [subnet.as_str()]);
        let (uid, gid) = plan().user;
        assert_eq!(values(&proxy, "--user"), [format!("{uid}:{gid}").as_str()]);
        // No variable: `SSL_CERT_FILE` would change which provider the proxy gives the key to.
        assert!(!proxy.iter().any(|arg| arg == "-e" || arg.starts_with("--env")), "{proxy:?}");
        let _ = infra.proxy;
    }

    #[test]
    fn a_missing_proxy_image_names_the_build_script() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        fake.0.borrow_mut().images.remove(&format!("kiln-proxy:{PROXY_VERSION}"));
        // `ensure` itself: it stops before anything would ask the proxy.
        let err = ensure(&fake, &cfg).err().unwrap();
        assert!(err.contains("crates/kiln-runtime/sandbox/build-proxy-image.sh") && err.contains(PROXY_VERSION), "{err}");
        assert_eq!(changes(&fake), Vec::<String>::new(), "nothing is started");
    }

    #[test]
    fn a_container_or_network_of_that_name_that_kiln_did_not_make_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let fake = fake();
        let foreign = FakeContainer { image: "postgres:18.7".into(), labels: BTreeMap::new(), running: true, args: vec![] };
        fake.0.borrow_mut().containers.insert("kiln-postgres".into(), foreign);
        let err = ensure_in(&fake, &cfg).err().unwrap();
        assert!(err.contains("kiln-postgres") && err.contains("kiln.infra"), "{err}");
        assert!(fake.0.borrow().containers["kiln-postgres"].labels.is_empty(), "it is left as it is");

        let fake = self::fake();
        let net = FakeNetwork { internal: false, labels: BTreeMap::new(), subnet: "172.31.0.0/16".into() };
        fake.0.borrow_mut().networks.insert("kiln-egress".into(), net);
        let err = ensure_in(&fake, &cfg).err().unwrap();
        assert!(err.contains("kiln-egress") && err.contains("kiln.infra"), "{err}");
    }

    #[test]
    fn a_secret_file_others_can_read_is_refused_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        std::fs::set_permissions(&cfg.api_key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let fake = fake();
        let err = ensure_in(&fake, &cfg).err().unwrap();
        assert!(err.contains("owner only"), "{err}");
        assert!(fake.0.borrow().log.is_empty());
    }

    #[test]
    fn a_docker_engine_older_than_28_or_of_no_known_version_is_refused_before_anything_is_made() {
        for (version, good) in
            [("26.1.4", false), ("27.5.1", false), ("28.0.0", true), ("29.10.2", true), ("garbage", false), ("29garbage", false), ("29", false), ("", false)]
        {
            let dir = tempfile::tempdir().unwrap();
            let cfg = config(dir.path());
            let fake = fake();
            fake.0.borrow_mut().version = version.into();
            let done = ensure_in(&fake, &cfg);
            assert_eq!(done.is_ok(), good, "{version}: {:?}", done.err());
            if let Err(why) = done {
                assert!(why.contains("Docker Engine 28"), "{version}: {why}");
                assert_eq!(fake.0.borrow().log.len(), 1, "{version}: only the version is asked");
                assert!(!cfg.state_dir.exists(), "{version}: nothing is made");
            }
        }
    }

    /// Runs `docker` on the host; the status and stdout (trimmed).
    fn host(args: &[&str]) -> (i32, String) {
        let out = std::process::Command::new("docker").args(args).stdin(std::process::Stdio::null()).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Everything the live test makes, removed however it ends.
    struct Throwaway(Names);

    impl Drop for Throwaway {
        fn drop(&mut self) {
            let n = &self.0;
            for container in [&n.proxy, &n.opa, &n.postgres] {
                host(&["rm", "--force", container]);
            }
            for network in [&n.egress, &n.db_network] {
                host(&["network", "rm", network]);
            }
            host(&["volume", "rm", &n.volume]);
        }
    }

    /// Needs Docker, `openpolicyagent/opa:1.23.3`, `postgres:18.7` and a proxy image (`KILN_LIVE_PROXY_IMAGE`, default
    /// `kiln-proxy:<this commit>` from `build-proxy-image.sh`; its tag is the version `/health` must report):
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::infra::tests::the_infrastructure_comes_up_and_stays_current_live --ignored --nocapture`.
    /// Everything it makes has names of its own (`kiln-infra-live-<pid>-…`) and is removed at the end.
    #[test]
    #[ignore = "needs Docker and the proxy, OPA and Postgres images; makes and removes throwaway containers, networks and a volume"]
    fn the_infrastructure_comes_up_and_stays_current_live() {
        let prefix = format!("kiln-infra-live-{}", std::process::id());
        let _cleanup = Throwaway(Names::prefixed(&prefix));
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        // A copy of the default policy, since the test changes it.
        const DATA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy/data.json"));
        std::fs::write(cfg.policy_dir.join("data.json"), DATA).unwrap();
        std::fs::write(cfg.policy_dir.join("kiln.rego"), include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy/kiln.rego"))).unwrap();
        cfg.admin_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let proxy_image = std::env::var("KILN_LIVE_PROXY_IMAGE").unwrap_or_else(|_| format!("kiln-proxy:{PROXY_VERSION}"));
        let proxy_version = proxy_image.rsplit_once(':').unwrap().1.to_string();
        let plan = Plan { names: Names::prefixed(&prefix), proxy_image, proxy_version: proxy_version.clone(), ready: Duration::from_secs(120), ..Plan::kiln() };
        let n = &plan.names;
        let ensure_live = || ensure_with(&Process, &cfg, &plan, &ProxyClient::health);
        let id = |name: &str| host(&["container", "inspect", "--format", "{{.Id}}", name]).1;
        let state = |name: &str| host(&["container", "inspect", "--format", "{{.State.Status}} {{index .Config.Labels \"kiln.version\"}}", name]).1;

        // From nothing: all three come up, the admin API answers from the host, and the database takes Kiln's SQL.
        let infra = ensure_live().unwrap();
        assert_eq!(infra.proxy.health().unwrap(), proxy_version);
        assert_eq!(infra.proxy.list().unwrap(), vec![], "the admin API answers the host, with the token");
        infra.db.ensure_role("WI-LIVE-1").unwrap();
        for name in [&n.opa, &n.postgres, &n.proxy] {
            assert!(state(name).starts_with("running "), "{name}: {}", state(name));
        }
        // The superuser's password is the one derived from the database secret: Postgres read the file.
        let address = host(&["container", "inspect", "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", &n.postgres]).1;
        let env = dir.path().join("superuser.env");
        let password = superuser_password(&SecretString::new(DB_SECRET.into()));
        std::fs::write(&env, format!("PGPASSWORD={password}\n")).unwrap();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
        let login = host(&["exec", "--env-file", env.to_str().unwrap(), &n.postgres, "psql", "-X", "-At", "-h", &address, "-U", "postgres", "-c", "SELECT 1"]);
        assert_eq!(login, (0, "1".to_string()), "the superuser logs in over the network with the derived password");
        let ids: Vec<String> = [&n.opa, &n.postgres, &n.proxy].map(|name| id(name)).to_vec();

        // Again: nothing is touched.
        ensure_live().unwrap();
        assert_eq!([&n.opa, &n.postgres, &n.proxy].map(|name| id(name)).to_vec(), ids);

        // A stopped container is started, not made again.
        assert_eq!(host(&["stop", &n.opa]).0, 0);
        ensure_live().unwrap();
        assert_eq!(id(&n.opa), ids[0]);
        assert!(state(&n.opa).starts_with("running "));

        // A changed policy makes OPA again, and OPA answers by the new one (asked from the proxy's network).
        std::fs::write(cfg.policy_dir.join("data.json"), DATA.replace("registry.npmjs.org", "registry.example.test")).unwrap();
        ensure_live().unwrap();
        assert_ne!(id(&n.opa), ids[0], "OPA was made again");
        assert_eq!([&n.postgres, &n.proxy].map(|name| id(name)).to_vec(), ids[1..], "the others are left alone");
        let ids = [&n.opa, &n.postgres, &n.proxy].map(|name| id(name)).to_vec();

        // Postgres of another version (a container on the same volume with an older label) is made again, and the volume
        // with the role in it is kept.
        let current = state(&n.postgres);
        assert_eq!(host(&["rm", "--force", &n.postgres]).0, 0);
        let volume = format!("{}:/var/lib/postgresql", n.volume);
        let older = host(&[
            "run",
            "--detach",
            "--name",
            &n.postgres,
            "--label",
            "kiln.infra=true",
            "--label",
            "kiln.version=18.7-older",
            "--network",
            &n.db_network,
            "-v",
            &volume,
            "--env",
            "POSTGRES_PASSWORD=made-up-older-password",
            "postgres:18.7",
        ]);
        assert_eq!(older.0, 0);
        let infra = ensure_live().unwrap();
        assert_ne!(id(&n.postgres), older.1);
        assert_eq!(state(&n.postgres), current);
        let roles =
            host(&["exec", "-u", "postgres", &n.postgres, "psql", "-X", "-At", "-c", "SELECT count(*) FROM pg_roles WHERE rolname LIKE 'kiln_wi_wi_live_1_%'"]);
        assert_eq!(roles, (0, "1".to_string()), "the role made before is still there: the volume was kept");
        assert_eq!(infra.proxy.health().unwrap(), proxy_version);
        assert_eq!([&n.opa, &n.proxy].map(|name| id(name)).to_vec(), [ids[0].clone(), ids[2].clone()], "the others are left alone");
    }

    #[test]
    fn the_sandbox_runs_as_the_user_and_group_kiln_runs_as() {
        let id = |flag| {
            let out = std::process::Command::new("id").arg(flag).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().parse::<u32>().unwrap()
        };
        assert_eq!(Plan::kiln().user, (id("-u"), id("-g")));
    }
}
