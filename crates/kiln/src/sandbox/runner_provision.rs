//! The provisioned model sandbox: the implementer's, the red test-writer's and the product owner's. They run the project's own
//! tools (cargo, node, just) and need a database, so their sandbox is made the way a gate's is: created with the package
//! registries, provisioned (`provision.sh <role>`), the locked dependencies fetched by the restricted user, and then the registries
//! taken away again so that the provider is the only site left (RULING 12 of the task 12 report: `set_network(Provider)` from a
//! sandbox created with registries). Only then does the model run.
//!
//! The model's credential is copied into the restricted user's home AFTER that point (`setup_commands`' credential steps), so the
//! restricted user's fetch never has a copy in its home. The source files (`/home/agent/...`) belong to the sandbox image and exist
//! from `sbx create` on: provisioning, which is trusted root code, could read them, and the fetch user's access to them is not
//! checked here (a live check before first use: see the task 12 report). Once the model runs, its own user and every tool it starts
//! can read its copy; `runner_scan` looks for the values in what leaves. A provisioning step that fails is a `REFUSED provisioning: <why>` failure, never a station answer.

use std::path::Path;
use std::time::Duration;

use crate::config::{GateSandboxConfig, RunnerConfig};
use crate::gates::sandbox::{
    BROWSERS, CLONE, MAIN_MOUNT, PROVISION_PATH, PROVISION_TIMEOUT, SETUP_TIMEOUT, TILES_MOUNT,
    argv, database_url, fetch_dependencies, must, place_workspace,
};
use crate::gates::sandbox::{CARGO_HOME, RUSTUP_HOME, Stop};
use crate::sandbox::runner::{HOME, StationJob, clip, describe, interrupted_run, setup_commands};
use crate::sandbox::runner_scan::{Refusal, build_list};
use crate::sandbox::{ExecUser, Network, Sandbox, SandboxError, SandboxSpec, interrupted};

/// The role `provision.sh` is given: which throwaway database role and which tools the sandbox gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The implementer and the red test-writer: the gate's tools (including `cargo-mutants`).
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

/// What provisioning reads that the station's job does not carry: the sandbox settings, the main checkout (mounted read-only)
/// and the port the app listens on.
#[derive(Debug, Clone, Copy)]
pub struct Provisioning<'a> {
    pub gate: &'a GateSandboxConfig,
    pub main: &'a Path,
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
}

/// A refused provisioning: the reason the caller shows (redacted, clipped) and the fixed detail for the attempt row.
fn refuse(step: &str, why: &str, secrets: &[String]) -> (String, String) {
    (
        format!("REFUSED provisioning: {}", clip(why, secrets)),
        format!("provisioning failed at {step}"),
    )
}

/// A command that had to succeed did not: Kiln's own interrupt is the interrupted outcome, anything else a refusal.
fn stopped_or_refused(step: &str, why: Stop, secrets: &[String]) -> (String, String) {
    match why {
        Stop::Interrupted => interrupted_run(),
        Stop::Failed(why) => refuse(step, &why, secrets),
    }
}

/// Which of the user-setup steps of a station run before the fetch: the user and its git settings. The others (the model's
/// credential files and the permissions on them) run only after the registries are gone.
fn before_the_fetch(step: &[String]) -> bool {
    matches!(step[0].as_str(), "useradd" | "git")
}

/// Makes the model's sandbox and brings it to the state the station runs in. See the module's text for the order. `Ok` is the
/// clone's place and the environment to add to the station's; `Err` is a failed run (the caller destroys the sandbox).
pub(crate) fn provision_model_sandbox(
    sandbox: &dyn Sandbox,
    cfg: &RunnerConfig,
    job: &StationJob,
    name: &str,
) -> Result<Provisioned, (String, String)> {
    let (Some(role), Some(provisioning), Some(workspace)) =
        (job.provision, job.provisioning, job.workspace)
    else {
        return Err(refuse(
            "the request",
            "the job lacks the settings or the workspace of a provisioned station",
            job.secrets,
        ));
    };
    let secrets = job.secrets;
    // Everything read from the host is read before the sandbox exists.
    let script = std::fs::read(&provisioning.gate.provision_script).map_err(|e| {
        refuse(
            "the script",
            &format!("the provision script cannot be read: {e}"),
            secrets,
        )
    })?;
    let spec = SandboxSpec {
        name: name.to_string(),
        source_repo: workspace.to_path_buf(),
        cpus: cfg.cpus,
        memory: cfg.memory.clone(),
        network: Network::Registries(provisioning.gate.registries.clone()),
        read_only_mounts: vec![
            (provisioning.main.to_path_buf(), MAIN_MOUNT.to_string()),
            (provisioning.gate.tiles_dir.clone(), TILES_MOUNT.to_string()),
        ],
        template: provisioning.gate.template.clone(),
    };
    let stopped = |e: &SandboxError| (*e == SandboxError::Interrupted).then(interrupted_run);
    if let Err(e) = sandbox.create(&spec) {
        return Err(stopped(&e).unwrap_or_else(|| {
            refuse(
                "create",
                &format!("the sandbox could not be created: {}", describe(&e)),
                secrets,
            )
        }));
    }
    // Only the registries, while the tools and the locked dependencies are fetched.
    if let Err(e) = sandbox.set_network(name, &spec.network) {
        return Err(stopped(&e).unwrap_or_else(|| {
            refuse(
                "the registries",
                &format!("the registries could not be allowed: {}", describe(&e)),
                secrets,
            )
        }));
    }
    let uid = cfg.restricted_uid;
    let owner = format!("{uid}:{uid}");
    let root = |step: &str, command: &[String], timeout: Duration| {
        if interrupted() {
            return Err(interrupted_run());
        }
        must(sandbox, name, ExecUser::Root, &[], None, command, timeout)
            .map_err(|why| stopped_or_refused(step, why, secrets))
    };
    // The clone lands at the workspace's own path; provision.sh knows it at CLONE.
    let (early, late): (Vec<_>, Vec<_>) = setup_commands(uid, CLONE)
        .into_iter()
        .partition(|step| before_the_fetch(step));
    let place = [argv(&["mkdir", "-p", "/work"]), place_workspace(workspace)];
    for (index, step) in place.iter().chain(&early).enumerate() {
        root(&format!("setup step {index}"), step, SETUP_TIMEOUT)?;
    }
    root(
        "the gitconfig",
        &[
            "chown".to_string(),
            "-h".into(),
            owner.clone(),
            format!("{HOME}/.gitconfig"),
        ],
        SETUP_TIMEOUT,
    )?;
    if let Err(e) = sandbox.put_file(name, PROVISION_PATH, &script) {
        return Err(stopped(&e).unwrap_or_else(|| {
            refuse(
                "the script",
                &format!("the provision script could not be placed: {}", describe(&e)),
                secrets,
            )
        }));
    }
    let output = root(
        "provision.sh",
        &["bash".to_string(), PROVISION_PATH.into(), role.arg().into()],
        PROVISION_TIMEOUT,
    )?;
    let url = database_url(&output).ok_or_else(|| {
        refuse(
            "provision.sh",
            "provisioning gave no DATABASE_URL line",
            secrets,
        )
    })?;
    // The clone belongs to the restricted user from here (links are not followed).
    root(
        "the clone's owner",
        &[
            "chown".to_string(),
            "-R".into(),
            "-h".into(),
            owner,
            CLONE.to_string(),
        ],
        SETUP_TIMEOUT,
    )?;
    fetch_dependencies(sandbox, name, uid)
        .map_err(|why| stopped_or_refused("the fetch", why, secrets))?;
    if interrupted() {
        return Err(interrupted_run());
    }
    // From here the provider is the only site reachable. If that cannot be shown, the model never runs.
    if let Err(e) = sandbox.set_network(name, &Network::Provider) {
        return Err(stopped(&e).unwrap_or_else(|| {
            refuse(
                "the network",
                &format!(
                    "the network could not be limited to the provider: {}",
                    describe(&e)
                ),
                secrets,
            )
        }));
    }
    // The model's own sign-in is copied to its home, as for every station, but only now that the registries are gone.
    for (index, step) in late.iter().enumerate() {
        root(&format!("credential step {index}"), step, SETUP_TIMEOUT)?;
    }
    // The station's environment gets the database and the port, in-sandbox constants and nothing from the host.
    let env = vec![
        ("E2E_PORT".to_string(), provisioning.port.to_string()),
        ("DATABASE_URL".to_string(), url),
        ("PLAYWRIGHT_BROWSERS_PATH".to_string(), BROWSERS.to_string()),
        ("CARGO_HOME".to_string(), CARGO_HOME.to_string()),
        ("RUSTUP_HOME".to_string(), RUSTUP_HOME.to_string()),
    ];
    // The scratch folder of a station that returns pictures: new, owned by the model's user, before the model runs.
    if let Some(dir) = provisioning.out_dir {
        crate::sandbox::runner_owner::make_dir(sandbox, name, uid, dir).map_err(|r| match r {
            crate::sandbox::runner_owner::Refused::Interrupted => interrupted_run(),
            crate::sandbox::runner_owner::Refused::At(place) => {
                refuse("the scratch folder", place, secrets)
            }
        })?;
    }
    // The list of the credential's values the scan looks for, made now: from here the model's own user can change the files.
    build_list(sandbox, name, crate::sandbox::runner_scan::LIST_PATH).map_err(|r| match r {
        Refusal::Interrupted => interrupted_run(),
        Refusal::At(place) => (
            format!("REFUSED credential scan: {place}"),
            format!("credential scan failed at {place}"),
        ),
    })?;
    Ok(Provisioned {
        clone: CLONE.to_string(),
        env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::runner::{StationRun, run_station};
    use crate::sandbox::runner_testkit::{
        Call, Fake, NONE, WORKSPACE, cfg, done, job as base_job, key, new_store, reason, stream,
    };
    use crate::store::Store;
    use kiln_core::accept_verdict::OWNER_SCHEMA;
    use kiln_core::code_answers::{IMPLEMENT_SCHEMA, RED_TEST_WRITER_SCHEMA};
    use kiln_core::provider::{Outcome, Station};
    use std::cell::RefCell;

    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const URL: &str = "postgres://kiln_gate@localhost/cityloom?host=/run/kiln-pg";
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
            template: None,
        }
    }

    fn implement_done() -> String {
        stream(
            &format!(
                r#"{{"head":"{HEAD}","commits":["{HEAD} Make it"],"checks":"ok","notes":""}}"#
            ),
            "[]",
            false,
            "ok",
        )
    }

    /// Runs a provisioned station (`station`, answering with its schema) against `fake`.
    fn run_provisioned(fake: &Fake, store: &Store, station: Station, role: Role) -> StationRun {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_cfg(dir.path());
        let issue = key();
        let provisioning = Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            port: 20007,
            out_dir: None,
        };
        let schema = match station {
            Station::Implement => IMPLEMENT_SCHEMA,
            Station::ProductOwner => OWNER_SCHEMA,
            _ => RED_TEST_WRITER_SCHEMA,
        };
        let mode = if station == Station::TestWriter {
            crate::sandbox::runner::StationMode::Red
        } else {
            crate::sandbox::runner::StationMode::Default
        };
        let job = StationJob {
            station,
            schema: Some(schema),
            mode,
            workspace: Some(Path::new(WORKSPACE)),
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
            Call::SetNetwork(_, Network::None) => "network none".into(),
            Call::Exec { user, argv, .. } => {
                let who = match user {
                    ExecUser::Root => "root",
                    ExecUser::Uid(_) => "user",
                };
                match argv[0].as_str() {
                    "bash" => format!("{who} provision {}", argv[2]),
                    "git" | "cp" => format!("{who} {} {}", argv[0], argv[1]),
                    "timeout" => format!("{who} claude"),
                    "sh" => format!(
                        "{who} sh {}",
                        crate::sandbox::runner_testkit::script_name(&argv[2])
                    ),
                    other => format!("{who} {other}"),
                }
            }
            Call::Put { dest, .. } => format!("put {dest}"),
            Call::Remove(_) => "remove".into(),
            Call::List(_) => "list".into(),
            Call::Get { .. } => "get".into(),
        }
    }

    fn labels(fake: &Fake) -> Vec<String> {
        fake.calls().iter().map(label).collect()
    }

    fn position(list: &[String], what: &str) -> usize {
        list.iter()
            .position(|l| l == what)
            .unwrap_or_else(|| panic!("{what} is not in {list:#?}"))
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
            "root useradd".into(),
            format!("put {PROVISION_PATH}"),
            "root provision gate".into(),
            "root chown".into(),
            "root find".into(),
            "user cargo".into(),
            "user npm".into(),
            "network provider".into(),
            "root cp /home/agent/.claude/.credentials.json".into(),
            "user claude".into(),
        ];
        // An ordered subsequence: each step is found after the one before it.
        let mut from = 0;
        for step in &order {
            let found = list[from..]
                .iter()
                .position(|l| l == step)
                .unwrap_or_else(|| panic!("{step} is not in order in {list:#?}"));
            from += found + 1;
        }
        // The sandbox: registries and the two read-only mounts, cloned from the issue's workspace.
        let Some(Call::Create(spec)) = fake
            .calls()
            .into_iter()
            .find(|c| matches!(c, Call::Create(_)))
        else {
            panic!("no create")
        };
        assert_eq!(
            spec.network,
            Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect())
        );
        assert_eq!(spec.source_repo, Path::new(WORKSPACE));
        assert_eq!(
            spec.read_only_mounts,
            [
                ("/srv/main".into(), MAIN_MOUNT.to_string()),
                ("/srv/tiles".into(), TILES_MOUNT.to_string())
            ]
        );
        // The provision script is the configured file's bytes, and the clone is where provision.sh expects it.
        let put = fake.calls().into_iter().find_map(|c| {
            if let Call::Put { dest, bytes, .. } = c {
                (dest == PROVISION_PATH).then_some(bytes)
            } else {
                None
            }
        });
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
    fn the_user_setup_is_the_stations_own_steps_split_around_the_fetch() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let roots: Vec<Vec<String>> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::Exec {
                    user: ExecUser::Root,
                    argv,
                    ..
                } = c
                {
                    Some(argv)
                } else {
                    None
                }
            })
            .collect();
        for step in setup_commands(cfg().restricted_uid, CLONE) {
            assert_eq!(roots.iter().filter(|r| **r == step).count(), 1, "{step:?}");
        }
        // The model's credential is copied only once the registries are gone: not while provisioning or the fetch runs.
        let list = labels(&fake);
        let provider = position(&list, "network provider");
        for (n, l) in list.iter().enumerate() {
            if l.starts_with("root cp") || l == "root chmod" {
                assert!(n > provider, "{l} before the provider-only network");
            }
        }
        // The fetch is the restricted user's and has no credential in its environment.
        for call in fake.calls() {
            if let Call::Exec {
                argv,
                env,
                user: ExecUser::Uid(_),
                ..
            } = call
                && matches!(argv[0].as_str(), "cargo" | "npm")
            {
                assert!(
                    env.iter()
                        .all(|(k, v)| k != "DATABASE_URL" && !v.contains("credentials")),
                    "{env:?}"
                );
            }
        }
    }

    #[test]
    fn a_failed_provision_never_starts_the_station() {
        let (_dir, store) = new_store();
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let failures: Vec<(&str, Breaks)> = vec![
            (
                "create",
                Box::new(|f| f.create = Err(SandboxError::Failed("no image".into()))),
            ),
            (
                "registries",
                Box::new(|f| {
                    f.network_fails = vec![Network::Registries(
                        REGISTRIES.iter().map(|h| h.to_string()).collect(),
                    )]
                }),
            ),
            ("mv", Box::new(|f| f.exec_fails = Some(("mv".into(), 1)))),
            (
                "useradd",
                Box::new(|f| f.exec_fails = Some(("useradd".into(), 9))),
            ),
            (
                "the script cannot be placed",
                Box::new(|f| f.put = Err(SandboxError::Failed("full".into()))),
            ),
            (
                "provision.sh",
                Box::new(|f| f.exec_fails = Some(("bash".into(), 3))),
            ),
            (
                "no database url",
                Box::new(|f| f.provision_stdout = "installed\n".into()),
            ),
            (
                "a database url with a quote",
                Box::new(|f| f.provision_stdout = "DATABASE_URL=postgres://u@h/d\"x\n".into()),
            ),
            (
                "chown",
                Box::new(|f| f.exec_fails = Some(("chown".into(), 1))),
            ),
            (
                "find",
                Box::new(|f| f.exec_fails = Some(("find".into(), 1))),
            ),
            (
                "cargo fetch",
                Box::new(|f| f.exec_fails = Some(("cargo".into(), 101))),
            ),
            (
                "npm ci",
                Box::new(|f| f.exec_fails = Some(("npm".into(), 1))),
            ),
            (
                "the provider-only network",
                Box::new(|f| f.network_fails = vec![Network::Provider]),
            ),
            (
                "the credential copy",
                Box::new(|f| f.exec_fails = Some(("cp".into(), 1))),
            ),
        ];
        for (what, set) in failures {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            let why = reason(&run);
            assert!(why.starts_with("REFUSED provisioning: "), "{what}: {why}");
            assert!(run.result.is_none() && run.bundle.is_none(), "{what}");
            let list = labels(&fake);
            assert!(
                !list.contains(&"user claude".to_string()),
                "{what}: the station ran"
            );
            assert_eq!(
                list.last().map(String::as_str),
                Some("remove"),
                "{what}: the sandbox is destroyed"
            );
            // A model that never ran cannot have been given the credential before the provider-only network.
            if what != "the credential copy" {
                let provider = list.iter().position(|l| l == "network provider");
                let copied = list.iter().position(|l| l.starts_with("root cp"));
                assert!(
                    copied.is_none_or(|c| provider.is_some_and(|p| c > p)),
                    "{what}"
                );
            }
        }
    }

    #[test]
    fn a_reviewer_sandbox_is_not_provisioned() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(
            r#"{"verdict":"approve","findings":[],"summary":"fine"}"#,
            "[]",
            false,
            "ok",
        )));
        let issue = key();
        let job = StationJob {
            station: Station::Reviewer,
            schema: Some(kiln_core::implement_answers::REVIEWER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            ..base_job(&issue, NONE)
        };
        assert!(job.provision.is_none() && job.provisioning.is_none());
        run_station(&fake, &store, &cfg(), &job, &|| 100);
        let list = labels(&fake);
        assert!(
            !list.iter().any(|l| l.starts_with("network")
                || l.contains("provision")
                || l == "user cargo"
                || l == "root mv"),
            "{list:#?}"
        );
        let Some(Call::Create(spec)) = fake
            .calls()
            .into_iter()
            .find(|c| matches!(c, Call::Create(_)))
        else {
            panic!("no create")
        };
        // The argument vector of a station sandbox is what it always was.
        assert_eq!(spec.network, Network::Provider);
        assert!(spec.read_only_mounts.is_empty());
        let setup: Vec<Vec<String>> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::Exec {
                    user: ExecUser::Root,
                    argv,
                    ..
                } = c
                {
                    Some(argv)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(setup, setup_commands(cfg().restricted_uid, WORKSPACE));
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
            port: 20007,
            out_dir: None,
        });
        let station = StationJob {
            provision: Some(Role::Gate),
            station: Station::Implement,
            schema: Some(IMPLEMENT_SCHEMA),
            ..base_job(&issue, NONE)
        };
        let no_settings = StationJob {
            workspace: Some(Path::new(WORKSPACE)),
            ..station
        };
        let no_workspace = StationJob {
            provisioning: settings,
            workspace: None,
            ..base_job(&issue, NONE)
        };
        let no_workspace = StationJob {
            provision: Some(Role::Gate),
            station: Station::Implement,
            schema: Some(IMPLEMENT_SCHEMA),
            ..no_workspace
        };
        for (what, bad) in [("no settings", no_settings), ("no workspace", no_workspace)] {
            let fake = implementer_fake();
            let run = run_station(&fake, &store, &cfg(), &bad, &|| 100);
            assert!(reason(&run).starts_with("REFUSED provisioning: "), "{what}");
            assert!(fake.calls().is_empty(), "{what}");
        }
    }

    #[test]
    fn the_provider_is_the_only_site_reachable_after_fetching() {
        let (_dir, store) = new_store();
        let fake = implementer_fake();
        run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        let networks: Vec<Network> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::SetNetwork(_, n) = c {
                    Some(n)
                } else {
                    None
                }
            })
            .collect();
        // Registries while fetching, then the provider alone: never `none` (the provider would be cut) and never a way back.
        assert_eq!(
            networks,
            [
                Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect()),
                Network::Provider
            ]
        );
        let list = labels(&fake);
        let (cargo, npm, provider, claude) = (
            position(&list, "user cargo"),
            position(&list, "user npm"),
            position(&list, "network provider"),
            position(&list, "user claude"),
        );
        assert!(
            cargo < provider && npm < provider && provider < claude,
            "{list:#?}"
        );
        // The names the transition is asked about are the sandbox's own.
        let names: std::collections::HashSet<String> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::SetNetwork(n, _) = c {
                    Some(n)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(names.len(), 1);
        // Nothing is asked of the network after the model started.
        assert!(list[claude..].iter().all(|l| !l.starts_with("network")));
    }

    #[test]
    fn database_url_reaches_the_station_environment_but_no_secret_does() {
        let (_dir, store) = new_store();
        let provisioned = implementer_fake();
        run_provisioned(&provisioned, &store, Station::Implement, Role::Gate);
        let plain = Fake::answering(done(stream(
            r#"{"verdict":"approve","findings":[],"summary":"fine"}"#,
            "[]",
            false,
            "ok",
        )));
        let issue = key();
        let reviewer = StationJob {
            station: Station::Reviewer,
            schema: Some(kiln_core::implement_answers::REVIEWER_SCHEMA),
            ..base_job(&issue, NONE)
        };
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
        let get = |env: &[(String, String)], key: &str| {
            env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        };
        assert_eq!(get(&with, "DATABASE_URL").as_deref(), Some(URL));
        assert_eq!(get(&with, "E2E_PORT").as_deref(), Some("20007"));
        // Exactly what the station got today, plus the database, the port and the browsers' fixed path.
        let extra: Vec<&str> = with
            .iter()
            .map(|(k, _)| k.as_str())
            .filter(|k| !without.iter().any(|(w, _)| w == k))
            .collect();
        assert_eq!(
            extra,
            [
                "E2E_PORT",
                "DATABASE_URL",
                "PLAYWRIGHT_BROWSERS_PATH",
                "CARGO_HOME",
                "RUSTUP_HOME"
            ]
        );
        assert!(without.iter().all(|e| with.contains(e)));
        assert_eq!(
            get(&with, "PLAYWRIGHT_BROWSERS_PATH").as_deref(),
            Some(BROWSERS)
        );
        // No credential, token or sign-in file in any environment or argument vector of the run, and the database URL is not an argument.
        for call in provisioned.calls() {
            if let Call::Exec { argv, env, .. } = call {
                // (The `-u NAME` arguments of the `env` wrapper name the variables that are removed, so only values are looked at.)
                let text = format!("{env:?}");
                assert!(
                    !text.contains("sk-ant")
                        && !text.contains("TOKEN")
                        && !text.contains("API_KEY")
                        && !text.contains("credentials"),
                    "{text}"
                );
                assert!(!argv.iter().any(|a| a.contains("sk-ant")), "{argv:?}");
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
            (
                Station::Implement,
                Role::Gate,
                format!(
                    r#"{{"head":"{HEAD}","commits":["{HEAD} Make it"],"checks":"ok","notes":""}}"#
                ),
            ),
            (
                Station::ProductOwner,
                Role::App,
                format!(
                    r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"the app does not start"}}"#
                ),
            ),
            (
                Station::TestWriter,
                Role::Gate,
                format!(r#"{{"red":"{RED}","tests":["a_test"],"stubs":[],"notes":""}}"#),
            ),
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
        let settings = Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            port: 20007,
            out_dir: None,
        };
        use crate::sandbox::runner::StationMode::{Default, Red};
        let ok = |station, mode, role: Option<Role>, with_settings: bool| -> Result<(), String> {
            let schema = match (station, mode) {
                (Station::Implement, _) => IMPLEMENT_SCHEMA,
                (Station::ProductOwner, _) => OWNER_SCHEMA,
                (Station::TestWriter, Red) => RED_TEST_WRITER_SCHEMA,
                (Station::TestWriter, Default) => kiln_core::implement_answers::TEST_WRITER_SCHEMA,
                _ => kiln_core::implement_answers::REVIEWER_SCHEMA,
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
                Outcome::Failed { reason }
                    if reason.starts_with("REFUSED provisioning: ") && fake.calls().is_empty() =>
                {
                    Err(reason.clone())
                }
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
        ];
        for (station, mode, role, with_settings) in refused {
            assert!(
                ok(station, mode, role, with_settings).is_err(),
                "{station:?} {mode:?} {role:?} {with_settings}"
            );
        }
    }

    #[test]
    fn an_interrupt_during_provisioning_is_the_interrupted_outcome_not_a_refusal() {
        let (_dir, store) = new_store();
        for command in ["mv", "bash", "cargo", "npm", "chown", "cp"] {
            let mut fake = implementer_fake();
            fake.exec_error = Some((command.into(), SandboxError::Interrupted));
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(
                reason(&run),
                crate::sandbox::runner::INTERRUPTED_REASON,
                "{command}"
            );
            assert!(
                !labels(&fake).contains(&"user claude".to_string()),
                "{command}"
            );
            assert_eq!(labels(&fake).last().map(String::as_str), Some("remove"));
        }
    }

    // ---- the credential scan

    const TOKEN: &str = "sk-ant-oat01-LEAKEDVALUE0123456789abcdef";

    fn scan_labels(list: &[String]) -> Vec<String> {
        list.iter()
            .filter(|l| {
                ["root python3", "root pkill", "root pgrep", "root grep"].contains(&l.as_str())
                    || l.starts_with("root sh ")
                    || l.starts_with("put /opt/kiln/scan")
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
        // The list is made before the station runs, after the credential is in place; the scan after it ran and before the export.
        let (cred, make, claude) = (
            position(&list, "root cp /home/agent/.claude/.credentials.json"),
            position(&list, "root python3"),
            position(&list, "user claude"),
        );
        assert!(cred < make && make < claude, "{list:#?}");
        assert_eq!(
            scan_labels(&list[claude..]),
            [
                "root pkill",
                "root pgrep",
                "root python3",
                "put /opt/kiln/scan/answer.txt",
                "root grep",
                "root sh object",
                "root sh bundle",
                "root sh verify",
                "root pgrep",
                "root sh publish"
            ],
            "{list:#?}"
        );
        // NO code of the station's user runs once the scan has started: every exec after the model's own is root's.
        for call in fake.calls().iter().skip(claude + 1) {
            if let Call::Exec { user, .. } = call {
                assert_eq!(*user, ExecUser::Root, "{call:?}");
            }
        }
        // The host reads the bundle only after it was published.
        assert!(
            position(&list, "root sh publish") < position(&list, "get"),
            "{list:#?}"
        );
        // The answer file is the answer; the scan commands take no value from the sandbox's contents.
        let put = fake.calls().into_iter().find_map(|c| {
            if let Call::Put { dest, bytes, .. } = c {
                (dest == "/opt/kiln/scan/answer.txt").then_some(bytes)
            } else {
                None
            }
        });
        assert!(String::from_utf8(put.unwrap()).unwrap().contains(HEAD));
        let args = |first: &str| {
            fake.calls()
                .into_iter()
                .find_map(|c| {
                    if let Call::Exec { argv, .. } = c {
                        (argv[0] == first).then_some(argv)
                    } else {
                        None
                    }
                })
                .unwrap()
        };
        assert_eq!(
            args("python3")[..3],
            ["python3".to_string(), "-I".to_string(), "-c".to_string()]
        );
        assert_eq!(
            args("python3")[3],
            crate::sandbox::runner_scan::LIST_SNIPPET
        );
        assert_eq!(
            args("python3")[4..],
            [
                "/home/station/.claude/.credentials.json",
                "/home/station/.claude.json",
                "/opt/kiln/scan/secrets"
            ]
            .map(String::from)
        );
        let shs: Vec<Vec<String>> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::Exec { argv, .. } = c {
                    (argv[0] == "sh").then_some(argv)
                } else {
                    None
                }
            })
            .collect();
        use crate::sandbox::runner_scan::{
            BUNDLE_SCRIPT, OBJECT_SCRIPT, PUBLISH_SCRIPT, VERIFY_SCRIPT,
        };
        let common = [
            BASE,
            CLONE,
            "/opt/kiln/scan/secrets",
            "/opt/kiln/scan",
            "/opt/kiln/scan/secrets-after",
        ]
        .map(String::from);
        assert_eq!(shs.len(), 4);
        for (argv, script) in
            shs.iter()
                .zip([OBJECT_SCRIPT, BUNDLE_SCRIPT, VERIFY_SCRIPT, PUBLISH_SCRIPT])
        {
            assert_eq!(argv[..4], ["sh", "-c", script, "sh"].map(String::from));
        }
        assert_eq!(shs[0][4..], common);
        // The scanned commit is what the bundle and its verification are given.
        assert_eq!(
            shs[1][4..],
            [common.as_slice(), &[HEAD.to_string()]].concat()
        );
        assert_eq!(shs[2][4..], shs[1][4..]);
        assert_eq!(
            shs[3][4..],
            ["/opt/kiln/scan", "/tmp/out.bundle"].map(String::from)
        );
        assert_eq!(
            args("grep"),
            [
                "grep",
                "-aFq",
                "-f",
                "/opt/kiln/scan/secrets",
                "-f",
                "/opt/kiln/scan/secrets-after",
                "/opt/kiln/scan/answer.txt"
            ]
        );
        // The list is made again after the model's processes are gone, to a second file (the first stays: the files may have been changed).
        let pythons: Vec<Vec<String>> = fake
            .calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::Exec { argv, .. } = c {
                    (argv[0] == "python3").then_some(argv)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(pythons.len(), 2);
        assert_eq!(
            pythons[1].last().map(String::as_str),
            Some("/opt/kiln/scan/secrets-after")
        );
    }

    fn leaking(station_answer: &str) -> Fake {
        Fake::answering(done(stream(station_answer, "[]", false, "ok")))
    }

    #[test]
    fn a_token_value_in_the_diff_refuses_and_nothing_is_exported() {
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.exec_fails = Some(("sh".into(), 0));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED credential scan: bundle");
        assert!(run.result.is_none() && run.bundle.is_none());
        let list = labels(&fake);
        assert!(
            !list.contains(&"user git --no-replace-objects".to_string())
                && !list.contains(&"get".to_string()),
            "{list:#?}"
        );
        assert_eq!(list.last().map(String::as_str), Some("remove"));
    }

    #[test]
    fn a_token_value_in_the_answer_refuses_and_the_refusal_never_shows_it() {
        let (_dir, store) = new_store();
        let mut fake = leaking(&format!(
            r#"{{"head":"{HEAD}","commits":["{HEAD} {TOKEN}"],"checks":"ok","notes":""}}"#
        ));
        fake.exec_fails = Some(("grep".into(), 0));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED credential scan: answer");
        assert!(run.result.is_none() && run.bundle.is_none());
        let list = labels(&fake);
        assert!(
            !list.contains(&"user git --no-replace-objects".to_string())
                && !list.contains(&"get".to_string()),
            "{list:#?}"
        );
        // Nowhere the run reports: the outcome, the result, the row, the sandbox's own name.
        assert!(!format!("{run:?}").contains(TOKEN));
        let row = store.attempts();
        assert!(
            !format!("{row:?}").contains(TOKEN) && format!("{row:?}").contains("credential scan"),
            "{row:?}"
        );
    }

    #[test]
    fn a_scan_that_cannot_run_refuses_the_run() {
        let (_dir, store) = new_store();
        // The list cannot be made: the station never runs.
        for status in [1, 3] {
            let mut fake = implementer_fake();
            fake.exec_fails = Some(("python3".into(), status));
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), "REFUSED credential scan: list");
            assert!(!labels(&fake).contains(&"user claude".to_string()));
        }
        // After the station: grep's own failure (2), the diff script's (2, 3), the answer that cannot be placed, pkill failing.
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Breaks, &str)> = vec![
            (
                "grep 2",
                Box::new(|f| f.exec_fails = Some(("grep".into(), 2))),
                "answer",
            ),
            (
                "grep killed",
                Box::new(|f| f.exec_fails = Some(("grep".into(), -1))),
                "answer",
            ),
            (
                "sh 2",
                Box::new(|f| f.exec_fails = Some(("sh".into(), 2))),
                "bundle",
            ),
            (
                "sh 3",
                Box::new(|f| f.exec_fails = Some(("sh".into(), 3))),
                "bundle",
            ),
            (
                "put",
                Box::new(|f| f.put_fails_at = Some("/opt/kiln/scan/answer.txt".into())),
                "answer",
            ),
            ("pkill", Box::new(|f| f.pkill_status = 2), "answer"),
            ("pgrep fails", Box::new(|f| f.pgrep_status = 2), "answer"),
            (
                "the list after the kill",
                Box::new(|f| f.exec_fails = Some(("python3".into(), 3))),
                "list",
            ),
            (
                "error",
                Box::new(|f| f.exec_error = Some(("grep".into(), SandboxError::TimedOut))),
                "answer",
            ),
        ];
        for (what, set, place) in cases {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(
                reason(&run),
                format!("REFUSED credential scan: {place}"),
                "{what}"
            );
            assert!(run.bundle.is_none() && run.result.is_none(), "{what}");
            assert!(!labels(&fake).contains(&"get".to_string()), "{what}");
        }
        // An interrupt is the interrupted outcome.
        let mut fake = implementer_fake();
        fake.exec_error = Some(("grep".into(), SandboxError::Interrupted));
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), crate::sandbox::runner::INTERRUPTED_REASON);
    }

    #[test]
    fn a_process_that_survives_every_kill_refuses_the_run_after_a_bounded_number_of_tries() {
        let (_dir, store) = new_store();
        let mut fake = implementer_fake();
        fake.pgrep_status = 0;
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(reason(&run), "REFUSED credential scan: answer");
        let list = labels(&fake);
        assert_eq!(list.iter().filter(|l| *l == "root pkill").count(), 20);
        assert!(
            !list
                .iter()
                .any(|l| l == "root grep" || l.starts_with("root sh") || l == "get"),
            "{list:#?}"
        );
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
                    (argv[0] == "sh"
                        && crate::sandbox::runner_testkit::script_name(&argv[2]) == "bundle")
                        .then_some(argv)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(bundle_args.last(), Some(&scanned));
        // No git of the station's user at all: root made the bundle.
        assert!(
            !labels(&fake).iter().any(|l| l.starts_with("user git")),
            "{:#?}",
            labels(&fake)
        );
        // Each failure of the export steps refuses, publishes nothing and reads nothing.
        type Breaks = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Breaks)> = vec![
            (
                "bundle fails",
                Box::new(|f| f.script_status = vec![("bundle", 3)]),
            ),
            (
                "the bundle's head is not the scanned commit",
                Box::new(|f| f.script_status = vec![("verify", 5)]),
            ),
            (
                "a value is in the bundle",
                Box::new(|f| f.script_status = vec![("verify", 6)]),
            ),
            (
                "verify fails",
                Box::new(|f| f.script_status = vec![("verify", 3)]),
            ),
            (
                "a process of the station's user is left",
                Box::new(|f| *f.pgrep_script.borrow_mut() = vec![1, 0]),
            ),
            (
                "pgrep fails",
                Box::new(|f| *f.pgrep_script.borrow_mut() = vec![1, 2]),
            ),
            (
                "publish fails",
                Box::new(|f| f.script_status = vec![("publish", 3)]),
            ),
        ];
        for (what, set) in cases {
            let mut fake = implementer_fake();
            set(&mut fake);
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(reason(&run), "REFUSED credential scan: bundle", "{what}");
            assert!(run.bundle.is_none() && run.result.is_none(), "{what}");
            let list = labels(&fake);
            assert!(!list.contains(&"get".to_string()), "{what}");
            if what == "a process of the station's user is left" || what == "pgrep fails" {
                assert!(
                    !list.contains(&"root sh publish".to_string()),
                    "{what}: nothing is published"
                );
            }
        }
        // No commits: no bundle, no verification, no publication, and the run is still the station's answer.
        let mut fake = implementer_fake();
        fake.script_status = vec![("bundle", 4)];
        let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_none());
        let list = labels(&fake);
        assert!(
            !list.contains(&"root sh verify".to_string())
                && !list.contains(&"root sh publish".to_string())
                && !list.contains(&"get".to_string())
        );
        // A scan that prints no commit (or something else) is no scan: no export.
        for printed in [
            "",
            "not-a-sha",
            "ABCDEF0123456789abcdef0123456789abcdef01",
            "0123456789abcdef",
        ] {
            let mut fake = implementer_fake();
            fake.scan_head = printed.into();
            let run = run_provisioned(&fake, &store, Station::Implement, Role::Gate);
            assert_eq!(
                reason(&run),
                "REFUSED credential scan: bundle",
                "{printed:?}"
            );
            assert!(
                !labels(&fake)
                    .iter()
                    .any(|l| l.starts_with("root sh bundle") || l == "get")
            );
        }
    }

    #[test]
    fn a_station_that_exports_nothing_scans_only_its_answer_and_a_question_has_no_bundle_scan() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(
            &format!(r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"r"}}"#),
            "[]",
            false,
            "ok",
        )));
        run_provisioned(&fake, &store, Station::ProductOwner, Role::App);
        let scans = scan_labels(&labels(&fake));
        assert_eq!(
            scans[scans.len() - 4..],
            [
                "root pgrep",
                "root python3",
                "put /opt/kiln/scan/answer.txt",
                "root grep"
            ]
        );
    }

    #[test]
    fn a_station_that_is_not_provisioned_makes_no_scan_calls() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(
            r#"{"verdict":"approve","findings":[],"summary":"fine"}"#,
            "[]",
            false,
            "ok",
        )));
        let issue = key();
        let job = StationJob {
            station: Station::Reviewer,
            schema: Some(kiln_core::implement_answers::REVIEWER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            ..base_job(&issue, NONE)
        };
        run_station(&fake, &store, &cfg(), &job, &|| 100);
        assert!(
            scan_labels(&labels(&fake)).is_empty(),
            "{:#?}",
            labels(&fake)
        );
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Put { .. })));
    }
}
