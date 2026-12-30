//! One shadow pass: place every issue the factory has in hand, record the
//! decisions in Kiln's own store, and change nothing anywhere else.

pub(crate) mod status;

use std::fmt;

use kiln_core::facts::{IssueFacts, IssueKey, RawIssue};
use kiln_core::place::place;
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::linear::plan_routing;
use crate::linear::projects::Projects;
use crate::shared::source::{BranchPrs, GitSource, IssueSource, PrSource, SourceError, to_facts};
use crate::store::{CatalogEntry, CatalogProjectEntry, Decision, Store, StoreError};

/// A project whose issues could not be read, or one issue (named first in the
/// message) that could not; the rest went on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectError {
    pub project: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowReport {
    pub decisions: Vec<Decision>,
    /// Issues the sources returned that no configured project holds.
    pub unplaced: Vec<IssueKey>,
    pub errors: Vec<ProjectError>,
    /// When the pass ran, seconds since the Unix epoch.
    pub at: i64,
}

#[derive(Debug)]
pub enum ShadowError {
    Store(StoreError),
}

impl fmt::Display for ShadowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShadowError::Store(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ShadowError {}

impl From<StoreError> for ShadowError {
    fn from(e: StoreError) -> ShadowError {
        ShadowError::Store(e)
    }
}

/// An issue closed in the done state is still read for this long after its last
/// update: Linear may close it when its PR merges, and it waits for its deploy.
const DONE_WINDOW_SECS: i64 = 7 * 86_400;

pub fn shadow_once(
    cfg: &Config,
    issues: &dyn IssueSource,
    prs: &dyn PrSource,
    git: &dyn GitSource,
    store: &Store,
    now: i64,
) -> Result<ShadowReport, ShadowError> {
    let routes = Projects::new(cfg);
    let trust = Trust::new(cfg.allowed_authors.clone());
    let mut states = vec![cfg.place.intake.clone()];
    states.extend(cfg.place.fallback.iter().cloned());
    states.push(cfg.place.working.clone());
    states.push(cfg.place.review.clone());
    // A bug an exploratory run filed waits there for a person, and the workbench shows it.
    states.extend(cfg.place.bug_review.iter().cloned());
    // The done state is the first closed state; the others are not read.
    let done_state = cfg.place.closed.first().map_or("", String::as_str);

    let mut teams: Vec<&str> = Vec::new();
    for project in &cfg.projects {
        if !teams.contains(&project.team.as_str()) {
            teams.push(&project.team);
        }
    }

    let mut errors = Vec::new();
    let mut decisions = Vec::new();
    let mut unplaced = Vec::new();
    for team in teams {
        // One read per team: it returns every issue of the team, so an issue in
        // another project or in none is seen, and listed rather than placed.
        let raws = match issues.work_items_for_team(team, &states, done_state, now - DONE_WINDOW_SECS) {
            Ok(raws) => raws,
            Err(e) => {
                for project in cfg.projects.iter().filter(|p| p.team == team) {
                    errors.push(ProjectError { project: project.name.clone(), message: e.to_string() });
                }
                continue;
            }
        };
        // A run's work item is made in the done state to keep a record, not to be delivered: no request, placed or not.
        let raws: Vec<RawIssue> = raws.into_iter().filter(|raw| !cfg.exploratory_run_label.as_ref().is_some_and(|label| raw.labels.contains(label))).collect();
        unplaced.extend(routes.unplaced(&raws).into_iter().map(|i| i.key.clone()));
        for raw in &raws {
            let Some(project) = routes.route(raw.project_id.as_deref()) else {
                continue;
            };
            if !plan_routing::records(cfg, raw) {
                continue;
            }
            match read_issue(raw, prs, git) {
                Ok(facts) => {
                    let placement = place(&facts, &cfg.place, &trust);
                    decisions.push(Decision {
                        project: project.tracker_project_id.clone(),
                        key: raw.key.clone(),
                        title: raw.title.clone(),
                        state: raw.state.clone(),
                        place: placement.place,
                        owner: placement.owner,
                        pr: facts.pr.as_ref().filter(|p| p.open).map(|p| (p.number, p.head.clone())),
                        at: now,
                    });
                }
                // The issue has no decision; the others of its project go on.
                Err(e) => errors.push(ProjectError { project: project.name.clone(), message: format!("{}: {e}", raw.key.identifier) }),
            }
        }
    }
    for d in &decisions {
        store.record(d)?;
    }
    // Before the catalog, so that every project the workbench can list, and so toggle, has its row.
    store.seed_pauses(&cfg.projects, now)?;
    // The time advances only for a pass that read everything, so a repository that stops reading shows as stale.
    store.replace_catalog(&catalog(cfg), errors.is_empty().then_some(now))?;
    Ok(ShadowReport { decisions, unplaced, errors, at: now })
}

/// This repository, its caps and its projects, as the workbench reads them. A project's product is its team's `[[products]]`
/// entry, or without one the team itself.
fn catalog(cfg: &Config) -> CatalogEntry {
    let product = |team: &str| cfg.products.iter().find(|p| p.team == team).map_or_else(|| team.to_string(), |p| p.name.clone());
    CatalogEntry {
        repo: cfg.repo.clone(),
        primary: cfg.product_repos().first().is_none_or(|first| first.eq_ignore_ascii_case(&cfg.repo)),
        cap_in_flight: cfg.caps_in_flight,
        cap_awaiting_approval: cfg.caps_awaiting_approval,
        projects: cfg
            .projects
            .iter()
            .map(|p| CatalogProjectEntry { project_id: p.tracker_project_id.clone(), product: product(&p.team), name: p.name.clone(), paused: p.paused })
            .collect(),
    }
}

/// One issue with what the other sources know of it.
fn read_issue(raw: &RawIssue, prs: &dyn PrSource, git: &dyn GitSource) -> Result<IssueFacts, SourceError> {
    let BranchPrs { pr, merged } = prs.prs_for_branch(&raw.branch)?;
    let wt = git.worktree(&raw.key.identifier)?;
    Ok(to_facts(raw, pr, merged, wt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::{FakeIssues, FakeOthers, config, issue, project, project_in};
    use crate::store::pauses::read_pauses;
    use kiln_core::facts::PrFacts;
    use kiln_core::place::{Loop, Place};
    use kiln_core::record::Comment;

    const NOW: i64 = 1_796_205_600;

    fn run(cfg: &Config, issues: &FakeIssues, others: &FakeOthers, store: &Store) -> ShadowReport {
        shadow_once(cfg, issues, others, others, store, NOW).unwrap()
    }

    fn store_in(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("t.db")).unwrap()
    }

    #[test]
    fn shadow_once_writes_only_to_its_own_store() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), issue(2, "In Progress", Some("p1"))]));
        let others = FakeOthers::default();
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);

        let report = run(&cfg, &issues, &others, &store);

        assert_eq!(report.decisions.len(), 2);
        let rows = store.rows();
        assert_eq!(rows.len(), 2, "one row per placed issue");
        assert_eq!(rows[0].0, "p1");
        assert_eq!(rows[0].1, "CLM-1");
        // Every call to a source was a read method; the traits have no others.
        let calls = issues.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], "work_items_for_team Cityloom Todo,Triage,Backlog,In Progress,In Review done Done since 1795600800");
        let other_calls = others.calls.borrow();
        assert_eq!(other_calls.len(), 4, "one PR read and one worktree read per issue");
        assert!(other_calls.iter().all(|c| c.starts_with("prs_for_branch ") || c.starts_with("worktree ")));
    }

    #[test]
    fn shadow_records_the_open_pr_of_an_issue() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues
            .by_team
            .insert("Cityloom".into(), Ok(vec![issue(1, "In Review", Some("p1")), issue(2, "In Review", Some("p1")), issue(3, "In Review", Some("p1"))]));
        let mut others = FakeOthers::default();
        others.prs.insert("factory/clm-1".into(), PrFacts { number: 1001, open: true, head: "4be19c2".into() });
        others.prs.insert("factory/clm-2".into(), PrFacts { number: 1002, open: false, head: "aaaaaaa".into() });
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);

        run(&cfg, &issues, &others, &store);

        let details = store.decision_details();
        assert_eq!(details[0], ("CLM-1".to_string(), Some("Title 1".to_string()), Some("In Review".to_string()), Some((1001, "4be19c2".to_string()))));
        assert_eq!(details[1].3, None, "a closed PR is not stored");
        assert_eq!(details[2].3, None, "no PR is none");
    }

    #[test]
    fn an_empty_or_missing_database_changes_no_placement() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), issue(2, "In Review", Some("p1"))]));
        let others = FakeOthers::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");

        let first = run(&cfg, &issues, &others, &Store::open(&path).unwrap());
        // A second pass with the store full of the first pass's rows.
        let with_history = run(&cfg, &issues, &others, &Store::open(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        let after_delete = run(&cfg, &issues, &others, &Store::open(&path).unwrap());

        assert_eq!(first, with_history);
        assert_eq!(first, after_delete);
        assert!(!first.decisions.is_empty());
    }

    #[test]
    fn a_paused_project_is_still_placed() {
        let cfg = config(vec![project("p1", true)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1"))]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(report.decisions.len(), 1);
        assert_eq!(report.decisions[0].key.identifier, "CLM-1");
        assert!(report.errors.is_empty());
    }

    #[test]
    fn an_unconfigured_project_issue_is_listed_not_placed() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), issue(2, "Todo", Some("elsewhere")), issue(3, "Todo", None)]));
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let report = run(&cfg, &issues, &FakeOthers::default(), &store);
        assert_eq!(report.decisions.len(), 1);
        let unplaced: Vec<&str> = report.unplaced.iter().map(|k| k.identifier.as_str()).collect();
        assert_eq!(unplaced, ["CLM-2", "CLM-3"]);
        assert_eq!(store.rows().len(), 1);
    }

    #[test]
    fn a_failing_team_read_is_recorded_against_each_of_its_projects_and_the_other_teams_go_on() {
        let cfg = config(vec![project("p1", false), project_in("p3", "Cityloom"), project_in("p2", "Other")]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Err(SourceError::Status(500)));
        issues.by_team.insert("Other".into(), Ok(vec![issue(5, "Todo", Some("p2"))]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(report.decisions.len(), 1);
        assert_eq!(report.decisions[0].key.identifier, "CLM-5");
        let failed: Vec<&str> = report.errors.iter().map(|e| e.project.as_str()).collect();
        assert_eq!(failed, ["name-p1", "name-p3"]);
        assert!(report.errors.iter().all(|e| e.message.contains("500")));
        assert_eq!(issues.calls.borrow().len(), 2, "one read per distinct team");
    }

    #[test]
    fn issues_of_the_other_projects_of_a_team_are_not_read_further() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), issue(2, "Todo", Some("elsewhere")), issue(3, "Todo", None)]));
        let others = FakeOthers::default();
        let dir = tempfile::tempdir().unwrap();
        run(&cfg, &issues, &others, &store_in(&dir));
        assert!(others.calls.borrow().iter().all(|c| !c.contains("clm-2") && !c.contains("clm-3") && !c.contains("CLM-2") && !c.contains("CLM-3")));
    }

    fn deployed_by(author: &str) -> Comment {
        Comment { id: "d1".into(), author: author.into(), created_at: 1, body: "**Factory \u{b7} deployed** https://github.com/o/r/actions/runs/1".into() }
    }

    #[test]
    fn a_done_issue_with_a_merged_pr_and_no_deployed_record_waits_for_its_deploy() {
        let mut cfg = config(vec![project("p1", false)]);
        cfg.allowed_authors = vec!["u1".into()];
        let (waiting, deployed) = (issue(7, "Done", Some("p1")), {
            let mut i = issue(8, "Done", Some("p1"));
            i.comments.push(deployed_by("u1"));
            i
        });
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![waiting.clone(), deployed.clone()]));
        let mut others = FakeOthers::default();
        others.merged.insert(waiting.branch.clone());
        others.merged.insert(deployed.branch.clone());
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &others, &store_in(&dir));
        let placed: Vec<(&str, Place, Loop)> = report.decisions.iter().map(|d| (d.key.identifier.as_str(), d.place, d.owner)).collect();
        assert_eq!(placed, [("CLM-7", Place::WatchDeploy, Loop::Deploy), ("CLM-8", Place::Closed, Loop::None)]);
        assert!(issues.calls.borrow()[0].ends_with("done Done since 1795600800"), "Done issues updated in the last seven days are read");
    }

    #[test]
    fn a_deployed_record_from_a_stranger_does_not_close_the_deploy_watch() {
        let mut cfg = config(vec![project("p1", false)]);
        cfg.allowed_authors = vec!["u1".into()];
        let mut i = issue(9, "Done", Some("p1"));
        i.comments.push(deployed_by("stranger"));
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![i.clone()]));
        let mut others = FakeOthers::default();
        others.merged.insert(i.branch.clone());
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &others, &store_in(&dir));
        assert_eq!(report.decisions[0].place, Place::WatchDeploy);
    }

    #[test]
    fn a_per_issue_error_names_the_issue() {
        struct BadPrs;
        impl PrSource for BadPrs {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Err(SourceError::Command("gh broke".into()))
            }
        }
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(12, "Todo", Some("p1"))]));
        let dir = tempfile::tempdir().unwrap();
        let report = shadow_once(&cfg, &issues, &BadPrs, &FakeOthers::default(), &store_in(&dir), NOW).unwrap();
        assert_eq!(report.errors[0].project, "name-p1");
        assert_eq!(report.errors[0].message, "CLM-12: command failed: gh broke");
        assert!(report.decisions.is_empty(), "the issue with the error has no decision");
    }

    #[test]
    fn one_bad_issue_does_not_blind_its_project() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(11, "Todo", Some("p1")), issue(12, "Todo", Some("p1")), issue(13, "In Progress", Some("p1"))]));
        let mut others = FakeOthers::default();
        others.failing_worktrees.insert("CLM-12".into());
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        let report = run(&cfg, &issues, &others, &store);
        let placed: Vec<&str> = report.decisions.iter().map(|d| d.key.identifier.as_str()).collect();
        assert_eq!(placed, ["CLM-11", "CLM-13"]);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].project, "name-p1");
        assert_eq!(report.errors[0].message, "CLM-12: command failed: CLM-12 is not a repository");
        assert_eq!(store.rows().len(), 2);
    }

    #[test]
    fn a_bug_in_bug_review_is_read_and_waits_for_a_person() {
        let mut cfg = config(vec![project("p1", false)]);
        cfg.place.bug_review = Some("Bug review".into());
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Bug review", Some("p1"))]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert!(issues.calls.borrow()[0].contains("Bug review"), "the state is asked for: {:?}", issues.calls.borrow());
        assert_eq!((report.decisions[0].place, report.decisions[0].owner), (Place::BugReview, Loop::None));
        // Without the status configured it is not asked for.
        let plain = config(vec![project("p1", false)]);
        let none = FakeIssues::default();
        run(&plain, &none, &FakeOthers::default(), &store_in(&dir));
        assert!(!none.calls.borrow()[0].contains("Bug review"));
    }

    #[test]
    fn a_run_item_is_no_request_the_workbench_places_or_lists() {
        let mut cfg = config(vec![project("p1", false)]);
        cfg.exploratory_run_label = Some("exploratoryRun".into());
        let mut run_item = issue(2, "Done", Some("p1"));
        run_item.labels = vec!["exploratoryRun".into()];
        let mut stray = issue(3, "Done", None);
        stray.labels = vec!["exploratoryRun".into()];
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), run_item, stray]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(report.decisions.iter().map(|d| d.key.identifier.as_str()).collect::<Vec<_>>(), ["CLM-1"]);
        assert!(report.unplaced.is_empty(), "no run item is left for a person to place: {:?}", report.unplaced);
    }

    #[test]
    fn a_new_issue_is_placed_for_the_intake_loop() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1"))]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(report.decisions[0].owner, Loop::Intake);
        assert_eq!(report.decisions[0].place, Place::TriageQueue);
        assert_eq!(report.decisions[0].at, NOW);
    }

    fn shop(repos: &[&str]) -> Config {
        use crate::config::{ProductConfig, ProductRepo};
        let mut cfg = config(vec![project("p1", false), project("p2", true)]);
        let repos = repos.iter().map(|r| ProductRepo { repo: r.to_string(), site: None, sonar_project_key: None, sonar_pull_requests: None }).collect();
        cfg.products = vec![ProductConfig { name: "Shop".into(), team: "Cityloom".into(), paused_projects: vec![], repos }];
        cfg.allowed_authors = vec!["bot".into()];
        cfg
    }

    fn catalog_rows(path: &std::path::Path, sql: &str) -> Vec<String> {
        let db = rusqlite::Connection::open(path).unwrap();
        let mut stmt = db.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    const PROJECTS: &str = "SELECT repo || '|' || project_id || '|' || product || '|' || project || '|' || paused FROM catalog_projects ORDER BY 1";
    const REPOS: &str = "SELECT repo || '|' || is_primary || '|' || cap_in_flight || '|' || cap_awaiting_approval || '|' || COALESCE(recorded_at, 'never') FROM catalog_repos ORDER BY 1";

    #[test]
    fn shadow_once_records_only_this_repository_s_issues() {
        let cfg = shop(&["o/r", "o/site"]);
        let elsewhere = RawIssue {
            comments: vec![Comment {
                id: "c".into(),
                author: "bot".into(),
                created_at: 1,
                body: crate::shared::testutil::plan_body("Repo: o/site\n## Change\n"),
            }],
            ..issue(2, "In Progress", Some("p1"))
        };
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![issue(1, "Todo", Some("p1")), elsewhere]));
        let dir = tempfile::tempdir().unwrap();
        let report = run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(report.decisions.iter().map(|d| d.key.identifier.as_str()).collect::<Vec<_>>(), ["CLM-1"]);
    }

    #[test]
    fn shadow_once_writes_the_catalog() {
        let cfg = shop(&["o/r"]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![]));
        let dir = tempfile::tempdir().unwrap();
        run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        let path = dir.path().join("t.db");
        assert_eq!(catalog_rows(&path, PROJECTS), ["o/r|p1|Shop|name-p1|0", "o/r|p2|Shop|name-p2|1"]);
        assert_eq!(catalog_rows(&path, REPOS), [format!("o/r|1|5|3|{NOW}")]);
    }

    #[test]
    fn a_shadow_pass_seeds_pauses() {
        let cfg = shop(&["o/r"]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![]));
        let dir = tempfile::tempdir().unwrap();
        run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        let pauses = read_pauses(&dir.path().join("t.db")).unwrap();
        assert_eq!(pauses, std::collections::HashMap::from([("p1".to_string(), false), ("p2".to_string(), true)]));
    }

    #[test]
    fn a_shadow_pass_keeps_a_toggle() {
        let cfg = config(vec![project("p1", false)]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![]));
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        store.seed_pauses(&[project("p1", true)], NOW - 10).unwrap();
        run(&cfg, &issues, &FakeOthers::default(), &store);
        assert_eq!(read_pauses(&dir.path().join("t.db")).unwrap().get("p1"), Some(&true));
    }

    #[test]
    fn without_a_product_the_team_is_the_product() {
        let cfg = config(vec![project("p1", false), project_in("p9", "Tools")]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![]));
        issues.by_team.insert("Tools".into(), Ok(vec![]));
        let dir = tempfile::tempdir().unwrap();
        run(&cfg, &issues, &FakeOthers::default(), &store_in(&dir));
        assert_eq!(catalog_rows(&dir.path().join("t.db"), PROJECTS), ["o/r|p1|Cityloom|name-p1|0", "o/r|p9|Tools|name-p9|0"]);
    }

    #[test]
    fn a_pass_with_read_errors_keeps_the_last_time() {
        let cfg = shop(&["o/r"]);
        let mut issues = FakeIssues::default();
        issues.by_team.insert("Cityloom".into(), Ok(vec![]));
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(&dir);
        run(&cfg, &issues, &FakeOthers::default(), &store);
        issues.by_team.insert("Cityloom".into(), Err(SourceError::Command("down".into())));
        shadow_once(&cfg, &issues, &FakeOthers::default(), &FakeOthers::default(), &store, NOW + 10).unwrap();
        assert_eq!(catalog_rows(&dir.path().join("t.db"), REPOS), [format!("o/r|1|5|3|{NOW}")]);
    }
}
