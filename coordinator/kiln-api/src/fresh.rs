//! How fresh the stored view is, from the newest decision.

use serde::{Deserialize, Serialize};

/// When the data was last written, and whether that is too long ago.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fresh {
    /// The newest `decisions.at`, if any.
    pub as_of: Option<i64>,
    pub stale: bool,
}

/// Stale when the newest decision is older than `stale_after_secs`, or absent.
pub fn fresh(newest_decision_at: Option<i64>, now: i64, stale_after_secs: i64) -> Fresh {
    let stale = newest_decision_at.is_none_or(|at| now - at > stale_after_secs);
    Fresh {
        as_of: newest_decision_at,
        stale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_is_stale_when_older_than_the_threshold_or_absent() {
        assert_eq!(
            fresh(None, 10_000, 1800),
            Fresh {
                as_of: None,
                stale: true
            }
        );
        let now = 10_000;
        assert_eq!(
            fresh(Some(now - 1799), now, 1800),
            Fresh {
                as_of: Some(now - 1799),
                stale: false
            }
        );
        assert_eq!(
            fresh(Some(now - 1800), now, 1800),
            Fresh {
                as_of: Some(now - 1800),
                stale: false
            }
        );
        assert_eq!(
            fresh(Some(now - 1801), now, 1800),
            Fresh {
                as_of: Some(now - 1801),
                stale: true
            }
        );
    }
}
