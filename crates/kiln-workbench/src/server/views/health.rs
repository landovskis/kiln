//! `GET /api/health`.

use std::cmp::Reverse;

use kiln_api::{Health, PassNote, QueueRow, RepositoryRecording, SweepState, WebhookState, fresh};

use super::{freshness, intake_summary, merge_summary, plan_summary, utc};
use crate::server::catalog::Catalog;
use crate::server::daemon::{DaemonMeta, LoopRow, SourceRow, WakeRow};
use crate::server::reader::ReadError;
use crate::server::router::App;

const PASS_LIMIT: usize = 10;
const QUEUE_LIMIT: usize = 20;
const NO_PROVIDERS: &str = "Providers: Kiln does not store the providers' limits yet.";
const NO_DAEMON: &str = "No daemon has started on this database yet.";
/// The sources the daemon's receiver listens for, in the order shown.
const SOURCES: [&str; 2] = ["github", "linear"];

/// The sweep panel: when the daemon started and each loop's last run for each product, with the newest sweep's time.
fn sweep(meta: &DaemonMeta, loops: &[LoopRow]) -> SweepState {
    let mut parts = Vec::new();
    if let Some(at) = meta.started_at {
        let mut about = Vec::new();
        if let Some(pid) = &meta.pid {
            about.push(format!("pid {pid}"));
        }
        if let Some(version) = &meta.version {
            about.push(format!("version {version}"));
        }
        let about = if about.is_empty() { String::new() } else { format!(" ({})", about.join(", ")) };
        parts.push(format!("Daemon started {}{about}.", utc(at)));
    }
    for l in loops {
        let run = match (l.last_run_ended, &l.last_outcome) {
            (Some(at), Some(outcome)) => format!("last run ended {}, {outcome}", utc(at)),
            (Some(at), None) => format!("last run ended {}", utc(at)),
            (None, _) => "no run ended yet".to_string(),
        };
        let backoff = l.backoff_until.map(|at| format!("; backing off until {}", utc(at))).unwrap_or_default();
        parts.push(format!("{} ({}): {run}{backoff}.", crate::display_name(&l.kind), l.product));
    }
    SweepState { last_at: loops.iter().filter_map(|l| l.last_sweep).max(), note: parts.join(" ") }
}

fn reason_words(reason: &str) -> String {
    match reason {
        "sweep" => "the sweep".to_string(),
        "start" => "the daemon's start".to_string(),
        "github" => "GitHub".to_string(),
        "linear" => "Linear".to_string(),
        "manual" => "a person".to_string(),
        other => other.to_string(),
    }
}

fn queue_row(catalog: &Catalog, w: &WakeRow) -> QueueRow {
    let project = match &w.project {
        Some(id) => catalog.project(id).map_or_else(|| id.clone(), |p| p.name.clone()),
        None => "every project".to_string(),
    };
    let when = match w.taken_at {
        Some(at) => format!("running since {}", utc(at)),
        None => format!("due {}", utc(w.not_before)),
    };
    QueueRow {
        key: w.issue.clone().unwrap_or_else(|| "the whole loop".to_string()),
        project,
        next_step: match &w.product {
            Some(product) => format!("run the {} loop ({product})", crate::display_name(&w.kind)),
            None => format!("run the {} loop", crate::display_name(&w.kind)),
        },
        why: format!("Woken by {}; {when}.", reason_words(&w.reason)),
    }
}

fn webhooks(sources: &[SourceRow]) -> Vec<WebhookState> {
    SOURCES
        .iter()
        .map(|&name| {
            let row = sources.iter().find(|s| s.source == name);
            let state = match row {
                Some(s) if s.silent => "silent",
                Some(SourceRow { last_delivery: Some(_), .. }) => "heard",
                _ => "not heard yet",
            };
            WebhookState { source: name.to_string(), last_delivery: row.and_then(|s| s.last_delivery), state: state.to_string() }
        })
        .collect()
}

pub fn health(app: &App) -> Result<Health, ReadError> {
    let mut passes: Vec<PassNote> = app
        .reader
        .intake_passes(PASS_LIMIT)?
        .iter()
        .map(|p| PassNote { loop_name: "intake".into(), ended_at: p.ended_at, summary: intake_summary(p) })
        .chain(app.reader.plan_passes(PASS_LIMIT)?.iter().map(|p| PassNote { loop_name: "plan".into(), ended_at: p.ended_at, summary: plan_summary(p) }))
        .chain(app.reader.merge_passes(PASS_LIMIT)?.iter().map(|p| PassNote { loop_name: "merge".into(), ended_at: p.ended_at, summary: merge_summary(p) }))
        .collect();
    passes.sort_by_key(|p| Reverse(p.ended_at));
    passes.truncate(PASS_LIMIT);
    let catalog = app.reader.catalog()?;
    let meta = app.reader.daemon_meta()?;
    let loops = app.reader.daemon_loops()?;
    // The daemon writes `started_at` when it starts; a loop row alone also shows one ran here.
    let ran = meta.started_at.is_some() || !loops.is_empty();
    let mut unrecorded = vec![NO_PROVIDERS.to_string()];
    let (queue, webhooks, sweep) = if ran {
        let queue = app.reader.pending_wakeups(QUEUE_LIMIT)?.iter().map(|w| queue_row(&catalog, w)).collect();
        (queue, webhooks(&app.reader.hook_sources()?), Some(sweep(&meta, &loops)))
    } else {
        unrecorded.extend(["Queue", "Webhooks", "Sweep"].iter().map(|name| format!("{name}: {NO_DAEMON}")));
        (Vec::new(), Vec::new(), None)
    };
    Ok(Health {
        repositories: catalog
            .repos
            .iter()
            .map(|r| RepositoryRecording {
                repo: r.repo.clone(),
                recorded_at: r.recorded_at,
                stale: fresh(r.recorded_at, app.now(), app.config.stale_after_secs).stale,
            })
            .collect(),
        fresh: freshness(app, &catalog, &catalog.repos()),
        providers: Vec::new(),
        queue,
        webhooks,
        sweep,
        passes,
        judging: app.judging.no_result_runs(),
        unrecorded,
    })
}

#[cfg(test)]
mod tests {
    use kiln_api::{Health, JudgingRun};

    use crate::server::judging::Fixed;
    use crate::server::router::support::*;
    use crate::server::testdb::TempDir;

    fn body(app: &crate::server::router::App) -> Health {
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
        db.execute("INSERT INTO plan_passes (started_at, ended_at, planned, handed_back) VALUES (1, 450, 2, 1)", []).unwrap();
        let h = body(&app(&dir));
        assert!(h.providers.is_empty() && h.queue.is_empty() && h.webhooks.is_empty());
        assert_eq!(h.sweep, None);
        assert_eq!(
            h.unrecorded,
            [
                "Providers: Kiln does not store the providers' limits yet.",
                "Queue: No daemon has started on this database yet.",
                "Webhooks: No daemon has started on this database yet.",
                "Sweep: No daemon has started on this database yet.",
            ]
        );
        assert_eq!(
            h.passes.iter().map(|p| (p.loop_name.as_str(), p.ended_at)).collect::<Vec<_>>(),
            vec![("merge", 500), ("plan", 450), ("intake", 400), ("intake", 300)]
        );
        assert_eq!(h.passes[0].summary, "Integrate pass: 0 integrated, 0 handed back, 0 errors.");
        assert_eq!(h.passes[1].summary, "Plan pass: 2 planned, 1 handed back.");
        assert_eq!(h.passes[2].summary, "Intake pass: 1 taken, 1 planned, 0 handed back.", "an older pass that planned says so");
        assert_eq!(h.passes[3].summary, "Intake pass: 0 taken, 0 handed back.", "a pass that planned nothing does not");
    }

    fn daemon(db: &rusqlite::Connection) {
        db.execute_batch(
            "INSERT INTO daemon_meta (k, v) VALUES ('started_at', '9000'), ('pid', '2239'), ('version', '0.1.0');
             INSERT INTO daemon_unit_loops (kind, product, last_run_started, last_run_ended, last_outcome, last_sweep) VALUES ('deploy', 'cityloom', 9500, 9530, 'ok', 9600);
             INSERT INTO daemon_unit_loops (kind, product, last_run_started, last_run_ended, last_outcome, last_sweep, backoff_until) VALUES ('merge', 'cityloom', 9100, 9200, 'timeout', 9300, 9999);
             INSERT INTO wakeups (kind, project, issue, reason, queued_at, not_before, taken_at, done_at) VALUES ('deploy', NULL, NULL, 'sweep', 9000, 9003, 9003, 9010);
             INSERT INTO wakeups (kind, project, issue, reason, queued_at, not_before, taken_at, done_at) VALUES ('implement', 'p1', 'CLM-7', 'linear', 9700, 9703, NULL, NULL);
             INSERT INTO wakeups (kind, project, issue, reason, queued_at, not_before, taken_at, done_at) VALUES ('deploy', NULL, NULL, 'sweep', 9720, 9723, 9723, NULL);
             INSERT INTO hook_sources (source, last_delivery, silent) VALUES ('github', 9650, 0);",
        )
        .unwrap();
    }

    #[test]
    fn health_follows_the_daemon_s_own_records() {
        let dir = TempDir::new();
        daemon(&db(&dir));
        let h = body(&app(&dir));
        assert_eq!(h.unrecorded, ["Providers: Kiln does not store the providers' limits yet."]);
        let sweep = h.sweep.expect("a sweep");
        assert_eq!(sweep.last_at, Some(9600));
        assert_eq!(
            sweep.note,
            "Daemon started 1970-01-01 02:30 UTC (pid 2239, version 0.1.0). \
             deploy (cityloom): last run ended 1970-01-01 02:38 UTC, ok. \
             integrate (cityloom): last run ended 1970-01-01 02:33 UTC, timeout; backing off until 1970-01-01 02:46 UTC."
        );
        let queue: Vec<_> = h.queue.iter().map(|q| (q.key.as_str(), q.project.as_str(), q.next_step.as_str(), q.why.as_str())).collect();
        assert_eq!(
            queue,
            [
                ("CLM-7", "cityloom", "run the implement loop", "Woken by Linear; due 1970-01-01 02:41 UTC."),
                ("the whole loop", "every project", "run the deploy loop", "Woken by the sweep; running since 1970-01-01 02:42 UTC."),
            ]
        );
        let hooks: Vec<_> = h.webhooks.iter().map(|w| (w.source.as_str(), w.last_delivery, w.state.as_str())).collect();
        assert_eq!(hooks, [("github", Some(9650), "heard"), ("linear", None, "not heard yet")]);
    }

    #[test]
    fn health_lists_a_row_per_loop_and_product() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch(
            "INSERT INTO daemon_unit_loops (kind, product, last_run_ended, last_outcome, last_sweep) VALUES ('merge', 'alpha', 9200, 'ok', 9300);
             INSERT INTO daemon_unit_loops (kind, product, last_run_ended, last_outcome, last_sweep, backoff_until) VALUES ('merge', 'beta', 9100, 'timeout', 9300, 9999);
             INSERT INTO wakeups (kind, product, reason, queued_at, not_before) VALUES ('merge', 'beta', 'sweep', 9700, 9703);",
        )
        .unwrap();
        let h = body(&app(&dir));
        assert_eq!(
            h.sweep.expect("a sweep").note,
            "integrate (alpha): last run ended 1970-01-01 02:33 UTC, ok. \
             integrate (beta): last run ended 1970-01-01 02:31 UTC, timeout; backing off until 1970-01-01 02:46 UTC."
        );
        assert_eq!(h.queue[0].next_step, "run the integrate loop (beta)");
    }

    #[test]
    fn health_reads_a_database_whose_wakeups_lack_the_product_column() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch(crate::server::daemon::tests::OLD_WAKEUPS).unwrap();
        db.execute_batch(
            "INSERT INTO daemon_meta (k, v) VALUES ('started_at', '9000');
             INSERT INTO wakeups (kind, reason, queued_at, not_before) VALUES ('merge', 'sweep', 9700, 9703);",
        )
        .unwrap();
        let h = body(&app(&dir));
        assert_eq!(h.queue[0].next_step, "run the integrate loop");
    }

    #[test]
    fn a_silent_source_says_so() {
        let dir = TempDir::new();
        let db = db(&dir);
        daemon(&db);
        db.execute("INSERT INTO hook_sources (source, last_delivery, silent) VALUES ('linear', 9100, 1)", []).unwrap();
        let h = body(&app(&dir));
        assert_eq!(h.webhooks[1].state, "silent");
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
        put(&db, "p1", "CLM-1", "BuildImplement", "implement", 9_900, None);
        db.execute("INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back) VALUES (1, 400, 1, 1, 0)", []).unwrap();
        let run = JudgingRun { key: "CLM-1".into(), project: "cityloom".into(), at: 9_000, reason: "no verdict came back".into(), attempt: 1, of: 3 };
        let app = app(&dir).with_judging(Box::new(Fixed(vec![run.clone()])));
        let h = body(&app);
        assert_eq!(h.judging, vec![run]);
        let mut all = String::new();
        for path in ["/api/health", "/api/overview"] {
            let resp = app.handle(&request(path));
            assert_eq!(resp.status, 200, "{path}");
            all.push_str(&String::from_utf8(resp.body).unwrap());
        }
        let lower = all.to_lowercase();
        assert!(!lower.contains("failed") && !lower.contains("fail"), "{all}");
        assert!(all.contains("try 1 of 3"));
    }

    #[test]
    fn the_removed_morning_endpoint_is_not_found() {
        let dir = TempDir::new();
        assert_eq!(app(&dir).handle(&request("/api/morning")).status, 404);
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
        for path in ["/api/overview", "/api/health"] {
            let resp = app.handle(&request(path));
            assert_eq!(resp.status, 503, "{path}");
            assert_eq!(String::from_utf8(resp.body).unwrap(), "{\"error\":\"store busy\"}");
        }
        db.execute_batch("ROLLBACK").unwrap();
        let bad = TempDir::new();
        std::fs::write(bad.db(), "this is not a database, and it is long enough to be read as one").unwrap();
        for path in ["/api/overview", "/api/health"] {
            let resp = crate::server::router::support::app(&bad).handle(&request(path));
            assert_eq!(resp.status, 500, "{path}");
            assert_eq!(String::from_utf8(resp.body).unwrap(), "{\"error\":\"store unreadable\"}");
        }
    }

    #[test]
    fn every_catalogued_repository_is_listed_with_its_last_clean_recording() {
        let dir = TempDir::new();
        let db = crate::server::router::support::db(&dir);
        crate::server::testdb::catalog_repo(&db, "o/r", true, (5, 5), Some(100));
        crate::server::testdb::unrecorded_repo(&db, "o/site", "Cityloom");
        let now = crate::server::router::support::app(&dir).now();
        crate::server::testdb::catalog_repo(&db, "o/new", false, (5, 5), Some(now));
        let h = body(&crate::server::router::support::app(&dir));
        assert_eq!(
            h.repositories.iter().map(|r| (r.repo.as_str(), r.recorded_at, r.stale)).collect::<Vec<_>>(),
            // The test's clock is far past 100.
            [("o/new", Some(now), false), ("o/r", Some(100), true), ("o/site", None, true)]
        );
    }
}
