//! Where an issue is: "Where an issue is" in the factory's README, steps 1 to 10. That README left this repository with the old
//! scripts: `git show f3a7ddc:scripts/factory/README.md` has it, and it is what "the factory's README" means elsewhere.

use crate::facts::IssueFacts;
use crate::record::{Flow, Record, RecordKind, Verdict};
use crate::trust::Trust;

/// The names `place` compares an issue's state and labels with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceConfig {
    pub intake: String,
    pub fallback: Vec<String>,
    pub working: String,
    pub review: String,
    /// The closed states: Done, Canceled and Duplicate.
    pub closed: Vec<String>,
    /// The needs-review, needs-setup, deploy-failed and blocked labels.
    pub wait_labels: Vec<String>,
    /// `linear.states.planReview`: the state a work item waits in for its plan's approval; `None` when not configured.
    pub plan_review: Option<String>,
    /// `linear.states.handedBack`: the state a handed-back work item waits in; `None` when not configured.
    pub handed_back: Option<String>,
    /// The feature work item's statuses (`linear.states.ideating` and the four after it); `None` while `[feature]` is not
    /// configured, and then no work item is placed by a feature status.
    pub feature: Option<FeatureStates>,
    /// `linear.states.bugReview`: the state a bug an exploratory run found waits in for a person to judge; `None` while
    /// `[explore]` is not configured.
    pub bug_review: Option<String>,
}

/// The names of the five statuses a feature work item moves through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureStates {
    /// Kiln has work to do on the item (ask, write, review, fix).
    pub ideating: String,
    /// A person answers the questions.
    pub needs_answers: String,
    /// A person approves the specification.
    pub spec_review: String,
    /// The specification is approved; Kiln breaks it down.
    pub spec_approved: String,
    /// Its tasks are in the delivery line.
    pub in_delivery: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Closed,
    WatchDeploy,
    WaitingForPerson,
    /// The plan is posted and waits for a person to approve it (the `plan_review` state).
    AwaitPlanApproval,
    /// A bug an exploratory run found, waiting in the `bug_review` state for a person to judge it.
    BugReview,
    /// A feature work item in its `ideating` status: Kiln asks, writes or reviews.
    FeatureIdeating,
    /// A feature work item in `needs_answers`: a person answers the questions.
    FeatureAwaitAnswers,
    /// A feature work item in `spec_review`: a person approves the specification.
    FeatureAwaitSpecApproval,
    /// A feature work item in `spec_approved`: Kiln breaks the specification into tasks.
    FeatureBreakdown,
    /// A feature work item in `in_delivery`: its tasks are in the line.
    FeatureInDelivery,
    InReview,
    RejectedNotBuilt {
        k: u32,
    },
    FindingsAtHead,
    ReviewOwed,
    Prepare,
    EvidenceAndPr,
    Review,
    BuildImplement,
    BuildFromPlan {
        gate_first: bool,
    },
    MakeWorktree,
    Plan,
    TriageQueue,
    Unplaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loop {
    Intake,
    Implement,
    Merge,
    Deploy,
    Feature,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub place: Place,
    pub owner: Loop,
}

/// Where the issue is: the first of the steps in the factory's README that holds.
pub fn place(f: &IssueFacts, cfg: &PlaceConfig, trust: &Trust) -> Placement {
    let counted: Vec<&Record> = f.records.iter().filter(|r| trust.counts(r)).collect();
    let waiting = f.labels.iter().any(|l| cfg.wait_labels.contains(l));

    // 1. A merged PR without a `deployed` record is watched; otherwise a
    // closed issue is done.
    let deployed = counted.iter().any(|r| matches!(r.kind, RecordKind::Deployed { .. }));
    if f.merged_pr && !deployed && !waiting {
        return placed(Place::WatchDeploy, Loop::Deploy);
    }
    if cfg.closed.contains(&f.state) {
        return placed(Place::Closed, Loop::None);
    }

    // 2. A label that waits for a person, or the state that holds a plan for approval or a hand-back.
    if waiting {
        return placed(Place::WaitingForPerson, Loop::None);
    }
    if cfg.plan_review.as_ref() == Some(&f.state) {
        return placed(Place::AwaitPlanApproval, Loop::None);
    }
    if cfg.handed_back.as_ref() == Some(&f.state) {
        return placed(Place::WaitingForPerson, Loop::None);
    }
    if cfg.bug_review.as_ref() == Some(&f.state) {
        return placed(Place::BugReview, Loop::None);
    }

    // 2b. A feature work item is placed by its status, and one that carries a `request` record never reaches the build steps:
    // outside the feature statuses it is no one's, wherever a person moved it.
    if let Some(place) = cfg.feature.as_ref().and_then(|fs| feature_place(&f.state, fs)) {
        return place;
    }
    if counted.iter().any(|r| matches!(r.kind, RecordKind::Request)) {
        return placed(Place::Unplaced, Loop::None);
    }

    // 3. An open factory PR.
    if let Some(pr) = f.pr.as_ref().filter(|pr| pr.open) {
        if f.state == cfg.review {
            return placed(Place::InReview, Loop::Merge);
        }
        if f.state == cfg.working {
            return placed(open_pr_in_working(f, &counted, &pr.head), Loop::Implement);
        }
    }

    // An open PR in any other state falls through to the build steps.
    place_build(f, cfg, &counted)
}

/// The place of a feature work item in one of its five statuses.
fn feature_place(state: &str, fs: &FeatureStates) -> Option<Placement> {
    match state {
        s if s == fs.ideating => Some(placed(Place::FeatureIdeating, Loop::Feature)),
        s if s == fs.needs_answers => Some(placed(Place::FeatureAwaitAnswers, Loop::None)),
        s if s == fs.spec_review => Some(placed(Place::FeatureAwaitSpecApproval, Loop::None)),
        s if s == fs.spec_approved => Some(placed(Place::FeatureBreakdown, Loop::Feature)),
        s if s == fs.in_delivery => Some(placed(Place::FeatureInDelivery, Loop::Feature)),
        _ => None,
    }
}

/// Steps 4 to 10.
fn place_build(f: &IssueFacts, cfg: &PlaceConfig, counted: &[&Record]) -> Placement {
    let triage = latest(counted.iter().copied().filter(|r| matches!(r.kind, RecordKind::TriageFeasible { .. })));
    let flow = match triage.map(|r| &r.kind) {
        Some(RecordKind::TriageFeasible { flow }) => *flow,
        _ => Flow::Code,
    };
    let has = |pred: fn(&RecordKind) -> bool| counted.iter().any(|r| pred(&r.kind));
    let plan = has(|k| matches!(k, RecordKind::Plan));

    if let Some(wt) = &f.worktree {
        let green_at = |sha: &str| {
            counted.iter().any(|r| match (&r.kind, flow) {
                (RecordKind::Green { sha: s, .. }, Flow::Code) | (RecordKind::Docs { sha: s }, Flow::Docs) | (RecordKind::Tests { sha: s }, Flow::Tests) => {
                    s == sha
                }
                _ => false,
            })
        };
        let green_at_head = green_at(&wt.head);

        // 4. A green record at the HEAD, and the latest review at that HEAD
        // passes.
        let review_at_head = latest(counted.iter().copied().filter(|r| matches!(&r.kind, RecordKind::Review { sha, .. } if *sha == wt.head)));
        if green_at_head && matches!(review_at_head, Some(Record { kind: RecordKind::Review { verdict: Verdict::Pass, .. }, .. })) {
            return placed(Place::EvidenceAndPr, Loop::Implement);
        }

        // 5. A green record at the HEAD.
        if green_at_head {
            return placed(Place::Review, Loop::Implement);
        }

        // 6. Code flow: a red record in the history, or, after a rebase, the
        // trailer beside a red record of the old commit. The trailer alone says
        // only that the test-writer committed: its gate is still to run (7).
        if flow == Flow::Code {
            let red_in_history = counted.iter().any(|r| matches!(&r.kind, RecordKind::Red { sha } if wt.history.contains(sha)));
            if red_in_history || (wt.red_trailer && has(|k| matches!(k, RecordKind::Red { .. }))) {
                return placed(Place::BuildImplement, Loop::Implement);
            }
        }

        // 7. A worktree and a plan. Commits after the base that their
        // gate has not recorded are gated first.
        if plan {
            let gate_first = wt.commits_after_base
                && match flow {
                    Flow::Code => !has(|k| matches!(k, RecordKind::Red { .. })),
                    // The HEAD has no docs (tests) record: step 5 did not hold.
                    Flow::Docs | Flow::Tests => true,
                };
            return placed(Place::BuildFromPlan { gate_first }, Loop::Implement);
        }
    }

    // 8. A plan, and no worktree.
    if plan {
        return placed(Place::MakeWorktree, Loop::Implement);
    }

    // 9. A feasible triage.
    if triage.is_some() {
        return placed(Place::Plan, Loop::Intake);
    }

    // 10. The intake state or a fallback state.
    if f.state == cfg.intake || cfg.fallback.contains(&f.state) {
        return placed(Place::TriageQueue, Loop::Intake);
    }

    placed(Place::Unplaced, Loop::None)
}

fn placed(place: Place, owner: Loop) -> Placement {
    Placement { place, owner }
}

/// Records are ordered by `created_at`, ties by comment id, whatever order
/// they were listed in.
fn latest<'a>(records: impl Iterator<Item = &'a Record>) -> Option<&'a Record> {
    records.max_by(|a, b| (a.created_at, &a.comment_id).cmp(&(b.created_at, &b.comment_id)))
}

/// 3a to 3d, evaluated in that order; the first that holds says where it is.
fn open_pr_in_working(f: &IssueFacts, counted: &[&Record], head: &str) -> Place {
    // Any `deferred` comment, from anyone, stops 3a and 3c's rejection clause.
    let deferred = f.records.iter().any(|r| matches!(r.kind, RecordKind::Deferred { .. }));

    let latest_judgment = latest(counted.iter().copied().filter(|r| matches!(r.kind, RecordKind::Accepted { .. } | RecordKind::Rejected { .. })));
    let latest_review = latest(counted.iter().copied().filter(|r| matches!(r.kind, RecordKind::Review { .. })));

    // 3a. Rejected, not built.
    let unbuilt_rejection = match latest_judgment {
        Some(Record { kind: RecordKind::Rejected { k, .. }, .. }) if !deferred => {
            let built = counted.iter().any(|r| matches!(&r.kind, RecordKind::Green { fixes_rejection, .. } if fixes_rejection.contains(k)));
            (!built).then_some(*k)
        }
        _ => None,
    };
    if let Some(k) = unbuilt_rejection {
        return Place::RejectedNotBuilt { k };
    }

    // 3b. Findings at the head.
    let findings_for = latest_review.and_then(|r| match &r.kind {
        RecordKind::Review { verdict: Verdict::Findings, sha, .. } => Some(sha.as_str()),
        _ => None,
    });
    if findings_for == Some(head) {
        return Place::FindingsAtHead;
    }

    // 3c. A review owed: findings for an earlier head, or a rejection newer
    // than every review.
    let rejection_newer = !deferred
        && latest(counted.iter().copied().filter(|r| matches!(r.kind, RecordKind::Rejected { .. })))
            .is_some_and(|rej| latest_review.is_none_or(|rev| (rej.created_at, &rej.comment_id) > (rev.created_at, &rev.comment_id)));
    if findings_for.is_some() || rejection_newer {
        return Place::ReviewOwed;
    }

    // 3d. Otherwise.
    Place::Prepare
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{IssueKey, PrFacts, WorktreeFacts};
    use crate::record::{Comment, Flow, parse_record};

    const HEAD: &str = "head1";
    const OLD: &str = "old1";

    fn cfg() -> PlaceConfig {
        PlaceConfig {
            intake: "Todo".into(),
            fallback: vec!["Backlog".into()],
            working: "In Progress".into(),
            review: "In Review".into(),
            closed: vec!["Done".into(), "Canceled".into(), "Duplicate".into()],
            wait_labels: vec!["needsReview".into(), "needsSetup".into(), "deployFailed".into(), "blocked".into()],
            plan_review: None,
            handed_back: None,
            feature: None,
            bug_review: None,
        }
    }

    fn cfg_with_statuses() -> PlaceConfig {
        PlaceConfig { plan_review: Some("Plan Review".into()), handed_back: Some("Handed Back".into()), ..cfg() }
    }

    fn at_with_statuses(f: &IssueFacts) -> Placement {
        place(f, &cfg_with_statuses(), &trust())
    }

    #[test]
    fn a_work_item_in_plan_review_awaits_approval() {
        assert_eq!(at_with_statuses(&facts("Plan Review")), p(Place::AwaitPlanApproval, Loop::None));
        // Triaged and planned does not move it: the status holds it.
        let f = building("Plan Review", None, vec![triage(Flow::Code), plan()]);
        assert_eq!(at_with_statuses(&f), p(Place::AwaitPlanApproval, Loop::None));
    }

    #[test]
    fn a_work_item_in_handed_back_waits_for_a_person() {
        assert_eq!(at_with_statuses(&facts("Handed Back")), p(Place::WaitingForPerson, Loop::None));
        let f = open_pr("Handed Back");
        assert_eq!(at_with_statuses(&f), p(Place::WaitingForPerson, Loop::None));
    }

    #[test]
    fn a_wait_label_still_waits_in_working() {
        let mut f = facts("In Progress");
        f.labels = vec!["blocked".into()];
        assert_eq!(at_with_statuses(&f), p(Place::WaitingForPerson, Loop::None));
        assert_eq!(at(&f), p(Place::WaitingForPerson, Loop::None));
    }

    #[test]
    fn closed_beats_handed_back() {
        let mut cfg = cfg_with_statuses();
        cfg.closed.push("Handed Back".into());
        assert_eq!(place(&facts("Handed Back"), &cfg, &trust()), p(Place::Closed, Loop::None));
    }

    #[test]
    fn unset_statuses_leave_places_as_they_were() {
        assert_eq!(at(&facts("Plan Review")), p(Place::Unplaced, Loop::None));
        assert_eq!(at(&facts("Handed Back")), p(Place::Unplaced, Loop::None));
    }

    #[test]
    fn an_item_in_bug_review_waits_for_a_person() {
        let cfg = PlaceConfig { bug_review: Some("Bug review".into()), ..cfg_with_statuses() };
        assert_eq!(place(&facts("Bug review"), &cfg, &trust()), p(Place::BugReview, Loop::None));
        // A wait label still comes first, as for every other waiting status.
        let mut f = facts("Bug review");
        f.labels = vec!["blocked".into()];
        assert_eq!(place(&f, &cfg, &trust()), p(Place::WaitingForPerson, Loop::None));
    }

    #[test]
    fn bug_review_needs_the_status_configured() {
        assert_eq!(at_with_statuses(&facts("Bug review")), p(Place::Unplaced, Loop::None));
    }

    fn feature_states() -> FeatureStates {
        FeatureStates {
            ideating: "Ideating".into(),
            needs_answers: "Needs answers".into(),
            spec_review: "Spec review".into(),
            spec_approved: "Spec approved".into(),
            in_delivery: "In delivery".into(),
        }
    }

    fn cfg_with_feature() -> PlaceConfig {
        PlaceConfig { feature: Some(feature_states()), ..cfg_with_statuses() }
    }

    fn at_with_feature(f: &IssueFacts) -> Placement {
        place(f, &cfg_with_feature(), &trust())
    }

    fn request() -> Record {
        rec("rq", 1, "alex", RecordKind::Request)
    }

    #[test]
    fn an_item_in_each_feature_status_is_placed_by_its_status() {
        for (state, place, owner) in [
            ("Ideating", Place::FeatureIdeating, Loop::Feature),
            ("Needs answers", Place::FeatureAwaitAnswers, Loop::None),
            ("Spec review", Place::FeatureAwaitSpecApproval, Loop::None),
            ("Spec approved", Place::FeatureBreakdown, Loop::Feature),
            ("In delivery", Place::FeatureInDelivery, Loop::Feature),
        ] {
            // With no record at all (a request not yet copied), and with the request record.
            assert_eq!(at_with_feature(&facts(state)), p(place, owner), "{state}");
            let mut f = facts(state);
            f.records = vec![request()];
            assert_eq!(at_with_feature(&f), p(place, owner), "{state} with a request record");
        }
    }

    #[test]
    fn feature_places_need_the_statuses_configured() {
        for state in ["Ideating", "Needs answers", "Spec review", "Spec approved", "In delivery"] {
            assert_eq!(at_with_statuses(&facts(state)), p(Place::Unplaced, Loop::None), "{state}");
        }
        // The rows that were there are the same with the statuses configured.
        for f in [facts("Todo"), facts("Backlog"), open_pr("In Progress"), open_pr("In Review"), facts("Plan Review"), facts("Handed Back"), facts("Done")] {
            assert_eq!(at_with_statuses(&f), at_with_feature(&f));
        }
    }

    #[test]
    fn a_feature_item_in_handed_back_waits_for_a_person() {
        let mut f = facts("Handed Back");
        f.records = vec![request()];
        assert_eq!(at_with_feature(&f), p(Place::WaitingForPerson, Loop::None));
    }

    #[test]
    fn a_feature_item_with_a_wait_label_waits_for_a_person() {
        let mut f = facts("Ideating");
        f.labels = vec!["blocked".into()];
        assert_eq!(at_with_feature(&f), p(Place::WaitingForPerson, Loop::None));
    }

    #[test]
    fn an_item_with_a_request_record_outside_the_feature_statuses_is_unplaced_with_no_owner() {
        // Intake never takes it, wherever a person moved it, triaged and planned or not.
        for state in ["Todo", "Backlog", "In Progress", "In Review", "Whatever"] {
            let mut f = facts(state);
            f.records = vec![request()];
            assert_eq!(at_with_feature(&f), p(Place::Unplaced, Loop::None), "{state}");
            // Not even when the feature statuses are not configured.
            assert_eq!(at_with_statuses(&f), p(Place::Unplaced, Loop::None), "{state} unconfigured");
            f.records.extend([triage(Flow::Code), plan()]);
            assert_eq!(at_with_feature(&f), p(Place::Unplaced, Loop::None), "{state} triaged");
        }
        // An untrusted author's request record is no request.
        let mut f = facts("Todo");
        f.records = vec![rec("rq", 1, "mallory", RecordKind::Request)];
        assert_eq!(at_with_feature(&f), p(Place::TriageQueue, Loop::Intake));
    }

    #[test]
    fn a_feature_item_in_a_closed_state_is_closed() {
        for state in ["Done", "Canceled", "Duplicate"] {
            let mut f = facts(state);
            f.records = vec![request()];
            assert_eq!(at_with_feature(&f), p(Place::Closed, Loop::None), "{state}");
        }
    }

    fn trust() -> Trust {
        Trust::new(["alex".to_string()])
    }

    fn facts(state: &str) -> IssueFacts {
        IssueFacts {
            key: IssueKey { repo: "cityloom".into(), identifier: "CLM-7".into() },
            state: state.into(),
            labels: vec![],
            records: vec![],
            worktree: None,
            pr: None,
            merged_pr: false,
        }
    }

    fn open_pr(state: &str) -> IssueFacts {
        let mut f = facts(state);
        f.pr = Some(PrFacts { number: 9, open: true, head: HEAD.into() });
        f
    }

    fn rec(id: &str, at: i64, author: &str, kind: RecordKind) -> Record {
        Record { comment_id: id.into(), author: author.into(), created_at: at, kind }
    }

    fn review(id: &str, at: i64, verdict: Verdict, sha: &str) -> Record {
        rec(id, at, "alex", RecordKind::Review { k: 1, verdict, sha: sha.into() })
    }

    fn rejected(id: &str, at: i64, k: u32) -> Record {
        rec(id, at, "alex", RecordKind::Rejected { k, sha: OLD.into() })
    }

    fn green(id: &str, at: i64, sha: &str, fixes: Vec<u32>) -> Record {
        rec(id, at, "alex", RecordKind::Green { sha: sha.into(), fixes_rejection: fixes })
    }

    fn deferred(id: &str, at: i64, author: &str) -> Record {
        rec(id, at, author, RecordKind::Deferred { sha: String::new() })
    }

    fn p(place: Place, owner: Loop) -> Placement {
        Placement { place, owner }
    }

    fn at(f: &IssueFacts) -> Placement {
        place(f, &cfg(), &trust())
    }

    fn worktree(commits: bool, history: &[&str], trailer: bool) -> WorktreeFacts {
        WorktreeFacts {
            head: HEAD.into(),
            commits_after_base: commits,
            history: history.iter().map(|s| s.to_string()).collect(),
            red_trailer: trailer,
            head_is_red: false,
        }
    }

    fn building(state: &str, wt: Option<WorktreeFacts>, records: Vec<Record>) -> IssueFacts {
        let mut f = facts(state);
        f.worktree = wt;
        f.records = records;
        f
    }

    fn triage(flow: Flow) -> Record {
        rec("t", 1, "alex", RecordKind::TriageFeasible { flow })
    }

    fn plan() -> Record {
        rec("p", 2, "alex", RecordKind::Plan)
    }

    fn red(sha: &str) -> Record {
        rec("red", 3, "alex", RecordKind::Red { sha: sha.into() })
    }

    fn docs(sha: &str) -> Record {
        rec("d", 3, "alex", RecordKind::Docs { sha: sha.into() })
    }

    fn tests_rec(sha: &str) -> Record {
        rec("te", 3, "alex", RecordKind::Tests { sha: sha.into() })
    }

    fn at_head(f: &IssueFacts) -> Placement {
        at(f)
    }

    #[test]
    fn a_deployed_record_with_trailing_words_still_counts() {
        let body =
            "**Factory \u{b7} deployed** https://github.com/alandovskis/cityloom/actions/runs/46292014168 (nothing to deploy)\n\n#344 merged as `3b9266b1`.";
        let comment = Comment { id: "c1".into(), author: "alex".into(), created_at: 1, body: body.into() };
        let record = parse_record(&comment).expect("the deployed record parses");
        for state in ["Done", "In Review"] {
            let mut f = facts(state);
            f.merged_pr = true;
            f.records = vec![record.clone()];
            assert_ne!(at(&f).place, Place::WatchDeploy, "{state}");
        }
        let mut done = facts("Done");
        done.merged_pr = true;
        done.records = vec![record];
        assert_eq!(at(&done), p(Place::Closed, Loop::None));
    }

    #[test]
    fn placement_table() {
        let mut rows: Vec<(&str, IssueFacts, Placement)> = vec![];

        let mut merged = facts("Done");
        merged.merged_pr = true;
        rows.push(("merged without deployed", merged, p(Place::WatchDeploy, Loop::Deploy)));

        let mut merged_open_state = facts("In Review");
        merged_open_state.merged_pr = true;
        rows.push(("merged, whatever the state", merged_open_state, p(Place::WatchDeploy, Loop::Deploy)));

        let mut merged_wait = facts("In Progress");
        merged_wait.merged_pr = true;
        merged_wait.labels = vec!["blocked".into()];
        rows.push(("merged with a wait label", merged_wait, p(Place::WaitingForPerson, Loop::None)));

        let mut deployed = facts("Done");
        deployed.merged_pr = true;
        deployed.records = vec![rec("c1", 1, "alex", RecordKind::Deployed { url: "u".into() })];
        rows.push(("merged and deployed, closed", deployed, p(Place::Closed, Loop::None)));

        let mut deployed_by_stranger = facts("In Review");
        deployed_by_stranger.merged_pr = true;
        deployed_by_stranger.records = vec![rec("c1", 1, "mallory", RecordKind::Deployed { url: "u".into() })];
        rows.push(("a deployed record that does not count", deployed_by_stranger, p(Place::WatchDeploy, Loop::Deploy)));

        for name in ["Done", "Canceled", "Duplicate"] {
            rows.push((name, facts(name), p(Place::Closed, Loop::None)));
        }

        let mut closed_wait = facts("Done");
        closed_wait.labels = vec!["needsReview".into()];
        rows.push(("closed beats a wait label", closed_wait, p(Place::Closed, Loop::None)));

        for label in ["needsReview", "needsSetup", "deployFailed", "blocked"] {
            let mut f = open_pr("In Progress");
            f.labels = vec!["other".into(), label.into()];
            rows.push((label, f, p(Place::WaitingForPerson, Loop::None)));
        }

        rows.push(("open PR in review", open_pr("In Review"), p(Place::InReview, Loop::Merge)));

        let mut closed_pr = facts("In Review");
        closed_pr.pr = Some(PrFacts { number: 9, open: false, head: HEAD.into() });
        rows.push(("closed PR is not step 3", closed_pr, p(Place::Unplaced, Loop::None)));

        rows.push(("open PR in working, nothing else", open_pr("In Progress"), p(Place::Prepare, Loop::Implement)));

        let mut merged_wait_closed = facts("Done");
        merged_wait_closed.merged_pr = true;
        merged_wait_closed.labels = vec!["needsSetup".into()];
        rows.push(("merged, wait label, closed state", merged_wait_closed, p(Place::Closed, Loop::None)));

        rows.push(("open PR in another state continues to step 10", open_pr("Todo"), p(Place::TriageQueue, Loop::Intake)));
        let mut other_state = open_pr("Backlog");
        other_state.records = vec![triage(Flow::Code)];
        rows.push(("open PR in a fallback state, triaged: step 9 first", other_state, p(Place::Plan, Loop::Intake)));
        let mut other_planned = open_pr("Odd");
        other_planned.records = vec![triage(Flow::Code), plan()];
        rows.push(("open PR in another state, planned", other_planned, p(Place::MakeWorktree, Loop::Implement)));

        for (flow, green_rec) in [(Flow::Code, green("g", 4, HEAD, vec![])), (Flow::Docs, docs(HEAD)), (Flow::Tests, tests_rec(HEAD))] {
            let name = format!("{flow:?}");
            rows.push((
                leak(format!("{name}: green and a passing review")),
                building("In Progress", Some(worktree(true, &[], false)), vec![triage(flow), plan(), green_rec.clone(), review("r", 5, Verdict::Pass, HEAD)]),
                p(Place::EvidenceAndPr, Loop::Implement),
            ));
            rows.push((
                leak(format!("{name}: green, no review")),
                building("In Progress", Some(worktree(true, &[], false)), vec![triage(flow), plan(), green_rec.clone()]),
                p(Place::Review, Loop::Implement),
            ));
            rows.push((
                leak(format!("{name}: green, findings review")),
                building(
                    "In Progress",
                    Some(worktree(true, &[], false)),
                    vec![triage(flow), plan(), green_rec.clone(), review("r", 5, Verdict::Findings, HEAD)],
                ),
                p(Place::Review, Loop::Implement),
            ));
            rows.push((
                leak(format!("{name}: green, pass for another head")),
                building("In Progress", Some(worktree(true, &[], false)), vec![triage(flow), plan(), green_rec, review("r", 5, Verdict::Pass, OLD)]),
                p(Place::Review, Loop::Implement),
            ));
        }

        // A green of the wrong kind for the flow is not step 4 or 5.
        rows.push((
            "docs flow ignores green",
            building("In Progress", Some(worktree(true, &[], false)), vec![triage(Flow::Docs), plan(), green("g", 4, HEAD, vec![])]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "code flow ignores docs",
            building("In Progress", Some(worktree(true, &[], false)), vec![triage(Flow::Code), plan(), docs(HEAD)]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "green for an old head",
            building("In Progress", Some(worktree(true, &[OLD], false)), vec![triage(Flow::Code), plan(), red(OLD), green("g", 4, OLD, vec![])]),
            p(Place::BuildImplement, Loop::Implement),
        ));
        rows.push((
            "green from a stranger",
            building(
                "In Progress",
                Some(worktree(true, &[], false)),
                vec![triage(Flow::Code), plan(), rec("g", 4, "mallory", RecordKind::Green { sha: HEAD.into(), fixes_rejection: vec![] })],
            ),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));

        rows.push((
            "red in history",
            building("In Progress", Some(worktree(true, &[OLD, HEAD], false)), vec![triage(Flow::Code), plan(), red(OLD)]),
            p(Place::BuildImplement, Loop::Implement),
        ));
        rows.push((
            "red not in history, no trailer",
            building("In Progress", Some(worktree(true, &[HEAD], false)), vec![triage(Flow::Code), plan(), red(OLD)]),
            p(Place::BuildFromPlan { gate_first: false }, Loop::Implement),
        ));
        rows.push((
            "red in history in the docs flow",
            building("In Progress", Some(worktree(true, &[OLD], false)), vec![triage(Flow::Docs), plan(), red(OLD)]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "no triage record is the code flow",
            building("In Progress", Some(worktree(true, &[OLD], false)), vec![plan(), red(OLD)]),
            p(Place::BuildImplement, Loop::Implement),
        ));

        rows.push((
            "plan, commits, no red",
            building("In Progress", Some(worktree(true, &[], false)), vec![triage(Flow::Code), plan()]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "the red commit imported, its gate not recorded",
            building("In Progress", Some(worktree(true, &[HEAD], true)), vec![triage(Flow::Code), plan()]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "the red commit imported, a stranger's record of its gate",
            building(
                "In Progress",
                Some(worktree(true, &[HEAD], true)),
                vec![triage(Flow::Code), plan(), rec("r", 3, "mallory", RecordKind::Red { sha: HEAD.into() })],
            ),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "plan, no commits",
            building("In Progress", Some(worktree(false, &[], false)), vec![triage(Flow::Code), plan()]),
            p(Place::BuildFromPlan { gate_first: false }, Loop::Implement),
        ));
        rows.push((
            "docs: commits, docs record for an old head",
            building("In Progress", Some(worktree(true, &[], false)), vec![triage(Flow::Docs), plan(), docs(OLD)]),
            p(Place::BuildFromPlan { gate_first: true }, Loop::Implement),
        ));
        rows.push((
            "tests: no commits",
            building("In Progress", Some(worktree(false, &[], false)), vec![triage(Flow::Tests), plan()]),
            p(Place::BuildFromPlan { gate_first: false }, Loop::Implement),
        ));
        rows.push((
            "worktree without a plan",
            building("In Progress", Some(worktree(true, &[], false)), vec![triage(Flow::Code)]),
            p(Place::Plan, Loop::Intake),
        ));
        rows.push(("plan and no worktree", building("In Progress", None, vec![triage(Flow::Code), plan()]), p(Place::MakeWorktree, Loop::Implement)));
        rows.push(("feasible and no plan", building("Todo", None, vec![triage(Flow::Code)]), p(Place::Plan, Loop::Intake)));
        rows.push((
            "plan from a stranger",
            building("In Progress", None, vec![triage(Flow::Code), rec("p", 2, "mallory", RecordKind::Plan)]),
            p(Place::Plan, Loop::Intake),
        ));
        rows.push(("the intake state", facts("Todo"), p(Place::TriageQueue, Loop::Intake)));
        rows.push(("a fallback state", facts("Backlog"), p(Place::TriageQueue, Loop::Intake)));
        rows.push(("no known state", facts("Mystery"), p(Place::Unplaced, Loop::None)));

        for (name, f, want) in rows {
            assert_eq!(at(&f), want, "{name}");
        }
    }

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[test]
    fn an_issue_in_no_known_state_is_unplaced() {
        assert_eq!(at(&facts("Mystery")), p(Place::Unplaced, Loop::None));
    }

    #[test]
    fn a_rebased_branch_places_at_step_6() {
        // Review Focus 3: the red sha is gone from history after a rebase.
        let f = building("In Progress", Some(worktree(true, &[HEAD], true)), vec![triage(Flow::Code), plan(), red(OLD)]);
        assert_eq!(at_head(&f), p(Place::BuildImplement, Loop::Implement));
    }

    #[test]
    fn the_latest_triage_record_sets_the_flow() {
        let mut f = building(
            "In Progress",
            Some(worktree(true, &[], false)),
            vec![rec("t2", 9, "alex", RecordKind::TriageFeasible { flow: Flow::Docs }), plan(), docs(HEAD), triage(Flow::Code)],
        );
        assert_eq!(at(&f), p(Place::Review, Loop::Implement));
        f.records.reverse();
        assert_eq!(at(&f), p(Place::Review, Loop::Implement));
    }

    #[test]
    fn a_triage_from_a_stranger_does_not_set_the_flow() {
        let f = building(
            "In Progress",
            Some(worktree(true, &[], false)),
            vec![triage(Flow::Code), rec("t2", 9, "mallory", RecordKind::TriageFeasible { flow: Flow::Docs }), plan(), green("g", 4, HEAD, vec![])],
        );
        assert_eq!(at(&f), p(Place::Review, Loop::Implement));
    }

    #[test]
    fn rejection_not_built_comes_first() {
        let mut f = open_pr("In Progress");
        f.records = vec![green("g", 1, OLD, vec![]), review("r", 2, Verdict::Findings, HEAD), rejected("x", 3, 2)];
        assert_eq!(at(&f), p(Place::RejectedNotBuilt { k: 2 }, Loop::Implement));
    }

    #[test]
    fn a_green_with_the_fixes_line_builds_the_rejection() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 2), green("g", 2, HEAD, vec![1, 2])];
        // Built: 3a no longer holds. The rejection is newer than no review,
        // so it is a review owed.
        assert_eq!(at(&f), p(Place::ReviewOwed, Loop::Implement));
    }

    #[test]
    fn a_green_for_another_rejection_does_not_build_it() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 2), green("g", 2, HEAD, vec![1])];
        assert_eq!(at(&f), p(Place::RejectedNotBuilt { k: 2 }, Loop::Implement));
    }

    #[test]
    fn a_green_from_a_stranger_builds_nothing() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 2), rec("g", 2, "mallory", RecordKind::Green { sha: HEAD.into(), fixes_rejection: vec![2] })];
        assert_eq!(at(&f), p(Place::RejectedNotBuilt { k: 2 }, Loop::Implement));
    }

    #[test]
    fn a_rejection_from_a_stranger_does_not_count() {
        let mut f = open_pr("In Progress");
        f.records = vec![rec("x", 1, "mallory", RecordKind::Rejected { k: 2, sha: OLD.into() })];
        assert_eq!(at(&f), p(Place::Prepare, Loop::Implement));
    }

    #[test]
    fn a_later_accepted_ends_the_rejection() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 2), rec("a", 2, "alex", RecordKind::Accepted { sha: HEAD.into() })];
        // 3c's rejection clause: a rejected record newer than every review
        // (there is none) still holds, accepted or not.
        assert_eq!(at(&f), p(Place::ReviewOwed, Loop::Implement));
    }

    #[test]
    fn a_deferred_comment_from_anyone_blocks_3a_and_3c() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 2), deferred("d", 2, "mallory")];
        assert_eq!(at(&f), p(Place::Prepare, Loop::Implement));

        // Not 3b: a findings review at the head is still built.
        f.records.push(review("r", 3, Verdict::Findings, HEAD));
        assert_eq!(at(&f), p(Place::FindingsAtHead, Loop::Implement));

        // Not the findings clause of 3c either.
        f.records = vec![deferred("d", 2, "mallory"), review("r", 3, Verdict::Findings, OLD)];
        assert_eq!(at(&f), p(Place::ReviewOwed, Loop::Implement));
    }

    #[test]
    fn findings_at_the_head_is_3b() {
        let mut f = open_pr("In Progress");
        f.records = vec![review("r", 1, Verdict::Findings, HEAD)];
        assert_eq!(at(&f), p(Place::FindingsAtHead, Loop::Implement));
    }

    #[test]
    fn only_the_latest_review_is_read() {
        let mut f = open_pr("In Progress");
        f.records = vec![review("r1", 1, Verdict::Findings, HEAD), review("r2", 2, Verdict::Pass, HEAD)];
        assert_eq!(at(&f), p(Place::Prepare, Loop::Implement));
    }

    #[test]
    fn a_review_from_a_stranger_does_not_count() {
        let mut f = open_pr("In Progress");
        f.records = vec![rec("r", 1, "mallory", RecordKind::Review { k: 1, verdict: Verdict::Findings, sha: HEAD.into() })];
        assert_eq!(at(&f), p(Place::Prepare, Loop::Implement));
    }

    #[test]
    fn findings_for_an_earlier_head_is_3c() {
        let mut f = open_pr("In Progress");
        f.records = vec![review("r", 1, Verdict::Findings, OLD)];
        assert_eq!(at(&f), p(Place::ReviewOwed, Loop::Implement));
    }

    #[test]
    fn a_rejection_newer_than_every_review_is_3c() {
        let mut f = open_pr("In Progress");
        // Built (the green carries the fix), so 3a does not hold.
        f.records = vec![review("r", 1, Verdict::Pass, HEAD), rejected("x", 2, 3), green("g", 3, HEAD, vec![3])];
        assert_eq!(at(&f), p(Place::ReviewOwed, Loop::Implement));
    }

    #[test]
    fn a_review_newer_than_the_rejection_is_not_3c() {
        let mut f = open_pr("In Progress");
        f.records = vec![rejected("x", 1, 3), green("g", 2, HEAD, vec![3]), review("r", 3, Verdict::Pass, HEAD)];
        assert_eq!(at(&f), p(Place::Prepare, Loop::Implement));
    }

    #[test]
    fn place_is_deterministic_over_record_order() {
        let mut f = open_pr("In Progress");
        // Equal timestamps: the comment id breaks the tie.
        f.records = vec![
            rejected("a", 5, 1),
            rec("b", 5, "alex", RecordKind::Accepted { sha: HEAD.into() }),
            review("c", 5, Verdict::Pass, HEAD),
            green("d", 6, HEAD, vec![]),
        ];
        let want = at(&f);
        assert_eq!(want, p(Place::Prepare, Loop::Implement));
        let n = f.records.len();
        // Every rotation and the reverse of each.
        for shift in 0..n {
            let mut g = f.clone();
            g.records.rotate_left(shift);
            assert_eq!(at(&g), want, "rotation {shift}");
            g.records.reverse();
            assert_eq!(at(&g), want, "reversed rotation {shift}");
        }
    }

    #[test]
    fn the_comment_id_breaks_a_tie_between_accepted_and_rejected() {
        let mut f = open_pr("In Progress");
        f.records = vec![rec("a", 5, "alex", RecordKind::Accepted { sha: HEAD.into() }), rejected("b", 5, 1)];
        let want = at(&f);
        assert_eq!(want, p(Place::RejectedNotBuilt { k: 1 }, Loop::Implement));
        f.records.reverse();
        assert_eq!(at(&f), want);
    }
}
