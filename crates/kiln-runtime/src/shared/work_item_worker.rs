use std::ops::ControlFlow;

/// One phase of a work item. The phase decides when another step is due and what to report.
pub(crate) trait PhaseLoop {
    type Outcome;

    fn step(&mut self) -> ControlFlow<Self::Outcome>;
}

pub(crate) struct WorkItemWorker<P> {
    phase: P,
}

impl<P: PhaseLoop> WorkItemWorker<P> {
    pub(crate) fn new(phase: P) -> Self {
        Self { phase }
    }

    pub(crate) fn run(mut self) -> P::Outcome {
        loop {
            if let ControlFlow::Break(outcome) = self.phase.step() {
                return outcome;
            }
        }
    }
}
