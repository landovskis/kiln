//! The health page: providers, queue, webhooks, sweep and passes.

use serde::{Deserialize, Serialize};

use crate::{Fresh, JudgingRun};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub fresh: Fresh,
    /// Each repository shown, so that a stale screen can be traced to one.
    pub repositories: Vec<RepositoryRecording>,
    pub providers: Vec<ProviderState>,
    pub queue: Vec<QueueRow>,
    pub webhooks: Vec<WebhookState>,
    pub sweep: Option<SweepState>,
    pub passes: Vec<PassNote>,
    pub judging: Vec<JudgingRun>,
    /// Panels with no stored source, each with its reason.
    pub unrecorded: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepositoryRecording {
    pub repo: String,
    /// The last pass that read everything; `None` before the first.
    pub recorded_at: Option<i64>,
    /// That pass is longer ago than the server allows, or there was none.
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderState {
    pub name: String,
    pub state: String,
    pub until: Option<i64>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueRow {
    pub key: String,
    pub project: String,
    pub next_step: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookState {
    pub source: String,
    pub last_delivery: Option<i64>,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepState {
    pub last_at: Option<i64>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassNote {
    pub loop_name: String,
    pub ended_at: i64,
    pub summary: String,
}
