//! A fixture `Run` shared by the vm and view tests.

use kiln_api::{CheckKind, Fresh, GateCheck, GuardVerdict, Round, Run, RunEnd, RunSummary, TaskRunView};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";

/// A deploy run on an issue: its first task finished in one run, its second is blocked on a deploy still running.
pub fn run() -> Run {
    let check = |gate: &str, round, check, why: Option<&str>| GateCheck { gate: gate.into(), round, check, why: why.map(Into::into) };
    Run {
        fresh: Fresh { as_of: Some(1_709_214_720), stale: false },
        summary: RunSummary {
            id: 41,
            phase: "deploy".into(),
            item: "CLM-906".into(),
            at: 1_709_214_600,
            end: RunEnd::Blocked { task: "wait for the deploy".into(), gate: "deployed".into(), check: CheckKind::Running, why: Some("CI pending".into()) },
        },
        project: Some("cityloom".into()),
        product: Some("Cityloom".into()),
        tasks: vec![
            TaskRunView {
                task: "move to deploying".into(),
                rounds: vec![Round { round: 1, outcome: "ran".into(), detail: "moved".into() }],
                checks: vec![check("written", 0, CheckKind::NotPassed, Some("not yet")), check("written", 1, CheckKind::Passed, None)],
                guards: vec![GuardVerdict { guard: "only its issue".into(), round: 1, verdict: "allow".into(), why: None }],
            },
            TaskRunView {
                task: "wait for the deploy".into(),
                rounds: vec![],
                checks: vec![check("deployed", 0, CheckKind::Running, Some("CI pending"))],
                guards: vec![],
            },
        ],
    }
}
