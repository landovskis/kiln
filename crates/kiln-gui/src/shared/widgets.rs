//! Markup every screen repeats: the freshness line, the poll-failure notice and a run's line.

use leptos::prelude::*;

use crate::shared::banner::Freshness;
use crate::shared::runs::RunLineVm;
use crate::shared::text::show;

/// When the line last recorded something, and the stale warning if it is old.
#[component]
pub fn FreshnessLine(freshness: Freshness) -> impl IntoView {
    let warning = freshness.warning.map(|w| view! { <p class="warning" role="status">{w}</p> });
    view! {
        <p class="freshness mono">{show(&freshness.text)}</p>
        {warning}
    }
}

/// Shown while a screen or a panel waits for data: the brand's loading animation over `text`, which says what is awaited.
#[component]
pub fn Waiting(text: &'static str) -> impl IntoView {
    view! { <kiln_ui::Loader label=text /> }
}

/// The notice shown when the newest poll failed (the last data stays on screen).
#[component]
pub fn Notice(text: Option<String>) -> impl IntoView {
    text.map(|n| view! { <kiln_ui::Notice>{show(&n)}</kiln_ui::Notice> })
}

/// A loop run as one line: how it ended, as a link to the run, and when.
#[component]
pub fn RunLine(run: RunLineVm) -> impl IntoView {
    view! {
        <span class="run-line">
            <a class=format!("{} run-link", run.tone.class()) href=run.href>
                {show(&run.text)}
            </a>
            " "
            <span class="mono muted">{run.at}</span>
        </span>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::banner::STALE_WARNING;
    use crate::shared::testing::{attr, html, said, tags};

    #[test]
    fn the_freshness_line_shows_the_text_and_only_a_stale_warning() {
        let line =
            |warning| html(move || view! { <FreshnessLine freshness=Freshness { text: "Last recorded 2024-02-29 13:52 UTC".into(), warning } /> }.into_any());
        let fresh = line(None);
        assert_eq!(said(&fresh), "Last recorded 2024-02-29 13:52 UTC");
        assert!(tags(&fresh, "p").iter().all(|t| attr(t, "class") != Some("warning")));
        assert!(said(&line(Some(STALE_WARNING))).contains(STALE_WARNING));
    }

    #[test]
    fn a_run_line_links_to_its_run_and_escapes_its_text() {
        use crate::shared::runs::EndTone;
        let run =
            RunLineVm { text: "Deploy run: failed at <b>x</b>".into(), at: "2024-02-29 13:52 UTC".into(), tone: EndTone::Stopped, href: "#/run/3".into() };
        let h = html(move || view! { <RunLine run=run /> }.into_any());
        let a = tags(&h, "a");
        assert_eq!(a.len(), 1);
        assert_eq!(attr(a[0], "href"), Some("#/run/3"));
        assert_eq!(attr(a[0], "class"), Some("chip stop run-link"));
        assert!(h.contains("&lt;b&gt;x&lt;/b&gt;"), "{h}");
        assert!(said(&h).contains("2024-02-29 13:52 UTC"));
    }

    #[test]
    fn waiting_draws_the_brand_loader_and_says_what_is_awaited() {
        let h = html(|| view! { <Waiting text="Waiting for the first reading." /> }.into_any());
        let loader = tags(&h, "div")[0];
        assert_eq!((attr(loader, "class"), attr(loader, "role")), (Some("loader"), Some("status")));
        assert_eq!(said(&h), "Waiting for the first reading.");
    }

    #[test]
    fn the_notice_is_text_and_absent_without_a_failure() {
        let h = html(|| view! { <Notice text=Some("<b>x</b>".to_string()) /> }.into_any());
        assert!(h.contains("&lt;b&gt;x&lt;/b&gt;"), "{h}");
        assert_eq!(attr(tags(&h, "p")[0], "role"), Some("status"));
        assert!(tags(&html(|| view! { <Notice text=None /> }.into_any()), "p").is_empty());
    }
}
