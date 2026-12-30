//! The units the daemon runs a worker for: one per product, or the one repository when no product is configured.

use std::path::PathBuf;

use kiln_core::wake::LoopKind;

use crate::config::Config;

/// A loop and the name of the unit it runs for: one worker, one sweep and one pass lock.
pub type UnitLoop = (LoopKind, String);

/// Every loop of `kinds` for every unit of `units`.
#[cfg(test)]
pub fn every_loop<S: AsRef<str>>(kinds: &[LoopKind], units: &[S]) -> Vec<UnitLoop> {
    kinds.iter().flat_map(|&kind| units.iter().map(move |unit| (kind, unit.as_ref().to_string()))).collect()
}

/// What one worker serves: a product (or the lone repository), its repositories and its Linear projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    /// `owner/name`, in listed order.
    pub repos: Vec<String>,
    /// Linear project ids.
    pub projects: Vec<String>,
}

/// The name as it appears in a lock's file name: lowercase, every character outside ASCII letters and digits a `-`.
pub fn lock_slug(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect()
}

/// One unit per product of the first configuration, or the root repository as the one unit when it lists none.
/// Refuses two units whose lock slugs match.
pub fn units(loaded: &[(PathBuf, Config)]) -> Result<Vec<Unit>, String> {
    let Some((_, cfg)) = loaded.first() else {
        return Ok(vec![]);
    };
    let units: Vec<Unit> = if cfg.products.is_empty() {
        vec![Unit { name: cfg.repo.clone(), repos: vec![cfg.repo.clone()], projects: cfg.projects.iter().map(|p| p.tracker_project_id.clone()).collect() }]
    } else {
        cfg.products
            .iter()
            .map(|p| Unit {
                name: p.name.clone(),
                repos: p.repos.iter().map(|r| r.repo.clone()).collect(),
                projects: cfg.projects.iter().filter(|q| q.team == p.team).map(|q| q.tracker_project_id.clone()).collect(),
            })
            .collect()
    };
    for (i, a) in units.iter().enumerate() {
        if let Some(b) = units[..i].iter().find(|b| lock_slug(&b.name) == lock_slug(&a.name)) {
            return Err(format!("Units {:?} and {:?} both lock as {:?}; rename one", b.name, a.name, lock_slug(&a.name)));
        }
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProductConfig, ProductRepo, ProjectConfig};
    use crate::shared::testutil;

    fn project(id: &str, team: &str) -> ProjectConfig {
        ProjectConfig { name: id.to_string(), tracker_project_id: id.to_string(), team: team.to_string(), paused: false }
    }

    fn product(name: &str, team: &str, repos: &[&str]) -> ProductConfig {
        let repos = repos.iter().map(|r| ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect();
        ProductConfig { name: name.to_string(), team: team.to_string(), paused_projects: vec![], repos }
    }

    fn loaded(cfg: Config) -> Vec<(PathBuf, Config)> {
        vec![(PathBuf::from("/w/r"), cfg)]
    }

    #[test]
    fn a_product_is_a_unit_with_its_repos_and_its_teams_projects() {
        let mut cfg = testutil::config(vec![]);
        cfg.projects = vec![project("p1", "Shop"), project("p2", "Other"), project("p3", "Shop")];
        cfg.products = vec![product("Shop", "Shop", &["o/app", "o/site"]), product("Other", "Other", &["o/x"])];
        let units = units(&loaded(cfg)).unwrap();
        assert_eq!(
            units,
            vec![
                Unit { name: "Shop".into(), repos: vec!["o/app".into(), "o/site".into()], projects: vec!["p1".into(), "p3".into()] },
                Unit { name: "Other".into(), repos: vec!["o/x".into()], projects: vec!["p2".into()] },
            ]
        );
    }

    #[test]
    fn without_products_the_root_repository_is_the_one_unit() {
        let mut cfg = testutil::config(vec![]);
        cfg.repo = "o/root".to_string();
        cfg.projects = vec![project("p1", "A"), project("p2", "B")];
        let units = units(&loaded(cfg)).unwrap();
        assert_eq!(units, vec![Unit { name: "o/root".into(), repos: vec!["o/root".into()], projects: vec!["p1".into(), "p2".into()] }]);
    }

    #[test]
    fn two_names_that_slug_alike_are_refused() {
        let mut cfg = testutil::config(vec![]);
        cfg.products = vec![product("City Loom", "A", &["o/a"]), product("city-loom", "B", &["o/b"])];
        let err = units(&loaded(cfg)).unwrap_err();
        assert!(err.contains("City Loom") && err.contains("city-loom"), "{err}");
    }

    #[test]
    fn lock_slug_lowercases_and_replaces_other_characters_with_a_dash() {
        assert_eq!(lock_slug("Cityloom App"), "cityloom-app");
        assert_eq!(lock_slug("O/Name"), "o-name");
    }

    #[test]
    fn a_config_names_the_unit_that_lists_its_repo() {
        let mut cfg = testutil::config(vec![]);
        cfg.repo = "O/App".to_string();
        assert_eq!(cfg.unit(), "O/App");
        cfg.products = vec![product("Shop", "Shop", &["o/app"])];
        assert_eq!(cfg.unit(), "Shop");
    }
}
