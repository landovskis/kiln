//! The event-to-wake-up map (pure). Payloads are read for identifiers only
//! (issue key, project id, repository, head ref, event and action); no free
//! text from a payload reaches a `Wake`.

use crate::wake::{LoopKind, Reason, Wake};
use serde_json::Value;

/// A Linear project and the product its issues belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectUnit {
    pub project: String,
    pub product: String,
}

/// What the daemon is configured to accept. `product` is the one `repo` belongs to; `products` are all of them,
/// for a Linear delivery that names no project.
pub struct Expect<'a> {
    pub repo: &'a str,
    pub product: &'a str,
    pub products: &'a [String],
    pub tracker_org: &'a str,
    pub linear_projects: &'a [ProjectUnit],
    pub default_branch: &'a str,
}

/// The branch without the one `<owner>/` Linear puts before an issue's branch (`alex/clm-12-foo` -> `clm-12-foo`). Any other name is
/// returned whole, an integration branch's too: it is no issue's.
pub fn without_owner(branch: &str) -> &str {
    match branch.split_once('/') {
        Some((owner, rest))
            if owner != "integration"
                && owner.starts_with(|c: char| c.is_ascii_alphanumeric())
                && owner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) =>
        {
            rest
        }
        _ => branch,
    }
}

/// `clm-12-foo` and `alex/clm-12-foo` -> `CLM-12`: a case-insensitive `clm-`, digits, then the end or `-`.
pub fn branch_issue(head_ref: &str) -> Option<String> {
    let name = without_owner(head_ref);
    let rest = name.get(..4).filter(|p| p.eq_ignore_ascii_case("clm-")).map(|_| &name[4..])?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || rest[digits..].chars().next().is_some_and(|c| c != '-') {
        return None;
    }
    Some(format!("CLM-{}", &rest[..digits]))
}

fn parse(body: &[u8]) -> Option<Value> {
    serde_json::from_slice(body).ok()
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(v, |v, k| v.get(k))?.as_str()
}

fn wake(kind: LoopKind, project: Option<&str>, issue: Option<&str>, product: &str, reason: Reason) -> Wake {
    Wake { kind, project: project.map(String::from), issue: issue.map(String::from), product: product.to_string(), reason }.normalised()
}

/// The implement wakes for pull requests (`prs` holds objects with `head.ref`):
/// one per distinct issue, or the whole loop when none maps.
fn implement_wakes<'a>(prs: impl Iterator<Item = &'a Value>, product: &str) -> Vec<Wake> {
    let mut issues: Vec<String> = Vec::new();
    for issue in prs.filter_map(|pr| str_at(pr, &["head", "ref"]).and_then(branch_issue)) {
        if !issues.contains(&issue) {
            issues.push(issue);
        }
    }
    if issues.is_empty() {
        return vec![wake(LoopKind::Implement, None, None, product, Reason::Github)];
    }
    issues.iter().map(|i| wake(LoopKind::Implement, None, Some(i), product, Reason::Github)).collect()
}

/// `event` is the `X-GitHub-Event` value.
pub fn map_github(event: &str, body: &[u8], e: &Expect) -> Vec<Wake> {
    let Some(v) = parse(body) else { return vec![] };
    if str_at(&v, &["repository", "full_name"]) != Some(e.repo) {
        return vec![];
    }
    let g = Reason::Github;
    let merge = wake(LoopKind::Merge, None, None, e.product, g);
    let deploy = wake(LoopKind::Deploy, None, None, e.product, g);
    match event {
        "pull_request" | "pull_request_review" | "pull_request_review_comment" => {
            let mut out = implement_wakes(v.get("pull_request").into_iter(), e.product);
            out.push(merge);
            out
        }
        "check_suite" | "workflow_run" => {
            if str_at(&v, &["action"]) != Some("completed") {
                return vec![];
            }
            let prs = v.get(event).and_then(|o| o.get("pull_requests")).and_then(Value::as_array);
            let mut out = implement_wakes(prs.into_iter().flatten(), e.product);
            out.extend([merge, deploy]);
            out
        }
        "push" => {
            let on_default = str_at(&v, &["ref"]).and_then(|r| r.strip_prefix("refs/heads/")) == Some(e.default_branch);
            if !on_default {
                return vec![];
            }
            vec![merge, deploy, wake(LoopKind::Implement, None, None, e.product, g)]
        }
        _ => vec![],
    }
}

/// The issue key is read from `data.issue.identifier` (a Comment's parent
/// issue), else `data.identifier` (an Issue, and the fixture's Comment). A
/// Comment's `data.issueId` is an opaque id, not a key, so it is not used. The
/// project id is `data.projectId`, else `data.project.id`.
pub fn map_linear(body: &[u8], e: &Expect) -> Vec<Wake> {
    let Some(v) = parse(body) else { return vec![] };
    if str_at(&v, &["organizationId"]) != Some(e.tracker_org) {
        return vec![];
    }
    if !matches!(str_at(&v, &["type"]), Some("Issue" | "Comment")) || !matches!(str_at(&v, &["action"]), Some("create" | "update")) {
        return vec![];
    }
    let project = str_at(&v, &["data", "projectId"]).or_else(|| str_at(&v, &["data", "project", "id"]));
    let products: Vec<&str> = match project {
        Some(p) => match e.linear_projects.iter().find(|u| u.project == p) {
            Some(u) => vec![u.product.as_str()],
            None => return vec![],
        },
        None => e.products.iter().map(String::as_str).collect(),
    };
    let issue = str_at(&v, &["data", "issue", "identifier"]).or_else(|| str_at(&v, &["data", "identifier"])).filter(|k| is_key(k));
    let l = Reason::Linear;
    products
        .into_iter()
        .flat_map(|product| [LoopKind::Intake, LoopKind::Plan, LoopKind::Implement].map(|kind| wake(kind, project, issue, product, l)))
        .collect()
}

/// An issue key such as `CLM-12`: ASCII letters, `-`, digits.
fn is_key(s: &str) -> bool {
    s.split_once('-')
        .is_some_and(|(team, n)| !team.is_empty() && team.bytes().all(|b| b.is_ascii_alphabetic()) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PR: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/github_pull_request.json");
    const CHECK: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/github_check_suite.json");
    const PUSH_MAIN: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/github_push_main.json");
    const PUSH_OTHER: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/github_push_other.json");
    const L_COMMENT: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/linear_comment_create.json");
    const L_ISSUE: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/linear_issue_update.json");
    const L_OTHER_ORG: &str = include_str!("../../kiln-runtime/tests/fixtures/hooks/linear_other_org.json");

    fn projects() -> Vec<ProjectUnit> {
        vec![ProjectUnit { project: "proj-1".to_string(), product: "web".to_string() }]
    }

    fn products() -> Vec<String> {
        vec!["web".to_string(), "api".to_string()]
    }

    fn expect<'a>(projects: &'a [ProjectUnit], products: &'a [String]) -> Expect<'a> {
        Expect { repo: "landovskis/cityloom", product: "web", products, tracker_org: "org-1", linear_projects: projects, default_branch: "main" }
    }

    fn w(kind: LoopKind, project: Option<&str>, issue: Option<&str>, reason: Reason) -> Wake {
        Wake { kind, project: project.map(String::from), issue: issue.map(String::from), product: "web".to_string(), reason }
    }

    fn gh(event: &str, body: &str) -> Vec<Wake> {
        let (p, n) = (projects(), products());
        map_github(event, body.as_bytes(), &expect(&p, &n))
    }

    fn lin(body: &str) -> Vec<Wake> {
        let (p, n) = (projects(), products());
        map_linear(body.as_bytes(), &expect(&p, &n))
    }

    #[test]
    fn a_github_delivery_wakes_the_product_of_its_repository() {
        let (p, n) = (projects(), products());
        let e = Expect { product: "api", ..expect(&p, &n) };
        for (event, body) in [("pull_request", PR), ("check_suite", CHECK), ("push", PUSH_MAIN)] {
            let got = map_github(event, body.as_bytes(), &e);
            assert!(!got.is_empty(), "{event}");
            assert!(got.iter().all(|w| w.product == "api"), "{event}: {got:?}");
        }
    }

    #[test]
    fn a_linear_delivery_for_a_project_goes_to_its_products_wakes() {
        let p = vec![ProjectUnit { project: "proj-1".to_string(), product: "api".to_string() }];
        let n = products();
        let got = map_linear(L_ISSUE.as_bytes(), &expect(&p, &n));
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(|w| w.product == "api" && w.project.as_deref() == Some("proj-1")), "{got:?}");
    }

    #[test]
    fn a_linear_delivery_for_an_unknown_project_is_dropped() {
        let body = L_ISSUE.replace("proj-1", "proj-9");
        assert_ne!(body, L_ISSUE, "the project id is in the fixture");
        assert!(lin(&body).is_empty());
    }

    #[test]
    fn a_linear_delivery_without_a_project_wakes_every_product() {
        let body = L_ISSUE.replace("\"projectId\": \"proj-1\",", "");
        let got = lin(&body);
        assert_eq!(got.len(), 6);
        for product in ["web", "api"] {
            let kinds: Vec<LoopKind> = got.iter().filter(|w| w.product == product).map(|w| w.kind).collect();
            assert_eq!(kinds, [LoopKind::Intake, LoopKind::Plan, LoopKind::Implement], "{product}");
        }
    }

    #[test]
    fn branch_issue_reads_the_clm_prefix() {
        assert_eq!(branch_issue("clm-12-foo").as_deref(), Some("CLM-12"));
        assert_eq!(branch_issue("CLM-7").as_deref(), Some("CLM-7"));
        assert_eq!(branch_issue("Clm-30-x-y").as_deref(), Some("CLM-30"));
        assert_eq!(branch_issue("alex/clm-12-foo").as_deref(), Some("CLM-12"), "as Linear names it");
        for bad in ["", "clm-", "clm-x", "clm-12foo", "xclm-12", "feature", "main", "clm12", "integration/clm-12", "a/b/clm-12", "alex/feature"] {
            assert_eq!(branch_issue(bad), None, "{bad}");
        }
    }

    #[test]
    fn pull_request_wakes_implement_for_its_issue_and_merge() {
        let g = Reason::Github;
        let want = vec![w(LoopKind::Implement, None, Some("CLM-12"), g), w(LoopKind::Merge, None, None, g)];
        for ev in ["pull_request", "pull_request_review", "pull_request_review_comment"] {
            assert_eq!(gh(ev, PR), want, "{ev}");
        }
    }

    #[test]
    fn check_suite_wakes_implement_merge_and_deploy() {
        let g = Reason::Github;
        let want = vec![w(LoopKind::Implement, None, Some("CLM-12"), g), w(LoopKind::Merge, None, None, g), w(LoopKind::Deploy, None, None, g)];
        assert_eq!(gh("check_suite", CHECK), want);
        let run = CHECK.replace("\"check_suite\"", "\"workflow_run\"");
        assert_eq!(gh("workflow_run", &run), want);
    }

    #[test]
    fn check_suite_not_completed_wakes_nothing() {
        assert!(gh("check_suite", &CHECK.replace("\"completed\",\n  \"check_suite\"", "\"requested\",\n  \"check_suite\"")).is_empty());
    }

    #[test]
    fn check_suite_without_a_clm_pr_wakes_implement_whole_loop() {
        let body = CHECK.replace("clm-12-foo", "feature");
        let g = Reason::Github;
        let got = gh("check_suite", &body);
        assert_eq!(got[0], w(LoopKind::Implement, None, None, g));
        assert_eq!(got.len(), 3);
    }

    #[test]
    fn push_to_main_wakes_merge_deploy_and_implement_whole() {
        let g = Reason::Github;
        let want = vec![w(LoopKind::Merge, None, None, g), w(LoopKind::Deploy, None, None, g), w(LoopKind::Implement, None, None, g)];
        assert_eq!(gh("push", PUSH_MAIN), want);
    }

    #[test]
    fn push_to_another_branch_wakes_nothing() {
        assert!(gh("push", PUSH_OTHER).is_empty());
    }

    #[test]
    fn pr_without_a_clm_branch_wakes_implement_whole_loop() {
        let body = PR.replace("clm-12-foo", "feature");
        let g = Reason::Github;
        assert_eq!(gh("pull_request", &body), vec![w(LoopKind::Implement, None, None, g), w(LoopKind::Merge, None, None, g)]);
    }

    #[test]
    fn linear_issue_update_wakes_intake_plan_and_implement() {
        let l = Reason::Linear;
        let want = vec![
            w(LoopKind::Intake, Some("proj-1"), Some("CLM-12"), l),
            w(LoopKind::Plan, Some("proj-1"), Some("CLM-12"), l),
            w(LoopKind::Implement, Some("proj-1"), Some("CLM-12"), l),
        ];
        assert_eq!(lin(L_ISSUE), want);
        assert_eq!(lin(L_COMMENT), want);
    }

    #[test]
    fn linear_comment_takes_the_key_from_the_nested_issue() {
        let body = L_COMMENT.replace("\"identifier\": \"CLM-12\"", "\"issue\": { \"identifier\": \"CLM-13\" }");
        assert_eq!(lin(&body)[0], w(LoopKind::Intake, Some("proj-1"), Some("CLM-13"), Reason::Linear));
    }

    #[test]
    fn linear_without_a_project_queues_for_every_project() {
        let body = L_ISSUE.replace("\"projectId\": \"proj-1\",", "");
        let l = Reason::Linear;
        let mut want = Vec::new();
        for product in ["web", "api"] {
            for kind in [LoopKind::Intake, LoopKind::Plan, LoopKind::Implement] {
                want.push(Wake { product: product.to_string(), ..w(kind, None, Some("CLM-12"), l) });
            }
        }
        assert_eq!(lin(&body), want);
    }

    #[test]
    fn linear_without_an_issue_key_wakes_the_whole_loops() {
        let body = L_ISSUE.replace("\"identifier\": \"CLM-12\",", "");
        let l = Reason::Linear;
        assert_eq!(
            lin(&body),
            vec![w(LoopKind::Intake, Some("proj-1"), None, l), w(LoopKind::Plan, Some("proj-1"), None, l), w(LoopKind::Implement, Some("proj-1"), None, l)]
        );
    }

    #[test]
    fn linear_other_type_wakes_nothing() {
        assert!(lin(&L_ISSUE.replace("\"Issue\"", "\"Project\"")).is_empty());
    }

    #[test]
    fn linear_other_org_wakes_nothing() {
        assert!(lin(L_OTHER_ORG).is_empty());
    }

    #[test]
    fn unconfigured_project_wakes_nothing() {
        let body = L_ISSUE.replace("proj-1", "proj-9");
        assert_ne!(body, L_ISSUE, "the project id is in the fixture");
        assert!(lin(&body).is_empty());
    }

    #[test]
    fn other_repository_wakes_nothing() {
        for (ev, body) in [("pull_request", PR), ("check_suite", CHECK), ("push", PUSH_MAIN)] {
            assert!(gh(ev, &body.replace("landovskis/cityloom", "someone/else")).is_empty(), "{ev}");
        }
    }

    #[test]
    fn malformed_json_wakes_nothing() {
        for body in ["", "{", "[]", "null", "{\"repository\": 3}"] {
            assert!(gh("pull_request", body).is_empty());
            assert!(gh("push", body).is_empty());
            assert!(lin(body).is_empty());
        }
        let (p, n) = (projects(), products());
        assert!(map_github("pull_request", &[0xff, 0xfe], &expect(&p, &n)).is_empty());
    }

    #[test]
    fn unknown_event_wakes_nothing() {
        assert!(gh("issues", PR).is_empty());
        assert!(gh("", PR).is_empty());
        assert!(gh("ping", PR).is_empty());
    }

    #[test]
    fn deploy_and_merge_wakes_carry_no_project_or_issue() {
        for wake in gh("check_suite", CHECK).into_iter().chain(gh("push", PUSH_MAIN)) {
            if wake.kind.is_global() {
                assert_eq!((wake.project, wake.issue), (None, None));
            }
        }
    }

    #[test]
    fn ideate_and_feature_are_not_woken_by_linear_or_github_events() {
        let bodies = [r#"{"action":"closed"}"#, "{}", r#"{"action":"update","type":"Issue"}"#];
        let mut all = Vec::new();
        for event in ["pull_request", "push", "check_suite", "status", "issues", "ping"] {
            for body in bodies {
                all.push(gh(event, body));
            }
        }
        all.extend(bodies.iter().map(|b| lin(b)));
        for wakes in all {
            assert!(wakes.iter().all(|w| !matches!(w.kind, LoopKind::Ideate | LoopKind::Feature)), "{wakes:?}");
        }
    }
}
