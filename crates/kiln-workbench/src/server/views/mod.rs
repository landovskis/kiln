//! The read-only views the router serves, one module per page; `attention` builds some of the overview's rows.

pub mod activity;
pub mod attention;
pub mod health;
pub mod issue;
pub mod overview;
pub mod pipeline;
pub mod projects;
pub mod run;
pub mod running;

use chrono::DateTime;
use kiln_api::{Counted, Fresh, Limits, MergingNote, Owner, PlaceName, ProductLimits, ProjectSummary, Waiting, fresh};
use std::collections::BTreeMap;

use crate::server::catalog::Catalog;
use crate::server::reader::{DecisionRow, ReadError};
use crate::server::router::{App, HEAVY_BUILD_LIMIT};

/// What a person waits for, in plain English.
pub(crate) fn waiting_detail(what: Waiting) -> &'static str {
    match what {
        Waiting::Decide => "Handed back: decide whether the code, the plan or a test is wrong",
        Waiting::Approve => "PR awaiting your approval on GitHub",
        Waiting::ApprovePlan => "Plan awaiting your approval: move the work item out of Plan Review to approve it",
        Waiting::Answer => "Questions awaiting your answers: comment on the work item, then move it back to Ideating",
        Waiting::ApproveSpec => "Specification awaiting your approval: move the work item to Spec approved, or comment and move it back to Ideating",
        Waiting::Judge => {
            "Bug awaiting your judgment: move the work item out of Bug review, to To triage if it is real, or to Cancelled with the reason as a comment"
        }
    }
}

/// An issue being worked on: someone owns it and it is neither closed nor handed back.
pub(crate) fn in_flight(row: &DecisionRow) -> bool {
    row.owner != Owner::None && !matches!(row.place, PlaceName::Closed | PlaceName::WaitingForPerson)
}

/// Index once per poll. Keep each issue's product history in descending completion order.
fn active_history(app: &App, repos: &[String], rows: &[DecisionRow]) -> Result<BTreeMap<String, Vec<crate::server::reader::AttemptRow>>, ReadError> {
    let active: Vec<_> = rows.iter().filter(|r| in_flight(r)).map(|r| r.identifier.as_str()).collect();
    let mut history = BTreeMap::new();
    if !active.is_empty() {
        for attempt in app.reader.active_attempts(repos, &active)? {
            history.entry(attempt.issue.clone()).or_insert_with(Vec::new).push(attempt);
        }
    }
    Ok(history)
}

/// A running retry takes precedence over a previous station failure.
fn running_tasks(app: &App, repos: &[String]) -> Result<BTreeMap<String, String>, ReadError> {
    let now = app.now();
    let mut tasks = BTreeMap::new();
    for gate in app.reader.running_steps(now)? {
        tasks.insert(gate.issue, format!("{} gate running", gate.step));
    }
    for run in app.reader.running_stations(repos, now)? {
        tasks.insert(run.issue, format!("{} running", crate::display_name(&run.station)));
    }
    Ok(tasks)
}

fn stalled(row: &DecisionRow, paused: bool, running: &BTreeMap<String, String>, latest: Option<&crate::server::reader::AttemptRow>) -> bool {
    in_flight(row)
        && !paused
        && !running.contains_key(&row.identifier)
        && kiln_api::waits_for_person(&row.place, row.owner).is_none()
        && latest.is_some_and(|a| a.outcome == "failed")
}

/// The limits shown on the overview: each product's counts against its caps.
pub(crate) fn limits(app: &App, catalog: &Catalog, projects: &[ProjectSummary]) -> Result<Limits, ReadError> {
    let products = catalog
        .products()
        .into_iter()
        .map(|product| {
            let (in_flight_cap, prs_cap) = catalog.caps(&product);
            let sum = |count: fn(&ProjectSummary) -> u32| projects.iter().filter(|p| p.product == product).map(count).sum();
            let in_flight = Counted { used: sum(|p| p.in_flight), of: in_flight_cap };
            let prs_awaiting = Counted { used: sum(|p| p.prs_awaiting), of: prs_cap };
            ProductLimits { product, in_flight, prs_awaiting }
        })
        .collect();
    let merging = match app.reader.open_merge_stops(&catalog.repos())?.into_iter().next() {
        Some(stop) => Some(MergingNote { held: true, reason: stop.reason }),
        None if !app.reader.merge_passes(1)?.is_empty() => Some(MergingNote { held: false, reason: String::new() }),
        None => None,
    };
    Ok(Limits { products, merging, heavy_builds: app.config.heavy_builds.map(|used| Counted { used, of: HEAVY_BUILD_LIMIT }) })
}

/// The name of the catalogued project a row belongs to; `None` for a project Kiln does not run.
pub(crate) fn project_name<'a>(catalog: &'a Catalog, row: &DecisionRow) -> Option<&'a str> {
    catalog.project(&row.project_id).map(|p| p.name.as_str())
}

/// How fresh a screen of these repositories is: as old as the one recorded longest ago.
pub(crate) fn freshness(app: &App, catalog: &Catalog, repos: &[String]) -> Fresh {
    fresh(catalog.recorded_at(repos), app.now(), app.config.stale_after_secs)
}

/// A moment as `YYYY-MM-DD HH:MM UTC`.
pub(crate) fn utc(at: i64) -> String {
    DateTime::from_timestamp(at, 0).map_or_else(|| at.to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())
}

/// An intake pass in words. Only a pass from before the plan loop planned, so "planned" is said only when it did.
pub(crate) fn intake_summary(p: &crate::server::reader::IntakePassRow) -> String {
    let planned = if p.planned > 0 { format!(" {} planned,", p.planned) } else { String::new() };
    format!("Intake pass: {} taken,{planned} {} handed back.", p.taken, p.handed_back)
}

pub(crate) fn plan_summary(p: &crate::server::reader::PlanPassRow) -> String {
    let stopped = p.stopped_on.as_ref().map_or(String::new(), |why| format!(" Stopped on: {why}."));
    format!("Plan pass: {} planned, {} handed back.{stopped}", p.planned, p.handed_back)
}

pub(crate) fn merge_summary(p: &crate::server::reader::MergePassRow) -> String {
    format!("Integrate pass: {} integrated, {} handed back, {} errors.", p.merged, p.handed_back, p.errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_reads_to_the_minute_in_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(-1), "1969-12-31 23:59 UTC");
        assert_eq!(utc(1_709_214_779), "2024-02-29 13:52 UTC");
    }
}

#[cfg(test)]
mod catalog_tests {
    use kiln_api::{Activity, Issue, Overview, Run};

    use crate::server::router::support::*;
    use crate::server::testdb::{self, FINISHED, TempDir, catalog_project, catalog_repo, loop_run};

    /// A product `Shop` of two repositories, `o/r` its primary; CLM-9 was planned there and is built in `o/site`.
    fn two_repositories(dir: &TempDir) -> rusqlite::Connection {
        let db = testdb::full(&dir.db());
        catalog_repo(&db, "o/r", true, (5, 5), Some(NOW));
        catalog_repo(&db, "o/site", false, (5, 5), Some(NOW));
        for repo in ["o/r", "o/site"] {
            catalog_project(&db, repo, "p1", "Shop", "web", false);
        }
        for (repo, place, at) in [("o/r", "Plan", 100), ("o/site", "InReview", 200)] {
            testdb::decision(&db, repo, "CLM-9", place, "merge", at);
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) \
                 VALUES (?1, 'CLM-9', 's', 'claude', 'm', 'x', 'succeeded', '', ?2, ?2)",
                rusqlite::params![repo, at],
            )
            .unwrap();
        }
        db
    }

    fn fetch<T: serde::de::DeserializeOwned>(dir: &TempDir, path: &str) -> T {
        let (status, v) = get(&app(dir), path);
        assert_eq!(status, 200, "{path}: {v}");
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn screens_show_an_issue_of_two_repositories_once_and_at_its_newest() {
        let dir = TempDir::new();
        two_repositories(&dir);
        let o: Overview = fetch(&dir, "/api/overview");
        assert_eq!(o.projects.iter().map(|p| (p.name.as_str(), p.prs_awaiting, p.waiting)).collect::<Vec<_>>(), [("web", 1, 1)]);
        assert_eq!(o.waiting.len(), 1);
    }

    #[test]
    fn an_issue_shows_the_history_of_all_its_product_s_repositories() {
        let dir = TempDir::new();
        two_repositories(&dir);
        let i: Issue = fetch(&dir, "/api/issue/CLM-9");
        assert_eq!(i.attempts.iter().map(|a| a.started_at).collect::<Vec<_>>(), [100, 200]);
        assert_eq!(i.place_history.iter().map(|p| p.at).collect::<Vec<_>>(), [100, 200]);
    }

    #[test]
    fn a_run_and_its_activity_of_a_second_repository_open() {
        let dir = TempDir::new();
        let db = two_repositories(&dir);
        let id = loop_run(&db, "o/site", "build", "CLM-9", 300, FINISHED);
        let run: Run = fetch(&dir, &format!("/api/run/{id}"));
        assert_eq!(run.project.as_deref(), Some("web"));
        let activity: Activity = fetch(&dir, "/api/agent/CLM-9/s/200");
        assert_eq!(activity.issue, "CLM-9");
    }

    #[test]
    fn a_usage_limit_is_that_of_the_newest_attempt_in_any_of_the_product_s_repositories() {
        let dir = TempDir::new();
        let db = two_repositories(&dir);
        testdb::decision(&db, "o/r", "CLM-9", "BuildImplement", "implement", 400);
        db.execute("UPDATE station_attempts SET outcome = 'limit_reached' WHERE repo = 'o/site'", []).unwrap();
        let o: Overview = fetch(&dir, "/api/overview");
        assert_eq!(o.no_action.iter().map(|r| r.key.as_deref()).collect::<Vec<_>>(), [Some("CLM-9")]);
    }

    #[test]
    fn an_uncatalogued_store_is_empty_and_stale() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", NOW);
        let o: Overview = fetch(&dir, "/api/overview");
        assert!(o.projects.is_empty() && o.waiting.is_empty());
        assert!(o.fresh.stale);
    }

    #[test]
    fn a_repository_never_recorded_cleanly_makes_the_screen_stale() {
        let dir = TempDir::new();
        let db = two_repositories(&dir);
        assert!(!fetch::<Overview>(&dir, "/api/overview").fresh.stale);
        catalog_repo(&db, "o/site", false, (5, 5), None);
        assert!(fetch::<Overview>(&dir, "/api/overview").fresh.stale);
    }
}
