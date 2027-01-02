//! The Activity view-model: plain strings, no DOM.

use kiln_api::{ActionRow, Activity, AgentState, AttemptOutcome};

use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::{Route, encode};
use crate::ui::shared::strings;
use crate::ui::shared::time::{date_hhmm, duration, hhmmss};

/// What the activity screen shows for its feed's current state. The actions are kept apart from the rest so that their
/// list can be updated row by row.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityPage {
    /// The poll-failure notice, if the newest poll failed.
    pub notice: Option<String>,
    /// Present when the page has gone too long without a good poll.
    pub warning: Option<&'static str>,
    pub state: ActivityState,
    /// Oldest first.
    pub actions: Vec<ActionLine>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActivityState {
    /// No good poll yet.
    Loading,
    /// The API said 404 and nothing was ever shown.
    NotFound {
        back: String,
    },
    Ready(ActivityHead),
}

/// What is said about the run above its actions.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityHead {
    pub issue: String,
    pub station: String,
    pub state: &'static str,
    /// When the run started, with its date: the actions' times have none.
    pub started: String,
    pub last_action: Option<String>,
    /// Why what is listed is not everything the run did.
    pub notes: Vec<String>,
    /// Present when there is nothing to list and no note says why.
    pub empty: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActionLine {
    /// With `at`, what tells this action from the run's others.
    pub seq: u32,
    pub at: i64,
    /// "14:02:11" (local time).
    pub time: String,
    pub tool: String,
    /// Empty for a tool that is only named.
    pub text: String,
}

/// The API path of one station run; the issue and station are percent-encoded.
pub fn activity_path(issue: &str, station: &str, started_at: i64) -> String {
    format!("/api/agent/{}/{}/{started_at}", encode(issue), encode(station))
}

/// `started_at` is the run's start, which its address carries.
pub fn page(feed: &Feed<Activity>, started_at: i64) -> ActivityPage {
    let state = match feed.data() {
        Some(activity) => ActivityState::Ready(head(activity, started_at)),
        None if feed.not_found() => ActivityState::NotFound { back: Route::Overview.href() },
        None => ActivityState::Loading,
    };
    // A 404 before any data is the answer, not a failed poll.
    let notice = if matches!(state, ActivityState::NotFound { .. }) { None } else { feed.notice() };
    ActivityPage {
        notice,
        warning: feed.aged().then_some(strings::ACTIVITY_OLD.en),
        state,
        actions: feed.data().map_or_else(Vec::new, |activity| activity.actions.iter().map(line).collect()),
    }
}

fn head(activity: &Activity, started_at: i64) -> ActivityHead {
    let mut notes = Vec::new();
    if activity.withheld {
        notes.push(strings::WITHHELD.en.to_string());
    }
    if activity.capped {
        notes.push(strings::CAPPED.en.to_string());
    }
    if activity.earlier_not_shown > 0 {
        let count = activity.earlier_not_shown;
        notes.push(strings::plural(count, strings::EARLIER_ONE_NOT_SHOWN, strings::EARLIER_NOT_SHOWN).fill("count", &count.to_string()));
    }
    ActivityHead {
        issue: activity.issue.clone(),
        station: crate::display_name(&activity.station).into(),
        state: state_word(activity.state),
        started: strings::STARTED.fill("time", &date_hhmm(started_at)),
        last_action: activity.last_action_age_secs.map(|secs| strings::LAST_ACTION.fill("time", &duration(secs))),
        empty: (activity.actions.is_empty() && notes.is_empty()).then_some(strings::NO_ACTIONS.en),
        notes,
    }
}

fn state_word(state: AgentState) -> &'static str {
    let text = match state {
        AgentState::Running => strings::STATE_RUNNING,
        AgentState::Unknown => strings::STATE_INTERRUPTED,
        AgentState::Ended(AttemptOutcome::Succeeded) => strings::STATE_SUCCEEDED,
        AgentState::Ended(AttemptOutcome::LimitReached) => strings::STATE_LIMIT_REACHED,
        AgentState::Ended(AttemptOutcome::LoginError) => strings::STATE_LOGIN_ERROR,
        AgentState::Ended(AttemptOutcome::Failed) => strings::STATE_FAILED,
        AgentState::Ended(AttemptOutcome::NoResult) => strings::STATE_NO_RESULT,
    };
    text.en
}

fn line(action: &ActionRow) -> ActionLine {
    ActionLine { seq: action.seq, at: action.at, time: hhmmss(action.at), tool: action.tool.clone(), text: action.text.clone() }
}

#[cfg(test)]
mod tests {
    use kiln_api::{Activity, AgentState, AttemptOutcome};

    use super::*;
    use crate::ui::activity::sample;
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::feed::{Feed, POLL_STALE_SECS};

    const STARTED: i64 = 1_709_215_200;

    fn feed(activity: &Activity) -> Feed<Activity> {
        let mut feed = Feed::<Activity>::default();
        feed.apply(Ok(serde_json::to_string(activity).unwrap()), 1_709_215_400);
        feed
    }

    fn head(page: &ActivityPage) -> &ActivityHead {
        match &page.state {
            ActivityState::Ready(head) => head,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_api_path_encodes_the_issue_and_the_station() {
        assert_eq!(activity_path("CLM-12", "implement", 100), "/api/agent/CLM-12/implement/100");
        assert_eq!(activity_path("batch 1/2?", "a#%", 100), "/api/agent/batch%201%2F2%3F/a%23%25/100");
    }

    #[test]
    fn actions_show_oldest_first_with_local_time_tool_and_text() {
        let page = page(&feed(&sample::activity()), STARTED);
        let lines: Vec<_> = page.actions.iter().map(|a| (a.time.as_str(), a.tool.as_str(), a.text.as_str())).collect();
        assert_eq!(lines, [("14:02:11", "Read", "crates/kiln-runtime/src/store/mod.rs"), ("14:02:19", "Bash", "cargo test -p kiln-runtime store::")]);
        let head = head(&page);
        assert_eq!((head.issue.as_str(), head.station.as_str(), head.state), ("CLM-12", "implement", "running"));
        assert!(head.notes.is_empty());
        assert_eq!(head.empty, None);
    }

    #[test]
    fn the_head_says_when_the_run_started_with_its_date() {
        assert_eq!(head(&page(&feed(&sample::activity()), STARTED)).started, "Started 2024-02-29 14:00");
    }

    #[test]
    fn each_state_has_its_word() {
        let ended = |outcome| AgentState::Ended(outcome);
        for (state, word) in [
            (AgentState::Running, "running"),
            (AgentState::Unknown, "interrupted"),
            (ended(AttemptOutcome::Succeeded), "succeeded"),
            (ended(AttemptOutcome::LimitReached), "limit reached"),
            (ended(AttemptOutcome::LoginError), "login error"),
            (ended(AttemptOutcome::Failed), "failed"),
            (ended(AttemptOutcome::NoResult), "no result"),
        ] {
            let mut activity = sample::activity();
            activity.state = state;
            assert_eq!(head(&page(&feed(&activity), STARTED)).state, word);
        }
    }

    #[test]
    fn withheld_capped_and_earlier_notes_are_said() {
        let mut activity = sample::activity();
        activity.withheld = true;
        activity.actions.clear();
        let page_ = page(&feed(&activity), STARTED);
        assert_eq!(head(&page_).notes, ["The credential scan refused this run\u{2019}s output, so its actions were removed."]);
        // The reason there is nothing to show is already said.
        assert_eq!(head(&page_).empty, None);

        let mut activity = sample::activity();
        activity.capped = true;
        activity.earlier_not_shown = 1200;
        assert_eq!(
            head(&page(&feed(&activity), STARTED)).notes,
            ["This run did more than is kept. Its later actions were not recorded.", "1200 earlier actions not shown",]
        );
    }

    #[test]
    fn one_earlier_action_is_said_in_the_singular() {
        let mut activity = sample::activity();
        for (count, note) in [(1, "1 earlier action not shown"), (2, "2 earlier actions not shown")] {
            activity.earlier_not_shown = count;
            assert_eq!(head(&page(&feed(&activity), STARTED)).notes, [note]);
        }
    }

    #[test]
    fn a_run_with_no_actions_says_so() {
        let mut activity = sample::activity();
        activity.actions.clear();
        activity.last_action_age_secs = None;
        let page = page(&feed(&activity), STARTED);
        assert_eq!(head(&page).empty, Some("No actions are recorded for this run."));
        assert_eq!(head(&page).last_action, None);
    }

    #[test]
    fn a_note_about_what_is_missing_replaces_the_no_actions_line() {
        let mut activity = sample::activity();
        activity.actions.clear();
        activity.capped = true;
        assert_eq!(head(&page(&feed(&activity), STARTED)).empty, None);
        activity.capped = false;
        activity.earlier_not_shown = 3;
        assert_eq!(head(&page(&feed(&activity), STARTED)).empty, None);
    }

    #[test]
    fn a_quiet_running_agent_shows_the_age_of_its_last_action() {
        let mut activity = sample::activity();
        activity.last_action_age_secs = Some(540);
        assert_eq!(head(&page(&feed(&activity), STARTED)).last_action.as_deref(), Some("last action 9 min 00 s ago"));
    }

    #[test]
    fn a_missing_run_says_so() {
        let mut feed = Feed::<Activity>::default();
        assert_eq!(page(&feed, STARTED).state, ActivityState::Loading);
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let page = page(&feed, STARTED);
        assert_eq!(page.state, ActivityState::NotFound { back: "#/overview".into() });
        assert_eq!((page.notice, page.warning), (None, None));
        assert!(page.actions.is_empty());
    }

    #[test]
    fn old_data_says_the_page_has_not_updated() {
        let mut feed = feed(&sample::activity());
        assert_eq!(page(&feed, STARTED).warning, None);
        feed.age(1_709_215_400 + POLL_STALE_SECS + 1);
        assert_eq!(page(&feed, STARTED).warning, Some("This page has not updated for a while. It may be old."));
    }
}
