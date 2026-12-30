//! The core of Kiln, the software factory's coordinator.

pub mod activity;
pub mod agent;
pub mod approval;
pub mod claude;
pub mod code_host;
pub mod facts;
pub mod faults;
pub mod history;
pub mod hooks;
pub mod place;
pub mod provider;
pub mod record;
pub mod redact;
pub mod run;
pub mod sandbox;
mod secret_scan;
pub mod station;
pub mod task;
pub mod tracker;
pub mod trust;
pub mod wake;
