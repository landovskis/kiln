//! `GET /api/pipeline` and `GET /api/pipeline/{product}`.

use kiln_api::{Column, IssueCard, Pipeline, PipelineColumn, waits_for_person};

use super::{freshness, waiting_detail};
use crate::server::reader::ReadError;
use crate::server::router::App;

const COLUMNS: [Column; 8] = [Column::Intake, Column::Plan, Column::Build, Column::Merge, Column::Deploy, Column::HandedBack, Column::Done, Column::Other];

/// Every product's issues, or one's. `Ok(None)` when no catalogued product has that name.
pub fn pipeline(app: &App, product: Option<&str>) -> Result<Option<Pipeline>, ReadError> {
    let catalog = app.reader.catalog()?;
    let products = catalog.products();
    if product.is_some_and(|name| !products.iter().any(|p| p == name)) {
        return Ok(None);
    }
    let repos = product.map_or_else(|| catalog.repos(), |name| catalog.repos_of(name));
    // The newest row per issue is found across every repository; the filter is on the project it names.
    let rows = app.reader.latest_decisions(&catalog.repos())?;
    let running = super::running_tasks(app, &repos)?;
    let active: Vec<_> = rows.iter().filter(|r| super::in_flight(r)).map(|r| r.identifier.as_str()).collect();
    let attempts = app.reader.active_attempts(&repos, &active)?;
    let mut last_runs = app.reader.latest_run_per_item(&repos)?;
    let mut columns = Vec::new();
    for column in COLUMNS {
        let last_run = match column.phase() {
            Some(phase) => app.reader.latest_run_of_phase(&repos, phase)?,
            None => None,
        };
        columns.push(PipelineColumn { column, last_run, cards: Vec::new() });
    }
    for row in rows {
        let Some(entry) = catalog.project(&row.project_id).filter(|p| product.is_none_or(|name| p.product == name)) else {
            continue;
        };
        let column = row.place.column();
        let latest = attempts.iter().find(|a| a.issue == row.identifier && a.repo == row.repo);
        let card = IssueCard {
            stalled: super::stalled(&row, entry.paused, &running, latest),
            product: entry.product.clone(),
            project: entry.name.clone(),
            waits_for: waits_for_person(&row.place, row.owner).map(|w| waiting_detail(w).to_string()),
            last_run: last_runs.remove(&row.identifier),
            key: row.identifier,
            title: row.title,
            place: row.place,
            owner: row.owner,
            pr: row.pr,
            at: row.at,
        };
        if let Some(c) = columns.iter_mut().find(|c| c.column == column) {
            c.cards.push(card);
        }
    }
    let fresh = freshness(app, &catalog, &repos);
    Ok(Some(Pipeline { fresh, product: product.map(str::to_string), products, columns }))
}

#[cfg(test)]
mod tests {
    use kiln_api::{Column, Pipeline, RunEnd};

    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    fn line(app: &crate::server::router::App, product: &str) -> Pipeline {
        let (status, v) = get(app, &format!("/api/pipeline/{product}"));
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn columns_follow_the_place_mapping() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "TriageQueue", "intake", 100, Some("one"));
        put(&db, "p1", "CLM-2", "BuildImplement", "implement", 101, Some("two"));
        put(&db, "p1", "CLM-3", "ReviewOwed", "implement", 102, None);
        put(&db, "p1", "CLM-4", "InReview", "merge", 103, None);
        put(&db, "p1", "CLM-5", "WaitingForPerson", "implement", 104, None);
        put(&db, "p1", "CLM-6", "Closed", "—", 105, None);
        put(&db, "p1", "CLM-9", "WatchDeploy", "deploy", 105, None);
        put(&db, "p1", "CLM-7", "Banana", "—", 106, None);
        put(&db, "p9", "CLM-8", "Plan", "intake", 107, None);
        put(&db, "p1", "CLM-10", "Plan", "intake", 108, None);
        let l = line(&app(&dir), "Cityloom");
        assert_eq!(l.product.as_deref(), Some("Cityloom"));
        let keys = |c: Column| l.columns.iter().find(|x| x.column == c).unwrap().cards.iter().map(|k| k.key.clone()).collect::<Vec<_>>();
        assert_eq!(keys(Column::Intake), ["CLM-1"]);
        assert_eq!(keys(Column::Plan), ["CLM-10"], "a triaged item waits in Plan, not Intake");
        let planning = l.columns.iter().flat_map(|c| &c.cards).find(|c| c.key == "CLM-10").unwrap();
        assert_eq!(planning.owner, kiln_api::Owner::Plan, "stored as intake's, shown as the plan loop's");
        assert_eq!(l.columns.iter().map(|c| c.column).collect::<Vec<_>>()[..3], [Column::Intake, Column::Plan, Column::Build]);
        assert_eq!(keys(Column::Build), ["CLM-2", "CLM-3"]);
        assert_eq!(keys(Column::Merge), ["CLM-4"]);
        assert_eq!(keys(Column::Deploy), ["CLM-9"]);
        assert_eq!(keys(Column::HandedBack), ["CLM-5"]);
        assert_eq!(keys(Column::Done), ["CLM-6"]);
        assert_eq!(keys(Column::Other), ["CLM-7"]);
        let card = &l.columns[0].cards[0];
        assert_eq!((card.title.as_deref(), card.at), (Some("one"), 100));
    }

    #[test]
    fn the_pipeline_shows_feature_items_in_the_waiting_and_handed_back_columns() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "FeatureAwaitAnswers", "—", 100, Some("A bus map"));
        put(&db, "p1", "CLM-2", "FeatureAwaitSpecApproval", "—", 101, None);
        put(&db, "p1", "CLM-3", "WaitingForPerson", "—", 102, None);
        put(&db, "p1", "CLM-4", "FeatureInDelivery", "feature", 103, None);
        let app = app(&dir);
        let l = line(&app, "Cityloom");
        let cards = |c: Column| l.columns.iter().find(|x| x.column == c).unwrap().cards.clone();
        let waiting: Vec<_> = cards(Column::HandedBack).into_iter().map(|c| (c.key, c.waits_for.unwrap())).collect();
        assert_eq!(waiting.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["CLM-1", "CLM-2", "CLM-3"]);
        assert!(waiting[0].1.starts_with("Questions awaiting your answers"), "{waiting:?}");
        assert!(waiting[1].1.starts_with("Specification awaiting your approval"), "{waiting:?}");
        assert!(waiting[2].1.starts_with("Handed back"), "{waiting:?}");
        let own = &cards(Column::Other)[0];
        assert_eq!((own.key.as_str(), own.owner, own.waits_for.as_deref()), ("CLM-4", kiln_api::Owner::Feature, None));
        // A feature request takes no place among the product's work in progress.
        let (_, overview) = get(&app, "/api/overview");
        assert_eq!(overview["projects"][0]["in_flight"], 0, "{overview}");
        assert_eq!(overview["projects"][0]["now"][0]["what"], "tasks in delivery", "but it is listed as worked on");
    }

    #[test]
    fn unknown_product_is_404() {
        let dir = TempDir::new();
        let (status, v) = get(&app(&dir), "/api/pipeline/nope");
        assert_eq!(status, 404);
        assert_eq!(v["error"], "not found");
    }

    #[test]
    fn each_phase_has_its_loop_s_latest_run_and_each_card_its_issue_s() {
        use crate::server::testdb::{FINISHED, loop_run};
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "WatchDeploy", "deploy", 100, None);
        put(&db, "p1", "CLM-2", "BuildImplement", "implement", 100, None);
        loop_run(&db, REPO, "deploy", "CLM-1", 200, FINISHED);
        let newest = loop_run(&db, REPO, "deploy", "CLM-1", 300, ("failed", Some("move to done"), None, None, None, None, Some("refused")));
        let other = loop_run(&db, REPO, "deploy", "CLM-7", 250, FINISHED);
        let l = line(&app(&dir), "Cityloom");
        let col = |c: Column| l.columns.iter().find(|x| x.column == c).unwrap();
        assert_eq!(col(Column::Deploy).last_run.as_ref().map(|r| r.id), Some(newest));
        assert_eq!(col(Column::Build).last_run, None);
        assert_eq!(col(Column::HandedBack).last_run, None);
        let card = &col(Column::Deploy).cards[0];
        assert_eq!(
            card.last_run.as_ref().map(|r| (r.id, r.end.clone())),
            Some((newest, RunEnd::Failed { task: "move to done".into(), why: "refused".into() }))
        );
        assert_eq!(col(Column::Build).cards[0].last_run, None);
        assert_ne!(newest, other);
    }

    #[test]
    fn waits_for_text_names_you_for_approval_and_handback() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "InReview", "merge", 100, None);
        put(&db, "p1", "CLM-2", "WaitingForPerson", "implement", 100, None);
        put(&db, "p1", "CLM-3", "InReview", "deploy", 100, None);
        let l = line(&app(&dir), "Cityloom");
        let waits = |k: &str| l.columns.iter().flat_map(|c| &c.cards).find(|c| c.key == k).unwrap().waits_for.clone();
        assert_eq!(waits("CLM-1").as_deref(), Some("PR awaiting your approval on GitHub"));
        assert_eq!(waits("CLM-2").as_deref(), Some("Handed back: decide whether the code, the plan or a test is wrong"));
        assert_eq!(waits("CLM-3"), None);
    }

    /// `Cityloom` in `o/r` and `Énergie & Co` in `o/e`, which stopped recording long ago.
    fn two_products(dir: &TempDir) -> rusqlite::Connection {
        use crate::server::testdb::{catalog_project, catalog_repo};
        let db = db(dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", NOW, None);
        catalog_repo(&db, "o/e", true, (2, 2), Some(1));
        catalog_project(&db, "o/e", "e1", "Énergie & Co", "grid", false);
        db.execute("INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES ('o/e', 'e1', 'ENG-1', 'Plan', 'intake', 100)", []).unwrap();
        db
    }

    fn keys(l: &Pipeline) -> Vec<&str> {
        l.columns.iter().flat_map(|c| &c.cards).map(|c| c.key.as_str()).collect()
    }

    #[test]
    fn the_board_holds_every_product_s_issues() {
        let dir = TempDir::new();
        two_products(&dir);
        let (status, v) = get(&app(&dir), "/api/pipeline");
        assert_eq!(status, 200);
        let l: Pipeline = serde_json::from_value(v).unwrap();
        assert_eq!(l.product, None);
        assert_eq!(l.products, ["Cityloom", "Énergie & Co"]);
        let mut found = keys(&l);
        found.sort();
        assert_eq!(found, ["CLM-1", "ENG-1"]);
        let card = l.columns.iter().flat_map(|c| &c.cards).find(|c| c.key == "ENG-1").unwrap();
        assert_eq!((card.product.as_str(), card.project.as_str()), ("Énergie & Co", "grid"));
        assert!(l.fresh.stale, "one of the repositories shown stopped recording");
    }

    #[test]
    fn the_filter_keeps_one_product_s_cards_runs_and_staleness() {
        use crate::server::testdb::{FINISHED, loop_run};
        let dir = TempDir::new();
        let db = two_products(&dir);
        let mine = loop_run(&db, REPO, "deploy", "CLM-1", 200, FINISHED);
        loop_run(&db, "o/e", "deploy", "ENG-1", 300, FINISHED);
        let l = line(&app(&dir), "Cityloom");
        assert_eq!(keys(&l), ["CLM-1"]);
        assert_eq!(l.products.len(), 2, "the filter still offers every product");
        assert!(!l.fresh.stale, "the other product's repository does not count");
        assert_eq!(l.columns.iter().find(|c| c.column == Column::Deploy).unwrap().last_run.as_ref().map(|r| r.id), Some(mine));
    }

    #[test]
    fn a_product_name_with_accents_and_an_ampersand_is_found() {
        let dir = TempDir::new();
        two_products(&dir);
        assert_eq!(keys(&line(&app(&dir), "%C3%89nergie%20%26%20Co")), ["ENG-1"]);
    }
}
