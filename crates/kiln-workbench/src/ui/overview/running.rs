//! The "Running" card of the Overview: agent runs, gate steps and the merge loop's long commands.

use kiln_api::{Running, RunningItem, RunningKind};
use kiln_ui::{Record, RecordList};
use leptos::prelude::*;

use crate::ui::shared::feed::Feed;
use crate::ui::shared::router::Route;
use crate::ui::shared::strings;
use crate::ui::shared::text::show;
use crate::ui::shared::time::duration;
use crate::ui::shared::widgets::{Empty, Notice, Waiting, Warning};

#[derive(Debug, Clone, PartialEq)]
pub struct RunningPage {
    /// The poll-failure notice, if the newest poll failed.
    pub notice: Option<String>,
    /// Present when the list has gone too long without a good poll.
    pub warning: Option<&'static str>,
    /// `None` until the first good poll.
    pub rows: Option<Vec<RunningRow>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunningRow {
    pub issue: String,
    pub name: String,
    /// With `issue` and `name`, what tells this run from the others.
    pub started_at: i64,
    /// The run's activity page; only an agent run has one.
    pub href: Option<String>,
    /// "running 4 min 12 s", or that a gate has finished.
    pub state: String,
    pub last_action: Option<String>,
}

impl RunningRow {
    /// The same from one reading to the next, so that the row's elements are kept: a reader's focus and selection stay.
    /// The link is part of it: an agent's appears once its feed exists, and the row is redrawn to take it.
    pub fn key(&self) -> (String, String, i64, Option<String>) {
        (self.issue.clone(), self.name.clone(), self.started_at, self.href.clone())
    }
}

/// What the section shows for the feed's current state.
pub fn page(feed: &Feed<Running>) -> RunningPage {
    RunningPage {
        notice: feed.notice(),
        warning: feed.aged().then_some(strings::RUNNING_OLD.en),
        rows: feed.data().map(|running| running.items.iter().map(row).collect()),
    }
}

fn row(item: &RunningItem) -> RunningRow {
    RunningRow {
        issue: item.issue.clone(),
        name: match item.kind {
            RunningKind::Gate => strings::GATE_NAME.fill("name", crate::display_name(&item.name)),
            RunningKind::Agent | RunningKind::Command => crate::display_name(&item.name).into(),
        },
        started_at: item.started_at,
        href: (item.kind == RunningKind::Agent)
            .then(|| Route::Agent { issue: item.issue.clone(), station: item.name.clone(), started_at: item.started_at }.href()),
        state: if item.finished_waiting { strings::FINISHED_WAITING.en.to_string() } else { strings::RUNNING_FOR.fill("time", &duration(item.age_secs)) },
        last_action: item.last_action_age_secs.map(|secs| strings::LAST_ACTION.fill("time", &duration(secs))),
    }
}

/// Takes the page as a signal so that a run's row lives as long as the run is listed: a poll then changes its ages and
/// leaves its elements alone.
#[component]
pub fn RunningView(#[prop(into)] page: Signal<RunningPage>) -> impl IntoView {
    let notice = Memo::new(move |_| page.with(|p| p.notice.clone()));
    let warning = Memo::new(move |_| page.with(|p| p.warning));
    // Whether there is a list yet, and whether it has rows: only that redraws the whole body.
    let listed = Memo::new(move |_| page.with(|p| p.rows.as_ref().map(|rows| !rows.is_empty())));
    let body = move || match listed.get() {
        None => view! { <Waiting text=strings::READING_RUNNING.en /> }.into_any(),
        Some(false) => view! { <Empty text=strings::NOTHING_RUNNING.en /> }.into_any(),
        Some(true) => view! {
            <RecordList>
                <For each=move || page.with(|p| p.rows.clone().unwrap_or_default()) key=RunningRow::key let:row>
                    <RunningRowView row=row page=page />
                </For>
            </RecordList>
        }
        .into_any(),
    };
    view! {
        <section aria-labelledby="running-title">
            <h2 id="running-title">{strings::RUNNING_NOW.en}</h2>
            {move || view! { <Notice text=notice.get() /> }}
            {move || warning.get().map(|text| view! { <Warning text=text /> })}
            {body}
        </section>
    }
}

/// `row` is the run as first listed; its state and last action are read from `page` as it changes.
#[component]
fn RunningRowView(row: RunningRow, page: Signal<RunningPage>) -> impl IntoView {
    let key = row.key();
    let now = Memo::new(move |_| page.with(|p| p.rows.iter().flatten().find(|r| r.key() == key).cloned()));
    let RunningRow { issue, name, href, .. } = row;
    let detail = move || {
        view! {
            <div>{move || now.with(|row| row.as_ref().map(|row| show(&row.state)))}</div>
            {move || now.with(|row| row.as_ref().and_then(|row| row.last_action.as_ref()).map(|text| view! { <div>{show(text)}</div> }))}
        }
    };
    match href {
        Some(href) => view! { <Record code=issue title=name href=href detail=detail /> }.into_any(),
        None => view! { <Record code=issue title=name detail=detail /> }.into_any(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::overview::sample;
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::banner::STALE_WARNING;
    use crate::ui::shared::feed::POLL_STALE_SECS;
    use crate::ui::shared::testing::{attr, html, said, tags};

    fn feed(running: &Running) -> Feed<Running> {
        let mut feed = Feed::<Running>::default();
        feed.apply(Ok(serde_json::to_string(running).unwrap()), 1_709_214_720);
        feed
    }

    fn render(feed: &Feed<Running>) -> String {
        let page = page(feed);
        html(move || view! { <RunningView page=Signal::stored(page) /> }.into_any())
    }

    /// Each row's HTML, in order.
    fn rows(h: &str) -> Vec<&str> {
        h.split("<li ").skip(1).collect()
    }

    #[test]
    fn a_row_says_what_runs_for_how_long_and_when_it_last_acted() {
        let h = render(&feed(&sample::running()));
        assert!(h.contains(">Running</h2>"), "{h}");
        let rows = rows(&h);
        assert_eq!(rows.len(), 3);
        for (row, wanted) in rows.iter().zip([
            &["batch 1227-09", "just test", "running 8 min 40 s"][..],
            &["CLM-12", "implement", "running 4 min 12 s", "last action 6 s ago"],
            &["CLM-14", "green gate", "running 1 min 03 s"],
        ]) {
            for text in wanted {
                assert!(row.contains(text), "{text}: {row}");
            }
        }
        assert_eq!(h.matches("last action").count(), 1, "{h}");
    }

    #[test]
    fn a_row_keeps_its_key_while_its_ages_change() {
        let mut running = sample::running();
        let keys = |running: &Running| page(&feed(running)).rows.unwrap().iter().map(RunningRow::key).collect::<Vec<_>>();
        let before = keys(&running);
        for item in &mut running.items {
            item.age_secs += 5;
            item.last_action_age_secs = Some(1);
            item.finished_waiting = true;
        }
        assert_eq!(keys(&running), before);
        // The next run of the same station is another row.
        running.items[1].started_at += 1;
        assert_ne!(keys(&running)[1], before[1]);
        // An agent is listed without a link until its feed exists: the row is redrawn to get it.
        running.items[1].kind = RunningKind::Command;
        let unlinked = keys(&running);
        running.items[1].kind = RunningKind::Agent;
        assert_ne!(keys(&running)[1], unlinked[1]);
    }

    #[test]
    fn running_rows_link_agents_to_their_activity() {
        let h = render(&feed(&sample::running()));
        let links: Vec<Vec<_>> = rows(&h).iter().map(|row| tags(row, "a").iter().filter_map(|a| attr(a, "href")).collect()).collect();
        // Gate and command rows have no link.
        assert_eq!(links, [vec![], vec!["#/agent/CLM-12/implement/1709214468"], vec![]]);
    }

    #[test]
    fn a_finished_gate_shows_no_running_time() {
        let mut running = sample::running();
        running.items.retain(|item| item.kind == RunningKind::Gate);
        running.items[0].finished_waiting = true;
        let text = said(&render(&feed(&running)));
        assert!(text.contains("finished, waiting to be collected"), "{text}");
        assert!(!text.contains("running 1 min") && !text.contains("1 min 03 s"), "{text}");
    }

    #[test]
    fn an_empty_list_says_nothing_is_running() {
        let h = render(&feed(&Running { items: vec![] }));
        assert!(said(&h).contains("Nothing is running."), "{h}");
        assert!(tags(&h, "li").is_empty(), "{h}");
    }

    #[test]
    fn markup_in_a_name_is_text() {
        let mut running = sample::running();
        for item in &mut running.items {
            item.issue = "<b>issue</b>".into();
            item.name = "<script>x</script>".into();
        }
        let h = render(&feed(&running));
        assert!(tags(&h, "b").is_empty() && tags(&h, "script").is_empty(), "{h}");
        assert_eq!(h.matches("&lt;script&gt;x&lt;/script&gt;").count(), 3, "{h}");
        assert_eq!(h.matches("&lt;b&gt;issue&lt;/b&gt;").count(), 3, "{h}");
    }

    #[test]
    fn before_the_first_reading_it_waits_and_does_not_say_nothing_is_running() {
        let text = said(&render(&Feed::default()));
        assert!(text.contains("Waiting for the first reading of what is running."), "{text}");
        assert!(!text.contains("Nothing is running."), "{text}");
        let mut failed = Feed::<Running>::default();
        failed.apply(Err(ApiFailure::Unreachable), 1_709_214_720);
        let text = said(&render(&failed));
        assert!(text.contains("Nothing has loaded yet.") && !text.contains("Nothing is running."), "{text}");
    }

    #[test]
    fn a_failed_poll_says_the_list_is_old() {
        let mut feed = feed(&sample::running());
        assert!(!render(&feed).contains("notice"));
        feed.apply(Err(ApiFailure::Busy), 1_709_214_725);
        let text = said(&render(&feed));
        assert!(text.contains("Showing the last data from 2024-02-29 13:52 UTC."), "{text}");
        assert!(text.contains("CLM-12"), "{text}");
    }

    #[test]
    fn an_old_list_carries_the_stale_warning() {
        let old = "This list has not updated for a while. It may be old.";
        for running in [sample::running(), Running { items: vec![] }] {
            let mut feed = feed(&running);
            assert!(!render(&feed).contains(old));
            feed.age(1_709_214_720 + POLL_STALE_SECS + 1);
            let h = render(&feed);
            assert!(said(&h).contains(old), "{h}");
            // The line may well be recording: only this page's polls have stopped.
            assert!(!h.contains(STALE_WARNING), "{h}");
        }
    }
}
