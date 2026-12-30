//! Whether a merge's deploy went out: the deploy runbook's steps 2 and 3.

use kiln_core::facts::IssueKey;

/// How far a workflow run has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    InProgress,
    Completed,
}

/// One job of a run and how it ended (`None` while it has not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFacts {
    pub name: String,
    pub conclusion: Option<String>,
}

/// One workflow run. `created_at` is in epoch seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFacts {
    pub id: u64,
    pub url: String,
    pub status: RunStatus,
    pub conclusion: Option<String>,
    pub created_at: i64,
    pub jobs: Vec<JobFacts>,
}

/// What is known of one merge to `main`. Times are in epoch seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFacts {
    pub merge_sha: String,
    pub merged_at: i64,
    /// The merge changes `website/**`, so the Documentation workflow runs.
    pub changes_website: bool,
    /// The merge is documentation alone (`website/**`, `docs/**`, `*.md`,
    /// `LICENSE*`), so no Postsubmit run starts.
    pub docs_only: bool,
    /// The Postsubmit run whose head is the merge commit.
    pub postsubmit: Option<RunFacts>,
    /// The Documentation run whose head is the merge commit.
    pub docs: Option<RunFacts>,
    /// The Postsubmit run on `main` after this one whose `Build for deploy`
    /// was not skipped: the next one, or after a cleared failure the newest.
    pub later_deploying: Option<RunFacts>,
    /// A person made `main` green again after this merge's own deploy failed.
    pub after_cleared_failure: bool,
    pub commit_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deployed {
    Deployed { url: String, note: Option<String> },
    NothingToDeploy { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployVerdict {
    Pending(String),
    /// Gone out; the live site still has to be checked.
    Ready(Deployed),
    Failed(String),
}

pub const BUILD: &str = "Build for deploy";
pub const DEPLOY: &str = "Deploy to Railway";
const DOCS_DEPLOY: &str = "Deploy the documentation";

/// When the deploy being judged began, in epoch seconds: the creation time of
/// the run that carries this merge (the later run, in the cancelled and
/// cleared-failure cases, else the merge's own), the latest if the docs run
/// counts too; the merge time when there is no run.
pub fn judged_at(m: &MergeFacts) -> i64 {
    let own = if m.docs_only { None } else { m.postsubmit.as_ref() };
    let postsubmit = own.map(|run| followed(run, m).unwrap_or(run).created_at);
    let docs = if m.changes_website { m.docs.as_ref().map(|run| run.created_at) } else { None };
    postsubmit.into_iter().chain(docs).max().unwrap_or(m.merged_at)
}

/// The later run that carries the merge in place of its own `run`: only when
/// the own run did not succeed and its deploy was cancelled or a cleared
/// failure follows.
fn followed<'a>(run: &RunFacts, m: &'a MergeFacts) -> Option<&'a RunFacts> {
    if is_healthy(run) {
        return None;
    }
    let cancelled = job_conclusion(run, DEPLOY) == Some("cancelled");
    if cancelled || m.after_cleared_failure { m.later_deploying.as_ref() } else { None }
}

/// The result of one merge's deploy: the runbook's steps 2 and 3, in order.
/// `now` is in epoch seconds; `window_secs` is how long after the merge a run may take to appear and finish.
pub fn judge(m: &MergeFacts, now: i64, window_secs: i64) -> DeployVerdict {
    // Documentation alone outside `website/` starts no run.
    if m.docs_only && !m.changes_website {
        return nothing(&m.commit_url);
    }

    // A website-only merge starts no Postsubmit run; the docs run is its deploy.
    let mut result = None;
    if !m.docs_only {
        match watch(m.postsubmit.as_ref(), m.merged_at, now, window_secs) {
            Ok(run) => match judge_postsubmit(run, m, now, window_secs) {
                DeployVerdict::Ready(d) => result = Some(d),
                other => return other,
            },
            Err(verdict) => return verdict,
        }
    }

    if m.changes_website {
        let run = match watch(m.docs.as_ref(), m.merged_at, now, window_secs) {
            Ok(run) => run,
            Err(verdict) => return verdict,
        };
        if let Some(reason) = bad_job(run, &[DOCS_DEPLOY]) {
            return DeployVerdict::Failed(reason);
        }
        if !matches!(result, Some(Deployed::Deployed { .. })) {
            // Nothing deployed from Postsubmit, but the documentation went out.
            result = Some(Deployed::Deployed { url: run.url.clone(), note: None });
        }
    }

    match result {
        Some(d) => DeployVerdict::Ready(d),
        None => nothing(&m.commit_url),
    }
}

fn nothing(url: &str) -> DeployVerdict {
    DeployVerdict::Ready(Deployed::NothingToDeploy { url: url.to_string() })
}

/// The run once it is completed; `Pending` or `Failed` while it is missing or
/// going, until `window_secs` after `since`.
fn watch(run: Option<&RunFacts>, since: i64, now: i64, window_secs: i64) -> Result<&RunFacts, DeployVerdict> {
    let expired = now >= since + window_secs;
    match run {
        None if expired => Err(DeployVerdict::Failed("no run".into())),
        None => Err(DeployVerdict::Pending("no run yet".into())),
        Some(r) if r.status != RunStatus::Completed && expired => Err(DeployVerdict::Failed(format!("timed out, {}", r.url))),
        Some(r) if r.status != RunStatus::Completed => Err(DeployVerdict::Pending(format!("running, {}", r.url))),
        Some(r) => Ok(r),
    }
}

/// A completed Postsubmit run that deployed, or had nothing to deploy: no later
/// run is needed to carry its merge.
pub fn is_healthy(run: &RunFacts) -> bool {
    is_success(run) || is_nothing_to_deploy(run)
}

fn conclusion_of(job: &JobFacts) -> Option<&str> {
    job.conclusion.as_deref()
}

/// Every job `success`, with both deploy jobs present (an empty run, such as a
/// startup failure, is not a success).
fn is_success(run: &RunFacts) -> bool {
    run.jobs.iter().all(|j| conclusion_of(j) == Some("success"))
        && job_conclusion(run, BUILD) == Some("success")
        && job_conclusion(run, DEPLOY) == Some("success")
}

/// Only `Build for deploy` and `Deploy to Railway` skipped, the rest `success`.
fn is_nothing_to_deploy(run: &RunFacts) -> bool {
    let skipped = |j: &JobFacts| j.name == BUILD || j.name == DEPLOY;
    run.jobs.iter().any(skipped) && run.jobs.iter().all(|j| conclusion_of(j) == Some(if skipped(j) { "skipped" } else { "success" }))
}

fn job_conclusion<'a>(run: &'a RunFacts, name: &str) -> Option<&'a str> {
    run.jobs.iter().find(|j| j.name == name).and_then(conclusion_of)
}

/// The reason a completed run is not a success: its first job that did not
/// succeed (a `skipped` one only when it is among `required`).
fn bad_job(run: &RunFacts, required: &[&str]) -> Option<String> {
    let bad = run.jobs.iter().find(|j| match conclusion_of(j) {
        Some("success") => false,
        Some("skipped") => required.contains(&j.name.as_str()),
        _ => true,
    });
    if let Some(j) = bad {
        return Some(format!("{}: {}, {}", j.name, conclusion_of(j).unwrap_or("no conclusion"), run.url));
    }
    if let Some(name) = required.iter().find(|name| job_conclusion(run, name).is_none()) {
        return Some(format!("{name}: not run, {}", run.url));
    }
    None
}

fn judge_postsubmit(run: &RunFacts, m: &MergeFacts, now: i64, window_secs: i64) -> DeployVerdict {
    if is_success(run) {
        return DeployVerdict::Ready(Deployed::Deployed { url: run.url.clone(), note: None });
    }
    if is_nothing_to_deploy(run) {
        return nothing(&run.url);
    }
    let cancelled = job_conclusion(run, DEPLOY) == Some("cancelled");
    if let Some(later) = followed(run, m) {
        let why = if cancelled { format!("{DEPLOY} cancelled") } else { bad_job(run, &[BUILD, DEPLOY]).unwrap_or_else(|| "did not succeed".into()) };
        // A cancelled deploy's later run is timed from the merge; after a
        // cleared failure the merge's window is long gone, so the
        // person's fix is timed from its own start.
        let since = if cancelled { m.merged_at } else { later.created_at };
        return judge_later(later, run, &why, since, now, window_secs);
    }
    // A person cleared the failure, but the run that carries the merge is not there yet: the merge's own failure was already
    // handed back, and it is not judged again until the fix has reached `main` and run.
    if m.after_cleared_failure && !cancelled {
        return DeployVerdict::Pending("waiting for a run after the cleared failure".to_string());
    }
    DeployVerdict::Failed(bad_job(run, &[BUILD, DEPLOY]).unwrap_or_else(|| format!("run: unsuccessful, {}", run.url)))
}

/// A later run that carries this merge too: its result is the merge's, naming
/// both runs.
fn judge_later(later: &RunFacts, own: &RunFacts, why: &str, since: i64, now: i64, window_secs: i64) -> DeployVerdict {
    let later = match watch(Some(later), since, now, window_secs) {
        Ok(run) => run,
        Err(verdict) => return verdict,
    };
    if let Some(reason) = bad_job(later, &[BUILD, DEPLOY]) {
        return DeployVerdict::Failed(format!("{reason} (own run {}: {why})", own.url));
    }
    DeployVerdict::Ready(Deployed::Deployed { url: later.url.clone(), note: Some(format!("deployed with the run {} (own run {}: {why})", later.url, own.url)) })
}

/// One issue merged and waiting for its deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub key: IssueKey,
    pub labels: Vec<String>,
    pub merge_sha: String,
    /// The issue's own PR.
    pub pr: u64,
    /// The integration PR the issue was merged through, if any.
    pub batch_pr: Option<u64>,
    /// The issue has a `Factory · handed back` (deploy) record.
    pub handed_back_deploy: bool,
}

/// The issues of one merge commit: one merge, one deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub merge_sha: String,
    /// The integration PR, else the issue's own.
    pub pr: u64,
    pub issues: Vec<IssueKey>,
    /// A person made `main` green again after the deploy failed.
    pub after_cleared_failure: bool,
}

/// A group that is not watched, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub merge_sha: String,
    pub why: String,
}

/// The groups to watch and the groups held back: candidates grouped by merge
/// commit, in the order each sha first appears. A group with a `deploy_failed`
/// issue waits, and so does one whose every issue carries a waiting label.
pub fn partition(c: &[Candidate], deploy_failed: &str, wait_labels: &[String]) -> (Vec<Group>, Vec<Held>) {
    let mut by_sha: Vec<(&str, Vec<&Candidate>)> = Vec::new();
    for cand in c {
        match by_sha.iter_mut().find(|(sha, _)| *sha == cand.merge_sha) {
            Some((_, members)) => members.push(cand),
            None => by_sha.push((&cand.merge_sha, vec![cand])),
        }
    }
    let has = |cand: &Candidate, label: &str| cand.labels.iter().any(|l| l == label);
    let (mut watch, mut held) = (Vec::new(), Vec::new());
    for (sha, m) in by_sha {
        let why = if m.iter().any(|i| has(i, deploy_failed)) {
            Some(format!("held by the label {deploy_failed}"))
        } else if m.iter().all(|i| wait_labels.iter().any(|w| has(i, w))) {
            Some(format!("held by a waiting label ({})", wait_labels.join(", ")))
        } else {
            None
        };
        match why {
            Some(why) => held.push(Held { merge_sha: sha.to_string(), why }),
            None => watch.push(Group {
                merge_sha: sha.to_string(),
                pr: m[0].batch_pr.unwrap_or(m[0].pr),
                issues: m.iter().map(|i| i.key.clone()).collect(),
                after_cleared_failure: m.iter().any(|i| i.handed_back_deploy),
            }),
        }
    }
    (watch, held)
}

/// The groups to watch; see `partition`.
#[cfg(test)]
pub fn groups(c: &[Candidate], deploy_failed: &str, wait_labels: &[String]) -> Vec<Group> {
    partition(c, deploy_failed, wait_labels).0
}

#[cfg(test)]
mod tests {
    use super::*;

    const MERGED: i64 = 1_000_000;
    const WINDOW: i64 = 7200;

    /// The judgement with the default window of 120 minutes.
    fn judge(m: &MergeFacts, now: i64) -> DeployVerdict {
        super::judge(m, now, WINDOW)
    }

    fn job(name: &str, conclusion: &str) -> JobFacts {
        JobFacts { name: name.into(), conclusion: Some(conclusion.into()) }
    }

    fn run(id: u64, jobs: Vec<JobFacts>) -> RunFacts {
        let ok = jobs.iter().all(|j| j.conclusion.as_deref() != Some("failure"));
        RunFacts {
            id,
            url: format!("https://runs/{id}"),
            status: RunStatus::Completed,
            conclusion: Some(if ok { "success" } else { "failure" }.into()),
            created_at: MERGED + 60,
            jobs,
        }
    }

    fn deploying(id: u64, deploy: &str) -> RunFacts {
        run(id, vec![job("Changes", "success"), job("Build for deploy", "success"), job("Deploy to Railway", deploy)])
    }

    fn running(id: u64) -> RunFacts {
        RunFacts { status: RunStatus::InProgress, conclusion: None, jobs: vec![], ..run(id, vec![]) }
    }

    fn merge() -> MergeFacts {
        MergeFacts {
            merge_sha: "abc".into(),
            merged_at: MERGED,
            changes_website: false,
            docs_only: false,
            postsubmit: Some(deploying(1, "success")),
            docs: None,
            later_deploying: None,
            after_cleared_failure: false,
            commit_url: "https://commit/abc".into(),
        }
    }

    fn at(offset: i64) -> i64 {
        MERGED + offset
    }

    fn failed_reason(v: DeployVerdict) -> String {
        match v {
            DeployVerdict::Failed(r) => r,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn all_jobs_success_is_deployed() {
        assert_eq!(judge(&merge(), at(600)), DeployVerdict::Ready(Deployed::Deployed { url: "https://runs/1".into(), note: None }));
    }

    #[test]
    fn build_and_deploy_skipped_is_nothing_to_deploy() {
        let mut m = merge();
        m.postsubmit = Some(run(1, vec![job("Changes", "success"), job("Build for deploy", "skipped"), job("Deploy to Railway", "skipped")]));
        assert_eq!(judge(&m, at(600)), DeployVerdict::Ready(Deployed::NothingToDeploy { url: "https://runs/1".into() }));
    }

    #[test]
    fn a_failed_job_names_the_job_and_the_run_url() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "failure"));
        let reason = failed_reason(judge(&m, at(600)));
        assert_eq!(reason, "Deploy to Railway: failure, https://runs/1");
    }

    #[test]
    fn a_cancelled_deploy_follows_the_later_run_and_names_both() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "cancelled"));
        m.later_deploying = Some(deploying(2, "success"));
        match judge(&m, at(600)) {
            DeployVerdict::Ready(Deployed::Deployed { url, note: Some(note) }) => {
                assert_eq!(url, "https://runs/2");
                assert!(note.contains("https://runs/1") && note.contains("https://runs/2"), "{note}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_failed_later_run_is_a_failed_deploy() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "cancelled"));
        m.later_deploying = Some(deploying(2, "failure"));
        let reason = failed_reason(judge(&m, at(600)));
        assert!(reason.contains("Deploy to Railway") && reason.contains("https://runs/2"), "{reason}");
    }

    #[test]
    fn no_run_within_120_minutes_is_pending_and_after_is_no_run() {
        let mut m = merge();
        m.postsubmit = None;
        assert!(matches!(judge(&m, at(WINDOW - 1)), DeployVerdict::Pending(_)));
        let reason = failed_reason(judge(&m, at(WINDOW)));
        assert!(reason.contains("no run"), "{reason}");
    }

    #[test]
    fn the_window_is_what_the_setting_says() {
        let mut m = merge();
        m.postsubmit = Some(running(1));
        let ten_minutes = 600;
        assert!(matches!(super::judge(&m, at(ten_minutes - 1), ten_minutes), DeployVerdict::Pending(_)));
        let reason = failed_reason(super::judge(&m, at(ten_minutes), ten_minutes));
        assert!(reason.contains("timed out"), "{reason}");
        // The same moment is still within a longer window.
        assert!(matches!(super::judge(&m, at(ten_minutes), 2 * ten_minutes), DeployVerdict::Pending(_)));
        let mut none = merge();
        none.postsubmit = None;
        assert!(matches!(super::judge(&none, at(ten_minutes - 1), ten_minutes), DeployVerdict::Pending(_)));
        assert!(failed_reason(super::judge(&none, at(ten_minutes), ten_minutes)).contains("no run"));
    }

    #[test]
    fn a_run_still_going_is_pending_until_120_minutes_then_timed_out() {
        let mut m = merge();
        m.postsubmit = Some(running(1));
        assert!(matches!(judge(&m, at(WINDOW - 1)), DeployVerdict::Pending(_)));
        let reason = failed_reason(judge(&m, at(WINDOW)));
        assert!(reason.contains("timed out") && reason.contains("https://runs/1"), "{reason}");
    }

    #[test]
    fn docs_alone_outside_website_has_no_run_and_is_nothing_to_deploy_at_the_commit_url() {
        let mut m = merge();
        m.docs_only = true;
        m.postsubmit = None;
        assert_eq!(judge(&m, at(10)), DeployVerdict::Ready(Deployed::NothingToDeploy { url: "https://commit/abc".into() }));
    }

    #[test]
    fn a_website_change_also_needs_the_docs_deploy_job_to_succeed() {
        let mut m = merge();
        m.changes_website = true;
        m.docs = None;
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Pending(_)));
        m.docs = Some(running(5));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Pending(_)));
        m.docs = Some(run(5, vec![job("Deploy the documentation", "failure")]));
        let reason = failed_reason(judge(&m, at(600)));
        assert!(reason.contains("Deploy the documentation") && reason.contains("https://runs/5"), "{reason}");
        m.docs = Some(run(5, vec![job("Deploy the documentation", "success")]));
        assert_eq!(judge(&m, at(600)), DeployVerdict::Ready(Deployed::Deployed { url: "https://runs/1".into(), note: None }));
    }

    #[test]
    fn a_completed_run_with_no_jobs_is_failed() {
        let mut m = merge();
        m.postsubmit = Some(run(1, vec![]));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Failed(_)));
    }

    #[test]
    fn a_run_without_the_deploy_job_is_failed_naming_it() {
        let mut m = merge();
        m.postsubmit = Some(run(1, vec![job("Changes", "success"), job("Build for deploy", "success")]));
        assert_eq!(failed_reason(judge(&m, at(600))), "Deploy to Railway: not run, https://runs/1");
    }

    #[test]
    fn a_missing_required_job_names_the_first_missing_one() {
        let r = run(1, vec![job("Build for deploy", "success")]);
        assert_eq!(bad_job(&r, &[BUILD, DEPLOY]).as_deref(), Some("Deploy to Railway: not run, https://runs/1"));
    }

    #[test]
    fn a_website_only_merge_is_judged_from_the_docs_run_alone() {
        let mut m = merge();
        m.docs_only = true;
        m.changes_website = true;
        m.postsubmit = None;
        m.docs = Some(run(5, vec![job("Deploy the documentation", "success")]));
        assert_eq!(judge(&m, at(600)), DeployVerdict::Ready(Deployed::Deployed { url: "https://runs/5".into(), note: None }));
        m.docs = None;
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Pending(_)));
    }

    #[test]
    fn nothing_to_deploy_with_a_successful_docs_job_is_deployed_at_the_docs_run_url() {
        let mut m = merge();
        m.changes_website = true;
        m.postsubmit = Some(run(1, vec![job("Changes", "success"), job("Build for deploy", "skipped"), job("Deploy to Railway", "skipped")]));
        m.docs = Some(run(5, vec![job("Deploy the documentation", "success")]));
        assert_eq!(judge(&m, at(600)), DeployVerdict::Ready(Deployed::Deployed { url: "https://runs/5".into(), note: None }));
    }

    #[test]
    fn a_cancelled_deploy_with_no_later_run_is_failed() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "cancelled"));
        let reason = failed_reason(judge(&m, at(600)));
        assert_eq!(reason, "Deploy to Railway: cancelled, https://runs/1");
    }

    #[test]
    fn a_later_run_still_going_is_pending() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "cancelled"));
        m.later_deploying = Some(running(2));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Pending(_)));
    }

    #[test]
    fn after_a_cleared_failure_the_newest_later_run_is_taken_when_this_runs_failed() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "failure"));
        m.later_deploying = Some(deploying(3, "success"));
        m.after_cleared_failure = true;
        match judge(&m, at(600)) {
            DeployVerdict::Ready(Deployed::Deployed { url, note: Some(note) }) => {
                assert_eq!(url, "https://runs/3");
                assert!(note.contains("https://runs/1") && note.contains("https://runs/3"), "{note}");
            }
            other => panic!("unexpected {other:?}"),
        }
        m.after_cleared_failure = false;
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Failed(_)));
    }

    #[test]
    fn after_a_cleared_failure_a_later_run_still_going_is_pending_though_the_merge_window_has_passed() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "failure"));
        let started = MERGED + 3 * WINDOW;
        m.later_deploying = Some(RunFacts { created_at: started, ..running(3) });
        m.after_cleared_failure = true;
        // Long after the merge's own 120 minutes, but the fix's run has only just begun.
        assert!(matches!(judge(&m, started + 600), DeployVerdict::Pending(_)));
        assert!(matches!(judge(&m, started + WINDOW - 1), DeployVerdict::Pending(_)));
        // Its own 120 minutes, from its own start.
        let reason = failed_reason(judge(&m, started + WINDOW));
        assert!(reason.contains("timed out") && reason.contains("https://runs/3"), "{reason}");
    }

    #[test]
    fn a_cleared_failure_with_no_later_run_waits_for_one() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "failure"));
        m.after_cleared_failure = true;
        // The person cleared the failure; the fix has not reached `main` yet: nothing is judged, nothing handed back again.
        for later in [0, 600, 5 * WINDOW] {
            match judge(&m, at(later)) {
                DeployVerdict::Pending(why) => assert!(why.contains("waiting for a run after the cleared failure"), "{why}"),
                other => panic!("{other:?}"),
            }
        }
        // Without the clearing the own run's failure stands.
        m.after_cleared_failure = false;
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Failed(_)));
        // A cancelled deploy with no later run is still a failure, as before.
        m.after_cleared_failure = true;
        m.postsubmit = Some(deploying(1, "cancelled"));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Failed(_)));
        // The fix's run, once there, decides: its failure fails, its success deploys.
        m.postsubmit = Some(deploying(1, "failure"));
        m.later_deploying = Some(deploying(3, "failure"));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Failed(_)));
        m.later_deploying = Some(deploying(3, "success"));
        assert!(matches!(judge(&m, at(600)), DeployVerdict::Ready(Deployed::Deployed { .. })));
    }

    #[test]
    fn a_cancelled_deploys_later_run_is_still_timed_from_the_merge() {
        let mut m = merge();
        m.postsubmit = Some(deploying(1, "cancelled"));
        m.later_deploying = Some(RunFacts { created_at: MERGED + WINDOW + 50, ..running(3) });
        let reason = failed_reason(judge(&m, at(WINDOW + 100)));
        assert!(reason.contains("timed out"), "{reason}");
    }

    fn key(n: u32) -> IssueKey {
        IssueKey { repo: "cityloom".into(), identifier: format!("CLM-{n}") }
    }

    fn candidate(n: u32, sha: &str, pr: u64) -> Candidate {
        Candidate { key: key(n), labels: vec![], merge_sha: sha.into(), pr, batch_pr: None, handed_back_deploy: false }
    }

    const WAITING: &str = "needs-human";

    fn waits() -> Vec<String> {
        vec![WAITING.to_string()]
    }

    #[test]
    fn two_issues_of_one_batch_are_one_group_with_the_integration_pr() {
        let mut a = candidate(1, "m1", 11);
        let mut b = candidate(2, "m1", 12);
        a.batch_pr = Some(99);
        b.batch_pr = Some(99);
        let other = candidate(3, "m2", 13);
        let g = groups(&[a, other, b], "deploy-failed", &waits());
        assert_eq!(g.len(), 2);
        assert_eq!(g[0], Group { merge_sha: "m1".into(), pr: 99, issues: vec![key(1), key(2)], after_cleared_failure: false });
        assert_eq!(g[1], Group { merge_sha: "m2".into(), pr: 13, issues: vec![key(3)], after_cleared_failure: false });
    }

    #[test]
    fn held_groups_are_reported_with_the_reason() {
        let mut a = candidate(1, "m1", 11);
        a.labels = vec!["deploy-failed".into()];
        let mut b = candidate(2, "m2", 12);
        b.labels = vec![WAITING.into()];
        let free = candidate(3, "m3", 13);
        let (watch, held) = partition(&[a, b, free], "deploy-failed", &waits());
        assert_eq!(watch.iter().map(|g| g.merge_sha.as_str()).collect::<Vec<_>>(), ["m3"]);
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].merge_sha, "m1");
        assert!(held[0].why.contains("deploy-failed"), "{held:?}");
        assert_eq!(held[1].merge_sha, "m2");
        assert!(held[1].why.contains(WAITING), "{held:?}");
    }

    #[test]
    fn a_group_with_a_deploy_failed_label_waits() {
        let mut a = candidate(1, "m1", 11);
        a.labels = vec!["deploy-failed".into()];
        let b = candidate(2, "m1", 11);
        assert!(groups(&[a, b], "deploy-failed", &waits()).is_empty());
    }

    #[test]
    fn a_group_whose_every_issue_carries_a_waiting_label_waits() {
        let mut a = candidate(1, "m1", 11);
        let mut b = candidate(2, "m1", 11);
        a.labels = vec![WAITING.into()];
        b.labels = vec![WAITING.into()];
        assert!(groups(&[a, b], "deploy-failed", &waits()).is_empty());
    }

    #[test]
    fn a_group_with_one_waiting_label_and_one_free_issue_is_watched_with_both() {
        let mut a = candidate(1, "m1", 11);
        a.labels = vec![WAITING.into()];
        let b = candidate(2, "m1", 11);
        let g = groups(&[a, b], "deploy-failed", &waits());
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].issues, vec![key(1), key(2)]);
    }

    #[test]
    fn a_handed_back_group_with_no_deploy_failed_label_left_is_after_a_cleared_failure() {
        let mut a = candidate(1, "m1", 11);
        a.handed_back_deploy = true;
        let b = candidate(2, "m1", 11);
        let g = groups(&[a, b], "deploy-failed", &waits());
        assert_eq!(g.len(), 1);
        assert!(g[0].after_cleared_failure);
        let fresh = groups(&[candidate(3, "m2", 13)], "deploy-failed", &waits());
        assert!(!fresh[0].after_cleared_failure);
    }
}
