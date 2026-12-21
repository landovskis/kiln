//! Tests of the code flow's preparation and the move to review (Kiln 2f, Task 23): the merge station's preparation is the code
//! flow's own step now; a head the merge station moved is gated again with the green gate, carrying the `Fixes rejection:` lines only
//! while the branch keeps the fix commits; a missing review of the head is the review step's, not a wait for ever.

use kiln_core::implement_text::{green_record, review_record};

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
    rig.w.add_comment("bot", &kiln_core::implement_text::docs_record(&sha(7), "PASS docs gate", "wrote it").unwrap());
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

// ------------------------------------------------------------------------------------ the PR's words after a rebase

/// A code PR whose review of `sha(7)` said `stored` and `notes`, then moved by a rebase to a head nobody reviewed.
fn reviewed_then_rebased(stored: bool, notes: &str) -> Rig {
    let review = review_record(1, Verdict::Pass, &sha(7), stored, &[], notes).unwrap();
    let scene = Scene { name: "reviewed, rebased", wt: Some(sha(7)), pr: Some(sha(7)), records: vec![red(9), green(7), review], says: "" };
    let rig = rig_for(&scene, FLOW);
    rebased(&rig);
    ask_ready(&rig, 12);
    rig
}

/// The PR's body when the issue moved to review: the last one written, which was before the move.
fn body_at_review(rig: &Rig) -> String {
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(rig.w.written().last().map(String::as_str), Some("state In Review"), "{:?}", rig.w.written());
    rig.w.bodies.borrow().last().cloned().unwrap()
}

const STORES: &str = "The review says the change alters stored data.";

#[test]
fn a_rebased_pr_keeps_the_reviews_notes_and_its_stored_data_line() {
    // The product owner may not judge it (no label), so nothing reviews the new head and a person is asked with what is there.
    let rig = reviewed_then_rebased(true, "mind the cache");
    let body = body_at_review(&rig);
    assert_eq!(rig.w.called("reviewer"), 0);
    assert!(body.contains(STORES) && body.contains("mind the cache"), "{body}");
    assert!(body.contains(&format!("The review read the commit {}; the branch was rebased", &sha(7)[..12])), "the commit reviewed: {body}");
}

#[test]
fn a_review_of_the_rebased_head_is_in_the_body_before_a_person_is_asked() {
    let rig = reviewed_then_rebased(false, "an old note");
    rig.w.s.borrow_mut().labels.push(LABEL.to_string());
    let answer = ReviewerAnswer { verdict: ReviewVerdict::Pass, findings: vec![], test_notes: "a new note".into(), changes_stored_data: true };
    rig.w.s.borrow_mut().reviewers.push_back(Ran::Done(answer));
    let body = body_at_review(&rig);
    assert_eq!(rig.w.called("reviewer"), 1, "the new head was reviewed");
    assert!(body.contains(STORES) && body.contains("a new note"), "{body}");
    assert!(!body.contains("an old note") && !body.contains("The review read the commit"), "{body}");
    assert_eq!(rig.w.written().iter().filter(|w| w.starts_with("pr edit")).count(), 2, "once for the head, once for its review");
}

#[test]
fn a_kill_at_any_write_after_a_rebase_still_ends_with_the_reviews_words_in_the_body() {
    let writes = {
        let rig = reviewed_then_rebased(false, "");
        rig.w.s.borrow_mut().labels.push(LABEL.to_string());
        rig.w.s.borrow_mut().reviewers.push_back(Ran::Done(stores_data()));
        body_at_review(&rig);
        rig.w.written().len()
    };
    for n in 1..writes {
        let rig = reviewed_then_rebased(false, "");
        rig.w.s.borrow_mut().labels.push(LABEL.to_string());
        rig.w.s.borrow_mut().reviewers.push_back(Ran::Done(stores_data()));
        rig.w.kill_after.set(Some(n));
        assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err(), "{n}");
        rig.w.kill_after.set(None);
        let body = body_at_review(&rig);
        assert!(body.contains(STORES), "killed after write {n}: {body}");
    }
}

fn stores_data() -> ReviewerAnswer {
    ReviewerAnswer { verdict: ReviewVerdict::Pass, findings: vec![], test_notes: String::new(), changes_stored_data: true }
}
