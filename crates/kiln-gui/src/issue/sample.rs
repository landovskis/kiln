//! A fixture `Issue` shared by the vm and view tests.

use kiln_api::{
    Attempt, AttemptOutcome, DeployStep, Fresh, HiddenTestsAccess, Issue, Owner, PlaceName,
    PlacePoint,
};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";
pub const TOKEN: &str = "s3cr3t-T0KEN-do-not-leak";

fn attempt(
    station: &str,
    provider: &str,
    model: Option<&str>,
    outcome: AttemptOutcome,
    detail: &str,
    at: i64,
) -> Attempt {
    Attempt {
        station: station.into(),
        provider: provider.into(),
        model: model.map(Into::into),
        outcome,
        detail: detail.into(),
        started_at: at,
        ended_at: at + 60,
    }
}

/// Place history out of time order; one attempt of every outcome (a model missing on one, a
/// judging run with no result); one deploy action; hidden tests behind a token.
pub fn issue() -> Issue {
    Issue {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        key: "CLM-904".into(),
        project: "cityloom".into(),
        title: Some("Widen the street editor".into()),
        state: Some("implementing".into()),
        place_history: vec![
            PlacePoint {
                at: 1_709_210_000,
                place: PlaceName::TriageQueue,
                owner: Owner::Intake,
            },
            PlacePoint {
                at: 1_709_214_000,
                place: PlaceName::BuildImplement,
                owner: Owner::Implement,
            },
            PlacePoint {
                at: 1_709_212_000,
                place: PlaceName::Plan,
                owner: Owner::Intake,
            },
        ],
        attempts: vec![
            attempt(
                "implement",
                "claude",
                Some("sonnet"),
                AttemptOutcome::Succeeded,
                "built",
                1_709_214_000,
            ),
            attempt(
                "implement",
                "codex",
                None,
                AttemptOutcome::LimitReached,
                "weekly limit",
                1_709_214_100,
            ),
            attempt(
                "review",
                "claude",
                Some("opus"),
                AttemptOutcome::LoginError,
                "login expired",
                1_709_214_200,
            ),
            attempt(
                "implement",
                "claude",
                Some("sonnet"),
                AttemptOutcome::Failed,
                "build broke",
                1_709_214_300,
            ),
            attempt(
                "judge",
                "claude",
                Some("opus"),
                AttemptOutcome::NoResult,
                "the judge gave no result (timed out), try 2 of 3",
                1_709_214_400,
            ),
        ],
        deploy_actions: vec![DeployStep {
            at: 1_709_214_500,
            action: "watch".into(),
            detail: "deploy to staging".into(),
        }],
        records_note: "Records and logs for this issue are not stored here.".into(),
        hidden_tests: HiddenTestsAccess::NeedsToken,
    }
}
