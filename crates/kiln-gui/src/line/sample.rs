//! A fixture `Line` shared by the vm and view tests.

use kiln_api::{Column, Fresh, IssueCard, Line, LineColumn, Owner, PlaceName, PrRef};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

pub fn card(key: &str, title: Option<&str>, place: PlaceName, owner: Owner) -> IssueCard {
    IssueCard {
        key: key.into(),
        title: title.map(Into::into),
        place,
        owner,
        pr: None,
        at: 1_709_214_000,
        waits_for: None,
    }
}

/// Seven columns in the API's order: two cards under Implement, none under Done and Other, a card
/// with no title, a card waiting to be approved and one waiting for a decision.
pub fn line() -> Line {
    let untitled = IssueCard {
        pr: Some(PrRef {
            number: 7,
            head: "abc123".into(),
        }),
        ..card("CLM-901", None, PlaceName::Review, Owner::Merge)
    };
    let approve = IssueCard {
        pr: Some(PrRef {
            number: 8,
            head: "def456".into(),
        }),
        waits_for: Some("approval".into()),
        ..card(
            "CLM-902",
            Some("Ship the ramp"),
            PlaceName::InReview,
            Owner::Merge,
        )
    };
    let decide = IssueCard {
        waits_for: Some("decision".into()),
        ..card(
            "CLM-903",
            Some("Stuck on a test"),
            PlaceName::WaitingForPerson,
            Owner::None,
        )
    };
    let column = |column, cards| LineColumn { column, cards };
    Line {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        project: "cityloom".into(),
        columns: vec![
            column(
                Column::Triage,
                vec![card(
                    "CLM-910",
                    Some("Plan the ramp"),
                    PlaceName::TriageQueue,
                    Owner::Intake,
                )],
            ),
            column(
                Column::Implement,
                vec![
                    card(
                        "CLM-904",
                        Some("Widen the street editor"),
                        PlaceName::BuildImplement,
                        Owner::Implement,
                    ),
                    card(
                        "CLM-905",
                        Some("Fix the kerb"),
                        PlaceName::RejectedNotBuilt { k: 2 },
                        Owner::Implement,
                    ),
                ],
            ),
            column(Column::Review, vec![untitled]),
            column(Column::Merge, vec![approve]),
            column(Column::HandedBack, vec![decide]),
            column(Column::Done, vec![]),
            column(Column::Other, vec![]),
        ],
    }
}
