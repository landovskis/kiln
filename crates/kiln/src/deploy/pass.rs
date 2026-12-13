//! One pass of the deploy loop (`factory-deploy`, sections 1 to 3): plan what
//! the merged issues need, then apply it. Planning reads only; applying
//! writes to Linear, to git and to Kiln's own store.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use kiln_core::deploy::{
    Candidate, DeployVerdict, Deployed, Group, MergeFacts, WINDOW_SECONDS, judge, judged_at,
    partition,
};
use kiln_core::facts::{IssueKey, RawIssue};
use kiln_core::record::{Record, RecordKind};
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::deploy::github::{DeployReads, GitDiff, MergedPr};
use crate::deploy::site::{self, SiteFailure, SiteProbe};
use crate::git::github::GhRunner;
use crate::linear::projects::Projects;
use crate::linear::write::IssueWriter;
use crate::shared::source::{BranchPrs, IssueSource, PrSource, SourceError, to_facts};
use crate::store::{DeployAction, Store};

/// The deploy-side reads, behind one trait so tests need no GitHub.
pub trait DeployReader {
    /// The PR's merge commit and merge time; `None` unless it is `MERGED`.
    fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError>;
    /// PR number to the integration PR that merged it.
    fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError>;
    fn merge_facts(
        &self,
        pr: u64,
        merge_sha: &str,
        merged_at: i64,
        after_cleared_failure: bool,
    ) -> Result<MergeFacts, SourceError>;
}

impl<R: GhRunner, G: GitDiff> DeployReader for DeployReads<R, G> {
    fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
        DeployReads::merged_pr(self, pr)
    }
    fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError> {
        DeployReads::batches(self)
    }
    fn merge_facts(
        &self,
        pr: u64,
        merge_sha: &str,
        merged_at: i64,
        after_cleared_failure: bool,
    ) -> Result<MergeFacts, SourceError> {
        DeployReads::merge_facts(self, pr, merge_sha, merged_at, after_cleared_failure)
    }
}

/// Removes a finished issue's worktree and local branch.
pub trait Worktrees {
    fn remove(&self, identifier: &str, branch: &str) -> Result<(), SourceError>;
}

/// The real worktrees, removed from the main checkout.
pub struct LocalWorktrees {
    pub main_checkout: PathBuf,
    pub worktrees: PathBuf,
}

impl Worktrees for LocalWorktrees {
    fn remove(&self, identifier: &str, branch: &str) -> Result<(), SourceError> {
        crate::deploy::cleanup::remove_worktree(
            &self.main_checkout,
            &self.worktrees,
            identifier,
            branch,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    PostDeployed {
        identifier: String,
        branch: String,
        merge_sha: String,
        body: String,
        nothing_to_deploy: bool,
    },
    HandBack {
        identifier: String,
        merge_sha: String,
        body: String,
    },
    Finish {
        identifier: String,
        branch: String,
        merge_sha: String,
    },
    Wait {
        merge_sha: String,
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Reads that failed; what they would have decided waits for the next pass.
    pub errors: Vec<String>,
}

pub struct Reads<'a> {
    pub cfg: &'a Config,
    pub issues: &'a dyn IssueSource,
    pub prs: &'a dyn PrSource,
    pub deploys: &'a dyn DeployReader,
    pub site: &'a dyn SiteProbe,
}

pub struct Writes<'a> {
    pub issues: &'a dyn IssueWriter,
    pub worktrees: &'a dyn Worktrees,
    /// `None` in a dry run, which must not create or touch the database.
    pub store: Option<&'a Store>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub plan: Plan,
    /// Steps that failed in `apply`, each naming its issue.
    pub failures: Vec<String>,
}

/// An issue merged and not yet closed out, with what planning needs of it.
struct Seen {
    key: IssueKey,
    branch: String,
    labels: Vec<String>,
    /// The sha, and the time in seconds, of the issue's trusted `merged` record.
    merged_record: Option<(String, i64)>,
    /// The issue's own PR: from its `merged` record, else its `PR` record, else GitHub's.
    own_pr: Option<u64>,
    handed_back_deploy: bool,
}

/// What reading one issue decides.
enum Seeing {
    /// A trusted `deployed` record, a merged PR and a state that is not closed.
    Finish(Seen),
    /// Merged and not recorded as deployed.
    Watch(Seen),
    Skip,
}

/// The PR number of `https://github.com/<repo>/pull/<n>`.
fn pr_number(url: &str) -> Option<u64> {
    let (_, tail) = url.rsplit_once("/pull/")?;
    tail.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

fn see(
    raw: &RawIssue,
    cfg: &Config,
    trust: &Trust,
    prs: &dyn PrSource,
) -> Result<Seeing, SourceError> {
    let BranchPrs { pr, merged } = prs.prs_for_branch(&raw.branch)?;
    let branch_pr = pr.as_ref().map(|p| p.number);
    let open_pr = pr.as_ref().is_some_and(|p| p.open);
    let facts = to_facts(raw, pr, merged, None);
    let counted: Vec<&Record> = facts.records.iter().filter(|r| trust.counts(r)).collect();
    let merged_record = counted
        .iter()
        .filter_map(|r| match &r.kind {
            RecordKind::Merged { url, sha } => Some((url.as_str(), sha.as_str(), r.created_at)),
            _ => None,
        })
        .max_by_key(|found| found.2);
    let pr_url = counted
        .iter()
        .filter_map(|r| match &r.kind {
            RecordKind::Pr { url } => Some((url.as_str(), r.created_at)),
            _ => None,
        })
        .max_by_key(|found| found.1)
        .map(|found| found.0);
    let deployed = counted
        .iter()
        .any(|r| matches!(r.kind, RecordKind::Deployed { .. }));
    let handed_back_deploy = counted
        .iter()
        .any(|r| matches!(&r.kind, RecordKind::HandedBack { station } if station == "deploy"));
    let waiting = raw.labels.iter().any(|l| cfg.place.wait_labels.contains(l));
    let is_merged = merged || merged_record.is_some();

    let seen = Seen {
        key: raw.key.clone(),
        branch: raw.branch.clone(),
        labels: raw.labels.clone(),
        merged_record: merged_record.map(|(_, sha, at)| (sha.to_string(), at / 1000)),
        own_pr: merged_record
            .and_then(|m| pr_number(m.0))
            .or_else(|| pr_url.and_then(pr_number))
            .or(branch_pr),
        handed_back_deploy,
    };
    Ok(match (deployed, is_merged) {
        // A new open PR on the branch is rework: its issue is not closed out.
        (true, true) if !waiting && !open_pr && !cfg.place.closed.contains(&raw.state) => {
            Seeing::Finish(seen)
        }
        // The same new open PR: rework, whose old merge is not this loop's to judge.
        (false, true) if !open_pr => Seeing::Watch(seen),
        _ => Seeing::Skip,
    })
}

/// A closed issue is read for this long after its last update: Linear may close
/// it when its PR merges, and it waits for its deploy.
const DONE_WINDOW_SECS: i64 = 7 * 86_400;

const HANDED_BACK: &str = "**Factory \u{b7} handed back** (deploy)";

/// PR reads of one pass, each made once.
struct PrReads<'a> {
    deploys: &'a dyn DeployReader,
    seen: HashMap<u64, Result<Option<MergedPr>, SourceError>>,
}

impl PrReads<'_> {
    fn merged(&mut self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
        self.seen
            .entry(pr)
            .or_insert_with(|| self.deploys.merged_pr(pr))
            .clone()
    }
}

/// Reads the issues, groups the merged ones by merge commit and decides each
/// group from its deploy and the live site. Reads only; a read that fails is
/// reported in `errors` and costs only what depended on it.
pub fn plan_pass(r: &Reads, now: i64) -> Plan {
    let cfg = r.cfg;
    let mut plan = Plan::default();
    let trust = Trust::new(cfg.allowed_authors.clone());
    let routes = Projects::new(cfg);
    let states = [cfg.place.working.clone(), cfg.place.review.clone()];

    // 1. The issues.
    let (mut finish, mut watch) = (Vec::new(), Vec::new());
    let mut teams: Vec<&str> = Vec::new();
    for project in &cfg.projects {
        if !teams.contains(&project.team.as_str()) {
            teams.push(&project.team);
        }
    }
    for team in teams {
        let raws =
            match r
                .issues
                .issues_for_team(team, &states, &cfg.done_state, now - DONE_WINDOW_SECS)
            {
                Ok(raws) => raws,
                Err(e) => {
                    plan.errors.push(format!("{team}: {e}"));
                    continue;
                }
            };
        for raw in raws.iter().filter(|raw| {
            routes.route(raw.project_id.as_deref()).is_some()
                && crate::linear::plan_routing::takes(cfg, raw)
        }) {
            match see(raw, cfg, &trust, r.prs) {
                Ok(Seeing::Finish(seen)) => finish.push(seen),
                Ok(Seeing::Watch(seen)) => watch.push(seen),
                Ok(Seeing::Skip) => {}
                Err(e) => plan.errors.push(format!("{}: {e}", raw.key.identifier)),
            }
        }
    }
    for seen in finish {
        let merge_sha = seen.merged_record.map(|(sha, _)| sha).unwrap_or_default();
        plan.actions.push(Action::Finish {
            identifier: seen.key.identifier,
            branch: seen.branch,
            merge_sha,
        });
    }

    // 2. Their PRs: the sha of each issue the merge loop has not recorded.
    let mut prs = PrReads {
        deploys: r.deploys,
        seen: HashMap::new(),
    };
    let mut ready: Vec<(Seen, String)> = Vec::new();
    for seen in watch {
        if let Some((sha, _)) = &seen.merged_record {
            let sha = sha.clone();
            ready.push((seen, sha));
            continue;
        }
        let Some(pr) = seen.own_pr else {
            plan.errors
                .push(format!("{}: no PR is known to read", seen.key.identifier));
            continue;
        };
        match prs.merged(pr) {
            Ok(Some(merged)) => ready.push((seen, merged.sha)),
            // Not merged: not this loop's.
            Ok(None) => {}
            Err(e) => plan.errors.push(format!("{}: {e}", seen.key.identifier)),
        }
    }
    if ready.is_empty() {
        return plan;
    }

    // 3. The batches, read last, after every PR read of step 2.
    let batches = match r.deploys.batches() {
        Ok(batches) => Some(batches),
        Err(e) => {
            plan.errors.push(format!("the batch list could not be read ({e}): no issue is taken by its PR record this pass"));
            None
        }
    };
    let mut candidates = Vec::new();
    let mut members: HashMap<IssueKey, Seen> = HashMap::new();
    for (seen, merge_sha) in ready {
        let by_record = seen.merged_record.is_some();
        let Some(pr) = seen.own_pr else {
            plan.errors
                .push(format!("{}: no PR is known", seen.key.identifier));
            continue;
        };
        let batch_pr = batches.as_ref().and_then(|b| b.get(&pr).copied());
        // A PR a batch lists is the merge loop's until it posts its `merged` record.
        if !by_record && (batches.is_none() || batch_pr.is_some()) {
            continue;
        }
        candidates.push(Candidate {
            key: seen.key.clone(),
            labels: seen.labels.clone(),
            merge_sha,
            pr,
            batch_pr,
            handed_back_deploy: seen.handed_back_deploy,
        });
        members.insert(seen.key.clone(), seen);
    }

    // 4. Judge each group, once.
    let (watched, held) = partition(
        &candidates,
        &cfg.deploy_failed_label,
        &cfg.place.wait_labels,
    );
    // Held groups are named in the plan (a dry run shows them) and written nowhere.
    plan.actions.extend(held.into_iter().map(|h| Action::Wait {
        merge_sha: h.merge_sha,
        why: h.why,
    }));
    for group in watched {
        let issues: Vec<&Seen> = group.issues.iter().filter_map(|k| members.get(k)).collect();
        let merged_at = match group_merged_at(&group, &issues, batches.is_some(), &mut prs) {
            Ok(at) => at,
            Err(e) => {
                plan.errors.push(format!("{}: {e}", group.merge_sha));
                continue;
            }
        };
        let facts = match r.deploys.merge_facts(
            group.pr,
            &group.merge_sha,
            merged_at,
            group.after_cleared_failure,
        ) {
            Ok(facts) => facts,
            Err(e) => {
                plan.errors.push(format!("{}: {e}", group.merge_sha));
                continue;
            }
        };
        let verdict = match judge(&facts, now) {
            DeployVerdict::Pending(why) => {
                plan.actions.push(Action::Wait {
                    merge_sha: group.merge_sha.clone(),
                    why,
                });
                continue;
            }
            DeployVerdict::Failed(reason) => Err(format!("FAILED: {reason}")),
            DeployVerdict::Ready(deployed) => {
                let url = match &deployed {
                    Deployed::Deployed { url, .. } | Deployed::NothingToDeploy { url } => url,
                };
                let answer = match site::check(r.site) {
                    Ok(()) => None,
                    Err(SiteFailure::Answered(answer)) => Some(answer),
                    // Nothing is known of a site that did not answer: try again next
                    // pass, until it has not answered for as long as a deploy may take.
                    Err(SiteFailure::Unreachable(why))
                        if now >= judged_at(&facts) + WINDOW_SECONDS =>
                    {
                        Some(format!("no answer: {why}"))
                    }
                    Err(SiteFailure::Unreachable(why)) => {
                        plan.errors.push(format!(
                            "{}: the live site could not be reached ({why})",
                            group.merge_sha
                        ));
                        continue;
                    }
                };
                match answer {
                    None => Ok(deployed),
                    Some(answer) => {
                        let quoted: Vec<String> =
                            answer.lines().map(|l| format!("> {l}")).collect();
                        Err(format!(
                            "FAILED: the live site did not answer as it should after the deploy ({url}):\n{}",
                            quoted.join("\n")
                        ))
                    }
                }
            }
        };
        for issue in issues {
            let (identifier, merge_sha) = (issue.key.identifier.clone(), group.merge_sha.clone());
            plan.actions.push(match &verdict {
                Ok(deployed) => Action::PostDeployed {
                    identifier,
                    branch: issue.branch.clone(),
                    merge_sha,
                    body: deployed_body(deployed),
                    nothing_to_deploy: matches!(deployed, Deployed::NothingToDeploy { .. }),
                },
                Err(reasons) => Action::HandBack {
                    identifier,
                    merge_sha,
                    body: format!("{HANDED_BACK}\n{reasons}"),
                },
            });
        }
    }
    plan
}

/// When the group's merge happened, in epoch seconds: the PR's `mergedAt` (the
/// integration PR's for a batch), else the earliest `merged` record's time. The
/// PR is not asked when the batch list is unknown, since an issue's own PR may
/// have merged into the integration branch long before the batch.
fn group_merged_at(
    group: &Group,
    issues: &[&Seen],
    batches_known: bool,
    prs: &mut PrReads,
) -> Result<i64, SourceError> {
    if batches_known && let Some(merged) = prs.merged(group.pr)? {
        return Ok(merged.merged_at);
    }
    issues
        .iter()
        .filter_map(|i| i.merged_record.as_ref().map(|(_, at)| *at))
        .min()
        .ok_or_else(|| SourceError::Malformed("the merge time is not known".into()))
}

fn deployed_body(d: &Deployed) -> String {
    match d {
        Deployed::Deployed { url, note: None } => format!("**Factory \u{b7} deployed** {url}"),
        Deployed::Deployed {
            url,
            note: Some(note),
        } => format!("**Factory \u{b7} deployed** {url}\n{note}"),
        Deployed::NothingToDeploy { url } => {
            format!("**Factory \u{b7} deployed** {url} (nothing to deploy)")
        }
    }
}

type Step<'a> = (String, Box<dyn Fn() -> Result<(), SourceError> + 'a>);

/// Runs the steps in order, stopping at the first that fails: what was done,
/// and the failing step with its error.
fn run_steps(steps: Vec<Step>) -> (String, Option<String>) {
    let mut done: Vec<String> = Vec::new();
    for (name, step) in steps {
        if let Err(e) = step() {
            let before = if done.is_empty() {
                String::new()
            } else {
                format!("{}; ", done.join(", "))
            };
            return (
                format!("{before}failed at {name}: {e}"),
                Some(format!("{name}: {e}")),
            );
        }
        done.push(name);
    }
    (done.join(", "), None)
}

/// Applies the actions, each issue's steps in order; a step that fails stops
/// that issue only. Every action is also stored. `Err` lists the failures, each
/// naming its issue.
pub fn apply(actions: &[Action], cfg: &Config, w: &Writes, now: i64) -> Result<(), Vec<String>> {
    // Without a store the actions could not be recorded: write nothing.
    let Some(store) = w.store else {
        return Err(vec!["no store to record the actions in".to_string()]);
    };
    let mut failures = Vec::new();
    for action in actions {
        let close = |identifier: &str, branch: &str| -> Vec<Step> {
            let (id, id2, branch) = (
                identifier.to_string(),
                identifier.to_string(),
                branch.to_string(),
            );
            vec![
                (
                    format!("moved to {}", cfg.done_state),
                    Box::new({
                        let id = id.clone();
                        move || w.issues.set_state(&id, &cfg.done_state)
                    }),
                ),
                (
                    format!("removed the label {}", cfg.feasible_label),
                    Box::new(move || w.issues.remove_label(&id, &cfg.feasible_label)),
                ),
                (
                    "removed the worktree and branch".to_string(),
                    Box::new(move || w.worktrees.remove(&id2, &branch)),
                ),
            ]
        };
        let (identifier, merge_sha, kind, steps) = match action {
            Action::Wait { .. } => continue,
            Action::PostDeployed {
                identifier,
                branch,
                merge_sha,
                body,
                nothing_to_deploy,
            } => {
                let kind = if *nothing_to_deploy {
                    "nothing_to_deploy"
                } else {
                    "deployed"
                };
                let mut steps: Vec<Step> = vec![(
                    "posted the record".to_string(),
                    Box::new(|| w.issues.post_comment(identifier, body)),
                )];
                steps.extend(close(identifier, branch));
                (identifier, merge_sha, kind, steps)
            }
            Action::Finish {
                identifier,
                branch,
                merge_sha,
            } => (identifier, merge_sha, "finished", close(identifier, branch)),
            Action::HandBack {
                identifier,
                merge_sha,
                body,
            } => {
                let steps: Vec<Step> = vec![
                    (
                        format!("labelled {}", cfg.deploy_failed_label),
                        Box::new(|| w.issues.add_label(identifier, &cfg.deploy_failed_label)),
                    ),
                    (
                        "posted the handed-back record".to_string(),
                        Box::new(|| w.issues.post_comment(identifier, body)),
                    ),
                    (
                        format!("moved to {}", cfg.place.working),
                        Box::new(|| w.issues.set_state(identifier, &cfg.place.working)),
                    ),
                ];
                (identifier, merge_sha, "handed_back", steps)
            }
        };
        let (detail, failure) = run_steps(steps);
        if let Some(failure) = failure {
            failures.push(format!("{identifier}: {failure}"));
        }
        let row = DeployAction {
            repo: cfg.repo.clone(),
            identifier: identifier.clone(),
            merge_sha: merge_sha.clone(),
            action: kind.to_string(),
            detail,
            at: now,
        };
        if let Err(e) = store.record_deploy_action(&row) {
            failures.push(format!("{identifier}: the action could not be stored: {e}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

/// Plans a pass and, unless `dry_run`, applies it. A dry run changes nothing in
/// Linear, the worktrees or the Kiln database; `origin/main` is fetched (its
/// remote-tracking ref is updated).
pub fn deploy_once(r: &Reads, w: &Writes, dry_run: bool, now: i64) -> PassReport {
    let plan = plan_pass(r, now);
    let failures = if dry_run {
        Vec::new()
    } else {
        apply(&plan.actions, r.cfg, w, now)
            .err()
            .unwrap_or_default()
    };
    PassReport { plan, failures }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::{FakeIssues, FakeOthers, config, issue, project};
    use kiln_core::deploy::{JobFacts, RunFacts, RunStatus};
    use kiln_core::facts::{PrFacts, RawIssue};
    use kiln_core::record::Comment;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const MERGED_AT: i64 = 1_000_000;
    const NOW: i64 = MERGED_AT + 600;
    const SHA: &str = "abc123";
    const RUN: &str = "https://runs/1";

    fn comment(id: &str, author: &str, body: &str) -> Comment {
        Comment {
            id: id.into(),
            author: author.into(),
            created_at: (MERGED_AT + 10) * 1000,
            body: body.into(),
        }
    }

    /// An issue merged through the PR numbered like itself, with its `merged` record.
    fn merged_issue(n: u32, sha: &str) -> RawIssue {
        let mut i = issue(n, "In Review", Some("p1"));
        i.labels = vec!["S-feasible".into()];
        i.comments.push(comment(
            "m",
            "u1",
            &format!("**Factory \u{b7} merged** https://github.com/o/r/pull/{n} `{sha}` (batch https://github.com/o/r/pull/50, 0.1.0)"),
        ));
        i
    }

    /// An issue merged with only its `PR` record.
    fn pr_issue(n: u32) -> RawIssue {
        let mut i = issue(n, "In Review", Some("p1"));
        i.comments.push(comment(
            "p",
            "u1",
            &format!("**Factory \u{b7} PR** https://github.com/o/r/pull/{n}"),
        ));
        i
    }

    fn with_comment(mut i: RawIssue, body: &str) -> RawIssue {
        i.comments.push(comment("x", "u1", body));
        i
    }

    fn job(name: &str, conclusion: &str) -> JobFacts {
        JobFacts {
            name: name.into(),
            conclusion: Some(conclusion.into()),
        }
    }

    fn run(status: RunStatus, jobs: Vec<JobFacts>) -> RunFacts {
        RunFacts {
            id: 1,
            url: RUN.into(),
            status,
            conclusion: None,
            created_at: MERGED_AT + 60,
            jobs,
        }
    }

    fn deployed_run() -> RunFacts {
        run(
            RunStatus::Completed,
            vec![
                job("Build for deploy", "success"),
                job("Deploy to Railway", "success"),
            ],
        )
    }

    fn facts(postsubmit: RunFacts) -> MergeFacts {
        MergeFacts {
            merge_sha: SHA.into(),
            merged_at: MERGED_AT,
            changes_website: false,
            docs_only: false,
            postsubmit: Some(postsubmit),
            docs: None,
            later_deploying: None,
            after_cleared_failure: false,
            commit_url: "https://commit/abc".into(),
        }
    }

    struct FakeDeploys {
        merged: HashMap<u64, MergedPr>,
        batches: Result<BTreeMap<u64, u64>, SourceError>,
        facts: HashMap<String, MergeFacts>,
        merged_error: Option<u64>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeDeploys {
        /// PRs 11 and 12 merged through integration PR 50, whose merge commit is `SHA`.
        fn batch(f: MergeFacts) -> FakeDeploys {
            FakeDeploys {
                merged: HashMap::from([(
                    50,
                    MergedPr {
                        sha: SHA.into(),
                        merged_at: MERGED_AT,
                    },
                )]),
                batches: Ok(BTreeMap::from([(11, 50), (12, 50)])),
                facts: HashMap::from([(SHA.to_string(), f)]),
                merged_error: None,
                calls: RefCell::default(),
            }
        }
    }

    impl DeployReader for FakeDeploys {
        fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
            self.calls.borrow_mut().push(format!("merged_pr {pr}"));
            if self.merged_error == Some(pr) {
                return Err(SourceError::Command("gh pr view failed".into()));
            }
            Ok(self.merged.get(&pr).cloned())
        }
        fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError> {
            self.calls.borrow_mut().push("batches".into());
            self.batches.clone()
        }
        fn merge_facts(
            &self,
            pr: u64,
            merge_sha: &str,
            merged_at: i64,
            after_cleared_failure: bool,
        ) -> Result<MergeFacts, SourceError> {
            self.calls
                .borrow_mut()
                .push(format!("merge_facts {pr} {merge_sha} {merged_at}"));
            self.facts
                .get(merge_sha)
                .cloned()
                .map(|f| MergeFacts {
                    after_cleared_failure,
                    ..f
                })
                .ok_or_else(|| SourceError::Command("no facts".into()))
        }
    }

    struct FakeSite(Result<(u16, u16, String), SourceError>);

    impl SiteProbe for FakeSite {
        fn home(&self) -> Result<u16, SourceError> {
            self.0.clone().map(|(home, _, _)| home)
        }
        fn me(&self) -> Result<(u16, String), SourceError> {
            self.0.clone().map(|(_, me, body)| (me, body))
        }
    }

    fn healthy_site() -> FakeSite {
        FakeSite(Ok((200, 401, String::new())))
    }

    #[derive(Default)]
    struct Recorder {
        calls: RefCell<Vec<String>>,
        /// A call that fails, as `"<method> <identifier>"`.
        fail: Option<String>,
    }

    impl Recorder {
        fn note(&self, method: &str, identifier: &str, rest: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(
                format!("{method} {identifier} {rest}")
                    .trim_end()
                    .to_string(),
            );
            if self.fail.as_deref() == Some(&format!("{method} {identifier}")) {
                return Err(SourceError::Command("refused".into()));
            }
            Ok(())
        }
    }

    impl IssueWriter for Recorder {
        fn post_comment(&self, identifier: &str, body: &str) -> Result<(), SourceError> {
            self.note("post", identifier, body)
        }
        fn set_state(&self, identifier: &str, state: &str) -> Result<(), SourceError> {
            self.note("state", identifier, state)
        }
        fn add_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
            self.note("label", identifier, label)
        }
        fn remove_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
            self.note("unlabel", identifier, label)
        }
    }

    impl Worktrees for Recorder {
        fn remove(&self, identifier: &str, branch: &str) -> Result<(), SourceError> {
            self.note("worktree", identifier, branch)
        }
    }

    struct World {
        cfg: Config,
        issues: FakeIssues,
        others: FakeOthers,
        deploys: FakeDeploys,
        site: FakeSite,
        recorder: Recorder,
        store: Store,
        _dir: tempfile::TempDir,
    }

    impl World {
        fn new(raws: Vec<RawIssue>, deploys: FakeDeploys) -> World {
            let mut cfg = config(vec![project("p1", false)]);
            cfg.allowed_authors = vec!["u1".into()];
            let mut others = FakeOthers::default();
            for r in &raws {
                others.merged.insert(r.branch.clone());
            }
            let mut issues = FakeIssues::default();
            issues.by_team.insert("Cityloom".into(), Ok(raws));
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("t.db")).unwrap();
            World {
                cfg,
                issues,
                others,
                deploys,
                site: healthy_site(),
                recorder: Recorder::default(),
                store,
                _dir: dir,
            }
        }

        fn reads(&self) -> Reads<'_> {
            Reads {
                cfg: &self.cfg,
                issues: &self.issues,
                prs: &self.others,
                deploys: &self.deploys,
                site: &self.site,
            }
        }

        fn writes(&self) -> Writes<'_> {
            Writes {
                issues: &self.recorder,
                worktrees: &self.recorder,
                store: Some(&self.store),
            }
        }

        fn plan(&self) -> Plan {
            plan_pass(&self.reads(), NOW)
        }

        fn calls(&self) -> Vec<String> {
            self.recorder.calls.borrow().clone()
        }
    }

    fn batch_world(site_run: RunFacts) -> World {
        World::new(
            vec![merged_issue(11, SHA), merged_issue(12, SHA)],
            FakeDeploys::batch(facts(site_run)),
        )
    }

    /// The identifiers the loop of `repo` (in the product `o/r` + `o/site`) acts on, for CLM-11 planned as `plan_11` and
    /// CLM-12 planned as `plan_12` (`None`: an old plan with no `Repo:` line).
    fn routed(repo: &str, products: &[&str], plan_11: &str, plan_12: Option<&str>) -> Vec<String> {
        let plan = |text: &str| {
            with_comment(
                merged_issue(11, SHA),
                &crate::shared::testutil::plan_body(text),
            )
        };
        let second = match plan_12 {
            Some(text) => with_comment(
                merged_issue(12, SHA),
                &crate::shared::testutil::plan_body(text),
            ),
            None => merged_issue(12, SHA),
        };
        let mut w = World::new(
            vec![plan(plan_11), second],
            FakeDeploys::batch(facts(deployed_run())),
        );
        w.cfg.products = vec![crate::shared::testutil::product_of(products)];
        w.cfg.repo = repo.to_string();
        let mut ids: Vec<String> = w
            .plan()
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::PostDeployed { identifier, .. }
                | Action::HandBack { identifier, .. }
                | Action::Finish { identifier, .. } => Some(identifier.clone()),
                Action::Wait { .. } => None,
            })
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn merge_and_deploy_follow_the_plan_repo_deploy() {
        let site = "Repo: o/site\n## Change\n";
        assert_eq!(
            routed(
                "o/r",
                &["o/r", "o/site"],
                site,
                Some("Repo: o/r\n## Change\n")
            ),
            ["CLM-12"]
        );
        assert_eq!(
            routed(
                "o/site",
                &["o/r", "o/site"],
                site,
                Some("Repo: o/r\n## Change\n")
            ),
            ["CLM-11"]
        );
    }

    #[test]
    fn old_plan_without_a_line_is_the_primary_in_every_loop_deploy() {
        assert_eq!(
            routed("o/r", &["o/r", "o/site"], "## Change\n", None),
            ["CLM-11", "CLM-12"]
        );
        assert!(routed("o/site", &["o/r", "o/site"], "## Change\n", None).is_empty());
    }

    #[test]
    fn a_plan_naming_a_foreign_repo_is_taken_by_nobody_deploy() {
        // CLM-11 names a repo nobody lists; CLM-12 has no plan and belongs to the primary.
        assert_eq!(
            routed("o/r", &["o/r", "o/site"], "Repo: x/y\n## Change\n", None),
            ["CLM-12"]
        );
        assert_eq!(
            routed("o/site", &["o/r", "o/site"], "Repo: x/y\n## Change\n", None),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_single_repo_product_never_filters_deploy() {
        assert_eq!(
            routed("o/r", &["o/r"], "Repo: x/y\n## Change\n", None),
            ["CLM-11", "CLM-12"]
        );
    }

    #[test]
    fn a_deployed_group_posts_one_record_per_issue_then_closes_removes_the_label_and_the_worktree()
    {
        let w = batch_world(deployed_run());
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(report.plan.errors, Vec::<String>::new());
        let body = format!("**Factory \u{b7} deployed** {RUN}");
        assert_eq!(
            w.calls(),
            [
                format!("post CLM-11 {body}"),
                "state CLM-11 Done".to_string(),
                "unlabel CLM-11 S-feasible".to_string(),
                "worktree CLM-11 factory/clm-11".to_string(),
                format!("post CLM-12 {body}"),
                "state CLM-12 Done".to_string(),
                "unlabel CLM-12 S-feasible".to_string(),
                "worktree CLM-12 factory/clm-12".to_string(),
            ]
        );
        // The batch's merge time is the integration PR's, read once for the group.
        assert!(
            w.deploys
                .calls
                .borrow()
                .contains(&format!("merge_facts 50 {SHA} {MERGED_AT}"))
        );
        let rows = w.store.deploy_actions();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (
                rows[0].repo.as_str(),
                rows[0].identifier.as_str(),
                rows[0].merge_sha.as_str(),
                rows[0].action.as_str(),
                rows[0].at
            ),
            ("o/r", "CLM-11", SHA, "deployed", NOW)
        );
        assert_eq!(rows[1].identifier, "CLM-12");
    }

    #[test]
    fn nothing_to_deploy_posts_the_record_with_the_suffix() {
        let mut f = facts(deployed_run());
        f.docs_only = true;
        f.postsubmit = None;
        let w = World::new(vec![merged_issue(11, SHA)], FakeDeploys::batch(f));
        let plan = w.plan();
        let [Action::PostDeployed { body, .. }] = plan.actions.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(
            body,
            "**Factory \u{b7} deployed** https://commit/abc (nothing to deploy)"
        );
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(w.store.deploy_actions()[0].action, "nothing_to_deploy");
    }

    #[test]
    fn a_failed_deploy_labels_posts_the_handed_back_record_and_moves_the_issue_to_working() {
        let failed = run(
            RunStatus::Completed,
            vec![
                job("Build for deploy", "success"),
                job("Deploy to Railway", "failure"),
            ],
        );
        let w = batch_world(failed);
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        let calls = w.calls();
        assert_eq!(calls.len(), 6, "{calls:?}");
        assert_eq!(calls[0], "label CLM-11 S-deploy-failed");
        assert!(
            calls[1].starts_with("post CLM-11 **Factory \u{b7} handed back** (deploy)\n"),
            "{calls:?}"
        );
        assert!(
            calls[1].contains("Deploy to Railway: failure"),
            "the reason is in the record: {calls:?}"
        );
        assert_eq!(calls[2], "state CLM-11 In Progress");
        assert_eq!(calls[3], "label CLM-12 S-deploy-failed");
        assert!(
            calls
                .iter()
                .all(|c| !c.starts_with("worktree") && !c.starts_with("unlabel")),
            "{calls:?}"
        );
        assert_eq!(w.store.deploy_actions()[0].action, "handed_back");
        // The record the pass wrote reads back as a deploy hand-back.
        let record = kiln_core::record::parse_record(&Comment {
            id: "c".into(),
            author: "u1".into(),
            created_at: 1,
            body: calls[1]["post CLM-11 ".len()..].to_string(),
        });
        assert!(
            matches!(record.map(|r| r.kind), Some(kiln_core::record::RecordKind::HandedBack { station }) if station == "deploy")
        );
    }

    #[test]
    fn apply_without_a_store_refuses_before_any_write() {
        let w = batch_world(deployed_run());
        let report = deploy_once(
            &w.reads(),
            &Writes {
                store: None,
                ..w.writes()
            },
            false,
            NOW,
        );
        assert!(!report.plan.actions.is_empty());
        assert_eq!(
            report.failures,
            ["no store to record the actions in".to_string()]
        );
        assert!(w.calls().is_empty(), "{:?}", w.calls());
        assert!(w.store.deploy_actions().is_empty());
    }

    #[test]
    fn a_pending_deploy_acts_on_nothing() {
        let w = batch_world(run(RunStatus::InProgress, vec![]));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(
            report.plan.actions,
            [Action::Wait {
                merge_sha: SHA.into(),
                why: format!("running, {RUN}")
            }]
        );
        assert!(w.calls().is_empty());
        assert!(w.store.deploy_actions().is_empty());
    }

    #[test]
    fn an_unreachable_site_is_a_read_error_and_plans_no_action() {
        let mut w = batch_world(deployed_run());
        w.site = FakeSite(Err(SourceError::Transport("timed out".into())));
        let plan = w.plan();
        assert!(plan.actions.is_empty(), "{plan:?}");
        assert_eq!(plan.errors.len(), 1);
        assert!(
            plan.errors[0].contains(SHA) && plan.errors[0].contains("timed out"),
            "{plan:?}"
        );
    }

    #[test]
    fn an_old_merged_record_with_a_new_open_pr_on_the_branch_is_not_watched() {
        struct OpenPr;
        impl PrSource for OpenPr {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Ok(BranchPrs {
                    pr: Some(PrFacts {
                        number: 99,
                        open: true,
                        head: "h".into(),
                    }),
                    merged: true,
                })
            }
        }
        // No `deployed` record: the earlier merge was never closed out, and the branch has rework.
        let w = World::new(
            vec![merged_issue(11, SHA)],
            FakeDeploys::batch(facts(deployed_run())),
        );
        let reads = Reads {
            prs: &OpenPr,
            ..w.reads()
        };
        assert_eq!(plan_pass(&reads, NOW), Plan::default());
        assert!(
            w.deploys.calls.borrow().is_empty(),
            "nothing is read for it"
        );
    }

    fn unreachable() -> FakeSite {
        FakeSite(Err(SourceError::Transport("connection refused".into())))
    }

    fn assert_handed_back(plan: &Plan) {
        assert!(plan.errors.is_empty(), "{plan:?}");
        let [
            Action::HandBack {
                identifier, body, ..
            },
            ..,
        ] = plan.actions.as_slice()
        else {
            panic!("{plan:?}")
        };
        assert_eq!(identifier, "CLM-11");
        assert!(
            body.starts_with("**Factory \u{b7} handed back** (deploy)\nFAILED: "),
            "{body}"
        );
        assert!(
            body.contains("> ") && body.contains("connection refused"),
            "{body}"
        );
    }

    #[test]
    fn a_site_that_stays_unreachable_for_120_minutes_after_the_deploy_run_is_a_failed_deploy_handed_back()
     {
        let mut w = batch_world(deployed_run());
        w.site = unreachable();
        let began = deployed_run().created_at;
        // Measured from the run, not the merge: one second short it is still a read error.
        let plan = plan_pass(&w.reads(), began + 7200 - 1);
        assert!(
            plan.actions.is_empty() && plan.errors.len() == 1,
            "{plan:?}"
        );
        let plan = plan_pass(&w.reads(), began + 7200);
        assert_handed_back(&plan);
        assert!(matches!(&plan.actions[0], Action::HandBack { body, .. } if body.contains(RUN)));
    }

    #[test]
    fn after_a_cleared_failure_the_site_gets_120_minutes_from_the_fixs_run() {
        let at = |id: u64, deploy: &str, created_at: i64| RunFacts {
            id,
            url: format!("https://runs/{id}"),
            created_at,
            ..run(
                RunStatus::Completed,
                vec![
                    job("Build for deploy", "success"),
                    job("Deploy to Railway", deploy),
                ],
            )
        };
        let fix_began = MERGED_AT + 5 * 7200;
        let mut f = facts(at(1, "failure", MERGED_AT + 60));
        f.later_deploying = Some(at(3, "success", fix_began));
        let raw = with_comment(
            merged_issue(11, SHA),
            "**Factory \u{b7} handed back** (deploy)\nFAILED: x",
        );
        let mut w = World::new(vec![raw], FakeDeploys::batch(f));
        w.site = unreachable();
        // Long after the merge, but only just after the fix deployed: wait.
        let plan = plan_pass(&w.reads(), fix_began + 600);
        assert!(
            plan.actions.is_empty() && plan.errors.len() == 1,
            "{plan:?}"
        );
        let plan = plan_pass(&w.reads(), fix_began + 7200 - 1);
        assert!(
            plan.actions.is_empty() && plan.errors.len() == 1,
            "{plan:?}"
        );
        assert_handed_back(&plan_pass(&w.reads(), fix_began + 7200));
    }

    #[test]
    fn an_issue_with_a_deployed_record_and_a_new_open_pr_is_not_finished() {
        struct OpenPr;
        impl PrSource for OpenPr {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Ok(BranchPrs {
                    pr: Some(PrFacts {
                        number: 99,
                        open: true,
                        head: "h".into(),
                    }),
                    merged: true,
                })
            }
        }
        let raw = with_comment(
            merged_issue(11, SHA),
            &format!("**Factory \u{b7} deployed** {RUN}"),
        );
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let reads = Reads {
            prs: &OpenPr,
            ..w.reads()
        };
        assert_eq!(plan_pass(&reads, NOW), Plan::default());
    }

    #[test]
    fn every_deployed_body_reads_back_as_a_trusted_deployed_record_so_no_second_one_is_posted() {
        let bodies = [
            deployed_body(&Deployed::Deployed {
                url: RUN.into(),
                note: None,
            }),
            deployed_body(&Deployed::Deployed {
                url: RUN.into(),
                note: Some(
                    "deployed with the run https://runs/3 (own run https://runs/1: x)".into(),
                ),
            }),
            deployed_body(&Deployed::NothingToDeploy {
                url: "https://commit/abc".into(),
            }),
        ];
        let trust = Trust::new(["u1".to_string()]);
        for body in bodies {
            let comment = Comment {
                id: "c".into(),
                author: "u1".into(),
                created_at: 1,
                body: body.clone(),
            };
            let record = kiln_core::record::parse_record(&comment)
                .unwrap_or_else(|| panic!("not a record: {body}"));
            assert!(
                matches!(record.kind, RecordKind::Deployed { .. }),
                "{body}: {record:?}"
            );
            assert!(trust.counts(&record), "{body}");
            // Through `see`, the issue is finished, never watched (and so never posted again).
            let w = World::new(
                vec![with_comment(merged_issue(11, SHA), &body)],
                FakeDeploys::batch(facts(deployed_run())),
            );
            let plan = w.plan();
            assert!(
                matches!(plan.actions.as_slice(), [Action::Finish { .. }]),
                "{body}: {plan:?}"
            );
        }
    }

    #[test]
    fn a_site_failure_is_a_failed_deploy_with_the_answer_quoted() {
        let mut w = batch_world(deployed_run());
        w.site = FakeSite(Ok((500, 401, String::new())));
        let plan = w.plan();
        let [
            Action::HandBack {
                identifier, body, ..
            },
            Action::HandBack { .. },
        ] = plan.actions.as_slice()
        else {
            panic!("{plan:?}")
        };
        assert_eq!(identifier, "CLM-11");
        assert!(body.starts_with("**Factory \u{b7} handed back** (deploy)\n"));
        assert!(body.contains("> site /: 500"), "{body}");
        assert!(body.contains(RUN));
    }

    #[test]
    fn an_issue_with_a_deployed_record_but_still_open_is_finished_without_a_second_record() {
        let raw = with_comment(
            merged_issue(11, SHA),
            &format!("**Factory \u{b7} deployed** {RUN}"),
        );
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(
            report.plan.actions,
            [Action::Finish {
                identifier: "CLM-11".into(),
                branch: "factory/clm-11".into(),
                merge_sha: SHA.into()
            }]
        );
        assert_eq!(
            w.calls(),
            [
                "state CLM-11 Done",
                "unlabel CLM-11 S-feasible",
                "worktree CLM-11 factory/clm-11"
            ]
        );
        assert!(
            w.deploys.calls.borrow().is_empty(),
            "nothing is watched again"
        );
        assert_eq!(w.store.deploy_actions()[0].action, "finished");
    }

    #[test]
    fn an_issue_already_closed_with_a_deployed_record_is_left_alone() {
        let mut raw = with_comment(
            merged_issue(11, SHA),
            &format!("**Factory \u{b7} deployed** {RUN}"),
        );
        raw.state = "Done".into();
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(report.plan, Plan::default());
        assert!(w.calls().is_empty());
    }

    #[test]
    fn a_deployed_record_from_a_stranger_does_not_finish_or_close_the_watch() {
        let mut raw = merged_issue(11, SHA);
        raw.comments.push(Comment {
            id: "s".into(),
            author: "stranger".into(),
            created_at: 5,
            body: format!("**Factory \u{b7} deployed** {RUN}"),
        });
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let plan = w.plan();
        let [Action::PostDeployed { identifier, .. }] = plan.actions.as_slice() else {
            panic!()
        };
        assert_eq!(identifier, "CLM-11");
    }

    #[test]
    fn a_failing_read_takes_no_issue_that_pass() {
        // Issue 11 is known only by its PR record; the batch list cannot be read.
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged.insert(
            11,
            MergedPr {
                sha: SHA.into(),
                merged_at: MERGED_AT,
            },
        );
        deploys.batches = Err(SourceError::Command("gh pr list failed".into()));
        let w = World::new(vec![pr_issue(11)], deploys);
        let plan = w.plan();
        assert!(plan.actions.is_empty(), "{plan:?}");
        assert_eq!(plan.errors.len(), 1);
        assert!(
            plan.errors[0].contains("batch") && plan.errors[0].contains("gh pr list failed"),
            "{plan:?}"
        );
        assert!(
            !w.deploys
                .calls
                .borrow()
                .iter()
                .any(|c| c.starts_with("merge_facts"))
        );
    }

    #[test]
    fn a_failing_batch_read_still_takes_an_issue_with_a_merged_record_by_its_record_time() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.batches = Err(SourceError::Command("gh pr list failed".into()));
        deploys.merged.insert(
            12,
            MergedPr {
                sha: SHA.into(),
                merged_at: MERGED_AT,
            },
        );
        let w = World::new(vec![merged_issue(11, SHA), pr_issue(12)], deploys);
        let plan = w.plan();
        assert_eq!(plan.actions.len(), 1, "{plan:?}");
        assert_eq!(plan.errors.len(), 1);
        // The merge time is the record's (seconds), never a PR read that may name the wrong PR.
        assert!(
            w.deploys
                .calls
                .borrow()
                .contains(&format!("merge_facts 11 {SHA} {}", MERGED_AT + 10))
        );
    }

    #[test]
    fn a_failing_pr_read_leaves_only_that_issue_for_the_next_pass() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged_error = Some(12);
        let w = World::new(vec![merged_issue(11, SHA), pr_issue(12)], deploys);
        let plan = w.plan();
        assert_eq!(plan.actions.len(), 1, "{plan:?}");
        assert!(plan.errors[0].starts_with("CLM-12: "), "{plan:?}");
    }

    #[test]
    fn an_issue_merged_on_its_own_is_taken_by_its_pr_record_and_its_own_pr_is_the_group() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged.insert(
            13,
            MergedPr {
                sha: SHA.into(),
                merged_at: MERGED_AT,
            },
        );
        let w = World::new(vec![pr_issue(13)], deploys);
        let plan = w.plan();
        let [
            Action::PostDeployed {
                identifier,
                merge_sha,
                ..
            },
        ] = plan.actions.as_slice()
        else {
            panic!()
        };
        assert_eq!((identifier.as_str(), merge_sha.as_str()), ("CLM-13", SHA));
        assert!(
            w.deploys
                .calls
                .borrow()
                .contains(&format!("merge_facts 13 {SHA} {MERGED_AT}"))
        );
    }

    #[test]
    fn a_pr_listed_in_a_batch_without_its_merged_record_is_left_to_the_merge_loop() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged.insert(
            11,
            MergedPr {
                sha: SHA.into(),
                merged_at: MERGED_AT,
            },
        );
        let w = World::new(vec![pr_issue(11)], deploys);
        assert_eq!(w.plan(), Plan::default());
    }

    #[test]
    fn a_pr_that_is_not_merged_is_not_this_loops() {
        let w = World::new(
            vec![pr_issue(13)],
            FakeDeploys::batch(facts(deployed_run())),
        );
        assert_eq!(w.plan(), Plan::default());
    }

    #[test]
    fn a_group_with_a_deploy_failed_issue_waits_and_reads_nothing_more() {
        let mut labelled = merged_issue(12, SHA);
        labelled.labels.push("S-deploy-failed".into());
        let w = World::new(
            vec![merged_issue(11, SHA), labelled],
            FakeDeploys::batch(facts(deployed_run())),
        );
        let plan = w.plan();
        let [Action::Wait { merge_sha, why }] = plan.actions.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(merge_sha, SHA);
        assert!(why.contains("S-deploy-failed"), "{why}");
        assert!(plan.errors.is_empty());
        assert!(
            !w.deploys
                .calls
                .borrow()
                .iter()
                .any(|c| c.starts_with("merge_facts"))
        );
        // Visible, but it writes nothing.
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(w.calls().is_empty() && w.store.deploy_actions().is_empty());
    }

    #[test]
    fn a_group_whose_every_issue_waits_on_a_label_is_a_visible_wait() {
        let mut waiting = merged_issue(11, SHA);
        waiting.labels.push("S-needs-review".into());
        let w = World::new(vec![waiting], FakeDeploys::batch(facts(deployed_run())));
        let plan = w.plan();
        let [Action::Wait { merge_sha, why }] = plan.actions.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(merge_sha, SHA);
        assert!(why.contains("S-needs-review"), "{why}");
    }

    #[test]
    fn a_waiting_label_does_not_hold_back_its_group_but_is_recorded_too() {
        let mut waiting = merged_issue(12, SHA);
        waiting.labels.push("S-needs-review".into());
        let w = World::new(
            vec![merged_issue(11, SHA), waiting],
            FakeDeploys::batch(facts(deployed_run())),
        );
        assert_eq!(w.plan().actions.len(), 2);
    }

    #[test]
    fn a_handed_back_deploy_record_makes_the_group_a_cleared_failure() {
        let at = |id: u64, deploy: &str| RunFacts {
            id,
            url: format!("https://runs/{id}"),
            ..run(
                RunStatus::Completed,
                vec![
                    job("Build for deploy", "success"),
                    job("Deploy to Railway", deploy),
                ],
            )
        };
        let facts_with = || {
            let mut f = facts(at(1, "failure"));
            f.later_deploying = Some(at(3, "success"));
            f
        };
        // With the hand-back record the person's fix, run 3, carries the merge.
        let raw = with_comment(
            merged_issue(11, SHA),
            "**Factory \u{b7} handed back** (deploy)\nFAILED: x",
        );
        let w = World::new(vec![raw], FakeDeploys::batch(facts_with()));
        let plan = w.plan();
        let [Action::PostDeployed { body, .. }] = plan.actions.as_slice() else {
            panic!("{plan:?}")
        };
        assert!(
            body.starts_with("**Factory \u{b7} deployed** https://runs/3\n"),
            "{body}"
        );
        assert!(body.contains("own run https://runs/1"), "{body}");
        // Without it the own run's failure stands and is handed back.
        let w = World::new(
            vec![merged_issue(11, SHA)],
            FakeDeploys::batch(facts_with()),
        );
        let plan = w.plan();
        let [Action::HandBack { body, .. }] = plan.actions.as_slice() else {
            panic!("{plan:?}")
        };
        assert!(
            body.contains("Deploy to Railway: failure, https://runs/1"),
            "{body}"
        );
    }

    #[test]
    fn dry_run_returns_the_actions_and_writes_nothing() {
        let w = batch_world(deployed_run());
        let report = deploy_once(&w.reads(), &w.writes(), true, NOW);
        assert_eq!(report.plan.actions.len(), 2);
        assert!(report.failures.is_empty());
        assert!(w.calls().is_empty());
        assert!(w.store.deploy_actions().is_empty());
    }

    #[test]
    fn a_failing_step_stops_that_issue_only_and_is_reported_and_stored() {
        let mut w = batch_world(deployed_run());
        w.recorder.fail = Some("state CLM-11".into());
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert!(
            report.failures[0].starts_with("CLM-11: ") && report.failures[0].contains("refused"),
            "{report:?}"
        );
        let calls = w.calls();
        assert!(calls.contains(&"state CLM-11 Done".to_string()));
        assert!(
            !calls
                .iter()
                .any(|c| c == "unlabel CLM-11 S-feasible" || c.starts_with("worktree CLM-11")),
            "{calls:?}"
        );
        assert!(
            calls.contains(&"worktree CLM-12 factory/clm-12".to_string()),
            "the other issue goes on"
        );
        let rows = w.store.deploy_actions();
        assert!(
            rows[0].detail.contains("failed") && rows[0].detail.contains("moved to Done"),
            "{rows:?}"
        );
    }

    #[test]
    fn a_failing_merge_facts_read_is_an_error_and_the_group_waits() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.facts.clear();
        let w = World::new(vec![merged_issue(11, SHA)], deploys);
        let plan = w.plan();
        assert!(plan.actions.is_empty());
        assert!(plan.errors[0].contains(SHA), "{plan:?}");
    }

    #[test]
    fn a_planning_pass_only_reads() {
        let w = batch_world(deployed_run());
        w.plan();
        assert!(w.calls().is_empty());
    }
}
