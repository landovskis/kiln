//! The implement pass, docs flow: moves each working issue of the docs flow as far as it can go, one action at a time, and
//! writes what the `factory-implement` skill writes (records, labels, the push, the PR) in the same shapes.
//!
//! Everything the pass touches is behind a trait (`World`-like reads, `ImplementStations`, `WorkGit`, `Gates`, `Capturer`,
//! `Publisher`, `Preparer`), so the tests run a whole issue over fakes. The pass keeps nothing in memory between issues or
//! passes: each action starts from a fresh read of Linear, GitHub and the worktree (`next_step`), and every write is
//! preceded by a read of what it would write, so a pass killed at any write and run again repeats none of them.
//!
//! Order of an issue's writes (a hand-back writes its comment BEFORE its label: a pass killed between the two leaves an
//! issue that is not waiting, which the next pass meets the same hand-back on and finishes without a second comment):
//! push, then the `docs` record; the review record; the evidence (the files `evidence-<head>.json` first, then the
//! evidence branch), the PR, then the `**Factory · PR**` record.
//!
//! Read failures: an issue whose facts cannot be read is left exactly as it is (nothing posted, pushed or opened for it)
//! and the pass reports it (Review Focus 5). The other issues go on.
//!
//! Counters (`Store::implement_rounds`): `green` and `evidence` rounds are reset when their record is posted;
//! `merge-fix`, `merge-main` and `merge-rerun` live as long as the PR (the merge station keeps them), and a person's comment
//! later than the newest hand-back (a person's "continue") resets every counter of the issue once, remembered by that
//! comment's time in `implement_marks`. Without that reset, an issue handed back for exhausted rounds would be handed back
//! again by the first pass after the person lifted the label.

use kiln_core::station::Reply;
use std::cell::Cell;
use std::path::{Path, PathBuf};

use crate::implement::accept::OwnerInputs;
use crate::implement::answers::{EvidenceAnswer, EvidenceVerdict, ReviewVerdict, ReviewerAnswer, TestWriterAnswer, WalkthroughAnswer, WriterAnswer};
use crate::implement::code_answers::{ImplementAnswer, RedAnswer};
use crate::implement::import_check::Mode;
use crate::implement::pr_text::{PrInput, ProofItem, Release, RiskLevel, evidence_url};
use crate::implement::rules::{RoundK, Step, issue_flow, latest_plan, latest_review, next_step, review_round};
use crate::implement::text::{self as implement_text, Finding};
use crate::sandbox::runner::budget_hand_back;
use crate::sandbox::runner_provision::FETCH_REFUSED;
use kiln_core::claude::{redact, redact_except};
use kiln_core::facts::{IssueFacts, RawIssue};
use kiln_core::record::{Flow, RecordKind, Verdict, parse_record};
use kiln_core::trust::Trust;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::gates::cmd::{GateVerdict, needs_setup};
use crate::gates::cmd_accept::AcceptGates;
use crate::git::write::{Found, PrError, PrRef, PrWrite, PushOutcome};
use crate::implement::import::{ImportCtx, ImportRefusal, Imported};
use crate::implement::workspace::{WorkIssue, Workspace, WorkspaceProblem};
use crate::intake::plan_approval::{self, Approval};
use crate::intake::queue::OpenPrs;
use crate::linear::projects::{Projects, Scope};
use crate::linear::write::{IssueCreator, IssueWriter};
use crate::merge::integrate::pr_number_of;
use crate::merge::station::PrepOutcome;
use crate::shared::handback::enter_handed_back;
use crate::shared::source::{BranchPrs, GitSource, IssueReader, IssueSource, IssueText, PrSource, to_facts};
use crate::store::Store;
use kiln_core::faults::FaultsCheck;
use kiln_core::task::Stop;
use to_review::ReviewReads;

/// Actions one issue gets in one pass; each is a station, a gate poll or a write, followed by a fresh read.
const MAX_ACTIONS: usize = 16;
/// The most characters of external text (a gate report, a gap list) a hand-back carries.
const SHOWN: usize = 6000;
/// The author of the station-less hand-back's header.
const STATION: &str = "implement";
/// A factory record's first words.
const RECORD_START: &str = "**Factory \u{b7} ";

/// Round counters of `implement_rounds`.
pub const GREEN: &str = "green";
pub const EVIDENCE: &str = "evidence";
const SITE_SETUP: &str = "site-setup";
const NO_VERDICT: &str = "gate-noverdict";
/// Tests flow: the gate failures of a new test that catches no fault (the writer once, then the planner once, then a person).
const NOCATCH: &str = "tests-nocatch";
/// Code flow: the failing red gates sent back to the test-writer (`rounds.red`).
pub const RED: &str = "red";
/// Code flow: the product owner's rejections (`rounds.accept`); a third one is deferred to a person.
pub const ACCEPT: &str = "accept";
/// Code flow: green gate failures that say a test or a guarded file changed since the red commit (sent back once, then handed back).
pub const GREEN_GUARDED: &str = "green-guarded";
/// The runs of an issue's station that were `Reply::Wasted`, one after the other (the stations `ask` runs). An answer ends the row; at
/// `WASTED_RUNS` the issue is handed back, as each run costs what a good one does and every pass would start another.
const STATION_WASTED: &str = "station-wasted";
pub(crate) const WASTED_RUNS: u32 = 3;
/// Every counter a person's "continue" resets (the merge station's included).
const COUNTERS: [&str; 13] =
    [GREEN, EVIDENCE, SITE_SETUP, NO_VERDICT, NOCATCH, RED, ACCEPT, GREEN_GUARDED, STATION_WASTED, "merge-fix", "merge-main", "merge-rerun", "merge-wait"];

// ------------------------------------------------------------------------------------------------------- the seams

/// A writing station's validated answer and the bundle of its commits (unchecked bytes: the import judges them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written<A> {
    pub answer: A,
    pub bundle: Option<Vec<u8>>,
}

/// What every station of an issue is shown.
pub struct Brief<'a> {
    pub issue: &'a IssueText,
    /// The plan record's comment body.
    pub plan: &'a str,
    pub flow: Flow,
    /// The issue's worktree on the host (a station gets its own clone, never this path).
    pub dir: &'a Path,
    pub head: &'a str,
    /// The issue's port (`E2E_PORT`): a provisioned station's sandbox serves the app on it.
    pub port: u16,
}

/// What the product owner's station left: its reply as the validator read it (saved unedited as the verdict file) and the files of its
/// scratch folder: plain `.png` and `.cjs` names with their bytes. Data only: nothing here is ever run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerRun {
    pub raw: String,
    pub files: Vec<(String, Vec<u8>)>,
}

/// A captured step of the evidence, as the evidence-check station and the PR see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shot {
    pub n: u32,
    pub caption: String,
    /// The file's name inside the evidence folder (flat).
    pub file: String,
    /// What a text step holds, for the PR's code block.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub dir: PathBuf,
    pub shots: Vec<Shot>,
    /// Changed paths left out as not evidence-bearing.
    pub skipped: Vec<String>,
}

pub trait ImplementStations {
    /// The docs flow's writer. `problems` is the failed gate's report or the review's findings, `None` on the first round.
    fn writer(&self, brief: &Brief, problems: Option<&str>) -> Reply<Written<WriterAnswer>>;
    /// Reads the head against the plan: `report` is the gate's report.
    fn reviewer(&self, brief: &Brief, k: u32, report: &str) -> Reply<ReviewerAnswer>;
    fn evidence_check(&self, brief: &Brief, captured: &Captured) -> Reply<EvidenceAnswer>;
    /// The pull request walkthrough: reads the diff, the plan and the issue and writes the guided walkthrough the PR gets before
    /// the work item moves to review. Read-only: no bundle. `k` is the attempt.
    fn walkthrough(&self, brief: &Brief, k: u32) -> Reply<WalkthroughAnswer>;
    /// The tests flow's test-writer. The pass hands it a `brief` whose plan is cut of its `## Faults` and whose issue text holds
    /// none of the factory's records; `brief_report` is the tests gate's brief report and `findings` the review's, either may
    /// be empty. It is never given the faults or the full report.
    fn test_writer(&self, brief: &Brief, brief_report: &str, findings: &str) -> Reply<Written<TestWriterAnswer>>;
    /// The planner, asked to replace the plan's `## Faults` once: `brief.plan` is the whole plan and `full_report` the tests
    /// gate's full report. Answers the plan text (or `QUESTION: ...`).
    fn replan(&self, brief: &Brief, full_report: &str) -> Reply<String>;
    /// The code flow's red test-writer: writes the failing tests and their stubs as the red commit (`Factory-Red: <key>`).
    /// `problems` is the red gate's report, `None` on the first round.
    fn red_test_writer(&self, brief: &Brief, problems: Option<&str>) -> Reply<Written<RedAnswer>>;
    /// The code flow's implementer (green): fills in the red commit's stubs. `problems` is the green gate's report or the round's
    /// findings (the review's, the evidence's gaps or a rejection's), `None` on the first round.
    fn implement(&self, brief: &Brief, red: &RedCtx, problems: Option<&str>) -> Reply<Written<ImplementAnswer>>;
    /// The code flow's product owner (`factory-accept` step 6): runs the app built from `head` in a sandbox, on `port`, and writes
    /// into `scratch`, a NEW folder inside that sandbox. `dir` is the issue's worktree. It is given `inputs` and nothing else.
    fn product_owner(&self, inputs: &OwnerInputs, head: &str, port: u16, scratch: &Path, dir: &Path) -> Reply<OwnerRun>;
}

/// What the implementer is given of the red step: the red commit and the red gate's report on it.
pub struct RedCtx<'a> {
    pub sha: &'a str,
    pub report: &'a str,
}

/// The issue's worktree and what comes out of a station's bundle.
pub trait WorkGit {
    fn ensure_workspace(&self, issue: &WorkIssue, now: i64) -> Result<Workspace, WorkspaceProblem>;
    /// Runs the pre-implement hooks (`.kiln/hooks/pre-implement.d` of the main checkout) in the issue's workspace. An error is the
    /// reason the issue is not worked this pass.
    fn pre_implement(&self, issue: &WorkIssue, dir: &Path) -> Result<(), String>;
    /// Owes the workspace's setup again (a gate found the site not set up).
    fn owe_setup(&self, issue: &WorkIssue, dir: &Path) -> Result<(), String>;
    fn import(&self, dir: &Path, mode: Mode, bundle: &[u8], expect_head: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal>;
    /// Keeps the commits of an implementer that disputed a test at the ref `name`, off the branch, after the checks of a green import.
    fn keep_disputed(&self, dir: &Path, bundle: &[u8], expect_head: &str, ctx: &ImportCtx, name: &str) -> Result<Vec<String>, ImportRefusal>;
    /// Keeps `sha`, a head the tests gate proved, reachable by a ref of the issue's own (`refs/kiln/proved/<issue>`). A rebase leaves
    /// that head on no branch, and a gate sandbox's clone has only what a ref reaches: without it `--proved` names no commit there.
    fn keep_proved(&self, dir: &Path, issue: &str, sha: &str) -> Result<(), String>;
    /// The paths the branch changes against `origin/<base>` that exist at the head: a deleted path is not in it.
    fn changed_files(&self, dir: &Path) -> Result<Vec<String>, String>;
    /// The last commit of the branch (after `origin/<base>`) whose message has the line `Factory-Red: <key>`: the red commit as it is
    /// after any rebase. `None` when the history has none.
    fn last_red_commit(&self, dir: &Path, key: &str) -> Option<String>;
    /// `git merge-base HEAD origin/<base>` of the worktree (the accept-scope gate's `--base`).
    fn merge_base(&self, dir: &Path) -> Result<String, String>;
    /// Whether `ancestor` is `descendant` or in its history. Fails closed: a commit that cannot be found, or a git that fails, is
    /// `false`, so that "cannot tell" is never read as "kept".
    fn is_ancestor(&self, dir: &Path, ancestor: &str, descendant: &str) -> bool;
}

/// A gate's state this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateState {
    Running,
    /// The heavy steps are at their limit: nothing was started.
    Busy,
    Done {
        verdict: GateVerdict,
        report: String,
    },
    /// A dead step whose process cannot be shown to be Kiln's own: a person looks.
    Unverified(String),
    Error(String),
}

pub struct GateReq<'a> {
    pub issue: &'a str,
    pub dir: &'a Path,
    pub head: &'a str,
    pub round: u32,
    pub port: u16,
    /// The issue's database, always given: a gate never inherits Kiln's own.
    pub database_url: &'a str,
    pub now: i64,
    /// The revision the gate judges the branch's new tests from, when it is not the commit the branch started from: a rejection round's red gate judges
    /// the tests added since the last head the gates passed (`factory-build` **A rejection round**).
    pub base: Option<&'a str>,
}

/// The tests gate's request: the docs gate's, the plan's `## Faults` section and the head the proof was last made at.
pub struct TestsReq<'a> {
    pub gate: &'a GateReq<'a>,
    /// The plan's `## Faults` section. It goes to the gate (a host process), never to a station.
    pub faults: &'a str,
    /// `--proved`: the head of the newest `tests` record that was made under these faults.
    pub proved: Option<&'a str>,
}

/// The green gate's request: the red gate's, and the red commit it is run against (`--red`).
pub struct GreenReq<'a> {
    pub gate: &'a GateReq<'a>,
    pub red_sha: &'a str,
}

pub trait Gates {
    fn database_url(&self, issue: &str, port: u16) -> Result<String, String>;
    /// Starts, finds or collects the docs gate for the head. The finished step's lease stays until `release`.
    fn docs(&self, req: &GateReq) -> GateState;
    /// The red gate (the code flow's failing tests), as `docs` but in the gate sandbox. `req.database_url` is ignored.
    fn red(&self, req: &GateReq) -> GateState;
    /// The green gate, as `red`, against `red_sha`.
    fn green(&self, req: &GreenReq) -> GateState;
    /// The tests gate, as `docs`. A `Done` report is the gate's BRIEF report (no fault named); the full one is `full_report`.
    fn tests(&self, req: &TestsReq) -> GateState;
    /// The full report of the tests gate's run for this head, kept under the scratch folder, never the logs.
    fn full_report(&self, req: &GateReq) -> Result<String, String>;
    /// Collects a finished step (frees its heavy slot).
    fn release(&self, issue: &str, step: &str);
    /// Stops every step whose lease ran out, before its lease is deleted. Answers what could not be stopped.
    fn sweep(&self, now: i64) -> Vec<String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// Heavy steps are at their limit: try again next pass.
    Busy,
    /// The evidence cannot be had, and why.
    Gap(String),
}

pub struct CaptureReq<'a> {
    pub issue: &'a str,
    pub dir: &'a Path,
    pub head: &'a str,
    pub port: u16,
    pub flow: Flow,
    /// Changed paths that exist at the head.
    pub changed: &'a [String],
    pub gate_report: &'a str,
    pub database_url: &'a str,
    pub now: i64,
}

pub trait Capturer {
    fn capture(&self, req: &CaptureReq) -> Result<Captured, CaptureError>;
}

/// What the pass does as the GitHub App.
pub trait Publisher {
    /// The head the branch has on origin (after a fetch); `None` when it is not there.
    fn remote_head(&self, dir: &Path, branch: &str) -> Result<Option<String>, String>;
    fn push_branch(&self, dir: &Path, branch: &str) -> PushOutcome;
    fn publish_evidence(&self, key: &str, head: &str, folder: &Path, names: &[String]) -> Result<Vec<String>, String>;
    /// The acceptance screenshots `names` of `folder`, under `accept-<k>/` next to the evidence of `head`.
    fn publish_accept(&self, key: &str, head: &str, k: u32, folder: &Path, names: &[String]) -> Result<Vec<String>, String>;
    fn find_pr(&self, branch: &str) -> Result<Found, PrError>;
    fn open_or_edit_pr(&self, branch: &str, what: &str, input: &PrInput) -> Result<PrWrite, PrError>;
    fn edit_pr(&self, number: u64, input: &PrInput) -> Result<(), PrError>;
    /// Sets (`Some`) or removes (`None`) the PR body's `### Product owner` block and changes nothing else of the body.
    fn set_owner_block(&self, number: u64, block: Option<&str>) -> Result<(), PrError>;
    /// Posts `body` as a comment on the PR `pr`, as the App.
    fn post_pr_comment(&self, pr: u64, body: &str) -> Result<(), String>;
}

pub struct PrepareReq<'a> {
    pub issue: &'a str,
    pub flow: Flow,
    pub pr: u64,
    pub dir: &'a Path,
    pub branch: &'a str,
    /// Minutes since this PR head was first prepared (`ci::judge_ci`'s patience).
    pub minutes_waited: u32,
    /// The issue's port, for the project's own checks of a fix.
    pub port: u16,
    /// The plan's `## Faults` section (tests flow): the project's checks of a fix run the tests gate with it. `None` for the docs
    /// flow, and for a plan that has none.
    pub faults: Option<String>,
}

/// The merge station's pass over one PR (`merge::station::prepare_pr` with its real parts).
pub trait Preparer {
    fn prepare(&self, req: &PrepareReq) -> PrepOutcome;
}

pub struct ImplementEnv<'a> {
    pub cfg: &'a Config,
    /// Tells the person a hand-back waits for; `None` when the loop notifies no one.
    pub notify: Option<&'a crate::notify::NotifyEnv<'a>>,
    pub trust: &'a Trust,
    pub issues: &'a dyn IssueSource,
    pub reader: &'a dyn IssueReader,
    pub prs: &'a dyn PrSource,
    pub worktrees: &'a dyn GitSource,
    pub writer: &'a dyn IssueWriter,
    /// The work item's state history, read for the approval of a new plan before its worktree is made.
    pub history: &'a dyn kiln_core::tracker::WorkItemHistory,
    /// Who Kiln itself is in the tracker: its own moves are never a person's approval.
    pub identity: &'a dyn kiln_core::tracker::OwnIdentity,
    /// Files the bugs the tests flow finds (task 19).
    pub creator: &'a dyn IssueCreator,
    pub stations: &'a dyn ImplementStations,
    /// Checks a revised `## Faults` before it is posted (`gate.py faults`).
    pub faults: &'a dyn FaultsCheck,
    pub git: &'a dyn WorkGit,
    pub pubr: &'a dyn Publisher,
    pub gates: &'a dyn Gates,
    pub capture: &'a dyn Capturer,
    pub prepare: &'a dyn Preparer,
    /// The fresh reads of the step-0 checks before an issue moves to review.
    pub accept: &'a dyn ReviewReads,
    /// The acceptance station's two host gates and the past-conflict check.
    pub accept_gates: &'a dyn AcceptGates,
    pub open_prs: &'a dyn OpenPrs,
    pub store: &'a Store,
    /// Seconds since the Unix epoch.
    pub now: &'a dyn Fn() -> i64,
    /// Whether the person asked the pass to stop; asked between issues and before each irreversible step.
    pub interrupted: &'a dyn Fn() -> bool,
    pub secrets: &'a [String],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImplementOpts {
    pub dry_run: bool,
    /// Only the issues of the project with this Linear project id.
    pub project: Option<String>,
    /// Only this issue (its identifier, in either case).
    pub issue: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImplementReport {
    /// Issues that moved at least one step.
    pub advanced: u32,
    pub handed_back: u32,
    pub waiting: u32,
    /// Why the pass cut itself short on Claude (a fixed phrase), when it did.
    pub stopped: Option<String>,
    pub lines: Vec<String>,
    /// What went wrong; the pass exits 1 when there is any.
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------------------------------------- results

/// How one action ended.
enum Next {
    /// Done; read again and go on.
    Again(String),
    /// Done, and the issue is in review: nothing more is read for it this pass.
    Moved(String),
    End(End),
}

enum End {
    Waiting(String),
    HandedBack(String),
    Skipped(String),
    /// Nothing was written for it; the pass reports it.
    Failed(String),
    Stop(Stop),
}

fn failed<T>(why: impl Into<String>) -> Result<T, End> {
    Err(End::Failed(why.into()))
}

fn shown(text: &str) -> String {
    text.chars().take(SHOWN).collect()
}

// -------------------------------------------------------------------------------------------------------- the pass

/// implement once as the loops run it: the pass, then the notifications it could not send, as errors of its report.
pub fn implement_once(env: &ImplementEnv, opts: &ImplementOpts) -> ImplementReport {
    let mut report = implement_once_run(env, opts);
    report.errors.extend(crate::notify::take_failures(env.notify));
    report
}

/// One pass: the working issues of the docs flow, each as far as it goes. `opts.dry_run` reads and says what it would do.
fn implement_once_run(env: &ImplementEnv, opts: &ImplementOpts) -> ImplementReport {
    let mut report = ImplementReport::default();
    let implement = match env.cfg.implement() {
        Ok(implement) => implement,
        Err(problems) => {
            report.errors.push(format!("[implement] does not load: {}", problems.join("; ")));
            return report;
        }
    };
    // The merge station reads Sonar for the head; without it a PR could be ready on CI alone. The loop refuses.
    if !opts.dry_run && implement.sonar.is_none() {
        report.errors.push("[implement.sonar] is required while the implement loop is enabled: the pass refuses, nothing was read or written".to_string());
        return report;
    }
    if !opts.dry_run {
        // A lease that ran out is stopped before it is deleted; a process that cannot be shown to be ours is reported.
        report.errors.extend(env.gates.sweep((env.now)()).into_iter().map(|why| format!("a step that ran out could not be stopped: {why}")));
    }
    let mut issues = match working_items(env, opts) {
        Ok(issues) => issues,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };
    issues.sort_by_key(|i| crate::implement::workspace::issue_number(&i.key.identifier).unwrap_or(u32::MAX));
    let cap = env.cfg.caps_in_flight.max(1);
    let mut taken = 0;
    for raw in issues {
        if (env.interrupted)() || report.stopped.is_some() {
            break;
        }
        if taken >= cap {
            break;
        }
        let id = raw.key.identifier.clone();
        if opts.dry_run {
            match dry_line(env, &raw) {
                Ok(Some(line)) => {
                    taken += 1;
                    report.lines.push(line);
                }
                Ok(None) => {}
                Err(e) => report.errors.push(e),
            }
            continue;
        }
        let (end, actions) = work_issue(env, &raw);
        let touched = !actions.is_empty();
        if !matches!(end, End::Skipped(_)) || touched {
            taken += 1;
        }
        if touched {
            report.advanced += 1;
        }
        for action in actions {
            report.lines.push(format!("{id}: {action}"));
        }
        match end {
            End::Waiting(why) => {
                report.waiting += 1;
                report.lines.push(format!("{id}: waiting: {why}"));
            }
            End::HandedBack(why) => {
                report.handed_back += 1;
                report.lines.push(format!("{id}: handed back: {why}"));
            }
            End::Skipped(why) if touched => report.lines.push(format!("{id}: {why}")),
            End::Skipped(_) => {}
            End::Failed(why) => report.errors.push(format!("{id}: {why}")),
            End::Stop(stop) => {
                report.errors.push(format!("{id}: {}; nothing more was written, and the pass stops", stop.detail));
                report.stopped = Some(stop.phrase.to_string());
            }
        }
    }
    report
}

/// The working issues of every configured project's team that a configured project holds, and that the pass's restriction
/// (`opts.project`, `opts.issue`) admits. This is the pass's only candidate list: the start-up sweep of the gates and each
/// issue's own steps do not depend on it.
fn working_items(env: &ImplementEnv, opts: &ImplementOpts) -> Result<Vec<RawIssue>, String> {
    let routes = Projects::new(env.cfg);
    let scope = Scope::new(env.cfg, opts.project.as_deref(), opts.issue.as_deref());
    let mut teams: Vec<&str> = Vec::new();
    for project in &env.cfg.projects {
        if !teams.contains(&project.team.as_str()) {
            teams.push(&project.team);
        }
    }
    let now = (env.now)();
    let mut found = Vec::new();
    for team in teams {
        let states = [env.cfg.place.working.clone()];
        let raws =
            env.issues.work_items_for_team(team, &states, &env.cfg.done_state, now).map_err(|e| format!("the issues of {team} could not be read: {e}"))?;
        found.extend(raws.into_iter().filter(|raw| {
            raw.state == env.cfg.place.working
                && routes.route(raw.project_id.as_deref()).is_some()
                && scope.admits(&raw.key.identifier, raw.project_id.as_deref())
                && crate::linear::plan_routing::takes(env.cfg, raw)
        }));
    }
    Ok(found)
}

/// What a dry run says of one issue; `None` for one the loop does not own.
fn dry_line(env: &ImplementEnv, raw: &RawIssue) -> Result<Option<String>, String> {
    let (facts, _) = read_facts(env, raw)?;
    let id = &raw.key.identifier;
    let flow = issue_flow(&facts, env.trust);
    Ok(next_step(&facts, &env.cfg.place, env.trust).map(|step| format!("{id}: would {}", describe(step, flow))))
}

fn describe(step: Step, flow: Flow) -> String {
    let (writer, gate) = if flow == Flow::Tests { ("test-writer", "tests") } else { ("writer", "docs") };
    match step {
        Step::CreateWorkspace => "make the workspace".to_string(),
        Step::Build { findings: false } => format!("run the {writer}"),
        Step::Build { findings: true } => format!("send the review's findings to the {writer}"),
        Step::Gate => format!("run the {gate} gate"),
        Step::Review => "run the reviewer".to_string(),
        Step::Evidence | Step::OpenOrEditPr => "capture the evidence and open or edit the PR".to_string(),
        Step::Prepare => "prepare the PR with the merge station".to_string(),
        Step::Skip(why) => format!("leave it ({why})"),
        Step::HandBack(why) => format!("hand it back ({why})"),
        Step::RedBuild => "write the red tests".to_string(),
        Step::RedGate => "run the red gate".to_string(),
        Step::ImplementBuild { findings: false } => "run the implementer".to_string(),
        Step::ImplementBuild { findings: true } => "send the review's findings to the implementer".to_string(),
        Step::GreenGate => "run the green gate".to_string(),
        Step::Rejection { k } => format!("build the fixes of rejection {k}"),
    }
}

/// Reads the issue, its PR and its worktree afresh; any failure is the issue's alone (nothing is written for it).
fn read_facts(env: &ImplementEnv, raw: &RawIssue) -> Result<(IssueFacts, IssueText), String> {
    let id = &raw.key.identifier;
    let text = env.reader.work_item(id).map_err(|e| format!("{id} could not be read from Linear: {e}"))?;
    let BranchPrs { pr, merged } = env.prs.prs_for_branch(&raw.branch).map_err(|e| format!("the PR of {id} could not be read: {e}"))?;
    let wt = env.worktrees.worktree(id).map_err(|e| format!("the worktree of {id} could not be read: {e}"))?;
    let fresh = RawIssue { labels: text.labels.clone(), comments: text.comments.clone(), ..raw.clone() };
    Ok((to_facts(&fresh, pr, merged, wt), text))
}

fn work_issue(env: &ImplementEnv, raw: &RawIssue) -> (End, Vec<String>) {
    let mut actions = Vec::new();
    // Whether the pre-implement hooks have run for this issue in this pass: they run once, before its first step that has a workspace.
    let hooked = Cell::new(false);
    for round in 0..MAX_ACTIONS {
        if (env.interrupted)() {
            return (End::Waiting("the pass was interrupted".to_string()), actions);
        }
        let (facts, text) = match read_facts(env, raw) {
            Ok(read) => read,
            Err(why) => return (End::Failed(why), actions),
        };
        if round == 0
            && let Err(why) = continue_check(env, &facts, &text)
        {
            return (End::Failed(why), actions);
        }
        let Some(step) = next_step(&facts, &env.cfg.place, env.trust) else {
            return (End::Skipped("not the implement loop's".to_string()), actions);
        };
        let flow = issue_flow(&facts, env.trust);
        // A `tests` record that is older than the newest plan was made under other faults: the gate runs again.
        let step =
            if flow == Flow::Tests && matches!(step, Step::Review | Step::Evidence | Step::OpenOrEditPr | Step::Prepare) && tests_flow::stale(env, &facts) {
                Step::Gate
            } else {
                step
            };
        match act(env, raw, &facts, &text, step, flow, &hooked) {
            Next::Again(what) => actions.push(what),
            Next::Moved(what) => {
                actions.push(what);
                return (End::Skipped("the issue is in review".to_string()), actions);
            }
            Next::End(end) => return (end, actions),
        }
    }
    (End::Waiting(format!("{MAX_ACTIONS} actions in one pass; the next pass goes on")), actions)
}

/// A "continue" is a plain comment of an allowed author (the person who runs the factory, who may share Kiln's own account):
/// not a factory record, which Kiln itself writes, and not a stranger's word, which lifts no bound.
fn is_continue(env: &ImplementEnv, c: &kiln_core::record::Comment) -> bool {
    env.cfg.allowed_authors.contains(&c.author) && parse_record(c).is_none() && !c.body.trim_start().starts_with(RECORD_START)
}

/// A person's comment later than the newest hand-back is a "continue" (see `is_continue`): every counter of the issue starts again, once per such
/// comment. The counters of the merge station live as long as the PR, so without this an issue handed back for them could never
/// be taken up again.
fn continue_check(env: &ImplementEnv, facts: &IssueFacts, text: &IssueText) -> Result<(), String> {
    let id = &facts.key.identifier;
    let Some(handed) = facts.records.iter().filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::HandedBack { .. })).map(|r| r.created_at).max()
    else {
        return Ok(());
    };
    let Some(person) = text.comments.iter().filter(|c| c.created_at > handed && is_continue(env, c)).map(|c| c.created_at).max() else {
        return Ok(());
    };
    let seen = env.store.mark(id, "continued").map_err(|e| e.to_string())?;
    if seen.is_none_or(|at| person > at) {
        for kind in COUNTERS {
            env.store.reset_round(id, kind).map_err(|e| e.to_string())?;
        }
        env.store.set_mark(id, "continued", person).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn act(env: &ImplementEnv, raw: &RawIssue, facts: &IssueFacts, text: &IssueText, step: Step, flow: Flow, hooked: &Cell<bool>) -> Next {
    match act_inner(env, raw, facts, text, step, flow, hooked) {
        Ok(next) => next,
        Err(end) => Next::End(end),
    }
}

/// What one action works with.
struct Ctx<'a> {
    id: &'a str,
    raw: &'a RawIssue,
    facts: &'a IssueFacts,
    text: &'a IssueText,
    plan: String,
    ws: Workspace,
    head: String,
    work: WorkIssue,
    flow: Flow,
}

impl Ctx<'_> {
    fn brief(&self) -> Brief<'_> {
        Brief { issue: self.text, plan: &self.plan, flow: self.flow, dir: &self.ws.dir, head: &self.head, port: self.ws.port }
    }

    /// The name of the flow's gate: its lease's step name and its words.
    fn gate_name(&self) -> &'static str {
        if self.flow == Flow::Tests { "tests" } else { "docs" }
    }
}

fn act_inner(env: &ImplementEnv, raw: &RawIssue, facts: &IssueFacts, text: &IssueText, step: Step, flow: Flow, hooked: &Cell<bool>) -> Result<Next, End> {
    let id = raw.key.identifier.as_str();
    match step {
        Step::Skip(why) => return Err(End::Skipped(why.to_string())),
        Step::HandBack(why) => {
            return hand_back(env, id, &env.cfg.needs_review_label, None, why).map(|()| Next::End(End::HandedBack(why.to_string())));
        }
        _ => {}
    }
    // The worktree is the first irreversible step: a new plan is checked for a person's approval before it is made.
    if step == Step::CreateWorkspace {
        plan_gate(env, id, facts)?;
    }
    let work = WorkIssue { key: id.to_string(), branch: raw.branch.clone(), flow };
    let ws = match env.git.ensure_workspace(&work, (env.now)()) {
        Ok(ws) => ws,
        Err(WorkspaceProblem::HandBack(why)) => {
            return hand_back(env, id, &env.cfg.needs_review_label, None, &why).map(|()| Next::End(End::HandedBack(why)));
        }
        Err(WorkspaceProblem::Busy) => {
            return Err(End::Waiting("the heavy steps are at their limit; the workspace is set up next pass".to_string()));
        }
        Err(WorkspaceProblem::Error(why)) => return failed(why),
    };
    if step == Step::CreateWorkspace {
        return Ok(Next::Again(format!("workspace ready at {}", ws.dir.display())));
    }
    if !hooked.get() {
        env.git.pre_implement(&work, &ws.dir).or_else(failed)?;
        hooked.set(true);
    }
    let Some(head) = facts.worktree.as_ref().map(|w| w.head.clone()) else {
        return failed("the worktree has no head");
    };
    let plan = plan_body(facts, text, env.trust).ok_or_else(|| End::Failed("the plan record's comment cannot be found".to_string()))?;
    // The tests flow plans an issue again once it is built (`tests_flow::replan`), and that plan is a new one: it needs a person's
    // approval before anything runs under it, as the first did before the worktree was made.
    if flow == Flow::Tests {
        plan_gate(env, id, facts)?;
    }
    let cx = Ctx { id, raw, facts, text, plan, ws, head, work, flow };
    // A finished gate that nobody needs any more frees its heavy slot. The gate step and Prepare keep theirs: the first collects
    // its own, and Prepare may be driving one (the merge station's project checks of a fix, or the recheck after a rebase) that
    // runs until a later pass reads it.
    if !matches!(step, Step::Gate | Step::Prepare) {
        env.gates.release(id, cx.gate_name());
    }
    // The code flow's steps are its own: none of the docs or tests flows' stations runs for a code issue.
    if flow == Flow::Code {
        return code_flow::act_code(env, &cx, step);
    }
    match step {
        Step::Build { findings } => {
            let problems = if findings { Some(findings_text(env, &cx)?) } else { None };
            if flow == Flow::Tests {
                let back = problems.as_deref().map_or(tests_flow::Back::Nothing, tests_flow::Back::Findings);
                return tests_flow::build_tests(env, &cx, back);
            }
            build(env, &cx, problems.as_deref())
        }
        Step::Gate => gate(env, &cx),
        Step::Review => review(env, &cx),
        Step::Evidence | Step::OpenOrEditPr => evidence(env, &cx),
        Step::Prepare => prepare(env, &cx),
        Step::RedBuild | Step::RedGate | Step::ImplementBuild { .. } | Step::GreenGate | Step::Rejection { .. } => {
            Err(End::Failed("a code-flow step reached a station of another flow".to_string()))
        }
        Step::CreateWorkspace | Step::Skip(_) | Step::HandBack(_) => unreachable!("handled above"),
    }
}

/// Lets the issue's worktree be made only when its plan needs no approval or a trusted person has approved it. An issue
/// whose plan waits is moved to Plan Review (and the person told) and ends the pass waiting; one whose history cannot be
/// read, or whose approval cannot be asked for, builds nothing and fails with the reason.
///
/// It runs at the creation of the worktree (`CreateWorkspace`) and, for the tests flow, which plans an issue again after it
/// was built, at every later step: the newest plan is the one that has to be approved.
fn plan_gate(env: &ImplementEnv, id: &str, facts: &IssueFacts) -> Result<(), End> {
    let plan_cfg = env.cfg.plan.as_ref().map_err(|problems| End::Failed(format!("the [plan] section has problems: {}", problems.join("; "))))?;
    let Some(record) = latest_plan(facts, env.trust) else {
        return Ok(());
    };
    let trusted = |who: &str| env.trust.allows(who);
    let (review, working) = (env.cfg.place.plan_review.as_deref().unwrap_or_default(), env.cfg.place.working.as_str());
    let decide = |events: &[kiln_core::history::HistoryEvent]| {
        plan_approval::decide(record.created_at, plan_cfg.require_approval_from, events, review, working, &trusted)
    };
    // With no events the rule answers `NotRequired` exactly when the plan needs no approval: nothing is read for such a plan.
    let approval = match decide(&[]) {
        Approval::NotRequired => Approval::NotRequired,
        _ if review.is_empty() => {
            return failed(format!("{id}: its plan needs a person's approval, but linear.states.planReview is not configured"));
        }
        _ => match env.history.history(id) {
            Ok(events) => match decide(&events) {
                // Kiln acts as a user the history cannot tell from a person: its own moves approve nothing.
                Approval::Approved { by } => match env.identity.own_user_id() {
                    Ok(own) if own == by => Approval::Waiting,
                    Ok(_) => Approval::Approved { by },
                    Err(e) => Approval::Unreadable(format!("{id}: Kiln's own user could not be read, so its plan's approval is unknown: {e}")),
                },
                other => other,
            },
            Err(e) => Approval::Unreadable(format!("{id}: its history could not be read, so its plan's approval is unknown: {e}")),
        },
    };
    match approval {
        Approval::NotRequired | Approval::Approved { .. } => Ok(()),
        Approval::Unreadable(why) => failed(why),
        Approval::Waiting => {
            if facts.state != review {
                env.writer.set_state(id, review).map_err(|e| End::Failed(format!("{id}: the issue could not be moved to {review}: {e}")))?;
                env.notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::Plan)).map_err(End::Failed)?;
            }
            Err(End::Waiting(format!("its plan waits for a person's approval in {review}")))
        }
    }
}

fn plan_body(facts: &IssueFacts, text: &IssueText, trust: &Trust) -> Option<String> {
    let record = latest_plan(facts, trust)?;
    text.comments.iter().find(|c| c.id == record.comment_id).map(|c| c.body.clone())
}

// ----------------------------------------------------------------------------------------------------- hand-backs

/// A person decides: the comment first, then the label, then the move to Handed Back (when configured), so that a pass killed between the two finds the same hand-back as the
/// newest comment next time and only adds the label. The issue is read again first. Text is redacted.
fn hand_back(env: &ImplementEnv, id: &str, label: &str, round: Option<u32>, text: &str) -> Result<(), End> {
    let text = redact(&shown(text), env.secrets);
    let body = implement_text::handed_back_implement(STATION, round, &text);
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let asked = now
        .comments
        .iter()
        .filter_map(|c| parse_record(c).map(|r| (r, c)))
        .filter(|(r, _)| env.trust.counts(r) && matches!(r.kind, RecordKind::HandedBack { .. }))
        .max_by_key(|(r, _)| (r.created_at, r.comment_id.clone()))
        .is_some_and(|(r, c)| c.body.trim_end() == body.trim_end() && !now.comments.iter().any(|other| other.created_at > r.created_at));
    if !asked {
        env.writer.post_comment(id, &body).map_err(|e| End::Failed(format!("{id}: the hand-back could not be posted: {e}")))?;
    }
    if !now.labels.iter().any(|l| l == label) {
        env.writer.add_label(id, label).map_err(|e| End::Failed(format!("{id}: the label could not be added: {e}")))?;
    }
    enter_handed_back(env.writer, &env.cfg.place, id).map_err(End::Failed)?;
    env.notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::HandBack)).map_err(End::Failed)
}

fn handed(env: &ImplementEnv, id: &str, label: &str, round: Option<u32>, text: &str) -> Result<Next, End> {
    hand_back(env, id, label, round, text)?;
    Ok(Next::End(End::HandedBack(shown(text).lines().next().unwrap_or_default().to_string())))
}

fn bump(env: &ImplementEnv, id: &str, kind: &str) -> Result<u32, End> {
    env.store.bump_round(id, kind).map_err(|e| End::Failed(format!("the {kind} counter cannot be written: {e}")))
}

fn round_of(env: &ImplementEnv, id: &str, kind: &str) -> Result<u32, End> {
    env.store.round(id, kind).map_err(|e| End::Failed(format!("the {kind} counter cannot be read: {e}")))
}

fn reset(env: &ImplementEnv, id: &str, kinds: &[&str]) {
    // A counter left too high only hands back sooner.
    for kind in kinds {
        let _ = env.store.reset_round(id, kind);
    }
}

fn interrupted(env: &ImplementEnv) -> Result<(), End> {
    if (env.interrupted)() { Err(End::Waiting("the pass was interrupted before an irreversible step".to_string())) } else { Ok(()) }
}

/// Asks the station, and once more when its reply was invalid; a second invalid reply, or the `WASTED_RUNS`th wasted run in a
/// row, is a hand-back.
fn ask<T>(env: &ImplementEnv, id: &str, what: &str, mut call: impl FnMut() -> Reply<T>) -> Result<T, End> {
    let mut last = String::new();
    for _ in 0..2 {
        match call() {
            Reply::Done(value) => {
                reset(env, id, &[STATION_WASTED]);
                return Ok(value);
            }
            Reply::Bad(why) => last = why,
            // The checker refuses the same head every time: left to itself the pass would ask again for ever.
            Reply::Failed(why) if why.starts_with(FETCH_REFUSED) => {
                let text = format!("The {what} could not start on this branch, and would not on a later pass: {}", code_flow::defused(&why));
                return Err(code_flow::ends(env, id, &env.cfg.needs_review_label, &text));
            }
            Reply::Failed(why) => {
                // The work item has spent its token cap: only a person can raise it, and a pass would ask again for ever.
                return match budget_hand_back(&why, what) {
                    Some(text) => Err(code_flow::ends(env, id, &env.cfg.needs_review_label, &text)),
                    None => failed(why),
                };
            }
            Reply::Wasted(why) => return Err(wasted(env, id, what, why)?),
            Reply::Stop(stop) => return Err(End::Stop(stop)),
        }
    }
    hand_back(env, id, &env.cfg.needs_review_label, None, &format!("The {what} gave no valid answer twice: {last}"))?;
    Err(End::HandedBack(format!("the {what} gave no valid answer twice")))
}

/// Counts a wasted run, and hands the issue back at `WASTED_RUNS` in a row.
fn wasted(env: &ImplementEnv, id: &str, what: &str, why: String) -> Result<End, End> {
    let n = bump(env, id, STATION_WASTED)?;
    if n < WASTED_RUNS {
        return Ok(End::Failed(why));
    }
    // On one line, as the pass prints the first line of a hand-back.
    let text = format!("The {what} ran {n} times in a row and came to nothing. The last run: {}", code_flow::defused(&why).replace('\n', " "));
    Ok(match code_flow::ends(env, id, &env.cfg.needs_review_label, &text) {
        // The hand-back itself failed: the run's own reason must not be lost with it.
        End::Failed(unposted) => End::Failed(format!("{why}; {unposted}")),
        end => end,
    })
}

// -------------------------------------------------------------------------------------------------------- the writer

fn findings_text(env: &ImplementEnv, cx: &Ctx) -> Result<String, End> {
    let review = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && matches!(&r.kind, RecordKind::Review { verdict: Verdict::Findings, sha, .. } if *sha == cx.head))
        .max_by_key(|r| (r.created_at, r.comment_id.clone()));
    let body = review.and_then(|r| cx.text.comments.iter().find(|c| c.id == r.comment_id)).map(|c| c.body.clone());
    body.ok_or_else(|| End::Failed("the review's findings cannot be found".to_string()))
}

/// D1: the writer, its commits through the import checks.
fn build(env: &ImplementEnv, cx: &Ctx, problems: Option<&str>) -> Result<Next, End> {
    interrupted(env)?;
    let brief = cx.brief();
    let written = ask(env, cx.id, "writer", || env.stations.writer(&brief, problems))?;
    let done = match written.answer {
        WriterAnswer::Question(question) => {
            return handed(env, cx.id, &env.cfg.needs_review_label, None, &question);
        }
        WriterAnswer::Done(done) => done,
    };
    let Some(bundle) = written.bundle else {
        return handed(env, cx.id, &env.cfg.needs_review_label, None, &format!("The writer made no commits. Its notes: {}", done.notes));
    };
    // The code flow has two stations (red, green) and is not this loop's; no flow reaches an import without a mode.
    let Some(mode) = Mode::of(cx.flow) else {
        return Err(End::Failed(format!("the {:?} flow has no single import mode", cx.flow)));
    };
    let imported = match env.git.import(&cx.ws.dir, mode, &bundle, &cx.head, &ImportCtx { plan: &cx.plan, red_key: None }) {
        Ok(imported) => imported,
        Err(ImportRefusal(reasons)) => {
            return handed(
                env,
                cx.id,
                &env.cfg.needs_review_label,
                None,
                &format!("The writer's commits were refused, so nothing was imported:\n- {}", reasons.join("\n- ")),
            );
        }
    };
    if imported.commits.is_empty() {
        return handed(env, cx.id, &env.cfg.needs_review_label, None, &format!("The writer's commits changed nothing. Its notes: {}", done.notes));
    }
    // The station's own word for where it stands must be where the host's worktree now is.
    if done.head != imported.head {
        return handed(
            env,
            cx.id,
            &env.cfg.needs_review_label,
            None,
            &format!("The writer reported the head {} but the worktree is at {}; nothing was gated or pushed.", done.head, imported.head),
        );
    }
    Ok(Next::Again(format!("the writer's {} commit(s) imported, head {}", imported.commits.len(), imported.head)))
}

// --------------------------------------------------------------------------------------------------------- the gate

/// D2 and T2: the flow's gate; a pass is pushed and recorded, a failure goes back to the writer within `rounds.green`.
fn gate(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let id = cx.id;
    let name = cx.gate_name();
    let tests = cx.flow == Flow::Tests;
    if cx.flow == Flow::Code {
        return failed("the code flow has no docs gate: its gates are the red and the green gate");
    }
    // Only the docs gate uses the host's database; the gates of the sandbox make their own.
    let database_url = if cx.flow == Flow::Docs {
        env.gates.database_url(id, cx.ws.port).map_err(|e| End::Failed(format!("the issue's database cannot be had: {e}")))?
    } else {
        String::new()
    };
    let round = round_of(env, id, GREEN)? + 1;
    let req = GateReq { issue: id, dir: &cx.ws.dir, head: &cx.head, round, port: cx.ws.port, database_url: &database_url, now: (env.now)(), base: None };
    let state = if tests { tests_flow::run_gate(env, cx, &req)? } else { env.gates.docs(&req) };
    let (verdict, report) = match state {
        GateState::Running => return Err(End::Waiting(format!("the {name} gate is running"))),
        GateState::Busy => {
            return Err(End::Waiting("the heavy steps are at their limit; the gate starts next pass".to_string()));
        }
        GateState::Unverified(why) => {
            return handed(
                env,
                id,
                &env.cfg.needs_review_label,
                None,
                &format!("The {name} gate's old process cannot be shown to be Kiln's own, so nothing was stopped or started: {why}"),
            );
        }
        GateState::Error(why) => return failed(format!("the {name} gate: {why}")),
        GateState::Done { verdict, report } => (verdict, report),
    };
    match verdict {
        GateVerdict::Pass => {
            // The tests record holds the FULL report; the gate's own output is the brief one.
            let report = if tests {
                match env.gates.full_report(&req) {
                    Ok(full) => full,
                    Err(why) => return tests_flow::no_full_report(env, cx, &why),
                }
            } else {
                report
            };
            pass_gate(env, cx, &report)
        }
        GateVerdict::Fail(out) => {
            if tests {
                return tests_flow::gate_failed(env, cx, &req, &out);
            }
            let n = bump(env, id, GREEN)?;
            env.gates.release(id, name);
            if n > env.cfg.rounds_green {
                return handed(
                    env,
                    id,
                    &env.cfg.needs_review_label,
                    Some(n),
                    &format!("The {name} gate failed {n} times, which is past the {} rounds allowed. Its last report:\n{out}", env.cfg.rounds_green),
                );
            }
            // Round n of the fix: the writer gets the gate's problems.
            build(env, cx, Some(&out))
        }
        GateVerdict::Refused(why) => {
            env.gates.release(id, name);
            if let Some(command) = needs_setup(&why) {
                return handed(
                    env,
                    id,
                    &env.cfg.needs_setup_label,
                    None,
                    &format!("The {name} gate was refused and needs a tool installed. Install it with: {command}\n{why}"),
                );
            }
            // The docs flow's only: the setup of the other flows (`just setup`, a `bazel run`) would build the branch on the host.
            if !tests && why.contains("just setup-docs") && bump(env, id, SITE_SETUP)? == 1 {
                env.git.owe_setup(&cx.work, &cx.ws.dir).map_err(|e| End::Failed(format!("the setup cannot be owed: {e}")))?;
                env.git.ensure_workspace(&cx.work, (env.now)()).map_err(|e| End::Failed(format!("the site could not be set up again: {e:?}")))?;
                return Ok(Next::Again("the site was set up again".to_string()));
            }
            // The gate says how to install cargo-mutants on a host; this gate's is the image's.
            let image = if tests && why.contains("cargo-mutants") {
                "\nThis gate runs in the sandbox image, which must hold cargo-mutants itself: the command below installs it on the host and does not mend \
                 the gate. Build the image again with crates/kiln-runtime/sandbox/build-image.sh, make sure [runner] image names the new one, then comment `continue`."
            } else {
                ""
            };
            handed(env, id, &env.cfg.needs_review_label, None, &format!("The {name} gate was refused.{image}\n{why}"))
        }
        GateVerdict::NoVerdict => {
            env.gates.release(id, name);
            if bump(env, id, NO_VERDICT)? > 1 {
                return handed(
                    env,
                    id,
                    &env.cfg.needs_review_label,
                    None,
                    &format!("The {name} gate gave no verdict twice (it crashed, was killed, or said one thing and exited another)."),
                );
            }
            Err(End::Waiting(format!("the {name} gate gave no verdict; it runs again next pass")))
        }
    }
}

/// The gate passed: push the branch, then post the flow's record (`docs` or `tests`), each once. `report` is what the record
/// holds: the docs gate's report, or the tests gate's FULL one.
fn pass_gate(env: &ImplementEnv, cx: &Ctx, report: &str) -> Result<Next, End> {
    let id = cx.id;
    interrupted(env)?;
    // Read again: the record may be there (a pass killed after it), and then nothing is written.
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let recorded = tests_flow::recorded(env, cx, &now);
    if !recorded {
        match env.pubr.remote_head(&cx.ws.dir, &cx.raw.branch) {
            Ok(Some(head)) if head == cx.head => {}
            Ok(_) => {
                if let PushOutcome::Rejected(why) = env.pubr.push_branch(&cx.ws.dir, &cx.raw.branch) {
                    return handed(
                        env,
                        id,
                        &env.cfg.needs_review_label,
                        None,
                        &format!("The branch could not be pushed (a rejected push is never forced): {why}"),
                    );
                }
            }
            Err(why) => {
                return failed(format!("the branch on origin cannot be read, so nothing was pushed: {why}"));
            }
        }
        interrupted(env)?;
        let body = if cx.flow == Flow::Tests {
            // Before the record: a rebase may follow it, and leaves this head on no branch. Without the ref the proof is only made again.
            if let Err(why) = env.git.keep_proved(&cx.ws.dir, id, &cx.head) {
                eprintln!("kiln: the proved head of {id} could not be kept, so a rebase will have its tests proved again: {why}");
            }
            tests_flow::record(env, cx, report)?
        } else {
            implement_text::docs_record(&cx.head, &redact(report, env.secrets), "").map_err(End::Failed)?
        };
        env.writer.post_comment(id, &body).map_err(|e| End::Failed(format!("{id}: the {} record could not be posted: {e}", cx.gate_name())))?;
    }
    reset(env, id, &[GREEN, SITE_SETUP, NO_VERDICT, NOCATCH]);
    env.gates.release(id, cx.gate_name());
    Ok(Next::Again(format!("the {} gate passed at {}; pushed and recorded", cx.gate_name(), cx.head)))
}

// ------------------------------------------------------------------------------------------------------- the review

fn review(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let id = cx.id;
    // Findings at this head and no review since: back to the writer, the reviewer is not asked again about what it found.
    if let Some((_, Verdict::Findings, sha)) = latest_review(cx.facts, env.trust)
        && sha == cx.head
    {
        let problems = findings_text(env, cx)?;
        if cx.flow == Flow::Tests {
            return tests_flow::build_tests(env, cx, tests_flow::Back::Findings(&problems));
        }
        return build(env, cx, Some(&problems));
    }
    let k = match review_round(cx.facts, env.trust, env.cfg.rounds_review) {
        RoundK::K(k) => k,
        RoundK::Exhausted => {
            return handed(
                env,
                id,
                &env.cfg.needs_review_label,
                None,
                &format!("The review did not converge in {} rounds: the writer's changes keep drawing findings.", env.cfg.rounds_review),
            );
        }
    };
    interrupted(env)?;
    let report = report_of(env, cx).unwrap_or_default();
    let brief = cx.brief();
    let answer = ask(env, id, "reviewer", || env.stations.reviewer(&brief, k, &report))?;
    let verdict = match answer.verdict {
        ReviewVerdict::Pass => Verdict::Pass,
        ReviewVerdict::Findings => Verdict::Findings,
    };
    let findings: Vec<Finding> = answer
        .findings
        .iter()
        .map(|f| Finding {
            file: f.file.clone(),
            line: u32::try_from(f.line).ok().filter(|l| *l > 0),
            defect: f.defect.clone(),
            why: f.why.clone(),
            fix: f.fix.clone(),
        })
        .collect();
    let body = implement_text::review_record(k, verdict, &cx.head, answer.changes_stored_data, &findings, &answer.test_notes)
        .map_err(|e| End::Failed(format!("the review cannot be recorded: {e}")))?;
    let body = redact_except(&body, env.secrets, &[&cx.head]);
    interrupted(env)?;
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let recorded = now
        .comments
        .iter()
        .filter_map(parse_record)
        .any(|r| env.trust.counts(&r) && matches!(&r.kind, RecordKind::Review { k: rk, sha, .. } if *rk == k && *sha == cx.head));
    if !recorded {
        env.writer.post_comment(id, &body).map_err(|e| End::Failed(format!("{id}: the review record could not be posted: {e}")))?;
    }
    Ok(Next::Again(format!("review {k}: {}", if verdict == Verdict::Pass { "pass" } else { "findings" })))
}

/// What the gate(s) of the issue's flow said, for the reviewer and the evidence: the code flow's is both its gates' (red and green).
fn report_of(env: &ImplementEnv, cx: &Ctx) -> Option<String> {
    if cx.flow == Flow::Code { code_flow::review::gate_report(env, cx) } else { gate_report(cx) }
}

/// The gate's report as the newest `docs` (or, in the tests flow, `tests`) record at the head holds it (between its fences).
fn gate_report(cx: &Ctx) -> Option<String> {
    let at_head = |r: &&kiln_core::record::Record| match (&r.kind, cx.flow) {
        (RecordKind::Docs { sha }, Flow::Docs) | (RecordKind::Tests { sha }, Flow::Tests) => *sha == cx.head,
        _ => false,
    };
    let record = cx.facts.records.iter().filter(at_head).max_by_key(|r| (r.created_at, r.comment_id.clone()))?;
    fenced(&cx.text.comments.iter().find(|c| c.id == record.comment_id)?.body)
}

/// The report a `docs` or `tests` record holds between its fences.
fn fenced(body: &str) -> Option<String> {
    let mut lines = body.lines().skip(1).skip_while(|l| l.trim().is_empty());
    let fence = lines.next()?.trim().to_string();
    if !fence.starts_with("```") {
        return None;
    }
    let inner: Vec<&str> = lines.take_while(|l| l.trim() != fence).collect();
    Some(inner.join("\n"))
}

// ----------------------------------------------------------------------------------------------------- the evidence

/// What the evidence step keeps between passes, so that a pass killed after it does not capture, ask the model or push twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    head: String,
    dir: PathBuf,
    shots: Vec<Shot>,
    skipped: Vec<String>,
    /// What each behaviour is shown by (step numbers), from the evidence-check's proof.
    proof: Vec<(String, Vec<u64>)>,
}

fn saved_path(env: &ImplementEnv, id: &str, head: &str) -> Result<PathBuf, End> {
    let implement = env.cfg.implement().map_err(|p| End::Failed(format!("[implement] does not load: {}", p.join("; "))))?;
    let number = crate::implement::workspace::issue_number(id).ok_or_else(|| End::Failed(format!("{id} has no issue number")))?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return failed(format!("{head:?} is not a commit id"));
    }
    Ok(implement.scratch_dir.join(format!("clm-{number}")).join(format!("evidence-{head}.json")))
}

fn load_saved(path: &Path) -> Result<Option<Saved>, End> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| End::Failed(format!("{} is not readable: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => failed(format!("{} cannot be read: {e}", path.display())),
    }
}

fn save(path: &Path, saved: &Saved) -> Result<(), End> {
    let fail = |e: &dyn std::fmt::Display| End::Failed(format!("{} cannot be written: {e}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| fail(&e))?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_string(saved).map_err(|e| fail(&e))?).map_err(|e| fail(&e))?;
    std::fs::rename(&temp, path).map_err(|e| fail(&e))
}

/// File names that can be published flat and cannot collide on a case-insensitive disk.
fn flat_names(shots: &[Shot]) -> Result<Vec<String>, String> {
    let mut seen: Vec<String> = Vec::new();
    for shot in shots {
        let name = &shot.file;
        let flat = !name.is_empty() && !name.contains(['/', '\\']) && !name.starts_with('.') && name.is_ascii();
        if !flat {
            return Err(format!("the evidence file name {name:?} is not a flat plain name"));
        }
        let lower = name.to_lowercase();
        if seen.contains(&lower) {
            return Err(format!("the evidence file name {name:?} differs from another only in case, which a Mac cannot keep apart"));
        }
        seen.push(lower);
    }
    Ok(shots.iter().map(|s| s.file.clone()).collect())
}

/// The names of the acceptance screenshots in `folder`: every entry must be a plain `.png` name the publisher takes
/// (letters, digits, `.` and `-`, starting with a letter or digit, no `..`) or, as the scripts the gate checks beside them, a plain
/// `.cjs` one; the `.png` names are returned, sorted. Any other entry (a folder, a link, a hidden file, another kind of file) is an
/// error: nothing is published past it.
fn accept_names(folder: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(folder).map_err(|e| format!("the acceptance folder {} cannot be read: {e}", folder.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("the acceptance folder cannot be listed: {e}"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            return Err(format!("the acceptance folder holds a name that is not text: {:?}", entry.file_name()));
        };
        let plain = [".png", ".cjs"].iter().any(|ext| {
            name.strip_suffix(ext).is_some_and(|stem| {
                stem.starts_with(|c: char| c.is_ascii_alphanumeric()) && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            })
        }) && !name.contains("..");
        if !plain {
            return Err(format!("the acceptance folder holds {name:?}, which is not a plain .png or .cjs name"));
        }
        let meta = entry.metadata().map_err(|e| format!("{name:?} cannot be read: {e}"))?;
        if !meta.file_type().is_file() {
            return Err(format!("{name:?} in the acceptance folder is not a regular file"));
        }
        if name.ends_with(".png") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Every evidence step the station names is a step that was captured.
fn proof_within(answer: &EvidenceAnswer, shots: &[Shot]) -> Result<(), String> {
    let known: Vec<u64> = shots.iter().map(|s| u64::from(s.n)).collect();
    for proof in &answer.proof {
        if let Some(bad) = proof.steps.iter().find(|n| !known.contains(n)) {
            return Err(format!("invalid result: the proof names step {bad}, but only steps {known:?} were captured"));
        }
    }
    Ok(())
}

fn evidence(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let id = cx.id;
    let path = saved_path(env, id, &cx.head)?;
    let saved = match load_saved(&path)? {
        Some(saved) if saved.head == cx.head => saved,
        _ => match capture_and_check(env, cx, &path)? {
            Ok(saved) => saved,
            Err(next) => return Ok(next),
        },
    };
    publish_and_open(env, cx, &saved)
}

/// Capture, then the evidence-check station. `Err(next)` leaves the step for this action (gaps, a wait, a hand-back).
fn capture_and_check(env: &ImplementEnv, cx: &Ctx, path: &Path) -> Result<Result<Saved, Next>, End> {
    let id = cx.id;
    let report = report_of(env, cx).ok_or_else(|| End::Failed(format!("the {} record at the head holds no report to show", cx.gate_name())))?;
    let changed = env.git.changed_files(&cx.ws.dir).map_err(|e| End::Failed(format!("the changed files cannot be read: {e}")))?;
    // Only the docs flow's capture runs on the host. The app sandbox makes its own database, and the tests flow's capture runs nothing.
    let database_url = if cx.flow == Flow::Docs {
        env.gates.database_url(id, cx.ws.port).map_err(|e| End::Failed(format!("the issue's database cannot be had: {e}")))?
    } else {
        String::new()
    };
    interrupted(env)?;
    let req = CaptureReq {
        issue: id,
        dir: &cx.ws.dir,
        head: &cx.head,
        port: cx.ws.port,
        flow: cx.flow,
        changed: &changed,
        gate_report: &report,
        database_url: &database_url,
        now: (env.now)(),
    };
    let captured = match env.capture.capture(&req) {
        Ok(captured) => captured,
        Err(CaptureError::Busy) => {
            return Err(End::Waiting("the heavy steps are at their limit; the evidence is captured next pass".to_string()));
        }
        Err(CaptureError::Gap(why)) => {
            return handed(env, id, &env.cfg.needs_review_label, None, &format!("The evidence cannot be had:\n{why}")).map(Err);
        }
    };
    if let Err(why) = flat_names(&captured.shots) {
        return handed(env, id, &env.cfg.needs_review_label, None, &why).map(Err);
    }
    interrupted(env)?;
    let brief = cx.brief();
    let answer = ask(env, id, "evidence-check station", || match env.stations.evidence_check(&brief, &captured) {
        Reply::Done(answer) => match proof_within(&answer, &captured.shots) {
            Ok(()) => Reply::Done(answer),
            Err(why) => Reply::Bad(why),
        },
        other => other,
    })?;
    if answer.verdict == EvidenceVerdict::Gaps {
        let n = bump(env, id, EVIDENCE)?;
        let gaps = answer.gaps.iter().map(|g| format!("- {g}")).collect::<Vec<_>>().join("\n");
        if n > env.cfg.rounds_evidence {
            return handed(
                env,
                id,
                &env.cfg.needs_review_label,
                Some(n),
                &format!("The evidence still has gaps after {} rounds:\n{gaps}", env.cfg.rounds_evidence),
            )
            .map(Err);
        }
        return Ok(Err(Next::Again(format!("evidence round {n} has gaps; captured again next"))));
    }
    let saved = Saved {
        head: cx.head.clone(),
        dir: captured.dir.clone(),
        shots: captured.shots.clone(),
        skipped: captured.skipped.clone(),
        proof: answer.proof.iter().map(|p| (p.behaviour.clone(), p.steps.clone())).collect(),
    };
    save(path, &saved)?;
    Ok(Ok(saved))
}

/// The evidence is checked: publish it once, open or edit the PR, post its record once.
fn publish_and_open(env: &ImplementEnv, cx: &Ctx, saved: &Saved) -> Result<Next, End> {
    let id = cx.id;
    publish_once(env, cx, saved, false)?;
    let input = pr_input(env, cx, saved)?;
    let found = env.pubr.find_pr(&cx.raw.branch).map_err(|e| pr_end(&e))?;
    let forks = found.ignored_forks.clone();
    let (number, url) = match found.pr {
        Some(PrRef { author_is_bot: false, number, .. }) => {
            return handed(
                env,
                id,
                &env.cfg.needs_review_label,
                None,
                &format!("PR #{number} holds the issue's branch but was not opened by the App, so it is not edited."),
            );
        }
        Some(pr) => (pr.number, pr.url),
        None => {
            if env.open_prs.open_factory_prs().map_err(|e| End::Failed(format!("the open PRs cannot be counted: {e}")))? >= env.cfg.caps_awaiting_approval {
                return Err(End::Waiting(format!(
                    "{} factory PRs await approval, which is the most: no PR opens until one is merged",
                    env.cfg.caps_awaiting_approval
                )));
            }
            interrupted(env)?;
            // The mark comes BEFORE the open: a pass killed after the PR exists and before it could note a half-written body
            // still finds the mark. It is cleared once the open says the body is whole.
            env.store.set_mark(id, "pr-body-pending", 1).map_err(|e| End::Failed(e.to_string()))?;
            match env.pubr.open_or_edit_pr(&cx.raw.branch, &cx.raw.title_or(cx), &input).map_err(|e| pr_end(&e))? {
                PrWrite::Opened { number, url, body_pending, .. } => {
                    if !body_pending {
                        env.store.set_mark(id, "pr-body-pending", 0).map_err(|e| End::Failed(e.to_string()))?;
                    }
                    (number, url)
                }
                PrWrite::Edited { number, url, .. } => (number, url),
            }
        }
    };
    post_pr_record(env, cx, number, &url)?;
    reset(env, id, &[EVIDENCE]);
    // A fork's PR of the same branch name is not ours and is never edited; the line names it.
    let ignored = if forks.is_empty() {
        String::new()
    } else {
        format!(" (ignored the fork PR(s) {})", forks.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", "))
    };
    Ok(Next::Again(format!("evidence published; PR #{number} recorded{ignored}")))
}

/// The evidence files onto the evidence branch, once per head (`force` again when the branch no longer holds them).
fn publish_once(env: &ImplementEnv, cx: &Ctx, saved: &Saved, force: bool) -> Result<(), End> {
    let id = cx.id;
    let names = flat_names(&saved.shots).map_err(End::Failed)?;
    let mark = format!("evidence-published:{}", cx.head);
    if force || env.store.mark(id, &mark).map_err(|e| End::Failed(e.to_string()))?.is_none() {
        interrupted(env)?;
        env.pubr.publish_evidence(id, &cx.head, &saved.dir, &names).map_err(|e| End::Failed(format!("the evidence could not be published: {e}")))?;
        env.store.set_mark(id, &mark, (env.now)()).map_err(|e| End::Failed(e.to_string()))?;
    }
    Ok(())
}

fn pr_end(e: &PrError) -> End {
    match e {
        PrError::Multiple(numbers) => {
            End::Failed(format!("more than one open PR holds the issue's branch ({numbers:?}): the issue is left as it is for a person to look"))
        }
        PrError::Failed(why) => End::Failed(format!("the PR cannot be read or written: {why}")),
    }
}

/// `**Factory · PR** <url>`, once: the URL must be the PR's own address in this repository.
fn post_pr_record(env: &ImplementEnv, cx: &Ctx, number: u64, url: &str) -> Result<(), End> {
    let id = cx.id;
    if pr_number_of(url, &env.cfg.repo) != Some(number) {
        return failed(format!("{url:?} is not the address of PR #{number} in {}, so no record names it", env.cfg.repo));
    }
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let recorded = now.comments.iter().filter_map(parse_record).any(|r| env.trust.counts(&r) && matches!(&r.kind, RecordKind::Pr { url: u } if u == url));
    if !recorded {
        env.writer.post_comment(id, &implement_text::pr_record(url)).map_err(|e| End::Failed(format!("{id}: the PR record could not be posted: {e}")))?;
    }
    Ok(())
}

trait TitleOr {
    fn title_or(&self, cx: &Ctx) -> String;
}

impl TitleOr for RawIssue {
    /// The issue's title as the PR's: what it does.
    fn title_or(&self, cx: &Ctx) -> String {
        if cx.text.title.trim().is_empty() { self.title.clone() } else { cx.text.title.clone() }
    }
}

/// A plan's section: the lines under `## <name>` up to the next `## ` heading.
fn section(plan: &str, name: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut inside, mut fenced) = (false, false);
    for line in plan.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        if !fenced && let Some(heading) = line.strip_prefix("## ") {
            inside = heading.trim() == name;
            continue;
        }
        if inside && !line.trim().is_empty() {
            lines.push(line.trim().trim_start_matches(['-', '*']).trim().to_string());
        }
    }
    lines
}

/// The PR's words, built from the plan and the evidence; the gate's output becomes the Proof (the report first).
fn pr_input(env: &ImplementEnv, cx: &Ctx, saved: &Saved) -> Result<PrInput, End> {
    let base = env.cfg.evidence_branch.as_str();
    // Every word of the body passes through `redact`: a station's reply or a captured text may hold a token's value.
    let r = |t: &str| redact(t, env.secrets);
    let url_of = |file: &str| evidence_url(&env.cfg.repo, base, cx.id, &cx.head, file);
    let proof_of = |n: u32| -> String {
        let behaviours: Vec<&str> = saved.proof.iter().filter(|(_, steps)| steps.contains(&u64::from(n))).map(|(b, _)| b.as_str()).collect();
        if behaviours.is_empty() { String::new() } else { format!(" (shows: {})", r(&behaviours.join("; "))) }
    };
    let mut proof: Vec<ProofItem> = saved
        .shots
        .iter()
        .map(|shot| {
            let caption = format!("{}{}", r(&shot.caption), proof_of(shot.n));
            let url = url_of(&shot.file);
            let is_image = shot.file.rsplit('.').next().is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"));
            match (&shot.text, is_image) {
                (None, _) | (_, true) => ProofItem::Image { step: Some(shot.n), caption, url },
                (Some(text), false) if shot.n == 1 => ProofItem::Report { caption, text: r(text), url },
                (Some(text), false) => ProofItem::Text { step: Some(shot.n), caption, text: r(text), url },
            }
        })
        .collect();
    let behaviours: Vec<String> = section(&cx.plan, "Change").iter().map(|b| r(b)).collect();
    let mut unknowns = Vec::new();
    let mut risk_surface = "Documentation pages only; no product code changes";
    let (mut release, mut risk_level) = (Release::for_new(cx.flow).unwrap_or(Release::None), RiskLevel::Low);
    if cx.flow == Flow::Code {
        // The plan's level, the diff's surface and the review's notes.
        let parts = code_flow::evidence::pr_parts(env, cx, &saved.shots)?;
        (release, risk_surface, risk_level) = (parts.release, parts.surface, RiskLevel::Ordinary);
        unknowns.extend(parts.unknowns.iter().map(|u| r(u)));
    }
    if cx.flow == Flow::Tests {
        // Test -> fault caught, the faults no new test caught, and the bugs the tests found.
        let extra = tests_flow::pr_extras(env, cx)?;
        proof.splice(
            0..0,
            extra.proof.into_iter().map(|item| match item {
                ProofItem::TestFault { test, fault } => ProofItem::TestFault { test: r(&test), fault: r(&fault) },
                ProofItem::Uncaught { fault } => ProofItem::Uncaught { fault: r(&fault) },
                other => other,
            }),
        );
        unknowns.extend(extra.unknowns.iter().map(|u| r(u)));
        risk_surface = "Tests only; no product code changes";
    }
    if !saved.skipped.is_empty() {
        unknowns.push(r(&format!("Not shown, as not evidence-bearing: {}", saved.skipped.join(", "))));
    }
    let out_of_scope = r(&section(&cx.plan, "Out of scope").join("\n"));
    Ok(PrInput {
        key: cx.id.to_string(),
        issue_title: r(&cx.text.title),
        flow: cx.flow,
        what_it_does: behaviours.first().cloned().unwrap_or_else(|| r(&cx.text.title)),
        behaviours: if behaviours.is_empty() { vec![r(&cx.text.title)] } else { behaviours },
        proof,
        risk_surface: risk_surface.to_string(),
        risk_level,
        unknowns,
        out_of_scope: if out_of_scope.is_empty() { "Nothing else is changed.".to_string() } else { out_of_scope },
        release,
        pr_number_hint: None,
    })
}

// ------------------------------------------------------------------------------------------------------- the prepare

/// An open PR in the working state: its record is there once, its body is whole, then the merge station's pass.
fn prepare(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let id = cx.id;
    let found = env.pubr.find_pr(&cx.raw.branch).map_err(|e| pr_end(&e))?;
    let Some(pr) = found.pr else {
        return failed("GitHub shows an open PR for the issue but none is found for its branch");
    };
    if !pr.author_is_bot {
        return handed(
            env,
            id,
            &env.cfg.needs_review_label,
            None,
            &format!("PR #{} holds the issue's branch but was not opened by the App, so it is not prepared.", pr.number),
        );
    }
    post_pr_record(env, cx, pr.number, &pr.url)?;
    // A body the open left half written is written again before anything relies on it.
    if env.store.mark(id, "pr-body-pending").map_err(|e| End::Failed(e.to_string()))?.is_some_and(|n| n > 0)
        && let Some(saved) = load_saved(&saved_path(env, id, &cx.head)?)?
    {
        env.pubr.edit_pr(pr.number, &pr_input(env, cx, &saved)?).map_err(|e| pr_end(&e))?;
        env.store.set_mark(id, "pr-body-pending", 0).map_err(|e| End::Failed(e.to_string()))?;
    }
    let first = env.store.mark_once(id, &format!("prepared:{}", pr.head), (env.now)()).map_err(|e| End::Failed(e.to_string()))?;
    let minutes = u32::try_from(((env.now)() - first).max(0) / 60).unwrap_or(u32::MAX);
    let faults = if cx.flow == Flow::Tests { tests_flow::faults_section(&cx.plan) } else { None };
    let req =
        PrepareReq { issue: id, flow: cx.flow, pr: pr.number, dir: &cx.ws.dir, branch: &cx.raw.branch, minutes_waited: minutes, port: cx.ws.port, faults };
    match env.prepare.prepare(&req) {
        PrepOutcome::Ready => to_review::ready(env, cx, &pr),
        PrepOutcome::Waiting(why) => Err(End::Waiting(why)),
        PrepOutcome::HandedBack(why) => handed(env, id, &env.cfg.needs_review_label, None, &why),
        PrepOutcome::Stopped(stop) => Err(End::Stop(stop)),
        PrepOutcome::Interrupted => Err(End::Waiting("the pass was interrupted".to_string())),
    }
}

// -------------------------------------------------------------------------------------------------------- the report

/// The report as text, and whether the pass went without an error (the exit code is 0).
pub fn render_report(r: &ImplementReport, dry_run: bool) -> (String, bool) {
    let mut out = String::new();
    let mode = if dry_run { "Implement (dry run)" } else { "Implement" };
    if r.lines.is_empty() && r.errors.is_empty() {
        out.push_str(&format!("{mode}: idle, nothing to do\n"));
    } else {
        out.push_str(&format!("{mode}: {} advanced, {} handed back, {} waiting\n", r.advanced, r.handed_back, r.waiting));
        for line in &r.lines {
            out.push_str(&format!("  {line}\n"));
        }
        for error in &r.errors {
            out.push_str(&format!("  error: {error}\n"));
        }
    }
    if let Some(why) = &r.stopped {
        out.push_str(&format!("  stopped: {why}\n"));
    }
    (out, r.errors.is_empty())
}

mod accept;
mod code_flow;
mod tests_flow;
pub mod to_review;

#[cfg(test)]
mod tests;
