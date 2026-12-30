//! Starting the daemon: its lock, and which loops it runs.

use std::path::{Path, PathBuf};

use kiln_core::wake::LoopKind;

use crate::config::Config;
use crate::shared::lock::{self, PassLock};

/// The loops the daemon runs, and the ones it leaves alone with the reason.
#[derive(Debug, PartialEq, Eq)]
pub struct Eligibility {
    pub run: Vec<LoopKind>,
    pub skipped: Vec<(LoopKind, String)>,
}

/// The loops that may run for `cfg`: the five of the factory, and ideate and feature only when their sections turn them
/// on. A `[feature]` with problems counts as on, so that its refusal says what they are.
fn candidates(cfg: &Config) -> Vec<LoopKind> {
    let mut kinds = vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan];
    if cfg.ideate().is_ok_and(|i| i.enabled) {
        kinds.push(LoopKind::Ideate);
    }
    if cfg.feature().map_or_else(|problems| !problems.is_empty(), |f| f.enabled) {
        kinds.push(LoopKind::Feature);
    }
    kinds
}

/// Which loops the daemon runs. A dry run runs every loop that is configured. A live daemon runs a loop only when the loop's own
/// refusal function does not refuse it, so the two cannot drift apart; its first message line is the reason a loop is
/// skipped.
pub fn eligible_loops(cfg: &Config, dry_run: bool) -> Eligibility {
    let kinds = candidates(cfg);
    if dry_run {
        return Eligibility { run: kinds, skipped: Vec::new() };
    }
    let mut out = Eligibility { run: Vec::new(), skipped: Vec::new() };
    for kind in kinds {
        match refusal(kind, cfg) {
            Ok(()) => out.run.push(kind),
            Err(message) => out.skipped.push((kind, message.lines().next().unwrap_or_default().to_string())),
        }
    }
    out
}

/// `eligible_loops` over every repository's configuration: a loop runs when it is eligible for at least one repository,
/// and is skipped (with the first repository's reason) only when it is ineligible everywhere.
pub fn eligible_loops_all(roots: &[(PathBuf, Config)], dry_run: bool) -> Eligibility {
    let all: Vec<Eligibility> = roots.iter().map(|(_, cfg)| eligible_loops(cfg, dry_run)).collect();
    let mut out = Eligibility { run: Vec::new(), skipped: Vec::new() };
    for kind in [LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan, LoopKind::Ideate, LoopKind::Feature] {
        if all.iter().any(|e| e.run.contains(&kind)) {
            out.run.push(kind);
        } else if let Some((_, reason)) = all.first().and_then(|e| e.skipped.iter().find(|(k, _)| *k == kind)) {
            out.skipped.push((kind, reason.clone()));
        }
    }
    out
}

/// Why the loop would refuse to run live, by its own check.
fn refusal(kind: LoopKind, cfg: &Config) -> Result<(), String> {
    match kind {
        // `true` asks for the live deploy pass.
        LoopKind::Deploy => crate::deploy_dry_run(cfg, true).map(|_| ()),
        LoopKind::Merge => crate::loops::merge_refusal(cfg, false),
        LoopKind::Intake => crate::intake_refusal(cfg, false),
        LoopKind::Plan => crate::plan_refusal(cfg, false),
        LoopKind::Implement => crate::implement::cmd::implement_refusal(cfg, false),
        LoopKind::Ideate => crate::loops::ideate::ideate_refusal(cfg, false),
        LoopKind::Feature => crate::loops::feature::feature_refusal(cfg),
    }
}

/// The lock file of a loop's pass, beside the database.
pub fn loop_lock_path(kind: LoopKind, db_path: &Path) -> PathBuf {
    match kind {
        LoopKind::Deploy => lock::deploy_lock_path(db_path),
        LoopKind::Merge => crate::loops::merge_lock_path(db_path),
        LoopKind::Intake => crate::lock_path(db_path),
        LoopKind::Plan => crate::plan_lock_path(db_path),
        LoopKind::Implement => lock::implement_lock_path(db_path),
        LoopKind::Ideate => crate::loops::ideate::ideate_lock_path(db_path),
        LoopKind::Feature => crate::loops::feature::feature_lock_path(db_path),
    }
}

/// The loops whose pass lock another process holds right now (each lock is tried once and released at once).
pub fn warn_held_locks(db_path: &Path, loops: &[LoopKind]) -> Result<Vec<LoopKind>, String> {
    let mut held = Vec::new();
    for &kind in loops {
        if lock::try_lock(&loop_lock_path(kind, db_path))?.is_none() {
            held.push(kind);
        }
    }
    Ok(held)
}

/// Takes the daemon lock; `Ok(None)` means another daemon holds it.
pub fn take_daemon_lock(db_path: &Path) -> Result<Option<PassLock>, String> {
    lock::try_lock(&lock::daemon_lock_path(db_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::shared::testutil;

    const ALL: [LoopKind; 5] = [LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan];

    /// A configuration whose sections are all valid and every one of them enabled except as `on` says.
    struct Sections {
        deploy: bool,
        intake: bool,
        plan: bool,
        merge: bool,
        implement: bool,
        sonar: bool,
        sandbox: bool,
        runner: bool,
    }

    const ALL_ON: Sections = Sections { deploy: true, intake: true, plan: true, merge: true, implement: true, sonar: true, sandbox: true, runner: true };

    fn cfg_with(s: &Sections) -> Config {
        let mut cfg = testutil::config(vec![]);
        cfg.deploy = Ok(config::DeployConfig { enabled: s.deploy, timeout_minutes: 120, file_fix: true });
        cfg.intake = Ok(config::IntakeConfig { enabled: s.intake });
        cfg.plan = Ok(config::PlanConfig { enabled: s.plan, require_approval_from: None });
        cfg.merge = Ok(config::MergeConfig { enabled: s.merge, integration_dir: "i".into(), test_timeout_minutes: 180, bisect_max_runs: 3 });
        cfg.implement = Ok(config::ImplementConfig {
            enabled: s.implement,
            scratch_dir: "s".into(),
            logs_dir: "l".into(),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            pre_implement_timeout_min: 30,
            max_import_bytes: 1 << 20,
            sonar: s.sonar.then(|| config::SonarConfig {
                base_url: "https://sonarcloud.io".into(),
                project_key: "k".into(),
                token_file: None,
                pull_requests: true,
            }),
            gate_sandbox: s.sandbox.then(|| config::GateSandboxConfig {
                cpus: 4,
                memory: "8g".into(),
                red_timeout_min: 30,
                green_timeout_min: 90,
                app_timeout_min: 45,
                provision_script: "p".into(),
                tiles_dir: "t".into(),
                registries: vec![],
            }),
        });
        if s.runner {
            cfg.runner = Ok(config::RunnerConfig {
                model: "m".into(),
                cpus: 2,
                memory: "4g".into(),
                timeout_seconds: 60,
                source_repo: "r".into(),
                source_remote: "origin".into(),
                restricted_uid: 1000,
                claude_allowed_tools: vec![],
                per_station: Default::default(),
                max_tokens_per_work_item: None,
            });
        }
        cfg
    }

    fn run_of(cfg: &Config) -> Vec<LoopKind> {
        eligible_loops(cfg, false).run
    }

    #[test]
    fn deploy_with_enabled_false_is_skipped() {
        let got = eligible_loops(&cfg_with(&Sections { deploy: false, ..ALL_ON }), false);
        assert_eq!(got.run, vec![LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan]);
        assert_eq!(got.skipped.iter().map(|(k, _)| *k).collect::<Vec<_>>(), vec![LoopKind::Deploy]);
        assert!(got.skipped[0].1.contains("[deploy] enabled"), "{:?}", got.skipped);
        assert!(!got.skipped[0].1.contains('\n'));
    }

    fn ideate_on(enabled: bool) -> Config {
        let mut cfg = cfg_with(&ALL_ON);
        cfg.ideate = Ok(config::IdeateConfig { enabled, max_open: 5, interval_hours: 24, proposed_state: "Proposed".into() });
        cfg
    }

    #[test]
    fn the_daemon_does_not_schedule_ideate_when_it_is_disabled() {
        for dry_run in [false, true] {
            let got = eligible_loops(&ideate_on(false), dry_run);
            assert!(!got.run.contains(&LoopKind::Ideate), "{got:?}");
            assert!(got.skipped.is_empty(), "a loop that is off is not announced as skipped: {got:?}");
        }
    }

    #[test]
    fn the_daemon_runs_ideate_when_enabled() {
        let got = eligible_loops(&ideate_on(true), false);
        assert_eq!(got.run.last(), Some(&LoopKind::Ideate));
        let all = eligible_loops(&ideate_on(true), true);
        assert_eq!(all.run.last(), Some(&LoopKind::Ideate));
        assert_eq!(loop_lock_path(LoopKind::Ideate, Path::new("/v/db")), PathBuf::from("/v/ideate.lock"));
    }

    fn feature_on(enabled: bool) -> Config {
        let mut cfg = cfg_with(&ALL_ON);
        cfg.feature = Ok(crate::loops::feature::testkit::settings(enabled));
        crate::loops::feature::testkit::statuses(&mut cfg);
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        cfg
    }

    #[test]
    fn the_daemon_runs_the_feature_loop_only_when_enabled() {
        for dry_run in [false, true] {
            let off = eligible_loops(&feature_on(false), dry_run);
            assert!(!off.run.contains(&LoopKind::Feature) && off.skipped.is_empty(), "{off:?}");
            assert_eq!(eligible_loops(&feature_on(true), dry_run).run.last(), Some(&LoopKind::Feature));
            let all = [(PathBuf::from("/a"), feature_on(false)), (PathBuf::from("/b"), feature_on(true))];
            assert_eq!(eligible_loops_all(&all, dry_run).run.last(), Some(&LoopKind::Feature), "one repository is enough");
        }
        assert_eq!(loop_lock_path(LoopKind::Feature, Path::new("/v/db")), PathBuf::from("/v/feature.lock"));
    }

    #[test]
    fn a_feature_loop_that_can_tell_nobody_is_skipped_saying_so() {
        let mut cfg = feature_on(true);
        cfg.notify = Ok(Default::default());
        let got = eligible_loops(&cfg, false);
        assert!(!got.run.contains(&LoopKind::Feature));
        assert!(got.skipped.iter().any(|(k, why)| *k == LoopKind::Feature && why.contains("[notify]")), "{got:?}");
    }

    #[test]
    fn a_feature_loop_that_is_on_and_cannot_run_is_skipped_with_the_reason() {
        let mut cfg = feature_on(true);
        cfg.place.feature = None;
        let got = eligible_loops(&cfg, false);
        assert!(!got.run.contains(&LoopKind::Feature));
        assert!(got.skipped.iter().any(|(k, why)| *k == LoopKind::Feature && why.contains("statuses")), "{got:?}");
        // A section with a mistake in it is told of too: whether it is on cannot be read.
        cfg.feature = Err(vec!["feature.max_task is not a setting".into()]);
        let got = eligible_loops(&cfg, false);
        assert!(got.skipped.iter().any(|(k, why)| *k == LoopKind::Feature && why.contains("max_task")), "{got:?}");
    }

    #[test]
    fn dry_run_makes_every_loop_eligible() {
        let got = eligible_loops(&testutil::config(vec![]), true);
        assert_eq!(got.run, ALL[..5].to_vec(), "ideate is not scheduled while it is off");
        assert!(got.skipped.is_empty());
    }

    #[test]
    fn a_disabled_implement_section_is_not_eligible() {
        let got = eligible_loops(&cfg_with(&Sections { implement: false, ..ALL_ON }), false);
        assert_eq!(got.run, vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Plan]);
        assert_eq!(got.skipped.len(), 1);
        assert!(got.skipped[0].1.contains("[implement] enabled"), "{:?}", got.skipped);
    }

    #[test]
    fn intake_with_enabled_false_is_skipped() {
        let run = run_of(&cfg_with(&Sections { intake: false, ..ALL_ON }));
        assert_eq!(run, vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Plan], "planning is switched apart from intake");
    }

    #[test]
    fn plan_with_enabled_false_is_skipped_and_intake_still_runs() {
        let got = eligible_loops(&cfg_with(&Sections { plan: false, ..ALL_ON }), false);
        assert_eq!(got.run, vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake]);
        assert_eq!(got.skipped.len(), 1);
        assert!(got.skipped[0].1.contains("[plan] enabled"), "{:?}", got.skipped);
        assert_eq!(loop_lock_path(LoopKind::Plan, Path::new("/v/db")), PathBuf::from("/v/plan.lock"));
    }

    #[test]
    fn merge_with_enabled_false_is_skipped_and_implement_still_runs() {
        let run = run_of(&cfg_with(&Sections { merge: false, ..ALL_ON }));
        assert_eq!(run, vec![LoopKind::Deploy, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan]);
    }

    #[test]
    fn implement_is_skipped_without_sonar_or_gate_sandbox_or_runner() {
        for s in [Sections { sonar: false, ..ALL_ON }, Sections { sandbox: false, ..ALL_ON }, Sections { runner: false, ..ALL_ON }] {
            let got = eligible_loops(&cfg_with(&s), false);
            assert_eq!(got.run, vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Plan]);
            assert_eq!(got.skipped[0].0, LoopKind::Implement);
        }
    }

    #[test]
    fn eligibility_equals_the_refusals() {
        let section_sets = [
            ALL_ON,
            Sections { deploy: false, ..ALL_ON },
            Sections { intake: false, ..ALL_ON },
            Sections { plan: false, ..ALL_ON },
            Sections { merge: false, ..ALL_ON },
            Sections { sonar: false, ..ALL_ON },
            Sections { runner: false, ..ALL_ON },
        ];
        for (n, s) in section_sets.iter().enumerate() {
            let cfg = cfg_with(s);
            let run = run_of(&cfg);
            for (kind, refused) in [
                (LoopKind::Deploy, crate::deploy_dry_run(&cfg, true).map(|_| ())),
                (LoopKind::Merge, crate::loops::merge_refusal(&cfg, false)),
                (LoopKind::Implement, crate::implement::cmd::implement_refusal(&cfg, false)),
                (LoopKind::Intake, crate::intake_refusal(&cfg, false)),
                (LoopKind::Plan, crate::plan_refusal(&cfg, false)),
            ] {
                assert_eq!(run.contains(&kind), refused.is_ok(), "{kind:?} with section set {n}");
            }
        }
    }

    #[test]
    fn an_invalid_section_is_skipped_with_its_problem() {
        let mut cfg = cfg_with(&ALL_ON);
        cfg.merge = Err(vec!["bad key".to_string()]);
        let got = eligible_loops(&cfg, false);
        assert_eq!(got.skipped[0].0, LoopKind::Merge);
        assert!(got.skipped[0].1.contains("[merge] section has problems: bad key"), "{:?}", got.skipped);
    }

    #[test]
    fn a_loop_runs_when_any_repository_is_eligible_and_is_skipped_with_the_first_reason_only_when_none_is() {
        let a = cfg_with(&Sections { merge: false, intake: false, ..ALL_ON });
        let b = cfg_with(&Sections { deploy: false, intake: false, ..ALL_ON });
        let reason = eligible_loops(&a, false).skipped.iter().find(|(k, _)| *k == LoopKind::Intake).unwrap().1.clone();
        let got = eligible_loops_all(&[(PathBuf::from("a"), a), (PathBuf::from("b"), b)], false);
        assert!(got.run.contains(&LoopKind::Deploy) && got.run.contains(&LoopKind::Merge), "{got:?}");
        assert_eq!(got.skipped, vec![(LoopKind::Intake, reason)]);
        assert_eq!(got.run.len() + got.skipped.len(), 5);
    }

    #[test]
    fn a_single_root_gives_what_eligible_loops_gives() {
        let cfg = cfg_with(&Sections { merge: false, ..ALL_ON });
        let one = eligible_loops_all(&[(PathBuf::from("a"), cfg.clone())], false);
        assert_eq!(one, eligible_loops(&cfg, false));
    }
}
