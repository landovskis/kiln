//! The intake, plan and implement loops as plain functions the daemon calls. Each may be restricted to one project and/or
//! one issue (`Restrict`); `Restrict::default()` is the whole loop.

use std::cell::OnceCell;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use kiln_core::trust::Trust;
use kiln_core::wake::LoopKind;

use crate::git::github::ShellGh;
use crate::implement::cmd::{self, ImplementDeps, ImplementEnd};
use crate::implement::pass::ImplementOpts;
use crate::intake::pass::{self, IntakeOpts, IntakeReport};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::proxy::client::ProxyClient;
use crate::sandbox::Process;
use crate::sandbox::docker::Docker;
use crate::sandbox::stale::DockerStale;
use crate::shared::shell::RealShell;
use crate::shared::source::SecretString;
use crate::{gates::faults, git::github, intake::station_host, sandbox};

/// What a run of intake or implement may work on. Both `None` is every issue the loop reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restrict {
    /// Only issues of the project with this Linear project id.
    pub project: Option<String>,
    /// Only the issue with this identifier (`CLM-12`, in either case).
    pub issue: Option<String>,
}

/// Which of the two passes over the tracker's new work runs: intake triages, plan plans what intake left feasible.
/// They share their setup (the token, the stations' host, the trust) and differ in their switch, lock, pass and row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Intake,
    Plan,
}

/// How an intake pass ended, when it was not refused.
enum IntakeEnd {
    LockBusy,
    Done { ok: bool, changed: bool },
}

/// Whether a plan pass did something: a live pass that planned or handed back an issue.
pub(crate) fn plan_changed(report: &IntakeReport, dry_run: bool) -> bool {
    !dry_run && (report.planned > 0 || report.handed_back > 0)
}

/// Whether an intake pass did something: a live pass that took, planned or handed back an issue.
pub(crate) fn intake_changed(report: &IntakeReport, dry_run: bool) -> bool {
    !dry_run && (report.taken > 0 || report.planned > 0 || report.handed_back > 0)
}

/// One intake pass against the real Linear, GitHub, Docker sandboxes, git and clock, written to `out` and `err`. `Mode::DryRun`
/// takes no lock, opens no database and needs neither the owner nor `enabled`; `Mode::Live` needs both.
///
/// `changed` is true when a live pass took, planned or handed back an issue.
pub fn run_intake_loop(args: &LoopArgs, mode: Mode, r: &Restrict, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = IntakeOpts { dry_run: mode == Mode::DryRun, project: r.project.clone(), issue: r.issue.clone() };
    intake_in_primary(
        args,
        &crate::shared::shell::RealShell { interrupted: sandbox::interrupted },
        err,
        &|a| crate::linear::team_projects::load_resolved(&a.root, &a.config),
        &mut |a, cfg, err| run_intake_loop_one(a, cfg, Phase::Intake, &opts, out, err),
    )
}

/// One plan pass, as [`run_intake_loop`] runs an intake pass and in the same repository (the product's primary): it
/// plans the work items that intake left feasible in the working state. `Mode::Live` needs `[plan] enabled`.
pub fn run_plan_loop(args: &LoopArgs, mode: Mode, r: &Restrict, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = IntakeOpts { dry_run: mode == Mode::DryRun, project: r.project.clone(), issue: r.issue.clone() };
    intake_in_primary(
        args,
        &crate::shared::shell::RealShell { interrupted: sandbox::interrupted },
        err,
        &|a| crate::linear::team_projects::load_resolved(&a.root, &a.config),
        &mut |a, cfg, err| run_intake_loop_one(a, cfg, Phase::Plan, &opts, out, err),
    )
}

/// Runs the intake or plan `pass` once per product, in its primary repository: see [`crate::git::repos::each_primary`].
fn intake_in_primary(
    args: &LoopArgs,
    shell: &dyn crate::shared::shell::Shell,
    err: &mut dyn Write,
    load: &dyn Fn(&LoopArgs) -> Result<crate::config::Config, String>,
    pass: &mut dyn FnMut(&LoopArgs, crate::config::Config, &mut dyn Write) -> LoopOutcome,
) -> LoopOutcome {
    crate::git::repos::each_primary(args, shell, err, load, pass)
}

fn run_intake_loop_one(args: &LoopArgs, cfg: crate::config::Config, phase: Phase, opts: &IntakeOpts, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    match intake_pass_once(args, cfg, LINEAR_URL, phase, opts, out, err) {
        Ok(IntakeEnd::LockBusy) => LoopOutcome::LockBusy,
        Ok(IntakeEnd::Done { ok: true, changed }) => LoopOutcome::Ok { changed },
        Ok(IntakeEnd::Done { ok: false, changed }) => LoopOutcome::Errors { changed },
        Err(message) => LoopOutcome::Refused(message),
    }
}

fn intake_pass_once(
    args: &LoopArgs,
    cfg: crate::config::Config,
    linear_url: &str,
    phase: Phase,
    opts: &IntakeOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<IntakeEnd, String> {
    match phase {
        Phase::Intake => crate::intake_refusal(&cfg, opts.dry_run)?,
        Phase::Plan => crate::plan_refusal(&cfg, opts.dry_run)?,
    }
    let token = SecretString::from_file(&cfg.tracker_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = LinearClient::new(linear_url.to_string(), token).with_repo(cfg.repo.clone());
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);

    // A dry run opens no database and takes no lock: it leaves nothing behind. A live pass takes the lock, then
    // opens the database.
    let (mut _lock, mut store) = (None, None);
    if !opts.dry_run {
        let lock = match phase {
            Phase::Intake => crate::daemon::start::loop_lock_path(LoopKind::Intake, &cfg.db_path, cfg.unit()),
            Phase::Plan => crate::daemon::start::loop_lock_path(LoopKind::Plan, &cfg.db_path, cfg.unit()),
        };
        match crate::begin_live_pass_with(&lock, &cfg.db_path, out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(st)),
            None => return Ok(IntakeEnd::LockBusy),
        }
    }

    // Only a live pass makes sandboxes: a dry run needs no `[sandbox]` and touches no container.
    let mut backends = None;
    let (mut claude, mut gate) = (None, None);
    if let Some(store) = &store {
        let runner = crate::station_config_refusal(&cfg)?;
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
        let (docker, stale) = &*backends.insert(sandbox::backends(&cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))?);
        // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
        sandbox::install_signal_handlers();
        station_host::prepare_host(runner, docker, stale, &sandbox::Process, &now, err)?;
        claude = Some(pass::ClaudeStations { cfg: &cfg, runner, root: &args.root, sandbox: docker, store, now: &now, secrets: &secrets });
        gate = Some(faults::GateFaults {
            runner: &sandbox::Process,
            factory: cfg.factory_dir.clone(),
            clone: runner.source_repo.clone(),
            scratch: cfg.db_path.with_file_name("intake-plans"),
        });
    }
    let idle = crate::NoStation;
    let stations: &dyn pass::Stations = claude.as_ref().map_or(&idle, |c| c);
    let faults: &dyn kiln_core::faults::FaultsCheck = gate.as_ref().map_or(&idle, |g| g);

    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    crate::shared::states::refuse_missing_states(&linear, &cfg, false)?;
    let notify = crate::notify::live_env(&cfg, &trust, &linear)?;
    let env = pass::IntakeEnv {
        notify: Some(&notify),
        cfg: &cfg,
        trust: &trust,
        issues: &linear,
        writer: &linear,
        stations,
        faults,
        interrupted: &sandbox::interrupted,
        secrets: &secrets,
        dry_run: opts.dry_run,
    };
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let work =
        github::LocalWork::new(cfg.worktrees.clone(), github::GitHub::new(cfg.repo.clone(), github::Gh), github::OriginGit::new(cfg.main_checkout.clone()));
    let sources = pass::IntakeSources { queue: &linear, prs: &prs, open: &prs, elsewhere: &work };

    let started_at = now();
    if phase == Phase::Plan {
        let report = pass::plan_once(&env, &linear, &linear, opts);
        let ok = crate::finish_plan_pass(
            &report,
            opts.dry_run,
            (started_at, now()),
            sandbox::interrupted(),
            store.as_ref().map(|s| (s, cfg.repo.as_str())),
            out,
            err,
        );
        return Ok(IntakeEnd::Done { ok, changed: plan_changed(&report, opts.dry_run) });
    }
    let report = pass::intake_once(&env, &sources, opts);
    let ended_at = now();
    let log = store.as_ref().map(|st| (st as &dyn crate::PassLog, cfg.repo.as_str()));
    let ok = crate::finish_pass(&report, opts.dry_run, (started_at, ended_at), sandbox::interrupted(), log, out, err);
    Ok(IntakeEnd::Done { ok, changed: intake_changed(&report, opts.dry_run) })
}

/// One implement pass against the real Linear, GitHub, Docker sandboxes, git and clock, written to `out` and `err`. `Mode::DryRun`
/// takes no lock, opens no database and needs neither the owner nor `enabled`; `Mode::Live` needs both.
///
/// `changed` is true when a live pass moved an issue at least one step or handed one back.
pub fn run_implement_loop(args: &LoopArgs, mode: Mode, r: &Restrict, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    crate::git::repos::each(args, &crate::shared::shell::RealShell { interrupted: sandbox::interrupted }, err, &mut |a, err| {
        run_implement_loop_one(a, mode, r, out, err)
    })
}

fn run_implement_loop_one(args: &LoopArgs, mode: Mode, r: &Restrict, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = ImplementOpts { dry_run: mode == Mode::DryRun, project: r.project.clone(), issue: r.issue.clone() };
    match implement_pass_once(args, &opts, out, err) {
        Ok(ImplementEnd::LockBusy) => LoopOutcome::LockBusy,
        Ok(ImplementEnd::Done { ok: true, changed }) => LoopOutcome::Ok { changed },
        Ok(ImplementEnd::Done { ok: false, changed }) => LoopOutcome::Errors { changed },
        Err(message) => LoopOutcome::Refused(message),
    }
}

/// A relative `--root` is made absolute first: the pass runs git, the gates and the factory scripts from other directories.
fn implement_pass_once(args: &LoopArgs, opts: &ImplementOpts, out: &mut dyn Write, err: &mut dyn Write) -> Result<ImplementEnd, String> {
    let root = std::fs::canonicalize(&args.root).map_err(|e| format!("the repository {} cannot be found: {e}", args.root.display()))?;
    // Absolute: the gate sandbox subcommand is started in another directory.
    let config_file = std::fs::canonicalize(&args.config).map_err(|e| format!("the configuration {} cannot be found: {e}", args.config.display()))?;
    let cfg = crate::linear::team_projects::load_resolved(&root, &args.config)?;
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    // Every command goes through the one shell, so each has a time limit and an interrupt ends it.
    let real_shell = RealShell { interrupted: sandbox::interrupted };
    // Made once, when the live pass first needs it (the host's preparation, then the pass itself): a dry run makes no
    // sandbox and needs no `[sandbox]`.
    let backends = OnceCell::new();
    let backends = || -> Result<&(Docker<Process>, DockerStale<Process, ProxyClient>), String> {
        if let Some(made) = backends.get() {
            return Ok(made);
        }
        let made = sandbox::backends(&cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))?;
        Ok(backends.get_or_init(|| made))
    };
    let deps = ImplementDeps {
        linear_url: LINEAR_URL,
        gh: Box::new(|| ShellGh { shell: &real_shell }),
        shell: &real_shell,
        install_handlers: Box::new(sandbox::install_signal_handlers),
        interrupted: Box::new(sandbox::interrupted),
        now: Box::new(now),
        prepare_host: Box::new(|runner, err| {
            let (docker, stale) = backends()?;
            station_host::prepare_host(runner, docker, stale, &sandbox::Process, &now, err)
        }),
        live: Box::new(|live| {
            let (docker, stale) = backends()?;
            cmd::live_pass(live, &config_file, docker, stale)
        }),
    };
    cmd::run_end(&cfg, &root, opts, &deps, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ProductConfig, ProductRepo};
    use crate::implement::pass::ImplementReport;
    use crate::shared::shell::{CmdOut, Recorder};
    use std::path::Path;

    /// A workspace of one product with the repositories `o/a` (primary) and `o/b`, and `o/c` of no product.
    fn workspace(dir: &Path, repos: &[&str]) -> LoopArgs {
        let mut toml = format!("[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n", dir.join("ws").display());
        for r in repos {
            toml.push_str(&format!("[[products.repos]]\nrepo = \"{r}\"\n"));
        }
        let config = dir.join("kiln.toml");
        std::fs::write(&config, toml).unwrap();
        LoopArgs::new(config, dir.join("root"))
    }

    /// The configuration of the clone at `root` (`<ws>/<owner>/<name>/main`) in the product of `o/a` and `o/b`.
    fn config_of(args: &LoopArgs) -> Result<Config, String> {
        let name = args.root.parent().unwrap();
        let repo = format!("{}/{}", name.parent().unwrap().file_name().unwrap().to_str().unwrap(), name.file_name().unwrap().to_str().unwrap());
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.repo = repo;
        cfg.products = vec![ProductConfig {
            name: "A".into(),
            team: "A".into(),
            paused_projects: vec![],
            repos: ["o/a", "o/b"].iter().map(|r| ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect(),
        }];
        Ok(cfg)
    }

    /// Runs the intake loop's per-repository choice, recording the repository of each pass that ran.
    fn run(args: &LoopArgs, shell: &Recorder, err: &mut Vec<u8>, load: &dyn Fn(&LoopArgs) -> Result<Config, String>) -> (LoopOutcome, Vec<String>) {
        let mut passes = Vec::new();
        let out = intake_in_primary(args, shell, err, load, &mut |_, cfg, _| {
            passes.push(cfg.repo);
            LoopOutcome::Ok { changed: true }
        });
        (out, passes)
    }

    #[test]
    fn a_missing_feature_status_does_not_refuse_intake_or_plan() {
        let dir = tempfile::tempdir().unwrap();
        let args = LoopArgs::new(dir.path().join("kiln.toml"), dir.path().into());
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.tracker_token_file = crate::shared::testutil::token_file(dir.path());
        let url = crate::shared::states::testkit::a_team_without_the_feature_statuses(&mut cfg);
        let opts = IntakeOpts { dry_run: true, ..Default::default() };
        for phase in [Phase::Intake, Phase::Plan] {
            crate::shared::states::testkit::assert_only_its_own_statuses_are_asked_for(cfg.clone(), |cfg| {
                intake_pass_once(&args, cfg.clone(), &url, phase, &opts, &mut Vec::new(), &mut Vec::new()).err().expect("refused")
            });
        }
    }

    #[test]
    fn intake_runs_in_the_primary_only() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a", "o/b"]);
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let (out, passes) = run(&args, &shell, &mut Vec::new(), &config_of);
        assert_eq!(passes, ["o/a"], "one pass for the product");
        assert_eq!(out, LoopOutcome::Ok { changed: true });
    }

    #[test]
    fn intake_skips_a_secondary_silently() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a", "o/b"]);
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let (mut err, mut out) = (Vec::new(), Vec::new());
        let outcome = intake_in_primary(&args, &shell, &mut err, &config_of, &mut |_, cfg, _| {
            let _ = writeln!(out, "pass in {}", cfg.repo);
            LoopOutcome::Ok { changed: false }
        });
        assert_eq!(outcome, LoopOutcome::Ok { changed: false });
        assert_eq!(String::from_utf8(out).unwrap(), "pass in o/a\n", "the secondary prints nothing");
        assert!(err.is_empty(), "no refusal, no line: {}", String::from_utf8_lossy(&err));
        // Alone, the secondary answers Ok { changed: false } without a pass.
        let (mut err, shell) = (Vec::new(), Recorder::new(vec![Recorder::ok("")]));
        let only_b = workspace(dir.path(), &["o/b"]);
        let (outcome, passes) = run(&only_b, &shell, &mut err, &config_of);
        assert!(passes.is_empty());
        assert_eq!(outcome, LoopOutcome::Ok { changed: false });
        assert!(err.is_empty());
    }

    #[test]
    fn a_secondarys_skip_does_not_mask_the_primarys_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a", "o/b"]);
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let mut err = Vec::new();
        let outcome = intake_in_primary(&args, &shell, &mut err, &config_of, &mut |_, _, _| LoopOutcome::Refused("intake is the skill's".into()));
        assert_eq!(outcome, LoopOutcome::Refused("intake is the skill's".into()));
    }

    #[test]
    fn primary_clone_failure_runs_no_intake() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a", "o/b"]);
        let failed = CmdOut { stdout: String::new(), stderr: "fatal: no such repository".into(), status: Some(128) };
        let shell = Recorder::new(vec![failed, Recorder::ok("")]);
        let mut err = Vec::new();
        let (out, passes) = run(&args, &shell, &mut err, &config_of);
        assert!(passes.is_empty(), "the secondary does not take the primary's place: {passes:?}");
        assert_eq!(out, LoopOutcome::Ok { changed: false });
        let said = String::from_utf8(err).unwrap();
        assert!(said.contains("o/a") && said.contains("no such repository"), "{said}");
    }

    #[test]
    fn a_unit_whose_repositories_cannot_be_prepared_is_refused_alone() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a"]);
        let toml = std::fs::read_to_string(&args.config).unwrap() + "[[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"o/c\"\n";
        std::fs::write(&args.config, toml).unwrap();
        // `o/c`'s own configuration: the primary of its product.
        let load = |a: &LoopArgs| {
            let mut cfg = config_of(a)?;
            let repos = vec![ProductRepo { repo: "o/c".into(), site: None, sonar_project_key: None, sonar_pull_requests: None }];
            cfg.products.push(ProductConfig { name: "C".into(), team: "C".into(), paused_projects: vec![], repos });
            Ok(cfg)
        };
        // One answer: a run that also prepared `o/c` would ask the shell twice.
        let failed = CmdOut { stdout: String::new(), stderr: "fatal: no such repository".into(), status: Some(128) };
        let (mut err, shell) = (Vec::new(), Recorder::new(vec![failed]));
        let (out, passes) = run(&args.for_unit("A"), &shell, &mut err, &load);
        assert!(matches!(out, LoopOutcome::Refused(_)), "another product's pass must not hide it: {out:?}");
        assert!(passes.is_empty(), "{passes:?}");
        assert!(String::from_utf8(err).unwrap().contains("o/a"));

        let (mut err, shell) = (Vec::new(), Recorder::new(vec![Recorder::ok("")]));
        let (out, passes) = run(&args.for_unit("C"), &shell, &mut err, &load);
        assert_eq!((out, passes), (LoopOutcome::Ok { changed: true }, vec!["o/c".to_string()]));
        assert!(err.is_empty(), "nothing is said of the other product: {}", String::from_utf8_lossy(&err));
    }

    #[test]
    fn a_repository_of_no_product_keeps_its_own_pass() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path(), &["o/a"]);
        let shell = Recorder::new(vec![Recorder::ok("")]);
        let (_, passes) = run(&args, &shell, &mut Vec::new(), &|_| Ok(crate::shared::testutil::config(vec![])));
        assert_eq!(passes, ["o/r"]);
    }

    #[test]
    fn intake_changed_and_implement_changed_derivations() {
        let idle = IntakeReport::default();
        assert!(!intake_changed(&idle, false));
        for report in [
            IntakeReport { taken: 1, ..Default::default() },
            IntakeReport { planned: 1, ..Default::default() },
            IntakeReport { handed_back: 1, ..Default::default() },
            // It acted and then failed: still a change.
            IntakeReport { taken: 1, errors: vec!["boom".into()], ..Default::default() },
        ] {
            assert!(intake_changed(&report, false), "{report:?}");
            assert!(!intake_changed(&report, true), "a dry run changes nothing: {report:?}");
        }
        // Only an error or a stop, with nothing done: no change.
        assert!(!intake_changed(&IntakeReport { errors: vec!["boom".into()], stopped: Some("Claude limit reached".into()), ..Default::default() }, false));

        let idle = ImplementReport::default();
        assert!(!cmd::implement_changed(&idle, false));
        for report in [
            ImplementReport { advanced: 1, ..Default::default() },
            ImplementReport { handed_back: 1, ..Default::default() },
            ImplementReport { advanced: 1, errors: vec!["boom".into()], ..Default::default() },
        ] {
            assert!(cmd::implement_changed(&report, false), "{report:?}");
            assert!(!cmd::implement_changed(&report, true), "{report:?}");
        }
        // Waiting is not a change.
        assert!(!cmd::implement_changed(&ImplementReport { waiting: 2, ..Default::default() }, false));
    }
}
