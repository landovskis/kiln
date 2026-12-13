//! The intake queue's rules: factory-queue's Room, Pick and ranking, without
//! the reading of Linear or GitHub.

/// The names and caps the rules compare with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueConfig {
    pub intake: String,
    pub fallback: Vec<String>,
    /// The needs-review, needs-setup, deploy-failed and blocked labels.
    pub wait_labels: Vec<String>,
    pub feasible_label: String,
    pub caps_in_flight: u32,
    pub caps_awaiting_approval: u32,
}

/// An issue in a state the queue reads, with what the rules need of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub identifier: String,
    pub title: String,
    pub branch: String,
    pub status: String,
    /// Linear's priority: 0 none, 1 urgent to 4 low.
    pub priority: u8,
    pub labels: Vec<String>,
    /// The Linear project of the issue, if it has one.
    pub project_id: Option<String>,
    pub created_at: i64,
    pub has_sub_issues: bool,
    /// The blockers that are not completed.
    pub open_blockers: Vec<String>,
    /// A blocker whose state could not be read.
    pub unreadable_blocker: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// Carries this waiting label.
    Waiting(String),
    /// Carries the feasible label: already taken.
    AlreadyTaken,
    SubIssues,
    /// Blocked by this issue, not completed.
    Blocked(String),
    BlockerUnreadable,
    /// Has a worktree, or a branch with a PR; decided by the caller.
    HasWork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Room {
    /// The line takes no new issue, and why.
    Full(String),
    /// The most issues one call returns.
    Open(u32),
}

/// The room: the smaller of the two caps' remainders, or why there is none.
pub fn room(in_flight: u32, open_prs: u32, cfg: &QueueConfig) -> Room {
    if in_flight >= cfg.caps_in_flight {
        return Room::Full(format!(
            "{in_flight} issues in flight reaches caps.inFlight ({})",
            cfg.caps_in_flight
        ));
    }
    if open_prs >= cfg.caps_awaiting_approval {
        return Room::Full(format!(
            "{open_prs} open factory PRs reaches caps.awaitingApproval ({})",
            cfg.caps_awaiting_approval
        ));
    }
    Room::Open((cfg.caps_in_flight - in_flight).min(cfg.caps_awaiting_approval - open_prs))
}

/// Why the candidate is left out, by every rule but `HasWork`.
pub fn skip_reason(c: &Candidate, cfg: &QueueConfig) -> Option<Skip> {
    if let Some(label) = c.labels.iter().find(|l| cfg.wait_labels.contains(l)) {
        return Some(Skip::Waiting(label.clone()));
    }
    if c.labels.contains(&cfg.feasible_label) {
        return Some(Skip::AlreadyTaken);
    }
    if c.has_sub_issues {
        return Some(Skip::SubIssues);
    }
    if let Some(blocker) = c.open_blockers.first() {
        return Some(Skip::Blocked(blocker.clone()));
    }
    if c.unreadable_blocker {
        return Some(Skip::BlockerUnreadable);
    }
    None
}

/// The priority the ranking uses: Linear's, else a `P-` label's, else 0.
fn effective_priority(c: &Candidate) -> u8 {
    if c.priority != 0 {
        return c.priority;
    }
    c.labels
        .iter()
        .find_map(|l| match l.as_str() {
            "P-critical" => Some(1),
            "P-high" => Some(2),
            "P-medium" => Some(3),
            "P-low" => Some(4),
            _ => None,
        })
        .unwrap_or(0)
}

/// Urgent first, no priority last, the oldest first among equals.
pub fn rank(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    candidates.sort_by_key(|c| {
        let p = effective_priority(c);
        (if p == 0 { u8::MAX } else { p }, c.created_at)
    });
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> QueueConfig {
        QueueConfig {
            intake: "Todo".into(),
            fallback: vec!["Triage".into(), "Backlog".into()],
            wait_labels: vec![
                "needsReview".into(),
                "needsSetup".into(),
                "deployFailed".into(),
                "blocked".into(),
            ],
            feasible_label: "feasible".into(),
            caps_in_flight: 3,
            caps_awaiting_approval: 2,
        }
    }

    fn cand(id: &str, priority: u8, created_at: i64) -> Candidate {
        Candidate {
            identifier: id.into(),
            title: format!("title {id}"),
            branch: format!("alex/{}", id.to_lowercase()),
            status: "Todo".into(),
            priority,
            labels: vec![],
            project_id: None,
            created_at,
            has_sub_issues: false,
            open_blockers: vec![],
            unreadable_blocker: false,
        }
    }

    fn ids(v: &[Candidate]) -> Vec<&str> {
        v.iter().map(|c| c.identifier.as_str()).collect()
    }

    #[test]
    fn open_below_both_caps_is_the_smaller_remaining() {
        assert_eq!(room(1, 1, &cfg()), Room::Open(1));
        assert_eq!(room(0, 0, &cfg()), Room::Open(2));
    }

    #[test]
    fn full_when_in_flight_reaches_its_cap() {
        let Room::Full(why) = room(3, 0, &cfg()) else {
            panic!("expected Full")
        };
        assert!(why.contains("caps.inFlight") && why.contains('3'), "{why}");
    }

    #[test]
    fn full_when_open_prs_reach_theirs() {
        let Room::Full(why) = room(0, 2, &cfg()) else {
            panic!("expected Full")
        };
        assert!(
            why.contains("caps.awaitingApproval") && why.contains('2'),
            "{why}"
        );
    }

    #[test]
    fn a_ready_candidate_is_not_skipped() {
        assert_eq!(skip_reason(&cand("CLM-1", 2, 1), &cfg()), None);
    }

    #[test]
    fn each_wait_label_skips() {
        for l in cfg().wait_labels {
            let mut c = cand("CLM-1", 2, 1);
            c.labels = vec!["other".into(), l.clone()];
            assert_eq!(skip_reason(&c, &cfg()), Some(Skip::Waiting(l)));
        }
    }

    #[test]
    fn the_feasible_label_means_already_taken() {
        let mut c = cand("CLM-1", 2, 1);
        c.labels = vec!["feasible".into()];
        assert_eq!(skip_reason(&c, &cfg()), Some(Skip::AlreadyTaken));
    }

    #[test]
    fn sub_issues_skip() {
        let mut c = cand("CLM-1", 2, 1);
        c.has_sub_issues = true;
        assert_eq!(skip_reason(&c, &cfg()), Some(Skip::SubIssues));
    }

    #[test]
    fn an_open_blocker_skips_and_is_named() {
        let mut c = cand("CLM-31", 2, 1);
        c.open_blockers = vec!["CLM-30".into()];
        assert_eq!(
            skip_reason(&c, &cfg()),
            Some(Skip::Blocked("CLM-30".into()))
        );
    }

    #[test]
    fn an_unreadable_blocker_skips() {
        let mut c = cand("CLM-1", 2, 1);
        c.unreadable_blocker = true;
        assert_eq!(skip_reason(&c, &cfg()), Some(Skip::BlockerUnreadable));
    }

    #[test]
    fn urgent_before_high_before_medium_before_low() {
        let r = rank(vec![
            cand("L", 4, 1),
            cand("M", 3, 1),
            cand("U", 1, 1),
            cand("H", 2, 1),
        ]);
        assert_eq!(ids(&r), ["U", "H", "M", "L"]);
    }

    #[test]
    fn a_p_label_stands_in_when_linear_priority_is_none() {
        let mut high = cand("PH", 0, 5);
        high.labels = vec!["P-high".into()];
        let mut crit = cand("PC", 0, 9);
        crit.labels = vec!["P-critical".into()];
        let mut low = cand("PL", 0, 1);
        low.labels = vec!["P-low".into()];
        let mut med = cand("PM", 0, 1);
        med.labels = vec!["P-medium".into()];
        let r = rank(vec![low, med, high, crit]);
        assert_eq!(ids(&r), ["PC", "PH", "PM", "PL"]);
    }

    #[test]
    fn no_priority_comes_last() {
        let r = rank(vec![cand("none", 0, 1), cand("low", 4, 9)]);
        assert_eq!(ids(&r), ["low", "none"]);
    }

    #[test]
    fn equals_go_oldest_first() {
        let r = rank(vec![cand("b", 2, 20), cand("a", 2, 10), cand("c", 2, 30)]);
        assert_eq!(ids(&r), ["a", "b", "c"]);
    }

    #[test]
    fn a_linear_priority_beats_a_p_label() {
        // Medium in Linear, with a label that would make it urgent: the label is ignored.
        let mut medium = cand("medium", 3, 1);
        medium.labels = vec!["P-critical".into()];
        let high = cand("high", 2, 9);
        let r = rank(vec![medium, high]);
        assert_eq!(ids(&r), ["high", "medium"]);
    }
}
