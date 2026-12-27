//! The check of a plan's `## Faults`, as the loops ask for it.

#[derive(Debug, PartialEq, Eq)]
pub enum FaultsOutcome {
    Passed,
    /// The gate's report: the plan's tests did not catch the faults.
    Failed(String),
    /// The command that installs what the gate needs.
    NeedsSetup(String),
    Unavailable(String),
}

pub trait FaultsCheck {
    fn check(&self, plan: &str, browser: bool) -> FaultsOutcome;
}
