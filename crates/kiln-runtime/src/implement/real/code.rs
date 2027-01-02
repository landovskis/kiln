//! The code flow's stations on the host (`ClaudeImplementStations`), kept apart from `real.rs`, of which this is a
//! child module.
//!
//! The red test-writer runs the branch's code (it compiles it and sees its tests fail), so its sandbox is provisioned like the
//! gate's, with the gate's role: registries and fetch first, then the model's provider alone (the implementer, whose sandbox is made the same way, keeps the crates.io download
//! hosts too). What provisioning needs of the
//! host is the gate sandbox's settings (`[implement.gate_sandbox]`), the main checkout (mounted read-only) and the issue's port.

use kiln_core::station::Reply;
use std::path::Path;

use crate::implement::code_answers::{self, ImplementAnswer, RedAnswer};
use kiln_core::facts::IssueKey;
use kiln_core::provider::Station;
use kiln_core::record::Flow;

use super::{Brief, ClaudeImplementStations, RedCtx, Written, agent_name, brief_block, brief_block_for, ran};
use crate::config::GateSandboxConfig;
use crate::gates::verification::VerificationService;
use crate::sandbox::runner::{StationJob, StationMode};
use crate::sandbox::runner_provision::{Provisioning, Role};

/// How the code flow's writing stations (the red test-writer and the implementer) are provisioned: with the gate's role,
/// since they compile and run the branch's code. Their jobs and their blocks both read it, so the worktree a block names
/// is where the job's clone is.
const WRITERS_PROVISION: Option<Role> = Some(Role::Gate);

/// What `Mode::Red` of the import takes (`crate::implement::import_check`), in the words of the one who has to meet it: one
/// file outside these and the whole red commit is refused.
const RED_IMPORT_RULES: &str = "\
What may leave this sandbox. One change outside these rules and your whole commit is refused:
- In product `.rs` files, only stubs: type definitions, signatures with a `todo!()` or placeholder body (`Vec::new()`, `None`, `false`, `0`), \
`#[async_trait]` on a new trait or `impl`, `#[error(\"..\")]` on a new error (with no `#[from]` or `#[source]` under it: the implementer adds those), and constants (a plain value, or decimal integers joined by `+`, `-` or `*`) whose whole \
declaration fits on one line after formatting. So are lists of enum variants (`const ALL: [Kind; 2] = [Kind::Oak, Kind::Ash];`), over \
as many lines as formatting gives them. No `match`, no logic, no finished test double: stub a fake that lives in \
`src/`, or write it under `tests/`, in a `tests.rs` or under `#[cfg(test)]`.
- No existing line of product code changes: no new parameter on a function there is, no changed signature or call site. Test new behaviour \
through new items, and leave the wiring to the implementer; name it in your notes.
- No file under `scripts/`, `.github/` or `.claude/`, but `scripts/ci/spec-map.json`, and additions to `scripts/ci/features.json`.
- Besides stubs, you may add to the tables of `dependency_guard.rs` and `i18n_guard.rs`, and add messages to `.ftl` files.
- A dependency on a crate of this repository that is not there yet: a `\"//crates/...\",` line in a dependency list (`deps`, or a list \
it is built from) of a `BUILD.bazel` that is already there, and its entry in `DEPENDS` of `bazel/slices.bzl`, one to a line, such as:
```starlark
BUILD: \"//crates/cityloom_city:lib\",
DEPENDS: \"city\": \"Why the slice needs it.\",
```
The list has one entry per line: a list written on one line cannot be changed, and neither `replaced = {..}` nor `data` can be added: \
such a change needs a person. No new crate either, and no change to a third-party crate (`third_party/crates.MODULE.bazel` and its locks): each needs a person. \
No other change to a `BUILD.bazel`, a `.bzl` file, `MODULE.bazel` or a lock file: the implementer writes the dependency lines a plan \
allows, so name them in your notes.
";

/// What the red test-writer is given: the brief, the issue's port, and the red gate's problems on a later round.
fn red_block(brief: &Brief, base: &str, problems: Option<&str>) -> String {
    let mut block = brief_block_for(brief, base, WRITERS_PROVISION);
    block.push_str(&format!("\nE2E_PORT: {}\n\n{RED_IMPORT_RULES}", brief.port));
    if let Some(problems) = problems {
        block.push_str(&format!("\nThe red gate's problems with your previous attempt; fix them and report again:\n{problems}\n"));
    }
    block
}

/// What the implementer is given: the brief, the issue's port, the red commit and the red gate's report on it, and on a later
/// round the green gate's problems or the round's findings.
fn implement_block(brief: &Brief, base: &str, red: &RedCtx, problems: Option<&str>) -> String {
    let mut block = brief_block_for(brief, base, WRITERS_PROVISION);
    block.push_str(&format!("\nE2E_PORT: {}\nRed commit: {}\n\nThe red gate's report:\n{}\n", brief.port, red.sha, red.report));
    if let Some(problems) = problems {
        block.push_str(&format!("\nReturned with these problems; fix exactly those and report again:\n{problems}\n"));
    }
    block
}

/// What the reviewer is given: the other flows' block, or for the code flow: the review's brief, and what a review of code (`factory-review`) is asked for beyond the
/// reviewer's agent file. The gate report holds the red gate's report and the green gate's, and nothing the test-writer or the
/// implementer said of their work.
pub(super) fn reviewer_block(brief: &Brief, base: &str, k: u32, report: &str) -> String {
    if brief.flow != Flow::Code {
        return super::reviewer_block(brief, base, k, report);
    }
    let mut block = brief_block(brief, base);
    block.push_str(&format!("\nReview round: {k}\n\nGate reports:\n{report}\n\n{CODE_REVIEW}"));
    block
}

/// The questions of a review of the code flow.
const CODE_REVIEW: &str = "\
This is a review of the code flow: the red commit (the commit with the `Factory-Red:` trailer) holds the tests and stubs, the later commits the implementation.
Besides the usual checks:
- Slice dependencies: hold every new `ALLOWED` or `EXCEPTIONS` entry of `dependency_guard.rs` and every new cross-slice use against the plan's `## Slice dependencies`. Is it named there? Does the code use it for the reason it gives, as narrowly as that (the file rather than the slice, the item rather than the module)? Could the change do without it?
- The red commit's tests against the plan: does each behaviour of the plan's `## Change` have a test that fails without it and checks what the plan says? The implementer may not change tests, so a weak test is a `testNotes` line for a person, not a finding.
- A finding about what the red commit holds (it removes, replaces or bypasses behaviour of `main`'s, or leaves out a `mod` line or a target) begins its `defect` with `Red commit <sha>:`. No implementer can mend it: a person decides. Use that beginning for no other finding.
- Stored data: give `changesStoredData` as `true` or `false`, and `true` when unsure.
";

/// The job of the implementer: a writing station on the issue's worktree, in the default mode, provisioned with the gate's role
/// (it compiles and runs the branch's code), whose commits after the head come back as a bundle.
#[allow(clippy::too_many_arguments)]
fn implement_job<'a>(
    key: &'a IssueKey,
    block: &'a str,
    agent_file: &'a str,
    brief: &'a Brief,
    gate: &'a GateSandboxConfig,
    main: &'a Path,
    factory: &'a Path,
    warm: &'a dyn VerificationService,
    api_key_file: &'a Path,
    max_bundle_bytes: u64,
    secrets: &'a [String],
) -> StationJob<'a> {
    StationJob {
        station: Station::Implement,
        issue: key,
        issue_block: block,
        agent_file_text: agent_file,
        schema: Some(code_answers::IMPLEMENT_SCHEMA),
        mode: StationMode::Default,
        provision: WRITERS_PROVISION,
        provisioning: Some(Provisioning { gate, main, factory, warm, api_key_file, port: brief.port, out_dir: None }),
        secrets,
        workspace: Some(brief.dir),
        export_from: Some(brief.head.to_string()),
        max_bundle_bytes,
        files: &[],
    }
}

/// The job of the red test-writer: a writing station, in `Red` mode, provisioned with the gate's role, whose commits after the
/// head come back as a bundle.
#[allow(clippy::too_many_arguments)]
fn red_job<'a>(
    key: &'a IssueKey,
    block: &'a str,
    agent_file: &'a str,
    brief: &'a Brief,
    gate: &'a GateSandboxConfig,
    main: &'a Path,
    factory: &'a Path,
    warm: &'a dyn VerificationService,
    api_key_file: &'a Path,
    max_bundle_bytes: u64,
    secrets: &'a [String],
) -> StationJob<'a> {
    StationJob {
        station: Station::TestWriter,
        issue: key,
        issue_block: block,
        agent_file_text: agent_file,
        schema: Some(code_answers::RED_TEST_WRITER_SCHEMA),
        mode: StationMode::Red,
        provision: WRITERS_PROVISION,
        provisioning: Some(Provisioning { gate, main, factory, warm, api_key_file, port: brief.port, out_dir: None }),
        secrets,
        workspace: Some(brief.dir),
        export_from: Some(brief.head.to_string()),
        max_bundle_bytes,
        files: &[],
    }
}

impl ClaudeImplementStations<'_> {
    /// The code flow's red test-writer (`ImplementStations::red_test_writer`).
    pub(super) fn red(&self, brief: &Brief, problems: Option<&str>) -> Reply<Written<RedAnswer>> {
        let agent_file = match self.agent_file(agent_name(Station::TestWriter)) {
            Ok(text) => text,
            Err(why) => return Reply::Failed(why),
        };
        let implement = match self.cfg.implement() {
            Ok(implement) => implement,
            Err(problems) => {
                return Reply::Failed(format!("[implement] does not load: {}", problems.join("; ")));
            }
        };
        let Some(gate) = implement.gate_sandbox.as_ref() else {
            return Reply::Failed("[implement.gate_sandbox] is required: the red test-writer runs the branch's code in a gate sandbox".to_string());
        };
        let sandbox = match crate::sandbox::sandbox_config(self.cfg) {
            Ok(sandbox) => sandbox,
            Err(why) => return Reply::Failed(why),
        };
        let block = red_block(brief, &self.base_ref(), problems);
        let key = IssueKey { repo: self.cfg.repo.clone(), identifier: brief.issue.identifier.clone() };
        let job = red_job(
            &key,
            &block,
            &agent_file,
            brief,
            gate,
            self.root,
            &self.cfg.factory_dir,
            self.warm,
            &sandbox.api_key_file,
            implement.max_import_bytes,
            self.secrets,
        );
        ran(self.exec(&job), code_answers::parse_red)
    }

    /// The code flow's implementer (`ImplementStations::implement`).
    pub(super) fn green(&self, brief: &Brief, red: &RedCtx, problems: Option<&str>) -> Reply<Written<ImplementAnswer>> {
        let agent_file = match self.agent_file(agent_name(Station::Implement)) {
            Ok(text) => text,
            Err(why) => return Reply::Failed(why),
        };
        let implement = match self.cfg.implement() {
            Ok(implement) => implement,
            Err(problems) => {
                return Reply::Failed(format!("[implement] does not load: {}", problems.join("; ")));
            }
        };
        let Some(gate) = implement.gate_sandbox.as_ref() else {
            return Reply::Failed("[implement.gate_sandbox] is required: the implementer runs the branch's code in a gate sandbox".to_string());
        };
        let sandbox = match crate::sandbox::sandbox_config(self.cfg) {
            Ok(sandbox) => sandbox,
            Err(why) => return Reply::Failed(why),
        };
        let block = implement_block(brief, &self.base_ref(), red, problems);
        let key = IssueKey { repo: self.cfg.repo.clone(), identifier: brief.issue.identifier.clone() };
        let job = implement_job(
            &key,
            &block,
            &agent_file,
            brief,
            gate,
            self.root,
            &self.cfg.factory_dir,
            self.warm,
            &sandbox.api_key_file,
            implement.max_import_bytes,
            self.secrets,
        );
        ran(self.exec(&job), code_answers::parse_implement)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kiln_core::record::{Comment, Flow};

    use super::*;
    use crate::config::{ImplementConfig, SonarConfig};
    use crate::gates::sandbox::CLONE;
    use crate::implement::pass::ImplementStations;
    use crate::sandbox::runner_testkit::{Call, Fake, OneImage, cfg, done, new_store, sandbox_settings, stream};
    use crate::sandbox::{ExecUser, Network, SandboxError};
    use crate::shared::source::IssueText;
    use crate::shared::testutil::{config, project};

    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const RED: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn gate_settings(dir: &Path) -> GateSandboxConfig {
        std::fs::write(dir.join("provision.sh"), b"#!/bin/bash\n").unwrap();
        GateSandboxConfig {
            cpus: 4,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 30,
            app_timeout_min: 30,
            provision_script: dir.join("provision.sh"),
            tiles_dir: "/srv/tiles".into(),
            registries: vec!["index.crates.io".into()],
        }
    }

    fn issue() -> IssueText {
        IssueText {
            identifier: "CLM-12".into(),
            title: "Draw a street".into(),
            state: String::new(),
            description: "Make it".into(),
            labels: vec![],
            comments: vec![Comment { id: "c1".into(), author: "a".into(), created_at: 1, body: "**Factory \u{b7} plan**\nthe plan".into() }],
        }
    }

    #[test]
    fn the_red_test_writer_job_is_provisioned_in_red_mode_with_the_gate_role() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_settings(dir.path());
        let key = IssueKey { repo: "o/r".into(), identifier: "CLM-12".into() };
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let block = red_block(&brief, "origin/main", None);
        let secrets = vec!["s3cret".to_string()];
        let job = red_job(
            &key,
            &block,
            "AGENT",
            &brief,
            &gate,
            Path::new("/srv/main"),
            Path::new("/srv/factory"),
            &OneImage,
            Path::new("/srv/api-key"),
            4096,
            &secrets,
        );
        assert_eq!((job.station, job.mode, job.provision), (Station::TestWriter, StationMode::Red, Some(Role::Gate)));
        let provisioning = job.provisioning.expect("the settings provisioning needs");
        assert_eq!((provisioning.main, provisioning.api_key_file, provisioning.port), (Path::new("/srv/main"), Path::new("/srv/api-key"), 20012));
        assert_eq!(provisioning.gate.registries, ["index.crates.io"]);
        assert_eq!(job.schema, Some(code_answers::RED_TEST_WRITER_SCHEMA));
        assert_eq!(job.workspace, Some(work.as_path()), "the issue's worktree is cloned into the sandbox, never the source repo");
        assert_eq!((job.export_from.as_deref(), job.max_bundle_bytes), (Some(BASE), 4096));
        assert_eq!(job.secrets, &secrets[..]);
        assert!(job.files.is_empty());
        // The block is the brief of every station (no factory record) with the port, and no problems on the first round.
        assert!(block.contains("Flow: code") && block.contains("## Change") && block.contains("E2E_PORT: 20012"), "{block}");
        assert!(!block.contains("the plan\n") && !block.contains("previous attempt"), "{block}");
        // It is told what the import will take, or it finds out only when its whole work is refused.
        for rule in [
            "only stubs",
            "one line",
            "under `tests/`",
            "No new crate",
            "BUILD.bazel",
            "`DEPENDS`",
            "MODULE.bazel",
            "#[async_trait]",
            "#[error(",
            "No existing line of product code",
            "`scripts/`",
        ] {
            assert!(block.contains(rule), "{rule}: {block}");
        }
        // ...and what it may add to that is not a stub, which its own instructions require of it.
        for allowed in ["scripts/ci/spec-map.json", "`.ftl`", "dependency_guard.rs"] {
            assert!(block.contains(allowed), "{allowed}: {block}");
        }
        let again = red_block(&brief, "origin/main", Some("FAIL red gate: a_test passes"));
        assert!(again.contains("previous attempt") && again.contains("FAIL red gate: a_test passes"), "{again}");
    }

    #[test]
    fn the_provisioned_stations_are_told_the_clone_they_work_in_not_the_host_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_settings(dir.path());
        let key = IssueKey { repo: "o/r".into(), identifier: "CLM-12".into() };
        let text = issue();
        let work = PathBuf::from("/host/worktrees/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let red = RedCtx { sha: RED, report: "FAIL red gate: a_test" };
        let (red_text, implement_text) = (red_block(&brief, "origin/main", None), implement_block(&brief, "origin/main", &red, None));
        let main = Path::new("/srv/main");
        // Each block is paired with its own job: the job's sandbox is provisioned, so its clone is at CLONE.
        let jobs = [
            (
                red_job(&key, &red_text, "AGENT", &brief, &gate, main, Path::new("/srv/factory"), &OneImage, Path::new("/srv/api-key"), 4096, &[]).provision,
                &red_text,
            ),
            (
                implement_job(&key, &implement_text, "AGENT", &brief, &gate, main, Path::new("/srv/factory"), &OneImage, Path::new("/srv/api-key"), 4096, &[])
                    .provision,
                &implement_text,
            ),
        ];
        for (provision, block) in jobs {
            assert!(provision.is_some(), "{block}");
            assert!(block.contains(&format!("\nWorktree: {CLONE}\n")), "{block}");
            assert!(!block.contains("/host/worktrees"), "the host path is not inside the sandbox: {block}");
        }
        // An unprovisioned station's clone is made at the issue's own path, so that is the path it is told.
        let plain = brief_block_for(&brief, "origin/main", None);
        assert!(plain.contains("\nWorktree: /host/worktrees/clm-12\n"), "{plain}");
    }

    /// The config and the main checkout of a station run: the agents' files, and the gate sandbox's settings unless `without`.
    fn setup(tmp: &Path, with_gate_settings: bool) -> (crate::config::Config, PathBuf) {
        let root = tmp.join("main");
        std::fs::create_dir_all(&root).unwrap();
        let agents = tmp.join("factory/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("test-writer.md"), "---\nname: test-writer\n---\nWrite the red tests.\n").unwrap();
        std::fs::write(agents.join("reviewer.md"), "---\nname: reviewer\n---\nReview the change.\n").unwrap();
        std::fs::write(agents.join("implement.md"), "---\nname: implement\n---\nFill in the stubs.\n").unwrap();
        let mut config = config(vec![project("p1", false)]);
        config.factory_dir = tmp.join("factory");
        config.sandbox = Ok(Some(sandbox_settings(tmp)));
        config.implement = Ok(ImplementConfig {
            enabled: true,
            scratch_dir: tmp.join("scratch"),
            logs_dir: tmp.join("logs"),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            pre_implement_timeout_min: 30,
            max_import_bytes: 1 << 20,
            sonar: Some(SonarConfig { base_url: "https://sonarcloud.io".into(), project_key: "k".into(), token_file: None, pull_requests: true }),
            gate_sandbox: with_gate_settings.then(|| gate_settings(tmp)),
        });
        (config, root)
    }

    /// The red test-writer run on the scripted sandbox: provisioned like a gate, answering `reply`.
    fn run_red(reply: &str, with_gate_settings: bool) -> (Reply<Written<RedAnswer>>, Fake) {
        run_red_on(Fake::answering(done(stream(reply, "[]", false, "ok"))), with_gate_settings)
    }

    fn run_red_on(fake: Fake, with_gate_settings: bool) -> (Reply<Written<RedAnswer>>, Fake) {
        let tmp = tempfile::tempdir().unwrap();
        let (config, root) = setup(tmp.path(), with_gate_settings);
        let (_dir, store) = new_store();
        let runner = cfg();
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        let ran = stations.red(&brief, Some("FAIL red gate: x"));
        (ran, fake)
    }

    /// The implementer run on the scripted sandbox, as the red test-writer is.
    fn run_implement(reply: &str, with_gate_settings: bool) -> (Reply<Written<ImplementAnswer>>, Fake) {
        let tmp = tempfile::tempdir().unwrap();
        let (config, root) = setup(tmp.path(), with_gate_settings);
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(reply, "[]", false, "ok")));
        let runner = cfg();
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        let red = RedCtx { sha: RED, report: "FAIL red gate: a_test" };
        let ran = stations.green(&brief, &red, Some("FAIL green gate: b_test"));
        (ran, fake)
    }

    #[test]
    fn a_missing_prompt_is_named_by_its_full_path_and_the_checkouts_copy_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, root) = setup(tmp.path(), true);
        let missing = config.factory_dir.join("agents/test-writer.md");
        std::fs::remove_file(&missing).unwrap();
        std::fs::create_dir_all(root.join(".claude/agents")).unwrap();
        std::fs::write(root.join(".claude/agents/test-writer.md"), "the branch's own prompt").unwrap();
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream("null", "[]", false, "ok")));
        let runner = cfg();
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        let ran = stations.red(&brief, None);
        assert!(matches!(&ran, Reply::Failed(why) if why.contains(&missing.display().to_string())), "{ran:?}");
    }

    #[test]
    fn a_prompt_the_factory_folder_lacks_is_the_shared_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut config, root) = setup(tmp.path(), true);
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::rename(config.factory_dir.join("agents/test-writer.md"), shared.join("test-writer.md")).unwrap();
        config.agents_dir = Some(shared);
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream("null", "[]", false, "ok")));
        let runner = cfg();
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        stations.red(&brief, None);
        let sent = |c: &Call| matches!(c, Call::Exec { argv, .. } if argv.join(" ").contains("Write the red tests."));
        assert!(fake.calls().iter().any(sent), "{:?}", fake.calls());
    }

    #[test]
    fn a_timeout_is_a_wasted_run_and_claudes_own_error_a_failed_one() {
        let (ran, _) = run_red_on(Fake::answering(Err(SandboxError::TimedOut)), true);
        assert!(matches!(&ran, Reply::Wasted(why) if why.contains("timed out")), "{ran:?}");
        let (ran, _) = run_red_on(Fake::answering(done(stream("null", "[]", true, "usage limit reached"))), true);
        assert!(matches!(&ran, Reply::Failed(why) if why.contains("usage limit")), "{ran:?}");
    }

    #[test]
    fn the_implementer_job_is_provisioned_with_the_gate_role() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate_settings(dir.path());
        let key = IssueKey { repo: "o/r".into(), identifier: "CLM-12".into() };
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let red = RedCtx { sha: RED, report: "FAIL red gate: a_test" };
        let block = implement_block(&brief, "origin/main", &red, None);
        let secrets = vec!["s3cret".to_string()];
        let job = implement_job(
            &key,
            &block,
            "AGENT",
            &brief,
            &gate,
            Path::new("/srv/main"),
            Path::new("/srv/factory"),
            &OneImage,
            Path::new("/srv/api-key"),
            4096,
            &secrets,
        );
        assert_eq!((job.station, job.mode, job.provision), (Station::Implement, StationMode::Default, Some(Role::Gate)));
        let provisioning = job.provisioning.expect("the settings provisioning needs");
        assert_eq!((provisioning.main, provisioning.api_key_file, provisioning.port), (Path::new("/srv/main"), Path::new("/srv/api-key"), 20012));
        assert_eq!(job.schema, Some(code_answers::IMPLEMENT_SCHEMA));
        assert_eq!(job.workspace, Some(work.as_path()));
        assert_eq!((job.export_from.as_deref(), job.max_bundle_bytes), (Some(BASE), 4096));
        assert_eq!(job.secrets, &secrets[..]);
        // The block holds the brief, the port, the red commit and the red gate's report, and no problems on the first round.
        assert!(block.contains("Flow: code") && block.contains("E2E_PORT: 20012"), "{block}");
        assert!(block.contains(&format!("Red commit: {RED}")) && block.contains("FAIL red gate: a_test"), "{block}");
        assert!(!block.contains("Returned with"), "{block}");
        let again = implement_block(&brief, "origin/main", &red, Some("FAIL green gate: b_test"));
        assert!(again.contains("Returned with these problems") && again.contains("FAIL green gate: b_test"), "{again}");
    }

    #[test]
    fn the_implementer_runs_in_a_provisioned_sandbox_and_its_answer_is_the_validated_implement_answer() {
        let reply = format!(r#"{{"head":"{RED}","commits":["{RED} Make it"],"checks":"all pass","notes":"n"}}"#);
        let (ran, fake) = run_implement(&reply, true);
        let Reply::Done(written) = ran else { panic!("not done: {ran:?}") };
        assert_eq!(
            written.answer,
            ImplementAnswer::Done(crate::implement::code_answers::ImplementDone {
                head: RED.into(),
                commits: vec![format!("{RED} Make it")],
                checks: "all pass".into(),
                notes: "n".into()
            })
        );
        assert!(written.bundle.is_some());
        let calls = fake.calls();
        let networks: Vec<&Network> = calls.iter().filter_map(|c| if let Call::SetNetwork(_, n) = c { Some(n) } else { None }).collect();
        assert!(matches!(networks.first(), Some(Network::Registries(_))) && networks.last() == Some(&&Network::ProviderAndCrates), "{networks:?}");
        let claude = calls
            .iter()
            .find_map(|c| match c {
                Call::Exec { user: ExecUser::Uid(_), argv, .. } if argv[0] == "timeout" => Some(argv.join(" ")),
                _ => None,
            })
            .expect("the model ran");
        assert!(claude.contains("Fill in the stubs.") && claude.contains("FAIL green gate: b_test") && claude.contains("FAIL red gate: a_test"), "{claude}");
        // A dispute is an answer too.
        let dispute = r#"{"dispute":{"test":"t","asserts":"a","why":"w","should":"s"}}"#;
        let (ran, _) = run_implement(dispute, true);
        let Reply::Done(written) = ran else { panic!("{ran:?}") };
        assert!(matches!(written.answer, ImplementAnswer::Dispute(_)) && written.bundle.is_some(), "with the commits made before it");
    }

    #[test]
    fn the_code_reviewer_is_given_both_gate_reports_and_the_red_commit_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, root) = setup(tmp.path(), true);
        let (_dir, store) = new_store();
        let reply = r#"{"verdict":"pass","findings":[],"testNotes":"","changesStoredData":false}"#;
        let fake = Fake::answering(done(stream(reply, "[]", false, "ok")));
        let runner = cfg();
        let text = issue();
        let work = tmp.path().join("clm-12");
        std::fs::create_dir_all(&work).unwrap();
        let fork = crate::shared::testutil::branch_main_has_passed(&work);
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        let ran = stations.reviewer(&brief, 2, "The red gate's report:\nFAIL red gate: a_test\n\nThe green gate's report at the head:\nPASS green gate");
        assert!(matches!(ran, Reply::Done(_)), "{ran:?}");
        let claude = fake
            .calls()
            .iter()
            .find_map(|c| match c {
                Call::Exec { user: ExecUser::Uid(_), argv, .. } if argv[0] == "timeout" => Some(argv.join(" ")),
                _ => None,
            })
            .expect("the model ran");
        assert!(claude.contains("Review the change.") && claude.contains("Review round: 2") && claude.contains("Flow: code"), "{claude}");
        assert!(claude.contains("FAIL red gate: a_test") && claude.contains("PASS green gate"), "{claude}");
        // It reads `git diff <base>..<head>`: from the tip of a main that has moved on, that undoes the issues merged since.
        assert!(claude.contains(&format!("Base ref: {fork}\n")) && !claude.contains("origin/main"), "{claude}");
        // What a review of code asks, `factory-review`'s: the red commit rule, the slice dependencies, the red tests, stored data.
        for asked in ["`Red commit <sha>:`", "Slice dependencies", "`## Slice dependencies`", "red commit's tests against the plan", "changesStoredData"] {
            assert!(claude.contains(asked), "{asked}: {claude}");
        }
        // The other flows' reviewer is not told any of it.
        let docs = Brief { flow: Flow::Docs, ..brief };
        assert!(!reviewer_block(&docs, BASE, 1, "r").contains("Red commit"));
        assert!(!reviewer_block(&Brief { flow: Flow::Tests, ..brief }, BASE, 1, "r").contains("Slice dependencies"));
    }

    #[test]
    fn a_provisioned_station_without_the_sandbox_table_runs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut config, root) = setup(tmp.path(), true);
        config.sandbox = Ok(None);
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream("{}", "[]", false, "ok")));
        let runner = cfg();
        let text = issue();
        let work = PathBuf::from("/work/clm-12");
        let brief = Brief { issue: &text, plan: "## Change\nx", flow: Flow::Code, dir: &work, head: BASE, port: 20012 };
        let clock = || 100;
        let stations =
            ClaudeImplementStations { cfg: &config, runner: &runner, root: &root, sandbox: &fake, warm: &OneImage, store: &store, now: &clock, secrets: &[] };
        let (red, green) = (stations.red(&brief, None), stations.green(&brief, &RedCtx { sha: RED, report: "r" }, None));
        assert!(matches!(&red, Reply::Failed(why) if why.contains("[sandbox] is not configured")), "{red:?}");
        assert!(matches!(&green, Reply::Failed(why) if why.contains("[sandbox] is not configured")), "{green:?}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn an_implementer_without_gate_sandbox_settings_runs_nothing() {
        let (ran, fake) = run_implement("{}", false);
        let Reply::Failed(why) = ran else { panic!("{ran:?}") };
        assert!(why.contains("[implement.gate_sandbox]"), "{why}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn the_red_test_writer_runs_in_a_provisioned_sandbox_and_its_answer_is_the_validated_red_answer() {
        let reply = format!(r#"{{"red":"{RED}","tests":["a::t"],"stubs":["fn a()"],"notes":"n"}}"#);
        let (ran, fake) = run_red(&reply, true);
        let Reply::Done(written) = ran else { panic!("not done: {ran:?}") };
        assert_eq!(
            written.answer,
            RedAnswer::Done(crate::implement::code_answers::RedDone {
                red: RED.into(),
                tests: vec!["a::t".into()],
                stubs: vec!["fn a()".into()],
                notes: "n".into()
            })
        );
        assert!(written.bundle.is_some(), "its commits come back as a bundle");
        let calls = fake.calls();
        // The sandbox has the main checkout read-only (provisioning's), and went from registries to the provider alone.
        let Some(Call::Create(spec)) = calls.first() else { panic!("{calls:?}") };
        assert!(spec.read_only_mounts.iter().any(|(host, _)| host.ends_with("main")), "{:?}", spec.read_only_mounts);
        let networks: Vec<&Network> = calls.iter().filter_map(|c| if let Call::SetNetwork(_, n) = c { Some(n) } else { None }).collect();
        assert!(matches!(networks.first(), Some(Network::Registries(_))) && networks.last() == Some(&&Network::Provider), "{networks:?}");
        // The model ran with the issue's port and the red schema, and was shown the gate's problems.
        let claude = calls
            .iter()
            .find_map(|c| match c {
                Call::Exec { user: ExecUser::Uid(_), env, argv, .. } if argv[0] == "timeout" => Some((env.clone(), argv.join(" "))),
                _ => None,
            })
            .expect("the model ran");
        assert!(claude.0.contains(&("E2E_PORT".to_string(), "20012".to_string())), "{:?}", claude.0);
        assert!(claude.1.contains("previous attempt") && claude.1.contains("FAIL red gate: x"), "{}", claude.1);
        assert!(claude.1.contains("Write the red tests."), "the test-writer's own agent file");
    }

    #[test]
    fn a_red_test_writer_without_gate_sandbox_settings_runs_nothing() {
        let (ran, fake) = run_red("{}", false);
        let Reply::Failed(why) = ran else { panic!("{ran:?}") };
        assert!(why.contains("[implement.gate_sandbox]"), "{why}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_red_reply_that_is_not_valid_is_a_bad_reply_the_pass_asks_again_about() {
        let (ran, fake) = run_red(r#"{"red":"nope","tests":[],"stubs":[],"notes":""}"#, true);
        assert!(matches!(ran, Reply::Bad(_)), "{ran:?}");
        // It was the red, provisioned run whose reply was refused (the runner's validator for `Red`), not some other job's.
        let calls = fake.calls();
        assert!(calls.iter().any(|c| matches!(c, Call::SetNetwork(_, Network::Registries(_)))), "provisioned with the gate's registries");
        assert!(calls.iter().any(|c| matches!(c, Call::Exec { user: ExecUser::Uid(_), argv, .. } if argv[0] == "timeout")), "the model ran");
    }

    #[test]
    fn the_test_writer_is_shown_bazel_lines_and_arithmetic_the_import_takes() {
        use crate::implement::import_rules::is_red_change;
        let shown = |start: &str| RED_IMPORT_RULES.lines().find_map(|l| l.strip_prefix(start)).expect("an example line");
        let build = "cityloom_library(\n    deps = [\n    ],\n)\n";
        let new = build.replace("[\n", &format!("[\n        {}\n", shown("BUILD: ")));
        assert!(is_red_change("crates/x/BUILD.bazel", build, &new), "{new}");
        let slices = "DEPENDS = {\n    \"map\": {\n    },\n}\n";
        let new = slices.replace("\"map\": {\n", &format!("\"map\": {{\n        {}\n", shown("DEPENDS: ")));
        assert!(is_red_change("bazel/slices.bzl", slices, &new), "{new}");
        assert!(!RED_IMPORT_RULES.contains("manifest"), "{RED_IMPORT_RULES}");
        for rule in [
            "one entry per line",
            "`replaced = {..}`",
            "`data`",
            "third-party crate",
            "a person",
            "lists of enum variants",
            "decimal integers joined by `+`, `-` or `*`",
            "`#[from]`",
        ] {
            assert!(RED_IMPORT_RULES.contains(rule), "{rule}");
        }
    }
}
