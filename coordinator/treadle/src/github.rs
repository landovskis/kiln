//! GitHub, read through `gh api`. The factory acts as an App, so a factory PR
//! is one whose head is the issue's branch and whose author is a bot.

use std::process::Command;

use serde_json::Value;
use treadle_core::facts::PrFacts;

use crate::source::{BranchPrs, PrSource, SourceError};

/// Runs `gh` with the arguments and gives its standard output. A trait so
/// tests can feed recorded JSON without running `gh`.
pub trait GhRunner {
    fn run(&self, args: &[String]) -> Result<String, SourceError>;
}

impl<F: Fn(&[String]) -> Result<String, SourceError>> GhRunner for F {
    fn run(&self, args: &[String]) -> Result<String, SourceError> {
        self(args)
    }
}

/// The real `gh`; it inherits the `GH_TOKEN` environment the person sets up.
pub struct Gh;

impl GhRunner for Gh {
    fn run(&self, args: &[String]) -> Result<String, SourceError> {
        let output = Command::new("gh").args(args).output().map_err(|e| SourceError::Command(format!("gh cannot be run: {e}")))?;
        if !output.status.success() {
            return Err(SourceError::Command(format!("gh {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim())));
        }
        String::from_utf8(output.stdout).map_err(|e| SourceError::Malformed(e.to_string()))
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
        let endpoint = format!("repos/{}/pulls?head={owner}:{branch}&state=all&per_page=100", self.repo);
        let text = self.runner.run(&["api".to_string(), endpoint])?;
        let list: Value = serde_json::from_str(&text).map_err(|e| SourceError::Malformed(format!("gh answered with invalid JSON: {e}")))?;
        let prs = list.as_array().ok_or_else(|| SourceError::Malformed("gh did not answer with a list".to_string()))?;
        Ok(prs
            .iter()
            .filter(|pr| pr.pointer("/head/ref").and_then(Value::as_str) == Some(branch) && pr.pointer("/user/type").and_then(Value::as_str) == Some("Bot"))
            .cloned()
            .collect())
    }
}

impl<R: GhRunner> PrSource for GitHub<R> {
    /// One `gh api` call answers both: the open factory PR if there is one,
    /// else the latest by number; and whether any factory PR was merged.
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
        let mut prs = self.factory_prs(branch)?;
        let merged = prs.iter().any(|pr| pr.get("merged_at").is_some_and(|m| !m.is_null()));
        prs.sort_by_key(|pr| (pr.get("state").and_then(Value::as_str) == Some("open"), pr.get("number").and_then(Value::as_u64)));
        let Some(pr) = prs.last() else { return Ok(BranchPrs { pr: None, merged }) };
        let field = |p: &str| SourceError::Malformed(format!("a pull request has no {p}"));
        let pr = PrFacts {
            number: pr.get("number").and_then(Value::as_u64).ok_or_else(|| field("number"))?,
            open: pr.get("state").and_then(Value::as_str) == Some("open"),
            head: pr.pointer("/head/sha").and_then(Value::as_str).ok_or_else(|| field("head sha"))?.to_string(),
        };
        Ok(BranchPrs { pr: Some(pr), merged })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BRANCH: &str = "alex/clm-12-show-the-bus-stops";

    fn pr(number: u64, state: &str, user_type: &str, merged: bool, sha: &str) -> Value {
        json!({"number": number, "state": state, "user": {"type": user_type}, "head": {"ref": BRANCH, "sha": sha},
               "merged_at": if merged { json!("2026-12-01T10:00:00Z") } else { Value::Null }})
    }

    fn github(prs: Vec<Value>, asked: std::rc::Rc<std::cell::RefCell<Vec<String>>>) -> GitHub<impl GhRunner> {
        let text = Value::Array(prs).to_string();
        GitHub::new("o/r".into(), move |args: &[String]| {
            asked.borrow_mut().extend(args.iter().cloned());
            Ok(text.clone())
        })
    }

    #[test]
    fn a_pr_whose_author_is_not_a_bot_is_not_a_factory_pr() {
        let asked = Default::default();
        let gh = github(vec![pr(7, "open", "User", false, "aaa")], std::rc::Rc::clone(&asked));
        assert_eq!(gh.prs_for_branch(BRANCH).unwrap(), BranchPrs { pr: None, merged: false });
        assert_eq!(asked.borrow()[0], "api");
        assert_eq!(asked.borrow()[1], format!("repos/o/r/pulls?head=o:{BRANCH}&state=all&per_page=100"));
    }

    #[test]
    fn the_open_bot_pr_wins_and_a_merged_one_is_seen() {
        let gh = github(vec![pr(5, "closed", "Bot", true, "old"), pr(9, "open", "Bot", false, "new"), pr(11, "open", "User", false, "x")], Default::default());
        let answer = gh.prs_for_branch(BRANCH).unwrap();
        assert_eq!(answer.pr, Some(PrFacts { number: 9, open: true, head: "new".into() }));
        assert!(answer.merged);
    }

    #[test]
    fn a_closed_unmerged_pr_is_not_merged() {
        let gh = github(vec![pr(5, "closed", "Bot", false, "old")], Default::default());
        assert_eq!(gh.prs_for_branch(BRANCH).unwrap(), BranchPrs { pr: Some(PrFacts { number: 5, open: false, head: "old".into() }), merged: false });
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
        assert_eq!(answer, BranchPrs { pr: Some(PrFacts { number: 5, open: false, head: "old".into() }), merged: true });
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn a_failing_gh_is_an_error() {
        let gh = GitHub::new("o/r".into(), |_: &[String]| Err(SourceError::Command("gh failed".into())));
        assert!(gh.prs_for_branch(BRANCH).is_err());
    }
}
