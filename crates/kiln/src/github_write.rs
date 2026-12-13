//! Pushes, the evidence branch and the pull request, all as the GitHub App (`factory-evidence` steps 3 and 4, README
//! **Acting on GitHub as the App**).
//!
//! The token comes fresh from `factory.py token` for each push and each `gh` call and lives only in the `env_only` of
//! that command, marked secret: never argv, never `Debug`, never an error text (every text shown is scrubbed). A rejected
//! push is a hand-back: no force and no second attempt, except the evidence branch's own retry, which fetches and rebases
//! first. Only the issue's own branch (`clm-<n>-<slug>`, in its own worktree `clm-<n>`) is ever pushed.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::claude::redact;
use kiln_core::gates::LevelOutcome;
use kiln_core::pr_text::{PrInput, edit_body, evidence_url, pr_body, pr_title};
use serde_json::Value;

use crate::batch_cmd::{BatchPy, Secret};
use crate::git_host::{GitHost, RebaseOutcome, SCRATCH_PREFIX};
use crate::integrate::{pr_number_of, scrub_urls, write_private};
use crate::shared::shell::{Cmd, CmdOut, Shell};
use crate::shared::source::SecretString;

const GH_TIMEOUT: Duration = Duration::from_secs(120);
const PUSH_ATTEMPTS: usize = 5;
/// The largest file of the evidence, and the longest name.
pub const MAX_EVIDENCE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 100;
/// What GitHub takes as a pull request's body.
const MAX_BODY_CHARS: usize = 65536;
const SHOWN: usize = 1500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    /// Anything that kept the branch from going up (the remote's rejection, a refused branch, no token): a hand-back.
    Rejected(String),
}

/// What `find_pr` found: the open PR of the branch that is ours, and the PRs of forks that carry the same branch name
/// (never edited; the caller may mention them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub pr: Option<PrRef>,
    pub ignored_forks: Vec<u64>,
}

/// An open pull request of a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRef {
    pub number: u64,
    pub url: String,
    pub head: String,
    pub author_is_bot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrError {
    /// More than one open PR for the branch: the caller stops the issue.
    Multiple(Vec<u64>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrWrite {
    /// `body_pending`: the body still says `Merge #<PR number>`, because the edit that puts the number in failed; the next
    /// `edit_pr` (which every pass makes for the head it finds) writes it.
    Opened {
        number: u64,
        url: String,
        body_pending: bool,
        ignored_forks: Vec<u64>,
    },
    Edited {
        number: u64,
        url: String,
        ignored_forks: Vec<u64>,
    },
}

pub struct Pub<'a> {
    /// The main checkout: the evidence branch's scratch worktrees are made from it.
    pub git: GitHost<'a>,
    pub shell: &'a dyn Shell,
    /// `BatchPy::app_token`, called afresh for each command that needs it.
    pub token: &'a dyn Fn() -> Result<Secret, String>,
    /// `<owner>/<name>`.
    pub repo: &'a str,
    pub base: &'a str,
    pub evidence_branch: &'a str,
}

/// `gh <args>` as the App: exactly these variables, the token among them and named secret, so it is in no argument list,
/// log or `Debug`. `shielded` for a command past its point of no return.
pub(crate) fn app_gh_cmd(args: &[&str], token: &Secret, shielded: bool) -> Cmd {
    let mut cmd = Cmd::new("gh", args, GH_TIMEOUT);
    let mut env = vec![
        ("LC_ALL".to_string(), "C".to_string()),
        ("GH_TOKEN".to_string(), token.expose().to_string()),
        ("GH_PROMPT_DISABLED".to_string(), "1".to_string()),
        ("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string()),
        ("NO_COLOR".to_string(), "1".to_string()),
    ];
    for name in ["PATH", "HOME"] {
        if let Ok(value) = std::env::var(name) {
            env.push((name.to_string(), value));
        }
    }
    cmd.env_only = Some(env);
    cmd.secret_env = vec!["GH_TOKEN".to_string()];
    cmd.shielded = shielded;
    cmd
}

/// `text` with the token, URL credentials and anything that looks like a secret hidden, cut short.
pub(crate) fn scrub(text: &str, secrets: &[&str]) -> String {
    let secrets: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
    let text = redact(&scrub_urls(text.trim()), &secrets).replace("x-access-token", "[redacted]");
    text.chars().take(SHOWN).collect()
}

fn digits(text: &str) -> Option<u64> {
    (!text.is_empty()
        && text.len() <= 9
        && !text.starts_with('0')
        && text.bytes().all(|b| b.is_ascii_digit()))
    .then(|| text.parse().ok())
    .flatten()
}

/// The number of an issue's branch `clm-<n>-<slug>` (slug of lowercase letters, digits and hyphens).
fn branch_number(branch: &str) -> Option<u64> {
    let rest = branch.strip_prefix("clm-")?;
    let (n, slug) = rest.split_once('-')?;
    let slug_ok = !slug.is_empty()
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    slug_ok.then(|| digits(n)).flatten()
}

/// The number of an issue's key `CLM-<n>`.
fn key_number(key: &str) -> Option<u64> {
    digits(key.strip_prefix("CLM-")?)
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A version in a title (`1.2.3`): a title never carries one.
fn has_version(title: &str) -> bool {
    let bytes = title.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut groups = 1;
            let mut j = i;
            loop {
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                    groups += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if groups >= 3 {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

/// A name of an evidence file: one path component of letters, digits, `.`, `_` and `-`, starting with a letter or digit.
fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.contains("..")
}

/// A name of an acceptance screenshot: `[A-Za-z0-9][A-Za-z0-9.-]*\.png`, one path component, no `..`.
fn accept_name_ok(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    name.len() <= MAX_NAME_BYTES
        && stem.starts_with(|c: char| c.is_ascii_alphanumeric())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && !name.contains("..")
}

/// The file starts with the PNG signature (the handle is opened without following a link).
fn check_png(path: &Path) -> Result<(), String> {
    const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("{} cannot be opened: {e}", path.display()))?;
    let mut head = Vec::new();
    file.take(MAGIC.len() as u64)
        .read_to_end(&mut head)
        .map_err(|e| format!("{} cannot be read: {e}", path.display()))?;
    if head == MAGIC {
        Ok(())
    } else {
        Err(format!("{} is not a PNG image", path.display()))
    }
}

/// What one publication writes to the evidence branch: where, what is staged, and the commit.
struct Plan {
    /// The folder of the files, relative to the worktree.
    rel: PathBuf,
    /// The path that is staged (and, when `replace`, removed first).
    stage: String,
    replace: bool,
    /// Each file must be a PNG.
    png: bool,
    message: String,
}

/// A regular file (not a link) of at most [`MAX_EVIDENCE_FILE_BYTES`], read from the folder.
fn check_source(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{} cannot be read: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_EVIDENCE_FILE_BYTES {
        return Err(format!(
            "{} is larger than {MAX_EVIDENCE_FILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(())
}

/// The commits of the evidence branch need a branch name that is plain and not a branch of the product.
fn evidence_branch_ok(branch: &str, base: &str) -> bool {
    !branch.is_empty()
        && branch != base
        && !branch.starts_with("clm-")
        && !branch.starts_with(SCRATCH_PREFIX)
        && !matches!(branch, "main" | "master" | "HEAD")
        && branch.starts_with(|c: char| c.is_ascii_alphanumeric())
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && !branch.contains("..")
        && !branch.ends_with(['/', '.'])
        && !branch.starts_with("refs/")
}

/// The scratch worktree of the evidence branch. It is removed on every path: `finish` says what went wrong, and `Drop`
/// does the same unseen if a panic gets there first.
struct Scratch<'a, 'g> {
    git: &'a GitHost<'g>,
    dir: Option<tempfile::TempDir>,
    wt: PathBuf,
    /// The orphan branch's name, once it exists as a ref (after its first commit).
    branch: Option<String>,
}

impl<'a, 'g> Scratch<'a, 'g> {
    fn new(git: &'a GitHost<'g>) -> Result<Scratch<'a, 'g>, String> {
        let dir = private_dir(SCRATCH_PREFIX)?;
        let wt = dir.path().join("wt");
        Ok(Scratch {
            git,
            dir: Some(dir),
            wt,
            branch: None,
        })
    }

    fn name(&self) -> String {
        self.dir
            .as_ref()
            .and_then(|d| d.path().file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn finish(&mut self) -> Result<(), String> {
        let Some(dir) = self.dir.take() else {
            return Ok(());
        };
        let mut problems: Vec<String> = Vec::new();
        if self.wt.exists() {
            if let Err(e) = self.git.scratch_worktree_remove(&self.wt) {
                problems.push(e.to_string());
            }
            let _ = std::fs::remove_dir_all(&self.wt);
        }
        if let Err(e) = self.git.worktree_prune() {
            problems.push(e.to_string());
        }
        if let Some(branch) = self.branch.take()
            && let Err(e) = self.git.delete_scratch_branch(&branch)
        {
            problems.push(e.to_string());
        }
        if let Err(e) = dir.close() {
            problems.push(format!("the scratch folder is not removed: {e}"));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(scrub(&problems.join("; "), &[]))
        }
    }
}

impl Drop for Scratch<'_, '_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl Pub<'_> {
    fn fresh(&self) -> Result<Secret, String> {
        (self.token)()
    }

    /// `gh <args>` as the App: the token in the child's environment alone.
    fn gh(&self, args: &[&str], token: &Secret, shielded: bool) -> CmdOut {
        self.shell.run(&app_gh_cmd(args, token, shielded))
    }

    /// Pushes the issue's own branch from its worktree. A rejection (or anything else that stops the push) is a
    /// hand-back: it is not tried again and never forced.
    pub fn push_branch(&self, issue_dir: &Path, branch: &str) -> PushOutcome {
        self.push_branch_leased(issue_dir, branch, None)
    }

    /// `push_branch`, as `--force-with-lease=<branch>:<old head>` when `old_head` is given: only right after Kiln's own
    /// rebase of the issue's branch, the lease naming the head the PR had before it (the merge station's step 2).
    pub fn push_branch_leased(
        &self,
        issue_dir: &Path,
        branch: &str,
        old_head: Option<&str>,
    ) -> PushOutcome {
        let Some(number) = branch_number(branch) else {
            return PushOutcome::Rejected(format!(
                "{branch:?} is not the branch of an issue (clm-<n>-<slug>)"
            ));
        };
        if issue_dir.file_name().and_then(|n| n.to_str()) != Some(format!("clm-{number}").as_str())
        {
            return PushOutcome::Rejected(format!(
                "{} is not the worktree of clm-{number}",
                issue_dir.display()
            ));
        }
        let git = GitHost {
            shell: self.shell,
            repo: issue_dir.to_path_buf(),
        };
        match git.current_branch() {
            Ok(current) if current == branch => {}
            Ok(current) => {
                return PushOutcome::Rejected(format!(
                    "the worktree has {current:?} checked out, not {branch}"
                ));
            }
            Err(e) => return PushOutcome::Rejected(scrub(&e.to_string(), &[])),
        }
        let secret = match self.fresh() {
            Ok(secret) => secret,
            Err(e) => {
                return PushOutcome::Rejected(format!(
                    "no token of the App, so nothing was pushed: {}",
                    scrub(&e, &[])
                ));
            }
        };
        let token = SecretString::new(secret.expose().to_string());
        match git.push(branch, old_head.map(|sha| (branch, sha)), &token) {
            Ok(()) => PushOutcome::Pushed,
            Err(e) => PushOutcome::Rejected(scrub(&e.to_string(), &[secret.expose()])),
        }
    }

    /// Publishes the evidence files `names` of `folder` to the evidence branch under `clm-<n>/<head>/`, and returns their
    /// links in the order given. Never the PR's branch.
    pub fn publish_evidence(
        &self,
        key: &str,
        head: &str,
        folder: &Path,
        names: &[String],
    ) -> Result<Vec<String>, String> {
        let number =
            key_number(key).ok_or_else(|| format!("{key:?} is not an issue key (CLM-<n>)"))?;
        if !is_sha(head) {
            return Err(format!("{head:?} is not a commit id"));
        }
        if !evidence_branch_ok(self.evidence_branch, self.base) {
            return Err(format!(
                "{:?} is not a safe evidence branch",
                self.evidence_branch
            ));
        }
        if names.is_empty() {
            return Err("there are no evidence files to publish".to_string());
        }
        if !folder.is_absolute() || !folder.is_dir() {
            return Err(format!("{} is not the evidence folder", folder.display()));
        }
        for (i, name) in names.iter().enumerate() {
            if !name_ok(name) {
                return Err(format!("{name:?} is not a name an evidence file may have"));
            }
            if names[..i].contains(name) {
                return Err(format!("{name:?} is listed twice"));
            }
            check_source(&folder.join(name))?;
        }
        let urls: Vec<String> = names
            .iter()
            .map(|name| evidence_url(self.repo, self.evidence_branch, key, head, name))
            .collect();
        let plan = Plan {
            rel: PathBuf::from(format!("clm-{number}")).join(head),
            stage: format!("clm-{number}"),
            replace: false,
            png: false,
            message: format!("Evidence for {key} at {head}"),
        };
        self.publish_plan(&plan, folder, names, urls)
    }

    /// Publishes the acceptance screenshots `names` (PNG files) of `folder` to the evidence branch under
    /// `clm-<n>/<head>/accept-<k>/` (`factory-accept` step 8), in one commit `Acceptance <k> for CLM-<n> at <head>`, and
    /// returns their links in the order given. A folder of that name already on the branch is removed first (`git rm -r`).
    /// Never the PR's branch.
    pub fn publish_accept(
        &self,
        key: &str,
        head: &str,
        k: u32,
        folder: &Path,
        names: &[String],
    ) -> Result<Vec<String>, String> {
        let number =
            key_number(key).ok_or_else(|| format!("{key:?} is not an issue key (CLM-<n>)"))?;
        if !is_sha(head) {
            return Err(format!("{head:?} is not a commit id"));
        }
        if k == 0 {
            return Err("acceptance rounds start at 1".to_string());
        }
        if !evidence_branch_ok(self.evidence_branch, self.base) {
            return Err(format!(
                "{:?} is not a safe evidence branch",
                self.evidence_branch
            ));
        }
        if names.is_empty() {
            return Err("there are no acceptance screenshots to publish".to_string());
        }
        if !folder.is_absolute() || !folder.is_dir() {
            return Err(format!("{} is not the acceptance folder", folder.display()));
        }
        let mut total: u64 = 0;
        for (i, name) in names.iter().enumerate() {
            if !accept_name_ok(name) {
                return Err(format!(
                    "{name:?} is not a name an acceptance screenshot may have"
                ));
            }
            if names[..i].iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return Err(format!("{name:?} is listed twice"));
            }
            let path = folder.join(name);
            check_source(&path)?;
            check_png(&path)?;
            total += std::fs::symlink_metadata(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .len();
        }
        if total > MAX_EVIDENCE_FILE_BYTES {
            return Err(format!(
                "the acceptance screenshots are together larger than {MAX_EVIDENCE_FILE_BYTES} bytes"
            ));
        }
        let sub = format!("accept-{k}");
        let urls: Vec<String> = names
            .iter()
            .map(|name| {
                evidence_url(
                    self.repo,
                    self.evidence_branch,
                    key,
                    head,
                    &format!("{sub}/{name}"),
                )
            })
            .collect();
        let rel = PathBuf::from(format!("clm-{number}")).join(head).join(&sub);
        let plan = Plan {
            stage: rel.to_string_lossy().into_owned(),
            rel,
            replace: true,
            png: true,
            message: format!("Acceptance {k} for {key} at {head}"),
        };
        self.publish_plan(&plan, folder, names, urls)
    }

    fn publish_plan(
        &self,
        plan: &Plan,
        folder: &Path,
        names: &[String],
        urls: Vec<String>,
    ) -> Result<Vec<String>, String> {
        let mut scratch = Scratch::new(&self.git)?;
        let done = self.publish_in(&mut scratch, plan, folder, names);
        let cleaned = scratch.finish();
        match (done, cleaned) {
            (Ok(()), Ok(())) => Ok(urls),
            (Ok(()), Err(e)) => Err(format!(
                "the evidence is published, but its scratch worktree could not be removed: {e}"
            )),
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(c)) => Err(format!(
                "{e}; and the scratch worktree could not be removed: {c}"
            )),
        }
    }

    fn publish_in(
        &self,
        scratch: &mut Scratch,
        plan: &Plan,
        folder: &Path,
        names: &[String],
    ) -> Result<(), String> {
        let ev = self.evidence_branch;
        let failed = |e: crate::git_host::GitError| scrub(&e.to_string(), &[]);
        // A branch that is not there yet is made as an orphan; any other failure of the fetch stops (no orphan over a
        // branch we merely could not read).
        let orphan = match self.git.fetch_branch(ev) {
            Ok(()) => false,
            Err(e) if e.to_string().contains("couldn't find remote ref") => true,
            Err(e) => return Err(failed(e)),
        };
        let _ = self.git.worktree_prune();
        if orphan {
            self.git
                .scratch_worktree_add(&scratch.wt, "HEAD", false)
                .map_err(failed)?;
        } else {
            self.git
                .scratch_worktree_add(&scratch.wt, &format!("origin/{ev}"), true)
                .map_err(failed)?;
        }
        let wt = GitHost {
            shell: self.shell,
            repo: scratch.wt.clone(),
        };
        if orphan {
            wt.checkout_orphan(&scratch.name()).map_err(failed)?;
            wt.unstage_all().map_err(failed)?;
        }
        let dest = scratch.wt.join(&plan.rel);
        // A folder of this name already on the branch has no record linking it: it goes first, as one change with the new one.
        if plan.replace && dest.exists() {
            wt.remove_folder(&plan.stage).map_err(failed)?;
        }
        std::fs::create_dir_all(&dest)
            .map_err(|e| format!("{} cannot be made: {e}", dest.display()))?;
        for name in names {
            copy_evidence(&folder.join(name), &dest.join(name))?;
            if plan.png {
                check_png(&dest.join(name))?;
            }
        }
        wt.add_evidence_folder(&plan.stage).map_err(failed)?;
        // Nothing staged: this very evidence is on the branch already (a pass killed after the push repeats this).
        if wt.status_clean().map_err(failed)? {
            return Ok(());
        }
        wt.commit_evidence(&plan.message).map_err(failed)?;
        if orphan {
            scratch.branch = Some(scratch.name());
        }
        for attempt in 1..=PUSH_ATTEMPTS {
            let secret = self.fresh().map_err(|e| {
                format!(
                    "no token of the App, so nothing was pushed: {}",
                    scrub(&e, &[])
                )
            })?;
            let token = SecretString::new(secret.expose().to_string());
            let Err(rejected) = wt.push_head(ev, &token) else {
                return Ok(());
            };
            let why = scrub(&rejected.to_string(), &[secret.expose()]);
            if attempt == PUSH_ATTEMPTS {
                return Err(format!(
                    "the evidence branch did not take the push in {PUSH_ATTEMPTS} tries (five); the last said: {why}"
                ));
            }
            match self.git.fetch_branch(ev) {
                Ok(()) => match wt
                    .rebase_evidence_onto(&format!("origin/{ev}"))
                    .map_err(failed)?
                {
                    RebaseOutcome::Done => {}
                    RebaseOutcome::Conflict => {
                        return Err(format!(
                            "the evidence cannot be rebased onto origin/{ev}; the push said: {why}"
                        ));
                    }
                },
                // The branch is still not there: the next push is the same commit again.
                Err(e) if e.to_string().contains("couldn't find remote ref") => {}
                Err(e) => return Err(format!("{}; the push said: {why}", failed(e))),
            }
        }
        Err("the evidence push did not run".to_string())
    }

    /// The open PR of `branch` in this repository: none, one, or `PrError::Multiple`. A PR from a fork with the same branch
    /// name is not ours: it is left out and listed in `ignored_forks`.
    pub fn find_pr(&self, branch: &str) -> Result<Found, PrError> {
        branch_number(branch)
            .ok_or_else(|| PrError::Failed(format!("{branch:?} is not the branch of an issue")))?;
        let token = self
            .fresh()
            .map_err(|e| PrError::Failed(format!("no token of the App: {}", scrub(&e, &[]))))?;
        let out = self.gh(
            &[
                "pr",
                "list",
                "--repo",
                self.repo,
                "--head",
                branch,
                "--state",
                "open",
                "--json",
                "number,url,headRefOid,author,isCrossRepository",
            ],
            &token,
            false,
        );
        if out.status != Some(0) {
            return Err(PrError::Failed(format!(
                "gh pr list failed (status {:?}): {}",
                out.status,
                scrub(&out.stderr, &[token.expose()])
            )));
        }
        let (mut ours, forks) = parse_prs(&out.stdout, self.repo)
            .map_err(|e| PrError::Failed(scrub(&e, &[token.expose()])))?;
        let ignored_forks: Vec<u64> = forks.iter().map(|pr| pr.number).collect();
        match ours.len() {
            0 => Ok(Found {
                pr: None,
                ignored_forks,
            }),
            1 => Ok(Found {
                pr: ours.pop(),
                ignored_forks,
            }),
            _ => Err(PrError::Multiple(ours.iter().map(|pr| pr.number).collect())),
        }
    }

    /// Edits the branch's open PR, or opens one when there is none; never a second.
    pub fn open_or_edit_pr(
        &self,
        branch: &str,
        what: &str,
        input: &PrInput,
    ) -> Result<PrWrite, PrError> {
        let failed = |why: String| PrError::Failed(why);
        let number = branch_number(branch)
            .ok_or_else(|| failed(format!("{branch:?} is not the branch of an issue")))?;
        if key_number(&input.key) != Some(number) {
            return Err(failed(format!(
                "{:?} is not the key of {branch}",
                input.key
            )));
        }
        let title = pr_title(input.flow, what, &input.key);
        if has_version(&title) {
            return Err(failed(format!(
                "the title {title:?} holds a version; a PR's title never does"
            )));
        }
        let found = self.find_pr(branch)?;
        if let Some(existing) = found.pr {
            self.edit_pr(existing.number, input)?;
            return Ok(PrWrite::Edited {
                number: existing.number,
                url: existing.url,
                ignored_forks: found.ignored_forks,
            });
        }
        let body = pr_body(input);
        let token = self.fresh().map_err(|e| {
            failed(format!(
                "no token of the App, so nothing was opened: {}",
                scrub(&e, &[])
            ))
        })?;
        let (_dir, file) = private_body(&body, token.expose()).map_err(failed)?;
        let out = self.gh(
            &[
                "pr",
                "create",
                "--repo",
                self.repo,
                "--base",
                self.base,
                "--head",
                branch,
                "--title",
                &title,
                "--body-file",
                &file.to_string_lossy(),
            ],
            &token,
            true,
        );
        let url = out.stdout.trim().to_string();
        let created = match (out.status, pr_number_of(&url, self.repo)) {
            (Some(0), Some(n)) if n > 0 => n,
            (status, _) => {
                return Err(failed(format!(
                    "gh pr create (status {status:?}) did not print the URL of one pull request of {}: {} {}; the PR may have been opened, the next pass looks for it",
                    self.repo,
                    scrub(&out.stdout, &[token.expose()]),
                    scrub(&out.stderr, &[token.expose()])
                )));
            }
        };
        // The new PR's body says `Merge #<PR number>` until it is written again with the number.
        let body_pending = self.edit_pr(created, input).is_err();
        Ok(PrWrite::Opened {
            number: created,
            url,
            body_pending,
            ignored_forks: found.ignored_forks,
        })
    }

    /// Writes the body of the open PR `number` again for `input`: its `Release:` line and `### Product owner` block as
    /// they were. The title is not touched.
    pub fn edit_pr(&self, number: u64, input: &PrInput) -> Result<(), PrError> {
        let failed = |why: String| PrError::Failed(why);
        let hint = u32::try_from(number)
            .map_err(|_| failed(format!("PR number {number} is out of range")))?;
        let token = self
            .fresh()
            .map_err(|e| failed(format!("no token of the App: {}", scrub(&e, &[]))))?;
        let secret = [token.expose()];
        let n = number.to_string();
        let read = self.gh(
            &["pr", "view", &n, "--repo", self.repo, "--json", "body"],
            &token,
            false,
        );
        if read.status != Some(0) {
            return Err(failed(format!(
                "gh pr view failed (status {:?}): {}",
                read.status,
                scrub(&read.stderr, &secret)
            )));
        }
        let old = serde_json::from_str::<Value>(&read.stdout)
            .ok()
            .and_then(|v| v.get("body").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| {
                failed("the body of the PR could not be read from gh's answer".to_string())
            })?;
        let mut new = input.clone();
        new.pr_number_hint = Some(hint);
        let body = edit_body(&old, &new).map_err(|e| {
            failed(format!(
                "the body of #{number} is not edited: {}",
                scrub(&e, &secret)
            ))
        })?;
        let (_dir, file) = private_body(&body, token.expose()).map_err(failed)?;
        let out = self.gh(
            &[
                "pr",
                "edit",
                &n,
                "--repo",
                self.repo,
                "--body-file",
                &file.to_string_lossy(),
            ],
            &token,
            true,
        );
        if out.status != Some(0) {
            return Err(failed(format!(
                "gh pr edit failed (status {:?}): {}",
                out.status,
                scrub(&out.stderr, &secret)
            )));
        }
        Ok(())
    }

    /// The release level `batch.py level` finds for `head` against `origin/<base>`, for an existing PR whose `body` has no
    /// `Release:` line.
    #[allow(dead_code)] // for an existing PR with no `Release:` line, which only the code flow (the skill's) meets: the pass always writes the line
    pub fn release_level(
        &self,
        batch: &BatchPy,
        issue_dir: &Path,
        head: &str,
        body: &str,
    ) -> LevelOutcome {
        if !is_sha(head) {
            return LevelOutcome::Unreadable(format!("{head:?} is not a commit id"));
        }
        let git = GitHost {
            shell: self.shell,
            repo: issue_dir.to_path_buf(),
        };
        if let Err(e) = git.fetch() {
            return LevelOutcome::Unreadable(format!(
                "not fetched: {}",
                scrub(&e.to_string(), &[])
            ));
        }
        let (_dir, file) = match private_body(body, "") {
            Ok(made) => made,
            Err(e) => return LevelOutcome::Unreadable(e),
        };
        batch.level(issue_dir, &format!("origin/{}", self.base), head, &file)
    }
}

/// A new folder only its owner can enter (the temporary directory's mode is the umask's, not 0700).
fn private_dir(prefix: &str) -> Result<tempfile::TempDir, String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|e| format!("no scratch folder: {e}"))?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("the scratch folder cannot be made private: {e}"))?;
    Ok(dir)
}

/// The body in a file of a private folder (0700, the file 0600); both go when the folder is dropped.
fn private_body(body: &str, token: &str) -> Result<(tempfile::TempDir, PathBuf), String> {
    let body = if token.is_empty() {
        body.to_string()
    } else {
        body.replace(token, "[redacted]")
    };
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(format!(
            "the body is longer than the {MAX_BODY_CHARS} characters GitHub takes"
        ));
    }
    let dir = private_dir("kiln-pr-")?;
    let file = dir.path().join("body.md");
    write_private(&file, &body).map_err(|e| format!("the body cannot be written: {e}"))?;
    Ok((dir, file))
}

/// Copies a regular file without following a link, checking the handle itself.
fn copy_evidence(from: &Path, to: &Path) -> Result<(), String> {
    let mut source = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(from)
        .map_err(|e| format!("{} cannot be opened: {e}", from.display()))?;
    let meta = source
        .metadata()
        .map_err(|e| format!("{}: {e}", from.display()))?;
    if !meta.is_file() || meta.len() > MAX_EVIDENCE_FILE_BYTES {
        return Err(format!(
            "{} is not a regular file of the allowed size",
            from.display()
        ));
    }
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(to)
        .map_err(|e| format!("{} cannot be made: {e}", to.display()))?;
    let mut bytes = Vec::new();
    (&mut source)
        .take(MAX_EVIDENCE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{} cannot be read: {e}", from.display()))?;
    if bytes.len() as u64 > MAX_EVIDENCE_FILE_BYTES {
        return Err(format!("{} grew past the allowed size", from.display()));
    }
    target
        .write_all(&bytes)
        .map_err(|e| format!("{} cannot be written: {e}", to.display()))
}

/// `gh pr list --json number,url,headRefOid,author,isCrossRepository`, read exactly: anything off is an error, never a
/// guess. The PRs of this repository, then those of forks.
fn parse_prs(text: &str, repo: &str) -> Result<(Vec<PrRef>, Vec<PrRef>), String> {
    let bad = |what: &str| format!("gh pr list answered something unreadable: {what}");
    let value: Value = serde_json::from_str(text).map_err(|_| bad("not JSON"))?;
    let list = value.as_array().ok_or_else(|| bad("not a list"))?;
    let (mut found, mut forks) = (Vec::new(), Vec::new());
    for item in list {
        let number = item
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .ok_or_else(|| bad("number"))?;
        let url = item
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("url"))?;
        if pr_number_of(url, repo) != Some(number) {
            return Err(bad("url is not the PR's own address in the repository"));
        }
        let head = item
            .get("headRefOid")
            .and_then(Value::as_str)
            .filter(|h| is_sha(h))
            .ok_or_else(|| bad("headRefOid"))?;
        let author = item
            .get("author")
            .and_then(Value::as_object)
            .ok_or_else(|| bad("author"))?;
        let login = author
            .get("login")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("author.login"))?;
        let is_bot = match author.get("is_bot") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(bad("author.is_bot")),
        };
        let cross = item
            .get("isCrossRepository")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad("isCrossRepository"))?;
        let pr = PrRef {
            number,
            url: url.to_string(),
            head: head.to_string(),
            author_is_bot: is_bot || login.ends_with("[bot]") || login.starts_with("app/"),
        };
        if cross {
            forks.push(pr)
        } else {
            found.push(pr)
        }
    }
    Ok((found, forks))
}

#[path = "github_write_owner.rs"]
mod owner;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch_cmd::{BatchPy, Secret};
    use crate::git_host::GitHost;
    use crate::shared::shell::{Cmd, CmdOut, RealShell, Recorder, Shell};
    use kiln_core::gates::{Level, LevelOutcome};
    use kiln_core::pr_text::{PrInput, ProofItem, Release, RiskLevel};
    use kiln_core::record::Flow;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const TOKEN: &str = "ghs_TOPSECRETTOKEN0123";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const BRANCH: &str = "clm-7-a-change";

    fn token() -> Result<Secret, String> {
        Ok(Secret::for_test(TOKEN))
    }

    fn failed(stderr: &str) -> CmdOut {
        CmdOut {
            stdout: String::new(),
            stderr: stderr.to_string(),
            status: Some(1),
        }
    }

    fn input() -> PrInput {
        PrInput {
            key: "CLM-7".into(),
            issue_title: "Document the share links".into(),
            flow: Flow::Docs,
            what_it_does: "Documents the share links".into(),
            behaviours: vec!["A page explains share links.".into()],
            proof: vec![ProofItem::Report {
                caption: "Docs gate".into(),
                text: "pages: 2".into(),
                url: "https://github.com/o/r/raw/ev/clm-7/abc/docs.txt".into(),
            }],
            risk_surface: "website/docs only".into(),
            risk_level: RiskLevel::Low,
            unknowns: vec![],
            out_of_scope: "The share page itself.".into(),
            release: Release::None,
            pr_number_hint: None,
        }
    }

    /// Every command that was run must be one of these (program, first words), and a push or `gh` call is never one of the
    /// forbidden shapes.
    fn assert_allowed(calls: &[Cmd]) {
        const ALLOWED: &[&str] = &[
            "git fetch",
            "git worktree add --detach",
            "git worktree remove --force",
            "git worktree prune",
            "git checkout --orphan",
            "git rm -r -q --cached",
            "git rm -r -q --",
            "git branch --show-current",
            "git remote get-url --push origin",
            "git branch -D",
            "git add --",
            "git status --porcelain",
            "git commit --no-verify",
            "git rebase",
            "git push",
            "gh pr list",
            "gh pr view",
            "gh pr create",
            "gh pr edit",
            "python3 batch.py level",
        ];
        for cmd in calls {
            let mut words: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
            if cmd.program == "git" {
                while words.first() == Some(&"-c") {
                    words.drain(..2);
                }
            }
            if cmd.program == "python3" {
                let script = Path::new(words[0]).file_name().unwrap().to_str().unwrap();
                words[0] = script;
            }
            let line = format!("{} {}", cmd.program, words.join(" "));
            assert!(
                ALLOWED
                    .iter()
                    .any(|a| line == *a || line.starts_with(&format!("{a} "))),
                "a verb outside the list was run: {line}"
            );
            if cmd.program == "git" && words[0] == "push" {
                for word in &words {
                    assert!(
                        !matches!(
                            *word,
                            "--force"
                                | "-f"
                                | "--delete"
                                | "--mirror"
                                | "--all"
                                | "--tags"
                                | "--prune"
                        ),
                        "{line}"
                    );
                    assert!(
                        !word.starts_with('+') && !word.starts_with("--force"),
                        "{line}"
                    );
                }
                let dst = words.last().unwrap().rsplit(':').next().unwrap();
                assert!(
                    dst.starts_with("refs/heads/")
                        && !matches!(dst, "refs/heads/main" | "refs/heads/master"),
                    "{line}"
                );
            }
            if cmd.program == "gh" {
                assert!(
                    !words.contains(&"--delete-branch")
                        && !words.contains(&"merge")
                        && !words.contains(&"close")
                        && !words.contains(&"api"),
                    "{line}"
                );
                if words[..2] == ["pr", "edit"] {
                    assert!(!words.contains(&"--title"), "{line}");
                }
            }
        }
    }

    fn assert_token_only_in_env(calls: &[Cmd]) {
        for cmd in calls {
            assert!(
                cmd.args.iter().all(|a| !a.contains(TOKEN)),
                "token in argv: {:?}",
                cmd.args
            );
            assert!(!format!("{cmd:?}").contains(TOKEN), "token in Debug");
            assert!(
                cmd.env.iter().all(|(_, v)| !v.contains(TOKEN)),
                "token in env: use env_only"
            );
            if cmd
                .env_only
                .as_ref()
                .is_some_and(|env| env.iter().any(|(_, v)| v.contains(TOKEN)))
            {
                assert!(
                    cmd.secret_env.contains(&"GH_TOKEN".to_string()),
                    "token not marked secret"
                );
            }
        }
    }

    fn has_token(cmd: &Cmd) -> bool {
        cmd.env_only
            .as_ref()
            .is_some_and(|env| env.contains(&("GH_TOKEN".to_string(), TOKEN.to_string())))
    }

    fn pr_list(prs: &[(u64, &str, bool)]) -> String {
        let items: Vec<String> = prs
            .iter()
            .map(|(n, head, bot)| {
                format!(
                    r#"{{"number":{n},"url":"https://github.com/o/r/pull/{n}","headRefOid":"{head}","author":{{"login":"{}","is_bot":{bot},"id":"x","name":""}},"isCrossRepository":false}}"#,
                    if *bot { "app/kiln" } else { "alex" }
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    // ---- a recorder for the commands of the PR and push tests ----

    fn publisher<'a>(shell: &'a dyn Shell, tok: &'a dyn Fn() -> Result<Secret, String>) -> Pub<'a> {
        Pub {
            git: GitHost {
                shell,
                repo: PathBuf::from("/m"),
            },
            shell,
            token: tok,
            repo: "o/r",
            base: "main",
            evidence_branch: "factory-evidence",
        }
    }

    #[test]
    fn the_token_is_only_in_env_of_push_and_gh_calls_never_argv_or_debug() {
        let body_with_owner = "Part of CLM-7: x\n\nRelease: none\n\n## Reviewers\n- a\n\n### Product owner\nAccepted.\n";
        let shell = Recorder::new(vec![
            Recorder::ok("clm-7-a-change\n"),
            Recorder::ok("https://github.com/o/r.git\n"),
            Recorder::ok(""),
            // find_pr: none; create; fix-up read and edit.
            Recorder::ok("[]"),
            Recorder::ok("https://github.com/o/r/pull/55\n"),
            Recorder::ok(&format!(
                "{{\"body\":{}}}",
                serde_json::to_string(body_with_owner).unwrap()
            )),
            Recorder::ok(""),
        ]);
        let tok = token;
        let p = publisher(&shell, &tok);
        assert_eq!(
            p.push_branch(Path::new("/w/clm-7"), BRANCH),
            PushOutcome::Pushed
        );
        p.open_or_edit_pr(BRANCH, "Documents the share links", &input())
            .unwrap();
        let calls = shell.calls.borrow();
        assert_token_only_in_env(&calls);
        assert_allowed(&calls);
        let with: Vec<&str> = calls
            .iter()
            .filter(|c| has_token(c))
            .map(|c| {
                c.args
                    .iter()
                    .find(|a| !a.starts_with('-') && !a.contains('='))
                    .unwrap()
                    .as_str()
            })
            .collect();
        assert!(
            calls[1].args.contains(&"get-url".to_string()) && !has_token(&calls[1]),
            "the push URL is read without the token"
        );
        assert_eq!(
            with,
            ["push", "pr", "pr", "pr", "pr"],
            "every push and gh call carries the token in env_only, nothing else does"
        );
        assert!(
            calls
                .iter()
                .filter(|c| c.program == "git" && c.args.iter().any(|a| a == "push"))
                .all(|c| c.shielded)
        );
        assert!(
            calls
                .iter()
                .filter(|c| c.program == "gh" && (c.args[1] == "create" || c.args[1] == "edit"))
                .all(|c| c.shielded)
        );
    }

    #[test]
    fn a_rejected_push_is_a_hand_back_with_no_second_push() {
        let rejected = failed(&format!(
            "To https://x-access-token:{TOKEN}@github.com/o/r\n ! [rejected] clm-7-a-change -> clm-7-a-change (non-fast-forward)\nerror: failed to push some refs"
        ));
        let shell = Recorder::new(vec![
            Recorder::ok("clm-7-a-change\n"),
            Recorder::ok("https://github.com/o/r.git\n"),
            rejected,
        ]);
        let tok = token;
        let outcome = publisher(&shell, &tok).push_branch(Path::new("/w/clm-7"), BRANCH);
        let PushOutcome::Rejected(why) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(why.contains("non-fast-forward"), "{why}");
        let calls = shell.calls.borrow();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.args.iter().any(|a| a == "push"))
                .count(),
            1,
            "exactly one push, no retry"
        );
        assert!(
            calls
                .iter()
                .all(|c| !c.args.iter().any(|a| a.starts_with("--force") || a == "-f"))
        );
        assert_allowed(&calls);
    }

    #[test]
    fn an_error_that_contains_the_token_or_a_url_credential_is_redacted() {
        let stderr = format!(
            "fatal: unable to access 'https://x-access-token:{TOKEN}@github.com/o/r/': The requested URL returned error: 403\nremote: password={TOKEN} Bearer {TOKEN} x-access-token\nhttps://bob:hunter2@example.com/x"
        );
        let shell = Recorder::new(vec![
            Recorder::ok("clm-7-a-change\n"),
            Recorder::ok("https://github.com/o/r.git\n"),
            failed(&stderr),
        ]);
        let tok = token;
        let PushOutcome::Rejected(why) =
            publisher(&shell, &tok).push_branch(Path::new("/w/clm-7"), BRANCH)
        else {
            panic!()
        };
        for needle in [TOKEN, "hunter2", "x-access-token", "bob:"] {
            assert!(!why.contains(needle), "{needle} survived in {why}");
        }
        assert!(why.contains("403"), "{why}");

        // A failed read of gh shows no token either.
        let shell = Recorder::new(vec![failed(&format!(
            "HTTP 401 {TOKEN} https://x-access-token:{TOKEN}@github.com"
        ))]);
        let err = publisher(&shell, &tok).find_pr(BRANCH).unwrap_err();
        let PrError::Failed(text) = err else { panic!() };
        assert!(
            !text.contains(TOKEN) && !text.contains("x-access-token") && text.contains("401"),
            "{text}"
        );

        // A failed token command is a hand-back and says why, without inventing a push.
        let failing = || -> Result<Secret, String> {
            Err("factory.py token failed (status Some(1)): boom".to_string())
        };
        let shell = Recorder::new(vec![Recorder::ok("clm-7-a-change\n")]);
        let PushOutcome::Rejected(why) =
            publisher(&shell, &failing).push_branch(Path::new("/w/clm-7"), BRANCH)
        else {
            panic!()
        };
        assert!(why.contains("boom"), "{why}");
        assert_eq!(shell.calls.borrow().len(), 1, "nothing was pushed");
    }

    #[test]
    fn a_push_of_any_branch_but_the_issues_own_is_refused_before_git_is_asked() {
        for (dir, branch) in [
            ("/w/clm-7", "main"),
            ("/w/clm-7", "master"),
            ("/w/clm-7", "HEAD"),
            ("/w/clm-7", "clm-8-a-change"),
            ("/w/clm-7", "clm-7"),
            ("/w/clm-7", "clm-7-"),
            ("/w/clm-7", "clm-7-a/b"),
            ("/w/clm-7", "clm-7-a:b"),
            ("/w/clm-7", "clm-7-A"),
            ("/w/clm-7", "clm-70-a"),
            ("/w/clm-7", "-clm-7-a"),
            ("/w/clm-7", "refs/heads/clm-7-a"),
            ("/w/clm-7", "clm-7-a..b"),
            ("/w/clm-7", ""),
            ("/w/clm-8", "clm-7-a-change"),
            ("/w/other", "clm-7-a-change"),
            ("/w/main", "clm-7-a-change"),
        ] {
            let shell = Recorder::new(vec![]);
            let tok = token;
            let outcome = publisher(&shell, &tok).push_branch(Path::new(dir), branch);
            assert!(
                matches!(outcome, PushOutcome::Rejected(_)),
                "{dir} {branch:?}: {outcome:?}"
            );
            assert!(
                shell.calls.borrow().is_empty(),
                "{dir} {branch:?} reached the shell"
            );
        }
        // A worktree that has another branch checked out is refused too, without a push.
        let shell = Recorder::new(vec![Recorder::ok("clm-7-something-else\n")]);
        let tok = token;
        let outcome = publisher(&shell, &tok).push_branch(Path::new("/w/clm-7"), BRANCH);
        assert!(
            matches!(&outcome, PushOutcome::Rejected(why) if why.contains("clm-7-something-else")),
            "{outcome:?}"
        );
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    // ---- find_pr ----

    #[test]
    fn find_pr_reads_the_open_pr_of_the_branch_strictly() {
        let shell = Recorder::new(vec![
            Recorder::ok(&pr_list(&[(12, HEAD, true)])),
            Recorder::ok("[]"),
            Recorder::ok(&pr_list(&[(13, HEAD, false)])),
        ]);
        let tok = token;
        let p = publisher(&shell, &tok);
        let found = p.find_pr(BRANCH).unwrap().pr.unwrap();
        assert_eq!(
            (
                found.number,
                found.url.as_str(),
                found.head.as_str(),
                found.author_is_bot
            ),
            (12, "https://github.com/o/r/pull/12", HEAD, true)
        );
        assert_eq!(
            p.find_pr(BRANCH).unwrap(),
            Found {
                pr: None,
                ignored_forks: vec![]
            }
        );
        assert!(!p.find_pr(BRANCH).unwrap().pr.unwrap().author_is_bot);
        let calls = shell.calls.borrow();
        assert_eq!(calls[0].program, "gh");
        assert_eq!(
            calls[0].args,
            [
                "pr",
                "list",
                "--repo",
                "o/r",
                "--head",
                BRANCH,
                "--state",
                "open",
                "--json",
                "number,url,headRefOid,author,isCrossRepository"
            ]
        );
        assert!(has_token(&calls[0]));
    }

    #[test]
    fn find_pr_is_an_error_for_anything_it_cannot_read_exactly() {
        let good = |n: u64, url: &str, head: &str, author: &str| {
            format!(
                r#"[{{"number":{n},"url":"{url}","headRefOid":"{head}","author":{author},"isCrossRepository":false}}]"#
            )
        };
        let url = "https://github.com/o/r/pull/12";
        let bot = r#"{"login":"app/kiln","is_bot":true}"#;
        let bad = [
            "not json".to_string(),
            "".to_string(),
            "{}".to_string(),
            "null".to_string(),
            "[1]".to_string(),
            r#"[{"number":12}]"#.to_string(),
            good(0, url, HEAD, bot),
            good(12, "https://github.com/o/r/pull/13", HEAD, bot),
            good(12, "https://evil.example/o/r/pull/12", HEAD, bot),
            good(12, "https://github.com/other/r/pull/12", HEAD, bot),
            good(12, url, "nothex", bot),
            good(12, url, HEAD, "null"),
            good(12, url, HEAD, r#"{"is_bot":true}"#),
            good(12, url, HEAD, r#"{"login":"x","is_bot":"yes"}"#),
            r#"[{"number":"12","url":"https://github.com/o/r/pull/12","headRefOid":"0123456789abcdef0123456789abcdef01234567","author":{"login":"x"},"isCrossRepository":false}]"#
                .to_string(),
            // isCrossRepository is required and a bool.
            format!(r#"[{{"number":12,"url":"{url}","headRefOid":"{HEAD}","author":{bot}}}]"#),
            format!(r#"[{{"number":12,"url":"{url}","headRefOid":"{HEAD}","author":{bot},"isCrossRepository":null}}]"#),
            format!(r#"[{{"number":12,"url":"{url}","headRefOid":"{HEAD}","author":{bot},"isCrossRepository":"false"}}]"#),
            format!(r#"[{{"number":12,"url":"{url}","headRefOid":"{HEAD}","author":{bot},"isCrossRepository":0}}]"#),
        ];
        for text in bad {
            let shell = Recorder::new(vec![Recorder::ok(&text)]);
            let tok = token;
            assert!(
                matches!(
                    publisher(&shell, &tok).find_pr(BRANCH),
                    Err(PrError::Failed(_))
                ),
                "{text}"
            );
        }
        for out in [
            CmdOut {
                stdout: "[]".into(),
                stderr: "boom".into(),
                status: Some(1),
            },
            CmdOut {
                stdout: "[]".into(),
                stderr: String::new(),
                status: None,
            },
        ] {
            let shell = Recorder::new(vec![out]);
            let tok = token;
            assert!(matches!(
                publisher(&shell, &tok).find_pr(BRANCH),
                Err(PrError::Failed(_))
            ));
        }
        // A branch that could pass for an option is never given to gh.
        let shell = Recorder::new(vec![]);
        let tok = token;
        assert!(publisher(&shell, &tok).find_pr("--limit").is_err());
        assert!(publisher(&shell, &tok).find_pr("main").is_err());
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn a_login_of_a_bot_or_an_app_counts_as_a_bot_author() {
        for (author, bot) in [
            (r#"{"login":"app/kiln","is_bot":true}"#, true),
            (r#"{"login":"kiln[bot]"}"#, true),
            (r#"{"login":"app/kiln"}"#, true),
            (r#"{"login":"alex","is_bot":false}"#, false),
            (r#"{"login":"alex"}"#, false),
            (r#"{"login":"alex","is_bot":false,"type":"Bot"}"#, false),
        ] {
            let text = format!(
                r#"[{{"number":3,"url":"https://github.com/o/r/pull/3","headRefOid":"{HEAD}","author":{author},"isCrossRepository":false}}]"#
            );
            let shell = Recorder::new(vec![Recorder::ok(&text)]);
            let tok = token;
            assert_eq!(
                publisher(&shell, &tok)
                    .find_pr(BRANCH)
                    .unwrap()
                    .pr
                    .unwrap()
                    .author_is_bot,
                bot,
                "{author}"
            );
        }
    }

    #[test]
    fn a_second_open_factory_pr_for_a_branch_is_a_stop() {
        let shell = Recorder::new(vec![
            Recorder::ok(&pr_list(&[(12, HEAD, true), (19, HEAD, true)])),
            Recorder::ok(&pr_list(&[(12, HEAD, true), (19, HEAD, true)])),
        ]);
        let tok = token;
        let p = publisher(&shell, &tok);
        assert_eq!(
            p.find_pr(BRANCH).unwrap_err(),
            PrError::Multiple(vec![12, 19])
        );
        // Writing stops there as well: nothing is created or edited.
        assert_eq!(
            p.open_or_edit_pr(BRANCH, "x", &input()).unwrap_err(),
            PrError::Multiple(vec![12, 19])
        );
        assert_eq!(shell.calls.borrow().len(), 2);
    }

    #[test]
    fn a_fork_pr_with_the_same_branch_name_is_not_ours() {
        let fork = |n: u64| {
            format!(
                r#"{{"number":{n},"url":"https://github.com/o/r/pull/{n}","headRefOid":"{HEAD}","author":{{"login":"mallory"}},"isCrossRepository":true}}"#
            )
        };
        let ours = |n: u64| {
            format!(
                r#"{{"number":{n},"url":"https://github.com/o/r/pull/{n}","headRefOid":"{HEAD}","author":{{"login":"app/kiln","is_bot":true}},"isCrossRepository":false}}"#
            )
        };
        let tok = token;
        // A fork alone: no PR of ours, the fork is reported.
        let shell = Recorder::new(vec![Recorder::ok(&format!("[{}]", fork(30)))]);
        assert_eq!(
            publisher(&shell, &tok).find_pr(BRANCH).unwrap(),
            Found {
                pr: None,
                ignored_forks: vec![30]
            }
        );
        // Next to the real one: the real one, the fork still listed.
        let shell = Recorder::new(vec![Recorder::ok(&format!("[{},{}]", fork(30), ours(12)))]);
        let found = publisher(&shell, &tok).find_pr(BRANCH).unwrap();
        assert_eq!(
            (found.pr.map(|p| p.number), found.ignored_forks),
            (Some(12), vec![30])
        );
        // A fork next to two of ours is still the stop.
        let shell = Recorder::new(vec![Recorder::ok(&format!(
            "[{},{},{}]",
            ours(12),
            fork(30),
            ours(19)
        ))]);
        assert_eq!(
            publisher(&shell, &tok).find_pr(BRANCH).unwrap_err(),
            PrError::Multiple(vec![12, 19])
        );
        // A fork alone means the real PR is created, not the fork edited.
        let lab = GhLab::new(vec![
            Recorder::ok(&format!("[{}]", fork(30))),
            Recorder::ok("https://github.com/o/r/pull/55\n"),
            failed("view failed"),
        ]);
        let written = publisher(&lab, &tok)
            .open_or_edit_pr(BRANCH, "Documents the share links", &input())
            .unwrap();
        assert!(
            matches!(&written, PrWrite::Opened { number: 55, ignored_forks, .. } if ignored_forks == &[30]),
            "{written:?}"
        );
        assert!(
            lab.calls
                .borrow()
                .iter()
                .all(|c| !c.args.iter().any(|a| a == "edit" || a == "30")),
            "the fork was touched"
        );
        // Next to the real one the real one is edited.
        let lab = GhLab::new(vec![
            Recorder::ok(&format!("[{},{}]", fork(30), ours(12))),
            body_json(OWNER_BODY),
            Recorder::ok(""),
        ]);
        let written = publisher(&lab, &tok)
            .open_or_edit_pr(BRANCH, "x", &input())
            .unwrap();
        assert!(
            matches!(&written, PrWrite::Edited { number: 12, ignored_forks, .. } if ignored_forks == &[30]),
            "{written:?}"
        );
    }

    // ---- open and edit ----

    /// A shell for the PR writes that reads the body file at the moment `gh` is run (it is gone afterwards).
    struct GhLab {
        script: RefCell<VecDeque<CmdOut>>,
        calls: RefCell<Vec<Cmd>>,
        bodies: RefCell<Vec<String>>,
        modes: RefCell<Vec<(u32, u32)>>,
        files: RefCell<Vec<PathBuf>>,
    }

    impl GhLab {
        fn new(script: Vec<CmdOut>) -> GhLab {
            GhLab {
                script: RefCell::new(script.into()),
                calls: Default::default(),
                bodies: Default::default(),
                modes: Default::default(),
                files: Default::default(),
            }
        }
    }

    impl Shell for GhLab {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            self.calls.borrow_mut().push(cmd.clone());
            if let Some(at) = cmd.args.iter().position(|a| a == "--body-file") {
                let file = PathBuf::from(&cmd.args[at + 1]);
                self.bodies
                    .borrow_mut()
                    .push(std::fs::read_to_string(&file).unwrap());
                let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
                let dir_mode = std::fs::metadata(file.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                self.modes.borrow_mut().push((file_mode, dir_mode));
                self.files.borrow_mut().push(file);
            }
            self.script
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| panic!("unscripted command: {cmd:?}"))
        }
    }

    fn body_json(body: &str) -> CmdOut {
        Recorder::ok(&format!(
            "{{\"body\":{}}}",
            serde_json::to_string(body).unwrap()
        ))
    }

    const OWNER_BODY: &str = "Part of CLM-7: Document the share links\n\nRelease: patch\n\n## Behavior\n- old\n\n## Proof\nold\n\n## Rollback plan\n- How to roll back: `git revert -m 1 <the PR's merge commit>`, the commit `Merge #12 (CLM-7)` of the batch that merges it.\n\n## Reviewers\n- Intent and code: x\n\n### Product owner\nAccepted at abc; the owner's own words.\n   keep   this   byte for byte\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n";

    #[test]
    fn an_open_pr_for_the_branch_is_edited_not_recreated() {
        let lab = GhLab::new(vec![
            Recorder::ok(&pr_list(&[(12, HEAD, true)])),
            body_json(OWNER_BODY),
            Recorder::ok(""),
        ]);
        let tok = token;
        let p = publisher(&lab, &tok);
        let written = p
            .open_or_edit_pr(BRANCH, "Documents the share links", &input())
            .unwrap();
        assert_eq!(
            written,
            PrWrite::Edited {
                number: 12,
                url: "https://github.com/o/r/pull/12".to_string(),
                ignored_forks: vec![]
            }
        );
        let calls = lab.calls.borrow();
        assert_allowed(&calls);
        assert_token_only_in_env(&calls);
        assert!(
            calls.iter().all(|c| !c.args.iter().any(|a| a == "create")),
            "a second PR was opened"
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[1].args,
            ["pr", "view", "12", "--repo", "o/r", "--json", "body"]
        );
        assert_eq!(calls[2].args[..5], ["pr", "edit", "12", "--repo", "o/r"]);
        assert!(
            !calls[2].args.iter().any(|a| a == "--title"),
            "an edit does not touch the title"
        );
        let body = &lab.bodies.borrow()[0];
        let owner = &OWNER_BODY
            [OWNER_BODY.find("### Product owner").unwrap()..OWNER_BODY.find("\n🤖").unwrap()];
        assert!(
            body.contains(owner),
            "the Product owner block changed:\n{body}"
        );
        assert!(
            body.contains("Release: patch")
                && body.contains("Merge #12 (CLM-7)")
                && !body.contains("- old"),
            "{body}"
        );
    }

    #[test]
    fn an_edit_that_would_touch_the_owner_block_or_cannot_read_the_old_body_is_refused() {
        // Two Release lines: edit_body refuses, nothing is edited.
        let ambiguous = "Release: patch\n\nRelease: minor\n\n### Product owner\nx\n";
        let lab = GhLab::new(vec![body_json(ambiguous)]);
        let tok = token;
        assert!(matches!(
            publisher(&lab, &tok).edit_pr(12, &input()),
            Err(PrError::Failed(_))
        ));
        assert_eq!(lab.calls.borrow().len(), 1, "only the read ran");
        for text in ["", "not json", "{}", r#"{"body":null}"#, r#"{"body":5}"#] {
            let lab = GhLab::new(vec![Recorder::ok(text)]);
            assert!(
                matches!(
                    publisher(&lab, &tok).edit_pr(12, &input()),
                    Err(PrError::Failed(_))
                ),
                "{text}"
            );
            assert_eq!(lab.calls.borrow().len(), 1);
        }
        // A body of more than GitHub takes is refused before it is sent.
        let mut huge = input();
        huge.what_it_does = "x ".repeat(40_000);
        huge.behaviours = vec![huge.what_it_does.clone()];
        let lab = GhLab::new(vec![body_json(OWNER_BODY)]);
        assert!(
            matches!(publisher(&lab, &tok).edit_pr(12, &huge), Err(PrError::Failed(why)) if why.contains("65536"))
        );
        assert_eq!(lab.calls.borrow().len(), 1);
    }

    #[test]
    fn a_new_pr_is_created_from_the_branch_with_a_private_body_file_and_no_version_in_the_title() {
        let lab = GhLab::new(vec![
            Recorder::ok("[]"),
            Recorder::ok("\nhttps://github.com/o/r/pull/55\n"),
            failed("view failed"),
        ]);
        let tok = token;
        let p = publisher(&lab, &tok);
        // The fix-up that puts the number in the body fails here: the PR still counts as opened, and the caller is told.
        let written = p
            .open_or_edit_pr(BRANCH, "Documents the share links", &input())
            .unwrap();
        let PrWrite::Opened {
            number,
            url,
            body_pending,
            ..
        } = written
        else {
            panic!("{written:?}")
        };
        assert_eq!(
            (number, url.as_str()),
            (55, "https://github.com/o/r/pull/55")
        );
        assert!(
            body_pending,
            "the fix-up of the PR number failed, which the caller is told"
        );
        let calls = lab.calls.borrow();
        assert_allowed(&calls);
        assert_token_only_in_env(&calls);
        let create = &calls[1];
        assert_eq!(
            create.args[..9],
            [
                "pr", "create", "--repo", "o/r", "--base", "main", "--head", BRANCH, "--title"
            ]
        );
        assert_eq!(create.args[9], "Documents the share links (CLM-7)");
        assert_eq!(create.args[10], "--body-file");
        let body = &lab.bodies.borrow()[0];
        assert!(
            body.starts_with("Part of CLM-7: Document the share links\n\nRelease: none\n"),
            "{body}"
        );
        assert!(body.contains("Merge #<PR number> (CLM-7)"));
        // 0600 file in a 0700 directory, both gone afterwards.
        assert_eq!(lab.modes.borrow()[0], (0o600, 0o700));
        for file in lab.files.borrow().iter() {
            assert!(
                !file.exists() && !file.parent().unwrap().exists(),
                "{file:?} was left behind"
            );
        }
    }

    #[test]
    fn a_created_pr_gets_its_number_into_the_body_at_once() {
        // The fix-up reads back what was created: here the body of the create call, as GitHub would hand it back.
        struct Echo {
            inner: GhLab,
            created: RefCell<Option<String>>,
        }
        impl Shell for Echo {
            fn run(&self, cmd: &Cmd) -> CmdOut {
                if cmd.args.get(1).map(String::as_str) == Some("view") {
                    let body = self.created.borrow().clone().unwrap();
                    self.inner.calls.borrow_mut().push(cmd.clone());
                    return body_json(&body);
                }
                let out = self.inner.run(cmd);
                if cmd.args.get(1).map(String::as_str) == Some("create") {
                    *self.created.borrow_mut() = self.inner.bodies.borrow().last().cloned();
                }
                out
            }
        }
        let echo = Echo {
            inner: GhLab::new(vec![
                Recorder::ok("[]"),
                Recorder::ok("https://github.com/o/r/pull/55\n"),
                Recorder::ok(""),
            ]),
            created: RefCell::new(None),
        };
        let tok = token;
        let written = publisher(&echo, &tok)
            .open_or_edit_pr(BRANCH, "Documents the share links", &input())
            .unwrap();
        assert_eq!(
            written,
            PrWrite::Opened {
                number: 55,
                url: "https://github.com/o/r/pull/55".to_string(),
                body_pending: false,
                ignored_forks: vec![]
            }
        );
        let bodies = echo.inner.bodies.borrow();
        assert_eq!(bodies.len(), 2);
        assert!(
            bodies[1].contains("Merge #55 (CLM-7)") && !bodies[1].contains("<PR number>"),
            "{}",
            bodies[1]
        );
        assert_allowed(&echo.inner.calls.borrow());
    }

    #[test]
    fn what_gh_pr_create_prints_must_be_exactly_one_pr_url_of_the_repo() {
        for (out, status) in [
            ("https://evil.example/o/r/pull/5\n", Some(0)),
            ("https://github.com/other/r/pull/5\n", Some(0)),
            ("https://github.com/o/r/pull/\n", Some(0)),
            ("https://github.com/o/r/pull/x\n", Some(0)),
            ("https://github.com/o/r/pull/5/files\n", Some(0)),
            (
                "https://github.com/o/r/pull/5\nhttps://github.com/o/r/pull/6\n",
                Some(0),
            ),
            ("created https://github.com/o/r/pull/5\n", Some(0)),
            ("", Some(0)),
            ("https://github.com/o/r/pull/5\n", Some(1)),
            ("https://github.com/o/r/pull/5\n", None),
            ("https://github.com/o/r/pull/0\n", Some(0)),
        ] {
            let lab = GhLab::new(vec![
                Recorder::ok("[]"),
                CmdOut {
                    stdout: out.to_string(),
                    stderr: format!("oops {TOKEN}"),
                    status,
                },
            ]);
            let tok = token;
            let err = publisher(&lab, &tok)
                .open_or_edit_pr(BRANCH, "Documents the share links", &input())
                .unwrap_err();
            let PrError::Failed(why) = err else { panic!() };
            assert!(
                why.contains("may have been opened") && !why.contains(TOKEN),
                "{out:?} {status:?}: {why}"
            );
            assert_eq!(lab.calls.borrow().len(), 2, "no fix-up after a bad answer");
        }
    }

    #[test]
    fn a_title_never_holds_a_version_or_a_line_break() {
        let tok = token;
        for what in [
            "Release 1.2.3: docs",
            "Raise the version to 0.38.0",
            "v1.2.3 docs",
            "a\nb 1.2.3",
        ] {
            let lab = GhLab::new(vec![Recorder::ok("[]")]);
            assert!(
                matches!(
                    publisher(&lab, &tok).open_or_edit_pr(BRANCH, what, &input()),
                    Err(PrError::Failed(_))
                ),
                "{what}"
            );
            assert!(
                lab.calls
                    .borrow()
                    .iter()
                    .all(|c| !c.args.iter().any(|a| a == "create"))
            );
        }
        let lab = GhLab::new(vec![
            Recorder::ok("[]"),
            Recorder::ok("https://github.com/o/r/pull/9\n"),
            Recorder::ok(""),
        ]);
        let mut with_key_twice = input();
        with_key_twice.what_it_does = "Documents the share links (CLM-7)".into();
        let _ = publisher(&lab, &tok).open_or_edit_pr(
            BRANCH,
            "Documents the\nshare links (CLM-7)",
            &with_key_twice,
        );
        assert_eq!(
            lab.calls.borrow()[1].args[9],
            "Documents the share links (CLM-7)"
        );
    }

    #[test]
    fn a_key_or_branch_that_could_pass_for_an_option_never_reaches_gh() {
        let tok = token;
        let mut bad_key = input();
        bad_key.key = "--web".into();
        let lab = GhLab::new(vec![]);
        assert!(
            publisher(&lab, &tok)
                .open_or_edit_pr(BRANCH, "x", &bad_key)
                .is_err()
        );
        assert!(
            publisher(&lab, &tok)
                .open_or_edit_pr("-x", "x", &input())
                .is_err()
        );
        assert!(
            publisher(&lab, &tok)
                .open_or_edit_pr("clm-8-other", "x", &input())
                .is_err(),
            "the branch must be the key's own"
        );
        assert!(lab.calls.borrow().is_empty());
    }

    // ---- release_level ----

    #[test]
    fn the_release_level_of_a_pr_without_a_release_line_is_asked_of_batch_py() {
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("minor\n")]);
        let batch = BatchPy {
            shell: &shell,
            factory_dir: PathBuf::from("/m/.claude/factory"),
        };
        let tok = token;
        let p = publisher(&shell, &tok);
        let level = p.release_level(
            &batch,
            Path::new("/w/clm-7"),
            HEAD,
            "Part of CLM-7\n\n## Behavior\n- x\n",
        );
        assert_eq!(level, LevelOutcome::Level(Level::Minor));
        let calls = shell.calls.borrow();
        assert_eq!(calls[0].args, ["fetch", "origin"]);
        assert_eq!(calls[0].cwd.as_deref(), Some(Path::new("/w/clm-7")));
        assert_eq!(calls[1].program, "python3");
        assert_eq!(
            calls[1].args[1..8],
            [
                "level",
                "--repo",
                "/w/clm-7",
                "--base",
                "origin/main",
                "--head",
                HEAD
            ]
        );
        assert_eq!(calls[1].args[8], "--body-file");
        assert!(
            !Path::new(&calls[1].args[9]).exists(),
            "the body file is gone"
        );
        assert_allowed(&calls);
    }

    // ---- the evidence branch, on real git with a bare remote ----

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The real shell with every `git` call recorded, the `gh` calls answered from a script, and a hook that runs
    /// once just before the first push (another publisher getting there first).
    struct Lab {
        real: RealShell,
        calls: RefCell<Vec<Cmd>>,
        gh: RefCell<VecDeque<CmdOut>>,
        before_first_push: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    impl Lab {
        fn new() -> Lab {
            Lab {
                real: RealShell {
                    interrupted: || false,
                },
                calls: Default::default(),
                gh: Default::default(),
                before_first_push: RefCell::new(None),
            }
        }

        /// The recorded git words after any `-c` pair, one string per command.
        fn lines(&self) -> Vec<String> {
            self.calls
                .borrow()
                .iter()
                .filter(|c| c.program == "git")
                .map(|c| {
                    let mut words: Vec<&str> = c.args.iter().map(String::as_str).collect();
                    while words.first() == Some(&"-c") {
                        words.drain(..2);
                    }
                    words.join(" ")
                })
                .collect()
        }

        fn pushes(&self) -> usize {
            self.lines()
                .iter()
                .filter(|l| l.starts_with("push "))
                .count()
        }
    }

    impl Shell for Lab {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            self.calls.borrow_mut().push(cmd.clone());
            if cmd.program == "git" {
                if cmd.args.iter().any(|a| a == "push")
                    && let Some(hook) = self.before_first_push.borrow_mut().take()
                {
                    hook();
                }
                return self.real.run(cmd);
            }
            self.gh
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| panic!("unscripted command: {cmd:?}"))
        }
    }

    struct World {
        _tmp: tempfile::TempDir,
        main: PathBuf,
        remote: PathBuf,
        evidence: PathBuf,
    }

    /// A bare remote with `main`, a clone of it as the main checkout, and a folder of evidence files.
    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let remote = root.join("remote.git");
        let main = root.join("main");
        std::fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["config", "user.name", "T"]);
        git(&main, &["config", "user.email", "t@example.com"]);
        git(&main, &["config", "commit.gpgsign", "false"]);
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        git(&main, &["add", "a.txt"]);
        git(&main, &["commit", "-q", "-m", "base"]);
        git(
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&main, &["push", "-q", "origin", "main"]);
        let evidence = root.join("evidence");
        std::fs::create_dir(&evidence).unwrap();
        std::fs::write(evidence.join("01-gate-report.txt"), "pages: 2\n").unwrap();
        std::fs::write(evidence.join("02-intro-en.png"), [0x89, b'P', b'N', b'G']).unwrap();
        World {
            _tmp: tmp,
            main,
            remote,
            evidence,
        }
    }

    fn evidence_publisher<'a>(
        lab: &'a Lab,
        w: &World,
        tok: &'a dyn Fn() -> Result<Secret, String>,
    ) -> Pub<'a> {
        Pub {
            git: GitHost {
                shell: lab,
                repo: w.main.clone(),
            },
            shell: lab,
            token: tok,
            repo: "o/r",
            base: "main",
            evidence_branch: "factory-evidence",
        }
    }

    fn names() -> Vec<String> {
        vec![
            "01-gate-report.txt".to_string(),
            "02-intro-en.png".to_string(),
        ]
    }

    fn remote_files(w: &World) -> Vec<String> {
        git(
            &w.remote,
            &["ls-tree", "-r", "--name-only", "factory-evidence"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn assert_scratch_gone(w: &World) {
        let listed = git(&w.main, &["worktree", "list", "--porcelain"]);
        assert_eq!(
            listed
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1,
            "a scratch worktree is still registered:\n{listed}"
        );
        assert!(!listed.contains("kiln-evidence-"), "{listed}");
        assert!(
            !git(&w.main, &["branch", "--list", "kiln-evidence-*"]).contains("kiln-evidence-"),
            "a scratch branch is left"
        );
        assert_eq!(
            git(&w.main, &["status", "--porcelain"]),
            "",
            "the main checkout was touched"
        );
        assert_eq!(git(&w.main, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    }

    fn no_scratch_dirs_left(lab: &Lab) {
        for cmd in lab.calls.borrow().iter().filter(|c| {
            c.args.first().map(String::as_str) == Some("worktree")
                && c.args.get(1).map(String::as_str) == Some("add")
        }) {
            let dir = cmd
                .args
                .iter()
                .find(|a| a.contains("kiln-evidence-"))
                .unwrap();
            let top = Path::new(dir).parent().unwrap();
            assert!(!top.exists(), "{top:?} was left behind");
        }
    }

    #[test]
    fn the_first_evidence_is_an_orphan_branch_with_the_files_under_the_issue_and_head() {
        let w = world();
        let lab = Lab::new();
        let tok = token;
        let urls = evidence_publisher(&lab, &w, &tok)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        assert_eq!(
            urls,
            [
                format!(
                    "https://github.com/o/r/raw/factory-evidence/clm-7/{HEAD}/01-gate-report.txt"
                ),
                format!("https://github.com/o/r/raw/factory-evidence/clm-7/{HEAD}/02-intro-en.png")
            ]
        );
        assert_eq!(
            remote_files(&w),
            [
                format!("clm-7/{HEAD}/01-gate-report.txt"),
                format!("clm-7/{HEAD}/02-intro-en.png")
            ]
        );
        assert_eq!(
            git(
                &w.remote,
                &["log", "--format=%s|%an|%ae|%P", "factory-evidence"]
            ),
            format!("Evidence for CLM-7 at {HEAD}|Kiln|kiln@users.noreply.github.com|")
        );
        assert_eq!(
            git(
                &w.remote,
                &[
                    "show",
                    &format!("factory-evidence:clm-7/{HEAD}/01-gate-report.txt")
                ]
            ),
            "pages: 2"
        );
        // Nothing else of the remote moved: only main and the evidence branch.
        assert_eq!(
            git(&w.remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/factory-evidence\nrefs/heads/main"
        );
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
        assert_allowed(&lab.calls.borrow());
        assert_token_only_in_env(&lab.calls.borrow());
        // Only the push carried the token, and it went to the evidence branch as HEAD.
        let with_token: Vec<_> = lab
            .calls
            .borrow()
            .iter()
            .filter(|c| has_token(c))
            .map(|c| c.args.last().unwrap().clone())
            .collect();
        assert_eq!(with_token, ["HEAD:refs/heads/factory-evidence"]);
    }

    #[test]
    fn later_evidence_builds_on_the_branch_and_the_same_evidence_again_pushes_nothing() {
        let w = world();
        let lab = Lab::new();
        let tok = token;
        let p = evidence_publisher(&lab, &w, &tok);
        p.publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        let other = "fedcba9876543210fedcba9876543210fedcba98";
        p.publish_evidence("CLM-9", other, &w.evidence, &names()[..1])
            .unwrap();
        assert_eq!(remote_files(&w).len(), 3);
        assert_eq!(
            git(&w.remote, &["rev-list", "--count", "factory-evidence"]),
            "2",
            "the second publish is a child of the first"
        );
        let pushes = lab.pushes();
        // A pass killed after the push and before its record repeats the publish: nothing new, no push, same links.
        let again = p
            .publish_evidence("CLM-9", other, &w.evidence, &names()[..1])
            .unwrap();
        assert_eq!(
            again,
            [format!(
                "https://github.com/o/r/raw/factory-evidence/clm-9/{other}/01-gate-report.txt"
            )]
        );
        assert_eq!(lab.pushes(), pushes);
        assert_eq!(
            git(&w.remote, &["rev-list", "--count", "factory-evidence"]),
            "2"
        );
        assert_scratch_gone(&w);
        assert_allowed(&lab.calls.borrow());
    }

    /// A pre-receive hook on the bare remote that rejects the first `reject` pushes of the evidence branch.
    fn reject_pushes(w: &World, reject: usize) {
        let counter = w.remote.join("rejected-so-far");
        std::fs::write(&counter, "0").unwrap();
        let hook = w.remote.join("hooks/pre-receive");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nwhile read old new ref; do :; done\nn=$(cat '{c}')\nif [ \"$n\" -lt {reject} ]; then echo $((n+1)) > '{c}'; echo 'rejected on purpose' >&2; exit 1; fi\nexit 0\n",
                c = counter.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn the_evidence_push_retries_five_times_then_fails() {
        let w = world();
        reject_pushes(&w, 100);
        let lab = Lab::new();
        let tok = token;
        let err = evidence_publisher(&lab, &w, &tok)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap_err();
        assert!(
            err.contains("five") && err.contains("rejected on purpose") && !err.contains(TOKEN),
            "{err}"
        );
        assert_eq!(lab.pushes(), 5);
        assert!(
            git(&w.remote, &["for-each-ref", "--format=%(refname)"]) == "refs/heads/main",
            "nothing reached the remote"
        );
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
        assert_allowed(&lab.calls.borrow());
    }

    #[test]
    fn the_scratch_worktree_is_removed_after_a_failed_publish() {
        let w = world();
        reject_pushes(&w, 100);
        let lab = Lab::new();
        let tok = token;
        assert!(
            evidence_publisher(&lab, &w, &tok)
                .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
                .is_err()
        );
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
        let lines = lab.lines();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("worktree remove --force "))
                && lines.iter().any(|l| l == "worktree prune"),
            "{lines:?}"
        );

        // Also when the token cannot be had (the early return, after the worktree was made and the commit done).
        let lab = Lab::new();
        let failing = || -> Result<Secret, String> { Err("no token".to_string()) };
        let err = evidence_publisher(&lab, &w, &failing)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap_err();
        assert!(err.contains("no token"), "{err}");
        assert_eq!(lab.pushes(), 0);
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
    }

    #[test]
    fn the_evidence_push_succeeds_on_the_third_attempt_after_two_rejections_with_a_fetch_and_rebase_between()
     {
        let w = world();
        // The branch exists already, so the rebase has something to rebase onto.
        let setup = Lab::new();
        let tok = token;
        evidence_publisher(&setup, &w, &tok)
            .publish_evidence(
                "CLM-1",
                "1111111111111111111111111111111111111111",
                &w.evidence,
                &names()[..1],
            )
            .unwrap();
        reject_pushes(&w, 2);
        let lab = Lab::new();
        let urls = evidence_publisher(&lab, &w, &tok)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        assert_eq!(urls.len(), 2);
        assert_eq!(lab.pushes(), 3);
        let verbs: Vec<String> = lab
            .lines()
            .iter()
            .filter(|l| {
                l.starts_with("push ")
                    || l.starts_with("fetch -q origin refs/heads/factory-evidence")
                    || l.starts_with("rebase ")
            })
            .map(|l| l.split(' ').next().unwrap().to_string())
            .collect();
        // One fetch at the start, then push, fetch, rebase, push, fetch, rebase, push.
        assert_eq!(
            verbs,
            [
                "fetch", "push", "fetch", "rebase", "push", "fetch", "rebase", "push"
            ]
        );
        assert_eq!(remote_files(&w).len(), 3);
        assert_scratch_gone(&w);
        assert_allowed(&lab.calls.borrow());
    }

    #[test]
    fn a_publisher_that_lost_the_race_is_rebased_over_the_winner_and_pushes_again() {
        let w = world();
        let setup = Lab::new();
        let tok = token;
        evidence_publisher(&setup, &w, &tok)
            .publish_evidence(
                "CLM-1",
                "1111111111111111111111111111111111111111",
                &w.evidence,
                &names()[..1],
            )
            .unwrap();
        let lab = Lab::new();
        // Another publisher pushes to the evidence branch from its own clone just before our first push.
        let (remote, root) = (w.remote.clone(), w.main.parent().unwrap().to_path_buf());
        *lab.before_first_push.borrow_mut() = Some(Box::new(move || {
            let other = root.join("other");
            git(
                &root,
                &[
                    "clone",
                    "-q",
                    "-b",
                    "factory-evidence",
                    remote.to_str().unwrap(),
                    other.to_str().unwrap(),
                ],
            );
            git(&other, &["config", "user.name", "O"]);
            git(&other, &["config", "user.email", "o@example.com"]);
            std::fs::create_dir_all(other.join("clm-2/abc")).unwrap();
            std::fs::write(other.join("clm-2/abc/x.txt"), "x").unwrap();
            git(&other, &["add", "clm-2"]);
            git(&other, &["commit", "-q", "-m", "theirs"]);
            git(&other, &["push", "-q", "origin", "factory-evidence"]);
        }));
        evidence_publisher(&lab, &w, &tok)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        assert_eq!(
            lab.pushes(),
            2,
            "the first was rejected as a non-fast-forward, the second went through after the rebase"
        );
        let files = remote_files(&w);
        assert!(
            files.iter().any(|f| f.starts_with("clm-2/"))
                && files.iter().any(|f| f.starts_with("clm-7/"))
                && files.iter().any(|f| f.starts_with("clm-1/")),
            "{files:?}"
        );
        assert_eq!(
            git(&w.remote, &["log", "--format=%s", "factory-evidence"])
                .lines()
                .count(),
            3,
            "a straight line, nothing lost"
        );
        assert_scratch_gone(&w);
    }

    #[test]
    fn evidence_file_names_that_could_escape_the_folder_or_pass_for_options_are_refused_before_git_runs()
     {
        let w = world();
        std::fs::write(w.evidence.join("-rf"), "x").unwrap();
        std::fs::write(w.evidence.join(".hidden"), "x").unwrap();
        std::fs::write(w.evidence.join("a b.txt"), "x").unwrap();
        std::fs::create_dir(w.evidence.join("sub")).unwrap();
        std::fs::write(w.evidence.join("sub/in.txt"), "x").unwrap();
        std::fs::create_dir(w.evidence.join("adir")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", w.evidence.join("link.txt")).unwrap();
        std::fs::write(w.main.join("outside.txt"), "x").unwrap();
        let big = std::fs::File::create(w.evidence.join("big.bin")).unwrap();
        big.set_len(MAX_EVIDENCE_FILE_BYTES + 1).unwrap();
        let long = "a".repeat(101) + ".txt";
        std::fs::write(w.evidence.join(&long), "x").unwrap();
        let hostile: Vec<String> = vec![
            "".into(),
            ".".into(),
            "..".into(),
            "../outside.txt".into(),
            "../main/outside.txt".into(),
            "sub/in.txt".into(),
            "/etc/hosts".into(),
            w.evidence
                .join("01-gate-report.txt")
                .to_string_lossy()
                .into_owned(),
            "-rf".into(),
            "--force".into(),
            ".hidden".into(),
            "a b.txt".into(),
            "a\nb.txt".into(),
            "a\0b.txt".into(),
            "a;b.txt".into(),
            "é.png".into(),
            "adir".into(),
            "link.txt".into(),
            "missing.txt".into(),
            "big.bin".into(),
            long,
            "01-gate-report.txt/".into(),
            "01-gate-report.txt\\..".into(),
        ];
        for name in hostile {
            let lab = Lab::new();
            let tok = token;
            let err = evidence_publisher(&lab, &w, &tok)
                .publish_evidence("CLM-7", HEAD, &w.evidence, std::slice::from_ref(&name))
                .unwrap_err();
            assert!(!err.is_empty(), "{name:?}");
            assert!(lab.calls.borrow().is_empty(), "{name:?} reached git");
        }
        // A duplicate, an empty list, a key or head that is not one, and an evidence branch that is not safe.
        let lab = Lab::new();
        let tok = token;
        let p = evidence_publisher(&lab, &w, &tok);
        let twice = vec![
            "01-gate-report.txt".to_string(),
            "01-gate-report.txt".to_string(),
        ];
        assert!(
            p.publish_evidence("CLM-7", HEAD, &w.evidence, &twice)
                .is_err()
        );
        assert!(p.publish_evidence("CLM-7", HEAD, &w.evidence, &[]).is_err());
        for key in ["clm-7", "CLM-", "CLM-7/../x", "CLM-7 x", "-CLM-7", "CLM-7;"] {
            assert!(
                p.publish_evidence(key, HEAD, &w.evidence, &names())
                    .is_err(),
                "{key}"
            );
        }
        for head in [
            "",
            "abc",
            "HEAD",
            "../x",
            "-x",
            "0123456789abcdef0123456789abcdef0123456g",
        ] {
            assert!(
                p.publish_evidence("CLM-7", head, &w.evidence, &names())
                    .is_err(),
                "{head}"
            );
        }
        for branch in [
            "main",
            "",
            "-x",
            "a:b",
            "refs/heads/x",
            "x..y",
            "feature ",
            "clm-7-a-change",
            "clm-evidence",
            "kiln-evidence-x",
        ] {
            let bad = Pub {
                evidence_branch: branch,
                ..evidence_publisher(&lab, &w, &tok)
            };
            assert!(
                bad.publish_evidence("CLM-7", HEAD, &w.evidence, &names())
                    .is_err(),
                "{branch:?}"
            );
        }
        assert!(lab.calls.borrow().is_empty());
    }

    #[test]
    fn a_folder_that_is_not_a_directory_or_holds_a_symlinked_name_is_refused() {
        let w = world();
        let lab = Lab::new();
        let tok = token;
        let p = evidence_publisher(&lab, &w, &tok);
        assert!(
            p.publish_evidence(
                "CLM-7",
                HEAD,
                &w.evidence.join("01-gate-report.txt"),
                &names()[..1]
            )
            .is_err()
        );
        assert!(
            p.publish_evidence("CLM-7", HEAD, Path::new("relative"), &names()[..1])
                .is_err()
        );
        assert!(lab.calls.borrow().is_empty());
    }

    // ---- acceptance screenshots: `accept-<k>/` next to the evidence ----

    const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    fn png_names() -> Vec<String> {
        vec!["01-intro.png".to_string(), "02-map.v2.png".to_string()]
    }

    /// A folder of the given files, each with the PNG signature and `tag`.
    fn accept_dir(w: &World, dir: &str, files: &[&str], tag: &str) -> PathBuf {
        let path = w.main.parent().unwrap().join(dir);
        std::fs::create_dir_all(&path).unwrap();
        for f in files {
            let mut bytes = PNG.to_vec();
            bytes.extend_from_slice(tag.as_bytes());
            std::fs::write(path.join(f), bytes).unwrap();
        }
        path
    }

    #[test]
    fn an_accept_folder_is_published_under_the_head() {
        let w = world();
        let lab = Lab::new();
        let tok = token;
        let dir = accept_dir(&w, "acc", &["01-intro.png", "02-map.v2.png"], "a");
        let urls = evidence_publisher(&lab, &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &dir, &png_names())
            .unwrap();
        assert_eq!(
            urls,
            [
                format!(
                    "https://github.com/o/r/raw/factory-evidence/clm-7/{HEAD}/accept-1/01-intro.png"
                ),
                format!(
                    "https://github.com/o/r/raw/factory-evidence/clm-7/{HEAD}/accept-1/02-map.v2.png"
                ),
            ]
        );
        assert_eq!(
            remote_files(&w),
            [
                format!("clm-7/{HEAD}/accept-1/01-intro.png"),
                format!("clm-7/{HEAD}/accept-1/02-map.v2.png")
            ]
        );
        assert_eq!(
            git(&w.remote, &["log", "--format=%s", "factory-evidence"]),
            format!("Acceptance 1 for CLM-7 at {HEAD}")
        );
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
        assert_allowed(&lab.calls.borrow());
        assert_token_only_in_env(&lab.calls.borrow());
    }

    #[test]
    fn an_existing_accept_folder_is_replaced() {
        let w = world();
        let tok = token;
        let first = accept_dir(&w, "acc1", &["01-intro.png", "02-map.v2.png"], "old");
        evidence_publisher(&Lab::new(), &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &first, &png_names())
            .unwrap();
        let second = accept_dir(&w, "acc2", &["03-new.png"], "new");
        let lab = Lab::new();
        evidence_publisher(&lab, &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &second, &["03-new.png".to_string()])
            .unwrap();
        assert_eq!(
            remote_files(&w),
            [format!("clm-7/{HEAD}/accept-1/03-new.png")],
            "the old files are gone"
        );
        let log = git(&w.remote, &["log", "--format=%s", "factory-evidence"]);
        assert_eq!(
            log.lines().count(),
            2,
            "one commit for the replacement: {log}"
        );
        let changed = git(
            &w.remote,
            &[
                "show",
                "--no-renames",
                "--name-status",
                "--format=",
                "factory-evidence",
            ],
        );
        assert!(
            changed.contains("D\t") && changed.contains("A\t"),
            "{changed}"
        );
        assert!(
            lab.lines()
                .iter()
                .any(|l| l.starts_with("rm -r -q -- clm-7/")),
            "{:?}",
            lab.lines()
        );
        assert_scratch_gone(&w);
        assert_allowed(&lab.calls.borrow());
    }

    #[test]
    fn two_accept_rounds_keep_separate_folders() {
        let w = world();
        let tok = token;
        let one = accept_dir(&w, "acc1", &["01-intro.png"], "r1");
        let two = accept_dir(&w, "acc2", &["01-intro.png"], "r2");
        let n = ["01-intro.png".to_string()];
        evidence_publisher(&Lab::new(), &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &one, &n)
            .unwrap();
        evidence_publisher(&Lab::new(), &w, &tok)
            .publish_accept("CLM-7", HEAD, 2, &two, &n)
            .unwrap();
        assert_eq!(
            remote_files(&w),
            [
                format!("clm-7/{HEAD}/accept-1/01-intro.png"),
                format!("clm-7/{HEAD}/accept-2/01-intro.png")
            ]
        );
        // The same round again changes nothing: no commit, no push.
        let lab = Lab::new();
        evidence_publisher(&lab, &w, &tok)
            .publish_accept("CLM-7", HEAD, 2, &two, &n)
            .unwrap();
        assert_eq!(lab.pushes(), 0);
        assert_eq!(
            git(&w.remote, &["log", "--format=%s", "factory-evidence"])
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn flat_evidence_is_published_beside_accept_folders_unchanged() {
        let w = world();
        let tok = token;
        let dir = accept_dir(&w, "acc", &["01-intro.png"], "a");
        evidence_publisher(&Lab::new(), &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &dir, &["01-intro.png".to_string()])
            .unwrap();
        let urls = evidence_publisher(&Lab::new(), &w, &tok)
            .publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        assert_eq!(
            urls[0],
            format!("https://github.com/o/r/raw/factory-evidence/clm-7/{HEAD}/01-gate-report.txt")
        );
        let files = remote_files(&w);
        assert!(
            files.contains(&format!("clm-7/{HEAD}/accept-1/01-intro.png"))
                && files.contains(&format!("clm-7/{HEAD}/01-gate-report.txt")),
            "{files:?}"
        );
    }

    #[test]
    fn a_name_with_a_slash_or_dotdot_is_refused() {
        let w = world();
        let dir = accept_dir(&w, "acc", &["ok.png"], "a");
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/in.png"), PNG).unwrap();
        std::fs::write(dir.join(".hidden.png"), PNG).unwrap();
        std::fs::write(dir.join("a..b.png"), PNG).unwrap();
        std::fs::write(dir.join("a_b.png"), PNG).unwrap();
        std::fs::write(dir.join("-rf.png"), PNG).unwrap();
        std::fs::write(w.main.parent().unwrap().join("outside.png"), PNG).unwrap();
        for name in [
            "sub/in.png",
            "../outside.png",
            "..",
            ".",
            "/etc/hosts",
            ".hidden.png",
            "a..b.png",
            "a_b.png",
            "-rf.png",
            "a b.png",
            "ok.PNG",
            "ok.png/",
            "",
            "sub\\in.png",
            "ok.png\n",
        ] {
            let lab = Lab::new();
            let tok = token;
            let err = evidence_publisher(&lab, &w, &tok)
                .publish_accept("CLM-7", HEAD, 1, &dir, &[name.to_string()])
                .unwrap_err();
            assert!(!err.is_empty(), "{name:?}");
            assert!(lab.calls.borrow().is_empty(), "{name:?} reached git");
        }
        // Not listed twice, not empty, not an odd round, key or head, not a relative or missing folder.
        let lab = Lab::new();
        let tok = token;
        let p = evidence_publisher(&lab, &w, &tok);
        let n = ["ok.png".to_string()];
        assert!(
            p.publish_accept(
                "CLM-7",
                HEAD,
                1,
                &dir,
                &["ok.png".to_string(), "ok.png".to_string()]
            )
            .is_err()
        );
        assert!(p.publish_accept("CLM-7", HEAD, 1, &dir, &[]).is_err());
        assert!(p.publish_accept("CLM-7", HEAD, 0, &dir, &n).is_err());
        for key in ["clm-7", "CLM-", "CLM-7/../x", "CLM-7 x"] {
            assert!(p.publish_accept(key, HEAD, 1, &dir, &n).is_err(), "{key}");
        }
        for head in [
            "",
            "abc",
            "../x",
            "0123456789abcdef0123456789abcdef0123456g",
        ] {
            assert!(
                p.publish_accept("CLM-7", head, 1, &dir, &n).is_err(),
                "{head}"
            );
        }
        assert!(
            p.publish_accept("CLM-7", HEAD, 1, Path::new("relative"), &n)
                .is_err()
        );
        assert!(
            p.publish_accept("CLM-7", HEAD, 1, &dir.join("ok.png"), &n)
                .is_err()
        );
        assert!(lab.calls.borrow().is_empty());
    }

    #[test]
    fn a_non_png_is_refused() {
        let w = world();
        let dir = accept_dir(&w, "acc", &[], "");
        std::fs::write(dir.join("page.html"), PNG).unwrap();
        std::fs::write(dir.join("fake.png"), "<html>not a png</html>").unwrap();
        std::fs::write(dir.join("short.png"), &PNG[..4]).unwrap();
        std::fs::write(dir.join("empty.png"), "").unwrap();
        for name in ["page.html", "fake.png", "short.png", "empty.png"] {
            let lab = Lab::new();
            let tok = token;
            let err = evidence_publisher(&lab, &w, &tok)
                .publish_accept("CLM-7", HEAD, 1, &dir, &[name.to_string()])
                .unwrap_err();
            assert!(!err.is_empty(), "{name}");
            assert!(lab.calls.borrow().is_empty(), "{name} reached git");
        }
    }

    #[test]
    fn a_symlink_is_refused() {
        let w = world();
        let dir = accept_dir(&w, "acc", &[], "");
        let real = w.main.parent().unwrap().join("real.png");
        std::fs::write(&real, PNG).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link.png")).unwrap();
        let lab = Lab::new();
        let tok = token;
        assert!(
            evidence_publisher(&lab, &w, &tok)
                .publish_accept("CLM-7", HEAD, 1, &dir, &["link.png".to_string()])
                .is_err()
        );
        assert!(lab.calls.borrow().is_empty());
    }

    #[test]
    fn over_the_cap_is_refused() {
        let w = world();
        let dir = accept_dir(&w, "acc", &[], "");
        let mut names = Vec::new();
        // Three files of 10 MiB each: each is under the cap, the total is not.
        for i in 0..3 {
            let name = format!("big-{i}.png");
            let mut f = std::fs::File::create(dir.join(&name)).unwrap();
            f.write_all(&PNG).unwrap();
            f.set_len(10 * 1024 * 1024).unwrap();
            names.push(name);
        }
        let lab = Lab::new();
        let tok = token;
        let err = evidence_publisher(&lab, &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &dir, &names)
            .unwrap_err();
        assert!(err.contains("larger"), "{err}");
        assert!(lab.calls.borrow().is_empty());
        let one = dir.join("one.png");
        let mut f = std::fs::File::create(&one).unwrap();
        f.write_all(&PNG).unwrap();
        f.set_len(MAX_EVIDENCE_FILE_BYTES + 1).unwrap();
        assert!(
            evidence_publisher(&lab, &w, &tok)
                .publish_accept("CLM-7", HEAD, 1, &dir, &["one.png".to_string()])
                .is_err()
        );
        assert!(lab.calls.borrow().is_empty());
    }

    #[test]
    fn a_failed_push_removes_the_scratch_worktree() {
        let w = world();
        reject_pushes(&w, 100);
        let lab = Lab::new();
        let tok = token;
        let dir = accept_dir(&w, "acc", &["01-intro.png"], "a");
        let err = evidence_publisher(&lab, &w, &tok)
            .publish_accept("CLM-7", HEAD, 1, &dir, &["01-intro.png".to_string()])
            .unwrap_err();
        assert!(
            err.contains("rejected on purpose") && !err.contains(TOKEN),
            "{err}"
        );
        assert_eq!(lab.pushes(), 5);
        assert_scratch_gone(&w);
        no_scratch_dirs_left(&lab);
        assert_allowed(&lab.calls.borrow());
    }

    // ---- the whole list of verbs ----

    #[test]
    fn no_verb_outside_the_list_is_run() {
        // Every kind of command the module can run, in one run on real git and scripted gh, then checked against the list.
        let w = world();
        let lab = Lab::new();
        let tok = token;
        {
            let mut gh = lab.gh.borrow_mut();
            gh.push_back(Recorder::ok("[]"));
            gh.push_back(Recorder::ok("https://github.com/o/r/pull/55\n"));
            gh.push_back(failed("view failed"));
            gh.push_back(Recorder::ok(&pr_list(&[(55, HEAD, true)])));
            gh.push_back(body_json(OWNER_BODY));
            gh.push_back(Recorder::ok(""));
        }
        let p = evidence_publisher(&lab, &w, &tok);
        p.publish_evidence("CLM-7", HEAD, &w.evidence, &names())
            .unwrap();
        p.publish_evidence("CLM-8", HEAD, &w.evidence, &names()[..1])
            .unwrap();
        git(&w.main, &["checkout", "-q", "-b", BRANCH]);
        let issue = w.main.parent().unwrap().join("clm-7");
        git(&w.main, &["checkout", "-q", "main"]);
        git(
            &w.main,
            &["worktree", "add", "-q", issue.to_str().unwrap(), BRANCH],
        );
        assert_eq!(p.push_branch(&issue, BRANCH), PushOutcome::Pushed);
        assert!(matches!(
            p.open_or_edit_pr(BRANCH, "Documents the share links", &input()),
            Ok(PrWrite::Opened { .. })
        ));
        assert!(matches!(
            p.open_or_edit_pr(BRANCH, "Documents the share links", &input()),
            Ok(PrWrite::Edited { .. })
        ));
        let calls = lab.calls.borrow();
        assert!(calls.len() > 20, "{} commands", calls.len());
        assert_allowed(&calls);
        assert_token_only_in_env(&calls);
        let programs: std::collections::BTreeSet<&str> =
            calls.iter().map(|c| c.program.as_str()).collect();
        assert_eq!(programs.into_iter().collect::<Vec<_>>(), ["gh", "git"]);
    }

    #[test]
    fn the_verb_check_itself_refuses_what_is_not_listed() {
        for args in [
            vec!["reset", "--hard"],
            vec!["push", "--force", "origin", "HEAD:refs/heads/x"],
            vec!["push", "origin", "HEAD:refs/heads/main"],
            vec!["clean", "-fd"],
        ] {
            let result = std::panic::catch_unwind(|| {
                assert_allowed(&[Cmd::new("git", &args, std::time::Duration::from_secs(1))])
            });
            assert!(result.is_err(), "{args:?} passed the check");
        }
        let result = std::panic::catch_unwind(|| {
            assert_allowed(&[Cmd::new(
                "gh",
                &["pr", "merge", "5"],
                std::time::Duration::from_secs(1),
            )])
        });
        assert!(result.is_err());
    }
}
