//! The code flow's implement and green step (`factory-build` steps 3 and 4): the implementer fills in the red commit's stubs, the
//! green gate runs the whole suite against the red commit in the gate sandbox, and a pass is pushed and recorded.
//!
//! This is the first push of the branch: the red commit stays local until the head is green, so origin first sees the tests
//! failing and passing together, and a plain push as the App suffices. A pass writes two things in an order a kill cannot
//! repeat: the push (skipped when origin already has the head), then the `green` record (skipped when one names the head), each
//! preceded by a read of what it would write. The implementer's notes are kept (capped) under the scratch folder between the
//! actions, because the record is posted by a later one, and removed once it is.
//!
//! The red commit is found by its `Factory-Red:` trailer (`WorkGit::last_red_commit`), not by the red record's sha, so a branch
//! that was rebased still has one; it is in the branch's history by the way it is found. No such commit means the history lost it:
//! the issue is handed back, before the implementer or the gate runs.
//!
//! The host never runs the branch's code: the implementer and the gate both run in sandboxes, and the host only imports the
//! implementer's commits (`Mode::Green`, which refuses a new red trailer, a changed test and a changed dependency).

use crate::implement::code_answers::{Dispute, ImplementAnswer};
use crate::implement::import_check::Mode;
use crate::implement::text as implement_text;
use kiln_core::claude::{redact, redact_except};
use kiln_core::record::RecordKind;

use super::{Judged, capped, defused, judged, load_notes, notes_path, push, save_notes};
use crate::implement::import::{ImportCtx, ImportRefusal};
use crate::implement::pass::{
    Ctx, End, GREEN, GREEN_GUARDED, GateReq, GreenReq, ImplementEnv, NO_VERDICT, Next, RedCtx, ask, bump, handed, interrupted, reset, round_of,
};
use crate::shared::source::IssueText;

/// The step name of the green gate's lease.
const GATE: &str = "green";
/// The most characters of the reasons a dispute's commits could not be kept, so that the dispute after them is still shown.
const KEPT_REASONS: usize = 1000;

/// The file of the implementer's notes for the head it reported, under the issue's scratch folder: keyed by the head, so the notes
/// of an earlier round (a file a kill left behind) are never recorded for a later head.
fn notes_file(head: &str) -> String {
    format!("green-notes-{head}.txt")
}

/// The two problems `gate.py green` words for a test or a guarded file that changed after the red commit
/// (`Gate.green`: `<path>: changed since the red commit, and only the test-writer may change it` and
/// `<path>: a #[cfg(test)] block changed since the red commit`). The implementer is never to fix one by changing it back by hand,
/// so the first time it is sent back and the second time it is a person's.
const CHANGED_WORDINGS: [&str; 2] =
    ["changed since the red commit, and only the test-writer may change it", "a #[cfg(test)] block changed since the red commit"];

/// Whether the gate's output has a problem that says a test or a guarded file changed since the red commit: a line of the report's
/// own form, `  problem: <path>: <wording>` (the path has no space), so that text only influenced by the branch (a failing test's name,
/// a tool's error) cannot pass for it.
pub(in crate::implement::pass) fn changed_since_red(output: &str) -> bool {
    output.lines().filter_map(|line| line.trim_start().strip_prefix("problem: ")).any(|problem| {
        CHANGED_WORDINGS.iter().any(|wording| {
            problem.strip_suffix(wording).and_then(|path| path.strip_suffix(": ")).is_some_and(|path| !path.is_empty() && !path.contains(char::is_whitespace))
        })
    })
}

/// The newest counting red record's sha and the gate's report it holds (between its fences).
fn red_record(env: &ImplementEnv, cx: &Ctx) -> Option<(String, String)> {
    let record = cx
        .facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::Red { .. }))
        .max_by_key(|r| (r.created_at, r.comment_id.clone()))?;
    let RecordKind::Red { sha } = &record.kind else {
        return None;
    };
    let body = &cx.text.comments.iter().find(|c| c.id == record.comment_id)?.body;
    // A rejection round's record has its `For rejection:` line (`implement_text::red_record_for_rejection`) before the report.
    let mut lines = body.lines().skip(1).skip_while(|l| l.trim().is_empty() || l.trim_start().starts_with("For rejection: "));
    let fence = lines.next()?.trim().to_string();
    if !fence.starts_with("```") {
        return None;
    }
    let inner: Vec<&str> = lines.take_while(|l| l.trim() != fence).collect();
    Some((sha.clone(), inner.join("\n")))
}

/// The shas every counting red record names.
fn red_shas(env: &ImplementEnv, cx: &Ctx) -> Vec<String> {
    cx.facts
        .records
        .iter()
        .filter(|r| env.trust.counts(r))
        .filter_map(|r| if let RecordKind::Red { sha } = &r.kind { Some(sha.clone()) } else { None })
        .collect()
}

/// The note of a green record on the red commit when it is not the one the newest red record names: after a rebase (no red record
/// names it) it says the branch was rebased; a commit an older red record names (a rejection round's second red commit) is only named.
fn red_note(env: &ImplementEnv, cx: &Ctx, red: &str) -> Option<String> {
    let (newest, _) = red_record(env, cx)?;
    if newest == red {
        return None;
    }
    if red_shas(env, cx).iter().any(|sha| sha == red) {
        return Some(format!("The red commit is {}.", red.chars().take(12).collect::<String>()));
    }
    Some(format!("The red commit is now {red}; the red record names {newest} (the branch was rebased)."))
}

/// The red commit as the history has it now, or the hand-back that says there is none.
fn red_commit(env: &ImplementEnv, cx: &Ctx) -> Result<String, End> {
    env.git.last_red_commit(&cx.ws.dir, cx.id).ok_or_else(|| {
        let why = "Red commit not found: the branch's history has no commit with the `Factory-Red:` trailer of this issue, so the history was rewritten or lost it; nothing was built or gated.";
        crate::implement::pass::code_flow::ends(env, cx.id, &env.cfg.needs_review_label, why)
    })
}

/// The hand-back of a dispute. `kept` says what became of the commits; it comes before the dispute, whose length a hand-back may cut.
fn dispute_text(d: &Dispute, kept: &str) -> String {
    format!(
        "The implementer disputes a test and stopped; a person decides.\n{kept}\nTest: {}\nIt asserts: {}\nWhy it holds that wrong: {}\nWhat it should assert: {}",
        d.test, d.asserts, d.why, d.should
    )
}

/// Keeps the commits an implementer made before it disputed a test, and says where. They stay off the branch: the tests below them
/// are still wrong, and a branch past the red commit would go to the green gate. Commits that cannot be kept do not stop the hand-back.
fn keep_disputed(env: &ImplementEnv, cx: &Ctx, bundle: Option<&[u8]>) -> String {
    let Some(bundle) = bundle else { return "It made no commits.".to_string() };
    let name = format!("refs/kiln/disputed/{}", cx.id.to_lowercase());
    match env.git.keep_disputed(&cx.ws.dir, bundle, &cx.head, &ImportCtx { plan: &cx.plan, red_key: None }, &name) {
        Ok(commits) if commits.is_empty() => "Its commits changed nothing.".to_string(),
        Ok(commits) => format!(
            "Its {} commit(s) are kept off the branch, at `{name}`. Correct the test in the red commit itself, keeping its `Factory-Red:` line, then `git cherry-pick {}..{name}` in the issue's worktree brings them back for the green gate.",
            commits.len(),
            cx.head.chars().take(12).collect::<String>()
        ),
        Err(ImportRefusal(reasons)) => format!("Its commits could not be kept: {}", reasons.join("; ").chars().take(KEPT_REASONS).collect::<String>()),
    }
}

/// Step 3: the implementer, its commits through the import checks. `problems` is the green gate's report, or the round's findings
/// (the review's, the evidence's gaps or a rejection's); `None` on the first round.
pub(super) fn build(env: &ImplementEnv, cx: &Ctx, problems: Option<&str>) -> Result<Next, End> {
    build_round(env, cx, problems, None)
}

/// What a rejection round does when the implementer ends it with no new commit (the reply had no commits, or they changed nothing):
/// the round's own answer, given the words that say how. The ordinary build hands the issue back.
pub(super) type NoCommit<'a> = &'a dyn Fn(&str) -> Result<Next, End>;

/// `build`, and in a rejection round `no_commit` answers an implementer that made no new commit.
pub(super) fn build_round(env: &ImplementEnv, cx: &Ctx, problems: Option<&str>, no_commit: Option<NoCommit>) -> Result<Next, End> {
    let label = &env.cfg.needs_review_label;
    interrupted(env)?;
    let red = red_commit(env, cx)?;
    let Some((_, report)) = red_record(env, cx) else {
        return handed(env, cx.id, label, None, "The red record's gate report cannot be found, so the implementer was not given what the red gate saw.");
    };
    let brief = cx.brief();
    let given = RedCtx { sha: &red, report: &report };
    // The gate's output is bounded before it goes into the implementer's prompt.
    let problems = problems.map(capped);
    let written = ask(env, cx.id, "implementer", || env.stations.implement(&brief, &given, problems.as_deref()))?;
    let done = match written.answer {
        ImplementAnswer::Dispute(dispute) => {
            return handed(env, cx.id, label, None, &defused(&dispute_text(&dispute, &keep_disputed(env, cx, written.bundle.as_deref()))));
        }
        ImplementAnswer::Done(done) => done,
    };
    let Some(bundle) = written.bundle else {
        let text = defused(&format!("The implementer made no commits. Its notes: {}", done.notes));
        return match no_commit {
            Some(answer) => answer(&text),
            None => handed(env, cx.id, label, None, &text),
        };
    };
    // Kept before the import: a pass killed between the two asks the implementer again and keeps its newer notes.
    save_notes(env, cx.id, &notes_file(&done.head), &capped(&done.notes))?;
    let ctx = ImportCtx { plan: &cx.plan, red_key: None };
    let imported = match env.git.import(&cx.ws.dir, Mode::Green, &bundle, &cx.head, &ctx) {
        Ok(imported) => imported,
        Err(ImportRefusal(reasons)) => {
            return handed(
                env,
                cx.id,
                label,
                None,
                &defused(&format!("The implementer's commits were refused, so nothing was imported:\n- {}", reasons.join("\n- "))),
            );
        }
    };
    if imported.commits.is_empty() {
        let text = defused(&format!("The implementer's commits changed nothing. Its notes: {}", done.notes));
        return match no_commit {
            Some(answer) => answer(&text),
            None => handed(env, cx.id, label, None, &text),
        };
    }
    // The station's own word for where it stands must be where the host's worktree now is.
    if done.head != imported.head {
        return handed(
            env,
            cx.id,
            label,
            None,
            &format!("The implementer reported the head {} but the worktree is at {}; nothing was gated or pushed.", done.head, imported.head),
        );
    }
    Ok(Next::Again(format!("the implementer's {} commit(s) imported, head {}", imported.commits.len(), imported.head)))
}

/// Step 4: the green gate, in the gate sandbox. A pass is pushed and recorded; a failure goes back to the implementer within
/// `rounds.green`, with the gate's problems. `fixes` are the `Fixes rejection:` lines of the record: the rejections this round
/// answers and those the branch's earlier green records carried. `lead` is what a rejection round says before the gate's problems
/// when it sends the implementer back (its findings), so the implementer never sees the problems without them.
pub(super) fn gate(env: &ImplementEnv, cx: &Ctx, fixes: &[u32], lead: Option<&str>) -> Result<Next, End> {
    let id = cx.id;
    let red = red_commit(env, cx)?;
    let round = round_of(env, id, GREEN)? + 1;
    // The green gate runs in the gate sandbox, which makes its own database: none is asked of the host.
    let gate = GateReq { issue: id, dir: &cx.ws.dir, head: &cx.head, round, port: cx.ws.port, database_url: "", now: (env.now)(), base: None };
    match judged(env, id, GATE, env.gates.green(&GreenReq { gate: &gate, red_sha: &red }))? {
        Judged::Pass(report) => pass(env, cx, &report, &red, fixes),
        Judged::Fail(out) => {
            let n = bump(env, id, GREEN)?;
            env.gates.release(id, GATE);
            let label = &env.cfg.needs_review_label;
            if n > env.cfg.rounds_green {
                let limit = env.cfg.rounds_green;
                let why = format!("The green gate failed {n} times, which is past the {limit} rounds allowed. Its last report:\n{}", defused(&out));
                return handed(env, id, label, Some(n), &why);
            }
            // A test or a guarded file that changed is never put right by the implementer changing it back by hand: it goes back
            // once, and when the gate says it again a person decides.
            if changed_since_red(&out) && bump(env, id, GREEN_GUARDED)? > 1 {
                let why = format!(
                    "The green gate says again that a test or a guarded file changed since the red commit, which only the test-writer may change. Its last report:\n{}",
                    defused(&out)
                );
                return handed(env, id, label, Some(n), &why);
            }
            // Round n of the fix: the implementer gets the gate's problems.
            match lead {
                Some(lead) => build(env, cx, Some(&format!("{lead}\n\nThe green gate's report:\n{}", defused(&out)))),
                None => build(env, cx, Some(&out)),
            }
        }
    }
}

/// Whether the implementer's notes of the head are kept: it reported this head and its commits were imported, and no green record
/// has been posted for it yet (the record's own step removes the file).
pub(super) fn implemented(env: &ImplementEnv, cx: &Ctx) -> Result<bool, End> {
    Ok(notes_path(env, cx.id, &notes_file(&cx.head))?.is_file())
}

/// Whether a `green` record for the head is already posted.
fn recorded(env: &ImplementEnv, cx: &Ctx, now: &IssueText) -> bool {
    now.comments
        .iter()
        .filter_map(kiln_core::record::parse_record)
        .any(|r| env.trust.counts(&r) && matches!(&r.kind, RecordKind::Green { sha, .. } if *sha == cx.head))
}

/// The gate passed: push the branch (the first push) and post the `green` record, each once. `red` is the red commit as the history
/// has it; when it is not the commit the red record names (a rebase gave it a new sha) the record says so. `fixes` are the
/// rejections the round answered: one `Fixes rejection:` line each (Task 22 passes them: it knows the round).
pub(in crate::implement::pass) fn pass(env: &ImplementEnv, cx: &Ctx, report: &str, red: &str, fixes: &[u32]) -> Result<Next, End> {
    let id = cx.id;
    interrupted(env)?;
    // Read again: the record may be there (a pass killed after it), and then nothing is written; the push before it is skipped when
    // origin already has the head.
    let now = env.reader.work_item(id).map_err(|e| End::Failed(format!("{id} could not be read again: {e}")))?;
    if !recorded(env, cx, &now) {
        push(env, cx)?;
        interrupted(env)?;
        let note = red_note(env, cx, red);
        let named = red_record(env, cx).map(|(sha, _)| sha).unwrap_or_default();
        let commits = [cx.head.as_str(), red, named.as_str()];
        let notes = load_notes(env, id, &notes_file(&cx.head))?;
        let body =
            implement_text::green_record(&cx.head, fixes, &redact(report, env.secrets), &redact(&notes, env.secrets), note.as_deref()).map_err(End::Failed)?;
        env.writer
            .post_comment(id, &redact_except(&body, env.secrets, &commits))
            .map_err(|e| End::Failed(format!("{id}: the green record could not be posted: {e}")))?;
    }
    if let Ok(path) = notes_path(env, id, &notes_file(&cx.head)) {
        // A leftover file only holds notes the next record would overwrite.
        let _ = std::fs::remove_file(path);
    }
    reset(env, id, &[GREEN, GREEN_GUARDED, NO_VERDICT]);
    env.gates.release(id, GATE);
    Ok(Next::Again(format!("the green gate passed at {}; pushed and recorded", cx.head)))
}
