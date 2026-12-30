//! The tests flow of the implement pass (T1 and T2 of the design): the test-writer builds passing tests, `gate.py tests` proves
//! each of them against the plan's faults, and the rest of the pass (review, evidence, PR, prepare) is the docs flow's.
//!
//! What this flow adds to the docs flow:
//! - The test-writer is given the plan without its `## Faults`, the gate's BRIEF report or the review's findings, and an issue
//!   text without the factory's records (which hold the faults and the full report). Nothing else, no path to either.
//! - Each bug the test-writer found is filed once (`IssueCreator`) before anything is imported; an answer with no tests is a
//!   hand-back naming the issues filed.
//! - The gate runs with the plan's faults, `--brief` (its output is the brief report, the full one is in a file under the
//!   scratch folder, never the logs) and, after a rebase, `--proved <the head of the newest `tests` record>`. That proof is
//!   kept only while the record is newer than the newest plan: a replan changes the faults, so an older record proves nothing.
//! - A `FAIL` because a new test catches no fault goes back to the test-writer once (brief report), then to the planner once
//!   (`## Faults` replaced, checked by `gate.py faults`, posted as a new plan record), then to a person with the full report.
//!   The counters are not reset by a replan.
//! - The `tests` record holds the full report, the notes and the issues filed; the PR's Proof table lists test -> fault caught
//!   and its Unknowns the faults nothing caught, those that were not run or gave no verdict, and the bugs filed.

use crate::intake::plan_check::{Reply as PlanReply, check_plan, parse_reply};
use kiln_core::facts::IssueFacts;
use kiln_core::record::Record;
use kiln_core::station::Reply;
use serde::{Deserialize, Serialize};

use super::*;
use crate::sandbox::runner::{budget_hand_back, plan_without_faults};
use crate::shared::source::IssueText;
use kiln_core::faults::FaultsOutcome;

/// The first words of a revised plan, after its header.
const REVISED: &str = "The faults were revised.";

/// What goes back to the test-writer.
pub(super) enum Back<'a> {
    /// The first round.
    Nothing,
    /// The tests gate's brief report, and the full one the faults to scrub from its problems are known from.
    Report(&'a str, &'a str),
    /// The review's findings.
    Findings(&'a str),
}

// ------------------------------------------------------------------------------------------------ what survives a pass

/// A bug the test-writer found and the issue it was filed as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BugRef {
    key: String,
    test: String,
}

/// What the `tests` record and the PR need of the writer's rounds, kept under the scratch folder between passes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Meta {
    bugs: Vec<BugRef>,
    notes: String,
}

fn meta_path(env: &ImplementEnv, id: &str) -> Result<PathBuf, End> {
    let implement = env.cfg.implement().map_err(|p| End::Failed(format!("[implement] does not load: {}", p.join("; "))))?;
    let number = crate::implement::workspace::issue_number(id).ok_or_else(|| End::Failed(format!("{id} has no issue number")))?;
    Ok(implement.scratch_dir.join(format!("clm-{number}")).join("tests-meta.json"))
}

fn load_meta(env: &ImplementEnv, id: &str) -> Result<Meta, End> {
    let path = meta_path(env, id)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| End::Failed(format!("{} is not readable: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Meta::default()),
        Err(e) => failed(format!("{} cannot be read: {e}", path.display())),
    }
}

fn save_meta(env: &ImplementEnv, id: &str, meta: &Meta) -> Result<(), End> {
    let path = meta_path(env, id)?;
    let fail = |e: &dyn std::fmt::Display| End::Failed(format!("{} cannot be written: {e}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| fail(&e))?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_string(meta).map_err(|e| fail(&e))?).map_err(|e| fail(&e))?;
    std::fs::rename(&temp, &path).map_err(|e| fail(&e))
}

// ------------------------------------------------------------------------------------------------------- the records

/// A record's place in time, as `next_step` orders them.
fn key(r: &Record) -> (i64, String) {
    (r.created_at, r.comment_id.clone())
}

/// The place of the newest counting plan record.
fn plan_key(env: &ImplementEnv, records: &[Record]) -> Option<(i64, String)> {
    records.iter().filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::Plan)).map(key).max()
}

fn counting_records(env: &ImplementEnv, comments: &[kiln_core::record::Comment]) -> Vec<Record> {
    comments.iter().filter_map(parse_record).filter(|r| env.trust.counts(r)).collect()
}

/// Whether the flow's record for the head is already posted. In the tests flow it must also be newer than the newest plan: a
/// record made under other faults is not this gate's.
pub(super) fn recorded(env: &ImplementEnv, cx: &Ctx, now: &IssueText) -> bool {
    let records = counting_records(env, &now.comments);
    let plan = plan_key(env, &records);
    records.iter().any(|r| match (&r.kind, cx.flow) {
        (RecordKind::Docs { sha }, Flow::Docs) => *sha == cx.head,
        (RecordKind::Tests { sha }, Flow::Tests) => *sha == cx.head && plan.as_ref().is_none_or(|p| key(r) > *p),
        _ => false,
    })
}

/// A `tests` record for the head exists but none newer than the newest plan: the faults changed since, so the gate runs again.
pub(super) fn stale(env: &ImplementEnv, facts: &IssueFacts) -> bool {
    let Some(head) = facts.worktree.as_ref().map(|w| w.head.as_str()) else {
        return false;
    };
    let plan = plan_key(env, &facts.records);
    let at_head: Vec<(i64, String)> =
        facts.records.iter().filter(|r| env.trust.counts(r) && matches!(&r.kind, RecordKind::Tests { sha } if sha == head)).map(key).collect();
    !at_head.is_empty() && plan.is_some_and(|p| at_head.iter().all(|k| *k < p))
}

/// `--proved`: the head of the newest `tests` record made under the plan's present faults, when it is not the head itself.
fn proved_head(env: &ImplementEnv, cx: &Ctx) -> Option<String> {
    let plan = plan_key(env, &cx.facts.records);
    cx.facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r))
        .filter_map(|r| match &r.kind {
            RecordKind::Tests { sha } if *sha != cx.head && plan.as_ref().is_none_or(|p| key(r) > *p) => Some((key(r), sha.clone())),
            _ => None,
        })
        .max()
        .map(|(_, sha)| sha)
}

/// The report with the faults of the proof it keeps. When a rebase changed nothing the proof rests on (`--proved`), the gate runs no fault
/// and says only at which head they were run; that head's `tests` record holds what they showed. Without its lines the PR would
/// have no proof, and the review's findings nothing to be scrubbed with.
fn with_kept_proof(env: &ImplementEnv, cx: &Ctx, report: &str) -> String {
    let kept = proved_head(env, cx).filter(|sha| report.lines().any(|l| l.trim_start().starts_with(&format!("the faults were run at {sha}:"))));
    let earlier = kept.and_then(|sha| {
        let of_head = |r: &&Record| env.trust.counts(r) && matches!(&r.kind, RecordKind::Tests { sha: at } if *at == sha);
        let record = cx.facts.records.iter().filter(of_head).max_by_key(|r| key(r))?;
        fenced(&cx.text.comments.iter().find(|c| c.id == record.comment_id)?.body)
    });
    // What the new report says itself (the verdict, its tests, how the proof was had) is not taken from the old one.
    let own = ["PASS ", "new test: ", "page: ", "problem: ", "the faults "];
    let lines: Vec<String> =
        earlier.iter().flat_map(|e| e.lines()).filter(|l| !own.iter().any(|p| l.trim_start().starts_with(p))).map(str::to_string).collect();
    if lines.is_empty() { report.to_string() } else { format!("{}\n{}", report.trim_end(), lines.join("\n")) }
}

/// The `tests` record: the full report, the writer's notes and the issues filed.
pub(super) fn record(env: &ImplementEnv, cx: &Ctx, full_report: &str) -> Result<String, End> {
    // Redacted only now, and but for the head the proof was made at: `with_kept_proof` finds the proof by that sha.
    let proved = proved_head(env, cx);
    let shas: Vec<&str> = std::iter::once(cx.head.as_str()).chain(proved.as_deref()).collect();
    let full_report = &redact_except(&with_kept_proof(env, cx, full_report), env.secrets, &shas);
    let meta = load_meta(env, cx.id)?;
    let keys: Vec<String> = meta.bugs.iter().map(|b| b.key.clone()).collect();
    let body = implement_text::tests_record(&cx.head, full_report, &meta.notes, &keys).map_err(End::Failed)?;
    Ok(redact_except(&body, env.secrets, &shas))
}

// -------------------------------------------------------------------------------------------------------- the plan

/// The plan's `## Faults` section, heading included, as the gate reads it.
pub(super) fn faults_section(plan: &str) -> Option<String> {
    let (mut found, mut inside, mut fenced) = (String::new(), false, false);
    for line in plan.split_inclusive('\n') {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && let Some(heading) = line.strip_prefix("## ") {
            inside = heading.trim().eq_ignore_ascii_case("faults");
        }
        if inside {
            found.push_str(line);
        }
    }
    (!found.trim().is_empty()).then_some(found)
}

/// Whether the plan record is a revision: its first line after the header says so.
fn is_revised(body: &str) -> bool {
    body.lines().skip(1).find(|l| !l.trim().is_empty()).is_some_and(|l| l.trim() == REVISED)
}

/// The plan from its first `## ` heading on: a header line or the revised-faults line before it is not part of it.
fn bare(plan: &str) -> String {
    let mut lines = plan.split_inclusive('\n').skip_while(|l| !l.starts_with("## "));
    lines.by_ref().collect::<String>()
}

/// The plan's sections but the faults, for comparing a revision with what it replaces.
fn without_faults_text(plan: &str) -> Result<String, String> {
    let cut = plan_without_faults(&bare(plan))?;
    Ok(cut.lines().map(str::trim_end).collect::<Vec<_>>().join("\n").trim().to_string())
}

// -------------------------------------------------------------------------------------------------------- T2: the gate

/// Starts, finds or collects the tests gate with the plan's faults.
pub(super) fn run_gate(env: &ImplementEnv, cx: &Ctx, req: &GateReq) -> Result<GateState, End> {
    // The plan's record does not change by itself: trying again cannot help.
    let Some(faults) = faults_section(&cx.plan) else {
        return Err(code_flow::ends(env, cx.id, &env.cfg.needs_review_label, "The plan has no ## Faults section to run the tests gate with."));
    };
    let proved = proved_head(env, cx);
    Ok(env.gates.tests(&TestsReq { gate: req, faults: &faults, proved: proved.as_deref() }))
}

/// The gate passed and its full report cannot be read, so there is nothing to record: the gate runs again, once, as it does after
/// no verdict; then a person looks.
pub(super) fn no_full_report(env: &ImplementEnv, cx: &Ctx, why: &str) -> Result<Next, End> {
    env.gates.release(cx.id, cx.gate_name());
    let text = format!("The tests gate passed and its full report cannot be read: {why}");
    if bump(env, cx.id, super::NO_VERDICT)? > 1 {
        return handed(env, cx.id, &env.cfg.needs_review_label, None, &text);
    }
    failed(text)
}

/// Whether the (brief) report says a new test catches no fault.
fn catches_nothing(report: &str) -> bool {
    report.lines().any(|l| l.trim_start().starts_with("caught nothing:") || l.contains("catches none of"))
}

/// The tests gate failed. Every failure counts a green round and goes back to the test-writer with the brief report, but a
/// test that catches nothing climbs: the writer once, the planner once (`## Faults` replaced), then a person.
pub(super) fn gate_failed(env: &ImplementEnv, cx: &Ctx, req: &GateReq, out: &str) -> Result<Next, End> {
    let id = cx.id;
    let n = bump(env, id, GREEN)?;
    env.gates.release(id, "tests");
    let full = env.gates.full_report(req);
    if n > env.cfg.rounds_green {
        // For a person, who may read the faults: the brief report stands in when the full one cannot be read.
        let last = full.as_deref().unwrap_or(out);
        return handed(
            env,
            id,
            &env.cfg.needs_review_label,
            Some(n),
            &format!("The tests gate failed {n} times, which is past the {} rounds allowed. Its last report:\n{last}", env.cfg.rounds_green),
        );
    }
    // The faults to scrub from the brief report's problems are known only from the full report: without it nothing goes to the
    // test-writer (fail closed). This is an error of the pass, not a hand-back: the gate runs again next pass and every failure
    // counts a green round above, so a report that stays unreadable ends with the hand-back above.
    let full = full.map_err(|e| End::Failed(format!("the tests gate's full report cannot be read, so the test-writer was not asked: {e}")))?;
    if !catches_nothing(out) {
        return build_tests(env, cx, Back::Report(out, &full));
    }
    // Counted after the effect: a pass killed in between repeats the writer round, which only gives one more try.
    match round_of(env, id, NOCATCH)? {
        0 => again_then_count(env, id, build_tests(env, cx, Back::Report(out, &full))?),
        1 if !is_revised(&cx.plan) => again_then_count(env, id, replan(env, cx, &full)?),
        _ => handed(
            env,
            id,
            &env.cfg.needs_review_label,
            None,
            &format!(
                "The new tests still catch none of the plan's faults, after the test-writer and the planner each had a turn. The gate's full report:\n{full}"
            ),
        ),
    }
}

fn again_then_count(env: &ImplementEnv, id: &str, next: Next) -> Result<Next, End> {
    if matches!(next, Next::Again(_)) {
        bump(env, id, NOCATCH)?;
    }
    Ok(next)
}

// ------------------------------------------------------------------------------------------------- T1: the test-writer

/// T1: the test-writer, its bugs filed, its commits through the import checks.
pub(super) fn build_tests(env: &ImplementEnv, cx: &Ctx, back: Back) -> Result<Next, End> {
    interrupted(env)?;
    let id = cx.id;
    let label = &env.cfg.needs_review_label;
    // Fail closed once anything is out. What the sandbox the test-writer runs in clones, and what it can reach over the network,
    // is unverified live, so a round once the evidence is published or the PR is open is not known to be safe: a gate failure
    // or review findings after that point are a person's, not a round. Rounds before any publication are the flow's own.
    if !matches!(back, Back::Nothing) {
        let published = env.store.has_mark_with_prefix(id, "evidence-published:").map_err(|e| End::Failed(e.to_string()))?;
        if published || cx.facts.pr.is_some() {
            let why = if matches!(back, Back::Findings(_)) { "The review found problems" } else { "The tests gate failed" };
            return handed(
                env,
                id,
                label,
                None,
                &format!("{why} after the evidence was published or the PR opened, so the test-writer was not asked again; a person looks."),
            );
        }
    }
    // What the station sees: the plan from its first section on (no record header, no word of a revision) cut of its faults
    // (refused when it cannot be cut), and no record of the factory.
    let plan = plan_without_faults(&bare(&cx.plan)).map_err(End::Failed)?;
    let mut issue = cx.text.clone();
    issue.comments.retain(|c| !c.body.trim_start().starts_with(RECORD_START));
    let brief = Brief { issue: &issue, plan: &plan, flow: Flow::Tests, dir: &cx.ws.dir, head: &cx.head, port: cx.ws.port };
    // The review's findings and the brief report's problems can name a fault (the reviewer sees the full report, a problem
    // quotes the plan's identifiers), so both are scrubbed with everything known of the faults.
    let (report, findings) = match &back {
        Back::Nothing => (String::new(), String::new()),
        Back::Report(brief_report, full) => (scrub_problems(brief_report, &Known::of(&cx.plan, full)), String::new()),
        Back::Findings(text) => {
            // Without the gate's record the faults to scrub are not known: nothing goes to the test-writer (fail closed). The
            // pass ends in an error each time until a person looks, as the same findings come back on every pass.
            let record = gate_report(cx).ok_or_else(|| {
                End::Failed("the tests record at the head holds no report to scrub the review's findings from, so the test-writer was not asked".to_string())
            })?;
            (String::new(), scrub_faults(text, &Known::of(&cx.plan, &record)))
        }
    };
    let (report, findings) = (report.as_str(), findings.as_str());
    let written = ask(env, id, "test-writer", || env.stations.test_writer(&brief, report, findings))?;
    let done = match written.answer {
        TestWriterAnswer::Question(question) => return handed(env, id, label, None, &question),
        TestWriterAnswer::Done(done) => done,
    };
    let filed = file_bugs(env, cx, &done.bugs)?;
    if done.tests.is_empty() {
        let issues = if filed.is_empty() { "No bug was filed either.".to_string() } else { format!("Issues filed from its bugs: {}.", names(&filed)) };
        return handed(env, id, label, None, &format!("The test-writer wrote no tests, so nothing was imported. {issues} Its notes: {}", done.notes));
    }
    let Some(bundle) = written.bundle else {
        return handed(env, id, label, None, &format!("The test-writer made no commits. Its notes: {}", done.notes));
    };
    let imported = match env.git.import(&cx.ws.dir, Mode::Tests, &bundle, &cx.head, &ImportCtx { plan: &cx.plan, red_key: None }) {
        Ok(imported) => imported,
        Err(ImportRefusal(reasons)) => {
            return handed(env, id, label, None, &format!("The test-writer's commits were refused, so nothing was imported:\n- {}", reasons.join("\n- ")));
        }
    };
    if imported.commits.is_empty() {
        return handed(env, id, label, None, &format!("The test-writer's commits changed nothing. Its notes: {}", done.notes));
    }
    if done.head != imported.head {
        return handed(
            env,
            id,
            label,
            None,
            &format!("The test-writer reported the head {} but the worktree is at {}; nothing was gated or pushed.", done.head, imported.head),
        );
    }
    let mut meta = load_meta(env, id)?;
    meta.notes = redact(&done.notes, env.secrets);
    save_meta(env, id, &meta)?;
    Ok(Next::Again(format!("the test-writer's {} commit(s) imported, head {}; {} bug(s) filed", imported.commits.len(), imported.head, filed.len())))
}

fn names(filed: &[BugRef]) -> String {
    filed.iter().map(|b| format!("{} ({})", b.key, b.test)).collect::<Vec<_>>().join(", ")
}

/// Files each bug once: an issue of that title already related to this one is the bug's. The keys are kept for the record and
/// the PR as they are filed, so a pass killed after some of them finds the rest and the list.
fn file_bugs(env: &ImplementEnv, cx: &Ctx, bugs: &[crate::implement::answers::Bug]) -> Result<Vec<BugRef>, End> {
    let id = cx.id;
    let mut meta = load_meta(env, id)?;
    let mut filed = Vec::new();
    for bug in bugs {
        let title = redact(&format!("Bug found by the tests of {id}: {}", bug.test), env.secrets);
        let at = |e: crate::shared::source::SourceError| End::Failed(format!("{id}: the bug found by {} could not be filed: {e}", bug.test));
        let key = match env.creator.find_filed(id, &title).map_err(at)? {
            Some(key) => key,
            None => {
                interrupted(env)?;
                let description = redact(
                    &format!(
                        "Found by the tests flow of {id}, which writes tests of code that already works.\n\nTest: {}\nCode: {}\n\nFailure:\n{}\n",
                        bug.test, bug.code, bug.failure
                    ),
                    env.secrets,
                );
                let project = cx.raw.project_id.clone().unwrap_or_default();
                env.creator.create_in_triage(&env.cfg.linear_team, &project, &title, &description, id).map_err(at)?
            }
        };
        let found = BugRef { key, test: redact(&bug.test, env.secrets) };
        if !meta.bugs.iter().any(|b| b.key == found.key) {
            meta.bugs.push(found.clone());
            save_meta(env, id, &meta)?;
        }
        filed.push(found);
    }
    Ok(filed)
}

// ---------------------------------------------------------------------------------------------------------- the replan

/// The planner replaces `## Faults` once: its plan must pass the plan checks, differ from the old one in that section only
/// and pass `gate.py faults`; then it is posted as a new plan record. Anything else is a hand-back with the full report.
pub(super) fn replan(env: &ImplementEnv, cx: &Ctx, full: &str) -> Result<Next, End> {
    interrupted(env)?;
    let id = cx.id;
    let label = &env.cfg.needs_review_label;
    let mut issue = cx.text.clone();
    issue.comments.retain(|c| !c.body.trim_start().starts_with(RECORD_START));
    let brief = Brief { issue: &issue, plan: &cx.plan, flow: Flow::Tests, dir: &cx.ws.dir, head: &cx.head, port: cx.ws.port };
    let reply = match env.stations.replan(&brief, full) {
        Reply::Done(reply) => redact(&reply, env.secrets),
        Reply::Failed(why) => {
            // Over its token cap: a person has to raise it, and the next pass would ask again for ever.
            return match budget_hand_back(&why, "planner") {
                Some(text) => handed(env, id, label, None, &text),
                None => failed(why),
            };
        }
        Reply::Bad(why) | Reply::Wasted(why) => return failed(why),
        Reply::Stop(stop) => return Err(End::Stop(stop)),
    };
    let hand = |why: &str| handed(env, id, label, None, &format!("{why}\nThe tests gate's full report:\n{full}"));
    let plan = match parse_reply(&reply) {
        Err(why) => {
            return hand(&format!("The planner's reply to the request for new faults cannot be used: {why}."));
        }
        Ok(PlanReply::Question(question)) => {
            return hand(&format!("The planner asked instead of replacing the faults: {question}"));
        }
        Ok(PlanReply::Plan(plan)) => plan,
    };
    let problems = check_plan(crate::intake::triage::Flow::Tests, &plan);
    if !problems.is_empty() {
        return hand(&format!("The planner's revised plan fails its checks:\n- {}", problems.join("\n- ")));
    }
    let (old, new) = (without_faults_text(&cx.plan), without_faults_text(&plan));
    if old.is_err() || old != new {
        return hand("The planner's revised plan changes more than its ## Faults, which is all it may replace.");
    }
    match env.faults.check(&plan) {
        FaultsOutcome::Passed => {}
        FaultsOutcome::Failed(report) => {
            return hand(&format!("The planner's new faults fail the faults gate:\n{report}"));
        }
        FaultsOutcome::NeedsSetup(command) => {
            return handed(
                env,
                id,
                &env.cfg.needs_setup_label,
                None,
                &format!("The faults check needs cargo-mutants. Install it with: {command}\nThe tests gate's full report:\n{full}"),
            );
        }
        FaultsOutcome::Unavailable(why) => {
            return failed(format!("the faults gate for the revised plan: {why}"));
        }
    }
    interrupted(env)?;
    let body = implement_text::plan_revised(&bare(&plan));
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let newest = now
        .comments
        .iter()
        .filter_map(|c| parse_record(c).map(|r| (r, c)))
        .filter(|(r, _)| env.trust.counts(r) && matches!(r.kind, RecordKind::Plan))
        .max_by_key(|(r, _)| key(r));
    if !newest.is_some_and(|(_, c)| c.body.trim_end() == body.trim_end()) {
        env.writer.post_comment(id, &body).map_err(|e| End::Failed(format!("{id}: the revised plan could not be posted: {e}")))?;
    }
    Ok(Next::Again("the faults were revised; the tests gate runs again".to_string()))
}

// ------------------------------------------------------------------------------------------------------------ the PR

/// What the tests flow adds to the PR: the Proof table's rows, the faults nothing caught, the bugs filed.
pub(super) struct Extras {
    pub proof: Vec<ProofItem>,
    pub unknowns: Vec<String>,
}

/// What the reviewer could have named of the faults: descriptions of mutations (from the full report), matched as plain
/// substrings, and identifiers of the plan's `## Faults` (a function, a message id, a css rule, property or value), matched as
/// tokens so that `get` is not found inside "target".
pub(super) struct Known {
    words: Vec<String>,
    tokens: Vec<String>,
}

/// The lines `_Proof.lines()` of gate.py makes for a fault that gave no verdict (it was not run, or its run says nothing), and
/// how each names the fault. Such a fault is neither caught nor uncaught: the PR gives it under Unknowns, and like any other
/// fault the test-writer must not learn it.
const NO_VERDICT: [(&str, Named); 8] = [
    ("did not compile", Named::Fault),
    ("hung", Named::FaultOfTest),
    ("failed once and passed on a re-run", Named::FaultOfTest),
    ("crashed", Named::FaultOfTest),
    ("not run, the target was skipped", Named::Fault),
    ("not run, no test matched the selector", Named::TestUnderFault),
    ("not run, no new test is in the crate of", Named::Fault),
    ("not run, it is in a test file", Named::Fault),
];

/// How a line of `NO_VERDICT` names its fault.
#[derive(Clone, Copy)]
enum Named {
    /// `<fault>`
    Fault,
    /// `<fault> (<test>)`
    FaultOfTest,
    /// `<test> under <fault>`
    TestUnderFault,
}

/// The reason and the fault of a report line that says a fault gave no verdict.
fn no_verdict(line: &str) -> Option<(&'static str, &str)> {
    NO_VERDICT.iter().find_map(|(reason, named)| {
        let rest = line.strip_prefix(reason)?.strip_prefix(": ")?;
        let fault = match named {
            Named::Fault => rest,
            Named::FaultOfTest => rest.rsplit_once(" (").map_or(rest, |(fault, _)| fault),
            Named::TestUnderFault => rest.split_once(" under ").map_or(rest, |(_, fault)| fault),
        };
        Some((*reason, fault))
    })
}

/// The faults of a list `a; b; c`. A type has a `;` of its own (`replace f -> [u8; 4] with [0; 4]`), so only one outside every
/// bracket parts two faults.
fn listed(faults: &str) -> Vec<&str> {
    let (mut found, mut depth, mut from) = (Vec::new(), 0_i32, 0);
    for (at, c) in faults.char_indices() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth -= 1,
            ';' if depth <= 0 && faults[at..].starts_with("; ") => {
                found.push(&faults[from..at]);
                from = at + 2;
            }
            _ => {}
        }
    }
    found.push(&faults[from..]);
    found
}

/// The faults of the line `left out by the limit: <n> faults: a; b; c`.
fn left_out(line: &str) -> Option<Vec<&str>> {
    let rest = line.strip_prefix("left out by the limit: ")?;
    Some(listed(rest.split_once(": ").map_or(rest, |(_, list)| list)))
}

impl Known {
    /// From the plan's text and the full report's. The fields read are those `faults.py` has, `functions` (rust) and
    /// `messages` (ftl), and those of the kinds the plan check refuses today (markup's `functions`; css's `rule`, `property`
    /// and `to`). A `file` and an `nth` are not faults.
    pub(super) fn of(plan: &str, report: &str) -> Known {
        let mut words = Vec::new();
        for line in report.lines() {
            let line = line.trim();
            // Every line `_Proof.lines()` of gate.py makes that names a fault.
            if let Some((_, faults)) = line.split_once(", the first: ") {
                words.extend(listed(faults).into_iter().map(str::to_string));
            } else if let Some(faults) = left_out(line) {
                words.extend(faults.into_iter().map(str::to_string));
            } else if let Some(fault) = line.strip_prefix("not caught by any new test: ").or_else(|| no_verdict(line).map(|(_, fault)| fault)) {
                words.push(fault.to_string());
            }
        }
        fn strings(value: &serde_json::Value, found: &mut Vec<String>) {
            match value {
                serde_json::Value::String(text) => found.push(text.clone()),
                serde_json::Value::Array(items) => items.iter().for_each(|i| strings(i, found)),
                _ => {}
            }
        }
        let mut tokens = Vec::new();
        let block = faults_section(plan).unwrap_or_default();
        let json: String = block
            .lines()
            .skip_while(|l| !l.trim_start().starts_with("```json"))
            .skip(1)
            .take_while(|l| !l.trim_start().starts_with("```"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Ok(serde_json::Value::Object(kinds)) = serde_json::from_str::<serde_json::Value>(&json) {
            for entries in kinds.values().filter_map(|k| k.as_array()) {
                for entry in entries.iter().filter_map(|e| e.as_object()) {
                    for key in ["functions", "messages", "rule", "property", "to"] {
                        if let Some(v) = entry.get(key) {
                            strings(v, &mut tokens);
                        }
                    }
                }
            }
        }
        Known { words, tokens }
    }
}

fn identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// `text` with `token` replaced wherever it stands alone: not touching an identifier character on a side where it itself
/// starts or ends with one.
fn replace_token(text: &str, token: &str) -> String {
    let (first, last) = (token.chars().next(), token.chars().last());
    let (Some(first), Some(last)) = (first, last) else {
        return text.to_string();
    };
    let mut out = String::new();
    let mut rest = 0;
    for (at, _) in text.match_indices(token) {
        let before = text[..at].chars().next_back();
        let after = text[at + token.len()..].chars().next();
        let alone = !(identifier_char(first) && before.is_some_and(identifier_char)) && !(identifier_char(last) && after.is_some_and(identifier_char));
        if alone && at >= rest {
            out.push_str(&text[rest..at]);
            out.push_str("[a fault]");
            rest = at + token.len();
        }
    }
    out.push_str(&text[rest..]);
    out
}

/// The `problem:` lines of a brief report, scrubbed: a problem can name a fault (`` `name` yields no fault``, a css rule that
/// matches nothing), and the test-writer must not learn it from them.
pub(super) fn scrub_problems(report: &str, known: &Known) -> String {
    report.split_inclusive('\n').map(|line| if line.trim_start().starts_with("problem:") { scrub_faults(line, known) } else { line.to_string() }).collect()
}

/// The findings with every known fault replaced by `[a fault]`. A match cannot catch a paraphrase of a fault: the reviewer's
/// prompt, which tells it to name the test and the behaviour and never a fault, is the second layer.
pub(super) fn scrub_faults(findings: &str, known: &Known) -> String {
    // The longest first, so a fault that holds another is replaced whole.
    let mut words: Vec<&str> = known.words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()).collect();
    words.sort_by_key(|w| std::cmp::Reverse(w.len()));
    let mut tokens: Vec<&str> = known.tokens.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    tokens.sort_by_key(|t| std::cmp::Reverse(t.len()));
    let text = words.iter().fold(findings.to_string(), |text, word| text.replace(word, "[a fault]"));
    tokens.iter().fold(text, |text, token| replace_token(&text, token))
}

/// Reads the `tests` record's full report: `caught: <test>: <n> fault(s), the first: <a>; <b>` is a row of test -> fault,
/// `not caught by any new test: <fault>` an uncaught fault. A fault that was not run, or gave no verdict, is neither: each
/// reason is one line of the unknowns, with how many there are and the first (the record holds them all).
pub(super) fn pr_extras(env: &ImplementEnv, cx: &Ctx) -> Result<Extras, End> {
    const NOT_SHOWN: &str = "Not shown by the proof";
    let mut proof = Vec::new();
    let mut unproved: Vec<(&str, Vec<String>)> = Vec::new();
    let mut unknowns = Vec::new();
    for line in gate_report(cx).unwrap_or_default().lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("caught: ")
            && let Some((head, faults)) = rest.split_once(", the first: ")
            && let Some((test, _count)) = head.rsplit_once(": ")
        {
            let fault = listed(faults)[0];
            proof.push(ProofItem::TestFault { test: test.to_string(), fault: fault.to_string() });
        } else if let Some(fault) = line.strip_prefix("not caught by any new test: ") {
            proof.push(ProofItem::Uncaught { fault: fault.to_string() });
        } else if let Some((reason, fault)) = no_verdict(line) {
            match unproved.iter_mut().find(|(seen, _)| *seen == reason) {
                Some((_, faults)) => faults.push(fault.to_string()),
                None => unproved.push((reason, vec![fault.to_string()])),
            }
        } else if let Some(faults) = left_out(line) {
            unproved.push(("left out by the limit", faults.into_iter().map(str::to_string).collect()));
        } else if line.starts_with("not run, every new test had caught three: ") {
            unknowns.push(format!("{NOT_SHOWN}, {line}"));
        }
    }
    for (reason, faults) in &unproved {
        let count = if faults.len() == 1 { "1 fault".to_string() } else { format!("{} faults", faults.len()) };
        unknowns.push(format!("{NOT_SHOWN}, {reason}: {count}, the first: {}", faults[0]));
    }
    let meta = load_meta(env, cx.id)?;
    let bugs = meta.bugs.iter().map(|b| format!("Bug filed: {} ({})", b.key, b.test));
    unknowns.extend(bugs);
    Ok(Extras { proof, unknowns })
}
