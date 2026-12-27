//! Loop runs, as the store records them: how each ended, and its tasks' rounds, gate checks and guard verdicts.

use serde::{Deserialize, Serialize};

use crate::Fresh;

/// One loop run, by its end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: i64,
    /// The phase whose loop ran, as stored (`deploy`, `build`, ...).
    pub phase: String,
    /// What it worked on: an issue's key, a merge group or a pass.
    pub item: String,
    pub at: i64,
    pub end: RunEnd,
}

/// How a loop run ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RunEnd {
    Finished,
    Blocked {
        task: String,
        gate: String,
        check: CheckKind,
        why: Option<String>,
    },
    Failed {
        task: String,
        why: String,
    },
    Refused {
        task: String,
        guard: String,
        why: String,
    },
    Stopped {
        phrase: String,
        why: String,
    },
    /// Stored text this build cannot read.
    Unknown(String),
}

/// A gate check's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckKind {
    Passed,
    NotPassed,
    Running,
    HandBack,
    Unknown(String),
}

impl CheckKind {
    pub fn parse(stored: &str) -> CheckKind {
        match stored {
            "passed" => CheckKind::Passed,
            "not_passed" => CheckKind::NotPassed,
            "running" => CheckKind::Running,
            "hand_back" => CheckKind::HandBack,
            other => CheckKind::Unknown(other.to_string()),
        }
    }
}

impl RunEnd {
    /// Reads a `loop_runs` row's end columns. A row whose columns do not fit its `ended` is `Unknown`, never guessed.
    pub fn parse(
        ended: &str,
        task: Option<String>,
        gate: Option<String>,
        guard: Option<String>,
        check: Option<String>,
        phrase: Option<String>,
        why: Option<String>,
    ) -> RunEnd {
        let unknown = || RunEnd::Unknown(ended.to_string());
        match ended {
            "finished" => RunEnd::Finished,
            "blocked" => match (task, gate, check) {
                (Some(task), Some(gate), Some(check)) => RunEnd::Blocked { task, gate, check: CheckKind::parse(&check), why },
                _ => unknown(),
            },
            "failed" => match task {
                Some(task) => RunEnd::Failed { task, why: why.unwrap_or_default() },
                None => unknown(),
            },
            "refused" => match (task, guard) {
                (Some(task), Some(guard)) => RunEnd::Refused { task, guard, why: why.unwrap_or_default() },
                _ => unknown(),
            },
            "stopped" => RunEnd::Stopped { phrase: phrase.unwrap_or_default(), why: why.unwrap_or_default() },
            _ => unknown(),
        }
    }
}

/// One loop run with its tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub fresh: Fresh,
    pub summary: RunSummary,
    /// The configured project of the run's issue, when the item is an issue the store has placed.
    pub project: Option<String>,
    /// That project's product.
    pub product: Option<String>,
    pub tasks: Vec<TaskRunView>,
}

/// One task the run reached, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRunView {
    pub task: String,
    pub rounds: Vec<Round>,
    pub checks: Vec<GateCheck>,
    pub guards: Vec<GuardVerdict>,
}

/// One run of a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Round {
    pub round: u32,
    /// `ran`, `failed`, `refused` or `stop`, as stored.
    pub outcome: String,
    pub detail: String,
}

/// One check of one gate: round 0 before the first run, round `n` after the `n`th.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateCheck {
    pub gate: String,
    pub round: u32,
    pub check: CheckKind,
    pub why: Option<String>,
}

/// One guard's verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardVerdict {
    pub guard: String,
    pub round: u32,
    /// `allow`, `refuse` or `retry`, as stored.
    pub verdict: String,
    pub why: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn each_stored_end_reads_back() {
        assert_eq!(RunEnd::parse("finished", None, None, None, None, None, None), RunEnd::Finished);
        assert_eq!(
            RunEnd::parse("blocked", s("review"), s("record"), None, s("running"), None, s("CI")),
            RunEnd::Blocked { task: "review".into(), gate: "record".into(), check: CheckKind::Running, why: s("CI") }
        );
        assert_eq!(RunEnd::parse("failed", s("push"), None, None, None, None, s("no")), RunEnd::Failed { task: "push".into(), why: "no".into() });
        assert_eq!(
            RunEnd::parse("refused", s("implement"), None, s("paths"), None, None, s("x")),
            RunEnd::Refused { task: "implement".into(), guard: "paths".into(), why: "x".into() }
        );
        assert_eq!(
            RunEnd::parse("stopped", None, None, None, None, s("Claude limit reached"), s("429")),
            RunEnd::Stopped { phrase: "Claude limit reached".into(), why: "429".into() }
        );
    }

    #[test]
    fn an_end_whose_columns_do_not_fit_is_unknown() {
        assert_eq!(RunEnd::parse("blocked", s("t"), None, None, s("running"), None, None), RunEnd::Unknown("blocked".into()));
        assert_eq!(RunEnd::parse("failed", None, None, None, None, None, s("x")), RunEnd::Unknown("failed".into()));
        assert_eq!(RunEnd::parse("exploded", None, None, None, None, None, None), RunEnd::Unknown("exploded".into()));
        assert_eq!(CheckKind::parse("maybe"), CheckKind::Unknown("maybe".into()));
    }
}
