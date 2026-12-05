mod claude_cmd;
mod cleanup;
mod config;
mod deploy_github;
mod deploy_pass;
mod faults_gate;
mod gitfacts;
mod github;
mod intake_pass;
mod intake_queue;
mod linear;
mod lock;
mod projects;
mod runner;
mod sandbox;
mod selfcheck;
mod shadow;
mod site;
mod source;
mod source_repo;
mod status;
mod store;
#[cfg(test)]
mod testutil;
mod triage_cmd;
mod write;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use config::Config;
use deploy_github::{DeployReads, LocalGit};
use deploy_pass::{Action, LocalWorktrees, PassReport, Reads, Writes, deploy_once};
use shadow::ShadowReport;
use site::Site;
use source::SecretString;
use treadle_core::trust::Trust;

const USAGE: &str = "usage:
  treadle shadow once --config <treadle.toml> [--root <repository>]
  treadle shadow compare <status.md> --config <treadle.toml> [--root <repository>]
  treadle deploy once [--apply] --config <treadle.toml> [--root <repository>]
  treadle station run triage <ISSUE> --config <treadle.toml> [--root <repository>]
  treadle triage compare [--limit <N>] --config <treadle.toml> [--root <repository>]
  treadle intake once [--max <N>] [--dry-run] --config <treadle.toml> [--root <repository>]";

/// The exit code of a station command that Ctrl-C or SIGTERM ended (128 + SIGINT, as a shell reports it).
const EXIT_INTERRUPTED: u8 = 130;

/// The live site the deploy loop probes (`.claude/agents/deploy.md`, step 3).
const SITE: &str = "https://cityloom.app";

#[derive(Debug)]
struct Args {
    status_file: Option<PathBuf>,
    config: PathBuf,
    root: PathBuf,
    /// `deploy once` rather than `shadow`.
    deploy: bool,
    /// `--apply`: act, when `owners.json` gives the loop to Treadle. Without it, a dry run.
    apply: bool,
    /// `station run triage` or `triage compare`.
    triage: Option<triage_cmd::TriageCmd>,
    /// `intake once`.
    intake: Option<intake_pass::IntakeOpts>,
}

/// `station run triage <ISSUE>` and `triage compare [--limit N]`.
fn parse_triage(args: &[String]) -> Result<Args, String> {
    let mut rest = args.iter();
    let command = match (rest.next().map(String::as_str), rest.next().map(String::as_str), rest.next().map(String::as_str)) {
        (Some("station"), Some("run"), Some("triage")) => None,
        (Some("triage"), Some("compare"), _) => Some(triage_cmd::DEFAULT_LIMIT),
        _ => return Err(USAGE.to_string()),
    };
    // `triage compare` has no further positional word, so the third word was already an option.
    let mut rest = args.iter().skip(if command.is_some() { 2 } else { 3 });
    let (mut config, mut root, mut limit, mut identifier) = (None, PathBuf::from("."), command, None);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--limit" if limit.is_some() => {
                let n = rest.next().ok_or("--limit needs a number")?;
                limit = Some(n.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--limit must be a whole number above 0, not {n}"))?);
            }
            other if command.is_none() && identifier.is_none() && triage_cmd::valid_identifier(other) => identifier = Some(other.to_string()),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let triage = match (limit, identifier) {
        (Some(limit), None) => triage_cmd::TriageCmd::Compare { limit },
        (None, Some(identifier)) => triage_cmd::TriageCmd::Run { identifier },
        _ => return Err(format!("station run triage needs an issue identifier such as CLM-12\n{USAGE}")),
    };
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file: None, config, root, deploy: false, apply: false, triage: Some(triage), intake: None })
}

/// `intake once [--max N] [--dry-run]`.
fn parse_intake(args: &[String]) -> Result<Args, String> {
    if !matches!((args.first().map(String::as_str), args.get(1).map(String::as_str)), (Some("intake"), Some("once"))) {
        return Err(USAGE.to_string());
    }
    let mut rest = args.iter().skip(2);
    let (mut config, mut root, mut opts) = (None, PathBuf::from("."), intake_pass::IntakeOpts { max: None, dry_run: false });
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--dry-run" => opts.dry_run = true,
            "--max" => {
                let n = rest.next().ok_or("--max needs a number")?;
                opts.max = Some(n.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--max must be a whole number above 0, not {n}"))?);
            }
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file: None, config, root, deploy: false, apply: false, triage: None, intake: Some(opts) })
}

fn parse(args: &[String]) -> Result<Args, String> {
    if args.first().map(String::as_str) == Some("intake") {
        return parse_intake(args);
    }
    if matches!(args.first().map(String::as_str), Some("station" | "triage")) {
        return parse_triage(args);
    }
    let mut rest = args.iter();
    let deploy = match rest.next().map(String::as_str) {
        Some("shadow") => false,
        Some("deploy") => true,
        _ => return Err(USAGE.to_string()),
    };
    let command = match (deploy, rest.next().map(String::as_str)) {
        (false, Some(c @ ("once" | "compare"))) => c.to_string(),
        (true, Some("once")) => "once".to_string(),
        _ => return Err(USAGE.to_string()),
    };
    let (mut status_file, mut config, mut root, mut apply) = (None, None, PathBuf::from("."), false);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--apply" if deploy => apply = true,
            other if command == "compare" && status_file.is_none() && !other.starts_with("--") => status_file = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if command == "compare" && status_file.is_none() {
        return Err(format!("compare needs a status file\n{USAGE}"));
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file, config, root, deploy, apply, triage: None, intake: None })
}

/// Runs one pass against the real sources. The token is read only once the
/// configuration, which checks the token file's mode, has loaded.
fn run_pass(args: &Args) -> Result<(Config, ShadowReport), String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let issues = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let git = gitfacts::GitFacts::new(cfg.worktrees.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let report = shadow::shadow_once(&cfg, &issues, &prs, &git, &store, i64::try_from(now).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    Ok((cfg, report))
}

/// The text `shadow once` prints, and whether it succeeded: not when a project
/// or team, or an issue, could not be read (the table is printed all the same).
fn once_result(report: &ShadowReport, cfg: &Config) -> (String, bool) {
    (status::render_status(report, cfg), report.errors.is_empty())
}

/// Whether this run is a dry run: always, unless `--apply` was given and
/// `owners.json` gives the deploy loop to Treadle. `--apply` without that is
/// refused, so the skill and Treadle never both act.
fn deploy_dry_run(root: &Path, apply: bool) -> Result<bool, String> {
    if !apply {
        return Ok(true);
    }
    match config::owner(root, "deploy")?.as_str() {
        "treadle" => Ok(false),
        owner => Err(format!(
            "--apply is refused: .claude/factory/owners.json gives the deploy loop to \"{owner}\", not \"treadle\"; run without --apply for a dry run"
        )),
    }
}

/// One line of the dry run or the pass for an action.
fn describe(action: &Action) -> String {
    match action {
        Action::PostDeployed { identifier, merge_sha, nothing_to_deploy, .. } => {
            let note = if *nothing_to_deploy { " (nothing to deploy)" } else { "" };
            format!("post deployed{note}, close {identifier} ({merge_sha})")
        }
        Action::HandBack { identifier, merge_sha, .. } => format!("hand back {identifier} (deploy failed, {merge_sha})"),
        Action::Finish { identifier, merge_sha, .. } => format!("finish {identifier}: close and remove its worktree ({merge_sha})"),
        Action::Wait { merge_sha, why } => format!("wait {merge_sha}: {why}"),
    }
}

/// The text of a pass, and whether it succeeded: not when a read failed, or
/// (not a dry run) a step did.
fn render_pass(report: &PassReport, dry_run: bool) -> (String, bool) {
    let mut out = String::new();
    let verb = if dry_run { "would " } else { "" };
    if report.plan.actions.is_empty() {
        out.push_str("nothing to do\n");
    }
    for action in &report.plan.actions {
        let waits = matches!(action, Action::Wait { .. });
        out.push_str(&format!("{}{}\n", if waits { "" } else { verb }, describe(action)));
    }
    for e in &report.plan.errors {
        out.push_str(&format!("error: {e}\n"));
    }
    for f in &report.failures {
        out.push_str(&format!("error: {f}\n"));
    }
    if dry_run {
        out.push_str(
            "dry run: nothing was changed in Linear, the worktrees or the Treadle database (origin/main was fetched: its remote-tracking ref is updated)\n",
        );
    }
    (out, report.plan.errors.is_empty() && report.failures.is_empty())
}

/// The Treadle database, opened (and so created) only when applying: a dry run
/// leaves no file or folder behind.
fn open_store(path: &Path, dry_run: bool) -> Result<Option<store::Store>, String> {
    if dry_run {
        return Ok(None);
    }
    store::Store::open(path).map(Some).map_err(|e| e.to_string())
}

/// Whether the key may write: its user must be an allowed author, or Treadle's
/// own `deployed` records would not be trusted and every pass would post another.
fn require_allowed_writer(linear: &linear::LinearClient, allowed_authors: &[String]) -> Result<(), String> {
    let viewer = linear.viewer_id().map_err(|e| format!("the Linear key's user could not be read: {e}"))?;
    if Trust::new(allowed_authors.iter().cloned()).allows(&viewer) {
        return Ok(());
    }
    Err(format!("refused: the Linear key belongs to user {viewer}, who is not in allowed_authors; Treadle's own records would not be trusted"))
}

fn run_deploy(args: &Args) -> Result<bool, String> {
    let dry_run = deploy_dry_run(&args.root, args.apply)?;
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    if !dry_run {
        require_allowed_writer(&linear, &cfg.allowed_authors)?;
    }
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let deploys = DeployReads::new(cfg.repo.clone(), github::Gh, LocalGit::new(cfg.main_checkout.clone()));
    let site = Site::new(SITE.to_string());
    let store = open_store(&cfg.db_path, dry_run)?;
    let worktrees = LocalWorktrees { main_checkout: cfg.main_checkout.clone(), worktrees: cfg.worktrees.clone() };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let now = i64::try_from(now).map_err(|e| e.to_string())?;
    let reads = Reads { cfg: &cfg, issues: &linear, prs: &prs, deploys: &deploys, site: &site };
    let writes = Writes { issues: &linear, worktrees: &worktrees, store: store.as_ref() };
    let (text, ok) = render_pass(&deploy_once(&reads, &writes, dry_run, now), dry_run);
    print!("{text}");
    Ok(ok)
}

/// The `[runner]` settings a station command needs, or the exit code and the problems (one per line).
fn station_config_refusal(cfg: &Config) -> Result<&config::RunnerConfig, (u8, String)> {
    cfg.runner().map_err(|problems| (triage_cmd::EXIT_REFUSED, problems.join("\n")))
}

/// Runs a triage command against the real Linear, `sbx`, git and clock. Returns the exit code.
fn run_triage(args: &Args, command: &triage_cmd::TriageCmd) -> Result<u8, String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let runner = station_config_refusal(&cfg).map_err(|(_, problems)| problems)?;
    // The read-only key: Linear is only read.
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
    sandbox::install_signal_handlers();
    let sbx = sandbox::Sbx::new(sandbox::Process);
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let env = triage_cmd::Env {
        cfg: &cfg,
        runner,
        root: &args.root,
        issues: &linear,
        sandbox: &sbx,
        git: &sandbox::Process,
        store: &store,
        now: &now,
        interrupted: &sandbox::interrupted,
        secrets: &secrets,
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    Ok(match command {
        triage_cmd::TriageCmd::Run { identifier } => triage_cmd::station_run(&env, identifier, &mut out, &mut err),
        triage_cmd::TriageCmd::Compare { limit } => triage_cmd::compare(&env, *limit, &mut out, &mut err),
    })
}

/// Why a pass may not run, or `Ok`. A live pass needs `owners.json` to give the intake loop to Treadle and
/// `[intake] enabled = true`, so the skill and Treadle never both act; a dry run needs neither (it writes nothing).
fn intake_refusal(root: &Path, cfg: &Config, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    match config::owner(root, "intake")?.as_str() {
        "treadle" => {}
        owner => {
            return Err(format!(
                "the pass is refused: .claude/factory/owners.json gives the intake loop to \"{owner}\", not \"treadle\"; run with --dry-run, or change the owner at takeover"
            ));
        }
    }
    match cfg.intake() {
        Ok(intake) if intake.enabled => Ok(()),
        Ok(_) => Err("the pass is refused: [intake] enabled is not true in the configuration".to_string()),
        Err(problems) => Err(format!("the pass is refused: the [intake] section has problems: {}", problems.join("; "))),
    }
}

/// The intake lock sits beside the database.
fn lock_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("intake.lock")
}

/// Takes the pass lock. `None` (after saying so on `out`) means another pass holds it, which is no failure.
fn pass_lock(path: &Path, out: &mut dyn Write) -> Result<Option<lock::PassLock>, String> {
    let lock = lock::try_lock(path)?;
    if lock.is_none() {
        let _ = writeln!(out, "another pass is running");
    }
    Ok(lock)
}

/// Why the pass ended other than cleanly, as a fixed phrase for the `intake_passes` row (never an issue's text).
fn stopped_on(report: &intake_pass::IntakeReport, interrupted: bool) -> Option<String> {
    match (interrupted, report.errors.len()) {
        (true, _) => Some("interrupted".to_string()),
        (false, _) if report.stopped.is_some() => report.stopped.clone(),
        (false, 0) => None,
        (false, n) => Some(format!("finished with {n} error{}", if n == 1 { "" } else { "s" })),
    }
}

/// Where a finished pass is recorded and read back: the `Store`, or a fake in the tests.
trait PassLog {
    fn record(&self, pass: &store::IntakePass) -> Result<(), String>;
    fn last(&self) -> Result<Option<store::IntakePass>, String>;
}

impl PassLog for store::Store {
    fn record(&self, pass: &store::IntakePass) -> Result<(), String> {
        self.record_intake_pass(pass).map(|_| ()).map_err(|e| e.to_string())
    }
    fn last(&self) -> Result<Option<store::IntakePass>, String> {
        self.last_intake_pass().map_err(|e| e.to_string())
    }
}

/// What follows `intake_once`: prints the report; for a live pass (`log` is `Some`) records its row and prints the
/// status line. Answers whether the pass succeeded: not when it had errors, nor when its row could not be written.
fn finish_pass(
    report: &intake_pass::IntakeReport,
    dry_run: bool,
    (started_at, ended_at): (i64, i64),
    interrupted: bool,
    log: Option<&dyn PassLog>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let (text, mut ok) = intake_pass::render_report(report, dry_run);
    let _ = write!(out, "{text}");
    // A dry run leaves no row.
    let Some(log) = log.filter(|_| !dry_run) else { return ok };
    let row = store::IntakePass {
        started_at,
        ended_at,
        taken: report.taken,
        planned: report.planned,
        handed_back: report.handed_back,
        stopped_on: stopped_on(report, interrupted),
    };
    match log.record(&row).and_then(|()| log.last()) {
        Ok(last) => {
            let _ = writeln!(out, "{}", status::last_intake_pass_line(last.as_ref()));
        }
        Err(e) => {
            let _ = writeln!(err, "the pass could not be recorded: {e}");
            ok = false;
        }
    }
    ok
}

/// The start of a live pass: the lock first, and only then the database, so a pass that finds the lock held
/// creates and migrates nothing. `None` (after saying so on `out`) means another pass is running.
fn begin_live_pass(db_path: &Path, out: &mut dyn Write) -> Result<Option<(lock::PassLock, store::Store)>, String> {
    if let Some(parent) = lock_path(db_path).parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{} cannot be created: {e}", parent.display()))?;
    }
    let Some(lock) = pass_lock(&lock_path(db_path), out)? else { return Ok(None) };
    let store = store::Store::open(db_path).map_err(|e| e.to_string())?;
    Ok(Some((lock, store)))
}

/// Stands in for the stations and the faults gate of a dry run, which calls neither.
struct NoStation;

impl intake_pass::Stations for NoStation {
    fn triage(&self, _: &source::IssueText) -> intake_pass::Ran<Option<treadle_core::triage::TriageResult>> {
        intake_pass::Ran::Failed("a dry run calls no station".to_string())
    }
    fn plan(&self, _: &source::IssueText, _: &intake_pass::TriageTexts, _: treadle_core::triage::Flow, _: Option<&str>) -> intake_pass::Ran<String> {
        intake_pass::Ran::Failed("a dry run calls no station".to_string())
    }
}

impl faults_gate::FaultsCheck for NoStation {
    fn check(&self, _: &str, _: bool) -> faults_gate::FaultsOutcome {
        faults_gate::FaultsOutcome::Unavailable("a dry run checks no plan".to_string())
    }
}

/// `treadle intake once`: Ok(true) when the pass finished (or another one runs), Ok(false) when an error stopped
/// it, Err for a refusal (configuration, owner, self-check, refresh, usage).
fn run_intake(args: &Args, opts: &intake_pass::IntakeOpts) -> Result<bool, String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    intake_refusal(&args.root, &cfg, opts.dry_run)?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());

    // A dry run opens no database and takes no lock: it leaves nothing behind. A live pass takes the lock, then
    // opens the database.
    let (mut _lock, mut store) = (None, None);
    if !opts.dry_run {
        match begin_live_pass(&cfg.db_path, &mut out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(st)),
            None => return Ok(true),
        }
    }

    let sbx = sandbox::Sbx::new(sandbox::Process);
    let (mut claude, mut gate) = (None, None);
    if let Some(store) = &store {
        let runner = station_config_refusal(&cfg).map_err(|(_, problems)| problems)?;
        let intake = cfg.intake().map_err(|problems| problems.join("; "))?;
        require_allowed_writer(&linear, &cfg.allowed_authors)?;
        // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
        sandbox::install_signal_handlers();
        triage_cmd::prepare_host(runner, &sbx, &sandbox::Process, &now, &mut err)?;
        claude = Some(intake_pass::ClaudeStations { cfg: &cfg, runner, root: &args.root, sandbox: &sbx, store, now: &now, secrets: &secrets });
        gate = Some(faults_gate::GateFaults {
            runner: &sandbox::Process,
            clone: runner.source_repo.clone(),
            tools_dir: intake.tools_dir.clone(),
            scratch: cfg.db_path.with_file_name("intake-plans"),
        });
    }
    let idle = NoStation;
    let stations: &dyn intake_pass::Stations = claude.as_ref().map_or(&idle, |c| c);
    let faults: &dyn faults_gate::FaultsCheck = gate.as_ref().map_or(&idle, |g| g);

    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let env = intake_pass::IntakeEnv {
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
    let sources = intake_pass::IntakeSources { queue: &linear, prs: &prs, open: &prs, elsewhere: &work };

    let started_at = now();
    let report = intake_pass::intake_once(&env, &sources, opts);
    let ended_at = now();
    let log = store.as_ref().map(|st| st as &dyn PassLog);
    Ok(finish_pass(&report, opts.dry_run, (started_at, ended_at), sandbox::interrupted(), log, &mut out, &mut err))
}

fn run(args: &[String]) -> Result<bool, String> {
    let args = parse(args)?;
    if let Some(opts) = &args.intake {
        return run_intake(&args, opts);
    }
    if let Some(command) = &args.triage {
        // Exit codes 0 and 1 are the commands' own; a refusal is the `Err` below (exit 2).
        return match run_triage(&args, command)? {
            triage_cmd::EXIT_OK => Ok(true),
            triage_cmd::EXIT_FAILED => Ok(false),
            _ => Err(String::new()),
        };
    }
    if args.deploy {
        return run_deploy(&args);
    }
    // Read the saved table first, so a bad path fails before any network use.
    let saved = match &args.status_file {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| format!("{} cannot be read: {e}", path.display()))?),
        None => None,
    };
    let (cfg, report) = run_pass(&args)?;
    let Some(saved) = saved else {
        let (text, ok) = once_result(&report, &cfg);
        print!("{text}");
        return Ok(ok);
    };
    let (text, ok) = status::render_comparison(&report, &status::compare(&report, &saved));
    print!("{text}");
    Ok(ok)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = run(&args);
    // Set only by the handlers a station command installs: the run was ended by Ctrl-C or SIGTERM, and its sandbox
    // was removed on the way out.
    if sandbox::interrupted() {
        eprintln!("treadle: interrupted");
        return ExitCode::from(EXIT_INTERRUPTED);
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn once_fails_when_anything_could_not_be_read_and_still_prints_the_table() {
        let cfg = testutil::config(vec![testutil::project("p1", false)]);
        let mut report = ShadowReport { decisions: vec![], unplaced: vec![], errors: vec![], at: 1_796_205_600 };
        assert!(once_result(&report, &cfg).1);
        report.errors = vec![shadow::ProjectError { project: "name-p1".into(), message: "CLM-12: boom".into() }];
        let (text, ok) = once_result(&report, &cfg);
        assert!(!ok);
        assert!(text.contains("| Issue |") && text.contains("Project name-p1 could not be read: CLM-12: boom"));
    }

    #[test]
    fn once_takes_a_config_and_defaults_the_root() {
        let a = parse(&v(&["shadow", "once", "--config", "t.toml"])).unwrap();
        assert_eq!((a.status_file, a.root), (None, PathBuf::from(".")));
    }

    #[test]
    fn compare_needs_a_status_file_and_a_config() {
        assert!(parse(&v(&["shadow", "compare", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["shadow", "compare", "s.md"])).is_err());
        let a = parse(&v(&["shadow", "compare", "s.md", "--config", "t.toml", "--root", "r"])).unwrap();
        assert_eq!(a.status_file, Some(PathBuf::from("s.md")));
    }

    fn root_with_owner(owner: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(owner) = owner {
            std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
            std::fs::write(dir.path().join(".claude/factory/owners.json"), format!(r#"{{"deploy": "{owner}"}}"#)).unwrap();
        }
        dir
    }

    #[test]
    fn a_key_whose_user_is_not_an_allowed_author_may_not_write() {
        let url = testutil::serve(|_, req| {
            assert!(req["query"].as_str().unwrap().contains("viewer"));
            (200, serde_json::json!({"data": {"viewer": {"id": "u-9"}}}).to_string())
        });
        let client = || linear::LinearClient::new(url.clone(), SecretString::new("k".into()));
        assert_eq!(require_allowed_writer(&client(), &v(&["u-1", "u-9"])), Ok(()));
        let refused = require_allowed_writer(&client(), &v(&["u-1"])).unwrap_err();
        assert!(refused.contains("u-9") && refused.contains("allowed_authors"), "{refused}");
    }

    #[test]
    fn deploy_once_is_a_dry_run_unless_apply_is_given() {
        let a = parse(&v(&["deploy", "once", "--config", "t.toml"])).unwrap();
        assert!(a.deploy && !a.apply);
        // A dry run needs no owners.json at all, and never acts.
        let none = root_with_owner(None);
        assert_eq!(deploy_dry_run(none.path(), a.apply), Ok(true));
        let a = parse(&v(&["deploy", "once", "--apply", "--config", "t.toml"])).unwrap();
        assert!(a.apply);
        // --apply belongs to deploy only.
        assert!(parse(&v(&["shadow", "once", "--apply", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["deploy", "compare", "--config", "t.toml"])).is_err());
    }

    #[test]
    fn apply_is_refused_when_owners_json_does_not_give_the_deploy_loop_to_treadle() {
        let skill = root_with_owner(Some("skill"));
        let e = deploy_dry_run(skill.path(), true).unwrap_err();
        assert!(e.contains("--apply is refused") && e.contains("\"skill\""), "{e}");
        // A missing file is an error too, not a default.
        let none = root_with_owner(None);
        assert!(deploy_dry_run(none.path(), true).unwrap_err().contains("cannot be read"));
    }

    #[test]
    fn a_dry_run_leaves_no_database_file_or_folder_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("treadle.db");
        assert!(open_store(&path, true).unwrap().is_none());
        assert!(!dir.path().join("state").exists());
        assert!(open_store(&path, false).unwrap().is_some());
        assert!(path.exists());
    }

    #[test]
    fn apply_runs_when_owners_json_says_treadle() {
        let treadle = root_with_owner(Some("treadle"));
        assert_eq!(deploy_dry_run(treadle.path(), true), Ok(false));
        // Without --apply the file is not even consulted: still a dry run.
        assert_eq!(deploy_dry_run(treadle.path(), false), Ok(true));
    }

    fn pass(actions: Vec<Action>, errors: &[&str], failures: &[&str]) -> PassReport {
        PassReport {
            plan: deploy_pass::Plan { actions, errors: errors.iter().map(|e| e.to_string()).collect() },
            failures: failures.iter().map(|e| e.to_string()).collect(),
        }
    }

    #[test]
    fn the_dry_run_prints_one_line_per_action_and_exits_1_on_a_read_error() {
        let actions = vec![
            Action::PostDeployed { identifier: "CLM-1".into(), branch: "b1".into(), merge_sha: "abc".into(), body: String::new(), nothing_to_deploy: false },
            Action::HandBack { identifier: "CLM-2".into(), merge_sha: "def".into(), body: String::new() },
            Action::Finish { identifier: "CLM-3".into(), branch: "b3".into(), merge_sha: "abc".into() },
            Action::Wait { merge_sha: "fed".into(), why: "the deploy is still running".into() },
        ];
        let (text, ok) = render_pass(&pass(actions.clone(), &[], &[]), true);
        assert!(ok);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[0].starts_with("would post deployed") && lines[0].contains("CLM-1"));
        assert!(lines[1].starts_with("would hand back CLM-2"));
        assert!(lines[2].starts_with("would finish CLM-3"));
        assert_eq!(lines[3], "wait fed: the deploy is still running");
        assert!(lines[4].starts_with("dry run: nothing was changed in Linear, the worktrees or the Treadle database"));

        let (text, ok) = render_pass(&pass(actions, &["abc: the live site could not be reached (timed out)"], &[]), true);
        assert!(!ok);
        assert!(text.contains("error: abc: the live site could not be reached (timed out)"), "{text}");
        // A failed step of an applied pass fails it too, and an empty plan says so.
        let (text, ok) = render_pass(&pass(vec![], &[], &["CLM-9: labelled failed: boom"]), false);
        assert!(!ok && text.contains("nothing to do") && text.contains("error: CLM-9: labelled failed: boom"), "{text}");
    }

    fn cfg_with_intake(enabled: bool) -> Config {
        let mut cfg = testutil::config(vec![testutil::project("p1", false)]);
        cfg.intake = Ok(config::IntakeConfig { enabled, tools_dir: PathBuf::from("/srv/tools") });
        cfg
    }

    fn root_with_intake_owner(owner: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
        std::fs::write(dir.path().join(".claude/factory/owners.json"), format!(r#"{{"intake": "{owner}"}}"#)).unwrap();
        dir
    }

    #[test]
    fn intake_once_parses_max_and_dry_run() {
        let a = parse(&v(&["intake", "once", "--config", "t.toml"])).unwrap();
        let o = a.intake.unwrap();
        assert_eq!((o.max, o.dry_run, a.root), (None, false, PathBuf::from(".")));
        let a = parse(&v(&["intake", "once", "--max", "3", "--dry-run", "--config", "t.toml", "--root", "r"])).unwrap();
        let o = a.intake.unwrap();
        assert_eq!((o.max, o.dry_run, a.root), (Some(3), true, PathBuf::from("r")));
        assert!(parse(&v(&["intake", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["intake", "once", "--bogus", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["intake", "once"])).unwrap_err().contains("--config is required"));
    }

    #[test]
    fn max_zero_is_a_usage_error() {
        for bad in ["0", "x", "-1", "2.5", ""] {
            let e = parse(&v(&["intake", "once", "--max", bad, "--config", "t.toml"])).unwrap_err();
            assert!(e.contains("--max must be a whole number above 0"), "{bad}: {e}");
        }
        assert!(parse(&v(&["intake", "once", "--max"])).is_err());
    }

    #[test]
    fn a_live_pass_is_refused_when_owners_json_does_not_give_intake_to_treadle() {
        let skill = root_with_intake_owner("skill");
        let e = intake_refusal(skill.path(), &cfg_with_intake(true), false).unwrap_err();
        assert!(e.contains("owners.json") && e.contains("\"skill\"") && e.contains("intake"), "{e}");
        assert_eq!(intake_refusal(root_with_intake_owner("treadle").path(), &cfg_with_intake(true), false), Ok(()));
    }

    #[test]
    fn a_live_pass_is_refused_when_intake_is_not_enabled() {
        let treadle = root_with_intake_owner("treadle");
        let e = intake_refusal(treadle.path(), &cfg_with_intake(false), false).unwrap_err();
        assert!(e.contains("[intake] enabled"), "{e}");
        // A missing or bad [intake] section is refused with its problems, not read as "off".
        let missing = testutil::config(vec![]);
        let e = intake_refusal(treadle.path(), &missing, false).unwrap_err();
        assert!(e.contains("[intake]"), "{e}");
    }

    #[test]
    fn a_dry_run_needs_neither_and_leaves_no_database_or_lock_behind() {
        // No owners.json at all, and intake not enabled.
        let none = root_with_owner(None);
        assert_eq!(intake_refusal(none.path(), &cfg_with_intake(false), true), Ok(()));
        assert_eq!(intake_refusal(none.path(), &testutil::config(vec![]), true), Ok(()));
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state").join("treadle.db");
        assert!(open_store(&db, true).unwrap().is_none());
        assert!(!dir.path().join("state").exists());
        assert_eq!(lock_path(&db), dir.path().join("state").join("intake.lock"));
    }

    #[test]
    fn an_unreadable_owners_file_is_exit_2() {
        let none = root_with_owner(None);
        let e = intake_refusal(none.path(), &cfg_with_intake(true), false).unwrap_err();
        assert!(e.contains("cannot be read"), "{e}");
        // `main` turns every Err of `run` into exit 2.
        let bad = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bad.path().join(".claude/factory")).unwrap();
        std::fs::write(bad.path().join(".claude/factory/owners.json"), "{not json").unwrap();
        assert!(intake_refusal(bad.path(), &cfg_with_intake(true), false).unwrap_err().contains("not valid JSON"));
    }

    #[test]
    fn a_held_lock_is_exit_0_with_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intake.lock");
        let mut out = Vec::new();
        let held = pass_lock(&path, &mut out).unwrap();
        assert!(held.is_some() && out.is_empty());
        let mut out = Vec::new();
        assert!(pass_lock(&path, &mut out).unwrap().is_none());
        assert_eq!(String::from_utf8(out).unwrap(), "another pass is running\n");
        // A lock that cannot be opened at all is an error, not "someone else has it".
        assert!(pass_lock(&dir.path().join("missing").join("intake.lock"), &mut Vec::new()).is_err());
    }

    #[test]
    fn a_pass_stopped_early_says_why_in_a_fixed_phrase() {
        let clean = intake_pass::IntakeReport::default();
        assert_eq!(stopped_on(&clean, false), None);
        assert_eq!(stopped_on(&clean, true).as_deref(), Some("interrupted"));
        let failed = intake_pass::IntakeReport { errors: vec!["CLM-1: secret detail".into(), "x".into()], ..clean };
        assert_eq!(stopped_on(&failed, false).as_deref(), Some("finished with 2 errors"));
        let one = intake_pass::IntakeReport { errors: vec!["x".into()], ..Default::default() };
        assert_eq!(stopped_on(&one, false).as_deref(), Some("finished with 1 error"));
        assert_eq!(stopped_on(&failed, true).as_deref(), Some("interrupted"));
        let limit = intake_pass::IntakeReport { stopped: Some("Claude limit reached".into()), errors: vec!["x".into()], ..Default::default() };
        assert_eq!(stopped_on(&limit, false).as_deref(), Some("Claude limit reached"));
        assert_eq!(stopped_on(&limit, true).as_deref(), Some("interrupted"));
    }

    #[derive(Default)]
    struct FakeLog {
        rows: std::cell::RefCell<Vec<store::IntakePass>>,
        fail: bool,
    }

    impl PassLog for FakeLog {
        fn record(&self, pass: &store::IntakePass) -> Result<(), String> {
            if self.fail {
                return Err("disk full".to_string());
            }
            self.rows.borrow_mut().push(pass.clone());
            Ok(())
        }
        fn last(&self) -> Result<Option<store::IntakePass>, String> {
            Ok(self.rows.borrow().last().cloned())
        }
    }

    fn finish(report: &intake_pass::IntakeReport, dry_run: bool, interrupted: bool, log: Option<&FakeLog>) -> (bool, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = finish_pass(report, dry_run, (10, 20), interrupted, log.map(|l| l as &dyn PassLog), &mut out, &mut err);
        (ok, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    #[test]
    fn a_live_pass_records_its_row_and_prints_the_report_and_the_status_line() {
        let report = intake_pass::IntakeReport {
            taken: 2,
            planned: 1,
            handed_back: 1,
            room: "room for 3".into(),
            lines: vec!["CLM-1 t: plan posted".into()],
            ..Default::default()
        };
        let log = FakeLog::default();
        let (ok, out, err) = finish(&report, false, false, Some(&log));
        assert!(ok && err.is_empty(), "{err}");
        assert_eq!(log.rows.borrow().clone(), vec![store::IntakePass { started_at: 10, ended_at: 20, taken: 2, planned: 1, handed_back: 1, stopped_on: None }]);
        assert!(out.starts_with("Intake: 2 taken, 1 planned, 1 handed back") && out.contains("CLM-1 t: plan posted"), "{out}");
        assert!(out.trim_end().ends_with("2 taken, 1 planned, 1 handed back"), "{out}");
        assert!(out.contains("Treadle intake · last pass"), "{out}");
    }

    #[test]
    fn a_dry_run_records_no_row_and_prints_no_status_line() {
        let report = intake_pass::IntakeReport { room: "room for 3".into(), ..Default::default() };
        let log = FakeLog::default();
        // Even when a log is at hand, a dry run leaves no row.
        let (ok, out, _) = finish(&report, true, false, Some(&log));
        assert!(ok && log.rows.borrow().is_empty());
        assert!(out.contains("dry run") && !out.contains("Treadle intake"), "{out}");
        let (ok, _, _) = finish(&report, true, false, None);
        assert!(ok);
    }

    #[test]
    fn errors_or_an_unwritable_row_make_the_pass_exit_1_and_an_interrupt_is_recorded() {
        let failed = intake_pass::IntakeReport { errors: vec!["CLM-1: boom".into()], ..Default::default() };
        let log = FakeLog::default();
        let (ok, out, _) = finish(&failed, false, false, Some(&log));
        assert!(!ok && out.contains("error: CLM-1: boom"), "{out}");
        assert_eq!(log.rows.borrow()[0].stopped_on.as_deref(), Some("finished with 1 error"));
        let log = FakeLog::default();
        finish(&intake_pass::IntakeReport::default(), false, true, Some(&log));
        assert_eq!(log.rows.borrow()[0].stopped_on.as_deref(), Some("interrupted"));
        // A clean pass whose row cannot be written is not a success.
        let broken = FakeLog { fail: true, ..Default::default() };
        let (ok, out, err) = finish(&intake_pass::IntakeReport::default(), false, false, Some(&broken));
        assert!(!ok && err.contains("the pass could not be recorded: disk full"), "{err}");
        assert!(!out.contains("Treadle intake"), "{out}");
    }

    #[test]
    fn a_held_lock_creates_and_migrates_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state").join("treadle.db");
        let (first_lock, _store) = begin_live_pass(&db, &mut Vec::new()).unwrap().unwrap();
        std::fs::remove_file(&db).unwrap();
        let mut out = Vec::new();
        assert!(begin_live_pass(&db, &mut out).unwrap().is_none());
        assert_eq!(String::from_utf8(out).unwrap(), "another pass is running\n");
        assert!(!db.exists(), "a pass that finds the lock held must not open the database");
        drop(first_lock);
        let (_lock, _store) = begin_live_pass(&db, &mut Vec::new()).unwrap().unwrap();
        assert!(db.exists());
    }

    #[test]
    fn anything_else_prints_the_usage() {
        assert!(parse(&v(&["run"])).is_err());
        assert!(parse(&v(&["shadow", "once", "--config", "t", "--bogus"])).is_err());
    }

    #[test]
    fn a_test_that_the_intake_skill_carries_the_owner_guard_line() {
        // The real file, not a copy: the manifest sits at .claude/factory/coordinator/treadle/.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        let skill = std::fs::read_to_string(root.join(".claude/skills/factory-intake/SKILL.md")).expect("the intake skill is committed");
        assert!(skill.contains(r#"`.claude/factory/owners.json` says `"intake": "treadle"`"#), "the guard line names the owners.json key");
        assert!(skill.contains("stop this pass"));
    }
}
