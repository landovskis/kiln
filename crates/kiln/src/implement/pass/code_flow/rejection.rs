//! The code flow's rejection round (`factory-build` **A rejection round**): the product owner rejected the feature and the PR is
//! open. The round's input is the findings of the newest `rejected <k>` record that counts (criterion, what was observed, the
//! steps, nothing else of that verdict). A finding that needs a new test goes to the red test-writer first (red import, the red gate
//! with `--base` the last head the gates passed, a `red` record that says it is for rejection `<k>`), then the implementer is given
//! the findings, the green gate runs, and the `green` record names the rejection with a `Fixes rejection: <k>` line.
//!
//! Where the round stands is read, not remembered, so a kill at any point finds the next action: the findings, the `red` record for
//! `<k>`, the worktree's head and the implementer's notes (kept for the head it reported until its green record is posted) say
//! whether the tests are still to be written, the red gate to run, the implementer to ask or the green gate to run.
//!
//! What cannot go on is deferred to a person, through the acceptance step's own `deferred` record (`accept::defer_rejection`): the
//! findings cannot be read, the implementer ended the round with no new commit, or `rounds.accept` is reached. `factory-accept`
//! step 0 describes the first two as its own case ("One case defers"); Kiln's accept step is reached only from the move to review,
//! so the build makes the deferral itself, once, and the next pass is placed for review (a `deferred` record ends the rejection's
//! claim on the build). The `accept` counter counts the rounds; a person's "continue" resets it.
//!
//! Which findings need a new test is not the host's to judge from the product owner's words alone, so it fails toward tests first:
//! a round skips the test-writer only when every finding is about how the app looks (`PRESENTATION`), never otherwise.

use kiln_core::accept_record::verdict_in_record;
use kiln_core::accept_verdict::{OwnerFinding, OwnerKind, parse_owner_verdict};
use kiln_core::record::RecordKind;

use super::{capped, defused, ends, green, red};
use crate::implement::pass::{
    ACCEPT, Ctx, End, ImplementEnv, Next, accept, bump, interrupted, pr_end,
};

/// What a round says to the stations: its number, the head the gates last passed (the red gate's base) and the findings, worded for
/// the test-writer and for the implementer. The findings are model text: defused and capped.
pub(super) struct Round {
    pub(super) k: u32,
    pub(super) base: String,
    pub(super) for_tests: String,
    pub(super) for_build: String,
}

/// Words that put a finding about how the app looks, which no test of the repository is likely to check.
const PRESENTATION: [&str; 14] = [
    "colour",
    "color",
    "contrast",
    "spacing",
    "padding",
    "margin",
    "alignment",
    "font",
    "typo",
    "spelling",
    "wording",
    "shadow",
    "border",
    "pixel",
];

/// Whether a finding is about how the app looks only (its `observed` text; a finding with none of these words needs a test).
fn looks_only(finding: &OwnerFinding) -> bool {
    // Whole words, a plural too: `margin` is not `marginal`, nor `pixel` `pixelated`.
    let observed = finding.observed.to_lowercase();
    observed.split(|c: char| !c.is_alphanumeric()).any(|w| {
        PRESENTATION.iter().any(|kw| {
            w == *kw || w.strip_suffix('s') == Some(kw) || w.strip_suffix("es") == Some(kw)
        })
    })
}

/// Whether the round needs tests written: unless every finding is about how the app looks, it does.
fn needs_test(findings: &[OwnerFinding]) -> bool {
    !findings.iter().all(looks_only)
}

/// The findings of rejection `k`, from the newest record of it that counts: none when the record's verdict cannot be read whole, is
/// not a reject, is of another head than the record's, or holds no finding.
fn findings_of(env: &ImplementEnv, cx: &Ctx, k: u32) -> Option<Vec<OwnerFinding>> {
    let record = cx
        .facts
        .records
        .iter()
        .filter(|r| {
            env.trust.counts(r) && matches!(&r.kind, RecordKind::Rejected { k: n, .. } if *n == k)
        })
        .max_by_key(|r| (r.created_at, r.comment_id.clone()))?;
    let RecordKind::Rejected { sha, .. } = &record.kind else {
        return None;
    };
    let body = &cx
        .text
        .comments
        .iter()
        .find(|c| c.id == record.comment_id)?
        .body;
    let verdict = parse_owner_verdict(&verdict_in_record(body)?).ok()?;
    (verdict.verdict == OwnerKind::Reject && verdict.head == *sha && !verdict.findings.is_empty())
        .then_some(verdict.findings)
}

fn findings_text(k: u32, findings: &[OwnerFinding]) -> String {
    let mut text =
        format!("Rejection {k}'s findings (the product owner's, from using the running app):\n");
    for f in findings {
        text.push_str(&format!(
            "- Criterion {}:\n  Observed: {}\n  Steps: {}\n",
            f.criterion,
            defused(&f.observed),
            defused(&f.steps)
        ));
    }
    capped(&text)
}

impl Round {
    fn new(k: u32, base: &str, findings: &[OwnerFinding]) -> Round {
        let text = findings_text(k, findings);
        Round {
            k,
            base: base.to_string(),
            for_tests: format!(
                "This is a rejection round (rejection {k}): the branch already holds the change. Add failing tests for these findings alone, as a new commit with the `Factory-Red` trailer, and change no existing test.\n{text}"
            ),
            for_build: format!(
                "This is a rejection round (rejection {k}): the product owner rejected the feature. Fix exactly these findings; the tests written for them, if any, are in the branch.\n{text}"
            ),
        }
    }
}

/// The sha of the newest green record that counts: the last head the gates passed.
fn last_green(env: &ImplementEnv, cx: &Ctx) -> Option<String> {
    let record = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::Green { .. }))
        .max_by_key(|r| (r.created_at, r.comment_id.clone()))?;
    if let RecordKind::Green { sha, .. } = &record.kind {
        Some(sha.clone())
    } else {
        None
    }
}

/// The rejections the newest green record that counts carries: its `Fixes rejection:` lines, which every later green record of the
/// branch carries on (`factory-build`, **The `Fixes rejection:` lines**, "Carried"), but only "as long as the branch keeps the fix
/// commits": when that green record's head is neither the worktree's head nor in its history (a rebase rewrote it, or the history
/// dropped a commit) or git cannot say, "a history that dropped one, or one where you cannot tell, gets none".
pub(super) fn carried(env: &ImplementEnv, cx: &Ctx) -> Vec<u32> {
    let newest = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::Green { .. }))
        .max_by_key(|r| (r.created_at, r.comment_id.clone()));
    match newest.map(|r| &r.kind) {
        // No line to carry needs no question of git.
        Some(RecordKind::Green {
            sha,
            fixes_rejection,
        }) if !fixes_rejection.is_empty() && env.git.is_ancestor(&cx.ws.dir, sha, &cx.head) => {
            fixes_rejection.clone()
        }
        _ => Vec::new(),
    }
}

/// The lines of a green record of a rejection round: the carried ones and the round's own, each once, in order.
fn lines_for(env: &ImplementEnv, cx: &Ctx, k: u32) -> Vec<u32> {
    let mut lines = carried(env, cx);
    lines.push(k);
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// Whether a counting red record says its tests are for rejection `k`.
fn red_for(env: &ImplementEnv, cx: &Ctx, k: u32) -> bool {
    cx.facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::Red { .. }))
        .any(|r| {
            cx.text
                .comments
                .iter()
                .find(|c| c.id == r.comment_id)
                .and_then(|c| kiln_core::implement_text::red_for_rejection(&c.body))
                == Some(k)
        })
}

/// Counts the round once: the counter is raised the first time the round is met (a kill between the two writes counts it again,
/// which only brings the limit nearer). Past `rounds.accept` the round is not built.
fn count_round(env: &ImplementEnv, cx: &Ctx, k: u32) -> Result<Option<u32>, End> {
    let mark = format!("rejection-round-{k}");
    let marked = env
        .store
        .mark(cx.id, &mark)
        .map_err(|e| End::Failed(e.to_string()))?;
    if marked.is_some() {
        return Ok(None);
    }
    let n = bump(env, cx.id, ACCEPT)?;
    env.store
        .set_mark(cx.id, &mark, (env.now)())
        .map_err(|e| End::Failed(e.to_string()))?;
    Ok((n > env.cfg.rounds_accept).then_some(n))
}

/// Defers the PR to a person with `reason`, through the acceptance step's own deferral. The worktree must be the PR's head: a branch
/// that holds commits the PR does not (a red commit, or what a stopped run left) is a person's to look at, never deferred over.
fn defer(env: &ImplementEnv, cx: &Ctx, reason: &str) -> Result<Next, End> {
    let label = &env.cfg.needs_review_label;
    let found = env.pubr.find_pr(&cx.raw.branch).map_err(|e| pr_end(&e))?;
    let Some(pr) = found.pr.filter(|p| p.author_is_bot) else {
        return Err(ends(
            env,
            cx.id,
            label,
            &format!(
                "The rejection could not be deferred ({reason}): no open PR of the App holds the branch."
            ),
        ));
    };
    if pr.head != cx.head {
        let why = format!(
            "The rejection could not be deferred ({reason}): the worktree is at {} but PR #{} is at {}. The branch holds commits the PR does not (a red commit, or what a stopped run left): a person decides what becomes of them, or takes the PR over with a comment that begins `**Factory \u{b7} deferred**`.",
            cx.head, pr.number, pr.head
        );
        return Err(ends(env, cx.id, label, &why));
    }
    accept::defer_rejection(env, cx, &pr, reason)
}

/// The implementer ended the round with no new commit: nothing is posted but the deferral.
fn not_built(env: &ImplementEnv, cx: &Ctx, k: u32) -> Result<Next, End> {
    defer(env, cx, &format!("rejection {k}'s findings were not built"))
}

/// One action of rejection `k`'s round.
pub(super) fn run(env: &ImplementEnv, cx: &Ctx, k: u32) -> Result<Next, End> {
    interrupted(env)?;
    let label = &env.cfg.needs_review_label;
    // The product owner rejects only below `rounds.accept`: a record of the limit's round is not honoured.
    if k >= env.cfg.rounds_accept {
        return defer(
            env,
            cx,
            &format!("rejected {k} times, the limit (rounds.accept)"),
        );
    }
    let Some(findings) = findings_of(env, cx, k) else {
        return defer(env, cx, &format!("rejection {k}'s findings cannot be read"));
    };
    if let Some(n) = count_round(env, cx, k)? {
        return defer(
            env,
            cx,
            &format!("rejected {n} times, the limit (rounds.accept)"),
        );
    }
    let Some(start) = last_green(env, cx) else {
        return Err(ends(
            env,
            cx.id,
            label,
            &format!(
                "Rejection {k} is to be built, but no green record that counts names the head the gates last passed."
            ),
        ));
    };
    // `START` is the worktree's HEAD or in its history: else the new tests cannot be told from the old, and a person looks.
    if start != cx.head && !env.git.is_ancestor(&cx.ws.dir, &start, &cx.head) {
        let why = format!(
            "Rejection {k} is to be built, but {start}, the head the gates last passed, is neither the worktree's head nor in its history ({}): the history was rewritten or dropped it, so nothing was built.",
            cx.head
        );
        return Err(ends(env, cx.id, label, &why));
    }
    let round = Round::new(k, &start, &findings);
    let tests_written = red_for(env, cx, k);
    if needs_test(&findings) && !tests_written {
        // The tests are still to be written (the head is where the gates last passed) or their commit is to be gated.
        return if cx.head == start {
            red::build(env, cx, Some(&round.for_tests))
        } else {
            red::gate_for(env, cx, &round)
        };
    }
    // Where the implementer starts from: the round's red commit (as the history has it now), or the last green head.
    let base = if tests_written {
        env.git.last_red_commit(&cx.ws.dir, cx.id).ok_or_else(|| {
            ends(
                env,
                cx.id,
                label,
                "Red commit not found: the branch's history has no commit with the `Factory-Red:` trailer of this issue; nothing was built.",
            )
        })?
    } else {
        start
    };
    if cx.head == base {
        let nothing = |_: &str| not_built(env, cx, k);
        return green::build_round(env, cx, Some(&round.for_build), Some(&nothing));
    }
    if green::implemented(env, cx)? {
        return green::gate(env, cx, &lines_for(env, cx, k), Some(&round.for_build));
    }
    let why = format!(
        "Rejection {k}'s round found the worktree at {}, which is neither where the gates last passed nor where the round's tests were committed ({base}), and the implementer reported no commit for it. A person looks at the commits the worktree holds.",
        cx.head
    );
    Err(ends(env, cx.id, label, &why))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(observed: &str) -> OwnerFinding {
        OwnerFinding {
            criterion: 1,
            observed: observed.into(),
            steps: "open the page".into(),
        }
    }

    #[test]
    fn a_presentation_word_is_matched_whole() {
        assert!(looks_only(&finding(
            "The Typo in the heading, and the colour is off."
        )));
        assert!(looks_only(&finding("the borders and the fonts differ")));
        assert!(
            !looks_only(&finding("the prototype page is missing")),
            "'typo' is not in 'prototype'"
        );
        assert!(
            !looks_only(&finding("a marginal gain is shown as a loss")),
            "'margin' is not in 'marginal'"
        );
        assert!(
            !looks_only(&finding("the pixelated map never loads")),
            "'pixel' is not in 'pixelated'"
        );
    }

    #[test]
    fn a_mixed_set_of_findings_still_needs_a_test() {
        assert!(!needs_test(&[
            finding("the colour is wrong"),
            finding("wrong spelling")
        ]));
        assert!(needs_test(&[
            finding("the colour is wrong"),
            finding("the street cannot be deleted")
        ]));
    }
}
