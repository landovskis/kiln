//! GitHub, read through `gh api`. The factory acts as an App, so a factory PR
//! is one whose head is the issue's branch and whose author is a bot.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use kiln_core::claude::redact;
use kiln_core::facts::PrFacts;
use serde_json::Value;

use crate::intake::queue::{OpenPrs, TakenElsewhere};
use crate::shared::shell::{Cmd, CmdOut, Shell};
use crate::shared::source::{BranchPrs, PrSource, SourceError};

/// Runs `gh` with the arguments and gives its standard output. A trait so
/// tests can feed recorded JSON without running `gh`.
pub trait GhRunner {
    fn run(&self, args: &[String]) -> Result<String, SourceError>;

    /// Like `run`, with the standard error of a command that succeeded. A runner that cannot
    /// say gives an empty one.
    fn run_with_stderr(&self, args: &[String]) -> Result<(String, String), SourceError> {
        self.run(args).map(|stdout| (stdout, String::new()))
    }

    /// For the one command whose exit status says nothing (`gh pr checks` exits non-zero for a
    /// failing or pending check, and when there is none): its standard output and standard
    /// error, however it exited. A command that could not be run, or that failed having said
    /// nothing on either, is an error. Callers judge what the two streams say.
    fn run_lenient(&self, args: &[String]) -> Result<(String, String), SourceError> {
        self.run_with_stderr(args)
    }
}

/// Both streams of a finished command, whatever its exit status; a failure that printed nothing
/// is an error, since nothing says what it read.
pub(crate) fn read_lenient(output: std::process::Output) -> Result<(String, String), SourceError> {
    let stdout =
        String::from_utf8(output.stdout).map_err(|e| SourceError::Malformed(e.to_string()))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() && stdout.trim().is_empty() && stderr.trim().is_empty() {
        return Err(SourceError::Command(format!(
            "gh failed ({}) and said nothing",
            output.status
        )));
    }
    Ok((stdout, stderr))
}

impl<F: Fn(&[String]) -> Result<String, SourceError>> GhRunner for F {
    fn run(&self, args: &[String]) -> Result<String, SourceError> {
        self(args)
    }
}

/// The real `gh`; it inherits the `GH_TOKEN` environment the person sets up.
pub struct Gh;

/// Runs a program as `gh` and gives its standard output and error; a failure quotes the
/// standard error redacted. A function of the program so a test can use a fake one.
pub(crate) fn run_program(
    program: &std::ffi::OsStr,
    args: &[String],
) -> Result<(String, String), SourceError> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| SourceError::Command(format!("gh cannot be run: {e}")))?;
    if !output.status.success() {
        return Err(SourceError::Command(format!(
            "gh {} failed: {}",
            args.join(" "),
            redact(String::from_utf8_lossy(&output.stderr).trim(), &[])
        )));
    }
    read_lenient(output)
}

impl GhRunner for Gh {
    fn run(&self, args: &[String]) -> Result<String, SourceError> {
        run_program("gh".as_ref(), args).map(|(stdout, _)| stdout)
    }

    fn run_with_stderr(&self, args: &[String]) -> Result<(String, String), SourceError> {
        run_program("gh".as_ref(), args)
    }

    fn run_lenient(&self, args: &[String]) -> Result<(String, String), SourceError> {
        read_lenient(
            Command::new("gh")
                .args(args)
                .output()
                .map_err(|e| SourceError::Command(format!("gh cannot be run: {e}")))?,
        )
    }
}

/// How long a read of `gh` may take: a read that runs past it is a failed read, never a wait without end.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// `gh` run through a `Shell`, so that every read has a time limit (`READ_TIMEOUT`). A command that times out,
/// is interrupted or cannot be run has no exit status and is an error, like any failed read.
pub struct ShellGh<'a> {
    pub shell: &'a dyn Shell,
}

impl ShellGh<'_> {
    fn out(&self, args: &[String]) -> CmdOut {
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        self.shell.run(&Cmd::new("gh", &argv, READ_TIMEOUT))
    }

    /// The streams of a command that ran to its end, whatever its exit status.
    fn ended(&self, args: &[String]) -> Result<CmdOut, SourceError> {
        let out = self.out(args);
        if out.status.is_none() {
            let said = redact(out.stderr.trim(), &[]);
            return Err(SourceError::Command(format!(
                "gh {} timed out (after {} s), was interrupted or could not be run: {said}",
                args.join(" "),
                READ_TIMEOUT.as_secs()
            )));
        }
        Ok(out)
    }
}

impl GhRunner for ShellGh<'_> {
    fn run(&self, args: &[String]) -> Result<String, SourceError> {
        self.run_with_stderr(args).map(|(stdout, _)| stdout)
    }

    fn run_with_stderr(&self, args: &[String]) -> Result<(String, String), SourceError> {
        let out = self.ended(args)?;
        if out.status != Some(0) {
            return Err(SourceError::Command(format!(
                "gh {} failed: {}",
                args.join(" "),
                redact(out.stderr.trim(), &[])
            )));
        }
        Ok((out.stdout, out.stderr))
    }

    fn run_lenient(&self, args: &[String]) -> Result<(String, String), SourceError> {
        let out = self.ended(args)?;
        if out.status != Some(0) && out.stdout.trim().is_empty() && out.stderr.trim().is_empty() {
            return Err(SourceError::Command(format!(
                "gh failed ({:?}) and said nothing",
                out.status
            )));
        }
        Ok((out.stdout, out.stderr))
    }
}

pub struct GitHub<R: GhRunner> {
    repo: String,
    runner: R,
}

impl<R: GhRunner> GitHub<R> {
    pub fn new(repo: String, runner: R) -> GitHub<R> {
        GitHub { repo, runner }
    }

    /// The factory PRs (bot-authored) whose head is the branch, any state.
    fn factory_prs(&self, branch: &str) -> Result<Vec<Value>, SourceError> {
        let owner = self.repo.split('/').next().unwrap_or_default();
        let endpoint = format!(
            "repos/{}/pulls?head={owner}:{branch}&state=all&per_page=100",
            self.repo
        );
        let text = self.runner.run(&["api".to_string(), endpoint])?;
        let list: Value = serde_json::from_str(&text)
            .map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))?;
        let prs = list
            .as_array()
            .ok_or_else(|| SourceError::Malformed("gh did not answer with a list".to_string()))?;
        Ok(prs
            .iter()
            .filter(|pr| {
                pr.pointer("/head/ref").and_then(Value::as_str) == Some(branch)
                    && pr.pointer("/user/type").and_then(Value::as_str) == Some("Bot")
            })
            .cloned()
            .collect())
    }
}

impl<R: GhRunner> PrSource for GitHub<R> {
    /// One `gh api` call answers both: the open factory PR if there is one,
    /// else the latest by number; and whether any factory PR was merged.
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
        let mut prs = self.factory_prs(branch)?;
        let merged = prs
            .iter()
            .any(|pr| pr.get("merged_at").is_some_and(|m| !m.is_null()));
        prs.sort_by_key(|pr| {
            (
                pr.get("state").and_then(Value::as_str) == Some("open"),
                pr.get("number").and_then(Value::as_u64),
            )
        });
        let Some(pr) = prs.last() else {
            return Ok(BranchPrs { pr: None, merged });
        };
        let field = |p: &str| SourceError::Malformed(format!("a pull request has no {p}"));
        let pr = PrFacts {
            number: pr
                .get("number")
                .and_then(Value::as_u64)
                .ok_or_else(|| field("number"))?,
            open: pr.get("state").and_then(Value::as_str) == Some("open"),
            head: pr
                .pointer("/head/sha")
                .and_then(Value::as_str)
                .ok_or_else(|| field("head sha"))?
                .to_string(),
        };
        Ok(BranchPrs {
            pr: Some(pr),
            merged,
        })
    }
}

/// The most open PRs one listing reads; a listing that fills it may be cut off.
const OPEN_PR_LIMIT: usize = 200;

fn json_of(text: &str) -> Result<Value, SourceError> {
    serde_json::from_str(text)
        .map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))
}

/// Whether the branch names an issue: it holds `clm-<n>`. An integration branch is not one.
fn is_issue_branch(head: &str) -> bool {
    !head.starts_with("integration/")
        && head
            .match_indices("clm-")
            .any(|(i, _)| head[i + 4..].starts_with(|c: char| c.is_ascii_digit()))
}

impl<R: GhRunner> OpenPrs for GitHub<R> {
    /// `gh pr list` names the open PRs; the REST author type of each one on an issue's branch says whether the App opened it.
    fn open_factory_prs(&self) -> Result<u32, SourceError> {
        let args = [
            "pr",
            "list",
            "--repo",
            &self.repo,
            "--state",
            "open",
            "--limit",
            &OPEN_PR_LIMIT.to_string(),
            "--json",
            "number,headRefName,author",
        ];
        let list = json_of(&self.runner.run(&args.map(String::from))?)?;
        let prs = list
            .as_array()
            .ok_or_else(|| SourceError::Malformed("gh did not answer with a list".to_string()))?;
        if prs.len() >= OPEN_PR_LIMIT {
            return Err(SourceError::Malformed(format!(
                "{} open PRs fill the listing; some may be unread",
                prs.len()
            )));
        }
        let mut count = 0;
        for pr in prs {
            let head = pr
                .get("headRefName")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    SourceError::Malformed("a pull request has no headRefName".to_string())
                })?;
            if !is_issue_branch(head) {
                continue;
            }
            let number = pr.get("number").and_then(Value::as_u64).ok_or_else(|| {
                SourceError::Malformed("a pull request has no number".to_string())
            })?;
            let endpoint = format!("repos/{}/pulls/{number}", self.repo);
            // The jq expression is a fixed constant, never built from input.
            let author = self.runner.run(&[
                "api".to_string(),
                endpoint,
                "--jq".to_string(),
                ".user.type".to_string(),
            ])?;
            if author.trim() == "Bot" {
                count += 1;
            }
        }
        Ok(count)
    }
}

/// Whether a PR, of any author and any state, has the branch as its head.
pub trait BranchHasPr {
    fn has_pr(&self, branch: &str) -> Result<bool, SourceError>;
}

impl<R: GhRunner> BranchHasPr for GitHub<R> {
    fn has_pr(&self, branch: &str) -> Result<bool, SourceError> {
        let args = [
            "pr", "list", "--repo", &self.repo, "--head", branch, "--state", "all", "--json",
            "number",
        ];
        let list = json_of(&self.runner.run(&args.map(String::from))?)?;
        Ok(!list
            .as_array()
            .ok_or_else(|| SourceError::Malformed("gh did not answer with a list".to_string()))?
            .is_empty())
    }
}

/// The branches of `origin` that match a pattern.
pub trait Remote {
    fn heads(&self, pattern: &str) -> Result<Vec<String>, SourceError>;
}

/// The real git, run in a checkout of the repository.
pub struct OriginGit {
    dir: PathBuf,
}

impl OriginGit {
    pub fn new(dir: PathBuf) -> OriginGit {
        OriginGit { dir }
    }
}

/// The arguments of the listing; `--` keeps a pattern from Linear from being read as an option.
fn ls_remote_args(pattern: &str) -> [&str; 5] {
    ["ls-remote", "--heads", "origin", "--", pattern]
}

impl Remote for OriginGit {
    fn heads(&self, pattern: &str) -> Result<Vec<String>, SourceError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(ls_remote_args(pattern))
            .output()
            .map_err(|e| SourceError::Command(format!("git cannot be run: {e}")))?;
        if !output.status.success() {
            return Err(SourceError::Command(format!(
                "git ls-remote failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().nth(1)?.strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect())
    }
}

/// Work on an issue that someone else started: a worktree, or a branch on `origin` with a PR.
pub struct LocalWork<P: BranchHasPr, G: Remote> {
    worktrees: PathBuf,
    prs: P,
    remote: G,
}

impl<P: BranchHasPr, G: Remote> LocalWork<P, G> {
    pub fn new(worktrees: PathBuf, prs: P, remote: G) -> LocalWork<P, G> {
        LocalWork {
            worktrees,
            prs,
            remote,
        }
    }
}

impl<P: BranchHasPr, G: Remote> TakenElsewhere for LocalWork<P, G> {
    fn has_work(&self, identifier: &str, branch: &str) -> Result<bool, SourceError> {
        // A branch comes from Linear: one that git could read as an option is refused before anything runs.
        if branch.is_empty() || branch.starts_with('-') {
            return Err(SourceError::Malformed(format!(
                "{branch:?} is not a branch name"
            )));
        }
        // A missing folder is an error: it must never read as "no worktrees".
        let meta = std::fs::metadata(&self.worktrees).map_err(|e| {
            SourceError::Command(format!(
                "the worktrees folder {} cannot be read: {e}",
                self.worktrees.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(SourceError::Command(format!(
                "{} is not a folder",
                self.worktrees.display()
            )));
        }
        if identifier.is_empty() || identifier.contains(['/', '\\']) || identifier.starts_with('.')
        {
            return Err(SourceError::Malformed(format!(
                "{identifier:?} is not an issue key"
            )));
        }
        if self.worktrees.join(identifier.to_lowercase()).is_dir() {
            return Ok(true);
        }
        for head in self.remote.heads(&format!("{branch}*"))? {
            if self.prs.has_pr(&head)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failing_gh_quotes_its_stderr_redacted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("gh");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho 'HTTP 401 Bearer abcdef0123456789abcdef' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = vec!["api".to_string(), "repos/o/r".to_string()];
        for result in [
            run_program(fake.as_os_str(), &args).map(|o| o.0),
            run_program(fake.as_os_str(), &args).map(|o| o.1),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("HTTP 401") && !err.contains("abcdef0123456789abcdef"),
                "{err}"
            );
        }
    }

    fn timed_out() -> crate::shared::shell::CmdOut {
        crate::shared::shell::CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        }
    }

    #[test]
    fn a_gh_read_that_times_out_is_a_failed_read_with_the_limit_set() {
        let shell =
            crate::shared::shell::Recorder::new(vec![timed_out(), timed_out(), timed_out()]);
        let gh = ShellGh { shell: &shell };
        let args = vec!["pr".to_string(), "view".to_string(), "7".to_string()];
        assert!(gh.run(&args).unwrap_err().to_string().contains("timed out"));
        assert!(
            gh.run_with_stderr(&args)
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        assert!(
            gh.run_lenient(&args)
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert!(
            calls.iter().all(|c| c.program == "gh"
                && c.args == args
                && c.timeout == std::time::Duration::from_secs(60)),
            "{calls:?}"
        );
    }

    #[test]
    fn a_shell_gh_gives_its_output_and_quotes_a_failure_redacted() {
        let ok = |out: &str, err: &str, code: i32| crate::shared::shell::CmdOut {
            stdout: out.into(),
            stderr: err.into(),
            status: Some(code),
        };
        let shell = crate::shared::shell::Recorder::new(vec![
            ok("[1]", "", 0),
            ok("", "HTTP 401 Bearer abcdef0123456789abcdef", 1),
            ok("[{}]", "", 1),
            ok("", "no checks reported", 1),
            ok("", "", 1),
        ]);
        let gh = ShellGh { shell: &shell };
        let args = vec!["api".to_string()];
        assert_eq!(gh.run(&args).unwrap(), "[1]");
        let err = gh.run(&args).unwrap_err().to_string();
        assert!(
            err.contains("HTTP 401") && !err.contains("abcdef0123456789abcdef"),
            "{err}"
        );
        // The lenient read keeps what a failing command printed, and fails only when it printed nothing.
        assert_eq!(
            gh.run_lenient(&args).unwrap(),
            ("[{}]".to_string(), String::new())
        );
        assert_eq!(gh.run_lenient(&args).unwrap().1, "no checks reported");
        assert!(gh.run_lenient(&args).is_err());
    }

    const BRANCH: &str = "alex/clm-12-show-the-bus-stops";

    fn pr(number: u64, state: &str, user_type: &str, merged: bool, sha: &str) -> Value {
        json!({"number": number, "state": state, "user": {"type": user_type}, "head": {"ref": BRANCH, "sha": sha},
               "merged_at": if merged { json!("2026-12-01T10:00:00Z") } else { Value::Null }})
    }

    fn github(
        prs: Vec<Value>,
        asked: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) -> GitHub<impl GhRunner> {
        let text = Value::Array(prs).to_string();
        GitHub::new("o/r".into(), move |args: &[String]| {
            asked.borrow_mut().extend(args.iter().cloned());
            Ok(text.clone())
        })
    }

    #[test]
    fn a_pr_whose_author_is_not_a_bot_is_not_a_factory_pr() {
        let asked = Default::default();
        let gh = github(
            vec![pr(7, "open", "User", false, "aaa")],
            std::rc::Rc::clone(&asked),
        );
        assert_eq!(
            gh.prs_for_branch(BRANCH).unwrap(),
            BranchPrs {
                pr: None,
                merged: false
            }
        );
        assert_eq!(asked.borrow()[0], "api");
        assert_eq!(
            asked.borrow()[1],
            format!("repos/o/r/pulls?head=o:{BRANCH}&state=all&per_page=100")
        );
    }

    #[test]
    fn the_open_bot_pr_wins_and_a_merged_one_is_seen() {
        let gh = github(
            vec![
                pr(5, "closed", "Bot", true, "old"),
                pr(9, "open", "Bot", false, "new"),
                pr(11, "open", "User", false, "x"),
            ],
            Default::default(),
        );
        let answer = gh.prs_for_branch(BRANCH).unwrap();
        assert_eq!(
            answer.pr,
            Some(PrFacts {
                number: 9,
                open: true,
                head: "new".into()
            })
        );
        assert!(answer.merged);
    }

    #[test]
    fn a_closed_unmerged_pr_is_not_merged() {
        let gh = github(
            vec![pr(5, "closed", "Bot", false, "old")],
            Default::default(),
        );
        assert_eq!(
            gh.prs_for_branch(BRANCH).unwrap(),
            BranchPrs {
                pr: Some(PrFacts {
                    number: 5,
                    open: false,
                    head: "old".into()
                }),
                merged: false
            }
        );
    }

    #[test]
    fn gh_is_run_once_per_branch_for_both_answers() {
        let runs = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = std::rc::Rc::clone(&runs);
        let text = Value::Array(vec![pr(5, "closed", "Bot", true, "old")]).to_string();
        let gh = GitHub::new("o/r".into(), move |_: &[String]| {
            counted.set(counted.get() + 1);
            Ok(text.clone())
        });
        let answer = gh.prs_for_branch(BRANCH).unwrap();
        assert_eq!(
            answer,
            BranchPrs {
                pr: Some(PrFacts {
                    number: 5,
                    open: false,
                    head: "old".into()
                }),
                merged: true
            }
        );
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn a_failing_gh_is_an_error() {
        let gh = GitHub::new("o/r".into(), |_: &[String]| {
            Err(SourceError::Command("gh failed".into()))
        });
        assert!(gh.prs_for_branch(BRANCH).is_err());
    }

    fn recorded(
        answers: Vec<(&'static str, String)>,
    ) -> (impl GhRunner, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let calls: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let log = std::rc::Rc::clone(&calls);
        let runner = move |args: &[String]| {
            let line = args.join(" ");
            log.borrow_mut().push(line.clone());
            answers
                .iter()
                .find(|(needle, _)| line.contains(needle))
                .map(|(_, a)| a.clone())
                .ok_or_else(|| SourceError::Command(format!("unexpected gh call: {line}")))
        };
        (runner, calls)
    }

    #[test]
    fn open_factory_prs_counts_bot_authored_open_prs_only() {
        let list = json!([
            {"number": 1, "headRefName": "alex/clm-12-bus-stops", "author": {"login": "app", "is_bot": true}},
            {"number": 2, "headRefName": "alex/clm-13-trees", "author": {"login": "alex", "is_bot": false}},
            {"number": 3, "headRefName": "integration/2026-12-05", "author": {"login": "app", "is_bot": true}},
            {"number": 4, "headRefName": "alex/clm-14-lanes", "author": {"login": "app", "is_bot": true}},
            {"number": 5, "headRefName": "dependabot/cargo/serde", "author": {"login": "dependabot", "is_bot": true}},
        ]);
        let (runner, calls) = recorded(vec![
            ("pr list", list.to_string()),
            ("pulls/1 ", "Bot\n".into()),
            ("pulls/2 ", "User\n".into()),
            ("pulls/4 ", "Bot\n".into()),
        ]);
        assert_eq!(
            GitHub::new("o/r".into(), runner)
                .open_factory_prs()
                .unwrap(),
            2
        );
        let calls = calls.borrow();
        assert_eq!(
            calls[0],
            format!(
                "pr list --repo o/r --state open --limit {OPEN_PR_LIMIT} --json number,headRefName,author"
            )
        );
        assert!(
            calls.contains(&"api repos/o/r/pulls/1 --jq .user.type".to_string()),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("pulls/3") || c.contains("pulls/5")),
            "only an issue's branch is looked up: {calls:?}"
        );
    }

    #[test]
    fn a_full_listing_of_open_prs_is_an_error() {
        let list: Vec<Value> = (0..OPEN_PR_LIMIT)
            .map(|n| json!({"number": n, "headRefName": "x", "author": {}}))
            .collect();
        let (runner, _) = recorded(vec![("pr list", Value::Array(list).to_string())]);
        assert!(
            GitHub::new("o/r".into(), runner)
                .open_factory_prs()
                .is_err()
        );
    }

    #[test]
    fn a_failing_gh_is_an_error_for_the_open_prs_too() {
        let gh = GitHub::new("o/r".into(), |_: &[String]| {
            Err(SourceError::Command("gh failed".into()))
        });
        assert!(gh.open_factory_prs().is_err());
        assert!(gh.has_pr("b").is_err());
    }

    #[test]
    fn a_branch_with_a_pr_of_any_author_is_work() {
        let (runner, calls) = recorded(vec![
            ("--head alex/clm-12-a", json!([{"number": 8}]).to_string()),
            ("--head alex/clm-12-b", "[]".into()),
        ]);
        let gh = GitHub::new("o/r".into(), runner);
        assert!(gh.has_pr("alex/clm-12-a").unwrap());
        assert!(!gh.has_pr("alex/clm-12-b").unwrap());
        assert_eq!(
            calls.borrow()[0],
            "pr list --repo o/r --head alex/clm-12-a --state all --json number"
        );
    }

    struct Heads(
        Result<Vec<String>, SourceError>,
        std::cell::RefCell<Vec<String>>,
    );

    impl Remote for Heads {
        fn heads(&self, pattern: &str) -> Result<Vec<String>, SourceError> {
            self.1.borrow_mut().push(pattern.into());
            self.0.clone()
        }
    }

    struct Prs(Vec<&'static str>);

    impl BranchHasPr for Prs {
        fn has_pr(&self, branch: &str) -> Result<bool, SourceError> {
            Ok(self.0.contains(&branch))
        }
    }

    fn work(
        dir: &std::path::Path,
        with_pr: Vec<&'static str>,
        heads: &[&str],
    ) -> LocalWork<Prs, Heads> {
        LocalWork::new(
            dir.to_path_buf(),
            Prs(with_pr),
            Heads(
                Ok(heads.iter().map(|h| h.to_string()).collect()),
                Default::default(),
            ),
        )
    }

    #[test]
    fn an_origin_branch_without_a_pr_is_not_work_by_itself_but_a_worktree_is() {
        let dir = tempfile::tempdir().unwrap();
        let w = work(dir.path(), vec![], &["alex/clm-12-a"]);
        assert!(
            !w.has_work("CLM-12", "alex/clm-12").unwrap(),
            "a branch alone is not work"
        );
        assert_eq!(*w.remote.1.borrow(), ["alex/clm-12*"]);
        let w = work(dir.path(), vec!["alex/clm-12-a"], &["alex/clm-12-a"]);
        assert!(
            w.has_work("CLM-12", "alex/clm-12").unwrap(),
            "a branch with a PR is"
        );
        let w = work(dir.path(), vec![], &[]);
        assert!(!w.has_work("CLM-12", "alex/clm-12").unwrap());
        std::fs::create_dir(dir.path().join("clm-12")).unwrap();
        assert!(
            w.has_work("CLM-12", "alex/clm-12").unwrap(),
            "a worktree is"
        );
        assert!(
            w.remote.1.borrow().len() == 1,
            "a worktree needs no remote read"
        );
    }

    #[test]
    fn a_missing_worktrees_folder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let w = work(&dir.path().join("gone"), vec![], &[]);
        assert!(w.has_work("CLM-12", "alex/clm-12").is_err());
    }

    #[test]
    fn a_failing_remote_is_an_error_not_no_work() {
        let dir = tempfile::tempdir().unwrap();
        let w = LocalWork::new(
            dir.path().to_path_buf(),
            Prs(vec![]),
            Heads(
                Err(SourceError::Command("no network".into())),
                Default::default(),
            ),
        );
        assert!(w.has_work("CLM-12", "alex/clm-12").is_err());
    }

    #[test]
    fn issue_branches_name_clm_and_a_number() {
        assert!(is_issue_branch("alex/clm-12-show-the-bus-stops"));
        assert!(!is_issue_branch("integration/clm-12"));
        assert!(!is_issue_branch("alex/clm-x"));
        assert!(!is_issue_branch("dependabot/cargo/serde"));
    }

    #[test]
    fn origin_branches_are_listed_by_prefix_from_a_real_remote() {
        let git = |dir: &std::path::Path, args: &[&str]| {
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
        };
        let root = tempfile::tempdir().unwrap();
        let (bare, clone) = (root.path().join("bare.git"), root.path().join("clone"));
        std::fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q", "-b", "main"]);
        std::fs::create_dir(&clone).unwrap();
        git(&clone, &["init", "-q"]);
        git(&clone, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&clone, &["commit", "--allow-empty", "-q", "-m", "first"]);
        for branch in ["alex/clm-12-a", "alex/clm-12-b", "alex/clm-120-other"] {
            git(
                &clone,
                &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
            );
        }
        let heads = OriginGit::new(clone).heads("alex/clm-12-*").unwrap();
        assert_eq!(heads, ["alex/clm-12-a", "alex/clm-12-b"]);
        assert!(
            OriginGit::new(root.path().join("nowhere"))
                .heads("x*")
                .is_err()
        );
    }

    #[test]
    fn a_branch_starting_with_a_dash_is_an_error_and_runs_no_command() {
        let dir = tempfile::tempdir().unwrap();
        for branch in ["--upload-pack=evil", "-x", ""] {
            let w = work(dir.path(), vec![], &["x"]);
            assert!(w.has_work("CLM-12", branch).is_err(), "{branch:?}");
            assert!(
                w.remote.1.borrow().is_empty(),
                "no remote read for {branch:?}"
            );
        }
    }

    #[test]
    fn the_listing_puts_double_dash_right_before_the_pattern() {
        assert_eq!(
            ls_remote_args("alex/clm-12*"),
            ["ls-remote", "--heads", "origin", "--", "alex/clm-12*"]
        );
    }
}
