use std::ops::ControlFlow;

use kiln_core::run::{Ended, Item};
use kiln_core::task::{Context, Loop};

/// One work item in one phase. A phase can revisit earlier tasks when its facts change.
pub(crate) trait PhaseLoop: Context + Sized {
    type Outcome;

    fn item(&self) -> &str;
    fn start(&mut self) -> Result<(), Self::Outcome>;
    fn tasks(&self) -> Loop<Self>;
    fn finish(&mut self, ended: Ended) -> ControlFlow<Self::Outcome>;
}

pub(crate) struct WorkItemWorker<P> {
    phase: P,
}

impl<P: PhaseLoop> WorkItemWorker<P> {
    pub(crate) fn new(phase: P) -> Self {
        Self { phase }
    }

    pub(crate) fn run(mut self) -> P::Outcome {
        if let Err(outcome) = self.phase.start() {
            return outcome;
        }
        loop {
            let tasks = self.phase.tasks();
            let run = tasks.run(Item(self.phase.item().to_owned()), &mut self.phase);
            if let ControlFlow::Break(outcome) = self.phase.finish(run.ended) {
                return outcome;
            }
        }
    }
}
