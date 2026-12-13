//! The deploy and merge loops as plain functions: the commands (`kiln deploy once`, `kiln merge once`) and the
//! daemon call the same ones, so they cannot diverge. Output goes to the writers given.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{self, Config};
use crate::deploy_github::{DeployReads, LocalGit};
use crate::deploy_pass::{Action, LocalWorktrees, Reads, Writes, deploy_once};
use crate::shared::source::SecretString;
use crate::site::Site;
use crate::{
    MergeCmd, batch_cmd, git::github, integrate, linear, merge_github, merge_pass, open_store,
    render_pass, sandbox, shared::lock, shared::shell, status, store,
};

/// Whether a run acts or only looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// What the command does today, given its flags and the owner check.
    Live,
    /// A dry run, whatever the owner: nothing is changed.
    DryRun,
}

/// How a loop's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopOutcome {
    /// The pass finished without errors; `changed` when it took an action or changed a placement.
    Ok { changed: bool },
    /// The pass had errors, or stopped a batch; `changed` as for `Ok`: it may have acted before it failed.
    Errors { changed: bool },
    /// Another pass holds the loop's lock (said so on `out`).
    LockBusy,
    /// The run was refused or could not start (owner, configuration, key, tooling); the message, with no payload text.
    Refused(String),
}

/// What the loops need to find their configuration.
#[derive(Debug, Clone)]
pub struct LoopArgs {
    pub config: PathBuf,
    pub root: PathBuf,
}

/// Why a merge command may not run, or `Ok`. A live pass needs `owners.json` to give the merge loop to Kiln and
/// `[merge] enabled = true`, so the skill and Kiln never both act; a dry run needs neither (it takes no lock, opens
/// no database and runs no command with an effect).
pub(crate) fn merge_refusal(cfg: &Config, root: &Path, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    match config::owner(root, "merge")?.as_str() {
        "kiln" => {}
        owner => {
            return Err(format!(
                "the pass is refused: .claude/factory/owners.json gives the merge loop to \"{owner}\", not \"kiln\"; run with --dry-run, or change the owner at takeover"
            ));
        }
    }
    match cfg.merge() {
        Ok(merge) if merge.enabled => Ok(()),
        Ok(_) => {
            Err("the pass is refused: [merge] enabled is not true in the configuration".to_string())
        }
        Err(problems) => Err(format!(
            "the pass is refused: the [merge] section has problems: {}",
            problems.join("; ")
        )),
    }
}

/// The merge loop's lock sits beside the database, next to the intake loop's.
pub(crate) fn merge_lock_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("merge.lock")
}

/// Where a finished merge pass is recorded and read back, with the stop a status line shows: the `Store`, or a fake
/// in the tests.
pub(crate) trait MergeLog {
    fn record(&self, pass: &store::MergePass) -> Result<(), String>;
    fn last(&self) -> Result<Option<store::MergePass>, String>;
    fn open_stop(&self) -> Result<Option<store::MergeStop>, String>;
}

impl MergeLog for store::Store {
    fn record(&self, pass: &store::MergePass) -> Result<(), String> {
        self.record_merge_pass(pass)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    fn last(&self) -> Result<Option<store::MergePass>, String> {
        self.last_merge_pass().map_err(|e| e.to_string())
    }
    fn open_stop(&self) -> Result<Option<store::MergeStop>, String> {
        store::Store::open_stop(self).map_err(|e| e.to_string())
    }
}

/// Why a merge pass ended other than cleanly, as a fixed phrase for the `merge_passes` row (never a PR's or issue's text).
pub(crate) fn merge_stopped_on(
    report: &merge_pass::MergeReport,
    interrupted: bool,
) -> Option<String> {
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

/// The longest outcome a row keeps, in characters (the store cuts `stopped_on` the same way).
pub(crate) const OUTCOME_LIMIT: usize = 200;

/// The row of a finished pass: counts, times and fixed phrases only.
pub(crate) fn merge_row(
    report: &merge_pass::MergeReport,
    (started_at, ended_at): (i64, i64),
    interrupted: bool,
) -> store::MergePass {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    store::MergePass {
        started_at,
        ended_at,
        outcome: report
            .outcome
            .as_deref()
            .unwrap_or("no dispatch")
            .chars()
            .take(OUTCOME_LIMIT)
            .collect(),
        dispatched: report.dispatched,
        merged: report.merged,
        records: count(report.records.len()),
        handed_back: count(report.hand_backs.len()),
        errors: count(report.errors.len()),
        stopped_on: merge_stopped_on(report, interrupted),
    }
}

/// What follows `merge_once`: prints the report; for a live pass (`log` is `Some`) records its row and prints the
/// status line. Answers whether the pass succeeded: not when it had errors or stopped, nor when its row could not be
/// written.
pub(crate) fn finish_merge_pass(
    report: &merge_pass::MergeReport,
    dry_run: bool,
    times: (i64, i64),
    interrupted: bool,
    log: Option<&dyn MergeLog>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let (text, mut ok) = merge_pass::render_report(report, dry_run);
    let _ = write!(out, "{text}");
    // A dry run leaves no row.
    let Some(log) = log.filter(|_| !dry_run) else {
        return ok;
    };
    let row = merge_row(report, times, interrupted);
    match log
        .record(&row)
        .and_then(|()| Ok((log.last()?, log.open_stop()?)))
    {
        Ok((last, stop)) => {
            let _ = writeln!(
                out,
                "{}",
                status::last_merge_pass_line(last.as_ref(), stop.as_ref())
            );
        }
        Err(e) => {
            let _ = writeln!(err, "the pass could not be recorded: {e}");
            ok = false;
        }
    }
    ok
}

/// What the merge commands touch outside the repository's files: the real ones from `run_merge`, fakes in the tests.
pub(crate) struct MergeDeps<'a, R: github::GhRunner> {
    pub(crate) linear_url: &'a str,
    /// A fresh `gh` runner for each reader the pass builds.
    pub(crate) gh: &'a dyn Fn() -> R,
    pub(crate) shell: &'a dyn shell::Shell,
    /// Called once, for a live pass only.
    pub(crate) install_handlers: &'a dyn Fn(),
    pub(crate) interrupted: &'a dyn Fn() -> bool,
    pub(crate) sleep: &'a dyn Fn(std::time::Duration),
    pub(crate) now: &'a dyn Fn() -> i64,
    /// Where the private scratch directory of a pass is made.
    pub(crate) tmp: &'a Path,
}

/// The branch the merge loop merges into.
pub(crate) const BASE: &str = "main";

/// The main checkout in the output of `git worktree list --porcelain`: its first entry, whichever worktree the
/// command ran in. The merge loop's git and `batch.py` run there, never in the directory the command was given.
pub(crate) fn main_dir_from(listed: &str) -> Result<PathBuf, String> {
    let first = listed
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    match first.strip_prefix("worktree ").map(PathBuf::from) {
        Some(path) if path.is_absolute() => Ok(path),
        _ => Err(format!(
            "`git worktree list --porcelain` did not name the main checkout (its first line was {first:?})"
        )),
    }
}

/// A path with its `.` and `..` components resolved by name, for a path that is already absolute and has no links.
pub(crate) fn lexically_normal(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A pass's private scratch directory, removed when the pass is over, however it ended.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(parent: &Path) -> Result<Scratch, String> {
        // `$TMPDIR` may be relative or a link: the commands run from other directories.
        let parent = std::fs::canonicalize(parent).map_err(|e| {
            format!(
                "the scratch parent {} cannot be found: {e}",
                parent.display()
            )
        })?;
        integrate::private_scratch(&parent).map(Scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stands in for the integration run of a dry run, which never dispatches.
pub(crate) struct NoIntegrate;

impl merge_pass::IntegrateRunner for NoIntegrate {
    fn run(
        &self,
        _: kiln_core::merge_plan::Dispatch,
        _: &[kiln_core::merge_plan::ApprovedPr],
    ) -> integrate::Progress {
        integrate::Progress::Idle {
            why: "a dry run runs no integration".to_string(),
        }
    }
}

/// `kiln merge clear`: closes the open stop under the pass lock, so no pass is writing one at the time.
pub(crate) fn merge_clear<R: github::GhRunner>(
    cfg: &Config,
    deps: &MergeDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, String> {
    let Some((_lock, store)) =
        crate::begin_live_pass_with(&merge_lock_path(&cfg.db_path), &cfg.db_path, err)?
    else {
        let _ = writeln!(
            err,
            "nothing was cleared: run `kiln merge clear` again when the pass has ended"
        );
        return Ok(false);
    };
    let store = store.scoped(&cfg.repo).map_err(|e| e.to_string())?;
    match store.open_stop().map_err(|e| e.to_string())? {
        None => {
            let _ = writeln!(out, "no open stop");
        }
        Some(stop) => {
            store.clear_stop((deps.now)()).map_err(|e| e.to_string())?;
            let _ = writeln!(out, "closed the open stop: {}", status::stop_phrase(&stop));
        }
    }
    Ok(true)
}

/// `kiln merge once [--dry-run]`: Ok(true) when the pass finished (or another one runs), Ok(false) when it had
/// errors or stopped a batch, Err for a refusal (configuration, owner, key, self-check, usage).
pub(crate) fn merge_pass_once<R: github::GhRunner>(
    cfg: &Config,
    root: &Path,
    dry_run: bool,
    deps: &MergeDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<MergeEnd, String> {
    let merge = cfg
        .merge()
        .map_err(|problems| format!("the [merge] section has problems: {}", problems.join("; ")))?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let linear =
        linear::LinearClient::new(deps.linear_url.to_string(), token).with_repo(cfg.repo.clone());

    // A dry run takes no lock, opens no database and installs no handler: it leaves nothing behind. A live pass takes
    // the lock, then opens the database, then checks that its key may write, then installs the handlers.
    let (mut _lock, mut store) = (None, None);
    if !dry_run {
        match crate::begin_live_pass_with(&merge_lock_path(&cfg.db_path), &cfg.db_path, out)? {
            Some((l, st)) => {
                (_lock, store) = (
                    Some(l),
                    Some(st.scoped(&cfg.repo).map_err(|e| e.to_string())?),
                )
            }
            None => return Ok(MergeEnd::LockBusy),
        }
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
        // An interrupt ends the pass between two steps, never inside one.
        (deps.install_handlers)();
    }

    // The refresh of the loop is the pass's own `git fetch`, so there is nothing to refresh here; the self-check is that
    // the main checkout is where git says and that it holds `batch.py`.
    let listed = deps.shell.run(&shell::Cmd::new(
        "git",
        &[
            "-C",
            &root.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ],
        std::time::Duration::from_secs(30),
    ));
    if listed.status != Some(0) {
        return Err(format!(
            "`git worktree list` failed in {}: {}",
            root.display(),
            listed.stderr.trim()
        ));
    }
    let main_dir = main_dir_from(&listed.stdout)?;
    // The default integration directory is made from `--root`, so a live pass is run with the main checkout as root.
    if !dry_run && std::fs::canonicalize(&main_dir).unwrap_or_else(|_| main_dir.clone()) != root {
        return Err(format!(
            "a live pass must be run with --root set to the main checkout {} (it was given {}): the integration worktree is derived from it",
            main_dir.display(),
            root.display()
        ));
    }
    let factory_dir = main_dir.join(".claude").join("factory");
    if !factory_dir.join("batch.py").is_file() {
        return Err(format!(
            "{} is missing: the merge loop runs it for the trial merge and the release level, from the main checkout {}",
            factory_dir.join("batch.py").display(),
            main_dir.display()
        ));
    }
    let scratch = Scratch::new(deps.tmp)?;

    let now = (deps.now)();
    let reads = merge_github::MergeReads::new(
        cfg.repo.clone(),
        BASE.to_string(),
        (deps.gh)(),
        main_dir.clone(),
    )
    .map_err(|e| e.to_string())?;
    let batch = batch_cmd::BatchPy {
        shell: deps.shell,
        factory_dir,
    };
    let prs = github::GitHub::new(cfg.repo.clone(), (deps.gh)());
    let sources = merge_pass::LiveSources {
        reads,
        batch: &batch,
        issues: &linear,
        prs: &prs,
        cfg,
        main_dir: main_dir.clone(),
        scratch: scratch.0.clone(),
        now,
    };
    let real = merge_pass::RealIntegrate {
        shell: deps.shell,
        gh: &sources.reads,
        batch: &batch,
        main_dir,
        worktree: lexically_normal(&merge.integration_dir),
        scratch: scratch.0.clone(),
        repo: &cfg.repo,
        clock: deps.now,
        interrupted: deps.interrupted,
        sleep: deps.sleep,
        test_timeout: std::time::Duration::from_secs(u64::from(merge.test_timeout_minutes) * 60),
        db_path: cfg.db_path.clone(),
    };
    let runner: &dyn merge_pass::IntegrateRunner = if dry_run { &NoIntegrate } else { &real };
    let env = merge_pass::MergeEnv {
        cfg,
        reads: &sources,
        writer: &linear,
        integrate: runner,
        store: store.as_ref(),
        now,
        interrupted: deps.interrupted,
        dry_run,
        preflight: &|| preflight(&batch, deps.shell),
    };
    let report = merge_pass::merge_once(&env);
    let ended_at = (deps.now)();
    let log = store.as_ref().map(|st| st as &dyn MergeLog);
    let ok = finish_merge_pass(
        &report,
        dry_run,
        (now, ended_at),
        (deps.interrupted)(),
        log,
        out,
        err,
    );
    let changed = merge_changed(&report, dry_run);
    refused_or(&report, ok).map(|ok| MergeEnd::Done { ok, changed })
}

/// How a merge pass ended, when it was not refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeEnd {
    /// Another pass holds the lock (said so on `out`): no failure.
    LockBusy,
    /// The pass finished: `ok` is false when it had errors or stopped a batch; `changed` when it did something.
    Done { ok: bool, changed: bool },
}

/// `kiln merge once` over the given dependencies. Refusal first: before the token, the lock or any file is touched.
pub(crate) fn merge_once_with<R: github::GhRunner>(
    cfg: &Config,
    root: &Path,
    dry_run: bool,
    deps: &MergeDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<MergeEnd, String> {
    merge_refusal(cfg, root, dry_run)?;
    merge_pass_once(cfg, root, dry_run, deps, out, err)
}

/// `kiln merge once` and `kiln merge clear` over the given dependencies. Refusal first: before the token, the
/// lock or any file is touched.
pub(crate) fn run_merge_with<R: github::GhRunner>(
    cfg: &Config,
    root: &Path,
    command: MergeCmd,
    deps: &MergeDeps<R>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, String> {
    match command {
        MergeCmd::Once { dry_run } => {
            merge_once_with(cfg, root, dry_run, deps, out, err).map(|end| match end {
                MergeEnd::LockBusy => true,
                MergeEnd::Done { ok, .. } => ok,
            })
        }
        MergeCmd::Clear => {
            merge_refusal(cfg, root, false)?;
            merge_clear(cfg, deps, out, err)
        }
    }
}

/// Runs `f` with the configuration and the real Linear, GitHub, git and clock. A relative `--root` is made absolute
/// first: the merge loop runs git and `batch.py` from other directories.
fn with_real_deps<T>(
    args: &LoopArgs,
    f: impl FnOnce(&Config, &Path, &MergeDeps<github::ShellGh<'_>>) -> T,
) -> Result<T, String> {
    let root = std::fs::canonicalize(&args.root).map_err(|e| {
        format!(
            "the repository {} cannot be found: {e}",
            args.root.display()
        )
    })?;
    let cfg = crate::linear::team_projects::load_resolved(&root, &args.config)?;
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0)
    };
    // Every `gh` read and command goes through the one shell, so each has a time limit and an interrupt ends it.
    let real_shell = shell::RealShell {
        interrupted: sandbox::interrupted,
    };
    let deps = MergeDeps {
        linear_url: linear::LINEAR_URL,
        gh: &|| github::ShellGh { shell: &real_shell },
        shell: &real_shell,
        install_handlers: &sandbox::install_signal_handlers,
        interrupted: &sandbox::interrupted,
        sleep: &std::thread::sleep,
        now: &now,
        tmp: &std::env::temp_dir(),
    };
    Ok(f(&cfg, &root, &deps))
}

/// `kiln merge clear` against the real Linear, GitHub, git and clock.
pub(crate) fn run_merge_clear(args: &LoopArgs) -> Result<bool, String> {
    with_real_deps(args, |cfg, root, deps| {
        let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
        run_merge_with(cfg, root, MergeCmd::Clear, deps, &mut out, &mut err)
    })?
}

/// One merge pass against the real Linear, GitHub, git and clock, written to `out` and `err`. `Mode::DryRun` takes no
/// lock, opens no database and runs no command with an effect, and needs neither the owner nor `enabled`; `Mode::Live`
/// needs both. The same function runs `kiln merge once` and the daemon.
///
/// `changed` is true when a live pass dispatched an integration, merged, recorded, handed back or sent back.
pub fn run_merge_loop(
    args: &LoopArgs,
    mode: Mode,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> LoopOutcome {
    crate::git::repos::each(
        args,
        &crate::shared::shell::RealShell {
            interrupted: sandbox::interrupted,
        },
        err,
        &mut |a, err| run_merge_loop_one(a, mode, out, err),
    )
}

fn run_merge_loop_one(
    args: &LoopArgs,
    mode: Mode,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> LoopOutcome {
    let dry_run = mode == Mode::DryRun;
    match with_real_deps(args, |cfg, root, deps| {
        merge_once_with(cfg, root, dry_run, deps, out, err)
    })
    .and_then(|r| r)
    {
        Ok(MergeEnd::LockBusy) => LoopOutcome::LockBusy,
        Ok(MergeEnd::Done { ok: true, changed }) => LoopOutcome::Ok { changed },
        Ok(MergeEnd::Done { ok: false, changed }) => LoopOutcome::Errors { changed },
        Err(message) => LoopOutcome::Refused(message),
    }
}

/// The host tools a batch needs, checked just before one starts (see `MergeEnv::preflight`): the App key, `gh` logged
/// in as the person, and `just`, `npm` and `docker`. A missing one would cost a full test run and leave a pushed branch
/// and an open stop. The token is never kept or printed.
pub(crate) fn preflight(
    batch: &batch_cmd::BatchPy,
    shell: &dyn shell::Shell,
) -> Result<(), String> {
    use std::time::Duration;
    batch
        .app_token()
        .map(|_| ())
        .map_err(|e| format!("the GitHub App key is unusable, so no batch can be merged: {e}"))?;
    // As the person who merges: the factory's own tokens are not in the environment.
    let mut auth = shell::Cmd::new("gh", &["auth", "status"], Duration::from_secs(30));
    auth.env_remove = vec!["GH_TOKEN".to_string(), "GITHUB_TOKEN".to_string()];
    let out = shell.run(&auth);
    if out.status != Some(0) {
        return Err(format!(
            "`gh auth status` failed, so the person is not logged in to gh: {}",
            out.stderr.trim()
        ));
    }
    for tool in ["just", "npm"] {
        if shell
            .run(&shell::Cmd::new(
                tool,
                &["--version"],
                Duration::from_secs(30),
            ))
            .status
            != Some(0)
        {
            return Err(format!(
                "`{tool}` is not on PATH (`{tool} --version` failed), and the batch's tests need it"
            ));
        }
    }
    // `docker --version` answers without a daemon; `docker info` fails when it is down.
    if shell
        .run(&shell::Cmd::new(
            "docker",
            &["info"],
            Duration::from_secs(30),
        ))
        .status
        != Some(0)
    {
        return Err("`docker` is not usable (`docker info` failed: not installed, or its daemon is down), and the batch's tests need it".to_string());
    }
    Ok(())
}

/// The command's answer once the report is printed: a refused dispatch is a refusal (exit 2).
pub(crate) fn refused_or(report: &merge_pass::MergeReport, ok: bool) -> Result<bool, String> {
    match &report.refused {
        Some(why) => Err(format!("refused: {why}")),
        None => Ok(ok),
    }
}

/// One deploy pass against the real Linear, GitHub, git and site, written to `out`. `Mode::DryRun` forces a dry run and
/// does not read `owners.json`; `Mode::Live` acts only with `apply` and when `owners.json` gives the deploy loop to
/// Kiln, and is refused otherwise.
///
/// `changed` is true when a live pass took an action other than waiting.
pub fn run_deploy_loop(
    args: &LoopArgs,
    mode: Mode,
    apply: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> LoopOutcome {
    crate::git::repos::each(
        args,
        &crate::shared::shell::RealShell {
            interrupted: sandbox::interrupted,
        },
        err,
        &mut |a, _err| run_deploy_loop_one(a, mode, apply, out),
    )
}

fn run_deploy_loop_one(
    args: &LoopArgs,
    mode: Mode,
    apply: bool,
    out: &mut dyn Write,
) -> LoopOutcome {
    match deploy_pass_once(args, mode, apply, out) {
        Ok(DeployEnd::LockBusy) => LoopOutcome::LockBusy,
        Ok(DeployEnd::Done { ok: true, changed }) => LoopOutcome::Ok { changed },
        Ok(DeployEnd::Done { ok: false, changed }) => LoopOutcome::Errors { changed },
        Err(message) => LoopOutcome::Refused(message),
    }
}

/// The site the deploy loop probes for `cfg`'s repository. Without a `[workspace]` it is the one constant; with one it
/// is the `site` of the repository's entry in its product, and a repository with none is refused.
fn deploy_site(cfg: &Config) -> Result<String, String> {
    if cfg.workspace.is_none() {
        return Ok(crate::SITE.to_string());
    }
    let repo = &cfg.repo;
    cfg.products
        .iter()
        .flat_map(|p| &p.repos)
        .find(|r| r.repo.eq_ignore_ascii_case(repo))
        .and_then(|r| r.site.clone())
        .ok_or_else(|| {
            format!("no site is set for {repo}: add site = ... to its [[products.repos]]")
        })
}

fn deploy_pass_once(
    args: &LoopArgs,
    mode: Mode,
    apply: bool,
    out: &mut dyn Write,
) -> Result<DeployEnd, String> {
    let dry_run = match mode {
        Mode::DryRun => true,
        Mode::Live => crate::deploy_dry_run(&args.root, apply)?,
    };
    let cfg = crate::linear::team_projects::load_resolved(&args.root, &args.config)?;
    let site_url = deploy_site(&cfg)?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token)
        .with_repo(cfg.repo.clone());
    // A dry run takes no lock and opens no database. A live pass takes the lock first, then opens the database, then
    // checks that its key may write.
    let (_lock, store) = if dry_run {
        (None, open_store(&cfg.db_path, true)?)
    } else {
        match crate::begin_live_pass_with(&lock::deploy_lock_path(&cfg.db_path), &cfg.db_path, out)?
        {
            Some((l, st)) => (Some(l), Some(st)),
            None => return Ok(DeployEnd::LockBusy),
        }
    };
    if !dry_run {
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
    }
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let deploys = DeployReads::new(
        cfg.repo.clone(),
        github::Gh,
        LocalGit::new(cfg.main_checkout.clone()),
    );
    let site = Site::new(site_url);
    let worktrees = LocalWorktrees {
        main_checkout: cfg.main_checkout.clone(),
        worktrees: cfg.worktrees.clone(),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let now = i64::try_from(now).map_err(|e| e.to_string())?;
    let reads = Reads {
        cfg: &cfg,
        issues: &linear,
        prs: &prs,
        deploys: &deploys,
        site: &site,
    };
    let writes = Writes {
        issues: &linear,
        worktrees: &worktrees,
        store: store.as_ref(),
    };
    let report = deploy_once(&reads, &writes, dry_run, now);
    let (text, ok) = render_pass(&report, dry_run);
    let _ = write!(out, "{text}");
    Ok(DeployEnd::Done {
        ok,
        changed: deploy_changed(&report, dry_run),
    })
}

/// How a deploy pass ended, when it was not refused.
enum DeployEnd {
    LockBusy,
    Done { ok: bool, changed: bool },
}

/// Whether a deploy pass did something: a live pass with an action other than waiting.
fn deploy_changed(report: &crate::deploy_pass::PassReport, dry_run: bool) -> bool {
    !dry_run
        && report
            .plan
            .actions
            .iter()
            .any(|a| !matches!(a, Action::Wait { .. }))
}

/// Whether a merge pass did something: a live pass that dispatched, merged, recorded, handed back or sent back.
fn merge_changed(report: &merge_pass::MergeReport, dry_run: bool) -> bool {
    !dry_run
        && (report.dispatched
            || report.merged > 0
            || !report.records.is_empty()
            || !report.hand_backs.is_empty()
            || !report.sent_back.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A repository root with the committed factory config and an `owners.json`, a token file and a `kiln.toml`
    /// whose database sits in `state/` (which is not created).
    struct World {
        dir: tempfile::TempDir,
        args: LoopArgs,
    }

    impl World {
        fn new(owner: &str) -> World {
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let root = base.join("repo");
            let factory = root.join(".claude/factory");
            std::fs::create_dir_all(&factory).unwrap();
            let committed =
                crate::shared::testutil::committed_root().join(".claude/factory/config.json");
            std::fs::copy(committed, factory.join("config.json")).unwrap();
            std::fs::write(
                factory.join("owners.json"),
                format!(r#"{{"deploy": "{owner}", "merge": "{owner}"}}"#),
            )
            .unwrap();
            let token = base.join("token");
            std::fs::write(&token, "lin_api_key\n").unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
            let config = base.join("kiln.toml");
            std::fs::write(
                &config,
                format!(
                    "allowed_authors = [\"u-1\"]\ndb_path = \"{}\"\nlinear_token_file = \"{}\"\n\n[merge]\nenabled = true\nintegration_dir = \"{}\"\n\n\
                     [[projects]]\nname = \"cityloom\"\nlinear_project_id = \"p1\"\nteam = \"Cityloom\"\npaused = false\n",
                    base.join("state/kiln.db").display(),
                    token.display(),
                    base.join("integration").display()
                ),
            )
            .unwrap();
            World {
                dir,
                args: LoopArgs { config, root },
            }
        }

        fn state(&self) -> PathBuf {
            self.dir.path().join("state")
        }
    }

    fn refused(outcome: LoopOutcome) -> String {
        match outcome {
            LoopOutcome::Refused(message) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn product(name: &str, repo: &str, site: Option<&str>) -> crate::config::ProductConfig {
        crate::config::ProductConfig {
            name: name.into(),
            team: name.into(),
            paused_projects: vec![],
            repos: vec![crate::config::ProductRepo {
                repo: repo.into(),
                site: site.map(str::to_string),
            }],
        }
    }

    #[test]
    fn the_deploy_site_is_the_constant_without_a_workspace() {
        let cfg = crate::shared::testutil::config(vec![]);
        assert_eq!(deploy_site(&cfg), Ok("https://cityloom.app".to_string()));
    }

    #[test]
    fn deploy_site_is_per_repo_of_the_product() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.workspace = Some(crate::config::WorkspaceConfig {
            dir: PathBuf::from("/w"),
        });
        cfg.products = vec![crate::config::ProductConfig {
            name: "P".into(),
            team: "P".into(),
            paused_projects: vec![],
            repos: vec![
                crate::config::ProductRepo {
                    repo: "o/a".into(),
                    site: Some("https://a.example".into()),
                },
                crate::config::ProductRepo {
                    repo: "o/b".into(),
                    site: Some("https://b.example".into()),
                },
                crate::config::ProductRepo {
                    repo: "o/c".into(),
                    site: None,
                },
            ],
        }];
        cfg.repo = "o/a".into();
        assert_eq!(deploy_site(&cfg), Ok("https://a.example".to_string()));
        cfg.repo = "O/B".into();
        assert_eq!(deploy_site(&cfg), Ok("https://b.example".to_string()));
        cfg.repo = "o/c".into();
        assert_eq!(
            deploy_site(&cfg).unwrap_err(),
            "no site is set for o/c: add site = ... to its [[products.repos]]"
        );
    }

    #[test]
    fn in_a_workspace_the_deploy_site_is_the_one_of_the_clones_repo() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.workspace = Some(crate::config::WorkspaceConfig {
            dir: PathBuf::from("/w"),
        });
        cfg.repo = "o/b".into();
        cfg.products = vec![
            product("A", "o/a", None),
            product("B", "o/b", Some("https://b.example")),
            product("C", "o/c", Some("https://c.example")),
        ];
        assert_eq!(deploy_site(&cfg), Ok("https://b.example".to_string()));
    }

    #[test]
    fn a_workspace_repository_without_a_site_is_refused_with_one_line() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.repo = "o/a".into();
        cfg.workspace = Some(crate::config::WorkspaceConfig {
            dir: PathBuf::from("/w"),
        });
        cfg.products = vec![product("A", "o/a", None)];
        let message = deploy_site(&cfg).unwrap_err();
        assert_eq!(
            message,
            "no site is set for o/a: add site = ... to its [[products.repos]]"
        );
    }

    #[test]
    fn deploy_loop_refuses_live_when_the_owner_is_skill() {
        let w = World::new("skill");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let message = refused(run_deploy_loop(
            &w.args,
            Mode::Live,
            true,
            &mut out,
            &mut err,
        ));
        assert!(
            message.contains("--apply is refused") && message.contains("\"skill\""),
            "{message}"
        );
        assert!(out.is_empty() && err.is_empty());
        assert!(!w.state().exists(), "no database or folder");
    }

    #[test]
    fn merge_loop_refuses_live_when_the_owner_is_skill() {
        let w = World::new("skill");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let message = refused(run_merge_loop(&w.args, Mode::Live, &mut out, &mut err));
        assert!(
            message.contains("owners.json")
                && message.contains("\"skill\"")
                && message.contains("merge loop"),
            "{message}"
        );
        assert!(out.is_empty() && err.is_empty());
        assert!(!w.state().exists(), "no lock, database or folder");
    }

    #[test]
    fn merge_loop_reports_lock_busy_when_the_lock_is_held() {
        let w = World::new("kiln");
        std::fs::create_dir_all(w.state()).unwrap();
        let held = crate::shared::lock::try_lock(&merge_lock_path(&w.state().join("kiln.db")))
            .unwrap()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_merge_loop(&w.args, Mode::Live, &mut out, &mut err),
            LoopOutcome::LockBusy
        );
        assert_eq!(String::from_utf8(out).unwrap(), "another pass is running\n");
        assert!(err.is_empty());
        assert!(
            !w.state().join("kiln.db").exists(),
            "a busy lock opens no database"
        );
        drop(held);
    }

    #[test]
    fn dry_run_mode_takes_no_lock_and_opens_no_database() {
        // The owner is the skill: a dry run needs neither the owner nor `enabled`, so it is not refused for them. Where
        // it stops after that depends on the machine's git, so only what it leaves behind is asserted.
        let w = World::new("skill");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        if let LoopOutcome::Refused(message) =
            run_merge_loop(&w.args, Mode::DryRun, &mut out, &mut err)
        {
            assert!(
                !message.contains("owners.json") && !message.contains("enabled"),
                "{message}"
            );
        }
        assert!(!w.state().exists(), "no lock file, database or folder");
    }

    #[test]
    fn deploy_loop_reports_lock_busy_when_the_lock_is_held() {
        let w = World::new("kiln");
        std::fs::create_dir_all(w.state()).unwrap();
        let held = lock::try_lock(&lock::deploy_lock_path(&w.state().join("kiln.db")))
            .unwrap()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_deploy_loop(&w.args, Mode::Live, true, &mut out, &mut err),
            LoopOutcome::LockBusy
        );
        assert_eq!(String::from_utf8(out).unwrap(), "another pass is running\n");
        assert!(err.is_empty());
        assert!(
            !w.state().join("kiln.db").exists(),
            "a busy lock opens no database"
        );
        drop(held);
    }

    #[test]
    fn deploy_dry_run_ignores_a_held_lock() {
        // The pass stops at the missing configuration, which a dry run reaches whatever holds the lock; it never
        // answers LockBusy and never creates the database.
        let w = World::new("kiln");
        std::fs::remove_file(w.args.root.join(".claude/factory/config.json")).unwrap();
        std::fs::create_dir_all(w.state()).unwrap();
        let _held = lock::try_lock(&lock::deploy_lock_path(&w.state().join("kiln.db")))
            .unwrap()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = run_deploy_loop(&w.args, Mode::DryRun, false, &mut out, &mut err);
        assert!(matches!(outcome, LoopOutcome::Refused(_)), "{outcome:?}");
        assert!(out.is_empty() && !w.state().join("kiln.db").exists());
    }

    #[test]
    fn a_pass_that_acted_and_erred_reports_changed_on_errors() {
        // The pure derivation: the live pass's `changed` does not depend on its errors, which the outcome keeps.
        let merged = merge_pass::MergeReport {
            merged: 2,
            errors: vec!["boom".into()],
            ..Default::default()
        };
        assert!(merge_changed(&merged, false));
        let deploy = crate::deploy_pass::PassReport {
            plan: crate::deploy_pass::Plan {
                actions: vec![Action::Finish {
                    identifier: "CLM-1".into(),
                    branch: "factory/clm-1".into(),
                    merge_sha: "abc".into(),
                }],
                errors: vec!["boom".into()],
            },
            failures: vec![],
        };
        assert!(deploy_changed(&deploy, false));
        assert_eq!(
            LoopOutcome::Errors { changed: true },
            LoopOutcome::Errors {
                changed: merge_changed(&merged, false)
            }
        );
    }

    #[test]
    fn changed_is_false_for_a_dry_run() {
        let merged = merge_pass::MergeReport {
            dispatched: true,
            merged: 2,
            records: vec!["r".into()],
            ..Default::default()
        };
        assert!(!merge_changed(&merged, true));
        let deploy = crate::deploy_pass::PassReport {
            plan: crate::deploy_pass::Plan {
                actions: vec![Action::Finish {
                    identifier: "CLM-1".into(),
                    branch: "factory/clm-1".into(),
                    merge_sha: "abc".into(),
                }],
                errors: vec![],
            },
            failures: vec![],
        };
        assert!(!deploy_changed(&deploy, true));
    }

    #[test]
    fn deploy_loop_in_dry_run_mode_ignores_the_owner() {
        // No config.json: the pass stops at reading the configuration, after the owner check a live run makes first.
        let w = World::new("skill");
        std::fs::remove_file(w.args.root.join(".claude/factory/config.json")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let live = refused(run_deploy_loop(
            &w.args,
            Mode::Live,
            true,
            &mut out,
            &mut err,
        ));
        assert!(live.contains("owners.json"), "{live}");
        let dry = refused(run_deploy_loop(
            &w.args,
            Mode::DryRun,
            true,
            &mut out,
            &mut err,
        ));
        assert!(
            dry.contains("config.json") && !dry.contains("owners.json"),
            "{dry}"
        );
        assert!(!w.state().exists());
    }
}
