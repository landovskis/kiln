use std::ops::ControlFlow;

use kiln_core::record::RecordKind;
use kiln_core::redact::redact;

use crate::intake::intake_text::{parse_feasible, triage_feasible};
use crate::intake::queue::Taken;
use crate::intake::triage::TriageResult;
use crate::shared::source::IssueText;

use super::{IntakeEnv, TriageEnd, TriageTexts, is_feature_request, newest_counting, read_again, write_hand_back};

/// Reads and records triage for one issue, including a verdict left by an earlier pass.
pub(crate) trait TriageSink {
    /// Returns the issue for the station, or the outcome if triage is already settled.
    fn read(&self) -> ControlFlow<TriageEnd, IssueText>;
    fn hand_back(&self, label: &str, question: &str) -> TriageEnd;
    fn record_feasible(&self, verdict: &TriageResult) -> TriageEnd;
}

pub(super) struct TrackerTriageSink<'a> {
    env: &'a IntakeEnv<'a>,
    taken: &'a Taken,
}

impl<'a> TrackerTriageSink<'a> {
    pub(super) fn new(env: &'a IntakeEnv<'a>, taken: &'a Taken) -> Self {
        Self { env, taken }
    }
}

impl TriageSink for TrackerTriageSink<'_> {
    fn read(&self) -> ControlFlow<TriageEnd, IssueText> {
        let issue = match read_again(self.env, &self.taken.identifier) {
            Ok(issue) => issue,
            Err(reason) => return ControlFlow::Break(TriageEnd::Failed(reason)),
        };
        if is_feature_request(self.env, &issue) {
            return ControlFlow::Break(TriageEnd::Skipped("it is a feature request (it has a request record), which the feature loop works".to_string()));
        }
        if let Some(end) = self.reuse_record(&issue) {
            return ControlFlow::Break(end);
        }
        ControlFlow::Continue(issue)
    }

    /// Removes the feasible label before the shared hand-back writes.
    fn hand_back(&self, label: &str, question: &str) -> TriageEnd {
        match write_hand_back(self.env, &self.taken.identifier, "triage", label, question, true) {
            Ok(question) => TriageEnd::HandedBack(question),
            Err(reason) => TriageEnd::Failed(reason),
        }
    }

    /// Label, then record, then the move to the working state. The issue is read again first: a record or label a
    /// pass cut short left behind is not written twice, while a missing one is still completed.
    fn record_feasible(&self, r: &TriageResult) -> TriageEnd {
        let env = self.env;
        let id = &self.taken.identifier;
        let now = match read_again(env, id) {
            Ok(issue) => issue,
            Err(reason) => return TriageEnd::Failed(reason),
        };
        // A record that appeared while the station ran wins: it is the one the rest of the line reads.
        if let Some(end) = self.reuse_record(&now) {
            return end;
        }
        let clean = TriageResult {
            how_to_build: redact(&r.how_to_build, env.secrets),
            how_to_test: redact(&r.how_to_test, env.secrets),
            how_to_exercise: redact(&r.how_to_exercise, env.secrets),
            ..r.clone()
        };
        let written = (|| {
            self.add_feasible_label(&now)?;
            env.writer
                .post_comment(id, &triage_feasible(clean.flow, &self.taken.from_state, &clean))
                .map_err(|e| format!("{id}: the record could not be posted: {e}"))?;
            self.move_to_working()
        })();
        match written {
            Ok(()) => TriageEnd::Feasible {
                flow: clean.flow,
                texts: TriageTexts { how_to_build: clean.how_to_build, how_to_test: clean.how_to_test, how_to_exercise: clean.how_to_exercise },
            },
            Err(reason) => TriageEnd::Failed(reason),
        }
    }
}

impl TrackerTriageSink<'_> {
    /// Adds the feasible label unless the issue has it.
    fn add_feasible_label(&self, issue: &IssueText) -> Result<(), String> {
        let env = self.env;
        let id = &self.taken.identifier;
        if !issue.labels.iter().any(|l| l == &env.cfg.feasible_label) {
            env.writer.add_label(id, &env.cfg.feasible_label).map_err(|e| format!("{id}: the label could not be added: {e}"))?;
        }
        Ok(())
    }

    fn move_to_working(&self) -> Result<(), String> {
        let env = self.env;
        let id = &self.taken.identifier;
        env.writer.set_state(id, &env.cfg.place.working).map_err(|e| format!("{id}: the issue could not be moved: {e}"))
    }

    /// When the issue holds a counting feasible record, completes its label and move and answers with what that record
    /// says; `None` when it holds none.
    fn reuse_record(&self, issue: &IssueText) -> Option<TriageEnd> {
        let (_, body) = newest_counting(self.env, issue, |k| matches!(k, RecordKind::TriageFeasible { .. }))?;
        let Some((flow, [how_to_build, how_to_test, how_to_exercise])) = parse_feasible(body) else {
            return Some(TriageEnd::Failed("the feasible record cannot be read".to_string()));
        };
        let done = self.add_feasible_label(issue).and_then(|()| self.move_to_working());
        Some(match done {
            Ok(()) => TriageEnd::Feasible { flow, texts: TriageTexts { how_to_build, how_to_test, how_to_exercise } },
            Err(reason) => TriageEnd::Failed(reason),
        })
    }
}
