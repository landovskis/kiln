//! `kiln-runtime daemon`, `kiln-runtime daemon status` and `kiln-runtime daemon check`: the one process that wakes the loops, and the
//! two commands that look at it without starting it.
//!
//! The daemon is built by [`assemble`], which takes everything it touches (the runner, the clocks, the exit, the signal
//! count) as input, so the tests run the same assembly in-process with fakes; [`run`] only supplies the real ones and
//! blocks. The process leaves through the supervisor's `exit(0)` or the watchdog's `exit(70)`.

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiln_core::wake::{LoopKind, Reason, Wake, Window};

use crate::config::Config;
use crate::config::daemon::{DaemonConfig, HooksConfig, read_secret_0600};
use crate::daemon::receiver::{self, Accept, Receiver, Secrets};
use crate::daemon::scheduler::{self, Clock, SystemClock};
use crate::daemon::status::{DaemonStatus, read_status};
use crate::daemon::worker::{InFlight, Notify, Runner, Slots, new_slots, spawn_workers};
use crate::daemon::{panic_hook, shutdown, silent, start, watchdog};
use crate::loops::work::Restrict;
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::shadow::ShadowReport;
use crate::shared::shell::{RealShell, Shell};
use crate::store::Store;
use crate::{USAGE, loops, loops::work};

const ALL: [LoopKind; 6] = [LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan, LoopKind::Ideate];

/// How long finished wake-ups and delivery keys are kept.
const KEEP_SECS: i64 = 7 * 24 * 3600;

/// A parsed `daemon` command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Run { config: PathBuf, root: PathBuf, dry_run: bool },
    Status { config: PathBuf, root: PathBuf },
    Check { config: PathBuf, root: PathBuf },
}

/// `daemon [--dry-run]`, `daemon status` and `daemon check`, each with `--config <file>` (required) and `--root <dir>`.
pub fn parse(args: &[String]) -> Result<Cmd, String> {
    if args.first().map(String::as_str) != Some("daemon") {
        return Err(USAGE.to_string());
    }
    let (sub, skip) = match args.get(1).map(String::as_str) {
        Some("status") => ("status", 2),
        Some("check") => ("check", 2),
        _ => ("run", 1),
    };
    let mut rest = args.iter().skip(skip);
    let (mut config, mut root, mut dry_run) = (None, PathBuf::from("."), false);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--dry-run" if sub == "run" => dry_run = true,
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(match sub {
        "status" => Cmd::Status { config, root },
        "check" => Cmd::Check { config, root },
        _ => Cmd::Run { config, root, dry_run },
    })
}

/// The panic hook and the signal handlers the daemon owns. Called first thing: nothing before it can take long, and
/// a signal that arrives during start-up is counted, not fatal. The loops call `sandbox::install_signal_handlers` when a
/// live pass starts; the flag set first makes that a no-op, so the daemon's handlers are never replaced.
pub fn install_process_handlers() {
    crate::sandbox::set_daemon_owns_signals();
    panic_hook::install();
    shutdown::install();
}

/// Runs a `daemon` command. `Ok(true)` is exit 0, `Ok(false)` exit 1, `Err` exit 2 (refused to start, bad usage).
pub fn run(args: &[String]) -> Result<bool, String> {
    // The serving command takes the handlers before it parses or loads anything; `status` and `check` stay killable.
    if !matches!(args.get(1).map(String::as_str), Some("status" | "check")) {
        install_process_handlers();
    }
    match parse(args)? {
        Cmd::Run { config, root, dry_run } => run_daemon(&config, &root, dry_run),
        Cmd::Status { config, root } => {
            let (text, ok) = per_repo(&config, &root, |cfg, _| status_text(&cfg.db_path, real_now()))?;
            print!("{text}");
            Ok(ok)
        }
        Cmd::Check { config, root } => {
            let (text, ok) = per_repo(&config, &root, |cfg, _| check_report(cfg))?;
            print!("{text}");
            Ok(ok)
        }
    }
}

/// What a command that reports on every paired repository found: the repositories loaded, and each one that could not
/// be cloned or loaded with the first line of why (`(owner/name, reason)`; never any without a `[workspace]`).
struct Loaded {
    ok: Vec<(PathBuf, Config)>,
    failed: Vec<(String, String)>,
}

/// One report per paired repository, each under a heading naming it; without a `[workspace]` the one report as it is.
/// A repository that did not load fails the command, with a `FAIL` line naming it.
fn per_repo(config: &Path, root: &Path, report: impl Fn(&Config, &Path) -> (String, bool)) -> Result<(String, bool), String> {
    Ok(render_repos(&load_report(config, root, &mut std::io::stderr())?, report))
}

fn render_repos(loaded: &Loaded, report: impl Fn(&Config, &Path) -> (String, bool)) -> (String, bool) {
    let (mut text, mut all_ok) = (String::new(), true);
    for (root, cfg) in &loaded.ok {
        let (part, ok) = report(cfg, root);
        if cfg.workspace.is_some() {
            text.push_str(&format!("== {} ==\n", cfg.repo));
        }
        text.push_str(&part);
        all_ok &= ok;
    }
    for (repo, why) in &loaded.failed {
        text.push_str(&format!("FAIL {repo} did not load: {why}\n"));
        all_ok = false;
    }
    (text, all_ok)
}

fn load(root: &Path, config: &Path) -> Result<Config, String> {
    crate::linear::team_projects::load_resolved(root, config)
}

fn real_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0)
}

/// The `[daemon]` and `[hooks]` sections, or the refusal that names every problem.
fn sections(cfg: &Config) -> Result<(DaemonConfig, Option<HooksConfig>), String> {
    let daemon = cfg.daemon().map_err(|p| format!("the daemon will not start: [daemon] has problems:\n  {}", p.join("\n  ")))?.clone();
    let hooks = cfg.hooks().map_err(|p| format!("the daemon will not start: [hooks] has problems:\n  {}", p.join("\n  ")))?.cloned();
    Ok((daemon, hooks))
}

/// Each root's configuration, loaded by `loader`. A root that cannot be loaded is said on `err` and left out; `Err` when
/// none can be (a single root's own message as it is).
fn load_each(roots: &[LoopArgs], loader: &dyn Fn(&Path, &Path) -> Result<Config, String>, err: &mut dyn Write) -> Result<Vec<(PathBuf, Config)>, String> {
    load_each_failed(roots, loader, err).map(|(loaded, _)| loaded)
}

/// A root and its loaded configuration.
type RootConfig = (PathBuf, Config);

/// A root that could not be loaded, and the first line of why.
type Unloaded = (PathBuf, String);

/// `load_each`, and with it each root that could not be loaded and the first line of why.
fn load_each_failed(
    roots: &[LoopArgs],
    loader: &dyn Fn(&Path, &Path) -> Result<Config, String>,
    err: &mut dyn Write,
) -> Result<(Vec<RootConfig>, Vec<Unloaded>), String> {
    let mut loaded = Vec::new();
    let mut failed = Vec::new();
    let mut first_error = None;
    for args in roots {
        match loader(&args.root, &args.config) {
            Ok(cfg) => loaded.push((args.root.clone(), cfg)),
            Err(e) => {
                if roots.len() > 1 {
                    let _ = writeln!(err, "kiln-runtime daemon: {} skipped: {}", args.root.display(), e.lines().next().unwrap_or_default());
                }
                failed.push((args.root.clone(), e.lines().next().unwrap_or_default().to_string()));
                first_error.get_or_insert(e);
            }
        }
    }
    match (loaded.is_empty(), first_error) {
        (true, Some(e)) if roots.len() == 1 => Err(e),
        (true, Some(e)) => Err(format!("the daemon will not start: no paired repository could be loaded ({})", e.lines().next().unwrap_or_default())),
        _ => Ok((loaded, failed)),
    }
}

/// `load_all`, and with it each paired repository that could not be cloned or loaded.
fn load_report(config: &Path, root: &Path, err: &mut dyn Write) -> Result<Loaded, String> {
    let args = LoopArgs { config: config.to_path_buf(), root: root.to_path_buf() };
    let shell = RealShell { interrupted: crate::sandbox::interrupted };
    let (roots, mut failed) = crate::git::repos::roots_and_skips(&args, &shell, err)?;
    let (ok, unloaded) = load_each_failed(&roots, &load, err)?;
    let dir = crate::git::repos::paired(config, root).ok().flatten().map(|p| p.dir);
    for (path, why) in unloaded {
        let name = dir.as_deref().and_then(|d| crate::git::repos::repo_of_root(d, &path)).unwrap_or_else(|| path.display().to_string());
        failed.push((name, why));
    }
    Ok(Loaded { ok, failed })
}

/// The paired repositories' roots (without a `[workspace]` the one root given) with each one's resolved configuration.
fn load_all(config: &Path, root: &Path, err: &mut dyn Write) -> Result<Vec<(PathBuf, Config)>, String> {
    let args = LoopArgs { config: config.to_path_buf(), root: root.to_path_buf() };
    let shell = RealShell { interrupted: crate::sandbox::interrupted };
    let roots = crate::git::repos::roots(&args, &shell, err)?;
    load_each(&roots, &load, err)
}

/// Every Linear project of every repository's configuration, once, in first-seen order.
fn union_projects(cfgs: &[Config]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for p in cfgs.iter().flat_map(|c| &c.projects) {
        if !ids.contains(&p.tracker_project_id) {
            ids.push(p.tracker_project_id.clone());
        }
    }
    ids
}

/// Why the daemon is not running a loop is said once, at start-up.
fn run_daemon(config: &Path, root: &Path, dry_run: bool) -> Result<bool, String> {
    let loaded = load_all(config, root, &mut std::io::stderr())?;
    let cfg = &loaded[0].1;
    let (daemon, hooks) = sections(cfg)?;
    let eligibility = start::eligible_loops_all(&loaded, dry_run);
    if dry_run {
        eprintln!("kiln-runtime daemon: dry run: every loop runs in its own dry-run mode, enabled or not");
    }
    for (kind, reason) in &eligibility.skipped {
        eprintln!("kiln-runtime daemon: the {} loop is not run: {reason}", kind.name());
    }
    let mode = if dry_run { Mode::DryRun } else { Mode::Live };
    let cfgs: Vec<Config> = loaded.iter().map(|(_, c)| c.clone()).collect();
    let mut repos: Vec<String> = Vec::new();
    for c in &cfgs {
        if !repos.contains(&c.repo) {
            repos.push(c.repo.clone());
        }
    }
    // A dry run makes no sandbox.
    let infra = if dry_run { None } else { infra_prepare(cfg, config, root) };
    let real: Arc<dyn Runner> = Arc::new(RealRunner { args: LoopArgs { config: config.to_path_buf(), root: root.to_path_buf() }, mode, loops: Loops::REAL });
    let real = match &infra {
        Some(prepare) => Arc::new(InfraFirst { inner: real, prepare: prepare.clone() }),
        None => real,
    };
    let opts = AssembleOpts {
        db_path: cfg.db_path.clone(),
        kinds: eligibility.run,
        daemon,
        hooks: hooks.map(|cfg_hooks| HooksSetup { cfg: cfg_hooks, repos, linear_projects: union_projects(&cfgs) }),
        // The loops expand the original arguments per repository themselves.
        runner: Arc::new(IdeateInterval {
            inner: Arc::new(
                RecordingRunner::new(real, LoopArgs { config: config.to_path_buf(), root: root.to_path_buf() }, mode, record_decisions, real_now)
                    .for_repositories(paired_count(config, root)),
            ),
            db_path: cfg.db_path.clone(),
            interval_hours: cfgs.iter().find_map(|c| c.ideate().ok().filter(|i| i.enabled).map(|i| i.interval_hours)).unwrap_or(24),
            now: real_now,
        }),
        clock: Arc::new(SystemClock::new()),
        now: real_now,
        mono: crate::daemon::worker::real_mono_ms,
        exit: Arc::new(|code| std::process::exit(code)),
        signals: stop_signals,
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        log: Arc::new(|line| eprintln!("kiln-runtime daemon: {line}")),
        infra,
    };
    match assemble(opts) {
        Err(StartError::AnotherDaemon) => {
            eprintln!("kiln-runtime daemon: another daemon already holds the lock beside {}; this one does not start", cfg.db_path.display());
            Ok(false)
        }
        Err(StartError::Other(message)) => Err(message),
        Ok(daemon) => {
            eprintln!("kiln-runtime daemon: running {} loop(s); stop it with SIGTERM", daemon.loops_running);
            // The supervisor (a signal) or the watchdog (a hung run) ends the process; this thread only keeps `daemon` alive.
            loop {
                std::thread::park();
            }
        }
    }
}

/// The stop signals seen so far: the daemon owns the handlers (see [`install_process_handlers`]), so only its own count
/// matters; the supervisor sets the sandbox interrupt flag itself when it is time.
fn stop_signals() -> u32 {
    shutdown::signals()
}

// ---------------------------------------------------------------------------------------------------------------
// The real runner

type IdeateLoopFn = fn(&LoopArgs, Mode, Option<u32>, &mut dyn Write, &mut dyn Write) -> LoopOutcome;

type WorkLoopFn = fn(&LoopArgs, Mode, &Restrict, Option<u32>, &mut dyn Write, &mut dyn Write) -> LoopOutcome;

/// The six loop entry points, so the mapping from a wake-up to a call is testable without running a loop.
#[derive(Clone, Copy)]
pub struct Loops {
    deploy: fn(&LoopArgs, Mode, bool, &mut dyn Write, &mut dyn Write) -> LoopOutcome,
    merge: fn(&LoopArgs, Mode, &mut dyn Write, &mut dyn Write) -> LoopOutcome,
    intake: WorkLoopFn,
    plan: WorkLoopFn,
    implement: WorkLoopFn,
    ideate: IdeateLoopFn,
}

impl Loops {
    const REAL: Loops = Loops {
        deploy: loops::run_deploy_loop,
        merge: loops::run_merge_loop,
        intake: work::run_intake_loop,
        plan: work::run_plan_loop,
        implement: work::run_implement_loop,
        ideate: loops::ideate::run_ideate_loop,
    };
}

/// Maps a wake-up to the loop's own entry point: the code `kiln <loop> once` runs.
pub struct RealRunner {
    args: LoopArgs,
    mode: Mode,
    loops: Loops,
}

impl Runner for RealRunner {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        // Unlocked handles: a run lasts for minutes, and a lock held that long would stall the receiver's and the
        // scheduler's log lines. Each write locks for itself.
        let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
        let restrict = Restrict { project: wake.project.clone(), issue: wake.issue.clone() };
        let outcome = match kind {
            // Deploy and merge are whole-loop: the restriction is for intake, plan and implement.
            LoopKind::Deploy => (self.loops.deploy)(&self.args, self.mode, self.mode == Mode::Live, &mut out, &mut err),
            LoopKind::Merge => (self.loops.merge)(&self.args, self.mode, &mut out, &mut err),
            LoopKind::Intake => (self.loops.intake)(&self.args, self.mode, &restrict, None, &mut out, &mut err),
            LoopKind::Plan => (self.loops.plan)(&self.args, self.mode, &restrict, None, &mut out, &mut err),
            LoopKind::Implement => (self.loops.implement)(&self.args, self.mode, &restrict, None, &mut out, &mut err),
            // Ideate is whole-loop too: it proposes for every product, whatever project or issue woke it.
            LoopKind::Ideate => (self.loops.ideate)(&self.args, self.mode, None, &mut out, &mut err),
        };
        if let LoopOutcome::Refused(message) = &outcome {
            eprintln!("kiln-runtime daemon: the {} loop was refused: {}", kind.name(), message.lines().next().unwrap_or_default());
        }
        outcome
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The sandboxes' infrastructure

/// Makes sure of the sandboxes' infrastructure (`infra::prepare_pass` for the configured `[sandbox]`); `Err` is
/// why it is not there.
pub type Prepare = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Whether a pass of the loop makes sandboxes (its stations', its gates', the self-check's).
fn makes_sandboxes(kind: LoopKind) -> bool {
    matches!(kind, LoopKind::Intake | LoopKind::Plan | LoopKind::Implement | LoopKind::Ideate)
}

/// Wraps a runner: before a pass that makes sandboxes, makes sure of their infrastructure, since the proxy or the database
/// may have gone or been made again (losing the proxy's registrations) since the last. A pass whose infrastructure cannot
/// be made sure of is refused before it starts, as a pass is refused when its sandbox self-check fails.
struct InfraFirst {
    inner: Arc<dyn Runner>,
    prepare: Prepare,
}

impl Runner for InfraFirst {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        if makes_sandboxes(kind)
            && let Err(why) = (self.prepare)()
        {
            let message = format!("the sandboxes' infrastructure is not ready, so no sandbox was made: {why}");
            eprintln!("kiln-runtime daemon: the {} loop was refused: {}", kind.name(), message.lines().next().unwrap_or_default());
            return LoopOutcome::Refused(message);
        }
        self.inner.run(kind, wake)
    }
}

/// What makes sure of the infrastructure for `cfg`'s `[sandbox]` (`infra::prepare_pass`, which also sweeps the database
/// roles over every worktrees folder of `config` and `root`), or `None` when it is not configured (no loop that makes
/// sandboxes is enabled then). A `[sandbox]` with problems refuses every pass that makes sandboxes.
fn infra_prepare(cfg: &Config, config: &Path, root: &Path) -> Option<Prepare> {
    match cfg.sandbox() {
        Ok(None) => None,
        Ok(Some(sandbox)) => {
            let sandbox = sandbox.clone();
            let (config, root) = (config.to_path_buf(), root.to_path_buf());
            let folders = move || crate::git::repos::worktree_folders(&config, &root);
            Some(Arc::new(move || crate::sandbox::infra::prepare_pass(&sandbox, &folders)))
        }
        Err(problems) => {
            let why = format!("the [sandbox] section has problems: {}", problems.join("; "));
            Some(Arc::new(move || Err(why.clone())))
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The ideate interval

/// Wraps a runner: a sweep or start-up wake of the ideate loop runs only when `interval_hours` have passed since a
/// pass last ended; a manual wake always runs. Every other loop passes straight through. A store error lets the run
/// go ahead: a pass that is too early does less harm than one that never comes.
struct IdeateInterval {
    inner: Arc<dyn Runner>,
    db_path: PathBuf,
    interval_hours: u32,
    now: fn() -> i64,
}

impl Runner for IdeateInterval {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        if kind == LoopKind::Ideate && matches!(wake.reason, Reason::Sweep | Reason::Start) {
            let last = Store::open(&self.db_path).and_then(|s| s.last_ideate_pass_end()).unwrap_or(None);
            if !loops::ideate::ideate_due(last, (self.now)(), self.interval_hours) {
                return LoopOutcome::Ok { changed: false };
            }
        }
        self.inner.run(kind, wake)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Recording the decisions

/// The least time between two recordings of where every issue is (what the workbench reads), for each paired repository.
const RECORD_EVERY_SECS: i64 = 300;

/// The most the spacing grows to, so the newest record stays well inside the workbench's default `stale_after_secs` (1800).
const RECORD_EVERY_MAX_SECS: i64 = 900;

/// The shadow pass, for the daemon: places every issue and records the decisions, in every paired repository. Each
/// checkout of a `[workspace]` is first cloned or fast-forwarded; the pass itself reads Linear and GitHub and writes only
/// Kiln's own store.
fn record_decisions(args: &LoopArgs) -> Result<(), String> {
    let shell = RealShell { interrupted: crate::sandbox::interrupted };
    record_and_match(args, &shell, &mut std::io::stderr(), &mut |a| {
        let (cfg, report) = crate::shadow_pass_in(&a.config, &a.root)?;
        let read = recorded(&report);
        Ok((cfg.db_path, cfg.repo, read))
    })
}

/// What a pass over one repository gives the recording: the database, the repository, and whether it read everything.
type Passed = (PathBuf, String, Result<(), String>);

/// Runs `pass` in each repository, then matches the catalog to the pairing.
fn record_and_match(args: &LoopArgs, shell: &dyn Shell, err: &mut dyn Write, pass: &mut dyn FnMut(&LoopArgs) -> Result<Passed, String>) -> Result<(), String> {
    let mut read = None;
    let outcome = record_each(args, shell, err, &mut |a| {
        let (db, repo, all) = pass(a)?;
        read = Some((db, repo));
        all
    });
    // Matched even when a repository failed: what is no longer paired is gone either way.
    let matched =
        read.map_or(Ok(()), |(db, repo)| prune_catalog(&db, &args.config, &args.root, &repo)).map_err(|e| format!("the catalog could not be updated: {e}"));
    match (outcome, matched) {
        (Err(recording), Err(catalog)) => Err(format!("{recording}; {catalog}")),
        (recording, catalog) => recording.and(catalog),
    }
}

/// Whether a shadow pass read everything it needed: the pass itself answers `Ok` when a read fails and lists it.
fn recorded(report: &ShadowReport) -> Result<(), String> {
    let Some(first) = report.errors.first() else {
        return Ok(());
    };
    let message = first.message.lines().next().unwrap_or_default();
    Err(format!("{} read errors, the first: {}: {message}", report.errors.len(), first.project))
}

/// Runs `record` in each repository of `args` (one without a `[workspace]`). One that fails does not stop the others;
/// the error names every one whose `record` failed, on one line. A repository whose checkout cannot be prepared is left
/// out, and said on `err`.
fn record_each(args: &LoopArgs, shell: &dyn Shell, err: &mut dyn Write, record: &mut dyn FnMut(&LoopArgs) -> Result<(), String>) -> Result<(), String> {
    let failed: Vec<String> = crate::git::repos::roots(args, shell, err)?
        .iter()
        .filter_map(|a| record(a).err().map(|e| format!("{}: {}", a.root.display(), e.lines().next().unwrap_or_default())))
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

/// Matches the catalog to the pairing: drops every repository no longer paired (without a `[workspace]`, every one but
/// `own`), and adds as never recorded each paired one no pass has reached yet.
fn prune_catalog(db: &Path, config: &Path, root: &Path, own: &str) -> Result<(), String> {
    let pairs = crate::git::repos::paired(config, root)?;
    let keep = pairs.as_ref().map_or_else(|| vec![own.to_string()], |p| p.repos.clone());
    let unrecorded: Vec<(String, String)> = pairs.map(|p| p.repos.into_iter().zip(p.products).collect()).unwrap_or_default();
    let store = crate::store::Store::open(db).map_err(|e| e.to_string())?;
    store.prune_catalog(&keep).and_then(|()| store.add_unrecorded_repos(&unrecorded)).map_err(|e| e.to_string())
}

/// How many repositories a recording reads: the paired ones, whether or not each can be prepared just now.
fn paired_count(config: &Path, root: &Path) -> usize {
    crate::git::repos::paired(config, root).ok().flatten().map_or(1, |p| p.repos.len())
}

/// Wraps a runner: after a live run of any loop it records where every issue is, at most every `every` seconds,
/// so the stored line (and the workbench over it) follows what the loops do. A failed recording is logged and never fails the
/// run; a dry-run daemon records nothing.
pub struct RecordingRunner {
    inner: Arc<dyn Runner>,
    args: LoopArgs,
    mode: Mode,
    record: fn(&LoopArgs) -> Result<(), String>,
    now: fn() -> i64,
    last: std::sync::Mutex<Option<i64>>,
    /// The least time between two recordings.
    every: i64,
}

impl RecordingRunner {
    pub fn new(inner: Arc<dyn Runner>, args: LoopArgs, mode: Mode, record: fn(&LoopArgs) -> Result<(), String>, now: fn() -> i64) -> RecordingRunner {
        RecordingRunner { inner, args, mode, record, now, last: std::sync::Mutex::new(None), every: RECORD_EVERY_SECS }
    }

    /// Spaces recordings by `count` times [`RECORD_EVERY_SECS`], up to [`RECORD_EVERY_MAX_SECS`]. Each one reads every
    /// issue once per repository: below the cap the hourly calls to Linear and GitHub stay those of one repository.
    pub fn for_repositories(mut self, count: usize) -> RecordingRunner {
        self.every = RECORD_EVERY_SECS.saturating_mul(i64::try_from(count.max(1)).unwrap_or(i64::MAX)).min(RECORD_EVERY_MAX_SECS);
        self
    }
}

impl Runner for RecordingRunner {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        let outcome = self.inner.run(kind, wake);
        let looked = matches!(outcome, LoopOutcome::Ok { .. } | LoopOutcome::Errors { .. });
        if self.mode == Mode::Live && looked {
            let now = (self.now)();
            // The slot is taken before the recording, so two loops finishing together record once.
            let due = {
                let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
                let due = last.is_none_or(|at| now - at >= self.every);
                if due {
                    *last = Some(now);
                }
                due
            };
            if due && let Err(e) = (self.record)(&self.args) {
                eprintln!("kiln-runtime daemon: the decisions could not be recorded: {}", e.lines().next().unwrap_or_default());
            }
        }
        outcome
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The silent-source wiring

/// Wraps a runner: after a sweep-triggered run that really looked (finished, with or without errors) it feeds the
/// result to the silent-source check. A run a webhook caused does not count, and neither does one that never looked
/// (lock busy, refused): "found nothing" would clear a silent flag it knows nothing about. A store error is logged
/// and ignored: it never fails the run.
struct NotingRunner {
    inner: Arc<dyn Runner>,
    db_path: PathBuf,
    cfg: HooksConfig,
    started_at: i64,
    now: fn() -> i64,
}

impl Runner for NotingRunner {
    fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
        let outcome = self.inner.run(kind, wake);
        let looked = matches!(outcome, LoopOutcome::Ok { .. } | LoopOutcome::Errors { .. });
        // Ideate's proposals are not caused by a webhook, so its sweeps say nothing about whether deliveries stopped.
        if looked && kind != LoopKind::Ideate && matches!(wake.reason, Reason::Sweep | Reason::Start) {
            let noted = Store::open(&self.db_path).and_then(|store| {
                silent::note_sweep_result(&store, silent::outcome_found_changes(&outcome), (self.now)(), self.started_at, &self.cfg, &mut std::io::stderr())
            });
            if let Err(e) = noted {
                eprintln!("kiln-runtime daemon: the silent-source check hit a store error: {e}");
            }
        }
        outcome
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The assembly

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The receiver's settings beyond `[hooks]`: what it accepts comes from the project table.
pub struct HooksSetup {
    pub cfg: HooksConfig,
    pub repos: Vec<String>,
    pub linear_projects: Vec<String>,
}

/// Everything the daemon touches, so a test supplies fakes.
pub struct AssembleOpts {
    pub db_path: PathBuf,
    /// The loops that run (and are woken): no worker exists for another.
    pub kinds: Vec<LoopKind>,
    pub daemon: DaemonConfig,
    /// `None` when `[hooks]` is not configured: no receiver, no silent-source check.
    pub hooks: Option<HooksSetup>,
    pub runner: Arc<dyn Runner>,
    pub clock: Arc<dyn Clock>,
    pub now: fn() -> i64,
    /// Monotonic milliseconds, for the watchdog's deadlines.
    pub mono: fn() -> u64,
    /// What both the supervisor (0) and the watchdog (70) call to end the process.
    pub exit: Arc<dyn Fn(i32) + Send + Sync>,
    pub signals: fn() -> u32,
    pub version: String,
    pub pid: u32,
    pub log: Log,
    /// Called once at start-up, after the lock is taken and before any loop runs, when a loop that makes sandboxes is
    /// run; `None` for a dry run or without `[sandbox]`.
    pub infra: Option<Prepare>,
}

#[derive(Debug)]
pub enum StartError {
    /// Another daemon holds the lock; nothing was touched.
    AnotherDaemon,
    Other(String),
}

impl From<crate::store::StoreError> for StartError {
    fn from(e: crate::store::StoreError) -> Self {
        StartError::Other(e.to_string())
    }
}

/// A running daemon. The flags are distinct on purpose: `stop` (shared by the supervisor, workers and scheduler) is
/// set by shutdown, and `disarm` ends only the watchdog; shutdown never sets it, so a run that hangs while the
/// daemon drains is still killed.
pub struct Daemon {
    // What only `stop_and_join` and the tests read; the real daemon leaves through its supervisor or watchdog.
    #[cfg_attr(not(test), expect(dead_code))]
    stop: Arc<AtomicBool>,
    #[cfg_attr(not(test), expect(dead_code))]
    disarm: Arc<AtomicBool>,
    #[cfg_attr(not(test), expect(dead_code))]
    notify: Arc<Notify>,
    #[cfg_attr(not(test), expect(dead_code))]
    slots: Slots,
    #[cfg_attr(not(test), expect(dead_code))]
    receiver: Option<Receiver>,
    loops_running: usize,
    #[cfg_attr(not(test), expect(dead_code))]
    workers: Vec<JoinHandle<()>>,
    #[cfg_attr(not(test), expect(dead_code))]
    scheduler: JoinHandle<()>,
    #[cfg_attr(not(test), expect(dead_code))]
    watchdog: JoinHandle<()>,
    // The supervisor is never joined: it ends by calling `exit`, and a test's fake exit leaves it polling.
    _supervisor: JoinHandle<()>,
    _lock: crate::shared::lock::PassLock,
}

impl Daemon {
    /// Stops everything and waits for it: the receiver, the workers and the scheduler, then the watchdog (disarmed last,
    /// so it watches until the runs are gone). For tests and teardown; the real daemon leaves through its supervisor.
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify.notify();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        let _ = self.scheduler.join();
        drop(self.receiver.take());
        self.disarm.store(true, Ordering::SeqCst);
        let _ = self.watchdog.join();
    }
}

fn read_secrets(h: &HooksConfig) -> Result<Secrets, String> {
    match (read_secret_0600(&h.code_host_secret_file), read_secret_0600(&h.tracker_secret_file)) {
        (Ok(github), Ok(linear)) => Ok(Secrets { github, linear }),
        (g, l) => Err([g.err(), l.err()].into_iter().flatten().collect::<Vec<_>>().join("; ")),
    }
}

/// Starts the daemon, in this order: the daemon lock (a second daemon is refused before anything else is touched),
/// the store, the start-up requeue and purge (BEFORE the scheduler, so a dead predecessor's taken rows are requeued
/// once ahead of the start sweep), the start record, the held-lock warning, the sandboxes' infrastructure (`infra`, when a
/// loop that makes sandboxes runs; a failure is logged and each such pass tries again), the secrets, the receiver, the
/// scheduler, the workers, the watchdog and the supervisor. A secret that cannot be used stops the receiver only: the
/// loops run.
pub fn assemble(opts: AssembleOpts) -> Result<Daemon, StartError> {
    let AssembleOpts { db_path, kinds, daemon: cfg, hooks, runner, clock, now, mono, exit, signals, version, pid, log, infra } = opts;
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| StartError::Other(format!("{} cannot be created: {e}", parent.display())))?;
    }
    let Some(lock) = start::take_daemon_lock(&db_path).map_err(StartError::Other)? else {
        return Err(StartError::AnotherDaemon);
    };

    let started = now();
    let store = Store::open(&db_path)?;
    let requeued = store.requeue_taken_at_start(started)?;
    if requeued > 0 {
        log(&format!("{requeued} wake-up(s) a stopped daemon had taken run again, once"));
    }
    let retired = store.retire_unrun(&kinds, started)?;
    if retired > 0 {
        log(&format!("{retired} queued wake-up(s) of loops this daemon does not run were retired"));
    }
    store.purge_older_than(started.saturating_sub(KEEP_SECS))?;
    store.record_daemon_start(started, &version, pid)?;
    drop(store);

    let held = start::warn_held_locks(&db_path, &kinds).map_err(StartError::Other)?;
    for kind in held {
        log(&format!("the {} loop's lock is held by another process; its first runs are put back until it is free", kind.name()));
    }
    if let Some(prepare) = infra.filter(|_| kinds.iter().any(|k| makes_sandboxes(*k))) {
        match prepare() {
            Ok(()) => log("the sandboxes' infrastructure is ready"),
            Err(why) => log(&format!("the sandboxes' infrastructure is not ready: {why}; each pass that makes sandboxes tries again")),
        }
    }

    let window = Window { delay: i64::try_from(cfg.merge_window_secs).unwrap_or(i64::MAX), cap: i64::try_from(cfg.merge_window_cap_secs).unwrap_or(i64::MAX) };
    let notify = Arc::new(Notify::new());
    let mut runner = runner;
    let mut receiver = None;
    if let Some(h) = hooks {
        runner = Arc::new(NotingRunner { inner: runner, db_path: db_path.clone(), cfg: h.cfg.clone(), started_at: started, now });
        match read_secrets(&h.cfg) {
            Err(why) => log(&format!("the webhook receiver is not started: {why}; the loops still run on the sweep")),
            Ok(secrets) => {
                let accept = Accept { repos: h.repos, linear_projects: h.linear_projects, window, kinds: kinds.clone() };
                // The receiver's lines already name the daemon; the log adds its own prefix.
                let receiver_log = log.clone();
                let rx_log: receiver::LogFn = Arc::new(move |line| receiver_log(line.strip_prefix("kiln-runtime daemon: ").unwrap_or(&line)));
                match receiver::start(&h.cfg, secrets, &db_path, notify.clone(), clock.clone(), accept, rx_log) {
                    Ok(r) => {
                        log(&format!("the webhook receiver listens on {}", r.addr));
                        receiver = Some(r);
                    }
                    Err(why) => log(&format!("the webhook receiver is not started: {why}; the loops still run on the sweep")),
                }
            }
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let disarm = Arc::new(AtomicBool::new(false));
    let slots = new_slots();
    let inflight = InFlight::new();
    let scheduler = scheduler::spawn_scheduler(db_path.clone(), kinds.clone(), cfg.clone(), clock, notify.clone(), stop.clone());
    let workers = spawn_workers(db_path.clone(), &kinds, runner, cfg.clone(), notify.clone(), stop.clone(), slots.clone(), inflight.clone(), now, mono);
    let watchdog_exit = exit.clone();
    let watchdog =
        watchdog::spawn_watchdog(db_path, slots.clone(), cfg.deadlines.clone(), now, mono, disarm.clone(), Box::new(move |code| watchdog_exit(code)));
    let drained_inflight = inflight.clone();
    let supervisor_exit = exit;
    let supervisor = shutdown::spawn_supervisor(
        stop.clone(),
        notify.clone(),
        Duration::from_secs(cfg.grace_secs),
        Box::new(move |code| supervisor_exit(code)),
        signals,
        Arc::new(move || drained_inflight.count() == 0),
    );
    let loops_running = ALL.iter().filter(|k| kinds.contains(k)).count();
    Ok(Daemon { stop, disarm, notify, slots, receiver, loops_running, workers, scheduler, watchdog, _supervisor: supervisor, _lock: lock })
}

// ---------------------------------------------------------------------------------------------------------------
// status

/// "12s ago", "3m ago", "in 2m", "never".
fn when(t: Option<i64>, now: i64) -> String {
    let Some(t) = t else {
        return "never".to_string();
    };
    let secs = now.saturating_sub(t);
    let span = |s: i64| match s {
        0..=89 => format!("{s}s"),
        90..=5399 => format!("{}m", (s + 30) / 60),
        5400..=129_599 => format!("{}h", (s + 1800) / 3600),
        _ => format!("{}d", (s + 43_200) / 86_400),
    };
    if secs >= 0 { format!("{} ago", span(secs)) } else { format!("in {}", span(secs.saturating_neg())) }
}

/// The status as plain text. Times are relative to `now`.
pub fn render_status(s: &DaemonStatus, now: i64) -> String {
    let mut out = String::new();
    match s.started_at {
        Some(at) => {
            out.push_str(&format!("daemon: last started {}", when(Some(at), now)));
            if let Some(pid) = s.pid {
                out.push_str(&format!(", pid {pid}"));
            }
            if let Some(v) = &s.version {
                out.push_str(&format!(", version {v}"));
            }
            out.push('\n');
        }
        None => out.push_str("daemon: no start is recorded in this database\n"),
    }
    out.push_str("loops:\n");
    for l in &s.loops {
        let queued = s.queue_depth.iter().find(|(k, _)| *k == l.kind).map_or(0, |(_, n)| *n);
        out.push_str(&format!(
            "  {:<10} last run {} ({}), last sweep {}, queued {}",
            l.kind,
            when(l.last_run_ended.or(l.last_run_started), now),
            l.last_outcome.as_deref().unwrap_or("none"),
            when(l.last_sweep, now),
            queued
        ));
        if l.consecutive_timeouts > 0 || l.consecutive_panics > 0 {
            out.push_str(&format!(", {} timeout(s) and {} panic(s) in a row", l.consecutive_timeouts, l.consecutive_panics));
        }
        if let Some(until) = l.backoff_until.filter(|u| *u > now) {
            out.push_str(&format!(", backed off until {}", when(Some(until), now)));
        }
        out.push('\n');
    }
    out.push_str("webhook sources:\n");
    for src in &s.sources {
        out.push_str(&format!(
            "  {:<10} last delivery {}, {}",
            src.source,
            when(src.last_delivery, now),
            if src.silent { "silent as of the last sweep" } else { "not silent" }
        ));
        if let Some(w) = src.last_warned {
            out.push_str(&format!(", last warned {}", when(Some(w), now)));
        }
        out.push('\n');
    }
    out
}

/// What `daemon status` prints, and whether it succeeded. It only reads: a missing database is said and is no
/// failure; a database that cannot be read now (busy, or a journal from a crashed write the daemon has yet to
/// recover) is explained in one line and is.
pub fn status_text(db_path: &Path, now: i64) -> (String, bool) {
    if !db_path.is_file() {
        return (format!("no daemon database at {}\n", db_path.display()), true);
    }
    match Store::open_read_only(db_path).and_then(|store| read_status(&store)) {
        Ok(status) => (render_status(&status, now), true),
        Err(e) => (
            format!(
                "the daemon database at {} cannot be read now: {e} (it may be busy, or hold a journal from an interrupted write that the daemon recovers when it starts)\n",
                db_path.display()
            ),
            false,
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// check

/// The local checks and what is left for the person. Sends nothing anywhere: it reads files, tries to bind a loopback
/// port and drops it at once, and tries each existing loop lock once.
pub fn check_report(cfg: &Config) -> (String, bool) {
    let mut out = String::new();
    let mut failures = 0u32;
    let mut line = |out: &mut String, ok: bool, text: String| {
        if !ok {
            failures += 1;
        }
        out.push_str(&format!("{} {text}\n", if ok { "ok  " } else { "FAIL" }));
    };

    match cfg.daemon() {
        Ok(_) => line(&mut out, true, "[daemon] settings are valid".to_string()),
        Err(problems) => line(&mut out, false, format!("[daemon] has problems: {}", problems.join("; "))),
    }
    match cfg.sandbox() {
        Ok(Some(_)) => line(&mut out, true, "[sandbox] settings are valid".to_string()),
        Ok(None) => out.push_str("note [sandbox] is not configured: it is required while [implement], [intake] or [ideate] is enabled\n"),
        Err(problems) => line(&mut out, false, format!("[sandbox] has problems: {}", problems.join("; "))),
    }
    match cfg.hooks() {
        Err(problems) => line(&mut out, false, format!("[hooks] has problems: {}", problems.join("; "))),
        Ok(None) => out.push_str("note [hooks] is not configured: no receiver; the loops run on the sweep alone\n"),
        Ok(Some(h)) => {
            line(&mut out, true, format!("[hooks] settings are valid (public host {}, port {})", h.public_host, h.listen_port));
            for (name, path) in [("GitHub", &h.code_host_secret_file), ("Linear", &h.tracker_secret_file)] {
                match read_secret_0600(path) {
                    Ok(_) => line(&mut out, true, format!("{name} secret file {} is there, mode 0600, not empty", path.display())),
                    Err(why) => line(&mut out, false, why),
                }
            }
            if h.listen_port == 0 {
                out.push_str("note port 0 asks for any free port: not tried\n");
            } else {
                match TcpListener::bind(("127.0.0.1", h.listen_port)) {
                    Ok(listener) => {
                        drop(listener);
                        line(&mut out, true, format!("127.0.0.1:{} can be bound", h.listen_port));
                    }
                    Err(e) => {
                        line(&mut out, false, format!("127.0.0.1:{} cannot be bound: {e} (a running daemon holds it, or another program does)", h.listen_port))
                    }
                }
            }
        }
    }

    let eligibility = start::eligible_loops(cfg, false);
    for kind in ALL {
        match eligibility.skipped.iter().find(|(k, _)| *k == kind) {
            Some((_, reason)) => out.push_str(&format!("note the {} loop would not run: {reason}\n", kind.name())),
            None if eligibility.run.contains(&kind) => out.push_str(&format!("note the {} loop would run\n", kind.name())),
            // A loop that is off is not a candidate at all (only ideate can be), so neither list names it.
            None => out.push_str(&format!("note the {} loop would not run: [{}] enabled is not true\n", kind.name(), kind.name())),
        }
    }

    // A lock file that is not there is held by nobody, and `check` creates nothing.
    let existing: Vec<LoopKind> = ALL.into_iter().filter(|k| start::loop_lock_path(*k, &cfg.db_path).exists()).collect();
    match start::warn_held_locks(&cfg.db_path, &existing) {
        Ok(held) if held.is_empty() => out.push_str("note no loop lock is held right now\n"),
        Ok(held) => {
            let names: Vec<&str> = held.iter().map(|k| k.name()).collect();
            out.push_str(&format!(
                "note the lock of the {} loop is held by another process: the daemon's first runs of it would be put back until it is free\n",
                names.join(", ")
            ));
        }
        Err(why) => line(&mut out, false, why),
    }

    out.push_str("\nStill yours to do (this command sent nothing):\n");
    let host = match cfg.hooks() {
        Ok(Some(h)) => h.public_host.as_str(),
        _ => "<your hostname>",
    };
    let port = match cfg.hooks() {
        Ok(Some(h)) => h.listen_port.to_string(),
        _ => "<port>".to_string(),
    };
    out.push_str(&format!("  1. Cloudflare Tunnel: route the hostname {host} to http://127.0.0.1:{port}.\n"));
    out.push_str("  2. Create the two secret files, mode 0600 (chmod 600), each holding one random secret and nothing else.\n");
    out.push_str(&format!("  3. Register the GitHub webhook (the factory GitHub App): URL https://{host}/hooks/github, with the GitHub secret.\n"));
    out.push_str(&format!(
        "  4. Register the Linear webhook (issues and comments, the configured team): URL https://{host}/hooks/linear, with the Linear secret.\n"
    ));
    out.push_str(
        "  5. Install the launchd job (kiln.daemon.plist.example): unload each loop's old job, set enabled = true in its kiln.toml section, then load the daemon.\n",
    );

    if failures == 0 {
        out.push_str("\nAll local checks passed.\n");
    } else {
        out.push_str(&format!("\n{failures} local check(s) failed.\n"));
    }
    (out, failures == 0)
}

#[cfg(test)]
mod tests {
    use crate::shared::shell::Recorder as FakeShell;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI64, AtomicUsize};
    use std::time::Instant;

    use super::*;
    use crate::shared::lock;
    use crate::shared::testutil;
    use crate::store::{CatalogEntry, Store};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    type Script = Box<dyn Fn(LoopKind, &Wake) -> LoopOutcome + Send + Sync>;

    /// A runner that records every run and answers by a script.
    struct Recorder {
        runs: Mutex<Vec<(LoopKind, Wake)>>,
        script: Script,
    }

    impl Recorder {
        fn new(script: impl Fn(LoopKind, &Wake) -> LoopOutcome + Send + Sync + 'static) -> Arc<Recorder> {
            Arc::new(Recorder { runs: Mutex::new(Vec::new()), script: Box::new(script) })
        }
        fn ok() -> Arc<Recorder> {
            Recorder::new(|_, _| LoopOutcome::Ok { changed: false })
        }
        fn kinds(&self) -> Vec<LoopKind> {
            self.runs.lock().unwrap().iter().map(|(k, _)| *k).collect()
        }
        fn count(&self, kind: LoopKind) -> usize {
            self.kinds().iter().filter(|k| **k == kind).count()
        }
        fn reasons(&self, kind: LoopKind) -> Vec<Reason> {
            self.runs.lock().unwrap().iter().filter(|(k, _)| *k == kind).map(|(_, w)| w.reason).collect()
        }
    }

    impl Runner for Recorder {
        fn run(&self, kind: LoopKind, wake: &Wake) -> LoopOutcome {
            self.runs.lock().unwrap().push((kind, wake.clone()));
            (self.script)(kind, wake)
        }
    }

    fn no_signals() -> u32 {
        0
    }

    type Exits = Arc<Mutex<Vec<i32>>>;
    type Lines = Arc<Mutex<Vec<String>>>;

    struct Rig {
        dir: tempfile::TempDir,
        exits: Exits,
        lines: Lines,
    }

    impl Rig {
        fn new() -> Rig {
            Rig { dir: tempfile::tempdir().unwrap(), exits: Arc::default(), lines: Arc::default() }
        }
        fn db(&self) -> PathBuf {
            self.dir.path().join("state").join("kiln.db")
        }
        fn opts(&self, kinds: &[LoopKind], runner: Arc<dyn Runner>) -> AssembleOpts {
            let (exits, lines) = (self.exits.clone(), self.lines.clone());
            AssembleOpts {
                db_path: self.db(),
                kinds: kinds.to_vec(),
                daemon: DaemonConfig { grace_secs: 1, lock_retry_secs: 1, merge_window_secs: 1, merge_window_cap_secs: 1, ..DaemonConfig::default() },
                hooks: None,
                runner,
                clock: Arc::new(SystemClock::new()),
                now: real_now,
                mono: crate::daemon::worker::real_mono_ms,
                exit: Arc::new(move |code| exits.lock().unwrap().push(code)),
                signals: no_signals,
                version: "9.9.9".to_string(),
                pid: 4242,
                log: Arc::new(move |l| lines.lock().unwrap().push(l.to_string())),
                infra: None,
            }
        }
        fn log(&self) -> String {
            self.lines.lock().unwrap().join("\n")
        }
    }

    fn start(rig: &Rig, kinds: &[LoopKind], runner: Arc<dyn Runner>) -> Daemon {
        match assemble(rig.opts(kinds, runner)) {
            Ok(d) => d,
            Err(e) => panic!("the daemon did not start: {e:?}"),
        }
    }

    fn hooks_cfg(dir: &Path, github: &str, linear: &str) -> HooksConfig {
        HooksConfig {
            listen_port: 0,
            public_host: "hooks.example.com".into(),
            code_host_secret_file: dir.join(github),
            tracker_secret_file: dir.join(linear),
            tracker_org: "org".into(),
            default_branch: "main".into(),
            silent_secs: 0,
            capture: false,
        }
    }

    fn secret(dir: &Path, name: &str, mode: u32) {
        let path = dir.join(name);
        std::fs::write(&path, "s3cret\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn setup(h: HooksConfig) -> Option<HooksSetup> {
        Some(HooksSetup { cfg: h, repos: vec!["o/r".into()], linear_projects: vec!["p1".into()] })
    }

    // --- parsing

    #[test]
    fn decisions_are_recorded_after_a_live_run_at_most_every_five_minutes() {
        use std::sync::atomic::{AtomicI64, AtomicU32};
        static NOW: AtomicI64 = AtomicI64::new(1_000);
        static RECORDS: AtomicU32 = AtomicU32::new(0);
        struct Inner(LoopOutcome);
        impl Runner for Inner {
            fn run(&self, _: LoopKind, _: &Wake) -> LoopOutcome {
                self.0.clone()
            }
        }
        fn record(_: &LoopArgs) -> Result<(), String> {
            RECORDS.fetch_add(1, Ordering::SeqCst);
            Err("boom\nsecond line".into())
        }
        fn now() -> i64 {
            NOW.load(Ordering::SeqCst)
        }
        let args = LoopArgs { config: "c".into(), root: ".".into() };
        let wake = Wake { kind: LoopKind::Merge, project: None, issue: None, reason: Reason::Sweep };
        let live = RecordingRunner::new(Arc::new(Inner(LoopOutcome::Ok { changed: false })), args.clone(), Mode::Live, record, now);
        live.run(LoopKind::Merge, &wake);
        live.run(LoopKind::Deploy, &wake);
        assert_eq!(RECORDS.load(Ordering::SeqCst), 1, "a second run within five minutes records nothing");
        NOW.store(1_000 + RECORD_EVERY_SECS, Ordering::SeqCst);
        assert_eq!(live.run(LoopKind::Merge, &wake), LoopOutcome::Ok { changed: false }, "a failed recording never changes the outcome");
        assert_eq!(RECORDS.load(Ordering::SeqCst), 2);
        // A dry run, and a run that never looked, record nothing.
        let dry = RecordingRunner::new(Arc::new(Inner(LoopOutcome::Ok { changed: false })), args.clone(), Mode::DryRun, record, now);
        dry.run(LoopKind::Merge, &wake);
        let refused = RecordingRunner::new(Arc::new(Inner(LoopOutcome::Refused("no".into()))), args, Mode::Live, record, now);
        refused.run(LoopKind::Merge, &wake);
        assert_eq!(RECORDS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_three_subcommands_parse_and_require_a_config() {
        let run = parse(&v(&["daemon", "--config", "t.toml", "--root", "/r", "--dry-run"])).unwrap();
        assert_eq!(run, Cmd::Run { config: "t.toml".into(), root: "/r".into(), dry_run: true });
        assert_eq!(parse(&v(&["daemon", "--config", "t.toml"])).unwrap(), Cmd::Run { config: "t.toml".into(), root: ".".into(), dry_run: false });
        assert_eq!(parse(&v(&["daemon", "status", "--config", "t.toml"])).unwrap(), Cmd::Status { config: "t.toml".into(), root: ".".into() });
        assert_eq!(parse(&v(&["daemon", "check", "--config", "t.toml", "--root", "x"])).unwrap(), Cmd::Check { config: "t.toml".into(), root: "x".into() });
        for args in [&["daemon"][..], &["daemon", "status"], &["daemon", "check"], &["daemon", "--dry-run"]] {
            assert!(parse(&v(args)).unwrap_err().contains("--config is required"), "{args:?}");
        }
    }

    #[test]
    fn an_unknown_flag_or_word_is_refused_by_every_subcommand() {
        for args in [
            &["daemon", "--config", "t", "--bogus"][..],
            &["daemon", "status", "--config", "t", "--bogus"],
            &["daemon", "check", "--config", "t", "--bogus"],
            &["daemon", "status", "--config", "t", "--dry-run"],
            &["daemon", "check", "--config", "t", "--dry-run"],
            &["daemon", "restart", "--config", "t"],
            &["daemon", "--config"],
        ] {
            assert!(parse(&v(args)).is_err(), "{args:?}");
        }
        assert!(parse(&v(&["daemon", "restart", "--config", "t"])).unwrap_err().contains("unexpected argument restart"));
    }

    // --- assembly

    #[test]
    fn the_daemon_starts_without_hooks_and_the_sweep_runs() {
        let rig = Rig::new();
        let runner = Recorder::ok();
        let daemon = start(&rig, &[LoopKind::Merge, LoopKind::Deploy], runner.clone());
        assert!(daemon.receiver.is_none());
        wait_until("the start sweep to run both loops", || runner.count(LoopKind::Merge) == 1 && runner.count(LoopKind::Deploy) == 1);
        assert_eq!(runner.reasons(LoopKind::Merge), vec![Reason::Start]);
        let (text, ok) = status_text(&rig.db(), real_now());
        assert!(ok && text.contains("pid 4242") && text.contains("version 9.9.9"), "{text}");
        daemon.stop_and_join();
        assert!(rig.exits.lock().unwrap().is_empty(), "stopping is not an exit");
    }

    #[test]
    fn the_daemon_ensures_infrastructure_before_a_pass() {
        let events: Lines = Arc::default();
        let healthy = Arc::new(AtomicBool::new(true));
        let (seen, up) = (events.clone(), healthy.clone());
        let prepare: Prepare = Arc::new(move || {
            seen.lock().unwrap().push("ensure".to_string());
            if up.load(Ordering::SeqCst) { Ok(()) } else { Err("kiln-proxy does not answer".to_string()) }
        });
        let seen = events.clone();
        let inner = Recorder::new(move |kind, _| {
            seen.lock().unwrap().push(format!("run {}", kind.name()));
            LoopOutcome::Ok { changed: false }
        });
        let runner = Arc::new(InfraFirst { inner: inner.clone(), prepare: prepare.clone() });

        let rig = Rig::new();
        let mut opts = rig.opts(&[LoopKind::Implement], runner.clone());
        opts.infra = Some(prepare.clone());
        let daemon = assemble(opts).unwrap();
        wait_until("the start sweep to run the implement loop", || inner.count(LoopKind::Implement) == 1);
        daemon.stop_and_join();
        // Once at start-up, before any pass; then again right before the pass, which makes sandboxes.
        assert_eq!(*events.lock().unwrap(), ["ensure", "ensure", "run implement"]);

        // A loop that makes no sandbox runs without it.
        events.lock().unwrap().clear();
        let wake = |kind| Wake { kind, project: None, issue: None, reason: Reason::Manual };
        runner.run(LoopKind::Merge, &wake(LoopKind::Merge));
        runner.run(LoopKind::Deploy, &wake(LoopKind::Deploy));
        assert_eq!(*events.lock().unwrap(), ["run merge", "run deploy"]);

        // Infrastructure that cannot be made sure of: the pass is refused before it starts.
        healthy.store(false, Ordering::SeqCst);
        events.lock().unwrap().clear();
        for kind in [LoopKind::Intake, LoopKind::Plan, LoopKind::Implement, LoopKind::Ideate] {
            let outcome = runner.run(kind, &wake(kind));
            assert!(matches!(&outcome, LoopOutcome::Refused(m) if m.contains("kiln-proxy does not answer")), "{kind:?}: {outcome:?}");
        }
        assert_eq!(events.lock().unwrap().iter().filter(|e| e.starts_with("run")).count(), 0);

        // At start-up it is only told: the loops still start, and each pass tries again.
        let rig = Rig::new();
        let mut opts = rig.opts(&[LoopKind::Implement], runner.clone());
        opts.infra = Some(prepare.clone());
        let daemon = assemble(opts).unwrap();
        wait_until("the start sweep's refusal", || events.lock().unwrap().iter().filter(|e| *e == "ensure").count() >= 6);
        daemon.stop_and_join();
        assert!(rig.log().contains("the sandboxes' infrastructure is not ready: kiln-proxy does not answer"), "{}", rig.log());
        // A daemon that runs no loop that makes sandboxes does not ask at all.
        events.lock().unwrap().clear();
        let rig = Rig::new();
        let mut opts = rig.opts(&[LoopKind::Merge], Recorder::ok());
        opts.infra = Some(prepare);
        assemble(opts).unwrap().stop_and_join();
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn a_second_daemon_refuses_to_start() {
        let rig = Rig::new();
        let first = start(&rig, &[LoopKind::Merge], Recorder::ok());
        let mut second = rig.opts(&[LoopKind::Merge], Recorder::ok());
        second.pid = 999;
        assert!(matches!(assemble(second).err(), Some(StartError::AnotherDaemon)));
        let store = Store::open_read_only(&rig.db()).unwrap();
        assert_eq!(store.get_daemon_meta("pid").unwrap().as_deref(), Some("4242"), "the refused daemon touched the start record");
        first.stop_and_join();
    }

    #[test]
    fn a_missing_secret_file_stops_the_receiver_but_not_the_loops() {
        let rig = Rig::new();
        secret(rig.dir.path(), "linear", 0o600);
        let runner = Recorder::ok();
        let mut opts = rig.opts(&[LoopKind::Merge], runner.clone());
        opts.hooks = setup(hooks_cfg(rig.dir.path(), "no-github-secret", "linear"));
        let daemon = assemble(opts).expect("starts");
        assert!(daemon.receiver.is_none());
        wait_until("the sweep to run", || runner.count(LoopKind::Merge) == 1);
        let log = rig.log();
        assert!(log.contains("receiver is not started") && log.contains("no-github-secret") && log.contains("is missing"), "{log}");
        assert!(!log.contains("s3cret"));
        daemon.stop_and_join();
    }

    #[test]
    fn a_secret_file_with_the_wrong_mode_also_stops_the_receiver() {
        let rig = Rig::new();
        secret(rig.dir.path(), "github", 0o644);
        secret(rig.dir.path(), "linear", 0o600);
        let mut opts = rig.opts(&[LoopKind::Merge], Recorder::ok());
        opts.hooks = setup(hooks_cfg(rig.dir.path(), "github", "linear"));
        let daemon = assemble(opts).expect("starts");
        assert!(daemon.receiver.is_none());
        assert!(rig.log().contains("must be readable by its owner only"), "{}", rig.log());
        daemon.stop_and_join();
    }

    #[test]
    fn good_secrets_start_the_receiver_on_loopback() {
        let rig = Rig::new();
        secret(rig.dir.path(), "github", 0o600);
        secret(rig.dir.path(), "linear", 0o600);
        let mut opts = rig.opts(&[LoopKind::Merge], Recorder::ok());
        opts.hooks = setup(hooks_cfg(rig.dir.path(), "github", "linear"));
        let daemon = assemble(opts).expect("starts");
        assert!(daemon.receiver.as_ref().expect("receiver").addr.ip().is_loopback());
        daemon.stop_and_join();
    }

    #[test]
    fn a_disabled_loop_is_never_run_or_woken_outside_dry_run() {
        let rig = Rig::new();
        let mut cfg = testutil::config(vec![]);
        cfg.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 120, file_fix: true });
        let eligibility = start::eligible_loops(&cfg, false);
        assert_eq!(eligibility.run, vec![LoopKind::Deploy]);
        assert_eq!(eligibility.skipped.len(), 4);

        // A row left from when the merge loop was enabled: retired at start, never run.
        let store = Store::open(&rig.db()).unwrap();
        let wake = |kind| Wake { kind, project: None, issue: None, reason: Reason::Github };
        store.enqueue(wake(LoopKind::Merge), real_now(), Window { delay: 0, cap: 0 }).unwrap();
        let runner = Recorder::ok();
        let daemon = start(&rig, &eligibility.run, runner.clone());
        daemon.notify.notify();
        wait_until("the deploy loop to run", || runner.count(LoopKind::Deploy) == 1);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(runner.kinds(), vec![LoopKind::Deploy]);
        assert_eq!(store.unfinished_wakeups(LoopKind::Merge).unwrap(), 0, "no row is queued for a loop the daemon does not run");
        assert_eq!(store.unfinished_wakeups(LoopKind::Intake).unwrap(), 0, "the sweep never queued the disabled loops");
        daemon.stop_and_join();
    }

    #[test]
    fn rows_for_loops_not_run_are_retired_at_start() {
        let rig = Rig::new();
        let now = real_now();
        let w = Window { delay: 0, cap: 0 };
        let wake = |kind| Wake { kind, project: None, issue: None, reason: Reason::Manual };
        {
            let store = Store::open(&rig.db()).unwrap();
            store.enqueue(wake(LoopKind::Merge), now, w).unwrap(); // queued
            store.enqueue(wake(LoopKind::Intake), now, w).unwrap();
            assert!(store.take_due(LoopKind::Intake, now).unwrap().is_some()); // taken
            store.enqueue(wake(LoopKind::Deploy), now, w).unwrap(); // a loop that runs
        }
        let runner = Recorder::ok();
        let daemon = start(&rig, &[LoopKind::Deploy], runner.clone());
        assert!(rig.log().contains("2 queued wake-up(s) of loops this daemon does not run were retired"), "{}", rig.log());
        let store = Store::open_read_only(&rig.db()).unwrap();
        assert_eq!(store.unfinished_wakeups(LoopKind::Merge).unwrap(), 0);
        assert_eq!(store.unfinished_wakeups(LoopKind::Intake).unwrap(), 0);
        wait_until("the deploy row to run", || runner.count(LoopKind::Deploy) >= 1);
        assert_eq!(runner.reasons(LoopKind::Deploy)[0], Reason::Manual, "the running loop's own row was kept");
        daemon.stop_and_join();
    }

    /// Counts the runs it is given, answering `Ok`.
    struct Count(std::sync::atomic::AtomicU32);
    impl Runner for Count {
        fn run(&self, _: LoopKind, _: &Wake) -> LoopOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            LoopOutcome::Ok { changed: true }
        }
    }

    fn gated(db: &Path, now: fn() -> i64) -> (Arc<Count>, IdeateInterval) {
        let count = Arc::new(Count(std::sync::atomic::AtomicU32::new(0)));
        (count.clone(), IdeateInterval { inner: count, db_path: db.to_path_buf(), interval_hours: 24, now })
    }

    fn wake_of(kind: LoopKind, reason: Reason) -> Wake {
        Wake { kind, project: None, issue: None, reason }
    }

    #[test]
    fn the_daemon_runs_ideate_on_a_sweep_when_due_and_not_before_the_interval() {
        fn at_start() -> i64 {
            1_000_000
        }
        fn within() -> i64 {
            1_000_000 + 24 * 3600 - 1
        }
        fn after() -> i64 {
            1_000_000 + 24 * 3600
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        let store = Store::open(&db).unwrap();
        for reason in [Reason::Sweep, Reason::Start] {
            let (count, gate) = gated(&db, at_start);
            gate.run(LoopKind::Ideate, &wake_of(LoopKind::Ideate, reason));
            assert_eq!(count.0.load(Ordering::SeqCst), 1, "no pass has ever run: due ({reason:?})");
        }
        store
            .record_ideate_pass(&crate::store::IdeatePass {
                started_at: 999_000,
                ended_at: 1_000_000,
                product: "A".into(),
                proposed: 1,
                dropped: 0,
                stopped_on: None,
            })
            .unwrap();
        let (count, gate) = gated(&db, within);
        assert_eq!(gate.run(LoopKind::Ideate, &wake_of(LoopKind::Ideate, Reason::Sweep)), LoopOutcome::Ok { changed: false });
        assert_eq!(count.0.load(Ordering::SeqCst), 0, "a sweep inside the interval does not run it");
        let (count, gate) = gated(&db, after);
        gate.run(LoopKind::Ideate, &wake_of(LoopKind::Ideate, Reason::Sweep));
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        gate.run(LoopKind::Merge, &wake_of(LoopKind::Merge, Reason::Sweep));
        assert_eq!(count.0.load(Ordering::SeqCst), 2, "other loops are never gated");
    }

    #[test]
    fn a_manual_wake_runs_it_regardless_of_the_interval() {
        fn now() -> i64 {
            1_000_001
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        Store::open(&db)
            .unwrap()
            .record_ideate_pass(&crate::store::IdeatePass {
                started_at: 1,
                ended_at: 1_000_000,
                product: "A".into(),
                proposed: 0,
                dropped: 0,
                stopped_on: None,
            })
            .unwrap();
        let (count, gate) = gated(&db, now);
        gate.run(LoopKind::Ideate, &wake_of(LoopKind::Ideate, Reason::Manual));
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dry_run_runs_every_loop_dry_enabled_or_not() {
        use std::cell::RefCell;
        thread_local! {
            static CALLS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        }
        fn note(what: String) {
            CALLS.with(|c| c.borrow_mut().push(what));
        }
        fn deploy(_: &LoopArgs, m: Mode, apply: bool, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("deploy {m:?} apply={apply}"));
            LoopOutcome::Ok { changed: false }
        }
        fn merge(_: &LoopArgs, m: Mode, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("merge {m:?}"));
            LoopOutcome::Ok { changed: false }
        }
        fn intake(_: &LoopArgs, m: Mode, r: &Restrict, max: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("intake {m:?} {:?} {:?} {max:?}", r.project, r.issue));
            LoopOutcome::Ok { changed: false }
        }
        fn plan(_: &LoopArgs, m: Mode, r: &Restrict, max: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("plan {m:?} {:?} {:?} {max:?}", r.project, r.issue));
            LoopOutcome::Ok { changed: false }
        }
        fn implement(_: &LoopArgs, m: Mode, r: &Restrict, max: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("implement {m:?} {:?} {:?} {max:?}", r.project, r.issue));
            LoopOutcome::Refused("owner says no\nsecond line".to_string())
        }
        fn ideate(_: &LoopArgs, m: Mode, max: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
            note(format!("ideate {m:?} {max:?}"));
            LoopOutcome::Ok { changed: false }
        }
        let fakes = Loops { deploy, merge, intake, plan, implement, ideate };
        let args = LoopArgs { config: "c.toml".into(), root: ".".into() };
        let wake = |kind| Wake { kind, project: Some("p1".into()), issue: Some("CLM-7".into()), reason: Reason::Linear };

        // With no loop enabled, a dry run still makes all five eligible.
        let run = start::eligible_loops(&testutil::config(vec![]), true).run;
        assert_eq!(run, ALL[..5].to_vec(), "ideate is not scheduled while it is off");

        let dry = RealRunner { args: args.clone(), mode: Mode::DryRun, loops: fakes };
        for kind in &run {
            dry.run(*kind, &wake(*kind));
        }
        let live = RealRunner { args, mode: Mode::Live, loops: fakes };
        live.run(LoopKind::Deploy, &wake(LoopKind::Deploy));
        live.run(LoopKind::Intake, &Wake { kind: LoopKind::Intake, project: None, issue: None, reason: Reason::Sweep });
        let calls = CALLS.with(|c| c.borrow().clone());
        assert_eq!(
            calls,
            [
                "deploy DryRun apply=false",
                "merge DryRun",
                "implement DryRun Some(\"p1\") Some(\"CLM-7\") None",
                "intake DryRun Some(\"p1\") Some(\"CLM-7\") None",
                "plan DryRun Some(\"p1\") Some(\"CLM-7\") None",
                "deploy Live apply=true",
                "intake Live None None None",
            ]
        );

        // And the assembled daemon wakes all four.
        let rig = Rig::new();
        let runner = Recorder::ok();
        let daemon = start(&rig, &run, runner.clone());
        wait_until("every loop to run", || ALL[..4].iter().all(|k| runner.count(*k) == 1));
        daemon.stop_and_join();
    }

    #[test]
    fn daemon_and_a_running_once_command_never_run_a_loop_twice() {
        let rig = Rig::new();
        std::fs::create_dir_all(rig.db().parent().unwrap()).unwrap();
        let db = rig.db();
        // A `kiln-runtime merge once` is running: it holds the loop's lock.
        let held = lock::try_lock(&start::loop_lock_path(LoopKind::Merge, &db)).unwrap().unwrap();
        // The daemon's runner takes the same lock the loop takes, and answers LockBusy while it is held.
        let ran = Arc::new(AtomicUsize::new(0));
        let tried = Arc::new(AtomicUsize::new(0));
        let (r2, t2, db2) = (ran.clone(), tried.clone(), db.clone());
        let runner = Recorder::new(move |kind, _| {
            t2.fetch_add(1, Ordering::SeqCst);
            match lock::try_lock(&start::loop_lock_path(kind, &db2)) {
                Ok(Some(_pass)) => {
                    r2.fetch_add(1, Ordering::SeqCst);
                    LoopOutcome::Ok { changed: false }
                }
                _ => LoopOutcome::LockBusy,
            }
        });
        let daemon = start(&rig, &[LoopKind::Merge], runner);
        assert!(rig.log().contains("merge loop's lock is held"), "{}", rig.log());
        wait_until("the first busy answer", || tried.load(Ordering::SeqCst) >= 1);
        assert_eq!(ran.load(Ordering::SeqCst), 0, "the daemon ran the loop beside the once command");
        let store = Store::open_read_only(&db).unwrap();
        assert_eq!(store.unfinished_wakeups(LoopKind::Merge).unwrap(), 1, "the wake-up was put back, not dropped");
        drop(held);
        wait_until("the loop to run once the lock is free", || ran.load(Ordering::SeqCst) >= 1);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(ran.load(Ordering::SeqCst), 1, "it ran exactly once");
        wait_until("the row to finish", || store.unfinished_wakeups(LoopKind::Merge).unwrap() == 0);
        daemon.stop_and_join();
    }

    #[test]
    fn the_assembly_requeues_taken_rows_before_the_start_sweep() {
        let rig = Rig::new();
        let now = real_now();
        let w = Window { delay: 0, cap: 0 };
        {
            // Two rows a killed daemon had taken: one for a project (older), one whole-loop.
            let store = Store::open(&rig.db()).unwrap();
            let wake = |project: Option<&str>| Wake { kind: LoopKind::Intake, project: project.map(String::from), issue: None, reason: Reason::Manual };
            store.enqueue(wake(Some("p1")), now - 200, w).unwrap();
            assert!(store.take_due(LoopKind::Intake, now).unwrap().is_some());
            store.enqueue(wake(None), now - 100, w).unwrap();
            assert!(store.take_due(LoopKind::Intake, now).unwrap().is_some());
            assert_eq!(store.unfinished_wakeups(LoopKind::Intake).unwrap(), 2, "both left taken");
        }
        // Held in its first run, the worker leaves the other row queued while the start sweep arrives.
        let gate = Arc::new(AtomicBool::new(false));
        let g2 = gate.clone();
        let runner = Recorder::new(move |_, _| {
            while !g2.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            LoopOutcome::Ok { changed: false }
        });
        let daemon = start(&rig, &[LoopKind::Intake], runner.clone());
        assert!(rig.log().contains("2 wake-up(s) a stopped daemon had taken run again, once"), "{}", rig.log());
        let store = Store::open(&rig.db()).unwrap();
        wait_until("the start sweep", || store.last_sweep(LoopKind::Intake).unwrap().is_some());
        gate.store(true, Ordering::SeqCst);
        wait_until("both requeued rows to run", || runner.count(LoopKind::Intake) >= 2);
        std::thread::sleep(Duration::from_millis(1500));
        // Requeued first, the whole-loop row is still queued when the start sweep arrives, and the sweep merges into
        // it: two runs, the rows' own. Were the sweep first, it would be a third row beside the requeued one.
        assert_eq!(runner.reasons(LoopKind::Intake), vec![Reason::Manual, Reason::Manual]);
        let projects: Vec<Option<String>> = runner.runs.lock().unwrap().iter().map(|(_, w)| w.project.clone()).collect();
        assert_eq!(projects, vec![Some("p1".to_string()), None]);
        assert_eq!(store.unfinished_wakeups(LoopKind::Intake).unwrap(), 0);
        daemon.stop_and_join();
    }

    #[test]
    fn the_watchdog_still_fires_after_the_shutdown_flag_is_set() {
        let rig = Rig::new();
        // A monotonic fake ten hours on: a run that began at 0 is far past any deadline.
        fn ten_hours_on() -> u64 {
            36_000_000
        }
        let mut opts = rig.opts(&[LoopKind::Deploy], Recorder::ok());
        opts.mono = ten_hours_on;
        let daemon = match assemble(opts) {
            Ok(d) => d,
            Err(e) => panic!("the daemon did not start: {e:?}"),
        };
        // A run that began at the epoch: far past any deadline.
        daemon.slots.lock().unwrap()[crate::daemon::worker::slot(LoopKind::Deploy)] =
            Some(crate::daemon::worker::Running { kind: LoopKind::Deploy, started: 0, started_mono: 0 });
        // What the supervisor does on the first signal: set the shutdown flag.
        daemon.stop.store(true, Ordering::SeqCst);
        daemon.notify.notify();
        assert!(!daemon.disarm.load(Ordering::SeqCst), "shutdown must not disarm the watchdog");
        wait_until("the watchdog to exit with 70", || rig.exits.lock().unwrap().contains(&watchdog::EXIT_DEADLINE));
        assert_eq!(*rig.exits.lock().unwrap(), vec![70]);
        daemon.stop_and_join();
    }

    #[test]
    fn silent_source_note_is_fed_from_sweep_passes_only() {
        static TICKS: AtomicI64 = AtomicI64::new(0);
        static BASE: OnceLock<i64> = OnceLock::new();
        // Every reading is later than the one before, so a run always ends after the daemon started.
        fn ticking() -> i64 {
            BASE.get_or_init(real_now) + TICKS.fetch_add(1, Ordering::SeqCst)
        }
        let rig = Rig::new();
        let found = Arc::new(AtomicBool::new(false));
        let f2 = found.clone();
        let runner = Recorder::new(move |_, _| LoopOutcome::Ok { changed: f2.load(Ordering::SeqCst) });
        let mut opts = rig.opts(&[LoopKind::Merge], runner.clone());
        opts.now = ticking;
        opts.hooks = setup(hooks_cfg(rig.dir.path(), "missing-g", "missing-l"));
        let daemon = assemble(opts).expect("starts");
        let silent_of = || {
            let store = Store::open_read_only(&rig.db()).unwrap();
            let s = read_status(&store).unwrap();
            s.sources.iter().map(|x| x.silent).collect::<Vec<_>>()
        };
        // The start sweep found nothing: not silent.
        wait_until("the start sweep", || runner.count(LoopKind::Merge) == 1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(silent_of(), [false, false]);

        // A webhook-caused run that found changes does not count.
        found.store(true, Ordering::SeqCst);
        let store = Store::open(&rig.db()).unwrap();
        let wake = |reason| Wake { kind: LoopKind::Merge, project: None, issue: None, reason };
        store.enqueue(wake(Reason::Github), ticking(), Window { delay: 0, cap: 0 }).unwrap();
        daemon.notify.notify();
        wait_until("the webhook run", || runner.count(LoopKind::Merge) == 2);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(silent_of(), [false, false], "a webhook-triggered run fed the silent-source check");

        // A sweep run that found changes does.
        store.enqueue(wake(Reason::Sweep), ticking(), Window { delay: 0, cap: 0 }).unwrap();
        daemon.notify.notify();
        wait_until("the source to be silent", || silent_of() == [true, true]);
        daemon.stop_and_join();
    }

    // --- the process-wide hook

    /// Runs `body` in a child copy of this test binary (it replaces the process's panic hook).
    fn in_own_process(name: &str, expect_panic_line: bool, body: impl FnOnce()) {
        const CHILD: &str = "KILN_TEST_DAEMON_CMD_OWN_PROCESS";
        if std::env::var_os(CHILD).is_some() {
            body();
            return;
        }
        let path = format!("daemon::cmd::tests::{name}");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([path.as_str(), "--exact", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "child test {path} did not pass:\n{text}");
        assert!(!expect_panic_line || text.contains("panic in thread"), "the daemon's hook line is missing:\n{text}");
        assert!(!text.contains("TOKEN-IN-THE-PAYLOAD"), "the panic payload reached stderr:\n{text}");
    }

    #[test]
    fn the_daemons_handlers_replace_the_default_panic_hook() {
        in_own_process("the_daemons_handlers_replace_the_default_panic_hook", true, || {
            install_process_handlers();
            let result = std::thread::Builder::new().name("worker-x".into()).spawn(|| panic!("TOKEN-IN-THE-PAYLOAD {}", 1)).unwrap().join();
            assert!(result.is_err());
        });
    }

    #[test]
    fn the_runner_does_not_reinstall_handlers_after_a_run() {
        in_own_process("the_runner_does_not_reinstall_handlers_after_a_run", false, || {
            fn merge(_: &LoopArgs, _: Mode, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
                // What every live pass does when it starts.
                crate::sandbox::install_signal_handlers();
                LoopOutcome::Ok { changed: false }
            }
            fn other(_: &LoopArgs, _: Mode, _: &Restrict, _: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
                LoopOutcome::Ok { changed: false }
            }
            fn deploy(_: &LoopArgs, _: Mode, _: bool, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
                LoopOutcome::Ok { changed: false }
            }
            fn ideate(_: &LoopArgs, _: Mode, _: Option<u32>, _: &mut dyn Write, _: &mut dyn Write) -> LoopOutcome {
                LoopOutcome::Ok { changed: false }
            }
            install_process_handlers();
            let runner = RealRunner {
                args: LoopArgs { config: "c".into(), root: ".".into() },
                mode: Mode::Live,
                loops: Loops { deploy, merge, intake: other, plan: other, implement: other, ideate },
            };
            let wake = Wake { kind: LoopKind::Merge, project: None, issue: None, reason: Reason::Sweep };
            runner.run(LoopKind::Merge, &wake);
            // SAFETY: raise(3) to this process, whose handler only increments an atomic.
            unsafe { libc::raise(libc::SIGTERM) };
            assert_eq!(shutdown::signals(), 1, "the daemon's handler no longer owns SIGTERM");
            assert!(!crate::sandbox::interrupted());
        });
    }

    // --- status

    #[test]
    fn status_prints_the_loops_and_sources() {
        let rig = Rig::new();
        let now = real_now();
        {
            let store = Store::open(&rig.db()).unwrap();
            store.record_daemon_start(now - 7200, "1.2.3", 77).unwrap();
            store.record_sweep(LoopKind::Merge, now - 30).unwrap();
            store.touch_hook_source(kiln_core::hooks::Source::Github, now - 300).unwrap();
            store.set_hook_source_silence(kiln_core::hooks::Source::Linear, true, Some(now - 60)).unwrap();
            store.enqueue(Wake { kind: LoopKind::Deploy, project: None, issue: None, reason: Reason::Sweep }, now, Window { delay: 0, cap: 0 }).unwrap();
        }
        let (text, ok) = status_text(&rig.db(), now);
        assert!(ok, "{text}");
        for want in [
            "last started 2h ago, pid 77, version 1.2.3",
            "deploy",
            "merge",
            "intake",
            "implement",
            "last sweep 30s ago",
            "queued 1",
            "github",
            "last delivery 5m ago, not silent",
            "linear",
            "silent as of the last sweep",
            "last warned 60s ago",
        ] {
            assert!(text.contains(want), "{want:?} missing from:\n{text}");
        }
    }

    #[test]
    fn status_says_so_when_no_daemon_ever_started() {
        let rig = Rig::new();
        drop(Store::open(&rig.db()).unwrap());
        let (text, ok) = status_text(&rig.db(), real_now());
        assert!(ok && text.contains("no start is recorded"), "{text}");
    }

    #[test]
    fn status_on_a_missing_database_prints_a_clear_line_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("not-yet").join("kiln.db");
        let (text, ok) = status_text(&db, 0);
        assert!(ok);
        assert_eq!(text, format!("no daemon database at {}\n", db.display()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "status created something");
    }

    #[test]
    fn status_on_an_unreadable_database_is_one_explained_line_and_exit_1() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        std::fs::write(&db, "this is not a database, only a file with some text in it, long enough to be read as a header").unwrap();
        let (text, ok) = status_text(&db, 0);
        assert!(!ok);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("cannot be read now"), "{text}");
    }

    fn project(id: &str) -> crate::config::ProjectConfig {
        crate::config::ProjectConfig { name: id.to_uppercase(), tracker_project_id: id.to_string(), team: "T".to_string(), paused: false }
    }

    #[test]
    fn the_projects_of_every_repository_are_united_without_repeats_in_first_seen_order() {
        let (a, b) = (testutil::config(vec![project("p2"), project("p1")]), testutil::config(vec![project("p1"), project("p3")]));
        assert_eq!(union_projects(&[a.clone(), b]), ["p2", "p1", "p3"]);
        assert_eq!(union_projects(&[a]), ["p2", "p1"]);
        assert!(union_projects(&[]).is_empty());
    }

    fn loaded_cfg(repo: &str) -> (PathBuf, Config) {
        let mut cfg = testutil::config(vec![]);
        cfg.repo = repo.to_string();
        cfg.workspace = Some(crate::config::WorkspaceConfig { dir: PathBuf::from("/w") });
        (PathBuf::from(format!("/w/{repo}/main")), cfg)
    }

    #[test]
    fn a_repository_that_did_not_load_fails_the_report_and_is_named() {
        let loaded = Loaded { ok: vec![loaded_cfg("o/b")], failed: vec![("o/a".into(), "clone of o/a failed: no such repository".into())] };
        let (text, ok) = render_repos(&loaded, |_, _| ("ok   fine\n".to_string(), true));
        assert!(!ok, "{text}");
        assert!(text.contains("== o/b ==\nok   fine\n"), "{text}");
        let fail: Vec<&str> = text.lines().filter(|l| l.starts_with("FAIL")).collect();
        assert_eq!(fail.len(), 1, "{text}");
        assert!(fail[0].contains("o/a") && fail[0].contains("no such repository"), "{text}");
    }

    #[test]
    fn every_repository_loaded_is_the_reports_own_verdict_and_text() {
        let loaded = Loaded { ok: vec![loaded_cfg("o/a"), loaded_cfg("o/b")], failed: vec![] };
        let (text, ok) = render_repos(&loaded, |_, _| ("ok   fine\n".to_string(), true));
        assert!(ok);
        assert_eq!(text, "== o/a ==\nok   fine\n== o/b ==\nok   fine\n");
    }

    #[test]
    fn without_a_workspace_the_report_is_byte_for_byte_the_reports_own() {
        let cfg = testutil::config(vec![]);
        let loaded = Loaded { ok: vec![(PathBuf::from("/r"), cfg)], failed: vec![] };
        assert_eq!(render_repos(&loaded, |_, _| ("a\nb\n".to_string(), true)), ("a\nb\n".to_string(), true));
        assert_eq!(render_repos(&loaded, |_, _| ("a\n".to_string(), false)), ("a\n".to_string(), false));
    }

    #[test]
    fn a_root_that_cannot_be_loaded_is_reported_with_its_first_line() {
        let roots = ["/w/a/main", "/w/b/main"].map(|r| LoopArgs { config: "t.toml".into(), root: r.into() });
        let loader = |root: &Path, _: &Path| {
            if root.ends_with("a/main") { Err("boom\nsecond".to_string()) } else { Ok(testutil::config(vec![project("p1")])) }
        };
        let (got, failed) = load_each_failed(&roots, &loader, &mut Vec::new()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(failed, [(PathBuf::from("/w/a/main"), "boom".to_string())]);
    }

    #[test]
    fn one_repository_that_cannot_be_loaded_is_said_and_the_others_still_serve() {
        let roots = ["/w/a/main", "/w/b/main"].map(|r| LoopArgs { config: "t.toml".into(), root: r.into() });
        let loader = |root: &Path, _: &Path| {
            if root.ends_with("a/main") { Err("boom".to_string()) } else { Ok(testutil::config(vec![project("p1")])) }
        };
        let mut err = Vec::new();
        let got = load_each(&roots, &loader, &mut err).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, Path::new("/w/b/main"));
        let said = String::from_utf8(err).unwrap();
        assert!(said.contains("/w/a/main") && said.contains("boom"), "{said}");
        let none = |_: &Path, _: &Path| Err::<Config, String>("boom".to_string());
        assert!(load_each(&roots, &none, &mut Vec::new()).unwrap_err().contains("boom"));
        assert_eq!(load_each(&roots[..1], &none, &mut Vec::new()).unwrap_err(), "boom", "one root: the error as it is");
    }

    // --- check

    fn check_cfg(dir: &Path, hooks: Option<HooksConfig>) -> Config {
        let mut cfg = testutil::config(vec![]);
        cfg.db_path = dir.join("state").join("kiln.db");
        cfg.hooks = Ok(hooks);
        cfg.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 120, file_fix: true });
        cfg
    }

    #[test]
    fn check_reports_what_the_person_still_has_to_do() {
        let dir = tempfile::tempdir().unwrap();
        secret(dir.path(), "github", 0o600);
        secret(dir.path(), "linear", 0o600);
        let cfg = check_cfg(dir.path(), Some(hooks_cfg(dir.path(), "github", "linear")));
        let (text, ok) = check_report(&cfg);
        assert!(ok, "{text}");
        for want in [
            "Cloudflare Tunnel",
            "hooks.example.com",
            "mode 0600",
            "GitHub webhook",
            "https://hooks.example.com/hooks/github",
            "Linear webhook",
            "https://hooks.example.com/hooks/linear",
            "launchd",
            "the deploy loop would run",
            "the merge loop would not run",
            "All local checks passed",
        ] {
            assert!(text.contains(want), "{want:?} missing from:\n{text}");
        }
        assert!(!text.contains("owners.json"), "Kiln reads no owner file:\n{text}");
        assert!(!text.contains("s3cret"));
        assert!(!cfg.db_path.parent().unwrap().exists(), "check created the database folder or a lock");
    }

    #[test]
    fn check_says_a_loop_that_is_off_would_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = check_cfg(dir.path(), None);
        cfg.ideate = Ok(crate::config::IdeateConfig { enabled: false, max_open: 5, interval_hours: 24, proposed_state: "Proposed".into() });
        let (text, _) = check_report(&cfg);
        assert!(text.contains("note the ideate loop would not run: [ideate] enabled is not true"), "{text}");
        assert!(!text.contains("the ideate loop would run"), "{text}");
        cfg.ideate = Ok(crate::config::IdeateConfig { enabled: true, max_open: 5, interval_hours: 24, proposed_state: "Proposed".into() });
        assert!(check_report(&cfg).0.contains("note the ideate loop would run"));
    }

    #[test]
    fn check_fails_on_a_bad_secret_and_a_taken_port() {
        let dir = tempfile::tempdir().unwrap();
        secret(dir.path(), "github", 0o640);
        let taken = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut hooks = hooks_cfg(dir.path(), "github", "missing-linear");
        hooks.listen_port = taken.local_addr().unwrap().port();
        let cfg = check_cfg(dir.path(), Some(hooks));
        let (text, ok) = check_report(&cfg);
        assert!(!ok);
        for want in ["must be readable by its owner only", "is missing", "cannot be bound", "3 local check(s) failed", "Cloudflare Tunnel"] {
            assert!(text.contains(want), "{want:?} missing from:\n{text}");
        }
    }

    #[test]
    fn check_names_a_held_loop_lock_without_failing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = check_cfg(dir.path(), None);
        std::fs::create_dir_all(cfg.db_path.parent().unwrap()).unwrap();
        let _held = lock::try_lock(&start::loop_lock_path(LoopKind::Deploy, &cfg.db_path)).unwrap().unwrap();
        let (text, ok) = check_report(&cfg);
        assert!(ok, "{text}");
        assert!(text.contains("the lock of the deploy loop is held"), "{text}");
        assert!(text.contains("[hooks] is not configured"), "{text}");
    }

    #[test]
    fn check_reports_bad_sections() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = check_cfg(dir.path(), None);
        cfg.daemon = Err(vec!["daemon.colour is not a setting".into()]);
        cfg.hooks = Err(vec!["hooks.public_host is missing".into()]);
        let (text, ok) = check_report(&cfg);
        assert!(!ok && text.contains("daemon.colour is not a setting") && text.contains("hooks.public_host is missing"), "{text}");
        assert!(sections(&cfg).unwrap_err().contains("[daemon] has problems"));
    }

    #[test]
    fn check_reports_the_sandbox_section() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = check_cfg(dir.path(), None);
        cfg.sandbox = Ok(None);
        let (text, ok) = check_report(&cfg);
        assert!(ok && text.contains("note [sandbox] is not configured"), "{text}");
        // As the configuration is read: missing while a loop needs it, or with a bad key.
        cfg.sandbox = Err(vec!["[sandbox] is missing: it is required".into(), "sandbox.colour is not a setting".into()]);
        let (text, ok) = check_report(&cfg);
        assert!(!ok && text.contains("FAIL [sandbox] has problems: [sandbox] is missing: it is required; sandbox.colour is not a setting"), "{text}");
    }

    #[test]
    fn the_launchd_example_waits_longer_than_the_grace_period_before_it_kills() {
        let plist = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/kiln.daemon.plist.example")).unwrap();
        let after = plist.split("<key>ExitTimeOut</key>").nth(1).expect("the plist sets ExitTimeOut");
        let secs: u64 = after.split("<integer>").nth(1).and_then(|r| r.split("</integer>").next()).and_then(|n| n.trim().parse().ok()).expect("an integer");
        assert!(secs > DaemonConfig::default().grace_secs, "launchd would SIGKILL the daemon before its grace period ends");
    }

    #[test]
    fn the_age_of_a_time_is_said_in_one_unit() {
        assert_eq!(when(None, 100), "never");
        assert_eq!(when(Some(100), 100), "0s ago");
        assert_eq!(when(Some(0), 89), "89s ago");
        assert_eq!(when(Some(0), 90), "2m ago");
        assert_eq!(when(Some(0), 7200), "2h ago");
        assert_eq!(when(Some(0), 3 * 86_400), "3d ago");
        assert_eq!(when(Some(190), 100), "in 2m");
        assert_eq!(when(Some(160), 100), "in 60s");
    }

    /// A `[workspace]` of two repositories under `dir`; neither is cloned yet, so each asks `git` to clone it.
    fn two_repositories(dir: &Path) -> LoopArgs {
        let toml = dir.join("kiln.toml");
        let text = format!(
            "[workspace]\ndir = {:?}\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/one\"\n[[products.repos]]\nrepo = \"o/two\"\n",
            dir.join("ws")
        );
        std::fs::write(&toml, text).unwrap();
        LoopArgs { config: toml, root: dir.into() }
    }

    #[test]
    fn every_paired_repository_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let shell = FakeShell::new(vec![FakeShell::ok(""), FakeShell::ok("")]);
        let mut recorded = Vec::new();
        let result = record_each(&two_repositories(dir.path()), &shell, &mut Vec::new(), &mut |a| {
            recorded.push(a.root.clone());
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(recorded, [dir.path().join("ws/o/one/main"), dir.path().join("ws/o/two/main")]);
    }

    #[test]
    fn a_repository_that_cannot_be_recorded_does_not_stop_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let shell = FakeShell::new(vec![FakeShell::ok(""), FakeShell::ok("")]);
        let mut tried = 0;
        let result = record_each(&two_repositories(dir.path()), &shell, &mut Vec::new(), &mut |_| {
            tried += 1;
            if tried == 1 { Err("Linear is down\nand more".to_string()) } else { Ok(()) }
        });
        assert_eq!(tried, 2);
        let message = result.unwrap_err();
        assert_eq!(message, format!("{}: Linear is down", dir.path().join("ws/o/one/main").display()));
    }

    #[test]
    fn without_a_workspace_the_root_given_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("kiln.toml");
        std::fs::write(&toml, "").unwrap();
        let args = LoopArgs { config: toml, root: dir.path().into() };
        let mut recorded = Vec::new();
        let result = record_each(&args, &FakeShell::new(vec![]), &mut Vec::new(), &mut |a| {
            recorded.push(a.root.clone());
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(recorded, [dir.path().to_path_buf()]);
    }

    #[test]
    fn read_errors_in_a_report_fail_the_recording_on_one_line() {
        use crate::shadow::{ProjectError, ShadowReport};
        let mut report = ShadowReport { decisions: vec![], unplaced: vec![], errors: vec![], at: 0 };
        assert_eq!(recorded(&report), Ok(()));
        report.errors.push(ProjectError { project: "City".into(), message: "Linear is down\nand more".into() });
        report.errors.push(ProjectError { project: "Docs".into(), message: "x".into() });
        assert_eq!(recorded(&report), Err("2 read errors, the first: City: Linear is down".to_string()));
    }

    #[test]
    fn every_repository_that_cannot_be_recorded_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let shell = FakeShell::new(vec![FakeShell::ok(""), FakeShell::ok("")]);
        let result = record_each(&two_repositories(dir.path()), &shell, &mut Vec::new(), &mut |_| Err("no".to_string()));
        let ws = dir.path().join("ws/o");
        assert_eq!(result, Err(format!("{}: no; {}: no", ws.join("one/main").display(), ws.join("two/main").display())));
    }

    #[test]
    fn recordings_are_spaced_by_the_number_of_repositories() {
        static RECORDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static NOW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1_000);
        struct Looked;
        impl Runner for Looked {
            fn run(&self, _: LoopKind, _: &Wake) -> LoopOutcome {
                LoopOutcome::Ok { changed: false }
            }
        }
        fn record(_: &LoopArgs) -> Result<(), String> {
            RECORDS.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn now() -> i64 {
            NOW.load(Ordering::SeqCst)
        }
        let args = LoopArgs { config: "c".into(), root: ".".into() };
        let wake = Wake { kind: LoopKind::Merge, project: None, issue: None, reason: Reason::Sweep };
        let runner = RecordingRunner::new(Arc::new(Looked), args, Mode::Live, record, now).for_repositories(3);
        runner.run(LoopKind::Merge, &wake);
        NOW.store(1_000 + 3 * RECORD_EVERY_SECS - 1, Ordering::SeqCst);
        runner.run(LoopKind::Merge, &wake);
        assert_eq!(RECORDS.load(Ordering::SeqCst), 1);
        NOW.store(1_000 + 3 * RECORD_EVERY_SECS, Ordering::SeqCst);
        runner.run(LoopKind::Merge, &wake);
        assert_eq!(RECORDS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_spacing_never_exceeds_fifteen_minutes() {
        struct Looked;
        impl Runner for Looked {
            fn run(&self, _: LoopKind, _: &Wake) -> LoopOutcome {
                LoopOutcome::Ok { changed: false }
            }
        }
        fn record(_: &LoopArgs) -> Result<(), String> {
            Ok(())
        }
        let every = |count| {
            let args = LoopArgs { config: "c".into(), root: ".".into() };
            RecordingRunner::new(Arc::new(Looked), args, Mode::Live, record, || 0).for_repositories(count).every
        };
        assert_eq!([every(0), every(1), every(2), every(3), every(8)], [300, 300, 600, 900, 900]);
    }

    #[test]
    fn the_repository_count_is_that_of_the_pairings_in_the_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repositories(dir.path());
        assert_eq!(paired_count(&args.config, &args.root), 2);
        std::fs::write(&args.config, "").unwrap();
        assert_eq!(paired_count(&args.config, &args.root), 1);
    }

    #[test]
    fn recording_keeps_only_the_paired_repositories() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repositories(dir.path());
        let paired = crate::git::repos::paired(&args.config, &args.root).unwrap().unwrap().repos;
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        for repo in [paired[0].as_str(), paired[1].as_str(), "o/gone"] {
            let entry = CatalogEntry { repo: repo.into(), primary: true, cap_in_flight: 1, cap_awaiting_approval: 1, projects: vec![] };
            store.replace_catalog(&entry, Some(1)).unwrap();
        }
        let left = || {
            let raw = rusqlite::Connection::open(&db).unwrap();
            let mut stmt = raw.prepare("SELECT repo FROM catalog_repos ORDER BY 1").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        };
        prune_catalog(&db, &args.config, &args.root, "o/ignored").unwrap();
        let mut want = paired.clone();
        want.sort();
        assert_eq!(left(), want);
        std::fs::write(&args.config, "").unwrap();
        prune_catalog(&db, &args.config, &args.root, &paired[0]).unwrap();
        assert_eq!(left(), [paired[0].clone()], "without a workspace only the one repository stays");
    }

    #[test]
    fn a_paired_repository_no_pass_has_reached_is_catalogued_as_never_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repositories(dir.path());
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        let entry = CatalogEntry { repo: "o/one".into(), primary: true, cap_in_flight: 1, cap_awaiting_approval: 1, projects: vec![] };
        store.replace_catalog(&entry, Some(1)).unwrap();
        prune_catalog(&db, &args.config, &args.root, "o/one").unwrap();
        let raw = rusqlite::Connection::open(&db).unwrap();
        let row: (Option<String>, Option<i64>) =
            raw.query_row("SELECT product, recorded_at FROM catalog_repos WHERE repo = 'o/two'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, (Some("A".to_string()), None));
    }

    #[test]
    fn a_recording_matches_the_catalog_even_when_a_repository_fails() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repositories(dir.path());
        let db = dir.path().join("t.db");
        let shell = FakeShell::new(vec![FakeShell::ok(""), FakeShell::ok("")]);
        let result = record_and_match(&args, &shell, &mut Vec::new(), &mut |a| {
            if a.root.ends_with("o/two/main") {
                return Err("no checkout".to_string());
            }
            Store::open(&db).unwrap();
            Ok((db.clone(), "o/one".to_string(), Ok(())))
        });
        assert!(result.unwrap_err().contains("no checkout"));
        let raw = rusqlite::Connection::open(&db).unwrap();
        let repos: i64 = raw.query_row("SELECT COUNT(*) FROM catalog_repos WHERE recorded_at IS NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(repos, 2);
    }

    #[test]
    fn a_catalog_that_cannot_be_matched_is_named_beside_the_recording_s_own_error() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repositories(dir.path());
        let shell = FakeShell::new(vec![FakeShell::ok(""), FakeShell::ok("")]);
        // A folder where the database should be: it cannot be opened.
        let db = dir.path().to_path_buf();
        let result = record_and_match(&args, &shell, &mut Vec::new(), &mut |_| Ok((db.clone(), "o/one".to_string(), Err("read errors".to_string()))));
        let message = result.unwrap_err();
        assert!(message.contains("read errors") && message.contains("the catalog could not be updated"), "{message}");
    }
}
