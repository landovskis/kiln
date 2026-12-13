//! The implement loop's GitHub reads and the one re-run, as the GitHub App: what the merge station's `PrHost` and the move to
//! review's `ReviewReads` need, over `gh` through the `Shell` seam.
//!
//! Every call is `gh <fixed verb> ...` built here; the App's token (`BatchPy::app_token`, fetched afresh for each call) is in the
//! child's environment alone (`github_write::app_gh_cmd`: `env_only`, named secret), never in an argument list, a log, `Debug` or
//! an error text. A call that fails, answers something unreadable or is cut off is an `Err`, never "nothing there".

use kiln_core::approval::{Review, parse_reviews};
use kiln_core::gates::CheckLine;
use serde_json::Value;

use crate::git::host::GitHost;
use crate::git::write::{app_gh_cmd, scrub};
use crate::implement::pass::to_review::{PrReading, ReviewReads, RollupCheck};
use crate::merge::batch_cmd::Secret;
use crate::merge::github::PrState;
use crate::merge::station::PrHost;
use crate::shared::shell::{CmdOut, Shell};

/// A `gh api --paginate` read that returns this many items may have been cut off (GitHub lists at most 3000 files of a PR).
const MAX_ITEMS: usize = 3000;

/// The App's `gh`, for one repository.
pub struct AppGh<'a> {
    pub shell: &'a dyn Shell,
    /// `BatchPy::app_token`, called afresh for each command.
    pub token: &'a dyn Fn() -> Result<Secret, String>,
    /// `<owner>/<name>`.
    pub repo: &'a str,
    pub evidence_branch: &'a str,
    /// The main checkout, where the evidence branch is fetched.
    pub main: GitHost<'a>,
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `CLM-<n>` as the evidence branch's folder `clm-<n>`.
fn evidence_folder(key: &str) -> Option<String> {
    let n = key.strip_prefix("CLM-")?;
    (!n.is_empty() && n.len() <= 9 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("clm-{n}"))
}

fn json_of(text: &str, what: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("{what} is not JSON: {e}"))
}

fn text_of<'v>(v: &'v Value, key: &str, what: &str) -> Result<&'v str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{what} has no `{key}`"))
}

/// Every item of the arrays `gh api --paginate` printed, one per page; a page cut off in the middle is an error, and so are
/// as many items as GitHub would cut the listing at.
fn pages(text: &str, what: &str) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    for page in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        let page = page.map_err(|e| format!("the {what} are cut off or not JSON: {e}"))?;
        all.extend(
            page.as_array()
                .ok_or_else(|| format!("a page of the {what} is not a list"))?
                .iter()
                .cloned(),
        );
    }
    if all.len() >= MAX_ITEMS {
        return Err(format!(
            "{} {what}: too many to be sure none was cut off",
            all.len()
        ));
    }
    Ok(all)
}

impl AppGh<'_> {
    /// Runs `gh` as the App; `Err` when there is no token (the command is not run) or it could not be run at all.
    fn call(&self, args: &[&str], shielded: bool) -> Result<(CmdOut, Secret), String> {
        let token = (self.token)()
            .map_err(|e| format!("no token of the App, so gh was not run: {}", scrub(&e, &[])))?;
        let out = self.shell.run(&app_gh_cmd(args, &token, shielded));
        if out.status.is_none() {
            return Err(format!(
                "gh {} timed out, was interrupted or could not be run: {}",
                args.join(" "),
                scrub(&out.stderr, &[token.expose()])
            ));
        }
        Ok((out, token))
    }

    /// The standard output of a `gh` that exited 0.
    fn ok(&self, args: &[&str], shielded: bool) -> Result<String, String> {
        let (out, token) = self.call(args, shielded)?;
        if out.status != Some(0) {
            return Err(format!(
                "gh {} failed (status {:?}): {}",
                args.join(" "),
                out.status,
                scrub(&out.stderr, &[token.expose()])
            ));
        }
        Ok(out.stdout)
    }
}

impl PrHost for AppGh<'_> {
    fn pr_view(&self, pr: u64) -> Result<PrState, String> {
        let n = pr.to_string();
        let text = self.ok(
            &[
                "pr",
                "view",
                &n,
                "--repo",
                self.repo,
                "--json",
                "state,isDraft,baseRefName,headRefOid,mergeStateStatus",
            ],
            false,
        )?;
        let v = json_of(&text, "gh pr view")?;
        let head = text_of(&v, "headRefOid", "the PR")?;
        if !is_sha(head) {
            return Err(format!("the head of PR #{pr} is not a full commit id"));
        }
        Ok(PrState {
            state: text_of(&v, "state", "the PR")?.to_string(),
            is_draft: v
                .get("isDraft")
                .and_then(Value::as_bool)
                .ok_or("the PR has no `isDraft`")?,
            base: text_of(&v, "baseRefName", "the PR")?.to_string(),
            head: head.to_string(),
            merge_state: text_of(&v, "mergeStateStatus", "the PR")?.to_string(),
        })
    }

    /// `gh pr checks` exits non-zero for a failing or pending check and for none, so its status says nothing: both streams are read,
    /// and a command that said nothing on either learned nothing.
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String> {
        let n = pr.to_string();
        let (out, token) = self.call(
            &[
                "pr",
                "checks",
                &n,
                "--repo",
                self.repo,
                "--json",
                "name,bucket,link",
            ],
            false,
        )?;
        let stderr = scrub(&out.stderr, &[token.expose()]);
        if out.stdout.trim().is_empty() {
            if out.status != Some(0) && stderr.is_empty() {
                return Err(format!(
                    "gh pr checks failed (status {:?}) and said nothing",
                    out.status
                ));
            }
            return Ok((Vec::new(), stderr));
        }
        let list = json_of(&out.stdout, "gh pr checks")?;
        let items = list
            .as_array()
            .ok_or("gh pr checks did not answer with a list")?;
        let lines = items
            .iter()
            .map(|c| {
                Ok(CheckLine {
                    bucket: text_of(c, "bucket", "a check")?.to_string(),
                    name: text_of(c, "name", "a check")?.to_string(),
                    link: c
                        .get("link")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok((lines, stderr))
    }

    fn changed_files(&self, pr: u64) -> Result<Vec<String>, String> {
        let endpoint = format!("repos/{}/pulls/{pr}/files", self.repo);
        let all = pages(
            &self.ok(&["api", "--paginate", &endpoint], false)?,
            &format!("files of PR #{pr}"),
        )?;
        let mut names = Vec::new();
        for file in &all {
            names.push(text_of(file, "filename", "a file of the PR")?.to_string());
            if let Some(old) = file.get("previous_filename").and_then(Value::as_str) {
                names.push(old.to_string());
            }
        }
        Ok(names)
    }

    fn failed_log(&self, run: u64) -> Result<String, String> {
        self.ok(
            &[
                "run",
                "view",
                &run.to_string(),
                "--repo",
                self.repo,
                "--log-failed",
            ],
            false,
        )
    }

    fn run_attempt(&self, run: u64) -> Result<u32, String> {
        let text = self.ok(
            &[
                "run",
                "view",
                &run.to_string(),
                "--repo",
                self.repo,
                "--json",
                "attempt",
            ],
            false,
        )?;
        let attempt = json_of(&text, "gh run view")?
            .get("attempt")
            .and_then(Value::as_u64)
            .filter(|a| *a >= 1)
            .and_then(|a| u32::try_from(a).ok());
        attempt.ok_or_else(|| format!("run {run} has no attempt"))
    }

    fn rerun_failed(&self, run: u64) -> Result<(), String> {
        self.ok(
            &[
                "run",
                "rerun",
                &run.to_string(),
                "--repo",
                self.repo,
                "--failed",
            ],
            true,
        )
        .map(drop)
    }
}

/// One entry of `statusCheckRollup` as the move to review reads it: a check run says its own status and conclusion; a status
/// context says `state`, which is its conclusion once it is not pending.
fn rollup_check(entry: &Value) -> Result<RollupCheck, String> {
    let kind = entry
        .get("__typename")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "StatusContext" {
        let state = text_of(entry, "state", "a status context")?;
        let pending = matches!(state, "PENDING" | "EXPECTED");
        return Ok(RollupCheck {
            name: text_of(entry, "context", "a status context")?.to_string(),
            status: if pending { "IN_PROGRESS" } else { "COMPLETED" }.to_string(),
            conclusion: if pending {
                String::new()
            } else {
                state.to_string()
            },
        });
    }
    Ok(RollupCheck {
        name: text_of(entry, "name", "a check run")?.to_string(),
        status: text_of(entry, "status", "a check run")?.to_string(),
        conclusion: entry
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

impl ReviewReads for AppGh<'_> {
    fn pr(&self, number: u64) -> Result<PrReading, String> {
        let n = number.to_string();
        let text = self.ok(
            &[
                "pr",
                "view",
                &n,
                "--repo",
                self.repo,
                "--json",
                "state,headRefOid,mergeStateStatus,body,statusCheckRollup",
            ],
            false,
        )?;
        let v = json_of(&text, "gh pr view")?;
        let head = text_of(&v, "headRefOid", "the PR")?;
        if !is_sha(head) {
            return Err(format!("the head of PR #{number} is not a full commit id"));
        }
        let rollup = v
            .get("statusCheckRollup")
            .and_then(Value::as_array)
            .ok_or("the PR has no `statusCheckRollup`")?;
        let checks = rollup
            .iter()
            .map(rollup_check)
            .collect::<Result<Vec<_>, String>>()?;
        // The author's type is the REST answer's: the App is a `Bot`.
        let endpoint = format!("repos/{}/pulls/{number}", self.repo);
        let rest = json_of(
            &self.ok(&["api", &endpoint], false)?,
            "the PR's REST answer",
        )?;
        let kind = rest
            .pointer("/user/type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("PR #{number} has no author type"))?;
        Ok(PrReading {
            state: text_of(&v, "state", "the PR")?.to_string(),
            author_is_bot: kind == "Bot",
            head: head.to_string(),
            merge_state: text_of(&v, "mergeStateStatus", "the PR")?.to_string(),
            // A PR with no description has a null body.
            body: v
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            checks,
        })
    }

    fn reviews(&self, number: u64) -> Result<Vec<Review>, String> {
        let endpoint = format!("repos/{}/pulls/{number}/reviews", self.repo);
        let all = pages(
            &self.ok(&["api", "--paginate", &endpoint], false)?,
            &format!("reviews of PR #{number}"),
        )?;
        parse_reviews(&Value::Array(all).to_string())
    }

    fn evidence_files(&self, key: &str, head: &str) -> Result<Vec<String>, String> {
        let folder =
            evidence_folder(key).ok_or_else(|| format!("{key:?} is not an issue key (CLM-<n>)"))?;
        if !is_sha(head) {
            return Err(format!("{head:?} is not a full commit id"));
        }
        self.main
            .fetch_branch(self.evidence_branch)
            .map_err(|e| format!("the evidence branch could not be fetched: {e}"))?;
        let tree = self
            .main
            .ls_tree(&format!("origin/{}", self.evidence_branch))
            .map_err(|e| format!("the evidence branch could not be listed: {e}"))?;
        let prefix = format!("{folder}/{head}/");
        Ok(tree
            .iter()
            .filter_map(|path| path.strip_prefix(&prefix))
            .map(str::to_string)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::{Cmd, Recorder};
    use std::path::PathBuf;

    const TOKEN: &str = "ghs_APPTOKEN_0123456789";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn token() -> Result<Secret, String> {
        Ok(Secret::for_test(TOKEN))
    }

    fn gh(shell: &Recorder) -> AppGh<'_> {
        AppGh {
            shell,
            token: &token,
            repo: "o/r",
            evidence_branch: "factory-evidence",
            main: GitHost {
                shell,
                repo: PathBuf::from("/m"),
            },
        }
    }

    fn out(stdout: &str) -> CmdOut {
        Recorder::ok(stdout)
    }

    fn line(c: &Cmd) -> String {
        format!("{} {}", c.program, c.args.join(" "))
    }

    fn pr_json() -> String {
        format!(
            r#"{{"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"{HEAD}","mergeStateStatus":"CLEAN"}}"#
        )
    }

    #[test]
    fn pr_view_asks_gh_for_the_five_fields_and_reads_them() {
        let shell = Recorder::new(vec![out(&pr_json())]);
        let state = gh(&shell).pr_view(12).unwrap();
        assert_eq!(
            (
                state.state.as_str(),
                state.is_draft,
                state.base.as_str(),
                state.head.as_str(),
                state.merge_state.as_str()
            ),
            ("OPEN", false, "main", HEAD, "CLEAN")
        );
        assert_eq!(
            line(&shell.calls.borrow()[0]),
            "gh pr view 12 --repo o/r --json state,isDraft,baseRefName,headRefOid,mergeStateStatus"
        );
    }

    #[test]
    fn a_pr_view_with_no_full_head_or_a_failed_gh_is_an_error() {
        let bad = r#"{"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"abc","mergeStateStatus":"CLEAN"}"#;
        assert!(gh(&Recorder::new(vec![out(bad)])).pr_view(1).is_err());
        let failed = CmdOut {
            stdout: String::new(),
            stderr: format!("boom {TOKEN}"),
            status: Some(1),
        };
        let err = gh(&Recorder::new(vec![failed])).pr_view(1).unwrap_err();
        assert!(err.contains("boom") && !err.contains(TOKEN), "{err}");
        let timed_out = CmdOut {
            stdout: String::new(),
            stderr: String::new(),
            status: None,
        };
        assert!(gh(&Recorder::new(vec![timed_out])).pr_view(1).is_err());
    }

    #[test]
    fn checks_are_read_whatever_gh_exits_with_and_none_reported_is_an_empty_list_with_its_message()
    {
        let list = r#"[{"name":"CI","bucket":"fail","link":"https://github.com/o/r/actions/runs/9/job/1"},{"name":"x","bucket":"pass"}]"#;
        let shell = Recorder::new(vec![CmdOut {
            stdout: list.into(),
            stderr: String::new(),
            status: Some(1),
        }]);
        let (lines, _) = gh(&shell).check_lines(3).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            (lines[0].name.as_str(), lines[0].bucket.as_str()),
            ("CI", "fail")
        );
        assert_eq!(lines[1].link, "");
        assert_eq!(
            line(&shell.calls.borrow()[0]),
            "gh pr checks 3 --repo o/r --json name,bucket,link"
        );
        let none = CmdOut {
            stdout: String::new(),
            stderr: "no checks reported on the 'x' branch".into(),
            status: Some(1),
        };
        let (lines, said) = gh(&Recorder::new(vec![none])).check_lines(3).unwrap();
        assert!(lines.is_empty() && said.contains("no checks reported"));
        // A command that could not run, or said nothing at all, learned nothing.
        assert!(
            gh(&Recorder::new(vec![CmdOut {
                stdout: String::new(),
                stderr: String::new(),
                status: None
            }]))
            .check_lines(3)
            .is_err()
        );
        assert!(
            gh(&Recorder::new(vec![CmdOut {
                stdout: String::new(),
                stderr: String::new(),
                status: Some(4)
            }]))
            .check_lines(3)
            .is_err()
        );
    }

    #[test]
    fn the_files_of_a_pr_are_every_page_with_renames_named_twice() {
        let pages = r#"[{"filename":"a.md"},{"filename":"b.md","previous_filename":"old.md"}][{"filename":"c.md"}]"#;
        let shell = Recorder::new(vec![out(pages)]);
        assert_eq!(
            gh(&shell).changed_files(5).unwrap(),
            ["a.md", "b.md", "old.md", "c.md"]
        );
        assert_eq!(
            line(&shell.calls.borrow()[0]),
            "gh api --paginate repos/o/r/pulls/5/files"
        );
        // A page cut off in the middle is no list.
        assert!(
            gh(&Recorder::new(vec![out(r#"[{"filename":"a.md"},{"file"#)]))
                .changed_files(5)
                .is_err()
        );
    }

    #[test]
    fn a_failed_log_an_attempt_and_a_rerun_are_the_fixed_run_commands() {
        let shell = Recorder::new(vec![out("log text"), out(r#"{"attempt":2}"#), out("")]);
        let g = gh(&shell);
        assert_eq!(g.failed_log(77).unwrap(), "log text");
        assert_eq!(g.run_attempt(77).unwrap(), 2);
        g.rerun_failed(77).unwrap();
        let calls: Vec<String> = shell.calls.borrow().iter().map(line).collect();
        assert_eq!(
            calls,
            [
                "gh run view 77 --repo o/r --log-failed",
                "gh run view 77 --repo o/r --json attempt",
                "gh run rerun 77 --repo o/r --failed"
            ]
        );
        assert!(
            shell.calls.borrow()[2].shielded,
            "a re-run is not half-done by an interrupt"
        );
        assert!(
            gh(&Recorder::new(vec![out(r#"{"attempt":0}"#)]))
                .run_attempt(1)
                .is_err()
        );
    }

    #[test]
    fn the_token_is_in_the_environment_of_every_call_and_nowhere_else() {
        let rollup = r#"{"state":"OPEN","headRefOid":"0123456789abcdef0123456789abcdef01234567","mergeStateStatus":"CLEAN","body":"","statusCheckRollup":[]}"#;
        let shell = Recorder::new(vec![
            out(&pr_json()),
            out("[]"),
            out(r#"[{"filename":"a"}]"#),
            out("l"),
            out(r#"{"attempt":1}"#),
            out(""),
            out(rollup),
            out(r#"{"user":{"type":"Bot"}}"#),
            out("[]"),
            out(""),
            out(""),
        ]);
        let g = gh(&shell);
        g.pr_view(1).unwrap();
        g.check_lines(1).unwrap();
        g.changed_files(1).unwrap();
        g.failed_log(1).unwrap();
        g.run_attempt(1).unwrap();
        g.rerun_failed(1).unwrap();
        g.pr(1).unwrap();
        g.reviews(1).unwrap();
        let _ = g.evidence_files("CLM-1", HEAD);
        let calls = shell.calls.borrow();
        assert!(calls.len() >= 9);
        for cmd in calls.iter().filter(|c| c.program == "gh") {
            let env = cmd
                .env_only
                .as_ref()
                .expect("an App call has exactly its own environment");
            assert!(
                env.iter().any(|(k, v)| k == "GH_TOKEN" && v == TOKEN),
                "{cmd:?}"
            );
            assert_eq!(cmd.secret_env, ["GH_TOKEN"]);
            assert!(
                cmd.env.is_empty() && cmd.args.iter().all(|a| !a.contains(TOKEN)),
                "{cmd:?}"
            );
            assert!(!format!("{cmd:?}").contains(TOKEN));
        }
        // Git is run with no token at all.
        assert!(
            calls
                .iter()
                .filter(|c| c.program == "git")
                .all(|c| c.args.iter().all(|a| !a.contains(TOKEN)))
        );
    }

    #[test]
    fn no_token_means_no_command() {
        fn none() -> Result<Secret, String> {
            Err("the key file is unreadable".to_string())
        }
        let shell = Recorder::new(vec![]);
        let g = AppGh {
            shell: &shell,
            token: &none,
            repo: "o/r",
            evidence_branch: "e",
            main: GitHost {
                shell: &shell,
                repo: PathBuf::from("/m"),
            },
        };
        let err = g.pr_view(1).unwrap_err();
        assert!(
            err.contains("no token of the App") && err.contains("unreadable"),
            "{err}"
        );
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn a_pr_reading_has_the_rollup_of_both_kinds_and_the_author_type_from_rest() {
        let view = format!(
            r#"{{"state":"OPEN","headRefOid":"{HEAD}","mergeStateStatus":"CLEAN","body":"the body","statusCheckRollup":[
            {{"__typename":"CheckRun","name":"CI","status":"COMPLETED","conclusion":"SUCCESS"}},
            {{"__typename":"CheckRun","name":"Sonar","status":"IN_PROGRESS","conclusion":""}},
            {{"__typename":"StatusContext","context":"legacy","state":"SUCCESS"}},
            {{"__typename":"StatusContext","context":"wait","state":"PENDING"}}]}}"#
        );
        let shell = Recorder::new(vec![out(&view), out(r#"{"user":{"type":"Bot"}}"#)]);
        let reading = gh(&shell).pr(8).unwrap();
        assert_eq!(
            (
                reading.state.as_str(),
                reading.head.as_str(),
                reading.merge_state.as_str(),
                reading.body.as_str()
            ),
            ("OPEN", HEAD, "CLEAN", "the body")
        );
        assert!(reading.author_is_bot);
        let check = |name: &str| {
            reading
                .checks
                .iter()
                .find(|c| c.name == name)
                .map(|c| (c.status.clone(), c.conclusion.clone()))
                .unwrap()
        };
        assert_eq!(check("CI"), ("COMPLETED".into(), "SUCCESS".into()));
        assert_eq!(check("Sonar").0, "IN_PROGRESS");
        assert_eq!(check("legacy"), ("COMPLETED".into(), "SUCCESS".into()));
        assert_ne!(
            check("wait").0,
            "COMPLETED",
            "a pending status context is not complete"
        );
        let calls: Vec<String> = shell.calls.borrow().iter().map(line).collect();
        assert_eq!(
            calls[0],
            "gh pr view 8 --repo o/r --json state,headRefOid,mergeStateStatus,body,statusCheckRollup"
        );
        assert_eq!(calls[1], "gh api repos/o/r/pulls/8");
        let user = format!(
            r#"{{"state":"OPEN","headRefOid":"{HEAD}","mergeStateStatus":"CLEAN","body":null,"statusCheckRollup":[]}}"#
        );
        let human = gh(&Recorder::new(vec![
            out(&user),
            out(r#"{"user":{"type":"User"}}"#),
        ]))
        .pr(8)
        .unwrap();
        assert!(!human.author_is_bot && human.body.is_empty());
    }

    #[test]
    fn the_reviews_are_every_page() {
        let review = |id: u64, state: &str| {
            format!(
                r#"{{"user":{{"id":{id},"login":"p","type":"User"}},"author_association":"OWNER","state":"{state}","commit_id":"{HEAD}","submitted_at":"2026-12-01T10:00:00Z"}}"#
            )
        };
        let pages = format!(
            "[{}][{}]",
            review(1, "APPROVED"),
            review(2, "CHANGES_REQUESTED")
        );
        let shell = Recorder::new(vec![out(&pages)]);
        assert_eq!(gh(&shell).reviews(4).unwrap().len(), 2);
        assert_eq!(
            line(&shell.calls.borrow()[0]),
            "gh api --paginate repos/o/r/pulls/4/reviews"
        );
        assert!(
            gh(&Recorder::new(vec![out(r#"[{"state":"WHAT"}]"#)]))
                .reviews(4)
                .is_err()
        );
    }

    #[test]
    fn the_evidence_branch_is_fetched_and_only_the_heads_folder_is_listed_relative_to_it() {
        let tree = format!(
            "clm-7/{HEAD}/a.png\0clm-7/{HEAD}/accept-1/x.png\0clm-7/{}/b.png\0clm-70/{HEAD}/c.png\0",
            "f".repeat(40)
        );
        let shell = Recorder::new(vec![out(""), out(&tree)]);
        let files = gh(&shell).evidence_files("CLM-7", HEAD).unwrap();
        assert_eq!(files, ["a.png", "accept-1/x.png"]);
        let calls: Vec<String> = shell.calls.borrow().iter().map(line).collect();
        assert!(
            calls[0].contains("fetch") && calls[0].contains("factory-evidence"),
            "{calls:?}"
        );
        assert!(
            calls[1].contains("ls-tree") && calls[1].contains("origin/factory-evidence"),
            "{calls:?}"
        );
        // A key or head that is not one is refused before anything runs.
        let idle = Recorder::new(vec![]);
        assert!(gh(&idle).evidence_files("CLM-7/../x", HEAD).is_err());
        assert!(gh(&idle).evidence_files("CLM-7", "../x").is_err());
        assert!(idle.calls.borrow().is_empty());
    }
}
