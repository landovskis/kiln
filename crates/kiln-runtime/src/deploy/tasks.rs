//! The deploy loop's writes for one action, as tasks on the runner (`kiln_core::task`).
//!
//! Each write is a task whose gate is the write being done. The gates read the pass's own facts, as the plan read them and
//! as each task leaves them, so running the tasks reads nothing more than the plan did: a write that fails ends the run,
//! and the writes after it are not tried.

use kiln_core::run::{AnyLoopRun, Ended, GuardLog, Item, LoopRun};
use kiln_core::task::{Check, Context, Gate, Loop, Ran, Task};
use kiln_core::tracker::WorkItemRequest;

use crate::config::Config;
use crate::deploy::pass::Writes;
use crate::shared::source::SourceError;

/// One write of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    PostRecord,
    MoveToDone,
    RemoveLabel,
    RemoveWorktree,
    LabelFailed,
    PostHandedBack,
    MoveToWorking,
    FileFix,
    PostFixRecord,
    RemoveFailedLabel,
}

impl Write {
    fn name(self) -> &'static str {
        match self {
            Write::PostRecord => "post the record",
            Write::MoveToDone => "move to done",
            Write::RemoveLabel => "remove the label",
            Write::RemoveWorktree => "remove the worktree",
            Write::LabelFailed => "label deploy failed",
            Write::PostHandedBack => "post the handed-back record",
            Write::MoveToWorking => "move to working",
            Write::FileFix => "file the fix",
            Write::PostFixRecord => "post the fix record",
            Write::RemoveFailedLabel => "remove the deploy-failed label",
        }
    }

    /// What the stored action's detail calls it.
    fn done_text(self, cfg: &Config) -> String {
        match self {
            Write::PostRecord => "posted the record".to_string(),
            Write::MoveToDone => format!("moved to {}", cfg.done_state),
            Write::RemoveLabel => format!("removed the label {}", cfg.feasible_label),
            Write::RemoveWorktree => "removed the worktree and branch".to_string(),
            Write::LabelFailed => format!("labelled {}", cfg.deploy_failed_label),
            Write::PostHandedBack => "posted the handed-back record".to_string(),
            Write::MoveToWorking => format!("moved to {}", cfg.place.working),
            Write::FileFix => "filed the fix".to_string(),
            Write::PostFixRecord => "posted the fix record".to_string(),
            Write::RemoveFailedLabel => format!("removed the label {}", cfg.deploy_failed_label),
        }
    }
}

/// The writes of a deployed issue, a finished one and one handed back, in order.
pub(crate) const DEPLOYED: &[Write] = &[Write::PostRecord, Write::MoveToDone, Write::RemoveLabel, Write::RemoveWorktree];
pub(crate) const FINISHED: &[Write] = &[Write::MoveToDone, Write::RemoveLabel, Write::RemoveWorktree];
pub(crate) const HANDED_BACK: &[Write] = &[Write::LabelFailed, Write::PostHandedBack, Write::MoveToWorking];
/// A batch whose fix is Done: the failure is cleared, the fix's own deploy is recorded on the work item (so the merge loop
/// counts it deployed), and it is closed as any deployed one. The label goes first: a pass that stops after it is planned
/// again, the label being gone is no obstacle, while a label left behind a posted record would never be seen again.
pub(crate) const CLOSED_WITH_FIX: &[Write] = &[Write::RemoveFailedLabel, Write::PostRecord, Write::MoveToDone, Write::RemoveLabel, Write::RemoveWorktree];
/// The fix of a failed deploy: filed once for the batch, then recorded on each of its work items.
pub(crate) const FIX_FILED: &[Write] = &[Write::FileFix];
pub(crate) const FIX_RECORDED: &[Write] = &[Write::PostFixRecord];

/// The fix to file for a batch, and, once filed, its identifier.
pub(crate) struct Filing<'w> {
    /// The work items it is related to.
    pub batch: &'w [String],
    pub title: &'w str,
    pub description: &'w str,
    pub project_id: &'w str,
    /// The fix a work item of the batch already records: not searched for, but related to the batch.
    pub existing: Option<&'w str>,
    pub fix: Option<String>,
    /// The work items of the batch the fix could not be related to.
    pub unrelated: Vec<String>,
}

/// One issue's action: the ports to write through and what the pass knows is written.
pub(crate) struct Cx<'w> {
    pub cfg: &'w Config,
    pub w: &'w Writes<'w>,
    pub identifier: &'w str,
    pub branch: &'w str,
    pub body: &'w str,
    /// Set for `FileFix` alone.
    pub filing: Option<Filing<'w>>,
    pub written: Vec<Write>,
}

impl Context for Cx<'_> {}

/// Passes once the pass has made the write.
struct Written(Write);

impl<'w> Gate<Cx<'w>> for Written {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn check(&self, cx: &Cx<'w>) -> Check {
        if cx.written.contains(&self.0) { Check::Passed } else { Check::NotPassed(format!("{} is not done", self.0.name())) }
    }
}

struct WriteTask {
    write: Write,
    gate: Written,
}

impl<'w> Task<Cx<'w>> for WriteTask {
    fn name(&self) -> &'static str {
        self.write.name()
    }
    fn gates(&self) -> Vec<&dyn Gate<Cx<'w>>> {
        vec![&self.gate]
    }
    fn max_runs(&self) -> u32 {
        1
    }
    fn run<'a>(&'a self, cx: &mut Cx<'w>, _: Option<&str>, _: &mut GuardLog<'a, '_>) -> Ran {
        let (w, cfg, id) = (cx.w, cx.cfg, cx.identifier);
        let done: Result<(), SourceError> = match self.write {
            Write::PostRecord | Write::PostHandedBack | Write::PostFixRecord => w.issues.post_comment(id, cx.body),
            Write::MoveToDone => w.issues.set_state(id, &cfg.done_state),
            Write::RemoveLabel => w.issues.remove_label(id, &cfg.feasible_label),
            Write::RemoveWorktree => w.worktrees.remove(id, cx.branch),
            Write::LabelFailed => w.issues.add_label(id, &cfg.deploy_failed_label),
            Write::MoveToWorking => w.issues.set_state(id, &cfg.place.working),
            Write::RemoveFailedLabel => w.issues.remove_label(id, &cfg.deploy_failed_label),
            // Made below, which needs the context whole.
            Write::FileFix => Ok(()),
        };
        let mut text = self.write.done_text(cfg);
        let done = match (self.write, done) {
            (Write::FileFix, _) => file_fix(cx).map(|fix| text = format!("filed the fix {fix}")),
            (_, done) => done,
        };
        match done {
            Ok(()) => {
                cx.written.push(self.write);
                Ran::Ran(text)
            }
            Err(e) => Ran::Failed(format!("{text}: {e}")),
        }
    }
}

/// Files the batch's fix unless the batch already records it or the first of its work items has it, relates it to the batch,
/// and keeps its identifier, even when a relation fails (the record on the work items is what stops a second filing). The
/// Urgent priority and the intake state are the point: the fix goes through the whole line like any work item.
fn file_fix(cx: &mut Cx<'_>) -> Result<String, SourceError> {
    let (creator, cfg) = (cx.w.creator, cx.cfg);
    let filing = cx.filing.as_mut().ok_or_else(|| SourceError::Malformed("no fix to file".to_string()))?;
    let first = filing.batch.first().ok_or_else(|| SourceError::Malformed("a fix needs a work item to relate to".to_string()))?;
    let found = match filing.existing {
        Some(fix) => Some(fix.to_string()),
        None => creator.find_filed(first, filing.title)?,
    };
    let (fix, unrelated) = match found {
        Some(fix) => {
            filing.fix = Some(fix.clone());
            let unrelated = creator.relate_fix(&fix, filing.batch)?;
            (fix, unrelated)
        }
        None => {
            let filed = creator.create_work_item(&WorkItemRequest {
                team: &cfg.linear_team,
                project_id: filing.project_id,
                state: &cfg.place.intake,
                title: filing.title,
                description: filing.description,
                related_to: filing.batch,
                priority: URGENT,
            })?;
            (filed.identifier, filed.unrelated)
        }
    };
    filing.fix = Some(fix.clone());
    filing.unrelated = unrelated.iter().map(|(item, _)| item.clone()).collect();
    if unrelated.is_empty() {
        return Ok(fix);
    }
    let named: Vec<String> = unrelated.iter().map(|(item, why)| format!("{item} ({why})")).collect();
    Err(SourceError::Malformed(format!("{fix} is filed but not related to {}", named.join(", "))))
}

/// The tracker's priority number of Urgent.
const URGENT: u8 = 1;

/// The loop of an action's writes, in order.
pub(crate) fn writes_loop<'w>(writes: &[Write]) -> Loop<Cx<'w>> {
    Loop { tasks: writes.iter().map(|&write| Box::new(WriteTask { write, gate: Written(write) }) as Box<dyn Task<Cx<'w>>>).collect() }
}

/// What the stored action's detail says of a run, and the failing write with its error: the writes done, joined, then
/// `failed at <write>: <error>` when one failed.
pub(crate) fn detail(run: &LoopRun<'_, Cx<'_>>) -> (String, Option<String>) {
    let done: Vec<&str> = run.tasks.iter().flat_map(|t| &t.ran).filter_map(|r| if let Ran::Ran(text) = r { Some(text.as_str()) } else { None }).collect();
    match &run.ended {
        Ended::FailedAt { why, .. } => {
            let before = if done.is_empty() { String::new() } else { format!("{}; ", done.join(", ")) };
            (format!("{before}failed at {why}"), Some(why.clone()))
        }
        _ => (done.join(", "), None),
    }
}

/// Makes one issue's writes in order, stopping at the first that fails, and hands the run to `seen` (the store's
/// recording) before it is dropped.
pub(crate) fn make_writes(writes: &[Write], cx: &mut Cx<'_>, seen: impl FnOnce(&dyn AnyLoopRun)) -> (String, Option<String>) {
    let lp = writes_loop(writes);
    let run = lp.run(Item(cx.identifier.to_string()), cx);
    seen(&run);
    detail(&run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::pass::Worktrees;
    use crate::linear::write::IssueWriter;
    use crate::shared::testutil::{config, project};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Rec {
        calls: RefCell<Vec<String>>,
        fail: Option<&'static str>,
    }
    impl Rec {
        fn note(&self, call: String) -> Result<(), SourceError> {
            let refused = self.fail.is_some_and(|f| call.starts_with(f));
            self.calls.borrow_mut().push(call);
            if refused { Err(SourceError::Command("refused".into())) } else { Ok(()) }
        }
    }
    impl IssueWriter for Rec {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.note(format!("post {id} {body}"))
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            self.note(format!("state {id} {state}"))
        }
        fn add_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.note(format!("label {id} {label}"))
        }
        fn remove_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.note(format!("unlabel {id} {label}"))
        }
    }
    impl kiln_core::tracker::WorkItemCreator for Rec {
        fn looks_in(&self, _: &str) -> bool {
            true
        }
        fn create_in_triage(&self, _: &str, _: &str, _: &str, _: &str, _: &str) -> Result<String, SourceError> {
            unreachable!()
        }
        fn find_filed(&self, _: &str, _: &str) -> Result<Option<String>, SourceError> {
            unreachable!()
        }
        fn create_work_item(&self, _: &kiln_core::tracker::WorkItemRequest) -> Result<kiln_core::tracker::FixFiled, SourceError> {
            unreachable!()
        }
        fn relate_fix(&self, _: &str, _: &[String]) -> Result<Vec<(String, String)>, SourceError> {
            unreachable!()
        }
    }
    impl Worktrees for Rec {
        fn remove(&self, id: &str, branch: &str) -> Result<(), SourceError> {
            self.note(format!("worktree {id} {branch}"))
        }
    }

    fn make(writes: &[Write], rec: &Rec) -> (String, Option<String>, Vec<String>) {
        let cfg = config(vec![project("p1", false)]);
        let w = Writes { issues: rec, creator: rec, worktrees: rec, store: None };
        let mut cx =
            Cx { cfg: &cfg, w: &w, identifier: "CLM-7", branch: "factory/clm-7", body: "**Factory \u{b7} deployed** x", filing: None, written: vec![] };
        let (detail, failure) = make_writes(writes, &mut cx, |_| {});
        (detail, failure, rec.calls.borrow().clone())
    }

    #[test]
    fn every_write_is_made_in_order_and_named_in_the_detail() {
        let rec = Rec::default();
        let (detail, failure, calls) = make(DEPLOYED, &rec);
        assert_eq!(failure, None);
        assert_eq!(detail, "posted the record, moved to Done, removed the label S-feasible, removed the worktree and branch");
        assert_eq!(calls, ["post CLM-7 **Factory \u{b7} deployed** x", "state CLM-7 Done", "unlabel CLM-7 S-feasible", "worktree CLM-7 factory/clm-7"]);
    }

    #[test]
    fn a_failing_write_stops_the_writes_after_it() {
        let rec = Rec { fail: Some("unlabel"), ..Rec::default() };
        let (detail, failure, calls) = make(FINISHED, &rec);
        assert_eq!(calls, ["state CLM-7 Done", "unlabel CLM-7 S-feasible"]);
        assert_eq!(failure.as_deref(), Some("removed the label S-feasible: command failed: refused"));
        assert!(detail.starts_with("moved to Done; failed at removed the label S-feasible: "), "{detail}");
    }

    #[test]
    fn a_first_write_that_fails_has_nothing_before_it() {
        let rec = Rec { fail: Some("label"), ..Rec::default() };
        let (detail, failure, calls) = make(HANDED_BACK, &rec);
        assert_eq!(calls.len(), 1);
        assert!(detail.starts_with("failed at labelled "), "{detail}");
        assert!(failure.is_some());
    }
}
