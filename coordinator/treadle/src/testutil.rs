//! Fixtures and fake sources for tests. The fakes record every call, so a test
//! can show that only reads happened.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use treadle_core::facts::{IssueKey, RawIssue, WorktreeFacts};
use treadle_core::place::PlaceConfig;

use crate::config::{Config, ProjectConfig};
use crate::source::{BranchPrs, GitSource, IssueSource, PrSource, SourceError};

pub fn project(id: &str, paused: bool) -> ProjectConfig {
    ProjectConfig { name: format!("name-{id}"), linear_project_id: id.to_string(), team: "Cityloom".to_string(), paused }
}

pub fn project_in(id: &str, team: &str) -> ProjectConfig {
    ProjectConfig { team: team.to_string(), ..project(id, false) }
}

pub fn config(projects: Vec<ProjectConfig>) -> Config {
    Config {
        repo: "o/r".to_string(),
        allowed_authors: vec![],
        place: PlaceConfig {
            intake: "Todo".to_string(),
            fallback: vec!["Triage".to_string(), "Backlog".to_string()],
            working: "In Progress".to_string(),
            review: "In Review".to_string(),
            closed: vec!["Done".to_string(), "Canceled".to_string(), "Duplicate".to_string()],
            wait_labels: vec!["S-needs-review".to_string()],
        },
        caps_in_flight: 5,
        caps_awaiting_approval: 3,
        rounds_accept: 3,
        worktrees: PathBuf::from("w"),
        projects,
        db_path: PathBuf::from("db"),
        linear_token_file: PathBuf::from("t"),
    }
}

pub fn issue(n: u32, state: &str, project_id: Option<&str>) -> RawIssue {
    RawIssue {
        key: IssueKey { repo: "o/r".to_string(), identifier: format!("CLM-{n}") },
        title: format!("Title {n}"),
        state: state.to_string(),
        labels: vec![],
        project_id: project_id.map(str::to_string),
        branch: format!("factory/clm-{n}"),
        comments: vec![],
    }
}

#[derive(Default)]
pub struct FakeIssues {
    /// What the team's read answers: every issue of the team, whatever its project.
    pub by_team: HashMap<String, Result<Vec<RawIssue>, SourceError>>,
    pub calls: RefCell<Vec<String>>,
}

impl IssueSource for FakeIssues {
    fn issues_for_team(&self, team: &str, states: &[String], done_state: &str, done_since: i64) -> Result<Vec<RawIssue>, SourceError> {
        self.calls.borrow_mut().push(format!("issues_for_team {team} {} done {done_state} since {done_since}", states.join(",")));
        self.by_team.get(team).cloned().unwrap_or(Ok(vec![]))
    }
}

#[derive(Default)]
pub struct FakeOthers {
    pub calls: RefCell<Vec<String>>,
    /// Branches that have a merged factory PR.
    pub merged: HashSet<String>,
    /// Issue identifiers whose worktree cannot be read.
    pub failing_worktrees: HashSet<String>,
}

impl PrSource for FakeOthers {
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
        self.calls.borrow_mut().push(format!("prs_for_branch {branch}"));
        Ok(BranchPrs { pr: None, merged: self.merged.contains(branch) })
    }
}

impl GitSource for FakeOthers {
    fn worktree(&self, identifier: &str) -> Result<Option<WorktreeFacts>, SourceError> {
        self.calls.borrow_mut().push(format!("worktree {identifier}"));
        if self.failing_worktrees.contains(identifier) {
            return Err(SourceError::Command(format!("{identifier} is not a repository")));
        }
        Ok(None)
    }
}
