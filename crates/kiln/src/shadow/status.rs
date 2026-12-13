//! The shadow status, in the shape of the factory README's **Status**, and its
//! comparison with the factory's own table.

use kiln_core::place::{Loop, Place};

use crate::config::Config;
use crate::shadow::ShadowReport;
use crate::store::{ImplementPass, IntakePass, MergePass, MergeStop};

/// The loop's name as the factory prints it: `—` for no loop.
pub fn loop_name(l: Loop) -> &'static str {
    match l {
        Loop::Intake => "intake",
        Loop::Implement => "implement",
        Loop::Merge => "merge",
        Loop::Deploy => "deploy",
        Loop::None => "—",
    }
}

/// A short English phrase for where an issue is.
pub fn place_phrase(p: Place) -> String {
    match p {
        Place::Closed => "closed".to_string(),
        Place::WatchDeploy => "merged, deploy to watch".to_string(),
        Place::WaitingForPerson => "handed back".to_string(),
        Place::InReview => "PR in review".to_string(),
        Place::RejectedNotBuilt { k } => format!("rejected {k} times, to build again"),
        Place::FindingsAtHead => "review findings to fix".to_string(),
        Place::ReviewOwed => "review owed".to_string(),
        Place::Prepare => "PR to prepare again".to_string(),
        Place::EvidenceAndPr => "evidence and PR to make".to_string(),
        Place::Review => "ready for review".to_string(),
        Place::BuildImplement => "to build".to_string(),
        Place::BuildFromPlan { gate_first: true } => "built, gate to run".to_string(),
        Place::BuildFromPlan { gate_first: false } => "planned, to build".to_string(),
        Place::MakeWorktree => "planned, worktree to make".to_string(),
        Place::Plan => "triaged, to plan".to_string(),
        Place::TriageQueue => "to triage".to_string(),
        Place::Unplaced => "not placed".to_string(),
    }
}

/// `2026-12-02 10:00:00 UTC` for seconds since the Unix epoch.
pub fn utc_time(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The status line for the intake loop: its last pass, or that none has run.
pub fn last_intake_pass_line(last: Option<&IntakePass>) -> String {
    let Some(p) = last else {
        return "Kiln intake · no pass has run yet".to_string();
    };
    let stopped = p
        .stopped_on
        .as_ref()
        .map_or(String::new(), |why| format!(" · stopped on: {why}"));
    format!(
        "Kiln intake · last pass {} to {} · {} taken, {} planned, {} handed back{stopped}",
        utc_time(p.started_at),
        utc_time(p.ended_at),
        p.taken,
        p.planned,
        p.handed_back
    )
}

/// The status line for the implement loop: its last pass, or that none has run.
pub fn last_implement_pass_line(last: Option<&ImplementPass>) -> String {
    let Some(p) = last else {
        return "Kiln implement · no pass has run yet".to_string();
    };
    let stopped = p
        .stopped_on
        .as_ref()
        .map_or(String::new(), |why| format!(" · stopped on: {why}"));
    format!(
        "Kiln implement · last pass {} to {} · {} advanced, {} handed back{stopped}",
        utc_time(p.started_at),
        utc_time(p.ended_at),
        p.advanced,
        p.handed_back
    )
}

/// The report as the README's **Status**, headed so it cannot be mistaken for
/// the factory's own. It has no `This run` column: a shadow run does nothing.
pub fn render_status(r: &ShadowReport, cfg: &Config) -> String {
    let in_flight = r
        .decisions
        .iter()
        .filter(|d| d.state == cfg.place.working)
        .count();
    let prs_open = r
        .decisions
        .iter()
        .filter(|d| d.state == cfg.place.review && d.owner != Loop::Deploy)
        .count();
    let waiting = r
        .decisions
        .iter()
        .filter(|d| d.place == Place::WaitingForPerson)
        .count();
    let at = r.decisions.first().map_or(r.at, |d| d.at);
    let mut out = format!(
        "Kiln shadow · all · {} · idle\nIn flight: {in_flight}/{} · PRs open: {prs_open}/{} · Waiting for a person: {waiting}\n\n",
        utc_time(at),
        cfg.caps_in_flight,
        cfg.caps_awaiting_approval
    );
    out.push_str("| Issue | Title | Loop | Where | Waits for |\n| ----- | ----- | ---- | ----- | --------- |\n");
    for d in &r.decisions {
        let waits = if d.place == Place::WaitingForPerson {
            "a person"
        } else {
            "—"
        };
        let title = d.title.replace('|', "\\|");
        out.push_str(&format!(
            "| {} | {title} | {} | {} | {waits} |\n",
            d.key.identifier,
            loop_name(d.owner),
            place_phrase(d.place)
        ));
    }
    if !r.unplaced.is_empty() {
        let keys: Vec<&str> = r.unplaced.iter().map(|k| k.identifier.as_str()).collect();
        out.push_str(&format!(
            "\nIn no configured project, not placed: {}\n",
            keys.join(", ")
        ));
    }
    for e in &r.errors {
        out.push_str(&format!(
            "\nProject {} could not be read: {}\n",
            e.project, e.message
        ));
    }
    out
}

/// An issue whose loop differs between Kiln and the factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    pub issue: String,
    pub kiln: Loop,
    /// The factory's `Loop` cell, as printed.
    pub factory: String,
}

/// The cells of a markdown table row, trimmed; `None` if it is not a row.
fn cells(line: &str) -> Option<Vec<&str>> {
    let line = line.trim();
    let inner = line.strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(str::trim).collect())
}

/// What comparing Kiln's placements with the factory's saved table found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Comparison {
    /// Issues in both whose loop differs.
    pub disagreements: Vec<Disagreement>,
    /// Issues Kiln placed that the factory's table does not list.
    pub only_kiln: Vec<String>,
    /// Issues the factory's table lists that Kiln did not place.
    pub only_factory: Vec<String>,
    /// How many issues are in both.
    pub overlap: usize,
}

/// Compares the loop of every issue present in both the report and the
/// factory's saved status table, and lists the issues in only one of them.
pub fn compare(r: &ShadowReport, factory_status_md: &str) -> Comparison {
    let mut columns: Option<(usize, usize)> = None;
    let mut cmp = Comparison::default();
    let mut in_table: Vec<String> = Vec::new();
    for line in factory_status_md.lines() {
        let Some(row) = cells(line) else {
            // A table ends at its first line that is not a row.
            columns = None;
            continue;
        };
        let Some((issue_at, loop_at)) = columns else {
            if let (Some(i), Some(l)) = (
                row.iter().position(|c| *c == "Issue"),
                row.iter().position(|c| *c == "Loop"),
            ) {
                columns = Some((i, l));
            }
            continue;
        };
        let (Some(issue), Some(factory)) = (row.get(issue_at), row.get(loop_at)) else {
            continue;
        };
        // The separator row under the header.
        if issue.chars().all(|c| matches!(c, '-' | ':' | ' ')) {
            continue;
        }
        if in_table.iter().any(|i| i == issue) {
            continue;
        }
        in_table.push((*issue).to_string());
        let Some(d) = r.decisions.iter().find(|d| d.key.identifier == *issue) else {
            cmp.only_factory.push((*issue).to_string());
            continue;
        };
        cmp.overlap += 1;
        if loop_name(d.owner) != *factory {
            cmp.disagreements.push(Disagreement {
                issue: (*issue).to_string(),
                kiln: d.owner,
                factory: (*factory).to_string(),
            });
        }
    }
    cmp.only_kiln = r
        .decisions
        .iter()
        .map(|d| d.key.identifier.clone())
        .filter(|i| !in_table.contains(i))
        .collect();
    cmp
}

/// The text `kiln shadow compare` prints, and whether the run succeeded.
/// It fails on a project that could not be read, on a loop that differs, and
/// when the two sides share no issue though one of them has some. The two
/// one-sided lists are informational: the factory's table also lists issues
/// closed in its run.
pub fn render_comparison(r: &ShadowReport, c: &Comparison) -> (String, bool) {
    let mut out = String::new();
    for e in &r.errors {
        out.push_str(&format!(
            "Project {} could not be read: {}\n",
            e.project, e.message
        ));
    }
    let nothing = c.overlap == 0 && c.only_kiln.is_empty() && c.only_factory.is_empty();
    out.push_str(&format!("Issues in both: {}\n", c.overlap));
    for d in &c.disagreements {
        out.push_str(&format!(
            "{}: Kiln says {}, the factory says {}\n",
            d.issue,
            loop_name(d.kiln),
            d.factory
        ));
    }
    for (label, list) in [
        ("Only in Kiln", &c.only_kiln),
        ("Only in the factory's table", &c.only_factory),
    ] {
        if !list.is_empty() {
            out.push_str(&format!("{label}: {}\n", list.join(", ")));
        }
    }
    let no_overlap = c.overlap == 0 && !nothing;
    if no_overlap {
        out.push_str("The two sides share no issue, so nothing could be compared.\n");
    }
    if nothing {
        out.push_str("Nothing to compare.\n");
    }
    let ok = r.errors.is_empty() && c.disagreements.is_empty() && !no_overlap;
    if ok && c.overlap > 0 {
        out.push_str("No issue differs in its loop.\n");
    }
    (out, ok)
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
        (Some(p), Some(s)) => format!(
            "merge: {} (pass at {})",
            stop_phrase(s),
            utc_time(p.ended_at)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow::ProjectError;
    use crate::shared::testutil::{config, project};
    use crate::store::Decision;
    use kiln_core::facts::IssueKey;

    #[test]
    fn status_shows_the_last_intake_pass() {
        assert_eq!(
            last_intake_pass_line(None),
            "Kiln intake · no pass has run yet"
        );
        let pass = IntakePass {
            started_at: 1_796_205_600,
            ended_at: 1_796_205_725,
            taken: 2,
            planned: 1,
            handed_back: 1,
            stopped_on: None,
        };
        assert_eq!(
            last_intake_pass_line(Some(&pass)),
            "Kiln intake · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 2 taken, 1 planned, 1 handed back"
        );
        let cut = IntakePass {
            stopped_on: Some("interrupted".into()),
            ..pass
        };
        assert!(
            last_intake_pass_line(Some(&cut)).ends_with("1 handed back · stopped on: interrupted")
        );
    }

    #[test]
    fn status_shows_the_last_implement_pass() {
        assert_eq!(
            last_implement_pass_line(None),
            "Kiln implement · no pass has run yet"
        );
        let pass = ImplementPass {
            started_at: 1_796_205_600,
            ended_at: 1_796_205_725,
            advanced: 3,
            handed_back: 1,
            stopped_on: None,
        };
        assert_eq!(
            last_implement_pass_line(Some(&pass)),
            "Kiln implement · last pass 2026-12-02 10:00:00 UTC to 2026-12-02 10:02:05 UTC · 3 advanced, 1 handed back"
        );
        let cut = ImplementPass {
            stopped_on: Some("interrupted".into()),
            ..pass
        };
        assert!(
            last_implement_pass_line(Some(&cut))
                .ends_with("1 handed back · stopped on: interrupted")
        );
    }

    #[test]
    fn status_shows_an_open_stop_and_a_waiting_batch() {
        assert_eq!(
            last_merge_pass_line(None, None),
            "merge: no pass has run yet"
        );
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
        assert_eq!(
            last_merge_pass_line(Some(&pass), None),
            "merge: waiting for CI on #50 at 2026-12-02 10:02:05 UTC"
        );
        let stop = MergeStop {
            id: 1,
            step: "step 7.1, main's last deploy".into(),
            reason: "the deploy is still running".into(),
            integration_pr: Some(50),
            head: None,
            at: 1_796_205_700,
            cleared_at: None,
        };
        let stopped = MergePass {
            outcome: "Stopped at: step 7.1, main's last deploy".into(),
            ..pass.clone()
        };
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
        assert_eq!(
            last_merge_pass_line(None, Some(&stop)),
            "merge: stopped at step 7.1, main's last deploy: the deploy is still running"
        );
    }

    /// The README's Status example (its "This run" column and Running line included).
    const FACTORY_STATUS: &str = "Factory status · all · 2026-12-02 09:00:00 UTC · moved
In flight: 2/5 · PRs open: 2/3 · Waiting for a person: 1

| Issue  | Title | Loop      | Where                    | Waits for              | This run          |
| ------ | ----- | --------- | ------------------------ | ---------------------- | ----------------- |
| CLM-12 | …     | implement | green, in review round 2 | the reviewer           | review 1 findings |
| CLM-14 | …     | merge     | PR #308, accepted        | merge of `9f8e7d6`     | accepted          |
| CLM-15 | …     | merge     | PR #310, not eligible    | approval of `abc1234`  | —                 |
| CLM-17 | …     | —         | handed back (build)      | a person: S-needs-review | handed back     |

Running: none
";

    fn decision(n: u32, owner: Loop, place: Place, state: &str) -> Decision {
        Decision {
            project: "p1".into(),
            key: IssueKey {
                repo: "o/r".into(),
                identifier: format!("CLM-{n}"),
            },
            title: format!("Title {n}"),
            state: state.into(),
            place,
            owner,
            pr: None,
            at: 1_796_205_600,
        }
    }

    fn report(decisions: Vec<Decision>) -> ShadowReport {
        ShadowReport {
            decisions,
            unplaced: vec![],
            errors: vec![],
            at: 1_796_205_600,
        }
    }

    fn agreeing() -> ShadowReport {
        report(vec![
            decision(12, Loop::Implement, Place::Review, "In Progress"),
            decision(14, Loop::Merge, Place::InReview, "In Review"),
            decision(15, Loop::Merge, Place::InReview, "In Review"),
            decision(17, Loop::None, Place::WaitingForPerson, "In Progress"),
        ])
    }

    #[test]
    fn the_status_header_says_shadow() {
        let cfg = config(vec![project("p1", false)]);
        let text = render_status(&agreeing(), &cfg);
        let mut lines = text.lines();
        assert_eq!(
            lines.next().unwrap(),
            "Kiln shadow · all · 2026-12-02 10:00:00 UTC · idle"
        );
        assert_eq!(
            lines.next().unwrap(),
            "In flight: 2/5 · PRs open: 2/3 · Waiting for a person: 1"
        );
        assert!(text.contains("| Issue | Title | Loop | Where | Waits for |"));
        assert!(text.contains("| CLM-14 | Title 14 | merge | PR in review | — |"));
        assert!(text.contains("| CLM-17 | Title 17 | — | handed back | a person |"));
    }

    #[test]
    fn the_status_lists_unplaced_issues_and_project_errors() {
        let cfg = config(vec![project("p1", false)]);
        let mut r = report(vec![]);
        r.unplaced = vec![IssueKey {
            repo: "o/r".into(),
            identifier: "CLM-9".into(),
        }];
        r.errors = vec![ProjectError {
            project: "name-p1".into(),
            message: "boom".into(),
        }];
        let text = render_status(&r, &cfg);
        assert!(text.contains("not placed: CLM-9"));
        assert!(text.contains("Project name-p1 could not be read: boom"));
    }

    #[test]
    fn compare_is_empty_when_all_loops_agree() {
        let c = compare(&agreeing(), FACTORY_STATUS);
        assert_eq!(c.disagreements, vec![]);
        assert_eq!(c.overlap, 4);
        assert!(render_comparison(&agreeing(), &c).1);
    }

    #[test]
    fn compare_reports_a_loop_that_differs() {
        let mut r = agreeing();
        r.decisions[1].owner = Loop::Deploy; // CLM-14: the factory says merge
        r.decisions
            .push(decision(99, Loop::Intake, Place::TriageQueue, "Todo")); // only in Kiln: ignored
        let c = compare(&r, FACTORY_STATUS);
        assert_eq!(
            c.disagreements,
            vec![Disagreement {
                issue: "CLM-14".into(),
                kiln: Loop::Deploy,
                factory: "merge".into()
            }]
        );
        assert_eq!(c.only_kiln, ["CLM-99"]);
        assert!(!render_comparison(&r, &c).1);
    }

    #[test]
    fn compare_reads_the_dash_loop_as_no_loop() {
        let mut r = agreeing();
        r.decisions[3].owner = Loop::Merge; // CLM-17: the factory says —
        let found = compare(&r, FACTORY_STATUS).disagreements;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].factory, "—");
    }

    #[test]
    fn a_project_error_is_never_agreement() {
        let mut r = agreeing();
        r.errors = vec![ProjectError {
            project: "name-p1".into(),
            message: "boom".into(),
        }];
        let (text, ok) = render_comparison(&r, &compare(&r, FACTORY_STATUS));
        assert!(!ok);
        assert!(text.starts_with("Project name-p1 could not be read: boom\n"));
        assert!(!text.contains("No issue differs"));
    }

    #[test]
    fn no_overlap_fails() {
        let r = report(vec![decision(50, Loop::Intake, Place::TriageQueue, "Todo")]);
        let c = compare(&r, FACTORY_STATUS);
        assert_eq!(c.overlap, 0);
        assert_eq!(c.only_kiln, ["CLM-50"]);
        assert_eq!(c.only_factory, ["CLM-12", "CLM-14", "CLM-15", "CLM-17"]);
        let (text, ok) = render_comparison(&r, &c);
        assert!(!ok);
        assert!(!text.contains("No issue differs"));
    }

    #[test]
    fn one_sided_issues_are_listed_and_do_not_fail_alone() {
        let mut r = agreeing();
        r.decisions.remove(3); // CLM-17 only in the factory
        r.decisions
            .push(decision(99, Loop::Intake, Place::TriageQueue, "Todo"));
        let c = compare(&r, FACTORY_STATUS);
        assert_eq!(
            (c.overlap, c.only_kiln.clone(), c.only_factory.clone()),
            (3, vec!["CLM-99".to_string()], vec!["CLM-17".to_string()])
        );
        let (text, ok) = render_comparison(&r, &c);
        assert!(ok);
        assert!(text.contains("Only in Kiln: CLM-99"));
        assert!(text.contains("Only in the factory's table: CLM-17"));
        assert!(text.contains("No issue differs in its loop."));
    }

    #[test]
    fn both_sides_empty_is_nothing_to_compare() {
        let (text, ok) =
            render_comparison(&report(vec![]), &compare(&report(vec![]), "no table here"));
        assert!(ok);
        assert!(text.contains("Nothing to compare."));
        assert!(!text.contains("No issue differs"));
    }

    #[test]
    fn utc_time_is_civil_time() {
        assert_eq!(utc_time(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_time(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_time(1_796_205_600), "2026-12-02 10:00:00 UTC");
    }
}
