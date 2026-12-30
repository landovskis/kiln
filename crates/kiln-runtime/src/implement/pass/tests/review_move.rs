//! Tests of the move to review: what a prepared PR must hold, read afresh, before the issue leaves the implement loop.

use kiln_core::approval::ReviewState;

use super::*;

const READY: PrepOutcome = PrepOutcome::Ready;

/// A rig whose merge station finds the PR ready every time it is asked.
fn ready_rig() -> Rig {
    let rig = Rig::new();
    ask_ready(&rig, 6);
    rig
}

pub(super) fn ask_ready(rig: &Rig, times: usize) {
    rig.w.s.borrow_mut().prepares.extend(std::iter::repeat_n(READY, times));
}

fn state_writes(rig: &Rig) -> Vec<String> {
    rig.w.written().into_iter().filter(|w| w.starts_with("state")).collect()
}

fn review_state() -> String {
    "state In Review".to_string()
}

/// The move to review and what follows it: the person of the pull gate is assigned and mentioned (`Rig::new` has one).
fn moved() -> Vec<String> {
    vec![review_state(), "assign ada@example.com".to_string(), "mention ada@example.com".to_string()]
}

/// What happens in the world once the merge station has answered `Ready`, before the pass reads it again.
fn meanwhile(rig: &Rig, change: impl Fn(&World) + 'static) {
    *rig.w.on_ready.borrow_mut() = Some(Box::new(change));
}

/// What GitHub reads, changed by `tweak`.
fn github_reads(rig: &Rig, tweak: fn(&mut PrReading)) {
    meanwhile(rig, move |w| {
        let mut reading = ReviewReads::pr(w, 9).unwrap();
        tweak(&mut reading);
        w.s.borrow_mut().snapshot = Some(reading);
    });
}

fn check(name: &str, status: &str, conclusion: &str) -> RollupCheck {
    RollupCheck { name: name.into(), status: status.into(), conclusion: conclusion.into() }
}

/// The merge station rebased the branch and pushed it: the head is the next one, which no record and no evidence names.
pub(super) fn rebased(rig: &Rig) {
    let mut s = rig.w.s.borrow_mut();
    s.made += 1;
    let head = sha(s.made);
    s.wt = Some(head.clone());
    s.pushed = Some(head.clone());
    s.pr.as_mut().unwrap().head = head;
}

/// The issue stays where it is: no state change, no label, no comment; the report says why, as a wait or a hand-back.
fn stays(rig: &Rig, report: &ImplementReport, said: &str, handed_back: bool) {
    assert_eq!(state_writes(rig), Vec::<String>::new(), "{:?}", rig.w.written());
    assert_eq!(rig.w.s.borrow().state, "", "the issue was moved");
    assert!(report.errors.is_empty(), "{report:?}");
    let lines = report.lines.join("\n");
    assert!(lines.contains(said), "{said:?} not in {lines}");
    if handed_back {
        assert_eq!((report.handed_back, report.waiting), (1, 0), "{report:?}");
    } else {
        assert_eq!((report.handed_back, report.waiting), (0, 1), "{report:?}");
        // A wait writes nothing but what the pass had written before it.
        assert_eq!(rig.w.written(), golden(), "{:?}", rig.w.written());
    }
}

/// The writes a walkthrough for `H1` makes: the PR comment, then the record.
fn walkthrough_writes() -> Vec<String> {
    vec![format!("pr comment walkthrough for H1\n\n{WALKTHROUGH}\n"), "comment **Factory \u{b7} walkthrough** `H1`".to_string()]
}

#[test]
fn a_prepared_pr_gets_a_walkthrough_before_it_moves_to_review() {
    let rig = ready_rig();
    let report = rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
    assert_eq!(rig.w.called("walkthrough"), 1);
    assert_eq!(*rig.w.walkthrough_seen.borrow(), [1]);
    assert_eq!(rig.w.s.borrow().state, "In Review");
    assert!(report.errors.is_empty() && report.advanced == 1 && report.handed_back == 0, "{report:?}");
}

#[test]
fn an_existing_walkthrough_at_the_head_is_not_written_again() {
    let rig = ready_rig();
    meanwhile(&rig, |w| w.add_comment("bot", &implement_text::walkthrough_record(&sha(1))));
    let report = rig.run();
    let mut want = golden();
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
    assert_eq!(rig.w.called("walkthrough"), 0, "the station is not asked");
    assert!(report.errors.is_empty() && report.advanced == 1, "{report:?}");
}

#[test]
fn a_new_head_gets_a_new_walkthrough() {
    // A walkthrough exists, for the head before the rebase: it is no walkthrough of this one.
    let rig = ready_rig();
    meanwhile(&rig, |w| w.add_comment("bot", &implement_text::walkthrough_record(&sha(9))));
    let report = rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
    assert_eq!(rig.w.called("walkthrough"), 1);
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn a_walkthrough_refused_after_the_round_limit_hands_back() {
    let rig = ready_rig();
    rig.w.s.borrow_mut().walkthroughs.extend([Reply::Bad("the walkthrough is blank".into()), Reply::Bad("the walkthrough is blank".into())]);
    let report = rig.run();
    assert_eq!(rig.w.called("walkthrough"), 2, "asked once more, not a third time");
    assert_eq!(*rig.w.walkthrough_seen.borrow(), [1, 2]);
    assert_eq!((report.handed_back, report.waiting), (1, 0), "{report:?}");
    let writes = rig.w.written();
    assert!(!writes.iter().any(|w| w.starts_with("pr comment") || w.contains("walkthrough**") || w == &review_state()), "{writes:?}");
    assert!(writes.iter().any(|w| w.contains("handed back")), "{writes:?}");
    assert_ne!(rig.w.s.borrow().state, "In Review");
}

#[test]
fn a_secret_in_the_walkthrough_never_reaches_the_pr_comment() {
    let rig = ready_rig();
    rig.secrets.borrow_mut().push("s3cr3t-token-value".to_string());
    rig.w.s.borrow_mut().walkthroughs.push_back(Reply::Done(WalkthroughAnswer { walkthrough: "## What changed\n- uses s3cr3t-token-value".into() }));
    rig.run();
    let comment = rig.w.written().into_iter().find(|w| w.starts_with("pr comment")).expect("a PR comment");
    assert!(comment.contains("## What changed"), "{comment}");
    assert!(!comment.contains("s3cr3t-token-value"), "{comment}");
}

#[test]
fn two_oversized_walkthroughs_hand_back_and_post_no_comment() {
    let rig = ready_rig();
    let big = || Reply::Bad(crate::implement::answers::parse_walkthrough(&serde_json::json!({ "walkthrough": "x".repeat(70_000) }).to_string()).unwrap_err());
    rig.w.s.borrow_mut().walkthroughs.extend([big(), big()]);
    let report = rig.run();
    assert_eq!(rig.w.called("walkthrough"), 2);
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(!rig.w.written().iter().any(|w| w.starts_with("pr comment")), "{:?}", rig.w.written());
}

#[test]
fn with_no_notify_section_the_move_to_review_notifies_and_hands_back_nobody() {
    let mut rig = ready_rig();
    rig.cfg.notify = Ok(crate::notify::config::NotifyConfig::default());
    let report = rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.push(review_state());
    assert_eq!(rig.w.written(), want);
    assert!(rig.w.s.borrow().labels.is_empty());
    assert_eq!(rig.w.s.borrow().state, "In Review");
    assert!(report.errors.is_empty() && report.handed_back == 0, "{report:?}");
}

#[test]
fn a_notify_section_that_names_no_person_for_the_pull_gate_hands_back_after_the_move() {
    let mut rig = ready_rig();
    rig.cfg.notify = Ok(crate::notify::config::NotifyConfig { configured: true, plan: Some("ada@example.com".into()), ..Default::default() });
    rig.run();
    let writes = rig.w.written();
    let n = writes.len();
    assert_eq!(writes[n - 3], review_state(), "{writes:?}");
    assert!(writes[n - 2].starts_with("label+"), "{writes:?}");
    assert!(writes[n - 1].contains("handed back") && writes[n - 1].contains("(notify)"), "{writes:?}");
}

#[test]
fn a_pass_killed_between_the_pr_comment_and_the_record_posts_the_record_once_and_the_comment_again() {
    let rig = ready_rig();
    // Write 7 is the PR comment: it applies, then the pass dies before the record.
    rig.w.kill_after.set(Some(golden().len() + 1));
    assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err());
    assert_eq!(rig.w.written().last().unwrap(), &walkthrough_writes()[0]);
    rig.w.kill_after.set(None);
    let report = rig.run();
    let writes = rig.w.written();
    // Known and bounded: the comment is posted again (each begins `walkthrough for H1`, so a reader sees the duplicate), the
    // record and the move once.
    assert_eq!(writes.iter().filter(|w| w.starts_with("pr comment walkthrough for H1\n")).count(), 2, "{writes:?}");
    assert_eq!(writes.iter().filter(|w| w.starts_with("comment **Factory \u{b7} walkthrough**")).count(), 1, "{writes:?}");
    assert_eq!(writes.iter().filter(|w| w.as_str() == review_state()).count(), 1, "{writes:?}");
    assert_eq!(writes[writes.len() - 3..], moved());
    assert!(report.errors.is_empty(), "{report:?}");
    // Nothing more once it is in review.
    ask_ready(&rig, 1);
    rig.run();
    assert_eq!(rig.w.written(), writes);
}

#[test]
fn a_notification_that_fails_after_the_move_to_review_is_reported_and_leaves_the_move() {
    let rig = ready_rig();
    // The write after the state is the assignment of the pull gate's person.
    rig.w.fail_at.set(Some(golden().len() + walkthrough_writes().len() + 2));
    let report = rig.run();
    assert!(report.errors.iter().any(|e| e.contains("could not be assigned")), "{report:?}");
    assert_eq!(report.handed_back, 0, "{report:?}");
    assert_eq!(rig.w.s.borrow().state, "In Review");
    let writes = rig.w.written();
    assert_eq!(writes[writes.len() - 2..], [review_state(), "mention ada@example.com".to_string()], "the person is told all the same: {writes:?}");
}

#[test]
fn a_pass_killed_between_the_move_to_review_and_its_notification_does_not_notify_later() {
    // Known and bounded, as for the plan gate: the notification is best-effort and follows the move, so a kill between them loses it
    // (the issue is in review, which the pass does not list again; the reminders of the sweep find it later).
    let rig = ready_rig();
    rig.w.kill_after.set(Some(golden().len() + walkthrough_writes().len() + 1));
    assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err());
    assert_eq!(rig.w.written().last().unwrap(), &review_state());
    rig.w.kill_after.set(None);
    ask_ready(&rig, 3);
    rig.run();
    assert_eq!(rig.w.written().last().unwrap(), &review_state());
}

#[test]
fn a_prepared_pr_moves_to_review_with_no_label_and_no_comment() {
    let rig = ready_rig();
    let report = rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
    assert!(rig.w.s.borrow().labels.is_empty());
    assert_eq!(rig.w.s.borrow().state, "In Review");
    assert!(report.errors.is_empty() && report.advanced == 1 && report.waiting == 0 && report.handed_back == 0, "{report:?}");
    assert!(report.lines.iter().any(|l| l.contains("moved to In Review")), "{:?}", report.lines);
    // The issue is in review now: the next pass does not list it.
    ask_ready(&rig, 1);
    rig.run();
    assert_eq!(rig.w.written(), want);
}

#[test]
fn a_pr_that_is_not_ready_leaves_the_issue_for_the_next_pass() {
    let rig = Rig::new();
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(report.waiting, 1, "{report:?}");
    assert_eq!(rig.w.called("review_reads pr"), 0, "nothing is read for the move until the merge station says ready");
}

#[test]
fn an_issue_that_is_no_longer_working_is_not_moved() {
    let rig = ready_rig();
    meanwhile(&rig, |w| w.s.borrow_mut().state = "Backlog".into());
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(rig.w.s.borrow().state, "Backlog");
    assert!(report.lines.join("\n").contains("is in Backlog"), "{report:?}");
    assert_eq!((report.handed_back, report.waiting), (0, 1));
}

#[test]
fn an_issue_that_is_in_review_already_is_not_moved_again() {
    let rig = ready_rig();
    meanwhile(&rig, |w| w.s.borrow_mut().state = "In Review".into());
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new(), "a fresh read shows it in review: nothing is written");
    assert!(report.errors.is_empty() && report.handed_back == 0, "{report:?}");
    assert!(report.lines.iter().any(|l| l.contains("in review already")), "{:?}", report.lines);
}

#[test]
fn each_wait_label_keeps_the_issue_where_it_is() {
    let labels = ["S-needs-review", "S-needs-setup", "S-deploy-failed", "S-blocked"];
    for label in labels {
        let mut rig = ready_rig();
        rig.cfg.place.wait_labels = labels.iter().map(|l| l.to_string()).collect();
        meanwhile(&rig, move |w| w.s.borrow_mut().labels.push(label.to_string()));
        let report = rig.run();
        assert_eq!(state_writes(&rig), Vec::<String>::new(), "{label}");
        assert!(report.lines.join("\n").contains(&format!("carries the label {label}")), "{label}: {report:?}");
        assert_eq!((report.handed_back, report.waiting), (0, 1), "{label}");
    }
}

#[test]
fn a_pr_that_is_no_longer_open_is_a_hand_back() {
    let rig = ready_rig();
    github_reads(&rig, |r| r.state = "CLOSED".into());
    let report = rig.run();
    stays(&rig, &report, "is CLOSED, not open", true);
}

#[test]
fn a_pr_the_app_did_not_open_is_a_hand_back() {
    let rig = ready_rig();
    github_reads(&rig, |r| r.author_is_bot = false);
    let report = rig.run();
    stays(&rig, &report, "was not opened by the App", true);
}

#[test]
fn a_pr_that_moved_on_github_leaves_the_worktree_behind_for_the_next_pass() {
    let rig = ready_rig();
    github_reads(&rig, |r| r.head = sha(7));
    let report = rig.run();
    stays(&rig, &report, "is at", false);
}

#[test]
fn a_worktree_that_moved_is_read_again_before_anything_is_decided() {
    let rig = ready_rig();
    meanwhile(&rig, |w| w.s.borrow_mut().wt = Some(sha(5)));
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    // The next action finds the worktree ahead of the PR: the gate is read at the new head, the PR is left behind for the merge
    // station's push, and the issue waits (a hand-back is for what a person must look at).
    assert_eq!((report.handed_back, report.waiting), (0, 1), "{report:?}");
}

#[test]
fn a_pr_that_is_not_clean_waits() {
    for merge_state in ["BEHIND", "BLOCKED", "UNKNOWN", "DIRTY", "UNSTABLE"] {
        let rig = ready_rig();
        meanwhile(&rig, move |w| {
            let mut reading = ReviewReads::pr(w, 9).unwrap();
            reading.merge_state = merge_state.into();
            w.s.borrow_mut().snapshot = Some(reading);
        });
        let report = rig.run();
        stays(&rig, &report, &format!("reads {merge_state}, not CLEAN"), false);
    }
}

#[test]
fn a_check_that_is_still_running_waits() {
    let rig = ready_rig();
    github_reads(&rig, |r| r.checks.push(check("Documentation", "IN_PROGRESS", "")));
    let report = rig.run();
    stays(&rig, &report, "check Documentation is not complete", false);
}

#[test]
fn a_check_that_failed_waits_and_a_skipped_or_neutral_one_does_not() {
    let rig = ready_rig();
    github_reads(&rig, |r| r.checks.push(check("Sonar", "COMPLETED", "FAILURE")));
    let report = rig.run();
    stays(&rig, &report, "check Sonar ended in FAILURE", false);
    let rig = ready_rig();
    github_reads(&rig, |r| {
        r.checks.push(check("Deploy preview", "COMPLETED", "SKIPPED"));
        r.checks.push(check("Lint", "COMPLETED", "NEUTRAL"));
    });
    rig.run();
    assert_eq!(state_writes(&rig), [review_state()]);
}

#[test]
fn a_docs_only_pr_with_no_check_at_all_moves_to_review_exactly_once() {
    // Only documentation changed, so no check is required and the rollup is empty; the merge station judged that and said ready.
    let rig = ready_rig();
    github_reads(&rig, |r| r.checks.clear());
    let report = rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
    assert!(report.errors.is_empty() && report.waiting == 0 && report.handed_back == 0, "{report:?}");
    ask_ready(&rig, 3);
    rig.run();
    assert_eq!(state_writes(&rig), [review_state()]);
}

#[test]
fn a_changes_requested_review_waits() {
    let rig = ready_rig();
    rig.w.s.borrow_mut().reviews.push(Review {
        user_id: 5,
        login: "alex".into(),
        user_type: "User".into(),
        association: "OWNER".into(),
        state: ReviewState::ChangesRequested,
        commit_id: sha(1),
        submitted_at: 50,
    });
    let report = rig.run();
    stays(&rig, &report, "asked for changes", false);
}

#[test]
fn reviews_that_cannot_be_read_move_nothing_and_are_reported() {
    let rig = ready_rig();
    rig.w.s.borrow_mut().review_reads_fail = true;
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].contains("reviews") && report.errors[0].contains("github is down"), "{}", report.errors[0]);
}

#[test]
fn a_deferred_record_from_anyone_waits() {
    for author in ["bot", "stranger"] {
        let rig = ready_rig();
        meanwhile(&rig, move |w| w.add_comment(author, &format!("**Factory \u{b7} deferred** `{}`", sha(1))));
        let report = rig.run();
        stays(&rig, &report, "a deferred record", false);
    }
}

#[test]
fn evidence_that_cannot_be_had_again_is_a_hand_back() {
    let rig = Rig::new();
    rig.run();
    rebased(&rig);
    ask_ready(&rig, 6);
    rig.w.s.borrow_mut().captures.push_back(Err(CaptureError::Gap("no page changed".into())));
    let report = rig.run();
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("The evidence cannot be had"));
}

#[test]
fn a_pr_body_that_never_gets_its_evidence_link_is_edited_once_then_handed_back() {
    let rig = Rig::new();
    rig.run();
    rebased(&rig);
    rig.w.s.borrow_mut().edit_noop = true;
    ask_ready(&rig, 8);
    let report = rig.run();
    let w = rig.w.written();
    assert_eq!(w.iter().filter(|x| x.starts_with("pr edit")).count(), 1, "{w:?}");
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(report.handed_back, 1, "{report:?}");
    let last = rig.w.s.borrow().comments.last().unwrap().body.clone();
    assert!(last.contains("does not link"), "{last}");
}

#[test]
fn evidence_that_is_never_seen_on_the_branch_is_published_once_then_handed_back() {
    // The evidence branch shows no file, whatever was published: the body is edited once for the head, and the next
    // pass hands back instead of publishing and editing again, every pass for ever.
    let rig = Rig::new();
    rig.run();
    rebased(&rig);
    rig.w.s.borrow_mut().files_hidden = true;
    ask_ready(&rig, 8);
    let report = rig.run();
    let w = rig.w.written();
    assert_eq!(w.iter().filter(|x| *x == "evidence H2").count(), 1, "{w:?}");
    assert_eq!(w.iter().filter(|x| x.starts_with("pr edit")).count(), 1, "{w:?}");
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(rig.w.s.borrow().comments.last().unwrap().body.contains("does not link"));
}

#[test]
fn only_files_of_the_evidence_itself_count_as_evidence() {
    assert!(!to_review::has_evidence(&[]));
    assert!(!to_review::has_evidence(&["accept-1/judging.png".to_string(), "accept-2/x.txt".to_string()]));
    assert!(to_review::has_evidence(&["accept-1/judging.png".to_string(), "01-gate-report.txt".to_string()]));
}

#[test]
fn a_head_that_moved_after_the_rebase_reruns_the_gate_and_the_evidence_before_review() {
    let rig = Rig::new();
    rig.run();
    let before = rig.w.written();
    assert_eq!(before, golden());
    rebased(&rig);
    ask_ready(&rig, 6);
    let report = rig.run();
    let after = rig.w.written()[before.len()..].to_vec();
    let mut want = vec!["comment **Factory \u{b7} docs** `H2`".to_string(), "evidence H2".to_string(), "pr edit #9".to_string()];
    want.extend(walkthrough_writes().iter().map(|w| w.replace("H1", "H2")));
    want.extend(moved());
    assert_eq!(after, want, "the new head gets a new walkthrough");
    // The gate ran at H2 (it had run once at H1), and so did the capture and its check.
    assert_eq!(rig.w.gate_reqs.borrow().iter().map(|r| r.2.clone()).collect::<Vec<_>>(), [sha(1), sha(2)]);
    assert_eq!(rig.w.called("capture"), 2);
    assert_eq!(rig.w.called("evidence_check"), 2);
    assert!(report.errors.is_empty() && report.handed_back == 0, "{report:?}");
    assert_eq!(rig.w.s.borrow().linked, [sha(1), sha(2)]);
}

#[test]
#[ignore = "the tests flow is off"]
fn a_tests_flow_head_that_moved_proves_the_new_tests_again() {
    let rig = Rig::with_flow("Flow: tests");
    rig.run();
    let before = rig.w.written().len();
    let seen = rig.w.tests_reqs.borrow().len();
    rebased(&rig);
    ask_ready(&rig, 6);
    rig.run();
    let w = rig.w.written();
    assert!(w[before..].iter().any(|x| x.starts_with("comment **Factory \u{b7} tests**")), "{w:?}");
    assert_eq!(w.last().unwrap(), &review_state(), "{w:?}");
    assert!(rig.w.tests_reqs.borrow().len() > seen, "the tests gate ran again");
}

#[test]
fn the_state_is_set_exactly_once_when_the_pass_is_killed_after_it() {
    let n = golden().len() + walkthrough_writes().len() + 1;
    // Killed after the write was applied: the next pass finds the issue in review.
    let rig = ready_rig();
    rig.w.kill_after.set(Some(n));
    assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err());
    assert_eq!(state_writes(&rig), [review_state()]);
    rig.w.kill_after.set(None);
    ask_ready(&rig, 3);
    rig.run();
    rig.run();
    assert_eq!(state_writes(&rig), [review_state()], "{:?}", rig.w.written());
    // Killed before the write: the next pass makes it once.
    let rig = ready_rig();
    rig.w.fail_at.set(Some(n));
    rig.w.kill.set(true);
    assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err());
    assert_eq!(state_writes(&rig), Vec::<String>::new());
    rig.w.fail_at.set(None);
    ask_ready(&rig, 3);
    rig.run();
    rig.run();
    let mut want = golden();
    want.extend(walkthrough_writes());
    want.extend(moved());
    assert_eq!(rig.w.written(), want);
}

#[test]
fn a_state_write_that_fails_is_reported_and_made_again_next_pass() {
    let rig = ready_rig();
    rig.w.fail_at.set(Some(golden().len() + walkthrough_writes().len() + 1));
    let report = rig.run();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].contains("could not be moved"), "{}", report.errors[0]);
    rig.w.fail_at.set(None);
    ask_ready(&rig, 3);
    rig.run();
    assert_eq!(state_writes(&rig), [review_state()]);
}

#[test]
fn an_approved_product_owner_block_is_untouched() {
    let block = "### Product owner\nAccepted at abc; the owner's own words.\n   keep   this   byte for byte\n";
    let rig = Rig::new();
    rig.w.s.borrow_mut().body_extra = block.to_string();
    rig.run();
    let before = rig.w.written();
    let calls = rig.w.calls.borrow().len();
    ask_ready(&rig, 3);
    rig.run();
    // The walkthrough is written for the head and the state moves: the PR's body is not edited and no product owner is run.
    let mut want = walkthrough_writes();
    want.extend(moved());
    assert_eq!(rig.w.written()[before.len()..], want);
    let asked: Vec<String> = rig.w.calls.borrow()[calls..].iter().filter(|c| !c.starts_with("release") && !c.starts_with("review_reads")).cloned().collect();
    assert_eq!(asked, ["sweep", "ensure_workspace", "pre_implement", "prepare", "walkthrough"], "{asked:?}");
    let body = ReviewReads::pr(&rig.w, 9).unwrap().body;
    assert!(body.contains(block), "{body}");
}

#[test]
fn findings_at_the_pr_head_with_the_worktree_ahead_are_checked_and_pushed_not_built_again() {
    // The PR is open at H1 and the review of H1 found something; the writer's fix is the worktree's H2, which the PR does not
    // have yet. The next action is the gate of H2, then its push, not another round of the writer for findings of a head the
    // worktree left behind.
    let rig = Rig::new();
    {
        let mut s = rig.w.s.borrow_mut();
        s.made = 1;
        s.wt = Some(sha(1));
        s.pushed = Some(sha(1));
        s.pr = Some(PrRef { number: 9, url: PR_URL.into(), head: sha(1), author_is_bot: true });
    }
    rig.w.add_comment("bot", &format!("**Factory \u{b7} docs** `{}`", sha(1)));
    rig.w.add_comment("bot", &format!("**Factory \u{b7} review 1: findings** `{}`\n- say it right", sha(1)));
    rig.w.add_comment("bot", &format!("**Factory \u{b7} PR** {PR_URL}"));
    ask_ready(&rig, 6);
    let report = rig.run();
    let w = rig.w.written();
    assert!(report.errors.is_empty(), "{report:?} {w:?}");
    assert_eq!(report.handed_back, 0, "{report:?} {w:?}");
    assert_eq!(rig.w.called("writer"), 1, "the writer ran once for the findings, not again: {w:?}");
    assert!(w.contains(&format!("push {BRANCH}@H2")), "{w:?}");
}
