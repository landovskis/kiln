//! The provisioned model sandbox: the implementer's, the red test-writer's and the product owner's. They run the project's own
//! tools (bazel, node, just) and need a database (the sandbox's own on the shared Postgres, which `Sandbox::create` makes), so
//! their sandbox is made the way a gate's is: from the warm image of where the workspace left main, with the package
//! registries, provisioned (`provision.sh <role>`), the dependencies fetched by the checked fetch (`fetch_dependencies`),
//! and then the registries taken away again so that the provider is the only site left (for the implementer, the two
//! crates.io download hosts too) (RULING 12 of the task 12 report: `set_network(Provider)` from a sandbox created with
//! registries). Only then does the model run. The implementer's Bazel alone is told of the proxy; the others' downloads
//! nothing.
//!
//! The provider's API key is in no sandbox (the proxy adds it). `runner_scan` still looks for its values in what leaves, so the key's
//! file is read on the host before the sandbox exists: a run that could not be scanned never starts. A provisioning step that fails is
//! a `REFUSED provisioning: <why>` failure, never a station answer.

use std::path::Path;
use std::time::Duration;

use crate::config::station_key;
use crate::config::{GateSandboxConfig, RunnerConfig};
use crate::gates::sandbox::{
    BROWSERS, CLONE, MAIN_MOUNT, NOFETCH, PROVISION_PATH, SETUP_TIMEOUT, Stop, TILES_MOUNT, add_to_bazelrc, argv, checker_mount, fetch_dependencies, must,
    must_provision, must_reach_database, place_fetched_lock, place_workspace,
};
use crate::gates::verification::VerificationService;
use crate::proxy::DEFAULT_TUNNEL_PORT;
use crate::sandbox::Caller;
use crate::sandbox::docker_net::PROXY_CONTAINER;
use crate::sandbox::runner::{StationJob, clip, describe, interrupted_run, warm_setup_commands, work_item};
use crate::sandbox::runner_scan::{KeyForms, refused_run};
use crate::sandbox::{ExecUser, Network, Sandbox, SandboxError, SandboxSpec, interrupted};
use kiln_core::provider::Station;

/// The role `provision.sh` is given: which tools the sandbox gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The implementer and the red test-writer: the gate's tools.
    Gate,
    /// The product owner: the app's tools.
    App,
}

impl Role {
    /// `provision.sh`'s only argument.
    pub fn arg(self) -> &'static str {
        match self {
            Role::Gate => "gate",
            Role::App => "app",
        }
    }
}

/// What provisioning reads that the station's job does not carry: the sandbox settings, the main checkout (mounted read-only), the
/// API key's file and the port the app listens on.
#[derive(Debug, Clone, Copy)]
pub struct Provisioning<'a> {
    pub gate: &'a GateSandboxConfig,
    pub main: &'a Path,
    /// The factory folder: `check_fetch.py` is in it.
    pub factory: &'a Path,
    /// The warm images the sandbox is made from.
    pub(crate) warm: &'a dyn VerificationService,
    /// `[sandbox] api_key_file`: what the credential scan looks for is read from it, on the host. Neither the file nor its value goes
    /// into the sandbox.
    pub api_key_file: &'a Path,
    pub port: u16,
    /// The scratch folder made in the sandbox for the model's outputs (the product owner's pictures), read out after the credential
    /// scan; `None` for a station that returns only its answer and its commits.
    pub out_dir: Option<&'a str>,
}

/// A provisioned sandbox, ready for the model.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Provisioned {
    /// Where the clone is inside the sandbox (provision.sh's `/work/repo`).
    pub clone: String,
    /// The environment the station gets in addition to its own: no host value.
    pub env: Vec<(String, String)>,
    /// What the scan of the station's output looks for.
    pub keys: KeyForms,
}

/// How the reason of a provisioning the checker refused begins. It would refuse the same head again: the implement loop
/// gives such an issue to a person.
pub(crate) const FETCH_REFUSED: &str = "REFUSED provisioning: FAIL fetch: ";

/// A refused provisioning: the reason the caller shows (redacted, clipped) and the fixed detail for the attempt row.
fn refuse(step: &str, why: &str, secrets: &[String]) -> (String, String) {
    let reason = clip(why, secrets);
    let mut detail = format!("provisioning failed at {step}");
    if let Some(cause) = provisioning_cause(&reason) {
        detail.push_str(" · ");
        detail.push_str(&cause);
    }
    (format!("REFUSED provisioning: {reason}"), detail)
}

// Attempt rows must never contain arbitrary sandbox output, paths or command arguments.
// Keep only known program names, numeric exit codes and Kiln's own failure categories.
fn provisioning_cause(reason: &str) -> Option<String> {
    let warm = reason.strip_prefix("the warm image was not built: ");
    let message = warm.unwrap_or(reason);
    if let Some((command, status)) = message.split_once(" exited ")
        && let Some(code) = status.split(':').next()?.parse::<i32>().ok()
        && let Some(program) = command.trim_matches('`').split_whitespace().next()
        && matches!(program, "npm" | "bazel" | "git" | "bash" | "sh" | "check_fetch.py" | "pnpm" | "chown" | "mkdir" | "cp" | "rm")
    {
        let label = if command.starts_with("`npm ci ") { "npm ci" } else { program };
        let prefix = if warm.is_some() { "warm image build · " } else { "" };
        return Some(format!("{prefix}{label} exited {code}"));
    }
    if warm.is_some() {
        return Some("warm image build failed".into());
    }
    [
        "verification cache input unavailable",
        "the warm build's sandbox could not be created",
        "the sandbox could not be created",
        "the warm image could not be committed",
        "the sandbox's database cannot be reached",
        "FAIL fetch",
    ]
    .into_iter()
    .find(|label| reason.starts_with(label))
    .map(str::to_owned)
}

/// A command that had to succeed did not: Kiln's own interrupt is the interrupted outcome, anything else a refusal.
fn stopped_or_refused(step: &str, why: Stop, secrets: &[String]) -> (String, String) {
    match why {
        Stop::Interrupted => interrupted_run(),
        Stop::Failed(why) | Stop::Rejected(why) => refuse(step, &why, secrets),
    }
}

/// Makes the model's sandbox and brings it to the state the station runs in. See the module's text for the order. `Ok` is the
/// clone's place and the environment to add to the station's; `Err` is a failed run (the caller destroys the sandbox).
pub(crate) fn provision_model_sandbox(sandbox: &dyn Sandbox, cfg: &RunnerConfig, job: &StationJob, name: &str) -> Result<Provisioned, (String, String)> {
    let (Some(role), Some(provisioning), Some(workspace)) = (job.provision, job.provisioning, job.workspace) else {
        return Err(refuse("the request", "the job lacks the settings or the workspace of a provisioned station", job.secrets));
    };
    let secrets = job.secrets;
    // Everything read from the host is read before the sandbox exists.
    let profile = provisioning.warm.environment();
    let script = std::fs::read(profile.provision_script.as_ref().unwrap_or(&provisioning.gate.provision_script))
        .map_err(|e| refuse("the script", &format!("the provision script cannot be read: {e}"), secrets))?;
    let keys = KeyForms::read(provisioning.api_key_file).map_err(|refusal| refused_run(&refusal))?;
    let uid = cfg.restricted_uid;
    let base = provisioning.warm.base_of(provisioning.main, workspace, None).map_err(|why| refuse("the base", &why, secrets))?;
    let mut spec = SandboxSpec {
        name: name.to_string(),
        source_repo: workspace.to_path_buf(),
        cpus: cfg.cpus,
        memory: cfg.memory.clone(),
        network: profile.job_network(&provisioning.gate.registries),
        read_only_mounts: vec![(provisioning.main.to_path_buf(), MAIN_MOUNT.to_string()), (provisioning.gate.tiles_dir.clone(), TILES_MOUNT.to_string())],
        image: None,
        caller: Caller::station(work_item(job), station_key(job.station)),
        database: true,
    };
    let stopped = |e: &SandboxError| (*e == SandboxError::Interrupted).then(interrupted_run);
    if profile.checked_bazel.is_some() {
        spec.read_only_mounts.push(checker_mount(provisioning.factory));
    }
    provisioning.warm.provision(sandbox, provisioning.main, &base, uid, &mut spec).map_err(|why| stopped_or_refused("create", why, secrets))?;
    // The sandbox's own database on the shared Postgres, made by `create` and dropped when the caller removes the sandbox.
    let url = sandbox.database_url(name).map_err(|e| refuse("the database", &format!("the sandbox's database cannot be had: {}", describe(&e)), secrets))?;
    // Only the registries, while the tools and the locked dependencies are fetched.
    if let Err(e) = sandbox.set_network(name, &spec.network) {
        return Err(stopped(&e).unwrap_or_else(|| refuse("the registries", &format!("the registries could not be allowed: {}", describe(&e)), secrets)));
    }
    let owner = format!("{uid}:{uid}");
    let root = |step: &str, command: &[String], timeout: Duration| {
        if interrupted() {
            return Err(interrupted_run());
        }
        must(sandbox, name, ExecUser::Root, &[], None, command, timeout).map_err(|why| stopped_or_refused(step, why, secrets))
    };
    // The workspace's clone is put at CLONE, where provision.sh knows it (`place_workspace`).
    let place = std::iter::once(argv(&["mkdir", "-p", "/work"])).chain(place_workspace(workspace));
    for (index, step) in place.chain(warm_setup_commands(uid, CLONE)).enumerate() {
        root(&format!("setup step {index}"), &step, SETUP_TIMEOUT)?;
    }
    if let Err(e) = sandbox.put_file(name, PROVISION_PATH, &script) {
        return Err(stopped(&e).unwrap_or_else(|| refuse("the script", &format!("the provision script could not be placed: {}", describe(&e)), secrets)));
    }
    if interrupted() {
        return Err(interrupted_run());
    }
    must_provision(sandbox, name, role.arg()).map_err(|why| stopped_or_refused("provision.sh", why, secrets))?;
    // The clone belongs to the restricted user from here (links are not followed).
    root("the clone's owner", &["chown".to_string(), "-R".into(), "-h".into(), owner, CLONE.to_string()], SETUP_TIMEOUT)?;
    fetch_dependencies(profile, sandbox, name, uid, &base).map_err(|why| stopped_or_refused("the fetch", why, secrets))?;
    // The product owner builds and runs the app and exports no commits, so it is given the lock the fetch wrote. A writer's
    // commits come from its clone, which stays as the branch has it.
    if profile.checked_bazel.is_some() && matches!(job.station, Station::ProductOwner | Station::Explore) {
        place_fetched_lock(sandbox, name, uid).map_err(|why| stopped_or_refused("the fetched lock", why, secrets))?;
    }
    if interrupted() {
        return Err(interrupted_run());
    }
    // From here the provider is the only site reachable, and for the implementer the two crates.io download hosts as well.
    // No plan names a new crate now (a crate change is a person's), and `just repin` cannot run here, since it also needs
    // GitHub; whether the implementer keeps these hosts is undecided. If the network cannot be limited, the model never runs.
    let crates = profile.checked_bazel.is_some() && job.station == Station::Implement;
    let network = if crates { Network::ProviderAndCrates } else { Network::Provider };
    if let Err(e) = sandbox.set_network(name, &network) {
        return Err(
            stopped(&e).unwrap_or_else(|| refuse("the network", &format!("the network could not be limited to the provider: {}", describe(&e)), secrets))
        );
    }
    // Bazel alone is pointed at the proxy, by its own settings: nothing else the model runs is told of a way out. Every
    // other station's Bazel downloads nothing.
    let proxy = format!("common --repo_env=HTTPS_PROXY=http://{PROXY_CONTAINER}:{DEFAULT_TUNNEL_PORT}");
    let (host, port) =
        (format!("startup --host_jvm_args=-Dhttps.proxyHost={PROXY_CONTAINER}"), format!("startup --host_jvm_args=-Dhttps.proxyPort={DEFAULT_TUNNEL_PORT}"));
    let rc: &[&str] = if crates { &[&proxy, &host, &port] } else { &[NOFETCH] };
    if profile.checked_bazel.is_some() {
        add_to_bazelrc(sandbox, name, uid, rc).map_err(|why| stopped_or_refused("the bazelrc", why, secrets))?;
    }
    // The station's environment gets the database and the port, in-sandbox constants and nothing from the host.
    let env = vec![
        ("E2E_PORT".to_string(), provisioning.port.to_string()),
        ("DATABASE_URL".to_string(), url),
        ("PLAYWRIGHT_BROWSERS_PATH".to_string(), BROWSERS.to_string()),
    ];
    // The scratch folder of a station that returns pictures: new, owned by the model's user, before the model runs.
    if let Some(dir) = provisioning.out_dir {
        crate::sandbox::runner_owner::make_dir(sandbox, name, uid, dir).map_err(|r| match r {
            crate::sandbox::runner_owner::Refused::Interrupted => interrupted_run(),
            crate::sandbox::runner_owner::Refused::At(place) => refuse("the scratch folder", place, secrets),
        })?;
    }
    must_reach_database(sandbox, name).map_err(|why| stopped_or_refused("the database", why, secrets))?;
    Ok(Provisioned { clone: CLONE.to_string(), env, keys })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::sandbox::CHECKER;
    use crate::implement::accept_verdict::OWNER_SCHEMA;
    use crate::implement::code_answers::{IMPLEMENT_SCHEMA, RED_TEST_WRITER_SCHEMA};
    use crate::sandbox::runner::{StationRun, run_station};
    use crate::sandbox::runner_provision::FETCH_REFUSED;
    use crate::sandbox::runner_testkit::{
        API_KEY, Call, DATABASE_URL, Fake, NONE, WORKSPACE, api_key_file, cfg, done, feed_of, job as base_job, key, new_store, reason, stream, tool_line,
    };
    use crate::sandbox::runner_testkit::{OneImage, TAG};
    use crate::store::Store;
    use kiln_core::provider::Outcome;
    use std::cell::RefCell;

    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const SCRIPT: &[u8] = b"#!/bin/bash\n# the trusted script\n";
    const REGISTRIES: [&str; 2] = ["index.crates.io", "registry.npmjs.org"];

    fn gate_cfg(dir: &Path) -> GateSandboxConfig {
        std::fs::write(dir.join("provision.sh"), SCRIPT).unwrap();
        GateSandboxConfig {
            cpus: 4,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 30,
            app_timeout_min: 30,
            provision_script: dir.join("provision.sh"),
            tiles_dir: "/srv/tiles".into(),
            registries: REGISTRIES.iter().map(|h| h.to_string()).collect(),
        }
    }

    fn implement_done() -> String {
        stream(&format!(r#"{{"head":"{HEAD}","commits":["{HEAD} Make it"],"checks":"ok","notes":""}}"#), "[]", false, "ok")
    }

    /// Runs a provisioned station (`station`, answering with its schema) against `fake`.
    fn run_provisioned(fake: &Fake, store: &Store, station: Station, role: Role) -> StationRun {
        run_provisioned_in(fake, store, station, role, Path::new(WORKSPACE))
    }

    /// `run_provisioned` on the workspace `workspace`.
    fn run_provisioned_in(fake: &Fake, store: &Store, station: Station, role: Role, workspace: &Path) -> StationRun {
        let dir = tempfile::tempdir().unwrap();
        run_provisioned_with(fake, store, station, role, workspace, &api_key_file(dir.path()))
    }

    /// `run_provisioned_in` with the provider's key in `api_key_file`.
    fn run_provisioned_with(fake: &Fake, store: &Store, station: Station, role: Role, workspace: &Path, api_key_file: &Path) -> StationRun {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_cfg(dir.path());
        let issue = key();
        let provisioning = Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            factory: Path::new("/srv/factory"),
            warm: &OneImage,
            api_key_file,
            port: 20007,
            out_dir: None,
        };
        let schema = match station {
            Station::Implement => IMPLEMENT_SCHEMA,
            Station::ProductOwner => OWNER_SCHEMA,
            _ => RED_TEST_WRITER_SCHEMA,
        };
        let mode = if station == Station::TestWriter { crate::sandbox::runner::StationMode::Red } else { crate::sandbox::runner::StationMode::Default };
        let job = StationJob {
            station,
            schema: Some(schema),
            mode,
            workspace: Some(workspace),
            export_from: (station != Station::ProductOwner).then(|| BASE.to_string()),
            max_bundle_bytes: 1000,
            provision: Some(role),
            provisioning: Some(provisioning),
            ..base_job(&issue, NONE)
        };
        let ticks = RefCell::new(100);
        let clock = || {
            *ticks.borrow_mut() += 5;
            *ticks.borrow()
        };
        run_station(fake, store, &cfg(), &job, &clock)
    }

    fn implementer_fake() -> Fake {
        Fake::answering(done(implement_done()))
    }

    /// One call, as a short text to look for in an ordered list.
    fn label(call: &Call) -> String {
        match call {
            Call::Create(_) => "create".into(),
            Call::SetNetwork(_, Network::Registries(_)) => "network registries".into(),
            Call::SetNetwork(_, Network::Provider) => "network provider".into(),
            Call::SetNetwork(_, Network::ProviderAndCrates) => "network provider and crates".into(),
            Call::SetNetwork(_, Network::None) => "network none".into(),
            Call::Exec { user, argv, .. } => {
                let who = match user {
                    ExecUser::Root => "root",
                    ExecUser::Uid(_) => "user",
                };
                match argv[0].as_str() {
                    "bash" => format!("{who} provision {}", argv[2]),
                    "git" => format!("{who} {} {}", argv[0], argv[1]),
                    "timeout" => format!("{who} claude"),
                    "sh" => format!("{who} sh {}", crate::sandbox::runner_testkit::script_name(&argv[2])),
                    other => format!("{who} {other}"),
                }
            }
            Call::Put { dest, .. } => format!("put {dest}"),
            Call::Remove(_) => "remove".into(),
            Call::List(_) => "list".into(),
            // The bundle is what leaves; the objects are only looked at.
            Call::Get { src, .. } if src == crate::sandbox::runner::BUNDLE_PATH => "get".into(),
            Call::Get { src, .. } => format!("read {src}"),
            Call::DatabaseUrl(_) => "database".into(),
        }
    }

    fn labels(fake: &Fake) -> Vec<String> {
        fake.calls().iter().map(label).collect()
    }

    fn position(list: &[String], what: &str) -> usize {
        list.iter().position(|l| l == what).unwrap_or_else(|| panic!("{what} is not in {list:#?}"))
    }

    #[test]
    fn a_provisioned_station_on_a_linked_worktree_gets_a_clone_never_a_copy_of_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let work = crate::sandbox::runner_testkit::linked_worktree(dir.path());
        let (_store_dir, store) = new_store();
        let fake = implementer_fake();
        let run = run_provisioned_in(&fake, &store, Station::Implement, Role::Gate, &work);
        assert_eq!(run.outcome, Outcome::Succeeded, "{:?}", run.outcome);
        // Right after `/work` is made, the clone is made from the read-only mount at CLONE; the worktree itself is never copied
        // (its `.git` file would point the copy at the host's git directory).
        let root = crate::sandbox::runner_testkit::execs_of(&fake, ExecUser::Root);
        let clone = crate::sandbox::clone_worktree(CLONE);
        assert_eq!(root[0], argv(&["mkdir", "-p", "/work"]));
        assert_eq!(root[1..=clone.len()], clone[..]);
        let at = work.to_string_lossy();
        assert!(!root.iter().flatten().any(|arg| arg.as_str() == at), "{root:?}");
    }

    #[test]
    fn an_implementer_sandbox_is_provisioned_before_the_station_runs() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(run.outcome, Outcome::Succeeded, "{:?}", run.outcome);
        let list = labels(&fake);
        let order = [
            "create".to_string(),
            "network registries".into(),
            "root mkdir".into(),
            "root mv".into(),
            format!("put {PROVISION_PATH}"),
            "root provision gate".into(),
            "root chown".into(),
            "root find".into(),
            "user python3".into(),
            "user bazel".into(),
            "network provider and crates".into(),
            "user sh unknown".into(),
            "root pg_isready".into(),
            "user claude".into(),
        ];
        // An ordered subsequence: each step is found after the one before it.
        let mut from = 0;
        for step in &order {
            let found = list[from..].iter().position(|l| l == step).unwrap_or_else(|| panic!("{step} is not in order in {list:#?}"));
            from += found + 1;
        }
        // The sandbox: registries and the two read-only mounts, cloned from the issue's workspace.
        let Some(Call::Create(spec)) = fake.calls().into_iter().find(|c| matches!(c, Call::Create(_))) else { panic!("no create") };
        assert_eq!(spec.network, Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect()));
        assert_eq!(spec.source_repo, Path::new(WORKSPACE));
        assert_eq!(spec.image.as_deref(), Some(TAG), "the warm image of the workspace's fork from main");
        assert_eq!(
            spec.read_only_mounts,
            [
                ("/srv/main".into(), MAIN_MOUNT.to_string()),
                ("/srv/tiles".into(), TILES_MOUNT.to_string()),
                ("/srv/factory/scripts/check_fetch.py".into(), CHECKER.to_string())
            ]
        );
        // The provision script is the configured file's bytes, and the clone is where provision.sh expects it.
        let put = fake.calls().into_iter().find_map(|c| if let Call::Put { dest, bytes, .. } = c { (dest == PROVISION_PATH).then_some(bytes) } else { None });
        assert_eq!(put.as_deref(), Some(SCRIPT));
        let claude = fake.calls().into_iter().find_map(|c| match c {
            Call::Exec { argv, workdir, .. } if argv[0] == "timeout" => Some(workdir),
            _ => None,
        });
        assert_eq!(claude, Some(Some(CLONE.to_string())));
        // The sandbox is removed once, after everything.
        assert_eq!(list.iter().filter(|l| *l == "remove").count(), 1);
        // The product owner is provisioned with the app role.
        let fake = Fake::answering(done(stream("{}", "[]", false, "ok")));
        run_provisioned(&fake, &store, Station::ProductOwner, Role::App);
        assert!(labels(&fake).contains(&"root provision app".to_string()));
    }

    #[test]
    fn the_user_setup_is_that_of_the_warm_images_user_before_the_fetch() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let roots: Vec<Vec<String>> =
            fake.calls().into_iter().filter_map(|c| if let Call::Exec { user: ExecUser::Root, argv, .. } = c { Some(argv) } else { None }).collect();
        let steps = warm_setup_commands(cfg().restricted_uid, CLONE);
        for step in &steps {
            assert_eq!(roots.iter().filter(|r| *r == step).count(), 1, "{step:?}");
        }
        // The image holds the user, and its home holds the Bazel caches: a recursive change of owner would copy them all.
        assert!(!roots.iter().any(|r| r[0] == "useradd" || (r[0] == "chown" && r.contains(&"-R".to_string()) && r.iter().any(|a| a == "/home/station"))));
        // Root writes in the user's home only before anything of the user's has run there.
        let calls = fake.calls();
        let first_user = calls.iter().position(|c| matches!(c, Call::Exec { user: ExecUser::Uid(_), .. })).unwrap();
        for call in &calls[first_user..] {
            if let Call::Exec { user: ExecUser::Root, argv, .. } = call {
                assert!(!argv.iter().any(|a| a.starts_with("/home/station")), "{argv:?}");
            }
        }
        // The fetch is the restricted user's and has no credential in its environment.
        for call in fake.calls() {
            if let Call::Exec { argv, env, user: ExecUser::Uid(_), .. } = call
                && matches!(argv[0].as_str(), "bazel" | "npm")
            {
                assert!(env.iter().all(|(k, _)| k != "DATABASE_URL" && !k.starts_with("ANTHROPIC")), "{env:?}");
            }
        }
    }

    #[test]
    fn a_failed_provision_never_starts_the_station() {
        let (_dir, store) = new_store();
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let failures: Vec<(&str, Breaks)> = vec![
            ("create", Box::new(|f| f.create = Err(SandboxError::Failed("no image".into())))),
            ("registries", Box::new(|f| f.network_fails = vec![Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect())])),
            ("mv", Box::new(|f| f.exec_fails = Some(("mv".into(), 1)))),
            ("git config", Box::new(|f| f.exec_fails = Some(("git".into(), 9)))),
            ("the script cannot be placed", Box::new(|f| f.put = Err(SandboxError::Failed("full".into())))),
            ("provision.sh", Box::new(|f| f.exec_fails = Some(("bash".into(), 3)))),
            ("no database", Box::new(|f| f.database = Err(SandboxError::Failed("no database".into())))),
            ("chown", Box::new(|f| f.exec_fails = Some(("chown".into(), 1)))),
            ("find", Box::new(|f| f.exec_fails = Some(("find".into(), 1)))),
            ("the checker", Box::new(|f| f.exec_fails = Some(("python3".into(), 2)))),
            ("bazel", Box::new(|f| f.exec_fails = Some(("bazel".into(), 1)))),
            ("the provider-only network", Box::new(|f| f.network_fails = vec![Network::ProviderAndCrates])),
            ("the database is not reached", Box::new(|f| f.exec_fails = Some(("pg_isready".into(), 2)))),
        ];
        for (what, set) in failures {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            let why = reason(&run);
            assert!(why.starts_with("REFUSED provisioning: "), "{what}: {why}");
            assert!(run.result.is_none() && run.bundle.is_none(), "{what}");
            let list = labels(&fake);
            assert!(!list.contains(&"user claude".to_string()), "{what}: the station ran");
            assert_eq!(list.last().map(String::as_str), Some("remove"), "{what}: the sandbox is destroyed");
        }
    }

    #[test]
    fn the_station_gets_its_sandboxs_database_and_fetches_through_the_proxy() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let calls = fake.calls();
        let Some(Call::Create(spec)) = calls.iter().find(|c| matches!(c, Call::Create(_))) else { panic!("no create") };
        // The database is asked for right after the create, before anything runs in the sandbox, and by the sandbox's name.
        let create = calls.iter().position(|c| matches!(c, Call::Create(_))).unwrap();
        assert_eq!(calls[create + 1], Call::DatabaseUrl(spec.name.clone()));
        assert_eq!(calls.iter().filter(|c| matches!(c, Call::DatabaseUrl(_))).count(), 1);
        // The fetch goes through the proxy's tunnel; the database is reached directly.
        let fetches: Vec<&Call> = calls.iter().filter(|c| matches!(c, Call::Exec { argv, .. } if matches!(argv[0].as_str(), "bazel" | "npm"))).collect();
        assert!(fetches.len() > 5);
        for call in fetches {
            let Call::Exec { env, .. } = call else { unreachable!() };
            for (key, value) in [
                ("HTTPS_PROXY", "http://kiln-proxy:3128"),
                ("https_proxy", "http://kiln-proxy:3128"),
                ("NO_PROXY", "kiln-postgres"),
                ("no_proxy", "kiln-postgres"),
            ] {
                assert!(env.contains(&(key.to_string(), value.to_string())), "{key} in {env:?}");
            }
        }
        // A database that cannot be had refuses before anything runs, and the sandbox goes (and its database with it).
        let mut fake = implementer_fake();
        fake.database = Err(SandboxError::Failed("no database".into()));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED provisioning: the sandbox's database cannot be had: no database");
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Exec { .. })));
        assert_eq!(labels(&fake).last().map(String::as_str), Some("remove"));
    }

    #[test]
    fn a_failed_provision_script_says_why_on_its_last_stderr_line() {
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.provision_fails = Some((66, "provision: installing\nprovision.sh: missing /opt/kiln/main/Cargo.lock\n".into()));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED provisioning: bash exited 66: provision.sh: missing /opt/kiln/main/Cargo.lock");
    }

    #[test]
    fn a_provisioned_station_names_its_work_item_and_station() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_cfg(dir.path());
        let issue = kiln_core::facts::IssueKey { repo: "o/r".into(), identifier: "WI-12".into() };
        let job = StationJob {
            station: Station::Implement,
            schema: Some(IMPLEMENT_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            export_from: Some(BASE.to_string()),
            max_bundle_bytes: 1000,
            provision: Some(Role::Gate),
            provisioning: Some(Provisioning {
                gate: &gate,
                main: Path::new("/srv/main"),
                factory: Path::new("/srv/factory"),
                warm: &OneImage,
                api_key_file: &api_key_file(dir.path()),
                port: 20007,
                out_dir: None,
            }),
            ..base_job(&issue, NONE)
        };
        let run = run_station(&fake, &store, &cfg(), &job, &|| 100);
        assert_eq!(run.outcome, Outcome::Succeeded, "{:?}", run.outcome);
        let Some(Call::Create(spec)) = fake.calls().into_iter().find(|c| matches!(c, Call::Create(_))) else { panic!("no create") };
        assert_eq!(spec.caller, kiln_core::sandbox::Caller::station(Some("WI-12"), "implement"));
        assert!(spec.database, "a provisioned station gets a database");
    }

    #[test]
    fn a_reviewer_sandbox_is_not_provisioned() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(r#"{"verdict":"approve","findings":[],"summary":"fine"}"#, "[]", false, "ok")));
        let issue = key();
        let job = StationJob {
            station: Station::Reviewer,
            schema: Some(crate::implement::answers::REVIEWER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            ..base_job(&issue, NONE)
        };
        assert!(job.provision.is_none() && job.provisioning.is_none());
        run_station(&fake, &store, &cfg(), &job, &|| 100);
        let list = labels(&fake);
        assert!(!list.iter().any(|l| l.starts_with("network") || l.contains("provision") || l == "user bazel" || l == "root mv"), "{list:#?}");
        let Some(Call::Create(spec)) = fake.calls().into_iter().find(|c| matches!(c, Call::Create(_))) else { panic!("no create") };
        // The argument vector of a station sandbox is what it always was.
        assert_eq!(spec.network, Network::Provider);
        assert!(spec.read_only_mounts.is_empty());
        assert_eq!(spec.caller, kiln_core::sandbox::Caller::station(Some("CLM-12"), "reviewer"));
        assert!(!spec.database, "a station that is not provisioned gets no database");
        let setup: Vec<Vec<String>> =
            fake.calls().into_iter().filter_map(|c| if let Call::Exec { user: ExecUser::Root, argv, .. } = c { Some(argv) } else { None }).collect();
        assert_eq!(setup, crate::sandbox::runner::setup_commands(cfg().restricted_uid, WORKSPACE));
    }

    #[test]
    fn provisioning_without_its_settings_or_its_workspace_is_refused_before_any_sandbox() {
        let (_dir, store) = new_store();
        let issue = key();
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_cfg(dir.path());
        let settings = Some(Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            factory: Path::new("/srv/factory"),
            warm: &OneImage,
            api_key_file: Path::new("/srv/api-key"),
            port: 20007,
            out_dir: None,
        });
        let station = StationJob { provision: Some(Role::Gate), station: Station::Implement, schema: Some(IMPLEMENT_SCHEMA), ..base_job(&issue, NONE) };
        let no_settings = StationJob { workspace: Some(Path::new(WORKSPACE)), ..station };
        let no_workspace = StationJob { provisioning: settings, workspace: None, ..base_job(&issue, NONE) };
        let no_workspace = StationJob { provision: Some(Role::Gate), station: Station::Implement, schema: Some(IMPLEMENT_SCHEMA), ..no_workspace };
        for (what, bad) in [("no settings", no_settings), ("no workspace", no_workspace)] {
            let fake = implementer_fake();
            let run = run_station(&fake, &store, &cfg(), &bad, &|| 100);
            assert!(reason(&run).starts_with("REFUSED provisioning: "), "{what}");
            assert!(fake.calls().is_empty(), "{what}");
        }
    }

    /// What was added to the station user's bazelrc.
    fn bazelrc(fake: &Fake) -> String {
        let added: Vec<String> = fake
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Exec { argv, user: ExecUser::Uid(_), .. } if argv[0] == "sh" && argv[2].ends_with(">> /home/station/.bazelrc") => Some(argv[2].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(added.len(), 1, "{added:?}");
        added[0].clone()
    }

    #[test]
    fn only_the_implementer_keeps_the_crate_hosts_and_bazels_way_to_them() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let rc = bazelrc(&fake);
        for line in [
            "'common --repo_env=HTTPS_PROXY=http://kiln-proxy:3128'",
            "'startup --host_jvm_args=-Dhttps.proxyHost=kiln-proxy'",
            "'startup --host_jvm_args=-Dhttps.proxyPort=3128'",
        ] {
            assert!(rc.contains(line), "{rc}");
        }
        assert!(!rc.contains("nofetch"), "`just repin` fetches: {rc}");
        // Nothing else the model runs is told of a way out.
        let env = fake.calls().into_iter().find_map(|c| if let Call::Exec { argv, env, .. } = c { (argv[0] == "timeout").then_some(env) } else { None });
        assert!(env.expect("the model ran").iter().all(|(k, v)| !k.to_ascii_lowercase().ends_with("_proxy") && !v.contains(":3128")));
        for (station, role) in [(Station::TestWriter, Role::Gate), (Station::ProductOwner, Role::App)] {
            let fake = Fake::answering(done(stream("{}", "[]", false, "ok")));
            run_provisioned(&fake, &store, station, role);
            let last = fake.calls().into_iter().filter_map(|c| if let Call::SetNetwork(_, n) = c { Some(n) } else { None }).next_back();
            assert_eq!(last, Some(Network::Provider), "{station:?}");
            assert_eq!(bazelrc(&fake), "printf '%s\\n' 'common --nofetch' >> /home/station/.bazelrc", "{station:?}");
        }
    }

    #[test]
    fn only_the_product_owner_is_given_the_fetchs_lock() {
        let copy = "cp --remove-destination /work/fetch/MODULE.bazel.lock /work/repo/MODULE.bazel.lock";
        for (station, role) in [(Station::ProductOwner, Role::App), (Station::Implement, Role::Gate), (Station::TestWriter, Role::Gate)] {
            let (_dir, store) = new_store();
            let fake = implementer_fake();
            run_provisioned(&fake, &store, station, role);
            let copies: Vec<ExecUser> = fake
                .calls()
                .into_iter()
                .filter_map(|c| if let Call::Exec { user, argv, .. } = c { (argv.join(" ") == copy).then_some(user) } else { None })
                .collect();
            // The writers' commits come back from their clone, so it stays as the branch has it.
            let expected = if station == Station::ProductOwner { vec![ExecUser::Uid(cfg().restricted_uid)] } else { vec![] };
            assert_eq!(copies, expected, "{station:?}");
        }
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.exec_fails = Some(("cp".into(), 1));
        let run = run_provisioned(&fake, &store, Station::ProductOwner, Role::App);
        assert!(reason(&run).starts_with("REFUSED provisioning: cp exited 1"), "{}", reason(&run));
        assert!(!labels(&fake).contains(&"user claude".to_string()));
    }

    #[test]
    fn a_station_whose_branch_the_checker_refuses_never_starts() {
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.fetch_refused = Some("FAIL fetch: third_party/crates.lock: not what Kiln wrote; run just repin");
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED provisioning: FAIL fetch: third_party/crates.lock: not what Kiln wrote; run just repin");
        assert!(reason(&run).starts_with(FETCH_REFUSED), "the implement loop knows it by this");
        let list = labels(&fake);
        assert!(!list.iter().any(|l| l == "user bazel" || l == "user claude"), "{list:#?}");
    }

    #[test]
    fn the_provider_is_the_only_site_reachable_after_fetching() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let networks: Vec<Network> = fake.calls().into_iter().filter_map(|c| if let Call::SetNetwork(_, n) = c { Some(n) } else { None }).collect();
        // Registries while fetching, then the provider and the crate hosts: never `none` (the provider would be cut) and never a
        // way back.
        assert_eq!(networks, [Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect()), Network::ProviderAndCrates]);
        let list = labels(&fake);
        let (bazel, provider, claude) = (position(&list, "user bazel"), position(&list, "network provider and crates"), position(&list, "user claude"));
        assert!(bazel < provider && provider < claude, "{list:#?}");
        // The names the transition is asked about are the sandbox's own.
        let names: std::collections::HashSet<String> =
            fake.calls().into_iter().filter_map(|c| if let Call::SetNetwork(n, _) = c { Some(n) } else { None }).collect();
        assert_eq!(names.len(), 1);
        // Nothing is asked of the network after the model started.
        assert!(list[claude..].iter().all(|l| !l.starts_with("network")));
    }

    #[test]
    fn database_url_reaches_the_station_environment_but_no_secret_does() {
        let (_dir, store) = new_store();
        let provisioned = implementer_fake();
        run_provisioned(&provisioned, &store, Station::Implement, Role::Gate);
        let plain = Fake::answering(done(stream(r#"{"verdict":"approve","findings":[],"summary":"fine"}"#, "[]", false, "ok")));
        let issue = key();
        let reviewer = StationJob { station: Station::Reviewer, schema: Some(crate::implement::answers::REVIEWER_SCHEMA), ..base_job(&issue, NONE) };
        run_station(&plain, &store, &cfg(), &reviewer, &|| 1);
        let env_of = |fake: &Fake| {
            fake.calls()
                .into_iter()
                .find_map(|c| match c {
                    Call::Exec { argv, env, .. } if argv[0] == "timeout" => Some(env),
                    _ => None,
                })
                .expect("claude ran")
        };
        let (with, without) = (env_of(&provisioned), env_of(&plain));
        let get = |env: &[(String, String)], key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get(&with, "DATABASE_URL").as_deref(), Some(DATABASE_URL));
        assert_eq!(get(&with, "E2E_PORT").as_deref(), Some("20007"));
        // Exactly what the station got today, plus the database, the port and the browsers' fixed path.
        let extra: Vec<&str> = with.iter().map(|(k, _)| k.as_str()).filter(|k| !without.iter().any(|(w, _)| w == k)).collect();
        assert_eq!(extra, ["E2E_PORT", "DATABASE_URL", "PLAYWRIGHT_BROWSERS_PATH",]);
        assert!(without.iter().all(|e| with.contains(e)));
        assert_eq!(get(&with, "PLAYWRIGHT_BROWSERS_PATH").as_deref(), Some(BROWSERS));
        // The provider's key is nowhere the sandbox sees: no environment, argument or file. The database URL is not an argument.
        assert!(!format!("{:?}", provisioned.calls()).contains(API_KEY));
        for call in provisioned.calls() {
            if let Call::Exec { argv, env, .. } = call {
                // (The `-u NAME` arguments of the `env` wrapper name the variables that are removed, so only values are looked at.)
                let text = format!("{env:?}");
                assert!(!text.contains("sk-ant") && !text.contains("TOKEN"), "{text}");
                assert!(env.iter().all(|(k, v)| k != "ANTHROPIC_API_KEY" || v == "kiln-proxy"), "{text}");
                if argv[0] == "timeout" {
                    assert!(!argv.iter().any(|a| a.contains("postgres://")));
                }
            }
        }
    }

    const RED: &str = "fedcba9876543210fedcba9876543210fedcba98";

    #[test]
    fn every_code_flow_station_with_its_schema_is_accepted_and_its_valid_answer_succeeds() {
        let (_dir, store) = new_store();
        let answers = [
            (Station::Implement, Role::Gate, format!(r#"{{"head":"{HEAD}","commits":["{HEAD} Make it"],"checks":"ok","notes":""}}"#)),
            (Station::ProductOwner, Role::App, format!(r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"the app does not start"}}"#)),
            (Station::TestWriter, Role::Gate, format!(r#"{{"red":"{RED}","tests":["a_test"],"stubs":[],"notes":""}}"#)),
        ];
        for (station, role, answer) in answers {
            let fake = Fake::answering(done(stream(&answer, "[]", false, "ok")));
            let run = run_provisioned(&fake, &store, station, role);
            assert_eq!(run.outcome, Outcome::Succeeded, "{station:?}");
            assert!(run.result.is_some(), "{station:?}");
        }
    }

    #[test]
    fn the_role_goes_with_the_station_or_the_job_is_refused() {
        let (_dir, store) = new_store();
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_cfg(dir.path());
        let issue = key();
        let api_key = api_key_file(dir.path());
        let settings = Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            factory: Path::new("/srv/factory"),
            warm: &OneImage,
            api_key_file: &api_key,
            port: 20007,
            out_dir: None,
        };
        use crate::sandbox::runner::StationMode::{Default, Red};
        let ok = |station, mode, role: Option<Role>, with_settings: bool| -> Result<(), String> {
            let schema = match (station, mode) {
                (Station::Implement, _) => IMPLEMENT_SCHEMA,
                (Station::ProductOwner, _) => OWNER_SCHEMA,
                (Station::TestWriter, Red) => RED_TEST_WRITER_SCHEMA,
                (Station::TestWriter, Default) => crate::implement::answers::TEST_WRITER_SCHEMA,
                _ => crate::implement::answers::REVIEWER_SCHEMA,
            };
            let job = StationJob {
                station,
                mode,
                schema: Some(schema),
                workspace: Some(Path::new(WORKSPACE)),
                provision: role,
                provisioning: with_settings.then_some(settings),
                ..base_job(&issue, NONE)
            };
            let fake = implementer_fake();
            let run = run_station(&fake, &store, &cfg(), &job, &|| 100);
            match &run.outcome {
                Outcome::Failed { reason } if reason.starts_with("REFUSED provisioning: ") && fake.calls().is_empty() => Err(reason.clone()),
                _ => Ok(()),
            }
        };
        let (gate_role, app_role) = (Some(Role::Gate), Some(Role::App));
        // The right pairs are prepared.
        assert!(ok(Station::Implement, Default, gate_role, true).is_ok());
        assert!(ok(Station::TestWriter, Red, gate_role, true).is_ok());
        assert!(ok(Station::ProductOwner, Default, app_role, true).is_ok());
        assert!(ok(Station::Reviewer, Default, None, false).is_ok());
        assert!(ok(Station::TestWriter, Default, None, false).is_ok());
        for station in [Station::Feature, Station::FeatureReview, Station::Breakdown] {
            assert!(ok(station, Default, None, false).is_ok(), "{station:?}");
        }
        // Every other pairing is refused before any sandbox exists.
        let refused = [
            (Station::Implement, Default, None, true),
            (Station::Implement, Default, app_role, true),
            (Station::TestWriter, Red, None, true),
            (Station::TestWriter, Red, app_role, true),
            (Station::TestWriter, Default, gate_role, true),
            (Station::ProductOwner, Default, None, true),
            (Station::ProductOwner, Default, gate_role, true),
            (Station::Reviewer, Default, gate_role, true),
            (Station::Reviewer, Default, None, true),
            (Station::Triage, Default, app_role, true),
            (Station::Feature, Default, gate_role, true),
            (Station::FeatureReview, Default, app_role, true),
            (Station::Breakdown, Default, None, true),
        ];
        for (station, mode, role, with_settings) in refused {
            assert!(ok(station, mode, role, with_settings).is_err(), "{station:?} {mode:?} {role:?} {with_settings}");
        }
    }

    #[test]
    fn an_interrupt_during_provisioning_is_the_interrupted_outcome_not_a_refusal() {
        let (_dir, store) = new_store();
        for command in ["mv", "bash", "python3", "bazel", "chown", "chmod"] {
            let mut fake = implementer_fake();
            fake.exec_error = Some((command.into(), SandboxError::Interrupted));
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), crate::sandbox::runner::INTERRUPTED_REASON, "{command}");
            assert!(!labels(&fake).contains(&"user claude".to_string()), "{command}");
            assert_eq!(labels(&fake).last().map(String::as_str), Some("remove"));
        }
    }

    // ---- the credential scan

    fn scan_labels(list: &[String]) -> Vec<String> {
        list.iter()
            .filter(|l| {
                ["user pkill", "root pgrep"].contains(&l.as_str()) || (l.starts_with("root sh ") && *l != "root sh unknown") || l.contains("/opt/kiln/scan")
            })
            .cloned()
            .collect()
    }

    #[test]
    fn a_clean_bundle_and_answer_pass_the_scan_in_order() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_some());
        let list = labels(&fake);
        let claude = position(&list, "user claude");
        assert!(scan_labels(&list[..claude]).is_empty(), "{list:#?}");
        assert_eq!(
            scan_labels(&list[claude..]),
            [
                "user pkill",
                "root pgrep",
                "root sh object",
                "read /opt/kiln/scan/objects.txt",
                "root sh bundle",
                "root sh verify",
                "read /opt/kiln/scan/bundle-objects.txt",
                "root pgrep",
                "root sh publish"
            ],
            "{list:#?}"
        );
        // NO code of the station's user runs once the scan has started: every exec after the model's own is root's, but the image's
        // `pkill`, which must be the user's (root there may not signal another user's processes).
        for call in fake.calls().iter().skip(claude + 1) {
            if let Call::Exec { user, argv, .. } = call {
                assert!(*user == ExecUser::Root || argv[0] == "pkill", "{call:?}");
            }
        }
        // The host reads the bundle only after it was published.
        assert!(position(&list, "root sh publish") < position(&list, "get"), "{list:#?}");
        use crate::sandbox::runner_scan::{BUNDLE_SCRIPT, OBJECT_SCRIPT, PUBLISH_SCRIPT, VERIFY_SCRIPT};
        let scripts = [OBJECT_SCRIPT, BUNDLE_SCRIPT, VERIFY_SCRIPT, PUBLISH_SCRIPT];
        let shs: Vec<Vec<String>> = fake
            .calls()
            .into_iter()
            .filter_map(|c| if let Call::Exec { argv, .. } = c { (argv[0] == "sh" && scripts.contains(&argv[2].as_str())).then_some(argv) } else { None })
            .collect();
        let common = [BASE, CLONE, "/opt/kiln/scan"].map(String::from);
        assert_eq!(shs.len(), 4);
        for (argv, script) in shs.iter().zip(scripts) {
            assert_eq!(argv[..4], ["sh", "-c", script, "sh"].map(String::from));
        }
        assert_eq!(shs[0][4..], common);
        // The scanned commit is what the bundle and its verification are given.
        assert_eq!(shs[1][4..], [common.as_slice(), &[HEAD.to_string()]].concat());
        assert_eq!(shs[2][4..], shs[1][4..]);
        assert_eq!(shs[3][4..], ["/opt/kiln/scan", "/tmp/out.bundle"].map(String::from));
    }

    #[test]
    fn a_key_in_the_commits_or_the_finished_bundle_refuses_and_nothing_is_exported() {
        let (_dir, store) = new_store();
        let reversed: String = API_KEY.chars().rev().collect();
        for (path, leak) in [("/opt/kiln/scan/objects.txt", API_KEY), ("/opt/kiln/scan/bundle-objects.txt", &reversed)] {
            let mut fake = implementer_fake();
            fake.files = vec![(path.into(), [&[0u8, 159][..], leak.as_bytes(), &[0u8][..]].concat())];
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), "REFUSED credential scan: bundle", "{path}");
            assert!(run.result.is_none() && run.bundle.is_none(), "{path}");
            let list = labels(&fake);
            assert!(!list.contains(&"root sh publish".to_string()) && !list.contains(&"get".to_string()), "{list:#?}");
            assert_eq!(list.last().map(String::as_str), Some("remove"));
        }
    }

    #[test]
    fn a_key_in_the_answer_refuses_and_the_refusal_never_shows_it() {
        let (_dir, store) = new_store();
        let answer = format!(r#"{{"head":"{HEAD}","commits":["{HEAD} {API_KEY}"],"checks":"ok","notes":""}}"#);
        let fake = Fake::answering(done(stream(&answer, "[]", false, "ok")));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED credential scan: answer");
        assert!(run.result.is_none() && run.bundle.is_none());
        let list = labels(&fake);
        assert!(!list.iter().any(|l| l == "root sh object" || l == "get"), "{list:#?}");
        // Nowhere the run reports: the outcome, the result, the row, the sandbox's own name.
        assert!(!format!("{run:?}").contains(API_KEY));
        let row = store.attempts();
        assert!(!format!("{row:?}").contains(API_KEY) && format!("{row:?}").contains("credential scan"), "{row:?}");
    }

    #[test]
    fn a_key_file_that_cannot_be_read_refuses_before_any_sandbox_and_after_the_run() {
        let (_dir, store) = new_store();
        let dir = tempfile::tempdir().unwrap();
        let run_with = |fake: &Fake, file: &Path| run_provisioned_with(fake, &store, Station::Implement, Role::Gate, Path::new(WORKSPACE), file);
        let fake = implementer_fake();
        let run = run_with(&fake, &dir.path().join("missing"));
        let missing = format!("the API key cannot be looked for: secret file {} is missing", dir.path().join("missing").display());
        assert_eq!(reason(&run), missing);
        assert!(!run.wasted);
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Create(_) | Call::Exec { .. })), "{:#?}", labels(&fake));
        // Gone while the station ran: nothing leaves.
        let file = api_key_file(dir.path());
        // Readable by others: the message names the file and its mode, never the value.
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let run = run_with(&implementer_fake(), &file);
        let text = reason(&run);
        assert!(text.contains(file.to_str().unwrap()) && text.contains("0644") && !text.contains("REFUSED"), "{text}");
        assert!(!format!("{run:?}{:?}", store.attempts()).contains(API_KEY));
        let file = api_key_file(dir.path());
        let mut fake = implementer_fake();
        let gone = file.clone();
        fake.meanwhile = Box::new(move || std::fs::remove_file(&gone).unwrap());
        let run = run_with(&fake, &file);
        assert_eq!(reason(&run), format!("the API key cannot be looked for: secret file {} is missing", file.display()));
        assert!(!run.wasted);
        assert!(run.bundle.is_none() && run.result.is_none() && !labels(&fake).contains(&"get".to_string()));
        // Replaced while the station ran: the new key is looked for too.
        let second = "sk-ant-api03-ANOTHERVALUE0123456789abcdef";
        let file = api_key_file(dir.path());
        let mut fake = implementer_fake();
        fake.files = vec![("/opt/kiln/scan/objects.txt".into(), second.into())];
        let replaced = file.clone();
        fake.meanwhile = Box::new(move || std::fs::write(&replaced, second).unwrap());
        assert_eq!(reason(&run_with(&fake, &file)), "REFUSED credential scan: bundle");
    }

    #[test]
    fn a_scan_that_cannot_run_refuses_the_run() {
        let (_dir, store) = new_store();
        // The objects that cannot be written out or read (too many included), pkill or pgrep failing.
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Breaks, &str)> = vec![
            ("object 3", Box::new(|f| f.script_status = vec![("object", 3)]), "bundle"),
            ("the objects cannot be read", Box::new(|f| f.bundle = Err(SandboxError::Failed("too large".into()))), "bundle"),
            ("error", Box::new(|f| f.exec_error = Some(("pkill".into(), SandboxError::TimedOut))), "answer"),
        ];
        for (what, set, place) in cases {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), format!("REFUSED credential scan: {place}"), "{what}");
            assert!(run.bundle.is_none() && run.result.is_none(), "{what}");
            assert!(!labels(&fake).contains(&"get".to_string()), "{what}");
        }
        // An interrupt is the interrupted outcome, of a command or of the reading.
        let mut command = implementer_fake();
        command.exec_error = Some(("pkill".into(), SandboxError::Interrupted));
        let mut reading = implementer_fake();
        reading.bundle = Err(SandboxError::Interrupted);
        for fake in [command, reading] {
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), crate::sandbox::runner::INTERRUPTED_REASON);
        }
    }

    #[test]
    fn a_missing_tool_is_the_sandboxes_fault_and_one_that_fails_counts_against_the_station() {
        let (_dir, store) = new_store();
        let unrunnable = |tool: &'static str| move |f: &mut Fake| f.exec_error = Some((tool.into(), SandboxError::NotFound));
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, &str, Breaks)> = vec![
            // A process of the station can kill the station's own pkill, or leave no process free for any command.
            ("pkill is killed", "answer", Box::new(|f| f.pkill_status = 137)),
            ("pkill fails", "answer", Box::new(|f| f.pkill_status = 2)),
            ("pkill says it is not there", "answer", Box::new(|f| f.pkill_status = 127)),
            ("pkill cannot be run", "answer", Box::new(unrunnable("pkill"))),
            ("pgrep fails", "answer", Box::new(|f| f.pgrep_status = 2)),
            ("pgrep cannot be run", "answer", Box::new(unrunnable("pgrep"))),
            // At the look before the bundle is published.
            ("pgrep fails later", "bundle", Box::new(|f| *f.pgrep_script.borrow_mut() = vec![1, 126])),
        ];
        for (what, place, set) in cases {
            for (missing, looked) in [(vec![], 0), (vec![], 126), (vec!["pkill"], 0), (vec!["pkill", "pgrep"], 0), (vec!["pkill"], 137)] {
                let mut fake = implementer_fake();
                set(&mut fake);
                fake.tools_missing = missing.clone();
                fake.script_status = vec![("tools", looked)];
                let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
                // Only root's finished look, which nothing of the station's can touch, makes it the sandbox's fault.
                let fault = !missing.is_empty() && looked == 0;
                let expected = if fault {
                    format!("sandbox fault: the credential scan could not run: not in the sandbox: {}", missing.join(", "))
                } else {
                    format!("REFUSED credential scan: {place}")
                };
                assert_eq!(reason(&run), expected, "{what}");
                assert_eq!(run.wasted, !fault, "{what}, {missing:?}, {looked}");
                // Either way nothing is let out.
                assert!(run.bundle.is_none() && run.result.is_none() && run.files.is_empty(), "{what}");
                let list = labels(&fake);
                assert!(!list.contains(&"get".to_string()) && !list.contains(&"root sh publish".to_string()), "{what}: {list:#?}");
            }
        }
        // An interrupt of the look is an interrupt, not a finding.
        let mut fake = implementer_fake();
        fake.pkill_status = 137;
        fake.exec_error = Some(("sh".into(), SandboxError::Interrupted));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), crate::sandbox::runner::INTERRUPTED_REASON);
        assert!(!run.wasted && labels(&fake).contains(&"root sh tools".to_string()), "{:#?}", labels(&fake));
        // A key that was found is the model's doing, and counts.
        let mut fake = implementer_fake();
        fake.files = vec![("/opt/kiln/scan/objects.txt".into(), API_KEY.into())];
        assert!(run_provisioned(&fake, &store, Station::Implement, Role::Gate).wasted);
    }

    #[test]
    fn a_process_that_survives_every_kill_refuses_the_run_after_a_bounded_number_of_tries() {
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.pgrep_status = 0;
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED credential scan: answer");
        let list = labels(&fake);
        assert_eq!(list.iter().filter(|l| *l == "user pkill").count(), 20);
        assert!(!list.iter().any(|l| l == "root sh object" || l == "get"), "{list:#?}");
    }

    #[test]
    fn the_bundle_is_made_verified_and_published_by_root_and_only_a_good_one_is_read() {
        let (_dir, store) = new_store();
        // The scanned commit is the one the bundle and its check are given.
        let mut fake = implementer_fake();
        let scanned = "0123456789abcdef0123456789abcdef01234567".to_string();
        fake.scan_head = scanned.clone();
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_some());
        let bundle_args = fake
            .calls()
            .into_iter()
            .find_map(|c| {
                if let Call::Exec { argv, .. } = c {
                    (argv[0] == "sh" && crate::sandbox::runner_testkit::script_name(&argv[2]) == "bundle").then_some(argv)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(bundle_args.last(), Some(&scanned));
        // No git of the station's user at all: root made the bundle.
        assert!(!labels(&fake).iter().any(|l| l.starts_with("user git")), "{:#?}", labels(&fake));
        // Each failure of the export steps refuses, publishes nothing and reads nothing.
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Breaks)> = vec![
            ("bundle fails", Box::new(|f| f.script_status = vec![("bundle", 3)])),
            ("the bundle's head is not the scanned commit", Box::new(|f| f.script_status = vec![("verify", 5)])),
            ("verify fails", Box::new(|f| f.script_status = vec![("verify", 3)])),
            ("a process of the station's user is left", Box::new(|f| *f.pgrep_script.borrow_mut() = vec![1, 0])),
            ("publish fails", Box::new(|f| f.script_status = vec![("publish", 3)])),
        ];
        for (what, set) in cases {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), "REFUSED credential scan: bundle", "{what}");
            assert!(run.bundle.is_none() && run.result.is_none(), "{what}");
            let list = labels(&fake);
            assert!(!list.contains(&"get".to_string()), "{what}");
            if what == "a process of the station's user is left" {
                assert!(!list.contains(&"root sh publish".to_string()), "{what}: nothing is published");
            }
        }
        // No commits: no bundle, no verification, no publication, and the run is still the station's answer.
        let mut fake = implementer_fake();
        fake.script_status = vec![("bundle", 4)];
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_none());
        let list = labels(&fake);
        assert!(!list.contains(&"root sh verify".to_string()) && !list.contains(&"root sh publish".to_string()) && !list.contains(&"get".to_string()));
        // A scan that prints no commit (or something else) is no scan: no export.
        for printed in ["", "not-a-sha", "ABCDEF0123456789abcdef0123456789abcdef01", "0123456789abcdef"] {
            let mut fake = implementer_fake();
            fake.scan_head = printed.into();
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), "REFUSED credential scan: bundle", "{printed:?}");
            assert!(!labels(&fake).iter().any(|l| l.starts_with("root sh bundle") || l == "get"));
        }
    }

    #[test]
    fn a_station_that_exports_nothing_scans_only_its_answer_and_a_question_has_no_bundle_scan() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(&format!(r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"r"}}"#), "[]", false, "ok")));
        run_provisioned(&fake, &store, Station::ProductOwner, Role::App);
        let scans = scan_labels(&labels(&fake));
        assert_eq!(scans, ["user pkill", "root pgrep"]);
    }

    #[test]
    fn a_station_that_is_not_provisioned_makes_no_scan_calls() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(r#"{"verdict":"approve","findings":[],"summary":"fine"}"#, "[]", false, "ok")));
        let issue = key();
        let job = StationJob {
            station: Station::Reviewer,
            schema: Some(crate::implement::answers::REVIEWER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            ..base_job(&issue, NONE)
        };
        run_station(&fake, &store, &cfg(), &job, &|| 100);
        assert!(scan_labels(&labels(&fake)).is_empty(), "{:#?}", labels(&fake));
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Put { .. })));
    }

    // ---- the feed of a provisioned station

    /// `fake`, its agent printing `line` before it answers as scripted.
    fn after_line(mut fake: Fake, line: &str) -> Fake {
        fake.claude = fake.claude.map(|mut output| {
            output.stdout = format!("{line}\n{}", output.stdout);
            output
        });
        fake
    }

    /// `fake`, its agent reading a file before it answers as scripted.
    fn after_reading(fake: Fake) -> Fake {
        after_line(fake, &tool_line("Read", &serde_json::json!({ "file_path": "a.rs" })))
    }

    #[test]
    fn a_refused_scan_withholds_the_feed() {
        let answer = format!(r#"{{"head":"{HEAD}","commits":["{HEAD} {API_KEY}"],"checks":"ok","notes":""}}"#);
        let in_answer = Fake::answering(done(stream(&answer, "[]", false, "ok")));
        let mut in_bundle = implementer_fake();
        in_bundle.files = vec![("/opt/kiln/scan/objects.txt".into(), API_KEY.into())];
        for fake in [in_answer, in_bundle] {
            let (dir, store) = new_store();
            let run = run_provisioned(&after_reading(fake), &store, Station::Implement, Role::Gate);
            assert!(reason(&run).starts_with("REFUSED credential scan: "), "{}", reason(&run));
            assert_eq!(feed_of(&dir), (true, vec![]));
        }
    }

    #[test]
    fn a_scan_that_cannot_run_keeps_the_feed() {
        // `Refusal::Fault`: a tool is not in the sandbox.
        let mut fault = implementer_fake();
        fault.exec_error = Some(("pkill".into(), SandboxError::NotFound));
        fault.tools_missing = vec!["pkill"];
        let (dir, store) = new_store();
        let run = run_provisioned(&after_reading(fault), &store, Station::Implement, Role::Gate);
        assert!(reason(&run).starts_with("sandbox fault"), "{}", reason(&run));
        assert_eq!(feed_of(&dir), (false, vec!["a.rs".to_string()]));
        // `Refusal::Key`: the key file is gone once the station has run.
        let settings = tempfile::tempdir().unwrap();
        let file = api_key_file(settings.path());
        let mut gone = implementer_fake();
        let removed = file.clone();
        gone.meanwhile = Box::new(move || std::fs::remove_file(&removed).unwrap());
        let (dir, store) = new_store();
        let run = run_provisioned_with(&after_reading(gone), &store, Station::Implement, Role::Gate, Path::new(WORKSPACE), &file);
        assert!(reason(&run).starts_with("the API key cannot be looked for"), "{}", reason(&run));
        assert_eq!(feed_of(&dir), (false, vec!["a.rs".to_string()]));
    }

    #[test]
    fn the_provider_keys_forms_are_masked_in_the_feed() {
        let reversed: String = API_KEY.chars().rev().collect();
        let line = tool_line("Bash", &serde_json::json!({ "command": format!("echo {reversed}") }));
        let fake = after_line(implementer_fake(), &line);
        let (dir, store) = new_store();
        assert_eq!(run_provisioned(&fake, &store, Station::Implement, Role::Gate).outcome, Outcome::Succeeded);
        let (_, texts) = feed_of(&dir);
        assert!(texts.len() == 1 && !texts[0].contains(&reversed[..16]), "{texts:?}");
    }
}

#[cfg(test)]
#[test]
fn attempt_details_keep_the_failure_without_command_arguments_or_output() {
    let (_, detail) = refuse("create", "the warm image was not built: `npm ci --prefix private` exited 1", &[]);
    assert_eq!(detail, "provisioning failed at create · warm image build · npm ci exited 1");
    assert_eq!(refuse("script", "bash exited 66: private", &[]).1, "provisioning failed at script · bash exited 66");
    assert_eq!(refuse("create", "private", &[]).1, "provisioning failed at create");
}
