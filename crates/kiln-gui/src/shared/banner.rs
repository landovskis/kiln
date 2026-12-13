//! The freshness banner every screen shows from its `Fresh`.

use kiln_api::Fresh;

use crate::shared::time;

/// The warning shown when the line has recorded nothing for a while.
pub const STALE_WARNING: &str =
    "The line has not recorded anything for a while. What you see may be old.";

/// What the banner says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freshness {
    /// "Last recorded 2024-02-29 13:52 UTC" (UTC) or "Nothing recorded yet".
    pub text: String,
    /// Present when the data is stale.
    pub warning: Option<&'static str>,
}

impl Freshness {
    /// Adds the stale warning when the page itself has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> Freshness {
        if aged {
            self.warning = Some(STALE_WARNING);
        }
        self
    }
}

pub fn freshness(fresh: &Fresh) -> Freshness {
    let text = match fresh.as_of {
        Some(at) => format!("Last recorded {}", time::utc_text(at)),
        None => "Nothing recorded yet".to_string(),
    };
    Freshness {
        text,
        warning: fresh.stale.then_some(STALE_WARNING),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_data_says_when_it_was_last_recorded() {
        let f = freshness(&Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        });
        assert_eq!(
            f,
            Freshness {
                text: "Last recorded 2024-02-29 13:52 UTC".into(),
                warning: None
            }
        );
    }

    #[test]
    fn stale_data_adds_the_warning() {
        let f = freshness(&Fresh {
            as_of: Some(1_709_214_720),
            stale: true,
        });
        assert_eq!(f.text, "Last recorded 2024-02-29 13:52 UTC");
        assert_eq!(f.warning, Some(STALE_WARNING));
    }

    #[test]
    fn nothing_recorded_is_stale_and_says_so() {
        let f = freshness(&Fresh {
            as_of: None,
            stale: true,
        });
        assert_eq!(f.text, "Nothing recorded yet");
        assert_eq!(f.warning, Some(STALE_WARNING));
    }

    #[test]
    fn aging_adds_the_stale_warning_and_never_removes_one() {
        let fresh = freshness(&Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        });
        assert_eq!(fresh.clone().aged(false).warning, None);
        assert_eq!(fresh.aged(true).warning, Some(STALE_WARNING));
        let stale = freshness(&Fresh {
            as_of: Some(1_709_214_720),
            stale: true,
        });
        assert_eq!(stale.aged(false).warning, Some(STALE_WARNING));
    }
}
