//! The Pipeline markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`.

use kiln_api::Pipeline;
use kiln_ui::StatusTag;
use leptos::prelude::*;

use crate::ui::pipeline::vm::{CardVm, ColumnVm, FilterLink, PipelinePage, PipelineState, PipelineVm, filters, page, pipeline_path};
use crate::ui::shared::browser::use_feed;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, FreshnessLine, Notice, RunLine, Waiting};

const NO_RUN: &str = "no run recorded yet";
const FIRST_READING: &str = "Waiting for the first reading from the store.";

/// The Pipeline screen: every product's pipeline, or for `#/pipeline/<product>` that product's. The heading and filter
/// stay while the product changes; the board under them is read anew.
#[component]
pub fn PipelineScreen(#[prop(into)] product: Signal<String>) -> impl IntoView {
    let products = RwSignal::new(Vec::<String>::new());
    let links = Memo::new(move |_| filters(&products.get(), &product.get()));
    view! {
        <PipelineFrame links=links>
            {move || view! { <LiveBoard product=product.get() products=products /> }}
        </PipelineFrame>
    }
}

/// One product's board, polled for as long as it is shown. It tells the filter what products there are.
#[component]
fn LiveBoard(product: String, products: RwSignal<Vec<String>>) -> impl IntoView {
    let feed = use_feed::<Pipeline>(pipeline_path(&product));
    let current = Memo::new(move |_| feed.with(page));
    Effect::new(move |_| {
        if let Some(line) = feed.with(|f| f.data().map(|line| line.products.clone())) {
            products.set(line);
        }
    });
    move || view! { <PipelineBoard page=current.get() /> }
}

/// The screen for one reading, as tests render it.
#[component]
pub fn PipelineView(page: PipelinePage) -> impl IntoView {
    let links = match &page.state {
        PipelineState::Ready(vm) => vm.filters.clone(),
        _ => Vec::new(),
    };
    view! {
        <PipelineFrame links=Signal::stored(links)>
            <PipelineBoard page=page />
        </PipelineFrame>
    }
}

/// The heading, the filter and the chosen name over whatever board is read.
#[component]
fn PipelineFrame(#[prop(into)] links: Signal<Vec<FilterLink>>, children: Children) -> impl IntoView {
    let chosen = move || links.with(|links| links.iter().find(|l| l.current).map(|l| show(&l.label)));
    view! {
        <section aria-labelledby="line-title">
            <h1 id="line-title">"Pipeline"</h1>
            <Filter links=links />
            {move || chosen().map(|name| view! { <h2>{name}</h2> })}
            {children()}
        </section>
    }
}

#[component]
fn PipelineBoard(page: PipelinePage) -> AnyView {
    let body = match page.state {
        PipelineState::Ready(vm) => view! { <PipelineBody vm=vm /> }.into_any(),
        PipelineState::NotFound { back } => view! {
            <p>{crate::ui::pipeline::vm::NO_SUCH_PRODUCT}</p>
            <p>
                <a href=back>"Show all products"</a>
            </p>
        }
        .into_any(),
        PipelineState::Loading => view! { <Waiting text=FIRST_READING /> }.into_any(),
    };
    view! {
        <Notice text=page.notice />
        {body}
    }
    .into_any()
}

#[component]
fn PipelineBody(vm: PipelineVm) -> impl IntoView {
    view! {
        {vm.none.map(|text| view! { <Empty text=text /> })}
        <FreshnessLine freshness=vm.freshness />
        <ol class="columns">{vm.columns.into_iter().map(|c| view! { <ColumnView column=c /> }).collect_view()}</ol>
    }
}

/// Keyed by address, so a choice stays the same element, and keeps focus, as the board under it changes.
#[component]
fn Filter(#[prop(into)] links: Signal<Vec<FilterLink>>) -> impl IntoView {
    view! {
        <nav class="choice-switch choice-switch--pills" aria-label="Product">
            <For each=move || links.get() key=|link| link.href.clone() let:link>
                {
                    let href = link.href.clone();
                    let current = move || links.with(|all| all.iter().any(|l| l.current && l.href == href)).then_some("true");
                    view! {
                        <a class="choice-switch__choice" href=link.href.clone() aria-current=current>
                            {show(&link.label)}
                        </a>
                    }
                }
            </For>
        </nav>
    }
}

#[component]
fn ColumnView(column: ColumnVm) -> impl IntoView {
    let body = match column.empty {
        Some(text) => view! { <Empty text=text /> }.into_any(),
        None => view! { <ul class="stack">{column.cards.into_iter().map(|c| view! { <CardView card=c /> }).collect_view()}</ul> }.into_any(),
    };
    let phase_loop = column.phase_loop.map(|name| {
        let last = match column.last_run {
            Some(run) => view! { <RunLine run=run /> }.into_any(),
            None => view! { <span class="muted">{NO_RUN}</span> }.into_any(),
        };
        view! { <p class="detail phase-loop">{name} ": " {last}</p> }
    });
    view! {
        <li class="column">
            <h3>
                {column.heading}
                " "
                <StatusTag>{column.count}</StatusTag>
            </h3>
            {phase_loop}
            {body}
        </li>
    }
}

#[component]
fn CardView(card: CardVm) -> impl IntoView {
    // A paragraph of its own: inline, a short title ran into the key link beside it.
    let title = card.title.map(|t| view! { <p><span class="title">{show(&t)}</span></p> });
    let pr = card.pr.map(|pr| view! { <span class="mono">{pr}</span> });
    let waits = card.waits.map(|w| view! { <p class="note">{show(&w)}</p> });
    let run = card.run.map(|run| view! { <p class="detail"><RunLine run=run /></p> });
    view! {
        <li class="card">
            {card.stalled.then(|| view! { <StatusTag tone=kiln_ui::StatusTone::Stopped>{crate::ui::shared::strings::STALLED.en}</StatusTag> })}
            {title}
            <a class="issue-link mono key" href=card.href>
                {show(&card.key)}
            </a>
            <p class="detail">{show(&card.source)}</p>
            <p class="detail">{card.owner} ", " {card.place}</p>
            {pr}
            {run}
            {waits}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::pipeline::sample::{self, HOSTILE};
    use crate::ui::pipeline::vm::{PipelineState, page};
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::feed::Feed;
    use crate::ui::shared::testing::{attr, html, said, tags};
    use crate::ui::shared::theme::rule_for;
    use kiln_api::Pipeline;

    fn render(line: &Pipeline) -> String {
        let mut feed = Feed::<Pipeline>::default();
        feed.apply(Ok(serde_json::to_string(line).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <PipelineView page=page /> }.into_any())
    }

    fn hrefs(h: &str) -> Vec<&str> {
        tags(h, "a").iter().filter_map(|t| attr(t, "href")).collect()
    }

    #[test]
    fn only_stalled_cards_get_the_error_badge() {
        let mut p = sample::pipeline();
        p.columns[2].cards[0].stalled = true;
        let h = render(&p);
        assert_eq!(h.matches("status-tag--stopped\">Stalled").count(), 1);
    }

    #[test]
    fn eight_columns_each_with_a_heading_and_a_count() {
        let h = render(&sample::pipeline());
        let headings: Vec<_> = h.split("<h3").skip(1).map(|part| said(&format!("<h3{}", &part[..part.find("</h3>").unwrap()]))).collect();
        assert_eq!(
            headings,
            [
                "Intake 1 issue",
                "Plan 1 issue",
                "Build 3 issues",
                "Integrate 1 issue",
                "Deploy 1 issue",
                "Handed back 1 issue",
                "Done 0 issues",
                "Other 0 issues"
            ]
        );
        assert_eq!(said(&h).matches("Nothing waiting here.").count(), 2);
    }

    #[test]
    fn a_card_shows_title_key_link_owner_place_and_pr_as_text() {
        let h = render(&sample::pipeline());
        let text = said(&h);
        for want in ["Widen the street editor", "CLM-904", "Build loop", "to build", "PR #7", "PR #8", "rejected 2 times, to build again"] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(
            hrefs(&h),
            [
                "#/pipeline",
                "#/pipeline/Cityloom",
                "#/issue/CLM-910",
                "#/issue/CLM-911",
                "#/issue/CLM-904",
                "#/issue/CLM-905",
                "#/issue/CLM-901",
                "#/issue/CLM-902",
                "#/run/41",
                "#/issue/CLM-906",
                "#/run/41",
                "#/issue/CLM-903"
            ]
        );
    }

    #[test]
    fn each_phase_names_its_loop_and_its_last_run() {
        let h = render(&sample::pipeline());
        let text = said(&h);
        for want in ["Intake loop: no run recorded yet", "Build loop: no run recorded yet", "Integrate loop: no run recorded yet", "Deploy loop: Deploy run:"] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(text.matches("Handed back loop").count() + text.matches("Done loop").count(), 0, "{text}");
        assert!(tags(&h, "a").iter().any(|t| attr(t, "class") == Some("status-tag status-tag--warning run-link")), "{h}");
    }

    #[test]
    fn a_card_s_title_is_its_own_line_above_the_key() {
        let h = render(&sample::pipeline());
        assert!(h.contains(r#"<p><span class="title">Widen the street editor</span></p>"#), "{h}");
    }

    #[test]
    fn a_card_without_a_title_shows_its_key_once() {
        let text = said(&render(&sample::pipeline()));
        assert_eq!(text.matches("CLM-901").count(), 1, "{text}");
        assert_eq!(text.matches("CLM-904").count(), 1, "{text}");
    }

    #[test]
    fn waiting_cards_say_so_in_plain_text_and_nothing_acts() {
        let h = render(&sample::pipeline());
        let text = said(&h);
        assert_eq!(text.matches("Waiting for you: approve the PR on GitHub").count(), 1);
        assert_eq!(text.matches("Waiting for you: decide whether the code, the plan or a test is wrong").count(), 1);
        assert_eq!(tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(), 0);
        assert!(hrefs(&h).iter().all(|h| h.starts_with("#/issue/") || h.starts_with("#/run/") || h.starts_with("#/pipeline")));
        assert!(tags(&h, "a").iter().all(|t| attr(t, "rel").is_none() && attr(t, "target").is_none()));
    }

    #[test]
    fn hostile_titles_render_as_text() {
        let mut line = sample::pipeline();
        line.products = vec!["<script>alert(1)</script>".into()];
        line.columns[2].cards[0].title = Some(HOSTILE.into());
        line.columns[2].cards[1].key = "<svg onload=x>".into();
        line.columns[0].cards[0].title = Some("<b onclick=x>t</b>&lt;i&gt;".into());
        let h = render(&line);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{h}");
        assert!(h.contains("&amp;lt;i&amp;gt;"), "an entity in the data is shown as typed");
        for tag in ["img", "script", "svg", "b", "i", "iframe"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
    }

    #[test]
    fn a_long_unbroken_title_wraps() {
        let mut line = sample::pipeline();
        line.columns[2].cards[0].title = Some("W".repeat(5_000));
        let h = render(&line);
        assert!(h.contains(&"W".repeat(5_000)));
        assert!(tags(&h, "span").iter().any(|t| attr(t, "class").is_some_and(|c| c.split(' ').any(|c| c == "title"))), "{h}");
        let css = rule_for("title").expect("a .title rule");
        assert!(css.replace(' ', "").contains("overflow-wrap:anywhere"), "{css}");
    }

    #[test]
    fn the_freshness_line_and_a_poll_failure_notice_show_with_the_last_data() {
        let mut feed = Feed::<Pipeline>::default();
        feed.apply(Ok(serde_json::to_string(&sample::pipeline()).unwrap()), 1_709_214_720);
        feed.apply(Err(ApiFailure::Unreachable), 1_709_214_725);
        let page = page(&feed);
        let text = said(&html(move || view! { <PipelineView page=page /> }.into_any()));
        assert!(text.contains("Last recorded 2024-02-29 13:52 UTC"), "{text}");
        assert!(text.contains("Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."), "{text}");
        assert!(text.contains("Widen the street editor"));
        let mut stale = sample::pipeline();
        stale.fresh.stale = true;
        assert!(said(&render(&stale)).contains("may be old"));
    }

    #[test]
    fn loading_says_so() {
        let text = said(&html(|| view! { <PipelineView page=page(&Feed::default()) /> }.into_any()));
        assert!(text.contains("Waiting for the first reading from the store."), "{text}");
    }

    #[test]
    fn an_unknown_project_says_so_with_a_link_back() {
        let mut feed = Feed::<Pipeline>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let page = page(&feed);
        assert!(matches!(page.state, PipelineState::NotFound { .. }));
        let h = html(move || view! { <PipelineView page=page /> }.into_any());
        assert!(said(&h).contains("No product is called that."), "{h}");
        assert_eq!(hrefs(&h), ["#/pipeline"]);
    }

    #[test]
    fn the_filter_is_a_labelled_navigation_with_one_choice_current() {
        let h = render(&sample::pipeline());
        assert!(tags(&h, "nav").iter().any(|t| attr(t, "aria-label") == Some("Product")), "{h}");
        let current: Vec<_> = tags(&h, "a").into_iter().filter(|t| attr(t, "aria-current") == Some("true")).filter_map(|t| attr(t, "href")).collect();
        assert_eq!(current, ["#/pipeline/Cityloom"]);
        assert!(said(&h).contains("Cityloom · web"), "{h}");
    }

    #[test]
    fn a_heading_over_the_columns_names_the_selection() {
        let h = render(&sample::pipeline());
        assert_eq!(tags(&h, "h2").len(), 1);
        assert!(said(&h[h.find("<h2").unwrap()..h.find("</h2>").unwrap()]).contains("Cityloom"), "{h}");
    }

    #[test]
    fn there_is_no_empty_heading_when_nothing_is_chosen() {
        let page = page(&Feed::<Pipeline>::default());
        let h = html(move || view! { <PipelineView page=page /> }.into_any());
        assert!(tags(&h, "h2").is_empty(), "{h}");
    }
}
