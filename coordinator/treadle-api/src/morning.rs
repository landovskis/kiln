//! The morning page.

use serde::{Deserialize, Serialize};

use crate::{AttentionRow, Fresh, Limits};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Morning {
    pub fresh: Fresh,
    pub summary: String,
    pub totals: Limits,
    pub start_here: Vec<AttentionRow>,
    pub since: Vec<TimelineEntry>,
    pub today: Vec<TimelineEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub at: i64,
    pub text: String,
}
