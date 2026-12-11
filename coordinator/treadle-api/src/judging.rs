//! A judging run with no result (never a failed-test count).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgingRun {
    pub key: String,
    pub project: String,
    pub at: i64,
    pub reason: String,
    pub attempt: u32,
    pub of: u32,
}
