//! The Overview view-model: plain strings and flags, no DOM.

use kiln_api::{MetricsRow, Overview, Waiting};

use crate::ui::shared::banner::{Freshness, freshness};
use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::Route;
use crate::ui::shared::rows::{RowVm, row_vm};
use crate::ui::shared::strings;
use crate::ui::shared::time::{date_hhmm, duration};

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
    pub progress: Option<ProgressVm>,
    pub freshness: Freshness,
    /// Issues done lately, newest first.
    pub completed: Vec<CompletedItem>,
    /// What waits for a person.
    pub waiting: Vec<WaitingItem>,
    /// What a person should look at.
    pub check: Vec<RowVm>,
    /// The delivery figures, newest month first.
    pub metrics: Vec<MetricsMonth>,
    /// Said when issues belong to projects the workbench configuration does not list.
    pub unlisted: Option<String>,
    /// Said when no project is configured.
    pub no_projects: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletedItem {
    pub key: String,
    /// The title, or the key when there is none.
    pub title: String,
    pub href: String,
    pub project: String,
    /// "completed 2024-02-29 13:40".
    pub when: String,
}

/// One month of the delivery card, worded.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricsMonth {
    pub month: String,
    /// "4 requests".
    pub requests: String,
    pub lead: String,
    /// The lead time of the month's features, apart from the requests'; said only when some were done.
    pub feature_lead: Option<String>,
    pub human_wait: String,
    pub change_failure: String,
    /// Which kind of work the waiting time covers.
    pub kinds: String,
    pub hand_backs: String,
    /// "2 x tests do not pass", most often first.
    pub reasons: Vec<String>,
    /// Said only when some work items were left out.
    pub left_out: Option<String>,
}

/// How many months the card lists.
const MONTHS_SHOWN: usize = 6;

fn percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

fn month_of(row: &MetricsRow) -> MetricsMonth {
    let count = |n: u32| n.to_string();
    MetricsMonth {
        month: row.month.clone(),
        requests: strings::plural(row.requests, strings::METRICS_REQUEST, strings::METRICS_REQUESTS).fill("count", &count(row.requests)),
        lead: strings::METRICS_LEAD.fill_all(&[("median", &duration(row.lead_median_s)), ("p90", &duration(row.lead_p90_s))]),
        feature_lead: match row.features {
            0 => None,
            1 => Some(strings::METRICS_FEATURE_LEAD_ONE.fill("median", &duration(row.feature_lead_median_s))),
            n => Some(strings::METRICS_FEATURE_LEAD.fill_all(&[("median", &duration(row.feature_lead_median_s)), ("count", &count(n))])),
        },
        human_wait: strings::METRICS_WAIT.fill("share", &percent(row.human_wait_share)),
        change_failure: match row.change_failure_rate.filter(|_| row.batches > 0) {
            Some(rate) if row.batches == 1 => strings::METRICS_FAILURE_ONE.fill("share", &percent(rate)),
            Some(rate) => strings::METRICS_FAILURE.fill_all(&[("share", &percent(rate)), ("count", &count(row.batches))]),
            None => strings::METRICS_NO_BATCH.fill_all(&[]),
        },
        kinds: strings::METRICS_KINDS.fill_all(&[("built", &count(row.built_line)), ("past", &count(row.past_work))]),
        hand_backs: strings::plural(row.hand_backs, strings::METRICS_HAND_BACK, strings::METRICS_HAND_BACKS).fill("count", &count(row.hand_backs)),
        reasons: row.hand_back_reasons.iter().map(|(reason, n)| strings::METRICS_REASON.fill_all(&[("count", &count(*n)), ("reason", reason)])).collect(),
        left_out: (row.left_out > 0)
            .then(|| strings::plural(row.left_out, strings::METRICS_LEFT_OUT_ONE, strings::METRICS_LEFT_OUT).fill("count", &count(row.left_out))),
    }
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

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressVm {
    pub heading: String,
    pub daemon: String,
    pub sweep: Option<String>,
    pub implementation: Option<String>,
    pub stalled: Vec<FailureItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FailureItem {
    pub key: String,
    pub title: String,
    pub href: String,
    pub project: String,
    pub milestone: String,
    pub failure: String,
    pub reason: String,
}

fn progress_vm(p: &kiln_api::Progress) -> ProgressVm {
    let daemon = match (p.stopped_at, p.heartbeat_age_s) {
        (Some(at), _) => strings::DAEMON_STOPPED.fill("time", &date_hhmm(at)),
        (_, None) => strings::DAEMON_UNKNOWN.en.into(),
        (_, Some(age)) if age < 60 => strings::DAEMON_OK.en.into(),
        (_, Some(age)) => strings::DAEMON_LATE.fill("age", &duration(age)),
    };
    ProgressVm {
        heading: match p.stalled.len() {
            0 => strings::NO_FAILURES.en.into(),
            1 => strings::STALLED_ONE.en.into(),
            n => strings::STALLED_MANY.fill("count", &n.to_string()),
        },
        daemon,
        sweep: p.last_sweep.map(|at| strings::LAST_SWEEP.fill("time", &date_hhmm(at))),
        implementation: p.implementation.as_ref().map(|pass| {
            let mut line = strings::LAST_IMPLEMENTATION.fill_all(&[
                ("time", &date_hhmm(pass.ended_at)),
                ("advanced", &pass.advanced.to_string()),
                ("back", &pass.handed_back.to_string()),
            ]);
            if let Some(reason) = &pass.stopped_on {
                line.push_str(" · ");
                line.push_str(reason);
            }
            line
        }),
        stalled: p
            .stalled
            .iter()
            .map(|row| {
                let milestone = match &row.last_success {
                    Some((station, at)) => {
                        format!(
                            "{} · {}",
                            row.phase,
                            strings::STATION_SUCCESS.fill_all(&[("time", &date_hhmm(*at)), ("station", crate::display_name(station))])
                        )
                    }
                    None => row.phase.clone(),
                };
                let failure = strings::plural(row.failures, strings::FAILED_ONCE, strings::FAILED_MANY).fill_all(&[
                    ("count", &row.failures.to_string()),
                    ("time", &date_hhmm(row.ended_at)),
                    ("station", crate::display_name(&row.station)),
                ]);
                let reason = crate::ui::shared::runs::failure_reason(&row.station, &row.detail);
                FailureItem {
                    key: row.key.clone(),
                    title: row.title.clone().unwrap_or_else(|| row.key.clone()),
                    href: Route::Issue(row.key.clone()).href(),
                    project: row.project.clone(),
                    milestone,
                    failure,
                    reason: strings::STALL_REASON.fill("reason", &reason),
                }
            })
            .collect(),
    }
}

/// What the screen shows for the feed's current state.
pub fn page(feed: &Feed<Overview>) -> OverviewPage {
    OverviewPage { notice: feed.notice(), overview: feed.data().map(|o| OverviewVm::from_api(o).aged(feed.aged())) }
}

impl OverviewVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> OverviewVm {
        self.freshness = self.freshness.aged(aged);
        if aged && let Some(progress) = &mut self.progress {
            progress.daemon = strings::DAEMON_STALE.en.into();
        }
        self
    }

    pub fn from_api(overview: &Overview) -> OverviewVm {
        OverviewVm {
            progress: overview.progress.as_ref().map(progress_vm),
            unlisted: match overview.unlisted_issues {
                0 => None,
                1 => Some("1 issue is in a project Kiln does not run.".to_string()),
                n => Some(format!("{n} issues are in projects Kiln does not run.")),
            },
            no_projects: overview.projects.is_empty().then_some("No products are recorded yet."),
            freshness: freshness(&overview.fresh),
            completed: overview
                .completed
                .iter()
                .map(|row| CompletedItem {
                    key: row.key.clone(),
                    title: row.title.clone().unwrap_or_else(|| row.key.clone()),
                    href: Route::Issue(row.key.clone()).href(),
                    project: row.project.clone(),
                    when: strings::COMPLETED_AT.fill("time", &date_hhmm(row.at)),
                })
                .collect(),
            check: overview.check.iter().map(row_vm).collect(),
            metrics: overview.metrics.iter().rev().take(MONTHS_SHOWN).map(month_of).collect(),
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
                        Waiting::ApprovePlan => "Approve plan",
                        Waiting::Answer => "Answer",
                        Waiting::ApproveSpec => "Approve specification",
                        Waiting::Judge => "Judge",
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
    use crate::ui::overview::sample::{self, HOSTILE};
    use crate::ui::shared::api::Api;
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::banner::STALE_WARNING;
    use crate::ui::shared::ports::Clock;
    use crate::ui::shared::testing::{FakeApi, FakeClock, block_on};

    #[test]
    fn overview_vm_shows_freshness_and_waiting() {
        let vm = OverviewVm::from_api(&sample::overview());
        assert_eq!(vm.freshness.text, "Last recorded 2024-02-29 13:52");
        assert_eq!(vm.freshness.warning, None);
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
    fn a_bug_to_judge_is_a_waiting_row_of_its_own_kind() {
        let mut overview = sample::overview();
        overview.waiting[0].what = Waiting::Judge;
        assert_eq!(OverviewVm::from_api(&overview).waiting[0].kind, "Judge");
    }

    #[test]
    fn completed_rows_show_title_or_key_project_and_time() {
        let vm = OverviewVm::from_api(&sample::overview());
        let got: Vec<_> = vm.completed.iter().map(|c| (c.key.as_str(), c.title.as_str(), c.href.as_str(), c.project.as_str(), c.when.as_str())).collect();
        assert_eq!(
            got,
            [
                ("CLM-890", "Done thing", "#/issue/CLM-890", "cityloom", "completed 2024-02-29 13:40"),
                ("TOOLS-2", "TOOLS-2", "#/issue/TOOLS-2", "tools", "completed 2024-02-29 12:33"),
            ]
        );
    }

    #[test]
    fn the_change_failure_line_says_the_batches_and_has_no_share_without_one() {
        let row = |rate: Option<f64>, batches: u32| MetricsRow { change_failure_rate: rate, batches, ..sample::overview().metrics[0].clone() };
        assert_eq!(month_of(&row(Some(0.5), 2)).change_failure, "Changes that failed: 50% of 2 deployed batches");
        assert_eq!(month_of(&row(Some(1.0), 1)).change_failure, "Changes that failed: 100% of 1 deployed batch");
        assert_eq!(month_of(&row(None, 0)).change_failure, "Changes that failed: no deployed batch");
        // Figures stored before the rate was over batches carry a share and no batches: no share is shown for them.
        assert_eq!(month_of(&row(Some(0.5), 0)).change_failure, "Changes that failed: no deployed batch");
    }

    #[test]
    fn the_months_are_newest_first_and_worded_with_their_units() {
        let vm = OverviewVm::from_api(&sample::overview());
        let months: Vec<_> = vm.metrics.iter().map(|m| m.month.as_str()).collect();
        assert_eq!(months, ["2024-02", "2024-01"]);
        let m = &vm.metrics[0];
        assert_eq!(m.requests, "4 requests");
        assert_eq!(m.lead, "Lead time: median 2 h 00 min, 90th percentile 25 h 00 min");
        assert_eq!(m.human_wait, "Waiting for a person: 38% of lead time");
        assert_eq!(m.change_failure, "Changes that failed: 25% of 4 deployed batches");
        assert_eq!(m.kinds, "Waiting time measured on 2 requests of the built line and 1 of past work");
        assert_eq!(m.hand_backs, "3 hand-backs");
        assert_eq!(m.reasons, ["2 x tests do not pass", "1 x no person configured"]);
        assert_eq!(m.left_out.as_deref(), Some("2 work items left out: their history could not be read."));
        let one = &vm.metrics[1];
        assert_eq!((one.requests.as_str(), one.hand_backs.as_str(), one.left_out.clone()), ("1 request", "0 hand-backs", None));
    }

    #[test]
    fn only_the_latest_months_are_shown() {
        let mut o = sample::overview();
        let template = o.metrics[0].clone();
        o.metrics = (1..=9).map(|n| kiln_api::MetricsRow { month: format!("2024-{n:02}"), ..template.clone() }).collect();
        let vm = OverviewVm::from_api(&o);
        assert_eq!(vm.metrics.len(), 6);
        assert_eq!((vm.metrics[0].month.as_str(), vm.metrics[5].month.as_str()), ("2024-09", "2024-04"));
    }

    #[test]
    fn check_rows_are_carried_and_a_bad_link_is_not_rebuilt() {
        let mut overview = sample::overview();
        assert_eq!(OverviewVm::from_api(&overview).check, vec![]);
        overview.check = vec![sample::row(Some("CLM-7"), "a", "#/issue/CLM-7"), sample::row(Some("CLM-8"), "c", "javascript:alert(1)")];
        let check = OverviewVm::from_api(&overview).check;
        assert_eq!(check.len(), 2);
        assert_eq!(check[1].link, crate::ui::shared::rows::RowLink::Text("Open c".into()));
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
        assert_eq!(after.notice.as_deref(), Some("Could not reach the line's store. Showing the last data from 2024-02-29 13:53."));
        assert_eq!(*api.asked.borrow(), ["/api/overview", "/api/overview"]);
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::ui::shared::banner::AGED_WARNING;
        use crate::ui::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::overview()).unwrap()), 1_000);
        assert_eq!(page(&feed).overview.unwrap().freshness.warning, None);
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(page(&feed).overview.unwrap().freshness.warning, Some(AGED_WARNING));
    }
}
