//! The daemon: one long-running process that wakes the loops Treadle owns.

pub mod start;

pub mod worker;

pub mod scheduler;

pub mod watchdog;

pub mod shutdown;

pub mod panic_hook;

pub mod receiver;

pub mod silent;

pub mod status;
