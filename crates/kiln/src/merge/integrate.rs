//! The integration run (`.claude/agents/integrate.md` steps 1 to 9): the batch built on an
//! `integration/<stamp>` branch in its own worktree (1 to 4), tested, pushed and opened as one
//! pull request (5), waited on (6) and merged (7 to 9). The runbook's argv, messages and words are
//! the contract; every command that changes anything goes through the `Shell`, and every read of
//! GitHub through `IGh`, so that the tests see each argument list.

use std::path::{Path, PathBuf};
use std::time::Duration;

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use kiln_core::approval::{Approval, Review, Wait, approval, changes_requested};
use kiln_core::ci::{
    CiState, FailedCheck, classify_failed_log, failed_test_names, judge_ci, local_failure,
    may_rerun, only_ci_summary_failed, required_checks, run_id_of,
};
use kiln_core::claude::redact;
use kiln_core::gates::{CheckLine, Level, LevelOutcome};
use kiln_core::merge_plan::{ApprovedPr, Dispatch, parse_batch_body};

use crate::merge::batch_cmd::{
    BatchPy, BumpOutcome, MergeOutcome, STDERR_MARK, level_word, refusal_is_whole_checkout,
};
use crate::merge::github::{PrState, RunSummary};
use crate::shared::shell::{Cmd, CmdOut, Shell};
use crate::store::{Lineage, MergeStop, Store};

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);
const CARGO_TIMEOUT: Duration = Duration::from_secs(900);
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);
/// The runbook's "wait a minute".
const MINUTE: Duration = Duration::from_secs(60);
/// The runbook's "at most five times".
const RETRIES: usize = 5;
const SHOWN: usize = 1500;
/// The runbook's cap: at most three rebuilds of a batch.
const MAX_REBUILDS: u32 = 3;
/// Git verbs this run never uses: the runbook's **Never** list. Merges go through `batch.py merge` alone.
const FORBIDDEN_VERBS: [&str; 5] = ["merge", "rebase", "cherry-pick", "revert", "--amend"];
const VERSION_FILES: [&str; 2] = ["Cargo.lock", "crates/cityloom_editor/Cargo.toml"];

/// A PR as step 9 reads it: `gh pr view --json state,headRefOid,isCrossRepository,headRefName`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBranch {
    pub state: String,
    pub head: String,
    pub cross_repo: bool,
    pub branch: String,
}

/// What step 8 reads after the merge command: `gh pr view --json state,mergeCommit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRead {
    /// `MERGED`, `OPEN`, ...
    pub state: String,
    /// `None` while the PR has no merge commit (the runbook's `null`).
    pub merge_commit: Option<String>,
}

/// The integration PR as **Resume** item 1 reads it: `gh api repos/<repo>/pulls/<B>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationPr {
    /// `user.type`: `Bot` for the GitHub App's PRs.
    pub user_type: String,
    /// `open` or `closed`.
    pub state: String,
    pub draft: bool,
    pub base: String,
    /// `head.repo.full_name`: a fork's is not the repository's.
    pub head_repo: String,
    pub head_ref: String,
    pub head_sha: String,
    /// `created_at`, seconds since the epoch: CI patience counts from it.
    pub created_at: i64,
}

/// The reads of `gh` the steps use. Failures are texts: a read that failed, was cut off or came
/// back unreadable is an `Err`, never an empty answer. The one empty `Ok` that means something is
/// `failed_log`: a log that was read and holds nothing (the runbook judges that RED).
pub trait IGh {
    /// Steps 3.1, 6.4, 7.3 and 7.4: state, draft flag, base, head and `mergeStateStatus`.
    fn pr_view(&self, pr: u64) -> Result<PrState, String>;
    fn pr_body(&self, pr: u64) -> Result<String, String>;
    /// Steps 7.3 and 7.4: every review of the PR, every page, over REST.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, String>;
    /// Step 7.4: the login of a PR's author, which no approval of its own can count.
    fn pr_author(&self, pr: u64) -> Result<String, String>;
    /// Step 6.2: the check lines and `gh`'s standard error (it says `no checks reported`). Whatever
    /// `gh`'s exit status was; an answer that is not a list of checks is an `Err`.
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String>;
    /// Step 7.1: `main`'s newest Postsubmit run.
    fn postsubmit_latest(&self) -> Result<RunSummary, String>;
    /// A failed run's log (`gh run view <run> --log-failed`). `Err` is the runbook's `log not read`.
    fn failed_log(&self, run: u64) -> Result<String, String>;
    /// `gh run view <run> --json attempt --jq .attempt`.
    fn run_attempt(&self, run: u64) -> Result<u32, String>;
    /// Step 8: the state and merge commit of the integration PR.
    fn merge_read(&self, pr: u64) -> Result<MergeRead, String>;
    /// Step 9: an included PR's state, head, whether it is from a fork, and its branch.
    fn pr_branch(&self, pr: u64) -> Result<PrBranch, String>;
    /// **Resume** item 1: the integration PR over REST (`gh api repos/<repo>/pulls/<B>`). A field
    /// that is missing or null (a deleted fork's `head.repo`), a time that does not parse or a
    /// failed or cut-off read is an `Err`, never a PR that happens to look right.
    fn integration_pr(&self, pr: u64) -> Result<IntegrationPr, String>;
}

/// Where the one infrastructure re-run per batch is remembered between passes (the store, in
/// the real run). Both are `Err` when the answer is not known: the run then does not re-run.
pub trait RerunLog {
    /// Whether the batch's re-run has been used.
    fn used(&self, pr: u64) -> Result<bool, String>;
    /// When it was marked (seconds since the epoch): CI patience restarts then. `None` when it is
    /// not used, or was marked without a time.
    fn at(&self, pr: u64) -> Result<Option<i64>, String>;
    /// Marks it used. Called before the re-run is asked for: a re-run that fails to start costs
    /// the batch its one re-run (fail closed), and one that starts is never forgotten.
    fn note(&self, pr: u64) -> Result<(), String>;
}

/// The runbook's repository, for tests that name it; the run takes it from `Env::repo`.
#[cfg_attr(not(test), expect(dead_code))] // only the tests name the repository
pub const REPO: &str = "alandovskis/cityloom";

pub struct Env<'a> {
    pub shell: &'a dyn Shell,
    pub gh: &'a dyn IGh,
    pub batch: &'a BatchPy<'a>,
    /// `<M>`
    pub main_dir: PathBuf,
    /// `<W>`
    pub worktree: PathBuf,
    /// A private directory (see `private_scratch`) for the PR bodies `batch.py level` reads, the
    /// integration PR's body and the logs. Nothing in it is at a path another user can guess.
    pub scratch: PathBuf,
    /// Seconds since the epoch, read when it is used: a step may have run for hours since the pass began, so
    /// the batch's stamp, CI patience and the times the store keeps are never from the pass's start.
    pub clock: &'a dyn Fn() -> i64,
    /// Whether Kiln was asked to stop (Ctrl-C or SIGTERM). The run asks before each command that cannot be
    /// undone (the push, `gh pr create`, `gh pr merge`) and never starts one after the signal.
    pub interrupted: &'a dyn Fn() -> bool,
    pub sleep: &'a dyn Fn(Duration),
    /// `owner/name`.
    pub repo: &'a str,
    /// The approved list of this run, read fresh just before it (step 7.4 checks the batch against it).
    pub approved: &'a [ApprovedPr],
    pub rerun: &'a dyn RerunLog,
    /// The configured limit of `just test` (`test_timeout_minutes`).
    pub test_timeout: Duration,
}

/// The integration branch's tested and pushed commit: the runbook's `<tip>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tip(pub String);

/// A batch that merged: `left_out` holds the batch's own left-out PRs and the ones step 9 added
/// (`closing failed`), `included` the PRs that read `MERGED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub pr: u64,
    /// The runbook's `<version>`, or the words `no version`.
    pub version: String,
    pub merge_sha: String,
    pub included: Vec<Included>,
    pub left_out: Vec<LeftOut>,
    /// The runbook's `State left:` lines of step 9.
    pub state_left: Vec<String>,
}

/// A batch whose tests or CI failed: merge nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Red {
    pub what: String,
    pub included: Vec<Included>,
    pub left_out: Vec<LeftOut>,
    pub state_left: String,
}

/// How a step ends. `Waiting` is new to this port: a pass is stateless, so CI that is still
/// pending ends it and the next pass resumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Merged(Merged),
    Red(Red),
    Waiting {
        pr: u64,
        tip: String,
    },
    Stopped(Stop),
    /// Throw the batch away and build it again from the new `main`, without these PRs.
    Rebuild {
        drop: Vec<LeftOut>,
    },
    /// The factory's own batch was thrown away because nothing is approved (**Nothing approved**):
    /// the runbook's report, but no failure, so no stop is recorded for it.
    ThrownAway(Stop),
    /// `run_dispatch` was given `Dispatch::No`: nothing was run, nothing is recorded.
    Idle {
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Included {
    pub pr: u64,
    pub head: String,
    pub issue: Option<String>,
    pub level: Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftReason {
    ConflictsWithBatch,
    HeadMoved,
    NoLongerApproved,
    Major,
    LevelNoneForProductCode,
    ClosingFailed,
    Refused,
}

impl LeftReason {
    /// The runbook's words, one for each reason.
    pub fn word(&self) -> &'static str {
        match self {
            LeftReason::ConflictsWithBatch => "conflicts with the batch",
            LeftReason::HeadMoved => "head moved",
            LeftReason::NoLongerApproved => "no longer approved",
            LeftReason::Major => "major",
            LeftReason::LevelNoneForProductCode => "level none for product code",
            LeftReason::ClosingFailed => "closing failed",
            LeftReason::Refused => "refused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub pr: u64,
    pub reason: LeftReason,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub stamp: String,
    pub start: String,
    pub included: Vec<Included>,
    pub left_out: Vec<LeftOut>,
    /// `None` is the runbook's `no version`.
    pub version: Option<String>,
}

/// A STOP: the report's `Stopped at:`, `Why:` and `State left:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub step: String,
    pub why: String,
    pub state_left: String,
}

/// Whether the working tree holds only a version change (step 4.3): `--numstat` lines that each
/// say one line added and one removed in one of the two version files (each file once), and a
/// zero-context diff whose changed lines are all `version = "` lines.
pub fn version_diff_ok(numstat: &str, diff: &str) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    for line in numstat.lines() {
        let Some(file) = line.strip_prefix("1\t1\t") else {
            return false;
        };
        if !VERSION_FILES.contains(&file) || seen.contains(&file) {
            return false;
        }
        seen.push(file);
    }
    diff.lines()
        .filter(|l| {
            (l.starts_with('-') || l.starts_with('+'))
                && !l.starts_with("--- ")
                && !l.starts_with("+++ ")
        })
        .all(|l| l.starts_with("-version = \"") || l.starts_with("+version = \""))
}

/// `yyyymmdd-hhmm`, UTC.
fn stamp_of(secs: i64) -> String {
    let t = crate::shadow::status::utc_time(secs);
    format!(
        "{}{}{}-{}{}",
        &t[0..4],
        &t[5..7],
        &t[8..10],
        &t[11..13],
        &t[14..16]
    )
}

/// Hides the credentials of a URL (`scheme://user:password@host`), which a failed `just db` or a
/// test log may print.
pub(crate) fn scrub_urls(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(i) => {
                out.push_str("***");
                rest = &tail[i..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

fn shown(text: &str) -> String {
    scrub_urls(&redact(text.trim(), &[]))
        .chars()
        .take(SHOWN)
        .collect()
}

impl Env<'_> {
    /// The time now.
    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Whether Kiln was asked to stop.
    fn signalled(&self) -> bool {
        (self.interrupted)()
    }

    fn git(&self, dir: &Path, args: &[&str], timeout: Duration) -> CmdOut {
        if let Some(bad) = args.iter().find(|a| FORBIDDEN_VERBS.contains(a)) {
            return CmdOut {
                stdout: String::new(),
                stderr: format!("kiln never runs git {bad}"),
                status: None,
            };
        }
        let dir = dir.to_string_lossy();
        let mut argv = vec!["-C", dir.as_ref()];
        argv.extend_from_slice(args);
        self.shell.run(&Cmd::new("git", &argv, timeout))
    }

    /// `git`, as a command a signal does not cut in half (a push).
    fn git_shielded(&self, dir: &Path, args: &[&str], timeout: Duration) -> CmdOut {
        if let Some(bad) = args.iter().find(|a| FORBIDDEN_VERBS.contains(a)) {
            return CmdOut {
                stdout: String::new(),
                stderr: format!("kiln never runs git {bad}"),
                status: None,
            };
        }
        let dir = dir.to_string_lossy();
        let mut argv = vec!["-C", dir.as_ref()];
        argv.extend_from_slice(args);
        let mut cmd = Cmd::new("git", &argv, timeout);
        cmd.shielded = true;
        self.shell.run(&cmd)
    }

    /// Standard output of a git command that must exit 0.
    fn git_ok(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        let out = self.git(dir, args, GIT_TIMEOUT);
        match out.status {
            Some(0) => Ok(out.stdout),
            status => Err(format!(
                "git {} failed (status {status:?}): {}",
                args.join(" "),
                shown(&out.stderr)
            )),
        }
    }

    /// Step 1.3 and 2.2: fetch `origin` in the main checkout, retrying a lock error after a minute, at most five times.
    fn fetch_origin(&self) -> Result<(), String> {
        for attempt in 0..=RETRIES {
            let out = self.git(&self.main_dir, &["fetch", "-q", "origin"], FETCH_TIMEOUT);
            if out.status == Some(0) {
                return Ok(());
            }
            let lock = out.stderr.contains("cannot lock ref") || out.stderr.contains("index.lock");
            if !lock || attempt == RETRIES {
                return Err(format!(
                    "git fetch -q origin failed (status {:?}): {}",
                    out.status,
                    shown(&out.stderr)
                ));
            }
            (self.sleep)(MINUTE);
        }
        unreachable!("the loop returns")
    }
}

struct Run<'e, 'a> {
    env: &'e Env<'a>,
    stamp: String,
}

impl Run<'_, '_> {
    fn w(&self) -> &Path {
        &self.env.worktree
    }

    fn stop(&self, step: &str, why: impl Into<String>) -> Stop {
        Stop {
            step: step.to_string(),
            why: why.into(),
            state_left: format!(
                "the worktree {} and the branch integration/{} are as they are; nothing was pushed",
                self.w().display(),
                self.stamp
            ),
        }
    }

    /// `git -C <W> rev-parse --abbrev-ref HEAD` must print this run's branch.
    fn own_branch(&self, step: &str) -> Result<(), Stop> {
        let branch = self
            .env
            .git_ok(self.w(), &["rev-parse", "--abbrev-ref", "HEAD"])
            .map_err(|e| self.stop(step, e))?;
        let want = format!("integration/{}", self.stamp);
        if branch.trim() == want {
            Ok(())
        } else {
            Err(self.stop(
                step,
                format!(
                    "the worktree is on `{}`, not `{want}`: another run has taken it",
                    branch.trim()
                ),
            ))
        }
    }

    /// A refusal of `batch.py` (`REFUSED <why>`): about the whole checkout (a STOP) or about this one PR (`Ok`).
    fn refusal(&self, step: &str, why: &str, detail: &str) -> Result<(), Stop> {
        if refusal_is_whole_checkout(why) {
            return Err(self.stop(
                step,
                format!("batch.py refused the whole checkout: {detail}"),
            ));
        }
        let status = self
            .env
            .git_ok(
                self.w(),
                &["status", "--porcelain", "--untracked-files=normal"],
            )
            .map_err(|e| self.stop(step, e))?;
        if !status.trim().is_empty() {
            return Err(self.stop(
                step,
                format!(
                    "after a refusal, git status of the worktree prints: {}",
                    shown(&status)
                ),
            ));
        }
        self.own_branch(step)
    }

    /// Whether an unreadable level answer is `exit 2: REFUSED <why>`: the `why`.
    fn refused_why(message: &str) -> Option<&str> {
        message
            .split(STDERR_MARK)
            .next()
            .and_then(|m| m.strip_prefix("exit 2: REFUSED "))
    }

    fn none_left(&self, left_out: &[LeftOut]) -> Stop {
        let mut state = Vec::new();
        for args in [
            vec![
                "worktree",
                "remove",
                "--force",
                &*self.w().to_string_lossy(),
            ],
            vec!["branch", "-D", &format!("integration/{}", self.stamp)],
        ] {
            if let Err(e) = self.env.git_ok(&self.env.main_dir, &args) {
                state.push(e);
            }
        }
        let left: Vec<String> = left_out
            .iter()
            .map(|l| format!("#{} {}", l.pr, l.reason.word()))
            .collect();
        Stop {
            step: "step 3, no PR left".to_string(),
            why: format!("every PR of the batch was left out ({})", left.join(", ")),
            state_left: if state.is_empty() {
                "the integration worktree and its branch were removed; there is no integration PR and nothing was pushed".to_string()
            } else {
                format!(
                    "removal of the worktree and branch failed: {}",
                    state.join("; ")
                )
            },
        }
    }
}

/// Step 2.1: a worktree left behind is removed, when it holds `HEAD` or an `integration/` branch.
fn clear_stale_worktree(env: &Env) -> Result<(), String> {
    let (m, w) = (&env.main_dir, &env.worktree);
    let listed = env.git_ok(m, &["worktree", "list", "--porcelain"])?;
    if listed
        .lines()
        .any(|l| l == format!("worktree {}", w.display()))
    {
        let at = env.git_ok(w, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        let at = at.trim();
        if at != "HEAD" && !at.starts_with("integration/") {
            return Err(format!(
                "the worktree {} holds `{at}`, which is not an integration branch",
                w.display()
            ));
        }
        env.git_ok(m, &["worktree", "remove", "--force", &w.to_string_lossy()])?;
    }
    Ok(())
}

/// Steps 4.1 to 4.4: the version raised once from `start` by `levels`, in the files the runbook
/// names, and committed. `Ok(None)` is the runbook's `no version`. The branch check of 4.1 is the
/// caller's; an `Err` is the step that stopped and why.
fn raise_version(
    env: &Env,
    w: &Path,
    start: &str,
    levels: &[Level],
) -> Result<Option<String>, (&'static str, String)> {
    let printed = match env.batch.bump(w, start, levels) {
        BumpOutcome::Version(v) => v,
        BumpOutcome::Unreadable(message) => {
            return Err((
                "step 4.1",
                format!("batch.py bump was not readable: {message}"),
            ));
        }
    };
    let version = levels.iter().any(|l| *l != Level::None).then_some(printed);
    let mut update = Cmd::new(
        "cargo",
        &["update", "-q", "-p", "cityloom_editor"],
        CARGO_TIMEOUT,
    );
    update.env_remove = no_secrets();
    update.cwd = Some(w.to_path_buf());
    let done = env.shell.run(&update);
    if done.status != Some(0) {
        return Err((
            "step 4.2",
            format!(
                "cargo update failed (status {:?}): {}",
                done.status,
                shown(&done.stderr)
            ),
        ));
    }
    let numstat = env
        .git_ok(w, &["diff", "--numstat"])
        .map_err(|e| ("step 4.3", e))?;
    let diff = env
        .git_ok(w, &["diff", "-U0"])
        .map_err(|e| ("step 4.3", e))?;
    if !version_diff_ok(&numstat, &diff) {
        return Err((
            "step 4.3",
            format!(
                "the working tree holds more than a version change: {}",
                shown(&numstat)
            ),
        ));
    }
    if !numstat.trim().is_empty() {
        let Some(version) = &version else {
            return Err((
                "step 4.4",
                format!(
                    "the version files changed ({}) but every level is none: no version",
                    shown(&numstat)
                ),
            ));
        };
        let message = format!("Raise the version to {version}");
        env.git_ok(
            w,
            &[
                "commit",
                "-q",
                "-m",
                &message,
                "--",
                VERSION_FILES[0],
                VERSION_FILES[1],
            ],
        )
        .map_err(|e| ("step 4.4", e))?;
    }
    Ok(version)
}

/// Steps 1 to 4 of the runbook: the batch merged onto `integration/<stamp>` in the worktree, with
/// its one version commit. Any STOP of the runbook is an `Err`.
pub fn build_batch(env: &Env, approved: &[ApprovedPr]) -> Result<Batch, Stop> {
    // Step 1 changes nothing; step 2 may have removed a stale worktree and made no branch.
    let early = |step: &str, why: String| Stop {
        step: step.to_string(),
        why,
        state_left: if step == "step 1" {
            "nothing was changed".to_string()
        } else {
            format!(
                "the worktree {} is as it is (a stale one may have been removed); no integration branch was made and nothing was pushed",
                env.worktree.display()
            )
        },
    };
    let m = &env.main_dir;

    // 1. Before anything.
    let branch = env
        .git_ok(m, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map_err(|e| early("step 1", e))?;
    if branch.trim() != "main" {
        return Err(early(
            "step 1",
            format!("the main checkout is on `{}`, not `main`", branch.trim()),
        ));
    }
    let script = m.join(".claude/factory/batch.py");
    let found = env.shell.run(&Cmd::new(
        "test",
        &["-f", &script.to_string_lossy()],
        GIT_TIMEOUT,
    ));
    if found.status != Some(0) {
        return Err(early(
            "step 1",
            format!("{} is not found", script.display()),
        ));
    }
    env.fetch_origin().map_err(|e| early("step 1", e))?;
    if approved.is_empty() {
        return Err(early("step 1", "no PR is on the approved list".to_string()));
    }
    let mut prs = approved.to_vec();
    prs.sort_by_key(|p| p.number);
    if let Some(bad) = prs.iter().find(|p| {
        p.head.len() != 40
            || !p
                .head
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(early(
            "step 1",
            format!(
                "PR #{} has no full head (40 lowercase hex characters): {:?}",
                bad.number, bad.head
            ),
        ));
    }
    if prs.windows(2).any(|w| w[0].number == w[1].number) {
        return Err(early(
            "step 1",
            "a PR is on the approved list twice".to_string(),
        ));
    }

    // 2. The integration branch.
    let w = &env.worktree;
    clear_stale_worktree(env).map_err(|e| early("step 2.1", e))?;
    let mut stamp = String::new();
    let mut added = false;
    for attempt in 0..=RETRIES {
        if attempt > 0 {
            (env.sleep)(MINUTE);
        }
        env.fetch_origin().map_err(|e| early("step 2.2", e))?;
        stamp = stamp_of(env.now() + (attempt as i64) * MINUTE.as_secs() as i64);
        let out = env.git(
            m,
            &[
                "worktree",
                "add",
                &w.to_string_lossy(),
                "-b",
                &format!("integration/{stamp}"),
                "origin/main",
            ],
            GIT_TIMEOUT,
        );
        match out.status {
            Some(0) => {
                added = true;
                break;
            }
            _ if out.stderr.contains("a branch named")
                && out.stderr.contains("already exists")
                && attempt < RETRIES => {}
            status => {
                return Err(early(
                    "step 2.3",
                    format!(
                        "git worktree add failed (status {status:?}): {}",
                        shown(&out.stderr)
                    ),
                ));
            }
        }
    }
    if !added {
        return Err(early(
            "step 2.3",
            "the branch already exists after five waits".to_string(),
        ));
    }
    // From here the worktree and the branch exist: every stop names them.
    let run = Run {
        env,
        stamp: stamp.clone(),
    };
    let start = env
        .git_ok(w, &["rev-parse", "HEAD"])
        .map_err(|e| run.stop("step 2.4", e))?
        .trim()
        .to_string();

    // 3. Merge each PR.
    let mut included: Vec<Included> = Vec::new();
    let mut left_out: Vec<LeftOut> = Vec::new();
    // Every sha a left-out PR may have brought into the branch: its approved head, and what Look printed.
    let mut left_shas: Vec<(u64, Vec<String>)> = Vec::new();
    for pr in &prs {
        let n = pr.number;
        let leave = |left_out: &mut Vec<LeftOut>,
                     left_shas: &mut Vec<(u64, Vec<String>)>,
                     reason,
                     output: String,
                     shas: Vec<String>| {
            left_out.push(LeftOut {
                pr: n,
                reason,
                output,
            });
            left_shas.push((n, shas));
        };
        // 3.1 Look.
        let view = env
            .gh
            .pr_view(n)
            .map_err(|e| run.stop("step 3.1", format!("gh pr view #{n}: {}", shown(&e))))?;
        let looked = format!(
            "{} {} {} {}",
            view.state, view.is_draft, view.base, view.head
        );
        if view.state != "OPEN" || view.is_draft || view.base != "main" {
            leave(
                &mut left_out,
                &mut left_shas,
                LeftReason::NoLongerApproved,
                looked,
                vec![pr.head.clone()],
            );
            continue;
        }
        if view.head != pr.head {
            leave(
                &mut left_out,
                &mut left_shas,
                LeftReason::HeadMoved,
                looked,
                vec![pr.head.clone(), view.head.clone()],
            );
            continue;
        }
        // 3.2 Fetch.
        let pulled = env.git(
            w,
            &["fetch", "-q", "origin", &format!("refs/pull/{n}/head")],
            FETCH_TIMEOUT,
        );
        if pulled.status != Some(0) {
            return Err(run.stop(
                "step 3.2",
                format!(
                    "git fetch of PR #{n} failed (status {:?}): {}",
                    pulled.status,
                    shown(&pulled.stderr)
                ),
            ));
        }
        // 3.3 Level.
        let body = env.gh.pr_body(n).map_err(|e| {
            run.stop(
                "step 3.3",
                format!("body not read: gh pr view #{n}: {}", shown(&e)),
            )
        })?;
        let body_file = env.scratch.join(format!("kiln-body-{n}.md"));
        std::fs::write(&body_file, body).map_err(|e| {
            run.stop(
                "step 3.3",
                format!(
                    "body not read: {} cannot be written: {e}",
                    body_file.display()
                ),
            )
        })?;
        let level = env.batch.level(w, &start, &pr.head, &body_file);
        let _ = std::fs::remove_file(&body_file);
        let level = match level {
            LevelOutcome::Level(level) => level,
            LevelOutcome::Major => {
                leave(
                    &mut left_out,
                    &mut left_shas,
                    LeftReason::Major,
                    "major".to_string(),
                    vec![pr.head.clone()],
                );
                continue;
            }
            LevelOutcome::NoneForProductCode => {
                leave(
                    &mut left_out,
                    &mut left_shas,
                    LeftReason::LevelNoneForProductCode,
                    "the release level is none for product code".to_string(),
                    vec![pr.head.clone()],
                );
                continue;
            }
            LevelOutcome::Refused(text) => {
                leave(
                    &mut left_out,
                    &mut left_shas,
                    LeftReason::Refused,
                    text,
                    vec![pr.head.clone()],
                );
                continue;
            }
            LevelOutcome::Unreadable(message) => match Run::refused_why(&message) {
                Some(why) => {
                    run.refusal("step 3.3", why, &message)?;
                    leave(
                        &mut left_out,
                        &mut left_shas,
                        LeftReason::Refused,
                        format!("REFUSED {why}"),
                        vec![pr.head.clone()],
                    );
                    continue;
                }
                None => {
                    return Err(run.stop(
                        "step 3.3",
                        format!("batch.py level was not readable: {message}"),
                    ));
                }
            },
        };
        // 3.4 Merge.
        run.own_branch("step 3.4")?;
        let message = match &pr.issue {
            Some(issue) => format!("Merge #{n} ({issue})"),
            None => format!("Merge #{n}"),
        };
        match env.batch.merge(w, &pr.head, &message) {
            MergeOutcome::Merged(_) => included.push(Included {
                pr: n,
                head: pr.head.clone(),
                issue: pr.issue.clone(),
                level,
            }),
            MergeOutcome::Conflicts(paths) => {
                leave(
                    &mut left_out,
                    &mut left_shas,
                    LeftReason::ConflictsWithBatch,
                    paths.join("\n"),
                    vec![pr.head.clone()],
                );
            }
            MergeOutcome::Refused(why) => {
                run.refusal("step 3.4", &why, &format!("REFUSED {why}"))?;
                leave(
                    &mut left_out,
                    &mut left_shas,
                    LeftReason::Refused,
                    format!("REFUSED {why}"),
                    vec![pr.head.clone()],
                );
            }
            MergeOutcome::Unreadable(message) => {
                return Err(run.stop(
                    "step 3.4",
                    format!("batch.py merge was not readable: {message}"),
                ));
            }
        }
    }
    if included.is_empty() {
        return Err(run.none_left(&left_out));
    }
    // No left-out PR may be in the branch.
    for (n, shas) in &left_shas {
        for sha in shas {
            // 1 (not an ancestor) and 128 (the sha is unknown) mean "not in the branch"; anything else is unread.
            match env.git(w, &["merge-base", "--is-ancestor", sha, "HEAD"], GIT_TIMEOUT).status {
                Some(0) => {}
                Some(1) | Some(128) => continue,
                other => return Err(run.stop("step 3", format!("whether left-out PR #{n} ({sha}) is in the branch could not be read (status {other:?})"))),
            }
            let in_main = env
                .git(
                    w,
                    &["merge-base", "--is-ancestor", sha, &start],
                    GIT_TIMEOUT,
                )
                .status;
            if in_main != Some(0) {
                return Err(run.stop("step 3", format!("the commits of left-out PR #{n} ({sha}) are in the batch through another PR")));
            }
        }
    }

    // 4. One version commit.
    run.own_branch("step 4.1")?;
    let levels: Vec<Level> = included.iter().map(|i| i.level).collect();
    let version =
        raise_version(env, w, &start, &levels).map_err(|(step, why)| run.stop(step, why))?;
    let status = env
        .git_ok(w, &["status", "--porcelain", "--untracked-files=normal"])
        .map_err(|e| run.stop("step 4.5", e))?;
    if !status.trim().is_empty() {
        return Err(run.stop(
            "step 4.5",
            format!("git status of the worktree prints: {}", shown(&status)),
        ));
    }
    let script = w.join("scripts/check-version.sh");
    let script = script.to_string_lossy();
    let mut args = Vec::new();
    if version.is_none() {
        args.push("--unchanged");
    }
    args.push(start.as_str());
    let mut check = Cmd::new(&script, &args, CHECK_TIMEOUT);
    check.env_remove = no_secrets();
    check.cwd = Some(w.clone());
    let checked = env.shell.run(&check);
    if checked.status != Some(0) {
        return Err(run.stop(
            "step 4.5",
            format!(
                "scripts/check-version.sh failed (status {:?}): {} {}",
                checked.status,
                shown(&checked.stdout),
                shown(&checked.stderr)
            ),
        ));
    }
    Ok(Batch {
        stamp,
        start,
        included,
        left_out,
        version,
    })
}

// ---- Steps 5 to 9 ----------------------------------------------------------------------------

const GH_TIMEOUT: Duration = Duration::from_secs(120);
/// Step 9: at most 20 reads, 15 seconds apart, for each included PR.
const CLOSE_READS: usize = 20;
const CLOSE_WAIT: Duration = Duration::from_secs(15);
const TAIL_LINES: usize = 40;
const TAIL_CHARS: usize = 6000;
/// The branches step 9 never deletes, whatever a PR says its branch is.
const NEVER_DELETED: [&str; 2] = ["main", "factory-evidence"];

/// A new private directory under `parent` (mode 0700, a name that is not guessable), for the
/// bodies and logs of one run: nothing of the run is at a path another user can guess or share.
pub fn private_scratch(parent: &Path) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = parent.join(format!("kiln-merge-{}-{nanos}", std::process::id()));
    // `create` refuses a name that exists, so a directory someone else made is never adopted.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|e| {
            format!(
                "the scratch directory {} cannot be made: {e}",
                path.display()
            )
        })?;
    Ok(path)
}

/// Writes a file only the owner can read, never through a link.
pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// The re-run of a batch kept in the store: the lineage of `pr`, begun at `now` when it has none.
pub struct StoreRerun<'a> {
    pub store: &'a crate::store::Store,
    /// Read when the re-run is noted.
    pub clock: &'a dyn Fn() -> i64,
}

impl RerunLog for StoreRerun<'_> {
    fn used(&self, pr: u64) -> Result<bool, String> {
        let lineage = self
            .store
            .lineage_for(pr)
            .map_err(|e| format!("the lineage of #{pr} cannot be read: {e}"))?;
        Ok(lineage.is_some_and(|l| l.rerun_used))
    }
    fn at(&self, pr: u64) -> Result<Option<i64>, String> {
        let lineage = self
            .store
            .lineage_for(pr)
            .map_err(|e| format!("the lineage of #{pr} cannot be read: {e}"))?;
        Ok(lineage.and_then(|l| l.rerun_at))
    }
    fn note(&self, pr: u64) -> Result<(), String> {
        let failed =
            |e: crate::store::StoreError| format!("the re-run of #{pr} cannot be recorded: {e}");
        let now = (self.clock)();
        self.store.begin_lineage(pr, now).map_err(failed)?;
        match self.store.note_rerun(pr, now).map_err(failed)? {
            true => Ok(()),
            false => Err(format!(
                "the re-run of #{pr} cannot be recorded: it is in no lineage"
            )),
        }
    }
}

/// The last lines of a log, redacted and cut short.
fn tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let from = lines.len().saturating_sub(TAIL_LINES);
    scrub_urls(&redact(lines[from..].join("\n").trim(), &[]))
        .chars()
        .take(TAIL_CHARS)
        .collect()
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a run of steps 5 to 9 needs to say where things are.
struct Ctx<'e, 'a> {
    env: &'e Env<'a>,
    b: &'e Batch,
}

impl Ctx<'_, '_> {
    fn w(&self) -> &Path {
        &self.env.worktree
    }

    fn stop(&self, step: &str, why: impl Into<String>, state_left: String) -> Stop {
        Stop {
            step: step.to_string(),
            why: why.into(),
            state_left,
        }
    }

    /// Before the push.
    fn local_state(&self) -> String {
        format!(
            "the worktree {} and the branch integration/{} are as they are; nothing was pushed",
            self.w().display(),
            self.b.stamp
        )
    }

    /// After the push and before the PR exists.
    fn pushed_state(&self) -> String {
        format!(
            "branch integration/{} is on origin; no integration PR was opened; the worktree {} is as it is",
            self.b.stamp,
            self.w().display()
        )
    }

    /// With an open integration PR.
    fn open_state(&self, pr: u64, tip: &str) -> String {
        format!(
            "integration PR #{pr} is open at {tip}; branch integration/{} is on origin; the worktree {} is as it is",
            self.b.stamp,
            self.w().display()
        )
    }

    fn gh_cmd(&self, args: &[&str], timeout: Duration) -> Cmd {
        Cmd::new("gh", args, timeout)
    }

    /// RED with an integration PR: close it, keep its branch (no `--delete-branch`).
    fn red(&self, pr: u64, what: String) -> Progress {
        red(self.env, self.b, Some(pr), what)
    }
}

fn shown_long(text: &str) -> String {
    scrub_urls(&redact(text.trim(), &[]))
        .chars()
        .take(TAIL_CHARS)
        .collect()
}

/// Step 5.2: whether `git log --first-parent --format='%P | %s' <start>..HEAD` shows only what the
/// batch makes: merges whose second parent is an included head, and, as the newest line only, the
/// one version commit; and the oldest line starts from `<start>`.
fn branch_holds_only_the_batch(log: &str, b: &Batch) -> Result<(), String> {
    let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Err("git log shows no commit between the start and HEAD".to_string());
    }
    for (i, line) in lines.iter().enumerate() {
        let (parents, subject) = line
            .split_once(" | ")
            .ok_or_else(|| format!("a line of git log is not `<parents> | <subject>`: {line}"))?;
        let parents: Vec<&str> = parents.split_whitespace().collect();
        let version_commit = b
            .version
            .as_ref()
            .is_some_and(|v| subject == format!("Raise the version to {v}"));
        match parents.len() {
            2 if b.included.iter().any(|inc| inc.head == parents[1]) => {}
            1 if i == 0 && version_commit => {}
            _ => {
                return Err(format!(
                    "a commit of the branch is not one the batch makes: {line}"
                ));
            }
        }
    }
    let last = lines[lines.len() - 1];
    if last.split_whitespace().next() != Some(b.start.as_str()) {
        return Err(format!(
            "the oldest commit of the branch does not start from {}: {last}",
            b.start
        ));
    }
    Ok(())
}

/// The credentials of the factory that the project's own setup and test commands have no use for: they run code of
/// the batch, so none of these is in their environment.
fn no_secrets() -> Vec<String> {
    [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "ANTHROPIC_API_KEY",
        "MCP_SENTINEL_TOKEN_NAME",
    ]
    .map(str::to_string)
    .to_vec()
}

/// `export DATABASE_URL=<url>` printed by `just db`.
fn database_url(stdout: &str) -> Option<String> {
    let url = stdout
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("export DATABASE_URL="))?
        .trim();
    (!url.is_empty() && !url.contains(char::is_whitespace)).then(|| url.to_string())
}

/// Steps 5.1 to 5.6: the setup, the check of what the branch holds, the tests and the format
/// check, the split of a failure into RED (a real failure of the batch) and a STOP (a broken
/// setup), the clean-status and tip checks, and the push of the integration branch.
// The `Err` is a whole `Progress` (Red or Stopped), as the plan's interface has it.
#[allow(clippy::result_large_err)]
pub fn test_and_push(env: &Env, b: &Batch) -> Result<Tip, Progress> {
    let c = Ctx { env, b };
    let (w, m) = (&env.worktree, &env.main_dir);
    let stop = |step: &str, why: String| Progress::Stopped(c.stop(step, why, c.local_state()));
    // A signal ends the run before anything is pushed: nothing is wrong, so no stop is recorded.
    let signalled = || Progress::Idle {
        why: format!("stopped by signal, nothing merged: {}", c.local_state()),
    };

    // 5.1 The setup.
    let mut db = Cmd::new("just", &["db"], CARGO_TIMEOUT);
    db.env_remove = no_secrets();
    db.cwd = Some(m.clone());
    let db = env.shell.run(&db);
    if env.signalled() {
        return Err(signalled());
    }
    let url = match (db.status, database_url(&db.stdout)) {
        (Some(0), Some(url)) => url,
        _ => {
            return Err(stop(
                "step 5.1",
                format!(
                    "just db failed (status {:?}) or printed no DATABASE_URL: {} {}",
                    db.status,
                    shown(&db.stdout),
                    shown(&db.stderr)
                ),
            ));
        }
    };
    let mut npm = Cmd::new("npm", &["ci"], CARGO_TIMEOUT);
    npm.env_remove = no_secrets();
    npm.cwd = Some(w.join("tests/e2e"));
    let npm = env.shell.run(&npm);
    if env.signalled() {
        return Err(signalled());
    }
    if npm.status != Some(0) {
        return Err(stop(
            "step 5.1",
            format!(
                "npm ci failed (status {:?}): {}",
                npm.status,
                shown(&npm.stderr)
            ),
        ));
    }

    // 5.2 What the branch holds.
    let range = format!("{}..HEAD", b.start);
    let log = env
        .git_ok(w, &["log", "--first-parent", "--format=%P | %s", &range])
        .map_err(|e| stop("step 5.2", e))?;
    branch_holds_only_the_batch(&log, b).map_err(|e| stop("step 5.2", e))?;
    let tip = env
        .git_ok(w, &["rev-parse", "HEAD"])
        .map_err(|e| stop("step 5.2", e))?
        .trim()
        .to_string();
    if !is_full_sha(&tip) {
        return Err(stop(
            "step 5.2",
            format!("git rev-parse HEAD printed `{tip}`, not a full sha"),
        ));
    }

    // 5.3 Test, then the format check, each with the configured limit.
    let mut test = Cmd::new("just", &["test"], env.test_timeout);
    test.cwd = Some(w.clone());
    test.env_remove = no_secrets();
    test.env = vec![
        ("DATABASE_URL".to_string(), url),
        ("RUSTFLAGS".to_string(), "-D warnings".to_string()),
    ];
    let mut format = Cmd::new("just", &["format-check"], env.test_timeout);
    format.cwd = Some(w.clone());
    format.env_remove = no_secrets();
    let test_out = env.shell.run(&test);
    let format_out = env.shell.run(&format);
    // A test run that was stopped by the signal has failed nothing: it is not read as a failure.
    if env.signalled() {
        return Err(signalled());
    }
    let test_log = format!("{}{}", test_out.stdout, test_out.stderr);
    let format_log = format!("{}{}", format_out.stdout, format_out.stderr);
    // The logs are written to the private scratch directory, which the command deletes when the pass ends; the
    // report quotes the tail of what failed.
    let _ = write_private(&env.scratch.join("test.log"), &test_log);
    let _ = write_private(&env.scratch.join("format.log"), &format_log);

    // 5.4 A failure of either: RED when a log shows a real failure, a STOP otherwise.
    let mut failed = Vec::new();
    if test_out.status != Some(0) {
        failed.push("just test");
    }
    if format_out.status != Some(0) {
        failed.push("just format-check");
    }
    if !failed.is_empty() {
        return Err(match local_failure(&test_log, &format_log) {
            Some(lines) => {
                let mut what = format!("{}: {}", failed.join(" and "), lines.join("\n"));
                let names = failed_test_names(&test_log);
                if !names.is_empty() {
                    what.push_str(&format!("\nfailed tests: {}", names.join("\n")));
                }
                red(env, b, None, what)
            }
            None => {
                let mut why = String::from(
                    "a broken setup: no log shows a failing test, a compiler error or a format finding.",
                );
                if test_out.status != Some(0) {
                    why.push_str(&format!(
                        "\njust test (status {:?}), last lines:\n{}",
                        test_out.status,
                        tail(&test_log)
                    ));
                }
                if format_out.status != Some(0) {
                    why.push_str(&format!(
                        "\njust format-check (status {:?}), last lines:\n{}",
                        format_out.status,
                        tail(&format_log)
                    ));
                }
                stop("step 5.4", why)
            }
        });
    }

    // 5.5 Nothing left over, and the tip as it was.
    let status = env
        .git_ok(w, &["status", "--porcelain", "--untracked-files=normal"])
        .map_err(|e| stop("step 5.5", e))?;
    if !status.trim().is_empty() {
        return Err(stop(
            "step 5.5",
            format!("git status of the worktree prints: {}", shown(&status)),
        ));
    }
    let now = env
        .git_ok(w, &["rev-parse", "HEAD"])
        .map_err(|e| stop("step 5.5", e))?;
    if now.trim() != tip {
        return Err(stop(
            "step 5.5",
            format!("the tip was {tip} and is now {}", now.trim()),
        ));
    }

    // 5.6 Push the integration branch, and nothing else.
    if env.signalled() {
        return Err(signalled());
    }
    let target = format!("HEAD:refs/heads/integration/{}", b.stamp);
    let pushed = env.git_shielded(w, &["push", "origin", &target], FETCH_TIMEOUT);
    if pushed.status != Some(0) {
        let why = format!(
            "git push failed (status {:?}): {}",
            pushed.status,
            shown(&pushed.stderr)
        );
        // A push cut off by its time limit may have reached `origin`.
        return Err(match pushed.status {
            None => Progress::Stopped(c.stop(
                "step 5.6",
                why,
                format!("it is unknown whether branch integration/{} was pushed to origin; the worktree {} is as it is", b.stamp, w.display()),
            )),
            Some(_) => stop("step 5.6", why),
        });
    }
    Ok(Tip(tip))
}

/// The number of a pull request URL `https://github.com/<repo>/pull/<n>`, and nothing else.
pub(crate) fn pr_number_of(url: &str, repo: &str) -> Option<u64> {
    let url = url.trim();
    let n = url.strip_prefix(&format!("https://github.com/{repo}/pull/"))?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
}

/// Steps 5.7 to 5.9: the body (one line per included PR, in merge order), the title and `gh pr
/// create` as the GitHub App. The token is put in the child's environment alone.
pub fn open_pr(env: &Env, b: &Batch, _tip: &Tip) -> Result<u64, Stop> {
    let c = Ctx { env, b };
    let stop = |step: &str, why: String| c.stop(step, why, c.pushed_state());
    let body: String = b
        .included
        .iter()
        .map(|i| match &i.issue {
            Some(issue) => format!("- #{} {} {issue} {}\n", i.pr, i.head, level_word(i.level)),
            None => format!("- #{} {} {}\n", i.pr, i.head, level_word(i.level)),
        })
        .collect();
    let names: Vec<String> = b
        .included
        .iter()
        .map(|i| i.issue.clone().unwrap_or_else(|| format!("#{}", i.pr)))
        .collect();
    let title = match &b.version {
        Some(v) => format!("Release {v}: {}", names.join(", ")),
        None => format!("Release: {}", names.join(", ")),
    };
    let body_file = env.scratch.join("integration-body.md");
    write_private(&body_file, &body).map_err(|e| {
        stop(
            "step 5.7",
            format!("the body cannot be written to {}: {e}", body_file.display()),
        )
    })?;
    // A signal ends the run before the PR is made. The branch is on origin and no PR was opened: the stop says so.
    if env.signalled() {
        let _ = std::fs::remove_file(&body_file);
        return Err(c.stop(
            "step 5.9",
            "stopped by signal, nothing merged",
            format!(
                "{}; the next run looks for an open integration PR",
                c.pushed_state()
            ),
        ));
    }
    let token = env.batch.app_token().map_err(|e| {
        stop(
            "step 5.9",
            format!("no token of the App, so nothing was opened: {e}"),
        )
    });
    let created = token.map(|token| {
        let branch = format!("integration/{}", b.stamp);
        let mut create = c.gh_cmd(
            &[
                "pr",
                "create",
                "--repo",
                env.repo,
                "--base",
                "main",
                "--head",
                &branch,
                "--title",
                &title,
                "--body-file",
                &body_file.to_string_lossy(),
            ],
            GH_TIMEOUT,
        );
        create.env = vec![("GH_TOKEN".to_string(), token.expose().to_string())];
        create.secret_env = vec!["GH_TOKEN".to_string()];
        create.shielded = true;
        (env.shell.run(&create), token)
    });
    let _ = std::fs::remove_file(&body_file);
    let (out, token) = created?;
    let secret = [token.expose().to_string()];
    let said =
        |text: &str| -> String { redact(text.trim(), &secret).chars().take(SHOWN).collect() };
    match (out.status, pr_number_of(&out.stdout, env.repo)) {
        (Some(0), Some(n)) => Ok(n),
        (status, _) => Err(c.stop(
            "step 5.9",
            format!("gh pr create (status {status:?}) did not print the URL of one pull request of {}: {} {}", env.repo, said(&out.stdout), said(&out.stderr)),
            // The command may have opened the PR before it failed or was cut off: the next run finds an open one at step 1.5.
            format!(
                "branch integration/{} is on origin; it is unknown whether an integration PR was opened (the next run looks for one); the worktree {} is as it is",
                b.stamp,
                c.w().display()
            ),
        )),
    }
}

fn elapsed_minutes(env: &Env, since: i64, waited: Duration) -> u32 {
    let secs = (env.now() + waited.as_secs() as i64 - since).max(0);
    u32::try_from(secs / 60).unwrap_or(u32::MAX)
}

/// Step 6, one pass: one read of the checks (a failed or empty one is read again, a minute apart, at
/// most five times), never `--watch`. A pending check ends the pass as `Waiting`; the patience
/// of 120 minutes counts from `since` (the integration PR's `createdAt`). When CI is green and
/// the tip is `CLEAN`, step 7 to 9 follow at once (`merge_now`). `since` is the PR's `createdAt`; the
/// store's re-run time, when there is one, takes its place if later.
///
/// The caller (Task 12) must have the integration worktree `<W>` at `<tip>` before it resumes a
/// PR here (6.1 and the tests read it), and `postsubmit_latest` must be an `Err` when `main` has no
/// Postsubmit run at all (7.1 then stops: no run is not a green `main`).
pub fn wait_ci(env: &Env, b: &Batch, pr: u64, tip: &str, since: i64) -> Progress {
    let c = Ctx { env, b };
    let stop =
        |step: &str, why: String| Progress::Stopped(c.stop(step, why, c.open_state(pr, tip)));
    // 6.1 Which checks must be there.
    let files = match env.git_ok(
        c.w(),
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--name-only",
            "--no-renames",
            &b.start,
            tip,
        ],
    ) {
        Ok(out) => out.lines().map(str::to_string).collect::<Vec<_>>(),
        Err(e) => return stop("step 6.1", e),
    };
    let required = required_checks(&files);
    let rerun_used = match env.rerun.used(pr) {
        Ok(used) => used,
        Err(e) => return stop("step 6.2", e),
    };
    // The patience restarts at the re-run's start (it never starts before the PR's creation).
    let since = match env.rerun.at(pr) {
        Ok(Some(at)) => since.max(at),
        Ok(None) => since,
        Err(e) => return stop("step 6.2", e),
    };
    // 6.2 and 6.3: one read, judged; a read with no check line is read again.
    let mut waited = Duration::ZERO;
    let mut rereads = 0;
    loop {
        let (lines, stderr, failed_read) = match env.gh.check_lines(pr) {
            Ok((lines, stderr)) => (lines, stderr, None),
            Err(e) => (Vec::new(), String::new(), Some(e)),
        };
        let minutes = elapsed_minutes(env, since, waited);
        // The ten waits for a missing required check are the PR's first ten minutes.
        let missing_waits = minutes.min(kiln_core::ci::MISSING_CHECK_WAITS);
        match judge_ci(
            &lines,
            &stderr,
            &required,
            minutes,
            rerun_used,
            missing_waits,
        ) {
            CiState::ReadAgain => {
                if rereads == RETRIES {
                    let why = match failed_read {
                        Some(e) => format!(
                            "the checks of #{pr} could not be read after five tries: {}",
                            shown(&e)
                        ),
                        None => format!(
                            "no check line of #{pr} after five tries; standard error: {}",
                            shown(&stderr)
                        ),
                    };
                    return stop("step 6.2", why);
                }
                rereads += 1;
                (env.sleep)(MINUTE);
                waited += MINUTE;
            }
            CiState::Pending | CiState::NotStarted => {
                return Progress::Waiting {
                    pr,
                    tip: tip.to_string(),
                };
            }
            CiState::Stop(why) => return stop_at_ci(&c, pr, tip, &why),
            CiState::Failed(failed) => return failed_check(&c, pr, tip, &failed, rerun_used),
            CiState::Pass => break,
        }
    }
    // 6.4 The tip must be CLEAN.
    for attempt in 0..=RETRIES {
        if attempt > 0 {
            (env.sleep)(MINUTE);
        }
        match env.gh.pr_view(pr) {
            Ok(v) if v.merge_state == "CLEAN" && v.head == tip => {
                return merge_now(env, b, pr, tip);
            }
            Ok(v) if v.merge_state == "UNKNOWN" && v.head == tip => {}
            Ok(v) => {
                return stop_at_ci(
                    &c,
                    pr,
                    tip,
                    &format!(
                        "the integration PR reads {} {} instead of CLEAN {tip}",
                        v.merge_state, v.head
                    ),
                );
            }
            Err(e) => {
                return stop_at_ci(
                    &c,
                    pr,
                    tip,
                    &format!("the integration PR cannot be read: {}", shown(&e)),
                );
            }
        }
    }
    stop_at_ci(
        &c,
        pr,
        tip,
        "the integration PR still reads UNKNOWN after five re-reads",
    )
}

/// **Stop at CI**: fetch; `main` not at `<start>` means a rebuild (nothing dropped), else a STOP that
/// leaves the integration PR open.
fn stop_at_ci(c: &Ctx, pr: u64, tip: &str, why: &str) -> Progress {
    let stop =
        |why: String| Progress::Stopped(c.stop("step 6, Stop at CI", why, c.open_state(pr, tip)));
    if let Err(e) = c.env.fetch_origin() {
        return stop(format!("{why}; and main could not be fetched: {e}"));
    }
    match c.env.git_ok(&c.env.main_dir, &["rev-parse", "origin/main"]) {
        Ok(main) if main.trim() == c.b.start => stop(why.to_string()),
        Ok(_) => Progress::Rebuild { drop: Vec::new() },
        Err(e) => stop(format!("{why}; and main could not be read: {e}")),
    }
}

/// What judging the failed checks found, before anything is done about it.
enum Judged {
    /// The batch is RED, with what to say.
    Red(String),
    /// A log was not read: a STOP, never a rebuild.
    Unread(String),
    /// Every failure is an infrastructure failure: each run with the log lines that show it.
    Infra(Vec<(u64, Vec<String>)>),
}

/// **A failed check** (6.3), the judging half: every failed check is judged, and nothing is done.
fn judge_failed(env: &Env, failed: &[CheckLine]) -> Judged {
    // The check `CI` only sums up the others: its log is not read.
    let others: Vec<&CheckLine> = failed.iter().filter(|l| l.name != "CI").collect();
    if only_ci_summary_failed(failed) || others.is_empty() {
        let names: Vec<String> = failed
            .iter()
            .map(|l| format!("{} ({}): {}", l.name, l.bucket, l.link))
            .collect();
        return Judged::Red(format!(
            "the check CI sums up the others and failed: {}",
            names.join(", ")
        ));
    }
    let mut reds = Vec::new();
    let mut unread = Vec::new();
    let mut infra: Vec<(u64, Vec<String>)> = Vec::new();
    let mut judged: Vec<u64> = Vec::new();
    for line in others {
        let Some(run) = run_id_of(&line.link) else {
            reds.push(format!(
                "check {} ({}) has no run in its link: {}",
                line.name, line.bucket, line.link
            ));
            continue;
        };
        if judged.contains(&run) {
            continue;
        }
        judged.push(run);
        let log = env.gh.failed_log(run);
        match classify_failed_log(log.as_ref().ok().map(String::as_str), run) {
            FailedCheck::Red(text) => {
                reds.push(format!("check {} ({}): {text}", line.name, line.bucket))
            }
            FailedCheck::LogNotRead => unread.push(format!(
                "the log of run {run} was not read: {}",
                shown(&log.err().unwrap_or_default())
            )),
            FailedCheck::Infrastructure { run, lines } => infra.push((run, lines)),
        }
    }
    if !reds.is_empty() {
        return Judged::Red(reds.join("\n"));
    }
    if !unread.is_empty() {
        return Judged::Unread(unread.join("; "));
    }
    Judged::Infra(infra)
}

/// **A failed check** (6.3): judge, then act: RED closes the PR, a log not read is a STOP, and an
/// infrastructure failure is re-run once.
fn failed_check(c: &Ctx, pr: u64, tip: &str, failed: &[CheckLine], rerun_used: bool) -> Progress {
    match judge_failed(c.env, failed) {
        Judged::Red(what) => c.red(pr, what),
        Judged::Unread(why) => {
            Progress::Stopped(c.stop("step 6, A failed check", why, c.open_state(pr, tip)))
        }
        Judged::Infra(infra) => rerun_infra(c, pr, tip, &infra, rerun_used),
    }
}

/// The one re-run per batch of infrastructure failures: a second one is a **Stop at CI**.
fn rerun_infra(
    c: &Ctx,
    pr: u64,
    tip: &str,
    infra: &[(u64, Vec<String>)],
    rerun_used: bool,
) -> Progress {
    let env = c.env;
    let quoted: Vec<String> = infra
        .iter()
        .flat_map(|(run, lines)| lines.iter().map(move |l| format!("run {run}: {l}")))
        .collect();
    let quoted = quoted.join("\n");
    // One re-run per batch, and only of runs on their first attempt.
    let mut attempts = Vec::new();
    for (run, _) in infra {
        match env.gh.run_attempt(*run) {
            Ok(a) => attempts.push(a),
            Err(e) => {
                return stop_at_ci(
                    c,
                    pr,
                    tip,
                    &format!(
                        "the attempt of run {run} could not be read: {}\n{quoted}",
                        shown(&e)
                    ),
                );
            }
        }
    }
    if !may_rerun(rerun_used, &attempts) {
        return stop_at_ci(
            c,
            pr,
            tip,
            &format!(
                "a second infrastructure failure; the re-run of this batch is used:\n{quoted}"
            ),
        );
    }
    if let Err(e) = env.rerun.note(pr) {
        return stop_at_ci(c, pr, tip, &format!("{e}\n{quoted}"));
    }
    for (run, _) in infra {
        let out = env.shell.run(&c.gh_cmd(
            &[
                "run",
                "rerun",
                &run.to_string(),
                "--failed",
                "--repo",
                env.repo,
            ],
            GH_TIMEOUT,
        ));
        if out.status != Some(0) {
            return stop_at_ci(
                c,
                pr,
                tip,
                &format!(
                    "gh run rerun {run} was refused (status {:?}): {}",
                    out.status,
                    shown(&out.stderr)
                ),
            );
        }
    }
    for (run, _) in infra {
        let mut reads = 0;
        loop {
            match env.gh.run_attempt(*run) {
                Ok(2) => break,
                other => {
                    if reads == RETRIES {
                        return stop_at_ci(
                            c,
                            pr,
                            tip,
                            &format!(
                                "the re-run of run {run} did not start (attempt read: {other:?})"
                            ),
                        );
                    }
                    reads += 1;
                    (env.sleep)(MINUTE);
                }
            }
        }
    }
    Progress::Waiting {
        pr,
        tip: tip.to_string(),
    }
}

/// Steps 7 to 9, in order, with nothing waiting: `main`'s Postsubmit still running at 7.1 ends the pass as `Waiting`.
/// `main` moving before the merge is a `Rebuild`; a merge that happened is `Merged`, whatever
/// later read fails.
pub fn merge_now(env: &Env, b: &Batch, pr: u64, tip: &str) -> Progress {
    let c = Ctx { env, b };
    let stop =
        |step: &str, why: String| Progress::Stopped(c.stop(step, why, c.open_state(pr, tip)));
    let m = &env.main_dir;
    if b.included.is_empty() {
        return stop("step 7", "the batch includes no PR".to_string());
    }
    'again: for attempt in 0..=RETRIES {
        if attempt > 0 {
            (env.sleep)(MINUTE);
        }
        // 7.1 `main`'s last deploy. A Postsubmit still running ends the pass (the next one resumes here)
        // rather than hold the merge lock for hours; the deploy agent judges the deploy.
        let run = match env.gh.postsubmit_latest() {
            Ok(run) => run,
            Err(e) => {
                return stop(
                    "step 7.1",
                    format!(
                        "main's last Postsubmit run could not be read: {}",
                        shown(&e)
                    ),
                );
            }
        };
        if run.status != "completed" {
            return Progress::Waiting {
                pr,
                tip: tip.to_string(),
            };
        }
        if run.conclusion.as_deref() != Some("success") {
            return stop(
                "step 7.1",
                format!(
                    "main is red: its last Postsubmit run ended {} ({})",
                    run.conclusion.as_deref().unwrap_or("without a conclusion"),
                    run.url
                ),
            );
        }
        // 7.2 `main` has not moved.
        if let Err(e) = env.fetch_origin() {
            return stop("step 7.2", e);
        }
        match env.git_ok(m, &["rev-parse", "origin/main"]) {
            Ok(main) if main.trim() == b.start => {}
            Ok(_) => return Progress::Rebuild { drop: Vec::new() },
            Err(e) => return stop("step 7.2", e),
        }
        // 7.3 The integration PR.
        let view = match env.gh.pr_view(pr) {
            Ok(v) => v,
            Err(e) => return stop("step 7.3", format!("gh pr view #{pr}: {}", shown(&e))),
        };
        let looked = format!(
            "{} {} {} {} {}",
            view.state, view.is_draft, view.base, view.head, view.merge_state
        );
        let right_but_state =
            view.state == "OPEN" && !view.is_draft && view.base == "main" && view.head == tip;
        if right_but_state && view.merge_state == "UNKNOWN" {
            continue 'again;
        }
        if !(right_but_state && view.merge_state == "CLEAN") {
            return stop(
                "step 7.3",
                format!("the integration PR reads `{looked}`, not `OPEN false main {tip} CLEAN`"),
            );
        }
        match env.gh.reviews(pr) {
            Ok(reviews) => {
                let blocking = changes_requested(&reviews);
                if !blocking.is_empty() {
                    return stop(
                        "step 7.3",
                        format!(
                            "changes requested: {} {}",
                            blocking.len(),
                            blocking.join(",")
                        ),
                    );
                }
            }
            Err(e) => {
                return stop(
                    "step 7.3",
                    format!("the reviews of #{pr} could not be read: {}", shown(&e)),
                );
            }
        }
        // 7.4 Every included PR, none skipped.
        let mut dropped: Vec<LeftOut> = Vec::new();
        for inc in &b.included {
            let n = inc.pr;
            match env.approved.iter().find(|a| a.number == n) {
                None => {
                    dropped.push(LeftOut {
                        pr: n,
                        reason: LeftReason::NoLongerApproved,
                        output: "not on the approved list".to_string(),
                    });
                    continue;
                }
                Some(a) if a.head != inc.head => {
                    dropped.push(LeftOut {
                        pr: n,
                        reason: LeftReason::HeadMoved,
                        output: format!("the approved list has head {}", a.head),
                    });
                    continue;
                }
                Some(_) => {}
            }
            let v = match env.gh.pr_view(n) {
                Ok(v) => v,
                Err(e) => return stop("step 7.4", format!("gh pr view #{n}: {}", shown(&e))),
            };
            let looked = format!("{} {} {} {}", v.state, v.is_draft, v.base, v.head);
            if v.state != "OPEN" || v.is_draft || v.base != "main" {
                dropped.push(LeftOut {
                    pr: n,
                    reason: LeftReason::NoLongerApproved,
                    output: looked,
                });
                continue;
            }
            if v.head != inc.head {
                dropped.push(LeftOut {
                    pr: n,
                    reason: LeftReason::HeadMoved,
                    output: looked,
                });
                continue;
            }
            // The approval is read again here, not believed from the pass's first read: a review dismissed
            // during the waits since then leaves the PR out, so nothing merges as the person without a
            // person's approval of its head.
            let reviews = match env.gh.reviews(n) {
                Ok(reviews) => reviews,
                Err(e) => {
                    return stop(
                        "step 7.4",
                        format!("the reviews of #{n} could not be read: {}", shown(&e)),
                    );
                }
            };
            let author = match env.gh.pr_author(n) {
                Ok(author) => author,
                Err(e) => {
                    return stop(
                        "step 7.4",
                        format!("the author of #{n} could not be read: {}", shown(&e)),
                    );
                }
            };
            match approval(&reviews, &inc.head, &author) {
                Approval::Person { .. } => {}
                Approval::Waits(Wait::ChangesRequested(blocking)) => dropped.push(LeftOut {
                    pr: n,
                    reason: LeftReason::NoLongerApproved,
                    output: format!(
                        "changes requested: {} {}",
                        blocking.len(),
                        blocking.join(",")
                    ),
                }),
                Approval::Waits(Wait::NoApprovalOfThisHead) => dropped.push(LeftOut {
                    pr: n,
                    reason: LeftReason::NoLongerApproved,
                    output: "no person's approval of its head".to_string(),
                }),
            }
        }
        if !dropped.is_empty() {
            return Progress::Rebuild { drop: dropped };
        }
        return merge_and_close(&c, pr, tip);
    }
    stop(
        "step 7.3",
        "the integration PR still reads UNKNOWN after five re-reads".to_string(),
    )
}

/// Step 8, at once after 7.4, then step 9.
fn merge_and_close(c: &Ctx, pr: u64, tip: &str) -> Progress {
    let env = c.env;
    let (repo, m) = (env.repo, &env.main_dir);
    let stop =
        |step: &str, why: String| Progress::Stopped(c.stop(step, why, c.open_state(pr, tip)));
    // 8 The one command, as the person: the merge runs only if `origin/main`, fetched now, is
    // still `<start>` (the runbook's `main unmoved`).
    let fetched = env.git(m, &["fetch", "-q", "origin"], FETCH_TIMEOUT);
    if fetched.status != Some(0) {
        return stop(
            "step 8",
            format!(
                "git fetch -q origin failed (status {:?}): {}",
                fetched.status,
                shown(&fetched.stderr)
            ),
        );
    }
    match env.git_ok(m, &["rev-parse", "origin/main"]) {
        Ok(main) if main.trim() == c.b.start => {}
        Ok(_) => return Progress::Rebuild { drop: Vec::new() },
        Err(e) => return stop("step 8", e),
    }
    // A signal ends the pass here with the PR open: the next pass resumes it and merges it if it still may.
    if env.signalled() {
        return Progress::Waiting {
            pr,
            tip: tip.to_string(),
        };
    }
    let mut merge = c.gh_cmd(
        &[
            "pr",
            "merge",
            &pr.to_string(),
            "--repo",
            repo,
            "--merge",
            "--match-head-commit",
            tip,
            "--delete-branch",
        ],
        GH_TIMEOUT,
    );
    merge.env_remove = vec!["GH_TOKEN".to_string(), "GITHUB_TOKEN".to_string()];
    merge.shielded = true;
    let merged = env.shell.run(&merge);
    // Then, whether it succeeded or not.
    let read = match env.gh.merge_read(pr) {
        Ok(read) => read,
        Err(e) => {
            return Progress::Stopped(c.stop(
                "step 8",
                format!("I do not know whether it merged: gh pr merge ended with status {:?} and the PR cannot be read: {}", merged.status, shown(&e)),
                format!("it is unknown whether integration PR #{pr} merged into main (tip {tip}); branch integration/{} may be deleted", c.b.stamp),
            ));
        }
    };
    let merge_sha = match (read.state.as_str(), read.merge_commit) {
        ("MERGED", Some(sha)) if is_full_sha(&sha) => sha,
        ("OPEN", None) => {
            return stop(
                "step 8",
                format!(
                    "the merge was refused (status {:?}): {} {}",
                    merged.status,
                    shown(&merged.stdout),
                    shown(&merged.stderr)
                ),
            );
        }
        (state, commit) => {
            return Progress::Stopped(c.stop(
                "step 8",
                format!("I do not know whether it merged: the PR reads {state} {commit:?} after gh pr merge (status {:?})", merged.status),
                format!("integration PR #{pr} reads {state} with merge commit {commit:?}; branch integration/{} may be deleted", c.b.stamp),
            ));
        }
    };
    close_included(c, pr, merge_sha)
}

/// Step 9: each included PR is waited for until it reads `MERGED`, and its branch deleted only when
/// every rule holds. A PR that never reads `MERGED` is `closing failed`. The merge is reported
/// whatever fails here.
fn close_included(c: &Ctx, pr: u64, merge_sha: String) -> Progress {
    let env = c.env;
    let m = &env.main_dir;
    let mut included = Vec::new();
    let mut left_out = c.b.left_out.clone();
    let mut state_left = Vec::new();
    for inc in &c.b.included {
        let n = inc.pr;
        let mut printed = String::new();
        let mut merged: Option<PrBranch> = None;
        for _ in 0..CLOSE_READS {
            match env.gh.pr_branch(n) {
                Ok(p) => {
                    printed = format!("{} {} {} {}", p.state, p.head, p.cross_repo, p.branch);
                    let done = p.state == "MERGED";
                    if done {
                        merged = Some(p);
                        break;
                    }
                }
                Err(_) => printed.clear(),
            }
            (env.sleep)(CLOSE_WAIT);
        }
        let Some(p) = merged else {
            let output = if printed.is_empty() {
                "nothing was printed".to_string()
            } else {
                printed
            };
            left_out.push(LeftOut {
                pr: n,
                reason: LeftReason::ClosingFailed,
                output,
            });
            continue;
        };
        included.push(inc.clone());
        // A fork's branch is not ours to delete and needs no line.
        if p.cross_repo {
            continue;
        }
        let branch = p.branch.as_str();
        let name_ok = !branch.is_empty()
            && !branch.starts_with('-')
            && branch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
            && !NEVER_DELETED.contains(&branch)
            && !branch.starts_with("integration/");
        let why_not = if p.head != inc.head {
            Some(format!(
                "its head {} is not the approved head {}",
                p.head, inc.head
            ))
        } else if !name_ok {
            Some(
                "its name is not a clean branch name, or it is one this run never deletes"
                    .to_string(),
            )
        } else {
            let want = format!("refs/heads/{branch}");
            let listed = env.git(m, &["ls-remote", "origin", &want], FETCH_TIMEOUT);
            match listed.status {
                Some(0) if listed.stdout.trim().is_empty() => continue, // already gone
                Some(0) if listed.stdout.trim().starts_with(&inc.head) => {
                    let deleted =
                        env.git(m, &["push", "origin", "--delete", branch], FETCH_TIMEOUT);
                    if deleted.status == Some(0) {
                        None
                    } else {
                        Some(format!(
                            "git push --delete was refused: {}",
                            shown(&deleted.stderr)
                        ))
                    }
                }
                Some(0) => Some(format!(
                    "origin's branch is at {}, not the head {}",
                    shown(&listed.stdout),
                    inc.head
                )),
                status => Some(format!(
                    "git ls-remote failed (status {status:?}): {}",
                    shown(&listed.stderr)
                )),
            }
        };
        if let Some(why) = why_not {
            state_left.push(format!(
                "branch {} of #{n} not deleted: {why}",
                shown(branch)
            ));
        }
    }
    Progress::Merged(Merged {
        pr,
        version: c
            .b
            .version
            .clone()
            .unwrap_or_else(|| "no version".to_string()),
        merge_sha,
        included,
        left_out,
        state_left,
    })
}

// ---- Resume, rebuild and throw away (Task 11) ---------------------------------------------------

/// The integration PR a rebuild throws away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenBatch {
    pub pr: u64,
    pub stamp: String,
    pub included: Vec<Included>,
    pub left_out: Vec<LeftOut>,
}

/// What the dispatch's run keeps of the batch it is driving: for a rebuild, for the stop it records.
#[derive(Default)]
struct Track {
    open: Option<OpenBatch>,
    tip: Option<String>,
}

/// Resume, item 1: the integration PR is the factory's own, `Bot open false main <repo>
/// integration/<yyyymmdd-hhmm> <tip>`. The stamp, or what differed.
fn factory_stamp(pr: &IntegrationPr, repo: &str) -> Result<String, String> {
    let stamp = pr.head_ref.strip_prefix("integration/").filter(|s| {
        s.len() == 13
            && s.bytes().enumerate().all(|(i, b)| {
                if i == 8 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            })
    });
    match stamp {
        Some(stamp)
            if pr.user_type == "Bot"
                && pr.state == "open"
                && !pr.draft
                && pr.base == "main"
                && pr.head_repo.eq_ignore_ascii_case(repo)
                && is_full_sha(&pr.head_sha) =>
        {
            Ok(stamp.to_string())
        }
        _ => Err(format!(
            "the integration PR reads `{} {} {} {} {} {} {}`, not `Bot open false main {repo} integration/<yyyymmdd-hhmm> <tip>`",
            shown(&pr.user_type),
            shown(&pr.state),
            pr.draft,
            shown(&pr.base),
            shown(&pr.head_repo),
            shown(&pr.head_ref),
            shown(&pr.head_sha)
        )),
    }
}

fn level_of(word: &str) -> Option<Level> {
    match word {
        "none" => Some(Level::None),
        "patch" => Some(Level::Patch),
        "minor" => Some(Level::Minor),
        _ => None,
    }
}

/// Resume, item 2: the batch's included PRs, in the body's order. At least one line, each
/// `- #<N> <head> CLM-<n> <level>` or `- #<N> <head> <level>`, a lowercase 40-character head and a
/// level `none`, `patch` or `minor`; a PR twice is no batch.
fn included_of_body(body: &str) -> Result<Vec<Included>, String> {
    let mut out: Vec<Included> = Vec::new();
    for line in parse_batch_body(body)? {
        let level = level_of(&line.level).ok_or_else(|| {
            format!(
                "the level `{}` of #{} is not none, patch or minor",
                shown(&line.level),
                line.pr
            )
        })?;
        if !is_full_sha(&line.head) {
            return Err(format!(
                "the head of #{} is not 40 lowercase hex characters: {}",
                line.pr,
                shown(&line.head)
            ));
        }
        if out.iter().any(|i| i.pr == line.pr) {
            return Err(format!("#{} is in the body twice", line.pr));
        }
        out.push(Included {
            pr: line.pr,
            head: line.head,
            issue: line.issue,
            level,
        });
    }
    Ok(out)
}

/// Resume, items 7 and 8: the batch made again beside the branch and compared with it.
/// `Ok` is the version the batch raised, `None` for `no version`.
fn prove(c: &Ctx, number: u64, tip: &str, included: &[Included]) -> Result<Option<String>, Stop> {
    let env = c.env;
    let (m, w) = (&env.main_dir, c.w());
    let start = c.b.start.as_str();
    let left = format!(
        "integration PR #{number} is open at {tip}; branch integration/{} is on origin; the worktree {} was removed and made again beside it for the proof, and is left as the proof left it (a detached HEAD, perhaps with some of the merges)",
        c.b.stamp,
        w.display()
    );
    let stop = |step: &str, why: String| c.stop(&format!("Resume {step}"), why, left.clone());
    let detached = |step: &str| -> Result<(), Stop> {
        let at = env
            .git_ok(w, &["rev-parse", "--abbrev-ref", "HEAD"])
            .map_err(|e| stop(step, e))?;
        if at.trim() == "HEAD" {
            Ok(())
        } else {
            Err(stop(
                step,
                format!(
                    "the worktree is on `{}`, not a detached HEAD: another run has taken it",
                    at.trim()
                ),
            ))
        }
    };
    // 7. Make it again beside it.
    clear_stale_worktree(env).map_err(|e| stop("item 7", e))?;
    let added = env.git(
        m,
        &["worktree", "add", "--detach", &w.to_string_lossy(), start],
        GIT_TIMEOUT,
    );
    if added.status != Some(0) {
        return Err(stop(
            "item 7",
            format!(
                "git worktree add failed (status {:?}): {}",
                added.status,
                shown(&added.stderr)
            ),
        ));
    }
    for inc in included {
        let n = inc.pr;
        let pulled = env.git(
            w,
            &["fetch", "-q", "origin", &format!("refs/pull/{n}/head")],
            FETCH_TIMEOUT,
        );
        if pulled.status != Some(0) {
            return Err(stop(
                "item 7",
                format!(
                    "git fetch of PR #{n} failed (status {:?}): {}",
                    pulled.status,
                    shown(&pulled.stderr)
                ),
            ));
        }
        detached("item 7")?;
        let message = match &inc.issue {
            Some(issue) => format!("Merge #{n} ({issue})"),
            None => format!("Merge #{n}"),
        };
        match env.batch.merge(w, &inc.head, &message) {
            MergeOutcome::Merged(_) => {}
            MergeOutcome::Conflicts(paths) => {
                return Err(stop(
                    "item 7",
                    format!(
                        "making the batch again, #{n} conflicts: {}",
                        shown(&paths.join(", "))
                    ),
                ));
            }
            MergeOutcome::Refused(why) => {
                return Err(stop(
                    "item 7",
                    format!(
                        "making the batch again, #{n} was refused: REFUSED {}",
                        shown(&why)
                    ),
                ));
            }
            MergeOutcome::Unreadable(message) => {
                return Err(stop(
                    "item 7",
                    format!(
                        "batch.py merge of #{n} was not readable: {}",
                        shown(&message)
                    ),
                ));
            }
        }
    }
    detached("item 7")?;
    let levels: Vec<Level> = included.iter().map(|i| i.level).collect();
    let version = raise_version(env, w, start, &levels)
        .map_err(|(step, why)| stop(&format!("item 7, {step}"), why))?;

    // 8. Compare.
    let mut differ: Vec<String> = Vec::new();
    let read = |args: &[&str]| {
        env.git_ok(w, args)
            .map(|out| out.trim().to_string())
            .map_err(|e| stop("item 8", e))
    };
    let (made, kept) = (
        read(&["rev-parse", "HEAD^{tree}"])?,
        read(&["rev-parse", &format!("{tip}^{{tree}}")])?,
    );
    if made != kept {
        differ.push(format!(
            "the tree made again is {made}, the branch's is {kept}"
        ));
    }
    let heads: Vec<&str> = included.iter().map(|i| i.head.as_str()).collect();
    let count = |from: &str| {
        let mut args = vec!["rev-list", "--count", from, "--not", start];
        args.extend(&heads);
        read(&args)
    };
    let (made, kept) = (count("HEAD")?, count(tip)?);
    if made != kept {
        differ.push(format!("{made} commits are on the batch made again beyond main and the heads, {kept} on the branch"));
    }
    for inc in included {
        match env
            .git(
                w,
                &["merge-base", "--is-ancestor", &inc.head, tip],
                GIT_TIMEOUT,
            )
            .status
        {
            Some(0) => {}
            Some(1) => differ.push(format!(
                "the head {} of #{} is not in the branch",
                inc.head, inc.pr
            )),
            other => {
                return Err(stop(
                    "item 8",
                    format!(
                        "whether the head {} of #{} is in the branch could not be read (status {other:?})",
                        inc.head, inc.pr
                    ),
                ));
            }
        }
    }
    if !differ.is_empty() {
        return Err(stop(
            "item 8",
            format!(
                "the integration branch holds something the batch did not make: {}",
                differ.join("; ")
            ),
        ));
    }
    Ok(version)
}

/// **Resume**, items 1 to 9, up to the wait for CI. An open integration PR is believed only once
/// proved: it is the factory's own, its body is a batch, its branch is exactly that batch, and a
/// failed check was judged before anything could rebuild it away.
#[cfg_attr(not(test), expect(dead_code))] // `run_dispatch` calls `resume_tracked`; only the tests call this wrapper
pub fn resume(env: &Env, number: u64, approved: &[ApprovedPr]) -> Progress {
    resume_tracked(env, number, approved, &mut Track::default())
}

fn resume_tracked(env: &Env, number: u64, approved: &[ApprovedPr], track: &mut Track) -> Progress {
    let m = &env.main_dir;
    let early = |step: &str, why: String| {
        Progress::Stopped(Stop {
            step: step.to_string(),
            why,
            state_left: format!("integration PR #{number} is as it is; nothing was changed"),
        })
    };
    // 1. Read it.
    let pr = match env.gh.integration_pr(number) {
        Ok(pr) => pr,
        Err(e) => {
            return early(
                "Resume item 1",
                format!("gh api pulls/{number}: {}", shown(&e)),
            );
        }
    };
    let stamp = match factory_stamp(&pr, env.repo) {
        Ok(stamp) => stamp,
        Err(e) => return early("Resume item 1", e),
    };
    let tip = pr.head_sha.clone();
    // 2. What it holds.
    let body = match env.gh.pr_body(number) {
        Ok(body) => body,
        Err(e) => {
            return early(
                "Resume item 2",
                format!("the body of #{number} could not be read: {}", shown(&e)),
            );
        }
    };
    let included = match included_of_body(&body) {
        Ok(included) => included,
        Err(e) => {
            return early(
                "Resume item 2",
                format!("the body of #{number} is not a batch: {e}"),
            );
        }
    };
    // 3. The branch is what the PR says.
    if let Err(e) = env.fetch_origin() {
        return early("Resume item 3", e);
    }
    match env.git_ok(m, &["rev-parse", &format!("origin/integration/{stamp}")]) {
        Ok(at) if at.trim() == tip => {}
        Ok(at) => {
            return early(
                "Resume item 3",
                format!(
                    "origin/integration/{stamp} is at {}, not the PR's head {tip}",
                    shown(&at)
                ),
            );
        }
        Err(e) => return early("Resume item 3", e),
    }
    // 4. Where it started.
    let start = {
        let log = match env.git_ok(
            m,
            &[
                "log",
                "--first-parent",
                "--format=%H",
                &format!("origin/main..{tip}"),
            ],
        ) {
            Ok(log) => log,
            Err(e) => return early("Resume item 4", e),
        };
        let Some(oldest) = log.lines().map(str::trim).rfind(|l| !l.is_empty()) else {
            return early(
                "Resume item 4",
                format!("git log shows no commit between origin/main and {tip}"),
            );
        };
        match env.git_ok(m, &["rev-parse", &format!("{oldest}^1")]) {
            Ok(start) if is_full_sha(start.trim()) => start.trim().to_string(),
            Ok(other) => {
                return early(
                    "Resume item 4",
                    format!(
                        "the start of the branch reads `{}`, not a full sha",
                        shown(&other)
                    ),
                );
            }
            Err(e) => return early("Resume item 4", e),
        }
    };
    let mut b = Batch {
        stamp: stamp.clone(),
        start,
        included,
        left_out: Vec::new(),
        version: None,
    };
    track.open = Some(OpenBatch {
        pr: number,
        stamp: stamp.clone(),
        included: b.included.clone(),
        left_out: Vec::new(),
    });
    track.tip = Some(tip.clone());
    let stop_of = |b: &Batch, step: &str, why: String| {
        let c = Ctx { env, b };
        Progress::Stopped(c.stop(step, why, c.open_state(number, &tip)))
    };

    // 5. A failed check is judged first.
    let rerun_used = match env.rerun.used(number) {
        Ok(used) => used,
        Err(e) => return stop_of(&b, "Resume item 5", e),
    };
    let mut rereads = 0;
    let failed = loop {
        let again = match env.gh.check_lines(number) {
            Ok((lines, stderr)) => {
                let failed: Vec<CheckLine> = lines
                    .iter()
                    .filter(|l| l.bucket == "fail" || l.bucket == "cancel")
                    .cloned()
                    .collect();
                if !failed.is_empty() {
                    break Some(failed);
                }
                if !lines.is_empty() || (stderr.contains("no checks reported") && !rerun_used) {
                    break None;
                }
                format!(
                    "no check line of #{number}; standard error: {}",
                    shown(&stderr)
                )
            }
            Err(e) => format!("the checks of #{number} could not be read: {}", shown(&e)),
        };
        if rereads == RETRIES {
            return stop_of(&b, "Resume item 5", format!("after five tries: {again}"));
        }
        rereads += 1;
        (env.sleep)(MINUTE);
    };
    let mut red_what = None;
    if let Some(failed) = failed {
        match judge_failed(env, &failed) {
            Judged::Red(what) => red_what = Some(what),
            Judged::Unread(why) => return stop_of(&b, "step 6, A failed check", why),
            Judged::Infra(infra) => {
                return rerun_infra(&Ctx { env, b: &b }, number, &tip, &infra, rerun_used);
            }
        }
    }

    // 6. `main` moved: not after a RED, which is taken only after the proof.
    if red_what.is_none() {
        match env.git_ok(m, &["rev-parse", "origin/main"]) {
            Ok(main) if main.trim() == b.start => {}
            Ok(_) => {
                let mut drop = Vec::new();
                for inc in &b.included {
                    match approved.iter().find(|a| a.number == inc.pr) {
                        Some(a) if a.head == inc.head => {}
                        Some(a) => drop.push(LeftOut {
                            pr: inc.pr,
                            reason: LeftReason::HeadMoved,
                            output: format!("the approved list has head {}", a.head),
                        }),
                        None => drop.push(LeftOut {
                            pr: inc.pr,
                            reason: LeftReason::NoLongerApproved,
                            output: "not on the approved list".to_string(),
                        }),
                    }
                }
                return Progress::Rebuild { drop };
            }
            Err(e) => return stop_of(&b, "Resume item 6", e),
        }
    }

    // 7 and 8. Prove the branch holds only the batch.
    let version = match prove(&Ctx { env, b: &b }, number, &tip, &b.included) {
        Ok(version) => version,
        Err(stop) => return Progress::Stopped(stop),
    };
    b.version = version;
    // All hold, and a failed check was RED: take it now.
    if let Some(what) = red_what {
        return red(env, &b, Some(number), what);
    }
    // 9. The worktree beside the branch, then the wait for CI.
    let branch = format!("integration/{stamp}");
    if let Err(e) = env.git_ok(&env.worktree, &["checkout", "-q", "-B", &branch, &tip]) {
        return stop_of(&b, "Resume item 9", e);
    }
    wait_ci(env, &b, number, &tip, pr.created_at)
}

/// **Rebuild**, steps 1 to 5: the batch is thrown away and built again from the new `main`, without
/// the PRs `drop` names and any the approved list no longer holds at the same head. `old` is the
/// integration PR being thrown away; the new one joins `lineage` and the store counts the rebuild.
/// The cap of three is this function's rule: the store only counts.
#[cfg_attr(not(test), expect(dead_code))] // `run_dispatch` calls `rebuild_tracked`; only the tests call this wrapper
pub fn rebuild(
    env: &Env,
    lineage: &mut Lineage,
    old: &OpenBatch,
    drop: Vec<LeftOut>,
    store: &mut Store,
) -> Progress {
    rebuild_tracked(env, lineage, old, drop, store, &mut Track::default())
}

fn rebuild_tracked(
    env: &Env,
    lineage: &mut Lineage,
    old: &OpenBatch,
    drop: Vec<LeftOut>,
    store: &mut Store,
    track: &mut Track,
) -> Progress {
    let (m, repo) = (&env.main_dir, env.repo);
    let stopped_at = |step: &str, why: String, state_left: String| {
        Progress::Stopped(Stop {
            step: step.to_string(),
            why,
            state_left,
        })
    };
    let stopped = |why: String, state_left: String| stopped_at("Rebuild", why, state_left);
    let untouched = format!("integration PR #{} is as it is", old.pr);
    // 1. Close it, with its branch.
    match env.gh.pr_view(old.pr) {
        Ok(v) if v.state == "OPEN" => {}
        Ok(v) => {
            return stopped(
                format!(
                    "integration PR #{} reads {}, not OPEN",
                    old.pr,
                    shown(&v.state)
                ),
                untouched,
            );
        }
        Err(e) => return stopped(format!("gh pr view #{}: {}", old.pr, shown(&e)), untouched),
    }
    let closed = env.shell.run(&Cmd::new(
        "gh",
        &[
            "pr",
            "close",
            &old.pr.to_string(),
            "--repo",
            repo,
            "--delete-branch",
        ],
        GH_TIMEOUT,
    ));
    if closed.status != Some(0) {
        return stopped(
            format!(
                "gh pr close #{} failed (status {:?}): {}",
                old.pr,
                closed.status,
                shown(&closed.stderr)
            ),
            untouched,
        );
    }
    let thrown = format!(
        "integration PR #{} was closed and its branch deleted on origin",
        old.pr
    );
    // 2. The worktree and the local branch.
    let listed = match env.git_ok(m, &["worktree", "list", "--porcelain"]) {
        Ok(listed) => listed,
        Err(e) => return stopped(e, thrown),
    };
    let ours = listed
        .lines()
        .any(|l| l == format!("worktree {}", env.worktree.display()));
    if ours
        && let Err(e) = env.git_ok(
            m,
            &[
                "worktree",
                "remove",
                "--force",
                &env.worktree.to_string_lossy(),
            ],
        )
    {
        return stopped(e, thrown);
    }
    // If it fails, leave the local branch and go on.
    let _ = env.git_ok(m, &["branch", "-D", &format!("integration/{}", old.stamp)]);
    // 3. At most three rebuilds of a batch.
    if lineage.rebuilds >= MAX_REBUILDS {
        return stopped_at(
            "Rebuild, three rebuilds used up",
            "this batch has been rebuilt three times already".to_string(),
            format!(
                "{thrown}; the worktree and the local branch were removed; nothing was built. The next run starts a new batch"
            ),
        );
    }
    // 4. The new batch: the PRs that were included, each with the same head, without the dropped ones.
    let mut left_out = old.left_out.clone();
    left_out.extend(drop);
    let mut prs: Vec<ApprovedPr> = Vec::new();
    for inc in &old.included {
        if left_out.iter().any(|l| l.pr == inc.pr) {
            continue;
        }
        match env.approved.iter().find(|a| a.number == inc.pr) {
            Some(a) if a.head == inc.head => prs.push(a.clone()),
            Some(a) => left_out.push(LeftOut {
                pr: inc.pr,
                reason: LeftReason::HeadMoved,
                output: format!("the approved list has head {}", a.head),
            }),
            None => left_out.push(LeftOut {
                pr: inc.pr,
                reason: LeftReason::NoLongerApproved,
                output: "not on the approved list".to_string(),
            }),
        }
    }
    if prs.is_empty() {
        return stopped_at(
            "Rebuild, no PR left",
            "every PR of the batch was dropped".to_string(),
            format!("{thrown}; the worktree and the local branch were removed; nothing was built"),
        );
    }
    // 5. Take step 2 with the new batch.
    launch(
        env,
        &prs,
        left_out,
        store,
        Born::Rebuilt {
            lineage,
            old: old.pr,
        },
        track,
    )
}

/// How the batch being launched relates to the lineages.
enum Born<'l> {
    Fresh,
    Rebuilt { lineage: &'l mut Lineage, old: u64 },
}

/// The lineage of `pr`, begun at `now` when the store has none (a lost database starts again).
fn lineage_of(store: &Store, pr: u64, now: i64) -> Result<Lineage, String> {
    let failed =
        |e: crate::store::StoreError| format!("the lineage of #{pr} cannot be read or begun: {e}");
    if let Some(lineage) = store.lineage_for(pr).map_err(failed)? {
        return Ok(lineage);
    }
    store.begin_lineage(pr, now).map_err(failed)?;
    store
        .lineage_for(pr)
        .map_err(failed)?
        .ok_or_else(|| format!("the lineage of #{pr} is not there after it was begun"))
}

/// Steps 1 to 9 for a new batch (or a rebuilt one): build, test and push, open the PR, join its
/// lineage, wait for CI and merge. CI that asks for another rebuild is rebuilt, within the cap.
fn launch(
    env: &Env,
    prs: &[ApprovedPr],
    carried: Vec<LeftOut>,
    store: &mut Store,
    born: Born,
    track: &mut Track,
) -> Progress {
    let mut b = match build_batch(env, prs) {
        Ok(b) => b,
        Err(stop) => return Progress::Stopped(stop),
    };
    let mut left_out = carried;
    left_out.append(&mut b.left_out);
    b.left_out = left_out;
    let tip = match test_and_push(env, &b) {
        Ok(tip) => tip,
        Err(progress) => return progress,
    };
    let pr = match open_pr(env, &b, &tip) {
        Ok(pr) => pr,
        Err(stop) => return Progress::Stopped(stop),
    };
    track.open = Some(OpenBatch {
        pr,
        stamp: b.stamp.clone(),
        included: b.included.clone(),
        left_out: b.left_out.clone(),
    });
    track.tip = Some(tip.0.clone());
    let c = Ctx { env, b: &b };
    let lineage_stop =
        |why: String| Progress::Stopped(c.stop("step 5.9, lineage", why, c.open_state(pr, &tip.0)));
    let mut fresh;
    let lineage: &mut Lineage = match born {
        Born::Rebuilt { lineage, old } => match store.note_rebuild(old, pr, env.now()) {
            Ok(count) => {
                lineage.rebuilds = count;
                lineage
            }
            Err(e) => {
                return lineage_stop(format!(
                    "the rebuild of #{old} as #{pr} cannot be recorded: {e}"
                ));
            }
        },
        Born::Fresh => match lineage_of(store, pr, env.now()) {
            Ok(l) => {
                fresh = l;
                &mut fresh
            }
            Err(e) => return lineage_stop(e),
        },
    };
    // The PR was opened just now: its creation is the start of CI patience.
    match wait_ci(env, &b, pr, &tip.0, env.now()) {
        Progress::Rebuild { drop } => {
            let old = OpenBatch {
                pr,
                stamp: b.stamp.clone(),
                included: b.included.clone(),
                left_out: b.left_out.clone(),
            };
            rebuild_tracked(env, lineage, &old, drop, store, track)
        }
        other => other,
    }
}

/// **Nothing approved**: the factory loop asked to resume `<B>` and nothing is approved now, so
/// the batch is thrown away: the PR closed with its branch, the worktree removed if it is ours.
pub fn nothing_approved(env: &Env, number: u64) -> Progress {
    let (m, w) = (&env.main_dir, &env.worktree);
    let early = |step: &str, why: String| {
        Progress::Stopped(Stop {
            step: step.to_string(),
            why,
            state_left: format!(
                "integration PR #{number} is as it is; nothing was closed or deleted"
            ),
        })
    };
    // 1. Resume step 1, for the stamp and to know that it is the factory's own.
    let pr = match env.gh.integration_pr(number) {
        Ok(pr) => pr,
        Err(e) => {
            return early(
                "Resume item 1",
                format!("gh api pulls/{number}: {}", shown(&e)),
            );
        }
    };
    let stamp = match factory_stamp(&pr, env.repo) {
        Ok(stamp) => stamp,
        Err(e) => return early("Resume item 1", e),
    };
    // 2. Close it with its branch.
    let closed = env.shell.run(&Cmd::new(
        "gh",
        &[
            "pr",
            "close",
            &number.to_string(),
            "--repo",
            env.repo,
            "--delete-branch",
        ],
        GH_TIMEOUT,
    ));
    if closed.status != Some(0) {
        return early(
            "Nothing approved",
            format!(
                "gh pr close #{number} --delete-branch failed (status {:?}): {}",
                closed.status,
                shown(&closed.stderr)
            ),
        );
    }
    let mut state = vec![format!(
        "integration PR #{number} was closed and its branch integration/{stamp} deleted on origin"
    )];
    // 3. The worktree only if it is ours, then the local branch (there may be none).
    match env.git_ok(m, &["worktree", "list", "--porcelain"]) {
        Ok(listed)
            if listed
                .lines()
                .any(|l| l == format!("worktree {}", w.display())) =>
        {
            match env.git_ok(w, &["rev-parse", "--abbrev-ref", "HEAD"]) {
                Ok(at) if at.trim() == "HEAD" || at.trim() == format!("integration/{stamp}") => {
                    match env.git_ok(m, &["worktree", "remove", "--force", &w.to_string_lossy()]) {
                        Ok(_) => state.push(format!("the worktree {} was removed", w.display())),
                        Err(e) => state.push(format!("the worktree {} was left: {e}", w.display())),
                    }
                }
                Ok(at) => state.push(format!(
                    "the worktree {} holds `{}` and was left",
                    w.display(),
                    shown(&at)
                )),
                Err(e) => state.push(format!("the worktree {} was left: {e}", w.display())),
            }
        }
        Ok(_) => {}
        Err(e) => state.push(format!("the worktree {} was left: {e}", w.display())),
    }
    match env.git_ok(m, &["branch", "-D", &format!("integration/{stamp}")]) {
        Ok(_) => state.push(format!("the local branch integration/{stamp} was deleted")),
        Err(_) => state.push(format!("no local branch integration/{stamp} was deleted")),
    }
    Progress::ThrownAway(Stop {
        step: "step 1, nothing approved".to_string(),
        why: "the approved list is empty".to_string(),
        state_left: state.join("; "),
    })
}

/// **RED**: a test, the format check or a CI check failed on the integration branch. Merge
/// nothing. With an integration PR: close it and keep its branch (no `--delete-branch`). Without
/// one: push nothing and keep the local branch.
pub fn red(env: &Env, b: &Batch, pr: Option<u64>, what: String) -> Progress {
    let state_left = match pr {
        Some(pr) => {
            let closed = env.shell.run(&Cmd::new(
                "gh",
                &["pr", "close", &pr.to_string(), "--repo", env.repo],
                GH_TIMEOUT,
            ));
            if closed.status == Some(0) {
                format!(
                    "integration PR #{pr} closed, branch integration/{} kept on origin",
                    b.stamp
                )
            } else {
                format!(
                    "integration PR #{pr} could not be closed (status {:?}: {}) and is still open; branch integration/{} is kept on origin",
                    closed.status,
                    shown(&closed.stderr),
                    b.stamp
                )
            }
        }
        None => format!(
            "no integration PR was opened and nothing was pushed; the local branch integration/{} is kept in {}",
            b.stamp,
            env.worktree.display()
        ),
    };
    Progress::Red(Red {
        what: shown_long(&what),
        included: b.included.clone(),
        left_out: b.left_out.clone(),
        state_left,
    })
}

/// Records a stop in the store, redacted first (a token or the credentials of a URL never reach
/// the database). While another stop is open the first is kept, nothing is written, and the note
/// says so; so does a store that cannot be written.
pub fn note_stop(
    store: &Store,
    stop: &Stop,
    pr: Option<u64>,
    head: Option<&str>,
    now: i64,
) -> Option<String> {
    match store.open_stop() {
        Ok(Some(first)) => {
            return Some(format!(
                "a stop is already open (at {}): the first was kept and this one was not recorded",
                first.step
            ));
        }
        Ok(None) => {}
        Err(e) => {
            return Some(format!(
                "this stop was not recorded: the open stop cannot be read: {e}"
            ));
        }
    }
    let said = |text: &str| scrub_urls(&redact(text.trim(), &[]));
    let reason = format!("{} (left: {})", said(&stop.why), said(&stop.state_left));
    let row = MergeStop {
        id: 0,
        step: said(&stop.step),
        reason,
        integration_pr: pr,
        head: head.map(str::to_string),
        at: now,
        cleared_at: None,
    };
    match store.record_stop(&row) {
        Ok(_) => None,
        Err(e) => Some(format!("this stop was not recorded: {e}")),
    }
}

/// Whether two approved lists hold the same PRs at the same heads (the order is not compared).
fn same_list(a: &[ApprovedPr], b: &[ApprovedPr]) -> bool {
    let sorted = |l: &[ApprovedPr]| {
        let mut l = l.to_vec();
        l.sort_by_key(|p| p.number);
        l
    };
    sorted(a) == sorted(b)
}

/// Runs what the pass decided: a new batch, the resume of the open integration PR, or its throwing
/// away. A stop is recorded (through `note_stop`), the throw-away of **Nothing approved** that went
/// well (`Progress::ThrownAway`) is not: it is no failure. A failed one is.
///
/// Contract for the caller: `Env.approved` (read by `merge_now` and `rebuild`) is the pass's own list, read
/// again just before the dispatch, and the dispatch is what the plan decided from it; the two must hold the same
/// PRs at the same heads. A dispatch whose list differs from it, in any PR or head, is a STOP before anything runs,
/// never a guess about which list is right.
pub fn run_dispatch(env: &Env, store: &mut Store, d: Dispatch) -> Progress {
    let mut track = Track::default();
    let listed = match &d {
        Dispatch::Batch(list) | Dispatch::Resume { approved: list, .. } => Some(list),
        Dispatch::No(_) | Dispatch::NothingApproved(_) => None,
    };
    let mismatch = listed.is_some_and(|list| !same_list(list, env.approved));
    let (progress, guess) = match d {
        Dispatch::No(why) => return Progress::Idle { why },
        _ if mismatch => (
            Progress::Stopped(Stop {
                step: "Dispatch".to_string(),
                why: "the dispatch's approved list is not the approved list of this run's environment".to_string(),
                state_left: "nothing was run or changed".to_string(),
            }),
            None,
        ),
        Dispatch::NothingApproved(number) => (nothing_approved(env, number), Some(number)),
        Dispatch::Batch(list) => (launch(env, &list, Vec::new(), store, Born::Fresh, &mut track), None),
        Dispatch::Resume { number, approved } => {
            let progress = match resume_tracked(env, number, &approved, &mut track) {
                // The lineage is looked up (or begun) only now: the PR has proved to be the factory's own.
                Progress::Rebuild { drop } => match (lineage_of(store, number, env.now()), track.open.clone()) {
                    (Ok(mut lineage), Some(old)) => rebuild_tracked(env, &mut lineage, &old, drop, store, &mut track),
                    (Err(e), _) => Progress::Stopped(Stop {
                        step: "Resume".to_string(),
                        why: e,
                        state_left: format!("integration PR #{number} is as it is; nothing was changed"),
                    }),
                    (_, None) => Progress::Stopped(Stop {
                        step: "Rebuild".to_string(),
                        why: "the batch to rebuild is not known".to_string(),
                        state_left: format!("integration PR #{number} is as it is"),
                    }),
                },
                other => other,
            };
            (progress, Some(number))
        }
    };
    match progress {
        Progress::Stopped(mut stop) => {
            let pr = track.open.as_ref().map(|o| o.pr).or(guess);
            if let Some(note) = note_stop(store, &stop, pr, track.tip.as_deref(), env.now()) {
                stop.state_left = format!("{}; {note}", stop.state_left);
            }
            Progress::Stopped(stop)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::{Cmd, CmdOut, Recorder};
    use kiln_core::approval::ReviewState;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::rc::Rc;

    const START: &str = "5555555555555555555555555555555555555555";
    const MERGED: &str = "6666666666666666666666666666666666666666";
    /// 2026-12-05 10:00:00 UTC
    const NOW: i64 = 1_796_464_800;
    const STAMP: &str = "20261205-1000";
    const W: &str = "/w/integration";

    fn head(c: char) -> String {
        c.to_string().repeat(40)
    }

    fn approved(n: u64, c: char, issue: Option<&str>) -> ApprovedPr {
        ApprovedPr {
            number: n,
            head: head(c),
            issue: issue.map(str::to_string),
            login: "alex".into(),
        }
    }

    /// A shell that answers by the command's text and records every command. `over` is asked first.
    type Over = Box<dyn Fn(&str) -> Option<CmdOut>>;

    struct Sim {
        calls: RefCell<Vec<Cmd>>,
        over: Over,
    }

    fn line_of(cmd: &Cmd) -> String {
        format!("{} {}", cmd.program, cmd.args.join(" "))
    }

    fn status(code: i32, stdout: &str, stderr: &str) -> CmdOut {
        CmdOut {
            stdout: stdout.into(),
            stderr: stderr.into(),
            status: Some(code),
        }
    }

    impl Shell for Sim {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            self.calls.borrow_mut().push(cmd.clone());
            let line = line_of(cmd);
            if let Some(out) = (self.over)(&line) {
                return out;
            }
            let ok = Recorder::ok;
            let in_w = format!("git -C {W} ");
            match line.as_str() {
                "test -f /m/.claude/factory/batch.py" => ok(""),
                "git -C /m rev-parse --abbrev-ref HEAD" => ok("main\n"),
                "git -C /m fetch -q origin" => ok(""),
                "git -C /m worktree list --porcelain" => {
                    ok("worktree /m\nHEAD aaaa\nbranch refs/heads/main\n\n")
                }
                l if l.starts_with(&format!("git -C /m worktree add {W} -b integration/")) => {
                    ok("")
                }
                l if l == format!("git -C {W} rev-parse HEAD") => ok(&format!("{START}\n")),
                l if l == format!("git -C {W} rev-parse --abbrev-ref HEAD") => {
                    ok(&format!("integration/{STAMP}\n"))
                }
                l if l.contains("fetch -q origin refs/pull/") => ok(""),
                l if l.contains("batch.py level") => ok("patch\n"),
                l if l.contains("batch.py merge") => ok(&format!("merged {MERGED}\n")),
                l if l.contains("batch.py bump") => ok("0.38.0\n"),
                l if l.starts_with(&in_w) && l.contains("merge-base --is-ancestor") => {
                    status(1, "", "")
                }
                "cargo update -q -p cityloom_editor" => ok(""),
                l if l == format!("git -C {W} diff --numstat") => {
                    ok("1\t1\tCargo.lock\n1\t1\tcrates/cityloom_editor/Cargo.toml\n")
                }
                l if l == format!("git -C {W} diff -U0") => ok(
                    "--- a/Cargo.lock\n+++ b/Cargo.lock\n-version = \"0.37.0\"\n+version = \"0.38.0\"\n",
                ),
                l if l.starts_with(&format!("git -C {W} commit -q -m ")) => ok(""),
                l if l == format!("git -C {W} status --porcelain --untracked-files=normal") => {
                    ok("")
                }
                l if l.starts_with(&format!("{W}/scripts/check-version.sh")) => ok(""),
                l if l.starts_with("git -C /m worktree remove --force ")
                    || l.starts_with("git -C /m branch -D ") =>
                {
                    ok("")
                }
                other => panic!("unscripted: {other}"),
            }
        }
    }

    /// A queue of answers: each call takes the next, the last one stays.
    struct Seq<T: Clone>(RefCell<std::collections::VecDeque<T>>);

    impl<T: Clone> Seq<T> {
        fn new(items: Vec<T>) -> Seq<T> {
            Seq(RefCell::new(items.into()))
        }
        fn next(&self) -> T {
            let mut q = self.0.borrow_mut();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                q.front().cloned().expect("an answer was scripted")
            }
        }
    }

    struct FakeGh {
        views: HashMap<u64, Result<PrState, String>>,
        bodies: HashMap<u64, Result<String, String>>,
        reviews: HashMap<u64, Result<Vec<Review>, String>>,
        authors: HashMap<u64, Result<String, String>>,
        checks: Seq<Result<(Vec<CheckLine>, String), String>>,
        postsubmit: Seq<Result<RunSummary, String>>,
        logs: HashMap<u64, Result<String, String>>,
        attempts: HashMap<u64, Seq<Result<u32, String>>>,
        merge_read: Seq<Result<MergeRead, String>>,
        branches: HashMap<u64, Seq<Result<PrBranch, String>>>,
        integration: HashMap<u64, Result<IntegrationPr, String>>,
    }

    impl IGh for FakeGh {
        fn pr_view(&self, pr: u64) -> Result<PrState, String> {
            self.views
                .get(&pr)
                .cloned()
                .unwrap_or_else(|| Err(format!("no view of #{pr}")))
        }
        fn pr_body(&self, pr: u64) -> Result<String, String> {
            self.bodies
                .get(&pr)
                .cloned()
                .unwrap_or_else(|| Ok(format!("body of #{pr}\nRelease: patch\n")))
        }
        fn reviews(&self, pr: u64) -> Result<Vec<Review>, String> {
            // By default a person (the owner) approves the PR's head, as the pass that dispatched it read.
            let approving = || {
                let head = self
                    .views
                    .get(&pr)
                    .and_then(|v| v.as_ref().ok())
                    .map_or_else(|| head('0'), |v| v.head.clone());
                Ok(vec![Review {
                    user_id: 1,
                    login: "alex".into(),
                    user_type: "User".into(),
                    association: "OWNER".into(),
                    state: ReviewState::Approved,
                    commit_id: head,
                    submitted_at: 100,
                }])
            };
            self.reviews.get(&pr).cloned().unwrap_or_else(approving)
        }
        fn pr_author(&self, pr: u64) -> Result<String, String> {
            self.authors
                .get(&pr)
                .cloned()
                .unwrap_or_else(|| Ok("author".to_string()))
        }
        fn check_lines(&self, _pr: u64) -> Result<(Vec<CheckLine>, String), String> {
            self.checks.next()
        }
        fn postsubmit_latest(&self) -> Result<RunSummary, String> {
            self.postsubmit.next()
        }
        fn failed_log(&self, run: u64) -> Result<String, String> {
            self.logs
                .get(&run)
                .cloned()
                .unwrap_or_else(|| Err(format!("no log of run {run}")))
        }
        fn run_attempt(&self, run: u64) -> Result<u32, String> {
            self.attempts
                .get(&run)
                .map(Seq::next)
                .unwrap_or_else(|| Err(format!("no attempt of run {run}")))
        }
        fn merge_read(&self, _pr: u64) -> Result<MergeRead, String> {
            self.merge_read.next()
        }
        fn pr_branch(&self, pr: u64) -> Result<PrBranch, String> {
            self.branches
                .get(&pr)
                .map(Seq::next)
                .unwrap_or_else(|| Err(format!("no branch of #{pr}")))
        }
        fn integration_pr(&self, pr: u64) -> Result<IntegrationPr, String> {
            self.integration
                .get(&pr)
                .cloned()
                .unwrap_or_else(|| Err(format!("no integration PR #{pr}")))
        }
    }

    struct FakeRerun {
        used: RefCell<bool>,
        at: Option<i64>,
        notes: RefCell<Vec<u64>>,
    }

    impl RerunLog for FakeRerun {
        fn used(&self, _pr: u64) -> Result<bool, String> {
            Ok(*self.used.borrow())
        }
        fn at(&self, _pr: u64) -> Result<Option<i64>, String> {
            Ok(self.at)
        }
        fn note(&self, pr: u64) -> Result<(), String> {
            self.notes.borrow_mut().push(pr);
            *self.used.borrow_mut() = true;
            Ok(())
        }
    }

    fn open(head: &str) -> PrState {
        PrState {
            state: "OPEN".into(),
            is_draft: false,
            base: "main".into(),
            head: head.into(),
            merge_state: "CLEAN".into(),
        }
    }

    fn gh_for(prs: &[ApprovedPr]) -> FakeGh {
        FakeGh {
            views: prs.iter().map(|p| (p.number, Ok(open(&p.head)))).collect(),
            bodies: HashMap::new(),
            reviews: HashMap::new(),
            authors: HashMap::new(),
            checks: Seq::new(vec![Err("no checks scripted".into())]),
            postsubmit: Seq::new(vec![Ok(deploy_ok())]),
            logs: HashMap::new(),
            attempts: HashMap::new(),
            merge_read: Seq::new(vec![Err("no merge read scripted".into())]),
            branches: HashMap::new(),
            integration: HashMap::new(),
        }
    }

    fn sim(over: impl Fn(&str) -> Option<CmdOut> + 'static) -> Sim {
        Sim {
            calls: RefCell::new(Vec::new()),
            over: Box::new(over),
        }
    }

    struct Run {
        result: Result<Batch, Stop>,
        calls: Vec<String>,
        cmds: Vec<Cmd>,
        slept: Vec<Duration>,
    }

    fn run_with(prs: &[ApprovedPr], gh: FakeGh, shell: Sim) -> Run {
        run_with_clock(prs, gh, shell, || NOW)
    }

    fn run_with_clock(prs: &[ApprovedPr], gh: FakeGh, shell: Sim, clock: impl Fn() -> i64) -> Run {
        let dir = tempfile::tempdir().unwrap();
        let batch = BatchPy {
            shell: &shell,
            factory_dir: PathBuf::from("/m/.claude/factory"),
        };
        let slept = RefCell::new(Vec::new());
        let sleep = |d: Duration| slept.borrow_mut().push(d);
        let rerun = FakeRerun {
            used: RefCell::new(false),
            at: None,
            notes: RefCell::new(Vec::new()),
        };
        let env = Env {
            shell: &shell,
            gh: &gh,
            batch: &batch,
            main_dir: PathBuf::from("/m"),
            worktree: PathBuf::from(W),
            scratch: dir.path().to_path_buf(),
            clock: &clock,
            interrupted: &|| false,
            sleep: &sleep,
            repo: REPO,
            approved: prs,
            rerun: &rerun,
            test_timeout: Duration::from_secs(180 * 60),
        };
        let result = build_batch(&env, prs);
        let cmds = shell.calls.borrow().clone();
        Run {
            result,
            calls: cmds.iter().map(line_of).collect(),
            cmds,
            slept: slept.into_inner(),
        }
    }

    fn run(prs: &[ApprovedPr], over: impl Fn(&str) -> Option<CmdOut> + 'static) -> Run {
        run_with(prs, gh_for(prs), sim(over))
    }

    fn stop_of(run: &Run) -> &Stop {
        run.result.as_ref().expect_err("the run must stop")
    }

    #[test]
    fn a_pr_whose_head_moved_is_left_out_head_moved() {
        let prs = [approved(7, 'a', None), approved(8, 'b', None)];
        let mut gh = gh_for(&prs);
        gh.views.insert(7, Ok(open(&head('c'))));
        let r = run_with(&prs, gh, sim(|_| None));
        let batch = r.result.unwrap();
        assert_eq!(batch.left_out.len(), 1);
        assert_eq!(
            (batch.left_out[0].pr, batch.left_out[0].reason),
            (7, LeftReason::HeadMoved)
        );
        assert_eq!(batch.left_out[0].reason.word(), "head moved");
        assert_eq!(batch.included.iter().map(|i| i.pr).collect::<Vec<_>>(), [8]);
        assert!(
            !r.calls.iter().any(|c| c.contains("refs/pull/7/head")),
            "a PR left out at Look is not fetched"
        );
    }

    #[test]
    fn a_draft_or_retargeted_pr_is_no_longer_approved() {
        let prs = [
            approved(5, 'a', None),
            approved(6, 'b', None),
            approved(7, 'c', None),
            approved(8, 'd', None),
        ];
        let mut gh = gh_for(&prs);
        gh.views.insert(
            5,
            Ok(PrState {
                is_draft: true,
                ..open(&head('a'))
            }),
        );
        gh.views.insert(
            6,
            Ok(PrState {
                base: "develop".into(),
                ..open(&head('b'))
            }),
        );
        gh.views.insert(
            7,
            Ok(PrState {
                state: "CLOSED".into(),
                ..open(&head('c'))
            }),
        );
        let batch = run_with(&prs, gh, sim(|_| None)).result.unwrap();
        let left: Vec<_> = batch
            .left_out
            .iter()
            .map(|l| (l.pr, l.reason.word()))
            .collect();
        assert_eq!(
            left,
            [
                (5, "no longer approved"),
                (6, "no longer approved"),
                (7, "no longer approved")
            ]
        );
        assert_eq!(batch.included.len(), 1);
        // A PR that cannot be read at all is a stop, not a left-out PR.
        let mut gh = gh_for(&prs);
        gh.views.insert(5, Err("gh failed".into()));
        let r = run_with(&prs, gh, sim(|_| None));
        assert!(stop_of(&r).why.contains("gh failed"));
    }

    #[test]
    fn prs_merge_in_number_order_with_the_runbook_message() {
        let prs = [
            approved(9, 'c', Some("CLM-12")),
            approved(4, 'a', None),
            approved(7, 'b', Some("CLM-3")),
        ];
        let r = run(&prs, |_| None);
        let batch = r.result.unwrap();
        assert_eq!(
            batch.included.iter().map(|i| i.pr).collect::<Vec<_>>(),
            [4, 7, 9]
        );
        let merges: Vec<&Cmd> = r
            .cmds
            .iter()
            .filter(|c| c.args.get(1).map(String::as_str) == Some("merge"))
            .collect();
        let messages: Vec<(&str, &str)> = merges
            .iter()
            .map(|c| {
                let at = c.args.iter().position(|a| a == "--message").unwrap();
                let h = c.args.iter().position(|a| a == "--head").unwrap();
                (c.args[h + 1].as_str(), c.args[at + 1].as_str())
            })
            .collect();
        let (a, b, c) = (head('a'), head('b'), head('c'));
        assert_eq!(
            messages,
            [
                (a.as_str(), "Merge #4"),
                (b.as_str(), "Merge #7 (CLM-3)"),
                (c.as_str(), "Merge #9 (CLM-12)")
            ]
        );
        for m in merges {
            let repo = m.args.iter().position(|a| a == "--repo").unwrap();
            assert_eq!(m.args[repo + 1], W);
            assert_eq!(m.args[0], "/m/.claude/factory/batch.py");
        }
        assert_eq!(batch.stamp, STAMP);
        assert_eq!(batch.start, START);
        assert_eq!(batch.version.as_deref(), Some("0.38.0"));
    }

    #[test]
    fn a_conflict_leaves_the_pr_out_and_merges_the_rest() {
        let prs = [
            approved(5, 'a', None),
            approved(6, 'b', None),
            approved(7, 'c', None),
        ];
        let bad = head('b');
        let r = run(&prs, move |l| {
            (l.contains("batch.py merge") && l.contains(&bad))
                .then(|| status(1, "a.rs\nweb/b.js\n", ""))
        });
        let batch = r.result.unwrap();
        assert_eq!(
            batch.included.iter().map(|i| i.pr).collect::<Vec<_>>(),
            [5, 7]
        );
        assert_eq!(batch.left_out.len(), 1);
        assert_eq!(
            (batch.left_out[0].pr, batch.left_out[0].reason.word()),
            (6, "conflicts with the batch")
        );
        assert!(
            batch.left_out[0].output.contains("a.rs")
                && batch.left_out[0].output.contains("web/b.js")
        );
    }

    #[test]
    fn a_whole_checkout_refusal_is_a_stop() {
        let prs = [approved(5, 'a', None), approved(6, 'b', None)];
        // At merge.
        let r = run(&prs, |l| {
            l.contains("batch.py merge")
                .then(|| status(2, "REFUSED uncommitted changes in /w/integration\n", "boom"))
        });
        let stop = stop_of(&r);
        assert!(stop.why.contains("uncommitted changes"), "{stop:?}");
        assert!(
            r.calls
                .iter()
                .filter(|c| c.contains("batch.py merge"))
                .count()
                == 1,
            "nothing more is merged"
        );
        // At level, with the stderr of the command in the text, redacted.
        let r = run(&prs, |l| {
            l.contains("batch.py level").then(|| {
                status(
                    2,
                    "REFUSED Permission denied: x\n",
                    "denied ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
                )
            })
        });
        let why = &stop_of(&r).why;
        assert!(
            why.contains("Permission denied") && why.contains(STDERR_MARK),
            "{why}"
        );
        assert!(
            !why.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"),
            "{why}"
        );
        // A dirty worktree after a single-PR refusal is a stop as well.
        let r = run(&prs, |l| {
            if l.contains("batch.py level") {
                Some(status(2, "REFUSED unknown revision abc\n", ""))
            } else if l.ends_with("status --porcelain --untracked-files=normal") {
                Some(Recorder::ok(" M x\n"))
            } else {
                None
            }
        });
        assert!(stop_of(&r).why.contains("status"), "{:?}", stop_of(&r));
    }

    #[test]
    fn a_single_pr_refusal_leaves_that_pr_out() {
        let prs = [
            approved(5, 'a', None),
            approved(6, 'b', None),
            approved(7, 'c', None),
        ];
        let (lv, mg) = (head('a'), head('c'));
        let r = run(&prs, move |l| {
            if l.contains("batch.py level") && l.contains(&lv) {
                Some(status(2, "REFUSED unknown revision abc\n", ""))
            } else if l.contains("batch.py merge") && l.contains(&mg) {
                Some(status(2, "REFUSED git cannot list what changed\n", ""))
            } else {
                None
            }
        });
        let batch = r.result.unwrap();
        assert_eq!(batch.included.iter().map(|i| i.pr).collect::<Vec<_>>(), [6]);
        let left: Vec<_> = batch
            .left_out
            .iter()
            .map(|l| (l.pr, l.reason.word()))
            .collect();
        assert_eq!(left, [(5, "refused"), (7, "refused")]);
        assert!(
            batch.left_out[0]
                .output
                .contains("REFUSED unknown revision abc")
        );
        // The checkout is checked after each refusal.
        assert!(
            r.calls
                .iter()
                .filter(|c| c.ends_with("status --porcelain --untracked-files=normal"))
                .count()
                >= 2
        );
    }

    #[test]
    fn no_pr_left_removes_the_worktree_and_stops() {
        let prs = [approved(5, 'a', None), approved(6, 'b', None)];
        let r = run(&prs, |l| {
            l.contains("batch.py level")
                .then(|| Recorder::ok("major\n"))
        });
        let stop = stop_of(&r);
        assert_eq!(stop.step, "step 3, no PR left");
        let tail: Vec<&str> = r.calls.iter().rev().take(2).map(String::as_str).collect();
        assert_eq!(
            tail,
            [
                format!("git -C /m branch -D integration/{STAMP}"),
                format!("git -C /m worktree remove --force {W}")
            ]
        );
        assert!(!r.calls.iter().any(|c| c.contains("push")));
    }

    #[test]
    fn a_left_out_pr_found_in_the_branch_is_a_stop() {
        let prs = [approved(5, 'a', None), approved(6, 'b', None)];
        let mut gh = gh_for(&prs);
        let looked = head('c');
        gh.views.insert(6, Ok(open(&looked)));
        let l2 = looked.clone();
        let r = run_with(
            &prs,
            gh,
            sim(move |l| {
                // The sha Look printed is in the branch and not in main: another PR carried it.
                (l.contains("merge-base --is-ancestor") && l.contains(&l2)).then(|| {
                    if l.ends_with(" HEAD") {
                        status(0, "", "")
                    } else {
                        status(1, "", "")
                    }
                })
            }),
        );
        let stop = stop_of(&r);
        assert!(
            stop.why.contains("#6") && stop.why.contains("another PR"),
            "{stop:?}"
        );
        // The approved head is checked as well, and a sha git does not know is not in the branch.
        let r = run(&prs, |l| {
            (l.contains("merge-base --is-ancestor"))
                .then(|| status(128, "", "fatal: Not a valid commit name"))
        });
        assert!(r.result.is_ok());
    }

    #[test]
    fn the_branch_must_be_the_runs_own_before_each_merge() {
        let prs = [approved(5, 'a', None), approved(6, 'b', None)];
        let n = RefCell::new(0);
        let r = run(&prs, move |l| {
            if l == format!("git -C {W} rev-parse --abbrev-ref HEAD") {
                *n.borrow_mut() += 1;
                // The first PR merges on our branch; then another run takes the worktree.
                if *n.borrow() >= 2 {
                    return Some(Recorder::ok("integration/20261205-0959\n"));
                }
            }
            None
        });
        let stop = stop_of(&r);
        assert!(stop.why.contains("integration/20261205-0959"), "{stop:?}");
        assert_eq!(
            r.calls
                .iter()
                .filter(|c| c.contains("batch.py merge"))
                .count(),
            1
        );
        assert!(!r.calls.iter().any(|c| c.contains("batch.py bump")));
    }

    #[test]
    fn version_diff_ok_accepts_only_two_one_line_changes() {
        let lock = "1\t1\tCargo.lock";
        let toml = "1\t1\tcrates/cityloom_editor/Cargo.toml";
        let diff = "--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-version = \"0.37.0\"\n+version = \"0.38.0\"\n";
        assert!(version_diff_ok("", ""));
        assert!(version_diff_ok(&format!("{lock}\n{toml}\n"), diff));
        assert!(version_diff_ok(&format!("{toml}\n"), diff));
        for numstat in [
            "2\t2\tCargo.lock\n",
            "1\t1\tCargo.toml\n",
            "1\t1\tsrc/lib.rs\n",
            "1\t0\tCargo.lock\n",
            "-\t-\tCargo.lock\n",
            &format!("{lock}\n{lock}\n"),
            &format!("{lock}\n{toml}\n1\t1\tCargo.toml\n"),
            &format!("{lock}\n\n"),
        ] {
            assert!(!version_diff_ok(numstat, diff), "{numstat:?}");
        }
        for bad in [
            "-name = \"x\"\n+name = \"y\"\n",
            "-version = \"1\"\n+edition = \"2\"\n",
            "+version = \"1\"\n+ version = \"2\"\n",
            "-dep = 1\n",
        ] {
            assert!(!version_diff_ok(lock, bad), "{bad:?}");
        }
    }

    #[test]
    fn every_level_none_makes_no_version_commit() {
        let prs = [approved(5, 'a', None), approved(6, 'b', None)];
        let r = run(&prs, |l| match l {
            l if l.contains("batch.py level") => Some(Recorder::ok("none\n")),
            l if l.ends_with("diff --numstat") => Some(Recorder::ok("")),
            l if l.ends_with("diff -U0") => Some(Recorder::ok("")),
            _ => None,
        });
        let batch = r.result.unwrap();
        assert_eq!(batch.version, None);
        assert!(
            !r.calls.iter().any(|c| c.contains(" commit ")),
            "{:?}",
            r.calls
        );
        let check = r
            .calls
            .iter()
            .find(|c| c.contains("check-version.sh"))
            .unwrap();
        assert_eq!(
            check,
            &format!("{W}/scripts/check-version.sh --unchanged {START}")
        );
        let bump = r
            .calls
            .iter()
            .find(|c| c.contains("batch.py bump"))
            .unwrap();
        assert!(bump.ends_with("--level none --level none"), "{bump}");
        // A numeric version asks for the plain check.
        let r = run(&prs, |_| None);
        assert!(
            r.calls
                .iter()
                .any(|c| c == &format!("{W}/scripts/check-version.sh {START}"))
        );
    }

    #[test]
    fn a_version_commit_with_no_version_is_a_stop() {
        let prs = [approved(5, 'a', None)];
        let r = run(&prs, |l| {
            l.contains("batch.py level").then(|| Recorder::ok("none\n"))
        });
        assert!(stop_of(&r).why.contains("no version"), "{:?}", stop_of(&r));
        assert!(!r.calls.iter().any(|c| c.contains(" commit ")));
        // Lines beyond the two version files are a stop as well.
        let r = run(&prs, |l| {
            l.ends_with("diff --numstat")
                .then(|| Recorder::ok("3\t1\tsrc/lib.rs\n"))
        });
        assert!(stop_of(&r).why.contains("version"), "{:?}", stop_of(&r));
        assert!(!r.calls.iter().any(|c| c.contains(" commit ")));
        // And a status that is not clean after the commit.
        let n = RefCell::new(0);
        let r = run(&prs, move |l| {
            if l.ends_with("status --porcelain --untracked-files=normal") {
                *n.borrow_mut() += 1;
                return Some(Recorder::ok("?? stray\n"));
            }
            None
        });
        assert!(
            stop_of(&r).why.contains("stray") || stop_of(&r).why.contains("status"),
            "{:?}",
            stop_of(&r)
        );
        assert!(!r.calls.iter().any(|c| c.contains("check-version.sh")));
    }

    #[test]
    fn the_only_commit_is_the_version_commit_message() {
        let prs = [approved(5, 'a', Some("CLM-1")), approved(6, 'b', None)];
        let r = run(&prs, |_| None);
        r.result.unwrap();
        let commits: Vec<&Cmd> = r
            .cmds
            .iter()
            .filter(|c| c.program == "git" && c.args.iter().any(|a| a == "commit"))
            .collect();
        assert_eq!(commits.len(), 1);
        assert_eq!(
            commits[0].args,
            [
                "-C",
                W,
                "commit",
                "-q",
                "-m",
                "Raise the version to 0.38.0",
                "--",
                "Cargo.lock",
                "crates/cityloom_editor/Cargo.toml"
            ]
        );
        let update = r.cmds.iter().find(|c| c.program == "cargo").unwrap();
        assert_eq!(update.args, ["update", "-q", "-p", "cityloom_editor"]);
        assert_eq!(update.cwd.as_deref(), Some(Path::new(W)));
        // The bump asks for one level per included PR, from the start.
        let bump = r
            .calls
            .iter()
            .find(|c| c.contains("batch.py bump"))
            .unwrap();
        assert!(
            bump.ends_with(&format!(
                "--repo {W} --base {START} --level patch --level patch"
            )),
            "{bump}"
        );
    }

    #[test]
    fn a_stale_worktree_is_removed_only_if_it_is_head_or_integration() {
        let prs = [approved(5, 'a', None)];
        let listing = format!("worktree /m\n\nworktree {W}\nHEAD abc\n");
        for stale_head in ["HEAD", "integration/20261204-0900"] {
            let (listing, first) = (listing.clone(), RefCell::new(true));
            let r = run(&prs, move |l| {
                if l == "git -C /m worktree list --porcelain" {
                    return Some(Recorder::ok(&listing));
                }
                // The stale worktree's branch is asked once, before the new one exists.
                (l == format!("git -C {W} rev-parse --abbrev-ref HEAD") && first.replace(false))
                    .then(|| Recorder::ok(&format!("{stale_head}\n")))
            });
            assert!(r.result.is_ok(), "{stale_head}: {:?}", r.result);
            let remove = r
                .calls
                .iter()
                .position(|c| c == &format!("git -C /m worktree remove --force {W}"))
                .expect("removed");
            let add = r
                .calls
                .iter()
                .position(|c| c.contains("worktree add"))
                .unwrap();
            assert!(remove < add);
        }
        let r = run(&prs, |l| {
            if l == "git -C /m worktree list --porcelain" {
                return Some(Recorder::ok(&format!("worktree /m\n\nworktree {W}\n")));
            }
            (l == format!("git -C {W} rev-parse --abbrev-ref HEAD"))
                .then(|| Recorder::ok("feature/mine\n"))
        });
        assert!(stop_of(&r).why.contains("feature/mine"));
        assert!(!r.calls.iter().any(|c| c.contains("worktree remove")));
        // A worktree whose name only starts the same is not ours.
        let r = run(&prs, |l| {
            (l == "git -C /m worktree list --porcelain")
                .then(|| Recorder::ok(&format!("worktree /m\n\nworktree {W}-old\n")))
        });
        assert!(r.result.is_ok());
        assert!(!r.calls.iter().any(|c| c.contains("worktree remove")));
    }

    #[test]
    fn no_command_uses_a_forbidden_git_verb() {
        let prs = [
            approved(5, 'a', Some("CLM-1")),
            approved(6, 'b', None),
            approved(7, 'c', None),
            approved(8, 'd', None),
        ];
        let (conflict, refused) = (head('b'), head('c'));
        let r = run(&prs, move |l| {
            if l.contains("batch.py merge") && l.contains(&conflict) {
                Some(status(1, "x.rs\n", ""))
            } else if l.contains("batch.py level") && l.contains(&refused) {
                Some(status(1, "something else\n", ""))
            } else {
                None
            }
        });
        r.result.unwrap();
        assert!(r.cmds.len() > 20);
        for cmd in &r.cmds {
            if cmd.program == "git" {
                for arg in &cmd.args {
                    assert!(
                        !matches!(
                            arg.as_str(),
                            "rebase"
                                | "cherry-pick"
                                | "revert"
                                | "--amend"
                                | "merge"
                                | "push"
                                | "reset"
                                | "checkout"
                                | "pull"
                                | "gc"
                        ),
                        "{cmd:?}"
                    );
                }
            } else {
                assert!(
                    matches!(cmd.program.as_str(), "python3" | "test" | "cargo")
                        || cmd.program.ends_with("check-version.sh"),
                    "{cmd:?}"
                );
            }
            // batch.py is run from the main checkout's factory directory, never from the worktree.
            if cmd.program == "python3" {
                assert!(
                    cmd.args[0].starts_with("/m/")
                        && cmd.cwd.as_deref() == Some(Path::new("/m/.claude/factory")),
                    "{cmd:?}"
                );
            }
        }
    }

    #[test]
    fn a_fetch_lock_error_is_retried_a_minute_later_at_most_five_times() {
        let prs = [approved(5, 'a', None)];
        let fails = |n: usize| {
            let count = RefCell::new(0);
            move |l: &str| {
                (l == "git -C /m fetch -q origin" && {
                    *count.borrow_mut() += 1;
                    *count.borrow() <= n
                })
                .then(|| status(1, "", "fatal: cannot lock ref 'refs/remotes/origin/main'"))
            }
        };
        let r = run(&prs, fails(2));
        assert!(r.result.is_ok());
        assert_eq!(r.slept, [Duration::from_secs(60); 2]);
        let r = run(&prs, fails(99));
        assert!(stop_of(&r).why.contains("cannot lock ref"));
        assert_eq!(r.slept.len(), 5);
        // Another failure is a stop at once.
        let r = run(&prs, |l| {
            (l == "git -C /m fetch -q origin").then(|| status(128, "", "fatal: no network"))
        });
        assert!(r.slept.is_empty() && stop_of(&r).step == "step 1");
    }

    #[test]
    fn left_out_reasons_use_the_runbooks_words() {
        let words: Vec<&str> = [
            LeftReason::ConflictsWithBatch,
            LeftReason::HeadMoved,
            LeftReason::NoLongerApproved,
            LeftReason::Major,
            LeftReason::LevelNoneForProductCode,
            LeftReason::ClosingFailed,
            LeftReason::Refused,
        ]
        .iter()
        .map(LeftReason::word)
        .collect();
        assert_eq!(
            words,
            [
                "conflicts with the batch",
                "head moved",
                "no longer approved",
                "major",
                "level none for product code",
                "closing failed",
                "refused"
            ]
        );
    }

    fn ancestry(in_branch: Option<i32>, in_main: Option<i32>) -> impl Fn(&str) -> Option<CmdOut> {
        let moved = head('c');
        move |l| {
            if !(l.contains("merge-base --is-ancestor") && l.contains(&moved)) {
                return None;
            }
            let code = if l.ends_with(" HEAD") {
                in_branch
            } else {
                in_main
            };
            Some(CmdOut {
                stdout: String::new(),
                stderr: "x".into(),
                status: code,
            })
        }
    }

    fn moved_pair() -> (Vec<ApprovedPr>, FakeGh) {
        let prs = vec![approved(5, 'a', None), approved(6, 'b', None)];
        let mut gh = gh_for(&prs);
        gh.views.insert(6, Ok(open(&head('c'))));
        (prs, gh)
    }

    #[test]
    fn the_in_branch_read_fails_closed() {
        for in_branch in [None, Some(2), Some(129), Some(-1)] {
            let (prs, gh) = moved_pair();
            let r = run_with(&prs, gh, sim(ancestry(in_branch, Some(1))));
            assert!(
                stop_of(&r).why.contains("#6"),
                "{in_branch:?}: {:?}",
                r.result
            );
        }
        for in_branch in [Some(1), Some(128)] {
            let (prs, gh) = moved_pair();
            assert!(
                run_with(&prs, gh, sim(ancestry(in_branch, Some(1))))
                    .result
                    .is_ok(),
                "{in_branch:?}"
            );
        }
    }

    #[test]
    fn a_left_out_head_in_the_branch_and_in_main_is_fine_and_an_in_main_error_is_a_stop() {
        let (prs, gh) = moved_pair();
        assert!(
            run_with(&prs, gh, sim(ancestry(Some(0), Some(0))))
                .result
                .is_ok()
        );
        for in_main in [Some(1), Some(128), None] {
            let (prs, gh) = moved_pair();
            let r = run_with(&prs, gh, sim(ancestry(Some(0), in_main)));
            assert!(
                stop_of(&r).why.contains("another PR"),
                "{in_main:?}: {:?}",
                r.result
            );
        }
    }

    #[test]
    fn the_cargo_update_and_the_version_check_run_without_the_tokens_of_the_factory() {
        let prs = [approved(5, 'a', None)];
        let r = run(&prs, |l| {
            (l.ends_with("diff --numstat") || l.ends_with("diff -U0")).then(|| Recorder::ok(""))
        });
        assert!(r.result.is_ok());
        for cmd in [
            r.cmds.iter().find(|c| c.program == "cargo").unwrap(),
            r.cmds
                .iter()
                .find(|c| c.program.ends_with("check-version.sh"))
                .unwrap(),
        ] {
            for name in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "ANTHROPIC_API_KEY",
                "MCP_SENTINEL_TOKEN_NAME",
            ] {
                assert!(
                    cmd.env_remove.contains(&name.to_string()),
                    "{} keeps {name}",
                    cmd.program
                );
            }
        }
    }

    #[test]
    fn a_version_with_nothing_changed_makes_no_commit_and_takes_the_numeric_check() {
        let prs = [approved(5, 'a', None)];
        let r = run(&prs, |l| {
            (l.ends_with("diff --numstat") || l.ends_with("diff -U0")).then(|| Recorder::ok(""))
        });
        assert_eq!(r.result.unwrap().version.as_deref(), Some("0.38.0"));
        assert!(!r.calls.iter().any(|c| c.contains(" commit ")));
        assert!(
            r.calls
                .iter()
                .any(|c| c == &format!("{W}/scripts/check-version.sh {START}"))
        );
    }

    #[test]
    fn only_an_existing_branch_is_waited_for() {
        let prs = [approved(5, 'a', None)];
        let fails = |stderr: &'static str| {
            let first = RefCell::new(true);
            move |l: &str| {
                if l == format!("git -C {W} rev-parse --abbrev-ref HEAD") {
                    // The retry is a minute later: its stamp is one minute on.
                    return Some(Recorder::ok("integration/20261205-1001\n"));
                }
                (l.contains("worktree add") && first.replace(false))
                    .then(|| status(128, "", stderr))
            }
        };
        let r = run(
            &prs,
            fails("fatal: a branch named 'integration/20261205-1000' already exists"),
        );
        assert_eq!(r.result.unwrap().stamp, "20261205-1001");
        assert_eq!(r.slept.len(), 1);
        let r = run(&prs, fails("fatal: '/w/integration' already exists"));
        assert!(stop_of(&r).step == "step 2.3" && r.slept.is_empty());
    }

    #[test]
    fn a_pr_without_a_full_head_is_a_stop_before_anything_runs() {
        for bad in ["abc123", "", &"g".repeat(40), &"a".repeat(41)] {
            let prs = [ApprovedPr {
                head: bad.to_string(),
                ..approved(5, 'a', None)
            }];
            let r = run(&prs, |_| None);
            assert!(
                stop_of(&r).why.contains("full head") && stop_of(&r).step == "step 1",
                "{bad}"
            );
        }
    }

    #[test]
    fn the_pr_fetch_has_the_fetch_timeout_and_stops_say_where_things_are() {
        let prs = [approved(5, 'a', None)];
        let r = run(&prs, |_| None);
        let fetch = r
            .cmds
            .iter()
            .find(|c| c.args.iter().any(|a| a == "refs/pull/5/head"))
            .unwrap();
        assert_eq!(fetch.timeout, FETCH_TIMEOUT);
        let r = run(&prs, |l| {
            l.contains("batch.py bump").then(|| status(1, "no", ""))
        });
        let left = &stop_of(&r).state_left;
        assert!(
            left.contains(W)
                && left.contains("integration/20261205-1000")
                && left.contains("as they are"),
            "{left}"
        );
        let r = run(&prs, |l| {
            l.contains("worktree add")
                .then(|| status(128, "", "fatal: no"))
        });
        let left = &stop_of(&r).state_left;
        assert!(
            left.contains(W) && !left.contains("nothing was changed"),
            "{left}"
        );
    }

    #[test]
    fn a_failed_start_read_names_the_worktree_and_branch_left_in_place() {
        let prs = [approved(5, 'a', None)];
        let r = run(&prs, |l| {
            (l == format!("git -C {W} rev-parse HEAD")).then(|| status(128, "", "fatal: bad"))
        });
        let stop = stop_of(&r);
        assert_eq!(stop.step, "step 2.4");
        assert!(
            stop.state_left.contains(W) && stop.state_left.contains("integration/20261205-1000"),
            "{stop:?}"
        );
        assert!(
            !stop.state_left.contains("no integration branch was made"),
            "{stop:?}"
        );
    }

    #[test]
    fn a_head_must_be_lowercase_hex_of_exactly_40_characters() {
        // gh prints lowercase heads, so an uppercase one is refused as not the head the loop read.
        for bad in [&"a".repeat(39), &"A".repeat(40)] {
            let prs = [ApprovedPr {
                head: bad.to_string(),
                ..approved(5, 'a', None)
            }];
            let r = run(&prs, |_| None);
            assert!(stop_of(&r).why.contains("full head"), "{bad}");
        }
    }

    // ---- Steps 5 to 9 ------------------------------------------------------------------------

    const TIP: &str = "7777777777777777777777777777777777777777";
    const OTHER: &str = "8888888888888888888888888888888888888888";
    const MSHA: &str = "9999999999999999999999999999999999999999";
    const B: u64 = 50;
    const TOKEN: &str = "ghs_TOKENTOKENTOKEN0123456789";

    fn deploy_ok() -> RunSummary {
        RunSummary {
            id: 900,
            status: "completed".into(),
            conclusion: Some("success".into()),
            url: format!("https://github.com/{REPO}/actions/runs/900"),
        }
    }

    fn batch(version: Option<&str>) -> Batch {
        Batch {
            stamp: STAMP.into(),
            start: START.into(),
            included: vec![
                Included {
                    pr: 5,
                    head: head('a'),
                    issue: Some("CLM-1".into()),
                    level: Level::Patch,
                },
                Included {
                    pr: 7,
                    head: head('b'),
                    issue: None,
                    level: Level::Minor,
                },
            ],
            left_out: vec![],
            version: version.map(str::to_string),
        }
    }

    fn commit(i: usize) -> String {
        format!("{:040x}", 0xc0de00 + i)
    }

    /// The answers of a run in which everything goes right, for the commands of steps 5 to 9.
    fn flow_defaults(l: &str, b: &Batch) -> Option<CmdOut> {
        let ok = Recorder::ok;
        let w = format!("git -C {W} ");
        Some(match l {
            "just db" => ok("export DATABASE_URL=postgres://u:p@127.0.0.1:55432/d\n"),
            "npm ci" | "just test" | "just format-check" => ok(""),
            "python3 /m/.claude/factory/factory.py token" => ok(&format!("{TOKEN}\n")),
            "git -C /m rev-parse origin/main" => ok(&format!("{START}\n")),
            l if l == format!("{w}log --first-parent --format=%P | %s {START}..HEAD") => {
                let mut lines = Vec::new();
                for (i, inc) in b.included.iter().enumerate() {
                    let subject = match &inc.issue {
                        Some(issue) => format!("Merge #{} ({issue})", inc.pr),
                        None => format!("Merge #{}", inc.pr),
                    };
                    let first = if i == 0 { START.to_string() } else { commit(i) };
                    lines.push(format!("{first} {} | {subject}", inc.head));
                }
                lines.reverse();
                if let Some(v) = &b.version {
                    let n = b.included.len();
                    lines.insert(0, format!("{} | Raise the version to {v}", commit(n)));
                }
                ok(&format!("{}\n", lines.join("\n")))
            }
            l if l == format!("{w}rev-parse HEAD") => ok(&format!("{TIP}\n")),
            l if l == format!("{w}push origin HEAD:refs/heads/integration/{STAMP}") => ok(""),
            l if l
                == format!(
                    "{w}-c core.quotePath=false diff --name-only --no-renames {START} {TIP}"
                ) =>
            {
                ok("crates/cityloom_editor/src/lib.rs\n")
            }
            l if l.starts_with("gh pr create ") => {
                ok(&format!("https://github.com/{REPO}/pull/{B}\n"))
            }
            l if l.starts_with("gh pr merge ")
                || l.starts_with("gh pr close ")
                || l.starts_with("gh run rerun ") =>
            {
                ok("")
            }
            l if l.starts_with("git -C /m ls-remote ")
                || l.starts_with("git -C /m push origin --delete ") =>
            {
                ok("")
            }
            _ => return None,
        })
    }

    fn check(bucket: &str, name: &str, run: u64) -> CheckLine {
        CheckLine {
            bucket: bucket.into(),
            name: name.into(),
            link: format!("https://github.com/{REPO}/actions/runs/{run}/job/1"),
        }
    }

    fn passing() -> Vec<CheckLine> {
        vec![
            check("pass", "CI", 76),
            check("pass", "SonarCloud analysis", 77),
        ]
    }

    fn review(state: ReviewState) -> Review {
        Review {
            user_id: 1,
            login: "alex".into(),
            user_type: "User".into(),
            association: "OWNER".into(),
            state,
            commit_id: TIP.into(),
            submitted_at: 100,
        }
    }

    fn merged_branch(c: char, branch: &str) -> Result<PrBranch, String> {
        Ok(PrBranch {
            state: "MERGED".into(),
            head: head(c),
            cross_repo: false,
            branch: branch.into(),
        })
    }

    struct Out<T> {
        result: T,
        cmds: Vec<Cmd>,
        calls: Vec<String>,
        slept: Vec<Duration>,
        notes: Vec<u64>,
        scratch: PathBuf,
    }

    impl<T> Out<T> {
        fn has(&self, prefix: &str) -> bool {
            self.calls.iter().any(|c| c.starts_with(prefix))
        }
        fn merges(&self) -> usize {
            self.calls
                .iter()
                .filter(|c| c.starts_with("gh pr merge"))
                .count()
        }
        fn cmd(&self, prefix: &str) -> &Cmd {
            self.cmds
                .iter()
                .find(|c| line_of(c).starts_with(prefix))
                .unwrap_or_else(|| panic!("no `{prefix}` in {:?}", self.calls))
        }
        fn index(&self, prefix: &str) -> usize {
            self.calls
                .iter()
                .position(|c| c.starts_with(prefix))
                .unwrap_or_else(|| panic!("no `{prefix}` in {:?}", self.calls))
        }
    }

    struct Setup {
        b: Batch,
        gh: FakeGh,
        rerun_used: bool,
        rerun_at: Option<i64>,
        approved: Vec<ApprovedPr>,
        over: Over,
        /// The clock of the run: a test advances it from `over`, as time passes during a long step.
        clock: Rc<Cell<i64>>,
        /// Whether Kiln was asked to stop: a test sets it from `over`, as a signal arrives during a step.
        signalled: Rc<Cell<bool>>,
    }

    fn setup(b: Batch) -> Setup {
        let approved: Vec<ApprovedPr> = b
            .included
            .iter()
            .map(|i| ApprovedPr {
                number: i.pr,
                head: i.head.clone(),
                issue: i.issue.clone(),
                login: "alex".into(),
            })
            .collect();
        let mut gh = gh_for(&approved);
        gh.views.insert(B, Ok(open(TIP)));
        gh.checks = Seq::new(vec![Ok((passing(), String::new()))]);
        gh.merge_read = Seq::new(vec![Ok(MergeRead {
            state: "MERGED".into(),
            merge_commit: Some(MSHA.into()),
        })]);
        for i in &b.included {
            gh.branches.insert(
                i.pr,
                Seq::new(vec![merged_branch(
                    i.head.as_bytes()[0] as char,
                    &format!("alex/pr-{}", i.pr),
                )]),
            );
        }
        Setup {
            b,
            gh,
            rerun_used: false,
            rerun_at: None,
            approved,
            over: Box::new(|_| None),
            clock: Rc::new(Cell::new(NOW)),
            signalled: Rc::new(Cell::new(false)),
        }
    }

    impl Setup {
        fn over(mut self, f: impl Fn(&str) -> Option<CmdOut> + 'static) -> Setup {
            self.over = Box::new(f);
            self
        }

        fn go<T>(self, f: impl FnOnce(&Env, &Batch) -> T) -> Out<T> {
            let Setup {
                b,
                gh,
                rerun_used,
                rerun_at,
                approved,
                over,
                clock,
                signalled,
            } = self;
            let clock_now = move || clock.get();
            let asked = signalled.clone();
            let interrupted = move || asked.get();
            let batch_for_defaults = b.clone();
            let shell = sim(move |l| over(l).or_else(|| flow_defaults(l, &batch_for_defaults)));
            let dir = tempfile::tempdir().unwrap();
            let scratch = private_scratch(dir.path()).unwrap();
            let batch_py = BatchPy {
                shell: &shell,
                factory_dir: PathBuf::from("/m/.claude/factory"),
            };
            let slept = RefCell::new(Vec::new());
            let sleep = |d: Duration| slept.borrow_mut().push(d);
            let rerun = FakeRerun {
                used: RefCell::new(rerun_used),
                at: rerun_at,
                notes: RefCell::new(Vec::new()),
            };
            let env = Env {
                shell: &shell,
                gh: &gh,
                batch: &batch_py,
                main_dir: PathBuf::from("/m"),
                worktree: PathBuf::from(W),
                scratch: scratch.clone(),
                clock: &clock_now,
                interrupted: &interrupted,
                sleep: &sleep,
                repo: REPO,
                approved: &approved,
                rerun: &rerun,
                test_timeout: Duration::from_secs(180 * 60),
            };
            let result = f(&env, &b);
            let cmds = shell.calls.borrow().clone();
            let notes = rerun.notes.borrow().clone();
            Out {
                result,
                calls: cmds.iter().map(line_of).collect(),
                cmds,
                slept: slept.into_inner(),
                notes,
                scratch,
            }
        }
    }

    fn stopped(p: &Progress) -> &Stop {
        match p {
            Progress::Stopped(s) => s,
            other => panic!("expected a stop, got {other:?}"),
        }
    }

    // 5.1 to 5.6

    #[test]
    fn a_test_failure_in_the_log_is_red_even_with_a_setup_error_in_it() {
        let r = setup(batch(Some("0.38.0")))
            .over(|l| {
                (l == "just test").then(|| status(101, "test shared::x::t ... FAILED\nconnection refused\ntest result: FAILED. 0 passed; 1 failed\n", ""))
            })
            .go(test_and_push);
        let Err(Progress::Red(red)) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            red.what.contains("just test") && red.what.contains("test result: FAILED"),
            "{}",
            red.what
        );
        assert!(
            red.what.contains("test shared::x::t ... FAILED"),
            "the names of the failed tests: {}",
            red.what
        );
        assert_eq!(red.included, batch(None).included);
        assert!(
            red.state_left.contains("kept") && red.state_left.contains("nothing was pushed"),
            "{}",
            red.state_left
        );
        assert!(!r.has("git -C /w/integration push"));
        // The format check runs too, and a finding of it alone is RED.
        let r = setup(batch(Some("0.38.0")))
            .over(|l| (l == "just format-check").then(|| status(1, "Diff in /w/x.rs:10:\n", "")))
            .go(test_and_push);
        let Err(Progress::Red(red)) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            red.what.contains("Diff in /w/x.rs:10:") && red.what.contains("just format-check"),
            "{}",
            red.what
        );
    }

    #[test]
    fn a_broken_setup_with_no_failing_line_is_a_stop_quoting_the_log_tails() {
        let r = setup(batch(Some("0.38.0")))
            .over(|l| match l {
                "just test" => Some(status(
                    1,
                    "setup\nconnection refused\nno space left on device\n",
                    "",
                )),
                "just format-check" => Some(status(127, "", "just: command not found: cargo-fmt")),
                _ => None,
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        let stop = stopped(p);
        assert!(
            stop.why.contains("no space left on device")
                && stop.why.contains("command not found: cargo-fmt"),
            "{}",
            stop.why
        );
        assert!(!r.has("git -C /w/integration push"));
        // `could not compile` alone and error[E0463] are not a real failure either.
        let r = setup(batch(None))
            .over(|l| {
                (l == "just test").then(|| {
                    status(
                        101,
                        "error[E0463]: can't find crate\ncould not compile `x`\n",
                        "",
                    )
                })
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        stopped(p);
        // A command cut off by its time limit has no exit status and is not a pass.
        let r = setup(batch(None))
            .over(|l| {
                (l == "just test").then(|| CmdOut {
                    stdout: "running\n".into(),
                    stderr: String::new(),
                    status: None,
                })
            })
            .go(test_and_push);
        assert!(
            matches!(&r.result, Err(Progress::Stopped(_))),
            "{:?}",
            r.result
        );
    }

    #[test]
    fn the_tests_run_with_the_configured_timeout_in_the_worktree_with_the_database() {
        let r = setup(batch(Some("0.38.0"))).go(test_and_push);
        assert_eq!(r.result, Ok(Tip(TIP.to_string())));
        let test = r.cmd("just test");
        assert_eq!(test.timeout, Duration::from_secs(180 * 60));
        assert_eq!(test.cwd.as_deref(), Some(Path::new(W)));
        assert!(test.env.contains(&(
            "DATABASE_URL".to_string(),
            "postgres://u:p@127.0.0.1:55432/d".to_string()
        )));
        assert!(
            test.env
                .contains(&("RUSTFLAGS".to_string(), "-D warnings".to_string()))
        );
        assert_eq!(r.cmd("just db").cwd.as_deref(), Some(Path::new("/m")));
        assert_eq!(
            r.cmd("npm ci").cwd.as_deref(),
            Some(Path::new("/w/integration/tests/e2e"))
        );
        assert_eq!(
            r.cmd("just format-check").cwd.as_deref(),
            Some(Path::new(W))
        );
        assert!(
            r.index("just db") < r.index("npm ci")
                && r.index("npm ci") < r.index("git -C /w/integration log")
                && r.index("just test") < r.index("just format-check")
        );
    }

    #[test]
    fn the_setup_and_test_commands_run_without_the_tokens_of_the_factory() {
        let r = setup(batch(Some("0.38.0"))).go(test_and_push);
        assert_eq!(r.result, Ok(Tip(TIP.to_string())));
        for line in ["just db", "npm ci", "just test", "just format-check"] {
            let removed = &r.cmd(line).env_remove;
            for name in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "ANTHROPIC_API_KEY",
                "MCP_SENTINEL_TOKEN_NAME",
            ] {
                assert!(removed.contains(&name.to_string()), "{line} keeps {name}");
            }
        }
    }

    #[test]
    fn a_branch_holding_anything_but_the_batch_is_a_stop() {
        let sha = |c: char| head(c);
        let cases: Vec<(&str, String)> = vec![
            (
                "a merge of a head nobody included",
                format!("{} {} | Merge #9\n", START, sha('f')),
            ),
            ("a plain commit", format!("{} | Fix something\n", START)),
            ("nothing at all", String::new()),
            (
                "a version commit that is not the newest",
                format!(
                    "{} {} | Merge #5 (CLM-1)\n{} | Raise the version to 0.38.0\n",
                    commit(1),
                    sha('a'),
                    START
                ),
            ),
        ];
        for (what, log) in cases {
            let r = setup(batch(Some("0.38.0")))
                .over(move |l| {
                    l.contains(" log --first-parent")
                        .then(|| Recorder::ok(&log))
                })
                .go(test_and_push);
            let Err(p) = &r.result else {
                panic!("{what}: {:?}", r.result)
            };
            assert_eq!(stopped(p).step, "step 5.2", "{what}");
            assert!(!r.has("just test"), "{what}");
        }
        // The last line must start from `<start>`.
        let r = setup(batch(None))
            .over(|l| {
                l.contains(" log --first-parent").then(|| {
                    Recorder::ok(&format!(
                        "{} {} | Merge #7\n{} {} | Merge #5 (CLM-1)\n",
                        commit(1),
                        head('b'),
                        commit(9),
                        head('a')
                    ))
                })
            })
            .go(test_and_push);
        assert_eq!(stopped(r.result.as_ref().unwrap_err()).step, "step 5.2");
    }

    #[test]
    fn an_unclean_worktree_after_the_tests_is_a_stop() {
        let r = setup(batch(Some("0.38.0")))
            .over(|l| {
                l.ends_with("status --porcelain --untracked-files=normal")
                    .then(|| Recorder::ok("?? stray.log\n"))
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(stopped(p).step, "step 5.5");
        assert!(stopped(p).why.contains("stray.log"));
        assert!(!r.has("git -C /w/integration push"));
        // A tip that changed while the tests ran is a stop as well.
        let n = Cell::new(0);
        let r = setup(batch(Some("0.38.0")))
            .over(move |l| {
                (l == format!("git -C {W} rev-parse HEAD")).then(|| {
                    n.set(n.get() + 1);
                    Recorder::ok(&format!("{}\n", if n.get() == 1 { TIP } else { OTHER }))
                })
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            stopped(p).why.contains(TIP) && stopped(p).why.contains(OTHER),
            "{}",
            stopped(p).why
        );
        assert!(!r.has("git -C /w/integration push"));
    }

    #[test]
    fn the_push_target_is_only_the_integration_branch() {
        let r = setup(batch(Some("0.38.0"))).go(test_and_push);
        assert_eq!(r.result, Ok(Tip(TIP.to_string())));
        let pushes: Vec<&Cmd> = r
            .cmds
            .iter()
            .filter(|c| c.args.iter().any(|a| a == "push"))
            .collect();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].program, "git");
        assert_eq!(
            pushes[0].args,
            [
                "-C",
                W,
                "push",
                "origin",
                &format!("HEAD:refs/heads/integration/{STAMP}")
            ]
        );
        for a in &pushes[0].args {
            assert!(
                !a.contains("force") && a != "-f" && !a.starts_with('+') && !a.contains("main"),
                "{a}"
            );
        }
        assert!(
            r.index("just test") < r.index("git -C /w/integration push")
                && r.index("just format-check") < r.index("git -C /w/integration push")
        );
    }

    // 5.7 to 5.9

    /// The body of `gh pr create` and the mode of its file, read while the command ran.
    type Seen = Rc<RefCell<(String, u32)>>;

    /// Runs `open_pr`, reading the body file while `gh pr create` runs (it is removed after).
    fn opened(version: Option<&str>) -> (Out<Result<u64, Stop>>, Seen) {
        let seen = Rc::new(RefCell::new((String::new(), 0)));
        let s = Rc::clone(&seen);
        let r = setup(batch(version))
            .over(move |l| {
                if l.starts_with("gh pr create ") {
                    let path = l.split(" --body-file ").nth(1).unwrap().to_string();
                    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                    *s.borrow_mut() = (std::fs::read_to_string(&path).unwrap(), mode);
                }
                None
            })
            .go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        (r, seen)
    }

    #[test]
    fn the_pr_body_has_one_line_per_included_pr_in_merge_order() {
        let (r, seen) = opened(Some("0.38.0"));
        assert_eq!(r.result, Ok(B));
        let expected = format!("- #5 {} CLM-1 patch\n- #7 {} minor\n", head('a'), head('b'));
        assert_eq!(seen.borrow().0, expected);
        // The body is not at a path anyone could guess or share: a file of the private scratch, mode 0600.
        assert_eq!(seen.borrow().1, 0o600);
        let create = r.cmd("gh pr create");
        let at = create.args.iter().position(|a| a == "--body-file").unwrap();
        assert!(Path::new(&create.args[at + 1]).starts_with(&r.scratch));
        assert!(
            !Path::new(&create.args[at + 1]).exists(),
            "the body file is removed after the PR is opened"
        );
    }

    #[test]
    fn the_title_follows_the_runbook_for_version_and_no_version() {
        let title_of = |version| {
            let (r, _) = opened(version);
            let create = r.cmd("gh pr create").clone();
            let at = create.args.iter().position(|a| a == "--title").unwrap();
            (create.args[at + 1].clone(), create.args)
        };
        let (title, args) = title_of(Some("0.38.0"));
        assert_eq!(title, "Release 0.38.0: CLM-1, #7");
        assert_eq!(
            args,
            [
                "pr",
                "create",
                "--repo",
                REPO,
                "--base",
                "main",
                "--head",
                &format!("integration/{STAMP}"),
                "--title",
                "Release 0.38.0: CLM-1, #7",
                "--body-file",
                &args[11]
            ]
        );
        assert_eq!(title_of(None).0, "Release: CLM-1, #7");
    }

    #[test]
    fn the_app_token_reaches_only_gh_pr_create_env() {
        let (r, _) = opened(Some("0.38.0"));
        let with_token: Vec<&Cmd> = r
            .cmds
            .iter()
            .filter(|c| c.env.iter().any(|(_, v)| v == TOKEN))
            .collect();
        assert_eq!(with_token.len(), 1);
        assert_eq!(
            (
                with_token[0].program.as_str(),
                with_token[0].args[0].as_str(),
                with_token[0].args[1].as_str()
            ),
            ("gh", "pr", "create")
        );
        assert_eq!(
            with_token[0].env,
            [("GH_TOKEN".to_string(), TOKEN.to_string())]
        );
        assert!(with_token[0].secret_env.contains(&"GH_TOKEN".to_string()));
        for c in &r.cmds {
            assert!(!c.args.iter().any(|a| a.contains(TOKEN)), "{c:?}");
            assert!(!format!("{c:?}").contains(TOKEN), "{c:?}");
        }
        // An error of `gh pr create` that echoes the token does not leak it.
        let failing = setup(batch(Some("0.38.0")))
            .over(|l| {
                l.starts_with("gh pr create ")
                    .then(|| status(1, "", &format!("bad credentials {TOKEN}")))
            })
            .go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        let stop = failing.result.unwrap_err();
        assert!(!format!("{stop:?}").contains(TOKEN), "{stop:?}");
        // Without the App's token nothing is opened.
        let none = setup(batch(Some("0.38.0")))
            .over(|l| {
                (l.starts_with("python3 ") && l.ends_with("token")).then(|| status(1, "", "no key"))
            })
            .go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        assert!(none.result.is_err() && !none.has("gh pr create"));
        // Anything but one PR URL is a stop.
        let odd = setup(batch(None))
            .over(|l| {
                l.starts_with("gh pr create ")
                    .then(|| Recorder::ok("https://example.com/x/pull/9\n"))
            })
            .go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        assert!(odd.result.is_err());
    }

    // 6

    fn red_run(run: u64) -> Vec<CheckLine> {
        vec![
            check("fail", "CI", 76),
            check("fail", "Build", run),
            check("pass", "SonarCloud analysis", 77),
        ]
    }

    const INFRA_LOG: &str = "Run tests\nThe runner has received a shutdown signal.\n";

    #[test]
    fn pending_checks_end_the_pass_as_waiting() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("pending", "CI", 76),
                check("pass", "SonarCloud analysis", 77),
            ],
            String::new(),
        ))]);
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 10 * 60));
        assert_eq!(
            r.result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        assert!(
            r.slept.is_empty(),
            "a pending check never sleeps in the pass"
        );
        assert!(
            !r.calls
                .iter()
                .any(|c| c.contains("--watch") || c.contains("watch")),
            "{:?}",
            r.calls
        );
        assert_eq!(r.merges(), 0);
        // After 120 minutes a pending check is a Stop at CI (main unmoved here).
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("pending", "CI", 76),
                check("pass", "SonarCloud analysis", 77),
            ],
            String::new(),
        ))]);
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 121 * 60));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
        // The 120 minutes count from `since`, so 119 still waits.
        let mut s = setup(batch(None));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("pending", "CI", 76),
                check("pass", "SonarCloud analysis", 77),
            ],
            String::new(),
        ))]);
        assert!(matches!(
            s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 119 * 60))
                .result,
            Progress::Waiting { .. }
        ));
    }

    #[test]
    fn a_required_check_not_listed_waits_for_ten_minutes_of_the_prs_life_and_then_stops() {
        let only_ci = || {
            let mut s = setup(batch(Some("0.38.0")));
            s.gh.checks = Seq::new(vec![Ok((vec![check("pass", "CI", 76)], String::new()))]);
            s
        };
        assert!(matches!(
            only_ci()
                .go(|env, b| wait_ci(env, b, B, TIP, NOW - 3 * 60))
                .result,
            Progress::Waiting { .. }
        ));
        let r = only_ci().go(|env, b| wait_ci(env, b, B, TIP, NOW - 11 * 60));
        assert!(
            stopped(&r.result).why.contains("SonarCloud analysis"),
            "{:?}",
            r.result
        );
    }

    #[test]
    fn no_check_line_is_read_again_five_times_and_then_a_stop_that_never_rebuilds() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Err("gh: HTTP 502".into())]);
        // main has moved, but an unjudged read never rebuilds.
        let r = s
            .over(|l| {
                (l == "git -C /m rev-parse origin/main")
                    .then(|| Recorder::ok(&format!("{OTHER}\n")))
            })
            .go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let stop = stopped(&r.result);
        assert!(stop.why.contains("502"), "{}", stop.why);
        assert_eq!(r.slept, vec![MINUTE; 5]);
        assert!(stop.state_left.contains("open"), "{}", stop.state_left);
        // A good read on the way ends the waiting.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![
            Err("gh: HTTP 502".into()),
            Ok((passing(), String::new())),
        ]);
        s.gh.views.insert(B, Ok(open(TIP)));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert!(matches!(r.result, Progress::Merged(_)), "{:?}", r.result);
        assert_eq!(r.slept[0], MINUTE);
    }

    #[test]
    fn a_failed_check_with_an_infrastructure_log_reruns_once_and_waits() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(1), Ok(2)]));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 30 * 60));
        assert_eq!(
            r.result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        let reruns: Vec<&String> = r
            .calls
            .iter()
            .filter(|c| c.starts_with("gh run rerun"))
            .collect();
        assert_eq!(reruns, [&format!("gh run rerun 77 --failed --repo {REPO}")]);
        assert_eq!(r.notes, [B], "the re-run is recorded in the store");
        assert!(r.index("gh run rerun") > 0 && r.merges() == 0);
        // The CI line is only a summary: its log (run 76) is never read; the same run is rerun once.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("fail", "Build", 77),
                check("fail", "Lint", 77),
                check("pass", "SonarCloud analysis", 78),
            ],
            String::new(),
        ))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(1), Ok(2)]));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(
            r.calls
                .iter()
                .filter(|c| c.starts_with("gh run rerun"))
                .count(),
            1
        );
        // A re-run that has not started when read again is waited for, a minute at a time, at most five times.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(1), Ok(1)]));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
        assert_eq!(r.slept, vec![MINUTE; 5]);
    }

    #[test]
    fn a_second_infrastructure_failure_stops_at_ci() {
        // The store says the re-run is used (an earlier pass): nothing is re-run again.
        let mut s = setup(batch(Some("0.38.0")));
        s.rerun_used = true;
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(1)]));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "step 6, Stop at CI");
        assert!(stop.why.contains("shutdown signal"), "{}", stop.why);
        assert!(!r.has("gh run rerun") && r.merges() == 0 && r.notes.is_empty());
        // A run on its second attempt is a re-run already used, whatever the store says.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(2)]));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
        assert!(!r.has("gh run rerun"));
        // An attempt that cannot be read never allows a re-run.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert!(matches!(r.result, Progress::Stopped(_)) && !r.has("gh run rerun"));
    }

    #[test]
    fn a_log_that_was_not_read_stops_without_a_rebuild_even_if_main_moved() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Err("gh: timeout".into()));
        let r = s
            .over(|l| {
                (l == "git -C /m rev-parse origin/main")
                    .then(|| Recorder::ok(&format!("{OTHER}\n")))
            })
            .go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "step 6, A failed check");
        assert!(!r.has("gh run rerun") && !r.has("gh pr close"));
    }

    #[test]
    fn a_red_check_is_red_and_closes_the_pr_keeping_the_branch() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(
            77,
            Ok("error[E0308]: mismatched types\ntest result: FAILED. 1 failed\n".to_string()),
        );
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let Progress::Red(red) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            red.what.contains("Build") && red.what.contains("test result: FAILED"),
            "{}",
            red.what
        );
        assert_eq!(red.included, batch(None).included);
        assert!(
            red.state_left.contains(&format!("#{B}")) && red.state_left.contains("kept"),
            "{}",
            red.state_left
        );
        let close = r.cmd("gh pr close");
        assert_eq!(close.args, ["pr", "close", "50", "--repo", REPO]);
        assert!(!r.calls.iter().any(|c| c.contains("--delete-branch")));
        // The failure of the CI summary alone is RED without a log; a failed close says so.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("fail", "CI", 76),
                check("pass", "SonarCloud analysis", 77),
            ],
            String::new(),
        ))]);
        let r = s
            .over(|l| {
                l.starts_with("gh pr close")
                    .then(|| status(1, "", "no permission"))
            })
            .go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let Progress::Red(red) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            red.state_left.contains("no permission"),
            "{}",
            red.state_left
        );
        // A link with no run is RED, and so is an empty log that was read.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![CheckLine {
                bucket: "fail".into(),
                name: "Build".into(),
                link: "https://elsewhere/x".into(),
            }],
            String::new(),
        ))]);
        assert!(matches!(
            s.go(|env, b| wait_ci(env, b, B, TIP, NOW)).result,
            Progress::Red(_)
        ));
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(String::new()));
        assert!(matches!(
            s.go(|env, b| wait_ci(env, b, B, TIP, NOW)).result,
            Progress::Red(_)
        ));
    }

    #[test]
    fn stop_at_ci_with_main_moved_rebuilds() {
        let odd = || {
            let mut s = setup(batch(Some("0.38.0")));
            s.gh.checks = Seq::new(vec![Ok((
                vec![
                    check("weird", "CI", 76),
                    check("pass", "SonarCloud analysis", 77),
                ],
                String::new(),
            ))]);
            s
        };
        let r = odd()
            .over(|l| {
                (l == "git -C /m rev-parse origin/main")
                    .then(|| Recorder::ok(&format!("{OTHER}\n")))
            })
            .go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(r.result, Progress::Rebuild { drop: vec![] });
        assert!(r.index("git -C /m fetch") < r.index("git -C /m rev-parse origin/main"));
        // main unmoved: a stop that leaves the integration PR open.
        let r = odd().go(|env, b| wait_ci(env, b, B, TIP, NOW));
        let stop = stopped(&r.result);
        assert!(
            stop.why.contains("weird") && stop.state_left.contains(&format!("#{B}")),
            "{stop:?}"
        );
        assert!(!r.has("gh pr close"));
        // A fetch that fails is a stop, never a rebuild.
        let r = odd()
            .over(|l| {
                (l == "git -C /m fetch -q origin").then(|| status(128, "", "fatal: no route"))
            })
            .go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert!(matches!(r.result, Progress::Stopped(_)));
    }

    #[test]
    fn green_checks_need_a_clean_tip_before_they_go_on_to_step_7() {
        let unknown_then_clean = || {
            let mut s = setup(batch(Some("0.38.0")));
            s.gh.views.insert(
                B,
                Ok(PrState {
                    merge_state: "UNKNOWN".into(),
                    ..open(TIP)
                }),
            );
            s
        };
        let r = unknown_then_clean().go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
        assert_eq!(r.slept, vec![MINUTE; 5]);
        assert_eq!(r.merges(), 0);
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(
            B,
            Ok(PrState {
                head: OTHER.into(),
                ..open(TIP)
            }),
        );
        let r = s.go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
        assert_eq!(r.merges(), 0);
    }

    // 7 to 9

    fn merged_of(p: &Progress) -> &Merged {
        match p {
            Progress::Merged(m) => m,
            other => panic!("expected a merge, got {other:?}"),
        }
    }

    #[test]
    fn merge_runs_only_after_main_unmoved_printed() {
        let r = setup(batch(Some("0.38.0"))).go(|env, b| merge_now(env, b, B, TIP));
        let m = merged_of(&r.result);
        assert_eq!(
            (m.pr, m.version.as_str(), m.merge_sha.as_str()),
            (B, "0.38.0", MSHA)
        );
        assert_eq!(m.included, batch(None).included);
        assert!(m.left_out.is_empty() && m.state_left.is_empty());
        assert_eq!(r.merges(), 1);
        let merge = r.cmd("gh pr merge");
        assert_eq!(merge.program, "gh");
        assert_eq!(
            merge.args,
            [
                "pr",
                "merge",
                "50",
                "--repo",
                REPO,
                "--merge",
                "--match-head-commit",
                TIP,
                "--delete-branch"
            ]
        );
        for banned in ["--admin", "--auto", "--squash", "--rebase"] {
            assert!(!merge.args.iter().any(|a| a == banned));
        }
        // As the person: neither token reaches the command, and none is given to it.
        assert!(
            merge.env_remove.contains(&"GH_TOKEN".to_string())
                && merge.env_remove.contains(&"GITHUB_TOKEN".to_string())
        );
        assert!(merge.env.is_empty());
        // Right before it: the fetch and the read of main, in that order, after the PR reads of 7.
        let at = r.index("gh pr merge");
        assert_eq!(
            &r.calls[at - 2..at],
            [
                "git -C /m fetch -q origin",
                "git -C /m rev-parse origin/main"
            ]
        );
        // No version: the report says so in the runbook's words.
        let r = setup(batch(None)).go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(merged_of(&r.result).version, "no version");
        // A fetch that fails, or a read of main that fails, is a stop and never a merge.
        let r = setup(batch(None))
            .over(|l| (l == "git -C /m rev-parse origin/main").then(|| status(128, "", "fatal")))
            .go(|env, b| merge_now(env, b, B, TIP));
        assert!(matches!(r.result, Progress::Stopped(_)) && r.merges() == 0);
    }

    #[test]
    fn main_moving_between_7_2_and_8_never_merges() {
        let n = Cell::new(0);
        let r = setup(batch(Some("0.38.0")))
            .over(move |l| {
                (l == "git -C /m rev-parse origin/main").then(|| {
                    n.set(n.get() + 1);
                    Recorder::ok(&format!("{}\n", if n.get() == 1 { START } else { OTHER }))
                })
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(r.result, Progress::Rebuild { drop: vec![] });
        assert_eq!(r.merges(), 0);
        // main already moved at 7.2.
        let r = setup(batch(Some("0.38.0")))
            .over(|l| {
                (l == "git -C /m rev-parse origin/main")
                    .then(|| Recorder::ok(&format!("{OTHER}\n")))
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(r.result, Progress::Rebuild { drop: vec![] });
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn a_running_main_deploy_ends_the_pass_as_waiting_and_a_red_main_stops() {
        let mut s = setup(batch(Some("0.38.0")));
        let running = RunSummary {
            status: "in_progress".into(),
            conclusion: None,
            ..deploy_ok()
        };
        s.gh.postsubmit = Seq::new(vec![Ok(running), Ok(deploy_ok())]);
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        // The pass does not hold the lock for the deploy: it waits for the next pass, and merges nothing.
        assert_eq!(
            r.result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        assert!(!r.has("gh run watch"), "{:?}", r.calls);
        assert_eq!(r.merges(), 0);
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.postsubmit = Seq::new(vec![Ok(RunSummary {
            conclusion: Some("failure".into()),
            ..deploy_ok()
        })]);
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(stopped(&r.result).step, "step 7.1");
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn a_review_requesting_changes_on_the_integration_pr_is_a_stop() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.reviews
            .insert(B, Ok(vec![review(ReviewState::ChangesRequested)]));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "step 7.3");
        assert!(stop.why.contains("alex"), "{}", stop.why);
        assert_eq!(r.merges(), 0);
        // A read of the reviews that fails is a stop too.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.reviews.insert(B, Err("gh: HTTP 500".into()));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        assert!(matches!(r.result, Progress::Stopped(_)) && r.merges() == 0);
        // So is an integration PR that is not the exact `OPEN false main <tip> CLEAN`.
        for bad in [
            PrState {
                is_draft: true,
                ..open(TIP)
            },
            PrState {
                base: "dev".into(),
                ..open(TIP)
            },
            PrState {
                head: OTHER.into(),
                ..open(TIP)
            },
            PrState {
                merge_state: "BLOCKED".into(),
                ..open(TIP)
            },
        ] {
            let mut s = setup(batch(Some("0.38.0")));
            s.gh.views.insert(B, Ok(bad));
            let r = s.go(|env, b| merge_now(env, b, B, TIP));
            assert_eq!(stopped(&r.result).step, "step 7.3");
            assert_eq!(r.merges(), 0);
        }
        // UNKNOWN is read again from 7.1, at most five times.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(
            B,
            Ok(PrState {
                merge_state: "UNKNOWN".into(),
                ..open(TIP)
            }),
        );
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(stopped(&r.result).step, "step 7.3");
        assert_eq!(r.slept, vec![MINUTE; 5]);
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn a_dropped_included_pr_goes_to_rebuild_without_it() {
        let dropped = |s: Setup| s.go(|env, b| merge_now(env, b, B, TIP));
        // Its head moved.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(7, Ok(open(&head('z'))));
        let r = dropped(s);
        let Progress::Rebuild { drop } = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(drop.len(), 1);
        assert_eq!((drop[0].pr, drop[0].reason.word()), (7, "head moved"));
        assert!(drop[0].output.contains(&head('z')), "{:?}", drop[0]);
        assert_eq!(r.merges(), 0);
        // Changes requested on it, and a draft, are no longer approved; both are judged before any rebuild.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.reviews
            .insert(5, Ok(vec![review(ReviewState::ChangesRequested)]));
        s.gh.views.insert(
            7,
            Ok(PrState {
                is_draft: true,
                ..open(&head('b'))
            }),
        );
        let r = dropped(s);
        let Progress::Rebuild { drop } = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(
            drop.iter()
                .map(|d| (d.pr, d.reason.word()))
                .collect::<Vec<_>>(),
            [(5, "no longer approved"), (7, "no longer approved")]
        );
        // Off the approved list, or on it with another head.
        let mut s = setup(batch(Some("0.38.0")));
        s.approved.retain(|a| a.number != 5);
        s.approved.iter_mut().find(|a| a.number == 7).unwrap().head = head('y');
        let r = dropped(s);
        let Progress::Rebuild { drop } = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(
            drop.iter()
                .map(|d| (d.pr, d.reason.word()))
                .collect::<Vec<_>>(),
            [(5, "no longer approved"), (7, "head moved")]
        );
        // A read of an included PR that fails is a stop, never a drop.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(5, Err("gh: boom".into()));
        let r = dropped(s);
        assert_eq!(stopped(&r.result).step, "step 7.4");
        assert_eq!(r.merges(), 0);
    }

    /// What GitHub keeps of an approval that was dismissed: the same entry, its state changed in place
    /// (no later entry says so).
    fn dismissed_approval(head: &str) -> Vec<Review> {
        let json = format!(
            r#"[{{"user":{{"id":1,"login":"alex","type":"User"}},"state":"DISMISSED","author_association":"OWNER","commit_id":"{head}","submitted_at":"2026-12-05T09:00:00Z"}}]"#
        );
        kiln_core::approval::parse_reviews(&json).unwrap()
    }

    #[test]
    fn an_approval_dismissed_since_the_pass_read_it_drops_the_pr_at_7_4() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.reviews.insert(7, Ok(dismissed_approval(&head('b'))));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let Progress::Rebuild { drop } = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(
            drop.iter()
                .map(|d| (d.pr, d.reason.word()))
                .collect::<Vec<_>>(),
            [(7, "no longer approved")]
        );
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn only_a_person_who_is_not_the_author_keeps_a_pr_at_7_4() {
        let approving = |login: &str, user_type: &str, association: &str, head: &str| {
            vec![Review {
                user_id: 9,
                login: login.into(),
                user_type: user_type.into(),
                association: association.into(),
                state: ReviewState::Approved,
                commit_id: head.into(),
                submitted_at: 100,
            }]
        };
        // An outside contributor, a bot, the author's own approval, and an approval of an older head.
        for reviews in [
            approving("eve", "User", "CONTRIBUTOR", &head('a')),
            approving("ci[bot]", "Bot", "OWNER", &head('a')),
            approving("author", "User", "OWNER", &head('a')),
            approving("alex", "User", "OWNER", &head('z')),
            Vec::new(),
        ] {
            let mut s = setup(batch(Some("0.38.0")));
            s.gh.reviews.insert(5, Ok(reviews));
            let r = s.go(|env, b| merge_now(env, b, B, TIP));
            let Progress::Rebuild { drop } = &r.result else {
                panic!("{:?}", r.result)
            };
            assert_eq!(
                drop.iter()
                    .map(|d| (d.pr, d.reason.word()))
                    .collect::<Vec<_>>(),
                [(5, "no longer approved")]
            );
            assert_eq!(r.merges(), 0);
        }
        // An author that cannot be read is a stop, never a merge.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.authors.insert(5, Err("gh: HTTP 500".into()));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "step 7.4");
        assert!(stop.why.contains("#5"), "{}", stop.why);
        assert_eq!(r.merges(), 0);
    }

    // A signal during a run: nothing that cannot be undone starts after it.

    /// A shell that sets the signal when the command is run, and kills it as the real one does.
    fn signalled_at(s: Setup, prefix: &'static str) -> Setup {
        let flag = s.signalled.clone();
        s.over(move |l| {
            l.starts_with(prefix).then(|| {
                flag.set(true);
                CmdOut {
                    stdout: String::new(),
                    stderr: crate::shared::shell::INTERRUPTED_MARK.to_string(),
                    status: None,
                }
            })
        })
    }

    #[test]
    fn a_signal_during_the_test_run_pushes_nothing_and_is_no_broken_setup() {
        let r = signalled_at(setup(batch(Some("0.38.0"))), "just test").go(test_and_push);
        let Err(Progress::Idle { why }) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            why.contains("stopped by signal, nothing merged") && why.contains("nothing was pushed"),
            "{why}"
        );
        assert!(
            !r.calls
                .iter()
                .any(|c| c.contains(" push ") || c.starts_with("gh pr ")),
            "{:?}",
            r.calls
        );
        // A signal that arrives while the setup runs, or just before the push, stops it the same way.
        for at in ["just db", "npm ci", "just format-check"] {
            let r = signalled_at(setup(batch(Some("0.38.0"))), at).go(test_and_push);
            assert!(
                matches!(&r.result, Err(Progress::Idle { .. })),
                "{at}: {:?}",
                r.result
            );
            assert!(
                !r.calls.iter().any(|c| c.contains(" push ")),
                "{at}: {:?}",
                r.calls
            );
        }
    }

    #[test]
    fn a_signal_before_the_pr_is_created_creates_nothing() {
        let s = setup(batch(Some("0.38.0")));
        s.signalled.set(true);
        let r = s.go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        let stop = r.result.as_ref().unwrap_err();
        assert!(
            stop.why.contains("stopped by signal, nothing merged"),
            "{stop:?}"
        );
        assert!(
            stop.state_left.contains("is on origin")
                && stop.state_left.contains("no integration PR was opened"),
            "{stop:?}"
        );
        assert!(!r.has("gh pr create"), "{:?}", r.calls);
    }

    #[test]
    fn a_signal_before_the_merge_waits_with_the_pr_open_and_never_merges() {
        // It arrives while the checks of 7.4 are read.
        let s = setup(batch(Some("0.38.0")));
        let flag = s.signalled.clone();
        let r = s
            .over(move |l| {
                (l == "git -C /m fetch -q origin").then(|| {
                    flag.set(true);
                    Recorder::ok("")
                })
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(
            r.result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        assert_eq!(r.merges(), 0);
        // The push, the PR and the merge are the commands a signal does not cut in half.
        let s = setup(batch(Some("0.38.0")));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        assert!(r.cmd("gh pr merge").shielded);
        let r = setup(batch(Some("0.38.0"))).go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
        assert!(r.cmd("gh pr create").shielded);
        let r = setup(batch(Some("0.38.0"))).go(test_and_push);
        assert!(r.cmd("git -C /w/integration push").shielded);
    }

    #[test]
    fn merge_is_reported_even_if_a_later_step_9_read_fails() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.branches.clear();
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let m = merged_of(&r.result);
        assert_eq!(m.merge_sha, MSHA);
        assert!(m.included.is_empty());
        assert_eq!(
            m.left_out
                .iter()
                .map(|l| (l.pr, l.reason.word()))
                .collect::<Vec<_>>(),
            [(5, "closing failed"), (7, "closing failed")]
        );
        assert_eq!(
            r.slept
                .iter()
                .filter(|d| **d == Duration::from_secs(15))
                .count(),
            2 * 20,
            "20 waits of 15 seconds for each PR"
        );
        assert!(!r.has("git -C /m push origin --delete"));
        // A PR that never reads MERGED is left out while the other stays included.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.branches.insert(
            7,
            Seq::new(vec![Ok(PrBranch {
                state: "OPEN".into(),
                head: head('b'),
                cross_repo: false,
                branch: "alex/pr-7".into(),
            })]),
        );
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let m = merged_of(&r.result);
        assert_eq!(m.included.iter().map(|i| i.pr).collect::<Vec<_>>(), [5]);
        assert_eq!(
            (m.left_out[0].pr, m.left_out[0].reason.word()),
            (7, "closing failed")
        );
        assert!(m.left_out[0].output.contains("OPEN"), "{:?}", m.left_out[0]);
        // The merge command failing while GitHub shows MERGED goes on; OPEN null is a refusal; anything else says it does not know.
        let r = setup(batch(None))
            .over(|l| {
                l.starts_with("gh pr merge")
                    .then(|| status(1, "", "some warning"))
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert!(matches!(r.result, Progress::Merged(_)));
        let mut s = setup(batch(None));
        s.gh.merge_read = Seq::new(vec![Ok(MergeRead {
            state: "OPEN".into(),
            merge_commit: None,
        })]);
        let r = s
            .over(|l| {
                l.starts_with("gh pr merge")
                    .then(|| status(1, "", "base branch policy prohibits the merge"))
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        let stop = stopped(&r.result);
        assert!(
            stop.why.contains("base branch policy") && stop.state_left.contains("open"),
            "{stop:?}"
        );
        assert_eq!(r.merges(), 1, "never tried again");
        let mut s = setup(batch(None));
        s.gh.merge_read = Seq::new(vec![Err("gh: down".into())]);
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        assert!(
            stopped(&r.result)
                .why
                .contains("do not know whether it merged")
        );
    }

    fn one_pr(c: char, branch: &str, ls: &'static str) -> Out<Progress> {
        let mut b = batch(Some("0.38.0"));
        b.included.truncate(1);
        let mut s = setup(b);
        s.gh.branches
            .insert(5, Seq::new(vec![merged_branch(c, branch)]));
        s.over(move |l| {
            l.starts_with("git -C /m ls-remote ")
                .then(|| Recorder::ok(ls))
        })
        .go(|env, b| merge_now(env, b, B, TIP))
    }

    fn deletions<T>(r: &Out<T>) -> Vec<&String> {
        r.calls
            .iter()
            .filter(|c| c.starts_with("git -C /m push origin --delete"))
            .collect()
    }

    #[test]
    fn step_9_deletes_only_a_clean_branch_name_whose_tip_is_the_head() {
        let ls = |name: &str, sha: &str| -> &'static str {
            Box::leak(format!("{sha}\trefs/heads/{name}\n").into_boxed_str())
        };
        let r = one_pr('a', "alex/clm-1_fix.2", ls("alex/clm-1_fix.2", &head('a')));
        assert_eq!(
            deletions(&r),
            ["git -C /m push origin --delete alex/clm-1_fix.2"]
        );
        assert_eq!(
            r.cmd("git -C /m ls-remote").args,
            [
                "-C",
                "/m",
                "ls-remote",
                "origin",
                "refs/heads/alex/clm-1_fix.2"
            ]
        );
        assert!(merged_of(&r.result).state_left.is_empty());
        // The branch has moved on origin: left alone, with a line saying why.
        let r = one_pr('a', "alex/x", ls("alex/x", &head('f')));
        assert!(deletions(&r).is_empty());
        assert!(
            merged_of(&r.result).state_left[0].contains("alex/x"),
            "{:?}",
            merged_of(&r.result).state_left
        );
        // The PR's head is not the approved head.
        let r = one_pr('f', "alex/x", ls("alex/x", &head('f')));
        assert!(deletions(&r).is_empty() && !merged_of(&r.result).state_left.is_empty());
        // Names with anything outside letters, digits and . _ / -, or that look like an option, are never deleted.
        for bad in [
            "alex/x y",
            "alex/$(rm)",
            "alex/x;y",
            "a\nb",
            "-rf",
            "alex/x*",
            "alex/é",
            "",
        ] {
            let r = one_pr('a', bad, ls("whatever", &head('a')));
            assert!(deletions(&r).is_empty(), "{bad:?}");
            assert!(!merged_of(&r.result).state_left.is_empty(), "{bad:?}");
        }
        // Already gone: nothing to do and nothing to say.
        let r = one_pr('a', "alex/x", "");
        assert!(deletions(&r).is_empty() && merged_of(&r.result).state_left.is_empty());
        // A delete that is refused leaves the branch and says so, and is never tried another way.
        let mut b = batch(Some("0.38.0"));
        b.included.truncate(1);
        let mut s = setup(b);
        s.gh.branches
            .insert(5, Seq::new(vec![merged_branch('a', "alex/x")]));
        let r = s
            .over(|l| {
                if l.starts_with("git -C /m ls-remote ") {
                    Some(Recorder::ok(&format!("{}\trefs/heads/alex/x\n", head('a'))))
                } else if l.starts_with("git -C /m push ") {
                    Some(status(1, "", "remote: protected branch"))
                } else {
                    None
                }
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(deletions(&r).len(), 1);
        assert!(merged_of(&r.result).state_left[0].contains("protected branch"));
    }

    #[test]
    fn step_9_never_deletes_main_factory_evidence_or_integration_branches() {
        for name in [
            "main",
            "factory-evidence",
            "integration/20261205-0900",
            "integration/x",
        ] {
            let ls: &'static str =
                Box::leak(format!("{}\trefs/heads/{name}\n", head('a')).into_boxed_str());
            let r = one_pr('a', name, ls);
            assert!(deletions(&r).is_empty(), "{name}");
            assert!(
                !r.has("git -C /m ls-remote"),
                "{name}: it is not even looked up"
            );
            assert!(merged_of(&r.result).state_left[0].contains(name), "{name}");
        }
        // Nor the integration branch itself by this step: only the included PRs' branches are touched.
        let r = setup(batch(Some("0.38.0"))).go(|env, b| merge_now(env, b, B, TIP));
        assert!(
            !r.calls
                .iter()
                .any(|c| c.contains("push origin --delete") && c.contains("integration"))
        );
    }

    #[test]
    fn a_fork_branch_is_never_deleted() {
        let mut b = batch(Some("0.38.0"));
        b.included.truncate(1);
        let mut s = setup(b);
        s.gh.branches.insert(
            5,
            Seq::new(vec![Ok(PrBranch {
                state: "MERGED".into(),
                head: head('a'),
                cross_repo: true,
                branch: "alex/x".into(),
            })]),
        );
        let r = s
            .over(|l| {
                l.starts_with("git -C /m ls-remote ")
                    .then(|| Recorder::ok(&format!("{}\trefs/heads/alex/x\n", head('a'))))
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert!(deletions(&r).is_empty());
        assert!(!r.has("git -C /m ls-remote"));
        let m = merged_of(&r.result);
        assert!(
            m.state_left.is_empty(),
            "a fork's branch is not ours and needs no line: {:?}",
            m.state_left
        );
        assert_eq!(m.included.len(), 1);
    }

    // Carry-forward

    #[test]
    fn the_scratch_is_a_private_directory_nobody_can_guess() {
        let dir = tempfile::tempdir().unwrap();
        let a = private_scratch(dir.path()).unwrap();
        let b = private_scratch(dir.path()).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with(dir.path()));
        assert_eq!(
            std::fs::metadata(&a).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(private_scratch(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn the_store_remembers_the_one_rerun_of_a_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("t.db")).unwrap();
        let log = StoreRerun {
            store: &store,
            clock: &|| NOW,
        };
        assert_eq!(log.used(B), Ok(false));
        log.note(B).unwrap();
        assert_eq!(log.used(B), Ok(true));
        assert_eq!(log.used(B + 1), Ok(false));
        // The re-run is stamped when it is noted, not when the pass began.
        let later = Cell::new(NOW);
        let log = StoreRerun {
            store: &store,
            clock: &|| later.get(),
        };
        later.set(NOW + 3 * 3600);
        log.note(B + 2).unwrap();
        assert_eq!(log.at(B + 2), Ok(Some(NOW + 3 * 3600)));
    }

    #[test]
    fn patience_and_the_stamp_use_the_clock_when_they_are_read() {
        // `just test` ran for hours before the checks were first read: 121 minutes since the PR was made.
        let late = |s: Setup| {
            let clock = s.clock.clone();
            s.over(move |l| {
                if l.contains("diff --name-only") {
                    clock.set(NOW + 121 * 60);
                }
                None
            })
        };
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("pending", "CI", 76),
                check("pass", "SonarCloud analysis", 77),
            ],
            String::new(),
        ))]);
        let r = late(s).go(|env, b| wait_ci(env, b, B, TIP, NOW));
        assert_eq!(
            stopped(&r.result).step,
            "step 6, Stop at CI",
            "{:?}",
            r.result
        );
        // The batch's stamp is the time its branch is made, read then: the clock says one minute later.
        let prs = [approved(7, 'a', None)];
        let r = run_with_clock(&prs, gh_for(&prs), sim(|_| None), || NOW + 60);
        assert!(
            r.calls
                .iter()
                .any(|c| c.contains("-b integration/20261205-1001")),
            "{:?}",
            r.calls
        );
    }

    // Fix round 1

    #[test]
    fn a_fetch_that_fails_at_step_8_never_merges() {
        let n = Cell::new(0);
        let r = setup(batch(Some("0.38.0")))
            .over(move |l| {
                (l == "git -C /m fetch -q origin").then(|| {
                    n.set(n.get() + 1);
                    // The first is 7.2's; the second is step 8's.
                    if n.get() == 1 {
                        Recorder::ok("")
                    } else {
                        status(128, "", "fatal: no route")
                    }
                })
            })
            .go(|env, b| merge_now(env, b, B, TIP));
        assert_eq!(stopped(&r.result).step, "step 8");
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn a_read_of_an_included_prs_reviews_that_fails_is_a_stop_without_a_merge() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.reviews.insert(5, Err("gh: HTTP 500".into()));
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "step 7.4");
        assert!(stop.why.contains("#5"), "{}", stop.why);
        assert_eq!(r.merges(), 0);
    }

    #[test]
    fn patience_restarts_at_the_rerun() {
        let slow = |used: bool, at: Option<i64>| {
            let mut s = setup(batch(Some("0.38.0")));
            s.rerun_used = used;
            s.rerun_at = at;
            s.gh.checks = Seq::new(vec![Ok((
                vec![
                    check("pending", "CI", 76),
                    check("pass", "SonarCloud analysis", 77),
                ],
                String::new(),
            ))]);
            s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 200 * 60))
        };
        // Created 200 minutes ago, re-run 100 minutes ago: still within the 120 minutes.
        assert!(matches!(
            slow(true, Some(NOW - 100 * 60)).result,
            Progress::Waiting { .. }
        ));
        // The same with no recorded re-run is past the patience.
        assert_eq!(
            stopped(&slow(false, None).result).step,
            "step 6, Stop at CI"
        );
        // A re-run recorded without a time (an older database) changes nothing.
        assert_eq!(stopped(&slow(true, None).result).step, "step 6, Stop at CI");
        // A re-run noted before the PR was created never shortens the patience.
        assert!(matches!(
            {
                let mut s = setup(batch(None));
                s.rerun_at = Some(NOW - 500 * 60);
                s.gh.checks = Seq::new(vec![Ok((
                    vec![
                        check("pending", "CI", 76),
                        check("pass", "SonarCloud analysis", 77),
                    ],
                    String::new(),
                ))]);
                s.go(|env, b| wait_ci(env, b, B, TIP, NOW - 10 * 60)).result
            },
            Progress::Waiting { .. }
        ));
    }

    #[test]
    fn a_push_that_timed_out_is_not_said_to_be_unpushed() {
        let cut = |l: &str| {
            l.contains(" push origin HEAD:").then(|| CmdOut {
                stdout: String::new(),
                stderr: String::new(),
                status: None,
            })
        };
        let r = setup(batch(Some("0.38.0"))).over(cut).go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        let left = &stopped(p).state_left;
        assert!(
            left.contains("unknown whether") && !left.contains("nothing was pushed"),
            "{left}"
        );
        // A push that was refused outright pushed nothing.
        let r = setup(batch(Some("0.38.0")))
            .over(|l| {
                l.contains(" push origin HEAD:")
                    .then(|| status(1, "", "rejected"))
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(stopped(p).state_left.contains("nothing was pushed"));
    }

    #[test]
    fn a_pr_create_that_timed_out_or_printed_no_url_is_not_said_to_be_unopened() {
        for out in [
            CmdOut {
                stdout: String::new(),
                stderr: String::new(),
                status: None,
            },
            status(0, "created, see the browser\n", ""),
        ] {
            let r = setup(batch(Some("0.38.0")))
                .over(move |l| l.starts_with("gh pr create ").then(|| out.clone()))
                .go(|env, b| open_pr(env, b, &Tip(TIP.to_string())));
            let left = r.result.unwrap_err().state_left;
            assert!(
                left.contains("unknown whether an integration PR was opened"),
                "{left}"
            );
            assert!(!left.contains("no integration PR was opened"), "{left}");
        }
    }

    #[test]
    fn a_merged_pr_with_an_odd_merge_commit_says_what_was_read() {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.merge_read = Seq::new(vec![Ok(MergeRead {
            state: "MERGED".into(),
            merge_commit: None,
        })]);
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let left = &stopped(&r.result).state_left;
        assert!(
            left.contains("MERGED") && !left.contains("is open"),
            "{left}"
        );
        // A read that failed says it is unknown, not that the PR is open.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.merge_read = Seq::new(vec![Err("gh: down".into())]);
        let r = s.go(|env, b| merge_now(env, b, B, TIP));
        let left = &stopped(&r.result).state_left;
        assert!(
            left.contains("unknown") && !left.contains("is open"),
            "{left}"
        );
    }

    #[test]
    fn a_failed_just_db_does_not_leak_the_database_password() {
        let r = setup(batch(None))
            .over(|l| {
                (l == "just db").then(|| {
                    status(
                        1,
                        "export DATABASE_URL=postgres://u:secretpw@127.0.0.1:55432/d\n",
                        "no docker",
                    )
                })
            })
            .go(test_and_push);
        let Err(p) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(!format!("{p:?}").contains("secretpw"), "{p:?}");
    }

    #[test]
    fn a_batch_with_nothing_included_is_not_merged() {
        let mut b = batch(None);
        b.included.clear();
        let r = setup(b).go(|env, b| merge_now(env, b, B, TIP));
        assert!(matches!(r.result, Progress::Stopped(_)));
        assert_eq!(r.merges(), 0);
    }

    // ---- Resume, rebuild and throw away (Task 11) ----------------------------------------------

    const OLD: u64 = 49;
    const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
    const C2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
    const CREATED: i64 = NOW - 10 * 60;

    fn good_integration() -> IntegrationPr {
        IntegrationPr {
            user_type: "Bot".into(),
            state: "open".into(),
            draft: false,
            base: "main".into(),
            head_repo: REPO.into(),
            head_ref: format!("integration/{STAMP}"),
            head_sha: TIP.into(),
            created_at: CREATED,
        }
    }

    /// The body `open_pr` writes for `batch(..)`, with the CRLF a browser edit may leave.
    fn body_of_batch() -> String {
        format!(
            "- #5 {} CLM-1 patch\r\n- #7 {} minor\r\n",
            head('a'),
            head('b')
        )
    }

    fn resume_setup() -> Setup {
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.integration.insert(B, Ok(good_integration()));
        s.gh.bodies.insert(B, Ok(body_of_batch()));
        s
    }

    /// The answers of a resume in which the branch is exactly the batch.
    fn resume_over(l: &str) -> Option<CmdOut> {
        let ok = Recorder::ok;
        let w = format!("git -C {W} ");
        Some(match l {
            l if l == format!("git -C /m rev-parse origin/integration/{STAMP}") => {
                ok(&format!("{TIP}\n"))
            }
            l if l == format!("git -C /m log --first-parent --format=%H origin/main..{TIP}") => {
                ok(&format!("{C2}\n{C1}\n"))
            }
            l if l == format!("git -C /m rev-parse {C1}^1") => ok(&format!("{START}\n")),
            l if l == format!("git -C /m worktree add --detach {W} {START}") => ok(""),
            l if l == format!("{w}rev-parse --abbrev-ref HEAD") => ok("HEAD\n"),
            l if l == format!("{w}rev-parse HEAD^{{tree}}")
                || l == format!("{w}rev-parse {TIP}^{{tree}}") =>
            {
                ok("3333\n")
            }
            l if l.starts_with(&format!("{w}rev-list --count ")) => ok("3\n"),
            l if l.starts_with(&format!("{w}merge-base --is-ancestor ")) => ok(""),
            l if l == format!("{w}checkout -q -B integration/{STAMP} {TIP}") => ok(""),
            _ => return None,
        })
    }

    /// `special` first, then the answers of a clean resume.
    fn with_resume(
        special: impl Fn(&str) -> Option<CmdOut> + 'static,
    ) -> impl Fn(&str) -> Option<CmdOut> + 'static {
        move |l| special(l).or_else(|| resume_over(l))
    }

    fn resumed(s: Setup) -> Out<Progress> {
        s.go(|env, _| resume(env, B, env.approved))
    }

    fn store_in(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("merge.db")).unwrap()
    }

    fn thrown_away(p: &Progress) -> &Stop {
        match p {
            Progress::ThrownAway(s) => s,
            other => panic!("expected a throw-away, got {other:?}"),
        }
    }

    fn nothing_changed(r: &Out<Progress>) {
        for bad in [
            "git -C /m worktree add",
            "git -C /m worktree remove",
            "gh pr close",
            "python3 /m/.claude/factory/batch.py",
            "git -C /w/integration push",
        ] {
            assert!(!r.has(bad), "`{bad}` ran: {:?}", r.calls);
        }
    }

    #[test]
    fn resume_refuses_a_pr_not_opened_by_a_bot_or_from_a_fork() {
        type Change = fn(&mut IntegrationPr);
        let cases: [(&str, Change); 8] = [
            ("a person's PR", |p| p.user_type = "User".into()),
            ("a fork's PR", |p| p.head_repo = "mallory/cityloom".into()),
            ("a closed PR", |p| p.state = "closed".into()),
            ("a draft", |p| p.draft = true),
            ("another base", |p| p.base = "release".into()),
            ("another branch", |p| p.head_ref = "feature/x".into()),
            ("a stamp that is not a stamp", |p| {
                p.head_ref = "integration/2026-1205".into()
            }),
            ("a head that is not a full sha", |p| {
                p.head_sha = "abc".into()
            }),
        ];
        for (what, change) in cases {
            let mut s = resume_setup();
            let mut pr = good_integration();
            change(&mut pr);
            s.gh.integration.insert(B, Ok(pr));
            let r = resumed(s.over(with_resume(|_| None)));
            assert!(
                stopped(&r.result).step.starts_with("Resume"),
                "{what}: {:?}",
                r.result
            );
            nothing_changed(&r);
        }
        let mut s = resume_setup();
        s.gh.integration.insert(B, Err("gh: HTTP 502".into()));
        let r = resumed(s.over(with_resume(|_| None)));
        assert!(stopped(&r.result).why.contains("502"));
        nothing_changed(&r);
    }

    #[test]
    fn resume_refuses_a_body_with_an_unknown_line() {
        let bad = |c: char| head(c);
        let bodies = [
            format!("- #5 {} CLM-1 patch\n- remember to merge this\n", bad('a')),
            String::new(),
            format!("- #5 {} CLM-1 major\n", bad('a')),
            format!(
                "- #5 {} CLM-1 patch\n- #5 {} CLM-1 patch\n",
                bad('a'),
                bad('b')
            ),
            format!("- #5 {} CLM-1 patch\n", "a".repeat(39)),
            format!("- #5 {} CLM-1 patch\n", "A".repeat(40)),
            format!("- #5 {} CLM-1 patch extra\n", bad('a')),
        ];
        for body in bodies {
            let mut s = resume_setup();
            s.gh.bodies.insert(B, Ok(body.clone()));
            let r = resumed(s.over(with_resume(|_| None)));
            assert!(
                stopped(&r.result).step.starts_with("Resume"),
                "{body:?}: {:?}",
                r.result
            );
            nothing_changed(&r);
        }
        let mut s = resume_setup();
        s.gh.bodies.insert(B, Err("gh: down".into()));
        let r = resumed(s.over(with_resume(|_| None)));
        assert!(matches!(r.result, Progress::Stopped(_)));
        nothing_changed(&r);
    }

    #[test]
    fn resume_proves_the_branch_by_tree_equality() {
        let r = resumed(resume_setup().over(with_resume(|_| None)));
        let Progress::Merged(m) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!((m.pr, m.version.as_str()), (B, "0.38.0"));
        assert_eq!(
            m.included
                .iter()
                .map(|i| (i.pr, i.level))
                .collect::<Vec<_>>(),
            [(5, Level::Patch), (7, Level::Minor)]
        );
        let batch_py = "python3 /m/.claude/factory/batch.py";
        let add = r.index(&format!("git -C /m worktree add --detach {W} {START}"));
        let m5 = r.index(&format!(
            "{batch_py} merge --repo {W} --head {} --message Merge #5 (CLM-1)",
            head('a')
        ));
        let m7 = r.index(&format!(
            "{batch_py} merge --repo {W} --head {} --message Merge #7",
            head('b')
        ));
        let bump = r.index(&format!(
            "{batch_py} bump --repo {W} --base {START} --level patch --level minor"
        ));
        let tree = r.index(&format!("git -C {W} rev-parse HEAD^{{tree}}"));
        let tip_tree = r.index(&format!("git -C {W} rev-parse {TIP}^{{tree}}"));
        let counts = r.index(&format!(
            "git -C {W} rev-list --count HEAD --not {START} {} {}",
            head('a'),
            head('b')
        ));
        let counts_tip = r.index(&format!(
            "git -C {W} rev-list --count {TIP} --not {START} {} {}",
            head('a'),
            head('b')
        ));
        let ancestors = r.index(&format!(
            "git -C {W} merge-base --is-ancestor {} {TIP}",
            head('a')
        ));
        let checkout = r.index(&format!(
            "git -C {W} checkout -q -B integration/{STAMP} {TIP}"
        ));
        let merge = r.index("gh pr merge");
        assert!(add < m5 && m5 < m7 && m7 < bump, "{:?}", r.calls);
        assert!(
            bump < tree
                && tree < tip_tree
                && bump < counts
                && counts < counts_tip
                && bump < ancestors,
            "{:?}",
            r.calls
        );
        assert!(
            tip_tree < checkout
                && counts_tip < checkout
                && ancestors < checkout
                && checkout < merge,
            "{:?}",
            r.calls
        );
        assert!(
            !r.has(&format!("{batch_py} level")),
            "the levels come from the body: {:?}",
            r.calls
        );
        assert!(!r.has("git -C /w/integration push") && !r.has("gh pr create"));
        assert_eq!(
            r.cmd("gh pr merge")
                .args
                .iter()
                .skip_while(|a| *a != "--match-head-commit")
                .nth(1)
                .map(String::as_str),
            Some(TIP)
        );
    }

    #[test]
    fn a_branch_holding_an_extra_commit_is_a_stop() {
        let w = format!("git -C {W} ");
        type Special = Box<dyn Fn(&str) -> Option<CmdOut>>;
        let tip_tree = format!("{w}rev-parse {TIP}^{{tree}}");
        let tip_count = format!("{w}rev-list --count {TIP} ");
        let not_ancestor = format!("{w}merge-base --is-ancestor {} {TIP}", head('b'));
        let cases: [(&str, Special); 3] = [
            (
                "another tree",
                Box::new(move |l| (l == tip_tree).then(|| Recorder::ok("4444\n"))),
            ),
            (
                "another count",
                Box::new(move |l| l.starts_with(&tip_count).then(|| Recorder::ok("4\n"))),
            ),
            (
                "not an ancestor",
                Box::new(move |l| (l == not_ancestor).then(|| status(1, "", ""))),
            ),
        ];
        for (what, special) in cases {
            let r = resumed(resume_setup().over(with_resume(special)));
            let stop = stopped(&r.result);
            assert_eq!(stop.step, "Resume item 8", "{what}");
            assert!(stop.why.contains("did not make"), "{what}: {}", stop.why);
            assert!(stop.state_left.contains("open"), "{}", stop.state_left);
            for bad in ["gh pr merge", "gh pr close", "checkout -q -B"] {
                assert!(
                    !r.has(bad) && !r.calls.iter().any(|c| c.contains(bad)),
                    "{what}: {:?}",
                    r.calls
                );
            }
        }
        // A merge that conflicts or is refused while proving is a stop too.
        let r = resumed(resume_setup().over(with_resume(|l| {
            l.contains("batch.py merge")
                .then(|| status(1, "src/a.rs\n", ""))
        })));
        assert_eq!(stopped(&r.result).step, "Resume item 7");
        assert!(!r.has("gh pr merge") && !r.has("gh pr close"));
    }

    #[test]
    fn a_failed_check_is_judged_before_main_moving_can_rebuild_it_away() {
        let main_moved = |l: &str| {
            (l == "git -C /m rev-parse origin/main").then(|| Recorder::ok(&format!("{OTHER}\n")))
        };
        // A real failure: the proof still runs, then RED; item 6 is skipped, so `main` is not even read.
        let mut s = resume_setup();
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(
            77,
            Ok("error[E0308]: mismatched types\ntest result: FAILED. 1 failed\n".to_string()),
        );
        let r = resumed(s.over(with_resume(main_moved)));
        assert!(matches!(r.result, Progress::Red(_)), "{:?}", r.result);
        assert!(r.has("git -C /m worktree add --detach"));
        assert!(!r.has("git -C /m rev-parse origin/main"), "{:?}", r.calls);
        // A log that was not read is a stop at once: no proof, no rebuild, nothing closed.
        let mut s = resume_setup();
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Err("gh: timeout".into()));
        let r = resumed(s.over(with_resume(main_moved)));
        assert_eq!(stopped(&r.result).step, "step 6, A failed check");
        nothing_changed(&r);
        // An infrastructure failure is re-run first, and the pass waits for the re-run.
        let mut s = resume_setup();
        s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
        s.gh.logs.insert(77, Ok(INFRA_LOG.to_string()));
        s.gh.attempts.insert(77, Seq::new(vec![Ok(1), Ok(2)]));
        let r = resumed(s.over(with_resume(main_moved)));
        assert_eq!(
            r.result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        assert!(r.has("gh run rerun 77 --failed") && r.notes == vec![B]);
        assert!(!r.has("git -C /m worktree add"));
    }

    #[test]
    fn red_is_taken_only_after_the_proof() {
        let red_checks = || {
            let mut s = resume_setup();
            s.gh.checks = Seq::new(vec![Ok((red_run(77), String::new()))]);
            s.gh.logs
                .insert(77, Ok("test result: FAILED. 1 failed\n".to_string()));
            s
        };
        // The proof fails: a stop, and the PR stays open.
        let tip_tree = format!("git -C {W} rev-parse {TIP}^{{tree}}");
        let r = resumed(red_checks().over(with_resume(move |l| {
            (l == tip_tree).then(|| Recorder::ok("4444\n"))
        })));
        assert_eq!(stopped(&r.result).step, "Resume item 8");
        assert!(!r.has("gh pr close"), "{:?}", r.calls);
        // The proof holds: RED closes the PR, keeping its branch, after the comparisons.
        let r = resumed(red_checks().over(with_resume(|_| None)));
        let Progress::Red(red) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(red.what.contains("test result: FAILED"), "{}", red.what);
        assert_eq!(
            red.included.iter().map(|i| i.pr).collect::<Vec<_>>(),
            [5, 7]
        );
        assert!(r.index(&format!("git -C {W} rev-parse {TIP}^{{tree}}")) < r.index("gh pr close"));
        assert_eq!(
            r.cmd("gh pr close").args,
            ["pr", "close", "50", "--repo", REPO]
        );
        assert!(!r.has("gh pr merge") && !r.has("checkout -q -B"));
    }

    #[test]
    fn resume_after_main_moved_rebuilds_without_unlisted_prs() {
        let main_moved = |l: &str| {
            (l == "git -C /m rev-parse origin/main").then(|| Recorder::ok(&format!("{OTHER}\n")))
        };
        let mut s = resume_setup();
        s.approved = vec![ApprovedPr {
            head: head('c'),
            ..approved(5, 'a', Some("CLM-1"))
        }];
        let r = resumed(s.over(with_resume(main_moved)));
        let Progress::Rebuild { drop } = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(
            drop.iter().map(|d| (d.pr, d.reason)).collect::<Vec<_>>(),
            [
                (5, LeftReason::HeadMoved),
                (7, LeftReason::NoLongerApproved)
            ]
        );
        assert!(
            !r.has("git -C /m worktree add"),
            "item 6 comes before the proof: {:?}",
            r.calls
        );
        nothing_changed(&r);
        // Everything still approved: a rebuild with nothing dropped.
        let r = resumed(resume_setup().over(with_resume(main_moved)));
        assert_eq!(r.result, Progress::Rebuild { drop: vec![] });
        // A read of `main` that fails is a stop, not a rebuild.
        let r = resumed(resume_setup().over(with_resume(|l| {
            (l == "git -C /m rev-parse origin/main").then(|| status(128, "", "fatal"))
        })));
        assert!(matches!(r.result, Progress::Stopped(_)));
    }

    #[test]
    fn resume_counts_ci_patience_from_the_prs_creation() {
        let pending = || {
            let mut s = resume_setup();
            s.gh.checks = Seq::new(vec![Ok((
                vec![
                    check("pending", "CI", 76),
                    check("pass", "SonarCloud analysis", 77),
                ],
                String::new(),
            ))]);
            s
        };
        assert_eq!(
            resumed(pending().over(with_resume(|_| None))).result,
            Progress::Waiting {
                pr: B,
                tip: TIP.to_string()
            }
        );
        let mut s = pending();
        s.gh.integration.insert(
            B,
            Ok(IntegrationPr {
                created_at: NOW - 121 * 60,
                ..good_integration()
            }),
        );
        let r = resumed(s.over(with_resume(|_| None)));
        assert_eq!(stopped(&r.result).step, "step 6, Stop at CI");
    }

    fn open_batch(b: &Batch, pr: u64) -> OpenBatch {
        OpenBatch {
            pr,
            stamp: "20261204-0900".into(),
            included: b.included.clone(),
            left_out: vec![],
        }
    }

    #[test]
    fn the_fourth_rebuild_stops_with_three_rebuilds_used_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        store.begin_lineage(46, 1).unwrap();
        for (old, new) in [(46, 47), (47, 48), (48, OLD)] {
            store.note_rebuild(old, new, 2).unwrap();
        }
        let mut lineage = store.lineage_for(OLD).unwrap().unwrap();
        assert_eq!(lineage.rebuilds, 3);
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(OLD, Ok(open(TIP)));
        let r = s
            .over(|l| {
                (l == "git -C /m worktree list --porcelain")
                    .then(|| Recorder::ok(&format!("worktree /m\n\nworktree {W}\nHEAD abc\n\n")))
            })
            .go(|env, b| rebuild(env, &mut lineage, &open_batch(b, OLD), vec![], &mut store));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "Rebuild, three rebuilds used up");
        assert_eq!(
            r.cmd("gh pr close").args,
            ["pr", "close", "49", "--repo", REPO, "--delete-branch"]
        );
        assert!(
            r.has(&format!("git -C /m worktree remove --force {W}"))
                && r.has("git -C /m branch -D integration/20261204-0900")
        );
        assert!(r.index("gh pr close") < r.index("git -C /m worktree remove"));
        for bad in [
            "git -C /m worktree add",
            "python3 /m/.claude/factory/batch.py",
            "gh pr create",
            "just test",
        ] {
            assert!(!r.has(bad), "{bad}: {:?}", r.calls);
        }
        assert_eq!(
            store.lineage_for(OLD).unwrap().unwrap().rebuilds,
            3,
            "a refused rebuild is not counted"
        );
    }

    #[test]
    fn a_rebuild_joins_the_new_pr_to_the_lineage_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        store.begin_lineage(47, 1).unwrap();
        store.note_rebuild(47, 48, 2).unwrap();
        store.note_rebuild(48, OLD, 3).unwrap();
        let mut lineage = store.lineage_for(OLD).unwrap().unwrap();
        assert_eq!(lineage.rebuilds, 2);
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(OLD, Ok(open(TIP)));
        let n = Rc::new(Cell::new(0));
        let r = s
            .over(move |l| {
                (l == format!("git -C {W} rev-parse HEAD")).then(|| {
                    n.set(n.get() + 1);
                    Recorder::ok(&format!("{}\n", if n.get() == 1 { START } else { TIP }))
                })
            })
            .go(|env, b| rebuild(env, &mut lineage, &open_batch(b, OLD), vec![], &mut store));
        let Progress::Merged(m) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(m.pr, B);
        assert!(
            r.index("gh pr close") < r.index("git -C /m worktree add"),
            "the old PR is thrown away first: {:?}",
            r.calls
        );
        assert_eq!(
            r.cmd("gh pr close").args,
            ["pr", "close", "49", "--repo", REPO, "--delete-branch"]
        );
        let joined = store.lineage_for(B).unwrap().unwrap();
        assert_eq!((joined.first_pr, joined.rebuilds), (47, 3));
        assert_eq!(lineage.rebuilds, 3);
        // A rebuild of a PR that is not open is a stop that closes nothing.
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(
            OLD,
            Ok(PrState {
                state: "CLOSED".into(),
                ..open(TIP)
            }),
        );
        let mut lineage = store.lineage_for(B).unwrap().unwrap();
        lineage.rebuilds = 0;
        let r = s.go(|env, b| rebuild(env, &mut lineage, &open_batch(b, OLD), vec![], &mut store));
        assert_eq!(stopped(&r.result).step, "Rebuild");
        assert!(!r.has("gh pr close") && !r.has("git -C /m worktree add"));
    }

    #[test]
    fn nothing_approved_closes_the_pr_and_deletes_the_branch_and_leaves_a_foreign_worktree() {
        let listed = |head: &'static str| {
            move |l: &str| match l {
                "git -C /m worktree list --porcelain" => Some(Recorder::ok(&format!(
                    "worktree /m\n\nworktree {W}\nHEAD abc\n\n"
                ))),
                l if l == format!("git -C {W} rev-parse --abbrev-ref HEAD") => {
                    Some(Recorder::ok(&format!("{head}\n")))
                }
                _ => None,
            }
        };
        let thrown = |s: Setup| s.go(|env, _| nothing_approved(env, B));
        // Its own branch (or a detached HEAD): removed.
        for at in [format!("integration/{STAMP}"), "HEAD".to_string()] {
            let at: &'static str = Box::leak(at.into_boxed_str());
            let r = thrown(resume_setup().over(listed(at)));
            let stop = thrown_away(&r.result);
            assert!(
                stop.step.contains("nothing approved")
                    && stop.why.contains("approved list is empty"),
                "{stop:?}"
            );
            assert_eq!(
                r.cmd("gh pr close").args,
                ["pr", "close", "50", "--repo", REPO, "--delete-branch"]
            );
            assert!(
                r.has(&format!("git -C /m worktree remove --force {W}"))
                    && r.has(&format!("git -C /m branch -D integration/{STAMP}"))
            );
            assert!(
                r.index("gh pr close") < r.index("git -C /m worktree remove")
                    && r.index("git -C /m worktree remove") < r.index("git -C /m branch -D")
            );
        }
        // Someone else's worktree is left, and the report says so.
        let r = thrown(resume_setup().over(listed("feature/other")));
        let stop = thrown_away(&r.result);
        assert!(!r.has("git -C /m worktree remove"), "{:?}", r.calls);
        assert!(
            stop.state_left.contains("feature/other") && stop.state_left.contains("left"),
            "{}",
            stop.state_left
        );
        assert!(r.has(&format!("git -C /m branch -D integration/{STAMP}")));
        // No local branch to delete: go on.
        let r = thrown(resume_setup().over(|l| {
            l.starts_with("git -C /m branch -D")
                .then(|| status(1, "", "error: branch not found"))
        }));
        assert!(thrown_away(&r.result).step.contains("nothing approved"));
        // Not the factory's PR, or a close that fails: nothing deleted.
        let mut s = resume_setup();
        s.gh.integration.insert(
            B,
            Ok(IntegrationPr {
                user_type: "User".into(),
                ..good_integration()
            }),
        );
        let r = thrown(s);
        assert!(stopped(&r.result).step.starts_with("Resume"));
        nothing_changed(&r);
        let r = thrown(resume_setup().over(|l| {
            l.starts_with("gh pr close")
                .then(|| status(1, "", "no permission"))
        }));
        assert!(stopped(&r.result).why.contains("no permission"));
        assert!(!r.has("git -C /m worktree remove") && !r.has("git -C /m branch -D"));
    }

    #[test]
    fn red_keeps_the_integration_branch_and_the_kept_branch_is_in_state_left() {
        let b = batch(Some("0.38.0"));
        let r = setup(b.clone())
            .go(|env, b| red(env, b, Some(B), "just test: test result: FAILED".into()));
        let Progress::Red(got) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(got.included, b.included);
        assert!(
            got.state_left.contains(&format!("#{B}"))
                && got.state_left.contains("kept")
                && got.state_left.contains(STAMP),
            "{}",
            got.state_left
        );
        assert_eq!(
            r.cmd("gh pr close").args,
            ["pr", "close", "50", "--repo", REPO]
        );
        assert!(!r.calls.iter().any(|c| c.contains("--delete-branch")
            || c.contains("branch -D")
            || c.contains("push")));
        // Without a PR: nothing pushed, nothing closed, the local branch kept.
        let r = setup(b).go(|env, b| red(env, b, None, "just test: test result: FAILED".into()));
        let Progress::Red(got) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert!(
            got.state_left.contains("nothing was pushed")
                && got.state_left.contains(&format!("integration/{STAMP}"))
                && got.state_left.contains("kept")
        );
        assert!(r.calls.is_empty(), "{:?}", r.calls);
    }

    #[test]
    fn a_stop_is_recorded_with_redacted_output() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let leaky = Stop {
            step: "Resume item 7".into(),
            why: "fetch of https://bot:hunter2secret@github.com/x failed with ghp_abcdefghijklmnopqrstuvwxyz0123456789ABCD and Bearer sekritvalue".into(),
            state_left: "as it is".into(),
        };
        assert_eq!(note_stop(&store, &leaky, Some(B), Some(TIP), NOW), None);
        let open = store.open_stop().unwrap().expect("a stop is open");
        for secret in [
            "hunter2secret",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789ABCD",
            "sekritvalue",
        ] {
            assert!(!open.reason.contains(secret), "{}", open.reason);
        }
        assert_eq!(
            (
                open.step.as_str(),
                open.integration_pr,
                open.head.as_deref(),
                open.at
            ),
            ("Resume item 7", Some(B), Some(TIP), NOW)
        );
        // A second stop while one is open keeps the first and says so.
        let second = Stop {
            step: "step 6.2".into(),
            why: "another".into(),
            state_left: String::new(),
        };
        let note =
            note_stop(&store, &second, Some(B), None, NOW + 1).expect("the second is reported");
        assert!(note.contains("Resume item 7"), "{note}");
        assert_eq!(store.open_stop().unwrap().unwrap().step, "Resume item 7");
        // Through the dispatch: a stop of a resume is recorded, and says when it is not.
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let mut s = resume_setup();
        s.gh.integration.insert(
            B,
            Err("gh: HTTP 502 for https://bot:pw12345@api.github.com".into()),
        );
        let list = s.approved.clone();
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: list,
                },
            )
        });
        assert!(matches!(r.result, Progress::Stopped(_)), "{:?}", r.result);
        let open = store.open_stop().unwrap().expect("recorded");
        assert!(
            open.reason.contains("502") && !open.reason.contains("pw12345"),
            "{}",
            open.reason
        );
        assert_eq!(open.integration_pr, Some(B));
        let mut s = resume_setup();
        s.gh.integration.insert(B, Err("again".into()));
        let list = s.approved.clone();
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: list,
                },
            )
        });
        assert!(
            stopped(&r.result).state_left.contains("already open"),
            "{:?}",
            r.result
        );
        assert!(
            store.open_stop().unwrap().unwrap().reason.contains("502"),
            "the first stop is kept"
        );
    }

    #[test]
    fn run_dispatch_maps_each_dispatch_row() {
        // No: nothing runs.
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let r = setup(batch(None)).go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::No("the deploy is not clear".into()),
            )
        });
        assert_eq!(
            r.result,
            Progress::Idle {
                why: "the deploy is not clear".into()
            }
        );
        assert!(r.calls.is_empty() && store.open_stop().unwrap().is_none());
        // NothingApproved: thrown away, and not recorded as a stop.
        let r =
            resume_setup().go(|env, _| run_dispatch(env, &mut store, Dispatch::NothingApproved(B)));
        assert!(thrown_away(&r.result).step.contains("nothing approved"));
        assert!(
            r.has("gh pr close 50") && store.open_stop().unwrap().is_none(),
            "a throw-away is no stop"
        );
        // Resume: the proof, then the merge; the lineage of the PR is begun.
        let s = resume_setup().over(with_resume(|_| None));
        let list = s.approved.clone();
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: list,
                },
            )
        });
        assert!(matches!(r.result, Progress::Merged(_)), "{:?}", r.result);
        assert!(
            store.lineage_for(B).unwrap().is_none(),
            "a lineage is begun only when it is needed"
        );
        // Resume with main moved: rebuilt through the store, the new PR joining the lineage (the number is the same here).
        // Batch: built, tested, opened, waited on and merged; its lineage begins at the new PR.
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let s = setup(batch(Some("0.38.0")));
        let list = s.approved.clone();
        let n = Rc::new(Cell::new(0));
        let r = s
            .over(move |l| {
                (l == format!("git -C {W} rev-parse HEAD")).then(|| {
                    n.set(n.get() + 1);
                    Recorder::ok(&format!("{}\n", if n.get() == 1 { START } else { TIP }))
                })
            })
            .go(|env, _| run_dispatch(env, &mut store, Dispatch::Batch(list)));
        let Progress::Merged(m) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(m.pr, B);
        assert!(
            r.index("git -C /m worktree add") < r.index("gh pr create")
                && r.index("gh pr create") < r.index("gh pr merge")
        );
        let lineage = store.lineage_for(B).unwrap().unwrap();
        assert_eq!((lineage.first_pr, lineage.rebuilds), (B, 0));
    }

    #[test]
    fn a_whole_batch_pass_to_merge_and_close_runs_no_forbidden_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let s = setup(batch(Some("0.38.0")));
        let list = s.approved.clone();
        let n = Rc::new(Cell::new(0));
        let r = s
            .over(move |l| {
                (l == format!("git -C {W} rev-parse HEAD")).then(|| {
                    n.set(n.get() + 1);
                    Recorder::ok(&format!("{}\n", if n.get() == 1 { START } else { TIP }))
                })
            })
            .go(|env, _| run_dispatch(env, &mut store, Dispatch::Batch(list)));
        let Progress::Merged(m) = &r.result else {
            panic!("{:?}", r.result)
        };
        // Every command of the pass, from the worktree to the closing of the included PRs.
        assert_eq!((m.pr, r.merges()), (B, 1));
        assert!(r.cmds.len() > 40, "{}", r.cmds.len());
        let (mut pushes, mut merges) = (0, 0);
        for cmd in &r.cmds {
            let words = || cmd.args.iter().map(String::as_str);
            for banned in ["--admin", "--auto", "--squash", "--rebase"] {
                assert!(!words().any(|a| a == banned), "{cmd:?}");
            }
            if cmd.program == "git" && words().any(|a| a == "push") {
                pushes += 1;
                // Never forced, and never to main: the integration branch, or the deletion of an included PR's branch.
                assert!(
                    !words().any(|a| a == "--force"
                        || a == "--force-with-lease"
                        || a == "-f"
                        || a.starts_with('+')
                        || a.starts_with("--force")),
                    "{cmd:?}"
                );
                assert!(
                    !words().any(|a| matches!(a, "main" | "master")
                        || a.ends_with(":main")
                        || a.ends_with("/main")
                        || a.ends_with(":refs/heads/main")),
                    "{cmd:?}"
                );
                assert!(
                    words().any(|a| a == format!("HEAD:refs/heads/integration/{STAMP}"))
                        || words().any(|a| a == "--delete"),
                    "a push that is neither the integration branch nor a deletion: {cmd:?}"
                );
            }
            if cmd.program == "gh"
                && cmd
                    .args
                    .starts_with(&["pr".to_string(), "merge".to_string()])
            {
                merges += 1;
                assert!(
                    cmd.env_remove.contains(&"GH_TOKEN".to_string())
                        && cmd.env_remove.contains(&"GITHUB_TOKEN".to_string()),
                    "{cmd:?}"
                );
                assert!(cmd.env.is_empty(), "{cmd:?}");
            }
        }
        assert!(
            pushes >= 1 && merges == 1,
            "{pushes} pushes, {merges} merges"
        );
    }

    // ---- Fix round 1 ----------------------------------------------------------------------------

    #[test]
    fn a_failed_throw_away_is_recorded_as_a_stop_and_a_good_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        // The close fails: a genuine stop, recorded (so the next pass dispatches nothing).
        let r = resume_setup()
            .over(|l| {
                l.starts_with("gh pr close")
                    .then(|| status(1, "", "no permission"))
            })
            .go(|env, _| run_dispatch(env, &mut store, Dispatch::NothingApproved(B)));
        assert!(
            stopped(&r.result).why.contains("no permission"),
            "{:?}",
            r.result
        );
        let open = store.open_stop().unwrap().expect("recorded");
        assert_eq!(open.integration_pr, Some(B));
        // A refusal of item 1 is recorded too, the first stop kept.
        store.clear_stop(NOW).unwrap();
        let mut s = resume_setup();
        s.gh.integration.insert(
            B,
            Ok(IntegrationPr {
                head_repo: "mallory/cityloom".into(),
                ..good_integration()
            }),
        );
        let r = s.go(|env, _| run_dispatch(env, &mut store, Dispatch::NothingApproved(B)));
        assert!(stopped(&r.result).step.starts_with("Resume"));
        assert!(store.open_stop().unwrap().is_some());
        // A good one records nothing.
        store.clear_stop(NOW).unwrap();
        let r =
            resume_setup().go(|env, _| run_dispatch(env, &mut store, Dispatch::NothingApproved(B)));
        assert!(
            matches!(r.result, Progress::ThrownAway(_)),
            "{:?}",
            r.result
        );
        assert!(store.open_stop().unwrap().is_none());
    }

    #[test]
    fn resume_then_rebuild_closes_the_old_pr_and_the_new_one_joins_the_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let mut s = resume_setup();
        s.gh.views.insert(51, Ok(open(TIP)));
        let list = s.approved.clone();
        let main_reads = Rc::new(Cell::new(0));
        let head_reads = Rc::new(Cell::new(0));
        let rebuilt = Rc::new(Cell::new(false));
        let r = s
            .over(with_resume(move |l| {
                // Once the new worktree is added, it is on its own branch (the resume's proof saw a detached HEAD).
                if l.starts_with("git -C /m worktree add /w/integration -b ") {
                    rebuilt.set(true);
                }
                if rebuilt.get() && l == format!("git -C {W} rev-parse --abbrev-ref HEAD") {
                    return Some(Recorder::ok(&format!("integration/{STAMP}\n")));
                }
                if l == "git -C /m rev-parse origin/main" {
                    main_reads.set(main_reads.get() + 1);
                    // `main` has moved at the resume's read only.
                    return Some(Recorder::ok(&format!(
                        "{}\n",
                        if main_reads.get() == 1 { OTHER } else { START }
                    )));
                }
                if l == format!("git -C {W} rev-parse HEAD") {
                    head_reads.set(head_reads.get() + 1);
                    return Some(Recorder::ok(&format!(
                        "{}\n",
                        if head_reads.get() == 1 { START } else { TIP }
                    )));
                }
                l.starts_with("gh pr create ")
                    .then(|| Recorder::ok(&format!("https://github.com/{REPO}/pull/51\n")))
            }))
            .go(|env, _| {
                run_dispatch(
                    env,
                    &mut store,
                    Dispatch::Resume {
                        number: B,
                        approved: list,
                    },
                )
            });
        let Progress::Merged(m) = &r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(m.pr, 51);
        assert_eq!(
            r.cmd("gh pr close").args,
            ["pr", "close", "50", "--repo", REPO, "--delete-branch"]
        );
        assert!(
            r.index("gh pr close") < r.index("git -C /m worktree add")
                && r.index("git -C /m worktree add") < r.index("gh pr create")
        );
        let new = store.lineage_for(51).unwrap().unwrap();
        assert_eq!((new.first_pr, new.rebuilds), (B, 1));
        assert_eq!(store.lineage_for(B).unwrap().unwrap().rebuilds, 1);
        // A replay of the same pair does not count again.
        assert_eq!(store.note_rebuild(B, 51, NOW).unwrap(), 1);
    }

    #[test]
    fn a_dispatch_list_that_is_not_the_envs_approved_list_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let other = vec![ApprovedPr {
            head: head('c'),
            ..approved(5, 'a', Some("CLM-1"))
        }];
        let s = resume_setup().over(with_resume(|_| None));
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: other.clone(),
                },
            )
        });
        let stop = stopped(&r.result);
        assert!(stop.why.contains("approved list"), "{}", stop.why);
        assert!(r.calls.is_empty(), "{:?}", r.calls);
        assert!(store.open_stop().unwrap().is_some() && store.lineage_for(B).unwrap().is_none());
        store.clear_stop(NOW).unwrap();
        let r =
            setup(batch(None)).go(|env, _| run_dispatch(env, &mut store, Dispatch::Batch(other)));
        assert!(stopped(&r.result).why.contains("approved list"));
        assert!(r.calls.is_empty(), "{:?}", r.calls);
        // The same list in another order is the same list.
        store.clear_stop(NOW).unwrap();
        let s = resume_setup().over(with_resume(|_| None));
        let mut list = s.approved.clone();
        list.reverse();
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: list,
                },
            )
        });
        assert!(matches!(r.result, Progress::Merged(_)), "{:?}", r.result);
    }

    #[test]
    fn a_lineage_is_begun_only_for_a_pr_that_is_the_factorys_own() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let mut s = resume_setup();
        s.gh.integration.insert(
            B,
            Ok(IntegrationPr {
                user_type: "User".into(),
                ..good_integration()
            }),
        );
        let list = s.approved.clone();
        let r = s.go(|env, _| {
            run_dispatch(
                env,
                &mut store,
                Dispatch::Resume {
                    number: B,
                    approved: list,
                },
            )
        });
        assert!(matches!(r.result, Progress::Stopped(_)));
        assert!(store.lineage_for(B).unwrap().is_none());
    }

    #[test]
    fn resume_stops_when_the_branch_is_not_at_the_prs_head_or_its_start_is_unreadable() {
        let r = resumed(resume_setup().over(with_resume(|l| {
            (l == format!("git -C /m rev-parse origin/integration/{STAMP}"))
                .then(|| Recorder::ok(&format!("{OTHER}\n")))
        })));
        let stop = stopped(&r.result);
        assert_eq!(stop.step, "Resume item 3");
        nothing_changed(&r);
        let r = resumed(resume_setup().over(with_resume(|l| {
            l.starts_with("git -C /m log --first-parent")
                .then(|| status(128, "", "fatal: bad revision"))
        })));
        assert_eq!(stopped(&r.result).step, "Resume item 4");
        nothing_changed(&r);
        let r = resumed(resume_setup().over(with_resume(|l| {
            l.starts_with("git -C /m log --first-parent")
                .then(|| Recorder::ok(""))
        })));
        assert_eq!(stopped(&r.result).step, "Resume item 4");
        let r = resumed(resume_setup().over(with_resume(|l| {
            l.ends_with("^1").then(|| Recorder::ok("not-a-sha\n"))
        })));
        assert_eq!(stopped(&r.result).step, "Resume item 4");
        nothing_changed(&r);
    }

    #[test]
    fn a_cancelled_check_is_judged_like_a_failed_one() {
        let mut s = resume_setup();
        s.gh.checks = Seq::new(vec![Ok((
            vec![
                check("cancel", "Build", 77),
                check("pass", "SonarCloud analysis", 78),
            ],
            String::new(),
        ))]);
        s.gh.logs
            .insert(77, Ok("test result: FAILED. 1 failed\n".to_string()));
        let r = resumed(s.over(with_resume(|_| None)));
        assert!(matches!(r.result, Progress::Red(_)), "{:?}", r.result);
    }

    #[test]
    fn a_stop_while_proving_does_not_say_the_worktree_is_as_it_is() {
        let tip_tree = format!("git -C {W} rev-parse {TIP}^{{tree}}");
        let r = resumed(resume_setup().over(with_resume(move |l| {
            (l == tip_tree).then(|| Recorder::ok("4444\n"))
        })));
        let left = &stopped(&r.result).state_left;
        assert!(
            !left.contains("is as it is") && left.contains("proof"),
            "{left}"
        );
    }

    #[test]
    fn a_rebuild_with_no_pr_left_builds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        store.begin_lineage(OLD, 1).unwrap();
        let mut lineage = store.lineage_for(OLD).unwrap().unwrap();
        let mut s = setup(batch(Some("0.38.0")));
        s.gh.views.insert(OLD, Ok(open(TIP)));
        s.approved.clear();
        let r = s.go(|env, b| rebuild(env, &mut lineage, &open_batch(b, OLD), vec![], &mut store));
        assert_eq!(stopped(&r.result).step, "Rebuild, no PR left");
        assert!(r.has("gh pr close 49") && !r.has("git -C /m worktree add"));
        assert_eq!(store.lineage_for(OLD).unwrap().unwrap().rebuilds, 0);
    }
}
