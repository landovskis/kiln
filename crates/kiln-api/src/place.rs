//! Places, owners and who waits, read back from the text the store keeps.

use serde::{Deserialize, Serialize};

/// Where an issue is, as `kiln_core::place::Place` names it, plus
/// `Unknown` for stored text this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceName {
    Closed,
    WatchDeploy,
    WaitingForPerson,
    AwaitPlanApproval,
    BugReview,
    FeatureIdeating,
    FeatureAwaitAnswers,
    FeatureAwaitSpecApproval,
    FeatureBreakdown,
    FeatureInDelivery,
    InReview,
    RejectedNotBuilt { k: u32 },
    FindingsAtHead,
    ReviewOwed,
    Prepare,
    EvidenceAndPr,
    Review,
    BuildImplement,
    BuildFromPlan { gate_first: bool },
    MakeWorktree,
    Plan,
    TriageQueue,
    Unplaced,
    Unknown(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    Intake,
    Plan,
    Implement,
    Merge,
    Deploy,
    Feature,
    None,
}

/// A column of a project's pipeline: its five phases, then the issues no phase holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Column {
    Intake,
    Plan,
    Build,
    Merge,
    Deploy,
    HandedBack,
    Done,
    Other,
}

impl Column {
    /// The column of a phase's loop, as `loop_runs.phase` names it; `None` for a name this build does not know.
    pub fn of_phase(phase: &str) -> Option<Column> {
        match phase {
            "intake" => Some(Column::Intake),
            "plan" => Some(Column::Plan),
            "build" | "implement" => Some(Column::Build),
            "merge" => Some(Column::Merge),
            "deploy" => Some(Column::Deploy),
            _ => None,
        }
    }

    /// The name the store gives the phase's loop runs; `None` for a column that is no phase.
    pub fn phase(self) -> Option<&'static str> {
        match self {
            Column::Intake => Some("intake"),
            Column::Plan => Some("plan"),
            Column::Build => Some("build"),
            Column::Merge => Some("merge"),
            Column::Deploy => Some("deploy"),
            Column::HandedBack | Column::Done | Column::Other => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Waiting {
    Decide,
    Approve,
    /// A new plan in Plan Review, to approve by moving the work item out of it.
    ApprovePlan,
    /// A feature request's questions, to answer in comments.
    Answer,
    /// A feature's specification, to approve by moving the request to Spec approved.
    ApproveSpec,
    /// A bug an exploratory run found, to judge by moving it out of Bug review: to To triage when it is real, to Cancelled when not.
    Judge,
}

impl PlaceName {
    /// Reads the `{:?}` text of a core place; text it cannot read is kept.
    pub fn parse(stored: &str) -> PlaceName {
        let unknown = || PlaceName::Unknown(stored.to_string());
        let text = stored.trim();
        let (name, fields) = match text.split_once(' ') {
            Some((name, rest)) => (name, Some(rest)),
            None => (text, None),
        };
        match (name, fields) {
            ("Closed", None) => PlaceName::Closed,
            ("WatchDeploy", None) => PlaceName::WatchDeploy,
            ("WaitingForPerson", None) => PlaceName::WaitingForPerson,
            ("AwaitPlanApproval", None) => PlaceName::AwaitPlanApproval,
            ("BugReview", None) => PlaceName::BugReview,
            ("FeatureIdeating", None) => PlaceName::FeatureIdeating,
            ("FeatureAwaitAnswers", None) => PlaceName::FeatureAwaitAnswers,
            ("FeatureAwaitSpecApproval", None) => PlaceName::FeatureAwaitSpecApproval,
            ("FeatureBreakdown", None) => PlaceName::FeatureBreakdown,
            ("FeatureInDelivery", None) => PlaceName::FeatureInDelivery,
            ("InReview", None) => PlaceName::InReview,
            ("FindingsAtHead", None) => PlaceName::FindingsAtHead,
            ("ReviewOwed", None) => PlaceName::ReviewOwed,
            ("Prepare", None) => PlaceName::Prepare,
            ("EvidenceAndPr", None) => PlaceName::EvidenceAndPr,
            ("Review", None) => PlaceName::Review,
            ("BuildImplement", None) => PlaceName::BuildImplement,
            ("MakeWorktree", None) => PlaceName::MakeWorktree,
            ("Plan", None) => PlaceName::Plan,
            ("TriageQueue", None) => PlaceName::TriageQueue,
            ("Unplaced", None) => PlaceName::Unplaced,
            ("RejectedNotBuilt", Some(rest)) => field(rest, "k").and_then(|v| v.parse().ok()).map_or_else(unknown, |k| PlaceName::RejectedNotBuilt { k }),
            ("BuildFromPlan", Some(rest)) => {
                field(rest, "gate_first").and_then(|v| v.parse().ok()).map_or_else(unknown, |gate_first| PlaceName::BuildFromPlan { gate_first })
            }
            _ => unknown(),
        }
    }

    /// The place in plain words.
    pub fn phrase(&self) -> String {
        match self {
            PlaceName::Closed => "closed".to_string(),
            PlaceName::WatchDeploy => "integrated, deploy to watch".to_string(),
            PlaceName::WaitingForPerson => "handed back".to_string(),
            PlaceName::AwaitPlanApproval => "plan awaits approval".to_string(),
            PlaceName::BugReview => "bug awaits judging".to_string(),
            PlaceName::FeatureIdeating => "request being worked on".to_string(),
            PlaceName::FeatureAwaitAnswers => "questions await answers".to_string(),
            PlaceName::FeatureAwaitSpecApproval => "specification awaits approval".to_string(),
            PlaceName::FeatureBreakdown => "specification to break into tasks".to_string(),
            PlaceName::FeatureInDelivery => "tasks in delivery".to_string(),
            PlaceName::InReview => "PR in review".to_string(),
            PlaceName::RejectedNotBuilt { k } => format!("rejected {k} times, to build again"),
            PlaceName::FindingsAtHead => "review findings to fix".to_string(),
            PlaceName::ReviewOwed => "review owed".to_string(),
            PlaceName::Prepare => "PR to prepare again".to_string(),
            PlaceName::EvidenceAndPr => "evidence and PR to make".to_string(),
            PlaceName::Review => "ready for review".to_string(),
            PlaceName::BuildImplement => "to build".to_string(),
            PlaceName::BuildFromPlan { gate_first: true } => "built, gate to run".to_string(),
            PlaceName::BuildFromPlan { gate_first: false } => "planned, to build".to_string(),
            PlaceName::MakeWorktree => "planned, worktree to make".to_string(),
            PlaceName::Plan => "triaged, to plan".to_string(),
            PlaceName::TriageQueue => "to triage".to_string(),
            PlaceName::Unplaced => "not placed".to_string(),
            PlaceName::Unknown(_) => "unknown place".to_string(),
        }
    }

    pub fn column(&self) -> Column {
        match self {
            PlaceName::TriageQueue => Column::Intake,
            PlaceName::Plan => Column::Plan,
            PlaceName::MakeWorktree
            | PlaceName::BuildImplement
            | PlaceName::BuildFromPlan { .. }
            | PlaceName::RejectedNotBuilt { .. }
            | PlaceName::FindingsAtHead
            | PlaceName::ReviewOwed
            | PlaceName::Review
            | PlaceName::Prepare
            | PlaceName::EvidenceAndPr => Column::Build,
            PlaceName::InReview => Column::Merge,
            PlaceName::WatchDeploy => Column::Deploy,
            PlaceName::WaitingForPerson
            | PlaceName::AwaitPlanApproval
            | PlaceName::BugReview
            | PlaceName::FeatureAwaitAnswers
            | PlaceName::FeatureAwaitSpecApproval => Column::HandedBack,
            PlaceName::Closed => Column::Done,
            PlaceName::FeatureIdeating | PlaceName::FeatureBreakdown | PlaceName::FeatureInDelivery | PlaceName::Unplaced | PlaceName::Unknown(_) => {
                Column::Other
            }
        }
    }
}

/// The value of `name` in the `{ name: value }` text after a variant name.
fn field<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
    let inner = rest.strip_prefix("{ ")?.strip_suffix(" }")?;
    inner.strip_prefix(name)?.strip_prefix(": ")
}

impl Owner {
    /// Reads the loop name the store keeps; `—` and anything else is `None`.
    pub fn parse(stored: &str) -> Owner {
        match stored {
            "intake" => Owner::Intake,
            "plan" => Owner::Plan,
            "implement" => Owner::Implement,
            "merge" => Owner::Merge,
            "deploy" => Owner::Deploy,
            "feature" => Owner::Feature,
            _ => Owner::None,
        }
    }
}

impl Owner {
    /// The owner the workbench shows for a stored owner at `place`: a work item waiting for its plan is the plan loop's,
    /// although the coordinator stores intake there (the name its status table compares with the factory's).
    pub fn of_place(stored: &str, place: &PlaceName) -> Owner {
        match (Owner::parse(stored), place) {
            (Owner::Intake, PlaceName::Plan) => Owner::Plan,
            (owner, _) => owner,
        }
    }
}

/// What a person is asked for, if the issue waits for one.
pub fn waits_for_person(place: &PlaceName, owner: Owner) -> Option<Waiting> {
    match (place, owner) {
        (PlaceName::WaitingForPerson, _) => Some(Waiting::Decide),
        (PlaceName::AwaitPlanApproval, _) => Some(Waiting::ApprovePlan),
        (PlaceName::FeatureAwaitAnswers, _) => Some(Waiting::Answer),
        (PlaceName::FeatureAwaitSpecApproval, _) => Some(Waiting::ApproveSpec),
        (PlaceName::BugReview, _) => Some(Waiting::Judge),
        (PlaceName::InReview, Owner::Merge) => Some(Waiting::Approve),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::place::Place;

    #[test]
    fn parse_reads_every_debug_form() {
        assert_eq!(PlaceName::parse("RejectedNotBuilt { k: 2 }"), PlaceName::RejectedNotBuilt { k: 2 });
        assert_eq!(PlaceName::parse("BuildFromPlan { gate_first: true }"), PlaceName::BuildFromPlan { gate_first: true });
        assert_eq!(PlaceName::parse("BuildFromPlan { gate_first: false }"), PlaceName::BuildFromPlan { gate_first: false });
        assert_eq!(PlaceName::parse("Closed"), PlaceName::Closed);
    }

    #[test]
    fn await_plan_approval_round_trips() {
        assert_eq!(PlaceName::parse("AwaitPlanApproval"), PlaceName::AwaitPlanApproval);
    }

    #[test]
    fn bug_review_round_trips_with_a_phrase_and_waits_in_the_handed_back_column() {
        assert_eq!(PlaceName::parse("BugReview"), PlaceName::BugReview);
        assert_eq!(PlaceName::BugReview.phrase(), "bug awaits judging");
        assert_eq!(PlaceName::BugReview.column(), Column::HandedBack);
        assert_eq!(format!("{:?}", Place::BugReview), "BugReview");
    }

    #[test]
    fn the_feature_places_round_trip_with_a_phrase_and_a_column() {
        use PlaceName::*;
        let cases = [
            ("FeatureIdeating", FeatureIdeating, "request being worked on", Column::Other),
            ("FeatureAwaitAnswers", FeatureAwaitAnswers, "questions await answers", Column::HandedBack),
            ("FeatureAwaitSpecApproval", FeatureAwaitSpecApproval, "specification awaits approval", Column::HandedBack),
            ("FeatureBreakdown", FeatureBreakdown, "specification to break into tasks", Column::Other),
            ("FeatureInDelivery", FeatureInDelivery, "tasks in delivery", Column::Other),
        ];
        for (text, place, phrase, column) in cases {
            assert_eq!(PlaceName::parse(text), place);
            assert_eq!(place.phrase(), phrase);
            assert_eq!(place.column(), column, "{text}");
        }
    }

    #[test]
    fn unknown_text_is_kept_not_guessed() {
        let p = PlaceName::parse("Banana");
        assert_eq!(p, PlaceName::Unknown("Banana".into()));
        assert_eq!(p.phrase(), "unknown place");
        assert_eq!(PlaceName::parse("RejectedNotBuilt { k: x }"), PlaceName::Unknown("RejectedNotBuilt { k: x }".into()));
    }

    #[test]
    fn phrase_matches_the_coordinators_wording() {
        use PlaceName::*;
        let cases = [
            (Closed, "closed"),
            (WatchDeploy, "integrated, deploy to watch"),
            (WaitingForPerson, "handed back"),
            (AwaitPlanApproval, "plan awaits approval"),
            (InReview, "PR in review"),
            (RejectedNotBuilt { k: 3 }, "rejected 3 times, to build again"),
            (FindingsAtHead, "review findings to fix"),
            (ReviewOwed, "review owed"),
            (Prepare, "PR to prepare again"),
            (EvidenceAndPr, "evidence and PR to make"),
            (Review, "ready for review"),
            (BuildImplement, "to build"),
            (BuildFromPlan { gate_first: true }, "built, gate to run"),
            (BuildFromPlan { gate_first: false }, "planned, to build"),
            (MakeWorktree, "planned, worktree to make"),
            (Plan, "triaged, to plan"),
            (TriageQueue, "to triage"),
            (Unplaced, "not placed"),
        ];
        for (p, phrase) in cases {
            assert_eq!(p.phrase(), phrase);
        }
    }

    #[test]
    fn owner_parse_reads_the_loop_names() {
        assert_eq!(Owner::parse("intake"), Owner::Intake);
        assert_eq!(Owner::parse("implement"), Owner::Implement);
        assert_eq!(Owner::parse("merge"), Owner::Merge);
        assert_eq!(Owner::parse("deploy"), Owner::Deploy);
        assert_eq!(Owner::parse("—"), Owner::None);
        assert_eq!(Owner::parse("other"), Owner::None);
        assert_eq!(Owner::parse("plan"), Owner::Plan);
        assert_eq!(Owner::parse("feature"), Owner::Feature);
    }

    #[test]
    fn a_work_item_waiting_for_its_plan_is_the_plan_loop_s() {
        // The coordinator still stores intake as the owner of a triaged item (its status table compares that name).
        assert_eq!(Owner::of_place("intake", &PlaceName::Plan), Owner::Plan);
        assert_eq!(Owner::of_place("plan", &PlaceName::Plan), Owner::Plan);
        assert_eq!(Owner::of_place("intake", &PlaceName::TriageQueue), Owner::Intake);
        assert_eq!(Owner::of_place("implement", &PlaceName::MakeWorktree), Owner::Implement);
        assert_eq!(Owner::of_place("—", &PlaceName::Plan), Owner::None);
    }

    #[test]
    fn columns_follow_the_mapping() {
        use Column as C;
        use PlaceName::*;
        let cases = [
            (TriageQueue, C::Intake),
            (Plan, C::Plan),
            (MakeWorktree, C::Build),
            (BuildImplement, C::Build),
            (BuildFromPlan { gate_first: true }, C::Build),
            (RejectedNotBuilt { k: 1 }, C::Build),
            (FindingsAtHead, C::Build),
            (ReviewOwed, C::Build),
            (Review, C::Build),
            (Prepare, C::Build),
            (EvidenceAndPr, C::Build),
            (InReview, C::Merge),
            (WaitingForPerson, C::HandedBack),
            (AwaitPlanApproval, C::HandedBack),
            (WatchDeploy, C::Deploy),
            (Closed, C::Done),
            (Unplaced, C::Other),
            (Unknown("x".into()), C::Other),
        ];
        for (p, c) in cases {
            assert_eq!(p.column(), c, "{p:?}");
        }
    }

    #[test]
    fn a_phase_column_and_its_stored_name_read_back() {
        for c in [Column::Intake, Column::Plan, Column::Build, Column::Merge, Column::Deploy] {
            assert_eq!(Column::of_phase(c.phase().unwrap()), Some(c));
        }
        assert_eq!(Column::of_phase("implement"), Some(Column::Build));
        assert_eq!(Column::of_phase("ideate"), None);
        assert_eq!(Column::HandedBack.phase(), None);
    }

    #[test]
    fn waits_for_person_table() {
        let owners = [Owner::Intake, Owner::Plan, Owner::Implement, Owner::Merge, Owner::Deploy, Owner::Feature, Owner::None];
        for o in owners {
            assert_eq!(waits_for_person(&PlaceName::WaitingForPerson, o), Some(Waiting::Decide));
            assert_eq!(waits_for_person(&PlaceName::AwaitPlanApproval, o), Some(Waiting::ApprovePlan));
            assert_eq!(waits_for_person(&PlaceName::FeatureAwaitAnswers, o), Some(Waiting::Answer));
            assert_eq!(waits_for_person(&PlaceName::FeatureAwaitSpecApproval, o), Some(Waiting::ApproveSpec));
            assert_eq!(waits_for_person(&PlaceName::BugReview, o), Some(Waiting::Judge));
            for p in [PlaceName::FeatureIdeating, PlaceName::FeatureBreakdown, PlaceName::FeatureInDelivery] {
                assert_eq!(waits_for_person(&p, o), None, "Kiln's turn: {p:?}");
            }
            let expected = (o == Owner::Merge).then_some(Waiting::Approve);
            assert_eq!(waits_for_person(&PlaceName::InReview, o), expected);
            for p in [PlaceName::Closed, PlaceName::WatchDeploy, PlaceName::Review, PlaceName::Unplaced, PlaceName::Unknown("Banana".into())] {
                assert_eq!(waits_for_person(&p, o), None);
            }
        }
    }

    /// Exhaustive on purpose: a new core variant must fail to compile here.
    fn all() -> Vec<Place> {
        let seed = Place::Closed;
        match seed {
            Place::Closed
            | Place::WatchDeploy
            | Place::WaitingForPerson
            | Place::AwaitPlanApproval
            | Place::BugReview
            | Place::FeatureIdeating
            | Place::FeatureAwaitAnswers
            | Place::FeatureAwaitSpecApproval
            | Place::FeatureBreakdown
            | Place::FeatureInDelivery
            | Place::InReview
            | Place::RejectedNotBuilt { .. }
            | Place::FindingsAtHead
            | Place::ReviewOwed
            | Place::Prepare
            | Place::EvidenceAndPr
            | Place::Review
            | Place::BuildImplement
            | Place::BuildFromPlan { .. }
            | Place::MakeWorktree
            | Place::Plan
            | Place::TriageQueue
            | Place::Unplaced => {}
        }
        vec![
            Place::Closed,
            Place::WatchDeploy,
            Place::WaitingForPerson,
            Place::AwaitPlanApproval,
            Place::BugReview,
            Place::FeatureIdeating,
            Place::FeatureAwaitAnswers,
            Place::FeatureAwaitSpecApproval,
            Place::FeatureBreakdown,
            Place::FeatureInDelivery,
            Place::InReview,
            Place::RejectedNotBuilt { k: 2 },
            Place::FindingsAtHead,
            Place::ReviewOwed,
            Place::Prepare,
            Place::EvidenceAndPr,
            Place::Review,
            Place::BuildImplement,
            Place::BuildFromPlan { gate_first: true },
            Place::BuildFromPlan { gate_first: false },
            Place::MakeWorktree,
            Place::Plan,
            Place::TriageQueue,
            Place::Unplaced,
        ]
    }

    #[test]
    fn parse_matches_core_place_debug() {
        for p in all() {
            let text = format!("{p:?}");
            assert!(!matches!(PlaceName::parse(&text), PlaceName::Unknown(_)), "{text} parsed as unknown");
        }
    }
}
