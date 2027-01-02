//! The Pipeline view-model: plain strings and flags, no DOM.

use kiln_api::{IssueCard, Pipeline, Waiting, waits_for_person};

use crate::ui::shared::banner::{Freshness, freshness};
use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::{Route, encode};
use crate::ui::shared::runs::{RunLineVm, column_heading, owner, phase_loop};
use crate::ui::shared::text::project_label;

pub const NOTHING_WAITING: &str = "Nothing waiting here.";
pub const NO_SUCH_PRODUCT: &str = "No product is called that.";
pub const ALL_PRODUCTS: &str = "All products";
pub const NO_PRODUCTS: &str = "No products are recorded yet.";
pub const DECIDE_WAIT: &str = "Waiting for you: decide whether the code, the plan or a test is wrong";
pub const APPROVE_WAIT: &str = "Waiting for you: approve the PR on GitHub";
pub const APPROVE_PLAN_WAIT: &str = "Waiting for you: approve the plan by moving the work item out of Plan Review";
pub const ANSWER_WAIT: &str = "Waiting for you: answer the questions in comments, then move the work item back to Ideating";
pub const APPROVE_SPEC_WAIT: &str = "Waiting for you: approve the specification by moving the work item to Spec approved";
pub const JUDGE_WAIT: &str = "Waiting for you: judge the bug by moving the work item to To triage, or to Cancelled with the reason in a comment";

/// What the Pipeline screen shows for its feed's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelinePage {
    pub notice: Option<String>,
    pub state: PipelineState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PipelineState {
    /// No good poll yet.
    Loading,
    /// The API said 404 and nothing was ever shown.
    NotFound {
        back: String,
    },
    Ready(PipelineVm),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PipelineVm {
    pub filters: Vec<FilterLink>,
    /// Said when the store holds no product.
    pub none: Option<&'static str>,
    pub freshness: Freshness,
    pub columns: Vec<ColumnVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnVm {
    pub heading: &'static str,
    /// The loop that works the column's phase ("Build loop"); `None` for a column that is no phase.
    pub phase_loop: Option<&'static str>,
    /// The loop's newest run, of any issue.
    pub last_run: Option<RunLineVm>,
    /// "3 issues", "1 issue", "0 issues".
    pub count: String,
    /// `Some("Nothing waiting here.")` when there are no cards.
    pub empty: Option<&'static str>,
    pub cards: Vec<CardVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardVm {
    pub stalled: bool,
    pub key: String,
    /// "product · project".
    pub source: String,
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
    /// The issue's newest run, of any phase.
    pub run: Option<RunLineVm>,
}

/// One choice of the product filter.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterLink {
    pub label: String,
    pub href: String,
    pub current: bool,
}

/// The filter over `products` with `current` chosen; `""` is all of them.
pub fn filters(products: &[String], current: &str) -> Vec<FilterLink> {
    std::iter::once("")
        .chain(products.iter().map(String::as_str))
        .map(|product| FilterLink {
            label: if product.is_empty() { ALL_PRODUCTS.to_string() } else { product.to_string() },
            href: Route::Pipeline(product.to_string()).href(),
            current: product == current,
        })
        .collect()
}

/// The API path of a product's pipeline, or for `""` of all of them; the name is percent-encoded.
pub fn pipeline_path(product: &str) -> String {
    if product.is_empty() { "/api/pipeline".to_string() } else { format!("/api/pipeline/{}", encode(product)) }
}

pub fn page(feed: &Feed<Pipeline>) -> PipelinePage {
    let state = match feed.data() {
        Some(line) => PipelineState::Ready(PipelineVm::from_api(line).aged(feed.aged())),
        None if feed.not_found() => PipelineState::NotFound { back: Route::Pipeline(String::new()).href() },
        None => PipelineState::Loading,
    };
    // A 404 before any data is the answer, not a failed poll.
    let notice = if matches!(state, PipelineState::NotFound { .. }) { None } else { feed.notice() };
    PipelinePage { notice, state }
}

fn count(n: usize) -> String {
    if n == 1 { "1 issue".to_string() } else { format!("{n} issues") }
}

impl PipelineVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> PipelineVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(line: &Pipeline) -> PipelineVm {
        PipelineVm {
            none: line.products.is_empty().then_some(NO_PRODUCTS),
            filters: filters(&line.products, line.product.as_deref().unwrap_or_default()),
            freshness: freshness(&line.fresh),
            columns: line
                .columns
                .iter()
                .map(|c| ColumnVm {
                    heading: column_heading(c.column),
                    phase_loop: phase_loop(c.column),
                    last_run: c.last_run.as_ref().map(RunLineVm::from_api),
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
            (Some(Waiting::ApprovePlan), _) => Some(APPROVE_PLAN_WAIT.to_string()),
            (Some(Waiting::Answer), _) => Some(ANSWER_WAIT.to_string()),
            (Some(Waiting::ApproveSpec), _) => Some(APPROVE_SPEC_WAIT.to_string()),
            (Some(Waiting::Judge), _) => Some(JUDGE_WAIT.to_string()),
            (None, Some(what)) => Some(format!("Waiting for you: {what}")),
            (None, None) => None,
        };
        CardVm {
            stalled: card.stalled,
            key: card.key.clone(),
            source: project_label(&card.product, &card.project),
            href: Route::Issue(card.key.clone()).href(),
            title: card.title.clone(),
            owner: owner(card.owner).to_string(),
            place: card.place.phrase(),
            pr: card.pr.as_ref().map(|pr| format!("PR #{}", pr.number)),
            waits,
            run: card.last_run.as_ref().map(RunLineVm::from_api),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::pipeline::sample;
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::banner::STALE_WARNING;
    use kiln_api::PlaceName;

    fn vm() -> PipelineVm {
        PipelineVm::from_api(&sample::pipeline())
    }

    #[test]
    fn the_pipeline_has_one_column_per_phase_then_the_rest_with_counts() {
        let vm = vm();
        assert_eq!(vm.freshness.text, "Last recorded 2024-02-29 13:52 UTC");
        let headings: Vec<_> = vm.columns.iter().map(|c| c.heading).collect();
        assert_eq!(headings, ["Intake", "Plan", "Build", "Integrate", "Deploy", "Handed back", "Done", "Other"]);
        let loops: Vec<_> = vm.columns.iter().map(|c| c.phase_loop).collect();
        assert_eq!(loops, [Some("Intake loop"), Some("Plan loop"), Some("Build loop"), Some("Integrate loop"), Some("Deploy loop"), None, None, None]);
        let counts: Vec<_> = vm.columns.iter().map(|c| c.count.as_str()).collect();
        assert_eq!(counts, ["1 issue", "1 issue", "3 issues", "1 issue", "1 issue", "1 issue", "0 issues", "0 issues"]);
        let keys: Vec<_> = vm.columns[2].cards.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["CLM-904", "CLM-905", "CLM-901"]);
    }

    #[test]
    fn a_plan_awaiting_approval_says_so_as_text() {
        let card = crate::ui::pipeline::sample::card("CLM-950", Some("A plan"), kiln_api::PlaceName::AwaitPlanApproval, kiln_api::Owner::None);
        assert_eq!(CardVm::from_api(&card).waits.as_deref(), Some(APPROVE_PLAN_WAIT));
    }

    #[test]
    fn a_feature_request_waiting_for_a_person_says_for_what() {
        let waits = |place| CardVm::from_api(&crate::ui::pipeline::sample::card("CLM-951", None, place, kiln_api::Owner::Feature)).waits;
        assert_eq!(waits(PlaceName::FeatureAwaitAnswers).as_deref(), Some(ANSWER_WAIT));
        assert_eq!(waits(PlaceName::FeatureAwaitSpecApproval).as_deref(), Some(APPROVE_SPEC_WAIT));
        assert_eq!(waits(PlaceName::FeatureInDelivery), None);
    }

    #[test]
    fn a_bug_in_bug_review_says_it_waits_to_be_judged() {
        let card = crate::ui::pipeline::sample::card("CLM-952", Some("A bug"), PlaceName::BugReview, kiln_api::Owner::None);
        assert_eq!(CardVm::from_api(&card).waits.as_deref(), Some(JUDGE_WAIT));
    }

    #[test]
    fn a_phase_shows_its_loop_s_last_run_and_a_card_its_issue_s() {
        let vm = vm();
        let deploy = &vm.columns[4];
        let last = deploy.last_run.as_ref().unwrap();
        assert_eq!(last.text, "Deploy run: blocked at wait for the deploy: deployed still running (CI pending)");
        assert_eq!(last.href, "#/run/41");
        assert_eq!(deploy.cards[0].run.as_ref().map(|r| r.href.as_str()), Some("#/run/41"));
        assert_eq!(vm.columns[0].last_run, None);
        assert_eq!(vm.columns[2].cards[0].run, None);
    }

    #[test]
    fn columns_follow_the_api_order() {
        let mut line = sample::pipeline();
        line.columns.reverse();
        let headings: Vec<_> = PipelineVm::from_api(&line).columns.iter().map(|c| c.heading).collect();
        assert_eq!(headings, ["Other", "Done", "Handed back", "Deploy", "Integrate", "Build", "Plan", "Intake"]);
    }

    #[test]
    fn a_card_says_what_it_waits_for_as_text() {
        let vm = vm();
        let approve = &vm.columns[3].cards[0];
        assert_eq!(approve.waits.as_deref(), Some("Waiting for you: approve the PR on GitHub"));
        let decide = &vm.columns[5].cards[0];
        assert_eq!(decide.waits.as_deref(), Some("Waiting for you: decide whether the code, the plan or a test is wrong"));
        assert_eq!(vm.columns[2].cards[0].waits, None);
    }

    #[test]
    fn a_wait_the_type_marks_but_this_build_cannot_word_is_still_said() {
        let mut line = sample::pipeline();
        line.columns[0].cards[0].waits_for = Some("a sign".into());
        assert_eq!(PipelineVm::from_api(&line).columns[0].cards[0].waits.as_deref(), Some("Waiting for you: a sign"));
    }

    #[test]
    fn empty_column_says_nothing_waiting() {
        let vm = vm();
        assert_eq!(vm.columns[6].empty, Some("Nothing waiting here."));
        assert_eq!(vm.columns[7].empty, Some("Nothing waiting here."));
        assert_eq!(vm.columns[0].empty, None);
    }

    #[test]
    fn a_card_without_a_title_shows_its_key_only() {
        let vm = vm();
        let untitled = &vm.columns[2].cards[2];
        assert_eq!((untitled.key.as_str(), untitled.title.as_deref()), ("CLM-901", None));
        assert_eq!(untitled.href, "#/issue/CLM-901");
        assert_eq!(vm.columns[0].cards[0].title.as_deref(), Some("Plan the ramp"));
    }

    #[test]
    fn a_card_writes_owner_place_and_pr_as_text() {
        let vm = vm();
        let c = &vm.columns[2].cards[1];
        assert_eq!((c.owner.as_str(), c.place.as_str(), c.pr.as_deref()), ("Build loop", "rejected 2 times, to build again", None));
        assert_eq!(vm.columns[2].cards[2].pr.as_deref(), Some("PR #7"));
        assert_eq!(vm.columns[5].cards[0].owner, "No owner");
        assert_eq!(vm.columns[0].cards[0].owner, "Intake loop");
        assert_eq!((vm.columns[1].cards[0].owner.as_str(), vm.columns[1].cards[0].place.as_str()), ("Plan loop", "triaged, to plan"));
        assert_eq!(vm.columns[3].cards[0].owner, "Integrate loop");
        assert_eq!(PlaceName::Closed.phrase(), "closed");
    }

    #[test]
    fn a_hostile_key_is_encoded_in_the_link() {
        let mut line = sample::pipeline();
        line.columns[0].cards[0].key = "\"><script>x".into();
        assert_eq!(PipelineVm::from_api(&line).columns[0].cards[0].href, "#/issue/%22%3E%3Cscript%3Ex");
    }

    #[test]
    fn the_api_path_encodes_the_project_name() {
        assert_eq!(pipeline_path("cityloom"), "/api/pipeline/cityloom");
        assert_eq!(pipeline_path("street editor"), "/api/pipeline/street%20editor");
        assert_eq!(pipeline_path("a/b?c"), "/api/pipeline/a%2Fb%3Fc");
    }

    #[test]
    fn a_stale_line_shows_the_warning() {
        let mut line = sample::pipeline();
        line.fresh.stale = true;
        assert_eq!(PipelineVm::from_api(&line).freshness.warning, Some(STALE_WARNING));
    }

    #[test]
    fn nothing_before_the_first_poll() {
        assert_eq!(page(&Feed::default()), PipelinePage { notice: None, state: PipelineState::Loading });
    }

    #[test]
    fn a_failed_poll_keeps_the_last_data_and_shows_a_notice() {
        let mut feed = Feed::<Pipeline>::default();
        feed.apply(Ok(serde_json::to_string(&sample::pipeline()).unwrap()), 1_709_214_720);
        let before = page(&feed);
        assert_eq!(before.notice, None);
        feed.apply(Err(ApiFailure::Busy), 1_709_214_725);
        let after = page(&feed);
        assert_eq!(after.state, before.state);
        assert_eq!(after.notice.as_deref(), Some("Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."));
        // Even a 404 after data was shown keeps the data.
        feed.apply(Err(ApiFailure::Status(404)), 1_709_214_730);
        assert!(matches!(page(&feed).state, PipelineState::Ready(_)));
    }

    #[test]
    fn an_unknown_project_says_so_and_links_back_to_the_choice() {
        let mut feed = Feed::<Pipeline>::default();
        feed.apply(Err(ApiFailure::Status(404)), 100);
        assert_eq!(page(&feed), PipelinePage { notice: None, state: PipelineState::NotFound { back: "#/pipeline".into() } });
        let mut other = Feed::<Pipeline>::default();
        other.apply(Err(ApiFailure::Status(500)), 100);
        assert_eq!(page(&other).state, PipelineState::Loading);
        assert!(page(&other).notice.is_some());
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::ui::shared::banner::AGED_WARNING;
        use crate::ui::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::pipeline()).unwrap()), 1_000);
        assert_eq!(
            match page(&feed).state {
                PipelineState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            None
        );
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(
            match page(&feed).state {
                PipelineState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            Some(AGED_WARNING)
        );
    }

    #[test]
    fn the_filter_lists_all_products_and_marks_the_current_one() {
        let mut line = sample::pipeline();
        line.products = vec!["Cityloom".into(), "Énergie & Co".into()];
        line.product = None;
        let filters = |line: &Pipeline| PipelineVm::from_api(line).filters.into_iter().map(|f| (f.label, f.href, f.current)).collect::<Vec<_>>();
        let link = |label: &str, href: &str, current: bool| (label.to_string(), href.to_string(), current);
        assert_eq!(
            filters(&line),
            [
                link("All products", "#/pipeline", true),
                link("Cityloom", "#/pipeline/Cityloom", false),
                link("Énergie & Co", "#/pipeline/%C3%89nergie%20%26%20Co", false)
            ]
        );
        line.product = Some("Cityloom".into());
        assert_eq!(filters(&line).iter().map(|f| f.2).collect::<Vec<_>>(), [false, true, false]);
    }

    #[test]
    fn a_card_says_its_product_and_project() {
        assert_eq!(vm().columns[0].cards[0].source, "Cityloom · web");
    }

    #[test]
    fn the_board_of_all_products_has_its_own_path() {
        assert_eq!(pipeline_path(""), "/api/pipeline");
    }

    #[test]
    fn a_board_with_no_product_says_none_is_recorded() {
        let mut line = sample::pipeline();
        assert_eq!(PipelineVm::from_api(&line).none, None);
        line.products.clear();
        assert_eq!(PipelineVm::from_api(&line).none, Some("No products are recorded yet."));
    }
}
