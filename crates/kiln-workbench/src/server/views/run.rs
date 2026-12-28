//! `GET /api/run/{id}`.

use kiln_api::Run;

use super::freshness;
use crate::server::reader::ReadError;
use crate::server::router::App;

/// `Ok(None)` when the store holds no run of a catalogued repository with that id.
pub fn run(app: &App, id: i64) -> Result<Option<Run>, ReadError> {
    let catalog = app.reader.catalog()?;
    let repos = catalog.repos();
    let Some(summary) = app.reader.run(&repos, id)? else {
        return Ok(None);
    };
    let tasks = app.reader.run_tasks(id)?;
    let history = app.reader.decision_history(&repos, &summary.item)?;
    let entry = history.last().and_then(|row| catalog.project(&row.project_id));
    let (project, product) = (entry.map(|p| p.name.clone()), entry.map(|p| p.product.clone()));
    Ok(Some(Run { fresh: freshness(app, &catalog, &repos), summary, project, product, tasks }))
}

#[cfg(test)]
mod tests {
    use kiln_api::{Run, RunEnd};

    use crate::server::router::support::*;
    use crate::server::testdb::{FINISHED, TempDir, loop_run};

    #[test]
    fn a_run_comes_with_its_tasks_and_its_issue_s_project() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p2", "CLM-1", "WatchDeploy", "deploy", 100, None);
        let id = loop_run(&db, REPO, "deploy", "CLM-1", 200, FINISHED);
        db.execute_batch(&format!(
            "INSERT INTO task_runs VALUES ({id}, 0, 'post the record'); INSERT INTO task_rounds VALUES ({id}, 0, 1, 'ran', 'posted the record');"
        ))
        .unwrap();
        let (status, v) = get(&app(&dir), &format!("/api/run/{id}"));
        assert_eq!(status, 200);
        let run: Run = serde_json::from_value(v).unwrap();
        assert_eq!((run.summary.id, run.summary.end, run.project.as_deref()), (id, RunEnd::Finished, Some("my site")));
        assert_eq!(run.product.as_deref(), Some("Cityloom"));
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].rounds[0].detail, "posted the record");
    }

    #[test]
    fn a_run_of_no_known_issue_has_no_project() {
        let dir = TempDir::new();
        let db = db(&dir);
        let id = loop_run(&db, REPO, "merge", "pass", 200, FINISHED);
        let (status, v) = get(&app(&dir), &format!("/api/run/{id}"));
        assert_eq!(status, 200);
        let run = serde_json::from_value::<Run>(v).unwrap();
        assert_eq!((run.project, run.product), (None, None));
    }

    #[test]
    fn an_unknown_another_repository_s_or_malformed_id_is_404() {
        let dir = TempDir::new();
        let db = db(&dir);
        let theirs = loop_run(&db, "other/repo", "deploy", "CLM-1", 200, FINISHED);
        for path in ["/api/run/999".to_string(), format!("/api/run/{theirs}"), "/api/run/abc".into(), "/api/run/-1".into(), "/api/run/".into()] {
            assert_eq!(get(&app(&dir), &path).0, 404, "{path}");
        }
    }
}
