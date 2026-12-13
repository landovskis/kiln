//! The Morning view-model: the summary, the shared limits, what to start with and recent activity.

use std::cmp::Reverse;

use kiln_api::{Morning, TimelineEntry};

use crate::shared::banner::{Freshness, freshness};
use crate::shared::feed::Feed;
use crate::shared::limits::{LimitsVm, limits_vm};
use crate::shared::rows::{RowVm, row_vm};
use crate::shared::time::date_hhmm;

pub const RECENT_NOTE: &str = "The line keeps no record of when you last looked, so this is its recent activity, newest first.";

#[derive(Debug, Clone, PartialEq)]
pub struct MorningPage {
    pub notice: Option<String>,
    pub data: Option<MorningVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MorningVm {
    pub freshness: Freshness,
    pub summary: String,
    pub limits: LimitsVm,
    pub start_here: Vec<NumberedRow>,
    pub start_empty: &'static str,
    pub recent_note: &'static str,
    /// Newest first.
    pub recent: Vec<TimelineItem>,
    pub recent_empty: &'static str,
    pub today: Vec<TimelineItem>,
    pub today_empty: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NumberedRow {
    /// "1.", "2.", ...
    pub number: String,
    pub row: RowVm,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineItem {
    /// "2024-02-29 13:52 UTC".
    pub time: String,
    pub text: String,
}

pub fn page(feed: &Feed<Morning>) -> MorningPage {
    MorningPage {
        notice: feed.notice(),
        data: feed
            .data()
            .map(|m| MorningVm::from_api(m).aged(feed.aged())),
    }
}

fn timeline(entries: &[TimelineEntry]) -> Vec<TimelineItem> {
    entries
        .iter()
        .map(|e| TimelineItem {
            time: format!("{} UTC", date_hhmm(e.at)),
            text: e.text.clone(),
        })
        .collect()
}

impl MorningVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> MorningVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(morning: &Morning) -> MorningVm {
        // The server already orders `since`; sorting here is a guarantee. The sort is stable, so ties keep its order.
        let mut since = morning.since.clone();
        since.sort_by_key(|e| Reverse(e.at));
        MorningVm {
            freshness: freshness(&morning.fresh),
            summary: morning.summary.clone(),
            limits: limits_vm(&morning.totals),
            start_here: morning
                .start_here
                .iter()
                .enumerate()
                .map(|(i, row)| NumberedRow {
                    number: format!("{}.", i + 1),
                    row: row_vm(row, false),
                })
                .collect(),
            start_empty: "Nothing needs you first.",
            recent_note: RECENT_NOTE,
            recent: timeline(&since),
            recent_empty: "No recent activity.",
            today: timeline(&morning.today),
            today_empty: "Nothing scheduled.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::morning::sample::{self, entry};
    use crate::shared::rows::RowLink;

    #[test]
    fn since_is_newest_first() {
        let vm = MorningVm::from_api(&sample::morning());
        let texts: Vec<_> = vm.recent.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            texts,
            ["tie first", "tie second", "middle", "oldest"],
            "ties keep the server's order"
        );
        assert_eq!(vm.recent[0].time, "2024-02-29 13:52 UTC");
        assert_eq!(vm.recent[3].time, "2024-02-29 12:33 UTC");
    }

    #[test]
    fn since_is_sorted_even_if_the_server_did_not() {
        let mut m = sample::morning();
        m.since = vec![entry(1, "a"), entry(3, "c"), entry(2, "b")];
        let vm = MorningVm::from_api(&m);
        assert_eq!(
            vm.recent
                .iter()
                .map(|i| i.text.as_str())
                .collect::<Vec<_>>(),
            ["c", "b", "a"]
        );
    }

    #[test]
    fn start_here_numbers_the_items() {
        let vm = MorningVm::from_api(&sample::morning());
        let numbers: Vec<_> = vm.start_here.iter().map(|n| n.number.as_str()).collect();
        assert_eq!(numbers, ["1.", "2."]);
        assert_eq!(vm.start_here[0].row.title, "Widen the street editor");
        assert_eq!(
            vm.start_here[1].row.link,
            RowLink::Anchor {
                label: "Open Pick a colour".into(),
                href: "#/issue/CLM-905".into()
            }
        );
    }

    #[test]
    fn summary_limits_and_empty_states() {
        let vm = MorningVm::from_api(&sample::morning());
        assert_eq!(vm.summary, "Two things need you before the line can move.");
        assert_eq!(vm.limits.in_flight, "3/5");
        assert_eq!(vm.limits.merging, "Held");
        assert!(vm.today.is_empty());
        assert_eq!(vm.today_empty, "Nothing scheduled.");
        let mut m = sample::morning();
        m.start_here.clear();
        m.since.clear();
        let vm = MorningVm::from_api(&m);
        assert_eq!(
            (vm.start_empty, vm.recent_empty),
            ("Nothing needs you first.", "No recent activity.")
        );
        assert!(vm.recent_note.contains("no record of when you last looked"));
    }

    #[test]
    fn today_keeps_its_entries_with_times() {
        let mut m = sample::morning();
        m.today = vec![entry(1_709_214_720, "Merging is held: deploy pending")];
        let vm = MorningVm::from_api(&m);
        assert_eq!(
            vm.today,
            [TimelineItem {
                time: "2024-02-29 13:52 UTC".into(),
                text: "Merging is held: deploy pending".into()
            }]
        );
    }

    #[test]
    fn nothing_before_the_first_poll_and_a_notice_keeps_the_data() {
        assert_eq!(
            page(&Feed::default()),
            MorningPage {
                notice: None,
                data: None
            }
        );
        let mut feed = Feed::<Morning>::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::morning()).unwrap()),
            1_709_214_800,
        );
        feed.apply(Err(crate::shared::api::ApiFailure::Busy), 1_709_214_805);
        let p = page(&feed);
        assert!(p.notice.is_some() && p.data.is_some());
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::shared::banner::STALE_WARNING;
        use crate::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::morning()).unwrap()),
            1_000,
        );
        assert_eq!(page(&feed).data.unwrap().freshness.warning, None);
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(
            page(&feed).data.unwrap().freshness.warning,
            Some(STALE_WARNING)
        );
    }
}
