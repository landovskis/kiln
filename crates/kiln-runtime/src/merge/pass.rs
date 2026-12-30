//! One pass of the merge loop (`.claude/skills/factory-merge/SKILL.md`, sections 1 to 6): the
//! reads in the skill's order, the per-PR gates acted on, the approvals read again just before
//! the dispatch, the dispatch of the integration run, and the records and hand-backs its report
//! calls for. The pass never merges anything itself: the one merge is the integration run's.
//!
//! Everything it touches is passed in (`MergeSources`, `IssueWriter`, `IntegrateRunner`), so the
//! tests run against fakes. A write that fails ends the pass at once, as in the intake pass: no
//! later write is tried, and the next pass reads everything again (a record a pass did not post
//! is posted by the next one's **Missing records**). A dry run reads, decides and writes nothing.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use crate::merge::gates::{ChecksVerdict, ConflictOutcome, Gate, LevelOutcome, PrFacts, gate, judge_checks};
use crate::merge::plan::{
    ApprovedPr, ClosedBatch, Dispatch, FailedDeploys, HandBack, IssueView, MergedBatch, MergedIssue, MissingRecord, OpenIntegration, PostsubmitRun,
    decide_dispatch, deploy_clear, fix_prs, handed_back_merge_body, merged_issue_of, merged_record_body, missing_records, red_hand_backs,
};
use kiln_core::approval::{Approval, Review, Wait, approval};
use kiln_core::code_host::CheckLine;
use kiln_core::record::{RecordKind, parse_record};
use kiln_core::redact::redact;
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::deploy::pass::{FixState, fix_state};
use crate::git::github::GhRunner;
use crate::linear::projects::Projects;
use crate::linear::write::IssueWriter;
use crate::merge::batch_cmd::BatchPy;
use crate::merge::bisect::{self, BisectStep};
use crate::merge::github::{MergeReads, PrState, ReviewsError, RunSummary};
use crate::merge::integrate::{Env, IGh, LeftReason, Progress, Red, Stop, StoreOverRed, StoreRerun, StoreRuns, note_stop, run_dispatch, write_private};
use crate::shared::handback::enter_handed_back;
use crate::shared::shell::Shell;
use crate::shared::source::{IssueReader, IssueSource, PrSource};
use crate::store::Store;

/// An issue as the pass reads it from Linear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRead {
    pub view: IssueView,
    /// The issue's branch, where its factory PR is looked for.
    pub branch: String,
    /// Its project is paused: nothing of it is batched.
    pub paused: bool,
}

/// An open factory PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPr {
    pub number: u64,
    pub head: String,
}

/// Where an integration PR is: merged as this commit, still open, or closed without a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrEnd {
    Merged(String),
    Open,
    Closed,
}

/// Every read the pass makes. A read that fails is an `Err` (or `None`, `Unreadable`), never an
/// empty answer; each call reads again.
pub trait MergeSources {
    fn base(&self) -> &str;
    /// The team's issues in the review or working state, or in the done state and updated in
    /// the last seven days, every page of every issue's comments.
    fn issues(&self) -> Result<Vec<IssueRead>, String>;
    /// One issue read again, from fresh calls.
    fn issue(&self, identifier: &str) -> Result<IssueView, String>;
    /// The open factory PR of a branch, if it has one.
    fn open_pr(&self, branch: &str) -> Result<Option<OpenPr>, String>;
    fn merged_batches(&self) -> Result<Vec<MergedBatch>, String>;
    fn kept_integration_branches(&self) -> Result<Vec<String>, String>;
    fn closed_unmerged_for(&self, branch: &str) -> Result<Vec<ClosedBatch>, String>;
    fn open_integration(&self) -> OpenIntegration;
    fn pr_view(&self, pr: u64) -> Result<PrState, String>;
    fn pr_author(&self, pr: u64) -> Result<String, String>;
    fn pr_url(&self, pr: u64) -> Result<String, String>;
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, ReviewsError>;
    /// The check lines and `gh`'s standard error.
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String>;
    fn changed_files(&self, pr: u64, head: &str) -> Result<Vec<String>, String>;
    /// Whether the base holds the head, and what the check printed (`ancestor 0`, `ancestor 1`,
    /// `not fetched: ...`). `None`: it could not be told.
    fn head_in_main(&self, pr: u64, head: &str) -> (Option<bool>, String);
    fn head_in_merge(&self, pr: u64, head: &str, merge_commit: &str) -> Option<bool>;
    /// The trial merge with the base (`batch.py conflicts`).
    fn conflicts(&self, pr: u64, head: &str) -> ConflictOutcome;
    /// `batch.py level`, and the first line it printed.
    fn level(&self, pr: u64, head: &str) -> (LevelOutcome, String);
    fn postsubmit_latest(&self) -> Result<RunSummary, String>;
    /// The commit the base branch is at now, asked of the remote.
    fn base_head(&self) -> Result<String, String>;
    /// Whether an integration PR merged, and as which commit.
    fn pr_end(&self, pr: u64) -> Result<PrEnd, String>;
    /// How the tracker has the fix of a failed deploy.
    fn fix_state(&self, fix: &str) -> FixState;
}

/// The integration run, behind a trait so that the pass test needs no git. The real one is
/// `integrate::run_dispatch`.
pub trait IntegrateRunner {
    /// `approved` is the pass's own list, read again just before the dispatch; `d` is what the plan decided from
    /// it. The run holds them against each other and stops where they differ. `failed` is what the pass read of the merges
    /// and the open fixes: the run judges a red `main` again from it.
    fn run(&self, d: Dispatch, approved: &[ApprovedPr], failed: &FailedDeploys) -> Progress;
}

pub struct MergeEnv<'a> {
    pub cfg: &'a Config,
    /// Tells the person a hand-back waits for; `None` when the loop notifies no one.
    pub notify: Option<&'a crate::notify::NotifyEnv<'a>>,
    pub reads: &'a dyn MergeSources,
    pub writer: &'a dyn IssueWriter,
    pub integrate: &'a dyn IntegrateRunner,
    /// Where the open stop is read; `None` in a dry run, which opens no database.
    pub store: Option<&'a Store>,
    pub now: i64,
    /// Asked between steps, never inside one.
    pub interrupted: &'a dyn Fn() -> bool,
    pub dry_run: bool,
    /// Asked once, right before a batch is started or resumed, and only then: the host tools the run needs. An `Err` is
    /// a refusal (nothing is dispatched, no stop is recorded).
    pub preflight: &'a dyn Fn() -> Result<(), String>,
}

/// One factory PR and what the pass did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrLine {
    pub number: u64,
    pub issue: Option<String>,
    pub head: String,
    pub what: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub prs: Vec<PrLine>,
    /// `clear`, or `not clear: <why>`; `None` before it was judged.
    pub deploy_clear: Option<String>,
    pub records: Vec<String>,
    pub hand_backs: Vec<String>,
    pub sent_back: Vec<String>,
    pub dispatch: String,
    /// The integration run's first line.
    pub outcome: Option<String>,
    pub errors: Vec<String>,
    /// `Left out:` and `State left:` lines, and anything else the report says.
    pub notes: Vec<String>,
    pub dispatched: bool,
    pub merged: u32,
    /// `Stopped at: <step>` when the run stopped.
    pub stopped: Option<String>,
    /// `waiting for CI on #<B>`.
    pub waiting: Option<String>,
    /// The store was read for an open stop.
    pub store_checked: bool,
    /// Why a dispatch was refused before it began (a host tool is missing); the command exits 2.
    pub refused: Option<String>,
}

/// merge once as the loops run it: the pass, then the notifications it could not send, as errors of its report.
pub fn merge_once(env: &MergeEnv) -> MergeReport {
    let mut report = merge_once_run(env);
    report.errors.extend(crate::notify::take_failures(env.notify));
    report
}

fn merge_once_run(env: &MergeEnv) -> MergeReport {
    let mut pass = Pass {
        env,
        trust: Trust::new(env.cfg.allowed_authors.clone()),
        r: MergeReport::default(),
        recorded: HashSet::new(),
        handed: HashSet::new(),
        sent: HashSet::new(),
        complete: true,
        records_ok: true,
        run: None,
        failed: FailedDeploys::default(),
        main_head: None,
        fix_only: false,
        all_approved: Vec::new(),
        bisecting: false,
        bisect_lost: false,
    };
    if let Err(e) = pass.run() {
        pass.r.errors.push(e);
    }
    pass.r
}

/// What a red batch calls for.
enum AfterRed {
    /// Every included work item goes back to a person.
    HandBackAll,
    /// The batch was split: nothing is handed back.
    Split,
    /// The search ended on these PRs, which are handed back; no stop.
    Culprits { prs: Vec<u64>, searched: bool },
    /// The search spent its runs: these PRs are handed back and a stop is recorded.
    GiveUp { prs: Vec<u64>, origin: u64, max: u32 },
}

/// Why a PR is not on the list after it is read again.
enum Reread {
    Differs(String),
    Unread(String),
}

/// What a gate's reason does not say, and the caller adds.
#[derive(Default)]
struct Notes {
    /// The checks that failed.
    failing: Vec<String>,
    /// The first line `batch.py level` printed.
    level_line: String,
    unreadable_reviews: Option<String>,
    /// The product owner accepted this head (it still waits for a person).
    accepted: bool,
    /// What the ancestor check printed, when it did not say `ancestor 1`.
    ancestor: String,
}

struct Pass<'e, 'a> {
    env: &'e MergeEnv<'a>,
    trust: Trust,
    r: MergeReport,
    /// `(issue, PR)` whose `merged` record this pass posted or found: a record is posted once.
    recorded: HashSet<(String, u64)>,
    /// What this pass handed back, by key: never twice for the same thing, and never put on a batch.
    handed: HashSet<String>,
    sent: HashSet<String>,
    /// Every read of section 1 was whole: a dispatch needs it.
    complete: bool,
    /// Section 1's **Missing records** was done whole (section 2's first clause).
    records_ok: bool,
    /// The newest Postsubmit run on the base; `None` when it could not be read.
    run: Option<PostsubmitRun>,
    /// The merges and the open fixes of failed deploys.
    failed: FailedDeploys,
    /// The commit `main` is at, read when the fix of a failed deploy may be dispatched.
    main_head: Option<String>,
    /// `main` is red from a failed deploy, and this pass dispatches its fix and nothing else.
    fix_only: bool,
    /// Every PR the gates approved, before a search for the work item that breaks CI narrowed the list to one group.
    all_approved: Vec<ApprovedPr>,
    /// Whether a search narrowed this pass's list.
    bisecting: bool,
    /// A saved search could not be read this pass and was dropped: a red batch is then handed back whole.
    bisect_lost: bool,
}

/// The lines of `text` that do not start `Integration PR:`: that line is the pass's to write, and
/// a report's text (a log, a PR's words) never writes it.
fn strip_integration_lines(text: &str) -> String {
    text.lines().filter(|l| !l.trim_start().starts_with("Integration PR:")).collect::<Vec<_>>().join("\n")
}

/// `integration PR #<B> closed, ...`: the number of the integration PR the run closed.
fn closed_integration_pr(state_left: &str) -> Option<u64> {
    let rest = state_left.strip_prefix("integration PR #")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    rest[digits.len()..].starts_with(" closed, ").then(|| digits.parse().ok())?
}

fn issue_in(records: &[kiln_core::record::Record], trust: &Trust, pick: impl Fn(&RecordKind) -> bool) -> bool {
    records.iter().any(|r| trust.counts(r) && pick(&r.kind))
}

/// The reads of a PR's facts that failed (as opposed to said something): each one is a reason the
/// pass dispatches nothing.
fn unreadable_reads(f: &PrFacts) -> Vec<String> {
    let mut out = Vec::new();
    if f.already_in_main.is_none() {
        out.push("whether the head is in the base could not be read".to_string());
    }
    if let ChecksVerdict::Unreadable(why) = &f.checks {
        out.push(format!("the checks could not be read: {why}"));
    }
    if let ConflictOutcome::Unreadable(why) = &f.conflicts {
        out.push(format!("the trial merge could not be read: {why}"));
    }
    if let LevelOutcome::Unreadable(why) = &f.level {
        out.push(format!("the release level could not be read: {why}"));
    }
    out
}

fn pr_number_of(url: &str) -> Option<u64> {
    url.rsplit_once("/pull/")?.1.parse().ok()
}

impl Pass<'_, '_> {
    fn said(&self, text: String) -> String {
        if self.env.dry_run { format!("would {text}") } else { text }
    }

    fn unread(&mut self, what: String) {
        self.complete = false;
        self.r.errors.push(what);
    }

    fn asked_to_stop(&mut self) -> bool {
        let asked = (self.env.interrupted)();
        if asked {
            self.r.dispatch = "interrupted: nothing more was read or dispatched".to_string();
            self.r.outcome = Some("interrupted".to_string());
        }
        asked
    }

    fn comment(&self, id: &str, body: &str) -> Result<(), String> {
        if self.env.dry_run {
            return Ok(());
        }
        self.env.writer.post_comment(id, body).map_err(|e| format!("{id}: the comment could not be posted: {e}"))
    }

    fn label(&self, id: &str, label: &str) -> Result<(), String> {
        if self.env.dry_run {
            return Ok(());
        }
        self.env.writer.add_label(id, label).map_err(|e| format!("{id}: the label could not be added: {e}"))
    }

    fn state(&self, id: &str, state: &str) -> Result<(), String> {
        if self.env.dry_run {
            return Ok(());
        }
        self.env.writer.set_state(id, state).map_err(|e| format!("{id}: the issue could not be moved: {e}"))
    }

    /// The `merged` record of a PR, once.
    fn post_merged(&mut self, id: &str, pr: u64, pr_url: &str, sha: &str, batch_url: &str, version: Option<&str>) -> Result<(), String> {
        if !self.recorded.insert((id.to_string(), pr)) {
            return Ok(());
        }
        self.comment(id, &merged_record_body(pr_url, sha, batch_url, version))?;
        let line = self.said(format!("post the merged record of #{pr} on {id}"));
        self.r.records.push(line);
        Ok(())
    }

    /// Hand back: the label, then the comment. `key` makes it once.
    fn hand_back(&mut self, id: &str, key: &str, reason: &str, integration_url: Option<&str>) -> Result<(), String> {
        if !self.handed.insert(format!("{id}|{key}")) {
            return Ok(());
        }
        let body = handed_back_merge_body(&strip_integration_lines(reason), integration_url);
        self.hand_back_body(id, &body, reason.lines().next().unwrap_or(""))
    }

    fn hand_back_body(&mut self, id: &str, body: &str, summary: &str) -> Result<(), String> {
        self.handed.insert(id.to_string());
        self.label(id, &self.env.cfg.needs_review_label)?;
        self.comment(id, body)?;
        if !self.env.dry_run {
            enter_handed_back(self.env.writer, &self.env.cfg.place, id)?;
            if let Some(n) = self.env.notify {
                crate::notify::on_wait(n, id, crate::notify::config::Gate::HandBack)?;
            }
        }
        let line = self.said(format!("hand back {id}: {summary}"));
        self.r.hand_backs.push(line);
        Ok(())
    }

    fn send_back(&mut self, id: &str, reason: &str) -> Result<(), String> {
        if !self.sent.insert(id.to_string()) {
            return Ok(());
        }
        self.state(id, &self.env.cfg.place.working)?;
        let line = self.said(format!("send {id} back to the implement loop: {reason}"));
        self.r.sent_back.push(line);
        Ok(())
    }

    fn run(&mut self) -> Result<(), String> {
        let reads = self.env.reads;
        let issues = reads.issues().map_err(|e| format!("the issues could not be read from Linear: {e}"))?;
        let posted = self.missing_records(&issues)?;
        self.red_hand_backs()?;
        let open = reads.open_integration();
        match &open {
            // `decide_dispatch` says why nothing is dispatched; the report also says what a person does.
            OpenIntegration::Many => self.r.errors.push("two or more integration PRs are open: a person closes one and deletes its branch".to_string()),
            OpenIntegration::Unreadable(why) => self.r.errors.push(format!("the open integration PRs could not be read: {why}")),
            _ => {}
        }
        if self.asked_to_stop() {
            return Ok(());
        }
        let clear = self.deploy(&issues, &posted);
        if self.asked_to_stop() {
            return Ok(());
        }
        let approved = self.gates(&issues, &posted)?;
        if self.asked_to_stop() {
            return Ok(());
        }
        self.dispatch(open, clear, approved)
    }

    /// Section 1, item 1. The issues it posted for.
    fn missing_records(&mut self, issues: &[IssueRead]) -> Result<Vec<String>, String> {
        let reads = self.env.reads;
        let batches = match reads.merged_batches() {
            Ok(b) => b,
            Err(e) => {
                self.records_ok = false;
                self.unread(format!("the merged integration PRs could not be read: {e}"));
                return Ok(Vec::new());
            }
        };
        let views: Vec<IssueView> = issues.iter().map(|i| i.view.clone()).collect();
        let pr_of_head = |head: &str| batches.iter().flat_map(|b| &b.lines).find(|l| l.head == head).map(|l| l.pr);
        let found = missing_records(&batches, &views, &|head, merge| reads.head_in_merge(pr_of_head(head)?, head, merge), &self.trust);
        let mut posted = Vec::new();
        for m in found {
            match m {
                MissingRecord::Post { issue, pr, pr_url, batch_url, merge_commit, version } => {
                    self.post_merged(&issue, pr, &pr_url, &merge_commit, &batch_url, version.as_deref())?;
                    posted.push(issue);
                }
                MissingRecord::NotProved { issue, why } => {
                    self.records_ok = false;
                    self.unread(format!("{issue}: no merged record posted: {why}"));
                }
            }
        }
        Ok(posted)
    }

    /// Section 1, item 2.
    fn red_hand_backs(&mut self) -> Result<(), String> {
        let reads = self.env.reads;
        let kept = match reads.kept_integration_branches() {
            Ok(k) => k,
            Err(e) => {
                self.unread(format!("the kept integration branches could not be read: {e}"));
                return Ok(());
            }
        };
        let mut closed = Vec::new();
        for branch in &kept {
            match reads.closed_unmerged_for(branch) {
                Ok(mut c) => closed.append(&mut c),
                Err(e) => self.unread(format!("the closed PRs of {branch} could not be read: {e}")),
            }
        }
        // A batch a search closed on purpose is not a lost report: its work items are still being tried.
        if let Some(store) = self.env.store {
            closed.retain(|b| match store.was_bisected(b.number) {
                Ok(bisected) => !bisected,
                Err(e) => {
                    self.r.notes.push(format!("whether #{} was closed by a bisect could not be read, so it is treated as a lost red report: {e}", b.number));
                    true
                }
            });
        }
        if closed.is_empty() {
            return Ok(());
        }
        let found = red_hand_backs(&closed, &|n| reads.pr_view(n).ok().map(|p| (p.state, p.head)), &|id| reads.issue(id).ok());
        for h in found {
            match h {
                HandBack::Post { issue, pr, integration_pr_url, body } => {
                    if self.handed.insert(format!("{issue}|{integration_pr_url}")) {
                        self.hand_back_body(&issue, &body, &format!("#{pr} was in {integration_pr_url}, closed unmerged with its branch kept"))?;
                    }
                }
                HandBack::Unreadable(why) => self.unread(why),
            }
        }
        Ok(())
    }

    /// Section 2, before anything is known to be approved: a red `main` is not clear here. `dispatch` judges it again for the
    /// fix of the failed deploy.
    fn deploy(&mut self, issues: &[IssueRead], posted: &[String]) -> Result<(), String> {
        let cfg = self.env.cfg;
        let mut merged: Vec<MergedIssue> = Vec::new();
        for i in issues {
            let just_posted = posted.contains(&i.view.identifier);
            merged.extend(merged_issue_of(&i.view.identifier, &i.view.records, &i.view.labels, &self.trust, &cfg.deploy_failed_label, just_posted));
        }
        self.run = match self.env.reads.postsubmit_latest() {
            Ok(r) => Some(PostsubmitRun::from(&r)),
            Err(e) => {
                self.r.errors.push(format!("the newest Postsubmit run could not be read: {e}"));
                None
            }
        };
        self.failed = FailedDeploys {
            deploy_enabled: cfg.deploy().is_ok_and(|d| d.enabled),
            file_fix: cfg.deploy().is_ok_and(|d| d.file_fix),
            merged,
            open_fixes: Vec::new(),
            merged_over_red: None,
        };
        if self.may_be_its_own_fix() {
            self.read_fixes();
            self.failed.merged_over_red = self.merged_over_red();
        }
        let verdict = self.clear_for(&[]);
        self.r.deploy_clear = Some(match &verdict {
            Ok(()) => "clear".to_string(),
            Err(why) => format!("not clear: {why}"),
        });
        verdict
    }

    /// Section 2 for a dispatch of `list`.
    fn clear_for(&self, list: &[ApprovedPr]) -> Result<(), String> {
        let prs = self.failed.with_dispatch(self.main_head.as_deref(), list.iter().map(|p| p.issue.as_deref()).collect());
        deploy_clear(self.records_ok, &self.failed.merged, self.run.as_ref(), &prs)
    }

    /// Whether `main` is red and failed deploys get fixes: only then is anything read for `red_main_is_its_own_fix`.
    fn may_be_its_own_fix(&self) -> bool {
        self.failed.deploy_enabled && self.failed.file_fix && self.run.as_ref().is_some_and(|r| r.conclusion.as_deref() == Some("failure"))
    }

    /// The merge commits that were themselves merged over a red `main`, from the database. A merge noted there without its
    /// commit (the pass was killed in between, or could not read it) is asked of GitHub, and forgotten when GitHub has it closed
    /// without a merge. `None`, with an error, when any of it
    /// cannot be read. A dry run opens no database, dispatches nothing, and says that this was not checked.
    fn merged_over_red(&mut self) -> Option<Vec<String>> {
        let Some(store) = self.env.store else {
            if self.env.dry_run {
                self.r
                    .notes
                    .push("dry run: no database is opened, so it was not checked whether main's red commit was itself merged over a red main".to_string());
            }
            return self.env.dry_run.then(Vec::new);
        };
        let read = || -> Result<Vec<String>, String> {
            let mut shas = Vec::new();
            for (pr, sha) in store.over_red().map_err(|e| e.to_string())? {
                if let Some(sha) = sha {
                    shas.push(sha);
                    continue;
                }
                match self.env.reads.pr_end(pr)? {
                    PrEnd::Merged(sha) => {
                        if !self.env.dry_run {
                            store.note_over_red_merged(pr, &sha).map_err(|e| e.to_string())?;
                        }
                        shas.push(sha);
                    }
                    // It may still merge.
                    PrEnd::Open => {}
                    PrEnd::Closed => {
                        if !self.env.dry_run {
                            store.forget_over_red(pr).map_err(|e| e.to_string())?;
                        }
                    }
                }
            }
            Ok(shas)
        };
        match read() {
            Ok(shas) => Some(shas),
            Err(e) => {
                self.r.errors.push(format!("the merges over a red main could not be read, so nothing merges over this one: {e}"));
                None
            }
        }
    }

    /// Asks the tracker which of the recorded fixes are open. One that cannot be read is reported and is not open.
    fn read_fixes(&mut self) {
        let mut fixes: Vec<String> = self.failed.merged.iter().filter(|m| !m.deployed).filter_map(|m| m.deploy_fix.clone()).collect();
        fixes.sort_unstable();
        fixes.dedup();
        for fix in fixes {
            match self.env.reads.fix_state(&fix) {
                FixState::Open => self.failed.open_fixes.push(fix),
                FixState::Unreadable(why) => self.r.errors.push(format!("the fix {fix} could not be read, so it is not merged over a red main: {why}")),
                FixState::Done(_) | FixState::Closed(_) | FixState::Missing(_) => {}
            }
        }
    }

    /// When `main` is red from a failed deploy and its open fix is approved, the fix alone is what this pass may dispatch: every
    /// other PR waits. `None` when that is not so.
    fn only_the_fix(&mut self, approved: &[ApprovedPr]) -> Option<Vec<ApprovedPr>> {
        if !self.may_be_its_own_fix() {
            return None;
        }
        let run = self.run.as_ref()?;
        let fixes = fix_prs(run, &self.failed.merged, approved);
        if fixes.is_empty() {
            return None;
        }
        // No run has judged a commit after the red one: nothing is built on it, and the next pass finds its run.
        let why = match self.env.reads.base_head() {
            Ok(head) if head == run.head_sha => {
                self.main_head = Some(head);
                None
            }
            Ok(head) => Some(format!("main has moved from the red run's commit {} to {head}, which has no newer run", run.head_sha)),
            Err(e) => {
                let why = format!("where main is could not be read: {e}");
                self.r.errors.push(why.clone());
                Some(why)
            }
        };
        if let Some(why) = why {
            self.r.deploy_clear.get_or_insert_default().push_str(&format!("; {why}"));
            return None;
        }
        self.clear_for(&fixes).ok()?;
        let named = fixes.iter().map(|p| format!("#{}", p.number)).collect::<Vec<_>>().join(", ");
        self.r.deploy_clear = Some(format!("clear for {named} alone: main is red from the failed deploy it fixes"));
        for p in approved.iter().filter(|p| !fixes.contains(p)) {
            if let Some(l) = self.r.prs.iter_mut().find(|l| l.number == p.number) {
                l.what.push_str(", waits: main is red, and only the fix of its failed deploy may merge");
            }
        }
        Some(fixes)
    }

    /// Section 3: every open factory PR of an issue in review, through the five gates.
    fn gates(&mut self, issues: &[IssueRead], posted: &[String]) -> Result<Vec<ApprovedPr>, String> {
        let cfg = self.env.cfg;
        let mut approved = Vec::new();
        for i in issues.iter().filter(|i| i.view.state == cfg.place.review) {
            let id = i.view.identifier.clone();
            let open = match self.env.reads.open_pr(&i.branch) {
                Ok(Some(open)) => open,
                Ok(None) => {
                    self.r.prs.push(PrLine { number: 0, issue: Some(id), head: String::new(), what: "left: it has no open factory PR".to_string() });
                    continue;
                }
                Err(e) => {
                    self.unread(format!("the open PR of {id} could not be read: {e}"));
                    self.r.prs.push(PrLine { number: 0, issue: Some(id), head: String::new(), what: "left: its PR could not be read".to_string() });
                    continue;
                }
            };
            let line = |what: String| PrLine { number: open.number, issue: Some(id.clone()), head: open.head.clone(), what };
            if posted.contains(&id)
                || self.handed.contains(&id)
                || issue_in(&i.view.records, &self.trust, |k| matches!(k, RecordKind::Merged { url, .. } if pr_number_of(url) == Some(open.number)))
            {
                self.r.prs.push(line("left alone: merged, or handed back this pass (the deploy loop's, or a person's)".to_string()));
                continue;
            }
            if let Some(label) = i.view.labels.iter().find(|l| cfg.place.wait_labels.contains(l)) {
                self.r.prs.push(line(format!("waits for a person (label {label})")));
                continue;
            }
            if i.paused {
                self.r.prs.push(line("left: its project is paused".to_string()));
                continue;
            }
            let what = self.gate_one(i, open.number, &mut approved)?;
            self.r.prs.push(line(what));
        }
        Ok(approved)
    }

    /// One PR through the five gates, and what the pass did with it.
    fn gate_one(&mut self, i: &IssueRead, pr: u64, approved: &mut Vec<ApprovedPr>) -> Result<String, String> {
        let (facts, failing, level_line, unreadable_reviews, ancestor) = match self.gather(i, pr) {
            Ok(g) => g,
            Err((g, failed_read)) => {
                // A read that failed is not a verdict: nothing is dispatched this pass.
                if let Some(read) = failed_read {
                    self.unread(format!("{}: {read}", i.view.identifier));
                }
                return self.act(i, pr, g, &Notes::default(), approved);
            }
        };
        for read in unreadable_reads(&facts) {
            self.unread(format!("{} (#{pr}): {read}", i.view.identifier));
        }
        if let Some(why) = &unreadable_reviews {
            // It waits, and a review it cannot parse could be a request for changes: it must not be
            // what lets an empty list close an open batch.
            self.unread(format!("{} (#{pr}) waits: {why}; nothing is dispatched while a review list cannot be parsed", i.view.identifier));
        }
        let mut g = gate(&facts);
        // Step 5: a head other than the one the checks read is left for the next pass.
        if matches!(g, Gate::Approved { .. } | Gate::Waits(_)) {
            match self.env.reads.pr_view(pr) {
                Ok(again) if again.head == facts.head => {}
                Ok(again) => {
                    g = Gate::Leave(format!("the head moved from {} to {} since the checks read it: leave it for the next pass", facts.head, again.head))
                }
                Err(e) => {
                    self.unread(format!("{} (#{pr}): the head could not be read again: {e}", i.view.identifier));
                    g = Gate::Leave(format!("the head could not be read again: {e}"));
                }
            }
        }
        let accepted = issue_in(&i.view.records, &self.trust, |k| matches!(k, RecordKind::Accepted { sha } if *sha == facts.head));
        let ancestor = if facts.already_in_main == Some(false) { String::new() } else { ancestor };
        self.act(i, pr, g, &Notes { failing, level_line, unreadable_reviews, accepted, ancestor }, approved)
    }

    /// The facts of one PR. `Err` is a gate that ends it, and the read that failed when one did: a
    /// read that fails is never a verdict, so the pass is incomplete and dispatches nothing.
    #[allow(clippy::type_complexity)]
    fn gather(&self, i: &IssueRead, pr: u64) -> Result<(PrFacts, Vec<String>, String, Option<String>, String), (Gate, Option<String>)> {
        let reads = self.env.reads;
        let pv = reads.pr_view(pr).map_err(|e| (Gate::Leave(format!("the PR could not be read: {e}")), Some(format!("#{pr} could not be read: {e}"))))?;
        if pv.state != "OPEN" {
            return Err((Gate::Leave(format!("the PR is {}, not open", pv.state)), None));
        }
        let head = pv.head.clone();
        let (already_in_main, ancestor) = reads.head_in_main(pr, &head);
        let (checks, failing) = match reads.check_lines(pr) {
            Err(e) => (ChecksVerdict::Unreadable(e), Vec::new()),
            Ok((lines, stderr)) => {
                let files = if lines.is_empty() && stderr.contains("no checks reported") { reads.changed_files(pr, &head).ok() } else { None };
                let failing = lines.iter().filter(|l| l.bucket == "fail" || l.bucket == "cancel").map(|l| l.name.clone()).collect();
                (judge_checks(&lines, &stderr, files.as_deref()), failing)
            }
        };
        let conflicts = reads.conflicts(pr, &head);
        let (level, level_line) = reads.level(pr, &head);
        let author = reads
            .pr_author(pr)
            .map_err(|e| (Gate::Leave(format!("the PR's author could not be read: {e}")), Some(format!("the author of #{pr} could not be read: {e}"))))?;
        // A review list that cannot be read (a deleted account makes it unparseable) is a wait for a
        // person, never a crash and never an approval.
        let (approval, unreadable) = match reads.reviews(pr) {
            Ok(reviews) => (approval(&reviews, &head, &author), None),
            // The read failed: nothing is known, and the pass says so and dispatches nothing.
            Err(ReviewsError::Failed(e)) => {
                return Err((Gate::Leave(format!("the reviews could not be read: {e}")), Some(format!("the reviews of #{pr} could not be read: {e}"))));
            }
            // One entry cannot be parsed (a ghost account): a wait for this PR, and no dispatch.
            Err(ReviewsError::Unparseable(e)) => (Approval::Waits(Wait::NoApprovalOfThisHead), Some(format!("the reviews could not be parsed: {e}"))),
        };
        let facts = PrFacts {
            number: pr,
            issue: Some(i.view.identifier.clone()),
            head,
            merge_state: pv.merge_state,
            already_in_main,
            checks,
            conflicts,
            level,
            approval,
        };
        Ok((facts, failing, level_line, unreadable, ancestor))
    }

    /// Acts on a gate: the write, the report line, the approved list.
    fn act(&mut self, i: &IssueRead, pr: u64, g: Gate, notes: &Notes, approved: &mut Vec<ApprovedPr>) -> Result<String, String> {
        let id = i.view.identifier.clone();
        Ok(match g {
            Gate::Approved { head, login, .. } => {
                approved.push(ApprovedPr { number: pr, head, issue: Some(id), login: login.clone() });
                format!("approved (person {login})")
            }
            Gate::BackToImplement(reason) => {
                // The caller names the checks that failed: the gate's reason does not.
                let reason = if notes.failing.is_empty() { reason } else { format!("{reason}: {}", notes.failing.join(", ")) };
                if self.env.cfg.implement_on() {
                    self.send_back(&id, &reason)?;
                    format!("sent back to the implement loop: {reason}")
                } else {
                    // Nothing would pick the issue up in the working state, and no person would be told.
                    let reason = format!("{reason}\nthe implement loop is off, so a person takes it from here");
                    self.hand_back(&id, &format!("#{pr}"), &reason, None)?;
                    format!("handed back: {reason}")
                }
            }
            Gate::HandBack(reason) => {
                // The words `batch.py level` decided with.
                let reason = if notes.level_line.is_empty() { reason } else { format!("{reason}: {}", notes.level_line) };
                self.hand_back(&id, &format!("#{pr}"), &reason, None)?;
                format!("handed back: {reason}")
            }
            Gate::Waits(reason) => {
                let reason = notes.unreadable_reviews.clone().unwrap_or(reason);
                if notes.accepted { format!("accepted, waits for a person: {reason}") } else { format!("waits: {reason}") }
            }
            Gate::Leave(reason) if !notes.ancestor.is_empty() => {
                format!("left: {reason} ({})", notes.ancestor)
            }
            Gate::Leave(reason) => format!("left: {reason}"),
        })
    }

    /// Section 4.
    fn dispatch(&mut self, open: OpenIntegration, clear: Result<(), String>, approved: Vec<ApprovedPr>) -> Result<(), String> {
        self.r.store_checked = self.env.store.is_some();
        let stop = match self.env.store {
            None => None,
            Some(store) => match store.open_stop() {
                Ok(None) => None,
                Ok(Some(s)) => {
                    // The reads and records go on, but a loop that dispatches nothing must not look finished: the
                    // pass exits 1 until a person clears the stop.
                    self.r.errors.push(format!("blocked by an open stop ({}: {}): see docs/guide/loops/merge.md, \"Clearing a stop\"", s.step, s.reason));
                    Some(format!("a stop is open (at {}: {}): see docs/guide/loops/merge.md, \"Clearing a stop\"", s.step, s.reason))
                }
                Err(e) => {
                    self.r.errors.push(format!("the open stop could not be read: {e}"));
                    Some("the open stop could not be read".to_string())
                }
            },
        };
        let decide = |this: &Self, list: &[ApprovedPr]| match &stop {
            Some(why) => Dispatch::No(why.clone()),
            // Judged for this very list: a red `main` is clear for its own fix, and for nothing (an empty list) it is not.
            None => decide_dispatch(this.clear_for(list).is_ok(), &open, list, this.complete),
        };
        self.all_approved = approved.clone();
        let fixes = if clear.is_err() { self.only_the_fix(&approved) } else { None };
        self.fix_only = fixes.is_some();
        // The fix goes outside a search: the groups of the search wait with every other PR, and none is skipped for it.
        let approved = match fixes {
            Some(fixes) => fixes,
            None => self.narrow_to_bisect(approved),
        };
        let mut d = decide(self, &approved);
        let mut list = approved;
        if matches!(d, Dispatch::Batch(_) | Dispatch::Resume { .. }) {
            if self.asked_to_stop() {
                return Ok(());
            }
            list = self.reread(list);
            if list.is_empty() && self.bisecting && self.complete {
                self.skip_bisect_group();
            }
            d = decide(self, &list);
        }
        self.leave_foreign(&mut d);
        let text = match &d {
            Dispatch::No(why) => why.clone(),
            Dispatch::Batch(l) => format!("a new batch: {}", l.iter().map(|p| format!("#{}", p.number)).collect::<Vec<_>>().join(", ")),
            Dispatch::Resume { number, approved } => {
                format!("resume #{number} with {}", approved.iter().map(|p| format!("#{}", p.number)).collect::<Vec<_>>().join(", "))
            }
            Dispatch::NothingApproved(b) => format!("close #{b}: nothing is approved now"),
        };
        if self.env.dry_run {
            if self.env.store.is_none() {
                self.r.notes.push("dry run: no database is opened, so an open stop was not checked".to_string());
            }
            self.r.dispatch = format!("dry run: {text}");
            return Ok(());
        }
        if matches!(d, Dispatch::No(_)) {
            self.r.dispatch = text;
            return Ok(());
        }
        if matches!(d, Dispatch::Batch(_) | Dispatch::Resume { .. })
            && let Err(why) = (self.env.preflight)()
        {
            self.r.dispatch = format!("refused: {why}");
            self.r.errors.push(format!("no batch was started: {why}"));
            self.r.refused = Some(why);
            return Ok(());
        }
        self.r.dispatch = text;
        self.r.dispatched = true;
        let progress = self.env.integrate.run(d, &list, &self.failed);
        self.handle(progress, &list)
    }

    /// The most runs of CI a search may spend.
    fn bisect_max_runs(&self) -> u32 {
        self.env.cfg.merge().map_or(crate::config::DEFAULT_BISECT_MAX_RUNS, |m| m.bisect_max_runs)
    }

    /// While a search for the work item that breaks CI is open, only its next group is dispatched: the PRs of that group
    /// that are still approved. A group with none left is skipped. A search the database cannot give back is dropped,
    /// and the pass goes on with the whole list, as it did before there were searches.
    fn narrow_to_bisect(&mut self, approved: Vec<ApprovedPr>) -> Vec<ApprovedPr> {
        let Some(store) = self.env.store else {
            return approved;
        };
        let max = self.bisect_max_runs();
        let mut state = match store.bisect_state() {
            Ok(None) => return approved,
            Ok(Some(s)) => s,
            Err(e) => {
                self.r.notes.push(format!("a search for the work item that breaks CI is dropped: {e}"));
                self.drop_bisect(store);
                return approved;
            }
        };
        loop {
            match bisect::step(&state, max) {
                BisectStep::Dispatch(group) => {
                    let list: Vec<ApprovedPr> = approved.iter().filter(|p| group.contains(&p.number)).cloned().collect();
                    if !list.is_empty() {
                        self.bisecting = true;
                        self.r.notes.push(format!(
                            "searching for the work item that breaks CI: this batch is {}",
                            list.iter().map(|p| format!("#{}", p.number)).collect::<Vec<_>>().join(", ")
                        ));
                        return list;
                    }
                    state = bisect::skip(state, max).0;
                    if let Err(e) = store.save_bisect(&state) {
                        self.r.notes.push(format!("a search for the work item that breaks CI is dropped: {e}"));
                        self.drop_bisect(store);
                        return approved;
                    }
                }
                // A search that is already over, or out of runs, is not carried on: the work items go on as a batch.
                BisectStep::Done { .. } | BisectStep::GiveUp => {
                    self.drop_bisect(store);
                    return approved;
                }
            }
        }
    }

    /// Every member of the group about to be built dropped out in the re-read: the group goes without a run.
    fn skip_bisect_group(&mut self) {
        let Some(store) = self.env.store else {
            return;
        };
        let max = self.bisect_max_runs();
        match store.bisect_state() {
            Ok(Some(state)) => {
                if let Err(e) = store.save_bisect(&bisect::skip(state, max).0) {
                    self.r.notes.push(format!("a search for the work item that breaks CI could not move on: {e}"));
                    self.drop_bisect(store);
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.r.notes.push(format!("a search for the work item that breaks CI is dropped: {e}"));
                self.drop_bisect(store);
            }
        }
    }

    /// A search that could not be kept or read goes, and a red batch of this pass is handed back whole.
    fn drop_bisect(&mut self, store: &Store) {
        self.bisect_lost = true;
        self.end_bisect(store);
    }

    fn end_bisect(&mut self, store: &Store) {
        if let Err(e) = store.clear_bisect() {
            self.r.errors.push(format!("a search for the work item that breaks CI could not be cleared: {e}"));
        }
    }

    /// What a red batch calls for. With a database the batch is not handed back at once: the search splits it, or, when
    /// it ends, names who to hand back. Without one, or when anything cannot be kept, every work item is handed back.
    fn after_red(&mut self, red: &Red, closed: Option<u64>) -> AfterRed {
        let Some(store) = self.env.store else {
            return AfterRed::HandBackAll;
        };
        // The fix of a failed deploy is no part of a search, and goes to a person at once.
        if self.bisect_lost || self.fix_only {
            return AfterRed::HandBackAll;
        }
        // An integration PR left open is resumed by the next pass, which a split would fight with.
        if closed.is_none() && !red.state_left.starts_with("no integration PR was opened") {
            self.drop_bisect(store);
            return AfterRed::HandBackAll;
        }
        let max = self.bisect_max_runs();
        // `bisect_max_runs = 0` is the off switch: a red batch is handed back whole, as it was before there were searches.
        if max == 0 {
            self.drop_bisect(store);
            return AfterRed::HandBackAll;
        }
        let group: Vec<u64> = red.included.iter().map(|i| i.pr).collect();
        let (state, step, searched) = match store.bisect_state() {
            Ok(Some(s)) => {
                let (s, step) = bisect::on_red(s, &group, max);
                (s, step, true)
            }
            Ok(None) => {
                let s = bisect::start(&group, closed.unwrap_or(0));
                let step = bisect::step(&s, max);
                (s, step, false)
            }
            Err(e) => {
                self.r.notes.push(format!("a search for the work item that breaks CI is dropped, and the batch is handed back whole: {e}"));
                self.drop_bisect(store);
                return AfterRed::HandBackAll;
            }
        };
        // Only a split marks the closed PR: the last red run of a search holds only what is handed back, so the recovery
        // of a lost report may finish a hand-back that failed.
        if matches!(step, BisectStep::Dispatch(_))
            && let Some(b) = closed
            && let Err(e) = store.note_bisected(b)
        {
            self.r.notes.push(format!("the closed integration PR could not be marked, so the batch is handed back whole: {e}"));
            self.drop_bisect(store);
            return AfterRed::HandBackAll;
        }
        match step {
            BisectStep::Dispatch(_) => match store.save_bisect(&state) {
                Ok(()) => AfterRed::Split,
                Err(e) => {
                    self.r.notes.push(format!("the search could not be kept, so the batch is handed back whole: {e}"));
                    self.drop_bisect(store);
                    AfterRed::HandBackAll
                }
            },
            BisectStep::Done { culprits } => {
                self.end_bisect(store);
                AfterRed::Culprits { prs: culprits, searched }
            }
            BisectStep::GiveUp => {
                self.end_bisect(store);
                let prs = state.pending.concat();
                AfterRed::GiveUp { prs, origin: state.origin_pr, max }
            }
        }
    }

    /// After a merged batch: the search, if one is open, moves on. A search out of runs hands back what is left.
    fn after_green(&mut self, merged: &[u64]) -> Result<(), String> {
        let Some(store) = self.env.store.filter(|_| !self.fix_only) else {
            return Ok(());
        };
        let max = self.bisect_max_runs();
        let state = match store.bisect_state() {
            Ok(None) => return Ok(()),
            Ok(Some(s)) => s,
            Err(e) => {
                self.r.notes.push(format!("a search for the work item that breaks CI is dropped: {e}"));
                self.drop_bisect(store);
                return Ok(());
            }
        };
        let (state, step) = bisect::on_green(state, merged, max);
        match step {
            BisectStep::Dispatch(_) => {
                if let Err(e) = store.save_bisect(&state) {
                    self.r.notes.push(format!("a search for the work item that breaks CI is dropped: {e}"));
                    self.drop_bisect(store);
                }
            }
            BisectStep::Done { .. } => self.end_bisect(store),
            BisectStep::GiveUp => {
                self.end_bisect(store);
                let prs = state.pending.concat();
                self.give_up(&prs, state.origin_pr, max, "", &[], None)?;
            }
        }
        Ok(())
    }

    /// A search that spent its runs: what is under suspicion is handed back together, and a stop is recorded.
    fn give_up(
        &mut self,
        prs: &[u64],
        origin: u64,
        max: u32,
        red_text: &str,
        known: &[crate::merge::integrate::Included],
        url: Option<&str>,
    ) -> Result<(), String> {
        let why = format!("the {max} runs of the search for the work item that breaks CI were spent without finding it");
        let reason = if red_text.is_empty() { why.clone() } else { format!("{red_text}\nBisect: {why}") };
        // The stop first: a hand-back that fails must not leave the line open.
        if let Some(store) = self.env.store {
            let stop = Stop {
                step: "bisect".to_string(),
                why,
                state_left: format!("handing back: {}", prs.iter().map(|p| format!("#{p}")).collect::<Vec<_>>().join(", ")),
            };
            if let Some(note) = note_stop(store, &stop, (origin != 0).then_some(origin), None, self.env.now) {
                self.r.notes.push(note);
            }
        }
        for pr in prs {
            let issue = known
                .iter()
                .find(|i| i.pr == *pr)
                .and_then(|i| i.issue.clone())
                .or_else(|| self.all_approved.iter().find(|p| p.number == *pr).and_then(|p| p.issue.clone()));
            match issue {
                Some(id) => {
                    self.hand_back(&id, "red", &reason, url)?;
                }
                None => self.r.notes.push(format!("#{pr} has no issue that is approved now: nothing handed back")),
            }
        }
        Ok(())
    }

    /// Resuming an integration PR can merge it, rebuild it or close it, and closing deletes its branch. So Kiln does that
    /// only to one its database records it opened: the GitHub App that opens them is shared with other processes. A dry
    /// run opens no database, so it only says that this was not checked.
    fn leave_foreign(&mut self, d: &mut Dispatch) {
        let (Dispatch::Resume { number, .. } | Dispatch::NothingApproved(number)) = *d else {
            return;
        };
        let why = match self.env.store.map(|s| s.lineage_for(number)) {
            Some(Ok(Some(_))) => return,
            None if self.env.dry_run => {
                self.r.notes.push(format!("dry run: no database is opened, so it was not checked that this Kiln opened #{number}"));
                return;
            }
            Some(Ok(None)) | None => format!("integration PR #{number} was not opened by this Kiln, so it is left alone: a person merges it, or closes it"),
            Some(Err(e)) => format!("whether this Kiln opened integration PR #{number} could not be read, so it is left alone: {e}"),
        };
        self.r.errors.push(why.clone());
        *d = Dispatch::No(why);
    }

    /// **Read the approvals again**: every PR of the list, through fresh calls. A difference, or a
    /// read that fails, takes the PR off the list.
    fn reread(&mut self, list: Vec<ApprovedPr>) -> Vec<ApprovedPr> {
        let reads = self.env.reads;
        let cfg = self.env.cfg;
        let mut kept = Vec::new();
        for mut p in list {
            // `Err(Reread::Differs)`: it changed, so it is off the list. `Err(Reread::Unread)`: a read
            // failed, which says nothing about the PR: nothing is dispatched this pass.
            let check = || -> Result<String, Reread> {
                let pv = reads.pr_view(p.number).map_err(|e| Reread::Unread(format!("#{} could not be read again: {e}", p.number)))?;
                if pv.state != "OPEN" || pv.is_draft || pv.base != reads.base() {
                    return Err(Reread::Differs(format!("it is {} (draft {}, base {})", pv.state, pv.is_draft, pv.base)));
                }
                if pv.head != p.head {
                    return Err(Reread::Differs(format!("its head moved to {}", pv.head)));
                }
                let reviews = reads.reviews(p.number).map_err(|e| Reread::Unread(format!("the reviews of #{} could not be read again: {e}", p.number)))?;
                let author = reads.pr_author(p.number).map_err(|e| Reread::Unread(format!("the author of #{} could not be read again: {e}", p.number)))?;
                let login = match approval(&reviews, &p.head, &author) {
                    Approval::Person { login } => login,
                    Approval::Waits(_) => {
                        return Err(Reread::Differs("it is no longer approved".to_string()));
                    }
                };
                if let Some(id) = &p.issue {
                    let issue = reads.issue(id).map_err(|e| Reread::Unread(format!("{id} could not be read again: {e}")))?;
                    if issue.state != cfg.place.review {
                        return Err(Reread::Differs(format!("{id} is now {}", issue.state)));
                    }
                    if let Some(l) = issue.labels.iter().find(|l| cfg.place.wait_labels.contains(l)) {
                        return Err(Reread::Differs(format!("{id} now has the label {l}")));
                    }
                }
                Ok(login)
            };
            let what = match check() {
                Ok(login) => {
                    p.login = login;
                    kept.push(p);
                    continue;
                }
                Err(Reread::Differs(why)) => format!("dropped before the dispatch: {why}"),
                Err(Reread::Unread(why)) => {
                    self.unread(why.clone());
                    format!("left: {why}")
                }
            };
            if let Some(l) = self.r.prs.iter_mut().find(|l| l.number == p.number) {
                l.what = what;
            }
        }
        kept
    }

    /// Section 5: what the integration run's report calls for.
    fn handle(&mut self, progress: Progress, list: &[ApprovedPr]) -> Result<(), String> {
        let reads = self.env.reads;
        match progress {
            Progress::Merged(m) => {
                self.r.merged = u32::try_from(m.included.len()).unwrap_or(u32::MAX);
                self.r.outcome = Some(format!("Merged: #{} ({}, merge {})", m.pr, m.version, m.merge_sha));
                let version = (m.version != "no version").then_some(m.version.as_str());
                let batch_url = match reads.pr_url(m.pr) {
                    Ok(u) => Some(u),
                    Err(e) => {
                        self.r.errors.push(format!(
                            "the integration PR #{} has no readable address, so no merged record was posted (the next pass posts them): {e}",
                            m.pr
                        ));
                        None
                    }
                };
                for inc in &m.included {
                    self.record_merged(inc.pr, inc.issue.as_deref(), &m.merge_sha, batch_url.as_deref(), version)?;
                }
                for left in &m.left_out {
                    self.r.notes.push(format!("Left out: #{}, {}: {}", left.pr, left.reason.word(), left.output));
                    let issue = list.iter().find(|p| p.number == left.pr).and_then(|p| p.issue.clone());
                    match left.reason {
                        LeftReason::Major | LeftReason::LevelNoneForProductCode => match issue {
                            Some(id) => self.hand_back(
                                &id,
                                &format!("#{}", left.pr),
                                &format!("#{} was left out of the batch: {}: {}", left.pr, left.reason.word(), left.output),
                                None,
                            )?,
                            None => self.r.notes.push(format!("#{} has no issue: nothing handed back", left.pr)),
                        },
                        LeftReason::ClosingFailed => {
                            let Some(approved) = list.iter().find(|p| p.number == left.pr) else {
                                continue;
                            };
                            let (in_main, said) = reads.head_in_main(left.pr, &approved.head);
                            match in_main {
                                Some(true) => {
                                    self.record_merged(left.pr, approved.issue.as_deref(), &m.merge_sha, batch_url.as_deref(), version)?;
                                    self.r
                                        .notes
                                        .push(format!("#{} is still open on GitHub with its code in main and its branch kept: a person closes it", left.pr));
                                }
                                Some(false) => match &approved.issue {
                                    Some(id) => self.hand_back(
                                        id,
                                        &format!("#{}", left.pr),
                                        &format!(
                                            "The batch merged and #{} was not closed by GitHub; its head {} is not in main (git merge-base --is-ancestor: {said}): {}",
                                            left.pr, approved.head, left.output
                                        ),
                                        None,
                                    )?,
                                    None => self.r.notes.push(format!("#{} has no issue: nothing handed back", left.pr)),
                                },
                                None => self
                                    .r
                                    .notes
                                    .push(format!("#{}: whether its head is in main could not be read ({said}): nothing posted or handed back", left.pr)),
                            }
                        }
                        _ => {}
                    }
                }
                for s in &m.state_left {
                    self.r.notes.push(format!("State left: {s}"));
                }
                let merged_prs: Vec<u64> = m.included.iter().map(|i| i.pr).collect();
                self.after_green(&merged_prs)?;
            }
            Progress::Red(red) => {
                let what = strip_integration_lines(&red.what);
                let state_left = strip_integration_lines(&red.state_left);
                self.r.outcome = Some(format!("Red: {}", what.lines().next().unwrap_or("")));
                let url = match closed_integration_pr(&red.state_left) {
                    None => None,
                    Some(b) => {
                        match reads.pr_url(b) {
                            Ok(u) => Some(u),
                            Err(e) => {
                                self.r.errors.push(format!("integration PR #{b} has no readable address, so nothing was handed back (the next pass hands the batch back from GitHub): {e}"));
                                return Ok(());
                            }
                        }
                    }
                };
                let list_of = |l: &[crate::merge::integrate::Included]| {
                    l.iter().map(|i| format!("#{} {} {}", i.pr, i.head, i.issue.clone().unwrap_or_default())).collect::<Vec<_>>().join("; ")
                };
                let left: Vec<String> =
                    red.left_out.iter().map(|l| format!("#{}, {}: {}", l.pr, l.reason.word(), strip_integration_lines(&l.output))).collect();
                let reason = format!(
                    "Red: {what}\nIncluded: {}\nLeft out: {}\nState left: {state_left}",
                    list_of(&red.included),
                    if left.is_empty() { "none".to_string() } else { left.join("; ") }
                );
                let hand_back_included = |this: &mut Self, only: Option<&[u64]>, reason: &str| -> Result<(), String> {
                    for inc in red.included.iter().filter(|i| only.is_none_or(|o| o.contains(&i.pr))) {
                        match &inc.issue {
                            Some(id) => this.hand_back(id, "red", reason, url.as_deref())?,
                            None => this.r.notes.push(format!("#{} has no issue: nothing handed back", inc.pr)),
                        }
                    }
                    Ok(())
                };
                match self.after_red(&red, closed_integration_pr(&red.state_left)) {
                    AfterRed::HandBackAll => hand_back_included(self, None, &reason)?,
                    AfterRed::Split => {
                        self.r.notes.push(format!(
                            "Red batch of {}: not handed back, the search for the work item that breaks CI goes on",
                            red.included.iter().map(|i| format!("#{}", i.pr)).collect::<Vec<_>>().join(", ")
                        ));
                    }
                    AfterRed::Culprits { prs, searched } => {
                        let reason = if searched { format!("{reason}\nBisect: alone, this work item is red, so it is the one that breaks CI") } else { reason };
                        hand_back_included(self, Some(&prs), &reason)?;
                    }
                    AfterRed::GiveUp { prs, origin, max } => self.give_up(&prs, origin, max, &reason, &red.included, url.as_deref())?,
                }
                self.r.notes.extend(left.iter().map(|l| format!("Left out: {l}")));
                self.r.notes.push(format!("State left: {state_left}"));
            }
            Progress::Stopped(stop) => {
                self.r.stopped = Some(format!("Stopped at: {}", stop.step));
                self.r.outcome = self.r.stopped.clone();
                self.r.notes.push(format!("Why: {}", stop.why));
                self.r.notes.push(format!("State left: {}", stop.state_left));
                // `run_dispatch` records its own stops; one that did not (a fake, an older run) is recorded here.
                if let Some(store) = self.env.store
                    && matches!(store.open_stop(), Ok(None))
                    && let Some(note) = note_stop(store, &stop, None, None, self.env.now)
                {
                    self.r.notes.push(note);
                }
            }
            Progress::Waiting { pr, .. } => {
                self.r.waiting = Some(format!("waiting for CI on #{pr}"));
                self.r.outcome = self.r.waiting.clone();
            }
            Progress::Idle { why } => self.r.outcome = Some(format!("nothing was run: {why}")),
            Progress::ThrownAway(stop) => {
                self.r.outcome = Some(format!("thrown away: {}: {}", stop.step, stop.why));
                self.r.notes.push(format!("State left: {}", stop.state_left));
            }
            Progress::Rebuild { .. } => {
                self.r.outcome = Some("anything else: a rebuild was asked for and not carried out; nothing was posted or moved".to_string());
            }
        }
        Ok(())
    }

    /// The `merged` record of an included PR, unless the issue already has one.
    fn record_merged(&mut self, pr: u64, issue: Option<&str>, sha: &str, batch_url: Option<&str>, version: Option<&str>) -> Result<(), String> {
        let Some(id) = issue else {
            self.r.notes.push(format!("#{pr} has no issue: nothing posted"));
            return Ok(());
        };
        let Some(batch_url) = batch_url else {
            return Ok(());
        };
        if self.recorded.contains(&(id.to_string(), pr)) {
            return Ok(());
        }
        let fresh = match self.env.reads.issue(id) {
            Ok(v) => v,
            Err(e) => {
                self.r.errors.push(format!("{id} could not be read, so its merged record was not posted (the next pass posts it): {e}"));
                return Ok(());
            }
        };
        if issue_in(&fresh.records, &self.trust, |k| matches!(k, RecordKind::Merged { url, .. } if pr_number_of(url) == Some(pr))) {
            self.recorded.insert((id.to_string(), pr));
            return Ok(());
        }
        let pr_url = match self.env.reads.pr_url(pr) {
            Ok(u) => u,
            Err(e) => {
                self.r.errors.push(format!("#{pr} has no readable address, so its merged record was not posted (the next pass posts it): {e}"));
                return Ok(());
            }
        };
        self.post_merged(id, pr, &pr_url, sha, batch_url, version)
    }
}

pub fn render_report(r: &MergeReport, dry_run: bool) -> (String, bool) {
    let mut out = String::from("merge pass");
    if dry_run {
        out.push_str(" (dry run: only reads ran, git fetch among them; nothing was written to Linear or GitHub and no integrate run started; ");
        out.push_str(if r.store_checked { "the store was read for an open stop)" } else { "the store was not consulted, so an open stop was not checked)" });
    }
    out.push('\n');
    out.push_str(&format!("deploy: {}\n", r.deploy_clear.as_deref().unwrap_or("not judged")));
    if r.prs.is_empty() {
        out.push_str("factory PRs: none in review\n");
    } else {
        out.push_str("factory PRs:\n");
        for p in &r.prs {
            let number = if p.number == 0 { "-".to_string() } else { format!("#{}", p.number) };
            out.push_str(&format!(
                "- {number} {} {}: {}\n",
                p.issue.as_deref().unwrap_or("no issue"),
                if p.head.is_empty() { "no head" } else { &p.head },
                p.what
            ));
        }
    }
    for (title, lines) in [("records", &r.records), ("hand-backs", &r.hand_backs), ("sent back to the implement loop", &r.sent_back)] {
        if !lines.is_empty() {
            out.push_str(&format!("{title}:\n"));
            for l in lines {
                out.push_str(&format!("- {l}\n"));
            }
        }
    }
    out.push_str(&format!("dispatch: {}\n", if r.dispatch.is_empty() { "none" } else { &r.dispatch }));
    if let Some(o) = &r.outcome {
        out.push_str(&format!("batch: {o}\n"));
    }
    for n in &r.notes {
        out.push_str(&format!("{n}\n"));
    }
    if !r.errors.is_empty() {
        out.push_str("errors:\n");
        for e in &r.errors {
            out.push_str(&format!("- {e}\n"));
        }
    }
    let moved = !(r.records.is_empty() && r.hand_backs.is_empty() && r.sent_back.is_empty()) || r.dispatched;
    if !moved && r.errors.is_empty() {
        out.push_str("The merge loop is idle.\n");
    }
    (out, r.errors.is_empty() && r.stopped.is_none())
}

// ---- the real sources and the real integration run ----------------------------------------------

/// The pass's reads over the real things: Linear for the issues, `MergeReads` for GitHub and git,
/// `batch.py` for the trial merge and the release level. Built once per pass (the closed-PR list
/// of `MergeReads` lives as long as it does).
pub struct LiveSources<'a, R: GhRunner> {
    pub reads: MergeReads<R>,
    pub batch: &'a BatchPy<'a>,
    pub issues: &'a dyn IssueSource,
    /// Reads one work item, for the state of a failed deploy's fix.
    pub reader: &'a dyn IssueReader,
    pub prs: &'a dyn PrSource,
    pub cfg: &'a Config,
    /// The main checkout, where `batch.py` is given `--repo`.
    pub main_dir: PathBuf,
    /// A private directory (`integrate::private_scratch`) for the PR bodies `batch.py level` reads.
    pub scratch: PathBuf,
    pub now: i64,
}

fn text<E: std::fmt::Display>(e: E) -> String {
    redact(&e.to_string(), &[])
}

/// An issue whose `**Factory · merged**` record is missing is looked for in the done state for this long.
const DONE_WINDOW_SECS: i64 = 7 * 24 * 3600;

impl<R: GhRunner> LiveSources<'_, R> {
    /// Every issue of the configured projects' teams. An issue in no configured project is not the
    /// merge loop's.
    fn read_issues(&self) -> Result<Vec<IssueRead>, String> {
        let cfg = self.cfg;
        let routes = Projects::new(cfg);
        let states = vec![cfg.place.review.clone(), cfg.place.working.clone()];
        let mut teams: Vec<&str> = cfg.projects.iter().map(|p| p.team.as_str()).collect();
        teams.sort_unstable();
        teams.dedup();
        let mut out = Vec::new();
        for team in teams {
            for raw in self.issues.work_items_for_team(team, &states, &cfg.done_state, self.now - DONE_WINDOW_SECS).map_err(text)? {
                let Some(project) = routes.route(raw.project_id.as_deref()) else {
                    continue;
                };
                if !crate::linear::plan_routing::takes(cfg, &raw) {
                    continue;
                }
                out.push(IssueRead {
                    view: IssueView {
                        identifier: raw.key.identifier.clone(),
                        state: raw.state.clone(),
                        labels: raw.labels.clone(),
                        updated_at: 0,
                        records: raw.comments.iter().filter_map(parse_record).collect(),
                        comments: raw.comments.iter().map(|c| c.body.clone()).collect(),
                    },
                    branch: raw.branch.clone(),
                    paused: project.paused,
                });
            }
        }
        Ok(out)
    }
}

impl<R: GhRunner> MergeSources for LiveSources<'_, R> {
    fn base(&self) -> &str {
        self.reads.base()
    }
    fn issues(&self) -> Result<Vec<IssueRead>, String> {
        self.read_issues()
    }
    /// Read again from Linear (the team's list, whole): a fresh call, whatever was read before.
    fn issue(&self, identifier: &str) -> Result<IssueView, String> {
        self.read_issues()?.into_iter().find(|i| i.view.identifier == identifier).map(|i| i.view).ok_or_else(|| format!("{identifier} was not found"))
    }
    fn open_pr(&self, branch: &str) -> Result<Option<OpenPr>, String> {
        Ok(self.prs.prs_for_branch(branch).map_err(text)?.pr.filter(|p| p.open).map(|p| OpenPr { number: p.number, head: p.head }))
    }
    fn merged_batches(&self) -> Result<Vec<MergedBatch>, String> {
        self.reads.merged_batches().map_err(text)
    }
    fn kept_integration_branches(&self) -> Result<Vec<String>, String> {
        self.reads.kept_integration_branches().map_err(text)
    }
    fn closed_unmerged_for(&self, branch: &str) -> Result<Vec<ClosedBatch>, String> {
        self.reads.closed_unmerged_for(branch).map_err(text)
    }
    fn open_integration(&self) -> OpenIntegration {
        self.reads.open_integration()
    }
    fn pr_view(&self, pr: u64) -> Result<PrState, String> {
        self.reads.pr_view(pr).map_err(text)
    }
    fn pr_author(&self, pr: u64) -> Result<String, String> {
        self.reads.pr_author(pr).map_err(text)
    }
    fn pr_url(&self, pr: u64) -> Result<String, String> {
        self.reads.pr_url(pr).map_err(text)
    }
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, ReviewsError> {
        self.reads.reviews_checked(pr)
    }
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String> {
        self.reads.check_lines(pr).map_err(text)
    }
    fn changed_files(&self, pr: u64, head: &str) -> Result<Vec<String>, String> {
        self.reads.fetch_base().map_err(text)?;
        self.reads.fetch_pr_head(pr).map_err(text)?;
        self.reads.changed_files(head).map_err(text)
    }
    fn head_in_main(&self, pr: u64, head: &str) -> (Option<bool>, String) {
        self.reads.head_in_main_said(pr, head)
    }
    fn head_in_merge(&self, pr: u64, head: &str, merge_commit: &str) -> Option<bool> {
        self.reads.head_in_merge(pr, head, merge_commit)
    }
    fn conflicts(&self, pr: u64, head: &str) -> ConflictOutcome {
        if let Err(e) = self.reads.fetch_base().and_then(|()| self.reads.fetch_pr_head(pr)) {
            return ConflictOutcome::Unreadable(format!("not fetched: {}", text(e)));
        }
        self.batch.conflicts(&self.main_dir, &format!("origin/{}", self.reads.base()), head)
    }
    fn level(&self, pr: u64, head: &str) -> (LevelOutcome, String) {
        let body = match IGh::pr_body(&self.reads, pr) {
            Ok(b) => b,
            Err(e) => {
                return (LevelOutcome::Unreadable(format!("body not read: {e}")), String::new());
            }
        };
        if let Err(e) = self.reads.fetch_base().and_then(|()| self.reads.fetch_pr_head(pr)) {
            return (LevelOutcome::Unreadable(format!("not fetched: {}", text(e))), String::new());
        }
        let file = self.scratch.join(format!("body-{pr}.md"));
        if let Err(e) = write_private(&file, &body) {
            return (LevelOutcome::Unreadable(format!("the body of #{pr} cannot be written: {e}")), String::new());
        }
        let out = self.batch.level_decided(&self.main_dir, &format!("origin/{}", self.reads.base()), head, &file);
        let _ = std::fs::remove_file(&file);
        out
    }
    fn postsubmit_latest(&self) -> Result<RunSummary, String> {
        self.reads.postsubmit_latest().map_err(text)
    }
    fn base_head(&self) -> Result<String, String> {
        self.reads.base_head().map_err(text)
    }
    fn pr_end(&self, pr: u64) -> Result<PrEnd, String> {
        let read = IGh::merge_read(&self.reads, pr)?;
        match (read.state.as_str(), read.merge_commit) {
            ("MERGED", Some(sha)) => Ok(PrEnd::Merged(sha)),
            ("OPEN", None) => Ok(PrEnd::Open),
            ("CLOSED", None) => Ok(PrEnd::Closed),
            (state, commit) => Err(format!("#{pr} reads {state} with merge commit {commit:?}")),
        }
    }
    fn fix_state(&self, fix: &str) -> FixState {
        fix_state(self.cfg, &Trust::new(self.cfg.allowed_authors.clone()), self.reader, fix)
    }
}

/// The real integration run: `integrate::run_dispatch` over the real shell and `gh`.
///
/// The run needs two views of the one database at once: `Env::rerun` and `Env::runs` (`StoreRerun`, which only
/// notes and reads the one re-run, and `StoreRuns`, which only lists the long commands while they run) and
/// `run_dispatch`'s `&mut Store` (rebuilds, stops). One `Store` behind a `RefCell` cannot serve both (the run would
/// hold the mutable borrow while the re-run log borrows it), and an `Env` built for each phase is not possible:
/// `run_dispatch` is one call. So each gets its own connection to the same file: SQLite serialises their writes,
/// each statement commits at once, and each waits for the other's lock (`busy_timeout`, briefly for the notes).
pub struct RealIntegrate<'a> {
    pub shell: &'a dyn Shell,
    pub gh: &'a dyn IGh,
    pub batch: &'a BatchPy<'a>,
    pub main_dir: PathBuf,
    pub worktree: PathBuf,
    pub scratch: PathBuf,
    pub repo: &'a str,
    /// Read each time the run needs the time.
    pub clock: &'a dyn Fn() -> i64,
    /// Whether Kiln was asked to stop: the run checks it before each command that cannot be undone.
    pub interrupted: &'a dyn Fn() -> bool,
    pub sleep: &'a dyn Fn(Duration),
    pub test_timeout: Duration,
    /// `Config::pr_analysis`.
    pub pr_analysis: bool,
    pub db_path: PathBuf,
}

impl IntegrateRunner for RealIntegrate<'_> {
    fn run(&self, d: Dispatch, approved: &[ApprovedPr], failed: &FailedDeploys) -> Progress {
        // `Env::approved` is the pass's own list, not the dispatch's: `run_dispatch` holds the two against each other.
        if let Dispatch::No(why) = d {
            return Progress::Idle { why };
        }
        let stopped = |why: String| Progress::Stopped(Stop { step: "Start".to_string(), why, state_left: "nothing was run or changed".to_string() });
        let scoped = |s: Result<Store, crate::store::StoreError>| s.and_then(|s| s.scoped(self.repo));
        let (log, mut work) = match (scoped(Store::open(&self.db_path)), scoped(Store::open(&self.db_path))) {
            (Ok(log), Ok(work)) => (log, work),
            (Err(e), _) | (_, Err(e)) => {
                return stopped(format!("the database cannot be opened: {e}"));
            }
        };
        let rerun = StoreRerun { store: &log, clock: self.clock };
        let over_red = StoreOverRed { store: &log };
        let runs = StoreRuns { store: &log, repo: self.repo, clock: self.clock };
        let env = Env {
            shell: self.shell,
            gh: self.gh,
            batch: self.batch,
            main_dir: self.main_dir.clone(),
            worktree: self.worktree.clone(),
            scratch: self.scratch.clone(),
            clock: self.clock,
            interrupted: self.interrupted,
            sleep: self.sleep,
            repo: self.repo,
            approved,
            failed,
            rerun: &rerun,
            over_red: &over_red,
            runs: &runs,
            test_timeout: self.test_timeout,
            pr_analysis: self.pr_analysis,
        };
        run_dispatch(&env, &mut work, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::gates::Level;
    use crate::merge::integrate::{Included, LeftOut, LeftReason, Merged, Red, Stop};
    use crate::merge::plan::BatchLine;
    use crate::shared::source::SourceError;
    use crate::shared::testutil::{config, implement_config, project};
    use kiln_core::approval::ReviewState;
    use kiln_core::record::{Comment, parse_record};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const MERGE: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    const STATE_LEFT: &str = "integration PR #50 closed, branch integration/20261205-1400 kept on origin";

    fn url(n: u64) -> String {
        format!("https://github.com/o/r/pull/{n}")
    }

    /// Answers in turn; the last answer repeats.
    struct Seq<T> {
        items: Vec<T>,
        n: Cell<usize>,
    }

    impl<T: Clone> Seq<T> {
        fn new(items: Vec<T>) -> Seq<T> {
            Seq { items, n: Cell::new(0) }
        }
        fn next(&self) -> T {
            let i = self.n.get();
            self.n.set(i + 1);
            self.items[i.min(self.items.len() - 1)].clone()
        }
    }

    struct Pr {
        head: Seq<String>,
        merge_state: String,
        lines: Vec<CheckLine>,
        stderr: String,
        files: Vec<String>,
        reviews: Seq<Result<Vec<Review>, ReviewsError>>,
        author: String,
        in_main: Seq<Option<bool>>,
        conflicts: ConflictOutcome,
        level: (LevelOutcome, String),
    }

    fn approval_of(head: &str) -> Review {
        Review {
            user_id: 1,
            login: "sam".into(),
            user_type: "User".into(),
            association: "MEMBER".into(),
            state: ReviewState::Approved,
            commit_id: head.into(),
            submitted_at: 10,
        }
    }

    fn pr(head: &str) -> Pr {
        Pr {
            head: Seq::new(vec![head.into()]),
            merge_state: "CLEAN".into(),
            lines: vec![CheckLine { bucket: "pass".into(), name: "CI".into(), link: "https://x/actions/runs/1".into() }],
            stderr: String::new(),
            files: vec![],
            reviews: Seq::new(vec![Ok(vec![approval_of(head)])]),
            author: "app".into(),
            in_main: Seq::new(vec![Some(false)]),
            conflicts: ConflictOutcome::Clean,
            level: (LevelOutcome::Level(Level::Patch), "patch".into()),
        }
    }

    fn add_comment(view: &mut IssueView, body: &str) {
        let c = Comment { id: format!("c{}", view.comments.len()), author: "bot".into(), created_at: 100 + view.comments.len() as i64, body: body.into() };
        view.comments.push(body.into());
        view.records.extend(parse_record(&c));
    }

    fn issue(n: u64, state: &str) -> IssueRead {
        let mut view = IssueView { identifier: format!("CLM-{n}"), state: state.into(), labels: vec![], updated_at: 0, records: vec![], comments: vec![] };
        add_comment(&mut view, &format!("**Factory \u{b7} PR** {}", url(9 + n)));
        IssueRead { view, branch: format!("b{n}"), paused: false }
    }

    type Hook = Box<dyn Fn(&World)>;
    type Setup = Box<dyn Fn(&mut World)>;

    struct World {
        issues: RefCell<Vec<IssueRead>>,
        prs: HashMap<u64, Pr>,
        batches: RefCell<Vec<MergedBatch>>,
        kept: RefCell<Result<Vec<String>, String>>,
        closed: RefCell<HashMap<String, Vec<ClosedBatch>>>,
        open: RefCell<OpenIntegration>,
        postsubmit: RefCell<Result<RunSummary, String>>,
        /// Where `main` is; the default is the commit of `success()`.
        main: RefCell<Result<String, String>>,
        main_reads: Cell<u32>,
        /// The merge commit of each integration PR; one not here cannot be read.
        ends: RefCell<HashMap<u64, PrEnd>>,
        in_merge: Option<bool>,
        writes: RefCell<Vec<String>>,
        fail_write: Cell<Option<usize>>,
        calls: RefCell<Vec<Dispatch>>,
        /// What each run was given of the merges and the open fixes.
        failed: RefCell<Vec<FailedDeploys>>,
        /// How the tracker has each fix; one not here is not found.
        fixes: RefCell<HashMap<String, FixState>>,
        fix_reads: RefCell<Vec<String>>,
        progress: RefCell<Progress>,
        on_run: RefCell<Option<Hook>>,
        /// Read name to the call (from 0) that fails.
        fail_read: RefCell<HashMap<&'static str, usize>>,
        read_calls: RefCell<HashMap<&'static str, usize>>,
    }

    fn success() -> RunSummary {
        RunSummary { id: 1, status: "completed".into(), conclusion: Some("success".into()), head_sha: MERGE.into(), url: "https://x/1".into() }
    }

    impl World {
        fn new() -> World {
            World {
                issues: RefCell::new(vec![]),
                prs: HashMap::new(),
                batches: RefCell::new(vec![]),
                kept: RefCell::new(Ok(vec![])),
                closed: RefCell::new(HashMap::new()),
                open: RefCell::new(OpenIntegration::None),
                postsubmit: RefCell::new(Ok(success())),
                main: RefCell::new(Ok(MERGE.into())),
                main_reads: Cell::new(0),
                ends: RefCell::new(HashMap::new()),
                in_merge: Some(true),
                writes: RefCell::new(vec![]),
                fail_write: Cell::new(None),
                calls: RefCell::new(vec![]),
                failed: RefCell::new(vec![]),
                fixes: RefCell::new(HashMap::new()),
                fix_reads: RefCell::new(vec![]),
                progress: RefCell::new(Progress::Idle { why: "none".into() }),
                on_run: RefCell::new(None),
                fail_read: RefCell::new(HashMap::new()),
                read_calls: RefCell::new(HashMap::new()),
            }
        }

        /// Issue CLM-`n` in review with its factory PR `9 + n` approved by a person at `head`.
        fn with_pr(mut self, n: u64) -> World {
            let head = format!("{n:x}").repeat(40)[..40].to_string();
            self.issues.borrow_mut().push(issue(n, "In Review"));
            self.prs.insert(9 + n, pr(&head));
            self
        }

        fn head(n: u64) -> String {
            format!("{n:x}").repeat(40)[..40].to_string()
        }

        /// Whether this call of the read is the one made to fail.
        fn down(&self, name: &'static str) -> bool {
            let n = {
                let mut calls = self.read_calls.borrow_mut();
                let n = calls.entry(name).or_insert(0);
                *n += 1;
                *n - 1
            };
            self.fail_read.borrow().get(name) == Some(&n)
        }

        fn fail(&self, name: &'static str, call: usize) {
            self.fail_read.borrow_mut().insert(name, call);
        }

        fn edit_issue(&self, n: u64, f: impl FnOnce(&mut IssueView)) {
            let mut issues = self.issues.borrow_mut();
            f(&mut issues.iter_mut().find(|i| i.view.identifier == format!("CLM-{n}")).unwrap().view);
        }

        fn write(&self, what: String) -> Result<(), SourceError> {
            let mut writes = self.writes.borrow_mut();
            let index = writes.len();
            writes.push(what);
            match self.fail_write.get() {
                Some(at) if at == index => Err(SourceError::Transport("the write failed".into())),
                _ => Ok(()),
            }
        }

        fn merged_batch(&self, lines: &[(u64, u64)]) {
            let lines =
                lines.iter().map(|(pr, n)| BatchLine { pr: *pr, head: World::head(*n), issue: Some(format!("CLM-{n}")), level: "patch".into() }).collect();
            self.batches.borrow_mut().push(MergedBatch {
                number: 50,
                url: url(50),
                title: "Release 0.37.0: CLM-1, CLM-2".into(),
                merge_commit: MERGE.into(),
                bot: true,
                lines,
            });
        }
    }

    impl MergeSources for World {
        fn base(&self) -> &str {
            "main"
        }
        fn issues(&self) -> Result<Vec<IssueRead>, String> {
            Ok(self.issues.borrow().clone())
        }
        fn issue(&self, id: &str) -> Result<IssueView, String> {
            if self.down("issue") {
                return Err("linear is down".into());
            }
            self.issues.borrow().iter().find(|i| i.view.identifier == id).map(|i| i.view.clone()).ok_or_else(|| format!("no issue {id}"))
        }
        fn open_pr(&self, branch: &str) -> Result<Option<OpenPr>, String> {
            let n: u64 = branch.trim_start_matches('b').parse().unwrap();
            Ok(self.prs.get(&(9 + n)).map(|p| OpenPr { number: 9 + n, head: p.head.items[0].clone() }))
        }
        fn merged_batches(&self) -> Result<Vec<MergedBatch>, String> {
            Ok(self.batches.borrow().clone())
        }
        fn kept_integration_branches(&self) -> Result<Vec<String>, String> {
            self.kept.borrow().clone()
        }
        fn closed_unmerged_for(&self, branch: &str) -> Result<Vec<ClosedBatch>, String> {
            Ok(self.closed.borrow().get(branch).cloned().unwrap_or_default())
        }
        fn open_integration(&self) -> OpenIntegration {
            self.open.borrow().clone()
        }
        fn pr_view(&self, n: u64) -> Result<PrState, String> {
            if self.down("pr_view") {
                return Err("gh is down".into());
            }
            let p = self.prs.get(&n).ok_or("no such PR")?;
            Ok(PrState { state: "OPEN".into(), is_draft: false, base: "main".into(), head: p.head.next(), merge_state: p.merge_state.clone() })
        }
        fn pr_author(&self, n: u64) -> Result<String, String> {
            if self.down("pr_author") {
                return Err("gh is down".into());
            }
            Ok(self.prs[&n].author.clone())
        }
        fn pr_url(&self, n: u64) -> Result<String, String> {
            if self.down("pr_url") {
                return Err("gh is down".into());
            }
            Ok(url(n))
        }
        fn reviews(&self, n: u64) -> Result<Vec<Review>, ReviewsError> {
            if self.down("reviews") {
                return Err(ReviewsError::Failed("gh is down".into()));
            }
            self.prs[&n].reviews.next()
        }
        fn check_lines(&self, n: u64) -> Result<(Vec<CheckLine>, String), String> {
            if self.down("check_lines") {
                return Err("gh is down".into());
            }
            Ok((self.prs[&n].lines.clone(), self.prs[&n].stderr.clone()))
        }
        fn changed_files(&self, n: u64, _: &str) -> Result<Vec<String>, String> {
            Ok(self.prs[&n].files.clone())
        }
        fn head_in_main(&self, n: u64, _: &str) -> (Option<bool>, String) {
            let said = self.prs[&n].in_main.next();
            let text = match said {
                Some(true) => "ancestor 0",
                Some(false) => "ancestor 1",
                None => "not fetched: origin is down",
            };
            (said, text.to_string())
        }
        fn head_in_merge(&self, _: u64, _: &str, _: &str) -> Option<bool> {
            self.in_merge
        }
        fn conflicts(&self, n: u64, _: &str) -> ConflictOutcome {
            self.prs[&n].conflicts.clone()
        }
        fn level(&self, n: u64, _: &str) -> (LevelOutcome, String) {
            self.prs[&n].level.clone()
        }
        fn postsubmit_latest(&self) -> Result<RunSummary, String> {
            self.postsubmit.borrow().clone()
        }
        fn base_head(&self) -> Result<String, String> {
            self.main_reads.set(self.main_reads.get() + 1);
            self.main.borrow().clone()
        }
        fn pr_end(&self, pr: u64) -> Result<PrEnd, String> {
            self.ends.borrow().get(&pr).cloned().ok_or_else(|| "gh is down".to_string())
        }
        fn fix_state(&self, fix: &str) -> FixState {
            self.fix_reads.borrow_mut().push(fix.to_string());
            self.fixes.borrow().get(fix).cloned().unwrap_or(FixState::Missing("no such work item".into()))
        }
    }

    impl IssueWriter for World {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.write(format!("comment {id}: {body}"))?;
            let mut issues = self.issues.borrow_mut();
            add_comment(&mut issues.iter_mut().find(|i| i.view.identifier == id).unwrap().view, body);
            Ok(())
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            self.write(format!("state {id}: {state}"))?;
            self.issues.borrow_mut().iter_mut().find(|i| i.view.identifier == id).unwrap().view.state = state.into();
            Ok(())
        }
        fn add_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.write(format!("label {id}: {label}"))?;
            self.issues.borrow_mut().iter_mut().find(|i| i.view.identifier == id).unwrap().view.labels.push(label.into());
            Ok(())
        }
        fn remove_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.write(format!("unlabel {id}: {label}"))
        }
    }

    impl kiln_core::tracker::Notifier for World {
        fn assign_if_unassigned(&self, id: &str, email: &str) -> Result<kiln_core::tracker::Assignee, SourceError> {
            self.write(format!("assign {id}: {email}"))?;
            Ok(kiln_core::tracker::Assignee::Assigned)
        }
        fn mention(&self, id: &str, email: &str, _: &str) -> Result<(), SourceError> {
            self.write(format!("mention {id}: {email}"))
        }
    }

    impl IntegrateRunner for World {
        fn run(&self, d: Dispatch, _approved: &[ApprovedPr], failed: &FailedDeploys) -> Progress {
            self.calls.borrow_mut().push(d);
            self.failed.borrow_mut().push(failed.clone());
            if let Some(hook) = self.on_run.borrow().as_ref() {
                hook(self);
            }
            self.progress.borrow().clone()
        }
    }

    fn cfg() -> Config {
        let mut c = config(vec![project("p", false)]);
        c.allowed_authors = vec!["bot".into()];
        c.implement = Ok(implement_config(true));
        c
    }

    fn run_with(w: &World, store: Option<&Store>, dry_run: bool) -> MergeReport {
        run_with_cfg(cfg(), w, store, dry_run)
    }

    fn run_with_cfg(cfg: Config, w: &World, store: Option<&Store>, dry_run: bool) -> MergeReport {
        let never = || false;
        let trust = kiln_core::trust::Trust::new(["bot".to_string()]);
        let notify = crate::notify::testkit::env(&cfg, &trust, w);
        merge_once(&MergeEnv {
            notify: notify.as_ref(),
            cfg: &cfg,
            reads: w,
            writer: w,
            integrate: w,
            store,
            now: 1_000,
            interrupted: &never,
            dry_run,
            preflight: &|| Ok(()),
        })
    }

    /// A live pass whose database records that this Kiln opened #50, the open integration PR of the tests.
    fn run(w: &World) -> MergeReport {
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        run_with(w, Some(&store), false)
    }

    fn included(n: u64) -> Included {
        Included { pr: 9 + n, head: World::head(n), issue: Some(format!("CLM-{n}")), level: Level::Patch }
    }

    fn merged(included: Vec<Included>, left_out: Vec<LeftOut>) -> Progress {
        Progress::Merged(Merged { pr: 50, version: "0.37.0".into(), merge_sha: MERGE.into(), included, left_out, state_left: vec![] })
    }

    fn merged_text(n: u64) -> String {
        format!("**Factory \u{b7} merged** {} `{MERGE}` (batch {}, 0.37.0)", url(9 + n), url(50))
    }

    fn writes(w: &World) -> Vec<String> {
        w.writes.borrow().clone()
    }

    fn two() -> World {
        World::new().with_pr(1).with_pr(2)
    }

    #[test]
    fn a_pass_with_nothing_approved_dispatches_nothing() {
        let w = World::new();
        let r = run(&w);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty(), "{r:?}");
        assert!(r.dispatch.contains("no PR is approved"), "{}", r.dispatch);
        assert!(r.errors.is_empty() && !r.dispatched);
        assert_eq!(r.deploy_clear.as_deref(), Some("clear"));
    }

    #[test]
    fn the_dispatch_waits_while_the_deploy_is_not_clear() {
        let w = World::new().with_pr(1);
        *w.postsubmit.borrow_mut() = Ok(RunSummary { status: "in_progress".into(), conclusion: None, ..success() });
        let r = run(&w);
        assert!(w.calls.borrow().is_empty());
        assert!(r.deploy_clear.as_deref().unwrap().starts_with("not clear"), "{r:?}");
        assert!(r.prs[0].what.starts_with("approved"), "the PR is still taken through the gates: {:?}", r.prs);
    }

    // ---- a red `main` and the fix of its failed deploy ----

    fn deploy_cfg(file_fix: bool) -> Config {
        let mut c = cfg();
        c.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 120, file_fix });
        c
    }

    /// The pass of `w` dispatches nothing and says the deploy is not clear.
    fn assert_blocked(w: &World, r: &MergeReport, name: &str) {
        assert!(w.calls.borrow().is_empty(), "{name}: {:?}", w.calls.borrow());
        assert!(r.deploy_clear.as_deref().unwrap().starts_with("not clear"), "{name}: {r:?}");
        assert!(r.dispatch.contains("the deploy is not clear"), "{name}: {}", r.dispatch);
    }

    /// The red `main` with its fix, but the tracker has the fix as `state`: nothing is dispatched.
    fn with_the_fix(state: FixState) -> MergeReport {
        let w = red_main_with_its_fix();
        w.fixes.borrow_mut().insert("CLM-1".into(), state);
        let r = run_red(&w, deploy_cfg(true));
        assert_blocked(&w, &r, "the fix");
        r
    }

    #[test]
    fn a_done_fix_does_not_open_the_gate() {
        assert_eq!(with_the_fix(FixState::Done(None)).errors, [""; 0]);
    }

    #[test]
    fn a_canceled_fix_does_not_open_the_gate() {
        assert_eq!(with_the_fix(FixState::Closed("Canceled".into())).errors, [""; 0]);
    }

    #[test]
    fn a_missing_fix_does_not_open_the_gate() {
        assert_eq!(with_the_fix(FixState::Missing("gone".into())).errors, [""; 0]);
    }

    #[test]
    fn an_unreadable_fix_does_not_open_the_gate_and_is_reported() {
        let r = with_the_fix(FixState::Unreadable("linear is down".into()));
        assert_eq!(r.errors, ["the fix CLM-1 could not be read, so it is not merged over a red main: linear is down"]);
    }

    #[test]
    fn a_red_commit_that_was_itself_merged_over_a_red_main_blocks() {
        // CLM-3 is all that is read: the batch it fixed was Canceled, or Done more than seven days ago.
        type Setup = fn(&World, &Store);
        let cases: [(&str, Setup, bool); 6] = [
            ("the commit is known", |_, s| s.note_over_red(40).and_then(|()| s.note_over_red_merged(40, MERGE)).unwrap(), false),
            (
                "the pass was killed between the merge and the note of its commit",
                |w, s| {
                    s.note_over_red(40).unwrap();
                    w.ends.borrow_mut().insert(40, PrEnd::Merged(MERGE.into()));
                },
                false,
            ),
            ("GitHub cannot say whether it merged", |_, s| s.note_over_red(40).unwrap(), false),
            (
                "it is still open",
                |w, s| {
                    s.note_over_red(40).unwrap();
                    w.ends.borrow_mut().insert(40, PrEnd::Open);
                },
                true,
            ),
            (
                "it was closed and never merged",
                |w, s| {
                    s.note_over_red(40).unwrap();
                    w.ends.borrow_mut().insert(40, PrEnd::Closed);
                },
                true,
            ),
            ("another commit", |_, s| s.note_over_red(40).and_then(|()| s.note_over_red_merged(40, H1)).unwrap(), true),
        ];
        for (name, setup, merges) in cases {
            let dir = tempfile::tempdir().unwrap();
            let store = store_that_opened(&dir, &[50]);
            let w = red_main_with_its_fix();
            setup(&w, &store);
            let r = run_with_cfg(deploy_cfg(true), &w, Some(&store), false);
            if merges {
                assert_eq!(dispatched(&w), [vec![10]], "{name}: {r:?}");
                // Closed, it is asked of GitHub no more; one that is open may still merge.
                assert_eq!(store.over_red().unwrap().is_empty(), name.contains("closed"), "{name}");
                continue;
            }
            assert_blocked(&w, &r, name);
            let unread = name.starts_with("GitHub");
            assert_eq!(r.errors.iter().any(|e| e.contains("the merges over a red main could not be read") && e.contains("gh is down")), unread, "{name}");
            // What GitHub said is kept: the next pass does not ask again.
            assert_eq!(store.over_red().unwrap(), [(40, (!unread).then(|| MERGE.to_string()))], "{name}");
        }
        // A database that cannot be read.
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        store.db.execute("DROP TABLE merge_over_red", []).unwrap();
        let w = red_main_with_its_fix();
        let r = run_with_cfg(deploy_cfg(true), &w, Some(&store), false);
        assert_blocked(&w, &r, "no table");
        // A live pass without a database knows nothing; a dry run says so, and what it would do.
        let w = red_main_with_its_fix();
        assert_blocked(&w, &run_with_cfg(deploy_cfg(true), &w, None, false), "no database");
        let w = red_main_with_its_fix();
        let r = run_with_cfg(deploy_cfg(true), &w, None, true);
        assert!(r.dispatch.contains("a new batch: #10") && r.notes.iter().any(|n| n.contains("was itself merged over a red main")), "{r:?}");
    }

    #[test]
    fn a_red_main_that_has_moved_on_dispatches_nothing_and_records_no_stop() {
        for (main, says) in [(Ok(H1.to_string()), H1), (Err("origin is down".to_string()), "origin is down")] {
            let dir = tempfile::tempdir().unwrap();
            let store = store_that_opened(&dir, &[50]);
            let w = red_main_with_its_fix();
            *w.main.borrow_mut() = main.clone();
            let r = run_with_cfg(deploy_cfg(true), &w, Some(&store), false);
            assert_blocked(&w, &r, says);
            let clear = r.deploy_clear.clone().unwrap();
            assert!(clear.contains("main is red") && clear.contains(says), "{clear}");
            assert_eq!(r.errors.is_empty(), main.is_ok(), "{:?}", r.errors);
            assert!(store.open_stop().unwrap().is_none() && r.stopped.is_none());
        }
        // Where `main` is matters only for a red one with its fix approved.
        let w = red_main_with_its_fix();
        *w.postsubmit.borrow_mut() = Ok(success());
        run_red(&w, deploy_cfg(true));
        let mut unapproved = red_main_with_its_fix();
        unapproved.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![])]);
        run_red(&unapproved, deploy_cfg(true));
        assert_eq!((w.main_reads.get(), unapproved.main_reads.get()), (0, 0));
    }

    fn fails(sha: &str) -> RunSummary {
        RunSummary { conclusion: Some("failure".into()), head_sha: sha.into(), ..success() }
    }

    /// CLM-3 merged at `MERGE`, its deploy failed, a person cleared the failure, and `main` is red from it. Its fix is CLM-1,
    /// open in the tracker, whose PR #10 is approved. So is #11 of CLM-2, which has nothing to do with it.
    fn red_main_with_its_fix() -> World {
        let w = two();
        let mut failed = issue(3, "In Progress");
        for body in [merged_text(3), "**Factory \u{b7} handed back** (deploy)\nFAILED: x".into(), "**Factory \u{b7} deploy-fix** CLM-1".into()] {
            add_comment(&mut failed.view, &body);
        }
        w.issues.borrow_mut().push(failed);
        w.fixes.borrow_mut().insert("CLM-1".into(), FixState::Open);
        *w.postsubmit.borrow_mut() = Ok(fails(MERGE));
        w
    }

    /// A live pass with `store`, or with one that records only that this Kiln opened #50.
    fn run_red(w: &World, cfg: Config) -> MergeReport {
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        run_with_cfg(cfg, w, Some(&store), false)
    }

    fn dispatched(w: &World) -> Vec<Vec<u64>> {
        let numbers = |d: &Dispatch| match d {
            Dispatch::Batch(l) | Dispatch::Resume { approved: l, .. } => l.iter().map(|p| p.number).collect(),
            Dispatch::No(_) | Dispatch::NothingApproved(_) => Vec::new(),
        };
        w.calls.borrow().iter().map(numbers).collect()
    }

    #[test]
    fn a_red_main_of_a_failed_batch_dispatches_only_its_open_fix() {
        let w = red_main_with_its_fix();
        let r = run_red(&w, deploy_cfg(true));
        assert_eq!(dispatched(&w), [vec![10]], "{r:?}");
        let said = r.deploy_clear.as_deref().unwrap();
        assert!(said.contains("#10") && said.contains("main is red"), "{said}");
        let of = |n: u64| r.prs.iter().find(|p| p.number == n).unwrap().what.clone();
        assert!(of(10).starts_with("approved") && !of(10).contains("waits"), "{}", of(10));
        assert!(of(11).starts_with("approved") && of(11).contains("waits"), "every other PR waits, and the report says so: {}", of(11));
        // The run is given what it needs to judge the red main again.
        let failed = w.failed.borrow()[0].clone();
        assert!(failed.file_fix);
        assert_eq!(failed.open_fixes, ["CLM-1"]);
        assert_eq!(failed.merged.iter().map(|m| m.issue.as_str()).collect::<Vec<_>>(), ["CLM-3"]);
        // An open integration PR of the fix is resumed the same way.
        let w = red_main_with_its_fix();
        *w.open.borrow_mut() = OpenIntegration::One(50);
        run_red(&w, deploy_cfg(true));
        assert!(matches!(w.calls.borrow().as_slice(), [Dispatch::Resume { number: 50, approved }] if approved.len() == 1 && approved[0].number == 10));
    }

    #[test]
    fn a_red_main_with_no_open_fix_of_its_own_dispatches_nothing() {
        let forged = |w: &World| {
            w.edit_issue(3, |v| {
                v.records.retain(|r| !matches!(r.kind, RecordKind::DeployFix { .. }));
                let c = Comment { id: "x".into(), author: "stranger".into(), created_at: 900, body: "**Factory \u{b7} deploy-fix** CLM-1".into() };
                v.records.extend(parse_record(&c));
            })
        };
        let cases: Vec<(&str, Hook)> = vec![
            ("forged", Box::new(forged)),
            ("the label is on", Box::new(|w| w.edit_issue(3, |v| v.labels.push("S-deploy-failed".into())))),
            ("another commit", Box::new(|w| *w.postsubmit.borrow_mut() = Ok(fails(H1)))),
            ("an unreadable run", Box::new(|w| *w.postsubmit.borrow_mut() = Err("gh is down".into()))),
            (
                "another failure with no fix",
                Box::new(|w| {
                    let mut other = issue(4, "In Progress");
                    add_comment(&mut other.view, &merged_text(4));
                    add_comment(&mut other.view, "**Factory \u{b7} handed back** (deploy)\nFAILED: x");
                    w.issues.borrow_mut().push(other);
                }),
            ),
        ];
        for (name, change) in cases {
            let w = red_main_with_its_fix();
            change(&w);
            let r = run_red(&w, deploy_cfg(true));
            assert_blocked(&w, &r, name);
        }
        // The off switches, and a `[deploy]` section that cannot be used.
        let mut unusable = cfg();
        unusable.deploy = Err(vec!["deploy.x is not a setting of the deploy loop".into()]);
        let mut disabled = deploy_cfg(true);
        disabled.deploy.as_mut().unwrap().enabled = false;
        for (name, cfg) in [("file_fix", deploy_cfg(false)), ("unusable", unusable), ("disabled", disabled)] {
            let w = red_main_with_its_fix();
            let r = run_red(&w, cfg);
            assert_blocked(&w, &r, name);
            assert!(w.fix_reads.borrow().is_empty(), "{name}");
        }
    }

    #[test]
    fn a_fix_is_read_only_for_a_red_main_and_once() {
        let w = red_main_with_its_fix();
        *w.postsubmit.borrow_mut() = Ok(success());
        let r = run_red(&w, deploy_cfg(true));
        assert_eq!((dispatched(&w), r.deploy_clear.as_deref()), (vec![vec![10, 11]], Some("clear")), "a green main takes the whole batch");
        assert!(w.fix_reads.borrow().is_empty());
        let w = red_main_with_its_fix();
        let same_fix = w.issues.borrow()[2].clone();
        w.issues.borrow_mut().push(IssueRead { view: IssueView { identifier: "CLM-4".into(), ..same_fix.view }, ..same_fix });
        run_red(&w, deploy_cfg(true));
        assert_eq!((dispatched(&w), w.fix_reads.borrow().clone()), (vec![vec![10]], vec!["CLM-1".to_string()]));
    }

    #[test]
    fn a_red_main_whose_fix_is_not_approved_closes_no_open_integration_pr() {
        // Only the other PR is approved: that is not "nothing is approved", which would throw #50 away.
        let mut w = red_main_with_its_fix();
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![])]);
        *w.open.borrow_mut() = OpenIntegration::One(50);
        let r = run_red(&w, deploy_cfg(true));
        assert_blocked(&w, &r, "the fix waits");
        let of = |n: u64| r.prs.iter().find(|p| p.number == n).unwrap().what.clone();
        assert!(of(10).starts_with("waits") && of(11).starts_with("approved"), "{:?}", r.prs);
        assert!(w.writes.borrow().is_empty() && r.errors.is_empty(), "{:?} {:?}", w.writes.borrow(), r.errors);
        // Nor when its approval goes between the gates and the dispatch.
        let mut w = red_main_with_its_fix();
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![approval_of(&World::head(1))]), Ok(vec![])]);
        *w.open.borrow_mut() = OpenIntegration::One(50);
        let r = run_red(&w, deploy_cfg(true));
        assert!(w.calls.borrow().is_empty(), "{r:?}");
        assert!(r.dispatch.contains("the deploy is not clear"), "{}", r.dispatch);
    }

    #[test]
    fn a_fix_merged_over_a_red_main_leaves_an_open_search_as_it_is() {
        let search = crate::merge::bisect::start(&[11, 12], 40);
        let left_out = Red { what: "tests failed".into(), included: vec![included(1)], left_out: vec![], state_left: STATE_LEFT.into() };
        for progress in [merged(vec![included(1)], vec![]), Progress::Red(left_out)] {
            let dir = tempfile::tempdir().unwrap();
            let store = store_that_opened(&dir, &[50]);
            store.save_bisect(&search).unwrap();
            let w = red_main_with_its_fix();
            let red = matches!(progress, Progress::Red(_));
            *w.progress.borrow_mut() = progress;
            let r = run_with_cfg(deploy_cfg(true), &w, Some(&store), false);
            assert_eq!(dispatched(&w), [vec![10]], "the fix goes before the search's next group: {r:?}");
            assert_eq!(store.bisect_state().unwrap(), Some(search.clone()));
            assert_eq!(r.hand_backs.len(), usize::from(red), "a red fix goes to a person: {:?}", r.hand_backs);
        }
    }

    #[test]
    fn an_unreadable_read_dispatches_nothing_and_says_which() {
        let w = World::new().with_pr(1);
        *w.kept.borrow_mut() = Err("ls-remote exited 128".into());
        let r = run(&w);
        assert!(w.calls.borrow().is_empty());
        assert!(r.errors.iter().any(|e| e.contains("ls-remote exited 128")), "{:?}", r.errors);
        let r2 = {
            let w = World::new().with_pr(1);
            *w.postsubmit.borrow_mut() = Err("no run".into());
            let r = run(&w);
            assert!(w.calls.borrow().is_empty());
            r
        };
        assert!(r2.errors.iter().any(|e| e.contains("no run")), "{:?}", r2.errors);
    }

    #[test]
    fn two_open_integration_prs_dispatch_nothing() {
        let w = World::new().with_pr(1);
        *w.open.borrow_mut() = OpenIntegration::Many;
        let r = run(&w);
        assert!(w.calls.borrow().is_empty());
        assert!(r.dispatch.contains("two or more"), "{}", r.dispatch);
    }

    #[test]
    fn an_open_stop_blocks_dispatch_but_not_missing_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        store
            .record_stop(&crate::store::MergeStop {
                id: 0,
                step: "step 7.1".into(),
                reason: "main's deploy".into(),
                integration_pr: None,
                head: None,
                at: 1,
                cleared_at: None,
            })
            .unwrap();
        let w = two();
        w.merged_batch(&[(11, 2)]);
        w.edit_issue(2, |v| v.state = "In Progress".into());
        let r = run_with(&w, Some(&store), false);
        assert!(w.calls.borrow().is_empty(), "{r:?}");
        assert!(r.dispatch.contains("stop"), "{}", r.dispatch);
        assert_eq!(writes(&w), [format!("comment CLM-2: {}", merged_text(2))]);
    }

    #[test]
    fn an_approval_dismissed_between_the_gates_and_the_dispatch_drops_that_pr() {
        let mut w = two();
        let dismissed = Review { state: ReviewState::Dismissed, ..approval_of(&World::head(1)) };
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![approval_of(&World::head(1))]), Ok(vec![dismissed])]);
        *w.progress.borrow_mut() = Progress::Idle { why: "x".into() };
        let r = run(&w);
        let calls = w.calls.borrow();
        let [Dispatch::Batch(list)] = calls.as_slice() else { panic!("{calls:?} {r:?}") };
        assert_eq!(list.iter().map(|p| p.number).collect::<Vec<_>>(), [11], "only the PR still approved is dispatched");
        assert!(r.prs.iter().any(|l| l.number == 10 && l.what.contains("dropped before the dispatch")), "{:?}", r.prs);
    }

    #[test]
    fn an_approval_dismissed_for_the_only_pr_dispatches_nothing_or_throws_the_open_batch_away() {
        let mut w = World::new().with_pr(1);
        let dismissed = Review { state: ReviewState::Dismissed, ..approval_of(&World::head(1)) };
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![approval_of(&World::head(1))]), Ok(vec![dismissed])]);
        run(&w);
        assert!(w.calls.borrow().is_empty());
        *w.open.borrow_mut() = OpenIntegration::One(50);
        w.prs.get_mut(&10).unwrap().reviews.n.set(0);
        run(&w);
        assert_eq!(*w.calls.borrow(), [Dispatch::NothingApproved(50)]);
    }

    #[test]
    fn a_head_that_moved_between_the_gates_and_the_dispatch_drops_that_pr() {
        let mut w = two();
        w.prs.get_mut(&11).unwrap().head = Seq::new(vec![World::head(2), World::head(2), H1.to_string()]);
        let r = run(&w);
        let calls = w.calls.borrow();
        let [Dispatch::Batch(list)] = calls.as_slice() else { panic!("{calls:?}") };
        assert_eq!(list.iter().map(|p| p.number).collect::<Vec<_>>(), [10]);
        assert!(r.prs.iter().any(|l| l.number == 11 && l.what.contains("dropped before the dispatch")), "{:?}", r.prs);
    }

    #[test]
    fn a_head_other_than_the_one_the_checks_read_is_left_for_the_next_pass() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().head = Seq::new(vec![World::head(1), H2.to_string()]);
        let r = run(&w);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty());
        assert!(r.prs[0].what.starts_with("left"), "{:?}", r.prs);
    }

    #[test]
    fn merged_posts_one_record_per_included_pr_with_the_exact_text() {
        let w = two();
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        let r = run(&w);
        assert_eq!(writes(&w), [format!("comment CLM-1: {}", merged_text(1)), format!("comment CLM-2: {}", merged_text(2))]);
        assert_eq!(r.records.len(), 2);
        assert_eq!(r.merged, 2);
        assert!(r.outcome.as_deref().unwrap().starts_with(&format!("Merged: #50 (0.37.0, merge {MERGE})")), "{:?}", r.outcome);
        let calls = w.calls.borrow();
        let [Dispatch::Batch(list)] = calls.as_slice() else { panic!() };
        assert_eq!(list[0].line(), format!("PR: #10 head {} issue CLM-1 approval person sam", World::head(1)));
    }

    #[test]
    fn a_pr_that_already_has_its_merged_record_gets_none() {
        let w = two();
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        *w.on_run.borrow_mut() = Some(Box::new(|w| w.edit_issue(1, |v| add_comment(v, &merged_text(1)))));
        run(&w);
        assert_eq!(writes(&w), [format!("comment CLM-2: {}", merged_text(2))]);
    }

    #[test]
    fn a_pr_listed_twice_gets_one_record() {
        let w = World::new().with_pr(1);
        *w.progress.borrow_mut() = merged(vec![included(1), included(1)], vec![]);
        run(&w);
        assert_eq!(writes(&w).len(), 1, "{:?}", writes(&w));
        let w = World::new().with_pr(1);
        w.edit_issue(1, |v| v.state = "In Progress".into());
        w.merged_batch(&[(10, 1)]);
        w.merged_batch(&[(10, 1)]);
        run(&w);
        assert_eq!(writes(&w).len(), 1, "{:?}", writes(&w));
    }

    #[test]
    fn merged_with_no_issue_posts_and_hands_back_nothing() {
        let w = World::new().with_pr(1);
        *w.progress.borrow_mut() = merged(vec![Included { issue: None, ..included(1) }], vec![]);
        let r = run(&w);
        assert!(writes(&w).is_empty());
        assert!(r.notes.iter().any(|n| n.contains("#10") && n.contains("no issue")), "{:?}", r.notes);
    }

    #[test]
    fn closing_failed_with_the_head_in_main_posts_the_record_and_leaves_the_pr() {
        let mut w = two();
        w.prs.get_mut(&10).unwrap().in_main = Seq::new(vec![Some(false), Some(true)]);
        let left = LeftOut { pr: 10, reason: LeftReason::ClosingFailed, output: "OPEN".into() };
        *w.progress.borrow_mut() = merged(vec![included(2)], vec![left]);
        let r = run(&w);
        assert_eq!(writes(&w), [format!("comment CLM-2: {}", merged_text(2)), format!("comment CLM-1: {}", merged_text(1))]);
        assert!(r.notes.iter().any(|n| n.contains("#10") && n.contains("still open on GitHub")), "{:?}", r.notes);
    }

    #[test]
    fn closing_failed_with_the_head_not_in_main_hands_back() {
        let w = two();
        let left = LeftOut { pr: 10, reason: LeftReason::ClosingFailed, output: "OPEN".into() };
        *w.progress.borrow_mut() = merged(vec![included(2)], vec![left]);
        let r = run(&w);
        let writes = writes(&w);
        assert_eq!(writes[1], "label CLM-1: S-needs-review");
        assert!(writes[2].starts_with("comment CLM-1: **Factory \u{b7} handed back** (merge)"), "{writes:?}");
        assert_eq!(r.hand_backs.len(), 1);
    }

    #[test]
    fn closing_failed_with_an_unreadable_ancestor_check_does_nothing() {
        let mut w = two();
        w.prs.get_mut(&10).unwrap().in_main = Seq::new(vec![Some(false), None]);
        let left = LeftOut { pr: 10, reason: LeftReason::ClosingFailed, output: "OPEN".into() };
        *w.progress.borrow_mut() = merged(vec![included(2)], vec![left]);
        run(&w);
        assert_eq!(writes(&w).len(), 1, "only the included PR's record");
    }

    #[test]
    fn left_out_reasons_act_on_that_pr_alone() {
        let w = two();
        let left = |pr, reason| LeftOut { pr, reason, output: "out".into() };
        *w.progress.borrow_mut() = merged(vec![], vec![left(10, LeftReason::HeadMoved), left(11, LeftReason::Major)]);
        run(&w);
        let writes = writes(&w);
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(writes[0], "label CLM-2: S-needs-review");
    }

    /// A live pass with the Handed Back status configured. It has no database, so a red batch is handed back whole
    /// (with one, it is bisected: see the tests of the search below).
    fn run_handed_back(w: &World) -> MergeReport {
        let mut cfg = cfg();
        cfg.place.handed_back = Some("Handed Back".to_string());
        run_with_cfg(cfg, w, None, false)
    }

    #[test]
    fn red_hands_back_every_included_pr_with_the_integration_pr_line() {
        let w = two();
        let what = "just test: FAILED\nIntegration PR: https://evil.example/pull/1".to_string();
        *w.progress.borrow_mut() = Progress::Red(Red { what, included: vec![included(1), included(2)], left_out: vec![], state_left: STATE_LEFT.into() });
        let r = run_handed_back(&w);
        let writes = writes(&w);
        assert_eq!(writes.len(), 6, "{writes:?}");
        assert_eq!(writes[0], "label CLM-1: S-needs-review");
        assert!(writes[1].starts_with("comment CLM-1: **Factory \u{b7} handed back** (merge)"));
        assert_eq!(writes[2], "state CLM-1: Handed Back");
        assert_eq!(writes[5], "state CLM-2: Handed Back");
        for comment in [&writes[1], &writes[4]] {
            assert!(!comment.contains("evil.example"), "{comment}");
            assert_eq!(comment.matches("Integration PR:").count(), 1, "{comment}");
            assert!(comment.ends_with(&format!("Integration PR: {}", url(50))), "{comment}");
            assert!(comment.contains("just test: FAILED"));
        }
        assert_eq!(r.hand_backs.len(), 2);
    }

    #[test]
    fn a_hand_back_notifies_the_person_after_it_moves_the_issue() {
        let w = two();
        *w.progress.borrow_mut() =
            Progress::Red(Red { what: "just test: FAILED".into(), included: vec![included(1)], left_out: vec![], state_left: STATE_LEFT.into() });
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        let mut cfg = cfg();
        cfg.place.handed_back = Some("Handed Back".to_string());
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        run_with_cfg(cfg, &w, Some(&store), false);
        let writes = writes(&w);
        assert_eq!(&writes[2..5], ["state CLM-1: Handed Back", "assign CLM-1: ada@example.com", "mention CLM-1: ada@example.com"], "{writes:?}");
    }

    #[test]
    fn a_failed_notification_leaves_the_hand_back_intact_and_the_pass_going() {
        let w = two();
        *w.progress.borrow_mut() =
            Progress::Red(Red { what: "just test: FAILED".into(), included: vec![included(1), included(2)], left_out: vec![], state_left: STATE_LEFT.into() });
        // Writes: label, comment, state, then the assignment of CLM-1 (index 3) fails.
        w.fail_write.set(Some(3));
        let mut cfg = cfg();
        cfg.place.handed_back = Some("Handed Back".to_string());
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        let r = run_with_cfg(cfg, &w, None, false);
        let writes = writes(&w);
        assert_eq!(&writes[..3], ["label CLM-1: S-needs-review", writes[1].as_str(), "state CLM-1: Handed Back"], "{writes:?}");
        assert!(writes.iter().any(|x| x == "state CLM-2: Handed Back"), "the second work item is still handed back: {writes:?}");
        assert_eq!(r.hand_backs.len(), 2);
        assert!(r.errors.iter().any(|e| e.contains("could not be assigned")), "{:?}", r.errors);
    }

    #[test]
    fn a_hand_back_with_the_status_unset_writes_exactly_what_it_did() {
        let w = two();
        *w.progress.borrow_mut() =
            Progress::Red(Red { what: "just test: FAILED".into(), included: vec![included(1), included(2)], left_out: vec![], state_left: STATE_LEFT.into() });
        run_with(&w, None, false);
        let writes = writes(&w);
        assert_eq!(writes.len(), 4, "{writes:?}");
        assert!(writes.iter().all(|x| !x.starts_with("state ")), "{writes:?}");
    }

    // ---- bisecting a red batch ----

    fn four() -> World {
        World::new().with_pr(1).with_pr(2).with_pr(3).with_pr(4)
    }

    fn red_of(ns: &[u64]) -> Progress {
        Progress::Red(Red {
            what: "just test: FAILED".into(),
            included: ns.iter().map(|n| included(*n)).collect(),
            left_out: vec![],
            state_left: STATE_LEFT.into(),
        })
    }

    fn open_store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("db")).unwrap()
    }

    fn with_max_runs(max: u32) -> Config {
        let mut c = cfg();
        c.merge = Ok(crate::config::MergeConfig { enabled: true, integration_dir: "/i".into(), test_timeout_minutes: 180, bisect_max_runs: max });
        c
    }

    fn dispatched_numbers(w: &World) -> Vec<Vec<u64>> {
        w.calls
            .borrow()
            .iter()
            .map(|d| match d {
                Dispatch::Batch(l) | Dispatch::Resume { approved: l, .. } => l.iter().map(|p| p.number).collect(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_red_batch_is_split_not_handed_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let w = four();
        *w.progress.borrow_mut() = red_of(&[1, 2, 3, 4]);
        let r = run_with(&w, Some(&store), false);
        assert!(writes(&w).is_empty(), "{:?}", writes(&w));
        assert!(r.hand_backs.is_empty());
        assert_eq!(
            store.bisect_state().unwrap(),
            Some(crate::merge::bisect::BisectState { origin_pr: 50, runs_spent: 0, pending: vec![vec![10, 11], vec![12, 13]], culprits: vec![] })
        );
        assert!(store.open_stop().unwrap().is_none(), "the cause is not unknown yet, but nothing is stopped");
        assert!(store.was_bisected(50).unwrap(), "the closed integration PR is marked, so the recovery leaves it alone");
    }

    #[test]
    fn the_next_pass_dispatches_only_the_first_half() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let w = four();
        run_with(&w, Some(&store), false);
        assert_eq!(dispatched_numbers(&w), [vec![10, 11]]);
    }

    #[test]
    fn a_half_waits_for_the_previous_deploy() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let state = crate::merge::bisect::start(&[10, 11, 12, 13], 50);
        store.save_bisect(&state).unwrap();
        let w = four();
        *w.postsubmit.borrow_mut() = Ok(RunSummary { status: "in_progress".into(), conclusion: None, ..success() });
        run_with(&w, Some(&store), false);
        assert!(w.calls.borrow().is_empty());
        assert_eq!(store.bisect_state().unwrap(), Some(state), "the search waits as it was");
    }

    #[test]
    fn a_half_does_not_pass_an_open_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        store
            .record_stop(&crate::store::MergeStop { id: 0, step: "s".into(), reason: "r".into(), integration_pr: None, head: None, at: 1, cleared_at: None })
            .unwrap();
        let w = four();
        run_with(&w, Some(&store), false);
        assert!(w.calls.borrow().is_empty());
    }

    #[test]
    fn a_lone_red_item_is_handed_back_without_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11], 50)).unwrap();
        let w = two();
        *w.progress.borrow_mut() = red_of(&[1]);
        let r = run_with(&w, Some(&store), false);
        let writes = writes(&w);
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(writes[0], "label CLM-1: S-needs-review");
        assert!(writes[1].starts_with("comment CLM-1: **Factory \u{b7} handed back** (merge)") && writes[1].contains("just test: FAILED"), "{writes:?}");
        assert_eq!(r.hand_backs.len(), 1);
        assert!(store.open_stop().unwrap().is_none());
        assert_eq!(store.bisect_state().unwrap(), None, "the search is over");
    }

    #[test]
    fn giving_up_hands_back_the_rest_and_records_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let w = four();
        *w.progress.borrow_mut() = red_of(&[1, 2]);
        let r = run_with_cfg(with_max_runs(1), &w, Some(&store), false);
        let labels: Vec<_> = writes(&w).into_iter().filter(|x| x.starts_with("label ")).collect();
        assert_eq!(labels, ["label CLM-1: S-needs-review", "label CLM-2: S-needs-review", "label CLM-3: S-needs-review", "label CLM-4: S-needs-review"]);
        assert_eq!(r.hand_backs.len(), 4);
        let stop = store.open_stop().unwrap().expect("a stop is recorded");
        assert_eq!(stop.step, "bisect");
        assert_eq!(store.bisect_state().unwrap(), None);
    }

    #[test]
    fn a_failed_hand_back_at_the_end_of_a_search_still_leaves_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let w = four();
        *w.progress.borrow_mut() = red_of(&[1, 2]);
        w.fail_write.set(Some(0));
        let r = run_with_cfg(with_max_runs(1), &w, Some(&store), false);
        assert!(!r.errors.is_empty(), "the failed write is reported");
        assert_eq!(store.open_stop().unwrap().expect("the stop is recorded before the hand-backs").step, "bisect");
        // A rerun does not stack a second stop or a second hand-back comment on what was done.
        w.fail_write.set(None);
        run_with_cfg(with_max_runs(1), &w, Some(&store), false);
        let comments = writes(&w).iter().filter(|x| x.starts_with("comment CLM-1:")).count();
        assert!(comments <= 1, "{:?}", writes(&w));
    }

    #[test]
    fn a_culprit_whose_hand_back_failed_is_handed_back_by_the_recovery_of_the_next_pass() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11], 50)).unwrap();
        let w = two();
        *w.progress.borrow_mut() = red_of(&[1]);
        // The label is written, the comment fails.
        w.fail_write.set(Some(1));
        let r = run_with(&w, Some(&store), false);
        assert!(!r.errors.is_empty());
        assert!(!store.was_bisected(50).unwrap(), "the last red run of a search is not marked");
        assert_eq!(store.bisect_state().unwrap(), None);
        // The next pass finds the closed integration PR with its branch kept.
        w.fail_write.set(None);
        *w.kept.borrow_mut() = Ok(vec!["integration/x".into()]);
        let lines = vec![BatchLine { pr: 10, head: World::head(1), issue: Some("CLM-1".into()), level: "patch".into() }];
        w.closed.borrow_mut().insert("integration/x".into(), vec![ClosedBatch { number: 50, url: url(50), bot: true, lines }]);
        *w.progress.borrow_mut() = Progress::Idle { why: "x".into() };
        run_with(&w, Some(&store), false);
        assert!(writes(&w).iter().any(|x| x.starts_with("comment CLM-1: **Factory \u{b7} handed back**")), "{:?}", writes(&w));
    }

    #[test]
    fn a_green_half_is_merged_and_the_search_moves_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let w = four();
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        run_with(&w, Some(&store), false);
        let state = store.bisect_state().unwrap().unwrap();
        assert_eq!((state.runs_spent, state.pending), (1, vec![vec![12, 13]]));
    }

    #[test]
    fn the_last_green_half_ends_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let mut state = crate::merge::bisect::start(&[10, 11, 12, 13], 50);
        state.pending.remove(0);
        store.save_bisect(&state).unwrap();
        let w = four();
        *w.progress.borrow_mut() = merged(vec![included(3), included(4)], vec![]);
        run_with(&w, Some(&store), false);
        assert_eq!(store.bisect_state().unwrap(), None);
        assert!(store.open_stop().unwrap().is_none());
    }

    #[test]
    fn a_head_that_changed_between_halves_drops_out_of_the_half() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let mut w = four();
        w.prs.get_mut(&11).unwrap().head = Seq::new(vec![World::head(2), World::head(2), H1.to_string()]);
        let r = run_with(&w, Some(&store), false);
        assert_eq!(dispatched_numbers(&w), [vec![10]]);
        assert!(r.prs.iter().any(|l| l.number == 11 && l.what.contains("dropped before the dispatch")), "{:?}", r.prs);
    }

    #[test]
    fn a_half_nobody_in_is_approved_any_more_is_skipped_not_stuck() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        // Only #12 and #13 are still in review.
        let w = World::new().with_pr(3).with_pr(4);
        run_with(&w, Some(&store), false);
        assert_eq!(dispatched_numbers(&w), [vec![12, 13]]);
        assert_eq!(store.bisect_state().unwrap().unwrap().pending, vec![vec![12, 13]], "the empty half was left behind");
    }

    #[test]
    fn bisect_max_runs_zero_hands_a_red_batch_back_whole_with_no_search_and_no_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let w = four();
        *w.progress.borrow_mut() = red_of(&[1, 2, 3, 4]);
        let r = run_with_cfg(with_max_runs(0), &w, Some(&store), false);
        assert_eq!(r.hand_backs.len(), 4, "{r:?}");
        assert_eq!(store.bisect_state().unwrap(), None, "no search was begun");
        assert!(store.open_stop().unwrap().is_none(), "and none is stopped");
        assert!(!store.was_bisected(50).unwrap());
        // A search left open by an earlier setting is dropped, not carried on.
        store.save_bisect(&crate::merge::bisect::start(&[10, 11, 12, 13], 50)).unwrap();
        let w = four();
        *w.progress.borrow_mut() = red_of(&[1, 2]);
        run_with_cfg(with_max_runs(0), &w, Some(&store), false);
        assert_eq!(store.bisect_state().unwrap(), None);
        assert!(store.open_stop().unwrap().is_none());
    }

    #[test]
    fn a_lost_database_rebuilds_nothing_and_hands_back_as_today() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store.db.execute("INSERT INTO merge_bisects (repo, state) VALUES ('', '{broken')", []).unwrap();
        // A pass that dispatches goes on with the whole list, and the row is not left to stick.
        let w = four();
        run_with(&w, Some(&store), false);
        assert_eq!(dispatched_numbers(&w), [vec![10, 11, 12, 13]]);
        assert_eq!(store.bisect_state().unwrap(), None);
        // A red batch with the row corrupt hands every included item back.
        store.db.execute("INSERT INTO merge_bisects (repo, state) VALUES ('', '{broken')", []).unwrap();
        let w = two();
        *w.progress.borrow_mut() = red_of(&[1, 2]);
        let r = run_with(&w, Some(&store), false);
        assert_eq!(r.hand_backs.len(), 2, "{r:?}");
        assert_eq!(store.bisect_state().unwrap(), None);
        // No database at all is the same.
        let w = two();
        *w.progress.borrow_mut() = red_of(&[1, 2]);
        assert_eq!(run_with(&w, None, false).hand_backs.len(), 2);
    }

    #[test]
    fn a_red_batch_whose_integration_pr_is_still_open_is_handed_back_not_split() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let w = two();
        let state_left = "integration PR #50 could not be closed (status Some(1): no) and is still open; branch integration/x is kept on origin".to_string();
        *w.progress.borrow_mut() = Progress::Red(Red { what: "x".into(), included: vec![included(1), included(2)], left_out: vec![], state_left });
        let r = run_with(&w, Some(&store), false);
        assert_eq!(r.hand_backs.len(), 2);
        assert_eq!(store.bisect_state().unwrap(), None);
    }

    #[test]
    fn the_recovery_of_a_lost_red_report_leaves_a_bisected_integration_pr_alone() {
        let closed = |w: &World| {
            *w.kept.borrow_mut() = Ok(vec!["integration/x".into()]);
            let lines = vec![BatchLine { pr: 10, head: World::head(1), issue: Some("CLM-1".into()), level: "patch".into() }];
            w.closed.borrow_mut().insert("integration/x".into(), vec![ClosedBatch { number: 50, url: url(50), bot: true, lines }]);
        };
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let w = World::new().with_pr(1);
        closed(&w);
        run_with(&w, Some(&store), false);
        assert_eq!(writes(&w).len(), 2, "without the mark the item is handed back: {:?}", writes(&w));
        let w = World::new().with_pr(1);
        closed(&w);
        store.note_bisected(50).unwrap();
        run_with(&w, Some(&store), false);
        assert!(writes(&w).is_empty(), "{:?}", writes(&w));
    }

    #[test]
    fn a_search_never_schedules_more_than_bisect_max_runs_batches() {
        for max in 1..=4u32 {
            let dir = tempfile::tempdir().unwrap();
            let store = open_store(&dir);
            let w = four();
            // A batch is red when it holds CLM-2, and merges when it does not.
            *w.on_run.borrow_mut() = Some(Box::new(|w: &World| {
                let nums: Vec<u64> = match w.calls.borrow().last() {
                    Some(Dispatch::Batch(l)) => l.iter().map(|p| p.number - 9).collect(),
                    other => panic!("{other:?}"),
                };
                *w.progress.borrow_mut() = if nums.contains(&2) { red_of(&nums) } else { merged(nums.iter().map(|n| included(*n)).collect(), vec![]) };
            }));
            let mut searching = false;
            for _ in 0..12 {
                // What merged is deployed before the next pass.
                for n in 1..=4 {
                    w.edit_issue(n, |v| {
                        if v.comments.iter().any(|c| c.starts_with("**Factory \u{b7} merged**"))
                            && !v.comments.iter().any(|c| c.starts_with("**Factory \u{b7} deployed**"))
                        {
                            add_comment(v, "**Factory \u{b7} deployed** https://github.com/o/r/actions/runs/1");
                        }
                    });
                }
                run_with_cfg(with_max_runs(max), &w, Some(&store), false);
                match store.bisect_state().unwrap() {
                    Some(_) => searching = true,
                    // The search is over; what is approved after it is an ordinary batch, not its run.
                    None if searching => break,
                    None => {}
                }
            }
            let calls = w.calls.borrow().len() as u32;
            assert!(calls <= max + 1, "max {max}: {calls} batches (the red one that began the search and at most {max} more)");
            assert_eq!(store.bisect_state().unwrap(), None, "max {max}: the search ended");
            assert_eq!(store.open_stop().unwrap().is_some(), max == 2 || max == 1, "max {max}: a stop only where the runs ran out");
        }
    }

    #[test]
    fn red_with_no_closed_integration_pr_has_no_integration_pr_line() {
        let w = World::new().with_pr(1);
        let state_left = "no integration PR was opened and nothing was pushed; the local branch integration/x is kept in /w".to_string();
        *w.progress.borrow_mut() = Progress::Red(Red { what: "just test".into(), included: vec![included(1)], left_out: vec![], state_left });
        run(&w);
        assert!(!writes(&w)[1].contains("Integration PR:"));
    }

    #[test]
    fn stopped_posts_nothing_to_linear_and_records_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        let w = World::new().with_pr(1);
        *w.progress.borrow_mut() =
            Progress::Stopped(Stop { step: "step 7.1, main's last deploy".into(), why: "running".into(), state_left: "branch kept".into() });
        let r = run_with(&w, Some(&store), false);
        assert!(writes(&w).is_empty());
        assert_eq!(store.open_stop().unwrap().unwrap().step, "step 7.1, main's last deploy");
        assert_eq!(r.stopped.as_deref(), Some("Stopped at: step 7.1, main's last deploy"));
        assert!(!render_report(&r, false).1, "a stopped batch is not ok");
    }

    #[test]
    fn waiting_posts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        let w = World::new().with_pr(1);
        *w.progress.borrow_mut() = Progress::Waiting { pr: 50, tip: H1.into() };
        let r = run_with(&w, Some(&store), false);
        assert!(writes(&w).is_empty());
        assert!(store.open_stop().unwrap().is_none());
        assert_eq!(r.waiting.as_deref(), Some("waiting for CI on #50"));
        assert!(render_report(&r, false).1);
    }

    #[test]
    fn an_anything_else_report_posts_and_moves_nothing() {
        for progress in [
            Progress::Rebuild { drop: vec![] },
            Progress::Idle { why: "x".into() },
            Progress::ThrownAway(Stop { step: "s".into(), why: "w".into(), state_left: "l".into() }),
        ] {
            let w = World::new().with_pr(1);
            *w.progress.borrow_mut() = progress;
            let r = run(&w);
            assert!(writes(&w).is_empty(), "{r:?}");
            assert!(r.outcome.is_some() && r.stopped.is_none(), "{r:?}");
        }
    }

    #[test]
    fn a_failed_write_ends_the_pass_with_an_error_and_no_later_write() {
        let w = two();
        w.fail_write.set(Some(0));
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        let r = run(&w);
        assert_eq!(writes(&w).len(), 1, "no write after the failed one");
        assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
        assert!(!render_report(&r, false).1);
    }

    #[test]
    fn a_crash_after_the_merge_before_the_records_is_repaired_by_the_next_pass() {
        let w = two();
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        *w.on_run.borrow_mut() = Some(Box::new(|w| w.merged_batch(&[(10, 1), (11, 2)])));
        w.fail_write.set(Some(1));
        let first = run(&w);
        assert_eq!(first.errors.len(), 1);
        w.fail_write.set(None);
        let second = run(&w);
        assert!(second.errors.is_empty(), "{second:?}");
        let merged_comments: Vec<String> = writes(&w).into_iter().filter(|x| x.contains("Factory \u{b7} merged")).collect();
        assert_eq!(merged_comments.len(), 3, "CLM-1 once, CLM-2 failed then posted: {merged_comments:?}");
        assert_eq!(w.calls.borrow().len(), 1, "the second pass dispatches nothing: the deploy is not clear");
        assert!(second.deploy_clear.unwrap().starts_with("not clear"));
    }

    #[test]
    fn an_interrupt_is_exit_130_and_the_pass_never_cuts_a_run_short() {
        // The signal arrives while the integration run is under way. The pass has no way to stop the run and asks
        // the flag only between its own reads and steps, never once the run has begun: the run asks it itself, before
        // each command that cannot be undone (`integrate`'s tests), and what it reports is recorded all the same. Here
        // the run had already merged when it ended, so the merged records are posted. The exit code 130 is `main`'s
        // (`exit_code`).
        let w = two();
        *w.progress.borrow_mut() = merged(vec![included(1), included(2)], vec![]);
        let signalled = std::rc::Rc::new(Cell::new(false));
        let asked = std::rc::Rc::new(Cell::new(0u32));
        let asked_when_the_run_began = std::rc::Rc::new(Cell::new(None));
        {
            let (signalled, asked, began) = (signalled.clone(), asked.clone(), asked_when_the_run_began.clone());
            *w.on_run.borrow_mut() = Some(Box::new(move |_| {
                began.set(Some(asked.get()));
                signalled.set(true);
            }));
        }
        let (flag, count) = (signalled.clone(), asked.clone());
        let interrupted = move || {
            count.set(count.get() + 1);
            flag.get()
        };
        let cfg = cfg();
        let r = merge_once(&MergeEnv {
            notify: None,
            cfg: &cfg,
            reads: &w,
            writer: &w,
            integrate: &w,
            store: None,
            now: 1_000,
            interrupted: &interrupted,
            dry_run: false,
            preflight: &|| Ok(()),
        });
        assert_eq!(w.calls.borrow().len(), 1, "the run was dispatched and ran to its end");
        assert_eq!(asked_when_the_run_began.get(), Some(asked.get()), "the flag was not asked after the run began");
        assert!(signalled.get() && asked.get() > 0, "the flag was asked between the earlier steps");
        assert_eq!((r.merged, r.errors.len()), (2, 0), "{r:?}");
        assert!(r.outcome.as_deref().is_some_and(|o| o.starts_with("Merged: #50")), "{:?}", r.outcome);
        let merged_comments = writes(&w).into_iter().filter(|x| x.contains("Factory \u{b7} merged")).count();
        assert_eq!(merged_comments, 2, "{:?}", writes(&w));
    }

    #[test]
    fn a_run_that_stopped_itself_on_the_signal_reports_nothing_merged_and_records_nothing() {
        let w = two();
        *w.progress.borrow_mut() = Progress::Idle { why: "stopped by signal, nothing merged: nothing was pushed".to_string() };
        let signalled = std::rc::Rc::new(Cell::new(false));
        let flag = signalled.clone();
        *w.on_run.borrow_mut() = Some(Box::new(move |_| flag.set(true)));
        let flag = signalled.clone();
        let interrupted = move || flag.get();
        let cfg = cfg();
        let r = merge_once(&MergeEnv {
            notify: None,
            cfg: &cfg,
            reads: &w,
            writer: &w,
            integrate: &w,
            store: None,
            now: 1_000,
            interrupted: &interrupted,
            dry_run: false,
            preflight: &|| Ok(()),
        });
        assert_eq!((r.merged, r.errors.len()), (0, 0), "{r:?}");
        assert!(r.outcome.as_deref().is_some_and(|o| o.contains("stopped by signal, nothing merged")), "{:?}", r.outcome);
        assert!(writes(&w).iter().all(|x| !x.contains("Factory \u{b7} merged")), "{:?}", writes(&w));
    }

    fn run_preflighted(w: &World, store: Option<&Store>, dry_run: bool, preflight: &dyn Fn() -> Result<(), String>) -> MergeReport {
        let cfg = cfg();
        let never = || false;
        merge_once(&MergeEnv { notify: None, cfg: &cfg, reads: w, writer: w, integrate: w, store, now: 1_000, interrupted: &never, dry_run, preflight })
    }

    #[test]
    fn a_missing_host_tool_refuses_the_dispatch_and_records_no_stop() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        let w = two();
        let r = run_preflighted(&w, Some(&store), false, &|| Err("`docker` is not on PATH".to_string()));
        assert!(w.calls.borrow().is_empty(), "nothing is dispatched");
        assert_eq!(r.refused.as_deref(), Some("`docker` is not on PATH"));
        assert!(!r.dispatched && r.dispatch.contains("docker"), "{r:?}");
        assert_eq!(store.open_stop().unwrap(), None, "a refusal is no stop");
        assert!(writes(&w).is_empty());
    }

    #[test]
    fn the_preflight_is_asked_only_before_a_dispatch_that_happens() {
        let asked = Cell::new(0u32);
        let ok = || {
            asked.set(asked.get() + 1);
            Ok(())
        };
        // Nothing approved: an idle pass needs no tool.
        let r = run_preflighted(&World::new(), None, false, &ok);
        assert_eq!((asked.get(), r.refused), (0, None));
        // A dry run never dispatches.
        run_preflighted(&two(), None, true, &ok);
        assert_eq!(asked.get(), 0);
        let w = two();
        let r = run_preflighted(&w, None, false, &ok);
        assert_eq!((asked.get(), w.calls.borrow().len(), r.refused), (1, 1, None));
    }

    #[test]
    fn an_open_stop_is_an_error_so_the_pass_exits_1_until_it_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        store
            .record_stop(&crate::store::MergeStop {
                id: 0,
                step: "step 7.1".into(),
                reason: "main's deploy".into(),
                integration_pr: None,
                head: None,
                at: 1,
                cleared_at: None,
            })
            .unwrap();
        let w = World::new();
        let r = run_with(&w, Some(&store), false);
        assert!(r.errors.iter().any(|e| e.contains("blocked by an open stop (step 7.1: main's deploy)")), "{:?}", r.errors);
        assert!(r.errors.iter().any(|e| e.ends_with(r#": see docs/guide/loops/merge.md, "Clearing a stop""#)), "{:?}", r.errors);
        assert!(format!("{r:?}").matches("Clearing a stop").count() >= 2, "the dispatch's reason says it too: {r:?}");
        assert!(!render_report(&r, false).1, "a stuck loop must not look finished");
        // The reads and records still ran: the pass dispatched nothing.
        assert!(w.calls.borrow().is_empty());
        store.clear_stop(2).unwrap();
        let r = run_with(&World::new(), Some(&store), false);
        assert!(r.errors.is_empty() && render_report(&r, false).1, "{:?}", r.errors);
    }

    #[test]
    fn an_accepted_but_unapproved_pr_waits_and_is_reported() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![])]);
        w.edit_issue(1, |v| add_comment(v, &format!("**Factory \u{b7} accepted** `{}`", World::head(1))));
        let r = run(&w);
        assert!(r.prs[0].what.contains("accepted, waits for a person"), "{:?}", r.prs);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty());
    }

    #[test]
    fn only_a_persons_approval_of_the_head_merges_never_an_accepted_record() {
        // The merge pass has no acceptance-based merging: `Gate::Approved` comes from a person's review of the head alone, so an
        // `accepted` record of the product owner (with no `deferred` anywhere) still waits for a person. When merging on acceptance is
        // ever added, a `deferred` record anywhere on the issue must stop it (fail closed); nothing here enforces that yet.
        let head = World::head(1);
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![])]);
        w.edit_issue(1, |v| add_comment(v, &format!("**Factory \u{b7} accepted** `{head}`")));
        let r = run(&w);
        assert!(r.prs[0].what.contains("accepted, waits for a person"), "{:?}", r.prs);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty(), "{:?} {:?}", w.calls.borrow(), writes(&w));
        // The control: the same PR with a person's approval of the head is dispatched.
        let w = World::new().with_pr(1);
        run(&w);
        assert!(matches!(w.calls.borrow().as_slice(), [Dispatch::Batch(_)]), "{:?}", w.calls.borrow());
    }

    #[test]
    fn a_rebased_code_pr_with_approval_at_the_old_head_does_not_merge() {
        // The implement loop's rebase moves the head; a person's approval names the old one and does not count for the new one, so
        // the PR waits (the merge pass never rebases and never merges a head nobody approved). The new head reaches review only
        // through the implement loop's `ready`, which gates it again first.
        let (old, new) = (World::head(1), World::head(2));
        let mut w = World::new().with_pr(1);
        w.edit_issue(1, |v| add_comment(v, &format!("**Factory \u{b7} green** `{old}`\n\nPASS")));
        w.prs.insert(10, pr(&new));
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![approval_of(&old)])]);
        let r = run(&w);
        assert!(r.prs[0].what.starts_with("waits"), "{:?}", r.prs);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty(), "{:?} {:?}", w.calls.borrow(), writes(&w));
    }

    #[test]
    fn a_ghost_user_review_is_a_wait_for_that_pr_and_blocks_the_dispatch() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Err(ReviewsError::Unparseable("review 0: no `user`".into()))]);
        *w.open.borrow_mut() = OpenIntegration::One(50);
        let r = run(&w);
        assert!(r.prs[0].what.starts_with("waits") && r.prs[0].what.contains("review 0"), "{:?}", r.prs);
        assert!(writes(&w).is_empty(), "the PR is moved nowhere");
        assert!(w.calls.borrow().is_empty(), "a ghost's request for changes must not be ignorable: #50 is not closed: {:?}", w.calls.borrow());
        assert!(r.dispatch.contains("incomplete"), "{}", r.dispatch);
        assert!(
            r.errors.iter().any(|e| e.contains("CLM-1") && e.contains("#10") && e.contains("review 0")),
            "the report says which PR and why: {:?}",
            r.errors
        );
    }

    #[test]
    fn dry_run_runs_no_command_with_effect_and_writes_nothing() {
        let mut w = two().with_pr(3);
        w.prs.get_mut(&12).unwrap().lines[0].bucket = "fail".into();
        w.merged_batch(&[(10, 1)]);
        w.edit_issue(1, |v| v.state = "In Progress".into());
        w.prs.remove(&10);
        let r = run_with(&w, None, true);
        assert!(writes(&w).is_empty() && w.calls.borrow().is_empty(), "{r:?}");
        assert!(r.records.iter().any(|x| x.contains("would")), "{:?}", r.records);
        assert!(r.sent_back.iter().any(|x| x.contains("would")), "{:?}", r.sent_back);
        assert!(r.dispatch.contains("dry run"), "{}", r.dispatch);
        assert!(render_report(&r, true).0.contains("dry run"));
    }

    #[test]
    fn back_to_implement_sets_state_working_without_a_label() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().lines = vec![
            CheckLine { bucket: "fail".into(), name: "build".into(), link: "https://x/1".into() },
            CheckLine { bucket: "pass".into(), name: "lint".into(), link: "https://x/2".into() },
        ];
        let r = run(&w);
        assert_eq!(writes(&w), ["state CLM-1: In Progress"]);
        assert!(r.sent_back[0].contains("build") && !r.sent_back[0].contains("lint"), "{:?}", r.sent_back);
        assert!(w.calls.borrow().is_empty());
    }

    #[test]
    fn with_the_implement_loop_off_a_pr_that_needs_preparing_is_handed_to_a_person_once() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().lines = vec![CheckLine { bucket: "fail".into(), name: "build".into(), link: "https://x/1".into() }];
        for implement in [Ok(implement_config(false)), Err(Vec::new())] {
            w.writes.borrow_mut().clear();
            w.edit_issue(1, |v| v.labels.clear());
            let mut cfg = cfg();
            cfg.implement = implement;
            let never = || false;
            let pass = || {
                merge_once(&MergeEnv {
                    notify: None,
                    cfg: &cfg,
                    reads: &w,
                    writer: &w,
                    integrate: &w,
                    store: None,
                    now: 1_000,
                    interrupted: &never,
                    dry_run: false,
                    preflight: &|| Ok(()),
                })
            };
            let r = pass();
            let written = writes(&w);
            assert_eq!(written[0], "label CLM-1: S-needs-review", "{written:?}");
            assert!(written[1].contains("build") && written[1].contains("the implement loop is off"), "{written:?}");
            assert_eq!(written.len(), 2, "the state is not moved: {written:?}");
            assert!(r.sent_back.is_empty(), "{:?}", r.sent_back);
            pass();
            assert_eq!(writes(&w).len(), 2, "a labelled issue is left alone");
        }
    }

    #[test]
    fn hand_back_adds_the_label_before_the_comment() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().level = (LevelOutcome::NoneForProductCode, "the release level is none, but product code changed".into());
        run(&w);
        let writes = writes(&w);
        assert_eq!(writes[0], "label CLM-1: S-needs-review");
        assert!(writes[1].starts_with("comment CLM-1: **Factory \u{b7} handed back** (merge)"), "{writes:?}");
        assert!(writes[1].contains("the release level is none, but product code changed"), "the decider line is quoted: {}", writes[1]);
        assert_eq!(writes.len(), 2);
    }

    #[test]
    fn an_issue_waiting_for_a_person_or_with_a_merged_record_is_left_alone() {
        let w = two();
        w.edit_issue(1, |v| v.labels.push("S-needs-review".into()));
        w.edit_issue(2, |v| add_comment(v, &merged_text(2)));
        let r = run(&w);
        assert!(w.calls.borrow().is_empty() && writes(&w).is_empty());
        assert_eq!(r.prs.len(), 2, "both are named: {:?}", r.prs);
    }

    #[test]
    fn the_report_names_every_factory_pr_and_what_the_pass_did() {
        let mut w = two().with_pr(3);
        w.prs.get_mut(&12).unwrap().lines[0].bucket = "fail".into();
        *w.progress.borrow_mut() = Progress::Waiting { pr: 50, tip: H1.into() };
        let r = run(&w);
        let (text, ok) = render_report(&r, false);
        assert!(ok);
        for n in [10, 11, 12] {
            assert!(text.contains(&format!("#{n}")) && text.contains(&format!("CLM-{}", n - 9)) && text.contains(&World::head(n - 9)), "{text}");
        }
        assert!(text.contains("approved (person sam)") && text.contains("sent back to the implement loop"), "{text}");
        assert!(text.contains("deploy: clear") && text.contains("waiting for CI on #50"), "{text}");
    }

    // ---- the real sources and the real run ----

    struct Prs(Option<crate::shared::source::BranchPrs>);

    /// The tracker holds one fix, `CLM-7`, in progress.
    struct OneFix;

    impl IssueReader for OneFix {
        fn creator(&self, id: &str) -> Result<kiln_core::history::Actor, SourceError> {
            Err(SourceError::NotFound(id.into()))
        }
        fn work_item(&self, id: &str) -> Result<kiln_core::tracker::WorkItemText, SourceError> {
            match id {
                "CLM-7" => Ok(kiln_core::tracker::WorkItemText {
                    identifier: id.into(),
                    title: "fix".into(),
                    state: "In Progress".into(),
                    description: String::new(),
                    labels: vec![],
                    comments: vec![],
                }),
                "CLM-8" => Err(SourceError::Transport("linear is down".into())),
                _ => Err(SourceError::NotFound(id.into())),
            }
        }
    }

    impl PrSource for Prs {
        fn prs_for_branch(&self, _: &str) -> Result<crate::shared::source::BranchPrs, SourceError> {
            self.0.clone().ok_or(SourceError::Transport("down".into()))
        }
    }

    fn live<'a>(batch: &'a BatchPy<'a>, issues: &'a crate::shared::testutil::FakeIssues, prs: &'a Prs, cfg: &'a Config) -> LiveSources<'a, impl GhRunner> {
        let reads =
            MergeReads::new("o/r".into(), "main".into(), |_: &[String]| -> Result<String, SourceError> { panic!("no gh call") }, PathBuf::from("/nonexistent"))
                .unwrap();
        LiveSources { reads, batch, issues, reader: &OneFix, prs, cfg, main_dir: PathBuf::from("/m"), scratch: PathBuf::from("/s"), now: 1_000_000 }
    }

    fn raw(n: u32, project: Option<&str>) -> kiln_core::facts::RawIssue {
        let mut r = crate::shared::testutil::issue(n, "In Review", project);
        r.comments = vec![Comment { id: "c".into(), author: "bot".into(), created_at: 1, body: format!("**Factory \u{b7} PR** {}", url(5)) }];
        r
    }

    #[test]
    fn live_issues_are_those_of_configured_projects_with_paused_marked_and_read_again_each_time() {
        let mut cfg = cfg();
        cfg.projects = vec![project("p", false), project("q", true)];
        let mut issues = crate::shared::testutil::FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![raw(1, Some("p")), raw(2, Some("q")), raw(3, Some("nobody")), raw(4, None)]));
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let prs = Prs(None);
        let live = live(&batch, &issues, &prs, &cfg);
        let read = live.issues().unwrap();
        assert_eq!(read.iter().map(|i| (i.view.identifier.as_str(), i.paused)).collect::<Vec<_>>(), [("CLM-1", false), ("CLM-2", true)]);
        assert_eq!(read[0].view.records.len(), 1);
        assert_eq!(read[0].branch, "factory/clm-1");
        assert_eq!(live.issue("CLM-1").unwrap().identifier, "CLM-1");
        assert!(live.issue("CLM-3").is_err(), "an issue in no configured project is not found");
        let calls = issues.calls.borrow();
        assert_eq!(calls.len(), 3, "each call reads Linear again: {calls:?}");
        assert!(calls[0].contains("In Review,In Progress") && calls[0].contains("done Done since 395200"), "{}", calls[0]);
        assert!(shell.calls.borrow().is_empty());
    }

    /// The live issues of CLM-1 (planned for `o/site`), CLM-2 (no `Repo:` line), CLM-3 (planned for `x/y`) and CLM-4
    /// (planned for `o/r`), as read by the loop of `repo` in the product `o/r` + `o/site`.
    fn routed(repo: &str, products: &[&str]) -> Vec<String> {
        let mut cfg = cfg();
        cfg.products = vec![crate::shared::testutil::product_of(products)];
        cfg.repo = repo.to_string();
        let plan = |text: &str| Comment { id: "pl".into(), author: "bot".into(), created_at: 2, body: crate::shared::testutil::plan_body(text) };
        let mut issues = crate::shared::testutil::FakeIssues::default();
        let with_plan = |n: u32, plan_text: Option<&str>| {
            let mut r = raw(n, Some("p"));
            r.comments.extend(plan_text.map(plan));
            r
        };
        let all = vec![
            with_plan(1, Some("Repo: o/site\n## Change\n")),
            with_plan(2, Some("## Change\n")),
            with_plan(3, Some("Repo: x/y\n## Change\n")),
            with_plan(4, Some("Repo: O/R\n## Change\n")),
        ];
        issues.by_team.insert("Cityloom".into(), Ok(all));
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let prs = Prs(None);
        let live = live(&batch, &issues, &prs, &cfg);
        live.issues().unwrap().into_iter().map(|i| i.view.identifier).collect()
    }

    #[test]
    fn merge_and_deploy_follow_the_plan_repo_merge() {
        assert_eq!(routed("o/r", &["o/r", "o/site"]), ["CLM-2", "CLM-4"], "the primary: its own plans and the old ones, never a foreign repo's");
        assert_eq!(routed("o/site", &["o/r", "o/site"]), ["CLM-1"]);
    }

    #[test]
    fn a_single_repo_product_never_filters_merge() {
        assert_eq!(routed("o/r", &["o/r"]), ["CLM-1", "CLM-2", "CLM-3", "CLM-4"]);
    }

    #[test]
    fn the_issue_read_again_is_routed_the_same_way() {
        let mut cfg = cfg();
        cfg.products = vec![crate::shared::testutil::product_of(&["o/r", "o/site"])];
        cfg.repo = "o/site".to_string();
        let mut r = raw(1, Some("p"));
        r.comments.push(Comment { id: "pl".into(), author: "bot".into(), created_at: 2, body: crate::shared::testutil::plan_body("## Change\n") });
        let mut issues = crate::shared::testutil::FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![r]));
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let prs = Prs(None);
        let live = live(&batch, &issues, &prs, &cfg);
        assert!(live.issue("CLM-1").is_err(), "an old plan is the primary's, so the secondary does not find it");
    }

    #[test]
    fn a_live_fix_state_is_the_trackers() {
        let cfg = cfg();
        let issues = crate::shared::testutil::FakeIssues::default();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let prs = Prs(None);
        let live = live(&batch, &issues, &prs, &cfg);
        assert_eq!(live.fix_state("CLM-7"), FixState::Open);
        assert!(matches!(live.fix_state("CLM-8"), FixState::Unreadable(_)));
        assert!(matches!(live.fix_state("CLM-9"), FixState::Missing(_)));
    }

    #[test]
    fn a_live_pr_is_merged_open_or_closed_and_an_odd_answer_is_an_error() {
        let cfg = cfg();
        let issues = crate::shared::testutil::FakeIssues::default();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let prs = Prs(None);
        let of = |state: &str, commit: &str| {
            let json = format!(r#"{{"state":"{state}","mergeCommit":{commit}}}"#);
            let gh = move |_: &[String]| -> Result<String, SourceError> { Ok(json.clone()) };
            let reads = MergeReads::new("o/r".into(), "main".into(), gh, PathBuf::from("/nonexistent")).unwrap();
            let main_dir = PathBuf::from("/m");
            LiveSources { reads, batch: &batch, issues: &issues, reader: &OneFix, prs: &prs, cfg: &cfg, main_dir, scratch: PathBuf::from("/s"), now: 1 }
                .pr_end(50)
        };
        let commit = format!(r#"{{"oid":"{MERGE}"}}"#);
        assert_eq!(of("MERGED", &commit), Ok(PrEnd::Merged(MERGE.to_string())));
        assert_eq!((of("OPEN", "null"), of("CLOSED", "null")), (Ok(PrEnd::Open), Ok(PrEnd::Closed)));
        assert!(of("MERGED", "null").unwrap_err().contains("#50 reads MERGED"), "it merged, and where is not known");
        assert!(of("OPEN", &commit).is_err());
    }

    #[test]
    fn a_live_open_pr_is_the_open_one_and_a_failed_read_is_an_error() {
        let cfg = cfg();
        let issues = crate::shared::testutil::FakeIssues::default();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let facts = |open| crate::shared::source::BranchPrs { pr: Some(kiln_core::facts::PrFacts { number: 7, open, head: H1.into() }), merged: false };
        let open = Prs(Some(facts(true)));
        assert_eq!(live(&batch, &issues, &open, &cfg).open_pr("b").unwrap(), Some(OpenPr { number: 7, head: H1.into() }));
        let closed = Prs(Some(facts(false)));
        assert_eq!(live(&batch, &issues, &closed, &cfg).open_pr("b").unwrap(), None);
        assert!(live(&batch, &issues, &Prs(None), &cfg).open_pr("b").is_err());
    }

    fn real<'a>(
        shell: &'a crate::shared::shell::Recorder,
        gh: &'a MergeReads<impl GhRunner>,
        batch: &'a BatchPy<'a>,
        db: PathBuf,
        sleep: &'a dyn Fn(Duration),
    ) -> RealIntegrate<'a> {
        RealIntegrate {
            shell,
            gh,
            batch,
            main_dir: PathBuf::from("/m"),
            worktree: PathBuf::from("/w"),
            scratch: PathBuf::from("/s"),
            repo: "o/r",
            clock: &|| 1,
            interrupted: &|| false,
            sleep,
            test_timeout: Duration::from_secs(1),
            pr_analysis: true,
            db_path: db,
        }
    }

    #[test]
    fn the_real_run_of_no_dispatch_runs_nothing_and_opens_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let gh =
            MergeReads::new("o/r".into(), "main".into(), |_: &[String]| -> Result<String, SourceError> { panic!("no gh call") }, PathBuf::from("/nonexistent"))
                .unwrap();
        let sleep = |_: Duration| {};
        let run = real(&shell, &gh, &batch, dir.path().join("db"), &sleep);
        assert!(matches!(run.run(Dispatch::No("because".into()), &[], &FailedDeploys::default()), Progress::Idle { why } if why == "because"));
        assert!(shell.calls.borrow().is_empty() && !dir.path().join("db").exists());
    }

    #[test]
    fn the_real_run_stops_when_the_database_cannot_be_opened_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let gh =
            MergeReads::new("o/r".into(), "main".into(), |_: &[String]| -> Result<String, SourceError> { panic!("no gh call") }, PathBuf::from("/nonexistent"))
                .unwrap();
        let sleep = |_: Duration| {};
        let run = real(&shell, &gh, &batch, blocker.join("db"), &sleep);
        let list = vec![ApprovedPr { number: 10, head: H1.into(), issue: Some("CLM-1".into()), login: "sam".into() }];
        assert!(matches!(run.run(Dispatch::Batch(list.clone()), &list, &FailedDeploys::default()), Progress::Stopped(s) if s.step == "Start"));
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn the_real_run_gives_the_run_the_list_it_was_dispatched_with() {
        // A batch whose first command fails to find the main checkout stops at step 1: the equality of
        // `Env::approved` and the dispatch's list holds, so it does not stop at "Dispatch".
        let dir = tempfile::tempdir().unwrap();
        let shell =
            crate::shared::shell::Recorder::new(vec![crate::shared::shell::CmdOut { stdout: String::new(), stderr: "boom".into(), status: Some(1) }; 8]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let gh =
            MergeReads::new("o/r".into(), "main".into(), |_: &[String]| -> Result<String, SourceError> { panic!("no gh call") }, PathBuf::from("/nonexistent"))
                .unwrap();
        let sleep = |_: Duration| {};
        let run = real(&shell, &gh, &batch, dir.path().join("db"), &sleep);
        let list = vec![ApprovedPr { number: 10, head: H1.into(), issue: Some("CLM-1".into()), login: "sam".into() }];
        let Progress::Stopped(stop) = run.run(Dispatch::Batch(list.clone()), &list, &FailedDeploys::default()) else { panic!() };
        assert_ne!(stop.step, "Dispatch", "{stop:?}");
        assert!(dir.path().join("db").exists());
    }

    #[test]
    fn the_real_run_stops_when_the_dispatch_is_not_the_list_the_pass_read() {
        // The pass's own list is the one the run's `Env::approved` holds; the dispatch comes from the plan. Where
        // they differ (a PR, or a head) the run stops at "Dispatch" before it runs a command.
        let dir = tempfile::tempdir().unwrap();
        let shell = crate::shared::shell::Recorder::new(vec![]);
        let batch = BatchPy { shell: &shell, scripts_dir: PathBuf::from("/f/scripts"), checkout: PathBuf::from("/m") };
        let gh =
            MergeReads::new("o/r".into(), "main".into(), |_: &[String]| -> Result<String, SourceError> { panic!("no gh call") }, PathBuf::from("/nonexistent"))
                .unwrap();
        let sleep = |_: Duration| {};
        let run = real(&shell, &gh, &batch, dir.path().join("db"), &sleep);
        let pr = |n: u64, head: &str| ApprovedPr { number: n, head: head.into(), issue: Some("CLM-1".into()), login: "sam".into() };
        let read = vec![pr(10, H1)];
        for planned in [vec![pr(10, H2)], vec![pr(10, H1), pr(11, H2)], Vec::new()] {
            let Progress::Stopped(stop) = run.run(Dispatch::Batch(planned), &read, &FailedDeploys::default()) else { panic!() };
            assert_eq!(stop.step, "Dispatch");
            let Progress::Stopped(stop) = run.run(Dispatch::Resume { number: 50, approved: vec![pr(10, H2)] }, &read, &FailedDeploys::default()) else {
                panic!()
            };
            assert_eq!(stop.step, "Dispatch");
        }
        assert!(shell.calls.borrow().is_empty(), "{:?}", shell.calls.borrow());
    }

    // ---- an integration PR another process opened is left alone ----

    /// A store that records `prs` as integration PRs this Kiln opened.
    fn store_that_opened(dir: &tempfile::TempDir, prs: &[u64]) -> Store {
        let store = Store::open(&dir.path().join("db")).unwrap();
        for &pr in prs {
            store.begin_lineage(pr, 1).unwrap();
        }
        store
    }

    #[test]
    fn an_integration_pr_kiln_did_not_open_is_neither_closed_nor_resumed() {
        for w in [World::new(), World::new().with_pr(1)] {
            let dir = tempfile::tempdir().unwrap();
            // It opened another one before: that says nothing about #50.
            let store = store_that_opened(&dir, &[49]);
            *w.open.borrow_mut() = OpenIntegration::One(50);
            let r = run_with(&w, Some(&store), false);
            assert!(w.calls.borrow().is_empty() && !r.dispatched, "{:?}", w.calls.borrow());
            assert!(r.dispatch.contains("#50") && r.dispatch.contains("not opened by this Kiln"), "{}", r.dispatch);
            assert!(r.errors.iter().any(|e| e.contains("#50")), "a person is told: {:?}", r.errors);
            assert_eq!(store.lineage_for(50).unwrap(), None, "it is not adopted for a later pass");
        }
    }

    #[test]
    fn an_integration_pr_kiln_opened_is_closed_when_nothing_is_approved() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        let w = World::new();
        *w.open.borrow_mut() = OpenIntegration::One(50);
        run_with(&w, Some(&store), false);
        assert_eq!(*w.calls.borrow(), [Dispatch::NothingApproved(50)]);
    }

    #[test]
    fn an_integration_pr_is_left_alone_when_the_record_of_it_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_that_opened(&dir, &[50]);
        rusqlite::Connection::open(dir.path().join("db")).unwrap().execute_batch("DROP TABLE merge_batches").unwrap();
        let w = World::new();
        *w.open.borrow_mut() = OpenIntegration::One(50);
        let r = run_with(&w, Some(&store), false);
        assert!(w.calls.borrow().is_empty(), "{:?}", w.calls.borrow());
        assert!(r.errors.iter().any(|e| e.contains("#50") && e.contains("could not be read")), "{:?}", r.errors);
    }

    #[test]
    fn a_dry_run_says_it_did_not_check_who_opened_the_integration_pr() {
        let w = World::new();
        *w.open.borrow_mut() = OpenIntegration::One(50);
        let r = run_with(&w, None, true);
        assert!(w.calls.borrow().is_empty(), "{:?}", w.calls.borrow());
        assert!(r.notes.iter().any(|n| n.contains("not checked") && n.contains("#50")), "{:?}", r.notes);
    }

    // ---- fix round 1: a failed read never lets a dispatch happen ----

    /// One approved PR and an open integration PR #50: a pass that wrongly emptied the list would
    /// close #50 and delete its branch.
    fn with_open_batch() -> World {
        let w = World::new().with_pr(1);
        *w.open.borrow_mut() = OpenIntegration::One(50);
        w
    }

    fn assert_nothing_dispatched(w: &World, r: &MergeReport, read: &str, named: &str) {
        assert!(w.calls.borrow().is_empty(), "{read}: nothing is dispatched, #50 is not closed: {:?}", w.calls.borrow());
        assert!(writes(w).is_empty(), "{read}: {:?}", writes(w));
        assert!(r.errors.iter().any(|e| e.contains(named)), "{read}: the report names the read (`{named}`): {:?}", r.errors);
        assert!(r.dispatch.contains("incomplete"), "{read}: {}", r.dispatch);
        assert!(!render_report(r, false).1);
    }

    #[test]
    fn a_read_that_fails_while_the_gates_read_a_pr_dispatches_nothing_and_says_which() {
        let cases: Vec<(&str, &str, Setup)> = vec![
            ("pr_view", "#10 could not be read", Box::new(|w| w.fail("pr_view", 0))),
            ("pr_author", "the author of #10 could not be read", Box::new(|w| w.fail("pr_author", 0))),
            ("reviews", "the reviews of #10 could not be read", Box::new(|w| w.fail("reviews", 0))),
            ("check_lines", "the checks could not be read", Box::new(|w| w.fail("check_lines", 0))),
            ("the second head read", "the head could not be read again", Box::new(|w| w.fail("pr_view", 1))),
            ("head_in_main", "whether the head is in the base could not be read", Box::new(|w| w.prs.get_mut(&10).unwrap().in_main = Seq::new(vec![None]))),
            (
                "the trial merge",
                "the trial merge could not be read",
                Box::new(|w| w.prs.get_mut(&10).unwrap().conflicts = ConflictOutcome::Unreadable("exit 2 REFUSED not fetched".into())),
            ),
            (
                "the release level",
                "the release level could not be read",
                Box::new(|w| w.prs.get_mut(&10).unwrap().level = (LevelOutcome::Unreadable("exit 2: Traceback".into()), String::new())),
            ),
        ];
        for (read, named, set) in cases {
            let mut w = with_open_batch();
            set(&mut w);
            let r = run(&w);
            assert_nothing_dispatched(&w, &r, read, named);
        }
    }

    #[test]
    fn a_real_refusal_of_the_level_is_left_alone_and_is_no_failed_read() {
        let mut w = with_open_batch();
        w.prs.get_mut(&10).unwrap().level = (LevelOutcome::Refused("REFUSED dirty checkout".into()), String::new());
        let r = run(&w);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(r.prs[0].what.starts_with("left"), "{:?}", r.prs);
    }

    #[test]
    fn a_read_that_fails_when_the_approvals_are_read_again_dispatches_nothing_and_closes_nothing() {
        // The gates call pr_view twice, reviews and pr_author once; the re-read is the call after.
        let cases: [(&str, usize, &str); 4] = [
            ("pr_view", 2, "#10 could not be read again"),
            ("reviews", 1, "the reviews of #10 could not be read again"),
            ("pr_author", 1, "the author of #10 could not be read again"),
            ("issue", 0, "CLM-1 could not be read again"),
        ];
        for (read, call, named) in cases {
            let w = with_open_batch();
            w.fail(read, call);
            let r = run(&w);
            assert_nothing_dispatched(&w, &r, read, named);
            assert!(r.prs[0].what.starts_with("left"), "{read}: it is not reported as changed: {:?}", r.prs);
        }
    }

    #[test]
    fn a_real_dismissal_still_drops_the_pr_and_throws_the_open_batch_away() {
        let mut w = with_open_batch();
        let dismissed = Review { state: ReviewState::Dismissed, ..approval_of(&World::head(1)) };
        w.prs.get_mut(&10).unwrap().reviews = Seq::new(vec![Ok(vec![approval_of(&World::head(1))]), Ok(vec![dismissed])]);
        let r = run(&w);
        assert_eq!(*w.calls.borrow(), [Dispatch::NothingApproved(50)]);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
    }

    #[test]
    fn an_unreadable_integration_pr_address_on_red_hands_nothing_back_and_says_so() {
        let w = two();
        w.fail("pr_url", 0);
        *w.progress.borrow_mut() =
            Progress::Red(Red { what: "just test".into(), included: vec![included(1), included(2)], left_out: vec![], state_left: STATE_LEFT.into() });
        let r = run(&w);
        assert!(writes(&w).is_empty(), "{:?}", writes(&w));
        assert!(r.errors.iter().any(|e| e.contains("#50") && e.contains("no readable address")), "{:?}", r.errors);
    }

    #[test]
    fn closing_failed_quotes_what_the_ancestor_check_printed() {
        let w = two();
        let left = LeftOut { pr: 10, reason: LeftReason::ClosingFailed, output: "OPEN".into() };
        *w.progress.borrow_mut() = merged(vec![included(2)], vec![left.clone()]);
        run(&w);
        assert!(writes(&w)[2].contains("git merge-base --is-ancestor: ancestor 1"), "{:?}", writes(&w));
        let mut w = two();
        w.prs.get_mut(&10).unwrap().in_main = Seq::new(vec![Some(false), None]);
        *w.progress.borrow_mut() = merged(vec![included(2)], vec![left]);
        let r = run(&w);
        assert!(r.notes.iter().any(|n| n.contains("not fetched: origin is down")), "{:?}", r.notes);
    }

    #[test]
    fn a_head_that_cannot_be_checked_is_left_with_the_check_output() {
        let mut w = World::new().with_pr(1);
        w.prs.get_mut(&10).unwrap().in_main = Seq::new(vec![None]);
        let r = run(&w);
        assert!(r.prs[0].what.contains("not fetched: origin is down"), "{:?}", r.prs);
    }

    #[test]
    fn the_dry_run_banner_says_what_ran_and_whether_the_store_was_read() {
        let w = World::new().with_pr(1);
        let r = run_with(&w, None, true);
        let text = render_report(&r, true).0;
        assert!(
            text.contains("only reads ran, git fetch among them") && text.contains("the store was not consulted, so an open stop was not checked"),
            "{text}"
        );
        assert!(!text.contains("nothing with an effect was run") && !text.contains("store was read"), "{text}");
        assert!(r.notes.iter().any(|n| n.contains("open stop was not checked")), "{:?}", r.notes);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        let r = run_with(&w, Some(&store), true);
        let text = render_report(&r, true).0;
        assert!(text.contains("the store was read for an open stop") && !text.contains("not consulted"), "{text}");
        assert!(!r.notes.iter().any(|n| n.contains("open stop was not checked")), "{:?}", r.notes);
    }
}
