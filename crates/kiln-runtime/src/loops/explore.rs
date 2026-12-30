//! The exploratory loop as a plain function, which the daemon calls. It runs once per product, in the clone of the product's
//! primary repository, as the feature loop does.

use std::cell::RefCell;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiln_core::provider::Station;
use kiln_core::trust::Trust;
use kiln_core::wake::LoopKind;

use crate::config::{Config, ExploreConfig};
use crate::explore::crawl::{Crawler, SandboxCrawler};
use crate::explore::dedupe::{Deduper, SandboxDeduper};
use crate::explore::linear_env::EvidencePublisher;
use crate::explore::linear_env::LinearEnv;
use crate::explore::pass::{PassOpts, PassOutcome};
use crate::explore::replay::{Replayer, SandboxReplayer};
use crate::explore::session::{Explorer, Limits, SandboxExplorer};
use crate::gates::warm_image::MainWarm;
use crate::git::host::GitHost;
use crate::git::write::Pub;
use crate::implement::evidence_app::SandboxRunner;
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::merge::batch_cmd::BatchPy;
use crate::shared::shell::RealShell;
use crate::shared::source::SecretString;
use crate::store::Store;

/// The loop's settings and the status and labels it files with, or why it may not run: `[explore] enabled = true`, the `Bug review`
/// status, and the labels of a run item and of a bug.
pub(crate) fn settings(cfg: &Config) -> Result<&ExploreConfig, String> {
    let explore = cfg.explore().map_err(|problems| format!("the [explore] section has problems: {}", problems.join("; ")))?;
    if !explore.enabled {
        return Err("[explore] enabled is not true".to_string());
    }
    if cfg.place.bug_review.is_none() {
        return Err("linear.states.bugReview is not configured, and a bug is filed there".to_string());
    }
    if cfg.exploratory_run_label.is_none() || cfg.bug_label.is_none() {
        return Err("linear.labels.exploratoryRun and linear.labels.bug must both be configured".to_string());
    }
    if cfg.notify.as_ref().is_ok_and(|n| !n.configured) {
        return Err("kiln.toml has no [notify] section, and every bug an exploratory run files waits for a person: nobody would be told of one".to_string());
    }
    // The driver ends a session at `max_minutes`, but the station's timeout kills it wherever it is: a shorter one cuts every session
    // before the driver's stop, and nothing is written, so the next pass starts another.
    if let Ok(runner) = cfg.runner() {
        let timeout = runner.for_station(Station::Explore).timeout_seconds;
        if timeout < u64::from(explore.max_minutes) * 60 {
            return Err(format!(
                "the explore station's timeout_seconds ({timeout}, [runner] or [runner.stations.explore]) is shorter than [explore] max_minutes ({}): a session would be killed before it ends",
                explore.max_minutes
            ));
        }
    }
    Ok(explore)
}

/// Why an exploratory pass may not run, or `Ok`. A dry run needs the same, since without it there is nothing to read.
pub(crate) fn explore_refusal(cfg: &Config) -> Result<(), String> {
    settings(cfg).map(|_| ()).map_err(|why| format!("the pass is refused: {why}"))
}

/// What a pass said, as the lines the daemon prints and the loop's answer.
pub(crate) fn render(outcome: &PassOutcome) -> (String, LoopOutcome) {
    let (line, answer) = match outcome {
        PassOutcome::NotDue => ("no run is due".to_string(), LoopOutcome::Ok { changed: false }),
        PassOutcome::Paused { failed, told_now } => {
            (format!("paused after {failed} failed runs{}", if *told_now { "; the owner was told" } else { "" }), LoopOutcome::Ok { changed: *told_now })
        }
        PassOutcome::Started(id) => (format!("started the run {id}"), LoopOutcome::Ok { changed: true }),
        PassOutcome::Stepped(id, step) => (format!("{id}: {step:?} done"), LoopOutcome::Ok { changed: true }),
        PassOutcome::Would(what) => (format!("dry run: would {what}"), LoopOutcome::Ok { changed: false }),
        PassOutcome::Failed(why) => (format!("error: {why}"), LoopOutcome::Errors { changed: false }),
    };
    (format!("Explore: {line}\n"), answer)
}

/// The project a bug is filed in. The run item has none, and a bug with none is placed by nobody: it goes to the product's first
/// project that is not paused; with no such project it is filed with none, for a person to place.
fn bug_project(cfg: &Config) -> String {
    cfg.projects.iter().find(|p| p.team == cfg.linear_team && !p.paused).map(|p| p.tracker_project_id.clone()).unwrap_or_default()
}

/// One exploratory pass over every product, against the real Linear and git. `Mode::DryRun` takes no lock and writes nothing.
pub fn run_explore_loop(args: &LoopArgs, mode: Mode, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    crate::git::repos::each_primary(
        args,
        &RealShell { interrupted: crate::sandbox::interrupted },
        err,
        &|a| crate::linear::team_projects::load_resolved(&a.root, &a.config),
        &mut |a, cfg, err| match explore_once(a, &cfg, mode == Mode::DryRun, out, err) {
            Ok(outcome) => outcome,
            Err(message) => LoopOutcome::Refused(message),
        },
    )
}

fn explore_once(args: &LoopArgs, cfg: &Config, dry_run: bool, out: &mut dyn Write, err: &mut dyn Write) -> Result<LoopOutcome, String> {
    let explore = settings(cfg).map_err(|why| format!("the pass is refused: {why}"))?.clone();
    let token = SecretString::from_file(&cfg.tracker_token_file).map_err(|e| e.to_string())?;
    let linear = LinearClient::new(LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    // A dry run opens no database and takes no lock: it leaves nothing behind.
    let (mut _lock, mut store) = (None, None);
    if !dry_run {
        match crate::begin_live_pass_with(&crate::daemon::start::loop_lock_path(LoopKind::Explore, &cfg.db_path, cfg.unit()), &cfg.db_path, out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(RefCell::new(st))),
            None => return Ok(LoopOutcome::LockBusy),
        }
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
    }
    crate::shared::states::refuse_missing_bug_review(&linear, cfg)?;
    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let owner = cfg.notify.as_ref().ok().and_then(|n| n.owner.clone());
    let (Some(run_label), Some(bug_label)) = (cfg.exploratory_run_label.as_deref(), cfg.bug_label.as_deref()) else {
        return Err("the run and bug labels are not configured".to_string());
    };
    let Some(bug_state) = cfg.place.bug_review.as_deref() else {
        return Err("linear.states.bugReview is not configured".to_string());
    };
    let bug_project = bug_project(cfg);
    // A dry run writes nothing, so it tells nobody.
    let notify = (!dry_run).then(|| crate::notify::live_env(cfg, &trust, &linear)).transpose()?;
    let shell = RealShell { interrupted: crate::sandbox::interrupted };

    // Only a live pass makes sandboxes: a dry run needs no `[sandbox]` and touches no container.
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let live = store.is_some();
    let implement = live.then(|| cfg.implement().map_err(|problems| problems.join("; "))).transpose()?;
    let gate_sandbox = implement
        .as_ref()
        .map(|i| {
            i.gate_sandbox.as_ref().ok_or("[implement.gate_sandbox] is required while [explore] is enabled: the crawl and the exploring run in the app sandbox")
        })
        .transpose()?;
    let warm = live.then(|| MainWarm::from_config(cfg)).transpose()?;
    let backends = live.then(|| crate::sandbox::backends(cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))).transpose()?;
    let runner_config = live.then(|| cfg.runner().map_err(|problems| problems.join("; "))).transpose()?;
    let sandbox_config = live.then(|| crate::sandbox::sandbox_config(cfg)).transpose()?;
    // The station's attempts are noted over a connection of their own: the pass's one is borrowed for the ports while it runs.
    let station_store = live.then(|| Store::open(&cfg.db_path).map_err(|e| e.to_string())).transpose()?;
    let mut secrets = Vec::new();
    let mut scratch = None;
    if let Some(implement) = &implement {
        secrets.push(SecretString::from_file(&cfg.tracker_token_file).map_err(|e| e.to_string())?.expose().to_string());
        let dir = implement.scratch_dir.join("explore");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{} cannot be made: {e}", dir.display()))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{} cannot be made private: {e}", dir.display()))?;
        scratch = Some(dir);
        // The sandboxes run branch code and a model: an interrupt must end them and remove them.
        crate::sandbox::install_signal_handlers();
    }
    let port_of = |run: &str| -> Result<u16, String> {
        let store = store.as_ref().ok_or("no store")?;
        store.borrow_mut().port_for(run, 20000, &|port| crate::implement::workspace::listening(&shell, port)).map_err(|e| e.to_string())
    };
    let sandbox_runner = match (&backends, gate_sandbox, &warm) {
        (Some((docker, stale)), Some(gate), Some(warm)) => Some(SandboxRunner { sandbox: docker, infra: stale, cfg: gate, warm, now: &now }),
        _ => None,
    };
    let crawler = match (&sandbox_runner, gate_sandbox, &scratch, &runner_config) {
        (Some(runner), Some(gate), Some(scratch), Some(runner_config)) => Some(SandboxCrawler {
            runner,
            port_of: &port_of,
            root: &args.root,
            factory: &cfg.factory_dir,
            base: format!("origin/{}", cfg.github_base),
            scratch,
            timeout: Duration::from_secs(u64::from(gate.app_timeout_min).min(u64::from(explore.crawl_minutes)) * 60),
            restricted_uid: runner_config.restricted_uid,
            secrets: &secrets,
        }),
        _ => None,
    };
    let replayer = match (&sandbox_runner, gate_sandbox, &scratch, &runner_config) {
        (Some(runner), Some(gate), Some(scratch), Some(runner_config)) => Some(SandboxReplayer {
            runner,
            port_of: &port_of,
            root: &args.root,
            factory: &cfg.factory_dir,
            base: format!("origin/{}", cfg.github_base),
            scratch,
            // Two replays and the app's start come to one job: the app step's own limit bounds it.
            timeout: Duration::from_secs(u64::from(gate.app_timeout_min) * 60),
            restricted_uid: runner_config.restricted_uid,
            secrets: &secrets,
        }),
        _ => None,
    };
    let dedupe_prompt = live.then(|| crate::config::prompts::read_prompt(&cfg.factory_dir, cfg.agents_dir.as_deref(), "dedupe")).transpose()?;
    let deduper = match (&backends, &runner_config, &station_store, &dedupe_prompt) {
        (Some((docker, _)), Some(runner), Some(station_store), Some(prompt)) => {
            Some(SandboxDeduper { repo: &cfg.repo, runner, sandbox: docker, store: station_store, now: &now, agent_file: prompt, secrets: &secrets })
        }
        _ => None,
    };
    // The App's installation token is fetched afresh by every command that needs it, and is in that command's environment alone.
    let batch = BatchPy { shell: &shell, scripts_dir: cfg.factory_dir.join("scripts"), checkout: args.root.clone() };
    let app_token = || batch.app_token();
    let publisher = live.then(|| Pub {
        git: GitHost { shell: &shell, repo: args.root.clone() },
        shell: &shell,
        token: &app_token,
        repo: &cfg.repo,
        base: &cfg.github_base,
        evidence_branch: &cfg.evidence_branch,
    });
    let explorer = match (&backends, gate_sandbox, &warm, &runner_config, &sandbox_config, &station_store) {
        (Some((docker, _)), Some(gate), Some(warm), Some(runner), Some(sandbox_config), Some(station_store)) => Some(SandboxExplorer {
            runner: crate::explore::session::Runner { runner, sandbox: docker, store: station_store, now: &now },
            repo: &cfg.repo,
            root: &args.root,
            gate,
            factory: &cfg.factory_dir,
            agents_dir: cfg.agents_dir.as_deref(),
            warm,
            api_key_file: &sandbox_config.api_key_file,
            port_of: &port_of,
            limits: Limits { max_turns: explore.max_turns, max_minutes: explore.max_minutes },
            max_candidates: explore.max_candidates,
            secrets: &secrets,
        }),
        _ => None,
    };
    let mut env = LinearEnv {
        tracker: &linear,
        shell: &shell,
        root: &args.root,
        trust: &trust,
        team: &cfg.linear_team,
        done_state: &cfg.done_state,
        bug_state,
        bug_project: &bug_project,
        notify: notify.as_ref(),
        run_label,
        bug_label,
        owner_email: owner.as_deref(),
        known_items_max: explore.known_items_max,
        max_failed_runs: explore.max_failed_runs,
        crawler: crawler.as_ref().map(|c| c as &dyn Crawler),
        explorer: explorer.as_ref().map(|e| e as &dyn Explorer),
        replayer: replayer.as_ref().map(|r| r as &dyn Replayer),
        deduper: deduper.as_ref().map(|d| d as &dyn Deduper),
        pictures: publisher.as_ref().map(|p| p as &dyn EvidencePublisher),
        secrets: &secrets,
        interrupted: &crate::sandbox::interrupted,
    };
    let outcome = crate::explore::pass::run(&mut env, &explore, PassOpts { dry_run });
    // A notification that could not be sent never fails the pass: it is a line of its report.
    for failure in crate::notify::take_failures(notify.as_ref()) {
        let _ = writeln!(err, "notify: {failure}");
    }
    let (text, answer) = render(&outcome);
    let _ = write!(out, "{text}");
    if let PassOutcome::Failed(why) = &outcome {
        let _ = writeln!(err, "{why}");
    }
    Ok(answer)
}

/// A configuration with the exploratory loop on, for the tests of what starts it.
#[cfg(test)]
pub(crate) mod testkit {
    use crate::config::{Config, ExploreConfig};

    pub fn settings(enabled: bool) -> ExploreConfig {
        ExploreConfig {
            enabled,
            interval_hours: 24,
            max_turns: 60,
            max_minutes: 30,
            crawl_minutes: 10,
            max_candidates: 10,
            max_bugs: 5,
            max_failed_runs: 3,
            known_items_max: 300,
        }
    }

    pub fn statuses(cfg: &mut Config) {
        cfg.place.bug_review = Some("Bug review".into());
        cfg.exploratory_run_label = Some("exploratoryRun".into());
        cfg.bug_label = Some("bug".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(enabled: bool) -> Config {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.explore = Ok(testkit::settings(enabled));
        testkit::statuses(&mut cfg);
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        cfg
    }

    #[test]
    fn a_bug_goes_to_the_first_project_of_the_team_that_is_not_paused() {
        use crate::shared::testutil::{project, project_in};
        let mut c = cfg(true);
        c.linear_team = "Cityloom".into();
        c.projects = vec![project_in("other-team", "Tools"), project("paused", true), project("first", false), project("second", false)];
        assert_eq!(bug_project(&c), "first");
        c.projects = vec![project_in("other-team", "Tools"), project("paused", true)];
        assert_eq!(bug_project(&c), "", "none: the bug is left for a person to place");
        c.projects.clear();
        assert_eq!(bug_project(&c), "");
    }

    #[test]
    fn a_configured_loop_is_not_refused() {
        assert_eq!(explore_refusal(&cfg(true)), Ok(()));
    }

    #[test]
    fn the_loop_is_refused_saying_why() {
        let why = |c: Config| explore_refusal(&c).unwrap_err();
        assert!(why(cfg(false)).contains("enabled is not true"));
        let mut c = cfg(true);
        c.place.bug_review = None;
        assert!(why(c).contains("linear.states.bugReview"));
        let mut c = cfg(true);
        c.exploratory_run_label = None;
        assert!(why(c).contains("linear.labels.exploratoryRun"));
        let mut c = cfg(true);
        c.bug_label = None;
        assert!(why(c).contains("linear.labels.bug"));
        let mut c = cfg(true);
        c.notify = Ok(Default::default());
        assert!(why(c).contains("[notify]"));
        let mut c = cfg(true);
        c.explore = Err(vec!["explore.max_bugz is not a setting".into()]);
        assert!(why(c).contains("max_bugz"));
    }

    #[test]
    fn a_station_timeout_shorter_than_the_session_is_refused() {
        let mut c = cfg(true);
        let minutes = u64::from(c.explore().unwrap().max_minutes);
        c.runner = Ok(crate::config::RunnerConfig {
            model: "m".into(),
            cpus: 2,
            memory: "4g".into(),
            timeout_seconds: minutes * 60 - 1,
            source_repo: "r".into(),
            source_remote: "origin".into(),
            restricted_uid: 1000,
            claude_allowed_tools: vec![],
            per_station: Default::default(),
            max_tokens_per_work_item: None,
        });
        let why = explore_refusal(&c).unwrap_err();
        assert!(why.contains("timeout_seconds") && why.contains("max_minutes"), "{why}");
        c.runner.as_mut().unwrap().timeout_seconds = minutes * 60;
        assert_eq!(explore_refusal(&c), Ok(()), "as long as the session is enough");
        // The station's own override is the one that counts, in both directions.
        let over = |seconds: u64| crate::config::StationOverride { model: None, memory: None, timeout_seconds: Some(seconds) };
        c.runner.as_mut().unwrap().timeout_seconds = 60;
        c.runner.as_mut().unwrap().per_station.insert("explore".into(), over(minutes * 60));
        assert_eq!(explore_refusal(&c), Ok(()), "a long override over a short default");
        c.runner.as_mut().unwrap().timeout_seconds = minutes * 60;
        c.runner.as_mut().unwrap().per_station.insert("explore".into(), over(60));
        assert!(explore_refusal(&c).is_err(), "a short override over a long default");
    }

    #[test]
    fn what_a_pass_said_becomes_a_line_and_an_answer() {
        use crate::explore::rules::RunStep;
        let said = |o: PassOutcome| render(&o);
        assert_eq!(said(PassOutcome::NotDue), ("Explore: no run is due\n".to_string(), LoopOutcome::Ok { changed: false }));
        assert_eq!(said(PassOutcome::Started("CLM-5".into())), ("Explore: started the run CLM-5\n".to_string(), LoopOutcome::Ok { changed: true }));
        assert_eq!(said(PassOutcome::Stepped("CLM-5".into(), RunStep::Start)).1, LoopOutcome::Ok { changed: true });
        assert_eq!(said(PassOutcome::Would("x".into())).1, LoopOutcome::Ok { changed: false });
        let told = said(PassOutcome::Paused { failed: 3, told_now: true });
        assert!(told.0.contains("owner was told") && told.1 == LoopOutcome::Ok { changed: true });
        let quiet = said(PassOutcome::Paused { failed: 3, told_now: false });
        assert!(!quiet.0.contains("owner was told") && quiet.1 == LoopOutcome::Ok { changed: false });
        let failed = said(PassOutcome::Failed("down".into()));
        assert!(failed.0.contains("error: down") && failed.1 == LoopOutcome::Errors { changed: false });
    }
}
