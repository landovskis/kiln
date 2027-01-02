//! A fixture `Overview` shared by the vm and view tests.

use kiln_api::{
    AttentionRow, CompletedRow, Counted, Fresh, Limits, Link, MergingNote, MetricsRow, NowItem, Overview, ProductLimits, ProjectSummary, Running, RunningItem,
    RunningKind, Waiting, WaitingRow,
};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

pub fn row(key: Option<&str>, title: &str, href: &str) -> AttentionRow {
    AttentionRow {
        key: key.map(str::to_string),
        title: title.into(),
        detail: format!("detail of {title}"),
        link: Link { label: format!("Open {title}"), href: href.into() },
    }
}

/// Three projects, one paused; a decide row, an approve row, and a row with no title.
pub fn overview() -> Overview {
    Overview {
        progress: None,
        fresh: Fresh { as_of: Some(1_709_214_720), stale: false },
        projects: vec![
            ProjectSummary {
                name: "cityloom".into(),
                product: "Cityloom".into(),
                paused: false,
                in_flight: 2,
                prs_awaiting: 1,
                waiting: 2,
                now: vec![
                    NowItem {
                        key: "CLM-904".into(),
                        title: Some("Widen the street editor".into()),
                        what: "building".into(),
                        task: Some("testwriter failed".into()),
                    },
                    NowItem { key: "CLM-901".into(), title: None, what: "reviewing".into(), task: None },
                ],
            },
            ProjectSummary { name: "forge".into(), product: "Cityloom".into(), paused: true, in_flight: 0, prs_awaiting: 0, waiting: 0, now: vec![] },
            ProjectSummary {
                name: "tools".into(),
                product: "Tools".into(),
                paused: false,
                in_flight: 1,
                prs_awaiting: 3,
                waiting: 1,
                now: vec![NowItem { key: "TOOLS-6".into(), title: Some("Plan the thing".into()), what: "planning".into(), task: None }],
            },
        ],
        limits: Limits {
            products: vec![
                ProductLimits { product: "Cityloom".into(), in_flight: Counted { used: 2, of: 5 }, prs_awaiting: Counted { used: 1, of: 5 } },
                ProductLimits { product: "Tools".into(), in_flight: Counted { used: 1, of: 3 }, prs_awaiting: Counted { used: 3, of: 4 } },
            ],
            merging: Some(MergingNote { held: true, reason: "deploy pending".into() }),
            heavy_builds: Some(Counted { used: 1, of: 2 }),
        },
        waiting: vec![
            WaitingRow {
                key: "CLM-904".into(),
                project: "cityloom".into(),
                title: Some("Widen the street editor".into()),
                what: Waiting::Decide,
                detail: "Handed back: needs a decision".into(),
            },
            WaitingRow { key: "CLM-901".into(), project: "cityloom".into(), title: None, what: Waiting::Approve, detail: "PR 7 is awaiting approval".into() },
            WaitingRow {
                key: "TOOLS-6".into(),
                project: "tools".into(),
                title: Some(HOSTILE.into()),
                what: Waiting::Approve,
                detail: "PR 9 is awaiting approval".into(),
            },
        ],
        check: vec![],
        no_action: vec![],
        completed: vec![
            CompletedRow { key: "CLM-890".into(), project: "cityloom".into(), title: Some("Done thing".into()), at: 1_709_214_000 },
            CompletedRow { key: "TOOLS-2".into(), project: "tools".into(), title: None, at: 1_709_210_000 },
        ],
        metrics: vec![
            MetricsRow {
                month: "2024-01".into(),
                requests: 1,
                lead_median_s: 3_600,
                lead_p90_s: 3_600,
                features: 0,
                feature_lead_median_s: 0,
                human_wait_share: 0.0,
                change_failure_rate: Some(0.0),
                batches: 1,
                failed_batches: 0,
                built_line: 2,
                past_work: 1,
                hand_backs: 0,
                hand_back_reasons: vec![],
                left_out: 0,
                explore: Default::default(),
            },
            MetricsRow {
                month: "2024-02".into(),
                requests: 4,
                lead_median_s: 7_200,
                lead_p90_s: 90_000,
                features: 2,
                feature_lead_median_s: 259_200,
                human_wait_share: 0.375,
                change_failure_rate: Some(0.25),
                batches: 4,
                failed_batches: 1,
                built_line: 2,
                past_work: 1,
                hand_backs: 3,
                hand_back_reasons: vec![("tests do not pass".into(), 2), ("no person configured".into(), 1)],
                left_out: 2,
                explore: Default::default(),
            },
        ],
        unlisted_issues: 0,
    }
}

/// An agent, a gate and a merge-loop command, oldest first.
pub fn running() -> Running {
    let item = |issue: &str, name: &str, kind, age_secs, last_action_age_secs| RunningItem {
        issue: issue.into(),
        name: name.into(),
        kind,
        started_at: 1_709_214_720 - age_secs,
        age_secs,
        last_action_age_secs,
        finished_waiting: false,
    };
    Running {
        items: vec![
            item("batch 1227-09", "just test", RunningKind::Command, 520, None),
            item("CLM-12", "implement", RunningKind::Agent, 252, Some(6)),
            item("CLM-14", "green", RunningKind::Gate, 63, None),
        ],
    }
}
