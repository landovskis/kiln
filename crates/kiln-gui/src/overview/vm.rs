//! The Overview view-model: plain strings and flags, no DOM.

use kiln_api::{AttentionRow, Counted, Overview, Waiting};

use crate::shared::banner::{Freshness, freshness};
use crate::shared::feed::Feed;
use crate::shared::limits::{LimitsVm, limits_vm};
use crate::shared::router::Route;
use crate::shared::rows::{RowVm, row_vm};

/// Shown on rows that wait for an approval. Plain text: nothing here approves anything.
pub const APPROVE_ON_GITHUB: &str = "Approve on GitHub";

#[derive(Debug, Clone, PartialEq)]
pub struct OverviewPage {
    /// The poll-failure notice, if the newest poll failed.
    pub notice: Option<String>,
    /// `None` until the first good poll.
    pub overview: Option<OverviewVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverviewVm {
    pub freshness: Freshness,
    pub projects: Vec<ProjectCard>,
    pub limits: LimitsVm,
    pub waiting: Vec<WaitingItem>,
    /// What a person should look at; `None` when there is nothing.
    pub check: Option<GroupVm>,
    /// What is held up and needs nobody; `None` when there is nothing.
    pub no_action: Option<GroupVm>,
    /// Said when issues belong to projects the GUI configuration does not list.
    pub unlisted: Option<String>,
    /// Said when no project is configured.
    pub no_projects: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectCard {
    pub name: String,
    pub product: String,
    /// `#/pipeline/<product>`.
    pub href: String,
    /// "Active" or "Paused", always written.
    pub state: &'static str,
    /// "2/5".
    pub loops_in_flight: String,
    pub prs_awaiting: String,
    pub waiting: String,
    pub now: Vec<NowRow>,
}

/// One issue a loop is working on: its key and title (the key again when there is no title), where it links, and where it is.
#[derive(Debug, Clone, PartialEq)]
pub struct NowRow {
    pub key: String,
    pub title: String,
    pub href: String,
    pub what: String,
    /// The task within the phase, when one is known ("green gate running", "testwriter failed").
    pub task: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaitingItem {
    pub key: String,
    /// The title, or the key when there is none.
    pub title: String,
    pub href: String,
    pub project: String,
    /// "Decide" or "Approve".
    pub kind: &'static str,
    pub detail: String,
    /// `Some("Approve on GitHub")` on approve rows.
    pub approve_note: Option<&'static str>,
}

/// A titled list of rows that point somewhere.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupVm {
    /// "Check (2)".
    pub title: String,
    pub rows: Vec<RowVm>,
}

fn group(name: &str, rows: &[AttentionRow]) -> Option<GroupVm> {
    (!rows.is_empty()).then(|| GroupVm { title: format!("{name} ({})", rows.len()), rows: rows.iter().map(row_vm).collect() })
}

/// What the screen shows for the feed's current state.
pub fn page(feed: &Feed<Overview>) -> OverviewPage {
    OverviewPage { notice: feed.notice(), overview: feed.data().map(|o| OverviewVm::from_api(o).aged(feed.aged())) }
}

fn ratio(c: Counted) -> String {
    format!("{}/{}", c.used, c.of)
}

impl OverviewVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> OverviewVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(overview: &Overview) -> OverviewVm {
        // Each project's loops count against its product's in-flight limit.
        let of = |product: &str| overview.limits.products.iter().find(|p| p.product == product).map_or(0, |p| p.in_flight.of);
        OverviewVm {
            unlisted: match overview.unlisted_issues {
                0 => None,
                1 => Some("1 issue is in a project Kiln does not run.".to_string()),
                n => Some(format!("{n} issues are in projects Kiln does not run.")),
            },
            no_projects: overview.projects.is_empty().then_some("No products are recorded yet."),
            freshness: freshness(&overview.fresh),
            projects: overview
                .projects
                .iter()
                .map(|p| ProjectCard {
                    name: p.name.clone(),
                    product: p.product.clone(),
                    href: Route::Pipeline(p.product.clone()).href(),
                    state: if p.paused { "Paused" } else { "Active" },
                    loops_in_flight: ratio(Counted { used: p.in_flight, of: of(&p.product) }),
                    prs_awaiting: p.prs_awaiting.to_string(),
                    waiting: p.waiting.to_string(),
                    now: p
                        .now
                        .iter()
                        .map(|n| NowRow {
                            key: n.key.clone(),
                            title: n.title.clone().unwrap_or_else(|| n.key.clone()),
                            href: Route::Issue(n.key.clone()).href(),
                            what: n.what.clone(),
                            task: n.task.clone(),
                        })
                        .collect(),
                })
                .collect(),
            limits: limits_vm(&overview.limits),
            check: group("Check", &overview.check),
            no_action: group("No action", &overview.no_action),
            waiting: overview
                .waiting
                .iter()
                .map(|row| WaitingItem {
                    key: row.key.clone(),
                    title: row.title.clone().unwrap_or_else(|| row.key.clone()),
                    href: Route::Issue(row.key.clone()).href(),
                    project: row.project.clone(),
                    kind: match row.what {
                        Waiting::Decide => "Decide",
                        Waiting::Approve => "Approve",
                    },
                    detail: row.detail.clone(),
                    approve_note: (row.what == Waiting::Approve).then_some(APPROVE_ON_GITHUB),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overview::sample::{self, HOSTILE};
    use crate::shared::api::Api;
    use crate::shared::api::ApiFailure;
    use crate::shared::banner::STALE_WARNING;
    use crate::shared::ports::Clock;
    use crate::shared::testing::{FakeApi, FakeClock, block_on};

    #[test]
    fn overview_vm_shows_loops_limits_and_waiting() {
        let vm = OverviewVm::from_api(&sample::overview());
        assert_eq!(vm.freshness.text, "Last recorded 2024-02-29 13:52 UTC");
        assert_eq!(vm.freshness.warning, None);

        let names: Vec<_> = vm.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["cityloom", "forge", "tools"]);
        let city = &vm.projects[0];
        assert_eq!((city.state, city.loops_in_flight.as_str(), city.prs_awaiting.as_str()), ("Active", "2/5", "1"));
        let now: Vec<(&str, &str, &str, &str)> = city.now.iter().map(|n| (n.key.as_str(), n.title.as_str(), n.href.as_str(), n.what.as_str())).collect();
        assert_eq!(city.now[0].task.as_deref(), Some("testwriter failed"));
        assert_eq!(city.now[1].task, None);
        assert_eq!(
            now,
            [("CLM-904", "Widen the street editor", "#/issue/CLM-904", "building"), ("CLM-901", "CLM-901", "#/issue/CLM-901", "reviewing")],
            "the title, or the key when there is none"
        );
        assert_eq!(city.href, "#/pipeline/Cityloom");
        assert_eq!(vm.projects[1].state, "Paused");
        assert_eq!(vm.projects[1].loops_in_flight, "0/5");
        assert_eq!(vm.projects[2].loops_in_flight, "1/3", "against its own product's limit");
        assert_eq!((vm.projects[2].product.as_str(), vm.projects[2].href.as_str()), ("Tools", "#/pipeline/Tools"));

        let products: Vec<_> = vm.limits.products.iter().map(|p| (p.product.as_str(), p.in_flight.as_str(), p.prs_awaiting.as_str())).collect();
        assert_eq!(products, [("Cityloom", "2/5", "1/5"), ("Tools", "1/3", "3/4")]);
        assert_eq!((vm.limits.merging, vm.limits.merging_reason.as_str()), ("Held", "deploy pending"));
        assert_eq!(vm.limits.heavy_builds, "1/2");

        assert_eq!(vm.waiting.len(), 3);
        let first = &vm.waiting[0];
        assert_eq!((first.title.as_str(), first.href.as_str(), first.kind), ("Widen the street editor", "#/issue/CLM-904", "Decide"));
        assert_eq!(first.detail, "Handed back: needs a decision");
        assert_eq!(first.approve_note, None);
        let untitled = &vm.waiting[1];
        assert_eq!(untitled.title, "CLM-901");
        assert_eq!((untitled.kind, untitled.approve_note), ("Approve", Some("Approve on GitHub")));
        assert_eq!(vm.waiting[2].title, HOSTILE);
    }

    #[test]
    fn issues_of_unlisted_projects_get_a_note_and_none_gets_none() {
        let mut overview = sample::overview();
        assert_eq!(OverviewVm::from_api(&overview).unlisted, None);
        overview.unlisted_issues = 1;
        assert_eq!(OverviewVm::from_api(&overview).unlisted.as_deref(), Some("1 issue is in a project Kiln does not run."));
        overview.unlisted_issues = 3;
        assert_eq!(OverviewVm::from_api(&overview).unlisted.as_deref(), Some("3 issues are in projects Kiln does not run."));
    }

    #[test]
    fn no_projects_say_so() {
        let mut overview = sample::overview();
        overview.projects.clear();
        let vm = OverviewVm::from_api(&overview);
        assert_eq!(vm.no_projects, Some("No products are recorded yet."));
        assert_eq!(OverviewVm::from_api(&sample::overview()).no_projects, None);
    }

    #[test]
    fn limits_that_are_not_recorded_say_so() {
        let mut overview = sample::overview();
        overview.limits.merging = None;
        overview.limits.heavy_builds = None;
        let vm = OverviewVm::from_api(&overview);
        assert_eq!(vm.limits.merging, "Not recorded yet");
        assert_eq!(vm.limits.heavy_builds, "Not recorded yet");
        overview.limits.merging = Some(kiln_api::MergingNote { held: false, reason: String::new() });
        assert_eq!(OverviewVm::from_api(&overview).limits.merging, "Clear");
    }

    #[test]
    fn issue_links_are_encoded_so_a_hostile_key_cannot_break_out() {
        let mut overview = sample::overview();
        overview.waiting[0].key = "\"><script>x".into();
        let vm = OverviewVm::from_api(&overview);
        assert_eq!(vm.waiting[0].href, "#/issue/%22%3E%3Cscript%3Ex");
    }

    #[test]
    fn a_stale_overview_shows_the_warning() {
        let mut overview = sample::overview();
        overview.fresh.stale = true;
        let vm = OverviewVm::from_api(&overview);
        assert_eq!(vm.freshness.warning, Some(STALE_WARNING));
    }

    #[test]
    fn nothing_before_the_first_poll() {
        let page = page(&Feed::default());
        assert_eq!(page, OverviewPage { notice: None, overview: None });
    }

    #[test]
    fn a_failed_poll_keeps_the_last_data_and_shows_a_notice() {
        let api = FakeApi::default();
        let clock = FakeClock(1_709_214_800);
        let mut feed = Feed::<Overview>::default();
        let good = serde_json::to_string(&sample::overview()).unwrap();
        api.answers.borrow_mut().extend([Ok(good), Err(ApiFailure::Busy)]);

        feed.apply(block_on(api.get_json("/api/overview")), clock.now_secs());
        let before = page(&feed);
        assert_eq!(before.notice, None);
        assert!(before.overview.is_some());

        feed.apply(block_on(api.get_json("/api/overview")), clock.now_secs() + 5);
        let after = page(&feed);
        assert_eq!(after.overview, before.overview);
        assert_eq!(after.notice.as_deref(), Some("Could not reach the line's store. Showing the last data from 2024-02-29 13:53 UTC."));
        assert_eq!(*api.asked.borrow(), ["/api/overview", "/api/overview"]);
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::shared::banner::STALE_WARNING;
        use crate::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::overview()).unwrap()), 1_000);
        assert_eq!(page(&feed).overview.unwrap().freshness.warning, None);
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(page(&feed).overview.unwrap().freshness.warning, Some(STALE_WARNING));
    }

    #[test]
    fn check_and_no_action_carry_their_counts_and_are_none_when_empty() {
        let mut overview = sample::overview();
        let vm = OverviewVm::from_api(&overview);
        assert_eq!((vm.check, vm.no_action), (None, None));
        overview.check = vec![sample::row(Some("CLM-7"), "a", "#/issue/CLM-7"), sample::row(None, "b", "#/health")];
        overview.no_action = vec![sample::row(Some("CLM-8"), "c", "javascript:alert(1)")];
        let vm = OverviewVm::from_api(&overview);
        let (check, no_action) = (vm.check.unwrap(), vm.no_action.unwrap());
        assert_eq!((check.title.as_str(), check.rows.len()), ("Check (2)", 2));
        assert_eq!(no_action.title, "No action (1)");
        assert_eq!(no_action.rows[0].link, crate::shared::rows::RowLink::Text("Open c".into()), "a bad link is not rebuilt from the key");
    }
}
