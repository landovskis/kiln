//! One pass of the deploy loop (`factory-deploy`, sections 1 to 3): plan what
//! the merged issues need, then apply it. Planning reads only; applying
//! writes to Linear, to git and to Kiln's own store.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::deploy::rules::{Candidate, DeployVerdict, Deployed, Group, MergeFacts, judge, judged_at, partition};
use kiln_core::facts::{IssueKey, RawIssue};
use kiln_core::record::{Record, RecordKind};
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::deploy::github::{DeployReads, GitDiff, MergedPr};
use crate::deploy::site::{self, SiteFailure, SiteProbe};
use crate::deploy::tasks;
use crate::git::github::GhRunner;
use crate::linear::projects::Projects;
use crate::linear::write::{IssueCreator, IssueWriter};
use crate::sandbox::db::WorkItemDatabases;
use crate::shared::source::{BranchPrs, IssueReader, IssueSource, PrSource, SourceError, to_facts};
use crate::store::{DeployAction, Store};

/// The deploy-side reads, behind one trait so tests need no GitHub.
pub trait DeployReader {
    /// The PR's merge commit and merge time; `None` unless it is `MERGED`.
    fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError>;
    /// PR number to the integration PR that merged it.
    fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError>;
    fn merge_facts(&self, pr: u64, merge_sha: &str, merged_at: i64, after_cleared_failure: bool) -> Result<MergeFacts, SourceError>;
}

impl<R: GhRunner, G: GitDiff> DeployReader for DeployReads<R, G> {
    fn merged_pr(&self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
        DeployReads::merged_pr(self, pr)
    }
    fn batches(&self) -> Result<BTreeMap<u64, u64>, SourceError> {
        DeployReads::batches(self)
    }
    fn merge_facts(&self, pr: u64, merge_sha: &str, merged_at: i64, after_cleared_failure: bool) -> Result<MergeFacts, SourceError> {
        DeployReads::merge_facts(self, pr, merge_sha, merged_at, after_cleared_failure)
    }
}

/// Removes a finished issue's worktree and local branch.
pub trait Worktrees {
    fn remove(&self, identifier: &str, branch: &str) -> Result<(), SourceError>;
}

/// The real worktrees, removed from the main checkout; with them, the work item's databases and role, through
/// `databases` (the shared Postgres's administrator) when the sandboxes are configured.
pub struct LocalWorktrees<'a> {
    pub main_checkout: PathBuf,
    pub worktrees: PathBuf,
    pub databases: Option<&'a dyn WorkItemDatabases>,
}

impl Worktrees for LocalWorktrees<'_> {
    fn remove(&self, identifier: &str, branch: &str) -> Result<(), SourceError> {
        crate::deploy::cleanup::remove_worktree(&self.main_checkout, &self.worktrees, identifier, branch, self.databases)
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
    /// File one Urgent work item for a batch whose deploy failed, relate it to `batch` and record it on each of them. `title`
    /// is fixed by the whole batch, so the item is found again by it; `reasons` is what failed.
    FileFix {
        batch: Vec<String>,
        merge_sha: String,
        title: String,
        project_id: String,
        reasons: String,
        existing: Option<String>,
    },
    /// Close a work item whose batch's fix is Done in the tracker: clear its failure, record on it the deploy of the fix
    /// (`url` is the run the fix's own `deployed` record names) and close it as a deployed one.
    CloseWithFix {
        identifier: String,
        branch: String,
        merge_sha: String,
        fix: String,
        url: String,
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
    /// Reads one work item, for the state of a deploy's fix.
    pub reader: &'a dyn IssueReader,
    pub prs: &'a dyn PrSource,
    pub deploys: &'a dyn DeployReader,
    pub site: &'a dyn SiteProbe,
}

pub struct Writes<'a> {
    pub issues: &'a dyn IssueWriter,
    /// Files the fix of a failed deploy.
    pub creator: &'a dyn IssueCreator,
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
    project_id: Option<String>,
    /// The fix the issue's trusted `deploy-fix` record names (the newest).
    deploy_fix: Option<String>,
    /// What its newest trusted deploy hand-back says failed (the record's text after its header), and when it was posted,
    /// in seconds.
    failure: Option<(String, i64)>,
    state: String,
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
    tail.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
}

fn see(raw: &RawIssue, cfg: &Config, trust: &Trust, prs: &dyn PrSource) -> Result<Seeing, SourceError> {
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
    // A deploy, a deploy hand-back and the fix filed for it belong to the merge they followed: ones before the newest `merged`
    // record are of an earlier merge of the issue (rework), and say nothing of this one.
    let current = crate::merge::plan::of_newest_merge(&facts.records, trust);
    let deployed = current.iter().any(|r| matches!(r.kind, RecordKind::Deployed { .. }));
    let handed_back_deploy = current.iter().any(|r| matches!(&r.kind, RecordKind::HandedBack { station } if station == "deploy"));
    let deploy_fix = current
        .iter()
        .filter_map(|r| match &r.kind {
            RecordKind::DeployFix { fix } => Some((fix.as_str(), r.created_at)),
            _ => None,
        })
        .max_by_key(|found| found.1)
        .map(|found| found.0.to_string());
    let failure = current
        .iter()
        .filter(|r| matches!(&r.kind, RecordKind::HandedBack { station } if station == "deploy"))
        .max_by_key(|r| r.created_at)
        .and_then(|r| raw.comments.iter().find(|c| c.id == r.comment_id).map(|c| (c, r.created_at)))
        .map(|(c, at)| (c.body.lines().skip(1).collect::<Vec<_>>().join("\n"), at / 1000));
    let waiting = raw.labels.iter().any(|l| cfg.place.wait_labels.contains(l));
    let is_merged = merged || merged_record.is_some();

    let seen = Seen {
        key: raw.key.clone(),
        branch: raw.branch.clone(),
        labels: raw.labels.clone(),
        merged_record: merged_record.map(|(_, sha, at)| (sha.to_string(), at / 1000)),
        own_pr: merged_record.and_then(|m| pr_number(m.0)).or_else(|| pr_url.and_then(pr_number)).or(branch_pr),
        handed_back_deploy,
        project_id: raw.project_id.clone(),
        deploy_fix,
        failure,
        state: raw.state.clone(),
    };
    Ok(match (deployed, is_merged) {
        // A new open PR on the branch is rework: its issue is not closed out.
        (true, true) if !waiting && !open_pr && !cfg.place.closed.contains(&raw.state) => Seeing::Finish(seen),
        // The same new open PR: rework, whose old merge is not this loop's to judge.
        (false, true) if !open_pr => Seeing::Watch(seen),
        _ => Seeing::Skip,
    })
}

/// A closed issue is read for this long after its last update: Linear may close
/// it when its PR merges, and it waits for its deploy.
const DONE_WINDOW_SECS: i64 = 7 * 86_400;

const HANDED_BACK: &str = "**Factory \u{b7} handed back** (deploy)";
/// The record on a failed deploy's work items that names its fix.
const DEPLOY_FIX: &str = "**Factory \u{b7} deploy-fix**";

/// Whether a failed deploy gets a fix work item, from `[deploy] file_fix` (on unless it says false). Off, a failed deploy is
/// handed back and held, and nothing is filed, waited for or closed by a fix.
fn files_fixes(cfg: &Config) -> bool {
    !cfg.deploy().is_ok_and(|d| !d.file_fix)
}

/// How long after a merge its deploy may take, from `[deploy] timeout_minutes` (the default when the section is unusable).
fn window_seconds(cfg: &Config) -> i64 {
    let minutes = cfg.deploy().map_or(crate::config::DEFAULT_DEPLOY_TIMEOUT_MINUTES, |d| d.timeout_minutes);
    i64::from(minutes) * 60
}

/// PR reads of one pass, each made once.
struct PrReads<'a> {
    deploys: &'a dyn DeployReader,
    seen: HashMap<u64, Result<Option<MergedPr>, SourceError>>,
}

impl PrReads<'_> {
    fn merged(&mut self, pr: u64) -> Result<Option<MergedPr>, SourceError> {
        self.seen.entry(pr).or_insert_with(|| self.deploys.merged_pr(pr)).clone()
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
        let raws = match r.issues.work_items_for_team(team, &states, &cfg.done_state, now - DONE_WINDOW_SECS) {
            Ok(raws) => raws,
            Err(e) => {
                plan.errors.push(format!("{team}: {e}"));
                continue;
            }
        };
        for raw in raws.iter().filter(|raw| routes.route(raw.project_id.as_deref()).is_some() && crate::linear::plan_routing::takes(cfg, raw)) {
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
        plan.actions.push(Action::Finish { identifier: seen.key.identifier, branch: seen.branch, merge_sha });
    }

    // 2. Their PRs: the sha of each issue the merge loop has not recorded.
    let mut prs = PrReads { deploys: r.deploys, seen: HashMap::new() };
    let mut ready: Vec<(Seen, String)> = Vec::new();
    for seen in watch {
        if let Some((sha, _)) = &seen.merged_record {
            let sha = sha.clone();
            ready.push((seen, sha));
            continue;
        }
        let Some(pr) = seen.own_pr else {
            plan.errors.push(format!("{}: no PR is known to read", seen.key.identifier));
            continue;
        };
        match prs.merged(pr) {
            Ok(Some(merged)) => ready.push((seen, merged.sha)),
            // Not merged: not this loop's.
            Ok(None) => {}
            Err(e) => plan.errors.push(format!("{}: {e}", seen.key.identifier)),
        }
    }
    // A work item whose batch's fix is Done is closed by it, whatever else is known of its deploy.
    let mut fixes: HashMap<String, FixState> = HashMap::new();
    ready.retain(|(seen, sha)| match close_with_fix(r, &trust, seen, sha, &mut fixes) {
        Closing::Close(action) => {
            plan.actions.push(action);
            false
        }
        Closing::Note(note) => {
            plan.errors.push(note);
            true
        }
        Closing::Not => true,
    });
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
            plan.errors.push(format!("{}: no PR is known", seen.key.identifier));
            continue;
        };
        let batch_pr = batches.as_ref().and_then(|b| b.get(&pr).copied());
        // A PR a batch lists is the merge loop's until it posts its `merged` record.
        if !by_record && (batches.is_none() || batch_pr.is_some()) {
            continue;
        }
        candidates.push(Candidate { key: seen.key.clone(), labels: seen.labels.clone(), merge_sha, pr, batch_pr, handed_back_deploy: seen.handed_back_deploy });
        members.insert(seen.key.clone(), seen);
    }

    // 4. Judge each group, once.
    let window_secs = window_seconds(cfg);
    let (watched, held) = partition(&candidates, &cfg.deploy_failed_label, &cfg.place.wait_labels);
    // Held groups are named in the plan (a dry run shows them) and written nowhere.
    plan.actions.extend(held.into_iter().map(|h| Action::Wait { merge_sha: h.merge_sha, why: h.why }));
    if files_fixes(cfg) {
        plan_failed_batches(&cfg.deploy_failed_label, &candidates, &members, &mut plan, now);
    }
    for group in watched {
        let issues: Vec<&Seen> = group.issues.iter().filter_map(|k| members.get(k)).collect();
        let merged_at = match group_merged_at(&group, &issues, batches.is_some(), &mut prs) {
            Ok(at) => at,
            Err(e) => {
                plan.errors.push(format!("{}: {e}", group.merge_sha));
                continue;
            }
        };
        let facts = match r.deploys.merge_facts(group.pr, &group.merge_sha, merged_at, group.after_cleared_failure) {
            Ok(facts) => facts,
            Err(e) => {
                plan.errors.push(format!("{}: {e}", group.merge_sha));
                continue;
            }
        };
        let verdict = match judge(&facts, now, window_secs) {
            DeployVerdict::Pending(why) => {
                plan.actions.push(Action::Wait { merge_sha: group.merge_sha.clone(), why });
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
                    Err(SiteFailure::Unreachable(why)) if now >= judged_at(&facts) + window_secs => Some(format!("no answer: {why}")),
                    Err(SiteFailure::Unreachable(why)) => {
                        plan.errors.push(format!("{}: the live site could not be reached ({why})", group.merge_sha));
                        continue;
                    }
                };
                match answer {
                    None => Ok(deployed),
                    Some(answer) => {
                        let quoted: Vec<String> = answer.lines().map(|l| format!("> {l}")).collect();
                        Err(format!("FAILED: the live site did not answer as it should after the deploy ({url}):\n{}", quoted.join("\n")))
                    }
                }
            }
        };
        // A failure a person cleared, while the fix filed for it is still open, is the fix's to answer: it is not handed back or
        // filed for again, and the pass waits for the fix to deploy (which posts `deployed`) or to be Done (which closes the batch).
        if verdict.is_err()
            && group.after_cleared_failure
            && let Some(why) = open_fix_of(r, &trust, &issues, &mut fixes)
        {
            plan.actions.push(Action::Wait { merge_sha: group.merge_sha.clone(), why });
            continue;
        }
        let fix = match &verdict {
            Err(reasons) if files_fixes(cfg) => file_fix_for(&issues, &issues, &group.merge_sha, reasons),
            _ => None,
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
                Err(reasons) => Action::HandBack { identifier, merge_sha, body: format!("{HANDED_BACK}\n{reasons}") },
            });
        }
        // After the hand-backs: the fix is filed for the batch once they are made.
        plan.actions.extend(fix);
    }
    plan
}

/// How the tracker has a deploy's fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FixState {
    /// Done, with the run its own trusted `deployed` record names, if it has one.
    Done(Option<String>),
    /// Closed, but not done: Canceled, Duplicate.
    Closed(String),
    /// Still going through the line.
    Open,
    /// There is no such work item.
    Missing(String),
    Unreadable(String),
}

pub(crate) fn fix_state(cfg: &Config, trust: &Trust, reader: &dyn IssueReader, fix: &str) -> FixState {
    match reader.work_item(fix) {
        Ok(item) if item.state == cfg.done_state => {
            let deployed = item
                .comments
                .iter()
                .filter_map(kiln_core::record::parse_record)
                .filter(|r| trust.counts(r))
                .filter_map(|r| match r.kind {
                    RecordKind::Deployed { url } => Some((url, r.created_at)),
                    _ => None,
                })
                .max_by_key(|found| found.1);
            FixState::Done(deployed.map(|found| found.0))
        }
        Ok(item) if cfg.place.closed.contains(&item.state) || matches!(item.state.as_str(), "Canceled" | "Cancelled") => FixState::Closed(item.state),
        Ok(item) if item.state.is_empty() => FixState::Unreadable("its answer names no state".to_string()),
        Ok(_) => FixState::Open,
        Err(SourceError::NotFound(why)) => FixState::Missing(why),
        Err(SourceError::Malformed(why)) if why.contains("not found") => FixState::Missing(why),
        Err(e) => FixState::Unreadable(e.to_string()),
    }
}

/// What a work item's fix decides.
enum Closing {
    Close(Action),
    /// Why it is left for a person, or waits.
    Note(String),
    Not,
}

/// An open work item with a failed deploy's fix recorded: closed when the fix is Done and has been deployed, left for a
/// person when it was Canceled, is missing or is done with no deploy to record, and waiting while it is open or unreadable.
/// A closed work item is never acted on again.
fn close_with_fix(r: &Reads, trust: &Trust, seen: &Seen, merge_sha: &str, fixes: &mut HashMap<String, FixState>) -> Closing {
    let cfg = r.cfg;
    let Some(fix) = seen.deploy_fix.as_ref().filter(|_| files_fixes(cfg) && seen.handed_back_deploy && !cfg.place.closed.contains(&seen.state)) else {
        return Closing::Not;
    };
    let id = &seen.key.identifier;
    match fixes.entry(fix.clone()).or_insert_with(|| fix_state(cfg, trust, r.reader, fix)) {
        FixState::Done(Some(url)) => Closing::Close(Action::CloseWithFix {
            identifier: id.clone(),
            branch: seen.branch.clone(),
            merge_sha: merge_sha.to_string(),
            fix: fix.clone(),
            url: url.clone(),
        }),
        FixState::Done(None) => Closing::Note(format!("{id}: the fix {fix} is Done but has no deployed record of its own: the batch is left for a person")),
        FixState::Open => Closing::Not,
        FixState::Closed(state) => Closing::Note(format!("{id}: the fix {fix} is {state}, not Done: the batch is left for a person")),
        FixState::Missing(why) => Closing::Note(format!("{id}: the fix {fix} was not found ({why}): the batch is left for a person")),
        FixState::Unreadable(why) => Closing::Note(format!("{id}: the fix {fix} could not be read ({why}): the batch waits for the next pass")),
    }
}

/// Why a group waits for its fix, when every issue records one and each is still open or cannot be read just now (a read that
/// failed is no reason to hand a cleared batch back again).
fn open_fix_of(r: &Reads, trust: &Trust, issues: &[&Seen], fixes: &mut HashMap<String, FixState>) -> Option<String> {
    if !files_fixes(r.cfg) {
        return None;
    }
    let first = issues.first()?.deploy_fix.clone()?;
    let mut unreadable = false;
    for issue in issues {
        let fix = issue.deploy_fix.as_ref()?;
        match fixes.entry(fix.clone()).or_insert_with(|| fix_state(r.cfg, trust, r.reader, fix)) {
            FixState::Open => {}
            FixState::Unreadable(_) => unreadable = true,
            _ => return None,
        }
    }
    Some(if unreadable { format!("cleared; the fix {first} could not be read; waiting") } else { format!("cleared; waiting for the fix {first}") })
}

/// The title of a batch's fix: its merge commit and its first work item, so the same batch is always found by it.
fn fix_title(merge_sha: &str, batch: &[&str]) -> String {
    let short: String = merge_sha.chars().take(8).collect();
    let first = batch.iter().min().copied().unwrap_or_default();
    format!("Fix the failed deploy of {short} ({first} and its batch)")
}

/// The fix to file for the `eligible` issues of the `group` of a merge whose deploy failed, if any of them lacks the record of
/// one. The batch is the issues that lack it; the title is fixed by the whole group, whichever of it is eligible, and the fix
/// a work item of the group already records is the one the rest are related to.
fn file_fix_for(group: &[&Seen], eligible: &[&Seen], merge_sha: &str, reasons: &str) -> Option<Action> {
    let lacking: Vec<&Seen> = eligible.iter().copied().filter(|i| i.deploy_fix.is_none()).collect();
    let first = lacking.first()?;
    let all: Vec<&str> = group.iter().map(|i| i.key.identifier.as_str()).collect();
    Some(Action::FileFix {
        batch: lacking.iter().map(|i| i.key.identifier.clone()).collect(),
        merge_sha: merge_sha.to_string(),
        title: fix_title(merge_sha, &all),
        project_id: first.project_id.clone().unwrap_or_default(),
        reasons: reasons.to_string(),
        existing: group.iter().find_map(|i| i.deploy_fix.clone()),
    })
}

/// A deploy hand-back older than this is not retried: the retry is for a pass that stopped minutes after the hand-back,
/// between it and the fix, and not for a failure of before the fix existed.
const FIX_RETRY_SECS: i64 = 86_400;

/// The batches handed back and held by the label whose fix was not filed or not recorded on every issue (a pass that stopped
/// between the hand-back and the fix), when the hand-back is recent.
fn plan_failed_batches(label: &str, candidates: &[Candidate], members: &HashMap<IssueKey, Seen>, plan: &mut Plan, now: i64) {
    let mut shas: Vec<&str> = Vec::new();
    for c in candidates {
        if !shas.contains(&c.merge_sha.as_str()) {
            shas.push(&c.merge_sha);
        }
    }
    for sha in shas {
        let group: Vec<&Seen> = candidates.iter().filter(|c| c.merge_sha == sha).filter_map(|c| members.get(&c.key)).collect();
        // What failed, and so what is held: the issues a recent deploy hand-back labelled.
        let eligible: Vec<&Seen> = group
            .iter()
            .copied()
            .filter(|i| i.handed_back_deploy && i.labels.iter().any(|l| l == label) && i.failure.as_ref().is_some_and(|(_, at)| now - at <= FIX_RETRY_SECS))
            .collect();
        if let Some((reasons, _)) = eligible.iter().find_map(|i| i.failure.as_ref()) {
            plan.actions.extend(file_fix_for(&group, &eligible, sha, reasons));
        }
    }
}

/// When the group's merge happened, in epoch seconds: the PR's `mergedAt` (the
/// integration PR's for a batch), else the earliest `merged` record's time. The
/// PR is not asked when the batch list is unknown, since an issue's own PR may
/// have merged into the integration branch long before the batch.
fn group_merged_at(group: &Group, issues: &[&Seen], batches_known: bool, prs: &mut PrReads) -> Result<i64, SourceError> {
    if batches_known && let Some(merged) = prs.merged(group.pr)? {
        return Ok(merged.merged_at);
    }
    issues.iter().filter_map(|i| i.merged_record.as_ref().map(|(_, at)| *at)).min().ok_or_else(|| SourceError::Malformed("the merge time is not known".into()))
}

fn deployed_body(d: &Deployed) -> String {
    match d {
        Deployed::Deployed { url, note: None } => format!("**Factory \u{b7} deployed** {url}"),
        Deployed::Deployed { url, note: Some(note) } => format!("**Factory \u{b7} deployed** {url}\n{note}"),
        Deployed::NothingToDeploy { url } => {
            format!("**Factory \u{b7} deployed** {url} (nothing to deploy)")
        }
    }
}

/// The item of the run a pass records when it writes nothing.
const PASS_ITEM: &str = "pass";

/// One work item's writes of an action, with what is stored of them.
struct Step<'a> {
    identifier: &'a str,
    merge_sha: &'a str,
    /// The stored action's name.
    kind: &'a str,
    writes: &'a [tasks::Write],
    branch: &'a str,
    body: &'a str,
    filing: Option<tasks::Filing<'a>>,
}

/// Makes the writes of one step and stores the run and the action; failures are added to `failures`, each naming the work
/// item.
fn step(s: Step, cfg: &Config, w: &Writes, store: &Store, now: i64, failures: &mut Vec<String>) {
    step_filing(s, cfg, w, store, now, failures);
}

/// `step`, answering the fix it filed and the work items it could not relate it to.
fn step_filing(s: Step, cfg: &Config, w: &Writes, store: &Store, now: i64, failures: &mut Vec<String>) -> (Option<String>, Vec<String>) {
    let Step { identifier, merge_sha, kind, writes, branch, body, filing } = s;
    let mut cx = tasks::Cx { cfg, w, identifier, branch, body, filing, written: Vec::new() };
    let mut recorded = Ok(());
    let (detail, failure) = tasks::make_writes(writes, &mut cx, |run| recorded = store.record_loop_run(&cfg.repo, "deploy", now, &run.view()).map(drop));
    if let Some(failure) = failure {
        failures.push(format!("{identifier}: {failure}"));
    }
    if let Err(e) = recorded {
        failures.push(format!("{identifier}: the run could not be stored: {e}"));
    }
    let row = DeployAction {
        repo: cfg.repo.clone(),
        identifier: identifier.to_string(),
        merge_sha: merge_sha.to_string(),
        action: kind.to_string(),
        detail,
        at: now,
    };
    if let Err(e) = store.record_deploy_action(&row) {
        failures.push(format!("{identifier}: the action could not be stored: {e}"));
    }
    cx.filing.map_or((None, Vec::new()), |f| (f.fix, f.unrelated))
}

/// The fix's description: the batch and why its deploy failed. The tracker's client redacts it before it is filed.
fn fix_description(merge_sha: &str, batch: &[String], reasons: &str) -> String {
    let items: Vec<String> = batch.iter().map(|id| format!("- {id}")).collect();
    format!(
        "The deploy of `{merge_sha}` failed, and its work items were handed back with the label that holds the merge loop.\n\nWork items:\n{}\n\nWhy it failed:\n{reasons}\n\nMake `main` deploy. When this work item is Done the batch is closed.",
        items.join("\n")
    )
}

/// Applies the actions, each issue's steps in order; a step that fails stops
/// that issue only. Every action is also stored, with its run. A pass that writes
/// nothing (no action, or only waits) records one finished run of its own, item
/// `pass`, so the deploy loop's last run shows it ran. `Err` lists the failures,
/// each naming its issue.
pub fn apply(actions: &[Action], cfg: &Config, w: &Writes, now: i64) -> Result<(), Vec<String>> {
    // Without a store the actions could not be recorded: write nothing.
    let Some(store) = w.store else {
        return Err(vec!["no store to record the actions in".to_string()]);
    };
    let mut failures = Vec::new();
    if actions.iter().all(|a| matches!(a, Action::Wait { .. })) {
        let pass = kiln_core::run::RunView { item: PASS_ITEM, ended: &kiln_core::run::Ended::Finished, tasks: Vec::new() };
        if let Err(e) = store.record_loop_run(&cfg.repo, "deploy", now, &pass) {
            failures.push(format!("the pass's run could not be stored: {e}"));
        }
    }
    for action in actions {
        match action {
            Action::Wait { .. } => {}
            Action::PostDeployed { identifier, branch, merge_sha, body, nothing_to_deploy } => {
                let kind = if *nothing_to_deploy { "nothing_to_deploy" } else { "deployed" };
                step(Step { identifier, merge_sha, kind, writes: tasks::DEPLOYED, branch, body, filing: None }, cfg, w, store, now, &mut failures);
            }
            Action::Finish { identifier, branch, merge_sha } => {
                step(
                    Step { identifier, merge_sha, kind: "finished", writes: tasks::FINISHED, branch, body: "", filing: None },
                    cfg,
                    w,
                    store,
                    now,
                    &mut failures,
                );
            }
            Action::HandBack { identifier, merge_sha, body } => {
                step(
                    Step { identifier, merge_sha, kind: "handed_back", writes: tasks::HANDED_BACK, branch: "", body, filing: None },
                    cfg,
                    w,
                    store,
                    now,
                    &mut failures,
                );
            }
            Action::CloseWithFix { identifier, branch, merge_sha, fix, url } => {
                let body = format!("**Factory \u{b7} deployed** {url} (with the fix {fix})");
                step(
                    Step { identifier, merge_sha, kind: "closed_with_fix", writes: tasks::CLOSED_WITH_FIX, branch, body: &body, filing: None },
                    cfg,
                    w,
                    store,
                    now,
                    &mut failures,
                );
            }
            Action::FileFix { batch, merge_sha, title, project_id, reasons, existing } => {
                let Some(first) = batch.first() else { continue };
                let description = fix_description(merge_sha, batch, reasons);
                let filing =
                    tasks::Filing { batch, title, description: &description, project_id, existing: existing.as_deref(), fix: None, unrelated: Vec::new() };
                let (fix, unrelated) = step_filing(
                    Step { identifier: first, merge_sha, kind: "fix_filed", writes: tasks::FIX_FILED, branch: "", body: "", filing: Some(filing) },
                    cfg,
                    w,
                    store,
                    now,
                    &mut failures,
                );
                let Some(fix) = fix else { continue };
                // The record on a work item says which fix to wait for, and is what stops a second filing: it is posted on every
                // work item the fix is related to, and on the first of the batch if it is related to none.
                let mut recorded: Vec<&String> = batch.iter().filter(|id| !unrelated.contains(id)).collect();
                if recorded.is_empty() {
                    recorded.push(first);
                }
                let record = format!("{DEPLOY_FIX} {fix}");
                for identifier in recorded {
                    step(
                        Step { identifier, merge_sha, kind: "fix_recorded", writes: tasks::FIX_RECORDED, branch: "", body: &record, filing: None },
                        cfg,
                        w,
                        store,
                        now,
                        &mut failures,
                    );
                }
            }
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures) }
}

/// Plans a pass and, unless `dry_run`, applies it. A dry run changes nothing in
/// Linear, the worktrees or the Kiln database; `origin/main` is fetched (its
/// remote-tracking ref is updated).
pub fn deploy_once(r: &Reads, w: &Writes, dry_run: bool, now: i64) -> PassReport {
    let plan = plan_pass(r, now);
    let failures = if dry_run { Vec::new() } else { apply(&plan.actions, r.cfg, w, now).err().unwrap_or_default() };
    PassReport { plan, failures }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::rules::{JobFacts, RunFacts, RunStatus};
    use crate::shared::testutil::{FakeIssues, FakeOthers, config, issue, project};
    use kiln_core::facts::{PrFacts, RawIssue};
    use kiln_core::record::Comment;
    use kiln_core::tracker::{FixFiled, WorkItemRequest};
    use std::cell::RefCell;
    use std::collections::HashMap;

    const MERGED_AT: i64 = 1_000_000;
    const NOW: i64 = MERGED_AT + 600;
    const SHA: &str = "abc123";
    const RUN: &str = "https://runs/1";

    fn comment(id: &str, author: &str, body: &str) -> Comment {
        Comment { id: id.into(), author: author.into(), created_at: (MERGED_AT + 10) * 1000, body: body.into() }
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
        i.comments.push(comment("p", "u1", &format!("**Factory \u{b7} PR** https://github.com/o/r/pull/{n}")));
        i
    }

    fn with_comment(mut i: RawIssue, body: &str) -> RawIssue {
        i.comments.push(comment("x", "u1", body));
        i
    }

    fn job(name: &str, conclusion: &str) -> JobFacts {
        JobFacts { name: name.into(), conclusion: Some(conclusion.into()) }
    }

    fn run(status: RunStatus, jobs: Vec<JobFacts>) -> RunFacts {
        RunFacts { id: 1, url: RUN.into(), status, conclusion: None, created_at: MERGED_AT + 60, jobs }
    }

    fn deployed_run() -> RunFacts {
        run(RunStatus::Completed, vec![job("Build for deploy", "success"), job("Deploy to Railway", "success")])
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
                merged: HashMap::from([(50, MergedPr { sha: SHA.into(), merged_at: MERGED_AT })]),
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
        fn merge_facts(&self, pr: u64, merge_sha: &str, merged_at: i64, after_cleared_failure: bool) -> Result<MergeFacts, SourceError> {
            self.calls.borrow_mut().push(format!("merge_facts {pr} {merge_sha} {merged_at}"));
            self.facts.get(merge_sha).cloned().map(|f| MergeFacts { after_cleared_failure, ..f }).ok_or_else(|| SourceError::Command("no facts".into()))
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
        /// The fixes filed.
        filed: RefCell<Vec<FiledFix>>,
        /// Work items a fix cannot be related to.
        relation_fails: Vec<String>,
    }

    impl Recorder {
        fn note(&self, method: &str, identifier: &str, rest: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("{method} {identifier} {rest}").trim_end().to_string());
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

    /// What the fake tracker holds of a fix filed.
    #[derive(Debug, Clone)]
    struct FiledFix {
        key: String,
        title: String,
        description: String,
        related_to: Vec<String>,
    }

    impl IssueCreator for Recorder {
        fn looks_in(&self, _: &str) -> bool {
            true
        }
        fn create_in_triage(&self, _: &str, _: &str, _: &str, _: &str, _: &str) -> Result<String, SourceError> {
            unreachable!("the deploy loop files no bug")
        }
        fn find_filed(&self, related_to: &str, title: &str) -> Result<Option<String>, SourceError> {
            Ok(self.filed.borrow().iter().find(|f| f.title == title && f.related_to.iter().any(|r| r == related_to)).map(|f| f.key.clone()))
        }
        fn create_work_item(&self, req: &WorkItemRequest) -> Result<FixFiled, SourceError> {
            self.note(
                "create",
                "fix",
                &format!("{} {} priority {} in {} related to {}", req.team, req.project_id, req.priority, req.state, req.related_to.join(",")),
            )?;
            let key = format!("CLM-{}", 100 + self.filed.borrow().len());
            let (related, unrelated): (Vec<_>, Vec<_>) = req.related_to.iter().cloned().partition(|r| !self.relation_fails.contains(r));
            self.filed.borrow_mut().push(FiledFix {
                key: key.clone(),
                title: req.title.to_string(),
                description: req.description.to_string(),
                related_to: related,
            });
            Ok(FixFiled { identifier: key, unrelated: unrelated.into_iter().map(|item| (item, "relation service down".to_string())).collect() })
        }
        fn relate_fix(&self, fix: &str, related_to: &[String]) -> Result<Vec<(String, String)>, SourceError> {
            let mut filed = self.filed.borrow_mut();
            let held = filed.iter_mut().find(|f| f.key == fix).expect("the fix is filed");
            let mut unrelated = Vec::new();
            let missing: Vec<&String> = related_to.iter().filter(|item| !held.related_to.contains(item)).collect();
            for item in missing {
                if self.relation_fails.contains(item) {
                    unrelated.push((item.clone(), "relation service down".to_string()));
                } else {
                    held.related_to.push(item.clone());
                    self.calls.borrow_mut().push(format!("relate {fix} {item}"));
                }
            }
            Ok(unrelated)
        }
    }

    /// Reads a work item by identifier: what the tracker holds of the fixes.
    #[derive(Default)]
    struct FakeReader {
        states: HashMap<String, Result<String, SourceError>>,
        /// The comments of the work items read.
        comments: HashMap<String, Vec<Comment>>,
    }

    impl IssueReader for FakeReader {
        fn creator(&self, id: &str) -> Result<kiln_core::history::Actor, SourceError> {
            Err(SourceError::NotFound(format!("this fake reads no creator ({id})")))
        }
        fn work_item(&self, identifier: &str) -> Result<kiln_core::tracker::WorkItemText, SourceError> {
            match self.states.get(identifier) {
                Some(Ok(state)) => Ok(kiln_core::tracker::WorkItemText {
                    identifier: identifier.into(),
                    title: "fix".into(),
                    state: state.clone(),
                    description: String::new(),
                    labels: vec![],
                    comments: self.comments.get(identifier).cloned().unwrap_or_default(),
                }),
                Some(Err(e)) => Err(e.clone()),
                None => Err(SourceError::Malformed(format!("issue {identifier} was not found"))),
            }
        }
    }

    struct World {
        cfg: Config,
        issues: FakeIssues,
        others: FakeOthers,
        deploys: FakeDeploys,
        site: FakeSite,
        reader: FakeReader,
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
            World { cfg, issues, others, deploys, site: healthy_site(), reader: FakeReader::default(), recorder: Recorder::default(), store, _dir: dir }
        }

        fn reads(&self) -> Reads<'_> {
            Reads { cfg: &self.cfg, issues: &self.issues, reader: &self.reader, prs: &self.others, deploys: &self.deploys, site: &self.site }
        }

        fn writes(&self) -> Writes<'_> {
            Writes { issues: &self.recorder, creator: &self.recorder, worktrees: &self.recorder, store: Some(&self.store) }
        }

        fn plan(&self) -> Plan {
            plan_pass(&self.reads(), NOW)
        }

        fn calls(&self) -> Vec<String> {
            self.recorder.calls.borrow().clone()
        }
    }

    fn batch_world(site_run: RunFacts) -> World {
        World::new(vec![merged_issue(11, SHA), merged_issue(12, SHA)], FakeDeploys::batch(facts(site_run)))
    }

    /// The identifiers the loop of `repo` (in the product `o/r` + `o/site`) acts on, for CLM-11 planned as `plan_11` and
    /// CLM-12 planned as `plan_12` (`None`: an old plan with no `Repo:` line).
    fn routed(repo: &str, products: &[&str], plan_11: &str, plan_12: Option<&str>) -> Vec<String> {
        let plan = |text: &str| with_comment(merged_issue(11, SHA), &crate::shared::testutil::plan_body(text));
        let second = match plan_12 {
            Some(text) => with_comment(merged_issue(12, SHA), &crate::shared::testutil::plan_body(text)),
            None => merged_issue(12, SHA),
        };
        let mut w = World::new(vec![plan(plan_11), second], FakeDeploys::batch(facts(deployed_run())));
        w.cfg.products = vec![crate::shared::testutil::product_of(products)];
        w.cfg.repo = repo.to_string();
        let mut ids: Vec<String> = w
            .plan()
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::PostDeployed { identifier, .. } | Action::HandBack { identifier, .. } | Action::Finish { identifier, .. } => Some(identifier.clone()),
                Action::Wait { .. } | Action::FileFix { .. } | Action::CloseWithFix { .. } => None,
            })
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn merge_and_deploy_follow_the_plan_repo_deploy() {
        let site = "Repo: o/site\n## Change\n";
        assert_eq!(routed("o/r", &["o/r", "o/site"], site, Some("Repo: o/r\n## Change\n")), ["CLM-12"]);
        assert_eq!(routed("o/site", &["o/r", "o/site"], site, Some("Repo: o/r\n## Change\n")), ["CLM-11"]);
    }

    #[test]
    fn old_plan_without_a_line_is_the_primary_in_every_loop_deploy() {
        assert_eq!(routed("o/r", &["o/r", "o/site"], "## Change\n", None), ["CLM-11", "CLM-12"]);
        assert!(routed("o/site", &["o/r", "o/site"], "## Change\n", None).is_empty());
    }

    #[test]
    fn a_plan_naming_a_foreign_repo_is_taken_by_nobody_deploy() {
        // CLM-11 names a repo nobody lists; CLM-12 has no plan and belongs to the primary.
        assert_eq!(routed("o/r", &["o/r", "o/site"], "Repo: x/y\n## Change\n", None), ["CLM-12"]);
        assert_eq!(routed("o/site", &["o/r", "o/site"], "Repo: x/y\n## Change\n", None), Vec::<String>::new());
    }

    #[test]
    fn a_single_repo_product_never_filters_deploy() {
        assert_eq!(routed("o/r", &["o/r"], "Repo: x/y\n## Change\n", None), ["CLM-11", "CLM-12"]);
    }

    #[test]
    fn a_deployed_group_posts_one_record_per_issue_then_closes_removes_the_label_and_the_worktree() {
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
        assert!(w.deploys.calls.borrow().contains(&format!("merge_facts 50 {SHA} {MERGED_AT}")));
        let rows = w.store.deploy_actions();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].repo.as_str(), rows[0].identifier.as_str(), rows[0].merge_sha.as_str(), rows[0].action.as_str(), rows[0].at),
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
        let [Action::PostDeployed { body, .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(body, "**Factory \u{b7} deployed** https://commit/abc (nothing to deploy)");
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(w.store.deploy_actions()[0].action, "nothing_to_deploy");
    }

    #[test]
    fn a_failed_deploy_labels_posts_the_handed_back_record_and_moves_the_issue_to_working() {
        let failed = run(RunStatus::Completed, vec![job("Build for deploy", "success"), job("Deploy to Railway", "failure")]);
        let w = batch_world(failed);
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        let calls = w.calls();
        assert_eq!(calls.len(), 9, "the six writes of the hand-back, then the fix and its two records: {calls:?}");
        assert_eq!(calls[0], "label CLM-11 S-deploy-failed");
        assert!(calls[1].starts_with("post CLM-11 **Factory \u{b7} handed back** (deploy)\n"), "{calls:?}");
        assert!(calls[1].contains("Deploy to Railway: failure"), "the reason is in the record: {calls:?}");
        assert_eq!(calls[2], "state CLM-11 In Progress");
        assert_eq!(calls[3], "label CLM-12 S-deploy-failed");
        assert!(calls.iter().all(|c| !c.starts_with("worktree") && !c.starts_with("unlabel")), "{calls:?}");
        assert_eq!(w.store.deploy_actions()[0].action, "handed_back");
        // The record the pass wrote reads back as a deploy hand-back.
        let record = kiln_core::record::parse_record(&Comment {
            id: "c".into(),
            author: "u1".into(),
            created_at: 1,
            body: calls[1]["post CLM-11 ".len()..].to_string(),
        });
        assert!(matches!(record.map(|r| r.kind), Some(kiln_core::record::RecordKind::HandedBack { station }) if station == "deploy"));
    }

    const FIX: &str = "CLM-100";

    fn failed_run() -> RunFacts {
        run(RunStatus::Completed, vec![job("Build for deploy", "success"), job("Deploy to Railway", "failure")])
    }

    fn deploy_fix_body(fix: &str) -> String {
        format!("**Factory \u{b7} deploy-fix** {fix}")
    }

    /// An issue whose deploy failed: merged, handed back, held by the label, and, if `fix` is given, with its record.
    fn failed_issue(n: u32, fix: Option<&str>) -> RawIssue {
        let mut i = with_comment(merged_issue(n, SHA), "**Factory \u{b7} handed back** (deploy)\nFAILED: Deploy to Railway: failure, https://runs/1");
        i.labels.push("S-deploy-failed".into());
        i.state = "In Progress".into();
        match fix {
            Some(fix) => with_comment(i, &deploy_fix_body(fix)),
            None => i,
        }
    }

    fn with_fix_state(mut w: World, state: Result<&str, SourceError>) -> World {
        w.reader.states.insert(FIX.into(), state.map(str::to_string));
        w
    }

    const FIX_RUN: &str = "https://runs/9";

    /// The fix is Done and its own deploy was recorded, by Kiln, as the line does.
    fn with_done_fix(w: World) -> World {
        let mut w = with_fix_state(w, Ok("Done"));
        w.reader.comments.insert(FIX.into(), vec![comment("fd", "u1", &format!("**Factory \u{b7} deployed** {FIX_RUN}"))]);
        w
    }

    /// What Linear would hold after the writes the recorder saw, so that the next pass reads them; the recorder is cleared.
    fn replay(w: &mut World) {
        let calls = std::mem::take(&mut *w.recorder.calls.borrow_mut());
        let Ok(raws) = w.issues.by_team.get_mut("Cityloom").unwrap() else { panic!() };
        for (n, call) in calls.iter().enumerate() {
            let mut words = call.splitn(3, ' ');
            let (method, id, rest) = (words.next().unwrap(), words.next().unwrap(), words.next().unwrap_or_default());
            let Some(raw) = raws.iter_mut().find(|r| r.key.identifier == id) else { continue };
            match method {
                "post" => {
                    raw.comments.push(Comment { id: format!("r{n}-{id}"), author: "u1".into(), created_at: (NOW + 1 + n as i64) * 1000, body: rest.into() })
                }
                "state" => raw.state = rest.into(),
                "label" => raw.labels.push(rest.into()),
                "unlabel" => raw.labels.retain(|l| l != rest),
                _ => {}
            }
        }
    }

    fn raws(w: &World) -> Vec<RawIssue> {
        w.issues.by_team["Cityloom"].clone().unwrap()
    }

    /// The merge loop's deploy clause over these issues, built as its pass builds it, with `main` green.
    fn merge_loop_clear(w: &World) -> Result<(), String> {
        merge_loop_clear_with(w, "success")
    }

    /// The same, with the newest Postsubmit run on `main` ended `conclusion` and nothing approved.
    fn merge_loop_clear_with(w: &World, conclusion: &str) -> Result<(), String> {
        merge_loop_clear_for(w, conclusion, &[])
    }

    /// The same, for a dispatch of the pull requests of these work items.
    fn merge_loop_clear_for(w: &World, conclusion: &str, dispatch: &[&str]) -> Result<(), String> {
        let trust = Trust::new(["u1".to_string()]);
        let merged: Vec<crate::merge::plan::MergedIssue> = raws(w)
            .iter()
            .filter_map(|raw| {
                let records: Vec<Record> = raw.comments.iter().filter_map(kiln_core::record::parse_record).collect();
                crate::merge::plan::merged_issue_of(&raw.key.identifier, &records, &raw.labels, &trust, &w.cfg.deploy_failed_label, false)
            })
            .collect();
        let newest = crate::merge::plan::PostsubmitRun { status: "completed".into(), conclusion: Some(conclusion.into()), head_sha: SHA.into() };
        let fixes: Vec<String> = merged.iter().filter_map(|m| m.deploy_fix.clone()).collect();
        let open_fixes = fixes.into_iter().filter(|f| fix_state(&w.cfg, &trust, &w.reader, f) == FixState::Open).collect();
        let failed =
            crate::merge::plan::FailedDeploys { deploy_enabled: true, file_fix: files_fixes(&w.cfg), merged, open_fixes, merged_over_red: Some(Vec::new()) };
        let prs = failed.with_dispatch(Some(SHA), dispatch.iter().map(|id| Some(*id)).collect());
        crate::merge::plan::deploy_clear(true, &failed.merged, Some(&newest), &prs)
    }

    #[test]
    fn a_failed_deploy_files_one_urgent_fix_and_records_it() {
        let w = batch_world(failed_run());
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        let calls = w.calls();
        // The hand-back is made first, then the fix, then its record on each item.
        assert_eq!(calls[0], "label CLM-11 S-deploy-failed");
        assert!(calls[1].starts_with("post CLM-11 **Factory \u{b7} handed back** (deploy)\n"), "{calls:?}");
        assert_eq!(calls[2], "state CLM-11 In Progress");
        assert_eq!(calls[3], "label CLM-12 S-deploy-failed");
        assert_eq!(calls[6], "create fix Cityloom p1 priority 1 in Todo related to CLM-11,CLM-12", "{calls:?}");
        assert_eq!(calls[7], format!("post CLM-11 {}", deploy_fix_body(FIX)));
        assert_eq!(calls[8], format!("post CLM-12 {}", deploy_fix_body(FIX)));
        assert_eq!(calls.len(), 9, "{calls:?}");
        let filed = w.recorder.filed.borrow();
        let [fix] = filed.as_slice() else { panic!("{filed:?}") };
        assert!(fix.title.contains("abc123") && fix.title.contains("CLM-11"), "{}", fix.title);
        for needed in ["CLM-11", "CLM-12", "Deploy to Railway: failure", SHA] {
            assert!(fix.description.contains(needed), "{needed}: {}", fix.description);
        }
        let actions: Vec<String> = w.store.deploy_actions().into_iter().map(|a| a.action).collect();
        assert_eq!(actions, ["handed_back", "handed_back", "fix_filed", "fix_recorded", "fix_recorded"]);
        // The record reads back as the fix, from Kiln's own account.
        let record = kiln_core::record::parse_record(&Comment { id: "c".into(), author: "u1".into(), created_at: 1, body: deploy_fix_body(FIX) });
        assert_eq!(record.map(|r| r.kind), Some(RecordKind::DeployFix { fix: FIX.into() }));
    }

    #[test]
    fn the_fix_is_filed_once_across_passes() {
        // The world does not change between the passes: the second finds the fix by its title and relation.
        let w = batch_world(failed_run());
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        deploy_once(&w.reads(), &w.writes(), false, NOW + 60);
        assert_eq!(w.calls().iter().filter(|c| c.starts_with("create fix")).count(), 1, "{:?}", w.calls());
        assert_eq!(w.calls().iter().filter(|c| c.contains("deploy-fix")).count(), 4, "each pass records it: {:?}", w.calls());

        // Held items whose hand-back was made, whose fix was never filed (a pass died between): another pass files it, once.
        let w = World::new(vec![failed_issue(11, None), failed_issue(12, None)], FakeDeploys::batch(facts(failed_run())));
        let plan = w.plan();
        let [Action::Wait { .. }, Action::FileFix { batch, merge_sha, .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!((batch.as_slice(), merge_sha.as_str()), (["CLM-11".to_string(), "CLM-12".to_string()].as_slice(), SHA));
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        deploy_once(&w.reads(), &w.writes(), false, NOW + 60);
        assert_eq!(w.calls().iter().filter(|c| c.starts_with("create fix")).count(), 1, "{:?}", w.calls());
        assert!(w.calls().iter().all(|c| !c.starts_with("label") && !c.starts_with("state")), "no second hand-back: {:?}", w.calls());
    }

    #[test]
    fn a_batch_that_has_its_fix_recorded_files_no_second_one() {
        let w = World::new(vec![failed_issue(11, Some(FIX)), failed_issue(12, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
        let w = with_fix_state(w, Ok("In Progress"));
        let plan = w.plan();
        assert!(plan.actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{plan:?}");
        assert!(plan.errors.is_empty(), "an open fix is simply waited for: {plan:?}");
        // One item of the batch lacks the record: it gets it, from the fix already filed.
        let w = World::new(vec![failed_issue(11, Some(FIX)), failed_issue(12, None)], FakeDeploys::batch(facts(failed_run())));
        let w = with_fix_state(w, Ok("In Progress"));
        let plan = w.plan();
        assert!(matches!(plan.actions.as_slice(), [_, Action::FileFix { batch, .. }] if batch == &["CLM-12".to_string()]), "{plan:?}");
    }

    #[test]
    fn a_done_fix_closes_the_batch_and_records_its_deploy_on_each_item() {
        let w = World::new(vec![failed_issue(11, Some(FIX)), failed_issue(12, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
        let w = with_done_fix(w);
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty() && report.plan.errors.is_empty(), "{report:?}");
        let record = |id: &str| format!("post {id} **Factory \u{b7} deployed** {FIX_RUN} (with the fix {FIX})");
        assert_eq!(
            w.calls(),
            [
                "unlabel CLM-11 S-deploy-failed".to_string(),
                record("CLM-11"),
                "state CLM-11 Done".to_string(),
                "unlabel CLM-11 S-feasible".to_string(),
                "worktree CLM-11 factory/clm-11".to_string(),
                "unlabel CLM-12 S-deploy-failed".to_string(),
                record("CLM-12"),
                "state CLM-12 Done".to_string(),
                "unlabel CLM-12 S-feasible".to_string(),
                "worktree CLM-12 factory/clm-12".to_string(),
            ]
        );
        assert_eq!(w.store.deploy_actions()[0].action, "closed_with_fix");
        assert!(w.deploys.calls.borrow().iter().all(|c| !c.starts_with("merge_facts")), "nothing is judged again");
        // The record reads back as a deployed one, from Kiln's own account.
        let body = record("CLM-11")["post CLM-11 ".len()..].to_string();
        let parsed = kiln_core::record::parse_record(&Comment { id: "c".into(), author: "u1".into(), created_at: 1, body });
        assert_eq!(parsed.map(|r| r.kind), Some(RecordKind::Deployed { url: FIX_RUN.into() }));
    }

    #[test]
    fn a_closed_batch_is_not_closed_again_and_the_merge_loop_is_clear_of_it() {
        let mut w = World::new(vec![failed_issue(11, Some(FIX)), failed_issue(12, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
        w = with_done_fix(w);
        assert!(merge_loop_clear(&w).is_err(), "before the close the label holds the merge loop");
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        replay(&mut w);
        assert_eq!(merge_loop_clear(&w), Ok(()), "after it the issues are deployed, unlabelled and Done: nothing holds the merge loop");
        let again = deploy_once(&w.reads(), &w.writes(), false, NOW + 60);
        assert_eq!(again.plan, Plan::default(), "a second pass plans nothing");
        assert!(again.failures.is_empty() && w.calls().is_empty(), "and writes nothing: {:?}", w.calls());
        assert_eq!(w.store.deploy_actions().len(), 2, "no second row for the close");
    }

    #[test]
    fn a_closed_item_is_never_closed_with_a_fix() {
        // Closed by a person while still holding the label and with no deployed record: not this loop's to close again.
        let mut item = failed_issue(11, Some(FIX));
        item.state = "Done".into();
        let w = with_done_fix(World::new(vec![item], FakeDeploys::batch(facts(failed_run()))));
        let plan = w.plan();
        assert!(plan.actions.iter().all(|a| !matches!(a, Action::CloseWithFix { .. })), "{plan:?}");
        assert!(plan.errors.is_empty(), "{plan:?}");
    }

    #[test]
    fn a_done_fix_with_no_deploy_of_its_own_leaves_the_batch_for_a_person() {
        // Closed by hand: Done, but never deployed by the line.
        let w = World::new(vec![failed_issue(11, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
        let w = with_fix_state(w, Ok("Done"));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        let [error] = report.plan.errors.as_slice() else { panic!("{report:?}") };
        assert!(error.starts_with("CLM-11: ") && error.contains(FIX) && error.contains("no deployed record") && error.contains("left for a person"), "{error}");
        assert!(w.calls().is_empty(), "{:?}", w.calls());
        // A `deployed` record of a stranger is no record.
        let mut w = with_fix_state(World::new(vec![failed_issue(11, Some(FIX))], FakeDeploys::batch(facts(failed_run()))), Ok("Done"));
        w.reader.comments.insert(FIX.into(), vec![comment("x", "stranger", &format!("**Factory \u{b7} deployed** {FIX_RUN}"))]);
        assert!(deploy_once(&w.reads(), &w.writes(), false, NOW).plan.errors[0].contains("no deployed record"));
        assert!(w.calls().is_empty());
    }

    fn clear_the_label(w: &mut World) {
        for raw in w.issues.by_team.get_mut("Cityloom").unwrap().as_mut().unwrap() {
            raw.labels.retain(|l| l != "S-deploy-failed");
        }
    }

    #[test]
    fn a_site_failure_a_person_clears_lets_the_merge_loop_go_on_and_is_then_deployed() {
        // The deploy run is green (main is green), the live site did not answer: handed back, fixed, held.
        let mut w = batch_world(deployed_run());
        w.site = FakeSite(Ok((500, 401, String::new())));
        w.reader.states.insert(FIX.into(), Ok("In Progress".into()));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(w.calls().iter().any(|c| c.starts_with("create fix")));
        replay(&mut w);
        assert!(merge_loop_clear(&w).unwrap_err().contains("failed deploy waiting for a person"));
        // A person repairs the site and clears the failure by removing the label: the merge loop is clear (the fix may merge), and
        // the next deploy pass records the deploy once the site answers.
        clear_the_label(&mut w);
        assert_eq!(merge_loop_clear(&w), Ok(()), "an acknowledged failure no longer holds the merge loop");
        w.site = healthy_site();
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW + 600);
        assert!(report.failures.is_empty(), "{report:?}");
        let posts: Vec<String> = w.calls().into_iter().filter(|c| c.starts_with("post")).collect();
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts.iter().all(|p| p.contains("**Factory \u{b7} deployed** https://runs/1")), "{posts:?}");
        assert!(w.calls().iter().all(|c| !c.contains("create fix")), "no second fix: {:?}", w.calls());
        replay(&mut w);
        assert_eq!(merge_loop_clear(&w), Ok(()));
    }

    /// A site check that fails and a person who clears the failure while the fix is still open: the state the next passes read.
    fn site_failure_cleared_with_an_open_fix() -> World {
        let mut w = batch_world(deployed_run());
        w.site = FakeSite(Ok((500, 401, String::new())));
        w.reader.states.insert(FIX.into(), Ok("In Progress".into()));
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        replay(&mut w);
        clear_the_label(&mut w);
        w
    }

    #[test]
    fn a_cleared_site_failure_waits_for_its_open_fix_instead_of_being_handed_back_again() {
        let w = site_failure_cleared_with_an_open_fix();
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW + 600);
        let [Action::Wait { why, .. }] = report.plan.actions.as_slice() else { panic!("{:?}", report.plan) };
        assert!(why.contains(FIX) && why.contains("cleared"), "{why}");
        assert!(w.calls().is_empty(), "no second hand-back, no second fix: {:?}", w.calls());
    }

    #[test]
    fn a_cleared_failure_whose_fix_cannot_be_read_waits_and_writes_nothing() {
        let mut w = site_failure_cleared_with_an_open_fix();
        w.reader.states.insert(FIX.into(), Err(SourceError::Transport("linear is down".into())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW + 600);
        let [Action::Wait { why, .. }] = report.plan.actions.as_slice() else { panic!("{:?}", report.plan) };
        assert!(why.contains(FIX) && why.contains("could not be read"), "{why}");
        assert!(w.calls().is_empty(), "no second hand-back: {:?}", w.calls());
        // The next pass reads it: still open, still waiting.
        w.reader.states.insert(FIX.into(), Ok("In Progress".into()));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW + 1200);
        assert!(matches!(report.plan.actions.as_slice(), [Action::Wait { .. }]), "{:?}", report.plan);
        assert!(w.calls().is_empty(), "{:?}", w.calls());
        // Canceled or missing: left for a person as before (handed back, with a note).
        for state in [Ok("Canceled".to_string()), Err(SourceError::NotFound("gone".into()))] {
            w.reader.states.insert(FIX.into(), state);
            assert!(w.plan().actions.iter().any(|a| matches!(a, Action::HandBack { .. })), "{:?}", w.plan());
        }
    }

    #[test]
    fn a_cleared_failure_that_timed_out_waits_for_its_open_fix_too() {
        let mut w = site_failure_cleared_with_an_open_fix();
        // The deploy run never finished: long after the window it is a timeout, which is not a new failure of the fix's batch.
        w.deploys.facts.get_mut(SHA).unwrap().postsubmit = Some(run(RunStatus::InProgress, vec![job("Build for deploy", "success")]));
        let report = deploy_once(&w.reads(), &w.writes(), false, MERGED_AT + 10 * 7200);
        assert!(matches!(report.plan.actions.as_slice(), [Action::Wait { .. }]), "{:?}", report.plan);
        assert!(w.calls().is_empty(), "{:?}", w.calls());
    }

    #[test]
    fn file_fix_false_hands_a_failed_deploy_back_with_no_fix_filed_waited_for_or_closed() {
        let off = |mut w: World| {
            w.cfg.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 120, file_fix: false });
            w
        };
        let w = off(batch_world(failed_run()));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(w.calls().iter().any(|c| c.starts_with("label CLM-11")), "{:?}", w.calls());
        assert!(w.calls().iter().all(|c| !c.contains("create fix") && !c.contains("deploy-fix")), "{:?}", w.calls());
        // A hand-back left by an earlier pass is not given a fix later, and a Done fix recorded earlier closes nothing.
        let w = off(World::new(vec![failed_issue(11, None)], FakeDeploys::batch(facts(failed_run()))));
        assert!(w.plan().actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{:?}", w.plan());
        let w = off(with_done_fix(World::new(vec![failed_issue(11, Some(FIX))], FakeDeploys::batch(facts(failed_run())))));
        assert!(w.plan().actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{:?}", w.plan());
        // And a cleared site failure is handed back again, as before the fix existed.
        let mut w = off(site_failure_cleared_with_an_open_fix());
        w.cfg.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 120, file_fix: false });
        assert!(w.plan().actions.iter().any(|a| matches!(a, Action::HandBack { .. })), "{:?}", w.plan());
    }

    #[test]
    fn a_cleared_failure_whose_fix_is_not_open_is_handed_back_as_before() {
        let mut w = site_failure_cleared_with_an_open_fix();
        w.reader.states.insert(FIX.into(), Ok("Canceled".into()));
        let plan = plan_pass(&w.reads(), NOW + 600);
        assert!(plan.actions.iter().any(|a| matches!(a, Action::HandBack { .. })), "{plan:?}");
    }

    #[test]
    fn after_a_failed_deploy_job_the_red_main_lets_only_the_open_fix_merge_once_the_failure_is_cleared() {
        let mut w = batch_world(failed_run());
        w.reader.states.insert(FIX.into(), Ok("In Progress".into()));
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        replay(&mut w);
        assert!(merge_loop_clear_for(&w, "failure", &[FIX]).unwrap_err().contains("waiting for a person"), "the label holds the fix too");
        clear_the_label(&mut w);
        // The records the deploy loop wrote are what lets the fix through, and only the fix, and only while it is open.
        assert_eq!(merge_loop_clear_for(&w, "failure", &[FIX]), Ok(()));
        assert!(merge_loop_clear_for(&w, "failure", &[FIX, "CLM-30"]).is_err());
        w.reader.states.insert(FIX.into(), Ok("Done".into()));
        assert!(merge_loop_clear_for(&w, "failure", &[FIX]).is_err());
        w.reader.states.insert(FIX.into(), Ok("In Progress".into()));
        let error = merge_loop_clear_with(&w, "failure").unwrap_err();
        assert!(error.contains("main is red or its deploy failed"), "{error}");
        assert_eq!(merge_loop_clear_with(&w, "success"), Ok(()), "it is the red run alone that holds it, not the acknowledged failure");
        // The deploy loop waits for the run of the fix instead of handing the batch back again.
        let waiting = deploy_once(&w.reads(), &w.writes(), false, NOW + 600);
        let [Action::Wait { why, .. }] = waiting.plan.actions.as_slice() else { panic!("{:?}", waiting.plan) };
        assert!(why.contains("waiting for a run after the cleared failure"), "{why}");
        assert!(w.calls().is_empty(), "{:?}", w.calls());
        // When the fix's run deploys, the existing path records the deploy on the batch, naming both runs.
        let fix_run = RunFacts { created_at: MERGED_AT + 3600, ..deployed_run() };
        w.deploys.facts.get_mut(SHA).unwrap().later_deploying = Some(RunFacts { id: 3, url: "https://runs/3".into(), ..fix_run });
        let deployed = deploy_once(&w.reads(), &w.writes(), false, NOW + 4000);
        assert!(deployed.failures.is_empty(), "{deployed:?}");
        let posts: Vec<String> = w.calls().into_iter().filter(|c| c.starts_with("post")).collect();
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts.iter().all(|p| p.contains("**Factory \u{b7} deployed** https://runs/3") && p.contains("own run")), "{posts:?}");
    }

    /// An issue merged, failed, fixed, and then merged again as rework: the records are in this order.
    fn reworked_issue(n: u32) -> RawIssue {
        let at = |secs: i64| (MERGED_AT + secs) * 1000;
        let mut i = issue(n, "In Review", Some("p1"));
        i.labels = vec!["S-feasible".into()];
        let merged = format!("**Factory \u{b7} merged** https://github.com/o/r/pull/{n} `{SHA}` (batch https://github.com/o/r/pull/50, 0.1.0)");
        for (id, secs, body) in [
            ("m1", 10, merged.clone()),
            ("h1", 20, "**Factory \u{b7} handed back** (deploy)\nFAILED: the first deploy".to_string()),
            ("f1", 30, deploy_fix_body(FIX)),
            ("m2", 40, merged),
        ] {
            i.comments.push(Comment { id: id.into(), author: "u1".into(), created_at: at(secs), body });
        }
        i
    }

    #[test]
    fn a_failure_of_an_earlier_merge_is_not_this_merges_fix_or_failure() {
        // The fix of the first failure is Done and deployed, but the rework merged after it has not been deployed.
        let w = with_done_fix(World::new(vec![reworked_issue(11)], FakeDeploys::batch(facts(failed_run()))));
        let plan = w.plan();
        assert!(plan.actions.iter().all(|a| !matches!(a, Action::CloseWithFix { .. })), "the old fix does not close the new merge: {plan:?}");
        // Its own run failed: that is a failure to hand back and to fix, not a wait for a cleared failure.
        let [Action::HandBack { identifier, body, .. }, Action::FileFix { batch, .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(identifier, "CLM-11");
        assert!(body.contains("Deploy to Railway: failure"), "{body}");
        assert_eq!(batch, &["CLM-11".to_string()], "a new fix, the old record being of the old merge");
        assert!(plan.errors.is_empty(), "{plan:?}");
    }

    #[test]
    fn a_relation_that_fails_does_not_file_the_fix_again() {
        // The relation to the first work item fails on every pass: one fix across three passes.
        let mut w = batch_world(failed_run());
        w.recorder.relation_fails = vec!["CLM-11".to_string()];
        let first = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(first.failures.iter().any(|f| f.contains("not related to CLM-11")), "the failure is reported: {first:?}");
        assert!(w.calls().iter().any(|c| c == &format!("post CLM-12 {}", deploy_fix_body(FIX))), "{:?}", w.calls());
        replay(&mut w);
        for pass in 1..3 {
            deploy_once(&w.reads(), &w.writes(), false, NOW + 60 * pass);
            replay(&mut w);
        }
        assert_eq!(w.recorder.filed.borrow().len(), 1, "one fix, not one a pass");
        let recorded = |id: &str| raws(&w).iter().find(|r| r.key.identifier == id).unwrap().comments.iter().any(|c| c.body == deploy_fix_body(FIX));
        assert!(recorded("CLM-11") && recorded("CLM-12"), "both items name the fix in the end");
    }

    #[test]
    fn a_later_relation_that_fails_is_made_on_the_next_pass() {
        let mut w = batch_world(failed_run());
        w.recorder.relation_fails = vec!["CLM-12".to_string()];
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        replay(&mut w);
        assert_eq!(w.recorder.filed.borrow()[0].related_to, ["CLM-11"]);
        // The relation service is back: the pass finds the fix that CLM-11 records and relates the rest.
        w.recorder.relation_fails.clear();
        let again = deploy_once(&w.reads(), &w.writes(), false, NOW + 60);
        assert!(again.failures.is_empty(), "{again:?}");
        assert_eq!(w.recorder.filed.borrow().len(), 1);
        assert_eq!(w.recorder.filed.borrow()[0].related_to, ["CLM-11", "CLM-12"]);
        assert_eq!(w.calls(), [format!("relate {FIX} CLM-12"), format!("post CLM-12 {}", deploy_fix_body(FIX))]);
    }

    #[test]
    fn a_hand_back_from_before_the_fix_existed_is_not_fixed_on_a_retry() {
        let w = World::new(vec![failed_issue(11, None), failed_issue(12, None)], FakeDeploys::batch(facts(failed_run())));
        let recent = plan_pass(&w.reads(), NOW);
        assert!(recent.actions.iter().any(|a| matches!(a, Action::FileFix { .. })), "{recent:?}");
        for old in [NOW + FIX_RETRY_SECS + 1, NOW + 30 * 86_400] {
            let plan = plan_pass(&w.reads(), old);
            assert!(plan.actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{plan:?}");
        }
    }

    #[test]
    fn unlabelling_one_item_keeps_the_fixs_title() {
        let title = |w: &World| match w.plan().actions.iter().find_map(|a| if let Action::FileFix { title, .. } = a { Some(title.clone()) } else { None }) {
            Some(title) => title,
            None => panic!("{:?}", w.plan()),
        };
        let both = World::new(vec![failed_issue(11, None), failed_issue(12, None)], FakeDeploys::batch(facts(failed_run())));
        let mut one = failed_issue(11, None);
        one.labels.retain(|l| l != "S-deploy-failed");
        let unlabelled = World::new(vec![one, failed_issue(12, None)], FakeDeploys::batch(facts(failed_run())));
        assert_eq!(title(&both), title(&unlabelled));
        assert!(title(&both).contains("CLM-11"));
    }

    #[test]
    fn a_cancelled_or_missing_fix_leaves_the_batch_for_a_person_and_says_which() {
        for (state, says) in
            [(Ok("Canceled"), "Canceled"), (Ok("Duplicate"), "Duplicate"), (Err(SourceError::Malformed(format!("issue {FIX} was not found"))), "not found")]
        {
            let w = World::new(vec![failed_issue(11, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
            let w = with_fix_state(w, state);
            let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
            let [error] = report.plan.errors.as_slice() else { panic!("{report:?}") };
            assert!(error.starts_with("CLM-11: ") && error.contains(FIX) && error.contains(says) && error.contains("left for a person"), "{error}");
            assert!(report.plan.actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{report:?}");
            assert!(w.calls().is_empty(), "never closed silently: {:?}", w.calls());
        }
    }

    #[test]
    fn an_unreadable_fix_state_waits() {
        let w = World::new(vec![failed_issue(11, Some(FIX))], FakeDeploys::batch(facts(failed_run())));
        let w = with_fix_state(w, Err(SourceError::Transport("timed out".into())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        let [error] = report.plan.errors.as_slice() else { panic!("{report:?}") };
        assert!(error.starts_with("CLM-11: ") && error.contains(FIX) && error.contains("timed out") && error.contains("next pass"), "{error}");
        assert!(report.plan.actions.iter().all(|a| matches!(a, Action::Wait { .. })), "{report:?}");
        assert!(w.calls().is_empty(), "{:?}", w.calls());
    }

    #[test]
    fn the_deploy_window_is_the_configured_timeout() {
        // A deploy run still going 30 minutes after the merge: pending under the default, failed under a 20 minute window.
        let w = batch_world(run(RunStatus::InProgress, vec![]));
        assert!(matches!(w.plan().actions.as_slice(), [Action::Wait { .. }]));
        let mut w = batch_world(run(RunStatus::InProgress, vec![]));
        w.cfg.deploy = Ok(crate::config::DeployConfig { enabled: true, timeout_minutes: 20, file_fix: true });
        let plan = plan_pass(&w.reads(), MERGED_AT + 30 * 60);
        assert!(matches!(plan.actions.first(), Some(Action::HandBack { body, .. }) if body.contains("timed out")), "{plan:?}");
    }

    #[test]
    fn apply_without_a_store_refuses_before_any_write() {
        let w = batch_world(deployed_run());
        let report = deploy_once(&w.reads(), &Writes { store: None, ..w.writes() }, false, NOW);
        assert!(!report.plan.actions.is_empty());
        assert_eq!(report.failures, ["no store to record the actions in".to_string()]);
        assert!(w.calls().is_empty(), "{:?}", w.calls());
        assert!(w.store.deploy_actions().is_empty());
    }

    #[test]
    fn a_pending_deploy_acts_on_nothing() {
        let w = batch_world(run(RunStatus::InProgress, vec![]));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(report.plan.actions, [Action::Wait { merge_sha: SHA.into(), why: format!("running, {RUN}") }]);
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
        assert!(plan.errors[0].contains(SHA) && plan.errors[0].contains("timed out"), "{plan:?}");
    }

    #[test]
    fn an_old_merged_record_with_a_new_open_pr_on_the_branch_is_not_watched() {
        struct OpenPr;
        impl PrSource for OpenPr {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Ok(BranchPrs { pr: Some(PrFacts { number: 99, open: true, head: "h".into() }), merged: true })
            }
        }
        // No `deployed` record: the earlier merge was never closed out, and the branch has rework.
        let w = World::new(vec![merged_issue(11, SHA)], FakeDeploys::batch(facts(deployed_run())));
        let reads = Reads { prs: &OpenPr, ..w.reads() };
        assert_eq!(plan_pass(&reads, NOW), Plan::default());
        assert!(w.deploys.calls.borrow().is_empty(), "nothing is read for it");
    }

    fn unreachable() -> FakeSite {
        FakeSite(Err(SourceError::Transport("connection refused".into())))
    }

    fn assert_handed_back(plan: &Plan) {
        assert!(plan.errors.is_empty(), "{plan:?}");
        let [Action::HandBack { identifier, body, .. }, ..] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(identifier, "CLM-11");
        assert!(body.starts_with("**Factory \u{b7} handed back** (deploy)\nFAILED: "), "{body}");
        assert!(body.contains("> ") && body.contains("connection refused"), "{body}");
    }

    #[test]
    fn a_site_that_stays_unreachable_for_120_minutes_after_the_deploy_run_is_a_failed_deploy_handed_back() {
        let mut w = batch_world(deployed_run());
        w.site = unreachable();
        let began = deployed_run().created_at;
        // Measured from the run, not the merge: one second short it is still a read error.
        let plan = plan_pass(&w.reads(), began + 7200 - 1);
        assert!(plan.actions.is_empty() && plan.errors.len() == 1, "{plan:?}");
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
            ..run(RunStatus::Completed, vec![job("Build for deploy", "success"), job("Deploy to Railway", deploy)])
        };
        let fix_began = MERGED_AT + 5 * 7200;
        let mut f = facts(at(1, "failure", MERGED_AT + 60));
        f.later_deploying = Some(at(3, "success", fix_began));
        let raw = with_comment(merged_issue(11, SHA), "**Factory \u{b7} handed back** (deploy)\nFAILED: x");
        let mut w = World::new(vec![raw], FakeDeploys::batch(f));
        w.site = unreachable();
        // Long after the merge, but only just after the fix deployed: wait.
        let plan = plan_pass(&w.reads(), fix_began + 600);
        assert!(plan.actions.is_empty() && plan.errors.len() == 1, "{plan:?}");
        let plan = plan_pass(&w.reads(), fix_began + 7200 - 1);
        assert!(plan.actions.is_empty() && plan.errors.len() == 1, "{plan:?}");
        assert_handed_back(&plan_pass(&w.reads(), fix_began + 7200));
    }

    #[test]
    fn a_deployed_record_of_an_older_merge_does_not_finish_a_re_merged_item() {
        let at = |id: &str, secs: i64, body: &str| Comment { id: id.into(), author: "u1".into(), created_at: secs * 1000, body: body.into() };
        let merged = format!("**Factory \u{b7} merged** https://github.com/o/r/pull/11 `{SHA}` (batch https://github.com/o/r/pull/50, 0.1.0)");
        let mut raw = issue(11, "In Review", Some("p1"));
        raw.labels = vec!["S-feasible".into()];
        raw.comments = vec![at("m1", 10, &merged), at("d1", 20, &format!("**Factory \u{b7} deployed** {RUN}")), at("m2", MERGED_AT + 10, &merged)];
        let w = World::new(vec![raw.clone()], FakeDeploys::batch(facts(deployed_run())));
        let plan = w.plan();
        assert!(matches!(plan.actions.as_slice(), [Action::PostDeployed { .. }]), "the second merge is watched, not finished: {plan:?}");
        // With the deploy of that merge recorded, it is finished.
        raw.comments.push(at("d2", MERGED_AT + 20, &format!("**Factory \u{b7} deployed** {RUN}")));
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        assert!(matches!(w.plan().actions.as_slice(), [Action::Finish { .. }]), "{:?}", w.plan());
    }

    #[test]
    fn an_issue_with_a_deployed_record_and_a_new_open_pr_is_not_finished() {
        struct OpenPr;
        impl PrSource for OpenPr {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Ok(BranchPrs { pr: Some(PrFacts { number: 99, open: true, head: "h".into() }), merged: true })
            }
        }
        let raw = with_comment(merged_issue(11, SHA), &format!("**Factory \u{b7} deployed** {RUN}"));
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let reads = Reads { prs: &OpenPr, ..w.reads() };
        assert_eq!(plan_pass(&reads, NOW), Plan::default());
    }

    #[test]
    fn every_deployed_body_reads_back_as_a_trusted_deployed_record_so_no_second_one_is_posted() {
        let bodies = [
            deployed_body(&Deployed::Deployed { url: RUN.into(), note: None }),
            deployed_body(&Deployed::Deployed { url: RUN.into(), note: Some("deployed with the run https://runs/3 (own run https://runs/1: x)".into()) }),
            deployed_body(&Deployed::NothingToDeploy { url: "https://commit/abc".into() }),
        ];
        let trust = Trust::new(["u1".to_string()]);
        for body in bodies {
            let comment = Comment { id: "c".into(), author: "u1".into(), created_at: 1, body: body.clone() };
            let record = kiln_core::record::parse_record(&comment).unwrap_or_else(|| panic!("not a record: {body}"));
            assert!(matches!(record.kind, RecordKind::Deployed { .. }), "{body}: {record:?}");
            assert!(trust.counts(&record), "{body}");
            // Through `see`, the issue is finished, never watched (and so never posted again).
            let w = World::new(vec![with_comment(merged_issue(11, SHA), &body)], FakeDeploys::batch(facts(deployed_run())));
            let plan = w.plan();
            assert!(matches!(plan.actions.as_slice(), [Action::Finish { .. }]), "{body}: {plan:?}");
        }
    }

    #[test]
    fn a_site_failure_is_a_failed_deploy_with_the_answer_quoted() {
        let mut w = batch_world(deployed_run());
        w.site = FakeSite(Ok((500, 401, String::new())));
        let plan = w.plan();
        let [Action::HandBack { identifier, body, .. }, Action::HandBack { .. }, Action::FileFix { .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(identifier, "CLM-11");
        assert!(body.starts_with("**Factory \u{b7} handed back** (deploy)\n"));
        assert!(body.contains("> site /: 500"), "{body}");
        assert!(body.contains(RUN));
    }

    #[test]
    fn an_issue_with_a_deployed_record_but_still_open_is_finished_without_a_second_record() {
        let raw = with_comment(merged_issue(11, SHA), &format!("**Factory \u{b7} deployed** {RUN}"));
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(report.plan.actions, [Action::Finish { identifier: "CLM-11".into(), branch: "factory/clm-11".into(), merge_sha: SHA.into() }]);
        assert_eq!(w.calls(), ["state CLM-11 Done", "unlabel CLM-11 S-feasible", "worktree CLM-11 factory/clm-11"]);
        assert!(w.deploys.calls.borrow().is_empty(), "nothing is watched again");
        assert_eq!(w.store.deploy_actions()[0].action, "finished");
    }

    #[test]
    fn an_issue_already_closed_with_a_deployed_record_is_left_alone() {
        let mut raw = with_comment(merged_issue(11, SHA), &format!("**Factory \u{b7} deployed** {RUN}"));
        raw.state = "Done".into();
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert_eq!(report.plan, Plan::default());
        assert!(w.calls().is_empty());
    }

    #[test]
    fn a_deployed_record_from_a_stranger_does_not_finish_or_close_the_watch() {
        let mut raw = merged_issue(11, SHA);
        raw.comments.push(Comment { id: "s".into(), author: "stranger".into(), created_at: 5, body: format!("**Factory \u{b7} deployed** {RUN}") });
        let w = World::new(vec![raw], FakeDeploys::batch(facts(deployed_run())));
        let plan = w.plan();
        let [Action::PostDeployed { identifier, .. }] = plan.actions.as_slice() else { panic!() };
        assert_eq!(identifier, "CLM-11");
    }

    #[test]
    fn a_failing_read_takes_no_issue_that_pass() {
        // Issue 11 is known only by its PR record; the batch list cannot be read.
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged.insert(11, MergedPr { sha: SHA.into(), merged_at: MERGED_AT });
        deploys.batches = Err(SourceError::Command("gh pr list failed".into()));
        let w = World::new(vec![pr_issue(11)], deploys);
        let plan = w.plan();
        assert!(plan.actions.is_empty(), "{plan:?}");
        assert_eq!(plan.errors.len(), 1);
        assert!(plan.errors[0].contains("batch") && plan.errors[0].contains("gh pr list failed"), "{plan:?}");
        assert!(!w.deploys.calls.borrow().iter().any(|c| c.starts_with("merge_facts")));
    }

    #[test]
    fn a_failing_batch_read_still_takes_an_issue_with_a_merged_record_by_its_record_time() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.batches = Err(SourceError::Command("gh pr list failed".into()));
        deploys.merged.insert(12, MergedPr { sha: SHA.into(), merged_at: MERGED_AT });
        let w = World::new(vec![merged_issue(11, SHA), pr_issue(12)], deploys);
        let plan = w.plan();
        assert_eq!(plan.actions.len(), 1, "{plan:?}");
        assert_eq!(plan.errors.len(), 1);
        // The merge time is the record's (seconds), never a PR read that may name the wrong PR.
        assert!(w.deploys.calls.borrow().contains(&format!("merge_facts 11 {SHA} {}", MERGED_AT + 10)));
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
        deploys.merged.insert(13, MergedPr { sha: SHA.into(), merged_at: MERGED_AT });
        let w = World::new(vec![pr_issue(13)], deploys);
        let plan = w.plan();
        let [Action::PostDeployed { identifier, merge_sha, .. }] = plan.actions.as_slice() else { panic!() };
        assert_eq!((identifier.as_str(), merge_sha.as_str()), ("CLM-13", SHA));
        assert!(w.deploys.calls.borrow().contains(&format!("merge_facts 13 {SHA} {MERGED_AT}")));
    }

    #[test]
    fn a_pr_listed_in_a_batch_without_its_merged_record_is_left_to_the_merge_loop() {
        let mut deploys = FakeDeploys::batch(facts(deployed_run()));
        deploys.merged.insert(11, MergedPr { sha: SHA.into(), merged_at: MERGED_AT });
        let w = World::new(vec![pr_issue(11)], deploys);
        assert_eq!(w.plan(), Plan::default());
    }

    #[test]
    fn a_pr_that_is_not_merged_is_not_this_loops() {
        let w = World::new(vec![pr_issue(13)], FakeDeploys::batch(facts(deployed_run())));
        assert_eq!(w.plan(), Plan::default());
    }

    #[test]
    fn a_group_with_a_deploy_failed_issue_waits_and_reads_nothing_more() {
        let mut labelled = merged_issue(12, SHA);
        labelled.labels.push("S-deploy-failed".into());
        let w = World::new(vec![merged_issue(11, SHA), labelled], FakeDeploys::batch(facts(deployed_run())));
        let plan = w.plan();
        let [Action::Wait { merge_sha, why }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(merge_sha, SHA);
        assert!(why.contains("S-deploy-failed"), "{why}");
        assert!(plan.errors.is_empty());
        assert!(!w.deploys.calls.borrow().iter().any(|c| c.starts_with("merge_facts")));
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
        let [Action::Wait { merge_sha, why }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert_eq!(merge_sha, SHA);
        assert!(why.contains("S-needs-review"), "{why}");
    }

    #[test]
    fn a_waiting_label_does_not_hold_back_its_group_but_is_recorded_too() {
        let mut waiting = merged_issue(12, SHA);
        waiting.labels.push("S-needs-review".into());
        let w = World::new(vec![merged_issue(11, SHA), waiting], FakeDeploys::batch(facts(deployed_run())));
        assert_eq!(w.plan().actions.len(), 2);
    }

    #[test]
    fn a_handed_back_deploy_record_makes_the_group_a_cleared_failure() {
        let at = |id: u64, deploy: &str| RunFacts {
            id,
            url: format!("https://runs/{id}"),
            ..run(RunStatus::Completed, vec![job("Build for deploy", "success"), job("Deploy to Railway", deploy)])
        };
        let facts_with = || {
            let mut f = facts(at(1, "failure"));
            f.later_deploying = Some(at(3, "success"));
            f
        };
        // With the hand-back record the person's fix, run 3, carries the merge.
        let raw = with_comment(merged_issue(11, SHA), "**Factory \u{b7} handed back** (deploy)\nFAILED: x");
        let w = World::new(vec![raw], FakeDeploys::batch(facts_with()));
        let plan = w.plan();
        let [Action::PostDeployed { body, .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert!(body.starts_with("**Factory \u{b7} deployed** https://runs/3\n"), "{body}");
        assert!(body.contains("own run https://runs/1"), "{body}");
        // Without it the own run's failure stands and is handed back.
        let w = World::new(vec![merged_issue(11, SHA)], FakeDeploys::batch(facts_with()));
        let plan = w.plan();
        let [Action::HandBack { body, .. }, Action::FileFix { batch, .. }] = plan.actions.as_slice() else { panic!("{plan:?}") };
        assert!(body.contains("Deploy to Railway: failure, https://runs/1"), "{body}");
        assert_eq!(batch, &["CLM-11".to_string()], "the failure is handed back and its fix filed");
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
        assert!(report.failures[0].starts_with("CLM-11: ") && report.failures[0].contains("refused"), "{report:?}");
        let calls = w.calls();
        assert!(calls.contains(&"state CLM-11 Done".to_string()));
        assert!(!calls.iter().any(|c| c == "unlabel CLM-11 S-feasible" || c.starts_with("worktree CLM-11")), "{calls:?}");
        assert!(calls.contains(&"worktree CLM-12 factory/clm-12".to_string()), "the other issue goes on");
        let rows = w.store.deploy_actions();
        assert!(rows[0].detail.contains("failed") && rows[0].detail.contains("moved to Done"), "{rows:?}");
    }

    #[test]
    fn each_action_s_run_is_recorded_with_its_writes() {
        let mut w = batch_world(deployed_run());
        w.recorder.fail = Some("state CLM-11".into());
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        let runs = w.store.loop_runs();
        let got: Vec<_> = runs.iter().map(|r| (r.2.as_str(), r.3.as_str(), r.4, r.5.as_str(), r.6.as_deref())).collect();
        assert_eq!(got, [("deploy", "CLM-11", NOW, "failed", Some("move to done")), ("deploy", "CLM-12", NOW, "finished", None)]);
        assert_eq!(w.store.run_rows("task_runs", runs[0].0), ["0|post the record", "1|move to done"]);
        assert_eq!(w.store.run_rows("task_runs", runs[1].0).len(), 4);
        assert_eq!(w.store.run_rows("gate_runs", runs[1].0)[1], "0|1|post the record|1|passed|-");
    }

    #[test]
    fn a_live_pass_that_writes_nothing_records_one_run_for_the_pass() {
        let w = World::new(vec![], FakeDeploys::batch(facts(deployed_run())));
        let report = deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(report.plan.actions.is_empty() && report.failures.is_empty(), "{report:?}");
        let runs = w.store.loop_runs();
        let got: Vec<_> = runs.iter().map(|r| (r.2.as_str(), r.3.as_str(), r.4, r.5.as_str())).collect();
        assert_eq!(got, [("deploy", "pass", NOW, "finished")]);
        assert!(w.store.run_rows("task_runs", runs[0].0).is_empty());

        let waiting = batch_world(run(RunStatus::InProgress, vec![]));
        deploy_once(&waiting.reads(), &waiting.writes(), false, NOW);
        let got: Vec<_> = waiting.store.loop_runs().iter().map(|r| (r.3.clone(), r.5.clone())).collect();
        assert_eq!(got, [("pass".to_string(), "finished".to_string())], "a pass that only waits wrote nothing either");
    }

    #[test]
    fn a_pass_that_writes_records_its_actions_runs_and_no_pass_run() {
        let w = batch_world(deployed_run());
        deploy_once(&w.reads(), &w.writes(), false, NOW);
        assert!(w.store.loop_runs().iter().all(|r| r.3 != "pass"));
    }

    #[test]
    fn a_dry_run_records_no_run() {
        let w = batch_world(deployed_run());
        deploy_once(&w.reads(), &w.writes(), true, NOW);
        assert!(w.store.loop_runs().is_empty());
        let idle = World::new(vec![], FakeDeploys::batch(facts(deployed_run())));
        deploy_once(&idle.reads(), &idle.writes(), true, NOW);
        assert!(idle.store.loop_runs().is_empty(), "not even the pass's own run");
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
