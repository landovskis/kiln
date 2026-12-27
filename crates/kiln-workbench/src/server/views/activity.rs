//! `GET /api/agent/{issue}/{station}/{started_at}`.

use kiln_api::{ActionRow, Activity, AgentState};

use super::issue::outcome;
use crate::server::reader::ReadError;
use crate::server::router::App;

/// The most actions one answer carries: the newest.
const SHOWN: u32 = 500;

/// `Ok(None)` when the store holds no feed, note or attempt of that run.
pub fn activity(app: &App, issue: &str, station: &str, started_at: i64) -> Result<Option<Activity>, ReadError> {
    let now = app.now();
    let mut found = None;
    for repo in app.reader.catalog()?.repos() {
        found = app.reader.agent_run(&repo, issue, station, started_at, SHOWN)?;
        if found.is_some() {
            break;
        }
    }
    let Some(run) = found else {
        return Ok(None);
    };
    // The attempt is recorded before the note is cleared, so it wins over a note still there. A run started again within
    // the same second has the same key and reads as ended until its own attempt is recorded. Letting the note win instead
    // would show a finished run whose note could not be cleared as running until the note expires.
    let state = match (&run.outcome, run.noted_until) {
        (Some(text), _) => AgentState::Ended(outcome(text)),
        (None, Some(expires_at)) if expires_at > now => AgentState::Running,
        _ => AgentState::Unknown,
    };
    let earlier_not_shown = run.total_actions.saturating_sub(u32::try_from(run.actions.len()).unwrap_or(u32::MAX));
    let feed = run.feed.unwrap_or_default();
    Ok(Some(Activity {
        issue: issue.to_string(),
        station: station.to_string(),
        state,
        withheld: feed.withheld,
        capped: feed.capped,
        earlier_not_shown,
        last_action_age_secs: feed.last_action_at.map(|at| now.saturating_sub(at).max(0)),
        actions: run.actions.into_iter().map(|a| ActionRow { seq: a.seq, at: a.at, tool: a.tool, text: a.text }).collect(),
    }))
}

#[cfg(test)]
mod tests {
    use kiln_api::{Activity, AgentState, AttemptOutcome};
    use rusqlite::{Connection, params};

    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    const STARTED: i64 = NOW - 100;

    fn activity(dir: &TempDir, path: &str) -> Activity {
        let (status, v) = get(&app(dir), &format!("/api/agent/{path}"));
        assert_eq!(status, 200, "{path}");
        serde_json::from_value(v).unwrap()
    }

    fn feed(db: &Connection, issue: &str, withheld: bool, capped: bool, last_action_at: Option<i64>) {
        db.execute(
            "INSERT INTO station_feeds (repo, issue, station, run_started_at, withheld, capped, last_action_at) \
             VALUES (?1, ?2, 'implement', ?3, ?4, ?5, ?6)",
            params![REPO, issue, STARTED, withheld, capped, last_action_at],
        )
        .unwrap();
    }

    fn actions(db: &Connection, issue: &str, count: u32) {
        for seq in 1..=count {
            db.execute(
                "INSERT INTO station_actions (repo, issue, station, run_started_at, seq, at, tool, text) \
                 VALUES (?1, ?2, 'implement', ?3, ?4, ?5, 'Bash', ?6)",
                params![REPO, issue, STARTED, seq, STARTED + i64::from(seq % 90), format!("command {seq}")],
            )
            .unwrap();
        }
    }

    fn note(db: &Connection, issue: &str, started_at: i64, expires_at: i64) {
        db.execute(
            "INSERT INTO station_runs (repo, issue, station, started_at, expires_at) VALUES (?1, ?2, 'implement', ?3, ?4)",
            params![REPO, issue, started_at, expires_at],
        )
        .unwrap();
    }

    fn attempt(db: &Connection, repo: &str, issue: &str, outcome: &str) {
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) \
             VALUES (?1, ?2, 'implement', 'claude', 'x', ?3, 'd', ?4, ?5)",
            params![repo, issue, outcome, STARTED, NOW - 1],
        )
        .unwrap();
    }

    #[test]
    fn activity_gives_the_newest_500_and_counts_the_rest() {
        let dir = TempDir::new();
        let db = db(&dir);
        feed(&db, "CLM-1", false, true, Some(NOW - 6));
        actions(&db, "CLM-1", 503);
        note(&db, "CLM-1", STARTED, NOW + 100);
        let got = activity(&dir, &format!("CLM-1/implement/{STARTED}"));
        assert_eq!((got.issue.as_str(), got.station.as_str(), got.state), ("CLM-1", "implement", AgentState::Running));
        assert_eq!((got.withheld, got.capped, got.earlier_not_shown, got.last_action_age_secs), (false, true, 3, Some(6)));
        assert_eq!(got.actions.len(), 500);
        assert_eq!(got.actions.iter().map(|a| a.seq).collect::<Vec<_>>(), (4..=503).collect::<Vec<_>>());
        let first = &got.actions[0];
        assert_eq!((first.at, first.tool.as_str(), first.text.as_str()), (STARTED + 4, "Bash", "command 4"));
    }

    #[test]
    fn a_withheld_feed_says_so_and_has_no_actions() {
        let dir = TempDir::new();
        let db = db(&dir);
        feed(&db, "CLM-1", true, false, Some(NOW - 6));
        // Should a row be there all the same, it is still not shown.
        actions(&db, "CLM-1", 2);
        let got = activity(&dir, &format!("CLM-1/implement/{STARTED}"));
        assert!(got.withheld);
        assert!(got.actions.is_empty());
        assert_eq!(got.earlier_not_shown, 0);
    }

    #[test]
    fn a_run_is_ended_running_or_unknown() {
        let dir = TempDir::new();
        let db = db(&dir);
        let state = |issue: &str| activity(&dir, &format!("{issue}/implement/{STARTED}")).state;
        // Recorded as ended, its note not yet cleared.
        feed(&db, "CLM-1", false, false, None);
        note(&db, "CLM-1", STARTED, NOW + 100);
        attempt(&db, REPO, "CLM-1", "limit_reached");
        assert_eq!(state("CLM-1"), AgentState::Ended(AttemptOutcome::LimitReached));
        // An attempt alone: a run from before the feeds, or one older than they are kept.
        attempt(&db, REPO, "CLM-2", "succeeded");
        assert_eq!(state("CLM-2"), AgentState::Ended(AttemptOutcome::Succeeded));
        // Its note has expired: nothing says it still runs.
        note(&db, "CLM-3", STARTED, NOW);
        assert_eq!(state("CLM-3"), AgentState::Unknown);
        // The note is of a later run of the same station.
        feed(&db, "CLM-4", false, false, None);
        note(&db, "CLM-4", STARTED + 1, NOW + 100);
        assert_eq!(state("CLM-4"), AgentState::Unknown);
        // A command: noted, never fed.
        note(&db, "batch 1", STARTED, NOW + 100);
        assert_eq!(state("batch%201"), AgentState::Running);
    }

    #[test]
    fn a_run_with_no_feed_note_or_attempt_is_404() {
        let dir = TempDir::new();
        let db = db(&dir);
        feed(&db, "CLM-1", false, false, None);
        attempt(&db, "o/other", "CLM-2", "succeeded");
        for path in [format!("CLM-2/implement/{STARTED}"), format!("CLM-1/triage/{STARTED}"), format!("CLM-1/implement/{}", STARTED + 1)] {
            assert_eq!(get(&app(&dir), &format!("/api/agent/{path}")).0, 404, "{path}");
        }
    }

    #[test]
    fn another_repository_s_run_of_the_same_key_is_not_read() {
        let dir = TempDir::new();
        let db = db(&dir);
        feed(&db, "CLM-1", true, true, Some(NOW - 6));
        actions(&db, "CLM-1", 2);
        note(&db, "CLM-1", STARTED, NOW + 100);
        db.execute_batch("UPDATE station_feeds SET repo = 'o/other'; UPDATE station_actions SET repo = 'o/other'; UPDATE station_runs SET repo = 'o/other'")
            .unwrap();
        assert_eq!(get(&app(&dir), &format!("/api/agent/CLM-1/implement/{STARTED}")).0, 404);
        // Its own run, noted and never fed, takes nothing from the other's feed.
        note(&db, "CLM-1", STARTED, NOW + 100);
        let got = activity(&dir, &format!("CLM-1/implement/{STARTED}"));
        assert_eq!((got.withheld, got.capped, got.last_action_age_secs, got.actions.len()), (false, false, None, 0));
        assert_eq!(get(&app(&dir), "/api/running").1["items"][0]["kind"], "Command");
    }

    #[test]
    fn a_database_without_the_feed_tables_reads_as_empty() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch("DROP TABLE station_actions; DROP TABLE station_feeds").unwrap();
        assert_eq!(get(&app(&dir), "/api/running").1, serde_json::json!({"items": []}));
        assert_eq!(get(&app(&dir), &format!("/api/agent/CLM-1/implement/{STARTED}")).0, 404);
        // What the older tables hold is still shown.
        note(&db, "CLM-1", STARTED, NOW + 100);
        let (_, running) = get(&app(&dir), "/api/running");
        assert_eq!(running["items"][0]["kind"], "Command");
        let got = activity(&dir, &format!("CLM-1/implement/{STARTED}"));
        assert_eq!((got.state, got.withheld, got.capped, got.actions.len()), (AgentState::Running, false, false, 0));
    }

    #[test]
    fn a_missing_database_has_nothing_running() {
        let dir = TempDir::new();
        assert_eq!(get(&app(&dir), "/api/running").1, serde_json::json!({"items": []}));
        assert_eq!(get(&app(&dir), &format!("/api/agent/CLM-1/implement/{STARTED}")).0, 404);
    }
}
