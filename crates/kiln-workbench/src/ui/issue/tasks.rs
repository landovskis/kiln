//! The current phase's task strip. Place history describes the workflow, while
//! a live station or blocking attempt identifies the specific task within it.
use kiln_api::{Column, Issue, PlaceName, RunEnd};

use crate::ui::shared::runs::column_heading;

#[derive(Clone, Debug, PartialEq)]
pub struct Tasks {
    pub phase: &'static str,
    pub names: &'static [&'static str],
    pub current: Option<&'static str>,
}

const CODE: &[&str] = &["Workspace", "Write failing tests", "Red gate", "Implement", "Green gate", "Review", "Evidence & PR", "Prepare PR"];
const CHANGES: &[&str] = &["Workspace", "Write changes", "Check changes", "Review", "Evidence & PR", "Prepare PR"];

fn build(issue: &Issue, place: &PlaceName, active: Option<&str>) -> (&'static [&'static str], Option<&'static str>) {
    use PlaceName::*;
    // The issue API has no flow field. Use the most recent flow-specific station
    // when available, and keep the write/check labels generic otherwise.
    let flow = |name: &str| match name {
        "testwriter" | "implement" | "red gate" | "green gate" | "write failing tests" => Some(true),
        "writer" | "write changes" | "docs gate" | "tests gate" | "check changes" => Some(false),
        _ => None,
    };
    let code = active
        .and_then(flow)
        .or_else(|| issue.attempts.iter().filter_map(|a| flow(&a.station).map(|code| (a.ended_at, code))).max_by_key(|a| a.0).map(|a| a.1))
        .unwrap_or(matches!(place, BuildImplement | RejectedNotBuilt { .. }));
    if matches!(active, Some("address rejection")) || (active.is_none() && matches!(place, RejectedNotBuilt { .. })) {
        return (&["Address rejection", "Implement", "Green gate", "Review", "Evidence & PR", "Prepare PR"], Some("Address rejection"));
    }
    let names = if code { CODE } else { CHANGES };
    let current = match active {
        Some("testwriter" | "write failing tests") => "Write failing tests",
        Some("writer" | "write changes") => "Write changes",
        Some("red gate") => "Red gate",
        Some("implement") => "Implement",
        Some("green gate") => "Green gate",
        Some("docs gate" | "tests gate" | "check changes") => "Check changes",
        Some("reviewer" | "review") => "Review",
        Some("capture" | "walkthrough" | "evidencecheck" | "evidence and PR") => "Evidence & PR",
        Some("prepare PR") => "Prepare PR",
        Some("create workspace") => "Workspace",
        Some(_) => return (names, None),
        None => match place {
            MakeWorktree => "Workspace",
            BuildFromPlan { gate_first: false } if code => "Write failing tests",
            BuildFromPlan { gate_first: true } if code => "Red gate",
            BuildFromPlan { gate_first: false } => "Write changes",
            BuildFromPlan { gate_first: true } => "Check changes",
            BuildImplement | FindingsAtHead if code => "Implement",
            FindingsAtHead => "Write changes",
            Review | ReviewOwed => "Review",
            EvidenceAndPr => "Evidence & PR",
            Prepare => "Prepare PR",
            _ => return (names, None),
        },
    };
    (names, Some(current))
}

// Only a stop from the current visit can describe the next task. Later
// observations of the same place must not erase the runner's diagnosis.
fn stopped_task<'a>(issue: &'a Issue, place: &PlaceName) -> Option<&'a str> {
    let run = issue.runs.iter().filter(|r| Column::of_phase(&r.phase) == Some(place.column())).max_by_key(|r| (r.at, r.id))?;
    let previous = issue.place_history.iter().filter(|p| p.at <= run.at).max_by_key(|p| p.at)?;
    if previous.place != *place || issue.place_history.iter().any(|p| p.at > run.at && p.place != *place) {
        return None;
    }
    match &run.end {
        RunEnd::Blocked { task, .. } | RunEnd::Failed { task, .. } | RunEnd::Refused { task, .. } => Some(task),
        _ => None,
    }
}

pub fn phase_tasks(issue: &Issue, place: &PlaceName) -> Option<Tasks> {
    let phase = place.column();
    let running = issue.running.as_deref().and_then(|s| s.strip_suffix(" running"));
    let stalled = issue.stalled_attempt.filter(|_| issue.stalled).and_then(|i| issue.attempts.get(i)).map(|a| a.station.as_str());
    let active = running.or(stalled).or_else(|| stopped_task(issue, place));
    let (names, current): (&[&str], _) = match phase {
        Column::Intake => (&["Triage", "Record verdict"], Some("Triage")),
        Column::Plan => {
            let task = match active {
                Some("post the plan") => "Post plan",
                Some("plan checks") => "Check plan",
                _ => "Write plan",
            };
            (&["Write plan", "Check plan", "Post plan"], Some(task))
        }
        Column::Build => build(issue, place, active),
        Column::Merge => {
            let task = matches!(active, Some("merge" | "integrate")).then_some("Integrate");
            (&["PR checks", "Approval", "Integrate", "Record result"], task)
        }
        Column::Deploy => {
            let task = match active {
                Some("post the record") => "Post record",
                Some("move to done") => "Move to done",
                Some("remove the label") => "Remove label",
                Some("remove the worktree") => "Remove worktree",
                _ => "Watch deploy",
            };
            (&["Watch deploy", "Post record", "Move to done", "Remove label", "Remove worktree"], Some(task))
        }
        Column::Done | Column::HandedBack | Column::Other => return None,
    };
    Some(Tasks { phase: column_heading(phase), names, current })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::issue::sample::issue;
    use PlaceName::*;

    #[test]
    fn live_stations_and_gates_override_the_recorded_step() {
        let mut i = issue();
        for (activity, expected, path) in [
            ("testwriter", "Write failing tests", CODE),
            ("green gate", "Green gate", CODE),
            ("docs gate", "Check changes", CHANGES),
            ("writer", "Write changes", CHANGES),
        ] {
            i.running = Some(format!("{activity} running"));
            let tasks = phase_tasks(&i, &BuildImplement).unwrap();
            assert_eq!(tasks.current, Some(expected));
            assert_eq!(tasks.names, path);
        }
    }

    #[test]
    fn each_phase_has_its_own_tasks_and_inactive_items_have_none() {
        let i = issue();
        for (place, task) in [(TriageQueue, "Triage"), (Plan, "Post plan"), (BuildImplement, "Review"), (InReview, "Approval"), (WatchDeploy, "Move to done")] {
            let tasks = phase_tasks(&i, &place).unwrap();
            assert!(tasks.names.contains(&task));
            assert!(tasks.current.is_none_or(|current| tasks.names.contains(&current)));
        }
        for place in [Closed, WaitingForPerson, Unplaced] {
            assert!(phase_tasks(&i, &place).is_none());
        }
    }

    #[test]
    fn a_later_phase_change_supersedes_a_blocked_run() {
        let mut i = issue();
        assert_eq!(phase_tasks(&i, &BuildImplement).unwrap().current, Some("Review"));
        let mut repeat = i.place_history[1].clone();
        repeat.at += 900;
        i.place_history.push(repeat);
        assert_eq!(phase_tasks(&i, &BuildImplement).unwrap().current, Some("Review"));
        i.place_history[1].at += 1000;
        i.place_history[1].place = Prepare;
        assert_eq!(phase_tasks(&i, &Prepare).unwrap().current, Some("Prepare PR"));
    }
}
