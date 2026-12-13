//! The merge loop's facts read from GitHub and git: `factory-merge` sections 1 to 3 and the
//! `integrate` agent's reads (`.claude/skills/factory-merge/SKILL.md`, `.claude/agents/integrate.md`).
//!
//! Every read fails closed: a command that fails, an answer cut off or a listing that fills its
//! limit is an `Err` (or `Unreadable`, `None`), never "nothing there". Nothing here writes to
//! GitHub or to git: every `gh` call is checked against an allow-list of reads (`gh_call_allowed`) and
//! every `git` call against an allow-list of verbs (`GIT_VERBS`) before it runs. Fields come from
//! serde, not from `jq` filters.

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use kiln_core::approval::{Review, parse_reviews};
use kiln_core::claude::redact;
use kiln_core::gates::CheckLine;
use kiln_core::merge_plan::{ClosedBatch, MergedBatch, OpenIntegration, parse_batch_body};
use serde_json::Value;

use crate::git::github::GhRunner;
use crate::merge::integrate::{IGh, IntegrationPr, MergeRead, PrBranch};
use crate::shared::shell::{Cmd, CmdOut, RealShell, Shell};
use crate::shared::source::{SourceError, with_retries};

/// The limit of a git read, and of a fetch.
const GIT_READ_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// A `--limit` listing that returns this many may have been cut off.
const LIST_LIMIT: usize = 200;

/// The most items a paginated read accepts; more is an error, never a silent truncation.
const MAX_READ: usize = 3000;

/// Why a PR's reviews are not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewsError {
    /// The read failed (gh, the network, a cut-off or empty answer): nothing was learned.
    Failed(String),
    /// The reviews were read and an entry cannot be parsed (a ghost account): a permanent condition
    /// of that PR, whose approvals and requests for changes cannot all be known.
    Unparseable(String),
}

impl std::fmt::Display for ReviewsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewsError::Failed(e) | ReviewsError::Unparseable(e) => f.write_str(e),
        }
    }
}

/// A PR as `gh pr view` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrState {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub is_draft: bool,
    pub base: String,
    /// The full head sha.
    pub head: String,
    /// `mergeStateStatus`: `CLEAN`, `UNKNOWN`, `BEHIND`, ...
    pub merge_state: String,
}

/// A workflow run, as `gh run list` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub id: u64,
    pub status: String,
    /// `None` while the run has none.
    pub conclusion: Option<String>,
    pub url: String,
}

/// The reads of the merge loop. Every git command (`fetch`, `ls-remote`, `diff`, `merge-base`)
/// runs in the one main checkout `main_dir`.
pub struct MergeReads<R: GhRunner> {
    repo: String,
    base: String,
    runner: R,
    main_dir: PathBuf,
    /// The closed PRs of the base branch, read once: a `MergeReads` serves one pass, so the list
    /// is never older than the pass that made it.
    closed: RefCell<Option<Vec<Value>>>,
    /// Runs git, with a time limit on each command.
    shell: Box<dyn Shell>,
}

impl<R: GhRunner> MergeReads<R> {
    /// `repo` is `owner/name` and `base` a branch name, both made of safe characters, so that
    /// they can be put into an endpoint or an argument.
    pub fn new(
        repo: String,
        base: String,
        runner: R,
        main_dir: PathBuf,
    ) -> Result<MergeReads<R>, SourceError> {
        let part_ok = |p: &str| {
            !p.is_empty()
                && !p.starts_with('-')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        match repo.split_once('/') {
            Some((owner, name)) if part_ok(owner) && part_ok(name) => {}
            _ => {
                return Err(SourceError::Malformed(format!(
                    "not a repository `owner/name`: {repo:?}"
                )));
            }
        }
        check_branch(&base)?;
        Ok(MergeReads {
            repo,
            base,
            runner,
            main_dir,
            closed: RefCell::new(None),
            shell: Box::new(RealShell {
                interrupted: crate::sandbox::interrupted,
            }),
        })
    }

    /// Runs git through another shell (the tests').
    #[cfg(test)]
    fn with_shell(mut self, shell: Box<dyn Shell>) -> MergeReads<R> {
        self.shell = shell;
        self
    }

    /// Runs `gh` on a read of the allowed kind; anything else is refused before it runs.
    fn gh(&self, parts: &[&str]) -> Result<String, SourceError> {
        let args = strings(parts);
        check_gh(&args)?;
        self.runner.run(&args)
    }

    /// An integration PR's author is the App: `user.type` is `Bot`. A PR whose author cannot be
    /// read is an error, not "not a bot".
    fn is_bot(&self, pr: u64) -> Result<bool, SourceError> {
        let text = self.gh(&["api", &format!("repos/{}/pulls/{pr}", self.repo)])?;
        let v = json_of(&text)?;
        let kind = v
            .pointer("/user/type")
            .and_then(Value::as_str)
            .ok_or_else(|| SourceError::Malformed(format!("PR #{pr} has no author type")))?;
        Ok(kind == "Bot")
    }

    /// Every item of a paginated REST list, every page: `gh api --paginate` prints one array per
    /// page, and a page cut off in the middle does not parse. More than `MAX_READ` items is an
    /// error, so that the loop never works from a silently truncated list.
    fn paginated(&self, endpoint: &str, what: &str) -> Result<Vec<Value>, SourceError> {
        let text = self.gh(&["api", "--paginate", endpoint])?;
        let mut all = Vec::new();
        let mut pages = 0;
        for page in serde_json::Deserializer::from_str(&text).into_iter::<Value>() {
            let page = page.map_err(|e| {
                SourceError::Malformed(format!("the {what} are cut off or not JSON: {e}"))
            })?;
            all.extend(
                page.as_array()
                    .ok_or_else(|| {
                        SourceError::Malformed(format!("a page of the {what} is not a list"))
                    })?
                    .iter()
                    .cloned(),
            );
            pages += 1;
        }
        if pages == 0 {
            return Err(SourceError::Malformed(format!("no page of the {what}")));
        }
        if all.len() > MAX_READ {
            return Err(SourceError::Malformed(format!(
                "more than {MAX_READ} {what}; refusing to read them"
            )));
        }
        Ok(all)
    }

    /// Every closed PR of the base branch, every page: what `merged_batches` and
    /// `closed_unmerged_for` select from. No query filter is trusted to narrow it.
    ///
    /// Read once: the list is kept for the life of this `MergeReads` (one pass), so that a pass
    /// with several kept branches reads the whole of it once, not once for each. A failed read is
    /// not kept.
    fn closed_prs(&self) -> Result<Vec<Value>, SourceError> {
        if let Some(list) = self.closed.borrow().as_ref() {
            return Ok(list.clone());
        }
        let list = self.paginated(
            &format!(
                "repos/{}/pulls?state=closed&base={}&per_page=100",
                self.repo, self.base
            ),
            "closed PRs",
        )?;
        *self.closed.borrow_mut() = Some(list.clone());
        Ok(list)
    }

    /// `factory-merge` section 1, **Missing records**: the integration PRs that were merged, from
    /// the same repository, read over REST (`pulls?state=closed`, every page) so that no listing
    /// limit can lose one. `bot` is the author's `user.type`.
    pub fn merged_batches(&self) -> Result<Vec<MergedBatch>, SourceError> {
        let mut batches = Vec::new();
        for pr in &self.closed_prs()? {
            let number = number_of(pr)?;
            if !is_merged(pr)? || !rest_integration_in_this_repo(pr)? {
                continue;
            }
            let merge_commit = text_of(pr, "merge_commit_sha")
                .and_then(|c| check_sha(c).map(|()| c))
                .map_err(|_| {
                    SourceError::Malformed(format!("merged PR #{number} has no merge commit"))
                })?;
            let bot = rest_is_bot(pr)?;
            let lines = if bot {
                parse_batch_body(&rest_body(pr))
                    .map_err(|e| SourceError::Malformed(format!("the body of PR #{number}: {e}")))?
            } else {
                Vec::new()
            };
            batches.push(MergedBatch {
                number,
                url: text_of(pr, "html_url")?.to_string(),
                title: text_of(pr, "title")?.to_string(),
                merge_commit: merge_commit.to_string(),
                bot,
                lines,
            });
        }
        Ok(batches)
    }

    /// Section 1, **Missing red hand-backs**: the `integration/*` branches `origin` still has.
    /// A command that fails is an error, never "no branches". So is a kept branch whose name
    /// `check_branch` rejects: it cannot be passed on safely, and dispatch stays stopped until a
    /// person deletes that branch on `origin`.
    pub fn kept_integration_branches(&self) -> Result<Vec<String>, SourceError> {
        let out = self.git(&ls_remote_args())?;
        let mut branches = Vec::new();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            let malformed = || SourceError::Malformed(format!("unexpected ls-remote line: {line}"));
            let (sha, name) = line.split_once('\t').ok_or_else(malformed)?;
            check_sha(sha)?;
            let branch = name
                .strip_prefix("refs/heads/")
                .filter(|b| b.starts_with("integration/"))
                .ok_or_else(malformed)?;
            check_branch(branch)?;
            branches.push(branch.to_string());
        }
        Ok(branches)
    }

    /// The PRs of the same repository that were closed unmerged with `branch` as head, selected
    /// from the whole closed list by `head.ref` (a `head=<owner>:<branch>` filter would list
    /// nothing under a wrong owner string, and nothing could tell). A PR that is not the App's
    /// has `bot` false and no lines; a bot's body that does not parse is an error, so that
    /// nothing is dispatched on a batch nobody can read.
    pub fn closed_unmerged_for(&self, branch: &str) -> Result<Vec<ClosedBatch>, SourceError> {
        check_branch(branch)?;
        let mut closed = Vec::new();
        for pr in &self.closed_prs()? {
            let number = number_of(pr)?;
            let merged = is_merged(pr)?;
            if pr.pointer("/head/ref").and_then(Value::as_str) != Some(branch)
                || !rest_same_repo(pr)?
                || merged
            {
                continue;
            }
            let bot = rest_is_bot(pr)?;
            let lines = if bot {
                parse_batch_body(&rest_body(pr)).map_err(|e| {
                    SourceError::Malformed(format!("the body of closed PR #{number}: {e}"))
                })?
            } else {
                Vec::new()
            };
            closed.push(ClosedBatch {
                number,
                url: text_of(pr, "html_url")?.to_string(),
                bot,
                lines,
            });
        }
        Ok(closed)
    }

    /// Section 1, **The open integration PR**. Every same-repository `integration/*` PR counts
    /// (a fork's is ignored); one the App did not open, a read that fails or one that may be cut
    /// off is `Unreadable`, so that nothing is dispatched until a person acts.
    pub fn open_integration(&self) -> OpenIntegration {
        let numbers = match self.open_integration_numbers() {
            Ok(Ok(numbers)) => numbers,
            Ok(Err(not_the_app)) => return OpenIntegration::Unreadable(not_the_app),
            Err(e) => return OpenIntegration::Unreadable(redact(&e.to_string(), &[])),
        };
        match numbers[..] {
            [] => OpenIntegration::None,
            [one] => OpenIntegration::One(one),
            _ => OpenIntegration::Many,
        }
    }

    /// The numbers of the open integration PRs; the inner error says which one is not the App's.
    fn open_integration_numbers(&self) -> Result<Result<Vec<u64>, String>, SourceError> {
        let limit = LIST_LIMIT.to_string();
        let text = self.gh(&[
            "pr",
            "list",
            "--repo",
            &self.repo,
            "--base",
            &self.base,
            "--state",
            "open",
            "--limit",
            &limit,
            "--json",
            "number,headRefName,isCrossRepository",
        ])?;
        let mut numbers = Vec::new();
        for pr in &list_of(&text, "open PRs")? {
            if is_same_repo_integration(pr)? {
                let number = number_of(pr)?;
                if !self.is_bot(number)? {
                    return Ok(Err(format!(
                        "PR #{number} is an integration PR not opened by the App; close it and delete its branch"
                    )));
                }
                numbers.push(number);
            }
        }
        Ok(Ok(numbers))
    }

    /// `gh pr view`: the state, draft flag, base and full head of a PR.
    pub fn pr_view(&self, pr: u64) -> Result<PrState, SourceError> {
        let text = self.gh(&[
            "pr",
            "view",
            &pr.to_string(),
            "--repo",
            &self.repo,
            "--json",
            "state,isDraft,baseRefName,headRefOid,mergeStateStatus",
        ])?;
        let v = json_of(&text)?;
        let head = text_of(&v, "headRefOid")?;
        check_sha(head)?;
        Ok(PrState {
            state: text_of(&v, "state")?.to_string(),
            is_draft: v
                .get("isDraft")
                .and_then(Value::as_bool)
                .ok_or_else(|| SourceError::Malformed("a PR has no isDraft".into()))?,
            base: text_of(&v, "baseRefName")?.to_string(),
            head: head.to_string(),
            merge_state: text_of(&v, "mergeStateStatus")?.to_string(),
        })
    }

    /// Every review of the PR, every page.
    pub fn reviews(&self, pr: u64) -> Result<Vec<Review>, SourceError> {
        let all = self.paginated(
            &format!("repos/{}/pulls/{pr}/reviews", self.repo),
            &format!("reviews of PR #{pr}"),
        )?;
        parse_reviews(&Value::Array(all).to_string()).map_err(SourceError::Malformed)
    }

    /// `reviews`, with the cause of a failure told apart: a review list that could not be read at all
    /// (`Failed`), or one that was read and has an entry that cannot be parsed (`Unparseable`: a
    /// deleted account has no `user`).
    pub fn reviews_checked(&self, pr: u64) -> Result<Vec<Review>, ReviewsError> {
        let all = self
            .paginated(
                &format!("repos/{}/pulls/{pr}/reviews", self.repo),
                &format!("reviews of PR #{pr}"),
            )
            .map_err(|e| ReviewsError::Failed(e.to_string()))?;
        // `parse_reviews` names an entry it cannot read `review <i>: ...`; any other error says the
        // answer as a whole is not a list of reviews.
        parse_reviews(&Value::Array(all).to_string()).map_err(|e| {
            if e.starts_with("review ") {
                ReviewsError::Unparseable(e)
            } else {
                ReviewsError::Failed(e)
            }
        })
    }

    /// `gh pr checks`, as JSON, with its standard error (it says `no checks reported`). The
    /// skill ignores this command's exit status, as `gh` exits non-zero for a failing or pending
    /// check and for none, so it runs on `run_lenient`, which keeps both streams whatever the
    /// status; what is not a list of checks is an error. A missing or null `link` is empty; a
    /// missing `name` or `bucket` is an error.
    pub fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), SourceError> {
        let args = strings(&[
            "pr",
            "checks",
            &pr.to_string(),
            "--repo",
            &self.repo,
            "--json",
            "name,bucket,link",
        ]);
        check_gh(&args)?;
        let (stdout, stderr) = self.runner.run_lenient(&args)?;
        if stdout.trim().is_empty() {
            return Ok((Vec::new(), stderr));
        }
        let list = json_of(&stdout)?;
        let items = list.as_array().ok_or_else(|| {
            SourceError::Malformed("gh pr checks did not answer with a list".into())
        })?;
        let lines = items
            .iter()
            .map(|c| {
                Ok(CheckLine {
                    bucket: text_of(c, "bucket")?.to_string(),
                    name: text_of(c, "name")?.to_string(),
                    link: c
                        .get("link")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            })
            .collect::<Result<Vec<_>, SourceError>>()?;
        Ok((lines, stderr))
    }

    /// Brings `origin/<base>` up to date (`git fetch -q origin <base>`).
    pub fn fetch_base(&self) -> Result<(), SourceError> {
        self.git(&strings(&["fetch", "-q", "origin", &self.base]))
            .map(|_| ())
    }

    /// Brings a PR's head into the main checkout (`git fetch -q origin refs/pull/<pr>/head`).
    pub fn fetch_pr_head(&self, pr: u64) -> Result<(), SourceError> {
        self.git(&fetch_pr_head_args(pr)).map(|_| ())
    }

    /// The files the head changes against `origin/<base>` (`git diff --name-only --no-renames
    /// origin/<base>...<head>`). The caller fetches the head first (`fetch_pr_head`): this does
    /// not, and a head git does not have is an error.
    pub fn changed_files(&self, head: &str) -> Result<Vec<String>, SourceError> {
        check_sha(head)?;
        let out = self.git(&strings(&[
            "-c",
            "core.quotePath=false",
            "diff",
            "--name-only",
            "--no-renames",
            &format!("origin/{}...{head}", self.base),
            "--",
        ]))?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Whether `origin/<base>` holds the head of PR `pr`. It fetches the base and the PR's head
    /// first, so a head that exists only on `origin` is found. `None` when that cannot be told (a
    /// fetch or git failed, the head is unknown): never read as "not in main".
    #[cfg_attr(not(test), expect(dead_code))] // the pass calls `head_in_main_said`; only the tests call this wrapper
    pub fn head_in_main(&self, pr: u64, head: &str) -> Option<bool> {
        self.head_in_main_said(pr, head).0
    }

    /// `head_in_main`, and what the check printed (`ancestor 0`, `ancestor 1`, or why it could
    /// not be told): the output a report quotes.
    pub fn head_in_main_said(&self, pr: u64, head: &str) -> (Option<bool>, String) {
        self.ancestor_said(pr, head, &format!("origin/{}", self.base))
    }

    /// Whether the integration PR's merge commit holds the head of PR `pr`
    /// (`git merge-base --is-ancestor`), after the same fetches; `None` as `head_in_main`.
    pub fn head_in_merge(&self, pr: u64, head: &str, merge_commit: &str) -> Option<bool> {
        check_sha(merge_commit).ok()?;
        self.ancestor_said(pr, head, merge_commit).0
    }

    fn ancestor_said(&self, pr: u64, head: &str, of: &str) -> (Option<bool>, String) {
        let unread = |why: String| (None, format!("not fetched: {why}"));
        if let Err(e) = check_sha(head) {
            return unread(e.to_string());
        }
        if let Err(e) = self.fetch_base().and_then(|()| self.fetch_pr_head(pr)) {
            return unread(e.to_string());
        }
        let output = match self.git_output(&strings(&["merge-base", "--is-ancestor", head, of])) {
            Ok(o) => o,
            Err(e) => return (None, e.to_string()),
        };
        match output.status {
            Some(0) => (Some(true), "ancestor 0".to_string()),
            Some(1) => (Some(false), "ancestor 1".to_string()),
            other => (
                None,
                format!("ancestor {other:?}: {}", redact(output.stderr.trim(), &[])),
            ),
        }
    }

    /// The newest Postsubmit run on the base branch. No run at all is an error.
    pub fn postsubmit_latest(&self) -> Result<RunSummary, SourceError> {
        let text = self.gh(&[
            "run",
            "list",
            "--repo",
            &self.repo,
            "--branch",
            &self.base,
            "--workflow",
            "postsubmit.yml",
            "--limit",
            "1",
            "--json",
            "databaseId,status,conclusion,url",
        ])?;
        let list = json_of(&text)?;
        let run = list
            .as_array()
            .ok_or_else(|| SourceError::Malformed("gh did not answer with a list".into()))?
            .first()
            .ok_or_else(|| SourceError::Malformed("no Postsubmit run on the base branch".into()))?;
        Ok(RunSummary {
            id: run
                .get("databaseId")
                .and_then(Value::as_u64)
                .ok_or_else(|| SourceError::Malformed("a run has no databaseId".into()))?,
            status: text_of(run, "status")?.to_string(),
            conclusion: run
                .get("conclusion")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string),
            url: text_of(run, "url")?.to_string(),
        })
    }

    /// The base branch's name.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// One field of `gh pr view <pr> --json <field>`; the answer is an object that has the field.
    fn pr_field(&self, pr: u64, field: &str) -> Result<Value, SourceError> {
        let text = self.gh(&[
            "pr",
            "view",
            &pr.to_string(),
            "--repo",
            &self.repo,
            "--json",
            field,
        ])?;
        let v = json_of(&text)?;
        v.get(field)
            .cloned()
            .ok_or_else(|| SourceError::Malformed(format!("PR #{pr} has no {field}")))
    }

    /// The login of a PR's author (`gh pr view --json author`).
    pub fn pr_author(&self, pr: u64) -> Result<String, SourceError> {
        let author = self.pr_field(pr, "author")?;
        Ok(text_of(&author, "login")
            .map_err(|_| SourceError::Malformed(format!("PR #{pr} has no author login")))?
            .to_string())
    }

    /// A PR's web address.
    pub fn pr_url(&self, pr: u64) -> Result<String, SourceError> {
        self.pr_field(pr, "url")?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| SourceError::Malformed(format!("PR #{pr} has no url")))
    }

    /// `gh run view <run> --log-failed`: whatever it printed. A run whose log cannot be read is an error.
    fn run_log_failed(&self, run: u64) -> Result<String, SourceError> {
        self.gh(&[
            "run",
            "view",
            &run.to_string(),
            "--repo",
            &self.repo,
            "--log-failed",
        ])
    }

    fn run_attempt_read(&self, run: u64) -> Result<u32, SourceError> {
        let text = self.gh(&[
            "run",
            "view",
            &run.to_string(),
            "--repo",
            &self.repo,
            "--json",
            "attempt",
        ])?;
        let attempt = json_of(&text)?
            .get("attempt")
            .and_then(Value::as_u64)
            .filter(|a| *a >= 1)
            .and_then(|a| u32::try_from(a).ok());
        attempt.ok_or_else(|| SourceError::Malformed(format!("run {run} has no attempt")))
    }

    /// A git command that must succeed, tried again while git is locked.
    fn git(&self, args: &[String]) -> Result<String, SourceError> {
        with_retries(Duration::from_secs(1), || {
            let output = self.git_output(args)?;
            if output.status != Some(0) {
                return Err(SourceError::Command(format!(
                    "git {} failed: {}",
                    args.join(" "),
                    redact(output.stderr.trim(), &[])
                )));
            }
            Ok(output.stdout)
        })
    }

    /// The one place git is run, in the main checkout: only a verb of `GIT_VERBS` runs. A fetch has five minutes
    /// and any other read one; a command that runs past its limit (or cannot be run) has no status and is an error.
    fn git_output(&self, args: &[String]) -> Result<CmdOut, SourceError> {
        check_git(args)?;
        let timeout = if args.iter().any(|a| a == "fetch") {
            GIT_FETCH_TIMEOUT
        } else {
            GIT_READ_TIMEOUT
        };
        let dir = self.main_dir.to_string_lossy();
        let mut argv: Vec<&str> = vec!["-C", dir.as_ref()];
        argv.extend(args.iter().map(String::as_str));
        let out = self.shell.run(&Cmd::new("git", &argv, timeout));
        if out.status.is_none() {
            let said = redact(out.stderr.trim(), &[]);
            return Err(SourceError::Command(format!(
                "git {} timed out (after {} s), was interrupted or could not be run: {said}",
                args.join(" "),
                timeout.as_secs()
            )));
        }
        Ok(out)
    }
}

/// The integration run's reads, over the same strict grammar: a read that fails, is cut off or is
/// not what was asked for is an `Err` (the runbook's STOP or `log not read`), never an empty answer.
impl<R: GhRunner> IGh for MergeReads<R> {
    fn pr_view(&self, pr: u64) -> Result<PrState, String> {
        MergeReads::pr_view(self, pr).map_err(text_of_error)
    }
    fn pr_body(&self, pr: u64) -> Result<String, String> {
        // A PR with no description has a null body; a body that was not read is an error.
        match self.pr_field(pr, "body").map_err(text_of_error)? {
            Value::Null => Ok(String::new()),
            Value::String(body) => Ok(body),
            _ => Err(format!("the body of PR #{pr} is not text")),
        }
    }
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, String> {
        MergeReads::reviews(self, pr).map_err(text_of_error)
    }
    fn pr_author(&self, pr: u64) -> Result<String, String> {
        MergeReads::pr_author(self, pr).map_err(text_of_error)
    }
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String> {
        MergeReads::check_lines(self, pr).map_err(text_of_error)
    }
    fn postsubmit_latest(&self) -> Result<RunSummary, String> {
        MergeReads::postsubmit_latest(self).map_err(text_of_error)
    }
    fn failed_log(&self, run: u64) -> Result<String, String> {
        self.run_log_failed(run).map_err(text_of_error)
    }
    fn run_attempt(&self, run: u64) -> Result<u32, String> {
        self.run_attempt_read(run).map_err(text_of_error)
    }
    fn merge_read(&self, pr: u64) -> Result<MergeRead, String> {
        let read = || -> Result<MergeRead, SourceError> {
            let text = self.gh(&[
                "pr",
                "view",
                &pr.to_string(),
                "--repo",
                &self.repo,
                "--json",
                "state,mergeCommit",
            ])?;
            let v = json_of(&text)?;
            let state = text_of(&v, "state")?.to_string();
            let merge_commit = match v
                .get("mergeCommit")
                .ok_or_else(|| SourceError::Malformed("no mergeCommit".into()))?
            {
                Value::Null => None,
                commit => {
                    let oid = commit.get("oid").and_then(Value::as_str).ok_or_else(|| {
                        SourceError::Malformed("a merge commit has no oid".into())
                    })?;
                    check_sha(oid)?;
                    Some(oid.to_string())
                }
            };
            Ok(MergeRead {
                state,
                merge_commit,
            })
        };
        read().map_err(text_of_error)
    }
    fn pr_branch(&self, pr: u64) -> Result<PrBranch, String> {
        let read = || -> Result<PrBranch, SourceError> {
            let text = self.gh(&[
                "pr",
                "view",
                &pr.to_string(),
                "--repo",
                &self.repo,
                "--json",
                "state,headRefOid,isCrossRepository,headRefName",
            ])?;
            let v = json_of(&text)?;
            let head = text_of(&v, "headRefOid")?;
            check_sha(head)?;
            let cross_repo = v
                .get("isCrossRepository")
                .and_then(Value::as_bool)
                .ok_or_else(|| SourceError::Malformed("no isCrossRepository".into()))?;
            Ok(PrBranch {
                state: text_of(&v, "state")?.to_string(),
                head: head.to_string(),
                cross_repo,
                branch: text_of(&v, "headRefName")?.to_string(),
            })
        };
        read().map_err(text_of_error)
    }
    fn integration_pr(&self, pr: u64) -> Result<IntegrationPr, String> {
        let read = || -> Result<IntegrationPr, SourceError> {
            let text = self.gh(&["api", &format!("repos/{}/pulls/{pr}", self.repo)])?;
            let v = json_of(&text)?;
            let at = |pointer: &str| {
                v.pointer(pointer)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| SourceError::Malformed(format!("PR #{pr} has no {pointer}")))
            };
            let head_sha = at("/head/sha")?;
            check_sha(&head_sha)?;
            Ok(IntegrationPr {
                user_type: at("/user/type")?,
                state: at("/state")?,
                draft: v
                    .get("draft")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| SourceError::Malformed(format!("PR #{pr} has no draft flag")))?,
                base: at("/base/ref")?,
                head_repo: at("/head/repo/full_name")?,
                head_ref: at("/head/ref")?,
                head_sha,
                created_at: kiln_core::approval::parse_time(&at("/created_at")?)
                    .map_err(SourceError::Malformed)?,
            })
        };
        read().map_err(text_of_error)
    }
}

/// An error as the text the runbook's STOP quotes (already redacted where `gh` failed).
fn text_of_error(e: SourceError) -> String {
    e.to_string()
}

/// The git verbs this module runs, all reads of the repository or of `origin`.
const GIT_VERBS: [&str; 4] = ["ls-remote", "fetch", "diff", "merge-base"];

/// The one `-c` setting the module passes (`diff` prints paths as they are).
const GIT_CONFIG: &str = "core.quotePath=false";

/// The verb of git arguments must be one of `GIT_VERBS`; the only option allowed before it is
/// `-c core.quotePath=false`, any other `-c` (`core.sshCommand`, `diff.external`, ...) runs code.
fn check_git(args: &[String]) -> Result<(), SourceError> {
    let mut rest = args;
    while let [flag, setting, tail @ ..] = rest {
        if flag != "-c" {
            break;
        }
        if setting != GIT_CONFIG {
            return Err(SourceError::Malformed(format!(
                "git -c {setting} is not allowed here"
            )));
        }
        rest = tail;
    }
    match rest.first() {
        Some(verb) if GIT_VERBS.contains(&verb.as_str()) => Ok(()),
        other => Err(SourceError::Malformed(format!(
            "git {} is not allowed here",
            other.map_or("", String::as_str)
        ))),
    }
}

/// Whether a `gh` call is a read of the allowed kind, by a strict grammar (an attached or `=`
/// form of a flag is no flag of the grammar, so it is refused):
/// - `api [--paginate] repos/<endpoint>`: a GET of one repository endpoint, with no `..`. No
///   `--jq`: a jq expression is evaluated in the process and can read the environment (`$ENV`).
/// - `pr list|view|checks [<number>] [--repo|--base|--state|--limit|--json <value>]...`
/// - `run list [--repo|--branch|--workflow|--limit|--json <value>]...`
/// - `run view <run id> [--repo|--json <value>] [--log-failed]`: the failed log and the attempt of
///   one run; not `--log`, `--web`, `--job` or `--exit-status`, and no `run` verb that acts
///   (`rerun`, `cancel`, `delete`, `watch`, `download`).
///
/// No flag value starts with `-`.
fn gh_call_allowed(args: &[String]) -> bool {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        ["api", ref rest @ ..] => api_allowed(rest),
        ["pr", "list", ref rest @ ..] => flags_allowed(
            rest,
            &["--repo", "--base", "--state", "--limit", "--json"],
            false,
        ),
        ["pr", "view" | "checks", ref rest @ ..] => {
            flags_allowed(rest, &["--repo", "--json"], true)
        }
        ["run", "list", ref rest @ ..] => flags_allowed(
            rest,
            &["--repo", "--branch", "--workflow", "--limit", "--json"],
            false,
        ),
        ["run", "view", ref rest @ ..] => run_view_allowed(rest),
        _ => false,
    }
}

/// One run id, `--repo` and `--json` with a value, and `--log-failed` (a flag with no value), each
/// once.
fn run_view_allowed(rest: &[&str]) -> bool {
    let (mut ids, mut log_failed, mut i) = (0, 0, 0);
    let mut seen: Vec<&str> = Vec::new();
    while i < rest.len() {
        match rest[i] {
            "--log-failed" => log_failed += 1,
            flag @ ("--repo" | "--json") => {
                i += 1;
                if rest.get(i).is_none_or(|v| v.starts_with('-')) || seen.contains(&flag) {
                    return false;
                }
                seen.push(flag);
            }
            id if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => ids += 1,
            _ => return false,
        }
        i += 1;
    }
    ids == 1 && log_failed <= 1
}

fn api_allowed(rest: &[&str]) -> bool {
    let mut endpoints = 0;
    for word in rest {
        match *word {
            "--paginate" => {}
            endpoint if endpoint.starts_with("repos/") && !climbs_out(endpoint) => endpoints += 1,
            _ => return false,
        }
    }
    endpoints == 1
}

/// Whether an endpoint has a `..` segment (or an encoded dot), which could leave `repos/`.
fn climbs_out(endpoint: &str) -> bool {
    endpoint.to_ascii_lowercase().contains("%2e")
        || endpoint
            .split(['/', '?', '&', '='])
            .any(|segment| segment == "..")
}

/// Flags of `allowed` with a value that does not start with `-`, and, when `number`, one
/// positional pull request number.
fn flags_allowed(rest: &[&str], allowed: &[&str], number: bool) -> bool {
    let (mut numbers, mut i) = (0, 0);
    while i < rest.len() {
        let word = rest[i];
        if allowed.contains(&word) {
            i += 1;
            if rest.get(i).is_none_or(|v| v.starts_with('-')) {
                return false;
            }
        } else if number && !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
            numbers += 1;
        } else {
            return false;
        }
        i += 1;
    }
    numbers == usize::from(number)
}

fn check_gh(args: &[String]) -> Result<(), SourceError> {
    if gh_call_allowed(args) {
        Ok(())
    } else {
        Err(SourceError::Malformed(format!(
            "gh {} is not a read this module may run",
            args.join(" ")
        )))
    }
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

fn fetch_pr_head_args(pr: u64) -> Vec<String> {
    strings(&["fetch", "-q", "origin", &format!("refs/pull/{pr}/head")])
}

/// `git ls-remote --heads origin -- 'refs/heads/integration/*'`; the pattern is after `--`.
fn ls_remote_args() -> Vec<String> {
    strings(&[
        "ls-remote",
        "--heads",
        "origin",
        "--",
        "refs/heads/integration/*",
    ])
}

fn json_of(text: &str) -> Result<Value, SourceError> {
    serde_json::from_str(text)
        .map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))
}

/// A `--limit` listing: a list, and not one that fills the limit.
fn list_of(text: &str, what: &str) -> Result<Vec<Value>, SourceError> {
    let list = match json_of(text)? {
        Value::Array(list) => list,
        _ => {
            return Err(SourceError::Malformed(
                "gh did not answer with a list".into(),
            ));
        }
    };
    if list.len() >= LIST_LIMIT {
        return Err(SourceError::Malformed(format!(
            "more than {LIST_LIMIT} {what}; some may be unread"
        )));
    }
    Ok(list)
}

fn text_of<'a>(v: &'a Value, field: &str) -> Result<&'a str, SourceError> {
    v.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| SourceError::Malformed(format!("an answer has no {field}")))
}

fn number_of(pr: &Value) -> Result<u64, SourceError> {
    pr.get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| SourceError::Malformed("a PR has no number".into()))
}

/// An `integration/*` head in the same repository.
fn is_same_repo_integration(pr: &Value) -> Result<bool, SourceError> {
    let head = text_of(pr, "headRefName")?;
    let cross = pr
        .get("isCrossRepository")
        .and_then(Value::as_bool)
        .ok_or_else(|| SourceError::Malformed("a PR has no isCrossRepository".into()))?;
    Ok(head.starts_with("integration/") && !cross)
}

/// A REST PR: an `integration/*` head in the same repository as its base.
fn rest_integration_in_this_repo(pr: &Value) -> Result<bool, SourceError> {
    Ok(pr
        .pointer("/head/ref")
        .and_then(Value::as_str)
        .ok_or_else(|| SourceError::Malformed("a PR has no head.ref".into()))?
        .starts_with("integration/")
        && rest_same_repo(pr)?)
}

/// The head's repository is the base's (a deleted fork has none: not the same).
fn rest_same_repo(pr: &Value) -> Result<bool, SourceError> {
    let base = pr
        .pointer("/base/repo/id")
        .and_then(Value::as_u64)
        .ok_or_else(|| SourceError::Malformed("a PR has no base.repo.id".into()))?;
    Ok(pr.pointer("/head/repo/id").and_then(Value::as_u64) == Some(base))
}

/// `merged_at` is a time for a merged PR and `null` for one closed unmerged; absent is an error.
fn is_merged(pr: &Value) -> Result<bool, SourceError> {
    pr.get("merged_at")
        .map(|m| !m.is_null())
        .ok_or_else(|| SourceError::Malformed("a PR has no merged_at".into()))
}

fn rest_is_bot(pr: &Value) -> Result<bool, SourceError> {
    Ok(pr
        .pointer("/user/type")
        .and_then(Value::as_str)
        .ok_or_else(|| SourceError::Malformed("a PR has no author type".into()))?
        == "Bot")
}

/// A PR with no description has a `null` body.
fn rest_body(pr: &Value) -> String {
    pr.get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A branch name made of the characters git branches here use, never leading with `-`: nothing
/// else reaches `git` or `gh`.
fn check_branch(name: &str) -> Result<(), SourceError> {
    let safe = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with(['-', '/'])
        && !name.ends_with('/')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if safe {
        Ok(())
    } else {
        Err(SourceError::Malformed(format!(
            "not a branch name: {name:?}"
        )))
    }
}

/// A full commit sha: 40 lowercase hex characters; anything else (a leading `-` included) never
/// reaches git.
fn check_sha(sha: &str) -> Result<(), SourceError> {
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(SourceError::Malformed(format!(
            "not a full commit sha: {sha}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::approval::ReviewState;
    use std::cell::RefCell;
    use std::process::Command;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    type Answer = Box<dyn Fn(&[String]) -> Result<String, SourceError>>;

    /// A runner that records every call and answers by the closure. Its lenient path is the plain one.
    struct Rec {
        calls: RefCell<Vec<Vec<String>>>,
        answer: Answer,
    }

    impl Rec {
        fn new(answer: impl Fn(&[String]) -> Result<String, SourceError> + 'static) -> Rec {
            Rec {
                calls: RefCell::new(Vec::new()),
                answer: Box::new(answer),
            }
        }
    }

    impl GhRunner for Rec {
        fn run(&self, args: &[String]) -> Result<String, SourceError> {
            self.calls.borrow_mut().push(args.to_vec());
            (self.answer)(args)
        }
    }

    /// A runner whose `run_lenient` answers stdout and stderr, as `gh pr checks` does.
    struct Lenient(String, String);

    impl GhRunner for Lenient {
        fn run(&self, _: &[String]) -> Result<String, SourceError> {
            Err(SourceError::Command(
                "the strict path must not be used for checks".into(),
            ))
        }

        fn run_lenient(&self, _: &[String]) -> Result<(String, String), SourceError> {
            Ok((self.0.clone(), self.1.clone()))
        }
    }

    fn reads_in<R: GhRunner>(runner: R, dir: &std::path::Path) -> MergeReads<R> {
        MergeReads::new("o/r".into(), "main".into(), runner, dir.to_path_buf()).unwrap()
    }

    fn reads<R: GhRunner>(runner: R) -> MergeReads<R> {
        reads_in(runner, std::path::Path::new("/nonexistent"))
    }

    fn is_pulls(args: &[String]) -> Option<u64> {
        if args.first().map(String::as_str) == Some("api") {
            let path = args.iter().find(|a| a.starts_with("repos/o/r/pulls/"))?;
            return path.rsplit('/').next()?.parse().ok();
        }
        None
    }

    /// `api repos/o/r/pulls/<n>`: the author's type by number.
    fn authors(
        kinds: &'static [(u64, &'static str)],
    ) -> impl Fn(&[String]) -> Option<Result<String, SourceError>> {
        move |args| {
            let n = is_pulls(args)?;
            let kind = kinds.iter().find(|(m, _)| *m == n)?.1;
            Some(Ok(format!(
                r#"{{"number":{n},"user":{{"login":"x","type":"{kind}"}}}}"#
            )))
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A bare origin and a clone of it with `main` pushed; returns the clone.
    fn clone_with_main(root: &std::path::Path) -> PathBuf {
        let (bare, clone) = (root.join("bare.git"), root.join("clone"));
        std::fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q", "-b", "main"]);
        std::fs::create_dir(&clone).unwrap();
        git(&clone, &["init", "-q", "-b", "main"]);
        git(&clone, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(clone.join("a.txt"), "a").unwrap();
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-q", "-m", "first"]);
        git(&clone, &["push", "-q", "origin", "main"]);
        git(&clone, &["fetch", "-q", "origin"]);
        clone
    }

    const CLOSED: &str = "repos/o/r/pulls?state=closed&base=main&per_page=100";

    /// A REST closed PR, as `pulls?state=closed` gives it.
    fn rest_pr(n: u64, head: &str, merged: bool, user: &str, body: &str) -> Value {
        serde_json::json!({
            "number": n, "html_url": format!("u{n}"), "title": "t", "body": body, "state": "closed",
            "merged_at": if merged { Value::from("2026-12-01T10:00:00Z") } else { Value::Null },
            "merge_commit_sha": if merged { Value::from(SHA_A) } else { Value::Null },
            "user": {"type": user},
            "head": {"ref": head, "repo": {"id": 1}},
            "base": {"ref": "main", "repo": {"id": 1}},
        })
    }

    fn pages(items: &[Value], per_page: usize) -> String {
        items
            .chunks(per_page)
            .map(|c| Value::Array(c.to_vec()).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn rest_reads(text: String) -> MergeReads<Rec> {
        reads(Rec::new(move |_| Ok(text.clone())))
    }

    const BATCH_BODY: &str = "- #1 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa CLM-3 patch";

    #[test]
    fn merged_batches_marks_only_bot_authors() {
        let r = rest_reads(
            include_str!("../../tests/fixtures/merge/merged-integration.json").to_string(),
        );
        let batches = r.merged_batches().unwrap();
        // A fork's integration PR (#303), a feature PR (#304), a closed unmerged one (#305) and one
        // whose fork is gone (#306) are not batches.
        let seen: Vec<(u64, bool)> = batches.iter().map(|b| (b.number, b.bot)).collect();
        assert_eq!(seen, [(301, true), (302, false)]);
        assert_eq!(batches[0].merge_commit, "a".repeat(40));
        assert_eq!(batches[0].title, "Release 0.40.0: CLM-5, CLM-6");
        assert_eq!(
            batches[0].url,
            "https://github.com/alandovskis/cityloom/pull/301"
        );
        assert_eq!(batches[0].lines.len(), 2);
        assert_eq!(batches[0].lines[1].issue.as_deref(), Some("CLM-6"));
        // A body that is not the factory's counts for nothing and is not parsed.
        assert!(batches[1].lines.is_empty());
        // One read, no author call: the type is in the listing, and no jq filter is used.
        assert_eq!(*r.runner.calls.borrow(), [["api", "--paginate", CLOSED]]);
    }

    #[test]
    fn the_real_closed_listing_of_this_repository_is_read() {
        let r = rest_reads(
            include_str!("../../tests/fixtures/merge/merged-rest-real.json").to_string(),
        );
        // None of the five is an integration PR.
        assert_eq!(r.merged_batches().unwrap(), []);
    }

    #[test]
    fn more_than_200_prs_across_pages_are_read_whole() {
        let mut items: Vec<Value> = (1..=450)
            .map(|n| rest_pr(n, "alex/clm-1-x", true, "Bot", ""))
            .collect();
        items.push(rest_pr(
            900,
            "integration/20261201-1000",
            true,
            "Bot",
            BATCH_BODY,
        ));
        let batches = rest_reads(pages(&items, 100)).merged_batches().unwrap();
        assert_eq!(batches.iter().map(|b| b.number).collect::<Vec<_>>(), [900]);
        assert_eq!(batches[0].lines.len(), 1);
    }

    #[test]
    fn an_absurd_number_of_prs_is_an_error() {
        let items: Vec<Value> = (1..=3001)
            .map(|n| rest_pr(n, "alex/clm-1-x", true, "Bot", ""))
            .collect();
        let err = rest_reads(pages(&items, 100))
            .merged_batches()
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than 3000"), "{err}");
        let items: Vec<Value> = items.into_iter().take(3000).collect();
        assert!(
            rest_reads(pages(&items, 100)).merged_batches().is_ok(),
            "3000 is still read"
        );
    }

    #[test]
    fn a_cut_off_or_missing_page_of_closed_prs_is_an_error() {
        let items: Vec<Value> = (1..=150)
            .map(|n| rest_pr(n, "alex/clm-1-x", true, "Bot", ""))
            .collect();
        let text = pages(&items, 100);
        for bad in [
            text[..text.len() - 30].to_string(),
            String::new(),
            "{}".to_string(),
        ] {
            assert!(rest_reads(bad).merged_batches().is_err());
        }
        assert!(
            reads(Rec::new(|_| Err(SourceError::Command(
                "page 2 failed".into()
            ))))
            .merged_batches()
            .is_err()
        );
    }

    #[test]
    fn a_counted_batch_with_a_bad_body_or_no_merge_commit_is_an_error() {
        let mut no_commit = rest_pr(5, "integration/x", true, "Bot", BATCH_BODY);
        no_commit["merge_commit_sha"] = Value::Null;
        let mut no_type = rest_pr(5, "integration/x", true, "Bot", BATCH_BODY);
        no_type["user"] = Value::Null;
        for item in [
            rest_pr(5, "integration/x", true, "Bot", "no lines"),
            no_commit,
            no_type,
        ] {
            assert!(
                rest_reads(pages(std::slice::from_ref(&item), 100))
                    .merged_batches()
                    .is_err(),
                "{item}"
            );
        }
        // A person's batch with any body is not read, and a null body is not a crash.
        let mut person = rest_pr(5, "integration/x", true, "User", "");
        person["body"] = Value::Null;
        assert_eq!(
            rest_reads(pages(&[person], 100))
                .merged_batches()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn kept_integration_branches_lists_the_remote_and_a_failing_ls_remote_is_an_error_not_no_branches()
     {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        assert_eq!(
            r.kept_integration_branches().unwrap(),
            Vec::<String>::new(),
            "a read remote with none is none"
        );
        for b in [
            "integration/20261201-1000",
            "integration/20261202-0900",
            "alex/clm-1",
        ] {
            git(
                &clone,
                &["push", "-q", "origin", &format!("HEAD:refs/heads/{b}")],
            );
        }
        assert_eq!(
            r.kept_integration_branches().unwrap(),
            ["integration/20261201-1000", "integration/20261202-0900"]
        );
        // The same call against a remote that cannot be read.
        git(
            &clone,
            &[
                "remote",
                "set-url",
                "origin",
                root.path().join("gone.git").to_str().unwrap(),
            ],
        );
        assert!(r.kept_integration_branches().is_err());
        // And against a directory that is no repository.
        let r = reads_in(Rec::new(|_| unreachable!()), &root.path().join("nowhere"));
        assert!(r.kept_integration_branches().is_err());
    }

    #[test]
    fn ls_remote_puts_double_dash_before_the_pattern() {
        assert_eq!(
            ls_remote_args(),
            [
                "ls-remote",
                "--heads",
                "origin",
                "--",
                "refs/heads/integration/*"
            ]
        );
    }

    #[test]
    fn closed_unmerged_for_keeps_closed_same_repo_prs_and_counts_bots() {
        let mut fork = rest_pr(13, "integration/20261201-1000", false, "Bot", BATCH_BODY);
        fork["head"]["repo"]["id"] = Value::from(2);
        let items = [
            rest_pr(11, "integration/20261201-1000", false, "Bot", BATCH_BODY),
            rest_pr(12, "integration/20261201-1000", true, "Bot", BATCH_BODY),
            fork,
            rest_pr(14, "integration/20261201-1000", false, "User", "mine"),
            rest_pr(15, "integration/other", false, "Bot", BATCH_BODY),
        ];
        let r = rest_reads(pages(&items, 2));
        let closed = r.closed_unmerged_for("integration/20261201-1000").unwrap();
        let seen: Vec<(u64, bool, usize)> = closed
            .iter()
            .map(|c| (c.number, c.bot, c.lines.len()))
            .collect();
        assert_eq!(seen, [(11, true, 1), (14, false, 0)]);
        assert_eq!(closed[0].url, "u11");
        // The same list merged_batches reads, with no `head=` filter: the owner string cannot hide a PR.
        assert_eq!(*r.runner.calls.borrow(), [["api", "--paginate", CLOSED]]);
    }

    #[test]
    fn an_owner_mismatch_cannot_hide_a_closed_pr_and_a_merged_or_other_branch_pr_is_ignored() {
        let items = [
            rest_pr(21, "integration/a", false, "Bot", BATCH_BODY),
            rest_pr(22, "integration/a", true, "Bot", BATCH_BODY),
            rest_pr(23, "integration/b", false, "Bot", BATCH_BODY),
        ];
        // The configured repo's owner is not the one the API shows; nothing depends on it.
        let text = pages(&items, 100);
        let r = MergeReads::new(
            "zzz/renamed".into(),
            "main".into(),
            Rec::new(move |_| Ok(text.clone())),
            PathBuf::from("/nonexistent"),
        )
        .unwrap();
        let closed = r.closed_unmerged_for("integration/a").unwrap();
        assert_eq!(closed.iter().map(|c| c.number).collect::<Vec<_>>(), [21]);
        assert_eq!(
            r.runner.calls.borrow()[0][2],
            "repos/zzz/renamed/pulls?state=closed&base=main&per_page=100"
        );
    }

    #[test]
    fn closed_unmerged_for_fails_closed() {
        let r = reads(Rec::new(|_| unreachable!()));
        for branch in ["--delete", "", "a b", "x/../y", "x;y", "a&head=b"] {
            assert!(r.closed_unmerged_for(branch).is_err(), "{branch:?}");
        }
        assert!(
            r.runner.calls.borrow().is_empty(),
            "no command for a bad branch name"
        );
        // A counted PR whose body has no batch line is an error, so that nothing is dispatched.
        assert!(
            rest_reads(pages(
                &[rest_pr(11, "integration/x", false, "Bot", "nothing")],
                100
            ))
            .closed_unmerged_for("integration/x")
            .is_err()
        );
        // A page that fails is an error, not no PR.
        assert!(
            reads(Rec::new(|_| Err(SourceError::Command("down".into()))))
                .closed_unmerged_for("integration/x")
                .is_err()
        );
        // More than 200 across pages is read whole.
        let mut items: Vec<Value> = (1..=250)
            .map(|n| rest_pr(n, "integration/x", true, "Bot", BATCH_BODY))
            .collect();
        items.push(rest_pr(999, "integration/x", false, "Bot", BATCH_BODY));
        let closed = rest_reads(pages(&items, 100))
            .closed_unmerged_for("integration/x")
            .unwrap();
        assert_eq!(closed.iter().map(|c| c.number).collect::<Vec<_>>(), [999]);
    }

    fn open_list(prs: &[(u64, &str, bool)]) -> String {
        Value::Array(prs.iter().map(|(n, h, cross)| serde_json::json!({"number": n, "headRefName": h, "isCrossRepository": cross})).collect()).to_string()
    }

    #[test]
    fn open_integration_distinguishes_none_one_many_and_error() {
        let kinds: &'static [(u64, &str)] = &[(21, "Bot"), (22, "Bot"), (23, "Bot")];
        let answer = |list: String| {
            let who = authors(kinds);
            reads(Rec::new(move |args| {
                if args[0] == "pr" {
                    Ok(list.clone())
                } else {
                    who(args).unwrap()
                }
            }))
        };
        assert_eq!(
            answer(open_list(&[(1, "alex/clm-1-a", false)])).open_integration(),
            OpenIntegration::None
        );
        assert_eq!(
            answer(open_list(&[])).open_integration(),
            OpenIntegration::None
        );
        assert_eq!(
            answer(open_list(&[
                (21, "integration/20261201-1000", false),
                (1, "alex/clm-1-a", false)
            ]))
            .open_integration(),
            OpenIntegration::One(21)
        );
        assert_eq!(
            answer(open_list(&[
                (21, "integration/a", false),
                (22, "integration/b", false)
            ]))
            .open_integration(),
            OpenIntegration::Many
        );
        assert!(matches!(
            reads(Rec::new(|_| Err(SourceError::Command("down".into())))).open_integration(),
            OpenIntegration::Unreadable(_)
        ));
        assert!(matches!(
            answer("{}".into()).open_integration(),
            OpenIntegration::Unreadable(_)
        ));
        // The listing that fills its limit may hide a second integration PR.
        let full: Vec<(u64, &str, bool)> = (100..300).map(|n| (n, "alex/clm-1-a", false)).collect();
        assert!(matches!(
            answer(open_list(&full)).open_integration(),
            OpenIntegration::Unreadable(_)
        ));
        // An author that cannot be read is not "not a bot".
        let r = reads(Rec::new(|args| {
            if args[0] == "pr" {
                Ok(open_list(&[(21, "integration/a", false)]))
            } else {
                Err(SourceError::Command("down".into()))
            }
        }));
        assert!(matches!(
            r.open_integration(),
            OpenIntegration::Unreadable(_)
        ));
    }

    #[test]
    fn a_fork_integration_pr_is_not_counted() {
        let r = reads(Rec::new(|args| {
            assert_eq!(args[0], "pr", "a fork's author is never read: {args:?}");
            Ok(open_list(&[(31, "integration/20261201-1000", true)]))
        }));
        assert_eq!(r.open_integration(), OpenIntegration::None);
        let argv = r.runner.calls.borrow()[0].clone();
        assert_eq!(
            argv,
            [
                "pr",
                "list",
                "--repo",
                "o/r",
                "--base",
                "main",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                "number,headRefName,isCrossRepository"
            ]
        );
    }

    #[test]
    fn an_integration_pr_a_person_opened_stops_dispatch_until_a_person_acts() {
        let who = authors(&[(41, "User")]);
        let r = reads(Rec::new(move |args| {
            if args[0] == "pr" {
                Ok(open_list(&[(41, "integration/mine", false)]))
            } else {
                who(args).unwrap()
            }
        }));
        let OpenIntegration::Unreadable(why) = r.open_integration() else {
            panic!("a person's integration PR must stop dispatch")
        };
        assert_eq!(
            why,
            "PR #41 is an integration PR not opened by the App; close it and delete its branch"
        );
    }

    #[test]
    fn pr_view_reads_state_draft_base_and_head() {
        let text = format!(
            r#"{{"state":"OPEN","isDraft":true,"baseRefName":"main","headRefOid":"{SHA_A}","mergeStateStatus":"CLEAN"}}"#
        );
        let r = reads(Rec::new(move |_| Ok(text.clone())));
        let v = r.pr_view(7).unwrap();
        assert_eq!(
            v,
            PrState {
                state: "OPEN".into(),
                is_draft: true,
                base: "main".into(),
                head: SHA_A.into(),
                merge_state: "CLEAN".into()
            }
        );
        assert_eq!(
            r.runner.calls.borrow()[0],
            [
                "pr",
                "view",
                "7",
                "--repo",
                "o/r",
                "--json",
                "state,isDraft,baseRefName,headRefOid,mergeStateStatus"
            ]
        );
        for bad in [
            r#"{"state":"OPEN","isDraft":true,"baseRefName":"main"}"#,
            r#"{"state":"OPEN","isDraft":true,"baseRefName":"main","headRefOid":"abc"}"#,
            "nonsense",
        ] {
            let r = reads(Rec::new(move |_| Ok(bad.to_string())));
            assert!(r.pr_view(7).is_err(), "{bad}");
        }
    }

    #[test]
    fn reviews_follows_pagination_arguments() {
        let page = include_str!("../../../kiln-core/tests/fixtures/reviews-approved-twice.json");
        let two = include_str!(
            "../../../kiln-core/tests/fixtures/reviews-changes-requested-then-approved.json"
        );
        let both = format!("{page}\n{two}");
        let r = reads(Rec::new({
            let both = both.clone();
            move |_| Ok(both.clone())
        }));
        let reviews = r.reviews(9).unwrap();
        let one = parse_reviews(page).unwrap().len() + parse_reviews(two).unwrap().len();
        assert_eq!(reviews.len(), one, "every page is read");
        assert!(reviews.iter().any(|v| v.state == ReviewState::Approved));
        let argv = r.runner.calls.borrow()[0].clone();
        assert!(argv.contains(&"--paginate".to_string()), "{argv:?}");
        assert_eq!(argv, ["api", "--paginate", "repos/o/r/pulls/9/reviews"]);
        // A page cut off in the middle, no page at all, and a page that is no list are errors.
        for bad in [
            both[..both.len() - 40].to_string(),
            String::new(),
            "{}".to_string(),
        ] {
            let shown = bad.chars().take(30).collect::<String>();
            let r = reads(Rec::new(move |_| Ok(bad.clone())));
            assert!(r.reviews(9).is_err(), "{shown}");
        }
        // A PR with no review is one empty page.
        assert_eq!(reads(Rec::new(|_| Ok("[]".into()))).reviews(9).unwrap(), []);
    }

    #[test]
    fn check_lines_reads_buckets_and_keeps_the_stderr() {
        let fixture = include_str!("../../tests/fixtures/merge/checks-mixed.json");
        let (lines, err) = reads(Lenient(fixture.into(), "a warning".into()))
            .check_lines(5)
            .unwrap();
        assert_eq!(err, "a warning");
        let seen: Vec<(&str, &str, &str)> = lines
            .iter()
            .map(|l| (l.bucket.as_str(), l.name.as_str(), l.link.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("pass", "CI", "https://x/1"),
                ("fail", "Sonar\tCloud", "https://x/2")
            ]
        );
        for bad in ["not json", r#"[{"bucket":"pass","link":"l"}]"#, "{}"] {
            assert!(
                reads(Lenient(bad.into(), String::new()))
                    .check_lines(5)
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn check_lines_keeps_stderr_when_no_checks_reported() {
        let said = "no checks reported on the 'x' branch";
        let (lines, err) = reads(Lenient(String::new(), said.into()))
            .check_lines(5)
            .unwrap();
        assert!(lines.is_empty());
        assert_eq!(err, said);
        // The plain runner, which has no standard error, still answers.
        let (lines, err) = reads(Rec::new(|_| Ok("[]".into()))).check_lines(5).unwrap();
        assert_eq!((lines.len(), err.as_str()), (0, ""));
    }

    #[test]
    fn check_lines_runs_pr_checks_with_json_and_no_exit_judgement() {
        struct Seen(RefCell<Vec<String>>);
        impl GhRunner for Seen {
            fn run(&self, _: &[String]) -> Result<String, SourceError> {
                unreachable!()
            }
            fn run_lenient(&self, args: &[String]) -> Result<(String, String), SourceError> {
                *self.0.borrow_mut() = args.to_vec();
                Ok(("[]".into(), String::new()))
            }
        }
        let r = reads(Seen(RefCell::new(Vec::new())));
        r.check_lines(5).unwrap();
        assert_eq!(
            *r.runner.0.borrow(),
            [
                "pr",
                "checks",
                "5",
                "--repo",
                "o/r",
                "--json",
                "name,bucket,link"
            ]
        );
    }

    #[test]
    fn a_failing_gh_pr_checks_is_still_read_but_a_silent_failure_is_not() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};
        let out = |code: i32, stdout: &str, stderr: &str| Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        // Exit 1 with failing checks, exit 8 with pending ones: stdout is the answer.
        assert_eq!(
            crate::git::github::read_lenient(out(1, "[{}]", "")).unwrap(),
            ("[{}]".to_string(), String::new())
        );
        assert_eq!(
            crate::git::github::read_lenient(out(1, "", "no checks reported on the 'x' branch"))
                .unwrap()
                .1,
            "no checks reported on the 'x' branch"
        );
        // Nothing at all from a failed run says nothing about the checks.
        assert!(crate::git::github::read_lenient(out(1, "", "")).is_err());
        assert!(crate::git::github::read_lenient(out(0, "[]", "")).is_ok());
    }

    #[test]
    fn changed_files_diffs_the_base_against_the_head_in_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        git(&clone, &["checkout", "-q", "-b", "topic"]);
        std::fs::write(clone.join("docs.md"), "d").unwrap();
        std::fs::write(clone.join("é.txt"), "e").unwrap();
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-q", "-m", "topic"]);
        let head = git(&clone, &["rev-parse", "HEAD"]);
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        assert_eq!(r.changed_files(&head).unwrap(), ["docs.md", "é.txt"]);
        // A head git does not have, and a head that is not a sha, are errors.
        assert!(r.changed_files(SHA_B).is_err());
        for bad in ["--output=x", "main", ""] {
            assert!(r.changed_files(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn head_in_main_says_yes_no_and_nothing_when_it_cannot_tell() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        let merged = git(&clone, &["rev-parse", "HEAD"]);
        git(&clone, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
        git(&clone, &["checkout", "-q", "-b", "topic"]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "topic"]);
        let topic = git(&clone, &["rev-parse", "HEAD"]);
        git(&clone, &["push", "-q", "origin", "HEAD:refs/pull/2/head"]);
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        assert_eq!(r.head_in_main(1, &merged), Some(true));
        assert_eq!(r.head_in_main(2, &topic), Some(false));
        assert_eq!(
            r.head_in_main(1, SHA_B),
            None,
            "an unknown commit is not 'not in main'"
        );
        assert_eq!(r.head_in_main(1, "--help"), None);
        assert_eq!(
            r.head_in_main(9, &merged),
            None,
            "a PR whose head cannot be fetched"
        );
        assert_eq!(r.head_in_merge(2, &merged, &merged), Some(true));
        assert_eq!(r.head_in_merge(2, &topic, &merged), Some(false));
        assert_eq!(r.head_in_merge(2, &merged, "-x"), None);
        // A remote that cannot be fetched is "not fetched", whatever the old refs say.
        git(
            &clone,
            &[
                "remote",
                "set-url",
                "origin",
                root.path().join("gone.git").to_str().unwrap(),
            ],
        );
        assert_eq!(r.head_in_main(1, &merged), None);
        assert_eq!(r.head_in_merge(1, &merged, &merged), None);
        let r = reads_in(Rec::new(|_| unreachable!()), &root.path().join("nowhere"));
        assert_eq!(r.head_in_main(1, &merged), None);
    }

    #[test]
    fn a_head_that_exists_only_on_the_remote_is_fetched_before_the_ancestor_check() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        // Another checkout pushes a PR head this one has never seen.
        let other = root.path().join("other");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                root.path().join("bare.git").to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        git(&other, &["checkout", "-q", "-b", "feature"]);
        git(
            &other,
            &["commit", "-q", "--allow-empty", "-m", "remote only"],
        );
        let head = git(&other, &["rev-parse", "HEAD"]);
        git(&other, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&clone)
                .args(["cat-file", "-e", &head])
                .status()
                .unwrap()
                .code()
                != Some(0),
            "the clone does not have it"
        );
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        assert_eq!(r.head_in_main(7, &head), Some(false));
        // And main having moved on the remote is seen too.
        git(&other, &["checkout", "-q", "main"]);
        git(&other, &["merge", "-q", "--ff-only", &head]);
        git(&other, &["push", "-q", "origin", "main"]);
        assert_eq!(r.head_in_main(7, &head), Some(true));
        assert_eq!(
            r.head_in_main_said(7, &head),
            (Some(true), "ancestor 0".to_string())
        );
        assert_eq!(r.head_in_merge(7, &head, &head), Some(true));
    }

    #[test]
    fn postsubmit_latest_reads_status_and_conclusion() {
        let argv = |r: &MergeReads<Rec>| r.runner.calls.borrow()[0].clone();
        let r = reads(Rec::new(|_| {
            Ok(r#"[{"databaseId":99,"status":"completed","conclusion":"success","url":"https://x/runs/99"}]"#.into())
        }));
        assert_eq!(
            r.postsubmit_latest().unwrap(),
            RunSummary {
                id: 99,
                status: "completed".into(),
                conclusion: Some("success".into()),
                url: "https://x/runs/99".into()
            }
        );
        assert_eq!(
            argv(&r),
            [
                "run",
                "list",
                "--repo",
                "o/r",
                "--branch",
                "main",
                "--workflow",
                "postsubmit.yml",
                "--limit",
                "1",
                "--json",
                "databaseId,status,conclusion,url"
            ]
        );
        let r = reads(Rec::new(|_| {
            Ok(r#"[{"databaseId":100,"status":"in_progress","conclusion":"","url":"u"}]"#.into())
        }));
        assert_eq!(r.postsubmit_latest().unwrap().conclusion, None);
        // No run is not a green main.
        for bad in ["[]", "{}", r#"[{"status":"completed"}]"#] {
            assert!(
                reads(Rec::new(move |_| Ok(bad.into())))
                    .postsubmit_latest()
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn fetch_pr_head_fetches_the_pull_ref_in_the_main_checkout() {
        assert_eq!(
            fetch_pr_head_args(12),
            ["fetch", "-q", "origin", "refs/pull/12/head"]
        );
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        git(&clone, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        r.fetch_pr_head(5).unwrap();
        assert!(r.fetch_pr_head(6).is_err(), "a PR with no head ref");
        let r = reads_in(Rec::new(|_| unreachable!()), &root.path().join("nowhere"));
        assert!(r.fetch_pr_head(5).is_err());
    }

    #[test]
    fn quoted_git_stderr_is_redacted() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        git(
            &clone,
            &[
                "remote",
                "set-url",
                "origin",
                root.path().join("token=abcdef0123456789").to_str().unwrap(),
            ],
        );
        let err = reads_in(Rec::new(|_| unreachable!()), &clone)
            .kept_integration_branches()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("does not appear to be a git repository") || err.contains("fatal"),
            "{err}"
        );
        assert!(!err.contains("abcdef0123456789"), "{err}");
    }

    /// Every public method of `MergeReads`, as the test below exercises it. A method added
    /// without an entry here, and a call in the test, fails `every_public_method_is_exercised`.
    const EXERCISED: [&str; 19] = [
        "new",
        "merged_batches",
        "kept_integration_branches",
        "closed_unmerged_for",
        "open_integration",
        "pr_view",
        "reviews",
        "check_lines",
        "fetch_pr_head",
        "changed_files",
        "head_in_main",
        "head_in_merge",
        "postsubmit_latest",
        "fetch_base",
        "base",
        "pr_author",
        "pr_url",
        "head_in_main_said",
        "reviews_checked",
    ];

    /// The names of the functions a source declares `pub`, whatever the visibility and the
    /// qualifiers (`pub(crate)`, `const`, `async`, `unsafe`). A guard against forgetting a
    /// method, not a proof: it reads the start of each line.
    fn pub_fn_names(source: &str) -> Vec<&str> {
        source
            .lines()
            .filter_map(|line| {
                let mut rest = line.trim_start().strip_prefix("pub")?;
                if let Some(inner) = rest.strip_prefix('(') {
                    rest = &inner[inner.find(')')? + 1..];
                }
                rest = rest.strip_prefix(' ')?;
                while let Some(tail) = ["const ", "async ", "unsafe "]
                    .iter()
                    .find_map(|q| rest.strip_prefix(q))
                {
                    rest = tail;
                }
                rest.strip_prefix("fn ")?.split(['(', '<']).next()
            })
            .collect()
    }

    #[test]
    fn the_method_scanner_finds_every_form_of_pub_fn() {
        let source = "pub fn a() {}\n    pub(crate) fn b(x: u8) {}\n    pub async fn c() {}\n    pub const fn d() {}\n    pub(super) const unsafe fn e<T>() {}\n    pub(in crate::x) async fn f() {}\n    fn private() {}\n    pub struct NotAFn;\n    pub const NAME: u8 = 1;\n    // pub fn commented() {}\n";
        assert_eq!(pub_fn_names(source), ["a", "b", "c", "d", "e", "f"]);
    }

    #[test]
    fn every_public_method_is_exercised() {
        let source = include_str!("github.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let mut found = pub_fn_names(production);
        found.sort_unstable();
        let mut listed = EXERCISED.to_vec();
        listed.sort_unstable();
        assert_eq!(
            found, listed,
            "add the method to EXERCISED and to every_call_is_a_read_of_the_allowed_kind"
        );
    }

    #[test]
    fn every_call_is_a_read_of_the_allowed_kind() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        let head = git(&clone, &["rev-parse", "HEAD"]);
        git(&clone, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
        git(
            &clone,
            &[
                "push",
                "-q",
                "origin",
                "HEAD:refs/heads/integration/20261201-1000",
            ],
        );
        let closed = pages(
            &[
                rest_pr(301, "integration/20261201-1000", true, "Bot", BATCH_BODY),
                rest_pr(302, "integration/20261202-0900", false, "Bot", BATCH_BODY),
            ],
            100,
        );
        let reviews = include_str!("../../../kiln-core/tests/fixtures/reviews-approved-twice.json")
            .to_string();
        let checks = include_str!("../../tests/fixtures/merge/checks-mixed.json").to_string();
        let view = format!(
            r#"{{"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"{head}","mergeStateStatus":"CLEAN","author":{{"login":"app"}},"url":"https://github.com/o/r/pull/7"}}"#
        );
        let runner = Rec::new(move |args| {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            Ok(match a[..] {
                ["api", "--paginate", e] if e.contains("/reviews") => reviews.clone(),
                ["api", "--paginate", _] => closed.clone(),
                ["api", e] if e.starts_with("repos/o/r/pulls/") => {
                    r#"{"user":{"type":"Bot"}}"#.to_string()
                }
                ["pr", "list", ..] => open_list(&[
                    (21, "integration/20261203-0900", false),
                    (1, "alex/clm-1-a", false),
                ]),
                ["pr", "view", ..] => view.clone(),
                ["pr", "checks", ..] => checks.clone(),
                ["run", "list", ..] => {
                    r#"[{"databaseId":1,"status":"completed","conclusion":"success","url":"u"}]"#
                        .to_string()
                }
                ["run", "view", ..] => r#"{"attempt":1}"#.to_string(),
                _ => panic!("unexpected call {args:?}"),
            })
        });
        let r = reads_in(runner, &clone);
        assert_eq!(r.merged_batches().unwrap().len(), 1);
        assert_eq!(
            r.kept_integration_branches().unwrap(),
            ["integration/20261201-1000"]
        );
        assert_eq!(
            r.closed_unmerged_for("integration/20261202-0900")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(r.open_integration(), OpenIntegration::One(21));
        assert_eq!(r.pr_view(7).unwrap().head, head);
        assert_eq!(r.reviews(7).unwrap().len(), 2);
        assert_eq!(r.reviews_checked(7).unwrap().len(), 2);
        assert_eq!(r.check_lines(7).unwrap().0.len(), 2);
        r.fetch_base().unwrap();
        r.fetch_pr_head(7).unwrap();
        assert_eq!(r.changed_files(&head).unwrap(), Vec::<String>::new());
        assert_eq!(r.head_in_main(7, &head), Some(true));
        assert_eq!(r.head_in_merge(7, &head, &head), Some(true));
        assert_eq!(r.postsubmit_latest().unwrap().status, "completed");
        assert_eq!(r.base(), "main");
        assert_eq!(r.pr_author(7).unwrap(), "app");
        assert_eq!(r.pr_url(7).unwrap(), "https://github.com/o/r/pull/7");
        assert_eq!(IGh::run_attempt(&r, 1).unwrap(), 1);
        let calls = r.runner.calls.borrow();
        let kinds: std::collections::BTreeSet<String> = calls
            .iter()
            .map(|c| {
                c.iter()
                    .take(if c[0] == "api" { 1 } else { 2 })
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
            [
                "api",
                "pr checks",
                "pr list",
                "pr view",
                "run list",
                "run view"
            ]
        );
        for call in calls.iter() {
            assert!(gh_call_allowed(call), "{call:?}");
        }
    }

    #[test]
    fn gh_calls_are_a_strict_allow_list_of_reads() {
        for ok in [
            &[
                "api",
                "--paginate",
                "repos/o/r/pulls?state=closed&per_page=100",
            ][..],
            &["api", "repos/o/r/pulls/1"],
            &[
                "pr", "list", "--repo", "o/r", "--base", "main", "--state", "open", "--limit",
                "200", "--json", "number",
            ],
            &["pr", "view", "1", "--repo", "o/r", "--json", "state"],
            &[
                "pr",
                "checks",
                "1",
                "--repo",
                "o/r",
                "--json",
                "name,bucket,link",
            ],
            &[
                "run",
                "list",
                "--repo",
                "o/r",
                "--branch",
                "main",
                "--workflow",
                "postsubmit.yml",
                "--limit",
                "1",
                "--json",
                "url",
            ],
        ] {
            assert!(gh_call_allowed(&strings(ok)), "{ok:?}");
        }
        for bad in [
            &["pr", "merge", "1"][..],
            &["pr", "close", "1"],
            &["pr", "comment", "1"],
            &["run", "rerun", "1"],
            &["issue", "list"],
            &[],
            &["api"],
            &["api", "--paginate"],
            // Other endpoints, and two of them.
            &["api", "user"],
            &["api", "graphql"],
            &["api", "/repos/o/r/pulls"],
            &["api", "repos/o/r/pulls", "repos/o/r/issues"],
            // Every spelling of a method, a field, an input or a header.
            &["api", "-X", "POST", "repos/o/r/issues"],
            &["api", "-XPOST", "repos/o/r/issues"],
            &["api", "--method", "DELETE", "repos/o/r/x"],
            &["api", "--method=POST", "repos/o/r/x"],
            &["api", "-f", "a=b", "repos/o/r/x"],
            &["api", "-fa=b", "repos/o/r/x"],
            &["api", "-F", "a=b", "repos/o/r/x"],
            &["api", "-Fa=b", "repos/o/r/x"],
            &["api", "--field", "a=b", "repos/o/r/x"],
            &["api", "--field=a=b", "repos/o/r/x"],
            &["api", "--raw-field", "a=b", "repos/o/r/x"],
            &["api", "--raw-field=a=b", "repos/o/r/x"],
            &["api", "--input", "f", "repos/o/r/x"],
            &["api", "--input=f", "repos/o/r/x"],
            &["api", "-H", "X-HTTP-Method-Override: POST", "repos/o/r/x"],
            &[
                "api",
                "--header",
                "X-HTTP-Method-Override: POST",
                "repos/o/r/x",
            ],
            &[
                "api",
                "--header=X-HTTP-Method-Override: POST",
                "repos/o/r/x",
            ],
            // A jq expression is evaluated in the process and can read the environment.
            &["api", "--jq", "$ENV.GH_TOKEN", "repos/x/y"],
            &["api", "-q", "env", "repos/x/y"],
            &["api", "--jq=env", "repos/x/y"],
            &["api", "repos/x/y", "--jq", ".x"],
            // A path that climbs out of `repos/`.
            &["api", "repos/../../user"],
            &["api", "repos/o/../../user"],
            &["api", "repos/o/r/.."],
            &["api", "repos/o/r/%2e%2e/x"],
            &["api", "repos/o/r/pulls?x=../y"],
            // Unknown flags and positionals of `pr` and `run`.
            &["pr", "list", "--admin"],
            &["pr", "list", "--auto"],
            &["pr", "list", "--squash"],
            &["pr", "list", "--rebase"],
            &["pr", "list", "--repo=o/r"],
            &["pr", "list", "--repo", "--json"],
            &["pr", "list", "1"],
            &["pr", "view", "x", "--repo", "o/r"],
            &["pr", "view", "1", "2"],
            &["run", "list", "--web"],
            &["run", "list", "--repo", "o/r", "--exit-status"],
        ] {
            assert!(!gh_call_allowed(&strings(bad)), "{bad:?}");
        }
        // The check is enforced where the calls are made: a forbidden call never reaches the runner.
        let r = reads(Rec::new(|_| unreachable!()));
        assert!(r.gh(&["pr", "merge", "1"]).is_err());
        assert!(r.gh(&["api", "--method=POST", "repos/o/r/x"]).is_err());
        assert!(r.runner.calls.borrow().is_empty());
    }

    /// A shell the test keeps a hand on after `with_shell` took the box.
    struct Shared(std::rc::Rc<crate::shared::shell::Recorder>);

    impl crate::shared::shell::Shell for Shared {
        fn run(&self, cmd: &crate::shared::shell::Cmd) -> crate::shared::shell::CmdOut {
            self.0.run(cmd)
        }
    }

    #[test]
    fn a_git_read_has_a_limit_and_one_that_times_out_is_a_failed_read() {
        let timed_out = || crate::shared::shell::CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        };
        let recorder = std::rc::Rc::new(crate::shared::shell::Recorder::new(vec![
            timed_out(),
            timed_out(),
            timed_out(),
        ]));
        let r = reads(Rec::new(|_| unreachable!())).with_shell(Box::new(Shared(recorder.clone())));
        // A fetch has five minutes; the other reads a minute.
        assert!(
            r.fetch_base()
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        assert!(
            r.changed_files(&"a".repeat(40))
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        // A head that cannot be told from a timed-out check is unknown, never "not in main".
        assert_eq!(r.head_in_main(7, &"a".repeat(40)), None);
        let calls = recorder.calls.borrow();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls.iter().all(|c| c.program == "git"));
        assert_eq!(calls[0].timeout, Duration::from_secs(300), "{:?}", calls[0]);
        assert_eq!(calls[1].timeout, Duration::from_secs(60), "{:?}", calls[1]);
        assert_eq!(
            calls[2].timeout,
            Duration::from_secs(300),
            "the fetch of head_in_main"
        );
    }

    #[test]
    fn git_runs_only_an_allow_list_of_verbs() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_with_main(root.path());
        let r = reads_in(Rec::new(|_| unreachable!()), &clone);
        for verb in [
            "merge",
            "rebase",
            "cherry-pick",
            "commit",
            "push",
            "branch",
            "reset",
            "checkout",
            "worktree",
            "config",
        ] {
            let err = r.git(&strings(&[verb, "-q"])).unwrap_err().to_string();
            assert!(err.contains("not allowed"), "{verb}: {err}");
            assert!(r.git_output(&strings(&[verb])).is_err(), "{verb}");
        }
        // `-c key=value` before the verb does not hide it, and only one `-c` is let through.
        assert!(
            r.git(&strings(&["-c", "core.quotePath=false", "push"]))
                .unwrap_err()
                .to_string()
                .contains("not allowed")
        );
        for (key, verb) in [
            ("core.sshCommand=x", "fetch"),
            ("diff.external=x", "diff"),
            ("core.fsmonitor=x", "diff"),
            ("core.quotePath=true", "diff"),
            ("core.quotePath=false;x", "diff"),
        ] {
            let err = r.git(&strings(&["-c", key, verb])).unwrap_err().to_string();
            assert!(err.contains("not allowed"), "{key}: {err}");
        }
        assert!(
            r.git(&strings(&[
                "-c",
                "core.quotePath=false",
                "diff",
                "--name-only",
                "HEAD",
                "--"
            ]))
            .is_ok()
        );
        assert!(
            r.git(&strings(&["--exec-path=/x", "diff"])).is_err(),
            "an option before the verb is refused"
        );
        for verb in ["ls-remote", "fetch", "diff", "merge-base"] {
            assert!(GIT_VERBS.contains(&verb));
        }
    }

    #[test]
    fn new_checks_the_repository_and_the_base() {
        let ok = |repo: &str, base: &str| {
            MergeReads::new(
                repo.into(),
                base.into(),
                Rec::new(|_| unreachable!()),
                PathBuf::from("/x"),
            )
            .is_ok()
        };
        assert!(ok("alandovskis/cityloom", "main"));
        for repo in [
            "", "cityloom", "a/b/c", "a/", "/b", "-a/b", "a/-b", "a b/c", "a/b?x=1", "a/b;c",
        ] {
            assert!(!ok(repo, "main"), "{repo:?}");
        }
        for base in ["", "-x", "a b", "main..x"] {
            assert!(!ok("o/r", base), "{base:?}");
        }
    }

    #[test]
    fn a_check_without_a_link_has_an_empty_one_but_not_without_a_name_or_bucket() {
        let (lines, _) = reads(Lenient(
            r#"[{"bucket":"pass","name":"CI"},{"bucket":"fail","name":"S","link":null}]"#.into(),
            String::new(),
        ))
        .check_lines(5)
        .unwrap();
        assert_eq!(
            lines.iter().map(|l| l.link.as_str()).collect::<Vec<_>>(),
            ["", ""]
        );
        for bad in [
            r#"[{"bucket":"pass","link":"l"}]"#,
            r#"[{"name":"CI","link":"l"}]"#,
        ] {
            assert!(
                reads(Lenient(bad.into(), String::new()))
                    .check_lines(5)
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn merged_at_must_be_present_and_null_means_unmerged() {
        let mut absent = rest_pr(5, "integration/x", true, "Bot", BATCH_BODY);
        absent.as_object_mut().unwrap().remove("merged_at");
        assert!(
            rest_reads(pages(std::slice::from_ref(&absent), 100))
                .merged_batches()
                .is_err()
        );
        assert!(
            rest_reads(pages(std::slice::from_ref(&absent), 100))
                .closed_unmerged_for("integration/x")
                .is_err()
        );
        // Null is an unmerged PR: not a batch, and a closed one.
        let unmerged = rest_pr(6, "integration/x", false, "Bot", BATCH_BODY);
        assert_eq!(
            rest_reads(pages(std::slice::from_ref(&unmerged), 100))
                .merged_batches()
                .unwrap(),
            []
        );
        assert_eq!(
            rest_reads(pages(std::slice::from_ref(&unmerged), 100))
                .closed_unmerged_for("integration/x")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_quoted_gh_failure_in_an_unreadable_open_integration_is_redacted() {
        let r = reads(Rec::new(|_| {
            Err(SourceError::Command(
                "gh failed: Bearer abcdef0123456789abcdef".into(),
            ))
        }));
        let OpenIntegration::Unreadable(why) = r.open_integration() else {
            panic!()
        };
        assert!(!why.contains("abcdef0123456789abcdef"), "{why}");
    }

    #[test]
    fn a_bad_sha_or_branch_never_reaches_git_or_gh() {
        for bad in ["", "abc", "-x", &"A".repeat(40), &format!("{SHA_A}0")] {
            assert!(check_sha(bad).is_err(), "{bad:?}");
        }
        assert!(check_sha(SHA_A).is_ok());
        for bad in ["", "-x", "a b", "a..b", "/a", "a/", "a\nb", "a;b", "a$b"] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
        assert!(check_branch("integration/20261201-1000").is_ok());
        assert!(check_branch("alex/clm-109-quebec.x_y").is_ok());
    }

    // ---- the integration run's reads (`IGh`) ----

    /// A reader whose `gh` answers `answer` to every call, and records the calls.
    fn answering(answer: &'static str) -> MergeReads<Rec> {
        reads(Rec::new(move |_| Ok(answer.to_string())))
    }

    fn failing() -> MergeReads<Rec> {
        reads(Rec::new(|_| {
            Err(SourceError::Command("gh failed: boom".into()))
        }))
    }

    #[test]
    fn gh_allows_run_view_for_the_log_and_the_attempt_only() {
        for ok in [
            &["run", "view", "123", "--repo", "o/r", "--log-failed"][..],
            &["run", "view", "123", "--repo", "o/r", "--json", "attempt"],
            &["run", "view", "--log-failed", "--repo", "o/r", "123"],
        ] {
            assert!(gh_call_allowed(&strings(ok)), "{ok:?}");
        }
        for bad in [
            &["run", "view"][..],
            &["run", "view", "--log-failed", "--repo", "o/r"],
            &["run", "view", "1", "2", "--log-failed"],
            &["run", "view", "x", "--log-failed"],
            &["run", "view", "1", "--web"],
            &["run", "view", "1", "--log"],
            &["run", "view", "1", "--exit-status"],
            &["run", "view", "1", "--job", "5"],
            &["run", "view", "1", "--log-failed=true"],
            &["run", "view", "1", "--repo=o/r"],
            &["run", "view", "1", "--repo"],
            &["run", "view", "1", "--json", "--log-failed"],
            &["run", "rerun", "1"],
            &["run", "rerun", "1", "--failed"],
            &["run", "cancel", "1"],
            &["run", "delete", "1"],
            &["run", "watch", "1"],
            &["run", "download", "1"],
            &["workflow", "run", "x"],
        ] {
            assert!(!gh_call_allowed(&strings(bad)), "{bad:?}");
        }
    }

    #[test]
    fn failed_log_reads_the_log_of_the_run() {
        let r = answering("line one\nline two\n");
        assert_eq!(IGh::failed_log(&r, 123).unwrap(), "line one\nline two\n");
        assert_eq!(
            r.runner.calls.borrow()[0],
            strings(&["run", "view", "123", "--repo", "o/r", "--log-failed"])
        );
    }

    #[test]
    fn a_log_that_was_read_and_holds_nothing_is_empty_not_an_error() {
        assert_eq!(IGh::failed_log(&answering(""), 123).unwrap(), "");
    }

    #[test]
    fn a_failed_log_read_is_an_error() {
        assert!(IGh::failed_log(&failing(), 123).is_err());
    }

    #[test]
    fn run_attempt_reads_the_attempt() {
        let r = answering(r#"{"attempt":2}"#);
        assert_eq!(IGh::run_attempt(&r, 9).unwrap(), 2);
        assert_eq!(
            r.runner.calls.borrow()[0],
            strings(&["run", "view", "9", "--repo", "o/r", "--json", "attempt"])
        );
        for bad in [
            r#"{}"#,
            r#"{"attempt":null}"#,
            r#"{"attempt":"2"}"#,
            r#"{"attempt":0}"#,
            "",
            "x",
        ] {
            assert!(
                IGh::run_attempt(&reads(Rec::new(move |_| Ok(bad.to_string()))), 9).is_err(),
                "{bad}"
            );
        }
        assert!(IGh::run_attempt(&failing(), 9).is_err());
    }

    #[test]
    fn merge_read_reads_the_state_and_the_merge_commit() {
        let merged = format!(r#"{{"state":"MERGED","mergeCommit":{{"oid":"{SHA_A}"}}}}"#);
        let r = reads(Rec::new(move |_| Ok(merged.clone())));
        assert_eq!(
            IGh::merge_read(&r, 5).unwrap(),
            MergeRead {
                state: "MERGED".into(),
                merge_commit: Some(SHA_A.into())
            }
        );
        assert_eq!(
            r.runner.calls.borrow()[0],
            strings(&[
                "pr",
                "view",
                "5",
                "--repo",
                "o/r",
                "--json",
                "state,mergeCommit"
            ])
        );
        let open = answering(r#"{"state":"OPEN","mergeCommit":null}"#);
        assert_eq!(
            IGh::merge_read(&open, 5).unwrap(),
            MergeRead {
                state: "OPEN".into(),
                merge_commit: None
            }
        );
        for bad in [
            r#"{"state":"MERGED"}"#,
            r#"{"mergeCommit":null}"#,
            r#"{"state":"MERGED","mergeCommit":{"oid":"abc"}}"#,
            "[]",
        ] {
            assert!(
                IGh::merge_read(&reads(Rec::new(move |_| Ok(bad.to_string()))), 5).is_err(),
                "{bad}"
            );
        }
        assert!(IGh::merge_read(&failing(), 5).is_err());
    }

    #[test]
    fn pr_branch_reads_the_state_head_fork_flag_and_branch() {
        let json = format!(
            r#"{{"state":"MERGED","headRefOid":"{SHA_A}","isCrossRepository":false,"headRefName":"alex/clm-1-x"}}"#
        );
        let r = reads(Rec::new(move |_| Ok(json.clone())));
        assert_eq!(
            IGh::pr_branch(&r, 7).unwrap(),
            PrBranch {
                state: "MERGED".into(),
                head: SHA_A.into(),
                cross_repo: false,
                branch: "alex/clm-1-x".into()
            }
        );
        assert_eq!(
            r.runner.calls.borrow()[0],
            strings(&[
                "pr",
                "view",
                "7",
                "--repo",
                "o/r",
                "--json",
                "state,headRefOid,isCrossRepository,headRefName"
            ])
        );
        for bad in [
            r#"{"state":"MERGED"}"#,
            r#"{"state":"MERGED","headRefOid":"abc","isCrossRepository":false,"headRefName":"b"}"#,
        ] {
            assert!(
                IGh::pr_branch(&reads(Rec::new(move |_| Ok(bad.to_string()))), 7).is_err(),
                "{bad}"
            );
        }
        assert!(IGh::pr_branch(&failing(), 7).is_err());
    }

    fn integration_json(head_repo: &str) -> String {
        format!(
            r#"{{"user":{{"type":"Bot"}},"state":"open","draft":false,"base":{{"ref":"main"}},"head":{{"repo":{head_repo},"ref":"integration/20261205-1400","sha":"{SHA_B}"}},"created_at":"2026-12-05T14:00:02Z"}}"#
        )
    }

    #[test]
    fn integration_pr_reads_every_field_of_the_rest_answer() {
        let json = integration_json(r#"{"full_name":"o/r"}"#);
        let r = reads(Rec::new(move |_| Ok(json.clone())));
        let pr = IGh::integration_pr(&r, 50).unwrap();
        assert_eq!(
            pr,
            IntegrationPr {
                user_type: "Bot".into(),
                state: "open".into(),
                draft: false,
                base: "main".into(),
                head_repo: "o/r".into(),
                head_ref: "integration/20261205-1400".into(),
                head_sha: SHA_B.into(),
                created_at: 1_796_479_202,
            }
        );
        assert_eq!(
            r.runner.calls.borrow()[0],
            strings(&["api", "repos/o/r/pulls/50"])
        );
    }

    #[test]
    fn an_integration_pr_with_a_deleted_fork_or_a_bad_time_is_an_error_not_a_pr_that_looks_right() {
        for json in [
            integration_json("null"),
            integration_json(r#"{"full_name":"o/r"}"#).replace("2026-12-05T14:00:02Z", "yesterday"),
            "{}".to_string(),
        ] {
            assert!(IGh::integration_pr(&reads(Rec::new(move |_| Ok(json.clone()))), 50).is_err());
        }
        assert!(IGh::integration_pr(&failing(), 50).is_err());
    }

    #[test]
    fn the_pr_reads_of_the_pass_use_pr_view_json() {
        let r = answering(
            r#"{"author":{"login":"app"},"body":"text\r\n","url":"https://github.com/o/r/pull/9"}"#,
        );
        assert_eq!(r.pr_author(9).unwrap(), "app");
        assert_eq!(IGh::pr_body(&r, 9).unwrap(), "text\r\n");
        assert_eq!(r.pr_url(9).unwrap(), "https://github.com/o/r/pull/9");
        let calls = r.runner.calls.borrow();
        assert_eq!(
            calls[0],
            strings(&["pr", "view", "9", "--repo", "o/r", "--json", "author"])
        );
        assert_eq!(
            calls[1],
            strings(&["pr", "view", "9", "--repo", "o/r", "--json", "body"])
        );
        assert_eq!(
            calls[2],
            strings(&["pr", "view", "9", "--repo", "o/r", "--json", "url"])
        );
        drop(calls);
        assert_eq!(
            IGh::pr_body(&answering(r#"{"body":null}"#), 9).unwrap(),
            "",
            "a PR with no description has a null body"
        );
        for bad in ["{}", "[]", r#"{"author":null}"#] {
            let r = reads(Rec::new(move |_| Ok(bad.to_string())));
            assert!(
                r.pr_author(9).is_err() && IGh::pr_body(&r, 9).is_err() && r.pr_url(9).is_err(),
                "{bad}"
            );
        }
        assert!(
            failing().pr_author(9).is_err()
                && IGh::pr_body(&failing(), 9).is_err()
                && failing().pr_url(9).is_err()
        );
    }

    #[test]
    fn the_trait_reads_are_the_inherent_reads_with_text_errors() {
        let json = format!(
            r#"{{"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"{SHA_A}","mergeStateStatus":"CLEAN"}}"#
        );
        let r = reads(Rec::new(move |_| Ok(json.clone())));
        assert_eq!(IGh::pr_view(&r, 3).unwrap().head, SHA_A);
        assert!(IGh::pr_view(&failing(), 3).is_err());
        assert!(IGh::reviews(&answering("not json"), 3).is_err());
        let (lines, stderr) = IGh::check_lines(
            &reads(Lenient(
                "[]".into(),
                "no checks reported on the 'x' branch".into(),
            )),
            3,
        )
        .unwrap();
        assert!(lines.is_empty() && stderr.contains("no checks reported"));
    }

    #[test]
    fn postsubmit_latest_is_an_error_when_no_run_exists() {
        assert!(IGh::postsubmit_latest(&answering("[]")).is_err());
        let ok = answering(
            r#"[{"databaseId":9,"status":"completed","conclusion":"success","url":"https://x/9"}]"#,
        );
        assert_eq!(IGh::postsubmit_latest(&ok).unwrap().id, 9);
        assert!(IGh::postsubmit_latest(&failing()).is_err());
    }

    #[test]
    fn the_closed_pr_list_is_read_once_per_pass() {
        let r = reads(Rec::new(|args| {
            assert!(
                args.iter().any(|a| a.contains("state=closed")),
                "only the closed list is read here: {args:?}"
            );
            Ok("[]".to_string())
        }));
        r.merged_batches().unwrap();
        r.closed_unmerged_for("integration/20261205-1400").unwrap();
        r.closed_unmerged_for("integration/20261205-1500").unwrap();
        assert_eq!(
            r.runner.calls.borrow().len(),
            1,
            "one read, however many branches are kept"
        );
    }

    #[test]
    fn a_failed_closed_list_read_is_not_cached() {
        let n = std::cell::Cell::new(0);
        let r = reads(Rec::new(move |_| {
            n.set(n.get() + 1);
            if n.get() == 1 {
                Err(SourceError::Command("boom".into()))
            } else {
                Ok("[]".to_string())
            }
        }));
        assert!(r.merged_batches().is_err());
        assert!(r.merged_batches().is_ok(), "the next call reads again");
    }

    #[test]
    fn reviews_checked_tells_a_ghost_account_from_a_failed_read() {
        let page = |body: &'static str| reads(Rec::new(move |_| Ok(body.to_string())));
        let ghost = r#"[{"id":1,"user":null,"state":"CHANGES_REQUESTED","author_association":"MEMBER","commit_id":"x","submitted_at":"2026-12-05T14:00:02Z"}]"#;
        assert!(
            matches!(page(ghost).reviews_checked(7), Err(ReviewsError::Unparseable(e)) if e.contains("review 0"))
        );
        let unknown_state = r#"[{"id":1,"user":{"id":1,"login":"a","type":"User"},"state":"WHAT","author_association":"MEMBER","commit_id":"x","submitted_at":"2026-12-05T14:00:02Z"}]"#;
        assert!(matches!(
            page(unknown_state).reviews_checked(7),
            Err(ReviewsError::Unparseable(_))
        ));
        // Nothing was learned: the read failed, came back cut off, empty or not a list.
        assert!(
            matches!(failing().reviews_checked(7), Err(ReviewsError::Failed(e)) if e.contains("boom"))
        );
        for bad in ["", "[{\"id\":1", "{}", "null", "text"] {
            assert!(
                matches!(page(bad).reviews_checked(7), Err(ReviewsError::Failed(_))),
                "{bad:?}"
            );
        }
        assert_eq!(page("[]").reviews_checked(7).unwrap(), vec![]);
    }
}
