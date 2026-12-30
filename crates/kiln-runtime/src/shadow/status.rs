//! The names and the one-line summaries of the loops and their last passes.

use chrono::DateTime;
use kiln_core::place::Loop;

use crate::store::{ImplementPass, IntakePass, MergePass, MergeStop, PlanPass};

/// The loop's name as the factory prints it: `—` for no loop.
pub fn loop_name(l: Loop) -> &'static str {
    match l {
        Loop::Intake => "intake",
        Loop::Implement => "implement",
        Loop::Merge => "merge",
        Loop::Deploy => "deploy",
        Loop::Feature => "feature",
        Loop::None => "—",
    }
}

/// `2026-12-02 10:00:00 UTC` for seconds since the Unix epoch.
pub fn utc_time(secs: i64) -> String {
    // Only a time hundreds of thousands of years away has no date; it is shown as its number.
    DateTime::from_timestamp(secs, 0).map_or_else(|| secs.to_string(), |t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

/// The status line for the intake loop: its last pass, or that none has run.
pub fn last_intake_pass_line(last: Option<&IntakePass>) -> String {
    let Some(p) = last else {
        return "Kiln intake · no pass has run yet".to_string();
    };
    let stopped = p.stopped_on.as_ref().map_or(String::new(), |why| format!(" · stopped on: {why}"));
    format!(
        "Kiln intake · last pass {} to {} · {} taken, {} planned, {} handed back{stopped}",
        utc_time(p.started_at),
        utc_time(p.ended_at),
        p.taken,
        p.planned,
        p.handed_back
    )
}

/// The status line for the plan loop: its last pass, or that none has run.
pub fn last_plan_pass_line(last: Option<&PlanPass>) -> String {
    let Some(p) = last else {
        return "Kiln plan · no pass has run yet".to_string();
    };
    let stopped = p.stopped_on.as_ref().map_or(String::new(), |why| format!(" · stopped on: {why}"));
    format!("Kiln plan · last pass {} to {} · {} planned, {} handed back{stopped}", utc_time(p.started_at), utc_time(p.ended_at), p.planned, p.handed_back)
}

/// The status line for the implement loop: its last pass, or that none has run.
pub fn last_implement_pass_line(last: Option<&ImplementPass>) -> String {
    let Some(p) = last else {
        return "Kiln implement · no pass has run yet".to_string();
    };
    let stopped = p.stopped_on.as_ref().map_or(String::new(), |why| format!(" · stopped on: {why}"));
    format!(
        "Kiln implement · last pass {} to {} · {} advanced, {} handed back{stopped}",
        utc_time(p.started_at),
        utc_time(p.ended_at),
        p.advanced,
        p.handed_back
    )
}

/// How an open stop reads: `stopped at <step>: <reason>`.
pub fn stop_phrase(stop: &MergeStop) -> String {
    format!("stopped at {}: {}", stop.step, stop.reason)
}

/// The status line for the merge loop: its last pass and what it ended in (a batch waiting for CI reads
/// `waiting for CI on #<B>`), and the open stop, if any.
pub fn last_merge_pass_line(last: Option<&MergePass>, stop: Option<&MergeStop>) -> String {
    match (last, stop) {
        (None, None) => "merge: no pass has run yet".to_string(),
        (Some(p), None) => format!("merge: {} at {}", p.outcome, utc_time(p.ended_at)),
        // An open stop says what stopped the loop; the pass's own outcome would only repeat it.
        (None, Some(s)) => format!("merge: {}", stop_phrase(s)),
        (Some(p), Some(s)) => format!("merge: {} (pass at {})", stop_phrase(s), utc_time(p.ended_at)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loops_are_named_as_the_factory_prints_them() {
        for (l, name) in [
            (Loop::Intake, "intake"),
            (Loop::Implement, "implement"),
            (Loop::Merge, "merge"),
            (Loop::Deploy, "deploy"),
            (Loop::Feature, "feature"),
            (Loop::None, "—"),
        ] {
            assert_eq!(loop_name(l), name);
        }
    }

    #[test]
    fn utc_time_is_civil_time() {
        assert_eq!(utc_time(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_time(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_time(1_796_205_600), "2026-12-02 10:00:00 UTC");
    }

    #[test]
    fn status_shows_the_last_intake_pass() {
        assert_eq!(last_intake_pass_line(None), "Kiln intake · no pass has run yet");
        let pass = IntakePass { started_at: 1_796_205_600, ended_at: 1_796_205_725, taken: 2, planned: 1, handed_back: 1, stopped_on: None };
        assert_eq!(
            last_intake_pass_line(Some(&pass)),
            "Kiln intake · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 2 taken, 1 planned, 1 handed back"
        );
        let cut = IntakePass { stopped_on: Some("interrupted".into()), ..pass };
        assert!(last_intake_pass_line(Some(&cut)).ends_with("1 handed back · stopped on: interrupted"));
    }

    #[test]
    fn status_shows_the_last_plan_pass() {
        assert_eq!(last_plan_pass_line(None), "Kiln plan · no pass has run yet");
        let pass = PlanPass { started_at: 1_796_205_600, ended_at: 1_796_205_725, planned: 2, handed_back: 1, stopped_on: Some("interrupted".into()) };
        assert_eq!(
            last_plan_pass_line(Some(&pass)),
            "Kiln plan · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 2 planned, 1 handed back · stopped on: interrupted"
        );
    }

    #[test]
    fn status_shows_the_last_implement_pass() {
        assert_eq!(last_implement_pass_line(None), "Kiln implement · no pass has run yet");
        let pass = ImplementPass { started_at: 1_796_205_600, ended_at: 1_796_205_725, advanced: 3, handed_back: 1, stopped_on: None };
        assert_eq!(
            last_implement_pass_line(Some(&pass)),
            "Kiln implement · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 3 advanced, 1 handed back"
        );
        let cut = ImplementPass { stopped_on: Some("interrupted".into()), ..pass };
        assert!(last_implement_pass_line(Some(&cut)).ends_with("1 handed back · stopped on: interrupted"));
    }

    #[test]
    fn status_shows_an_open_stop_and_a_waiting_batch() {
        assert_eq!(last_merge_pass_line(None, None), "merge: no pass has run yet");
        let pass = MergePass {
            started_at: 1_796_205_600,
            ended_at: 1_796_205_725,
            outcome: "waiting for CI on #50".into(),
            dispatched: true,
            merged: 0,
            records: 0,
            handed_back: 0,
            errors: 0,
            stopped_on: None,
        };
        assert_eq!(last_merge_pass_line(Some(&pass), None), "merge: waiting for CI on #50 at 2026-12-02 10:02:05 UTC");
        let stop = MergeStop {
            id: 1,
            step: "step 7.1, main's last deploy".into(),
            reason: "the deploy is still running".into(),
            integration_pr: Some(50),
            head: None,
            at: 1_796_205_700,
            cleared_at: None,
        };
        let stopped = MergePass { outcome: "Stopped at: step 7.1, main's last deploy".into(), ..pass.clone() };
        // With a stop open the line says the stop once, and when the pass was.
        assert_eq!(
            last_merge_pass_line(Some(&stopped), Some(&stop)),
            "merge: stopped at step 7.1, main's last deploy: the deploy is still running (pass at 2026-12-02 10:02:05 UTC)"
        );
        // A stop stays shown after a later pass that waited, and with no pass at all.
        assert_eq!(
            last_merge_pass_line(Some(&pass), Some(&stop)),
            "merge: stopped at step 7.1, main's last deploy: the deploy is still running (pass at 2026-12-02 10:02:05 UTC)"
        );
        assert_eq!(last_merge_pass_line(None, Some(&stop)), "merge: stopped at step 7.1, main's last deploy: the deploy is still running");
    }
}
