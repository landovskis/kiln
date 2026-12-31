use std::ops::ControlFlow;

use kiln_core::faults::FaultsOutcome;
use kiln_core::record::{Record, RecordKind, parse_record};
use kiln_core::redact::redact;
use kiln_core::run::{Ended, GuardLog};
use kiln_core::station::Reply;
use kiln_core::task::{Check, Context, Gate, Loop, Ran, Task};

use crate::intake::intake_text::{self, TESTS_FLOW_OFF};
use crate::intake::plan_approval;
use crate::intake::plan_check::{Reply as PlanReply, check_plan, has_browser_test, parse_reply};
use crate::intake::plan_repo::{plan_repo, plan_repo_for};
use crate::intake::triage::Flow;
use crate::sandbox::runner::budget_hand_back;
use crate::shared::source::IssueText;
use crate::shared::work_item_worker::PhaseLoop;

use super::{IntakeEnv, PlanEnd, TriageTexts, newest_counting, read_again, write_hand_back};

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

fn check_reply(env: &IntakeEnv, flow: Flow, reply: &str) -> Checked {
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
        match env.faults.check(&plan, has_browser_test(&plan)) {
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

/// What the second read or the successful write established about the plan record.
enum PlanRecord {
    Missing,
    Existing,
    Posted,
    Unreadable(String),
}

/// A failed check earns one retry, using the same issue text and the failed-checks report.
pub(super) struct PlanLoop<'a> {
    env: &'a IntakeEnv<'a>,
    identifier: &'a str,
    flow: Flow,
    texts: &'a TriageTexts,
    issue: Option<IssueText>,
    checked: Option<Checked>,
    record: PlanRecord,
}

impl Context for PlanLoop<'_> {
    fn reread(&mut self) -> Result<(), kiln_core::task::Stop> {
        // Only the write-plan task needs a fresh issue. The post task has already established the record.
        if matches!(self.record, PlanRecord::Missing) {
            match read_again(self.env, self.identifier) {
                Ok(issue) if self.has_plan(&issue) => self.record = PlanRecord::Existing,
                Ok(issue) => self.issue = Some(issue),
                Err(reason) => self.record = PlanRecord::Unreadable(reason),
            }
        }
        Ok(())
    }
}

impl PhaseLoop for PlanLoop<'_> {
    type Outcome = PlanEnd;

    fn item(&self) -> &str {
        self.identifier
    }

    fn start(&mut self) -> Result<(), PlanEnd> {
        self.issue = Some(self.read_issue()?);
        Ok(())
    }

    fn tasks(&self) -> Loop<Self> {
        Loop { tasks: vec![Box::new(WritePlan), Box::new(PostPlan)] }
    }

    fn finish(&mut self, ended: Ended) -> ControlFlow<PlanEnd> {
        let outcome = match ended {
            Ended::Finished if matches!(self.record, PlanRecord::Existing) => PlanEnd::AlreadyPlanned,
            Ended::Finished => PlanEnd::Posted,
            Ended::BlockedAt { check: Check::HandBack(why), .. } => {
                if let Some(Checked::Hand { label, text }) = &self.checked {
                    self.hand_back(label, text)
                } else {
                    self.hand_back(&self.env.cfg.needs_review_label, &format!("The plan failed its checks twice:\n{why}"))
                }
            }
            Ended::BlockedAt { check: Check::Running(reason), .. } => PlanEnd::Failed(reason),
            Ended::Stopped(stop) => PlanEnd::Stop(stop),
            Ended::FailedAt { why, .. } | Ended::RefusedAt { why, .. } => PlanEnd::Failed(why),
            Ended::BlockedAt { check, .. } => PlanEnd::Failed(format!("unexpected plan gate: {check:?}")),
        };
        ControlFlow::Break(outcome)
    }
}

/// The planner sees the same issue on both attempts. Only the failed checks go back to it.
struct WritePlan;

impl Gate<PlanLoop<'_>> for WritePlan {
    fn name(&self) -> &'static str {
        "plan checks"
    }

    fn check(&self, cx: &PlanLoop) -> Check {
        match &cx.checked {
            None => Check::NotPassed("no plan".into()),
            Some(Checked::Passed(_)) => Check::Passed,
            Some(Checked::Problems(problems)) => Check::NotPassed(problem_list(problems)),
            Some(Checked::Hand { text, .. }) => Check::HandBack(text.clone()),
            Some(Checked::Stop(reason)) => Check::Running(reason.clone()),
        }
    }
}

impl<'cx> Task<PlanLoop<'cx>> for WritePlan {
    fn name(&self) -> &'static str {
        "write the plan"
    }

    fn gates(&self) -> Vec<&dyn Gate<PlanLoop<'cx>>> {
        vec![self]
    }

    fn run<'a>(&'a self, cx: &mut PlanLoop, problems: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
        let env = cx.env;
        let issue = cx.issue.as_ref().expect("the plan phase read the issue");
        let checked = match env.stations.plan(issue, cx.texts, cx.flow, problems) {
            Reply::Failed(reason) => match budget_hand_back(&reason, "planner") {
                Some(text) => Checked::Hand { label: env.cfg.needs_review_label.clone(), text },
                None => return Ran::Failed(reason),
            },
            Reply::Bad(reason) | Reply::Wasted(reason) => return Ran::Failed(reason),
            Reply::Stop(stop) => return Ran::Stop(stop),
            Reply::Done(reply) => check_reply(env, cx.flow, &redact(&reply, env.secrets)),
        };
        cx.checked = Some(checked);
        Ran::Ran("planner answered".into())
    }
}

struct PostPlan;

impl Gate<PlanLoop<'_>> for PostPlan {
    fn name(&self) -> &'static str {
        "counting plan record"
    }

    fn check(&self, cx: &PlanLoop) -> Check {
        match &cx.record {
            PlanRecord::Missing => Check::NotPassed("no plan record".into()),
            PlanRecord::Existing | PlanRecord::Posted => Check::Passed,
            PlanRecord::Unreadable(reason) => Check::Running(reason.clone()),
        }
    }
}

impl<'cx> Task<PlanLoop<'cx>> for PostPlan {
    fn name(&self) -> &'static str {
        "post the plan"
    }

    fn gates(&self) -> Vec<&dyn Gate<PlanLoop<'cx>>> {
        vec![self]
    }

    fn run<'a>(&'a self, cx: &mut PlanLoop, _: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
        let Some(Checked::Passed(plan)) = &cx.checked else {
            return Ran::Failed("no checked plan to post".into());
        };
        let id = cx.identifier;
        if let Err(e) = cx.env.writer.post_comment(id, &intake_text::plan(plan)) {
            return Ran::Failed(format!("{id}: the plan could not be posted: {e}"));
        }
        cx.record = PlanRecord::Posted;
        let issue = cx.issue.as_ref().expect("the plan record gate read the issue");
        match cx.hold_for_approval(issue) {
            Ok(()) => Ran::Ran("plan posted".into()),
            Err(reason) => Ran::Failed(reason),
        }
    }
}

impl<'a> PlanLoop<'a> {
    pub(super) fn new(env: &'a IntakeEnv<'a>, identifier: &'a str, flow: Flow, texts: &'a TriageTexts) -> Self {
        Self { env, identifier, flow, texts, issue: None, checked: None, record: PlanRecord::Missing }
    }

    fn read_issue(&self) -> Result<IssueText, PlanEnd> {
        let env = self.env;
        if env.dry_run {
            return Err(PlanEnd::Failed("a dry run plans nothing".to_string()));
        }
        let issue = read_again(env, self.identifier).map_err(PlanEnd::Failed)?;
        if self.has_plan(&issue) {
            return Err(PlanEnd::AlreadyPlanned);
        }
        // An issue marked before the flow was switched off.
        if self.flow == Flow::Tests {
            return Err(self.hand_back(&env.cfg.needs_review_label, TESTS_FLOW_OFF));
        }
        Ok(issue)
    }

    fn hand_back(&self, label: &str, text: &str) -> PlanEnd {
        match write_hand_back(self.env, self.identifier, "plan", label, text, false) {
            Ok(text) => PlanEnd::HandedBack(text),
            Err(reason) => PlanEnd::Failed(reason),
        }
    }

    fn has_plan(&self, issue: &IssueText) -> bool {
        newest_counting(self.env, issue, |k| matches!(k, RecordKind::Plan)).is_some()
    }

    /// Moves the issue whose plan was just posted to Plan Review and tells the person, when plans posted now need a person's
    /// approval (`[plan] require_approval_from` has come and `linear.states.planReview` is set) and the issue is not a task of
    /// an approved specification (`issue` as read just before the plan was posted). A failed move is the pass's
    /// failure, not swallowed: the plan stays posted, and the implement loop holds an unapproved plan before it builds it.
    fn hold_for_approval(&self, issue: &IssueText) -> Result<(), String> {
        let env = self.env;
        let id = self.identifier;
        let (Ok(plan), Some(review)) = (&env.cfg.plan, env.cfg.place.plan_review.as_deref()) else {
            return Ok(());
        };
        // The plan is posted now, so its record is dated no earlier than this reading of the clock.
        if plan.require_approval_from.is_none_or(|from| crate::notify::system_ms() < from) {
            return Ok(());
        }
        let records: Vec<Record> = issue.comments.iter().filter_map(parse_record).collect();
        if plan_approval::is_task(&records, &|who| env.trust.allows(who)) {
            return Ok(());
        }
        env.writer.set_state(id, review).map_err(|e| format!("{id}: the plan was posted but the issue could not be moved to {review}: {e}"))?;
        env.notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::Plan))
    }
}
