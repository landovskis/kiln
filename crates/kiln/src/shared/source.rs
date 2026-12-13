//! The read-only sources of placement's facts. Shadow mode writes nothing, so
//! these traits have read methods only.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use kiln_core::facts::{IssueFacts, PrFacts, RawIssue, WorktreeFacts};
use kiln_core::record::{Comment, parse_record};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The request could not be made or answered.
    Transport(String),
    /// The service answered with an error status.
    Status(u16),
    /// The answer was not what the source expects.
    Malformed(String),
    /// A command (`gh`, `git`) failed.
    Command(String),
    /// What was asked for is not there (a Linear team no name matches); said as it is.
    NotFound(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::Transport(m) => write!(f, "request failed: {m}"),
            SourceError::Status(s) => write!(f, "the service answered with status {s}"),
            SourceError::Malformed(m) => write!(f, "unexpected answer: {m}"),
            SourceError::Command(m) => write!(f, "command failed: {m}"),
            SourceError::NotFound(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for SourceError {}

/// A credential. It has no `Display`, and its `Debug` never shows the value.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    pub(crate) fn new(value: String) -> SecretString {
        SecretString(value)
    }

    /// Reads a credential from a file, without its trailing newline. The
    /// error never holds the file's content.
    pub fn from_file(path: &Path) -> Result<SecretString, SourceError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| SourceError::Command(format!("{} cannot be read: {e}", path.display())))?;
        let value = text.trim().to_string();
        if value.is_empty() {
            return Err(SourceError::Command(format!("{} is empty", path.display())));
        }
        Ok(SecretString(value))
    }

    /// The value, for the one place that sends it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

pub trait IssueSource {
    /// Every issue of the Linear team (by name) that is in one of `states`, or
    /// in the `done_state` and was updated at or after `done_since` (seconds
    /// since the Unix epoch), each with its Linear project, if any. Issues of
    /// other projects, or of none, are returned too: the caller routes them.
    fn issues_for_team(
        &self,
        team: &str,
        states: &[String],
        done_state: &str,
        done_since: i64,
    ) -> Result<Vec<RawIssue>, SourceError>;
}

/// An issue as a station is shown it: its text and labels, nothing about where it is in the factory's flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueText {
    pub identifier: String,
    pub title: String,
    /// Empty when the issue has no description.
    pub description: String,
    pub labels: Vec<String>,
    pub comments: Vec<Comment>,
}

/// Reads issues for a station. Read methods only: the triage commands write nothing to Linear.
pub trait IssueReader {
    /// One issue by its identifier (for example `CLM-12`), with every comment.
    fn issue(&self, identifier: &str) -> Result<IssueText, SourceError>;
    /// The most recently created `limit` issues of the team (by name) that carry at least one of `labels`, newest first.
    fn recent_with_labels(
        &self,
        team: &str,
        labels: &[String],
        limit: usize,
    ) -> Result<Vec<IssueText>, SourceError>;
}

/// What GitHub knows of a branch's factory PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPrs {
    /// The factory PR of the branch: the open one if there is one.
    pub pr: Option<PrFacts>,
    /// Whether a factory PR of the branch was merged.
    pub merged: bool,
}

pub trait PrSource {
    /// Both answers for the branch, from one read.
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError>;
}

pub trait GitSource {
    /// The issue's worktree; `None` when there is none.
    fn worktree(&self, identifier: &str) -> Result<Option<WorktreeFacts>, SourceError>;
}

/// An issue with what the other sources know, comments parsed into records.
pub fn to_facts(
    raw: &RawIssue,
    pr: Option<PrFacts>,
    merged_pr: bool,
    wt: Option<WorktreeFacts>,
) -> IssueFacts {
    IssueFacts {
        key: raw.key.clone(),
        state: raw.state.clone(),
        labels: raw.labels.clone(),
        records: raw.comments.iter().filter_map(parse_record).collect(),
        worktree: wt,
        pr,
        merged_pr,
    }
}

/// Tries a git command takes when the main checkout is locked.
const TRIES: usize = 5;

/// Runs the command again, `pause` apart, while it fails on a lock (`cannot
/// lock ref`, `index.lock`), up to five tries; any other error returns at once.
pub fn with_retries(
    pause: Duration,
    mut attempt: impl FnMut() -> Result<String, SourceError>,
) -> Result<String, SourceError> {
    let mut tries = 1;
    loop {
        match attempt() {
            Err(SourceError::Command(text))
                if tries < TRIES
                    && (text.contains("cannot lock ref") || text.contains("index.lock")) =>
            {
                tries += 1;
                std::thread::sleep(pause);
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::facts::IssueKey;
    use kiln_core::record::Comment;

    // Adding a write method to a source trait means changing this test on
    // purpose: each struct implements exactly the methods listed here, so a
    // new required method fails to compile.
    struct Reads;
    impl IssueSource for Reads {
        fn issues_for_team(
            &self,
            _: &str,
            _: &[String],
            _: &str,
            _: i64,
        ) -> Result<Vec<RawIssue>, SourceError> {
            Ok(vec![])
        }
    }
    impl PrSource for Reads {
        fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
            Ok(BranchPrs {
                pr: None,
                merged: false,
            })
        }
    }
    impl GitSource for Reads {
        fn worktree(&self, _: &str) -> Result<Option<WorktreeFacts>, SourceError> {
            Ok(None)
        }
    }

    #[test]
    fn the_traits_have_no_write_method() {
        assert!(
            Reads
                .issues_for_team("t", &[], "Done", 0)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            Reads.prs_for_branch("b").unwrap(),
            BranchPrs {
                pr: None,
                merged: false
            }
        );
        assert_eq!(Reads.worktree("CLM-1").unwrap(), None);
    }

    #[test]
    fn to_facts_parses_every_comment() {
        let raw = RawIssue {
            key: IssueKey {
                repo: "o/r".into(),
                identifier: "CLM-1".into(),
            },
            title: "t".into(),
            state: "Todo".into(),
            labels: vec!["x".into()],
            project_id: Some("p".into()),
            branch: "b".into(),
            comments: vec![
                Comment {
                    id: "1".into(),
                    author: "a".into(),
                    created_at: 1,
                    body: "**Factory · plan**\nsteps".into(),
                },
                Comment {
                    id: "2".into(),
                    author: "a".into(),
                    created_at: 2,
                    body: "just talk".into(),
                },
            ],
        };
        let facts = to_facts(&raw, None, true, None);
        assert_eq!(facts.records.len(), 1);
        assert!(facts.merged_pr);
        assert_eq!(facts.state, "Todo");
    }

    #[test]
    fn a_secret_is_redacted_in_debug() {
        let s = SecretString::new("lin_api_abc".into());
        assert!(!format!("{s:?}").contains("lin_api_abc"));
    }
}
