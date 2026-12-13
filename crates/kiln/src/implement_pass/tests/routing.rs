//! The implement loop takes only the issues whose plan names its own repository (Kiln products, Task 5).

use super::*;
use crate::shared::testutil::{plan_body, product_of};

const PLAN: &str = "## Change\nDraw the street.\n";

/// A rig of the product `o/r` (primary) and `o/site`, run as `repo`'s loop, whose issue's newest plan is `plan`.
fn rig_as(repo: &str, plan: Option<&str>) -> Rig {
    let mut rig = Rig::new();
    rig.cfg.products = vec![product_of(&["o/r", "o/site"])];
    rig.cfg.repo = repo.to_string();
    if let Some(plan) = plan {
        rig.w.add_comment("bot", &plan_body(plan));
    }
    rig
}

fn dry(rig: &Rig) -> ImplementReport {
    rig.run_with(ImplementOpts {
        dry_run: true,
        ..Default::default()
    })
}

#[test]
fn implement_takes_only_its_repos_issues() {
    let plan = format!("Repo: o/site\n{PLAN}");
    let primary = rig_as("o/r", Some(&plan));
    assert!(
        dry(&primary).lines.is_empty(),
        "the primary does not take a plan for o/site"
    );
    primary.run();
    assert!(primary.w.written().is_empty(), "nothing is written for it");
    let site = rig_as("o/SITE", Some(&plan));
    assert_eq!(
        dry(&site).lines,
        ["CLM-7: would make the workspace"],
        "the name is matched without regard to case"
    );
}

#[test]
fn old_plan_without_a_line_is_the_primary_in_every_loop_implement() {
    let primary = rig_as("o/r", None);
    assert_eq!(dry(&primary).lines, ["CLM-7: would make the workspace"]);
    let site = rig_as("o/site", None);
    assert!(dry(&site).lines.is_empty());
}

#[test]
fn a_plan_naming_a_foreign_repo_is_taken_by_nobody_implement() {
    for repo in ["o/r", "o/site"] {
        let rig = rig_as(repo, Some(&format!("Repo: x/y\n{PLAN}")));
        let report = dry(&rig);
        assert!(
            report.lines.is_empty() && report.errors.is_empty(),
            "{repo}: {report:?}"
        );
    }
}

#[test]
fn a_single_repo_product_never_filters_implement() {
    let mut rig = rig_as("o/r", Some(&format!("Repo: x/y\n{PLAN}")));
    rig.cfg.products = vec![product_of(&["o/r"])];
    assert_eq!(dry(&rig).lines, ["CLM-7: would make the workspace"]);
}
