//! `GET /api/health`.

use std::cmp::Reverse;

use kiln_api::{Health, PassNote, fresh};

use super::{intake_summary, merge_summary};
use crate::reader::ReadError;
use crate::router::App;

const PASS_LIMIT: usize = 10;
const NOT_RECORDED: &str = "Recorded by the phase 3 daemon, which has not run yet.";

pub fn health(app: &App) -> Result<Health, ReadError> {
    let mut passes: Vec<PassNote> = app
        .reader
        .intake_passes(PASS_LIMIT)?
        .iter()
        .map(|p| PassNote {
            loop_name: "intake".into(),
            ended_at: p.ended_at,
            summary: intake_summary(p),
        })
        .chain(
            app.reader
                .merge_passes(PASS_LIMIT)?
                .iter()
                .map(|p| PassNote {
                    loop_name: "merge".into(),
                    ended_at: p.ended_at,
                    summary: merge_summary(p),
                }),
        )
        .collect();
    passes.sort_by_key(|p| Reverse(p.ended_at));
    passes.truncate(PASS_LIMIT);
    Ok(Health {
        fresh: fresh(
            app.reader.newest_decision_at(&app.config.repo)?,
            app.now(),
            app.config.stale_after_secs,
        ),
        providers: Vec::new(),
        queue: Vec::new(),
        webhooks: Vec::new(),
        sweep: None,
        passes,
        judging: app.judging.no_result_runs(),
        unrecorded: ["Providers", "Queue", "Webhooks", "Sweep"]
            .iter()
            .map(|name| format!("{name}: {NOT_RECORDED}"))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use kiln_api::{Health, JudgingRun};

    use crate::judging::Fixed;
    use crate::router::support::*;
    use crate::testdb::TempDir;

    fn body(app: &crate::router::App) -> Health {
        let (status, v) = get(app, "/api/health");
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn health_says_what_is_not_recorded_yet() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 400, 1, 1, 0)", []).unwrap();
        db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors) VALUES (1, 500, 'ok', 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 300, 0, 0, 0)", []).unwrap();
        let h = body(&app(&dir));
        assert!(h.providers.is_empty() && h.queue.is_empty() && h.webhooks.is_empty());
        assert_eq!(h.sweep, None);
        assert_eq!(h.unrecorded.len(), 4);
        for (entry, name) in h
            .unrecorded
            .iter()
            .zip(["Providers", "Queue", "Webhooks", "Sweep"])
        {
            assert!(entry.starts_with(name), "{entry}");
            assert!(
                entry.contains("Recorded by the phase 3 daemon, which has not run yet."),
                "{entry}"
            );
        }
        assert_eq!(
            h.passes
                .iter()
                .map(|p| (p.loop_name.as_str(), p.ended_at))
                .collect::<Vec<_>>(),
            vec![("merge", 500), ("intake", 400), ("intake", 300)]
        );
        assert_eq!(
            h.passes[0].summary,
            "Merge pass: 0 merged, 0 handed back, 0 errors."
        );
    }

    #[test]
    fn passes_are_limited_to_ten() {
        let dir = TempDir::new();
        let db = db(&dir);
        for i in 0..15 {
            db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, ?1, 0, 0, 0)", [100 + i]).unwrap();
        }
        let h = body(&app(&dir));
        assert_eq!(h.passes.len(), 10);
        assert_eq!(h.passes[0].ended_at, 114);
    }

    #[test]
    fn a_judging_run_with_no_result_is_never_counted_as_failed() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-1",
            "BuildImplement",
            "implement",
            9_900,
            None,
        );
        db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 400, 1, 1, 0)", []).unwrap();
        let run = JudgingRun {
            key: "CLM-1".into(),
            project: "cityloom".into(),
            at: 9_000,
            reason: "no verdict came back".into(),
            attempt: 1,
            of: 3,
        };
        let app = app(&dir).with_judging(Box::new(Fixed(vec![run.clone()])));
        let h = body(&app);
        assert_eq!(h.judging, vec![run]);
        let mut all = String::new();
        for path in ["/api/health", "/api/attention", "/api/morning"] {
            let resp = app.handle(&request(path));
            assert_eq!(resp.status, 200, "{path}");
            all.push_str(&String::from_utf8(resp.body).unwrap());
        }
        let lower = all.to_lowercase();
        assert!(
            !lower.contains("failed") && !lower.contains("fail"),
            "{all}"
        );
        assert!(all.contains("try 1 of 3"));
    }

    #[test]
    fn judging_is_empty_without_a_source() {
        let dir = TempDir::new();
        assert!(body(&app(&dir)).judging.is_empty());
    }

    #[test]
    fn the_new_endpoints_map_errors_and_run_the_guard_first() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        let app = app(&dir);
        let mut req = request("/api/health");
        req.host = Some("evil.test".into());
        assert_eq!(app.handle(&req).status, 403);
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        for path in ["/api/attention", "/api/morning", "/api/health"] {
            let resp = app.handle(&request(path));
            assert_eq!(resp.status, 503, "{path}");
            assert_eq!(
                String::from_utf8(resp.body).unwrap(),
                "{\"error\":\"store busy\"}"
            );
        }
        db.execute_batch("ROLLBACK").unwrap();
        let bad = TempDir::new();
        std::fs::write(
            bad.db(),
            "this is not a database, and it is long enough to be read as one",
        )
        .unwrap();
        for path in ["/api/attention", "/api/morning", "/api/health"] {
            let resp = crate::router::support::app(&bad).handle(&request(path));
            assert_eq!(resp.status, 500, "{path}");
            assert_eq!(
                String::from_utf8(resp.body).unwrap(),
                "{\"error\":\"store unreadable\"}"
            );
        }
    }
}
