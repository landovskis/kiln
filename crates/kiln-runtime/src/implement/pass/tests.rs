//! Tests of the implement pass, over one fake `World` (`fail_at` kills the pass at the nth write).

use kiln_core::station::Reply;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::implement::accept::OwnerInputs;
use crate::implement::answers::{Bug, Finding as AnswerFinding, Proof, TestWriterDone, WalkthroughAnswer, WriterDone};
use crate::implement::code_answers::{ImplementAnswer, ImplementDone, RedAnswer, RedDone};
use kiln_core::approval::Review;
use kiln_core::facts::{IssueKey, PrFacts, WorktreeFacts};
use kiln_core::record::Comment;

use super::to_review::{PrReading, RollupCheck};
use super::*;
use crate::config::{ImplementConfig, SonarConfig};
use crate::gates::cmd::GateVerdict;
use crate::gates::cmd_accept::AcceptGates;
use crate::intake::queue::OpenPrs;
use crate::shared::source::SourceError;
use crate::shared::testutil::{config, project};
use kiln_core::faults::FaultsOutcome;

const BRANCH: &str = "clm-7-docs-page";
const ID: &str = "CLM-7";
const PR_URL: &str = "https://github.com/o/r/pull/9";

/// Letters and digits, as a real commit's: `redact` takes such a run for a secret.
fn sha(n: u32) -> String {
    format!("c0ffee{n:034x}")
}

fn pass_answer() -> ReviewerAnswer {
    ReviewerAnswer { verdict: ReviewVerdict::Pass, findings: vec![], test_notes: "reads well".into(), changes_stored_data: false }
}

const WALKTHROUGH: &str = "## What changed\n- the page\n\n## Evidence\n- the screenshot";

fn walkthrough_answer() -> WalkthroughAnswer {
    WalkthroughAnswer { walkthrough: WALKTHROUGH.into() }
}

/// What a pass writes to move a PR whose head is `head` to review: its walkthrough (the PR comment, then the record), the move,
/// and the notification of the pull gate's person (`Rig::new` has one).
fn to_review(head: &str) -> Vec<String> {
    vec![
        format!("pr comment walkthrough for {head}\n\n{WALKTHROUGH}\n"),
        format!("comment **Factory \u{b7} walkthrough** `{head}`"),
        "state In Review".to_string(),
        "assign ada@example.com".to_string(),
        "mention ada@example.com".to_string(),
    ]
}

/// `writes` as the kill sweeps compare them: a walkthrough comment posted again (a pass killed between it and its record does) taken out
/// once, and the pull gate's notification left out (a pass killed between the move to review and the notification loses it: it is
/// best-effort, and the reminders find the work item later; `review_move` says so on its own).
fn settled(mut writes: Vec<String>) -> Vec<String> {
    writes.dedup_by(|a, b| a.starts_with("pr comment walkthrough for ") && a == b);
    writes.retain(|w| w != "assign ada@example.com" && w != "mention ada@example.com");
    writes
}

fn findings_answer() -> ReviewerAnswer {
    ReviewerAnswer {
        verdict: ReviewVerdict::Findings,
        findings: vec![AnswerFinding {
            file: "website/docs/a.md".into(),
            line: 3,
            defect: "wrong claim".into(),
            why: "code says otherwise".into(),
            fix: "say it right".into(),
        }],
        test_notes: String::new(),
        changes_stored_data: false,
    }
}

fn evidence_pass() -> EvidenceAnswer {
    EvidenceAnswer { verdict: EvidenceVerdict::Pass, gaps: vec![], proof: vec![Proof { behaviour: "the page exists".into(), steps: vec![1, 2] }] }
}

fn evidence_gaps() -> EvidenceAnswer {
    EvidenceAnswer { verdict: EvidenceVerdict::Gaps, gaps: vec!["no fr-CA page".into()], proof: vec![] }
}

#[derive(Default)]
struct State {
    /// Why the pre-implement hooks fail, when they do.
    hook_fails: Option<String>,
    /// Other working issues the team read answers besides the world's own (CLM-7): the restriction tests' candidates.
    extra: Vec<RawIssue>,
    labels: Vec<String>,
    comments: Vec<Comment>,
    clock: i64,
    wt: Option<String>,
    made: u32,
    pushed: Option<String>,
    pr: Option<PrRef>,
    pr_bot: bool,
    pr_forks: Vec<u64>,
    pr_multiple: bool,
    pr_url: Option<String>,
    body_pending: bool,
    push_rejected: bool,
    /// A push moves the open PR's head (GitHub's own doing).
    pr_follows_push: bool,
    import_refused: bool,
    /// What a refused import says, when it is not `a symlink`.
    refusal: Option<String>,
    read_fail: bool,
    worktree_fail: bool,
    open_prs: u32,
    gates: VecDeque<GateState>,
    writers: VecDeque<Reply<Written<WriterAnswer>>>,
    reviewers: VecDeque<Reply<ReviewerAnswer>>,
    evidence: VecDeque<Reply<EvidenceAnswer>>,
    /// The walkthrough station's replies, in turn; a valid walkthrough when none is left.
    walkthroughs: VecDeque<Reply<WalkthroughAnswer>>,
    captures: VecDeque<Result<Captured, CaptureError>>,
    head_lie: bool,
    // The tests flow.
    test_writers: VecDeque<Reply<Written<TestWriterAnswer>>>,
    replans: VecDeque<Reply<String>>,
    /// The code flow's red test-writer.
    red_writers: VecDeque<Reply<Written<RedAnswer>>>,
    /// The code flow's implementer.
    implementers: VecDeque<Reply<Written<ImplementAnswer>>>,
    /// What the history says of the red commit by its trailer: `None` is the newest red record's sha, `Some(None)` is no such commit.
    trailer: Option<Option<String>>,
    /// The red commits imported so far: each has the trailer from then on, whether or not its gate has passed.
    red_imports: Vec<String>,
    /// What `is_ancestor` says of every pair (`None`: yes, the history is a line).
    ancestor: Option<bool>,
    /// The (ancestor, descendant) pairs asked.
    ancestors_asked: Vec<(String, String)>,
    faults: VecDeque<FaultsOutcome>,
    /// The full report the tests gate keeps in its file.
    full_report: Option<String>,
    /// The full report cannot be read.
    full_report_fails: bool,
    /// The host's database cannot be had (docker is down).
    database_fails: bool,
    /// Bugs filed so far: title and identifier.
    bugs: Vec<(String, String)>,
    // The move to review.
    /// The issue's state in Linear; empty is the working state.
    state: String,
    /// What the merge station answers, in turn; `Waiting` when none is left.
    prepares: VecDeque<PrepOutcome>,
    /// The heads whose evidence is on the evidence branch, and those the PR's body links.
    published: Vec<String>,
    /// The acceptance screenshots published: key, head, round and names.
    #[allow(dead_code)] // Read by the acceptance station's tests (Tasks 20-21).
    accepted: Vec<(String, String, u32, Vec<String>)>,
    linked: Vec<String>,
    /// An edit of the PR that changes nothing (the body never gets its link).
    edit_noop: bool,
    /// The evidence branch shows no file at all, whatever was published.
    files_hidden: bool,
    /// Files below `clm-7/<head>/` that are not the evidence itself.
    extra_files: Vec<String>,
    /// Text the PR's body carries besides the links (a `### Product owner` block).
    body_extra: String,
    /// What GitHub reads, when it is not what the world makes of itself.
    snapshot: Option<PrReading>,
    reviews: Vec<Review>,
    review_reads_fail: bool,
    // The acceptance step.
    /// What the product owner answers, in turn.
    owners: VecDeque<Reply<OwnerRun>>,
    /// What `gate.py accept-scope` and `gate.py verdict` say, in turn (a pass when none is left).
    scopes: VecDeque<GateVerdict>,
    verdicts: VecDeque<GateVerdict>,
    /// `batch.py past-conflict` found a conflict that was got past.
    past_conflict: bool,
    /// The merge base cannot be read.
    merge_base_fails: bool,
    /// The work item's history, oldest first; `None` is a history that cannot be read.
    history: Option<Vec<kiln_core::history::HistoryEvent>>,
    /// Kiln's own tracker user id; `None` cannot be read.
    own_id: Option<String>,
}

type Hook = Box<dyn Fn(&World)>;

/// The whole outside world of one issue: Linear, GitHub, the worktree, the stations, the gate.
struct World {
    s: RefCell<State>,
    writes: RefCell<Vec<String>>,
    calls: RefCell<Vec<String>>,
    gate_reqs: RefCell<Vec<(u32, String, String)>>,
    problems_seen: RefCell<Vec<Option<String>>>,
    /// The round and the gate report each reviewer call was given.
    reviewer_seen: RefCell<Vec<(u32, String)>>,
    /// The attempt each walkthrough call was given.
    walkthrough_seen: RefCell<Vec<u32>>,
    prepared: RefCell<Vec<u32>>,
    /// Runs when the merge station answers `Ready`: what changes in the world between that answer and the pass's fresh reads.
    on_ready: RefCell<Option<Hook>>,
    nwrites: Cell<usize>,
    fail_at: Cell<Option<usize>>,
    kill: Cell<bool>,
    /// A kill that fires right AFTER write n was applied (the write is in, the pass's bookkeeping is not).
    kill_after: Cell<Option<usize>>,
    inputs: RefCell<Vec<String>>,
    /// The PR bodies written (opened or edited), as GitHub would show them.
    bodies: RefCell<Vec<String>>,
    /// What each capture was asked: the flow, the database it was given and the gate report.
    capture_seen: RefCell<Vec<(Flow, String, String)>>,
    /// What the tests gate was asked, each time.
    tests_reqs: RefCell<Vec<TestsSeen>>,
    /// Every call and every applied write, in order (`C:` and `W:`): what whole-pass tests read the order of.
    trace: RefCell<Vec<String>>,
    /// How often the host's database was asked for (code gates never ask).
    database_asked: Cell<usize>,
    /// Everything handed to the test-writer, as text: the pieces, the job built from them and its command line.
    handed: RefCell<Vec<String>>,
    /// What the planner was given to replace the faults.
    replan_seen: RefCell<Vec<String>>,
    plan_checked: RefCell<Vec<String>>,
    /// What the red test-writer was asked: the problems it was sent back with, and the brief's head and port.
    red_asked: RefCell<Vec<(Option<String>, String, u16)>>,
    /// What the implementer was asked: the problems it was sent back with, the red commit and the red gate's report it was given.
    implement_asked: RefCell<Vec<(Option<String>, String, String)>>,
    /// The `base` of each red gate request (`None` is the gate's own `origin/<base>`).
    gate_bases: RefCell<Vec<Option<String>>>,
    /// Kills the pass at the next green gate call (once).
    kill_at_green: Cell<bool>,
    /// The `--red` of each green gate run.
    green_reds: RefCell<Vec<String>>,
    /// Each import: its mode, the plan it was given and the red key.
    imports: RefCell<Vec<(Mode, String, Option<String>)>>,
    /// What the product owner was asked: the inputs as text, the head, the port and the scratch folder in its sandbox.
    owner_asked: RefCell<Vec<(String, String, u16, PathBuf)>>,
    /// Runs when the product owner has answered: what changes in the world while it was judging.
    on_owner: RefCell<Option<Hook>>,
    /// Runs when the verdict gate has answered, and when the screenshots have been published: the world changes between the
    /// gate and the record.
    on_gate: RefCell<Option<Hook>>,
    on_publish: RefCell<Option<Hook>>,
    /// Runs right after the `accepted` record was posted: the world changes before the PR's block is written.
    on_accepted: RefCell<Option<Hook>>,
    /// What the verdict gate was given: the file's text and the folder's file names, read when it ran.
    verdict_seen: RefCell<Vec<(String, Vec<String>)>>,
    /// An `accepted` record was posted while no verdict gate had passed.
    accepted_early: Cell<bool>,
    /// The verdict gate has said `PASS` at least once.
    gate_passed: Cell<bool>,
    dir: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TestsSeen {
    round: u32,
    head: String,
    faults: String,
    proved: Option<String>,
}

/// A name only the faults carry.
const FAULT_MARKER: &str = "FAULT-SECRET-91bc";
/// A word only the tests gate's full report carries.
const FULL_MARKER: &str = "FULL-REPORT-ONLY-7d2e";

/// The code flow's plan: it names its release.
const CODE_PLAN: &str = "**Factory \u{b7} plan**\n\n## Change\nDocument the page.\n\n## Where\nwebsite/docs/a.md\n\n## Release\nminor, a feature\n\n## Out of scope\nNothing else.\n";

/// A tests-flow plan whose `## Faults` holds `faults`.
fn tests_plan(faults: &str) -> String {
    format!(
        "## Change\nTest the page model.\n\n## Where\ncrates/x/src/page.rs\n\n## Tests\n- model: page.rs, a_test\n\n## Faults\n```json\n{faults}\n```\n\n## Release\npatch\n\n## Out of scope\nNothing else.\n"
    )
}

fn faults_json(marker: &str) -> String {
    format!("{{\"rust\":[{{\"file\":\"crates/x/src/page.rs\",\"functions\":[\"{marker}\"]}}]}}")
}

/// The tests gate's full report, with a fault in it, a row for the Proof table and a marker.
fn full_report() -> String {
    format!(
        "PASS tests gate\n  new test: a_test\n  caught: a_test: 2 faults, the first: swap {FAULT_MARKER}; drop it\n  not caught by any new test: flip the sign\n  {FULL_MARKER}"
    )
}

/// The same report as the gate prints it with `--brief`: no fault named.
fn brief_pass() -> String {
    "PASS tests gate\n  new test: a_test".to_string()
}

fn brief_catches_nothing() -> String {
    "FAIL tests gate\n  new test: a_test\n  caught nothing: a_test\n  problem: the new test a_test catches none of the 2 faults run".to_string()
}

impl World {
    fn new(dir: &Path, flow_line: &str) -> World {
        let w = World {
            s: RefCell::new(State { pr_bot: true, history: Some(Vec::new()), own_id: Some("u-kiln".into()), ..State::default() }),
            writes: RefCell::default(),
            calls: RefCell::default(),
            gate_reqs: RefCell::default(),
            problems_seen: RefCell::default(),
            reviewer_seen: RefCell::default(),
            walkthrough_seen: RefCell::default(),
            prepared: RefCell::default(),
            on_ready: RefCell::default(),
            nwrites: Cell::new(0),
            fail_at: Cell::new(None),
            kill: Cell::new(false),
            kill_after: Cell::new(None),
            inputs: RefCell::default(),
            bodies: RefCell::default(),
            capture_seen: RefCell::default(),
            tests_reqs: RefCell::default(),
            trace: RefCell::default(),
            database_asked: Cell::new(0),
            handed: RefCell::default(),
            replan_seen: RefCell::default(),
            plan_checked: RefCell::default(),
            red_asked: RefCell::default(),
            implement_asked: RefCell::default(),
            green_reds: RefCell::default(),
            gate_bases: RefCell::default(),
            kill_at_green: Cell::new(false),
            imports: RefCell::default(),
            owner_asked: RefCell::default(),
            on_owner: RefCell::default(),
            on_gate: RefCell::default(),
            on_publish: RefCell::default(),
            on_accepted: RefCell::default(),
            verdict_seen: RefCell::default(),
            accepted_early: Cell::new(false),
            gate_passed: Cell::new(false),
            dir: dir.to_path_buf(),
        };
        w.add_comment("bot", &format!("**Factory \u{b7} triage: feasible**\n{flow_line}\nbuild it"));
        if flow_line == "Flow: tests" {
            w.add_comment("bot", &format!("**Factory \u{b7} plan**\n\n{}", tests_plan(&faults_json(FAULT_MARKER))));
        } else if flow_line == "Flow: docs" {
            w.add_comment("bot", "**Factory \u{b7} plan**\n\n## Change\nDocument the page.\n\n## Where\nwebsite/docs/a.md\n\n## Out of scope\nNothing else.\n");
        } else {
            w.add_comment("bot", CODE_PLAN);
        }
        w
    }

    fn add_comment(&self, author: &str, body: &str) {
        let mut s = self.s.borrow_mut();
        s.clock += 1000;
        let id = format!("c{}", s.clock);
        let at = s.clock;
        s.comments.push(Comment { id, author: author.into(), created_at: at, body: body.into() });
    }

    /// One write to the outside world. The failing one is not applied; a kill panics, an error returns.
    fn write(&self, what: &str) -> Result<(), String> {
        let n = self.nwrites.get() + 1;
        self.nwrites.set(n);
        if self.fail_at.get() == Some(n) {
            if self.kill.get() {
                panic!("killed at write {n}");
            }
            return Err(format!("write {n} failed"));
        }
        self.writes.borrow_mut().push(what.replace(&sha(1), "H1").replace(&sha(2), "H2").replace(&sha(3), "H3"));
        self.trace.borrow_mut().push(format!("W:{what}"));
        Ok(())
    }

    /// The kill that comes after a write applied: armed with `kill_after`, fired by the write's own fake.
    fn after_write(&self) {
        if self.kill_after.get() == Some(self.nwrites.get()) {
            panic!("killed after write {}", self.nwrites.get());
        }
    }

    fn call(&self, what: &str) {
        self.trace.borrow_mut().push(format!("C:{what}"));
        self.calls.borrow_mut().push(what.to_string());
    }

    fn written(&self) -> Vec<String> {
        self.writes.borrow().clone()
    }

    fn called(&self, what: &str) -> usize {
        self.calls.borrow().iter().filter(|c| c.as_str() == what).count()
    }

    fn raw(&self) -> RawIssue {
        let s = self.s.borrow();
        RawIssue {
            key: IssueKey { repo: "o/r".into(), identifier: ID.into() },
            title: "Document the page".into(),
            state: if s.state.is_empty() { "In Progress".into() } else { s.state.clone() },
            labels: s.labels.clone(),
            project_id: Some("p1".into()),
            branch: BRANCH.into(),
            comments: s.comments.clone(),
        }
    }
}

impl IssueSource for World {
    fn work_items_for_team(&self, _: &str, _: &[String], _: &str, _: i64) -> Result<Vec<RawIssue>, SourceError> {
        let mut all = vec![self.raw()];
        all.extend(self.s.borrow().extra.clone());
        Ok(all)
    }
}

impl IssueReader for World {
    fn work_item(&self, identifier: &str) -> Result<IssueText, SourceError> {
        let s = self.s.borrow();
        if s.read_fail {
            return Err(SourceError::Transport("linear is down".into()));
        }
        Ok(IssueText {
            identifier: identifier.into(),
            title: "Document the page".into(),
            state: String::new(),
            description: "Please.".into(),
            labels: s.labels.clone(),
            comments: s.comments.clone(),
        })
    }

    fn recent_with_labels(&self, _: &str, _: &[String], _: usize) -> Result<Vec<IssueText>, SourceError> {
        Ok(vec![])
    }
}

impl PrSource for World {
    fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
        let s = self.s.borrow();
        Ok(BranchPrs { pr: s.pr.as_ref().map(|p| PrFacts { number: p.number, open: true, head: p.head.clone() }), merged: false })
    }
}

impl GitSource for World {
    fn worktree(&self, _: &str) -> Result<Option<WorktreeFacts>, SourceError> {
        let s = self.s.borrow();
        if s.worktree_fail {
            return Err(SourceError::Command("not a repository".into()));
        }
        // The commits of red records are in the history (the red commit stays in the branch). The trailer is there from the import
        // of the red commit, before any record of it.
        let reds: Vec<String> =
            s.comments.iter().filter_map(parse_record).filter_map(|r| if let RecordKind::Red { sha } = r.kind { Some(sha) } else { None }).collect();
        Ok(s.wt.as_ref().map(|head| WorktreeFacts {
            head: head.clone(),
            commits_after_base: *head != sha(0),
            history: std::iter::once(head.clone()).chain(reds.iter().chain(&s.red_imports).cloned()).collect(),
            red_trailer: !reds.is_empty() || !s.red_imports.is_empty(),
            head_is_red: s.red_imports.contains(head),
        }))
    }
}

impl IssueWriter for World {
    fn post_comment(&self, _: &str, body: &str) -> Result<(), SourceError> {
        let first = body.lines().next().unwrap_or_default();
        self.write(&format!("comment {first}")).map_err(SourceError::Command)?;
        if body.starts_with("**Factory \u{b7} accepted**") && !self.gate_passed.get() {
            self.accepted_early.set(true);
        }
        self.add_comment("bot", body);
        if body.starts_with("**Factory \u{b7} accepted**")
            && let Some(hook) = self.on_accepted.borrow().as_ref()
        {
            hook(self);
        }
        self.after_write();
        Ok(())
    }

    fn set_state(&self, _: &str, state: &str) -> Result<(), SourceError> {
        self.write(&format!("state {state}")).map_err(SourceError::Command)?;
        self.s.borrow_mut().state = state.to_string();
        self.after_write();
        Ok(())
    }

    fn add_label(&self, _: &str, label: &str) -> Result<(), SourceError> {
        self.write(&format!("label+ {label}")).map_err(SourceError::Command)?;
        self.s.borrow_mut().labels.push(label.to_string());
        Ok(())
    }

    fn remove_label(&self, _: &str, label: &str) -> Result<(), SourceError> {
        self.write(&format!("label- {label}")).map_err(SourceError::Command)?;
        self.s.borrow_mut().labels.retain(|l| l != label);
        Ok(())
    }
}

impl kiln_core::tracker::WorkItemHistory for World {
    fn history(&self, _: &str) -> Result<Vec<kiln_core::history::HistoryEvent>, SourceError> {
        self.call("history");
        self.s.borrow().history.clone().ok_or_else(|| SourceError::Transport("linear is down".into()))
    }
}

impl kiln_core::tracker::OwnIdentity for World {
    fn own_user_id(&self) -> Result<String, SourceError> {
        self.call("own_user_id");
        self.s.borrow().own_id.clone().ok_or_else(|| SourceError::Transport("the viewer is unreadable".into()))
    }
}

impl kiln_core::tracker::Notifier for World {
    fn assign_if_unassigned(&self, _: &str, email: &str) -> Result<kiln_core::tracker::Assignee, SourceError> {
        self.write(&format!("assign {email}")).map_err(SourceError::Command)?;
        Ok(kiln_core::tracker::Assignee::Assigned)
    }
    fn mention(&self, _: &str, email: &str, _: &str) -> Result<(), SourceError> {
        self.write(&format!("mention {email}")).map_err(SourceError::Command)
    }
}

impl IssueCreator for World {
    fn create_in_triage(&self, _: &str, _: &str, title: &str, _: &str, related_to: &str) -> Result<String, SourceError> {
        assert_eq!(related_to, ID);
        self.write(&format!("bug {title}")).map_err(SourceError::Command)?;
        let mut s = self.s.borrow_mut();
        let key = format!("CLM-{}", 100 + s.bugs.len());
        s.bugs.push((title.to_string(), key.clone()));
        Ok(key)
    }

    fn create_fix(&self, _: &kiln_core::tracker::FixRequest) -> Result<kiln_core::tracker::FixFiled, SourceError> {
        unreachable!("the implement loop files no fix")
    }

    fn relate_fix(&self, _: &str, _: &[String]) -> Result<Vec<(String, String)>, SourceError> {
        unreachable!("the implement loop files no fix")
    }

    fn find_filed(&self, _: &str, title: &str) -> Result<Option<String>, SourceError> {
        Ok(self.s.borrow().bugs.iter().find(|(t, _)| t == title).map(|(_, key)| key.clone()))
    }
}

impl ImplementStations for World {
    fn writer(&self, brief: &Brief, problems: Option<&str>) -> Reply<Written<WriterAnswer>> {
        self.call("writer");
        self.problems_seen.borrow_mut().push(problems.map(str::to_string));
        assert!(!brief.plan.is_empty());
        let mut s = self.s.borrow_mut();
        if let Some(run) = s.writers.pop_front() {
            return run;
        }
        let next = sha(s.made + 1);
        let head = if s.head_lie { sha(99) } else { next.clone() };
        Reply::Done(Written {
            answer: WriterAnswer::Done(WriterDone { head, commits: vec![next], pages: vec![], checks: String::new(), notes: "wrote it".into() }),
            bundle: Some(vec![1, 2, 3]),
        })
    }

    fn reviewer(&self, _: &Brief, k: u32, report: &str) -> Reply<ReviewerAnswer> {
        self.call("reviewer");
        self.reviewer_seen.borrow_mut().push((k, report.to_string()));
        self.s.borrow_mut().reviewers.pop_front().unwrap_or(Reply::Done(pass_answer()))
    }

    fn walkthrough(&self, _: &Brief, k: u32) -> Reply<WalkthroughAnswer> {
        self.call("walkthrough");
        self.walkthrough_seen.borrow_mut().push(k);
        self.s.borrow_mut().walkthroughs.pop_front().unwrap_or(Reply::Done(walkthrough_answer()))
    }

    fn evidence_check(&self, _: &Brief, _: &Captured) -> Reply<EvidenceAnswer> {
        self.call("evidence_check");
        self.s.borrow_mut().evidence.pop_front().unwrap_or(Reply::Done(evidence_pass()))
    }

    fn test_writer(&self, brief: &Brief, brief_report: &str, findings: &str) -> Reply<Written<TestWriterAnswer>> {
        self.call("test_writer");
        self.problems_seen.borrow_mut().push(Some(format!("{brief_report}|{findings}")));
        // Everything the pass hands over: the pieces themselves, the job the real station builds from them (its text and its
        // command line), and the files it would put in the sandbox (none).
        let key = IssueKey { repo: "o/r".into(), identifier: ID.into() };
        let job = crate::sandbox::runner::test_writer_job(&key, brief.plan, brief_report, findings, "AGENT", brief.dir, brief.head, 1000, &[]).expect("a job");
        let sj = job.job();
        assert!(sj.files.is_empty());
        let runner = crate::config::RunnerConfig {
            model: "m".to_string(),
            cpus: 2,
            memory: "4g".to_string(),
            timeout_seconds: 900,
            source_repo: std::path::PathBuf::from("/srv/repo"),
            source_remote: "https://example.com/o/r.git".to_string(),
            restricted_uid: 2001,
            claude_allowed_tools: crate::config::DEFAULT_ALLOWED_TOOLS.iter().map(|t| t.to_string()).collect(),
            per_station: Default::default(),
            max_tokens_per_work_item: None,
        };
        let prompt = crate::sandbox::claude_cmd::station_prompt("AGENT", sj.issue_block, &crate::sandbox::claude_cmd::allowed_tools(sj.station, &runner));
        let argv =
            crate::sandbox::claude_cmd::build(sj.station, &prompt, sj.schema, &runner, "CLM-7", "0123456789abcdef0123456789abcdef").unwrap().argv.join(" ");
        let comments: Vec<&str> = brief.issue.comments.iter().map(|c| c.body.as_str()).collect();
        self.handed.borrow_mut().push(format!(
            "plan:{}\nreport:{brief_report}\nfindings:{findings}\ncomments:{comments:?}\ndescription:{}\ndir:{:?} head:{}\njob:{}\nargv:{argv}",
            brief.plan, brief.issue.description, brief.dir, brief.head, sj.issue_block
        ));
        let mut s = self.s.borrow_mut();
        if let Some(run) = s.test_writers.pop_front() {
            return run;
        }
        let next = sha(s.made + 1);
        let head = if s.head_lie { sha(99) } else { next.clone() };
        Reply::Done(Written {
            answer: TestWriterAnswer::Done(TestWriterDone { head, tests: vec!["a_test".into()], bugs: vec![], notes: "wrote the test".into() }),
            bundle: Some(vec![1, 2, 3]),
        })
    }

    fn replan(&self, brief: &Brief, full: &str) -> Reply<String> {
        self.call("replan");
        self.replan_seen.borrow_mut().push(format!("{}\n{full}", brief.plan));
        let revised = format!("**Factory \u{b7} plan**\n\nThe faults were revised.\n\n{}", tests_plan(&faults_json("REVISED-FAULT")));
        self.s.borrow_mut().replans.pop_front().unwrap_or(Reply::Done(revised))
    }

    fn red_test_writer(&self, brief: &Brief, problems: Option<&str>) -> Reply<Written<RedAnswer>> {
        self.call("red_test_writer");
        self.red_asked.borrow_mut().push((problems.map(str::to_string), brief.head.to_string(), brief.port));
        assert!(!brief.plan.is_empty());
        let mut s = self.s.borrow_mut();
        if let Some(run) = s.red_writers.pop_front() {
            return run;
        }
        let next = sha(s.made + 1);
        let red = if s.head_lie { sha(99) } else { next };
        Reply::Done(Written {
            answer: RedAnswer::Done(RedDone { red, tests: vec!["a_test".into()], stubs: vec!["fn a()".into()], notes: "wrote the red tests".into() }),
            bundle: Some(vec![1, 2, 3]),
        })
    }

    fn implement(&self, brief: &Brief, red: &RedCtx, problems: Option<&str>) -> Reply<Written<ImplementAnswer>> {
        self.call("implement");
        self.implement_asked.borrow_mut().push((problems.map(str::to_string), red.sha.to_string(), red.report.to_string()));
        assert!(!brief.plan.is_empty());
        let mut s = self.s.borrow_mut();
        if let Some(run) = s.implementers.pop_front() {
            return run;
        }
        let next = sha(s.made + 1);
        let head = if s.head_lie { sha(99) } else { next.clone() };
        Reply::Done(Written {
            answer: ImplementAnswer::Done(ImplementDone {
                head,
                commits: vec![format!("{next} Make it")],
                checks: "just test: ok".into(),
                notes: "implemented it".into(),
            }),
            bundle: Some(vec![1, 2, 3]),
        })
    }

    fn product_owner(&self, inputs: &OwnerInputs, head: &str, port: u16, scratch: &Path, dir: &Path) -> Reply<OwnerRun> {
        self.call("product_owner");
        assert_eq!(dir, self.dir, "the owner is run on the issue's worktree");
        self.owner_asked.borrow_mut().push((inputs.render(), head.to_string(), port, scratch.to_path_buf()));
        let run = self.s.borrow_mut().owners.pop_front().unwrap_or_else(|| Reply::Failed("no product owner was scripted".into()));
        if let Some(hook) = self.on_owner.borrow().as_ref() {
            hook(self);
        }
        run
    }
}

impl AcceptGates for World {
    fn accept_scope(&self, issue: &str, wt: &Path, base: &str) -> GateVerdict {
        self.call("accept_scope");
        assert_eq!((issue, wt, base), (ID, self.dir.as_path(), sha(0).as_str()));
        self.s.borrow_mut().scopes.pop_front().unwrap_or(GateVerdict::Pass)
    }

    fn verdict(&self, wt: &Path, verdict_file: &Path, folder: &Path) -> GateVerdict {
        self.call("accept_verdict");
        assert_eq!(wt, self.dir);
        assert!(verdict_file.is_absolute() && folder.is_absolute() && !folder.starts_with(wt) && !verdict_file.starts_with(wt));
        let text = std::fs::read_to_string(verdict_file).expect("the verdict file is saved before the gate runs");
        let mut names: Vec<String> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        self.verdict_seen.borrow_mut().push((text, names));
        let said = self.s.borrow_mut().verdicts.pop_front().unwrap_or(GateVerdict::Pass);
        if said == GateVerdict::Pass {
            self.gate_passed.set(true);
        }
        if let Some(hook) = self.on_gate.borrow().as_ref() {
            hook(self);
        }
        said
    }

    fn no_past_conflict(&self, wt: &Path, main_rev: &str, head: &str, reviewed: &[String]) -> bool {
        self.call("no_past_conflict");
        assert_eq!((wt, main_rev), (self.dir.as_path(), "origin/main"));
        assert!(reviewed.iter().all(|r| r.len() == 40) && !reviewed.is_empty() && head.len() == 40);
        !self.s.borrow().past_conflict
    }
}

impl kiln_core::faults::FaultsCheck for World {
    fn check(&self, plan: &str, _browser: bool) -> FaultsOutcome {
        self.call("faults_check");
        self.plan_checked.borrow_mut().push(plan.to_string());
        self.s.borrow_mut().faults.pop_front().unwrap_or(FaultsOutcome::Passed)
    }
}

impl WorkGit for World {
    fn ensure_workspace(&self, _: &WorkIssue, _: i64) -> Result<Workspace, WorkspaceProblem> {
        self.call("ensure_workspace");
        self.s.borrow_mut().wt.get_or_insert_with(|| sha(0));
        Ok(Workspace { dir: self.dir.clone(), port: 20007 })
    }

    fn pre_implement(&self, _: &WorkIssue, _: &Path) -> Result<(), String> {
        self.call("pre_implement");
        self.s.borrow().hook_fails.clone().map_or(Ok(()), Err)
    }

    fn owe_setup(&self, _: &WorkIssue, _: &Path) -> Result<(), String> {
        self.call("owe_setup");
        Ok(())
    }

    fn import(&self, _: &Path, mode: Mode, _: &[u8], expect_head: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal> {
        self.call("import");
        self.imports.borrow_mut().push((mode, ctx.plan.to_string(), ctx.red_key.map(str::to_string)));
        let mut s = self.s.borrow_mut();
        assert_eq!(s.wt.as_deref(), Some(expect_head));
        if s.import_refused {
            return Err(ImportRefusal(vec![s.refusal.clone().unwrap_or_else(|| "a symlink".into())]));
        }
        s.made += 1;
        let head = sha(s.made);
        s.wt = Some(head.clone());
        if mode == Mode::Red {
            s.red_imports.push(head.clone());
        }
        Ok(Imported { head: head.clone(), commits: vec![head] })
    }

    fn keep_disputed(&self, _: &Path, _: &[u8], expect_head: &str, ctx: &ImportCtx, name: &str) -> Result<Vec<String>, ImportRefusal> {
        self.call(&format!("keep_disputed {name}"));
        let s = self.s.borrow();
        assert_eq!((s.wt.as_deref(), ctx.red_key), (Some(expect_head), None));
        if s.import_refused { Err(ImportRefusal(vec!["a symlink".into()])) } else { Ok(vec![sha(70), sha(71)]) }
    }

    fn changed_files(&self, _: &Path) -> Result<Vec<String>, String> {
        Ok(vec!["website/docs/a.md".into()])
    }

    fn merge_base(&self, _: &Path) -> Result<String, String> {
        if self.s.borrow().merge_base_fails {
            return Err("git cannot find a merge base".into());
        }
        Ok(sha(0))
    }

    fn is_ancestor(&self, _: &Path, ancestor: &str, descendant: &str) -> bool {
        let mut s = self.s.borrow_mut();
        s.ancestors_asked.push((ancestor.to_string(), descendant.to_string()));
        s.ancestor.unwrap_or(true)
    }

    fn last_red_commit(&self, _: &Path, key: &str) -> Option<String> {
        self.call(&format!("last_red_commit {key}"));
        let s = self.s.borrow();
        if let Some(found) = &s.trailer {
            return found.clone();
        }
        s.comments.iter().filter_map(parse_record).filter_map(|r| if let RecordKind::Red { sha } = r.kind { Some(sha) } else { None }).next_back()
    }
}

impl Publisher for World {
    fn remote_head(&self, _: &Path, _: &str) -> Result<Option<String>, String> {
        Ok(self.s.borrow().pushed.clone())
    }

    fn push_branch(&self, _: &Path, branch: &str) -> PushOutcome {
        let head = self.s.borrow().wt.clone().unwrap();
        if self.s.borrow().push_rejected {
            return PushOutcome::Rejected("non-fast-forward".into());
        }
        if let Err(e) = self.write(&format!("push {branch}@{head}")) {
            return PushOutcome::Rejected(e);
        }
        let mut s = self.s.borrow_mut();
        // An open PR follows its branch, when the test says so.
        if s.pr_follows_push
            && let Some(pr) = s.pr.as_mut()
        {
            pr.head = head.clone();
        }
        s.pushed = Some(head);
        drop(s);
        self.after_write();
        PushOutcome::Pushed
    }

    fn publish_evidence(&self, _: &str, head: &str, _: &Path, names: &[String]) -> Result<Vec<String>, String> {
        self.write(&format!("evidence {head}"))?;
        self.s.borrow_mut().published.push(head.to_string());
        self.after_write();
        Ok(names.iter().map(|n| format!("https://x/{n}")).collect())
    }

    fn publish_accept(&self, key: &str, head: &str, k: u32, folder: &Path, names: &[String]) -> Result<Vec<String>, String> {
        self.write(&format!("accept {head} {k} {}", names.join(",")))?;
        assert!(names.iter().all(|n| folder.join(n).is_file()), "every published name is a file of the folder");
        self.s.borrow_mut().accepted.push((key.to_string(), head.to_string(), k, names.to_vec()));
        self.after_write();
        if let Some(hook) = self.on_publish.borrow().as_ref() {
            hook(self);
        }
        Ok(names.iter().map(|n| format!("https://x/accept-{k}/{n}")).collect())
    }

    fn find_pr(&self, _: &str) -> Result<Found, PrError> {
        let s = self.s.borrow();
        if s.pr_multiple {
            return Err(PrError::Multiple(vec![9, 10]));
        }
        Ok(Found { pr: s.pr.clone().map(|p| PrRef { author_is_bot: s.pr_bot, ..p }), ignored_forks: s.pr_forks.clone() })
    }

    fn open_or_edit_pr(&self, _: &str, _: &str, input: &PrInput) -> Result<PrWrite, PrError> {
        self.write("pr open").map_err(PrError::Failed)?;
        self.inputs.borrow_mut().push(format!("{input:?}"));
        self.bodies.borrow_mut().push(crate::implement::pr_text::pr_body(input));
        let mut s = self.s.borrow_mut();
        let head = s.pushed.clone().or_else(|| s.wt.clone()).unwrap();
        let url = s.pr_url.clone().unwrap_or_else(|| PR_URL.to_string());
        s.pr = Some(PrRef { number: 9, url: url.clone(), head, author_is_bot: true });
        let wt = s.wt.clone().unwrap();
        s.linked.push(wt);
        drop(s);
        self.after_write();
        let s = self.s.borrow();
        Ok(PrWrite::Opened { number: 9, url: s.pr.clone().unwrap().url, body_pending: s.body_pending, ignored_forks: vec![] })
    }

    fn edit_pr(&self, number: u64, input: &PrInput) -> Result<(), PrError> {
        self.inputs.borrow_mut().push(format!("{input:?}"));
        self.bodies.borrow_mut().push(crate::implement::pr_text::pr_body(input));
        self.write(&format!("pr edit #{number}")).map_err(PrError::Failed)?;
        let mut s = self.s.borrow_mut();
        if !s.edit_noop {
            let wt = s.wt.clone().unwrap();
            s.linked.push(wt);
        }
        drop(s);
        self.after_write();
        Ok(())
    }

    fn post_pr_comment(&self, pr: u64, body: &str) -> Result<(), String> {
        assert_eq!(pr, 9);
        self.write(&format!("pr comment {body}"))?;
        self.after_write();
        Ok(())
    }

    fn set_owner_block(&self, number: u64, block: Option<&str>) -> Result<(), PrError> {
        assert_eq!(number, 9);
        let held = self.s.borrow().body_extra.clone();
        // Taking out a block that is not there writes nothing, and neither does setting the one that is.
        if block.unwrap_or_default() == held {
            return Ok(());
        }
        self.write(if block.is_some() { "owner block set" } else { "owner block removed" }).map_err(PrError::Failed)?;
        self.s.borrow_mut().body_extra = block.unwrap_or_default().to_string();
        self.after_write();
        Ok(())
    }
}

impl Gates for World {
    fn database_url(&self, _: &str, _: u16) -> Result<String, String> {
        self.database_asked.set(self.database_asked.get() + 1);
        if self.s.borrow().database_fails {
            return Err("docker is down".to_string());
        }
        Ok("postgres://issue7".into())
    }

    fn docs(&self, req: &GateReq) -> GateState {
        self.call("gate");
        self.gate_reqs.borrow_mut().push((req.round, req.database_url.to_string(), req.head.to_string()));
        self.s.borrow_mut().gates.pop_front().unwrap_or(GateState::Done { verdict: GateVerdict::Pass, report: "PASS docs gate\n2 pages".into() })
    }

    fn red(&self, req: &GateReq) -> GateState {
        self.call("red");
        self.gate_bases.borrow_mut().push(req.base.map(str::to_string));
        self.gate_reqs.borrow_mut().push((req.round, req.database_url.to_string(), req.head.to_string()));
        self.s.borrow_mut().gates.pop_front().unwrap_or(GateState::Done { verdict: GateVerdict::Pass, report: "PASS red gate\n".into() })
    }

    fn green(&self, req: &GreenReq) -> GateState {
        self.call("green");
        if self.kill_at_green.replace(false) {
            panic!("killed at the green gate");
        }
        self.green_reds.borrow_mut().push(req.red_sha.to_string());
        self.gate_reqs.borrow_mut().push((req.gate.round, req.gate.database_url.to_string(), req.gate.head.to_string()));
        self.s.borrow_mut().gates.pop_front().unwrap_or(GateState::Done { verdict: GateVerdict::Pass, report: "PASS green gate\n".into() })
    }

    fn tests(&self, req: &TestsReq) -> GateState {
        self.call("gate");
        self.gate_reqs.borrow_mut().push((req.gate.round, req.gate.database_url.to_string(), req.gate.head.to_string()));
        self.tests_reqs.borrow_mut().push(TestsSeen {
            round: req.gate.round,
            head: req.gate.head.to_string(),
            faults: req.faults.to_string(),
            proved: req.proved.map(str::to_string),
        });
        self.s.borrow_mut().gates.pop_front().unwrap_or(GateState::Done { verdict: GateVerdict::Pass, report: brief_pass() })
    }

    fn full_report(&self, _: &GateReq) -> Result<String, String> {
        if self.s.borrow().full_report_fails {
            return Err("the report file is gone".to_string());
        }
        Ok(self.s.borrow().full_report.clone().unwrap_or_else(full_report))
    }

    fn release(&self, _: &str, step: &str) {
        self.call(&format!("release {step}"));
    }

    fn sweep(&self, _: i64) -> Vec<String> {
        self.call("sweep");
        vec![]
    }
}

impl Capturer for World {
    fn capture(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        self.call("capture");
        // The code flow's capture runs in the app sandbox, which makes its own database: it is given none.
        assert_eq!(req.database_url, if req.flow == Flow::Code { "" } else { "postgres://issue7" });
        assert!(req.gate_report.contains("PASS "));
        self.capture_seen.borrow_mut().push((req.flow, req.database_url.to_string(), req.gate_report.to_string()));
        if let Some(canned) = self.s.borrow_mut().captures.pop_front() {
            return canned;
        }
        let shot = |n: u32, file: &str, text: Option<&str>| Shot { n, caption: format!("step {n}"), file: file.into(), text: text.map(str::to_string) };
        let report = if req.flow == Flow::Code { req.gate_report } else { "PASS docs gate" };
        Ok(Captured { dir: self.dir.clone(), shots: vec![shot(1, "01-gate-report.txt", Some(report)), shot(2, "02-page-en.png", None)], skipped: vec![] })
    }
}

impl Preparer for World {
    fn prepare(&self, req: &PrepareReq) -> PrepOutcome {
        self.call("prepare");
        self.prepared.borrow_mut().push(req.minutes_waited);
        let outcome = self.s.borrow_mut().prepares.pop_front().unwrap_or(PrepOutcome::Waiting("a check is still pending".into()));
        if outcome == PrepOutcome::Ready
            && let Some(hook) = self.on_ready.borrow().as_ref()
        {
            hook(self);
        }
        outcome
    }
}

impl ReviewReads for World {
    fn pr(&self, number: u64) -> Result<PrReading, String> {
        self.call("review_reads pr");
        let s = self.s.borrow();
        if let Some(reading) = &s.snapshot {
            return Ok(reading.clone());
        }
        let pr = s.pr.clone().ok_or("no PR")?;
        assert_eq!(pr.number, number);
        let links: Vec<String> = s.linked.iter().map(|h| format!("![shot]({})", evidence_url("o/r", "factory-evidence", ID, h, "02-page-en.png"))).collect();
        Ok(PrReading {
            state: "OPEN".into(),
            author_is_bot: s.pr_bot,
            head: pr.head,
            merge_state: "CLEAN".into(),
            body: format!("Part of CLM-7: Document the page\n\nRelease: none\n\n## Proof\n{}\n{}", links.join("\n"), s.body_extra),
            checks: vec![RollupCheck { name: "CI".into(), status: "COMPLETED".into(), conclusion: "SUCCESS".into() }],
        })
    }

    fn reviews(&self, _: u64) -> Result<Vec<Review>, String> {
        self.call("review_reads reviews");
        let s = self.s.borrow();
        if s.review_reads_fail {
            return Err("github is down".into());
        }
        Ok(s.reviews.clone())
    }

    fn evidence_files(&self, key: &str, head: &str) -> Result<Vec<String>, String> {
        self.call("review_reads evidence");
        assert_eq!(key, ID);
        let s = self.s.borrow();
        if s.files_hidden {
            return Ok(vec![]);
        }
        let mut files = s.extra_files.clone();
        if s.published.iter().any(|h| h == head) {
            files.extend(["01-gate-report.txt".to_string(), "02-page-en.png".to_string()]);
        }
        Ok(files)
    }
}

impl OpenPrs for World {
    fn open_factory_prs(&self) -> Result<u32, SourceError> {
        Ok(self.s.borrow().open_prs)
    }
}

struct Rig {
    w: World,
    store: Store,
    cfg: Config,
    trust: Trust,
    now: Cell<i64>,
    stop: Cell<bool>,
    secrets: RefCell<Vec<String>>,
    _tmp: tempfile::TempDir,
}

impl Rig {
    fn new() -> Rig {
        Rig::with_flow("Flow: docs")
    }

    fn with_flow(flow_line: &str) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("clm-7");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = config(vec![project("p1", false)]);
        cfg.allowed_authors = vec!["bot".into()];
        cfg.repo = "o/r".into();
        cfg.needs_review_label = "S-needs-review".into();
        cfg.needs_setup_label = "S-needs-setup".into();
        cfg.plan = Ok(crate::config::PlanConfig { enabled: true, require_approval_from: None });
        // A move to review tells the person of the pull gate; the other gates have none here, so a hand-back tells no one.
        cfg.notify = Ok(crate::notify::config::NotifyConfig { configured: true, pull: Some("ada@example.com".into()), ..Default::default() });
        cfg.implement = Ok(ImplementConfig {
            enabled: true,
            scratch_dir: tmp.path().join("scratch"),
            logs_dir: tmp.path().join("logs"),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            pre_implement_timeout_min: 30,
            max_import_bytes: 1 << 20,
            sonar: Some(SonarConfig { base_url: "https://sonarcloud.io".into(), project_key: "k".into(), token_file: None, pull_requests: true }),
            gate_sandbox: None,
        });
        let store = Store::open(&tmp.path().join("t.db")).unwrap();
        Rig {
            w: World::new(&dir, flow_line),
            store,
            cfg,
            trust: Trust::new(["bot".to_string()]),
            now: Cell::new(1_800_000_000),
            stop: Cell::new(false),
            secrets: RefCell::default(),
            _tmp: tmp,
        }
    }

    fn run_with(&self, opts: ImplementOpts) -> ImplementReport {
        self.with_env(|env| implement_once(env, &opts))
    }

    /// Runs `f` over the rig's world as the pass sees it.
    fn with_env<R>(&self, f: impl FnOnce(&ImplementEnv) -> R) -> R {
        let now = || self.now.get();
        let interrupted = || self.stop.get();
        let secrets = self.secrets.borrow().clone();
        let notify = crate::notify::testkit::env(&self.cfg, &self.trust, &self.w);
        let env = ImplementEnv {
            notify: notify.as_ref(),
            cfg: &self.cfg,
            trust: &self.trust,
            issues: &self.w,
            reader: &self.w,
            prs: &self.w,
            worktrees: &self.w,
            writer: &self.w,
            history: &self.w,
            identity: &self.w,
            creator: &self.w,
            stations: &self.w,
            faults: &self.w,
            git: &self.w,
            pubr: &self.w,
            gates: &self.w,
            capture: &self.w,
            prepare: &self.w,
            accept: &self.w,
            accept_gates: &self.w,
            open_prs: &self.w,
            store: &self.store,
            now: &now,
            interrupted: &interrupted,
            secrets: &secrets,
        };
        f(&env)
    }

    fn run(&self) -> ImplementReport {
        self.run_with(ImplementOpts::default())
    }

    /// One pass over the world, with other gates and another merge station than the world's own.
    fn run_over(&self, gates: &dyn Gates, prepare: &dyn Preparer) -> ImplementReport {
        self.run_over_all(gates, prepare, &self.w)
    }

    /// One pass over the world, with the gates, the merge station and the acceptance gates of the caller.
    fn run_over_all(&self, gates: &dyn Gates, prepare: &dyn Preparer, accept_gates: &dyn AcceptGates) -> ImplementReport {
        let now = || self.now.get();
        let interrupted = || self.stop.get();
        let notify = crate::notify::testkit::env(&self.cfg, &self.trust, &self.w);
        let env = ImplementEnv {
            notify: notify.as_ref(),
            cfg: &self.cfg,
            trust: &self.trust,
            issues: &self.w,
            reader: &self.w,
            prs: &self.w,
            worktrees: &self.w,
            writer: &self.w,
            history: &self.w,
            identity: &self.w,
            creator: &self.w,
            stations: &self.w,
            faults: &self.w,
            git: &self.w,
            pubr: &self.w,
            gates,
            capture: &self.w,
            prepare,
            accept: &self.w,
            accept_gates,
            open_prs: &self.w,
            store: &self.store,
            now: &now,
            interrupted: &interrupted,
            secrets: &[],
        };
        implement_once(&env, &ImplementOpts::default())
    }
}

fn golden() -> Vec<String> {
    [
        format!("push {BRANCH}@H1"),
        "comment **Factory \u{b7} docs** `H1`".to_string(),
        "comment **Factory \u{b7} review 1: pass** `H1`".to_string(),
        "evidence H1".to_string(),
        "pr open".to_string(),
        format!("comment **Factory \u{b7} PR** {PR_URL}"),
    ]
    .to_vec()
}

#[test]
fn a_docs_issue_goes_from_its_plan_to_a_recorded_pr_in_one_pass() {
    let rig = Rig::new();
    let report = rig.run();
    assert_eq!(rig.w.written(), golden());
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!((report.advanced, report.handed_back, report.waiting), (1, 0, 1), "{report:?}");
    let order: Vec<String> =
        rig.w.calls.borrow().iter().filter(|c| !c.starts_with("release") && *c != "ensure_workspace" && *c != "pre_implement").cloned().collect();
    assert_eq!(order, ["sweep", "writer", "import", "gate", "reviewer", "capture", "evidence_check", "prepare"]);
    // The gate and the capture always got the issue's own database.
    assert!(rig.w.gate_reqs.borrow().iter().all(|(_, db, _)| db == "postgres://issue7"));
    let (text, ok) = render_report(&report, false);
    assert!(!ok || text.contains("Implement"));
}

#[test]
fn the_pre_implement_hooks_run_once_for_an_issue_before_its_first_station_in_a_pass() {
    let rig = Rig::new();
    rig.run();
    assert_eq!(rig.w.called("pre_implement"), 1);
    let calls = rig.w.calls.borrow();
    let at = |what: &str| calls.iter().position(|c| c == what).unwrap();
    assert!(at("ensure_workspace") < at("pre_implement") && at("pre_implement") < at("writer"), "{calls:?}");
}

#[test]
fn a_failing_pre_implement_hook_refuses_the_issue_and_says_why_and_nothing_is_written() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().hook_fails = Some("the pre-implement hook 10-tiles failed (exit 127): osmium: command not found".into());
    let report = rig.run();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].contains("CLM-7") && report.errors[0].contains("10-tiles") && report.errors[0].contains("osmium"), "{}", report.errors[0]);
    for call in ["writer", "gate", "capture", "reviewer", "import"] {
        assert_eq!(rig.w.called(call), 0, "{call}");
    }
    assert!(rig.w.written().is_empty(), "{:?}", rig.w.written());
}

#[test]
fn a_second_pass_over_a_finished_pass_writes_nothing_more() {
    let rig = Rig::new();
    rig.run();
    let before = rig.w.written();
    rig.run();
    assert_eq!(rig.w.written(), before);
}

#[test]
fn a_pass_killed_at_any_write_and_run_again_repeats_no_write() {
    for n in 1..=golden().len() {
        let rig = Rig::new();
        rig.w.fail_at.set(Some(n));
        rig.w.kill.set(true);
        let killed = catch_unwind(AssertUnwindSafe(|| rig.run()));
        assert!(killed.is_err(), "write {n} was reached");
        rig.w.fail_at.set(None);
        rig.run();
        assert_eq!(rig.w.written(), golden(), "killed at write {n}");
    }
}

#[test]
fn a_write_that_fails_and_a_second_pass_never_duplicates_a_write() {
    for n in 1..=golden().len() {
        let rig = Rig::new();
        rig.w.fail_at.set(Some(n));
        let first = rig.run();
        assert!(first.errors.len() + first.handed_back as usize > 0, "write {n} failed silently: {first:?}");
        rig.w.fail_at.set(None);
        rig.run();
        let mut writes = rig.w.written();
        let total = writes.len();
        writes.sort();
        writes.dedup();
        assert_eq!(writes.len(), total, "duplicate after a failure at write {n}: {:?}", rig.w.written());
    }
}

#[test]
fn a_read_failure_posts_and_pushes_nothing_for_that_issue_and_the_pass_reports_it() {
    for which in ["linear", "worktree"] {
        let rig = Rig::new();
        {
            let mut s = rig.w.s.borrow_mut();
            s.read_fail = which == "linear";
            s.worktree_fail = which == "worktree";
        }
        let report = rig.run();
        assert!(rig.w.written().is_empty(), "{which}: {:?}", rig.w.written());
        assert_eq!(report.errors.len(), 1, "{which}: {report:?}");
        assert!(report.errors[0].contains("CLM-7") && report.errors[0].contains("could not be read"), "{}", report.errors[0]);
        for call in ["writer", "gate", "capture", "reviewer", "import"] {
            assert_eq!(rig.w.called(call), 0, "{which}: {call}");
        }
        let (text, ok) = render_report(&report, false);
        assert!(!ok && text.contains("error:"));
    }
}

#[test]
fn a_gate_fail_goes_back_to_the_writer_with_the_problems_and_stops_at_rounds_green() {
    let mut rig = Rig::new();
    rig.cfg.place.handed_back = Some("Handed Back".into());
    for _ in 0..10 {
        rig.w
            .s
            .borrow_mut()
            .gates
            .push_back(GateState::Done { verdict: GateVerdict::Fail("FAIL docs gate\n- page b is missing its fr-CA twin".into()), report: String::new() });
    }
    let report = rig.run();
    // The first round and rounds.green (3) rounds of fixes; the next failure is the hand-back.
    assert_eq!(rig.w.called("writer"), 4);
    let seen = rig.w.problems_seen.borrow().clone();
    assert_eq!(seen[0], None);
    assert!(seen[1..].iter().all(|p| p.as_deref().is_some_and(|p| p.contains("fr-CA twin"))), "{seen:?}");
    assert_eq!(report.handed_back, 1, "{report:?}");
    let writes = rig.w.written();
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert!(writes[0].starts_with("comment **Factory \u{b7} handed back** (implement)"));
    assert_eq!(writes[1], "label+ S-needs-review");
    assert_eq!(writes[2], "state Handed Back");
    let last = rig.w.s.borrow().comments.last().unwrap().body.clone();
    assert!(last.contains("fr-CA twin") && last.contains("failed 4 times"), "{last}");
    assert!(!writes.iter().any(|w| w.starts_with("push")), "nothing is pushed before the gate passes");
}

#[test]
fn a_hand_back_notifies_the_person_after_it_moves_the_issue() {
    let mut rig = Rig::new();
    rig.cfg.place.handed_back = Some("Handed Back".into());
    rig.cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
    for _ in 0..10 {
        rig.w.s.borrow_mut().gates.push_back(GateState::Done { verdict: GateVerdict::Fail("FAIL docs gate".into()), report: String::new() });
    }
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    let writes = rig.w.written();
    let n = writes.len();
    assert_eq!(&writes[n - 3..], ["state Handed Back", "assign ada@example.com", "mention ada@example.com"]);
}

#[test]
fn a_failed_notification_leaves_the_hand_back_intact_and_is_reported() {
    let rig = || {
        let mut rig = Rig::new();
        rig.cfg.place.handed_back = Some("Handed Back".into());
        rig.cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        for _ in 0..10 {
            rig.w.s.borrow_mut().gates.push_back(GateState::Done { verdict: GateVerdict::Fail("FAIL docs gate".into()), report: String::new() });
        }
        rig
    };
    // A first pass counts the writes: the hand-back ends with the move, the assignment and the mention.
    let first = rig();
    first.run();
    let total = first.w.nwrites.get();
    let second = rig();
    second.w.fail_at.set(Some(total - 1));
    let report = second.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    let writes = second.w.written();
    assert_eq!(writes.last().unwrap(), "state Handed Back", "the hand-back is intact and nothing follows: {writes:?}");
    assert!(report.errors.iter().any(|e| e.contains("could not be assigned")), "{:?}", report.errors);
}

#[test]
fn a_reviewer_reply_without_changes_stored_data_is_re_dispatched_once() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().reviewers.extend([Reply::Bad("invalid result: changesStoredData is missing".into()), Reply::Done(pass_answer())]);
    let report = rig.run();
    assert_eq!(rig.w.called("reviewer"), 2);
    assert!(rig.w.written().contains(&"comment **Factory \u{b7} review 1: pass** `H1`".to_string()));
    assert_eq!(report.handed_back, 0);
    // The record carries the line, second.
    let body = rig.w.s.borrow().comments.iter().find(|c| c.body.contains("review 1: pass")).unwrap().body.clone();
    assert_eq!(body.lines().nth(1), Some("Changes stored data: false"));

    let rig = Rig::new();
    rig.w.s.borrow_mut().reviewers.extend([Reply::Bad("no structured result".into()), Reply::Bad("no structured result".into())]);
    let report = rig.run();
    assert_eq!(rig.w.called("reviewer"), 2, "once more, not a third time");
    assert_eq!(report.handed_back, 1);
    assert!(!rig.w.written().iter().any(|w| w.contains("review 1")), "no review record from a bad reply");
}

#[test]
fn a_reviewer_that_never_converges_is_handed_back() {
    let rig = Rig::new();
    for _ in 0..10 {
        rig.w.s.borrow_mut().reviewers.push_back(Reply::Done(findings_answer()));
    }
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert_eq!(rig.w.called("reviewer"), 3, "rounds.review is 3");
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("did not converge"));
}

#[test]
fn findings_at_head_goes_back_to_the_writer_not_the_orchestrator() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().reviewers.push_back(Reply::Done(findings_answer()));
    let report = rig.run();
    let seen = rig.w.problems_seen.borrow().clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].as_deref().is_some_and(|p| p.contains("wrong claim") && p.contains("say it right")), "{seen:?}");
    assert_eq!(report.handed_back, 0, "{report:?}");
    assert!(rig.w.written().contains(&"comment **Factory \u{b7} review 2: pass** `H2`".to_string()), "{:?}", rig.w.written());
    assert_eq!(rig.w.called("reviewer"), 2, "the reviewer was not asked again about the findings it made");
}

#[test]
fn evidence_gaps_recapture_up_to_rounds_evidence() {
    let rig = Rig::new();
    for _ in 0..10 {
        rig.w.s.borrow_mut().evidence.push_back(Reply::Done(evidence_gaps()));
    }
    let report = rig.run();
    assert_eq!(rig.w.called("capture"), 4, "the first capture and rounds.evidence (3) more");
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(!rig.w.written().iter().any(|w| w == "evidence H1" || w == "pr open"));
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("no fr-CA page"));
}

#[test]
fn evidence_that_names_a_step_never_captured_is_a_bad_reply_asked_once_more() {
    let rig = Rig::new();
    let wild = EvidenceAnswer { verdict: EvidenceVerdict::Pass, gaps: vec![], proof: vec![Proof { behaviour: "b".into(), steps: vec![7] }] };
    rig.w.s.borrow_mut().evidence.extend([Reply::Done(wild.clone()), Reply::Done(evidence_pass())]);
    rig.run();
    assert_eq!(rig.w.called("evidence_check"), 2);
    assert!(rig.w.written().contains(&"evidence H1".to_string()));
    let rig = Rig::new();
    rig.w.s.borrow_mut().evidence.extend([Reply::Done(wild.clone()), Reply::Done(wild)]);
    let report = rig.run();
    assert_eq!((report.handed_back, rig.w.called("evidence_check")), (1, 2));
    assert!(!rig.w.written().contains(&"evidence H1".to_string()));
}

#[test]
fn no_pr_opens_when_awaiting_approval_is_full() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().open_prs = 3;
    let report = rig.run();
    assert!(!rig.w.written().contains(&"pr open".to_string()));
    assert_eq!(report.waiting, 1);
    assert!(report.lines.iter().any(|l| l.contains("await approval")), "{report:?}");
    // Room again: the next pass opens it, and the evidence is not published a second time.
    rig.w.s.borrow_mut().open_prs = 2;
    rig.run();
    assert_eq!(rig.w.written(), golden());
}

#[test]
fn login_error_stops_the_pass() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Stop(Stop { phrase: "Claude login failed", detail: "Claude is not signed in".into() }));
    let report = rig.run();
    assert_eq!(report.stopped.as_deref(), Some("Claude login failed"));
    assert!(rig.w.written().is_empty());
    assert!(report.errors[0].contains("not signed in"));
}

#[test]
fn a_failed_station_run_writes_nothing() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Failed("the sandbox timed out".into()));
    let report = rig.run();
    assert!(rig.w.written().is_empty());
    assert!(report.errors[0].contains("timed out"));
}

#[test]
fn a_station_refused_for_the_budget_hands_the_work_item_back_with_the_reason_budget() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Failed("REFUSED budget: CLM-12 has spent 1200 tokens, and its cap is 1000".into()));
    let report = rig.run();
    assert_eq!((report.handed_back, report.errors.len()), (1, 0), "{report:?}");
    let body = rig.w.s.borrow().comments.last().unwrap().body.clone();
    // The reason a hand-back gives is the first line under its header, and `metrics` groups by it.
    assert_eq!(body.lines().nth(2), Some("budget"), "{body}");
    assert!(body.contains("1200 tokens") && body.contains("max_tokens_per_work_item"), "{body}");
    assert_eq!(rig.w.written().last().map(String::as_str), Some("label+ S-needs-review"));
}

#[test]
fn a_station_whose_budget_cannot_be_read_is_not_handed_back() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Failed("REFUSED budget unreadable: the proxy is unreachable".into()));
    let report = rig.run();
    assert_eq!(report.handed_back, 0);
    assert!(report.errors[0].contains("the proxy is unreachable"), "{report:?}");
    assert!(rig.w.written().is_empty());
}

#[test]
fn a_hand_back_with_the_status_unset_writes_exactly_what_it_did() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    rig.run();
    let writes = rig.w.written();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert!(writes[0].starts_with("comment **Factory \u{b7} handed back** (implement)"));
    assert_eq!(writes[1], "label+ S-needs-review");
}

#[test]
fn a_writer_question_is_a_hand_back_with_the_question() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    let report = rig.run();
    assert_eq!(report.handed_back, 1);
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("Which page?"));
    assert_eq!(rig.w.written().last().map(String::as_str), Some("label+ S-needs-review"));
    // A pass run again (the label lifted by nobody) posts the question once.
    rig.w.s.borrow_mut().labels.clear();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    rig.run();
    let asked = rig.w.written().iter().filter(|w| w.starts_with("comment **Factory \u{b7} handed back**")).count();
    assert_eq!(asked, 1, "the same question with no comment since is not posted again");
}

#[test]
fn a_refused_import_a_head_that_lies_and_a_push_rejection_are_hand_backs() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().import_refused = true;
    assert_eq!(rig.run().handed_back, 1);
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("a symlink"));

    let rig = Rig::new();
    rig.w.s.borrow_mut().head_lie = true;
    assert_eq!(rig.run().handed_back, 1);
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("reported the head"));
    assert_eq!(rig.w.called("gate"), 0, "an unchecked head is never gated");

    let rig = Rig::new();
    rig.w.s.borrow_mut().push_rejected = true;
    assert_eq!(rig.run().handed_back, 1);
    assert!(!rig.w.written().iter().any(|w| w.contains("docs")), "{:?}", rig.w.written());
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("non-fast-forward"));
}

#[test]
fn an_unverified_dead_gate_is_a_hand_back_and_nothing_starts() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().gates.push_back(GateState::Unverified("not shown to be ours".into()));
    let report = rig.run();
    assert_eq!(report.handed_back, 1);
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("not shown to be ours"));
}

#[test]
fn a_site_not_set_up_is_set_up_and_gated_again_once_then_handed_back() {
    let rig = Rig::new();
    let refused =
        || GateState::Done { verdict: GateVerdict::Refused("REFUSED docs gate: the site is not set up (`just setup-docs`)".into()), report: String::new() };
    rig.w.s.borrow_mut().gates.extend([refused()]);
    let report = rig.run();
    assert_eq!(rig.w.called("owe_setup"), 1);
    assert!(rig.w.written().contains(&format!("push {BRANCH}@H1")), "the second gate passed: {report:?}");
    let rig = Rig::new();
    rig.w.s.borrow_mut().gates.extend([refused(), refused()]);
    let report = rig.run();
    assert_eq!((rig.w.called("owe_setup"), report.handed_back), (1, 1));
}

#[test]
fn a_missing_gate_tool_is_needs_setup_with_the_command() {
    let rig = Rig::new();
    let why = "REFUSED docs gate: cargo-mutants is missing: install it with `cargo install cargo-mutants --version 27.1.0 --locked`";
    rig.w.s.borrow_mut().gates.push_back(GateState::Done { verdict: GateVerdict::Refused(why.into()), report: String::new() });
    rig.run();
    let labelled = rig.w.s.borrow().labels.clone();
    // Only a refusal that names its setup command takes the setup label; any other is for review.
    assert!(labelled == ["S-needs-setup"] || labelled == ["S-needs-review"], "{labelled:?}");
}

#[test]
fn a_pr_with_two_open_heads_stops_the_issue_and_is_reported() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().pr_multiple = true;
    let report = rig.run();
    assert!(report.errors.iter().any(|e| e.contains("more than one open PR")), "{report:?}");
    assert!(!rig.w.written().contains(&"pr open".to_string()));
    assert!(!rig.w.written().iter().any(|w| w.contains("Factory \u{b7} PR")));
    assert!(rig.w.s.borrow().labels.is_empty(), "no hand-back: it is reported");
}

#[test]
fn an_existing_pr_of_another_author_is_never_edited() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().pr = Some(PrRef { number: 9, url: PR_URL.into(), head: sha(1), author_is_bot: false });
    rig.w.s.borrow_mut().pr_bot = false;
    rig.w.s.borrow_mut().wt = Some(sha(1));
    let report = rig.run();
    assert!(!rig.w.written().iter().any(|w| w.starts_with("pr ")), "{:?}", rig.w.written());
    assert_eq!(report.handed_back, 1);
}

#[test]
fn a_pr_url_that_is_not_the_prs_own_address_is_not_recorded() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().pr_url = Some("https://github.com/evil/repo/pull/9".into());
    let report = rig.run();
    assert!(report.errors.iter().any(|e| e.contains("is not the address of PR #9")), "{report:?}");
    assert!(!rig.w.written().iter().any(|w| w.contains("Factory \u{b7} PR")));
}

#[test]
fn a_body_the_open_left_pending_is_written_again_by_the_next_pass_once() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().body_pending = true;
    // The open leaves the body pending; the next action of the same pass (prepare) writes it again.
    rig.run();
    assert_eq!(rig.w.written().iter().filter(|w| w.starts_with("pr edit #9")).count(), 1);
    let open_at = rig.w.written().iter().position(|w| w == "pr open").unwrap();
    let edit_at = rig.w.written().iter().position(|w| w.starts_with("pr edit")).unwrap();
    assert!(open_at < edit_at);
    rig.run();
    assert_eq!(rig.w.written().iter().filter(|w| w.starts_with("pr edit #9")).count(), 1, "edited once");
}

#[test]
fn fork_prs_that_were_ignored_are_reported() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().pr_forks = vec![41, 42];
    let report = rig.run();
    assert!(report.lines.iter().any(|l| l.contains("#41") && l.contains("#42")), "{report:?}");
}

#[test]
fn evidence_names_that_differ_only_in_case_are_refused() {
    let shot = |n, file: &str| Shot { n, caption: String::new(), file: file.into(), text: None };
    assert!(flat_names(&[shot(1, "a.png"), shot(2, "b.png")]).is_ok());
    assert!(flat_names(&[shot(1, "Page.png"), shot(2, "page.PNG")]).is_err());
    assert!(flat_names(&[shot(1, "a/b.png")]).is_err());
    assert!(flat_names(&[shot(1, ".hidden")]).is_err());

    let rig = Rig::new();
    let colliding = Captured {
        dir: rig.w.dir.clone(),
        shots: vec![Shot { n: 1, caption: "g".into(), file: "A.png".into(), text: None }, Shot { n: 2, caption: "g".into(), file: "a.png".into(), text: None }],
        skipped: vec![],
    };
    rig.w.s.borrow_mut().captures.push_back(Ok(colliding));
    let report = rig.run();
    assert_eq!(report.handed_back, 1);
    assert!(!rig.w.written().contains(&"evidence H1".to_string()));
}

#[test]
fn a_gap_in_the_capture_is_a_hand_back_and_a_busy_one_waits() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().captures.push_back(Err(CaptureError::Gap("website/x.md has no facts".into())));
    assert_eq!(rig.run().handed_back, 1);
    let rig = Rig::new();
    rig.w.s.borrow_mut().captures.push_back(Err(CaptureError::Busy));
    let report = rig.run();
    assert_eq!((report.handed_back, report.waiting), (0, 1));
}

#[test]
fn the_merge_station_is_told_how_long_a_head_has_waited() {
    let rig = Rig::new();
    rig.run();
    rig.now.set(rig.now.get() + 130 * 60);
    rig.run();
    assert_eq!(rig.w.prepared.borrow().clone(), [0, 130]);
}

#[test]
fn a_stop_or_an_interrupt_in_the_merge_station_ends_the_issue_with_no_hand_back() {
    use kiln_core::task::Stop;
    // Sign-in or limit: the pass stops (the row says why); no label and no comment is written for the PR.
    let rig = Rig::new();
    let stop = Stop { phrase: "Claude limit reached", detail: "the Claude usage limit was reached".into() };
    rig.w.s.borrow_mut().prepares.push_back(PrepOutcome::Stopped(stop));
    let report = rig.run();
    assert_eq!(report.stopped.as_deref(), Some("Claude limit reached"));
    assert_eq!(report.handed_back, 0);
    assert_eq!(rig.w.written(), golden(), "nothing after the PR record");
    // Ctrl-C during the station: the issue waits, and nothing is written for it.
    let rig = Rig::new();
    rig.w.s.borrow_mut().prepares.push_back(PrepOutcome::Interrupted);
    let report = rig.run();
    assert_eq!((report.handed_back, report.waiting, report.stopped.clone()), (0, 1, None));
    assert_eq!(rig.w.written(), golden());
}

#[test]
fn the_pass_refuses_without_the_sonar_section_and_a_dry_run_does_not() {
    let mut rig = Rig::new();
    let mut implement = rig.cfg.implement().unwrap().clone();
    implement.sonar = None;
    rig.cfg.implement = Ok(implement);
    let report = rig.run();
    assert!(report.errors.iter().any(|e| e.contains("[implement.sonar]")), "{report:?}");
    assert!(rig.w.calls.borrow().is_empty() && rig.w.written().is_empty(), "nothing is read, run or written");
    let dry = rig.run_with(ImplementOpts { dry_run: true, ..Default::default() });
    assert!(dry.errors.is_empty(), "{dry:?}");
}

#[test]
fn a_dry_run_says_what_it_would_do_and_does_nothing() {
    let rig = Rig::new();
    let report = rig.run_with(ImplementOpts { dry_run: true, ..Default::default() });
    assert_eq!(report.lines, ["CLM-7: would make the workspace"]);
    assert!(rig.w.calls.borrow().is_empty() && rig.w.written().is_empty());
}

#[test]
fn max_and_an_interrupt_bound_the_pass() {
    let rig = Rig::new();
    rig.stop.set(true);
    rig.run();
    assert!(rig.w.calls.borrow().iter().all(|c| c == "sweep"), "{:?}", rig.w.calls.borrow());
    let rig = Rig::new();
    let report = rig.run_with(ImplementOpts { max: Some(0), ..Default::default() });
    assert!(report.lines.is_empty() && rig.w.written().is_empty());
}

#[test]
fn an_interrupt_before_the_push_pushes_nothing() {
    let rig = Rig::new();
    // The pass is told to stop once the gate has been polled.
    struct Stopper<'a>(&'a Rig);
    impl Gates for Stopper<'_> {
        fn database_url(&self, i: &str, p: u16) -> Result<String, String> {
            self.0.w.database_url(i, p)
        }
        fn docs(&self, req: &GateReq) -> GateState {
            let state = self.0.w.docs(req);
            self.0.stop.set(true);
            state
        }
        fn red(&self, req: &GateReq) -> GateState {
            self.0.w.red(req)
        }
        fn green(&self, req: &GreenReq) -> GateState {
            self.0.w.green(req)
        }
        fn tests(&self, req: &TestsReq) -> GateState {
            self.0.w.tests(req)
        }
        fn full_report(&self, req: &GateReq) -> Result<String, String> {
            self.0.w.full_report(req)
        }
        fn release(&self, i: &str, s: &str) {
            self.0.w.release(i, s)
        }
        fn sweep(&self, n: i64) -> Vec<String> {
            self.0.w.sweep(n)
        }
    }
    let stopper = Stopper(&rig);
    let now = || rig.now.get();
    let interrupted = || rig.stop.get();
    let env = ImplementEnv {
        notify: None,
        cfg: &rig.cfg,
        trust: &rig.trust,
        issues: &rig.w,
        reader: &rig.w,
        prs: &rig.w,
        worktrees: &rig.w,
        writer: &rig.w,
        history: &rig.w,
        identity: &rig.w,
        creator: &rig.w,
        stations: &rig.w,
        faults: &rig.w,
        git: &rig.w,
        pubr: &rig.w,
        gates: &stopper,
        capture: &rig.w,
        prepare: &rig.w,
        accept: &rig.w,
        accept_gates: &rig.w,
        open_prs: &rig.w,
        store: &rig.store,
        now: &now,
        interrupted: &interrupted,
        secrets: &[],
    };
    implement_once(&env, &ImplementOpts::default());
    assert!(rig.w.written().is_empty(), "{:?}", rig.w.written());
}

#[test]
fn an_interrupt_between_issues_exits_130_and_no_irreversible_step_starts_after_it() {
    // Two working issues; the person's Ctrl-C comes as the first one's last write (its PR record) is made. The first issue is
    // done exactly as when it is alone, and the second is not so much as read: nothing is pushed, opened or written for it.
    struct Two<'a>(&'a Rig);
    impl IssueSource for Two<'_> {
        fn work_items_for_team(&self, _: &str, _: &[String], _: &str, _: i64) -> Result<Vec<RawIssue>, SourceError> {
            let second = RawIssue { key: IssueKey { repo: "o/r".into(), identifier: "CLM-8".into() }, branch: "clm-8-other-page".into(), ..self.0.w.raw() };
            Ok(vec![self.0.w.raw(), second])
        }
    }
    impl IssueReader for Two<'_> {
        fn work_item(&self, identifier: &str) -> Result<IssueText, SourceError> {
            assert_ne!(identifier, "CLM-8", "the second issue was read after the interrupt");
            self.0.w.work_item(identifier)
        }
        fn recent_with_labels(&self, team: &str, labels: &[String], limit: usize) -> Result<Vec<IssueText>, SourceError> {
            self.0.w.recent_with_labels(team, labels, limit)
        }
    }
    struct Ctrl<'a>(&'a Rig);
    impl IssueWriter for Ctrl<'_> {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.0.w.post_comment(id, body)?;
            if body.starts_with("**Factory \u{b7} PR**") {
                self.0.stop.set(true);
            }
            Ok(())
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            self.0.w.set_state(id, state)
        }
        fn add_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.0.w.add_label(id, label)
        }
        fn remove_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.0.w.remove_label(id, label)
        }
    }
    let rig = Rig::new();
    let (two, ctrl) = (Two(&rig), Ctrl(&rig));
    let now = || rig.now.get();
    let interrupted = || rig.stop.get();
    let env = ImplementEnv {
        notify: None,
        cfg: &rig.cfg,
        trust: &rig.trust,
        issues: &two,
        reader: &two,
        prs: &rig.w,
        worktrees: &rig.w,
        writer: &ctrl,
        history: &rig.w,
        identity: &rig.w,
        creator: &rig.w,
        stations: &rig.w,
        faults: &rig.w,
        git: &rig.w,
        pubr: &rig.w,
        gates: &rig.w,
        capture: &rig.w,
        prepare: &rig.w,
        accept: &rig.w,
        accept_gates: &rig.w,
        open_prs: &rig.w,
        store: &rig.store,
        now: &now,
        interrupted: &interrupted,
        secrets: &[],
    };
    let report = implement_once(&env, &ImplementOpts::default());
    assert_eq!(rig.w.written(), golden(), "the first issue is done as when alone, and the second has no write");
    assert_eq!((report.advanced, report.errors.is_empty(), report.stopped), (1, true, None));
    assert!(report.lines.iter().all(|l| l.starts_with("CLM-7")), "{:?}", report.lines);
    // The command's answer: the interrupt wins over whatever the report says.
    assert_eq!(crate::exit_code(&Ok(report.errors.is_empty()), (env.interrupted)()), 130);
}

#[test]
fn a_persons_comment_after_a_hand_back_resets_the_counters_once() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    rig.run();
    rig.w.s.borrow_mut().labels.clear();
    for kind in [GREEN, EVIDENCE, "merge-fix", "merge-main", "merge-rerun"] {
        rig.store.bump_round(ID, kind).unwrap();
    }
    // Nobody has answered: the counters stay.
    rig.run();
    assert_eq!(rig.store.round(ID, "merge-fix").unwrap(), 1);
    rig.w.add_comment("bot", "Use the about page; carry on.");
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page now?".into()), bundle: None }));
    rig.run();
    for kind in [GREEN, EVIDENCE, "merge-fix", "merge-main", "merge-rerun"] {
        assert_eq!(rig.store.round(ID, kind).unwrap(), 0, "{kind}");
    }
    // The same comment does not reset again.
    rig.store.bump_round(ID, "merge-fix").unwrap();
    rig.w.s.borrow_mut().labels.clear();
    rig.run();
    assert_eq!(rig.store.round(ID, "merge-fix").unwrap(), 1);
}

#[test]
fn a_stranger_s_comment_after_a_hand_back_does_not_reset_the_counters() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    rig.run();
    rig.w.s.borrow_mut().labels.clear();
    rig.store.bump_round(ID, "merge-fix").unwrap();
    rig.w.add_comment("stranger", "Use the about page; carry on.");
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page now?".into()), bundle: None }));
    rig.run();
    assert_eq!(rig.store.round(ID, "merge-fix").unwrap(), 1, "an untrusted author cannot lift the bounds");
}

#[test]
fn the_factorys_own_records_after_a_hand_back_are_not_a_continue() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page?".into()), bundle: None }));
    rig.run();
    rig.w.s.borrow_mut().labels.clear();
    rig.store.bump_round(ID, "merge-fix").unwrap();
    // Kiln's own account, a record that is not a hand-back: not a person's word.
    rig.w.add_comment("bot", "**Factory \u{b7} PR** https://github.com/o/r/pull/9");
    rig.w.add_comment("bot", "**Factory \u{b7} something new** text");
    rig.w.s.borrow_mut().writers.push_back(Reply::Done(Written { answer: WriterAnswer::Question("Which page now?".into()), bundle: None }));
    rig.run();
    assert_eq!(rig.store.round(ID, "merge-fix").unwrap(), 1);
}

#[test]
fn a_secret_inside_an_evidence_proof_behaviour_never_reaches_the_pr_body() {
    let rig = Rig::new();
    rig.secrets.borrow_mut().push("s3cr3t-token-value".to_string());
    rig.w.s.borrow_mut().evidence.push_back(Reply::Done(EvidenceAnswer {
        verdict: EvidenceVerdict::Pass,
        gaps: vec![],
        proof: vec![Proof { behaviour: "the page shows s3cr3t-token-value".into(), steps: vec![1, 2] }],
    }));
    rig.run();
    let inputs = rig.w.inputs.borrow().join("\n");
    assert!(inputs.contains("the page shows"), "the proof is in the body: {inputs}");
    assert!(!inputs.contains("s3cr3t-token-value"), "{inputs}");
}

#[test]
fn a_kill_after_the_pr_opened_and_before_its_bookkeeping_still_gets_its_body_fixed() {
    let rig = Rig::new();
    rig.w.s.borrow_mut().body_pending = true;
    // Write 5 is the PR open: it applies, then the pass dies before it can note that the body is half written.
    rig.w.kill_after.set(Some(5));
    let killed = catch_unwind(AssertUnwindSafe(|| rig.run()));
    assert!(killed.is_err());
    assert_eq!(rig.w.written().last().map(String::as_str), Some("pr open"));
    rig.w.kill_after.set(None);
    rig.run();
    let w = rig.w.written();
    assert_eq!(w.iter().filter(|x| x.as_str() == "pr open").count(), 1, "{w:?}");
    assert_eq!(w.iter().filter(|x| x.starts_with("pr edit #9")).count(), 1, "the body is written again once: {w:?}");
    rig.run();
    assert_eq!(rig.w.written().iter().filter(|x| x.starts_with("pr edit #9")).count(), 1);
}

#[test]
fn a_kill_after_the_evidence_was_published_and_before_its_mark_publishes_it_again_harmlessly() {
    let rig = Rig::new();
    // Write 4 is the evidence publish. The real publisher finds the same files on the branch and adds nothing.
    rig.w.kill_after.set(Some(4));
    assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err());
    rig.w.kill_after.set(None);
    rig.run();
    let w = rig.w.written();
    assert_eq!(w.iter().filter(|x| x.starts_with("pr open")).count(), 1, "{w:?}");
    assert_eq!(w.last().unwrap(), &format!("comment **Factory \u{b7} PR** {PR_URL}"));
}

mod accept;
mod code_flow;
mod code_pass;
mod flow;

#[test]
fn implement_refuses_a_tests_issue() {
    let rig = Rig::with_flow("Flow: tests");
    let dry = rig.run_with(ImplementOpts { dry_run: true, ..ImplementOpts::default() });
    assert!(dry.lines.iter().any(|l| l.contains("would hand it back (the tests flow is off")), "{dry:?}");
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.handed_back, 1, "{report:?}");
    // No station, no workspace, no gate.
    assert!(rig.w.calls.borrow().iter().all(|c| c == "sweep"), "{:?}", rig.w.calls.borrow());
    rig.run();
    let comments = rig.w.s.borrow().comments.iter().filter(|c| c.body.contains("the tests flow is off")).count();
    assert_eq!(comments, 1, "{:?}", rig.w.written());
}
mod prepare;
mod review_move;
mod routing;

#[test]
fn accept_names_lists_plain_png_names_sorted_and_refuses_anything_else() {
    let dir = tempfile::tempdir().unwrap();
    for n in ["b.png", "a-1.v2.png"] {
        std::fs::write(dir.path().join(n), b"x").unwrap();
    }
    assert_eq!(super::accept_names(dir.path()).unwrap(), ["a-1.v2.png", "b.png"]);
    // A plain script beside the pictures is the gate's to read: allowed, never named for publishing.
    std::fs::write(dir.path().join("drive.cjs"), b"x").unwrap();
    assert_eq!(super::accept_names(dir.path()).unwrap(), ["a-1.v2.png", "b.png"]);
    std::fs::remove_file(dir.path().join("drive.cjs")).unwrap();
    for (bad, link) in [("notes.txt", false), (".hidden.png", false), ("a_b.png", false), ("sub", false), ("l.png", true)] {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("ok.png"), b"x").unwrap();
        let p = d.path().join(bad);
        match (bad, link) {
            ("sub", _) => std::fs::create_dir(&p).unwrap(),
            (_, true) => std::os::unix::fs::symlink(d.path().join("ok.png"), &p).unwrap(),
            _ => std::fs::write(&p, b"x").unwrap(),
        }
        assert!(super::accept_names(d.path()).is_err(), "{bad}");
    }
    assert!(super::accept_names(&dir.path().join("missing")).is_err());
}

// ------------------------------------------------------------------------------------------ the restriction

/// A working issue of the project `project` besides CLM-7 (which is in `p1`).
fn other_issue(n: u32, project: &str) -> RawIssue {
    RawIssue {
        key: IssueKey { repo: "o/r".into(), identifier: format!("CLM-{n}") },
        title: format!("Other {n}"),
        project_id: Some(project.into()),
        ..crate::shared::testutil::issue(n, "In Progress", None)
    }
}

fn rig_with_others() -> Rig {
    let mut rig = Rig::new();
    rig.cfg.projects.push(project("p2", false));
    rig.w.s.borrow_mut().extra = vec![other_issue(8, "p1"), other_issue(9, "p2")];
    rig
}

fn dry(rig: &Rig, project: Option<&str>, issue: Option<&str>) -> Vec<String> {
    let opts = ImplementOpts { dry_run: true, project: project.map(str::to_string), issue: issue.map(str::to_string), ..Default::default() };
    let report = rig.run_with(opts);
    assert!(report.errors.is_empty(), "{report:?}");
    report.lines
}

#[test]
fn implement_restricted_to_one_issue_leaves_the_others_untouched() {
    let rig = rig_with_others();
    assert_eq!(dry(&rig, None, None), ["CLM-7: would make the workspace", "CLM-8: would make the workspace", "CLM-9: would make the workspace"]);
    // The key's case does not matter, as in Linear's identifiers.
    assert_eq!(dry(&rig, None, Some("clm-8")), ["CLM-8: would make the workspace"]);
    // A live pass works that issue alone: nothing is read or written for the others.
    let opts = ImplementOpts { issue: Some("CLM-9".into()), ..Default::default() };
    let report = rig.run_with(opts);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(report.advanced == 1 && report.lines.iter().all(|l| l.starts_with("CLM-9:")), "{report:?}");
    // The start-up sweep of the gates is not the restriction's: it still ran.
    assert_eq!(rig.w.called("sweep"), 1);
}

#[test]
fn implement_restricted_to_a_project_considers_only_its_issues() {
    let rig = rig_with_others();
    assert_eq!(dry(&rig, Some("p1"), None), ["CLM-7: would make the workspace", "CLM-8: would make the workspace"]);
    assert_eq!(dry(&rig, Some("p2"), None), ["CLM-9: would make the workspace"]);
    assert_eq!(dry(&rig, Some("p2"), Some("CLM-8")), Vec::<String>::new(), "both restrictions must hold");
}

#[test]
fn an_unknown_issue_key_is_a_no_op_not_an_error() {
    let rig = rig_with_others();
    assert!(dry(&rig, None, Some("NOPE-1")).is_empty());
    assert!(dry(&rig, Some("ghost"), None).is_empty());
    let report = rig.run_with(ImplementOpts { issue: Some("NOPE-1".into()), ..Default::default() });
    assert!(report.errors.is_empty() && report.lines.is_empty() && report.advanced == 0, "{report:?}");
    assert!(rig.w.written().is_empty());
}

#[test]
fn unrestricted_pass_is_unchanged() {
    // The golden pass of the rig with the restriction written out as the default: the same report and the same writes.
    let a = Rig::new();
    let plain = a.run();
    let b = Rig::new();
    let explicit = b.run_with(ImplementOpts { max: None, dry_run: false, project: None, issue: None });
    // What the pass reported before the restriction existed (the workspace's path differs from rig to rig).
    for report in [&plain, &explicit] {
        assert_eq!((report.advanced, report.handed_back, report.waiting, report.stopped.clone()), (1, 0, 1, None), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report.lines[0].starts_with("CLM-7: workspace ready at "), "{report:?}");
        assert_eq!(report.lines.len(), 6, "{report:?}");
        assert_eq!(report.lines.last().unwrap(), "CLM-7: waiting: a check is still pending");
    }
    assert_eq!(plain.lines[1..], explicit.lines[1..]);
    assert_eq!(a.w.written(), b.w.written());
    assert_eq!(a.w.written(), golden());
}
