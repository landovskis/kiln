//! The read-only views the router serves, one module per page.

pub mod attention;
pub mod health;
pub mod issue;
pub mod morning;
pub mod overview;
pub mod pipeline;
pub mod run;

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

/// The limits shown on the overview and the morning page, from the counts of configured projects.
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
    let rows = app.reader.latest_decisions(&app.config.repo)?;
    Ok(rows.iter().filter(|r| project_name(app, r).is_none()).count() as u32)
}

/// A moment as `YYYY-MM-DD HH:MM UTC`.
pub(crate) fn utc(at: i64) -> String {
    let days = at.div_euclid(86_400);
    let secs = at.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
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
