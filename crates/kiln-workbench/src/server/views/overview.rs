//! `GET /api/overview`.

use std::collections::BTreeMap;

use kiln_api::{AttentionRow, CompletedRow, Link, NowItem, Overview, Owner, PlaceName, ProjectSummary, WaitingRow, waits_for_person};

use super::attention::{check_rows, no_action_rows};
use super::{freshness, in_flight, limits, project_name, waiting_detail};
use crate::server::catalog::Catalog;
use crate::server::reader::{DecisionRow, ReadError, StopRow};
use crate::server::router::App;

/// How far back "Recently Completed" looks.
const COMPLETED_WINDOW_SECS: i64 = 7 * 86_400;

pub fn overview(app: &App) -> Result<Overview, ReadError> {
    let catalog = app.reader.catalog()?;
    let repos = catalog.repos();
    let rows = app.reader.latest_decisions(&repos)?;
    let running = super::running_tasks(app, &repos)?;
    let attempts = super::active_history(app, &repos, &rows)?;
    let meta = app.reader.daemon_meta()?;
    let mut progress = kiln_api::Progress {
        heartbeat_age_s: meta.heartbeat_at.and_then(|at| app.now().checked_sub(at)).filter(|age| *age >= 0),
        stopped_at: meta.stopped_at,
        last_sweep: app.reader.daemon_loops()?.iter().filter_map(|l| l.last_sweep).max(),
        implementation: app.reader.last_implementation()?,
        stalled: Vec::new(),
    };
    let listed = catalog.listed_projects();
    let mut projects: Vec<ProjectSummary> = listed
        .iter()
        .map(|p| ProjectSummary {
            name: p.name.clone(),
            product: p.product.clone(),
            paused: p.paused,
            in_flight: 0,
            prs_awaiting: 0,
            waiting: 0,
            now: Vec::new(),
        })
        .collect();
    let mut waiting = Vec::new();
    let mut unlisted_issues = 0;
    for row in &rows {
        let Some(i) = listed.iter().position(|p| p.project_id == row.project_id) else {
            unlisted_issues += 1;
            continue;
        };
        let summary = &mut projects[i];
        if in_flight(row) {
            // The product's limit on work in progress is on what is built: a feature request has none of its own.
            summary.in_flight += u32::from(row.owner != Owner::Feature);
            let task = running.get(&row.identifier).cloned().or_else(|| {
                let all = attempts.get(&row.identifier)?;
                let mut history = all.iter().filter(|a| a.repo == row.repo);
                let latest = history.next()?;
                if super::stalled(row, summary.paused, &running, Some(latest)) {
                    let failures = 1 + history.clone().take_while(|a| a.station == latest.station && a.outcome == "failed").count();
                    progress.stalled.push(kiln_api::StalledIssue {
                        key: row.identifier.clone(),
                        title: row.title.clone(),
                        project: summary.name.clone(),
                        phase: row.place.phrase(),
                        last_success: all
                            .iter()
                            .find(|a| a.outcome == "succeeded" && catalog.repos_of(&summary.product).contains(&a.repo))
                            .map(|a| (a.station.clone(), a.ended_at)),
                        station: latest.station.clone(),
                        failures: failures as u32,
                        detail: latest.detail.clone(),
                        ended_at: latest.ended_at,
                    });
                }
                Some(format!("{} {}", crate::display_name(&latest.station), latest.outcome))
            });
            summary.now.push(NowItem { key: row.identifier.clone(), title: row.title.clone(), what: row.place.phrase(), task });
        }
        if row.place == PlaceName::InReview {
            summary.prs_awaiting += 1;
        }
        if let Some(what) = waits_for_person(&row.place, row.owner) {
            summary.waiting += 1;
            waiting.push(WaitingRow {
                key: row.identifier.clone(),
                project: summary.name.clone(),
                title: row.title.clone(),
                what,
                detail: waiting_detail(what).to_string(),
            });
        }
    }
    let limits = limits(app, &catalog, &projects)?;
    let configured: Vec<_> = rows.iter().filter(|r| project_name(&catalog, r).is_some()).collect();
    let mut check = check_rows(app, &configured);
    // A stop holds its repository's merges until a person clears it, so stops come first.
    check.splice(0..0, app.reader.open_merge_stops(&repos)?.iter().map(merge_stop_row));
    let no_action = no_action_rows(app, &catalog, &configured)?;
    let completed = completed(app, &catalog, &repos, &rows)?;
    let metrics = app.reader.metrics_months(&repos)?;
    progress.stalled.sort_by_key(|r| std::cmp::Reverse(r.ended_at));
    Ok(Overview {
        progress: Some(progress),
        fresh: freshness(app, &catalog, &repos),
        projects,
        limits,
        waiting,
        check,
        no_action,
        completed,
        metrics,
        unlisted_issues,
    })
}

/// The row for one of the merge loop's open stops. No page shows more of it, so it links nowhere and says where the way to close it is.
fn merge_stop_row(stop: &StopRow) -> AttentionRow {
    AttentionRow {
        key: None,
        title: if stop.repo.is_empty() { "Integration is stopped".into() } else { format!("Integration is stopped in {}", stop.repo) },
        detail: format!("Stopped at {}: {}", stop.step, stop.reason),
        link: Link {
            label: r#"Put it right, then close the stop in Kiln's database (docs/guide/loops/merge.md, "Clearing a stop")"#.into(),
            href: String::new(),
        },
    }
}

/// The catalogued projects' issues done within the window, newest first. `rows` are the newest decision of each issue,
/// so one that moved between projects or repositories counts once, under where it was last.
fn completed(app: &App, catalog: &Catalog, repos: &[String], rows: &[DecisionRow]) -> Result<Vec<CompletedRow>, ReadError> {
    let since = app.now() - COMPLETED_WINDOW_SECS;
    // An issue done within the window has a newest decision at least that new: the others need no look.
    let closed: BTreeMap<&str, &DecisionRow> = rows
        .iter()
        .filter(|r| r.place == PlaceName::Closed && r.at >= since && project_name(catalog, r).is_some())
        .map(|r| (r.identifier.as_str(), r))
        .collect();
    let mut completed: Vec<CompletedRow> = app
        .reader
        .completed_at(repos, &closed.keys().copied().collect::<Vec<_>>())?
        .into_iter()
        .filter(|(_, at)| *at >= since)
        .filter_map(|(key, at)| {
            let row = closed.get(key.as_str())?;
            let project = project_name(catalog, row)?.to_string();
            Some(CompletedRow { key, project, title: row.title.clone(), at })
        })
        .collect();
    // The map came in key order, and the sort keeps it among equal times.
    completed.sort_by_key(|c| std::cmp::Reverse(c.at));
    Ok(completed)
}

#[cfg(test)]
mod tests {
    use kiln_api::{Owner, PlaceName, Waiting, waits_for_person};
    use serde_json::json;

    use crate::server::reader::Reader;
    use crate::server::router::App;
    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    fn body(app: &crate::server::router::App) -> kiln_api::Overview {
        let (status, v) = get(app, "/api/overview");
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn overview_counts_per_project_and_shared_limits() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 100, Some("a"));
        put(&db, "p1", "CLM-2", "InReview", "merge", 100, Some("b"));
        put(&db, "p1", "CLM-3", "Closed", "—", 100, Some("c"));
        put(&db, "p1", "CLM-4", "WaitingForPerson", "implement", 100, Some("d"));
        put(&db, "p1", "CLM-5", "Plan", "—", 100, Some("owned by nobody"));
        put(&db, "p2", "CLM-6", "Plan", "intake", 100, None);
        put(&db, "p2", "CLM-7", "InReview", "merge", 100, None);
        put(&db, "p3", "CLM-8", "Plan", "intake", 100, None);
        put(&db, "other", "CLM-9", "Plan", "intake", 100, None);
        // An older row of CLM-1 must not count.
        put(&db, "p1", "CLM-1", "Plan", "intake", 50, Some("a"));
        let o = body(&app(&dir));
        let by = |n: &str| o.projects.iter().find(|p| p.name == n).unwrap().clone();
        let a = by("cityloom");
        assert_eq!((a.in_flight, a.prs_awaiting, a.waiting, a.paused), (2, 1, 2, false));
        let whats: Vec<&str> = a.now.iter().map(|n| n.what.as_str()).collect();
        assert_eq!(whats, ["to build", "PR in review"]);
        assert!(a.now.iter().all(|n| n.key.starts_with("CLM-")), "{:?}", a.now);
        let b = by("my site");
        assert_eq!((b.in_flight, b.prs_awaiting, b.waiting, b.paused), (2, 1, 1, true));
        assert_eq!(by("third").in_flight, 1);
        assert_eq!(o.limits.products, [product_limits("Cityloom", (5, 5), (2, 5))]);
    }

    #[test]
    fn a_now_row_names_the_task_within_its_phase() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 100, Some("a"));
        put(&db, "p1", "CLM-2", "BuildImplement", "implement", 100, Some("b"));
        put(&db, "p1", "CLM-3", "BuildImplement", "implement", 100, Some("c"));
        put_attempt(&db, "CLM-1", "failed", 90);
        put_attempt(&db, "CLM-2", "failed", 80);
        // CLM-2 has a gate running now (the lease ends after NOW), CLM-3 one that has expired.
        db.execute("INSERT INTO steps VALUES ('CLM-2', 'green', 'h', 1, 70, ?1, 1, NULL)", [NOW + 60]).unwrap();
        db.execute("INSERT INTO steps VALUES ('CLM-3', 'green', 'h', 1, 70, ?1, 1, NULL)", [NOW - 1]).unwrap();
        db.execute("INSERT INTO station_runs VALUES (?1, 'CLM-1', 'testwriter', 95, ?2)", rusqlite::params![REPO, NOW + 60]).unwrap();
        db.execute("INSERT INTO station_runs VALUES (?1, 'CLM-3', 'implement', 95, ?2)", rusqlite::params![REPO, NOW - 1]).unwrap();
        // CLM-2 also has a note whose clearing failed: its attempt row says that run ended.
        db.execute("INSERT INTO station_runs VALUES (?1, 'CLM-2', 'implement', 60, ?2)", rusqlite::params![REPO, NOW + 60]).unwrap();
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) \
             VALUES (?1, 'CLM-2', 'implement', 'p', 'x', 'failed', 'd', 60, 80)",
            [REPO],
        )
        .unwrap();
        let o = body(&app(&dir));
        assert!(o.progress.as_ref().unwrap().stalled.is_empty());
        let task = |k: &str| o.projects[0].now.iter().find(|n| n.key == k).unwrap().task.clone();
        assert_eq!(task("CLM-1").as_deref(), Some("testwriter running"), "a running station wins over the last run");
        assert_eq!(task("CLM-2").as_deref(), Some("green gate running"), "a running gate wins");
        assert_eq!(task("CLM-3"), None, "an expired lease is not running");
    }

    #[test]
    fn stalled_work_counts_only_the_current_streak_and_clears_on_recovery() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 10, Some("a"));
        put(&db, "p2", "CLM-2", "BuildImplement", "implement", 10, Some("paused"));
        put_attempt(&db, "CLM-2", "failed", 50);
        for (at, outcome) in [(15, "failed"), (20, "succeeded"), (30, "failed"), (40, "failed")] {
            put_attempt(&db, "CLM-1", outcome, at);
        }
        db.execute("INSERT INTO daemon_meta VALUES ('heartbeat_at', ?1)", [(NOW - 120).to_string()]).unwrap();
        let p = body(&app(&dir)).progress.unwrap();
        assert_eq!(p.heartbeat_age_s, Some(120));
        assert_eq!(p.stalled.len(), 1);
        let row = &p.stalled[0];
        assert_eq!((row.failures, row.ended_at), (2, 40));
        assert_eq!(row.last_success, Some(("build".into(), 20)));
        let check_status = |expected| {
            let app = app(&dir);
            let (_, issue) = get(&app, "/api/issue/CLM-1");
            assert_eq!(issue["stalled"], serde_json::Value::Bool(expected));
            let pipeline = crate::server::views::pipeline::pipeline(&app, None).unwrap().unwrap();
            let card = pipeline.columns.iter().flat_map(|c| &c.cards).find(|c| c.key == "CLM-1").unwrap();
            assert_eq!(card.stalled, expected);
        };
        check_status(true);
        db.execute("INSERT INTO station_runs VALUES (?1, 'CLM-1', 'build', 55, ?2)", rusqlite::params![REPO, NOW + 60]).unwrap();
        check_status(false);
        db.execute("DELETE FROM station_runs", []).unwrap();
        put_attempt(&db, "CLM-1", "succeeded", 60);
        check_status(false);
        assert!(body(&app(&dir)).progress.unwrap().stalled.is_empty());
    }

    #[test]
    fn a_handoff_keeps_the_planning_milestone_and_uses_the_current_repository_failure() {
        use crate::server::testdb;
        let dir = TempDir::new();
        let db = db(&dir);
        testdb::catalog_repo(&db, "o/second", false, (5, 5), None);
        testdb::catalog_project(&db, "o/second", "p1", "Cityloom", "cityloom", false);
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 10, None);
        db.execute("UPDATE decisions SET repo = 'o/second'", []).unwrap();
        put_attempt(&db, "CLM-1", "succeeded", 20);
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at)
            VALUES ('o/second','CLM-1','testwriter','p','x','failed','blocked',25,30)",
            [],
        )
        .unwrap();
        put_attempt(&db, "CLM-1", "failed", 30);
        let app = app(&dir);
        let p = body(&app).progress.unwrap();
        assert_eq!(p.stalled[0].last_success, Some(("build".into(), 20)));
        let (_, i) = get(&app, "/api/issue/CLM-1");
        assert_eq!(i["attempts"][i["stalled_attempt"].as_u64().unwrap() as usize]["detail"], "blocked");
    }

    #[test]
    fn completed_lists_the_last_seven_days_newest_first() {
        const AT: i64 = 1_000_000;
        let edge = AT - 7 * 86_400;
        let dir = TempDir::new();
        let db = db(&dir);
        for (project, key) in [("p1", "CLM-1"), ("p1", "CLM-2"), ("p1", "CLM-3"), ("gone", "CLM-4")] {
            put(&db, project, key, "Plan", "intake", edge - 10, None);
        }
        put(&db, "p1", "CLM-1", "Closed", "—", edge - 1, Some("too old"));
        put(&db, "p1", "CLM-2", "Closed", "—", edge, None);
        put(&db, "p1", "CLM-3", "Closed", "—", AT - 10, Some("moved"));
        put(&db, "p2", "CLM-3", "Closed", "—", AT - 5, Some("moved"));
        put(&db, "gone", "CLM-4", "Closed", "—", AT - 1, Some("unlisted"));
        put(&db, "p1", "CLM-5", "Plan", "intake", AT - 1, Some("open"));
        let app = App::new(Reader::open(&dir.db()), config(), 4321, Box::new(|| AT));
        let got: Vec<_> = body(&app).completed.into_iter().map(|c| (c.key, c.project, c.title, c.at)).collect();
        assert_eq!(
            got,
            [("CLM-3".to_string(), "my site".to_string(), Some("moved".to_string()), AT - 10), ("CLM-2".to_string(), "cityloom".to_string(), None, edge),]
        );
    }

    #[test]
    fn the_overview_carries_the_metrics_rows() {
        let dir = TempDir::new();
        let db = db(&dir);
        assert_eq!(body(&app(&dir)).metrics, vec![]);
        let row = kiln_api::MetricsRow {
            month: "2026-12".into(),
            requests: 2,
            lead_median_s: 100,
            lead_p90_s: 200,
            features: 0,
            feature_lead_median_s: 0,
            human_wait_share: 0.5,
            change_failure_rate: Some(0.0),
            batches: 0,
            failed_batches: 0,
            built_line: 2,
            past_work: 1,
            hand_backs: 1,
            hand_back_reasons: vec![("tests fail".into(), 1)],
            left_out: 0,
            explore: Default::default(),
        };
        db.execute(
            "INSERT INTO metrics_months (repo, month, json, computed_at) VALUES (?1, '2026-12', ?2, 5)",
            rusqlite::params![REPO, serde_json::to_string(&row).unwrap()],
        )
        .unwrap();
        assert_eq!(body(&app(&dir)).metrics, vec![row]);
    }

    #[test]
    fn an_open_merge_stop_is_something_to_check() {
        let dir = TempDir::new();
        let db = db(&dir);
        assert_eq!(body(&app(&dir)).check, vec![]);
        db.execute("INSERT INTO merge_stops (step, reason, at) VALUES ('deploy', 'deploy pending', 10)", []).unwrap();
        let check = body(&app(&dir)).check;
        assert_eq!(check.len(), 1);
        assert_eq!(
            (check[0].key.as_deref(), check[0].title.as_str(), check[0].detail.as_str()),
            (None, "Integration is stopped", "Stopped at deploy: deploy pending")
        );
        assert_eq!(
            (check[0].link.label.as_str(), check[0].link.href.as_str()),
            (r#"Put it right, then close the stop in Kiln's database (docs/guide/loops/merge.md, "Clearing a stop")"#, "")
        );
        db.execute("UPDATE merge_stops SET cleared_at = 20", []).unwrap();
        assert_eq!(body(&app(&dir)).check, vec![]);
    }

    #[test]
    fn every_paired_repository_s_stop_is_listed_by_name_and_no_other_s() {
        let dir = TempDir::new();
        let db = db(&dir);
        crate::server::testdb::catalog_repo(&db, "o/two", false, (5, 5), None);
        for (repo, reason, at) in [("o/r", "first", 10), ("o/two", "second", 20), ("o/gone", "removed", 30)] {
            db.execute("INSERT INTO merge_stops (repo, step, reason, at) VALUES (?1, 'deploy', ?2, ?3)", rusqlite::params![repo, reason, at]).unwrap();
        }
        let o = body(&app(&dir));
        assert_eq!(
            o.check.iter().map(|r| (r.title.as_str(), r.detail.as_str())).collect::<Vec<_>>(),
            [("Integration is stopped in o/two", "Stopped at deploy: second"), ("Integration is stopped in o/r", "Stopped at deploy: first")]
        );
        assert_eq!(o.limits.merging.map(|m| (m.held, m.reason)), Some((true, "second".to_string())));
    }

    #[test]
    fn every_configured_project_loop_is_listed_even_with_no_issues_beside_the_shared_limits() {
        let dir = TempDir::new();
        let db = db(&dir);
        // Only one of the three projects has any issue.
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 100, Some("a"));
        let o = body(&app(&dir));
        let names: Vec<_> = o.projects.iter().map(|p| (p.name.as_str(), p.paused)).collect();
        assert_eq!(names, [("cityloom", false), ("my site", true), ("third", false)]);
        assert_eq!(o.projects[1].in_flight, 0);
        assert_eq!(o.projects[2].in_flight, 0);
        assert_eq!(o.limits.products, [product_limits("Cityloom", (1, 5), (0, 5))]);
    }

    #[test]
    fn waiting_lists_decide_and_approve_rows_and_no_others() {
        let places = [
            ("Closed", PlaceName::Closed),
            ("WatchDeploy", PlaceName::WatchDeploy),
            ("WaitingForPerson", PlaceName::WaitingForPerson),
            ("AwaitPlanApproval", PlaceName::AwaitPlanApproval),
            ("FeatureIdeating", PlaceName::FeatureIdeating),
            ("FeatureAwaitAnswers", PlaceName::FeatureAwaitAnswers),
            ("FeatureAwaitSpecApproval", PlaceName::FeatureAwaitSpecApproval),
            ("FeatureBreakdown", PlaceName::FeatureBreakdown),
            ("FeatureInDelivery", PlaceName::FeatureInDelivery),
            ("InReview", PlaceName::InReview),
            ("RejectedNotBuilt { k: 2 }", PlaceName::RejectedNotBuilt { k: 2 }),
            ("FindingsAtHead", PlaceName::FindingsAtHead),
            ("ReviewOwed", PlaceName::ReviewOwed),
            ("Prepare", PlaceName::Prepare),
            ("EvidenceAndPr", PlaceName::EvidenceAndPr),
            ("Review", PlaceName::Review),
            ("BuildImplement", PlaceName::BuildImplement),
            ("BuildFromPlan { gate_first: true }", PlaceName::BuildFromPlan { gate_first: true }),
            ("MakeWorktree", PlaceName::MakeWorktree),
            ("Plan", PlaceName::Plan),
            ("TriageQueue", PlaceName::TriageQueue),
            ("Unplaced", PlaceName::Unplaced),
            ("BugReview", PlaceName::BugReview),
            ("Banana", PlaceName::Unknown("Banana".into())),
        ];
        let owners = [
            ("intake", Owner::Intake),
            ("implement", Owner::Implement),
            ("merge", Owner::Merge),
            ("deploy", Owner::Deploy),
            ("feature", Owner::Feature),
            ("—", Owner::None),
        ];
        let dir = TempDir::new();
        let db = db(&dir);
        let mut expected = Vec::new();
        let mut n = 0;
        for (text, place) in &places {
            for (otext, owner) in &owners {
                n += 1;
                let key = format!("CLM-{n}");
                put(&db, "p1", &key, text, otext, 100, Some("t"));
                if let Some(what) = waits_for_person(place, *owner) {
                    expected.push((key, what));
                }
            }
        }
        assert!(
            expected.iter().any(|(_, w)| *w == Waiting::Decide)
                && expected.iter().any(|(_, w)| *w == Waiting::Approve)
                && expected.iter().any(|(_, w)| *w == Waiting::ApprovePlan)
                && expected.iter().any(|(_, w)| *w == Waiting::Answer)
                && expected.iter().any(|(_, w)| *w == Waiting::ApproveSpec)
                && expected.iter().any(|(_, w)| *w == Waiting::Judge)
        );
        let o = body(&app(&dir));
        let mut got: Vec<_> = o.waiting.iter().map(|r| (r.key.clone(), r.what)).collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, expected);
        for r in &o.waiting {
            assert_eq!(r.project, "cityloom");
            assert_eq!(
                r.detail,
                match r.what {
                    Waiting::Decide => "Handed back: decide whether the code, the plan or a test is wrong",
                    Waiting::Approve => "PR awaiting your approval on GitHub",
                    Waiting::ApprovePlan => "Plan awaiting your approval: move the work item out of Plan Review to approve it",
                    Waiting::Answer => "Questions awaiting your answers: comment on the work item, then move it back to Ideating",
                    Waiting::ApproveSpec => {
                        "Specification awaiting your approval: move the work item to Spec approved, or comment and move it back to Ideating"
                    }
                    Waiting::Judge => {
                        "Bug awaiting your judgment: move the work item out of Bug review, to To triage if it is real, or to Cancelled with the reason as a comment"
                    }
                }
            );
        }
        assert_eq!(o.projects[0].waiting as usize, expected.len());
    }

    #[test]
    fn an_empty_database_gives_no_pass_recorded_yet() {
        let dir = TempDir::new();
        let o = body(&app(&dir));
        assert_eq!(o.limits.merging, None);
        assert_eq!(o.limits.heavy_builds, None);
        assert!(o.waiting.is_empty());
        assert!(o.projects.is_empty());
        assert_eq!(o.fresh, kiln_api::Fresh { as_of: None, stale: true });
    }

    #[test]
    fn merging_is_held_with_the_stops_reason_else_clear_once_a_pass_exists() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors) VALUES (1, 2, 'ok', 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        let o = body(&app(&dir));
        assert_eq!(o.limits.merging, Some(kiln_api::MergingNote { held: false, reason: String::new() }));
        db.execute("INSERT INTO merge_stops (step, reason, at) VALUES ('tests', 'deploy pending', 3)", []).unwrap();
        let o = body(&app(&dir));
        assert_eq!(o.limits.merging, Some(kiln_api::MergingNote { held: true, reason: "deploy pending".into() }));
    }

    #[test]
    fn heavy_builds_come_from_the_configuration() {
        let dir = TempDir::new();
        let mut a = app(&dir);
        a.config.heavy_builds = Some(1);
        assert_eq!(body(&a).limits.heavy_builds, Some(kiln_api::Counted { used: 1, of: 5 }));
    }

    #[test]
    fn an_old_row_without_a_title_still_lists() {
        let dir = TempDir::new();
        let db = crate::server::testdb::old(&dir.db());
        crate::server::testdb::add_catalog(&db);
        crate::server::testdb::catalog_repo(&db, "o/r", true, (5, 5), Some(100));
        crate::server::testdb::catalog_project(&db, "o/r", "p1", "Cityloom", "cityloom", false);
        db.execute(
            "INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES ('o/r', 'p1', 'CLM-1', 'WaitingForPerson', 'implement', 100)",
            [],
        )
        .unwrap();
        let (status, v) = get(&app(&dir), "/api/overview");
        assert_eq!(status, 200);
        assert_eq!(v["waiting"][0]["key"], "CLM-1");
        assert_eq!(v["waiting"][0]["title"], json!(null));
    }

    #[test]
    fn the_workbench_shows_bug_review_as_a_waiting_column() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "BugReview", "—", 100, Some("A bug"));
        put(&db, "p1", "CLM-2", "Closed", "—", 100, Some("Done"));
        let o = body(&app(&dir));
        assert_eq!(o.waiting.len(), 1, "{:?}", o.waiting);
        assert_eq!((o.waiting[0].key.as_str(), o.waiting[0].what), ("CLM-1", Waiting::Judge));
        assert!(o.waiting[0].detail.contains("Bug review"), "{}", o.waiting[0].detail);
        assert_eq!(o.projects[0].waiting, 1);
        // It is nobody's loop's work in flight.
        assert_eq!(o.projects[0].in_flight, 0);
    }

    #[test]
    fn an_unknown_place_with_an_owner_counts_as_in_flight() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Banana", "implement", 100, None);
        put(&db, "p1", "CLM-2", "Banana", "—", 100, None);
        let o = body(&app(&dir));
        assert_eq!(o.projects[0].in_flight, 1);
        assert_eq!(o.projects[0].now.iter().map(|n| n.what.as_str()).collect::<Vec<_>>(), ["unknown place"]);
    }

    #[test]
    fn a_decision_of_an_unconfigured_project_produces_no_waiting_row() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "other", "CLM-1", "WaitingForPerson", "implement", 100, Some("t"));
        put(&db, "other", "CLM-2", "InReview", "merge", 100, Some("t"));
        let o = body(&app(&dir));
        assert!(o.waiting.is_empty());
        assert!(o.limits.products.iter().all(|p| p.in_flight.used + p.prs_awaiting.used == 0));
        assert_eq!(o.unlisted_issues, 2);
    }

    #[test]
    fn configured_projects_only_leave_no_unlisted_issues() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        assert_eq!(body(&app(&dir)).unlisted_issues, 0);
    }

    fn product_limits(product: &str, in_flight: (u32, u32), prs: (u32, u32)) -> kiln_api::ProductLimits {
        let counted = |(used, of)| kiln_api::Counted { used, of };
        kiln_api::ProductLimits { product: product.into(), in_flight: counted(in_flight), prs_awaiting: counted(prs) }
    }

    #[test]
    fn each_product_is_counted_against_its_primary_s_caps() {
        use crate::server::testdb::{catalog_project, catalog_repo};
        let dir = TempDir::new();
        let db = db(&dir);
        catalog_repo(&db, "o/e", true, (4, 2), Some(NOW));
        catalog_repo(&db, "o/f", false, (9, 9), Some(NOW));
        for repo in ["o/e", "o/f"] {
            catalog_project(&db, repo, "e1", "Energy", "grid", false);
        }
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", NOW, None);
        db.execute("INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES ('o/f', 'e1', 'ENG-1', 'InReview', 'merge', 100)", [])
            .unwrap();
        let o = body(&app(&dir));
        assert_eq!(o.limits.products, [product_limits("Cityloom", (1, 5), (0, 5)), product_limits("Energy", (1, 4), (1, 2))]);
        assert_eq!(o.projects.iter().find(|p| p.name == "grid").map(|p| p.product.as_str()), Some("Energy"));
    }
}
