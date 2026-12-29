//! The Projects markup, and the one thing it does: a click that pauses or resumes.

use kiln_api::Projects;
use kiln_ui::{Record, RecordList, StatusTag};
use leptos::prelude::*;
use send_wrapper::SendWrapper;
use wasm_bindgen_futures::spawn_local;

use crate::ui::projects::vm::{Group, ProjectsPage, Row, button_name, click, page};
use crate::ui::shared::browser::{BrowserApi, use_feed_with_refresh};
use crate::ui::shared::strings;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, Notice, Waiting, Warning};

#[component]
pub fn ProjectsScreen() -> impl IntoView {
    let (feed, refresh) = use_feed_with_refresh::<Projects>("/api/projects");
    let current = Memo::new(move |_| feed.with(page));
    let busy = RwSignal::new(false);
    let failure = RwSignal::new(None);
    let refresh = SendWrapper::new(refresh);
    let on_change = Callback::new(move |row: Row| {
        if let Some(request) = click(&BrowserApi, row, ask, busy, failure, (*refresh).clone()) {
            spawn_local(request);
        }
    });
    move || view! { <ProjectsView page=current.get() busy=busy.into() failure=failure.into() on_change=on_change /> }
}

/// The browser's own question. No window, or no answer, is a no.
fn ask(question: &str) -> bool {
    web_sys::window().is_some_and(|w| w.confirm_with_message(question).unwrap_or(false))
}

#[component]
pub fn ProjectsView(page: ProjectsPage, busy: Signal<bool>, failure: Signal<Option<&'static str>>, on_change: Callback<Row>) -> impl IntoView {
    let body = match page.groups {
        None => view! { <Waiting text=strings::READING_PROJECTS.en /> }.into_any(),
        Some(groups) if groups.is_empty() => view! { <Empty text=strings::NO_PROJECTS.en /> }.into_any(),
        Some(groups) => groups.into_iter().map(|group| view! { <GroupView group=group busy=busy on_change=on_change /> }).collect_view().into_any(),
    };
    view! {
        <section aria-labelledby="projects-title">
            <h1 id="projects-title">{strings::PROJECTS.en}</h1>
            <p class="note">{strings::CHANGES_APPLY.en}</p>
            <Notice text=page.notice />
            {move || failure.get().map(|text| view! { <Warning text=text /> })}
            {body}
        </section>
    }
}

#[component]
fn GroupView(group: Group, busy: Signal<bool>, on_change: Callback<Row>) -> impl IntoView {
    let rows = group.rows.into_iter().map(|row| view! { <ProjectView row=row busy=busy on_change=on_change /> }).collect_view();
    view! {
        <h2>{show(&group.product)}</h2>
        <RecordList>{rows}</RecordList>
    }
}

#[component]
fn ProjectView(row: Row, busy: Signal<bool>, on_change: Callback<Row>) -> impl IntoView {
    let title = row.name.clone();
    let status = row.status;
    let aside = move || view! { <StatusTag>{status}</StatusTag> };
    let actions = move || {
        let label = row.action;
        let name = button_name(&row);
        // A plain button, not `kiln_ui::Button`: its listener would have to be spread onto the component, and a redraw
        // of spread listeners can leave the old row's one attached. This button posts, so it must hold one only.
        view! {
            <button class="btn btn--outline" type="button" aria-label=name disabled=move || busy.get() on:click=move |_| on_change.run(row.clone())>
                {label}
            </button>
        }
    };
    view! { <Record title=title aside=aside actions=actions /> }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::shared::feed::Feed;
    use crate::ui::shared::testing::{attr, html, said, tags};
    use kiln_api::ProjectRow;

    fn render(projects: Vec<ProjectRow>, busy: bool, failure: Option<&'static str>) -> String {
        let mut feed = Feed::<Projects>::default();
        feed.apply(Ok(serde_json::to_string(&Projects { projects }).unwrap()), 100);
        let page = page(&feed);
        html(move || draw(page, busy, failure))
    }

    fn draw(page: ProjectsPage, busy: bool, failure: Option<&'static str>) -> AnyView {
        let on_change = Callback::new(|_: Row| {});
        view! { <ProjectsView page=page busy=Signal::stored(busy) failure=Signal::stored(failure) on_change=on_change /> }.into_any()
    }

    fn project(id: &str, name: &str, product: &str, paused: bool) -> ProjectRow {
        ProjectRow { id: id.into(), name: name.into(), product: product.into(), paused }
    }

    fn two() -> Vec<ProjectRow> {
        vec![project("p1", "web", "Shop", false), project("p2", "api", "Shop", true)]
    }

    #[test]
    fn the_page_shows_each_project_with_its_status_and_button() {
        let h = render(two(), false, None);
        assert_eq!(tags(&h, "h1").len(), 1);
        let text = said(&h);
        for want in ["Projects", "A change applies from the next pass.", "Shop", "web", "Running", "Pause", "api", "Paused", "Resume"] {
            assert!(text.contains(want), "{want}: {text}");
        }
        let buttons = tags(&h, "button");
        let names: Vec<_> = buttons.iter().map(|b| attr(b, "aria-label")).collect();
        assert_eq!(names, [Some("Pause web"), Some("Resume api")]);
        for button in buttons {
            assert_eq!((attr(button, "type"), attr(button, "class")), (Some("button"), Some("btn btn--outline")));
            assert!(!button.contains("disabled"), "{button}");
        }
    }

    #[test]
    fn buttons_are_disabled_while_a_request_is_out() {
        let h = render(two(), true, None);
        let buttons = tags(&h, "button");
        assert_eq!(buttons.len(), 2);
        assert!(buttons.iter().all(|b| b.contains("disabled")), "{buttons:?}");
    }

    #[test]
    fn a_failed_change_is_said_and_the_rows_stay() {
        let h = render(two(), false, Some("The change could not be saved."));
        let text = said(&h);
        assert!(text.contains("The change could not be saved.") && text.contains("Running") && text.contains("Paused"), "{text}");
    }

    #[test]
    fn with_no_projects_the_page_says_so() {
        let h = render(vec![], false, None);
        assert!(said(&h).contains("No projects are recorded yet."), "{h}");
        assert!(tags(&h, "button").is_empty());
    }

    #[test]
    fn before_the_first_reading_the_page_waits() {
        let page = page(&Feed::default());
        let h = html(move || draw(page, false, None));
        assert!(said(&h).contains("Waiting for the first reading from the line."), "{h}");
        assert!(!said(&h).contains("No projects"));
    }

    #[test]
    fn hostile_names_render_as_text() {
        let h = render(vec![project("p1", "<img src=x>", "<b>p</b>", false)], false, None);
        assert!(tags(&h, "img").is_empty() && tags(&h, "b").is_empty(), "{h}");
    }
}
