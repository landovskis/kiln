//! A fixture `Overview` shared by the vm and view tests.

use kiln_api::{
    Counted, Fresh, Limits, MergingNote, NowItem, Overview, ProjectSummary, Waiting, WaitingRow,
};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

/// Three projects, one paused; a decide row, an approve row, and a row with no title.
pub fn overview() -> Overview {
    Overview {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        projects: vec![
            ProjectSummary {
                name: "cityloom".into(),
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
                    NowItem {
                        key: "CLM-901".into(),
                        title: None,
                        what: "reviewing".into(),
                        task: None,
                    },
                ],
            },
            ProjectSummary {
                name: "forge".into(),
                paused: true,
                in_flight: 0,
                prs_awaiting: 0,
                waiting: 0,
                now: vec![],
            },
            ProjectSummary {
                name: "tools".into(),
                paused: false,
                in_flight: 1,
                prs_awaiting: 3,
                waiting: 1,
                now: vec![NowItem {
                    key: "TOOLS-6".into(),
                    title: Some("Plan the thing".into()),
                    what: "planning".into(),
                    task: None,
                }],
            },
        ],
        limits: Limits {
            in_flight: Counted { used: 3, of: 5 },
            prs_awaiting: Counted { used: 4, of: 5 },
            merging: Some(MergingNote {
                held: true,
                reason: "deploy pending".into(),
            }),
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
            WaitingRow {
                key: "CLM-901".into(),
                project: "cityloom".into(),
                title: None,
                what: Waiting::Approve,
                detail: "PR 7 is awaiting approval".into(),
            },
            WaitingRow {
                key: "TOOLS-6".into(),
                project: "tools".into(),
                title: Some(HOSTILE.into()),
                what: Waiting::Approve,
                detail: "PR 9 is awaiting approval".into(),
            },
        ],
        unlisted_issues: 0,
    }
}
