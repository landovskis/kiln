//! The monthly figures `kiln-runtime metrics` computed (`metrics_months`), kept for the workbench's overview, which never
//! reaches the tracker.

use kiln_api::MetricsRow;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::store::{Store, StoreError};

pub(crate) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(kiln_api::store::METRICS)
}

impl Store {
    /// Makes the repository's rows exactly `rows`, computed at `now` (seconds since the Unix epoch): a month that is no
    /// longer in the figures is removed, so a run over the whole history leaves nothing of an older one behind.
    pub fn replace_metrics_months(&mut self, repo: &str, rows: &[MetricsRow], now: i64) -> Result<(), StoreError> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM metrics_months WHERE repo = ?1", [repo])?;
        for row in rows {
            let json = serde_json::to_string(row).map_err(|e| StoreError(format!("the figures of {} cannot be stored: {e}", row.month)))?;
            tx.execute("INSERT INTO metrics_months (repo, month, json, computed_at) VALUES (?1, ?2, ?3, ?4)", params![repo, row.month, json, now])?;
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
            human_wait_share: 0.5,
            change_failure_rate: Some(0.0),
            batches: 0,
            failed_batches: 0,
            built_line: 2,
            past_work: 1,
            hand_backs: 0,
            hand_back_reasons: vec![],
            left_out: 0,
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
}
