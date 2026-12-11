//! Where hidden-test judging runs come from. A run with no result is never a failed attempt.

use treadle_api::JudgingRun;

/// The runs of hidden-test judging that gave no result.
pub trait JudgingSource: Send + Sync {
    fn no_result_runs(&self) -> Vec<JudgingRun>;
}

/// No judging source is wired in: nothing to report.
pub struct Unavailable;

impl JudgingSource for Unavailable {
    fn no_result_runs(&self) -> Vec<JudgingRun> {
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) struct Fixed(pub Vec<JudgingRun>);

#[cfg(test)]
impl JudgingSource for Fixed {
    fn no_result_runs(&self) -> Vec<JudgingRun> {
        self.0.clone()
    }
}
