//! How much each container has asked of the provider, persisted so a restart does not forget.
//!
//! Hourly counts reset on the hour and daily counts at 00:00 UTC. A work item's counts are the sum over its containers.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kiln_core::sandbox::Caller;
use serde::{Deserialize, Serialize};

const HOUR: i64 = 3600;
const DAY: i64 = 86_400;

/// The counts the policy judges, for one container or one work item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Counts {
    pub requests_hour: u64,
    pub tokens_day: u64,
}

/// The usage the policy reads: the container's, and its work item's when it has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct UsageInput {
    pub container: Counts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_item: Option<Counts>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    work_item: Option<String>,
    /// Start (unix seconds) of the hour `requests_hour` counts in.
    hour: i64,
    requests_hour: u64,
    /// Start (unix seconds) of the UTC day `tokens_day` counts in.
    day: i64,
    tokens_day: u64,
}

impl Entry {
    fn counts_at(&self, now: i64) -> Counts {
        Counts {
            requests_hour: if self.hour == hour_of(now) { self.requests_hour } else { 0 },
            tokens_day: if self.day == day_of(now) { self.tokens_day } else { 0 },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    containers: BTreeMap<String, Entry>,
    /// Tokens each work item has spent over its whole life. Kept apart from `containers`, which are pruned when idle.
    /// A file written before this existed has none.
    #[serde(default)]
    work_items: BTreeMap<String, u64>,
}

/// What the lock guards and the file holds.
#[derive(Default)]
struct State {
    containers: BTreeMap<String, Entry>,
    work_items: BTreeMap<String, u64>,
}

fn hour_of(now: i64) -> i64 {
    now.div_euclid(HOUR) * HOUR
}

fn day_of(now: i64) -> i64 {
    now.div_euclid(DAY) * DAY
}

pub(crate) struct Usage {
    path: PathBuf,
    state: Mutex<State>,
}

impl Usage {
    /// Reads the file, or starts empty when there is none. A file that cannot be read or understood is an error:
    /// the proxy refuses to start rather than count from zero.
    pub fn open(path: &Path, now: i64) -> Result<Usage, String> {
        let mut state = match fs::read(path) {
            Ok(bytes) => {
                let file = serde_json::from_slice::<File>(&bytes).map_err(|e| format!("usage file {} is not understood: {e}", path.display()))?;
                State { containers: file.containers, work_items: file.work_items }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(format!("usage file {} is unreadable: {e}", path.display())),
        };
        // A container with nothing counted in the current hour or day has nothing worth keeping.
        // The work items' totals are kept whatever the containers' state: the cap counts a work item's whole life.
        state.containers.retain(|_, e| e.counts_at(now) != Counts::default());
        Ok(Usage { path: path.to_path_buf(), state: Mutex::new(state) })
    }

    pub fn add(&self, caller: &Caller, container: &str, requests: u64, tokens: u64, now: i64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        // A request that spent nothing makes no entry: the totals are kept for good, so none is made for nothing.
        if let Some(work_item) = caller.work_item.as_ref().filter(|_| tokens > 0) {
            let total = state.work_items.entry(work_item.clone()).or_default();
            *total = total.saturating_add(tokens);
        }
        let e = state.containers.entry(container.to_string()).or_default();
        e.work_item = caller.work_item.clone();
        if e.hour != hour_of(now) {
            e.hour = hour_of(now);
            e.requests_hour = 0;
        }
        if e.day != day_of(now) {
            e.day = day_of(now);
            e.tokens_day = 0;
        }
        e.requests_hour = e.requests_hour.saturating_add(requests);
        e.tokens_day = e.tokens_day.saturating_add(tokens);
        if let Err(e) = self.persist(&state) {
            // The counts stay right in memory; the next change writes them again.
            eprintln!("kiln proxy: could not save usage: {e}");
        }
    }

    /// Every token the work item's containers have spent, for its whole life: never reset by the hour or the day.
    pub fn work_item_total(&self, work_item: &str) -> u64 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).work_items.get(work_item).copied().unwrap_or(0)
    }

    pub fn snapshot(&self, caller: &Caller, container: &str, now: i64) -> UsageInput {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entries = &state.containers;
        let container_counts = entries.get(container).map(|e| e.counts_at(now)).unwrap_or_default();
        let work_item = caller.work_item.as_deref().map(|wi| {
            entries.values().filter(|e| e.work_item.as_deref() == Some(wi)).map(|e| e.counts_at(now)).fold(Counts::default(), |sum, c| Counts {
                requests_hour: sum.requests_hour.saturating_add(c.requests_hour),
                tokens_day: sum.tokens_day.saturating_add(c.tokens_day),
            })
        });
        UsageInput { container: container_counts, work_item }
    }

    /// Temp file in the same directory, then rename: a reader sees the old file or the new one, never half of one.
    fn persist(&self, state: &State) -> Result<(), String> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let body = serde_json::to_vec(&FileRef { containers: &state.containers, work_items: &state.work_items }).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?; // created 0600
        tmp.write_all(&body).map_err(|e| e.to_string())?;
        tmp.as_file().sync_all().map_err(|e| e.to_string())?;
        tmp.persist(&self.path).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[derive(Serialize)]
struct FileRef<'a> {
    containers: &'a BTreeMap<String, Entry>,
    work_items: &'a BTreeMap<String, u64>,
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    // 2026-12-21 10:30:00 UTC
    const NOW: i64 = 1_797_849_000;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn counts_survive_reopening_the_file() {
        let d = dir();
        let path = d.path().join("usage.json");
        let caller = Caller::gate("WI-12", "red");
        let usage = Usage::open(&path, NOW).unwrap();
        usage.add(&caller, "kiln-gate-x", 3, 700, NOW);
        drop(usage);

        assert_eq!(fs_mode(&path), 0o600);
        let reopened = Usage::open(&path, NOW + 5).unwrap();
        let snap = reopened.snapshot(&caller, "kiln-gate-x", NOW + 5);
        assert_eq!(snap.container, Counts { requests_hour: 3, tokens_day: 700 });
        assert_eq!(snap.work_item, Some(Counts { requests_hour: 3, tokens_day: 700 }));
        // Only the file is left: no temp files.
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_corrupt_or_unknown_file_is_an_error() {
        let d = dir();
        let path = d.path().join("usage.json");
        fs::write(&path, "not json").unwrap();
        assert!(Usage::open(&path, NOW).is_err());
        fs::write(&path, r#"{"containers":{},"extra":1}"#).unwrap();
        assert!(Usage::open(&path, NOW).is_err());
    }

    #[test]
    fn hourly_counts_reset_on_the_hour_and_daily_at_midnight_utc() {
        let d = dir();
        let usage = Usage::open(&d.path().join("usage.json"), NOW).unwrap();
        let caller = Caller::gate("WI-12", "red");
        usage.add(&caller, "kiln-gate-x", 2, 100, NOW);

        let same_hour = usage.snapshot(&caller, "kiln-gate-x", hour_of(NOW) + HOUR - 1);
        assert_eq!(same_hour.container, Counts { requests_hour: 2, tokens_day: 100 });

        let next_hour = usage.snapshot(&caller, "kiln-gate-x", hour_of(NOW) + HOUR);
        assert_eq!(next_hour.container, Counts { requests_hour: 0, tokens_day: 100 });

        let before_midnight = day_of(NOW) + DAY - 1;
        assert_eq!(usage.snapshot(&caller, "kiln-gate-x", before_midnight).container.tokens_day, 100);
        let midnight = usage.snapshot(&caller, "kiln-gate-x", day_of(NOW) + DAY);
        assert_eq!(midnight.container, Counts::default());

        // Adding after a reset starts from zero, not from the stale count.
        usage.add(&caller, "kiln-gate-x", 1, 5, day_of(NOW) + DAY + 10);
        let after = usage.snapshot(&caller, "kiln-gate-x", day_of(NOW) + DAY + 10);
        assert_eq!(after.container, Counts { requests_hour: 1, tokens_day: 5 });
    }

    #[test]
    fn a_work_item_sums_its_containers() {
        let d = dir();
        let usage = Usage::open(&d.path().join("usage.json"), NOW).unwrap();
        let red = Caller::gate("WI-12", "red");
        let green = Caller::gate("WI-12", "green");
        let other = Caller::gate("WI-13", "red");
        usage.add(&red, "kiln-gate-a", 1, 10, NOW);
        usage.add(&green, "kiln-gate-b", 2, 20, NOW);
        usage.add(&other, "kiln-gate-c", 4, 40, NOW);

        let snap = usage.snapshot(&red, "kiln-gate-a", NOW);
        assert_eq!(snap.container, Counts { requests_hour: 1, tokens_day: 10 });
        assert_eq!(snap.work_item, Some(Counts { requests_hour: 3, tokens_day: 30 }));

        let none = Caller::station(None, "ideate");
        assert_eq!(usage.snapshot(&none, "kiln-station-z", NOW).work_item, None);
    }

    #[test]
    fn a_work_items_total_is_never_reset_by_the_hour_or_the_day() {
        let d = dir();
        let usage = Usage::open(&d.path().join("usage.json"), NOW).unwrap();
        let caller = Caller::gate("WI-12", "red");
        usage.add(&caller, "kiln-gate-a", 1, 100, NOW);
        usage.add(&caller, "kiln-gate-a", 1, 50, day_of(NOW) + DAY + 10);
        usage.add(&Caller::gate("WI-12", "green"), "kiln-gate-b", 1, 7, day_of(NOW) + 3 * DAY);
        usage.add(&Caller::gate("WI-13", "red"), "kiln-gate-c", 1, 1000, NOW);
        assert_eq!(usage.work_item_total("WI-12"), 157);
        assert_eq!(usage.work_item_total("WI-13"), 1000);
        assert_eq!(usage.work_item_total("WI-99"), 0);
    }

    #[test]
    fn totals_survive_reopening_and_the_pruning_of_idle_containers() {
        let d = dir();
        let path = d.path().join("usage.json");
        let usage = Usage::open(&path, NOW).unwrap();
        usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-a", 1, 100, NOW);
        drop(usage);
        // Two days on, the container has nothing in the current hour or day and is pruned; the work item's total stays.
        let later = NOW + 2 * DAY;
        let reopened = Usage::open(&path, later).unwrap();
        assert_eq!(reopened.snapshot(&Caller::gate("WI-12", "red"), "kiln-gate-a", later).container, Counts::default());
        assert_eq!(reopened.work_item_total("WI-12"), 100);
        reopened.add(&Caller::gate("WI-12", "red"), "kiln-gate-d", 1, 5, later);
        drop(reopened);
        assert_eq!(Usage::open(&path, later + 1).unwrap().work_item_total("WI-12"), 105);
    }

    #[test]
    fn an_old_file_without_the_map_still_loads() {
        let d = dir();
        let path = d.path().join("usage.json");
        fs::write(&path, r#"{"containers":{}}"#).unwrap();
        let usage = Usage::open(&path, NOW).unwrap();
        assert_eq!(usage.work_item_total("WI-12"), 0);
        usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-a", 1, 9, NOW);
        assert_eq!(usage.work_item_total("WI-12"), 9);
    }

    #[test]
    fn a_container_without_a_work_item_adds_to_no_total() {
        let d = dir();
        let path = d.path().join("usage.json");
        let usage = Usage::open(&path, NOW).unwrap();
        usage.add(&Caller::station(None, "ideate"), "kiln-station-z", 1, 500, NOW);
        assert_eq!(usage.work_item_total(""), 0);
        let file: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["work_items"], serde_json::json!({}));
    }

    #[test]
    fn a_request_that_spent_no_tokens_makes_no_total() {
        let d = dir();
        let path = d.path().join("usage.json");
        let usage = Usage::open(&path, NOW).unwrap();
        usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-a", 1, 0, NOW);
        let file: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["work_items"], serde_json::json!({}));
        assert_eq!(usage.work_item_total("WI-12"), 0);
        usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-a", 1, 4, NOW);
        assert_eq!(usage.work_item_total("WI-12"), 4);
    }

    fn fs_mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
}
