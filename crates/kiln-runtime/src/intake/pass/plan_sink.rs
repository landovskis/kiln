use kiln_core::record::{Record, RecordKind, parse_record};
use kiln_core::task::Check;

use crate::intake::{intake_text, plan_approval};
use crate::shared::source::IssueText;

use super::{IntakeEnv, PlanEnd, newest_counting, read_again, write_hand_back};

enum PlanRecord {
    Unread,
    Missing(IssueText),
    Existing,
    Posted,
    Unreadable(String),
}

/// The plan record for one item. The planner uses the first snapshot, and the post uses the second.
pub(crate) trait PlanSink {
    fn identifier(&self) -> &str;
    /// Refresh the snapshot before planning and before posting. A posted record remains final for this run.
    fn refresh(&mut self);
    /// The current issue or the outcome that prevents planning.
    fn issue(&self) -> Result<&IssueText, PlanEnd>;
    /// Whether a counting plan record already exists.
    fn check(&self) -> Check;
    /// Distinguishes a new post from a record found on the second read.
    fn outcome(&self) -> PlanEnd;
    fn post(&mut self, plan: &str) -> Result<(), String>;
    fn hand_back(&self, label: &str, text: &str) -> PlanEnd;
}

pub(super) struct TrackerPlanSink<'a> {
    env: &'a IntakeEnv<'a>,
    identifier: &'a str,
    record: PlanRecord,
}

impl<'a> TrackerPlanSink<'a> {
    pub(super) fn new(env: &'a IntakeEnv<'a>, identifier: &'a str) -> Self {
        Self { env, identifier, record: PlanRecord::Unread }
    }
}

impl PlanSink for TrackerPlanSink<'_> {
    fn identifier(&self) -> &str {
        self.identifier
    }

    fn refresh(&mut self) {
        // The runner also requests a reread after posting. A successful write establishes the record.
        if matches!(self.record, PlanRecord::Posted) {
            return;
        }
        self.record = match read_again(self.env, self.identifier) {
            Ok(issue) if newest_counting(self.env, &issue, |k| matches!(k, RecordKind::Plan)).is_some() => PlanRecord::Existing,
            Ok(issue) => PlanRecord::Missing(issue),
            Err(reason) => PlanRecord::Unreadable(reason),
        };
    }

    fn issue(&self) -> Result<&IssueText, PlanEnd> {
        match &self.record {
            PlanRecord::Missing(issue) => Ok(issue),
            PlanRecord::Existing | PlanRecord::Posted => Err(PlanEnd::AlreadyPlanned),
            PlanRecord::Unreadable(reason) => Err(PlanEnd::Failed(reason.clone())),
            PlanRecord::Unread => Err(PlanEnd::Failed("the issue has not been read".into())),
        }
    }

    fn check(&self) -> Check {
        match &self.record {
            PlanRecord::Missing(_) => Check::NotPassed("no plan record".into()),
            PlanRecord::Existing | PlanRecord::Posted => Check::Passed,
            PlanRecord::Unreadable(reason) => Check::Running(reason.clone()),
            PlanRecord::Unread => Check::Running("the issue has not been read".into()),
        }
    }

    fn outcome(&self) -> PlanEnd {
        match self.record {
            PlanRecord::Existing => PlanEnd::AlreadyPlanned,
            PlanRecord::Posted => PlanEnd::Posted,
            _ => PlanEnd::Failed("the plan record gate did not pass".into()),
        }
    }

    fn post(&mut self, plan: &str) -> Result<(), String> {
        let PlanRecord::Missing(issue) = &self.record else {
            return Err("no issue ready for a plan".into());
        };
        let id = self.identifier;
        self.env.writer.post_comment(id, &intake_text::plan(plan)).map_err(|e| format!("{id}: the plan could not be posted: {e}"))?;
        let result = self.hold_for_approval(issue);
        self.record = PlanRecord::Posted;
        result
    }

    fn hand_back(&self, label: &str, text: &str) -> PlanEnd {
        match write_hand_back(self.env, self.identifier, "plan", label, text, false) {
            Ok(text) => PlanEnd::HandedBack(text),
            Err(reason) => PlanEnd::Failed(reason),
        }
    }
}

impl TrackerPlanSink<'_> {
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
