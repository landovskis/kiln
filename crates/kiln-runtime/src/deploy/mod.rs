//! The deploy loop: what a merge needs deployed, the live site's check, and the cleanup of a finished issue.

pub(crate) mod cleanup;
pub(crate) mod github;
pub(crate) mod pass;
pub(crate) mod rules;
pub(crate) mod site;
pub(crate) mod tasks;
