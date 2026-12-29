//! The page frame every screen sits in: the design system's site header (brand and navigation) and the main region.

use kiln_ui::{Brand, NavLink, SiteHeader, SiteNav};
use leptos::prelude::*;

use crate::ui::shared::nav::NavItem;

/// The brand mark: drawn inline with the theme's accent tokens, no image file.
#[component]
fn Mark() -> impl IntoView {
    view! {
        <svg viewBox="0 0 24 24" width="28" height="28" aria-hidden="true" focusable="false">
            <rect width="24" height="24" rx="6" style="fill:var(--accent)" />
            <path d="M6 16h12M9 16V8h6v8" style="fill:none;stroke:var(--accent-ink);stroke-width:2;stroke-linecap:round;stroke-linejoin:round" />
        </svg>
    }
}

#[component]
pub fn Shell(#[prop(into)] nav: Signal<Vec<NavItem>>, children: Children) -> impl IntoView {
    view! {
        <SiteHeader>
            <Brand href="#/overview" attr:aria-label="Kiln, overview">
                <Mark />
                <span>"Kiln"</span>
            </Brand>
            <SiteNav label="Main">
                {move || {
                    nav.get().into_iter().map(|item| view! { <NavLink href=item.href current=item.current>{item.label}</NavLink> }).collect_view()
                }}
            </SiteNav>
        </SiteHeader>
        <main>{children()}</main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::shared::nav::nav_items;
    use crate::ui::shared::router::Route;
    use crate::ui::shared::testing::{attr, html, said, tags};
    use crate::ui::shared::theme::{CSS, rule_for, tokens, without_tokens};

    fn render(route: &Route) -> String {
        let items = nav_items(route);
        html(move || view! { <Shell nav=Signal::stored(items)>"content"</Shell> }.into_any())
    }

    #[test]
    fn there_is_no_language_switch_and_no_french() {
        let h = render(&Route::Overview);
        let index = include_str!("../../../index.html");
        let css = CSS;
        for page in [h.as_str(), index, css] {
            assert!(!page.contains("lang-switch"), "{page}");
            for word in ["Aper\u{e7}u", "Cha\u{ee}ne", "Fran\u{e7}ais", "hreflang", "lang=\"fr", "lang=\"FR"] {
                assert!(!page.contains(word), "{word}");
            }
        }
        assert!(index.contains("<html lang=\"en\" data-brand=\"kiln\">"));
        assert!(tags(&h, "button").is_empty());
    }

    /// Every screen drawn inside the shell, from its sample data: every route.
    fn every_screen_in_its_shell() -> Vec<(&'static str, String)> {
        use crate::ui::shared::feed::Feed;

        fn feed<T: serde::de::DeserializeOwned>(value: &impl serde::Serialize) -> Feed<T> {
            let mut feed = Feed::<T>::default();
            feed.apply(Ok(serde_json::to_string(value).unwrap()), 1_709_214_800);
            feed
        }
        fn shell(route: &Route, content: AnyView) -> String {
            let items = nav_items(route);
            html(move || view! { <Shell nav=Signal::stored(items)>{content}</Shell> }.into_any())
        }

        let owner = Owner::new();
        owner.set();
        let overview = crate::ui::overview::sample::overview();
        let overview_page = crate::ui::overview::vm::page(&feed(&overview));
        let running_page = crate::ui::overview::running::page(&feed(&crate::ui::overview::sample::running()));
        let pipeline_page = crate::ui::pipeline::vm::page(&feed(&crate::ui::pipeline::sample::pipeline()));
        let run_page = crate::ui::run::vm::page(&feed(&crate::ui::run::sample::run()));
        let issue_page = crate::ui::issue::vm::page(&feed(&crate::ui::issue::sample::issue()));
        let activity_page = crate::ui::activity::vm::page(&feed(&crate::ui::activity::sample::activity()), 1_709_215_200);
        let health_page = crate::ui::health::vm::page(&feed(&crate::ui::health::sample::recorded()));
        let row = kiln_api::ProjectRow { id: "p1".into(), name: "web".into(), product: "Shop".into(), paused: true };
        let projects_page = crate::ui::projects::vm::page(&feed(&kiln_api::Projects {
            projects: vec![row.clone(), kiln_api::ProjectRow { id: "p2".into(), paused: false, ..row }],
        }));
        vec![
            (
                "overview",
                shell(
                    &Route::Overview,
                    view! {
                        <crate::ui::overview::view::OverviewView page=overview_page>
                            <crate::ui::overview::running::RunningView page=running_page />
                        </crate::ui::overview::view::OverviewView>
                    }
                    .into_any(),
                ),
            ),
            (
                "pipeline",
                shell(&Route::Pipeline("cityloom".into()), {
                    owner.set();
                    view! { <crate::ui::pipeline::view::PipelineView page=pipeline_page /> }.into_any()
                }),
            ),
            ("run", shell(&Route::Run(41), view! { <crate::ui::run::view::RunView page=run_page /> }.into_any())),
            ("issue", shell(&Route::Issue("CLM-904".into()), view! { <crate::ui::issue::view::IssueView page=issue_page /> }.into_any())),
            (
                "activity",
                shell(&Route::Agent { issue: "CLM-12".into(), station: "implement".into(), started_at: 1 }, {
                    // Its list needs a reactive owner when it is made, as every screen has in the app.
                    owner.set();
                    view! { <crate::ui::activity::view::ActivityView page=Signal::stored(activity_page) /> }.into_any()
                }),
            ),
            ("projects", {
                owner.set();
                let on_change = Callback::new(|_| {});
                shell(
                    &Route::Projects,
                    view! { <crate::ui::projects::view::ProjectsView page=projects_page busy=Signal::stored(false) failure=Signal::stored(None) on_change=on_change /> }
                        .into_any(),
                )
            }),
            ("health", shell(&Route::Health, view! { <crate::ui::health::view::HealthView page=health_page /> }.into_any())),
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
            for word in ["lang=", "hreflang", "Aper\u{e7}u", "Cha\u{ee}ne", "Fran\u{e7}ais"] {
                assert!(!page.contains(word), "{name} contains {word}");
            }
        }
    }

    #[test]
    fn the_shell_has_the_shared_header_a_main_region_and_the_four_nav_links() {
        let h = render(&Route::Health);
        assert_eq!(attr(tags(&h, "header")[0], "class"), Some("site-header"));
        assert_eq!(tags(&h, "main").len(), 1);
        assert!(said(&h).ends_with("content"));
        let links = tags(&h, "a");
        assert_eq!((attr(links[0], "class"), attr(links[0], "aria-label")), (Some("brand"), Some("Kiln, overview")));
        let nav = tags(&h, "nav");
        assert_eq!((attr(nav[0], "class"), attr(nav[0], "aria-label")), (Some("site-nav"), Some("Main")));
        let hrefs: Vec<_> = links[1..].iter().map(|t| attr(t, "href").unwrap()).collect();
        assert_eq!(hrefs, ["#/overview", "#/pipeline", "#/projects", "#/health"]);
        let current: Vec<_> = links.iter().filter(|t| attr(t, "aria-current").is_some()).collect();
        assert_eq!(current.len(), 1);
        assert_eq!((attr(current[0], "aria-current"), attr(current[0], "href")), (Some("page"), Some("#/health")));
    }

    #[test]
    fn there_is_no_skip_link() {
        assert!(!said(&render(&Route::Overview)).contains("Skip to"));
    }

    #[test]
    fn the_brand_mark_is_inline_and_uses_the_accent_tokens() {
        let h = render(&Route::Overview);
        assert!(tags(&h, "img").is_empty());
        assert_eq!(tags(&h, "svg").len(), 1);
        assert!(h.contains("fill:var(--accent)") && h.contains("stroke:var(--accent-ink)"), "{h}");
    }

    #[test]
    fn each_header_link_is_at_least_44px_high() {
        for selector in [".brand {", ".site-nav a {"] {
            let rule = kiln_ui::CSS.lines().find(|l| l.starts_with(selector)).expect(selector);
            assert!(rule.contains("min-height: var(--touch)"), "{rule}");
        }
        for (name, value) in [("--touch", "var(--target)"), ("--target", "44px")] {
            assert!(tokens().iter().any(|(k, v)| k == name && v == value), "{name}");
        }
    }

    #[test]
    fn the_token_table_has_the_dark_and_light_sets() {
        let css = CSS;
        let dark = tokens();
        let get = |k: &str| dark.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!((get("--accent"), get("--accent-ink")), (Some("#8ccf4d"), Some("#0b0e13")));
        let light = css.split("prefers-color-scheme: light").nth(1).expect("a light set").replace(' ', "");
        assert!(light.contains("--accent:#3d7a1c;") && light.contains("--accent-ink:#ffffff;"), "{light}");
        assert!(css.contains("--radius: 8px") && css.contains("--hair: 1px"));
    }

    #[test]
    fn no_rule_outside_the_token_table_writes_a_raw_colour() {
        let rules = without_tokens();
        for part in [rules.as_str()] {
            for (at, _) in part.match_indices('#') {
                let hex = part[at + 1..].chars().take_while(|c| c.is_ascii_hexdigit()).count();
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
        let css: String = CSS.split_whitespace().collect();
        let reduced = css.split("@media(prefers-reduced-motion:reduce)").nth(1).expect("a reduced-motion block");
        assert!(reduced.contains("transition:none!important") && reduced.contains("animation:none!important"));
        assert!(css.contains(":focus-visible{outline:2pxsolidvar(--focus);"));
    }

    #[test]
    fn the_accent_never_marks_pass_or_fail() {
        // Chips are neutral: their rule names no accent, and no pass/fail class exists.
        let chip = rule_for("chip").expect(".chip rule");
        assert!(!chip.contains("--accent"), "{chip}");
        let css = CSS;
        for word in [".pass", ".fail", ".ok", ".error", ".success", ".danger"] {
            assert!(!css.contains(word), "{word}");
        }
    }
}
