//! The Attention markup: thin functions over the view-model.

use kiln_api::Attention;
use leptos::prelude::*;

use crate::attention::vm::{AttentionPage, AttentionVm, GroupVm, page};
use crate::shared::browser::use_feed;
use crate::shared::rows::RowView;
use crate::shared::widgets::{FreshnessLine, Notice};

#[component]
pub fn AttentionScreen() -> impl IntoView {
    let feed = use_feed::<Attention>("/api/attention");
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <AttentionView page=current.get() /> }
}

#[component]
pub fn AttentionView(page: AttentionPage) -> impl IntoView {
    let body = match page.data {
        Some(vm) => view! { <AttentionBody vm=vm /> }.into_any(),
        None => {
            view! { <p class="muted">"Waiting for the first reading from the line."</p> }.into_any()
        }
    };
    view! {
        <section aria-labelledby="attention-title">
            <h1 id="attention-title">"Attention"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
}

#[component]
fn AttentionBody(vm: AttentionVm) -> impl IntoView {
    view! {
        <FreshnessLine freshness=vm.freshness />
        {vm.groups.into_iter().map(|g| view! { <GroupView group=g /> }).collect_view()}
    }
}

#[component]
fn GroupView(group: GroupVm) -> impl IntoView {
    let body = if group.rows.is_empty() {
        view! { <p class="muted">{group.empty}</p> }.into_any()
    } else {
        view! { <ul class="stack">{group.rows.into_iter().map(|row| view! { <RowView row=row /> }).collect_view()}</ul> }.into_any()
    };
    view! {
        <h2>{group.title}</h2>
        {body}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention::sample::{self, HOSTILE};
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::rule_for;

    fn render(a: &Attention) -> String {
        let mut feed = Feed::<Attention>::default();
        feed.apply(Ok(serde_json::to_string(a).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <AttentionView page=page /> }.into_any())
    }

    #[test]
    fn three_groups_show_titles_with_counts_and_empty_text() {
        let h = render(&sample::attention());
        let text = said(&h);
        let (d, c, n) = (
            text.find("Decide (2)").unwrap(),
            text.find("Check (0)").unwrap(),
            text.find("No action (1)").unwrap(),
        );
        assert!(d < c && c < n, "{text}");
        assert_eq!(text.matches("Nothing here.").count(), 1);
        assert_eq!(tags(&h, "h2").len(), 3);
    }

    #[test]
    fn rows_show_title_detail_and_link_text() {
        let text = said(&render(&sample::attention()));
        for want in [
            "Widen the street editor",
            "detail of Widen the street editor",
            "Open Widen the street editor",
            "CLM-904",
            "Merging is held",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn decide_rows_link_to_the_issue() {
        let h = render(&sample::attention());
        let hrefs: Vec<_> = tags(&h, "a")
            .iter()
            .filter_map(|t| attr(t, "href"))
            .collect();
        assert_eq!(hrefs, ["#/issue/CLM-904", "#/issue/CLM-905", "#/overview"]);
    }

    #[test]
    fn hostile_hrefs_never_become_anchors() {
        let mut a = sample::attention();
        a.decide = vec![
            sample::row(None, "a", "javascript:alert(1)"),
            sample::row(None, "b", "https://evil.example/"),
            sample::row(None, "c", "//evil.example"),
        ];
        a.check = vec![
            sample::row(None, "d", "#/issue/a/b"),
            sample::row(None, "e", "#/nowhere"),
            sample::row(None, "f", "#/issue/CLM-1?x=1"),
            sample::row(None, "g", "data:text/html,x"),
        ];
        a.no_action = vec![
            sample::row(None, "h", " #/overview"),
            sample::row(None, "i", "#/line/%61"),
            sample::row(None, "j", "\" onmouseover=\"x"),
        ];
        let h = render(&a);
        assert!(tags(&h, "a").is_empty(), "{h}");
        assert!(!h.contains("javascript:") || !h.contains("href"), "{h}");
        assert!(
            !h.contains("href=\"javascript") && !h.contains("evil.example\""),
            "{h}"
        );
        let text = said(&h);
        for label in ["Open a", "Open b", "Open e", "Open j"] {
            assert!(
                text.contains(label),
                "{label} stays visible as text: {text}"
            );
        }
    }

    #[test]
    fn hostile_text_renders_as_text() {
        let mut a = sample::attention();
        a.decide[0].title = HOSTILE.into();
        a.decide[0].detail = "<script>alert(1)</script>".into();
        a.decide[0].link.label = "<b onclick=x>go</b>".into();
        a.no_action[0].key = Some("W".repeat(5_000));
        a.no_action[0].detail = "D".repeat(5_000);
        let h = render(&a);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        for tag in ["img", "script", "b"] {
            assert!(tags(&h, tag).is_empty(), "{tag}");
        }
        assert!(h.contains(&"W".repeat(5_000)) && h.contains(&"D".repeat(5_000)));
        for class in ["title", "detail", "key"] {
            assert!(
                rule_for(class)
                    .unwrap()
                    .replace(' ', "")
                    .contains("overflow-wrap:anywhere"),
                "{class}"
            );
        }
        let classes: Vec<_> = tags(&h, "span")
            .iter()
            .filter_map(|t| attr(t, "class"))
            .collect();
        assert!(
            classes.iter().any(|c| c.contains("title"))
                && classes.iter().any(|c| c.contains("detail"))
                && classes.iter().any(|c| c.contains("key")),
            "{classes:?}"
        );
    }

    #[test]
    fn nothing_acts_and_the_stale_warning_and_notice_show() {
        let mut a = sample::attention();
        a.fresh.stale = true;
        let h = render(&a);
        assert_eq!(
            tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(),
            0
        );
        assert!(said(&h).contains("may be old"));
        let before = said(&html(|| {
            view! { <AttentionView page=AttentionPage { notice: Some("n".into()), data: None } /> }
                .into_any()
        }));
        assert!(
            before.contains("Waiting for the first reading from the line."),
            "{before}"
        );
    }
}
