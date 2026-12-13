//! The issue's workspace: its own git worktree `<worktrees>/clm-<n>`, set up for its flow, and the port it serves on.
//! A worktree somebody else made (the skills do) is adopted only as it is: clean, on the issue's branch and registered
//! with the main checkout. A worktree Kiln made but could not finish setting up is marked inside its private git
//! directory, where git never reports it as a change, and the next pass repeats the setup only.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::record::Flow;

use crate::config::Config;
use crate::git::host::GitHost;
use crate::shared::shell::{Cmd, Shell};
use crate::store::{Step, Store};

/// The folder under `[implement] scratch_dir` that holds one file per issue whose workspace Kiln has begun and not
/// finished setting up. The file is written BEFORE the worktree is made (a crash at any later point leaves it) and
/// removed when setup succeeds. A worktree without one was made by someone else (the skills do), or is finished, and is
/// adopted as it is.
const MARKER_DIR: &str = "setup-pending";
/// The lease name of a setup (one heavy step of the issue).
const SETUP_STEP: &str = "setup";
/// Where the port search starts: `20000 + the issue's number`.
const PORT_BASE: u16 = 20000;
/// A setup command (`npm ci`, `just setup`) may take this long before it is a failure.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// The lease on a setup: longer than every command it runs, so a lease that outlives a killed pass still ends.
const SETUP_LEASE_SECONDS: i64 = 2 * 3600;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of a failed command's standard error goes into the reason.
const REASON_CHARS: usize = 500;

/// The issue a workspace is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkIssue {
    /// The identifier, `CLM-<n>`.
    pub key: String,
    pub branch: String,
    pub flow: Flow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub dir: PathBuf,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceProblem {
    /// A person has to look: why, in words.
    HandBack(String),
    /// Setup cannot start because the heavy steps are at their limit; try again on the next pass. Nothing was made or run.
    Busy,
    /// Git, the store or the disk failed; not about this issue, so not a hand-back.
    Error(String),
}

/// `CLM-<n>` to `<n>`.
pub(crate) fn issue_number(key: &str) -> Option<u32> {
    let digits = key.strip_prefix("CLM-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether a variable of the parent's environment reaches host commands (Ruling 3): the search path and home, the
/// language, the temporary folder, the toolchains' own settings, the issue's database and port. No token of any
/// service is on the list.
fn allowed_name(name: &str) -> bool {
    matches!(
        name,
        "PATH" | "HOME" | "LANG" | "TMPDIR" | "E2E_PORT" | "DATABASE_URL"
    ) || name.starts_with("NODE_")
        || name.starts_with("CARGO_")
        || name.starts_with("RUSTUP_")
}

/// Words that mark a variable as a credential whatever else its name says (case-insensitive).
const DENIED_WORDS: [&str; 4] = ["TOKEN", "SECRET", "PASSWORD", "KEY"];

fn denied_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    DENIED_WORDS.iter().any(|word| upper.contains(word))
}

/// The only environment a host command of the issue's gets: `parent` filtered by [`allowed_name`] and then stripped
/// of anything named like a credential (`CARGO_REGISTRY_TOKEN`, `NODE_AUTH_TOKEN`, `SOME_API_KEY`); `DATABASE_URL`
/// stays since it is listed by name. `extra` are set as given (minus any named like a credential), replacing a parent variable of the same name (the
/// issue's `E2E_PORT`, a `DATABASE_URL`). Every host command of the implement loop builds its `env_only` here.
pub(crate) fn host_env(
    parent: impl Iterator<Item = (String, String)>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    // The deny filter applies to `extra` too: a credential handed in by a caller is dropped, not passed on.
    let extra: Vec<&(String, String)> = extra
        .iter()
        .filter(|(name, _)| !denied_name(name))
        .collect();
    let mut env: Vec<(String, String)> = parent
        .filter(|(name, _)| {
            allowed_name(name) && !denied_name(name) && !extra.iter().any(|(n, _)| n == name)
        })
        .collect();
    env.extend(extra.into_iter().cloned());
    env
}

/// The setup of a flow: program, arguments and working directory relative to the worktree.
fn setup_commands(flow: Flow) -> Vec<(&'static str, &'static [&'static str], &'static str)> {
    match flow {
        Flow::Docs => vec![("npm", &["ci"], "tests/e2e"), ("just", &["setup-docs"], "")],
        Flow::Tests | Flow::Code => vec![("just", &["setup"], "")],
    }
}

/// Whether something listens on `port`. Only `lsof` exiting 1 with nothing printed means free and only exit 0 with a
/// listing means taken; a missing program, a timeout, any other exit status, or exit 0 with no listing is "cannot tell".
fn listening(shell: &dyn Shell, port: u16) -> Result<bool, String> {
    let mut cmd = Cmd::new(
        "lsof",
        &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"],
        PROBE_TIMEOUT,
    );
    cmd.env_only = Some(
        std::env::vars()
            .filter(|(name, _)| name == "PATH")
            .collect(),
    );
    let out = shell.run(&cmd);
    let listed = !out.stdout.trim().is_empty();
    match (out.status, listed) {
        (Some(0), true) => Ok(true),
        (Some(1), false) => Ok(false),
        (status, _) => Err(format!(
            "cannot tell whether port {port} is free: lsof gave status {status:?}"
        )),
    }
}

/// Whether `path` is `outer` or below it, judged on real paths: `path` may not exist yet, so its deepest existing
/// ancestor stands for it (a symlink or `..` cannot hide it).
pub(crate) fn lies_inside(path: &Path, outer: &Path) -> bool {
    let outer = std::fs::canonicalize(outer).unwrap_or_else(|_| outer.to_path_buf());
    let mut probe = path.to_path_buf();
    while !probe.exists() && probe.pop() {}
    std::fs::canonicalize(&probe)
        .unwrap_or(probe)
        .starts_with(outer)
}

/// Where the issue's setup-pending file is. The scratch folder must not sit inside the main checkout or the issue's own
/// directory, since those are the repository's and a station's to see.
fn marker_path(cfg: &Config, key: &str, dir: &Path) -> Result<PathBuf, WorkspaceProblem> {
    let scratch = &cfg
        .implement()
        .map_err(|problems| WorkspaceProblem::Error(problems.join("; ")))?
        .scratch_dir;
    if lies_inside(scratch, &cfg.main_checkout) || lies_inside(scratch, dir) {
        return Err(WorkspaceProblem::Error(format!(
            "[implement] scratch_dir {} is inside the main checkout or the issue's worktree",
            scratch.display()
        )));
    }
    Ok(scratch.join(MARKER_DIR).join(key))
}

/// Owes the issue's setup again: the next `ensure_workspace` runs the flow's setup commands (a gate found the site not set
/// up). The workspace must exist already; nothing is made or run here.
pub fn owe_setup(cfg: &Config, key: &str, dir: &Path) -> Result<(), WorkspaceProblem> {
    write_marker(&marker_path(cfg, key, dir)?)
}

/// Records, atomically and before anything is made, that the issue's setup is not finished.
fn write_marker(marker: &Path) -> Result<(), WorkspaceProblem> {
    use std::os::unix::fs::DirBuilderExt;
    let fail = |e: std::io::Error| {
        WorkspaceProblem::Error(format!(
            "could not record the pending setup at {}: {e}",
            marker.display()
        ))
    };
    let parent = marker.parent().expect("the marker has a folder");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(fail)?;
    let temp = parent.join(format!(".{}.tmp", std::process::id()));
    std::fs::write(
        &temp,
        "Kiln has begun this workspace and not finished setting it up.\n",
    )
    .map_err(fail)?;
    std::fs::rename(&temp, marker).map_err(fail)
}

fn has_room(store: &Store, limit: u32, now: i64) -> Result<bool, WorkspaceProblem> {
    let running = store
        .running_heavy(now)
        .map_err(|e| WorkspaceProblem::Error(e.to_string()))?;
    Ok(running < limit)
}

/// Makes or adopts the issue's workspace `<worktrees>/clm-<n>` and gives it its port. `git` works in the main
/// checkout; `shell` runs the setup commands and the port probe. `now` is seconds since the Unix epoch.
///
/// - An existing directory is adopted only as a registered worktree of the main checkout, on the issue's branch,
///   and clean (untracked files count). A worktree Kiln made whose setup did not finish (marked) skips the
///   cleanliness test, since the setup it left half-done may have written files, and has its setup run again.
/// - Otherwise the branch must be on neither origin nor in a worktree already; the worktree is made from
///   `origin/<base>` and set up by flow. Nothing is pushed.
/// - Setup is a heavy step: with the limit reached the answer is [`WorkspaceProblem::Busy`] and nothing was run.
pub fn ensure_workspace(
    git: &GitHost,
    shell: &dyn Shell,
    store: &mut Store,
    cfg: &Config,
    issue: &WorkIssue,
    now: i64,
) -> Result<Workspace, WorkspaceProblem> {
    let hand_back = |why: String| Err(WorkspaceProblem::HandBack(why));
    let error = |why: &dyn std::fmt::Display| WorkspaceProblem::Error(why.to_string());
    let Some(number) = issue_number(&issue.key) else {
        return hand_back(format!(
            "{:?} is not an issue identifier like CLM-12",
            issue.key
        ));
    };
    let commands = setup_commands(issue.flow);
    let heavy_limit = cfg
        .implement()
        .map_err(|problems| WorkspaceProblem::Error(problems.join("; ")))?
        .heavy_limit;
    let dir = cfg.worktrees.join(format!("clm-{number}"));

    let marker = marker_path(cfg, &issue.key, &dir)?;
    let pending = if std::fs::symlink_metadata(&dir).is_err() {
        if !has_room(store, heavy_limit, now)? {
            return Err(WorkspaceProblem::Busy);
        }
        // The record comes first: whatever stops this pass after the worktree exists, the next one sees the setup owed.
        write_marker(&marker)?;
        if let Err(problem) = make(git, cfg, issue, &dir) {
            // No worktree was made, so nothing is owed.
            let _ = std::fs::remove_file(&marker);
            return Err(problem);
        }
        true
    } else {
        adopt(git, cfg, issue, &dir, marker.exists())?;
        let pending = marker.exists();
        if pending && !has_room(store, heavy_limit, now)? {
            return Err(WorkspaceProblem::Busy);
        }
        pending
    };

    let port = store
        .port_for(&issue.key, PORT_BASE, &|port| listening(shell, port))
        .map_err(|e| error(&e))?;
    if pending {
        setup(shell, store, &issue.key, &dir, &commands, port, now)?;
        std::fs::remove_file(&marker).map_err(|e| {
            WorkspaceProblem::Error(format!("could not remove {}: {e}", marker.display()))
        })?;
    }
    Ok(Workspace { dir, port })
}

/// Checks an existing directory is the issue's worktree. `pending`: its setup is owed, so what it holds is not judged.
fn adopt(
    git: &GitHost,
    cfg: &Config,
    issue: &WorkIssue,
    dir: &Path,
    pending: bool,
) -> Result<(), WorkspaceProblem> {
    let hand_back = |why: String| Err(WorkspaceProblem::HandBack(why));
    let error = |why: &dyn std::fmt::Display| WorkspaceProblem::Error(why.to_string());
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return hand_back(format!(
            "{} is a symbolic link, not a worktree",
            dir.display()
        ));
    }
    let real = std::fs::canonicalize(dir).map_err(|e| error(&e))?;
    if std::fs::canonicalize(&cfg.main_checkout).is_ok_and(|main| main == real) {
        return hand_back(format!(
            "{} is the main checkout, not a worktree of it",
            dir.display()
        ));
    }
    let listed = git.worktrees().map_err(|e| error(&e))?;
    if !listed
        .iter()
        .any(|(path, _)| std::fs::canonicalize(path).is_ok_and(|p| p == real))
    {
        return hand_back(format!(
            "{} exists but is not a worktree of the main checkout",
            dir.display()
        ));
    }
    let wt = GitHost {
        shell: git.shell,
        repo: dir.to_path_buf(),
    };
    let on = wt.current_branch().map_err(|e| error(&e))?;
    if on != issue.branch {
        let shown = if on.is_empty() {
            "no branch (detached)".to_string()
        } else {
            format!("branch {on}")
        };
        return hand_back(format!(
            "{} is on {shown}, not {}",
            dir.display(),
            issue.branch
        ));
    }
    if !pending && !wt.status_clean().map_err(|e| error(&e))? {
        return hand_back(format!(
            "{} is not clean: it has uncommitted or untracked files",
            dir.display()
        ));
    }
    Ok(())
}

/// Makes the worktree of a new branch from `origin/<base>`.
fn make(
    git: &GitHost,
    cfg: &Config,
    issue: &WorkIssue,
    dir: &Path,
) -> Result<(), WorkspaceProblem> {
    let hand_back = |why: String| Err(WorkspaceProblem::HandBack(why));
    let error = |why: &dyn std::fmt::Display| WorkspaceProblem::Error(why.to_string());
    git.fetch().map_err(|e| error(&e))?;
    let branch = &issue.branch;
    if git
        .rev_parse(&format!("refs/remotes/origin/{branch}"))
        .is_ok()
    {
        return hand_back(format!(
            "branch {branch} is already on origin, so it is not a new workspace's branch"
        ));
    }
    if git.rev_parse(&format!("refs/heads/{branch}")).is_ok() {
        let held = git
            .worktrees()
            .map_err(|e| error(&e))?
            .into_iter()
            .find(|(_, on)| on.as_deref() == Some(branch.as_str()));
        return hand_back(match held {
            Some((path, _)) => {
                format!("branch {branch} is already checked out in the worktree {path}")
            }
            None => format!("branch {branch} already exists in the main checkout"),
        });
    }
    git.worktree_add(dir, branch, &format!("origin/{}", cfg.github_base))
        .map_err(|e| WorkspaceProblem::HandBack(format!("the worktree could not be made: {e}")))
}

/// Runs the flow's setup commands under a heavy lease that is released whatever happens.
fn setup(
    shell: &dyn Shell,
    store: &Store,
    key: &str,
    dir: &Path,
    commands: &[(&str, &[&str], &str)],
    port: u16,
    now: i64,
) -> Result<(), WorkspaceProblem> {
    let lease = Step {
        issue: key.to_string(),
        step: SETUP_STEP.to_string(),
        head: String::new(),
        pid: std::process::id(),
        started_at: now,
        expires_at: now + SETUP_LEASE_SECONDS,
        heavy: true,
        verdict_path: None,
    };
    store
        .begin_step(&lease)
        .map_err(|e| WorkspaceProblem::Error(e.to_string()))?;
    let ran = run_setup(shell, dir, commands, port);
    let released = store.finish_step(key, SETUP_STEP);
    ran?;
    released
        .map(drop)
        .map_err(|e| WorkspaceProblem::Error(e.to_string()))
}

fn run_setup(
    shell: &dyn Shell,
    dir: &Path,
    commands: &[(&str, &[&str], &str)],
    port: u16,
) -> Result<(), WorkspaceProblem> {
    for (program, args, sub) in commands {
        let mut cmd = Cmd::new(program, args, SETUP_TIMEOUT);
        cmd.cwd = Some(if sub.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(sub)
        });
        cmd.env_only = Some(host_env(
            std::env::vars(),
            &[("E2E_PORT".to_string(), port.to_string())],
        ));
        let out = shell.run(&cmd);
        if out.status != Some(0) {
            let shown = format!("{program} {}", args.join(" "));
            let tail: String = out
                .stderr
                .trim()
                .chars()
                .rev()
                .take(REASON_CHARS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let why = match out.status {
                None => format!(
                    "setup failed: `{shown}` did not finish (it timed out or could not be run)"
                ),
                Some(code) => format!("setup failed: `{shown}` exited {code}: {tail}"),
            };
            return Err(WorkspaceProblem::HandBack(why));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ImplementConfig;
    use crate::shared::shell::{CmdOut, RealShell, Recorder};
    use crate::store::Store;
    use kiln_core::record::Flow;
    use std::path::Path;
    use std::process::Command;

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

    struct World {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        cfg: Config,
        db: std::path::PathBuf,
    }

    impl World {
        fn main(&self) -> std::path::PathBuf {
            self.root.join("main")
        }
        fn dir(&self, n: u32) -> std::path::PathBuf {
            self.root.join("worktrees").join(format!("clm-{n}"))
        }
        fn store(&self) -> Store {
            Store::open(&self.db).unwrap()
        }
    }

    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (origin, main, worktrees) = (
            root.join("origin.git"),
            root.join("main"),
            root.join("worktrees"),
        );
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&worktrees).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(&main, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "T"),
            ("user.email", "t@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&main, &["config", k, v]);
        }
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        git(&main, &["add", "a.txt"]);
        git(&main, &["commit", "-q", "-m", "base"]);
        git(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&main, &["push", "-q", "origin", "main"]);
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.worktrees = worktrees;
        cfg.main_checkout = main;
        cfg.github_base = "main".to_string();
        cfg.implement = Ok(ImplementConfig {
            enabled: true,
            scratch_dir: root.join("scratch"),
            logs_dir: root.join("logs"),
            tools_dir: root.join("tools"),
            heavy_limit: 5,
            gate_docs_timeout_min: 30,
            gate_tests_timeout_min: 60,
            max_import_bytes: 5 << 20,
            sonar: None,
            gate_sandbox: None,
        });
        World {
            db: root.join("kiln.db"),
            cfg,
            root,
            _tmp: tmp,
        }
    }

    fn issue(n: u32, flow: Flow) -> WorkIssue {
        WorkIssue {
            key: format!("CLM-{n}"),
            branch: format!("clm-{n}-a-change"),
            flow,
        }
    }

    fn free() -> CmdOut {
        CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: Some(1),
        }
    }

    fn failed(stderr: &str) -> CmdOut {
        CmdOut {
            stdout: String::new(),
            stderr: stderr.to_string(),
            status: Some(1),
        }
    }

    /// Runs `ensure_workspace` with real git for the repository and `setup` for everything else.
    fn ensure(
        w: &World,
        store: &mut Store,
        setup: &dyn Shell,
        i: &WorkIssue,
    ) -> Result<Workspace, WorkspaceProblem> {
        let real = RealShell {
            interrupted: || false,
        };
        let host = GitHost {
            shell: &real,
            repo: w.main(),
        };
        ensure_workspace(&host, setup, store, &w.cfg, i, 1000)
    }

    fn calls(shell: &Recorder) -> Vec<(String, Vec<String>, Option<std::path::PathBuf>)> {
        shell
            .calls
            .borrow()
            .iter()
            .map(|c| (c.program.clone(), c.args.clone(), c.cwd.clone()))
            .collect()
    }

    fn skill_made(w: &World, n: u32) -> std::path::PathBuf {
        let dir = w.dir(n);
        git(
            &w.main(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("clm-{n}-a-change"),
                dir.to_str().unwrap(),
                "origin/main",
            ],
        );
        dir
    }

    fn marker_file(w: &World, n: u32) -> std::path::PathBuf {
        match &w.cfg.implement {
            Ok(i) => i.scratch_dir.join(MARKER_DIR).join(format!("CLM-{n}")),
            Err(_) => unreachable!(),
        }
    }

    fn marker_exists(w: &World, n: u32) -> bool {
        marker_file(w, n).exists()
    }

    /// Whether anything of Kiln's is in the worktree's private git directory.
    fn git_dir_has_marker(dir: &Path) -> bool {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .unwrap();
        Path::new(String::from_utf8_lossy(&out.stdout).trim())
            .join("kiln-setup-pending")
            .exists()
    }

    #[test]
    fn a_skill_made_clean_worktree_is_adopted_untouched() {
        let w = world();
        let dir = skill_made(&w, 7);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let setup = Recorder::new(vec![free()]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs)).unwrap();
        assert_eq!(
            got,
            Workspace {
                dir: dir.clone(),
                port: 20007
            }
        );
        let ran = calls(&setup);
        assert_eq!(ran.len(), 1, "only the port probe runs, no setup: {ran:?}");
        assert_eq!(ran[0].0, "lsof");
        assert_eq!(git(&dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
        assert!(!marker_exists(&w, 7));
    }

    #[test]
    fn a_dirty_worktree_is_handed_back_and_an_untracked_file_makes_it_dirty() {
        for tracked in [true, false] {
            let w = world();
            let dir = skill_made(&w, 7);
            if tracked {
                std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
            } else {
                std::fs::write(dir.join("new.txt"), "x\n").unwrap();
            }
            let setup = Recorder::new(vec![]);
            let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
            assert!(
                matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("not clean")),
                "tracked={tracked}: {got:?}"
            );
            assert!(calls(&setup).is_empty());
        }
    }

    #[test]
    fn a_worktree_on_another_branch_is_handed_back() {
        let w = world();
        let dir = skill_made(&w, 7);
        git(&dir, &["checkout", "-q", "-b", "other"]);
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("other") && why.contains("clm-7-a-change")),
            "{got:?}"
        );
    }

    #[test]
    fn a_directory_that_is_not_a_worktree_of_the_main_checkout_is_handed_back() {
        let w = world();
        // A plain folder, and a clone of its own on the right branch: neither is the main checkout's worktree.
        std::fs::create_dir_all(w.dir(7)).unwrap();
        std::fs::write(w.dir(7).join("keep.txt"), "mine\n").unwrap();
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("not a worktree")),
            "{got:?}"
        );
        assert!(w.dir(7).join("keep.txt").exists());

        let dir = w.dir(8);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "clm-8-a-change"]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(8, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("not a worktree")),
            "{got:?}"
        );
        assert!(calls(&setup).is_empty());
    }

    #[test]
    fn a_branch_already_on_origin_is_handed_back_naming_it_and_nothing_is_made() {
        let w = world();
        git(
            &w.main(),
            &["push", "-q", "origin", "main:refs/heads/clm-7-a-change"],
        );
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("clm-7-a-change") && why.contains("origin")),
            "{got:?}"
        );
        assert!(!w.dir(7).exists());
        assert!(calls(&setup).is_empty());
    }

    #[test]
    fn a_branch_checked_out_in_another_worktree_is_handed_back_naming_it() {
        let w = world();
        let elsewhere = w.root.join("elsewhere");
        git(
            &w.main(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "clm-7-a-change",
                elsewhere.to_str().unwrap(),
                "origin/main",
            ],
        );
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("clm-7-a-change") && why.contains("elsewhere")),
            "{got:?}"
        );
        assert!(!w.dir(7).exists());
    }

    #[test]
    fn a_new_docs_workspace_is_made_from_origin_base_and_set_up_in_order() {
        let w = world();
        let setup = Recorder::new(vec![free(), Recorder::ok(""), Recorder::ok("")]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs)).unwrap();
        assert_eq!(
            got,
            Workspace {
                dir: w.dir(7),
                port: 20007
            }
        );
        assert_eq!(
            git(&w.dir(7), &["branch", "--show-current"]),
            "clm-7-a-change"
        );
        assert_eq!(
            git(&w.dir(7), &["rev-parse", "HEAD"]),
            git(&w.main(), &["rev-parse", "origin/main"])
        );
        let ran = calls(&setup);
        assert_eq!(ran[0].0, "lsof");
        assert_eq!(ran[0].1, ["-nP", "-iTCP:20007", "-sTCP:LISTEN"]);
        assert_eq!(
            (ran[1].0.as_str(), ran[1].1.clone(), ran[1].2.clone()),
            (
                "npm",
                vec!["ci".to_string()],
                Some(w.dir(7).join("tests/e2e"))
            )
        );
        assert_eq!(
            (ran[2].0.as_str(), ran[2].1.clone(), ran[2].2.clone()),
            ("just", vec!["setup-docs".to_string()], Some(w.dir(7)))
        );
        assert_eq!(ran.len(), 3);
        assert!(!marker_exists(&w, 7));
        assert_eq!(git(&w.dir(7), &["status", "--porcelain"]), "");
        // Nothing was pushed.
        assert_eq!(
            git(&w.main(), &["ls-remote", "--heads", "origin"])
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn a_new_tests_workspace_runs_just_setup_only() {
        let w = world();
        let setup = Recorder::new(vec![free(), Recorder::ok("")]);
        ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Tests)).unwrap();
        let ran = calls(&setup);
        assert_eq!(ran.len(), 2, "{ran:?}");
        assert_eq!(
            (ran[1].0.as_str(), ran[1].1.clone(), ran[1].2.clone()),
            ("just", vec!["setup".to_string()], Some(w.dir(7)))
        );
    }

    #[test]
    fn a_new_code_workspace_runs_just_setup_only() {
        let w = world();
        let setup = Recorder::new(vec![free(), Recorder::ok("")]);
        ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Code)).unwrap();
        let ran = calls(&setup);
        assert_eq!(ran.len(), 2, "{ran:?}");
        assert_eq!(
            (ran[1].0.as_str(), ran[1].1.clone(), ran[1].2.clone()),
            ("just", vec!["setup".to_string()], Some(w.dir(7)))
        );
    }

    #[test]
    fn a_key_that_is_not_an_issue_number_is_handed_back() {
        let w = world();
        let setup = Recorder::new(vec![]);
        for key in ["", "CLM-", "CLM-../x", "7", "CLM-7/../../x"] {
            let bad = WorkIssue {
                key: key.to_string(),
                branch: "b".to_string(),
                flow: Flow::Docs,
            };
            assert!(
                matches!(
                    ensure(&w, &mut w.store(), &setup, &bad),
                    Err(WorkspaceProblem::HandBack(_))
                ),
                "{key:?}"
            );
        }
    }

    #[test]
    fn a_failed_setup_leaves_the_dir_and_the_next_pass_repeats_setup_only() {
        let w = world();
        let first = Recorder::new(vec![free(), failed("npm ERR! network")]);
        let got = ensure(&w, &mut w.store(), &first, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("npm ci") && why.contains("network")),
            "{got:?}"
        );
        assert!(w.dir(7).is_dir(), "the directory stays");
        assert!(marker_exists(&w, 7));
        assert_eq!(
            git(&w.dir(7), &["status", "--porcelain"]),
            "",
            "the marker does not dirty the tree"
        );
        assert!(
            !git_dir_has_marker(&w.dir(7)),
            "the old in-git-dir marker is gone"
        );
        let listed = git(&w.main(), &["worktree", "list", "--porcelain"]);

        let second = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let got = ensure(&w, &mut w.store(), &second, &issue(7, Flow::Docs)).unwrap();
        assert_eq!(
            got,
            Workspace {
                dir: w.dir(7),
                port: 20007
            }
        );
        let ran = calls(&second);
        assert_eq!(
            ran.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            ["npm", "just"],
            "setup only, the port is kept: {ran:?}"
        );
        assert_eq!(
            git(&w.main(), &["worktree", "list", "--porcelain"]),
            listed,
            "no second worktree add"
        );
        assert!(!marker_exists(&w, 7));

        // Set up now: the next pass adopts it as it is.
        let third = Recorder::new(vec![]);
        ensure(&w, &mut w.store(), &third, &issue(7, Flow::Docs)).unwrap();
        assert!(calls(&third).is_empty());
    }

    #[test]
    fn a_setup_command_that_times_out_is_a_failed_setup_too() {
        let w = world();
        let setup = Recorder::new(vec![
            free(),
            Recorder::ok(""),
            CmdOut {
                stdout: String::new(),
                stderr: String::new(),
                status: None,
            },
        ]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::HandBack(why)) if why.contains("just setup-docs") && why.contains("did not finish")),
            "{got:?}"
        );
        assert!(marker_exists(&w, 7));
    }

    #[test]
    fn two_issues_get_different_ports_and_each_keeps_its_own() {
        let w = world();
        let mut store = w.store();
        let a = ensure(
            &w,
            &mut store,
            &Recorder::new(vec![free(), Recorder::ok("")]),
            &issue(7, Flow::Tests),
        )
        .unwrap();
        let b = ensure(
            &w,
            &mut store,
            &Recorder::new(vec![free(), Recorder::ok("")]),
            &issue(8, Flow::Tests),
        )
        .unwrap();
        assert_eq!((a.port, b.port), (20007, 20008));
        let again = ensure(
            &w,
            &mut store,
            &Recorder::new(vec![]),
            &issue(7, Flow::Tests),
        )
        .unwrap();
        assert_eq!(again.port, 20007);
    }

    #[test]
    fn a_listening_port_is_skipped() {
        let w = world();
        let busy = CmdOut {
            stdout: "node 1 u TCP *:20007 (LISTEN)\n".to_string(),
            stderr: String::new(),
            status: Some(0),
        };
        let setup = Recorder::new(vec![busy, free(), Recorder::ok("")]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Tests)).unwrap();
        assert_eq!(got.port, 20008);
    }

    #[test]
    fn at_the_heavy_limit_the_workspace_is_busy_and_nothing_runs() {
        let w = world();
        let mut store = w.store();
        for n in 1..=5 {
            let step = crate::store::Step {
                issue: format!("CLM-{}", 100 + n),
                step: "gate".to_string(),
                head: "h".to_string(),
                pid: 1,
                started_at: 900,
                expires_at: 5000,
                heavy: true,
                verdict_path: None,
            };
            store.begin_step(&step).unwrap();
        }
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut store, &setup, &issue(7, Flow::Docs));
        assert_eq!(got, Err(WorkspaceProblem::Busy));
        assert!(calls(&setup).is_empty());
        assert!(
            !w.dir(7).exists(),
            "no worktree is made while setup could not start"
        );
        assert_eq!(store.running_heavy(1000).unwrap(), 5);
    }

    #[test]
    fn a_resumed_setup_at_the_limit_is_busy_and_keeps_its_marker() {
        let w = world();
        let first = Recorder::new(vec![free(), failed("boom")]);
        ensure(&w, &mut w.store(), &first, &issue(7, Flow::Docs)).unwrap_err();
        let mut store = w.store();
        for n in 1..=5 {
            let step = crate::store::Step {
                issue: format!("CLM-{}", 100 + n),
                step: "gate".to_string(),
                head: "h".to_string(),
                pid: 1,
                started_at: 900,
                expires_at: 5000,
                heavy: true,
                verdict_path: None,
            };
            store.begin_step(&step).unwrap();
        }
        let setup = Recorder::new(vec![]);
        assert_eq!(
            ensure(&w, &mut store, &setup, &issue(7, Flow::Docs)),
            Err(WorkspaceProblem::Busy)
        );
        assert!(calls(&setup).is_empty());
        assert!(marker_exists(&w, 7));
    }

    /// A shell that, for each command, reads what a second connection to the store sees.
    struct Probe {
        db: std::path::PathBuf,
        seen: std::cell::RefCell<Vec<(u32, bool)>>,
        script: Recorder,
    }

    impl Shell for Probe {
        fn run(&self, cmd: &crate::shared::shell::Cmd) -> CmdOut {
            let other = Store::open(&self.db).unwrap();
            self.seen.borrow_mut().push((
                other.running_heavy(1000).unwrap(),
                other
                    .step("CLM-7", "setup")
                    .unwrap()
                    .is_some_and(|s| s.heavy),
            ));
            self.script.run(cmd)
        }
    }

    #[test]
    fn setup_holds_a_heavy_lease_and_releases_it_on_success_and_on_failure() {
        for ok in [true, false] {
            let w = world();
            let script = Recorder::new(vec![
                free(),
                if ok { Recorder::ok("") } else { failed("x") },
            ]);
            let probe = Probe {
                db: w.db.clone(),
                seen: Default::default(),
                script,
            };
            let mut store = w.store();
            let got = ensure(&w, &mut store, &probe, &issue(7, Flow::Tests));
            assert_eq!(got.is_ok(), ok);
            // The port probe runs before the lease; the setup command runs under it.
            assert_eq!(*probe.seen.borrow(), vec![(0, false), (1, true)], "ok={ok}");
            assert_eq!(store.running_heavy(1000).unwrap(), 0, "ok={ok}");
            assert!(store.step("CLM-7", "setup").unwrap().is_none(), "ok={ok}");
        }
    }

    #[test]
    fn setup_commands_get_only_the_allow_listed_environment() {
        let w = world();
        let setup = Recorder::new(vec![free(), Recorder::ok(""), Recorder::ok("")]);
        ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs)).unwrap();
        for cmd in setup.calls.borrow().iter().skip(1) {
            let env = cmd.env_only.as_ref().expect("env_only is set");
            assert!(cmd.env.is_empty() && cmd.env_remove.is_empty());
            for (name, _) in env {
                assert!(allowed_name(name), "{name} is not on the list");
            }
            assert!(
                env.contains(&("E2E_PORT".to_string(), "20007".to_string())),
                "{env:?}"
            );
        }
    }

    fn env_of(
        parent: &[(&str, &str)],
        extra: &[(&str, &str)],
    ) -> std::collections::BTreeMap<String, String> {
        let parent = parent.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let extra: Vec<(String, String)> = extra
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        host_env(parent, &extra).into_iter().collect()
    }

    #[test]
    fn the_host_environment_keeps_the_list_and_drops_every_credential() {
        let denied = [
            "CARGO_REGISTRY_TOKEN",
            "NODE_AUTH_TOKEN",
            "CARGO_REGISTRIES_X_TOKEN",
            "SOME_API_KEY",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "LINEAR_API_KEY",
            "ANTHROPIC_API_KEY",
            "NODE_secret",
            "cargo_password",
            "RUSTUP_Key",
            "NODEJS_X",
            "MYCARGO_X",
        ];
        let kept = [
            ("PATH", "/bin"),
            ("HOME", "/h"),
            ("LANG", "C"),
            ("TMPDIR", "/t"),
            ("DATABASE_URL", "postgres://x"),
            ("NODE_OPTIONS", "--x"),
            ("CARGO_HOME", "/c"),
            ("RUSTUP_HOME", "/r"),
            ("RUSTUP_TOOLCHAIN", "stable"),
        ];
        let mut parent: Vec<(&str, &str)> = denied.iter().map(|n| (*n, "secret")).collect();
        parent.extend(kept);
        parent.push(("E2E_PORT", "1"));
        let got = env_of(&parent, &[("E2E_PORT", "20007")]);
        let mut want: Vec<&str> = kept.iter().map(|(n, _)| *n).collect();
        want.push("E2E_PORT");
        want.sort();
        assert_eq!(got.keys().map(String::as_str).collect::<Vec<_>>(), want);
        assert_eq!(
            got["E2E_PORT"], "20007",
            "the extra replaces an inherited one"
        );
        // E2E_PORT inherited and not overridden passes too.
        assert_eq!(env_of(&[("E2E_PORT", "5")], &[])["E2E_PORT"], "5");
    }

    #[test]
    fn a_credential_handed_in_as_extra_is_dropped_too() {
        let got = env_of(
            &[("PATH", "/bin")],
            &[
                ("GH_TOKEN", "t"),
                ("E2E_PORT", "20007"),
                ("SOME_API_KEY", "k"),
                ("DATABASE_URL", "postgres://x"),
                ("db_password", "p"),
            ],
        );
        assert_eq!(
            got.keys().map(String::as_str).collect::<Vec<_>>(),
            ["DATABASE_URL", "E2E_PORT", "PATH"]
        );
    }

    #[test]
    fn a_crash_between_the_worktree_and_its_setup_leaves_a_marker_and_the_next_pass_repeats_setup_only()
     {
        let w = world();
        // What a pass killed after `worktree add` leaves: the record, written first, and a clean worktree on the branch.
        write_marker(&marker_file(&w, 7)).unwrap();
        let dir = skill_made(&w, 7);
        let listed = git(&w.main(), &["worktree", "list", "--porcelain"]);
        let setup = Recorder::new(vec![free(), Recorder::ok(""), Recorder::ok("")]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs)).unwrap();
        assert_eq!(got.dir, dir);
        let ran = calls(&setup);
        assert_eq!(
            ran.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            ["lsof", "npm", "just"],
            "{ran:?}"
        );
        assert_eq!(
            git(&w.main(), &["worktree", "list", "--porcelain"]),
            listed,
            "no fetch-and-add again"
        );
        assert!(!marker_exists(&w, 7));
    }

    #[test]
    fn owing_the_setup_again_makes_the_next_ensure_run_it_and_only_it() {
        let w = world();
        let dir = skill_made(&w, 7);
        owe_setup(&w.cfg, "CLM-7", &dir).unwrap();
        assert!(marker_exists(&w, 7));
        let setup = Recorder::new(vec![free(), Recorder::ok(""), Recorder::ok("")]);
        ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs)).unwrap();
        assert_eq!(
            calls(&setup)
                .iter()
                .map(|c| c.0.clone())
                .collect::<Vec<_>>(),
            ["lsof", "npm", "just"]
        );
        assert!(!marker_exists(&w, 7));
    }

    #[test]
    fn the_marker_exists_before_the_worktree_does() {
        let w = world();
        // A shell that fails the port probe stops the pass after the worktree is made: the marker must be there.
        let setup = Recorder::new(vec![CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        }]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(matches!(got, Err(WorkspaceProblem::Error(_))), "{got:?}");
        assert!(w.dir(7).is_dir() && marker_exists(&w, 7));
        // And the next pass finishes the setup without making anything.
        let again = Recorder::new(vec![free(), Recorder::ok(""), Recorder::ok("")]);
        ensure(&w, &mut w.store(), &again, &issue(7, Flow::Docs)).unwrap();
        assert!(!marker_exists(&w, 7));
    }

    #[test]
    fn a_marker_that_cannot_be_written_creates_no_worktree() {
        let mut w = world();
        let blocker = w.root.join("blocker");
        std::fs::write(&blocker, "a file, not a folder").unwrap();
        if let Ok(i) = &mut w.cfg.implement {
            i.scratch_dir = blocker.join("scratch");
        }
        let setup = Recorder::new(vec![]);
        let got = ensure(&w, &mut w.store(), &setup, &issue(7, Flow::Docs));
        assert!(
            matches!(&got, Err(WorkspaceProblem::Error(why)) if why.contains("pending setup")),
            "{got:?}"
        );
        assert!(!w.dir(7).exists());
        assert!(!git(&w.main(), &["worktree", "list", "--porcelain"]).contains("clm-7"));
        assert!(calls(&setup).is_empty());
    }

    #[test]
    fn a_scratch_folder_inside_the_main_checkout_is_refused_before_anything_is_made() {
        let mut w = world();
        let inside = w.main().join("scratch");
        if let Ok(i) = &mut w.cfg.implement {
            i.scratch_dir = inside.clone();
        }
        let got = ensure(
            &w,
            &mut w.store(),
            &Recorder::new(vec![]),
            &issue(7, Flow::Docs),
        );
        assert!(
            matches!(&got, Err(WorkspaceProblem::Error(why)) if why.contains("inside")),
            "{got:?}"
        );
        assert!(!w.dir(7).exists() && !inside.exists());
    }

    #[test]
    fn the_marker_folder_is_private_and_a_hand_back_before_the_worktree_leaves_no_marker() {
        use std::os::unix::fs::PermissionsExt;
        let w = world();
        git(
            &w.main(),
            &["push", "-q", "origin", "main:refs/heads/clm-7-a-change"],
        );
        let got = ensure(
            &w,
            &mut w.store(),
            &Recorder::new(vec![]),
            &issue(7, Flow::Docs),
        );
        assert!(matches!(got, Err(WorkspaceProblem::HandBack(_))));
        assert!(
            !marker_exists(&w, 7),
            "no worktree was made, so nothing is owed"
        );
        let w = world();
        ensure(
            &w,
            &mut w.store(),
            &Recorder::new(vec![free(), failed("x")]),
            &issue(7, Flow::Docs),
        )
        .unwrap_err();
        let mode = std::fs::metadata(marker_file(&w, 7).parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// Runs every command as a program that does not exist, as a machine without `lsof` would.
    struct Missing(RealShell);

    impl Shell for Missing {
        fn run(&self, cmd: &crate::shared::shell::Cmd) -> CmdOut {
            let mut cmd = cmd.clone();
            cmd.program = "/nonexistent/kiln-test-program".to_string();
            self.0.run(&cmd)
        }
    }

    #[test]
    fn a_port_probe_that_cannot_tell_is_an_error_and_no_port_is_kept() {
        let none = CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        };
        let exit2 = CmdOut {
            stdout: String::new(),
            stderr: "lsof: bad".to_string(),
            status: Some(2),
        };
        // Exit 0 with no listing is not "free" either: lsof's own report of nothing is exit 1.
        let empty_ok = CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: Some(0),
        };
        let odd_one = CmdOut {
            stdout: "something\n".to_string(),
            stderr: String::new(),
            status: Some(1),
        };
        for (name, answer) in [
            ("timeout", none),
            ("exit 2", exit2),
            ("exit 0 and empty", empty_ok),
            ("exit 1 with output", odd_one),
        ] {
            let w = world();
            let dir = skill_made(&w, 7);
            let mut store = w.store();
            let got = ensure(
                &w,
                &mut store,
                &Recorder::new(vec![answer]),
                &issue(7, Flow::Docs),
            );
            assert!(
                matches!(&got, Err(WorkspaceProblem::Error(why)) if why.contains("cannot tell")),
                "{name}: {got:?}"
            );
            assert_eq!(
                store.port_for("CLM-7", 20000, &|p| Ok(p == 20007)).unwrap(),
                20008,
                "{name}: a port was kept"
            );
            assert!(dir.is_dir());
        }
        let w = world();
        skill_made(&w, 7);
        let got = ensure(
            &w,
            &mut w.store(),
            &Missing(RealShell {
                interrupted: || false,
            }),
            &issue(7, Flow::Docs),
        );
        assert!(
            matches!(&got, Err(WorkspaceProblem::Error(why)) if why.contains("cannot tell")),
            "missing lsof: {got:?}"
        );
    }
}
