//! The exploratory loop as a plain function, which the daemon calls. It runs once per product, in the clone of the product's
//! primary repository, as the feature loop does.

use std::io::Write;

use kiln_core::trust::Trust;
use kiln_core::wake::LoopKind;

use crate::config::{Config, ExploreConfig};
use crate::explore::linear_env::LinearEnv;
use crate::explore::pass::{PassOpts, PassOutcome};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::shared::shell::RealShell;
use crate::shared::source::SecretString;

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
        PassOutcome::NotBuiltYet(id, step) => (format!("{id}: {step:?} is not built yet; nothing was written"), LoopOutcome::Ok { changed: false }),
        PassOutcome::Would(what) => (format!("dry run: would {what}"), LoopOutcome::Ok { changed: false }),
        PassOutcome::Failed(why) => (format!("error: {why}"), LoopOutcome::Errors { changed: false }),
    };
    (format!("Explore: {line}\n"), answer)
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
    let mut _lock = None;
    if !dry_run {
        match crate::begin_live_pass_with(&crate::daemon::start::loop_lock_path(LoopKind::Explore, &cfg.db_path, cfg.unit()), &cfg.db_path, out)? {
            Some((l, _)) => _lock = Some(l),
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
    let shell = RealShell { interrupted: crate::sandbox::interrupted };
    let mut env = LinearEnv {
        tracker: &linear,
        shell: &shell,
        root: &args.root,
        trust: &trust,
        team: &cfg.linear_team,
        done_state: &cfg.done_state,
        run_label,
        bug_label,
        owner_email: owner.as_deref(),
        known_items_max: explore.known_items_max,
        max_failed_runs: explore.max_failed_runs,
    };
    let outcome = crate::explore::pass::run(&mut env, &explore, PassOpts { dry_run });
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
    fn what_a_pass_said_becomes_a_line_and_an_answer() {
        use crate::explore::rules::RunStep;
        let said = |o: PassOutcome| render(&o);
        assert_eq!(said(PassOutcome::NotDue), ("Explore: no run is due\n".to_string(), LoopOutcome::Ok { changed: false }));
        assert_eq!(said(PassOutcome::Started("CLM-5".into())), ("Explore: started the run CLM-5\n".to_string(), LoopOutcome::Ok { changed: true }));
        assert_eq!(said(PassOutcome::Stepped("CLM-5".into(), RunStep::Start)).1, LoopOutcome::Ok { changed: true });
        assert_eq!(said(PassOutcome::NotBuiltYet("CLM-5".into(), RunStep::NeedCrawl)).1, LoopOutcome::Ok { changed: false });
        assert_eq!(said(PassOutcome::Would("x".into())).1, LoopOutcome::Ok { changed: false });
        let told = said(PassOutcome::Paused { failed: 3, told_now: true });
        assert!(told.0.contains("owner was told") && told.1 == LoopOutcome::Ok { changed: true });
        let quiet = said(PassOutcome::Paused { failed: 3, told_now: false });
        assert!(!quiet.0.contains("owner was told") && quiet.1 == LoopOutcome::Ok { changed: false });
        let failed = said(PassOutcome::Failed("down".into()));
        assert!(failed.0.contains("error: down") && failed.1 == LoopOutcome::Errors { changed: false });
    }
}
