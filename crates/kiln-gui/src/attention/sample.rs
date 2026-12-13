//! A fixture `Attention` shared by the vm and view tests.

use kiln_api::{Attention, AttentionRow, Fresh, Link};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

pub fn row(key: Option<&str>, title: &str, href: &str) -> AttentionRow {
    AttentionRow {
        key: key.map(str::to_string),
        title: title.into(),
        detail: format!("detail of {title}"),
        link: Link {
            label: format!("Open {title}"),
            href: href.into(),
        },
    }
}

/// Two to decide, none to check, one needing no action.
pub fn attention() -> Attention {
    Attention {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        decide: vec![
            row(
                Some("CLM-904"),
                "Widen the street editor",
                "#/issue/CLM-904",
            ),
            row(Some("CLM-905"), "Pick a colour", "#/issue/CLM-905"),
        ],
        check: vec![],
        no_action: vec![row(None, "Merging is held", "#/overview")],
    }
}
