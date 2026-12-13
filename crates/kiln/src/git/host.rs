//! The only way Kiln's own host-side code touches git. Every command goes through [`check`], an
//! allow-list of exact argument shapes that fails closed: anything not listed is refused before the
//! shell runs. There is no method that takes arbitrary arguments, so a verb nobody listed (`reset`,
//! `clean`, `checkout`, `commit`, `branch -D`, `config`) cannot be reached, and a push can only go to
//! `refs/heads/<branch>` of the issue, never forced except by a lease that names that branch and the
//! sha it expects.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::import_rules::CommitInfo;

use crate::shared::shell::{Cmd, Shell};
use crate::shared::source::SecretString;

const GIT_TIMEOUT: Duration = Duration::from_secs(300);
const PUSH_TIMEOUT: Duration = Duration::from_secs(600);

/// The identity of the evidence commits, fixed and exact: an unattended pass has no person's `user.name`, and a
/// commit must not depend on whatever the host's git configuration says.
const EVIDENCE_NAME: &str = "user.name=Kiln";
const EVIDENCE_EMAIL: &str = "user.email=kiln@users.noreply.github.com";
/// The name every scratch worktree directory and scratch branch of the evidence publisher starts with; the
/// allow-list removes or deletes nothing else.
pub const SCRATCH_PREFIX: &str = "kiln-evidence-";

/// Pushes go over https with the App's token whatever form `origin` has: the scp form (`git@github.com:o/r.git`) and the
/// `ssh://git@github.com/` form are both rewritten for pushes (README, **Acting on GitHub as the App**). Exact values only.
const PUSH_INSTEAD_SCP: &str = "url.https://github.com/.pushInsteadOf=git@github.com:";
const PUSH_INSTEAD_SSH: &str = "url.https://github.com/.pushInsteadOf=ssh://git@github.com/";
/// No repository hook runs where the token is in the environment, or in the scratch worktree.
const NO_HOOKS: &str = "core.hooksPath=/dev/null";

/// The inline credential helper: it reads the token from the command's environment, so the token is
/// never in argv. `$GH_TOKEN` here is the literal text, expanded by the helper's shell.
const CREDENTIAL_HELPER: &str =
    "credential.helper=!f() { echo username=x-access-token; echo \"password=$GH_TOKEN\"; }; f";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitError(String);

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GitError {}

type Result<T> = std::result::Result<T, GitError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseOutcome {
    Done,
    Conflict,
}

pub struct GitHost<'a> {
    pub shell: &'a dyn Shell,
    pub repo: PathBuf,
}

fn refuse<T>(why: impl Into<String>) -> Result<T> {
    Err(GitError(format!("git refused: {}", why.into())))
}

/// A value that is data, not an option or a force marker.
fn plain(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('+')
        && !arg.contains('\0')
        && !arg.contains('\n')
}

fn is_sha(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A branch name safe to put in a refspec: no option, force, refspec or path tricks.
fn branch_ok(branch: &str) -> bool {
    plain(branch)
        && !matches!(branch, "main" | "master" | "HEAD")
        && !branch.starts_with("refs/")
        && !branch.contains([':', ' ', '\t', '*', '?', '[', '\\', '^', '~'])
        && !branch.contains("..")
        && !branch.ends_with(['/', '.'])
}

/// The scratch worktree of the evidence publisher: `<temp dir>/kiln-evidence-<x>/wt`, an absolute path with no `.` or
/// `..`, whose folder is a real directory (not a link) directly in the temporary directory.
fn scratch_dir(dir: &str) -> bool {
    use std::path::Component;
    let path = Path::new(dir);
    // `Path` drops a `.` in the middle of a path, so the text is read as it is.
    if !plain(dir)
        || dir.contains("//")
        || dir
            .trim_end_matches('/')
            .split('/')
            .any(|part| part == "." || part == "..")
        || !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return false;
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("wt") {
        return false;
    }
    let (Some(folder), Some(temp)) = (path.parent(), path.parent().and_then(Path::parent)) else {
        return false;
    };
    if !folder
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(SCRATCH_PREFIX) && n.len() > SCRATCH_PREFIX.len())
    {
        return false;
    }
    if std::fs::symlink_metadata(folder).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    match (
        std::fs::canonicalize(temp),
        std::fs::canonicalize(std::env::temp_dir()),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Where a push may go: https (the App's token is no use anywhere else). Tests also push to a local path.
fn push_url_ok(url: &str) -> bool {
    https_url(url) || (cfg!(test) && Path::new(url).is_absolute())
}

/// `https://github.com/<owner>/<repo>[.git]` exactly: the one host the App's token is sent to. The prefix is compared byte
/// for byte, so no userinfo (`https://github.com@evil.example/`), port, trailing dot, other case (git leaves a host's case as
/// written, so `GITHUB.com` is refused rather than guessed) or longer host (`github.com.evil.example`) passes; the path is two
/// plain names, so no query, fragment, `..`, `//`, whitespace or backslash.
fn https_url(url: &str) -> bool {
    let Some(path) = url.strip_prefix("https://github.com/") else {
        return false;
    };
    let path = path.strip_suffix(".git").unwrap_or(path);
    let name_ok = |name: &str| {
        !name.is_empty()
            && !name.starts_with('.')
            && !name.contains("..")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    path.split_once('/')
        .is_some_and(|(owner, repo)| name_ok(owner) && name_ok(repo))
}

/// A scratch branch of the evidence publisher.
fn scratch_branch(name: &str) -> bool {
    name.starts_with(SCRATCH_PREFIX)
        && branch_ok(name)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `clm-<digits>`: the one folder the evidence publisher stages.
fn evidence_folder(name: &str) -> bool {
    let issue = |n: &str| {
        n.strip_prefix("clm-")
            .is_some_and(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
    };
    match name.split('/').collect::<Vec<_>>().as_slice() {
        [n] => issue(n),
        // An acceptance folder: `clm-<n>/<head>/accept-<k>`.
        [n, head, round] => {
            issue(n)
                && matches!(head.len(), 40 | 64)
                && head.bytes().all(|b| b.is_ascii_hexdigit())
                && round.strip_prefix("accept-").is_some_and(|k| {
                    !k.is_empty()
                        && k.len() <= 9
                        && !k.starts_with('0')
                        && k.bytes().all(|b| b.is_ascii_digit())
                })
        }
        _ => false,
    }
}

/// `refs/heads/<b>:refs/remotes/origin/<b>`: a fetch of one branch into its remote-tracking ref, never forced.
fn tracking_refspec(refspec: &str) -> bool {
    refspec.split_once(':').is_some_and(|(src, dst)| {
        src.strip_prefix("refs/heads/")
            .is_some_and(|b| branch_ok(b) && dst.strip_prefix("refs/remotes/origin/") == Some(b))
    })
}

/// `git log --format` for `commit_messages`: sha, NUL, the raw message, NUL.
const COMMIT_MESSAGE_FORMAT: &str = "--format=%H%x00%B%x00";

/// `^Factory-Red: CLM-<digits>$`, the one `--grep` pattern the host runs.
fn red_pattern(pattern: &str) -> bool {
    pattern
        .strip_prefix("^Factory-Red: CLM-")
        .and_then(|rest| rest.strip_suffix('$'))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// `<rev>:<path>`: a revision that is data (not an option), a path that is not empty.
fn blob_object(object: &str) -> bool {
    plain(object)
        && object
            .split_once(':')
            .is_some_and(|(rev, path)| !rev.is_empty() && !path.is_empty())
}

/// The one allow-list. `args` is the full argument list after `git`.
fn check(args: &[String]) -> Result<()> {
    let mut rest = args;
    let mut settings: Vec<&str> = Vec::new();
    // Leading `-c key=value` pairs: only these exact settings.
    while rest.first().map(String::as_str) == Some("-c") {
        if let Some(setting) = rest.get(1) {
            settings.push(setting);
        }
        match rest.get(1).map(String::as_str) {
            Some("rerere.enabled=false")
            | Some("credential.helper=")
            | Some(CREDENTIAL_HELPER)
            | Some(PUSH_INSTEAD_SCP)
            | Some(PUSH_INSTEAD_SSH)
            | Some(NO_HOOKS)
            | Some(EVIDENCE_NAME)
            | Some(EVIDENCE_EMAIL)
            | Some("commit.gpgsign=false") => rest = &rest[2..],
            other => return refuse(format!("-c {}", other.unwrap_or(""))),
        }
    }
    let Some(verb) = rest.first() else {
        return refuse("no verb");
    };
    let a: Vec<&str> = rest.iter().map(String::as_str).collect();
    // The settings a shape cannot go without: no hooks where the scratch worktree is touched, and for a push the whole of
    // the App's setting (helper, https rewrite of both ssh forms, no hooks).
    let hooks_off = settings.contains(&NO_HOOKS);
    let app = hooks_off
        && [
            CREDENTIAL_HELPER,
            "credential.helper=",
            PUSH_INSTEAD_SCP,
            PUSH_INSTEAD_SSH,
        ]
        .iter()
        .all(|s| settings.contains(s));
    let ok = match a.as_slice() {
        ["fetch", "origin"] => true,
        ["fetch", file, refspec] => {
            plain(file)
                && refspec.split_once(':').is_some_and(|(src, dst)| {
                    plain(src) && dst.starts_with("refs/kiln/import/") && plain(dst)
                })
        }
        ["status", "--porcelain"] => true,
        ["rev-parse", "--verify", rev] => plain(rev),
        ["merge-base", x, y] => plain(x) && plain(y),
        // `is_ancestor` only: the exit status is the answer (1 is "no"), so a failure of any kind reads as "no".
        ["merge-base", "--is-ancestor", x, y] => plain(x) && plain(y),
        ["worktree", "add", "-b", branch, dir, start] => {
            branch_ok(branch) && plain(dir) && plain(start)
        }
        // The evidence publisher's scratch worktree: detached, in a directory named for it, removed again.
        ["worktree", "add", "--detach", dir, start] => {
            hooks_off && scratch_dir(dir) && plain(start)
        }
        ["worktree", "add", "--detach", "--no-checkout", dir, start] => {
            hooks_off && scratch_dir(dir) && plain(start)
        }
        ["worktree", "remove", "--force", dir] => scratch_dir(dir),
        ["worktree", "prune"] => true,
        ["checkout", "--orphan", name] => hooks_off && scratch_branch(name),
        ["branch", "-D", name] => scratch_branch(name),
        // Empties the index only (the working tree is never touched): an orphan branch starts with no files.
        ["rm", "-r", "-q", "--cached", "--", "."] => hooks_off,
        ["add", "--", folder] => hooks_off && evidence_folder(folder),
        // An acceptance folder already on the branch goes first, from the index and the disk of the scratch worktree.
        ["rm", "-r", "-q", "--", folder] => {
            hooks_off && folder.contains("/accept-") && evidence_folder(folder)
        }
        ["commit", "--no-verify", "-q", "-m", message] => {
            hooks_off
                && (message.starts_with("Evidence for CLM-") || message.starts_with("Acceptance "))
                && !message.contains(['\n', '\0'])
                && message.len() <= 200
        }
        ["fetch", "-q", "origin", refspec] => tracking_refspec(refspec),
        ["worktree", "list", "--porcelain"] => true,
        ["branch", "--show-current"] => true,
        ["rev-parse", "--absolute-git-dir"] => true,
        ["remote", "get-url", "--push", "origin"] => true,
        ["bundle", "verify", file] => plain(file),
        [
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            x,
            y,
        ] => plain(x) && plain(y),
        ["diff", "--binary", x, y] => plain(x) && plain(y),
        ["merge", "--ff-only", to] => plain(to),
        ["ls-tree", "-r", "--name-only", "-z", rev] => plain(rev),
        ["rev-list", "--reverse", range] => plain(range),
        // The messages of a range, oldest first (`commit_messages` only): NUL-separated, signatures never shown.
        [
            "log",
            "--reverse",
            "--no-show-signature",
            COMMIT_MESSAGE_FORMAT,
            range,
        ] => plain(range) && range.contains(".."),
        // The red commit by its trailer (`last_red_commit` only): the pattern is exactly `^Factory-Red: CLM-<digits>$`.
        ["log", "-1", "--format=%H", "--grep", pattern, range] => {
            red_pattern(pattern) && plain(range) && range.contains("..")
        }
        // One blob by `<rev>:<path>` (`blob_size`, `blob_text`): never `git show`, whose textconv could run a driver.
        ["cat-file", "-s" | "blob", object] => blob_object(object),
        ["update-ref", "-d", name] => plain(name) && name.starts_with("refs/kiln/"),
        // Only `rebase_onto`'s own conflict path builds this; no public method takes arguments.
        ["rebase", "--abort"] => true,
        ["rebase", base] => plain(base),
        ["push", ..] if !app => {
            return refuse(
                "a push goes out with the App's settings (credential helper, https rewrite, no hooks)",
            );
        }
        ["push", ..] => return check_push(&a[1..]),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        refuse(format!("`git {verb}` with these arguments is not allowed"))
    }
}

fn check_push(args: &[&str]) -> Result<()> {
    let mut lease: Option<(&str, &str)> = None;
    let mut if_includes = false;
    let mut positional: Vec<&str> = Vec::new();
    for arg in args {
        if let Some(value) = arg.strip_prefix("--force-with-lease=") {
            match value.split_once(':') {
                Some((branch, sha)) if branch_ok(branch) && is_sha(sha) && lease.is_none() => {
                    lease = Some((branch, sha))
                }
                _ => return refuse("--force-with-lease needs an explicit <branch>:<sha>"),
            }
        } else if *arg == "--force-if-includes" {
            if_includes = true;
        } else if arg.starts_with('-') || arg.starts_with('+') {
            return refuse(format!("push option {arg}"));
        } else {
            positional.push(arg);
        }
    }
    if if_includes && lease.is_none() {
        return refuse("--force-if-includes without a lease");
    }
    let [remote, refspec] = positional.as_slice() else {
        return refuse("a push names one remote and one refspec");
    };
    if *remote != "origin" {
        return refuse("a push goes to origin");
    }
    let Some((src, dst)) = refspec.split_once(':') else {
        return refuse("push refspec must be refs/heads/<branch>:refs/heads/<branch>");
    };
    let Some(dst) = dst.strip_prefix("refs/heads/") else {
        return refuse("a push goes to refs/heads/<branch> of the issue");
    };
    // `HEAD:refs/heads/<branch>` is the evidence publisher's push from its scratch worktree; never with a lease.
    let src_ok = if src == "HEAD" {
        lease.is_none()
    } else {
        src.strip_prefix("refs/heads/") == Some(dst)
    };
    if !src_ok || !branch_ok(dst) {
        return refuse("a push goes to refs/heads/<branch> of the issue");
    }
    if let Some((lease_branch, _)) = lease
        && lease_branch != dst
    {
        return refuse("the lease names another branch than the push");
    }
    Ok(())
}

impl GitHost<'_> {
    /// The environment of every host git command: nothing of Kiln's own beyond what git needs.
    fn clean_env() -> Vec<(String, String)> {
        let mut env = vec![("LC_ALL".to_string(), "C".to_string())];
        for name in ["PATH", "HOME"] {
            if let Ok(value) = std::env::var(name) {
                env.push((name.to_string(), value));
            }
        }
        env
    }

    /// Runs `git <args>` after the allow-list says yes; the shell is never reached otherwise.
    fn run_args(&self, args: &[String], token: Option<&SecretString>) -> Result<String> {
        check(args)?;
        let mut cmd = Cmd::new("git", &[], GIT_TIMEOUT);
        cmd.args = args.to_vec();
        cmd.cwd = Some(self.repo.clone());
        let mut env = Self::clean_env();
        if let Some(token) = token {
            env.push(("GH_TOKEN".to_string(), token.expose().to_string()));
            cmd.secret_env = vec!["GH_TOKEN".to_string()];
            cmd.timeout = PUSH_TIMEOUT;
            // Past its point of no return: an interrupt does not stop it half-way.
            cmd.shielded = true;
        }
        cmd.env_only = Some(env);
        let out = self.shell.run(&cmd);
        match out.status {
            Some(0) => Ok(out.stdout),
            _ => Err(GitError(format!(
                "git {} failed: {}",
                args.iter()
                    .find(|a| !a.starts_with('-') && !a.contains('='))
                    .map_or("", String::as_str),
                out.stderr.trim()
            ))),
        }
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        self.run_args(
            &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            None,
        )
    }

    pub fn fetch(&self) -> Result<()> {
        self.git(&["fetch", "origin"]).map(drop)
    }

    pub fn status_clean(&self) -> Result<bool> {
        Ok(self.git(&["status", "--porcelain"])?.trim().is_empty())
    }

    pub fn rev_parse(&self, rev: &str) -> Result<String> {
        Ok(self
            .git(&["rev-parse", "--verify", rev])?
            .trim()
            .to_string())
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Result<String> {
        Ok(self.git(&["merge-base", a, b])?.trim().to_string())
    }

    /// Whether `ancestor` is `descendant` or in its history. Anything git cannot answer (a missing commit, a failure) is `false`:
    /// "cannot tell" is never "kept".
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        self.git(&["merge-base", "--is-ancestor", ancestor, descendant])
            .is_ok()
    }

    pub fn worktree_add(&self, dir: &Path, branch: &str, start: &str) -> Result<()> {
        self.git(&[
            "worktree",
            "add",
            "-b",
            branch,
            &dir.to_string_lossy(),
            start,
        ])
        .map(drop)
    }

    /// The paths of the repository's worktrees.
    #[allow(dead_code)] // `worktrees` (with each branch) is what the loops list; this plain list has no caller
    pub fn worktree_list(&self) -> Result<Vec<String>> {
        Ok(self
            .git(&["worktree", "list", "--porcelain"])?
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(str::to_string)
            .collect())
    }

    /// Every worktree of the repository with the branch it has checked out (`None` when detached or bare).
    pub fn worktrees(&self) -> Result<Vec<(String, Option<String>)>> {
        let mut found: Vec<(String, Option<String>)> = Vec::new();
        for line in self.git(&["worktree", "list", "--porcelain"])?.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                found.push((path.to_string(), None));
            } else if let (Some(branch), Some(last)) =
                (line.strip_prefix("branch "), found.last_mut())
            {
                last.1 = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_string(),
                );
            }
        }
        Ok(found)
    }

    /// The branch checked out here; empty when HEAD is detached.
    pub fn current_branch(&self) -> Result<String> {
        Ok(self.git(&["branch", "--show-current"])?.trim().to_string())
    }

    /// The repository's own directory for this checkout (for a linked worktree, its private one under the main
    /// `.git/worktrees/`), where files can live that git never reports as changes.
    #[allow(dead_code)] // the workspace's marker lives outside the git directory (workspace.rs), so nothing reads it
    pub fn git_dir(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(
            self.git(&["rev-parse", "--absolute-git-dir"])?.trim(),
        ))
    }

    pub fn bundle_verify(&self, file: &Path) -> Result<()> {
        self.git(&["bundle", "verify", &file.to_string_lossy()])
            .map(drop)
    }

    /// Fetches from a bundle file into a ref under `refs/kiln/import/` (the destination of `refspec`
    /// must be there; a `+` force prefix is refused).
    pub fn fetch_bundle(&self, file: &Path, refspec: &str) -> Result<()> {
        self.git(&["fetch", &file.to_string_lossy(), refspec])
            .map(drop)
    }

    /// `git diff --raw -z --no-renames --ignore-submodules=none <from> <to>`. The last flag is pinned: without it git
    /// honours `submodule.<name>.ignore = all` from a `.gitmodules` in the compared tree, which a bundle controls, and
    /// the gitlink it adds would not be listed. The bytes as git prints them (the shell decodes
    /// output lossily, so a path that is not UTF-8 shows as U+FFFD, which no import rule accepts).
    pub fn diff_raw(&self, from: &str, to: &str) -> Result<Vec<u8>> {
        Ok(self
            .git(&[
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--ignore-submodules=none",
                from,
                to,
            ])?
            .into_bytes())
    }

    /// The size in bytes of the change as a binary patch (`git diff --binary`; `--numstat` counts lines,
    /// not bytes). Lossy decoding can only make it larger, which errs toward refusing an oversize import.
    #[allow(dead_code)] // the import counts the bundle's own bytes (import_check); this over-counts, so no rule uses it
    pub fn diff_bytes(&self, from: &str, to: &str) -> Result<u64> {
        Ok(self.git(&["diff", "--binary", from, to])?.len() as u64)
    }

    /// Every path tracked at `rev`, recursively (`git ls-tree -r --name-only -z`; lossy like every output here).
    pub fn ls_tree(&self, rev: &str) -> Result<Vec<String>> {
        Ok(self
            .git(&["ls-tree", "-r", "--name-only", "-z", rev])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The commits of `range` (`<from>..<to>`), oldest first.
    pub fn rev_list(&self, range: &str) -> Result<Vec<String>> {
        Ok(self
            .git(&["rev-list", "--reverse", range])?
            .lines()
            .map(str::to_string)
            .collect())
    }

    /// The commits of `range` (`<from>..<to>`) with their messages, oldest first. The commits are read twice, as shas
    /// (`rev_list`) and with their messages, and the two must agree: a message that holds a NUL (git accepts one in a
    /// commit made by plumbing) would shift the fields of the single listing, so the answer is an error then.
    pub fn commit_messages(&self, range: &str) -> Result<Vec<CommitInfo>> {
        let shas = self.rev_list(range)?;
        let out = self.git(&[
            "log",
            "--reverse",
            "--no-show-signature",
            COMMIT_MESSAGE_FORMAT,
            range,
        ])?;
        let mut parts: Vec<&str> = out.split('\0').collect();
        // Each commit ends in NUL and then git's newline: the text after the last NUL is that newline only.
        if parts.pop().is_none_or(|rest| !rest.trim().is_empty()) || parts.len() != shas.len() * 2 {
            return Err(GitError(
                "git log: the messages of the commits cannot be told apart".to_string(),
            ));
        }
        let commits: Vec<CommitInfo> = parts
            .chunks(2)
            .map(|pair| CommitInfo {
                sha: pair[0].trim_start_matches('\n').to_string(),
                message: pair[1].to_string(),
            })
            .collect();
        if commits
            .iter()
            .map(|c| c.sha.as_str())
            .ne(shas.iter().map(String::as_str))
        {
            return Err(GitError(
                "git log: the commits listed are not the commits of the range".to_string(),
            ));
        }
        Ok(commits)
    }

    /// The last commit of `<base>..HEAD` whose message has the line `Factory-Red: <key>` (`None` when there is none). An
    /// error when `key` is not `CLM-<digits>`: the key goes into a pattern, which the allow-list pins.
    pub fn last_red_commit(&self, key: &str, base: &str) -> Result<Option<String>> {
        let pattern = format!("^Factory-Red: {key}$");
        let sha = self.git(&[
            "log",
            "-1",
            "--format=%H",
            "--grep",
            &pattern,
            &format!("{base}..HEAD"),
        ])?;
        Ok(Some(sha.trim().to_string()).filter(|s| !s.is_empty()))
    }

    /// The size in bytes of the file `path` at `rev`.
    pub fn blob_size(&self, rev: &str, path: &str) -> Result<u64> {
        let object = format!("{rev}:{path}");
        self.git(&["cat-file", "-s", &object])?
            .trim()
            .parse()
            .map_err(|_| GitError("git cat-file: the size is not a number".to_string()))
    }

    /// The file `path` at `rev` as text, exactly (no filter runs). A file that is not UTF-8 (or holds a NUL) is an error: the shell
    /// decodes output lossily, so the bytes git printed cannot be told from the replacement character.
    pub fn blob_text(&self, rev: &str, path: &str) -> Result<String> {
        let object = format!("{rev}:{path}");
        let text = self.git(&["cat-file", "blob", &object])?;
        if text.contains(['\0', '\u{FFFD}']) {
            return Err(GitError(format!("{path} is binary or not UTF-8")));
        }
        Ok(text)
    }

    pub fn ff_only(&self, to: &str) -> Result<()> {
        self.git(&["merge", "--ff-only", to]).map(drop)
    }

    /// Deletes a ref under `refs/kiln/` (the private import refs); no other ref can be deleted.
    pub fn delete_ref(&self, name: &str) -> Result<()> {
        self.git(&["update-ref", "-d", name]).map(drop)
    }

    /// Rebases the checked-out branch onto `base`. On a conflict the rebase is aborted here and
    /// `Conflict` returned, so the worktree is as it was. A failure that is no conflict is an error.
    pub fn rebase_onto(&self, base: &str) -> Result<RebaseOutcome> {
        match self.git(&["-c", "rerere.enabled=false", "rebase", base]) {
            Ok(_) => Ok(RebaseOutcome::Done),
            Err(failure) => match self.git(&["rebase", "--abort"]) {
                Ok(_) => Ok(RebaseOutcome::Conflict),
                // Nothing was in progress: the rebase never started (a bad ref, a dirty tree).
                Err(_) => Err(failure),
            },
        }
    }

    /// Adds the evidence publisher's scratch worktree at `start`, detached; `checkout` false leaves it empty (no index,
    /// no files), the start of an orphan branch.
    pub fn scratch_worktree_add(&self, dir: &Path, start: &str, checkout: bool) -> Result<()> {
        let dir = dir.to_string_lossy();
        if checkout {
            self.git_no_hooks(&["worktree", "add", "--detach", &dir, start])
        } else {
            self.git_no_hooks(&["worktree", "add", "--detach", "--no-checkout", &dir, start])
        }
        .map(drop)
    }

    /// `git -c core.hooksPath=/dev/null <args>`.
    fn git_no_hooks(&self, args: &[&str]) -> Result<String> {
        let mut all = vec!["-c", NO_HOOKS];
        all.extend_from_slice(args);
        self.git(&all)
    }

    /// The scratch worktree's commands are refused anywhere else (the main checkout, an issue's worktree).
    fn scratch_only(&self) -> Result<()> {
        if scratch_dir(&self.repo.to_string_lossy()) {
            Ok(())
        } else {
            refuse("this command is for the evidence scratch worktree only")
        }
    }

    /// Removes a scratch worktree (forced: it holds the files being published) from this repository.
    pub fn scratch_worktree_remove(&self, dir: &Path) -> Result<()> {
        self.git(&["worktree", "remove", "--force", &dir.to_string_lossy()])
            .map(drop)
    }

    /// Forgets the registration of worktrees whose directory is gone.
    pub fn worktree_prune(&self) -> Result<()> {
        self.git(&["worktree", "prune"]).map(drop)
    }

    /// Starts an unborn branch with no history on the scratch worktree's HEAD (`name` starts with [`SCRATCH_PREFIX`]).
    pub fn checkout_orphan(&self, name: &str) -> Result<()> {
        self.scratch_only()?;
        self.git_no_hooks(&["checkout", "--orphan", name]).map(drop)
    }

    /// Empties the index of the scratch worktree, leaving its files alone (`git rm -r --cached`): `checkout --orphan` keeps
    /// the tree of the commit it started from staged.
    pub fn unstage_all(&self) -> Result<()> {
        self.scratch_only()?;
        self.git_no_hooks(&["rm", "-r", "-q", "--cached", "--", "."])
            .map(drop)
    }

    /// Deletes a scratch branch (`name` starts with [`SCRATCH_PREFIX`]; no other branch can be deleted).
    pub fn delete_scratch_branch(&self, name: &str) -> Result<()> {
        self.git(&["branch", "-D", name]).map(drop)
    }

    /// Stages the one folder `clm-<n>`.
    pub fn add_evidence_folder(&self, folder: &str) -> Result<()> {
        self.scratch_only()?;
        self.git_no_hooks(&["add", "--", folder]).map(drop)
    }

    /// Removes one folder of the scratch worktree, from the index and the disk (`git rm -r`).
    pub fn remove_folder(&self, folder: &str) -> Result<()> {
        self.scratch_only()?;
        self.git_no_hooks(&["rm", "-r", "-q", "--", folder])
            .map(drop)
    }

    /// Commits what is staged, with the fixed identity and no hooks (the scratch worktree shares the main checkout's).
    pub fn commit_evidence(&self, message: &str) -> Result<()> {
        self.scratch_only()?;
        let args: Vec<String> = [
            "-c",
            NO_HOOKS,
            "-c",
            EVIDENCE_NAME,
            "-c",
            EVIDENCE_EMAIL,
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-q",
            "-m",
            message,
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        self.run_args(&args, None).map(drop)
    }

    /// Fetches `branch` of `origin` into `refs/remotes/origin/<branch>` (not forced).
    pub fn fetch_branch(&self, branch: &str) -> Result<()> {
        self.git(&[
            "fetch",
            "-q",
            "origin",
            &format!("refs/heads/{branch}:refs/remotes/origin/{branch}"),
        ])
        .map(drop)
    }

    /// Pushes the checked-out commit of a scratch worktree to `refs/heads/<branch>` of `origin`, never forced; the
    /// caller names the evidence branch and nothing else.
    pub fn push_head(&self, branch: &str, token: &SecretString) -> Result<()> {
        self.scratch_only()?;
        let mut args = Self::app_prefix();
        args.push("push".to_string());
        args.push("origin".to_string());
        args.push(format!("HEAD:refs/heads/{branch}"));
        self.push_args(args, token)
    }

    /// `rebase_onto` for the evidence publisher's scratch worktree: the same rebase and abort, with the fixed identity
    /// of its commits (a rebase writes commits, and an unattended pass has no `user.name`).
    pub fn rebase_evidence_onto(&self, base: &str) -> Result<RebaseOutcome> {
        self.scratch_only()?;
        let identity = [
            "-c",
            NO_HOOKS,
            "-c",
            EVIDENCE_NAME,
            "-c",
            EVIDENCE_EMAIL,
            "-c",
            "commit.gpgsign=false",
            "-c",
            "rerere.enabled=false",
        ];
        let mut args: Vec<String> = identity.iter().map(|a| a.to_string()).collect();
        args.extend(["rebase".to_string(), base.to_string()]);
        match self.run_args(&args, None) {
            Ok(_) => Ok(RebaseOutcome::Done),
            Err(failure) => match self.git(&["rebase", "--abort"]) {
                Ok(_) => Ok(RebaseOutcome::Conflict),
                Err(_) => Err(failure),
            },
        }
    }

    /// Pushes `branch` to `origin` as `refs/heads/<branch>`. `lease` is `Some((branch, old sha))` only
    /// right after Kiln's own rebase of the issue's branch: `--force-with-lease=<branch>:<sha>`.
    /// The token reaches git through `GH_TOKEN` in a clean environment and an inline credential helper.
    pub fn push(
        &self,
        branch: &str,
        lease: Option<(&str, &str)>,
        token: &SecretString,
    ) -> Result<()> {
        let mut args = Self::app_prefix();
        args.push("push".to_string());
        if let Some((lease_branch, sha)) = lease {
            args.push(format!("--force-with-lease={lease_branch}:{sha}"));
        }
        args.push("origin".to_string());
        args.push(format!("refs/heads/{branch}:refs/heads/{branch}"));
        self.push_args(args, token)
    }

    /// The `-c` settings of a push as the App: the credential helper that reads the token from the environment, the https
    /// rewrite of an ssh origin, and no hooks.
    fn app_prefix() -> Vec<String> {
        [
            "-c",
            "credential.helper=",
            "-c",
            CREDENTIAL_HELPER,
            "-c",
            PUSH_INSTEAD_SCP,
            "-c",
            PUSH_INSTEAD_SSH,
            "-c",
            NO_HOOKS,
        ]
        .iter()
        .map(|a| a.to_string())
        .collect()
    }

    /// The push URL of `origin` once the rewrite is applied: anything but https fails closed before a push is made.
    fn push_url(&self) -> Result<String> {
        let args: Vec<String> = [
            "-c",
            PUSH_INSTEAD_SCP,
            "-c",
            PUSH_INSTEAD_SSH,
            "remote",
            "get-url",
            "--push",
            "origin",
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        Ok(self.run_args(&args, None)?.trim().to_string())
    }

    fn push_args(&self, args: Vec<String>, token: &SecretString) -> Result<()> {
        // A push the allow-list refuses is refused before anything is asked of git.
        check(&args)?;
        if !push_url_ok(&self.push_url()?) {
            return refuse(
                "the push URL of origin is not https even after the rewrite, so the App's token would not be used",
            );
        }
        self.run_args(&args, Some(token)).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::{Cmd, RealShell, Recorder, Shell};
    use crate::shared::source::SecretString;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    fn failed(stderr: &str) -> crate::shared::shell::CmdOut {
        crate::shared::shell::CmdOut {
            stdout: String::new(),
            stderr: stderr.to_string(),
            status: Some(1),
        }
    }

    fn host<'a>(shell: &'a dyn Shell) -> GitHost<'a> {
        GitHost {
            shell,
            repo: "/repo".into(),
        }
    }

    /// What `git remote get-url --push origin` answers once the rewrite is applied.
    const HTTPS: &str = "https://github.com/o/r.git\n";

    fn scratch_path() -> std::path::PathBuf {
        std::env::temp_dir().join("kiln-evidence-Ab12").join("wt")
    }

    fn scratch_host<'a>(shell: &'a dyn Shell) -> GitHost<'a> {
        GitHost {
            shell,
            repo: scratch_path(),
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn env_only_gives_the_child_nothing_else() {
        let mut cmd = Cmd::new("/usr/bin/printenv", &[], Duration::from_secs(10));
        cmd.env_only = Some(vec![("ONE".to_string(), "1".to_string())]);
        cmd.env = vec![("IGNORED".to_string(), "x".to_string())];
        let out = RealShell {
            interrupted: || false,
        }
        .run(&cmd);
        let mut lines: Vec<&str> = out.stdout.lines().collect();
        lines.sort();
        assert_eq!(lines, vec!["GIT_TERMINAL_PROMPT=0", "ONE=1"], "{out:?}");
    }

    #[test]
    fn debug_of_env_only_prints_names_not_values() {
        let mut cmd = Cmd::new("git", &["push"], Duration::from_secs(1));
        cmd.env_only = Some(vec![("GH_TOKEN".to_string(), "ghs_SECRET".to_string())]);
        let shown = format!("{cmd:?}");
        assert!(
            shown.contains("GH_TOKEN") && !shown.contains("ghs_SECRET"),
            "{shown}"
        );
    }

    #[test]
    fn recorder_commands_never_carry_the_token_in_argv() {
        let shell = Recorder::new(vec![Recorder::ok(HTTPS), Recorder::ok("")]);
        let token = SecretString::new("ghs_SECRET".into());
        host(&shell).push("kiln/issue-7", None, &token).unwrap();
        let calls = shell.calls.borrow();
        assert!(
            calls[0].args.contains(&"get-url".to_string())
                && calls[0]
                    .env_only
                    .as_ref()
                    .unwrap()
                    .iter()
                    .all(|(n, _)| n != "GH_TOKEN"),
            "the URL is read without the token"
        );
        let cmd = &calls[1];
        for setting in [
            "url.https://github.com/.pushInsteadOf=git@github.com:",
            "url.https://github.com/.pushInsteadOf=ssh://git@github.com/",
            "core.hooksPath=/dev/null",
        ] {
            assert!(
                cmd.args.iter().any(|a| a == setting),
                "{setting} missing from {:?}",
                cmd.args
            );
        }
        assert!(
            cmd.args.iter().all(|a| !a.contains("ghs_SECRET")),
            "{:?}",
            cmd.args
        );
        assert!(
            cmd.args
                .iter()
                .any(|a| a.starts_with("credential.helper=") && a.contains("$GH_TOKEN"))
        );
        let env = cmd
            .env_only
            .as_ref()
            .expect("a push runs in a clean environment");
        assert!(env.contains(&("GH_TOKEN".to_string(), "ghs_SECRET".to_string())));
        assert!(cmd.secret_env.contains(&"GH_TOKEN".to_string()));
        assert!(cmd.shielded);
        assert!(!format!("{cmd:?}").contains("ghs_SECRET"));
    }

    #[test]
    fn a_plain_push_goes_to_the_issue_branch_only() {
        let shell = Recorder::new(vec![Recorder::ok(HTTPS), Recorder::ok("")]);
        let token = SecretString::new("t".into());
        host(&shell).push("kiln/issue-7", None, &token).unwrap();
        let calls = shell.calls.borrow();
        let tail: Vec<&str> = calls[1]
            .args
            .iter()
            .skip_while(|a| *a != "push")
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            vec![
                "push",
                "origin",
                "refs/heads/kiln/issue-7:refs/heads/kiln/issue-7"
            ]
        );
        assert_eq!(calls[1].cwd.as_deref(), Some(Path::new("/repo")));
    }

    #[test]
    fn a_lease_push_names_the_branch_and_the_old_sha() {
        let shell = Recorder::new(vec![Recorder::ok(HTTPS), Recorder::ok("")]);
        let token = SecretString::new("t".into());
        let sha = "0123456789abcdef0123456789abcdef01234567";
        host(&shell).push("b1", Some(("b1", sha)), &token).unwrap();
        let calls = shell.calls.borrow();
        assert!(
            calls[1]
                .args
                .contains(&format!("--force-with-lease=b1:{sha}"))
        );
        assert!(!calls[1].args.iter().any(|a| a == "--force" || a == "-f"));
    }

    #[test]
    fn a_push_whose_lease_names_another_branch_is_refused() {
        let shell = Recorder::new(vec![]);
        let token = SecretString::new("t".into());
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert!(host(&shell).push("b1", Some(("b2", sha)), &token).is_err());
        assert!(
            host(&shell)
                .push("b1", Some(("b1", "not-a-sha")), &token)
                .is_err()
        );
        assert!(host(&shell).push("main", None, &token).is_err());
        assert!(host(&shell).push("-x", None, &token).is_err());
        assert!(host(&shell).push("a:b", None, &token).is_err());
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn an_unlisted_verb_is_refused_before_the_shell_runs() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let lease = format!("--force-with-lease=b:{sha}");
        let rows: Vec<Vec<&str>> = vec![
            vec!["reset", "--hard"],
            vec!["reset", "--hard", "origin/main"],
            vec!["clean", "-fd"],
            vec!["clean"],
            vec!["checkout", "main"],
            vec!["commit", "-m", "x"],
            vec!["branch", "-D", "x"],
            vec!["push", "--force", "origin", "refs/heads/b:refs/heads/b"],
            vec!["push", "-f", "origin", "refs/heads/b:refs/heads/b"],
            vec!["push", "-fu", "origin", "refs/heads/b:refs/heads/b"],
            vec!["push", "-uf", "origin", "refs/heads/b:refs/heads/b"],
            vec!["push", "origin", "+x"],
            vec!["push", "origin", "+refs/heads/b:refs/heads/b"],
            vec!["push", "origin", "main"],
            vec!["push", "origin", "refs/heads/main:refs/heads/main"],
            vec!["push", "origin", "refs/heads/b:refs/heads/c"],
            vec!["push", "origin", "refs/heads/b:refs/tags/b"],
            vec!["push", "origin", "b"],
            vec!["push", "--delete", "origin", "b"],
            vec!["push", "origin", ":b"],
            vec!["push", "--mirror", "origin"],
            vec![
                "push",
                "--force-with-lease",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "push",
                "--force-with-lease=b",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "push",
                "--force-with-lease=c:0123456789abcdef0123456789abcdef01234567",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "push",
                "--force-if-includes",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "push",
                "--force-if-includes",
                &lease,
                "origin",
                "refs/heads/b:refs/heads/b",
                "extra",
            ],
            vec![
                "push",
                "origin",
                "refs/heads/b:refs/heads/b",
                "refs/heads/c:refs/heads/c",
            ],
            vec![
                "push",
                "https://evil.example/r.git",
                "refs/heads/b:refs/heads/b",
            ],
            vec!["fetch", "--force", "origin"],
            vec!["fetch", "-f", "origin"],
            vec!["fetch", "origin", "+refs/heads/*:refs/heads/*"],
            vec!["fetch", "/x.bundle", "refs/heads/w:refs/heads/main"],
            vec!["update-ref", "refs/heads/main", "abc"],
            vec!["update-ref", "-d", "refs/heads/main"],
            vec!["worktree", "add", "-f", "/d", "b", "main"],
            vec!["worktree", "remove", "/d"],
            vec!["merge", "main"],
            vec!["merge", "--ff-only", "--no-verify"],
            vec!["rebase", "-i", "main"],
            vec!["rebase", "--onto", "a", "b"],
            vec!["rebase", "--continue"],
            vec!["diff", "--output=/etc/x", "a", "b"],
            vec!["diff", "--raw", "-z", "--no-renames", "a", "b"],
            vec![
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--ignore-submodules=all",
                "a",
                "b",
            ],
            vec![
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--ignore-submodules=dirty",
                "a",
                "b",
            ],
            vec!["diff", "--raw", "-z", "--ignore-submodules=none", "a", "b"],
            vec!["ls-tree", "-r", "--name-only", "-z", "--full-name"],
            vec!["rev-list", "--all"],
            vec!["rev-list", "--reverse", "--output=/x", "a..b"],
            vec!["-c", "core.hooksPath=/x", "fetch", "origin"],
            vec!["-c", "alias.x=!sh", "status", "--porcelain"],
            vec!["--git-dir=/x", "status"],
            vec!["config", "user.name", "x"],
            vec!["gc"],
            vec!["branch", "--show-current", "--contains", "x"],
            vec!["branch", "--show-current", "extra"],
            vec!["branch", "--list"],
            vec!["branch", "-m", "a", "b"],
            vec!["rev-parse", "--git-dir"],
            vec!["rev-parse", "--absolute-git-dir", "extra"],
            vec!["rev-parse", "--show-toplevel"],
            // The evidence publisher's rows: each exact shape, nothing near it.
            vec![
                "-c",
                "url.https://evil.example/.pushInsteadOf=git@github.com:",
                "push",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "-c",
                "url.https://github.com/.insteadOf=git@github.com:",
                "fetch",
                "origin",
            ],
            vec![
                "-c",
                "url.https://github.com/.pushInsteadOf=git@evil.example:",
                "push",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "-c",
                "url.ssh://x/.pushInsteadOf=https://github.com/",
                "push",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "-c",
                "core.hooksPath=/tmp/hooks",
                "push",
                "origin",
                "refs/heads/b:refs/heads/b",
            ],
            vec![
                "-c",
                "core.hooksPath=",
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-1",
            ],
            vec!["remote", "get-url", "origin"],
            vec!["remote", "get-url", "--push", "upstream"],
            vec!["remote", "set-url", "origin", "https://evil.example/r.git"],
            vec!["remote", "add", "x", "https://evil.example/r.git"],
            vec!["remote", "get-url", "--push", "origin", "extra"],
            vec!["worktree", "add", "--detach", "/w/clm-7", "HEAD"],
            vec![
                "worktree",
                "add",
                "--detach",
                "/tmp/kiln-evidence-x/wt",
                "-f",
            ],
            vec![
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                "/w/clm-7",
                "HEAD",
            ],
            vec![
                "worktree",
                "add",
                "--detach",
                "/tmp/kiln-evidence-x/wt",
                "HEAD",
                "extra",
            ],
            vec!["worktree", "remove", "--force", "/w/clm-7"],
            vec!["worktree", "remove", "--force", "/repo"],
            vec!["worktree", "remove", "/tmp/kiln-evidence-x/wt"],
            vec!["worktree", "prune", "--expire=now"],
            vec!["checkout", "--orphan", "main"],
            vec!["checkout", "--orphan", "clm-7-a"],
            vec!["checkout", "--orphan", "kiln-evidence-x/../main"],
            vec!["checkout", "kiln-evidence-x"],
            vec!["branch", "-D", "clm-7-a-change"],
            vec!["branch", "-D", "main"],
            vec!["branch", "-D", "kiln-evidence-x", "main"],
            vec!["branch", "-D", "kiln-evidence-x:y"],
            vec!["rm", "-rf", "."],
            vec!["rm", "-r", "-q", "."],
            vec!["rm", "-r", "-q", "--cached", "--", "src"],
            vec!["rm", "-r", "-q", "--cached", "."],
            vec!["add", "."],
            vec!["add", "-A"],
            vec!["add", "--", "."],
            vec!["add", "--", "-A"],
            vec!["add", "--", "clm-7/x"],
            vec!["add", "--", "clm-"],
            vec!["add", "--", "clm-7", "other"],
            vec!["add", "clm-7"],
            vec!["commit", "-m", "x"],
            vec!["commit", "--no-verify", "-q", "-m", "other message"],
            vec![
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-1\nsecond line",
            ],
            vec![
                "commit",
                "--amend",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-1",
            ],
            vec!["commit", "-q", "-m", "Evidence for CLM-1"],
            vec![
                "-c",
                "user.name=Mallory",
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-1",
            ],
            vec![
                "-c",
                "core.hooksPath=/x",
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-1",
            ],
            vec!["fetch", "-q", "origin"],
            vec![
                "fetch",
                "-q",
                "origin",
                "+refs/heads/b:refs/remotes/origin/b",
            ],
            vec![
                "fetch",
                "-q",
                "origin",
                "refs/heads/b:refs/remotes/origin/c",
            ],
            vec!["fetch", "-q", "origin", "refs/heads/b:refs/heads/b"],
            vec![
                "fetch",
                "-q",
                "origin",
                "refs/heads/main:refs/remotes/origin/main",
            ],
            vec![
                "fetch",
                "-q",
                "origin",
                "refs/heads/b:refs/remotes/origin/b",
                "refs/heads/c:refs/remotes/origin/c",
            ],
            vec![
                "fetch",
                "-q",
                "https://evil.example/r.git",
                "refs/heads/b:refs/remotes/origin/b",
            ],
            vec!["push", "origin", "HEAD:refs/heads/main"],
            vec!["push", "origin", "HEAD:refs/heads/master"],
            vec!["push", "origin", "HEAD:refs/tags/t"],
            vec!["push", "origin", "HEAD:b"],
            vec!["push", "origin", "HEAD"],
            vec!["push", "origin", "+HEAD:refs/heads/b"],
            vec!["push", "origin", "HEAD~1:refs/heads/b"],
            vec!["push", "origin", "refs/heads/b:HEAD"],
            vec!["push", "--force", "origin", "HEAD:refs/heads/b"],
            vec!["push", "-f", "origin", "HEAD:refs/heads/b"],
            vec!["push", &lease, "origin", "HEAD:refs/heads/b"],
            vec!["push", "origin", "HEAD:refs/heads/b", "HEAD:refs/heads/c"],
            vec!["push", "https://evil.example/r.git", "HEAD:refs/heads/b"],
            vec![],
        ];
        for row in rows {
            let shell = Recorder::new(vec![]);
            let result = host(&shell).run_args(&strings(&row), None);
            assert!(result.is_err(), "{row:?} was not refused");
            assert!(shell.calls.borrow().is_empty(), "{row:?} reached the shell");
            assert!(check(&strings(&row)).is_err(), "{row:?}");
        }
    }

    #[test]
    fn every_method_passes_the_allow_list() {
        let shell = Recorder::new(
            (0..19)
                .map(|i| Recorder::ok(if i == 1 { "" } else { "abc\n" }))
                .collect(),
        );
        let g = host(&shell);
        g.fetch().unwrap();
        assert!(g.status_clean().unwrap());
        g.rev_parse("HEAD").unwrap();
        g.merge_base("a", "b").unwrap();
        g.worktree_add(Path::new("/w"), "b", "origin/main").unwrap();
        g.worktree_list().unwrap();
        g.worktrees().unwrap();
        g.current_branch().unwrap();
        g.git_dir().unwrap();
        g.bundle_verify(Path::new("/x.bundle")).unwrap();
        g.fetch_bundle(Path::new("/x.bundle"), "refs/heads/w:refs/kiln/import/3")
            .unwrap();
        g.diff_raw("a", "b").unwrap();
        g.diff_bytes("a", "b").unwrap();
        g.ls_tree("a").unwrap();
        g.rev_list("a..b").unwrap();
        g.ff_only("refs/kiln/import/3").unwrap();
        g.delete_ref("refs/kiln/import/3").unwrap();
    }

    #[test]
    fn the_evidence_methods_pass_the_allow_list_with_exactly_their_shapes() {
        let shell = Recorder::new((0..11).map(|_| Recorder::ok("")).collect());
        let g = scratch_host(&shell);
        let main = host(&shell);
        let scratch = scratch_path();
        let dir = scratch.to_string_lossy().into_owned();
        main.scratch_worktree_add(&scratch, "origin/factory-evidence", true)
            .unwrap();
        main.scratch_worktree_add(&scratch, "HEAD", false).unwrap();
        g.checkout_orphan("kiln-evidence-Ab12").unwrap();
        g.unstage_all().unwrap();
        g.add_evidence_folder("clm-7").unwrap();
        g.commit_evidence("Evidence for CLM-7 at 0123456789abcdef0123456789abcdef01234567")
            .unwrap();
        main.fetch_branch("factory-evidence").unwrap();
        main.scratch_worktree_remove(&scratch).unwrap();
        main.worktree_prune().unwrap();
        main.delete_scratch_branch("kiln-evidence-Ab12").unwrap();
        let calls = shell.calls.borrow();
        let no_hooks = ["-c", "core.hooksPath=/dev/null"];
        for call in &calls[..6] {
            assert_eq!(
                call.args[..2],
                no_hooks,
                "every command that touches the scratch worktree runs without hooks: {:?}",
                call.args
            );
        }
        assert_eq!(
            calls[0].args[2..],
            [
                "worktree",
                "add",
                "--detach",
                &dir,
                "origin/factory-evidence"
            ]
        );
        assert_eq!(
            calls[1].args[2..],
            ["worktree", "add", "--detach", "--no-checkout", &dir, "HEAD"]
        );
        assert_eq!(
            calls[2].args[2..],
            ["checkout", "--orphan", "kiln-evidence-Ab12"]
        );
        assert_eq!(
            calls[3].args[2..],
            ["rm", "-r", "-q", "--cached", "--", "."]
        );
        assert_eq!(calls[4].args[2..], ["add", "--", "clm-7"]);
        assert_eq!(
            calls[5].args,
            [
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Kiln",
                "-c",
                "user.email=kiln@users.noreply.github.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-7 at 0123456789abcdef0123456789abcdef01234567"
            ]
        );
        assert_eq!(
            calls[6].args,
            [
                "fetch",
                "-q",
                "origin",
                "refs/heads/factory-evidence:refs/remotes/origin/factory-evidence"
            ]
        );
        assert_eq!(calls[7].args, ["worktree", "remove", "--force", &dir]);
    }

    #[test]
    fn the_scratch_worktree_commands_are_refused_anywhere_but_in_the_scratch_worktree() {
        let shell = Recorder::new(vec![]);
        let token = SecretString::new("t".into());
        for repo in [
            "/repo",
            "/w/clm-7",
            "/tmp/kiln-evidence-Ab12",
            "/tmp/kiln-evidence-Ab12/wt/sub",
        ] {
            let g = GitHost {
                shell: &shell,
                repo: repo.into(),
            };
            assert!(g.checkout_orphan("kiln-evidence-Ab12").is_err(), "{repo}");
            assert!(g.unstage_all().is_err(), "{repo}");
            assert!(g.add_evidence_folder("clm-7").is_err(), "{repo}");
            assert!(
                g.commit_evidence("Evidence for CLM-7 at x").is_err(),
                "{repo}"
            );
            assert!(
                g.rebase_evidence_onto("origin/factory-evidence").is_err(),
                "{repo}"
            );
            assert!(g.push_head("factory-evidence", &token).is_err(), "{repo}");
        }
        assert!(
            shell.calls.borrow().is_empty(),
            "something reached the shell"
        );
    }

    #[test]
    fn only_an_evidence_or_acceptance_folder_can_be_staged_or_removed() {
        let h = "0123456789abcdef0123456789abcdef01234567";
        for good in ["clm-7".to_string(), format!("clm-7/{h}/accept-2")] {
            assert!(evidence_folder(&good), "{good}");
        }
        for bad in [
            format!("clm-7/{h}"),
            format!("clm-7/{h}/accept-0"),
            format!("clm-7/{h}/accept-"),
            format!("clm-7/{h}/accept-1/x"),
            format!("../{h}/accept-1"),
            "clm-7/../accept-1".to_string(),
            "clm-7/abc/accept-1".to_string(),
            format!("clm-7/{h}/other"),
        ] {
            assert!(!evidence_folder(&bad), "{bad}");
        }
    }

    #[test]
    fn a_scratch_path_is_exactly_a_wt_folder_in_a_kiln_evidence_folder_of_the_temporary_directory()
    {
        let temp = std::env::temp_dir();
        let t = temp.to_string_lossy().trim_end_matches('/').to_string();
        for good in [
            format!("{t}/kiln-evidence-Ab12/wt"),
            format!("{t}/kiln-evidence-x/wt"),
        ] {
            assert!(scratch_dir(&good), "{good}");
        }
        // A folder the temporary directory is reached through another way (macOS /var is /private/var) is the same place.
        let canonical = std::fs::canonicalize(&temp).unwrap();
        assert!(scratch_dir(&format!(
            "{}/kiln-evidence-Ab12/wt",
            canonical.display()
        )));
        for bad in [
            format!("{t}/kiln-evidence-x/../y"),
            format!("{t}/kiln-evidence-x/../../Users/alex/src/cityloom/worktrees/clm-9"),
            format!("{t}/kiln-evidence-x/wt/.."),
            format!("{t}/kiln-evidence-x/./wt"),
            format!("{t}/kiln-evidence-x/../kiln-evidence-x/wt"),
            format!("{t}/kiln-evidence-x"),
            format!("{t}/kiln-evidence-x/clm-7"),
            format!("{t}/kiln-evidence-x/wt/sub"),
            format!("{t}/kiln-evidence-/wt"),
            format!("{t}/kiln-evidencex/wt"),
            format!("{t}/other/kiln-evidence-x/wt"),
            format!("{t}/kiln-evidence-x/sub/wt"),
            format!("{t}/clm-9/wt"),
            "/w/kiln-evidence-x".to_string(),
            "/w/kiln-evidence-x/wt".to_string(),
            "/home/me/kiln-evidence-x/clm-7".to_string(),
            "kiln-evidence-x/wt".to_string(),
            "wt".to_string(),
            "".to_string(),
        ] {
            assert!(!scratch_dir(&bad), "{bad}");
            for row in [
                vec!["worktree", "remove", "--force", &bad],
                vec!["worktree", "add", "--detach", &bad, "HEAD"],
            ] {
                assert!(check(&strings(&row)).is_err(), "{row:?}");
            }
        }
    }

    #[test]
    fn a_symlinked_scratch_folder_is_refused() {
        let temp = std::env::temp_dir();
        let link = temp.join(format!("kiln-evidence-link{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        let path = link.join("wt").to_string_lossy().into_owned();
        let refused = !scratch_dir(&path)
            && check(&strings(&["worktree", "remove", "--force", &path])).is_err();
        std::fs::remove_file(&link).unwrap();
        assert!(refused, "{path}");
    }

    #[test]
    fn the_evidence_push_sends_head_to_the_named_branch_with_the_token_in_the_environment_only() {
        let shell = Recorder::new(vec![Recorder::ok(HTTPS), Recorder::ok("")]);
        let token = SecretString::new("ghs_SECRET".into());
        scratch_host(&shell)
            .push_head("factory-evidence", &token)
            .unwrap();
        let calls = shell.calls.borrow();
        let tail: Vec<&str> = calls[1]
            .args
            .iter()
            .skip_while(|a| *a != "push")
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            vec!["push", "origin", "HEAD:refs/heads/factory-evidence"]
        );
        assert!(calls[1].args.iter().all(|a| !a.contains("ghs_SECRET")));
        assert!(
            calls[1]
                .args
                .iter()
                .any(|a| a == "core.hooksPath=/dev/null")
                && calls[1]
                    .args
                    .iter()
                    .any(|a| a == "url.https://github.com/.pushInsteadOf=git@github.com:")
        );
        assert!(
            calls[1]
                .env_only
                .as_ref()
                .unwrap()
                .contains(&("GH_TOKEN".to_string(), "ghs_SECRET".to_string()))
        );
        assert!(calls[1].secret_env.contains(&"GH_TOKEN".to_string()) && calls[1].shielded);
        drop(calls);
        assert!(scratch_host(&shell).push_head("main", &token).is_err());
        assert!(scratch_host(&shell).push_head("-f", &token).is_err());
        assert!(scratch_host(&shell).push_head("a:b", &token).is_err());
        assert_eq!(shell.calls.borrow().len(), 2);
    }

    #[test]
    fn a_push_whose_url_is_not_https_after_the_rewrite_fails_before_any_push() {
        let token = SecretString::new("t".into());
        for url in [
            "git@github.com:o/r.git\n",
            "ssh://git@github.com/o/r.git\n",
            "http://github.com/o/r.git\n",
            "git://github.com/o/r.git\n",
            "\n",
            "file:///x\n",
        ] {
            let shell = Recorder::new(vec![Recorder::ok(url)]);
            let err = host(&shell).push("clm-7-a", None, &token).unwrap_err();
            assert!(err.to_string().contains("not https"), "{url:?}: {err}");
            assert_eq!(
                shell.calls.borrow().len(),
                1,
                "{url:?}: only the URL was read"
            );
            let shell = Recorder::new(vec![Recorder::ok(url)]);
            assert!(
                scratch_host(&shell)
                    .push_head("factory-evidence", &token)
                    .is_err()
            );
            assert_eq!(shell.calls.borrow().len(), 1);
        }
        // The production rule: https only. A local path is accepted by test builds alone (the tests push to bare repositories).
        for url in [
            "https://github.com/landovskis/cityloom.git",
            "https://github.com/landovskis/cityloom",
            "https://github.com/o/r.git",
            "https://github.com/a-b/c_d.e",
        ] {
            assert!(https_url(url), "{url}");
        }
        for url in [
            "/tmp/remote.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
            "http://github.com/o/r.git",
            "file:///x",
            "",
            "https://",
            "https://evil.example/r.git",
            "https://evil.example/o/r.git",
            "https://github.com.evil.example/o/r.git",
            "https://github.com@evil.example/o/r.git",
            "https://user:pw@github.com/o/r.git",
            "https://x-access-token@github.com/o/r.git",
            "https://github.com:443/o/r.git",
            "https://github.com./o/r.git",
            // git leaves the host as written, so a different case is refused, not guessed at.
            "https://GITHUB.com/o/r.git",
            "https://Github.com/o/r.git",
            "HTTPS://github.com/o/r.git",
            "https://github.com/o/r.git?x",
            "https://github.com/o/r.git#x",
            "https://github.com/../x",
            "https://github.com/o/../r",
            "https://github.com//r.git",
            "https://github.com/o//r.git",
            "https://github.com/o",
            "https://github.com/",
            "https://github.com/o/r/extra",
            "https://github.com/o/r .git",
            "https://github.com/o\\r.git",
            "https://github.com/o/r.git\n",
            "https://github.com/.git/r",
            "https://github.com/o/.git",
        ] {
            assert!(!https_url(url), "{url:?}");
            assert!(!push_url_ok(url) || url.starts_with('/'), "{url:?}");
        }
        assert!(push_url_ok("/tmp/remote.git") && !push_url_ok("git@github.com:o/r.git"));
    }

    #[test]
    fn a_push_to_a_host_other_than_github_is_refused_before_the_token_is_sent() {
        let token = SecretString::new("ghs_SECRET".into());
        for url in [
            "https://evil.example/r.git\n",
            "https://github.com.evil.example/o/r.git\n",
            "https://github.com@evil.example/o/r.git\n",
            "https://user:pw@github.com/o/r.git\n",
        ] {
            let shell = Recorder::new(vec![Recorder::ok(url)]);
            assert!(
                host(&shell).push("clm-7-a", None, &token).is_err(),
                "{url:?}"
            );
            assert_eq!(
                shell.calls.borrow().len(),
                1,
                "{url:?}: the push was not made"
            );
            assert!(
                shell.calls.borrow().iter().all(|c| c
                    .env_only
                    .as_ref()
                    .unwrap()
                    .iter()
                    .all(|(n, _)| n != "GH_TOKEN")),
                "the token was sent"
            );
        }
    }

    #[test]
    fn a_push_or_scratch_command_without_the_mandatory_settings_is_refused() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let app: Vec<String> = GitHost::app_prefix();
        let with = |drop_setting: Option<&str>, tail: &[&str]| -> Vec<String> {
            let mut args: Vec<String> = Vec::new();
            for pair in app.chunks(2) {
                if Some(pair[1].as_str()) != drop_setting {
                    args.extend(pair.iter().cloned());
                }
            }
            args.extend(tail.iter().map(|a| a.to_string()));
            args
        };
        let push = ["push", "origin", "refs/heads/b:refs/heads/b"];
        assert!(check(&with(None, &push)).is_ok());
        assert!(
            check(&with(
                None,
                &["push", "origin", "HEAD:refs/heads/factory-evidence"]
            ))
            .is_ok()
        );
        assert!(
            check(&with(
                None,
                &[
                    "push",
                    &format!("--force-with-lease=b:{sha}"),
                    "origin",
                    "refs/heads/b:refs/heads/b"
                ]
            ))
            .is_ok()
        );
        // Each of the five settings is needed, and a bare push has none.
        for missing in [
            "core.hooksPath=/dev/null",
            "credential.helper=",
            CREDENTIAL_HELPER,
            PUSH_INSTEAD_SCP,
            PUSH_INSTEAD_SSH,
        ] {
            assert!(
                check(&with(Some(missing), &push)).is_err(),
                "a push without {missing} was allowed"
            );
            assert!(
                check(&with(
                    Some(missing),
                    &["push", "origin", "HEAD:refs/heads/factory-evidence"]
                ))
                .is_err(),
                "{missing}"
            );
        }
        assert!(check(&strings(&["push", "origin", "refs/heads/b:refs/heads/b"])).is_err());
        // The scratch worktree's commands need the no-hooks pair.
        let scratch = scratch_path().to_string_lossy().into_owned();
        let shapes: Vec<Vec<&str>> = vec![
            vec!["worktree", "add", "--detach", &scratch, "HEAD"],
            vec![
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                &scratch,
                "HEAD",
            ],
            vec!["checkout", "--orphan", "kiln-evidence-x"],
            vec!["rm", "-r", "-q", "--cached", "--", "."],
            vec!["add", "--", "clm-7"],
            vec![
                "commit",
                "--no-verify",
                "-q",
                "-m",
                "Evidence for CLM-7 at x",
            ],
        ];
        for shape in shapes {
            assert!(
                check(&strings(&shape)).is_err(),
                "{shape:?} ran with hooks on"
            );
            let mut hooks_off = vec!["-c", NO_HOOKS];
            hooks_off.extend(shape.iter());
            assert!(check(&strings(&hooks_off)).is_ok(), "{hooks_off:?}");
        }
    }

    #[test]
    fn an_ssh_origin_is_pushed_to_over_https_by_the_rewrite() {
        for origin in [
            "git@github.com:landovskis/cityloom.git",
            "ssh://git@github.com/landovskis/cityloom.git",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            init(tmp.path());
            git(tmp.path(), &["remote", "add", "origin", origin]);
            let (shell, repo) = real_host(tmp.path());
            let g = GitHost {
                shell: &shell,
                repo,
            };
            assert_eq!(
                g.push_url().unwrap(),
                "https://github.com/landovskis/cityloom.git",
                "{origin}"
            );
            assert!(push_url_ok(&g.push_url().unwrap()));
            // Fetches are not rewritten: only pushes.
            assert_eq!(git(tmp.path(), &["remote", "get-url", "origin"]), origin);
        }
        // An origin that is a local path is left as it is (the tests push to one).
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path());
        git(
            tmp.path(),
            &["remote", "add", "origin", "/tmp/somewhere.git"],
        );
        let (shell, repo) = real_host(tmp.path());
        assert_eq!(
            GitHost {
                shell: &shell,
                repo
            }
            .push_url()
            .unwrap(),
            "/tmp/somewhere.git"
        );
    }

    #[test]
    fn status_clean_is_true_only_for_empty_porcelain() {
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok(" M a.txt\n")]);
        assert!(host(&shell).status_clean().unwrap());
        assert!(!host(&shell).status_clean().unwrap());
    }

    #[test]
    fn a_rebase_conflict_is_aborted_and_reported() {
        let shell = Recorder::new(vec![failed("CONFLICT (content)"), Recorder::ok("")]);
        assert_eq!(
            host(&shell).rebase_onto("origin/main").unwrap(),
            RebaseOutcome::Conflict
        );
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[0].args.iter().any(|a| a == "rebase")
                && calls[0].args.contains(&"rerere.enabled=false".to_string())
        );
        assert_eq!(calls[1].args, vec!["rebase", "--abort"]);
    }

    #[test]
    fn a_rebase_that_failed_without_a_conflict_is_an_error_not_a_conflict() {
        let shell = Recorder::new(vec![
            failed("fatal: invalid upstream 'nope'"),
            failed("fatal: No rebase in progress?"),
        ]);
        let err = host(&shell).rebase_onto("nope").unwrap_err();
        assert!(err.to_string().contains("invalid upstream"), "{err}");
    }

    #[test]
    fn a_clean_rebase_is_done_and_aborts_nothing() {
        let shell = Recorder::new(vec![Recorder::ok("")]);
        assert_eq!(
            host(&shell).rebase_onto("origin/main").unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    // ---- real git on a temporary repository ----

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

    fn init(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "T"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn commit(dir: &Path, file: &str, content: &str, message: &str) {
        std::fs::write(dir.join(file), content).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", message]);
    }

    fn real_host(dir: &Path) -> (RealShell, std::path::PathBuf) {
        (
            RealShell {
                interrupted: || false,
            },
            dir.to_path_buf(),
        )
    }

    #[test]
    fn an_ancestor_check_failure_carries_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init(dir);
        commit(dir, "a.txt", "a\n", "base");
        let base = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["checkout", "-q", "-b", "feat"]);
        commit(dir, "f.txt", "f\n", "feature");
        let fix = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["checkout", "-q", "main"]);
        commit(dir, "m.txt", "m\n", "main moves");
        git(dir, &["checkout", "-q", "feat"]);
        let (shell, repo) = real_host(dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        // Itself and an older commit are in the history; a commit beside it is not.
        assert!(g.is_ancestor(&base, &fix) && g.is_ancestor(&fix, &fix));
        assert!(!g.is_ancestor(&fix, &base), "a descendant is no ancestor");
        let main = git(dir, &["rev-parse", "main"]);
        assert!(
            !g.is_ancestor(&fix, &main) && !g.is_ancestor(&main, &fix),
            "commits on different lines"
        );
        // A rebase gives the fix a new sha: the old one is no longer in the history.
        assert_eq!(g.rebase_onto("main").unwrap(), RebaseOutcome::Done);
        assert!(
            !g.is_ancestor(&fix, "HEAD"),
            "the rewritten commit is not the old one"
        );
        // Everything git cannot answer is "no": a commit that does not exist, an option, an empty or a multi-line name.
        let missing = "0123456789abcdef0123456789abcdef01234567";
        for bad in [missing, "--all", "", "HEAD\nHEAD", "no-such-ref"] {
            assert!(!g.is_ancestor(bad, "HEAD"), "{bad:?}");
            assert!(!g.is_ancestor("HEAD", bad), "{bad:?}");
        }
        let elsewhere = tempfile::tempdir().unwrap();
        let g = GitHost {
            shell: &shell,
            repo: elsewhere.path().to_path_buf(),
        };
        assert!(!g.is_ancestor("HEAD", "HEAD"), "not a repository");
    }

    #[test]
    fn rebase_onto_replays_a_branch_on_the_new_base() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init(dir);
        commit(dir, "a.txt", "a\n", "base");
        git(dir, &["checkout", "-q", "-b", "feat"]);
        commit(dir, "f.txt", "f\n", "feature");
        git(dir, &["checkout", "-q", "main"]);
        commit(dir, "m.txt", "m\n", "main moves");
        git(dir, &["checkout", "-q", "feat"]);
        let (shell, repo) = real_host(dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        assert_eq!(g.rebase_onto("main").unwrap(), RebaseOutcome::Done);
        assert_eq!(
            git(dir, &["log", "--format=%s"]),
            "feature\nmain moves\nbase"
        );
    }

    #[test]
    fn rebase_onto_a_conflict_leaves_the_branch_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init(dir);
        commit(dir, "a.txt", "a\n", "base");
        git(dir, &["checkout", "-q", "-b", "feat"]);
        commit(dir, "a.txt", "feature\n", "feature");
        let before = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["checkout", "-q", "main"]);
        commit(dir, "a.txt", "main\n", "main edits the same line");
        git(dir, &["checkout", "-q", "feat"]);
        let (shell, repo) = real_host(dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        assert_eq!(g.rebase_onto("main").unwrap(), RebaseOutcome::Conflict);
        assert_eq!(git(dir, &["rev-parse", "HEAD"]), before);
        assert_eq!(git(dir, &["status", "--porcelain"]), "");
        assert!(!dir.join(".git/rebase-merge").exists() && !dir.join(".git/rebase-apply").exists());
        assert_eq!(git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "feat");
    }

    #[test]
    fn a_bundle_is_verified_fetched_into_a_private_ref_fast_forwarded_and_the_ref_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        init(&repo_dir);
        commit(&repo_dir, "a.txt", "a\n", "base");
        let base = git(&repo_dir, &["rev-parse", "HEAD"]);
        let clone = tmp.path().join("clone");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                repo_dir.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["config", "user.name", "T"]);
        git(&clone, &["config", "user.email", "t@example.com"]);
        git(&clone, &["config", "commit.gpgsign", "false"]);
        git(&clone, &["checkout", "-q", "-b", "work"]);
        commit(&clone, "w.txt", "w\n", "work");
        let work = git(&clone, &["rev-parse", "HEAD"]);
        let bundle = tmp.path().join("w.bundle");
        git(
            &clone,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                &format!("{base}..work"),
            ],
        );

        let (shell, repo) = real_host(&repo_dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        g.bundle_verify(&bundle).unwrap();
        g.fetch_bundle(&bundle, "refs/heads/work:refs/kiln/import/1")
            .unwrap();
        assert_eq!(g.rev_parse("refs/kiln/import/1").unwrap(), work);
        assert_eq!(
            g.rev_parse("HEAD").unwrap(),
            base,
            "fetching alone moves nothing"
        );
        let raw = String::from_utf8(g.diff_raw(&base, "refs/kiln/import/1").unwrap()).unwrap();
        assert!(
            raw.starts_with(":000000 100644 ") && raw.ends_with(" A\0w.txt\0"),
            "{raw:?}"
        );
        assert!(g.diff_bytes(&base, "refs/kiln/import/1").unwrap() > 0);
        assert_eq!(g.merge_base(&base, &work).unwrap(), base);
        g.ff_only("refs/kiln/import/1").unwrap();
        assert_eq!(g.rev_parse("HEAD").unwrap(), work);
        g.delete_ref("refs/kiln/import/1").unwrap();
        assert!(g.rev_parse("refs/kiln/import/1").is_err());
        assert!(g.status_clean().unwrap());
    }

    #[test]
    fn a_non_bundle_fails_verification_and_a_diverged_ff_only_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init(dir);
        commit(dir, "a.txt", "a\n", "base");
        git(dir, &["checkout", "-q", "-b", "other"]);
        commit(dir, "o.txt", "o\n", "other");
        git(dir, &["checkout", "-q", "main"]);
        commit(dir, "m.txt", "m\n", "main");
        let junk = dir.join("junk.bundle");
        std::fs::write(&junk, b"not a bundle").unwrap();
        let (shell, repo) = real_host(dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        assert!(g.bundle_verify(&junk).is_err());
        let head = g.rev_parse("HEAD").unwrap();
        assert!(g.ff_only("other").is_err());
        assert_eq!(g.rev_parse("HEAD").unwrap(), head);
    }

    #[test]
    fn worktree_add_and_list_work_on_a_real_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        init(&repo_dir);
        commit(&repo_dir, "a.txt", "a\n", "base");
        let (shell, repo) = real_host(&repo_dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        let wt = tmp.path().join("wt");
        g.worktree_add(&wt, "kiln/issue-1", "main").unwrap();
        let listed = g.worktree_list().unwrap();
        assert!(
            listed
                .iter()
                .any(|p| std::fs::canonicalize(p).unwrap() == std::fs::canonicalize(&wt).unwrap()),
            "{listed:?}"
        );
    }

    #[test]
    fn worktrees_name_each_path_with_its_branch_and_current_branch_and_git_dir_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        init(&repo_dir);
        commit(&repo_dir, "a.txt", "a\n", "base");
        let (shell, repo) = real_host(&repo_dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        let wt = tmp.path().join("wt");
        g.worktree_add(&wt, "kiln/issue-1", "main").unwrap();
        let listed = g.worktrees().unwrap();
        let canon = std::fs::canonicalize(&wt).unwrap();
        assert!(
            listed
                .iter()
                .any(|(p, b)| std::fs::canonicalize(p).unwrap() == canon
                    && b.as_deref() == Some("kiln/issue-1")),
            "{listed:?}"
        );
        assert!(
            listed.iter().any(|(_, b)| b.as_deref() == Some("main")),
            "{listed:?}"
        );
        let in_wt = GitHost {
            shell: &shell,
            repo: wt.clone(),
        };
        assert_eq!(in_wt.current_branch().unwrap(), "kiln/issue-1");
        let git_dir = in_wt.git_dir().unwrap();
        assert!(
            git_dir.is_absolute() && git_dir.is_dir() && git_dir != canon.join(".git"),
            "{git_dir:?}"
        );
    }

    #[test]
    fn the_message_and_blob_shapes_are_allowed_exactly() {
        let ok = |args: &[&str]| check(&strings(args)).is_ok();
        assert!(ok(&[
            "log",
            "--reverse",
            "--no-show-signature",
            "--format=%H%x00%B%x00",
            "abc1234..refs/kiln/import/x"
        ]));
        assert!(ok(&["cat-file", "-s", "abc1234:src/lib.rs"]));
        assert!(ok(&["cat-file", "blob", "refs/kiln/import/x:src/lib.rs"]));
        // No other format, no walk without a range, no option as the range, no other cat-file mode (`-p`, `--textconv`, `--filters`).
        assert!(!ok(&[
            "log",
            "--reverse",
            "--no-show-signature",
            "--format=%H%x00%B%x00",
            "abc1234"
        ]));
        assert!(!ok(&[
            "log",
            "--reverse",
            "--no-show-signature",
            "--format=%H%x00%B%x00",
            "--output=/x..y"
        ]));
        assert!(!ok(&["log", "--reverse", "--format=%H%x00%B%x00", "a..b"]));
        assert!(!ok(&["log", "-p", "a..b"]));
        assert!(ok(&[
            "log",
            "-1",
            "--format=%H",
            "--grep",
            "^Factory-Red: CLM-12$",
            "abc1234..HEAD"
        ]));
        for pattern in [
            "^Factory-Red: CLM-$",
            "^Factory-Red: CLM-1|2$",
            "^Factory-Red: CLM-1.$",
            "Factory-Red: CLM-1",
            ".*",
            "^Factory-Red: CLM-1\n$",
        ] {
            assert!(
                !ok(&["log", "-1", "--format=%H", "--grep", pattern, "a..HEAD"]),
                "{pattern:?}"
            );
        }
        assert!(!ok(&[
            "log",
            "-1",
            "--format=%H",
            "--grep",
            "^Factory-Red: CLM-1$",
            "HEAD"
        ]));
        assert!(!ok(&[
            "log",
            "-1",
            "--format=%H",
            "--grep",
            "^Factory-Red: CLM-1$",
            "--all..HEAD"
        ]));
        for bad in [
            &["cat-file", "-p", "a:b"][..],
            &["cat-file", "--textconv", "a:b"],
            &["cat-file", "--filters", "a:b"],
            &["cat-file", "blob", "--batch"],
            &["cat-file", "blob", "a"],
            &["cat-file", "blob", ":path"],
            &["cat-file", "blob", "a:"],
            &["cat-file", "blob", "-a:b"],
            &["cat-file", "blob", "a:b\nc"],
            &["show", "a:b"],
        ] {
            assert!(!ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn commit_messages_and_blobs_are_read_from_a_real_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        init(&dir);
        commit(&dir, "a.txt", "a\n", "base");
        let base = git(&dir, &["rev-parse", "HEAD"]);
        commit(
            &dir,
            "b.txt",
            "b\n",
            "first\n\nbody line\nFactory-Red: CLM-1",
        );
        let first = git(&dir, &["rev-parse", "HEAD"]);
        commit(&dir, "c.txt", "c\n", "second");
        let second = git(&dir, &["rev-parse", "HEAD"]);
        let (shell, repo) = real_host(&dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        let got = g.commit_messages(&format!("{base}..HEAD")).unwrap();
        assert_eq!(
            got.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(),
            [first.as_str(), second.as_str()]
        );
        assert_eq!(got[0].message, "first\n\nbody line\nFactory-Red: CLM-1\n");
        assert_eq!(got[1].message, "second\n");
        assert!(g.commit_messages("HEAD..HEAD").unwrap().is_empty());
        assert_eq!(g.blob_size("HEAD", "b.txt").unwrap(), 2);
        assert_eq!(g.blob_text("HEAD", "b.txt").unwrap(), "b\n");
        assert!(g.blob_text(&base, "b.txt").is_err(), "absent at the base");
        std::fs::write(dir.join("bin"), [0xff_u8, 0x00]).unwrap();
        git(&dir, &["add", "bin"]);
        git(&dir, &["commit", "-q", "-m", "binary"]);
        assert!(
            g.blob_text("HEAD", "bin")
                .unwrap_err()
                .to_string()
                .contains("binary or not UTF-8")
        );
    }

    #[test]
    fn a_message_with_a_nul_cannot_forge_a_commit_or_a_trailer() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        init(&dir);
        commit(&dir, "a.txt", "a\n", "base");
        let base = git(&dir, &["rev-parse", "HEAD"]);
        // A commit made by plumbing whose message carries a NUL and a fake record.
        let tree = git(&dir, &["rev-parse", "HEAD^{tree}"]);
        let forged = format!(
            "tree {tree}\nparent {base}\nauthor T <t@e.com> 1 +0000\ncommitter T <t@e.com> 1 +0000\n\nx\0{}\0Factory-Red: CLM-1\n",
            "a".repeat(40)
        );
        let mut child = std::process::Command::new("git")
            .current_dir(&dir)
            .args([
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--stdin",
                "--literally",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), forged.as_bytes()).unwrap();
        let sha = String::from_utf8(child.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string();
        git(&dir, &["update-ref", "refs/heads/forged", &sha]);
        let (shell, repo) = real_host(&dir);
        let g = GitHost {
            shell: &shell,
            repo,
        };
        // Git stops the message at the NUL, so nothing is forged: exactly the one commit, with the cut message.
        let commits = g
            .commit_messages(&format!("{base}..refs/heads/forged"))
            .unwrap();
        assert_eq!(
            commits,
            vec![CommitInfo {
                sha,
                message: "x".to_string()
            }]
        );
    }
}
