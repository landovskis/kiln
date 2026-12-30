//! Starting the daemon: its lock, and which loops it runs.

use std::path::{Path, PathBuf};

use kiln_core::wake::LoopKind;

use crate::config::Config;
use crate::daemon::units::{Unit, UnitLoop, lock_slug};
use crate::shared::lock::{self, PassLock};

/// Every loop kind.
pub const ALL: [LoopKind; 8] =
    [LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan, LoopKind::Ideate, LoopKind::Feature, LoopKind::Explore];

/// The loops the daemon runs, and the ones it leaves alone with the reason.
#[derive(Debug, PartialEq, Eq)]
pub struct Eligibility {
    pub run: Vec<LoopKind>,
    pub skipped: Vec<(LoopKind, String)>,
}

/// The loops that may run for `cfg`: the five of the factory, and ideate, feature and explore only when their sections turn
/// them on. A `[feature]` or `[explore]` with problems counts as on, so that its refusal says what they are.
fn candidates(cfg: &Config) -> Vec<LoopKind> {
    let mut kinds = vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement, LoopKind::Intake, LoopKind::Plan];
    if cfg.ideate().is_ok_and(|i| i.enabled) {
        kinds.push(LoopKind::Ideate);
    }
    if cfg.feature().map_or_else(|problems| !problems.is_empty(), |f| f.enabled) {
        kinds.push(LoopKind::Feature);
    }
    if cfg.explore().map_or_else(|problems| !problems.is_empty(), |e| e.enabled) {
        kinds.push(LoopKind::Explore);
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

/// `eligible_loops` over the configurations of a unit's repositories: a loop runs when it is eligible for at least one
/// repository, and is skipped (with the first repository's reason) only when it is ineligible for all of them.
fn eligible_loops_all(cfgs: &[&Config], dry_run: bool) -> Eligibility {
    let all: Vec<Eligibility> = cfgs.iter().map(|cfg| eligible_loops(cfg, dry_run)).collect();
    let mut out = Eligibility { run: Vec::new(), skipped: Vec::new() };
    for kind in ALL {
        if all.iter().any(|e| e.run.contains(&kind)) {
            out.run.push(kind);
        } else if let Some((_, reason)) = all.first().and_then(|e| e.skipped.iter().find(|(k, _)| *k == kind)) {
            out.skipped.push((kind, reason.clone()));
        }
    }
    out
}

/// Each unit's name with the loops the daemon runs for it, judged by the configurations of that unit's own repositories.
/// A unit none of whose repositories could be loaded keeps every loop: its clone may come back while the daemon runs, and
/// a pass that may not run refuses by itself.
pub fn eligible_by_unit(units: &[Unit], loaded: &[(PathBuf, Config)], dry_run: bool) -> Vec<(String, Eligibility)> {
    let of_unit = |name: &str| {
        let cfgs: Vec<&Config> = loaded.iter().map(|(_, cfg)| cfg).filter(|cfg| cfg.unit() == name).collect();
        if cfgs.is_empty() { Eligibility { run: ALL.to_vec(), skipped: Vec::new() } } else { eligible_loops_all(&cfgs, dry_run) }
    };
    units.iter().map(|unit| (unit.name.clone(), of_unit(&unit.name))).collect()
}

/// The (loop, unit) pairs that run.
pub fn loops_to_run(eligible: &[(String, Eligibility)]) -> Vec<UnitLoop> {
    eligible.iter().flat_map(|(unit, e)| e.run.iter().map(|&kind| (kind, unit.clone()))).collect()
}

/// What the start-up line says is running: each unit with its loops.
pub fn running_line(eligible: &[(String, Eligibility)]) -> String {
    let units: Vec<String> = eligible
        .iter()
        .map(|(unit, e)| {
            let kinds: Vec<&str> = e.run.iter().map(|k| k.name()).collect();
            format!("{unit} ({})", if kinds.is_empty() { "no loop".to_string() } else { kinds.join(", ") })
        })
        .collect();
    format!("running {} loop(s): {}; stop it with SIGTERM", loops_to_run(eligible).len(), units.join(", "))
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
        LoopKind::Explore => crate::loops::explore::explore_refusal(cfg),
    }
}

/// The lock file of a loop's pass for one unit, beside the database: each (loop, unit) has its own.
pub fn loop_lock_path(kind: LoopKind, db_path: &Path, unit: &str) -> PathBuf {
    db_path.with_file_name(format!("{}-{}.lock", kind.name(), lock_slug(unit)))
}

/// Those of `loops` whose pass lock another process holds right now (each lock is tried once and released at once).
pub fn warn_held_locks(db_path: &Path, loops: &[UnitLoop]) -> Result<Vec<UnitLoop>, String> {
    let mut held = Vec::new();
    for (kind, unit) in loops {
        if lock::try_lock(&loop_lock_path(*kind, db_path, unit))?.is_none() {
            held.push((*kind, unit.clone()));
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
    use crate::daemon::units::every_loop;
    use crate::shared::testutil;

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
        assert_eq!(loop_lock_path(LoopKind::Ideate, Path::new("/v/db"), "CityLoom"), PathBuf::from("/v/ideate-cityloom.lock"));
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
            let (off, on) = (feature_on(false), feature_on(true));
            assert_eq!(eligible_loops_all(&[&off, &on], dry_run).run.last(), Some(&LoopKind::Feature), "one repository is enough");
        }
        assert_eq!(
            loop_lock_path(LoopKind::Feature, Path::new("/v/db"), "shop"),
            loop_lock_path(LoopKind::Ideate, Path::new("/v/db"), "shop").with_file_name("feature-shop.lock")
        );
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

    fn explore_on(enabled: bool) -> Config {
        let mut cfg = cfg_with(&ALL_ON);
        cfg.explore = Ok(crate::loops::explore::testkit::settings(enabled));
        crate::loops::explore::testkit::statuses(&mut cfg);
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        // The session's thirty minutes fit in the station's timeout.
        if let Ok(runner) = cfg.runner.as_mut() {
            runner.timeout_seconds = 3600;
        }
        cfg
    }

    #[test]
    fn the_daemon_runs_the_explore_loop_only_when_enabled() {
        for dry_run in [false, true] {
            let off = eligible_loops(&explore_on(false), dry_run);
            assert!(!off.run.contains(&LoopKind::Explore) && off.skipped.is_empty(), "{off:?}");
            assert_eq!(eligible_loops(&explore_on(true), dry_run).run.last(), Some(&LoopKind::Explore));
        }
        assert_eq!(
            loop_lock_path(LoopKind::Explore, Path::new("/v/db"), "shop"),
            loop_lock_path(LoopKind::Ideate, Path::new("/v/db"), "shop").with_file_name("explore-shop.lock")
        );
    }

    #[test]
    fn an_explore_loop_that_is_on_and_cannot_run_is_skipped_with_the_reason() {
        let mut cfg = explore_on(true);
        cfg.place.bug_review = None;
        let got = eligible_loops(&cfg, false);
        assert!(!got.run.contains(&LoopKind::Explore));
        assert!(got.skipped.iter().any(|(k, why)| *k == LoopKind::Explore && why.contains("linear.states.bugReview")), "{got:?}");
        let mut cfg = explore_on(true);
        cfg.explore = Err(vec!["explore.max_bugz is not a setting".into()]);
        let got = eligible_loops(&cfg, false);
        assert!(got.skipped.iter().any(|(k, why)| *k == LoopKind::Explore && why.contains("max_bugz")), "{got:?}");
        let mut cfg = explore_on(true);
        cfg.notify = Ok(Default::default());
        assert!(eligible_loops(&cfg, false).skipped.iter().any(|(k, why)| *k == LoopKind::Explore && why.contains("[notify]")));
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
        assert_eq!(loop_lock_path(LoopKind::Plan, Path::new("/v/db"), "CityLoom"), PathBuf::from("/v/plan-cityloom.lock"));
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
        let got = eligible_loops_all(&[&a, &b], false);
        assert!(got.run.contains(&LoopKind::Deploy) && got.run.contains(&LoopKind::Merge), "{got:?}");
        assert_eq!(got.skipped, vec![(LoopKind::Intake, reason)]);
        assert_eq!(got.run.len() + got.skipped.len(), 5);
    }

    /// Units A (repositories o/a1 and o/a2) and B (o/b), with the configurations of the repositories in `loaded`.
    fn two_units(loaded: Vec<(&str, Config)>) -> (Vec<Unit>, Vec<(PathBuf, Config)>) {
        let product = |name: &str, repos: &[&str]| config::ProductConfig {
            name: name.into(),
            team: name.into(),
            paused_projects: vec![],
            repos: repos.iter().map(|r| config::ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect(),
        };
        let loaded: Vec<(PathBuf, Config)> = loaded
            .into_iter()
            .map(|(repo, mut cfg)| {
                cfg.repo = repo.into();
                cfg.products = vec![product("A", &["o/a1", "o/a2"]), product("B", &["o/b"])];
                (PathBuf::from(repo), cfg)
            })
            .collect();
        (crate::daemon::units::units(&loaded).unwrap(), loaded)
    }

    #[test]
    fn a_loop_is_run_only_for_the_units_with_a_repository_it_is_eligible_for() {
        let off = || cfg_with(&Sections { implement: false, ..ALL_ON });
        // One of A's two repositories is enough for A; none of B's is eligible.
        let (units, loaded) = two_units(vec![("o/a1", off()), ("o/a2", cfg_with(&ALL_ON)), ("o/b", off())]);
        let got = eligible_by_unit(&units, &loaded, false);
        let run = loops_to_run(&got);
        assert!(run.contains(&(LoopKind::Implement, "A".to_string())), "{run:?}");
        assert!(!run.contains(&(LoopKind::Implement, "B".to_string())), "{run:?}");
        assert!(run.contains(&(LoopKind::Merge, "B".to_string())), "B keeps its other loops: {run:?}");
        assert_eq!(got[0].1.skipped, vec![]);
        assert_eq!(got[1].1.skipped.iter().map(|(k, _)| *k).collect::<Vec<_>>(), [LoopKind::Implement]);
        assert_eq!(running_line(&got), "running 9 loop(s): A (deploy, merge, implement, intake, plan), B (deploy, merge, intake, plan); stop it with SIGTERM");
    }

    #[test]
    fn the_start_up_line_says_when_a_unit_has_no_loop() {
        let one = |unit: &str, run: Vec<LoopKind>| (unit.to_string(), Eligibility { run, skipped: vec![] });
        let line = running_line(&[one("A", vec![LoopKind::Merge]), one("B", vec![])]);
        assert_eq!(line, "running 1 loop(s): A (merge), B (no loop); stop it with SIGTERM");
    }

    #[test]
    fn a_unit_with_no_loaded_repository_keeps_every_loop() {
        let (units, loaded) = two_units(vec![("o/a1", cfg_with(&Sections { implement: false, ..ALL_ON }))]);
        for dry_run in [false, true] {
            let got = eligible_by_unit(&units, &loaded, dry_run);
            assert_eq!(got[1], ("B".to_string(), Eligibility { run: ALL.to_vec(), skipped: vec![] }));
        }
    }

    #[test]
    fn a_single_root_gives_what_eligible_loops_gives() {
        let cfg = cfg_with(&Sections { merge: false, ..ALL_ON });
        let one = eligible_loops_all(&[&cfg], false);
        assert_eq!(one, eligible_loops(&cfg, false));
    }

    #[test]
    fn lock_paths_differ_by_kind_and_by_unit() {
        let db = Path::new("/v/db");
        let kinds = [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Plan, LoopKind::Implement, LoopKind::Ideate];
        let mut seen = std::collections::HashSet::new();
        for kind in kinds {
            for unit in ["CityLoom", "Other"] {
                assert!(seen.insert(loop_lock_path(kind, db, unit)), "{kind:?} {unit} shares a lock");
            }
        }
        assert_eq!(loop_lock_path(LoopKind::Implement, db, "CityLoom"), PathBuf::from("/v/implement-cityloom.lock"));
    }

    #[test]
    fn the_same_kind_and_unit_always_give_the_same_path() {
        let db = Path::new("/v/db");
        assert_eq!(loop_lock_path(LoopKind::Merge, db, "A b"), loop_lock_path(LoopKind::Merge, db, "A b"));
        assert_eq!(loop_lock_path(LoopKind::Merge, db, "A b"), PathBuf::from("/v/merge-a-b.lock"));
    }

    #[test]
    fn a_pass_of_one_unit_finds_its_lock_busy_while_another_unit_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        let a = loop_lock_path(LoopKind::Implement, &db, "a");
        let b = loop_lock_path(LoopKind::Implement, &db, "b");
        let held = lock::try_lock(&a).unwrap().unwrap();
        assert!(lock::try_lock(&a).unwrap().is_none(), "the same unit's pass finds it busy");
        let beside = lock::try_lock(&b).unwrap();
        assert!(beside.is_some(), "another unit's pass takes its lock while the first unit's is held");
        drop(beside);
        drop(held);
        assert_eq!(warn_held_locks(&db, &every_loop(&[LoopKind::Implement], &["a", "b"])).unwrap(), vec![]);
        let _held = lock::try_lock(&b).unwrap().unwrap();
        assert_eq!(
            warn_held_locks(&db, &every_loop(&[LoopKind::Implement, LoopKind::Merge], &["a", "b"])).unwrap(),
            vec![(LoopKind::Implement, "b".to_string())]
        );
    }
}
