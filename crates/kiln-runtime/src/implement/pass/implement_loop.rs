use std::ops::ControlFlow;

use kiln_core::facts::{IssueFacts, RawIssue};
use kiln_core::record::{Flow, RecordKind, parse_record};
use kiln_core::run::{Ended, GuardLog};
use kiln_core::task::{Check, Context, Gate, Loop, Ran, Task};

use crate::implement::rules::{Step, issue_flow, next_step};
use crate::implement::workspace::{WorkIssue, WorkspaceProblem};
use crate::shared::source::IssueText;
use crate::shared::work_item_worker::PhaseLoop;

use super::{
    ACCEPT, Ctx, EVIDENCE, End, GREEN, GREEN_GUARDED, ImplementEnv, NO_VERDICT, NOCATCH, Next, RECORD_START, RED, SITE_SETUP, STATION_WASTED, allowed, build,
    code_flow, evidence, failed, findings_text, gate, hand_back, plan_body, plan_gate, prepare, read_facts, review, tests_flow,
};

/// Actions one issue gets in one pass; each is a station, a gate poll or a write, followed by a fresh read.
const MAX_ACTIONS: usize = 16;
/// Every counter a person's "continue" resets (the merge station's included).
const COUNTERS: [&str; 13] =
    [GREEN, EVIDENCE, SITE_SETUP, NO_VERDICT, NOCATCH, RED, ACCEPT, GREEN_GUARDED, STATION_WASTED, "merge-fix", "merge-main", "merge-rerun", "merge-wait"];

/// A task can be due again with different inputs, for example after a review or a rebase.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImplementTask {
    Workspace,
    Build,
    Gate,
    RedBuild,
    RedGate,
    Implement,
    GreenGate,
    Review,
    Evidence,
    Prepare,
    Rejection,
    HandBack,
}

impl ImplementTask {
    fn for_step(step: Step) -> Option<Self> {
        Some(match step {
            Step::CreateWorkspace => Self::Workspace,
            Step::Build { .. } => Self::Build,
            Step::Gate => Self::Gate,
            Step::RedBuild => Self::RedBuild,
            Step::RedGate => Self::RedGate,
            Step::ImplementBuild { .. } => Self::Implement,
            Step::GreenGate => Self::GreenGate,
            Step::Review => Self::Review,
            Step::Evidence | Step::OpenOrEditPr => Self::Evidence,
            Step::Prepare => Self::Prepare,
            Step::Rejection { .. } => Self::Rejection,
            Step::HandBack(_) => Self::HandBack,
            Step::Skip(_) => return None,
        })
    }
}

struct Pending {
    facts: IssueFacts,
    text: IssueText,
    flow: Flow,
    step: Step,
}

/// The current facts select the next task. Only a task that advances the item triggers another read.
pub(super) struct ImplementLoop<'a> {
    env: &'a ImplementEnv<'a>,
    raw: &'a RawIssue,
    pending: Option<Pending>,
    end: Option<End>,
    actions: Vec<String>,
    /// The pre-implement hooks run once, before the first step that has a workspace.
    hooked: bool,
}

impl Context for ImplementLoop<'_> {
    fn reread(&mut self) -> Result<(), kiln_core::task::Stop> {
        if self.end.is_none() {
            match self.read_next() {
                Ok(pending) => self.pending = Some(pending),
                Err(end) => self.end = Some(end),
            }
        }
        Ok(())
    }
}

impl PhaseLoop for ImplementLoop<'_> {
    type Outcome = (End, Vec<String>);

    fn item(&self) -> &str {
        &self.raw.key.identifier
    }

    fn start(&mut self) -> Result<(), Self::Outcome> {
        self.pending = Some(self.read_next().map_err(|end| (end, Vec::new()))?);
        Ok(())
    }

    fn tasks(&self) -> Loop<Self> {
        use ImplementTask::*;
        let flow = self.pending.as_ref().expect("the first read established the flow").flow;
        let tasks: &[ImplementTask] = match flow {
            Flow::Code => &[Workspace, RedBuild, RedGate, Implement, GreenGate, Review, Evidence, Prepare, Rejection, HandBack],
            Flow::Docs | Flow::Tests => &[Workspace, Build, Gate, Review, Evidence, Prepare, HandBack],
        };
        Loop { tasks: tasks.iter().map(|&task| Box::new(task) as Box<dyn Task<Self>>).collect() }
    }

    fn finish(&mut self, ended: Ended) -> ControlFlow<Self::Outcome> {
        let end = match ended {
            Ended::Finished if self.pending.is_some() => return ControlFlow::Continue(()),
            Ended::Finished | Ended::BlockedAt { .. } => self.end.take().expect("the item stopped"),
            Ended::Stopped(stop) => End::Stop(stop),
            Ended::FailedAt { why, .. } | Ended::RefusedAt { why, .. } => End::Failed(why),
        };
        ControlFlow::Break((end, std::mem::take(&mut self.actions)))
    }
}

impl Gate<ImplementLoop<'_>> for ImplementTask {
    fn name(&self) -> &'static str {
        "next step"
    }

    fn check(&self, cx: &ImplementLoop) -> Check {
        match &cx.end {
            Some(End::Waiting(why)) => return Check::Running(why.clone()),
            Some(End::HandedBack(why)) => return Check::HandBack(why.clone()),
            _ => {}
        }
        if cx.pending.as_ref().and_then(|p| Self::for_step(p.step)) == Some(*self) { Check::NotPassed("step due".into()) } else { Check::Passed }
    }
}

impl<'cx> Task<ImplementLoop<'cx>> for ImplementTask {
    fn name(&self) -> &'static str {
        match self {
            Self::Workspace => "create workspace",
            Self::Build => "write changes",
            Self::Gate => "check changes",
            Self::RedBuild => "write failing tests",
            Self::RedGate => "red gate",
            Self::Implement => "implement",
            Self::GreenGate => "green gate",
            Self::Review => "review",
            Self::Evidence => "evidence and PR",
            Self::Prepare => "prepare PR",
            Self::Rejection => "address rejection",
            Self::HandBack => "hand back",
        }
    }

    fn gates(&self) -> Vec<&dyn Gate<ImplementLoop<'cx>>> {
        vec![self]
    }

    fn run<'a>(&'a self, cx: &mut ImplementLoop, _: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
        let pending = cx.pending.take().expect("the next step gate selected this task");
        match cx.act(&pending.facts, &pending.text, pending.step, pending.flow) {
            Ok(Next::Again(what)) => {
                cx.actions.push(what.clone());
                if cx.actions.len() == MAX_ACTIONS {
                    cx.end = Some(End::Waiting(format!("{MAX_ACTIONS} actions in one pass; the next pass goes on")));
                }
                Ran::Ran(what)
            }
            Ok(Next::Moved(what)) => {
                cx.actions.push(what.clone());
                cx.end = Some(End::Skipped("the issue is in review".to_string()));
                Ran::Ran(what)
            }
            Ok(Next::End(end)) | Err(end) => match end {
                End::Failed(why) => Ran::Failed(why),
                End::Stop(stop) => Ran::Stop(stop),
                End::Waiting(ref why) | End::HandedBack(ref why) | End::Skipped(ref why) => {
                    let detail = why.clone();
                    cx.end = Some(end);
                    Ran::Ran(detail)
                }
            },
        }
    }
}

impl<'a> ImplementLoop<'a> {
    pub(super) fn new(env: &'a ImplementEnv<'a>, raw: &'a RawIssue) -> Self {
        Self { env, raw, pending: None, end: None, actions: Vec::new(), hooked: false }
    }

    fn read_next(&self) -> Result<Pending, End> {
        let env = self.env;
        if (env.interrupted)() {
            return Err(End::Waiting("the pass was interrupted".to_string()));
        }
        let (facts, text) = read_facts(env, self.raw).map_err(End::Failed)?;
        if self.actions.is_empty() {
            continue_check(env, &facts, &text).map_err(End::Failed)?;
        }
        let Some(step) = next_step(&facts, &env.cfg.place, env.trust) else {
            return Err(End::Skipped("not the implement loop's".to_string()));
        };
        let flow = issue_flow(&facts, env.trust);
        // A `tests` record that is older than the newest plan was made under other faults: the gate runs again.
        let step =
            if flow == Flow::Tests && matches!(step, Step::Review | Step::Evidence | Step::OpenOrEditPr | Step::Prepare) && tests_flow::stale(env, &facts) {
                Step::Gate
            } else {
                step
            };
        let step = allowed(step, flow);
        if let Step::Skip(why) = step {
            return Err(End::Skipped(why.to_string()));
        }
        Ok(Pending { facts, text, flow, step })
    }

    fn act(&mut self, facts: &IssueFacts, text: &IssueText, step: Step, flow: Flow) -> Result<Next, End> {
        let env = self.env;
        let raw = self.raw;
        let id = raw.key.identifier.as_str();
        match step {
            Step::Skip(why) => return Err(End::Skipped(why.to_string())),
            Step::HandBack(why) => {
                return hand_back(env, id, &env.cfg.needs_review_label, None, why).map(|()| Next::End(End::HandedBack(why.to_string())));
            }
            _ => {}
        }
        // The worktree is the first irreversible step: a new plan is checked for a person's approval before it is made.
        if step == Step::CreateWorkspace {
            plan_gate(env, id, facts)?;
        }
        let work = WorkIssue { key: id.to_string(), branch: raw.branch.clone(), flow };
        let ws = match env.git.ensure_workspace(&work, (env.now)()) {
            Ok(ws) => ws,
            Err(WorkspaceProblem::HandBack(why)) => {
                return hand_back(env, id, &env.cfg.needs_review_label, None, &why).map(|()| Next::End(End::HandedBack(why)));
            }
            Err(WorkspaceProblem::Busy) => {
                return Err(End::Waiting("the heavy steps are at their limit; the workspace is set up next pass".to_string()));
            }
            Err(WorkspaceProblem::Error(why)) => return failed(why),
        };
        if step == Step::CreateWorkspace {
            return Ok(Next::Again(format!("workspace ready at {}", ws.dir.display())));
        }
        if !self.hooked {
            env.git.pre_implement(&work, &ws.dir).or_else(failed)?;
            self.hooked = true;
        }
        let Some(head) = facts.worktree.as_ref().map(|w| w.head.clone()) else {
            return failed("the worktree has no head");
        };
        let plan = plan_body(facts, text, env.trust).ok_or_else(|| End::Failed("the plan record's comment cannot be found".to_string()))?;
        let cx = Ctx { id, raw, facts, text, plan, ws, head, work, flow };
        // A finished gate that nobody needs any more frees its heavy slot. The gate step and Prepare keep theirs: the first collects
        // its own, and Prepare may be driving one (the merge station's project checks of a fix, or the recheck after a rebase) that
        // runs until a later pass reads it.
        if !matches!(step, Step::Gate | Step::Prepare) {
            env.gates.release(id, cx.gate_name());
        }
        // The code flow's steps are its own: none of the docs or tests flows' stations runs for a code issue.
        if flow == Flow::Code {
            return code_flow::act_code(env, &cx, step);
        }
        match step {
            Step::Build { findings } => {
                let problems = if findings { Some(findings_text(env, &cx)?) } else { None };
                if flow == Flow::Tests {
                    let back = problems.as_deref().map_or(tests_flow::Back::Nothing, tests_flow::Back::Findings);
                    return tests_flow::build_tests(env, &cx, back);
                }
                build(env, &cx, problems.as_deref())
            }
            Step::Gate => gate(env, &cx),
            Step::Review => review(env, &cx),
            Step::Evidence | Step::OpenOrEditPr => evidence(env, &cx),
            Step::Prepare => prepare(env, &cx),
            Step::RedBuild | Step::RedGate | Step::ImplementBuild { .. } | Step::GreenGate | Step::Rejection { .. } => {
                Err(End::Failed("a code-flow step reached a station of another flow".to_string()))
            }
            Step::CreateWorkspace | Step::Skip(_) | Step::HandBack(_) => unreachable!("handled above"),
        }
    }
}

/// A "continue" is a plain comment of an allowed author (the person who runs the factory, who may share Kiln's own account):
/// not a factory record, which Kiln itself writes, and not a stranger's word, which lifts no bound.
fn is_continue(env: &ImplementEnv, c: &kiln_core::record::Comment) -> bool {
    env.cfg.allowed_authors.contains(&c.author) && parse_record(c).is_none() && !c.body.trim_start().starts_with(RECORD_START)
}

/// A person's comment later than the newest hand-back is a "continue" (see `is_continue`): every counter of the issue starts again, once per such
/// comment. The counters of the merge station live as long as the PR, so without this an issue handed back for them could never
/// be taken up again.
fn continue_check(env: &ImplementEnv, facts: &IssueFacts, text: &IssueText) -> Result<(), String> {
    let id = &facts.key.identifier;
    let Some(handed) = facts.records.iter().filter(|r| env.trust.counts(r) && matches!(r.kind, RecordKind::HandedBack { .. })).map(|r| r.created_at).max()
    else {
        return Ok(());
    };
    let Some(person) = text.comments.iter().filter(|c| c.created_at > handed && is_continue(env, c)).map(|c| c.created_at).max() else {
        return Ok(());
    };
    let seen = env.store.mark(id, "continued").map_err(|e| e.to_string())?;
    if seen.is_none_or(|at| person > at) {
        for kind in COUNTERS {
            env.store.reset_round(id, kind).map_err(|e| e.to_string())?;
        }
        env.store.set_mark(id, "continued", person).map_err(|e| e.to_string())?;
    }
    Ok(())
}
