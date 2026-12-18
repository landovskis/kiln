//! Agent tasks: tasks done by a model station, limited by guards.
//!
//! A before guard limits what the agent may do while it runs; an after guard judges what it produced, and only output
//! every after guard allows leaves the sandbox.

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

/// A limit on an agent task.
pub trait Guard {
    fn name(&self) -> &'static str;
    fn when(&self) -> When;
}
