//! A loop is tasks in order; a task is done when its gates pass.
//!
//! A gate checks that a task's work is done. It is never a model: it reads facts or runs a fixed program. A task does the
//! work. [`Loop::run`] goes through the tasks in order, running a task only while its gates do not pass, and returns the
//! [`LoopRun`] that records what it checked, ran and how it ended. The definitions here hold no state; the run borrows them.
//! Design: `docs/superpowers/specs/2026-12-17-tasks-gates-guards-design.md`.

use crate::run::{Ended, GateRun, GuardLog, Item, LoopRun, TaskRun};

/// What a gate found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Passed,
    /// The work is not done (or not right): the task runs, or runs again with this as its problems.
    NotPassed(String),
    /// The check is still going (a detached program, CI pending): the next pass reads it.
    Running(String),
    /// A person decides.
    HandBack(String),
}

/// Why a whole pass cannot go on: a fixed `phrase` for the pass's row and the status line, and the detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub phrase: &'static str,
    pub detail: String,
}

/// What one run of a task did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    Ran(String),
    /// Nothing was written.
    Failed(String),
    /// An agent task's guard refused its output: nothing was imported.
    Refused {
        guard: &'static str,
        why: String,
    },
    /// The whole pass ends (API key refused, limit reached).
    Stop(Stop),
}

/// Checks that a task's work is done. Never a model: it reads facts or runs a fixed program.
pub trait Gate<C> {
    fn name(&self) -> &'static str;
    fn check(&self, cx: &C) -> Check;
}

/// One unit of a loop's work.
pub trait Task<C> {
    fn name(&self) -> &'static str;
    /// Checked in order; the task is done when every one passes.
    fn gates(&self) -> Vec<&dyn Gate<C>>;
    /// How many times one pass may run the task while its gates say `NotPassed`.
    fn max_runs(&self) -> u32 {
        2
    }
    /// Does the work. `problems` is what the gates said after the last run, for a second round. An agent task records
    /// its guards' verdicts in `guards`; other tasks leave it alone.
    fn run<'a>(&'a self, cx: &mut C, problems: Option<&str>, guards: &mut GuardLog<'a, '_>) -> Ran;
}

/// A loop's context: its facts and its ports.
pub trait Context {
    /// Reads the facts again once a task is done, so the next task's gates see what it did.
    fn reread(&mut self) -> Result<(), Stop> {
        Ok(())
    }
}

/// What works a phase: tasks in order.
pub struct Loop<C> {
    pub tasks: Vec<Box<dyn Task<C>>>,
}

/// The first gate, in order, that does not pass, or `None` when all pass. Every gate checked is recorded.
fn first_not_passed<'a, C>(task: &'a dyn Task<C>, cx: &C, round: u32, checks: &mut Vec<GateRun<'a, C>>) -> Option<(&'static str, Check)> {
    for gate in task.gates() {
        let check = gate.check(cx);
        checks.push(GateRun { gate, round, check: check.clone() });
        if check != Check::Passed {
            return Some((gate.name(), check));
        }
    }
    None
}

impl<C: Context> Loop<C> {
    /// Runs the tasks on one item. What it found is the returned run, which borrows `self`.
    pub fn run<'a>(&'a self, item: Item, cx: &mut C) -> LoopRun<'a, C> {
        let mut tasks = Vec::new();
        let ended = self.run_tasks(cx, &mut tasks);
        LoopRun { r#loop: self, item, tasks, ended }
    }

    fn run_tasks<'a>(&'a self, cx: &mut C, tasks: &mut Vec<TaskRun<'a, C>>) -> Ended {
        for task in &self.tasks {
            let task = task.as_ref();
            tasks.push(TaskRun::new(task));
            let tr = tasks.last_mut().expect("just pushed");
            if let Some(ended) = run_task(task, cx, tr) {
                return ended;
            }
            // A task that was done already changed nothing; one that ran did, and the next task's gates must see it.
            if tr.ran.is_empty() {
                continue;
            }
            if let Err(stop) = cx.reread() {
                return Ended::Stopped(stop);
            }
        }
        Ended::Finished
    }
}

/// Runs one task until its gates pass. `None` when they do; otherwise how the loop's run ends.
fn run_task<'a, C>(task: &'a dyn Task<C>, cx: &mut C, tr: &mut TaskRun<'a, C>) -> Option<Ended> {
    let mut problems = match first_not_passed(task, cx, 0, &mut tr.checks)? {
        (_, Check::NotPassed(_)) => None,
        (gate, check) => return Some(Ended::BlockedAt { task: task.name(), gate, check }),
    };
    loop {
        let round = tr.ran.len() as u32 + 1;
        let ran = task.run(cx, problems.as_deref(), &mut GuardLog::new(round, &mut tr.guards));
        tr.ran.push(ran.clone());
        match ran {
            Ran::Ran(_) => {}
            Ran::Failed(why) => return Some(Ended::FailedAt { task: task.name(), why }),
            Ran::Refused { guard, why } => return Some(Ended::RefusedAt { task: task.name(), guard, why }),
            Ran::Stop(stop) => return Some(Ended::Stopped(stop)),
        }
        match first_not_passed(task, cx, round, &mut tr.checks)? {
            (gate, Check::NotPassed(why)) if tr.ran.len() as u32 >= task.max_runs() => {
                return Some(Ended::BlockedAt { task: task.name(), gate, check: Check::HandBack(why) });
            }
            (_, Check::NotPassed(why)) => problems = Some(why),
            (gate, check) => return Some(Ended::BlockedAt { task: task.name(), gate, check }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A context whose gates read named answers from a script, one per check, the last one repeating.
    #[derive(Default)]
    struct Cx {
        answers: HashMap<&'static str, Vec<Check>>,
        asked: RefCell<HashMap<&'static str, usize>>,
        runs: Vec<(&'static str, Option<String>)>,
        rereads: usize,
        reread_stop: bool,
        ran_returns: HashMap<&'static str, Ran>,
    }

    impl Cx {
        fn answer(mut self, gate: &'static str, checks: Vec<Check>) -> Self {
            self.answers.insert(gate, checks);
            self
        }
        fn returns(mut self, task: &'static str, ran: Ran) -> Self {
            self.ran_returns.insert(task, ran);
            self
        }
        fn check(&self, gate: &'static str) -> Check {
            let mut asked = self.asked.borrow_mut();
            let n = asked.entry(gate).or_insert(0);
            let list = &self.answers[gate];
            let c = list[(*n).min(list.len() - 1)].clone();
            *n += 1;
            c
        }
    }

    impl Context for Cx {
        fn reread(&mut self) -> Result<(), Stop> {
            self.rereads += 1;
            if self.reread_stop { Err(Stop { phrase: "read failed", detail: "Linear".into() }) } else { Ok(()) }
        }
    }

    struct G(&'static str);
    impl Gate<Cx> for G {
        fn name(&self) -> &'static str {
            self.0
        }
        fn check(&self, cx: &Cx) -> Check {
            cx.check(self.0)
        }
    }

    struct T {
        name: &'static str,
        gates: Vec<Box<dyn Gate<Cx>>>,
        max_runs: u32,
    }
    impl Task<Cx> for T {
        fn name(&self) -> &'static str {
            self.name
        }
        fn gates(&self) -> Vec<&dyn Gate<Cx>> {
            self.gates.iter().map(|g| g.as_ref()).collect()
        }
        fn max_runs(&self) -> u32 {
            self.max_runs
        }
        fn run<'a>(&'a self, cx: &mut Cx, problems: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
            cx.runs.push((self.name, problems.map(str::to_string)));
            cx.ran_returns.get(self.name).cloned().unwrap_or(Ran::Ran("did".into()))
        }
    }

    fn task(name: &'static str, gates: &[&'static str]) -> Box<dyn Task<Cx>> {
        Box::new(T { name, gates: gates.iter().map(|g| Box::new(G(g)) as Box<dyn Gate<Cx>>).collect(), max_runs: 2 })
    }

    fn not(why: &str) -> Check {
        Check::NotPassed(why.into())
    }

    fn item() -> Item {
        Item("CLM-1".into())
    }

    #[test]
    fn a_task_whose_gates_pass_is_not_run_and_the_loop_finishes() {
        let lp = Loop { tasks: vec![task("a", &["ga"]), task("b", &["gb1", "gb2"])] };
        let mut cx = Cx::default().answer("ga", vec![Check::Passed]).answer("gb1", vec![Check::Passed]).answer("gb2", vec![Check::Passed]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::Finished);
        assert!(cx.runs.is_empty());
        assert_eq!(run.tasks.len(), 2);
        assert_eq!(run.tasks[0].task.name(), "a");
        assert_eq!(run.tasks[0].checks.len(), 1);
        assert_eq!(run.tasks[1].checks.iter().map(|c| c.gate.name()).collect::<Vec<_>>(), ["gb1", "gb2"]);
        assert!(run.tasks.iter().all(|t| t.ran.is_empty()));
        assert_eq!(run.item, item());
    }

    #[test]
    fn a_task_runs_then_its_gates_are_checked_again_and_the_context_is_read_again() {
        let lp = Loop { tasks: vec![task("a", &["ga"]), task("b", &["gb"])] };
        let mut cx = Cx::default().answer("ga", vec![not("no red commit"), Check::Passed]).answer("gb", vec![Check::Passed]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::Finished);
        assert_eq!(cx.runs, [("a", None)]);
        assert_eq!(cx.rereads, 1);
        let a = &run.tasks[0];
        assert_eq!(a.ran, [Ran::Ran("did".into())]);
        assert_eq!(a.checks.iter().map(|c| (c.round, c.check.clone())).collect::<Vec<_>>(), [(0, not("no red commit")), (1, Check::Passed)]);
    }

    #[test]
    fn gates_are_checked_in_order_and_the_first_that_does_not_pass_stops_the_check() {
        let lp = Loop { tasks: vec![task("a", &["g1", "g2", "g3"])] };
        let mut cx = Cx::default().answer("g1", vec![Check::Passed]).answer("g2", vec![not("x"), Check::Passed]).answer("g3", vec![Check::Passed]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::Finished);
        let names: Vec<_> = run.tasks[0].checks.iter().map(|c| (c.gate.name(), c.round)).collect();
        assert_eq!(names, [("g1", 0), ("g2", 0), ("g1", 1), ("g2", 1), ("g3", 1)]);
    }

    #[test]
    fn a_second_not_passed_runs_the_task_again_with_the_problems_then_hands_back() {
        let lp = Loop { tasks: vec![task("a", &["ga"]), task("b", &["gb"])] };
        let mut cx = Cx::default().answer("ga", vec![not("one"), not("two"), not("three")]).answer("gb", vec![Check::Passed]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(cx.runs, [("a", None), ("a", Some("two".into()))]);
        assert_eq!(run.tasks[0].ran.len(), 2);
        assert_eq!(run.ended, Ended::BlockedAt { task: "a", gate: "ga", check: Check::HandBack("three".into()) });
        assert_eq!(run.tasks.len(), 1, "a task after the blocked one is never reached");
    }

    #[test]
    fn max_runs_bounds_the_rounds_of_one_pass() {
        let one = Box::new(T { name: "a", gates: vec![Box::new(G("ga"))], max_runs: 1 });
        let lp = Loop { tasks: vec![one as Box<dyn Task<Cx>>] };
        let mut cx = Cx::default().answer("ga", vec![not("one"), not("two")]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(cx.runs.len(), 1);
        assert_eq!(run.ended, Ended::BlockedAt { task: "a", gate: "ga", check: Check::HandBack("two".into()) });
    }

    #[test]
    fn running_or_hand_back_before_the_task_blocks_without_running_it() {
        for check in [Check::Running("CI pending".into()), Check::HandBack("deploy failed".into())] {
            let lp = Loop { tasks: vec![task("a", &["ga"]), task("b", &["gb"])] };
            let mut cx = Cx::default().answer("ga", vec![check.clone()]).answer("gb", vec![Check::Passed]);
            let run = lp.run(item(), &mut cx);
            assert!(cx.runs.is_empty());
            assert_eq!(run.ended, Ended::BlockedAt { task: "a", gate: "ga", check });
        }
    }

    #[test]
    fn running_after_the_task_waits_for_the_next_pass() {
        let lp = Loop { tasks: vec![task("a", &["ga"])] };
        let mut cx = Cx::default().answer("ga", vec![not("x"), Check::Running("gate.py green started".into())]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(cx.runs.len(), 1);
        assert_eq!(run.ended, Ended::BlockedAt { task: "a", gate: "ga", check: Check::Running("gate.py green started".into()) });
    }

    #[test]
    fn a_failed_run_ends_with_failed_at_and_a_stop_ends_with_stopped() {
        let lp = Loop { tasks: vec![task("a", &["ga"])] };
        let mut cx = Cx::default().answer("ga", vec![not("x")]).returns("a", Ran::Failed("push refused".into()));
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::FailedAt { task: "a", why: "push refused".into() });
        assert_eq!(run.tasks[0].checks.len(), 1, "gates are not checked after a failed run");

        let stop = Stop { phrase: "Claude limit reached", detail: "429".into() };
        let mut cx = Cx::default().answer("ga", vec![not("x")]).returns("a", Ran::Stop(stop.clone()));
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::Stopped(stop));
    }

    #[test]
    fn a_refused_run_ends_with_refused_at() {
        let lp = Loop { tasks: vec![task("a", &["ga"])] };
        let mut cx = Cx::default().answer("ga", vec![not("x")]).returns("a", Ran::Refused { guard: "no test change", why: "tests/x.rs".into() });
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::RefusedAt { task: "a", guard: "no test change", why: "tests/x.rs".into() });
    }

    #[test]
    fn a_failed_reread_stops_the_run() {
        let lp = Loop { tasks: vec![task("a", &["ga"]), task("b", &["gb"])] };
        let mut cx = Cx::default().answer("ga", vec![not("x"), Check::Passed]).answer("gb", vec![Check::Passed]);
        cx.reread_stop = true;
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::Stopped(Stop { phrase: "read failed", detail: "Linear".into() }));
        assert_eq!(run.tasks.len(), 1);
    }

    #[test]
    fn a_loop_with_no_tasks_finishes() {
        let lp: Loop<Cx> = Loop { tasks: vec![] };
        let run = lp.run(item(), &mut Cx::default());
        assert_eq!(run.ended, Ended::Finished);
        assert!(run.tasks.is_empty());
    }

    #[test]
    fn the_run_borrows_the_loop_and_is_seen_through_any_loop_run() {
        use crate::run::AnyLoopRun;
        let lp = Loop { tasks: vec![task("a", &["ga"])] };
        let mut cx = Cx::default().answer("ga", vec![Check::Passed]);
        let run = lp.run(item(), &mut cx);
        assert!(std::ptr::eq(run.r#loop, &lp));
        let any: &dyn AnyLoopRun = &run;
        assert_eq!(any.item(), &item());
        assert_eq!(any.ended(), &Ended::Finished);
    }

    #[test]
    fn a_gate_checked_again_inside_a_task_makes_it_fail() {
        struct Merge(Vec<Box<dyn Gate<Cx>>>);
        impl Task<Cx> for Merge {
            fn name(&self) -> &'static str {
                "merge"
            }
            fn gates(&self) -> Vec<&dyn Gate<Cx>> {
                self.0.iter().map(|g| g.as_ref()).collect()
            }
            fn run<'a>(&'a self, cx: &mut Cx, _: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
                match G("main unchanged").check(cx) {
                    Check::Passed => Ran::Ran("merged".into()),
                    _ => Ran::Failed("main moved".into()),
                }
            }
        }
        let lp = Loop { tasks: vec![Box::new(Merge(vec![Box::new(G("merged"))])) as Box<dyn Task<Cx>>] };
        let mut cx = Cx::default().answer("merged", vec![not("open")]).answer("main unchanged", vec![not("moved")]);
        let run = lp.run(item(), &mut cx);
        assert_eq!(run.ended, Ended::FailedAt { task: "merge", why: "main moved".into() });
    }
}
