//! `kiln-runtime metrics`: lead time, human wait, change failure and hand-backs per month, read from the tracker's own
//! history, so that it runs over past work too. The figures are in `rules.rs` (no I/O); `cmd.rs` reads the tracker and
//! writes the `metrics_months` table that the workbench's overview card reads.

pub(crate) mod cmd;
pub(crate) mod rules;
