//! One project's line: its issues by column.

use serde::{Deserialize, Serialize};

use crate::{Column, Fresh, Owner, PlaceName};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub fresh: Fresh,
    pub project: String,
    pub columns: Vec<LineColumn>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineColumn {
    pub column: Column,
    pub cards: Vec<IssueCard>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueCard {
    pub key: String,
    pub title: Option<String>,
    pub place: PlaceName,
    pub owner: Owner,
    pub pr: Option<PrRef>,
    pub at: i64,
    pub waits_for: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrRef {
    pub number: u64,
    pub head: String,
}
