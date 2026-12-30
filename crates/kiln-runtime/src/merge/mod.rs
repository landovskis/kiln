//! The merge loop: preparing approved pull requests, batching them and merging the batch.

pub(crate) mod batch_cmd;
pub(crate) mod bisect;
pub(crate) mod ci;
pub(crate) mod gates;
pub(crate) mod github;
pub(crate) mod integrate;
pub(crate) mod pass;
pub(crate) mod plan;
pub(crate) mod real;
pub(crate) mod sonar;
pub(crate) mod station;
