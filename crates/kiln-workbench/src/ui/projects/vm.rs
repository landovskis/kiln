//! What the Projects screen says, and what a click does. No DOM here.

use std::collections::BTreeMap;
use std::future::Future;

use kiln_api::{PauseState, ProjectRow, Projects};
use leptos::prelude::*;

use crate::ui::shared::api::{Api, ApiFailure};
use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::encode;
use crate::ui::shared::strings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectsPage {
    /// Why the newest poll failed.
    pub notice: Option<String>,
    /// `None` until the first good reading.
    pub groups: Option<Vec<Group>>,
}

/// The projects of one product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub product: String,
    pub rows: Vec<Row>,
}

/// One project and the change its button makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub status: &'static str,
    pub action: &'static str,
    /// Where the button posts, and what.
    pub path: String,
    pub body: String,
    /// What to ask before posting, for a change that can spend money.
    pub confirm: Option<String>,
}

/// What came of a click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The person said no: nothing was sent.
    Declined,
    Saved,
    Failed(&'static str),
}

pub fn page(feed: &Feed<Projects>) -> ProjectsPage {
    ProjectsPage { notice: feed.notice(), groups: feed.data().map(|data| groups(&data.projects)) }
}

fn groups(projects: &[ProjectRow]) -> Vec<Group> {
    let mut products: BTreeMap<&str, Vec<Row>> = BTreeMap::new();
    for project in projects {
        products.entry(&project.product).or_default().push(row(project));
    }
    products.into_iter().map(|(product, rows)| Group { product: product.to_string(), rows }).collect()
}

fn row(project: &ProjectRow) -> Row {
    let (status, action, confirm) = if project.paused {
        (strings::PROJECT_PAUSED, strings::RESUME, Some(strings::CONFIRM_RESUME.fill("name", &project.name)))
    } else {
        (strings::PROJECT_RUNNING, strings::PAUSE, None)
    };
    Row {
        name: project.name.clone(),
        status: status.en,
        action: action.en,
        path: format!("/api/project/{}/pause", encode(&project.id)),
        body: serde_json::to_string(&PauseState { paused: !project.paused }).expect("a flag is JSON"),
        confirm,
    }
}

/// The accessible name of `row`'s button: what it does, to which project.
pub fn button_name(row: &Row) -> String {
    // The name goes in last, so that one with braces in it is left as it is.
    strings::ACTION_NAMED.en.replace("{action}", row.action).replace("{name}", &row.name)
}

pub fn failure_text(failure: &ApiFailure) -> &'static str {
    match failure {
        ApiFailure::Busy => strings::CHANGE_BUSY.en,
        ApiFailure::Status(409) => strings::CHANGE_NOT_RECORDED.en,
        _ => strings::CHANGE_FAILED.en,
    }
}

/// Makes the change of `row`'s button, asking `confirm` first when the row has a question.
pub async fn change(api: &impl Api, row: &Row, confirm: impl FnOnce(&str) -> bool) -> Outcome {
    if row.confirm.as_deref().is_some_and(|question| !confirm(question)) {
        return Outcome::Declined;
    }
    match api.post_json(&row.path, &row.body).await {
        Ok(_) => Outcome::Saved,
        Err(failure) => Outcome::Failed(failure_text(&failure)),
    }
}

/// A click on `row`'s button. `None`, and nothing changes, while another request is out. Otherwise `busy` is set and the
/// old `failure` cleared at once, and the future that is returned does the rest.
pub fn click<A: Api>(
    api: &A,
    row: Row,
    confirm: impl FnOnce(&str) -> bool,
    busy: RwSignal<bool>,
    failure: RwSignal<Option<&'static str>>,
    refresh: impl FnOnce(),
) -> Option<impl Future<Output = ()>> {
    if busy.get_untracked() {
        return None;
    }
    busy.set(true);
    failure.set(None);
    Some(async move {
        let outcome = change(api, &row, confirm).await;
        if outcome != Outcome::Declined {
            // After a failure too: a request that got no answer may still have been carried out.
            refresh();
        }
        // The screen may be gone by the time the answer comes: hence `try_set`.
        if let Outcome::Failed(text) = outcome {
            let _ = failure.try_set(Some(text));
        }
        let _ = busy.try_set(false);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::shared::testing::{FakeApi, block_on};
    use kiln_api::ProjectRow;

    fn project(id: &str, name: &str, product: &str, paused: bool) -> ProjectRow {
        ProjectRow { id: id.into(), name: name.into(), product: product.into(), paused }
    }

    fn loaded(projects: Vec<ProjectRow>) -> Feed<Projects> {
        let mut feed = Feed::<Projects>::default();
        feed.apply(Ok(serde_json::to_string(&Projects { projects }).unwrap()), 100);
        feed
    }

    fn only_row(project: ProjectRow) -> Row {
        page(&loaded(vec![project])).groups.unwrap().remove(0).rows.remove(0)
    }

    #[test]
    fn a_running_project_can_be_paused_without_being_asked() {
        let row = only_row(project("p1", "web", "Shop", false));
        assert_eq!((row.name.as_str(), row.status, row.action), ("web", "Running", "Pause"));
        assert_eq!(row.path, "/api/project/p1/pause");
        assert_eq!(row.body, r#"{"paused":true}"#);
        assert_eq!(row.confirm, None);
    }

    #[test]
    fn resuming_a_paused_project_asks_first() {
        let row = only_row(project("p1", "web", "Shop", true));
        assert_eq!((row.status, row.action), ("Paused", "Resume"));
        assert_eq!(row.body, r#"{"paused":false}"#);
        assert_eq!(row.confirm.as_deref(), Some("Resume web? Kiln may start work on it, which spends API credit."));
    }

    #[test]
    fn a_button_s_name_says_the_action_and_the_project() {
        assert_eq!(button_name(&only_row(project("p1", "web", "Shop", false))), "Pause web");
        assert_eq!(button_name(&only_row(project("p1", "{action}", "Shop", true))), "Resume {action}");
    }

    #[test]
    fn the_id_is_percent_encoded_in_the_path() {
        let row = only_row(project("a/b ?#", "web", "Shop", false));
        assert_eq!(row.path, "/api/project/a%2Fb%20%3F%23/pause");
    }

    #[test]
    fn groups_come_in_product_order_and_rows_in_the_order_given() {
        let page = page(&loaded(vec![project("1", "b", "Shop", false), project("2", "z", "Kiln", false), project("3", "a", "Shop", false)]));
        let groups: Vec<_> = page.groups.unwrap().into_iter().map(|g| (g.product, g.rows.into_iter().map(|r| r.name).collect::<Vec<_>>())).collect();
        assert_eq!(groups, [("Kiln".to_string(), vec!["z".to_string()]), ("Shop".to_string(), vec!["b".to_string(), "a".to_string()])]);
    }

    #[test]
    fn nothing_loaded_is_not_the_same_as_no_projects() {
        assert_eq!(page(&Feed::default()).groups, None);
        assert_eq!(page(&loaded(vec![])).groups, Some(vec![]));
    }

    #[test]
    fn a_failed_poll_is_noticed_and_the_rows_stay() {
        let mut feed = loaded(vec![project("p1", "web", "Shop", false)]);
        feed.apply(Err(ApiFailure::Unreachable), 105);
        let page = page(&feed);
        assert!(page.notice.is_some());
        assert_eq!(page.groups.unwrap().len(), 1);
    }

    #[test]
    fn each_failure_says_what_happened() {
        assert_eq!(failure_text(&ApiFailure::Busy), "The store is busy. Nothing changed; try again.");
        assert_eq!(
            failure_text(&ApiFailure::Status(409)),
            "Nothing is recorded yet. Start a kiln-runtime daemon of this version (upgrade and restart an older one). It records the projects after its first live run of a loop."
        );
        for other in [ApiFailure::Unreachable, ApiFailure::Status(404), ApiFailure::Status(500), ApiFailure::Malformed] {
            assert_eq!(failure_text(&other), "The change could not be saved.", "{other:?}");
        }
    }

    #[test]
    fn a_pause_is_posted_without_asking() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(r#"{"paused":true}"#.into()));
        let row = only_row(project("p1", "web", "Shop", false));
        let outcome = block_on(change(&api, &row, |_| panic!("asked")));
        assert_eq!(outcome, Outcome::Saved);
        assert_eq!(*api.posted.borrow(), [("/api/project/p1/pause".to_string(), r#"{"paused":true}"#.to_string())]);
    }

    #[test]
    fn a_resume_that_is_not_confirmed_sends_nothing() {
        let api = FakeApi::default();
        let row = only_row(project("p1", "web", "Shop", true));
        let asked = std::cell::RefCell::new(String::new());
        let outcome = block_on(change(&api, &row, |question| {
            *asked.borrow_mut() = question.to_string();
            false
        }));
        assert_eq!(outcome, Outcome::Declined);
        assert_eq!(*asked.borrow(), "Resume web? Kiln may start work on it, which spends API credit.");
        assert!(api.posted.borrow().is_empty());
    }

    #[test]
    fn a_confirmed_resume_that_is_taken_is_saved() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Ok(r#"{"paused":false}"#.into()));
        let row = only_row(project("p1", "web", "Shop", true));
        assert_eq!(block_on(change(&api, &row, |_| true)), Outcome::Saved);
    }

    #[test]
    fn a_confirmed_resume_is_posted_and_a_refusal_is_reported() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Err(ApiFailure::Busy));
        let row = only_row(project("p1", "web", "Shop", true));
        let outcome = block_on(change(&api, &row, |_| true));
        assert_eq!(outcome, Outcome::Failed("The store is busy. Nothing changed; try again."));
        assert_eq!(*api.posted.borrow(), [("/api/project/p1/pause".to_string(), r#"{"paused":false}"#.to_string())]);
    }

    /// Clicks `row` with the server answering `answer`; returns how often the list was refetched and what was said.
    fn clicked(row: &Row, answer: Result<String, ApiFailure>, confirmed: bool) -> (u32, Option<&'static str>) {
        let owner = Owner::new();
        owner.set();
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(answer);
        let (busy, failure) = (RwSignal::new(false), RwSignal::new(Some("an earlier failure")));
        let refreshed = std::cell::Cell::new(0);
        let request = click(&api, row.clone(), |_| confirmed, busy, failure, || refreshed.set(refreshed.get() + 1)).expect("not busy");
        assert!(busy.get_untracked(), "busy from the click on");
        assert_eq!(failure.get_untracked(), None, "a new click clears the old failure");
        block_on(request);
        assert!(!busy.get_untracked(), "free again");
        (refreshed.get(), failure.get_untracked())
    }

    #[test]
    fn a_saved_change_refetches_and_says_nothing() {
        let row = only_row(project("p1", "web", "Shop", false));
        assert_eq!(clicked(&row, Ok(r#"{"paused":true}"#.into()), true), (1, None));
    }

    #[test]
    fn a_failed_change_is_said_and_the_list_is_refetched_too() {
        let row = only_row(project("p1", "web", "Shop", false));
        assert_eq!(clicked(&row, Err(ApiFailure::Unreachable), true), (1, Some("The change could not be saved.")));
    }

    #[test]
    fn a_declined_resume_refetches_nothing_and_frees_the_buttons() {
        let row = only_row(project("p1", "web", "Shop", true));
        assert_eq!(clicked(&row, Ok(String::new()), false), (0, None));
    }

    #[test]
    fn a_click_while_a_request_is_out_does_nothing() {
        let owner = Owner::new();
        owner.set();
        let api = FakeApi::default();
        let (busy, failure) = (RwSignal::new(true), RwSignal::new(Some("kept")));
        let row = only_row(project("p1", "web", "Shop", false));
        assert!(click(&api, row, |_| true, busy, failure, || panic!("refetched")).is_none());
        assert_eq!((busy.get_untracked(), failure.get_untracked()), (true, Some("kept")));
        assert!(api.posted.borrow().is_empty());
    }
}
