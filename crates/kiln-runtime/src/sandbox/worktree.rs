//! A sandbox's own clone of a linked worktree. The worktree and its repository's git directory are only ever mounted read-only
//! (`Docker::create`); the clone is made from the mount, inside the sandbox.

use std::path::{Path, PathBuf};

/// The repository's own git directory when `source` is a linked worktree (its `.git` is a file reading
/// `gitdir: <repo>/.git/worktrees/<name>`), else `None`.
/// Such a source is mounted beside that directory, both read-only, and cloned from its mount (`clone_worktree`).
pub(crate) fn worktree_common_dir(source: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(source.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
    let parent = gitdir.parent()?;
    (parent.file_name()? == "worktrees").then(|| parent.parent().map(Path::to_path_buf)).flatten()
}

/// Where a sandbox's source repository or worktree is mounted, read-only: only the sandbox's own clone is made from it.
pub(crate) const SOURCE_MOUNT: &str = "/opt/kiln/source";

/// The root commands that make a sandbox's own clone of the mounted worktree at `target`: every ref of the repository as
/// it is (so `origin/<base>` is the host's remote-tracking ref, not its local branch), the worktree's branch checked out,
/// and a git directory and objects of its own. A station's commits stay in it until they are exported as a bundle and
/// imported; nothing in the sandbox can write to the host's worktree or git directory, which are mounted read-only.
pub(crate) fn clone_worktree(target: &str) -> Vec<Vec<String>> {
    clone_steps(SOURCE_MOUNT, target)
}

/// `clone_worktree` from `source`. `--no-local` reads the source through git's transport only (no copy of its object
/// files), so no ownership exception is needed; `--mirror` takes every ref and the source's HEAD, which is the worktree's
/// branch.
fn clone_steps(source: &str, target: &str) -> Vec<Vec<String>> {
    let git_dir = format!("{target}/.git");
    let steps: [Vec<&str>; 3] = [
        vec!["git", "clone", "--quiet", "--no-local", "--mirror", source, &git_dir],
        vec!["git", "--git-dir", &git_dir, "config", "--bool", "core.bare", "false"],
        // The index and the files of HEAD; a fresh clone has neither, so nothing is lost.
        vec!["git", "-C", target, "read-tree", "--reset", "-u", "HEAD"],
    ];
    steps.into_iter().map(|step| step.into_iter().map(String::from).collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `git` in `dir` with Kiln's test identity and no global or system configuration.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Runs one root step of the clone as an argument vector, as `docker exec` would.
    fn run_step(step: &[String]) {
        let out = std::process::Command::new(&step[0]).args(&step[1..]).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(out.status.success(), "{step:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn a_head_proved_before_a_rebase_is_in_the_clone_when_its_ref_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let work = dir.path().join("worktrees").join("clm-7");
        git(&repo, &["worktree", "add", "-q", "-b", "factory/clm-7", &work.to_string_lossy()]);
        std::fs::write(work.join("tests.rs"), "a test\n").unwrap();
        git(&work, &["add", "tests.rs"]);
        git(&work, &["commit", "-q", "-m", "tests"]);
        let proved = git(&work, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("b.txt"), "main moves on\n").unwrap();
        git(&repo, &["add", "b.txt"]);
        git(&repo, &["commit", "-q", "-m", "main moves on"]);
        let main = git(&repo, &["rev-parse", "HEAD"]);

        let host = crate::git::host::GitHost { shell: &crate::shared::shell::RealShell { interrupted: || false }, repo: work.clone() };
        let clone_of = |name: &str| {
            let clone = dir.path().join(name);
            for step in clone_steps(&work.to_string_lossy(), &clone.to_string_lossy()) {
                run_step(&step);
            }
            clone
        };
        let has = |clone: &Path, sha: &str| {
            let commit = format!("{sha}^{{commit}}");
            std::process::Command::new("git").arg("-C").arg(clone).args(["cat-file", "-e", &commit]).output().unwrap().status.success()
        };
        git(&work, &["rebase", "-q", "main"]);
        assert_ne!(git(&work, &["rev-parse", "HEAD"]), proved);
        assert!(!has(&clone_of("without"), &proved), "the scene: no ref reaches the head the rebase left behind");

        host.keep_proved(&crate::git::host::proved_ref("CLM-7"), &proved).unwrap();
        let clone = clone_of("with");
        assert!(has(&clone, &proved));
        // What `gate.py --proved` asks of it: the base it was proved on, and its changes.
        assert_ne!(git(&clone, &["merge-base", &proved, &main]), main);
        assert_eq!(git(&clone, &["diff", "--name-only", &format!("{main}...{proved}")]), "tests.rs");
        assert_eq!(git(&clone, &["symbolic-ref", "HEAD"]), "refs/heads/factory/clm-7");
    }

    #[test]
    fn the_sandbox_clone_is_made_from_the_mount_alone() {
        let steps = clone_worktree("/work/repo");
        assert_eq!(steps[0], ["git", "clone", "--quiet", "--no-local", "--mirror", SOURCE_MOUNT, "/work/repo/.git"]);
        assert!(steps.iter().all(|step| step[0] == "git"), "{steps:?}");
    }

    #[test]
    fn the_clone_of_a_worktree_has_its_refs_and_branch_and_its_commits_stay_in_the_clone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "main moves on"]);
        // The remote-tracking ref the stations are told to diff against ("Base ref: origin/main") is not the local main.
        git(&repo, &["update-ref", "refs/remotes/origin/main", &base]);
        git(&repo, &["tag", "v1", &base]);
        let work = dir.path().join("worktrees").join("wi-12");
        git(&repo, &["worktree", "add", "-q", "-b", "work/wi-12", &work.to_string_lossy(), &base]);
        std::fs::write(work.join("b.txt"), "two\n").unwrap();
        git(&work, &["add", "b.txt"]);
        git(&work, &["commit", "-q", "-m", "work"]);
        let refs = |at: &Path| git(at, &["for-each-ref", "--format=%(refname) %(objectname)"]);
        let (host_refs, host_head) = (refs(&repo), git(&work, &["rev-parse", "HEAD"]));

        let clone = dir.path().join("sandbox").join("clone");
        for step in clone_steps(&work.to_string_lossy(), &clone.to_string_lossy()) {
            run_step(&step);
        }
        assert_eq!(refs(&clone), host_refs, "every ref of the host, as it is");
        assert_eq!(git(&clone, &["symbolic-ref", "HEAD"]), "refs/heads/work/wi-12");
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&clone, &["status", "--porcelain"]), "", "the worktree's files, checked out and clean");
        assert_eq!(std::fs::read_to_string(clone.join("b.txt")).unwrap(), "two\n");
        assert!(clone.join(".git").is_dir(), "a git directory of its own, not a link to the host's");
        assert!(!clone.join(".git/objects/info/alternates").exists(), "no objects borrowed from the host");

        // A station stages and commits in the clone: the host's branch, index and refs do not move.
        std::fs::write(clone.join("c.txt"), "three\n").unwrap();
        git(&clone, &["add", "c.txt"]);
        git(&clone, &["commit", "-q", "-m", "station"]);
        assert_ne!(git(&clone, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&work, &["status", "--porcelain"]), "");
        assert_eq!(refs(&repo), host_refs);
    }
}
