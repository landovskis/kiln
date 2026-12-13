//! Markup every screen repeats: the freshness line and the poll-failure notice.

use leptos::prelude::*;

use crate::shared::banner::Freshness;
use crate::shared::text::show;

/// When the line last recorded something, and the stale warning if it is old.
#[component]
pub fn FreshnessLine(freshness: Freshness) -> impl IntoView {
    let warning = freshness
        .warning
        .map(|w| view! { <p class="warning" role="status">{w}</p> });
    view! {
        <p class="freshness mono">{show(&freshness.text)}</p>
        {warning}
    }
}

/// The notice shown when the newest poll failed (the last data stays on screen).
#[component]
pub fn Notice(text: Option<String>) -> impl IntoView {
    text.map(|n| view! { <p class="notice" role="status">{show(&n)}</p> })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::banner::STALE_WARNING;
    use crate::shared::testing::{attr, html, said, tags};

    #[test]
    fn the_freshness_line_shows_the_text_and_only_a_stale_warning() {
        let line = |warning| {
            html(move || {
                view! { <FreshnessLine freshness=Freshness { text: "Last recorded 2024-02-29 13:52 UTC".into(), warning } /> }.into_any()
            })
        };
        let fresh = line(None);
        assert_eq!(said(&fresh), "Last recorded 2024-02-29 13:52 UTC");
        assert!(
            tags(&fresh, "p")
                .iter()
                .all(|t| attr(t, "class") != Some("warning"))
        );
        assert!(said(&line(Some(STALE_WARNING))).contains(STALE_WARNING));
    }

    #[test]
    fn the_notice_is_text_and_absent_without_a_failure() {
        let h = html(|| view! { <Notice text=Some("<b>x</b>".to_string()) /> }.into_any());
        assert!(h.contains("&lt;b&gt;x&lt;/b&gt;"), "{h}");
        assert_eq!(attr(tags(&h, "p")[0], "role"), Some("status"));
        assert!(tags(&html(|| view! { <Notice text=None /> }.into_any()), "p").is_empty());
    }
}
