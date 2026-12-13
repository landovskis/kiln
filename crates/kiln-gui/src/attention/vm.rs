//! The Attention view-model: three groups, each with its count in the title.

use kiln_api::{Attention, AttentionRow};

use crate::shared::banner::{Freshness, freshness};
use crate::shared::feed::Feed;
use crate::shared::rows::{RowVm, row_vm};

#[derive(Debug, Clone, PartialEq)]
pub struct AttentionPage {
    pub notice: Option<String>,
    pub data: Option<AttentionVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttentionVm {
    pub freshness: Freshness,
    /// Decide, Check, No action, in that order.
    pub groups: Vec<GroupVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupVm {
    /// "Decide (2)".
    pub title: String,
    pub rows: Vec<RowVm>,
    /// Shown when `rows` is empty.
    pub empty: &'static str,
}

pub fn page(feed: &Feed<Attention>) -> AttentionPage {
    AttentionPage {
        notice: feed.notice(),
        data: feed
            .data()
            .map(|a| AttentionVm::from_api(a).aged(feed.aged())),
    }
}

const NOTHING_HERE: &str = "Nothing here.";

fn group(name: &str, rows: &[AttentionRow], key_fallback: bool) -> GroupVm {
    GroupVm {
        title: format!("{name} ({})", rows.len()),
        rows: rows.iter().map(|r| row_vm(r, key_fallback)).collect(),
        empty: NOTHING_HERE,
    }
}

impl AttentionVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> AttentionVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(attention: &Attention) -> AttentionVm {
        AttentionVm {
            freshness: freshness(&attention.fresh),
            groups: vec![
                group("Decide", &attention.decide, true),
                group("Check", &attention.check, false),
                group("No action", &attention.no_action, false),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention::sample::{self, HOSTILE};
    use crate::shared::rows::RowLink;

    fn titles(vm: &AttentionVm) -> Vec<&str> {
        vm.groups.iter().map(|g| g.title.as_str()).collect()
    }

    #[test]
    fn groups_are_decide_check_no_action_with_counts_in_the_title() {
        let vm = AttentionVm::from_api(&sample::attention());
        assert_eq!(titles(&vm), ["Decide (2)", "Check (0)", "No action (1)"]);
        assert_eq!(
            vm.groups.iter().map(|g| g.rows.len()).collect::<Vec<_>>(),
            [2, 0, 1]
        );
        assert!(vm.groups.iter().all(|g| g.empty == "Nothing here."));
        assert_eq!(vm.freshness.text, "Last recorded 2024-02-29 13:52 UTC");
    }

    #[test]
    fn decide_rows_link_to_the_issue() {
        let vm = AttentionVm::from_api(&sample::attention());
        let hrefs: Vec<_> = vm.groups[0]
            .rows
            .iter()
            .map(|r| match &r.link {
                RowLink::Anchor { href, .. } => href.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(hrefs, ["#/issue/CLM-904", "#/issue/CLM-905"]);
    }

    #[test]
    fn a_decide_row_with_a_bad_link_falls_back_to_its_key_but_other_rows_become_text() {
        let mut a = sample::attention();
        a.decide = vec![
            sample::row(Some("CLM 7"), "x", "javascript:alert(1)"),
            sample::row(None, "y", "javascript:alert(1)"),
        ];
        a.check = vec![sample::row(Some("CLM-8"), "z", "https://example.com/")];
        let vm = AttentionVm::from_api(&a);
        assert_eq!(
            vm.groups[0].rows[0].link,
            RowLink::Anchor {
                label: "Open x".into(),
                href: "#/issue/CLM%207".into()
            }
        );
        assert_eq!(vm.groups[0].rows[1].link, RowLink::Text("Open y".into()));
        assert_eq!(vm.groups[1].rows[0].link, RowLink::Text("Open z".into()));
    }

    #[test]
    fn rows_keep_key_title_and_detail() {
        let vm = AttentionVm::from_api(&sample::attention());
        let r = &vm.groups[0].rows[0];
        assert_eq!(
            (r.key.as_deref(), r.title.as_str(), r.detail.as_str()),
            (
                Some("CLM-904"),
                "Widen the street editor",
                "detail of Widen the street editor"
            )
        );
        assert_eq!(vm.groups[2].rows[0].key, None);
        assert!(!HOSTILE.is_empty());
    }

    #[test]
    fn nothing_before_the_first_poll() {
        assert_eq!(
            page(&Feed::default()),
            AttentionPage {
                notice: None,
                data: None
            }
        );
    }

    #[test]
    fn a_failed_poll_keeps_the_data_and_adds_a_notice() {
        let mut feed = Feed::<Attention>::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::attention()).unwrap()),
            1_709_214_800,
        );
        feed.apply(Err(crate::shared::api::ApiFailure::Busy), 1_709_214_805);
        let p = page(&feed);
        assert!(p.notice.is_some());
        assert_eq!(
            titles(&p.data.unwrap()),
            ["Decide (2)", "Check (0)", "No action (1)"]
        );
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::shared::banner::STALE_WARNING;
        use crate::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::attention()).unwrap()),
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
