//! The Overview markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`.

use kiln_api::Overview;
use leptos::prelude::*;

use crate::overview::vm::{NowRow, OverviewPage, OverviewVm, ProjectCard, WaitingItem, page};
use crate::shared::browser::use_feed;
use crate::shared::limits::LimitsRow;
use crate::shared::text::show;
use crate::shared::widgets::{FreshnessLine, Notice};

/// The Overview screen: polls `/api/overview` and draws what the view-model says.
#[component]
pub fn OverviewScreen() -> impl IntoView {
    let feed = use_feed::<Overview>("/api/overview");
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <OverviewView page=current.get() /> }
}

#[component]
pub fn OverviewView(page: OverviewPage) -> impl IntoView {
    let body = match page.overview {
        Some(vm) => view! { <OverviewBody vm=vm /> }.into_any(),
        None => {
            view! { <p class="muted">"Waiting for the first reading from the line."</p> }.into_any()
        }
    };
    view! {
        <section aria-labelledby="overview-title">
            <h1 id="overview-title">"Overview"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
}

#[component]
fn OverviewBody(vm: OverviewVm) -> impl IntoView {
    let unlisted = vm.unlisted.map(|text| view! { <p class="note">{text}</p> });
    let no_projects = vm
        .no_projects
        .map(|text| view! { <p class="muted">{text}</p> });
    view! {
        <FreshnessLine freshness=vm.freshness />
        {unlisted}
        <h2>"Projects"</h2>
        {no_projects}
        <ul class="cards">{vm.projects.into_iter().map(|p| view! { <ProjectCardView card=p /> }).collect_view()}</ul>
        <h2>"Limits"</h2>
        <LimitsRow limits=vm.limits />
        <h2>"Waiting for you"</h2>
        <WaitingList items=vm.waiting />
    }
}

#[component]
fn ProjectCardView(card: ProjectCard) -> impl IntoView {
    let now = if card.now.is_empty() {
        view! { <p class="muted">"Nothing running now."</p> }.into_any()
    } else {
        view! { <ul class="now">{card.now.iter().map(|n| view! { <NowRowView row=n.clone() /> }).collect_view()}</ul> }.into_any()
    };
    view! {
        <li class="card">
            <h3 class="title">
                <a href=card.href.clone()>{show(&card.name)}</a>
            </h3>
            <span class="chip mono">{card.state}</span>
            <dl class="facts">
                <dt>"Loops in flight"</dt>
                <dd class="mono">{card.loops_in_flight}</dd>
                <dt>"PRs awaiting"</dt>
                <dd class="mono">{card.prs_awaiting}</dd>
                <dt>"Waiting for you"</dt>
                <dd class="mono">{card.waiting}</dd>
            </dl>
            <h4>"Now"</h4>
            {now}
        </li>
    }
}

#[component]
fn NowRowView(row: NowRow) -> impl IntoView {
    view! {
        <li class="row">
            <a class="issue-link" href=row.href.clone()>
                <span class="mono key">{show(&row.key)}</span>
                " "
                <span class="title">{show(&row.title)}</span>
            </a>
            <span class="detail">{show(&row.what)}</span>
            {row.task.clone().map(|task| view! { <span class="detail task">{show(&task)}</span> })}
        </li>
    }
}

#[component]
fn WaitingList(items: Vec<WaitingItem>) -> impl IntoView {
    if items.is_empty() {
        return view! { <p class="muted">"Nothing is waiting for you."</p> }.into_any();
    }
    view! { <ul class="waiting">{items.into_iter().map(|item| view! { <WaitingRowView item=item /> }).collect_view()}</ul> }.into_any()
}

#[component]
fn WaitingRowView(item: WaitingItem) -> impl IntoView {
    let note = item
        .approve_note
        .map(|n| view! { <span class="note mono">{n}</span> });
    view! {
        <li class="row">
            <a class="issue-link" href=item.href.clone()>
                <span class="mono key">{show(&item.key)}</span>
                " "
                <span class="title">{show(&item.title)}</span>
            </a>
            <span class="chip mono">{item.kind}</span>
            <span class="detail">{show(&item.detail)}</span>
            <span class="muted mono">{show(&item.project)}</span>
            {note}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overview::sample;
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::rule_for;

    fn render(overview: &Overview) -> String {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(overview).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <OverviewView page=page /> }.into_any())
    }

    /// The text of every element carrying class `class` (spans, one level, no nesting of the same class).
    fn texts(h: &str, tag: &str, class: &str) -> Vec<String> {
        let open = format!("<{tag} class=\"{class}");
        h.match_indices(&open)
            .map(|(at, _)| {
                let from = at + h[at..].find('>').unwrap() + 1;
                said(&h[from..from + h[from..].find(&format!("</{tag}>")).unwrap()])
            })
            .collect()
    }

    #[test]
    fn overview_view_renders_text_not_markup() {
        let h = render(&sample::overview());
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(!h.contains("<img"), "{h}");
        assert!(tags(&h, "img").is_empty());
        assert!(tags(&h, "script").is_empty());
    }

    #[test]
    fn hostile_text_in_every_stored_field_stays_text() {
        let mut o = sample::overview();
        o.projects[0].name = "<script>alert(1)</script>".into();
        o.projects[0].now = vec![kiln_api::NowItem {
            key: "<i>k</i>".into(),
            title: Some("<b onclick=x>now</b>".into()),
            what: "<u>w</u>".into(),
            task: Some("<s>t</s>".into()),
        }];
        o.waiting[0].detail = "&lt;i&gt;<svg onload=x>".into();
        o.limits.merging = Some(kiln_api::MergingNote {
            held: true,
            reason: "<iframe src=x>".into(),
        });
        let h = render(&o);
        for tag in ["script", "b", "svg", "iframe", "i", "img"] {
            // The brand svg is in the shell, not here.
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(
            h.contains("&amp;lt;i&amp;gt;"),
            "an entity in the data is shown as typed"
        );
    }

    #[test]
    fn a_long_unbroken_title_wraps() {
        let mut o = sample::overview();
        o.waiting[0].title = Some("W".repeat(5_000));
        let h = render(&o);
        let titles = tags(&h, "span")
            .into_iter()
            .filter(|t| attr(t, "class") == Some("title"))
            .count();
        assert!(titles >= 1, "{h}");
        assert!(h.contains(&"W".repeat(5_000)));
        let css = rule_for("title").expect("a .title rule");
        assert!(
            css.replace(' ', "").contains("overflow-wrap:anywhere"),
            "{css}"
        );
    }

    #[test]
    fn status_is_written_as_text() {
        let h = render(&sample::overview());
        let mut chips = texts(&h, "span", "chip mono");
        chips.sort();
        assert_eq!(
            chips,
            [
                "Active", "Active", "Approve", "Approve", "Decide", "Held", "Paused"
            ]
        );
        // No chip is told apart by an extra colour class: they all share the one neutral class.
        assert!(
            tags(&h, "span")
                .iter()
                .filter(|t| attr(t, "class").is_some_and(|c| c.contains("chip")))
                .all(|t| attr(t, "class") == Some("chip mono"))
        );
    }

    #[test]
    fn each_project_name_links_to_its_line() {
        let h = render(&sample::overview());
        let hrefs: Vec<_> = tags(&h, "a")
            .iter()
            .filter_map(|t| attr(t, "href"))
            .filter(|h| h.starts_with("#/line/"))
            .collect();
        assert_eq!(hrefs, ["#/line/cityloom", "#/line/forge", "#/line/tools"]);
    }

    #[test]
    fn each_project_card_shows_its_numbers_and_what_is_running() {
        let h = render(&sample::overview());
        assert_eq!(
            tags(&h, "li")
                .iter()
                .filter(|t| attr(t, "class") == Some("card"))
                .count(),
            3
        );
        let text = said(&h);
        for want in [
            "cityloom",
            "forge",
            "tools",
            "2/5",
            "Loops in flight",
            "PRs awaiting",
            "CLM-904",
            "Widen the street editor",
            "building",
            "Nothing running now.",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn the_limits_row_shows_all_four_limits() {
        let text = said(&render(&sample::overview()));
        for want in [
            "In flight",
            "3/5",
            "4/5",
            "Merging",
            "Held",
            "deploy pending",
            "Heavy builds",
            "1/2",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn waiting_rows_link_to_the_issue_and_show_title_or_key() {
        let h = render(&sample::overview());
        let hrefs: Vec<_> = tags(&h, "a")
            .iter()
            .filter_map(|t| attr(t, "href"))
            .filter(|h| h.starts_with("#/issue/"))
            .collect();
        // The Now lists first (CLM-904 and CLM-901 in cityloom, TOOLS-6 in tools), then the waiting rows.
        assert_eq!(
            hrefs,
            [
                "#/issue/CLM-904",
                "#/issue/CLM-901",
                "#/issue/TOOLS-6",
                "#/issue/CLM-904",
                "#/issue/CLM-901",
                "#/issue/TOOLS-6"
            ]
        );
        let titles = texts(&h, "span", "title");
        assert!(titles.contains(&"Widen the street editor".to_string()));
        assert!(
            titles.contains(&"CLM-901".to_string()),
            "the key stands in for a missing title: {titles:?}"
        );
        assert!(said(&h).contains("Handed back: needs a decision"));
    }

    #[test]
    fn approve_rows_say_approve_on_github_as_plain_text_and_nothing_approves() {
        let h = render(&sample::overview());
        assert_eq!(h.matches("Approve on GitHub").count(), 2);
        assert_eq!(
            tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(),
            0
        );
        // Every link is an in-app link (an issue or a project's line); none leads away.
        assert!(tags(&h, "a").iter().all(|t| {
            attr(t, "href").is_some_and(|h| h.starts_with("#/issue/") || h.starts_with("#/line/"))
        }));
        let notes = texts(&h, "span", "note mono");
        assert_eq!(notes, ["Approve on GitHub", "Approve on GitHub"]);
    }

    #[test]
    fn a_stale_overview_shows_the_warning() {
        let mut o = sample::overview();
        o.fresh.stale = true;
        let text = said(&render(&o));
        assert!(text.contains("Last recorded 2024-02-29 13:52 UTC"));
        assert!(
            text.contains(
                "The line has not recorded anything for a while. What you see may be old."
            )
        );
        let fresh = said(&render(&sample::overview()));
        assert!(!fresh.contains("may be old"));
    }

    #[test]
    fn a_failed_poll_notice_and_the_last_data_show_together() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::overview()).unwrap()),
            1_709_214_720,
        );
        feed.apply(Err(crate::shared::api::ApiFailure::Busy), 1_709_214_725);
        let page = page(&feed);
        let text = said(&html(move || {
            view! { <OverviewView page=page /> }.into_any()
        }));
        assert!(
            text.contains(
                "Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."
            ),
            "{text}"
        );
        assert!(text.contains("Widen the street editor"));
    }

    #[test]
    fn the_unlisted_note_and_the_no_projects_text_show_only_when_they_apply() {
        let plain = said(&render(&sample::overview()));
        assert!(
            !plain.contains("not set up for") && !plain.contains("No projects are set up"),
            "{plain}"
        );
        let mut o = sample::overview();
        o.unlisted_issues = 2;
        let text = said(&render(&o));
        assert!(
            text.contains("2 issues are in projects this GUI is not set up for."),
            "{text}"
        );
        o.projects.clear();
        let text = said(&render(&o));
        assert!(
            text.contains("No projects are set up in kiln-gui.toml."),
            "{text}"
        );
    }

    #[test]
    fn empty_states_are_written_out() {
        let mut o = sample::overview();
        o.projects.clear();
        o.waiting.clear();
        let text = said(&render(&o));
        assert!(text.contains("Nothing is waiting for you."));
        let before = said(&html(|| {
            view! { <OverviewView page=OverviewPage { notice: None, overview: None } /> }.into_any()
        }));
        assert!(before.contains("Waiting for the first reading from the line."));
    }
}
