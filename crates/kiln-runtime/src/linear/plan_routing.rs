//! Which repository an issue belongs to: the one its newest counting plan names. Implement, merge and deploy each skip an
//! issue that belongs to another repository of their product, so exactly one repository's loops take it.

use crate::implement::rules::latest_plan;
use crate::intake::plan_repo::plan_repo_for;
use kiln_core::facts::RawIssue;
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::shared::source::to_facts;

/// The repository the issue's newest counting plan names (its listed spelling); the primary when there is no plan or the
/// plan has no `Repo:` line. `Err` when the plan names a repository the product does not list.
pub fn issue_repo(raw: &RawIssue, trust: &Trust, product_repos: &[String]) -> Result<String, String> {
    let facts = to_facts(raw, None, false, None);
    let plan = latest_plan(&facts, trust).and_then(|record| raw.comments.iter().find(|c| c.id == record.comment_id));
    // The record's body is its header line, then the plan as the planner wrote it: `Repo:` is the plan's first line.
    let text = plan.map_or("", |c| c.body.split_once('\n').map_or("", |(_, rest)| rest));
    plan_repo_for(text, product_repos)
}

/// Whether this repository's loops take the issue: the plan names this repository. A product of one repository, and a
/// run with no product, never filter. An issue whose plan names no repository of the product is taken by no one; it is
/// reported by its identifier alone, never by the plan's words.
pub fn takes(cfg: &Config, raw: &RawIssue) -> bool {
    let repos = cfg.product_repos();
    if repos.len() < 2 {
        return true;
    }
    match issue_repo(raw, &Trust::new(cfg.allowed_authors.clone()), &repos) {
        Ok(repo) => repo.eq_ignore_ascii_case(&cfg.repo),
        Err(_) => {
            eprintln!("{}: skipped, its plan names a repository that is not one of the product's", raw.key.identifier);
            false
        }
    }
}

/// Whether this repository's recording places the issue: as [`takes`], but a plan naming no repository of the product is
/// the primary's, so that the issue stays visible on one board rather than on none.
pub fn records(cfg: &Config, raw: &RawIssue) -> bool {
    let repos = cfg.product_repos();
    if repos.len() < 2 {
        return true;
    }
    let repo = issue_repo(raw, &Trust::new(cfg.allowed_authors.clone()), &repos).unwrap_or_else(|_| repos[0].clone());
    repo.eq_ignore_ascii_case(&cfg.repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::{issue, plan_body};
    use kiln_core::record::Comment;

    fn repos() -> Vec<String> {
        vec!["o/App".to_string(), "o/site".to_string()]
    }

    fn comment(id: &str, author: &str, at: i64, body: String) -> Comment {
        Comment { id: id.into(), author: author.into(), created_at: at, body }
    }

    fn with(comments: Vec<Comment>) -> RawIssue {
        RawIssue { comments, ..issue(1, "In Progress", None) }
    }

    fn trust() -> Trust {
        Trust::new(["bot".to_string()])
    }

    #[test]
    fn no_plan_is_the_primary() {
        assert_eq!(issue_repo(&with(vec![]), &trust(), &repos()), Ok("o/App".to_string()));
    }

    #[test]
    fn the_newest_counting_plan_decides_and_a_strangers_does_not_count() {
        let old = comment("a", "bot", 1, plan_body("Repo: o/site\n## Change\n"));
        let new = comment("b", "bot", 2, plan_body("## Change\n"));
        assert_eq!(issue_repo(&with(vec![old.clone(), new]), &trust(), &repos()), Ok("o/App".to_string()));
        let stranger = comment("c", "stranger", 3, plan_body("Repo: o/site\n## Change\n"));
        let old_primary = comment("d", "bot", 1, plan_body("## Change\n"));
        assert_eq!(issue_repo(&with(vec![old_primary, stranger]), &trust(), &repos()), Ok("o/App".to_string()));
        assert_eq!(issue_repo(&with(vec![old]), &trust(), &repos()), Ok("o/site".to_string()));
    }

    #[test]
    fn a_foreign_repo_is_an_error() {
        let plan = comment("a", "bot", 1, plan_body("Repo: x/y\n## Change\n"));
        assert!(issue_repo(&with(vec![plan]), &trust(), &repos()).is_err());
    }

    #[test]
    fn the_recording_takes_an_issue_in_one_repository_only() {
        use crate::config::{ProductConfig, ProductRepo};
        let product_repo = |r: &str| ProductRepo { repo: r.into(), site: None, sonar_project_key: None, sonar_pull_requests: None };
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.allowed_authors = vec!["bot".into()];
        cfg.products =
            vec![ProductConfig { name: "Shop".into(), team: "T".into(), paused_projects: vec![], repos: vec![product_repo("o/App"), product_repo("o/site")] }];
        let taken = |cfg: &mut Config, raw: &RawIssue| {
            ["o/App", "o/site"].map(|r| {
                cfg.repo = r.into();
                records(cfg, raw)
            })
        };
        let planned = |repo_line: &str| with(vec![comment("a", "bot", 1, plan_body(&format!("{repo_line}## Change\n")))]);
        assert_eq!(taken(&mut cfg, &planned("Repo: o/site\n")), [false, true]);
        assert_eq!(taken(&mut cfg, &with(vec![])), [true, false]);
        assert_eq!(taken(&mut cfg, &planned("Repo: x/y\n")), [true, false], "a foreign plan stays with the primary, so it stays visible");
    }
}
