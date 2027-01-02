//! Polled data: the last good value, the notice when a poll fails, and when to poll.
//!
//! DOM-free: the browser glue (`browser.rs`) owns the timer and `fetch`; what to do with a result
//! and when a tick should fetch live here, so tests drive them with fakes.

use serde::de::DeserializeOwned;

use crate::ui::shared::api::ApiFailure;
use crate::ui::shared::ports::Visibility;
use crate::ui::shared::time;

/// Seconds between polls while the page is visible.
pub const POLL_SECS: u32 = 5;

/// Seconds after which the browser gives up on one `fetch` (the abort counts as unreachable).
pub const FETCH_TIMEOUT_SECS: u32 = 10;

/// Seconds after which a fetch that has not settled is abandoned by the next tick or return to the page.
pub const FETCH_ABANDON_SECS: i64 = 15;

/// Seconds after the last good poll when the page counts as stale, whatever the server said.
pub const POLL_STALE_SECS: i64 = 60;

/// What the person is told when a poll fails.
pub const UNREACHABLE: &str = "Could not reach the line's store.";

/// The latest good data of one endpoint and whether the newest poll failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Feed<T> {
    data: Option<T>,
    /// When `data` was fetched (Unix seconds).
    fetched_at: Option<i64>,
    /// Why the newest poll failed, `None` after a good one.
    failure: Option<ApiFailure>,
    /// Whether `fetched_at` is older than `POLL_STALE_SECS` as of the latest `age`.
    aged: bool,
}

impl<T> Default for Feed<T> {
    fn default() -> Self {
        Feed { data: None, fetched_at: None, failure: None, aged: false }
    }
}

impl<T: DeserializeOwned> Feed<T> {
    /// Takes the result of a poll made at `now`: a good body replaces the data and clears the
    /// notice; a failure (including a body that is not the expected JSON) keeps the last data.
    pub fn apply(&mut self, body: Result<String, ApiFailure>, now: i64) {
        match body.and_then(|text| serde_json::from_str::<T>(&text).map_err(|_| ApiFailure::Malformed)) {
            Ok(data) => *self = Feed { data: Some(data), fetched_at: Some(now), failure: None, aged: false },
            Err(failure) => self.failure = Some(failure),
        }
    }
}

impl<T> Feed<T> {
    /// Browser time of the latest successful poll, for relative times in that snapshot.
    pub fn fetched_at(&self) -> Option<i64> {
        self.fetched_at
    }

    pub fn data(&self) -> Option<&T> {
        self.data.as_ref()
    }

    /// Whether the data was fetched more than `POLL_STALE_SECS` before `now`. Nothing loaded is never aged.
    pub fn is_aged_at(&self, now: i64) -> bool {
        self.fetched_at.is_some_and(|at| now - at > POLL_STALE_SECS)
    }

    /// Takes `now` from the clock: remembers whether the data has aged.
    pub fn age(&mut self, now: i64) {
        self.aged = self.is_aged_at(now);
    }

    /// True when the data is older than `POLL_STALE_SECS` as of the latest `age`: the page is stale
    /// whatever the server said.
    pub fn aged(&self) -> bool {
        self.aged
    }

    /// True when the newest poll got a 404 (the thing asked for does not exist).
    pub fn not_found(&self) -> bool {
        self.failure == Some(ApiFailure::Status(404))
    }

    /// The notice for the newest failed poll, `None` after a good one.
    pub fn notice(&self) -> Option<String> {
        self.failure.as_ref()?;
        Some(match self.fetched_at {
            Some(at) => format!("{UNREACHABLE} Showing the last data from {}.", time::date_hhmm(at)),
            None => format!("{UNREACHABLE} Nothing has loaded yet."),
        })
    }
}

/// A started fetch. Its result counts only while it is still the one the schedule is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket(u64);

#[derive(Debug)]
struct Running {
    ticket: Ticket,
    /// When it started (Unix seconds).
    since: i64,
}

/// Decides when a tick or a return to the page fetches.
#[derive(Debug, Default)]
pub struct Schedule {
    generation: u64,
    running: Option<Running>,
}

impl Schedule {
    /// A timer tick at `now`: a ticket when a fetch should start now (page visible, none still
    /// running, or the running one older than `FETCH_ABANDON_SECS`, which is abandoned).
    pub fn on_tick(&mut self, page: &impl Visibility, now: i64) -> Option<Ticket> {
        self.start_if(page.is_visible(), now)
    }

    /// The page became visible again: fetch at once rather than wait for the next tick.
    pub fn on_visible(&mut self, page: &impl Visibility, now: i64) -> Option<Ticket> {
        self.start_if(page.is_visible(), now)
    }

    /// Something was changed at `now`: fetch at once, visible or not. A fetch already running may have been answered
    /// before the change, so it is abandoned.
    pub fn refresh(&mut self, now: i64) -> Ticket {
        self.start(now)
    }

    /// The fetch of `ticket` has finished, either way. True when its result is still wanted; false
    /// when it was abandoned (a newer fetch started), in which case nothing changes.
    pub fn finished(&mut self, ticket: Ticket) -> bool {
        if self.running.as_ref().is_some_and(|r| r.ticket == ticket) {
            self.running = None;
            return true;
        }
        false
    }

    fn start_if(&mut self, visible: bool, now: i64) -> Option<Ticket> {
        if !visible || self.running.as_ref().is_some_and(|r| now - r.since <= FETCH_ABANDON_SECS) {
            return None;
        }
        Some(self.start(now))
    }

    fn start(&mut self, now: i64) -> Ticket {
        self.generation += 1;
        let ticket = Ticket(self.generation);
        self.running = Some(Running { ticket, since: now });
        ticket
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::shared::ports::Clock;
    use crate::ui::shared::testing::{FakeClock, FakePage};

    #[derive(Debug, Clone, PartialEq, serde::Deserialize)]
    struct Sample {
        n: u32,
    }

    #[test]
    fn a_good_body_replaces_the_data() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Ok("{\"n\":1}".into()), 100);
        feed.apply(Ok("{\"n\":2}".into()), 105);
        assert_eq!(feed.data(), Some(&Sample { n: 2 }));
        assert_eq!(feed.notice(), None);
    }

    #[test]
    fn a_failed_poll_keeps_the_last_data_and_shows_a_notice() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Ok("{\"n\":1}".into()), 1_709_214_720);
        for failure in [ApiFailure::Unreachable, ApiFailure::Busy, ApiFailure::Status(500), ApiFailure::Malformed] {
            feed.apply(Err(failure), 1_709_214_800);
            assert_eq!(feed.data(), Some(&Sample { n: 1 }));
            assert_eq!(feed.notice().as_deref(), Some("Could not reach the line's store. Showing the last data from 2024-02-29 13:52."));
        }
    }

    #[test]
    fn a_good_poll_after_a_failure_clears_the_notice() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Ok("{\"n\":1}".into()), 100);
        feed.apply(Err(ApiFailure::Busy), 105);
        feed.apply(Ok("{\"n\":3}".into()), 110);
        assert_eq!(feed.notice(), None);
        assert_eq!(feed.data(), Some(&Sample { n: 3 }));
    }

    #[test]
    fn a_body_that_is_not_the_expected_json_counts_as_a_failure_and_keeps_the_data() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Ok("{\"n\":1}".into()), 100);
        feed.apply(Ok("<html>".into()), 105);
        assert_eq!(feed.data(), Some(&Sample { n: 1 }));
        assert!(feed.notice().is_some());
    }

    #[test]
    fn a_failure_before_any_data_says_nothing_has_loaded() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Err(ApiFailure::Unreachable), 100);
        assert_eq!(feed.data(), None);
        assert_eq!(feed.notice().as_deref(), Some("Could not reach the line's store. Nothing has loaded yet."));
    }

    #[test]
    fn a_404_is_remembered_until_a_good_poll() {
        let mut feed = Feed::<Sample>::default();
        assert!(!feed.not_found());
        feed.apply(Err(ApiFailure::Status(404)), 100);
        assert!(feed.not_found());
        feed.apply(Err(ApiFailure::Status(500)), 105);
        assert!(!feed.not_found());
        feed.apply(Err(ApiFailure::Status(404)), 110);
        feed.apply(Ok("{\"n\":1}".into()), 115);
        assert!(!feed.not_found());
    }

    #[test]
    fn a_tick_fetches_only_while_the_page_is_visible() {
        let mut schedule = Schedule::default();
        assert!(schedule.on_tick(&FakePage(false), 100).is_none());
        assert!(schedule.on_tick(&FakePage(true), 100).is_some());
    }

    #[test]
    fn a_tick_does_not_start_a_second_fetch_while_one_runs() {
        let mut schedule = Schedule::default();
        let first = schedule.on_tick(&FakePage(true), 100).unwrap();
        assert!(schedule.on_tick(&FakePage(true), 105).is_none());
        assert!(schedule.finished(first));
        assert!(schedule.on_tick(&FakePage(true), 110).is_some());
    }

    #[test]
    fn coming_back_to_the_page_fetches_at_once_unless_still_hidden_or_busy() {
        let mut schedule = Schedule::default();
        assert!(schedule.on_visible(&FakePage(false), 100).is_none());
        assert!(schedule.on_visible(&FakePage(true), 100).is_some());
        assert!(schedule.on_visible(&FakePage(true), 101).is_none());
    }

    #[test]
    fn a_fetch_that_never_settles_does_not_block_polling_for_good() {
        let mut schedule = Schedule::default();
        let stuck = schedule.on_tick(&FakePage(true), 100).unwrap();
        // Still within the allowed time: no second fetch.
        assert!(schedule.on_tick(&FakePage(true), 100 + FETCH_ABANDON_SECS).is_none());
        // Older than that: the next tick abandons it and starts a new one.
        let next = schedule.on_tick(&FakePage(true), 100 + FETCH_ABANDON_SECS + 1).expect("a new fetch");
        assert_ne!(next, stuck);
        // Only one fetch counts as running now.
        assert!(schedule.on_tick(&FakePage(true), 100 + FETCH_ABANDON_SECS + 2).is_none());
    }

    #[test]
    fn the_late_result_of_an_abandoned_fetch_is_ignored() {
        let mut schedule = Schedule::default();
        let stuck = schedule.on_tick(&FakePage(true), 100).unwrap();
        let next = schedule.on_tick(&FakePage(true), 200).unwrap();
        // The abandoned one answers late, while the new one is still running: ignored, and it must not
        // free the slot of the new fetch.
        assert!(!schedule.finished(stuck));
        assert!(schedule.on_tick(&FakePage(true), 201).is_none());
        assert!(schedule.finished(next));
        // And after the new one finished, a still later answer of the old one is ignored too.
        assert!(!schedule.finished(stuck));
        assert!(schedule.on_tick(&FakePage(true), 205).is_some());
    }

    #[test]
    fn coming_back_to_the_page_also_abandons_a_stuck_fetch() {
        let mut schedule = Schedule::default();
        let stuck = schedule.on_tick(&FakePage(true), 100).unwrap();
        let again = schedule.on_visible(&FakePage(true), 100 + FETCH_ABANDON_SECS + 1);
        assert!(again.is_some_and(|t| t != stuck));
    }

    #[test]
    fn a_refresh_fetches_at_once_and_drops_the_answer_of_the_fetch_it_overtakes() {
        let mut schedule = Schedule::default();
        // A poll sent before a change may answer with what was there before it.
        let poll = schedule.on_tick(&FakePage(true), 100).unwrap();
        let refresh = schedule.refresh(101);
        assert!(!schedule.finished(poll));
        assert!(schedule.on_tick(&FakePage(true), 102).is_none(), "the refresh is the fetch now running");
        assert!(schedule.finished(refresh));
    }

    #[test]
    fn only_the_newest_of_two_refreshes_counts() {
        let mut schedule = Schedule::default();
        // With nothing running, then over the refresh before it.
        let first = schedule.refresh(100);
        let second = schedule.refresh(100);
        assert!(!schedule.finished(first));
        assert!(schedule.finished(second));
    }

    #[test]
    fn the_browser_gives_up_on_a_fetch_before_the_schedule_does() {
        assert_eq!(FETCH_TIMEOUT_SECS, 10);
        assert_eq!(FETCH_ABANDON_SECS, 15);
        assert!(i64::from(FETCH_TIMEOUT_SECS) < FETCH_ABANDON_SECS);
    }

    #[test]
    fn data_older_than_the_poll_stale_age_is_aged_but_the_boundary_is_not() {
        assert_eq!(POLL_STALE_SECS, 60);
        let mut feed = Feed::<Sample>::default();
        let clock = FakeClock(1_000);
        feed.apply(Ok("{\"n\":1}".into()), clock.now_secs());
        assert!(!feed.is_aged_at(1_000 + POLL_STALE_SECS));
        assert!(feed.is_aged_at(1_000 + POLL_STALE_SECS + 1));
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert!(feed.aged());
    }

    #[test]
    fn a_good_poll_clears_aging_and_a_failed_poll_does_not_refresh_the_age() {
        let mut feed = Feed::<Sample>::default();
        feed.apply(Ok("{\"n\":1}".into()), 1_000);
        feed.age(1_100);
        assert!(feed.aged());
        // A failure keeps the data's real age.
        feed.apply(Err(ApiFailure::Unreachable), 1_101);
        assert!(feed.aged());
        feed.apply(Ok("{\"n\":2}".into()), 1_102);
        assert!(!feed.aged());
    }

    #[test]
    fn nothing_loaded_is_never_aged() {
        let mut feed = Feed::<Sample>::default();
        feed.age(1_000_000);
        assert!(!feed.aged());
    }

    #[test]
    fn the_interval_is_five_seconds() {
        assert_eq!(POLL_SECS, 5);
    }
}
