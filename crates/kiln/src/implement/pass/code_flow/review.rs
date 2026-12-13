//! The code flow's review (`factory-review`): the reviewer reads the diff, the plan and what the red and green gates said, never
//! what the test-writer or the implementer said of their work. A clean review is recorded once (the pass's own `review`, shared
//! with the other flows: its round counting, its kill-safe record and its `Changes stored data:` line are the same).
//!
//! The findings of a review go to the implementer, within `rounds.review`, with one exception: a finding whose defect begins
//! `Red commit ` is about what the test-writer's commit holds. No later commit mends it, and the implementer may not rewrite a
//! commit, so no implementer is ever dispatched for a record that holds one: the issue is handed back to a person, on the pass that
//! posts the record and on every later pass that meets it (a person who only removes the label brings the same hand-back again).

use kiln_core::implement::latest_review;
use kiln_core::record::{RecordKind, Verdict};

use super::{capped, defused, ends, green};
use crate::implement::pass::{Ctx, End, ImplementEnv, Next, findings_text};

/// Whether a character is dropped before the finding is compared: whitespace, control and format characters (zero-width, soft
/// hyphen, joiners, bidi marks, variation selectors, byte order mark) and combining marks.
fn invisible(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180e}'
            | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{300}'..='\u{36f}')
}

/// Whether a review record holds a finding that may be against a red commit. Deliberately a superset of `factory-review`'s rule
/// (a `defect` that begins `Red commit `): a reviewer's wording is not trusted, so each finding line (the defect, the why and the
/// fix) is reduced to its lowercase letters and digits, with invisible characters dropped, and refused when it holds `redcommit` or
/// `factoryred` (so `red-commit`, `Red  commit`, `red\u{200b}commit` and a dotted capital I all count). Over-refusing (`bored
/// commitment`) hands the issue to a person, which is safe; sending such a finding to the implementer, which may not change that
/// commit, is not. Not covered: homoglyphs (a Cyrillic letter in the phrase); the reviewer is an agent of ours, not an adversary.
pub(super) fn has_red_commit_finding(record: &str) -> bool {
    record.lines().filter(|l| l.starts_with("- `")).any(|line| {
        let squeezed: String = line
            .chars()
            .filter(|c| !invisible(*c))
            .flat_map(char::to_lowercase)
            .filter(|c| c.is_alphanumeric())
            .collect();
        squeezed.contains("redcommit") || squeezed.contains("factoryred")
    })
}

/// The fenced report of the newest counting record of a kind (between its fences), and nothing else of the record: what the
/// writer said of its work is not the reviewer's to read.
fn fenced(env: &ImplementEnv, cx: &Ctx, pick: impl Fn(&RecordKind) -> bool) -> Option<String> {
    let record = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && pick(&r.kind))
        .max_by_key(|r| (r.created_at, r.comment_id.clone()))?;
    let body = &cx
        .text
        .comments
        .iter()
        .find(|c| c.id == record.comment_id)?
        .body;
    let mut lines = body
        .lines()
        .skip(1)
        .skip_while(|l| !l.trim_start().starts_with("```"));
    let fence = lines.next()?.trim().to_string();
    let inner: Vec<&str> = lines.take_while(|l| l.trim() != fence).collect();
    Some(inner.join("\n"))
}

/// What both gates said: the red gate's report (the tests fail) and the green gate's at the head (they pass).
pub(in crate::implement::pass) fn gate_report(env: &ImplementEnv, cx: &Ctx) -> Option<String> {
    let red = fenced(env, cx, |k| matches!(k, RecordKind::Red { .. }))?;
    let green = fenced(
        env,
        cx,
        |k| matches!(k, RecordKind::Green { sha, .. } if *sha == cx.head),
    )?;
    Some(format!(
        "The red gate's report:\n{red}\n\nThe green gate's report at the head:\n{green}"
    ))
}

/// The findings of the latest review, at the head, to the implementer: unless one is against a red commit, which a person decides.
pub(super) fn findings_back(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let findings = findings_text(env, cx)?;
    if has_red_commit_finding(&findings) {
        let why = format!(
            "The review has a finding against the red commit, which the implementer may not change, so no implementer was dispatched. A person decides, and has three ways:\n1. Mend the red commit: in the issue's worktree rewrite the named commit so that the finding no longer holds, keeping its `Factory-Red:` line and rebasing the later commits onto it; push the branch with a lease on the old head; remove the label last. Run `gate.py resolved` and the red gate on the rewritten history before the push, with the arguments `factory-build` R4 (with the old and new heads) and R5 give. The next pass has the new head reviewed as a conflict resolution, the rewritten red commits included; the review rounds keep counting, and past `rounds.review` it is handed back as not converging. A new commit on top mends nothing.\n2. Take the PR over (the finding is wrong, or the commit is accepted as it is): approve the PR's head on GitHub, move the issue to the review state, remove the label last. If the merge loop sends it back to `linear.states.working`, this hand-back comes again.\n3. Drop it: close the PR, move the issue to Canceled, remove the label last (closing the PR alone is not enough).\nRemoving the label alone brings this hand-back again.\nThe review's findings:\n{}",
            capped(&defused(&findings))
        );
        return Err(ends(env, cx.id, &env.cfg.needs_review_label, &why));
    }
    green::build(env, cx, Some(&findings))
}

/// The review step: findings already made at this head go back (never to a reviewer again), otherwise the reviewer is asked.
pub(in crate::implement::pass) fn review(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    if let Some((_, Verdict::Findings, sha)) = latest_review(cx.facts, env.trust)
        && sha == cx.head
    {
        return findings_back(env, cx);
    }
    if gate_report(env, cx).is_none() {
        let why =
            "The red or green record has no gate report to show the reviewer, so it was not asked.";
        return Err(ends(env, cx.id, &env.cfg.needs_review_label, why));
    }
    crate::implement::pass::review(env, cx)
}
