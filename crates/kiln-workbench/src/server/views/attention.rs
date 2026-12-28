//! The overview's "Check" and "No action" rows.

use kiln_api::{AttentionRow, Link, Owner, PlaceName};

use crate::server::catalog::Catalog;
use crate::server::reader::{DecisionRow, ReadError};
use crate::server::router::App;

fn link(label: &str, href: String) -> Link {
    Link { label: label.to_string(), href }
}

fn issue_link(key: &str) -> Link {
    link("Open issue", format!("#/issue/{key}"))
}

/// What a person should look at. `rows` are the latest decisions of the catalogued projects' issues.
pub(crate) fn check_rows(app: &App, rows: &[&DecisionRow]) -> Vec<AttentionRow> {
    let mut check: Vec<AttentionRow> = rows
        .iter()
        .filter(|r| matches!(r.place, PlaceName::Unknown(_)))
        .map(|r| AttentionRow {
            key: Some(r.identifier.clone()),
            title: "Unknown place".into(),
            detail: "This build does not know the place the line recorded".into(),
            link: issue_link(&r.identifier),
        })
        .collect();
    for run in app.judging.no_result_runs() {
        check.push(AttentionRow {
            key: Some(run.key.clone()),
            title: "Hidden-test judging has no result".into(),
            detail: format!("{}; try {} of {}", run.reason, run.attempt, run.of),
            link: link("Open health", "#/health".into()),
        });
    }
    check
}

/// What is held up and needs nobody.
pub(crate) fn no_action_rows(app: &App, catalog: &Catalog, rows: &[&DecisionRow]) -> Result<Vec<AttentionRow>, ReadError> {
    let mut no_action = Vec::new();
    for row in rows.iter().filter(|r| super::in_flight(r) && r.owner == Owner::Implement) {
        let product = catalog.project(&row.project_id).map(|p| p.product.as_str()).unwrap_or_default();
        if app.reader.latest_outcome(&catalog.repos_of(product), &row.identifier)?.as_deref() == Some("limit_reached") {
            no_action.push(AttentionRow {
                key: Some(row.identifier.clone()),
                title: "Waiting for the provider".into(),
                detail: "Its provider hit a usage limit; nothing to do.".into(),
                link: issue_link(&row.identifier),
            });
        }
    }
    Ok(no_action)
}

#[cfg(test)]
mod tests {
    use kiln_api::{JudgingRun, Overview};

    use crate::server::judging::Fixed;
    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    fn run() -> JudgingRun {
        JudgingRun { key: "CLM-8".into(), project: "cityloom".into(), at: 9_000, reason: "the judge timed out".into(), attempt: 2, of: 3 }
    }

    fn body(app: &crate::server::router::App) -> Overview {
        let (status, v) = get(app, "/api/overview");
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn overview_carries_the_check_and_no_action_rows() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "WaitingForPerson", "implement", 9_900, Some("handed"));
        put(&db, "p1", "CLM-2", "InReview", "merge", 9_900, Some("reviewed"));
        put(&db, "p1", "CLM-3", "Banana", "intake", 9_900, Some("odd"));
        put(&db, "p1", "CLM-4", "BuildImplement", "implement", 9_900, None);
        put_attempt(&db, "CLM-4", "limit_reached", 9_000);
        // Its latest attempt succeeded, so it is not waiting for the provider.
        put(&db, "p1", "CLM-5", "BuildImplement", "implement", 9_900, None);
        put_attempt(&db, "CLM-5", "limit_reached", 9_000);
        put_attempt(&db, "CLM-5", "succeeded", 9_500);
        put(&db, "p1", "CLM-6", "Plan", "intake", 9_900, None);
        let a = body(&app(&dir).with_judging(Box::new(Fixed(vec![run()]))));

        assert_eq!(a.waiting.len(), 2);
        assert_eq!(a.check.len(), 2);
        let unknown = a.check.iter().find(|r| r.key.as_deref() == Some("CLM-3")).unwrap();
        assert_eq!(unknown.title, "Unknown place");
        assert_eq!((unknown.link.href.as_str(), unknown.link.label.as_str()), ("#/issue/CLM-3", "Open issue"));
        assert_eq!(unknown.detail, "This build does not know the place the line recorded");
        assert!(!serde_json::to_string(&a).unwrap().contains("Banana"));
        let judging = a.check.iter().find(|r| r.key.as_deref() == Some("CLM-8")).unwrap();
        assert_eq!(judging.title, "Hidden-test judging has no result");
        assert_eq!(judging.detail, "the judge timed out; try 2 of 3");
        assert_eq!(judging.link.href, "#/health");

        assert_eq!(a.no_action.len(), 1);
        let wait = &a.no_action[0];
        assert_eq!(wait.key.as_deref(), Some("CLM-4"));
        assert_eq!(wait.title, "Waiting for the provider");
        assert_eq!((wait.link.href.as_str(), wait.link.label.as_str()), ("#/issue/CLM-4", "Open issue"));
        assert_eq!(wait.detail, "Its provider hit a usage limit; nothing to do.");
        assert_eq!(a.fresh, kiln_api::Fresh { as_of: Some(9_900), stale: false });
    }

    #[test]
    fn fresh_is_stale_when_the_newest_decision_is_old() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        let a = body(&app(&dir));
        assert_eq!(a.fresh, kiln_api::Fresh { as_of: Some(100), stale: true });
        assert!(a.check.is_empty(), "the freshness line says it: {:?}", a.check);
        let (_, h) = get(&app(&dir), "/api/health");
        assert_eq!(h["fresh"], serde_json::json!({"as_of": 100, "stale": true}));

        put(&db, "p1", "CLM-2", "Plan", "intake", 9_000, None);
        let a = body(&app(&dir));
        assert!(!a.fresh.stale);
        assert!(a.check.is_empty());
    }

    #[test]
    fn issues_of_an_unconfigured_project_are_counted_and_never_named_in_a_row() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "other", "CLM-1", "WaitingForPerson", "implement", 9_900, Some("secret title"));
        put(&db, "other", "CLM-2", "Banana", "intake", 9_900, None);
        put(&db, "other", "CLM-3", "BuildImplement", "implement", 9_900, None);
        put_attempt(&db, "CLM-3", "limit_reached", 9_000);
        let a = body(&app(&dir));
        assert!(a.waiting.is_empty() && a.check.is_empty() && a.no_action.is_empty());
        assert_eq!(a.unlisted_issues, 3);
        let text = serde_json::to_string(&a).unwrap();
        assert!(!text.contains("secret title") && !text.contains("CLM-"), "{text}");
    }

    #[test]
    fn the_removed_attention_endpoint_is_not_found() {
        let dir = TempDir::new();
        assert_eq!(app(&dir).handle(&request("/api/attention")).status, 404);
    }
}
