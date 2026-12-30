//! The daemon: one long-running process that wakes the loops Kiln owns.

pub(crate) mod cmd;
#[cfg(test)]
pub(crate) mod equivalence_tests;

pub mod start;

pub mod worker;

pub mod scheduler;

pub mod watchdog;

pub mod shutdown;

pub mod panic_hook;

pub mod receiver;

mod request;

pub mod silent;

pub mod units;
