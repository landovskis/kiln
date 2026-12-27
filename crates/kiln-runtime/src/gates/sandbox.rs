//! The gate and app sandbox runner: the one place branch code runs for a code-flow issue. A job is a copy of the issue's
//! workspace in a fresh Docker sandbox that first has the registries and a trusted provisioning script, then fetches the
//! locked dependencies as the restricted user, then loses its network for good, and only then runs the trusted `gate.py`
//! (or, for the app step, the job's command). Whatever happens, the sandbox is removed.
//!
//! Fail closed: any failure before the gate run destroys the sandbox and answers `REFUSED gate sandbox: <why>` with
//! exit 2; a failed `set_network(None)` means nothing from the branch runs at all. No secret is ever put in an
//! argument vector, an environment or a log: the sandbox holds no credential (the restricted user is made here, without
//! the model's), and the only environment of the run is the throwaway database's URL, the port and fixed paths. The
//! database is the sandbox's own on the shared Postgres, made by `Sandbox::create` and dropped by `Sandbox::remove`; its
//! URL reaches the run through the exec's private environment file, never an argument vector.
//!
//! The hidden command `kiln gate-sandbox run --job <json> --config <toml>` runs one job with the real Docker sandbox and
//! prints the gate's output on standard output, so `bgstep` writes the `.out` and `.exit` files around it; the files the
//! job names are written into the job's `out_dir`, and what was dropped is told on standard error.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{Config, GateSandboxConfig, load};
use crate::gates::cmd::{GateVerdict, verdict};
use crate::proxy::DEFAULT_TUNNEL_PORT;
use crate::sandbox::Caller;
use crate::sandbox::claude_cmd::new_nonce;
use crate::sandbox::db::POSTGRES_PORT;
use crate::sandbox::docker_net::{POSTGRES_CONTAINER, PROXY_CONTAINER};
use crate::sandbox::runner::{HOME, RUNTIME_DIR, describe, named};
use crate::sandbox::{ExecUser, Network, Sandbox, SandboxError, SandboxSpec, backends, install_signal_handlers, interrupted};
use kiln_core::sandbox::{StaleInfra, Swept};

/// The prefix of every gate sandbox's name; the sweep at the start of a job removes the stale ones.
pub const GATE_PREFIX: &str = "kiln-gate-";
/// Where the clone is inside the sandbox: the path `provision.sh` expects.
pub(crate) const CLONE: &str = "/work/repo";
/// The station user's own cargo home (the image's is read-only to it): what the fetch downloads, the run reads.
pub(crate) const CARGO_HOME: &str = "/home/station/.cargo";
/// The image's rustup home, readable by every user.
pub(crate) const RUSTUP_HOME: &str = "/opt/kiln/rustup";

/// The root steps that put the workspace at `CLONE`. The clone `Sandbox::create` made of a plain repository is moved. A linked worktree
/// is mounted read-only, and the sandbox's own clone is made from that mount: a copy of the worktree
/// would keep its `.git` file, which points at the host's git directory.
pub(crate) fn place_workspace(workspace: &std::path::Path) -> Vec<Vec<String>> {
    if crate::sandbox::worktree_common_dir(workspace).is_some() {
        return crate::sandbox::clone_worktree(CLONE);
    }
    vec![vec!["mv".to_string(), workspace.to_string_lossy().into_owned(), CLONE.to_string()]]
}
pub(crate) const MAIN_MOUNT: &str = "/opt/kiln/main";
/// The factory folder (`factory_dir`), mounted read-only: the gate and the capture script.
pub(crate) const FACTORY_MOUNT: &str = "/opt/kiln/factory";
pub(crate) const TILES_MOUNT: &str = "/opt/kiln/tiles";
/// The trusted `gate.py`, run in place from the factory folder's mount: it imports its own siblings (`accept`, `ci`,
/// `faults`), so a one-file copy would not run. `--main` tells it where CI's rules are.
const GATE_PY: &str = "/opt/kiln/factory/scripts/gate.py";
/// The toolchain the fetch is pinned to (provision.sh installs it), so a branch's `rust-toolchain.toml` cannot choose one.
const TOOLCHAIN: &str = "stable";
const TRUSTED_HOME: &str = "/opt/kiln/home";
pub(crate) const PROVISION_PATH: &str = "/opt/kiln/provision.sh";
pub(crate) const BROWSERS: &str = "/opt/kiln/browsers";
/// Inputs the job gives the gate (the faults) and the folder the named outputs are read from.
const IN_DIR: &str = "/tmp/gate-in";
const OUT_DIR: &str = "/tmp/gate-out";
const FAULTS_PATH: &str = "/tmp/gate-in/faults.json";
/// How the builds of a gate and of a station are made: as CI makes them, without debug info or incremental state. The sandbox is
/// thrown away and no gate reads either, and with them the compiler needs more memory than the sandbox has.
pub(crate) const BUILD_ENV: [(&str, &str); 3] = [("CARGO_INCREMENTAL", "0"), ("CARGO_PROFILE_DEV_DEBUG", "0"), ("CARGO_PROFILE_TEST_DEBUG", "0")];

pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Provisioning installs packages and compiles tools; fetching downloads the locks' crates and packages.
pub(crate) const PROVISION_TIMEOUT: Duration = Duration::from_secs(1800);
const FETCH_TIMEOUT: Duration = Duration::from_secs(1800);
const NETWORK_SLACK: Duration = Duration::from_secs(300);
pub const MAX_FILE: u64 = 8 * 1024 * 1024;
pub const MAX_TOTAL: u64 = 32 * 1024 * 1024;
/// How much of a refusal is shown: enough for the longest reason with its remedy at the end, and bounded all the same.
const REASON_CHARS: usize = 1000;
/// How long the sandbox's database may take to answer, in seconds.
const DATABASE_WAIT: &str = "10";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateSandboxJob {
    pub issue: String,
    /// `red`, `green`, `tests` or `app`.
    pub step: String,
    /// The issue's worktree on the host: the sandbox is cloned from it, never mounted writable.
    pub workspace: PathBuf,
    /// The main checkout: mounted read-only, the source of CI's rules and `Cargo.lock`.
    pub main: PathBuf,
    /// The factory folder: mounted read-only, the source of the trusted `gate.py`.
    pub factory: PathBuf,
    pub head: String,
    pub base: String,
    pub red: Option<String>,
    pub port: u16,
    pub faults_file: Option<PathBuf>,
    pub proved: Option<String>,
    pub out_dir: PathBuf,
    pub timeout: Duration,
    /// The app step's command, run instead of `gate.py`.
    pub command: Option<Vec<String>>,
    /// The restricted user's numeric id (the station sandboxes' `restricted_uid`).
    pub restricted_uid: u32,
    /// The files to read out of the sandbox's output folder, by name.
    pub outputs: Vec<String>,
    /// The tests gate's: the output (one of `outputs`) its full report is written to (`--brief --report`); no other step has one.
    pub report: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobResult {
    pub exit: i32,
    pub out: String,
    pub files: Vec<(String, Vec<u8>)>,
    /// Outputs not returned, each with its reason (a bad name or size, a wrong picture, a file that is not there).
    pub dropped: Vec<String>,
}

const REFUSED: i32 = 2;

fn refused(why: &str) -> JobResult {
    let why: String = why.chars().take(REASON_CHARS).collect();
    JobResult { exit: REFUSED, out: format!("REFUSED gate sandbox: {why}\n"), files: vec![], dropped: vec![] }
}

fn hex(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A revision name the gate takes: not an option, no space or control character.
fn plain_ref(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The kinds of file a job may take out of a sandbox.
const OUTPUT_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".txt", ".json", ".log"];

/// An output name: `[A-Za-z0-9._-]{1,64}`, not a dot name, ending in one of `OUTPUT_EXTENSIONS`.
fn valid_output_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && OUTPUT_EXTENSIONS.iter().any(|ext| name.ends_with(ext) && name.len() > ext.len())
}

pub(crate) fn valid_job(job: &GateSandboxJob) -> Result<(), String> {
    if !job.issue.strip_prefix("CLM-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return Err("the issue is not a CLM number".into());
    }
    if !["red", "green", "tests", "app"].contains(&job.step.as_str()) {
        return Err("the step is not red, green, tests or app".into());
    }
    if !hex(&job.head) || !plain_ref(&job.base) || job.red.as_deref().is_some_and(|r| !hex(r)) || job.proved.as_deref().is_some_and(|p| !hex(p)) {
        return Err("a head, base, red or proved revision is not a revision".into());
    }
    if (job.step == "green") != job.red.is_some() {
        return Err("green needs a red commit and no other step takes one".into());
    }
    if (job.step == "tests") != job.faults_file.is_some() {
        return Err("tests needs the faults file and no other step takes one".into());
    }
    match (&job.command, job.step.as_str()) {
        (Some(command), "app") if !command.is_empty() => {}
        (None, "app") => return Err("the app step needs a command".into()),
        (Some(_), _) => return Err("only the app step takes a command".into()),
        _ => {}
    }
    if job.outputs.iter().any(|n| !valid_output_name(n)) {
        return Err("an output name is not [A-Za-z0-9._-]{1,64}".into());
    }
    match (&job.report, job.step.as_str()) {
        (Some(report), "tests") if job.outputs.contains(report) => {}
        (Some(_), "tests") => return Err("the report is not one of the outputs".into()),
        (None, "tests") => return Err("the tests gate needs a report output".into()),
        (Some(_), _) => return Err("only the tests gate takes a report".into()),
        _ => {}
    }
    if job.timeout.is_zero() || !job.workspace.is_absolute() || !job.main.is_absolute() || !job.factory.is_absolute() {
        return Err("the timeout, the workspace, the main checkout or the factory folder is not usable".into());
    }
    Ok(())
}

/// How long a whole job may take when its gate may run `gate_timeout`: the provisioning, the fetch and the closing of the network come
/// first. The caller's step lease must last this long, or a job still provisioning would read as dead and be started again.
pub fn lease_for(gate_timeout: Duration) -> Duration {
    gate_timeout + PROVISION_TIMEOUT + FETCH_TIMEOUT + NETWORK_SLACK + Duration::from_secs(600)
}

/// The start time inside a gate sandbox's name (`kiln-gate-<epoch>-<fragment>`); `None` for any other.
fn started_at(name: &str) -> Option<i64> {
    let (epoch, fragment) = name.strip_prefix(GATE_PREFIX)?.split_once('-')?;
    (!fragment.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit())).then(|| epoch.parse().ok()).flatten()
}

/// What a sweep of the gate sandboxes did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GateSweep {
    pub removed: Vec<String>,
    /// The sandboxes that could not be removed, with why.
    pub failed: Vec<(String, String)>,
    /// The work-item networks swept after the sandboxes.
    pub infra: Swept,
}

/// Removes the gate sandboxes a dead run left: older than the longest a job can take, or of an unknown name. A younger
/// one may be another job's, running now, and is left alone (as the model stations' sweep does). Only names with
/// [`GATE_PREFIX`] are ever touched. `this_timeout` is the timeout of the job that asks (zero at start-up): the age is the
/// longest any job may run, not this one's, since another job, with a longer timeout, may be running now. Then `infra` sweeps
/// the work-item networks no sandbox is on (never the database roles: only the daemon knows every repository's work
/// items, see `sandbox::stale`). `Err` is a listing that failed: nothing was removed.
pub fn sweep_stale(sandbox: &dyn Sandbox, infra: &dyn StaleInfra, now: i64, cfg: &GateSandboxConfig, this_timeout: Duration) -> Result<GateSweep, String> {
    let configured = [cfg.red_timeout_min, cfg.green_timeout_min, cfg.app_timeout_min].into_iter().map(|m| Duration::from_secs(u64::from(m) * 60));
    let longest = configured.fold(this_timeout, Duration::max);
    let max_age = lease_for(longest).as_secs();
    let oldest_live = now.saturating_sub(i64::try_from(max_age).unwrap_or(i64::MAX));
    let names = sandbox.list_named(GATE_PREFIX).map_err(|e| describe(&e))?;
    let mut sweep = GateSweep::default();
    for name in names.into_iter().filter(|n| n.starts_with(GATE_PREFIX)) {
        if started_at(&name).is_none_or(|t| t < oldest_live) {
            match sandbox.remove(&name) {
                Ok(()) => sweep.removed.push(name),
                Err(e) => sweep.failed.push((name, describe(&e))),
            }
        }
    }
    sweep.infra = infra.sweep();
    Ok(sweep)
}

fn remove_stale(sandbox: &dyn Sandbox, infra: &dyn StaleInfra, now: i64, cfg: &GateSandboxConfig, job: &GateSandboxJob) {
    let _ = sweep_stale(sandbox, infra, now, cfg, job.timeout);
}

/// Removes the sandbox when it goes out of scope, a panic or an early return included.
struct Destroy<'a> {
    sandbox: &'a dyn Sandbox,
    name: String,
}

impl Drop for Destroy<'_> {
    fn drop(&mut self) {
        let _ = self.sandbox.remove(&self.name);
    }
}

/// The environment of the fetch: `base_env` and the settings that a branch's configuration could otherwise change into a
/// program to run. Residual (not neutralised): a `[source]`/`[patch]` in a `.cargo/config.toml` found above `/` (none), cargo's
/// `[env]` and `[alias]` tables (a fetch uses no alias and builds nothing), and `rust-toolchain.toml` is overridden by
/// `RUSTUP_TOOLCHAIN` only when `cargo` is a rustup proxy. The spelling of the cargo variables is from the cargo reference; not
/// yet proven against a real cargo in a sandbox.
///
/// The fetch reaches the registries only through the proxy's tunnel (`HTTPS_PROXY`), and the database directly
/// (`NO_PROXY`). cargo reads `HTTPS_PROXY` or `https_proxy`, npm's agent reads either spelling, and git (cargo's git
/// dependencies with `CARGO_NET_GIT_FETCH_WITH_CLI`, npm's) goes through libcurl, which reads `https_proxy`/`HTTPS_PROXY`
/// and `no_proxy`/`NO_PROXY`; curl reads only the lowercase `http_proxy`, so both spellings are set.
pub(crate) fn fetch_env() -> Vec<(String, String)> {
    let mut env = base_env();
    let proxy = format!("http://{PROXY_CONTAINER}:{DEFAULT_TUNNEL_PORT}");
    for key in ["HTTPS_PROXY", "https_proxy"] {
        env.push((key.to_string(), proxy.clone()));
    }
    for key in ["NO_PROXY", "no_proxy"] {
        env.push((key.to_string(), POSTGRES_CONTAINER.to_string()));
    }
    for (key, value) in [
        ("CARGO_BUILD_RUSTC", "rustc"),
        ("CARGO_BUILD_RUSTC_WRAPPER", ""),
        ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", ""),
        ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
        ("CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS", "cargo:token"),
        ("RUSTUP_TOOLCHAIN", TOOLCHAIN),
        ("npm_config_git", "/usr/bin/git"),
    ] {
        env.push((key.to_string(), value.to_string()));
    }
    env.push(("npm_config_userconfig".to_string(), format!("{TRUSTED_HOME}/npmrc")));
    env.push(("npm_config_globalconfig".to_string(), format!("{TRUSTED_HOME}/npmrc-global")));
    env
}

pub(crate) fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// The environment of the fetch and of the run: in-sandbox constants only, never a host value.
pub(crate) fn base_env() -> Vec<(String, String)> {
    vec![
        ("HOME".to_string(), HOME.to_string()),
        ("PLAYWRIGHT_BROWSERS_PATH".to_string(), BROWSERS.to_string()),
        ("CARGO_HOME".to_string(), CARGO_HOME.to_string()),
        ("RUSTUP_HOME".to_string(), RUSTUP_HOME.to_string()),
        ("XDG_RUNTIME_DIR".to_string(), RUNTIME_DIR.to_string()),
    ]
}

fn has_magic(name: &str, bytes: &[u8]) -> bool {
    if name.ends_with(".png") {
        bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
    } else if name.ends_with(".jpg") {
        bytes.starts_with(&[0xff, 0xd8, 0xff])
    } else {
        std::str::from_utf8(bytes).is_ok()
    }
}

/// Why a command that had to succeed did not: Kiln's own interrupt (not a failure of the command), or the reason (the command's
/// first word and its status; its output is the sandbox's, never repeated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    Interrupted,
    Failed(String),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Interrupted => f.write_str("interrupted"),
            Stop::Failed(why) => f.write_str(why),
        }
    }
}

/// What a failed command is called in a report: its program, and for git its subcommand too (a worktree's clone is several
/// git commands in a row).
pub(crate) fn command_name(argv: &[String]) -> String {
    let mut rest = argv.iter().skip(1);
    if argv.first().map(String::as_str) != Some("git") {
        return argv.first().cloned().unwrap_or_default();
    }
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            // Global options that take a value.
            "-C" | "-c" | "--git-dir" | "--work-tree" => {
                rest.next();
            }
            option if option.starts_with('-') => {}
            subcommand => return format!("git {subcommand}"),
        }
    }
    "git".to_string()
}

/// Runs a command that must succeed. A failure says which command and its status, not its stderr.
pub(crate) fn must(
    sandbox: &dyn Sandbox,
    name: &str,
    user: ExecUser,
    env: &[(String, String)],
    workdir: Option<&str>,
    command: &[String],
    timeout: Duration,
) -> Result<String, Stop> {
    match sandbox.exec(name, user, env, workdir, command, timeout) {
        Ok(output) if output.status == 0 => Ok(output.stdout),
        Ok(output) => Err(Stop::Failed(format!("{} exited {}", command_name(command), output.status))),
        Err(SandboxError::Interrupted) => Err(Stop::Interrupted),
        Err(e) => Err(Stop::Failed(format!("{}: {}", command_name(command), describe(&e)))),
    }
}

/// Checks, once the sandbox is in its last network state, that the database's server answers it: another process that lets
/// the database go from the work item's network (`docker_net::release_database`) could do so just as this sandbox joined.
/// Without it every test that needs the database fails, which would read as the code's fault. It asks for no more than an
/// answer, so it takes no password.
pub(crate) fn must_reach_database(sandbox: &dyn Sandbox, name: &str) -> Result<(), Stop> {
    let ask = argv(&["pg_isready", "-q", "-h", POSTGRES_CONTAINER, "-p", &POSTGRES_PORT.to_string(), "-t", DATABASE_WAIT]);
    must(sandbox, name, ExecUser::Root, &[], None, &ask, SETUP_TIMEOUT).map(drop).map_err(|why| match why {
        Stop::Failed(why) => Stop::Failed(format!("the sandbox's database cannot be reached: {why}")),
        interrupted => interrupted,
    })
}

/// `must` for `provision.sh`, as root. The script is Kiln's own and runs before any branch code or model, so a failure repeats
/// the last line of its stderr, without control characters: that line says why. A caller with secrets redacts it. Its
/// standard output is only its progress: it makes no database (`Sandbox::create` does).
pub(crate) fn must_provision(sandbox: &dyn Sandbox, name: &str, role: &str) -> Result<(), Stop> {
    let command = ["bash".to_string(), PROVISION_PATH.to_string(), role.to_string()];
    match sandbox.exec(name, ExecUser::Root, &[], None, &command, PROVISION_TIMEOUT) {
        Ok(output) if output.status == 0 => Ok(()),
        Ok(output) => {
            let last = output.stderr.lines().rev().map(|l| l.replace(char::is_control, "")).find(|l| !l.trim().is_empty());
            let why = last.map(|l| format!(": {}", l.trim())).unwrap_or_default();
            Err(Stop::Failed(format!("bash exited {}{why}", output.status)))
        }
        Err(SandboxError::Interrupted) => Err(Stop::Interrupted),
        Err(e) => Err(Stop::Failed(format!("bash: {}", describe(&e)))),
    }
}

/// The fetch step, shared with the provisioned model sandboxes: no package code runs, and no configuration of the branch is
/// read. The branch's own `.npmrc` files are deliberately ignored (removed here as root: a `git=` setting would run a program for
/// a git dependency); cargo and rustup are cut off by the working directory (`/`, so nothing is found above it), the environment
/// (which beats a project's configuration) and the manifest and prefix paths. See `fetch_env` for what stays. The error is the
/// refusal's reason.
pub(crate) fn fetch_dependencies(sandbox: &dyn Sandbox, name: &str, uid: u32) -> Result<(), Stop> {
    let clean = vec!["find".to_string(), CLONE.to_string(), "-name".into(), ".npmrc".into(), "-delete".into()];
    must(sandbox, name, ExecUser::Root, &[], None, &clean, SETUP_TIMEOUT).map_err(|why| match why {
        Stop::Failed(why) => Stop::Failed(format!("setup failed: {why}")),
        interrupted => interrupted,
    })?;
    let fetch_env = fetch_env();
    let manifest = format!("{CLONE}/Cargo.toml");
    let prefix = format!("{CLONE}/tests/e2e");
    // The root's packages as well as the browser tests': `scripts/build.sh` needs the root's (maplibre-gl).
    let fetch = [
        argv(&["cargo", "fetch", "--locked", "--manifest-path", &manifest]),
        argv(&["npm", "ci", "--ignore-scripts", "--prefix", &prefix]),
        argv(&["npm", "ci", "--ignore-scripts", "--prefix", CLONE]),
    ];
    for command in &fetch {
        if interrupted() {
            return Err(Stop::Interrupted);
        }
        must(sandbox, name, ExecUser::Uid(uid), &fetch_env, Some("/"), command, FETCH_TIMEOUT).map_err(|why| match why {
            Stop::Failed(why) => Stop::Failed(format!("the fetch step failed: {why}")),
            interrupted => interrupted,
        })?;
    }
    Ok(())
}

/// Runs one job. Every step is a call of `sandbox`; see the module's text for the order. `infra` is the stale sweep's part
/// beside the sandboxes.
pub fn run_job(sandbox: &dyn Sandbox, infra: &dyn StaleInfra, cfg: &GateSandboxConfig, job: &GateSandboxJob, now: &dyn Fn() -> i64) -> JobResult {
    if let Err(why) = valid_job(job) {
        return refused(&why);
    }
    let started = now();
    remove_stale(sandbox, infra, started, cfg, job);
    // Everything read from the host is read before the sandbox exists.
    let provision = match std::fs::read(&cfg.provision_script) {
        Ok(bytes) => bytes,
        Err(e) => return refused(&format!("the provision script cannot be read: {e}")),
    };
    let faults = match &job.faults_file {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(e) => return refused(&format!("the faults file cannot be read: {e}")),
        },
        None => None,
    };
    let name = match new_nonce().and_then(|nonce| named("gate", started, &nonce)) {
        Ok(name) => name,
        Err(why) => return refused(&why),
    };

    let spec = SandboxSpec {
        name: name.clone(),
        source_repo: job.workspace.clone(),
        cpus: cfg.cpus,
        memory: cfg.memory.clone(),
        network: Network::Registries(cfg.registries.clone()),
        read_only_mounts: vec![
            (job.main.clone(), MAIN_MOUNT.to_string()),
            (job.factory.clone(), FACTORY_MOUNT.to_string()),
            (cfg.tiles_dir.clone(), TILES_MOUNT.to_string()),
        ],
        image: None,
        caller: Caller::gate(&job.issue, &job.step),
        database: true,
    };
    if let Err(e) = sandbox.create(&spec) {
        // A failed create may still have left something behind.
        let _ = sandbox.remove(&name);
        return refused(&format!("the sandbox could not be created: {}", describe(&e)));
    }
    // Removing the sandbox drops its database too.
    let _destroy = Destroy { sandbox, name: name.clone() };
    let url = match sandbox.database_url(&name) {
        Ok(url) => url,
        Err(e) => return refused(&format!("the sandbox's database cannot be had: {}", describe(&e))),
    };
    let name = name.as_str();
    let uid = job.restricted_uid;
    let restricted = ExecUser::Uid(uid);
    let owner = format!("{uid}:{uid}");
    let root = |command: &[String], timeout| must(sandbox, name, ExecUser::Root, &[], None, command, timeout);

    // Only the registries, while the tools and the locked dependencies are fetched.
    if let Err(e) = sandbox.set_network(name, &Network::Registries(cfg.registries.clone())) {
        return refused(&format!("the registries could not be allowed: {}", describe(&e)));
    }
    // The workspace's clone is put at CLONE, where provision.sh knows it (`place_workspace`). No model credential is copied.
    let mut setup: Vec<Vec<String>> = vec![argv(&["mkdir", "-p", "/work"])];
    setup.extend(place_workspace(&job.workspace));
    setup.extend([
        vec!["useradd".into(), "-u".into(), uid.to_string(), "-m".into(), "-d".into(), HOME.into(), "-s".into(), "/bin/sh".into(), "station".into()],
        vec!["git".into(), "config".into(), "--file".into(), format!("{HOME}/.gitconfig"), "safe.directory".into(), CLONE.into()],
        vec!["chown".into(), "-h".into(), owner.clone(), format!("{HOME}/.gitconfig")],
        argv(&["mkdir", "-p", IN_DIR, OUT_DIR]),
        vec!["chown".into(), owner.clone(), OUT_DIR.into()],
    ]);
    for step in &setup {
        if interrupted() {
            return refused("interrupted");
        }
        if let Err(why) = root(step, SETUP_TIMEOUT) {
            return refused(&format!("setup failed: {why}"));
        }
    }
    if let Err(e) = sandbox.put_file(name, PROVISION_PATH, &provision) {
        return refused(&format!("the provision script could not be placed: {}", describe(&e)));
    }
    if interrupted() {
        return refused("interrupted");
    }
    let role = if job.step == "app" { "app" } else { "gate" };
    if let Err(why) = must_provision(sandbox, name, role) {
        return refused(&format!("provisioning failed: {why}"));
    }
    // The clone belongs to the restricted user from here (links are not followed).
    if let Err(why) = root(&["chown".into(), "-R".into(), "-h".into(), owner, CLONE.into()], SETUP_TIMEOUT) {
        return refused(&format!("setup failed: {why}"));
    }

    // The clone must be what the gate is to judge.
    let env = base_env();
    let git = |args: &[&str]| must(sandbox, name, restricted, &env, Some(CLONE), &argv(args), SETUP_TIMEOUT);
    match git(&["git", "rev-parse", "HEAD"]) {
        Ok(head) if head.trim() == job.head => {}
        Ok(_) => return refused("the clone is not at the head to be judged"),
        Err(why) => return refused(&format!("the clone cannot be read: {why}")),
    }
    let mut revisions = vec![format!("{}^{{commit}}", job.base)];
    revisions.extend(job.red.iter().map(|r| format!("{r}^{{commit}}")));
    for revision in &revisions {
        if let Err(why) = git(&["git", "rev-parse", "--verify", "--end-of-options", revision]) {
            return refused(&format!("the clone lacks a revision the gate needs: {why}"));
        }
    }

    if let Err(why) = fetch_dependencies(sandbox, name, uid) {
        return refused(&why.to_string());
    }

    if interrupted() {
        return refused("interrupted");
    }
    // No network from here on. If this cannot be shown, nothing from the branch runs.
    if let Err(e) = sandbox.set_network(name, &Network::None) {
        return refused(&format!("the network could not be closed: {}", describe(&e)));
    }
    if let Some(bytes) = &faults
        && let Err(e) = sandbox.put_file(name, FAULTS_PATH, bytes)
    {
        return refused(&format!("the faults could not be placed: {}", describe(&e)));
    }
    if let Err(why) = must_reach_database(sandbox, name) {
        return refused(&why.to_string());
    }

    if interrupted() {
        return refused("interrupted");
    }
    // The gate's whole environment.
    let mut run_env = base_env();
    run_env.push(("DATABASE_URL".to_string(), url));
    run_env.push(("E2E_PORT".to_string(), job.port.to_string()));
    run_env.extend(BUILD_ENV.map(|(key, value)| (key.to_string(), value.to_string())));
    let command = match &job.command {
        Some(command) => command.clone(),
        None => {
            let mut c = argv(&["python3", GATE_PY, &job.step, "--main", MAIN_MOUNT, "--repo", CLONE, "--base", &job.base]);
            if let Some(red) = &job.red {
                c.extend(["--red".to_string(), red.clone()]);
            }
            if faults.is_some() {
                c.extend(["--faults".to_string(), FAULTS_PATH.to_string()]);
            }
            // The report on standard output names no fault; the full one is an output, which the host reads once the gate ends.
            if let Some(report) = &job.report {
                c.extend(["--brief".to_string(), "--report".to_string(), format!("{OUT_DIR}/{report}")]);
            }
            if let Some(proved) = &job.proved {
                c.extend(["--proved".to_string(), proved.clone()]);
            }
            c
        }
    };
    let output = match sandbox.exec(name, restricted, &run_env, Some(CLONE), &command, job.timeout) {
        Ok(output) => output,
        Err(SandboxError::TimedOut) => return refused("timed out"),
        Err(e) => return refused(&format!("the gate could not be run: {}", describe(&e))),
    };
    if !(0..=255).contains(&output.status) {
        return refused("the gate was killed");
    }
    // gate.py's contract (`gates::cmd::verdict`): PASS with 0, FAIL with 1, REFUSED with 2, on the first line. A Python
    // traceback also exits 1 and must not read as a failing gate.
    if job.command.is_none() && verdict(&output.stdout, output.status) == GateVerdict::NoVerdict {
        return refused("no verdict");
    }

    let (files, dropped) = read_outputs(sandbox, name, &job.outputs);
    JobResult { exit: output.status, out: output.stdout, files, dropped }
}

/// The named files of the output folder, each checked; what fails a check is dropped and told.
fn read_outputs(sandbox: &dyn Sandbox, name: &str, names: &[String]) -> (Vec<(String, Vec<u8>)>, Vec<String>) {
    let (mut files, mut dropped, mut total) = (Vec::new(), Vec::new(), 0u64);
    for file in names {
        if !valid_output_name(file) {
            dropped.push(format!("{file}: not an allowed name"));
            continue;
        }
        let bytes = match sandbox.get_file(name, &format!("{OUT_DIR}/{file}"), MAX_FILE) {
            Ok(bytes) => bytes,
            Err(e) => {
                dropped.push(format!("{file}: {}", describe(&e)));
                continue;
            }
        };
        let size = bytes.len() as u64;
        if size > MAX_FILE || total.saturating_add(size) > MAX_TOTAL {
            dropped.push(format!("{file}: too large"));
        } else if !has_magic(file, &bytes) {
            dropped.push(format!("{file}: not what its name says (a picture, or UTF-8 text)"));
        } else {
            total += size;
            files.push((file.clone(), bytes));
        }
    }
    (files, dropped)
}

// ---------------------------------------------------------------------------------------------- the command

struct CliArgs {
    job: PathBuf,
    config: PathBuf,
    root: PathBuf,
}

fn parse_cli(args: &[String]) -> Result<CliArgs, String> {
    if args.len() < 2 || args[0] != "gate-sandbox" || args[1] != "run" {
        return Err("usage: kiln gate-sandbox run --job <file> --config <file> [--root <dir>]".into());
    }
    let (mut job, mut config, mut root) = (None, None, PathBuf::from("."));
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        let mut value = |what: &str| rest.next().map(PathBuf::from).ok_or(format!("{what} needs a value"));
        match arg.as_str() {
            "--job" => job = Some(value("--job")?),
            "--config" => config = Some(value("--config")?),
            "--root" => root = value("--root")?,
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(CliArgs { job: job.ok_or("--job needs a file")?, config: config.ok_or("--config needs a file")?, root })
}

/// Writes the returned files into `dir`, each through a temporary name and a rename (never through a link).
fn write_files(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    for (name, bytes) in files {
        if !valid_output_name(name) {
            return Err(format!("{name} is not an allowed name"));
        }
        let tmp = dir.join(format!(".{name}.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| format!("{} cannot be written: {e}", tmp.display()))?;
        std::io::Write::write_all(&mut file, bytes).map_err(|e| format!("{} cannot be written: {e}", tmp.display()))?;
        std::fs::rename(&tmp, dir.join(name)).map_err(|e| format!("{name} cannot be put in place: {e}"))?;
    }
    Ok(())
}

/// The job, the settings it runs with and the whole configuration, from the command line. Any problem is a refusal.
fn prepare(args: &[String]) -> Result<(GateSandboxJob, GateSandboxConfig, Config), String> {
    let parsed = parse_cli(args)?;
    let text = std::fs::read_to_string(&parsed.job).map_err(|e| format!("{} cannot be read: {e}", parsed.job.display()))?;
    let job: GateSandboxJob = serde_json::from_str(&text).map_err(|e| format!("the job file is not a job: {e}"))?;
    let root = std::fs::canonicalize(&parsed.root).map_err(|e| format!("{} cannot be found: {e}", parsed.root.display()))?;
    let cfg = load(&root, &parsed.config).map_err(|problems| problems.join("; "))?;
    let gate = cfg.implement().map_err(|p| p.join("; "))?.gate_sandbox.clone().ok_or("[implement.gate_sandbox] is not configured")?;
    Ok((job, gate, cfg))
}

/// What the command prints: the verdict text, the dropped outputs (for standard error) and the exit status. The files are
/// written first; if they cannot be, the answer is a refusal instead of the verdict, since the outputs are part of it.
fn finish(result: JobResult, out_dir: &Path) -> (String, Vec<String>, i32) {
    if let Err(why) = write_files(out_dir, &result.files) {
        return (refused(&format!("the outputs could not be written: {why}")).out, vec![], REFUSED);
    }
    (result.out, result.dropped.iter().map(|d| format!("dropped {d}")).collect(), result.exit)
}

/// `kiln gate-sandbox run`: gives the gate's own exit status as `Ok(true)` (0), `Ok(false)` (1) or an empty `Err` (2 and
/// anything else), after the output is printed. A refusal before the sandbox exists is printed as the same
/// `REFUSED gate sandbox:` line.
///
/// SIGINT and SIGTERM set a flag that `run_job` checks between its steps, and the sandbox is destroyed on the way out. A
/// blocking `docker exec` is not cut short (a station's `exec` is not either), so the stop takes effect when the running command
/// ends or at its timeout; a second signal ends the process at once and leaves the sandbox to the next job's stale sweep.
pub fn run_cli(args: &[String]) -> Result<bool, String> {
    let prepared = prepare(args).and_then(|(job, gate, cfg)| {
        let (sandbox, stale) = backends(&cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))?;
        Ok((job, gate, sandbox, stale))
    });
    let (job, gate, sandbox, stale) = match prepared {
        Ok(prepared) => prepared,
        Err(why) => {
            print!("{}", refused(&why).out);
            return Err(String::new());
        }
    };
    install_signal_handlers();
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let result = run_job(&sandbox, &stale, &gate, &job, &now);
    let (stdout, stderr, exit) = finish(result, &job.out_dir);
    print!("{stdout}");
    for line in &stderr {
        eprintln!("{line}");
    }
    match exit {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecOutput;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// What the fake's `database_url` gives: the shape `Docker` makes on the shared Postgres (made-up role and password).
    const URL: &str = "postgres://kiln_wi_x:pw@kiln-postgres:5432/kiln_db_y";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        List(String),
        Create(SandboxSpec),
        SetNetwork(Network),
        Exec {
            user: ExecUser,
            env: Vec<(String, String)>,
            workdir: Option<String>,
            argv: Vec<String>,
        },
        Put(String),
        Get(String),
        Remove(String),
        /// The stale sweep of the work-item networks.
        SweepInfra,
        /// The sandbox's database URL was asked for.
        DatabaseUrl(String),
    }

    struct Fake {
        calls: RefCell<Vec<Call>>,
        listing: Vec<String>,
        deny: Result<(), SandboxError>,
        /// What `database_url` answers.
        database: Result<String, SandboxError>,
        head: String,
        gate: Result<ExecOutput, SandboxError>,
        files: HashMap<String, Vec<u8>>,
        /// The status and stderr of a failing `provision.sh`.
        provision_fails: Option<(i32, String)>,
        /// What `pg_isready` answers.
        database_ready: Result<i32, SandboxError>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                calls: RefCell::new(vec![]),
                listing: vec![],
                deny: Ok(()),
                database: Ok(URL.to_string()),
                head: HEAD.to_string(),
                gate: Ok(ExecOutput { status: 0, stdout: "PASS\n".into(), stderr: String::new() }),
                files: HashMap::new(),
                provision_fails: None,
                database_ready: Ok(0),
            }
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl Sandbox for Fake {
        fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Create(spec.clone()));
            Ok(())
        }
        fn set_network(&self, _: &str, network: &Network) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::SetNetwork(network.clone()));
            if *network == Network::None { self.deny.clone() } else { Ok(()) }
        }
        fn exec(
            &self,
            _: &str,
            user: ExecUser,
            env: &[(String, String)],
            workdir: Option<&str>,
            argv: &[String],
            _: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            self.calls.borrow_mut().push(Call::Exec { user, env: env.to_vec(), workdir: workdir.map(String::from), argv: argv.to_vec() });
            let ok = |stdout: &str| Ok(ExecOutput { status: 0, stdout: stdout.into(), stderr: String::new() });
            match argv.first().map(String::as_str).unwrap_or("") {
                "bash" => match &self.provision_fails {
                    Some((status, stderr)) => Ok(ExecOutput { status: *status, stdout: String::new(), stderr: stderr.clone() }),
                    None => ok("provision: noise\n"),
                },
                "git" if argv.get(1).map(String::as_str) == Some("rev-parse") && argv.get(2).map(String::as_str) == Some("HEAD") => {
                    ok(&format!("{}\n", self.head))
                }
                "pg_isready" => self.database_ready.clone().map(|status| ExecOutput { status, stdout: String::new(), stderr: String::new() }),
                "python3" => self.gate.clone(),
                "echo" => self.gate.clone(),
                _ => ok(""),
            }
        }
        fn remove(&self, name: &str) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Remove(name.into()));
            Ok(())
        }
        fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
            self.calls.borrow_mut().push(Call::List(prefix.into()));
            Ok(self.listing.clone())
        }
        fn put_file(&self, _: &str, dest: &str, _: &[u8]) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Put(dest.into()));
            Ok(())
        }
        fn get_file(&self, _: &str, src: &str, _: u64) -> Result<Vec<u8>, SandboxError> {
            self.calls.borrow_mut().push(Call::Get(src.into()));
            self.files.get(src).cloned().ok_or(SandboxError::NotFound)
        }
        fn database_url(&self, name: &str) -> Result<String, SandboxError> {
            self.calls.borrow_mut().push(Call::DatabaseUrl(name.into()));
            self.database.clone()
        }
    }

    struct Env {
        dir: tempfile::TempDir,
        cfg: GateSandboxConfig,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("provision.sh"), "#!/bin/bash\n").unwrap();
        std::fs::write(dir.path().join("faults.json"), "[]").unwrap();
        let cfg = GateSandboxConfig {
            cpus: 4,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 30,
            app_timeout_min: 30,
            provision_script: dir.path().join("provision.sh"),
            tiles_dir: "/srv/tiles".into(),
            registries: vec!["index.crates.io".into(), "static.crates.io".into()],
        };
        Env { dir, cfg }
    }

    fn job(step: &str) -> GateSandboxJob {
        GateSandboxJob {
            issue: "CLM-12".into(),
            step: step.into(),
            workspace: "/srv/worktrees/clm-12".into(),
            main: "/srv/main".into(),
            factory: "/srv/factory".into(),
            head: HEAD.into(),
            base: "origin/main".into(),
            red: (step == "green").then(|| "abcdef0".to_string()),
            port: 8140,
            faults_file: None,
            proved: None,
            out_dir: "/tmp/out".into(),
            timeout: Duration::from_secs(600),
            command: None,
            restricted_uid: 2001,
            outputs: vec![],
            report: None,
        }
    }

    fn tests_job(env: &Env) -> GateSandboxJob {
        let report = "full-report.txt".to_string();
        GateSandboxJob { faults_file: Some(env.dir.path().join("faults.json")), outputs: vec![report.clone()], report: Some(report), ..job("tests") }
    }

    impl StaleInfra for Fake {
        fn sweep(&self) -> Swept {
            self.calls.borrow_mut().push(Call::SweepInfra);
            Swept { removed: vec!["kiln-net-wi-9-0123456789".into()], problems: vec![] }
        }
    }

    fn run(fake: &Fake, env: &Env, job: &GateSandboxJob) -> JobResult {
        run_job(fake, fake, &env.cfg, job, &|| 1_800_000_000)
    }

    fn index_of(calls: &[Call], pred: impl Fn(&Call) -> bool) -> usize {
        calls.iter().position(pred).expect("the call is there")
    }

    fn is_exec(call: &Call, first: &str) -> bool {
        matches!(call, Call::Exec { argv, .. } if argv.first().is_some_and(|a| a == first))
    }

    #[test]
    fn a_failed_step_is_named_with_its_git_subcommand() {
        let name = |parts: &[&str]| command_name(&argv(parts));
        assert_eq!(name(&["git", "clone", "--quiet", "--no-local", "--mirror", "/opt/kiln/source", "/work/repo/.git"]), "git clone");
        assert_eq!(name(&["git", "--git-dir", "/work/repo/.git", "config", "--bool", "core.bare", "false"]), "git config");
        assert_eq!(name(&["git", "-C", "/work/repo", "-c", "a=b", "read-tree", "--reset", "-u", "HEAD"]), "git read-tree");
        assert_eq!(name(&["chown", "-R", "2001:2001", "/work/repo"]), "chown");
        assert_eq!(name(&["git"]), "git");
        let mut fake = crate::sandbox::runner_testkit::Fake::answering(Ok(ExecOutput { status: 0, stdout: String::new(), stderr: String::new() }));
        fake.exec_fails = Some(("git".into(), 128));
        let clone = argv(&["git", "clone", "--quiet", "--no-local", "--mirror", "/opt/kiln/source", "/work/repo/.git"]);
        match must(&fake, "n", ExecUser::Root, &[], None, &clone, SETUP_TIMEOUT) {
            Err(Stop::Failed(why)) => assert_eq!(why, "git clone exited 128", "the name and the status, never the stderr"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_worktree_is_cloned_into_place_from_its_read_only_mount_and_a_clone_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        assert_eq!(place_workspace(&plain), vec![vec!["mv".to_string(), plain.to_string_lossy().into_owned(), CLONE.to_string()]]);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join(".git"), "gitdir: /r/main/.git/worktrees/w\n").unwrap();
        // Never a copy of the worktree itself: its `.git` file would point the copy at the host's git directory.
        assert_eq!(place_workspace(&work), crate::sandbox::clone_worktree(CLONE));
    }

    #[test]
    fn the_gate_sandbox_names_its_work_item_and_step() {
        let env = env();
        // A gate job's issue must be a `CLM-<n>` identifier, so the made-up work item is one.
        let app = GateSandboxJob { command: Some(vec!["true".into()]), ..job("app") };
        for job in [job("red"), job("green"), app] {
            let fake = Fake::new();
            run(&fake, &env, &job);
            let Some(Call::Create(spec)) = fake.calls().into_iter().find(|c| matches!(c, Call::Create(_))) else { panic!("no create: {}", job.step) };
            assert_eq!(spec.caller, Caller::gate("CLM-12", &job.step));
            assert!(spec.database, "a gate sandbox gets a database");
        }
    }

    #[test]
    fn the_order_is_create_provision_fetch_deny_run_destroy() {
        let (fake, env) = (Fake::new(), env());
        let result = run(&fake, &env, &job("red"));
        assert_eq!((result.exit, result.out.as_str()), (0, "PASS\n"));
        let calls = fake.calls();
        let create = index_of(&calls, |c| matches!(c, Call::Create(_)));
        let provision = index_of(&calls, |c| is_exec(c, "bash"));
        let fetch = index_of(&calls, |c| is_exec(c, "cargo"));
        let npm = index_of(&calls, |c| is_exec(c, "npm"));
        let deny = index_of(&calls, |c| *c == Call::SetNetwork(Network::None));
        let gate = index_of(&calls, |c| is_exec(c, "python3"));
        let remove = calls.iter().rposition(|c| matches!(c, Call::Remove(_))).unwrap();
        assert!(create < provision && provision < fetch && fetch < npm && npm < deny && deny < gate && gate < remove, "{calls:?}");
        assert_eq!(remove, calls.len() - 1, "nothing after the destroy");
        let Call::Create(spec) = &calls[create] else { unreachable!() };
        assert_eq!(spec.network, Network::Registries(env.cfg.registries.clone()));
        assert_eq!(spec.source_repo, job("red").workspace);
        assert_eq!(
            spec.read_only_mounts,
            vec![
                ("/srv/main".into(), MAIN_MOUNT.to_string()),
                ("/srv/factory".into(), "/opt/kiln/factory".to_string()),
                ("/srv/tiles".into(), TILES_MOUNT.to_string())
            ]
        );
        assert!(spec.name.starts_with(GATE_PREFIX), "{}", spec.name);
        assert!(calls.contains(&Call::SetNetwork(Network::Registries(env.cfg.registries.clone()))));
        // Nothing of the branch runs before the registries are closed: every command before the deny is a setup or fetch.
    }

    #[test]
    fn a_failed_provision_script_is_refused_with_its_last_stderr_line() {
        let (mut fake, env) = (Fake::new(), env());
        fake.provision_fails = Some((66, "provision: installing\nprovision.sh: missing /opt/kiln/tiles\n\n".into()));
        let result = run(&fake, &env, &job("green"));
        assert_eq!(result.out, "REFUSED gate sandbox: provisioning failed: bash exited 66: provision.sh: missing /opt/kiln/tiles\n");
    }

    #[test]
    fn a_provision_refusal_carries_no_control_characters_and_no_bare_colon() {
        for (stderr, said) in [("\u{1b}[31mboom\u{7}\n", "bash exited 66: [31mboom"), (" \n\n", "bash exited 66")] {
            let (mut fake, env) = (Fake::new(), env());
            fake.provision_fails = Some((66, stderr.into()));
            let result = run(&fake, &env, &job("green"));
            assert_eq!(result.out, format!("REFUSED gate sandbox: provisioning failed: {said}\n"));
        }
    }

    #[test]
    fn a_failed_deny_never_runs_the_gate() {
        let (mut fake, env) = (Fake::new(), env());
        fake.deny = Err(SandboxError::Failed("rule not removed".into()));
        let result = run(&fake, &env, &job("green"));
        assert_eq!(result.exit, 2);
        assert!(result.out.starts_with("REFUSED gate sandbox: the network could not be closed"), "{}", result.out);
        let calls = fake.calls();
        assert!(!calls.iter().any(|c| is_exec(c, "python3")), "{calls:?}");
        assert!(!calls.iter().any(|c| matches!(c, Call::Get(_))), "nothing is read out of it");
        assert!(matches!(calls.last(), Some(Call::Remove(_))), "and it is destroyed");
    }

    #[test]
    fn a_database_that_cannot_be_reached_once_the_network_is_closed_is_a_refusal_never_a_verdict() {
        let env = env();
        let app = GateSandboxJob { command: Some(vec!["echo".into()]), ..job("app") };
        for job in [job("green"), app] {
            let program = if job.command.is_some() { "echo" } else { "python3" };
            let fake = Fake::new();
            run(&fake, &env, &job);
            let calls = fake.calls();
            let ready = index_of(&calls, |c| is_exec(c, "pg_isready"));
            assert!(index_of(&calls, |c| *c == Call::SetNetwork(Network::None)) < ready && ready < index_of(&calls, |c| is_exec(c, program)), "{calls:?}");
            let Call::Exec { env: ready_env, argv, .. } = &calls[ready] else { unreachable!() };
            assert!(ready_env.is_empty() && argv.contains(&"kiln-postgres".to_string()) && !argv.iter().any(|a| a.contains("postgres://")), "{argv:?}");
            for (answer, says) in [
                (Ok(2), "the sandbox's database cannot be reached: pg_isready exited 2"),
                (Err(SandboxError::TimedOut), "the sandbox's database cannot be reached: pg_isready: the command timed out"),
                (Err(SandboxError::Interrupted), "interrupted"),
            ] {
                let fake = Fake { database_ready: answer, ..Fake::new() };
                let result = run(&fake, &env, &job);
                assert_eq!((result.exit, result.out), (2, format!("REFUSED gate sandbox: {says}\n")));
                assert!(!fake.calls().iter().any(|c| is_exec(c, program)), "the gate never ran");
                assert!(matches!(fake.calls().last(), Some(Call::Remove(_))));
            }
        }
    }

    #[test]
    fn a_refusal_keeps_the_remedy_at_its_end() {
        // The longest one Kiln has: a network made before `GATEWAY_MODE`, which says how to remove it.
        let (mut fake, env) = (Fake::new(), env());
        let why = format!("the network {} exists but has an address: {}(docker network rm it)", "n".repeat(63), "take the containers off it, then ".repeat(15));
        assert!(why.len() > 500);
        fake.database = Err(SandboxError::Failed(why));
        let result = run(&fake, &env, &job("green"));
        assert!(result.out.ends_with("(docker network rm it)\n"), "{}", result.out);
        // Still bounded.
        fake.database = Err(SandboxError::Failed("x".repeat(100_000)));
        assert!(run(&fake, &env, &job("green")).out.len() < 1100);
    }

    #[test]
    fn the_gate_runs_as_the_restricted_user_with_only_the_gate_environment() {
        let (fake, env) = (Fake::new(), env());
        let mut j = job("green");
        j.proved = Some("fedcba9".into());
        run(&fake, &env, &j);
        let calls = fake.calls();
        let Some(Call::Exec { user, env: run_env, argv, .. }) = calls.iter().find(|c| is_exec(c, "python3")) else { panic!("{calls:?}") };
        assert_eq!(*user, ExecUser::Uid(2001));
        let mut keys: Vec<&str> = run_env.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "CARGO_HOME",
                "CARGO_INCREMENTAL",
                "CARGO_PROFILE_DEV_DEBUG",
                "CARGO_PROFILE_TEST_DEBUG",
                "DATABASE_URL",
                "E2E_PORT",
                "HOME",
                "PLAYWRIGHT_BROWSERS_PATH",
                "RUSTUP_HOME",
                "XDG_RUNTIME_DIR"
            ]
        );
        let get = |k: &str| run_env.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        // Built as CI builds it: full debug info takes the compiler past the sandbox's memory.
        for key in ["CARGO_INCREMENTAL", "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
            assert_eq!(get(key), Some("0"), "{key}");
        }
        // `just` writes a scripted recipe into the runtime folder, so it is one in the user's home.
        assert_eq!(get("XDG_RUNTIME_DIR"), Some("/home/station/.run"));
        assert_eq!(get("DATABASE_URL"), Some(URL));
        assert_eq!(get("E2E_PORT"), Some("8140"));
        assert_eq!(argv[..3], ["python3", GATE_PY, "green"]);
        assert!(argv.windows(2).any(|w| w == ["--red", "abcdef0"]) && argv.windows(2).any(|w| w == ["--base", "origin/main"]));
        assert!(argv.windows(2).any(|w| w == ["--proved", "fedcba9"]));
        assert!(argv.iter().all(|a| !a.contains("postgres://")), "no URL in an argument vector");
        // Root runs only the setup, provision and the chown; every fetch and git command is the restricted user's.
        for c in &calls {
            if let Call::Exec { user: ExecUser::Root, argv, .. } = c {
                assert!(["mkdir", "mv", "useradd", "git", "chown", "bash", "find", "pg_isready"].contains(&argv[0].as_str()), "{argv:?}");
                assert!(argv[0] != "git" || argv.contains(&"--file".to_string()), "root git only writes the user's gitconfig: {argv:?}");
            }
        }
        // The model's credentials are never copied in.
        assert!(!calls.iter().any(|c| matches!(c, Call::Exec { argv, .. } if argv.iter().any(|a| a.contains("credentials")))));
    }

    #[test]
    fn outputs_with_bad_names_or_sizes_are_dropped() {
        let (mut fake, env) = (Fake::new(), env());
        let png = [&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..], b"data"].concat();
        for (name, bytes) in [
            ("shot.png", png.clone()),
            ("fake.png", b"<html>".to_vec()),
            ("pic.jpg", vec![0xff, 0xd8, 0xff, 0xe0]),
            ("bad.jpg", b"GIF89".to_vec()),
            ("big.txt", vec![b'x'; MAX_FILE as usize + 1]),
            ("report.txt", b"ok".to_vec()),
        ] {
            fake.files.insert(format!("{OUT_DIR}/{name}"), bytes);
        }
        let mut j = job("red");
        j.outputs = ["shot.png", "fake.png", "pic.jpg", "bad.jpg", "big.txt", "report.txt", "missing.txt"].map(String::from).to_vec();
        let result = run(&fake, &env, &j);
        let kept: Vec<&str> = result.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(kept, ["shot.png", "pic.jpg", "report.txt"]);
        let dropped = result.dropped.join("\n");
        for name in ["fake.png", "bad.jpg", "big.txt", "missing.txt"] {
            assert!(dropped.contains(name), "{dropped}");
        }
        // A name outside the pattern never reaches the sandbox: the job is refused whole.
        for bad in ["../x", "a/b", "", ".hidden", &"n".repeat(65), "sp ace"] {
            let mut j = job("red");
            j.outputs = vec![bad.to_string()];
            let fake = Fake::new();
            let result = run(&fake, &env, &j);
            assert_eq!(result.exit, 2, "{bad}");
            assert!(fake.calls().iter().all(|c| !matches!(c, Call::Create(_) | Call::Get(_))), "{bad}");
        }
        // The total is limited too.
        let mut fake = Fake::new();
        let names: Vec<String> = (0..5).map(|i| format!("f{i}.txt")).collect();
        for n in &names {
            fake.files.insert(format!("{OUT_DIR}/{n}"), vec![b'x'; MAX_FILE as usize]);
        }
        let mut j = job("red");
        j.outputs = names;
        let result = run(&fake, &env, &j);
        assert_eq!((result.files.len(), result.dropped.len()), (4, 1));
    }

    #[test]
    fn a_gate_pass_fail_and_refused_keep_gate_py_exit_codes() {
        let env = env();
        for (status, stdout) in [(0, "PASS\n"), (1, "FAIL page\n"), (2, "REFUSED red gate: dirty\n")] {
            let mut fake = Fake::new();
            fake.gate = Ok(ExecOutput { status, stdout: stdout.into(), stderr: String::new() });
            let result = run(&fake, &env, &job("red"));
            assert_eq!((result.exit, result.out.as_str()), (status, stdout));
        }
        let mut fake = Fake::new();
        fake.gate = Ok(ExecOutput { status: -1, stdout: "partial".into(), stderr: String::new() });
        let result = run(&fake, &env, &job("red"));
        assert_eq!(result.exit, 2);
        assert!(result.out.starts_with("REFUSED gate sandbox:"), "a gate killed by a signal has no verdict");
    }

    #[test]
    fn the_tests_gate_writes_its_full_report_to_an_output_and_prints_the_brief_one() {
        let (fake, env) = (Fake::new(), env());
        let t = tests_job(&env);
        std::fs::write(t.faults_file.as_ref().unwrap(), "{}").unwrap();
        run(&fake, &env, &t);
        let calls = fake.calls();
        let Some(Call::Exec { argv, .. }) = calls.iter().find(|c| is_exec(c, "python3")) else { panic!("{calls:?}") };
        assert!(argv.contains(&"--brief".to_string()), "{argv:?}");
        assert!(argv.windows(2).any(|w| w == ["--report", &format!("{OUT_DIR}/full-report.txt")]), "{argv:?}");
        // Only the tests gate has a report, and it must be an output.
        assert!(valid_job(&GateSandboxJob { report: Some("x.txt".into()), ..job("red") }).is_err());
        assert!(valid_job(&GateSandboxJob { report: None, ..tests_job(&env) }).is_err());
        assert!(valid_job(&GateSandboxJob { outputs: vec![], ..tests_job(&env) }).is_err());
        let red = run(&Fake::new(), &env, &job("red"));
        assert_eq!(red.exit, 0);
    }

    #[test]
    fn the_sandbox_is_destroyed_after_a_timeout() {
        let (mut fake, env) = (Fake::new(), env());
        fake.gate = Err(SandboxError::TimedOut);
        let result = run(&fake, &env, &tests_job(&env));
        assert_eq!((result.exit, result.out.as_str()), (2, "REFUSED gate sandbox: timed out\n"));
        assert!(matches!(fake.calls().last(), Some(Call::Remove(_))));
    }

    #[test]
    fn a_stale_gate_sandbox_is_removed_at_start() {
        let (mut fake, env) = (Fake::new(), env());
        let now = 1_800_000_000;
        fake.listing = vec![
            format!("{GATE_PREFIX}{}-aaaaaaaa", now - 100_000),
            format!("{GATE_PREFIX}{}-bbbbbbbb", now - 30),
            format!("{GATE_PREFIX}odd"),
            "kiln-triage-1-aaaaaaaa".into(),
        ];
        run(&fake, &env, &job("red"));
        let calls = fake.calls();
        assert_eq!(calls[0], Call::List(GATE_PREFIX.into()));
        let removed_early: Vec<&Call> = calls.iter().take_while(|c| !matches!(c, Call::Create(_))).filter(|c| matches!(c, Call::Remove(_))).collect();
        assert_eq!(removed_early, [&Call::Remove(format!("{GATE_PREFIX}{}-aaaaaaaa", now - 100_000)), &Call::Remove(format!("{GATE_PREFIX}odd"))]);
    }

    #[test]
    fn the_stale_sweep_also_sweeps_networks_and_roles_after_the_sandboxes_and_before_the_create() {
        let (mut fake, env) = (Fake::new(), env());
        let now = 1_800_000_000_i64;
        let dead = format!("{GATE_PREFIX}{}-aaaaaaaa", now - 100_000);
        fake.listing = vec![dead.clone()];
        run(&fake, &env, &job("red"));
        let calls = fake.calls();
        let swept = index_of(&calls, |c| *c == Call::SweepInfra);
        assert!(index_of(&calls, |c| *c == Call::Remove(dead.clone())) < swept);
        assert!(swept < index_of(&calls, |c| matches!(c, Call::Create(_))));
        assert_eq!(calls.iter().filter(|c| **c == Call::SweepInfra).count(), 1);
        let sweep = sweep_stale(&fake, &fake, now, &env.cfg, Duration::ZERO).unwrap();
        assert_eq!(sweep.removed, [dead]);
        assert_eq!(sweep.infra.removed, ["kiln-net-wi-9-0123456789"]);
    }

    #[test]
    fn the_app_step_runs_the_given_command_not_gate_py() {
        let (fake, env) = (Fake::new(), env());
        let mut j = job("app");
        j.command = Some(argv(&["echo", "serve"]));
        let result = run(&fake, &env, &j);
        assert_eq!(result.exit, 0);
        let calls = fake.calls();
        assert!(!calls.iter().any(|c| is_exec(c, "python3")));
        let Some(Call::Exec { user, env: run_env, .. }) = calls.iter().find(|c| is_exec(c, "echo")) else { panic!("{calls:?}") };
        assert_eq!(*user, ExecUser::Uid(2001));
        assert!(run_env.iter().any(|(k, _)| k == "DATABASE_URL") && run_env.iter().any(|(k, _)| k == "E2E_PORT"));
        assert!(calls.iter().any(|c| matches!(c, Call::Exec { argv, .. } if argv[0] == "bash" && argv[2] == "app")), "the app role is provisioned");
        let mut gate_step_with_command = job("red");
        gate_step_with_command.command = Some(argv(&["echo"]));
        assert_eq!(run(&Fake::new(), &env, &gate_step_with_command).exit, 2);
        assert_eq!(run(&Fake::new(), &env, &job("app")).exit, 2, "the app step needs a command");
    }

    #[test]
    fn a_sandbox_without_its_database_is_refused_and_destroyed() {
        let (mut fake, env) = (Fake::new(), env());
        fake.database = Err(SandboxError::Failed("no database".into()));
        let result = run(&fake, &env, &job("red"));
        assert_eq!(result.out, "REFUSED gate sandbox: the sandbox's database cannot be had: no database\n");
        let calls = fake.calls();
        // Asked for right after the create, before anything runs in the sandbox.
        let create = index_of(&calls, |c| matches!(c, Call::Create(_)));
        assert!(matches!(calls[create + 1], Call::DatabaseUrl(_)), "{calls:?}");
        assert!(!calls.iter().any(|c| matches!(c, Call::Exec { .. })), "{calls:?}");
        assert!(matches!(calls.last(), Some(Call::Remove(_))));
    }

    #[test]
    fn the_gate_gets_a_fresh_database_of_its_work_items_role() {
        let (fake, env) = (Fake::new(), env());
        let result = run(&fake, &env, &job("green"));
        assert_eq!(result.exit, 0, "{}", result.out);
        let calls = fake.calls();
        let Some(Call::Create(spec)) = calls.iter().find(|c| matches!(c, Call::Create(_))) else { panic!("{calls:?}") };
        // The database is the sandbox's own (named after it), and its owner is the work item's role (`Docker::create`).
        assert!(spec.database);
        assert_eq!(spec.caller.work_item.as_deref(), Some("CLM-12"));
        assert_eq!(calls.iter().filter(|c| matches!(c, Call::DatabaseUrl(_))).count(), 1);
        assert!(calls.contains(&Call::DatabaseUrl(spec.name.clone())), "{calls:?}");
        // provision.sh makes no database: its output is not read for one, and only the gate's run gets the URL.
        let Some(Call::Exec { env: run_env, .. }) = calls.iter().find(|c| is_exec(c, "python3")) else { panic!("{calls:?}") };
        assert!(run_env.contains(&("DATABASE_URL".to_string(), URL.to_string())));
        for call in &calls {
            if let Call::Exec { argv, env, .. } = call
                && argv[0] != "python3"
            {
                assert!(env.iter().all(|(k, v)| k != "DATABASE_URL" && !v.contains("postgres://")), "{argv:?}");
            }
            if let Call::Exec { argv, .. } = call {
                assert!(argv.iter().all(|a| !a.contains("postgres://")), "no URL in an argument vector: {argv:?}");
            }
        }
    }

    #[test]
    fn the_gates_database_is_dropped_with_its_sandbox_even_when_the_gate_fails() {
        let env = env();
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Breaks)> = vec![
            ("the gate fails", Box::new(|f| f.gate = Ok(ExecOutput { status: 1, stdout: "FAIL page\n".into(), stderr: String::new() }))),
            ("the gate times out", Box::new(|f| f.gate = Err(SandboxError::TimedOut))),
            ("provisioning fails", Box::new(|f| f.provision_fails = Some((66, "boom\n".into())))),
            ("the network cannot be closed", Box::new(|f| f.deny = Err(SandboxError::Failed("rule not removed".into())))),
        ];
        for (what, set) in cases {
            let mut fake = Fake::new();
            set(&mut fake);
            run(&fake, &env, &job("red"));
            let calls = fake.calls();
            let Some(Call::Create(spec)) = calls.iter().find(|c| matches!(c, Call::Create(_))) else { panic!("{what}") };
            // `Sandbox::remove` drops the sandbox's database once its container is gone (`Docker::remove`): the same name, last.
            assert_eq!(calls.last(), Some(&Call::Remove(spec.name.clone())), "{what}: {calls:?}");
        }
    }

    #[test]
    fn two_gates_of_one_work_item_get_two_databases() {
        let (fake, env) = (Fake::new(), env());
        let (a, b) = (job("red"), job("green"));
        assert_eq!(a.issue, b.issue);
        run(&fake, &env, &a);
        run(&fake, &env, &b);
        let asked: Vec<String> = fake.calls().into_iter().filter_map(|c| if let Call::DatabaseUrl(n) = c { Some(n) } else { None }).collect();
        assert_eq!(asked.len(), 2);
        assert_ne!(asked[0], asked[1], "each sandbox's own database");
    }

    #[test]
    fn the_fetch_goes_through_the_proxy() {
        let (fake, env) = (Fake::new(), env());
        run(&fake, &env, &job("red"));
        let fetches: Vec<Call> = fake.calls().into_iter().filter(|c| is_exec(c, "cargo") || is_exec(c, "npm")).collect();
        assert_eq!(fetches.len(), 3);
        for call in &fetches {
            let Call::Exec { env, .. } = call else { unreachable!() };
            for (key, value) in [
                ("HTTPS_PROXY", "http://kiln-proxy:3128"),
                ("https_proxy", "http://kiln-proxy:3128"),
                ("NO_PROXY", "kiln-postgres"),
                ("no_proxy", "kiln-postgres"),
                ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
            ] {
                assert!(env.contains(&(key.to_string(), value.to_string())), "{key} in {env:?}");
            }
        }
        // The gate's own run has no network: no proxy in its environment.
        let calls = fake.calls();
        let Some(Call::Exec { env: run_env, .. }) = calls.iter().find(|c| is_exec(c, "python3")) else { panic!() };
        assert!(run_env.iter().all(|(k, _)| !k.eq_ignore_ascii_case("https_proxy")), "{run_env:?}");
    }

    #[test]
    fn a_clone_at_another_head_is_refused_and_destroyed() {
        let (mut fake, env) = (Fake::new(), env());
        fake.head = "f".repeat(40);
        let result = run(&fake, &env, &job("red"));
        assert!(result.out.contains("not at the head"), "{}", result.out);
        assert!(!fake.calls().iter().any(|c| is_exec(c, "python3")));
    }

    #[test]
    fn a_panic_still_destroys_the_sandbox() {
        let fake = Fake::new();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = Destroy { sandbox: &fake, name: "kiln-gate-1-aa".into() };
            panic!("boom");
        }));
        assert!(caught.is_err());
        assert_eq!(fake.calls(), [Call::Remove("kiln-gate-1-aa".into())]);
    }

    #[test]
    fn the_command_line_takes_a_job_and_a_config() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parsed = parse_cli(&args(&["gate-sandbox", "run", "--job", "j.json", "--config", "t.toml"])).unwrap();
        assert_eq!((parsed.job, parsed.config), (PathBuf::from("j.json"), PathBuf::from("t.toml")));
        assert!(parse_cli(&args(&["gate-sandbox", "run", "--config", "t.toml"])).is_err());
        assert!(parse_cli(&args(&["gate-sandbox", "run", "--job", "j", "--config", "t", "--x"])).is_err());
    }

    #[test]
    fn written_files_never_go_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "keep").unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::os::unix::fs::symlink(&outside, out.join("a.txt")).unwrap();
        write_files(&out, &[("a.txt".into(), b"new".to_vec())]).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(out.join("a.txt")).unwrap(), "new");
        assert!(write_files(&out, &[("../b".into(), vec![])]).is_err());
    }

    #[test]
    fn gate_py_runs_in_place_from_the_factory_mount_and_is_not_copied() {
        let (fake, env) = (Fake::new(), env());
        run(&fake, &env, &job("red"));
        let calls = fake.calls();
        let Some(Call::Exec { argv, .. }) = calls.iter().find(|c| is_exec(c, "python3")) else { panic!("{calls:?}") };
        assert_eq!(argv[1], "/opt/kiln/factory/scripts/gate.py", "next to its sibling modules");
        assert_eq!(argv[1], GATE_PY);
        assert!(argv.windows(2).any(|w| w == ["--main", MAIN_MOUNT]), "scripts/ci is the main checkout's: {argv:?}");
        assert!(!calls.iter().any(|c| matches!(c, Call::Put(dest) if dest.ends_with("gate.py"))));
        let provision = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/provision.sh")).unwrap();
        assert!(!provision.contains("/opt/kiln/gate.py") && !provision.contains("install -D"), "provision.sh no longer copies gate.py");
    }

    #[test]
    fn exit_1_without_a_verdict_line_is_a_refusal_not_a_fail() {
        let env = env();
        for (status, stdout) in [(1, "Traceback (most recent call last):\nImportError\n"), (0, "all fine\n"), (1, "PASS\n"), (2, "oops\n"), (1, "")] {
            let mut fake = Fake::new();
            fake.gate = Ok(ExecOutput { status, stdout: stdout.into(), stderr: String::new() });
            let result = run(&fake, &env, &job("red"));
            assert_eq!((result.exit, result.out.as_str()), (2, "REFUSED gate sandbox: no verdict\n"), "{status} {stdout:?}");
        }
        // The app step has no verdict contract.
        let mut fake = Fake::new();
        fake.gate = Ok(ExecOutput { status: 1, stdout: "whatever".into(), stderr: String::new() });
        let mut j = job("app");
        j.command = Some(argv(&["echo"]));
        assert_eq!(run(&fake, &env, &j).exit, 1);
    }

    #[test]
    fn the_fetch_reads_no_configuration_of_the_branch() {
        let (fake, env) = (Fake::new(), env());
        run(&fake, &env, &job("red"));
        let calls = fake.calls();
        let first_fetch = index_of(&calls, |c| is_exec(c, "cargo"));
        let clean = index_of(
            &calls,
            |c| matches!(c, Call::Exec { user: ExecUser::Root, argv, .. } if argv == &argv_of(&["find", CLONE, "-name", ".npmrc", "-delete"])),
        );
        assert!(clean < first_fetch, "root removes the branch's .npmrc files first: {calls:?}");
        let fetches: Vec<&Call> = calls.iter().filter(|c| is_exec(c, "cargo") || is_exec(c, "npm")).collect();
        assert_eq!(fetches.len(), 3);
        let expected = [
            ("CARGO_BUILD_RUSTC", "rustc"),
            ("CARGO_BUILD_RUSTC_WRAPPER", ""),
            ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", ""),
            ("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
            ("CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS", "cargo:token"),
            ("RUSTUP_TOOLCHAIN", "stable"),
            ("npm_config_git", "/usr/bin/git"),
            ("npm_config_userconfig", "/opt/kiln/home/npmrc"),
            ("npm_config_globalconfig", "/opt/kiln/home/npmrc-global"),
            ("HOME", HOME),
            ("XDG_RUNTIME_DIR", "/home/station/.run"),
        ];
        for call in &fetches {
            let Call::Exec { user, env, workdir, .. } = call else { unreachable!() };
            assert_eq!((*user, workdir.as_deref()), (ExecUser::Uid(2001), Some("/")), "no cwd inside the clone");
            for (key, value) in expected {
                assert!(env.contains(&(key.to_string(), value.to_string())), "{key} in {env:?}");
            }
            assert!(env.iter().all(|(k, _)| k != "DATABASE_URL"), "the fetch has no database");
        }
        let Call::Exec { argv, .. } = fetches[0] else { unreachable!() };
        assert_eq!(argv, &argv_of(&["cargo", "fetch", "--locked", "--manifest-path", "/work/repo/Cargo.toml"]));
        let Call::Exec { argv, .. } = fetches[1] else { unreachable!() };
        assert_eq!(argv, &argv_of(&["npm", "ci", "--ignore-scripts", "--prefix", "/work/repo/tests/e2e"]));
        // The root's packages too (`scripts/build.sh` needs maplibre-gl), hardened the same way.
        let Call::Exec { argv, .. } = fetches[2] else { unreachable!() };
        assert_eq!(argv, &argv_of(&["npm", "ci", "--ignore-scripts", "--prefix", "/work/repo"]));
    }

    fn argv_of(parts: &[&str]) -> Vec<String> {
        argv(parts)
    }

    #[test]
    fn the_image_installs_and_provisioning_checks_the_tools_the_gates_run() {
        let script = include_str!("../../sandbox/provision.sh");
        let image = include_str!("../../sandbox/Dockerfile");
        // Only the registries are reachable while provisioning runs, so nothing is installed then: the image holds it all.
        for install in ["apt-get", "curl ", "npx --yes"] {
            assert!(!script.contains(install), "{install} in provision.sh");
        }
        assert!(script.contains("build-image.sh"), "a stale image says how to rebuild it");
        for tool in ["just postgresql-client", "git python3 lsof", "build-essential", "@anthropic-ai/claude-code", "playwright@$PLAYWRIGHT_VERSION\" install"] {
            assert!(image.contains(tool), "{tool} in the Dockerfile");
        }
        // Bazel fetches Rust and its tools itself: the image and provisioning have nothing of Cargo.
        let build = include_str!("../../sandbox/build-image.sh");
        for (name, text) in [("Dockerfile", image), ("provision.sh", script), ("build-image.sh", build)] {
            for gone in ["rustup", "cargo", "Cargo", "CARGO", "RUSTUP", "wasm-bindgen", "rust-toolchain"] {
                assert!(!text.contains(gone), "{gone} in {name}");
            }
        }
        let checked = script.lines().find_map(|l| l.trim().strip_prefix("for tool in ")?.strip_suffix("; do")).expect("a presence check");
        for tool in ["bazel", "just", "git", "python3", "lsof", "pkill", "pgrep"] {
            assert!(checked.split(' ').any(|t| t == tool), "{tool} in {checked}");
        }
        assert!(image.contains("procps"), "pkill and pgrep");
        // The database is the shared Postgres's (`Docker::create`): provision.sh starts none and prints no URL.
        for gone in ["PG_", "pg_ctl", "initdb", "DATABASE_URL", "psql"] {
            assert!(!script.contains(gone), "{gone} in provision.sh");
        }
        assert!(script.contains("sys.version_info >= (3, 11)") && script.contains("exit 69"), "a version check that fails the provision");
    }

    /// An executable shell script `name` in `bin`, to stand for a command.
    fn stub(bin: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn put_file(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const PACKAGE_LOCK: &str = "{\n  \"packages\": {\n    \"node_modules/playwright-core\": {\n      \"version\": \"1.66.1\"\n    }\n  }\n}\n";

    /// What `provision.sh` looks at, made up under a temporary folder: the image's files, the mounts, the clone and the tools.
    struct FakeSandbox(tempfile::TempDir);

    impl FakeSandbox {
        fn new() -> FakeSandbox {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            put_file(root, "opt/kiln/bazel-version", "9.4.0\n");
            put_file(root, "opt/kiln/playwright-version", "1.66.1\n");
            put_file(root, "opt/kiln/main/MODULE.bazel", "");
            put_file(root, "opt/kiln/main/.bazelversion", "9.4.0\n");
            put_file(root, "opt/kiln/main/tests/e2e/package-lock.json", PACKAGE_LOCK);
            put_file(root, "opt/kiln/factory/scripts/gate.py", "");
            for folder in ["opt/kiln/browsers", "opt/kiln/tiles", "work/repo", "bin"] {
                std::fs::create_dir_all(root.join(folder)).unwrap();
            }
            for tool in ["bazel", "just", "node", "npm", "npx", "python3", "git", "lsof", "pkill", "pgrep"] {
                stub(&root.join("bin"), tool, "exit 0");
            }
            stub(&root.join("bin"), "id", "echo 0");
            FakeSandbox(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.path().join(rel)
        }

        /// The real script, with its two fixed roots moved under the temporary folder.
        fn provision(&self, role: &str) -> (Option<i32>, String) {
            let root = self.0.path().to_str().unwrap();
            let script = include_str!("../../sandbox/provision.sh")
                .replace("/opt/kiln", &format!("{root}/opt/kiln"))
                .replace("/work/repo", &format!("{root}/work/repo"));
            let out = std::process::Command::new("bash")
                .args(["-c", &script, "provision.sh", role])
                .env_clear()
                .env("PATH", format!("{root}/bin:/usr/bin:/bin"))
                .output()
                .unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    #[test]
    fn provision_sh_needs_no_cargo_file_and_links_the_tiles() {
        for role in ["gate", "app"] {
            let fake = FakeSandbox::new();
            let (status, err) = fake.provision(role);
            assert_eq!(status, Some(0), "{role}: {err}");
            assert_eq!(std::fs::read_link(fake.path("work/repo/web/data/metro")).unwrap(), fake.path("opt/kiln/tiles"));
            assert!(!fake.path("work/repo/.tools").exists(), "no tools of Kiln's are linked into the clone");
        }
    }

    #[test]
    fn provision_sh_refuses_an_image_that_is_not_the_one_main_pins() {
        for (file, text) in [("opt/kiln/main/.bazelversion", "9.5.0\n"), ("opt/kiln/bazel-version", "8.0.0\n"), ("opt/kiln/playwright-version", "1.0.0\n")] {
            let fake = FakeSandbox::new();
            put_file(fake.0.path(), file, text);
            let (status, err) = fake.provision("gate");
            assert_eq!(status, Some(69), "{file}: {err}");
            assert!(err.contains("build the image again"), "{err}");
        }
        let fake = FakeSandbox::new();
        std::fs::remove_file(fake.path("opt/kiln/bazel-version")).unwrap();
        let (status, err) = fake.provision("gate");
        assert!(status == Some(69) && err.contains("build the image again"), "{status:?} {err}");
        let fake = FakeSandbox::new();
        put_file(fake.0.path(), "opt/kiln/main/.bazelversion", "\n");
        assert_eq!(fake.provision("gate").0, Some(65), "no version to compare");
    }

    #[test]
    fn provision_sh_requires_the_module_file_the_pins_and_the_gate() {
        for missing in ["opt/kiln/main/MODULE.bazel", "opt/kiln/main/.bazelversion", "opt/kiln/factory/scripts/gate.py"] {
            let fake = FakeSandbox::new();
            std::fs::remove_file(fake.path(missing)).unwrap();
            let (status, err) = fake.provision("gate");
            assert!(status == Some(66) && err.contains(missing), "{missing}: {status:?} {err}");
        }
        // A model station's sandbox mounts no factory folder.
        let fake = FakeSandbox::new();
        std::fs::remove_dir_all(fake.path("opt/kiln/factory")).unwrap();
        assert_eq!(fake.provision("app").0, Some(0));
    }

    #[test]
    fn provision_sh_writes_nothing_through_a_link_of_the_branch() {
        for link in ["work/repo/web", "work/repo/web/data", "work/repo/web/data/metro"] {
            let fake = FakeSandbox::new();
            let elsewhere = fake.path("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let at = fake.path(link);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            if link.ends_with("metro") {
                // A real folder where the link goes.
                std::fs::create_dir(&at).unwrap();
            } else {
                std::os::unix::fs::symlink(&elsewhere, &at).unwrap();
            }
            let (status, err) = fake.provision("gate");
            assert_eq!(status, Some(73), "{link}: {err}");
            assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "{link}");
        }
    }

    /// `build-image.sh` of a made-up main checkout, with a `docker` that records its arguments.
    fn build_image(files: &[(&str, &str)]) -> (Option<i32>, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        stub(&bin, "docker", "echo \"$@\" > \"$0.args\"");
        for (rel, text) in files {
            put_file(&dir.path().join("main"), rel, text);
        }
        let out = std::process::Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/build-image.sh"))
            .arg(dir.path().join("main"))
            .arg("kiln-toolchain:3")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let args = std::fs::read_to_string(bin.join("docker.args")).unwrap_or_default();
        (out.status.code(), args, String::from_utf8_lossy(&out.stderr).into_owned())
    }

    #[test]
    fn build_image_sh_takes_the_versions_from_the_main_checkout() {
        let lock = ("tests/e2e/package-lock.json", PACKAGE_LOCK);
        let (status, args, err) = build_image(&[(".bazelversion", "9.4.0\n"), lock]);
        assert_eq!(status, Some(0), "{err}");
        for part in ["--build-arg BAZEL_VERSION=9.4.0 ", "--build-arg PLAYWRIGHT_VERSION=1.66.1 ", "-t kiln-toolchain:3 "] {
            assert!(args.contains(part), "{part} in {args}");
        }
        for files in [vec![lock], vec![(".bazelversion", "latest\n"), lock], vec![(".bazelversion", "9.4.0\n")]] {
            let (status, args, err) = build_image(&files);
            assert_eq!((status, args.as_str()), (Some(65), ""), "{files:?}: {err}");
        }
    }

    /// The Dockerfile's step that installs Bazel, run here with stubbed downloads, for an architecture and a version.
    fn install_bazel(arch: &str, version: &str) -> (bool, String, String) {
        let image = include_str!("../../sandbox/Dockerfile");
        let step = image.split("\n\n").find_map(|block| block.split_once("\nRUN arch=").map(|(_, rest)| format!("arch={rest}"))).expect("the Bazel step");
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        stub(&bin, "dpkg", &format!("echo {arch}"));
        stub(&bin, "curl", "echo \"$@\" >> \"$0.args\"");
        stub(&bin, "sha256sum", "cat >> \"$0.in\"");
        stub(&bin, "chmod", "exit 0");
        let step = step.replace("/opt/kiln", &format!("{}/opt/kiln", dir.path().display()));
        let out = std::process::Command::new("sh")
            .args(["-c", &step])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("BAZEL_VERSION", version)
            .output()
            .unwrap();
        let read = |name: &str| std::fs::read_to_string(bin.join(name)).unwrap_or_default();
        let said = format!("{}{}", read("sha256sum.in"), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), read("curl.args"), said)
    }

    #[test]
    fn the_dockerfile_installs_only_a_bazel_whose_hash_it_pins() {
        let (ok, fetched, checked) = install_bazel("arm64", "9.4.0");
        assert!(ok, "{checked}");
        assert!(fetched.contains("/releases/download/9.4.0/bazel-9.4.0-linux-arm64"), "{fetched}");
        assert!(checked.starts_with("5d9b8944bccfe51e6de6926299f3f66a7032d02fd8c946a91caf9f3969ed18f1  "), "{checked}");
        for (arch, version) in [("amd64", "9.4.0"), ("arm64", "9.5.0"), ("arm64", "")] {
            let (ok, fetched, said) = install_bazel(arch, version);
            assert!(!ok && fetched.is_empty() && said.contains("no pinned sha256"), "{arch} {version}: {fetched} {said}");
        }
    }

    #[test]
    fn the_stale_age_is_the_longest_job_not_this_ones() {
        let (mut fake, mut env) = (Fake::new(), env());
        env.cfg.green_timeout_min = 120;
        let now = 1_800_000_000;
        // This job's own timeout is 10 minutes, but a green job may run 2 hours: 3 hours old is still live.
        let live = format!("{GATE_PREFIX}{}-aaaaaaaa", now - 3 * 3600);
        let dead = format!("{GATE_PREFIX}{}-bbbbbbbb", now - 6 * 3600);
        fake.listing = vec![live.clone(), dead.clone()];
        run(&fake, &env, &job("red"));
        let removed: Vec<Call> = fake.calls().into_iter().filter(|c| matches!(c, Call::Remove(n) if *n == live || *n == dead)).collect();
        assert_eq!(removed, [Call::Remove(dead)]);
    }

    #[test]
    fn text_outputs_must_be_utf8_and_names_need_a_known_extension() {
        let (mut fake, env) = (Fake::new(), env());
        fake.files.insert(format!("{OUT_DIR}/ok.json"), b"{}".to_vec());
        fake.files.insert(format!("{OUT_DIR}/bin.log"), vec![0xff, 0xfe, 0x00]);
        fake.files.insert(format!("{OUT_DIR}/bin.txt"), vec![0xc3, 0x28]);
        let mut j = job("red");
        j.outputs = ["ok.json", "bin.log", "bin.txt"].map(String::from).to_vec();
        let result = run(&fake, &env, &j);
        assert_eq!(result.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["ok.json"]);
        assert_eq!(result.dropped.len(), 2);
        for bad in ["run.sh", "noextension", "a.exe", ".png", "x.jpeg", "x.PNG"] {
            let mut j = job("red");
            j.outputs = vec![bad.to_string()];
            assert_eq!(run(&Fake::new(), &env, &j).exit, 2, "{bad}");
        }
    }

    #[test]
    fn a_refusal_is_printed_for_outputs_that_cannot_be_written_and_for_a_bad_command_line() {
        let result = JobResult { exit: 0, out: "PASS\n".into(), files: vec![("a.txt".into(), b"x".to_vec())], dropped: vec!["b.txt: too large".into()] };
        let (out, err, exit) = finish(result.clone(), Path::new("/nonexistent-kiln-dir"));
        assert_eq!((exit, err.len()), (2, 0));
        assert!(out.starts_with("REFUSED gate sandbox: the outputs could not be written"), "{out}");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(finish(result, dir.path()), ("PASS\n".to_string(), vec!["dropped b.txt: too large".to_string()], 0));
        assert!(prepare(&["gate-sandbox".to_string(), "run".to_string()]).unwrap_err().contains("--job"));
    }

    #[test]
    fn provision_sh_has_valid_bash_syntax() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let out = std::process::Command::new("bash").arg("-n").arg(&script).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = std::fs::read_to_string(&script).unwrap();
        assert!(text.contains("set -euo pipefail"));
        // The sandbox's database is made on the shared Postgres by `Sandbox::create`: the script prints no URL.
        assert!(!text.contains("DATABASE_URL"));
    }

    #[test]
    fn provision_sh_takes_only_a_role_and_checks_it_first() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        for args in [vec![], vec!["other"], vec!["gate", "extra"], vec![""], vec!["gate;id"]] {
            let out = std::process::Command::new("bash").arg(&script).args(&args).output().unwrap();
            assert_eq!(out.status.code(), Some(64), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty(), "no output on stdout for a refused argument");
        }
        // The check precedes everything with a side effect.
        let text = std::fs::read_to_string(&script).unwrap();
        let check = text.find("gate | app) ;;").unwrap();
        for effect in ["mkdir", "ln -s"] {
            assert!(text.find(effect).unwrap() > check, "{effect} before the role check");
        }
    }

    #[test]
    fn provision_sh_leaves_the_clone_before_any_tool_and_never_writes_through_a_symlink() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let text = std::fs::read_to_string(&script).unwrap();
        let cd = text.lines().position(|l| l == "cd /").expect("the script leaves the clone with `cd /`");
        // EVERY invocation of a tool that reads configuration from the working directory is after the `cd /`.
        let mut seen = 0;
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with('#') {
                continue;
            }
            if code.contains("bazel ") || code.contains("npx ") || code.contains("npm ") {
                seen += 1;
                assert!(n > cd, "line {} runs a tool before `cd /`: {line}", n + 1);
            }
        }
        assert!(seen >= 1, "expected the tool check, saw {seen}");
        let first_tool = text.lines().position(|l| l.contains("the image's toolchain")).expect("the toolchain check");
        for var in ["HOME", "npm_config_userconfig", "npm_config_cache"] {
            assert!(text.lines().position(|l| l.starts_with(&format!("export {var}="))).is_some_and(|n| n < first_tool), "{var}");
        }
        // Every write into the clone goes through the checked helpers.
        for (n, line) in text.lines().enumerate() {
            if line.contains("WORKSPACE_DIR") && (line.contains("ln -s") || line.contains("mkdir") || line.contains("install ")) {
                panic!("line {} writes into the clone directly: {line}", n + 1);
            }
        }
        assert!(text.contains("-L \"$path\"") && text.contains("clone_dir \"$WORKSPACE_DIR/web/data\""));
    }

    #[test]
    fn a_hostile_cargo_config_in_the_working_directory_has_no_effect_on_a_refused_run() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cargo")).unwrap();
        let config = dir.path().join(".cargo/config.toml");
        std::fs::write(&config, "[build]\nrustc-wrapper = \"/nonexistent/hostile\"\n").unwrap();
        std::fs::write(dir.path().join(".npmrc"), "registry=http://hostile.invalid/\n").unwrap();
        let out = std::process::Command::new("bash").arg(&script).arg("bad").current_dir(dir.path()).output().unwrap();
        assert_eq!(out.status.code(), Some(64));
        assert!(out.stdout.is_empty());
        let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, [".cargo", ".npmrc"], "nothing was added to the directory");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[build]\nrustc-wrapper = \"/nonexistent/hostile\"\n");
    }
}
