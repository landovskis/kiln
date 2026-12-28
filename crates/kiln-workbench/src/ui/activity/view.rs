//! The Activity markup: thin functions over the view-model that bind and decide nothing. Every stored string goes
//! through `shared::text::show`.

use kiln_api::Activity;
use leptos::prelude::*;

use crate::ui::activity::vm::{ActionLine, ActivityHead, ActivityPage, ActivityState, activity_path, page};
use crate::ui::shared::browser::use_feed;
use crate::ui::shared::strings;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, Notice, Waiting, Warning};

#[component]
pub fn ActivityScreen(issue: String, station: String, started_at: i64) -> impl IntoView {
    let feed = use_feed::<Activity>(activity_path(&issue, &station, started_at));
    let current = Memo::new(move |_| feed.with(|feed| page(feed, started_at)));
    view! { <ActivityView page=current /> }
}

/// What is above the actions; the header's own changes do not redraw it.
#[derive(Clone, PartialEq)]
enum Top {
    Loading,
    NotFound { back: String },
    Ready,
}

/// Takes the page as a signal so that the header and the list of actions live as long as the screen: a poll then changes
/// the texts that changed and adds and removes rows, and leaves the other elements alone, with the reader's selection and
/// scroll position.
#[component]
pub fn ActivityView(#[prop(into)] page: Signal<ActivityPage>) -> impl IntoView {
    let notice = Memo::new(move |_| page.with(|p| p.notice.clone()));
    let warning = Memo::new(move |_| page.with(|p| p.warning));
    let top = Memo::new(move |_| {
        page.with(|p| match &p.state {
            ActivityState::Loading => Top::Loading,
            ActivityState::NotFound { back } => Top::NotFound { back: back.clone() },
            ActivityState::Ready(_) => Top::Ready,
        })
    });
    let head = Memo::new(move |_| {
        page.with(|p| match &p.state {
            ActivityState::Ready(head) => Some(head.clone()),
            _ => None,
        })
    });
    let labelled = move || (top.get() == Top::Ready).then_some("activity-title");
    view! {
        <section aria-labelledby=labelled>
            {move || view! { <Notice text=notice.get() /> }}
            {move || warning.get().map(|text| view! { <Warning text=text /> })}
            {move || match top.get() {
                Top::Ready => view! { <Head head=head /> }.into_any(),
                Top::NotFound { back } => view! {
                    <p>{strings::NO_SUCH_RUN.en}</p>
                    <p>
                        <a href=back>{strings::BACK_TO_OVERVIEW.en}</a>
                    </p>
                }
                .into_any(),
                Top::Loading => view! { <Waiting text=strings::READING_ACTIVITY.en /> }.into_any(),
            }}
            <ol class="stack">
                <For each=move || page.with(|p| p.actions.clone()) key=|a| (a.seq, a.at) let:action>
                    <Action action=action />
                </For>
            </ol>
        </section>
    }
}

/// `head` is `Some` while this is drawn. Each part follows its own field, so that one that changes leaves the rest alone.
#[component]
fn Head(head: Memo<Option<ActivityHead>>) -> impl IntoView {
    fn field<T: Clone + Default + PartialEq + Send + Sync + 'static>(head: Memo<Option<ActivityHead>>, pick: fn(&ActivityHead) -> T) -> Memo<T> {
        Memo::new(move |_| head.with(|h| h.as_ref().map(pick).unwrap_or_default()))
    }
    let issue = field(head, |h| h.issue.clone());
    let station = field(head, |h| h.station.clone());
    let state = field(head, |h| h.state);
    let started = field(head, |h| h.started.clone());
    let last_action = field(head, |h| h.last_action.clone());
    let notes = field(head, |h| h.notes.clone());
    let empty = field(head, |h| h.empty);
    view! {
        <h1 id="activity-title" class="title">
            {strings::ACTIVITY.en}
        </h1>
        <p class="row">
            <span class="mono key">{move || show(&issue.get())}</span>
            " "
            <span class="key">{move || show(&station.get())}</span>
            " "
            <span>{move || state.get()}</span>
            " "
            <span class="muted">{move || show(&started.get())}</span>
            " "
            {move || last_action.get().map(|text| view! { <span class="muted">{show(&text)}</span> })}
        </p>
        {move || notes.get().into_iter().map(|note| view! { <p class="note">{show(&note)}</p> }).collect_view()}
        <p class="muted">{strings::TIMES_UTC.en}</p>
        {move || empty.get().map(|text| view! { <Empty text=text /> })}
    }
}

/// One action. The text sits in the shared wrapping block, so a long command never widens the page.
#[component]
fn Action(action: ActionLine) -> impl IntoView {
    let text = (!action.text.is_empty()).then(|| view! { <pre class="report">{show(&action.text)}</pre> });
    view! {
        <li class="detail">
            <span class="mono muted">{action.time}</span>
            " "
            <span class="mono key">{show(&action.tool)}</span>
            {text}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use kiln_api::Activity;

    use super::*;
    use crate::ui::activity::sample;
    use crate::ui::activity::vm::page;
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::banner::STALE_WARNING;
    use crate::ui::shared::feed::{Feed, POLL_STALE_SECS};
    use crate::ui::shared::testing::{attr, html, said, tags};

    fn feed(activity: &Activity) -> Feed<Activity> {
        let mut feed = Feed::<Activity>::default();
        feed.apply(Ok(serde_json::to_string(activity).unwrap()), 1_709_215_400);
        feed
    }

    fn render(feed: &Feed<Activity>) -> String {
        let page = page(feed, 1_709_215_200);
        html(move || view! { <ActivityView page=Signal::stored(page) /> }.into_any())
    }

    #[test]
    fn the_page_is_titled_activity_and_lists_the_actions_in_order() {
        let h = render(&feed(&sample::activity()));
        let text = said(&h);
        for want in ["Activity", "CLM-12", "implement", "running", "last action 6 s ago", "Started 2024-02-29 14:00 UTC", "Times are UTC.", "14:02:11", "Read"]
        {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(tags(&h, "h1").len(), 1);
        assert_eq!(attr(tags(&h, "section")[0], "aria-labelledby"), Some("activity-title"));
        assert_eq!(tags(&h, "li").len(), 2);
        assert!(text.find("store/mod.rs").unwrap() < text.find("cargo test").unwrap(), "{text}");
    }

    #[test]
    fn a_command_wraps_and_keeps_its_lines() {
        let mut activity = sample::activity();
        activity.actions[1].text = format!("echo {}\necho two", "a".repeat(2000));
        activity.actions[0].text = String::new();
        let h = render(&feed(&activity));
        // One box for the one action that has text; the shared rule wraps it and keeps its line breaks.
        let boxes = tags(&h, "pre");
        assert_eq!(boxes.len(), 1, "{h}");
        assert_eq!(attr(boxes[0], "class"), Some("report"));
        let rule = crate::ui::shared::theme::rule_for("report").unwrap();
        assert!(rule.contains("white-space: pre-wrap") && rule.contains("overflow-wrap: anywhere"), "{rule}");
        assert!(h.contains("\necho two"), "{h}");
    }

    #[test]
    fn markup_in_a_command_is_text() {
        let mut activity = sample::activity();
        activity.issue = "<b>issue</b>".into();
        activity.station = "<i>station</i>".into();
        activity.actions[0].tool = "<img src=x>".into();
        activity.actions[1].text = "<script>x</script>".into();
        let h = render(&feed(&activity));
        for tag in ["b", "i", "img", "script", "button", "form", "input"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(h.contains("&lt;script&gt;x&lt;/script&gt;"), "{h}");
    }

    #[test]
    fn a_missing_run_says_so() {
        let mut feed = Feed::<Activity>::default();
        assert!(said(&render(&feed)).contains("Waiting for the first reading of this run."));
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let h = render(&feed);
        assert!(said(&h).contains("No such run is recorded."), "{h}");
        assert_eq!(tags(&h, "a").iter().filter_map(|a| attr(a, "href")).collect::<Vec<_>>(), ["#/overview"]);
    }

    #[test]
    fn old_data_is_said_to_be_old_without_claiming_the_line_stopped() {
        let mut feed = feed(&sample::activity());
        feed.apply(Err(ApiFailure::Busy), 1_709_215_405);
        assert!(said(&render(&feed)).contains("Showing the last data from"));
        feed.age(1_709_215_400 + POLL_STALE_SECS + 1);
        let h = render(&feed);
        assert!(said(&h).contains("This page has not updated for a while. It may be old."), "{h}");
        assert!(!h.contains(STALE_WARNING), "{h}");
    }
}
