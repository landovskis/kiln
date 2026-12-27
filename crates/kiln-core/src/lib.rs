//! The core of Kiln, the software factory's coordinator.

pub mod activity;
pub mod agent;
pub mod approval;
pub mod claude;
pub mod code_host;
pub mod facts;
pub mod faults;
pub mod hooks;
pub mod ideate;
pub mod intake_text;
pub mod place;
pub mod plan_check;
pub mod plan_repo;
pub mod provider;
pub mod queue;
pub mod record;
pub mod run;
pub mod sandbox;
mod secret_scan;
pub mod station;
pub mod task;
pub mod tracker;
pub mod triage;
pub mod trust;
pub mod wake;
