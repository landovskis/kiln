//! Tests of the tests flow of the implement pass, over the same fake `World` as the docs flow's.

use super::review_move::{ask_ready, rebased};
use super::*;
use crate::implement::text::{plan_revised, tests_record};
use kiln_core::station::Reply;

fn tests_rig() -> Rig {
    Rig::with_flow("Flow: tests")
}

fn done(tests: &[&str], bugs: Vec<Bug>, bundle: Option<Vec<u8>>, head: &str) -> Reply<Written<TestWriterAnswer>> {
    Reply::Done(Written {
        answer: TestWriterAnswer::Done(TestWriterDone {
            head: head.into(),
            tests: tests.iter().map(|t| t.to_string()).collect(),
            bugs,
            notes: "wrote the tests".into(),
        }),
        bundle,
    })
}

fn a_bug() -> Bug {
    Bug { test: "page::wrong_total".into(), code: "crates/x/src/page.rs".into(), failure: "left 3 right 4".into() }
}

fn gate(verdict: GateVerdict) -> GateState {
    GateState::Done { verdict, report: String::new() }
}

fn fail(brief: String) -> GateState {
    GateState::Done { verdict: GateVerdict::Fail(brief.clone()), report: brief }
}

fn golden_tests() -> Vec<String> {
    golden().into_iter().map(|w| w.replace("Factory \u{b7} docs", "Factory \u{b7} tests")).collect()
}

fn bug_write() -> String {
    "bug Bug found by the tests of CLM-7: page::wrong_total".to_string()
}

fn handed_back(rig: &Rig) -> String {
    rig.w.s.borrow().comments.iter().rev().find(|c| c.body.starts_with("**Factory \u{b7} handed back**")).map(|c| c.body.clone()).unwrap_or_default()
}

#[test]
fn a_tests_issue_goes_from_its_plan_to_a_recorded_pr_in_one_pass() {
    let rig = tests_rig();
    let report = rig.run();
    assert_eq!(rig.w.written(), golden_tests());
    assert!(report.errors.is_empty(), "{report:?}");
    let order: Vec<String> =
        rig.w.calls.borrow().iter().filter(|c| !c.starts_with("release") && *c != "ensure_workspace" && *c != "pre_implement").cloned().collect();
    assert_eq!(order, ["sweep", "test_writer", "import", "gate", "reviewer", "capture", "evidence_check", "prepare"]);
    // The gate got the plan's faults and the issue's database; the record holds the FULL report.
    let seen = rig.w.tests_reqs.borrow().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].faults.starts_with("## Faults") && seen[0].faults.contains(FAULT_MARKER) && seen[0].proved.is_none(), "{seen:?}");
    let record = rig.w.s.borrow().comments.iter().find(|c| c.body.starts_with("**Factory \u{b7} tests**")).unwrap().body.clone();
    assert!(record.contains(FULL_MARKER) && record.contains("wrote the test"), "{record}");
    // The PR asks for a patch release and says it changes tests only.
    let input = rig.w.inputs.borrow().join("\n");
    assert!(input.contains("flow: Tests") && input.contains("release: Patch") && input.contains("Tests only"), "{input}");
}

#[test]
fn the_test_writer_never_receives_the_faults_or_the_full_report() {
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        // A failure that names no fault, a pass, then a review with findings and a pass again: three rounds of the test-writer.
        s.gates.push_back(fail(brief_catches_nothing()));
        // The reviewer saw the faults and the full report, and names them in a finding, as its prompt once allowed.
        let mut quoting = findings_answer();
        quoting.findings[0].defect = format!("a_test only checks the total; it misses swap {FAULT_MARKER} and the fault flip the sign");
        quoting.findings[0].fix = format!("assert the total so that {FAULT_MARKER} breaks it");
        s.reviewers.push_back(Reply::Done(quoting));
    }
    let report = rig.run();
    assert!(report.errors.is_empty() && report.handed_back == 0, "{report:?}");
    assert_eq!(rig.w.called("test_writer"), 3);
    let handed = rig.w.handed.borrow().clone();
    assert_eq!(handed.len(), 3);
    let scratch = rig.cfg.implement().unwrap().scratch_dir.to_string_lossy().into_owned();
    for (n, text) in handed.iter().enumerate() {
        let lower = text.to_lowercase();
        for secret in [FAULT_MARKER, FULL_MARKER, "REVISED-FAULT", scratch.as_str()] {
            assert!(!text.contains(secret), "round {n} holds {secret}: {text}");
        }
        assert!(!lower.contains("## faults") && !lower.contains("faults were revised"), "round {n}: {text}");
        // The issue's comments it is shown hold no record of the factory (the findings are the reviewer's own words).
        let shown = text.split("comments:").nth(1).and_then(|t| t.split("\ndescription:").next()).unwrap_or_default();
        assert!(!shown.contains("Factory"), "round {n} is shown a record of the factory: {shown}");
        // What it is meant to have stays: the plan's other sections.
        assert!(text.contains("## Change") && text.contains("## Release"), "round {n}: {text}");
    }
    // Round 2 is told the brief report, round 3 the review's findings.
    assert!(handed[1].contains("report:FAIL tests gate") && handed[1].contains("caught nothing: a_test"), "{}", handed[1]);
    assert!(handed[2].contains("a_test only checks the total") && handed[2].contains("[a fault]"), "{}", handed[2]);
    assert!(!handed[2].contains("flip the sign"), "{}", handed[2]);
    // The scene was one that could leak: the faults and the full report are in the issue's comments.
    let comments = rig.w.s.borrow().comments.iter().map(|c| c.body.clone()).collect::<Vec<_>>().join("\n");
    assert!(comments.contains(FAULT_MARKER) && comments.contains(FULL_MARKER));
    // And the gate, a host process, did get the faults.
    assert!(rig.w.tests_reqs.borrow().iter().all(|r| r.faults.contains(FAULT_MARKER)));
}

#[test]
fn bugs_are_filed_once_and_listed_in_the_tests_record_and_the_pr_unknowns() {
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        // The gate fails once for another reason: the writer comes back and finds the same bug again.
        s.gates.push_back(fail("FAIL tests gate\n  problem: a_test fails".to_string()));
        s.test_writers.extend([done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(1)), done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(2))]);
    }
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    let writes = rig.w.written();
    assert_eq!(writes.iter().filter(|w| **w == bug_write()).count(), 1, "{writes:?}");
    let record = rig.w.s.borrow().comments.iter().find(|c| c.body.starts_with("**Factory \u{b7} tests**")).unwrap().body.clone();
    assert!(record.contains("Issues filed: CLM-100"), "{record}");
    let input = rig.w.inputs.borrow().join("\n");
    assert!(input.contains("Bug filed: CLM-100 (page::wrong_total)"), "{input}");
    // The Proof table: a test and a fault it caught; the Unknowns: a fault no new test caught.
    assert!(input.contains(&format!("TestFault {{ test: \"a_test\", fault: \"swap {FAULT_MARKER}\" }}")), "{input}");
    assert!(input.contains("Uncaught { fault: \"flip the sign\" }"), "{input}");
}

#[test]
fn an_empty_tests_list_is_a_hand_back_naming_the_filed_issues() {
    let rig = tests_rig();
    rig.w.s.borrow_mut().test_writers.push_back(done(&[], vec![a_bug()], None, &sha(1)));
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    let text = handed_back(&rig);
    assert!(text.contains("wrote no tests") && text.contains("CLM-100") && text.contains("page::wrong_total"), "{text}");
    assert_eq!(rig.w.called("import"), 0);
    assert_eq!(rig.w.written(), [bug_write(), text_first_line(&text), "label+ S-needs-review".to_string()]);
    // Run again with the label lifted: the bug is not filed a second time.
    rig.w.s.borrow_mut().labels.clear();
    rig.w.s.borrow_mut().test_writers.push_back(done(&[], vec![a_bug()], None, &sha(1)));
    rig.run();
    assert_eq!(rig.w.written().iter().filter(|w| **w == bug_write()).count(), 1);
}

fn text_first_line(body: &str) -> String {
    format!("comment {}", body.lines().next().unwrap_or_default())
}

#[test]
fn a_test_that_catches_nothing_goes_back_once_then_to_the_planner_once_then_a_hand_back() {
    let rig = tests_rig();
    for _ in 0..3 {
        rig.w.s.borrow_mut().gates.push_back(fail(brief_catches_nothing()));
    }
    // The planner answers as a person would: the revised plan with its header and the revised line, echoed.
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert_eq!(rig.w.called("test_writer"), 2, "the writer once more, with the brief report");
    assert_eq!(rig.w.called("replan"), 1);
    assert_eq!(rig.w.called("faults_check"), 1);
    assert_eq!(rig.w.called("gate"), 3);
    // The planner saw the plan with its faults and the full report; the writer's second round the brief one.
    let seen = rig.w.replan_seen.borrow().clone();
    assert!(seen[0].contains(FAULT_MARKER) && seen[0].contains(FULL_MARKER), "{}", seen[0]);
    // The revised plan was posted once, with its line once, and the third gate ran under the new faults.
    let plans: Vec<String> = rig.w.s.borrow().comments.iter().filter(|c| c.body.starts_with("**Factory \u{b7} plan**")).map(|c| c.body.clone()).collect();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[1].matches("The faults were revised.").count(), 1, "{}", plans[1]);
    let reqs = rig.w.tests_reqs.borrow().clone();
    assert!(reqs[0].faults.contains(FAULT_MARKER) && reqs[1].faults.contains(FAULT_MARKER), "{reqs:?}");
    assert!(reqs[2].faults.contains("REVISED-FAULT") && !reqs[2].faults.contains(FAULT_MARKER), "{reqs:?}");
    // Then a person gets the full report.
    let text = handed_back(&rig);
    assert!(text.contains("still catch none") && text.contains(FULL_MARKER), "{text}");
    assert_eq!(rig.w.written().last().map(String::as_str), Some("label+ S-needs-review"));
    assert_eq!(rig.w.called("test_writer"), 2, "a third writer round never comes");
    // A pass run again (the label lifted) neither revises the faults a second time nor files anything twice.
    rig.w.s.borrow_mut().labels.clear();
    rig.w.s.borrow_mut().gates.push_back(fail(brief_catches_nothing()));
    rig.run();
    assert_eq!(rig.w.called("replan"), 1);
}

#[test]
fn a_replanned_plan_waits_for_a_persons_approval_like_a_new_one() {
    use kiln_core::history::{Actor, ActorKind, Change, HistoryEvent};
    let moved = |at: i64, kind: ActorKind, from: &str, to: &str| HistoryEvent {
        at,
        actor: Actor { id: "bot".into(), kind },
        change: Change::State { from: Some(from.into()), to: to.into() },
    };
    let mut rig = tests_rig();
    rig.cfg.place.plan_review = Some("Plan Review".to_string());
    rig.cfg.plan = Ok(crate::config::PlanConfig { enabled: true, require_approval_from: Some(0) });
    // A person approved the first plan, posted at 2000 ms, long before the planner is asked again.
    rig.w.s.borrow_mut().history =
        Some(vec![moved(2500, ActorKind::Bot, "In Progress", "Plan Review"), moved(3000, ActorKind::Person, "Plan Review", "In Progress")]);
    rig.w.s.borrow_mut().own_id = Some("kiln".into());
    for _ in 0..3 {
        rig.w.s.borrow_mut().gates.push_back(fail(brief_catches_nothing()));
    }
    let report = rig.run();
    assert_eq!(rig.w.called("replan"), 1, "{report:?}");
    // The revised plan is a new plan: nothing runs under it until a person has approved it.
    assert_eq!(rig.w.called("gate"), 2, "the third gate must wait for the approval: {:?}", rig.w.calls.borrow());
    assert!(rig.w.written().iter().any(|w| w == "state Plan Review"), "{:?}", rig.w.written());
    assert_eq!((report.handed_back, report.waiting), (0, 1), "{report:?}");
}

#[test]
fn a_replan_that_is_unusable_is_a_hand_back_with_the_full_report() {
    let cases: Vec<(&str, Reply<String>, Option<FaultsOutcome>)> = vec![
        ("which faults?", Reply::Done("QUESTION: which faults?".into()), None),
        ("fails its checks", Reply::Done("## Change\nonly\n".into()), None),
        ("changes more than", Reply::Done(format!("{}\n", tests_plan(&faults_json("X")).replace("Test the page model.", "Something else entirely."))), None),
        ("fail the faults gate", Reply::Done(tests_plan(&faults_json("X"))), Some(FaultsOutcome::Failed("problem: too many".into()))),
    ];
    for (expect, reply, faults) in cases {
        let rig = tests_rig();
        {
            let mut s = rig.w.s.borrow_mut();
            for _ in 0..2 {
                s.gates.push_back(fail(brief_catches_nothing()));
            }
            s.replans.push_back(reply);
            s.faults.extend(faults);
        }
        let report = rig.run();
        assert_eq!(report.handed_back, 1, "{expect}: {report:?}");
        let text = handed_back(&rig);
        assert!(text.contains(expect) && text.contains(FULL_MARKER), "{expect}: {text}");
        assert!(!rig.w.s.borrow().comments.iter().any(|c| c.body.contains("The faults were revised.")), "{expect}: nothing was posted");
    }
    // A faults gate that cannot run posts nothing and hands nothing back: the pass reports it.
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        for _ in 0..2 {
            s.gates.push_back(fail(brief_catches_nothing()));
        }
        s.faults.push_back(FaultsOutcome::Unavailable("timed out".into()));
    }
    let report = rig.run();
    assert!(report.errors.iter().any(|e| e.contains("timed out")), "{report:?}");
    assert!(!rig.w.s.borrow().comments.iter().any(|c| c.body.contains("The faults were revised.")));
    // And cargo-mutants missing is a setup hand-back with the command.
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        for _ in 0..2 {
            s.gates.push_back(fail(brief_catches_nothing()));
        }
        s.faults.push_back(FaultsOutcome::NeedsSetup("cargo install cargo-mutants --version 27.1.0 --locked --root .tools".into()));
    }
    rig.run();
    assert_eq!(rig.w.s.borrow().labels, ["S-needs-setup"]);
}

/// Runs `replan` on the rig's issue with `reply` as the planner's answer, as the step that asks for it does; the end it came to.
fn replanned(rig: &Rig, reply: Reply<String>) -> String {
    rig.w.s.borrow_mut().replans.push_back(reply);
    rig.with_env(|env| {
        let raw = rig.w.raw();
        let (facts, text) = read_facts(env, &raw).unwrap();
        let ws = Workspace { dir: rig.w.dir.clone(), port: 20007 };
        let flow = issue_flow(&facts, env.trust);
        let work = WorkIssue { key: ID.into(), branch: BRANCH.into(), flow };
        let head = sha(7);
        let plan = plan_body(&facts, &text, env.trust).unwrap();
        let cx = Ctx { id: ID, raw: &raw, facts: &facts, text: &text, plan, ws, head, work, flow };
        match super::super::tests_flow::replan(env, &cx, "FULL REPORT") {
            Ok(Next::End(End::HandedBack(s))) => format!("handed back: {s}"),
            Err(End::Failed(s)) => format!("failed: {s}"),
            Ok(_) => "went on".to_string(),
            Err(_) => "another end".to_string(),
        }
    })
}

// Not ignored: it calls the step itself, so it holds while the flow is off.
#[test]
fn a_replan_over_its_budget_hands_back_with_the_reason_budget_and_an_unreadable_count_does_not() {
    let rig = tests_rig();
    let end = replanned(&rig, Reply::Failed("REFUSED budget: CLM-12 has spent 1200 tokens, and its cap is 1000".into()));
    assert_eq!(end, "handed back: budget");
    let text = handed_back(&rig);
    assert_eq!(text.lines().nth(2), Some("budget"), "{text}");
    assert!(text.contains("1200 tokens"), "{text}");
    assert_eq!(rig.w.s.borrow().labels, ["S-needs-review"], "the label keeps it out of the next pass");

    let rig = tests_rig();
    let end = replanned(&rig, Reply::Failed("REFUSED budget unreadable: the proxy is unreachable".into()));
    assert!(end.starts_with("failed: ") && end.contains("the proxy is unreachable"), "{end}");
    assert!(rig.w.s.borrow().labels.is_empty());
}

#[test]
fn a_replan_resets_no_round_counter_and_the_old_tests_record_no_longer_matches() {
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        // Two failures of the kind that climbs, then the gate is still running under the revised faults.
        s.gates.push_back(fail(brief_catches_nothing()));
        s.gates.push_back(fail(brief_catches_nothing()));
        s.gates.push_back(GateState::Running);
    }
    let report = rig.run();
    assert_eq!(report.waiting, 1, "{report:?}");
    assert_eq!(rig.w.called("replan"), 1);
    // The revised plan is posted, and no counter went back to 0 for it.
    assert_eq!(rig.store.round(ID, GREEN).unwrap(), 2);
    assert_eq!(rig.store.round(ID, NOCATCH).unwrap(), 2);
    assert_eq!(rig.store.round(ID, EVIDENCE).unwrap(), 0);

    // An old record for this very head, then a newer plan: the record is not this plan's, so the gate runs again before anything
    // is reviewed, the proof is not kept, and the new record is posted though an old one names the same head.
    let rig = rig_with_pushed_head();
    rig.w.add_comment("bot", &tests_record(&sha(1), &full_report(), "", &[]).unwrap());
    rig.w.add_comment("bot", &plan_revised(&tests_plan(&faults_json("REVISED-FAULT"))));
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    let reqs = rig.w.tests_reqs.borrow().clone();
    assert_eq!(reqs.len(), 1, "the gate ran again");
    assert!(reqs[0].faults.contains("REVISED-FAULT") && reqs[0].proved.is_none(), "an older proof is not kept under other faults: {reqs:?}");
    let order: Vec<String> = rig.w.calls.borrow().iter().filter(|c| *c == "gate" || *c == "reviewer").cloned().collect();
    assert_eq!(order, ["gate", "reviewer"]);
    assert!(rig.w.written().iter().any(|w| w == "comment **Factory \u{b7} tests** `H1`"), "{:?}", rig.w.written());
    // The new record then stands: a pass run again gates nothing.
    rig.run();
    assert_eq!(rig.w.tests_reqs.borrow().len(), 1);
}

/// An issue whose branch is at `sha(1)` and already pushed, with no PR yet.
fn rig_with_pushed_head() -> Rig {
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        s.wt = Some(sha(1));
        s.made = 1;
        s.pushed = Some(sha(1));
    }
    rig
}

#[test]
fn after_a_rebase_the_gate_runs_with_proved() {
    let rig = rig_with_pushed_head();
    // The branch was proved at sha(1) (a record newer than the plan); a rebase moved it to sha(2).
    rig.w.add_comment("bot", &tests_record(&sha(1), &full_report(), "", &[]).unwrap());
    rig.w.s.borrow_mut().wt = Some(sha(2));
    rig.w.s.borrow_mut().made = 2;
    rig.run();
    let reqs = rig.w.tests_reqs.borrow().clone();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].proved, Some(sha(1)), "{reqs:?}");
    assert_eq!(reqs[0].head, sha(2));
    // Without an earlier record there is nothing to keep.
    let rig = tests_rig();
    rig.run();
    assert_eq!(rig.w.tests_reqs.borrow()[0].proved, None);
}

#[test]
fn a_proof_recorded_before_the_newest_plan_is_not_kept() {
    let rig = rig_with_pushed_head();
    rig.w.add_comment("bot", &tests_record(&sha(1), &full_report(), "", &[]).unwrap());
    rig.w.add_comment("bot", &plan_revised(&tests_plan(&faults_json("REVISED-FAULT"))));
    rig.w.s.borrow_mut().wt = Some(sha(2));
    rig.w.s.borrow_mut().made = 2;
    rig.run();
    let reqs = rig.w.tests_reqs.borrow().clone();
    assert_eq!((reqs.len(), reqs[0].head.clone(), reqs[0].proved.clone()), (1, sha(2), None), "{reqs:?}");
}

#[test]
fn the_proved_head_is_kept_reachable_before_its_record_is_posted() {
    let rig = tests_rig();
    rig.run();
    // Only the push came before it: a pass killed after the record finds the head kept.
    assert_eq!(*rig.w.proved_kept.borrow(), [(ID.to_string(), sha(1), 1)]);
    let docs = Rig::with_flow("Flow: docs");
    docs.run();
    assert!(docs.w.proved_kept.borrow().is_empty(), "only the tests flow has a proof");
}

#[test]
fn a_pass_whose_full_report_cannot_be_read_runs_again_once_then_goes_to_a_person() {
    let rig = tests_rig();
    rig.w.s.borrow_mut().full_report_fails = true;
    let first = rig.run();
    assert_eq!((first.errors.len(), first.handed_back), (1, 0), "{first:?}");
    assert!(first.errors[0].contains("full report"), "{first:?}");
    assert!(rig.w.calls.borrow().iter().any(|c| c.starts_with("release")), "the gate runs again: its report is not coming back");
    let second = rig.run();
    assert_eq!(second.handed_back, 1, "{second:?}");
    assert!(handed_back(&rig).contains("full report"), "{}", handed_back(&rig));
    assert_eq!(rig.w.s.borrow().labels, ["S-needs-review"]);
    assert_eq!(rig.w.called("gate"), 2);
    assert!(!rig.w.written().iter().any(|w| w.starts_with("push")), "nothing unproved is pushed");
}

#[test]
fn a_plan_with_no_faults_goes_to_a_person_instead_of_failing_on_every_pass() {
    let rig = rig_with_pushed_head();
    let plan = tests_plan(&faults_json("X"));
    let (before, rest) = plan.split_once("## Faults").unwrap();
    rig.w.add_comment("bot", &plan_revised(&format!("{before}{}", &rest[rest.find("## Release").unwrap()..])));
    rig.w.add_comment("bot", &tests_record(&sha(9), &full_report(), "", &[]).unwrap());
    let report = rig.run();
    assert_eq!((report.handed_back, report.errors.len()), (1, 0), "{report:?}");
    assert!(handed_back(&rig).contains("no ## Faults"), "{}", handed_back(&rig));
    assert_eq!((rig.w.called("gate"), rig.w.s.borrow().labels.clone()), (0, vec!["S-needs-review".to_string()]));
}

#[test]
fn a_kept_proof_carries_the_faults_of_the_record_it_was_made_in() {
    let rig = rig_with_pushed_head();
    rig.w.add_comment("bot", &tests_record(&sha(1), &full_report(), "", &[]).unwrap());
    {
        let mut s = rig.w.s.borrow_mut();
        s.wt = Some(sha(2));
        s.made = 2;
        s.full_report = Some(format!("PASS tests gate\n  new test: a_test\n  the faults were run at {}: the branch is the same since", sha(1)));
    }
    let done = rig.run();
    assert!(done.errors.is_empty(), "{done:?}");
    let record = rig.w.s.borrow().comments.iter().find(|c| c.body.starts_with(&format!("**Factory \u{b7} tests** `{}`", sha(2)))).unwrap().body.clone();
    assert!(
        record.contains(&format!("the faults were run at {}:", sha(1)))
            && record.contains(&format!("caught: a_test: 2 faults, the first: swap {FAULT_MARKER}; drop it")),
        "{record}"
    );
    assert!(record.contains("not caught by any new test: flip the sign"), "{record}");
    assert_eq!(record.matches("new test: a_test").count(), 1, "{record}");
    let input = rig.w.inputs.borrow().join("\n");
    assert!(input.contains("TestFault {") && input.contains("Uncaught {"), "{input}");
}

#[test]
fn a_proof_made_again_carries_nothing_of_an_older_record() {
    let rig = rig_with_pushed_head();
    let old = "PASS tests gate\n  new test: a_test\n  caught: a_test: 1 fault, the first: OLD-FAULT";
    rig.w.add_comment("bot", &tests_record(&sha(1), old, "", &[]).unwrap());
    rig.w.s.borrow_mut().wt = Some(sha(2));
    rig.w.s.borrow_mut().made = 2;
    rig.run();
    let input = rig.w.inputs.borrow().join("\n");
    assert!(input.contains("TestFault {") && !input.contains("OLD-FAULT"), "{input}");
}

#[test]
fn a_refused_tests_gate_never_sets_the_workspace_up_again_on_the_host() {
    // `just setup` there would run the branch's build files on the host (`bazel run`).
    let rig = tests_rig();
    rig.w.s.borrow_mut().gates.push_back(gate(GateVerdict::Refused("REFUSED tests gate: the npm packages are missing (`just setup`)".into())));
    let report = rig.run();
    assert_eq!((rig.w.called("owe_setup"), report.handed_back), (0, 1), "{report:?}");
    assert!(handed_back(&rig).contains("just setup"));
}

#[test]
fn a_missing_cargo_mutants_in_the_gates_sandbox_goes_to_a_person_who_is_told_to_rebuild_the_image() {
    // Not needs-setup: the gate's cargo-mutants is the sandbox image's, which the refusal's command does not mend, and a
    // refusal of this gate can echo text of the branch (`gates::cmd::needs_setup` reads the faults gate's alone).
    let rig = tests_rig();
    let why = "REFUSED tests gate: cargo-mutants 27.1.0 is not at /m/.tools/bin/cargo-mutants (x): in the main checkout, run `cargo install cargo-mutants --version 27.1.0 --locked --root .tools`";
    rig.w.s.borrow_mut().gates.push_back(gate(GateVerdict::Refused(why.into())));
    let report = rig.run();
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert_eq!(rig.w.s.borrow().labels, ["S-needs-review"]);
    let text = handed_back(&rig);
    assert!(text.contains("The tests gate was refused") && text.contains("cargo-mutants 27.1.0 is not at"), "{text}");
    assert!(text.contains("sandbox image") && text.contains("build-image.sh") && text.contains("does not mend"), "{text}");
    assert!(!rig.w.written().iter().any(|w| w.starts_with("push")), "nothing is pushed on a refusal");
}

#[test]
fn a_tests_pass_killed_at_every_write_and_run_again_repeats_no_write() {
    let golden = || {
        let mut all = vec![bug_write()];
        all.extend(golden_tests());
        all
    };
    for n in 1..=golden().len() {
        let rig = tests_rig();
        // Both the first pass and the one after it may be the one that runs the test-writer.
        rig.w
            .s
            .borrow_mut()
            .test_writers
            .extend([done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(1)), done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(1))]);
        rig.w.fail_at.set(Some(n));
        rig.w.kill.set(true);
        assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err(), "write {n} was reached");
        rig.w.fail_at.set(None);
        rig.run();
        assert_eq!(rig.w.written(), golden(), "killed at write {n}");
        rig.run();
        assert_eq!(rig.w.written(), golden(), "a third pass writes nothing");
    }
}

#[test]
fn a_tests_write_that_fails_and_a_second_pass_never_duplicates_a_write() {
    let total = 7;
    for n in 1..=total {
        let rig = tests_rig();
        rig.w
            .s
            .borrow_mut()
            .test_writers
            .extend([done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(1)), done(&["a_test"], vec![a_bug()], Some(vec![1]), &sha(1))]);
        rig.w.fail_at.set(Some(n));
        let first = rig.run();
        assert!(first.errors.len() + first.handed_back as usize > 0, "write {n} failed silently: {first:?}");
        rig.w.fail_at.set(None);
        rig.run();
        let mut writes = rig.w.written();
        let count = writes.len();
        writes.sort();
        writes.dedup();
        assert_eq!(writes.len(), count, "duplicate after a failure at write {n}: {:?}", rig.w.written());
    }
}

#[test]
fn a_tests_pass_killed_after_a_write_applied_repeats_no_write() {
    // The evidence publish and the PR open are the writes whose fakes can die after they applied.
    for n in [4usize, 5] {
        let rig = tests_rig();
        rig.w.kill_after.set(Some(n));
        assert!(catch_unwind(AssertUnwindSafe(|| rig.run())).is_err(), "write {n}");
        rig.w.kill_after.set(None);
        rig.run();
        // A publish repeated is harmless (the real one finds the same files on the branch); nothing else is repeated.
        // A PR opened and then lost to a kill has its body written once more (as the docs flow's does).
        let mut writes: Vec<String> = rig.w.written().into_iter().filter(|w| w != "pr edit #9").collect();
        writes.dedup();
        assert_eq!(writes, golden_tests(), "after write {n}");
    }
}

#[test]
fn a_revised_plan_reaches_the_test_writer_without_its_header_its_revised_line_or_faults() {
    let rig = tests_rig();
    rig.w.add_comment("bot", &plan_revised(&tests_plan(&faults_json("REVISED-FAULT"))));
    rig.run();
    let handed = rig.w.handed.borrow().clone();
    assert!(!handed.is_empty());
    for text in &handed {
        for secret in ["REVISED-FAULT", "revised", "Factory", "## Faults"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(text.contains("## Change"), "{text}");
    }
}

#[test]
fn the_tests_flow_dry_run_names_its_own_steps() {
    let rig = tests_rig();
    let report = rig.run_with(ImplementOpts { dry_run: true, ..Default::default() });
    assert_eq!(report.lines, ["CLM-7: would make the workspace"]);
    rig.w.s.borrow_mut().wt = Some(sha(0));
    let report = rig.run_with(ImplementOpts { dry_run: true, ..Default::default() });
    assert_eq!(report.lines, ["CLM-7: would run the test-writer"]);
    assert!(rig.w.written().is_empty());
}

fn scrubbed(findings: &str, plan: &str, report: &str) -> String {
    use super::super::tests_flow::{Known, scrub_faults};
    scrub_faults(findings, &Known::of(plan, report))
}

#[test]
fn a_css_fault_quoted_in_a_finding_never_reaches_the_test_writer() {
    let plan = tests_plan(r#"{"css":[{"file":"web/app.css","rule":".nav-bar > a","property":"margin-inline","to":"0.5rem","nth":2}]}"#);
    let finding = "the test misses .nav-bar > a, margin-inline set to 0.5rem, in web/app.css";
    let got = scrubbed(finding, &plan, "");
    for secret in [".nav-bar > a", "margin-inline", "0.5rem"] {
        assert!(!got.contains(secret), "{secret}: {got}");
    }
    assert!(got.contains("web/app.css") && got.contains("the test misses"), "the file and the words stay: {got}");
    // Every kind's own fields: functions, messages.
    let plan = tests_plan(
        r#"{"rust":[{"file":"a.rs","functions":["total"]}],"markup":[{"file":"b.rs","functions":["draw"]}],"ftl":[{"file":"c.ftl","messages":["street-title"]}]}"#,
    );
    let got = scrubbed("total, draw and street-title", &plan, "");
    assert_eq!(got, "[a fault], [a fault] and [a fault]");
}

#[test]
fn a_short_name_is_replaced_as_a_token_and_never_inside_a_word() {
    let plan = tests_plan(r#"{"rust":[{"file":"a.rs","functions":["id","get"]}]}"#);
    let got = scrubbed("id is not checked; get too; the target and filename and get-all and idle stay", &plan, "");
    assert_eq!(got, "[a fault] is not checked; [a fault] too; the target and filename and get-all and idle stay", "{got}");
    assert_eq!(scrubbed("(id) and `get`.", &plan, ""), "([a fault]) and `[a fault]`.");
    // A mutation described in words keeps plain substring matching.
    let report = "  caught: t: 1 fault, the first: swap a for b\n  not caught by any new test: flip the sign";
    assert_eq!(scrubbed("it misses swap a for b and flip the sign.", &plan, report), "it misses [a fault] and [a fault].");
}

#[test]
fn every_fault_line_shape_of_the_report_is_scrubbed_from_a_finding() {
    let plan = tests_plan(r#"{"rust":[{"file":"a.rs","functions":["total"]}]}"#);
    // One line per shape `_Proof.lines()` emits that names a fault, with a finding that quotes the fault it names.
    let shapes = [
        ("  did not compile: replace total with 1 in a.rs", "the build of replace total with 1 in a.rs is not tested"),
        ("  hung: delete the loop in draw (page::a_test)", "delete the loop in draw makes it hang"),
        ("  crashed: negate the sign in sum (page::a_test)", "negate the sign in sum crashes"),
        ("  failed once and passed on a re-run: swap the arms of pick (page::a_test)", "swap the arms of pick is flaky"),
        ("  not run, the target was skipped: a.rs: replace less with more", "a.rs: replace less with more is not run"),
        ("  not run, no test matched the selector: //crates/x:unit::page::a_test under a.rs: delete a call", "a.rs: delete a call is not run"),
        ("  not run, no new test is in the crate of: b.rs: replace one with two", "b.rs: replace one with two has no test"),
        ("  not run, it is in a test file: tests.rs: replace up with down", "tests.rs: replace up with down is test code"),
        ("  left out by the limit: 3 faults: first odd change; second odd change; third odd change", "second odd change and third odd change are left out"),
        ("  caught: t: 5 faults, the first: one a; two b; three c", "three c is caught"),
    ];
    for (line, finding) in shapes {
        let got = scrubbed(finding, &plan, line);
        assert!(got.contains("[a fault]"), "{line}: {got}");
        for secret in [
            "replace total with 1 in a.rs",
            "delete the loop in draw",
            "negate the sign in sum",
            "swap the arms of pick",
            "replace less with more",
            "delete a call",
            "replace one with two",
            "replace up with down",
            "second odd change",
            "third odd change",
            "three c",
        ] {
            if finding.contains(secret) {
                assert!(!got.contains(secret), "{line}: {secret} in {got}");
            }
        }
        assert!(!got.contains("(page::a_test)"), "{got}");
    }
    // The test that hung is not a fault and stays in a finding that names it.
    assert_eq!(scrubbed("page::a_test hangs", &plan, "  hung: delete the loop in draw (page::a_test)"), "page::a_test hangs");
    let unmatched = "  not run, no test matched the selector: page::a_test under a.rs: delete a call";
    assert_eq!(scrubbed("page::a_test is weak", &plan, unmatched), "page::a_test is weak");
    // A line that only counts names no fault: a number is no secret, and scrubbing it would garble the findings.
    let counted = "  not run, every new test had caught three: 2 faults";
    assert_eq!(scrubbed("it misses 2 faults", &plan, counted), "it misses 2 faults");
}

/// The lines `_Proof.lines()` of gate.py can make, each with its placeholders filled: a new one that `Known::of` does not
/// read would let the fault it names reach the test-writer.
#[test]
fn every_line_of_gate_pys_proof_is_read() {
    let gate = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../factory/cityloom/scripts/gate.py"));
    let class = gate.split_once("\nclass _Proof:").expect("the proof is a class of gate.py").1;
    let lines = class.split_once("    def lines(self)").unwrap().1.split_once("        return lines\n").unwrap().0;
    let made: Vec<&str> = lines.split("f\"").skip(1).map(|rest| rest.split('"').next().unwrap()).collect();
    assert_eq!(made.len(), 13, "{made:?}");
    let plan = tests_plan(r#"{"rust":[{"file":"a.rs","functions":["total"]}]}"#);
    for template in made {
        let prefix = template.split('{').next().unwrap();
        let names_no_fault = ["caught nothing: ", "not run, every new test had caught three: "];
        if names_no_fault.contains(&prefix) {
            continue;
        }
        let line = match prefix {
            "caught: " => "caught: page::a_test: 1 fault, the first: SECRET fault".to_string(),
            "left out by the limit: " => "left out by the limit: 1 fault: SECRET fault".to_string(),
            "hung: " | "crashed: " | "failed once and passed on a re-run: " => format!("{prefix}SECRET fault (page::a_test)"),
            "not run, no test matched the selector: " => format!("{prefix}page::a_test under SECRET fault"),
            _ => format!("{prefix}SECRET fault"),
        };
        assert_eq!(scrubbed("SECRET fault is missed", &plan, &line), "[a fault] is missed", "{line}");
    }
}

#[test]
fn a_fault_that_was_not_run_is_an_unknown_of_the_pr_and_never_a_proof() {
    let rig = tests_rig();
    let report = format!(
        "{}\n  did not compile: a.rs: one\n  did not compile: a.rs: two\n  hung: a.rs: three (a_test)\n  not run, the target was skipped: a.rs: four\n  \
         not run, no test matched the selector: a_test under a.rs: five\n  left out by the limit: 2 faults: a.rs: replace six -> [u8; 4] with [0; 4]; a.rs: seven\n  \
         failed once and passed on a re-run: a.rs: eight (a_test)\n  crashed: a.rs: nine (a_test)\n  \
         not run, no new test is in the crate of: a.rs: ten\n  not run, it is in a test file: a.rs: eleven\n  \
         not run, every new test had caught three: 4 faults",
        full_report()
    );
    rig.w.s.borrow_mut().full_report = Some(report);
    let done = rig.run();
    assert!(done.errors.is_empty(), "{done:?}");
    let input = rig.w.inputs.borrow().join("\n");
    for unknown in [
        "Not shown by the proof, did not compile: 2 faults, the first: a.rs: one",
        "Not shown by the proof, hung: 1 fault, the first: a.rs: three",
        "Not shown by the proof, not run, the target was skipped: 1 fault, the first: a.rs: four",
        "Not shown by the proof, not run, no test matched the selector: 1 fault, the first: a.rs: five",
        "Not shown by the proof, left out by the limit: 2 faults, the first: a.rs: replace six -> [u8; 4] with [0; 4]",
        "Not shown by the proof, failed once and passed on a re-run: 1 fault, the first: a.rs: eight",
        "Not shown by the proof, crashed: 1 fault, the first: a.rs: nine",
        "Not shown by the proof, not run, no new test is in the crate of: 1 fault, the first: a.rs: ten",
        "Not shown by the proof, not run, it is in a test file: 1 fault, the first: a.rs: eleven",
        "Not shown by the proof, not run, every new test had caught three: 4 faults",
    ] {
        assert!(input.contains(unknown), "{unknown}: {input}");
    }
    assert_eq!(input.matches("TestFault {").count(), 1, "{input}");
}

#[test]
fn the_problems_of_the_brief_report_are_scrubbed_before_the_test_writer_sees_them() {
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        s.gates.push_back(fail(format!(
            "FAIL tests gate\n  new test: a_test\n  problem: the plan's faults: rust crates/x/src/page.rs: `{FAULT_MARKER}` yields no fault"
        )));
    }
    rig.run();
    let handed = rig.w.handed.borrow().clone();
    assert!(handed.len() >= 2, "{handed:?}");
    assert!(!handed[1].contains(FAULT_MARKER), "{}", handed[1]);
    assert!(handed[1].contains("yields no fault") && handed[1].contains("new test: a_test") && handed[1].contains("[a fault]"), "{}", handed[1]);
}

/// Seeds an issue whose head H1 holds a `tests` record (`record_body`) and a review with findings, with the worktree at H1.
fn findings_at_h1(rig: &Rig, record_body: &str) {
    {
        let mut s = rig.w.s.borrow_mut();
        s.made = 1;
        s.wt = Some(sha(1));
        s.pushed = Some(sha(1));
    }
    rig.w.add_comment("bot", &format!("**Factory \u{b7} tests** `{}`\n{record_body}", sha(1)));
    rig.w.add_comment("bot", &format!("**Factory \u{b7} review 1: findings** `{}`\n- say it right", sha(1)));
}

#[test]
fn a_down_host_database_does_not_stop_the_tests_gate_which_has_its_own() {
    let rig = tests_rig();
    rig.w.s.borrow_mut().database_fails = true;
    rig.run();
    // The gate ran, with no database of the host's; only the host capture after it needs one.
    assert_eq!(rig.w.called("gate"), 1);
    assert_eq!(rig.w.gate_reqs.borrow()[0].1, "");
}

#[test]
fn a_full_report_that_cannot_be_read_never_sends_the_test_writer_a_round() {
    // The brief report names a fault in a problem line; without the full report the faults to scrub are not known, so the
    // round is not made (the pass fails, and the green counter takes the issue to a person after rounds.green passes).
    let rig = tests_rig();
    {
        let mut s = rig.w.s.borrow_mut();
        s.gates.push_back(fail(format!("FAIL tests gate\n  new test: a_test\n  problem: `{FAULT_MARKER}` yields no fault")));
        s.full_report_fails = true;
    }
    let report = rig.run();
    assert_eq!(rig.w.called("test_writer"), 1, "only the first round: {report:?}");
    let handed = rig.w.handed.borrow().clone();
    assert!(handed.iter().all(|h| !h.contains(FAULT_MARKER)), "{handed:?}");
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].contains("full report"), "{report:?}");
    assert!(!rig.w.written().iter().any(|w| w.starts_with("push") || w.contains("tests**")), "{:?}", rig.w.written());
}

#[test]
fn findings_with_no_gate_record_to_scrub_from_never_send_the_test_writer_a_round() {
    let rig = tests_rig();
    findings_at_h1(&rig, "no report here");
    let report = rig.run();
    assert_eq!(rig.w.called("test_writer"), 0, "{report:?}");
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].contains("record"), "{report:?}");
    assert!(rig.w.written().is_empty(), "{:?}", rig.w.written());
}

#[test]
fn review_findings_after_the_evidence_was_published_are_a_hand_back_not_a_test_writer_round() {
    let rig = tests_rig();
    findings_at_h1(&rig, &format!("```\n{}\n```", full_report()));
    rig.store.set_mark(ID, &format!("evidence-published:{}", sha(1)), 1).unwrap();
    let report = rig.run();
    assert_eq!(rig.w.called("test_writer"), 0, "{report:?}");
    assert_eq!((report.handed_back, report.errors.len()), (1, 0), "{report:?}");
    assert!(handed_back(&rig).contains("published"), "{}", handed_back(&rig));
}

#[test]
fn a_gate_failure_after_the_pr_was_opened_is_a_hand_back_not_a_test_writer_round() {
    let rig = tests_rig();
    rig.run();
    assert_eq!(rig.w.called("test_writer"), 1);
    // The merge station rebased the branch; the tests gate fails at the new head.
    rebased(&rig);
    ask_ready(&rig, 6);
    rig.w.s.borrow_mut().gates.push_back(fail(brief_catches_nothing()));
    let report = rig.run();
    assert_eq!(rig.w.called("test_writer"), 1, "no second round once the evidence is out: {report:?}");
    assert_eq!(report.handed_back, 1, "{report:?}");
    assert!(handed_back(&rig).contains("published"), "{}", handed_back(&rig));
}

// ------------------------------------------------------------------------------------------- a gate the merge station drives

/// The lease of the merge station's project checks, kept as the host's is: the first request starts a process (`Running`); once
/// it has finished, the request collects its verdict.
#[derive(Default)]
struct Leases {
    started: Cell<u32>,
    lease: RefCell<Option<bool>>,
}

impl Leases {
    fn finish(&self) {
        *self.lease.borrow_mut() = Some(true);
    }

    fn check(&self) -> GateState {
        let mut lease = self.lease.borrow_mut();
        match *lease {
            None => {
                self.started.set(self.started.get() + 1);
                *lease = Some(false);
                GateState::Running
            }
            Some(false) => GateState::Running,
            Some(true) => GateState::Done { verdict: GateVerdict::Pass, report: "PASS docs gate\n2 pages".into() },
        }
    }
}

/// The pass's gates answer from the one lease; a release deletes it, whatever it holds (the worst a release can do).
struct Shared<'a>(&'a World, &'a Leases);

impl Gates for Shared<'_> {
    fn database_url(&self, i: &str, p: u16) -> Result<String, String> {
        self.0.database_url(i, p)
    }
    // One lease serves both, as in the host: the pass's gate for a head reads the verdict the checks of the fix collected.
    fn docs(&self, _: &GateReq) -> GateState {
        self.1.check()
    }
    fn red(&self, req: &GateReq) -> GateState {
        self.0.red(req)
    }
    fn green(&self, req: &GreenReq) -> GateState {
        self.0.green(req)
    }
    fn tests(&self, req: &TestsReq) -> GateState {
        self.0.tests(req)
    }
    fn full_report(&self, req: &GateReq) -> Result<String, String> {
        self.0.full_report(req)
    }
    fn release(&self, i: &str, s: &str) {
        self.0.release(i, s);
        *self.1.lease.borrow_mut() = None;
    }
    fn sweep(&self, n: i64) -> Vec<String> {
        self.0.sweep(n)
    }
}

/// The merge station's fix is imported (the worktree is ahead of the PR); its project checks run as a gate, and once they pass the
/// fix is pushed (the PR takes the worktree's head).
struct FixPrepare<'a>(&'a Leases, &'a Rig, Cell<bool>);

impl Preparer for FixPrepare<'_> {
    fn prepare(&self, _: &PrepareReq) -> PrepOutcome {
        self.1.w.call("prepare");
        if self.2.get() {
            return PrepOutcome::Ready;
        }
        match self.0.check() {
            GateState::Running => PrepOutcome::Waiting("the project's checks run on the fix".into()),
            _ => {
                let mut s = self.1.w.s.borrow_mut();
                let head = s.wt.clone().unwrap();
                s.pushed = Some(head.clone());
                s.pr.as_mut().unwrap().head = head;
                self.2.set(true);
                PrepOutcome::Ready
            }
        }
    }
}

#[test]
fn a_fix_the_merge_station_imported_is_checked_then_pushed_over_two_passes() {
    let rig = Rig::new();
    let leases = Leases::default();
    let (gates, prepare) = (Shared(&rig.w, &leases), FixPrepare(&leases, &rig, Cell::new(false)));
    rig.run();
    assert_eq!(rig.w.written(), golden());
    // The station's fix was imported: the worktree is a commit ahead of the PR.
    {
        let mut s = rig.w.s.borrow_mut();
        s.made += 1;
        s.wt = Some(sha(s.made));
    }
    let second = rig.run_over(&gates, &prepare);
    assert_eq!((second.handed_back, second.waiting, leases.started.get()), (0, 1, 1), "{second:?}");
    assert!(second.errors.is_empty(), "{second:?}");
    leases.finish();
    let third = rig.run_over(&gates, &prepare);
    assert_eq!(leases.started.get(), 1, "{third:?}");
    assert_eq!((third.handed_back, rig.w.s.borrow().pushed.clone()), (0, Some(sha(2))), "{third:?}");
    let written = rig.w.written();
    assert_eq!(written[written.len() - 5..], to_review("H2"), "{written:?} {third:?}");
}

#[test]
fn a_caught_fault_with_a_semicolon_in_its_type_is_whole_in_the_pr_and_hidden_whole() {
    let rig = tests_rig();
    let first = "a.rs: replace f -> [u8; 4] with [0; 4]";
    let report = format!("PASS tests gate\n  new test: a_test\n  caught: a_test: 2 faults, the first: {first}; a.rs: two");
    assert_eq!(tests_flow::scrub_faults(&format!("it misses {first}"), &tests_flow::Known::of("", &report)), "it misses [a fault]");
    rig.w.s.borrow_mut().full_report = Some(report);
    rig.run();
    let input = rig.w.inputs.borrow().join("\n");
    assert!(input.contains(&format!("fault: \"{first}\"")), "{input}");
}
