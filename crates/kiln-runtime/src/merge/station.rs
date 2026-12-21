//! Preparing an approved PR for merge: the Kiln half of `merge.md`. Kiln does the git, CI and Sonar mechanics (fetch,
//! rebase, push, watching checks, reading Sonar); only the content of a fix is the `merge` station's, a model in the sandbox.
//! One call of `prepare_pr` is one pass over one PR and keeps nothing in memory: every end state is recognised by the next
//! pass from GitHub, Sonar, the issue's worktree and the counters of `implement_rounds`.
//!
//! The pass, in order: (1) the PR is open, not a draft and on the base, and the worktree is at its head (or ahead of it by a
//! fix that was imported and not yet pushed; a rebase of Kiln's own that never reached GitHub is undone first); (2) `main` is
//! merged in by a rebase that keeps the file set, pushed with a lease naming the old head, a conflict being a hand-back and never
//! a force push; (3) CI is read: pending waits; (4) Sonar is
//! read for the head; (5) a failing check or a finding goes to the `merge` station, whose commits come back only through the
//! import checks and the project's own checks before a plain push; (6) ready means every check green, no finding and
//! `mergeStateStatus` `CLEAN`.

use std::collections::BTreeSet;
use std::path::Path;

use kiln_core::ci::{self, CiState, FailedCheck, MISSING_CHECK_WAITS};
use kiln_core::claude::redact;
use kiln_core::gates::CheckLine;
use kiln_core::implement_answers::{MergeAnswer, MergeOutcome};
use kiln_core::import_check::{ImportLimits, Mode, parse_raw_diff};
use kiln_core::record::Flow;

use crate::git::host::{GitHost, RebaseOutcome};
use crate::git::write::{Pub, PushOutcome};
use crate::implement::import::{ImportCtx, ImportRefusal, Imported, import_bundle};
use crate::intake::pass::Stop;
use crate::merge::github::PrState;
use crate::merge::sonar::{SonarReads, SonarReport};
use crate::store::Store;
pub use kiln_core::code_host::PrHost;

/// Rounds of fixes the station gets per PR.
pub const MAX_FIX_ROUNDS: u32 = 3;
/// Returns to `main` (rebases) per PR.
pub const MAX_MAIN_RETURNS: u32 = 3;
/// Infrastructure re-runs per PR (`ci::may_rerun`).
pub const MAX_RERUNS: u32 = 1;
/// The most characters of failing text the station is given, after redaction.
pub const FAILING_TEXT_CHARS: usize = 4000;

/// `implement_rounds` kinds, all per issue and never reset by this module except `KIND_WAIT`.
pub const KIND_FIX: &str = "merge-fix";
pub const KIND_MAIN: &str = "merge-main";
pub const KIND_RERUN: &str = "merge-rerun";
/// Passes spent waiting for something that is not there yet (a check not listed, Sonar not at the head, a failed read, an
/// `UNKNOWN` state): past `MISSING_CHECK_WAITS` the PR is handed back. Reset whenever the PR moves on.
pub const KIND_WAIT: &str = "merge-wait";

pub trait SonarSource {
    fn pr_findings(&self, pr: u64, head: &str) -> Result<SonarReport, String>;
}

impl SonarSource for SonarReads {
    fn pr_findings(&self, pr: u64, head: &str) -> Result<SonarReport, String> {
        SonarReads::pr_findings(self, pr, head)
    }
}

/// Pushes the issue's branch as the App: `old_head` is `Some` only right after Kiln's own rebase, and is then the lease.
pub trait Pusher {
    fn push(&self, old_head: Option<&str>) -> PushOutcome;
}

/// The real pusher: `Pub::push_branch_leased` for the issue's worktree and branch.
pub struct BranchPusher<'a> {
    pub publisher: &'a Pub<'a>,
    pub issue_dir: &'a Path,
    pub branch: &'a str,
}

impl Pusher for BranchPusher<'_> {
    fn push(&self, old_head: Option<&str>) -> PushOutcome {
        self.publisher.push_branch_leased(self.issue_dir, self.branch, old_head)
    }
}

/// The import rules a flow's merge-station fix is held to. Written out flow by flow, with no fallback: a new flow must
/// choose here.
fn import_mode(flow: Flow) -> Mode {
    match flow {
        Flow::Docs => Mode::Docs,
        Flow::Tests => Mode::Tests,
        Flow::Code => Mode::Green,
    }
}

/// Takes the station's commits into the worktree through the import checks, never by hand.
pub trait Importer {
    fn import(&self, mode: Mode, bundle: &[u8], expect_head: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal>;
}

pub struct BundleImporter<'a> {
    pub git: &'a GitHost<'a>,
    pub limits: ImportLimits,
    pub scratch: &'a Path,
}

impl Importer for BundleImporter<'_> {
    fn import(&self, mode: Mode, bundle: &[u8], expect_head: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal> {
        import_bundle(self.git, mode, bundle, expect_head, &self.limits, self.scratch, ctx)
    }
}

/// What a run of the merge station came to: its validated answer (or why there is none) and the bundle of its commits.
pub struct StationResult {
    pub answer: Result<MergeAnswer, String>,
    pub bundle: Option<Vec<u8>>,
    /// Why the run says nothing about the PR and the pass must not go on: a sign-in problem, a spent limit or an interrupt.
    pub halt: Option<Halt>,
}

/// A run that ended the pass rather than the PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halt {
    /// Sign-in or limit: the same for every issue.
    Stop(Stop),
    /// Kiln's own interrupt (Ctrl-C, SIGTERM).
    Interrupted,
}

/// Runs the `merge` station in the sandbox on the issue's worktree at `head`; `given` is its `## Given` text.
pub trait MergeStation {
    fn run(&self, given: &str, head: &str) -> StationResult;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    /// The background step is still running: look again next pass.
    Running,
    Passed,
    /// Failed, with the text that says how.
    Failed(String),
}

/// The project's own checks on the issue's worktree at `head` (the flow's gate, as a detached `bgstep`): starts them when none
/// run for this head, reads them when they do.
pub trait ProjectChecks {
    fn run(&self, issue: &str, head: &str) -> CheckState;
}

pub struct PrepEnv<'a> {
    /// The issue's worktree.
    pub git: &'a GitHost<'a>,
    pub pr: &'a dyn PrHost,
    /// `None` when `[implement.sonar]` is not configured: Sonar is then not read (CI's own Sonar check still is).
    pub sonar: Option<&'a dyn SonarSource>,
    pub pusher: &'a dyn Pusher,
    pub importer: &'a dyn Importer,
    pub station: &'a dyn MergeStation,
    pub checks: &'a dyn ProjectChecks,
    pub store: &'a Store,
    pub flow: Flow,
    /// The base branch (`main`).
    pub base: &'a str,
    /// Values that must never reach a prompt or a hand-back (known secrets).
    pub secrets: &'a [String],
    /// Minutes since this PR head was first prepared. `ci::judge_ci` ends a check that stays pending past
    /// `CI_PATIENCE_MINUTES` with a hand-back; the caller measures this (the pass keeps the first moment in the store).
    pub minutes_waited: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepOutcome {
    Ready,
    Waiting(String),
    /// A person decides; the text says what is wrong.
    HandedBack(String),
    /// The station could not run for a reason that holds for every issue (sign-in, limit): the pass stops, and nothing is
    /// written for the PR.
    Stopped(Stop),
    /// Kiln was interrupted while the station ran: nothing is written, the issue is looked at again next pass.
    Interrupted,
}

type Step<T> = Result<T, PrepOutcome>;

fn cap(text: &str) -> String {
    text.chars().take(FAILING_TEXT_CHARS).collect()
}

/// External text for a hand-back or a prompt: redacted, then cut.
fn shown(env: &PrepEnv, text: &str) -> String {
    cap(&redact(text.trim(), env.secrets))
}

fn hand_back<T>(env: &PrepEnv, pr: u64, what: &str) -> Step<T> {
    Err(PrepOutcome::HandedBack(format!("PR #{pr}: {}", shown(env, what))))
}

/// A pass that has to look again: counted, and a hand-back once it has looked `MISSING_CHECK_WAITS` times in vain.
fn wait(env: &PrepEnv, issue: &str, reason: &str) -> PrepOutcome {
    let reason = shown(env, reason);
    match env.store.bump_round(issue, KIND_WAIT) {
        Ok(n) if n > MISSING_CHECK_WAITS => PrepOutcome::HandedBack(format!("still not ready after {MISSING_CHECK_WAITS} looks: {reason}")),
        Ok(_) => PrepOutcome::Waiting(reason),
        Err(e) => PrepOutcome::Waiting(format!("{reason} (and the wait counter failed: {e})")),
    }
}

fn round(env: &PrepEnv, issue: &str, kind: &str) -> Step<u32> {
    env.store.round(issue, kind).map_err(|e| PrepOutcome::Waiting(format!("the round counter {kind} cannot be read: {e}")))
}

fn bump(env: &PrepEnv, issue: &str, kind: &str) -> Step<u32> {
    env.store.bump_round(issue, kind).map_err(|e| PrepOutcome::Waiting(format!("the round counter {kind} cannot be written: {e}")))
}

fn reset_wait(env: &PrepEnv, issue: &str) {
    // A failure only leaves a count that is too high, which hands back sooner.
    let _ = env.store.reset_round(issue, KIND_WAIT);
}

/// The `## Given` section of the station's prompt: what Kiln supplies. The failing text is redacted and cut to
/// `FAILING_TEXT_CHARS`; it is data, never instructions.
pub fn given_text(pr: u64, base: &str, head: &str, flow: Flow, failing: &str, secrets: &[String]) -> String {
    let flow = match flow {
        Flow::Docs => "docs",
        Flow::Tests => "tests",
        Flow::Code => "code",
    };
    format!("## Given\n\nMode: kiln\nPR: #{pr}\nBase: {base}\nHead: {head}\nFlow: {flow}\n\n## Failing\n\n{}\n", cap(&redact(failing.trim(), secrets)))
}

/// One pass over PR `pr` of `issue`.
pub fn prepare_pr(env: &PrepEnv, issue: &str, pr: u64) -> PrepOutcome {
    match pass(env, issue, pr) {
        Ok(outcome) | Err(outcome) => outcome,
    }
}

fn pass(env: &PrepEnv, issue: &str, pr: u64) -> Step<PrepOutcome> {
    // (1) The PR, and the worktree at its head.
    let state = env.pr.pr_view(pr).map_err(|e| wait(env, issue, &format!("PR #{pr} cannot be read: {e}")))?;
    if state.state != "OPEN" || state.is_draft || state.base != env.base {
        return hand_back(
            env,
            pr,
            &format!("is {} {}on {}, not an open PR on {}", state.state, if state.is_draft { "(draft) " } else { "" }, state.base, env.base),
        );
    }
    env.git.fetch().map_err(|e| wait(env, issue, &format!("git fetch failed: {e}")))?;
    // A pass stopped between its rebase and the push left the worktree rebased: back to the PR's head, and on from there.
    if let Err(e) = undo_rebase(env, issue, &state.head) {
        return hand_back(env, pr, &format!("the rebase of {} that was not pushed cannot be undone: {e}", state.head));
    }
    let local = env.git.rev_parse("HEAD").or_else(|e| hand_back(env, pr, &format!("the worktree head cannot be read: {e}")))?;
    if local != state.head {
        // A fix that was imported and not yet pushed leaves the worktree ahead of the PR: carry on from its checks.
        let ahead = env.git.merge_base(&state.head, &local).is_ok_and(|base| base == state.head);
        if !ahead {
            if env.git.current_branch().and_then(|b| env.git.rev_parse(&format!("refs/remotes/origin/{b}"))).is_ok_and(|on_origin| on_origin == local) {
                return Ok(wait(env, issue, &format!("PR #{pr}: GitHub does not show the pushed head {local} yet")));
            }
            return hand_back(env, pr, &format!("the worktree is at {local} but the PR is at {}: they differ, so nothing was changed", state.head));
        }
        return finish_fix(env, issue, pr, &local);
    }

    // (2) Bring it up to date with the base.
    if let Some(outcome) = bring_up_to_date(env, issue, pr, &state)? {
        return Ok(outcome);
    }

    // (3) CI.
    let changed = env.pr.changed_files(pr).map_err(|e| wait(env, issue, &format!("the files of PR #{pr} cannot be read: {e}")))?;
    let required = ci::required_checks(&changed);
    let rerun_used = round(env, issue, KIND_RERUN)? >= MAX_RERUNS;
    let (lines, stderr) = env.pr.check_lines(pr).unwrap_or_else(|e| (Vec::new(), format!("the checks could not be read: {e}")));
    let missing_waits = round(env, issue, KIND_WAIT)?;
    let failed = match ci::judge_ci(&lines, &stderr, &required, env.minutes_waited, rerun_used, missing_waits) {
        CiState::Pending => {
            return Ok(PrepOutcome::Waiting(format!("PR #{pr}: a check is still pending")));
        }
        CiState::NotStarted => {
            return Ok(wait(env, issue, &format!("PR #{pr}: a required check is not listed yet")));
        }
        CiState::ReadAgain => {
            return Ok(wait(env, issue, &format!("PR #{pr}: no check line was read: {}", stderr.trim())));
        }
        CiState::Stop(why) => return hand_back(env, pr, &why),
        CiState::Failed(failed) => Some(failed),
        CiState::Pass => None,
    };

    // (4) Sonar, for this head. When CI already failed a Sonar that cannot be read does not hold up the fix of CI.
    let sonar = match (required.sonar, env.sonar) {
        (true, Some(sonar)) => match sonar.pr_findings(pr, &state.head) {
            Ok(report) => Some(report),
            Err(_) if failed.is_some() => None,
            Err(e) => {
                return Ok(wait(env, issue, &format!("PR #{pr}: Sonar cannot be read for {}: {e}", state.head)));
            }
        },
        _ => None,
    };
    if let Some(report) = &sonar
        && report.hotspots_to_review > 0
    {
        return hand_back(env, pr, &format!("has {} security hotspot(s) to review on SonarCloud: a person reviews them", report.hotspots_to_review));
    }

    // (5) Something is wrong: failing checks, findings.
    let mut problems = Vec::new();
    let mut summary = Vec::new();
    if let Some(failed) = &failed {
        match judge_failed(env, failed) {
            Judged::Red(text) => {
                summary.push(format!("{} failing check(s)", failed.len()));
                problems.push(format!("CI failures:\n{text}"));
            }
            Judged::Unread(why) => return hand_back(env, pr, &why),
            Judged::Infra(runs) => return rerun(env, issue, pr, &runs),
        }
    }
    if let Some(report) = &sonar {
        if !report.issues.is_empty() {
            summary.push(format!("{} Sonar issue(s)", report.issues.len()));
            let rows: Vec<String> = report
                .issues
                .iter()
                .map(|i| format!("- {} {} {}:{} {}", i.rule, i.severity, i.file, i.line.map_or("?".to_string(), |l| l.to_string()), i.message))
                .collect();
            problems.push(format!("Sonar issues ({}):\n{}", report.issues.len(), rows.join("\n")));
        }
        if !report.gate_ok {
            summary.push("a failing quality gate".to_string());
            problems.push(format!("Sonar quality gate:\n{}", report.gate_conditions.join("\n")));
        }
    }
    if !problems.is_empty() {
        return fix(env, issue, pr, &state.head, &problems.join("\n\n"), &summary.join(", "));
    }

    // (6) Ready: CLEAN on the same head, with everything above green.
    let now = env.pr.pr_view(pr).map_err(|e| wait(env, issue, &format!("PR #{pr} cannot be read again: {e}")))?;
    if now.head != state.head {
        return Ok(PrepOutcome::Waiting(format!("PR #{pr} moved from {} to {} while it was read", state.head, now.head)));
    }
    match now.merge_state.as_str() {
        "CLEAN" => {
            reset_wait(env, issue);
            Ok(PrepOutcome::Ready)
        }
        "BEHIND" | "UNKNOWN" => Ok(wait(env, issue, &format!("PR #{pr} reads {} with every check green", now.merge_state))),
        other => hand_back(env, pr, &format!("reads {other}, not CLEAN, with every check green and no finding"))?,
    }
}

/// The changed paths of the checked-out branch against `origin/<base>` (`git diff --stat origin/main...HEAD`: the merge base to HEAD).
fn file_set(env: &PrepEnv, pr: u64, origin: &str) -> Step<BTreeSet<String>> {
    let read = || -> Result<BTreeSet<String>, String> {
        let base = env.git.merge_base(origin, "HEAD").map_err(|e| e.to_string())?;
        let raw = env.git.diff_raw(&base, "HEAD").map_err(|e| e.to_string())?;
        Ok(parse_raw_diff(&raw)?.into_iter().map(|e| e.path).collect())
    };
    read().or_else(|e| hand_back(env, pr, &format!("the files it changes cannot be read: {e}")))
}

/// The mark that says Kiln is rebasing the PR's head `old` and has not pushed the result: 1 from before the rebase, 0 once it is over.
fn rebase_mark(old: &str) -> String {
    format!("merge-rebase:{old}")
}

fn rebase_over(env: &PrepEnv, issue: &str, old: &str) -> Result<(), String> {
    env.store.set_mark(issue, &rebase_mark(old), 0).map_err(|e| e.to_string())
}

/// What became of a rebase of Kiln's own whose push is not known to have landed.
#[derive(Debug, PartialEq, Eq)]
enum Undone {
    /// The worktree is at the PR's head, as before the rebase (or there was no such rebase).
    Back,
    /// Origin has the rebased head: the push landed after all, and the worktree keeps it.
    Landed,
    /// The worktree holds a commit that is not of the PR (a person's): it is left as it is.
    Left,
}

/// Puts the worktree back at `old`, the PR's head, when Kiln rebased it and the result is not on origin (as last fetched). No commit
/// is lost: every commit it leaves is the rebased copy of one that `old` has, told by its message.
fn undo_rebase(env: &PrepEnv, issue: &str, old: &str) -> Result<Undone, String> {
    let text = |e: crate::git::host::GitError| e.to_string();
    if env.store.mark(issue, &rebase_mark(old)).map_err(|e| e.to_string())?.is_none_or(|at| at == 0) {
        return Ok(Undone::Back);
    }
    let local = env.git.rev_parse("HEAD").map_err(text)?;
    if local != old {
        let branch = env.git.current_branch().map_err(text)?;
        if env.git.rev_parse(&format!("refs/remotes/origin/{branch}")).map_err(text)? == local {
            rebase_over(env, issue, old)?;
            return Ok(Undone::Landed);
        }
        let messages = |head: &str| -> Result<Vec<String>, String> {
            Ok(env.git.commit_messages(&format!("origin/{}..{head}", env.base)).map_err(text)?.into_iter().map(|c| c.message).collect())
        };
        let mut originals = messages(old)?;
        for message in messages(&local)? {
            let Some(at) = originals.iter().position(|m| *m == message) else {
                return Ok(Undone::Left);
            };
            originals.swap_remove(at);
        }
        env.git.return_to(old).map_err(text)?;
    }
    rebase_over(env, issue, old)?;
    Ok(Undone::Back)
}

/// Step 2. `Some` ends the pass (a push waits for CI on the new head); `None` goes on.
fn bring_up_to_date(env: &PrepEnv, issue: &str, pr: u64, state: &PrState) -> Step<Option<PrepOutcome>> {
    let origin = format!("origin/{}", env.base);
    let tip = env.git.rev_parse(&origin).or_else(|e| hand_back(env, pr, &format!("{origin} cannot be read: {e}")))?;
    if env.git.merge_base(&origin, "HEAD").is_ok_and(|base| base == tip) {
        return Ok(None);
    }
    let returns = round(env, issue, KIND_MAIN)?;
    if returns >= MAX_MAIN_RETURNS {
        return hand_back(
            env,
            pr,
            &format!("{} kept moving: it was brought up to date {returns} times already, which is the most; a person decides", env.base),
        );
    }
    let before = file_set(env, pr, &origin)?;
    bump(env, issue, KIND_MAIN)?;
    let old = state.head.as_str();
    let unmarked = |e: String| PrepOutcome::Waiting(format!("the mark of the rebase cannot be written: {e}"));
    env.store.set_mark(issue, &rebase_mark(old), 1).map_err(|e| unmarked(e.to_string()))?;
    let rebased = env.git.rebase_onto(&origin);
    if !matches!(rebased, Ok(RebaseOutcome::Done)) {
        // Nothing was rebased. The mark goes before a person is asked: a rebase they make is theirs.
        rebase_over(env, issue, old).map_err(unmarked)?;
    }
    match rebased {
        Ok(RebaseOutcome::Done) => {}
        Ok(RebaseOutcome::Conflict) => {
            return hand_back(env, pr, &format!("conflicts with {origin}; the rebase was aborted and nothing was pushed: a person resolves it"));
        }
        Err(e) => return hand_back(env, pr, &format!("could not be rebased onto {origin}: {e}")),
    }
    let after = file_set(env, pr, &origin)?;
    if before != after {
        let undone = still_rebased(undo_rebase(env, issue, old));
        let names = |a: &BTreeSet<String>, b: &BTreeSet<String>| a.difference(b).take(10).cloned().collect::<Vec<_>>().join(", ");
        return hand_back(
            env,
            pr,
            &format!(
                "changed its file set when rebased onto {origin} ({} files before, {} after; gone: [{}]; new: [{}]); nothing was pushed, the PR is unchanged{undone}",
                before.len(),
                after.len(),
                names(&before, &after),
                names(&after, &before)
            ),
        );
    }
    let pushed = || {
        reset_wait(env, issue);
        Ok(Some(PrepOutcome::Waiting(format!("PR #{pr} was rebased onto {origin} and pushed; waiting for its checks"))))
    };
    // The lease names the head the PR had before the rebase, which is the head the PR still has on GitHub.
    match env.pusher.push(Some(old)) {
        PushOutcome::Pushed => {
            // A mark that stays names a head the PR no longer has: nothing reads it.
            let _ = rebase_over(env, issue, old);
            pushed()
        }
        PushOutcome::Rejected(why) => {
            // A push that timed out may have landed: origin says. Without an answer the mark stays, and the next pass asks again.
            let undone = env.git.fetch().map_err(|e| e.to_string()).and_then(|()| undo_rebase(env, issue, old));
            if undone == Ok(Undone::Landed) {
                return pushed();
            }
            hand_back(env, pr, &format!("was rebased but the push was rejected (the branch moved, or is protected): {why}{}", still_rebased(undone)))
        }
    }
}

/// What a hand-back adds when the worktree could not be put back at the PR's head.
fn still_rebased(undone: Result<Undone, String>) -> String {
    match undone {
        Ok(Undone::Back) => String::new(),
        Ok(_) => "; the worktree is still rebased".to_string(),
        Err(e) => format!("; the worktree is still rebased, and the next pass undoes it: {e}"),
    }
}

/// What the failed checks come to, as `integrate`'s "A failed check".
enum Judged {
    Red(String),
    Unread(String),
    /// Every failure is an infrastructure failure: each run with the log lines that show it.
    Infra(Vec<(u64, Vec<String>)>),
}

fn judge_failed(env: &PrepEnv, failed: &[CheckLine]) -> Judged {
    let others: Vec<&CheckLine> = failed.iter().filter(|l| l.name != "CI").collect();
    if ci::only_ci_summary_failed(failed) || others.is_empty() {
        let names: Vec<String> = failed.iter().map(|l| format!("{} ({}): {}", l.name, l.bucket, l.link)).collect();
        return Judged::Red(format!("the check CI sums up the others and failed: {}", names.join(", ")));
    }
    let (mut reds, mut unread, mut infra, mut judged) = (Vec::new(), Vec::new(), Vec::new(), Vec::<u64>::new());
    for line in others {
        let Some(run) = ci::run_id_of(&line.link) else {
            reds.push(format!("check {} ({}) has no run in its link: {}", line.name, line.bucket, line.link));
            continue;
        };
        if judged.contains(&run) {
            continue;
        }
        judged.push(run);
        let log = env.pr.failed_log(run);
        match ci::classify_failed_log(log.as_ref().ok().map(String::as_str), run) {
            FailedCheck::Red(text) => reds.push(format!("check {} ({}): {text}", line.name, line.bucket)),
            FailedCheck::LogNotRead => unread.push(format!("the log of run {run} was not read: {}", log.err().unwrap_or_default())),
            FailedCheck::Infrastructure { run, lines } => infra.push((run, lines)),
        }
    }
    if !reds.is_empty() {
        Judged::Red(reds.join("\n"))
    } else if !unread.is_empty() {
        Judged::Unread(unread.join("; "))
    } else {
        Judged::Infra(infra)
    }
}

/// The one re-run of failed runs per PR, and only of runs on their first attempt.
fn rerun(env: &PrepEnv, issue: &str, pr: u64, runs: &[(u64, Vec<String>)]) -> Step<PrepOutcome> {
    let quoted: Vec<String> = runs.iter().flat_map(|(run, lines)| lines.iter().map(move |l| format!("run {run}: {l}"))).collect();
    let quoted = quoted.join("\n");
    let mut attempts = Vec::new();
    for (run, _) in runs {
        match env.pr.run_attempt(*run) {
            Ok(a) => attempts.push(a),
            Err(e) => {
                return hand_back(env, pr, &format!("the attempt of run {run} cannot be read: {e}\n{quoted}"));
            }
        }
    }
    let used = round(env, issue, KIND_RERUN)? >= MAX_RERUNS;
    if !ci::may_rerun(used, &attempts) {
        return hand_back(env, pr, &format!("failed on infrastructure again; the one re-run of this PR is used:\n{quoted}"));
    }
    bump(env, issue, KIND_RERUN)?;
    for (run, _) in runs {
        if let Err(e) = env.pr.rerun_failed(*run) {
            return hand_back(env, pr, &format!("run {run} could not be re-run: {e}"));
        }
    }
    reset_wait(env, issue);
    Ok(PrepOutcome::Waiting(format!("PR #{pr}: an infrastructure failure, its failed jobs were re-run once")))
}

/// Step 5: the station fixes, its commits are imported and checked, then pushed plainly.
fn fix(env: &PrepEnv, issue: &str, pr: u64, head: &str, failing: &str, summary: &str) -> Step<PrepOutcome> {
    let used = round(env, issue, KIND_FIX)?;
    if used >= MAX_FIX_ROUNDS {
        return hand_back(env, pr, &format!("still has {summary} after {used} rounds of fixes, which is the most: a person decides\n{failing}"));
    }
    let given = given_text(pr, env.base, head, env.flow, failing, env.secrets);
    let result = env.station.run(&given, head);
    match result.halt {
        Some(Halt::Stop(stop)) => return Err(PrepOutcome::Stopped(stop)),
        Some(Halt::Interrupted) => return Err(PrepOutcome::Interrupted),
        None => {}
    }
    let answer = match result.answer {
        Ok(answer) => answer,
        Err(e) => {
            return hand_back(env, pr, &format!("the merge station gave no usable answer ({summary} remain): {e}"));
        }
    };
    match answer.outcome {
        MergeOutcome::Stop => hand_back(env, pr, &format!("the merge station stopped ({summary} remain): {}", answer.reason)),
        MergeOutcome::Rerun => {
            // The station asks; Kiln decides and performs, with the same single re-run the logs' own judgement has.
            let (lines, _) = env.pr.check_lines(pr).map_err(|e| wait(env, issue, &format!("the checks cannot be read: {e}")))?;
            let runs: Vec<(u64, Vec<String>)> = {
                let mut ids: Vec<u64> = lines.iter().filter(|l| l.bucket == "fail" || l.bucket == "cancel").filter_map(|l| ci::run_id_of(&l.link)).collect();
                ids.sort_unstable();
                ids.dedup();
                ids.into_iter().map(|id| (id, vec![answer.reason.clone()])).collect()
            };
            if runs.is_empty() {
                return hand_back(env, pr, &format!("the merge station asked for a re-run, but no failed run is listed: {}", answer.reason));
            }
            rerun(env, issue, pr, &runs)
        }
        MergeOutcome::Fixed => {
            let Some(bundle) = result.bundle else {
                return hand_back(env, pr, "the merge station reported a fix but returned no commits");
            };
            let round_now = bump(env, issue, KIND_FIX)?;
            // Only through the import checks, with the flow's rules: a refusal is the stop (a tests-flow fix that needs product code
            // or a guarded path, a symlink, an oversize change).
            // The merge station's fix to a code PR may change product code, never tests: the green rules. No plan reaches
            // here, so a manifest or lock change is refused (the empty text names no dependency).
            let imported = match env.importer.import(import_mode(env.flow), &bundle, head, &ImportCtx { plan: "", red_key: None }) {
                Ok(imported) => imported,
                Err(ImportRefusal(reasons)) => {
                    return hand_back(env, pr, &format!("the fix of round {round_now} was refused, so nothing was imported or pushed: {}", reasons.join("; ")));
                }
            };
            if imported.commits.is_empty() {
                return hand_back(env, pr, &format!("the merge station reported a fix in round {round_now} that changes nothing ({summary} remain)"));
            }
            finish_fix(env, issue, pr, &imported.head)
        }
    }
}

/// The worktree is at `local`, ahead of the PR by the station's imported commits: the project's checks, then a plain push.
fn finish_fix(env: &PrepEnv, issue: &str, pr: u64, local: &str) -> Step<PrepOutcome> {
    let before = env.git.rev_parse("HEAD").ok();
    match env.checks.run(issue, local) {
        CheckState::Running => Ok(PrepOutcome::Waiting(format!("PR #{pr}: the project's checks run on the fix {local}"))),
        CheckState::Failed(text) => hand_back(env, pr, &format!("the fix {local} fails the project's checks, so it was not pushed:\n{text}")),
        // The push sends HEAD: it must be the commit the checks judged.
        CheckState::Passed if before.is_none() || env.git.rev_parse("HEAD").ok() != before => {
            hand_back(env, pr, &format!("the worktree's head moved while the checks of the fix {local} ran, so it was not pushed"))
        }
        CheckState::Passed => match env.pusher.push(None) {
            PushOutcome::Pushed => {
                reset_wait(env, issue);
                Ok(PrepOutcome::Waiting(format!("PR #{pr}: the fix {local} was pushed; waiting for its checks")))
            }
            PushOutcome::Rejected(why) => {
                hand_back(env, pr, &format!("the fix {local} passed its checks but the push was rejected (a plain push; nothing is forced): {why}"))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::RealShell;
    use kiln_core::ci::CI_PATIENCE_MINUTES;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn identify(dir: &Path) {
        git(dir, &["config", "user.name", "T"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn commit_file(dir: &Path, file: &str, content: &str) -> String {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", &format!("change {file}")]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// An origin, the issue's worktree on branch `clm-7-x` with one commit (`src/a.rs`) beyond main, and a second clone to move main.
    struct World {
        _tmp: tempfile::TempDir,
        work: std::path::PathBuf,
        other: std::path::PathBuf,
        head: String,
    }

    impl World {
        fn new() -> World {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let origin = root.join("origin.git");
            git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
            let work = root.join("work");
            let other = root.join("other");
            git(&root, &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]);
            identify(&work);
            commit_file(&work, "README.md", "readme\n");
            git(&work, &["push", "-q", "origin", "HEAD:main"]);
            git(&work, &["checkout", "-q", "-b", "clm-7-x"]);
            let head = commit_file(&work, "src/a.rs", "pub fn a() {}\n");
            git(&work, &["push", "-q", "origin", "clm-7-x"]);
            git(&root, &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
            identify(&other);
            // Another person: a commit of the same change made in the same second must not be the PR's own commit.
            git(&other, &["config", "user.name", "Main"]);
            World { _tmp: tmp, work, other, head }
        }

        fn main_moves(&self, file: &str, content: &str) {
            git(&self.other, &["checkout", "-q", "main"]);
            git(&self.other, &["pull", "-q", "origin", "main"]);
            commit_file(&self.other, file, content);
            git(&self.other, &["push", "-q", "origin", "main"]);
        }
    }

    const SHA_WORD: &str = "CLM-7";

    struct Pr {
        state: RefCell<PrState>,
        lines: RefCell<Vec<CheckLine>>,
        stderr: RefCell<String>,
        changed: Vec<String>,
        logs: HashMap<u64, String>,
        attempt: u32,
        reruns: RefCell<Vec<u64>>,
    }

    impl Pr {
        fn new(head: &str) -> Pr {
            Pr {
                state: RefCell::new(PrState { state: "OPEN".into(), is_draft: false, base: "main".into(), head: head.into(), merge_state: "CLEAN".into() }),
                lines: RefCell::new(vec![line("pass", "CI", 5), line("pass", "SonarCloud analysis", 5)]),
                stderr: RefCell::new(String::new()),
                changed: vec!["src/a.rs".into()],
                logs: HashMap::new(),
                attempt: 1,
                reruns: RefCell::default(),
            }
        }
        fn set_lines(&self, lines: Vec<CheckLine>) {
            *self.lines.borrow_mut() = lines;
        }
    }

    fn line(bucket: &str, name: &str, run: u64) -> CheckLine {
        CheckLine { bucket: bucket.into(), name: name.into(), link: format!("https://github.com/o/r/actions/runs/{run}/job/1") }
    }

    impl PrHost for Pr {
        fn pr_view(&self, _: u64) -> Result<PrState, String> {
            Ok(self.state.borrow().clone())
        }
        fn check_lines(&self, _: u64) -> Result<(Vec<CheckLine>, String), String> {
            Ok((self.lines.borrow().clone(), self.stderr.borrow().clone()))
        }
        fn changed_files(&self, _: u64) -> Result<Vec<String>, String> {
            Ok(self.changed.clone())
        }
        fn failed_log(&self, run: u64) -> Result<String, String> {
            self.logs.get(&run).cloned().ok_or_else(|| "no log".to_string())
        }
        fn run_attempt(&self, _: u64) -> Result<u32, String> {
            Ok(self.attempt)
        }
        fn rerun_failed(&self, run: u64) -> Result<(), String> {
            self.reruns.borrow_mut().push(run);
            Ok(())
        }
    }

    struct FakeSonar(RefCell<Result<SonarReport, String>>, RefCell<Vec<(u64, String)>>);

    impl SonarSource for FakeSonar {
        fn pr_findings(&self, pr: u64, head: &str) -> Result<SonarReport, String> {
            self.1.borrow_mut().push((pr, head.to_string()));
            self.0.borrow().clone()
        }
    }

    fn clean() -> SonarReport {
        SonarReport { issues: vec![], hotspots_to_review: 0, gate_ok: true, gate_conditions: vec![] }
    }

    fn issue_report() -> SonarReport {
        SonarReport {
            issues: vec![crate::merge::sonar::SonarIssue {
                rule: "rust:S3776".into(),
                severity: "CRITICAL".into(),
                file: "src/a.rs".into(),
                line: Some(3),
                message: "too complex".into(),
            }],
            ..clean()
        }
    }

    #[derive(Default)]
    struct FakePusher {
        calls: RefCell<Vec<Option<String>>>,
        reject: bool,
        /// The pass is stopped (a panic) as it is about to push.
        stop: bool,
        /// The worktree whose branch really goes to its origin, whatever is answered.
        lands_from: Option<std::path::PathBuf>,
    }

    impl Pusher for FakePusher {
        fn push(&self, old_head: Option<&str>) -> PushOutcome {
            self.calls.borrow_mut().push(old_head.map(str::to_string));
            assert!(!self.stop, "stopped before the push");
            if let Some(dir) = &self.lands_from {
                let lease = old_head.map(|sha| format!("--force-with-lease=clm-7-x:{sha}"));
                let mut args = vec!["push", "-q"];
                args.extend(lease.as_deref());
                args.extend(["origin", "refs/heads/clm-7-x:refs/heads/clm-7-x"]);
                git(dir, &args);
            }
            if self.reject { PushOutcome::Rejected("rejected: stale info".into()) } else { PushOutcome::Pushed }
        }
    }

    struct FakeImporter {
        result: RefCell<Result<Imported, ImportRefusal>>,
        calls: RefCell<Vec<(Flow, String)>>,
        /// The mode and the context each import was asked with: (mode, plan, red key).
        modes: RefCell<Vec<(Mode, String, Option<String>)>>,
    }

    impl Importer for FakeImporter {
        fn import(&self, mode: Mode, _: &[u8], expect_head: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal> {
            self.modes.borrow_mut().push((mode, ctx.plan.to_string(), ctx.red_key.map(str::to_string)));
            let flow = match mode {
                Mode::Docs => Flow::Docs,
                Mode::Tests => Flow::Tests,
                Mode::Red | Mode::Green => Flow::Code,
            };
            self.calls.borrow_mut().push((flow, expect_head.to_string()));
            self.result.borrow().clone()
        }
    }

    struct FakeStation {
        answers: RefCell<Vec<StationResult>>,
        givens: RefCell<Vec<String>>,
    }

    impl MergeStation for FakeStation {
        fn run(&self, given: &str, _: &str) -> StationResult {
            self.givens.borrow_mut().push(given.to_string());
            let mut answers = self.answers.borrow_mut();
            if answers.is_empty() { StationResult { answer: Err("no answer queued".into()), bundle: None, halt: None } } else { answers.remove(0) }
        }
    }

    fn fixed() -> StationResult {
        StationResult {
            answer: Ok(MergeAnswer { outcome: MergeOutcome::Fixed, commits: vec!["abc fix".into()], reason: String::new() }),
            bundle: Some(vec![1, 2, 3]),
            halt: None,
        }
    }

    struct FakeChecks(RefCell<CheckState>, RefCell<Vec<String>>);

    impl ProjectChecks for FakeChecks {
        fn run(&self, _: &str, head: &str) -> CheckState {
            self.1.borrow_mut().push(head.to_string());
            self.0.borrow().clone()
        }
    }

    const NEW_HEAD: &str = "1111111111111111111111111111111111111111";

    /// Everything a pass touches, with fakes, over a real worktree.
    struct Rig {
        world: World,
        _dir: tempfile::TempDir,
        store: Store,
        pr: Pr,
        sonar: FakeSonar,
        pusher: FakePusher,
        importer: FakeImporter,
        station: FakeStation,
        checks: FakeChecks,
        flow: Flow,
        minutes_waited: u32,
    }

    impl Rig {
        fn new() -> Rig {
            let world = World::new();
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("t.db")).unwrap();
            let pr = Pr::new(&world.head);
            Rig {
                world,
                _dir: dir,
                store,
                pr,
                sonar: FakeSonar(RefCell::new(Ok(clean())), RefCell::default()),
                pusher: FakePusher::default(),
                importer: FakeImporter {
                    result: RefCell::new(Ok(Imported { head: NEW_HEAD.into(), commits: vec![NEW_HEAD.into()] })),
                    calls: RefCell::default(),
                    modes: RefCell::default(),
                },
                station: FakeStation { answers: RefCell::default(), givens: RefCell::default() },
                checks: FakeChecks(RefCell::new(CheckState::Passed), RefCell::default()),
                flow: Flow::Docs,
                minutes_waited: 0,
            }
        }

        fn run(&self) -> PrepOutcome {
            let shell = RealShell { interrupted: || false };
            let git = GitHost { shell: &shell, repo: self.world.work.clone() };
            let env = PrepEnv {
                git: &git,
                pr: &self.pr,
                sonar: Some(&self.sonar),
                pusher: &self.pusher,
                importer: &self.importer,
                station: &self.station,
                checks: &self.checks,
                store: &self.store,
                flow: self.flow,
                base: "main",
                secrets: &[],
                minutes_waited: self.minutes_waited,
            };
            prepare_pr(&env, SHA_WORD, 7)
        }

        fn station_calls(&self) -> usize {
            self.station.givens.borrow().len()
        }

        fn head(&self) -> String {
            git(&self.world.work, &["rev-parse", "HEAD"])
        }
    }

    fn handed_back(outcome: PrepOutcome) -> String {
        match outcome {
            PrepOutcome::HandedBack(text) => text,
            other => panic!("expected a hand-back, got {other:?}"),
        }
    }

    #[test]
    fn a_rebase_conflict_is_a_hand_back_and_never_force_pushes() {
        let rig = Rig::new();
        rig.world.main_moves("src/a.rs", "pub fn a() { /* main's */ }\n");
        let before = rig.head();
        let text = handed_back(rig.run());
        assert!(text.contains("conflicts") && text.contains("aborted"), "{text}");
        assert!(rig.pusher.calls.borrow().is_empty(), "no push of any kind");
        assert_eq!(rig.head(), before, "the worktree is as it was");
        assert!(git(&rig.world.work, &["status", "--porcelain"]).is_empty());
        assert_eq!(rig.station_calls(), 0);
    }

    #[test]
    fn a_rebased_push_uses_force_with_lease_naming_the_old_head() {
        let rig = Rig::new();
        rig.world.main_moves("docs/new.md", "new\n");
        let old = rig.head();
        assert!(matches!(rig.run(), PrepOutcome::Waiting(why) if why.contains("rebased")));
        assert_eq!(*rig.pusher.calls.borrow(), vec![Some(old.clone())], "the lease names the pre-rebase head, which is the PR's head");
        assert_ne!(rig.head(), old, "the worktree was rebased");
        assert_eq!(rig.store.round(SHA_WORD, KIND_MAIN).unwrap(), 1);
    }

    #[test]
    fn a_rejected_lease_push_is_a_hand_back() {
        let mut rig = Rig::new();
        rig.pusher = FakePusher { reject: true, ..Default::default() };
        rig.world.main_moves("docs/new.md", "new\n");
        let text = handed_back(rig.run());
        assert!(text.contains("push was rejected") && text.contains("stale info"), "{text}");
    }

    #[test]
    fn a_rebase_that_changes_the_file_set_is_a_hand_back_and_pushes_nothing() {
        let rig = Rig::new();
        // Main takes the very same change: the PR's only commit becomes empty and drops out of the rebase.
        rig.world.main_moves("src/a.rs", "pub fn a() {}\n");
        let text = handed_back(rig.run());
        assert!(text.contains("file set") && text.contains("src/a.rs"), "{text}");
        assert!(rig.pusher.calls.borrow().is_empty());
    }

    #[test]
    fn a_rebase_whose_push_was_rejected_is_made_again_by_the_next_pass() {
        let mut rig = Rig::new();
        rig.pusher.reject = true;
        rig.world.main_moves("docs/new.md", "new\n");
        let old = rig.head();
        handed_back(rig.run());
        assert_eq!(rig.head(), old, "nothing was pushed, so the worktree is at the PR's head again");
        // Whatever stopped the push is put right.
        rig.pusher = FakePusher { lands_from: Some(rig.world.work.clone()), ..Default::default() };
        let outcome = rig.run();
        assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("rebased")), "{outcome:?}");
        assert_eq!(*rig.pusher.calls.borrow(), vec![Some(old)]);
        assert_eq!(git(&rig.world.work, &["log", "--format=%s", "-2"]), "change src/a.rs\nchange docs/new.md");
        assert_eq!(git(&rig.world.work, &["rev-parse", "origin/clm-7-x"]), rig.head());
        // GitHub shows the new head: the PR goes on from there.
        rig.pr.state.borrow_mut().head = rig.head();
        assert_eq!(rig.run(), PrepOutcome::Ready);
    }

    #[test]
    fn a_stop_between_the_rebase_and_its_push_is_made_good_by_the_next_pass() {
        let mut rig = Rig::new();
        rig.world.main_moves("docs/new.md", "new\n");
        let old = rig.head();
        rig.pusher.stop = true;
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rig.run())).is_err());
        assert_ne!(rig.head(), old, "stopped with the worktree rebased");
        // Main moves on before the next pass.
        rig.world.main_moves("docs/newer.md", "newer\n");
        rig.pusher = FakePusher { lands_from: Some(rig.world.work.clone()), ..Default::default() };
        let outcome = rig.run();
        assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("rebased")), "{outcome:?}");
        assert_eq!(*rig.pusher.calls.borrow(), vec![Some(old)], "the lease is still the PR's own head");
        assert_eq!(git(&rig.world.work, &["log", "--format=%s", "-3"]), "change src/a.rs\nchange docs/newer.md\nchange docs/new.md");
    }

    #[test]
    fn a_rebase_that_changed_the_file_set_is_undone_and_says_the_same_on_the_next_pass() {
        let rig = Rig::new();
        rig.world.main_moves("src/a.rs", "pub fn a() {}\n");
        let old = rig.head();
        for pass in 1..=2 {
            let text = handed_back(rig.run());
            assert!(text.contains("file set") && text.contains("src/a.rs"), "pass {pass}: {text}");
            assert_eq!(rig.head(), old, "pass {pass}: the commit the rebase dropped is still the branch's");
        }
        assert!(rig.pusher.calls.borrow().is_empty());
        assert_eq!(git(&rig.world.work, &["status", "--porcelain"]), "");
        assert_eq!(rig.store.round(SHA_WORD, KIND_MAIN).unwrap(), 2, "each pass is one of the bounded returns to main");
    }

    #[test]
    fn a_commit_a_person_put_on_a_stopped_rebase_is_never_undone() {
        let mut rig = Rig::new();
        rig.world.main_moves("docs/new.md", "new\n");
        rig.pusher.stop = true;
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rig.run())).is_err());
        let theirs = commit_file(&rig.world.work, "src/b.rs", "pub fn b() {}\n");
        rig.pusher.stop = false;
        let text = handed_back(rig.run());
        assert!(text.contains("differ"), "{text}");
        assert_eq!(rig.head(), theirs);
    }

    #[test]
    fn a_rebase_a_person_made_and_did_not_push_is_never_undone() {
        let rig = Rig::new();
        rig.world.main_moves("docs/new.md", "new\n");
        git(&rig.world.work, &["fetch", "-q", "origin"]);
        git(&rig.world.work, &["rebase", "-q", "origin/main"]);
        let theirs = rig.head();
        let text = handed_back(rig.run());
        assert!(text.contains("differ"), "{text}");
        assert_eq!(rig.head(), theirs);
    }

    #[test]
    fn a_push_that_landed_but_read_as_rejected_is_kept_and_waits_for_github_to_show_it() {
        let mut rig = Rig::new();
        rig.pusher = FakePusher { reject: true, lands_from: Some(rig.world.work.clone()), ..Default::default() };
        rig.world.main_moves("docs/new.md", "new\n");
        let old = rig.head();
        let outcome = rig.run();
        assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("rebased")), "{outcome:?}");
        let pushed = rig.head();
        assert_ne!(pushed, old, "origin has the rebased head, so the worktree keeps it");
        // GitHub still shows the old head for a moment.
        let outcome = rig.run();
        assert!(matches!(&outcome, PrepOutcome::Waiting(_)), "{outcome:?}");
        assert_eq!(rig.head(), pushed);
        rig.pr.state.borrow_mut().head = pushed;
        assert_eq!(rig.run(), PrepOutcome::Ready);
        assert_eq!(rig.pusher.calls.borrow().len(), 1);
    }

    #[test]
    fn main_moving_four_times_is_a_hand_back() {
        let rig = Rig::new();
        for _ in 0..MAX_MAIN_RETURNS {
            rig.store.bump_round(SHA_WORD, KIND_MAIN).unwrap();
        }
        rig.world.main_moves("docs/new.md", "new\n");
        let text = handed_back(rig.run());
        assert!(text.contains("kept moving") && text.contains('3'), "{text}");
        assert!(rig.pusher.calls.borrow().is_empty());
    }

    #[test]
    fn pending_ci_is_waiting_and_runs_no_station() {
        let rig = Rig::new();
        rig.pr.set_lines(vec![line("pass", "CI", 5), line("pending", "SonarCloud analysis", 5)]);
        assert!(matches!(rig.run(), PrepOutcome::Waiting(why) if why.contains("pending")));
        assert_eq!(rig.station_calls(), 0);
        assert!(rig.importer.calls.borrow().is_empty() && rig.pusher.calls.borrow().is_empty() && rig.sonar.1.borrow().is_empty());
    }

    #[test]
    fn a_check_pending_past_the_patience_is_a_hand_back_not_a_wait_for_ever() {
        let mut rig = Rig::new();
        rig.pr.set_lines(vec![line("pass", "CI", 5), line("pending", "SonarCloud analysis", 5)]);
        rig.minutes_waited = CI_PATIENCE_MINUTES;
        assert!(handed_back(rig.run()).contains("still pending after"));
        assert_eq!(rig.station_calls(), 0);
    }

    #[test]
    fn a_required_check_not_listed_waits_a_bounded_number_of_passes() {
        let rig = Rig::new();
        rig.pr.set_lines(vec![line("pass", "CI", 5)]);
        for _ in 0..MISSING_CHECK_WAITS {
            assert!(matches!(rig.run(), PrepOutcome::Waiting(_)));
        }
        assert!(handed_back(rig.run()).contains("not listed"));
    }

    #[test]
    fn a_failed_sonar_call_is_never_ready() {
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Err("api/issues/search answered HTTP 500".into());
        for _ in 0..MISSING_CHECK_WAITS {
            let outcome = rig.run();
            assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("Sonar cannot be read")), "{outcome:?}");
        }
        assert!(matches!(rig.run(), PrepOutcome::HandedBack(why) if why.contains("HTTP 500")));
        assert_eq!(rig.station_calls(), 0, "an unreadable Sonar is not a finding to fix");
        // A stale analysis (the head the analysis is for) is the same Err.
        *rig.sonar.0.borrow_mut() = Err("Sonar's last analysed sha x is not the head y".into());
        assert!(!matches!(rig.run(), PrepOutcome::Ready));
    }

    #[test]
    fn sonar_is_asked_for_the_prs_head() {
        let rig = Rig::new();
        assert_eq!(rig.run(), PrepOutcome::Ready);
        assert_eq!(*rig.sonar.1.borrow(), vec![(7, rig.world.head.clone())]);
    }

    #[test]
    fn three_fix_rounds_then_a_hand_back_with_what_is_wrong() {
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.pr.set_lines(vec![line("pass", "CI", 5), line("pass", "SonarCloud analysis", 5)]);
        for round in 1..=MAX_FIX_ROUNDS {
            rig.station.answers.borrow_mut().push(fixed());
            let outcome = rig.run();
            assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("pushed")), "round {round}: {outcome:?}");
        }
        assert_eq!(rig.station_calls(), 3);
        assert_eq!(*rig.pusher.calls.borrow(), vec![None, None, None], "a fix is pushed plainly");
        let text = handed_back(rig.run());
        assert!(text.contains("3 rounds") && text.contains("1 Sonar issue") && text.contains("rust:S3776") && text.contains("src/a.rs"), "{text}");
        assert_eq!(rig.station_calls(), 3, "no fourth round");
    }

    #[test]
    fn the_station_is_given_the_pr_the_base_the_head_and_the_failing_text() {
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(fixed());
        rig.run();
        let given = rig.station.givens.borrow()[0].clone();
        for want in ["## Given", "Mode: kiln", "PR: #7", "Base: main", &format!("Head: {}", rig.world.head), "Flow: docs", "rust:S3776", "too complex"] {
            assert!(given.contains(want), "{want} in {given}");
        }
        assert_eq!(*rig.importer.calls.borrow(), vec![(Flow::Docs, rig.world.head.clone())]);
        assert_eq!(*rig.importer.modes.borrow(), vec![(Mode::Docs, String::new(), None)]);
        assert_eq!(*rig.checks.1.borrow(), vec![NEW_HEAD.to_string()], "the project's checks run on the imported head");
    }

    #[test]
    fn the_failing_text_is_redacted_and_cut_to_4000_characters() {
        let secret = "ghp_0123456789abcdefghijklmnopqrstuvwxyz0123";
        let text = format!("error: Authorization: Bearer abcdef0123456789 and {secret} x-api-key: hunter2hunter2\n{}", "y".repeat(10_000));
        let given = given_text(7, "main", "abc", Flow::Tests, &text, &["hunter2hunter2".to_string()]);
        assert!(!given.contains(secret) && !given.contains("abcdef0123456789") && !given.contains("hunter2"), "{given}");
        let failing = given.split("## Failing\n\n").nth(1).unwrap();
        assert!(failing.trim_end().chars().count() <= FAILING_TEXT_CHARS, "{}", failing.len());
        assert!(given.contains("Flow: tests"));
    }

    #[test]
    fn one_infrastructure_rerun_only() {
        let mut rig = Rig::new();
        rig.pr.logs.insert(9, "step failed\nThe runner has received a shutdown signal\n".into());
        rig.pr.set_lines(vec![line("fail", "Unit tests", 9), line("pass", "SonarCloud analysis", 9)]);
        let outcome = rig.run();
        assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("re-run")), "{outcome:?}");
        assert_eq!(*rig.pr.reruns.borrow(), vec![9]);
        assert_eq!(rig.store.round(SHA_WORD, KIND_RERUN).unwrap(), 1);
        // Failing the same way again: the one re-run is used.
        let text = handed_back(rig.run());
        assert!(text.contains("second") || text.contains("again") || text.contains("used"), "{text}");
        assert_eq!(*rig.pr.reruns.borrow(), vec![9], "no second re-run");
        assert_eq!(rig.station_calls(), 0, "infrastructure is not the station's");
        // A run on its second attempt is never re-run, even with the re-run unused.
        rig.store.reset_round(SHA_WORD, KIND_RERUN).unwrap();
        rig.pr.attempt = 2;
        assert!(matches!(rig.run(), PrepOutcome::HandedBack(_)));
        assert_eq!(*rig.pr.reruns.borrow(), vec![9]);
    }

    #[test]
    fn a_station_asking_for_a_rerun_gets_the_one_and_only_the_one() {
        let mut rig = Rig::new();
        // Kiln reads this log as a real failure, so it reaches the station, which says it is infrastructure.
        rig.pr.logs.insert(9, "test result: FAILED. 1 passed; 1 failed\n".into());
        rig.pr.set_lines(vec![line("fail", "Unit tests", 9), line("pass", "SonarCloud analysis", 9)]);
        let ask = || StationResult {
            answer: Ok(MergeAnswer { outcome: MergeOutcome::Rerun, commits: vec![], reason: "network timeout".into() }),
            bundle: None,
            halt: None,
        };
        rig.station.answers.borrow_mut().extend([ask(), ask()]);
        assert!(matches!(rig.run(), PrepOutcome::Waiting(why) if why.contains("re-run")));
        assert_eq!(*rig.pr.reruns.borrow(), vec![9]);
        assert!(matches!(rig.run(), PrepOutcome::HandedBack(_)));
        assert_eq!(*rig.pr.reruns.borrow(), vec![9]);
        // Nothing failed to re-run: a request with no failed run listed is a hand-back.
        rig.pr.set_lines(vec![line("pass", "CI", 5), line("pass", "SonarCloud analysis", 5)]);
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(ask());
        assert!(handed_back(rig.run()).contains("no failed run"));
    }

    #[test]
    fn a_failed_check_with_a_real_failure_goes_to_the_station_with_its_log_lines() {
        let mut rig = Rig::new();
        rig.pr.logs.insert(9, "running\ntest result: FAILED. 1 passed; 1 failed\n".into());
        rig.pr.set_lines(vec![line("fail", "Unit tests", 9), line("pass", "SonarCloud analysis", 9)]);
        rig.station.answers.borrow_mut().push(fixed());
        assert!(matches!(rig.run(), PrepOutcome::Waiting(_)));
        let given = rig.station.givens.borrow()[0].clone();
        assert!(given.contains("test result: FAILED") && given.contains("Unit tests"), "{given}");
    }

    #[test]
    fn a_code_flow_fix_is_imported_under_the_green_rules_with_an_empty_context() {
        let mut rig = Rig::new();
        rig.flow = Flow::Code;
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(fixed());
        rig.run();
        assert_eq!(*rig.importer.modes.borrow(), vec![(Mode::Green, String::new(), None)]);
    }

    /// The station's bundle: `files` committed one by one on a clone of the PR's worktree, as the bundle of what is new.
    fn station_bundle(rig: &Rig, files: &[(&str, &str)]) -> Vec<u8> {
        let station = rig._dir.path().join("station");
        git(rig._dir.path(), &["clone", "-q", rig.world.work.to_str().unwrap(), station.to_str().unwrap()]);
        identify(&station);
        for (file, content) in files {
            commit_file(&station, file, content);
        }
        let bundle = rig._dir.path().join("station.bundle");
        git(&station, &["bundle", "create", "-q", bundle.to_str().unwrap(), &format!("{}..HEAD", rig.world.head)]);
        std::fs::read(bundle).unwrap()
    }

    /// One pass like `Rig::run`, but the station's fix goes through the real import checks.
    fn run_with_real_import(rig: &Rig) -> PrepOutcome {
        let shell = RealShell { interrupted: || false };
        let git = GitHost { shell: &shell, repo: rig.world.work.clone() };
        let scratch = rig._dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let importer = BundleImporter { git: &git, limits: ImportLimits { max_bytes: 1 << 20, max_files: 500 }, scratch: &scratch };
        let env = PrepEnv {
            git: &git,
            pr: &rig.pr,
            sonar: Some(&rig.sonar),
            pusher: &rig.pusher,
            importer: &importer,
            station: &rig.station,
            checks: &rig.checks,
            store: &rig.store,
            flow: rig.flow,
            base: "main",
            secrets: &[],
            minutes_waited: 0,
        };
        prepare_pr(&env, SHA_WORD, 7)
    }

    #[test]
    fn the_merge_station_may_edit_source_but_not_tests() {
        let fix = |bundle: Vec<u8>| StationResult { bundle: Some(bundle), ..fixed() };
        // Product code: imported under the green rules, checked, then pushed plainly.
        let mut rig = Rig::new();
        rig.flow = Flow::Code;
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        let bundle = station_bundle(&rig, &[("src/lib.rs", "pub fn f() -> u8 {\n    7\n}\n")]);
        rig.station.answers.borrow_mut().push(fix(bundle));
        let outcome = run_with_real_import(&rig);
        assert!(matches!(&outcome, PrepOutcome::Waiting(why) if why.contains("was pushed")), "{outcome:?}");
        assert_ne!(rig.head(), rig.world.head, "the fix is in the worktree");
        assert_eq!((rig.checks.1.borrow().len(), rig.pusher.calls.borrow().clone()), (1, vec![None]));

        // A test, or a file that guards the tests: refused, so nothing is imported, checked or pushed.
        for path in ["crates/x/src/tests.rs", "tests/e2e/tests/a.spec.ts", "crates/x/tests/a.rs"] {
            let mut rig = Rig::new();
            rig.flow = Flow::Code;
            *rig.sonar.0.borrow_mut() = Ok(issue_report());
            let bundle = station_bundle(&rig, &[("src/lib.rs", "pub fn f() {}\n"), (path, "fn t() {}\n")]);
            rig.station.answers.borrow_mut().push(fix(bundle));
            let text = handed_back(run_with_real_import(&rig));
            assert!(text.contains("refused") && text.contains("test file") && text.contains(path), "{path}: {text}");
            assert_eq!(rig.head(), rig.world.head, "{path}: nothing was imported");
            assert!(rig.checks.1.borrow().is_empty() && rig.pusher.calls.borrow().is_empty(), "{path}");
        }
    }

    #[test]
    fn a_tests_flow_fix_that_needs_product_code_is_a_stop() {
        // The import refuses it (a guarded path or one the flow bars): nothing imported, checked or pushed.
        let mut rig = Rig::new();
        rig.flow = Flow::Tests;
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(fixed());
        *rig.importer.result.borrow_mut() = Err(ImportRefusal(vec![".github/workflows/ci.yml: a guarded path".into()]));
        let text = handed_back(rig.run());
        assert!(text.contains("refused") && text.contains("guarded path") && text.contains("nothing was imported or pushed"), "{text}");
        assert_eq!(*rig.importer.calls.borrow(), vec![(Flow::Tests, rig.world.head.clone())], "the tests flow's rules judge it");
        assert_eq!(*rig.importer.modes.borrow(), vec![(Mode::Tests, String::new(), None)]);
        assert!(rig.checks.1.borrow().is_empty() && rig.pusher.calls.borrow().is_empty());

        // The import takes it (product code in an ordinary file) and the tests gate refuses it: not pushed.
        let mut rig = Rig::new();
        rig.flow = Flow::Tests;
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(fixed());
        *rig.checks.0.borrow_mut() = CheckState::Failed("gate tests: crates/x/src/lib.rs changes more than tests".into());
        let text = handed_back(rig.run());
        assert!(text.contains("fails the project's checks") && text.contains("more than tests"), "{text}");
        assert!(rig.pusher.calls.borrow().is_empty());

        // The station says stop itself.
        rig.station.answers.borrow_mut().push(StationResult {
            answer: Ok(MergeAnswer {
                outcome: MergeOutcome::Stop,
                commits: vec![],
                reason: "the fix is in product code, which a tests PR may not change".into(),
            }),
            bundle: None,
            halt: None,
        });
        let text = handed_back(rig.run());
        assert!(text.contains("product code"), "{text}");
    }

    #[test]
    fn a_fix_pending_its_checks_resumes_from_the_checks_and_pushes_plainly_once_they_pass() {
        let rig = Rig::new();
        // The worktree is ahead of the PR by an imported fix.
        let fix = commit_file(&rig.world.work, "src/b.rs", "pub fn b() {}\n");
        *rig.checks.0.borrow_mut() = CheckState::Running;
        assert!(matches!(rig.run(), PrepOutcome::Waiting(why) if why.contains("checks run")));
        assert!(rig.pusher.calls.borrow().is_empty());
        *rig.checks.0.borrow_mut() = CheckState::Passed;
        assert!(matches!(rig.run(), PrepOutcome::Waiting(why) if why.contains("pushed")));
        assert_eq!(*rig.pusher.calls.borrow(), vec![None]);
        assert_eq!(*rig.checks.1.borrow(), vec![fix.clone(), fix]);
        assert_eq!(rig.station_calls(), 0);
    }

    /// Checks that pass, and move the worktree's HEAD while they run.
    struct MovingChecks(std::path::PathBuf);

    impl ProjectChecks for MovingChecks {
        fn run(&self, _: &str, _: &str) -> CheckState {
            commit_file(&self.0, "src/c.rs", "pub fn c() {}\n");
            CheckState::Passed
        }
    }

    #[test]
    fn a_head_that_moved_while_the_checks_ran_is_not_pushed() {
        let rig = Rig::new();
        commit_file(&rig.world.work, "src/b.rs", "pub fn b() {}\n");
        let checks = MovingChecks(rig.world.work.clone());
        let shell = RealShell { interrupted: || false };
        let git = GitHost { shell: &shell, repo: rig.world.work.clone() };
        let env = PrepEnv {
            git: &git,
            pr: &rig.pr,
            sonar: Some(&rig.sonar),
            pusher: &rig.pusher,
            importer: &rig.importer,
            station: &rig.station,
            checks: &checks,
            store: &rig.store,
            flow: rig.flow,
            base: "main",
            secrets: &[],
            minutes_waited: 0,
        };
        let text = handed_back(prepare_pr(&env, SHA_WORD, 7));
        assert!(text.contains("moved while") && text.contains("not pushed"), "{text}");
        assert!(rig.pusher.calls.borrow().is_empty(), "nothing is pushed for a head the checks did not judge");
    }

    #[test]
    fn a_worktree_that_is_not_the_prs_head_is_a_hand_back_and_nothing_is_touched() {
        let rig = Rig::new();
        // Somebody else pushed to the PR's branch.
        git(&rig.world.other, &["fetch", "-q", "origin"]);
        git(&rig.world.other, &["checkout", "-q", "-b", "clm-7-x", "origin/clm-7-x"]);
        let theirs = commit_file(&rig.world.other, "src/b.rs", "b\n");
        git(&rig.world.other, &["push", "-q", "origin", "clm-7-x"]);
        rig.pr.state.borrow_mut().head = theirs;
        let text = handed_back(rig.run());
        assert!(text.contains("they differ"), "{text}");
        assert_eq!(rig.head(), rig.world.head, "nothing is touched");
        for (state, draft, base) in [("CLOSED", false, "main"), ("OPEN", true, "main"), ("OPEN", false, "other")] {
            let rig = Rig::new();
            *rig.pr.state.borrow_mut() =
                PrState { state: state.into(), is_draft: draft, base: base.into(), head: rig.world.head.clone(), merge_state: "CLEAN".into() };
            assert!(matches!(rig.run(), PrepOutcome::HandedBack(_)), "{state} {draft} {base}");
        }
    }

    #[test]
    fn ready_needs_clean_and_green_and_no_findings() {
        // Everything good.
        assert_eq!(Rig::new().run(), PrepOutcome::Ready);

        // Not CLEAN.
        for (merge_state, waits) in [("BEHIND", true), ("UNKNOWN", true), ("BLOCKED", false), ("DIRTY", false), ("UNSTABLE", false), ("HAS_HOOKS", false)] {
            let rig = Rig::new();
            rig.pr.state.borrow_mut().merge_state = merge_state.into();
            let outcome = rig.run();
            assert_ne!(outcome, PrepOutcome::Ready, "{merge_state}");
            assert_eq!(matches!(outcome, PrepOutcome::Waiting(_)), waits, "{merge_state}: {outcome:?}");
        }

        // A check that is not green, pending, or not listed.
        for lines in [
            vec![line("fail", "CI", 5), line("pass", "SonarCloud analysis", 5)],
            vec![line("cancel", "CI", 5), line("pass", "SonarCloud analysis", 5)],
            vec![line("pending", "CI", 5), line("pass", "SonarCloud analysis", 5)],
            vec![line("pass", "CI", 5)],
            vec![],
        ] {
            let rig = Rig::new();
            rig.pr.set_lines(lines.clone());
            assert_ne!(rig.run(), PrepOutcome::Ready, "{lines:?}");
        }
        // Skipped checks are fine.
        let rig = Rig::new();
        rig.pr.set_lines(vec![line("pass", "CI", 5), line("pass", "SonarCloud analysis", 5), line("skipping", "Deploy", 5)]);
        assert_eq!(rig.run(), PrepOutcome::Ready);

        // Findings: an issue goes to the station, a hotspot to a person, a failed gate to the station.
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        rig.station.answers.borrow_mut().push(fixed());
        assert!(matches!(rig.run(), PrepOutcome::Waiting(_)));
        assert_eq!(rig.station_calls(), 1);

        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(SonarReport { hotspots_to_review: 2, ..clean() });
        let text = handed_back(rig.run());
        assert!(text.contains("2 security hotspot"), "{text}");
        assert_eq!(rig.station_calls(), 0);

        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(SonarReport { gate_ok: false, gate_conditions: vec!["new_coverage is 61.0 (threshold LT 80)".into()], ..clean() });
        rig.station.answers.borrow_mut().push(fixed());
        assert!(matches!(rig.run(), PrepOutcome::Waiting(_)));
        assert!(rig.station.givens.borrow()[0].contains("new_coverage"));
    }

    #[test]
    fn a_documentation_only_pr_needs_no_sonar() {
        let mut rig = Rig::new();
        rig.pr.changed = vec!["docs/a.md".into()];
        rig.pr.set_lines(vec![]);
        *rig.pr.stderr.borrow_mut() = "no checks reported on the 'x' branch".into();
        *rig.sonar.0.borrow_mut() = Err("must not be read".into());
        assert_eq!(rig.run(), PrepOutcome::Ready);
        assert!(rig.sonar.1.borrow().is_empty());
    }

    #[test]
    fn a_station_that_was_stopped_or_interrupted_is_neither_a_hand_back_nor_imported() {
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        let stop = Stop { phrase: "Claude Login failed", detail: "not signed in".into() };
        rig.station.answers.borrow_mut().push(StationResult { answer: Err("not signed in".into()), bundle: None, halt: Some(Halt::Stop(stop.clone())) });
        assert_eq!(rig.run(), PrepOutcome::Stopped(stop));
        rig.station.answers.borrow_mut().push(StationResult { answer: Err("interrupted".into()), bundle: Some(vec![1]), halt: Some(Halt::Interrupted) });
        assert_eq!(rig.run(), PrepOutcome::Interrupted);
        assert!(rig.pusher.calls.borrow().is_empty() && rig.importer.calls.borrow().is_empty());
    }

    #[test]
    fn a_station_that_gives_no_answer_or_a_fix_without_commits_is_a_hand_back() {
        let rig = Rig::new();
        *rig.sonar.0.borrow_mut() = Ok(issue_report());
        assert!(handed_back(rig.run()).contains("no usable answer"));
        rig.station.answers.borrow_mut().push(StationResult { answer: fixed().answer, bundle: None, halt: None });
        assert!(handed_back(rig.run()).contains("no commits"));
        rig.station.answers.borrow_mut().push(fixed());
        *rig.importer.result.borrow_mut() = Ok(Imported { head: rig.world.head.clone(), commits: vec![] });
        assert!(handed_back(rig.run()).contains("changes nothing"));
        assert!(rig.pusher.calls.borrow().is_empty());
    }
}
