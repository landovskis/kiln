use std::ops::ControlFlow;

use kiln_core::faults::FaultsOutcome;
use kiln_core::record::{Record, RecordKind, parse_record};
use kiln_core::redact::redact;
use kiln_core::station::Reply;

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

/// A failed check earns one retry, using the same issue text and the failed-checks report.
pub(super) struct PlanLoop<'a> {
    env: &'a IntakeEnv<'a>,
    identifier: &'a str,
    flow: Flow,
    texts: &'a TriageTexts,
    retry: Option<(IssueText, String)>,
}

impl PhaseLoop for PlanLoop<'_> {
    type Outcome = PlanEnd;

    fn step(&mut self) -> ControlFlow<PlanEnd> {
        let (issue, returned_with) = match self.retry.take() {
            Some((issue, problems)) => (issue, Some(problems)),
            None => match self.read_issue() {
                Ok(issue) => (issue, None),
                Err(outcome) => return ControlFlow::Break(outcome),
            },
        };
        let env = self.env;
        let reply = match env.stations.plan(&issue, self.texts, self.flow, returned_with.as_deref()) {
            Reply::Failed(reason) => {
                let outcome = match budget_hand_back(&reason, "planner") {
                    Some(text) => self.hand_back(&env.cfg.needs_review_label, &text),
                    None => PlanEnd::Failed(reason),
                };
                return ControlFlow::Break(outcome);
            }
            Reply::Bad(reason) | Reply::Wasted(reason) => return ControlFlow::Break(PlanEnd::Failed(reason)),
            Reply::Stop(stop) => return ControlFlow::Break(PlanEnd::Stop(stop)),
            Reply::Done(reply) => redact(&reply, env.secrets),
        };
        let outcome = match check_reply(env, self.flow, &reply) {
            Checked::Passed(plan) => self.post_plan(&plan),
            Checked::Hand { label, text } => self.hand_back(&label, &text),
            Checked::Stop(reason) => PlanEnd::Failed(reason),
            Checked::Problems(problems) if returned_with.is_none() => {
                self.retry = Some((issue, problem_list(&problems)));
                return ControlFlow::Continue(());
            }
            Checked::Problems(problems) => {
                self.hand_back(&env.cfg.needs_review_label, &format!("The plan failed its checks twice:\n{}", problem_list(&problems)))
            }
        };
        ControlFlow::Break(outcome)
    }
}

impl<'a> PlanLoop<'a> {
    pub(super) fn new(env: &'a IntakeEnv<'a>, identifier: &'a str, flow: Flow, texts: &'a TriageTexts) -> Self {
        Self { env, identifier, flow, texts, retry: None }
    }

    fn read_issue(&self) -> Result<IssueText, PlanEnd> {
        let env = self.env;
        if env.dry_run {
            return Err(PlanEnd::Failed("a dry run plans nothing".to_string()));
        }
        let issue = read_again(env, self.identifier).map_err(PlanEnd::Failed)?;
        if newest_counting(env, &issue, |k| matches!(k, RecordKind::Plan)).is_some() {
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

    /// Posts the plan unless the issue holds a counting plan record by now (read again: one may have appeared while the
    /// planner ran).
    fn post_plan(&self, plan: &str) -> PlanEnd {
        let env = self.env;
        let id = self.identifier;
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
        match self.hold_for_approval(&now) {
            Ok(()) => PlanEnd::Posted,
            Err(reason) => PlanEnd::Failed(reason),
        }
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
