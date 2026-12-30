//! Removing a finished issue's worktree and local branch from the main
//! checkout (`factory-deploy` section 3). These commands change the main
//! repository's refs and worktrees, so they take git's turn: a lock error is
//! waited out and retried, not handed back.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::sandbox::db::WorkItemDatabases;
use crate::shared::source::{SourceError, with_retries};

/// Removes the issue's worktree (`<worktrees>/<lowercase identifier>`) and its
/// local branch (and the ref that kept its proved head), never forcing either: a dirty or locked worktree is an error
/// for the caller. An absent worktree or branch is not an error. No remote
/// branch is touched. Once the worktree is gone, the work item's databases and
/// role are dropped through `databases`, when given.
pub fn remove_worktree(
    main_checkout: &Path,
    worktrees: &Path,
    identifier: &str,
    branch: &str,
    databases: Option<&dyn WorkItemDatabases>,
) -> Result<(), SourceError> {
    remove_worktree_with(worktrees, identifier, branch, Duration::from_secs(1), &mut |args| run_git(main_checkout, args), databases)
}

/// `remove_worktree` with the git runner and the pause between tries given.
/// The runner gets the arguments after `git -C <main checkout>`. Once the
/// worktree is gone (or was never there), the work item's databases and role
/// are dropped through `databases`, when given; a failure there is logged,
/// not handed back, and the next stale sweep tries again.
fn remove_worktree_with(
    worktrees: &Path,
    identifier: &str,
    branch: &str,
    pause: Duration,
    run: &mut dyn FnMut(&[String]) -> Result<String, SourceError>,
    databases: Option<&dyn WorkItemDatabases>,
) -> Result<(), SourceError> {
    check_branch(branch)?;
    if let Some(dir) = worktree_dir(worktrees, identifier)? {
        let args = ["worktree".to_string(), "remove".into(), "--".into(), dir.to_string_lossy().into_owned()];
        with_retries(pause, || run(&args))?;
    }
    if let Some(databases) = databases
        && let Err(e) = databases.drop_work_item(identifier)
    {
        eprintln!("kiln: the databases of {identifier} were not dropped: {e}");
    }
    // Only a branch that exists is deleted; `for-each-ref` matches by prefix, so compare.
    let wanted = format!("refs/heads/{branch}");
    let args = ["for-each-ref".to_string(), "--format=%(refname)".into(), wanted.clone()];
    if with_retries(pause, || run(&args))?.lines().any(|l| l == wanted) {
        let args = ["branch".to_string(), "-D".into(), "--".into(), branch.to_string()];
        with_retries(pause, || run(&args))?;
    }
    // The head its tests were proved at, kept while a rebase could still need it. No ref there is not an error to git.
    let args = ["update-ref".to_string(), "-d".into(), crate::git::host::proved_ref(identifier)];
    with_retries(pause, || run(&args))?;
    Ok(())
}

/// A branch name is one word that cannot be read as an option or a pattern.
fn check_branch(branch: &str) -> Result<(), SourceError> {
    if branch.is_empty() || branch.starts_with('-') || branch.contains(|c: char| c.is_whitespace() || matches!(c, '*' | '?' | '[' | '\\')) {
        return Err(SourceError::Malformed(format!("not a usable branch name: {branch:?}")));
    }
    Ok(())
}

/// The worktree's directory, or `None` when there is none. It must resolve to
/// `<worktrees root>/<lowercase identifier>` itself, or it is refused.
fn worktree_dir(worktrees: &Path, identifier: &str) -> Result<Option<PathBuf>, SourceError> {
    if identifier.is_empty() || identifier.contains(['/', '\\']) || identifier.starts_with('.') {
        return Err(SourceError::Malformed(format!("not one plain name: {identifier:?}")));
    }
    // No root, no worktree.
    let Ok(root) = std::fs::canonicalize(worktrees) else {
        return Ok(None);
    };
    let dir = root.join(identifier.to_lowercase());
    // `symlink_metadata` also sees a symlink that points nowhere.
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(None);
    }
    let resolved = std::fs::canonicalize(&dir).map_err(|e| SourceError::Command(format!("{} cannot be resolved: {e}", dir.display())))?;
    // Exactly `<root>/<id>`: a link to a sibling worktree would remove the wrong one.
    if resolved != dir {
        return Err(SourceError::Malformed(format!("{} is not inside {}", dir.display(), root.display())));
    }
    Ok(Some(resolved))
}

/// Runs git in the main checkout; gives its trimmed standard output.
fn run_git(main_checkout: &Path, args: &[String]) -> Result<String, SourceError> {
    let output = Command::new("git").arg("-C").arg(main_checkout).args(args).output().map_err(|e| SourceError::Command(format!("git cannot be run: {e}")))?;
    if !output.status.success() {
        return Err(SourceError::Command(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// <tmp>/main (a repository), <tmp>/worktrees/clm-12 on branch factory/clm-12.
    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        let worktrees = tmp.path().join("worktrees");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&worktrees).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&main, &["worktree", "add", "-q", "-b", "factory/clm-12", worktrees.join("clm-12").to_str().unwrap()]);
        (tmp, main, worktrees)
    }

    fn branches(main: &Path) -> String {
        git(main, &["branch", "--list", "--format=%(refname:short)", "factory/*"])
    }

    #[test]
    fn the_proved_head_s_ref_goes_with_the_branch_and_another_issue_s_stays() {
        let (_tmp, main, worktrees) = setup();
        for issue in ["clm-12", "clm-13"] {
            git(&main, &["update-ref", &format!("refs/kiln/proved/{issue}"), "HEAD"]);
        }
        remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap();
        assert_eq!(git(&main, &["for-each-ref", "--format=%(refname)", "refs/kiln"]), "refs/kiln/proved/clm-13");
        // Again, with nothing left to remove.
        remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap();
    }

    #[test]
    fn the_worktree_and_local_branch_are_removed() {
        let (_tmp, main, worktrees) = setup();
        remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap();
        assert!(!worktrees.join("clm-12").exists());
        assert_eq!(branches(&main), "");
        assert!(!git(&main, &["worktree", "list"]).contains("clm-12"));
    }

    #[test]
    fn an_absent_worktree_is_not_an_error() {
        let (_tmp, main, worktrees) = setup();
        // Nothing to remove, and no such branch either.
        remove_worktree(&main, &worktrees, "CLM-99", "factory/clm-99", None).unwrap();
        // The directory is gone but the branch is still deleted.
        git(&main, &["worktree", "remove", worktrees.join("clm-12").to_str().unwrap()]);
        assert_eq!(branches(&main), "factory/clm-12");
        remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap();
        assert_eq!(branches(&main), "");
        // And again: the branch is absent now.
        remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap();
    }

    #[test]
    fn a_path_outside_the_worktrees_folder_is_refused() {
        let (tmp, main, worktrees) = setup();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, worktrees.join("clm-13")).unwrap();
        for id in ["CLM-13", "..", "../outside", "a/b", ""] {
            let err = remove_worktree(&main, &worktrees, id, "factory/clm-12", None).unwrap_err();
            assert!(matches!(err, SourceError::Malformed(_)), "{id}: {err:?}");
        }
        assert!(outside.is_dir());
        assert_eq!(branches(&main), "factory/clm-12", "nothing was deleted");
    }

    #[test]
    fn a_symlink_to_another_worktree_is_refused() {
        let (_tmp, main, worktrees) = setup();
        std::os::unix::fs::symlink(worktrees.join("clm-12"), worktrees.join("clm-13")).unwrap();
        let err = remove_worktree(&main, &worktrees, "CLM-13", "factory/clm-13", None).unwrap_err();
        assert!(matches!(err, SourceError::Malformed(_)), "{err:?}");
        assert!(worktrees.join("clm-12").is_dir(), "the other issue's worktree is untouched");
        assert_eq!(branches(&main), "factory/clm-12");
    }

    #[test]
    fn a_dirty_worktree_is_an_error_and_is_not_forced() {
        let (_tmp, main, worktrees) = setup();
        std::fs::write(worktrees.join("clm-12/untracked"), "x").unwrap();
        let err = remove_worktree(&main, &worktrees, "CLM-12", "factory/clm-12", None).unwrap_err();
        assert!(matches!(err, SourceError::Command(_)), "{err:?}");
        assert!(worktrees.join("clm-12").is_dir());
        assert_eq!(branches(&main), "factory/clm-12");
    }

    #[test]
    fn a_branch_that_could_be_an_option_or_pattern_runs_nothing() {
        let (_tmp, _main, worktrees) = setup();
        for bad in ["", "-D", "--force", "a b", "factory/*", "x\ty"] {
            let mut calls = 0;
            let err = remove_worktree_with(
                &worktrees,
                "CLM-12",
                bad,
                Duration::ZERO,
                &mut |_| {
                    calls += 1;
                    Ok(String::new())
                },
                None,
            )
            .unwrap_err();
            assert!(matches!(err, SourceError::Malformed(_)), "{bad:?}: {err:?}");
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn a_lock_error_is_retried_up_to_five_times_then_reported() {
        let (_tmp, _main, worktrees) = setup();
        let lock = SourceError::Command("git worktree failed: fatal: cannot lock ref 'refs/heads/x'".into());
        let mut calls = 0;
        let err = remove_worktree_with(
            &worktrees,
            "CLM-12",
            "factory/clm-12",
            Duration::ZERO,
            &mut |_| {
                calls += 1;
                Err(lock.clone())
            },
            None,
        )
        .unwrap_err();
        assert_eq!(err, lock);
        assert_eq!(calls, 5);
    }

    #[test]
    fn a_lock_that_clears_is_waited_out_and_the_commands_never_force() {
        let (_tmp, _main, worktrees) = setup();
        let mut seen: Vec<Vec<String>> = Vec::new();
        remove_worktree_with(
            &worktrees,
            "CLM-12",
            "factory/clm-12",
            Duration::ZERO,
            &mut |args| {
                seen.push(args.to_vec());
                match (args[0].as_str(), seen.len()) {
                    ("worktree", 1) => Err(SourceError::Command("Unable to create '.git/index.lock': File exists".into())),
                    ("for-each-ref", _) => Ok("refs/heads/factory/clm-12".into()),
                    _ => Ok(String::new()),
                }
            },
            None,
        )
        .unwrap();
        let words: Vec<&str> = seen.iter().map(|a| a[0].as_str()).collect();
        assert_eq!(words, ["worktree", "worktree", "for-each-ref", "branch", "update-ref"]);
        assert!(seen.iter().flatten().all(|a| a != "--force" && a != "-f"));
        assert_eq!(seen[3], ["branch", "-D", "--", "factory/clm-12"]);
    }

    /// Records the work items whose databases it was asked to drop; fails when told to.
    #[derive(Default)]
    struct Databases {
        dropped: std::cell::RefCell<Vec<String>>,
        fail: bool,
    }

    impl WorkItemDatabases for Databases {
        fn drop_work_item(&self, work_item: &str) -> Result<(), String> {
            self.dropped.borrow_mut().push(work_item.to_string());
            if self.fail { Err("psql in kiln-postgres exited 3".into()) } else { Ok(()) }
        }
    }

    #[test]
    fn removing_a_worktree_drops_its_work_items_databases() {
        let (_tmp, main, worktrees) = setup();
        let databases = Databases::default();
        remove_worktree_with(&worktrees, "CLM-12", "factory/clm-12", Duration::ZERO, &mut |args| run_git(&main, args), Some(&databases)).unwrap();
        assert!(!worktrees.join("clm-12").exists());
        assert_eq!(branches(&main), "");
        assert_eq!(*databases.dropped.borrow(), ["CLM-12"], "the work item as Kiln names it, not the directory's lowercase");

        // No worktree left (an earlier removal whose drop failed): the databases are still dropped, and a failure
        // there is logged, not handed back.
        let failing = Databases { fail: true, ..Databases::default() };
        remove_worktree_with(&worktrees, "CLM-12", "factory/clm-12", Duration::ZERO, &mut |args| run_git(&main, args), Some(&failing)).unwrap();
        assert_eq!(*failing.dropped.borrow(), ["CLM-12"]);
    }

    #[test]
    fn a_worktree_that_stays_keeps_its_databases() {
        let (_tmp, main, worktrees) = setup();
        std::fs::write(worktrees.join("clm-12/untracked"), "x").unwrap();
        let databases = Databases::default();
        let run = &mut |args: &[String]| run_git(&main, args);
        assert!(remove_worktree_with(&worktrees, "CLM-12", "factory/clm-12", Duration::ZERO, run, Some(&databases)).is_err());
        assert!(remove_worktree_with(&worktrees, "../x", "factory/clm-12", Duration::ZERO, run, Some(&databases)).is_err());
        assert!(databases.dropped.borrow().is_empty());
    }

    #[test]
    fn the_deploy_loops_worktrees_drop_the_work_items_databases_when_given_them() {
        use crate::deploy::pass::{LocalWorktrees, Worktrees};
        let (_tmp, main, worktrees) = setup();
        let databases = Databases::default();
        let local = LocalWorktrees { main_checkout: main.clone(), worktrees: worktrees.clone(), databases: Some(&databases) };
        local.remove("CLM-12", "factory/clm-12").unwrap();
        assert!(!worktrees.join("clm-12").exists());
        assert_eq!(*databases.dropped.borrow(), ["CLM-12"]);
    }
}
