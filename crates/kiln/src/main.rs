mod batch_cmd;
mod claude_cmd;
mod cleanup;
mod config;
mod config_daemon;
mod daemon;
mod daemon_cmd;
#[cfg(test)]
mod daemon_equivalence_tests;
mod deploy_github;
mod deploy_pass;
mod evidence;
mod evidence_app;
mod faults_gate;
mod gate_cmd;
mod gate_cmd_accept;
mod gate_cmd_sandbox;
mod gate_sandbox;
mod git_host;
mod gitfacts;
mod github;
mod github_write;
mod implement_cmd;
mod implement_gh;
mod implement_pass;
mod implement_real;
mod import;
mod import_modes;
mod intake_pass;
mod intake_queue;
mod integrate;
mod linear;
mod loops;
mod loops_work;
mod merge_github;
mod merge_pass;
mod merge_real;
mod merge_station;
mod plan_routing;
mod projects;
mod repos;
mod runner;
mod runner_owner;
mod runner_provision;
mod runner_scan;
#[cfg(test)]
mod runner_testkit;
mod sandbox;
mod selfcheck;
mod shadow;
mod shared;
mod site;
mod sonar;
mod source_repo;
mod status;
mod store;
mod store_daemon;
mod store_loops;
mod store_status;
mod team_projects;
mod triage_cmd;
mod workspace;
mod write;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use config::Config;
use deploy_pass::{Action, PassReport};
use kiln_core::trust::Trust;
use shadow::ShadowReport;
use shared::source::SecretString;

// The merge helpers moved to `loops`; the tests below reach them through here.
#[cfg(test)]
use loops::{
    MergeDeps, MergeLog, Scratch, finish_merge_pass, lexically_normal, main_dir_from,
    merge_lock_path, merge_refusal, merge_row, preflight, refused_or, run_merge_with,
};

const USAGE: &str = "usage:
  kiln shadow once --config <kiln.toml> [--root <repository>] [--repo <owner/name>]
  kiln shadow compare <status.md> --config <kiln.toml> [--root <repository>] [--repo <owner/name>]
  kiln deploy once [--apply] --config <kiln.toml> [--root <repository>]
  kiln station run triage <ISSUE> --config <kiln.toml> [--root <repository>] [--repo <owner/name>]
  kiln triage compare [--limit <N>] --config <kiln.toml> [--root <repository>] [--repo <owner/name>]
  kiln intake once [--max <N>] [--dry-run] [--project <linear-project-id>] [--issue <KEY>] --config <kiln.toml> [--root <repository>]
  kiln merge once [--dry-run] --config <kiln.toml> [--root <repository>]
  kiln merge clear --config <kiln.toml> [--root <repository>] [--repo <owner/name>]
  kiln implement once [--max <N>] [--dry-run] [--project <linear-project-id>] [--issue <KEY>] --config <kiln.toml> [--root <repository>]
  kiln daemon [--dry-run] --config <kiln.toml> [--root <repository>]
  kiln daemon status --config <kiln.toml> [--root <repository>]
  kiln daemon check --config <kiln.toml> [--root <repository>]";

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
    /// `--apply`: act, when `owners.json` gives the loop to Kiln. Without it, a dry run.
    apply: bool,
    /// `station run triage` or `triage compare`.
    triage: Option<triage_cmd::TriageCmd>,
    /// `intake once`.
    intake: Option<intake_pass::IntakeOpts>,
    /// `merge once` or `merge clear`.
    merge: Option<MergeCmd>,
    /// `--repo <owner/name>`: which paired repository a single-repository command works in.
    repo: Option<String>,
}

/// The merge loop's commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeCmd {
    /// One pass; with `dry_run` it takes no lock, opens no database and runs no command with an effect.
    Once { dry_run: bool },
    /// Clears a stopped batch's record so the next pass may start again.
    Clear,
}

/// `station run triage <ISSUE>` and `triage compare [--limit N]`.
fn parse_triage(args: &[String]) -> Result<Args, String> {
    let mut rest = args.iter();
    let command = match (
        rest.next().map(String::as_str),
        rest.next().map(String::as_str),
        rest.next().map(String::as_str),
    ) {
        (Some("station"), Some("run"), Some("triage")) => None,
        (Some("triage"), Some("compare"), _) => Some(triage_cmd::DEFAULT_LIMIT),
        _ => return Err(USAGE.to_string()),
    };
    // `triage compare` has no further positional word, so the third word was already an option.
    let mut rest = args.iter().skip(if command.is_some() { 2 } else { 3 });
    let (mut config, mut root, mut limit, mut identifier, mut repo) =
        (None, PathBuf::from("."), command, None, None);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--repo" => {
                repo = Some(
                    rest.next()
                        .ok_or("--repo needs a repository (owner/name)")?
                        .clone(),
                )
            }
            "--limit" if limit.is_some() => {
                let n = rest.next().ok_or("--limit needs a number")?;
                limit =
                    Some(n.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| {
                        format!("--limit must be a whole number above 0, not {n}")
                    })?);
            }
            other
                if command.is_none()
                    && identifier.is_none()
                    && triage_cmd::valid_identifier(other) =>
            {
                identifier = Some(other.to_string())
            }
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let triage = match (limit, identifier) {
        (Some(limit), None) => triage_cmd::TriageCmd::Compare { limit },
        (None, Some(identifier)) => triage_cmd::TriageCmd::Run { identifier },
        _ => {
            return Err(format!(
                "station run triage needs an issue identifier such as CLM-12\n{USAGE}"
            ));
        }
    };
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args {
        status_file: None,
        config,
        root,
        deploy: false,
        apply: false,
        triage: Some(triage),
        intake: None,
        merge: None,
        repo,
    })
}

/// `intake once [--max N] [--dry-run] [--project ID] [--issue KEY]`.
fn parse_intake(args: &[String]) -> Result<Args, String> {
    if !matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("intake"), Some("once"))
    ) {
        return Err(USAGE.to_string());
    }
    let mut rest = args.iter().skip(2);
    let (mut config, mut root, mut opts) =
        (None, PathBuf::from("."), intake_pass::IntakeOpts::default());
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--project" => {
                opts.project = Some(
                    rest.next()
                        .ok_or("--project needs a Linear project id")?
                        .clone(),
                )
            }
            "--issue" => {
                opts.issue = Some(
                    rest.next()
                        .ok_or("--issue needs an issue identifier such as CLM-12")?
                        .clone(),
                )
            }
            "--dry-run" => opts.dry_run = true,
            "--max" => {
                let n = rest.next().ok_or("--max needs a number")?;
                opts.max = Some(
                    n.parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("--max must be a whole number above 0, not {n}"))?,
                );
            }
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args {
        status_file: None,
        config,
        root,
        deploy: false,
        apply: false,
        triage: None,
        intake: Some(opts),
        merge: None,
        repo: None,
    })
}

/// `merge once [--dry-run]` and `merge clear`.
fn parse_merge(args: &[String]) -> Result<Args, String> {
    let once = match (
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    ) {
        (Some("merge"), Some("once")) => true,
        (Some("merge"), Some("clear")) => false,
        _ => return Err(USAGE.to_string()),
    };
    let mut rest = args.iter().skip(2);
    let (mut config, mut root, mut dry_run, mut repo) = (None, PathBuf::from("."), false, None);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--repo" if !once => {
                repo = Some(
                    rest.next()
                        .ok_or("--repo needs a repository (owner/name)")?
                        .clone(),
                )
            }
            "--dry-run" if once => dry_run = true,
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    let merge = if once {
        MergeCmd::Once { dry_run }
    } else {
        MergeCmd::Clear
    };
    Ok(Args {
        status_file: None,
        config,
        root,
        deploy: false,
        apply: false,
        triage: None,
        intake: None,
        merge: Some(merge),
        repo,
    })
}

fn parse(args: &[String]) -> Result<Args, String> {
    if args.first().map(String::as_str) == Some("merge") {
        return parse_merge(args);
    }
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
    let (mut status_file, mut config, mut root, mut apply, mut repo) =
        (None, None, PathBuf::from("."), false, None);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--repo" if !deploy => {
                repo = Some(
                    rest.next()
                        .ok_or("--repo needs a repository (owner/name)")?
                        .clone(),
                )
            }
            "--apply" if deploy => apply = true,
            other if command == "compare" && status_file.is_none() && !other.starts_with("--") => {
                status_file = Some(PathBuf::from(other))
            }
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if command == "compare" && status_file.is_none() {
        return Err(format!("compare needs a status file\n{USAGE}"));
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args {
        status_file,
        config,
        root,
        deploy,
        apply,
        triage: None,
        intake: None,
        merge: None,
        repo,
    })
}

/// The root of the one repository a single-repository command works in (`--repo`, see `repos::root_for`).
fn single_root(config: &Path, root: &Path, repo: Option<&str>) -> Result<PathBuf, String> {
    let shell = shared::shell::RealShell {
        interrupted: sandbox::interrupted,
    };
    repos::root_for(config, root, repo, &shell, &mut std::io::stderr().lock())
}

/// Runs one pass against the real sources. The token is read only once the
/// configuration, which checks the token file's mode, has loaded.
fn run_pass(args: &Args) -> Result<(Config, ShadowReport), String> {
    shadow_pass(&args.config, &args.root, args.repo.as_deref())
}

/// `run_pass` for a configuration and root: the daemon records the decisions with it after its loops.
pub(crate) fn shadow_pass(
    config: &Path,
    root: &Path,
    repo: Option<&str>,
) -> Result<(Config, ShadowReport), String> {
    let root = single_root(config, root, repo)?;
    let cfg = team_projects::load_resolved(&root, config)?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let issues = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token)
        .with_repo(cfg.repo.clone());
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let git = gitfacts::GitFacts::new(cfg.worktrees.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let report = shadow::shadow_once(
        &cfg,
        &issues,
        &prs,
        &git,
        &store,
        i64::try_from(now).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok((cfg, report))
}

/// The text `shadow once` prints, and whether it succeeded: not when a project
/// or team, or an issue, could not be read (the table is printed all the same).
fn once_result(report: &ShadowReport, cfg: &Config) -> (String, bool) {
    (status::render_status(report, cfg), report.errors.is_empty())
}

/// Whether this run is a dry run: always, unless `--apply` was given and
/// `owners.json` gives the deploy loop to Kiln. `--apply` without that is
/// refused, so the skill and Kiln never both act.
pub(crate) fn deploy_dry_run(root: &Path, apply: bool) -> Result<bool, String> {
    if !apply {
        return Ok(true);
    }
    match config::owner(root, "deploy")?.as_str() {
        "kiln" => Ok(false),
        owner => Err(format!(
            "--apply is refused: .claude/factory/owners.json gives the deploy loop to \"{owner}\", not \"kiln\"; run without --apply for a dry run"
        )),
    }
}

/// One line of the dry run or the pass for an action.
fn describe(action: &Action) -> String {
    match action {
        Action::PostDeployed {
            identifier,
            merge_sha,
            nothing_to_deploy,
            ..
        } => {
            let note = if *nothing_to_deploy {
                " (nothing to deploy)"
            } else {
                ""
            };
            format!("post deployed{note}, close {identifier} ({merge_sha})")
        }
        Action::HandBack {
            identifier,
            merge_sha,
            ..
        } => format!("hand back {identifier} (deploy failed, {merge_sha})"),
        Action::Finish {
            identifier,
            merge_sha,
            ..
        } => format!("finish {identifier}: close and remove its worktree ({merge_sha})"),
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
        out.push_str(&format!(
            "{}{}\n",
            if waits { "" } else { verb },
            describe(action)
        ));
    }
    for e in &report.plan.errors {
        out.push_str(&format!("error: {e}\n"));
    }
    for f in &report.failures {
        out.push_str(&format!("error: {f}\n"));
    }
    if dry_run {
        out.push_str(
            "dry run: nothing was changed in Linear, the worktrees or the Kiln database (origin/main was fetched: its remote-tracking ref is updated)\n",
        );
    }
    (
        out,
        report.plan.errors.is_empty() && report.failures.is_empty(),
    )
}

/// The Kiln database, opened (and so created) only when applying: a dry run
/// leaves no file or folder behind.
fn open_store(path: &Path, dry_run: bool) -> Result<Option<store::Store>, String> {
    if dry_run {
        return Ok(None);
    }
    store::Store::open(path)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Whether the key may write: its user must be an allowed author, or Kiln's
/// own `deployed` records would not be trusted and every pass would post another.
fn require_allowed_writer(
    linear: &linear::LinearClient,
    allowed_authors: &[String],
) -> Result<(), String> {
    let viewer = linear
        .viewer_id()
        .map_err(|e| format!("the Linear key's user could not be read: {e}"))?;
    if Trust::new(allowed_authors.iter().cloned()).allows(&viewer) {
        return Ok(());
    }
    Err(format!(
        "refused: the Linear key belongs to user {viewer}, who is not in allowed_authors; Kiln's own records would not be trusted"
    ))
}

fn run_deploy(args: &Args) -> Result<bool, String> {
    let largs = loops::LoopArgs {
        config: args.config.clone(),
        root: args.root.clone(),
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    match loops::run_deploy_loop(&largs, loops::Mode::Live, args.apply, &mut out, &mut err) {
        loops::LoopOutcome::Ok { .. } | loops::LoopOutcome::LockBusy => Ok(true),
        loops::LoopOutcome::Errors { .. } => Ok(false),
        loops::LoopOutcome::Refused(message) => Err(message),
    }
}

/// The `[runner]` settings a station command needs, or the exit code and the problems (one per line).
fn station_config_refusal(cfg: &Config) -> Result<&config::RunnerConfig, (u8, String)> {
    cfg.runner()
        .map_err(|problems| (triage_cmd::EXIT_REFUSED, problems.join("\n")))
}

/// Runs a triage command against the real Linear, `sbx`, git and clock. Returns the exit code.
fn run_triage(args: &Args, command: &triage_cmd::TriageCmd) -> Result<u8, String> {
    let root = single_root(&args.config, &args.root, args.repo.as_deref())?;
    let cfg = team_projects::load_resolved(&root, &args.config)?;
    let runner = station_config_refusal(&cfg).map_err(|(_, problems)| problems)?;
    // The read-only key: Linear is only read.
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token)
        .with_repo(cfg.repo.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
    sandbox::install_signal_handlers();
    let sbx = sandbox::Sbx::new(sandbox::Process);
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0)
    };
    let env = triage_cmd::Env {
        cfg: &cfg,
        runner,
        root: &root,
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
        triage_cmd::TriageCmd::Run { identifier } => {
            triage_cmd::station_run(&env, identifier, &mut out, &mut err)
        }
        triage_cmd::TriageCmd::Compare { limit } => {
            triage_cmd::compare(&env, *limit, &mut out, &mut err)
        }
    })
}

/// Why a pass may not run, or `Ok`. A live pass needs `owners.json` to give the intake loop to Kiln and
/// `[intake] enabled = true`, so the skill and Kiln never both act; a dry run needs neither (it writes nothing).
pub(crate) fn intake_refusal(root: &Path, cfg: &Config, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    match config::owner(root, "intake")?.as_str() {
        "kiln" => {}
        owner => {
            return Err(format!(
                "the pass is refused: .claude/factory/owners.json gives the intake loop to \"{owner}\", not \"kiln\"; run with --dry-run, or change the owner at takeover"
            ));
        }
    }
    match cfg.intake() {
        Ok(intake) if intake.enabled => Ok(()),
        Ok(_) => Err(
            "the pass is refused: [intake] enabled is not true in the configuration".to_string(),
        ),
        Err(problems) => Err(format!(
            "the pass is refused: the [intake] section has problems: {}",
            problems.join("; ")
        )),
    }
}

/// `kiln merge once` and `kiln merge clear` against the real Linear, GitHub, git and clock.
fn run_merge(args: &Args, command: MergeCmd) -> Result<bool, String> {
    let mode = match command {
        MergeCmd::Clear => {
            let largs = loops::LoopArgs {
                config: args.config.clone(),
                root: single_root(&args.config, &args.root, args.repo.as_deref())?,
            };
            return loops::run_merge_clear(&largs);
        }
        MergeCmd::Once { dry_run: true } => loops::Mode::DryRun,
        MergeCmd::Once { dry_run: false } => loops::Mode::Live,
    };
    let largs = loops::LoopArgs {
        config: args.config.clone(),
        root: args.root.clone(),
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    match loops::run_merge_loop(&largs, mode, &mut out, &mut err) {
        loops::LoopOutcome::Ok { .. } | loops::LoopOutcome::LockBusy => Ok(true),
        loops::LoopOutcome::Errors { .. } => Ok(false),
        loops::LoopOutcome::Refused(message) => Err(message),
    }
}

/// The exit code of a command: 130 when Ctrl-C or SIGTERM ended it, whatever it answered; else 0 (finished), 1
/// (errors or a stopped batch) or 2 (refused, usage).
fn exit_code(result: &Result<bool, String>, interrupted: bool) -> u8 {
    match (interrupted, result) {
        (true, _) => EXIT_INTERRUPTED,
        (false, Ok(true)) => 0,
        (false, Ok(false)) => 1,
        (false, Err(_)) => 2,
    }
}

/// The intake lock sits beside the database.
pub(crate) fn lock_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("intake.lock")
}

/// Takes the pass lock. `None` (after saying so on `out`) means another pass holds it, which is no failure.
fn pass_lock(path: &Path, out: &mut dyn Write) -> Result<Option<shared::lock::PassLock>, String> {
    let lock = shared::lock::try_lock(path)?;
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
        (false, n) => Some(format!(
            "finished with {n} error{}",
            if n == 1 { "" } else { "s" }
        )),
    }
}

/// Where a finished pass is recorded and read back: the `Store`, or a fake in the tests.
trait PassLog {
    fn record(&self, pass: &store::IntakePass) -> Result<(), String>;
    fn last(&self) -> Result<Option<store::IntakePass>, String>;
}

impl PassLog for store::Store {
    fn record(&self, pass: &store::IntakePass) -> Result<(), String> {
        self.record_intake_pass(pass)
            .map(|_| ())
            .map_err(|e| e.to_string())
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
    let Some(log) = log.filter(|_| !dry_run) else {
        return ok;
    };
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
fn begin_live_pass(
    db_path: &Path,
    out: &mut dyn Write,
) -> Result<Option<(shared::lock::PassLock, store::Store)>, String> {
    begin_live_pass_with(&lock_path(db_path), db_path, out)
}

/// `begin_live_pass` with the lock file of the loop named.
fn begin_live_pass_with(
    lock: &Path,
    db_path: &Path,
    out: &mut dyn Write,
) -> Result<Option<(shared::lock::PassLock, store::Store)>, String> {
    if let Some(parent) = lock.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("{} cannot be created: {e}", parent.display()))?;
    }
    let Some(lock) = pass_lock(lock, out)? else {
        return Ok(None);
    };
    let store = store::Store::open(db_path).map_err(|e| e.to_string())?;
    Ok(Some((lock, store)))
}

/// Stands in for the stations and the faults gate of a dry run, which calls neither.
struct NoStation;

impl intake_pass::Stations for NoStation {
    fn triage(
        &self,
        _: &shared::source::IssueText,
    ) -> intake_pass::Ran<Option<kiln_core::triage::TriageResult>> {
        intake_pass::Ran::Failed("a dry run calls no station".to_string())
    }
    fn plan(
        &self,
        _: &shared::source::IssueText,
        _: &intake_pass::TriageTexts,
        _: kiln_core::triage::Flow,
        _: Option<&str>,
    ) -> intake_pass::Ran<String> {
        intake_pass::Ran::Failed("a dry run calls no station".to_string())
    }
}

impl faults_gate::FaultsCheck for NoStation {
    fn check(&self, _: &str, _: bool) -> faults_gate::FaultsOutcome {
        faults_gate::FaultsOutcome::Unavailable("a dry run checks no plan".to_string())
    }
}

/// `kiln intake once`: Ok(true) when the pass finished (or another one runs), Ok(false) when an error stopped
/// it, Err for a refusal (configuration, owner, self-check, refresh, usage).
fn run_intake(args: &Args, opts: &intake_pass::IntakeOpts) -> Result<bool, String> {
    let largs = loops::LoopArgs {
        config: args.config.clone(),
        root: args.root.clone(),
    };
    let mode = if opts.dry_run {
        loops::Mode::DryRun
    } else {
        loops::Mode::Live
    };
    let restrict = loops_work::Restrict {
        project: opts.project.clone(),
        issue: opts.issue.clone(),
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    answer(loops_work::run_intake_loop(
        &largs, mode, &restrict, opts.max, &mut out, &mut err,
    ))
}

/// `kiln implement once`: the same answers as `run_intake`.
fn run_implement(args: &[String]) -> Result<bool, String> {
    let parsed = implement_cmd::parse(args)?;
    let largs = loops::LoopArgs {
        config: parsed.config,
        root: parsed.root,
    };
    let mode = if parsed.opts.dry_run {
        loops::Mode::DryRun
    } else {
        loops::Mode::Live
    };
    let restrict = loops_work::Restrict {
        project: parsed.opts.project,
        issue: parsed.opts.issue,
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    answer(loops_work::run_implement_loop(
        &largs,
        mode,
        &restrict,
        parsed.opts.max,
        &mut out,
        &mut err,
    ))
}

/// A loop's outcome as the command answers it: another pass holding the lock is no failure.
fn answer(outcome: loops::LoopOutcome) -> Result<bool, String> {
    match outcome {
        loops::LoopOutcome::Ok { .. } | loops::LoopOutcome::LockBusy => Ok(true),
        loops::LoopOutcome::Errors { .. } => Ok(false),
        loops::LoopOutcome::Refused(message) => Err(message),
    }
}

fn run(args: &[String]) -> Result<bool, String> {
    if args.first().map(String::as_str) == Some("daemon") {
        return daemon_cmd::run(args);
    }
    if args.first().map(String::as_str) == Some("implement") {
        return run_implement(args);
    }
    if args.first().map(String::as_str) == Some("gate-sandbox") {
        // Hidden: run by the code flow's steps, never by a person. Exit 0 and 1 are the gate's own; anything else is 2.
        return gate_sandbox::run_cli(args);
    }
    let args = parse(args)?;
    if let Some(opts) = &args.intake {
        return run_intake(&args, opts);
    }
    if let Some(command) = args.merge {
        return run_merge(&args, command);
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
        Some(path) => Some(
            std::fs::read_to_string(path)
                .map_err(|e| format!("{} cannot be read: {e}", path.display()))?,
        ),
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
    // Set only by the handlers a station or merge command installs: the run was ended by Ctrl-C or SIGTERM, and its
    // sandbox was removed on the way out.
    let interrupted = sandbox::interrupted();
    match &result {
        _ if interrupted => eprintln!("kiln: interrupted"),
        Err(message) if !message.is_empty() => eprintln!("{message}"),
        _ => {}
    }
    ExitCode::from(exit_code(&result, interrupted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn once_fails_when_anything_could_not_be_read_and_still_prints_the_table() {
        let cfg = shared::testutil::config(vec![shared::testutil::project("p1", false)]);
        let mut report = ShadowReport {
            decisions: vec![],
            unplaced: vec![],
            errors: vec![],
            at: 1_796_205_600,
        };
        assert!(once_result(&report, &cfg).1);
        report.errors = vec![shadow::ProjectError {
            project: "name-p1".into(),
            message: "CLM-12: boom".into(),
        }];
        let (text, ok) = once_result(&report, &cfg);
        assert!(!ok);
        assert!(
            text.contains("| Issue |")
                && text.contains("Project name-p1 could not be read: CLM-12: boom")
        );
    }

    #[test]
    fn repo_is_read_by_the_five_single_repository_commands_only() {
        for cmd in [
            &["shadow", "once"][..],
            &["shadow", "compare", "s.md"],
            &["station", "run", "triage", "CLM-12"],
            &["triage", "compare"],
            &["merge", "clear"],
        ] {
            let mut a = v(cmd);
            a.extend(v(&["--config", "t.toml", "--repo", "o/r"]));
            assert_eq!(parse(&a).unwrap().repo.as_deref(), Some("o/r"), "{cmd:?}");
            let mut a = v(cmd);
            a.extend(v(&["--config", "t.toml"]));
            assert_eq!(parse(&a).unwrap().repo, None, "{cmd:?}");
            let mut a = v(cmd);
            a.extend(v(&["--config", "t.toml", "--repo"]));
            assert!(parse(&a).unwrap_err().contains("--repo needs"), "{cmd:?}");
        }
        for cmd in [
            &["deploy", "once"][..],
            &["merge", "once"],
            &["intake", "once"],
        ] {
            let mut a = v(cmd);
            a.extend(v(&["--config", "t.toml", "--repo", "o/r"]));
            assert!(
                parse(&a)
                    .unwrap_err()
                    .contains("unexpected argument --repo"),
                "{cmd:?}"
            );
        }
        assert!(
            implement_cmd::parse(&v(&[
                "implement",
                "once",
                "--config",
                "t.toml",
                "--repo",
                "o/r"
            ]))
            .is_err()
        );
    }

    #[test]
    fn usage_names_repo_on_exactly_the_five_commands() {
        let with: Vec<&str> = USAGE.lines().filter(|l| l.contains("--repo")).collect();
        assert_eq!(with.len(), 5, "{with:?}");
        for l in with {
            assert!(l.contains("[--repo <owner/name>]"), "{l}");
            assert!(
                !["deploy", "intake", "implement", "daemon", "merge once"]
                    .iter()
                    .any(|w| l.contains(w)),
                "{l}"
            );
        }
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
        let a = parse(&v(&[
            "shadow", "compare", "s.md", "--config", "t.toml", "--root", "r",
        ]))
        .unwrap();
        assert_eq!(a.status_file, Some(PathBuf::from("s.md")));
    }

    fn root_with_owner(owner: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(owner) = owner {
            std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
            std::fs::write(
                dir.path().join(".claude/factory/owners.json"),
                format!(r#"{{"deploy": "{owner}"}}"#),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_key_whose_user_is_not_an_allowed_author_may_not_write() {
        let url = shared::testutil::serve(|_, req| {
            assert!(req["query"].as_str().unwrap().contains("viewer"));
            (
                200,
                serde_json::json!({"data": {"viewer": {"id": "u-9"}}}).to_string(),
            )
        });
        let client = || linear::LinearClient::new(url.clone(), SecretString::new("k".into()));
        assert_eq!(
            require_allowed_writer(&client(), &v(&["u-1", "u-9"])),
            Ok(())
        );
        let refused = require_allowed_writer(&client(), &v(&["u-1"])).unwrap_err();
        assert!(
            refused.contains("u-9") && refused.contains("allowed_authors"),
            "{refused}"
        );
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
    fn apply_is_refused_when_owners_json_does_not_give_the_deploy_loop_to_kiln() {
        let skill = root_with_owner(Some("skill"));
        let e = deploy_dry_run(skill.path(), true).unwrap_err();
        assert!(
            e.contains("--apply is refused") && e.contains("\"skill\""),
            "{e}"
        );
        // A missing file is an error too, not a default.
        let none = root_with_owner(None);
        assert!(
            deploy_dry_run(none.path(), true)
                .unwrap_err()
                .contains("cannot be read")
        );
    }

    #[test]
    fn a_dry_run_leaves_no_database_file_or_folder_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("kiln.db");
        assert!(open_store(&path, true).unwrap().is_none());
        assert!(!dir.path().join("state").exists());
        assert!(open_store(&path, false).unwrap().is_some());
        assert!(path.exists());
    }

    #[test]
    fn apply_runs_when_owners_json_says_kiln() {
        let kiln = root_with_owner(Some("kiln"));
        assert_eq!(deploy_dry_run(kiln.path(), true), Ok(false));
        // Without --apply the file is not even consulted: still a dry run.
        assert_eq!(deploy_dry_run(kiln.path(), false), Ok(true));
    }

    fn pass(actions: Vec<Action>, errors: &[&str], failures: &[&str]) -> PassReport {
        PassReport {
            plan: deploy_pass::Plan {
                actions,
                errors: errors.iter().map(|e| e.to_string()).collect(),
            },
            failures: failures.iter().map(|e| e.to_string()).collect(),
        }
    }

    #[test]
    fn the_dry_run_prints_one_line_per_action_and_exits_1_on_a_read_error() {
        let actions = vec![
            Action::PostDeployed {
                identifier: "CLM-1".into(),
                branch: "b1".into(),
                merge_sha: "abc".into(),
                body: String::new(),
                nothing_to_deploy: false,
            },
            Action::HandBack {
                identifier: "CLM-2".into(),
                merge_sha: "def".into(),
                body: String::new(),
            },
            Action::Finish {
                identifier: "CLM-3".into(),
                branch: "b3".into(),
                merge_sha: "abc".into(),
            },
            Action::Wait {
                merge_sha: "fed".into(),
                why: "the deploy is still running".into(),
            },
        ];
        let (text, ok) = render_pass(&pass(actions.clone(), &[], &[]), true);
        assert!(ok);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[0].starts_with("would post deployed") && lines[0].contains("CLM-1"));
        assert!(lines[1].starts_with("would hand back CLM-2"));
        assert!(lines[2].starts_with("would finish CLM-3"));
        assert_eq!(lines[3], "wait fed: the deploy is still running");
        assert!(lines[4].starts_with(
            "dry run: nothing was changed in Linear, the worktrees or the Kiln database"
        ));

        let (text, ok) = render_pass(
            &pass(
                actions,
                &["abc: the live site could not be reached (timed out)"],
                &[],
            ),
            true,
        );
        assert!(!ok);
        assert!(
            text.contains("error: abc: the live site could not be reached (timed out)"),
            "{text}"
        );
        // A failed step of an applied pass fails it too, and an empty plan says so.
        let (text, ok) = render_pass(&pass(vec![], &[], &["CLM-9: labelled failed: boom"]), false);
        assert!(
            !ok && text.contains("nothing to do")
                && text.contains("error: CLM-9: labelled failed: boom"),
            "{text}"
        );
    }

    fn cfg_with_intake(enabled: bool) -> Config {
        let mut cfg = shared::testutil::config(vec![shared::testutil::project("p1", false)]);
        cfg.intake = Ok(config::IntakeConfig {
            enabled,
            tools_dir: PathBuf::from("/srv/tools"),
        });
        cfg
    }

    fn root_with_intake_owner(owner: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
        std::fs::write(
            dir.path().join(".claude/factory/owners.json"),
            format!(r#"{{"intake": "{owner}"}}"#),
        )
        .unwrap();
        dir
    }

    fn cfg_with_merge(enabled: bool) -> Config {
        let mut cfg = shared::testutil::config(vec![shared::testutil::project("p1", false)]);
        cfg.merge = Ok(config::MergeConfig {
            enabled,
            integration_dir: PathBuf::from("/srv/w"),
            test_timeout_minutes: 180,
        });
        cfg
    }

    fn root_with_merge_owner(owner: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
        std::fs::write(
            dir.path().join(".claude/factory/owners.json"),
            format!(r#"{{"merge": "{owner}"}}"#),
        )
        .unwrap();
        dir
    }

    #[test]
    fn parse_merge_once_and_clear() {
        let a = parse(&v(&["merge", "once", "--dry-run", "--config", "t.toml"])).unwrap();
        assert_eq!(
            (a.merge, a.root, a.config),
            (
                Some(MergeCmd::Once { dry_run: true }),
                PathBuf::from("."),
                PathBuf::from("t.toml")
            )
        );
        let a = parse(&v(&["merge", "once", "--config", "t.toml", "--root", "r"])).unwrap();
        assert_eq!(
            (a.merge, a.root),
            (Some(MergeCmd::Once { dry_run: false }), PathBuf::from("r"))
        );
        let a = parse(&v(&["merge", "clear", "--config", "t.toml"])).unwrap();
        assert_eq!(a.merge, Some(MergeCmd::Clear));
        assert!(a.intake.is_none() && a.triage.is_none() && !a.deploy);
        // `merge once` takes no --max, `merge clear` no --dry-run; both need --config and a known word.
        assert!(
            parse(&v(&["merge", "once", "--max", "1", "--config", "t.toml"]))
                .unwrap_err()
                .contains("unexpected argument --max")
        );
        assert!(parse(&v(&["merge", "clear", "--dry-run", "--config", "t.toml"])).is_err());
        assert!(
            parse(&v(&["merge", "once"]))
                .unwrap_err()
                .contains("--config is required")
        );
        assert!(parse(&v(&["merge", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["merge", "bogus", "--config", "t.toml"])).is_err());
    }

    #[test]
    fn merge_refusal_needs_owner_kiln_and_enabled() {
        let skill = root_with_merge_owner("skill");
        let e = merge_refusal(&cfg_with_merge(true), skill.path(), false).unwrap_err();
        assert!(
            e.contains("owners.json") && e.contains("\"skill\"") && e.contains("merge loop"),
            "{e}"
        );
        let kiln = root_with_merge_owner("kiln");
        assert_eq!(
            merge_refusal(&cfg_with_merge(true), kiln.path(), false),
            Ok(())
        );
        let e = merge_refusal(&cfg_with_merge(false), kiln.path(), false).unwrap_err();
        assert!(e.contains("[merge] enabled"), "{e}");
        // A missing or bad [merge] section is refused with its problems, not read as "off".
        let e = merge_refusal(&shared::testutil::config(vec![]), kiln.path(), false).unwrap_err();
        assert!(e.contains("[merge] section has problems"), "{e}");
    }

    #[test]
    fn merge_refusal_dry_run_needs_neither() {
        // No owners.json at all, and merge not enabled.
        let none = tempfile::tempdir().unwrap();
        assert_eq!(
            merge_refusal(&cfg_with_merge(false), none.path(), true),
            Ok(())
        );
        assert_eq!(
            merge_refusal(&shared::testutil::config(vec![]), none.path(), true),
            Ok(())
        );
        let skill = root_with_merge_owner("skill");
        assert_eq!(
            merge_refusal(&cfg_with_merge(true), skill.path(), true),
            Ok(())
        );
    }

    #[test]
    fn a_missing_or_malformed_owners_file_refuses_a_live_merge_pass() {
        let none = tempfile::tempdir().unwrap();
        let e = merge_refusal(&cfg_with_merge(true), none.path(), false).unwrap_err();
        assert!(e.contains("cannot be read"), "{e}");
        let bad = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bad.path().join(".claude/factory")).unwrap();
        std::fs::write(bad.path().join(".claude/factory/owners.json"), "{not json").unwrap();
        assert!(
            merge_refusal(&cfg_with_merge(true), bad.path(), false)
                .unwrap_err()
                .contains("not valid JSON")
        );
        // An owners file without the merge key is an error, never a default.
        let intake_only = root_with_owner(Some("kiln"));
        assert!(
            merge_refusal(&cfg_with_merge(true), intake_only.path(), false)
                .unwrap_err()
                .contains("no owner for the merge loop")
        );
    }

    #[test]
    fn owners_json_gives_every_loop_to_kiln() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/factory/owners.json");
        let owners: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for loop_name in ["merge", "deploy", "intake", "implement"] {
            assert_eq!(owners[loop_name], "kiln", "{loop_name}");
        }
    }

    #[test]
    fn intake_once_parses_max_and_dry_run() {
        let a = parse(&v(&["intake", "once", "--config", "t.toml"])).unwrap();
        let o = a.intake.unwrap();
        assert_eq!(
            (o.max, o.dry_run, a.root),
            (None, false, PathBuf::from("."))
        );
        let a = parse(&v(&[
            "intake",
            "once",
            "--max",
            "3",
            "--dry-run",
            "--config",
            "t.toml",
            "--root",
            "r",
        ]))
        .unwrap();
        let o = a.intake.unwrap();
        assert_eq!(
            (o.max, o.dry_run, a.root),
            (Some(3), true, PathBuf::from("r"))
        );
        assert!(parse(&v(&["intake", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["intake", "once", "--bogus", "--config", "t.toml"])).is_err());
        assert!(
            parse(&v(&["intake", "once"]))
                .unwrap_err()
                .contains("--config is required")
        );
    }

    #[test]
    fn once_parses_project_and_issue_options() {
        let intake = parse(&v(&[
            "intake",
            "once",
            "--project",
            "p-1",
            "--issue",
            "CLM-12",
            "--max",
            "2",
            "--config",
            "t.toml",
        ]))
        .unwrap()
        .intake
        .unwrap();
        assert_eq!(
            (
                intake.project.as_deref(),
                intake.issue.as_deref(),
                intake.max,
                intake.dry_run
            ),
            (Some("p-1"), Some("CLM-12"), Some(2), false)
        );
        let only_issue = parse(&v(&[
            "intake",
            "once",
            "--issue",
            "clm-3",
            "--dry-run",
            "--config",
            "t.toml",
        ]))
        .unwrap()
        .intake
        .unwrap();
        assert_eq!(
            (
                only_issue.project,
                only_issue.issue.as_deref(),
                only_issue.dry_run
            ),
            (None, Some("clm-3"), true)
        );
        let none = parse(&v(&["intake", "once", "--config", "t.toml"]))
            .unwrap()
            .intake
            .unwrap();
        assert_eq!((none.project, none.issue), (None, None));
        assert!(
            parse(&v(&["intake", "once", "--project"]))
                .unwrap_err()
                .contains("--project needs")
        );

        let p = implement_cmd::parse(&v(&[
            "implement",
            "once",
            "--issue",
            "CLM-4",
            "--project",
            "p-2",
            "--config",
            "t.toml",
        ]))
        .unwrap();
        assert_eq!(
            (
                p.opts.project.as_deref(),
                p.opts.issue.as_deref(),
                p.opts.max,
                p.opts.dry_run
            ),
            (Some("p-2"), Some("CLM-4"), None, false)
        );
        let none = implement_cmd::parse(&v(&["implement", "once", "--config", "t.toml"])).unwrap();
        assert_eq!((none.opts.project, none.opts.issue), (None, None));
        assert!(
            implement_cmd::parse(&v(&["implement", "once", "--issue"]))
                .unwrap_err()
                .contains("--issue needs")
        );
        assert!(
            USAGE.contains("kiln intake once")
                && USAGE
                    .matches("[--project <linear-project-id>] [--issue <KEY>]")
                    .count()
                    == 2
        );
    }

    #[test]
    fn deploy_and_merge_once_reject_issue_and_project() {
        for command in [
            &["deploy", "once"][..],
            &["merge", "once"][..],
            &["merge", "clear"][..],
            &["shadow", "once"][..],
        ] {
            for option in [["--issue", "CLM-1"], ["--project", "p-1"]] {
                let mut args: Vec<&str> = command.to_vec();
                args.extend(option);
                args.extend(["--config", "t.toml"]);
                let e = parse(&v(&args)).unwrap_err();
                assert!(
                    e.contains(&format!("unexpected argument {}", option[0])),
                    "{args:?}: {e}"
                );
            }
        }
    }

    #[test]
    fn max_zero_is_a_usage_error() {
        for bad in ["0", "x", "-1", "2.5", ""] {
            let e = parse(&v(&["intake", "once", "--max", bad, "--config", "t.toml"])).unwrap_err();
            assert!(
                e.contains("--max must be a whole number above 0"),
                "{bad}: {e}"
            );
        }
        assert!(parse(&v(&["intake", "once", "--max"])).is_err());
    }

    #[test]
    fn a_live_pass_is_refused_when_owners_json_does_not_give_intake_to_kiln() {
        let skill = root_with_intake_owner("skill");
        let e = intake_refusal(skill.path(), &cfg_with_intake(true), false).unwrap_err();
        assert!(
            e.contains("owners.json") && e.contains("\"skill\"") && e.contains("intake"),
            "{e}"
        );
        assert_eq!(
            intake_refusal(
                root_with_intake_owner("kiln").path(),
                &cfg_with_intake(true),
                false
            ),
            Ok(())
        );
    }

    #[test]
    fn a_live_pass_is_refused_when_intake_is_not_enabled() {
        let kiln = root_with_intake_owner("kiln");
        let e = intake_refusal(kiln.path(), &cfg_with_intake(false), false).unwrap_err();
        assert!(e.contains("[intake] enabled"), "{e}");
        // A missing or bad [intake] section is refused with its problems, not read as "off".
        let missing = shared::testutil::config(vec![]);
        let e = intake_refusal(kiln.path(), &missing, false).unwrap_err();
        assert!(e.contains("[intake]"), "{e}");
    }

    #[test]
    fn a_dry_run_needs_neither_and_leaves_no_database_or_lock_behind() {
        // No owners.json at all, and intake not enabled.
        let none = root_with_owner(None);
        assert_eq!(
            intake_refusal(none.path(), &cfg_with_intake(false), true),
            Ok(())
        );
        assert_eq!(
            intake_refusal(none.path(), &shared::testutil::config(vec![]), true),
            Ok(())
        );
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state").join("kiln.db");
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
        assert!(
            intake_refusal(bad.path(), &cfg_with_intake(true), false)
                .unwrap_err()
                .contains("not valid JSON")
        );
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
        assert!(
            pass_lock(
                &dir.path().join("missing").join("intake.lock"),
                &mut Vec::new()
            )
            .is_err()
        );
    }

    #[test]
    fn a_pass_stopped_early_says_why_in_a_fixed_phrase() {
        let clean = intake_pass::IntakeReport::default();
        assert_eq!(stopped_on(&clean, false), None);
        assert_eq!(stopped_on(&clean, true).as_deref(), Some("interrupted"));
        let failed = intake_pass::IntakeReport {
            errors: vec!["CLM-1: secret detail".into(), "x".into()],
            ..clean
        };
        assert_eq!(
            stopped_on(&failed, false).as_deref(),
            Some("finished with 2 errors")
        );
        let one = intake_pass::IntakeReport {
            errors: vec!["x".into()],
            ..Default::default()
        };
        assert_eq!(
            stopped_on(&one, false).as_deref(),
            Some("finished with 1 error")
        );
        assert_eq!(stopped_on(&failed, true).as_deref(), Some("interrupted"));
        let limit = intake_pass::IntakeReport {
            stopped: Some("Claude limit reached".into()),
            errors: vec!["x".into()],
            ..Default::default()
        };
        assert_eq!(
            stopped_on(&limit, false).as_deref(),
            Some("Claude limit reached")
        );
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

    fn finish(
        report: &intake_pass::IntakeReport,
        dry_run: bool,
        interrupted: bool,
        log: Option<&FakeLog>,
    ) -> (bool, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = finish_pass(
            report,
            dry_run,
            (10, 20),
            interrupted,
            log.map(|l| l as &dyn PassLog),
            &mut out,
            &mut err,
        );
        (
            ok,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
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
        assert_eq!(
            log.rows.borrow().clone(),
            vec![store::IntakePass {
                started_at: 10,
                ended_at: 20,
                taken: 2,
                planned: 1,
                handed_back: 1,
                stopped_on: None
            }]
        );
        assert!(
            out.starts_with("Intake: 2 taken, 1 planned, 1 handed back")
                && out.contains("CLM-1 t: plan posted"),
            "{out}"
        );
        assert!(
            out.trim_end()
                .ends_with("2 taken, 1 planned, 1 handed back"),
            "{out}"
        );
        assert!(out.contains("Kiln intake · last pass"), "{out}");
    }

    #[test]
    fn a_dry_run_records_no_row_and_prints_no_status_line() {
        let report = intake_pass::IntakeReport {
            room: "room for 3".into(),
            ..Default::default()
        };
        let log = FakeLog::default();
        // Even when a log is at hand, a dry run leaves no row.
        let (ok, out, _) = finish(&report, true, false, Some(&log));
        assert!(ok && log.rows.borrow().is_empty());
        assert!(
            out.contains("dry run") && !out.contains("Kiln intake"),
            "{out}"
        );
        let (ok, _, _) = finish(&report, true, false, None);
        assert!(ok);
    }

    #[test]
    fn errors_or_an_unwritable_row_make_the_pass_exit_1_and_an_interrupt_is_recorded() {
        let failed = intake_pass::IntakeReport {
            errors: vec!["CLM-1: boom".into()],
            ..Default::default()
        };
        let log = FakeLog::default();
        let (ok, out, _) = finish(&failed, false, false, Some(&log));
        assert!(!ok && out.contains("error: CLM-1: boom"), "{out}");
        assert_eq!(
            log.rows.borrow()[0].stopped_on.as_deref(),
            Some("finished with 1 error")
        );
        let log = FakeLog::default();
        finish(
            &intake_pass::IntakeReport::default(),
            false,
            true,
            Some(&log),
        );
        assert_eq!(
            log.rows.borrow()[0].stopped_on.as_deref(),
            Some("interrupted")
        );
        // A clean pass whose row cannot be written is not a success.
        let broken = FakeLog {
            fail: true,
            ..Default::default()
        };
        let (ok, out, err) = finish(
            &intake_pass::IntakeReport::default(),
            false,
            false,
            Some(&broken),
        );
        assert!(
            !ok && err.contains("the pass could not be recorded: disk full"),
            "{err}"
        );
        assert!(!out.contains("Kiln intake"), "{out}");
    }

    #[test]
    fn a_held_lock_creates_and_migrates_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state").join("kiln.db");
        let (first_lock, _store) = begin_live_pass(&db, &mut Vec::new()).unwrap().unwrap();
        std::fs::remove_file(&db).unwrap();
        let mut out = Vec::new();
        assert!(begin_live_pass(&db, &mut out).unwrap().is_none());
        assert_eq!(String::from_utf8(out).unwrap(), "another pass is running\n");
        assert!(
            !db.exists(),
            "a pass that finds the lock held must not open the database"
        );
        drop(first_lock);
        // A dropped lock may stay held for a moment by a child another test is spawning (see `shared::lock::is_free_soon`).
        let (_lock, _store) = (0..400)
            .find_map(|_| {
                begin_live_pass(&db, &mut Vec::new()).unwrap().or_else(|| {
                    std::thread::sleep(Duration::from_millis(5));
                    None
                })
            })
            .expect("the lock is released");
        assert!(db.exists());
    }

    // ---- merge once and merge clear ----

    use std::cell::{Cell, RefCell};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use shared::shell::{Cmd, CmdOut, Recorder};

    const NOW: i64 = 1_796_205_600;

    /// A repository root with its `batch.py`, a state folder that does not exist yet, a private token file and a
    /// configuration whose paths all sit in one temporary folder.
    struct MergeWorld {
        dir: tempfile::TempDir,
        root: PathBuf,
        cfg: Config,
    }

    impl MergeWorld {
        fn new(owner: Option<&str>, enabled: bool) -> MergeWorld {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let root = base.join("repo");
            std::fs::create_dir_all(root.join(".claude/factory")).unwrap();
            std::fs::write(root.join(".claude/factory/batch.py"), "# batch\n").unwrap();
            if let Some(owner) = owner {
                std::fs::write(
                    root.join(".claude/factory/owners.json"),
                    format!(r#"{{"merge": "{owner}"}}"#),
                )
                .unwrap();
            }
            std::fs::create_dir(base.join("tmp")).unwrap();
            let token = base.join("token");
            std::fs::write(&token, "lin_api_key\n").unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
            let mut cfg = shared::testutil::config(vec![]);
            cfg.allowed_authors = vec!["u-1".into()];
            cfg.main_checkout = root.clone();
            cfg.worktrees = base.join("w");
            cfg.db_path = base.join("state").join("kiln.db");
            cfg.linear_token_file = token;
            cfg.merge = Ok(config::MergeConfig {
                enabled,
                integration_dir: base.join("integration"),
                test_timeout_minutes: 180,
            });
            MergeWorld { dir, root, cfg }
        }

        fn state(&self) -> PathBuf {
            self.cfg.db_path.parent().unwrap().to_path_buf()
        }

        fn tmp(&self) -> PathBuf {
            self.dir.path().join("tmp")
        }
    }

    /// What one run of a merge command did and touched.
    struct Ran {
        result: Result<bool, String>,
        out: String,
        err: String,
        handlers: u32,
        /// The `gh` arguments of every read, in order.
        gh: Vec<String>,
        /// The recorded git and python commands, in order.
        shell: Vec<String>,
        /// Linear request bodies other than the key's user.
        linear: Vec<String>,
    }

    fn cmd_line(c: &Cmd) -> String {
        format!("{} {}", c.program, c.args.join(" "))
    }

    /// A Linear that knows the key's user (`u-1`) and records everything else it is asked.
    fn linear_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let url = shared::testutil::serve(move |_, req| {
            let query = req["query"].as_str().unwrap_or_default().to_string();
            if query.contains("viewer") {
                return (
                    200,
                    serde_json::json!({"data": {"viewer": {"id": "u-1"}}}).to_string(),
                );
            }
            log.lock().unwrap().push(query);
            (200, serde_json::json!({"data": {}}).to_string())
        });
        (url, seen)
    }

    /// Runs a merge command with a `gh` that fails every read, a recorded shell (scripted by `script`) and handlers
    /// that only count.
    fn run_merge_in(w: &MergeWorld, command: MergeCmd, script: Vec<CmdOut>) -> Ran {
        let (url, linear_seen) = linear_server();
        let gh_calls = RefCell::new(Vec::new());
        let gh = || {
            |args: &[String]| -> Result<String, shared::source::SourceError> {
                gh_calls.borrow_mut().push(args.join(" "));
                Err(shared::source::SourceError::Transport("down".into()))
            }
        };
        let recorder = Recorder::new(script);
        let handlers = Cell::new(0);
        let install = || handlers.set(handlers.get() + 1);
        let never = || false;
        let sleep = |_: Duration| {};
        let now = || NOW;
        let tmp = w.tmp();
        let deps = MergeDeps {
            linear_url: &url,
            gh: &gh,
            shell: &recorder,
            install_handlers: &install,
            interrupted: &never,
            sleep: &sleep,
            now: &now,
            tmp: &tmp,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = run_merge_with(&w.cfg, &w.root, command, &deps, &mut out, &mut err);
        Ran {
            result,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
            handlers: handlers.get(),
            gh: gh_calls.borrow().clone(),
            shell: recorder.calls.borrow().iter().map(cmd_line).collect(),
            linear: linear_seen.lock().unwrap().clone(),
        }
    }

    fn worktree_list(w: &MergeWorld) -> CmdOut {
        Recorder::ok(&format!(
            "worktree {}\nHEAD aaaa\nbranch refs/heads/main\n\nworktree /elsewhere/w1\nHEAD bbbb\nbranch refs/heads/x\n\n",
            w.root.display()
        ))
    }

    #[test]
    fn a_refused_merge_pass_creates_no_database() {
        // The owner is the skill: refused before the token is even read (the token file is missing), before any lock
        // or database, and with no handler installed.
        let mut w = MergeWorld::new(Some("skill"), true);
        w.cfg.linear_token_file = w.root.join("no-such-token");
        for command in [MergeCmd::Once { dry_run: false }, MergeCmd::Clear] {
            let ran = run_merge_in(&w, command, vec![]);
            let e = ran.result.unwrap_err();
            assert!(
                e.contains("owners.json") && e.contains("\"skill\"") && e.contains("merge loop"),
                "{e}"
            );
            assert_eq!((ran.handlers, ran.gh.len(), ran.shell.len()), (0, 0, 0));
            assert!(!w.state().exists(), "no state folder, database or lock");
        }
        // Not enabled: the same.
        let w = MergeWorld::new(Some("kiln"), false);
        let e = run_merge_in(&w, MergeCmd::Once { dry_run: false }, vec![])
            .result
            .unwrap_err();
        assert!(e.contains("[merge] enabled"), "{e}");
        assert!(!w.state().exists());
    }

    #[test]
    fn a_held_lock_opens_no_database_and_exits_0() {
        let w = MergeWorld::new(Some("kiln"), true);
        std::fs::create_dir_all(w.state()).unwrap();
        let held = shared::lock::try_lock(&merge_lock_path(&w.cfg.db_path))
            .unwrap()
            .unwrap();
        let ran = run_merge_in(&w, MergeCmd::Once { dry_run: false }, vec![]);
        assert_eq!(ran.result, Ok(true));
        assert_eq!(ran.out, "another pass is running\n");
        assert!(
            !w.cfg.db_path.exists(),
            "a pass that finds the lock held must not open the database"
        );
        assert_eq!(
            (
                ran.handlers,
                ran.gh.len(),
                ran.shell.len(),
                ran.linear.len()
            ),
            (0, 0, 0, 0)
        );
        drop(held);
    }

    #[test]
    fn a_dry_run_takes_no_lock_and_installs_no_handlers() {
        // No owners.json and merge not enabled: a dry run needs neither. The real wiring runs: the worktree list, the
        // pass's reads (every `gh` read fails here), the report. The one effect-looking command is `git fetch`, which
        // `MergeReads` runs through std `Command` and nothing here can record; its observable effects are asserted
        // instead (no state folder, so no database and no lock; no scratch directory left). Every recorded command is
        // a read.
        let w = MergeWorld::new(None, false);
        let ran = run_merge_in(
            &w,
            MergeCmd::Once { dry_run: true },
            vec![worktree_list(&w)],
        );
        assert_eq!(
            ran.result,
            Ok(false),
            "every read failed: the pass has errors, so exit 1; err: {}",
            ran.err
        );
        assert!(
            ran.out.starts_with("kiln merge once (dry run:"),
            "{}",
            ran.out
        );
        assert_eq!(ran.handlers, 0, "a dry run installs no signal handler");
        assert!(
            !w.state().exists(),
            "a dry run creates no state folder, so no database and no lock"
        );
        assert_eq!(
            std::fs::read_dir(w.tmp()).unwrap().count(),
            0,
            "the scratch directory is removed"
        );
        assert_eq!(
            ran.shell,
            [format!(
                "git -C {} worktree list --porcelain",
                w.root.display()
            )]
        );
        assert!(ran.linear.is_empty(), "{:?}", ran.linear);
        assert!(!ran.gh.is_empty(), "the reads ran");
        for call in &ran.gh {
            let words: Vec<&str> = call.split(' ').collect();
            let read = matches!(
                words[..],
                ["api", ..] | ["pr", "view" | "list" | "checks", ..] | ["run", "list" | "view", ..]
            );
            let writes = words.iter().any(|w| {
                matches!(
                    *w,
                    "--method" | "-X" | "-f" | "-F" | "--field" | "--raw-field" | "--input"
                )
            });
            assert!(read && !writes, "an effect-looking gh call: {call}");
        }
        // A live pass would hold the lock: it is free now.
        std::fs::create_dir_all(w.state()).unwrap();
        assert!(shared::lock::is_free_soon(&merge_lock_path(&w.cfg.db_path)));
    }

    #[test]
    fn a_live_pass_records_its_row_and_prints_the_status_line_after_the_writer_check() {
        let w = MergeWorld::new(Some("kiln"), true);
        let ran = run_merge_in(
            &w,
            MergeCmd::Once { dry_run: false },
            vec![worktree_list(&w)],
        );
        // Every read failed: errors, so exit 1, but the pass ran to its end and left its row.
        assert_eq!(ran.result, Ok(false), "err: {}", ran.err);
        assert_eq!(
            ran.handlers, 1,
            "handlers are installed once, for a live pass"
        );
        let store = store::Store::open(&w.cfg.db_path).unwrap();
        let row = store.last_merge_pass().unwrap().unwrap();
        assert_eq!(
            (row.started_at, row.ended_at, row.dispatched, row.merged),
            (NOW, NOW, false, 0)
        );
        assert!(
            row.errors > 0
                && row
                    .stopped_on
                    .as_deref()
                    .is_some_and(|s| s.starts_with("finished with ")),
            "{row:?}"
        );
        assert!(
            ran.out.contains("kiln merge once\n") && ran.out.contains("errors:"),
            "{}",
            ran.out
        );
        assert!(
            ran.out
                .trim_end()
                .lines()
                .last()
                .unwrap()
                .starts_with("merge: "),
            "{}",
            ran.out
        );
        assert_eq!(
            std::fs::read_dir(w.tmp()).unwrap().count(),
            0,
            "the scratch directory is removed"
        );
        assert!(
            shared::lock::is_free_soon(&merge_lock_path(&w.cfg.db_path)),
            "the lock is released"
        );
        assert!(
            ran.shell.iter().all(|c| c.contains("worktree list")),
            "{:?}",
            ran.shell
        );
    }

    #[test]
    fn a_key_that_may_not_write_is_refused_before_the_handlers_and_the_pass() {
        let mut w = MergeWorld::new(Some("kiln"), true);
        w.cfg.allowed_authors = vec!["someone-else".into()];
        let ran = run_merge_in(&w, MergeCmd::Once { dry_run: false }, vec![]);
        assert!(ran.result.unwrap_err().contains("allowed_authors"));
        assert_eq!((ran.handlers, ran.gh.len(), ran.shell.len()), (0, 0, 0));
    }

    #[test]
    fn a_repository_without_batch_py_is_refused_by_the_self_check() {
        let w = MergeWorld::new(None, false);
        std::fs::remove_file(w.root.join(".claude/factory/batch.py")).unwrap();
        let e = run_merge_in(
            &w,
            MergeCmd::Once { dry_run: true },
            vec![worktree_list(&w)],
        )
        .result
        .unwrap_err();
        assert!(e.contains("batch.py"), "{e}");
    }

    #[test]
    fn the_main_checkout_is_the_first_entry_of_the_worktree_list_not_the_directory_given() {
        let list = "worktree /src/cityloom/main\nHEAD aaaa\nbranch refs/heads/main\n\nworktree /src/cityloom/worktrees/x\nHEAD bbbb\n\n";
        assert_eq!(main_dir_from(list), Ok(PathBuf::from("/src/cityloom/main")));
        assert!(main_dir_from("").unwrap_err().contains("worktree list"));
        assert!(main_dir_from("HEAD aaaa\n").is_err());
        // A relative path from git is not a main checkout.
        assert!(main_dir_from("worktree main\n").is_err());
        // Run from a linked worktree, the pass still uses the main checkout git names.
        let w = MergeWorld::new(None, false);
        let elsewhere = w.dir.path().join("elsewhere");
        let ran = run_merge_in(
            &w,
            MergeCmd::Once { dry_run: true },
            vec![Recorder::ok(&format!(
                "worktree {}\n\n",
                elsewhere.display()
            ))],
        );
        assert!(
            ran.result.unwrap_err().contains("batch.py"),
            "the self-check looks in git's main checkout"
        );
    }

    #[test]
    fn the_default_integration_dir_is_made_plain() {
        assert_eq!(
            lexically_normal(Path::new("/a/b/../worktrees/./integration")),
            PathBuf::from("/a/worktrees/integration")
        );
        assert_eq!(lexically_normal(Path::new("/a/b/..")), PathBuf::from("/a"));
        assert_eq!(
            lexically_normal(Path::new("/srv/w")),
            PathBuf::from("/srv/w")
        );
        assert_eq!(lexically_normal(Path::new("/../x")), PathBuf::from("/x"));
    }

    #[test]
    fn merge_clear_closes_the_open_stop() {
        // Clear needs no Linear key: the token file is missing.
        let mut w = MergeWorld::new(Some("kiln"), true);
        w.cfg.linear_token_file = w.root.join("no-such-token");
        std::fs::create_dir_all(w.state()).unwrap();
        let store = store::Store::open(&w.cfg.db_path).unwrap();
        store
            .record_stop(&store::MergeStop {
                id: 0,
                step: "step 7.1, main's last deploy".into(),
                reason: "the deploy is still running".into(),
                integration_pr: Some(50),
                head: None,
                at: NOW - 60,
                cleared_at: None,
            })
            .unwrap();
        let ran = run_merge_in(&w, MergeCmd::Clear, vec![]);
        assert_eq!(ran.result, Ok(true), "{}", ran.err);
        assert!(
            ran.out.contains("closed the open stop")
                && ran.out.contains(
                    "stopped at step 7.1, main's last deploy: the deploy is still running"
                ),
            "{}",
            ran.out
        );
        assert_eq!(store.open_stop().unwrap(), None);
        assert_eq!((ran.handlers, ran.gh.len(), ran.shell.len()), (0, 0, 0));
        assert!(
            shared::lock::is_free_soon(&merge_lock_path(&w.cfg.db_path)),
            "the lock is released"
        );
    }

    #[test]
    fn merge_clear_leaves_the_stop_of_another_repository_open() {
        let mut w = MergeWorld::new(Some("kiln"), true);
        w.cfg.linear_token_file = w.root.join("no-such-token");
        std::fs::create_dir_all(w.state()).unwrap();
        let other = store::Store::open(&w.cfg.db_path)
            .unwrap()
            .scoped("o/other-repository")
            .unwrap();
        let row = store::MergeStop {
            id: 0,
            step: "step 7.1".into(),
            reason: "x".into(),
            integration_pr: Some(50),
            head: None,
            at: NOW - 60,
            cleared_at: None,
        };
        other.record_stop(&row).unwrap();
        let ran = run_merge_in(&w, MergeCmd::Clear, vec![]);
        assert_eq!(ran.out, "no open stop\n", "{}", ran.err);
        assert!(other.open_stop().unwrap().is_some());
    }

    #[test]
    fn merge_clear_with_no_stop_says_so() {
        let mut w = MergeWorld::new(Some("kiln"), true);
        w.cfg.linear_token_file = w.root.join("no-such-token");
        let ran = run_merge_in(&w, MergeCmd::Clear, vec![]);
        assert_eq!(ran.result, Ok(true), "{}", ran.err);
        assert_eq!(ran.out, "no open stop\n");
    }

    #[test]
    fn merge_clear_while_a_pass_runs_clears_nothing_and_says_so() {
        let w = MergeWorld::new(Some("kiln"), true);
        std::fs::create_dir_all(w.state()).unwrap();
        let _held = shared::lock::try_lock(&merge_lock_path(&w.cfg.db_path))
            .unwrap()
            .unwrap();
        let ran = run_merge_in(&w, MergeCmd::Clear, vec![]);
        // Nothing was cleared, so this is not a success.
        assert_eq!(ran.result, Ok(false));
        assert!(
            ran.err.contains("another pass is running") && ran.err.contains("nothing was cleared"),
            "{}",
            ran.err
        );
        assert_eq!(ran.out, "", "the notice is on standard error");
        assert!(!w.cfg.db_path.exists());
    }

    // ---- the host tools a batch needs ----

    fn preflight_run(script: Vec<CmdOut>) -> (Result<(), String>, Vec<Cmd>) {
        let shell = Recorder::new(script);
        let batch = batch_cmd::BatchPy {
            shell: &shell,
            factory_dir: PathBuf::from("/m/.claude/factory"),
        };
        let result = preflight(&batch, &shell);
        let calls = shell.calls.borrow().clone();
        (result, calls)
    }

    fn failed() -> CmdOut {
        CmdOut {
            stdout: String::new(),
            stderr: "no".into(),
            status: Some(1),
        }
    }

    fn all_ok() -> Vec<CmdOut> {
        vec![
            Recorder::ok("ghs_token\n"),
            Recorder::ok(""),
            Recorder::ok("just 1"),
            Recorder::ok("10"),
            Recorder::ok("Server: Docker"),
        ]
    }

    #[test]
    fn the_preflight_passes_when_every_tool_answers_and_never_prints_the_token() {
        let (result, calls) = preflight_run(all_ok());
        assert_eq!(result, Ok(()));
        let lines: Vec<String> = calls.iter().map(cmd_line).collect();
        assert!(
            lines[0].ends_with("factory.py token") && lines[1] == "gh auth status",
            "{lines:?}"
        );
        assert_eq!(
            &lines[2..],
            ["just --version", "npm --version", "docker info"]
        );
        // `gh auth status` is asked as the person.
        assert!(
            calls[1].env_remove.contains(&"GH_TOKEN".to_string())
                && calls[1].env_remove.contains(&"GITHUB_TOKEN".to_string())
        );
    }

    #[test]
    fn the_preflight_refuses_naming_the_tool_that_fails() {
        let at = |n: usize, out: CmdOut| {
            let mut script = all_ok();
            script[n] = out;
            preflight_run(script).0.unwrap_err()
        };
        let e = at(0, failed());
        assert!(e.contains("App key") && !e.contains("ghs_"), "{e}");
        assert!(at(1, failed()).contains("gh auth status"));
        assert!(
            at(
                2,
                CmdOut {
                    stdout: String::new(),
                    stderr: "cannot be run".into(),
                    status: None
                }
            )
            .contains("`just`")
        );
        assert!(at(3, failed()).contains("`npm`"));
        // `docker --version` answers without a daemon, so only `docker info` is asked, and its failure refuses.
        let e = at(4, failed());
        assert!(e.contains("`docker`") && e.contains("docker info"), "{e}");
        // A token that is not one word is no token, and is never quoted.
        let e = at(0, Recorder::ok("two words\n"));
        assert!(e.contains("App key") && !e.contains("two words"), "{e}");
    }

    #[test]
    fn a_refused_dispatch_is_exit_2_and_anything_else_keeps_its_answer() {
        let refused = merge_pass::MergeReport {
            refused: Some("`docker` is not on PATH".into()),
            ..Default::default()
        };
        assert_eq!(
            refused_or(&refused, false),
            Err("refused: `docker` is not on PATH".to_string())
        );
        assert_eq!(
            refused_or(&merge_pass::MergeReport::default(), true),
            Ok(true)
        );
        assert_eq!(
            refused_or(&merge_pass::MergeReport::default(), false),
            Ok(false)
        );
    }

    #[test]
    fn a_live_pass_run_from_a_linked_worktree_is_refused() {
        let w = MergeWorld::new(Some("kiln"), true);
        let elsewhere = w.dir.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join(".claude/factory")).unwrap();
        std::fs::write(elsewhere.join(".claude/factory/batch.py"), "#\n").unwrap();
        let ran = run_merge_in(
            &w,
            MergeCmd::Once { dry_run: false },
            vec![Recorder::ok(&format!(
                "worktree {}\n\n",
                elsewhere.display()
            ))],
        );
        let e = ran.result.unwrap_err();
        assert!(e.contains("--root") && e.contains("main checkout"), "{e}");
        assert_eq!(
            ran.handlers, 1,
            "refused only after the lock and the key, but before any read"
        );
        assert!(ran.gh.is_empty());
    }

    #[test]
    fn the_rows_outcome_is_cut_to_200_characters_whole() {
        let long = "é".repeat(500);
        let report = merge_pass::MergeReport {
            outcome: Some(long),
            ..Default::default()
        };
        let row = merge_row(&report, (1, 2), false);
        assert_eq!(row.outcome.chars().count(), 200);
        assert!(row.outcome.chars().all(|c| c == 'é'));
    }

    #[test]
    fn the_scratch_directory_is_made_under_an_absolute_parent() {
        let w = MergeWorld::new(None, false);
        let link = w.dir.path().join("link");
        std::os::unix::fs::symlink(w.tmp(), &link).unwrap();
        let scratch = Scratch::new(&link).unwrap();
        assert!(
            scratch.0.is_absolute() && !scratch.0.starts_with(&link),
            "{:?}",
            scratch.0
        );
        assert!(Scratch::new(&w.dir.path().join("missing")).is_err());
    }

    // ---- the row, the status line and the exit code ----

    #[derive(Default)]
    struct FakeMergeLog {
        rows: RefCell<Vec<store::MergePass>>,
        stop: Option<store::MergeStop>,
        fail: bool,
    }

    impl MergeLog for FakeMergeLog {
        fn record(&self, pass: &store::MergePass) -> Result<(), String> {
            if self.fail {
                return Err("disk full".to_string());
            }
            self.rows.borrow_mut().push(pass.clone());
            Ok(())
        }
        fn last(&self) -> Result<Option<store::MergePass>, String> {
            Ok(self.rows.borrow().last().cloned())
        }
        fn open_stop(&self) -> Result<Option<store::MergeStop>, String> {
            Ok(self.stop.clone())
        }
    }

    fn finish_merge(
        report: &merge_pass::MergeReport,
        dry_run: bool,
        interrupted: bool,
        log: Option<&FakeMergeLog>,
    ) -> (bool, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = finish_merge_pass(
            report,
            dry_run,
            (NOW, NOW + 125),
            interrupted,
            log.map(|l| l as &dyn MergeLog),
            &mut out,
            &mut err,
        );
        (
            ok,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn finish_pass_records_a_row_for_a_live_pass_only() {
        let report = merge_pass::MergeReport {
            records: vec!["post the merged record of #11 on CLM-1".into()],
            hand_backs: vec!["hand back CLM-2: x".into(), "hand back CLM-3: y".into()],
            dispatched: true,
            merged: 2,
            outcome: Some("Merged: #50 (0.37.0, merge abc)".into()),
            ..Default::default()
        };
        let log = FakeMergeLog::default();
        let (ok, out, err) = finish_merge(&report, false, false, Some(&log));
        assert!(ok && err.is_empty(), "{err}");
        assert_eq!(
            log.rows.borrow().clone(),
            vec![store::MergePass {
                started_at: NOW,
                ended_at: NOW + 125,
                outcome: "Merged: #50 (0.37.0, merge abc)".into(),
                dispatched: true,
                merged: 2,
                records: 1,
                handed_back: 2,
                errors: 0,
                stopped_on: None,
            }]
        );
        assert!(out.starts_with("kiln merge once\n"), "{out}");
        assert_eq!(
            out.lines().last().unwrap(),
            "merge: Merged: #50 (0.37.0, merge abc) at 2026-12-02 10:02:05 UTC"
        );
        // A dry run leaves no row and no status line, even with a log at hand.
        let log = FakeMergeLog::default();
        let (ok, out, _) = finish_merge(&report, true, false, Some(&log));
        assert!(ok && log.rows.borrow().is_empty());
        assert!(
            out.contains("dry run") && !out.contains("\nmerge: "),
            "{out}"
        );
        assert!(finish_merge(&report, true, false, None).0);
        // A row that cannot be written fails the pass and prints no status line.
        let broken = FakeMergeLog {
            fail: true,
            ..Default::default()
        };
        let (ok, out, err) = finish_merge(&report, false, false, Some(&broken));
        assert!(
            !ok && err.contains("the pass could not be recorded: disk full"),
            "{err}"
        );
        assert!(!out.contains("\nmerge: "), "{out}");
    }

    #[test]
    fn a_stopped_outcome_is_exit_1() {
        let report = merge_pass::MergeReport {
            dispatched: true,
            stopped: Some("Stopped at: step 7.1, main's last deploy".into()),
            outcome: Some("Stopped at: step 7.1, main's last deploy".into()),
            notes: vec!["Why: running".into()],
            ..Default::default()
        };
        let stop = store::MergeStop {
            id: 1,
            step: "step 7.1, main's last deploy".into(),
            reason: "running".into(),
            integration_pr: None,
            head: None,
            at: NOW,
            cleared_at: None,
        };
        let log = FakeMergeLog {
            stop: Some(stop),
            ..Default::default()
        };
        let (ok, out, _) = finish_merge(&report, false, false, Some(&log));
        assert!(!ok, "{out}");
        assert_eq!(
            log.rows.borrow()[0].stopped_on.as_deref(),
            Some("Stopped at: step 7.1, main's last deploy")
        );
        assert_eq!(
            out.lines().last().unwrap(),
            "merge: stopped at step 7.1, main's last deploy: running (pass at 2026-12-02 10:02:05 UTC)"
        );
    }

    #[test]
    fn waiting_is_exit_0() {
        let waiting = merge_pass::MergeReport {
            dispatched: true,
            waiting: Some("waiting for CI on #50".into()),
            outcome: Some("waiting for CI on #50".into()),
            ..Default::default()
        };
        let log = FakeMergeLog::default();
        let (ok, out, _) = finish_merge(&waiting, false, false, Some(&log));
        assert!(ok, "{out}");
        assert_eq!(log.rows.borrow()[0].outcome, "waiting for CI on #50");
        assert_eq!(log.rows.borrow()[0].stopped_on, None);
        assert!(
            out.lines()
                .last()
                .unwrap()
                .starts_with("merge: waiting for CI on #50 at "),
            "{out}"
        );
        // Idle and thrown-away batches are no failure either; a pass that did nothing says so in its row.
        let idle = merge_pass::MergeReport {
            outcome: Some("nothing was run: no approved PR".into()),
            ..Default::default()
        };
        assert!(finish_merge(&idle, false, false, Some(&FakeMergeLog::default())).0);
        let thrown = merge_pass::MergeReport {
            dispatched: true,
            outcome: Some("thrown away: step 1: nothing is approved now".into()),
            ..Default::default()
        };
        assert!(finish_merge(&thrown, false, false, Some(&FakeMergeLog::default())).0);
        let log = FakeMergeLog::default();
        assert!(
            finish_merge(
                &merge_pass::MergeReport::default(),
                false,
                false,
                Some(&log)
            )
            .0
        );
        assert_eq!(log.rows.borrow()[0].outcome, "no dispatch");
    }

    #[test]
    fn errors_make_the_merge_pass_exit_1_and_an_interrupt_is_recorded() {
        let failed = merge_pass::MergeReport {
            errors: vec!["CLM-1: boom".into(), "x".into()],
            ..Default::default()
        };
        let log = FakeMergeLog::default();
        let (ok, out, _) = finish_merge(&failed, false, false, Some(&log));
        assert!(!ok && out.contains("- CLM-1: boom"), "{out}");
        assert_eq!(
            (
                log.rows.borrow()[0].errors,
                log.rows.borrow()[0].stopped_on.clone()
            ),
            (2, Some("finished with 2 errors".into()))
        );
        let log = FakeMergeLog::default();
        finish_merge(&merge_pass::MergeReport::default(), false, true, Some(&log));
        assert_eq!(
            log.rows.borrow()[0].stopped_on.as_deref(),
            Some("interrupted")
        );
    }

    #[test]
    fn exit_codes_are_0_1_2_and_130_for_an_interrupt_whatever_the_result() {
        assert_eq!(exit_code(&Ok(true), false), 0);
        assert_eq!(exit_code(&Ok(false), false), 1);
        assert_eq!(exit_code(&Err("refused".into()), false), 2);
        for result in [Ok(true), Ok(false), Err("x".to_string())] {
            assert_eq!(exit_code(&result, true), 130);
        }
    }

    #[test]
    fn anything_else_prints_the_usage() {
        assert!(parse(&v(&["run"])).is_err());
        assert!(parse(&v(&["shadow", "once", "--config", "t", "--bogus"])).is_err());
    }

    #[test]
    fn a_test_that_the_intake_skill_carries_the_owner_guard_line() {
        // The real file, not a copy.
        let Some(root) = crate::shared::testutil::cityloom_root() else {
            return;
        };
        let skill = std::fs::read_to_string(root.join(".claude/skills/factory-intake/SKILL.md"))
            .expect("the intake skill is committed");
        assert!(
            skill.contains(r#"`.claude/factory/owners.json` says `"intake": "kiln"`"#),
            "the guard line names the owners.json key"
        );
        assert!(skill.contains("stop this pass"));
    }

    #[test]
    fn a_test_that_the_merge_skill_carries_the_owner_guard_line() {
        let Some(root) = crate::shared::testutil::cityloom_root() else {
            return;
        };
        let skill = std::fs::read_to_string(root.join(".claude/skills/factory-merge/SKILL.md"))
            .expect("the merge skill is committed");
        assert!(
            skill.contains(r#"`.claude/factory/owners.json` says `"merge": "kiln"`"#),
            "the guard line names the owners.json key"
        );
        assert!(skill.contains("stop this pass"));
    }

    #[test]
    fn a_test_that_the_implement_skill_carries_the_owner_guard_line() {
        let Some(root) = crate::shared::testutil::cityloom_root() else {
            return;
        };
        let skill = std::fs::read_to_string(root.join(".claude/skills/factory-implement/SKILL.md"))
            .expect("the implement skill is committed");
        assert!(
            skill.contains(r#"`.claude/factory/owners.json` says `"implement": "kiln"`"#),
            "the guard line names the owners.json key"
        );
        assert!(
            skill.contains("all three flows") && skill.contains("docs, tests and code"),
            "the guard line names the flows Kiln owns"
        );
        assert!(skill.contains("leave every issue alone, and stop this pass"));
    }
}
