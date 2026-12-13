//! The Morning markup: thin functions over the view-model.

use kiln_api::Morning;
use leptos::prelude::*;

use crate::morning::vm::{MorningPage, MorningVm, NumberedRow, TimelineItem, page};
use crate::shared::browser::use_feed;
use crate::shared::limits::LimitsRow;
use crate::shared::rows::RowView;
use crate::shared::text::show;
use crate::shared::widgets::{FreshnessLine, Notice};

#[component]
pub fn MorningScreen() -> impl IntoView {
    let feed = use_feed::<Morning>("/api/morning");
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <MorningView page=current.get() /> }
}

#[component]
pub fn MorningView(page: MorningPage) -> impl IntoView {
    let body = match page.data {
        Some(vm) => view! { <MorningBody vm=vm /> }.into_any(),
        None => {
            view! { <p class="muted">"Waiting for the first reading from the line."</p> }.into_any()
        }
    };
    view! {
        <section aria-labelledby="morning-title">
            <h1 id="morning-title">"Morning"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
}

#[component]
fn MorningBody(vm: MorningVm) -> impl IntoView {
    let start = if vm.start_here.is_empty() {
        view! { <p class="muted">{vm.start_empty}</p> }.into_any()
    } else {
        view! { <ol class="stack">{vm.start_here.into_iter().map(|n| view! { <NumberedRowView item=n /> }).collect_view()}</ol> }.into_any()
    };
    view! {
        <FreshnessLine freshness=vm.freshness />
        <p class="summary detail">{show(&vm.summary)}</p>
        <h2>"Limits"</h2>
        <LimitsRow limits=vm.limits />
        <h2>"Start here"</h2>
        {start}
        <h2>"Recent activity"</h2>
        <p class="note">{vm.recent_note}</p>
        <Timeline items=vm.recent empty=vm.recent_empty />
        <h2>"Today"</h2>
        <Timeline items=vm.today empty=vm.today_empty />
    }
}

#[component]
fn NumberedRowView(item: NumberedRow) -> impl IntoView {
    view! {
        <li class="numbered">
            <span class="num mono">{item.number}</span>
            <ul class="stack">
                <RowView row=item.row />
            </ul>
        </li>
    }
}

#[component]
fn Timeline(items: Vec<TimelineItem>, empty: &'static str) -> impl IntoView {
    if items.is_empty() {
        return view! { <p class="muted">{empty}</p> }.into_any();
    }
    view! {
        <ul class="stack">
            {items
                .into_iter()
                .map(|i| {
                    view! {
                        <li class="row">
                            <span class="muted mono">{i.time}</span>
                            <span class="detail">{show(&i.text)}</span>
                        </li>
                    }
                })
                .collect_view()}
        </ul>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::morning::sample::{self, HOSTILE, entry};
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::rule_for;

    fn render(m: &Morning) -> String {
        let mut feed = Feed::<Morning>::default();
        feed.apply(Ok(serde_json::to_string(m).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <MorningView page=page /> }.into_any())
    }

    fn at(text: &str, want: &str) -> usize {
        text.find(want).unwrap_or_else(|| panic!("{want}: {text}"))
    }

    #[test]
    fn sections_come_in_order_with_the_summary_first() {
        let text = said(&render(&sample::morning()));
        let order = [
            "Two things need you",
            "In flight",
            "Start here",
            "Recent activity",
            "Today",
        ];
        let places: Vec<_> = order.iter().map(|w| at(&text, w)).collect();
        assert!(places.windows(2).all(|w| w[0] < w[1]), "{places:?}: {text}");
        assert!(text.contains("Nothing scheduled."));
        assert!(text.contains("no record of when you last looked"));
    }

    #[test]
    fn the_limits_row_is_the_shared_one() {
        let h = render(&sample::morning());
        let dl = tags(&h, "dl");
        assert_eq!(dl.len(), 1);
        assert_eq!(attr(dl[0], "class"), Some("limits card"));
        let text = said(&h);
        for want in ["Heavy builds", "1/2", "Held", "deploy pending"] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn start_here_is_a_numbered_list_with_links() {
        let h = render(&sample::morning());
        let text = said(&h);
        assert!(
            at(&text, "1.") < at(&text, "Widen the street editor")
                && at(&text, "2.") < at(&text, "Pick a colour"),
            "{text}"
        );
        let hrefs: Vec<_> = tags(&h, "a")
            .iter()
            .filter_map(|t| attr(t, "href"))
            .collect();
        assert_eq!(hrefs, ["#/issue/CLM-904", "#/issue/CLM-905"]);
    }

    #[test]
    fn recent_activity_shows_utc_times_newest_first() {
        let text = said(&render(&sample::morning()));
        assert!(
            at(&text, "tie first") < at(&text, "tie second")
                && at(&text, "tie second") < at(&text, "middle")
                && at(&text, "middle") < at(&text, "oldest"),
            "{text}"
        );
        assert!(text.contains("2024-02-29 13:52 UTC"));
    }

    #[test]
    fn today_lists_entries_when_there_are_some() {
        let mut m = sample::morning();
        m.today = vec![entry(1_709_214_720, "Merging is held: deploy pending")];
        let text = said(&render(&m));
        assert!(
            text.contains("Merging is held: deploy pending")
                && !text.contains("Nothing scheduled."),
            "{text}"
        );
    }

    #[test]
    fn hostile_hrefs_never_become_anchors() {
        let mut m = sample::morning();
        m.start_here[0].link.href = "javascript:alert(1)".into();
        m.start_here[1].link.href = "https://evil.example/".into();
        let h = render(&m);
        assert!(
            tags(&h, "a").is_empty() && !h.contains("javascript:"),
            "{h}"
        );
        assert!(said(&h).contains("Open Widen the street editor"));
    }

    #[test]
    fn hostile_text_renders_as_text() {
        let mut m = sample::morning();
        m.summary = HOSTILE.into();
        m.start_here[0].title = "<script>alert(1)</script>".into();
        m.start_here[0].detail = "D".repeat(5_000);
        m.since = vec![entry(5, HOSTILE), entry(4, &"W".repeat(5_000))];
        m.today = vec![entry(6, "<b onclick=x>t</b>")];
        m.totals.merging.as_mut().unwrap().reason = "<iframe src=x>".into();
        let h = render(&m);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        for tag in ["img", "script", "b", "iframe"] {
            assert!(tags(&h, tag).is_empty(), "{tag}");
        }
        assert!(h.contains(&"W".repeat(5_000)) && h.contains(&"D".repeat(5_000)));
        let classes: Vec<_> = tags(&h, "span")
            .iter()
            .chain(tags(&h, "p").iter())
            .filter_map(|t| attr(t, "class"))
            .collect();
        assert!(classes.iter().any(|c| c.contains("detail")), "{classes:?}");
        for class in ["title", "detail", "key"] {
            assert!(
                rule_for(class)
                    .unwrap()
                    .replace(' ', "")
                    .contains("overflow-wrap:anywhere"),
                "{class}"
            );
        }
        // The long unbroken text is in a wrapping element.
        let wrapped = h.find(&"W".repeat(5_000)).unwrap();
        let open = h[..wrapped].rfind('<').unwrap();
        assert!(
            attr(&h[open..=open + h[open..].find('>').unwrap()], "class")
                .is_some_and(|c| c.contains("detail") || c.contains("title")),
            "{}",
            &h[open..open + 40]
        );
    }

    #[test]
    fn waiting_and_stale_states_are_written_out() {
        let mut m = sample::morning();
        m.fresh.stale = true;
        m.start_here.clear();
        m.since.clear();
        let text = said(&render(&m));
        for want in [
            "may be old",
            "Nothing needs you first.",
            "No recent activity.",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        let before = said(&html(|| {
            view! { <MorningView page=MorningPage { notice: None, data: None } /> }.into_any()
        }));
        assert!(before.contains("Waiting for the first reading from the line."));
        assert_eq!(tags(&render(&sample::morning()), "button").len(), 0);
    }
}
