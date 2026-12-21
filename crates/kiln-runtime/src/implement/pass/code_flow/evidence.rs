//! The code flow's evidence (`factory-evidence` steps 1 to 4 for a feature): the red and green gate reports first, then the running
//! app's screenshots (English and fr-CA), which the app sandbox took (`evidence_app`); the evidence check, the publication, the PR
//! as the App and its record are the pass's own (`evidence`), which is kill-safe: what was captured and checked is kept between
//! the passes, the evidence is published once per head, the PR is looked for before one is opened and its record is read before it
//! is posted.
//!
//! What this step adds is what no other flow has: the PR's `Release:` line is the plan's own level (a plan that names none, or
//! names `major`, is handed back before anything is captured: no level is guessed), the review's notes go under Unknowns, and a head
//! with no red or no green report is handed back, since the reports are the first evidence.

use kiln_core::implement_text::parse_changes_stored_data;
use kiln_core::pr_text::Release;
use kiln_core::record::RecordKind;

use super::ends;
use crate::implement::pass::{Ctx, End, ImplementEnv, Next, Shot, report_of, section};

/// The most of the review's notes the PR shows, in characters.
const NOTES_CAP: usize = 1000;

/// The level the plan asks for: the first word of its `## Release` section (a plan posted before that heading names it under
/// `## Version`), `patch` or `minor`. `None` for anything else, `major` and `none` included.
pub(in crate::implement::pass) fn release_of(plan: &str) -> Option<Release> {
    let lines = [section(plan, "Release"), section(plan, "Version")].into_iter().find(|s| !s.is_empty())?;
    let word: String = lines.first()?.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    match word.to_ascii_lowercase().as_str() {
        "patch" => Some(Release::Patch),
        "minor" => Some(Release::Minor),
        _ => None,
    }
}

/// What the PR's body takes from the code flow: the level, what the diff touches, and the review's words.
pub(in crate::implement::pass) struct Parts {
    pub release: Release,
    pub surface: &'static str,
    pub unknowns: Vec<String>,
}

/// What the PR says of its review.
#[derive(Default)]
struct ReviewWords {
    /// What follows the findings.
    notes: String,
    /// It says the change stores data.
    stores_data: bool,
    /// The commit it read, when that is not the head: the merge station moved the branch since.
    earlier: Option<String>,
}

/// Whether a review that counts names the head.
pub(in crate::implement::pass) fn head_reviewed(env: &ImplementEnv, cx: &Ctx) -> bool {
    cx.facts.records.iter().any(|r| env.trust.counts(r) && matches!(&r.kind, RecordKind::Review { sha, .. } if *sha == cx.head))
}

/// The newest counting review record of the head, or the newest of all when the head has none (a rebase or a fix of the merge station
/// moved it past the one that was reviewed).
fn review_words(env: &ImplementEnv, cx: &Ctx) -> ReviewWords {
    let newest = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r))
        .filter_map(|r| if let RecordKind::Review { sha, .. } = &r.kind { Some((*sha == cx.head, r.created_at, &r.comment_id, sha)) } else { None })
        .max();
    let Some((at_head, _, id, sha)) = newest else {
        return ReviewWords::default();
    };
    let Some(body) = cx.text.comments.iter().find(|c| c.id == *id).map(|c| c.body.as_str()) else {
        return ReviewWords::default();
    };
    let notes: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).skip(2).filter(|l| !l.starts_with("- `")).collect();
    let notes: String = notes.join(" ").chars().take(NOTES_CAP).collect();
    ReviewWords { notes, stores_data: parse_changes_stored_data(body) == Some(true), earlier: (!at_head).then(|| sha.clone()) }
}

pub(in crate::implement::pass) fn pr_parts(env: &ImplementEnv, cx: &Ctx, shots: &[Shot]) -> Result<Parts, End> {
    let release = release_of(&cx.plan).ok_or_else(|| End::Failed("the plan names no release level, so the PR's Release line is not known".to_string()))?;
    let ReviewWords { notes, stores_data, earlier } = review_words(env, cx);
    let mut unknowns = Vec::new();
    if shots.iter().any(|s| s.file.ends_with(".png")) {
        unknowns.push("The screenshots are the initial loads of the changed pages, not the feature exercised.".to_string());
    } else {
        unknowns.push("No screenshot: this change touches no page script or stylesheet of the app; it is evidenced by the red and green gate reports (a change to the Rust editor's drawing is seen only by its tests here).".to_string());
    }
    if !notes.is_empty() {
        unknowns.push(format!("The reviewer's notes: {notes}"));
    }
    if stores_data {
        unknowns.push("The review says the change alters stored data.".to_string());
    }
    if let Some(sha) = earlier {
        let sha: String = sha.chars().take(12).collect();
        unknowns.push(format!("The review read the commit {sha}; the branch was rebased or fixed since, and the head has no review of its own."));
    }
    Ok(Parts { release, surface: "Product code, its tests and its strings: the files the diff touches", unknowns })
}

/// The evidence step of the code flow.
pub(super) fn run(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    let label = &env.cfg.needs_review_label;
    if release_of(&cx.plan).is_none() {
        let why = "The plan has no `## Release` section that starts with `patch` or `minor` (`major` and no level are a person's call), so the PR's Release line is not known and nothing was captured.";
        return Err(ends(env, cx.id, label, why));
    }
    if report_of(env, cx).is_none() {
        let why = "The red or green record at the head holds no gate report to show, so the evidence was not captured.";
        return Err(ends(env, cx.id, label, why));
    }
    crate::implement::pass::evidence(env, cx)
}
