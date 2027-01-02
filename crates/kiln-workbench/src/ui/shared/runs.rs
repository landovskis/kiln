//! The words for phases, their loops and loop runs, shared by the pipeline, the issue and the run screens.

use kiln_api::{CheckKind, Column, Owner, RunEnd, RunSummary};

use crate::ui::shared::router::Route;
use crate::ui::shared::time::utc_text;

/// The phases every flow has, in order, as the pipeline's and the issue's strips show them.
pub const PHASES: [Column; 5] = [Column::Intake, Column::Plan, Column::Build, Column::Merge, Column::Deploy];

/// Keep the safe diagnostic when a newer runner supplied one.
pub fn failure_reason(station: &str, detail: &str) -> String {
    use crate::ui::shared::strings;
    let (step, cause) = detail.split_once(" · ").unwrap_or((detail, ""));
    match step {
        "provisioning failed at create" => {
            let cause = if cause.is_empty() { strings::NO_CAUSE.en } else { cause };
            let name = if station == "testwriter" { "the test writer" } else { crate::display_name(station) };
            format!("{} {cause}", strings::SANDBOX_CREATE.fill("station", name))
        }
        _ if detail.trim().is_empty() => strings::NO_REASON.en.into(),
        _ => detail.into(),
    }
}

/// A pipeline column's heading.
pub fn column_heading(column: Column) -> &'static str {
    match column {
        Column::Intake => "Intake",
        Column::Plan => "Plan",
        Column::Build => "Build",
        Column::Merge => "Integrate",
        Column::Deploy => "Deploy",
        Column::HandedBack => "Handed back",
        Column::Done => "Done",
        Column::Other => "Other",
    }
}

/// The loop that works a column's phase; `None` for a column that is no phase.
pub fn phase_loop(column: Column) -> Option<&'static str> {
    match column {
        Column::Intake => Some("Intake loop"),
        Column::Plan => Some("Plan loop"),
        Column::Build => Some("Build loop"),
        Column::Merge => Some("Integrate loop"),
        Column::Deploy => Some("Deploy loop"),
        Column::HandedBack | Column::Done | Column::Other => None,
    }
}

/// An issue's owner, by the phase its loop works.
pub fn owner(owner: Owner) -> &'static str {
    match owner {
        Owner::Intake => "Intake loop",
        Owner::Plan => "Plan loop",
        Owner::Implement => "Build loop",
        Owner::Merge => "Integrate loop",
        Owner::Deploy => "Deploy loop",
        Owner::Feature => "Feature loop",
        Owner::None => "No owner",
    }
}

/// A stored phase name as a heading word: `deploy` is "Deploy"; a name this build does not know is shown as stored.
pub fn phase_word(phase: &str) -> String {
    match Column::of_phase(phase) {
        Some(column) => column_heading(column).to_string(),
        None => phase.to_string(),
    }
}

fn check_words(check: &CheckKind) -> String {
    match check {
        CheckKind::Passed => "passed".to_string(),
        CheckKind::NotPassed => "not passed".to_string(),
        CheckKind::Running => "still running".to_string(),
        CheckKind::HandBack => "handed back to a person".to_string(),
        CheckKind::Unknown(text) => format!("\u{201c}{text}\u{201d}"),
    }
}

/// A gate check's result in words.
pub fn check_text(check: &CheckKind) -> String {
    check_words(check)
}

/// How a run ended, in one line.
pub fn end_text(end: &RunEnd) -> String {
    match end {
        RunEnd::Finished => "finished".to_string(),
        RunEnd::Blocked { task, gate, check, why } => {
            let base = format!("blocked at {task}: {gate} {}", check_words(check));
            match why {
                Some(why) if !why.is_empty() => format!("{base} ({why})"),
                _ => base,
            }
        }
        RunEnd::Failed { task, why } => format!("failed at {task}: {why}"),
        RunEnd::Refused { task, guard, why } => format!("refused at {task} by {guard}: {why}"),
        RunEnd::Stopped { phrase, why } if why.is_empty() => format!("stopped: {phrase}"),
        RunEnd::Stopped { phrase, why } => format!("stopped: {phrase} ({why})"),
        RunEnd::Unknown(text) => format!("ended \u{201c}{text}\u{201d}"),
    }
}

/// How a run's end reads at a glance: the classes of the shared status tag, for a tag that is a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndTone {
    Done,
    Waiting,
    Stopped,
}

pub fn end_tone(end: &RunEnd) -> EndTone {
    match end {
        RunEnd::Finished => EndTone::Done,
        RunEnd::Blocked { check: CheckKind::Running | CheckKind::NotPassed, .. } => EndTone::Waiting,
        _ => EndTone::Stopped,
    }
}

impl EndTone {
    pub fn class(self) -> &'static str {
        match self {
            EndTone::Done => "status-tag status-tag--good",
            EndTone::Waiting => "status-tag status-tag--warning",
            EndTone::Stopped => "status-tag status-tag--stopped",
        }
    }
}

/// One run as a line that links to it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunLineVm {
    /// "Deploy run: finished".
    pub text: String,
    pub at: String,
    pub tone: EndTone,
    /// `#/run/<id>`.
    pub href: String,
}

impl RunLineVm {
    pub fn from_api(run: &RunSummary) -> RunLineVm {
        RunLineVm {
            text: format!("{} run: {}", phase_word(&run.phase), end_text(&run.end)),
            at: utc_text(run.at),
            tone: end_tone(&run.end),
            href: Route::Run(run.id).href(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(end: RunEnd) -> RunSummary {
        RunSummary { id: 12, phase: "deploy".into(), item: "CLM-1".into(), at: 1_709_214_720, end }
    }

    #[test]
    fn each_end_reads_as_one_line() {
        let cases = [
            (RunEnd::Finished, "finished"),
            (
                RunEnd::Blocked { task: "wait for the deploy".into(), gate: "deployed".into(), check: CheckKind::Running, why: Some("CI pending".into()) },
                "blocked at wait for the deploy: deployed still running (CI pending)",
            ),
            (
                RunEnd::Blocked { task: "review".into(), gate: "record".into(), check: CheckKind::HandBack, why: None },
                "blocked at review: record handed back to a person",
            ),
            (RunEnd::Failed { task: "move to done".into(), why: "refused".into() }, "failed at move to done: refused"),
            (
                RunEnd::Refused { task: "implement".into(), guard: "no test change".into(), why: "tests/a.rs".into() },
                "refused at implement by no test change: tests/a.rs",
            ),
            (RunEnd::Stopped { phrase: "Claude limit reached".into(), why: "429".into() }, "stopped: Claude limit reached (429)"),
            (RunEnd::Stopped { phrase: "signed out".into(), why: String::new() }, "stopped: signed out"),
            (RunEnd::Unknown("exploded".into()), "ended \u{201c}exploded\u{201d}"),
        ];
        for (end, text) in cases {
            assert_eq!(end_text(&end), text);
        }
    }

    #[test]
    fn a_run_line_names_its_phase_and_links_to_the_run() {
        let line = RunLineVm::from_api(&run(RunEnd::Finished));
        assert_eq!(line.text, "Deploy run: finished");
        assert_eq!(line.at, "2024-02-29 13:52 UTC");
        assert_eq!(line.href, "#/run/12");
        assert_eq!(line.tone, EndTone::Done);
        let odd = RunLineVm::from_api(&RunSummary { phase: "ideate".into(), ..run(RunEnd::Finished) });
        assert_eq!(odd.text, "ideate run: finished");
        assert_eq!(phase_word("implement"), "Build");
        assert_eq!(phase_word("merge"), "Integrate");
    }

    #[test]
    fn tones_tell_done_waiting_and_stopped_apart() {
        let blocked = |check| RunEnd::Blocked { task: "t".into(), gate: "g".into(), check, why: None };
        assert_eq!(end_tone(&RunEnd::Finished), EndTone::Done);
        assert_eq!(end_tone(&blocked(CheckKind::Running)), EndTone::Waiting);
        assert_eq!(end_tone(&blocked(CheckKind::HandBack)), EndTone::Stopped);
        assert_eq!(end_tone(&RunEnd::Failed { task: "t".into(), why: "w".into() }), EndTone::Stopped);
    }

    #[test]
    fn the_implement_loop_is_worded_as_the_build_loop() {
        assert_eq!(owner(Owner::Implement), "Build loop");
        assert_eq!(phase_loop(Column::Build), Some("Build loop"));
        assert_eq!(phase_loop(Column::Done), None);
    }
}
