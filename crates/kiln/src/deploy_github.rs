//! A merge's facts read from GitHub and git: the deploy runbook's steps 1 to 3
//! (`.claude/agents/deploy.md`) and `factory-deploy` section 1 step 3.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use kiln_core::deploy::{BUILD, JobFacts, MergeFacts, RunFacts, RunStatus, is_healthy};
use serde_json::Value;

use crate::git::github::GhRunner;
use crate::shared::source::{SourceError, with_retries};

/// Reads a merge commit's parents and, for a two-parent merge, its files. A
/// trait so tests need no repository.
pub trait GitDiff {
    /// Brings `origin/main` up to date (`git fetch -q origin main`).
    fn fetch(&self) -> Result<(), SourceError>;
    /// How many parents the commit has (`git rev-list --parents -n 1`).
    fn parents(&self, merge: &str) -> Result<usize, SourceError>;
    /// `git -c core.quotePath=false diff --no-renames --name-only <merge>^1 <merge>`.
    fn changed_files(&self, merge: &str) -> Result<Vec<String>, SourceError>;
}

/// The real git, run in the main checkout.
pub struct LocalGit {
    pub dir: PathBuf,
    /// The wait between tries when git is locked by another process.
    pub pause: Duration,
}

impl LocalGit {
    /// Git in `dir`, waiting a second between tries on a lock.
    pub fn new(dir: PathBuf) -> LocalGit {
        LocalGit {
            dir,
            pause: Duration::from_secs(1),
        }
    }

    fn git(&self, args: &[String]) -> Result<String, SourceError> {
        with_retries(self.pause, || self.git_once(args))
    }

    fn git_once(&self, args: &[String]) -> Result<String, SourceError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .output()
            .map_err(|e| SourceError::Command(format!("git cannot be run: {e}")))?;
        if !output.status.success() {
            return Err(SourceError::Command(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        String::from_utf8(output.stdout).map_err(|e| SourceError::Malformed(e.to_string()))
    }
}

/// A merge sha is 40 lowercase hex characters; anything else (a leading `-`
/// included) never reaches git.
fn check_sha(sha: &str) -> Result<(), SourceError> {
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(SourceError::Malformed(format!(
            "not a full commit sha: {sha}"
        )))
    }
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

fn fetch_args() -> Vec<String> {
    args(&["fetch", "-q", "origin", "main"])
}

fn parents_args(merge: &str) -> Vec<String> {
    args(&[
        "rev-list",
        "--parents",
        "-n",
        "1",
        "--end-of-options",
        merge,
    ])
}

fn diff_args(merge: &str) -> Vec<String> {
    args(&[
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-renames",
        "--name-only",
        "--end-of-options",
        &format!("{merge}^1"),
        merge,
    ])
}

impl GitDiff for LocalGit {
    fn fetch(&self) -> Result<(), SourceError> {
        self.git(&fetch_args()).map(|_| ())
    }

    fn parents(&self, merge: &str) -> Result<usize, SourceError> {
        check_sha(merge)?;
        let line = self.git(&parents_args(merge))?;
        // The commit, then each parent.
        Ok(line.split_whitespace().count().saturating_sub(1))
    }

    fn changed_files(&self, merge: &str) -> Result<Vec<String>, SourceError> {
        check_sha(merge)?;
        let out = self.git(&diff_args(merge))?;
        Ok(out.lines().map(str::to_string).collect())
    }
}

/// A merged PR's merge commit and merge time (epoch seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPr {
    pub sha: String,
    pub merged_at: i64,
}

pub struct DeployReads<R: GhRunner, G: GitDiff> {
    repo: String,
    runner: R,
    git: G,
}

impl<R: GhRunner, G: GitDiff> DeployReads<R, G> {
    pub fn new(repo: String, runner: R, git: G) -> DeployReads<R, G> {
        DeployReads { repo, runner, git }
    }

    fn gh(&self, args: &[&str]) -> Result<String, SourceError> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        self.runner.run(&args)
    }

    /// The merge commit and merge time of the PR, `None` unless it is `MERGED`.
    pub fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
        let text = self.gh(&[
            "pr",
            "view",
            &pr.to_string(),
            "--repo",
            &self.repo,
            "--json",
            "state,mergeCommit,mergedAt",
            "--jq",
            "{state, sha: .mergeCommit.oid, mergedAt}",
        ])?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))?;
        if v.get("state").and_then(Value::as_str) != Some("MERGED") {
            return Ok(None);
        }
        let sha = match v.get("sha").and_then(Value::as_str) {
            Some(sha) if !sha.is_empty() => sha.to_string(),
            _ => {
                return Err(SourceError::Malformed(format!(
                    "merged PR #{pr} has no merge commit"
                )));
            }
        };
        let merged_at = v
            .get("mergedAt")
            .and_then(Value::as_str)
            .ok_or_else(|| SourceError::Malformed(format!("merged PR #{pr} has no merge time")))?;
        Ok(Some(MergedPr {
            sha,
            merged_at: parse_time(merged_at)?,
        }))
    }

    /// For each PR an integration PR lists: that integration PR. Only a PR
    /// whose author is a `Bot` counts. Any failing read is an error.
    pub fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError> {
        const JQ: &str = r#".[] | select((.headRefName | startswith("integration/")) and (.isCrossRepository | not)) | .number as $batch | .body | split("\n")[] | select(test("^- #[0-9]+ ")) | "\($batch) \(split(" ")[1])""#;
        let text = self.gh(&[
            "pr",
            "list",
            "--repo",
            &self.repo,
            "--base",
            "main",
            "--state",
            "merged",
            "--limit",
            "200",
            "--json",
            "number,headRefName,isCrossRepository,body",
            "--jq",
            JQ,
        ])?;
        let mut lines = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let malformed = || SourceError::Malformed(format!("unexpected batch line: {line}"));
            let (batch, pr) = line.split_once(' ').ok_or_else(malformed)?;
            let batch: u64 = batch.parse().map_err(|_| malformed())?;
            let pr: u64 = pr
                .strip_prefix('#')
                .and_then(|p| p.parse().ok())
                .ok_or_else(malformed)?;
            lines.push((batch, pr));
        }
        let mut bots: BTreeMap<u64, bool> = BTreeMap::new();
        for (batch, _) in &lines {
            if !bots.contains_key(batch) {
                let endpoint = format!("repos/{}/pulls/{batch}", self.repo);
                let kind = self.gh(&["api", &endpoint, "--jq", ".user.type"])?;
                bots.insert(*batch, kind.trim() == "Bot");
            }
        }
        Ok(lines
            .into_iter()
            .filter(|(batch, _)| bots[batch])
            .map(|(batch, pr)| (pr, batch))
            .collect())
    }

    /// The facts of the merge of PR `pr`, whose merge commit is `merge_sha`.
    pub fn merge_facts(
        &self,
        pr: u64,
        merge_sha: &str,
        merged_at: i64,
        after_cleared_failure: bool,
    ) -> Result<MergeFacts, SourceError> {
        check_sha(merge_sha)?;
        self.git.fetch()?;
        let files = self.files(pr, merge_sha)?;
        if files.is_empty() {
            return Err(SourceError::Malformed(format!(
                "the file list of {merge_sha} is empty"
            )));
        }
        let changes_website = files.iter().any(|f| f.starts_with("website/"));
        let docs_only = files.iter().all(|f| is_documentation(f));

        let (mut postsubmit, mut docs, mut later_deploying) = (None, None, None);
        if !(docs_only && !changes_website) {
            if !docs_only {
                let runs = self.runs("postsubmit.yml")?;
                if let Some(own) = runs.iter().find(|r| r.head_sha == merge_sha) {
                    let own_facts = self.run_facts(own)?;
                    // Only a completed run that did not deploy and is not a
                    // nothing-to-deploy run can have gone out with a later one.
                    let needs_later =
                        own_facts.status == RunStatus::Completed && !is_healthy(&own_facts);
                    postsubmit = Some(own_facts);
                    let mut later: Vec<&RawRun> = runs
                        .iter()
                        .filter(|r| r.created_at > own.created_at)
                        .collect();
                    later.sort_by_key(|r| r.created_at);
                    // After a cleared failure the newest deploying run carries this merge; else the next one.
                    if after_cleared_failure {
                        later.reverse();
                    }
                    for candidate in later.into_iter().filter(|_| needs_later) {
                        let run = self.run_facts(candidate)?;
                        if run
                            .jobs
                            .iter()
                            .any(|j| j.name == BUILD && j.conclusion.as_deref() == Some("skipped"))
                        {
                            continue;
                        }
                        later_deploying = Some(run);
                        break;
                    }
                }
            }
            if changes_website
                && let Some(own) = self
                    .runs("docs.yml")?
                    .iter()
                    .find(|r| r.head_sha == merge_sha)
            {
                docs = Some(self.run_facts(own)?);
            }
        }
        Ok(MergeFacts {
            merge_sha: merge_sha.to_string(),
            merged_at,
            changes_website,
            docs_only,
            postsubmit,
            docs,
            later_deploying,
            after_cleared_failure,
            commit_url: format!("https://github.com/{}/commit/{merge_sha}", self.repo),
        })
    }

    fn files(&self, pr: u64, merge_sha: &str) -> Result<Vec<String>, SourceError> {
        if self.git.parents(merge_sha)? == 2 {
            return self.git.changed_files(merge_sha);
        }
        let endpoint = format!("repos/{}/pulls/{pr}/files", self.repo);
        let text = self.gh(&[
            "api",
            "--paginate",
            &endpoint,
            "--jq",
            ".[] | .filename, (.previous_filename // empty)",
        ])?;
        Ok(text
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    fn runs(&self, workflow: &str) -> Result<Vec<RawRun>, SourceError> {
        let text = self.gh(&[
            "run",
            "list",
            "--repo",
            &self.repo,
            "--branch",
            "main",
            "--workflow",
            workflow,
            "--limit",
            "20",
            "--json",
            "databaseId,headSha,status,conclusion,createdAt,url",
        ])?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))?;
        let list = v
            .as_array()
            .ok_or_else(|| SourceError::Malformed("gh did not answer with a list".into()))?;
        list.iter().map(RawRun::parse).collect()
    }

    fn run_facts(&self, run: &RawRun) -> Result<RunFacts, SourceError> {
        let text = self.gh(&[
            "run",
            "view",
            &run.id.to_string(),
            "--repo",
            &self.repo,
            "--json",
            "jobs",
            "--jq",
            r#".jobs[] | "\(.name): \(.conclusion)""#,
        ])?;
        let jobs = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let (name, conclusion) = line.rsplit_once(": ").ok_or_else(|| {
                    SourceError::Malformed(format!("unexpected job line: {line}"))
                })?;
                let conclusion = (!conclusion.is_empty() && conclusion != "null")
                    .then(|| conclusion.to_string());
                Ok(JobFacts {
                    name: name.to_string(),
                    conclusion,
                })
            })
            .collect::<Result<Vec<_>, SourceError>>()?;
        Ok(RunFacts {
            id: run.id,
            url: run.url.clone(),
            status: run.status,
            conclusion: run.conclusion.clone(),
            created_at: run.created_at,
            jobs,
        })
    }
}

struct RawRun {
    id: u64,
    head_sha: String,
    status: RunStatus,
    conclusion: Option<String>,
    created_at: i64,
    url: String,
}

impl RawRun {
    fn parse(v: &Value) -> Result<RawRun, SourceError> {
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| SourceError::Malformed(format!("a run has no {k}")))
        };
        let status = match text("status")? {
            "completed" => RunStatus::Completed,
            "in_progress" => RunStatus::InProgress,
            _ => RunStatus::Queued,
        };
        Ok(RawRun {
            id: v
                .get("databaseId")
                .and_then(Value::as_u64)
                .ok_or_else(|| SourceError::Malformed("a run has no databaseId".into()))?,
            head_sha: text("headSha")?.to_string(),
            status,
            conclusion: v
                .get("conclusion")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string),
            created_at: parse_time(text("createdAt")?)?,
            url: text("url")?.to_string(),
        })
    }
}

/// Documentation alone: `website/**`, `docs/**`, `*.md`, `LICENSE*`.
fn is_documentation(path: &str) -> bool {
    path.starts_with("website/")
        || path.starts_with("docs/")
        || path.ends_with(".md")
        || (!path.contains('/') && path.starts_with("LICENSE"))
}

/// `2026-12-01T10:00:00Z` as epoch seconds.
fn parse_time(text: &str) -> Result<i64, SourceError> {
    let bad = || SourceError::Malformed(format!("not a UTC time: {text}"));
    let (date, time) = text
        .strip_suffix('Z')
        .and_then(|t| t.split_once('T'))
        .ok_or_else(bad)?;
    let num = |s: Option<&str>| s.and_then(|s| s.parse::<i64>().ok()).ok_or_else(bad);
    let mut d = date.split('-');
    let (y, m, day) = (num(d.next())?, num(d.next())?, num(d.next())?);
    let mut t = time.split(':');
    let (h, mi, s) = (num(t.next())?, num(t.next())?, num(t.next())?);
    // Days since 1970-01-01 (civil-from-days, Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Ok(days * 86_400 + h * 3600 + mi * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    const REPO: &str = "o/r";
    const MERGE: &str = "1234567890abcdef1234567890abcdef12345678";

    struct FakeGit {
        parents: usize,
        files: Vec<String>,
        calls: Rc<RefCell<Vec<String>>>,
    }

    impl GitDiff for FakeGit {
        fn fetch(&self) -> Result<(), SourceError> {
            self.calls.borrow_mut().push("fetch".into());
            Ok(())
        }
        fn parents(&self, merge: &str) -> Result<usize, SourceError> {
            self.calls.borrow_mut().push(format!("parents {merge}"));
            Ok(self.parents)
        }
        fn changed_files(&self, merge: &str) -> Result<Vec<String>, SourceError> {
            self.calls.borrow_mut().push(format!("files {merge}"));
            Ok(self.files.clone())
        }
    }

    type Asked = Rc<RefCell<Vec<String>>>;

    /// Answers by the argument list joined with spaces; an unlisted call fails.
    fn reads(
        parents: usize,
        files: &[&str],
        canned: &[(&str, &str)],
    ) -> (DeployReads<impl GhRunner + use<>, FakeGit>, Asked) {
        let canned: HashMap<String, String> = canned
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let asked: Asked = Default::default();
        let log = Rc::clone(&asked);
        let runner = move |args: &[String]| {
            let key = args.join(" ");
            log.borrow_mut().push(key.clone());
            canned
                .get(&key)
                .cloned()
                .ok_or(SourceError::Command(format!("unexpected: {key}")))
        };
        let git = FakeGit {
            parents,
            files: files.iter().map(|f| f.to_string()).collect(),
            calls: Default::default(),
        };
        (DeployReads::new(REPO.into(), runner, git), asked)
    }

    const RUN_LIST: &str = "run list --repo o/r --branch main --workflow postsubmit.yml --limit 20 --json databaseId,headSha,status,conclusion,createdAt,url";
    const DOCS_LIST: &str = "run list --repo o/r --branch main --workflow docs.yml --limit 20 --json databaseId,headSha,status,conclusion,createdAt,url";
    const FILES_API: &str = "api --paginate repos/o/r/pulls/7/files --jq .[] | .filename, (.previous_filename // empty)";

    fn jobs_key(id: u64) -> String {
        format!(r#"run view {id} --repo o/r --json jobs --jq .jobs[] | "\(.name): \(.conclusion)""#)
    }

    fn run_json(id: u64, sha: &str, created: &str) -> String {
        format!(
            r#"{{"databaseId":{id},"headSha":"{sha}","status":"completed","conclusion":"success","createdAt":"{created}","url":"https://github.com/o/r/actions/runs/{id}"}}"#
        )
    }

    #[test]
    fn a_two_parent_merge_lists_files_with_git_diff() {
        let list = format!("[{}]", run_json(1, MERGE, "2026-12-01T10:00:00Z"));
        let jobs = jobs_key(1);
        let (r, asked) = reads(
            2,
            &["src/a.rs", "docs/b.md"],
            &[
                (RUN_LIST, &list),
                (
                    &jobs,
                    "Build for deploy: success\nDeploy to Railway: success\n",
                ),
            ],
        );
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(!facts.docs_only && !facts.changes_website);
        assert!(!asked.borrow().iter().any(|a| a.contains("/files")));
        assert_eq!(
            facts.commit_url,
            format!("https://github.com/o/r/commit/{MERGE}")
        );
    }

    #[test]
    fn a_one_parent_merge_lists_files_from_the_pr_files_api_with_previous_filename() {
        let (r, asked) = reads(1, &[], &[(FILES_API, "docs/new.md\ndocs/old.md\n")]);
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(facts.docs_only && !facts.changes_website);
        assert!(asked.borrow().contains(&FILES_API.to_string()));
        assert!(asked.borrow().iter().all(|a| !a.starts_with("run ")));
    }

    const BATCH_LIST: &str = r#"pr list --repo o/r --base main --state merged --limit 200 --json number,headRefName,isCrossRepository,body --jq .[] | select((.headRefName | startswith("integration/")) and (.isCrossRepository | not)) | .number as $batch | .body | split("\n")[] | select(test("^- #[0-9]+ ")) | "\($batch) \(split(" ")[1])""#;

    #[test]
    fn a_non_bot_integration_pr_is_ignored() {
        let (r, _) = reads(
            2,
            &[],
            &[
                (BATCH_LIST, "40 #1\n40 #2\n41 #3\n"),
                ("api repos/o/r/pulls/40 --jq .user.type", "Bot\n"),
                ("api repos/o/r/pulls/41 --jq .user.type", "User\n"),
            ],
        );
        assert_eq!(r.batches().unwrap(), BTreeMap::from([(1, 40), (2, 40)]));
    }

    #[test]
    fn a_failing_batch_read_is_an_error_not_an_empty_map() {
        let (r, _) = reads(2, &[], &[(BATCH_LIST, "40 #1\n")]);
        assert!(r.batches().is_err());
        let (r, _) = reads(2, &[], &[]);
        assert!(r.batches().is_err());
    }

    #[test]
    fn the_run_is_the_one_whose_head_sha_is_the_merge_commit() {
        let list = format!(
            "[{},{}]",
            run_json(2, "other", "2026-12-01T11:00:00Z"),
            run_json(1, MERGE, "2026-12-01T10:00:00Z")
        );
        let (j1, j2) = (jobs_key(1), jobs_key(2));
        let (r, _) = reads(
            2,
            &["src/a.rs"],
            &[
                (RUN_LIST, &list),
                (
                    &j1,
                    "Build for deploy: success\nDeploy to Railway: in_progress\nTests: \n",
                ),
                (&j2, "Build for deploy: skipped\n"),
            ],
        );
        let run = r
            .merge_facts(7, MERGE, 100, false)
            .unwrap()
            .postsubmit
            .unwrap();
        assert_eq!(run.id, 1);
        assert_eq!(run.created_at, 1_796_119_200);
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(
            run.jobs[1],
            JobFacts {
                name: "Deploy to Railway".into(),
                conclusion: Some("in_progress".into())
            }
        );
        assert_eq!(run.jobs[2].conclusion, None);
    }

    #[test]
    fn docs_alone_outside_website_has_no_run_requested() {
        let (r, asked) = reads(2, &["docs/a.md", "README.md", "LICENSE"], &[]);
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(
            facts.docs_only
                && !facts.changes_website
                && facts.postsubmit.is_none()
                && facts.docs.is_none()
        );
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn a_later_run_is_the_next_with_build_for_deploy_not_skipped() {
        let list = format!(
            "[{},{},{},{}]",
            run_json(4, "d", "2026-12-01T13:00:00Z"),
            run_json(3, "c", "2026-12-01T12:00:00Z"),
            run_json(2, "b", "2026-12-01T11:00:00Z"),
            run_json(1, MERGE, "2026-12-01T10:00:00Z")
        );
        let (j1, j2, j3) = (jobs_key(1), jobs_key(2), jobs_key(3));
        let (r, asked) = reads(
            2,
            &["src/a.rs"],
            &[
                (RUN_LIST, &list),
                (&j1, "Build for deploy: cancelled\n"),
                (
                    &j2,
                    "Build for deploy: skipped\nDeploy to Railway: skipped\n",
                ),
                (&j3, "Build for deploy: success\n"),
            ],
        );
        let later = r
            .merge_facts(7, MERGE, 100, false)
            .unwrap()
            .later_deploying
            .unwrap();
        assert_eq!(later.id, 3);
        assert!(!asked.borrow().contains(&jobs_key(4)));
    }

    #[test]
    fn after_a_cleared_failure_the_later_run_is_the_newest_not_skipped_one() {
        let list = format!(
            "[{},{},{},{}]",
            run_json(4, "d", "2026-12-01T13:00:00Z"),
            run_json(3, "c", "2026-12-01T12:00:00Z"),
            run_json(2, "b", "2026-12-01T11:00:00Z"),
            run_json(1, MERGE, "2026-12-01T10:00:00Z")
        );
        let (j1, j2, j3, j4) = (jobs_key(1), jobs_key(2), jobs_key(3), jobs_key(4));
        let canned = [
            (RUN_LIST, list.as_str()),
            (
                j1.as_str(),
                "Build for deploy: success\nDeploy to Railway: failure\n",
            ),
            (
                j2.as_str(),
                "Build for deploy: success\nDeploy to Railway: failure\n",
            ),
            (
                j3.as_str(),
                "Build for deploy: success\nDeploy to Railway: success\n",
            ),
            (
                j4.as_str(),
                "Build for deploy: skipped\nDeploy to Railway: skipped\n",
            ),
        ];
        let (r, _) = reads(2, &["src/a.rs"], &canned);
        let facts = r.merge_facts(7, MERGE, 100, true).unwrap();
        assert!(facts.after_cleared_failure);
        // Run 4 deploys nothing; run 3 is the newest that did, and run 2 (the first fix, which failed) is passed over.
        assert_eq!(facts.later_deploying.unwrap().id, 3);
        // Without a cleared failure the next run after the own one is still taken.
        let (r, _) = reads(2, &["src/a.rs"], &canned);
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(!facts.after_cleared_failure);
        assert_eq!(facts.later_deploying.unwrap().id, 2);
    }

    #[test]
    fn a_merge_that_changes_the_website_reads_the_docs_run() {
        let docs = format!("[{}]", run_json(9, MERGE, "2026-12-01T10:00:00Z"));
        let j9 = jobs_key(9);
        let (r, _) = reads(
            2,
            &["website/x.md"],
            &[
                (DOCS_LIST, &docs),
                (&j9, "Deploy the documentation: success\n"),
            ],
        );
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(facts.changes_website && facts.docs_only && facts.postsubmit.is_none());
        assert_eq!(facts.docs.unwrap().id, 9);
    }

    #[test]
    fn a_merged_pr_gives_its_commit_and_time_and_an_open_one_none() {
        let key = "pr view 7 --repo o/r --json state,mergeCommit,mergedAt --jq {state, sha: .mergeCommit.oid, mergedAt}";
        let (r, _) = reads(
            2,
            &[],
            &[(
                key,
                r#"{"state":"MERGED","sha":"abc","mergedAt":"2026-12-01T10:00:00Z"}"#,
            )],
        );
        assert_eq!(
            r.merged_pr(7).unwrap(),
            Some(MergedPr {
                sha: "abc".into(),
                merged_at: 1_796_119_200
            })
        );
        let (r, _) = reads(
            2,
            &[],
            &[(key, r#"{"state":"OPEN","sha":null,"mergedAt":null}"#)],
        );
        assert_eq!(r.merged_pr(7).unwrap(), None);
    }

    fn lock() -> SourceError {
        SourceError::Command(
            "git fetch failed: fatal: cannot lock ref 'refs/remotes/origin/main'".into(),
        )
    }

    #[test]
    fn a_lock_error_is_retried_until_it_succeeds() {
        let mut calls = 0;
        let out = with_retries(Duration::ZERO, || {
            calls += 1;
            if calls <= 2 {
                Err(lock())
            } else {
                Ok("done".to_string())
            }
        });
        assert_eq!(out.unwrap(), "done");
        assert_eq!(calls, 3);
    }

    #[test]
    fn an_index_lock_error_is_retried_too() {
        let mut calls = 0;
        let out = with_retries(Duration::ZERO, || {
            calls += 1;
            if calls == 1 {
                Err(SourceError::Command(
                    "Unable to create '.git/index.lock': File exists".into(),
                ))
            } else {
                Ok(String::new())
            }
        });
        assert!(out.is_ok());
        assert_eq!(calls, 2);
    }

    #[test]
    fn a_lock_error_that_never_clears_is_returned_after_five_tries() {
        let mut calls = 0;
        let out = with_retries(Duration::ZERO, || {
            calls += 1;
            Err(lock())
        });
        assert_eq!(out, Err(lock()));
        assert_eq!(calls, 5);
    }

    #[test]
    fn another_error_is_returned_at_once() {
        let mut calls = 0;
        let out = with_retries(Duration::ZERO, || {
            calls += 1;
            Err(SourceError::Command("fatal: bad revision".into()))
        });
        assert!(out.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_sha_that_is_not_forty_lowercase_hex_runs_nothing() {
        for bad in [
            "--output=/tmp/x",
            "-1234567890abcdef1234567890abcdef1234567",
            "abc1234",
            "1234567890ABCDEF1234567890abcdef12345678",
            &format!("{MERGE}0"),
        ] {
            let (r, asked) = reads(2, &["src/a.rs"], &[]);
            let err = r.merge_facts(7, bad, 100, false).unwrap_err();
            assert!(format!("{err:?}").contains(bad), "{err:?}");
            assert!(asked.borrow().is_empty());
            assert!(r.git.calls.borrow().is_empty());
            let git = LocalGit::new(PathBuf::from("/does/not/exist"));
            for e in [
                git.parents(bad).unwrap_err(),
                git.changed_files(bad).unwrap_err(),
            ] {
                assert!(format!("{e:?}").contains(bad), "{e:?}");
            }
        }
    }

    #[test]
    fn the_git_commands_are_pinned() {
        assert_eq!(fetch_args(), ["fetch", "-q", "origin", "main"]);
        assert_eq!(
            parents_args(MERGE),
            [
                "rev-list",
                "--parents",
                "-n",
                "1",
                "--end-of-options",
                MERGE
            ]
        );
        assert_eq!(
            diff_args(MERGE),
            [
                "-c",
                "core.quotePath=false",
                "diff",
                "--no-renames",
                "--name-only",
                "--end-of-options",
                &format!("{MERGE}^1"),
                MERGE
            ]
        );
    }

    #[test]
    fn the_pinned_git_commands_run_in_a_real_repository() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "a"]);
        run(&["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "b"]);
        run(&["checkout", "-q", "main"]);
        run(&["merge", "-q", "--no-ff", "-m", "m", "side"]);
        let sha = run(&["rev-parse", "HEAD"]);
        let git = LocalGit::new(dir.path().to_path_buf());
        assert_eq!(git.parents(&sha).unwrap(), 2);
        assert_eq!(git.changed_files(&sha).unwrap(), ["b.txt"]);
    }

    #[test]
    fn fetch_comes_first_and_parents_only_reads_parents() {
        let (r, _) = reads(2, &["src/a.rs"], &[(RUN_LIST, "[]")]);
        r.merge_facts(7, MERGE, 100, false).unwrap();
        assert_eq!(
            *r.git.calls.borrow(),
            [
                "fetch".to_string(),
                format!("parents {MERGE}"),
                format!("files {MERGE}")
            ]
        );
    }

    #[test]
    fn an_empty_file_list_is_an_error() {
        let (r, _) = reads(2, &[], &[]);
        assert!(r.merge_facts(7, MERGE, 100, false).is_err());
        let (r, _) = reads(1, &[], &[(FILES_API, "")]);
        assert!(r.merge_facts(7, MERGE, 100, false).is_err());
    }

    #[test]
    fn a_gh_failure_in_merge_facts_is_an_error() {
        let (r, _) = reads(2, &["src/a.rs"], &[]);
        assert!(r.merge_facts(7, MERGE, 100, false).is_err());
        let list = format!("[{}]", run_json(1, MERGE, "2026-12-01T10:00:00Z"));
        let (r, _) = reads(2, &["src/a.rs"], &[(RUN_LIST, &list)]);
        assert!(r.merge_facts(7, MERGE, 100, false).is_err());
    }

    #[test]
    fn a_merged_pr_without_a_sha_is_an_error() {
        let key = "pr view 7 --repo o/r --json state,mergeCommit,mergedAt --jq {state, sha: .mergeCommit.oid, mergedAt}";
        let (r, _) = reads(
            2,
            &[],
            &[(
                key,
                r#"{"state":"MERGED","sha":null,"mergedAt":"2026-12-01T10:00:00Z"}"#,
            )],
        );
        assert!(r.merged_pr(7).is_err());
    }

    #[test]
    fn a_merged_pr_without_a_merge_time_is_an_error() {
        let key = "pr view 7 --repo o/r --json state,mergeCommit,mergedAt --jq {state, sha: .mergeCommit.oid, mergedAt}";
        let (r, _) = reads(
            2,
            &[],
            &[(key, r#"{"state":"MERGED","sha":"abc","mergedAt":null}"#)],
        );
        assert!(r.merged_pr(7).is_err());
    }

    #[test]
    fn a_healthy_own_run_reads_no_later_run() {
        let list = format!(
            "[{},{}]",
            run_json(2, "other", "2026-12-01T11:00:00Z"),
            run_json(1, MERGE, "2026-12-01T10:00:00Z")
        );
        let j1 = jobs_key(1);
        let (r, asked) = reads(
            2,
            &["src/a.rs"],
            &[
                (RUN_LIST, &list),
                (
                    &j1,
                    "Build for deploy: success\nDeploy to Railway: success\n",
                ),
            ],
        );
        let facts = r.merge_facts(7, MERGE, 100, false).unwrap();
        assert!(facts.later_deploying.is_none());
        assert!(!asked.borrow().contains(&jobs_key(2)));
        // The nothing-to-deploy shape needs no later run either.
        let (r, asked) = reads(
            2,
            &["src/a.rs"],
            &[
                (RUN_LIST, &list),
                (
                    &j1,
                    "Changes: success\nBuild for deploy: skipped\nDeploy to Railway: skipped\n",
                ),
            ],
        );
        assert!(
            r.merge_facts(7, MERGE, 100, false)
                .unwrap()
                .later_deploying
                .is_none()
        );
        assert!(!asked.borrow().contains(&jobs_key(2)));
    }
}
