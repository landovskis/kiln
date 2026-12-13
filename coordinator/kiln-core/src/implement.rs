//! The implement loop's rules: the issue's flow, what is green and reviewed,
//! the review round, and the next step of every flow.

use crate::facts::IssueFacts;
use crate::place::{Loop, Place, PlaceConfig, place};
use crate::record::{Flow, Record, RecordKind, Verdict};
use crate::trust::Trust;

/// The records that count, oldest first (by time, ties by comment id).
fn counted<'a>(facts: &'a IssueFacts, trust: &Trust) -> Vec<&'a Record> {
    let mut records: Vec<&Record> = facts.records.iter().filter(|r| trust.counts(r)).collect();
    records.sort_by(|a, b| (a.created_at, &a.comment_id).cmp(&(b.created_at, &b.comment_id)));
    records
}

fn key(r: &Record) -> (i64, &str) {
    (r.created_at, r.comment_id.as_str())
}

/// The flow of the newest counting feasible triage, `Code` when there is none.
pub fn issue_flow(facts: &IssueFacts, trust: &Trust) -> Flow {
    counted(facts, trust)
        .into_iter()
        .rev()
        .find_map(|r| match &r.kind {
            RecordKind::TriageFeasible { flow } => Some(*flow),
            _ => None,
        })
        .unwrap_or(Flow::Code)
}

/// The newest counting plan record: the plan's body lives in its comment.
pub fn latest_plan<'a>(facts: &'a IssueFacts, trust: &Trust) -> Option<&'a Record> {
    counted(facts, trust)
        .into_iter()
        .rev()
        .find(|r| matches!(r.kind, RecordKind::Plan))
}

/// Whether a counting record of the issue's flow (`Green` for code, `Docs` for
/// docs, `Tests` for tests, as `place` reads it) names `head`.
pub fn green_at(facts: &IssueFacts, trust: &Trust, head: &str) -> bool {
    let flow = issue_flow(facts, trust);
    counted(facts, trust).iter().any(|r| match (&r.kind, flow) {
        (RecordKind::Green { sha, .. }, Flow::Code)
        | (RecordKind::Docs { sha }, Flow::Docs)
        | (RecordKind::Tests { sha }, Flow::Tests) => sha == head,
        _ => false,
    })
}

/// The newest counting review: its round, verdict and sha.
pub fn latest_review(facts: &IssueFacts, trust: &Trust) -> Option<(u32, Verdict, String)> {
    counted(facts, trust)
        .into_iter()
        .rev()
        .find_map(|r| match &r.kind {
            RecordKind::Review { k, verdict, sha } => Some((*k, *verdict, sha.clone())),
            _ => None,
        })
}

/// The review round about to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundK {
    K(u32),
    Exhausted,
}

/// `k = 1 +` the counting findings since the later of the latest rejection and
/// the latest review pass; `Exhausted` when `k` is past `rounds_review`.
pub fn review_round(facts: &IssueFacts, trust: &Trust, rounds_review: u32) -> RoundK {
    let records = counted(facts, trust);
    let since = records
        .iter()
        .filter(|r| {
            matches!(
                r.kind,
                RecordKind::Rejected { .. }
                    | RecordKind::Review {
                        verdict: Verdict::Pass,
                        ..
                    }
            )
        })
        .map(|r| key(r))
        .max();
    let findings = records
        .iter()
        .filter(|r| {
            matches!(
                r.kind,
                RecordKind::Review {
                    verdict: Verdict::Findings,
                    ..
                }
            )
        })
        .filter(|r| since.is_none_or(|s| key(r) > s))
        .count();
    let k = 1 + u32::try_from(findings).unwrap_or(u32::MAX);
    if k > rounds_review {
        RoundK::Exhausted
    } else {
        RoundK::K(k)
    }
}

/// What a pass does next for an issue of any flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    CreateWorkspace,
    Build {
        findings: bool,
    },
    Gate,
    Review,
    Evidence,
    OpenOrEditPr,
    Prepare,
    Skip(&'static str),
    HandBack(&'static str),
    /// Code flow: the red build, the red gate over commits no red record names,
    /// the implementer (`findings`: sent the review's), the green gate, and the
    /// build of an unbuilt rejection `k`.
    RedBuild,
    RedGate,
    ImplementBuild {
        findings: bool,
    },
    GreenGate,
    Rejection {
        k: u32,
    },
}

/// `None` unless the implement loop owns the issue.
pub fn next_step(facts: &IssueFacts, cfg: &PlaceConfig, trust: &Trust) -> Option<Step> {
    let placement = place(facts, cfg, trust);
    if placement.owner != Loop::Implement {
        return None;
    }
    let code = issue_flow(facts, trust) == Flow::Code;
    // An open PR in a state that is neither working nor review: place fell to the build steps.
    if facts.pr.as_ref().is_some_and(|pr| pr.open)
        && facts.state != cfg.working
        && facts.state != cfg.review
    {
        return Some(Step::Skip("pr in another state"));
    }
    let head = facts.worktree.as_ref().map(|w| w.head.as_str());
    if code {
        return Some(code_step(facts, trust, placement.place, head));
    }
    Some(match placement.place {
        Place::MakeWorktree => Step::CreateWorkspace,
        Place::BuildFromPlan { gate_first: false } => Step::Build { findings: false },
        Place::BuildFromPlan { gate_first: true } => Step::Gate,
        Place::Review => Step::Review,
        Place::EvidenceAndPr => Step::Evidence,
        // Findings are judged at the PR's head. Once the writer's commits are imported the worktree is past it: the new head is
        // gated and pushed (then a review is owed), and only a worktree still at the PR's head is built on again.
        Place::FindingsAtHead => match (head, facts.pr.as_ref()) {
            (Some(h), Some(pr)) if h != pr.head => Step::Gate,
            _ => Step::Build { findings: true },
        },
        Place::ReviewOwed => match head {
            Some(h) if green_at(facts, trust, h) => Step::Review,
            Some(_) => Step::Gate,
            None => Step::HandBack("the worktree is missing"),
        },
        // A worktree ahead of the PR (a fix of the merge station, imported) is the merge station's to judge: it pushes it after
        // the project's checks, or hands back a worktree that has diverged.
        Place::Prepare => match head {
            Some(_) => Step::Prepare,
            None => Step::HandBack("the worktree is missing"),
        },
        Place::RejectedNotBuilt { .. } => Step::HandBack("a rejection cannot happen in this flow"),
        // The owner and flow checks above leave only the places of the docs and tests flows;
        // any other is not this loop's.
        _ => Step::Skip("not this loop's place"),
    })
}

/// The code flow's step at `place`.
fn code_step(facts: &IssueFacts, trust: &Trust, place: Place, head: Option<&str>) -> Step {
    match place {
        Place::MakeWorktree => Step::CreateWorkspace,
        Place::BuildFromPlan { gate_first: false } => Step::RedBuild,
        Place::BuildFromPlan { gate_first: true } => Step::RedGate,
        // A red record (or the trailer, after a rebase) is in the history and no green names the head. The implementer has
        // committed when the head is no commit a counting red record names; fail closed: when unsure, the gate judges it.
        Place::BuildImplement => match head {
            Some(h)
                if counted(facts, trust)
                    .iter()
                    .any(|r| matches!(&r.kind, RecordKind::Red { sha } if sha == h)) =>
            {
                Step::ImplementBuild { findings: false }
            }
            Some(_) => Step::GreenGate,
            None => Step::HandBack("the worktree is missing"),
        },
        // Findings are judged at the PR's head: a worktree ahead of it holds the implementer's fix, which is gated and pushed first.
        Place::FindingsAtHead => match (head, facts.pr.as_ref()) {
            (Some(h), Some(pr)) if h != pr.head => Step::GreenGate,
            _ => Step::ImplementBuild { findings: true },
        },
        Place::RejectedNotBuilt { k } => Step::Rejection { k },
        Place::Review => Step::Review,
        Place::EvidenceAndPr => Step::Evidence,
        Place::ReviewOwed => match head {
            Some(h) if green_at(facts, trust, h) => Step::Review,
            Some(_) => Step::GreenGate,
            None => Step::HandBack("the worktree is missing"),
        },
        Place::Prepare => match head {
            Some(_) => Step::Prepare,
            None => Step::HandBack("the worktree is missing"),
        },
        _ => Step::Skip("not this loop's place"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{IssueKey, PrFacts, WorktreeFacts};

    const HEAD: &str = "head1";
    const OLD: &str = "old1";

    fn cfg() -> PlaceConfig {
        PlaceConfig {
            intake: "Todo".into(),
            fallback: vec!["Backlog".into()],
            working: "In Progress".into(),
            review: "In Review".into(),
            closed: vec!["Done".into(), "Canceled".into(), "Duplicate".into()],
            wait_labels: vec!["needsReview".into()],
        }
    }

    fn trust() -> Trust {
        Trust::new(["alex".to_string()])
    }

    fn rec(id: &str, at: i64, author: &str, kind: RecordKind) -> Record {
        Record {
            comment_id: id.into(),
            author: author.into(),
            created_at: at,
            kind,
        }
    }

    fn mine(id: &str, at: i64, kind: RecordKind) -> Record {
        rec(id, at, "alex", kind)
    }

    fn review(id: &str, at: i64, verdict: Verdict, sha: &str) -> Record {
        mine(
            id,
            at,
            RecordKind::Review {
                k: 1,
                verdict,
                sha: sha.into(),
            },
        )
    }

    fn done(flow: Flow, sha: &str) -> Record {
        mine(
            "g",
            10,
            if flow == Flow::Docs {
                RecordKind::Docs { sha: sha.into() }
            } else {
                RecordKind::Tests { sha: sha.into() }
            },
        )
    }

    fn base(state: &str, flow: Flow, wt: Option<bool>, pr: bool, extra: Vec<Record>) -> IssueFacts {
        let mut records = vec![
            mine("t", 1, RecordKind::TriageFeasible { flow }),
            mine("p", 2, RecordKind::Plan),
        ];
        records.extend(extra);
        IssueFacts {
            key: IssueKey {
                repo: "cityloom".into(),
                identifier: "CLM-7".into(),
            },
            state: state.into(),
            labels: vec![],
            records,
            worktree: wt.map(|commits| WorktreeFacts {
                head: HEAD.into(),
                commits_after_base: commits,
                history: Default::default(),
                red_trailer: false,
            }),
            pr: pr.then(|| PrFacts {
                number: 9,
                open: true,
                head: HEAD.into(),
            }),
            merged_pr: false,
        }
    }

    fn step(f: &IssueFacts) -> Option<Step> {
        next_step(f, &cfg(), &trust())
    }

    #[test]
    fn a_table_test_for_every_place_of_the_docs_and_tests_flows() {
        for flow in [Flow::Docs, Flow::Tests] {
            let rows: Vec<(&str, IssueFacts, Step)> = vec![
                (
                    "make worktree",
                    base("In Progress", flow, None, false, vec![]),
                    Step::CreateWorkspace,
                ),
                (
                    "build from plan",
                    base("In Progress", flow, Some(false), false, vec![]),
                    Step::Build { findings: false },
                ),
                (
                    "gate first",
                    base("In Progress", flow, Some(true), false, vec![]),
                    Step::Gate,
                ),
                (
                    "review",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        false,
                        vec![done(flow, HEAD)],
                    ),
                    Step::Review,
                ),
                (
                    "evidence and pr",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        false,
                        vec![done(flow, HEAD), review("r", 11, Verdict::Pass, HEAD)],
                    ),
                    Step::Evidence,
                ),
                (
                    "findings at head",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        true,
                        vec![done(flow, HEAD), review("r", 11, Verdict::Findings, HEAD)],
                    ),
                    Step::Build { findings: true },
                ),
                (
                    "review owed, green at head",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        true,
                        vec![done(flow, HEAD), review("r", 11, Verdict::Findings, OLD)],
                    ),
                    Step::Review,
                ),
                (
                    "review owed, no green at head",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        true,
                        vec![done(flow, OLD), review("r", 11, Verdict::Findings, OLD)],
                    ),
                    Step::Gate,
                ),
                (
                    "prepare",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        true,
                        vec![done(flow, HEAD), review("r", 11, Verdict::Pass, HEAD)],
                    ),
                    Step::Prepare,
                ),
                (
                    "rejected not built",
                    base(
                        "In Progress",
                        flow,
                        Some(true),
                        true,
                        vec![mine(
                            "x",
                            12,
                            RecordKind::Rejected {
                                k: 1,
                                sha: OLD.into(),
                            },
                        )],
                    ),
                    Step::HandBack("a rejection cannot happen in this flow"),
                ),
                (
                    "review owed, worktree missing",
                    {
                        let mut f = base(
                            "In Progress",
                            flow,
                            None,
                            true,
                            vec![review("r", 11, Verdict::Findings, OLD)],
                        );
                        f.worktree = None;
                        f
                    },
                    Step::HandBack("the worktree is missing"),
                ),
                (
                    "prepare, worktree missing",
                    base("In Progress", flow, None, true, vec![]),
                    Step::HandBack("the worktree is missing"),
                ),
                (
                    "pr in another state",
                    base("Todo", flow, Some(false), true, vec![]),
                    Step::Skip("pr in another state"),
                ),
            ];
            for (name, facts, expected) in rows {
                assert_eq!(step(&facts), Some(expected), "{flow:?} {name}");
            }
            let mut moved = base(
                "In Progress",
                flow,
                Some(true),
                true,
                vec![done(flow, HEAD), review("r", 11, Verdict::Pass, HEAD)],
            );
            moved.worktree.as_mut().unwrap().head = "other".into();
            moved.records.push(done(flow, "other"));
            moved.records.push(review("r2", 12, Verdict::Pass, "other"));
            // The worktree is ahead of the PR (a station's commits were imported): the merge station judges ahead or diverged.
            assert_eq!(step(&moved), Some(Step::Prepare), "{flow:?}");
            // Findings at the PR's head, built on since: the head is gated and pushed first, then reviewed.
            let mut built = base(
                "In Progress",
                flow,
                Some(true),
                true,
                vec![done(flow, HEAD), review("r", 11, Verdict::Findings, HEAD)],
            );
            built.worktree.as_mut().unwrap().head = "other".into();
            assert_eq!(
                step(&built),
                Some(Step::Gate),
                "{flow:?} findings at the pr head, worktree ahead"
            );
            let mut merged = base("Done", flow, Some(true), false, vec![]);
            merged.merged_pr = true;
            let mut waiting = base("In Progress", flow, Some(true), false, vec![]);
            waiting.labels = vec!["needsReview".into()];
            let mut plan_only = base("In Progress", flow, None, false, vec![]);
            plan_only.records.retain(|r| r.comment_id != "p");
            let mut queue = base("Todo", flow, None, false, vec![]);
            queue.records.clear();
            let unplaced = base("Somewhere", flow, None, false, vec![]);
            for (name, f) in [
                ("closed", base("Done", flow, Some(true), false, vec![])),
                ("watch deploy", merged),
                ("waiting for a person", waiting),
                ("plan", plan_only),
                ("triage queue", queue),
                ("unplaced", {
                    let mut u = unplaced;
                    u.records.retain(|r| r.comment_id != "p");
                    u.worktree = None;
                    u
                }),
            ] {
                assert_eq!(step(&f), None, "{flow:?} {name}");
            }
            let in_review = base("In Review", flow, Some(true), true, vec![]);
            assert_eq!(step(&in_review), None, "{flow:?} the merge loop's");
        }
    }

    fn code_green(sha: &str) -> Record {
        mine(
            "g",
            10,
            RecordKind::Green {
                sha: sha.into(),
                fixes_rejection: vec![],
            },
        )
    }

    fn red(sha: &str) -> Record {
        mine("red", 5, RecordKind::Red { sha: sha.into() })
    }

    fn with_history(mut f: IssueFacts, history: &[&str]) -> IssueFacts {
        f.worktree.as_mut().unwrap().history = history.iter().map(|s| s.to_string()).collect();
        f
    }

    #[test]
    fn a_table_test_for_every_place_of_the_code_flow() {
        let c = Flow::Code;
        let rejected = || {
            mine(
                "x",
                12,
                RecordKind::Rejected {
                    k: 2,
                    sha: OLD.into(),
                },
            )
        };
        let deferred =
            |author: &str| rec("d", 13, author, RecordKind::Deferred { sha: String::new() });
        let findings = || vec![code_green(HEAD), review("r", 11, Verdict::Findings, HEAD)];
        let owed = |green: &str| vec![code_green(green), review("r", 11, Verdict::Findings, OLD)];
        let mut trailer_only = base("In Progress", c, Some(true), false, vec![]);
        trailer_only.worktree.as_mut().unwrap().red_trailer = true;
        let mut no_head_owed = base("In Progress", c, None, true, owed(HEAD));
        no_head_owed.worktree = None;
        let rows: Vec<(&str, IssueFacts, Step)> = vec![
            (
                "make worktree",
                base("In Progress", c, None, false, vec![]),
                Step::CreateWorkspace,
            ),
            (
                "build from plan",
                base("In Progress", c, Some(false), false, vec![]),
                Step::RedBuild,
            ),
            (
                "commits and no red record",
                base("In Progress", c, Some(true), false, vec![]),
                Step::RedGate,
            ),
            (
                "red at the head, no implementer commits",
                with_history(
                    base("In Progress", c, Some(true), false, vec![red(HEAD)]),
                    &[HEAD],
                ),
                Step::ImplementBuild { findings: false },
            ),
            (
                "red, implementer commits, no green",
                with_history(
                    base("In Progress", c, Some(true), false, vec![red(OLD)]),
                    &[OLD, HEAD],
                ),
                Step::GreenGate,
            ),
            (
                "red by trailer only, rebased",
                trailer_only,
                Step::GreenGate,
            ),
            (
                "green at head",
                base("In Progress", c, Some(true), false, vec![code_green(HEAD)]),
                Step::Review,
            ),
            (
                "green for an old head",
                with_history(
                    base(
                        "In Progress",
                        c,
                        Some(true),
                        false,
                        vec![red(OLD), code_green(OLD)],
                    ),
                    &[OLD, HEAD],
                ),
                Step::GreenGate,
            ),
            (
                "evidence and pr",
                base(
                    "In Progress",
                    c,
                    Some(true),
                    false,
                    vec![code_green(HEAD), review("r", 11, Verdict::Pass, HEAD)],
                ),
                Step::Evidence,
            ),
            (
                "findings at head",
                base("In Progress", c, Some(true), true, findings()),
                Step::ImplementBuild { findings: true },
            ),
            (
                "findings at the pr head, worktree ahead of the pr",
                {
                    let mut f = base("In Progress", c, Some(true), true, findings());
                    f.worktree.as_mut().unwrap().head = "other".into();
                    f
                },
                Step::GreenGate,
            ),
            (
                "rejected not built",
                base("In Progress", c, Some(true), true, vec![rejected()]),
                Step::Rejection { k: 2 },
            ),
            (
                "a deferred comment from the user blocks the rejection",
                base(
                    "In Progress",
                    c,
                    Some(true),
                    true,
                    vec![rejected(), deferred("alex")],
                ),
                Step::Prepare,
            ),
            (
                "a deferred comment from anyone blocks the rejection",
                base(
                    "In Progress",
                    c,
                    Some(true),
                    true,
                    vec![rejected(), deferred("mallory")],
                ),
                Step::Prepare,
            ),
            (
                "review owed, green at head",
                base("In Progress", c, Some(true), true, owed(HEAD)),
                Step::Review,
            ),
            (
                "review owed, no green at head",
                base("In Progress", c, Some(true), true, owed(OLD)),
                Step::GreenGate,
            ),
            (
                "review owed, worktree missing",
                no_head_owed,
                Step::HandBack("the worktree is missing"),
            ),
            (
                "prepare",
                base(
                    "In Progress",
                    c,
                    Some(true),
                    true,
                    vec![code_green(HEAD), review("r", 11, Verdict::Pass, HEAD)],
                ),
                Step::Prepare,
            ),
            (
                "prepare, worktree missing",
                base("In Progress", c, None, true, vec![]),
                Step::HandBack("the worktree is missing"),
            ),
            (
                "pr in another state",
                base("Todo", c, Some(false), true, vec![]),
                Step::Skip("pr in another state"),
            ),
        ];
        for (name, facts, expected) in rows {
            assert_eq!(step(&facts), Some(expected), "{name}");
        }
        for (name, f) in [
            ("closed", base("Done", c, Some(true), false, vec![])),
            ("waiting for a person", {
                let mut w = base("In Progress", c, Some(true), false, vec![]);
                w.labels = vec!["needsReview".into()];
                w
            }),
            ("in review", base("In Review", c, Some(true), true, vec![])),
            ("triage queue", {
                let mut q = base("Todo", c, None, false, vec![]);
                q.records.clear();
                q
            }),
        ] {
            assert_eq!(step(&f), None, "{name}");
        }
    }

    #[test]
    fn green_at_is_true_for_a_code_green_record_at_the_head() {
        let f = base(
            "In Progress",
            Flow::Code,
            Some(true),
            false,
            vec![code_green(HEAD)],
        );
        assert!(green_at(&f, &trust(), HEAD));
        assert!(!green_at(&f, &trust(), OLD));
        let stranger = base(
            "In Progress",
            Flow::Code,
            Some(true),
            false,
            vec![rec(
                "g",
                10,
                "mallory",
                RecordKind::Green {
                    sha: HEAD.into(),
                    fixes_rejection: vec![],
                },
            )],
        );
        assert!(!green_at(&stranger, &trust(), HEAD));
        let docs_flow = base(
            "In Progress",
            Flow::Docs,
            Some(true),
            false,
            vec![code_green(HEAD)],
        );
        assert!(!green_at(&docs_flow, &trust(), HEAD));
    }

    #[test]
    fn review_round_counts_findings_since_the_last_pass_or_rejection() {
        let f = |extra| base("In Progress", Flow::Docs, Some(true), false, extra);
        let find = |id: &str, at| review(id, at, Verdict::Findings, OLD);
        assert_eq!(review_round(&f(vec![]), &trust(), 3), RoundK::K(1));
        assert_eq!(
            review_round(&f(vec![find("a", 5), find("b", 6)]), &trust(), 3),
            RoundK::K(3)
        );
        assert_eq!(
            review_round(
                &f(vec![
                    find("a", 5),
                    review("p", 6, Verdict::Pass, OLD),
                    find("b", 7)
                ]),
                &trust(),
                3
            ),
            RoundK::K(2)
        );
        let rejected = mine(
            "x",
            8,
            RecordKind::Rejected {
                k: 1,
                sha: OLD.into(),
            },
        );
        assert_eq!(
            review_round(&f(vec![find("a", 5), find("b", 6), rejected]), &trust(), 3),
            RoundK::K(1)
        );
    }

    #[test]
    fn review_round_past_the_cap_is_exhausted() {
        let f = base(
            "In Progress",
            Flow::Docs,
            Some(true),
            false,
            vec![
                review("a", 5, Verdict::Findings, OLD),
                review("b", 6, Verdict::Findings, OLD),
            ],
        );
        assert_eq!(review_round(&f, &trust(), 2), RoundK::Exhausted);
        assert_eq!(review_round(&f, &trust(), 3), RoundK::K(3));
    }

    #[test]
    fn a_record_from_an_unlisted_author_does_not_count() {
        let mut f = base("In Progress", Flow::Docs, Some(true), false, vec![]);
        f.records.push(rec(
            "s",
            20,
            "mallory",
            RecordKind::TriageFeasible { flow: Flow::Tests },
        ));
        f.records.push(rec(
            "d",
            21,
            "mallory",
            RecordKind::Docs { sha: HEAD.into() },
        ));
        f.records.push(rec(
            "r",
            22,
            "mallory",
            RecordKind::Review {
                k: 1,
                verdict: Verdict::Findings,
                sha: HEAD.into(),
            },
        ));
        f.records.push(rec("q", 23, "mallory", RecordKind::Plan));
        assert_eq!(issue_flow(&f, &trust()), Flow::Docs);
        assert!(!green_at(&f, &trust(), HEAD));
        assert_eq!(latest_review(&f, &trust()), None);
        assert_eq!(
            latest_plan(&f, &trust()).map(|r| r.comment_id.as_str()),
            Some("p")
        );
        assert_eq!(review_round(&f, &trust(), 3), RoundK::K(1));
    }

    #[test]
    fn a_green_record_for_an_old_head_is_not_green_at_the_new_head() {
        let f = base(
            "In Progress",
            Flow::Tests,
            Some(true),
            false,
            vec![done(Flow::Tests, OLD)],
        );
        assert!(green_at(&f, &trust(), OLD));
        assert!(!green_at(&f, &trust(), HEAD));
        assert_eq!(step(&f), Some(Step::Gate));
    }

    #[test]
    fn a_record_of_the_other_flow_is_not_green() {
        for (flow, other) in [(Flow::Tests, Flow::Docs), (Flow::Docs, Flow::Tests)] {
            let f = base(
                "In Progress",
                flow,
                Some(true),
                true,
                vec![done(other, HEAD), review("r", 11, Verdict::Findings, OLD)],
            );
            assert!(!green_at(&f, &trust(), HEAD), "{flow:?}");
            assert_eq!(step(&f), Some(Step::Gate), "{flow:?}");
        }
    }

    #[test]
    fn the_latest_review_and_the_newest_flow_win() {
        let f = base(
            "In Progress",
            Flow::Docs,
            Some(true),
            false,
            vec![
                mine("t2", 5, RecordKind::TriageFeasible { flow: Flow::Tests }),
                review("a", 6, Verdict::Findings, OLD),
                review("b", 7, Verdict::Pass, HEAD),
            ],
        );
        assert_eq!(issue_flow(&f, &trust()), Flow::Tests);
        assert_eq!(
            latest_review(&f, &trust()),
            Some((1, Verdict::Pass, HEAD.to_string()))
        );
    }
}
