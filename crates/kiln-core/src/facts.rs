//! What the coordinator knows about an issue: the facts `place` reads.

use std::collections::BTreeSet;

use crate::record::{Comment, Record};

/// An issue of a repository. The identifier is the full `CLM-<n>`, never the
/// bare number.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IssueKey {
    pub repo: String,
    pub identifier: String,
}

/// The issue's worktree on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFacts {
    pub head: String,
    pub commits_after_base: bool,
    pub history: BTreeSet<String>,
    pub red_trailer: bool,
    /// Whether the head itself carries the red line: nothing is built on the red commit yet.
    pub head_is_red: bool,
}

/// The issue's factory PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFacts {
    pub number: u64,
    pub open: bool,
    pub head: String,
}

/// Everything `place` reads about one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueFacts {
    pub key: IssueKey,
    pub state: String,
    pub labels: Vec<String>,
    pub records: Vec<Record>,
    pub worktree: Option<WorktreeFacts>,
    pub pr: Option<PrFacts>,
    pub merged_pr: bool,
}

/// What a source returns, before the comments are parsed into records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawIssue {
    pub key: IssueKey,
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    pub project_id: Option<String>,
    pub branch: String,
    pub comments: Vec<Comment>,
    /// A parent of other work items.
    pub has_sub_issues: bool,
}
