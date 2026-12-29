//! Tests of the code flow's preparation and the move to review (Kiln 2f, Task 23): the merge station's preparation is the code
//! flow's own step now; a head the merge station moved is gated again with the green gate, carrying the `Fixes rejection:` lines only
//! while the branch keeps the fix commits; a missing review of the head is the review step's, not a wait for ever.

use crate::implement::text::green_record;

use super::accept::{FLOW, LABEL, accept_json, comments_of, eligible, head, ready, run_of};
use super::code_flow::{Scene, green, handed_back_text, pass_at, red, rig_for};
use super::review_move::{ask_ready, rebased};
use super::*;

/// A code PR that was ready and eligible (`accept::eligible`), but whose records name the head `sha(7)` only, after a rebase moved
/// the head: `green_fixes` are the `Fixes rejection:` lines of its green record.
fn rebased_rig(green_fixes: &[u32]) -> Rig {
    let green_at_old = green_record(&sha(7), green_fixes, "PASS green gate", "built it", None).unwrap();
    let scene = Scene { name: "rebased", wt: Some(sha(7)), pr: Some(sha(7)), records: vec![red(9), green_at_old, pass_at(7)], says: "" };
    let rig = rig_for(&scene, FLOW);
    rig.w.s.borrow_mut().labels.push(LABEL.to_string());
    rebased(&rig);
    rig
}

/// The `green` records of the issue, newest last.
fn greens(rig: &Rig) -> Vec<String> {
    comments_of(rig, "green")
}

fn fixes_lines(record: &str) -> Vec<&str> {
    record.lines().filter(|l| l.starts_with("Fixes rejection:")).collect()
}

fn pushes(rig: &Rig) -> usize {
    rig.w.written().iter().filter(|w| w.starts_with("push ")).count()
}

#[test]
fn a_rebased_code_head_is_gated_again_and_the_record_carries_the_lines_while_the_fix_commits_are_kept() {
    let rig = rebased_rig(&[1]);
    let said = ready(&rig);
    assert!(said.starts_with("again: ") && said.contains("green gate passed"), "{said}");
    assert_eq!(rig.w.called("green"), 1);
    assert_eq!(rig.w.called("gate"), 0, "the docs gate never judges a code PR");
    // The red commit is the one the history has (by its trailer), and the new record names the new head.
    assert_eq!(*rig.w.green_reds.borrow(), [sha(9)]);
    let new = greens(&rig).pop().unwrap();
    assert!(new.contains(&format!("`{}`", sha(1))), "{new}");
    assert_eq!(fixes_lines(&new), ["Fixes rejection: 1"], "{new}");
    // The old green record's sha was asked about against the head, and nothing was pushed (origin has the rebased head).
    assert_eq!(rig.w.s.borrow().ancestors_asked, [(sha(7), sha(1))]);
    assert_eq!(pushes(&rig), 0, "{:?}", rig.w.written());
}

#[test]
fn a_rebase_that_dropped_a_fix_commit_gets_no_fixes_rejection_lines() {
    let rig = rebased_rig(&[1, 2]);
    rig.w.s.borrow_mut().ancestor = Some(false);
    let said = ready(&rig);
    assert!(said.starts_with("again: "), "{said}");
    let new = greens(&rig).pop().unwrap();
    assert!(new.contains(&format!("`{}`", sha(1))), "{new}");
    assert!(fixes_lines(&new).is_empty(), "no line when the history does not keep the fix: {new}");
    assert_eq!(rig.w.s.borrow().ancestors_asked, [(sha(7), sha(1))]);
}

#[test]
fn a_branch_with_no_earlier_green_record_asks_nothing_and_carries_nothing() {
    let scene = Scene { name: "first", wt: Some(sha(1)), pr: Some(sha(1)), records: vec![red(9)], says: "" };
    let rig = rig_for(&scene, FLOW);
    let said = ready(&rig);
    assert!(said.starts_with("again: "), "{said}");
    assert!(fixes_lines(&greens(&rig).pop().unwrap()).is_empty());
    assert!(rig.w.s.borrow().ancestors_asked.is_empty());
}

#[test]
fn a_green_fail_after_a_rebase_does_not_merge() {
    let rig = rebased_rig(&[]);
    rig.w.s.borrow_mut().gates.push_back(GateState::Done { verdict: GateVerdict::Fail("FAIL green\n  problem: a test failed".into()), report: "x".into() });
    let said = ready(&rig);
    // The implementer is sent back with the problem (as the docs gate does for its writer); nothing was moved, accepted or recorded green.
    assert!(!said.starts_with("moved: "), "{said}");
    assert_eq!(rig.w.called("green"), 1);
    assert_eq!(rig.w.called("product_owner"), 0, "the product owner is not asked about a head that fails the gate");
    assert!(greens(&rig).len() == 1, "no green record for the new head: {:?}", greens(&rig));
    assert!(comments_of(&rig, "accepted").is_empty());
    assert!(rig.w.written().iter().all(|w| !w.starts_with("state")), "{:?}", rig.w.written());
    assert_eq!(rig.store.round(ID, GREEN).unwrap(), 1, "the failed round is counted");
}

#[test]
fn a_green_fail_past_rounds_green_is_a_hand_back() {
    let rig = rebased_rig(&[]);
    for _ in 0..=rig.cfg.rounds_green {
        rig.w.s.borrow_mut().gates.push_back(GateState::Done { verdict: GateVerdict::Fail("FAIL green".into()), report: "x".into() });
    }
    let said = (0..=rig.cfg.rounds_green).map(|_| ready(&rig)).last().unwrap();
    assert_eq!(said, "end", "the action ended with the hand-back");
    assert!(handed_back_text(&rig).contains("The green gate failed"), "{}", handed_back_text(&rig));
    assert!(rig.w.written().iter().all(|w| !w.starts_with("state In Review")));
}

#[test]
fn a_code_pr_with_a_green_record_at_the_head_is_not_gated_again() {
    let rig = eligible();
    rig.w.s.borrow_mut().owners.push_back(run_of(accept_json()));
    let said = ready(&rig);
    assert!(said.starts_with("moved: "), "{said}");
    assert_eq!(rig.w.called("green"), 0);
    assert!(rig.w.s.borrow().ancestors_asked.is_empty());
}

#[test]
fn step_zero_accepts_a_code_green_record_at_the_head() {
    // Only a `green` record names a code PR's head: the docs and tests records do not, and with one at the head the checks hold.
    let rig = eligible();
    rig.w.s.borrow_mut().owners.push_back(run_of(accept_json()));
    let said = ready(&rig);
    assert!(said.starts_with("moved: "), "{said}");
    assert!(!said.contains("no green record"), "{said}");
    // The same PR whose only record is a docs one for the head is no code PR that is green.
    let scene = Scene { name: "docs record", wt: Some(sha(7)), pr: Some(sha(7)), records: vec![red(9), pass_at(7)], says: "" };
    let rig = rig_for(&scene, FLOW);
    rig.w.add_comment("bot", &crate::implement::text::docs_record(&sha(7), "PASS docs gate", "wrote it").unwrap());
    rig.w.s.borrow_mut().labels.push(LABEL.to_string());
    let said = ready(&rig);
    assert_eq!(rig.w.called("green"), 1, "a docs record is no proof for a code head: {said}");
}

#[test]
fn an_empty_check_rollup_still_passes_for_a_code_pr() {
    let rig = eligible();
    rig.w.s.borrow_mut().owners.push_back(run_of(accept_json()));
    let mut reading = ReviewReads::pr(&rig.w, 9).unwrap();
    reading.checks.clear();
    rig.w.s.borrow_mut().snapshot = Some(reading);
    let said = ready(&rig);
    assert!(said.starts_with("moved: "), "{said}");
}

#[test]
fn needs_review_at_ready_goes_to_the_review_step() {
    // The merge station rebased the branch: the green gate passed at the new head, but the reviews that count name the old one. The
    // product owner is not asked yet, and the pass does not wait for ever: the reviewer is asked about the head.
    let rig = eligible();
    {
        let mut s = rig.w.s.borrow_mut();
        s.wt = Some(sha(8));
        s.pr.as_mut().unwrap().head = sha(8);
        s.pushed = Some(sha(8));
        s.published.push(sha(8));
        s.linked.push(sha(8));
    }
    rig.w.add_comment("bot", &green(8));
    let said = ready(&rig);
    assert!(said.starts_with("again: "), "{said}");
    assert_eq!(rig.w.called("reviewer"), 1);
    assert_eq!(rig.w.called("product_owner"), 0);
    let reviews: Vec<String> = comments_of(&rig, "review 1");
    assert!(reviews.last().unwrap().contains(&format!("`{}`", sha(8))), "{reviews:?}");
    // The next action finds the review and the product owner is asked.
    rig.w.s.borrow_mut().owners.push_back(run_of(accept_json().replace(&head(), &sha(8))));
    let said = ready(&rig);
    assert!(said.starts_with("moved: "), "{said}");
    assert_eq!(rig.w.called("product_owner"), 1);
    assert_eq!(rig.w.called("reviewer"), 1, "the head is reviewed once");
}

#[test]
fn the_code_flows_prepare_posts_the_pr_record_once_and_asks_the_merge_station() {
    let scene = Scene { name: "PR open", wt: Some(sha(1)), pr: Some(sha(1)), records: vec![red(9), green(1), pass_at(1)], says: "" };
    let rig = rig_for(&scene, FLOW);
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(rig.w.called("prepare"), 1, "the merge station is asked");
    assert_eq!(report.waiting, 1, "{report:?}");
    assert_eq!(comments_of(&rig, "PR").len(), 1, "{:?}", rig.w.written());
    // A second pass reads the record first: no second one.
    rig.run();
    assert_eq!(comments_of(&rig, "PR").len(), 1, "{:?}", rig.w.written());
    assert_eq!(rig.w.called("prepare"), 2);
}

#[test]
fn a_pr_the_app_did_not_open_is_not_prepared_and_no_record_names_it() {
    let scene = Scene { name: "foreign PR", wt: Some(sha(1)), pr: Some(sha(1)), records: vec![red(9), green(1), pass_at(1)], says: "" };
    let rig = rig_for(&scene, FLOW);
    rig.w.s.borrow_mut().pr_bot = false;
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(handed_back_text(&rig).contains("was not opened by the App"), "{}", handed_back_text(&rig));
    assert_eq!(rig.w.called("prepare"), 0);
    assert!(comments_of(&rig, "PR").is_empty());
}

#[test]
fn a_prepared_code_pr_moves_to_review_through_the_whole_pass() {
    let scene = Scene { name: "ready", wt: Some(sha(7)), pr: Some(sha(7)), records: vec![red(9), green(7), pass_at(7)], says: "" };
    let rig = rig_for(&scene, FLOW);
    {
        let mut s = rig.w.s.borrow_mut();
        s.labels.push(LABEL.to_string());
        s.published.push(sha(7));
        s.linked.push(sha(7));
        s.owners.push_back(run_of(accept_json()));
    }
    ask_ready(&rig, 3);
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(rig.w.s.borrow().state, "In Review", "{:?}", rig.w.written());
}

// Plan approval: a new plan is not built until a person has moved the work item out of Plan Review.

mod plan_approval {
    use super::*;
    use kiln_core::history::{Actor, ActorKind, Change, HistoryEvent};

    const REVIEW: &str = "Plan Review";
    const WORKING: &str = "In Progress";
    /// The docs plan in `World::new` is the second comment, at 2000 ms.
    const PLAN_AT: i64 = 2000;

    fn moved(at: i64, kind: ActorKind, from: &str, to: &str) -> HistoryEvent {
        HistoryEvent { at, actor: Actor { id: "bot".into(), kind }, change: Change::State { from: Some(from.into()), to: to.into() } }
    }

    /// A rig whose plans from `from` on need approval, with the history given.
    fn rig_with(from: Option<i64>, history: Option<Vec<HistoryEvent>>) -> Rig {
        let mut rig = Rig::new();
        rig.cfg.place.plan_review = Some(REVIEW.to_string());
        rig.cfg.plan = Ok(crate::config::PlanConfig { enabled: true, require_approval_from: from });
        rig.cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        rig.w.s.borrow_mut().history = history;
        rig
    }

    fn approved_history() -> Vec<HistoryEvent> {
        vec![moved(PLAN_AT + 500, ActorKind::Bot, WORKING, REVIEW), moved(PLAN_AT + 1000, ActorKind::Person, REVIEW, WORKING)]
    }

    #[test]
    fn an_unapproved_new_plan_is_not_built_and_moves_to_plan_review() {
        let rig = rig_with(Some(PLAN_AT), Some(vec![]));
        let report = rig.run();
        assert_eq!(rig.w.written(), ["state Plan Review", "assign ada@example.com", "mention ada@example.com"]);
        assert_eq!(rig.w.called("ensure_workspace"), 0, "no worktree is made: {:?}", rig.w.calls.borrow());
        assert!(rig.w.s.borrow().wt.is_none());
        assert_eq!((report.advanced, report.handed_back, report.waiting), (0, 0, 1), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report.lines.iter().any(|l| l.contains("Plan Review") && l.contains("approval")), "{:?}", report.lines);
    }

    #[test]
    fn a_move_before_the_plan_was_posted_does_not_approve_in_the_pass() {
        // A person moved the work item out of Plan Review before this plan existed; it is not in Plan Review now either.
        let early = vec![moved(PLAN_AT - 500, ActorKind::Bot, WORKING, REVIEW), moved(PLAN_AT - 100, ActorKind::Person, REVIEW, WORKING)];
        let rig = rig_with(Some(PLAN_AT), Some(early));
        rig.run();
        assert_eq!(rig.w.written()[0], "state Plan Review");
        assert_eq!(rig.w.called("ensure_workspace"), 0);
    }

    #[test]
    fn a_work_item_back_in_plan_review_is_not_built() {
        let mut history = approved_history();
        history.push(moved(PLAN_AT + 2000, ActorKind::Bot, WORKING, REVIEW));
        let rig = rig_with(Some(PLAN_AT), Some(history));
        rig.run();
        assert_eq!(rig.w.called("ensure_workspace"), 0);
    }

    #[test]
    fn an_approved_plan_is_built() {
        let rig = rig_with(Some(PLAN_AT), Some(approved_history()));
        let report = rig.run();
        assert_eq!(rig.w.written(), golden());
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(rig.w.called("ensure_workspace") > 0);
    }

    #[test]
    fn a_move_made_by_kilns_own_identity_does_not_approve() {
        // The mover is trusted and a person to the history, but it is the key Kiln itself acts with.
        let rig = rig_with(Some(PLAN_AT), Some(approved_history()));
        rig.w.s.borrow_mut().own_id = Some("bot".into());
        rig.run();
        assert_eq!(rig.w.written()[0], "state Plan Review");
        assert_eq!(rig.w.called("ensure_workspace"), 0);
    }

    #[test]
    fn an_unreadable_viewer_id_does_not_approve() {
        let rig = rig_with(Some(PLAN_AT), Some(approved_history()));
        rig.w.s.borrow_mut().own_id = None;
        let report = rig.run();
        assert!(rig.w.written().is_empty(), "{:?}", rig.w.written());
        assert_eq!(rig.w.called("ensure_workspace"), 0);
        assert!(report.errors.iter().any(|e| e.contains("viewer is unreadable")), "{report:?}");
    }

    #[test]
    fn an_unreadable_history_builds_nothing_and_says_so() {
        let rig = rig_with(Some(PLAN_AT), None);
        let report = rig.run();
        assert!(rig.w.written().is_empty(), "{:?}", rig.w.written());
        assert_eq!(rig.w.called("ensure_workspace"), 0);
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.errors[0].contains("history") && report.errors[0].contains("linear is down"), "{:?}", report.errors);
    }

    #[test]
    fn an_old_plan_is_built_without_approval() {
        let rig = rig_with(Some(PLAN_AT + 1), None);
        let report = rig.run();
        assert_eq!(rig.w.written(), golden());
        assert_eq!(rig.w.called("history"), 0, "an old plan needs no history");
        assert!(report.errors.is_empty(), "{report:?}");
    }

    #[test]
    fn with_no_switch_nothing_is_read_or_held() {
        let rig = rig_with(None, None);
        rig.run();
        assert_eq!((rig.w.written(), rig.w.called("history")), (golden(), 0));
    }

    #[test]
    fn a_task_of_an_approved_specification_is_built_without_approval_and_a_forged_record_is_not() {
        let task = |author: &str| Comment { id: "task".into(), author: author.into(), created_at: 1500, body: "**Factory \u{b7} task** CLM-1".into() };
        // The history is unreadable, and is not asked for.
        let rig = rig_with(Some(PLAN_AT), None);
        rig.w.s.borrow_mut().comments.push(task("bot"));
        let report = rig.run();
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(rig.w.called("ensure_workspace") > 0);
        assert_eq!(rig.w.called("history"), 0);
        let rig = rig_with(Some(PLAN_AT), Some(vec![]));
        rig.w.s.borrow_mut().comments.push(task("mallory"));
        rig.run();
        assert_eq!((rig.w.written()[0].as_str(), rig.w.called("ensure_workspace")), ("state Plan Review", 0));
    }

    #[test]
    fn a_required_approval_with_no_plan_review_state_builds_nothing() {
        let mut rig = rig_with(Some(PLAN_AT), Some(approved_history()));
        rig.cfg.place.plan_review = None;
        let report = rig.run();
        assert_eq!(rig.w.called("ensure_workspace"), 0);
        assert!(report.errors.iter().any(|e| e.contains("linear.states.planReview")), "{report:?}");
    }
}
