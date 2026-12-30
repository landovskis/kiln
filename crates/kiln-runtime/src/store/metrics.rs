//! The monthly figures `kiln-runtime metrics` computed (`metrics_months`), kept for the workbench's overview, which never
//! reaches the tracker.

use kiln_api::MetricsRow;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::store::{Store, StoreError};

pub(crate) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(kiln_api::store::METRICS)?;
    // A database made before the feature figure has the table without the column.
    if db.query_row(kiln_api::store::METRICS_FEATURE_COLUMN_PRESENT, [], |r| r.get::<_, i64>(0))? == 0 {
        db.execute(kiln_api::store::METRICS_ADD_FEATURE_COLUMN, [])?;
    }
    Ok(())
}

impl Store {
    /// Makes the repository's rows exactly `rows`, computed at `now` (seconds since the Unix epoch): a month that is no
    /// longer in the figures is removed, so a run over the whole history leaves nothing of an older one behind.
    pub fn replace_metrics_months(&mut self, repo: &str, rows: &[MetricsRow], now: i64) -> Result<(), StoreError> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM metrics_months WHERE repo = ?1", [repo])?;
        for row in rows {
            let json = serde_json::to_string(row).map_err(|e| StoreError(format!("the figures of {} cannot be stored: {e}", row.month)))?;
            tx.execute(
                "INSERT INTO metrics_months (repo, month, json, computed_at, feature_lead_median_s) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![repo, row.month, json, now, row.feature_lead_median_s],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(month: &str, requests: u32) -> MetricsRow {
        MetricsRow {
            month: month.into(),
            requests,
            lead_median_s: 1,
            lead_p90_s: 2,
            features: 0,
            feature_lead_median_s: 0,
            human_wait_share: 0.5,
            change_failure_rate: Some(0.0),
            batches: 0,
            failed_batches: 0,
            built_line: 2,
            past_work: 1,
            hand_backs: 0,
            hand_back_reasons: vec![],
            left_out: 0,
            explore: Default::default(),
        }
    }

    #[test]
    fn replacing_the_months_keeps_only_the_new_ones_of_that_repository() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.replace_metrics_months("o/r", &[row("2026-11", 1), row("2026-12", 2)], 100).unwrap();
        store.replace_metrics_months("o/other", &[row("2026-12", 9)], 100).unwrap();
        store.replace_metrics_months("o/r", &[row("2026-12", 3)], 200).unwrap();
        let mut stmt = store.db.prepare("SELECT repo, month, json, computed_at FROM metrics_months ORDER BY repo, month").unwrap();
        let got: Vec<(String, String, MetricsRow, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap(), r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            got,
            [("o/other".to_string(), "2026-12".to_string(), row("2026-12", 9), 100), ("o/r".to_string(), "2026-12".to_string(), row("2026-12", 3), 200)]
        );
    }

    #[test]
    fn an_old_database_gains_the_column_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE metrics_months (repo TEXT NOT NULL, month TEXT NOT NULL, json TEXT NOT NULL, computed_at INTEGER NOT NULL, PRIMARY KEY (repo, month));
             INSERT INTO metrics_months VALUES ('o/r', '2026-11', '{}', 7);",
        )
        .unwrap();
        drop(old);
        let store = Store::open(&path).unwrap();
        let kept = |s: &Store| -> (String, i64, i64) {
            s.db.query_row("SELECT json, computed_at, feature_lead_median_s FROM metrics_months WHERE month = '2026-11'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
        };
        assert_eq!(kept(&store), ("{}".to_string(), 7, 0));
        // Opening it again does not add the column twice.
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(kept(&store), ("{}".to_string(), 7, 0));
        let mut r = row("2026-12", 1);
        r.feature_lead_median_s = 90;
        store.replace_metrics_months("o/r", &[r], 9).unwrap();
        let got: i64 = store.db.query_row("SELECT feature_lead_median_s FROM metrics_months", [], |r| r.get(0)).unwrap();
        assert_eq!(got, 90);
    }
}
