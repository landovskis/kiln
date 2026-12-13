//! A team's projects, found in Linear when a pass starts, so `kiln.toml` names the team and not each project's id.

use std::path::Path;

use crate::config::{self, Config, ProjectConfig};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::lexically_normal;
use crate::shared::source::{SecretString, SourceError};

/// Where a team's projects come from: Linear, or a stand-in in a test.
pub trait ProjectLister {
    /// The id and name of every project of the team.
    fn team_projects(&self, team: &str) -> Result<Vec<(String, String)>, SourceError>;
}

impl ProjectLister for LinearClient {
    fn team_projects(&self, team: &str) -> Result<Vec<(String, String)>, SourceError> {
        LinearClient::team_projects(self, team)
    }
}

/// Adds the projects of every `[[products]]` team to `cfg.projects`. A project already listed under `[[projects]]` keeps its own
/// entry. A name in `paused_projects` that matches no project of its team is refused: a typo must not leave a project
/// running that was meant to be paused.
pub fn resolve(mut cfg: Config, lister: &dyn ProjectLister) -> Result<Config, String> {
    let mut problems = Vec::new();
    for product in cfg.products.clone() {
        let found = lister
            .team_projects(&product.team)
            .map_err(|e| format!("the projects of team {} cannot be read: {e}", product.team))?;
        for wanted in &product.paused_projects {
            if !found
                .iter()
                .any(|(_, name)| name.eq_ignore_ascii_case(wanted))
            {
                problems.push(format!(
                    "product {}: paused project {wanted} is not a project of that team",
                    product.name
                ));
            }
        }
        for (id, name) in found {
            if cfg.projects.iter().any(|p| p.linear_project_id == id) {
                continue;
            }
            let paused = product
                .paused_projects
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&name));
            cfg.projects.push(ProjectConfig {
                name,
                linear_project_id: id,
                team: product.team.clone(),
                paused,
            });
        }
    }
    if problems.is_empty() {
        Ok(cfg)
    } else {
        Err(problems.join("\n"))
    }
}

/// `config::load`; with a `[workspace]` the products that list the clone's own repository only, its worktrees beside its main checkout.
fn prepare(root: &Path, kiln_toml: &Path) -> Result<Config, String> {
    let mut cfg = config::load(root, kiln_toml).map_err(|problems| problems.join("\n"))?;
    if let Some(workspace) = &cfg.workspace {
        let repo = cfg.repo.clone();
        let expected = crate::git::repos::repo_of_root(&workspace.dir, root).ok_or_else(|| {
            format!(
                "{} is not a clone under the workspace {} (<dir>/<owner>/<name>/main)",
                root.display(),
                workspace.dir.display()
            )
        })?;
        if !expected.eq_ignore_ascii_case(&repo) {
            return Err(format!(
                "the clone of {expected} has a factory configuration (github.repo) for {repo}; it must name {expected}"
            ));
        }
        // Every repo of a product resolves the team's projects; intake and plan routing (later tasks) decide who works an issue.
        cfg.products
            .retain(|p| p.repos.iter().any(|r| r.repo.eq_ignore_ascii_case(&repo)));
        if cfg.products.is_empty() {
            return Err(format!(
                "no product of kiln.toml pairs the repository {repo} of this clone's factory configuration"
            ));
        }
        if lexically_normal(&cfg.worktrees) != lexically_normal(&root.join("../worktrees")) {
            return Err(format!(
                "a clone managed by a [workspace] must keep its worktrees at ../worktrees (beside main), not {}",
                cfg.worktrees.display()
            ));
        }
    }
    Ok(cfg)
}

/// Builds the lister of a pass from its configuration.
pub type MakeLister<'a> = dyn Fn(&Config) -> Result<Box<dyn ProjectLister>, String> + 'a;

/// `prepare`, then the products' teams' projects from the lister `make` builds. With no `[[products]]` `make` is not called, so
/// nothing is asked of Linear and no token file is read.
pub fn load_with(root: &Path, kiln_toml: &Path, make: &MakeLister) -> Result<Config, String> {
    let cfg = prepare(root, kiln_toml)?;
    if cfg.products.is_empty() {
        return Ok(cfg);
    }
    let lister = make(&cfg)?;
    resolve(cfg, lister.as_ref())
}

/// `config::load`, then the products' teams' projects from the real Linear.
pub fn load_resolved(root: &Path, kiln_toml: &Path) -> Result<Config, String> {
    load_with(root, kiln_toml, &|cfg| {
        let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
        Ok(Box::new(LinearClient::new(LINEAR_URL.to_string(), token)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProductConfig, ProductRepo};
    use crate::shared::testutil::config;

    struct Fake(Result<Vec<(String, String)>, String>);

    impl ProjectLister for Fake {
        fn team_projects(&self, _team: &str) -> Result<Vec<(String, String)>, SourceError> {
            self.0.clone().map_err(SourceError::Transport)
        }
    }

    fn found(list: &[(&str, &str)]) -> Fake {
        Fake(Ok(list
            .iter()
            .map(|(i, n)| (i.to_string(), n.to_string()))
            .collect()))
    }

    fn with_product(paused: &[&str]) -> Config {
        let mut cfg = config(vec![]);
        cfg.products = vec![ProductConfig {
            name: "Cityloom".into(),
            team: "Cityloom".into(),
            paused_projects: paused.iter().map(|s| s.to_string()).collect(),
            repos: vec![ProductRepo {
                repo: "o/a".into(),
                site: None,
            }],
        }];
        cfg
    }

    #[test]
    fn every_project_of_the_team_runs_unless_named_paused() {
        let cfg = resolve(
            with_product(&["docs"]),
            &found(&[("p1", "CityLoom"), ("p2", "Docs")]),
        )
        .unwrap();
        let got: Vec<_> = cfg
            .projects
            .iter()
            .map(|p| {
                (
                    p.linear_project_id.as_str(),
                    p.name.as_str(),
                    p.team.as_str(),
                    p.paused,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("p1", "CityLoom", "Cityloom", false),
                ("p2", "Docs", "Cityloom", true)
            ],
            "a paused name matches in any case"
        );
    }

    #[test]
    fn a_project_listed_by_hand_keeps_its_own_entry() {
        let mut cfg = with_product(&[]);
        cfg.projects = vec![crate::shared::testutil::project("p1", true)];
        let cfg = resolve(cfg, &found(&[("p1", "CityLoom"), ("p2", "Other")])).unwrap();
        assert_eq!(cfg.projects.len(), 2);
        assert!(
            cfg.projects[0].paused && cfg.projects[0].name == "name-p1",
            "the hand-written entry is untouched"
        );
    }

    #[test]
    fn a_paused_name_that_matches_nothing_is_refused() {
        let err = resolve(with_product(&["Dcos"]), &found(&[("p2", "Docs")])).unwrap_err();
        assert!(
            err.contains("paused project Dcos is not a project of that team"),
            "{err}"
        );
    }

    #[test]
    fn a_linear_failure_stops_the_pass_instead_of_using_an_old_list() {
        let err = resolve(with_product(&[]), &Fake(Err("down".into()))).unwrap_err();
        assert!(
            err.contains("projects of team Cityloom cannot be read") && err.contains("down"),
            "{err}"
        );
    }

    /// A `load_with` factory that hands out `fake`.
    fn lister(fake: Fake) -> impl Fn(&Config) -> Result<Box<dyn ProjectLister>, String> {
        move |_| Ok(Box::new(Fake(fake.0.clone())))
    }

    const FACTORY: &str = r#"{
  "linear": {"team": "Cityloom", "intake": "Todo", "fallback": ["Triage", "Backlog"], "proposed": "Proposed",
    "states": {"working": "In Progress", "review": "In Review", "done": "Done"},
    "labels": {"feasible": "f", "needsReview": "nr", "needsSetup": "ns", "deployFailed": "df", "blocked": "b"}},
  "github": {"repo": "alandovskis/cityloom", "base": "main", "evidenceBranch": "factory-evidence"},
  "worktrees": "WORKTREES",
  "caps": {"inFlight": 5, "awaitingApproval": 5},
  "rounds": {"red": 3, "green": 3, "review": 3, "evidence": 3, "accept": 3}
}"#;

    /// A root with a factory config whose `worktrees` is as given, and a kiln.toml with a workspace and `products`
    /// (name, repo); each product's team is its name.
    fn managed(
        worktrees: &str,
        products: &[(&str, &str)],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws/alandovskis/cityloom/main");
        std::fs::create_dir_all(root.join(".claude/factory")).unwrap();
        std::fs::write(
            root.join(".claude/factory/config.json"),
            FACTORY.replace("WORKTREES", worktrees),
        )
        .unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "secret").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut body = format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/t.db\"\nlinear_token_file = \"{}\"\n[workspace]\ndir = \"{}\"\n",
            token.display(),
            dir.path().join("ws").display()
        );
        for (name, repo) in products {
            body.push_str(&format!("[[products]]\nname = \"{name}\"\nteam = \"{name}\"\n[[products.repos]]\nrepo = \"{repo}\"\n"));
        }
        let toml = dir.path().join("kiln.toml");
        std::fs::write(&toml, body).unwrap();
        (dir, toml)
    }

    #[test]
    fn load_resolved_keeps_only_the_products_of_the_clones_repo() {
        let (dir, toml) = managed(
            "../worktrees",
            &[("Mine", "Alandovskis/CityLoom"), ("Other", "o/other")],
        );
        let root = dir.path().join("ws/alandovskis/cityloom/main");
        let cfg = load_with(&root, &toml, &lister(found(&[("p1", "P")]))).unwrap();
        assert_eq!(
            cfg.products
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["Mine"]
        );
        assert_eq!(
            cfg.projects
                .iter()
                .map(|p| p.team.as_str())
                .collect::<Vec<_>>(),
            ["Mine"]
        );
    }

    #[test]
    fn with_no_products_no_lister_is_built() {
        let (dir, toml) = managed("../worktrees", &[("Mine", "alandovskis/cityloom")]);
        let body = std::fs::read_to_string(&toml).unwrap();
        let productless = body
            .split("[[products]]")
            .next()
            .unwrap()
            .replace("[workspace]", "")
            .replace(
                &format!("dir = \"{}\"\n", dir.path().join("ws").display()),
                "",
            );
        std::fs::write(
            &toml,
            productless + "[[projects]]\nname = \"p\"\nlinear_project_id = \"p1\"\nteam = \"T\"\n",
        )
        .unwrap();
        let root = dir.path().join("ws/alandovskis/cityloom/main");
        let cfg = load_with(&root, &toml, &|_| panic!("no product: no lister")).unwrap();
        assert_eq!(cfg.projects.len(), 1);
    }

    #[test]
    fn a_clone_whose_configuration_names_another_repository_is_refused() {
        let (dir, toml) = managed("../worktrees", &[("Mine", "alandovskis/cityloom")]);
        // The same configuration, in the clone of another repository.
        let elsewhere = dir.path().join("ws/o/other/main");
        std::fs::create_dir_all(elsewhere.join(".claude")).unwrap();
        std::fs::rename(
            dir.path()
                .join("ws/alandovskis/cityloom/main/.claude/factory"),
            elsewhere.join(".claude/factory"),
        )
        .unwrap();
        let err = load_with(&elsewhere, &toml, &lister(found(&[]))).unwrap_err();
        assert!(
            err.contains("alandovskis/cityloom") && err.contains("o/other"),
            "{err}"
        );
    }

    #[test]
    fn a_clone_outside_the_workspace_is_refused() {
        let (dir, toml) = managed("../worktrees", &[("Mine", "alandovskis/cityloom")]);
        let outside = dir.path().join("elsewhere/main");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::rename(
            dir.path().join("ws/alandovskis/cityloom/main/.claude"),
            outside.join(".claude"),
        )
        .unwrap();
        let err = load_with(&outside, &toml, &lister(found(&[]))).unwrap_err();
        assert!(err.contains("not a clone under the workspace"), "{err}");
    }

    #[test]
    fn a_clone_whose_factory_repo_pairs_no_product_is_refused() {
        let (dir, toml) = managed("../worktrees", &[("Other", "o/other")]);
        let err = load_with(
            &dir.path().join("ws/alandovskis/cityloom/main"),
            &toml,
            &lister(found(&[])),
        )
        .unwrap_err();
        assert!(
            err.contains("no product of kiln.toml pairs the repository alandovskis/cityloom"),
            "{err}"
        );
    }

    #[test]
    fn a_secondary_repo_gets_the_product_projects() {
        let (dir, toml) = managed("../worktrees", &[("Mine", "alandovskis/cityloom")]);
        let body = std::fs::read_to_string(&toml).unwrap();
        let both = body.replace(
            "[[products.repos]]\nrepo = \"alandovskis/cityloom\"",
            "[[products.repos]]\nrepo = \"o/primary\"\n[[products.repos]]\nrepo = \"alandovskis/cityloom\"",
        );
        assert_ne!(body, both);
        std::fs::write(&toml, both).unwrap();
        let root = dir.path().join("ws/alandovskis/cityloom/main");
        let cfg = load_with(&root, &toml, &lister(found(&[("p1", "P")]))).unwrap();
        assert_eq!(
            cfg.products
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["Mine"]
        );
        assert_eq!(
            cfg.projects
                .iter()
                .map(|p| (p.linear_project_id.as_str(), p.team.as_str()))
                .collect::<Vec<_>>(),
            [("p1", "Mine")]
        );
    }

    #[test]
    fn a_managed_clone_must_keep_its_worktrees_beside_main() {
        let (dir, toml) = managed("../elsewhere", &[("Mine", "alandovskis/cityloom")]);
        let err = load_with(
            &dir.path().join("ws/alandovskis/cityloom/main"),
            &toml,
            &lister(found(&[])),
        )
        .unwrap_err();
        assert!(err.contains("../worktrees"), "{err}");
    }
}
