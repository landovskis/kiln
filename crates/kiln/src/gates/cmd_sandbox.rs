//! The code flow's gates in the gate sandbox: `red`, `green` and `tests` are not run by `gate.py` on the host but by the hidden
//! `kiln gate-sandbox run --job <file> --config <toml> --root <dir>`, which makes the sandbox, runs the trusted gate in it and prints its
//! verdict. The subcommand is started as a heavy background step (`bgstep`) exactly as a host gate is, by the same `Steps`
//! (start, poll, restart, collect), under the same limit on heavy steps, and its `.out` is read back by the same `verdict`.
//!
//! Nothing secret reaches it: the job file holds paths, revisions, a port and a timeout; the argument vector holds the paths of the job
//! file, the configuration and the checkout; the environment is `host_env`'s allow-list (no token), and the sandbox owns its database and
//! its credentials-free user. The docs gate stays a host gate: `RoutedGates` sends it, and the issue's database, to `HostGates`, and
//! every branch-code gate to `SandboxGates`.

use std::path::{Path, PathBuf};

use crate::config::{Config, GateSandboxConfig};
use crate::gates::cmd::{GateCmd, GateError, GateRun, SandboxLimits, SandboxRun};
use crate::gates::sandbox::lease_for;
use crate::implement::pass::{GateReq, GateState, Gates, GreenReq, TestsReq};
use crate::implement::real::{
    DOCS_STEP, HostGates, finished_state, release_finished, sweep_expired, write_private,
};
use crate::implement::workspace::{host_env, issue_number};
use crate::shared::bgstep::{self, Spawner, StepError, StepState};
use crate::shared::shell::Cmd;
use crate::store::Store;

/// The step names of the sandboxed gates' leases (the pass names them the same).
pub const RED_STEP: &str = "red";
pub const GREEN_STEP: &str = "green";
pub const TESTS_STEP: &str = "tests";

fn step_failed(e: StepError) -> GateState {
    match e {
        StepError::Busy => GateState::Busy,
        StepError::Unverified(why) => GateState::Unverified(why),
        other => GateState::Error(format!("{other:?}")),
    }
}

/// The start, poll, restart and collect of a gate as a heavy background step: one implementation for the host gates and the sandbox ones.
pub struct Steps<'a> {
    pub store: &'a Store,
    pub spawner: &'a dyn Spawner,
    pub heavy_limit: u32,
}

impl Steps<'_> {
    /// Starts (or, for a dead step, restarts) the lease's command; `Running` when it is on its way.
    pub fn launch(&self, req: &GateReq, run: &GateRun, restart: bool) -> GateState {
        // `run.cmd.cwd` is the issue's worktree: a restart looks for the dead step's children there.
        let started = if restart {
            bgstep::restart(
                self.spawner,
                self.store,
                req.issue,
                run.step,
                req.head,
                &run.cmd,
                &run.files,
                true,
                self.heavy_limit,
                req.now,
            )
        } else {
            bgstep::start(
                self.spawner,
                self.store,
                req.issue,
                run.step,
                req.head,
                &run.cmd,
                &run.files,
                true,
                self.heavy_limit,
                req.now,
            )
        };
        match started {
            Ok(()) => GateState::Running,
            Err(e) => step_failed(e),
        }
    }

    fn out_of(&self, exit_path: &str) -> String {
        std::fs::read_to_string(Path::new(exit_path).with_extension("out")).unwrap_or_default()
    }

    /// Polls the lease `step` and starts, restarts or reads it; `begin` starts the command.
    pub fn drive(&self, req: &GateReq, step: &str, begin: &dyn Fn(bool) -> GateState) -> GateState {
        let lease = match self.store.step(req.issue, step) {
            Ok(lease) => lease,
            Err(e) => return GateState::Error(e.to_string()),
        };
        match bgstep::poll(self.store, req.issue, step, req.now) {
            Err(e) => step_failed(e),
            Ok(StepState::Absent) => begin(false),
            Ok(StepState::Running) => GateState::Running,
            Ok(StepState::Dead) => begin(true),
            Ok(StepState::Finished { exit }) => match lease {
                // Another head's verdict says nothing about this one: collect it and run the gate again.
                Some(l) if l.head != req.head => match self.store.finish_step(req.issue, step) {
                    Ok(_) => begin(false),
                    Err(e) => GateState::Error(e.to_string()),
                },
                Some(l) => finished_state(
                    exit,
                    &self.out_of(l.verdict_path.as_deref().unwrap_or_default()),
                ),
                None => GateState::Error("the gate finished and its lease is gone".to_string()),
            },
        }
    }
}

/// How the subcommand is started: Kiln's own executable, the configuration file it loads and the main checkout.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub exe: PathBuf,
    pub config_file: PathBuf,
    pub root: PathBuf,
}

/// The red, green and tests gates, run by `kiln gate-sandbox run`.
pub struct SandboxGates<'a> {
    pub cfg: &'a Config,
    pub gate: &'a GateCmd,
    pub steps: Steps<'a>,
    limits: SandboxLimits,
    invocation: Invocation,
}

impl<'a> SandboxGates<'a> {
    /// There is no such thing as sandbox gates without `[implement.gate_sandbox]`: its settings are the argument.
    pub fn new(
        cfg: &'a Config,
        gate: &'a GateCmd,
        sandbox: &GateSandboxConfig,
        restricted_uid: u32,
        steps: Steps<'a>,
        invocation: Invocation,
    ) -> Self {
        SandboxGates {
            cfg,
            gate,
            steps,
            limits: SandboxLimits::new(sandbox, restricted_uid),
            invocation,
        }
    }
}

impl SandboxGates<'_> {
    fn base(&self) -> String {
        format!("origin/{}", self.cfg.github_base)
    }

    /// The command that runs one job: the job file beside the step's logs (private to the user), then Kiln's own executable on it.
    fn ready(&self, run: SandboxRun) -> Result<GateRun, String> {
        let text = serde_json::to_string_pretty(&run.job)
            .map_err(|e| format!("the job cannot be written: {e}"))?;
        let job_file = run.files.out.with_extension("job");
        write_private(&job_file, &text)?;
        let text_of = |p: &Path| {
            p.to_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{} is not text", p.display()))
        };
        let inv = &self.invocation;
        let args = [
            "gate-sandbox",
            "run",
            "--job",
            &text_of(&job_file)?,
            "--config",
            &text_of(&inv.config_file)?,
            "--root",
            &text_of(&inv.root)?,
        ];
        // The lease must outlast the whole job, or one still provisioning would read as dead and be started a second time.
        let mut cmd = Cmd::new(&text_of(&inv.exe)?, &args, lease_for(run.job.timeout));
        cmd.cwd = Some(run.job.workspace.clone());
        // The host gates' allow-list and nothing added: no token, no database, no port (the sandbox gives its own).
        cmd.env_only = Some(host_env(self.gate.parent_env.iter().cloned(), &[]));
        Ok(GateRun {
            step: run.step,
            cmd,
            files: run.files,
        })
    }

    fn begin(
        &self,
        req: &GateReq,
        step: &str,
        run: Result<SandboxRun, GateError>,
        restart: bool,
    ) -> GateState {
        let run = match run {
            Ok(run) => run,
            Err(e) => {
                return GateState::Error(format!("the {step} gate cannot be made ready: {e:?}"));
            }
        };
        match self.ready(run) {
            Ok(run) => {
                let state = self.steps.launch(req, &run, restart);
                // A job file belongs to a step that was started: one that was not (the heavy limit, a refusal) leaves none, so
                // asking again every pass does not pile files up.
                if state != GateState::Running {
                    let _ = std::fs::remove_file(run.files.out.with_extension("job"));
                }
                state
            }
            Err(e) => GateState::Error(format!("the {step} gate cannot be made ready: {e}")),
        }
    }

    fn begin_red(&self, req: &GateReq, restart: bool) -> GateState {
        self.begin(
            req,
            RED_STEP,
            self.gate.red(
                &self.limits,
                req.issue,
                req.dir,
                &req.base.map_or_else(|| self.base(), str::to_string),
                req.round,
                req.head,
                req.port,
            ),
            restart,
        )
    }

    fn begin_green(&self, req: &GreenReq, restart: bool) -> GateState {
        let g = req.gate;
        self.begin(
            g,
            GREEN_STEP,
            self.gate.green(
                &self.limits,
                g.issue,
                g.dir,
                &self.base(),
                g.round,
                g.head,
                req.red_sha,
                g.port,
            ),
            restart,
        )
    }

    /// The plan's faults go to a file under the issue's scratch folder (never the logs, never the worktree), which the runner reads on the host.
    fn begin_tests(&self, req: &TestsReq, restart: bool) -> GateState {
        let g = req.gate;
        let (faults_file, _) = match self.gate.tests_files(g.issue, g.dir, g.head) {
            Ok(files) => files,
            Err(e) => {
                return GateState::Error(format!(
                    "the tests gate's files cannot be made ready: {e:?}"
                ));
            }
        };
        if let Err(e) = write_private(&faults_file, req.faults) {
            return GateState::Error(format!(
                "the plan's faults cannot be written for the gate: {e}"
            ));
        }
        let run = self.gate.sandbox_tests(
            &self.limits,
            g.issue,
            g.dir,
            &self.base(),
            g.round,
            g.head,
            &faults_file,
            req.proved,
            g.port,
        );
        self.begin(g, TESTS_STEP, run, restart)
    }
}

impl Gates for SandboxGates<'_> {
    /// The sandbox makes its own database; `GateReq.database_url` is ignored.
    fn database_url(&self, _: &str, _: u16) -> Result<String, String> {
        Ok(String::new())
    }

    fn docs(&self, _: &GateReq) -> GateState {
        GateState::Error("the docs gate runs on the host, not in the gate sandbox".to_string())
    }

    fn red(&self, req: &GateReq) -> GateState {
        self.steps
            .drive(req, RED_STEP, &|restart| self.begin_red(req, restart))
    }

    fn green(&self, req: &GreenReq) -> GateState {
        self.steps.drive(req.gate, GREEN_STEP, &|restart| {
            self.begin_green(req, restart)
        })
    }

    fn tests(&self, req: &TestsReq) -> GateState {
        self.steps.drive(req.gate, TESTS_STEP, &|restart| {
            self.begin_tests(req, restart)
        })
    }

    fn full_report(&self, req: &GateReq) -> Result<String, String> {
        let (_, report) = self
            .gate
            .tests_files(req.issue, req.dir, req.head)
            .map_err(|e| format!("{e:?}"))?;
        std::fs::read_to_string(&report).map_err(|e| format!("{}: {e}", report.display()))
    }

    fn release(&self, issue: &str, step: &str) {
        release_finished(self.steps.store, issue, step);
    }

    fn sweep(&self, now: i64) -> Vec<String> {
        let worktrees = &self.cfg.worktrees;
        sweep_expired(
            self.steps.store,
            now,
            &|issue| issue_number(issue).map(|n| worktrees.join(format!("clm-{n}"))),
            &bgstep::stop,
        )
    }
}

/// The one `Gates` the real pass is given: the docs gate (and the issue's database, which only it and the capture use) on the host,
/// everything that runs branch code in the sandbox.
pub struct RoutedGates<'a> {
    pub host: &'a dyn Gates,
    pub sandbox: &'a dyn Gates,
}

impl Gates for RoutedGates<'_> {
    fn database_url(&self, issue: &str, port: u16) -> Result<String, String> {
        self.host.database_url(issue, port)
    }
    fn docs(&self, req: &GateReq) -> GateState {
        self.host.docs(req)
    }
    fn red(&self, req: &GateReq) -> GateState {
        self.sandbox.red(req)
    }
    fn green(&self, req: &GreenReq) -> GateState {
        self.sandbox.green(req)
    }
    fn tests(&self, req: &TestsReq) -> GateState {
        self.sandbox.tests(req)
    }
    fn full_report(&self, req: &GateReq) -> Result<String, String> {
        self.sandbox.full_report(req)
    }
    fn release(&self, issue: &str, step: &str) {
        if step == DOCS_STEP {
            self.host.release(issue, step)
        } else {
            self.sandbox.release(issue, step)
        }
    }
    fn sweep(&self, now: i64) -> Vec<String> {
        self.host.sweep(now)
    }
}

/// The gates of the real pass: `RoutedGates` over the host gates and the sandbox gates it owns.
pub struct RealGates<'a> {
    host: HostGates<'a>,
    sandbox: SandboxGates<'a>,
}

impl RealGates<'_> {
    fn routed(&self) -> RoutedGates<'_> {
        RoutedGates {
            host: &self.host,
            sandbox: &self.sandbox,
        }
    }
}

/// The one place the real pass's gates are assembled: the docs gate on the host, red, green and tests in the sandbox. A pass that
/// is given anything else is a pass whose gates are not these, and the tests on this function are what says so.
pub fn real_gates<'a>(
    cfg: &'a Config,
    gate: &'a GateCmd,
    steps: Steps<'a>,
    database: &'a dyn Fn(&str, u16) -> Result<String, String>,
    sandbox: &GateSandboxConfig,
    restricted_uid: u32,
    invocation: Invocation,
) -> RealGates<'a> {
    let host = HostGates {
        cfg,
        gate,
        store: steps.store,
        spawner: steps.spawner,
        heavy_limit: steps.heavy_limit,
        database,
    };
    RealGates {
        host,
        sandbox: SandboxGates::new(cfg, gate, sandbox, restricted_uid, steps, invocation),
    }
}

impl Gates for RealGates<'_> {
    fn database_url(&self, issue: &str, port: u16) -> Result<String, String> {
        self.routed().database_url(issue, port)
    }
    fn docs(&self, req: &GateReq) -> GateState {
        self.routed().docs(req)
    }
    fn red(&self, req: &GateReq) -> GateState {
        self.routed().red(req)
    }
    fn green(&self, req: &GreenReq) -> GateState {
        self.routed().green(req)
    }
    fn tests(&self, req: &TestsReq) -> GateState {
        self.routed().tests(req)
    }
    fn full_report(&self, req: &GateReq) -> Result<String, String> {
        self.routed().full_report(req)
    }
    fn release(&self, issue: &str, step: &str) {
        self.routed().release(issue, step)
    }
    fn sweep(&self, now: i64) -> Vec<String> {
        self.routed().sweep(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::sandbox::GateSandboxJob;
    use crate::store::Step;
    use std::cell::RefCell;
    use std::fs::File;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const RED: &str = "1111111111111111111111111111111111111111";
    const SECRETS: [&str; 4] = [
        "ghp_secret_token",
        "lin_api_secret",
        "sk-ant-secret",
        "/run/ssh-agent-sock",
    ];

    /// Records every command a gate starts (the wrapper `sh -c … kiln-step <exit file> <program> <args…>`).
    #[derive(Default)]
    struct Recorder {
        started: RefCell<Vec<Cmd>>,
        /// The pids the next spawns answer (a pid of 0 is no process); the test runner's parent, which lives, when none is queued.
        pids: RefCell<Vec<u32>>,
    }

    impl Spawner for Recorder {
        fn spawn(&self, wrapper: &Cmd, _out: File, _err: File) -> Result<u32, String> {
            self.started.borrow_mut().push(wrapper.clone());
            // A pid that lives (the test runner's parent), so the next poll finds the step running.
            let queued = {
                let mut pids = self.pids.borrow_mut();
                if pids.is_empty() {
                    None
                } else {
                    Some(pids.remove(0))
                }
            };
            Ok(queued.unwrap_or_else(std::os::unix::process::parent_id))
        }
    }

    impl Recorder {
        /// The program and arguments of each command started.
        fn argvs(&self) -> Vec<Vec<String>> {
            self.started
                .borrow()
                .iter()
                .map(|w| w.args[4..].to_vec())
                .collect()
        }
        fn count(&self) -> usize {
            self.started.borrow().len()
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        cfg: Config,
        gate: GateCmd,
        store: Store,
        wt: PathBuf,
        sandbox: GateSandboxConfig,
    }

    fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wts/clm-7");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(root.join("main")).unwrap();
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.worktrees = root.join("wts");
        let parent_env = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/x"),
            ("GH_TOKEN", SECRETS[0]),
            ("LINEAR_API_KEY", SECRETS[1]),
            ("ANTHROPIC_API_KEY", SECRETS[2]),
            ("SSH_AUTH_SOCK", SECRETS[3]),
        ];
        let gate = GateCmd {
            main: root.join("main"),
            worktrees: root.join("wts"),
            logs_dir: root.join("logs"),
            scratch_dir: root.join("scratch"),
            docs_timeout: Duration::from_secs(600),
            tests_timeout: Duration::from_secs(7200),
            parent_env: parent_env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let store = Store::open(&root.join("t.db")).unwrap();
        let sandbox = GateSandboxConfig {
            cpus: 2,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 45,
            app_timeout_min: 20,
            provision_script: "/opt/provision.sh".into(),
            tiles_dir: "/srv/tiles".into(),
            registries: vec!["index.crates.io".into()],
            template: None,
        };
        Rig {
            _tmp: tmp,
            root,
            cfg,
            gate,
            store,
            wt,
            sandbox,
        }
    }

    impl Rig {
        fn request<'a>(&'a self, head: &'a str, now: i64) -> GateReq<'a> {
            GateReq {
                issue: "CLM-7",
                dir: &self.wt,
                head,
                round: 1,
                port: 20007,
                database_url: "postgres://ignored",
                now,
                base: None,
            }
        }
        fn host<'a>(&'a self, spawner: &'a Recorder, limit: u32) -> HostGates<'a> {
            HostGates {
                cfg: &self.cfg,
                gate: &self.gate,
                store: &self.store,
                spawner,
                heavy_limit: limit,
                database: &|_, _| Ok("postgres://issue7".to_string()),
            }
        }
        fn sandbox_gates<'a>(&'a self, spawner: &'a Recorder, limit: u32) -> SandboxGates<'a> {
            let invocation = Invocation {
                exe: "/opt/kiln/bin/kiln".into(),
                config_file: "/etc/kiln.toml".into(),
                root: self.root.join("main"),
            };
            SandboxGates::new(
                &self.cfg,
                &self.gate,
                &self.sandbox,
                2001,
                Steps {
                    store: &self.store,
                    spawner,
                    heavy_limit: limit,
                },
                invocation,
            )
        }
        fn job_file_of(&self, argv: &[String]) -> (PathBuf, GateSandboxJob) {
            let at = argv.iter().position(|a| a == "--job").expect("--job") + 1;
            let path = PathBuf::from(&argv[at]);
            let job = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            (path, job)
        }
    }

    fn tests_req<'a>(gate: &'a GateReq<'a>) -> TestsReq<'a> {
        TestsReq {
            gate,
            faults: "## Faults\n```json\n{\"rust\":[]}\n```\n",
            proved: Some("abc123"),
        }
    }

    #[test]
    fn red_and_green_and_tests_start_the_sandbox_subcommand_not_gate_py() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        let req = rig.request(HEAD, 100);
        assert_eq!(gates.red(&req), GateState::Running);
        assert_eq!(
            gates.green(&GreenReq {
                gate: &req,
                red_sha: RED
            }),
            GateState::Running
        );
        assert_eq!(gates.tests(&tests_req(&req)), GateState::Running);
        let argvs = spawner.argvs();
        assert_eq!(argvs.len(), 3);
        for (argv, step) in argvs.iter().zip(["red", "green", "tests"]) {
            assert_eq!(
                argv[..4],
                ["/opt/kiln/bin/kiln", "gate-sandbox", "run", "--job"],
                "{argv:?}"
            );
            assert_eq!(
                argv[5..],
                [
                    "--config",
                    "/etc/kiln.toml",
                    "--root",
                    rig.root.join("main").to_str().unwrap()
                ]
                .map(String::from)[..],
                "{argv:?}"
            );
            assert!(argv.iter().all(|a| !a.contains("gate.py")), "{argv:?}");
            let (_, job) = rig.job_file_of(argv);
            assert_eq!((job.issue.as_str(), job.step.as_str()), ("CLM-7", step));
            assert_eq!(
                (job.workspace.as_path(), job.main.as_path()),
                (rig.wt.as_path(), rig.gate.main.as_path())
            );
            assert_eq!(
                (
                    job.head.as_str(),
                    job.base.as_str(),
                    job.port,
                    job.restricted_uid
                ),
                (HEAD, "origin/main", 20007, 2001)
            );
            assert!(job.command.is_none());
        }
        let jobs: Vec<GateSandboxJob> = argvs.iter().map(|a| rig.job_file_of(a).1).collect();
        // red and green: the logs' folder, the configured minutes, no outputs; green names the red commit.
        let logs = rig.gate.logs_dir.join("clm-7");
        assert_eq!(
            (
                jobs[0].timeout,
                jobs[0].red.clone(),
                jobs[0].out_dir.clone()
            ),
            (Duration::from_secs(30 * 60), None, logs.clone())
        );
        assert_eq!(
            (
                jobs[1].timeout,
                jobs[1].red.as_deref(),
                jobs[1].out_dir.clone()
            ),
            (Duration::from_secs(45 * 60), Some(RED), logs)
        );
        assert!(
            jobs[0].outputs.is_empty() && jobs[1].outputs.is_empty() && jobs[0].report.is_none()
        );
        // tests: the faults file and the proved head, and the full report as the one output, in the scratch folder.
        let scratch = rig.gate.scratch_dir.join("clm-7");
        let report = format!("full-report-{HEAD}.txt");
        assert_eq!(
            jobs[2].faults_file,
            Some(scratch.join(format!("faults-{HEAD}.md")))
        );
        assert_eq!(
            (
                jobs[2].proved.as_deref(),
                jobs[2].timeout,
                jobs[2].out_dir.clone()
            ),
            (Some("abc123"), Duration::from_secs(7200), scratch)
        );
        assert_eq!(
            (jobs[2].outputs.clone(), jobs[2].report.clone()),
            (vec![report.clone()], Some(report))
        );
        // Every lease outlasts the gate it holds: the provisioning and fetch come first.
        for (step, job) in ["red", "green", "tests"].into_iter().zip(&jobs) {
            let lease = rig.store.step("CLM-7", step).unwrap().unwrap();
            assert!(lease.heavy);
            assert_eq!(
                lease.expires_at - lease.started_at,
                i64::try_from(lease_for(job.timeout).as_secs()).unwrap(),
                "{step}"
            );
        }
    }

    #[test]
    fn a_red_gate_with_a_base_judges_from_it_and_one_without_from_the_branchs_base() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        let req = GateReq {
            base: Some(RED),
            ..rig.request(HEAD, 100)
        };
        assert_eq!(gates.red(&req), GateState::Running);
        let (_, job) = rig.job_file_of(&spawner.argvs()[0]);
        assert_eq!((job.step.as_str(), job.base.as_str()), ("red", RED));
    }

    #[test]
    fn docs_still_runs_gate_py_on_the_host() {
        let rig = rig();
        let spawner = Recorder::default();
        let (host, sandbox) = (rig.host(&spawner, 9), rig.sandbox_gates(&spawner, 9));
        let routed = RoutedGates {
            host: &host,
            sandbox: &sandbox,
        };
        assert_eq!(routed.docs(&rig.request(HEAD, 100)), GateState::Running);
        let argvs = spawner.argvs();
        assert_eq!(argvs.len(), 1);
        assert_eq!(argvs[0][0], "python3");
        assert!(
            argvs[0][1].ends_with(".claude/factory/gate.py") && argvs[0][2] == "docs",
            "{:?}",
            argvs[0]
        );
        // The docs gate and the issue's database are the host's.
        assert_eq!(
            routed.database_url("CLM-7", 20007),
            Ok("postgres://issue7".to_string())
        );
        // The sandbox gates have no database to give, and never run the docs gate.
        assert_eq!(sandbox.database_url("CLM-7", 20007), Ok(String::new()));
        assert!(matches!(
            sandbox.docs(&rig.request(HEAD, 100)),
            GateState::Error(_)
        ));
        assert_eq!(spawner.count(), 1);
    }

    #[test]
    fn a_running_gate_is_polled_not_restarted() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        assert_eq!(gates.red(&rig.request(HEAD, 100)), GateState::Running);
        assert_eq!(gates.red(&rig.request(HEAD, 101)), GateState::Running);
        assert_eq!(gates.red(&rig.request(HEAD, 102)), GateState::Running);
        assert_eq!(
            spawner.count(),
            1,
            "polled within its lease, never started a second time"
        );
    }

    #[test]
    fn a_dead_gate_is_restarted_once() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        // The first start leaves no process (pid 0); once its lease has run out it is dead and is started again, once.
        spawner.pids.borrow_mut().push(0);
        assert_eq!(gates.red(&rig.request(HEAD, 100)), GateState::Running);
        let later = 100 + 10_000_000;
        assert_eq!(gates.red(&rig.request(HEAD, later)), GateState::Running);
        assert_eq!(spawner.count(), 2);
        assert_eq!(
            spawner.started.borrow()[1].cwd,
            Some(rig.wt.clone()),
            "the restart runs in, and looks for the old step in, the worktree"
        );
        // The restarted job has a job file and a log of its own: the first run's are not reused.
        let (first, second) = (spawner.argvs()[0].clone(), spawner.argvs()[1].clone());
        let (a, b) = (rig.job_file_of(&first).0, rig.job_file_of(&second).0);
        assert_ne!(a, b);
        assert!(
            a.exists() && b.exists() && b.to_string_lossy().ends_with("-2.job"),
            "{a:?} {b:?}"
        );
        let lease = rig.store.step("CLM-7", "red").unwrap().unwrap();
        assert!(lease.verdict_path.unwrap().ends_with("-2.exit"));
        // The restarted step is within its new lease: not restarted again.
        assert_eq!(gates.red(&rig.request(HEAD, later + 1)), GateState::Running);
        assert_eq!(spawner.count(), 2);
        rig.store.finish_step("CLM-7", "red").unwrap();
        // A dead one whose process cannot be shown to be ours is left for a person, exactly as for a host gate.
        rig.store.finish_step("CLM-7", "red").unwrap();
        rig.store
            .begin_step(&Step {
                pid: std::process::id(),
                ..Step {
                    issue: "CLM-7".into(),
                    step: "red".into(),
                    head: HEAD.into(),
                    pid: 0,
                    started_at: 1,
                    expires_at: 50,
                    heavy: true,
                    verdict_path: None,
                }
            })
            .unwrap();
        assert!(matches!(
            gates.red(&rig.request(HEAD, 200)),
            GateState::Unverified(_)
        ));
        assert_eq!(spawner.count(), 2);
    }

    #[test]
    fn the_heavy_limit_is_shared_with_the_other_gates() {
        let rig = rig();
        let spawner = Recorder::default();
        let (host, sandbox) = (rig.host(&spawner, 1), rig.sandbox_gates(&spawner, 1));
        let routed = RoutedGates {
            host: &host,
            sandbox: &sandbox,
        };
        let req = rig.request(HEAD, 100);
        assert_eq!(routed.docs(&req), GateState::Running);
        assert_eq!(
            routed.red(&req),
            GateState::Busy,
            "the docs gate holds the one heavy slot"
        );
        let job_files = |dir: &Path| {
            std::fs::read_dir(dir)
                .map(|d| {
                    d.flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "job"))
                        .count()
                })
                .unwrap_or(0)
        };
        assert_eq!(
            job_files(&rig.gate.logs_dir.join("clm-7")),
            0,
            "a gate that was not started leaves no job file, however often it is asked"
        );
        assert_eq!(routed.red(&req), GateState::Busy);
        assert_eq!(job_files(&rig.gate.logs_dir.join("clm-7")), 0);
        assert_eq!(routed.tests(&tests_req(&req)), GateState::Busy);
        assert_eq!(spawner.count(), 1);
        // A finished docs gate frees its slot once collected; then red holds it against docs.
        let exit = PathBuf::from(
            rig.store
                .step("CLM-7", DOCS_STEP)
                .unwrap()
                .unwrap()
                .verdict_path
                .unwrap(),
        );
        std::fs::write(&exit, "0\n").unwrap();
        routed.release("CLM-7", DOCS_STEP);
        assert_eq!(routed.red(&req), GateState::Running);
        assert_eq!(routed.docs(&req), GateState::Busy);
        assert_eq!(spawner.count(), 2);
    }

    #[test]
    fn no_code_flow_gate_reaches_host_launch() {
        let rig = rig();
        let spawner = Recorder::default();
        let (host, sandbox) = (rig.host(&spawner, 9), rig.sandbox_gates(&spawner, 9));
        let routed = RoutedGates {
            host: &host,
            sandbox: &sandbox,
        };
        let req = rig.request(HEAD, 100);
        // The host gates themselves refuse red and green, and so is the host launch itself closed to them.
        assert!(matches!(host.red(&req), GateState::Error(_)));
        assert!(matches!(
            host.green(&GreenReq {
                gate: &req,
                red_sha: RED
            }),
            GateState::Error(_)
        ));
        assert_eq!(spawner.count(), 0);
        assert_eq!(routed.red(&req), GateState::Running);
        assert_eq!(
            routed.green(&GreenReq {
                gate: &req,
                red_sha: RED
            }),
            GateState::Running
        );
        assert_eq!(routed.tests(&tests_req(&req)), GateState::Running);
        assert_eq!(spawner.count(), 3);
        // The host gates alone cannot run any of the three either: nothing is started.
        assert!(matches!(host.tests(&tests_req(&req)), GateState::Error(_)));
        assert_eq!(spawner.count(), 3);
        for argv in spawner.argvs() {
            assert_ne!(argv[0], "python3", "{argv:?}");
            assert!(argv.iter().all(|a| !a.contains("gate.py")), "{argv:?}");
        }
    }

    #[test]
    fn the_real_pass_gates_route_docs_to_the_host_and_the_rest_to_the_sandbox_even_with_the_host_database_down()
     {
        let rig = rig();
        let spawner = Recorder::default();
        let invocation = Invocation {
            exe: "/opt/kiln/bin/kiln".into(),
            config_file: "/etc/kiln.toml".into(),
            root: rig.root.join("main"),
        };
        let down = |_: &str, _: u16| Err("docker is down".to_string());
        let steps = Steps {
            store: &rig.store,
            spawner: &spawner,
            heavy_limit: 9,
        };
        let gates = real_gates(
            &rig.cfg,
            &rig.gate,
            steps,
            &down,
            &rig.sandbox,
            2001,
            invocation,
        );
        let req = rig.request(HEAD, 100);
        // The code and tests gates start without the host's database; the docs gate and the capture are the ones that ask for it.
        assert_eq!(gates.red(&req), GateState::Running);
        assert_eq!(
            gates.green(&GreenReq {
                gate: &req,
                red_sha: RED
            }),
            GateState::Running
        );
        assert_eq!(gates.tests(&tests_req(&req)), GateState::Running);
        assert_eq!(
            gates.database_url("CLM-7", 20007),
            Err("docker is down".to_string())
        );
        assert_eq!(gates.docs(&req), GateState::Running);
        let argvs = spawner.argvs();
        assert_eq!(argvs.len(), 4);
        for argv in &argvs[..3] {
            assert_eq!(argv[1..3], ["gate-sandbox", "run"], "{argv:?}");
        }
        assert_eq!(argvs[3][0], "python3");
        assert!(
            argvs[3][1].ends_with("gate.py") && argvs[3][2] == "docs",
            "{:?}",
            argvs[3]
        );
        // `gate.py red|green|tests` was never started, by any of them.
        for argv in &argvs {
            assert!(
                !argv.iter().any(|a| a.ends_with("gate.py")
                    && argv
                        .iter()
                        .any(|b| ["red", "green", "tests"].contains(&b.as_str()))),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn the_tests_flow_gate_no_longer_runs_gate_py_on_the_host() {
        let rig = rig();
        let spawner = Recorder::default();
        let (host, sandbox) = (rig.host(&spawner, 9), rig.sandbox_gates(&spawner, 9));
        let routed = RoutedGates {
            host: &host,
            sandbox: &sandbox,
        };
        let req = rig.request(HEAD, 100);
        assert_eq!(routed.tests(&tests_req(&req)), GateState::Running);
        let argvs = spawner.argvs();
        assert_eq!(argvs.len(), 1);
        assert_eq!(argvs[0][1..3], ["gate-sandbox", "run"]);
        assert!(
            argvs[0].iter().all(|a| !a.contains("gate.py")),
            "{:?}",
            argvs[0]
        );
        // The faults went to a private file for the runner to read, not to a host `--faults` flag.
        let faults = rig
            .gate
            .scratch_dir
            .join("clm-7")
            .join(format!("faults-{HEAD}.md"));
        assert_eq!(
            std::fs::read_to_string(&faults).unwrap(),
            tests_req(&req).faults
        );
        assert_eq!(
            std::fs::metadata(&faults).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The full report is the file the sandbox's output was written to; none before the gate ran.
        assert!(routed.full_report(&req).is_err());
        std::fs::write(
            rig.gate
                .scratch_dir
                .join("clm-7")
                .join(format!("full-report-{HEAD}.txt")),
            "PASS tests gate\n  full\n",
        )
        .unwrap();
        assert_eq!(
            routed.full_report(&req).unwrap(),
            "PASS tests gate\n  full\n"
        );
        // A finished run is read from the subcommand's `.out`, by its first line and the exit status.
        let lease = rig.store.step("CLM-7", TESTS_STEP).unwrap().unwrap();
        let exit = PathBuf::from(lease.verdict_path.unwrap());
        std::fs::write(&exit, "0\n").unwrap();
        std::fs::write(exit.with_extension("out"), "PASS tests gate\n").unwrap();
        assert_eq!(
            routed.tests(&tests_req(&req)),
            finished_state(0, "PASS tests gate\n")
        );
    }

    #[test]
    fn the_job_file_is_private_and_holds_no_secret() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        let req = rig.request(HEAD, 100);
        gates.red(&req);
        gates.tests(&tests_req(&req));
        assert_eq!(spawner.count(), 2);
        for (wrapper, argv) in spawner.started.borrow().iter().zip(spawner.argvs()) {
            let (path, _) = rig.job_file_of(&argv);
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{path:?}"
            );
            let text = std::fs::read_to_string(&path).unwrap();
            let seen = format!("{text}\n{}", argv.join("\n"));
            for secret in SECRETS {
                assert!(!seen.contains(secret), "{secret} in {seen}");
            }
            assert!(
                !seen.contains("postgres://") && !text.to_lowercase().contains("token"),
                "{text}"
            );
            // The subcommand's environment is the host gates' allow-list: no token, no database, no port.
            let env = wrapper
                .env_only
                .clone()
                .expect("an allow-listed environment");
            let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
            assert!(
                names.contains(&"PATH")
                    && names.iter().all(|n| ![
                        "GH_TOKEN",
                        "LINEAR_API_KEY",
                        "ANTHROPIC_API_KEY",
                        "SSH_AUTH_SOCK",
                        "DATABASE_URL",
                        "E2E_PORT"
                    ]
                    .contains(n)),
                "{names:?}"
            );
        }
    }

    #[test]
    fn a_gate_with_a_bad_head_starts_nothing() {
        let rig = rig();
        let spawner = Recorder::default();
        let gates = rig.sandbox_gates(&spawner, 9);
        assert!(matches!(
            gates.red(&rig.request("not-hex", 100)),
            GateState::Error(_)
        ));
        assert!(matches!(
            gates.green(&GreenReq {
                gate: &rig.request(HEAD, 100),
                red_sha: "--upload-pack=x"
            }),
            GateState::Error(_)
        ));
        assert_eq!(spawner.count(), 0);
    }
}
