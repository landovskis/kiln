//! The catalog the daemon's recording writes: the repositories the line works in, their caps, and their projects and
//! products. It is the only thing that tells this server what there is to show.

use rusqlite::params;

use crate::server::reader::{ReadError, Reader};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub repos: Vec<CatalogRepo>,
    pub projects: Vec<CatalogProject>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRepo {
    pub repo: String,
    pub primary: bool,
    pub cap_in_flight: u32,
    pub cap_awaiting_approval: u32,
    /// The last pass that read everything; `None` before the first.
    pub recorded_at: Option<i64>,
    /// Set only on a repository no pass has reached: it has no project to tell its product by.
    pub product: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogProject {
    pub repo: String,
    pub project_id: String,
    pub product: String,
    pub name: String,
    pub paused: bool,
}

impl Catalog {
    /// Every product once, in order of name, case ignored.
    pub fn products(&self) -> Vec<String> {
        let mut names: Vec<String> = self.projects.iter().map(|p| p.product.clone()).collect();
        names.sort_by_key(|n| (n.to_lowercase(), n.clone()));
        names.dedup();
        names
    }

    pub fn repos(&self) -> Vec<String> {
        self.repos.iter().map(|r| r.repo.clone()).collect()
    }

    /// The repositories the product has a project in, and its own that no pass has reached.
    pub fn repos_of(&self, product: &str) -> Vec<String> {
        let has = |repo: &str| self.projects.iter().any(|p| p.product == product && p.repo.eq_ignore_ascii_case(repo));
        self.repos.iter().filter(|r| has(&r.repo) || r.product.as_deref() == Some(product)).map(|r| r.repo.clone()).collect()
    }

    /// Every project once, in order of product, name and id: a product of several repositories has each project once
    /// per repository.
    pub fn listed_projects(&self) -> Vec<&CatalogProject> {
        let mut listed: Vec<&CatalogProject> = Vec::new();
        for p in &self.projects {
            if !listed.iter().any(|l| l.project_id == p.project_id) {
                listed.push(p);
            }
        }
        listed
    }

    pub fn project(&self, project_id: &str) -> Option<&CatalogProject> {
        self.projects.iter().find(|p| p.project_id == project_id)
    }

    /// `(in flight, awaiting approval)` of the product's primary repository; zeros for an unknown product.
    pub fn caps(&self, product: &str) -> (u32, u32) {
        let repos = self.repos_of(product);
        // A repository no pass has reached has no caps to give.
        let mine = |r: &&CatalogRepo| r.product.is_none() && repos.contains(&r.repo);
        let chosen = self.repos.iter().filter(mine).find(|r| r.primary).or_else(|| self.repos.iter().find(mine));
        chosen.map_or((0, 0), |r| (r.cap_in_flight, r.cap_awaiting_approval))
    }

    /// The oldest of these repositories' last recordings; `None` when there is none, or one never finished a pass.
    pub fn recorded_at(&self, repos: &[String]) -> Option<i64> {
        let times: Option<Vec<i64>> = repos.iter().map(|name| self.repos.iter().find(|r| r.repo.eq_ignore_ascii_case(name))?.recorded_at).collect();
        times?.into_iter().min()
    }
}

impl Reader {
    /// A store made before the catalog has none.
    pub fn catalog(&self) -> Result<Catalog, ReadError> {
        self.read(|db| {
            let mut stmt =
                db.prepare("SELECT repo, is_primary, cap_in_flight, cap_awaiting_approval, recorded_at, product FROM catalog_repos ORDER BY repo")?;
            let repos = stmt
                .query_map(params![], |r| {
                    Ok(CatalogRepo {
                        repo: r.get(0)?,
                        primary: r.get(1)?,
                        cap_in_flight: r.get(2)?,
                        cap_awaiting_approval: r.get(3)?,
                        recorded_at: r.get(4)?,
                        product: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            // A stored pause beats the recorded one. A database made before pauses were stored has no table of them.
            let has_pauses: bool =
                db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_pauses')", params![], |r| r.get(0))?;
            let (paused, join) =
                if has_pauses { ("COALESCE(p.paused, c.paused)", "LEFT JOIN project_pauses p ON p.project_id = c.project_id") } else { ("c.paused", "") };
            let mut stmt = db.prepare(&format!(
                "SELECT c.repo, c.project_id, c.product, c.project, {paused} FROM catalog_projects c {join} ORDER BY c.product, c.project, c.project_id, c.repo"
            ))?;
            let projects = stmt
                .query_map(params![], |r| {
                    Ok(CatalogProject { repo: r.get(0)?, project_id: r.get(1)?, product: r.get(2)?, name: r.get(3)?, paused: r.get(4)? })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(Catalog { repos, projects })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testdb::{self, TempDir};

    #[test]
    fn catalog_products_caps_and_oldest_time() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::catalog_repo(&db, "o/a", true, (4, 2), Some(100));
        testdb::catalog_repo(&db, "o/b", false, (9, 9), Some(50));
        testdb::catalog_repo(&db, "o/c", true, (1, 1), None);
        testdb::catalog_project(&db, "o/a", "p1", "Shop", "web", false);
        testdb::catalog_project(&db, "o/b", "p1", "Shop", "web", false);
        testdb::catalog_project(&db, "o/c", "p2", "apps", "cli", true);
        let catalog = Reader::open(&dir.db()).catalog().unwrap();
        assert_eq!(catalog.products(), ["apps", "Shop"]);
        assert_eq!(catalog.repos_of("Shop"), ["o/a", "o/b"]);
        assert_eq!(catalog.caps("Shop"), (4, 2));
        assert_eq!(catalog.project("p2").map(|p| (p.name.as_str(), p.paused)), Some(("cli", true)));
        assert_eq!(catalog.recorded_at(&catalog.repos_of("Shop")), Some(50));
        assert_eq!(catalog.recorded_at(&catalog.repos()), None, "one repository never finished a pass");
        assert_eq!(catalog.recorded_at(&[]), None);
    }

    #[test]
    fn a_store_without_the_catalog_reads_as_empty() {
        let dir = TempDir::new();
        testdb::old(&dir.db());
        assert_eq!(Reader::open(&dir.db()).catalog(), Ok(Catalog::default()));
    }

    #[test]
    fn a_repository_never_recorded_belongs_to_its_product_and_makes_it_stale() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::unrecorded_repo(&db, "o/a", "Shop");
        testdb::catalog_repo(&db, "o/b", false, (4, 2), Some(50));
        testdb::catalog_project(&db, "o/b", "p1", "Shop", "web", false);
        let catalog = Reader::open(&dir.db()).catalog().unwrap();
        assert_eq!(catalog.repos_of("Shop"), ["o/a", "o/b"]);
        assert_eq!(catalog.recorded_at(&catalog.repos_of("Shop")), None);
        assert_eq!(catalog.caps("Shop"), (4, 2), "a placeholder's caps are not the product's");
    }

    #[test]
    fn a_stored_pause_beats_the_recorded_one() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::catalog_project(&db, "o/a", "p1", "Shop", "web", false);
        testdb::catalog_project(&db, "o/a", "p2", "Shop", "cli", true);
        db.execute("INSERT INTO project_pauses VALUES ('p1', 1, 100), ('p2', 0, 100)", []).unwrap();
        let catalog = Reader::open(&dir.db()).catalog().unwrap();
        assert_eq!(catalog.project("p1").map(|p| p.paused), Some(true));
        assert_eq!(catalog.project("p2").map(|p| p.paused), Some(false));
    }

    #[test]
    fn catalog_reads_a_database_without_the_pause_table() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::catalog_project(&db, "o/a", "p1", "Shop", "web", false);
        testdb::catalog_project(&db, "o/a", "p2", "Shop", "cli", true);
        db.execute_batch("DROP TABLE project_pauses").unwrap();
        let catalog = Reader::open(&dir.db()).catalog().unwrap();
        assert_eq!(catalog.project("p1").map(|p| p.paused), Some(false));
        assert_eq!(catalog.project("p2").map(|p| p.paused), Some(true));
    }

    #[test]
    fn a_project_its_repositories_disagree_on_is_listed_as_the_first_by_name_records_it() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::catalog_project(&db, "o/b", "p1", "Shop", "web", false);
        testdb::catalog_project(&db, "o/a", "p1", "Shop", "web", true);
        let catalog = Reader::open(&dir.db()).catalog().unwrap();
        assert_eq!(catalog.listed_projects().iter().map(|p| (p.repo.as_str(), p.paused)).collect::<Vec<_>>(), [("o/a", true)]);
    }
}
