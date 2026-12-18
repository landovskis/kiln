//! Runs: one execution of a definition and what it found. Each run holds a read-only reference to what it runs (a
//! [`TaskRun`] to its [`Task`]) and the state of that execution; what it runs holds no state. Plain data, no I/O.
//! How a run ended, [`Ended`], lives on [`LoopRun`] only.

use crate::task::{Check, Gate, Loop, Ran, Stop, Task};

/// What one run of a loop works on: an issue, a merge group or a pass, by its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item(pub String);

/// One item's run of a loop: the tasks it reached, in order, and how it ended.
pub struct LoopRun<'a, C> {
    pub r#loop: &'a Loop<C>,
    pub item: Item,
    pub tasks: Vec<TaskRun<'a, C>>,
    pub ended: Ended,
}

/// How a loop's run on one item ended. Only [`LoopRun`] holds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Finished,
    BlockedAt { task: &'static str, gate: &'static str, check: Check },
    FailedAt { task: &'static str, why: String },
    RefusedAt { task: &'static str, guard: &'static str, why: String },
    Stopped(Stop),
}

/// One task's run: every check of its gates, every run of the task, every guard's verdict.
pub struct TaskRun<'a, C> {
    pub task: &'a dyn Task<C>,
    /// Round 0 before the first run, then round `n` after the `n`th.
    pub checks: Vec<GateRun<'a, C>>,
    /// Its length is the rounds used in this pass.
    pub ran: Vec<Ran>,
    /// Empty unless an agent task.
    pub guards: Vec<GuardRun<'a>>,
}

impl<'a, C> TaskRun<'a, C> {
    pub fn new(task: &'a dyn Task<C>) -> Self {
        TaskRun { task, checks: Vec::new(), ran: Vec::new(), guards: Vec::new() }
    }
}

/// One check of one gate.
pub struct GateRun<'a, C> {
    pub gate: &'a dyn Gate<C>,
    pub round: u32,
    pub check: Check,
}

/// One guard's verdict on one run of an agent task (an `Allow` for a before guard, which has no verdict to give).
pub struct GuardRun<'a> {
    pub guard: &'a dyn crate::agent::Guard,
    pub round: u32,
    pub verdict: crate::agent::Verdict,
}

/// Where a task's run records its guards' verdicts: the round is the runner's, so a task cannot get it wrong.
pub struct GuardLog<'a, 'r> {
    round: u32,
    runs: &'r mut Vec<GuardRun<'a>>,
}

impl<'a, 'r> GuardLog<'a, 'r> {
    pub fn new(round: u32, runs: &'r mut Vec<GuardRun<'a>>) -> Self {
        GuardLog { round, runs }
    }
    pub fn record(&mut self, guard: &'a dyn crate::agent::Guard, verdict: crate::agent::Verdict) {
        self.runs.push(GuardRun { guard, round: self.round, verdict });
    }
}

/// A loop's run with its context hidden, as a phase's run holds it.
pub trait AnyLoopRun {
    fn item(&self) -> &Item;
    fn ended(&self) -> &Ended;
}

impl<C> AnyLoopRun for LoopRun<'_, C> {
    fn item(&self) -> &Item {
        &self.item
    }
    fn ended(&self) -> &Ended {
        &self.ended
    }
}
