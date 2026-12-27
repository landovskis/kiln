//! What the GUI shows the line as made of: each repository, its caps and when it was last recorded, and the projects and
//! products the recording pass read there. The GUI has no other source for them.

use rusqlite::{TransactionBehavior, params};

use super::{Store, StoreError};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS catalog_repos (
        repo TEXT PRIMARY KEY COLLATE NOCASE,
        is_primary INTEGER NOT NULL,
        cap_in_flight INTEGER NOT NULL,
        cap_awaiting_approval INTEGER NOT NULL,
        recorded_at INTEGER,
        product TEXT
    );
    CREATE TABLE IF NOT EXISTS catalog_projects (
        repo TEXT NOT NULL COLLATE NOCASE,
        project_id TEXT NOT NULL,
        product TEXT NOT NULL,
        project TEXT NOT NULL,
        paused INTEGER NOT NULL,
        PRIMARY KEY (repo, project_id)
    );";

/// One repository as the newest recording pass saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub repo: String,
    /// Whether it is its product's primary repository, whose caps the intake applies.
    pub primary: bool,
    pub cap_in_flight: u32,
    pub cap_awaiting_approval: u32,
    pub projects: Vec<CatalogProjectEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogProjectEntry {
    pub project_id: String,
    pub product: String,
    pub name: String,
    pub paused: bool,
}

impl Store {
    /// Replaces what the catalog holds of one repository. `recorded_at` of `None` keeps the stored time.
    pub fn replace_catalog(&self, entry: &CatalogEntry, recorded_at: Option<i64>) -> Result<(), StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO catalog_repos (repo, is_primary, cap_in_flight, cap_awaiting_approval, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (repo) DO UPDATE SET repo = ?1, is_primary = ?2, cap_in_flight = ?3, cap_awaiting_approval = ?4, \
             recorded_at = COALESCE(?5, recorded_at), product = NULL",
            params![entry.repo, entry.primary, entry.cap_in_flight, entry.cap_awaiting_approval, recorded_at],
        )?;
        tx.execute("DELETE FROM catalog_projects WHERE repo = ?1", params![entry.repo])?;
        for p in &entry.projects {
            tx.execute(
                "INSERT OR REPLACE INTO catalog_projects (repo, project_id, product, project, paused) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![entry.repo, p.project_id, p.product, p.name, p.paused],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Catalogues each `(repo, product)` not there yet as never recorded, so that the GUI reads its product as stale
    /// until a pass reaches it.
    pub fn add_unrecorded_repos(&self, repos: &[(String, String)]) -> Result<(), StoreError> {
        for (repo, product) in repos {
            self.db.execute(
                "INSERT INTO catalog_repos (repo, is_primary, cap_in_flight, cap_awaiting_approval, product) VALUES (?1, 0, 0, 0, ?2) \
                 ON CONFLICT (repo) DO UPDATE SET product = ?2 WHERE product IS NOT NULL",
                params![repo, product],
            )?;
        }
        Ok(())
    }

    /// Drops every repository not in `keep` (any case) from the catalog.
    pub fn prune_catalog(&self, keep: &[String]) -> Result<(), StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        for table in ["catalog_repos", "catalog_projects"] {
            let stored: Vec<String> =
                tx.prepare(&format!("SELECT DISTINCT repo FROM {table}"))?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            for repo in stored.iter().filter(|r| !keep.iter().any(|k| k.eq_ignore_ascii_case(r))) {
                tx.execute(&format!("DELETE FROM {table} WHERE repo = ?1"), params![repo])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(repo: &str, ids: &[&str]) -> CatalogEntry {
        let projects = ids
            .iter()
            .map(|id| CatalogProjectEntry { project_id: id.to_string(), product: "Shop".into(), name: format!("name-{id}"), paused: false })
            .collect();
        CatalogEntry { repo: repo.into(), primary: true, cap_in_flight: 5, cap_awaiting_approval: 3, projects }
    }

    fn open(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("t.db")).unwrap()
    }

    fn projects(store: &Store) -> Vec<String> {
        let mut stmt = store.db.prepare("SELECT repo || ':' || project_id FROM catalog_projects ORDER BY 1").unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    fn times(store: &Store) -> Vec<(String, Option<i64>)> {
        let mut stmt = store.db.prepare("SELECT repo, recorded_at FROM catalog_repos ORDER BY 1").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn replace_catalog_replaces_only_its_repository() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.replace_catalog(&entry("o/a", &["p1", "p2"]), Some(1)).unwrap();
        store.replace_catalog(&entry("o/b", &["p3"]), Some(1)).unwrap();
        store.replace_catalog(&entry("o/a", &["p1"]), Some(2)).unwrap();
        assert_eq!(projects(&store), ["o/a:p1", "o/b:p3"]);
    }

    #[test]
    fn a_catalog_without_a_time_keeps_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.replace_catalog(&entry("o/a", &[]), Some(100)).unwrap();
        store.replace_catalog(&entry("o/a", &[]), None).unwrap();
        store.replace_catalog(&entry("o/b", &[]), None).unwrap();
        assert_eq!(times(&store), [("o/a".to_string(), Some(100)), ("o/b".to_string(), None)]);
    }

    #[test]
    fn prune_catalog_drops_other_repositories_in_any_case() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.replace_catalog(&entry("o/a", &["p1"]), Some(1)).unwrap();
        store.replace_catalog(&entry("o/b", &["p2"]), Some(1)).unwrap();
        store.prune_catalog(&["O/A".to_string()]).unwrap();
        assert_eq!(projects(&store), ["o/a:p1"]);
        assert_eq!(times(&store), [("o/a".to_string(), Some(1))]);
    }

    #[test]
    fn a_later_pass_overwrites_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.replace_catalog(&entry("o/a", &["p1"]), Some(1)).unwrap();
        let mut next = entry("O/A", &["p1"]);
        (next.primary, next.cap_in_flight, next.cap_awaiting_approval) = (false, 9, 8);
        next.projects[0] = CatalogProjectEntry { project_id: "p1".into(), product: "Other".into(), name: "renamed".into(), paused: true };
        store.replace_catalog(&next, Some(2)).unwrap();
        let row: (String, bool, u32, u32, i64) = store
            .db
            .query_row("SELECT repo, is_primary, cap_in_flight, cap_awaiting_approval, recorded_at FROM catalog_repos", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap();
        assert_eq!(row, ("O/A".to_string(), false, 9, 8, 2));
        let project: (String, String, bool) =
            store.db.query_row("SELECT product, project, paused FROM catalog_projects", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(project, ("Other".to_string(), "renamed".to_string(), true));
    }

    #[test]
    fn a_placeholder_is_added_only_for_a_repository_not_catalogued() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.replace_catalog(&entry("o/a", &["p1"]), Some(100)).unwrap();
        store.add_unrecorded_repos(&[("O/A".into(), "Shop".into()), ("o/b".into(), "Shop".into())]).unwrap();
        assert_eq!(times(&store), [("o/a".to_string(), Some(100)), ("o/b".to_string(), None)]);
        assert_eq!(projects(&store), ["o/a:p1"]);
        store.add_unrecorded_repos(&[("o/a".into(), "Moved".into()), ("o/b".into(), "Moved".into())]).unwrap();
        let products = |store: &Store| -> Vec<Option<String>> {
            let mut stmt = store.db.prepare("SELECT product FROM catalog_repos ORDER BY repo").unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(products(&store), [None, Some("Moved".to_string())], "only a placeholder follows the config");
        store.replace_catalog(&entry("o/b", &[]), None).unwrap();
        let product: Option<String> = store.db.query_row("SELECT product FROM catalog_repos WHERE repo = 'o/b'", [], |r| r.get(0)).unwrap();
        assert_eq!(product, None, "a pass that reached it tells its product by its projects");
    }
}
