//! The pipeline of every product, or of one: its issues in its phases' columns, each phase with its loop's latest run.

use serde::{Deserialize, Serialize};

use crate::{Column, Fresh, Owner, PlaceName, RunSummary};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pipeline {
    pub fresh: Fresh,
    /// The product shown; `None` is all of them.
    pub product: Option<String>,
    /// Every product, for the filter.
    pub products: Vec<String>,
    pub columns: Vec<PipelineColumn>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineColumn {
    pub column: Column,
    /// The phase's loop's newest recorded run; always `None` for a column that is no phase.
    pub last_run: Option<RunSummary>,
    pub cards: Vec<IssueCard>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueCard {
    #[serde(default)]
    pub stalled: bool,
    pub key: String,
    pub product: String,
    pub project: String,
    pub title: Option<String>,
    pub place: PlaceName,
    pub owner: Owner,
    pub pr: Option<PrRef>,
    pub at: i64,
    pub waits_for: Option<String>,
    /// The issue's newest recorded loop run, of any phase.
    pub last_run: Option<RunSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrRef {
    pub number: u64,
    pub head: String,
}
