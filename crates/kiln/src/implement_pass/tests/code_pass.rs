//! Whole-pass tests of the code flow: one issue from its plan to the move to review, over the same fake `World` as the other flows'
//! and the code flow's step tests, with the ORDER of everything the pass does and writes as the thing under test.
//!
//! The golden runs are asserted whole (every write, in order, and the order of the stations, gates and writes among each other), so
//! a push before the green gate passed, a gate on the host, a record twice or an `accepted` before the verdict gate passed fails a
//! test that names it, not a count.

use std::cell::RefCell;
use std::fs::File;

use super::accept::{FLOW, LABEL, accept_json, comments_of, run_of};
use super::code_flow::{Scene, rig_for};
use super::*;
use crate::config::GateSandboxConfig;
use crate::gates::cmd::GateCmd;
use crate::gates::cmd_accept::HostAccept;
use crate::gates::cmd_sandbox::{Invocation, Steps, real_gates};
use crate::shared::bgstep::Spawner;
use crate::shared::shell::{Cmd, CmdOut, Shell};
use crate::store::{Step as Lease, Store};

// ------------------------------------------------------------------------------------------------------------------ worlds

/// A verdict that rejects the head `head`: a finding that asks for a behaviour a test can check, so the round starts at the red
/// test-writer.
fn reject(head: &str) -> String {
    let c = |id: u32| {
        format!(
            r#"{{"id":{id},"did":"opened the page","saw":"the street","screenshot":"c{id}.png","script":"c{id}.cjs"}}"#
        )
    };
    format!(
        r#"{{"verdict":"reject","head":"{head}","criteria":[{},{}],"findings":[{{"criterion":2,"observed":"nothing moved when the street was dragged","steps":"click twice"}}]}}"#,
        c(1),
        c(2)
    )
}

/// An accepting verdict on the head `sha(n)`.
fn accept_at(n: u32) -> String {
    accept_json().replace(&sha(7), &sha(n))
}

/// A planned code issue with the label and the triage line that make it eligible for the product owner, a merge station that
/// answers `Ready` and a product owner that answers `owners` in turn. A push moves the open PR's head, as GitHub's does.
fn planned(owners: Vec<String>) -> Rig {
    let rig = Rig::with_flow(FLOW);
    {
        let mut s = rig.w.s.borrow_mut();
        s.labels.push(LABEL.to_string());
        s.pr_follows_push = true;
        s.prepares
            .extend(std::iter::repeat_n(PrepOutcome::Ready, 8));
        s.owners.extend(owners.into_iter().map(run_of));
    }
    rig
}

/// The run that is accepted at once: heads are the red import's `sha(1)` and the implementer's `sha(2)`. (A second reply is for a
/// re-run after a kill: a station that is asked again by mistake is then caught by the counts, not by a missing reply.)
fn accepted_rig() -> Rig {
    planned(vec![accept_at(2), accept_at(2)])
}

/// The run that is rejected at `sha(2)`, rebuilt (the round's red commit is `sha(3)`, the implementer's `sha(4)`) and accepted.
fn rejected_rig() -> Rig {
    planned(vec![reject(&sha(2)), accept_at(4), accept_at(4)])
}

/// `sha(0)` .. `sha(9)` as `H0` .. `H9`.
fn norm(text: &str) -> String {
    (0..10).fold(text.to_string(), |text, n| {
        text.replace(&sha(n), &format!("H{n}"))
    })
}

/// The stations, gates and merge/verdict steps whose order against the writes is under test.
const STEPS: [&str; 11] = [
    "red_test_writer",
    "import",
    "red",
    "implement",
    "green",
    "reviewer",
    "capture",
    "evidence_check",
    "prepare",
    "product_owner",
    "accept_verdict",
];

/// Every write (`W:`) and the steps above (`C:`), in the order they happened, heads as `H<n>`.
fn timeline(rig: &Rig) -> Vec<String> {
    rig.w
        .trace
        .borrow()
        .iter()
        .filter(|e| e.starts_with("W:") || STEPS.contains(&&e[2..]))
        .map(|e| norm(e))
        .collect()
}

fn at(timeline: &[String], what: &str) -> usize {
    timeline
        .iter()
        .position(|e| e == what)
        .unwrap_or_else(|| panic!("{what} did not happen: {timeline:#?}"))
}

fn counts(rig: &Rig) -> Vec<(&'static str, usize)> {
    STEPS.iter().map(|c| (*c, rig.w.called(c))).collect()
}

/// Passes until one writes nothing.
fn settle(rig: &Rig) {
    for _ in 0..8 {
        let before = rig.w.written().len();
        rig.run();
        if rig.w.written().len() == before {
            return;
        }
    }
    panic!("the pass never went quiet: {:?}", rig.w.written());
}

const BRANCH_PUSH: &str = "push clm-7-docs-page@H2";

fn golden_writes() -> Vec<String> {
    [
        "comment **Factory \u{b7} red** `H1`",
        BRANCH_PUSH,
        "comment **Factory \u{b7} green** `H2`",
        "comment **Factory \u{b7} review 1: pass** `H2`",
        "evidence H2",
        "pr open",
        "comment **Factory \u{b7} PR** https://github.com/o/r/pull/9",
        "comment **Factory \u{b7} judging** `H2`",
        "accept H2 1 c1.png,c2.png,c3.png,c4.png",
        "comment **Factory \u{b7} accepted** `H2`",
        "owner block set",
        "state In Review",
    ]
    .map(String::from)
    .to_vec()
}

// ------------------------------------------------------------------------------------------------------------- the golden pass

#[test]
fn a_code_issue_goes_from_its_plan_to_review_in_one_pass() {
    let rig = accepted_rig();
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        (report.advanced, report.handed_back, report.waiting),
        (1, 0, 0),
        "{report:?}"
    );
    // Every write, once, in the order the skill posts them. Not one is missing, not one is extra.
    assert_eq!(rig.w.written(), golden_writes());
    // And the stations, gates and steps among them: the red commit is imported and gated and RECORDED, not pushed; the implementer
    // runs; the green gate passes, and only then the first push, then its record; the evidence and the PR; the judging record BEFORE
    // the product owner; the verdict gate BEFORE the screenshots, the accepted record and the PR's block.
    let want: Vec<String> = [
        "C:red_test_writer",
        "C:import",
        "C:red",
        "W:comment **Factory \u{b7} red** `H1`",
        "C:implement",
        "C:import",
        "C:green",
        "W:push clm-7-docs-page@H2",
        "W:comment **Factory \u{b7} green** `H2`",
        "C:reviewer",
        "W:comment **Factory \u{b7} review 1: pass** `H2`",
        "C:capture",
        "C:evidence_check",
        "W:evidence H2",
        "W:pr open",
        "W:comment **Factory \u{b7} PR** https://github.com/o/r/pull/9",
        "C:prepare",
        "W:comment **Factory \u{b7} judging** `H2`",
        "C:product_owner",
        "C:accept_verdict",
        "W:accept H2 1 c1.png,c2.png,c3.png,c4.png",
        "W:comment **Factory \u{b7} accepted** `H2`",
        "W:owner block set",
        "W:state In Review",
    ]
    .map(String::from)
    .to_vec();
    let got = timeline(&rig);
    assert_eq!(got, want);
    // The two that matter most, said on their own: the red PASS does not push (the first push is the green PASS's), and `accepted` comes
    // after the verdict gate that passed.
    assert!(
        at(&got, "C:red") < at(&got, "W:comment **Factory \u{b7} red** `H1`")
            && at(&got, "W:comment **Factory \u{b7} red** `H1`") < at(&got, "C:implement")
    );
    assert!(
        at(&got, "C:green") < at(&got, BRANCH_PUSH.replace("push", "W:push").as_str()),
        "the push waits for the green PASS: {got:#?}"
    );
    assert!(
        !got[..at(&got, "C:green")]
            .iter()
            .any(|e| e.starts_with("W:push")),
        "nothing is pushed before the green gate: {got:#?}"
    );
    assert!(at(&got, "C:accept_verdict") < at(&got, "W:comment **Factory \u{b7} accepted** `H2`"));
    assert!(rig.w.gate_passed.get() && !rig.w.accepted_early.get());
    // Each record exactly once, none of the others.
    for (kind, n) in [
        ("red", 1),
        ("green", 1),
        ("review 1: pass", 1),
        ("PR", 1),
        ("judging", 1),
        ("accepted", 1),
        ("rejected", 0),
        ("deferred", 0),
        ("judging void", 0),
        ("handed back", 0),
    ] {
        assert_eq!(
            comments_of(&rig, kind).len(),
            n,
            "{kind}: {:?}",
            rig.w.written()
        );
    }
    assert_eq!(
        rig.w
            .written()
            .iter()
            .filter(|w| w.starts_with("push"))
            .count(),
        1
    );
    // What the stations were given: the implementer the red commit the red import made, the green gate the same commit, the red gate
    // the branch's base (no rejection round has moved it).
    assert_eq!(
        rig.w
            .implement_asked
            .borrow()
            .iter()
            .map(|a| a.1.clone())
            .collect::<Vec<_>>(),
        [sha(1)]
    );
    assert_eq!(*rig.w.green_reds.borrow(), [sha(1)]);
    assert_eq!(*rig.w.gate_bases.borrow(), [None]);
    assert_eq!(rig.w.s.borrow().state, "In Review");
    assert_eq!(rig.store.round(ID, ACCEPT).unwrap(), 0);
    // A second pass over the finished issue writes and runs nothing.
    let (written, steps) = (rig.w.written(), counts(&rig));
    rig.run();
    assert_eq!((rig.w.written(), counts(&rig)), (written, steps));
}

// ---------------------------------------------------------------------------------------------------------- the second round

fn rejected_writes() -> Vec<String> {
    [
        "comment **Factory \u{b7} red** `H1`",
        BRANCH_PUSH,
        "comment **Factory \u{b7} green** `H2`",
        "comment **Factory \u{b7} review 1: pass** `H2`",
        "evidence H2",
        "pr open",
        "comment **Factory \u{b7} PR** https://github.com/o/r/pull/9",
        "comment **Factory \u{b7} judging** `H2`",
        "accept H2 1 c1.png,c2.png",
        "comment **Factory \u{b7} rejected 1** `H2`",
        "comment **Factory \u{b7} red** `H3`",
        "push clm-7-docs-page@H4",
        "comment **Factory \u{b7} green** `H4`",
        "comment **Factory \u{b7} review 1: pass** `H4`",
        "evidence H4",
        "pr edit #9",
        "comment **Factory \u{b7} judging** `H4`",
        "accept H4 2 c1.png,c2.png,c3.png,c4.png",
        "comment **Factory \u{b7} accepted** `H4`",
        "owner block set",
        "state In Review",
    ]
    .map(String::from)
    .to_vec()
}

#[test]
fn a_rejected_then_accepted_issue_goes_through_a_second_round() {
    let rig = rejected_rig();
    // The rejection comes first and the round it asks for is built by the same pass or the next: run until nothing more is written.
    let report = rig.run();
    assert!(report.errors.is_empty(), "{report:?}");
    settle(&rig);
    let writes: Vec<String> = rig.w.written().iter().map(|w| norm(w)).collect();
    assert_eq!(writes, rejected_writes());
    // The order among the stations and the writes: the rejection round is red, red gate, implementer, green gate (and only then the
    // push), review of the NEW head, evidence of it, a new judging at the new head, and the accepted record only after its verdict gate.
    let got = timeline(&rig);
    let tail = &got[at(&got, "W:comment **Factory \u{b7} rejected 1** `H2`")..];
    let want: Vec<String> = [
        "W:comment **Factory \u{b7} rejected 1** `H2`",
        "C:red_test_writer",
        "C:import",
        "C:red",
        "W:comment **Factory \u{b7} red** `H3`",
        "C:implement",
        "C:import",
        "C:green",
        "W:push clm-7-docs-page@H4",
        "W:comment **Factory \u{b7} green** `H4`",
        "C:reviewer",
        "W:comment **Factory \u{b7} review 1: pass** `H4`",
        "C:prepare",
        "C:capture",
        "C:evidence_check",
        "W:evidence H4",
        "W:pr edit #9",
        "C:prepare",
        "W:comment **Factory \u{b7} judging** `H4`",
        "C:product_owner",
        "C:accept_verdict",
        "W:accept H4 2 c1.png,c2.png,c3.png,c4.png",
        "W:comment **Factory \u{b7} accepted** `H4`",
        "W:owner block set",
        "W:state In Review",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(tail, want);
    // The first judging rejected after its verdict gate, and nothing was accepted until the second one's.
    assert!(
        at(&got, "C:accept_verdict") < at(&got, "W:comment **Factory \u{b7} rejected 1** `H2`")
    );
    assert!(!rig.w.accepted_early.get());
    assert_eq!(comments_of(&rig, "accepted").len(), 1);
    assert_eq!(comments_of(&rig, "judging").len(), 2);
    assert!(
        comments_of(&rig, "deferred").is_empty() && comments_of(&rig, "judging void").is_empty()
    );
    // The rejected record carries the finding; the round's red record says which rejection it is for; its green record says which one it
    // fixes (and the first, which fixed none, says nothing of the kind).
    let rejected = comments_of(&rig, "rejected 1").pop().unwrap();
    assert!(
        rejected.contains("nothing moved when the street was dragged")
            && rejected.contains("click twice"),
        "{rejected}"
    );
    let (reds, greens) = (comments_of(&rig, "red"), comments_of(&rig, "green"));
    assert_eq!((reds.len(), greens.len()), (2, 2));
    assert!(
        reds[0].lines().nth(1) != Some("For rejection: 1")
            && reds[1].lines().nth(1) == Some("For rejection: 1"),
        "{reds:?}"
    );
    assert!(!greens[0].contains("Fixes rejection:"), "{}", greens[0]);
    assert!(
        greens[1].starts_with(&format!(
            "**Factory \u{b7} green** `{}`\nFixes rejection: 1\n",
            sha(4)
        )),
        "{}",
        greens[1]
    );
    // The round: the product owner was asked twice, the implementer was given the round's red commit and the finding, the red gate
    // judged what the round added to the head the gates had passed, and the counter says one rejection.
    assert_eq!(rig.w.called("product_owner"), 2);
    let asked = rig.w.implement_asked.borrow().clone();
    assert_eq!(
        asked.iter().map(|a| a.1.clone()).collect::<Vec<_>>(),
        [sha(1), sha(3)]
    );
    assert!(
        asked[1]
            .0
            .as_deref()
            .unwrap_or_default()
            .contains("nothing moved when the street was dragged"),
        "{asked:?}"
    );
    assert_eq!(*rig.w.gate_bases.borrow(), [None, Some(sha(2))]);
    assert_eq!(rig.store.round(ID, ACCEPT).unwrap(), 1);
    assert!(rig.store.round(ID, ACCEPT).unwrap() <= rig.cfg.rounds_accept);
    assert_eq!(rig.w.s.borrow().state, "In Review");
    assert_eq!(
        rig.w
            .written()
            .iter()
            .filter(|w| w.starts_with("push"))
            .count(),
        2
    );
}

// -------------------------------------------------------------------------------------------------------------------- the kills

/// How a run is allowed to end after a kill at write `n` (1-based; `after`: the write was applied and the kill came right after it).
///
/// The windows are the judging windows, the span from a `judging` record being posted to its outcome (the `accepted` or `rejected`
/// record) being posted: a pass killed inside one has asked the product owner (or was about to) and recorded no outcome, so the next
/// pass DEFERS the head to a person rather than ask again, as the skill does. A kill anywhere else converges on the golden writes.
fn in_window(windows: &[(usize, usize)], n: usize, after: bool) -> Option<(usize, usize)> {
    windows.iter().copied().find(|&(judging, outcome)| {
        (n > judging || (n == judging && after)) && (n < outcome || (n == outcome && !after))
    })
}

/// Kills the pass at every write of the run `make` makes, both just before the write is applied and just after, runs it to quiet and
/// checks the end. `windows`: the (judging, outcome) write numbers of the golden run.
///
/// Allowed repeats, stated:
/// - a gate, the reviewer, the capture, the evidence check and the merge station killed in the middle of their step run once more:
///   at most one more than the golden run;
/// - the red test-writer, the implementer, every import, the product owner and the verdict gate NEVER run more than the golden run does
///   (their effects are in the worktree or the issue's records before any write a kill can land on);
/// - two writes may be repeated, and only when the kill came right after them: the evidence branch's publish (it is idempotent) and the
///   PR body's edit after a PR that was opened but not yet recorded. Nothing else is ever written twice.
fn sweep(name: &str, make: fn() -> Rig, windows: &[(usize, usize)]) {
    let whole = make();
    settle(&whole);
    let golden = whole.w.written();
    let golden_counts = counts(&whole);
    assert!(!whole.w.accepted_early.get(), "{name}");
    for n in 1..=golden.len() {
        for after in [false, true] {
            let rig = make();
            if after {
                rig.w.kill_after.set(Some(n));
            } else {
                rig.w.fail_at.set(Some(n));
                rig.w.kill.set(true);
            }
            assert!(
                catch_unwind(AssertUnwindSafe(|| rig.run())).is_err(),
                "{name}: write {n} (after: {after}) was reached"
            );
            rig.w.fail_at.set(None);
            rig.w.kill_after.set(None);
            settle(&rig);
            let all = rig.w.written();
            let what = format!("{name}: killed at write {n}, after: {after}\n{all:#?}");
            // Never an acceptance that the verdict gate did not pass, never two outcomes for one judging.
            assert!(!rig.w.accepted_early.get(), "{what}");
            let accepted = comments_of(&rig, "accepted").len();
            let deferred = comments_of(&rig, "deferred").len();
            assert!(accepted + deferred <= 1, "{what}");
            let mut judgings = comments_of(&rig, "judging");
            judgings.sort();
            judgings.dedup();
            assert_eq!(
                judgings.len(),
                comments_of(&rig, "judging").len(),
                "a judging twice: {what}"
            );
            match in_window(windows, n, after) {
                Some((judging, outcome)) => {
                    // The judging stands, the screenshots may or may not be out, and a deferral and the move to review follow: nothing
                    // is accepted or rejected for that judging.
                    assert_eq!((accepted, deferred), (0, 1), "{what}");
                    let (head, tail) = all.split_at(all.len() - 2);
                    assert!(head.len() >= judging && head.len() < outcome, "{what}");
                    assert_eq!(head, &golden[..head.len()], "{what}");
                    assert!(
                        tail[0].starts_with("comment **Factory \u{b7} deferred**")
                            && tail[1] == "state In Review",
                        "{what}"
                    );
                }
                None => {
                    // Everything is written once: the golden writes, plus the one repeat a kill right after a write allows.
                    let mut extra = all.clone();
                    for w in &golden {
                        let at = extra
                            .iter()
                            .position(|e| e == w)
                            .unwrap_or_else(|| panic!("{w} is missing: {what}"));
                        extra.remove(at);
                    }
                    let allowed: Vec<String> = match golden[n - 1].as_str() {
                        w if after && w.starts_with("evidence ") => vec![w.to_string()],
                        "pr open" if after => vec!["pr edit #9".to_string()],
                        _ => vec![],
                    };
                    assert_eq!(extra, allowed, "{what}");
                    assert_eq!(accepted, 1, "{what}");
                    // The writes that are not the repeat keep the golden order.
                    let mut kept = all.clone();
                    if let Some(w) = allowed.first() {
                        // The repeat comes after the write it repeats (or follows).
                        let repeat = n + kept[n..]
                            .iter()
                            .position(|e| e == w)
                            .unwrap_or_else(|| panic!("no repeat of {w}: {what}"));
                        kept.remove(repeat);
                    }
                    assert_eq!(kept, golden, "{what}");
                }
            }
            assert_eq!(rig.w.s.borrow().state, "In Review", "{what}");
            // The repeats of the stations.
            for ((step, ran), (_, golden_ran)) in counts(&rig).into_iter().zip(&golden_counts) {
                let limit = match step {
                    "red" | "green" | "reviewer" | "capture" | "evidence_check" | "prepare" => {
                        golden_ran + 1
                    }
                    _ => *golden_ran,
                };
                assert!(
                    ran <= limit,
                    "{step} ran {ran} times, at most {limit}: {what}\n{:?}",
                    counts(&rig)
                );
            }
            // The first push is the green PASS's and there is one for each build.
            let (pushes, golden_pushes) = (
                all.iter().filter(|w| w.starts_with("push")).count(),
                golden.iter().filter(|w| w.starts_with("push")).count(),
            );
            if in_window(windows, n, after).is_some() {
                assert!(pushes <= golden_pushes, "{what}");
            } else {
                assert_eq!(pushes, golden_pushes, "{what}");
            }
        }
    }
}

#[test]
fn killing_the_pass_at_every_write_and_rerunning_repeats_nothing() {
    // Covers every write of the accepted run (12) and of the rejected-then-accepted run (21), before and after each is applied.
    sweep("accepted", accepted_rig, &[(8, 10)]);
    sweep("rejected then accepted", rejected_rig, &[(8, 10), (17, 19)]);
}

// ----------------------------------------------------------------------------------------------------------- no host gate

/// The host's shell as the acceptance gates see it: records every command, answers each gate's own pass line (and `none` for a past
/// conflict), and tells the world the verdict gate ran, as the world's own fake does.
struct HostShell<'a> {
    w: &'a World,
    seen: RefCell<Vec<Cmd>>,
}

impl Shell for HostShell<'_> {
    fn run(&self, cmd: &Cmd) -> CmdOut {
        self.seen.borrow_mut().push(cmd.clone());
        let stdout = match cmd.args.get(1).map(String::as_str) {
            Some("accept-scope") => {
                self.w.call("accept_scope");
                "PASS accept-scope gate"
            }
            Some("verdict") => {
                self.w.call("accept_verdict");
                let at = cmd.args.iter().position(|a| a == "--verdict").unwrap() + 1;
                assert!(
                    std::fs::read_to_string(&cmd.args[at]).is_ok(),
                    "the verdict file is saved before the gate runs"
                );
                self.w.gate_passed.set(true);
                "PASS verdict gate"
            }
            Some("past-conflict") => "none",
            other => panic!("an unknown host command: {other:?} {:?}", cmd.args),
        };
        CmdOut {
            stdout: stdout.to_string(),
            stderr: String::new(),
            status: Some(0),
        }
    }
}

/// Runs the pass over `rig` until quiet with the acceptance gates through the real `HostAccept` over `shell`.
fn run_through_host_accept(rig: &Rig, shell: &HostShell) {
    let parent_env: Vec<(String, String)> = [
        ("PATH", "/usr/bin"),
        ("HOME", "/h"),
        ("GH_TOKEN", "g"),
        ("LINEAR_API_KEY", "l"),
        ("ANTHROPIC_API_KEY", "a"),
        ("DATABASE_URL", "postgres://p"),
        ("E2E_PORT", "1"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec();
    let accept = HostAccept {
        main: "/m".into(),
        parent_env,
        shell,
    };
    for _ in 0..4 {
        let before = rig.w.written().len();
        rig.run_over_all(&rig.w, &rig.w, &accept);
        if rig.w.written().len() == before {
            break;
        }
    }
}

#[test]
fn a_code_issue_never_touches_the_host_gate_path() {
    for (name, make, finished) in [
        ("accepted", accepted_rig as fn() -> Rig, golden_writes()),
        ("rejected", rejected_rig, rejected_writes()),
    ] {
        let rig = make();
        let shell = HostShell {
            w: &rig.w,
            seen: RefCell::default(),
        };
        run_through_host_accept(&rig, &shell);
        // The pass went all the way (so the proof covers every step, the rejection round included).
        let writes: Vec<String> = rig.w.written().iter().map(|w| norm(w)).collect();
        assert_eq!(writes, finished, "{name}");
        // The host gates: neither the docs gate nor the tests gate was asked, nor was the host's database (the sandbox makes its own),
        // nor was a workspace's setup owed (`just setup` runs the branch's justfile on the host): the code flow's red and green gates
        // are the only gates there were, and they are the gate sandbox's seam.
        let gates = |c: &str| rig.w.called(c);
        assert_eq!(
            gates("gate"),
            0,
            "{name}: the host's docs/tests gate was asked"
        );
        assert_eq!(gates("owe_setup"), 0, "{name}: a setup was owed");
        assert_eq!(
            rig.w.database_asked.get(),
            0,
            "{name}: the host's database was asked for"
        );
        assert_eq!(
            (
                gates("writer"),
                gates("test_writer"),
                gates("replan"),
                gates("faults_check")
            ),
            (0, 0, 0, 0),
            "{name}"
        );
        assert_eq!(
            gates("red"),
            if name == "accepted" { 1 } else { 2 },
            "{name}"
        );
        assert_eq!(
            gates("green"),
            if name == "accepted" { 1 } else { 2 },
            "{name}"
        );
        // The workspace is the only host step besides: made once (the real one runs `just setup` once, at the creation of the worktree).
        // Every later call finds it.
        assert!(
            rig.w
                .calls
                .borrow()
                .iter()
                .filter(|c| c.starts_with("ensure_workspace"))
                .count()
                >= 1
        );
        // The ONLY commands the host ran in the whole pass are the data-only acceptance gates and the past-conflict check, run from the
        // main checkout's scripts in the worktree with an allow-listed environment: no `just`, no `cargo`, no `npm`, no `node`, no shell,
        // no script of the branch.
        let seen = shell.seen.borrow();
        assert!(!seen.is_empty(), "{name}");
        for cmd in seen.iter() {
            assert_eq!(cmd.program, "python3", "{name}: {:?}", cmd.args);
            let script = cmd.args[0].as_str();
            assert!(
                script == "/m/.claude/factory/gate.py" || script == "/m/.claude/factory/batch.py",
                "{name}: {script}"
            );
            assert!(
                ["accept-scope", "verdict", "past-conflict"].contains(&cmd.args[1].as_str()),
                "{name}: {:?}",
                cmd.args
            );
            assert_eq!(cmd.cwd.as_deref(), Some(rig.w.dir.as_path()), "{name}");
            let env: Vec<&str> = cmd
                .env_only
                .as_ref()
                .expect("an allow-listed environment")
                .iter()
                .map(|(k, _)| k.as_str())
                .collect();
            assert_eq!(
                env.iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>(),
                ["HOME", "PATH"],
                "{name}"
            );
            for banned in [
                "just", "cargo", "npm", "npx", "node", "bash", "sh", "make", "git", "gh", "docker",
                "sbx",
            ] {
                assert!(
                    cmd.program != banned
                        && !cmd
                            .args
                            .iter()
                            .any(|a| a == banned || a.ends_with(&format!("/{banned}"))),
                    "{name}: {banned} in {:?}",
                    cmd.args
                );
            }
        }
        let verbs: Vec<&str> = seen.iter().map(|c| c.args[1].as_str()).collect();
        assert_eq!(
            verbs.iter().filter(|v| **v == "verdict").count(),
            if name == "accepted" { 1 } else { 2 },
            "{name}: {verbs:?}"
        );
        assert!(
            verbs.contains(&"accept-scope") && verbs.contains(&"past-conflict"),
            "{name}: {verbs:?}"
        );
        // The accept-scope gate is given the merge base the worktree reports, never a branch ref.
        let scope = seen.iter().find(|c| c.args[1] == "accept-scope").unwrap();
        assert_eq!(
            scope.args[2..],
            [
                "--repo",
                rig.w.dir.to_str().unwrap(),
                "--base",
                sha(0).as_str()
            ],
            "{name}"
        );
        // And the `accepted` record still follows its verdict gate.
        assert!(!rig.w.accepted_early.get(), "{name}");
    }
}

// ----------------------------------------------------------------------------------------------------------------- dry run

#[test]
fn dry_run_for_a_code_issue_runs_nothing() {
    let rig = accepted_rig();
    let (comments, labels) = (
        rig.w.s.borrow().comments.len(),
        rig.w.s.borrow().labels.clone(),
    );
    let report = rig.run_with(ImplementOpts {
        dry_run: true,
        ..Default::default()
    });
    assert_eq!(
        report.lines,
        ["CLM-7: would make the workspace"],
        "{report:?}"
    );
    assert!(report.errors.is_empty(), "{report:?}");
    // It starts no station and no gate, makes no workspace, writes nothing, holds no lease and bumps no counter.
    assert!(
        rig.w.calls.borrow().is_empty(),
        "{:?}",
        rig.w.calls.borrow()
    );
    assert!(rig.w.trace.borrow().is_empty() && rig.w.written().is_empty());
    let s = rig.w.s.borrow();
    assert_eq!(
        (
            s.comments.len(),
            &s.labels,
            s.wt.clone(),
            s.pushed.clone(),
            s.state.clone()
        ),
        (comments, &labels, None, None, String::new())
    );
    for step in ["red", "green", "docs", "tests", "setup"] {
        assert!(rig.store.step(ID, step).unwrap().is_none(), "{step}");
    }
    for counter in [RED, GREEN, ACCEPT] {
        assert_eq!(rig.store.round(ID, counter).unwrap(), 0, "{counter}");
    }
    assert_eq!(rig.w.nwrites.get(), 0);
    // The same over a finished issue: it is read and left alone.
    let rig = accepted_rig();
    rig.run();
    let (written, steps) = (rig.w.written(), counts(&rig));
    let trace = rig.w.trace.borrow().len();
    let report = rig.run_with(ImplementOpts {
        dry_run: true,
        ..Default::default()
    });
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        (rig.w.written(), counts(&rig), rig.w.trace.borrow().len()),
        (written, steps, trace)
    );
}

// -------------------------------------------------------------------------------------------------------------- heavy limit

/// The spawner of the gate sandbox's steps: records each command and how many heavy leases there were the moment it started (its own
/// included: the lease is written before the process starts).
struct Spawns<'a> {
    store: &'a Store,
    now: i64,
    started: RefCell<Vec<Cmd>>,
    heavy_at_start: RefCell<Vec<u32>>,
}

impl Spawner for Spawns<'_> {
    fn spawn(&self, wrapper: &Cmd, _out: File, _err: File) -> Result<u32, String> {
        self.started.borrow_mut().push(wrapper.clone());
        self.heavy_at_start
            .borrow_mut()
            .push(self.store.running_heavy(self.now).unwrap());
        // A pid that lives (the test runner's parent), so a later poll finds the step running.
        Ok(std::os::unix::process::parent_id())
    }
}

const LIMIT: u32 = 5;

/// What one pass over a rig did through the real gates: the report, the commands the gate sandbox's steps started, the heavy leases
/// there were as each started, and how often the host's database was asked for.
struct Through {
    report: ImplementReport,
    argvs: Vec<Vec<String>>,
    heavy_at_start: Vec<u32>,
    database_asked: u32,
}

/// One pass over `rig` with the REAL routed gates (the host's docs gate and the gate sandbox's) over a spawner that never finishes.
fn pass_through_real_gates(rig: &Rig) -> Through {
    let now = rig.now.get();
    let root = rig._tmp.path().canonicalize().unwrap();
    let gate = GateCmd {
        main: root.join("main"),
        worktrees: rig.w.dir.parent().unwrap().to_path_buf(),
        logs_dir: root.join("logs"),
        scratch_dir: root.join("gate-scratch"),
        docs_timeout: std::time::Duration::from_secs(600),
        tests_timeout: std::time::Duration::from_secs(7200),
        parent_env: vec![
            ("PATH".into(), "/usr/bin".into()),
            ("GH_TOKEN".into(), "secret".into()),
        ],
    };
    std::fs::create_dir_all(&gate.main).unwrap();
    let sandbox = GateSandboxConfig {
        cpus: 2,
        memory: "8g".into(),
        red_timeout_min: 30,
        green_timeout_min: 45,
        app_timeout_min: 20,
        provision_script: "/opt/provision.sh".into(),
        tiles_dir: "/srv/tiles".into(),
        registries: vec!["index.crates.io".into()],
        template: None,
    };
    let spawner = Spawns {
        store: &rig.store,
        now,
        started: RefCell::default(),
        heavy_at_start: RefCell::default(),
    };
    let invocation = Invocation {
        exe: "/opt/kiln/bin/kiln".into(),
        config_file: "/etc/kiln.toml".into(),
        root: root.join("main"),
    };
    let asked = std::cell::Cell::new(0u32);
    let database = |_: &str, _: u16| {
        asked.set(asked.get() + 1);
        Err("docker is down".to_string())
    };
    let steps = Steps {
        store: &rig.store,
        spawner: &spawner,
        heavy_limit: LIMIT,
    };
    let gates = real_gates(
        &rig.cfg, &gate, steps, &database, &sandbox, 2001, invocation,
    );
    let report = rig.run_over(&gates, &rig.w);
    let argvs = spawner
        .started
        .borrow()
        .iter()
        .map(|w| w.args[4..].to_vec())
        .collect();
    let heavy_at_start = spawner.heavy_at_start.borrow().clone();
    Through {
        report,
        argvs,
        heavy_at_start,
        database_asked: asked.get(),
    }
}

/// A code issue whose red gate is owed, while `held` other issues hold a heavy lease each.
fn red_owed_with_others_heavy(held: u32) -> Rig {
    let rig = rig_for(
        &Scene {
            name: "red owed",
            wt: Some(sha(5)),
            pr: None,
            records: vec![],
            says: "",
        },
        FLOW,
    );
    let now = rig.now.get();
    for n in 0..held {
        let other = Lease {
            issue: format!("CLM-{}", 101 + n),
            step: "red".into(),
            head: "a".repeat(40),
            pid: std::os::unix::process::parent_id(),
            started_at: now,
            expires_at: now + 100_000,
            heavy: true,
            verdict_path: None,
        };
        rig.store.begin_step(&other).unwrap();
    }
    rig
}

#[test]
fn five_code_issues_respect_the_heavy_limit() {
    // The pass runs one issue at a time and starts its gate as a heavy background step; what keeps five of them from becoming six is
    // the lease table the steps share. So: with 0..=4 other issues holding a heavy lease this issue (the first .. the fifth, limit
    // five) starts its red gate, the slot count it saw never above the limit; with five holding one (the sixth) it does not start,
    // waits (no hand-back, no failure, no round spent, nothing written), and starts when one of them is done.
    for held in 0..=LIMIT {
        let rig = red_owed_with_others_heavy(held);
        let Through {
            report,
            argvs,
            heavy_at_start,
            database_asked,
        } = pass_through_real_gates(&rig);
        let what = format!("{held} other issues hold a heavy lease");
        assert!(
            report.errors.is_empty() && report.handed_back == 0 && report.waiting == 1,
            "{what}: {report:?}"
        );
        assert!(rig.w.written().is_empty(), "{what}: {:?}", rig.w.written());
        assert_eq!(
            database_asked, 0,
            "{what}: the host database is not the code gates'"
        );
        assert_eq!(
            rig.store.round(ID, RED).unwrap(),
            0,
            "{what}: a gate that runs or waits spends no round"
        );
        if held < LIMIT {
            // This issue's red gate runs, and is the one that takes the slot.
            assert_eq!(argvs.len(), 1, "{what}");
            assert_eq!(heavy_at_start, [held + 1], "{what}");
            assert_eq!(
                argvs[0][1..3],
                ["gate-sandbox", "run"],
                "{what}: {:?}",
                argvs[0]
            );
            assert!(
                argvs[0].iter().all(|a| !a.contains("gate.py")),
                "{what}: {:?}",
                argvs[0]
            );
            assert_eq!(
                rig.store.running_heavy(rig.now.get()).unwrap(),
                held + 1,
                "{what}"
            );
        } else {
            // The slots are full: nothing started, the lease table is as it was, the gate has no lease of its own.
            assert!(argvs.is_empty() && heavy_at_start.is_empty(), "{what}");
            assert_eq!(
                rig.store.running_heavy(rig.now.get()).unwrap(),
                LIMIT,
                "{what}"
            );
            assert!(rig.store.step(ID, "red").unwrap().is_none(), "{what}");
            assert!(
                report
                    .lines
                    .iter()
                    .any(|l| l.contains("heavy steps are at their limit")),
                "{what}: {report:?}"
            );
        }
        assert!(heavy_at_start.iter().all(|h| *h <= LIMIT), "{what}");
    }
    // When one of the five is done, the waiting one starts on the next pass and the limit still holds.
    let rig = red_owed_with_others_heavy(LIMIT);
    assert!(pass_through_real_gates(&rig).argvs.is_empty());
    rig.store.finish_step("CLM-101", "red").unwrap();
    let then = pass_through_real_gates(&rig);
    assert!(
        then.report.errors.is_empty() && then.report.handed_back == 0,
        "{:?}",
        then.report
    );
    assert_eq!((then.argvs.len(), then.heavy_at_start), (1, vec![LIMIT]));
    assert_eq!(rig.store.running_heavy(rig.now.get()).unwrap(), LIMIT);
}
