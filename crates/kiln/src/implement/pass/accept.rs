//! The acceptance step of the code flow (`factory-accept`, steps 1 to 9): the product owner, an agent, judges the feature by using
//! the running app, and what it finds takes the place of a person's look before the issue moves to review. It is the one step that
//! can send a change to deploy without a person, so it fails closed everywhere: a doubt is a hand-back or a deferral to a person,
//! never an acceptance. Nothing here approves the PR.
//!
//! `run` is asked by `to_review::ready` once the step-0 checks hold and before the state moves. It answers `Ok(None)` when the
//! issue is to move to review (accepted, deferred, or not for the product owner to judge), `Ok(Some(next))` when the action ends
//! another way (a rejection: the pass goes on in the same run, from the rejection round, as it does after any action) and an `End` when the issue stays (a wait, a hand-back, a failure).
//!
//! Order of the writes of an accepted run, each preceded by a fresh read that checks the head, the issue's state, any `deferred`
//! record and any person's review, and each posted once: the `judging` record (and its sight again, before the station is asked),
//! the screenshots, the `accepted` record, the PR's `### Product owner` block, then the state. A pass killed after the `judging`
//! record and before an outcome finds a judgment nobody resolved, which `eligibility` defers; a pass killed after the `accepted`
//! record finds it and only finishes the block and the move. The verdict file is the station's reply saved unedited; the host never
//! runs anything the station left (a folder of pictures and scripts, read by `gate.py verdict` as data).

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use kiln_core::accept::{
    AcceptFacts, Eligibility, Outcome, OwnerInputs, OwnerIssue, eligibility, outcome,
    product_owner_inputs,
};
use kiln_core::accept_record::{screenshots_in_record, verdict_in_record};
use kiln_core::accept_verdict::{OwnerKind, OwnerVerdict, parse_owner_verdict};
use kiln_core::approval::{Approval, Review, Wait, approval};
use kiln_core::implement_text::{
    accepted_record, deferred_record, judging_record, judging_void_record, rejected_record,
    verdict_for_record,
};
use kiln_core::pr_text::owner_block;

use super::code_flow::{capped, defused, ends, notes_path};
use super::to_review::fresh_state;
use super::*;
use crate::gates::cmd_accept::unreadable_json;

/// Why the step stops before an outcome.
enum Exit {
    /// A person has the say, or the product owner may not judge: nothing more is posted and the issue moves to review.
    Review,
    /// The head moved: the caller says what that means where it is.
    Moved(String),
    /// The action ends with another step's work (the review of the head): `ready` hands it on as the action's own end.
    Next(Next),
    End(End),
}

impl From<End> for Exit {
    fn from(end: End) -> Exit {
        Exit::End(end)
    }
}

/// Everything read afresh for one decision.
#[derive(Clone)]
struct Reads {
    facts: IssueFacts,
    text: IssueText,
    reviews: Vec<Review>,
    wt_head: String,
    pr_head: String,
}

pub(super) fn run(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<Option<Next>, End> {
    match judge(env, cx, pr) {
        Ok(next) => Ok(next),
        Err(Exit::Review) => {
            keep_block_only_if_accepted(env, cx, pr)?;
            Ok(None)
        }
        Err(Exit::Moved(why)) => Err(End::Waiting(why)),
        Err(Exit::Next(next)) => Ok(Some(next)),
        Err(Exit::End(end)) => Err(end),
    }
}

/// What was there when the judgment began (skill step 8): the `judging` records of the head (their comment ids), the `accepted` and
/// `rejected` ones, and how many of each this run has posted since.
struct Watch {
    judging: usize,
    accepted: usize,
    rejected: usize,
    ids: Vec<String>,
    own: std::cell::Cell<usize>,
    own_accepted: std::cell::Cell<usize>,
}

impl Watch {
    fn at_start(env: &ImplementEnv, cx: &Ctx, r: &Reads) -> Watch {
        let ids = r
            .facts
            .records
            .iter()
            .filter(|x| matches!(&x.kind, RecordKind::Judging { sha } if *sha == cx.head))
            .map(|x| x.comment_id.clone())
            .collect();
        Watch {
            judging: judging_at(env, &r.facts, &cx.head),
            accepted: at_head(env, &r.facts, &cx.head, |k| {
                matches!(k, RecordKind::Accepted { .. })
            }),
            rejected: at_head(env, &r.facts, &cx.head, |k| {
                matches!(k, RecordKind::Rejected { .. })
            }),
            ids,
            own: std::cell::Cell::new(0),
            own_accepted: std::cell::Cell::new(0),
        }
    }
}

fn at_head(
    env: &ImplementEnv,
    facts: &IssueFacts,
    head: &str,
    pick: impl Fn(&RecordKind) -> bool,
) -> usize {
    facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && pick(&r.kind))
        .filter(|r| matches!(&r.kind, RecordKind::Accepted { sha } | RecordKind::Rejected { sha, .. } if sha == head))
        .count()
}

/// The check before a write that depends on the judgment (skill step 8): the records of this head are the ones seen at the start and
/// this run's own, and the issue is still `Eligible` on fresh reads when this run's own `judging` records are not counted as unresolved.
/// A record nobody here wrote stops the step with a hand-back; anything but `Eligible` sends the issue to review.
fn strict(env: &ImplementEnv, cx: &Ctx, r: &Reads, w: &Watch) -> Result<(), Exit> {
    let (own, own_accepted) = (w.own.get(), w.own_accepted.get());
    if judging_at(env, &r.facts, &cx.head) != w.judging + own
        || at_head(env, &r.facts, &cx.head, |k| {
            matches!(k, RecordKind::Accepted { .. })
        }) != w.accepted + own_accepted
        || at_head(env, &r.facts, &cx.head, |k| {
            matches!(k, RecordKind::Rejected { .. })
        }) != w.rejected
    {
        return Err(hand(
            env,
            cx,
            "A judging, accepted or rejected record of this head appeared that this run did not write, so nothing more was recorded: a person looks.",
        ));
    }
    if r.text
        .labels
        .iter()
        .any(|l| env.cfg.place.wait_labels.contains(l))
    {
        return Err(Exit::Review);
    }
    let mut fresh = r.clone();
    let own_ids: Vec<String> = r
        .facts
        .records
        .iter()
        .filter(|x| {
            matches!(&x.kind, RecordKind::Judging { sha } if *sha == cx.head)
                && !w.ids.contains(&x.comment_id)
        })
        .map(|x| x.comment_id.clone())
        .collect();
    fresh
        .facts
        .records
        .retain(|x| !own_ids.contains(&x.comment_id));
    fresh.text.comments.retain(|c| !own_ids.contains(&c.id));
    match eligible(env, cx, &fresh) {
        Eligibility::Eligible => Ok(()),
        _ => Err(Exit::Review),
    }
}

fn reads(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<Reads, End> {
    let (facts, text) = read_facts(env, cx.raw).map_err(End::Failed)?;
    let wt_head = facts
        .worktree
        .as_ref()
        .map(|w| w.head.clone())
        .ok_or_else(|| End::Failed("the worktree has no head".to_string()))?;
    let reading = env.accept.pr(pr.number).map_err(|e| {
        End::Failed(format!(
            "PR #{} could not be read, so nothing was decided: {e}",
            pr.number
        ))
    })?;
    let reviews = env.accept.reviews(pr.number).map_err(|e| {
        End::Failed(format!(
            "the reviews of PR #{} could not be read, so nothing was decided: {e}",
            pr.number
        ))
    })?;
    Ok(Reads {
        facts,
        text,
        reviews,
        wt_head,
        pr_head: reading.head,
    })
}

/// Whether the world still lets the step go on: the head is the one judged, the issue is still in working, no `deferred` record, no
/// waiting label and no person's approval or request for changes has appeared.
fn guard(env: &ImplementEnv, cx: &Ctx, r: &Reads) -> Result<(), Exit> {
    if r.wt_head != cx.head || r.pr_head != cx.head {
        return Err(Exit::Moved(format!(
            "the head moved from {} (worktree {}, PR {}); read again",
            cx.head, r.wt_head, r.pr_head
        )));
    }
    let deferred = r
        .facts
        .records
        .iter()
        .any(|x| matches!(x.kind, RecordKind::Deferred { .. }))
        || r.text
            .comments
            .iter()
            .any(|c| c.body.trim_start().starts_with("**Factory \u{b7} deferred"));
    if deferred {
        return Err(Exit::Review);
    }
    if !matches!(
        approval(&r.reviews, &cx.head, ""),
        Approval::Waits(Wait::NoApprovalOfThisHead)
    ) {
        return Err(Exit::Review);
    }
    // A person's label (`S-blocked`, `S-needs-review`, ...) that appeared during the judgment is a person's say too.
    if r.text
        .labels
        .iter()
        .any(|l| env.cfg.place.wait_labels.contains(l))
    {
        return Err(Exit::Review);
    }
    match fresh_state(env, cx)? {
        Some(state) if state == env.cfg.place.working => Ok(()),
        _ => Err(Exit::End(End::Waiting(format!(
            "{} is no longer in {}",
            cx.id, env.cfg.place.working
        )))),
    }
}

fn count(env: &ImplementEnv, facts: &IssueFacts, pick: impl Fn(&RecordKind) -> bool) -> usize {
    facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && pick(&r.kind))
        .count()
}

fn judging_at(env: &ImplementEnv, facts: &IssueFacts, head: &str) -> usize {
    count(
        env,
        facts,
        |k| matches!(k, RecordKind::Judging { sha } if sha == head),
    )
}

/// The record a kind picks (the newest that counts) and the body of its comment.
fn newest_body<'a>(
    env: &ImplementEnv,
    r: &'a Reads,
    pick: impl Fn(&RecordKind) -> bool,
) -> Option<&'a str> {
    let rec = r
        .facts
        .records
        .iter()
        .filter(|x| env.trust.counts(x) && pick(&x.kind))
        .max_by_key(|x| (x.created_at, x.comment_id.clone()))?;
    r.text
        .comments
        .iter()
        .find(|c| c.id == rec.comment_id)
        .map(|c| c.body.as_str())
}

/// Posts one comment as the Kiln account, once: afresh read and guard, the write, and a read that sees it (`pick` names its
/// kind). A record that cannot be seen afterwards stops the step before anything depends on it.
fn post(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    body: &str,
    what: &str,
    w: Option<&Watch>,
    pick: &dyn Fn(&RecordKind) -> bool,
) -> Result<Reads, Exit> {
    interrupted(env)?;
    let before = reads(env, cx, pr)?;
    guard(env, cx, &before)?;
    if let Some(w) = w {
        strict(env, cx, &before, w)?;
    }
    let seen = count(env, &before.facts, pick);
    env.writer.post_comment(cx.id, body).map_err(|e| {
        End::Failed(format!(
            "{}: the {what} record could not be posted: {e}",
            cx.id
        ))
    })?;
    let after = reads(env, cx, pr)?;
    if count(env, &after.facts, pick) <= seen {
        return Err(End::Failed(format!(
            "{}: the {what} record cannot be seen after it was posted, so nothing more was done",
            cx.id
        ))
        .into());
    }
    Ok(after)
}

fn hand(env: &ImplementEnv, cx: &Ctx, text: &str) -> Exit {
    Exit::End(ends(env, cx.id, &env.cfg.needs_review_label, text))
}

fn failed(why: String) -> Exit {
    Exit::End(End::Failed(why))
}

/// A `deferred` record (with the screenshots and verdict of a verdict that passed the gate, when there is one), then the move.
fn defer(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    reason: &str,
    shots: &[(u32, String)],
    verdict: Option<&str>,
    w: Option<&Watch>,
) -> Exit {
    let reason = defused(&capped(reason));
    let body = match deferred_record(&cx.head, &reason, shots, verdict) {
        Ok(body) => body,
        Err(e) => {
            return failed(format!(
                "{}: the deferred record cannot be made: {e}",
                cx.id
            ));
        }
    };
    let head = cx.head.clone();
    match post(
        env,
        cx,
        pr,
        &body,
        "deferred",
        w,
        &|k| matches!(k, RecordKind::Deferred { sha } if *sha == head),
    ) {
        Ok(_) => Exit::Review,
        Err(exit) => exit,
    }
}

/// The deferral `factory-accept` step 0 makes when a rejection's build cannot go on (its **One case defers**): the findings cannot be
/// read, were not built, or the limit of `rounds.accept` is reached. It is the same `deferred` record, posted by the same guarded write
/// as any other deferral of the step. `Ok` means a `deferred` record of the head stands (posted now, or already there), after which the
/// issue is placed for review; a PR a person has the say on, or a head that moved, is a hand-back, never a loop.
pub(super) fn defer_rejection(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    reason: &str,
) -> Result<Next, End> {
    let label = &env.cfg.needs_review_label;
    match defer(env, cx, pr, reason, &[], None, None) {
        Exit::Review => {
            let (facts, _) = read_facts(env, cx.raw).map_err(End::Failed)?;
            if facts
                .records
                .iter()
                .any(|x| matches!(x.kind, RecordKind::Deferred { .. }))
            {
                return Ok(Next::Again(format!(
                    "{} is deferred to a person: {}",
                    cx.id,
                    defused(&capped(reason))
                )));
            }
            Err(ends(
                env,
                cx.id,
                label,
                &format!(
                    "The PR could not be deferred ({reason}): a person has the say on it, or it is no longer ready for the step."
                ),
            ))
        }
        Exit::Moved(why) => Err(ends(
            env,
            cx.id,
            label,
            &format!("The PR could not be deferred ({reason}), because the head moved: {why}"),
        )),
        Exit::Next(next) => Ok(next),
        Exit::End(end) => Err(end),
    }
}

fn void(env: &ImplementEnv, cx: &Ctx, pr: &PrRef, what: &str) -> Result<(), Exit> {
    let body = judging_void_record(&cx.head, what).map_err(|e| {
        failed(format!(
            "{}: the judging void record cannot be made: {e}",
            cx.id
        ))
    })?;
    let head = cx.head.clone();
    post(
        env,
        cx,
        pr,
        &body,
        "judging void",
        None,
        &|k| matches!(k, RecordKind::JudgingVoid { sha } if *sha == head),
    )
    .map(drop)
}

/// The block is taken out of the PR's body unless the head's own accepted record stands behind it.
fn keep_block_only_if_accepted(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<(), End> {
    interrupted(env)?;
    let (facts, _) = read_facts(env, cx.raw).map_err(End::Failed)?;
    if count(
        env,
        &facts,
        |k| matches!(k, RecordKind::Accepted { sha } if *sha == cx.head),
    ) > 0
    {
        return Ok(());
    }
    env.pubr
        .set_owner_block(pr.number, None)
        .map_err(|e| pr_end(&e))
}

/// The base of the accept-scope gate and whether it passed; a base that cannot be found is a gate that did not pass.
fn scope_ok(env: &ImplementEnv, cx: &Ctx) -> bool {
    env.git.merge_base(&cx.ws.dir).is_ok_and(|base| {
        env.accept_gates.accept_scope(cx.id, &cx.ws.dir, &base) == GateVerdict::Pass
    })
}

/// `AcceptFacts` from the fresh reads, and what `eligibility` says. The past-conflict check runs only when a review that counts
/// names the head (without one `eligibility` reaches `NeedsReview` first).
fn eligible(env: &ImplementEnv, cx: &Ctx, r: &Reads) -> Eligibility {
    let mut reviewed: Vec<String> = r
        .facts
        .records
        .iter()
        .filter(|x| env.trust.counts(x))
        .filter_map(|x| {
            if let RecordKind::Review { sha, .. } = &x.kind {
                Some(sha.clone())
            } else {
                None
            }
        })
        .collect();
    reviewed.sort();
    reviewed.dedup();
    let no_past_conflict = !reviewed.contains(&cx.head) || {
        let main = format!("origin/{}", env.cfg.github_base);
        env.accept_gates
            .no_past_conflict(&cx.ws.dir, &main, &cx.head, &reviewed)
    };
    let facts = AcceptFacts {
        issue: &r.facts,
        comments: &r.text.comments,
        trust: env.trust,
        reviews: &r.reviews,
        // The PR is the App's (step 0 holds it), which no review of a person is: nobody's approval is excluded by name.
        pr_author: "",
        head: &cx.head,
        scope_ok: scope_ok(env, cx),
        no_past_conflict,
        intake: &env.cfg.place.intake,
    };
    eligibility(&facts)
}

fn judge(env: &ImplementEnv, cx: &Ctx, pr: &PrRef) -> Result<Option<Next>, Exit> {
    interrupted(env)?;
    let r = reads(env, cx, pr)?;
    guard(env, cx, &r)?;
    match eligible(env, cx, &r) {
        Eligibility::Eligible => {}
        Eligibility::NotEligible(_) | Eligibility::PersonHasSay => return Err(Exit::Review),
        // No review that counts names the head (a rebase or a fix of the merge station moved it past the one that passed): the next
        // step is the review's, never a wait for ever, since nothing but the review makes one.
        Eligibility::NeedsReview => {
            return Err(match super::code_flow::review::review(env, cx) {
                Ok(next) => Exit::Next(next),
                Err(end) => Exit::End(end),
            });
        }
        Eligibility::Deferred(reason) => return Err(defer(env, cx, pr, &reason, &[], None, None)),
    }
    // Step 4: this head judged already.
    if let Some(body) = newest_body(
        env,
        &r,
        |k| matches!(k, RecordKind::Accepted { sha } if *sha == cx.head),
    ) {
        return finish_accepted(env, cx, pr, body).map(|()| None);
    }
    let latest_judgment = r
        .facts
        .records
        .iter()
        .filter(|x| {
            env.trust.counts(x)
                && matches!(
                    x.kind,
                    RecordKind::Accepted { .. } | RecordKind::Rejected { .. }
                )
        })
        .max_by_key(|x| (x.created_at, x.comment_id.clone()));
    if let Some(RecordKind::Rejected { k, sha }) = latest_judgment.map(|x| &x.kind) {
        let built =
            r.facts.records.iter().any(|x| env.trust.counts(x) && matches!(&x.kind, RecordKind::Green { fixes_rejection, .. } if fixes_rejection.contains(k)));
        if *sha == cx.head || !built {
            return Err(hand(
                env,
                cx,
                &format!(
                    "The product owner rejected this head ({sha}) as round {k} and the fixes are not built: a person decides."
                ),
            ));
        }
    }
    let rejections = match earlier_rejections(env, &r) {
        Ok(found) => found,
        Err(why) => return Err(defer(env, cx, pr, &why, &[], None, None)),
    };
    let inputs = match owner_inputs(env, cx, &r, &rejections) {
        Ok(inputs) => inputs,
        Err(why) => return Err(defer(env, cx, pr, &why, &[], None, None)),
    };
    let k = count(env, &r.facts, |kind| {
        matches!(kind, RecordKind::Rejected { .. })
    }) as u32
        + 1;
    let w = Watch::at_start(env, cx, &r);
    dispatch(env, cx, pr, &inputs, &w, k)
}

/// The block and the move of a head the product owner accepted already (a pass killed between the record and the edit).
fn finish_accepted(env: &ImplementEnv, cx: &Ctx, pr: &PrRef, body: &str) -> Result<(), Exit> {
    let Some(verdict) = verdict_in_record(body) else {
        return Err(hand(
            env,
            cx,
            "The accepted record of this head holds no verdict that can be read, so its block was not written: a person looks.",
        ));
    };
    let block = owner_block(&cx.head, &screenshots_in_record(body), &verdict).map_err(|e| {
        hand(
            env,
            cx,
            &format!("The accepted record's block cannot be made: {e}"),
        )
    })?;
    set_block(env, cx, pr, &block, None)
}

/// Writes the PR's block after a read that checks the world is as it was.
fn set_block(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    block: &str,
    w: Option<&Watch>,
) -> Result<(), Exit> {
    interrupted(env)?;
    let r = reads(env, cx, pr)?;
    guard(env, cx, &r)?;
    if let Some(w) = w {
        strict(env, cx, &r, w)?;
    }
    env.pubr
        .set_owner_block(pr.number, Some(block))
        .map_err(|e| Exit::End(pr_end(&e)))
}

/// The findings of each earlier rejection, read back from its record.
fn earlier_rejections(env: &ImplementEnv, r: &Reads) -> Result<Vec<(u32, OwnerVerdict)>, String> {
    let mut ks: Vec<u32> = r
        .facts
        .records
        .iter()
        .filter(|x| env.trust.counts(x))
        .filter_map(|x| {
            if let RecordKind::Rejected { k, .. } = x.kind {
                Some(k)
            } else {
                None
            }
        })
        .collect();
    ks.sort_unstable();
    ks.dedup();
    let mut found = Vec::new();
    for k in ks {
        let unreadable = || format!("the findings of rejection {k} cannot be read");
        let body = newest_body(
            env,
            r,
            |kind| matches!(kind, RecordKind::Rejected { k: n, .. } if *n == k),
        )
        .ok_or_else(unreadable)?;
        let verdict = verdict_in_record(body)
            .and_then(|text| parse_owner_verdict(&text).ok())
            .ok_or_else(unreadable)?;
        found.push((k, verdict));
    }
    Ok(found)
}

/// What the product owner is given: the issue, the comments of people (only of accounts that are trusted: a comment of any other
/// account is left out, even a person's), the change and the findings of each earlier rejection.
fn owner_inputs(
    env: &ImplementEnv,
    cx: &Ctx,
    r: &Reads,
    rejections: &[(u32, OwnerVerdict)],
) -> Result<OwnerInputs, String> {
    let mut machine: Vec<String> = r
        .text
        .comments
        .iter()
        .filter(|c| !env.trust.allows(&c.author))
        .map(|c| c.author.clone())
        .collect();
    machine.sort();
    machine.dedup();
    let issue = OwnerIssue {
        key: cx.id.to_string(),
        title: r.text.title.clone(),
        description: r.text.description.clone(),
    };
    let refs: Vec<(u32, &OwnerVerdict)> = rejections.iter().map(|(k, v)| (*k, v)).collect();
    product_owner_inputs(&issue, &r.text.comments, &machine, &cx.plan, &refs)
}

/// The sandbox's folder for dispatch `n`: new for every dispatch, below `/tmp`.
fn sandbox_folder(cx: &Ctx, n: usize) -> PathBuf {
    let number = crate::implement::workspace::issue_number(cx.id).unwrap_or(0);
    PathBuf::from(format!("/tmp/owner-{number}-{}-{n}", &cx.head[..8]))
}

/// The host's folder of dispatch `n`, new and private, with what the product owner left in it as plain files, and the file its reply
/// is saved to beside it (never in it).
fn save(
    env: &ImplementEnv,
    cx: &Ctx,
    n: usize,
    owner: &OwnerRun,
) -> Result<(PathBuf, PathBuf), End> {
    let name = format!("accept-{}-{n}", cx.head);
    let folder = notes_path(env, cx.id, &name)?;
    let file = notes_path(env, cx.id, &format!("{name}.verdict.json"))?;
    let fail = |what: &Path, e: &dyn std::fmt::Display| {
        End::Failed(format!("{} cannot be written: {e}", what.display()))
    };
    if let Some(parent) = folder.parent() {
        std::fs::create_dir_all(parent).map_err(|e| fail(parent, &e))?;
    }
    if folder.exists() {
        std::fs::remove_dir_all(&folder).map_err(|e| fail(&folder, &e))?;
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&folder)
        .map_err(|e| fail(&folder, &e))?;
    for (file_name, bytes) in &owner.files {
        if !crate::sandbox::runner_owner::plain_output(file_name) {
            return Err(End::Failed(format!(
                "the product owner left a file named {file_name:?}, which is not a plain name"
            )));
        }
        let path = folder.join(file_name);
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| fail(&path, &e))?;
        std::io::Write::write_all(&mut out, bytes).map_err(|e| fail(&path, &e))?;
    }
    crate::implement::real::write_private(&file, &owner.raw)
        .map_err(|e| End::Failed(format!("the verdict file cannot be written: {e}")))?;
    Ok((folder, file))
}

/// The pattern of a secret in the reply or in a file, if any (a name, never the value).
fn secret_in(env: &ImplementEnv, owner: &OwnerRun) -> Option<&'static str> {
    crate::implement::evidence::scan(owner.raw.as_bytes(), env.secrets).or_else(|| {
        owner
            .files
            .iter()
            .find_map(|(_, bytes)| crate::implement::evidence::scan(bytes, env.secrets))
    })
}

/// The dispatches: at most two judgings of a head, each with its own record and folder, and the verdict gate between the reply and
/// anything recorded.
fn dispatch(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    inputs: &OwnerInputs,
    w: &Watch,
    k: u32,
) -> Result<Option<Next>, Exit> {
    let mut n = w.judging;
    let (owner, folder) = loop {
        if n >= 2 {
            return Err(defer(
                env,
                cx,
                pr,
                "the product owner's verdict failed the proof gate twice, or two judgments of this head were started already",
                &[],
                None,
                Some(w),
            ));
        }
        let body = judging_record(&cx.head)
            .map_err(|e| failed(format!("{}: the judging record cannot be made: {e}", cx.id)))?;
        let head = cx.head.clone();
        post(
            env,
            cx,
            pr,
            &body,
            "judging",
            Some(w),
            &|kind| matches!(kind, RecordKind::Judging { sha } if *sha == head),
        )?;
        w.own.set(w.own.get() + 1);
        n += 1;
        interrupted(env)?;
        let scratch = sandbox_folder(cx, n);
        let owner = match env
            .stations
            .product_owner(inputs, &cx.head, cx.ws.port, &scratch, &cx.ws.dir)
        {
            Ran::Done(owner) => owner,
            // A reply the validator refused is no reply, and nothing of it was kept: it counts as a failing verdict.
            Ran::Bad(_) => continue,
            Ran::Failed(why) => {
                void(env, cx, pr, "the product owner gave no reply")?;
                return Err(hand(
                    env,
                    cx,
                    &format!(
                        "The product owner gave no reply, so nothing was judged and the judging is void: {}",
                        defused(&why)
                    ),
                ));
            }
            Ran::Stop(stop) => {
                void(
                    env,
                    cx,
                    pr,
                    "the pass stopped before the product owner replied",
                )?;
                return Err(Exit::End(End::Stop(stop)));
            }
        };
        let r = reads(env, cx, pr)?;
        match guard(env, cx, &r) {
            Err(Exit::Moved(why)) => {
                return Err(hand(
                    env,
                    cx,
                    &format!(
                        "The head moved while the product owner judged ({why}). Nothing was recorded and the judging is left unresolved."
                    ),
                ));
            }
            other => other?,
        }
        if let Some(pattern) = secret_in(env, &owner) {
            void(env, cx, pr, "the product owner's outputs were refused")?;
            return Err(hand(
                env,
                cx,
                &format!(
                    "The product owner's outputs hold {pattern}, so none of them was kept or judged; the judging is void."
                ),
            ));
        }
        let (folder, file) = save(env, cx, n, &owner)?;
        match env.accept_gates.verdict(&cx.ws.dir, &file, &folder) {
            GateVerdict::Pass => break (owner, folder),
            GateVerdict::Fail(_) => continue,
            GateVerdict::Refused(why) if unreadable_json(&why) => continue,
            GateVerdict::Refused(why) => {
                let text = format!(
                    "The verdict gate could not run, so the reply was not judged:\n{}\n\nThe reply:\n{}",
                    defused(&why),
                    defused(&capped(&owner.raw))
                );
                return Err(hand(env, cx, &text));
            }
            GateVerdict::NoVerdict => {
                let text = format!(
                    "The verdict gate gave no verdict, so the reply was not judged. The reply:\n{}",
                    defused(&capped(&owner.raw))
                );
                return Err(hand(env, cx, &text));
            }
        }
    };
    // A head that moved before the outcome is recorded is a hand-back, with the judging left unresolved.
    outcome_of(env, cx, pr, &owner, &folder, k, w).map_err(|exit| match exit {
        Exit::Moved(why) if w.own_accepted.get() > 0 => {
            hand(env, cx, &format!("The accepted record was posted for the old head; the head moved while the block was edited ({why}). A person decides."))
        }
        Exit::Moved(why) => {
            hand(env, cx, &format!("The head moved before the outcome was recorded ({why}). Nothing was recorded and the judging is left unresolved."))
        }
        other => other,
    })
}

/// What a verdict that passed the proof gate comes to. The gate says the proof is there, not that the feature is accepted.
fn outcome_of(
    env: &ImplementEnv,
    cx: &Ctx,
    pr: &PrRef,
    owner: &OwnerRun,
    folder: &Path,
    k: u32,
    w: &Watch,
) -> Result<Option<Next>, Exit> {
    let v = match parse_owner_verdict(&owner.raw) {
        Ok(v) => v,
        Err(e) => {
            return Err(defer(
                env,
                cx,
                pr,
                &format!("the verdict passed the proof gate but cannot be read: {e}"),
                &[],
                None,
                Some(w),
            ));
        }
    };
    if v.head != cx.head {
        return Err(defer(
            env,
            cx,
            pr,
            &format!("the verdict is about another head ({})", v.head),
            &[],
            None,
            Some(w),
        ));
    }
    let Ok(vjson) = verdict_for_record(&owner.raw) else {
        return Err(defer(
            env,
            cx,
            pr,
            "the verdict cannot be put in a record",
            &[],
            None,
            Some(w),
        ));
    };
    // The screenshots the verdict names, each a plain `.png` file of the folder: published under `accept-<k>/`.
    let mut names: Vec<String> = Vec::new();
    for (_, name) in &v.screenshots {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    let whole = || format!("The reply, whole:\n{}", defused(&capped(&owner.raw)));
    let present = accept_names(folder).map_err(|e| {
        hand(
            env,
            cx,
            &format!("The screenshots cannot be published: {e}\n\n{}", whole()),
        )
    })?;
    if let Some(missing) = names.iter().find(|n| !present.contains(n)) {
        return Err(hand(
            env,
            cx,
            &format!(
                "The verdict names the screenshot {missing:?}, which is not a plain .png file of its folder; nothing was published.\n\n{}",
                whole()
            ),
        ));
    }
    interrupted(env)?;
    let urls = if names.is_empty() {
        Vec::new()
    } else {
        env.pubr
            .publish_accept(cx.id, &cx.head, k, folder, &names)
            .map_err(|e| hand(env, cx, &format!("The screenshots could not be published, so no record was posted: {e}\n\n{}", whole())))?
    };
    if urls.len() != names.len() {
        return Err(hand(
            env,
            cx,
            &format!(
                "The screenshots were published with {} links for {} files; no record was posted.\n\n{}",
                urls.len(),
                names.len(),
                whole()
            ),
        ));
    }
    let link_of = |name: &str| {
        names
            .iter()
            .position(|n| n == name)
            .map(|at| urls[at].clone())
            .unwrap_or_default()
    };
    let shots: Vec<(u32, String)> = v
        .screenshots
        .iter()
        .map(|(id, name)| (*id, link_of(name)))
        .collect();
    let head = cx.head.clone();
    match outcome(&v, k, env.cfg.rounds_accept) {
        Outcome::Accepted if v.verdict == OwnerKind::Accept => {
            let body = accepted_record(&cx.head, &shots, &vjson).map_err(|e| {
                failed(format!(
                    "{}: the accepted record cannot be made: {e}",
                    cx.id
                ))
            })?;
            post(
                env,
                cx,
                pr,
                &body,
                "accepted",
                Some(w),
                &|kind| matches!(kind, RecordKind::Accepted { sha } if *sha == head),
            )?;
            w.own_accepted.set(1);
            let block = owner_block(&cx.head, &urls, &vjson)
                .map_err(|e| failed(format!("{}: the PR's block cannot be made: {e}", cx.id)))?;
            set_block(env, cx, pr, &block, Some(w))?;
            Ok(None)
        }
        Outcome::Accepted => Err(defer(
            env,
            cx,
            pr,
            "the verdict was read as accepted but is not an accept",
            &shots,
            Some(&vjson),
            Some(w),
        )),
        Outcome::Rejected(round) => {
            let body = rejected_record(round, &cx.head, &shots, &vjson).map_err(|e| {
                failed(format!(
                    "{}: the rejected record cannot be made: {e}",
                    cx.id
                ))
            })?;
            post(
                env,
                cx,
                pr,
                &body,
                "rejected",
                Some(w),
                &|kind| matches!(kind, RecordKind::Rejected { k: n, sha } if *n == round && *sha == head),
            )?;
            env.pubr
                .set_owner_block(pr.number, None)
                .map_err(|e| Exit::End(pr_end(&e)))?;
            Ok(Some(Next::Again(format!(
                "the product owner rejected {} (round {round}); the rejection round builds the fixes",
                cx.head
            ))))
        }
        Outcome::Deferred(reason) => {
            Err(defer(env, cx, pr, &reason, &shots, Some(&vjson), Some(w)))
        }
    }
}
