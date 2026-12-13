//! The Line view-model: plain strings and flags, no DOM.

use kiln_api::{Column, IssueCard, Line, Overview, Owner, Waiting, waits_for_person};

use crate::shared::banner::{Freshness, freshness};
use crate::shared::feed::Feed;
use crate::shared::router::{Route, encode};

pub const NOTHING_WAITING: &str = "Nothing waiting here.";
pub const NO_SUCH_PROJECT: &str = "No project is called that.";
pub const DECIDE_WAIT: &str =
    "Waiting for you: decide whether the code, the plan or a test is wrong";
pub const APPROVE_WAIT: &str = "Waiting for you: approve the PR on GitHub";

/// What the project screen shows for its feed's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct LinePage {
    pub notice: Option<String>,
    pub state: LineState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LineState {
    /// No good poll yet.
    Loading,
    /// The API said 404 and nothing was ever shown.
    NotFound {
        back: String,
    },
    Ready(LineVm),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LineVm {
    pub project: String,
    pub freshness: Freshness,
    pub columns: Vec<ColumnVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnVm {
    pub heading: &'static str,
    /// "3 issues", "1 issue", "0 issues".
    pub count: String,
    /// `Some("Nothing waiting here.")` when there are no cards.
    pub empty: Option<&'static str>,
    pub cards: Vec<CardVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardVm {
    pub key: String,
    /// `#/issue/<key>`.
    pub href: String,
    /// `None` when the issue has no title: the key is then shown once, as the link.
    pub title: Option<String>,
    pub owner: String,
    pub place: String,
    /// "PR #7".
    pub pr: Option<String>,
    /// What a person is asked for: plain text, nothing acts on it.
    pub waits: Option<String>,
}

/// The screen that lists the projects when none is chosen (`#/line`).
#[derive(Debug, Clone, PartialEq)]
pub struct ChoosePage {
    pub notice: Option<String>,
    pub choose: Option<ChooseVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChooseVm {
    pub freshness: Freshness,
    pub projects: Vec<ProjectLink>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectLink {
    pub name: String,
    pub href: String,
}

/// The API path of a project's line; the name is percent-encoded.
pub fn line_path(project: &str) -> String {
    format!("/api/line/{}", encode(project))
}

pub fn page(feed: &Feed<Line>) -> LinePage {
    let state = match feed.data() {
        Some(line) => LineState::Ready(LineVm::from_api(line).aged(feed.aged())),
        None if feed.not_found() => LineState::NotFound {
            back: Route::Line(String::new()).href(),
        },
        None => LineState::Loading,
    };
    // A 404 before any data is the answer, not a failed poll.
    let notice = if matches!(state, LineState::NotFound { .. }) {
        None
    } else {
        feed.notice()
    };
    LinePage { notice, state }
}

pub fn choose_page(feed: &Feed<Overview>) -> ChoosePage {
    let choose = feed.data().map(|overview| ChooseVm {
        freshness: freshness(&overview.fresh).aged(feed.aged()),
        projects: overview
            .projects
            .iter()
            .map(|p| ProjectLink {
                name: p.name.clone(),
                href: Route::Line(p.name.clone()).href(),
            })
            .collect(),
    });
    ChoosePage {
        notice: feed.notice(),
        choose,
    }
}

fn heading(column: Column) -> &'static str {
    match column {
        Column::Triage => "Triage",
        Column::Implement => "Implement",
        Column::Review => "Review",
        Column::Merge => "Merge",
        Column::HandedBack => "Handed back",
        Column::Done => "Done",
        Column::Other => "Other",
    }
}

pub(crate) fn owner(owner: Owner) -> &'static str {
    match owner {
        Owner::Intake => "Intake loop",
        Owner::Implement => "Implement loop",
        Owner::Merge => "Merge loop",
        Owner::Deploy => "Deploy loop",
        Owner::None => "No owner",
    }
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 issue".to_string()
    } else {
        format!("{n} issues")
    }
}

impl LineVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> LineVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(line: &Line) -> LineVm {
        LineVm {
            project: line.project.clone(),
            freshness: freshness(&line.fresh),
            columns: line
                .columns
                .iter()
                .map(|c| ColumnVm {
                    heading: heading(c.column),
                    count: count(c.cards.len()),
                    empty: c.cards.is_empty().then_some(NOTHING_WAITING),
                    cards: c.cards.iter().map(CardVm::from_api).collect(),
                })
                .collect(),
        }
    }
}

impl CardVm {
    fn from_api(card: &IssueCard) -> CardVm {
        // What the person is asked for comes from the place and owner; a wait the API marks that this
        // build cannot word is still said, in the API's own words.
        let waits = match (waits_for_person(&card.place, card.owner), &card.waits_for) {
            (Some(Waiting::Decide), _) => Some(DECIDE_WAIT.to_string()),
            (Some(Waiting::Approve), _) => Some(APPROVE_WAIT.to_string()),
            (None, Some(what)) => Some(format!("Waiting for you: {what}")),
            (None, None) => None,
        };
        CardVm {
            key: card.key.clone(),
            href: Route::Issue(card.key.clone()).href(),
            title: card.title.clone(),
            owner: owner(card.owner).to_string(),
            place: card.place.phrase(),
            pr: card.pr.as_ref().map(|pr| format!("PR #{}", pr.number)),
            waits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::sample::{self, HOSTILE};
    use crate::shared::api::ApiFailure;
    use crate::shared::banner::STALE_WARNING;
    use kiln_api::PlaceName;

    fn vm() -> LineVm {
        LineVm::from_api(&sample::line())
    }

    #[test]
    fn line_vm_has_one_column_per_known_column_with_counts() {
        let vm = vm();
        assert_eq!(vm.project, "cityloom");
        assert_eq!(vm.freshness.text, "Last recorded 2024-02-29 13:52 UTC");
        let headings: Vec<_> = vm.columns.iter().map(|c| c.heading).collect();
        assert_eq!(
            headings,
            [
                "Triage",
                "Implement",
                "Review",
                "Merge",
                "Handed back",
                "Done",
                "Other"
            ]
        );
        let counts: Vec<_> = vm.columns.iter().map(|c| c.count.as_str()).collect();
        assert_eq!(
            counts,
            [
                "1 issue", "2 issues", "1 issue", "1 issue", "1 issue", "0 issues", "0 issues"
            ]
        );
        let keys: Vec<_> = vm.columns[1].cards.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["CLM-904", "CLM-905"]);
    }

    #[test]
    fn columns_follow_the_api_order() {
        let mut line = sample::line();
        line.columns.reverse();
        let headings: Vec<_> = LineVm::from_api(&line)
            .columns
            .iter()
            .map(|c| c.heading)
            .collect();
        assert_eq!(
            headings,
            [
                "Other",
                "Done",
                "Handed back",
                "Merge",
                "Review",
                "Implement",
                "Triage"
            ]
        );
    }

    #[test]
    fn a_card_says_what_it_waits_for_as_text() {
        let vm = vm();
        let approve = &vm.columns[3].cards[0];
        assert_eq!(
            approve.waits.as_deref(),
            Some("Waiting for you: approve the PR on GitHub")
        );
        let decide = &vm.columns[4].cards[0];
        assert_eq!(
            decide.waits.as_deref(),
            Some("Waiting for you: decide whether the code, the plan or a test is wrong")
        );
        assert_eq!(vm.columns[1].cards[0].waits, None);
    }

    #[test]
    fn a_wait_the_type_marks_but_this_build_cannot_word_is_still_said() {
        let mut line = sample::line();
        line.columns[0].cards[0].waits_for = Some("a sign".into());
        assert_eq!(
            LineVm::from_api(&line).columns[0].cards[0].waits.as_deref(),
            Some("Waiting for you: a sign")
        );
    }

    #[test]
    fn empty_column_says_nothing_waiting() {
        let vm = vm();
        assert_eq!(vm.columns[5].empty, Some("Nothing waiting here."));
        assert_eq!(vm.columns[6].empty, Some("Nothing waiting here."));
        assert_eq!(vm.columns[0].empty, None);
    }

    #[test]
    fn a_card_without_a_title_shows_its_key_only() {
        let vm = vm();
        let untitled = &vm.columns[2].cards[0];
        assert_eq!(
            (untitled.key.as_str(), untitled.title.as_deref()),
            ("CLM-901", None)
        );
        assert_eq!(untitled.href, "#/issue/CLM-901");
        assert_eq!(
            vm.columns[0].cards[0].title.as_deref(),
            Some("Plan the ramp")
        );
    }

    #[test]
    fn a_card_writes_owner_place_and_pr_as_text() {
        let vm = vm();
        let c = &vm.columns[1].cards[1];
        assert_eq!(
            (c.owner.as_str(), c.place.as_str(), c.pr.as_deref()),
            ("Implement loop", "rejected 2 times, to build again", None)
        );
        assert_eq!(vm.columns[2].cards[0].pr.as_deref(), Some("PR #7"));
        assert_eq!(vm.columns[4].cards[0].owner, "No owner");
        assert_eq!(vm.columns[0].cards[0].owner, "Intake loop");
        assert_eq!(vm.columns[3].cards[0].owner, "Merge loop");
        assert_eq!(PlaceName::Closed.phrase(), "closed");
    }

    #[test]
    fn a_hostile_key_is_encoded_in_the_link() {
        let mut line = sample::line();
        line.columns[0].cards[0].key = "\"><script>x".into();
        assert_eq!(
            LineVm::from_api(&line).columns[0].cards[0].href,
            "#/issue/%22%3E%3Cscript%3Ex"
        );
    }

    #[test]
    fn the_api_path_encodes_the_project_name() {
        assert_eq!(line_path("cityloom"), "/api/line/cityloom");
        assert_eq!(line_path("street editor"), "/api/line/street%20editor");
        assert_eq!(line_path("a/b?c"), "/api/line/a%2Fb%3Fc");
    }

    #[test]
    fn a_stale_line_shows_the_warning() {
        let mut line = sample::line();
        line.fresh.stale = true;
        assert_eq!(
            LineVm::from_api(&line).freshness.warning,
            Some(STALE_WARNING)
        );
    }

    #[test]
    fn nothing_before_the_first_poll() {
        assert_eq!(
            page(&Feed::default()),
            LinePage {
                notice: None,
                state: LineState::Loading
            }
        );
    }

    #[test]
    fn a_failed_poll_keeps_the_last_data_and_shows_a_notice() {
        let mut feed = Feed::<Line>::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::line()).unwrap()),
            1_709_214_720,
        );
        let before = page(&feed);
        assert_eq!(before.notice, None);
        feed.apply(Err(ApiFailure::Busy), 1_709_214_725);
        let after = page(&feed);
        assert_eq!(after.state, before.state);
        assert_eq!(
            after.notice.as_deref(),
            Some(
                "Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."
            )
        );
        // Even a 404 after data was shown keeps the data.
        feed.apply(Err(ApiFailure::Status(404)), 1_709_214_730);
        assert!(matches!(page(&feed).state, LineState::Ready(_)));
    }

    #[test]
    fn an_unknown_project_says_so_and_links_back_to_the_choice() {
        let mut feed = Feed::<Line>::default();
        feed.apply(Err(ApiFailure::Status(404)), 100);
        assert_eq!(
            page(&feed),
            LinePage {
                notice: None,
                state: LineState::NotFound {
                    back: "#/line".into()
                }
            }
        );
        let mut other = Feed::<Line>::default();
        other.apply(Err(ApiFailure::Status(500)), 100);
        assert_eq!(page(&other).state, LineState::Loading);
        assert!(page(&other).notice.is_some());
    }

    #[test]
    fn choosing_lists_every_project_as_a_link_to_its_line() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(
            Ok(serde_json::to_string(&crate::overview::sample::overview()).unwrap()),
            1_709_214_720,
        );
        let choose = choose_page(&feed).choose.unwrap();
        let links: Vec<_> = choose
            .projects
            .iter()
            .map(|p| (p.name.as_str(), p.href.as_str()))
            .collect();
        assert_eq!(
            links,
            [
                ("cityloom", "#/line/cityloom"),
                ("forge", "#/line/forge"),
                ("tools", "#/line/tools")
            ]
        );
        assert_eq!(choose.freshness.text, "Last recorded 2024-02-29 13:52 UTC");
        assert_eq!(
            choose_page(&Feed::default()),
            ChoosePage {
                notice: None,
                choose: None
            }
        );
    }

    #[test]
    fn a_project_name_with_odd_characters_links_encoded() {
        let mut o = crate::overview::sample::overview();
        o.projects[0].name = HOSTILE.into();
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&o).unwrap()), 1);
        let href = choose_page(&feed).choose.unwrap().projects[0].href.clone();
        assert!(href.starts_with("#/line/%3Cimg"), "{href}");
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::shared::banner::STALE_WARNING;
        use crate::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::line()).unwrap()), 1_000);
        assert_eq!(
            match page(&feed).state {
                LineState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            None
        );
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(
            match page(&feed).state {
                LineState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            Some(STALE_WARNING)
        );
    }

    #[test]
    fn an_aged_feed_also_warns_on_the_project_chooser() {
        use crate::overview::sample as overview_sample;
        use crate::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::<Overview>::default();
        feed.apply(
            Ok(serde_json::to_string(&overview_sample::overview()).unwrap()),
            1_000,
        );
        assert_eq!(choose_page(&feed).choose.unwrap().freshness.warning, None);
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(
            choose_page(&feed).choose.unwrap().freshness.warning,
            Some(STALE_WARNING)
        );
    }
}
