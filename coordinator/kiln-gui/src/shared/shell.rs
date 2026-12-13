//! The page frame every screen sits in: skip link, brand, navigation and the main region.

use leptos::prelude::*;

use crate::shared::browser::focus_main;
use crate::shared::nav::NavItem;

/// The brand mark: drawn inline with the theme's accent tokens, no image file.
#[component]
fn Brand() -> impl IntoView {
    view! {
        <a class="brand mono" href="#/overview" aria-label="Kiln, overview">
            <svg class="mark" viewBox="0 0 24 24" width="28" height="28" aria-hidden="true" focusable="false">
                <rect width="24" height="24" rx="6" style="fill:var(--accent)" />
                <path d="M6 16h12M9 16V8h6v8" style="fill:none;stroke:var(--accent-ink);stroke-width:2;stroke-linecap:round;stroke-linejoin:round" />
            </svg>
            <span>"Kiln"</span>
        </a>
    }
}

#[component]
pub fn Shell(#[prop(into)] nav: Signal<Vec<NavItem>>, children: Children) -> impl IntoView {
    view! {
        // `#main` would be read by the hash router as a route, so the skip link moves focus itself.
        <a class="skip mono" href="#main" on:click=|ev| {
            ev.prevent_default();
            focus_main();
        }>"Skip to main content"</a>
        <header class="bar">
            <Brand />
            <nav aria-label="Main" class="nav mono">
                {move || {
                    nav.get()
                        .into_iter()
                        .map(|item| {
                            view! { <a class="nav-link" href=item.href aria-current=item.current.then_some("page")>{item.label}</a> }
                        })
                        .collect_view()
                }}
            </nav>
        </header>
        <main id="main" tabindex="-1">{children()}</main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::nav::nav_items;
    use crate::shared::router::Route;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::{rule_for, tokens};

    fn render(route: &Route) -> String {
        let items = nav_items(route);
        html(move || view! { <Shell nav=Signal::stored(items)>"content"</Shell> }.into_any())
    }

    #[test]
    fn there_is_no_language_switch_and_no_french() {
        let h = render(&Route::Overview);
        let index = include_str!("../../index.html");
        let css = include_str!("theme.css");
        for page in [h.as_str(), index, css] {
            assert!(!page.contains("lang-switch"), "{page}");
            for word in [
                "Aper\u{e7}u",
                "Cha\u{ee}ne",
                "Fran\u{e7}ais",
                "hreflang",
                "lang=\"fr",
                "lang=\"FR",
            ] {
                assert!(!page.contains(word), "{word}");
            }
        }
        assert!(index.contains("<html lang=\"en\">"));
        assert!(tags(&h, "button").is_empty());
    }

    /// Every screen drawn inside the shell, from its sample data: the six routes, and the line's list of projects.
    fn every_screen_in_its_shell() -> Vec<(&'static str, String)> {
        use crate::shared::feed::Feed;

        fn feed<T: serde::de::DeserializeOwned>(value: &impl serde::Serialize) -> Feed<T> {
            let mut feed = Feed::<T>::default();
            feed.apply(Ok(serde_json::to_string(value).unwrap()), 1_709_214_800);
            feed
        }
        fn shell(route: &Route, content: AnyView) -> String {
            let items = nav_items(route);
            html(move || view! { <Shell nav=Signal::stored(items)>{content}</Shell> }.into_any())
        }

        let overview = crate::overview::sample::overview();
        let overview_page = crate::overview::vm::page(&feed(&overview));
        let choose_page = crate::line::vm::choose_page(&feed(&overview));
        let line_page = crate::line::vm::page(&feed(&crate::line::sample::line()));
        let issue_page = crate::issue::vm::page(&feed(&crate::issue::sample::issue()));
        let attention_page =
            crate::attention::vm::page(&feed(&crate::attention::sample::attention()));
        let morning_page = crate::morning::vm::page(&feed(&crate::morning::sample::morning()));
        let health_page = crate::health::vm::page(&feed(&crate::health::sample::recorded()));
        vec![
            (
                "overview",
                shell(
                    &Route::Overview,
                    view! { <crate::overview::view::OverviewView page=overview_page /> }.into_any(),
                ),
            ),
            (
                "line",
                shell(
                    &Route::Line("cityloom".into()),
                    view! { <crate::line::view::LineView page=line_page /> }.into_any(),
                ),
            ),
            (
                "line choice",
                shell(
                    &Route::Line(String::new()),
                    view! { <crate::line::view::ChooseView page=choose_page /> }.into_any(),
                ),
            ),
            (
                "issue",
                shell(
                    &Route::Issue("CLM-904".into()),
                    view! { <crate::issue::view::IssueView page=issue_page /> }.into_any(),
                ),
            ),
            (
                "attention",
                shell(
                    &Route::Attention,
                    view! { <crate::attention::view::AttentionView page=attention_page /> }
                        .into_any(),
                ),
            ),
            (
                "morning",
                shell(
                    &Route::Morning,
                    view! { <crate::morning::view::MorningView page=morning_page /> }.into_any(),
                ),
            ),
            (
                "health",
                shell(
                    &Route::Health,
                    view! { <crate::health::view::HealthView page=health_page /> }.into_any(),
                ),
            ),
        ]
    }

    #[test]
    fn no_screen_has_a_language_switch_or_any_french() {
        let screens = every_screen_in_its_shell();
        assert_eq!(screens.len(), 7);
        for (name, page) in &screens {
            // The page really holds the screen: more than the shell's own text.
            assert!(said(page).len() > 100, "{name}: {page}");
            assert!(!page.contains("lang-switch"), "{name}");
            for word in [
                "lang=",
                "hreflang",
                "Aper\u{e7}u",
                "Cha\u{ee}ne",
                "Fran\u{e7}ais",
            ] {
                assert!(!page.contains(word), "{name} contains {word}");
            }
        }
    }

    #[test]
    fn the_shell_has_a_skip_link_main_region_and_the_five_nav_links() {
        let h = render(&Route::Health);
        let skip = tags(&h, "a").into_iter().next().unwrap();
        assert_eq!(attr(skip, "href"), Some("#main"));
        assert!(said(&h).starts_with("Skip to main content"));
        let main = tags(&h, "main");
        assert_eq!(
            (attr(main[0], "id"), attr(main[0], "tabindex")),
            (Some("main"), Some("-1"))
        );
        assert!(said(&h).ends_with("content"));
        let nav = tags(&h, "nav");
        assert_eq!(attr(nav[0], "aria-label"), Some("Main"));
        let links: Vec<_> = tags(&h, "a")
            .into_iter()
            .filter(|t| attr(t, "class") == Some("nav-link"))
            .collect();
        let hrefs: Vec<_> = links.iter().map(|t| attr(t, "href").unwrap()).collect();
        assert_eq!(
            hrefs,
            [
                "#/overview",
                "#/morning",
                "#/attention",
                "#/line",
                "#/health"
            ]
        );
        let current: Vec<_> = links
            .iter()
            .filter(|t| attr(t, "aria-current").is_some())
            .collect();
        assert_eq!(current.len(), 1);
        assert_eq!(
            (attr(current[0], "aria-current"), attr(current[0], "href")),
            (Some("page"), Some("#/health"))
        );
    }

    #[test]
    fn the_brand_mark_is_inline_and_uses_the_accent_tokens() {
        let h = render(&Route::Overview);
        assert!(tags(&h, "img").is_empty());
        assert_eq!(tags(&h, "svg").len(), 1);
        assert!(
            h.contains("fill:var(--accent)") && h.contains("stroke:var(--accent-ink)"),
            "{h}"
        );
    }

    #[test]
    fn the_nav_is_mono_and_each_link_is_at_least_44px_high() {
        let h = render(&Route::Overview);
        assert!(
            attr(tags(&h, "nav")[0], "class")
                .unwrap()
                .split(' ')
                .any(|c| c == "mono")
        );
        let link = rule_for("nav-link")
            .expect(".nav-link rule")
            .replace(' ', "");
        assert!(link.contains("min-height:var(--target)"), "{link}");
        assert!(tokens().iter().any(|(k, v)| k == "--target" && v == "44px"));
    }

    #[test]
    fn the_token_table_has_the_dark_and_light_sets() {
        let css = include_str!("theme.css");
        let dark = tokens();
        let get = |k: &str| dark.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(
            (get("--accent"), get("--accent-ink")),
            (Some("#8ccf4d"), Some("#0b0e13"))
        );
        let light = css
            .split("prefers-color-scheme: light")
            .nth(1)
            .expect("a light set")
            .replace(' ', "");
        assert!(
            light.contains("--accent:#3d7a1c;") && light.contains("--accent-ink:#ffffff;"),
            "{light}"
        );
        assert!(css.contains("--radius: 8px") && css.contains("--hair: 1px"));
    }

    #[test]
    fn no_rule_outside_the_token_table_writes_a_raw_colour() {
        let css = include_str!("theme.css");
        let (before, rest) = css.split_once("/* tokens:start */").unwrap();
        let after = rest.split_once("/* tokens:end */").unwrap().1;
        for part in [before, after] {
            for (at, _) in part.match_indices('#') {
                let hex = part[at + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .count();
                assert!(
                    !(3..=8).contains(&hex) || part[..at].ends_with("href=\""),
                    "raw hex near {:?}",
                    &part[at.saturating_sub(20)..(at + 12).min(part.len())]
                );
            }
            for fn_name in ["rgb(", "rgba(", "hsl(", "hsla("] {
                assert!(!part.contains(fn_name), "{fn_name}");
            }
        }
    }

    #[test]
    fn motion_is_off_under_reduced_motion_and_focus_is_visible() {
        let css: String = include_str!("theme.css").split_whitespace().collect();
        let reduced = css
            .split("@media(prefers-reduced-motion:reduce)")
            .nth(1)
            .expect("a reduced-motion block");
        assert!(
            reduced.contains("transition:none!important")
                && reduced.contains("animation:none!important")
        );
        assert!(css.contains(":focus-visible{outline:2pxsolidvar(--focus);"));
    }

    #[test]
    fn the_accent_never_marks_pass_or_fail() {
        // Chips are neutral: their rule names no accent, and no pass/fail class exists.
        let chip = rule_for("chip").expect(".chip rule");
        assert!(!chip.contains("--accent"), "{chip}");
        let css = include_str!("theme.css");
        for word in [".pass", ".fail", ".ok", ".error", ".success", ".danger"] {
            assert!(!css.contains(word), "{word}");
        }
    }
}
