//! The overview page: projects, limits and who is waited for.

use serde::{Deserialize, Serialize};

use crate::{Fresh, Waiting};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub fresh: Fresh,
    #[serde(default)]
    pub progress: Option<Progress>,
    pub projects: Vec<ProjectSummary>,
    pub limits: Limits,
    pub waiting: Vec<WaitingRow>,
    /// What a person should look at: places this build does not know, judging with no result. Older JSON without it
    /// reads as empty.
    #[serde(default)]
    pub check: Vec<AttentionRow>,
    /// What is held up and needs nobody: a provider's usage limit. Older JSON without it reads as empty.
    #[serde(default)]
    pub no_action: Vec<AttentionRow>,
    /// Issues that reached Done lately, newest first. Older JSON without it reads as empty.
    #[serde(default)]
    pub completed: Vec<CompletedRow>,
    /// The monthly figures `kiln-runtime metrics` stored, oldest month first. Older JSON without it reads as empty.
    #[serde(default)]
    pub metrics: Vec<MetricsRow>,
    /// Issues of projects the workbench configuration does not list. Older JSON without it reads as 0.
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

/// An issue that reached Done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedRow {
    pub key: String,
    pub project: String,
    pub title: Option<String>,
    /// When the line first saw it done, in Unix seconds.
    pub at: i64,
}

/// One month of the delivery figures, as `kiln-runtime metrics` computes and stores them (`metrics_months`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsRow {
    /// `2026-12`, in UTC.
    pub month: String,
    /// Work items that ended (their last move to Done) in the month and whose history was read.
    pub requests: u32,
    /// Lead time, creation to the last Done, in seconds.
    pub lead_median_s: i64,
    pub lead_p90_s: i64,
    /// Feature work items done in the month, whose lead time (their `request` record to their last Done) is apart from the
    /// requests': they are not among `requests`. Older JSON without it reads as 0.
    #[serde(default)]
    pub features: u32,
    #[serde(default)]
    pub feature_lead_median_s: i64,
    /// Time waiting for a person, as a share (0 to 1) of lead time.
    pub human_wait_share: f64,
    /// The share (0 to 1) of the month's deployed batches that failed: `failed_batches` of `batches`. `None` when no batch
    /// was deployed (or failed its deploy) in the month. JSON stored before it was a share of batches reads as it was.
    pub change_failure_rate: Option<f64>,
    /// The batches that belong to the month: deployed in it, or failed their deploy and were never deployed. Older JSON
    /// without it reads as 0.
    #[serde(default)]
    pub batches: u32,
    /// How many of `batches` failed. Older JSON without it reads as 0.
    #[serde(default)]
    pub failed_batches: u32,
    /// How many of the requests had their waiting time measured from the built line's states (`Plan Review`, `In Review`,
    /// `Handed Back`) and how many from past work's `In Review` and wait labels. Older JSON without them reads as 0.
    #[serde(default)]
    pub built_line: u32,
    #[serde(default)]
    pub past_work: u32,
    pub hand_backs: u32,
    /// Each reason and how often it was given, most often first. Text the tracker holds: show it as text only.
    pub hand_back_reasons: Vec<(String, u32)>,
    /// Work items that ended in the month and were not counted because their history could not be read.
    pub left_out: u32,
    /// What the exploratory runs of the month found. Older JSON without it reads as none.
    #[serde(default)]
    pub explore: ExploreFigures,
}

/// One month of the exploratory runs' figures: the runs that finished in it, and the bugs they filed in it, judged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExploreFigures {
    /// Runs that finished in the month.
    pub runs: u32,
    /// What those runs' sessions proposed.
    pub candidates: u32,
    /// What the replays showed twice.
    pub reproduced: u32,
    /// What was filed in `Bug review`.
    pub filed: u32,
    /// Of the bugs filed in the month: moved out of `Bug review` by a person (to `To triage` or beyond).
    pub valid: u32,
    /// Of the bugs filed in the month: cancelled.
    pub rejected: u32,
}

impl ExploreFigures {
    /// Whether no run finished and no bug was filed in the month.
    pub fn is_empty(&self) -> bool {
        *self == ExploreFigures::default()
    }
}

/// A row that points somewhere.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionRow {
    pub key: Option<String>,
    pub title: String,
    pub detail: String,
    pub link: Link,
}

/// A link inside the app; `href` is a hash route such as `#/issue/CLM-904`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    pub href: String,
}

/// Scheduler liveness and work outcomes are independent observations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub heartbeat_age_s: Option<i64>,
    pub stopped_at: Option<i64>,
    pub last_sweep: Option<i64>,
    pub implementation: Option<ImplementationPass>,
    pub stalled: Vec<StalledIssue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementationPass {
    pub ended_at: i64,
    pub advanced: u32,
    pub handed_back: u32,
    pub stopped_on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StalledIssue {
    pub key: String,
    pub title: Option<String>,
    pub project: String,
    pub phase: String,
    pub last_success: Option<(String, i64)>,
    pub station: String,
    pub failures: u32,
    pub detail: String,
    pub ended_at: i64,
}
