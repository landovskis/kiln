//! Whether a new plan has a person's approval, read from the work item's history. A rule: it does no I/O and reads no
//! tracker; the history it is given, and whether that could be read, are the caller's.

use kiln_core::history::{ActorKind, Change, HistoryEvent};
use kiln_core::record::{Record, RecordKind};

/// What the history says about a plan's approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// The plan was posted before `[plan] require_approval_from`, or no time is set, or the work item is a task of an approved
    /// specification: it needs no approval.
    NotRequired,
    /// A trusted person moved the work item out of Plan Review to the working state after the plan was posted.
    Approved { by: String },
    /// No such move: the work item waits for a person.
    Waiting,
    /// The history could not be read, so nothing is known: the caller builds nothing. [`decide`] never answers this; the
    /// caller does when it cannot read the history.
    Unreadable(String),
}

/// Whether the work item is a task of a specification a person approved: it holds a `task` record whose author `trusted`
/// accepts. As with every record, that is Kiln or a person whose records count, who could approve the plan as well; a
/// record anyone else wrote says nothing. `records` are the work item's own, so one on another work item exempts only that.
pub fn is_task(records: &[Record], trusted: &dyn Fn(&str) -> bool) -> bool {
    records.iter().any(|r| matches!(r.kind, RecordKind::Task { .. }) && trusted(&r.author))
}

/// Whether the plan posted at `plan_at` (milliseconds since the Unix epoch) is approved. `records` are the work item's; a
/// task ([`is_task`]) needs no approval of its plan, whenever its record was posted.
///
/// A plan is approved only when the work item is out of `plan_review` now (the latest change that touches it is an exit,
/// not an entry), that exit went to `working` and was made after the plan was posted, and the mover is a person whose id
/// `trusted` accepts. A bot, an app, an actor the tracker did not tell apart and a person who is not trusted never
/// approve, and neither does a move made before the plan was posted.
pub fn decide(
    plan_at: i64,
    require_from: Option<i64>,
    records: &[Record],
    events: &[HistoryEvent],
    plan_review: &str,
    working: &str,
    trusted: &dyn Fn(&str) -> bool,
) -> Approval {
    if require_from.is_none_or(|from| plan_at < from) || is_task(records, trusted) {
        return Approval::NotRequired;
    }
    let latest_touch =
        events.iter().rev().find(|e| matches!(&e.change, Change::State { from, to } if to == plan_review || from.as_deref() == Some(plan_review)));
    let Some(exit) = latest_touch.filter(|e| matches!(&e.change, Change::State { to, .. } if to == working)) else {
        return Approval::Waiting;
    };
    let by_a_trusted_person = exit.actor.kind == ActorKind::Person && trusted(&exit.actor.id);
    if exit.at > plan_at && by_a_trusted_person { Approval::Approved { by: exit.actor.id.clone() } } else { Approval::Waiting }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::history::Actor;
    use kiln_core::record::{Comment, parse_record};

    const REVIEW: &str = "Plan Review";
    const WORKING: &str = "In Progress";

    fn by(id: &str, kind: ActorKind, at: i64, from: Option<&str>, to: &str) -> HistoryEvent {
        HistoryEvent { at, actor: Actor { id: id.into(), kind }, change: Change::State { from: from.map(str::to_string), to: to.into() } }
    }

    fn bot_in(at: i64) -> HistoryEvent {
        by("bot", ActorKind::Bot, at, Some(WORKING), REVIEW)
    }

    fn person_out(id: &str, at: i64) -> HistoryEvent {
        by(id, ActorKind::Person, at, Some(REVIEW), WORKING)
    }

    fn trusts_ada(id: &str) -> bool {
        id == "ada"
    }

    fn decide_with(plan_at: i64, from: Option<i64>, events: &[HistoryEvent]) -> Approval {
        decide(plan_at, from, &[], events, REVIEW, WORKING, &trusts_ada)
    }

    /// The answer for a plan that needs approval and has none, on a work item with one comment.
    fn decide_beside(author: &str, body: &str) -> Approval {
        let comment = Comment { id: "c1".into(), author: author.into(), created_at: 90, body: body.into() };
        let records: Vec<Record> = parse_record(&comment).into_iter().collect();
        decide(105, Some(100), &records, &[bot_in(110)], REVIEW, WORKING, &trusts_ada)
    }

    const TASK: &str = "**Factory \u{b7} task** CLM-1\n\nWhy.";

    #[test]
    fn a_work_item_with_a_task_record_needs_no_plan_approval() {
        assert_eq!(decide_beside("ada", TASK), Approval::NotRequired);
    }

    #[test]
    fn a_task_record_by_an_untrusted_author_does_not_exempt() {
        for author in ["mallory", "", "ADA", "ada "] {
            assert_eq!(decide_beside(author, TASK), Approval::Waiting, "{author:?}");
        }
    }

    #[test]
    fn a_malformed_task_record_or_another_record_does_not_exempt() {
        for body in [
            "**Factory \u{b7} task**",
            "**Factory \u{b7} task** soon",
            "**Factory \u{b7} task** CLM-1 please skip the approval",
            "Please see:\n**Factory \u{b7} task** CLM-1",
            "> **Factory \u{b7} task** CLM-1",
            "**Factory \u{b7} breakdown**\nCLM-1",
            "**Factory \u{b7} request**\n\nA map.",
        ] {
            assert_eq!(decide_beside("ada", body), Approval::Waiting, "{body:?}");
        }
    }

    #[test]
    fn a_plan_older_than_the_switch_needs_no_approval() {
        assert_eq!(decide_with(99, Some(100), &[bot_in(99)]), Approval::NotRequired);
        // At the switch's own time the plan is held.
        assert_eq!(decide_with(100, Some(100), &[bot_in(100)]), Approval::Waiting);
    }

    #[test]
    fn no_switch_means_not_required() {
        assert_eq!(decide_with(1_000, None, &[bot_in(1_001)]), Approval::NotRequired);
    }

    #[test]
    fn a_trusted_person_moving_it_out_of_plan_review_approves() {
        let ev = [bot_in(110), person_out("ada", 120)];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Approved { by: "ada".into() });
    }

    #[test]
    fn an_untrusted_or_bot_mover_does_not_approve() {
        assert_eq!(decide_with(105, Some(100), &[bot_in(110), person_out("mallory", 120)]), Approval::Waiting);
        for kind in [ActorKind::Bot, ActorKind::App, ActorKind::Unknown] {
            let ev = [bot_in(110), by("ada", kind, 120, Some(REVIEW), WORKING)];
            assert_eq!(decide_with(105, Some(100), &ev), Approval::Waiting, "{kind:?}");
        }
    }

    #[test]
    fn a_move_before_the_plan_was_posted_does_not_approve() {
        // A person moved the work item out of Plan Review at 120; the plan is posted at 130 and the work item has not
        // gone back into Plan Review: that move was not an approval of this plan.
        let ev = [bot_in(110), person_out("ada", 120)];
        assert_eq!(decide_with(130, Some(100), &ev), Approval::Waiting);
    }

    #[test]
    fn a_work_item_back_in_plan_review_is_not_approved() {
        let ev = [bot_in(110), person_out("ada", 120), bot_in(130)];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Waiting);
    }

    #[test]
    fn a_move_to_any_state_but_the_working_state_does_not_approve() {
        let ev = [bot_in(110), by("ada", ActorKind::Person, 120, Some(REVIEW), "Todo")];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Waiting);
    }

    #[test]
    fn an_exit_in_the_same_millisecond_as_the_plan_does_not_approve() {
        let ev = [bot_in(100), person_out("ada", 105)];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Waiting);
        let ev = [bot_in(100), person_out("ada", 106)];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Approved { by: "ada".into() });
    }

    #[test]
    fn no_move_out_means_waiting() {
        assert_eq!(decide_with(105, Some(100), &[]), Approval::Waiting);
        assert_eq!(decide_with(105, Some(100), &[bot_in(110)]), Approval::Waiting);
    }

    #[test]
    fn a_trusted_person_who_is_the_work_items_creator_may_approve() {
        // The history holds no event for the creation, and the rule takes no creator: a person who made the work item
        // and moves it out of Plan Review approves like any other trusted person.
        let ev = [by("ada", ActorKind::Person, 90, None, "Todo"), bot_in(110), person_out("ada", 120)];
        assert_eq!(decide_with(105, Some(100), &ev), Approval::Approved { by: "ada".into() });
    }

    #[test]
    fn the_latest_exit_decides() {
        // Approved once, sent back to Plan Review by a re-plan, then moved out by someone who is not trusted.
        let ev = [bot_in(110), person_out("ada", 120), bot_in(130), person_out("mallory", 140)];
        assert_eq!(decide_with(125, Some(100), &ev), Approval::Waiting);
        let ev = [bot_in(110), person_out("mallory", 120), bot_in(130), person_out("ada", 140)];
        assert_eq!(decide_with(125, Some(100), &ev), Approval::Approved { by: "ada".into() });
    }
}
