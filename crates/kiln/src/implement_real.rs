//! The production side of the implement pass: what `implement_pass`'s traits stand for on the host. The pass itself is
//! tested over fakes; this module is the thin glue to the stations (`run_station`), the gates (`bgstep`), the worktree
//! (`workspace`, `import`, git), the evidence (`evidence`) and the App's pushes (`github_write::Pub`), plus the three
//! pure pieces that carry a decision and are tested here: which changed paths exist at the head (`existing_changed`),
//! the sweep that stops a process before its lease is released (`sweep_expired`), and the gate's finished state.
//!
//! Not here: the merge station's real parts (`PrHost`, `MergeStation`, `ProjectChecks`) that `Preparer` needs. They are
//! built with the move to review (tasks 20 and 21), which wires `PrepEnv` with `Some(SonarReads)` and the `minutes_waited`
//! the pass already hands over.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use kiln_core::accept::OwnerInputs;
use kiln_core::code_answers::{ImplementAnswer, RedAnswer};
use kiln_core::facts::IssueKey;
use kiln_core::implement_answers::{
    self as answers, EvidenceAnswer, ReviewerAnswer, TestWriterAnswer, WriterAnswer,
};
use kiln_core::import_check::{ImportLimits, Mode, parse_raw_diff};
use kiln_core::pr_text::PrInput;
use kiln_core::provider::{Outcome, Station};
use kiln_core::record::Flow;
use serde_json::Value;

use crate::config::{Config, RunnerConfig};
use crate::evidence::{
    self, Env as EvidenceEnv, NewTest, Request as EvidenceRequest, plan_capture, read_page_facts,
};
use crate::gates::cmd::{GateCmd, verdict};
use crate::gates::cmd_sandbox::Steps;
use crate::git::host::GitHost;
use crate::git::write::{Found, PrError, PrWrite, Pub, PushOutcome};
use crate::implement_pass::{
    Brief, CaptureError, CaptureReq, Captured, Capturer, GateReq, GateState, Gates, GreenReq,
    ImplementStations, OwnerRun, Publisher, Ran, RedCtx, Shot, TestsReq, WorkGit, Written,
};
use crate::import::{ImportCtx, ImportRefusal, Imported, import_bundle};
use crate::intake::pass::{STOP_LIMIT, STOP_LOGIN, Stop, is_bad_answer};
use crate::intake::triage_cmd::{issue_block_all, run_result};
use crate::merge_real::MergeRunner;
use crate::merge_station::{Halt, StationResult};
use crate::sandbox::Sandbox;
use crate::sandbox::runner::{StationJob, run_station, test_writer_job};
use crate::shared::bgstep::{self, Spawner};
use crate::shared::shell::Shell;
use crate::shared::source::IssueText;
use crate::store::{Step, Store};
use crate::workspace::{self, WorkIssue, Workspace, WorkspaceProblem, issue_number};

/// The step name of the docs gate's lease (the pass names it the same).
pub const DOCS_STEP: &str = "docs";
/// The step name of an evidence capture's lease (a heavy step held by the pass itself, never spawned).
pub const CAPTURE_STEP: &str = "capture";
/// How long a capture holds its heavy slot before the lease may be swept.
const CAPTURE_LEASE_SECS: i64 = 2 * 3600;
/// Where a station finds the evidence files inside its sandbox.
const EVIDENCE_DIR: &str = "/tmp/evidence";
/// The most of a text step the PR shows.
const TEXT_SHOWN: usize = 4000;
/// A factory record's first words: never shown to a station (it would be handed the verdict it is asked for).
const RECORD_START: &str = "**Factory \u{b7} ";

// ------------------------------------------------------------------------------------------------ pure decisions

/// The paths a `git diff --raw -z --no-renames` names that exist at the head: a deleted path (status `D`) is not one, and
/// the capture plan is given only these. `Err` is the parse's own reason.
pub fn existing_changed(raw: &[u8]) -> Result<Vec<String>, String> {
    Ok(parse_raw_diff(raw)?
        .into_iter()
        .filter(|e| e.status != 'D')
        .map(|e| e.path)
        .collect())
}

/// A finished gate step as the pass reads it: the verdict of its output and exit status, with the whole output as the report.
pub fn finished_state(exit: i32, out: &str) -> GateState {
    GateState::Done {
        verdict: verdict(out, exit),
        report: out.to_string(),
    }
}

/// What stops a lease's process: the lease and the issue's worktree.
pub type StopFn<'a> = dyn Fn(&Step, Option<&Path>) -> Result<(), String> + 'a;

/// Stops the process of every expired lease and only then releases it. A lease whose process cannot be shown to be Kiln's
/// own (or cannot be stopped) is KEPT and reported: deleting it first would lose the pid of a gate that
/// still runs, and a second one would start in the same worktree. `worktree_of` names the issue's worktree, the directory every
/// gate runs in; `stop` is `bgstep::stop` in production.
pub fn sweep_expired(
    store: &Store,
    now: i64,
    worktree_of: &dyn Fn(&str) -> Option<PathBuf>,
    stop: &StopFn,
) -> Vec<String> {
    let expired = match store.expired_steps(now) {
        Ok(expired) => expired,
        Err(e) => return vec![format!("the expired steps cannot be read: {e}")],
    };
    let mut problems = Vec::new();
    for lease in expired {
        let worktree = worktree_of(&lease.issue);
        match stop(&lease, worktree.as_deref()) {
            Ok(()) => {
                if let Err(e) = store.finish_step(&lease.issue, &lease.step) {
                    problems.push(format!(
                        "{} {}: its lease cannot be released: {e}",
                        lease.issue, lease.step
                    ));
                }
            }
            Err(why) => problems.push(format!(
                "{} {}: its process was not stopped, so its lease is kept: {why}",
                lease.issue, lease.step
            )),
        }
    }
    problems
}

/// The issue as a station reads it: its text without the factory's own records.
fn without_records(issue: &IssueText) -> IssueText {
    let mut issue = issue.clone();
    issue
        .comments
        .retain(|c| !c.body.trim_start().starts_with(RECORD_START));
    issue
}

fn flow_word(flow: Flow) -> &'static str {
    match flow {
        Flow::Code => "code",
        Flow::Docs => "docs",
        Flow::Tests => "tests",
    }
}

/// What every station is given of the issue: the issue, the flow, the plan, the worktree and the head.
fn brief_block(brief: &Brief, base: &str) -> String {
    format!(
        "{}\nFlow: {}\nWorktree: {}\nBase ref: origin/{base}\nHead: {}\n\nPlan:\n{}\n",
        issue_block_all(&without_records(brief.issue)),
        flow_word(brief.flow),
        brief.dir.display(),
        brief.head,
        brief.plan
    )
}

fn writer_block(brief: &Brief, base: &str, problems: Option<&str>) -> String {
    let mut block = brief_block(brief, base);
    if let Some(problems) = problems {
        block.push_str(&format!(
            "\nReturned with these problems; fix them and report again:\n{problems}\n"
        ));
    }
    block
}

fn reviewer_block(brief: &Brief, base: &str, k: u32, report: &str) -> String {
    format!(
        "{}\nReview round: {k}\n\nGate report:\n{report}\n",
        brief_block(brief, base)
    )
}

fn evidence_block(brief: &Brief, base: &str, captured: &Captured) -> String {
    let mut block = brief_block(brief, base);
    block.push_str("\nEvidence, in order (local paths):\n");
    for shot in &captured.shots {
        block.push_str(&format!(
            "{}. {} -> {EVIDENCE_DIR}/{}\n",
            shot.n, shot.caption, shot.file
        ));
    }
    if !captured.skipped.is_empty() {
        block.push_str(&format!(
            "\nChanged paths not captured: {}\n",
            captured.skipped.join(", ")
        ));
    }
    block
}

// ------------------------------------------------------------------------------------------------------ stations

#[path = "implement_real_code.rs"]
mod code;
#[path = "implement_real_owner.rs"]
mod owner;

/// The production stations: each runs in a disposable sandbox through `run_station`.
pub struct ClaudeImplementStations<'a> {
    pub cfg: &'a Config,
    pub runner: &'a RunnerConfig,
    /// The repository root: it holds `.claude/agents/*.md`.
    pub root: &'a Path,
    pub sandbox: &'a dyn Sandbox,
    pub store: &'a Store,
    pub now: &'a dyn Fn() -> i64,
    pub secrets: &'a [String],
}

/// What one station run left: its validated reply (or why there is none) and the bundle of its commits.
struct Reply {
    value: Result<Value, Failure>,
    bundle: Option<Vec<u8>>,
}

enum Failure {
    Failed(String),
    Stop(Stop),
}

impl ClaudeImplementStations<'_> {
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        station: Station,
        brief: &Brief,
        block: &str,
        schema: Option<&str>,
        writes: bool,
        files: &[(String, Vec<u8>)],
    ) -> Reply {
        let agent = format!(".claude/agents/{}.md", agent_name(station));
        let agent_file = match std::fs::read_to_string(self.root.join(&agent)) {
            Ok(text) => text,
            Err(e) => {
                return Reply {
                    value: Err(Failure::Failed(format!("{agent} cannot be read: {e}"))),
                    bundle: None,
                };
            }
        };
        let max_bundle_bytes = match self.cfg.implement() {
            Ok(implement) => implement.max_import_bytes,
            Err(problems) => {
                return Reply {
                    value: Err(Failure::Failed(format!(
                        "[implement] does not load: {}",
                        problems.join("; ")
                    ))),
                    bundle: None,
                };
            }
        };
        let key = IssueKey {
            repo: self.cfg.repo.clone(),
            identifier: brief.issue.identifier.clone(),
        };
        let job = StationJob {
            station,
            issue: &key,
            issue_block: block,
            agent_file_text: &agent_file,
            schema,
            mode: crate::sandbox::runner::StationMode::Default,
            provision: None,
            provisioning: None,
            secrets: self.secrets,
            workspace: Some(brief.dir),
            export_from: writes.then(|| brief.head.to_string()),
            max_bundle_bytes: if writes { max_bundle_bytes } else { 0 },
            files,
        };
        self.exec(&job)
    }

    /// Runs a built job and reads what it left.
    fn exec(&self, job: &StationJob) -> Reply {
        let run = run_station(self.sandbox, self.store, self.runner, job, self.now);
        // A sign-in problem or a spent limit is the same for every issue: the pass stops instead of trying the next.
        let phrase = match run.outcome {
            Outcome::LoginError => Some(STOP_LOGIN),
            Outcome::LimitReached { .. } => Some(STOP_LIMIT),
            _ => None,
        };
        let bundle = run.bundle.clone();
        let value = run_result(run).map_err(|detail| match phrase {
            Some(phrase) => Failure::Stop(Stop { phrase, detail }),
            None => Failure::Failed(detail),
        });
        Reply { value, bundle }
    }
}

/// The merge station's job: a writing station on the issue's worktree (copied into its sandbox), whose commits after the PR's
/// head come back as a bundle.
fn merge_job<'a>(
    key: &'a IssueKey,
    given: &'a str,
    agent_file: &'a str,
    dir: &'a Path,
    head: &str,
    max_bundle_bytes: u64,
    secrets: &'a [String],
) -> StationJob<'a> {
    StationJob {
        station: Station::Merge,
        issue: key,
        issue_block: given,
        agent_file_text: agent_file,
        schema: Some(answers::MERGE_STATION_SCHEMA),
        mode: crate::sandbox::runner::StationMode::Default,
        provision: None,
        provisioning: None,
        secrets,
        workspace: Some(dir),
        export_from: Some(head.to_string()),
        max_bundle_bytes,
        files: &[],
    }
}

/// What the merge station's reply came to: its validated answer, or the reason there is none. A sign-in problem, a spent limit
/// and Kiln's own interrupt are carried out as a `halt`: they end the pass, they do not hand the PR back.
fn merge_result(reply: Reply) -> StationResult {
    let (answer, halt) = match reply.value {
        Ok(value) => (answers::parse_merge_station(&value.to_string()), None),
        Err(Failure::Failed(reason)) if reason == crate::sandbox::runner::INTERRUPTED_REASON => {
            (Err(reason), Some(Halt::Interrupted))
        }
        Err(Failure::Failed(reason)) => (Err(reason), None),
        Err(Failure::Stop(stop)) => (Err(stop.detail.clone()), Some(Halt::Stop(stop))),
    };
    StationResult {
        answer,
        bundle: reply.bundle,
        halt,
    }
}

impl MergeRunner for ClaudeImplementStations<'_> {
    fn run(&self, issue: &str, dir: &Path, given: &str, head: &str) -> StationResult {
        let agent = ".claude/agents/merge.md";
        let fail = |why: String| StationResult {
            answer: Err(why),
            bundle: None,
            halt: None,
        };
        let agent_file = match std::fs::read_to_string(self.root.join(agent)) {
            Ok(text) => text,
            Err(e) => return fail(format!("{agent} cannot be read: {e}")),
        };
        let max_bundle_bytes = match self.cfg.implement() {
            Ok(implement) => implement.max_import_bytes,
            Err(problems) => {
                return fail(format!(
                    "[implement] does not load: {}",
                    problems.join("; ")
                ));
            }
        };
        let key = IssueKey {
            repo: self.cfg.repo.clone(),
            identifier: issue.to_string(),
        };
        let job = merge_job(
            &key,
            given,
            &agent_file,
            dir,
            head,
            max_bundle_bytes,
            self.secrets,
        );
        merge_result(self.exec(&job))
    }
}

fn agent_name(station: Station) -> &'static str {
    match station {
        Station::Writer => "writer",
        Station::Reviewer => "reviewer",
        Station::EvidenceCheck => "evidence-check",
        Station::TestWriter => "test-writer",
        Station::Planner => "planner",
        Station::Implement => "implement",
        Station::ProductOwner => "product-owner",
        Station::Triage => "triage",
        Station::Merge => "merge",
        Station::Capture => "capture",
    }
}

/// A station's reply as the pass takes it. The runner's validator has passed it already; parsing again turns it into the
/// typed answer (a reply that no longer parses is `Bad`, which the pass asks about once more).
fn ran<A>(reply: Reply, parse: fn(&str) -> Result<A, String>) -> Ran<Written<A>> {
    match reply.value {
        Ok(value) => match parse(&value.to_string()) {
            Ok(answer) => Ran::Done(Written {
                answer,
                bundle: reply.bundle,
            }),
            Err(why) => Ran::Bad(format!("invalid result: {why}")),
        },
        Err(Failure::Failed(reason)) if is_bad_answer(&reason) => Ran::Bad(reason),
        Err(Failure::Failed(reason)) => Ran::Failed(reason),
        Err(Failure::Stop(stop)) => Ran::Stop(stop),
    }
}

impl ImplementStations for ClaudeImplementStations<'_> {
    fn writer(&self, brief: &Brief, problems: Option<&str>) -> Ran<Written<WriterAnswer>> {
        let block = writer_block(brief, &self.cfg.github_base, problems);
        ran(
            self.run(
                Station::Writer,
                brief,
                &block,
                Some(answers::WRITER_SCHEMA),
                true,
                &[],
            ),
            answers::parse_writer,
        )
    }

    fn reviewer(&self, brief: &Brief, k: u32, report: &str) -> Ran<ReviewerAnswer> {
        let block = code::reviewer_block(brief, &self.cfg.github_base, k, report);
        match ran(
            self.run(
                Station::Reviewer,
                brief,
                &block,
                Some(answers::REVIEWER_SCHEMA),
                false,
                &[],
            ),
            answers::parse_reviewer,
        ) {
            Ran::Done(written) => Ran::Done(written.answer),
            Ran::Bad(why) => Ran::Bad(why),
            Ran::Failed(why) => Ran::Failed(why),
            Ran::Stop(stop) => Ran::Stop(stop),
        }
    }

    fn evidence_check(&self, brief: &Brief, captured: &Captured) -> Ran<EvidenceAnswer> {
        let mut files = Vec::new();
        for shot in &captured.shots {
            match std::fs::read(captured.dir.join(&shot.file)) {
                Ok(bytes) => files.push((format!("{EVIDENCE_DIR}/{}", shot.file), bytes)),
                Err(e) => {
                    return Ran::Failed(format!("evidence file {} cannot be read: {e}", shot.file));
                }
            }
        }
        let block = evidence_block(brief, &self.cfg.github_base, captured);
        match ran(
            self.run(
                Station::EvidenceCheck,
                brief,
                &block,
                Some(answers::EVIDENCE_CHECK_SCHEMA),
                false,
                &files,
            ),
            answers::parse_evidence_check,
        ) {
            Ran::Done(written) => Ran::Done(written.answer),
            Ran::Bad(why) => Ran::Bad(why),
            Ran::Failed(why) => Ran::Failed(why),
            Ran::Stop(stop) => Ran::Stop(stop),
        }
    }

    fn test_writer(
        &self,
        brief: &Brief,
        brief_report: &str,
        findings: &str,
    ) -> Ran<Written<TestWriterAnswer>> {
        let agent = ".claude/agents/test-writer.md";
        let agent_file = match std::fs::read_to_string(self.root.join(agent)) {
            Ok(text) => text,
            Err(e) => return Ran::Failed(format!("{agent} cannot be read: {e}")),
        };
        let max_bundle_bytes = match self.cfg.implement() {
            Ok(implement) => implement.max_import_bytes,
            Err(problems) => {
                return Ran::Failed(format!(
                    "[implement] does not load: {}",
                    problems.join("; ")
                ));
            }
        };
        let key = IssueKey {
            repo: self.cfg.repo.clone(),
            identifier: brief.issue.identifier.clone(),
        };
        // The job is built from the plan (its faults cut again here), the brief report and the findings, and nothing else.
        let job = match test_writer_job(
            &key,
            brief.plan,
            brief_report,
            findings,
            &agent_file,
            brief.dir,
            brief.head,
            max_bundle_bytes,
            self.secrets,
        ) {
            Ok(job) => job,
            Err(why) => return Ran::Failed(why),
        };
        ran(self.exec(&job.job()), answers::parse_test_writer)
    }

    fn replan(&self, brief: &Brief, full_report: &str) -> Ran<String> {
        let agent = ".claude/agents/planner.md";
        let agent_file = match std::fs::read_to_string(self.root.join(agent)) {
            Ok(text) => text,
            Err(e) => return Ran::Failed(format!("{agent} cannot be read: {e}")),
        };
        let instructions = format!(
            "{agent_file}\n\n## Replace the faults\n\nThe plan below was built and its tests written, but some of its tests catch none of its faults. Reply with the \
             whole plan again in which only the `## Faults` section is replaced by faults that those tests can catch (the other sections must stay as they are), \
             or `QUESTION: ...` when you cannot. The tests gate's full report follows the plan.\n"
        );
        let block = format!(
            "{}\nTests gate full report:\n{full_report}\n",
            brief_block(brief, &self.cfg.github_base)
        );
        let key = IssueKey {
            repo: self.cfg.repo.clone(),
            identifier: brief.issue.identifier.clone(),
        };
        let job = StationJob {
            station: Station::Planner,
            issue: &key,
            issue_block: &block,
            agent_file_text: &instructions,
            schema: None,
            mode: crate::sandbox::runner::StationMode::Default,
            provision: None,
            provisioning: None,
            secrets: self.secrets,
            workspace: None,
            export_from: None,
            max_bundle_bytes: 0,
            files: &[],
        };
        match self.exec(&job) {
            Reply {
                value: Ok(Value::String(plan)),
                ..
            } => Ran::Done(plan),
            Reply { value: Ok(_), .. } => Ran::Failed("the planner gave no text".to_string()),
            Reply {
                value: Err(Failure::Failed(why)),
                ..
            } => Ran::Failed(why),
            Reply {
                value: Err(Failure::Stop(stop)),
                ..
            } => Ran::Stop(stop),
        }
    }

    fn red_test_writer(&self, brief: &Brief, problems: Option<&str>) -> Ran<Written<RedAnswer>> {
        self.red(brief, problems)
    }

    fn implement(
        &self,
        brief: &Brief,
        red: &RedCtx,
        problems: Option<&str>,
    ) -> Ran<Written<ImplementAnswer>> {
        self.green(brief, red, problems)
    }

    fn product_owner(
        &self,
        inputs: &OwnerInputs,
        head: &str,
        port: u16,
        scratch: &Path,
        dir: &Path,
    ) -> Ran<OwnerRun> {
        self.owner(inputs, head, port, scratch, dir)
    }
}

// --------------------------------------------------------------------------------------------------------- gates

/// The docs gate as a detached host process (`bgstep`), one lease per issue named `docs`.
pub struct HostGates<'a> {
    pub cfg: &'a Config,
    pub gate: &'a GateCmd,
    pub store: &'a Store,
    pub spawner: &'a dyn Spawner,
    pub heavy_limit: u32,
    /// The issue's database for its port (`just db`'s URL): a gate never inherits Kiln's own.
    pub database: &'a dyn Fn(&str, u16) -> Result<String, String>,
}

impl HostGates<'_> {
    fn steps(&self) -> Steps<'_> {
        Steps {
            store: self.store,
            spawner: self.spawner,
            heavy_limit: self.heavy_limit,
        }
    }

    fn begin(&self, req: &GateReq, restart: bool) -> GateState {
        let base = format!("origin/{}", self.cfg.github_base);
        match self.gate.docs(
            req.issue,
            req.dir,
            &base,
            req.round,
            req.head,
            req.port,
            Some(req.database_url),
        ) {
            Ok(run) => self.steps().launch(req, &run, restart),
            Err(e) => GateState::Error(format!("the docs gate cannot be made ready: {e:?}")),
        }
    }
}

/// A new file only the user can read, replacing any older one (written whole, then moved into place).
pub(crate) fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| format!("{}: {e}", temp.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("{}: {e}", temp.display()))?;
    std::fs::rename(&temp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Collects the lease of a gate that has finished (its exit file is written), and only that: a running gate's lease holds the pid
/// the sweep and the next poll need, and deleting it would leave the process unleased, uncounted and the gate started again.
pub(crate) fn release_finished(store: &Store, issue: &str, step: &str) {
    let Ok(Some(lease)) = store.step(issue, step) else {
        return;
    };
    let finished = lease
        .verdict_path
        .as_deref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|text| text.trim().parse::<i32>().is_ok());
    if finished {
        let _ = store.finish_step(issue, step);
    }
}

impl Gates for HostGates<'_> {
    fn database_url(&self, issue: &str, port: u16) -> Result<String, String> {
        (self.database)(issue, port)
    }

    fn docs(&self, req: &GateReq) -> GateState {
        self.steps()
            .drive(req, DOCS_STEP, &|restart| self.begin(req, restart))
    }

    fn red(&self, _: &GateReq) -> GateState {
        GateState::Error(
            "the red gate runs only in the gate sandbox, never on the host".to_string(),
        )
    }

    fn green(&self, _: &GreenReq) -> GateState {
        GateState::Error(
            "the green gate runs only in the gate sandbox, never on the host".to_string(),
        )
    }

    fn tests(&self, _: &TestsReq) -> GateState {
        GateState::Error(
            "the tests gate runs only in the gate sandbox, never on the host".to_string(),
        )
    }

    fn full_report(&self, _: &GateReq) -> Result<String, String> {
        Err("the host has no tests gate, so no report of one".to_string())
    }

    fn release(&self, issue: &str, step: &str) {
        release_finished(self.store, issue, step);
    }

    fn sweep(&self, now: i64) -> Vec<String> {
        let worktrees = &self.cfg.worktrees;
        sweep_expired(
            self.store,
            now,
            &|issue| issue_number(issue).map(|n| worktrees.join(format!("clm-{n}"))),
            &bgstep::stop,
        )
    }
}

// ----------------------------------------------------------------------------------------------------- the worktree

/// The issue's worktree and the import of a station's bundle.
pub struct HostWork<'a> {
    pub cfg: &'a Config,
    /// Git in the main checkout.
    pub main_git: GitHost<'a>,
    pub shell: &'a dyn Shell,
    /// `ensure_workspace` takes the store by `&mut`; this is the pass's own connection, opened for it.
    pub store: RefCell<Store>,
    pub limits: ImportLimits,
    pub scratch: &'a Path,
}

impl WorkGit for HostWork<'_> {
    fn ensure_workspace(&self, issue: &WorkIssue, now: i64) -> Result<Workspace, WorkspaceProblem> {
        workspace::ensure_workspace(
            &self.main_git,
            self.shell,
            &mut self.store.borrow_mut(),
            self.cfg,
            issue,
            now,
        )
    }

    fn owe_setup(&self, issue: &WorkIssue, dir: &Path) -> Result<(), String> {
        workspace::owe_setup(self.cfg, &issue.key, dir).map_err(|p| format!("{p:?}"))
    }

    fn import(
        &self,
        dir: &Path,
        mode: Mode,
        bundle: &[u8],
        expect_head: &str,
        ctx: &ImportCtx,
    ) -> Result<Imported, ImportRefusal> {
        let git = GitHost {
            shell: self.shell,
            repo: dir.to_path_buf(),
        };
        import_bundle(
            &git,
            mode,
            bundle,
            expect_head,
            &self.limits,
            self.scratch,
            ctx,
        )
    }

    fn changed_files(&self, dir: &Path) -> Result<Vec<String>, String> {
        let git = GitHost {
            shell: self.shell,
            repo: dir.to_path_buf(),
        };
        let base = format!("origin/{}", self.cfg.github_base);
        let fork = git.merge_base(&base, "HEAD").map_err(|e| e.to_string())?;
        let raw = git.diff_raw(&fork, "HEAD").map_err(|e| e.to_string())?;
        existing_changed(&raw)
    }

    fn last_red_commit(&self, dir: &Path, key: &str) -> Option<String> {
        let base = format!("origin/{}", self.cfg.github_base);
        crate::git::facts::GitFacts::new(self.cfg.worktrees.clone())
            .last_red_commit(dir, key, &base)
    }

    fn merge_base(&self, dir: &Path) -> Result<String, String> {
        let git = GitHost {
            shell: self.shell,
            repo: dir.to_path_buf(),
        };
        git.merge_base(&format!("origin/{}", self.cfg.github_base), "HEAD")
            .map_err(|e| e.to_string())
    }

    fn is_ancestor(&self, dir: &Path, ancestor: &str, descendant: &str) -> bool {
        GitHost {
            shell: self.shell,
            repo: dir.to_path_buf(),
        }
        .is_ancestor(ancestor, descendant)
    }
}

// --------------------------------------------------------------------------------------------------------- evidence

/// The evidence capture: a heavy lease held for the capture itself, so the limit on heavy steps counts it.
pub struct HostCapturer<'a> {
    pub gate: &'a GateCmd,
    pub env: &'a EvidenceEnv<'a>,
    pub store: &'a Store,
    pub heavy_limit: u32,
}

/// The most new tests whose own run is captured: each is a `cargo test` of its own.
const MAX_NEW_TESTS: usize = 20;

/// The new Rust tests the tests gate's report names (`  new test: <name>`), for the capture to run each one by itself: the
/// evidence is the gate report and each new test's own output. A browser test is named `<spec>::<title path>::<project>`, which
/// carries no line, so it is left out until the report does; so is any name that is not a plain Rust test path.
fn new_rust_tests(flow: Flow, gate_report: &str) -> Vec<NewTest> {
    if flow != Flow::Tests {
        return Vec::new();
    }
    gate_report
        .lines()
        .filter_map(|line| line.trim().strip_prefix("new test: "))
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && !name.starts_with(':')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
        })
        .take(MAX_NEW_TESTS)
        .map(|name| NewTest::Rust {
            name: name.to_string(),
        })
        .collect()
}

fn shot_of(step: &evidence::Step, dir: &Path) -> Shot {
    let text = (!step.file.ends_with(".png"))
        .then(|| std::fs::read_to_string(dir.join(&step.file)).ok())
        .flatten()
        .map(|t| t.chars().take(TEXT_SHOWN).collect());
    Shot {
        n: step.n,
        caption: step.caption.clone(),
        file: step.file.clone(),
        text,
    }
}

impl Capturer for HostCapturer<'_> {
    fn capture(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        let gap = |why: String| CaptureError::Gap(why);
        match self.store.running_heavy(req.now) {
            Ok(running) if running >= self.heavy_limit => return Err(CaptureError::Busy),
            Ok(_) => {}
            Err(e) => return Err(gap(e.to_string())),
        }
        let lease = Step {
            issue: req.issue.to_string(),
            step: CAPTURE_STEP.to_string(),
            head: req.head.to_string(),
            pid: 0,
            started_at: req.now,
            expires_at: req.now + CAPTURE_LEASE_SECS,
            heavy: true,
            verdict_path: None,
        };
        self.store
            .begin_step(&lease)
            .map_err(|e| gap(e.to_string()))?;
        let result = self.capture_held(req);
        let _ = self.store.finish_step(req.issue, CAPTURE_STEP);
        result
    }
}

impl HostCapturer<'_> {
    fn capture_held(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        let gap = |why: String| CaptureError::Gap(why);
        let dir =
            evidence::new_evidence_dir(self.gate, req.issue, req.dir).map_err(|g| gap(g.0))?;
        // Only paths that exist at the head, with what their pages say: a deleted path is no evidence.
        let facts = read_page_facts(req.dir, req.changed);
        let plan = plan_capture(
            req.flow,
            req.changed,
            &facts,
            &new_rust_tests(req.flow, req.gate_report),
            req.port,
            &dir,
        );
        let request = EvidenceRequest {
            issue: req.issue,
            worktree: req.dir,
            dir: &dir,
            gate_report: req.gate_report,
            database_url: Some(req.database_url),
        };
        let steps =
            evidence::run_capture(self.env, &request, &plan.captures).map_err(|g| gap(g.0))?;
        Ok(Captured {
            shots: steps.iter().map(|s| shot_of(s, &dir)).collect(),
            dir,
            skipped: plan.skipped,
        })
    }
}

// ------------------------------------------------------------------------------------------------------ GitHub

/// What the pass writes to GitHub, as the App.
pub struct HostPub<'a> {
    pub publisher: &'a Pub<'a>,
}

impl Publisher for HostPub<'_> {
    fn remote_head(&self, dir: &Path, branch: &str) -> Result<Option<String>, String> {
        let git = GitHost {
            shell: self.publisher.shell,
            repo: dir.to_path_buf(),
        };
        git.fetch().map_err(|e| e.to_string())?;
        // A branch origin does not have is `None`; a fetch that failed is the error above.
        Ok(git.rev_parse(&format!("refs/remotes/origin/{branch}")).ok())
    }

    fn push_branch(&self, dir: &Path, branch: &str) -> PushOutcome {
        self.publisher.push_branch(dir, branch)
    }

    fn publish_evidence(
        &self,
        key: &str,
        head: &str,
        folder: &Path,
        names: &[String],
    ) -> Result<Vec<String>, String> {
        self.publisher.publish_evidence(key, head, folder, names)
    }

    fn publish_accept(
        &self,
        key: &str,
        head: &str,
        k: u32,
        folder: &Path,
        names: &[String],
    ) -> Result<Vec<String>, String> {
        self.publisher.publish_accept(key, head, k, folder, names)
    }

    fn find_pr(&self, branch: &str) -> Result<Found, PrError> {
        self.publisher.find_pr(branch)
    }

    fn open_or_edit_pr(
        &self,
        branch: &str,
        what: &str,
        input: &PrInput,
    ) -> Result<PrWrite, PrError> {
        self.publisher.open_or_edit_pr(branch, what, input)
    }

    fn edit_pr(&self, number: u64, input: &PrInput) -> Result<(), PrError> {
        self.publisher.edit_pr(number, input)
    }

    fn set_owner_block(&self, number: u64, block: Option<&str>) -> Result<(), PrError> {
        self.publisher.set_owner_block(number, block)
    }
}

// ------------------------------------------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs::File;
    use std::time::Duration;

    #[test]
    fn agent_names() {
        // The name each station's agent file carries in its front matter.
        for (station, name) in [
            (Station::ProductOwner, "product-owner"),
            (Station::Implement, "implement"),
            (Station::TestWriter, "test-writer"),
            (Station::Writer, "writer"),
            (Station::Reviewer, "reviewer"),
            (Station::EvidenceCheck, "evidence-check"),
            (Station::Planner, "planner"),
        ] {
            assert_eq!(agent_name(station), name);
        }
    }

    use kiln_core::implement_answers::MergeOutcome;
    use kiln_core::record::Comment;

    use super::*;
    use crate::gates::cmd::GateVerdict;
    use crate::shared::bgstep::{RealSpawner, StepFiles};
    use crate::shared::shell::Cmd;
    use crate::shared::testutil::config;

    fn raw(entries: &[(&str, char, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (mode, status, path) in entries {
            let (old, new) = if *status == 'D' {
                (mode, &"000000")
            } else {
                (&"000000", mode)
            };
            out.extend_from_slice(
                format!(
                    ":{old} {new} {} {} {status}\0{path}\0",
                    "a".repeat(40),
                    "b".repeat(40)
                )
                .as_bytes(),
            );
        }
        out
    }

    #[test]
    fn the_capture_plan_is_given_only_paths_that_exist_at_the_head() {
        let diff = raw(&[
            ("100644", 'M', "website/docs/a.md"),
            ("100644", 'D', "website/docs/gone.md"),
            ("100644", 'A', "website/docs/new.md"),
        ]);
        assert_eq!(
            existing_changed(&diff).unwrap(),
            vec![
                "website/docs/a.md".to_string(),
                "website/docs/new.md".to_string()
            ]
        );
        // A diff that is cut short is no list of paths.
        assert!(existing_changed(b":100644 100644").is_err());
    }

    fn lease(issue: &str, pid: u32, expires_at: i64) -> Step {
        Step {
            issue: issue.to_string(),
            step: DOCS_STEP.to_string(),
            head: "a".repeat(40),
            pid,
            started_at: 1,
            expires_at,
            heavy: true,
            verdict_path: None,
        }
    }

    #[test]
    fn the_sweep_stops_a_process_before_its_lease_is_released_and_keeps_the_lease_of_one_it_cannot_stop()
     {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store.begin_step(&lease("CLM-1", 11, 100)).unwrap();
        store.begin_step(&lease("CLM-2", 22, 100)).unwrap();
        store.begin_step(&lease("CLM-3", 33, 9999)).unwrap();
        let seen = RefCell::new(Vec::new());
        let stop = |l: &Step, wt: Option<&Path>| {
            // At the moment of the stop the lease is still there: its pid has not been lost.
            seen.borrow_mut().push((
                l.issue.clone(),
                l.pid,
                wt.map(Path::to_path_buf),
                store.step(&l.issue, &l.step).unwrap().is_some(),
            ));
            if l.issue == "CLM-2" {
                Err("not shown to be Kiln's own".to_string())
            } else {
                Ok(())
            }
        };
        let problems = sweep_expired(
            &store,
            100,
            &|issue| Some(PathBuf::from(format!("/w/{}", issue.to_lowercase()))),
            &stop,
        );
        assert_eq!(
            *seen.borrow(),
            vec![
                (
                    "CLM-1".to_string(),
                    11,
                    Some(PathBuf::from("/w/clm-1")),
                    true
                ),
                (
                    "CLM-2".to_string(),
                    22,
                    Some(PathBuf::from("/w/clm-2")),
                    true
                ),
            ]
        );
        assert!(
            store.step("CLM-1", DOCS_STEP).unwrap().is_none(),
            "a stopped process's lease is released"
        );
        assert!(
            store.step("CLM-2", DOCS_STEP).unwrap().is_some(),
            "a process that was not stopped keeps its lease"
        );
        assert!(
            store.step("CLM-3", DOCS_STEP).unwrap().is_some(),
            "a live lease is left alone"
        );
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].contains("CLM-2") && problems[0].contains("not shown to be Kiln's own"),
            "{problems:?}"
        );
    }

    fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 only asks whether the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[test]
    fn the_sweep_really_stops_a_gate_that_outlived_its_lease() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("wt");
        std::fs::create_dir(&work).unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let mut cmd = Cmd::new("sleep", &["30"], Duration::from_secs(5));
        cmd.cwd = Some(work.clone());
        let files = StepFiles {
            out: dir.path().join("g.out"),
            err: dir.path().join("g.err"),
            exit: dir.path().join("g.exit"),
        };
        bgstep::start(
            &RealSpawner,
            &store,
            "CLM-1",
            DOCS_STEP,
            &"a".repeat(40),
            &cmd,
            &files,
            true,
            1,
            1000,
        )
        .unwrap();
        let pid = store.step("CLM-1", DOCS_STEP).unwrap().unwrap().pid;
        assert!(alive(pid));
        // Before its expiry the sweep leaves it running.
        assert!(sweep_expired(&store, 1004, &|_| Some(work.clone()), &bgstep::stop).is_empty());
        assert!(alive(pid) && store.step("CLM-1", DOCS_STEP).unwrap().is_some());
        // After it, the process is stopped and the lease released.
        let problems = sweep_expired(&store, 1005, &|_| Some(work.clone()), &bgstep::stop);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(store.step("CLM-1", DOCS_STEP).unwrap().is_none());
        for _ in 0..100 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "the gate's process is gone");
    }

    #[test]
    fn a_release_deletes_only_the_lease_of_a_gate_that_has_finished() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let exit = dir.path().join("g.exit");
        let running = Step {
            verdict_path: Some(exit.to_string_lossy().into_owned()),
            ..lease("CLM-1", std::process::id(), i64::MAX)
        };
        store.begin_step(&running).unwrap();
        release_finished(&store, "CLM-1", DOCS_STEP);
        assert!(
            store.step("CLM-1", DOCS_STEP).unwrap().is_some(),
            "a running gate keeps its lease: its process would be lost"
        );
        std::fs::write(&exit, "0\n").unwrap();
        release_finished(&store, "CLM-1", DOCS_STEP);
        assert!(
            store.step("CLM-1", DOCS_STEP).unwrap().is_none(),
            "a finished gate's lease is collected"
        );
        // Nothing to release is no error.
        release_finished(&store, "CLM-1", DOCS_STEP);
    }

    #[test]
    fn a_finished_gate_is_read_by_its_first_line_and_its_exit_status() {
        let done = |v, r: &str| GateState::Done {
            verdict: v,
            report: r.to_string(),
        };
        assert_eq!(
            finished_state(0, "PASS\nok\n"),
            done(GateVerdict::Pass, "PASS\nok\n")
        );
        assert_eq!(
            finished_state(1, "FAIL page\n"),
            done(GateVerdict::Fail("FAIL page\n".to_string()), "FAIL page\n")
        );
        assert_eq!(
            finished_state(0, "FAIL page\n"),
            done(GateVerdict::NoVerdict, "FAIL page\n")
        );
    }

    struct Recording {
        cwds: RefCell<Vec<Option<PathBuf>>>,
    }

    impl Spawner for Recording {
        fn spawn(&self, wrapper: &Cmd, _out: File, _err: File) -> Result<u32, String> {
            self.cwds.borrow_mut().push(wrapper.cwd.clone());
            // A pid that lives (the test runner's parent), so the next poll finds the step running.
            Ok(std::os::unix::process::parent_id())
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        cfg: Config,
        gate: GateCmd,
        store: Store,
        wt: PathBuf,
    }

    fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wts/clm-7");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(root.join("main")).unwrap();
        let mut cfg = config(vec![]);
        cfg.worktrees = root.join("wts");
        let gate = GateCmd {
            main: root.join("main"),
            worktrees: root.join("wts"),
            logs_dir: root.join("logs"),
            scratch_dir: root.join("scratch"),
            docs_timeout: Duration::from_secs(600),
            tests_timeout: Duration::from_secs(600),
            parent_env: vec![("PATH".to_string(), "/usr/bin".to_string())],
        };
        let store = Store::open(&root.join("t.db")).unwrap();
        Rig {
            _tmp: tmp,
            cfg,
            gate,
            store,
            wt,
        }
    }

    fn request<'a>(rig: &'a Rig, head: &'a str, now: i64) -> GateReq<'a> {
        GateReq {
            issue: "CLM-7",
            dir: &rig.wt,
            head,
            round: 1,
            port: 3107,
            database_url: "postgres://x/y",
            now,
            base: None,
        }
    }

    fn database(_: &str, _: u16) -> Result<String, String> {
        Ok("postgres://x/y".to_string())
    }

    #[test]
    fn a_dead_gate_is_restarted_from_the_issues_worktree_and_a_started_one_waits() {
        let rig = rig();
        let spawner = Recording {
            cwds: RefCell::default(),
        };
        let gates = HostGates {
            cfg: &rig.cfg,
            gate: &rig.gate,
            store: &rig.store,
            spawner: &spawner,
            heavy_limit: 2,
            database: &database,
        };
        let head = "c".repeat(40);
        // A lease that ran out with no exit file is dead.
        rig.store
            .begin_step(&Step {
                head: head.clone(),
                ..lease("CLM-7", 0, 50)
            })
            .unwrap();
        assert_eq!(gates.docs(&request(&rig, &head, 100)), GateState::Running);
        assert_eq!(
            *spawner.cwds.borrow(),
            vec![Some(rig.wt.clone())],
            "the restart runs in, and looks for the old step in, the worktree"
        );
        // Polled again within its lease it is running: nothing is started a second time.
        assert_eq!(gates.docs(&request(&rig, &head, 101)), GateState::Running);
        assert_eq!(spawner.cwds.borrow().len(), 1);
    }

    #[test]
    fn a_dead_gate_whose_process_cannot_be_shown_to_be_ours_is_unverified_and_nothing_starts() {
        let rig = rig();
        let spawner = Recording {
            cwds: RefCell::default(),
        };
        let gates = HostGates {
            cfg: &rig.cfg,
            gate: &rig.gate,
            store: &rig.store,
            spawner: &spawner,
            heavy_limit: 2,
            database: &database,
        };
        let head = "c".repeat(40);
        // The lease names Kiln's own process, which `bgstep::stop` never touches.
        rig.store
            .begin_step(&Step {
                head: head.clone(),
                ..lease("CLM-7", std::process::id(), 50)
            })
            .unwrap();
        assert!(matches!(
            gates.docs(&request(&rig, &head, 100)),
            GateState::Unverified(_)
        ));
        assert!(spawner.cwds.borrow().is_empty());
        assert!(
            rig.store.step("CLM-7", DOCS_STEP).unwrap().is_some(),
            "the lease stays for a person to look at"
        );
    }

    #[test]
    fn a_finished_gate_for_another_head_is_collected_and_run_again() {
        let rig = rig();
        let spawner = Recording {
            cwds: RefCell::default(),
        };
        let gates = HostGates {
            cfg: &rig.cfg,
            gate: &rig.gate,
            store: &rig.store,
            spawner: &spawner,
            heavy_limit: 2,
            database: &database,
        };
        let exit = rig.wt.with_file_name("old.exit");
        std::fs::write(&exit, "0\n").unwrap();
        std::fs::write(exit.with_extension("out"), "PASS\n").unwrap();
        rig.store
            .begin_step(&Step {
                head: "d".repeat(40),
                verdict_path: Some(exit.to_string_lossy().into_owned()),
                ..lease("CLM-7", 0, 10_000)
            })
            .unwrap();
        // The head moved on: the old verdict is not this head's.
        assert_eq!(
            gates.docs(&request(&rig, &"e".repeat(40), 100)),
            GateState::Running
        );
        assert_eq!(spawner.cwds.borrow().len(), 1);
        assert_eq!(
            rig.store.step("CLM-7", DOCS_STEP).unwrap().unwrap().head,
            "e".repeat(40)
        );
        // For the head it was run at, it is read.
        let same = "d".repeat(40);
        rig.store.finish_step("CLM-7", DOCS_STEP).unwrap();
        rig.store
            .begin_step(&Step {
                head: same.clone(),
                verdict_path: Some(exit.to_string_lossy().into_owned()),
                ..lease("CLM-7", 0, 10_000)
            })
            .unwrap();
        assert_eq!(
            gates.docs(&request(&rig, &same, 100)),
            GateState::Done {
                verdict: GateVerdict::Pass,
                report: "PASS\n".to_string()
            }
        );
    }

    #[test]
    fn the_host_gates_run_no_tests_gate_and_start_nothing() {
        let rig = rig();
        let spawner = Recording {
            cwds: RefCell::default(),
        };
        let gates = HostGates {
            cfg: &rig.cfg,
            gate: &rig.gate,
            store: &rig.store,
            spawner: &spawner,
            heavy_limit: 2,
            database: &database,
        };
        let head = "c".repeat(40);
        let gate = request(&rig, &head, 100);
        let req = TestsReq {
            gate: &gate,
            faults: "## Faults\n",
            proved: Some("abc123"),
        };
        assert!(matches!(gates.tests(&req), GateState::Error(_)));
        assert!(gates.full_report(&gate).is_err());
        assert!(spawner.cwds.borrow().is_empty());
        assert!(
            rig.store.step("CLM-7", "tests").unwrap().is_none(),
            "no lease either"
        );
        assert!(
            !rig.gate.scratch_dir.exists(),
            "and no faults file is written"
        );
    }

    fn issue_with_records() -> IssueText {
        let comment = |body: &str| Comment {
            id: "c".to_string(),
            author: "u".to_string(),
            body: body.to_string(),
            created_at: 1000,
        };
        IssueText {
            identifier: "CLM-7".to_string(),
            title: "Docs".to_string(),
            description: "Write it".to_string(),
            labels: vec![],
            comments: vec![
                comment("a person says hello"),
                comment("**Factory \u{b7} docs** `abc`\nthe implementer's notes"),
                comment("**Factory \u{b7} plan**\nthe plan"),
            ],
        }
    }

    #[test]
    fn a_station_is_never_shown_the_factorys_own_records_and_the_writer_is_shown_what_to_fix() {
        let text = issue_with_records();
        let dir = PathBuf::from("/w/clm-7");
        let brief = Brief {
            issue: &text,
            plan: "## Change\nx",
            flow: Flow::Docs,
            dir: &dir,
            head: "abc",
            port: 20007,
        };
        let block = writer_block(&brief, "main", Some("FAIL page a.md"));
        assert!(block.contains("a person says hello") && block.contains("## Change"));
        assert!(
            !block.contains("the implementer's notes") && !block.contains("the plan\n"),
            "{block}"
        );
        assert!(block.contains("Returned with these problems") && block.contains("FAIL page a.md"));
        assert!(
            block.contains("Base ref: origin/main")
                && block.contains("Head: abc")
                && block.contains("Worktree: /w/clm-7")
        );
        let first = writer_block(&brief, "main", None);
        assert!(!first.contains("Returned with"));
    }

    #[test]
    fn the_merge_station_is_a_writing_station_on_the_issues_worktree_that_exports_from_the_prs_head()
     {
        let key = IssueKey {
            repo: "o/r".to_string(),
            identifier: "CLM-7".to_string(),
        };
        let secrets = vec!["s3cret".to_string()];
        let dir = PathBuf::from("/w/clm-7");
        let head = "b".repeat(40);
        let job = merge_job(
            &key,
            "## Given\n\nMode: kiln\n",
            "the agent",
            &dir,
            &head,
            4096,
            &secrets,
        );
        assert_eq!(job.station, Station::Merge);
        assert_eq!(
            (job.issue_block, job.agent_file_text),
            ("## Given\n\nMode: kiln\n", "the agent")
        );
        assert_eq!(job.schema, Some(answers::MERGE_STATION_SCHEMA));
        assert_eq!(
            job.workspace,
            Some(dir.as_path()),
            "the issue's worktree is copied into the sandbox, never the source repo"
        );
        assert_eq!(
            (job.export_from.as_deref(), job.max_bundle_bytes),
            (Some(head.as_str()), 4096)
        );
        assert_eq!(job.secrets, &secrets[..]);
        assert!(job.files.is_empty());
    }

    #[test]
    fn the_tests_flows_capture_runs_each_new_rust_test_the_gate_report_names() {
        let report = "tests gate: PASS\n  new test: a::b::it_works\n  new test: street.spec.ts::draws > a street::chromium\n  new test: --help\n  new test: c::other\nfaults: x\n";
        let tests = new_rust_tests(Flow::Tests, report);
        assert_eq!(
            tests,
            [
                NewTest::Rust {
                    name: "a::b::it_works".into()
                },
                NewTest::Rust {
                    name: "c::other".into()
                }
            ]
        );
        // The docs flow has none, whatever the report says.
        assert!(new_rust_tests(Flow::Docs, report).is_empty());
        // The plan runs each of them exactly, after the gate report itself.
        let dir = tempfile::tempdir().unwrap();
        let plan = plan_capture(
            Flow::Tests,
            &[],
            &read_page_facts(dir.path(), &[]),
            &tests,
            20007,
            dir.path(),
        );
        let runs: Vec<&Vec<String>> = plan
            .captures
            .iter()
            .filter_map(|c| match c {
                evidence::Capture::Run { spec, .. } => Some(&spec.args),
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 2, "{:?}", plan.captures);
        assert_eq!(runs[0], &["test", "a::b::it_works", "--", "--exact"]);
    }

    #[test]
    fn a_merge_reply_that_is_a_stop_or_an_interrupt_is_carried_out_as_one() {
        let stop = Stop {
            phrase: STOP_LOGIN,
            detail: "Claude is not signed in".into(),
        };
        let r = merge_result(Reply {
            value: Err(Failure::Stop(stop.clone())),
            bundle: None,
        });
        assert_eq!((r.halt, r.answer.is_err()), (Some(Halt::Stop(stop)), true));
        let r = merge_result(Reply {
            value: Err(Failure::Failed(
                crate::sandbox::runner::INTERRUPTED_REASON.to_string(),
            )),
            bundle: None,
        });
        assert_eq!(r.halt, Some(Halt::Interrupted));
        let r = merge_result(Reply {
            value: Err(Failure::Failed("timed out".into())),
            bundle: None,
        });
        assert_eq!(r.halt, None);
    }

    #[test]
    fn a_merge_reply_is_the_validated_answer_or_the_reason_there_is_none() {
        let fixed = Reply {
            value: Ok(
                serde_json::json!({"outcome": "fixed", "commits": ["abc fix"], "reason": ""}),
            ),
            bundle: Some(vec![1, 2]),
        };
        let result = merge_result(fixed);
        assert_eq!(result.answer.unwrap().outcome, MergeOutcome::Fixed);
        assert_eq!(result.bundle, Some(vec![1, 2]));
        let stopped = merge_result(Reply {
            value: Err(Failure::Stop(Stop {
                phrase: STOP_LIMIT,
                detail: "the usage limit was reached".to_string(),
            })),
            bundle: None,
        });
        assert!(stopped.answer.unwrap_err().contains("usage limit"));
        let bad = merge_result(Reply {
            value: Ok(serde_json::json!({"outcome": "dance"})),
            bundle: None,
        });
        assert!(bad.answer.is_err());
        assert!(
            merge_result(Reply {
                value: Err(Failure::Failed("boom".to_string())),
                bundle: None
            })
            .answer
            .unwrap_err()
            .contains("boom")
        );
    }

    #[test]
    fn the_evidence_check_is_given_each_step_with_the_path_its_file_has_in_the_sandbox() {
        let text = issue_with_records();
        let dir = PathBuf::from("/w/clm-7");
        let brief = Brief {
            issue: &text,
            plan: "p",
            flow: Flow::Docs,
            dir: &dir,
            head: "abc",
            port: 20007,
        };
        let captured = Captured {
            dir: PathBuf::from("/s"),
            shots: vec![Shot {
                n: 1,
                caption: "The page".to_string(),
                file: "page-1.png".to_string(),
                text: None,
            }],
            skipped: vec!["website/x.css".to_string()],
        };
        let block = evidence_block(&brief, "main", &captured);
        assert!(
            block.contains("1. The page -> /tmp/evidence/page-1.png"),
            "{block}"
        );
        assert!(block.contains("not captured: website/x.css"));
    }
}
