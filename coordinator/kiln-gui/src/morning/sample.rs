//! A fixture `Morning` shared by the vm and view tests.

use kiln_api::{Fresh, Morning, TimelineEntry};

use crate::attention::sample::row;

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

pub fn entry(at: i64, text: &str) -> TimelineEntry {
    TimelineEntry {
        at,
        text: text.into(),
    }
}

/// Two to start with; `since` out of order with a tie at 1_709_214_720; nothing today.
pub fn morning() -> Morning {
    Morning {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        summary: "Two things need you before the line can move.".into(),
        totals: crate::overview::sample::overview().limits,
        start_here: vec![
            row(
                Some("CLM-904"),
                "Widen the street editor",
                "#/issue/CLM-904",
            ),
            row(Some("CLM-905"), "Pick a colour", "#/issue/CLM-905"),
        ],
        since: vec![
            entry(1_709_210_000, "oldest"),
            entry(1_709_214_720, "tie first"),
            entry(1_709_212_000, "middle"),
            entry(1_709_214_720, "tie second"),
        ],
        today: vec![],
    }
}
