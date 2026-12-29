//! The repository a station's sandbox clones. It is a disposable clone that the coordinator owns (`runner.source_repo`, or
//! with a `[workspace]` the repository's own `source` folder),
//! never the person's checkout: `refresh` only ever touches the path it is given.

use std::path::Path;
use std::time::Duration;

use crate::sandbox::CommandRunner;

const CLONE_TIMEOUT: Duration = Duration::from_secs(600);
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Brings the clone at `path` up to date with `remote` and returns the commit `origin/main` is at. A missing clone is
/// made with `git clone`; an existing one is fetched. No shell is used, and `remote` may not look like an option.
pub fn refresh(path: &Path, remote: &str, runner: &dyn CommandRunner) -> Result<String, String> {
    // Config refuses an address with credentials, but an error must never repeat one: show only host and path.
    let shown = host_and_path(remote);
    refresh_inner(path, remote, runner).map_err(|error| if remote.is_empty() { error } else { error.replace(remote, &shown) })
}

/// An address without its scheme and user information: `https://user:tok@host/o/r.git` and `git@host:o/r.git` both
/// give the host and the path.
fn host_and_path(remote: &str) -> String {
    let rest = remote.split_once("://").map_or(remote, |(_, rest)| rest);
    let (authority, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    // The user information ends at the last `@` of the authority; an scp-like address has it before its `:path`.
    match authority.rfind('@') {
        Some(at) => format!("{}{tail}", &authority[at + 1..]),
        None => rest.to_string(),
    }
}

fn refresh_inner(path: &Path, remote: &str, runner: &dyn CommandRunner) -> Result<String, String> {
    // `--` guards `git clone`, but a remote that looks like an option is refused outright; `ext::` and its kin run a
    // command as a transport.
    if remote.is_empty() || remote.starts_with('-') || remote.contains("::") {
        return Err(format!("the remote {remote:?} is not a repository address"));
    }
    let shown = path.to_string_lossy().to_string();
    if path.join(".git").is_dir() {
        // Never reuse a repository that is not this remote's. The address as the clone stores it: `remote get-url` answers
        // it with the host's `insteadOf` rewrites applied.
        let origin = git(runner, &["-C", &shown, "config", "--get", "remote.origin.url"], GIT_TIMEOUT).map_err(|error| {
            // `git config --get` says nothing when there is no value, and passes over a repository it does not trust:
            // `rev-parse` names what is wrong with the repository itself.
            match git(runner, &["-C", &shown, "rev-parse", "--git-dir"], GIT_TIMEOUT) {
                Ok(_) => format!("{shown} has no origin address that can be read ({error})"),
                Err(why) => format!("{shown} cannot be used: {why}"),
            }
        })?;
        if origin.trim() != remote {
            return Err(format!("{shown} is a clone of another repository, not {remote} (it is {})", host_and_path(origin.trim())));
        }
        git(runner, &["-C", &shown, "fetch", "--prune", "origin"], GIT_TIMEOUT)?;
    } else {
        git(runner, &["clone", "--", remote, &shown], CLONE_TIMEOUT)?;
    }
    let tip = commit(&git(runner, &["-C", &shown, "rev-parse", "--verify", "refs/remotes/origin/main^{commit}"], GIT_TIMEOUT)?)?;
    // Make the clone deterministic: whatever branch or edits it held, its files are now `origin/main`'s. The clone is
    // disposable and owned by the coordinator, so `--force` loses nothing that matters. A sandbox's clone
    // takes HEAD, which is now this commit.
    git(runner, &["-C", &shown, "checkout", "--detach", "--force", "refs/remotes/origin/main", "--"], GIT_TIMEOUT)?;
    let head = commit(&git(runner, &["-C", &shown, "rev-parse", "--verify", "HEAD^{commit}"], GIT_TIMEOUT)?)?;
    if head != tip {
        return Err(format!("HEAD is {head} after the checkout, not origin/main at {tip}"));
    }
    Ok(tip)
}

/// A commit id (40 or 64 hex characters) from `git rev-parse` output.
fn commit(output: &str) -> Result<String, String> {
    let sha = output.trim();
    if (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha.to_string())
    } else {
        Err(format!("not a commit id: {sha:?}"))
    }
}

/// Runs `git` with an argument vector and returns its stdout; a failure names the verb, the status and the first
/// line of stderr and, where it is another, the first `fatal:` or `error:` line.
fn git(runner: &dyn CommandRunner, args: &[&str], timeout: Duration) -> Result<String, String> {
    let verb = args.iter().find(|a| matches!(**a, "clone" | "fetch" | "rev-parse" | "checkout" | "config")).copied().unwrap_or("git");
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let output = runner.run_interruptible("git", &args, None, timeout).map_err(|e| format!("git {verb} did not finish: {e:?}"))?;
    if output.status != 0 {
        // The first line, past a clone's "Cloning into", which only says that it began; and git's own verdict where it
        // is another line: ssh says why before it.
        let mut lines = output.stderr.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("Cloning into"));
        let mut line = lines.next().unwrap_or("").to_string();
        let verdict = |l: &str| l.starts_with("fatal:") || l.starts_with("error:");
        if !verdict(&line)
            && let Some(more) = lines.find(|l| verdict(l))
        {
            line = format!("{line} {more}");
        }
        return Err(format!("git {verb} exited {}: {line}", output.status));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{ExecOutput, SandboxError};
    use std::cell::RefCell;

    const REMOTE: &str = "https://example.com/o/r.git";
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Records every call; every answer is success, and `rev-parse` answers a commit.
    struct Fake {
        calls: RefCell<Vec<(String, Vec<String>)>>,
        fail_with: Option<ExecOutput>,
        /// What the clone's stored origin address is.
        origin: String,
        /// What `git rev-parse HEAD` answers after the checkout.
        head: String,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { calls: RefCell::default(), fail_with: None, origin: REMOTE.to_string(), head: SHA.to_string() }
        }
    }

    impl CommandRunner for Fake {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            assert!(stdin.is_none());
            self.calls.borrow_mut().push((program.to_string(), args.to_vec()));
            if let Some(failure) = &self.fail_with {
                return Ok(failure.clone());
            }
            let stdout = if args.iter().any(|a| a == "HEAD^{commit}") {
                format!("{}\n", self.head)
            } else if args.iter().any(|a| a == "rev-parse") {
                format!("{SHA}\n")
            } else if args.iter().any(|a| a == "config") {
                format!("{}\n", self.origin)
            } else {
                String::new()
            };
            Ok(ExecOutput { status: 0, stdout, stderr: String::new() })
        }
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn source_repo_refresh_clones_then_fetches_and_never_touches_another_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        let shown = path.to_string_lossy().to_string();
        let fake = Fake::new();

        // Missing: a clone, into exactly this path.
        assert_eq!(refresh(&path, "https://example.com/o/r.git", &fake).unwrap(), SHA);
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], ("git".to_string(), strings(&["clone", "--", "https://example.com/o/r.git", &shown])));
        assert_eq!(calls[2], ("git".to_string(), strings(&["-C", &shown, "checkout", "--detach", "--force", "refs/remotes/origin/main", "--"])));
        assert_eq!(calls[3], ("git".to_string(), strings(&["-C", &shown, "rev-parse", "--verify", "HEAD^{commit}"])));
        drop(calls);

        // Present: a fetch, with git run inside this path only.
        std::fs::create_dir_all(path.join(".git")).unwrap();
        let fake = Fake::new();
        assert_eq!(refresh(&path, "https://example.com/o/r.git", &fake).unwrap(), SHA);
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], ("git".to_string(), strings(&["-C", &shown, "config", "--get", "remote.origin.url"])));
        assert_eq!(calls[1], ("git".to_string(), strings(&["-C", &shown, "fetch", "--prune", "origin"])));
        assert_eq!(calls[2], ("git".to_string(), strings(&["-C", &shown, "rev-parse", "--verify", "refs/remotes/origin/main^{commit}"])));
        assert_eq!(calls[3].1[2..], strings(&["checkout", "--detach", "--force", "refs/remotes/origin/main", "--"])[..]);
        assert_eq!(calls[4].1[2..], strings(&["rev-parse", "--verify", "HEAD^{commit}"])[..]);
        // Every path in every call is this one.
        for (program, args) in calls.iter() {
            assert_eq!(program, "git");
            for arg in args.iter().filter(|a| a.starts_with('/')) {
                assert!(Path::new(arg).starts_with(&path), "{arg} is outside {shown}");
            }
        }
    }

    #[test]
    fn an_option_like_or_transport_remote_is_refused_before_any_command() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new();
        for remote in ["--upload-pack=touch /tmp/x", "-oProxy", "", "ext::sh -c id"] {
            assert!(refresh(&dir.path().join("repo"), remote, &fake).is_err(), "{remote:?}");
        }
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn a_failing_git_command_is_an_error_and_a_non_commit_answer_is_too() {
        let dir = tempfile::tempdir().unwrap();
        let failing = Fake { fail_with: Some(ExecOutput { status: 128, stdout: String::new(), stderr: "fatal: no\nmore".into() }), ..Fake::new() };
        let error = refresh(&dir.path().join("repo"), "https://example.com/o/r.git", &failing).unwrap_err();
        assert!(error.contains("git clone") && error.contains("128") && error.contains("fatal: no"), "{error}");

        let odd = Fake { fail_with: Some(ExecOutput { status: 0, stdout: "not a sha\n".into(), stderr: String::new() }), ..Fake::new() };
        assert!(refresh(&dir.path().join("repo"), "https://example.com/o/r.git", &odd).is_err());
    }

    #[test]
    fn an_error_shows_the_remote_as_host_and_path_only() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "https://user:s3cr3t-tok@example.com/o/r.git";
        // A failing git whose own message quotes the address.
        let failing = Fake {
            fail_with: Some(ExecOutput { status: 128, stdout: String::new(), stderr: format!("fatal: unable to access '{secret}/': timed out") }),
            ..Fake::new()
        };
        let error = refresh(&dir.path().join("repo"), secret, &failing).unwrap_err();
        assert!(!error.contains("s3cr3t-tok") && !error.contains("user:"), "{error}");
        assert!(error.contains("example.com/o/r.git"), "{error}");
        // An existing clone of another repository: neither side's credentials are repeated.
        let path = dir.path().join("clone");
        std::fs::create_dir_all(path.join(".git")).unwrap();
        let other = Fake { origin: "https://bob:hunter2@example.com/x/y.git".into(), ..Fake::new() };
        let error = refresh(&path, secret, &other).unwrap_err();
        assert!(!error.contains("s3cr3t-tok") && !error.contains("hunter2") && !error.contains("bob"), "{error}");
        assert!(error.contains("example.com/x/y.git"), "{error}");
        // scp-like addresses lose their user name too; a bad address is refused without echoing credentials.
        assert_eq!(host_and_path("git@github.com:o/r.git"), "github.com:o/r.git");
        assert_eq!(host_and_path("https://example.com/o/r.git"), "example.com/o/r.git");
        let bad = refresh(&dir.path().join("repo"), "--upload-pack=https://u:p@h/x", &Fake::new()).unwrap_err();
        assert!(!bad.contains("u:p"), "{bad}");
    }

    #[test]
    fn a_clone_of_another_repository_is_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        std::fs::create_dir_all(path.join(".git")).unwrap();
        let fake = Fake { origin: "https://example.com/other/repo.git".into(), ..Fake::new() };
        let error = refresh(&path, REMOTE, &fake).unwrap_err();
        assert!(error.contains("another repository"), "{error}");
        // Nothing past the check ran: no fetch, no checkout.
        assert_eq!(fake.calls.borrow().len(), 1);
    }

    #[test]
    fn a_head_that_is_not_origin_main_after_the_checkout_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake { head: "f".repeat(40), ..Fake::new() };
        let error = refresh(&dir.path().join("repo"), REMOTE, &fake).unwrap_err();
        assert!(error.contains("HEAD is"), "{error}");
    }

    #[test]
    fn a_host_that_rewrites_addresses_still_refreshes_its_clone() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, path) = (dir.path().join("origin"), dir.path().join("clone"));
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let remote = origin.to_str().unwrap();
        run(&["init", "-q", "-b", "main", remote]);
        run(&["-C", remote, "commit", "-q", "--allow-empty", "-m", "one"]);
        let first = refresh(&path, remote, &crate::sandbox::Process).unwrap();
        // `insteadOf`, as a host that prefers SSH has it: `git remote get-url` then answers the rewritten address.
        let rewritten = format!("url.{}/./origin.insteadOf", dir.path().display());
        run(&["-C", path.to_str().unwrap(), "config", &rewritten, remote]);
        assert_eq!(refresh(&path, remote, &crate::sandbox::Process).unwrap(), first);
    }

    #[test]
    fn a_failed_command_names_the_reason_and_not_the_progress_line() {
        let dir = tempfile::tempdir().unwrap();
        let stderr = "Cloning into '/x'...\nfatal: unable to access 'https://example.com/o/r.git/': denied\n";
        let failing = Fake { fail_with: Some(ExecOutput { status: 128, stdout: String::new(), stderr: stderr.into() }), ..Fake::new() };
        let error = refresh(&dir.path().join("repo"), "https://example.com/o/r.git", &failing).unwrap_err();
        assert!(error.contains("fatal: unable to access") && !error.contains("Cloning into"), "{error}");
    }

    #[test]
    fn a_clone_with_no_origin_is_named_as_such() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clone");
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&path).status().unwrap().success());
        let error = refresh(&path, "https://example.com/o/r.git", &crate::sandbox::Process).unwrap_err();
        assert!(error.contains("has no origin") && error.contains(path.to_str().unwrap()), "{error}");
    }

    #[test]
    fn a_failed_fetch_over_ssh_keeps_the_line_that_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let stderr = "git@example.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n";
        let failing = Fake { fail_with: Some(ExecOutput { status: 128, stdout: String::new(), stderr: stderr.into() }), ..Fake::new() };
        let error = refresh(&dir.path().join("repo"), REMOTE, &failing).unwrap_err();
        assert!(error.contains("Permission denied") && error.contains("Could not read"), "{error}");
    }

    /// `git config` passes over a repository it does not trust without a word; `rev-parse` says why.
    struct Untrusted;

    impl CommandRunner for Untrusted {
        fn run(&self, _: &str, args: &[String], _: Option<&str>, _: Duration) -> Result<ExecOutput, SandboxError> {
            let silent = args.iter().any(|a| a == "config");
            let stderr = if silent { String::new() } else { "fatal: detected dubious ownership\n".to_string() };
            Ok(ExecOutput { status: if silent { 1 } else { 128 }, stdout: String::new(), stderr })
        }
    }

    #[test]
    fn a_clone_git_does_not_trust_is_reported_with_gits_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clone");
        std::fs::create_dir_all(path.join(".git")).unwrap();
        let error = refresh(&path, REMOTE, &Untrusted).unwrap_err();
        assert!(error.contains("dubious ownership") && !error.contains("has no origin"), "{error}");
    }
}
