//! The overview page: projects, limits and who is waited for.

use serde::{Deserialize, Serialize};

use crate::{Fresh, Waiting};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub fresh: Fresh,
    pub projects: Vec<ProjectSummary>,
    pub limits: Limits,
    pub waiting: Vec<WaitingRow>,
    /// Issues of projects the GUI configuration does not list. Older JSON without it reads as 0.
    #[serde(default)]
    pub unlisted_issues: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub name: String,
    pub product: String,
    pub paused: bool,
    pub in_flight: u32,
    pub prs_awaiting: u32,
    pub waiting: u32,
    pub now: Vec<NowItem>,
}

/// One issue a loop is working on now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NowItem {
    pub key: String,
    /// The issue's title, when the store has one.
    pub title: Option<String>,
    /// Where the issue is, as a phrase ("to build").
    pub what: String,
    /// The task within that phase: a gate or station running now ("green gate running"), else the last station's
    /// outcome ("testwriter failed"); none when nothing has run for the issue.
    pub task: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// One per product, in the catalog's order.
    pub products: Vec<ProductLimits>,
    pub merging: Option<MergingNote>,
    /// `None`: not recorded yet.
    pub heavy_builds: Option<Counted>,
}

/// A product's issues in flight and PRs awaiting approval, against its primary repository's caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductLimits {
    pub product: String,
    pub in_flight: Counted,
    pub prs_awaiting: Counted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counted {
    pub used: u32,
    pub of: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergingNote {
    pub held: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingRow {
    pub key: String,
    pub project: String,
    pub title: Option<String>,
    pub what: Waiting,
    pub detail: String,
}
