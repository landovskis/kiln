//! The Run view-model: plain strings, no DOM.

use kiln_api::{CheckKind, Run, TaskRunView};

use crate::ui::shared::banner::{Freshness, freshness};
use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::Route;
use crate::ui::shared::runs::{EndTone, check_text, end_text, end_tone, phase_word};
use crate::ui::shared::text::project_label;
use crate::ui::shared::time::utc_text;

pub const NO_SUCH_RUN: &str = "No run has that number.";
pub const NOTHING_RAN: &str = "No task was reached.";

/// What the run screen shows for its feed's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct RunPage {
    pub notice: Option<String>,
    pub state: RunState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunState {
    /// No good poll yet.
    Loading,
    /// The API said 404 and nothing was ever shown.
    NotFound {
        back: String,
    },
    Ready(Box<RunVm>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunVm {
    /// "Deploy run #41".
    pub title: String,
    pub item: String,
    /// `#/issue/<item>` when the item is an issue the store has placed.
    pub item_href: Option<String>,
    /// The issue's project and `#/pipeline/<project>`.
    pub project: Option<(String, String)>,
    pub at: String,
    /// "blocked at wait for the deploy: deployed still running (CI pending)".
    pub end: String,
    pub tone: EndTone,
    pub freshness: Freshness,
    pub tasks: Vec<TaskVm>,
}

/// One task the run reached, with what happened in it, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskVm {
    pub name: String,
    pub events: Vec<String>,
}

/// The API path of a run.
pub fn run_path(id: i64) -> String {
    format!("/api/run/{id}")
}

pub fn page(feed: &Feed<Run>) -> RunPage {
    let state = match feed.data() {
        Some(run) => RunState::Ready(Box::new(RunVm::from_api(run).aged(feed.aged()))),
        None if feed.not_found() => RunState::NotFound { back: Route::Overview.href() },
        None => RunState::Loading,
    };
    let notice = if matches!(state, RunState::NotFound { .. }) { None } else { feed.notice() };
    RunPage { notice, state }
}

fn round_label(round: u32) -> String {
    if round == 0 { "before the first run".to_string() } else { format!("after run {round}") }
}

fn with_why(text: String, why: Option<&str>) -> String {
    match why {
        Some(why) if !why.is_empty() => format!("{text}: {why}"),
        _ => text,
    }
}

fn outcome_word(outcome: &str) -> &str {
    match outcome {
        "stop" => "stopped",
        other => other,
    }
}

/// A task's events: the checks before its first run, then for each run its guards, the run, and the checks after it.
pub fn events(task: &TaskRunView) -> Vec<String> {
    let checks_at = |round: u32| {
        task.checks.iter().filter(move |c| c.round == round).map(move |c| {
            let said = format!("Check {}: {} {}", round_label(round), c.gate, check_text(&c.check));
            if c.check == CheckKind::Passed { said } else { with_why(said, c.why.as_deref()) }
        })
    };
    let last = task.rounds.iter().map(|r| r.round).chain(task.checks.iter().map(|c| c.round)).chain(task.guards.iter().map(|g| g.round)).max().unwrap_or(0);
    let mut out: Vec<String> = checks_at(0).collect();
    for n in 1..=last {
        out.extend(task.guards.iter().filter(|g| g.round == n).map(|g| with_why(format!("Run {n}: guard {} said {}", g.guard, g.verdict), g.why.as_deref())));
        out.extend(task.rounds.iter().filter(|r| r.round == n).map(|r| with_why(format!("Run {n}: {}", outcome_word(&r.outcome)), Some(&r.detail))));
        out.extend(checks_at(n));
    }
    out
}

impl RunVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> RunVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(run: &Run) -> RunVm {
        let s = &run.summary;
        RunVm {
            title: format!("{} run #{}", phase_word(&s.phase), s.id),
            item: s.item.clone(),
            item_href: run.project.as_ref().map(|_| Route::Issue(s.item.clone()).href()),
            project: run.project.clone().zip(run.product.clone()).map(|(name, product)| (project_label(&product, &name), Route::Pipeline(product).href())),
            at: utc_text(s.at),
            end: end_text(&s.end),
            tone: end_tone(&s.end),
            freshness: freshness(&run.fresh),
            tasks: run.tasks.iter().map(|t| TaskVm { name: t.task.clone(), events: events(t) }).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::run::sample;
    use crate::ui::shared::api::ApiFailure;

    fn ready(run: &Run) -> RunVm {
        let mut feed = Feed::<Run>::default();
        feed.apply(Ok(serde_json::to_string(run).unwrap()), 1_709_214_800);
        match page(&feed).state {
            RunState::Ready(vm) => *vm,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_header_names_the_phase_the_number_the_item_and_the_end() {
        let vm = ready(&sample::run());
        assert_eq!(run_path(41), "/api/run/41");
        assert_eq!(vm.title, "Deploy run #41");
        assert_eq!((vm.item.as_str(), vm.item_href.as_deref()), ("CLM-906", Some("#/issue/CLM-906")));
        assert_eq!(vm.project, Some(("Cityloom · cityloom".into(), "#/pipeline/Cityloom".into())));
        assert_eq!(vm.at, "2024-02-29 13:50 UTC");
        assert_eq!(vm.end, "blocked at wait for the deploy: deployed still running (CI pending)");
        assert_eq!(vm.tone, EndTone::Waiting);
    }

    #[test]
    fn an_item_that_is_no_placed_issue_is_not_a_link() {
        let mut run = sample::run();
        run.project = None;
        run.summary.item = "merge group 3".into();
        let vm = ready(&run);
        assert_eq!((vm.item_href, vm.project), (None, None));
    }

    #[test]
    fn each_task_s_events_are_in_the_order_they_happened() {
        let vm = ready(&sample::run());
        assert_eq!(vm.tasks[0].name, "move to deploying");
        assert_eq!(
            vm.tasks[0].events,
            [
                "Check before the first run: written not passed: not yet",
                "Run 1: guard only its issue said allow",
                "Run 1: ran: moved",
                "Check after run 1: written passed",
            ]
        );
        assert_eq!(vm.tasks[1].events, ["Check before the first run: deployed still running: CI pending"]);
    }

    #[test]
    fn a_stop_reads_as_stopped_and_an_empty_detail_adds_nothing() {
        let task = TaskRunView {
            task: "t".into(),
            rounds: vec![kiln_api::Round { round: 1, outcome: "stop".into(), detail: String::new() }],
            checks: vec![],
            guards: vec![],
        };
        assert_eq!(events(&task), ["Run 1: stopped"]);
    }

    #[test]
    fn an_unknown_run_is_the_answer_not_a_failed_poll() {
        let mut feed = Feed::<Run>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let page_ = page(&feed);
        assert_eq!(page_.state, RunState::NotFound { back: "#/overview".into() });
        assert_eq!(page_.notice, None);
        assert_eq!(page(&Feed::default()).state, RunState::Loading);
    }

    #[test]
    fn the_project_link_opens_its_product_s_board() {
        let vm = RunVm::from_api(&crate::ui::run::sample::run());
        assert_eq!(vm.project, Some(("Cityloom · cityloom".to_string(), "#/pipeline/Cityloom".to_string())));
    }
}
