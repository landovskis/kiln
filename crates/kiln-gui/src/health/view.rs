//! The Health markup: thin functions over the view-model.

use kiln_api::Health;
use leptos::prelude::*;

use crate::health::vm::{HealthPage, HealthVm, ItemVm, JudgingVm, PanelBody, PanelVm, page};
use crate::shared::browser::use_feed;
use crate::shared::text::show;
use crate::shared::widgets::{FreshnessLine, Notice};

#[component]
pub fn HealthScreen() -> impl IntoView {
    let feed = use_feed::<Health>("/api/health");
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <HealthView page=current.get() /> }
}

#[component]
pub fn HealthView(page: HealthPage) -> impl IntoView {
    let body = match page.data {
        Some(vm) => view! { <HealthBody vm=vm /> }.into_any(),
        None => {
            view! { <p class="muted">"Waiting for the first reading from the line."</p> }.into_any()
        }
    };
    view! {
        <section aria-labelledby="health-title">
            <h1 id="health-title">"Health"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
}

#[component]
fn HealthBody(vm: HealthVm) -> impl IntoView {
    view! {
        <FreshnessLine freshness=vm.freshness />
        {vm.panels.into_iter().map(|p| view! { <PanelView panel=p /> }).collect_view()}
        <JudgingView judging=vm.judging />
    }
}

#[component]
fn PanelView(panel: PanelVm) -> impl IntoView {
    let body = match panel.body {
        PanelBody::Unrecorded { reason } => {
            let reason =
                (!reason.is_empty()).then(|| view! { <span class="detail">{show(&reason)}</span> });
            view! {
                <p>
                    <span class="chip mono">"Not recorded yet"</span>
                    " "
                    {reason}
                </p>
            }
            .into_any()
        }
        PanelBody::Empty(text) => view! { <p class="muted">{text}</p> }.into_any(),
        PanelBody::Items(items) => view! { <Items items=items /> }.into_any(),
    };
    view! {
        <h2>{panel.heading}</h2>
        {body}
    }
}

#[component]
fn JudgingView(judging: JudgingVm) -> impl IntoView {
    let body = if judging.runs.is_empty() {
        view! { <p class="muted">{judging.empty}</p> }.into_any()
    } else {
        view! { <Items items=judging.runs /> }.into_any()
    };
    view! {
        <h2>{judging.heading}</h2>
        <p class="note">{judging.note}</p>
        {body}
    }
}

#[component]
fn Items(items: Vec<ItemVm>) -> impl IntoView {
    view! {
        <ul class="stack">
            {items
                .into_iter()
                .map(|item| {
                    let chip = item.chip.as_ref().map(|c| view! { <span class="chip mono">{show(c)}</span> });
                    view! {
                        <li class="row">
                            <span class="title">{show(&item.title)}</span>
                            {chip}
                            {item.lines.iter().map(|l| view! { <span class="detail">{show(l)}</span> }).collect_view()}
                        </li>
                    }
                })
                .collect_view()}
        </ul>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::sample::{self, HOSTILE, REASON};
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::rule_for;

    fn render(h: &Health) -> String {
        let mut feed = Feed::<Health>::default();
        feed.apply(Ok(serde_json::to_string(h).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <HealthView page=page /> }.into_any())
    }

    /// The text of the part of the page from heading `from` to the next heading (or the end).
    fn section(h: &str, from: &str) -> String {
        let start = h
            .find(&format!(">{from}</h2>"))
            .unwrap_or_else(|| panic!("{from}: {h}"));
        let rest = &h[start + 1..];
        let end = rest.find("<h2").unwrap_or(rest.len());
        said(&rest[..end])
    }

    #[test]
    fn the_sections_come_in_order() {
        let h = render(&sample::recorded());
        assert_eq!(tags(&h, "h2").len(), 6);
        let text = said(&h);
        let order = [
            "Providers",
            "Queue",
            "Webhooks",
            "Sweep",
            "Intake and merge passes",
            "Judging with no result",
        ];
        let places: Vec<_> = order
            .iter()
            .map(|w| text.find(w).unwrap_or_else(|| panic!("{w}")))
            .collect();
        assert!(places.windows(2).all(|w| w[0] < w[1]), "{places:?}");
    }

    #[test]
    fn unrecorded_panels_say_not_recorded_yet_with_the_reason() {
        let h = render(&sample::unrecorded());
        for name in ["Providers", "Queue", "Webhooks", "Sweep"] {
            let text = section(&h, name);
            assert!(
                text.contains("Not recorded yet") && text.contains(REASON),
                "{name}: {text}"
            );
        }
        let passes = section(&h, "Intake and merge passes");
        assert!(
            !passes.contains("Not recorded yet") && passes.contains("Merge pass: 0 merged"),
            "{passes}"
        );
        assert_eq!(said(&h).matches("Not recorded yet").count(), 4);
    }

    #[test]
    fn the_provider_reset_time_is_shown_when_recorded() {
        let h = render(&sample::recorded());
        let text = section(&h, "Providers");
        for want in [
            "claude",
            "limited",
            "Resets at 2024-02-29 14:52 UTC",
            "usage limit",
            "codex",
            "available",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(
            text.matches("Resets").count(),
            1,
            "only the provider with a reset time shows one: {text}"
        );
        let mut none = sample::recorded();
        none.providers[0].until = None;
        assert!(!said(&render(&none)).contains("Resets"));
    }

    #[test]
    fn recorded_queue_webhooks_sweep_and_passes_are_text() {
        let h = render(&sample::recorded());
        for (name, wants) in [
            (
                "Queue",
                vec![
                    "CLM-904",
                    "cityloom",
                    "Next step: review",
                    "waiting for a slot",
                ],
            ),
            (
                "Webhooks",
                vec!["github", "healthy", "Last delivery 2024-02-29 13:40 UTC"],
            ),
            (
                "Sweep",
                vec!["Last sweep 2024-02-29 13:23 UTC", "3 stale items"],
            ),
            (
                "Intake and merge passes",
                vec![
                    "merge",
                    "intake",
                    "2024-02-29 13:52 UTC",
                    "Intake pass: 2 taken",
                ],
            ),
        ] {
            let text = section(&h, name);
            for want in wants {
                assert!(text.contains(want), "{name} {want}: {text}");
            }
        }
        assert_eq!(
            tags(&h, "a").len() + tags(&h, "button").len() + tags(&h, "form").len(),
            0
        );
    }

    #[test]
    fn judging_runs_with_no_result_are_listed_apart_and_never_counted_as_failed() {
        let h = render(&sample::recorded());
        let text = section(&h, "Judging with no result");
        for want in [
            "These are not counted as failed tests.",
            "CLM-904",
            "2024-02-29 13:40 UTC",
            "the judge timed out",
            "try 2 of 3",
            "CLM-901",
            "no answer",
            "try 1 of 3",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        // The one mandated sentence aside, the section never says "failed" and the page has no failed outcome word or count.
        assert!(
            !text
                .replace("These are not counted as failed tests.", "")
                .to_lowercase()
                .contains("fail"),
            "{text}"
        );
        assert!(!said(&h).contains("Failed"), "{}", said(&h));
        assert!(
            !said(&h)
                .to_lowercase()
                .replace("these are not counted as failed tests.", "")
                .contains("failed")
        );
        for other in [
            "Providers",
            "Queue",
            "Webhooks",
            "Sweep",
            "Intake and merge passes",
        ] {
            assert!(
                !section(&h, other).contains("try 2 of 3"),
                "judging runs stay in their own section"
            );
        }
        let none = section(&render(&sample::unrecorded()), "Judging with no result");
        assert!(none.contains("No judging runs without a result."), "{none}");
    }

    #[test]
    fn hostile_text_renders_as_text() {
        let mut h = sample::recorded();
        h.providers[0].name = HOSTILE.into();
        h.providers[0].note = "<script>alert(1)</script>".into();
        h.queue[0].why = "W".repeat(5_000);
        h.webhooks[0].source = "<b onclick=x>s</b>".into();
        h.sweep.as_mut().unwrap().note = "<iframe src=x>".into();
        h.passes[0].summary = "D".repeat(5_000);
        h.passes[1].loop_name = "&lt;i&gt;".into();
        h.judging[0].reason = HOSTILE.into();
        h.judging[1].key = "K".repeat(5_000);
        h.unrecorded = vec![];
        let out = render(&h);
        assert!(out.contains("&lt;img src=x onerror=alert(1)&gt;"), "{out}");
        for tag in ["img", "script", "b", "iframe", "i"] {
            assert!(tags(&out, tag).is_empty(), "{tag}");
        }
        assert!(out.contains("&amp;lt;i&amp;gt;"));
        for long in ["W", "D", "K"] {
            let run = long.repeat(5_000);
            let at = out.find(&run).unwrap_or_else(|| panic!("{long}"));
            let open = out[..at].rfind('<').unwrap();
            let tag = &out[open..=open + out[open..].find('>').unwrap()];
            assert!(
                attr(tag, "class").is_some_and(|c| c.contains("detail")
                    || c.contains("title")
                    || c.contains("key")),
                "{long}: {tag}"
            );
        }
        for class in ["title", "detail", "key"] {
            assert!(
                rule_for(class)
                    .unwrap()
                    .replace(' ', "")
                    .contains("overflow-wrap:anywhere"),
                "{class}"
            );
        }
        // The hostile unrecorded reason too.
        let mut u = sample::unrecorded();
        u.unrecorded = vec![format!("Queue: {HOSTILE}")];
        let out = render(&u);
        assert!(out.contains("&lt;img src=x") && tags(&out, "img").is_empty());
    }

    #[test]
    fn stale_and_waiting_states_are_written_out() {
        let mut h = sample::recorded();
        h.fresh.stale = true;
        assert!(said(&render(&h)).contains("may be old"));
        let before = said(&html(|| {
            view! { <HealthView page=HealthPage { notice: Some("n".into()), data: None } /> }
                .into_any()
        }));
        assert!(before.contains("Waiting for the first reading from the line."));
    }
}
