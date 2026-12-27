//! The runs of the task runner (`kiln_core::run`): one row per loop run, and below it a row per task reached, per run of
//! a task, per gate check and per guard verdict. Written once, when the run is over; never read back to decide anything.
//! All additive (`CREATE TABLE IF NOT EXISTS`); no foreign keys, as elsewhere in the store: the children carry the
//! loop run's `run_id` and the task's `seq`.

use kiln_core::agent::Verdict;
use kiln_core::run::{Ended, RunRecorder, RunView};
use kiln_core::task::{Check, Ran, Stop};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::store::{Store, StoreError};

/// The most characters of a reason (a gate's, a guard's, a run's) the store keeps.
const WHY_LIMIT: usize = 1000;

pub(crate) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS loop_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo TEXT NOT NULL,
            phase TEXT NOT NULL,
            item TEXT NOT NULL,
            at INTEGER NOT NULL,
            -- finished, blocked, failed, refused or stopped
            ended TEXT NOT NULL,
            task TEXT,
            gate TEXT,
            guard TEXT,
            check_kind TEXT,
            phrase TEXT,
            why TEXT
        );
        CREATE INDEX IF NOT EXISTS loop_runs_item ON loop_runs (repo, item, at);
        CREATE TABLE IF NOT EXISTS task_runs (
            run_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            task TEXT NOT NULL,
            PRIMARY KEY (run_id, seq)
        );
        CREATE TABLE IF NOT EXISTS task_rounds (
            run_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            round INTEGER NOT NULL,
            -- ran, failed, refused or stop
            outcome TEXT NOT NULL,
            detail TEXT NOT NULL,
            PRIMARY KEY (run_id, seq, round)
        );
        CREATE TABLE IF NOT EXISTS gate_runs (
            run_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            n INTEGER NOT NULL,
            gate TEXT NOT NULL,
            round INTEGER NOT NULL,
            -- passed, not_passed, running or hand_back
            check_kind TEXT NOT NULL,
            why TEXT,
            PRIMARY KEY (run_id, seq, n)
        );
        CREATE TABLE IF NOT EXISTS guard_runs (
            run_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            n INTEGER NOT NULL,
            guard TEXT NOT NULL,
            round INTEGER NOT NULL,
            -- allow, refuse or retry
            verdict TEXT NOT NULL,
            why TEXT,
            PRIMARY KEY (run_id, seq, n)
        );",
    )
}

fn cut(s: &str) -> String {
    s.chars().take(WHY_LIMIT).collect()
}

fn check_parts(c: &Check) -> (&'static str, Option<String>) {
    match c {
        Check::Passed => ("passed", None),
        Check::NotPassed(w) => ("not_passed", Some(cut(w))),
        Check::Running(w) => ("running", Some(cut(w))),
        Check::HandBack(w) => ("hand_back", Some(cut(w))),
    }
}

fn stop_text(s: &Stop) -> String {
    cut(&format!("{}: {}", s.phrase, s.detail))
}

fn ran_parts(r: &Ran) -> (&'static str, String) {
    match r {
        Ran::Ran(t) => ("ran", cut(t)),
        Ran::Failed(t) => ("failed", cut(t)),
        Ran::Refused { guard, why } => ("refused", cut(&format!("{guard}: {why}"))),
        Ran::Stop(s) => ("stop", stop_text(s)),
    }
}

fn verdict_parts(v: &Verdict) -> (&'static str, Option<String>) {
    match v {
        Verdict::Allow => ("allow", None),
        Verdict::Refuse(w) => ("refuse", Some(cut(w))),
        Verdict::Retry(w) => ("retry", Some(cut(w))),
    }
}

/// A loop run's end, as its row's columns.
struct EndRow {
    ended: &'static str,
    task: Option<&'static str>,
    gate: Option<&'static str>,
    guard: Option<&'static str>,
    check_kind: Option<&'static str>,
    phrase: Option<&'static str>,
    why: Option<String>,
}

fn end_row(e: &Ended) -> EndRow {
    let none = EndRow { ended: "finished", task: None, gate: None, guard: None, check_kind: None, phrase: None, why: None };
    match e {
        Ended::Finished => none,
        Ended::BlockedAt { task, gate, check } => {
            let (kind, why) = check_parts(check);
            EndRow { ended: "blocked", task: Some(task), gate: Some(gate), check_kind: Some(kind), why, ..none }
        }
        Ended::FailedAt { task, why } => EndRow { ended: "failed", task: Some(task), why: Some(cut(why)), ..none },
        Ended::RefusedAt { task, guard, why } => EndRow { ended: "refused", task: Some(task), guard: Some(guard), why: Some(cut(why)), ..none },
        Ended::Stopped(s) => EndRow { ended: "stopped", phrase: Some(s.phrase), why: Some(cut(&s.detail)), ..none },
    }
}

impl RunRecorder for Store {
    fn record_run(&self, repo: &str, phase: &str, at: i64, run: &RunView) -> Result<(), String> {
        self.record_loop_run(repo, phase, at, run).map(drop).map_err(|e| e.to_string())
    }
}

impl Store {
    /// Records one loop run with its tasks, rounds, checks and verdicts, in one transaction. Returns the run's id.
    pub fn record_loop_run(&self, repo: &str, phase: &str, at: i64, run: &RunView) -> Result<i64, StoreError> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let e = end_row(run.ended);
        tx.execute(
            "INSERT INTO loop_runs (repo, phase, item, at, ended, task, gate, guard, check_kind, phrase, why) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![repo, phase, run.item, at, e.ended, e.task, e.gate, e.guard, e.check_kind, e.phrase, e.why],
        )?;
        let id = tx.last_insert_rowid();
        for (seq, t) in (0i64..).zip(&run.tasks) {
            tx.execute("INSERT INTO task_runs (run_id, seq, task) VALUES (?1, ?2, ?3)", params![id, seq, t.task])?;
            for (round, ran) in (1i64..).zip(t.ran) {
                let (outcome, detail) = ran_parts(ran);
                tx.execute(
                    "INSERT INTO task_rounds (run_id, seq, round, outcome, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, seq, round, outcome, detail],
                )?;
            }
            for (n, c) in (0i64..).zip(&t.checks) {
                let (kind, why) = check_parts(c.check);
                tx.execute(
                    "INSERT INTO gate_runs (run_id, seq, n, gate, round, check_kind, why) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![id, seq, n, c.gate, c.round, kind, why],
                )?;
            }
            for (n, g) in (0i64..).zip(&t.guards) {
                let (verdict, why) = verdict_parts(g.verdict);
                tx.execute(
                    "INSERT INTO guard_runs (run_id, seq, n, guard, round, verdict, why) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![id, seq, n, g.guard, g.round, verdict, why],
                )?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    /// Every loop run, oldest first, as `(id, repo, phase, item, at, ended, task, gate, guard, check_kind, phrase, why)`.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub fn loop_runs(
        &self,
    ) -> Vec<(i64, String, String, String, i64, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> {
        let mut stmt =
            self.db.prepare("SELECT id, repo, phase, item, at, ended, task, gate, guard, check_kind, phrase, why FROM loop_runs ORDER BY id").unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The rows of one child table for a run, each as its columns joined by `|`, in key order.
    #[cfg(test)]
    pub fn run_rows(&self, table: &str, run_id: i64) -> Vec<String> {
        let (cols, order) = match table {
            "task_runs" => ("seq, task", "seq"),
            "task_rounds" => ("seq, round, outcome, detail", "seq, round"),
            "gate_runs" => ("seq, n, gate, round, check_kind, coalesce(why, '-')", "seq, n"),
            "guard_runs" => ("seq, n, guard, round, verdict, coalesce(why, '-')", "seq, n"),
            other => panic!("no table {other}"),
        };
        let sql = format!("SELECT {cols} FROM {table} WHERE run_id = ?1 ORDER BY {order}");
        let mut stmt = self.db.prepare(&sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([run_id], |r| {
            (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<Result<Vec<_>, _>>().map(|vals| {
                vals.into_iter()
                    .map(|v| match v {
                        rusqlite::types::Value::Integer(i) => i.to_string(),
                        rusqlite::types::Value::Text(t) => t,
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::run::{GateView, GuardView, TaskView};

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("kiln.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn a_run_is_stored_with_its_tasks_rounds_checks_and_verdicts() {
        let (_d, store) = open();
        let not = Check::NotPassed("no record".into());
        let ended = Ended::BlockedAt { task: "review", gate: "record at head", check: Check::HandBack("twice".into()) };
        let ran = [Ran::Ran("posted".into()), Ran::Refused { guard: "paths", why: "tests/x.rs".into() }];
        let retry = Verdict::Retry("again".into());
        let view = RunView {
            item: "CLM-9",
            ended: &ended,
            tasks: vec![
                TaskView { task: "push", checks: vec![GateView { gate: "pushed", round: 0, check: &Check::Passed }], ran: &[], guards: vec![] },
                TaskView {
                    task: "review",
                    checks: vec![GateView { gate: "record at head", round: 0, check: &not }, GateView { gate: "record at head", round: 1, check: &not }],
                    ran: &ran,
                    guards: vec![GuardView { guard: "read-only", round: 1, verdict: &Verdict::Allow }, GuardView { guard: "paths", round: 2, verdict: &retry }],
                },
            ],
        };
        let id = store.record_loop_run("o/r", "build", 1_000, &view).unwrap();
        let rows = store.loop_runs();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.0, id);
        assert_eq!((r.1.as_str(), r.2.as_str(), r.3.as_str(), r.4, r.5.as_str()), ("o/r", "build", "CLM-9", 1_000, "blocked"));
        assert_eq!((r.6.as_deref(), r.7.as_deref(), r.8.as_deref()), (Some("review"), Some("record at head"), None));
        assert_eq!((r.9.as_deref(), r.10.as_deref(), r.11.as_deref()), (Some("hand_back"), None, Some("twice")));
        assert_eq!(store.run_rows("task_runs", id), ["0|push", "1|review"]);
        assert_eq!(store.run_rows("task_rounds", id), ["1|1|ran|posted", "1|2|refused|paths: tests/x.rs"]);
        assert_eq!(
            store.run_rows("gate_runs", id),
            ["0|0|pushed|0|passed|-", "1|0|record at head|0|not_passed|no record", "1|1|record at head|1|not_passed|no record"]
        );
        assert_eq!(store.run_rows("guard_runs", id), ["1|0|read-only|1|allow|-", "1|1|paths|2|retry|again"]);
    }

    #[test]
    fn a_run_saved_through_the_recorder_reads_back() {
        let (_d, store) = open();
        let recorder: &dyn RunRecorder = &store;
        recorder.record_run("o/r", "deploy", 5, &RunView { item: "CLM-1", ended: &Ended::Finished, tasks: vec![] }).unwrap();
        let got: Vec<_> = store.loop_runs().into_iter().map(|r| (r.1, r.2, r.3, r.4, r.5)).collect();
        assert_eq!(got, [("o/r".to_string(), "deploy".to_string(), "CLM-1".to_string(), 5, "finished".to_string())]);
    }

    #[test]
    fn each_end_has_its_columns() {
        let (_d, store) = open();
        let ends = [
            Ended::Finished,
            Ended::FailedAt { task: "push", why: "refused".into() },
            Ended::RefusedAt { task: "implement", guard: "no test change", why: "tests/a.rs".into() },
            Ended::Stopped(Stop { phrase: "Claude limit reached", detail: "429".into() }),
            Ended::BlockedAt { task: "wait", gate: "ci", check: Check::Running("pending".into()) },
        ];
        for e in &ends {
            store.record_loop_run("o/r", "deploy", 5, &RunView { item: "CLM-1", ended: e, tasks: vec![] }).unwrap();
        }
        let got: Vec<_> = store.loop_runs().into_iter().map(|r| (r.5, r.6, r.7, r.8, r.9, r.10, r.11)).collect();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            got,
            [
                ("finished".into(), None, None, None, None, None, None),
                ("failed".into(), s("push"), None, None, None, None, s("refused")),
                ("refused".into(), s("implement"), None, s("no test change"), None, None, s("tests/a.rs")),
                ("stopped".into(), None, None, None, None, s("Claude limit reached"), s("429")),
                ("blocked".into(), s("wait"), s("ci"), None, s("running"), None, s("pending")),
            ]
        );
    }

    #[test]
    fn long_reasons_are_cut() {
        let (_d, store) = open();
        let long = "x".repeat(WHY_LIMIT + 50);
        let ended = Ended::FailedAt { task: "t", why: long.clone() };
        let ran = [Ran::Failed(long)];
        let view = RunView { item: "CLM-1", ended: &ended, tasks: vec![TaskView { task: "t", checks: vec![], ran: &ran, guards: vec![] }] };
        let id = store.record_loop_run("o/r", "deploy", 5, &view).unwrap();
        assert_eq!(store.loop_runs()[0].11.as_ref().unwrap().chars().count(), WHY_LIMIT);
        assert_eq!(store.run_rows("task_rounds", id)[0].len(), "0|1|failed|".len() + WHY_LIMIT);
    }

    #[test]
    fn an_older_database_gains_the_tables_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiln.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE deploy_actions (repo TEXT NOT NULL, identifier TEXT NOT NULL, merge_sha TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL, at INTEGER NOT NULL);
                 INSERT INTO deploy_actions VALUES ('o/r', 'CLM-1', 'abc', 'finished', 'done', 1);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.deploy_actions().len(), 1);
        assert!(store.loop_runs().is_empty());
    }
}
