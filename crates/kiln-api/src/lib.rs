//! The wire types shared by the Kiln workbench server and its browser client.

pub mod activity;
pub mod fresh;
pub mod health;
pub mod issue;
pub mod judging;
pub mod overview;
pub mod pipeline;
pub mod place;
pub mod projects;
pub mod run;
pub mod store;

pub use activity::*;
pub use fresh::*;
pub use health::*;
pub use issue::*;
pub use judging::*;
pub use overview::*;
pub use pipeline::*;
pub use place::*;
pub use projects::*;
pub use run::*;

use serde::{Deserialize, Serialize};

/// The body of every error response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Serialize, de::DeserializeOwned};
    use std::fmt::Debug;

    fn round_trips<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T) {
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), value, "{json}");
    }

    fn fresh_sample() -> Fresh {
        Fresh { as_of: Some(100), stale: false }
    }

    fn limits() -> Limits {
        Limits {
            products: vec![ProductLimits { product: "Cityloom".into(), in_flight: Counted { used: 2, of: 5 }, prs_awaiting: Counted { used: 1, of: 5 } }],
            merging: Some(MergingNote { held: true, reason: "deploy pending".into() }),
            heavy_builds: None,
        }
    }

    fn row() -> AttentionRow {
        AttentionRow { key: Some("CLM-904".into()), title: "t".into(), detail: "d".into(), link: Link { label: "open".into(), href: "#/issue/CLM-904".into() } }
    }

    #[test]
    fn an_overview_without_unlisted_issues_still_parses_as_zero() {
        let mut v = serde_json::to_value(Overview {
            progress: None,
            fresh: fresh_sample(),
            projects: vec![],
            limits: limits(),
            waiting: vec![],
            check: vec![],
            no_action: vec![],
            completed: vec![],
            metrics: vec![],
            unlisted_issues: 4,
        })
        .unwrap();
        v.as_object_mut().unwrap().remove("unlisted_issues");
        let back: Overview = serde_json::from_value(v).unwrap();
        assert_eq!(back.unlisted_issues, 0);
    }

    fn metrics_row() -> MetricsRow {
        MetricsRow {
            month: "2026-12".into(),
            requests: 4,
            lead_median_s: 7200,
            lead_p90_s: 90_000,
            features: 2,
            feature_lead_median_s: 172_800,
            human_wait_share: 0.25,
            change_failure_rate: Some(0.5),
            batches: 2,
            failed_batches: 1,
            built_line: 2,
            past_work: 1,
            hand_backs: 3,
            hand_back_reasons: vec![("tests fail".into(), 2), ("no person configured".into(), 1)],
            left_out: 1,
            explore: Default::default(),
        }
    }

    #[test]
    fn an_overview_without_metrics_parses_as_empty() {
        let mut v = serde_json::to_value(Overview {
            progress: None,
            fresh: fresh_sample(),
            projects: vec![],
            limits: limits(),
            waiting: vec![],
            check: vec![],
            no_action: vec![],
            completed: vec![],
            metrics: vec![metrics_row()],
            unlisted_issues: 0,
        })
        .unwrap();
        v.as_object_mut().unwrap().remove("metrics");
        let back: Overview = serde_json::from_value(v).unwrap();
        assert_eq!(back.metrics, vec![]);
    }

    #[test]
    fn a_metrics_row_without_the_work_kinds_parses_as_zero() {
        let mut v = serde_json::to_value(metrics_row()).unwrap();
        v.as_object_mut().unwrap().remove("built_line");
        v.as_object_mut().unwrap().remove("past_work");
        let back: MetricsRow = serde_json::from_value(v).unwrap();
        assert_eq!((back.built_line, back.past_work), (0, 0));
    }

    #[test]
    fn a_metrics_row_round_trips_through_json() {
        round_trips(metrics_row());
    }

    #[test]
    fn an_overview_without_completed_still_parses_as_empty() {
        let mut v = serde_json::to_value(Overview {
            progress: None,
            fresh: fresh_sample(),
            projects: vec![],
            limits: limits(),
            waiting: vec![],
            check: vec![],
            no_action: vec![],
            completed: vec![CompletedRow { key: "CLM-4".into(), project: "cityloom".into(), title: None, at: 7 }],
            metrics: vec![],
            unlisted_issues: 0,
        })
        .unwrap();
        v.as_object_mut().unwrap().remove("completed");
        let back: Overview = serde_json::from_value(v).unwrap();
        assert_eq!(back.completed, vec![]);
    }

    #[test]
    fn every_type_round_trips_through_json() {
        round_trips(Overview {
            progress: None,
            fresh: fresh_sample(),
            projects: vec![ProjectSummary {
                product: "Cityloom".into(),
                name: "cityloom".into(),
                paused: false,
                in_flight: 1,
                prs_awaiting: 2,
                waiting: 3,
                now: vec![NowItem { key: "CLM-1".into(), title: Some("T".into()), what: "to build".into(), task: None }],
            }],
            limits: limits(),
            waiting: vec![WaitingRow { key: "CLM-2".into(), project: "cityloom".into(), title: None, what: Waiting::Decide, detail: "x".into() }],
            check: vec![row()],
            no_action: vec![row()],
            completed: vec![CompletedRow { key: "CLM-4".into(), project: "cityloom".into(), title: None, at: 7 }],
            metrics: vec![metrics_row()],
            unlisted_issues: 2,
        });
        let summary = RunSummary {
            id: 3,
            phase: "deploy".into(),
            item: "CLM-3".into(),
            at: 9,
            end: RunEnd::Blocked { task: "wait".into(), gate: "deployed".into(), check: CheckKind::Unknown("odd".into()), why: None },
        };
        round_trips(Pipeline {
            fresh: fresh_sample(),
            product: Some("Cityloom".into()),
            products: vec!["Cityloom".into()],
            columns: vec![PipelineColumn {
                column: Column::Merge,
                last_run: Some(summary.clone()),
                cards: vec![IssueCard {
                    stalled: false,
                    product: "Cityloom".into(),
                    project: "web".into(),
                    key: "CLM-3".into(),
                    title: Some("T".into()),
                    place: PlaceName::InReview,
                    owner: Owner::Merge,
                    pr: Some(PrRef { number: 7, head: "abc".into() }),
                    at: 5,
                    waits_for: Some("approval".into()),
                    last_run: Some(RunSummary { end: RunEnd::Unknown("x".into()), ..summary.clone() }),
                }],
            }],
        });
        round_trips(Issue {
            stalled_attempt: None,
            running: None,
            stalled: false,
            fresh: fresh_sample(),
            key: "CLM-4".into(),
            product: "Cityloom".into(),
            project: "cityloom".into(),
            title: None,
            state: Some("Todo".into()),
            place_history: vec![PlacePoint { at: 1, place: PlaceName::Plan, owner: Owner::Intake }],
            attempts: vec![Attempt {
                station: "build".into(),
                provider: "claude".into(),
                model: Some("m".into()),
                outcome: AttemptOutcome::LimitReached,
                detail: "d".into(),
                started_at: 1,
                ended_at: 2,
            }],
            deploy_actions: vec![DeployStep { at: 3, action: "watch".into(), detail: "d".into() }],
            runs: vec![summary.clone()],
            records_note: "n".into(),
            hidden_tests: HiddenTestsAccess::NeedsToken,
        });
        round_trips(JudgingRun { key: "CLM-5".into(), project: "cityloom".into(), at: 9, reason: "r".into(), attempt: 1, of: 3 });
        round_trips(Health {
            fresh: fresh_sample(),
            repositories: vec![RepositoryRecording { repo: "o/r".into(), recorded_at: None, stale: true }],
            providers: vec![ProviderState { name: "claude".into(), state: "ok".into(), until: Some(10), note: "".into() }],
            queue: vec![QueueRow { key: "CLM-6".into(), project: "cityloom".into(), next_step: "plan".into(), why: "w".into() }],
            webhooks: vec![WebhookState { source: "linear".into(), last_delivery: None, state: "idle".into() }],
            sweep: Some(SweepState { last_at: Some(4), note: "n".into() }),
            passes: vec![PassNote { loop_name: "intake".into(), ended_at: 8, summary: "s".into() }],
            judging: vec![],
            unrecorded: vec!["heavy builds: not recorded yet".into()],
        });
        round_trips(Run {
            fresh: fresh_sample(),
            summary: RunSummary { end: RunEnd::Stopped { phrase: "p".into(), why: "w".into() }, ..summary.clone() },
            product: Some("Cityloom".into()),
            project: Some("cityloom".into()),
            tasks: vec![TaskRunView {
                task: "post the record".into(),
                rounds: vec![Round { round: 1, outcome: "ran".into(), detail: "posted".into() }],
                checks: vec![GateCheck { gate: "posted".into(), round: 0, check: CheckKind::NotPassed, why: Some("not yet".into()) }],
                guards: vec![GuardVerdict { guard: "paths".into(), round: 1, verdict: "allow".into(), why: None }],
            }],
        });
        round_trips(Running {
            items: vec![
                RunningItem {
                    issue: "CLM-7".into(),
                    name: "implement".into(),
                    kind: RunningKind::Agent,
                    started_at: 1,
                    age_secs: 2,
                    last_action_age_secs: Some(1),
                    finished_waiting: false,
                },
                RunningItem {
                    issue: "CLM-8".into(),
                    name: "green".into(),
                    kind: RunningKind::Gate,
                    started_at: 1,
                    age_secs: 2,
                    last_action_age_secs: None,
                    finished_waiting: true,
                },
                RunningItem {
                    issue: "batch 1227-09".into(),
                    name: "just test".into(),
                    kind: RunningKind::Command,
                    started_at: 1,
                    age_secs: 2,
                    last_action_age_secs: None,
                    finished_waiting: false,
                },
            ],
        });
        for state in [AgentState::Running, AgentState::Ended(AttemptOutcome::Failed), AgentState::Unknown] {
            round_trips(Activity {
                issue: "CLM-9".into(),
                station: "implement".into(),
                state,
                withheld: false,
                capped: true,
                earlier_not_shown: 3,
                last_action_age_secs: Some(6),
                actions: vec![ActionRow { seq: 4, at: 9, tool: "Bash".into(), text: "ls".into() }],
            });
        }
        round_trips(ApiError { error: "nope".into() });
        round_trips(Projects { projects: vec![ProjectRow { id: "p1".into(), name: "web".into(), product: "Shop".into(), paused: true }] });
        round_trips(PauseState { paused: true });
    }

    #[test]
    fn a_pause_state_with_an_unknown_field_is_refused() {
        assert!(serde_json::from_str::<PauseState>(r#"{"paused":true,"project":"p1"}"#).is_err());
    }
}
