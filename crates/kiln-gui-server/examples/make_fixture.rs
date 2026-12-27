//! Writes a fixture database for looking at the GUI, and a `kiln-gui.fixture.toml` that points at it.
//!
//! ```text
//! cargo run -p kiln-gui-server --example make_fixture --features test-support -- /path/fixture.db [/path/config.toml] [--stale]
//! ```
//!
//! The config defaults to `kiln-gui.fixture.toml` next to the database. Both files must not exist yet; nothing is
//! overwritten and nothing but those two paths is written. The tables are the store's own, made by the `testdb`
//! helpers. All times are relative to the moment this runs, so the store reads as recent; `--stale` makes the newest
//! decision two hours old instead (the GUI then warns that its data may be old). The store catalogs two products in
//! two repositories, with three projects (one paused). The config has port 8788, no `hidden_token_file`, and `static_dir` is the coordinator's `kiln-gui/dist`.
//! Nothing is read from a real database and nothing touches the network.
//!
//! For "Running" and the activity pages it also notes an agent with a feed, a running gate, a finished gate waiting
//! to be collected, a merge command and a run whose feed is withheld. Their leases last six hours.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use kiln_core::activity::actions_in;
use kiln_gui_server::testdb;
use rusqlite::{Connection, params};

const REPO: &str = "alandovskis/cityloom";
/// The second product's repository: the issues keyed `TRD-` are its.
const OTHER_REPO: &str = "alandovskis/kiln";
const PRODUCT: &str = "CityLoom";
const OTHER_PRODUCT: &str = "Kiln & Co";
const USAGE: &str = "usage: make_fixture <fixture.db> [<config.toml>] [--stale]";

const CITYLOOM: &str = "11111111-1111-4111-8111-111111111111";
const KILN: &str = "22222222-2222-4222-8222-222222222222";
const DOCS: &str = "33333333-3333-4333-8333-333333333333";

const HOSTILE_IMG: &str = "<img src=x onerror=alert(1)>";
const HOSTILE_MARKUP: &str = "\"quoted\" & <b>bold</b>";

const MIN: i64 = 60;
const HOUR: i64 = 3600;

/// One decision row of an issue: where it went and who owned it, `ago` seconds before the newest decision.
struct Step {
    ago: i64,
    place: &'static str,
    owner: &'static str,
}

struct Issue {
    key: &'static str,
    project: &'static str,
    title: String,
    state: &'static str,
    pr: Option<(i64, &'static str)>,
    /// Oldest first.
    steps: Vec<Step>,
}

fn step(ago: i64, place: &'static str, owner: &'static str) -> Step {
    Step { ago, place, owner }
}

/// The issues: every column of the pipeline has a card, and five are in flight (the shared limit).
fn issues() -> Vec<Issue> {
    let long = "L".repeat(300);
    vec![
        // Triage
        Issue {
            key: "CLM-101",
            project: CITYLOOM,
            title: "Add a ruler to the street editor".into(),
            state: "Todo",
            pr: None,
            steps: vec![step(20 * HOUR, "TriageQueue", "—")],
        },
        Issue {
            key: "CLM-102",
            project: CITYLOOM,
            title: long,
            state: "Todo",
            pr: None,
            steps: vec![step(19 * HOUR, "TriageQueue", "intake"), step(18 * HOUR, "Plan", "—")],
        },
        Issue { key: "TRD-25", project: KILN, title: HOSTILE_MARKUP.into(), state: "Todo", pr: None, steps: vec![step(5 * HOUR, "Plan", "—")] },
        Issue {
            key: "DOC-6",
            project: DOCS,
            title: "Explain the junction rules".into(),
            state: "Todo",
            pr: None,
            steps: vec![step(7 * HOUR, "TriageQueue", "—")],
        },
        // Implement
        Issue {
            key: "CLM-103",
            project: CITYLOOM,
            title: "Widen the street editor".into(),
            state: "In Progress",
            pr: None,
            steps: vec![step(15 * HOUR, "Plan", "intake"), step(14 * HOUR, "MakeWorktree", "implement"), step(13 * HOUR, "BuildImplement", "implement")],
        },
        Issue {
            key: "CLM-104",
            project: CITYLOOM,
            title: "Snap junction arms to a grid".into(),
            state: "In Progress",
            pr: None,
            steps: vec![step(12 * HOUR, "Plan", "intake"), step(11 * HOUR, "BuildFromPlan { gate_first: true }", "—")],
        },
        Issue {
            key: "TRD-21",
            project: KILN,
            title: "Show the shared limits on the overview".into(),
            state: "In Progress",
            pr: None,
            steps: vec![
                step(22 * HOUR, "BuildImplement", "implement"),
                step(10 * HOUR, "Review", "implement"),
                step(9 * HOUR, "RejectedNotBuilt { k: 2 }", "implement"),
            ],
        },
        Issue {
            key: "TRD-23",
            project: KILN,
            title: "Keep the last data when the store is busy".into(),
            state: "In Progress",
            pr: None,
            steps: vec![step(8 * HOUR, "Review", "implement"), step(6 * HOUR, "FindingsAtHead", "—")],
        },
        Issue {
            key: "DOC-5",
            project: DOCS,
            title: "Write the README".into(),
            state: "In Progress",
            pr: None,
            steps: vec![step(4 * HOUR, "MakeWorktree", "implement")],
        },
        // Merge: two PRs awaiting approval
        Issue {
            key: "CLM-105",
            project: CITYLOOM,
            title: "Colour the districts by density".into(),
            state: "In Review",
            pr: Some((412, "9f3c2ab41d")),
            steps: vec![step(16 * HOUR, "BuildImplement", "implement"), step(3 * HOUR, "Review", "implement"), step(0, "InReview", "merge")],
        },
        Issue {
            key: "TRD-22",
            project: KILN,
            title: HOSTILE_IMG.into(),
            state: "In Review",
            pr: Some((77, "c5e0971fa2")),
            steps: vec![step(21 * HOUR, "BuildImplement", "implement"), step(2 * HOUR, "InReview", "merge")],
        },
        // Handed back
        Issue {
            key: "CLM-106",
            project: CITYLOOM,
            title: "Decide the minimum lane width".into(),
            state: "In Progress",
            pr: None,
            steps: vec![step(23 * HOUR, "BuildImplement", "implement"), step(90 * MIN, "WaitingForPerson", "implement")],
        },
        // Done
        Issue {
            key: "CLM-107",
            project: CITYLOOM,
            title: "Fix the bridge tiles".into(),
            state: "Done",
            pr: Some((398, "0b77d1e3c9")),
            steps: vec![step(23 * HOUR + 30 * MIN, "InReview", "merge"), step(22 * HOUR + 30 * MIN, "Closed", "—")],
        },
        Issue {
            key: "CLM-108",
            project: CITYLOOM,
            title: "Release 0.37.0 notes".into(),
            state: "Done",
            pr: Some((405, "a14d90f6e8")),
            steps: vec![step(8 * HOUR, "InReview", "merge"), step(5 * HOUR, "WatchDeploy", "—")],
        },
        Issue {
            key: "DOC-8",
            project: DOCS,
            title: "Fix the broken links".into(),
            state: "Done",
            pr: None,
            steps: vec![step(18 * HOUR, "BuildImplement", "implement"), step(17 * HOUR, "Closed", "—")],
        },
        // Other: a place this build does not know, and an issue not placed
        Issue {
            key: "TRD-24",
            project: KILN,
            title: "A place from a newer Kiln".into(),
            state: "Todo",
            pr: None,
            steps: vec![step(3 * HOUR, "Banana { ripe: true }", "—")],
        },
    ]
}

/// A station attempt: issue, station, provider, model, outcome, detail, and how long ago it ended (seconds before the newest decision).
type Attempt = (&'static str, &'static str, &'static str, Option<&'static str>, &'static str, String, i64);

fn attempts() -> Vec<Attempt> {
    vec![
        ("CLM-103", "plan", "claude", Some("claude-opus-4-7"), "succeeded", "Plan written.".into(), 15 * HOUR),
        ("CLM-103", "build", "claude", Some("claude-sonnet-5-5"), "failed", "The gate failed: 2 tests red.".into(), 12 * HOUR),
        ("CLM-103", "build", "claude", Some("claude-sonnet-5-5"), "limit_reached", "Usage limit reached; resets in 5 hours.".into(), 40 * MIN),
        ("CLM-104", "build", "codex", None, "login_error", "The provider asked for a new login.".into(), 11 * HOUR),
        ("CLM-104", "build", "claude", Some("claude-sonnet-5-5"), "succeeded", "Built; the gate is next.".into(), 10 * HOUR),
        ("CLM-105", "build", "claude", Some("claude-sonnet-5-5"), "succeeded", "Built and gated.".into(), 16 * HOUR),
        ("CLM-105", "review", "claude", Some("claude-opus-4-7"), "succeeded", "No findings at the head.".into(), 3 * HOUR),
        ("CLM-106", "build", "claude", Some("claude-sonnet-5-5"), "failed", HOSTILE_IMG.into(), 100 * MIN),
        ("CLM-106", "productowner", "claude", Some("claude-sonnet-5-5"), "failed", "the outputs were refused (outputs)".into(), 80 * MIN),
        ("TRD-21", "build", "claude", Some("claude-sonnet-5-5"), "succeeded", "Built.".into(), 22 * HOUR),
        ("TRD-21", "review", "claude", Some("claude-opus-4-7"), "failed", "Rejected: the limits row hides the merge note.".into(), 10 * HOUR),
        ("TRD-21", "review", "claude", Some("claude-opus-4-7"), "failed", "\"quoted\" & <b>bold</b> notes in the finding.".into(), 9 * HOUR),
        ("TRD-22", "build", "claude", Some("claude-sonnet-5-5"), "succeeded", "Built and gated.".into(), 21 * HOUR),
        ("DOC-5", "plan", "claude", Some("claude-sonnet-5-5"), "succeeded", "Plan written.".into(), 5 * HOUR),
        ("CLM-108", "build", "claude", Some("claude-sonnet-5-5"), "succeeded", "Built.".into(), 9 * HOUR),
    ]
}

fn toml_str(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn repo_of(issue: &str) -> &'static str {
    if issue.starts_with("TRD-") { OTHER_REPO } else { REPO }
}

/// Two products, one repository each, as the daemon's recording pass would catalog them.
fn write_catalog(db: &Connection, newest: i64) {
    testdb::catalog_repo(db, REPO, true, (5, 3), Some(newest));
    testdb::catalog_repo(db, OTHER_REPO, true, (2, 2), Some(newest));
    testdb::catalog_project(db, REPO, CITYLOOM, PRODUCT, "CityLoom", false);
    testdb::catalog_project(db, REPO, DOCS, PRODUCT, "Docs", true);
    testdb::catalog_project(db, OTHER_REPO, KILN, OTHER_PRODUCT, "Kiln", false);
}

fn write_rows(db: &Connection, now: i64, newest: i64) {
    let at = |ago: i64| newest - ago;
    for issue in issues() {
        let last = issue.steps.len() - 1;
        for (i, s) in issue.steps.iter().enumerate() {
            // Only the newest row of an issue carries its PR; earlier rows were before the PR existed.
            let (pr, head) = match issue.pr {
                Some((n, h)) if i == last || s.place == "InReview" => (Some(n), Some(h)),
                _ => (None, None),
            };
            db.execute(
                "INSERT INTO decisions (repo, project_id, identifier, place, owner, at, title, state, pr_number, pr_head) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![repo_of(issue.key), issue.project, issue.key, s.place, s.owner, at(s.ago), issue.title, issue.state, pr, head],
            )
            .unwrap();
        }
    }
    for (issue, station, provider, model, outcome, detail, ago) in attempts() {
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5, 'worktree', ?6, ?7, ?8, ?9)",
            params![repo_of(issue), issue, station, provider, model, outcome, detail, at(ago) - 8 * MIN, at(ago)],
        )
        .unwrap();
    }
    for (issue, sha, action, detail, ago) in [
        ("CLM-108", "a14d90f6e8", "waited", "the deploy workflow was still running", 5 * HOUR + 10 * MIN),
        ("CLM-108", "a14d90f6e8", "finished", "closed the issue; deleted the branch", 5 * HOUR),
        ("CLM-107", "0b77d1e3c9", "finished", "closed the issue; deleted the branch", 22 * HOUR + 30 * MIN),
        ("CLM-106", "7d2e55b0aa", "handed_back", "labelled deploy-failed; posted the handed-back record", 90 * MIN),
    ] {
        db.execute(
            "INSERT INTO deploy_actions (repo, identifier, merge_sha, action, detail, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![REPO, issue, sha, action, detail, at(ago)],
        )
        .unwrap();
    }
    // The deploy loop's runs, beside its actions: one waiting on the deploy, then finished, and one that failed.
    let waited = ("blocked", Some("wait for the deploy"), Some("deployed"), None, Some("running"), None, Some("the deploy workflow was still running"));
    let failed = ("failed", Some("label deploy-failed"), None, None, None, None, Some("the label could not be added: 502"));
    for (issue, end, tasks, ago) in [
        ("CLM-108", waited, vec![("wait for the deploy", None)], 5 * HOUR + 10 * MIN),
        ("CLM-108", testdb::FINISHED, vec![("wait for the deploy", None), ("move to done", Some("moved")), ("delete the branch", Some("deleted"))], 5 * HOUR),
        ("CLM-106", failed, vec![("wait for the deploy", None), ("label deploy-failed", None)], 90 * MIN),
    ] {
        let id = testdb::loop_run(db, REPO, "deploy", issue, at(ago), end);
        for (seq, (task, ran)) in (0i64..).zip(&tasks) {
            db.execute("INSERT INTO task_runs (run_id, seq, task) VALUES (?1, ?2, ?3)", params![id, seq, task]).unwrap();
            let gate = if *task == "wait for the deploy" { "deployed" } else { "written" };
            let blocked = end.0 == "blocked";
            let (check0, why0) = if blocked {
                ("running", end.6)
            } else if ran.is_some() || (end.0 == "failed" && seq == 1) {
                ("not_passed", Some("not written yet"))
            } else {
                ("passed", None)
            };
            db.execute(
                "INSERT INTO gate_runs (run_id, seq, n, gate, round, check_kind, why) VALUES (?1, ?2, 0, ?3, 0, ?4, ?5)",
                params![id, seq, gate, check0, why0],
            )
            .unwrap();
            if let Some(detail) = ran {
                db.execute("INSERT INTO task_rounds (run_id, seq, round, outcome, detail) VALUES (?1, ?2, 1, 'ran', ?3)", params![id, seq, detail]).unwrap();
                db.execute(
                    "INSERT INTO gate_runs (run_id, seq, n, gate, round, check_kind, why) VALUES (?1, ?2, 1, ?3, 1, 'passed', NULL)",
                    params![id, seq, gate],
                )
                .unwrap();
            } else if end.0 == "failed" && seq == 1 {
                db.execute("INSERT INTO task_rounds (run_id, seq, round, outcome, detail) VALUES (?1, ?2, 1, 'failed', ?3)", params![id, seq, end.6]).unwrap();
            }
        }
    }
    // The intake loop's runs, one per issue of an intake pass below: two triaged feasible, one handed back, then an idle
    // pass.
    for (issue, task, detail, ago) in [
        ("CLM-102", "triage", "feasible, waits for the plan loop", 20 * HOUR - 58),
        ("CLM-103", "triage", "feasible, waits for the plan loop", 20 * HOUR - 40),
        ("CLM-106", "hand back", "the triage asked a question: which width?", 12 * HOUR - 30),
        ("pass", "", "", 4 * HOUR - 70),
    ] {
        let id = testdb::loop_run(db, REPO, "intake", issue, at(ago), testdb::FINISHED);
        if !task.is_empty() {
            db.execute("INSERT INTO task_runs (run_id, seq, task) VALUES (?1, 0, ?2)", params![id, task]).unwrap();
            db.execute("INSERT INTO task_rounds (run_id, seq, round, outcome, detail) VALUES (?1, 0, 1, 'ran', ?2)", params![id, detail]).unwrap();
        }
    }
    // The plan loop's runs, one per issue of a plan pass below: a plan posted and a hand-back, then a stop on Claude's limit.
    let stopped = ("stopped", None, None, None, None, Some("Claude limit reached"), Some("the Claude usage limit was reached"));
    for (issue, end, task, outcome, detail, ago) in [
        ("CLM-103", testdb::FINISHED, "plan", "ran", "plan posted", 11 * HOUR + 27 * MIN),
        ("CLM-106", testdb::FINISHED, "hand back", "ran", "the plan failed its checks twice", 11 * HOUR + 28 * MIN),
        ("CLM-102", stopped, "plan", "stop", "Claude limit reached: the Claude usage limit was reached", 3 * HOUR + 30 * MIN - 30),
    ] {
        let id = testdb::loop_run(db, REPO, "plan", issue, at(ago), end);
        db.execute("INSERT INTO task_runs (run_id, seq, task) VALUES (?1, 0, ?2)", params![id, task]).unwrap();
        db.execute("INSERT INTO task_rounds (run_id, seq, round, outcome, detail) VALUES (?1, 0, 1, ?2, ?3)", params![id, outcome, detail]).unwrap();
    }
    // Intake passes, plan passes, then merge passes; the latest of each is the newest.
    for (start_ago, took, taken, planned, handed_back, stopped_on) in
        [(20 * HOUR, 60, 3, 0, 0, None), (12 * HOUR, 45, 2, 0, 1, None), (4 * HOUR, 70, 1, 0, 0, Some("the Linear queue was unreachable"))]
    {
        db.execute(
            "INSERT INTO intake_passes (started_at, ended_at, taken, planned, handed_back, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![at(start_ago), at(start_ago) + took, taken, planned, handed_back, stopped_on],
        )
        .unwrap();
    }
    // Plan passes, each a little after an intake pass.
    for (start_ago, took, planned, handed_back, stopped_on) in
        [(19 * HOUR + 30 * MIN, 240, 3, 0, None), (11 * HOUR + 30 * MIN, 180, 1, 1, None), (3 * HOUR + 30 * MIN, 30, 0, 0, Some("Claude limit reached"))]
    {
        db.execute(
            "INSERT INTO plan_passes (started_at, ended_at, planned, handed_back, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![at(start_ago), at(start_ago) + took, planned, handed_back, stopped_on],
        )
        .unwrap();
    }
    for (start_ago, outcome, dispatched, merged, records, handed_back, errors, stopped_on) in [
        (22 * HOUR + 40 * MIN, "Merged: #398 (0.36.1, merge 0b77d1e3c9)", 1, 1, 1, 0, 0, None),
        (8 * HOUR, "Merged: #405 (0.37.0, merge a14d90f6e8)", 1, 1, 1, 0, 0, None),
        (2 * HOUR, "Stopped at: step 7.1, main's last deploy", 1, 0, 0, 1, 1, Some("Stopped at: step 7.1, main's last deploy")),
    ] {
        db.execute(
            "INSERT INTO merge_passes (started_at, ended_at, outcome, dispatched, merged, records, handed_back, errors, stopped_on) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![at(start_ago), at(start_ago) + 120, outcome, dispatched, merged, records, handed_back, errors, stopped_on],
        )
        .unwrap();
    }
    // One open merge stop: the pass above stopped on it.
    db.execute(
        "INSERT INTO merge_stops (step, reason, integration_pr, head, at, cleared_at) VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params!["step 7.1, main's last deploy", "the deploy of main is still running", Some(412), "9f3c2ab41d", at(2 * HOUR)],
    )
    .unwrap();
    // A stop that was cleared a day ago, for the history.
    db.execute(
        "INSERT INTO merge_stops (step, reason, integration_pr, head, at, cleared_at) VALUES ('Start', 'a branch was not up to date', NULL, NULL, ?1, ?2)",
        params![now - 26 * HOUR, now - 25 * HOUR],
    )
    .unwrap();
}

/// A token of no use to anyone, long enough to be taken for one: it shows what masking looks like.
const FAKE_TOKEN: &str = "ghp_fixtureFIXTUREfixtureFIXTURE1234";

/// What is running at `now`, and one ended run whose feed was withheld. `existing` is a file that exists: it stands for
/// the exit file of a gate that has finished.
fn write_running(db: &Connection, now: i64, newest: i64, existing: &Path) {
    let lease = now + 6 * HOUR;
    for (issue, station, age) in [("CLM-104", "implement", 4 * MIN + 12), ("batch 20261226-0900", "just test", 8 * MIN + 40)] {
        db.execute(
            "INSERT INTO station_runs (repo, issue, station, started_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![REPO, issue, station, now - age, lease],
        )
        .unwrap();
    }
    for (issue, gate, age, verdict) in [("CLM-103", "green", MIN + 3, None), ("TRD-21", "red", 12 * MIN, Some(existing.display().to_string()))] {
        db.execute(
            "INSERT INTO steps (issue, step, head, pid, started_at, expires_at, heavy, verdict_path) VALUES (?1, ?2, '9f3c2ab41d', 0, ?3, ?4, 1, ?5)",
            params![issue, gate, now - age, lease, verdict],
        )
        .unwrap();
    }

    let long = format!("cargo test -p kiln-runtime {}-- --nocapture 2>&1 | tee target/test.log", "--test store::feed ".repeat(12));
    let secret = format!("GITHUB_TOKEN={FAKE_TOKEN} gh api repos/o/r && curl -u deploy:{FAKE_TOKEN} https://example.invalid");
    let actions = [
        (240, "Read", "file_path", "crates/kiln-runtime/src/store/mod.rs".to_string()),
        (180, "Bash", "command", long),
        (90, "Grep", "pattern", "<img src=x onerror=alert(1)>".to_string()),
        (30, "Bash", "command", secret),
        (6, "Edit", "file_path", "crates/kiln-runtime/src/store/feed.rs".to_string()),
    ];
    let started = now - (4 * MIN + 12);
    db.execute(
        "INSERT INTO station_feeds (repo, issue, station, run_started_at, withheld, capped, last_action_at) VALUES (?1, 'CLM-104', 'implement', ?2, 0, 0, ?3)",
        params![REPO, started, now - 6],
    )
    .unwrap();
    for (seq, (ago, tool, key, text)) in (1i64..).zip(&actions) {
        let line = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": tool, "input": {*key: text}}]}});
        // Masked by the code the runner uses, so the page shows what it would really show.
        let action = actions_in(&line.to_string(), &[]).remove(0);
        db.execute(
            "INSERT INTO station_actions (repo, issue, station, run_started_at, seq, at, tool, text) VALUES (?1, 'CLM-104', 'implement', ?2, ?3, ?4, ?5, ?6)",
            params![REPO, started, seq, now - ago, action.tool, action.text],
        )
        .unwrap();
    }

    // `attempts` holds the matching attempt, which links the issue page to this run.
    db.execute(
        "INSERT INTO station_feeds (repo, issue, station, run_started_at, withheld, capped) VALUES (?1, 'CLM-106', 'productowner', ?2, 1, 0)",
        params![REPO, newest - 80 * MIN - 8 * MIN],
    )
    .unwrap();
}

fn config_text(db: &Path, static_dir: &Path) -> String {
    format!(
        "# A fixture for looking at the GUI: made by `make_fixture`, which reads nothing real.\n\
         db_path = {}\nport = 8788\nstatic_dir = {}\n",
        toml_str(&db.display().to_string()),
        toml_str(&static_dir.display().to_string()),
    )
}

fn run() -> Result<(PathBuf, PathBuf), String> {
    let mut stale = false;
    let mut paths = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--stale" {
            stale = true;
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    let (db_path, config_path) = match paths.as_slice() {
        [db] => (db.clone(), db.parent().unwrap_or(Path::new("")).join("kiln-gui.fixture.toml")),
        [db, config] => (db.clone(), config.clone()),
        _ => return Err(USAGE.to_string()),
    };
    for path in [&db_path, &config_path] {
        if path.exists() {
            return Err(format!("{} already exists; this program never overwrites a file", path.display()));
        }
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs() as i64;
    // The newest decision: two minutes old, or two hours with --stale.
    let newest = now - if stale { 2 * HOUR } else { 2 * MIN };

    // The database is written in a transaction, so a failure leaves a file no GUI could mistake for a full one.
    let db = testdb::full(&db_path);
    db.execute_batch("BEGIN").map_err(|e| e.to_string())?;
    write_catalog(&db, newest);
    write_rows(&db, now, newest);
    write_running(&db, now, newest, &std::path::absolute(&db_path).map_err(|e| e.to_string())?);
    db.execute_batch("COMMIT").map_err(|e| e.to_string())?;
    drop(db);

    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().ok_or("no parent of the crate")?;
    let static_dir = crates.join("kiln-gui").join("dist");
    let db_abs = std::path::absolute(&db_path).map_err(|e| e.to_string())?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&config_path).map_err(|e| format!("{}: {e}", config_path.display()))?;
    file.write_all(config_text(&db_abs, &static_dir).as_bytes()).map_err(|e| e.to_string())?;
    Ok((db_abs, config_path))
}

fn main() -> ExitCode {
    match run() {
        Ok((db, config)) => {
            println!("wrote {}\nwrote {}", db.display(), config.display());
            println!("run: kiln-gui --config {}", config.display());
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("make_fixture: {message}");
            ExitCode::FAILURE
        }
    }
}
