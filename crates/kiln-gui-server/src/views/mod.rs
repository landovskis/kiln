//! The read-only views the router serves, one module per page.

pub mod activity;
pub mod attention;
pub mod health;
pub mod issue;
pub mod overview;
pub mod pipeline;
pub mod run;
pub mod running;

use chrono::DateTime;
use kiln_api::{Counted, Limits, MergingNote, Owner, PlaceName, Waiting};

use crate::reader::{DecisionRow, ReadError};
use crate::router::{App, IN_FLIGHT_LIMIT, PR_LIMIT};

/// What a person waits for, in plain English.
pub(crate) fn waiting_detail(what: Waiting) -> &'static str {
    match what {
        Waiting::Decide => "Handed back: decide whether the code, the plan or a test is wrong",
        Waiting::Approve => "PR awaiting your approval on GitHub",
    }
}

/// An issue being worked on: someone owns it and it is neither closed nor handed back.
pub(crate) fn in_flight(row: &DecisionRow) -> bool {
    row.owner != Owner::None && !matches!(row.place, PlaceName::Closed | PlaceName::WaitingForPerson)
}

/// The limits shown on the overview, from the counts of configured projects.
pub(crate) fn limits(app: &App, in_flight: u32, prs_awaiting: u32) -> Result<Limits, ReadError> {
    let merging = match app.reader.open_merge_stop()? {
        Some(stop) => Some(MergingNote { held: true, reason: stop.reason }),
        None if !app.reader.merge_passes(1)?.is_empty() => Some(MergingNote { held: false, reason: String::new() }),
        None => None,
    };
    Ok(Limits {
        in_flight: Counted { used: in_flight, of: IN_FLIGHT_LIMIT },
        prs_awaiting: Counted { used: prs_awaiting, of: PR_LIMIT },
        merging,
        heavy_builds: app.config.heavy_builds.map(|used| Counted { used, of: IN_FLIGHT_LIMIT }),
    })
}

/// The name of the configured project a row belongs to; `None` for a project this GUI is not set up for.
pub(crate) fn project_name<'a>(app: &'a App, row: &DecisionRow) -> Option<&'a str> {
    app.config.projects.iter().find(|p| p.tracker_project_id == row.project_id).map(|p| p.name.as_str())
}

/// How many issues (latest decision of each) belong to a project this GUI is not set up for.
pub(crate) fn unlisted_issues(app: &App) -> Result<u32, ReadError> {
    let rows = app.reader.latest_decisions(std::slice::from_ref(&app.config.repo))?;
    Ok(rows.iter().filter(|r| project_name(app, r).is_none()).count() as u32)
}

/// A moment as `YYYY-MM-DD HH:MM UTC`.
pub(crate) fn utc(at: i64) -> String {
    DateTime::from_timestamp(at, 0).map_or_else(|| at.to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())
}

/// An intake pass in words. Only a pass from before the plan loop planned, so "planned" is said only when it did.
pub(crate) fn intake_summary(p: &crate::reader::IntakePassRow) -> String {
    let planned = if p.planned > 0 { format!(" {} planned,", p.planned) } else { String::new() };
    format!("Intake pass: {} taken,{planned} {} handed back.", p.taken, p.handed_back)
}

pub(crate) fn plan_summary(p: &crate::reader::PlanPassRow) -> String {
    let stopped = p.stopped_on.as_ref().map_or(String::new(), |why| format!(" Stopped on: {why}."));
    format!("Plan pass: {} planned, {} handed back.{stopped}", p.planned, p.handed_back)
}

pub(crate) fn merge_summary(p: &crate::reader::MergePassRow) -> String {
    format!("Merge pass: {} merged, {} handed back, {} errors.", p.merged, p.handed_back, p.errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_reads_to_the_minute_in_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(-1), "1969-12-31 23:59 UTC");
        assert_eq!(utc(1_709_214_779), "2024-02-29 13:52 UTC");
    }
}
