//! The intake pass, triage side: asks the triage station about a picked issue and writes the verdict to Linear
//! the way the `factory-triage` skill does. Everything it touches is passed in, so the tests use fakes.
//!
//! Writes, in this order: a feasible verdict adds the label, posts the record, then moves the issue to the working
//! state (so a pass cut short leaves the issue findable by its label, and a retry completes what is missing); a
//! hand-back adds the label, posts the question and moves the issue to Handed Back when that status is configured. A station that FAILED writes nothing at all.

use kiln_core::station::Reply;
use kiln_core::task::Stop;
use std::path::Path;

use crate::implement::pass::WASTED_RUNS;
use crate::intake::intake_text::{self, handed_back, parse_feasible, triage_feasible};
use crate::intake::plan_check::{Reply as PlanReply, check_plan, parse_reply};
use crate::intake::plan_repo::{plan_repo, plan_repo_for};
use crate::intake::queue_rules::QueueConfig;
use crate::intake::triage::{Flow, TRIAGE_SCHEMA, TriageResult, Verdict, validate};
use crate::sandbox::runner::budget_hand_back;
use kiln_core::claude::redact;
use kiln_core::facts::{IssueFacts, IssueKey};
use kiln_core::place::{Place, place};
use kiln_core::provider::{Outcome, Station};
use kiln_core::record::{Record, RecordKind, parse_record};
use kiln_core::tracker::{Candidate, WorkItemHistory};
use kiln_core::trust::Trust;
use serde_json::Value;

use crate::config::{Config, RunnerConfig};
use crate::intake::queue::{OpenPrs, QueueSource, Taken, TakenElsewhere, WorkingIssue, pick};
use crate::intake::station_host::{issue_block_all, read_texts, run_result};
use crate::linear::projects::Scope;
use crate::linear::write::IssueWriter;
use crate::sandbox::Sandbox;
use crate::sandbox::runner::{StationJob, run_station};
use crate::shared::handback::{enter_handed_back, labels_to_clear};
use crate::shared::source::{IssueReader, IssueText, PrSource, SourceError};
use crate::store::Store;
use kiln_core::faults::{FaultsCheck, FaultsOutcome};

pub(crate) const STOP_LOGIN: &str = "Claude login failed";
pub(crate) const STOP_LIMIT: &str = "Claude limit reached";
/// The faults checks of an issue's plan that could not run, one after the other; at `WASTED_RUNS` the issue is handed back, as each
/// costs a run of the planner and every pass would start another.
const FAULTS_UNAVAILABLE: &str = "plan-faults";

/// The triage's three texts, kept for the planner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageTexts {
    pub how_to_build: String,
    pub how_to_test: String,
    pub how_to_exercise: String,
}

pub trait Stations {
    /// `Done(None)` is a model answer that is not a valid verdict.
    fn triage(&self, issue: &IssueText) -> Reply<Option<TriageResult>>;
    /// The plan as the model wrote it. `returned_with` is the failed-checks report of the first attempt, when this is the second.
    fn plan(&self, issue: &IssueText, triage_texts: &TriageTexts, flow: Flow, returned_with: Option<&str>) -> Reply<String>;
}

pub struct IntakeEnv<'a> {
    pub cfg: &'a Config,
    /// Tells the person a hand-back waits for; `None` when the loop notifies no one.
    pub notify: Option<&'a crate::notify::NotifyEnv<'a>>,
    pub trust: &'a Trust,
    pub issues: &'a dyn IssueReader,
    pub writer: &'a dyn IssueWriter,
    pub stations: &'a dyn Stations,
    pub faults: &'a dyn FaultsCheck,
    /// Where the times the faults check could not run are counted; `None` in a dry run, which plans nothing.
    pub rounds: Option<&'a Store>,
    /// Whether the person asked the pass to stop (Ctrl-C, SIGTERM); asked between issues, never inside one.
    pub interrupted: &'a dyn Fn() -> bool,
    pub secrets: &'a [String],
    /// No station call and no write.
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriageEnd {
    Feasible {
        flow: Flow,
        texts: TriageTexts,
    },
    HandedBack(String),
    Failed(String),
    /// The pass must stop; nothing was written for the issue.
    Stop(Stop),
    /// A dry run: nothing was read, asked or written.
    DryRun,
}

/// The hand-back text when the model gave no valid verdict twice.
const NO_VERDICT: &str = "triage gave no verdict";

/// The newest record of the issue (by `created_at`) that counts and that `pick` accepts, with its comment body.
fn newest_counting<'a>(env: &IntakeEnv, issue: &'a IssueText, pick: impl Fn(&RecordKind) -> bool) -> Option<(Record, &'a str)> {
    issue
        .comments
        .iter()
        .filter_map(|c| parse_record(c).map(|r| (r, c.body.as_str())))
        .filter(|(r, _)| pick(&r.kind) && env.trust.counts(r))
        .max_by_key(|(r, _)| r.created_at)
}

/// Asks the triage station about the issue and records the verdict on it. A dry run reads nothing, calls no station
/// and writes nothing. An issue that already has a counting feasible record is not triaged again: that record is
/// reused (its missing label and move are completed).
pub fn triage_issue(env: &IntakeEnv, taken: &Taken) -> TriageEnd {
    if env.dry_run {
        return TriageEnd::DryRun;
    }
    let id = &taken.identifier;
    let issue = match env.issues.work_item(id) {
        Ok(issue) => issue,
        Err(e) => return TriageEnd::Failed(format!("{id} could not be read from Linear: {e}")),
    };
    if let Some(end) = reuse_record(env, taken, &issue) {
        return end;
    }
    // A bad answer is asked again once; a station that failed is not a verdict, and nothing is written for it.
    let mut verdict = None;
    for _ in 0..2 {
        match env.stations.triage(&issue) {
            // A work item over its token cap is handed back, as every other one only a person can move on.
            Reply::Failed(reason) => {
                return match budget_hand_back(&reason, "triage station") {
                    Some(text) => hand_back(env, taken, &env.cfg.needs_review_label, &text),
                    None => TriageEnd::Failed(reason),
                };
            }
            Reply::Bad(reason) | Reply::Wasted(reason) => return TriageEnd::Failed(reason),
            Reply::Stop(stop) => return TriageEnd::Stop(stop),
            Reply::Done(Some(r)) => {
                verdict = Some(r);
                break;
            }
            Reply::Done(None) => {}
        }
    }
    let (label, question) = match &verdict {
        None => (&env.cfg.needs_review_label, NO_VERDICT),
        Some(r) => match r.verdict {
            Verdict::Feasible => return record_feasible(env, taken, r),
            Verdict::NeedsReview => (&env.cfg.needs_review_label, r.question.as_deref().unwrap_or(NO_VERDICT)),
            Verdict::NeedsSetup => (&env.cfg.needs_setup_label, r.question.as_deref().unwrap_or(NO_VERDICT)),
        },
    };
    hand_back(env, taken, label, question)
}

fn read_again(env: &IntakeEnv, id: &str) -> Result<IssueText, String> {
    env.issues.work_item(id).map_err(|e| format!("{id} could not be read from Linear: {e}"))
}

/// Adds the feasible label unless the issue has it.
fn add_feasible_label(env: &IntakeEnv, id: &str, issue: &IssueText) -> Result<(), String> {
    if !issue.labels.iter().any(|l| l == &env.cfg.feasible_label) {
        env.writer.add_label(id, &env.cfg.feasible_label).map_err(|e| format!("{id}: the label could not be added: {e}"))?;
    }
    Ok(())
}

fn move_to_working(env: &IntakeEnv, id: &str) -> Result<(), String> {
    env.writer.set_state(id, &env.cfg.place.working).map_err(|e| format!("{id}: the issue could not be moved: {e}"))
}

/// When the issue holds a counting feasible record, completes its label and move and answers with what that record
/// says; `None` when it holds none.
fn reuse_record(env: &IntakeEnv, taken: &Taken, issue: &IssueText) -> Option<TriageEnd> {
    let id = &taken.identifier;
    let (_, body) = newest_counting(env, issue, |k| matches!(k, RecordKind::TriageFeasible { .. }))?;
    let Some((flow, [how_to_build, how_to_test, how_to_exercise])) = parse_feasible(body) else {
        return Some(TriageEnd::Failed("the feasible record cannot be read".to_string()));
    };
    let done = add_feasible_label(env, id, issue).and_then(|()| move_to_working(env, id));
    Some(match done {
        Ok(()) => TriageEnd::Feasible { flow, texts: TriageTexts { how_to_build, how_to_test, how_to_exercise } },
        Err(reason) => TriageEnd::Failed(reason),
    })
}

/// A station's hand-back: adds the label, posts the question and moves the issue to Handed Back (when configured). The issue is read again first: the same question
/// already asked and not yet answered is not posted twice. `remove_feasible` also removes the feasible label (the
/// triage's hand-back; a plan's hand-back leaves the issue as it is). Answers the redacted text.
fn write_hand_back(env: &IntakeEnv, id: &str, station: &str, label: &str, text: &str, remove_feasible: bool) -> Result<String, String> {
    let text = redact(text, env.secrets);
    let body = handed_back(station, &text);
    let now = read_again(env, id)?;
    let asked = newest_counting(env, &now, |k| matches!(k, RecordKind::HandedBack { station: s } if s == station))
        .is_some_and(|(r, existing)| existing.trim_end() == body.trim_end() && !now.comments.iter().any(|c| c.created_at > r.created_at));
    if remove_feasible {
        env.writer.remove_label(id, &env.cfg.feasible_label).map_err(|e| format!("{id}: the label could not be removed: {e}"))?;
    }
    if !now.labels.iter().any(|l| l == label) {
        env.writer.add_label(id, label).map_err(|e| format!("{id}: the label could not be added: {e}"))?;
    }
    if !asked {
        env.writer.post_comment(id, &body).map_err(|e| format!("{id}: the hand-back could not be posted: {e}"))?;
    }
    enter_handed_back(env.writer, &env.cfg.place, id)?;
    notify_hand_back(env.notify, id)?;
    Ok(text)
}

/// Tells the person a hand-back waits for.
fn notify_hand_back(notify: Option<&crate::notify::NotifyEnv>, id: &str) -> Result<(), String> {
    notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::HandBack))
}

/// Removes the feasible label, adds the hand-back label and posts the question; the issue stays where it is.
fn hand_back(env: &IntakeEnv, taken: &Taken, label: &str, question: &str) -> TriageEnd {
    match write_hand_back(env, &taken.identifier, "triage", label, question, true) {
        Ok(question) => TriageEnd::HandedBack(question),
        Err(reason) => TriageEnd::Failed(reason),
    }
}

/// Label, then record, then the move to the working state. The issue is read again first: a record or label a
/// pass cut short left behind is not written twice, while a missing one is still completed.
fn record_feasible(env: &IntakeEnv, taken: &Taken, r: &TriageResult) -> TriageEnd {
    let id = &taken.identifier;
    let now = match read_again(env, id) {
        Ok(issue) => issue,
        Err(reason) => return TriageEnd::Failed(reason),
    };
    // A record that appeared while the station ran wins: it is the one the rest of the line reads.
    if let Some(end) = reuse_record(env, taken, &now) {
        return end;
    }
    let clean = TriageResult {
        how_to_build: redact(&r.how_to_build, env.secrets),
        how_to_test: redact(&r.how_to_test, env.secrets),
        how_to_exercise: redact(&r.how_to_exercise, env.secrets),
        ..r.clone()
    };
    let written = (|| {
        add_feasible_label(env, id, &now)?;
        env.writer
            .post_comment(id, &triage_feasible(clean.flow, &taken.from_state, &clean))
            .map_err(|e| format!("{id}: the record could not be posted: {e}"))?;
        move_to_working(env, id)
    })();
    match written {
        Ok(()) => TriageEnd::Feasible {
            flow: clean.flow,
            texts: TriageTexts { how_to_build: clean.how_to_build, how_to_test: clean.how_to_test, how_to_exercise: clean.how_to_exercise },
        },
        Err(reason) => TriageEnd::Failed(reason),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanEnd {
    Posted,
    /// The issue already holds a counting plan record: nothing was asked or written.
    AlreadyPlanned,
    /// The pass must stop; nothing was written for the issue.
    Stop(Stop),
    HandedBack(String),
    Failed(String),
}

/// What the checks found of one reply from the planner.
enum Checked {
    /// A plan that passed every check.
    Passed(String),
    /// What failed; the planner may be asked again once.
    Problems(Vec<String>),
    /// The issue is handed back at once.
    Hand { label: String, text: String },
    /// Nothing may be written.
    Stop(String),
}

/// The faults check gave an answer, or a person was asked: the count starts again. Left too high, it only hands back sooner.
fn forget_unavailable(env: &IntakeEnv, identifier: &str) {
    if let Some(rounds) = env.rounds {
        let _ = rounds.reset_round(identifier, FAULTS_UNAVAILABLE);
    }
}

fn check_reply(env: &IntakeEnv, identifier: &str, flow: Flow, reply: &str) -> Checked {
    let plan = match parse_reply(reply) {
        Err(problem) => return Checked::Problems(vec![problem]),
        Ok(PlanReply::Question(question)) => {
            return Checked::Hand { label: env.cfg.needs_review_label.clone(), text: question };
        }
        Ok(PlanReply::Plan(plan)) => plan,
    };
    let problems = check_plan(flow, &plan);
    if !problems.is_empty() {
        return Checked::Problems(problems);
    }
    // A product of several repositories needs the plan to name one; with one repository the line is not read.
    let repos = env.cfg.product_repos();
    if repos.len() > 1 {
        match plan_repo(&plan) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Checked::Problems(vec![format!("the plan must start with a line `Repo: owner/name`, one of: {}", repos.join(", "))]);
            }
            Err(problem) => return Checked::Problems(vec![problem]),
        }
        if let Err(problem) = plan_repo_for(&plan, &repos) {
            return Checked::Problems(vec![problem]);
        }
    }
    // Only the tests flow has a `## Faults` section; the code and docs flows skip the gate. The gate runs in the
    // primary's clone, so a tests-flow plan for another repository cannot be checked yet: retrying cannot help.
    if flow == Flow::Tests {
        if repos.len() > 1 && plan_repo_for(&plan, &repos).is_ok_and(|r| Some(&r) != repos.first()) {
            return Checked::Hand {
                label: env.cfg.needs_review_label.clone(),
                text: "tests-flow plans for a secondary repository are not supported yet".to_string(),
            };
        }
        let outcome = env.faults.check(&plan);
        if !matches!(outcome, FaultsOutcome::Unavailable(_)) {
            forget_unavailable(env, identifier);
        }
        match outcome {
            FaultsOutcome::Passed => {}
            FaultsOutcome::Failed(report) => return Checked::Problems(vec![report]),
            FaultsOutcome::NeedsSetup(command) => {
                return Checked::Hand {
                    label: env.cfg.needs_setup_label.clone(),
                    text: format!("The faults check needs cargo-mutants. Install it with: {command}"),
                };
            }
            FaultsOutcome::Unavailable(reason) => return Checked::Stop(reason),
        }
    }
    Checked::Passed(plan)
}

fn problem_list(problems: &[String]) -> String {
    problems.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
}

/// Asks the planner for the issue's plan, checks it and posts it. A plan that fails a check goes back to the planner
/// once in total, whatever the check; failing again hands the issue back. A run that failed writes nothing.
pub fn plan_issue(env: &IntakeEnv, identifier: &str, flow: Flow, texts: &TriageTexts) -> PlanEnd {
    if env.dry_run {
        return PlanEnd::Failed("a dry run plans nothing".to_string());
    }
    let issue = match read_again(env, identifier) {
        Ok(issue) => issue,
        Err(reason) => return PlanEnd::Failed(reason),
    };
    // A plan that is there already is not asked for again.
    if newest_counting(env, &issue, |k| matches!(k, RecordKind::Plan)).is_some() {
        return PlanEnd::AlreadyPlanned;
    }
    let mut returned_with: Option<String> = None;
    for attempt in 0..2 {
        let hand = |label: &str, text: &str| match write_hand_back(env, identifier, "plan", label, text, false) {
            Ok(text) => PlanEnd::HandedBack(text),
            Err(reason) => PlanEnd::Failed(reason),
        };
        let reply = match env.stations.plan(&issue, texts, flow, returned_with.as_deref()) {
            // A work item over its token cap is handed back, as every other one only a person can move on.
            Reply::Failed(reason) => {
                return match budget_hand_back(&reason, "planner") {
                    Some(text) => hand(&env.cfg.needs_review_label, &text),
                    None => PlanEnd::Failed(reason),
                };
            }
            Reply::Bad(reason) | Reply::Wasted(reason) => return PlanEnd::Failed(reason),
            Reply::Stop(stop) => return PlanEnd::Stop(stop),
            Reply::Done(reply) => redact(&reply, env.secrets),
        };
        match check_reply(env, identifier, flow, &reply) {
            Checked::Passed(plan) => return post_plan(env, identifier, &plan),
            Checked::Hand { label, text } => return hand(&label, &text),
            Checked::Stop(reason) => {
                // A check that Kiln itself stopped says nothing of the check.
                let Some(rounds) = env.rounds.filter(|_| !(env.interrupted)()) else {
                    return PlanEnd::Failed(reason);
                };
                let times = match rounds.bump_round(identifier, FAULTS_UNAVAILABLE) {
                    Ok(times) => times,
                    Err(e) => return PlanEnd::Failed(format!("{reason}; and the {FAULTS_UNAVAILABLE} counter cannot be written: {e}")),
                };
                if times < WASTED_RUNS {
                    return PlanEnd::Failed(reason);
                }
                let end = hand(&env.cfg.needs_review_label, &format!("The plan's faults could not be checked, {times} times in a row. The last: {reason}"));
                if matches!(end, PlanEnd::HandedBack(_)) {
                    forget_unavailable(env, identifier);
                }
                return end;
            }
            Checked::Problems(problems) if attempt == 0 => returned_with = Some(problem_list(&problems)),
            Checked::Problems(problems) => {
                return hand(&env.cfg.needs_review_label, &format!("The plan failed its checks twice:\n{}", problem_list(&problems)));
            }
        }
    }
    PlanEnd::Failed("the planner was asked twice".to_string())
}

/// Posts the plan unless the issue holds a counting plan record by now (read again: one may have appeared while the
/// planner ran).
fn post_plan(env: &IntakeEnv, id: &str, plan: &str) -> PlanEnd {
    let now = match read_again(env, id) {
        Ok(issue) => issue,
        Err(reason) => return PlanEnd::Failed(reason),
    };
    if newest_counting(env, &now, |k| matches!(k, RecordKind::Plan)).is_some() {
        return PlanEnd::AlreadyPlanned;
    }
    if let Err(e) = env.writer.post_comment(id, &intake_text::plan(plan)) {
        return PlanEnd::Failed(format!("{id}: the plan could not be posted: {e}"));
    }
    match hold_for_approval(env, id) {
        Ok(()) => PlanEnd::Posted,
        Err(reason) => PlanEnd::Failed(reason),
    }
}

/// Moves the issue whose plan was just posted to Plan Review and tells the person, when plans posted now need a person's
/// approval (`[plan] require_approval_from` has come and `linear.states.planReview` is set). A failed move is the pass's
/// failure, not swallowed: the plan stays posted, and the implement loop holds an unapproved plan before it builds it.
fn hold_for_approval(env: &IntakeEnv, id: &str) -> Result<(), String> {
    let (Ok(plan), Some(review)) = (&env.cfg.plan, env.cfg.place.plan_review.as_deref()) else {
        return Ok(());
    };
    // The plan is posted now, so its record is dated no earlier than this reading of the clock.
    if plan.require_approval_from.is_none_or(|from| crate::notify::system_ms() < from) {
        return Ok(());
    }
    env.writer.set_state(id, review).map_err(|e| format!("{id}: the plan was posted but the issue could not be moved to {review}: {e}"))?;
    env.notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::Plan))
}

#[derive(Debug, Clone, Default)]
pub struct IntakeOpts {
    pub dry_run: bool,
    /// Only the issues of the project with this Linear project id.
    pub project: Option<String>,
    /// Only this issue (its identifier, in either case).
    pub issue: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntakeReport {
    /// One line per issue the pass touched (or would touch).
    pub lines: Vec<String>,
    /// New issues taken from the queue.
    pub taken: u32,
    pub planned: u32,
    pub handed_back: u32,
    /// Why the pass cut itself short on Claude (a fixed phrase), when it did.
    pub stopped: Option<String>,
    /// What went wrong; the pass exits 1 when there is any.
    pub errors: Vec<String>,
    /// The room the first ask of the queue found, or why there was none.
    pub room: String,
    /// One run per issue the pass triaged or planned, handed back, failed on or stopped on, for its loop's history.
    pub runs: Vec<IssueRun>,
}

/// One issue's run of the intake or the plan loop: the one task it reached, what that task did, and how the run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRun {
    pub item: String,
    pub task: &'static str,
    pub ran: kiln_core::task::Ran,
    pub ended: kiln_core::run::Ended,
}

/// The task of an intake run that triaged the issue, or failed or stopped before a verdict.
pub const TRIAGE_TASK: &str = "triage";
/// The task of a plan run that posted a plan, or failed or stopped before one.
pub const PLAN_TASK: &str = "plan";
/// The task of a run that handed the issue back.
pub const HAND_BACK_TASK: &str = "hand back";

impl IssueRun {
    pub fn view(&self) -> kiln_core::run::RunView<'_> {
        let task = kiln_core::run::TaskView { task: self.task, checks: Vec::new(), ran: std::slice::from_ref(&self.ran), guards: Vec::new() };
        kiln_core::run::RunView { item: &self.item, ended: &self.ended, tasks: vec![task] }
    }
}

pub struct IntakeSources<'a> {
    pub queue: &'a dyn QueueSource,
    pub prs: &'a dyn PrSource,
    pub open: &'a dyn OpenPrs,
    pub elsewhere: &'a dyn TakenElsewhere,
}

fn queue_config(cfg: &Config) -> QueueConfig {
    QueueConfig {
        intake: cfg.place.intake.clone(),
        fallback: cfg.place.fallback.clone(),
        wait_labels: cfg.place.wait_labels.clone(),
        feasible_label: cfg.feasible_label.clone(),
        caps_in_flight: cfg.caps_in_flight,
        caps_awaiting_approval: cfg.caps_awaiting_approval,
    }
}

/// What is left of an owned issue to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owed {
    /// A counting feasible record and no plan: finish the move if it is missing, then plan.
    Plan,
    /// The feasible label and no record: triage again.
    Triage,
}

/// An issue the pass already owns and what it owes, from the issue's own comments and labels.
fn owed(env: &IntakeEnv, taken: &Taken, issue: &IssueText) -> Option<Owed> {
    let key = IssueKey { repo: env.cfg.repo.clone(), identifier: issue.identifier.clone() };
    let facts = IssueFacts {
        key,
        state: taken.from_state.clone(),
        labels: issue.labels.clone(),
        records: issue.comments.iter().filter_map(parse_record).collect(),
        worktree: None,
        pr: None,
        merged_pr: false,
    };
    if place(&facts, &env.cfg.place, env.trust).place == Place::Plan {
        return Some(Owed::Plan);
    }
    let waiting = issue.labels.iter().any(|l| env.cfg.place.wait_labels.contains(l));
    let labelled = issue.labels.iter().any(|l| l == &env.cfg.feasible_label);
    let has = |pick: fn(&RecordKind) -> bool| newest_counting(env, issue, pick).is_some();
    (labelled && !waiting && !has(|k| matches!(k, RecordKind::TriageFeasible { .. })) && !has(|k| matches!(k, RecordKind::Plan))).then_some(Owed::Triage)
}

/// The team's issues that may be owned: those in the working state, and those in the intake and fallback states
/// that carry the feasible label.
fn owned_candidates(env: &IntakeEnv, src: &IntakeSources, scope: &Scope, team: &str) -> Result<Vec<Taken>, String> {
    let waits = &env.cfg.place.wait_labels;
    let working = &env.cfg.place.working;
    let mut listed: Vec<Taken> = src
        .queue
        .working_items(team, working)
        .map_err(|e| format!("the issues in {working} could not be listed: {e}"))?
        .into_iter()
        .filter(|w| !w.labels.iter().any(|l| waits.contains(l)) && scope.admits(&w.identifier, w.project_id.as_deref()))
        .map(|w| Taken { identifier: w.identifier, title: String::new(), branch: w.branch, from_state: working.clone() })
        .collect();
    for state in std::iter::once(&env.cfg.place.intake).chain(&env.cfg.place.fallback) {
        let found = src.queue.candidates(team, state).map_err(|e| format!("the issues in {state} could not be listed: {e}"))?;
        // Linear's filter also matches a state's type; only the exact name is the state.
        let wanted =
            found.into_iter().filter(|c| &c.status == state && c.labels.contains(&env.cfg.feasible_label) && !c.labels.iter().any(|l| waits.contains(l)));
        listed.extend(wanted.map(|c| Taken { identifier: c.identifier, title: c.title, branch: c.branch, from_state: state.clone() }));
    }
    Ok(listed)
}

/// The flow and texts of the issue's newest counting feasible record.
fn recorded(env: &IntakeEnv, issue: &IssueText) -> Result<(Flow, TriageTexts), String> {
    let (_, body) = newest_counting(env, issue, |k| matches!(k, RecordKind::TriageFeasible { .. })).ok_or("the feasible record is gone")?;
    let (flow, [how_to_build, how_to_test, how_to_exercise]) = parse_feasible(body).ok_or("the feasible record cannot be read")?;
    Ok((flow, TriageTexts { how_to_build, how_to_test, how_to_exercise }))
}

/// The run of an issue whose `task` stopped the pass.
fn stopped_run(id: &str, task: &'static str, stop: &Stop) -> IssueRun {
    let stop = stop.clone();
    IssueRun { item: id.to_string(), task, ran: kiln_core::task::Ran::Stop(stop.clone()), ended: kiln_core::run::Ended::Stopped(stop) }
}

fn stop_pass(report: &mut IntakeReport, id: &str, stop: Stop) {
    report.errors.push(format!("{id}: {}; nothing was written, and the pass stops", stop.detail));
    report.stopped = Some(stop.phrase.to_string());
}

/// Plans a feasible issue and notes the outcome in the report.
fn plan_and_report(env: &IntakeEnv, report: &mut IntakeReport, taken: &Taken, flow: Flow, texts: &TriageTexts) {
    use kiln_core::run::Ended;
    use kiln_core::task::Ran as TaskRan;
    let id = &taken.identifier;
    let run = |task, ran, ended| IssueRun { item: id.clone(), task, ran, ended };
    match plan_issue(env, id, flow, texts) {
        PlanEnd::Posted => {
            report.planned += 1;
            report.lines.push(format!("{id} {}: plan posted", taken.title));
            report.runs.push(run(PLAN_TASK, TaskRan::Ran("plan posted".into()), Ended::Finished));
        }
        PlanEnd::HandedBack(why) => {
            report.handed_back += 1;
            report.lines.push(format!("{id} {}: handed back (plan): {why}", taken.title));
            report.runs.push(run(HAND_BACK_TASK, TaskRan::Ran(why), Ended::Finished));
        }
        PlanEnd::AlreadyPlanned => report.lines.push(format!("{id} {}: already planned", taken.title)),
        PlanEnd::Stop(stop) => {
            report.runs.push(stopped_run(id, PLAN_TASK, &stop));
            stop_pass(report, id, stop);
        }
        PlanEnd::Failed(why) => {
            report.errors.push(format!("{id}: planning failed, nothing was written: {why}"));
            report.runs.push(run(PLAN_TASK, TaskRan::Failed(why.clone()), Ended::FailedAt { task: PLAN_TASK, why }));
        }
    }
}

/// Triages (or finishes triaging) an issue. A feasible one is left in the working state for the plan loop.
fn triage_and_report(env: &IntakeEnv, report: &mut IntakeReport, taken: &Taken) {
    use kiln_core::run::Ended;
    use kiln_core::task::Ran as TaskRan;
    let id = &taken.identifier;
    let run = |task, ran, ended| IssueRun { item: id.clone(), task, ran, ended };
    match triage_issue(env, taken) {
        TriageEnd::Feasible { .. } => {
            report.lines.push(format!("{id} {}: feasible, waits for the plan loop", taken.title));
            report.runs.push(run(TRIAGE_TASK, TaskRan::Ran("feasible, waits for the plan loop".into()), Ended::Finished));
        }
        TriageEnd::HandedBack(why) => {
            report.handed_back += 1;
            report.lines.push(format!("{id} {}: handed back (triage): {why}", taken.title));
            report.runs.push(run(HAND_BACK_TASK, TaskRan::Ran(why), Ended::Finished));
        }
        TriageEnd::Failed(why) => {
            report.errors.push(format!("{id}: triage failed: {why}"));
            report.runs.push(run(TRIAGE_TASK, TaskRan::Failed(why.clone()), Ended::FailedAt { task: TRIAGE_TASK, why }));
        }
        TriageEnd::Stop(stop) => {
            report.runs.push(stopped_run(id, TRIAGE_TASK, &stop));
            stop_pass(report, id, stop);
        }
        TriageEnd::DryRun => {}
    }
}

/// Step 1: the issues the pass owns, finished before any new one is taken. Answers the identifiers it looked at. An
/// issue whose triage is done and that only waits for its plan is the plan loop's, and is left alone.
fn resume_owned(env: &IntakeEnv, src: &IntakeSources, scope: &Scope, team: &str, dry_run: bool, report: &mut IntakeReport) -> Result<Vec<String>, String> {
    let listed = owned_candidates(env, src, scope, team)?;
    let mut seen = Vec::new();
    for mut taken in listed {
        if (env.interrupted)() || report.stopped.is_some() {
            break;
        }
        seen.push(taken.identifier.clone());
        let issue = match read_again(env, &taken.identifier) {
            Ok(issue) => issue,
            Err(reason) => {
                report.errors.push(reason);
                continue;
            }
        };
        if taken.title.is_empty() {
            taken.title = issue.title.clone();
        }
        let id = &taken.identifier;
        let Some(owed) = owed(env, &taken, &issue) else {
            continue;
        };
        if owed == Owed::Plan && is_working(env, &taken, &issue) {
            continue;
        }
        if dry_run {
            let what = if owed == Owed::Plan { "finish its triage" } else { "triage it again" };
            report.lines.push(format!("{id} {}: would resume ({what})", taken.title));
            continue;
        }
        triage_and_report(env, report, &taken);
    }
    Ok(seen)
}

/// Whether triage is done with the issue: it carries the feasible label and is in the working state.
fn is_working(env: &IntakeEnv, taken: &Taken, issue: &IssueText) -> bool {
    taken.from_state == env.cfg.place.working && issue.labels.contains(&env.cfg.feasible_label)
}

/// The one Linear team the configured projects share; `what` names the loop in the error.
fn one_team<'a>(env: &'a IntakeEnv, what: &str) -> Result<&'a str, String> {
    let mut teams: Vec<&str> = Vec::new();
    for p in &env.cfg.projects {
        if !teams.contains(&p.team.as_str()) {
            teams.push(&p.team);
        }
    }
    match teams.as_slice() {
        [team] => Ok(team),
        _ => {
            let named = if teams.is_empty() { "none".to_string() } else { teams.join(", ") };
            Err(format!("{what} reads one Linear team; the projects name {} (teams: {named})", teams.len()))
        }
    }
}

/// The queue as a restricted pass sees it: only the candidates the scope admits. The issues in the working state are
/// read whole, because they decide the room (`pick`'s in-flight count), which is the loop's and not the restriction's.
struct ScopedQueue<'a> {
    inner: &'a dyn QueueSource,
    scope: &'a Scope<'a>,
}

impl QueueSource for ScopedQueue<'_> {
    fn candidates(&self, team: &str, state: &str) -> Result<Vec<Candidate>, SourceError> {
        let all = self.inner.candidates(team, state)?;
        Ok(all.into_iter().filter(|c| self.scope.admits(&c.identifier, c.project_id.as_deref())).collect())
    }
    fn working_items(&self, team: &str, working_state: &str) -> Result<Vec<WorkingIssue>, SourceError> {
        self.inner.working_items(team, working_state)
    }
}

/// The intake pass as the loops run it: the pass, then the notifications it could not send, as errors of its report.
pub fn intake_once(env: &IntakeEnv, src: &IntakeSources, opts: &IntakeOpts) -> IntakeReport {
    let mut report = intake_once_run(env, src, opts);
    report.errors.extend(crate::notify::take_failures(env.notify));
    report
}

/// One intake pass: the owned issues first, then new ones from the queue, as many as the room allows. It
/// triages only: planning is the plan loop's ([`plan_once`]).
fn intake_once_run(env: &IntakeEnv, src: &IntakeSources, opts: &IntakeOpts) -> IntakeReport {
    let mut report = IntakeReport::default();
    let team = match one_team(env, "intake") {
        Ok(team) => team,
        Err(reason) => {
            report.errors.push(reason);
            return report;
        }
    };
    // The restriction applies to the issues the pass works (the owned ones to resume and the ones it takes). What the
    // queue's room is made of (the issues in flight) is read unrestricted: the caps are the whole loop's.
    let scope = Scope::new(env.cfg, opts.project.as_deref(), opts.issue.as_deref());
    let scoped = ScopedQueue { inner: src.queue, scope: &scope };
    let src = &IntakeSources { queue: &scoped, prs: src.prs, open: src.open, elsewhere: src.elsewhere };
    let mut seen = match resume_owned(env, src, &scope, team, opts.dry_run, &mut report) {
        Ok(seen) => seen,
        Err(reason) => {
            report.errors.push(reason);
            return report;
        }
    };
    let qcfg = queue_config(env.cfg);
    let mut first = true;
    loop {
        if (env.interrupted)() || report.stopped.is_some() {
            break;
        }
        let picked = match pick(&qcfg, team, &env.cfg.place.working, u32::MAX, src.queue, src.prs, src.open, src.elsewhere) {
            Ok(picked) => picked,
            Err(e) => {
                report.errors.push(format!("the queue could not be read: {e}"));
                break;
            }
        };
        if first {
            first = false;
            report.room = match (&picked.none_reason, picked.room) {
                (Some(why), 0) => why.clone(),
                _ => format!("room for {}", picked.room),
            };
        }
        // An issue already looked at is never taken twice in one pass (a failed triage leaves it where it was).
        let fresh: Vec<Taken> = picked.taken.into_iter().filter(|t| !seen.contains(&t.identifier)).collect();
        if fresh.is_empty() {
            break;
        }
        if opts.dry_run {
            for t in &fresh {
                report.taken += 1;
                report.lines.push(format!("{} {}: would take from {}", t.identifier, t.title, t.from_state));
            }
            break;
        }
        for t in fresh {
            if (env.interrupted)() || report.stopped.is_some() {
                break;
            }
            seen.push(t.identifier.clone());
            report.taken += 1;
            triage_and_report(env, &mut report, &t);
        }
    }
    report
}

/// The report as text, and whether the pass went without an error (the exit code is 0).
pub fn render_report(r: &IntakeReport, dry_run: bool) -> (String, bool) {
    let mut out = String::new();
    let mode = if dry_run { "Intake (dry run)" } else { "Intake" };
    if r.lines.is_empty() && r.errors.is_empty() {
        out.push_str(&format!("{mode}: idle, nothing was taken and nothing resumed ({})\n", r.room));
    } else {
        out.push_str(&format!("{mode}: {} taken, {} planned, {} handed back ({})\n", r.taken, r.planned, r.handed_back, r.room));
        for line in &r.lines {
            out.push_str(&format!("  {line}\n"));
        }
        for error in &r.errors {
            out.push_str(&format!("  error: {error}\n"));
        }
    }
    (out, r.errors.is_empty())
}

/// The plan pass as the loops run it: the pass, then the notifications it could not send, as errors of its report.
pub fn plan_once(env: &IntakeEnv, queue: &dyn QueueSource, history: &dyn WorkItemHistory, opts: &IntakeOpts) -> IntakeReport {
    let mut report = plan_once_run(env, queue, history, opts);
    report.errors.extend(crate::notify::take_failures(env.notify));
    // The sweep also reminds the people work items wait for. Best-effort and after the plan work: what it reports is a
    // line, never an error of the plan pass. A dry run, an interrupted pass and an unconfigured `[notify]` send nothing.
    if let Some(notify) = env.notify.filter(|_| !opts.dry_run && !(env.interrupted)()) {
        report.lines.extend(crate::notify::remind_in_sweep(notify));
    }
    report
}

/// One plan pass: every issue in the working state that triage left feasible and that has no plan yet is planned, as
/// many as there are. The queue is not read: the plan loop takes no new issue, it only plans what intake took.
fn plan_once_run(env: &IntakeEnv, queue: &dyn QueueSource, history: &dyn WorkItemHistory, opts: &IntakeOpts) -> IntakeReport {
    let mut report = IntakeReport::default();
    let team = match one_team(env, "plan") {
        Ok(team) => team,
        Err(reason) => {
            report.errors.push(reason);
            return report;
        }
    };
    let scope = Scope::new(env.cfg, opts.project.as_deref(), opts.issue.as_deref());
    let (working, waits) = (&env.cfg.place.working, &env.cfg.place.wait_labels);
    release_held(env, queue, history, team, &scope, opts.dry_run, &mut report);
    let listed = match queue.working_items(team, working) {
        Ok(listed) => listed,
        Err(e) => {
            report.errors.push(format!("the issues in {working} could not be listed: {e}"));
            return report;
        }
    };
    let feasible = listed.into_iter().filter(|w| {
        w.labels.contains(&env.cfg.feasible_label) && !w.labels.iter().any(|l| waits.contains(l)) && scope.admits(&w.identifier, w.project_id.as_deref())
    });
    for w in feasible {
        if (env.interrupted)() || report.stopped.is_some() {
            break;
        }
        let issue = match read_again(env, &w.identifier) {
            Ok(issue) => issue,
            Err(reason) => {
                report.errors.push(reason);
                continue;
            }
        };
        let taken = Taken { identifier: w.identifier, title: issue.title.clone(), branch: w.branch, from_state: working.clone() };
        if owed(env, &taken, &issue) != Some(Owed::Plan) {
            continue;
        }
        let id = &taken.identifier;
        if opts.dry_run {
            report.lines.push(format!("{id} {}: would plan", taken.title));
            continue;
        }
        match recorded(env, &issue) {
            Ok((flow, texts)) => plan_and_report(env, &mut report, &taken, flow, &texts),
            Err(reason) => report.errors.push(format!("{id}: {reason}")),
        }
    }
    report
}

/// Removes the wait labels of the work items a trusted person moved out of Handed Back: the move is the answer. The
/// working, intake, fallback and review states are read, the states a person moves a handed-back item to; an item in
/// Handed Back is in none of them. An unreadable history or listing changes nothing and is noted in the report.
fn release_held(env: &IntakeEnv, queue: &dyn QueueSource, history: &dyn WorkItemHistory, team: &str, scope: &Scope, dry_run: bool, report: &mut IntakeReport) {
    let place = &env.cfg.place;
    if place.handed_back.is_none() {
        return;
    }
    let held = |labels: &[String]| labels.iter().any(|l| place.wait_labels.contains(l));
    match queue.working_items(team, &place.working) {
        Ok(items) => {
            for w in items.into_iter().filter(|w| held(&w.labels) && scope.admits(&w.identifier, w.project_id.as_deref())) {
                release(env, history, &w.identifier, w.labels, dry_run, report);
            }
        }
        Err(e) => report.errors.push(format!("the issues in {} could not be listed: {e}", place.working)),
    }
    for state in std::iter::once(&place.intake).chain(&place.fallback).chain(std::iter::once(&place.review)) {
        match queue.candidates(team, state) {
            Ok(found) => {
                // Linear's filter also matches a state's type; only the exact name is the state.
                for c in found.into_iter().filter(|c| &c.status == state && held(&c.labels) && scope.admits(&c.identifier, c.project_id.as_deref())) {
                    release(env, history, &c.identifier, c.labels, dry_run, report);
                }
            }
            Err(e) => report.errors.push(format!("the issues in {state} could not be listed: {e}")),
        }
    }
}

/// One work item, not in Handed Back, with its labels.
fn release(env: &IntakeEnv, history: &dyn WorkItemHistory, id: &str, labels: Vec<String>, dry_run: bool, report: &mut IntakeReport) {
    let place = &env.cfg.place;
    let Some(handed_back) = &place.handed_back else { return };
    let events = match history.history(id) {
        Ok(events) => events,
        Err(e) => {
            report.errors.push(format!("{id}: the history could not be read, so its labels stay: {e}"));
            return;
        }
    };
    for label in labels_to_clear(&events, &labels, &place.wait_labels, handed_back, &|author| env.trust.allows(author)) {
        if dry_run {
            report.lines.push(format!("{id}: would remove {label} (a person moved it out of {handed_back})"));
            continue;
        }
        match env.writer.remove_label(id, &label) {
            Ok(()) => report.lines.push(format!("{id}: removed {label} (a person moved it out of {handed_back})")),
            Err(e) => report.errors.push(format!("{id}: the label {label} could not be removed: {e}")),
        }
    }
}

/// The plan pass's report as text, and whether it went without an error (the exit code is 0).
pub fn render_plan_report(r: &IntakeReport, dry_run: bool) -> (String, bool) {
    let mut out = String::new();
    let mode = if dry_run { "Plan (dry run)" } else { "Plan" };
    if r.lines.is_empty() && r.errors.is_empty() {
        out.push_str(&format!("{mode}: idle, nothing waits for a plan\n"));
    } else {
        out.push_str(&format!("{mode}: {} planned, {} handed back\n", r.planned, r.handed_back));
        for line in &r.lines {
            out.push_str(&format!("  {line}\n"));
        }
        for error in &r.errors {
            out.push_str(&format!("  error: {error}\n"));
        }
    }
    (out, r.errors.is_empty())
}

/// The production stations: each runs in a disposable sandbox through `run_station`.
pub struct ClaudeStations<'a> {
    pub cfg: &'a Config,
    pub runner: &'a RunnerConfig,
    /// The repository root: it holds `.github/issue-flow.json`.
    pub root: &'a Path,
    pub sandbox: &'a dyn Sandbox,
    pub store: &'a Store,
    pub now: &'a dyn Fn() -> i64,
    pub secrets: &'a [String],
}

/// `run_station` words a model answer that is no result or fails the validator this way; anything else is a failure
/// of the run (sandbox, login, limit, timeout), which says nothing about the issue.
pub(crate) fn is_bad_answer(reason: &str) -> bool {
    reason == "no structured result" || reason.starts_with("invalid result:")
}

/// Why a station run gave no result.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunErr {
    Failed(String),
    Stop(Stop),
}

fn triage_reply(run: Result<Value, RunErr>) -> Reply<Option<TriageResult>> {
    match run {
        Ok(value) => match validate(&value) {
            Ok(r) => Reply::Done(Some(r)),
            Err(_) => Reply::Done(None),
        },
        Err(RunErr::Failed(reason)) if is_bad_answer(&reason) => Reply::Done(None),
        Err(RunErr::Failed(reason)) => Reply::Failed(reason),
        Err(RunErr::Stop(stop)) => Reply::Stop(stop),
    }
}

/// What the planner reads as the issue: the issue, the flow and the triage's three texts. The failed checks of a
/// first plan are not part of it: they are the factory's own words (see `planner_instructions`). A product of
/// several repositories adds a `Repos:` line after the flow, from the operator's config, primary first, which the
/// planner needs to start its plan with `Repo: owner/name`.
fn planner_block(issue: &IssueText, texts: &TriageTexts, flow: Flow, repos: &[String]) -> String {
    let flow = match flow {
        Flow::Code => "code",
        Flow::Docs => "docs",
        Flow::Tests => "tests",
    };
    let repos = if repos.len() > 1 { format!("Repos: {}\n", repos.join(", ")) } else { String::new() };
    format!(
        "{}\nFlow: {flow}\n{repos}\nhowToBuild:\n{}\n\nhowToTest:\n{}\n\nhowToExercise:\n{}\n",
        issue_block_all(issue),
        texts.how_to_build,
        texts.how_to_test,
        texts.how_to_exercise
    )
}

/// What a code plan has to allow for: the red commit's limits (`crate::implement::import_check`), which a plan that asks for more
/// runs into only once the test-writer has done its work.
const PLANNER_RED_RULES: &str = "\
## What the red commit can hold

The test-writer's commit is taken only if product code gains stubs and nothing else. So plan tests that need no changed line of product code: \
no new parameter on a function there is, no changed signature or call site. Name tests of new items, or of functions there are, through the \
signature they have; wiring new items into the code there is belongs to the implementer, and no new test may depend on it. A test may use only \
what its crate already depends on in its `BUILD.bazel`. \
Name no test under `scripts/`, `.github/` or `.claude/`, which the red commit may not change (but `scripts/ci/spec-map.json`, and additions to \
`scripts/ci/features.json`). Additions to the tables of `dependency_guard.rs` and `i18n_guard.rs` and new messages in `.ftl` files are taken \
too. Where something cannot be tested within this, leave its line out of `## Change` and say so and why in `## Tests`.

## Dependencies

The red commit may add a dependency on a crate of this repository: a `\"//crates/...\",` line in a dependency list of a `BUILD.bazel` that \
is already there. A new such line from one slice's crate to another slice's (not to `cityloom_shared` or a crate that is no slice) also needs \
its entry in `DEPENDS` of `bazel/slices.bzl`, both in the red commit: the implementer may not change that file, and the crate's build fails on \
the line without the entry, or on an entry used by no target. For such an edge `## Dependencies` names `bazel/slices.bzl` too, with the reason \
its entry gives. A slice depends only on one before it in `ORDER` there. The implementer may change the dependency lists of a `BUILD.bazel`, or a \
`package.json`, only if the plan names its path. When the change needs that, add a `## Dependencies` section after `## Slice dependencies`, one \
line per file: its full path and what it gains. A lock file follows its `package.json`.

A list in a `BUILD.bazel` can change only when it has one entry per line: a change to a list written on one line, or one that adds `replaced = {}` \
or `data`, needs a person. So does a new crate, a change to a third-party crate (`third_party/crates.MODULE.bazel` and the locks it resolves to), \
a git dependency and a change to the build's rules (`MODULE.bazel`, `bazel/` but for `DEPENDS`, `.bazelrc`): plan none of them, and reply with \
`QUESTION:` naming the change a person has to make first.

## What the evidence can show

After the build, a check holds every line of `## Change` against the only evidence there is: the tests that fail at the red commit and pass \
after it, and screenshots of pages as they first load. A log read by hand, a comment, a script check or a manual step is not evidence, and a line \
that only they could show stops the change. Every line of `## Change` needs a named test that observes it (a log message: a test captures it). \
A screenshot is only an extra: it shows what is on a changed `web/` page when it first loads, not a feature being used. For behaviour of code \
there is, such as a start-up path, plan a new item that does it and that a test can call, and say what that item does. The wiring that calls it \
is described in `## Where`, where the reviewer checks it, not in `## Change`.";

/// The planner's prompt file, for a code plan the red commit's limits after it, and on the second attempt a section after it, outside the fenced issue block, that
/// asks for the whole plan again with what the checks found. The problems quote the plan only in short headings.
fn planner_instructions(agent_file: &str, flow: Flow, returned_with: Option<&str>) -> String {
    let agent_file = match flow {
        Flow::Code => format!("{agent_file}\n\n{PLANNER_RED_RULES}"),
        Flow::Docs | Flow::Tests => agent_file.to_string(),
    };
    match returned_with {
        None => agent_file,
        Some(problems) => format!(
            "{agent_file}\n\n## Returned with the failed checks of your first plan\n\nYour plan failed these checks; reply with the whole plan again, corrected:\n{problems}\n"
        ),
    }
}

impl ClaudeStations<'_> {
    fn run(&self, station: Station, issue: &IssueText, block: &str, agent_file: &str, schema: Option<&str>) -> Result<Value, RunErr> {
        let key = IssueKey { repo: self.cfg.repo.clone(), identifier: issue.identifier.clone() };
        let job = StationJob {
            station,
            issue: &key,
            issue_block: block,
            agent_file_text: agent_file,
            schema,
            secrets: self.secrets,
            workspace: None,
            export_from: None,
            mode: crate::sandbox::runner::StationMode::Default,
            provision: None,
            provisioning: None,
            max_bundle_bytes: 0,
            files: &[],
        };
        let run = run_station(self.sandbox, self.store, self.runner, &job, self.now);
        // A sign-in problem or a spent limit is the same for every issue: the pass stops instead of trying the next.
        let phrase = match run.outcome {
            Outcome::LoginError => Some(STOP_LOGIN),
            Outcome::LimitReached { .. } => Some(STOP_LIMIT),
            _ => None,
        };
        match run_result(run) {
            Ok(value) => Ok(value),
            Err(detail) => Err(match phrase {
                Some(phrase) => RunErr::Stop(Stop { phrase, detail }),
                None => RunErr::Failed(detail),
            }),
        }
    }
}

impl Stations for ClaudeStations<'_> {
    fn triage(&self, issue: &IssueText) -> Reply<Option<TriageResult>> {
        let texts = match read_texts(&self.cfg.factory_dir, self.root) {
            Ok(texts) => texts,
            Err(e) => return Reply::Failed(e),
        };
        let block = format!("{}\nrun: {}\n\nevidence: {}\n", issue_block_all(issue), texts.run, texts.evidence);
        triage_reply(self.run(Station::Triage, issue, &block, &texts.agent_file, Some(TRIAGE_SCHEMA)))
    }

    fn plan(&self, issue: &IssueText, triage_texts: &TriageTexts, flow: Flow, returned_with: Option<&str>) -> Reply<String> {
        let path = self.cfg.factory_dir.join(PLANNER_FILE);
        let agent_file = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => return Reply::Failed(format!("{} cannot be read: {e}", path.display())),
        };
        let block = planner_block(issue, triage_texts, flow, &self.cfg.product_repos());
        let instructions = planner_instructions(&agent_file, flow, returned_with);
        match self.run(Station::Planner, issue, &block, &instructions, None) {
            Ok(Value::String(plan)) => Reply::Done(plan),
            Ok(_) => Reply::Failed("the planner gave no text".to_string()),
            Err(RunErr::Failed(reason)) => Reply::Failed(reason),
            Err(RunErr::Stop(stop)) => Reply::Stop(stop),
        }
    }
}

/// The planner's prompt file, under `factory_dir`.
const PLANNER_FILE: &str = "agents/planner.md";

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use crate::intake::intake_text;
    use kiln_core::record::Comment;

    use super::*;
    use crate::shared::source::SourceError;
    use crate::shared::testutil::config;
    use kiln_core::faults::FaultsOutcome;

    const TRUSTED: &str = "u-1";

    fn result(verdict: Verdict, flow: Flow, question: Option<&str>) -> TriageResult {
        TriageResult {
            verdict,
            flow,
            how_to_build: "build it".into(),
            how_to_test: "test it".into(),
            how_to_exercise: "exercise it".into(),
            question: question.map(String::from),
        }
    }

    fn feasible(flow: Flow) -> TriageResult {
        result(Verdict::Feasible, flow, None)
    }

    struct FakeStations {
        triage: RefCell<VecDeque<Reply<Option<TriageResult>>>>,
        plans: RefCell<VecDeque<Reply<String>>>,
        /// The `returned_with` of each planner call.
        plan_calls: RefCell<Vec<Option<String>>>,
        calls: RefCell<Vec<String>>,
        seen: RefCell<Vec<IssueText>>,
    }

    impl FakeStations {
        fn new(replies: Vec<Reply<Option<TriageResult>>>) -> FakeStations {
            FakeStations {
                triage: RefCell::new(replies.into()),
                plans: RefCell::default(),
                plan_calls: RefCell::default(),
                calls: RefCell::new(Vec::new()),
                seen: RefCell::new(Vec::new()),
            }
        }
        fn planning(plans: Vec<Reply<String>>) -> FakeStations {
            FakeStations { plans: RefCell::new(plans.into()), ..FakeStations::new(vec![]) }
        }
    }

    impl Stations for FakeStations {
        fn triage(&self, issue: &IssueText) -> Reply<Option<TriageResult>> {
            self.calls.borrow_mut().push("triage".into());
            self.seen.borrow_mut().push(issue.clone());
            self.triage.borrow_mut().pop_front().expect("an unscripted triage call")
        }
        fn plan(&self, _: &IssueText, _: &TriageTexts, _: Flow, returned_with: Option<&str>) -> Reply<String> {
            self.calls.borrow_mut().push("plan".into());
            self.plan_calls.borrow_mut().push(returned_with.map(String::from));
            self.plans.borrow_mut().pop_front().expect("an unscripted planner call")
        }
    }

    /// Records the writes that succeeded; the call numbered `fail_at` (from 0) and every later one fail and are
    /// not recorded, but are counted in `attempts`.
    #[derive(Default)]
    struct FakeWriter {
        calls: RefCell<Vec<String>>,
        attempts: RefCell<usize>,
        fail_at: Option<usize>,
    }

    impl FakeWriter {
        fn record(&self, call: String) -> Result<(), SourceError> {
            let n = *self.attempts.borrow();
            *self.attempts.borrow_mut() += 1;
            if self.fail_at.is_some_and(|f| n >= f) {
                return Err(SourceError::Status(500));
            }
            self.calls.borrow_mut().push(call);
            Ok(())
        }
    }

    impl IssueWriter for FakeWriter {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.record(format!("comment {id} {body}"))
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            self.record(format!("state {id} {state}"))
        }
        fn add_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.record(format!("label {id} {label}"))
        }
        fn remove_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.record(format!("unlabel {id} {label}"))
        }
    }

    impl kiln_core::tracker::Notifier for FakeWriter {
        fn assign_if_unassigned(&self, id: &str, email: &str) -> Result<kiln_core::tracker::Assignee, SourceError> {
            self.record(format!("assign {id} {email}"))?;
            Ok(kiln_core::tracker::Assignee::Assigned)
        }
        fn mention(&self, id: &str, email: &str, text: &str) -> Result<(), SourceError> {
            self.record(format!("mention {id} {email} {text}"))
        }
    }

    struct FakeReader {
        issue: IssueText,
    }

    impl IssueReader for FakeReader {
        fn work_item(&self, _: &str) -> Result<IssueText, SourceError> {
            Ok(self.issue.clone())
        }
    }

    /// The faults check is the tests flow's alone: a test of another flow, or of triage, must not reach it.
    struct NoFaults;

    impl FaultsCheck for NoFaults {
        fn check(&self, _: &str) -> FaultsOutcome {
            panic!("the faults check was called")
        }
    }

    fn issue(comments: Vec<Comment>) -> IssueText {
        IssueText { identifier: "CLM-7".into(), title: "T".into(), state: String::new(), description: "D".into(), labels: vec![], comments }
    }

    fn issue_with_labels(labels: &[&str], comments: Vec<Comment>) -> IssueText {
        IssueText { labels: labels.iter().map(|l| l.to_string()).collect(), ..issue(comments) }
    }

    fn taken(from: &str) -> Taken {
        Taken { identifier: "CLM-7".into(), title: "T".into(), branch: "clm-7".into(), from_state: from.into() }
    }

    struct Run {
        end: TriageEnd,
        writes: Vec<String>,
        station_calls: usize,
        seen: Vec<IssueText>,
        attempts: usize,
        /// The notifications that failed, as the pass reports them.
        notify_failures: Vec<String>,
    }

    fn run_with(issue: IssueText, replies: Vec<Reply<Option<TriageResult>>>, from: &str, secrets: &[String], dry_run: bool) -> Run {
        run_full(issue, replies, from, secrets, dry_run, None)
    }

    fn run_full(issue: IssueText, replies: Vec<Reply<Option<TriageResult>>>, from: &str, secrets: &[String], dry_run: bool, fail_at: Option<usize>) -> Run {
        run_cfg(config(vec![]), issue, replies, from, secrets, dry_run, fail_at)
    }

    /// `run_full` with the configuration given.
    fn run_cfg(
        cfg: Config,
        issue: IssueText,
        replies: Vec<Reply<Option<TriageResult>>>,
        from: &str,
        secrets: &[String],
        dry_run: bool,
        fail_at: Option<usize>,
    ) -> Run {
        let trust = Trust::new([TRUSTED.to_string()]);
        let reader = FakeReader { issue };
        let writer = FakeWriter { fail_at, ..FakeWriter::default() };
        let stations = FakeStations::new(replies);
        let notify = crate::notify::testkit::env(&cfg, &trust, &writer);
        let env = IntakeEnv {
            notify: notify.as_ref(),
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets,
            dry_run,
        };
        let end = triage_issue(&env, &taken(from));
        assert!(stations.plan_calls.borrow().is_empty(), "triage must not plan");
        let writes = writer.calls.borrow().clone();
        let station_calls = stations.calls.borrow().len();
        let seen = stations.seen.borrow().clone();
        let attempts = *writer.attempts.borrow();
        let notify_failures = crate::notify::take_failures(notify.as_ref());
        Run { end, writes, station_calls, seen, attempts, notify_failures }
    }

    fn run(replies: Vec<Reply<Option<TriageResult>>>) -> Run {
        run_with(issue(vec![]), replies, "Todo", &[], false)
    }

    fn comment(author: &str, body: &str) -> Comment {
        Comment { id: "c1".into(), author: author.into(), created_at: 1_000, body: body.into() }
    }

    #[test]
    fn a_feasible_verdict_adds_the_label_then_the_record_then_moves_the_issue() {
        let r = feasible(Flow::Docs);
        let got = run(vec![Reply::Done(Some(r.clone()))]);
        assert_eq!(
            got.writes,
            [
                "label CLM-7 S-feasible".to_string(),
                format!("comment CLM-7 {}", intake_text::triage_feasible(Flow::Docs, "Todo", &r)),
                "state CLM-7 In Progress".to_string(),
            ]
        );
        assert_eq!(
            got.end,
            TriageEnd::Feasible {
                flow: Flow::Docs,
                texts: TriageTexts { how_to_build: "build it".into(), how_to_test: "test it".into(), how_to_exercise: "exercise it".into() }
            }
        );
    }

    #[test]
    fn from_is_the_state_the_queue_took_the_issue_from() {
        // An earlier record's `From:` must not leak in: the issue holds one that says Triage.
        let old = intake_text::triage_feasible(Flow::Code, "Triage", &feasible(Flow::Code));
        let got = run_with(issue(vec![comment("someone", &old)]), vec![Reply::Done(Some(feasible(Flow::Code)))], "Backlog", &[], false);
        let posted = got.writes.iter().find(|w| w.starts_with("comment")).expect("a record is posted");
        assert!(posted.contains("\nFrom: Backlog\n"), "{posted}");
        assert!(!posted.contains("From: Triage"), "{posted}");
    }

    fn with_handed_back_status() -> Config {
        let mut cfg = config(vec![]);
        cfg.place.handed_back = Some("Handed Back".to_string());
        cfg
    }

    #[test]
    fn needs_review_labels_and_posts_a_handed_back_comment_and_moves_it_to_handed_back() {
        let replies = vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))];
        let got = run_cfg(with_handed_back_status(), issue(vec![]), replies, "Todo", &[], false, None);
        assert_eq!(
            got.writes,
            [
                "unlabel CLM-7 S-feasible".to_string(),
                "label CLM-7 S-needs-review".to_string(),
                format!("comment CLM-7 {}", handed_back("triage", "Which page?")),
                "state CLM-7 Handed Back".to_string()
            ]
        );
        assert_eq!(got.end, TriageEnd::HandedBack("Which page?".into()));
    }

    #[test]
    fn a_hand_back_notifies_the_person_after_it_moves_the_issue() {
        let mut cfg = with_handed_back_status();
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        let replies = vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))];
        let got = run_cfg(cfg, issue(vec![]), replies, "Todo", &[], false, None);
        let n = got.writes.len();
        assert_eq!(got.writes[n - 3], "state CLM-7 Handed Back");
        assert_eq!(got.writes[n - 2], "assign CLM-7 ada@example.com");
        assert!(got.writes[n - 1].starts_with("mention CLM-7 ada@example.com The factory handed this work item back"), "{:?}", got.writes);
        assert_eq!(got.end, TriageEnd::HandedBack("Which page?".into()));
    }

    #[test]
    fn a_failed_notification_leaves_the_hand_back_intact_and_is_reported() {
        let mut cfg = with_handed_back_status();
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        let replies = vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))];
        let got = run_cfg(cfg, issue(vec![]), replies, "Todo", &[], false, Some(4));
        assert_eq!(got.end, TriageEnd::HandedBack("Which page?".into()));
        assert_eq!(got.writes.last().unwrap(), "state CLM-7 Handed Back");
        assert_eq!(got.writes.len(), 4, "the hand-back's own writes, and no notification: {:?}", got.writes);
        assert_eq!(got.notify_failures.len(), 1);
        assert!(got.notify_failures[0].contains("could not be assigned"), "{:?}", got.notify_failures);
    }

    #[test]
    fn a_hand_back_with_the_status_unset_writes_exactly_what_it_did() {
        let got = run(vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))]);
        assert_eq!(
            got.writes,
            [
                "unlabel CLM-7 S-feasible".to_string(),
                "label CLM-7 S-needs-review".to_string(),
                format!("comment CLM-7 {}", handed_back("triage", "Which page?"))
            ]
        );
        assert_eq!(got.end, TriageEnd::HandedBack("Which page?".into()));
    }

    #[test]
    fn needs_setup_labels_and_posts_a_handed_back_comment_and_does_not_move() {
        let got = run(vec![Reply::Done(Some(result(Verdict::NeedsSetup, Flow::Code, Some("Install the tool"))))]);
        assert_eq!(
            got.writes,
            [
                "unlabel CLM-7 S-feasible".to_string(),
                "label CLM-7 S-needs-setup".to_string(),
                format!("comment CLM-7 {}", handed_back("triage", "Install the tool"))
            ]
        );
        assert_eq!(got.end, TriageEnd::HandedBack("Install the tool".into()));
    }

    #[test]
    fn a_tests_only_issue_is_planned_and_not_handed_back() {
        let r = feasible(Flow::Tests);
        let got = run(vec![Reply::Done(Some(r.clone()))]);
        assert!(matches!(got.end, TriageEnd::Feasible { flow: Flow::Tests, .. }), "{:?}", got.end);
        let record = intake_text::triage_feasible(Flow::Tests, "Todo", &r);
        assert_eq!(got.writes, ["label CLM-7 S-feasible".to_string(), format!("comment CLM-7 {record}"), "state CLM-7 In Progress".to_string()]);
        // The plan loop takes it from its record: the planner is asked and its plan is posted.
        let got = plan_run(issue(vec![comment(TRUSTED, &record)]), Flow::Tests, vec![plan_ok(TESTS)], vec![FaultsOutcome::Passed]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(TESTS))]);
    }

    #[test]
    fn a_bad_reply_is_asked_again_once_then_handed_back_as_no_verdict() {
        let got = run(vec![Reply::Done(None), Reply::Done(None)]);
        assert_eq!(got.station_calls, 2);
        assert_eq!(
            got.writes,
            [
                "unlabel CLM-7 S-feasible".to_string(),
                "label CLM-7 S-needs-review".to_string(),
                format!("comment CLM-7 {}", handed_back("triage", "triage gave no verdict"))
            ]
        );
        assert_eq!(got.end, TriageEnd::HandedBack("triage gave no verdict".into()));
    }

    #[test]
    fn a_bad_reply_followed_by_a_good_one_is_used() {
        let got = run(vec![Reply::Done(None), Reply::Done(Some(feasible(Flow::Code)))]);
        assert_eq!(got.station_calls, 2);
        assert!(matches!(got.end, TriageEnd::Feasible { .. }));
    }

    #[test]
    fn a_triage_over_its_budget_hands_the_issue_back_with_the_reason_budget() {
        let got = run(vec![Reply::Failed("REFUSED budget: CLM-7 has spent 1200 tokens, and its cap is 1000".into())]);
        let TriageEnd::HandedBack(text) = &got.end else { panic!("{:?}", got.end) };
        assert!(text.starts_with("budget\n\n") && text.contains("1200 tokens"), "{text}");
        // As every hand-back: the label that keeps the issue out of the queue, and the record.
        assert!(got.writes.contains(&"label CLM-7 S-needs-review".to_string()), "{:?}", got.writes);
        assert!(got.writes.contains(&format!("comment CLM-7 {}", handed_back("triage", text))), "{:?}", got.writes);
        // A count that cannot be read is no verdict on the work item: nothing is written.
        let got = run(vec![Reply::Failed("REFUSED budget unreadable: the proxy is unreachable".into())]);
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert_eq!(got.end, TriageEnd::Failed("REFUSED budget unreadable: the proxy is unreachable".into()));
    }

    #[test]
    fn a_failed_station_writes_nothing() {
        let got = run(vec![Reply::Failed("the Claude usage limit was reached".into())]);
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert_eq!(got.end, TriageEnd::Failed("the Claude usage limit was reached".into()));
        // A failure on the second ask writes nothing either.
        let got = run(vec![Reply::Done(None), Reply::Failed("boom".into())]);
        assert!(got.writes.is_empty());
        assert_eq!(got.end, TriageEnd::Failed("boom".into()));
    }

    #[test]
    fn an_existing_counting_feasible_record_is_reused_without_asking_the_station() {
        let mut r = feasible(Flow::Docs);
        r.how_to_build = "the recorded build".into();
        let existing = comment(TRUSTED, &intake_text::triage_feasible(Flow::Docs, "Todo", &r));
        // The station would say something else; it must not be asked.
        let got = run_with(issue(vec![existing]), vec![Reply::Done(Some(feasible(Flow::Code)))], "Todo", &[], false);
        assert_eq!(got.station_calls, 0);
        assert_eq!(got.writes, ["label CLM-7 S-feasible".to_string(), "state CLM-7 In Progress".to_string()]);
        assert_eq!(
            got.end,
            TriageEnd::Feasible {
                flow: Flow::Docs,
                texts: TriageTexts { how_to_build: "the recorded build".into(), how_to_test: "test it".into(), how_to_exercise: "exercise it".into() }
            }
        );
    }

    #[test]
    fn the_newest_counting_feasible_record_is_the_one_reused() {
        let older = Comment { created_at: 1, ..comment(TRUSTED, &intake_text::triage_feasible(Flow::Code, "Todo", &feasible(Flow::Code))) };
        let newer = Comment { created_at: 2, ..comment(TRUSTED, &intake_text::triage_feasible(Flow::Tests, "Todo", &feasible(Flow::Tests))) };
        let stranger = Comment { created_at: 3, ..comment("stranger", &intake_text::triage_feasible(Flow::Docs, "Todo", &feasible(Flow::Docs))) };
        let got = run_with(issue_with_labels(&["S-feasible"], vec![newer, stranger, older]), vec![], "Todo", &[], false);
        assert!(matches!(got.end, TriageEnd::Feasible { flow: Flow::Tests, .. }), "{:?}", got.end);
        // The label is there: only the move is left.
        assert_eq!(got.writes, ["state CLM-7 In Progress".to_string()]);
    }

    #[test]
    fn a_counting_record_that_cannot_be_read_fails_and_writes_nothing() {
        let broken = comment(TRUSTED, "**Factory \u{b7} triage: feasible**\nFlow: code\nFrom: Todo\n\nno sections\n");
        let got = run_with(issue(vec![broken]), vec![], "Todo", &[], false);
        assert_eq!(got.end, TriageEnd::Failed("the feasible record cannot be read".into()));
        assert!(got.writes.is_empty());
        assert_eq!(got.station_calls, 0);
    }

    #[test]
    fn a_feasible_record_from_an_author_that_does_not_count_is_posted_again() {
        let r = feasible(Flow::Code);
        let existing = comment("stranger", &intake_text::triage_feasible(Flow::Code, "Todo", &r));
        let got = run_with(issue(vec![existing]), vec![Reply::Done(Some(r))], "Todo", &[], false);
        assert_eq!(got.writes.iter().filter(|w| w.starts_with("comment")).count(), 1);
        assert_eq!(got.writes.len(), 3);
    }

    #[test]
    fn a_dry_run_makes_no_station_call_and_no_write() {
        let got = run_with(issue(vec![]), vec![], "Todo", &[], true);
        assert_eq!(got.station_calls, 0);
        assert!(got.writes.is_empty());
        assert_eq!(got.end, TriageEnd::DryRun);
    }

    #[test]
    fn a_secret_in_a_question_is_redacted_before_posting() {
        let secret = "hunter2-the-secret".to_string();
        let q = format!("Please use {secret} to log in");
        let got =
            run_with(issue(vec![]), vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some(&q))))], "Todo", std::slice::from_ref(&secret), false);
        assert!(got.writes.iter().all(|w| !w.contains(&secret)), "{:?}", got.writes);
        let TriageEnd::HandedBack(reason) = &got.end else { panic!("{:?}", got.end) };
        assert!(!reason.contains(&secret));
    }

    #[test]
    fn a_secret_in_each_of_the_three_texts_is_redacted_in_the_record_and_the_result() {
        let secret = "hunter2-the-secret".to_string();
        let mut r = feasible(Flow::Code);
        r.how_to_build = format!("build with {secret}");
        r.how_to_test = format!("test with {secret}");
        r.how_to_exercise = format!("exercise with {secret}");
        let got = run_with(issue(vec![]), vec![Reply::Done(Some(r))], "Todo", std::slice::from_ref(&secret), false);
        assert!(got.writes.iter().all(|w| !w.contains(&secret)), "{:?}", got.writes);
        let TriageEnd::Feasible { texts, .. } = &got.end else { panic!("{:?}", got.end) };
        for t in [&texts.how_to_build, &texts.how_to_test, &texts.how_to_exercise] {
            assert!(!t.contains(&secret) && t.contains("[redacted]"), "{t}");
        }
    }

    #[test]
    fn long_texts_and_a_long_question_survive_whole() {
        let long = "word ".repeat(100);
        let mut r = feasible(Flow::Code);
        r.how_to_build = long.clone();
        let got = run(vec![Reply::Done(Some(r))]);
        let TriageEnd::Feasible { texts, .. } = &got.end else { panic!("{:?}", got.end) };
        assert_eq!(texts.how_to_build, long);
        assert!(got.writes[1].contains(long.trim()));
        let got = run(vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some(&long))))]);
        assert_eq!(got.end, TriageEnd::HandedBack(long.clone()));
        assert!(got.writes.last().unwrap().contains(long.trim()));
    }

    fn asked(created_at: i64, question: &str) -> Comment {
        Comment { created_at, ..comment(TRUSTED, &handed_back("triage", question)) }
    }

    #[test]
    fn an_identical_newest_hand_back_with_no_later_comment_is_not_posted_again() {
        let got = run_with(
            issue_with_labels(&["S-needs-review"], vec![asked(5, "Which page?")]),
            vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))],
            "Todo",
            &[],
            false,
        );
        assert_eq!(got.writes, ["unlabel CLM-7 S-feasible".to_string()]);
        assert_eq!(got.end, TriageEnd::HandedBack("Which page?".into()));
    }

    #[test]
    fn a_person_comment_after_the_hand_back_means_the_question_is_asked_again() {
        let reply = Comment { created_at: 9, ..comment("u-2", "the second page") };
        let got = run_with(
            issue(vec![asked(5, "Which page?"), reply]),
            vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Which page?"))))],
            "Todo",
            &[],
            false,
        );
        assert_eq!(got.writes.iter().filter(|w| w.starts_with("comment")).count(), 1);
    }

    #[test]
    fn a_different_question_or_an_uncounted_hand_back_is_posted() {
        let q = result(Verdict::NeedsReview, Flow::Code, Some("Which page?"));
        let other = run_with(issue(vec![asked(5, "Another question")]), vec![Reply::Done(Some(q.clone()))], "Todo", &[], false);
        assert_eq!(other.writes.iter().filter(|w| w.starts_with("comment")).count(), 1);
        let stranger = Comment { created_at: 5, ..comment("stranger", &handed_back("triage", "Which page?")) };
        let got = run_with(issue(vec![stranger]), vec![Reply::Done(Some(q))], "Todo", &[], false);
        assert_eq!(got.writes.iter().filter(|w| w.starts_with("comment")).count(), 1);
    }

    #[test]
    fn the_feasible_label_is_removed_first_when_the_issue_is_handed_back() {
        let got = run_with(
            issue_with_labels(&["S-feasible"], vec![]),
            vec![Reply::Done(Some(result(Verdict::NeedsSetup, Flow::Code, Some("Install it"))))],
            "Todo",
            &[],
            false,
        );
        assert_eq!(got.writes[0], "unlabel CLM-7 S-feasible");
        assert_eq!(got.writes.len(), 3);
    }

    #[test]
    fn a_write_that_fails_ends_failed_and_nothing_later_is_written() {
        let feasible_reply = || vec![Reply::Done(Some(feasible(Flow::Code)))];
        let hand_back_reply = || vec![Reply::Done(Some(result(Verdict::NeedsReview, Flow::Code, Some("Q?"))))];
        for (name, replies, steps) in [("feasible", feasible_reply as fn() -> _, 3), ("hand-back", hand_back_reply as fn() -> _, 3)] {
            for n in 0..steps {
                let got = run_full(issue(vec![]), replies(), "Todo", &[], false, Some(n));
                assert!(matches!(got.end, TriageEnd::Failed(_)), "{name} failing at {n}: {:?}", got.end);
                assert_eq!(got.writes.len(), n, "{name} failing at {n}: {:?}", got.writes);
                // The failing call is the last one tried.
                assert_eq!(got.attempts, n + 1, "{name} failing at {n}");
            }
            let ok = run_full(issue(vec![]), replies(), "Todo", &[], false, None);
            assert_eq!(ok.writes.len(), steps, "{name}");
        }
    }

    #[test]
    fn the_station_is_shown_the_issue_as_read() {
        let got = run_with(issue(vec![comment("u-2", "my reply")]), vec![Reply::Done(Some(feasible(Flow::Code)))], "Todo", &[], false);
        assert_eq!(got.seen[0].comments[0].body, "my reply");
    }

    #[test]
    fn the_planner_block_has_the_issue_the_flow_the_texts_and_the_returned_report() {
        let texts = TriageTexts { how_to_build: "BUILD".into(), how_to_test: "TEST".into(), how_to_exercise: "EXERCISE".into() };
        let i = issue(vec![comment("u-2", "my reply")]);
        let first = planner_block(&i, &texts, Flow::Tests, &[]);
        for part in ["Title: T", "my reply", "Flow: tests", "BUILD", "TEST", "EXERCISE"] {
            assert!(first.contains(part), "{part}: {first}");
        }
        assert!(!first.contains("failed checks") && !first.contains("Faults"));
    }

    #[test]
    fn the_planner_block_lists_the_repos_of_a_multi_repo_product_after_the_flow_and_only_then() {
        let texts = TriageTexts { how_to_build: "BUILD".into(), how_to_test: "TEST".into(), how_to_exercise: "EXERCISE".into() };
        let i = issue(vec![]);
        let two = ["o/site".to_string(), "o/app".to_string()];
        let multi = planner_block(&i, &texts, Flow::Code, &two);
        assert!(multi.contains("\nFlow: code\nRepos: o/site, o/app\n\nhowToBuild:"), "{multi}");
        let none = planner_block(&i, &texts, Flow::Code, &[]);
        let one = planner_block(&i, &texts, Flow::Code, &["o/site".to_string()]);
        assert_eq!(one, none);
        assert!(!none.contains("Repos:"), "{none}");
        assert_eq!(multi.replace("Repos: o/site, o/app\n", ""), none);
    }

    #[test]
    fn the_return_is_worded_for_the_failure_and_kept_apart_from_the_issue() {
        assert_eq!(planner_instructions("AGENT", Flow::Docs, None), "AGENT");
        assert_eq!(planner_instructions("AGENT", Flow::Tests, None), "AGENT");
        let code_problem = planner_instructions("AGENT", Flow::Docs, Some("- ## Where is missing"));
        assert!(code_problem.starts_with("AGENT\n\n## Returned with the failed checks"), "{code_problem}");
        assert!(code_problem.contains("reply with the whole plan again, corrected:\n- ## Where is missing"), "{code_problem}");
        assert!(!code_problem.contains("## Faults"), "{code_problem}");
    }

    #[test]
    fn a_code_plan_is_told_what_the_red_commit_can_hold() {
        let first = planner_instructions("AGENT", Flow::Code, None);
        assert!(first.starts_with("AGENT\n\n## What the red commit can hold"), "{first}");
        for rule in ["no changed line of product code", "signature", "`scripts/`", "scripts/ci/features.json"] {
            assert!(first.contains(rule), "{rule}: {first}");
        }
        for allowed in ["scripts/ci/spec-map.json", ".ftl", "dependency_guard.rs"] {
            assert!(first.contains(allowed), "{allowed}: {first}");
        }
        let again = planner_instructions("AGENT", Flow::Code, Some("- ## Where is missing"));
        assert!(again.starts_with(&first) && again.contains("## Returned with the failed checks"), "{again}");
    }

    #[test]
    fn a_code_plan_is_told_that_change_holds_only_what_the_evidence_shows() {
        let first = planner_instructions("AGENT", Flow::Code, None);
        for rule in
            ["## What the evidence can show", "needs a named test", "screenshot", "a test captures", "in `## Where`", "leave its line out of `## Change`"]
        {
            assert!(first.contains(rule), "{rule}: {first}");
        }
    }

    #[test]
    fn the_planner_is_told_what_the_judge_and_the_gates_do() {
        let first = planner_instructions("AGENT", Flow::Code, None);
        assert!(!first.contains('\\'), "a stray backslash: {first}");
        for rule in ["Every line of `## Change` needs a named test", "`## Dependencies`", "through the signature they have", "already depends on"] {
            assert!(first.contains(rule), "{rule}: {first}");
        }
    }

    #[test]
    fn a_code_plan_is_told_how_bazel_names_dependencies_and_who_changes_a_crate() {
        let first = planner_instructions("AGENT", Flow::Code, None);
        for rule in ["third_party/crates.MODULE.bazel", "`BUILD.bazel`", "`bazel/slices.bzl`", "one entry per line", "`replaced = {}`", "`data`", "`QUESTION:`"]
        {
            assert!(first.contains(rule), "{rule}: {first}");
        }
        for rule in ["both in the red commit", "`## Dependencies` names `bazel/slices.bzl`", "used by no target"] {
            assert!(first.contains(rule), "{rule}: {first}");
        }
        for gone in ["Cargo", "repin"] {
            assert!(!first.contains(gone), "{gone}: {first}");
        }
    }

    #[test]
    fn a_bad_model_answer_is_not_a_failure_but_a_failed_run_is() {
        assert_eq!(triage_reply(Err(RunErr::Failed("invalid result: `verdict` is missing".into()))), Reply::Done(None));
        assert_eq!(triage_reply(Err(RunErr::Failed("no structured result".into()))), Reply::Done(None));
        assert_eq!(triage_reply(Ok(serde_json::json!({"verdict": "maybe"}))), Reply::Done(None));
        assert_eq!(triage_reply(Err(RunErr::Failed("the Claude usage limit was reached".into()))), Reply::Failed("the Claude usage limit was reached".into()));
        assert_eq!(triage_reply(Err(RunErr::Stop(stop("Claude limit reached")))), Reply::Stop(stop("Claude limit reached")));
        let ok = serde_json::json!({"verdict":"feasible","flow":"code","howToBuild":"b","howToTest":"t","howToExercise":"e"});
        assert!(matches!(triage_reply(Ok(ok)), Reply::Done(Some(_))));
    }

    // ---- the plan side and the whole pass ----

    use std::collections::HashMap;

    use kiln_core::tracker::Candidate;

    use crate::intake::queue::WorkingIssue;
    use crate::shared::source::{BranchPrs, PrSource};

    const CODE: &str = "## Change\nOne thing.\n\n## Where\nsrc/a.rs\n\n## Slice dependencies\nNone\n\n## Tests\n- model: a.rs, a_test\n\n## Strings\nNone\n\n## Release\npatch, a fix\n\n## Out of scope\nNothing\n";
    const TESTS: &str = "## Change\nA test.\n\n## Where\ntests/a.rs\n\n## Tests\n- model: a.rs, a_test\n\n## Faults\n```json\n{ \"rust\": [{ \"file\": \"crates/x/src/a.rs\", \"functions\": [\"total\"] }] }\n```\n\n## Release\npatch\n\n## Out of scope\nNothing\n";

    fn texts() -> TriageTexts {
        TriageTexts { how_to_build: "build it".into(), how_to_test: "test it".into(), how_to_exercise: "exercise it".into() }
    }

    fn plan_ok(text: &str) -> Reply<String> {
        Reply::Done(text.to_string())
    }

    /// Answers successive reads of one issue in order; the last answer repeats.
    struct SeqReader {
        issues: RefCell<HashMap<String, VecDeque<IssueText>>>,
        reads: RefCell<Vec<String>>,
    }

    impl SeqReader {
        fn new(issues: Vec<Vec<IssueText>>) -> SeqReader {
            let map = issues.into_iter().map(|seq| (seq[0].identifier.clone(), seq.into())).collect();
            SeqReader { issues: RefCell::new(map), reads: RefCell::default() }
        }
        fn one(issue: IssueText) -> SeqReader {
            SeqReader::new(vec![vec![issue]])
        }
    }

    impl IssueReader for SeqReader {
        fn work_item(&self, id: &str) -> Result<IssueText, SourceError> {
            self.reads.borrow_mut().push(id.to_string());
            let mut all = self.issues.borrow_mut();
            let seq = all.get_mut(id).unwrap_or_else(|| panic!("an unscripted read of {id}"));
            Ok(if seq.len() > 1 { seq.pop_front().unwrap() } else { seq[0].clone() })
        }
    }

    struct FakeFaults {
        answers: RefCell<VecDeque<FaultsOutcome>>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeFaults {
        fn answering(answers: Vec<FaultsOutcome>) -> FakeFaults {
            FakeFaults { answers: RefCell::new(answers.into()), calls: RefCell::default() }
        }
    }

    impl FaultsCheck for FakeFaults {
        fn check(&self, plan: &str) -> FaultsOutcome {
            self.calls.borrow_mut().push(plan.to_string());
            self.answers.borrow_mut().pop_front().expect("an unscripted faults call")
        }
    }

    struct Planned {
        end: PlanEnd,
        writes: Vec<String>,
        planner_calls: Vec<Option<String>>,
        faults_calls: usize,
        notify_failures: Vec<String>,
    }

    fn plan_run(issue: IssueText, flow: Flow, plans: Vec<Reply<String>>, faults: Vec<FaultsOutcome>) -> Planned {
        plan_run_seq(vec![issue], flow, plans, faults)
    }

    fn plan_run_seq(issues: Vec<IssueText>, flow: Flow, plans: Vec<Reply<String>>, faults: Vec<FaultsOutcome>) -> Planned {
        plan_run_in(config(vec![]), issues, flow, plans, faults)
    }

    /// A config whose clone's repository (`o/r`) belongs to a product of the given repositories.
    fn product_config(repos: &[&str]) -> Config {
        use crate::config::{ProductConfig, ProductRepo};
        let mut cfg = config(vec![]);
        let repos = repos.iter().map(|r| ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect();
        cfg.products = vec![ProductConfig { name: "P".into(), team: "T".into(), paused_projects: vec![], repos }];
        cfg
    }

    fn plan_run_in(cfg: Config, issues: Vec<IssueText>, flow: Flow, plans: Vec<Reply<String>>, faults: Vec<FaultsOutcome>) -> Planned {
        plan_run_failing(cfg, issues, flow, plans, faults, None)
    }

    /// `plan_run_in` with the write numbered `fail_at` (from 0) failing, and every later one.
    fn plan_run_failing(
        cfg: Config,
        issues: Vec<IssueText>,
        flow: Flow,
        plans: Vec<Reply<String>>,
        faults: Vec<FaultsOutcome>,
        fail_at: Option<usize>,
    ) -> Planned {
        let trust = Trust::new([TRUSTED.to_string()]);
        let reader = SeqReader::new(vec![issues]);
        let writer = FakeWriter { fail_at, ..FakeWriter::default() };
        let stations = FakeStations::planning(plans);
        let gate = FakeFaults::answering(faults);
        let notify = crate::notify::testkit::env(&cfg, &trust, &writer);
        let env = IntakeEnv {
            notify: notify.as_ref(),
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &gate,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run: false,
        };
        let end = plan_issue(&env, "CLM-7", flow, &texts());
        let writes = writer.calls.borrow().clone();
        let planner_calls = stations.plan_calls.borrow().clone();
        let faults_calls = gate.calls.borrow().len();
        let notify_failures = crate::notify::take_failures(notify.as_ref());
        Planned { end, writes, planner_calls, faults_calls, notify_failures }
    }

    fn plan_comment(author: &str, created_at: i64) -> Comment {
        Comment { created_at, ..comment(author, &intake_text::plan(CODE)) }
    }

    #[test]
    fn a_valid_plan_is_checked_and_posted_with_the_exact_record_text() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
        assert_eq!(got.planner_calls, [None]);
        // The code flow has no `## Faults`: the gate is not run.
        assert_eq!(got.faults_calls, 0);
    }

    /// A configuration in which plans posted from `from` on wait in Plan Review for the owner, who is told.
    fn approval_config(from: i64) -> Config {
        let mut cfg = config(vec![]);
        cfg.place.plan_review = Some("Plan Review".to_string());
        cfg.plan = Ok(crate::config::PlanConfig { enabled: true, require_approval_from: Some(from) });
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        cfg
    }

    #[test]
    fn a_posted_plan_moves_the_item_to_plan_review_when_required() {
        let got = plan_run_in(approval_config(0), vec![issue(vec![])], Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.writes.len(), 4, "{:?}", got.writes);
        assert_eq!(got.writes[0], format!("comment CLM-7 {}", intake_text::plan(CODE)));
        assert_eq!(got.writes[1], "state CLM-7 Plan Review");
        assert_eq!(got.writes[2], "assign CLM-7 ada@example.com");
        assert!(got.writes[3].starts_with("mention CLM-7 ada@example.com "), "{:?}", got.writes);
    }

    #[test]
    fn before_the_switch_the_writes_are_unchanged() {
        let got = plan_run_in(approval_config(i64::MAX), vec![issue(vec![])], Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
        // No Plan Review state configured: the same, whatever the switch.
        let mut cfg = approval_config(0);
        cfg.place.plan_review = None;
        let got = plan_run_in(cfg, vec![issue(vec![])], Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
    }

    #[test]
    fn a_pass_killed_after_the_plan_leaves_the_move_to_the_implement_gate() {
        // The comment is written, the move to Plan Review fails: the failure is reported, nobody is told, and the plan stays posted
        // for the implement loop, which holds a new plan in the same way before it builds.
        let got = plan_run_failing(approval_config(0), vec![issue(vec![])], Flow::Code, vec![plan_ok(CODE)], vec![], Some(1));
        let PlanEnd::Failed(why) = &got.end else { panic!("{:?}", got.end) };
        assert!(why.contains("could not be moved to Plan Review"), "{why}");
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
        assert!(got.notify_failures.is_empty(), "{:?}", got.notify_failures);
        // The next pass finds the plan and plans nothing again.
        let again = plan_run_in(approval_config(0), vec![issue(vec![plan_comment(TRUSTED, 5)])], Flow::Code, vec![], vec![]);
        assert_eq!(again.end, PlanEnd::AlreadyPlanned);
        assert!(again.writes.is_empty(), "{:?}", again.writes);
    }

    #[test]
    fn the_tests_flow_runs_the_faults_gate_and_a_pass_is_posted() {
        let got = plan_run(issue(vec![]), Flow::Tests, vec![plan_ok(TESTS)], vec![FaultsOutcome::Passed]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.faults_calls, 1);
    }

    #[test]
    fn a_tests_plan_the_proof_cannot_cover_is_handed_back_without_the_faults_gate() {
        let browser = TESTS.replace("- model: a.rs, a_test", "- browser: tests/e2e/tests/a.spec.ts, draws (ui)");
        let markup = TESTS.replace("\"rust\"", "\"markup\"");
        for plan in [&browser, &markup] {
            let got = plan_run(issue(vec![]), Flow::Tests, vec![plan_ok(plan), plan_ok(plan)], vec![]);
            let PlanEnd::HandedBack(why) = &got.end else { panic!("{:?}", got.end) };
            assert!(why.contains("the tests flow cannot prove browser tests or markup and style faults yet: a person has to take this issue"), "{why}");
            assert_eq!(got.faults_calls, 0);
            assert_eq!(got.writes[0], "label CLM-7 S-needs-review");
        }
    }

    #[test]
    fn a_question_hands_the_issue_back_and_posts_no_plan() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![plan_ok("QUESTION: Which page?\nmore")], vec![]);
        assert_eq!(got.end, PlanEnd::HandedBack("Which page?".into()));
        assert_eq!(got.writes, ["label CLM-7 S-needs-review".to_string(), format!("comment CLM-7 {}", handed_back("plan", "Which page?"))]);
        assert_eq!(got.planner_calls.len(), 1);
    }

    #[test]
    fn a_failing_plan_returns_to_the_planner_once_with_the_problems_then_hands_back() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![plan_ok("## Change\nonly\n"), plan_ok("## Change\nstill only\n")], vec![]);
        assert_eq!(got.planner_calls.len(), 2);
        assert_eq!(got.planner_calls[0], None);
        let returned = got.planner_calls[1].as_deref().expect("the second call carries the problems");
        assert!(returned.contains("## Where is missing"), "{returned}");
        let PlanEnd::HandedBack(why) = &got.end else { panic!("{:?}", got.end) };
        assert!(why.contains("## Where is missing"), "{why}");
        assert!(got.writes.iter().all(|w| !w.contains("**Factory \u{b7} plan**")), "{:?}", got.writes);
        assert_eq!(got.writes[0], "label CLM-7 S-needs-review");
    }

    fn multi(plans: Vec<Reply<String>>) -> Planned {
        plan_run_in(product_config(&["o/r", "o/site"]), vec![issue(vec![])], Flow::Code, plans, vec![])
    }

    #[test]
    fn a_multi_repo_plan_with_a_repo_line_is_posted() {
        let plan = format!("Repo: O/SITE\n{CODE}");
        let got = multi(vec![plan_ok(&plan)]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.planner_calls.len(), 1);
    }

    #[test]
    fn planner_reply_without_repo_line_goes_back_once() {
        let got = multi(vec![plan_ok(CODE), plan_ok(&format!("Repo: o/site\n{CODE}"))]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.planner_calls.len(), 2);
        assert!(got.planner_calls[1].as_deref().unwrap().contains("Repo:"), "{:?}", got.planner_calls);
        // Twice without it: handed back.
        let got = multi(vec![plan_ok(CODE), plan_ok(CODE)]);
        assert!(matches!(got.end, PlanEnd::HandedBack(_)), "{:?}", got.end);
    }

    #[test]
    fn foreign_repo_hands_back_after_second_failure() {
        let bad = format!("Repo: x/y\n{CODE}");
        let got = multi(vec![plan_ok(&bad), plan_ok(&bad)]);
        assert_eq!(got.planner_calls.len(), 2);
        let PlanEnd::HandedBack(why) = &got.end else { panic!("{:?}", got.end) };
        assert!(why.contains("the plan names x/y, which is not one of: o/r, o/site"), "{why}");
        assert!(got.writes.iter().all(|w| !w.contains("**Factory \u{b7} plan**")), "{:?}", got.writes);
    }

    fn multi_in(flow: Flow, plan: &str, faults: Vec<FaultsOutcome>) -> Planned {
        plan_run_in(product_config(&["o/r", "o/site"]), vec![issue(vec![])], flow, vec![plan_ok(plan)], faults)
    }

    #[test]
    fn a_tests_flow_plan_for_a_secondary_repo_is_handed_back_without_the_faults_gate() {
        let plan = format!("Repo: o/site\n{TESTS}");
        let got = multi_in(Flow::Tests, &plan, vec![]);
        let text = "tests-flow plans for a secondary repository are not supported yet";
        assert_eq!(got.end, PlanEnd::HandedBack(text.into()));
        assert_eq!(got.faults_calls, 0);
        assert_eq!(got.planner_calls.len(), 1, "retrying cannot help");
        assert_eq!(got.writes, ["label CLM-7 S-needs-review".to_string(), format!("comment CLM-7 {}", handed_back("plan", text))]);
    }

    #[test]
    fn a_tests_flow_plan_for_the_primary_still_runs_the_faults_gate() {
        let plan = format!("Repo: O/R\n{TESTS}");
        let got = multi_in(Flow::Tests, &plan, vec![FaultsOutcome::Passed]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.faults_calls, 1);
    }

    #[test]
    fn code_and_docs_flow_plans_for_a_secondary_repo_are_unaffected() {
        const DOCS: &str = "## Change\nA page.\n\n## Where\n- website/docs/a.md and website/i18n/fr-CA/docusaurus-plugin-content-docs/current/a.md\n\n## Facts\n- It is so: src/a.rs\n\n## Translation\nNothing new\n\n## Out of scope\nNothing\n";
        for (flow, body) in [(Flow::Code, CODE), (Flow::Docs, DOCS)] {
            let got = multi_in(flow, &format!("Repo: o/site\n{body}"), vec![]);
            assert_eq!(got.end, PlanEnd::Posted, "{flow:?}");
            assert_eq!(got.faults_calls, 0);
        }
    }

    #[test]
    fn a_single_repo_product_ignores_the_repo_line() {
        let plan = format!("Repo: x/y\n{CODE}");
        let got = plan_run_in(product_config(&["o/r"]), vec![issue(vec![])], Flow::Code, vec![plan_ok(&plan)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.planner_calls.len(), 1);
    }

    #[test]
    fn a_failing_first_plan_and_a_good_second_one_is_posted() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![plan_ok("nope"), plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.planner_calls.len(), 2);
        assert_eq!(got.writes, [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
    }

    #[test]
    fn a_faults_failure_uses_the_same_single_return() {
        // Headings fail first, then the faults gate fails on the return: handed back, the planner asked twice.
        let got = plan_run(
            issue(vec![]),
            Flow::Tests,
            vec![plan_ok("## Change\nonly\n"), plan_ok(TESTS)],
            vec![FaultsOutcome::Failed("FAIL: nothing is faulted".into())],
        );
        assert_eq!(got.planner_calls.len(), 2);
        assert_eq!(got.faults_calls, 1);
        let PlanEnd::HandedBack(why) = &got.end else { panic!("{:?}", got.end) };
        assert!(why.contains("FAIL: nothing is faulted"), "{why}");
        // And a faults failure on the first plan is the one return.
        let got =
            plan_run(issue(vec![]), Flow::Tests, vec![plan_ok(TESTS), plan_ok(TESTS)], vec![FaultsOutcome::Failed("FAIL: one".into()), FaultsOutcome::Passed]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert!(got.planner_calls[1].as_deref().unwrap().contains("FAIL: one"));
    }

    #[test]
    fn a_missing_cargo_mutants_hands_back_with_needs_setup_and_the_command_and_does_not_return() {
        let got = plan_run(issue(vec![]), Flow::Tests, vec![plan_ok(TESTS)], vec![FaultsOutcome::NeedsSetup("cargo install cargo-mutants --locked".into())]);
        assert_eq!(got.planner_calls.len(), 1);
        let PlanEnd::HandedBack(why) = &got.end else { panic!("{:?}", got.end) };
        assert!(why.contains("cargo install cargo-mutants --locked"), "{why}");
        assert_eq!(got.writes[0], "label CLM-7 S-needs-setup");
        assert!(got.writes[1].contains("cargo install cargo-mutants --locked"));
        assert_eq!(got.writes.len(), 2);
    }

    #[test]
    fn an_unavailable_gate_writes_nothing_and_is_reported() {
        let got = plan_run(issue(vec![]), Flow::Tests, vec![plan_ok(TESTS)], vec![FaultsOutcome::Unavailable("the faults gate timed out".into())]);
        assert_eq!(got.end, PlanEnd::Failed("the faults gate timed out".into()));
        assert!(got.writes.is_empty());
        assert_eq!(got.planner_calls.len(), 1);
    }

    #[test]
    fn a_faults_check_that_never_can_run_goes_to_a_person_at_the_third_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let (cfg, trust) = (config(vec![]), Trust::new([TRUSTED.to_string()]));
        let plan = |answer: FaultsOutcome, stopping: bool| {
            let (reader, writer) = (SeqReader::new(vec![vec![issue(vec![])]]), FakeWriter::default());
            let (stations, gate) = (FakeStations::planning(vec![plan_ok(TESTS)]), FakeFaults::answering(vec![answer]));
            let env = IntakeEnv {
                notify: None,
                cfg: &cfg,
                trust: &trust,
                issues: &reader,
                writer: &writer,
                stations: &stations,
                faults: &gate,
                rounds: Some(&store),
                interrupted: &|| stopping,
                secrets: &[],
                dry_run: false,
            };
            let end = plan_issue(&env, "CLM-7", Flow::Tests, &texts());
            (end, writer.calls.borrow().clone())
        };
        let down = || FaultsOutcome::Unavailable("the faults gate could not be run".into());
        let failed = PlanEnd::Failed("the faults gate could not be run".into());
        assert_eq!(plan(down(), false), (failed.clone(), vec![]));
        // Kiln's own stop is not the check's fault, and is not counted.
        assert_eq!(plan(down(), true), (failed.clone(), vec![]));
        assert_eq!(plan(down(), false), (failed.clone(), vec![]));
        let (end, writes) = plan(down(), false);
        let PlanEnd::HandedBack(why) = &end else { panic!("{end:?}") };
        assert!(why.contains("3 times") && why.contains("could not be run"), "{why}");
        assert_eq!((writes.len(), writes[0].as_str()), (2, "label CLM-7 S-needs-review"));
        // The count starts again after a person's turn, and after a plan is posted.
        assert_eq!(plan(down(), false).0, failed);
        assert_eq!(plan(FaultsOutcome::Passed, false).0, PlanEnd::Posted);
        assert_eq!(plan(down(), false).0, failed);
        assert_eq!(plan(down(), false).0, failed);
    }

    #[test]
    fn a_planner_over_its_budget_hands_the_issue_back_with_the_reason_budget() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![Reply::Failed("REFUSED budget: CLM-7 has spent 1200 tokens, and its cap is 1000".into())], vec![]);
        let PlanEnd::HandedBack(text) = &got.end else { panic!("{:?}", got.end) };
        assert!(text.starts_with("budget\n\n") && text.contains("1200 tokens"), "{text}");
        assert_eq!(got.writes, ["label CLM-7 S-needs-review".to_string(), format!("comment CLM-7 {}", handed_back("plan", text))]);
        // Not on the planner's second ask only: the same on a return with the problems.
        let got = plan_run(
            issue(vec![]),
            Flow::Code,
            vec![plan_ok("nope"), Reply::Failed("REFUSED budget: CLM-7 has spent 1200 tokens, and its cap is 1000".into())],
            vec![],
        );
        assert!(matches!(got.end, PlanEnd::HandedBack(_)), "{:?}", got.end);
        // An unreadable count is an ordinary failure.
        let got = plan_run(issue(vec![]), Flow::Code, vec![Reply::Failed("REFUSED budget unreadable: x".into())], vec![]);
        assert_eq!(got.end, PlanEnd::Failed("REFUSED budget unreadable: x".into()));
        assert!(got.writes.is_empty());
    }

    #[test]
    fn a_planner_run_failure_writes_nothing() {
        let got = plan_run(issue(vec![]), Flow::Code, vec![Reply::Failed("the Claude usage limit was reached".into())], vec![]);
        assert_eq!(got.end, PlanEnd::Failed("the Claude usage limit was reached".into()));
        assert!(got.writes.is_empty());
        // Also on the return.
        let got = plan_run(issue(vec![]), Flow::Code, vec![plan_ok("nope"), Reply::Failed("boom".into())], vec![]);
        assert_eq!(got.end, PlanEnd::Failed("boom".into()));
        assert!(got.writes.is_empty());
    }

    #[test]
    fn a_plan_already_posted_by_a_counting_author_is_not_posted_again() {
        // The plan appears while the planner runs: the second read has it.
        let got = plan_run_seq(vec![issue(vec![]), issue(vec![plan_comment(TRUSTED, 5)])], Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::AlreadyPlanned);
        assert!(got.writes.is_empty(), "{:?}", got.writes);
    }

    #[test]
    fn an_issue_that_is_already_planned_does_not_run_the_planner() {
        let got = plan_run(issue(vec![plan_comment(TRUSTED, 5)]), Flow::Code, vec![], vec![]);
        assert_eq!(got.end, PlanEnd::AlreadyPlanned);
        assert!(got.planner_calls.is_empty() && got.writes.is_empty());
    }

    #[test]
    fn a_plan_that_appeared_meanwhile_is_reported_as_already_planned_not_posted() {
        // Reads of CLM-1: the plan pass's, plan_issue's first read, then post_plan's, which has a plan.
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let planned = named(1, &["S-feasible"], vec![feasible_record(Flow::Code), plan_comment(TRUSTED, 50)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![recorded.clone(), recorded, planned]], vec![plan_ok(CODE)], IntakeOpts::default());
        assert_eq!(got.report.planned, 0, "{:?}", got.report);
        assert!(got.report.lines.iter().any(|l| l.contains("already planned") && !l.contains("plan posted")), "{:?}", got.report.lines);
        assert!(!got.writes.iter().any(|w| w.contains("**Factory \u{b7} plan**")), "{:?}", got.writes);
    }

    // A Claude login problem or limit stops the pass.

    fn stop(phrase: &'static str) -> Stop {
        Stop { phrase, detail: "the Claude usage limit was reached".into() }
    }

    #[test]
    fn a_claude_limit_while_triaging_stops_the_pass_and_writes_nothing() {
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &[]), cand(2, "Todo", &[])]]);
        let got = pass(q, vec![vec![named(1, &[], vec![])], vec![named(2, &[], vec![])]], vec![Reply::Stop(stop("Claude limit reached"))], vec![], false);
        assert_eq!(got.report.stopped.as_deref(), Some("Claude limit reached"));
        assert_eq!(got.report.errors.len(), 1, "{:?}", got.report.errors);
        assert!(got.report.errors[0].contains("CLM-1") && got.report.errors[0].contains("usage limit"));
        // The second issue is never tried, and nothing was written.
        assert_eq!(got.calls, ["triage"]);
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert!(!render_report(&got.report, false).1);
    }

    #[test]
    fn a_claude_login_failure_while_planning_stops_before_the_next_issue() {
        let recorded = |n| named(n, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"]), working_issue(2, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![recorded(1)], vec![recorded(2)]], vec![Reply::Stop(stop("Claude login failed"))], IntakeOpts::default());
        assert_eq!(got.report.stopped.as_deref(), Some("Claude login failed"));
        assert_eq!(got.calls, ["plan"]);
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert!(!render_plan_report(&got.report, false).1);
    }

    #[test]
    fn a_failed_run_that_is_not_a_login_or_limit_does_not_stop_the_pass() {
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &[]), cand(2, "Todo", &[])]]);
        let got = pass(
            q,
            vec![vec![named(1, &[], vec![])], vec![named(2, &[], vec![])]],
            vec![Reply::Failed("timed out".into()), Reply::Failed("timed out".into())],
            vec![],
            false,
        );
        assert_eq!(got.report.stopped, None);
        assert_eq!(got.report.errors.len(), 2);
    }

    #[test]
    fn a_plan_comment_from_an_author_that_does_not_count_is_planned_over() {
        let got = plan_run(issue(vec![plan_comment("stranger", 5)]), Flow::Code, vec![plan_ok(CODE)], vec![]);
        assert_eq!(got.end, PlanEnd::Posted);
        assert_eq!(got.writes.len(), 1);
    }

    #[test]
    fn a_secret_in_a_plan_or_a_question_is_redacted_before_it_is_written() {
        let secret = "hunter2-the-secret".to_string();
        let cfg = config(vec![]);
        let trust = Trust::new([TRUSTED.to_string()]);
        for reply in [format!("QUESTION: use {secret}?"), CODE.replace("One thing.", &format!("Use {secret}."))] {
            let reader = SeqReader::one(issue(vec![]));
            let writer = FakeWriter::default();
            let stations = FakeStations::planning(vec![plan_ok(&reply)]);
            let secrets = [secret.clone()];
            let env = IntakeEnv {
                notify: None,
                cfg: &cfg,
                trust: &trust,
                issues: &reader,
                writer: &writer,
                stations: &stations,
                faults: &NoFaults,
                rounds: None,
                interrupted: &|| false,
                secrets: &secrets,
                dry_run: false,
            };
            plan_issue(&env, "CLM-7", Flow::Code, &texts());
            let writes = writer.calls.borrow().clone();
            assert!(!writes.is_empty() && writes.iter().all(|w| !w.contains(&secret)), "{writes:?}");
        }
    }

    // The plan's hand-back is posted once.

    fn plan_question(created_at: i64) -> Comment {
        Comment { created_at, ..comment(TRUSTED, &handed_back("plan", "Which page?")) }
    }

    fn ask_again(issue: IssueText) -> Planned {
        plan_run(issue, Flow::Code, vec![plan_ok("QUESTION: Which page?")], vec![])
    }

    #[test]
    fn a_plan_hand_back_already_posted_and_unanswered_is_not_posted_again() {
        let got = ask_again(issue_with_labels(&["S-needs-review"], vec![plan_question(5)]));
        assert_eq!(got.end, PlanEnd::HandedBack("Which page?".into()));
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        // A hand-back of another station does not count as this one.
        let triage_ask = Comment { created_at: 5, ..comment(TRUSTED, &handed_back("triage", "Which page?")) };
        let got = ask_again(issue_with_labels(&["S-needs-review"], vec![triage_ask]));
        assert_eq!(got.writes.len(), 1);
    }

    #[test]
    fn a_comment_after_the_plan_hand_back_makes_it_ask_again() {
        for author in ["u-2", TRUSTED] {
            let later = Comment { created_at: 9, ..comment(author, "the second page") };
            let got = ask_again(issue_with_labels(&["S-needs-review"], vec![plan_question(5), later]));
            assert_eq!(got.writes, [format!("comment CLM-7 {}", handed_back("plan", "Which page?"))]);
        }
    }

    #[test]
    fn the_label_is_still_added_when_the_plan_hand_back_comment_is_skipped() {
        let got = ask_again(issue(vec![plan_question(5)]));
        assert_eq!(got.writes, ["label CLM-7 S-needs-review".to_string()]);
        // The feasible label is never removed by a plan's hand-back.
        let got = ask_again(issue_with_labels(&["S-feasible"], vec![]));
        assert!(got.writes.iter().all(|w| !w.starts_with("unlabel")), "{:?}", got.writes);
    }

    #[test]
    fn a_secret_in_a_faults_report_a_setup_command_or_the_problems_is_redacted_in_the_hand_back() {
        let secret = "hunter2-the-secret".to_string();
        let cfg = config(vec![]);
        let trust = Trust::new([TRUSTED.to_string()]);
        let leaky = format!("{CODE}\n## {secret}\nx\n");
        let cases: Vec<(Flow, Vec<Reply<String>>, Vec<FaultsOutcome>)> = vec![
            (
                Flow::Tests,
                vec![plan_ok(TESTS), plan_ok(TESTS)],
                vec![FaultsOutcome::Failed(format!("FAIL {secret}")), FaultsOutcome::Failed(format!("FAIL {secret}"))],
            ),
            (Flow::Tests, vec![plan_ok(TESTS)], vec![FaultsOutcome::NeedsSetup(format!("cargo install --token {secret}"))]),
            (Flow::Code, vec![plan_ok(&leaky), plan_ok(&leaky)], vec![]),
        ];
        for (flow, plans, faults) in cases {
            let reader = SeqReader::one(issue(vec![]));
            let writer = FakeWriter::default();
            let stations = FakeStations::planning(plans);
            let gate = FakeFaults::answering(faults);
            let secrets = [secret.clone()];
            let env = IntakeEnv {
                notify: None,
                cfg: &cfg,
                trust: &trust,
                issues: &reader,
                writer: &writer,
                stations: &stations,
                faults: &gate,
                rounds: None,
                interrupted: &|| false,
                secrets: &secrets,
                dry_run: false,
            };
            let end = plan_issue(&env, "CLM-7", flow, &texts());
            let PlanEnd::HandedBack(text) = &end else { panic!("{end:?}") };
            assert!(!text.contains(&secret) && text.contains("[redacted]"), "{text}");
            let writes = writer.calls.borrow().clone();
            assert!(writes.len() == 2 && writes.iter().all(|w| !w.contains(&secret)), "{writes:?}");
        }
    }

    // The pass.

    /// The queue's facts: one scripted answer per ask of the intake state's candidates (the last repeats).
    struct FakeQueue {
        intake: RefCell<VecDeque<Vec<Candidate>>>,
        by_state: HashMap<String, Vec<Candidate>>,
        working: Vec<WorkingIssue>,
        asks: RefCell<usize>,
    }

    impl FakeQueue {
        fn new(rounds: Vec<Vec<Candidate>>) -> FakeQueue {
            FakeQueue { intake: RefCell::new(rounds.into()), by_state: HashMap::new(), working: vec![], asks: RefCell::new(0) }
        }
    }

    impl QueueSource for FakeQueue {
        fn candidates(&self, _: &str, state: &str) -> Result<Vec<Candidate>, SourceError> {
            if state == "Todo" {
                *self.asks.borrow_mut() += 1;
                let mut rounds = self.intake.borrow_mut();
                return Ok(if rounds.len() > 1 { rounds.pop_front().unwrap() } else { rounds.front().cloned().unwrap_or_default() });
            }
            Ok(self.by_state.get(state).cloned().unwrap_or_default())
        }
        fn working_items(&self, _: &str, _: &str) -> Result<Vec<WorkingIssue>, SourceError> {
            Ok(self.working.clone())
        }
    }

    struct NoPrs;

    impl PrSource for NoPrs {
        fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
            Ok(BranchPrs { pr: None, merged: false })
        }
    }

    impl OpenPrs for NoPrs {
        fn open_factory_prs(&self) -> Result<u32, SourceError> {
            Ok(0)
        }
    }

    impl TakenElsewhere for NoPrs {
        fn has_work(&self, _: &str, _: &str) -> Result<bool, SourceError> {
            Ok(false)
        }
    }

    fn cand(n: u32, status: &str, labels: &[&str]) -> Candidate {
        Candidate {
            identifier: format!("CLM-{n}"),
            title: format!("title {n}"),
            branch: format!("alex/clm-{n}"),
            status: status.into(),
            priority: 2,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            project_id: None,
            created_at: i64::from(n),
            has_sub_issues: false,
            open_blockers: vec![],
            unreadable_blocker: false,
        }
    }

    fn named(n: u32, labels: &[&str], comments: Vec<Comment>) -> IssueText {
        IssueText { identifier: format!("CLM-{n}"), title: format!("title {n}"), labels: labels.iter().map(|l| l.to_string()).collect(), ..issue(comments) }
    }

    fn feasible_record(flow: Flow) -> Comment {
        Comment { created_at: 10, ..comment(TRUSTED, &intake_text::triage_feasible(flow, "Todo", &feasible(flow))) }
    }

    struct Pass {
        report: IntakeReport,
        writes: Vec<String>,
        calls: Vec<String>,
        queue_asks: usize,
        /// The issues read from Linear, in order.
        reads: Vec<String>,
    }

    fn pass(queue: FakeQueue, issues: Vec<Vec<IssueText>>, triage: Vec<Reply<Option<TriageResult>>>, plans: Vec<Reply<String>>, dry_run: bool) -> Pass {
        pass_in(vec![crate::shared::testutil::project("p", false)], queue, issues, triage, plans, dry_run)
    }

    fn pass_in(
        projects: Vec<crate::config::ProjectConfig>,
        queue: FakeQueue,
        issues: Vec<Vec<IssueText>>,
        triage: Vec<Reply<Option<TriageResult>>>,
        plans: Vec<Reply<String>>,
        dry_run: bool,
    ) -> Pass {
        pass_with(projects, queue, issues, triage, plans, IntakeOpts { dry_run, ..Default::default() })
    }

    fn pass_with(
        projects: Vec<crate::config::ProjectConfig>,
        queue: FakeQueue,
        issues: Vec<Vec<IssueText>>,
        triage: Vec<Reply<Option<TriageResult>>>,
        plans: Vec<Reply<String>>,
        opts: IntakeOpts,
    ) -> Pass {
        let dry_run = opts.dry_run;
        let mut cfg = config(projects);
        cfg.caps_in_flight = 5;
        let trust = Trust::new([TRUSTED.to_string()]);
        let reader = SeqReader::new(issues);
        let writer = FakeWriter::default();
        let stations = FakeStations { plans: RefCell::new(plans.into()), ..FakeStations::new(triage) };
        let env = IntakeEnv {
            notify: None,
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run,
        };
        let src = IntakeSources { queue: &queue, prs: &NoPrs, open: &NoPrs, elsewhere: &NoPrs };
        let report = intake_once(&env, &src, &opts);
        let writes = writer.calls.borrow().clone();
        let calls = stations.calls.borrow().clone();
        let queue_asks = *queue.asks.borrow();
        let reads = reader.reads.borrow().clone();
        Pass { report, writes, calls, queue_asks, reads }
    }

    /// A plan pass over `queue`'s working items, with the reads and planner replies scripted.
    fn plan_pass(queue: FakeQueue, issues: Vec<Vec<IssueText>>, plans: Vec<Reply<String>>, opts: IntakeOpts) -> Pass {
        let mut cfg = config(vec![crate::shared::testutil::project("p", false)]);
        cfg.caps_in_flight = 5;
        plan_pass_with(cfg, &FakeHistory::default(), queue, issues, plans, opts)
    }

    /// The history of each work item, as scripted; an item with none has an empty history. `asked` lists the reads.
    #[derive(Default)]
    struct FakeHistory {
        by_item: HashMap<String, Result<Vec<kiln_core::history::HistoryEvent>, u16>>,
        asked: RefCell<Vec<String>>,
    }

    impl WorkItemHistory for FakeHistory {
        fn history(&self, id: &str) -> Result<Vec<kiln_core::history::HistoryEvent>, SourceError> {
            self.asked.borrow_mut().push(id.to_string());
            match self.by_item.get(id) {
                Some(Ok(events)) => Ok(events.clone()),
                Some(Err(status)) => Err(SourceError::Status(*status)),
                None => Ok(vec![]),
            }
        }
    }

    fn plan_pass_with(cfg: Config, history: &FakeHistory, queue: FakeQueue, issues: Vec<Vec<IssueText>>, plans: Vec<Reply<String>>, opts: IntakeOpts) -> Pass {
        let trust = Trust::new([TRUSTED.to_string()]);
        let reader = SeqReader::new(issues);
        let writer = FakeWriter::default();
        let stations = FakeStations::planning(plans);
        let env = IntakeEnv {
            notify: None,
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run: opts.dry_run,
        };
        let report = plan_once(&env, &queue, history, &opts);
        let writes = writer.calls.borrow().clone();
        let calls = stations.calls.borrow().clone();
        let queue_asks = *queue.asks.borrow();
        let reads = reader.reads.borrow().clone();
        Pass { report, writes, calls, queue_asks, reads }
    }

    fn working_issue(n: u32, labels: &[&str]) -> WorkingIssue {
        WorkingIssue {
            identifier: format!("CLM-{n}"),
            branch: format!("alex/clm-{n}"),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            project_id: None,
            has_sub_issues: false,
        }
    }

    /// `c` as an issue of the Linear project `id`.
    fn in_project(c: Candidate, id: &str) -> Candidate {
        Candidate { project_id: Some(id.to_string()), ..c }
    }

    fn two_projects() -> Vec<crate::config::ProjectConfig> {
        vec![crate::shared::testutil::project("p1", false), crate::shared::testutil::project("p2", false)]
    }

    fn mentions(writes: &[String], id: &str) -> bool {
        writes.iter().any(|w| w.contains(id))
    }

    #[test]
    fn intake_restricted_to_one_issue_triages_only_that_issue() {
        // CLM-1 is owned (feasible, no plan yet) and CLM-2 and CLM-3 wait in Todo: only CLM-3 is worked, in either case.
        let owned = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let mut q = FakeQueue::new(vec![vec![in_project(cand(2, "Todo", &[]), "p1"), in_project(cand(3, "Todo", &[]), "p1")]]);
        q.working = vec![WorkingIssue { project_id: Some("p1".into()), ..working_issue(1, &["S-feasible"]) }];
        let opts = IntakeOpts { issue: Some("clm-3".into()), ..Default::default() };
        let got = pass_with(
            two_projects(),
            q,
            vec![vec![owned], vec![named(2, &[], vec![])], vec![named(3, &[], vec![])]],
            vec![Reply::Done(Some(feasible(Flow::Code)))],
            vec![plan_ok(CODE)],
            opts,
        );
        assert_eq!((got.report.taken, got.report.planned, got.report.handed_back), (1, 0, 0), "{:?}", got.report);
        assert!(got.report.errors.is_empty(), "{:?}", got.report.errors);
        assert_eq!(got.writes.len(), 3, "{:?}", got.writes);
        assert!(got.writes.iter().all(|w| w.contains("CLM-3")), "{:?}", got.writes);
        assert_eq!(got.reads.iter().filter(|r| *r != "CLM-3").count(), 0, "no other issue was read: {:?}", got.reads);
        assert_eq!(got.calls, ["triage"]);
    }

    #[test]
    fn intake_restricted_to_a_project_ignores_the_other_project() {
        // Four issues of p1 are in flight: the room is the whole loop's (5 - 4 = 1), whatever the restriction.
        let mut q = FakeQueue::new(vec![vec![
            in_project(cand(5, "Todo", &[]), "p1"),
            in_project(cand(6, "Todo", &[]), "p2"),
            in_project(cand(7, "Todo", &[]), "p2"),
            cand(8, "Todo", &[]),
        ]]);
        q.working = (1..=4).map(|n| WorkingIssue { project_id: Some("p1".into()), ..working_issue(n, &[]) }).collect();
        let opts = IntakeOpts { project: Some("p2".into()), ..Default::default() };
        let got = pass_with(
            two_projects(),
            q,
            // The four working issues of p1 are not resumed: reading one would panic (unscripted).
            vec![vec![named(6, &[], vec![])], vec![named(7, &[], vec![])]],
            vec![Reply::Done(Some(feasible(Flow::Code)))],
            vec![plan_ok(CODE)],
            opts,
        );
        assert_eq!((got.report.taken, got.report.planned), (1, 0), "{:?}", got.report);
        assert_eq!(got.report.room, "room for 1", "the in-flight issues of the other project still count");
        assert!(got.writes.iter().all(|w| w.contains("CLM-6")), "{:?}", got.writes);
        assert!(got.reads.iter().all(|r| r == "CLM-6"), "only the one issue was read: {:?}", got.reads);
        assert!(!mentions(&got.writes, "CLM-5") && !mentions(&got.writes, "CLM-8"));
    }

    #[test]
    fn an_unknown_issue_key_is_a_no_op_not_an_error() {
        let mut q = FakeQueue::new(vec![vec![in_project(cand(2, "Todo", &[]), "p1")]]);
        q.working = vec![WorkingIssue { project_id: Some("p1".into()), ..working_issue(1, &["S-feasible"]) }];
        let opts = IntakeOpts { issue: Some("NOPE-99".into()), ..Default::default() };
        let got = pass_with(two_projects(), q, vec![], vec![], vec![], opts);
        assert!(got.report.errors.is_empty(), "{:?}", got.report);
        assert_eq!((got.report.taken, got.report.planned, got.report.handed_back), (0, 0, 0));
        assert!(got.writes.is_empty() && got.calls.is_empty() && got.reads.is_empty());
        assert!(!crate::loops::work::intake_changed(&got.report, false));
        let (text, ok) = render_report(&got.report, false);
        assert!(ok && text.contains("idle"), "{text}");
        // The same for a project that is not configured.
        let q = FakeQueue::new(vec![vec![in_project(cand(2, "Todo", &[]), "p1")]]);
        let got = pass_with(two_projects(), q, vec![], vec![], vec![], IntakeOpts { project: Some("ghost".into()), ..Default::default() });
        assert!(got.report.errors.is_empty() && got.report.taken == 0 && got.writes.is_empty(), "{:?}", got.report);
    }

    #[test]
    fn unrestricted_pass_is_unchanged() {
        // The scenario of `a_new_issue_is_triaged_and_left_for_the_plan_loop` with every candidate carrying a project, and the same
        // pass with the default restriction written out: the same report and the same writes.
        let run = |opts: IntakeOpts| {
            pass_with(
                two_projects(),
                FakeQueue::new(vec![vec![in_project(cand(1, "Todo", &[]), "p2")]]),
                vec![vec![named(1, &[], vec![])]],
                vec![Reply::Done(Some(feasible(Flow::Code)))],
                vec![plan_ok(CODE)],
                opts,
            )
        };
        let plain = pass(
            FakeQueue::new(vec![vec![cand(1, "Todo", &[])]]),
            vec![vec![named(1, &[], vec![])]],
            vec![Reply::Done(Some(feasible(Flow::Code)))],
            vec![plan_ok(CODE)],
            false,
        );
        let got = run(IntakeOpts::default());
        assert_eq!(got.report, plain.report);
        assert_eq!(got.writes, plain.writes);
        assert_eq!(got.calls, plain.calls);
        // A candidate in no project at all is still taken, as before.
        assert_eq!(plain.report.taken, 1);
    }

    #[test]
    fn a_new_issue_is_triaged_and_left_for_the_plan_loop() {
        let got = pass(
            FakeQueue::new(vec![vec![cand(1, "Todo", &[])]]),
            vec![vec![named(1, &[], vec![])]],
            vec![Reply::Done(Some(feasible(Flow::Code)))],
            vec![plan_ok(CODE)],
            false,
        );
        assert_eq!((got.report.taken, got.report.planned, got.report.handed_back), (1, 0, 0));
        assert!(got.report.errors.is_empty(), "{:?}", got.report.errors);
        assert_eq!(got.writes.len(), 3, "{:?}", got.writes);
        assert_eq!(got.writes[0], "label CLM-1 S-feasible");
        assert!(got.writes[1].starts_with("comment CLM-1 **Factory \u{b7} triage: feasible**"), "{}", got.writes[1]);
        assert_eq!(got.writes[2], "state CLM-1 In Progress");
        assert_eq!(got.calls, ["triage"], "intake never runs the planner");
        assert_eq!(got.report.lines, ["CLM-1 title 1: feasible, waits for the plan loop"]);
    }

    #[test]
    fn no_project_or_two_teams_is_an_error_and_nothing_is_asked_or_written() {
        use crate::shared::testutil::project_in;
        for (projects, wanted) in [
            (vec![], "the projects name 0 (teams: none)"),
            (vec![project_in("a", "Cityloom"), project_in("b", "Other")], "the projects name 2 (teams: Cityloom, Other)"),
        ] {
            let q = FakeQueue::new(vec![vec![cand(1, "Todo", &[])]]);
            let got = pass_in(projects, q, vec![], vec![], vec![], false);
            assert_eq!(got.report.errors.len(), 1, "{:?}", got.report);
            assert!(got.report.errors[0].contains("intake reads one Linear team") && got.report.errors[0].contains(wanted), "{:?}", got.report.errors);
            assert_eq!(got.queue_asks, 0);
            assert!(got.writes.is_empty() && got.calls.is_empty());
            assert!(!render_report(&got.report, false).1);
        }
        // Two projects of one team are fine.
        let q = FakeQueue::new(vec![vec![]]);
        let got = pass_in(vec![project_in("a", "Cityloom"), project_in("b", "Cityloom")], q, vec![], vec![], vec![], false);
        assert!(got.report.errors.is_empty(), "{:?}", got.report);
    }

    #[test]
    fn a_pass_killed_after_the_label_resumes_by_triaging_again() {
        // In Todo with the feasible label and no record.
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &["S-feasible"])]]);
        let labelled = named(1, &["S-feasible"], vec![]);
        let got = pass(q, vec![vec![labelled.clone(), labelled.clone(), labelled]], vec![Reply::Done(Some(feasible(Flow::Code)))], vec![plan_ok(CODE)], false);
        assert_eq!(got.calls, ["triage"]);
        // The label is there already: the record and the move are written, and the label is not added again.
        assert_eq!(got.writes.len(), 2, "{:?}", got.writes);
        assert!(got.writes[0].starts_with("comment CLM-1 **Factory \u{b7} triage: feasible**"));
        assert_eq!(got.writes[1], "state CLM-1 In Progress");
        assert_eq!((got.report.taken, got.report.planned), (0, 0));
    }

    #[test]
    fn a_pass_killed_after_the_record_resumes_with_the_state_move_only() {
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &["S-feasible"])]]);
        let got = pass(q, vec![vec![recorded]], vec![], vec![], false);
        assert!(got.calls.is_empty(), "{:?}", got.calls);
        assert_eq!(got.writes, ["state CLM-1 In Progress"]);
    }

    #[test]
    fn a_working_issue_with_a_record_and_no_plan_is_left_to_the_plan_loop() {
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Docs)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = pass(q, vec![vec![recorded]], vec![], vec![], false);
        assert!(got.writes.is_empty() && got.calls.is_empty(), "{:?} {:?}", got.writes, got.calls);
        assert!(got.report.lines.is_empty(), "{:?}", got.report.lines);
    }

    // The plan pass.

    const DOCS: &str = "## Change\nA page.\n\n## Where\n- website/docs/a.md and website/i18n/fr-CA/docusaurus-plugin-content-docs/current/a.md\n\n## Facts\n- It is so: src/a.rs\n\n## Translation\nNothing new\n\n## Out of scope\nNothing\n";

    #[test]
    fn the_plan_pass_plans_a_working_issue_with_a_record_and_no_plan() {
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Docs)]);
        let mut q = FakeQueue::new(vec![vec![cand(2, "Todo", &[])]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![recorded]], vec![plan_ok(DOCS)], IntakeOpts::default());
        assert_eq!(got.writes.len(), 1, "{:?}", got.writes);
        assert!(got.writes[0].starts_with("comment CLM-1 **Factory \u{b7} plan**"));
        // The flow is the record's, not a guess.
        assert_eq!((got.report.taken, got.report.planned), (0, 1));
        assert_eq!(got.queue_asks, 0, "the plan loop takes nothing from the queue");
        let (text, ok) = render_plan_report(&got.report, false);
        assert!(ok && text.starts_with("Plan: 1 planned, 0 handed back\n") && text.contains("CLM-1 title 1: plan posted"), "{text}");
    }

    #[test]
    fn the_plan_pass_notes_one_run_per_issue_it_planned_handed_back_or_failed() {
        use kiln_core::run::Ended;
        use kiln_core::task::Ran as TaskRan;
        let recorded = |n| named(n, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"]), working_issue(2, &["S-feasible"]), working_issue(3, &["S-feasible"])];
        let plans = vec![plan_ok(CODE), plan_ok("nope"), plan_ok("nope"), Reply::Failed("boom".into())];
        let got = plan_pass(q, vec![vec![recorded(1)], vec![recorded(2)], vec![recorded(3)]], plans, IntakeOpts::default());
        let runs: Vec<_> = got.report.runs.iter().map(|r| (r.item.as_str(), r.task, &r.ended)).collect();
        assert_eq!(
            runs,
            [
                ("CLM-1", PLAN_TASK, &Ended::Finished),
                ("CLM-2", HAND_BACK_TASK, &Ended::Finished),
                ("CLM-3", PLAN_TASK, &Ended::FailedAt { task: PLAN_TASK, why: "boom".into() })
            ],
            "{:?}",
            got.report
        );
        assert_eq!(got.report.runs[0].ran, TaskRan::Ran("plan posted".into()));
        assert!(matches!(&got.report.runs[1].ran, TaskRan::Ran(why) if !why.is_empty()));
        // A stop ends the issue's run as stopped, with the pass's phrase.
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![recorded(1)]], vec![Reply::Stop(stop(STOP_LIMIT))], IntakeOpts::default());
        assert!(matches!(&got.report.runs[..], [IssueRun { ended: Ended::Stopped(s), .. }] if s.phrase == STOP_LIMIT), "{:?}", got.report);
        // An issue already planned and a dry run leave no run.
        let dry = plan_pass(
            {
                let mut q = FakeQueue::new(vec![vec![]]);
                q.working = vec![working_issue(1, &["S-feasible"])];
                q
            },
            vec![vec![recorded(1)]],
            vec![],
            IntakeOpts { dry_run: true, ..Default::default() },
        );
        assert!(dry.report.runs.is_empty());
    }

    #[test]
    fn the_plan_pass_leaves_alone_what_is_not_feasible_waits_or_is_planned() {
        let planned = named(4, &["S-feasible"], vec![feasible_record(Flow::Code), plan_comment(TRUSTED, 20)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        // CLM-2 has no feasible label and CLM-3 waits on a person: neither is read.
        q.working = vec![working_issue(2, &[]), working_issue(3, &["S-feasible", "S-needs-review"]), working_issue(4, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![planned]], vec![], IntakeOpts::default());
        assert!(got.writes.is_empty() && got.calls.is_empty(), "{:?} {:?}", got.writes, got.calls);
        assert_eq!(got.reads, ["CLM-4"]);
        assert!(render_plan_report(&got.report, false).0.contains("idle"), "{:?}", got.report);
    }

    #[test]
    fn the_plan_pass_honours_restriction_and_dry_run() {
        let recorded = |n| named(n, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let queue = || {
            let mut q = FakeQueue::new(vec![vec![]]);
            q.working = vec![working_issue(1, &["S-feasible"]), working_issue(2, &["S-feasible"])];
            q
        };
        let only = IntakeOpts { issue: Some("clm-2".into()), ..Default::default() };
        let got = plan_pass(queue(), vec![vec![recorded(2)]], vec![plan_ok(CODE)], only);
        assert_eq!(got.report.planned, 1);
        assert!(got.reads.iter().all(|r| r == "CLM-2"), "only the issue named is read: {:?}", got.reads);
        let dry = IntakeOpts { dry_run: true, ..Default::default() };
        let got = plan_pass(queue(), vec![vec![recorded(1)], vec![recorded(2)]], vec![], dry);
        assert!(got.writes.is_empty() && got.calls.is_empty());
        assert_eq!(got.report.lines, ["CLM-1 title 1: would plan", "CLM-2 title 2: would plan"]);
        assert!(render_plan_report(&got.report, true).0.starts_with("Plan (dry run): 0 planned"));
    }

    fn person_moved_it_out(who: kiln_core::history::ActorKind) -> Vec<kiln_core::history::HistoryEvent> {
        use kiln_core::history::{Actor, Change, HistoryEvent};
        let event = |at, kind, from: &str, to: &str| HistoryEvent {
            at,
            actor: Actor { id: TRUSTED.to_string(), kind },
            change: Change::State { from: Some(from.into()), to: to.into() },
        };
        let label = HistoryEvent {
            at: 1,
            actor: Actor { id: TRUSTED.to_string(), kind: kiln_core::history::ActorKind::Bot },
            change: Change::LabelAdded("S-needs-review".into()),
        };
        vec![label, event(1, kiln_core::history::ActorKind::Bot, "In Progress", "Handed Back"), event(2, who, "Handed Back", "In Progress")]
    }

    fn released_cfg() -> Config {
        let mut cfg = config(vec![crate::shared::testutil::project("p", false)]);
        cfg.caps_in_flight = 5;
        cfg.place.handed_back = Some("Handed Back".to_string());
        cfg
    }

    fn waiting_queue() -> FakeQueue {
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible", "S-needs-review"])];
        q
    }

    #[test]
    fn the_plan_pass_removes_the_wait_label_when_a_trusted_person_moved_the_item_out_of_handed_back() {
        let mut history = FakeHistory::default();
        history.by_item.insert("CLM-1".into(), Ok(person_moved_it_out(kiln_core::history::ActorKind::Person)));
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let got = plan_pass_with(released_cfg(), &history, waiting_queue(), vec![vec![recorded.clone(), recorded]], vec![plan_ok(CODE)], IntakeOpts::default());
        assert_eq!(got.writes.first().map(String::as_str), Some("unlabel CLM-1 S-needs-review"), "{:?}", got.writes);
        assert!(got.report.errors.is_empty(), "{:?}", got.report.errors);
        assert!(got.report.lines.iter().any(|l| l.contains("CLM-1") && l.contains("S-needs-review")), "{:?}", got.report.lines);
    }

    /// A plan pass whose only waiting item, CLM-1, sits in `state` with the wait label and was moved there by a trusted
    /// person; answers the writes.
    fn released_in(state: &str) -> Vec<String> {
        let mut history = FakeHistory::default();
        history.by_item.insert("CLM-1".into(), Ok(person_moved_it_out(kiln_core::history::ActorKind::Person)));
        let mut q = FakeQueue::new(vec![vec![]]);
        let held = cand(1, state, &["S-needs-review"]);
        if state == "Todo" {
            q.intake = RefCell::new(vec![vec![held]].into());
        } else {
            q.by_state.insert(state.to_string(), vec![held]);
        }
        let got = plan_pass_with(released_cfg(), &history, q, vec![], vec![], IntakeOpts::default());
        assert!(got.report.errors.is_empty(), "{:?}", got.report.errors);
        got.writes
    }

    #[test]
    fn the_plan_pass_releases_an_item_a_person_moved_back_to_the_intake_state() {
        assert_eq!(released_in("Todo"), ["unlabel CLM-1 S-needs-review"]);
    }

    #[test]
    fn the_plan_pass_releases_an_item_a_person_moved_back_to_a_fallback_state() {
        assert_eq!(released_in("Backlog"), ["unlabel CLM-1 S-needs-review"]);
    }

    #[test]
    fn the_plan_pass_releases_an_item_a_person_moved_back_to_the_review_state() {
        assert_eq!(released_in("In Review"), ["unlabel CLM-1 S-needs-review"]);
    }

    #[test]
    fn the_plan_pass_keeps_a_label_added_after_the_person_moved_the_item_out() {
        let mut history = FakeHistory::default();
        let mut events = person_moved_it_out(kiln_core::history::ActorKind::Person);
        events.push(kiln_core::history::HistoryEvent {
            at: 3,
            actor: kiln_core::history::Actor { id: TRUSTED.to_string(), kind: kiln_core::history::ActorKind::Bot },
            change: kiln_core::history::Change::LabelAdded("S-needs-review".into()),
        });
        history.by_item.insert("CLM-1".into(), Ok(events));
        let got = plan_pass_with(released_cfg(), &history, waiting_queue(), vec![], vec![], IntakeOpts::default());
        assert!(got.writes.is_empty(), "{:?}", got.writes);
    }

    #[test]
    fn a_dry_plan_pass_says_what_it_would_release_and_writes_nothing() {
        let mut history = FakeHistory::default();
        history.by_item.insert("CLM-1".into(), Ok(person_moved_it_out(kiln_core::history::ActorKind::Person)));
        let got = plan_pass_with(released_cfg(), &history, waiting_queue(), vec![], vec![], IntakeOpts { dry_run: true, ..Default::default() });
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert!(got.report.lines.iter().any(|l| l.contains("would remove S-needs-review")), "{:?}", got.report.lines);
    }

    #[test]
    fn the_plan_pass_leaves_the_label_when_the_mover_is_not_a_person() {
        let mut history = FakeHistory::default();
        history.by_item.insert("CLM-1".into(), Ok(person_moved_it_out(kiln_core::history::ActorKind::Bot)));
        let got = plan_pass_with(released_cfg(), &history, waiting_queue(), vec![], vec![], IntakeOpts::default());
        assert!(got.writes.is_empty(), "{:?}", got.writes);
    }

    #[test]
    fn the_plan_pass_changes_nothing_and_says_so_when_the_history_cannot_be_read() {
        let mut history = FakeHistory::default();
        history.by_item.insert("CLM-1".into(), Err(500));
        let got = plan_pass_with(released_cfg(), &history, waiting_queue(), vec![], vec![], IntakeOpts::default());
        assert!(got.writes.is_empty(), "{:?}", got.writes);
        assert!(got.report.errors.iter().any(|e| e.contains("CLM-1") && e.contains("history")), "{:?}", got.report.errors);
    }

    #[test]
    fn the_plan_pass_reads_no_history_when_handed_back_is_unset() {
        let history = FakeHistory::default();
        let mut cfg = released_cfg();
        cfg.place.handed_back = None;
        let got = plan_pass_with(cfg, &history, waiting_queue(), vec![], vec![], IntakeOpts::default());
        assert!(history.asked.borrow().is_empty() && got.writes.is_empty());
    }

    #[test]
    fn the_plan_pass_reads_no_history_for_an_item_without_a_wait_label() {
        let history = FakeHistory::default();
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        plan_pass_with(
            released_cfg(),
            &history,
            q,
            vec![vec![named(1, &["S-feasible"], vec![feasible_record(Flow::Code)])]],
            vec![plan_ok(CODE)],
            IntakeOpts::default(),
        );
        assert!(history.asked.borrow().is_empty());
    }

    #[test]
    fn the_plan_pass_reads_one_team() {
        use crate::shared::testutil::project_in;
        let cfg = config(vec![project_in("a", "Cityloom"), project_in("b", "Other")]);
        let trust = Trust::new([TRUSTED.to_string()]);
        let (reader, writer, stations) = (SeqReader::new(vec![]), FakeWriter::default(), FakeStations::planning(vec![]));
        let env = IntakeEnv {
            notify: None,
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run: false,
        };
        let report = plan_once(&env, &FakeQueue::new(vec![vec![]]), &FakeHistory::default(), &IntakeOpts::default());
        assert!(report.errors[0].starts_with("plan reads one Linear team"), "{:?}", report.errors);
        assert!(!render_plan_report(&report, false).1);
    }

    /// A plan pass over an empty queue, with `notify` configured as given and a work item that has waited in review since 0.
    fn plan_pass_with_notify(notify: crate::notify::config::NotifyConfig, dry_run: bool) -> (IntakeReport, Vec<String>) {
        let mut cfg = config(vec![crate::shared::testutil::project_in("a", "Cityloom")]);
        cfg.notify = Ok(notify);
        let trust = Trust::new([TRUSTED.to_string()]);
        let tracker = crate::notify::testkit::Scripted { items: vec![("CLM-9", "In Review")], entered: 0, fail_notify: false, calls: Default::default() };
        let clock = || 5 * 3_600_000;
        let env_notify = crate::notify::testkit::scripted_env(&cfg, &trust, &tracker, &clock);
        let (reader, writer, stations) = (SeqReader::new(vec![]), FakeWriter::default(), FakeStations::planning(vec![]));
        let env = IntakeEnv {
            notify: Some(&env_notify),
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run,
        };
        let opts = IntakeOpts { dry_run, ..IntakeOpts::default() };
        let report = plan_once(&env, &FakeQueue::new(vec![vec![]]), &FakeHistory::default(), &opts);
        let calls = tracker.calls.borrow().clone();
        (report, calls)
    }

    #[test]
    fn a_plan_pass_sends_a_due_reminder_and_reports_it() {
        let (report, calls) = plan_pass_with_notify(crate::notify::testkit::owner("ada@example.com"), false);
        assert_eq!(calls, ["mention CLM-9 ada@example.com **Factory \u{b7} reminder** (In Review)"]);
        assert!(report.lines.contains(&"notify: reminded CLM-9 (In Review)".to_string()), "{:?}", report.lines);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    #[test]
    fn a_plan_pass_with_no_person_configured_is_unchanged() {
        let (report, calls) = plan_pass_with_notify(crate::notify::config::NotifyConfig::default(), false);
        assert!(calls.is_empty(), "{calls:?}");
        assert!(report.errors.is_empty() && report.lines.is_empty(), "{report:?}");
        assert!(report.lines.iter().all(|l| !l.starts_with("notify:")), "{:?}", report.lines);
    }

    #[test]
    fn a_dry_plan_pass_sends_no_reminder() {
        let (_, calls) = plan_pass_with_notify(crate::notify::testkit::owner("ada@example.com"), true);
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn a_pass_killed_after_the_plan_does_nothing_more() {
        let planned = named(1, &["S-feasible"], vec![feasible_record(Flow::Code), plan_comment(TRUSTED, 20)]);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = pass(q, vec![vec![planned.clone()]], vec![], vec![], false);
        assert!(got.writes.is_empty() && got.calls.is_empty(), "{:?} {:?}", got.writes, got.calls);
        // Also when it is still listed in Todo (the move was done by the plan's own pass before it was killed).
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &["S-feasible"])]]);
        let got = pass(q, vec![vec![planned]], vec![], vec![], false);
        assert!(got.writes.is_empty() && got.calls.is_empty());
        assert!(got.report.lines.is_empty());
    }

    #[test]
    fn the_intake_pass_notes_one_run_per_issue_it_triaged_handed_back_or_failed() {
        use kiln_core::run::Ended;
        use kiln_core::task::Ran as TaskRan;
        let question = result(Verdict::NeedsReview, Flow::Code, Some("Which page?"));
        let q = FakeQueue::new(vec![vec![], vec![cand(1, "Todo", &[]), cand(2, "Todo", &[]), cand(3, "Todo", &[])], vec![]]);
        let got = pass(
            q,
            vec![vec![named(1, &[], vec![])], vec![named(2, &[], vec![])], vec![named(3, &[], vec![])]],
            vec![Reply::Done(Some(feasible(Flow::Code))), Reply::Done(Some(question)), Reply::Failed("boom".into())],
            vec![],
            false,
        );
        let runs: Vec<_> = got.report.runs.iter().map(|r| (r.item.as_str(), r.task, &r.ended)).collect();
        assert_eq!(
            runs,
            [
                ("CLM-1", TRIAGE_TASK, &Ended::Finished),
                ("CLM-2", HAND_BACK_TASK, &Ended::Finished),
                ("CLM-3", TRIAGE_TASK, &Ended::FailedAt { task: TRIAGE_TASK, why: "boom".into() })
            ],
            "{:?}",
            got.report
        );
        assert_eq!(got.report.runs[0].ran, TaskRan::Ran("feasible, waits for the plan loop".into()));
        // A dry run leaves no run.
        let q = FakeQueue::new(vec![vec![], vec![cand(1, "Todo", &[])], vec![]]);
        let dry = pass(q, vec![vec![named(1, &[], vec![])]], vec![], vec![], true);
        assert!(dry.report.runs.is_empty(), "{:?}", dry.report);
    }

    #[test]
    fn a_bad_or_wasted_triage_reply_is_a_failed_run() {
        use kiln_core::run::Ended;
        use kiln_core::task::Ran as TaskRan;
        let triaged = |reply| {
            let q = FakeQueue::new(vec![vec![], vec![cand(1, "Todo", &[])], vec![]]);
            pass(q, vec![vec![named(1, &[], vec![])]], vec![reply], vec![], false)
        };
        let failed = triaged(Reply::Failed("x".into()));
        for reply in [Reply::Bad("x".into()), Reply::Wasted("x".into())] {
            let got = triaged(reply);
            assert_eq!(got.writes, failed.writes);
            assert_eq!(got.report.runs[0].ran, TaskRan::Failed("x".into()), "{:?}", got.report);
            assert_eq!(got.report.runs[0].ended, Ended::FailedAt { task: TRIAGE_TASK, why: "x".into() });
        }
    }

    #[test]
    fn a_bad_or_wasted_plan_reply_is_a_failed_run() {
        use kiln_core::run::Ended;
        use kiln_core::task::Ran as TaskRan;
        let planned = |reply| {
            let mut q = FakeQueue::new(vec![vec![]]);
            q.working = vec![working_issue(1, &["S-feasible"])];
            let record = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
            plan_pass(q, vec![vec![record]], vec![reply], IntakeOpts::default())
        };
        let failed = planned(Reply::Failed("x".into()));
        for reply in [Reply::Bad("x".into()), Reply::Wasted("x".into())] {
            let got = planned(reply);
            assert_eq!(got.writes, failed.writes);
            assert_eq!(got.report.runs[0].ran, TaskRan::Failed("x".into()), "{:?}", got.report);
            assert_eq!(got.report.runs[0].ended, Ended::FailedAt { task: PLAN_TASK, why: "x".into() });
        }
    }

    #[test]
    fn a_hand_back_that_frees_room_asks_the_queue_again() {
        let question = result(Verdict::NeedsReview, Flow::Code, Some("Which page?"));
        // The first ask is the listing of the owned issues in Todo.
        let q = FakeQueue::new(vec![vec![], vec![cand(1, "Todo", &[])], vec![cand(2, "Todo", &[])], vec![]]);
        let got = pass(
            q,
            vec![vec![named(1, &[], vec![])], vec![named(2, &[], vec![])]],
            vec![Reply::Done(Some(question)), Reply::Done(Some(feasible(Flow::Code)))],
            vec![plan_ok(CODE)],
            false,
        );
        assert_eq!((got.report.taken, got.report.planned, got.report.handed_back), (2, 0, 1), "{:?}", got.report);
        // The owned listing, the two picks that took an issue, and the one that found none.
        assert_eq!(got.queue_asks, 4);
        assert!(got.writes.iter().any(|w| w.starts_with("comment CLM-1 **Factory \u{b7} handed back** (triage)")));
    }

    #[test]
    fn an_interrupt_stops_the_pass_between_issues_and_not_inside_one() {
        let mut cfg = config(vec![crate::shared::testutil::project("p", false)]);
        cfg.caps_in_flight = 5;
        let trust = Trust::new([TRUSTED.to_string()]);
        let queue = FakeQueue::new(vec![vec![cand(1, "Todo", &[]), cand(2, "Todo", &[])]]);
        let reader = SeqReader::new(vec![vec![named(1, &[], vec![])], vec![named(2, &[], vec![])]]);
        let writer = FakeWriter::default();
        let stations = FakeStations { plans: RefCell::new(vec![plan_ok(CODE)].into()), ..FakeStations::new(vec![Reply::Done(Some(feasible(Flow::Code)))]) };
        // The "signal" arrives while the first issue is being written: that issue is finished, the second never started.
        let stop = || !writer.calls.borrow().is_empty();
        let env = IntakeEnv {
            notify: None,
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &stop,
            secrets: &[],
            dry_run: false,
        };
        let src = IntakeSources { queue: &queue, prs: &NoPrs, open: &NoPrs, elsewhere: &NoPrs };
        let report = intake_once(&env, &src, &IntakeOpts::default());
        assert_eq!((report.taken, report.planned), (1, 0), "{report:?}");
        assert!(writer.calls.borrow().iter().all(|w| w.contains("CLM-1")), "{:?}", writer.calls.borrow());
    }

    #[test]
    fn an_issue_that_fails_to_triage_is_not_taken_twice_in_one_pass() {
        let q = FakeQueue::new(vec![vec![cand(1, "Todo", &[])]]);
        let got = pass(q, vec![vec![named(1, &[], vec![])]], vec![Reply::Failed("limit".into())], vec![], false);
        assert_eq!(got.report.taken, 1);
        assert_eq!(got.report.errors.len(), 1);
        assert!(got.writes.is_empty());
    }

    #[test]
    fn an_issue_whose_text_quotes_a_plan_record_header_changes_nothing() {
        // The description and a stranger's comment carry the header; the issue still has no counting plan.
        let mut quoting =
            named(1, &["S-feasible"], vec![feasible_record(Flow::Code), Comment { created_at: 30, ..comment("stranger", &intake_text::plan(CODE)) }]);
        quoting.description = format!("see\n{}", intake_text::plan(CODE));
        let quoted_mid_body = Comment { created_at: 31, ..comment(TRUSTED, &format!("I will quote the marker:\n{}", intake_text::plan(CODE))) };
        quoting.comments.push(quoted_mid_body);
        let mut q = FakeQueue::new(vec![vec![]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = plan_pass(q, vec![vec![quoting]], vec![plan_ok(CODE)], IntakeOpts::default());
        // Planned over: neither the description, the stranger nor the quoting comment is a plan record.
        assert_eq!(got.report.planned, 1);
        assert_eq!(got.writes.len(), 1);
        // And an issue with nothing to resume is untouched by the same text.
        let mut idle = named(2, &[], vec![Comment { created_at: 30, ..comment("stranger", &intake_text::plan(CODE)) }]);
        idle.description = intake_text::plan(CODE);
        let q = FakeQueue::new(vec![vec![]]);
        let got = pass(q, vec![vec![idle]], vec![], vec![], false);
        assert!(got.writes.is_empty() && got.calls.is_empty());
    }

    #[test]
    fn a_dry_run_writes_nothing_and_calls_no_station() {
        let recorded = named(1, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let mut q = FakeQueue::new(vec![vec![cand(2, "Todo", &[])]]);
        q.working = vec![working_issue(1, &["S-feasible"])];
        let got = pass(q, vec![vec![recorded]], vec![], vec![], true);
        assert!(got.writes.is_empty() && got.calls.is_empty());
        // CLM-1 only waits for its plan: the plan loop's, so intake says nothing of it.
        assert!(!got.report.lines.iter().any(|l| l.contains("CLM-1")), "{:?}", got.report.lines);
        assert!(got.report.lines.iter().any(|l| l.contains("CLM-2") && l.contains("would take")), "{:?}", got.report.lines);
        assert!(got.report.errors.is_empty());
        // In Todo with the label and the record, only the move is left: intake would finish it.
        let q = FakeQueue::new(vec![vec![cand(3, "Todo", &["S-feasible"])]]);
        let got = pass(q, vec![vec![named(3, &["S-feasible"], vec![feasible_record(Flow::Code)])]], vec![], vec![], true);
        assert!(got.report.lines.iter().any(|l| l.contains("CLM-3") && l.contains("would resume (finish its triage)")), "{:?}", got.report.lines);
    }

    #[test]
    fn render_report_says_idle_when_nothing_was_taken_and_nothing_resumed() {
        let idle = IntakeReport { room: "room for 5".into(), ..IntakeReport::default() };
        let (text, ok) = render_report(&idle, false);
        assert!(ok);
        assert!(text.contains("idle"), "{text}");
        assert!(text.contains("room for 5"), "{text}");
        let busy = IntakeReport { lines: vec!["CLM-1 t: plan posted".into()], taken: 1, planned: 1, ..idle.clone() };
        let (text, ok) = render_report(&busy, false);
        assert!(ok && !text.contains("idle") && text.contains("CLM-1 t: plan posted"), "{text}");
        let failed = IntakeReport { errors: vec!["boom".into()], ..idle };
        let (text, ok) = render_report(&failed, true);
        assert!(!ok && text.contains("boom") && text.contains("dry run"), "{text}");
    }

    // ClaudeStations, through a fake sandbox.

    struct PlannerSandbox {
        answer: String,
        /// When set, the whole stream instead of an answer.
        raw: Option<String>,
        prompts: RefCell<Vec<String>>,
    }

    impl Sandbox for PlannerSandbox {
        fn create(&self, _: &crate::sandbox::SandboxSpec) -> Result<(), crate::sandbox::SandboxError> {
            Ok(())
        }
        fn exec(
            &self,
            _: &str,
            user: crate::sandbox::ExecUser,
            _: &[(String, String)],
            _: Option<&str>,
            argv: &[String],
            _: std::time::Duration,
        ) -> Result<crate::sandbox::ExecOutput, crate::sandbox::SandboxError> {
            let stdout = match user {
                crate::sandbox::ExecUser::Root => String::new(),
                crate::sandbox::ExecUser::Uid(_) => {
                    self.prompts.borrow_mut().push(argv.join(" "));
                    self.raw.clone().unwrap_or_else(|| format!(
                        "{{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-sonnet-5-5\"}}\n{{\"type\":\"result\",\"is_error\":false,\"result\":{},\"permission_denials\":[],\"modelUsage\":{{\"claude-sonnet-5-5\":{{}}}},\"usage\":{{\"input_tokens\":1,\"output_tokens\":2}}}}\n",
                        serde_json::to_string(&self.answer).unwrap()
                    ))
                }
            };
            Ok(crate::sandbox::ExecOutput { status: 0, stdout, stderr: String::new() })
        }
        fn remove(&self, _: &str) -> Result<(), crate::sandbox::SandboxError> {
            Ok(())
        }
        fn list_named(&self, _: &str) -> Result<Vec<String>, crate::sandbox::SandboxError> {
            Ok(vec![])
        }

        fn put_file(&self, _: &str, _: &str, _: &[u8]) -> Result<(), crate::sandbox::SandboxError> {
            Err(crate::sandbox::SandboxError::Failed("this fake moves no files".into()))
        }

        fn get_file(&self, _: &str, _: &str, _: u64) -> Result<Vec<u8>, crate::sandbox::SandboxError> {
            Err(crate::sandbox::SandboxError::Failed("this fake moves no files".into()))
        }
    }

    #[test]
    fn the_claude_planner_runs_in_a_sandbox_and_carries_the_returned_report() {
        let dir = tempfile::tempdir().unwrap();
        let factory = dir.path().join("factory");
        std::fs::create_dir_all(factory.join("agents")).unwrap();
        std::fs::write(factory.join(PLANNER_FILE), "---\nname: planner\n---\nPlan it.\n").unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let mut cfg = config(vec![]);
        cfg.factory_dir = factory;
        let runner = RunnerConfig {
            model: "claude-sonnet-5-5".to_string(),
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
        let sandbox = PlannerSandbox { answer: CODE.to_string(), raw: None, prompts: RefCell::default() };
        let now = || 1;
        let stations = ClaudeStations { cfg: &cfg, runner: &runner, root: dir.path(), sandbox: &sandbox, store: &store, now: &now, secrets: &[] };
        let i = issue(vec![]);
        assert_eq!(stations.plan(&i, &texts(), Flow::Code, None), Reply::Done(CODE.to_string()));
        assert_eq!(stations.plan(&i, &texts(), Flow::Code, Some("- ## Where is missing")), Reply::Done(CODE.to_string()));
        {
            let prompts = sandbox.prompts.borrow();
            assert_eq!(prompts.len(), 2);
            assert!(!prompts[0].contains("failed checks") && prompts[1].contains("## Where is missing"), "{prompts:?}");
            // The return is the factory's own section: before the fenced issue, not inside it, and a code-flow
            // problem never mentions the faults section.
            let returned = prompts[1].find("## Returned with the failed checks").expect("the return section");
            assert!(returned < prompts[1].find("## The issue").unwrap(), "{}", prompts[1]);
            assert!(prompts[1].contains("reply with the whole plan again, corrected:"));
            assert!(!prompts[1].contains("## Faults"), "{}", prompts[1]);
        }
        // A product of several repositories: the first prompt lists them, primary first, as the planner prompt says.
        let mut multi_cfg = product_config(&["o/r", "o/site"]);
        multi_cfg.factory_dir = cfg.factory_dir.clone();
        let multi_sandbox = PlannerSandbox { answer: CODE.to_string(), raw: None, prompts: RefCell::default() };
        let multi = ClaudeStations { cfg: &multi_cfg, runner: &runner, root: dir.path(), sandbox: &multi_sandbox, store: &store, now: &now, secrets: &[] };
        assert_eq!(multi.plan(&i, &texts(), Flow::Code, None), Reply::Done(CODE.to_string()));
        assert!(multi_sandbox.prompts.borrow()[0].contains("Flow: code\nRepos: o/r, o/site\n"), "{:?}", multi_sandbox.prompts.borrow());
        assert!(!sandbox.prompts.borrow()[0].contains("Repos:"));
        // A signed-out Claude stops the pass: the run says so, it is not an ordinary failure.
        let signed_out = PlannerSandbox {
            answer: String::new(),
            raw: Some("{\"type\":\"result\",\"is_error\":true,\"api_error\":\"no_credential\",\"result\":\"x\"}\n".to_string()),
            prompts: RefCell::default(),
        };
        let out = ClaudeStations { cfg: &cfg, runner: &runner, root: dir.path(), sandbox: &signed_out, store: &store, now: &now, secrets: &[] };
        let Reply::Stop(stop) = out.plan(&i, &texts(), Flow::Code, None) else { panic!("a login error must stop the pass") };
        assert_eq!(stop.phrase, "Claude login failed");
        assert_eq!(stop.detail, crate::sandbox::infra::KEY_REFUSED);
        // A key the provider refuses, through a whole pass over two issues: it stops at the first.
        let refused = PlannerSandbox {
            answer: String::new(),
            raw: Some(include_str!("../../../kiln-core/tests/fixtures/claude-key-refused.jsonl").to_string()),
            prompts: RefCell::default(),
        };
        let out = ClaudeStations { cfg: &cfg, runner: &runner, root: dir.path(), sandbox: &refused, store: &store, now: &now, secrets: &[] };
        let recorded = |n| named(n, &["S-feasible"], vec![feasible_record(Flow::Code)]);
        let mut queue = FakeQueue::new(vec![vec![]]);
        queue.working = vec![working_issue(1, &["S-feasible"]), working_issue(2, &["S-feasible"])];
        let (mut queue_cfg, trust) = (config(vec![crate::shared::testutil::project("p", false)]), Trust::new([TRUSTED.to_string()]));
        queue_cfg.caps_in_flight = 5;
        let (reader, writer) = (SeqReader::new(vec![vec![recorded(1)], vec![recorded(2)]]), FakeWriter::default());
        let env = IntakeEnv {
            notify: None,
            cfg: &queue_cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &out,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run: false,
        };
        let report = plan_once(&env, &queue, &FakeHistory::default(), &IntakeOpts::default());
        assert_eq!(report.stopped.as_deref(), Some("Claude login failed"), "{report:?}");
        assert_eq!(refused.prompts.borrow().len(), 1, "the second issue is never tried");
        assert!(writer.calls.borrow().is_empty(), "{:?}", writer.calls.borrow());
        // The whole path: the text it answered is checked and posted by `plan_issue`.
        let trust = Trust::new([TRUSTED.to_string()]);
        let reader = SeqReader::one(issue(vec![]));
        let writer = FakeWriter::default();
        let env = IntakeEnv {
            notify: None,
            cfg: &cfg,
            trust: &trust,
            issues: &reader,
            writer: &writer,
            stations: &stations,
            faults: &NoFaults,
            rounds: None,
            interrupted: &|| false,
            secrets: &[],
            dry_run: false,
        };
        assert_eq!(plan_issue(&env, "CLM-7", Flow::Code, &texts()), PlanEnd::Posted);
        assert_eq!(*writer.calls.borrow(), [format!("comment CLM-7 {}", intake_text::plan(CODE))]);
    }
}
