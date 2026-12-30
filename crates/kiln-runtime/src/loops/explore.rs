//! The exploratory loop as a plain function, which the daemon calls. It runs once per product, in the clone of the product's
//! primary repository, as the feature loop does.

use std::io::Write;

use crate::config::{Config, ExploreConfig};
use crate::loops::{LoopArgs, LoopOutcome, Mode};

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

/// One exploratory pass over every product. The pass itself is built in a later task of the stage; until then a pass that is
/// eligible says so and does nothing.
pub fn run_explore_loop(_args: &LoopArgs, _mode: Mode, _out: &mut dyn Write, _err: &mut dyn Write) -> LoopOutcome {
    LoopOutcome::Refused("the exploratory pass is not built yet".to_string())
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
}
