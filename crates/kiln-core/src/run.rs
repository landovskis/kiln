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

/// Where a loop's run is saved.
pub trait RunRecorder {
    fn record_run(&self, repo: &str, phase: &str, at: i64, run: &RunView) -> Result<(), String>;
}

/// A loop's run with its context hidden, as a phase's run holds it.
pub trait AnyLoopRun {
    fn item(&self) -> &Item;
    fn ended(&self) -> &Ended;
    /// The run by names, for the store and the workbench: it borrows the run, so how it ended still lives on the run alone.
    fn view(&self) -> RunView<'_>;
}

/// A loop's run by names, borrowed from it.
#[derive(Debug, PartialEq, Eq)]
pub struct RunView<'r> {
    pub item: &'r str,
    pub ended: &'r Ended,
    pub tasks: Vec<TaskView<'r>>,
}

/// A task's run by names.
#[derive(Debug, PartialEq, Eq)]
pub struct TaskView<'r> {
    pub task: &'static str,
    pub checks: Vec<GateView<'r>>,
    pub ran: &'r [Ran],
    pub guards: Vec<GuardView<'r>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GateView<'r> {
    pub gate: &'static str,
    pub round: u32,
    pub check: &'r Check,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GuardView<'r> {
    pub guard: &'static str,
    pub round: u32,
    pub verdict: &'r crate::agent::Verdict,
}

impl<C> AnyLoopRun for LoopRun<'_, C> {
    fn item(&self) -> &Item {
        &self.item
    }
    fn ended(&self) -> &Ended {
        &self.ended
    }
    fn view(&self) -> RunView<'_> {
        let tasks = self
            .tasks
            .iter()
            .map(|t| TaskView {
                task: t.task.name(),
                checks: t.checks.iter().map(|c| GateView { gate: c.gate.name(), round: c.round, check: &c.check }).collect(),
                ran: &t.ran,
                guards: t.guards.iter().map(|g| GuardView { guard: g.guard.name(), round: g.round, verdict: &g.verdict }).collect(),
            })
            .collect();
        RunView { item: &self.item.0, ended: &self.ended, tasks }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Verdict;
    use crate::task::{Context, Gate, Task};

    struct Cx;
    impl Context for Cx {}
    struct G;
    impl Gate<Cx> for G {
        fn name(&self) -> &'static str {
            "pushed"
        }
        fn check(&self, _: &Cx) -> Check {
            Check::Passed
        }
    }
    struct T;
    impl Task<Cx> for T {
        fn name(&self) -> &'static str {
            "push"
        }
        fn gates(&self) -> Vec<&dyn Gate<Cx>> {
            vec![&G]
        }
        fn run<'a>(&'a self, _: &mut Cx, _: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
            Ran::Ran("pushed".into())
        }
    }
    struct Gd;
    impl crate::agent::Guard for Gd {
        fn name(&self) -> &'static str {
            "paths"
        }
        fn when(&self) -> crate::agent::When {
            crate::agent::When::After
        }
    }

    #[test]
    fn the_view_names_every_task_check_run_and_verdict_and_borrows_the_end() {
        let lp = Loop { tasks: vec![Box::new(T) as Box<dyn Task<Cx>>] };
        let mut tr = TaskRun::new(lp.tasks[0].as_ref());
        tr.checks.push(GateRun { gate: &G, round: 0, check: Check::NotPassed("behind".into()) });
        tr.checks.push(GateRun { gate: &G, round: 1, check: Check::Passed });
        tr.ran.push(Ran::Ran("pushed".into()));
        tr.guards.push(GuardRun { guard: &Gd, round: 1, verdict: Verdict::Retry("again".into()) });
        let run = LoopRun { r#loop: &lp, item: Item("CLM-4".into()), tasks: vec![tr], ended: Ended::Finished };
        let view = AnyLoopRun::view(&run);
        assert_eq!(view.item, "CLM-4");
        assert!(std::ptr::eq(view.ended, &run.ended));
        assert_eq!(view.tasks.len(), 1);
        let t = &view.tasks[0];
        assert_eq!(t.task, "push");
        assert_eq!(
            t.checks,
            [GateView { gate: "pushed", round: 0, check: &Check::NotPassed("behind".into()) }, GateView { gate: "pushed", round: 1, check: &Check::Passed }]
        );
        assert_eq!(t.ran, [Ran::Ran("pushed".into())]);
        assert_eq!(t.guards, [GuardView { guard: "paths", round: 1, verdict: &Verdict::Retry("again".into()) }]);
    }
}
