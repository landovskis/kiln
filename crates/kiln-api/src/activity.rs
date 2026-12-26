//! What is running now, and what one agent run did.

use serde::{Deserialize, Serialize};

use crate::AttemptOutcome;

/// Everything running now, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Running {
    pub items: Vec<RunningItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunningKind {
    /// A station run with a feed of its actions.
    Agent,
    /// A gate or build step.
    Gate,
    /// A long command of the merge loop, or any run noted without a feed.
    Command,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunningItem {
    pub issue: String,
    /// The station, step or command.
    pub name: String,
    pub kind: RunningKind,
    pub started_at: i64,
    pub age_secs: i64,
    pub last_action_age_secs: Option<i64>,
    /// A gate whose exit file is written and which no pass has collected yet.
    pub finished_waiting: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    Running,
    Ended(AttemptOutcome),
    /// Neither noted as running nor recorded as ended: it was interrupted.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRow {
    pub seq: u32,
    pub at: i64,
    pub tool: String,
    pub text: String,
}

/// One station run and its newest actions, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub issue: String,
    pub station: String,
    pub state: AgentState,
    /// The actions were dropped because a credential scan refused the run's output.
    pub withheld: bool,
    /// The run did more than is kept.
    pub capped: bool,
    pub earlier_not_shown: u32,
    pub last_action_age_secs: Option<i64>,
    pub actions: Vec<ActionRow>,
}
