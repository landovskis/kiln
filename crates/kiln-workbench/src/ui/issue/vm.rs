//! The Issue view-model: plain strings and flags, no DOM, and the hidden-test token flow as a state
//! machine. The token is never part of any state here: it is an argument of `request_report` only.

use std::fmt;

use kiln_api::{AttemptOutcome, Column, HiddenTestsAccess, Issue, RunEnd, RunSummary};
use serde::Deserialize;

use crate::ui::shared::api::{Api, ApiFailure};
use crate::ui::shared::banner::{Freshness, freshness};
use crate::ui::shared::feed::{Feed, UNREACHABLE};
use crate::ui::shared::router::{Route, encode};
use crate::ui::shared::runs::{PHASES, RunLineVm, column_heading, owner};
use crate::ui::shared::strings;
use crate::ui::shared::time::date_hhmm;

pub const NO_SUCH_ISSUE: &str = "No issue is called that.";
pub const HIDDEN_UNAVAILABLE: &str = "Hidden-test details are not available for this issue.";
pub const NOT_RECORDED: &str = "not recorded";
pub const UNKNOWN_STATE: &str = "unknown";
pub const NO_RESULT_NOTE: &str = "Not counted as a failed test.";
pub const HANDED_BACK: &str = "Handed back to a person.";
pub const ATTEMPT_COLUMNS: [&str; 5] = ["Finished", "Station", "Provider / Model", "Outcome", "Detail"];

pub const SHOW_DETAILS: &str = "Show hidden-test details";
pub const HIDE_DETAILS: &str = "Hide hidden-test details";
pub const TOKEN_LABEL: &str = "Hidden-test token";
pub const SUBMIT: &str = "Show";
pub const CHECKING: &str = "Checking the token.";
pub const EXPOSURE_WARNING: &str = "This is the judge's private report. Do not paste it into the writer's context or share it.";
pub const TOKEN_REFUSED: &str = "That token was not accepted.";
pub const NO_REPORT: &str = "No hidden-test report for this issue.";
pub const COULD_NOT_READ: &str = "Could not read the hidden-test details.";

/// What the issue screen shows for its feed's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct IssuePage {
    pub notice: Option<String>,
    pub state: IssueState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IssueState {
    /// No good poll yet.
    Loading,
    /// The API said 404 and nothing was ever shown.
    NotFound {
        back: String,
    },
    Ready(Box<IssueVm>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssueVm {
    pub stalled: bool,
    pub running: Option<String>,
    pub last_failure: Option<String>,
    pub title: Option<String>,
    /// The state word, or "unknown".
    pub state: String,
    pub freshness: Freshness,
    /// The five phases, each past, where the issue is, or ahead.
    pub phases: Vec<PhaseStep>,
    /// "Handed back to a person." while it waits for one.
    pub aside: Option<&'static str>,
    /// Its loop runs, newest first.
    pub runs: Vec<RunLineVm>,
    /// "2024-02-29 13:52 - Build loop - to build", newest first (local time).
    pub history: Vec<PastEvent>,
    pub attempts: Vec<AttemptRow>,
    pub deploy: Vec<PastEvent>,
    pub records_note: String,
}

/// One phase of the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseStep {
    pub name: &'static str,
    pub step: Step,
    pub completion: Option<Completion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    pub at: i64,
    pub minutes: i64,
}

impl Completion {
    pub fn label(self) -> String {
        match self.minutes {
            0 => "Just now".into(),
            m if m < 60 => format!("{m}m ago"),
            m if m < 1440 => format!("{}h ago", m / 60),
            m => format!("{}d ago", m / 1440),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Past,
    /// The phase the issue is in, or the last it reached before it was handed back.
    Here,
    Ahead,
}

impl Step {
    pub fn class(self) -> &'static str {
        match self {
            Step::Past => "chip phase past",
            Step::Here => "chip phase here",
            Step::Ahead => "chip phase ahead muted",
        }
    }
}

/// The strip for an issue whose places, newest first, fall in `columns`: a done issue has every phase past; any
/// other is at the newest phase its places reached.
fn phase_strip(columns: &[Column], runs: &[&RunSummary], now: i64) -> Vec<PhaseStep> {
    let done = columns.first() == Some(&Column::Done);
    let here = columns.iter().find_map(|c| PHASES.iter().position(|p| p == c));
    PHASES
        .iter()
        .enumerate()
        .map(|(i, &phase)| {
            let step = match here {
                _ if done => Step::Past,
                Some(h) if i < h => Step::Past,
                Some(h) if i == h => Step::Here,
                _ => Step::Ahead,
            };
            // Runs are newest first. Repeated placements are observations, not completion times.
            let completion = if step == Step::Past {
                runs.iter()
                    .find(|run| Column::of_phase(&run.phase) == Some(phase) && run.end == RunEnd::Finished)
                    .filter(|run| run.at <= now)
                    .map(|run| Completion { at: run.at, minutes: now.saturating_sub(run.at) / 60 })
            } else {
                None
            };
            PhaseStep { name: column_heading(phase), step, completion }
        })
        .collect()
}

/// Something that happened to the issue, and when (seconds since 1970).
#[derive(Debug, Clone, PartialEq)]
pub struct PastEvent {
    pub at: i64,
    pub what: String,
}

impl PastEvent {
    /// "2024-02-29 13:48".
    pub fn at_text(&self) -> String {
        date_hhmm(self.at)
    }

    /// The same for machines: "2024-02-29T13:48:00Z".
    pub fn at_machine(&self) -> String {
        crate::ui::shared::time::machine_time(self.at)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRow {
    pub time: String,
    pub station: String,
    pub provider: String,
    /// "not recorded" when the model is unknown.
    pub model: String,
    /// A word: Succeeded, Limit reached, Login error, Failed or No result.
    pub outcome: &'static str,
    pub detail: String,
    /// Said as plain text on a "No result" row only.
    pub note: Option<&'static str>,
    /// The attempt's activity page; a "No result" row comes from the judging source and has none.
    pub activity: Option<String>,
}

/// The API path of an issue; the key is percent-encoded.
pub fn issue_path(key: &str) -> String {
    format!("/api/issue/{}", encode(key))
}

/// The API path of an issue's hidden-test report. Never takes the token.
pub fn hidden_path(key: &str) -> String {
    format!("{}/hidden-tests", issue_path(key))
}

pub fn page(feed: &Feed<Issue>) -> IssuePage {
    let state = match feed.data().zip(feed.fetched_at()) {
        Some((issue, now)) => IssueState::Ready(Box::new(IssueVm::from_api(issue, now).aged(feed.aged()))),
        None if feed.not_found() => IssueState::NotFound { back: Route::Overview.href() },
        None => IssueState::Loading,
    };
    // A 404 before any data is the answer, not a failed poll.
    let notice = if matches!(state, IssueState::NotFound { .. }) { None } else { feed.notice() };
    IssuePage { notice, state }
}

/// Whether the hidden-test panel is wanted: `None` until there is an issue to ask about.
pub fn hidden_access(feed: &Feed<Issue>) -> Option<HiddenTestsAccess> {
    feed.data().map(|issue| issue.hidden_tests)
}

fn outcome(outcome: AttemptOutcome) -> &'static str {
    match outcome {
        AttemptOutcome::Succeeded => "Succeeded",
        AttemptOutcome::LimitReached => "Limit reached",
        AttemptOutcome::LoginError => "Login error",
        AttemptOutcome::Failed => "Failed",
        AttemptOutcome::NoResult => "No result",
    }
}

impl IssueVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> IssueVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(issue: &Issue, now: i64) -> IssueVm {
        let mut places: Vec<_> = issue.place_history.iter().collect();
        places.sort_by_key(|p| std::cmp::Reverse(p.at));
        let columns: Vec<_> = places.iter().map(|p| p.place.column()).collect();
        let mut runs: Vec<_> = issue.runs.iter().collect();
        runs.sort_by_key(|r| std::cmp::Reverse((r.at, r.id)));
        let mut attempts: Vec<_> = issue.attempts.iter().collect();
        attempts.sort_by_key(|a| a.ended_at);
        IssueVm {
            running: issue.running.clone(),
            stalled: issue.stalled,
            last_failure: issue.stalled_attempt.and_then(|index| issue.attempts.get(index)).map(|a| {
                let reason = crate::ui::shared::runs::failure_reason(&a.station, &a.detail);
                strings::LAST_FAILURE.fill_all(&[("time", &date_hhmm(a.ended_at)), ("station", crate::display_name(&a.station)), ("reason", &reason)])
            }),
            title: issue.title.clone(),
            state: if issue.stalled { strings::STALLED.en.into() } else { issue.state.clone().unwrap_or_else(|| UNKNOWN_STATE.to_string()) },
            freshness: freshness(&issue.fresh),
            phases: phase_strip(&columns, &runs, now),
            aside: (columns.first() == Some(&Column::HandedBack)).then_some(HANDED_BACK),
            runs: runs.into_iter().map(RunLineVm::from_api).collect(),
            history: places.iter().map(|p| PastEvent { at: p.at, what: format!("{} - {}", owner(p.owner), p.place.phrase()) }).collect(),
            attempts: attempts
                .into_iter()
                .map(|a| AttemptRow {
                    time: date_hhmm(a.ended_at),
                    station: crate::display_name(&a.station).into(),
                    provider: a.provider.clone(),
                    model: a.model.clone().unwrap_or_else(|| NOT_RECORDED.to_string()),
                    outcome: outcome(a.outcome),
                    detail: a.detail.clone(),
                    note: (a.outcome == AttemptOutcome::NoResult).then_some(NO_RESULT_NOTE),
                    activity: (a.outcome != AttemptOutcome::NoResult)
                        .then(|| Route::Agent { issue: issue.key.clone(), station: a.station.clone(), started_at: a.started_at }.href()),
                })
                .collect(),
            deploy: issue
                .deploy_actions
                .iter()
                .map(|d| PastEvent { at: d.at, what: if d.detail.is_empty() { d.action.clone() } else { format!("{} - {}", d.action, d.detail) } })
                .collect(),
            records_note: issue.records_note.clone(),
        }
    }
}

/// Where the hidden-test panel is. Holds the report while it is shown and nothing else: the token is
/// never part of it.
#[derive(Clone, PartialEq, Default)]
pub enum HiddenState {
    /// Nothing asked, nothing fetched.
    #[default]
    Closed,
    /// The token field is open; `message` says why it is open again.
    Asking {
        message: Option<&'static str>,
    },
    /// A request is in flight.
    Checking,
    Showing(String),
    /// The server has no report for this issue.
    NoReport,
}

impl fmt::Debug for HiddenState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HiddenState::Closed => f.write_str("Closed"),
            HiddenState::Asking { message } => f.debug_struct("Asking").field("message", message).finish(),
            HiddenState::Checking => f.write_str("Checking"),
            HiddenState::Showing(_) => f.write_str("Showing(<report not printed>)"),
            HiddenState::NoReport => f.write_str("NoReport"),
        }
    }
}

impl HiddenState {
    /// The button was pressed: open the token field.
    pub fn open(&mut self) {
        if *self == HiddenState::Closed {
            *self = HiddenState::Asking { message: None };
        }
    }

    /// Closing drops the report and anything said.
    pub fn close(&mut self) {
        // Not while a request runs: its answer would have nowhere to land and no way to be dropped.
        if *self != HiddenState::Checking {
            *self = HiddenState::Closed;
        }
    }

    /// The token was submitted: true when a request should start (only from the open field).
    pub fn begin(&mut self) -> bool {
        let asking = matches!(self, HiddenState::Asking { .. });
        if asking {
            *self = HiddenState::Checking;
        }
        asking
    }

    /// The request ended. Ignored unless one was in flight.
    pub fn finish(&mut self, result: Result<String, ApiFailure>) {
        if *self != HiddenState::Checking {
            return;
        }
        // Only fixed words are ever shown for a failure: nothing the server said is repeated.
        let ask_again = |message| HiddenState::Asking { message: Some(message) };
        *self = match result {
            Ok(body) => match serde_json::from_str::<ReportBody>(&body) {
                Ok(parsed) => HiddenState::Showing(parsed.report),
                Err(_) => ask_again(COULD_NOT_READ),
            },
            Err(ApiFailure::Status(401)) => ask_again(TOKEN_REFUSED),
            Err(ApiFailure::Status(404)) => HiddenState::NoReport,
            Err(ApiFailure::Unreachable | ApiFailure::Busy) => ask_again(UNREACHABLE),
            Err(ApiFailure::Status(_) | ApiFailure::Malformed) => ask_again(COULD_NOT_READ),
        };
    }
}

/// An empty field is not sent.
pub fn can_submit(token: &str) -> bool {
    !token.is_empty()
}

/// Where the panel's state lives. `None` from `update` means it is gone (its owner was disposed),
/// so a late answer has nowhere to land.
pub trait StateCell {
    fn with_state<R>(&self, f: impl FnOnce(&mut HiddenState) -> R) -> Option<R>;
}

impl StateCell for std::cell::RefCell<HiddenState> {
    fn with_state<R>(&self, f: impl FnOnce(&mut HiddenState) -> R) -> Option<R> {
        Some(f(&mut self.borrow_mut()))
    }
}

/// The whole submit step. `take_token` reads the field AND empties it in one step; it is called
/// before anything else, so the field is clear before the request is sent. The token is then only
/// this function's local and the argument of the one request; it is dropped when that ends.
pub async fn submit<A: Api, S: StateCell>(api: &A, key: &str, state: &S, take_token: impl FnOnce() -> String) {
    let token = take_token();
    if !can_submit(&token) || !state.with_state(HiddenState::begin).unwrap_or(false) {
        return;
    }
    let result = request_report(api, key, &token).await;
    drop(token);
    // Ignored (by `finish`, or because the state is gone) unless this request is still the one waited for.
    let _ = state.with_state(|s| s.finish(result));
}

/// Asks for the report. The token is this call's argument and goes only into the request's header.
pub async fn request_report<A: Api>(api: &A, key: &str, token: &str) -> Result<String, ApiFailure> {
    api.get_json_with_bearer(&hidden_path(key), token).await
}

/// What the panel shows for a `HiddenState`.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelVm {
    /// The button that opens the field (only while closed).
    pub open: Option<&'static str>,
    pub form: Option<FormVm>,
    pub busy: Option<&'static str>,
    /// Why the field is open again when the token is not at fault, or that there is no report.
    pub message: Option<&'static str>,
    pub report: Option<ReportVm>,
    /// The button that closes the panel.
    pub close: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormVm {
    pub label: &'static str,
    pub submit: &'static str,
    /// What is wrong with the token that was sent, said at the field.
    pub error: Option<&'static str>,
}

/// The judge's private report. Never printed by `Debug`.
#[derive(Clone, PartialEq)]
pub struct ReportVm {
    pub warning: &'static str,
    pub text: String,
}

impl fmt::Debug for ReportVm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReportVm(<not printed>)")
    }
}

pub fn panel(state: &HiddenState) -> PanelVm {
    let none = PanelVm { open: None, form: None, busy: None, message: None, report: None, close: None };
    match state {
        HiddenState::Closed => PanelVm { open: Some(SHOW_DETAILS), ..none },
        HiddenState::Asking { message } => {
            let (error, message) = if *message == Some(TOKEN_REFUSED) { (*message, None) } else { (None, *message) };
            PanelVm { form: Some(FormVm { label: TOKEN_LABEL, submit: SUBMIT, error }), message, close: Some(HIDE_DETAILS), ..none }
        }
        HiddenState::Checking => PanelVm { busy: Some(CHECKING), ..none },
        HiddenState::Showing(text) => PanelVm { report: Some(ReportVm { warning: EXPOSURE_WARNING, text: text.clone() }), close: Some(HIDE_DETAILS), ..none },
        HiddenState::NoReport => PanelVm { message: Some(NO_REPORT), close: Some(HIDE_DETAILS), ..none },
    }
}

#[derive(Deserialize)]
struct ReportBody {
    report: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::issue::sample::{self, HOSTILE, TOKEN};
    use crate::ui::shared::testing::{FakeApi, block_on};
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll, Waker};

    fn feed_of(issue: &Issue) -> Feed<Issue> {
        let mut feed = Feed::<Issue>::default();
        feed.apply(Ok(serde_json::to_string(issue).unwrap()), 1_709_214_800);
        feed
    }

    fn ready(issue: &Issue) -> IssueVm {
        match page(&feed_of(issue)).state {
            IssueState::Ready(vm) => *vm,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn paths_encode_the_key_and_never_hold_a_token() {
        assert_eq!(issue_path("CLM-904"), "/api/issue/CLM-904");
        assert_eq!(hidden_path("CLM-904"), "/api/issue/CLM-904/hidden-tests");
        assert_eq!(hidden_path("a b/c"), "/api/issue/a%20b%2Fc/hidden-tests");
        assert_eq!(Route::Issue("CLM-904".into()).href(), "#/issue/CLM-904");
    }

    #[test]
    fn the_header_has_title_and_state() {
        let vm = ready(&sample::issue());
        assert_eq!(vm.title.as_deref(), Some("Widen the street editor"));
        assert_eq!(vm.state, "implementing");
        let mut i = sample::issue();
        i.state = None;
        i.title = None;
        let vm = ready(&i);
        assert_eq!((vm.state.as_str(), vm.title), ("unknown", None));
    }

    fn said(events: &[PastEvent]) -> Vec<String> {
        events.iter().map(|e| format!("{} - {}", e.at_text(), e.what)).collect()
    }

    #[test]
    fn a_past_event_gives_its_time_to_machines_too() {
        assert_eq!(PastEvent { at: 1_709_214_480, what: String::new() }.at_machine(), "2024-02-29T13:48:00Z");
    }

    #[test]
    fn the_place_history_is_newest_first_with_local_time_owner_and_place() {
        let vm = ready(&sample::issue());
        assert_eq!(
            said(&vm.history),
            ["2024-02-29 13:40 - Build loop - to build", "2024-02-29 13:06 - Intake loop - triaged, to plan", "2024-02-29 12:33 - Intake loop - to triage"]
        );
    }

    #[test]
    fn the_strip_shows_where_the_issue_is_among_the_phases() {
        let steps = |columns: &[Column]| phase_strip(columns, &[], 0).iter().map(|s| s.step).collect::<Vec<_>>();
        use Step::{Ahead, Here, Past};
        assert_eq!(steps(&[Column::Build, Column::Intake]), [Past, Past, Here, Ahead, Ahead]);
        assert_eq!(steps(&[Column::Plan, Column::Intake]), [Past, Here, Ahead, Ahead, Ahead]);
        assert_eq!(steps(&[Column::Done, Column::Deploy]), [Past, Past, Past, Past, Past]);
        assert_eq!(steps(&[Column::HandedBack, Column::Merge, Column::Build]), [Past, Past, Past, Here, Ahead]);
        assert_eq!(steps(&[]), [Ahead, Ahead, Ahead, Ahead, Ahead]);
        let vm = ready(&sample::issue());
        let names: Vec<_> = vm.phases.iter().map(|s| s.name).collect();
        assert_eq!(names, ["Intake", "Plan", "Build", "Integrate", "Deploy"]);
        assert_eq!(vm.phases[2].step, Here);
        assert_eq!(vm.aside, None);
        let mut i = sample::issue();
        i.place_history.push(kiln_api::PlacePoint { at: 1_709_215_000, place: kiln_api::PlaceName::WaitingForPerson, owner: kiln_api::Owner::None });
        assert_eq!(ready(&i).aside, Some("Handed back to a person."));
    }

    #[test]
    fn only_completed_phases_show_the_latest_finished_run_and_age_on_refresh() {
        let mut issue = sample::issue();
        let now = 1_709_214_800;
        let mut run = issue.runs[0].clone();
        run.at = now - 125;
        issue.runs.push(run.clone());
        run.phase = "implement".into();
        issue.runs.push(run.clone());
        let mut feed = feed_of(&issue);
        let ages = |feed: &Feed<Issue>| {
            let IssueState::Ready(vm) = page(feed).state else { panic!() };
            vm.phases.into_iter().filter_map(|p| p.completion.map(|c| (p.name, c.label()))).collect::<Vec<_>>()
        };
        assert_eq!(ages(&feed), [("Intake", "2m ago".to_string())]);
        feed.apply(Ok(serde_json::to_string(&issue).unwrap()), now + 60);
        assert_eq!(ages(&feed), [("Intake", "3m ago".to_string())]);
        issue.place_history.push(kiln_api::PlacePoint { at: now, place: kiln_api::PlaceName::Closed, owner: kiln_api::Owner::None });
        let vm = ready(&issue);
        assert_eq!(vm.phases[2].completion.unwrap().at, run.at);
        assert!(vm.phases[1].completion.is_none());
        assert!(vm.phases[4].completion.is_none());
    }

    #[test]
    fn completion_badges_use_compact_units() {
        for (minutes, expected) in [(0, "Just now"), (59, "59m ago"), (60, "1h ago"), (1440, "1d ago")] {
            assert_eq!(Completion { at: 0, minutes }.label(), expected);
        }
    }

    #[test]
    fn runs_are_newest_first_and_link_to_their_run() {
        let vm = ready(&sample::issue());
        let lines: Vec<_> = vm.runs.iter().map(|r| (r.text.as_str(), r.href.as_str())).collect();
        assert_eq!(lines, [("Build run: blocked at review: reviewed not passed (two findings)", "#/run/8"), ("Intake run: finished", "#/run/5")]);
        let mut i = sample::issue();
        i.runs.clear();
        assert!(ready(&i).runs.is_empty());
    }

    #[test]
    fn attempts_use_words_and_a_missing_model_says_so() {
        let vm = ready(&sample::issue());
        let outcomes: Vec<_> = vm.attempts.iter().map(|a| a.outcome).collect();
        assert_eq!(outcomes, ["Succeeded", "Limit reached", "Login error", "Failed", "No result"]);
        assert_eq!(vm.attempts[0].time, "2024-02-29 13:41");
        assert_eq!(vm.attempts[1].model, "not recorded");
        assert_eq!(vm.attempts[0].model, "sonnet");
        assert!(vm.attempts[..4].iter().all(|a| a.note.is_none()));
        assert_eq!(vm.attempts[4].note, Some("Not counted as a failed test."));
        assert_eq!(vm.attempts[4].detail, "the judge gave no result (timed out), try 2 of 3");
    }

    #[test]
    fn deploy_actions_say_time_action_and_detail() {
        let vm = ready(&sample::issue());
        assert_eq!(said(&vm.deploy), ["2024-02-29 13:48 - watch - deploy to staging"]);
        let mut i = sample::issue();
        i.deploy_actions[0].detail.clear();
        assert_eq!(said(&ready(&i).deploy), ["2024-02-29 13:48 - watch"]);
    }

    #[test]
    fn an_unknown_issue_is_the_answer_not_a_failed_poll() {
        let mut feed = Feed::<Issue>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let page = page(&feed);
        assert_eq!(page.state, IssueState::NotFound { back: "#/overview".into() });
        assert_eq!(page.notice, None);
        assert_eq!(hidden_access(&feed), None);
    }

    #[test]
    fn loading_and_a_failed_first_poll_show_a_notice() {
        let page_ = page(&Feed::default());
        assert_eq!((page_.state, page_.notice), (IssueState::Loading, None));
        let mut feed = Feed::<Issue>::default();
        feed.apply(Err(ApiFailure::Unreachable), 1);
        assert!(page(&feed).notice.is_some());
    }

    #[test]
    fn the_panel_is_wanted_only_when_a_token_is_needed() {
        let mut i = sample::issue();
        assert_eq!(hidden_access(&feed_of(&i)), Some(HiddenTestsAccess::NeedsToken));
        i.hidden_tests = HiddenTestsAccess::Unavailable;
        assert_eq!(hidden_access(&feed_of(&i)), Some(HiddenTestsAccess::Unavailable));
    }

    fn run(state: &mut HiddenState, api: &FakeApi, token: &str) {
        assert!(state.begin());
        let result = block_on(request_report(api, "CLM-904", token));
        state.finish(result);
    }

    fn report_json(text: &str) -> String {
        serde_json::json!({ "report": text }).to_string()
    }

    #[test]
    fn a_closed_panel_opens_asks_and_closing_clears_the_report() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(report_json("the judge says no")));
        let mut state = HiddenState::default();
        assert_eq!(state, HiddenState::Closed);
        assert!(!state.begin(), "nothing to submit before it is opened");
        state.open();
        assert_eq!(state, HiddenState::Asking { message: None });
        run(&mut state, &api, TOKEN);
        assert_eq!(state, HiddenState::Showing("the judge says no".into()));
        state.close();
        assert_eq!(state, HiddenState::Closed);
        assert!(!format!("{state:?}").contains("judge"));
    }

    #[test]
    fn the_request_goes_to_the_hidden_path_with_a_bearer_header() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(report_json("r")));
        let mut state = HiddenState::default();
        state.open();
        run(&mut state, &api, TOKEN);
        assert_eq!(*api.bearer_calls.borrow(), [("/api/issue/CLM-904/hidden-tests".to_string(), format!("Bearer {TOKEN}"))]);
        assert_eq!(*api.asked.borrow(), ["/api/issue/CLM-904/hidden-tests"]);
    }

    #[test]
    fn each_failure_has_its_own_fixed_words_and_keeps_the_field_unless_there_is_no_report() {
        let cases = [
            (ApiFailure::Status(401), HiddenState::Asking { message: Some(TOKEN_REFUSED) }),
            (ApiFailure::Status(404), HiddenState::NoReport),
            (ApiFailure::Unreachable, HiddenState::Asking { message: Some(UNREACHABLE) }),
            (ApiFailure::Busy, HiddenState::Asking { message: Some(UNREACHABLE) }),
            (ApiFailure::Status(500), HiddenState::Asking { message: Some(COULD_NOT_READ) }),
            (ApiFailure::Status(403), HiddenState::Asking { message: Some(COULD_NOT_READ) }),
            (ApiFailure::Malformed, HiddenState::Asking { message: Some(COULD_NOT_READ) }),
        ];
        for (failure, want) in cases {
            let mut state = HiddenState::default();
            state.open();
            assert!(state.begin());
            assert_eq!(state, HiddenState::Checking);
            state.finish(Err(failure.clone()));
            assert_eq!(state, want, "{failure:?}");
        }
        let mut state = HiddenState::default();
        state.open();
        assert!(state.begin());
        state.finish(Ok("<html>not json</html>".into()));
        assert_eq!(state, HiddenState::Asking { message: Some(COULD_NOT_READ) });
    }

    #[test]
    fn a_late_answer_after_closing_is_ignored_and_a_second_submit_does_not_start() {
        let mut state = HiddenState::default();
        state.open();
        assert!(state.begin());
        assert!(!state.begin(), "one request at a time");
        state.finish(Ok(report_json("first")));
        state.close();
        state.finish(Ok(report_json("late")));
        assert_eq!(state, HiddenState::Closed);
    }

    #[test]
    fn an_empty_token_is_not_sent() {
        assert!(!can_submit(""));
        assert!(can_submit(TOKEN));
    }

    #[test]
    fn debug_never_prints_the_report() {
        let showing = HiddenState::Showing(format!("{HOSTILE} private"));
        for text in [format!("{showing:?}"), format!("{showing:#?}"), format!("{:?}", panel(&showing)), format!("{:#?}", panel(&showing))] {
            assert!(!text.contains("private") && !text.contains(HOSTILE), "{text}");
        }
        assert!(format!("{showing:?}").contains("Showing"));
    }

    #[test]
    fn the_panel_vm_for_each_state() {
        let closed = panel(&HiddenState::Closed);
        assert_eq!((closed.open, closed.form.is_some(), closed.report.is_some(), closed.close), (Some("Show hidden-test details"), false, false, None));
        let asking = panel(&HiddenState::Asking { message: Some(TOKEN_REFUSED) });
        assert_eq!(asking.form, Some(FormVm { label: "Hidden-test token", submit: "Show", error: Some("That token was not accepted.") }));
        assert_eq!((asking.open, asking.message, asking.close), (None, None, Some("Hide hidden-test details")));
        let down = panel(&HiddenState::Asking { message: Some(UNREACHABLE) });
        assert_eq!((down.message, down.form.unwrap().error), (Some(UNREACHABLE), None), "only a refused token is the field's error");
        let checking = panel(&HiddenState::Checking);
        assert_eq!((checking.busy, checking.form.is_some(), checking.close), (Some("Checking the token."), false, None));
        let showing = panel(&HiddenState::Showing("text".into()));
        assert_eq!(showing.report, Some(ReportVm { warning: EXPOSURE_WARNING, text: "text".into() }));
        assert_eq!(showing.close, Some("Hide hidden-test details"));
        let none = panel(&HiddenState::NoReport);
        assert_eq!((none.message, none.report.is_some()), (Some("No hidden-test report for this issue."), false));
    }

    // The submit step, driven through the fake port.

    fn asking() -> RefCell<HiddenState> {
        let state = RefCell::new(HiddenState::default());
        state.borrow_mut().open();
        state
    }

    fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn issue_answers(api: &FakeApi, n: usize) {
        for _ in 0..n {
            api.answers.borrow_mut().push_back(Ok(serde_json::to_string(&sample::issue()).unwrap()));
        }
    }

    #[test]
    fn loading_and_polling_never_ask_for_the_hidden_tests() {
        let api = FakeApi::default();
        issue_answers(&api, 6);
        let state = RefCell::new(HiddenState::default());
        let mut feed = Feed::<Issue>::default();
        for now in 0..6 {
            feed.apply(block_on(api.get_json(&issue_path("CLM-904"))), now);
        }
        assert_eq!(*api.asked.borrow(), vec!["/api/issue/CLM-904"; 6]);
        assert!(api.bearer_calls.borrow().is_empty());
        assert_eq!(*state.borrow(), HiddenState::Closed);
    }

    #[test]
    fn a_poll_while_the_report_is_open_refetches_only_the_issue() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(report_json("findings")));
        let state = asking();
        block_on(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
        issue_answers(&api, 3);
        let mut feed = Feed::<Issue>::default();
        for now in 0..3 {
            feed.apply(block_on(api.get_json(&issue_path("CLM-904"))), now);
        }
        let asked = api.asked.borrow();
        assert_eq!(asked.iter().filter(|p| p.ends_with("/hidden-tests")).count(), 1, "{asked:?}");
        assert_eq!(asked[1..], vec!["/api/issue/CLM-904"; 3]);
        assert_eq!(api.bearer_calls.borrow().len(), 1);
        assert_eq!(*state.borrow(), HiddenState::Showing("findings".into()), "polls leave the open report alone");
    }

    #[test]
    fn a_submit_clears_the_input_before_it_sends_and_makes_exactly_one_bearer_call() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(report_json("r")));
        let state = asking();
        block_on(submit(&api, "CLM-904", &state, || {
            api.events.borrow_mut().push("input cleared".to_string());
            TOKEN.to_string()
        }));
        assert_eq!(*api.events.borrow(), ["input cleared", "request sent"]);
        assert_eq!(*api.bearer_calls.borrow(), [("/api/issue/CLM-904/hidden-tests".to_string(), format!("Bearer {TOKEN}"))]);
        assert_eq!(*state.borrow(), HiddenState::Showing("r".into()));
    }

    #[test]
    fn a_second_submit_while_checking_makes_no_call() {
        let api = FakeApi::default();
        api.hold.set(true);
        api.answers.borrow_mut().push_back(Ok(report_json("r")));
        let state = asking();
        let mut first = pin!(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
        assert!(poll(first.as_mut()).is_pending());
        assert_eq!(*state.borrow(), HiddenState::Checking);
        // The field is emptied even then, but nothing is sent.
        let cleared = Cell::new(false);
        block_on(submit(&api, "CLM-904", &state, || {
            cleared.set(true);
            "another".to_string()
        }));
        assert!(cleared.get());
        assert_eq!(api.bearer_calls.borrow().len(), 1);
        api.hold.set(false);
        assert!(poll(first.as_mut()).is_ready());
        assert_eq!(*state.borrow(), HiddenState::Showing("r".into()));
    }

    #[test]
    fn a_late_200_does_not_repopulate_a_closed_panel() {
        let api = FakeApi::default();
        api.hold.set(true);
        api.answers.borrow_mut().push_back(Ok(report_json("late secret")));
        let state = asking();
        let mut request = pin!(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
        assert!(poll(request.as_mut()).is_pending());
        // Closing is refused while a request is out...
        state.borrow_mut().close();
        assert_eq!(*state.borrow(), HiddenState::Checking);
        // ...and if the panel is dropped some other way (leaving the screen), the answer finds it closed.
        *state.borrow_mut() = HiddenState::Closed;
        api.hold.set(false);
        assert!(poll(request.as_mut()).is_ready());
        assert_eq!(*state.borrow(), HiddenState::Closed);
    }

    #[test]
    fn a_401_then_a_retry_works_and_an_empty_field_sends_nothing() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Err(ApiFailure::Status(401)));
        api.answers.borrow_mut().push_back(Ok(report_json("findings")));
        let state = asking();
        block_on(submit(&api, "CLM-904", &state, || "wrong".to_string()));
        assert_eq!(*state.borrow(), HiddenState::Asking { message: Some(TOKEN_REFUSED) });
        block_on(submit(&api, "CLM-904", &state, String::new));
        assert_eq!(api.bearer_calls.borrow().len(), 1, "an empty field is not sent");
        assert_eq!(*state.borrow(), HiddenState::Asking { message: Some(TOKEN_REFUSED) });
        block_on(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
        assert_eq!(*state.borrow(), HiddenState::Showing("findings".into()));
        assert_eq!(api.bearer_calls.borrow()[1].1, format!("Bearer {TOKEN}"));
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::ui::shared::banner::AGED_WARNING;
        use crate::ui::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::issue()).unwrap()), 1_000);
        assert_eq!(
            match page(&feed).state {
                IssueState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            None
        );
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(
            match page(&feed).state {
                IssueState::Ready(vm) => vm.freshness,
                other => panic!("{other:?}"),
            }
            .warning,
            Some(AGED_WARNING)
        );
    }
}
