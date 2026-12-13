//! The Line markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`.

use kiln_api::{Line, Overview};
use leptos::prelude::*;

use crate::line::vm::{
    CardVm, ChoosePage, ChooseVm, ColumnVm, LinePage, LineState, LineVm, choose_page, line_path,
    page,
};
use crate::shared::browser::use_feed;
use crate::shared::text::show;
use crate::shared::widgets::{FreshnessLine, Notice};

const FIRST_READING: &str = "Waiting for the first reading from the line.";

/// The Line screen: a project's line, or (for `#/line`) the list of projects to choose from.
#[component]
pub fn LineScreen(project: String) -> AnyView {
    if project.is_empty() {
        view! { <ChooseScreen /> }.into_any()
    } else {
        view! { <ProjectScreen project=project /> }.into_any()
    }
}

#[component]
fn ProjectScreen(project: String) -> impl IntoView {
    let feed = use_feed::<Line>(line_path(&project));
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <LineView page=current.get() /> }
}

#[component]
fn ChooseScreen() -> impl IntoView {
    let feed = use_feed::<Overview>("/api/overview");
    let current = Memo::new(move |_| feed.with(choose_page));
    move || view! { <ChooseView page=current.get() /> }
}

#[component]
pub fn LineView(page: LinePage) -> AnyView {
    let body = match page.state {
        LineState::Ready(vm) => view! { <LineBody vm=vm /> }.into_any(),
        LineState::NotFound { back } => view! {
            <p>{crate::line::vm::NO_SUCH_PROJECT}</p>
            <p>
                <a href=back>"Choose a project"</a>
            </p>
        }
        .into_any(),
        LineState::Loading => view! { <p class="muted">{FIRST_READING}</p> }.into_any(),
    };
    view! {
        <section aria-labelledby="line-title">
            <h1 id="line-title">"Line"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
    .into_any()
}

#[component]
fn LineBody(vm: LineVm) -> impl IntoView {
    view! {
        <h2 class="title">{show(&vm.project)}</h2>
        <FreshnessLine freshness=vm.freshness />
        <ol class="columns">{vm.columns.into_iter().map(|c| view! { <ColumnView column=c /> }).collect_view()}</ol>
    }
}

#[component]
fn ColumnView(column: ColumnVm) -> impl IntoView {
    let body = match column.empty {
        Some(text) => view! { <p class="muted">{text}</p> }.into_any(),
        None => view! { <ul class="stack">{column.cards.into_iter().map(|c| view! { <CardView card=c /> }).collect_view()}</ul> }.into_any(),
    };
    view! {
        <li class="column">
            <h3>
                {column.heading}
                " "
                <span class="chip mono">{column.count}</span>
            </h3>
            {body}
        </li>
    }
}

#[component]
fn CardView(card: CardVm) -> impl IntoView {
    let title = card
        .title
        .map(|t| view! { <span class="title">{show(&t)}</span> });
    let pr = card.pr.map(|pr| view! { <span class="mono">{pr}</span> });
    let waits = card.waits.map(|w| view! { <p class="note">{show(&w)}</p> });
    view! {
        <li class="card">
            {title}
            <a class="issue-link mono key" href=card.href>
                {show(&card.key)}
            </a>
            <p class="detail">{card.owner} ", " {card.place}</p>
            {pr}
            {waits}
        </li>
    }
}

#[component]
pub fn ChooseView(page: ChoosePage) -> AnyView {
    let body = match page.choose {
        Some(vm) => view! { <ChooseBody vm=vm /> }.into_any(),
        None => view! { <p class="muted">{FIRST_READING}</p> }.into_any(),
    };
    view! {
        <section aria-labelledby="line-title">
            <h1 id="line-title">"Line"</h1>
            <Notice text=page.notice />
            {body}
        </section>
    }
    .into_any()
}

#[component]
fn ChooseBody(vm: ChooseVm) -> impl IntoView {
    let list = if vm.projects.is_empty() {
        view! { <p class="muted">"No projects yet."</p> }.into_any()
    } else {
        view! {
            <ul class="stack">
                {vm
                    .projects
                    .into_iter()
                    .map(|p| view! { <li class="row"><a class="issue-link title" href=p.href>{show(&p.name)}</a></li> })
                    .collect_view()}
            </ul>
        }
        .into_any()
    };
    view! {
        <h2>"Choose a project"</h2>
        <FreshnessLine freshness=vm.freshness />
        {list}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::sample::{self, HOSTILE};
    use crate::line::vm::{LineState, choose_page, page};
    use crate::shared::api::ApiFailure;
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::rule_for;
    use kiln_api::{Line, Overview};

    fn render(line: &Line) -> String {
        let mut feed = Feed::<Line>::default();
        feed.apply(Ok(serde_json::to_string(line).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <LineView page=page /> }.into_any())
    }

    fn hrefs(h: &str) -> Vec<&str> {
        tags(h, "a")
            .iter()
            .filter_map(|t| attr(t, "href"))
            .collect()
    }

    #[test]
    fn seven_columns_each_with_a_heading_and_a_count() {
        let h = render(&sample::line());
        let headings: Vec<_> = h
            .split("<h3")
            .skip(1)
            .map(|part| said(&format!("<h3{}", &part[..part.find("</h3>").unwrap()])))
            .collect();
        assert_eq!(
            headings,
            [
                "Triage 1 issue",
                "Implement 2 issues",
                "Review 1 issue",
                "Merge 1 issue",
                "Handed back 1 issue",
                "Done 0 issues",
                "Other 0 issues"
            ]
        );
        assert_eq!(said(&h).matches("Nothing waiting here.").count(), 2);
    }

    #[test]
    fn a_card_shows_title_key_link_owner_place_and_pr_as_text() {
        let h = render(&sample::line());
        let text = said(&h);
        for want in [
            "Widen the street editor",
            "CLM-904",
            "Implement loop",
            "to build",
            "PR #7",
            "PR #8",
            "rejected 2 times, to build again",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(
            hrefs(&h),
            [
                "#/issue/CLM-910",
                "#/issue/CLM-904",
                "#/issue/CLM-905",
                "#/issue/CLM-901",
                "#/issue/CLM-902",
                "#/issue/CLM-903"
            ]
        );
    }

    #[test]
    fn a_card_without_a_title_shows_its_key_once() {
        let text = said(&render(&sample::line()));
        assert_eq!(text.matches("CLM-901").count(), 1, "{text}");
        assert_eq!(text.matches("CLM-904").count(), 1, "{text}");
    }

    #[test]
    fn waiting_cards_say_so_in_plain_text_and_nothing_acts() {
        let h = render(&sample::line());
        let text = said(&h);
        assert_eq!(
            text.matches("Waiting for you: approve the PR on GitHub")
                .count(),
            1
        );
        assert_eq!(
            text.matches("Waiting for you: decide whether the code, the plan or a test is wrong")
                .count(),
            1
        );
        assert_eq!(
            tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(),
            0
        );
        assert!(hrefs(&h).iter().all(|h| h.starts_with("#/issue/")));
        assert!(
            tags(&h, "a")
                .iter()
                .all(|t| attr(t, "rel").is_none() && attr(t, "target").is_none())
        );
    }

    #[test]
    fn hostile_titles_render_as_text() {
        let mut line = sample::line();
        line.project = "<script>alert(1)</script>".into();
        line.columns[1].cards[0].title = Some(HOSTILE.into());
        line.columns[1].cards[1].key = "<svg onload=x>".into();
        line.columns[0].cards[0].title = Some("<b onclick=x>t</b>&lt;i&gt;".into());
        let h = render(&line);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{h}");
        assert!(
            h.contains("&amp;lt;i&amp;gt;"),
            "an entity in the data is shown as typed"
        );
        for tag in ["img", "script", "svg", "b", "i", "iframe"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
    }

    #[test]
    fn a_long_unbroken_title_wraps() {
        let mut line = sample::line();
        line.columns[1].cards[0].title = Some("W".repeat(5_000));
        let h = render(&line);
        assert!(h.contains(&"W".repeat(5_000)));
        assert!(
            tags(&h, "span")
                .iter()
                .any(|t| attr(t, "class").is_some_and(|c| c.split(' ').any(|c| c == "title"))),
            "{h}"
        );
        let css = rule_for("title").expect("a .title rule");
        assert!(
            css.replace(' ', "").contains("overflow-wrap:anywhere"),
            "{css}"
        );
    }

    #[test]
    fn the_freshness_line_and_a_poll_failure_notice_show_with_the_last_data() {
        let mut feed = Feed::<Line>::default();
        feed.apply(
            Ok(serde_json::to_string(&sample::line()).unwrap()),
            1_709_214_720,
        );
        feed.apply(Err(ApiFailure::Unreachable), 1_709_214_725);
        let page = page(&feed);
        let text = said(&html(move || view! { <LineView page=page /> }.into_any()));
        assert!(
            text.contains("Last recorded 2024-02-29 13:52 UTC"),
            "{text}"
        );
        assert!(
            text.contains(
                "Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."
            ),
            "{text}"
        );
        assert!(text.contains("Widen the street editor"));
        let mut stale = sample::line();
        stale.fresh.stale = true;
        assert!(said(&render(&stale)).contains("may be old"));
    }

    #[test]
    fn loading_says_so() {
        let text = said(&html(|| {
            view! { <LineView page=page(&Feed::default()) /> }.into_any()
        }));
        assert!(
            text.contains("Waiting for the first reading from the line."),
            "{text}"
        );
    }

    #[test]
    fn an_unknown_project_says_so_with_a_link_back() {
        let mut feed = Feed::<Line>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let page = page(&feed);
        assert!(matches!(page.state, LineState::NotFound { .. }));
        let h = html(move || view! { <LineView page=page /> }.into_any());
        assert!(said(&h).contains("No project is called that."), "{h}");
        assert_eq!(hrefs(&h), ["#/line"]);
    }

    #[test]
    fn choosing_shows_the_projects_as_links_even_when_there_is_only_one() {
        let render_choose = |o: &Overview| {
            let mut feed = Feed::<Overview>::default();
            feed.apply(Ok(serde_json::to_string(o).unwrap()), 1_709_214_800);
            let page = choose_page(&feed);
            html(move || view! { <ChooseView page=page /> }.into_any())
        };
        let mut o = crate::overview::sample::overview();
        let h = render_choose(&o);
        assert!(said(&h).contains("Choose a project"));
        assert_eq!(
            hrefs(&h),
            ["#/line/cityloom", "#/line/forge", "#/line/tools"]
        );
        o.projects.truncate(1);
        let h = render_choose(&o);
        assert_eq!(hrefs(&h), ["#/line/cityloom"]);
        o.projects.clear();
        assert!(said(&render_choose(&o)).contains("No projects yet."));
    }

    #[test]
    fn hostile_project_names_in_the_choice_stay_text() {
        let mut o = crate::overview::sample::overview();
        o.projects[0].name = HOSTILE.into();
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&o).unwrap()), 1);
        let page = choose_page(&feed);
        let h = html(move || view! { <ChooseView page=page /> }.into_any());
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(tags(&h, "img").is_empty());
        assert!(hrefs(&h).iter().all(|h| h.starts_with("#/line/")));
    }

    #[test]
    fn nothing_before_the_first_poll_of_the_choice() {
        let text = said(&html(|| {
            view! { <ChooseView page=choose_page(&Feed::default()) /> }.into_any()
        }));
        assert!(
            text.contains("Waiting for the first reading from the line."),
            "{text}"
        );
    }
}
