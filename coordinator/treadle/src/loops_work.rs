//! The intake and implement loops as plain functions, like `loops` does for deploy and merge: `treadle intake once`,
//! `treadle implement once` and the daemon call the same ones, so they cannot diverge. Each may be restricted to one
//! project and/or one issue (`Restrict`); `Restrict::default()` is the whole loop, as the commands always ran it.

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use treadle_core::trust::Trust;

use crate::github::ShellGh;
use crate::implement_cmd::{self, ImplementDeps, ImplementEnd};
use crate::implement_pass::ImplementOpts;
use crate::intake_pass::{self, IntakeOpts, IntakeReport};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::shell::RealShell;
use crate::source::SecretString;
use crate::{config, faults_gate, github, sandbox, triage_cmd};

/// What a run of intake or implement may work on. Both `None` is every issue the loop reads, as the commands ran it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restrict {
    /// Only issues of the project with this Linear project id.
    pub project: Option<String>,
    /// Only the issue with this identifier (`CLM-12`, in either case).
    pub issue: Option<String>,
}

/// How an intake pass ended, when it was not refused.
enum IntakeEnd {
    LockBusy,
    Done { ok: bool, changed: bool },
}

/// Whether an intake pass did something: a live pass that took, planned or handed back an issue.
pub(crate) fn intake_changed(report: &IntakeReport, dry_run: bool) -> bool {
    !dry_run && (report.taken > 0 || report.planned > 0 || report.handed_back > 0)
}

/// One intake pass against the real Linear, GitHub, `sbx`, git and clock, written to `out` and `err`. `Mode::DryRun`
/// takes no lock, opens no database and needs neither the owner nor `enabled`; `Mode::Live` needs both. `max` bounds
/// the issues taken from the queue.
///
/// `changed` is true when a live pass took, planned or handed back an issue.
pub fn run_intake_loop(args: &LoopArgs, mode: Mode, r: &Restrict, max: Option<u32>, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = IntakeOpts { max, dry_run: mode == Mode::DryRun, project: r.project.clone(), issue: r.issue.clone() };
    match intake_pass_once(args, &opts, out, err) {
        Ok(IntakeEnd::LockBusy) => LoopOutcome::LockBusy,
        Ok(IntakeEnd::Done { ok: true, changed }) => LoopOutcome::Ok { changed },
        Ok(IntakeEnd::Done { ok: false, changed }) => LoopOutcome::Errors { changed },
        Err(message) => LoopOutcome::Refused(message),
    }
}

fn intake_pass_once(args: &LoopArgs, opts: &IntakeOpts, out: &mut dyn Write, err: &mut dyn Write) -> Result<IntakeEnd, String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    crate::intake_refusal(&args.root, &cfg, opts.dry_run)?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = LinearClient::new(LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);

    // A dry run opens no database and takes no lock: it leaves nothing behind. A live pass takes the lock, then
    // opens the database.
    let (mut _lock, mut store) = (None, None);
    if !opts.dry_run {
        match crate::begin_live_pass(&cfg.db_path, out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(st)),
            None => return Ok(IntakeEnd::LockBusy),
        }
    }

    let sbx = sandbox::Sbx::new(sandbox::Process);
    let (mut claude, mut gate) = (None, None);
    if let Some(store) = &store {
        let runner = crate::station_config_refusal(&cfg).map_err(|(_, problems)| problems)?;
        let intake = cfg.intake().map_err(|problems| problems.join("; "))?;
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
        // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
        sandbox::install_signal_handlers();
        triage_cmd::prepare_host(runner, &sbx, &sandbox::Process, &now, err)?;
        claude = Some(intake_pass::ClaudeStations { cfg: &cfg, runner, root: &args.root, sandbox: &sbx, store, now: &now, secrets: &secrets });
        gate = Some(faults_gate::GateFaults {
            runner: &sandbox::Process,
            clone: runner.source_repo.clone(),
            tools_dir: intake.tools_dir.clone(),
            scratch: cfg.db_path.with_file_name("intake-plans"),
        });
    }
    let idle = crate::NoStation;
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
    let log = store.as_ref().map(|st| st as &dyn crate::PassLog);
    let ok = crate::finish_pass(&report, opts.dry_run, (started_at, ended_at), sandbox::interrupted(), log, out, err);
    Ok(IntakeEnd::Done { ok, changed: intake_changed(&report, opts.dry_run) })
}

/// One implement pass against the real Linear, GitHub, `sbx`, git and clock, written to `out` and `err`. `Mode::DryRun`
/// takes no lock, opens no database and needs neither the owner nor `enabled`; `Mode::Live` needs both. `max` bounds
/// the issues worked.
///
/// `changed` is true when a live pass moved an issue at least one step or handed one back.
pub fn run_implement_loop(args: &LoopArgs, mode: Mode, r: &Restrict, max: Option<u32>, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = ImplementOpts { max, dry_run: mode == Mode::DryRun, project: r.project.clone(), issue: r.issue.clone() };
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
    let cfg = config::load(&root, &args.config).map_err(|problems| problems.join("\n"))?;
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    // Every command goes through the one shell, so each has a time limit and an interrupt ends it.
    let real_shell = RealShell { interrupted: sandbox::interrupted };
    let sbx = sandbox::Sbx::new(sandbox::Process);
    let deps = ImplementDeps {
        linear_url: LINEAR_URL,
        gh: Box::new(|| ShellGh { shell: &real_shell }),
        shell: &real_shell,
        install_handlers: Box::new(sandbox::install_signal_handlers),
        interrupted: Box::new(sandbox::interrupted),
        now: Box::new(now),
        prepare_host: Box::new(|runner, err| triage_cmd::prepare_host(runner, &sbx, &sandbox::Process, &now, err)),
        live: Box::new(|live| implement_cmd::live_pass(live, &config_file)),
    };
    implement_cmd::run_end(&cfg, &root, opts, &deps, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implement_pass::ImplementReport;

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
        assert!(!implement_cmd::implement_changed(&idle, false));
        for report in [
            ImplementReport { advanced: 1, ..Default::default() },
            ImplementReport { handed_back: 1, ..Default::default() },
            ImplementReport { advanced: 1, errors: vec!["boom".into()], ..Default::default() },
        ] {
            assert!(implement_cmd::implement_changed(&report, false), "{report:?}");
            assert!(!implement_cmd::implement_changed(&report, true), "{report:?}");
        }
        // Waiting is not a change.
        assert!(!implement_cmd::implement_changed(&ImplementReport { waiting: 2, ..Default::default() }, false));
    }
}
