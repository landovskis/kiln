//! `batch.py` and `factory.py token` as commands (the runbook's steps 3.3, 3.4, 4.1). They are
//! run from `<M>/.claude/factory`, never from the integration worktree, whose files come from the
//! PRs; the worktree is only `--repo`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::claude::redact;
use kiln_core::gates::{ConflictOutcome, Level, LevelOutcome, parse_conflicts, parse_level};

use crate::shared::shell::{Cmd, CmdOut, Shell};

const BATCH_TIMEOUT: Duration = Duration::from_secs(300);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(60);

/// A credential. No `Debug` or `Display`: the one way out is `expose`.
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
impl Secret {
    pub fn for_test(value: &str) -> Secret {
        Secret(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged(String),
    Conflicts(Vec<String>),
    Refused(String),
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BumpOutcome {
    Version(String),
    Unreadable(String),
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Output of `batch.py merge` and its exit status.
pub fn parse_merge(stdout: &str, exit: i32) -> MergeOutcome {
    let trimmed = stdout.trim();
    let unreadable = || MergeOutcome::Unreadable(format!("exit {exit}: {trimmed}"));
    if stdout.contains("Traceback") {
        return unreadable();
    }
    match exit {
        0 => match trimmed.strip_prefix("merged ") {
            Some(sha) if is_sha(sha.trim()) => MergeOutcome::Merged(sha.trim().to_string()),
            _ => unreadable(),
        },
        1 => {
            let paths: Vec<String> = stdout
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            if paths.is_empty()
                || paths
                    .iter()
                    .any(|p| p.starts_with("merged ") || p.starts_with("REFUSED"))
            {
                unreadable()
            } else {
                MergeOutcome::Conflicts(paths)
            }
        }
        2 => match trimmed.strip_prefix("REFUSED ") {
            Some(why) => MergeOutcome::Refused(why.to_string()),
            None => unreadable(),
        },
        _ => unreadable(),
    }
}

/// Output of `batch.py bump` and its exit status: the version, or `Unreadable` (the runbook STOPs).
pub fn parse_bump(stdout: &str, exit: i32) -> BumpOutcome {
    let trimmed = stdout.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    let version = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if exit == 0 && version && !stdout.contains("Traceback") {
        BumpOutcome::Version(trimmed.to_string())
    } else {
        BumpOutcome::Unreadable(format!("exit {exit}: {trimmed}"))
    }
}

/// Whether a refusal's reason is about the whole checkout (the runbook STOPs) and not one PR.
pub fn refusal_is_whole_checkout(why: &str) -> bool {
    const WHOLE: [&str; 10] = [
        "uncommitted changes",
        "not a git repository",
        "Permission denied",
        "No space left",
        "git commit-tree fails",
        "git merge fails",
        "git write-tree fails",
        "git read-tree fails",
        "git update-index fails",
        "git hash-object fails",
    ];
    WHOLE.iter().any(|needle| why.contains(needle))
}

pub fn level_word(level: Level) -> &'static str {
    match level {
        Level::Patch => "patch",
        Level::Minor => "minor",
        Level::Major => "major",
        Level::None => "none",
    }
}

/// Where the redacted standard error of a command starts in an `Unreadable` message.
pub const STDERR_MARK: &str = " | stderr: ";
const STDERR_LIMIT: usize = 1500;

/// An unreadable answer with the command's standard error appended, redacted and cut short: the
/// parsers see standard output only, and a STOP should say what the command complained of.
fn with_stderr(message: String, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return message;
    }
    let shown: String = redact(stderr, &[]).chars().take(STDERR_LIMIT).collect();
    format!("{message}{STDERR_MARK}{shown}")
}

pub struct BatchPy<'a> {
    pub shell: &'a dyn Shell,
    /// `<M>/.claude/factory`
    pub factory_dir: PathBuf,
}

impl BatchPy<'_> {
    fn cmd(&self, script: &str, args: &[&str], timeout: Duration) -> Cmd {
        let script_path = self.factory_dir.join(script);
        let mut argv = vec![script_path.to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|a| a.to_string()));
        Cmd {
            program: "python3".to_string(),
            args: argv,
            cwd: Some(self.factory_dir.clone()),
            env_remove: Vec::new(),
            env: Vec::new(),
            timeout,
            secret_env: Vec::new(),
            shielded: false,
            env_only: None,
        }
    }

    fn batch(&self, args: &[&str]) -> (CmdOut, i32) {
        let out = self.shell.run(&self.cmd("batch.py", args, BATCH_TIMEOUT));
        // A timeout or a kill has no status; -1 reads as unreadable in every parser.
        let exit = out.status.unwrap_or(-1);
        (out, exit)
    }

    pub fn conflicts(&self, repo: &Path, ours: &str, theirs: &str) -> ConflictOutcome {
        let repo = repo.to_string_lossy();
        let (out, exit) = self.batch(&[
            "conflicts",
            "--repo",
            &repo,
            "--ours",
            ours,
            "--theirs",
            theirs,
        ]);
        match parse_conflicts(&out.stdout, exit) {
            ConflictOutcome::Unreadable(m) => {
                ConflictOutcome::Unreadable(with_stderr(m, &out.stderr))
            }
            other => other,
        }
    }

    pub fn level(&self, repo: &Path, base: &str, head: &str, body_file: &Path) -> LevelOutcome {
        self.level_decided(repo, base, head, body_file).0
    }

    /// `level`, with the first line `batch.py level` printed: the words that decided a hand-back
    /// (`the release level is none ...`), which a caller quotes. Empty when it printed nothing.
    pub fn level_decided(
        &self,
        repo: &Path,
        base: &str,
        head: &str,
        body_file: &Path,
    ) -> (LevelOutcome, String) {
        let (repo, body) = (repo.to_string_lossy(), body_file.to_string_lossy());
        let (out, exit) = self.batch(&[
            "level",
            "--repo",
            &repo,
            "--base",
            base,
            "--head",
            head,
            "--body-file",
            &body,
        ]);
        let first = redact(out.stdout.lines().next().unwrap_or("").trim(), &[]);
        match parse_level(&out.stdout, exit) {
            LevelOutcome::Unreadable(m) => {
                (LevelOutcome::Unreadable(with_stderr(m, &out.stderr)), first)
            }
            other => (other, first),
        }
    }

    /// `message` is one argv entry: nothing interprets it.
    pub fn merge(&self, repo: &Path, head: &str, message: &str) -> MergeOutcome {
        let repo = repo.to_string_lossy();
        let (out, exit) = self.batch(&[
            "merge",
            "--repo",
            &repo,
            "--head",
            head,
            "--message",
            message,
        ]);
        match parse_merge(&out.stdout, exit) {
            MergeOutcome::Unreadable(m) => MergeOutcome::Unreadable(with_stderr(m, &out.stderr)),
            other => other,
        }
    }

    pub fn bump(&self, repo: &Path, base: &str, levels: &[Level]) -> BumpOutcome {
        let repo = repo.to_string_lossy();
        let mut args = vec!["bump", "--repo", &repo, "--base", base];
        for level in levels {
            args.push("--level");
            args.push(level_word(*level));
        }
        let (out, exit) = self.batch(&args);
        match parse_bump(&out.stdout, exit) {
            BumpOutcome::Unreadable(m) => BumpOutcome::Unreadable(with_stderr(m, &out.stderr)),
            other => other,
        }
    }

    /// An installation token of the GitHub App (`factory.py token`). The error never holds the output's stdout.
    pub fn app_token(&self) -> Result<Secret, String> {
        let out = self
            .shell
            .run(&self.cmd("factory.py", &["token"], TOKEN_TIMEOUT));
        let token = out.stdout.trim();
        match out.status {
            Some(0) if !token.is_empty() && !token.contains(char::is_whitespace) => {
                Ok(Secret(token.to_string()))
            }
            status => Err(format!(
                "factory.py token failed (status {status:?}): {}",
                redact(out.stderr.trim(), &[token.to_string()])
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::Recorder;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn batch(shell: &Recorder) -> BatchPy<'_> {
        BatchPy {
            shell,
            factory_dir: PathBuf::from("/m/.claude/factory"),
        }
    }

    #[test]
    fn batch_py_is_run_from_the_factory_dir_not_the_worktree() {
        let shell = Recorder::new(vec![
            Recorder::ok("clean"),
            Recorder::ok("patch"),
            Recorder::ok(&format!("merged {SHA}")),
            Recorder::ok("1.2.3"),
        ]);
        let b = batch(&shell);
        let w = Path::new("/w/integration");
        b.conflicts(w, "main", SHA);
        b.level(w, "start", SHA, Path::new("/tmp/body"));
        b.merge(w, SHA, "Merge #1");
        b.bump(w, "start", &[Level::Patch, Level::None]);
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 4);
        for call in calls.iter() {
            assert_eq!(call.program, "python3");
            assert_eq!(call.cwd.as_deref(), Some(Path::new("/m/.claude/factory")));
            assert_eq!(call.args[0], "/m/.claude/factory/batch.py");
            let at = call.args.iter().position(|a| a == "--repo").unwrap();
            assert_eq!(call.args[at + 1], "/w/integration");
        }
        assert_eq!(
            calls[0].args[1..],
            [
                "conflicts",
                "--repo",
                "/w/integration",
                "--ours",
                "main",
                "--theirs",
                SHA
            ]
        );
        assert_eq!(
            calls[1].args[1..],
            [
                "level",
                "--repo",
                "/w/integration",
                "--base",
                "start",
                "--head",
                SHA,
                "--body-file",
                "/tmp/body"
            ]
        );
        assert_eq!(
            calls[3].args[1..],
            [
                "bump",
                "--repo",
                "/w/integration",
                "--base",
                "start",
                "--level",
                "patch",
                "--level",
                "none"
            ]
        );
    }

    #[test]
    fn merge_message_is_one_argument_not_shell_interpolated() {
        let shell = Recorder::new(vec![Recorder::ok(&format!("merged {SHA}"))]);
        let message = "Merge #7 (CLM-9); \"rm -rf\" $(x)";
        batch(&shell).merge(Path::new("/w"), SHA, message);
        let calls = shell.calls.borrow();
        assert_eq!(
            calls[0].args[1..],
            ["merge", "--repo", "/w", "--head", SHA, "--message", message]
        );
    }

    #[test]
    fn parse_merge_reads_the_runbook_table() {
        assert_eq!(
            parse_merge(&format!("merged {SHA}\n"), 0),
            MergeOutcome::Merged(SHA.to_string())
        );
        assert_eq!(
            parse_merge("a.rs\nb/c.rs\n", 1),
            MergeOutcome::Conflicts(vec!["a.rs".into(), "b/c.rs".into()])
        );
        assert_eq!(
            parse_merge("REFUSED git merge fails: x\n", 2),
            MergeOutcome::Refused("git merge fails: x".into())
        );
        for (out, exit) in [
            ("Traceback (most recent call last):\n", 1),
            ("Traceback\nmerged x", 0),
            ("merged nothex", 0),
            ("", 1),
            ("a.rs", 0),
            ("REFUSED x", 1),
            ("x", 2),
            ("merged ".to_string().as_str(), 3),
        ] {
            assert!(
                matches!(parse_merge(out, exit), MergeOutcome::Unreadable(_)),
                "{out:?} {exit}"
            );
        }
        assert!(matches!(
            parse_merge(&format!("merged {SHA}"), -1),
            MergeOutcome::Unreadable(_)
        ));
    }

    #[test]
    fn parse_bump_reads_a_version_only() {
        assert_eq!(
            parse_bump("0.38.0\n", 0),
            BumpOutcome::Version("0.38.0".into())
        );
        for (out, exit) in [
            ("0.38.0", 1),
            ("0.38", 0),
            ("a major release is not made by a batch", 1),
            ("REFUSED x", 2),
            ("Traceback\n1.2.3", 0),
            ("", 0),
            ("1.2.3\n1.2.4", 0),
        ] {
            assert!(
                matches!(parse_bump(out, exit), BumpOutcome::Unreadable(_)),
                "{out:?} {exit}"
            );
        }
    }

    #[test]
    fn refusal_is_whole_checkout_matches_the_runbook_list() {
        for why in [
            "uncommitted changes in /w",
            "/w is not a git repository",
            "Permission denied: x",
            "No space left on device",
            "git commit-tree fails: x",
            "git merge fails: x",
            "git write-tree fails",
            "git read-tree fails",
            "git update-index fails",
            "git hash-object fails",
        ] {
            assert!(refusal_is_whole_checkout(why), "{why}");
        }
        for why in [
            "unknown revision abc",
            "git cannot list what changed",
            "unknown release level: x",
        ] {
            assert!(!refusal_is_whole_checkout(why), "{why}");
        }
    }

    #[test]
    fn the_app_token_is_never_in_any_recorded_argv_or_debug_output() {
        let token = "ghs_TOPSECRET";
        let shell = Recorder::new(vec![
            Recorder::ok(&format!("{token}\n")),
            Recorder::ok("clean"),
        ]);
        let b = batch(&shell);
        let secret = b.app_token().unwrap();
        assert_eq!(secret.expose(), token);
        b.conflicts(Path::new("/w"), "a", "b");
        let all = format!("{:?}", shell.calls.borrow());
        assert!(!all.contains(token));
        assert_eq!(shell.calls.borrow()[0].args[1..], ["token"]);
        assert_eq!(
            shell.calls.borrow()[0].args[0],
            "/m/.claude/factory/factory.py"
        );
    }

    #[test]
    fn a_failed_token_command_is_an_error_without_the_output() {
        let failed = CmdOut {
            stdout: "ghs_LEAK".into(),
            stderr: "boom ghs_LEAK".into(),
            status: Some(1),
        };
        let shell = Recorder::new(vec![failed, Recorder::ok(""), Recorder::ok("two words")]);
        let b = batch(&shell);
        let err = b.app_token().err().unwrap();
        assert!(err.contains("boom") && !err.contains("ghs_LEAK"));
        assert!(b.app_token().is_err());
        assert!(b.app_token().is_err());
    }

    #[test]
    fn a_timed_out_batch_command_is_unreadable() {
        let shell = Recorder::new(vec![CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        }]);
        assert!(matches!(
            batch(&shell).merge(Path::new("/w"), SHA, "m"),
            MergeOutcome::Unreadable(_)
        ));
    }

    #[test]
    fn an_unreadable_answer_carries_the_redacted_stderr() {
        let out = CmdOut {
            stdout: "REFUSED x".into(),
            stderr: "boom ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n".into(),
            status: Some(7),
        };
        let shell = Recorder::new(vec![out.clone(), out.clone(), out.clone(), out]);
        let b = batch(&shell);
        let w = Path::new("/w");
        let texts = [
            match b.level(w, "s", SHA, Path::new("/b")) {
                LevelOutcome::Unreadable(m) => m,
                other => panic!("{other:?}"),
            },
            match b.merge(w, SHA, "m") {
                MergeOutcome::Unreadable(m) => m,
                other => panic!("{other:?}"),
            },
            match b.bump(w, "s", &[Level::Patch]) {
                BumpOutcome::Unreadable(m) => m,
                other => panic!("{other:?}"),
            },
            match b.conflicts(w, "a", "b") {
                ConflictOutcome::Unreadable(m) => m,
                other => panic!("{other:?}"),
            },
        ];
        for m in texts {
            assert!(
                m.starts_with("exit 7: REFUSED x") && m.contains(&format!("{STDERR_MARK}boom")),
                "{m}"
            );
            assert!(!m.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"), "{m}");
        }
    }
}
