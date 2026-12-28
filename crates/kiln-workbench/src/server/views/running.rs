//! `GET /api/running`.

use std::path::Path;

use kiln_api::{Running, RunningItem, RunningKind};

use crate::server::reader::ReadError;
use crate::server::router::App;

/// The catalogued repositories' noted runs and the gates running now, oldest first. A gate's lease names no repository,
/// so every gate is listed.
pub fn running(app: &App) -> Result<Running, ReadError> {
    let (repos, now) = (app.reader.catalog()?.repos(), app.now());
    let age = |at: i64| now.saturating_sub(at).max(0);
    let mut items = Vec::new();
    for run in app.reader.running_stations(&repos, now)? {
        let feed = app.reader.feed(&run.repo, &run.issue, &run.station, run.started_at)?;
        items.push(RunningItem {
            issue: run.issue,
            name: run.station,
            kind: if feed.is_some() { RunningKind::Agent } else { RunningKind::Command },
            started_at: run.started_at,
            age_secs: age(run.started_at),
            last_action_age_secs: feed.and_then(|f| f.last_action_at).map(age),
            finished_waiting: false,
        });
    }
    for gate in app.reader.running_steps(now)? {
        items.push(RunningItem {
            issue: gate.issue,
            name: gate.step,
            kind: RunningKind::Gate,
            started_at: gate.started_at,
            age_secs: age(gate.started_at),
            last_action_age_secs: None,
            finished_waiting: gate.verdict_path.is_some_and(|path| Path::new(&path).exists()),
        });
    }
    items.sort_by(|a, b| (a.started_at, &a.issue, &a.name).cmp(&(b.started_at, &b.issue, &b.name)));
    Ok(Running { items })
}

#[cfg(test)]
mod tests {
    use kiln_api::{Running, RunningItem, RunningKind};
    use rusqlite::{Connection, params};

    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    fn running(dir: &TempDir) -> Vec<RunningItem> {
        let (status, v) = get(&app(dir), "/api/running");
        assert_eq!(status, 200);
        serde_json::from_value::<Running>(v).unwrap().items
    }

    fn note(db: &Connection, repo: &str, issue: &str, station: &str, started_at: i64, expires_at: i64) {
        db.execute(
            "INSERT INTO station_runs (repo, issue, station, started_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, issue, station, started_at, expires_at],
        )
        .unwrap();
    }

    fn feed(db: &Connection, issue: &str, station: &str, started_at: i64, last_action_at: Option<i64>) {
        db.execute(
            "INSERT INTO station_feeds (repo, issue, station, run_started_at, withheld, capped, last_action_at) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
            params![REPO, issue, station, started_at, last_action_at],
        )
        .unwrap();
    }

    fn gate(db: &Connection, issue: &str, step: &str, started_at: i64, expires_at: i64, verdict_path: Option<&str>) {
        db.execute(
            "INSERT INTO steps (issue, step, head, pid, started_at, expires_at, heavy, verdict_path) VALUES (?1, ?2, 'h', 1, ?3, ?4, 1, ?5)",
            params![issue, step, started_at, expires_at, verdict_path],
        )
        .unwrap();
    }

    fn item(issue: &str, name: &str, kind: RunningKind, started_at: i64, last: Option<i64>) -> RunningItem {
        RunningItem {
            issue: issue.into(),
            name: name.into(),
            kind,
            started_at,
            age_secs: NOW - started_at,
            last_action_age_secs: last,
            finished_waiting: false,
        }
    }

    #[test]
    fn running_lists_agents_commands_and_gates_with_ages() {
        let dir = TempDir::new();
        let db = db(&dir);
        // No decision for any of them: what runs is listed all the same.
        note(&db, REPO, "CLM-1", "implement", NOW - 250, NOW + 100);
        feed(&db, "CLM-1", "implement", NOW - 250, Some(NOW - 6));
        note(&db, REPO, "batch 1227-09", "just test", NOW - 520, NOW + 100);
        gate(&db, "CLM-2", "green", NOW - 63, NOW + 100, None);
        note(&db, REPO, "CLM-3", "triage", NOW - 10, NOW + 100);
        feed(&db, "CLM-3", "triage", NOW - 10, None);
        // A feed of an earlier run does not make this one an agent's.
        note(&db, REPO, "CLM-4", "just test", NOW - 5, NOW + 100);
        feed(&db, "CLM-4", "just test", NOW - 900, Some(NOW - 800));
        note(&db, "o/other", "CLM-9", "implement", NOW - 300, NOW + 100);
        note(&db, REPO, "CLM-8", "implement", NOW - 900, NOW);
        gate(&db, "CLM-7", "red", NOW - 900, NOW, None);

        assert_eq!(
            running(&dir),
            vec![
                item("batch 1227-09", "just test", RunningKind::Command, NOW - 520, None),
                item("CLM-1", "implement", RunningKind::Agent, NOW - 250, Some(6)),
                item("CLM-2", "green", RunningKind::Gate, NOW - 63, None),
                item("CLM-3", "triage", RunningKind::Agent, NOW - 10, None),
                item("CLM-4", "just test", RunningKind::Command, NOW - 5, None),
            ]
        );
    }

    #[test]
    fn a_note_left_after_its_run_ended_is_not_listed() {
        let dir = TempDir::new();
        let db = db(&dir);
        let ended = |repo: &str, issue: &str, station: &str, started_at: i64| {
            db.execute(
                "INSERT INTO station_attempts (repo, issue, station, provider, sandbox, outcome, detail, started_at, ended_at) \
                 VALUES (?1, ?2, ?3, 'p', 'x', 'succeeded', 'd', ?4, ?5)",
                params![repo, issue, station, started_at, NOW],
            )
            .unwrap();
        };
        note(&db, REPO, "CLM-1", "implement", NOW - 100, NOW + 100);
        ended(REPO, "CLM-1", "implement", NOW - 100);
        // Only an attempt of the very same run says that it ended.
        note(&db, REPO, "CLM-2", "implement", NOW - 90, NOW + 100);
        ended("o/other", "CLM-2", "implement", NOW - 90);
        ended(REPO, "CLM-3", "implement", NOW - 90);
        ended(REPO, "CLM-2", "triage", NOW - 90);
        ended(REPO, "CLM-2", "implement", NOW - 900);
        assert_eq!(running(&dir), vec![item("CLM-2", "implement", RunningKind::Command, NOW - 90, None)]);
    }

    #[test]
    fn a_gate_whose_exit_file_exists_is_finished_and_waiting() {
        let dir = TempDir::new();
        let db = db(&dir);
        let written = dir.path().join("green.exit");
        std::fs::write(&written, "0\n").unwrap();
        let missing = dir.path().join("red.exit");
        gate(&db, "CLM-1", "green", NOW - 30, NOW + 100, written.to_str());
        gate(&db, "CLM-2", "red", NOW - 20, NOW + 100, missing.to_str());
        gate(&db, "CLM-3", "docs", NOW - 10, NOW + 100, None);
        assert_eq!(
            running(&dir).iter().map(|i| (i.name.as_str(), i.finished_waiting)).collect::<Vec<_>>(),
            vec![("green", true), ("red", false), ("docs", false)]
        );
    }
}
