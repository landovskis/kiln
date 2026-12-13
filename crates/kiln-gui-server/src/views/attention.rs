//! `GET /api/attention`.

use kiln_api::{Attention, AttentionRow, Link, Owner, PlaceName, Waiting, fresh, waits_for_person};

use super::{project_name, unlisted_issues, utc, waiting_detail};
use crate::reader::{DecisionRow, ReadError};
use crate::router::App;

fn link(label: &str, href: String) -> Link {
    Link {
        label: label.to_string(),
        href,
    }
}

fn issue_link(key: &str) -> Link {
    link("Open issue", format!("#/issue/{key}"))
}

/// The latest decision of each issue of a configured project.
pub(crate) fn configured_rows(app: &App) -> Result<Vec<DecisionRow>, ReadError> {
    Ok(app
        .reader
        .latest_decisions(&app.config.repo)?
        .into_iter()
        .filter(|r| project_name(app, r).is_some())
        .collect())
}

/// The rows of everything handed back or awaiting approval, as the attention and morning pages list them.
pub(crate) fn decide_rows(rows: &[DecisionRow]) -> Vec<AttentionRow> {
    rows.iter()
        .filter_map(|row| {
            let what = waits_for_person(&row.place, row.owner)?;
            let (title, detail) = match what {
                Waiting::Decide => ("Handed back", waiting_detail(what)),
                Waiting::Approve => (
                    "PR awaiting your approval",
                    "Approve on GitHub; nothing here approves it.",
                ),
            };
            Some(AttentionRow {
                key: Some(row.identifier.clone()),
                title: title.into(),
                detail: detail.into(),
                link: issue_link(&row.identifier),
            })
        })
        .collect()
}

pub fn attention(app: &App) -> Result<Attention, ReadError> {
    let rows = configured_rows(app)?;
    let fresh = fresh(
        app.reader.newest_decision_at(&app.config.repo)?,
        app.now(),
        app.config.stale_after_secs,
    );
    let decide = decide_rows(&rows);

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
    let unlisted = unlisted_issues(app)?;
    if unlisted > 0 {
        check.push(AttentionRow {
            key: None,
            title: "Issues in a project this GUI is not set up for".into(),
            detail: if unlisted == 1 {
                "1 issue belongs to a project that is not listed in kiln-gui.toml. It is not shown anywhere else.".into()
            } else {
                format!("{unlisted} issues belong to a project that is not listed in kiln-gui.toml. They are not shown anywhere else.")
            },
            link: link("Open health", "#/health".into()),
        });
    }
    if fresh.stale {
        let title = match fresh.as_of {
            Some(at) => format!("The line has not recorded anything since {}", utc(at)),
            None => "The line has not recorded anything yet".into(),
        };
        check.push(AttentionRow {
            key: None,
            title,
            detail: "The stored view may be out of date.".into(),
            link: link("Open health", "#/health".into()),
        });
    }

    let mut no_action = Vec::new();
    for row in rows
        .iter()
        .filter(|r| super::in_flight(r) && r.owner == Owner::Implement)
    {
        let latest = app
            .reader
            .attempts(&app.config.repo, &row.identifier)?
            .pop();
        if latest.is_some_and(|a| a.outcome == "limit_reached") {
            no_action.push(AttentionRow {
                key: Some(row.identifier.clone()),
                title: "Waiting for the provider".into(),
                detail: "Its provider hit a usage limit; nothing to do.".into(),
                link: issue_link(&row.identifier),
            });
        }
    }
    Ok(Attention {
        fresh,
        decide,
        check,
        no_action,
    })
}

#[cfg(test)]
mod tests {
    use kiln_api::{Attention, JudgingRun};

    use crate::judging::Fixed;
    use crate::router::support::*;
    use crate::testdb::TempDir;

    fn run() -> JudgingRun {
        JudgingRun {
            key: "CLM-8".into(),
            project: "cityloom".into(),
            at: 9_000,
            reason: "the judge timed out".into(),
            attempt: 2,
            of: 3,
        }
    }

    fn body(app: &crate::router::App) -> Attention {
        let (status, v) = get(app, "/api/attention");
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn attention_groups_decide_check_and_no_action() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-1",
            "WaitingForPerson",
            "implement",
            9_900,
            Some("handed"),
        );
        put(
            &db,
            "p1",
            "CLM-2",
            "InReview",
            "merge",
            9_900,
            Some("reviewed"),
        );
        put(&db, "p1", "CLM-3", "Banana", "intake", 9_900, Some("odd"));
        put(
            &db,
            "p1",
            "CLM-4",
            "BuildImplement",
            "implement",
            9_900,
            None,
        );
        put_attempt(&db, "CLM-4", "limit_reached", 9_000);
        // Its latest attempt succeeded, so it is not waiting for the provider.
        put(
            &db,
            "p1",
            "CLM-5",
            "BuildImplement",
            "implement",
            9_900,
            None,
        );
        put_attempt(&db, "CLM-5", "limit_reached", 9_000);
        put_attempt(&db, "CLM-5", "succeeded", 9_500);
        put(&db, "p1", "CLM-6", "Plan", "intake", 9_900, None);
        let a = body(&app(&dir).with_judging(Box::new(Fixed(vec![run()]))));

        assert_eq!(a.decide.len(), 2);
        let handed = a
            .decide
            .iter()
            .find(|r| r.key.as_deref() == Some("CLM-1"))
            .unwrap();
        assert_eq!(handed.title, "Handed back");
        assert_eq!(
            handed.detail,
            "Handed back: decide whether the code, the plan or a test is wrong"
        );
        assert_eq!(
            (handed.link.href.as_str(), handed.link.label.as_str()),
            ("#/issue/CLM-1", "Open issue")
        );
        let pr = a
            .decide
            .iter()
            .find(|r| r.key.as_deref() == Some("CLM-2"))
            .unwrap();
        assert_eq!(pr.title, "PR awaiting your approval");
        assert_eq!(pr.detail, "Approve on GitHub; nothing here approves it.");
        assert_eq!(pr.link.href, "#/issue/CLM-2");

        assert_eq!(a.check.len(), 2);
        let unknown = a
            .check
            .iter()
            .find(|r| r.key.as_deref() == Some("CLM-3"))
            .unwrap();
        assert_eq!(unknown.title, "Unknown place");
        assert_eq!(
            unknown.detail,
            "This build does not know the place the line recorded"
        );
        assert!(!serde_json::to_string(&a).unwrap().contains("Banana"));
        let judging = a
            .check
            .iter()
            .find(|r| r.key.as_deref() == Some("CLM-8"))
            .unwrap();
        assert_eq!(judging.title, "Hidden-test judging has no result");
        assert_eq!(judging.detail, "the judge timed out; try 2 of 3");
        assert_eq!(judging.link.href, "#/health");

        assert_eq!(a.no_action.len(), 1);
        let wait = &a.no_action[0];
        assert_eq!(wait.key.as_deref(), Some("CLM-4"));
        assert_eq!(wait.title, "Waiting for the provider");
        assert_eq!(
            wait.detail,
            "Its provider hit a usage limit; nothing to do."
        );
        assert_eq!(
            a.fresh,
            kiln_api::Fresh {
                as_of: Some(9_900),
                stale: false
            }
        );
    }

    #[test]
    fn fresh_is_stale_when_the_newest_decision_is_old() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        let a = body(&app(&dir));
        assert_eq!(
            a.fresh,
            kiln_api::Fresh {
                as_of: Some(100),
                stale: true
            }
        );
        assert_eq!(a.check.len(), 1);
        assert_eq!(
            a.check[0].title,
            "The line has not recorded anything since 1970-01-01 00:01 UTC"
        );
        assert_eq!(a.check[0].key, None);
        assert_eq!(a.check[0].link.href, "#/health");
        let (_, m) = get(&app(&dir), "/api/morning");
        let (_, h) = get(&app(&dir), "/api/health");
        assert_eq!(m["fresh"], serde_json::json!({"as_of": 100, "stale": true}));
        assert_eq!(h["fresh"], serde_json::json!({"as_of": 100, "stale": true}));

        put(&db, "p1", "CLM-2", "Plan", "intake", 9_000, None);
        let a = body(&app(&dir));
        assert!(!a.fresh.stale);
        assert!(a.check.is_empty());
    }

    #[test]
    fn issues_of_an_unconfigured_project_are_not_listed_but_one_check_row_counts_them() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "other",
            "CLM-1",
            "WaitingForPerson",
            "implement",
            9_900,
            Some("secret title"),
        );
        put(&db, "other", "CLM-2", "Banana", "intake", 9_900, None);
        let a = body(&app(&dir));
        assert!(a.decide.is_empty() && a.no_action.is_empty());
        assert_eq!(a.check.len(), 1);
        let row = &a.check[0];
        assert_eq!(row.title, "Issues in a project this GUI is not set up for");
        assert_eq!(
            row.detail,
            "2 issues belong to a project that is not listed in kiln-gui.toml. They are not shown anywhere else."
        );
        assert_eq!(
            (row.key.as_deref(), row.link.href.as_str()),
            (None, "#/health")
        );
        let text = serde_json::to_string(&a).unwrap();
        assert!(
            !text.contains("other") && !text.contains("secret title") && !text.contains("CLM-1"),
            "{text}"
        );
    }

    #[test]
    fn one_unlisted_issue_is_singular_and_none_adds_no_row() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-9",
            "WaitingForPerson",
            "implement",
            9_900,
            None,
        );
        assert!(body(&app(&dir)).check.is_empty());
        put(&db, "other", "CLM-1", "Plan", "intake", 9_900, None);
        // An older row of the same issue must not count twice.
        put(&db, "other", "CLM-1", "Plan", "intake", 9_000, None);
        let a = body(&app(&dir));
        assert_eq!(a.check.len(), 1);
        assert_eq!(
            a.check[0].detail,
            "1 issue belongs to a project that is not listed in kiln-gui.toml. It is not shown anywhere else."
        );
        assert_eq!(
            a.decide.len(),
            1,
            "waiting rows of configured projects stay"
        );
    }
}
