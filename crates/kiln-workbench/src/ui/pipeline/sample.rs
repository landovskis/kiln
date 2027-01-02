//! A fixture `Pipeline` shared by the vm and view tests.

use kiln_api::{CheckKind, Column, Fresh, IssueCard, Owner, Pipeline, PipelineColumn, PlaceName, PrRef, RunEnd, RunSummary};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

pub fn card(key: &str, title: Option<&str>, place: PlaceName, owner: Owner) -> IssueCard {
    IssueCard {
        stalled: false,
        product: "Cityloom".into(),
        project: "web".into(),
        key: key.into(),
        title: title.map(Into::into),
        place,
        owner,
        pr: None,
        at: 1_709_214_000,
        waits_for: None,
        last_run: None,
    }
}

/// A recorded run of `phase` on `item`.
pub fn run(id: i64, phase: &str, item: &str, end: RunEnd) -> RunSummary {
    RunSummary { id, phase: phase.into(), item: item.into(), at: 1_709_214_600, end }
}

/// Seven columns in the API's order: three cards under Build (one with no title), none under Done and
/// Other, a card waiting to be approved, one waiting for a decision, and a deploy whose loop has run.
pub fn pipeline() -> Pipeline {
    let untitled = IssueCard { pr: Some(PrRef { number: 7, head: "abc123".into() }), ..card("CLM-901", None, PlaceName::Review, Owner::Merge) };
    let approve = IssueCard {
        pr: Some(PrRef { number: 8, head: "def456".into() }),
        waits_for: Some("approval".into()),
        ..card("CLM-902", Some("Ship the ramp"), PlaceName::InReview, Owner::Merge)
    };
    let decide = IssueCard { waits_for: Some("decision".into()), ..card("CLM-903", Some("Stuck on a test"), PlaceName::WaitingForPerson, Owner::None) };
    let blocked = RunEnd::Blocked { task: "wait for the deploy".into(), gate: "deployed".into(), check: CheckKind::Running, why: Some("CI pending".into()) };
    let deploying = IssueCard {
        last_run: Some(run(41, "deploy", "CLM-906", blocked.clone())),
        ..card("CLM-906", Some("Paint the lanes"), PlaceName::WatchDeploy, Owner::Deploy)
    };
    let column = |column, last_run, cards| PipelineColumn { column, last_run, cards };
    Pipeline {
        fresh: Fresh { as_of: Some(1_709_214_720), stale: false },
        product: Some("Cityloom".into()),
        products: vec!["Cityloom".into()],
        columns: vec![
            column(Column::Intake, None, vec![card("CLM-910", Some("Plan the ramp"), PlaceName::TriageQueue, Owner::Intake)]),
            column(Column::Plan, None, vec![card("CLM-911", Some("Mark the bus stops"), PlaceName::Plan, Owner::Plan)]),
            column(
                Column::Build,
                None,
                vec![
                    card("CLM-904", Some("Widen the street editor"), PlaceName::BuildImplement, Owner::Implement),
                    card("CLM-905", Some("Fix the kerb"), PlaceName::RejectedNotBuilt { k: 2 }, Owner::Implement),
                    untitled,
                ],
            ),
            column(Column::Merge, None, vec![approve]),
            column(Column::Deploy, Some(run(41, "deploy", "CLM-906", blocked)), vec![deploying]),
            column(Column::HandedBack, None, vec![decide]),
            column(Column::Done, None, vec![]),
            column(Column::Other, None, vec![]),
        ],
    }
}
