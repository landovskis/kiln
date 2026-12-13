//! Per-project routing: one loop per Linear project.

use crate::config::{Config, ProjectConfig};
use kiln_core::facts::RawIssue;

/// The configured projects, looked up by Linear project id.
pub struct Projects {
    projects: Vec<ProjectConfig>,
}

impl Projects {
    pub fn new(config: &Config) -> Projects {
        Projects {
            projects: config.projects.clone(),
        }
    }

    /// The configured project of an issue; `None` for an issue in no project
    /// or in a project that is not configured. A paused project still routes:
    /// pausing stops new steps, it does not hide issues.
    pub fn route(&self, linear_project_id: Option<&str>) -> Option<&ProjectConfig> {
        let id = linear_project_id?;
        self.projects.iter().find(|p| p.linear_project_id == id)
    }

    /// The issues that no configured project holds, for the person to place.
    pub fn unplaced<'a>(&self, issues: &'a [RawIssue]) -> Vec<&'a RawIssue> {
        issues
            .iter()
            .filter(|i| self.route(i.project_id.as_deref()).is_none())
            .collect()
    }
}

/// Which issues a restricted pass works: those of one project and/or the one issue. A pass applies it where it builds its
/// candidate list; with neither set every issue is admitted.
pub struct Scope<'a> {
    routes: Projects,
    project: Option<&'a str>,
    issue: Option<&'a str>,
}

impl<'a> Scope<'a> {
    pub fn new(config: &Config, project: Option<&'a str>, issue: Option<&'a str>) -> Scope<'a> {
        Scope {
            routes: Projects::new(config),
            project,
            issue,
        }
    }

    /// Whether the issue may be worked: its identifier is the wanted one (case does not matter, as in Linear's
    /// identifiers) and it routes to the wanted project (compared by Linear project id; an issue in no configured project
    /// is in none).
    pub fn admits(&self, identifier: &str, linear_project_id: Option<&str>) -> bool {
        self.issue
            .is_none_or(|wanted| wanted.eq_ignore_ascii_case(identifier))
            && self.project.is_none_or(|wanted| {
                self.routes
                    .route(linear_project_id)
                    .is_some_and(|p| p.linear_project_id == wanted)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::facts::IssueKey;
    use kiln_core::place::PlaceConfig;
    use std::path::PathBuf;

    fn project(id: &str, paused: bool) -> ProjectConfig {
        ProjectConfig {
            name: format!("name-{id}"),
            linear_project_id: id.to_string(),
            team: "Cityloom".to_string(),
            paused,
        }
    }

    fn config(projects: Vec<ProjectConfig>) -> Config {
        Config {
            repo: "o/r".to_string(),
            allowed_authors: vec![],
            place: PlaceConfig {
                intake: "Todo".to_string(),
                fallback: vec![],
                working: "In Progress".to_string(),
                review: "In Review".to_string(),
                closed: vec![],
                wait_labels: vec![],
            },
            caps_in_flight: 5,
            caps_awaiting_approval: 5,
            rounds_accept: 3,
            worktrees: PathBuf::from("w"),
            main_checkout: PathBuf::from("."),
            done_state: "Done".to_string(),
            feasible_label: "S-feasible".to_string(),
            needs_review_label: "S-needs-review".to_string(),
            needs_setup_label: "S-needs-setup".to_string(),
            deploy_failed_label: "S-deploy-failed".to_string(),
            projects,
            products: vec![],
            workspace: None,
            db_path: PathBuf::from("db"),
            linear_token_file: PathBuf::from("t"),
            runner: Err(Vec::new()),
            intake: Err(Vec::new()),
            merge: Err(Vec::new()),
            rounds_red: 3,
            rounds_green: 3,
            rounds_review: 3,
            rounds_evidence: 3,
            github_base: "main".to_string(),
            evidence_branch: "factory-evidence".to_string(),
            linear_team: "Cityloom".to_string(),
            states: crate::config::StateNames {
                working: "In Progress".to_string(),
                review: "In Review".to_string(),
                triage: "Triage".to_string(),
                done: "Done".to_string(),
            },
            implement: Err(Vec::new()),
            daemon: Ok(Default::default()),
            hooks: Ok(None),
        }
    }

    fn issue(n: u32, project_id: Option<&str>) -> RawIssue {
        RawIssue {
            key: IssueKey {
                repo: "o/r".to_string(),
                identifier: format!("CLM-{n}"),
            },
            title: String::new(),
            state: "Todo".to_string(),
            labels: vec![],
            project_id: project_id.map(str::to_string),
            branch: String::new(),
            comments: vec![],
        }
    }

    #[test]
    fn an_issue_in_no_configured_project_is_unplaced_never_routed() {
        let projects = Projects::new(&config(vec![project("p1", false)]));
        assert!(projects.route(Some("other")).is_none());
        let issues = [issue(1, Some("other")), issue(2, Some("p1"))];
        let unplaced = projects.unplaced(&issues);
        assert_eq!(unplaced.len(), 1);
        assert_eq!(unplaced[0].key.identifier, "CLM-1");
    }

    #[test]
    fn an_issue_with_no_project_is_unplaced() {
        let projects = Projects::new(&config(vec![project("p1", false)]));
        assert!(projects.route(None).is_none());
        let issues = [issue(3, None)];
        assert_eq!(projects.unplaced(&issues).len(), 1);
    }

    #[test]
    fn a_paused_project_still_routes() {
        let projects = Projects::new(&config(vec![project("p1", true)]));
        let routed = projects.route(Some("p1")).expect("routes");
        assert!(routed.paused);
        assert!(projects.unplaced(&[issue(4, Some("p1"))]).is_empty());
    }

    #[test]
    fn a_scope_admits_by_issue_and_by_routed_project() {
        let config = config(vec![project("p1", false), project("p2", true)]);
        let open = Scope::new(&config, None, None);
        assert!(open.admits("CLM-1", None) && open.admits("CLM-2", Some("nowhere")));
        let one = Scope::new(&config, None, Some("clm-7"));
        assert!(
            one.admits("CLM-7", Some("p1"))
                && one.admits("CLM-7", None)
                && !one.admits("CLM-8", Some("p1"))
        );
        let project = Scope::new(&config, Some("p2"), None);
        assert!(
            project.admits("CLM-1", Some("p2"))
                && !project.admits("CLM-1", Some("p1"))
                && !project.admits("CLM-1", None)
        );
        // A project that is not configured routes nothing, so it admits nothing.
        assert!(!Scope::new(&config, Some("ghost"), None).admits("CLM-1", Some("ghost")));
        let both = Scope::new(&config, Some("p1"), Some("CLM-3"));
        assert!(
            both.admits("CLM-3", Some("p1"))
                && !both.admits("CLM-3", Some("p2"))
                && !both.admits("CLM-4", Some("p1"))
        );
    }
}
