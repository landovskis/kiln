//! The read-only sources of placement's facts. Shadow mode writes nothing, so
//! these traits have read methods only.

use std::fmt;
use std::path::Path;
use std::time::Duration;

pub use kiln_core::code_host::{BranchPrs, PrSource};
use kiln_core::facts::{IssueFacts, PrFacts, RawIssue, WorktreeFacts};
use kiln_core::record::parse_record;
pub use kiln_core::tracker::{
    SourceError, TeamLister, TeamWorkItem as TeamIssue, WorkItemReader as IssueReader, WorkItemSource as IssueSource, WorkItemText as IssueText,
};

/// A credential. It has no `Display`, and its `Debug` never shows the value. Read from a file it is known to be a
/// valid HTTP header value.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    pub(crate) fn new(value: String) -> SecretString {
        SecretString(value)
    }

    /// Reads a credential from a file, without its trailing newline. The
    /// error never holds the file's content.
    pub fn from_file(path: &Path) -> Result<SecretString, SourceError> {
        let text = std::fs::read_to_string(path).map_err(|e| SourceError::Command(format!("{} cannot be read: {e}", path.display())))?;
        SecretString::checked(path, &text).map_err(SourceError::Command)
    }

    /// As [`SecretString::from_file`], for a file only its owner may reach (mode 0600 or 0400): the handle opened is
    /// the one judged and read (`read_secret_0600`). The error never holds the file's content.
    pub fn from_owner_only_file(path: &Path) -> Result<SecretString, String> {
        let bytes = crate::config::daemon::read_secret_0600(path)?;
        let text = String::from_utf8(bytes).map_err(|_| format!("secret file {} is not UTF-8 text", path.display()))?;
        SecretString::checked(path, &text)
    }

    /// `text` without its surrounding white space, refused when empty or when it is no HTTP header value.
    fn checked(path: &Path, text: &str) -> Result<SecretString, String> {
        let value = text.trim().to_string();
        if value.is_empty() {
            return Err(format!("{} is empty", path.display()));
        }
        // Every credential is sent as an HTTP header value, which may not hold control characters other than tab.
        if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(format!("{} holds a control character", path.display()));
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

pub trait GitSource {
    /// The issue's worktree; `None` when there is none.
    fn worktree(&self, identifier: &str) -> Result<Option<WorktreeFacts>, SourceError>;
}

/// An issue with what the other sources know, comments parsed into records.
pub fn to_facts(raw: &RawIssue, pr: Option<PrFacts>, merged_pr: bool, wt: Option<WorktreeFacts>) -> IssueFacts {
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
pub fn with_retries(pause: Duration, mut attempt: impl FnMut() -> Result<String, SourceError>) -> Result<String, SourceError> {
    let mut tries = 1;
    loop {
        match attempt() {
            Err(SourceError::Command(text)) if tries < TRIES && (text.contains("cannot lock ref") || text.contains("index.lock")) => {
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
        fn work_items_for_team(&self, _: &str, _: &[String], _: &str, _: i64) -> Result<Vec<RawIssue>, SourceError> {
            Ok(vec![])
        }
    }
    impl PrSource for Reads {
        fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
            Ok(BranchPrs { pr: None, merged: false })
        }
    }
    impl GitSource for Reads {
        fn worktree(&self, _: &str) -> Result<Option<WorktreeFacts>, SourceError> {
            Ok(None)
        }
    }

    #[test]
    fn the_traits_have_no_write_method() {
        assert!(Reads.work_items_for_team("t", &[], "Done", 0).unwrap().is_empty());
        assert_eq!(Reads.prs_for_branch("b").unwrap(), BranchPrs { pr: None, merged: false });
        assert_eq!(Reads.worktree("CLM-1").unwrap(), None);
    }

    #[test]
    fn to_facts_parses_every_comment() {
        let raw = RawIssue {
            key: IssueKey { repo: "o/r".into(), identifier: "CLM-1".into() },
            title: "t".into(),
            state: "Todo".into(),
            labels: vec!["x".into()],
            project_id: Some("p".into()),
            branch: "b".into(),
            comments: vec![
                Comment { id: "1".into(), author: "a".into(), created_at: 1, body: "**Factory · plan**\nsteps".into() },
                Comment { id: "2".into(), author: "a".into(), created_at: 2, body: "just talk".into() },
            ],
            has_sub_issues: false,
        };
        let facts = to_facts(&raw, None, true, None);
        assert_eq!(facts.records.len(), 1);
        assert!(facts.merged_pr);
        assert_eq!(facts.state, "Todo");
    }

    #[test]
    fn a_secret_file_with_a_control_character_is_refused_without_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "sk-made-up\u{1}key\n").unwrap();
        let err = SecretString::from_file(&path).unwrap_err().to_string();
        assert!(!err.contains("sk-made-up"), "{err}");
        std::fs::write(&path, "sk-made-up\tkey\n").unwrap();
        assert_eq!(SecretString::from_file(&path).unwrap().expose(), "sk-made-up\tkey");
    }

    #[test]
    fn a_secret_is_redacted_in_debug() {
        let s = SecretString::new("lin_api_abc".into());
        assert!(!format!("{s:?}").contains("lin_api_abc"));
    }
}
