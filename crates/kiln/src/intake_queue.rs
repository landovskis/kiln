//! The intake queue: factory-queue's Room and Pick over read-only sources.
//! Every trait here has read methods only.

use kiln_core::queue::{Candidate, QueueConfig, Room, Skip, rank, room, skip_reason};

use crate::shared::source::{PrSource, SourceError};

/// An issue in the working state, with what the in-flight count needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingIssue {
    pub identifier: String,
    pub branch: String,
    pub labels: Vec<String>,
    /// The Linear project of the issue, if it has one.
    pub project_id: Option<String>,
}

pub trait QueueSource {
    /// Every page of the team's issues in the state; `status` as Linear returns it.
    fn candidates(&self, team: &str, state: &str) -> Result<Vec<Candidate>, SourceError>;
    /// Every page of the team's issues in the working state.
    fn working_issues(
        &self,
        team: &str,
        working_state: &str,
    ) -> Result<Vec<WorkingIssue>, SourceError>;
}

pub trait OpenPrs {
    /// The open PRs of the repository whose head is an issue's branch and whose author is a Bot.
    fn open_factory_prs(&self) -> Result<u32, SourceError>;
}

pub trait TakenElsewhere {
    /// A worktree `<worktrees>/clm-<n>` exists, or an origin branch `<branch>*` has a PR of any author.
    fn has_work(&self, identifier: &str, branch: &str) -> Result<bool, SourceError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    pub identifier: String,
    pub title: String,
    pub branch: String,
    /// The state the issue was listed from.
    pub from_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub taken: Vec<Taken>,
    pub skipped: Vec<(String, Skip)>,
    pub none_reason: Option<String>,
    pub room: u32,
}

/// Factory-queue's Room and Pick steps 1 to 5, over the read-only sources.
#[allow(clippy::too_many_arguments)]
pub fn pick(
    cfg: &QueueConfig,
    team: &str,
    working: &str,
    want: u32,
    src: &dyn QueueSource,
    prs: &dyn PrSource,
    open: &dyn OpenPrs,
    elsewhere: &dyn TakenElsewhere,
) -> Result<Pick, SourceError> {
    let mut in_flight = 0;
    for issue in src.working_issues(team, working)? {
        if issue.labels.iter().any(|l| cfg.wait_labels.contains(l)) {
            continue;
        }
        if !prs
            .prs_for_branch(&issue.branch)?
            .pr
            .is_some_and(|pr| pr.open)
        {
            in_flight += 1;
        }
    }
    let open_prs = open.open_factory_prs()?;
    let room = match room(in_flight, open_prs, cfg) {
        Room::Full(why) => {
            return Ok(Pick {
                taken: vec![],
                skipped: vec![],
                none_reason: Some(why),
                room: 0,
            });
        }
        Room::Open(n) => n,
    };
    let limit = room.min(want) as usize;
    let mut taken: Vec<Taken> = Vec::new();
    let mut skipped = Vec::new();
    let states: Vec<&String> = std::iter::once(&cfg.intake).chain(&cfg.fallback).collect();
    if limit > 0 {
        for state in &states {
            if taken.len() >= limit {
                break;
            }
            // Linear's filter also matches a state's type; only the exact name is the state.
            let listed: Vec<Candidate> = src
                .candidates(team, state)?
                .into_iter()
                .filter(|c| &c.status == *state)
                .collect();
            let mut ready = Vec::new();
            for c in listed {
                match skip_reason(&c, cfg) {
                    Some(why) => skipped.push((c.identifier, why)),
                    None => ready.push(c),
                }
            }
            for c in rank(ready) {
                if taken.len() >= limit {
                    break;
                }
                if elsewhere.has_work(&c.identifier, &c.branch)? {
                    skipped.push((c.identifier, Skip::HasWork));
                } else {
                    taken.push(Taken {
                        identifier: c.identifier,
                        title: c.title,
                        branch: c.branch,
                        from_state: (*state).clone(),
                    });
                }
            }
        }
    }
    let none_reason = taken
        .is_empty()
        .then(|| none_reason(limit, &states, &skipped));
    Ok(Pick {
        taken,
        skipped,
        none_reason,
        room,
    })
}

fn none_reason(limit: usize, states: &[&String], skipped: &[(String, Skip)]) -> String {
    if limit == 0 {
        return "no issue was asked for".to_string();
    }
    let names: Vec<&str> = states.iter().map(|s| s.as_str()).collect();
    let list = match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.join(""),
    };
    if skipped.is_empty() {
        return format!("no issue in {list}");
    }
    let why: Vec<String> = skipped
        .iter()
        .map(|(id, skip)| format!("{id} {}", skip_words(skip)))
        .collect();
    format!("no issue in {list} is ready: {}", why.join("; "))
}

fn skip_words(skip: &Skip) -> String {
    match skip {
        Skip::Waiting(label) => format!("carries {label}"),
        Skip::AlreadyTaken => "is already taken".to_string(),
        Skip::SubIssues => "has sub-issues".to_string(),
        Skip::Blocked(by) => format!("is blocked by {by}"),
        Skip::BlockerUnreadable => "has a blocker whose state cannot be read".to_string(),
        Skip::HasWork => "has a worktree or a branch with a PR".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use kiln_core::facts::PrFacts;

    use super::*;
    use crate::shared::source::BranchPrs;

    fn cfg() -> QueueConfig {
        QueueConfig {
            intake: "Todo".into(),
            fallback: vec!["Triage".into(), "Backlog".into()],
            wait_labels: vec!["needs-review".into(), "blocked".into()],
            feasible_label: "feasible".into(),
            caps_in_flight: 5,
            caps_awaiting_approval: 3,
        }
    }

    fn cand(id: &str, status: &str, priority: u8, created_at: i64) -> Candidate {
        Candidate {
            identifier: id.into(),
            title: format!("title {id}"),
            branch: format!("alex/{}", id.to_lowercase()),
            status: status.into(),
            priority,
            labels: vec![],
            project_id: None,
            created_at,
            has_sub_issues: false,
            open_blockers: vec![],
            unreadable_blocker: false,
        }
    }

    #[derive(Default)]
    struct Fake {
        by_state: HashMap<String, Vec<Candidate>>,
        working: Vec<WorkingIssue>,
        open_prs: u32,
        with_pr_branch: Vec<String>,
        has_work: Vec<String>,
        fail_candidates: bool,
        asked_states: RefCell<Vec<String>>,
        asked_work: RefCell<Vec<String>>,
    }

    impl QueueSource for Fake {
        fn candidates(&self, _: &str, state: &str) -> Result<Vec<Candidate>, SourceError> {
            self.asked_states.borrow_mut().push(state.into());
            if self.fail_candidates {
                return Err(SourceError::Transport("down".into()));
            }
            Ok(self.by_state.get(state).cloned().unwrap_or_default())
        }
        fn working_issues(&self, _: &str, _: &str) -> Result<Vec<WorkingIssue>, SourceError> {
            Ok(self.working.clone())
        }
    }

    impl PrSource for Fake {
        fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
            let pr = self
                .with_pr_branch
                .iter()
                .any(|b| b == branch)
                .then(|| PrFacts {
                    number: 1,
                    open: true,
                    head: "h".into(),
                });
            Ok(BranchPrs { pr, merged: false })
        }
    }

    impl OpenPrs for Fake {
        fn open_factory_prs(&self) -> Result<u32, SourceError> {
            Ok(self.open_prs)
        }
    }

    impl TakenElsewhere for Fake {
        fn has_work(&self, identifier: &str, _: &str) -> Result<bool, SourceError> {
            self.asked_work.borrow_mut().push(identifier.into());
            Ok(self.has_work.iter().any(|i| i == identifier))
        }
    }

    fn run(f: &Fake, want: u32) -> Result<Pick, SourceError> {
        pick(&cfg(), "Cityloom", "In Progress", want, f, f, f, f)
    }

    fn todo(cands: Vec<Candidate>) -> Fake {
        Fake {
            by_state: HashMap::from([("Todo".to_string(), cands)]),
            ..Fake::default()
        }
    }

    fn ids(p: &Pick) -> Vec<&str> {
        p.taken.iter().map(|t| t.identifier.as_str()).collect()
    }

    #[test]
    fn pick_takes_the_ranked_first_up_to_the_room() {
        let mut f = todo(vec![
            cand("CLM-1", "Todo", 3, 1),
            cand("CLM-2", "Todo", 1, 5),
            cand("CLM-3", "Todo", 2, 2),
            cand("CLM-4", "Todo", 4, 0),
        ]);
        f.open_prs = 1; // room: min(5, 3-1) = 2
        let p = run(&f, 10).unwrap();
        assert_eq!(ids(&p), ["CLM-2", "CLM-3"]);
        assert_eq!(p.room, 2);
        assert_eq!(p.none_reason, None);
        assert_eq!(
            p.taken[0],
            Taken {
                identifier: "CLM-2".into(),
                title: "title CLM-2".into(),
                branch: "alex/clm-2".into(),
                from_state: "Todo".into()
            }
        );
    }

    #[test]
    fn want_below_the_room_caps_the_pick() {
        let f = todo(vec![
            cand("CLM-1", "Todo", 1, 1),
            cand("CLM-2", "Todo", 2, 1),
        ]);
        let p = run(&f, 1).unwrap();
        assert_eq!(ids(&p), ["CLM-1"]);
        assert_eq!(p.room, 3);
    }

    #[test]
    fn a_candidate_with_another_status_is_dropped() {
        // Linear's state filter also matches a state's type: a Backlog-type state listed under Todo.
        let f = todo(vec![
            cand("CLM-1", "Proposed", 1, 1),
            cand("CLM-2", "todo", 1, 1),
            cand("CLM-3", "Todo", 4, 9),
        ]);
        let p = run(&f, 5).unwrap();
        assert_eq!(ids(&p), ["CLM-3"]);
        assert!(
            p.skipped.is_empty(),
            "a dropped candidate is not a skip: {:?}",
            p.skipped
        );
    }

    #[test]
    fn fallback_states_are_read_only_when_the_intake_is_short_and_in_order() {
        let mut f = todo(vec![cand("CLM-1", "Todo", 1, 1)]);
        f.by_state
            .insert("Triage".into(), vec![cand("CLM-2", "Triage", 1, 1)]);
        f.by_state
            .insert("Backlog".into(), vec![cand("CLM-3", "Backlog", 1, 1)]);
        let p = run(&f, 2).unwrap();
        assert_eq!(ids(&p), ["CLM-1", "CLM-2"]);
        assert_eq!(p.taken[1].from_state, "Triage");
        assert_eq!(
            *f.asked_states.borrow(),
            ["Todo", "Triage"],
            "Backlog is not read once there is enough"
        );

        let f = todo(vec![
            cand("CLM-1", "Todo", 1, 1),
            cand("CLM-9", "Todo", 1, 2),
        ]);
        run(&f, 2).unwrap();
        assert_eq!(
            *f.asked_states.borrow(),
            ["Todo"],
            "a full intake reads no fallback"
        );
    }

    #[test]
    fn an_issue_with_work_elsewhere_is_skipped_and_the_next_taken() {
        let mut f = todo(vec![
            cand("CLM-1", "Todo", 1, 1),
            cand("CLM-2", "Todo", 2, 1),
            cand("CLM-3", "Todo", 3, 1),
        ]);
        f.has_work = vec!["CLM-1".into()];
        let p = run(&f, 1).unwrap();
        assert_eq!(ids(&p), ["CLM-2"]);
        assert_eq!(p.skipped, [("CLM-1".to_string(), Skip::HasWork)]);
        assert_eq!(
            *f.asked_work.borrow(),
            ["CLM-1", "CLM-2"],
            "the walk stops once enough are found"
        );
    }

    #[test]
    fn rule_skips_are_reported_and_not_asked_about_work() {
        let mut blocked = cand("CLM-5", "Todo", 1, 1);
        blocked.open_blockers = vec!["CLM-4".into()];
        let f = todo(vec![blocked, cand("CLM-6", "Todo", 2, 1)]);
        let p = run(&f, 1).unwrap();
        assert_eq!(ids(&p), ["CLM-6"]);
        assert_eq!(
            p.skipped,
            [("CLM-5".to_string(), Skip::Blocked("CLM-4".into()))]
        );
        assert_eq!(*f.asked_work.borrow(), ["CLM-6"]);
    }

    #[test]
    fn a_full_line_returns_none_with_the_reason() {
        let mut f = todo(vec![cand("CLM-1", "Todo", 1, 1)]);
        f.open_prs = 3;
        let p = run(&f, 2).unwrap();
        assert!(p.taken.is_empty());
        assert_eq!(p.room, 0);
        let why = p.none_reason.unwrap();
        assert!(why.contains("caps.awaitingApproval"), "{why}");
        assert!(
            f.asked_states.borrow().is_empty(),
            "a full line reads no candidates"
        );
    }

    #[test]
    fn in_flight_counts_only_working_issues_without_a_wait_label_or_an_open_pr() {
        let w = |id: &str, labels: &[&str]| WorkingIssue {
            identifier: id.into(),
            branch: format!("alex/{}", id.to_lowercase()),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            project_id: None,
        };
        let mut f = todo(vec![cand("CLM-1", "Todo", 1, 1)]);
        f.working = vec![
            w("CLM-10", &[]),
            w("CLM-11", &["needs-review"]),
            w("CLM-12", &[]),
            w("CLM-13", &["other"]),
            w("CLM-14", &[]),
        ];
        f.with_pr_branch = vec!["alex/clm-12".into()];
        // in flight: CLM-10, CLM-13, CLM-14 = 3; room = min(5-3, 3-0) = 2
        assert_eq!(run(&f, 9).unwrap().room, 2);
    }

    #[test]
    fn none_ready_says_where_it_looked() {
        let mut blocked = cand("CLM-31", "Todo", 1, 1);
        blocked.open_blockers = vec!["CLM-30".into()];
        let f = todo(vec![blocked]);
        let why = run(&f, 1).unwrap().none_reason.unwrap();
        assert!(
            why.contains("Todo, Triage or Backlog") && why.contains("CLM-31 is blocked by CLM-30"),
            "{why}"
        );
        let why = run(&Fake::default(), 1).unwrap().none_reason.unwrap();
        assert_eq!(why, "no issue in Todo, Triage or Backlog");
    }

    #[test]
    fn a_failing_source_is_an_error_not_an_empty_pick() {
        let f = Fake {
            fail_candidates: true,
            ..Fake::default()
        };
        assert!(run(&f, 1).is_err());
    }

    #[test]
    fn a_closed_or_merged_pr_on_the_branch_does_not_take_the_issue_out_of_flight() {
        let w = WorkingIssue {
            identifier: "CLM-10".into(),
            branch: "alex/clm-10".into(),
            labels: vec![],
            project_id: None,
        };
        struct Closed;
        impl PrSource for Closed {
            fn prs_for_branch(&self, _: &str) -> Result<BranchPrs, SourceError> {
                Ok(BranchPrs {
                    pr: Some(PrFacts {
                        number: 1,
                        open: false,
                        head: "h".into(),
                    }),
                    merged: true,
                })
            }
        }
        let f = Fake {
            working: vec![w],
            ..todo(vec![])
        };
        // in flight 1: room = min(5-1, 3-0) = 3
        assert_eq!(
            pick(&cfg(), "Cityloom", "In Progress", 9, &f, &Closed, &f, &f)
                .unwrap()
                .room,
            3
        );
        let f = Fake {
            working: vec![
                WorkingIssue {
                    identifier: "CLM-10".into(),
                    branch: "b".into(),
                    labels: vec![],
                    project_id: None
                };
                5
            ],
            ..Fake::default()
        };
        let why = pick(&cfg(), "Cityloom", "In Progress", 9, &f, &Closed, &f, &f)
            .unwrap()
            .none_reason
            .unwrap();
        assert!(
            why.contains("caps.inFlight"),
            "five issues with only a closed PR are five in flight: {why}"
        );
    }
}
