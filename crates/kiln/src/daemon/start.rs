//! Starting the daemon: its lock, and which loops it runs.

use std::path::{Path, PathBuf};

use kiln_core::wake::LoopKind;

use crate::config::{self, Config};
use crate::shared::lock::{self, PassLock};

/// The loops the daemon runs, and the ones it leaves alone with the reason.
#[derive(Debug, PartialEq, Eq)]
pub struct Eligibility {
    pub run: Vec<LoopKind>,
    pub skipped: Vec<(LoopKind, String)>,
}

/// Which loops the daemon runs. A dry run runs all four. A live daemon runs a loop only when `kiln <loop> once` would
/// not refuse it: each loop's own refusal function decides, so the two cannot drift apart, and its first message line
/// is the reason a loop is skipped. An owners file that cannot be read is an error (fail closed), never "no loops".
pub fn eligible_loops(root: &Path, cfg: &Config, dry_run: bool) -> Result<Eligibility, String> {
    let kinds = [
        LoopKind::Deploy,
        LoopKind::Merge,
        LoopKind::Implement,
        LoopKind::Intake,
    ];
    if dry_run {
        return Ok(Eligibility {
            run: kinds.to_vec(),
            skipped: Vec::new(),
        });
    }
    for kind in kinds {
        config::owner(root, kind.name())?;
    }
    let mut out = Eligibility {
        run: Vec::new(),
        skipped: Vec::new(),
    };
    for kind in kinds {
        match refusal(kind, root, cfg) {
            Ok(()) => out.run.push(kind),
            Err(message) => out
                .skipped
                .push((kind, message.lines().next().unwrap_or_default().to_string())),
        }
    }
    Ok(out)
}

/// `eligible_loops` over every repository's root: a loop runs when it is eligible for at least one repository, and is
/// skipped (with the first repository's reason) only when it is ineligible everywhere. An owners file that cannot be
/// read for any root is an error, as for one.
pub fn eligible_loops_all(
    roots: &[(PathBuf, Config)],
    dry_run: bool,
) -> Result<Eligibility, String> {
    let all = roots
        .iter()
        .map(|(root, cfg)| eligible_loops(root, cfg, dry_run))
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Eligibility {
        run: Vec::new(),
        skipped: Vec::new(),
    };
    for kind in [
        LoopKind::Deploy,
        LoopKind::Merge,
        LoopKind::Implement,
        LoopKind::Intake,
    ] {
        if all.iter().any(|e| e.run.contains(&kind)) {
            out.run.push(kind);
        } else if let Some((_, reason)) = all
            .first()
            .and_then(|e| e.skipped.iter().find(|(k, _)| *k == kind))
        {
            out.skipped.push((kind, reason.clone()));
        }
    }
    Ok(out)
}

/// Why `kiln <loop> once` would refuse to run live, by the loop's own check.
fn refusal(kind: LoopKind, root: &Path, cfg: &Config) -> Result<(), String> {
    match kind {
        // `--apply` is the live deploy pass: it needs the owner to be Kiln and nothing else.
        LoopKind::Deploy => crate::deploy_dry_run(root, true).map(|_| ()),
        LoopKind::Merge => crate::loops::merge_refusal(cfg, root, false),
        LoopKind::Intake => crate::intake_refusal(root, cfg, false),
        LoopKind::Implement => crate::implement::cmd::implement_refusal(root, cfg, false),
    }
}

/// The lock file of a loop's pass, beside the database.
pub fn loop_lock_path(kind: LoopKind, db_path: &Path) -> PathBuf {
    match kind {
        LoopKind::Deploy => lock::deploy_lock_path(db_path),
        LoopKind::Merge => crate::loops::merge_lock_path(db_path),
        LoopKind::Intake => crate::lock_path(db_path),
        LoopKind::Implement => lock::implement_lock_path(db_path),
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
    use crate::shared::testutil;
    use std::fs;

    const ALL: [LoopKind; 4] = [
        LoopKind::Deploy,
        LoopKind::Merge,
        LoopKind::Implement,
        LoopKind::Intake,
    ];

    fn root_with_owners(body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
        fs::write(dir.path().join(".claude/factory/owners.json"), body).unwrap();
        dir
    }

    fn all_kiln() -> tempfile::TempDir {
        root_with_owners(r#"{"deploy":"kiln","merge":"kiln","intake":"kiln","implement":"kiln"}"#)
    }

    /// A configuration whose sections are all valid and every one of them enabled except as `on` says.
    struct Sections {
        intake: bool,
        merge: bool,
        implement: bool,
        sonar: bool,
        sandbox: bool,
        runner: bool,
    }

    const ALL_ON: Sections = Sections {
        intake: true,
        merge: true,
        implement: true,
        sonar: true,
        sandbox: true,
        runner: true,
    };

    fn cfg_with(s: &Sections) -> Config {
        let mut cfg = testutil::config(vec![]);
        cfg.intake = Ok(config::IntakeConfig {
            enabled: s.intake,
            tools_dir: "t".into(),
        });
        cfg.merge = Ok(config::MergeConfig {
            enabled: s.merge,
            integration_dir: "i".into(),
            test_timeout_minutes: 180,
        });
        cfg.implement = Ok(config::ImplementConfig {
            enabled: s.implement,
            scratch_dir: "s".into(),
            logs_dir: "l".into(),
            tools_dir: "t".into(),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            max_import_bytes: 1 << 20,
            sonar: s.sonar.then(|| config::SonarConfig {
                base_url: "https://sonarcloud.io".into(),
                project_key: "k".into(),
                token_file: None,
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
                template: None,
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
            });
        }
        cfg
    }

    fn owners(deploy: &str, merge: &str, implement: &str, intake: &str) -> tempfile::TempDir {
        root_with_owners(&format!(
            r#"{{"deploy":"{deploy}","merge":"{merge}","implement":"{implement}","intake":"{intake}"}}"#
        ))
    }

    fn run_of(root: &Path, cfg: &Config) -> Vec<LoopKind> {
        eligible_loops(root, cfg, false).unwrap().run
    }

    #[test]
    fn a_skill_owned_loop_is_not_eligible() {
        let root = owners("kiln", "skill", "kiln", "kiln");
        let got = eligible_loops(root.path(), &cfg_with(&ALL_ON), false).unwrap();
        // Implement also needs the merge loop to be Kiln's, so it goes with it.
        assert_eq!(got.run, vec![LoopKind::Deploy, LoopKind::Intake]);
        assert_eq!(
            got.skipped.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            vec![LoopKind::Merge, LoopKind::Implement]
        );
        assert!(
            got.skipped[0].1.contains("merge loop to \"skill\""),
            "{:?}",
            got.skipped
        );
        assert!(!got.skipped[0].1.contains('\n'));
    }

    #[test]
    fn dry_run_makes_every_loop_eligible() {
        let root = root_with_owners(
            r#"{"deploy":"skill","merge":"skill","intake":"skill","implement":"skill"}"#,
        );
        let got = eligible_loops(root.path(), &testutil::config(vec![]), true).unwrap();
        assert_eq!(got.run, ALL.to_vec());
        assert!(got.skipped.is_empty());
    }

    #[test]
    fn a_disabled_implement_section_is_not_eligible() {
        let got = eligible_loops(
            all_kiln().path(),
            &cfg_with(&Sections {
                implement: false,
                ..ALL_ON
            }),
            false,
        )
        .unwrap();
        assert_eq!(
            got.run,
            vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake]
        );
        assert_eq!(got.skipped.len(), 1);
        assert!(
            got.skipped[0].1.contains("[implement] enabled"),
            "{:?}",
            got.skipped
        );
    }

    #[test]
    fn intake_with_enabled_false_is_skipped() {
        let run = run_of(
            all_kiln().path(),
            &cfg_with(&Sections {
                intake: false,
                ..ALL_ON
            }),
        );
        assert_eq!(
            run,
            vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Implement]
        );
    }

    #[test]
    fn merge_with_enabled_false_is_skipped() {
        let run = run_of(
            all_kiln().path(),
            &cfg_with(&Sections {
                merge: false,
                ..ALL_ON
            }),
        );
        assert_eq!(
            run,
            vec![LoopKind::Deploy, LoopKind::Implement, LoopKind::Intake]
        );
    }

    #[test]
    fn implement_is_skipped_when_the_merge_owner_is_skill() {
        let root = owners("kiln", "skill", "kiln", "kiln");
        assert!(!run_of(root.path(), &cfg_with(&ALL_ON)).contains(&LoopKind::Implement));
    }

    #[test]
    fn implement_is_skipped_without_sonar_or_gate_sandbox_or_runner() {
        for s in [
            Sections {
                sonar: false,
                ..ALL_ON
            },
            Sections {
                sandbox: false,
                ..ALL_ON
            },
            Sections {
                runner: false,
                ..ALL_ON
            },
        ] {
            let got = eligible_loops(all_kiln().path(), &cfg_with(&s), false).unwrap();
            assert_eq!(
                got.run,
                vec![LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake]
            );
            assert_eq!(got.skipped[0].0, LoopKind::Implement);
        }
    }

    #[test]
    fn eligibility_equals_the_refusals() {
        let owner_sets = [
            ("kiln", "kiln", "kiln", "kiln"),
            ("skill", "kiln", "skill", "kiln"),
            ("kiln", "skill", "kiln", "skill"),
        ];
        let section_sets = [
            ALL_ON,
            Sections {
                intake: false,
                ..ALL_ON
            },
            Sections {
                merge: false,
                ..ALL_ON
            },
            Sections {
                sonar: false,
                ..ALL_ON
            },
            Sections {
                runner: false,
                ..ALL_ON
            },
        ];
        for (d, m, i, n) in owner_sets {
            let root = owners(d, m, i, n);
            for s in &section_sets {
                let cfg = cfg_with(s);
                let run = run_of(root.path(), &cfg);
                for (kind, refused) in [
                    (
                        LoopKind::Deploy,
                        crate::deploy_dry_run(root.path(), true).map(|_| ()),
                    ),
                    (
                        LoopKind::Merge,
                        crate::loops::merge_refusal(&cfg, root.path(), false),
                    ),
                    (
                        LoopKind::Implement,
                        crate::implement::cmd::implement_refusal(root.path(), &cfg, false),
                    ),
                    (
                        LoopKind::Intake,
                        crate::intake_refusal(root.path(), &cfg, false),
                    ),
                ] {
                    assert_eq!(
                        run.contains(&kind),
                        refused.is_ok(),
                        "{kind:?} with owners {d}/{m}/{i}/{n}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_invalid_section_is_skipped_with_its_problem() {
        let mut cfg = cfg_with(&ALL_ON);
        cfg.merge = Err(vec!["bad key".to_string()]);
        let got = eligible_loops(all_kiln().path(), &cfg, false).unwrap();
        assert_eq!(got.skipped[0].0, LoopKind::Merge);
        assert!(
            got.skipped[0]
                .1
                .contains("[merge] section has problems: bad key"),
            "{:?}",
            got.skipped
        );
    }

    #[test]
    fn an_invalid_owners_file_is_an_error_not_an_empty_list() {
        let root = root_with_owners("not json");
        assert!(
            eligible_loops(root.path(), &cfg_with(&ALL_ON), false)
                .unwrap_err()
                .contains("not valid JSON")
        );
        let missing = tempfile::tempdir().unwrap();
        assert!(eligible_loops(missing.path(), &cfg_with(&ALL_ON), false).is_err());
    }

    #[test]
    fn a_loop_runs_when_any_repository_is_eligible_and_is_skipped_with_the_first_reason_only_when_none_is()
     {
        let (a, b) = (
            owners("kiln", "skill", "skill", "skill"),
            owners("skill", "kiln", "skill", "skill"),
        );
        let cfg = cfg_with(&ALL_ON);
        let roots = [
            (a.path().to_path_buf(), cfg.clone()),
            (b.path().to_path_buf(), cfg.clone()),
        ];
        let got = eligible_loops_all(&roots, false).unwrap();
        assert!(
            got.run.contains(&LoopKind::Deploy) && got.run.contains(&LoopKind::Merge),
            "{got:?}"
        );
        let only_a = eligible_loops(a.path(), &cfg, false).unwrap();
        let reason = only_a
            .skipped
            .iter()
            .find(|(k, _)| *k == LoopKind::Intake)
            .unwrap()
            .1
            .clone();
        assert_eq!(
            got.skipped
                .iter()
                .find(|(k, _)| *k == LoopKind::Intake)
                .map(|(_, r)| r.clone()),
            Some(reason)
        );
        assert!(
            !got.skipped
                .iter()
                .any(|(k, _)| *k == LoopKind::Deploy || *k == LoopKind::Merge)
        );
        assert_eq!(got.run.len() + got.skipped.len(), 4);
    }

    #[test]
    fn one_unreadable_owners_file_among_several_is_an_error() {
        let good = all_kiln();
        let bad = root_with_owners("not json");
        let cfg = cfg_with(&ALL_ON);
        let roots = [
            (good.path().to_path_buf(), cfg.clone()),
            (bad.path().to_path_buf(), cfg),
        ];
        assert!(
            eligible_loops_all(&roots, false)
                .unwrap_err()
                .contains("not valid JSON")
        );
    }

    #[test]
    fn a_single_root_gives_what_eligible_loops_gives() {
        let root = owners("kiln", "skill", "kiln", "kiln");
        let cfg = cfg_with(&ALL_ON);
        let one = eligible_loops_all(&[(root.path().to_path_buf(), cfg.clone())], false).unwrap();
        assert_eq!(one, eligible_loops(root.path(), &cfg, false).unwrap());
    }

    #[test]
    fn a_second_daemon_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        let first = take_daemon_lock(&db).unwrap();
        assert!(first.is_some());
        assert!(take_daemon_lock(&db).unwrap().is_none());
        drop(first);
        assert!(lock::is_free_soon(&lock::daemon_lock_path(&db)));
    }

    #[test]
    fn held_loop_lock_is_reported_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kiln.db");
        let held = lock::try_lock(&loop_lock_path(LoopKind::Merge, &db))
            .unwrap()
            .unwrap();
        assert_eq!(warn_held_locks(&db, &ALL).unwrap(), vec![LoopKind::Merge]);
        drop(held);
        assert!(lock::is_free_soon(&loop_lock_path(LoopKind::Merge, &db)));
        assert!(warn_held_locks(&db, &ALL).unwrap().is_empty());
    }

    #[test]
    fn daemon_lock_path_is_beside_the_database() {
        assert_eq!(
            lock::daemon_lock_path(Path::new("/var/x/kiln.db")),
            PathBuf::from("/var/x/daemon.lock")
        );
        assert_eq!(
            loop_lock_path(LoopKind::Intake, Path::new("/v/db")),
            PathBuf::from("/v/intake.lock")
        );
        assert_eq!(
            loop_lock_path(LoopKind::Merge, Path::new("/v/db")),
            PathBuf::from("/v/merge.lock")
        );
        assert_eq!(
            loop_lock_path(LoopKind::Implement, Path::new("/v/db")),
            PathBuf::from("/v/implement.lock")
        );
        assert_eq!(
            loop_lock_path(LoopKind::Deploy, Path::new("/v/db")),
            PathBuf::from("/v/deploy.lock")
        );
    }
}
