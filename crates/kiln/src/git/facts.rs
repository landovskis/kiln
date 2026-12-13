//! Git, read in the issue's worktree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use kiln_core::facts::WorktreeFacts;

use crate::git::host::GitHost;
use crate::shared::shell::RealShell;
use crate::shared::source::{GitSource, SourceError};

pub struct GitFacts {
    worktrees: PathBuf,
}

impl GitFacts {
    pub fn new(worktrees: PathBuf) -> GitFacts {
        GitFacts { worktrees }
    }
}

impl GitFacts {
    /// The last commit on `<base>..HEAD` in `dir` (the issue's own worktree) whose message has the line
    /// `Factory-Red: <key>`: the red commit as it is after any rebase, which gives it a new sha. `None` when there is none
    /// or `key` is not `CLM-<digits>` or `base` is not a plain revision.
    pub fn last_red_commit(&self, dir: &Path, key: &str, base: &str) -> Option<String> {
        if base.is_empty() || base.starts_with(['-', '+']) || base.contains(['\0', '\n', ' ']) {
            return None;
        }
        // Through `GitHost`, whose allow-list pins the shape and the pattern (an invalid key is refused there).
        let shell = RealShell {
            interrupted: || false,
        };
        GitHost {
            shell: &shell,
            repo: dir.to_path_buf(),
        }
        .last_red_commit(key, base)
        .ok()
        .flatten()
    }
}

impl GitSource for GitFacts {
    fn worktree(&self, identifier: &str) -> Result<Option<WorktreeFacts>, SourceError> {
        // The identifier names a directory; refuse anything that is not one name.
        if identifier.is_empty() || identifier.contains(['/', '\\']) || identifier.starts_with('.')
        {
            return Ok(None);
        }
        // The configured root may hold `..`; resolve it. No root, no worktree.
        let Ok(root) = std::fs::canonicalize(&self.worktrees) else {
            return Ok(None);
        };
        let dir = root.join(identifier.to_lowercase());
        if !dir.is_dir() {
            return Ok(None);
        }
        let head = git(&dir, &["rev-parse", "HEAD"])?;
        let base = git(&dir, &["merge-base", "HEAD", "origin/main"])?;
        let range = format!("{base}..HEAD");
        let mut history: BTreeSet<String> = git(&dir, &["rev-list", &range])?
            .lines()
            .map(str::to_string)
            .collect();
        history.insert(head.clone());
        let trailers = git(
            &dir,
            &[
                "log",
                "--format=%(trailers:key=Factory-Red,valueonly)",
                &range,
            ],
        )?;
        Ok(Some(WorktreeFacts {
            commits_after_base: head != base,
            red_trailer: trailers.lines().any(|l| l.trim() == identifier),
            history,
            head,
        }))
    }
}

/// Runs a read-only git command in `dir`; gives its trimmed standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String, SourceError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| SourceError::Command(format!("git cannot be run: {e}")))?;
    if !output.status.success() {
        return Err(SourceError::Command(format!(
            "git {} failed in {}: {}",
            args[0],
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs git in `dir` only, with an identity so commits work anywhere.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// <tmp>/worktrees/clm-12: a repository whose origin/main is its first commit.
    fn setup() -> (tempfile::TempDir, PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let worktrees = tmp.path().join("worktrees");
        let wt = worktrees.join("clm-12");
        std::fs::create_dir_all(&wt).unwrap();
        git(&wt, &["init", "-q", "-b", "work"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = git(&wt, &["rev-parse", "HEAD"]);
        git(&wt, &["update-ref", "refs/remotes/origin/main", &base]);
        (tmp, worktrees, base)
    }

    #[test]
    fn no_worktree_returns_none() {
        let (_tmp, worktrees, _) = setup();
        assert_eq!(GitFacts::new(worktrees).worktree("CLM-99").unwrap(), None);
    }

    #[test]
    fn a_worktree_with_no_commits_after_the_base() {
        let (_tmp, worktrees, base) = setup();
        let wt = GitFacts::new(worktrees)
            .worktree("CLM-12")
            .unwrap()
            .unwrap();
        assert_eq!(wt.head, base);
        assert!(!wt.commits_after_base);
        assert_eq!(wt.history, [base].into());
        assert!(!wt.red_trailer);
    }

    #[test]
    fn history_holds_the_branch_commits_and_red_trailer_is_read() {
        let (tmp, worktrees, base) = setup();
        let dir = worktrees.join("clm-12");
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "plain"]);
        let first = git(&dir, &["rev-parse", "HEAD"]);
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "Add the red tests\n\nFactory-Red: CLM-12",
            ],
        );
        let head = git(&dir, &["rev-parse", "HEAD"]);
        // A path through the worktrees root that is not normalized.
        let roundabout = tmp.path().join("worktrees/../worktrees");
        let wt = GitFacts::new(roundabout)
            .worktree("CLM-12")
            .unwrap()
            .unwrap();
        assert_eq!(wt.head, head);
        assert!(wt.commits_after_base);
        assert_eq!(wt.history, [first, head].into_iter().collect());
        assert!(
            !wt.history.contains(&base),
            "the base itself is not branch history"
        );
        assert!(wt.red_trailer);
    }

    #[test]
    fn a_red_trailer_for_another_issue_does_not_count() {
        let (_tmp, worktrees, _) = setup();
        let dir = worktrees.join("clm-12");
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "Red\n\nFactory-Red: CLM-13",
            ],
        );
        let wt = GitFacts::new(worktrees)
            .worktree("CLM-12")
            .unwrap()
            .unwrap();
        assert!(!wt.red_trailer);
    }

    #[test]
    fn last_red_commit_finds_the_rebased_red_commit() {
        let (_tmp, worktrees, base) = setup();
        let dir = worktrees.join("clm-12");
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "Add the red tests\n\nFactory-Red: CLM-12",
            ],
        );
        let original = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "green"]);
        // The base moves on; rebasing gives the red commit a new sha.
        git(&dir, &["checkout", "-q", "-b", "main2", &base]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "main moved"]);
        let new_base = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["checkout", "-q", "work"]);
        git(&dir, &["rebase", "-q", &new_base]);
        let facts = GitFacts::new(worktrees);
        let found = facts.last_red_commit(&dir, "CLM-12", &new_base).unwrap();
        assert_ne!(found, original, "the rebase made a new commit");
        assert_eq!(found, git(&dir, &["rev-parse", "HEAD~1"]));
        assert!(
            facts
                .last_red_commit(&dir, "CLM-12", &git(&dir, &["rev-parse", "HEAD"]))
                .is_none(),
            "nothing on an empty range"
        );
    }

    #[test]
    fn last_red_commit_is_the_last_and_matches_the_whole_line_and_a_valid_key_only() {
        let (_tmp, worktrees, base) = setup();
        let dir = worktrees.join("clm-12");
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first\n\nFactory-Red: CLM-12",
            ],
        );
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "second\n\nFactory-Red: CLM-12",
            ],
        );
        let second = git(&dir, &["rev-parse", "HEAD"]);
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "other\n\nFactory-Red: CLM-123\nfoo Factory-Red: CLM-12 bar",
            ],
        );
        // Messages a metacharacter key would match if it reached the pattern unchecked.
        git(
            &dir,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "meta\n\nFactory-Red: CLM-1|2\nFactory-Red: CLM-1x\nFactory-Red: CLM-1\nFactory-Red: CLM-2",
            ],
        );
        let facts = GitFacts::new(worktrees);
        assert_eq!(facts.last_red_commit(&dir, "CLM-12", &base), Some(second));
        assert_eq!(facts.last_red_commit(&dir, "CLM-99", &base), None);
        for key in [
            "", "CLM-", "CLM-1.", "CLM-1\n", "clm-12", "CLM-12 x", "--all", "CLM-1|2",
        ] {
            assert_eq!(facts.last_red_commit(&dir, key, &base), None, "{key:?}");
        }
        assert_eq!(facts.last_red_commit(&dir, "CLM-12", "--all"), None);
    }
}
