//! The code flow's steps in the implement pass.
//!
//! Every step of the flow is built, and the pass never skips a code step silently, nor ends an action as if the issue had moved
//! when nothing was done.
//!
//! The steps: the red step (`red`: the red test-writer and the red gate), the implement and green step (`green`: the implementer
//! and the green gate), a rejection's round (`rejection`), the review (`review`), the evidence of the running app (`evidence`) and
//! the preparation (the pass's own, with the green gate again on a head the merge station moved). What the steps share is here: how a gate's state is judged (`judged`), the station's notes kept between
//! the actions, and the push as the App (`push`), which the green step is the first to use: the red commit stays local, so origin
//! first sees the branch at green and a plain push suffices (no leased force-push exists for a first push).
//!
//! A code step never owes the workspace's setup again: that would run the BRANCH's `justfile` on the host (`just setup`), and
//! the host never runs branch code. A gate that is refused for a site that is not set up is handed back with its own words.

use std::path::PathBuf;

use kiln_core::implement::Step;

use super::{
    Ctx, End, GateState, ImplementEnv, NO_VERDICT, Next, PushOutcome, bump, failed, hand_back,
    shown,
};
use crate::gates::cmd::GateVerdict;

pub(super) mod evidence;
pub(super) mod green;
mod red;
mod rejection;
pub(super) mod review;

/// The words of a step in a hand-back.
fn name(step: Step) -> &'static str {
    match step {
        Step::RedBuild => "the red build",
        Step::RedGate => "the red gate",
        Step::ImplementBuild { findings: false } => "the implementer's build",
        Step::ImplementBuild { findings: true } => "the implementer's fix of the review's findings",
        Step::GreenGate => "the green gate",
        Step::Rejection { .. } => "the build of a rejection's fixes",
        Step::Review => "the review",
        Step::Evidence | Step::OpenOrEditPr => "the evidence and the PR",
        Step::Prepare => "the merge station's preparation",
        Step::Build { .. } | Step::Gate => "a step of another flow",
        Step::CreateWorkspace | Step::Skip(_) | Step::HandBack(_) => "a step that needs no station",
    }
}

/// One action of the code flow, after the workspace is made. Each step is a module of this folder.
pub(super) fn act_code(env: &ImplementEnv, cx: &Ctx, step: Step) -> Result<Next, End> {
    match step {
        Step::RedBuild => return red::build(env, cx, None),
        Step::RedGate => return red::gate(env, cx),
        // The review's findings go to the implementer (unless one is against the red commit); an evidence gap or a rejection's text go too (as `problems`).
        Step::ImplementBuild { findings: true } => return review::findings_back(env, cx),
        Step::ImplementBuild { findings: false } => return green::build(env, cx, None),
        Step::GreenGate => return regate(env, cx),
        Step::Rejection { k } => return rejection::run(env, cx, k),
        Step::Review => return review::review(env, cx),
        Step::Evidence | Step::OpenOrEditPr => return evidence::run(env, cx),
        // The preparation is the pass's own (the PR's record, then the merge station), the same for every flow.
        Step::Prepare => return super::prepare(env, cx),
        _ => {}
    }
    let why = format!("code flow: {} is not built yet", name(step));
    hand_back(env, cx.id, &env.cfg.needs_review_label, None, &why)
        .map(|()| Next::End(End::HandedBack(why)))
}

/// The green gate on the head as it is, answering no rejection: it carries the `Fixes rejection:` lines of the branch's last green
/// record on while the branch keeps the fix commits (`rejection::carried`). The ordinary gate step, and the gate again that a
/// head the merge station moved (a rebase, a fix of its own) is owed before the move to review.
pub(super) fn regate(env: &ImplementEnv, cx: &Ctx) -> Result<Next, End> {
    green::gate(env, cx, &rejection::carried(env, cx), None)
}

/// The most of a station's notes that are kept and recorded, in characters.
const NOTES_CAP: usize = 8 * 1024;

/// The station's notes cut to `NOTES_CAP` characters.
pub(super) fn capped(notes: &str) -> String {
    match notes.char_indices().nth(NOTES_CAP) {
        Some((at, _)) => format!("{}\n[cut]", &notes[..at]),
        None => notes.to_string(),
    }
}

/// Where a station's notes of its last round are kept between the actions, because the record is posted by a later one.
pub(super) fn notes_path(env: &ImplementEnv, id: &str, file: &str) -> Result<PathBuf, End> {
    let implement = env
        .cfg
        .implement()
        .map_err(|p| End::Failed(format!("[implement] does not load: {}", p.join("; "))))?;
    let number = crate::implement::workspace::issue_number(id)
        .ok_or_else(|| End::Failed(format!("{id} has no issue number")))?;
    Ok(implement
        .scratch_dir
        .join(format!("clm-{number}"))
        .join(file))
}

/// The notes kept in `file` (none when it left none).
fn load_notes(env: &ImplementEnv, id: &str, file: &str) -> Result<String, End> {
    let path = notes_path(env, id, file)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => failed(format!("{} cannot be read: {e}", path.display())),
    }
}

fn save_notes(env: &ImplementEnv, id: &str, file: &str, notes: &str) -> Result<(), End> {
    let path = notes_path(env, id, file)?;
    let fail = |e: &dyn std::fmt::Display| {
        End::Failed(format!("{} cannot be written: {e}", path.display()))
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| fail(&e))?;
    }
    crate::implement::real::write_private(&path, notes).map_err(|e| fail(&e))
}

/// Text of a gate's output that cannot forge a factory record line or ping anyone: a line that opens a record is quoted and an `@`
/// is followed by a zero-width space.
pub(super) fn defused(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("**Factory") {
                format!("> {l}")
            } else {
                l.to_string()
            }
        })
        .collect();
    lines.join("\n").replace('@', "@\u{200b}")
}

/// Hands the issue back to a person and says how the action ends: as a hand-back, or as the failure of the hand-back itself.
pub(super) fn ends(env: &ImplementEnv, id: &str, label: &str, text: &str) -> End {
    match hand_back(env, id, label, None, text) {
        Ok(()) => End::HandedBack(shown(text).lines().next().unwrap_or_default().to_string()),
        Err(end) => end,
    }
}

/// What a finished gate said: its report on a pass, its problems on a fail.
pub(super) enum Judged {
    Pass(String),
    Fail(String),
}

/// What a gate's state comes to, for the gate called `name` (its lease's step name and its words): a gate that is not done waits
/// or ends the issue, one that is done says `Pass` or `Fail`. A refusal and a missing verdict end here, and a finished gate's
/// lease is collected.
///
/// A refusal is never answered by owing the workspace's setup again (see the module's words): it is handed back, whatever it says.
pub(super) fn judged(
    env: &ImplementEnv,
    id: &str,
    name: &str,
    state: GateState,
) -> Result<Judged, End> {
    let label = &env.cfg.needs_review_label;
    match state {
        GateState::Running => Err(End::Waiting(format!("the {name} gate is running"))),
        GateState::Busy => Err(End::Waiting(
            "the heavy steps are at their limit; the gate starts next pass".to_string(),
        )),
        GateState::Unverified(why) => Err(ends(
            env,
            id,
            label,
            &format!(
                "The {name} gate's old process cannot be shown to be Kiln's own, so nothing was stopped or started: {}",
                defused(&why)
            ),
        )),
        GateState::Error(why) => Err(End::Failed(format!("the {name} gate: {why}"))),
        GateState::Done {
            verdict: GateVerdict::Pass,
            report,
        } => Ok(Judged::Pass(report)),
        GateState::Done {
            verdict: GateVerdict::Fail(out),
            ..
        } => Ok(Judged::Fail(out)),
        GateState::Done {
            verdict: GateVerdict::Refused(why),
            ..
        } => {
            // Every refusal goes to a person for review with the gate's own words, defused: the gate's output is branch-influenced
            // text, never a command to paste (no setup label, no install command lifted from it).
            env.gates.release(id, name);
            Err(ends(
                env,
                id,
                label,
                &defused(&format!("The {name} gate was refused:\n{why}")),
            ))
        }
        GateState::Done {
            verdict: GateVerdict::NoVerdict,
            ..
        } => {
            env.gates.release(id, name);
            if bump(env, id, NO_VERDICT)? > 1 {
                return Err(ends(
                    env,
                    id,
                    label,
                    &format!(
                        "The {name} gate gave no verdict twice (it crashed, was killed, or said one thing and exited another)."
                    ),
                ));
            }
            Err(End::Waiting(format!(
                "the {name} gate gave no verdict; it runs again next pass"
            )))
        }
    }
}

/// Pushes the branch as the App unless origin already has the head (a pass killed after the push). A rejected push is handed
/// back: it is never forced.
pub(super) fn push(env: &ImplementEnv, cx: &Ctx) -> Result<(), End> {
    match env.pubr.remote_head(&cx.ws.dir, &cx.raw.branch) {
        Ok(Some(head)) if head == cx.head => Ok(()),
        Ok(_) => match env.pubr.push_branch(&cx.ws.dir, &cx.raw.branch) {
            PushOutcome::Rejected(why) => Err(ends(
                env,
                cx.id,
                &env.cfg.needs_review_label,
                &format!("The branch could not be pushed (a rejected push is never forced): {why}"),
            )),
            _ => Ok(()),
        },
        Err(why) => Err(End::Failed(format!(
            "the branch on origin cannot be read, so nothing was pushed: {why}"
        ))),
    }
}
