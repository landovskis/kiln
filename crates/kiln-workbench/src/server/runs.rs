//! Reads the task runner's runs (`loop_runs` and the tables under it) without writing. A store made before the runs were
//! recorded has none.

use std::collections::HashMap;

use kiln_api::{CheckKind, GateCheck, GuardVerdict, Round, RunEnd, RunSummary, TaskRunView};
use rusqlite::{Connection, Row, params};

use crate::server::reader::{ReadError, Reader, repo_list};

const SUMMARY: &str = "SELECT id, phase, item, at, ended, task, gate, guard, check_kind, phrase, why FROM loop_runs";

fn summary(r: &Row) -> rusqlite::Result<RunSummary> {
    let ended: String = r.get(4)?;
    Ok(RunSummary {
        id: r.get(0)?,
        phase: r.get(1)?,
        item: r.get(2)?,
        at: r.get(3)?,
        end: RunEnd::parse(&ended, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?),
    })
}

fn summaries(db: &Connection, tail: &str, binds: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<Vec<RunSummary>> {
    let mut stmt = db.prepare(&format!("{SUMMARY} {tail}"))?;
    let rows = stmt.query_map(binds, summary)?;
    rows.collect()
}

fn round(n: i64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl Reader {
    /// One issue's (or item's) runs, newest first.
    pub fn runs_of(&self, repos: &[String], item: &str) -> Result<Vec<RunSummary>, ReadError> {
        self.read(|db| summaries(db, "WHERE repo IN (SELECT value FROM json_each(?1)) AND item = ?2 ORDER BY at DESC, id DESC", &[&repo_list(repos), &item]))
    }

    /// The newest run of each item of `repo`.
    pub fn latest_run_per_item(&self, repos: &[String]) -> Result<HashMap<String, RunSummary>, ReadError> {
        self.read(|db| {
            let rows = summaries(db, "WHERE repo IN (SELECT value FROM json_each(?1)) ORDER BY at, id", &[&repo_list(repos)])?;
            Ok(rows.into_iter().map(|r| (r.item.clone(), r)).collect())
        })
    }

    /// The newest run of `phase`'s loop in `repo`, of any item.
    pub fn latest_run_of_phase(&self, repos: &[String], phase: &str) -> Result<Option<RunSummary>, ReadError> {
        self.read(|db| {
            Ok(summaries(db, "WHERE repo IN (SELECT value FROM json_each(?1)) AND phase = ?2 ORDER BY at DESC, id DESC LIMIT 1", &[&repo_list(repos), &phase])?
                .pop())
        })
    }

    /// One run of `repo` by its id.
    pub fn run(&self, repos: &[String], id: i64) -> Result<Option<RunSummary>, ReadError> {
        self.read(|db| Ok(summaries(db, "WHERE repo IN (SELECT value FROM json_each(?1)) AND id = ?2", &[&repo_list(repos), &id])?.pop()))
    }

    /// A run's tasks in order, each with its rounds, checks and verdicts in order.
    pub fn run_tasks(&self, id: i64) -> Result<Vec<TaskRunView>, ReadError> {
        self.read(|db| {
            let mut stmt = db.prepare("SELECT seq, task FROM task_runs WHERE run_id = ?1 ORDER BY seq")?;
            let tasks: Vec<(i64, String)> = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            let mut rounds = db.prepare("SELECT round, outcome, detail FROM task_rounds WHERE run_id = ?1 AND seq = ?2 ORDER BY round")?;
            let mut checks = db.prepare("SELECT gate, round, check_kind, why FROM gate_runs WHERE run_id = ?1 AND seq = ?2 ORDER BY n")?;
            let mut guards = db.prepare("SELECT guard, round, verdict, why FROM guard_runs WHERE run_id = ?1 AND seq = ?2 ORDER BY n")?;
            tasks
                .into_iter()
                .map(|(seq, task)| {
                    Ok(TaskRunView {
                        task,
                        rounds: rounds
                            .query_map(params![id, seq], |r| Ok(Round { round: round(r.get(0)?), outcome: r.get(1)?, detail: r.get(2)? }))?
                            .collect::<rusqlite::Result<_>>()?,
                        checks: checks
                            .query_map(params![id, seq], |r| {
                                let kind: String = r.get(2)?;
                                Ok(GateCheck { gate: r.get(0)?, round: round(r.get(1)?), check: CheckKind::parse(&kind), why: r.get(3)? })
                            })?
                            .collect::<rusqlite::Result<_>>()?,
                        guards: guards
                            .query_map(params![id, seq], |r| {
                                Ok(GuardVerdict { guard: r.get(0)?, round: round(r.get(1)?), verdict: r.get(2)?, why: r.get(3)? })
                            })?
                            .collect::<rusqlite::Result<_>>()?,
                    })
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testdb::{self, FINISHED, TempDir};

    fn blocked() -> testdb::End<'static> {
        ("blocked", Some("wait"), Some("deployed"), None, Some("running"), None, Some("CI pending"))
    }

    #[test]
    fn runs_read_back_newest_first_and_by_item_and_phase() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        let a = testdb::loop_run(&db, "o/r", "deploy", "CLM-1", 100, FINISHED);
        let b = testdb::loop_run(&db, "o/r", "deploy", "CLM-1", 200, blocked());
        let c = testdb::loop_run(&db, "o/r", "build", "CLM-2", 150, FINISHED);
        testdb::loop_run(&db, "other/repo", "deploy", "CLM-1", 300, FINISHED);
        let reader = Reader::open(&dir.db());
        let ids: Vec<_> = reader.runs_of(&["o/r".to_string()], "CLM-1").unwrap().iter().map(|r| r.id).collect();
        assert_eq!(ids, [b, a]);
        let latest = reader.latest_run_per_item(&["o/r".to_string()]).unwrap();
        assert_eq!((latest["CLM-1"].id, latest["CLM-2"].id, latest.len()), (b, c, 2));
        assert_eq!(
            latest["CLM-1"].end,
            RunEnd::Blocked { task: "wait".into(), gate: "deployed".into(), check: CheckKind::Running, why: Some("CI pending".into()) }
        );
        assert_eq!(reader.latest_run_of_phase(&["o/r".to_string()], "deploy").unwrap().map(|r| r.id), Some(b));
        assert_eq!(reader.latest_run_of_phase(&["o/r".to_string()], "merge").unwrap(), None);
        assert_eq!(reader.run(&["o/r".to_string()], c).unwrap().map(|r| r.phase), Some("build".into()));
        assert_eq!(reader.run(&["other/repo".to_string()], c).unwrap(), None, "another repository's id is not found");
    }

    #[test]
    fn a_run_s_tasks_come_with_their_rounds_checks_and_verdicts_in_order() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        let id = testdb::loop_run(&db, "o/r", "build", "CLM-1", 100, FINISHED);
        db.execute_batch(&format!(
            "INSERT INTO task_runs VALUES ({id}, 1, 'review'), ({id}, 0, 'push');
             INSERT INTO task_rounds VALUES ({id}, 1, 2, 'ran', 'second'), ({id}, 1, 1, 'refused', 'paths: x');
             INSERT INTO gate_runs VALUES ({id}, 0, 0, 'pushed', 0, 'passed', NULL), ({id}, 1, 1, 'record', 1, 'weird', 'w'), ({id}, 1, 0, 'record', 0, 'not_passed', 'none');
             INSERT INTO guard_runs VALUES ({id}, 1, 0, 'paths', 1, 'refuse', 'x');"
        ))
        .unwrap();
        let tasks = Reader::open(&dir.db()).run_tasks(id).unwrap();
        assert_eq!(tasks.iter().map(|t| t.task.as_str()).collect::<Vec<_>>(), ["push", "review"]);
        assert!(tasks[0].rounds.is_empty() && tasks[0].guards.is_empty());
        assert_eq!(tasks[0].checks, [GateCheck { gate: "pushed".into(), round: 0, check: CheckKind::Passed, why: None }]);
        assert_eq!(tasks[1].rounds.iter().map(|r| (r.round, r.outcome.as_str())).collect::<Vec<_>>(), [(1, "refused"), (2, "ran")]);
        assert_eq!(tasks[1].checks.iter().map(|c| c.check.clone()).collect::<Vec<_>>(), [CheckKind::NotPassed, CheckKind::Unknown("weird".into())]);
        assert_eq!(tasks[1].guards, [GuardVerdict { guard: "paths".into(), round: 1, verdict: "refuse".into(), why: Some("x".into()) }]);
    }

    #[test]
    fn a_store_without_the_run_tables_or_without_a_file_has_no_runs() {
        let dir = TempDir::new();
        let reader = Reader::open(&dir.db());
        assert!(reader.runs_of(&["o/r".to_string()], "CLM-1").unwrap().is_empty());
        testdb::old(&dir.db());
        assert!(reader.runs_of(&["o/r".to_string()], "CLM-1").unwrap().is_empty());
        assert!(reader.latest_run_per_item(&["o/r".to_string()]).unwrap().is_empty());
        assert_eq!(reader.run(&["o/r".to_string()], 1).unwrap(), None);
        assert!(reader.run_tasks(1).unwrap().is_empty());
    }
}
