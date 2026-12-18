//! Agent tasks: tasks done by a model station, limited by guards.
//!
//! A before guard limits what the agent may do while it runs; an after guard judges what it produced, and only output
//! every after guard allows leaves the sandbox. [`Task::run`] of an agent task is written once, here.

use std::path::PathBuf;

use crate::run::GuardLog;
use crate::task::{Gate, Ran, Task};

/// When a guard acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Before,
    After,
}

/// An after guard's verdict on a station's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Nothing is imported.
    Refuse(String),
    /// The station is asked again once; a second retry counts as a refusal.
    Retry(String),
}

/// What the station may do while it runs, as the before guards leave it. The sandbox's command is built from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
}

/// What a station produced, before anything leaves the sandbox.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentOutput {
    pub answer: serde_json::Value,
    pub bundle: Option<PathBuf>,
    pub commits: Vec<String>,
    pub changed: Vec<PathBuf>,
}

/// A limit on an agent task.
pub trait Guard {
    fn name(&self) -> &'static str;
    fn when(&self) -> When;
    /// A before guard's limit on the station's run.
    fn limit(&self, _policy: &mut SandboxPolicy) {}
    /// An after guard's judgement of the station's output.
    fn judge(&self, _out: &AgentOutput) -> Verdict {
        Verdict::Allow
    }
}

/// A task done by a model station. Its [`Task`] implementation is the one below.
pub trait AgentTask<C> {
    fn name(&self) -> &'static str;
    fn gates(&self) -> Vec<&dyn Gate<C>>;
    fn max_runs(&self) -> u32 {
        2
    }
    fn station(&self) -> &'static str;
    fn prompt(&self, cx: &C, problems: Option<&str>) -> String;
    fn guards(&self) -> Vec<&dyn Guard>;
    /// Runs the station under `policy` through the context's sandbox port. An error is the task's run (failed, stop).
    fn call(&self, cx: &mut C, prompt: &str, policy: &SandboxPolicy) -> Result<AgentOutput, Ran>;
    /// Takes output every after guard allowed: imports it, posts what it says.
    fn accept(&self, cx: &mut C, out: AgentOutput) -> Ran;
}

impl<C, T: AgentTask<C>> Task<C> for T {
    fn name(&self) -> &'static str {
        AgentTask::name(self)
    }
    fn gates(&self) -> Vec<&dyn Gate<C>> {
        AgentTask::gates(self)
    }
    fn max_runs(&self) -> u32 {
        AgentTask::max_runs(self)
    }
    fn run<'a>(&'a self, cx: &mut C, problems: Option<&str>, log: &mut GuardLog<'a, '_>) -> Ran {
        let guards = AgentTask::guards(self);
        let mut policy = SandboxPolicy::default();
        for guard in guards.iter().filter(|g| g.when() == When::Before) {
            guard.limit(&mut policy);
            log.record(*guard, Verdict::Allow);
        }
        let mut prompt = self.prompt(cx, problems);
        let mut retried = false;
        loop {
            let out = match self.call(cx, &prompt, &policy) {
                Ok(out) => out,
                Err(ran) => return ran,
            };
            let (mut refused, mut retry) = (None, None);
            for guard in guards.iter().filter(|g| g.when() == When::After) {
                let verdict = guard.judge(&out);
                match &verdict {
                    Verdict::Allow => {}
                    Verdict::Refuse(why) => refused = refused.or_else(|| Some((guard.name(), why.clone()))),
                    Verdict::Retry(why) => retry = retry.or_else(|| Some((guard.name(), why.clone()))),
                }
                log.record(*guard, verdict);
            }
            if let Some((guard, why)) = refused {
                return Ran::Refused { guard, why };
            }
            match retry {
                None => return self.accept(cx, out),
                Some((guard, why)) if retried => return Ran::Refused { guard, why },
                Some((_, why)) => {
                    retried = true;
                    prompt = self.prompt(cx, Some(&why));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{Ended, Item};
    use crate::task::{Check, Context, Loop, Stop};
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Cx {
        outputs: VecDeque<Result<AgentOutput, Ran>>,
        calls: Vec<(String, SandboxPolicy)>,
        accepted: Vec<AgentOutput>,
        done: bool,
    }
    impl Context for Cx {}

    struct Done;
    impl Gate<Cx> for Done {
        fn name(&self) -> &'static str {
            "record at head"
        }
        fn check(&self, cx: &Cx) -> Check {
            if cx.done { Check::Passed } else { Check::NotPassed("no record".into()) }
        }
    }

    struct Deny(&'static str);
    impl Guard for Deny {
        fn name(&self) -> &'static str {
            "read-only"
        }
        fn when(&self) -> When {
            When::Before
        }
        fn limit(&self, policy: &mut SandboxPolicy) {
            policy.disallowed_tools.push(self.0.into());
        }
    }

    /// An after guard that gives the verdict named in the answer's field of its name, else allows.
    struct Judge(&'static str);
    impl Guard for Judge {
        fn name(&self) -> &'static str {
            self.0
        }
        fn when(&self) -> When {
            When::After
        }
        fn judge(&self, out: &AgentOutput) -> Verdict {
            match out.answer.get(self.0).and_then(|v| v.as_str()) {
                Some("refuse") => Verdict::Refuse(format!("{} refuses", self.0)),
                Some("retry") => Verdict::Retry(format!("{} asks again", self.0)),
                _ => Verdict::Allow,
            }
        }
    }

    struct Station {
        gates: Vec<Box<dyn Gate<Cx>>>,
        guards: Vec<Box<dyn Guard>>,
    }
    impl AgentTask<Cx> for Station {
        fn name(&self) -> &'static str {
            "review"
        }
        fn gates(&self) -> Vec<&dyn Gate<Cx>> {
            self.gates.iter().map(|g| g.as_ref()).collect()
        }
        fn station(&self) -> &'static str {
            "reviewer"
        }
        fn prompt(&self, _: &Cx, problems: Option<&str>) -> String {
            format!("review; problems: {}", problems.unwrap_or("none"))
        }
        fn guards(&self) -> Vec<&dyn Guard> {
            self.guards.iter().map(|g| g.as_ref()).collect()
        }
        fn call(&self, cx: &mut Cx, prompt: &str, policy: &SandboxPolicy) -> Result<AgentOutput, Ran> {
            cx.calls.push((prompt.into(), policy.clone()));
            cx.outputs.pop_front().expect("a scripted output")
        }
        fn accept(&self, cx: &mut Cx, out: AgentOutput) -> Ran {
            cx.accepted.push(out);
            cx.done = true;
            Ran::Ran("posted".into())
        }
    }

    fn station() -> Station {
        Station {
            gates: vec![Box::new(Done)],
            guards: vec![Box::new(Deny("Write")), Box::new(Judge("schema")), Box::new(Deny("Edit")), Box::new(Judge("paths"))],
        }
    }

    fn out(answer: serde_json::Value) -> Result<AgentOutput, Ran> {
        Ok(AgentOutput { answer, ..AgentOutput::default() })
    }

    fn run(outputs: Vec<Result<AgentOutput, Ran>>) -> (Cx, Ended, Vec<(&'static str, u32, Verdict)>) {
        let lp = Loop { tasks: vec![Box::new(station()) as Box<dyn Task<Cx>>] };
        let mut cx = Cx { outputs: outputs.into(), ..Cx::default() };
        let r = lp.run(Item("CLM-2".into()), &mut cx);
        let guards = r.tasks[0].guards.iter().map(|g| (g.guard.name(), g.round, g.verdict.clone())).collect();
        let ended = r.ended.clone();
        (cx, ended, guards)
    }

    #[test]
    fn before_guards_reach_the_policy_in_order_and_allowed_output_is_accepted() {
        let (cx, ended, guards) = run(vec![out(serde_json::json!({}))]);
        assert_eq!(ended, Ended::Finished);
        assert_eq!(cx.calls.len(), 1);
        assert_eq!(cx.calls[0].0, "review; problems: none");
        assert_eq!(cx.calls[0].1.disallowed_tools, ["Write", "Edit"]);
        assert_eq!(cx.accepted.len(), 1);
        assert_eq!(guards, [("read-only", 1, Verdict::Allow), ("read-only", 1, Verdict::Allow), ("schema", 1, Verdict::Allow), ("paths", 1, Verdict::Allow)]);
    }

    #[test]
    fn every_after_guard_is_asked_and_a_refusal_imports_nothing() {
        let (cx, ended, guards) = run(vec![out(serde_json::json!({"schema": "refuse", "paths": "refuse"}))]);
        assert!(cx.accepted.is_empty());
        assert_eq!(ended, Ended::RefusedAt { task: "review", guard: "schema", why: "schema refuses".into() });
        let after: Vec<_> = guards.iter().filter(|g| g.0 != "read-only").map(|g| g.0).collect();
        assert_eq!(after, ["schema", "paths"]);
    }

    #[test]
    fn a_refusal_wins_over_a_retry() {
        let (cx, ended, _) = run(vec![out(serde_json::json!({"schema": "retry", "paths": "refuse"}))]);
        assert_eq!(cx.calls.len(), 1);
        assert_eq!(ended, Ended::RefusedAt { task: "review", guard: "paths", why: "paths refuses".into() });
    }

    #[test]
    fn a_retry_asks_the_station_once_more_with_the_reason() {
        let (cx, ended, guards) = run(vec![out(serde_json::json!({"paths": "retry"})), out(serde_json::json!({}))]);
        assert_eq!(ended, Ended::Finished);
        assert_eq!(cx.calls.len(), 2);
        assert_eq!(cx.calls[1].0, "review; problems: paths asks again");
        assert_eq!(cx.calls[1].1.disallowed_tools, ["Write", "Edit"], "the same limits");
        assert_eq!(cx.accepted.len(), 1);
        assert_eq!(guards.iter().filter(|g| g.0 == "paths").count(), 2);
        assert!(guards.iter().all(|g| g.1 == 1), "one run of the task, whatever the station's calls");
    }

    #[test]
    fn a_second_retry_from_any_guard_counts_as_a_refusal() {
        let (cx, ended, _) = run(vec![out(serde_json::json!({"paths": "retry"})), out(serde_json::json!({"schema": "retry"}))]);
        assert_eq!(cx.calls.len(), 2);
        assert!(cx.accepted.is_empty());
        assert_eq!(ended, Ended::RefusedAt { task: "review", guard: "schema", why: "schema asks again".into() });
    }

    #[test]
    fn a_station_that_fails_or_stops_is_the_task_s_run() {
        let (cx, ended, _) = run(vec![Err(Ran::Failed("sandbox did not start".into()))]);
        assert!(cx.accepted.is_empty());
        assert_eq!(ended, Ended::FailedAt { task: "review", why: "sandbox did not start".into() });

        let stop = Stop { phrase: "Claude login failed", detail: "401".into() };
        let (_, ended, _) = run(vec![Err(Ran::Stop(stop.clone()))]);
        assert_eq!(ended, Ended::Stopped(stop));
    }

    #[test]
    fn an_agent_task_whose_gates_pass_never_calls_the_station() {
        let lp = Loop { tasks: vec![Box::new(station()) as Box<dyn Task<Cx>>] };
        let mut cx = Cx { done: true, ..Cx::default() };
        let r = lp.run(Item("CLM-3".into()), &mut cx);
        assert_eq!(r.ended, Ended::Finished);
        assert!(cx.calls.is_empty());
        assert!(r.tasks[0].guards.is_empty());
    }
}
