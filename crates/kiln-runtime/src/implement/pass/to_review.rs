//! The move to review: a prepared PR (the merge station found it ready) is moved to `linear.states.review`, after the
//! recheck of what a rebase may have made stale (the gate's record and the evidence, both for the head the PR has now) and the
//! step-0 checks of `factory-accept` with fresh reads. Kiln never runs the product owner for these flows, and never
//! touches a `### Product owner` block: the PR is edited only through `Publisher::edit_pr`, which keeps it byte for byte.
//!
//! Only the state is written: no label and no comment. A kill after that write leaves an issue in review, which the next
//! pass does not list; a kill before it leaves one the next pass moves, once. An issue found in review by the fresh read is
//! left alone.
//!
//! Anything that does not hold leaves the issue where it is: a wait for what the next pass reads again (pending or unclean
//! checks, a head that moved, the evidence's link, a person's change request, a `deferred` record, a wait label), a hand-back
//! for what a person must look at (a PR that is closed or not the App's).

use crate::implement::rules::{green_at, walkthrough_at};
use kiln_core::approval::{Review, changes_requested};

use super::*;

/// One check of a PR's status rollup, as `gh pr view --json statusCheckRollup` gives it (a status context's `state` is its
/// `conclusion`, `COMPLETED` once it is not pending).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollupCheck {
    pub name: String,
    /// `COMPLETED` once the check has finished.
    pub status: String,
    /// `SUCCESS`, `SKIPPED`, `NEUTRAL`, `FAILURE`, ... (empty while the check runs).
    pub conclusion: String,
}

/// A PR as the step-0 checks of `factory-accept` read it, in one reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReading {
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: String,
    /// The REST author's `user.type` is `Bot`: the App.
    pub author_is_bot: bool,
    /// `headRefOid`.
    pub head: String,
    /// `mergeStateStatus`.
    pub merge_state: String,
    pub body: String,
    pub checks: Vec<RollupCheck>,
}

/// The reads the move to review is made from; each is a fresh read of GitHub.
pub trait ReviewReads {
    fn pr(&self, number: u64) -> Result<PrReading, String>;
    /// Every review of the PR, every page.
    fn reviews(&self, number: u64) -> Result<Vec<Review>, String>;
    /// The paths below `clm-<n>/<head>/` on the evidence branch, after a fetch of it, relative to that folder (`accept-1/x.png`
    /// for a file in a subfolder).
    fn evidence_files(&self, key: &str, head: &str) -> Result<Vec<String>, String>;
}

/// Whether `files` holds a file of the evidence itself (an `accept-<k>/` folder is not evidence).
pub(super) fn has_evidence(files: &[String]) -> bool {
    files.iter().any(|f| !is_accept_file(f))
}

fn is_accept_file(file: &str) -> bool {
    file.contains('/') && file.starts_with("accept-")
}

/// Whether the PR's body links an evidence file of the head.
fn links_evidence(env: &ImplementEnv, id: &str, head: &str, files: &[String], body: &str) -> bool {
    files.iter().filter(|f| !is_accept_file(f)).any(|f| body.contains(&evidence_url(&env.cfg.repo, &env.cfg.evidence_branch, id, head, f)))
}

fn read_failed(what: &str, e: String) -> End {
    End::Failed(format!("{what} could not be read, so nothing was moved: {e}"))
}

/// The PR is prepared and ready on `pr`: the recheck, then the move to review.
pub(super) fn ready(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<Next, End> {
    let id = cx.id;
    interrupted(env)?;
    let (facts, _) = read_facts(env, cx.raw).map_err(End::Failed)?;
    let head = facts.worktree.as_ref().map(|w| w.head.clone()).ok_or_else(|| End::Failed("the worktree has no head".to_string()))?;
    if head != cx.head {
        return Ok(Next::Again(format!("the worktree moved from {} to {head}; read again", cx.head)));
    }
    // A rebase made the record of the old head no proof of this one: the gate runs again (`--proved` for tests, as ever).
    if !green_at(&facts, env.trust, &head) || (cx.flow == Flow::Tests && tests_flow::stale(env, &facts)) {
        // The code flow's gate is the green gate, run again in the gate sandbox against the red commit the history has now.
        return if cx.flow == Flow::Code { code_flow::regate(env, cx) } else { gate(env, cx) };
    }
    // The same for the evidence: published for this head and linked from the body, else captured, checked, published and edited in.
    let files = env.accept.evidence_files(id, &head).map_err(|e| read_failed("the evidence branch", e))?;
    let body = env.accept.pr(pr.number).map_err(|e| read_failed(&format!("PR #{}", pr.number), e))?.body;
    let have = has_evidence(&files);
    if !(have && links_evidence(env, id, &head, &files, &body)) {
        return refresh_evidence(env, cx, pr, have);
    }
    match step_zero(env, cx, pr)? {
        Zero::Holds => {}
        Zero::Wait(why) => return Err(End::Waiting(why)),
        Zero::Hand(why) => return handed(env, id, &env.cfg.needs_review_label, None, &why),
        Zero::InReview => return Err(End::Skipped("the issue is in review already".to_string())),
    }
    // The code flow's product owner stands in for a person's look at the feature: it is asked after the checks above hold and
    // before the move, and what it finds (or a person's say) decides whether the issue moves at all.
    if cx.flow == Flow::Code
        && let Some(next) = accept::run(env, cx, pr)?
    {
        return Ok(next);
    }
    // The guided walkthrough of this head is on the PR before the person is asked to look at it.
    let (now, _) = read_facts(env, cx.raw).map_err(End::Failed)?;
    if !walkthrough_at(&now, env.trust, &head) {
        walkthrough(env, cx, pr)?;
    }
    interrupted(env)?;
    let review = &env.cfg.place.review;
    env.writer.set_state(id, review).map_err(|e| End::Failed(format!("{id} could not be moved to {review}: {e}")))?;
    env.notify.map_or(Ok(()), |n| crate::notify::on_wait(n, id, crate::notify::config::Gate::Pull)).map_err(End::Failed)?;
    Ok(Next::Moved(format!("moved to {review}; PR #{} waits for the merge loop", pr.number)))
}

/// The walkthrough station's answer for the head, posted as a comment on the PR, then the record that says it was. The comment's
/// first line is `walkthrough for <sha>`. A pass killed between the two posts the comment again next time: a known, bounded
/// duplicate (one more comment, which the line above lets a reader see), never a second record. A walkthrough the station cannot
/// give twice is a hand-back, as for any station.
fn walkthrough(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<(), End> {
    let id = cx.id;
    interrupted(env)?;
    let brief = cx.brief();
    let mut attempt = 0;
    let answer = ask(env, id, "walkthrough", || {
        attempt += 1;
        env.stations.walkthrough(&brief, attempt)
    })?;
    interrupted(env)?;
    env.pubr
        .post_pr_comment(pr.number, &implement_text::walkthrough_comment(&cx.head, &redact(&answer.walkthrough, env.secrets)))
        .map_err(|e| End::Failed(format!("the walkthrough could not be posted on PR #{}: {e}", pr.number)))?;
    // Not interrupted between the two posts: the record is what stops the next pass writing the comment again.
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    let recorded =
        now.comments.iter().filter_map(parse_record).any(|r| env.trust.counts(&r) && matches!(&r.kind, RecordKind::Walkthrough { sha } if *sha == cx.head));
    if !recorded {
        env.writer
            .post_comment(id, &implement_text::walkthrough_record(&cx.head))
            .map_err(|e| End::Failed(format!("{id}: the walkthrough record could not be posted: {e}")))?;
    }
    Ok(())
}

/// Capture, check, publish and edit the link in, for the head the PR has now. The body is edited once per head: a body that
/// still does not link the evidence after that, or whose evidence the branch still does not show, is a person's: the mark is
/// read whether or not files are seen, or a branch that never shows them would publish and edit again every pass.
fn refresh_evidence(env: &ImplementEnv, cx: &Ctx, pr: &PrRef, have_files: bool) -> Result<Next, End> {
    let id = cx.id;
    let edited = format!("body-edited:{}", cx.head);
    if env.store.mark(id, &edited).map_err(|e| End::Failed(e.to_string()))?.is_some() {
        return handed(
            env,
            id,
            &env.cfg.needs_review_label,
            None,
            &format!("PR #{} does not link the evidence of {} even after its body was edited.", pr.number, cx.head),
        );
    }
    let path = saved_path(env, id, &cx.head)?;
    let saved = match load_saved(&path)? {
        Some(saved) if saved.head == cx.head => saved,
        _ => match capture_and_check(env, cx, &path)? {
            Ok(saved) => saved,
            Err(next) => return Ok(next),
        },
    };
    publish_once(env, cx, &saved, !have_files)?;
    interrupted(env)?;
    env.pubr.edit_pr(pr.number, &pr_input(env, cx, &saved)?).map_err(|e| pr_end(&e))?;
    env.store.set_mark(id, &edited, (env.now)()).map_err(|e| End::Failed(e.to_string()))?;
    Ok(Next::Again(format!("the evidence of {} is published and linked from PR #{}", cx.head, pr.number)))
}

enum Zero {
    Holds,
    Wait(String),
    Hand(String),
    InReview,
}

/// The step-0 checks of `factory-accept`, each from a read made now.
fn step_zero(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<Zero, End> {
    let id = cx.id;
    let n = pr.number;
    let (working, review) = (&env.cfg.place.working, &env.cfg.place.review);
    let wait = |why: String| Ok(Zero::Wait(why));
    // The issue: in the working state, with no wait label.
    match fresh_state(env, cx)? {
        Some(state) if state == *review => return Ok(Zero::InReview),
        Some(state) if state == *working => {}
        Some(state) => return wait(format!("{id} is in {state}, not {working}")),
        None => return wait(format!("{id} is in neither {working} nor {review}")),
    }
    let (facts, text) = read_facts(env, cx.raw).map_err(End::Failed)?;
    if let Some(label) = text.labels.iter().find(|l| env.cfg.place.wait_labels.contains(l)) {
        return wait(format!("{id} carries the label {label}: a person's"));
    }
    // The PR: open, the App's, at the worktree's head, CLEAN with every check done well.
    let reading = env.accept.pr(n).map_err(|e| read_failed(&format!("PR #{n}"), e))?;
    if reading.state != "OPEN" {
        return Ok(Zero::Hand(format!("PR #{n} is {}, not open.", reading.state)));
    }
    if !reading.author_is_bot {
        return Ok(Zero::Hand(format!("PR #{n} was not opened by the App, so it is not moved to review.")));
    }
    let head = facts.worktree.as_ref().map(|w| w.head.as_str()).unwrap_or_default();
    if reading.head != head {
        return wait(format!("PR #{n} is at {} but the worktree is at {head}", reading.head));
    }
    if reading.merge_state != "CLEAN" {
        return wait(format!("PR #{n} reads {}, not CLEAN", reading.merge_state));
    }
    // An empty rollup is not a wait: a PR that changes only documentation requires no check (`ci::required_checks`), and the merge
    // station judged that with `judge_ci` before it said ready. "Every check is complete and green" holds vacuously, and
    // `CLEAN` above still has to hold. Waiting here would never end, since nothing counts these waits once the PR is ready.
    for check in &reading.checks {
        if !check.status.eq_ignore_ascii_case("COMPLETED") {
            return wait(format!("check {} is not complete", check.name));
        }
        if !["SUCCESS", "SKIPPED", "NEUTRAL"].iter().any(|ok| check.conclusion.eq_ignore_ascii_case(ok)) {
            return wait(format!("check {} ended in {}", check.name, check.conclusion));
        }
    }
    // The records: a green record for the head, no `deferred` one from anyone.
    if !green_at(&facts, env.trust, head) || (cx.flow == Flow::Tests && tests_flow::stale(env, &facts)) {
        return wait(format!("no green record names {head}"));
    }
    // The code flow's acceptance step is what a `deferred` record sends to review (a person's own or the step's), so it never waits here.
    if cx.flow != Flow::Code && facts.records.iter().any(|r| matches!(r.kind, RecordKind::Deferred { .. })) {
        return wait(format!("a deferred record is on {id}: the PR is a person's"));
    }
    // The evidence of the head, linked from the body; nobody has asked for changes.
    let files = env.accept.evidence_files(id, head).map_err(|e| read_failed("the evidence branch", e))?;
    if !(has_evidence(&files) && links_evidence(env, id, head, &files, &reading.body)) {
        return wait(format!("the evidence of {head} is not published and linked from PR #{n}"));
    }
    let reviews = env.accept.reviews(n).map_err(|e| read_failed(&format!("the reviews of PR #{n}"), e))?;
    let blocking = changes_requested(&reviews);
    if !blocking.is_empty() {
        return wait(format!("{} asked for changes on PR #{n}", blocking.join(", ")));
    }
    Ok(Zero::Holds)
}

/// The issue's state now, from the team's list; `None` when it is in neither state asked for.
pub(super) fn fresh_state(env: &ImplementEnv, cx: &Ctx) -> Result<Option<String>, End> {
    let routes = Projects::new(env.cfg);
    let project = routes.route(cx.raw.project_id.as_deref()).ok_or_else(|| End::Failed(format!("{} belongs to no configured project", cx.id)))?;
    let states = [env.cfg.place.working.clone(), env.cfg.place.review.clone()];
    let raws = env
        .issues
        .work_items_for_team(&project.team, &states, &env.cfg.done_state, (env.now)())
        .map_err(|e| read_failed(&format!("the state of {}", cx.id), e.to_string()))?;
    Ok(raws.into_iter().find(|r| r.key.identifier == cx.id).map(|r| r.state))
}
