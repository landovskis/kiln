//! The merge station's real parts for the implement loop: the `Preparer` the move to review asks (`merge_station::prepare_pr` with
//! its parts), the station run in the sandbox on the issue's worktree, and the project's own checks of a fix as the flow's gate.
//!
//! Without these a PR the merge station finds ready would never be `Ready` in production, and the pass would wait for ever.

use std::path::Path;

use kiln_core::import_check::ImportLimits;
use kiln_core::record::Flow;

use crate::config::Config;
use crate::gates::cmd::GateVerdict;
use crate::git::host::GitHost;
use crate::git::write::Pub;
use crate::implement::pass::{GateReq, GateState, Gates, GreenReq, PrepareReq, Preparer, TestsReq};
use crate::merge::station::{
    BranchPusher, BundleImporter, CheckState, MergeStation, PrHost, PrepEnv, PrepOutcome,
    ProjectChecks, SonarSource, StationResult, prepare_pr,
};
use crate::shared::shell::Shell;
use crate::store::Store;

/// Runs the `merge` station for an issue in the sandbox: its worktree `dir` at `head`, `given` as its `## Given` section.
pub trait MergeRunner {
    fn run(&self, issue: &str, dir: &Path, given: &str, head: &str) -> StationResult;
}

/// The merge station of one issue.
struct IssueStation<'a> {
    runner: &'a dyn MergeRunner,
    issue: &'a str,
    dir: &'a Path,
}

impl MergeStation for IssueStation<'_> {
    fn run(&self, given: &str, head: &str) -> StationResult {
        self.runner.run(self.issue, self.dir, given, head)
    }
}

/// The project's checks of a fix: the flow's gate on the issue's worktree, through the same `Gates` the pass uses, so a verdict
/// for a head is the same one the pass reads next and a heavy slot is counted once.
pub struct GateChecks<'a> {
    pub gates: &'a dyn Gates,
    pub dir: &'a Path,
    pub flow: Flow,
    pub port: u16,
    /// The plan's `## Faults`, for the tests gate.
    pub faults: Option<&'a str>,
    pub now: &'a dyn Fn() -> i64,
    /// Git on the host, to find the red commit by its trailer (the code flow's green gate runs against it).
    pub shell: &'a dyn Shell,
    /// The PR's base branch (`main`): the red commit is the last one of `origin/<base>..HEAD` with the issue's trailer.
    pub base: &'a str,
}

impl ProjectChecks for GateChecks<'_> {
    fn run(&self, issue: &str, head: &str) -> CheckState {
        // Only the docs gate uses the host's database; the gates of the sandbox make their own.
        let database_url = if self.flow == Flow::Docs {
            match self.gates.database_url(issue, self.port) {
                Ok(url) => url,
                Err(e) => {
                    return CheckState::Failed(format!(
                        "the issue's database cannot be had, so the gate was not run: {e}"
                    ));
                }
            }
        } else {
            String::new()
        };
        let req = GateReq {
            issue,
            dir: self.dir,
            head,
            round: 0,
            port: self.port,
            database_url: &database_url,
            now: (self.now)(),
            base: None,
        };
        let state = match self.flow {
            Flow::Code => {
                // The green gate runs in the gate sandbox, against the red commit as the history has it now (by its trailer: a rebase
                // gave it a new sha, which no record names), and with the PR's own base.
                let git = GitHost { shell: self.shell, repo: self.dir.to_path_buf() };
                let red = match git.last_red_commit(issue, &format!("origin/{}", self.base)) {
                    Ok(Some(red)) => red,
                    Ok(None) => {
                        return CheckState::Failed(format!(
                            "the branch's history has no commit with the `Factory-Red: {issue}` trailer, so the green gate was not run: it was rewritten or lost it"
                        ));
                    }
                    Err(e) => return CheckState::Failed(format!("the red commit cannot be found, so the green gate was not run: {e}")),
                };
                self.gates.green(&GreenReq { gate: &req, red_sha: &red })
            }
            Flow::Docs => self.gates.docs(&req),
            // No proof is carried over to a fix: the gate proves it again, against the plan's faults.
            Flow::Tests => match self.faults {
                Some(faults) => self.gates.tests(&TestsReq { gate: &req, faults, proved: None }),
                None => return CheckState::Failed("the plan has no `## Faults` section, so the tests gate cannot be run on the fix".to_string()),
            },
        };
        match state {
            GateState::Running | GateState::Busy => CheckState::Running,
            GateState::Done {
                verdict: GateVerdict::Pass,
                ..
            } => CheckState::Passed,
            GateState::Done {
                verdict: GateVerdict::Fail(out) | GateVerdict::Refused(out),
                ..
            } => CheckState::Failed(out),
            GateState::Done {
                verdict: GateVerdict::NoVerdict,
                report,
            } => CheckState::Failed(format!("the gate gave no verdict:\n{report}")),
            GateState::Unverified(why) => CheckState::Failed(format!(
                "the gate's old process cannot be shown to be Kiln's own: {why}"
            )),
            GateState::Error(why) => CheckState::Failed(format!("the gate could not run: {why}")),
        }
    }
}

/// The real `Preparer`.
pub struct RealPreparer<'a> {
    pub cfg: &'a Config,
    pub shell: &'a dyn Shell,
    pub pr: &'a dyn PrHost,
    pub sonar: Option<&'a dyn SonarSource>,
    pub publisher: &'a Pub<'a>,
    pub runner: &'a dyn MergeRunner,
    pub gates: &'a dyn Gates,
    pub store: &'a Store,
    pub limits: ImportLimits,
    pub scratch: &'a Path,
    pub secrets: &'a [String],
    pub now: &'a dyn Fn() -> i64,
}

impl Preparer for RealPreparer<'_> {
    fn prepare(&self, req: &PrepareReq) -> PrepOutcome {
        // The issue's worktree is the one place the PR is brought up to date and a fix imported.
        let git = GitHost {
            shell: self.shell,
            repo: req.dir.to_path_buf(),
        };
        let pusher = BranchPusher {
            publisher: self.publisher,
            issue_dir: req.dir,
            branch: req.branch,
        };
        let importer = BundleImporter {
            git: &git,
            limits: self.limits.clone(),
            scratch: self.scratch,
        };
        let station = IssueStation {
            runner: self.runner,
            issue: req.issue,
            dir: req.dir,
        };
        let checks = GateChecks {
            gates: self.gates,
            dir: req.dir,
            flow: req.flow,
            port: req.port,
            faults: req.faults.as_deref(),
            now: self.now,
            shell: self.shell,
            base: &self.cfg.github_base,
        };
        let env = PrepEnv {
            git: &git,
            pr: self.pr,
            sonar: self.sonar,
            pusher: &pusher,
            importer: &importer,
            station: &station,
            checks: &checks,
            store: self.store,
            flow: req.flow,
            base: &self.cfg.github_base,
            secrets: self.secrets,
            minutes_waited: req.minutes_waited,
        };
        prepare_pr(&env, req.issue, req.pr)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::process::Command;

    use kiln_core::gates::CheckLine;

    use super::*;
    use crate::implement::pass::GreenReq;
    use crate::merge::batch_cmd::Secret;
    use crate::merge::github::PrState;
    use crate::merge::sonar::{SonarIssue, SonarReport};
    use crate::shared::shell::RealShell;
    use kiln_core::implement_answers::{MergeAnswer, MergeOutcome};

    // ---------------------------------------------------------------------------------------------------- the checks

    /// The (issue, dir, head, port, database URL) a gate was asked for.
    type DocsReq = (String, PathBuf, String, u16, String);

    #[derive(Default)]

    struct FakeGates {
        state: RefCell<Option<GateState>>,
        database: RefCell<Option<Result<String, String>>>,
        docs_reqs: RefCell<Vec<DocsReq>>,
        tests_reqs: RefCell<Vec<(String, Option<String>)>>,
        released: RefCell<Vec<String>>,
        /// The (red sha, head, dir, database URL, base) each green gate was asked for.
        green_reqs: RefCell<Vec<GreenAsked>>,
    }

    type GreenAsked = (String, String, PathBuf, String, Option<String>);

    impl Gates for FakeGates {
        fn database_url(&self, _: &str, _: u16) -> Result<String, String> {
            self.database
                .borrow()
                .clone()
                .unwrap_or_else(|| Ok("postgres://issue".to_string()))
        }
        fn docs(&self, req: &GateReq) -> GateState {
            self.docs_reqs.borrow_mut().push((
                req.issue.into(),
                req.dir.to_path_buf(),
                req.head.into(),
                req.port,
                req.database_url.into(),
            ));
            self.state.borrow().clone().unwrap()
        }
        fn red(&self, _: &GateReq) -> GateState {
            GateState::Error("not asked".into())
        }
        fn green(&self, req: &GreenReq) -> GateState {
            self.green_reqs.borrow_mut().push((
                req.red_sha.into(),
                req.gate.head.into(),
                req.gate.dir.to_path_buf(),
                req.gate.database_url.into(),
                req.gate.base.map(str::to_string),
            ));
            self.state
                .borrow()
                .clone()
                .unwrap_or(GateState::Error("not asked".into()))
        }
        fn tests(&self, req: &TestsReq) -> GateState {
            self.tests_reqs
                .borrow_mut()
                .push((req.faults.to_string(), req.proved.map(str::to_string)));
            self.state.borrow().clone().unwrap()
        }
        fn full_report(&self, _: &GateReq) -> Result<String, String> {
            Err("not asked".into())
        }
        fn release(&self, _: &str, step: &str) {
            self.released.borrow_mut().push(step.to_string());
        }
        fn sweep(&self, _: i64) -> Vec<String> {
            Vec::new()
        }
    }

    fn checks<'a>(
        gates: &'a FakeGates,
        flow: Flow,
        faults: Option<&'a str>,
        now: &'a dyn Fn() -> i64,
    ) -> GateChecks<'a> {
        GateChecks {
            gates,
            dir: Path::new("/w/clm-7"),
            flow,
            port: 20007,
            faults,
            now,
            shell: &SHELL,
            base: "main",
        }
    }

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    static SHELL: RealShell = RealShell {
        interrupted: || false,
    };

    #[test]
    fn the_docs_gate_is_the_projects_check_of_a_docs_fix() {
        let now = || 100;
        let gates = FakeGates::default();
        for (state, expect) in [
            (GateState::Running, CheckState::Running),
            (GateState::Busy, CheckState::Running),
            (
                GateState::Done {
                    verdict: GateVerdict::Pass,
                    report: "PASS\n".into(),
                },
                CheckState::Passed,
            ),
        ] {
            *gates.state.borrow_mut() = Some(state);
            assert_eq!(
                checks(&gates, Flow::Docs, None, &now).run("CLM-7", HEAD),
                expect
            );
        }
        assert_eq!(
            *gates.docs_reqs.borrow().first().unwrap(),
            (
                "CLM-7".to_string(),
                PathBuf::from("/w/clm-7"),
                HEAD.to_string(),
                20007,
                "postgres://issue".to_string()
            ),
            "the issue's worktree, head, port and database"
        );
        assert!(gates.tests_reqs.borrow().is_empty());
    }

    #[test]
    fn a_gate_that_does_not_pass_is_a_failed_check_with_what_it_said() {
        let now = || 100;
        let gates = FakeGates::default();
        let failing = [
            GateState::Done {
                verdict: GateVerdict::Fail("FAIL docs\nbroken link".into()),
                report: "x".into(),
            },
            GateState::Done {
                verdict: GateVerdict::Refused("REFUSED no site".into()),
                report: "x".into(),
            },
            GateState::Done {
                verdict: GateVerdict::NoVerdict,
                report: "crashed".into(),
            },
            GateState::Unverified("pid 4 is not ours".into()),
            GateState::Error("the gate cannot be made ready".into()),
        ];
        let said = [
            "broken link",
            "REFUSED no site",
            "no verdict",
            "pid 4 is not ours",
            "cannot be made ready",
        ];
        for (state, word) in failing.into_iter().zip(said) {
            *gates.state.borrow_mut() = Some(state);
            let CheckState::Failed(text) =
                checks(&gates, Flow::Docs, None, &now).run("CLM-7", HEAD)
            else {
                panic!("{word}")
            };
            assert!(text.contains(word), "{text}");
        }
        *gates.database.borrow_mut() = Some(Err("docker is down".into()));
        let CheckState::Failed(text) = checks(&gates, Flow::Docs, None, &now).run("CLM-7", HEAD)
        else {
            panic!("database")
        };
        assert!(text.contains("docker is down"), "{text}");
    }

    #[test]
    fn a_down_host_database_does_not_stop_the_tests_check() {
        let now = || 100;
        let gates = FakeGates::default();
        *gates.database.borrow_mut() = Some(Err("docker is down".into()));
        *gates.state.borrow_mut() = Some(GateState::Done {
            verdict: GateVerdict::Pass,
            report: "PASS\n".into(),
        });
        assert_eq!(
            checks(&gates, Flow::Tests, Some("## Faults\n"), &now).run("CLM-7", HEAD),
            CheckState::Passed
        );
        assert!(
            matches!(
                checks(&gates, Flow::Docs, None, &now).run("CLM-7", HEAD),
                CheckState::Failed(_)
            ),
            "the docs gate still needs it"
        );
    }

    #[test]
    fn a_down_host_database_does_not_stop_a_code_check_and_the_docs_gate_alone_asks_for_it() {
        let now = || 100;
        let gates = FakeGates::default();
        let (world, _, head) = red_then_rebased();
        *gates.database.borrow_mut() = Some(Err("docker is down".into()));
        *gates.state.borrow_mut() = Some(GateState::Done {
            verdict: GateVerdict::Pass,
            report: "PASS\n".into(),
        });
        assert_eq!(
            code_checks(&gates, &world, &now).run("CLM-7", &head),
            CheckState::Passed,
            "the green gate makes its own database"
        );
        assert!(
            gates.docs_reqs.borrow().is_empty(),
            "the docs gate never judges a code fix"
        );
        assert_eq!(
            gates.green_reqs.borrow()[0].3,
            "",
            "no host database goes to the sandbox gate"
        );
        let CheckState::Failed(text) = checks(&gates, Flow::Docs, None, &now).run("CLM-7", HEAD)
        else {
            panic!("docs")
        };
        assert!(text.contains("docker is down"), "{text}");
    }

    // ------------------------------------------------------------------------------------------------ the code flow's check

    /// A worktree whose branch holds a red commit (`Factory-Red: CLM-7`) and a green one, which main then moved away from and a rebase
    /// replayed: the red commit has a new sha, so no record names it any more. Returns the world, the red sha as the history has it
    /// now, and the head.
    fn red_then_rebased() -> (World, String, String) {
        let world = World::new();
        let dir = &world.work;
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("tests/t.rs"), "t\n").unwrap();
        git(dir, &["add", "."]);
        git(
            dir,
            &["commit", "-q", "-m", "red tests\n\nFactory-Red: CLM-7"],
        );
        let old_red = git(dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("src.rs"), "s\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "green"]);
        git(dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("m.md"), "m\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "main moves"]);
        git(dir, &["push", "-q", "origin", "main"]);
        git(dir, &["checkout", "-q", "clm-7-x"]);
        git(dir, &["rebase", "-q", "origin/main"]);
        let new_red = git(
            dir,
            &[
                "log",
                "-1",
                "--format=%H",
                "--grep",
                "^Factory-Red: CLM-7$",
                "origin/main..HEAD",
            ],
        );
        assert_ne!(new_red, old_red, "the rebase gave the red commit a new sha");
        let head = git(dir, &["rev-parse", "HEAD"]);
        (world, new_red, head)
    }

    fn code_checks<'a>(
        gates: &'a FakeGates,
        world: &'a World,
        now: &'a dyn Fn() -> i64,
    ) -> GateChecks<'a> {
        GateChecks {
            gates,
            dir: &world.work,
            flow: Flow::Code,
            port: 20007,
            faults: None,
            now,
            shell: &SHELL,
            base: "main",
        }
    }

    #[test]
    fn a_code_pr_after_a_rebase_is_regated_with_the_trailer_red_sha() {
        let now = || 100;
        let gates = FakeGates::default();
        let (world, red, head) = red_then_rebased();
        *gates.state.borrow_mut() = Some(GateState::Done {
            verdict: GateVerdict::Pass,
            report: "PASS green\n".into(),
        });
        assert_eq!(
            code_checks(&gates, &world, &now).run("CLM-7", &head),
            CheckState::Passed
        );
        // The green gate, in the worktree, at the new head, against the red commit as the history has it now, and the PR's own base.
        assert_eq!(
            *gates.green_reqs.borrow(),
            vec![(red, head, world.work.clone(), String::new(), None)]
        );
        assert!(gates.docs_reqs.borrow().is_empty() && gates.tests_reqs.borrow().is_empty());
        // A gate still running or short of a slot is a wait, not a verdict.
        for state in [GateState::Running, GateState::Busy] {
            *gates.state.borrow_mut() = Some(state);
            assert_eq!(
                code_checks(&gates, &world, &now).run("CLM-7", &world.head),
                CheckState::Running
            );
        }
    }

    #[test]
    fn a_green_fail_after_a_rebase_does_not_merge() {
        let now = || 100;
        let gates = FakeGates::default();
        let (world, _, head) = red_then_rebased();
        let failing = [
            GateState::Done {
                verdict: GateVerdict::Fail("FAIL green\n  problem: a test failed".into()),
                report: "x".into(),
            },
            GateState::Done {
                verdict: GateVerdict::Refused("REFUSED no site".into()),
                report: "x".into(),
            },
            GateState::Done {
                verdict: GateVerdict::NoVerdict,
                report: "crashed".into(),
            },
            GateState::Unverified("pid 4 is not ours".into()),
            GateState::Error("the sandbox cannot start".into()),
        ];
        let said = [
            "a test failed",
            "REFUSED no site",
            "no verdict",
            "pid 4 is not ours",
            "sandbox cannot start",
        ];
        for (state, word) in failing.into_iter().zip(said) {
            *gates.state.borrow_mut() = Some(state);
            let CheckState::Failed(text) = code_checks(&gates, &world, &now).run("CLM-7", &head)
            else {
                panic!("{word}")
            };
            assert!(text.contains(word), "{text}");
        }
    }

    #[test]
    fn a_code_check_whose_history_lost_the_red_commit_fails_before_the_gate_runs() {
        let now = || 100;
        let gates = FakeGates::default();
        *gates.state.borrow_mut() = Some(GateState::Done {
            verdict: GateVerdict::Pass,
            report: "PASS\n".into(),
        });
        // A branch with no `Factory-Red:` commit, an issue key that is not one, and a base that is not a plain revision.
        let world = World::new();
        let CheckState::Failed(text) = code_checks(&gates, &world, &now).run("CLM-7", &world.head)
        else {
            panic!("no red commit")
        };
        assert!(
            text.contains("Factory-Red") && text.contains("CLM-7"),
            "{text}"
        );
        let CheckState::Failed(_) = code_checks(&gates, &world, &now).run("../x", &world.head)
        else {
            panic!("bad key")
        };
        let mut bad = code_checks(&gates, &world, &now);
        bad.base = "--all";
        let CheckState::Failed(_) = bad.run("CLM-7", &world.head) else {
            panic!("bad base")
        };
        assert!(
            gates.green_reqs.borrow().is_empty(),
            "the gate was never asked"
        );
    }

    #[test]
    fn the_tests_gate_gets_the_plans_faults_and_a_plan_without_any_fails_before_the_gate_runs() {
        let now = || 100;
        let gates = FakeGates::default();
        *gates.state.borrow_mut() = Some(GateState::Done {
            verdict: GateVerdict::Pass,
            report: "PASS\n".into(),
        });
        assert_eq!(
            checks(
                &gates,
                Flow::Tests,
                Some("## Faults\n```json\n{}\n```\n"),
                &now
            )
            .run("CLM-7", HEAD),
            CheckState::Passed
        );
        assert_eq!(
            *gates.tests_reqs.borrow(),
            vec![("## Faults\n```json\n{}\n```\n".to_string(), None)],
            "no proof is carried over to a fix"
        );
        assert!(gates.docs_reqs.borrow().is_empty());
        let CheckState::Failed(text) = checks(&gates, Flow::Tests, None, &now).run("CLM-7", HEAD)
        else {
            panic!("no faults")
        };
        assert!(text.contains("Faults"), "{text}");
        assert_eq!(
            gates.tests_reqs.borrow().len(),
            1,
            "the gate did not run again"
        );
    }

    // ------------------------------------------------------------------------------------------------ the preparer

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// An origin and the issue's worktree on `clm-7-x` one commit beyond `main`.
    struct World {
        _tmp: tempfile::TempDir,
        work: PathBuf,
        head: String,
    }

    impl World {
        fn new() -> World {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let origin = root.join("origin.git");
            git(
                &root,
                &[
                    "init",
                    "-q",
                    "--bare",
                    "-b",
                    "main",
                    origin.to_str().unwrap(),
                ],
            );
            let work = root.join("clm-7");
            git(
                &root,
                &[
                    "clone",
                    "-q",
                    origin.to_str().unwrap(),
                    work.to_str().unwrap(),
                ],
            );
            for (k, v) in [
                ("user.name", "T"),
                ("user.email", "t@example.com"),
                ("commit.gpgsign", "false"),
            ] {
                git(&work, &["config", k, v]);
            }
            std::fs::write(work.join("README.md"), "r\n").unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", "r"]);
            git(&work, &["push", "-q", "origin", "HEAD:main"]);
            git(&work, &["checkout", "-q", "-b", "clm-7-x"]);
            std::fs::write(work.join("a.md"), "a\n").unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", "a"]);
            git(&work, &["push", "-q", "origin", "clm-7-x"]);
            let head = git(&work, &["rev-parse", "HEAD"]);
            World {
                _tmp: tmp,
                work,
                head,
            }
        }
    }

    struct Pr {
        head: String,
        checks: Vec<CheckLine>,
    }

    impl PrHost for Pr {
        fn pr_view(&self, _: u64) -> Result<PrState, String> {
            Ok(PrState {
                state: "OPEN".into(),
                is_draft: false,
                base: "main".into(),
                head: self.head.clone(),
                merge_state: "CLEAN".into(),
            })
        }
        fn check_lines(&self, _: u64) -> Result<(Vec<CheckLine>, String), String> {
            Ok((self.checks.clone(), String::new()))
        }
        fn changed_files(&self, _: u64) -> Result<Vec<String>, String> {
            Ok(vec!["src/a.rs".into()])
        }
        fn failed_log(&self, _: u64) -> Result<String, String> {
            Err("no log".into())
        }
        fn run_attempt(&self, _: u64) -> Result<u32, String> {
            Ok(1)
        }
        fn rerun_failed(&self, _: u64) -> Result<(), String> {
            Ok(())
        }
    }

    struct Sonar(SonarReport);

    impl SonarSource for Sonar {
        fn pr_findings(&self, _: u64, _: &str) -> Result<SonarReport, String> {
            Ok(self.0.clone())
        }
    }

    struct Runner {
        seen: RefCell<Vec<(String, PathBuf, String, String)>>,
        answer: Result<MergeAnswer, String>,
    }

    impl MergeRunner for Runner {
        fn run(&self, issue: &str, dir: &Path, given: &str, head: &str) -> StationResult {
            self.seen.borrow_mut().push((
                issue.into(),
                dir.to_path_buf(),
                given.into(),
                head.into(),
            ));
            StationResult {
                answer: self.answer.clone(),
                bundle: None,
                halt: None,
            }
        }
    }

    fn clean() -> SonarReport {
        SonarReport {
            issues: vec![],
            hotspots_to_review: 0,
            gate_ok: true,
            gate_conditions: vec![],
        }
    }

    fn pass_line(name: &str) -> CheckLine {
        CheckLine {
            bucket: "pass".into(),
            name: name.into(),
            link: "https://github.com/o/r/actions/runs/5/job/1".into(),
        }
    }

    fn token() -> Result<Secret, String> {
        Ok(Secret::for_test("t"))
    }

    /// Prepares PR 7 of the world's worktree with the given Sonar report and station answer.
    fn prepare(
        world: &World,
        report: SonarReport,
        answer: Result<MergeAnswer, String>,
    ) -> (PrepOutcome, Vec<(String, PathBuf, String, String)>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let shell = RealShell {
            interrupted: || false,
        };
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.github_base = "main".into();
        cfg.repo = "o/r".into();
        let publisher = Pub {
            git: GitHost {
                shell: &shell,
                repo: world.work.clone(),
            },
            shell: &shell,
            token: &token,
            repo: "o/r",
            base: "main",
            evidence_branch: "factory-evidence",
        };
        let pr = Pr {
            head: world.head.clone(),
            checks: vec![pass_line("CI"), pass_line("SonarCloud analysis")],
        };
        let sonar = Sonar(report);
        let runner = Runner {
            seen: RefCell::default(),
            answer,
        };
        let gates = FakeGates::default();
        let now = || 1_800_000_000;
        let preparer = RealPreparer {
            cfg: &cfg,
            shell: &shell,
            pr: &pr,
            sonar: Some(&sonar),
            publisher: &publisher,
            runner: &runner,
            gates: &gates,
            store: &store,
            limits: ImportLimits {
                max_bytes: 1 << 20,
                max_files: 500,
            },
            scratch: dir.path(),
            secrets: &[],
            now: &now,
        };
        let req = PrepareReq {
            issue: "CLM-7",
            flow: Flow::Docs,
            pr: 7,
            dir: &world.work,
            branch: "clm-7-x",
            minutes_waited: 0,
            port: 20007,
            faults: None,
        };
        let outcome = preparer.prepare(&req);
        let seen = runner.seen.borrow().clone();
        (outcome, seen)
    }

    #[test]
    fn a_pr_that_is_up_to_date_green_and_clean_is_ready_not_waiting() {
        let world = World::new();
        let (outcome, seen) = prepare(&world, clean(), Err("not asked".into()));
        assert_eq!(outcome, PrepOutcome::Ready);
        assert!(
            seen.is_empty(),
            "no station is run for a PR that needs no fix"
        );
    }

    #[test]
    fn a_finding_runs_the_merge_station_in_the_issues_worktree_at_the_prs_head() {
        let world = World::new();
        let finding = SonarReport {
            issues: vec![SonarIssue {
                rule: "r:S1".into(),
                severity: "MAJOR".into(),
                file: "a.md".into(),
                line: Some(1),
                message: "fix it".into(),
            }],
            ..clean()
        };
        let (outcome, seen) = prepare(&world, finding, Err("the station cannot start".into()));
        assert!(
            matches!(&outcome, PrepOutcome::HandedBack(why) if why.contains("the station cannot start")),
            "{outcome:?}"
        );
        assert_eq!(seen.len(), 1);
        let (issue, dir, given, head) = &seen[0];
        assert_eq!(
            (issue.as_str(), dir, head),
            ("CLM-7", &world.work, &world.head)
        );
        assert!(
            given.contains("Mode: kiln")
                && given.contains("PR: #7")
                && given.contains("Base: main")
                && given.contains("fix it"),
            "{given}"
        );
        let _ = MergeOutcome::Stop;
    }
}
