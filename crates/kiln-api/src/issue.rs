//! One issue: its history, attempts and deploy.

use serde::{Deserialize, Serialize};

use crate::{Fresh, Owner, PlaceName, RunSummary};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    #[serde(default)]
    pub stalled: bool,
    /// Index in attempts of the failure blocking this issue in its current repository.
    #[serde(default)]
    pub stalled_attempt: Option<usize>,
    #[serde(default)]
    pub running: Option<String>,
    pub fresh: Fresh,
    pub key: String,
    pub project: String,
    pub product: String,
    pub title: Option<String>,
    pub state: Option<String>,
    pub place_history: Vec<PlacePoint>,
    pub attempts: Vec<Attempt>,
    pub deploy_actions: Vec<DeployStep>,
    /// The issue's recorded loop runs, newest first. Older JSON without it reads as none.
    #[serde(default)]
    pub runs: Vec<RunSummary>,
    pub records_note: String,
    pub hidden_tests: HiddenTestsAccess,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacePoint {
    pub at: i64,
    pub place: PlaceName,
    pub owner: Owner,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployStep {
    pub at: i64,
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub station: String,
    pub provider: String,
    pub model: Option<String>,
    pub outcome: AttemptOutcome,
    pub detail: String,
    pub started_at: i64,
    pub ended_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptOutcome {
    Succeeded,
    LimitReached,
    LoginError,
    Failed,
    /// Only from the judging source, never from a station row.
    NoResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HiddenTestsAccess {
    Unavailable,
    NeedsToken,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_result_is_not_a_failed_attempt() {
        assert_ne!(AttemptOutcome::NoResult, AttemptOutcome::Failed);
        assert_ne!(serde_json::to_string(&AttemptOutcome::NoResult).unwrap(), serde_json::to_string(&AttemptOutcome::Failed).unwrap());
    }
}
