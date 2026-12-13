//! `GET /api/issue/{key}`.

use kiln_api::{Attempt, AttemptOutcome, DeployStep, HiddenTestsAccess, Issue, PlacePoint, fresh};

use crate::reader::ReadError;
use crate::router::App;

const RECORDS_NOTE: &str = "Linear records and logs are not stored; only places, attempts and deploy actions are shown here.";

/// A station row's outcome. Anything unrecognised is a failure, never "no result".
fn outcome(text: &str) -> AttemptOutcome {
    match text {
        "succeeded" => AttemptOutcome::Succeeded,
        "limit_reached" => AttemptOutcome::LimitReached,
        "login_error" => AttemptOutcome::LoginError,
        _ => AttemptOutcome::Failed,
    }
}

/// `Ok(None)` when no configured project has a decision for that key.
pub fn issue(app: &App, key: &str) -> Result<Option<Issue>, ReadError> {
    let repo = &app.config.repo;
    let history: Vec<_> = app
        .reader
        .decision_history(repo, key)?
        .into_iter()
        .filter(|r| {
            app.config
                .projects
                .iter()
                .any(|p| p.linear_project_id == r.project_id)
        })
        .collect();
    let Some(latest) = history.last() else {
        return Ok(None);
    };
    let entry = app
        .config
        .projects
        .iter()
        .find(|p| p.linear_project_id == latest.project_id);
    let project = entry.map(|p| p.name.clone()).unwrap_or_default();
    let place_history = history
        .iter()
        .filter(|r| r.project_id == latest.project_id)
        .map(|r| PlacePoint {
            at: r.at,
            place: r.place.clone(),
            owner: r.owner,
        })
        .collect();
    let attempts = app
        .reader
        .attempts(repo, key)?
        .into_iter()
        .map(|a| Attempt {
            station: a.station,
            provider: a.provider,
            model: a.model,
            outcome: outcome(&a.outcome),
            detail: a.detail,
            started_at: a.started_at,
            ended_at: a.ended_at,
        })
        .collect();
    let deploy_actions = app
        .reader
        .deploy_actions(repo, key)?
        .into_iter()
        .map(|d| DeployStep {
            at: d.at,
            action: d.action,
            detail: d.detail,
        })
        .collect();
    let newest = app.reader.newest_decision_at(repo)?;
    Ok(Some(Issue {
        fresh: fresh(newest, app.now(), app.config.stale_after_secs),
        key: key.to_string(),
        project,
        title: latest.title.clone(),
        state: latest.state.clone(),
        place_history,
        attempts,
        deploy_actions,
        records_note: RECORDS_NOTE.to_string(),
        hidden_tests: if app.hidden_token.is_some() && app.hidden.available(key) {
            HiddenTestsAccess::NeedsToken
        } else {
            HiddenTestsAccess::Unavailable
        },
    }))
}

#[cfg(test)]
mod tests {
    use kiln_api::{AttemptOutcome, HiddenTestsAccess, Issue, Owner, PlaceName};
    use rusqlite::params;
    use serde_json::json;

    use crate::router::support::*;
    use crate::testdb::TempDir;

    fn issue(app: &crate::router::App, key: &str) -> Issue {
        let (status, v) = get(app, &format!("/api/issue/{key}"));
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    fn attempt(db: &rusqlite::Connection, issue: &str, outcome: &str, at: i64) {
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) \
             VALUES (?1, ?2, 'build', 'claude', 'm1', 'x', ?3, 'd', ?4, ?5)",
            params![REPO, issue, outcome, at, at + 1],
        )
        .unwrap();
    }

    #[test]
    fn history_attempts_and_deploys_of_one_issue() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p2", "CLM-1", "Plan", "intake", 100, Some("first"));
        put(
            &db,
            "p2",
            "CLM-1",
            "BuildImplement",
            "implement",
            200,
            Some("later"),
        );
        put(&db, "p1", "CLM-2", "Plan", "intake", 150, None);
        attempt(&db, "CLM-1", "succeeded", 210);
        attempt(&db, "CLM-2", "succeeded", 211);
        db.execute(
            "INSERT INTO deploy_actions (repo, identifier, merge_sha, action, detail, at) VALUES (?1, 'CLM-1', 'abc', 'watch', 'ok', 300)",
            params![REPO],
        )
        .unwrap();
        let i = issue(&app(&dir), "CLM-1");
        assert_eq!(
            (
                i.key.as_str(),
                i.project.as_str(),
                i.title.as_deref(),
                i.state.as_deref()
            ),
            ("CLM-1", "my site", Some("later"), Some("Todo"))
        );
        assert_eq!(i.place_history.len(), 2);
        assert_eq!(
            (
                i.place_history[0].at,
                i.place_history[0].place.clone(),
                i.place_history[0].owner
            ),
            (100, PlaceName::Plan, Owner::Intake)
        );
        assert_eq!(i.place_history[1].place, PlaceName::BuildImplement);
        assert_eq!(i.attempts.len(), 1);
        assert_eq!(
            (
                i.attempts[0].station.as_str(),
                i.attempts[0].model.as_deref(),
                i.attempts[0].outcome
            ),
            ("build", Some("m1"), AttemptOutcome::Succeeded)
        );
        assert_eq!(
            (
                i.deploy_actions.len(),
                i.deploy_actions[0].action.as_str(),
                i.deploy_actions[0].at
            ),
            (1, "watch", 300)
        );
        assert_eq!(get(&app(&dir), "/api/issue/CLM-404").0, 404);
    }

    #[test]
    fn an_issue_of_an_unconfigured_project_is_404() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "other", "CLM-9", "Plan", "intake", 100, None);
        assert_eq!(get(&app(&dir), "/api/issue/CLM-9").0, 404);
    }

    #[test]
    fn a_station_row_never_maps_to_no_result() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        for (n, text) in [
            "succeeded",
            "limit_reached",
            "login_error",
            "failed",
            "no_result",
            "NoResult",
            "",
            "weird",
        ]
        .iter()
        .enumerate()
        {
            attempt(&db, "CLM-1", text, 200 + n as i64 * 10);
        }
        let outcomes: Vec<_> = issue(&app(&dir), "CLM-1")
            .attempts
            .iter()
            .map(|a| a.outcome)
            .collect();
        use AttemptOutcome::*;
        assert_eq!(
            outcomes,
            [
                Succeeded,
                LimitReached,
                LoginError,
                Failed,
                Failed,
                Failed,
                Failed,
                Failed
            ]
        );
        assert!(!outcomes.contains(&NoResult));
    }

    #[test]
    fn records_note_says_records_and_logs_are_not_stored() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        assert_eq!(
            issue(&app(&dir), "CLM-1").records_note,
            "Linear records and logs are not stored; only places, attempts and deploy actions are shown here."
        );
    }

    #[test]
    fn hidden_tests_access_is_needs_token_only_with_a_token_and_a_report() {
        use crate::hidden::{Fixed, Token};
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        put(&db, "p1", "CLM-2", "Plan", "intake", 100, None);
        let report = || Box::new(Fixed::new("CLM-1", "r"));
        assert_eq!(
            issue(&app(&dir), "CLM-1").hidden_tests,
            HiddenTestsAccess::Unavailable
        );
        // A source but no token.
        assert_eq!(
            issue(&app(&dir).with_hidden(report()), "CLM-1").hidden_tests,
            HiddenTestsAccess::Unavailable
        );
        // A token but no source.
        assert_eq!(
            issue(&app(&dir).with_hidden_token(Token::for_test("t")), "CLM-1").hidden_tests,
            HiddenTestsAccess::Unavailable
        );
        // Both: needs a token for the issue with a report, unavailable for another.
        let a = app(&dir)
            .with_hidden(report())
            .with_hidden_token(Token::for_test("t"));
        assert_eq!(
            issue(&a, "CLM-1").hidden_tests,
            HiddenTestsAccess::NeedsToken
        );
        assert_eq!(
            issue(&a, "CLM-2").hidden_tests,
            HiddenTestsAccess::Unavailable
        );
    }

    #[test]
    fn a_stored_title_with_markup_is_returned_unchanged_as_a_json_string() {
        let dir = TempDir::new();
        let db = db(&dir);
        let title = "<script>alert(1)</script> \"q\" & \\ \n é";
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, Some(title));
        let (_, v) = get(&app(&dir), "/api/issue/CLM-1");
        assert_eq!(v["title"], json!(title));
        let (_, l) = get(&app(&dir), "/api/line/cityloom");
        assert_eq!(l["columns"][0]["cards"][0]["title"], json!(title));
    }
}
