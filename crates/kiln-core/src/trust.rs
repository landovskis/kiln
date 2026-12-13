//! Whose records count.

use std::collections::BTreeSet;

use crate::record::{Record, RecordKind};

/// The authors whose records count.
pub struct Trust {
    allowed_authors: BTreeSet<String>,
}

impl Trust {
    pub fn new(allowed_authors: impl IntoIterator<Item = String>) -> Trust {
        // A blank author is no author: records without one must never count.
        Trust {
            allowed_authors: allowed_authors
                .into_iter()
                .filter(|a| !a.trim().is_empty())
                .collect(),
        }
    }

    /// Whether `author` (a Linear user id) is an allowed author, so its records count.
    pub fn allows(&self, author: &str) -> bool {
        self.allowed_authors.contains(author)
    }

    /// A record counts when an allowed author wrote it. A `deferred` or
    /// `judging` record counts from anyone, since it only stops.
    pub fn counts(&self, r: &Record) -> bool {
        match r.kind {
            RecordKind::Deferred { .. } | RecordKind::Judging { .. } => true,
            _ => self.allowed_authors.contains(&r.author),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(author: &str, kind: RecordKind) -> Record {
        Record {
            comment_id: "c1".into(),
            author: author.into(),
            created_at: 1,
            kind,
        }
    }

    fn trust() -> Trust {
        Trust::new(["alex".to_string()])
    }

    #[test]
    fn a_record_from_an_unlisted_author_does_not_count() {
        for kind in [
            RecordKind::Plan,
            RecordKind::Accepted { sha: "abc".into() },
            RecordKind::JudgingVoid { sha: "abc".into() },
            RecordKind::Rejected {
                k: 1,
                sha: "abc".into(),
            },
            RecordKind::Green {
                sha: "abc".into(),
                fixes_rejection: vec![],
            },
        ] {
            assert!(!trust().counts(&record("mallory", kind)));
        }
    }

    #[test]
    fn a_listed_author_counts() {
        assert!(trust().counts(&record("alex", RecordKind::Plan)));
        assert!(trust().counts(&record("alex", RecordKind::Accepted { sha: "abc".into() })));
    }

    #[test]
    fn a_deferred_or_judging_header_without_a_sha_counts_from_anyone() {
        for body in [
            "**Factory \u{b7} deferred** because I said so",
            "**Factory \u{b7} judging**",
        ] {
            let r = crate::record::parse_record(&crate::record::Comment {
                id: "c".into(),
                author: "mallory".into(),
                created_at: 1,
                body: body.into(),
            })
            .unwrap();
            assert!(trust().counts(&r));
        }
    }

    #[test]
    fn deferred_and_judging_count_from_anyone() {
        assert!(trust().counts(&record(
            "mallory",
            RecordKind::Deferred { sha: "abc".into() }
        )));
        assert!(trust().counts(&record(
            "mallory",
            RecordKind::Judging { sha: "abc".into() }
        )));
    }

    #[test]
    fn a_record_with_a_blank_author_never_counts() {
        let trust = Trust::new(["".to_string(), "  ".to_string(), "alex".to_string()]);
        assert!(!trust.counts(&record("", RecordKind::Plan)));
        assert!(!trust.counts(&record("  ", RecordKind::Plan)));
        assert!(trust.counts(&record("alex", RecordKind::Plan)));
    }

    #[test]
    fn allows_compares_the_same_user_id_form_as_counts() {
        let trust = Trust::new(["alex".to_string(), "  ".to_string()]);
        assert!(trust.allows("alex"));
        assert!(!trust.allows("mallory"));
        assert!(!trust.allows(""));
        assert!(!trust.allows("  "));
    }
}
