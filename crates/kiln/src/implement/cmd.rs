//! `kiln implement once [--dry-run] [--max N]`: one pass of the implement loop (docs and tests flows), and the wiring of its
//! production parts. The pass itself is `implement::pass`; this module is the command around it: the refusals, the lock, the
//! checks of the host, the row and the status line, and the one place where the real adapters are assembled (`live_pass`).
//!
//! Order of a live pass (each step before the next, so a pass that is refused has touched nothing): the refusal (owner, enabled,
//! sections), the Linear key, the lock, the database, the check that the key may write, `--root` is the main checkout, the signal
//! handlers, the preflight of the host, the source clone and the sandbox, the pass, the row and the status line. A dry run goes
//! no further than the key: no lock, no database file, no handler, no command with an effect.

use std::cell::RefCell;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::accept::OwnerInputs;
use kiln_core::approval::Review;
use kiln_core::code_answers::{ImplementAnswer, RedAnswer};
use kiln_core::implement_answers::{
    EvidenceAnswer, ReviewerAnswer, TestWriterAnswer, WriterAnswer,
};
use kiln_core::import_check::{ImportLimits, Mode};
use kiln_core::pr_text::PrInput;
use kiln_core::trust::Trust;

use crate::config::{Config, GateSandboxConfig, RunnerConfig};
use crate::gates::cmd::{GateCmd, GateVerdict};
use crate::gates::cmd_accept::{AcceptGates, HostAccept};
use crate::gates::cmd_sandbox::{Invocation, RealGates, Steps, real_gates};
use crate::gates::faults::{FaultsCheck, FaultsOutcome, GateFaults};
use crate::gates::sandbox::sweep_stale;
use crate::git::facts::GitFacts;
use crate::git::github::{GhRunner, GitHub, ShellGh};
use crate::git::host::GitHost;
use crate::git::write::{Found, PrError, PrWrite, Pub, PushOutcome};
use crate::implement::evidence::{self, Timing};
use crate::implement::evidence_app::{AppCapturer, RoutedCapturer, SandboxRunner};
use crate::implement::gh::AppGh;
use crate::implement::import::{ImportCtx, ImportRefusal, Imported};
use crate::implement::pass::to_review::{PrReading, ReviewReads};
use crate::implement::pass::{
    Brief, CaptureError, CaptureReq, Captured, Capturer, GateReq, GateState, Gates, GreenReq,
    ImplementEnv, ImplementOpts, ImplementReport, ImplementStations, OwnerRun, PrepareReq,
    Preparer, Publisher, Ran, RedCtx, TestsReq, WorkGit, Written, implement_once, render_report,
};
use crate::implement::real::{ClaudeImplementStations, HostCapturer, HostPub, HostWork};
use crate::implement::workspace::{WorkIssue, Workspace, WorkspaceProblem};
use crate::linear::LinearClient;
use crate::linear::write::{IssueCreator, IssueWriter};
use crate::merge::batch_cmd::BatchPy;
use crate::merge::real::RealPreparer;
use crate::merge::sonar::SonarReads;
use crate::merge::station::PrepOutcome;
use crate::sandbox::{Process, Sandbox, Sbx};
use crate::shared::bgstep::RealSpawner;
use crate::shared::shell::{Cmd, Shell};
use crate::shared::source::{SecretString, SourceError};
use crate::store::{ImplementPass, Store};
use crate::{config, shadow::status, shared::lock};

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Parsed {
    pub config: PathBuf,
    pub root: PathBuf,
    pub opts: ImplementOpts,
}

/// `implement once [--dry-run] [--max N] [--project ID] [--issue KEY] --config <file> [--root <dir>]`.
pub fn parse(args: &[String]) -> Result<Parsed, String> {
    if !matches!(
        (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str)
        ),
        (Some("implement"), Some("once"))
    ) {
        return Err(crate::USAGE.to_string());
    }
    let mut rest = args.iter().skip(2);
    let (mut config, mut root, mut opts) = (None, PathBuf::from("."), ImplementOpts::default());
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
            other => return Err(format!("unexpected argument {other}\n{}", crate::USAGE)),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{}", crate::USAGE))?;
    Ok(Parsed { config, root, opts })
}

/// Why a command may not run, or `Ok`. A live pass needs `owners.json` to give the implement loop and the merge loop to Kiln (the skill's
/// merge loop merges on an `accepted` record), `[implement]
/// enabled = true`, `[implement.sonar]` (the merge station reads Sonar for the head: without it a PR could be ready on CI
/// alone), `[implement.gate_sandbox]` and `[runner]`, so the skill and Kiln never both act; a dry run needs none of them (it writes nothing).
pub fn implement_refusal(root: &Path, cfg: &Config, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    match config::owner(root, "implement")?.as_str() {
        "kiln" => {}
        owner => {
            return Err(format!(
                "the pass is refused: .claude/factory/owners.json gives the implement loop to \"{owner}\", not \"kiln\"; run with --dry-run, or change the owner at takeover"
            ));
        }
    }
    // The skill's merge loop merges on an `accepted` record in a person's place; only Kiln's needs a person's approval.
    match config::owner(root, "merge") {
        Ok(owner) if owner == "kiln" => {}
        Ok(owner) => {
            return Err(format!(
                "the pass is refused: .claude/factory/owners.json gives the merge loop to \"{owner}\", not \"kiln\", and the skill's merge loop would merge on the product owner's `accepted` with no person's approval; give the merge loop to Kiln first"
            ));
        }
        Err(e) => {
            return Err(format!(
                "the pass is refused: the merge loop's owner is not \"kiln\" (the skill's merge loop would merge on `accepted` with no person's approval): {e}"
            ));
        }
    }
    let implement = cfg.implement().map_err(|problems| {
        format!(
            "the pass is refused: the [implement] section has problems: {}",
            problems.join("; ")
        )
    })?;
    if !implement.enabled {
        return Err(
            "the pass is refused: [implement] enabled is not true in the configuration".to_string(),
        );
    }
    if implement.sonar.is_none() {
        return Err(
            "the pass is refused: [implement.sonar] is required while the implement loop is enabled (the merge station reads Sonar for the head)".to_string()
        );
    }
    if implement.gate_sandbox.is_none() {
        return Err(
            "the pass is refused: [implement.gate_sandbox] is required while the implement loop is enabled (the code flow's gates run branch code only in the sandbox)"
                .to_string(),
        );
    }
    cfg.runner().map_err(|problems| {
        format!(
            "the pass is refused: the [runner] section has problems: {}",
            problems.join("; ")
        )
    })?;
    Ok(())
}

/// Why the pass ended other than cleanly, as a fixed phrase for the `implement_passes` row (never an issue's text).
pub fn stopped_on(report: &ImplementReport, interrupted: bool) -> Option<String> {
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
pub trait ImplementLog {
    fn record(&self, pass: &ImplementPass) -> Result<(), String>;
    fn last(&self) -> Result<Option<ImplementPass>, String>;
}

impl ImplementLog for Store {
    fn record(&self, pass: &ImplementPass) -> Result<(), String> {
        self.record_implement_pass(pass)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    fn last(&self) -> Result<Option<ImplementPass>, String> {
        self.last_implement_pass().map_err(|e| e.to_string())
    }
}

/// What follows `implement_once`: prints the report; for a live pass (`log` is `Some`) records its row and prints the status
/// line. Answers whether the pass succeeded: not when it had errors, nor when its row could not be written.
pub fn finish_pass(
    report: &ImplementReport,
    dry_run: bool,
    (started_at, ended_at): (i64, i64),
    interrupted: bool,
    log: Option<&dyn ImplementLog>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let (text, mut ok) = render_report(report, dry_run);
    let _ = write!(out, "{text}");
    // A dry run leaves no row.
    let Some(log) = log.filter(|_| !dry_run) else {
        return ok;
    };
    let row = ImplementPass {
        started_at,
        ended_at,
        advanced: report.advanced,
        handed_back: report.handed_back,
        stopped_on: stopped_on(report, interrupted),
    };
    match log.record(&row).and_then(|()| log.last()) {
        Ok(last) => {
            let _ = writeln!(out, "{}", status::last_implement_pass_line(last.as_ref()));
        }
        Err(e) => {
            let _ = writeln!(err, "the pass could not be recorded: {e}");
            ok = false;
        }
    }
    ok
}

// ------------------------------------------------------------------------------------------------------------ just db

/// The `DATABASE_URL` of the line `export DATABASE_URL=...` that `just db` prints: a `postgres://` URL for the loopback host
/// only, of plain characters. The error never holds the URL (it holds a password, however well known).
pub fn parse_db_url(stdout: &str) -> Result<String, String> {
    let line = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("export DATABASE_URL="))
        .ok_or("`just db` printed no `export DATABASE_URL=` line")?;
    let plain = line
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || ":/@.-_".contains(c));
    let host = line
        .strip_prefix("postgres://")
        .and_then(|rest| rest.rsplit_once('@'))
        .and_then(|(_, target)| target.split_once('/'))
        .filter(|(_, database)| !database.is_empty() && !database.contains('/'))
        .and_then(|(host_port, _)| host_port.split_once(':'))
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map(|(host, _)| host);
    match host {
        Some("127.0.0.1" | "localhost") if plain => Ok(line.to_string()),
        _ => Err("the DATABASE_URL `just db` printed is not a plain postgres:// URL of the loopback host".to_string()),
    }
}

/// The issues' database: `just db` starts (or finds) the one Postgres every workspace uses and says its URL. Asked once per
/// pass, on the first gate that needs it, and kept; run in the main checkout, which holds the justfile.
struct JustDb<'a> {
    shell: &'a dyn Shell,
    dir: &'a Path,
    url: RefCell<Option<String>>,
}

impl JustDb<'_> {
    fn url(&self, _issue: &str, _port: u16) -> Result<String, String> {
        if let Some(url) = self.url.borrow().clone() {
            return Ok(url);
        }
        // The first run may pull the image.
        let mut cmd = Cmd::new("just", &["db"], Duration::from_secs(600));
        cmd.cwd = Some(self.dir.to_path_buf());
        cmd.env_remove = vec!["GH_TOKEN".to_string(), "GITHUB_TOKEN".to_string()];
        let out = self.shell.run(&cmd);
        if out.status != Some(0) {
            return Err(format!(
                "`just db` failed (status {:?}): {}",
                out.status,
                out.stderr.trim().chars().take(300).collect::<String>()
            ));
        }
        let url = parse_db_url(&out.stdout)?;
        *self.url.borrow_mut() = Some(url.clone());
        Ok(url)
    }
}

// --------------------------------------------------------------------------------------------------------- the host

/// The tools the gates and the captures need, and the App's key, checked before a pass starts: a missing one would cost a station
/// run and leave a pushed branch and a hand-back. The token is never kept or printed.
fn preflight(batch: &BatchPy, shell: &dyn Shell, tools_dir: &Path) -> Result<(), String> {
    let limit = Duration::from_secs(30);
    batch.app_token().map(|_| ()).map_err(|e| {
        format!("the GitHub App key is unusable, so no branch can be pushed and no PR opened: {e}")
    })?;
    // As the person: the factory's own tokens are not in the environment.
    let mut auth = Cmd::new("gh", &["auth", "status"], limit);
    auth.env_remove = vec!["GH_TOKEN".to_string(), "GITHUB_TOKEN".to_string()];
    let out = shell.run(&auth);
    if out.status != Some(0) {
        return Err(format!(
            "`gh auth status` failed, so the person is not logged in to gh: {}",
            out.stderr.trim()
        ));
    }
    for tool in ["just", "npm", "npx", "python3"] {
        if shell.run(&Cmd::new(tool, &["--version"], limit)).status != Some(0) {
            return Err(format!(
                "`{tool}` is not on PATH (`{tool} --version` failed), and the gates need it"
            ));
        }
    }
    // `docker --version` answers without a daemon; `docker info` fails when it is down.
    if shell.run(&Cmd::new("docker", &["info"], limit)).status != Some(0) {
        return Err("`docker` is not usable (`docker info` failed: not installed, or its daemon is down), and the gates' database needs it".to_string());
    }
    // `lsof` has no version flag that every system answers to: ask the shell whether it is on PATH (the program is `$0`).
    if shell
        .run(&Cmd::new(
            "sh",
            &["-c", "command -v \"$0\" >/dev/null", "lsof"],
            limit,
        ))
        .status
        != Some(0)
    {
        return Err(
            "`lsof` is not on PATH, and a dead gate cannot be shown to be Kiln's own without it"
                .to_string(),
        );
    }
    let mutants = tools_dir.join("bin").join("cargo-mutants");
    if !mutants.is_file() {
        return Err(format!(
            "{} is missing: the tests gate needs the pinned cargo-mutants",
            mutants.display()
        ));
    }
    Ok(())
}

/// Whether `root` is the main checkout: a live pass derives the worktrees, the gates and the factory scripts from it.
fn require_main_checkout(shell: &dyn Shell, root: &Path) -> Result<(), String> {
    let listed = shell.run(&Cmd::new(
        "git",
        &[
            "-C",
            &root.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ],
        Duration::from_secs(30),
    ));
    if listed.status != Some(0) {
        return Err(format!(
            "`git worktree list` failed in {}: {}",
            root.display(),
            listed.stderr.trim()
        ));
    }
    let main_dir = crate::loops::main_dir_from(&listed.stdout)?;
    if std::fs::canonicalize(&main_dir).unwrap_or_else(|_| main_dir.clone()) != root {
        return Err(format!(
            "a live pass must be run with --root set to the main checkout {} (it was given {}): the worktrees and the gates are derived from it",
            main_dir.display(),
            root.display()
        ));
    }
    Ok(())
}

/// A directory only the user may enter, made when it is missing.
fn private_dir(path: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(path).map_err(|e| format!("{} cannot be made: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{} cannot be made private: {e}", path.display()))?;
    Ok(path.to_path_buf())
}

// ------------------------------------------------------------------------------------------------------------ the run

/// Refreshes the source clone and runs the sandbox self-check; `Err` is why the command is refused.
pub type PrepareHost<'a> = Box<dyn Fn(&RunnerConfig, &mut dyn Write) -> Result<(), String> + 'a>;

/// Assembles the real parts and runs the pass over them (`live_pass`).
pub type LivePass<'a> = Box<dyn Fn(&Live) -> Result<ImplementReport, String> + 'a>;

/// What the command needs from outside.
pub struct ImplementDeps<'a, R: GhRunner> {
    pub linear_url: &'a str,
    /// The person's `gh`, for the pass's reads of GitHub in a dry run.
    pub gh: Box<dyn Fn() -> R + 'a>,
    pub shell: &'a dyn Shell,
    pub install_handlers: Box<dyn Fn() + 'a>,
    pub interrupted: Box<dyn Fn() -> bool + 'a>,
    pub now: Box<dyn Fn() -> i64 + 'a>,
    pub prepare_host: PrepareHost<'a>,
    pub live: LivePass<'a>,
}

/// What the live assembly is given.
pub struct Live<'a> {
    pub cfg: &'a Config,
    /// The main checkout.
    pub root: &'a Path,
    pub shell: &'a dyn Shell,
    pub linear: &'a LinearClient,
    pub store: &'a Store,
    pub secrets: &'a [String],
    pub opts: &'a ImplementOpts,
    pub now: &'a dyn Fn() -> i64,
    pub interrupted: &'a dyn Fn() -> bool,
}

/// How an implement pass ended, when it was not refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImplementEnd {
    /// Another pass holds the lock (said so on `out`): no failure.
    LockBusy,
    /// The pass finished: `ok` is false when it had errors or stopped; `changed` when a live pass moved or handed back an issue.
    Done { ok: bool, changed: bool },
}

/// `kiln implement once`: Ok(true) when the pass finished (or another one runs), Ok(false) when it had errors or stopped, Err
/// for a refusal (configuration, owner, key, host). Refusal first: before the key, the lock or any file is touched.
#[cfg(test)]
pub fn run_with<R: GhRunner>(
    cfg: &Config,
    root: &Path,
    opts: &ImplementOpts,
    deps: &ImplementDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, String> {
    run_end(cfg, root, opts, deps, out, err).map(|end| match end {
        ImplementEnd::LockBusy => true,
        ImplementEnd::Done { ok, .. } => ok,
    })
}

/// `run_with` with how the pass ended, for the loop entry point and the daemon.
pub fn run_end<R: GhRunner>(
    cfg: &Config,
    root: &Path,
    opts: &ImplementOpts,
    deps: &ImplementDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<ImplementEnd, String> {
    implement_refusal(root, cfg, opts.dry_run)?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = LinearClient::new(deps.linear_url.to_string(), token)
        .with_repo(cfg.repo.clone())
        .with_triage_state(cfg.states.triage.clone());
    if opts.dry_run {
        return dry_pass(cfg, &linear, opts, deps, out, err)
            .map(|ok| ImplementEnd::Done { ok, changed: false });
    }

    // The lock first, then the database: a pass that finds the lock held creates and migrates nothing.
    let Some((_lock, store)) =
        crate::begin_live_pass_with(&lock::implement_lock_path(&cfg.db_path), &cfg.db_path, out)?
    else {
        return Ok(ImplementEnd::LockBusy);
    };
    crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
    require_main_checkout(deps.shell, root)?;
    // A station, a gate or a push is running when an interrupt comes: the handlers let the pass end between two steps.
    (deps.install_handlers)();
    let implement = cfg.implement().map_err(|problems| problems.join("; "))?;
    let batch = BatchPy {
        shell: deps.shell,
        factory_dir: root.join(".claude").join("factory"),
    };
    preflight(&batch, deps.shell, &implement.tools_dir)?;
    let runner = cfg.runner().map_err(|problems| problems.join("; "))?;
    (deps.prepare_host)(runner, err)?;

    let started_at = (deps.now)();
    let live = Live {
        cfg,
        root,
        shell: deps.shell,
        linear: &linear,
        store: &store,
        secrets: &secrets,
        opts,
        now: &*deps.now,
        interrupted: &*deps.interrupted,
    };
    let report = (deps.live)(&live)?;
    let ended_at = (deps.now)();
    let ok = finish_pass(
        &report,
        false,
        (started_at, ended_at),
        (deps.interrupted)(),
        Some(&store),
        out,
        err,
    );
    Ok(ImplementEnd::Done {
        ok,
        changed: implement_changed(&report, false),
    })
}

/// Whether an implement pass did something: a live pass that moved an issue at least one step or handed one back.
pub fn implement_changed(report: &ImplementReport, dry_run: bool) -> bool {
    !dry_run && (report.advanced > 0 || report.handed_back > 0)
}

/// A dry run: what each working issue would do next, from reads alone. No lock, no database file (the pass is handed a store
/// that lives in memory and is never written), no handler, no station, no write.
fn dry_pass<R: GhRunner>(
    cfg: &Config,
    linear: &LinearClient,
    opts: &ImplementOpts,
    deps: &ImplementDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, String> {
    let store = Store::open(Path::new(":memory:")).map_err(|e| e.to_string())?;
    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let prs = GitHub::new(cfg.repo.clone(), (deps.gh)());
    let facts = GitFacts::new(cfg.worktrees.clone());
    let idle = Idle;
    let env = ImplementEnv {
        cfg,
        trust: &trust,
        issues: linear,
        reader: linear,
        prs: &prs,
        worktrees: &facts,
        writer: &idle,
        creator: &idle,
        stations: &idle,
        faults: &idle,
        git: &idle,
        pubr: &idle,
        gates: &idle,
        capture: &idle,
        prepare: &idle,
        accept: &idle,
        accept_gates: &idle,
        open_prs: &prs,
        store: &store,
        now: &*deps.now,
        interrupted: &*deps.interrupted,
        secrets: &[],
    };
    let started_at = (deps.now)();
    let report = implement_once(&env, opts);
    let ended_at = (deps.now)();
    Ok(finish_pass(
        &report,
        true,
        (started_at, ended_at),
        (deps.interrupted)(),
        None,
        out,
        err,
    ))
}

/// The real pass's gates: the docs gate on the host, red, green and tests in the gate sandbox, all under one limit on heavy steps.
/// Branch code never runs on the host.
fn assemble_gates<'a>(
    cfg: &'a Config,
    gate: &'a GateCmd,
    steps: Steps<'a>,
    database: &'a dyn Fn(&str, u16) -> Result<String, String>,
    sandbox_cfg: &GateSandboxConfig,
    restricted_uid: u32,
    invocation: Invocation,
) -> RealGates<'a> {
    real_gates(
        cfg,
        gate,
        steps,
        database,
        sandbox_cfg,
        restricted_uid,
        invocation,
    )
}

/// Removes the gate sandboxes a crashed pass left (those of the Kiln prefix and old enough to be dead, as at the start of
/// every gate job). A failure is written to `err` and goes no further: the next gate job sweeps again.
fn start_up_sweep(sandbox: &dyn Sandbox, cfg: &GateSandboxConfig, now: i64, err: &mut dyn Write) {
    match sweep_stale(sandbox, now, cfg, Duration::ZERO) {
        Ok(sweep) => {
            for (name, why) in &sweep.failed {
                let _ = writeln!(
                    err,
                    "kiln: stale gate sandbox {name} was not removed: {why}"
                );
            }
            let _ = writeln!(
                err,
                "stale gate sandboxes: {} removed, {} not removed",
                sweep.removed.len(),
                sweep.failed.len()
            );
        }
        Err(why) => {
            let _ = writeln!(
                err,
                "kiln: the gate sandboxes could not be listed, so none was swept: {why}"
            );
        }
    }
}

// ------------------------------------------------------------------------------------------------------- the live parts

/// The real parts of the pass, assembled: stations in the sandbox, gates as detached host processes, the worktree, the
/// captures, the App's pushes and PR writes, the merge station and its GitHub reads, Sonar and the faults gate.
pub fn live_pass(live: &Live, config_file: &Path) -> Result<ImplementReport, String> {
    let cfg = live.cfg;
    let shell = live.shell;
    let implement = cfg.implement().map_err(|problems| problems.join("; "))?;
    let runner = cfg.runner().map_err(|problems| problems.join("; "))?;
    let sonar_cfg = implement
        .sonar
        .as_ref()
        .ok_or("[implement.sonar] is required")?;
    let sonar = SonarReads {
        base_url: sonar_cfg.base_url.clone(),
        project_key: sonar_cfg.project_key.clone(),
        token: sonar_cfg
            .token_file
            .as_deref()
            .map(SecretString::from_file)
            .transpose()
            .map_err(|e| e.to_string())?,
    };
    let gate =
        GateCmd::from_config(cfg).map_err(|e| format!("the gates cannot be set up: {e:?}"))?;
    let import_scratch = private_dir(&implement.scratch_dir.join("import"))?;
    let faults_scratch = private_dir(&implement.scratch_dir.join("faults"))?;
    let limits = ImportLimits {
        max_bytes: implement.max_import_bytes,
        max_files: 500,
    };

    // The App's installation token is fetched afresh by every command that needs it and is in that command's environment alone.
    let batch = BatchPy {
        shell,
        factory_dir: live.root.join(".claude").join("factory"),
    };
    let token = || batch.app_token();
    let main_git = || GitHost {
        shell,
        repo: live.root.to_path_buf(),
    };

    let sandbox = Sbx::new(Process);
    let stations = ClaudeImplementStations {
        cfg,
        runner,
        root: live.root,
        sandbox: &sandbox,
        store: live.store,
        now: live.now,
        secrets: live.secrets,
    };
    let just_db = JustDb {
        shell,
        dir: live.root,
        url: RefCell::new(None),
    };
    let database = |issue: &str, port: u16| just_db.url(issue, port);
    // Branch code runs only in the gate sandbox: its gates cannot be had without its settings, and the docs gate stays on the host.
    let sandbox_cfg = implement
        .gate_sandbox
        .as_ref()
        .ok_or("[implement.gate_sandbox] is required")?;
    start_up_sweep(&sandbox, sandbox_cfg, (live.now)(), &mut std::io::stderr());
    let invocation = Invocation {
        exe: std::env::current_exe()
            .map_err(|e| format!("Kiln's own executable cannot be found: {e}"))?,
        config_file: config_file.to_path_buf(),
        root: live.root.to_path_buf(),
    };
    let steps = Steps {
        store: live.store,
        spawner: &RealSpawner,
        heavy_limit: implement.heavy_limit,
    };
    let gates = assemble_gates(
        cfg,
        &gate,
        steps,
        &database,
        sandbox_cfg,
        runner.restricted_uid,
        invocation,
    );
    let git = HostWork {
        cfg,
        main_git: main_git(),
        shell,
        // `ensure_workspace` takes the store by `&mut`: this is the pass's second connection.
        store: RefCell::new(Store::open(&cfg.db_path).map_err(|e| e.to_string())?),
        limits: limits.clone(),
        scratch: &import_scratch,
    };
    let evidence_env = evidence::Env {
        shell,
        spawner: &RealSpawner,
        answers: &evidence::http_answers,
        parent_env: std::env::vars().collect(),
        secrets: live.secrets.to_vec(),
        timing: Timing::default(),
    };
    let host_capture = HostCapturer {
        gate: &gate,
        env: &evidence_env,
        store: live.store,
        heavy_limit: implement.heavy_limit,
    };
    // The code flow's evidence is the running app, captured in the app sandbox: the host never runs the branch's code or the app.
    let app_runner = SandboxRunner {
        sandbox: &sandbox,
        cfg: sandbox_cfg,
        now: live.now,
    };
    let app_capture = AppCapturer {
        gate: &gate,
        runner: &app_runner,
        store: live.store,
        heavy_limit: implement.heavy_limit,
        main: live.root.to_path_buf(),
        base: format!("origin/{}", cfg.github_base),
        restricted_uid: runner.restricted_uid,
        timeout: Duration::from_secs(u64::from(sandbox_cfg.app_timeout_min) * 60),
        secrets: live.secrets.to_vec(),
    };
    let capture = RoutedCapturer {
        host: &host_capture,
        app: &app_capture,
    };
    let publisher = Pub {
        git: main_git(),
        shell,
        token: &token,
        repo: &cfg.repo,
        base: &cfg.github_base,
        evidence_branch: &cfg.evidence_branch,
    };
    let pubr = HostPub {
        publisher: &publisher,
    };
    let app = AppGh {
        shell,
        token: &token,
        repo: &cfg.repo,
        evidence_branch: &cfg.evidence_branch,
        main: main_git(),
    };
    let prepare = RealPreparer {
        cfg,
        shell,
        pr: &app,
        sonar: Some(&sonar),
        publisher: &publisher,
        runner: &stations,
        gates: &gates,
        store: live.store,
        limits,
        scratch: &import_scratch,
        secrets: live.secrets,
        now: live.now,
    };
    let faults = GateFaults {
        runner: &Process,
        clone: runner.source_repo.clone(),
        tools_dir: implement.tools_dir.clone(),
        scratch: faults_scratch,
    };
    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let prs = GitHub::new(cfg.repo.clone(), ShellGh { shell });
    let facts = GitFacts::new(cfg.worktrees.clone());
    let accept_gates = HostAccept {
        main: live.root.to_path_buf(),
        parent_env: std::env::vars().collect(),
        shell,
    };
    let env = ImplementEnv {
        cfg,
        trust: &trust,
        issues: live.linear,
        reader: live.linear,
        prs: &prs,
        worktrees: &facts,
        writer: live.linear,
        creator: live.linear,
        stations: &stations,
        faults: &faults,
        git: &git,
        pubr: &pubr,
        gates: &gates,
        capture: &capture,
        prepare: &prepare,
        accept: &app,
        accept_gates: &accept_gates,
        open_prs: &prs,
        store: live.store,
        now: live.now,
        interrupted: live.interrupted,
        secrets: live.secrets,
    };
    Ok(implement_once(&env, live.opts))
}

// ------------------------------------------------------------------------------------------------------ the dry run's parts

/// Stands in for every part of a dry run that would act: each answers that a dry run does none of it. The pass reads before
/// it acts and a dry run stops at the reads, so none of these is called; if one were, nothing happens and the pass says why.
struct Idle;

const IDLE: &str = "a dry run does nothing with an effect";

fn idle<T>() -> Result<T, String> {
    Err(IDLE.to_string())
}

impl ImplementStations for Idle {
    fn writer(&self, _: &Brief, _: Option<&str>) -> Ran<Written<WriterAnswer>> {
        Ran::Failed(IDLE.to_string())
    }
    fn reviewer(&self, _: &Brief, _: u32, _: &str) -> Ran<ReviewerAnswer> {
        Ran::Failed(IDLE.to_string())
    }
    fn evidence_check(&self, _: &Brief, _: &Captured) -> Ran<EvidenceAnswer> {
        Ran::Failed(IDLE.to_string())
    }
    fn test_writer(&self, _: &Brief, _: &str, _: &str) -> Ran<Written<TestWriterAnswer>> {
        Ran::Failed(IDLE.to_string())
    }
    fn replan(&self, _: &Brief, _: &str) -> Ran<String> {
        Ran::Failed(IDLE.to_string())
    }
    fn red_test_writer(&self, _: &Brief, _: Option<&str>) -> Ran<Written<RedAnswer>> {
        Ran::Failed(IDLE.to_string())
    }
    fn implement(&self, _: &Brief, _: &RedCtx, _: Option<&str>) -> Ran<Written<ImplementAnswer>> {
        Ran::Failed(IDLE.to_string())
    }
    fn product_owner(&self, _: &OwnerInputs, _: &str, _: u16, _: &Path, _: &Path) -> Ran<OwnerRun> {
        Ran::Failed(IDLE.to_string())
    }
}

impl AcceptGates for Idle {
    fn accept_scope(&self, _: &str, _: &Path, _: &str) -> GateVerdict {
        GateVerdict::NoVerdict
    }
    fn verdict(&self, _: &Path, _: &Path, _: &Path) -> GateVerdict {
        GateVerdict::NoVerdict
    }
    fn no_past_conflict(&self, _: &Path, _: &str, _: &str, _: &[String]) -> bool {
        false
    }
}

impl WorkGit for Idle {
    fn ensure_workspace(&self, _: &WorkIssue, _: i64) -> Result<Workspace, WorkspaceProblem> {
        Err(WorkspaceProblem::Error(IDLE.to_string()))
    }
    fn owe_setup(&self, _: &WorkIssue, _: &Path) -> Result<(), String> {
        idle()
    }
    fn import(
        &self,
        _: &Path,
        _: Mode,
        _: &[u8],
        _: &str,
        _: &ImportCtx,
    ) -> Result<Imported, ImportRefusal> {
        Err(ImportRefusal(vec![IDLE.to_string()]))
    }
    fn changed_files(&self, _: &Path) -> Result<Vec<String>, String> {
        idle()
    }
    fn last_red_commit(&self, _: &Path, _: &str) -> Option<String> {
        None
    }
    fn merge_base(&self, _: &Path) -> Result<String, String> {
        idle()
    }
    fn is_ancestor(&self, _: &Path, _: &str, _: &str) -> bool {
        false
    }
}

impl Gates for Idle {
    fn database_url(&self, _: &str, _: u16) -> Result<String, String> {
        idle()
    }
    fn docs(&self, _: &GateReq) -> GateState {
        GateState::Error(IDLE.to_string())
    }
    fn red(&self, _: &GateReq) -> GateState {
        GateState::Error(IDLE.to_string())
    }
    fn green(&self, _: &GreenReq) -> GateState {
        GateState::Error(IDLE.to_string())
    }
    fn tests(&self, _: &TestsReq) -> GateState {
        GateState::Error(IDLE.to_string())
    }
    fn full_report(&self, _: &GateReq) -> Result<String, String> {
        idle()
    }
    fn release(&self, _: &str, _: &str) {}
    fn sweep(&self, _: i64) -> Vec<String> {
        Vec::new()
    }
}

impl Capturer for Idle {
    fn capture(&self, _: &CaptureReq) -> Result<Captured, CaptureError> {
        Err(CaptureError::Gap(IDLE.to_string()))
    }
}

impl Publisher for Idle {
    fn remote_head(&self, _: &Path, _: &str) -> Result<Option<String>, String> {
        idle()
    }
    fn push_branch(&self, _: &Path, _: &str) -> PushOutcome {
        PushOutcome::Rejected(IDLE.to_string())
    }
    fn publish_evidence(
        &self,
        _: &str,
        _: &str,
        _: &Path,
        _: &[String],
    ) -> Result<Vec<String>, String> {
        idle()
    }
    fn publish_accept(
        &self,
        _: &str,
        _: &str,
        _: u32,
        _: &Path,
        _: &[String],
    ) -> Result<Vec<String>, String> {
        idle()
    }
    fn find_pr(&self, _: &str) -> Result<Found, PrError> {
        Err(PrError::Failed(IDLE.to_string()))
    }
    fn open_or_edit_pr(&self, _: &str, _: &str, _: &PrInput) -> Result<PrWrite, PrError> {
        Err(PrError::Failed(IDLE.to_string()))
    }
    fn edit_pr(&self, _: u64, _: &PrInput) -> Result<(), PrError> {
        Err(PrError::Failed(IDLE.to_string()))
    }
    fn set_owner_block(&self, _: u64, _: Option<&str>) -> Result<(), PrError> {
        Err(PrError::Failed(IDLE.to_string()))
    }
}

impl Preparer for Idle {
    fn prepare(&self, _: &PrepareReq) -> PrepOutcome {
        PrepOutcome::Waiting(IDLE.to_string())
    }
}

impl ReviewReads for Idle {
    fn pr(&self, _: u64) -> Result<PrReading, String> {
        idle()
    }
    fn reviews(&self, _: u64) -> Result<Vec<Review>, String> {
        idle()
    }
    fn evidence_files(&self, _: &str, _: &str) -> Result<Vec<String>, String> {
        idle()
    }
}

impl FaultsCheck for Idle {
    fn check(&self, _: &str, _: bool) -> FaultsOutcome {
        FaultsOutcome::Unavailable(IDLE.to_string())
    }
}

impl IssueWriter for Idle {
    fn post_comment(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
    fn set_state(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
    fn add_label(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
    fn remove_label(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
}

impl IssueCreator for Idle {
    fn create_in_triage(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
    fn find_filed(&self, _: &str, _: &str) -> Result<Option<String>, SourceError> {
        Err(SourceError::Command(IDLE.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use crate::shared::shell::{CmdOut, Recorder};
    use crate::shared::testutil::{config as test_config, project, serve};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_takes_once_dry_run_max_config_and_root() {
        let p = parse(&v(&["implement", "once", "--config", "t.toml"])).unwrap();
        assert_eq!(
            p,
            Parsed {
                config: "t.toml".into(),
                root: ".".into(),
                opts: ImplementOpts::default()
            }
        );
        let p = parse(&v(&[
            "implement",
            "once",
            "--dry-run",
            "--max",
            "3",
            "--config",
            "t.toml",
            "--root",
            "r",
        ]))
        .unwrap();
        assert_eq!(
            p,
            Parsed {
                config: "t.toml".into(),
                root: "r".into(),
                opts: ImplementOpts {
                    max: Some(3),
                    dry_run: true,
                    ..Default::default()
                }
            }
        );
    }

    #[test]
    fn parse_refuses_max_zero_a_missing_config_and_anything_else() {
        assert!(
            parse(&v(&["implement", "once", "--max", "0", "--config", "t"]))
                .unwrap_err()
                .contains("above 0")
        );
        assert!(
            parse(&v(&["implement", "once", "--max", "x", "--config", "t"]))
                .unwrap_err()
                .contains("--max")
        );
        assert!(
            parse(&v(&["implement", "once"]))
                .unwrap_err()
                .contains("--config is required")
        );
        assert!(
            parse(&v(&["implement", "once", "--apply", "--config", "t"]))
                .unwrap_err()
                .contains("unexpected argument --apply")
        );
        assert!(parse(&v(&["implement", "clear", "--config", "t"])).is_err());
        assert!(
            parse(&v(&["implement", "once", "--config"]))
                .unwrap_err()
                .contains("--config needs a file")
        );
    }

    // ---------------------------------------------------------------------------------------------------- the world

    /// A root with an owners file, a configuration, a key file and a database path that does not exist yet.
    struct Fixture {
        tmp: tempfile::TempDir,
        root: PathBuf,
        cfg: Config,
    }

    fn implement_config(tmp: &Path, sonar: bool) -> config::ImplementConfig {
        config::ImplementConfig {
            enabled: true,
            scratch_dir: tmp.join("scratch"),
            logs_dir: tmp.join("logs"),
            tools_dir: tmp.join("tools"),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            max_import_bytes: 1 << 20,
            sonar: sonar.then(|| config::SonarConfig {
                base_url: "https://sonarcloud.io".into(),
                project_key: "k".into(),
                token_file: None,
            }),
            gate_sandbox: Some(config::GateSandboxConfig {
                cpus: 4,
                memory: "8g".into(),
                red_timeout_min: 30,
                green_timeout_min: 90,
                app_timeout_min: 45,
                provision_script: tmp.join("provision.sh"),
                tiles_dir: tmp.join("tiles"),
                registries: vec!["index.crates.io".into()],
                template: None,
            }),
        }
    }

    fn runner_config(tmp: &Path) -> RunnerConfig {
        RunnerConfig {
            model: "m".into(),
            cpus: 2,
            memory: "4g".into(),
            timeout_seconds: 60,
            source_repo: tmp.join("clone"),
            source_remote: "origin".into(),
            restricted_uid: 1000,
            claude_allowed_tools: vec![],
            per_station: Default::default(),
        }
    }

    impl Fixture {
        fn new(owner: Option<&str>) -> Fixture {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap().join("main");
            std::fs::create_dir_all(root.join(".claude/factory")).unwrap();
            if let Some(owner) = owner {
                std::fs::write(
                    root.join(".claude/factory/owners.json"),
                    format!(r#"{{"implement": "{owner}", "merge": "kiln"}}"#),
                )
                .unwrap();
            }
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let mut cfg = test_config(vec![project("p1", false)]);
            cfg.allowed_authors = vec!["u-1".into()];
            cfg.db_path = base.join("state").join("kiln.db");
            // The key file does not exist until a test writes it: a test that reads it by mistake fails on that.
            cfg.linear_token_file = base.join("linear-token");
            cfg.worktrees = base.join("worktrees");
            cfg.implement = Ok(implement_config(&base, true));
            cfg.runner = Ok(runner_config(&base));
            Fixture { root, cfg, tmp }
        }

        fn base(&self) -> PathBuf {
            std::fs::canonicalize(self.tmp.path()).unwrap()
        }

        fn with_key(&self) {
            std::fs::write(&self.cfg.linear_token_file, "lin_api_secret\n").unwrap();
        }

        /// Every path under the temporary folder, so a test can say nothing was created.
        fn listing(&self) -> Vec<String> {
            fn walk(dir: &Path, out: &mut Vec<String>) {
                let mut entries: Vec<_> = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                entries.sort();
                for path in entries {
                    out.push(path.display().to_string());
                    if path.is_dir() {
                        walk(&path, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.base(), &mut out);
            out
        }
    }

    /// What a test watches: the calls the command made, and what the fakes answer.
    struct Probe {
        shell: Recorder,
        handlers: Cell<u32>,
        hosts: Cell<u32>,
        host_answer: RefCell<Result<(), String>>,
        lives: Cell<u32>,
        report: RefCell<ImplementReport>,
        stop: Cell<bool>,
    }

    impl Probe {
        fn new(script: Vec<CmdOut>) -> Probe {
            Probe {
                shell: Recorder::new(script),
                handlers: Cell::new(0),
                hosts: Cell::new(0),
                host_answer: RefCell::new(Ok(())),
                lives: Cell::new(0),
                report: RefCell::new(ImplementReport::default()),
                stop: Cell::new(false),
            }
        }

        fn deps<'a>(&'a self, linear_url: &'a str) -> ImplementDeps<'a, ShellGh<'a>> {
            ImplementDeps {
                linear_url,
                gh: Box::new(|| ShellGh { shell: &self.shell }),
                shell: &self.shell,
                install_handlers: Box::new(|| self.handlers.set(self.handlers.get() + 1)),
                interrupted: Box::new(|| self.stop.get()),
                now: Box::new(|| 1_796_205_600),
                prepare_host: Box::new(|_, _| {
                    self.hosts.set(self.hosts.get() + 1);
                    self.host_answer.borrow().clone()
                }),
                live: Box::new(|_| {
                    self.lives.set(self.lives.get() + 1);
                    Ok(self.report.borrow().clone())
                }),
            }
        }

        fn programs(&self) -> Vec<String> {
            self.shell
                .calls
                .borrow()
                .iter()
                .map(|c| format!("{} {}", c.program, c.args.join(" ")))
                .collect()
        }
    }

    fn opts(dry_run: bool) -> ImplementOpts {
        ImplementOpts {
            max: None,
            dry_run,
            ..Default::default()
        }
    }

    /// A Linear that answers the key's user and an empty list of issues.
    fn linear(viewer: &'static str) -> String {
        serve(move |_, request| {
            let query = request["query"].as_str().unwrap_or_default();
            let data = if query.contains("viewer") {
                serde_json::json!({ "viewer": { "id": viewer } })
            } else {
                serde_json::json!({ "issues": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } } })
            };
            (200, serde_json::json!({ "data": data }).to_string())
        })
    }

    fn run(
        f: &Fixture,
        probe: &Probe,
        url: &str,
        opts: &ImplementOpts,
    ) -> (Result<bool, String>, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = run_with(&f.cfg, &f.root, opts, &probe.deps(url), &mut out, &mut err);
        (
            result,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    // ---------------------------------------------------------------------------------------------------- refusals

    #[test]
    fn a_refused_command_is_exit_2_and_creates_nothing_and_reads_no_key() {
        let skill = Fixture::new(Some("skill"));
        let mut disabled = Fixture::new(Some("kiln"));
        disabled.cfg.implement = Ok(config::ImplementConfig {
            enabled: false,
            ..implement_config(&disabled.base(), true)
        });
        let mut bad = Fixture::new(Some("kiln"));
        bad.cfg.implement = Err(vec!["rounds.green is missing".to_string()]);
        let mut no_sonar = Fixture::new(Some("kiln"));
        no_sonar.cfg.implement = Ok(implement_config(&no_sonar.base(), false));
        let mut no_sandbox = Fixture::new(Some("kiln"));
        no_sandbox.cfg.implement = Ok(config::ImplementConfig {
            gate_sandbox: None,
            ..implement_config(&no_sandbox.base(), true)
        });
        let mut no_runner = Fixture::new(Some("kiln"));
        no_runner.cfg.runner = Err(vec!["[runner] model is missing".to_string()]);
        let no_owner = Fixture::new(None);

        let cases = [
            (&skill, "gives the implement loop to \"skill\""),
            (&disabled, "[implement] enabled is not true"),
            (&bad, "rounds.green is missing"),
            (&no_sonar, "[implement.sonar] is required"),
            (&no_sandbox, "[implement.gate_sandbox] is required"),
            (&no_runner, "[runner] model is missing"),
            (&no_owner, "owners.json"),
        ];
        for (f, expected) in cases {
            let before = f.listing();
            let probe = Probe::new(vec![]);
            let (result, out, _) = run(f, &probe, "http://127.0.0.1:1/graphql", &opts(false));
            let why = result.clone().unwrap_err();
            assert!(why.contains(expected), "{expected:?} not in {why:?}");
            // The key file does not exist: had it been read, the refusal would have said so.
            assert!(
                !why.contains("cannot be read: No such file") || expected == "owners.json",
                "{why}"
            );
            assert_eq!(
                (crate::exit_code(&result, false), out.as_str()),
                (2, ""),
                "{expected}"
            );
            assert_eq!(f.listing(), before, "{expected}: something was created");
            assert!(probe.shell.calls.borrow().is_empty());
            assert_eq!(
                (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
                (0, 0, 0)
            );
        }
    }

    #[test]
    fn a_live_implement_refuses_without_gate_sandbox_settings() {
        let mut f = Fixture::new(Some("kiln"));
        f.cfg.implement = Ok(config::ImplementConfig {
            gate_sandbox: None,
            ..implement_config(&f.base(), true)
        });
        let why = implement_refusal(&f.root, &f.cfg, false).unwrap_err();
        assert!(
            why.contains("[implement.gate_sandbox] is required"),
            "{why}"
        );
    }

    #[test]
    fn a_live_pass_refuses_without_owner_enabled_and_gate_sandbox() {
        // Each of the three alone is enough to refuse; the rest are as a live pass needs them.
        let owner = Fixture::new(Some("skill"));
        assert!(
            implement_refusal(&owner.root, &owner.cfg, false)
                .unwrap_err()
                .contains("gives the implement loop to \"skill\"")
        );
        let mut disabled = Fixture::new(Some("kiln"));
        disabled.cfg.implement = Ok(config::ImplementConfig {
            enabled: false,
            ..implement_config(&disabled.base(), true)
        });
        assert!(
            implement_refusal(&disabled.root, &disabled.cfg, false)
                .unwrap_err()
                .contains("enabled is not true")
        );
        let mut boxless = Fixture::new(Some("kiln"));
        boxless.cfg.implement = Ok(config::ImplementConfig {
            gate_sandbox: None,
            ..implement_config(&boxless.base(), true)
        });
        assert!(
            implement_refusal(&boxless.root, &boxless.cfg, false)
                .unwrap_err()
                .contains("[implement.gate_sandbox] is required")
        );
        let ready = Fixture::new(Some("kiln"));
        assert_eq!(implement_refusal(&ready.root, &ready.cfg, false), Ok(()));
    }

    #[test]
    fn a_live_pass_refuses_unless_the_merge_loop_is_kilns_too() {
        let write = |f: &Fixture, text: &str| {
            std::fs::write(f.root.join(".claude/factory/owners.json"), text).unwrap()
        };
        // merge = skill: the skill would merge on an `accepted` record in a person's place.
        let skill = Fixture::new(Some("kiln"));
        write(&skill, r#"{"implement": "kiln", "merge": "skill"}"#);
        let why = implement_refusal(&skill.root, &skill.cfg, false).unwrap_err();
        assert!(why.contains("merge") && why.contains("\"skill\""), "{why}");
        // The key missing, or not a value: fail closed.
        for text in [
            r#"{"implement": "kiln"}"#,
            r#"{"implement": "kiln", "merge": 3}"#,
            r#"{"implement": "kiln", "merge": "other"}"#,
        ] {
            let f = Fixture::new(Some("kiln"));
            write(&f, text);
            assert!(
                implement_refusal(&f.root, &f.cfg, false)
                    .unwrap_err()
                    .contains("merge"),
                "{text}"
            );
        }
        let both = Fixture::new(Some("kiln"));
        write(&both, r#"{"implement": "kiln", "merge": "kiln"}"#);
        assert_eq!(implement_refusal(&both.root, &both.cfg, false), Ok(()));
        // A dry run needs neither.
        write(&skill, r#"{"implement": "skill", "merge": "skill"}"#);
        assert_eq!(implement_refusal(&skill.root, &skill.cfg, true), Ok(()));
    }

    #[test]
    fn dry_run_needs_none_of_them() {
        let mut f = Fixture::new(Some("skill"));
        f.cfg.implement = Ok(config::ImplementConfig {
            enabled: false,
            gate_sandbox: None,
            ..implement_config(&f.base(), false)
        });
        assert_eq!(implement_refusal(&f.root, &f.cfg, true), Ok(()));
        // No owners.json at all is no obstacle either.
        let none = Fixture::new(None);
        assert_eq!(implement_refusal(&none.root, &none.cfg, true), Ok(()));
    }

    /// Records what a gate starts; every start is a live process (the test runner's parent).
    #[derive(Default)]
    struct Spawns(RefCell<Vec<Vec<String>>>);

    impl crate::shared::bgstep::Spawner for Spawns {
        fn spawn(
            &self,
            wrapper: &Cmd,
            _out: std::fs::File,
            _err: std::fs::File,
        ) -> Result<u32, String> {
            self.0.borrow_mut().push(wrapper.args[4..].to_vec());
            Ok(std::os::unix::process::parent_id())
        }
    }

    #[test]
    fn the_assembly_wires_sandbox_gates_not_host_gates_for_the_code_flow() {
        use crate::implement::pass::{GateReq, GateState, Gates, GreenReq};
        let f = Fixture::new(Some("kiln"));
        let base = f.base();
        let wt = base.join("worktrees/clm-7");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(base.join("main")).unwrap();
        let gate = GateCmd {
            main: base.join("main"),
            worktrees: base.join("worktrees"),
            logs_dir: base.join("logs"),
            scratch_dir: base.join("scratch"),
            docs_timeout: Duration::from_secs(600),
            tests_timeout: Duration::from_secs(7200),
            parent_env: vec![("PATH".into(), "/usr/bin".into())],
        };
        let store = Store::open(&base.join("t.db")).unwrap();
        let spawner = Spawns::default();
        let implement = f.cfg.implement().unwrap();
        let database = |_: &str, _: u16| Ok("postgres://issue7".to_string());
        // The heavy limit is two: red and green hold it, so a third gate is Busy whatever it is.
        let steps = Steps {
            store: &store,
            spawner: &spawner,
            heavy_limit: 2,
        };
        let invocation = Invocation {
            exe: "/opt/kiln".into(),
            config_file: "/etc/kiln.toml".into(),
            root: base.join("main"),
        };
        let gates = assemble_gates(
            &f.cfg,
            &gate,
            steps,
            &database,
            implement.gate_sandbox.as_ref().unwrap(),
            2001,
            invocation,
        );
        let head = "c".repeat(40);
        let req = GateReq {
            issue: "CLM-7",
            dir: &wt,
            head: &head,
            round: 1,
            port: 20007,
            database_url: "postgres://ignored",
            now: 100,
            base: None,
        };
        assert_eq!(gates.red(&req), GateState::Running);
        assert_eq!(
            gates.green(&GreenReq {
                gate: &req,
                red_sha: &"1".repeat(40)
            }),
            GateState::Running
        );
        assert_eq!(
            gates.docs(&req),
            GateState::Busy,
            "the host gate shares the same two slots"
        );
        let started = spawner.0.borrow().clone();
        assert_eq!(started.len(), 2);
        for argv in &started {
            assert_eq!(argv[1..3], ["gate-sandbox", "run"], "{argv:?}");
            assert!(argv.iter().all(|a| !a.contains("gate.py")), "{argv:?}");
        }
        // Both code gates hold a heavy lease: that is what the limit counts.
        assert_eq!(store.running_heavy(101).unwrap(), 2);
        // The host's docs gate is still the host's.
        assert_eq!(
            store.step("CLM-7", "red").unwrap().map(|s| s.heavy),
            Some(true)
        );
        assert_eq!(
            store.step("CLM-7", "green").unwrap().map(|s| s.heavy),
            Some(true)
        );
    }

    #[test]
    fn start_up_removes_stale_gate_sandboxes() {
        use crate::sandbox::runner_testkit::Fake;
        use crate::sandbox::{ExecOutput, SandboxError};
        let now = 1_800_000_000;
        let ok = || {
            Ok(ExecOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        let mut fake = Fake::answering(ok());
        let cfg = implement_config(Path::new("/x"), true)
            .gate_sandbox
            .unwrap();
        fake.listing = vec![
            format!("kiln-gate-{}-aaaaaaaa", now - 100_000),
            format!("kiln-gate-{}-bbbbbbbb", now - 30),
            "kiln-gate-odd".into(),
            "kiln-triage-1-cccccccc".into(),
            "p0-claude".into(),
        ];
        let mut err = Vec::new();
        start_up_sweep(&fake, &cfg, now, &mut err);
        assert_eq!(
            fake.removed(),
            [
                format!("kiln-gate-{}-aaaaaaaa", now - 100_000),
                "kiln-gate-odd".to_string()
            ]
        );
        // A removal that fails is logged and the sweep goes on; a listing that fails aborts nothing.
        let mut failing = Fake::answering(ok());
        failing.remove = Err(SandboxError::Failed("busy".into()));
        failing.listing = vec!["kiln-gate-1-aaaaaaaa".into(), "kiln-gate-2-bbbbbbbb".into()];
        let mut err = Vec::new();
        start_up_sweep(&failing, &cfg, now, &mut err);
        assert_eq!(
            failing.removed().len(),
            2,
            "the second is tried after the first failed"
        );
        assert!(String::from_utf8(err).unwrap().contains("not removed"));
    }

    #[test]
    fn dry_run_needs_no_gate_sandbox_settings() {
        let mut f = Fixture::new(Some("skill"));
        f.cfg.implement = Ok(config::ImplementConfig {
            gate_sandbox: None,
            ..implement_config(&f.base(), false)
        });
        assert_eq!(implement_refusal(&f.root, &f.cfg, true), Ok(()));
    }

    // ---------------------------------------------------------------------------------------------------- dry run

    fn issue_node(n: u32) -> serde_json::Value {
        serde_json::json!({
            "id": format!("id-{n}"), "identifier": format!("CLM-{n}"), "title": "A page", "description": "Write the page.",
            "state": { "name": "In Progress" }, "labels": { "nodes": [] }, "project": { "id": "p1" },
            "branchName": format!("clm-{n}-a-page"),
            "comments": { "nodes": [
                { "id": "c1", "user": { "id": "u-1" }, "createdAt": "2026-12-01T10:00:00.000Z",
                  "body": "**Factory \u{b7} triage: feasible**\nFlow: docs\nbuild it" },
                { "id": "c2", "user": { "id": "u-1" }, "createdAt": "2026-12-01T10:01:00.000Z",
                  "body": "**Factory \u{b7} plan**\n\n## Change\nDocument the page.\n\n## Where\nwebsite/docs/a.md\n\n## Out of scope\nNothing else.\n" }
            ], "pageInfo": { "hasNextPage": false, "endCursor": null } },
            "pageInfo": { "hasNextPage": false, "endCursor": null }
        })
    }

    #[test]
    fn dry_run_writes_nothing_takes_no_lock_opens_no_database() {
        // Not the owner, and the loop is off: a dry run needs neither.
        let mut f = Fixture::new(Some("skill"));
        f.cfg.implement = Ok(config::ImplementConfig {
            enabled: false,
            ..implement_config(&f.base(), false)
        });
        f.with_key();
        let url = serve(|_, request| {
            let query = request["query"].as_str().unwrap_or_default();
            let data = if query.contains("issues(first") {
                serde_json::json!({ "issues": { "nodes": [issue_node(7)], "pageInfo": { "hasNextPage": false, "endCursor": null } } })
            } else {
                serde_json::json!({ "issue": issue_node(7) })
            };
            (200, serde_json::json!({ "data": data }).to_string())
        });
        let before = f.listing();
        // The one read the pass makes of GitHub: the PRs of the branch.
        let probe = Probe::new(vec![Recorder::ok("[]")]);
        let (result, out, err) = run(&f, &probe, &url, &opts(true));
        assert_eq!(result, Ok(true), "{out}{err}");
        assert!(out.starts_with("Implement (dry run):"), "{out}");
        assert!(out.contains("CLM-7: would"), "{out}");
        // Nothing was created: no database, no lock, no folder, and no file named for an in-memory database.
        assert_eq!(f.listing(), before);
        assert!(
            !f.cfg.db_path.exists() && !f.cfg.db_path.with_file_name("implement.lock").exists()
        );
        assert!(!Path::new(":memory:").exists());
        // Only reads, and no handler, host check or live assembly.
        let calls = probe.shell.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].program.as_str(), calls[0].args[0].as_str()),
            ("gh", "api")
        );
        assert!(
            calls[0].args[1].starts_with("repos/o/r/pulls?head="),
            "{:?}",
            calls[0].args
        );
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (0, 0, 0)
        );
        assert!(
            !out.contains("last pass"),
            "a dry run prints no status line: {out}"
        );
    }

    // ------------------------------------------------------------------------------------------------------ a live pass

    #[test]
    fn a_held_lock_exits_0_and_creates_no_database() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        std::fs::create_dir_all(f.cfg.db_path.parent().unwrap()).unwrap();
        let held = lock::try_lock(&lock::implement_lock_path(&f.cfg.db_path))
            .unwrap()
            .unwrap();
        let before = f.listing();
        let probe = Probe::new(vec![]);
        let (result, out, _) = run(&f, &probe, "http://127.0.0.1:1/graphql", &opts(false));
        assert_eq!(result, Ok(true));
        assert_eq!(crate::exit_code(&result, false), 0);
        assert_eq!(out, "another pass is running\n");
        assert_eq!(f.listing(), before);
        assert!(!f.cfg.db_path.exists());
        assert!(probe.shell.calls.borrow().is_empty());
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (0, 0, 0)
        );
        drop(held);
    }

    fn ok() -> CmdOut {
        Recorder::ok("")
    }

    /// What a live pass runs before the pass: the main checkout, then the host's checks.
    fn live_script(f: &Fixture) -> Vec<CmdOut> {
        let mut script = vec![Recorder::ok(&format!("worktree {}\n", f.root.display()))];
        // The App key, `gh auth status`, `just`, `npm`, `npx`, `python3`, `docker info`, `lsof`.
        script.push(Recorder::ok("app-token\n"));
        script.extend((0..7).map(|_| ok()));
        script
    }

    fn with_tools(f: &Fixture) {
        let bin = f.base().join("tools/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo-mutants"), "").unwrap();
    }

    #[test]
    fn a_key_that_may_not_write_is_refused_before_a_handler_or_a_command() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        let probe = Probe::new(vec![]);
        let (result, _, _) = run(&f, &probe, &linear("someone-else"), &opts(false));
        let why = result.clone().unwrap_err();
        assert!(why.contains("not in allowed_authors"), "{why}");
        assert_eq!(crate::exit_code(&result, false), 2);
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (0, 0, 0)
        );
        assert!(probe.shell.calls.borrow().is_empty());
        assert_eq!(
            Store::open(&f.cfg.db_path)
                .unwrap()
                .last_implement_pass()
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_root_that_is_not_the_main_checkout_is_refused_before_a_handler() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        let probe = Probe::new(vec![Recorder::ok("worktree /somewhere/else/main\n")]);
        let (result, _, _) = run(&f, &probe, &linear("u-1"), &opts(false));
        let why = result.unwrap_err();
        assert!(
            why.contains("--root set to the main checkout /somewhere/else/main"),
            "{why}"
        );
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (0, 0, 0)
        );
        // `git worktree list` ran in the root, and nothing else.
        assert_eq!(
            probe.programs(),
            [format!(
                "git -C {} worktree list --porcelain",
                f.root.display()
            )]
        );
    }

    #[test]
    fn a_host_that_fails_the_preflight_is_refused_and_leaves_no_row() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        with_tools(&f);
        // The App key cannot be had.
        let mut script = live_script(&f);
        script[1] = CmdOut {
            stdout: String::new(),
            stderr: "no key".into(),
            status: Some(1),
        };
        let probe = Probe::new(script);
        let (result, out, _) = run(&f, &probe, &linear("u-1"), &opts(false));
        let why = result.clone().unwrap_err();
        assert!(why.contains("GitHub App key is unusable"), "{why}");
        assert_eq!(crate::exit_code(&result, false), 2);
        // The handlers were installed (the preflight runs commands), but no station host was prepared and no pass ran.
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (1, 0, 0)
        );
        assert!(out.is_empty());
        assert_eq!(
            Store::open(&f.cfg.db_path)
                .unwrap()
                .last_implement_pass()
                .unwrap(),
            None
        );
    }

    #[test]
    fn each_tool_the_gates_need_is_checked_and_a_missing_one_is_named() {
        for (index, tool) in [
            (2, "gh auth"),
            (3, "`just`"),
            (4, "`npm`"),
            (5, "`npx`"),
            (6, "`python3`"),
            (7, "`docker`"),
            (8, "`lsof`"),
        ] {
            let f = Fixture::new(Some("kiln"));
            f.with_key();
            with_tools(&f);
            let mut script = live_script(&f);
            script[index] = CmdOut {
                stdout: String::new(),
                stderr: "not found".into(),
                status: Some(1),
            };
            script.truncate(index + 1);
            let probe = Probe::new(script);
            let why = run(&f, &probe, &linear("u-1"), &opts(false)).0.unwrap_err();
            assert!(why.contains(tool), "{tool}: {why}");
        }
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        let probe = Probe::new(live_script(&f));
        let why = run(&f, &probe, &linear("u-1"), &opts(false)).0.unwrap_err();
        assert!(why.contains("cargo-mutants"), "{why}");
        assert_eq!(probe.hosts.get(), 0);
    }

    #[test]
    fn a_failed_host_check_is_exit_2_with_no_pass_and_no_row() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        with_tools(&f);
        let probe = Probe::new(live_script(&f));
        *probe.host_answer.borrow_mut() = Err("the sandbox self-check failed".to_string());
        let (result, _, _) = run(&f, &probe, &linear("u-1"), &opts(false));
        assert_eq!(result, Err("the sandbox self-check failed".to_string()));
        assert_eq!((probe.hosts.get(), probe.lives.get()), (1, 0));
        assert_eq!(
            Store::open(&f.cfg.db_path)
                .unwrap()
                .last_implement_pass()
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_pass_records_its_row_and_prints_the_status_line() {
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        with_tools(&f);
        let probe = Probe::new(live_script(&f));
        *probe.report.borrow_mut() = ImplementReport {
            advanced: 2,
            handed_back: 1,
            lines: vec!["CLM-7: pushed".into()],
            ..Default::default()
        };
        let (result, out, err) = run(&f, &probe, &linear("u-1"), &opts(false));
        assert_eq!(result, Ok(true), "{out}{err}");
        assert_eq!(
            (probe.handlers.get(), probe.hosts.get(), probe.lives.get()),
            (1, 1, 1)
        );
        assert!(
            out.starts_with("Implement: 2 advanced, 1 handed back, 0 waiting\n"),
            "{out}"
        );
        assert!(out.ends_with("Kiln implement · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:00:00 UTC · 2 advanced, 1 handed back\n"), "{out}");
        let row = Store::open(&f.cfg.db_path)
            .unwrap()
            .last_implement_pass()
            .unwrap()
            .unwrap();
        assert_eq!(
            (row.advanced, row.handed_back, row.stopped_on),
            (2, 1, None)
        );
        // The lock was let go with the pass.
        assert!(lock::is_free_soon(&lock::implement_lock_path(
            &f.cfg.db_path
        )));
    }

    // -------------------------------------------------------------------------------------------- report, row, exit codes

    struct FakeLog {
        rows: RefCell<Vec<ImplementPass>>,
        fail: bool,
    }

    impl ImplementLog for FakeLog {
        fn record(&self, pass: &ImplementPass) -> Result<(), String> {
            if self.fail {
                return Err("disk full".to_string());
            }
            self.rows.borrow_mut().push(pass.clone());
            Ok(())
        }
        fn last(&self) -> Result<Option<ImplementPass>, String> {
            Ok(self.rows.borrow().last().cloned())
        }
    }

    #[test]
    fn a_pass_ended_early_says_why_in_a_fixed_phrase() {
        let clean = ImplementReport::default();
        assert_eq!(stopped_on(&clean, false), None);
        assert_eq!(stopped_on(&clean, true), Some("interrupted".to_string()));
        let limited = ImplementReport {
            stopped: Some("Claude limit reached".into()),
            errors: vec!["CLM-7: secret text".into()],
            ..Default::default()
        };
        assert_eq!(
            stopped_on(&limited, false),
            Some("Claude limit reached".to_string())
        );
        let failed = ImplementReport {
            errors: vec!["CLM-7: secret text".into(), "CLM-8: more".into()],
            ..Default::default()
        };
        assert_eq!(
            stopped_on(&failed, false),
            Some("finished with 2 errors".to_string())
        );
        let one = ImplementReport {
            errors: vec!["CLM-7: secret text".into()],
            ..Default::default()
        };
        assert_eq!(
            stopped_on(&one, false),
            Some("finished with 1 error".to_string())
        );
    }

    #[test]
    fn the_status_line_follows_the_report_and_a_dry_run_leaves_no_row() {
        let log = FakeLog {
            rows: RefCell::default(),
            fail: false,
        };
        let report = ImplementReport {
            advanced: 3,
            handed_back: 1,
            stopped: Some("Claude limit reached".into()),
            ..Default::default()
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = finish_pass(
            &report,
            false,
            (1_796_205_600, 1_796_205_725),
            false,
            Some(&log),
            &mut out,
            &mut err,
        );
        assert!(ok);
        let out = String::from_utf8(out).unwrap();
        assert!(out.ends_with("Kiln implement · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 3 advanced, 1 handed back · stopped on: Claude limit reached\n"), "{out}");
        assert_eq!(log.rows.borrow().len(), 1);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(finish_pass(
            &report,
            true,
            (1, 2),
            false,
            Some(&log),
            &mut out,
            &mut err
        ));
        assert_eq!(log.rows.borrow().len(), 1, "a dry run records nothing");
        assert!(!String::from_utf8(out).unwrap().contains("last pass"));
    }

    #[test]
    fn a_row_that_cannot_be_written_fails_the_pass() {
        let log = FakeLog {
            rows: RefCell::default(),
            fail: true,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(!finish_pass(
            &ImplementReport::default(),
            false,
            (1, 2),
            false,
            Some(&log),
            &mut out,
            &mut err
        ));
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("the pass could not be recorded: disk full")
        );
    }

    #[test]
    fn exit_codes() {
        // Finished, or another pass holds the lock: 0. Errors or a stop: 1. A refusal or a failed preflight: 2. An interrupt: 130.
        let f = Fixture::new(Some("kiln"));
        f.with_key();
        with_tools(&f);

        let probe = Probe::new(live_script(&f));
        let finished = run(&f, &probe, &linear("u-1"), &opts(false)).0;
        assert_eq!(crate::exit_code(&finished, false), 0);

        // A dropped lock may stay held a moment by another test's forked child (see `lock::is_free_soon`).
        assert!(lock::is_free_soon(&lock::implement_lock_path(
            &f.cfg.db_path
        )));
        let probe = Probe::new(live_script(&f));
        *probe.report.borrow_mut() = ImplementReport {
            errors: vec!["CLM-7: the push failed".into()],
            ..Default::default()
        };
        let errors = run(&f, &probe, &linear("u-1"), &opts(false)).0;
        assert_eq!(errors, Ok(false));
        assert_eq!(crate::exit_code(&errors, false), 1);

        assert!(lock::is_free_soon(&lock::implement_lock_path(
            &f.cfg.db_path
        )));
        let probe = Probe::new(live_script(&f));
        *probe.report.borrow_mut() = ImplementReport {
            stopped: Some("Claude limit reached".into()),
            errors: vec!["CLM-7: limit".into()],
            ..Default::default()
        };
        assert_eq!(
            crate::exit_code(&run(&f, &probe, &linear("u-1"), &opts(false)).0, false),
            1
        );

        let refused = Fixture::new(Some("skill"));
        let probe = Probe::new(vec![]);
        assert_eq!(
            crate::exit_code(
                &run(&refused, &probe, &linear("u-1"), &opts(false)).0,
                false
            ),
            2
        );

        // An interrupt ends the pass between two issues; whatever the pass answered, the exit is 130, and the row says so.
        assert!(lock::is_free_soon(&lock::implement_lock_path(
            &f.cfg.db_path
        )));
        let probe = Probe::new(live_script(&f));
        probe.stop.set(true);
        let interrupted = run(&f, &probe, &linear("u-1"), &opts(false)).0;
        assert_eq!(crate::exit_code(&interrupted, true), 130);
        let row = Store::open(&f.cfg.db_path)
            .unwrap()
            .last_implement_pass()
            .unwrap()
            .unwrap();
        assert_eq!(row.stopped_on.as_deref(), Some("interrupted"));
    }

    // ----------------------------------------------------------------------------------------------------- just db

    #[test]
    fn the_database_url_is_the_loopback_one_just_db_prints() {
        let printed = "export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/cityloom\n";
        assert_eq!(
            parse_db_url(printed).unwrap(),
            "postgres://postgres:postgres@127.0.0.1:55432/cityloom"
        );
        assert_eq!(
            parse_db_url(&format!("starting\n{printed}")).unwrap(),
            "postgres://postgres:postgres@127.0.0.1:55432/cityloom"
        );
        for bad in [
            "",
            "DATABASE_URL=postgres://postgres:postgres@127.0.0.1:1/c",
            "export DATABASE_URL=postgres://postgres:postgres@db.example.com:5432/cityloom",
            "export DATABASE_URL=mysql://postgres:postgres@127.0.0.1:5432/cityloom",
            "export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/cityloom; rm -rf /",
            "export DATABASE_URL=\"postgres://postgres:postgres@127.0.0.1:5432/cityloom\"",
            "export DATABASE_URL=postgres://u:p@127.0.0.1.evil.com:5432/c",
        ] {
            let e = parse_db_url(bad).unwrap_err();
            assert!(
                !e.contains("postgres:postgres"),
                "the error shows the URL: {e}"
            );
        }
    }

    #[test]
    fn just_db_runs_once_in_the_main_checkout_without_the_factorys_tokens() {
        let shell = Recorder::new(vec![Recorder::ok(
            "export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/cityloom\n",
        )]);
        let db = JustDb {
            shell: &shell,
            dir: Path::new("/srv/main"),
            url: RefCell::new(None),
        };
        // Asked for two issues: the one Postgres answers both, and `just db` ran once.
        let first = db.url("CLM-7", 20007).unwrap();
        assert_eq!(db.url("CLM-8", 20008).unwrap(), first);
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].program.as_str(), calls[0].args.as_slice()),
            ("just", ["db".to_string()].as_slice())
        );
        assert_eq!(calls[0].cwd.as_deref(), Some(Path::new("/srv/main")));
        assert_eq!(calls[0].env_remove, ["GH_TOKEN", "GITHUB_TOKEN"]);
    }

    #[test]
    fn a_failed_or_odd_just_db_is_an_error_and_is_asked_again() {
        let shell = Recorder::new(vec![
            CmdOut {
                stdout: String::new(),
                stderr: "docker: daemon is down".into(),
                status: Some(1),
            },
            Recorder::ok("export DATABASE_URL=postgres://u:p@db.example.com:5432/x\n"),
            Recorder::ok(
                "export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/cityloom\n",
            ),
        ]);
        let db = JustDb {
            shell: &shell,
            dir: Path::new("/srv/main"),
            url: RefCell::new(None),
        };
        assert!(db.url("CLM-7", 1).unwrap_err().contains("daemon is down"));
        assert!(!db.url("CLM-7", 1).unwrap_err().contains("example.com"));
        assert!(db.url("CLM-7", 1).is_ok());
    }
}
