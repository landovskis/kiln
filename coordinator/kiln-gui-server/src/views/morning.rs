//! `GET /api/morning`.

use std::cmp::Reverse;

use kiln_api::{Morning, PlaceName, TimelineEntry, fresh};

use super::attention::{configured_rows, decide_rows};
use super::{in_flight, intake_summary, limits, merge_summary};
use crate::reader::ReadError;
use crate::router::App;

/// How many entries "since you were last here" keeps.
const SINCE_LIMIT: usize = 30;

fn attempt_text(outcome: &str) -> &'static str {
    match outcome {
        "succeeded" => "succeeded",
        "limit_reached" => "hit a usage limit",
        "login_error" => "could not log in",
        "failed" => "failed",
        _ => "ended with an outcome this version does not know",
    }
}

fn with_detail(text: String, detail: &str) -> String {
    if detail.is_empty() {
        text
    } else {
        format!("{text} {detail}")
    }
}

pub fn morning(app: &App) -> Result<Morning, ReadError> {
    let repo = &app.config.repo;
    let rows = configured_rows(app)?;
    let start_here = decide_rows(&rows);
    let summary = match start_here.len() {
        0 => "Nothing needs you.".to_string(),
        1 => "1 thing needs you before the line moves again.".to_string(),
        n => format!("{n} things need you before the line moves again."),
    };
    let in_flight_count =
        u32::try_from(rows.iter().filter(|r| in_flight(r)).count()).unwrap_or(u32::MAX);
    let prs = u32::try_from(
        rows.iter()
            .filter(|r| r.place == PlaceName::InReview)
            .count(),
    )
    .unwrap_or(u32::MAX);
    let totals = limits(app, in_flight_count, prs)?;

    let mut since = Vec::new();
    for a in app.reader.recent_attempts(repo, SINCE_LIMIT)? {
        let text = format!(
            "{} {} with {} {}.",
            a.issue,
            a.station,
            a.provider,
            attempt_text(&a.outcome)
        );
        since.push(TimelineEntry {
            at: a.ended_at,
            text: with_detail(text, &a.detail),
        });
    }
    for d in app.reader.recent_deploy_actions(repo, SINCE_LIMIT)? {
        since.push(TimelineEntry {
            at: d.at,
            text: with_detail(format!("{} deploy: {}.", d.identifier, d.action), &d.detail),
        });
    }
    for p in app.reader.intake_passes(SINCE_LIMIT)? {
        since.push(TimelineEntry {
            at: p.ended_at,
            text: intake_summary(&p),
        });
    }
    for p in app.reader.merge_passes(SINCE_LIMIT)? {
        since.push(TimelineEntry {
            at: p.ended_at,
            text: merge_summary(&p),
        });
    }
    since.sort_by_key(|e| Reverse(e.at));
    since.truncate(SINCE_LIMIT);

    let today = app
        .reader
        .open_merge_stop()?
        .map(|s| TimelineEntry {
            at: s.at,
            text: format!("Merging is held: {}", s.reason),
        })
        .into_iter()
        .collect();
    let fresh = fresh(
        app.reader.newest_decision_at(repo)?,
        app.now(),
        app.config.stale_after_secs,
    );
    Ok(Morning {
        fresh,
        summary,
        totals,
        start_here,
        since,
        today,
    })
}

#[cfg(test)]
mod tests {
    use kiln_api::Morning;
    use rusqlite::params;

    use crate::router::support::*;
    use crate::testdb::TempDir;

    fn body(app: &crate::router::App) -> Morning {
        let (status, v) = get(app, "/api/morning");
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn morning_orders_since_by_time_newest_first_and_names_the_start_here_items() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-1",
            "WaitingForPerson",
            "implement",
            9_900,
            Some("t"),
        );
        put(&db, "p1", "CLM-2", "InReview", "merge", 9_900, Some("t"));
        put(
            &db,
            "p1",
            "CLM-3",
            "BuildImplement",
            "implement",
            9_900,
            None,
        );
        put_attempt(&db, "CLM-3", "succeeded", 200);
        db.execute(
            "INSERT INTO deploy_actions (repo, identifier, merge_sha, action, detail, at) VALUES (?1, 'CLM-3', 'sha', 'watch', 'site is up', 300)",
            [REPO],
        )
        .unwrap();
        db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (200, 250, 2, 1, 0)", []).unwrap();
        db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors) VALUES (100, 150, 'ok', 1, 1, 0, 0, 0)",
            [],
        )
        .unwrap();
        let m = body(&app(&dir));
        assert_eq!(m.summary, "2 things need you before the line moves again.");
        let mut keys: Vec<_> = m
            .start_here
            .iter()
            .map(|r| r.key.clone().unwrap())
            .collect();
        keys.sort();
        assert_eq!(keys, vec!["CLM-1", "CLM-2"]);
        assert_eq!(
            m.since.iter().map(|e| e.at).collect::<Vec<_>>(),
            vec![300, 250, 200, 150]
        );
        assert_eq!(m.since[0].text, "CLM-3 deploy: watch. site is up");
        assert_eq!(
            m.since[1].text,
            "Intake pass: 2 taken, 1 planned, 0 handed back."
        );
        assert_eq!(
            m.since[2].text,
            "CLM-3 build with claude succeeded. redacted note"
        );
        assert_eq!(
            m.since[3].text,
            "Merge pass: 1 merged, 0 handed back, 0 errors."
        );
        assert_eq!(m.totals.in_flight, kiln_api::Counted { used: 2, of: 5 });
        assert_eq!(m.totals.prs_awaiting, kiln_api::Counted { used: 1, of: 5 });
        assert!(m.today.is_empty());
    }

    #[test]
    fn since_keeps_the_newest_thirty_and_today_holds_the_merge_stop() {
        let dir = TempDir::new();
        let db = db(&dir);
        for i in 0..40 {
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) VALUES (?1, 'CLM-1', 'build', 'claude', 'x', 'failed', '', 1, ?2)",
                params![REPO, 100 + i],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO merge_stops (step, reason, at) VALUES ('tests', 'deploy pending', 500)",
            [],
        )
        .unwrap();
        let m = body(&app(&dir));
        assert_eq!(m.since.len(), 30);
        assert_eq!(m.since[0].at, 139);
        assert_eq!(m.today.len(), 1);
        assert_eq!(
            (m.today[0].at, m.today[0].text.as_str()),
            (500, "Merging is held: deploy pending")
        );
        assert_eq!(m.summary, "Nothing needs you.");
    }

    #[test]
    fn one_thing_is_singular() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-1",
            "WaitingForPerson",
            "implement",
            9_900,
            None,
        );
        assert_eq!(
            body(&app(&dir)).summary,
            "1 thing needs you before the line moves again."
        );
    }

    #[test]
    fn each_known_outcome_has_its_words_and_an_unknown_one_is_not_called_failed() {
        let dir = TempDir::new();
        let db = db(&dir);
        for (n, outcome) in [
            "succeeded",
            "limit_reached",
            "login_error",
            "failed",
            "banana",
        ]
        .iter()
        .enumerate()
        {
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) VALUES (?1, 'CLM-1', 'build', 'claude', 'x', ?2, '', 1, ?3)",
                params![REPO, outcome, 100 + n as i64],
            )
            .unwrap();
        }
        let m = body(&app(&dir));
        let texts: Vec<_> = m.since.iter().rev().map(|e| e.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "CLM-1 build with claude succeeded.",
                "CLM-1 build with claude hit a usage limit.",
                "CLM-1 build with claude could not log in.",
                "CLM-1 build with claude failed.",
                "CLM-1 build with claude ended with an outcome this version does not know.",
            ]
        );
        assert!(!texts[4].contains("banana"));
    }
}
