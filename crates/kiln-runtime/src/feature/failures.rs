//! How many steps in a row have failed on a feature item, so that one that keeps failing is handed back. The count is kept in
//! Kiln's database and not in the tracker, since the tracker may be what fails: a restart does not forget it, and nothing is
//! posted for it.

use crate::store::Store;

/// The failed steps in a row, of any kind, after which an item is handed back.
pub(crate) const MAX_FAILED_STEPS: u32 = 3;

/// The failed steps of one item since a person last put it where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedSteps {
    pub count: u32,
    /// [`counted_from`] of the item when they failed: a count of an earlier stay is not this one's.
    ///
    /// [`counted_from`]: crate::feature::rules::counted_from
    pub since: Option<i64>,
    /// Why the newest one failed, as a hand-back may show it.
    pub cause: String,
}

impl FailedSteps {
    /// The count after one more failure, of an item whose stay began at `since`; one of another stay starts at 1.
    pub(crate) fn after(before: Option<FailedSteps>, since: Option<i64>, cause: String) -> FailedSteps {
        let earlier = before.filter(|b| b.since == since).map_or(0, |b| b.count);
        FailedSteps { count: earlier.saturating_add(1), since, cause }
    }

    /// Whether the item is to be handed back.
    pub(crate) fn too_many(&self) -> bool {
        self.count >= MAX_FAILED_STEPS
    }
}

/// Where the counts are kept: the [`Store`], or a fake in the tests. An error is a count that is not known.
pub(crate) trait FailureLog {
    fn failed_steps(&self, item: &str) -> Result<Option<FailedSteps>, String>;
    fn set_failed_steps(&self, item: &str, failed: &FailedSteps) -> Result<(), String>;
    fn clear_failed_steps(&self, item: &str) -> Result<(), String>;
}

impl FailureLog for Store {
    fn failed_steps(&self, item: &str) -> Result<Option<FailedSteps>, String> {
        self.feature_failures(item).map_err(|e| e.to_string())
    }
    fn set_failed_steps(&self, item: &str, failed: &FailedSteps) -> Result<(), String> {
        self.set_feature_failures(item, failed).map_err(|e| e.to_string())
    }
    fn clear_failed_steps(&self, item: &str) -> Result<(), String> {
        self.clear_feature_failures(item).map_err(|e| e.to_string())
    }
}

/// Stands in for the log in a dry run, which neither reads nor writes it, and in the tests.
#[derive(Default)]
pub(crate) struct InMemory {
    pub items: std::cell::RefCell<std::collections::BTreeMap<String, FailedSteps>>,
    /// The log cannot be read or written.
    pub broken: std::cell::Cell<bool>,
    /// The log can be read and not written.
    pub read_only: std::cell::Cell<bool>,
}

impl InMemory {
    fn writable(&self) -> Result<(), String> {
        self.usable()?;
        if self.read_only.get() { Err("the database is read-only".to_string()) } else { Ok(()) }
    }
    fn usable(&self) -> Result<(), String> {
        if self.broken.get() { Err("the database is locked".to_string()) } else { Ok(()) }
    }
}

impl FailureLog for InMemory {
    fn failed_steps(&self, item: &str) -> Result<Option<FailedSteps>, String> {
        self.usable()?;
        Ok(self.items.borrow().get(item).cloned())
    }
    fn set_failed_steps(&self, item: &str, failed: &FailedSteps) -> Result<(), String> {
        self.writable()?;
        self.items.borrow_mut().insert(item.to_string(), failed.clone());
        Ok(())
    }
    fn clear_failed_steps(&self, item: &str) -> Result<(), String> {
        self.writable()?;
        self.items.borrow_mut().remove(item);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(count: u32, since: Option<i64>) -> FailedSteps {
        FailedSteps { count, since, cause: "why".into() }
    }

    #[test]
    fn failures_of_one_stay_add_up_and_those_of_an_earlier_one_do_not() {
        let next = |before| FailedSteps::after(before, Some(5), "why".into());
        assert_eq!(next(None), failed(1, Some(5)));
        assert_eq!(next(Some(failed(2, Some(5)))), failed(3, Some(5)));
        assert_eq!(next(Some(failed(2, Some(4)))), failed(1, Some(5)));
        assert_eq!(next(Some(failed(2, None))), failed(1, Some(5)));
        assert_eq!(FailedSteps::after(Some(failed(2, None)), None, "why".into()), failed(3, None));
        assert_eq!(FailedSteps::after(Some(failed(1, None)), None, "new".into()).cause, "new", "the newest cause is kept");
    }

    #[test]
    fn the_third_failure_in_a_row_is_too_many() {
        assert_eq!([1, 2, 3, 4].map(|n| failed(n, None).too_many()), [false, false, true, true]);
    }

    #[test]
    fn the_count_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiln.db");
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.failed_steps("CLM-1"), Ok(None));
            store.set_failed_steps("CLM-1", &failed(1, None)).unwrap();
            store.set_failed_steps("CLM-1", &failed(2, Some(7))).unwrap();
            store.set_failed_steps("CLM-2", &failed(1, None)).unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.failed_steps("CLM-1"), Ok(Some(failed(2, Some(7)))));
        store.clear_failed_steps("CLM-1").unwrap();
        assert_eq!(store.failed_steps("CLM-1"), Ok(None));
        assert_eq!(store.failed_steps("CLM-2"), Ok(Some(failed(1, None))));
    }
}
