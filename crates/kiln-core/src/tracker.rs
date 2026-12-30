//! The tracker of work items, as Kiln asks things of it.
//!
//! Each loop asks only for the parts it uses: reading a team's work items, the queue, one work item's text, writing comments,
//! states and labels, filing a bug, filing a proposal. [`Tracker`] is all of them at once, for a type that implements a
//! whole tracker. The `kiln` crate implements it for today's tracker, and its tests use fakes of
//! each part.

use std::fmt;

use crate::facts::RawIssue;
use crate::history::{Actor, HistoryEvent};
use crate::record::Comment;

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

/// Everything Kiln asks of a tracker of work items. Implemented for every type that has each part.
pub trait Tracker:
    WorkItemSource + TeamLister + WorkItemReader + QueueSource + ProjectLister + TeamStates + WorkItemWriter + WorkItemCreator + ProposalWriter + WorkItemHistory
{
}

impl<T> Tracker for T where
    T: WorkItemSource
        + TeamLister
        + WorkItemReader
        + QueueSource
        + ProjectLister
        + TeamStates
        + WorkItemWriter
        + WorkItemCreator
        + ProposalWriter
        + WorkItemHistory
{
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The request could not be made or answered.
    Transport(String),
    /// The service answered with an error status.
    Status(u16),
    /// The answer was not what the source expects.
    Malformed(String),
    /// A command (`gh`, `git`) failed.
    Command(String),
    /// What was asked for is not there (a team no name matches); said as it is.
    NotFound(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::Transport(m) => write!(f, "request failed: {m}"),
            SourceError::Status(s) => write!(f, "the service answered with status {s}"),
            SourceError::Malformed(m) => write!(f, "unexpected answer: {m}"),
            SourceError::Command(m) => write!(f, "command failed: {m}"),
            SourceError::NotFound(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for SourceError {}

pub trait WorkItemSource {
    /// Every work item of the team (by name) that is in one of `states`, or
    /// in the `done_state` and was updated at or after `done_since` (seconds
    /// since the Unix epoch), each with its project, if any. Work items of
    /// other projects, or of none, are returned too: the caller routes them.
    fn work_items_for_team(&self, team: &str, states: &[String], done_state: &str, done_since: i64) -> Result<Vec<RawIssue>, SourceError>;
}

/// One work item of a team as the ideate loop reads it: enough to count proposals and to compare titles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamWorkItem {
    pub identifier: String,
    pub title: String,
    pub state: String,
    /// The name of the project the work item is in, if any.
    pub project: Option<String>,
}

/// Lists every work item of a team, in every state. Read only.
pub trait TeamLister {
    fn list_team_work_items(&self, team: &str) -> Result<Vec<TeamWorkItem>, SourceError>;
}

/// A work item of a team with what the delivery figures read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamWorkItemFacts {
    pub identifier: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: i64,
    /// When the tracker completed it, in milliseconds; `None` when it is not completed.
    pub completed_at: Option<i64>,
    pub cancelled: bool,
    pub labels: Vec<String>,
    /// The identifiers of the work items it is related to, whichever way the relation was made.
    pub related_to: Vec<String>,
}

/// Lists every work item of a team with its creation, completion and relations. Read only.
pub trait TeamFactsLister {
    /// An error, never a shorter list, when any work item or any of its relations could not be read.
    fn list_team_facts(&self, team: &str) -> Result<Vec<TeamWorkItemFacts>, SourceError>;
}

/// A work item as a station is shown it: its text and labels, and the state the tracker has it in (nothing of where it is
/// in the factory's flow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItemText {
    pub identifier: String,
    pub title: String,
    /// The tracker's state name; empty when the answer carried none.
    pub state: String,
    /// Empty when the work item has no description.
    pub description: String,
    pub labels: Vec<String>,
    pub comments: Vec<Comment>,
}

/// Reads work items for a station. Read methods only.
pub trait WorkItemReader {
    /// One work item by its identifier (for example `ABC-12`), with every comment.
    fn work_item(&self, identifier: &str) -> Result<WorkItemText, SourceError>;
    /// Who created the work item. A tracker that cannot tell a person from an app answers [`ActorKind::Unknown`]; a
    /// creator it cannot read is an error, never a guess.
    ///
    /// [`ActorKind::Unknown`]: crate::history::ActorKind::Unknown
    fn creator(&self, identifier: &str) -> Result<Actor, SourceError>;
}

/// A work item in the working state, with what the in-flight count needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingItem {
    pub identifier: String,
    pub branch: String,
    pub labels: Vec<String>,
    /// The project of the work item, if it has one.
    pub project_id: Option<String>,
    /// A parent of other work items: it tracks them and is not work of its own.
    pub has_sub_issues: bool,
}

pub trait QueueSource {
    /// Every page of the team's work items in the state; `status` as the tracker names it.
    fn candidates(&self, team: &str, state: &str) -> Result<Vec<Candidate>, SourceError>;
    /// Every page of the team's work items in the working state.
    fn working_items(&self, team: &str, working_state: &str) -> Result<Vec<WorkingItem>, SourceError>;
}

/// Where a team's projects come from: the tracker, or a stand-in in a test.
pub trait ProjectLister {
    /// The id and name of every project of the team.
    fn team_projects(&self, team: &str) -> Result<Vec<(String, String)>, SourceError>;
}

/// Asks whether a team has a state, such as the one proposals go to.
pub trait TeamStates {
    fn state_exists(&self, team: &str, state: &str) -> Result<bool, SourceError>;
}

/// Writes to a work item, found by its full identifier (`ABC-95`).
pub trait WorkItemWriter {
    fn post_comment(&self, identifier: &str, body: &str) -> Result<(), SourceError>;
    /// Moves the work item to the state of that name in its team.
    fn set_state(&self, identifier: &str, state: &str) -> Result<(), SourceError>;
    /// Adds the label of that name, keeping the work item's other labels.
    fn add_label(&self, identifier: &str, label: &str) -> Result<(), SourceError>;
    /// Removes the label of that name; an absent label is not an error.
    fn remove_label(&self, identifier: &str, label: &str) -> Result<(), SourceError>;
}

/// A work item Kiln files itself, in a state it names, related to every work item it was filed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkItemRequest<'a> {
    pub team: &'a str,
    /// Empty for a work item in no project.
    pub project_id: &'a str,
    /// The state it is filed in: the team's intake state, so it goes through the whole line like any work item.
    pub state: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    /// Full identifiers; the new work item is related to each. Never empty.
    pub related_to: &'a [String],
    /// The tracker's priority: 0 none, 1 urgent to 4 low.
    pub priority: u8,
}

/// A fix filed, and the work items it could not be related to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixFiled {
    pub identifier: String,
    /// Each work item the relation to failed, with why. The fix exists all the same.
    pub unrelated: Vec<(String, String)>,
}

/// Files a bug found while building a work item, in the team's Triage, related to that work item; and a work item
/// of Kiln's own, such as the fix for a failed deploy, in the intake state.
pub trait WorkItemCreator {
    /// Files the bug in the team's Triage state, in the project, and relates it to
    /// `related_to` (a full identifier). Returns the new work item's identifier.
    /// A failure to relate, after the work item was created, is an error naming the new work item.
    fn create_in_triage(&self, team: &str, project_id: &str, title: &str, description: &str, related_to: &str) -> Result<String, SourceError>;
    /// The identifier of the bug of that title Kiln already filed for `related_to`, if any.
    fn find_filed(&self, related_to: &str, title: &str) -> Result<Option<String>, SourceError>;
    /// Whether [`find_filed`] also finds a work item in this state whose relation was never made. One filed in a state that
    /// is not looked in is filed again after a pass that was cut short.
    ///
    /// [`find_filed`]: WorkItemCreator::find_filed
    fn looks_in(&self, state: &str) -> bool;
    /// Files the work item in `req.state` with `req.priority` and relates it to every work item of `req.related_to`.
    /// An error means nothing was created. A relation that failed after the work item was created does not undo it: the
    /// work item is answered, with the relations that failed.
    fn create_work_item(&self, req: &WorkItemRequest) -> Result<FixFiled, SourceError>;
    /// Relates the fix to each of `related_to` it is not yet related to; the relations that failed, each with why.
    fn relate_fix(&self, fix: &str, related_to: &[String]) -> Result<Vec<(String, String)>, SourceError>;
}

/// Creates a work item the ideate loop proposes: in the named state of the team, in a project if one is given.
pub trait ProposalWriter {
    /// Returns the new work item's identifier. A state the team lacks creates nothing.
    fn create_proposal(&self, team: &str, title: &str, description: &str, state: &str, project_id: Option<&str>) -> Result<String, SourceError>;
}

/// Reads a work item's state and label changes.
pub trait WorkItemHistory {
    /// Every state and label change of the work item, oldest first, each with its actor and time (milliseconds). An
    /// error, never a shorter list, when any part of it could not be read.
    fn history(&self, identifier: &str) -> Result<Vec<HistoryEvent>, SourceError>;
}

/// Who Kiln itself is in the tracker.
pub trait OwnIdentity {
    /// The tracker user id the key Kiln acts with belongs to. Kiln's own moves are made by this user, which the history
    /// cannot tell from a person's.
    fn own_user_id(&self) -> Result<String, SourceError>;
}

/// Who a work item is assigned to after [`Notifier::assign_if_unassigned`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assignee {
    /// The work item had no assignee, and the person now is it.
    Assigned,
    /// The work item already had another assignee, who is kept.
    AlreadyAssignedTo { email: String },
}

/// Tells a person that a work item waits for them. Separate from [`WorkItemWriter`]: a loop asks only for what it uses.
/// People are named by email, which the tracker resolves to a user.
pub trait Notifier {
    /// Assigns the work item to the person when it has no assignee; one already assigned keeps its assignee, who is
    /// answered. An email no user has is an error.
    fn assign_if_unassigned(&self, id: &str, person_email: &str) -> Result<Assignee, SourceError>;
    /// Posts `text` as a comment that mentions the person, after the text. A tracker that cannot make a mention it
    /// knows to work writes nothing and answers an error.
    fn mention(&self, id: &str, person_email: &str, text: &str) -> Result<(), SourceError>;
    /// The email of the active user with this id, as the history and [`WorkItemReader::creator`] name people: one the other
    /// methods find them by. [`SourceError::NotFound`] when it is known that they have none; any other error says nothing of them.
    fn email_of(&self, user_id: &str) -> Result<String, SourceError> {
        Err(SourceError::NotFound(format!("this tracker gives no email of the user {user_id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::ActorKind;
    use std::cell::RefCell;

    /// A tracker held in memory: one team, its work items, and every write recorded.
    #[derive(Default)]
    struct Memory {
        writes: RefCell<Vec<String>>,
    }

    fn not_found(what: &str) -> SourceError {
        SourceError::NotFound(format!("no {what}"))
    }

    impl WorkItemSource for Memory {
        fn work_items_for_team(&self, _team: &str, _states: &[String], _done_state: &str, _done_since: i64) -> Result<Vec<RawIssue>, SourceError> {
            Ok(Vec::new())
        }
    }
    impl TeamLister for Memory {
        fn list_team_work_items(&self, _team: &str) -> Result<Vec<TeamWorkItem>, SourceError> {
            Ok(vec![TeamWorkItem { identifier: "T-1".into(), title: "One".into(), state: "Todo".into(), project: None }])
        }
    }
    impl WorkItemReader for Memory {
        fn work_item(&self, identifier: &str) -> Result<WorkItemText, SourceError> {
            Err(not_found(identifier))
        }
        fn creator(&self, identifier: &str) -> Result<Actor, SourceError> {
            match identifier {
                "T-1" => Ok(Actor { id: "u1".into(), kind: ActorKind::Person }),
                _ => Err(not_found(identifier)),
            }
        }
    }
    impl QueueSource for Memory {
        fn candidates(&self, _team: &str, _state: &str) -> Result<Vec<Candidate>, SourceError> {
            Ok(Vec::new())
        }
        fn working_items(&self, _team: &str, _working_state: &str) -> Result<Vec<WorkingItem>, SourceError> {
            Ok(Vec::new())
        }
    }
    impl ProjectLister for Memory {
        fn team_projects(&self, _team: &str) -> Result<Vec<(String, String)>, SourceError> {
            Ok(vec![("p1".into(), "Docs".into())])
        }
    }
    impl TeamStates for Memory {
        fn state_exists(&self, _team: &str, state: &str) -> Result<bool, SourceError> {
            Ok(state == "Proposed")
        }
    }
    impl WorkItemWriter for Memory {
        fn post_comment(&self, identifier: &str, body: &str) -> Result<(), SourceError> {
            self.writes.borrow_mut().push(format!("{identifier}: comment {body}"));
            Ok(())
        }
        fn set_state(&self, identifier: &str, state: &str) -> Result<(), SourceError> {
            self.writes.borrow_mut().push(format!("{identifier}: state {state}"));
            Ok(())
        }
        fn add_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
            self.writes.borrow_mut().push(format!("{identifier}: +{label}"));
            Ok(())
        }
        fn remove_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
            self.writes.borrow_mut().push(format!("{identifier}: -{label}"));
            Ok(())
        }
    }
    impl WorkItemCreator for Memory {
        fn looks_in(&self, _state: &str) -> bool {
            true
        }
        fn create_in_triage(&self, _team: &str, _project_id: &str, _title: &str, _description: &str, _related_to: &str) -> Result<String, SourceError> {
            Ok("T-2".into())
        }
        fn find_filed(&self, _related_to: &str, _title: &str) -> Result<Option<String>, SourceError> {
            Ok(None)
        }
        fn create_work_item(&self, _req: &WorkItemRequest) -> Result<FixFiled, SourceError> {
            Ok(FixFiled { identifier: "T-4".into(), unrelated: vec![] })
        }
        fn relate_fix(&self, _fix: &str, _related_to: &[String]) -> Result<Vec<(String, String)>, SourceError> {
            Ok(vec![])
        }
    }
    impl ProposalWriter for Memory {
        fn create_proposal(&self, _team: &str, _title: &str, _description: &str, _state: &str, _project_id: Option<&str>) -> Result<String, SourceError> {
            Ok("T-3".into())
        }
    }

    impl WorkItemHistory for Memory {
        fn history(&self, _identifier: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            Ok(Vec::new())
        }
    }

    impl Notifier for Memory {
        fn assign_if_unassigned(&self, id: &str, person_email: &str) -> Result<Assignee, SourceError> {
            self.writes.borrow_mut().push(format!("{id}: assign {person_email}"));
            Ok(Assignee::Assigned)
        }
        fn mention(&self, id: &str, person_email: &str, text: &str) -> Result<(), SourceError> {
            self.writes.borrow_mut().push(format!("{id}: mention {person_email} {text}"));
            Ok(())
        }
    }

    #[test]
    fn a_notifier_is_a_part_of_its_own() {
        let memory = Memory::default();
        let notifier: &dyn Notifier = &memory;
        assert_eq!(notifier.assign_if_unassigned("T-1", "a@b.c").unwrap(), Assignee::Assigned);
        notifier.mention("T-1", "a@b.c", "look").unwrap();
        assert_eq!(*memory.writes.borrow(), ["T-1: assign a@b.c", "T-1: mention a@b.c look"]);
    }

    #[test]
    fn whatever_has_every_part_of_a_tracker_is_a_tracker() {
        let tracker: &dyn Tracker = &Memory::default();
        assert_eq!(tracker.list_team_work_items("T").unwrap()[0].identifier, "T-1");
        assert_eq!(tracker.team_projects("T").unwrap(), [("p1".to_string(), "Docs".to_string())]);
        assert!(tracker.state_exists("T", "Proposed").unwrap());
        assert_eq!(tracker.create_proposal("T", "x", "y", "Proposed", None).unwrap(), "T-3");
        assert!(tracker.history("T-1").unwrap().is_empty());
    }

    #[test]
    fn a_loop_asks_only_for_the_part_it_uses() {
        fn hand_back(writer: &dyn WorkItemWriter, identifier: &str) -> Result<(), SourceError> {
            writer.add_label(identifier, "needs-review")?;
            writer.post_comment(identifier, "**Factory · handed back**")
        }
        let memory = Memory::default();
        let tracker: &dyn Tracker = &memory;
        hand_back(tracker, "T-1").unwrap();
        assert_eq!(*memory.writes.borrow(), ["T-1: +needs-review", "T-1: comment **Factory · handed back**"]);
    }

    #[test]
    fn the_reader_answers_who_created_a_work_item_or_an_error() {
        let reader: &dyn WorkItemReader = &Memory::default();
        assert_eq!(reader.creator("T-1").unwrap(), Actor { id: "u1".into(), kind: ActorKind::Person });
        assert_eq!(reader.creator("T-9").unwrap_err(), not_found("T-9"));
    }

    #[test]
    fn an_error_says_what_went_wrong_without_naming_a_tracker() {
        assert_eq!(SourceError::Status(401).to_string(), "the service answered with status 401");
        assert_eq!(SourceError::Transport("reset".into()).to_string(), "request failed: reset");
        assert_eq!(Memory::default().work_item("T-9").unwrap_err().to_string(), "no T-9");
    }
}
