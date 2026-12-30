//! The ideate loop as a plain function, which the daemon calls. It runs once per product, in the clone of the product's primary repository.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::config::prompts::read_prompt;
use crate::ideate::pass::{IdeateEnv, IdeateOpts, IdeateReport, IdeateStation, ideate_once};
use crate::ideate::{IDEATE_AGENT_NAME, IdeateInput, IdeateRunner};
use crate::intake::station_host;
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::shared::shell::{RealShell, Shell};
use crate::shared::source::{SecretString, SourceError};
use crate::{sandbox, store};
use kiln_core::station::Reply;

/// Why an ideate pass may not run, or `Ok`. A live pass needs `[ideate] enabled = true`; a dry run writes nothing and
/// needs only a section that loads (it names the state proposals go to).
pub(crate) fn ideate_refusal(cfg: &Config, dry_run: bool) -> Result<(), String> {
    match cfg.ideate() {
        Ok(ideate) if ideate.enabled || dry_run => Ok(()),
        Ok(_) => Err("the pass is refused: [ideate] enabled is not true in the configuration".to_string()),
        Err(problems) => Err(format!("the pass is refused: the [ideate] section has problems: {}", problems.join("; "))),
    }
}

/// The ideate loop's lock sits beside the database, next to the other loops'.
pub(crate) fn ideate_lock_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("ideate.lock")
}

/// Whether the daemon's ideate pass is due: none ever ran, or the interval has passed since the last one ended.
pub(crate) fn ideate_due(last_end: Option<i64>, now: i64, interval_hours: u32) -> bool {
    last_end.is_none_or(|end| now >= end.saturating_add(i64::from(interval_hours) * 3600))
}

pub(crate) use kiln_core::tracker::TeamStates;

impl TeamStates for LinearClient {
    fn state_exists(&self, team: &str, state: &str) -> Result<bool, SourceError> {
        LinearClient::state_exists(self, team, state)
    }
}

/// The state proposals go to must exist in the team, or nothing is run.
pub(crate) fn check_proposed(states: &dyn TeamStates, team: &str, state: &str) -> Result<(), String> {
    match states.state_exists(team, state) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("the pass is refused: the team {team} has no state named {state:?} (linear.proposed)")),
        Err(e) => Err(format!("the states of {team} could not be read: {e}")),
    }
}

/// The station's prompt.
pub(crate) fn read_agent_file(factory_dir: &Path, agents_dir: Option<&Path>) -> Result<String, String> {
    read_prompt(factory_dir, agents_dir, IDEATE_AGENT_NAME).map_err(|why| format!("{why}; copy deploy/ideate.agent.example.md there from Kiln's repository"))
}

/// Where a finished pass is recorded: the `Store`, or a fake in the tests.
pub(crate) trait IdeateLog {
    fn record(&self, pass: &store::IdeatePass) -> Result<(), String>;
}

impl IdeateLog for store::Store {
    fn record(&self, pass: &store::IdeatePass) -> Result<(), String> {
        self.record_ideate_pass(pass).map_err(|e| e.to_string())
    }
}

/// Why the pass ended other than cleanly, as a fixed phrase for its row (never an issue's text).
fn stopped_on(report: &IdeateReport, interrupted: bool) -> Option<String> {
    match (interrupted, &report.stop, report.errors.len()) {
        (true, _, _) => Some("interrupted".to_string()),
        (false, Some(stop), _) => Some(stop.phrase.to_string()),
        (false, None, 0) => None,
        (false, None, n) => Some(format!("finished with {n} error{}", if n == 1 { "" } else { "s" })),
    }
}

/// The text of a pass, and whether it succeeded: not when a step failed or Claude stopped it.
fn render_report(report: &IdeateReport, team: &str, dry_run: bool) -> (String, bool) {
    let mut text = if dry_run {
        format!(
            "Ideate dry run ({team}): {} proposed issues open, room for {}; a pass would {}run the station\n",
            report.open,
            report.room,
            if report.would_run { "" } else { "not " }
        )
    } else {
        format!("Ideate ({team}): {} proposed ({} were open, room for {}), {} dropped\n", report.proposed.len(), report.open, report.room, report.dropped.len())
    };
    for identifier in &report.proposed {
        text.push_str(&format!("  proposed {identifier}\n"));
    }
    for (title, why) in &report.dropped {
        text.push_str(&format!("  dropped {title}: {why}\n"));
    }
    for note in &report.notes {
        text.push_str(&format!("  note: {note}\n"));
    }
    for error in &report.errors {
        text.push_str(&format!("  error: {error}\n"));
    }
    if let Some(stop) = &report.stop {
        text.push_str(&format!("  stopped: {}: {}\n", stop.phrase, stop.detail));
    }
    (text, report.errors.is_empty() && report.stop.is_none())
}

/// What follows `ideate_once`: prints the report; for a live pass (`log` is `Some`) records the product's row. Answers
/// whether the pass succeeded: not when it had errors or stopped, nor when its row could not be written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_ideate(
    report: &IdeateReport,
    product: &str,
    team: &str,
    dry_run: bool,
    (started_at, ended_at): (i64, i64),
    interrupted: bool,
    log: Option<&dyn IdeateLog>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let (text, mut ok) = render_report(report, team, dry_run);
    let _ = write!(out, "{text}");
    let Some(log) = log.filter(|_| !dry_run) else {
        return ok;
    };
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let row = store::IdeatePass {
        started_at,
        ended_at,
        product: product.to_string(),
        proposed: count(report.proposed.len()),
        dropped: count(report.dropped.len()),
        stopped_on: stopped_on(report, interrupted),
    };
    if let Err(e) = log.record(&row) {
        let _ = writeln!(err, "the pass could not be recorded: {e}");
        ok = false;
    }
    ok
}

/// How one product's pass ended; `stopped` when the API key is refused or the limit is spent, which no later product can fix.
pub(crate) struct ProductEnd {
    pub outcome: LoopOutcome,
    pub stopped: bool,
}

/// Runs `pass` once per product, in the clone of its primary repository: the other repositories of a product, and every
/// product after one that `stopped`, are left out. A repository that no product lists is the repository of its own pass.
/// `load` reads one clone's configuration.
pub(crate) fn ideate_each_product(
    args: &LoopArgs,
    shell: &dyn Shell,
    err: &mut dyn Write,
    load: &dyn Fn(&LoopArgs) -> Result<Config, String>,
    pass: &mut dyn FnMut(&LoopArgs, Config, &mut dyn Write) -> ProductEnd,
) -> LoopOutcome {
    let mut stopped = false;
    crate::git::repos::each_applicable(args, shell, err, &mut |a, err| {
        if stopped {
            return None;
        }
        match load(a) {
            Err(message) => Some(LoopOutcome::Refused(message)),
            Ok(cfg) if !cfg.product_repos().is_empty() && !cfg.is_primary() => None,
            Ok(cfg) => {
                let end = pass(a, cfg, err);
                stopped = end.stopped;
                Some(end.outcome)
            }
        }
    })
}

/// One ideate pass over every product against the real Linear, Docker sandboxes, git and clock, written to `out` and `err`.
/// `Mode::DryRun` takes no lock, opens no database and needs no `enabled`.
///
/// `changed` is true when a live pass created an issue.
pub fn run_ideate_loop(args: &LoopArgs, mode: Mode, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let opts = IdeateOpts { dry_run: mode == Mode::DryRun };
    ideate_each_product(
        args,
        &RealShell { interrupted: sandbox::interrupted },
        err,
        &|a| crate::linear::team_projects::load_resolved(&a.root, &a.config),
        &mut |_, cfg, err| ideate_product(cfg, &opts, out, err),
    )
}

enum End {
    LockBusy,
    Done { ok: bool, changed: bool, stopped: bool },
}

fn ideate_product(cfg: Config, opts: &IdeateOpts, out: &mut dyn Write, err: &mut dyn Write) -> ProductEnd {
    match ideate_pass_once(cfg, opts, out, err) {
        Ok(End::LockBusy) => ProductEnd { outcome: LoopOutcome::LockBusy, stopped: false },
        Ok(End::Done { ok: true, changed, stopped }) => ProductEnd { outcome: LoopOutcome::Ok { changed }, stopped },
        Ok(End::Done { ok: false, changed, stopped }) => ProductEnd { outcome: LoopOutcome::Errors { changed }, stopped },
        Err(message) => ProductEnd { outcome: LoopOutcome::Refused(message), stopped: false },
    }
}

/// Stands in for the station in a dry run, which never reaches it.
struct NoStation;

impl IdeateStation for NoStation {
    fn propose(&self, _: &IdeateInput) -> Reply<Vec<crate::ideate::proposals::Proposal>> {
        Reply::Failed("a dry run calls no station".to_string())
    }
}

fn ideate_pass_once(cfg: Config, opts: &IdeateOpts, out: &mut dyn Write, err: &mut dyn Write) -> Result<End, String> {
    ideate_refusal(&cfg, opts.dry_run)?;
    let ideate = cfg.ideate().map_err(|problems| problems.join("; "))?.clone();
    let token = SecretString::from_file(&cfg.tracker_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = LinearClient::new(LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let team = cfg.ideate_team().to_string();
    check_proposed(&linear, &team, &ideate.proposed_state)?;
    let projects: Vec<(String, String, bool)> =
        cfg.projects.iter().filter(|p| p.team == team).map(|p| (p.tracker_project_id.clone(), p.name.clone(), p.paused)).collect();
    let repos = match cfg.product_repos() {
        repos if repos.is_empty() => vec![cfg.repo.clone()],
        repos => repos,
    };

    // A dry run reads Linear and reports: no agent file, self-check, lock, database or station.
    let (mut _lock, mut store, mut agent_file, mut runner_cfg) = (None, None, String::new(), None);
    if !opts.dry_run {
        agent_file = read_agent_file(&cfg.factory_dir, cfg.agents_dir.as_deref())?;
        runner_cfg = Some(crate::station_config_refusal(&cfg)?);
        match crate::begin_live_pass_with(&ideate_lock_path(&cfg.db_path), &cfg.db_path, out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(st)),
            None => return Ok(End::LockBusy),
        }
    }
    // Only a live pass makes sandboxes: a dry run needs no `[sandbox]` and touches no container.
    let mut backends = None;
    let mut station: Option<IdeateRunner> = None;
    if let (Some(runner), Some(store)) = (runner_cfg, &store) {
        let (docker, stale) = &*backends.insert(sandbox::backends(&cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))?);
        // Stations run sandboxes: an interrupt must end the running one and remove it.
        sandbox::install_signal_handlers();
        station_host::prepare_host(runner, docker, stale, &sandbox::Process, &now, err)?;
        station = Some(IdeateRunner { repo: &cfg.repo, runner, sandbox: docker, store, now: &now, secrets: &secrets });
    }
    let idle = NoStation;
    let station: &dyn IdeateStation = station.as_ref().map_or(&idle, |s| s);

    let env = IdeateEnv {
        team: &team,
        repos: &repos,
        primary: &repos[0],
        proposed_state: &ideate.proposed_state,
        done_state: &cfg.done_state,
        max_open: ideate.max_open,
        projects: &projects,
        lister: &linear,
        creator: &linear,
        station,
        agent_file: &agent_file,
        interrupted: &sandbox::interrupted,
    };
    let started_at = now();
    let report = ideate_once(&env, opts);
    let ended_at = now();
    let log = store.as_ref().map(|st| st as &dyn IdeateLog);
    let ok = finish_ideate(&report, cfg.product_name(), &team, opts.dry_run, (started_at, ended_at), sandbox::interrupted(), log, out, err);
    Ok(End::Done { ok, changed: !opts.dry_run && !report.proposed.is_empty(), stopped: report.stop.is_some() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ProductConfig, ProductRepo};
    use crate::ideate::pass::IdeateReport;
    use crate::shared::shell::Recorder;
    use crate::shared::source::SourceError;
    use kiln_core::task::Stop;
    use std::cell::RefCell;
    use std::path::Path;

    fn ideate_cfg(enabled: Option<bool>) -> Config {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.ideate = Ok(crate::config::IdeateConfig { enabled: enabled.unwrap_or(false), max_open: 5, interval_hours: 24, proposed_state: "Proposed".into() });
        cfg
    }

    #[test]
    fn refused_unless_ideate_is_enabled() {
        assert!(ideate_refusal(&ideate_cfg(Some(true)), false).is_ok());
        let off = ideate_refusal(&ideate_cfg(Some(false)), false).unwrap_err();
        assert!(off.contains("[ideate] enabled"), "{off}");
        assert!(ideate_refusal(&ideate_cfg(Some(false)), true).is_ok(), "a dry run does not need it");
    }

    #[test]
    fn a_section_with_problems_is_refused_even_for_a_dry_run() {
        let mut cfg = ideate_cfg(Some(true));
        cfg.ideate = Err(vec!["linear.proposed is missing".into()]);
        for dry_run in [false, true] {
            let e = ideate_refusal(&cfg, dry_run).unwrap_err();
            assert!(e.contains("linear.proposed is missing"), "{e}");
        }
    }

    #[test]
    fn a_held_lock_says_so_and_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        assert_eq!(ideate_lock_path(&db), dir.path().join("ideate.lock"));
        let held = crate::begin_live_pass_with(&ideate_lock_path(&db), &db, &mut Vec::new()).unwrap().unwrap();
        let mut out = Vec::new();
        assert!(crate::begin_live_pass_with(&ideate_lock_path(&db), &db, &mut out).unwrap().is_none());
        assert!(String::from_utf8(out).unwrap().contains("another pass is running"));
        // The intake loop's own lock is a different file.
        assert!(crate::begin_live_pass(&db, &mut Vec::new()).unwrap().is_some());
        drop(held);
    }

    struct States(Result<bool, SourceError>);
    impl TeamStates for States {
        fn state_exists(&self, _: &str, _: &str) -> Result<bool, SourceError> {
            self.0.clone()
        }
    }

    #[test]
    fn a_missing_proposed_state_refuses_before_any_station() {
        assert!(check_proposed(&States(Ok(true)), "Cityloom", "Proposed").is_ok());
        let e = check_proposed(&States(Ok(false)), "Cityloom", "Proposed").unwrap_err();
        assert!(e.contains("Proposed") && e.contains("Cityloom"), "{e}");
        let e = check_proposed(&States(Err(SourceError::Transport("down".into()))), "Cityloom", "Proposed").unwrap_err();
        assert!(e.contains("down"), "{e}");
    }

    #[test]
    fn a_missing_agent_file_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let e = read_agent_file(dir.path(), None).unwrap_err();
        assert!(e.contains(&dir.path().join("agents/ideate.md").display().to_string()) && e.contains("ideate.agent.example.md"), "{e}");
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::write(dir.path().join("agents/ideate.md"), "propose").unwrap();
        assert_eq!(read_agent_file(dir.path(), None).unwrap(), "propose");
        let shared = tempfile::tempdir().unwrap();
        std::fs::write(shared.path().join("ideate.md"), "shared").unwrap();
        std::fs::remove_file(dir.path().join("agents/ideate.md")).unwrap();
        assert_eq!(read_agent_file(dir.path(), Some(shared.path())).unwrap(), "shared");
    }

    /// Two products: `o/a` (primary) with `o/b`, and `o/c`.
    fn workspace(dir: &Path) -> LoopArgs {
        let toml = format!(
            "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/a\"\n[[products.repos]]\nrepo = \"o/b\"\n\
             [[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"o/c\"\n",
            dir.join("ws").display()
        );
        let config = dir.join("kiln.toml");
        std::fs::write(&config, toml).unwrap();
        LoopArgs { config, root: dir.join("root") }
    }

    fn config_of(args: &LoopArgs) -> Result<Config, String> {
        let name = args.root.parent().unwrap();
        let repo = format!("{}/{}", name.parent().unwrap().file_name().unwrap().to_str().unwrap(), name.file_name().unwrap().to_str().unwrap());
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.repo = repo;
        let product = |name: &str, repos: &[&str]| ProductConfig {
            name: name.into(),
            team: name.into(),
            paused_projects: vec![],
            repos: repos.iter().map(|r| ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect(),
        };
        cfg.products = vec![product("A", &["o/a", "o/b"]), product("C", &["o/c"])];
        Ok(cfg)
    }

    fn walk(args: &LoopArgs, ends: Vec<ProductEnd>) -> (LoopOutcome, Vec<String>) {
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok(""), Recorder::ok("")]);
        let (ran, mut ends) = (RefCell::new(Vec::new()), ends.into_iter());
        let outcome = ideate_each_product(args, &shell, &mut Vec::new(), &config_of, &mut |_, cfg, _| {
            ran.borrow_mut().push(cfg.repo.clone());
            ends.next().expect("one end per product")
        });
        (outcome, ran.into_inner())
    }

    fn end(outcome: LoopOutcome, stopped: bool) -> ProductEnd {
        ProductEnd { outcome, stopped }
    }

    #[test]
    fn each_product_runs_in_its_primary_clone_and_a_failure_does_not_stop_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path());
        let ends = vec![end(LoopOutcome::Refused("no agent file".into()), false), end(LoopOutcome::Ok { changed: true }, false)];
        let (outcome, ran) = walk(&args, ends);
        assert_eq!(ran, ["o/a", "o/c"], "the primaries only, and the second still ran");
        assert!(matches!(outcome, LoopOutcome::Ok { changed: true } | LoopOutcome::Errors { .. }), "{outcome:?}");
    }

    #[test]
    fn a_claude_stop_skips_the_remaining_products() {
        let dir = tempfile::tempdir().unwrap();
        let args = workspace(dir.path());
        let (outcome, ran) = walk(&args, vec![end(LoopOutcome::Errors { changed: false }, true)]);
        assert_eq!(ran, ["o/a"]);
        assert!(matches!(outcome, LoopOutcome::Errors { .. }), "{outcome:?}");
    }

    struct Log(RefCell<Vec<crate::store::IdeatePass>>);
    impl IdeateLog for Log {
        fn record(&self, pass: &crate::store::IdeatePass) -> Result<(), String> {
            self.0.borrow_mut().push(pass.clone());
            Ok(())
        }
    }

    fn report() -> IdeateReport {
        IdeateReport { open: 2, room: 3, proposed: vec!["CLM-101".into(), "CLM-102".into()], dropped: vec![("T".into(), "dup".into())], ..Default::default() }
    }

    #[test]
    fn one_row_is_recorded_per_product_and_a_dry_run_records_none() {
        let log = Log(RefCell::default());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(finish_ideate(&report(), "A", "Cityloom", false, (10, 20), false, Some(&log), &mut out, &mut err));
        assert!(finish_ideate(&report(), "C", "Cityloom", false, (30, 40), false, Some(&log), &mut out, &mut err));
        let rows = log.0.borrow();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].product.as_str(), rows[0].proposed, rows[0].dropped, rows[0].stopped_on.clone()), ("A", 2, 1, None));
        assert_eq!(rows[1].product, "C");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("CLM-101") && text.contains("dup"), "{text}");
        assert!(finish_ideate(&report(), "A", "Cityloom", true, (1, 2), false, Some(&log), &mut Vec::new(), &mut Vec::new()));
        assert_eq!(log.0.borrow().len(), 2, "a dry run leaves no row");
    }

    #[test]
    fn the_row_names_a_stop_an_interrupt_or_the_error_count_never_issue_text() {
        let log = Log(RefCell::default());
        let stopped = IdeateReport { stop: Some(Stop { phrase: "Claude login failed", detail: "secret detail".into() }), ..Default::default() };
        let failed = IdeateReport { errors: vec!["a".into(), "b".into()], ..Default::default() };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(!finish_ideate(&stopped, "A", "T", false, (1, 2), false, Some(&log), &mut out, &mut err));
        assert!(!finish_ideate(&failed, "A", "T", false, (1, 2), false, Some(&log), &mut out, &mut err));
        finish_ideate(&report(), "A", "T", false, (1, 2), true, Some(&log), &mut out, &mut err);
        let rows = log.0.borrow();
        assert_eq!(rows[0].stopped_on.as_deref(), Some("Claude login failed"));
        assert_eq!(rows[1].stopped_on.as_deref(), Some("finished with 2 errors"));
        assert_eq!(rows[2].stopped_on.as_deref(), Some("interrupted"));
    }

    #[test]
    fn ideate_due_is_true_with_no_pass_and_after_the_interval_only() {
        let hour = 3600;
        assert!(ideate_due(None, 1_000, 24));
        assert!(!ideate_due(Some(1_000), 1_000 + 24 * hour - 1, 24));
        assert!(ideate_due(Some(1_000), 1_000 + 24 * hour, 24));
        assert!(ideate_due(Some(1_000), 1_000 + 25 * hour, 24));
        assert!(!ideate_due(Some(5_000), 1_000, 24), "a clock that went back is not due");
    }
}
