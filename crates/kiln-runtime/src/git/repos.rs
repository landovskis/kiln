//! A paired repository's clone under the workspace: `<dir>/<owner>/<name>/main` (the checkout) and
//! `<dir>/<owner>/<name>/worktrees`. Nothing here deletes, resets or forces anything in a clone.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{pairings, valid_repo};
use crate::loops::{LoopArgs, LoopOutcome};
use crate::shared::shell::{Cmd, CmdOut, Shell};

const CLONE_TIMEOUT: Duration = Duration::from_secs(600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// (`<dir>/<repo>/main`, `<dir>/<repo>/worktrees`) for `repo` as `owner/name`.
pub fn repo_dirs(dir: &Path, repo: &str) -> (PathBuf, PathBuf) {
    let base = dir.join(repo);
    (base.join("main"), base.join("worktrees"))
}

/// The `owner/name` a clone's main path was made for: `<dir>/<owner>/<name>/main` is `owner/name`. `None` for any
/// other path, including one outside `dir`.
pub fn repo_of_root(dir: &Path, root: &Path) -> Option<String> {
    // Both sides resolved when they exist: a `dir` through a symlink (macOS /tmp, /var) and a canonical `root` still match.
    let (dir, root) = match (std::fs::canonicalize(dir), std::fs::canonicalize(root)) {
        (Ok(d), Ok(r)) => (d, r),
        _ => (dir.to_path_buf(), root.to_path_buf()),
    };
    let mut parts = root.strip_prefix(&dir).ok()?.components();
    let (owner, name, main) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || main.as_os_str() != "main" {
        return None;
    }
    let repo = format!("{}/{}", owner.as_os_str().to_str()?, name.as_os_str().to_str()?);
    valid_repo(&repo).then_some(repo)
}

/// `line` without the userinfo of any URL in it: `scheme://user:token@host/p` is `scheme://host/p`, and a bare
/// `user:token@host/p` is `host/p`. Git may echo the credentials of a URL it was given.
fn strip_userinfo(line: &str) -> String {
    line.split_whitespace()
        .map(|word| match word.find("://") {
            Some(i) => {
                let (head, rest) = word.split_at(i + 3);
                let authority_end = rest.find('/').unwrap_or(rest.len());
                match rest[..authority_end].rfind('@') {
                    Some(at) => format!("{head}{}", &rest[at + 1..]),
                    None => word.to_string(),
                }
            }
            None => match word.find('@') {
                Some(at) if word[..at].contains(':') && !word[..at].contains('/') => word[at + 1..].to_string(),
                _ => word.to_string(),
            },
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first line of git's standard error, the only part of it an error may carry, without any credentials in a URL.
fn first_line(out: &CmdOut) -> String {
    let line = out.stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.is_empty() { format!("exit status {:?}", out.status) } else { strip_userinfo(line) }
}

/// A `git` command that never asks for a password or a credential on a terminal: a misspelled or private repository
/// must fail at once, not wait on /dev/tty until the timeout. `env` (not `env_only`) keeps the host's own credentials.
fn git(args: &[&str], timeout: Duration) -> Cmd {
    let mut cmd = Cmd::new("git", args, timeout);
    cmd.env = vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()), ("GCM_INTERACTIVE".to_string(), "never".to_string())];
    cmd
}

/// Whether `origin` names `repo` on GitHub, by one of the four accepted spellings, ignoring case.
fn origin_is(origin: &str, repo: &str) -> bool {
    let origin = origin.trim().to_ascii_lowercase();
    let repo = repo.to_ascii_lowercase();
    [format!("https://github.com/{repo}"), format!("https://github.com/{repo}.git"), format!("git@github.com:{repo}.git"), format!("git@github.com:{repo}")]
        .contains(&origin)
}

/// An origin as an error may show it: host and path, never the userinfo (a token in the URL).
fn shown_origin(origin: &str) -> String {
    let origin = origin.trim();
    let (authority, path) = match origin.split_once("://") {
        Some((_, rest)) => rest.split_once('/').unwrap_or((rest, "")),
        None => origin.split_once(':').unwrap_or((origin, "")),
    };
    let host = authority.rsplit('@').next().unwrap_or("");
    format!("{host}/{}", path.trim_end_matches(".git"))
}

/// Fetches an existing clone and fast-forwards it to its branch on `origin`, so that what the factory reads from the
/// working tree (`config.json`, the gate scripts) is the repository's current state. Refuses, changing
/// nothing, a checkout that is not the top of its own repository, is detached or dirty, or cannot fast-forward. Never
/// resets or forces.
pub fn refresh_clone(shell: &dyn Shell, main: &Path, repo: &str) -> Result<(), String> {
    let main_arg = main.to_string_lossy().into_owned();
    let query = |args: &[&str]| {
        let mut full = vec!["-C", main_arg.as_str()];
        full.extend_from_slice(args);
        shell.run(&git(&full, QUERY_TIMEOUT))
    };
    let top = query(&["rev-parse", "--show-toplevel"]);
    let same = top.status == Some(0) && matches!((std::fs::canonicalize(top.stdout.trim()), std::fs::canonicalize(main)), (Ok(a), Ok(b)) if a == b);
    if !same {
        return Err(format!("{} is not the top of its own git checkout (it is empty or inside another repository); left untouched", main.display()));
    }
    let out = shell.run(&git(&["-C", &main_arg, "fetch", "--prune", "origin"], FETCH_TIMEOUT));
    if out.status != Some(0) {
        return Err(format!("fetch of {repo} failed: {}", first_line(&out)));
    }
    let branch = query(&["symbolic-ref", "-q", "--short", "HEAD"]);
    let branch = branch.stdout.trim();
    if branch.is_empty() {
        return Err(format!("{} is on a detached HEAD, not a branch; left untouched", main.display()));
    }
    let status = query(&["status", "--porcelain"]);
    if status.status != Some(0) {
        return Err(format!("cannot read the status of {}: {}", main.display(), first_line(&status)));
    }
    if !status.stdout.trim().is_empty() {
        return Err(format!("{} has uncommitted changes (dirty); left untouched", main.display()));
    }
    let target = format!("origin/{branch}");
    let out = shell.run(&git(&["-C", &main_arg, "merge", "--ff-only", &target], FETCH_TIMEOUT));
    if out.status != Some(0) {
        return Err(format!("{} cannot fast-forward to {target}: {}; left untouched", main.display(), first_line(&out)));
    }
    Ok(())
}

/// Makes sure `repo` is cloned at its main path and up to date: clones it when absent, else checks that its
/// `origin` is the repository and fetches. Returns the main path.
pub fn ensure_clone(shell: &dyn Shell, dir: &Path, repo: &str) -> Result<PathBuf, String> {
    if !valid_repo(repo) {
        return Err(format!("\"{repo}\" is not a repository name (owner/name)"));
    }
    let (main, worktrees) = repo_dirs(dir, repo);
    let main_arg = main.to_string_lossy().into_owned();
    if main.exists() {
        let out = shell.run(&git(&["-C", &main_arg, "remote", "get-url", "origin"], QUERY_TIMEOUT));
        if out.status != Some(0) {
            return Err(format!("{} exists but is not a git checkout with an origin ({}); left untouched", main.display(), first_line(&out)));
        }
        if !origin_is(&out.stdout, repo) {
            return Err(format!("{} has origin {} instead of {repo}; left untouched", main.display(), shown_origin(&out.stdout)));
        }
        refresh_clone(shell, &main, repo)?;
        make_worktrees_folder(&worktrees)?;
        return Ok(main);
    }
    if let Some(parent) = main.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let url = format!("https://github.com/{repo}.git");
    let out = shell.run(&git(&["clone", &url, &main_arg], CLONE_TIMEOUT));
    if out.status != Some(0) {
        return Err(format!("clone of {repo} failed: {}", first_line(&out)));
    }
    make_worktrees_folder(&worktrees)?;
    Ok(main)
}

/// The folder beside a clone that holds its worktrees; the implement loop reads it before it makes the first one.
fn make_worktrees_folder(worktrees: &Path) -> Result<(), String> {
    std::fs::create_dir_all(worktrees).map_err(|e| format!("cannot create {}: {e}", worktrees.display()))
}

/// `pairings`; when it refuses, the problems `config::load` finds in the same files, which include its own and the
/// factory configuration's, so a broken configuration reads the same with or without a `[workspace]`.
pub fn paired(kiln_toml: &Path, root: &Path) -> Result<Option<crate::config::Pairings>, String> {
    pairings(kiln_toml).map_err(|problems| match crate::config::load(root, kiln_toml) {
        Err(full) => full.join("\n"),
        Ok(_) => problems.join("\n"),
    })
}

/// Every worktrees folder Kiln keeps work items in, for the daemon's role sweep: each root a pass runs in (each paired
/// repository's clone, or without a `[workspace]` the root itself), with its `worktrees` as that root's own configuration
/// gives it, through `config::load`, as the pass does. (The pass's `load_resolved` is `config::load` and then the Linear
/// projects, which play no part in `worktrees`; the sweep does not ask Linear.) Nothing is cloned or fetched. A paired
/// repository that is not cloned, or a root whose configuration does not load, is an error: its live work items cannot
/// be known.
pub fn worktree_folders(kiln_toml: &Path, root: &Path) -> Result<Vec<PathBuf>, String> {
    let worktrees =
        |root: &Path, what: &str| crate::config::load(root, kiln_toml).map(|cfg| cfg.worktrees).map_err(|problems| format!("{what}: {}", problems.join("; ")));
    match paired(kiln_toml, root)? {
        None => Ok(vec![worktrees(root, &root.display().to_string())?]),
        Some(pairs) => pairs
            .repos
            .iter()
            .map(|repo| {
                let (main, _) = repo_dirs(&pairs.dir, repo);
                if !main.is_dir() {
                    return Err(format!("{repo}: {} is not cloned", main.display()));
                }
                worktrees(&main, repo)
            })
            .collect(),
    }
}

/// What to run a pass over: without a `[workspace]` the arguments as they are; with one, one `LoopArgs` per distinct
/// paired repository, its root the clone's main checkout (cloned or fetched first). A repository whose clone fails is
/// left out with one line on `err`; `Err` only when none remains.
pub fn roots(args: &LoopArgs, shell: &dyn Shell, err: &mut dyn Write) -> Result<Vec<LoopArgs>, String> {
    roots_and_skips(args, shell, err).map(|(found, _)| found)
}

/// A repository left out of a pass: `(owner/name, why)`.
pub type Skipped = (String, String);

/// `roots`, and with it each repository left out and why.
pub fn roots_and_skips(args: &LoopArgs, shell: &dyn Shell, err: &mut dyn Write) -> Result<(Vec<LoopArgs>, Vec<Skipped>), String> {
    let pairs = match paired(&args.config, &args.root)? {
        None => return Ok((vec![args.clone()], Vec::new())),
        Some(p) => p,
    };
    let (mut found, mut skipped) = (Vec::new(), Vec::new());
    for repo in &pairs.repos {
        match ensure_clone(shell, &pairs.dir, repo) {
            Ok(main) => found.push(LoopArgs { config: args.config.clone(), root: main }),
            Err(e) => {
                let _ = writeln!(err, "repository {repo} skipped: {e}");
                skipped.push((repo.clone(), e));
            }
        }
    }
    if found.is_empty() { Err("no paired repository could be prepared".to_string()) } else { Ok((found, skipped)) }
}

/// The root a single-repository command works in: without a `[workspace]` `root` as given; with one, the clone of
/// `repo` (any case), or of the only paired repository when `repo` is `None`. A clone problem is said on `err`.
pub fn root_for(config: &Path, root: &Path, repo: Option<&str>, shell: &dyn Shell, err: &mut dyn Write) -> Result<PathBuf, String> {
    if let Some(name) = repo.filter(|n| !valid_repo(n)) {
        return Err(format!("\"{name}\" is not a repository name (owner/name)"));
    }
    let Some(pairs) = paired(config, root)? else {
        return match repo {
            Some(_) => Err("--repo needs [workspace]".to_string()),
            None => Ok(root.to_path_buf()),
        };
    };
    let known = pairs.repos.join(", ");
    let chosen = match (repo, pairs.repos.as_slice()) {
        (Some(name), repos) => {
            repos.iter().find(|r| r.eq_ignore_ascii_case(name)).ok_or_else(|| format!("{name} is not a paired repository (one of: {known})"))?
        }
        (None, [only]) => only,
        (None, _) => return Err(format!("name the repository with --repo (one of: {known})")),
    };
    ensure_clone(shell, &pairs.dir, chosen).map_err(|e| {
        let _ = writeln!(err, "repository {chosen}: {e}");
        format!("repository {chosen} could not be prepared")
    })
}

/// One outcome for the passes over several repositories. A refusal counts only when every repository refused; `changed`
/// is true when any pass that ran changed something; errors outrank a busy lock, which outranks success.
pub fn combine(outcomes: Vec<LoopOutcome>) -> LoopOutcome {
    let mut changed = false;
    let (mut errors, mut busy, mut ran) = (false, false, false);
    let mut first_refusal = None;
    for outcome in outcomes {
        match outcome {
            LoopOutcome::Refused(m) => {
                first_refusal.get_or_insert(m);
                continue;
            }
            LoopOutcome::Ok { changed: c } => changed |= c,
            LoopOutcome::Errors { changed: c } => {
                changed |= c;
                errors = true;
            }
            LoopOutcome::LockBusy => busy = true,
        }
        ran = true;
    }
    match (ran, errors, busy) {
        (false, _, _) => LoopOutcome::Refused(first_refusal.unwrap_or_else(|| "no repository to run".to_string())),
        (_, true, _) => LoopOutcome::Errors { changed },
        (_, _, true) => LoopOutcome::LockBusy,
        _ => LoopOutcome::Ok { changed },
    }
}

/// Runs `f` once per `roots`, in order, and combines the outcomes. A repository that refused while another did not has
/// its reason said on `err`.
pub fn each(args: &LoopArgs, shell: &dyn Shell, err: &mut dyn Write, f: &mut dyn FnMut(&LoopArgs, &mut dyn Write) -> LoopOutcome) -> LoopOutcome {
    each_applicable(args, shell, err, &mut |a, err| Some(f(a, err)))
}

/// Like `each`, but `f` answers `None` for a repository the loop does not apply to. That repository is left out of the
/// combination, so it neither masks another's refusal nor counts as a run; when every repository was left out the
/// outcome is `Ok { changed: false }`.
pub fn each_applicable(
    args: &LoopArgs,
    shell: &dyn Shell,
    err: &mut dyn Write,
    f: &mut dyn FnMut(&LoopArgs, &mut dyn Write) -> Option<LoopOutcome>,
) -> LoopOutcome {
    let all = match roots(args, shell, err) {
        Ok(all) => all,
        Err(m) => return LoopOutcome::Refused(m),
    };
    let answers: Vec<Option<LoopOutcome>> = all.iter().map(|a| f(a, &mut *err)).collect();
    if answers.iter().all(Option::is_none) && !answers.is_empty() {
        return LoopOutcome::Ok { changed: false };
    }
    let (applied, outcomes): (Vec<&LoopArgs>, Vec<LoopOutcome>) = all.iter().zip(answers).filter_map(|(a, o)| o.map(|o| (a, o))).unzip();
    if outcomes.iter().any(|o| !matches!(o, LoopOutcome::Refused(_))) {
        for (a, o) in applied.iter().zip(&outcomes) {
            if let LoopOutcome::Refused(m) = o {
                let _ = writeln!(err, "{} skipped: {m}", a.root.display());
            }
        }
    }
    combine(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::Recorder;

    fn fail(stderr: &str) -> CmdOut {
        CmdOut { stdout: String::new(), stderr: stderr.to_string(), status: Some(128) }
    }

    fn prompts_off(cmd: &Cmd) -> bool {
        let has = |k: &str, v: &str| cmd.env.iter().any(|(a, b)| a == k && b == v);
        has("GIT_TERMINAL_PROMPT", "0") && has("GCM_INTERACTIVE", "never")
    }

    /// The answers of a healthy clone at `main` to the commands after `remote get-url`: top level, fetch, branch, status, merge.
    fn healthy(main: &Path) -> Vec<CmdOut> {
        vec![Recorder::ok(&format!("{}\n", main.display())), Recorder::ok(""), Recorder::ok("main\n"), Recorder::ok(""), Recorder::ok("Already up to date.")]
    }

    fn strs(cmd: &Cmd) -> Vec<&str> {
        cmd.args.iter().map(String::as_str).collect()
    }

    fn with_main() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (main, _) = repo_dirs(dir.path(), "o/r");
        std::fs::create_dir_all(&main).unwrap();
        (dir, main)
    }

    #[test]
    fn repo_dirs_are_main_and_worktrees_under_the_repo() {
        let (m, w) = repo_dirs(Path::new("/w"), "o/r");
        assert_eq!((m, w), (PathBuf::from("/w/o/r/main"), PathBuf::from("/w/o/r/worktrees")));
    }

    #[cfg(unix)]
    #[test]
    fn repo_of_root_matches_through_a_symlinked_workspace_dir() {
        let real = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(real.path().join("o/r/main")).unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("ws");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let canonical_root = std::fs::canonicalize(link.join("o/r/main")).unwrap();
        assert_eq!(repo_of_root(&link, &canonical_root), Some("o/r".to_string()));
        assert_eq!(repo_of_root(&link, &link.join("o/r/main")), Some("o/r".to_string()));
    }

    #[test]
    fn the_repository_of_a_clone_is_read_from_its_path() {
        let dir = Path::new("/ws");
        assert_eq!(repo_of_root(dir, Path::new("/ws/o/r/main")), Some("o/r".to_string()));
        assert_eq!(repo_of_root(dir, &repo_dirs(dir, "o/r").0), Some("o/r".to_string()));
        for bad in ["/ws/o/r", "/ws/o/r/worktrees", "/ws/o/r/main/x", "/ws/o/main", "/other/o/r/main", "/ws/../o/r/main", "/ws/o/../main"] {
            assert_eq!(repo_of_root(dir, Path::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn a_missing_clone_is_cloned_from_github() {
        let dir = tempfile::tempdir().unwrap();
        let shell = Recorder::new(vec![Recorder::ok("")]);
        let main = ensure_clone(&shell, dir.path(), "o/r").unwrap();
        assert_eq!(main, dir.path().join("o/r/main"));
        assert!(dir.path().join("o/r").is_dir());
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "git");
        assert_eq!(strs(&calls[0]), ["clone", "https://github.com/o/r.git", main.to_str().unwrap()]);
        assert_eq!(calls[0].timeout, Duration::from_secs(600));
        assert!(calls[0].env_only.is_none(), "the host's credentials stay visible to git");
        assert!(prompts_off(&calls[0]));
    }

    #[test]
    fn a_clone_gets_its_worktrees_folder_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let shell = Recorder::new(vec![Recorder::ok("")]);
        ensure_clone(&shell, dir.path(), "o/r").unwrap();
        assert!(dir.path().join("o/r/worktrees").is_dir(), "the implement loop reads it before it makes the first worktree");

        let (dir, main) = with_main();
        let mut script = vec![Recorder::ok("https://github.com/o/r.git\n")];
        script.extend(healthy(&main));
        ensure_clone(&Recorder::new(script), dir.path(), "o/r").unwrap();
        assert!(dir.path().join("o/r/worktrees").is_dir(), "an existing clone gets it too");
    }

    #[test]
    fn an_existing_clone_is_checked_and_fetched() {
        let (dir, main) = with_main();
        let mut script = vec![Recorder::ok("https://github.com/o/r.git\n")];
        script.extend(healthy(&main));
        let shell = Recorder::new(script);
        assert_eq!(ensure_clone(&shell, dir.path(), "o/r").unwrap(), main);
        let calls = shell.calls.borrow();
        let m = main.to_str().unwrap();
        assert_eq!(strs(&calls[0]), ["-C", m, "remote", "get-url", "origin"]);
        assert_eq!(strs(&calls[1]), ["-C", m, "rev-parse", "--show-toplevel"]);
        assert_eq!(strs(&calls[2]), ["-C", m, "fetch", "--prune", "origin"]);
        assert_eq!(calls[2].timeout, Duration::from_secs(120));
        assert_eq!(strs(&calls[3]), ["-C", m, "symbolic-ref", "-q", "--short", "HEAD"]);
        assert_eq!(strs(&calls[4]), ["-C", m, "status", "--porcelain"]);
        assert_eq!(strs(&calls[5]), ["-C", m, "merge", "--ff-only", "origin/main"]);
        assert_eq!(calls.len(), 6);
        assert!(calls.iter().all(prompts_off), "every git command runs with prompts off");
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn commit_state(origin: &Path, state: &str) {
        std::fs::write(origin.join("state.txt"), state).unwrap();
        run_git(origin, &["add", "-A"]);
        run_git(origin, &["commit", "-q", "-m", state]);
    }

    fn state_of(clone: &Path) -> String {
        std::fs::read_to_string(clone.join("state.txt")).unwrap()
    }

    /// A local origin whose state.txt says "old", and a clone of it at `<tmp>/o/r/main`.
    fn real_clone() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run_git(&origin, &["init", "-q", "-b", "main"]);
        commit_state(&origin, "old");
        let (main, _) = repo_dirs(dir.path(), "o/r");
        std::fs::create_dir_all(main.parent().unwrap()).unwrap();
        run_git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), main.to_str().unwrap()]);
        (dir, origin, main)
    }

    fn real() -> crate::shared::shell::RealShell {
        crate::shared::shell::RealShell { interrupted: || false }
    }

    #[test]
    fn a_clone_moves_forward_so_new_files_are_read() {
        let (_dir, origin, main) = real_clone();
        assert_eq!(state_of(&main), "old");
        commit_state(&origin, "new");
        refresh_clone(&real(), &main, "o/r").unwrap();
        assert_eq!(state_of(&main), "new");
    }

    #[test]
    fn a_dirty_clone_is_refused_and_left_as_it_is() {
        let (_dir, origin, main) = real_clone();
        commit_state(&origin, "new");
        std::fs::write(main.join("local.txt"), "mine").unwrap();
        let err = refresh_clone(&real(), &main, "o/r").unwrap_err();
        assert!(err.contains("uncommitted") || err.contains("dirty"), "{err}");
        assert_eq!(state_of(&main), "old");
        assert!(main.join("local.txt").exists());
    }

    #[test]
    fn a_detached_clone_is_refused() {
        let (_dir, origin, main) = real_clone();
        commit_state(&origin, "new");
        run_git(&main, &["checkout", "-q", "--detach"]);
        let err = refresh_clone(&real(), &main, "o/r").unwrap_err();
        assert!(err.contains("detached"), "{err}");
        assert_eq!(state_of(&main), "old");
    }

    #[test]
    fn a_clone_that_cannot_fast_forward_is_refused_and_not_reset() {
        let (_dir, origin, main) = real_clone();
        std::fs::write(main.join("a.txt"), "local").unwrap();
        run_git(&main, &["add", "-A"]);
        run_git(&main, &["commit", "-q", "-m", "local"]);
        commit_state(&origin, "new");
        let err = refresh_clone(&real(), &main, "o/r").unwrap_err();
        assert!(err.contains("fast-forward"), "{err}");
        assert!(main.join("a.txt").exists());
        assert_eq!(state_of(&main), "old");
    }

    #[test]
    fn a_main_inside_another_repository_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        let main = dir.path().join("o/r/main");
        std::fs::create_dir_all(&main).unwrap();
        let err = refresh_clone(&real(), &main, "o/r").unwrap_err();
        assert!(err.contains("not the top"), "{err}");
    }

    #[test]
    fn an_origin_of_another_repository_is_refused_and_not_fetched() {
        let (dir, _) = with_main();
        let shell = Recorder::new(vec![Recorder::ok("https://github.com/o/other.git\n")]);
        let err = ensure_clone(&shell, dir.path(), "o/r").unwrap_err();
        assert!(err.contains("o/other") && err.contains("o/r"), "{err}");
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    #[test]
    fn origin_may_be_https_or_ssh_with_or_without_dot_git() {
        for origin in ["https://github.com/o/r", "https://github.com/o/r.git", "git@github.com:o/r.git", "git@github.com:o/r", "https://github.com/O/R.git"] {
            let (dir, main) = with_main();
            let mut script = vec![Recorder::ok(&format!("{origin}\n"))];
            script.extend(healthy(&main));
            let shell = Recorder::new(script);
            assert!(ensure_clone(&shell, dir.path(), "o/r").is_ok(), "{origin}");
        }
        for origin in ["https://github.com/o/r.git/extra", "https://example.com/o/r.git", "https://token@github.com/o/r.git"] {
            let (dir, _) = with_main();
            let shell = Recorder::new(vec![Recorder::ok(&format!("{origin}\n"))]);
            assert!(ensure_clone(&shell, dir.path(), "o/r").is_err(), "{origin}");
        }
    }

    #[test]
    fn an_origin_error_never_shows_credentials_in_the_url() {
        for origin in
            ["https://x-access-token:ghs_SECRET@github.com/o/other.git", "ssh://deploy:ghs_SECRET@github.com/o/other.git", "git@github.com:o/other.git"]
        {
            let (dir, _) = with_main();
            let shell = Recorder::new(vec![Recorder::ok(&format!("{origin}\n"))]);
            let err = ensure_clone(&shell, dir.path(), "o/r").unwrap_err();
            assert!(err.contains("o/r") && err.contains("o/other"), "{err}");
            for secret in ["ghs_SECRET", "x-access-token", "deploy", "@"] {
                assert!(!err.contains(secret), "{secret} in {err}");
            }
        }
    }

    #[test]
    fn a_main_folder_that_is_not_a_checkout_is_refused_and_untouched() {
        let (dir, main) = with_main();
        let shell = Recorder::new(vec![fail("fatal: not a git repository\nmore")]);
        let err = ensure_clone(&shell, dir.path(), "o/r").unwrap_err();
        assert!(err.contains("not a git checkout") && err.contains("not a git repository") && !err.contains("more"), "{err}");
        assert!(main.is_dir());
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    #[test]
    fn a_failed_clone_or_fetch_is_an_error_with_only_the_first_line_of_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let shell = Recorder::new(vec![fail("fatal: auth failed for https://x:ghs_SECRET@github.com/o/r\nSECOND ghs_LINE")]);
        let err = ensure_clone(&shell, dir.path(), "o/r").unwrap_err();
        assert!(err.contains("clone") && err.contains("auth failed") && !err.contains("SECOND"), "{err}");

        let (dir, main) = with_main();
        let shell = Recorder::new(vec![Recorder::ok("git@github.com:o/r.git"), Recorder::ok(&format!("{}\n", main.display())), fail("fatal: boom\nSECOND")]);
        let err = ensure_clone(&shell, dir.path(), "o/r").unwrap_err();
        assert!(err.contains("fetch") && err.contains("boom") && !err.contains("SECOND"), "{err}");
    }

    #[test]
    fn an_invalid_repo_name_never_reaches_git() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "r", "../x", "o/..", "o/r/s", "-o/r x"] {
            let shell = Recorder::new(vec![]);
            assert!(ensure_clone(&shell, dir.path(), bad).is_err(), "{bad}");
            assert!(shell.calls.borrow().is_empty());
        }
    }

    #[test]
    fn credentials_in_a_url_of_gits_error_are_dropped() {
        for (line, shown) in [
            ("fatal: unable to access 'https://x:ghs_SECRET@github.com/o/r.git/'", "fatal: unable to access 'https://github.com/o/r.git/'"),
            ("fatal: bad ssh://deploy:ghs_SECRET@github.com/o/r", "fatal: bad ssh://github.com/o/r"),
            ("fatal: cannot reach x-access-token:ghs_SECRET@github.com/o/r", "fatal: cannot reach github.com/o/r"),
            ("fatal: git@github.com:o/r.git denied", "fatal: git@github.com:o/r.git denied"),
        ] {
            let got = first_line(&fail(line));
            assert_eq!(got, shown);
            assert!(!got.contains("ghs_SECRET"));
        }
    }

    fn args_with(dir: &Path, toml: &str) -> LoopArgs {
        let config = dir.join("kiln.toml");
        std::fs::write(&config, toml).unwrap();
        LoopArgs { config, root: dir.join("root") }
    }

    fn two_repos(dir: &Path) -> LoopArgs {
        let ws = dir.join("ws");
        args_with(
            dir,
            &format!(
                "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/a\"\n[[products.repos]]\nrepo = \"o/b\"\n",
                ws.display()
            ),
        )
    }

    fn one_repo(dir: &Path) -> LoopArgs {
        let ws = dir.join("ws");
        args_with(dir, &format!("[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/a\"\n", ws.display()))
    }

    /// The factory folder of `repo` under `dir`, which `factory_line` names.
    fn factory_dir_of(dir: &Path, repo: &str) -> PathBuf {
        dir.join("factory").join(repo.replace('/', "-"))
    }

    fn factory_line(dir: &Path, repo: &str) -> String {
        format!("factory_dir = \"{}\"\n", factory_dir_of(dir, repo).display())
    }

    /// A factory configuration whose `worktrees` is as given, in the factory folder of `repo`.
    fn factory_at(dir: &Path, repo: &str, worktrees: &str) {
        let folder = factory_dir_of(dir, repo);
        std::fs::create_dir_all(&folder).unwrap();
        let factory = serde_json::json!({
            "linear": {"team": "A", "intake": "Todo", "fallback": ["Triage", "Backlog"], "proposed": "Proposed",
                "states": {"working": "In Progress", "review": "In Review", "done": "Done"},
                "labels": {"feasible": "f", "needsReview": "nr", "needsSetup": "ns", "deployFailed": "df", "blocked": "b"}},
            "github": {"repo": repo, "base": "main", "evidenceBranch": "factory-evidence"},
            "worktrees": worktrees,
            "caps": {"inFlight": 5, "awaitingApproval": 5},
            "rounds": {"red": 3, "green": 3, "review": 3, "evidence": 3, "accept": 3}
        });
        std::fs::write(folder.join("config.json"), factory.to_string()).unwrap();
    }

    /// A kiln.toml that loads, with `rest` after its common keys.
    fn loadable(dir: &Path, rest: &str) -> LoopArgs {
        use std::os::unix::fs::PermissionsExt;
        let token = dir.join("token");
        std::fs::write(&token, "made-up-token").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        args_with(dir, &format!("allowed_authors = [\"someone\"]\ndb_path = \"/var/t.db\"\ntracker_token_file = \"{}\"\n{rest}", token.display()))
    }

    #[test]
    fn the_worktree_folders_are_where_each_paired_clones_own_configuration_puts_them() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let args = loadable(
            dir.path(),
            &format!(
                "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/a\"\n{}[[products.repos]]\nrepo = \"o/b\"\n{}",
                ws.display(),
                factory_line(dir.path(), "o/a"),
                factory_line(dir.path(), "o/b")
            ),
        );
        std::fs::create_dir_all(ws.join("o/a/main")).unwrap();
        std::fs::create_dir_all(ws.join("o/b/main")).unwrap();
        factory_at(dir.path(), "o/a", "../worktrees");
        // This clone keeps its worktrees in `wt`, not in the `worktrees` folder beside its main checkout.
        factory_at(dir.path(), "o/b", "../wt");
        let folders = worktree_folders(&args.config, &args.root).unwrap();
        let resolved = |p: PathBuf| std::fs::canonicalize(p.parent().unwrap()).unwrap().join(p.file_name().unwrap());
        assert_eq!(folders.into_iter().map(resolved).collect::<Vec<_>>(), [resolved(ws.join("o/a/worktrees")), resolved(ws.join("o/b/wt"))]);
        // A paired repository that is not cloned, or whose configuration does not load, names no folder at all.
        std::fs::remove_dir_all(ws.join("o/b/main")).unwrap();
        let err = worktree_folders(&args.config, &args.root).unwrap_err();
        assert!(err.contains("o/b"), "{err}");
    }

    #[test]
    fn the_role_sweep_keeps_a_live_item_in_a_clones_own_worktrees_folder() {
        use crate::sandbox::db::{Db, DbLimits, role_name};
        use crate::sandbox::{CommandRunner, ExecOutput, SandboxError};
        use crate::shared::source::SecretString;
        use std::cell::RefCell;

        /// Lists the roles first, then answers every drop.
        struct Postgres {
            roles: String,
            stdins: RefCell<Vec<String>>,
        }
        impl CommandRunner for &Postgres {
            fn run(&self, _: &str, _: &[String], stdin: Option<&str>, _: Duration) -> Result<ExecOutput, SandboxError> {
                let first = self.stdins.borrow().is_empty();
                self.stdins.borrow_mut().push(stdin.unwrap_or_default().to_string());
                Ok(ExecOutput { status: 0, stdout: if first { self.roles.clone() } else { String::new() }, stderr: String::new() })
            }
        }
        let hex = |role: &str| format!("{}\n", role.bytes().map(|b| format!("{b:02x}")).collect::<String>());

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let args = loadable(
            dir.path(),
            &format!(
                "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/b\"\n{}",
                ws.display(),
                factory_line(dir.path(), "o/b")
            ),
        );
        std::fs::create_dir_all(ws.join("o/b/main")).unwrap();
        factory_at(dir.path(), "o/b", "../wt");
        // The `worktrees` folder the clone was made with is there, and empty; the live item is in `wt`.
        std::fs::create_dir_all(ws.join("o/b/worktrees")).unwrap();
        std::fs::create_dir_all(ws.join("o/b/wt/wi-30")).unwrap();
        std::fs::create_dir_all(ws.join("o/b/wt/clm-30")).unwrap();
        let (live, stale) = (role_name("CLM-30").unwrap(), role_name("CLM-31").unwrap());
        let postgres = Postgres { roles: format!("{}{}", hex(&live), hex(&stale)), stdins: RefCell::default() };
        let db = Db::new(&postgres, SecretString::new("made-up-db-secret".into()), DbLimits::new(20, 600).unwrap());
        let swept = crate::sandbox::stale::sweep_roles(&db, || worktree_folders(&args.config, &args.root));
        assert_eq!(swept.removed, std::slice::from_ref(&stale), "{:?}", swept.problems);
        assert!(postgres.stdins.borrow().iter().all(|sql| !sql.contains(&live)), "the live item's role is never dropped");
    }

    #[test]
    fn without_a_workspace_the_worktree_folder_is_the_roots_own() {
        let dir = tempfile::tempdir().unwrap();
        let rest = format!("{}[[projects]]\nname = \"p\"\ntracker_project_id = \"p1\"\nteam = \"T\"\n", factory_line(dir.path(), "o/a"));
        let args = loadable(dir.path(), &rest);
        std::fs::create_dir_all(&args.root).unwrap();
        factory_at(dir.path(), "o/a", "../own-worktrees");
        let folders = worktree_folders(&args.config, &args.root).unwrap();
        assert_eq!(folders.len(), 1);
        assert!(folders[0].ends_with("own-worktrees"), "{folders:?}");
        // A configuration that cannot be read names no folder.
        assert!(worktree_folders(&dir.path().join("missing.toml"), &args.root).is_err());
    }

    #[test]
    fn root_for_without_a_workspace_is_the_root_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let args = args_with(dir.path(), "allowed_authors = []\n");
        let shell = Recorder::new(vec![]);
        let mut err = Vec::new();
        assert_eq!(root_for(&args.config, &args.root, None, &shell, &mut err), Ok(args.root.clone()));
        assert!(shell.calls.borrow().is_empty() && err.is_empty());
    }

    #[test]
    fn root_for_with_a_repo_flag_and_no_workspace_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let args = args_with(dir.path(), "allowed_authors = []\n");
        let shell = Recorder::new(vec![]);
        let got = root_for(&args.config, &args.root, Some("o/r"), &shell, &mut Vec::new());
        assert_eq!(got, Err("--repo needs [workspace]".to_string()));
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn root_for_the_only_repo_needs_no_flag() {
        let dir = tempfile::tempdir().unwrap();
        let args = one_repo(dir.path());
        let shell = Recorder::new(vec![Recorder::ok("")]);
        let got = root_for(&args.config, &args.root, None, &shell, &mut Vec::new());
        assert_eq!(got, Ok(dir.path().join("ws/o/a/main")));
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    #[test]
    fn root_for_several_repos_wants_the_flag_and_names_them() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![]);
        let got = root_for(&args.config, &args.root, None, &shell, &mut Vec::new());
        assert_eq!(got, Err("name the repository with --repo (one of: o/a, o/b)".to_string()));
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn root_for_an_unknown_repo_lists_the_known_ones_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![]);
        let got = root_for(&args.config, &args.root, Some("o/zzz"), &shell, &mut Vec::new()).unwrap_err();
        assert!(got.contains("o/zzz") && got.contains("o/a, o/b"), "{got}");
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn root_for_a_named_repo_is_its_clone_whatever_the_case() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![Recorder::ok("")]);
        let got = root_for(&args.config, &args.root, Some("O/B"), &shell, &mut Vec::new());
        assert_eq!(got, Ok(dir.path().join("ws/o/b/main")));
        assert!(strs(&shell.calls.borrow()[0]).join(" ").contains("o/b/main"));
    }

    #[test]
    fn root_for_checks_the_name_before_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let args = args_with(dir.path(), "allowed_authors = []\n");
        let shell = Recorder::new(vec![]);
        let got = root_for(&args.config, &args.root, Some("../etc"), &shell, &mut Vec::new()).unwrap_err();
        assert!(got.contains("not a repository name"), "{got}");
    }

    #[test]
    fn root_for_says_a_clone_problem_on_err() {
        let dir = tempfile::tempdir().unwrap();
        let args = one_repo(dir.path());
        let shell = Recorder::new(vec![fail("fatal: no such repository")]);
        let mut err = Vec::new();
        let got = root_for(&args.config, &args.root, None, &shell, &mut err).unwrap_err();
        assert!(got.contains("o/a"), "{got}");
        assert!(String::from_utf8(err).unwrap().contains("no such repository"));
    }

    #[test]
    fn without_a_workspace_the_args_pass_through_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let args = args_with(dir.path(), "allowed_authors = []\n");
        let shell = Recorder::new(vec![]);
        let mut err = Vec::new();
        let got = roots(&args, &shell, &mut err).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((&got[0].config, &got[0].root), (&args.config, &args.root));
        assert!(shell.calls.borrow().is_empty() && err.is_empty());
    }

    #[test]
    fn each_repo_gets_its_own_root() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let mut err = Vec::new();
        let mut seen = Vec::new();
        let out = each(&args, &shell, &mut err, &mut |a, _| {
            seen.push(a.root.clone());
            LoopOutcome::Ok { changed: true }
        });
        let ws = dir.path().join("ws");
        assert_eq!(seen, [ws.join("o/a/main"), ws.join("o/b/main")], "one product with two repos: a call per repo");
        assert_eq!(shell.calls.borrow().len(), 2);
        assert_eq!(out, LoopOutcome::Ok { changed: true });
    }

    #[test]
    fn a_repo_that_cannot_be_cloned_is_skipped_and_said_on_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![fail("fatal: no such repository"), Recorder::ok("")]);
        let mut err = Vec::new();
        let mut seen = Vec::new();
        each(&args, &shell, &mut err, &mut |a, _| {
            seen.push(a.root.clone());
            LoopOutcome::Ok { changed: false }
        });
        assert_eq!(seen, [dir.path().join("ws/o/b/main")]);
        let said = String::from_utf8(err).unwrap();
        assert!(said.contains("o/a") && said.contains("no such repository"), "{said}");
        assert_eq!(said.lines().count(), 1);
    }

    #[test]
    fn the_repositories_left_out_are_named_with_their_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![fail("fatal: no such repository"), Recorder::ok("")]);
        let (found, skipped) = roots_and_skips(&args, &shell, &mut Vec::new()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].0 == "o/a" && skipped[0].1.contains("no such repository"), "{skipped:?}");
    }

    #[test]
    fn a_broken_configuration_reports_every_problem_as_it_does_without_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        // `root` has no factory folder to read and the second product has no repos.
        let args = args_with(
            dir.path(),
            &format!(
                "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"A\"\nteam = \"A\"\n[[products.repos]]\nrepo = \"o/a\"\n[[products]]\nname = \"B\"\nteam = \"B\"\n",
                dir.path().join("ws").display()
            ),
        );
        let full = crate::config::load(&args.root, &args.config).unwrap_err().join("\n");
        assert!(full.contains("factory_dir") && full.contains("products[2] has no [[products.repos]]"), "{full}");
        let shell = Recorder::new(vec![]);
        assert_eq!(roots(&args, &shell, &mut Vec::new()).unwrap_err(), full);
        assert_eq!(root_for(&args.config, &args.root, None, &shell, &mut Vec::new()).unwrap_err(), full);
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn all_repos_failing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![fail("fatal: x"), fail("fatal: y")]);
        let mut err = Vec::new();
        assert!(roots(&args, &shell, &mut err).is_err());
        let shell = Recorder::new(vec![fail("fatal: x"), fail("fatal: y")]);
        let out = each(&args, &shell, &mut err, &mut |_, _| panic!("no repository to run"));
        assert!(matches!(out, LoopOutcome::Refused(_)), "{out:?}");
    }

    #[test]
    fn each_says_why_a_repo_refused_when_another_ran() {
        let dir = tempfile::tempdir().unwrap();
        let args = two_repos(dir.path());
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let mut err = Vec::new();
        let mut n = 0;
        let out = each(&args, &shell, &mut err, &mut |_, _| {
            n += 1;
            if n == 1 { LoopOutcome::Refused("not owned".into()) } else { LoopOutcome::Ok { changed: false } }
        });
        assert_eq!(out, LoopOutcome::Ok { changed: false });
        assert!(String::from_utf8(err).unwrap().contains("not owned"));
    }

    #[test]
    fn combine_follows_the_precedence_and_ors_changed() {
        use LoopOutcome::*;
        let refused = |m: &str| Refused(m.to_string());
        assert_eq!(combine(vec![]), refused("no repository to run"));
        assert_eq!(combine(vec![refused("a"), refused("b")]), refused("a"));
        assert_eq!(combine(vec![refused("a"), Ok { changed: false }]), Ok { changed: false });
        assert_eq!(combine(vec![Ok { changed: false }, Ok { changed: true }]), Ok { changed: true });
        assert_eq!(combine(vec![Ok { changed: true }, LockBusy]), LockBusy);
        assert_eq!(combine(vec![LockBusy, Ok { changed: true }, Errors { changed: false }]), Errors { changed: true });
        assert_eq!(combine(vec![Errors { changed: false }, LockBusy, refused("x")]), Errors { changed: false });
        assert_eq!(combine(vec![LockBusy]), LockBusy);
    }
}
