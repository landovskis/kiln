//! `GET /api/projects`.

use kiln_api::{ProjectRow, Projects};

use crate::server::reader::ReadError;
use crate::server::router::App;

pub fn projects(app: &App) -> Result<Projects, ReadError> {
    let catalog = app.reader.catalog()?;
    let projects = catalog
        .listed_projects()
        .into_iter()
        .map(|p| ProjectRow { id: p.project_id.clone(), name: p.name.clone(), product: p.product.clone(), paused: p.paused })
        .collect();
    Ok(Projects { projects })
}

#[cfg(test)]
mod tests {
    use kiln_api::Projects;

    use crate::server::router::support::*;
    use crate::server::testdb::{self, TempDir, catalog_project, catalog_repo};

    #[test]
    fn lists_each_project_once() {
        let dir = TempDir::new();
        let db = db(&dir);
        catalog_repo(&db, "o/site", false, (5, 5), None);
        catalog_project(&db, "o/site", "p1", "Cityloom", "cityloom", false);
        let (status, body) = get(&app(&dir), "/api/projects");
        assert_eq!(status, 200, "{body}");
        let got: Projects = serde_json::from_value(body).unwrap();
        let rows: Vec<_> = got.projects.iter().map(|p| (p.id.as_str(), p.name.as_str(), p.product.as_str(), p.paused)).collect();
        assert_eq!(rows, [("p1", "cityloom", "Cityloom", false), ("p2", "my site", "Cityloom", true), ("p3", "third", "Cityloom", false)]);
    }

    #[test]
    fn orders_by_product_then_name_then_id() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute("DELETE FROM catalog_projects", []).unwrap();
        for (id, product, name) in [("a1", "Zoo", "ant"), ("b2", "Ark", "yak"), ("c4", "Ark", "bee"), ("c3", "Ark", "bee")] {
            catalog_project(&db, REPO, id, product, name, false);
        }
        let (_, body) = get(&app(&dir), "/api/projects");
        let got: Projects = serde_json::from_value(body).unwrap();
        assert_eq!(got.projects.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["c3", "c4", "b2", "a1"]);
    }

    #[test]
    fn a_stored_pause_is_listed_and_shown_on_the_overview() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute("INSERT INTO project_pauses VALUES ('p1', 1, 100)", []).unwrap();
        for path in ["/api/projects", "/api/overview"] {
            let (status, body) = get(&app(&dir), path);
            assert_eq!(status, 200, "{path}: {body}");
            assert_eq!(body["projects"][0]["name"], "cityloom", "{path}");
            assert_eq!(body["projects"][0]["paused"], true, "{path}");
        }
    }

    #[test]
    fn an_empty_catalog_lists_no_projects() {
        let dir = TempDir::new();
        let _db = testdb::full(&dir.db());
        assert_eq!(get(&app(&dir), "/api/projects"), (200, serde_json::json!({"projects": []})));
    }
}
