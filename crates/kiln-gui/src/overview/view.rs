//! The Overview markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`.

use kiln_api::{Overview, Running};
use kiln_ui::{FactItem, FactList, Record, RecordList, StatusTag};
use leptos::prelude::*;

use crate::overview::running::{self, RunningView};
use crate::overview::vm::{GroupVm, NowRow, OverviewPage, OverviewVm, ProjectCard, WaitingItem, page};
use crate::shared::banner::Freshness;
use crate::shared::browser::use_feed;
use crate::shared::limits::LimitsRow;
use crate::shared::rows::RowView;
use crate::shared::text::show;
use crate::shared::widgets::{Empty, FreshnessLine, Notice, Waiting};

/// The Overview screen: polls `/api/overview` and `/api/running` and draws what the view-models say.
#[component]
pub fn OverviewScreen() -> impl IntoView {
    let feed = use_feed::<Overview>("/api/overview");
    let current = Memo::new(move |_| feed.with(page));
    let running_feed = use_feed::<Running>("/api/running");
    let running_now = Memo::new(move |_| running_feed.with(running::page));
    view! {
        <OverviewView page=current>
            <RunningView page=running_now />
        </OverviewView>
    }
}

/// The page: what needs a person, then "Running now", then the rest. Its children are the "Running now" section, which
/// has its own feed. They are drawn once: a new reading of the overview changes what is around them and leaves them, and
/// a reader's focus among them, alone.
#[component]
pub fn OverviewView(#[prop(into)] page: Signal<OverviewPage>, children: Children) -> impl IntoView {
    let notice = Memo::new(move |_| page.with(|p| p.notice.clone()));
    let overview = Memo::new(move |_| page.with(|p| p.overview.clone()));
    let recorded = Memo::new(move |_| overview.with(|o| o.as_ref().map(|vm| (vm.freshness.clone(), vm.unlisted.clone()))));
    view! {
        <section aria-labelledby="overview-title">
            <h1 id="overview-title">"Overview"</h1>
            {move || view! { <Notice text=notice.get() /> }}
            {move || recorded.get().map(|(freshness, unlisted)| view! { <Recorded freshness=freshness unlisted=unlisted /> })}
            {move || overview.get().map(|vm| view! { <NeedsYou items=vm.waiting check=vm.check /> })}
            {children()}
            {move || match overview.get() {
                Some(vm) => view! { <OverviewBody vm=vm /> }.into_any(),
                None => view! { <Waiting text="Waiting for the first reading from the line." /> }.into_any(),
            }}
        </section>
    }
}

/// When the line last recorded, and what the configuration leaves out.
#[component]
fn Recorded(freshness: Freshness, unlisted: Option<String>) -> impl IntoView {
    view! {
        <FreshnessLine freshness=freshness />
        {unlisted.map(|text| view! { <p class="note">{text}</p> })}
    }
}

#[component]
fn OverviewBody(vm: OverviewVm) -> impl IntoView {
    let no_projects = vm.no_projects.map(|text| view! { <Empty text=text /> });
    view! {
        <h2>"Projects"</h2>
        {no_projects}
        <ul class="cards">{vm.projects.into_iter().map(|p| view! { <ProjectCardView card=p /> }).collect_view()}</ul>
        <h2>"Limits"</h2>
        <LimitsRow limits=vm.limits />
        {vm.no_action.map(|group| view! { <GroupView group=group /> })}
    }
}

/// What needs a person, above everything that only reports.
#[component]
fn NeedsYou(items: Vec<WaitingItem>, check: Option<GroupVm>) -> impl IntoView {
    view! {
        <h2>"Waiting for you"</h2>
        <WaitingList items=items />
        {check.map(|group| view! { <GroupView group=group /> })}
    }
}

#[component]
fn GroupView(group: GroupVm) -> impl IntoView {
    view! {
        <h2>{group.title}</h2>
        <RecordList>{group.rows.into_iter().map(|row| view! { <RowView row=row /> }).collect_view()}</RecordList>
    }
}

#[component]
fn ProjectCardView(card: ProjectCard) -> impl IntoView {
    let now = if card.now.is_empty() {
        view! { <Empty text="Nothing running now." /> }.into_any()
    } else {
        view! { <RecordList>{card.now.iter().map(|n| view! { <NowRowView row=n.clone() /> }).collect_view()}</RecordList> }.into_any()
    };
    view! {
        <li class="card">
            <h3 class="title">
                <a href=card.href.clone()>{show(&card.name)}</a>
            </h3>
            <p class="detail">{show(&card.product)}</p>
            <StatusTag>{card.state}</StatusTag>
            <FactList>
                <FactItem label="Loops in flight">
                    <span class="mono">{card.loops_in_flight}</span>
                </FactItem>
                <FactItem label="PRs awaiting">
                    <span class="mono">{card.prs_awaiting}</span>
                </FactItem>
                <FactItem label="Waiting for you">
                    <span class="mono">{card.waiting}</span>
                </FactItem>
            </FactList>
            <h4>"Now"</h4>
            {now}
        </li>
    }
}

#[component]
fn NowRowView(row: NowRow) -> impl IntoView {
    let detail = move || {
        let task = row.task.map(|task| view! { <div>{show(&task)}</div> });
        view! {
            <div>{show(&row.what)}</div>
            {task}
        }
    };
    view! { <Record code=row.key title=row.title href=row.href detail=detail /> }
}

#[component]
fn WaitingList(items: Vec<WaitingItem>) -> impl IntoView {
    if items.is_empty() {
        return view! { <Empty text="Nothing is waiting for you." /> }.into_any();
    }
    view! { <RecordList>{items.into_iter().map(|item| view! { <WaitingRowView item=item /> }).collect_view()}</RecordList> }.into_any()
}

#[component]
fn WaitingRowView(item: WaitingItem) -> impl IntoView {
    let detail = move || show(&item.detail);
    let aside = move || {
        let note = item.approve_note.map(|n| view! { <span class="note mono">{n}</span> });
        view! {
            <StatusTag>{item.kind}</StatusTag>
            <span class="muted mono">{show(&item.project)}</span>
            {note}
        }
    };
    view! { <Record code=item.key title=item.title href=item.href detail=detail aside=aside /> }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overview::sample;
    use crate::shared::feed::Feed;
    use crate::shared::testing::{attr, html, said, tags};
    use crate::shared::theme::shared_rule;

    fn render(overview: &Overview) -> String {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(overview).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <OverviewView page=Signal::stored(page)>""</OverviewView> }.into_any())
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
    fn the_running_section_comes_before_the_project_cards() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&sample::overview()).unwrap()), 1_709_214_800);
        for page in [page(&feed), OverviewPage { notice: None, overview: None }] {
            let loaded = page.overview.is_some();
            let h = html(move || view! { <OverviewView page=Signal::stored(page)><p>"the running list"</p></OverviewView> }.into_any());
            let at = |part: &str| h.find(part).unwrap_or_else(|| panic!("{part}: {h}"));
            assert!(at("overview-title") < at("the running list"), "{h}");
            if loaded {
                assert!(at("the running list") < at("class=\"cards\""), "{h}");
            }
        }
    }

    /// Above the "Running now" heading, so that neither reads as part of that section.
    #[test]
    fn when_the_line_last_recorded_and_the_unlisted_note_come_before_the_running_section() {
        let mut o = sample::overview();
        o.unlisted_issues = 2;
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&o).unwrap()), 1_709_214_800);
        let page = page(&feed);
        let h = html(move || view! { <OverviewView page=Signal::stored(page)><p>"the running list"</p></OverviewView> }.into_any());
        let at = |part: &str| h.find(part).unwrap_or_else(|| panic!("{part}: {h}"));
        assert!(at("Last recorded") < at("the running list"), "{h}");
        assert!(at("Kiln does not run") < at("the running list"), "{h}");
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
        o.limits.merging = Some(kiln_api::MergingNote { held: true, reason: "<iframe src=x>".into() });
        let h = render(&o);
        for tag in ["script", "b", "svg", "iframe", "i", "img"] {
            // The brand svg is in the shell, not here.
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(h.contains("&amp;lt;i&amp;gt;"), "an entity in the data is shown as typed");
    }

    #[test]
    fn a_long_unbroken_title_or_tag_wraps() {
        let mut o = sample::overview();
        o.waiting[0].title = Some("W".repeat(5_000));
        let h = render(&o);
        let titles = tags(&h, "a").into_iter().filter(|t| attr(t, "class") == Some("record__title")).count();
        assert!(titles >= 1, "{h}");
        assert!(h.contains(&"W".repeat(5_000)));
        let css = shared_rule("record__title").expect("a title rule");
        assert!(css.contains("overflow-wrap: anywhere"), "{css}");
        let tag = shared_rule("status-tag").expect("a tag rule");
        assert!(tag.contains("overflow-wrap: break-word") && tag.contains("max-width: 100%"), "{tag}");
    }

    #[test]
    fn status_is_written_as_text() {
        let h = render(&sample::overview());
        let mut chips = texts(&h, "span", "status-tag");
        chips.sort();
        assert_eq!(chips, ["Active", "Active", "Approve", "Approve", "Decide", "Held", "Paused"]);
        // No tag is told apart by a colour: they are all neutral.
        assert!(!h.contains("status-tag--"), "{h}");
    }

    #[test]
    fn each_project_name_links_to_its_line() {
        let h = render(&sample::overview());
        let hrefs: Vec<_> = tags(&h, "a").iter().filter_map(|t| attr(t, "href")).filter(|h| h.starts_with("#/pipeline/")).collect();
        assert_eq!(hrefs, ["#/pipeline/Cityloom", "#/pipeline/Cityloom", "#/pipeline/Tools"]);
    }

    #[test]
    fn each_project_card_shows_its_numbers_and_what_is_running() {
        let h = render(&sample::overview());
        assert_eq!(tags(&h, "li").iter().filter(|t| attr(t, "class") == Some("card")).count(), 3);
        let text = said(&h);
        for want in
            ["cityloom", "forge", "tools", "2/5", "Loops in flight", "PRs awaiting", "CLM-904", "Widen the street editor", "building", "Nothing running now."]
        {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn the_limits_row_shows_all_four_limits() {
        let text = said(&render(&sample::overview()));
        for want in ["Cityloom", "Tools", "In flight", "2/5", "1/3", "3/4", "Merging", "Held", "deploy pending", "Heavy builds", "1/2"] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn waiting_rows_link_to_the_issue_and_show_title_or_key() {
        let h = render(&sample::overview());
        let hrefs: Vec<_> = tags(&h, "a").iter().filter_map(|t| attr(t, "href")).filter(|h| h.starts_with("#/issue/")).collect();
        // The waiting rows first, then the Now lists (CLM-904 and CLM-901 in cityloom, TOOLS-6 in tools).
        assert_eq!(hrefs, ["#/issue/CLM-904", "#/issue/CLM-901", "#/issue/TOOLS-6", "#/issue/CLM-904", "#/issue/CLM-901", "#/issue/TOOLS-6"]);
        let text = said(&h);
        assert!(text.contains("CLM-904 Widen the street editor"), "{text}");
        assert!(text.contains("CLM-901 CLM-901"), "the key stands in for a missing title: {text}");
        assert!(said(&h).contains("Handed back: needs a decision"));
    }

    #[test]
    fn approve_rows_say_approve_on_github_as_plain_text_and_nothing_approves() {
        let h = render(&sample::overview());
        assert_eq!(h.matches("Approve on GitHub").count(), 2);
        assert_eq!(tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(), 0);
        // Every link is an in-app link (an issue or a project's line); none leads away.
        assert!(tags(&h, "a").iter().all(|t| { attr(t, "href").is_some_and(|h| h.starts_with("#/issue/") || h.starts_with("#/pipeline/")) }));
        let notes = texts(&h, "span", "note mono");
        assert_eq!(notes, ["Approve on GitHub", "Approve on GitHub"]);
    }

    #[test]
    fn a_stale_overview_shows_the_warning() {
        let mut o = sample::overview();
        o.fresh.stale = true;
        let text = said(&render(&o));
        assert!(text.contains("Last recorded 2024-02-29 13:52 UTC"));
        assert!(text.contains("Not all of the line has been recorded lately. What you see may be old; Health says which repository."));
        let fresh = said(&render(&sample::overview()));
        assert!(!fresh.contains("may be old"));
    }

    #[test]
    fn a_failed_poll_notice_and_the_last_data_show_together() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&sample::overview()).unwrap()), 1_709_214_720);
        feed.apply(Err(crate::shared::api::ApiFailure::Busy), 1_709_214_725);
        let page = page(&feed);
        let text = said(&html(move || view! { <OverviewView page=Signal::stored(page)>""</OverviewView> }.into_any()));
        assert!(text.contains("Could not reach the line's store. Showing the last data from 2024-02-29 13:52 UTC."), "{text}");
        assert!(text.contains("Widen the street editor"));
    }

    #[test]
    fn the_unlisted_note_and_the_no_projects_text_show_only_when_they_apply() {
        let plain = said(&render(&sample::overview()));
        assert!(!plain.contains("Kiln does not run") && !plain.contains("No products are recorded"), "{plain}");
        let mut o = sample::overview();
        o.unlisted_issues = 2;
        let text = said(&render(&o));
        assert!(text.contains("2 issues are in projects Kiln does not run."), "{text}");
        o.projects.clear();
        let text = said(&render(&o));
        assert!(text.contains("No products are recorded yet."), "{text}");
    }

    #[test]
    fn empty_states_are_written_out() {
        let mut o = sample::overview();
        o.projects.clear();
        o.waiting.clear();
        let text = said(&render(&o));
        assert!(text.contains("Nothing is waiting for you."));
        let before = said(&html(|| view! { <OverviewView page=OverviewPage { notice: None, overview: None }>""</OverviewView> }.into_any()));
        assert!(before.contains("Waiting for the first reading from the line."));
    }

    fn with_rows() -> Overview {
        let mut o = sample::overview();
        o.check = vec![sample::row(Some("CLM-7"), "Unknown place", "#/issue/CLM-7")];
        o.no_action = vec![sample::row(Some("CLM-8"), "Waiting for the provider", "#/issue/CLM-8")];
        o
    }

    #[test]
    fn what_needs_a_person_is_at_the_top_and_no_action_at_the_bottom() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&with_rows()).unwrap()), 1_709_214_800);
        let page = page(&feed);
        let h = html(move || view! { <OverviewView page=Signal::stored(page)><p>"the running list"</p></OverviewView> }.into_any());
        let order = [">Waiting for you</h2>", ">Check (1)</h2>", "the running list", ">Projects</h2>", ">Limits</h2>", ">No action (1)</h2>"];
        let at: Vec<usize> = order.iter().map(|part| h.find(part).unwrap_or_else(|| panic!("{part}: {h}"))).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{at:?} {h}");
        let text = said(&h);
        for want in ["CLM-7", "detail of Unknown place", "Open Waiting for the provider"] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn check_and_no_action_are_hidden_when_empty() {
        let text = said(&render(&sample::overview()));
        assert!(!text.contains("Check (") && !text.contains("No action"), "{text}");
    }

    #[test]
    fn a_row_link_that_is_not_a_route_never_becomes_an_anchor_and_row_text_stays_text() {
        let mut o = sample::overview();
        o.waiting.clear();
        o.projects.clear();
        o.check = vec![
            sample::row(None, "a", "javascript:alert(1)"),
            sample::row(None, "b", "https://evil.example/"),
            sample::row(None, "c", "//evil.example"),
            sample::row(None, "<script>x</script>", "data:text/html,x"),
        ];
        o.no_action = vec![sample::row(None, "h", " #/overview"), sample::row(None, "j", "\" onmouseover=\"x")];
        let h = render(&o);
        assert!(tags(&h, "a").is_empty(), "{h}");
        assert!(tags(&h, "script").is_empty(), "{h}");
        assert!(said(&h).contains("Open a"), "{h}");
    }

    #[test]
    fn hostile_and_very_long_text_in_every_row_field_stays_text_and_wraps() {
        let mut o = sample::overview();
        let mut hostile = sample::row(None, "t", "#/health");
        hostile.title = sample::HOSTILE.into();
        hostile.detail = "<script>alert(1)</script>".into();
        hostile.link.label = "<b onclick=x>go</b>".into();
        let mut long = sample::row(Some("K"), "t", "#/health");
        long.key = Some("W".repeat(5_000));
        long.detail = "D".repeat(5_000);
        o.check = vec![hostile];
        o.no_action = vec![long];
        o.waiting.clear();
        o.projects.clear();
        let h = render(&o);
        for tag in ["img", "script", "b"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(h.contains(&"W".repeat(5_000)) && h.contains(&"D".repeat(5_000)));
        for class in ["record__title", "record__detail", "record__code"] {
            assert!(shared_rule(class).unwrap().contains("overflow-wrap: anywhere"), "{class}");
        }
        assert!(tags(&h, "div").iter().any(|t| attr(t, "class") == Some("record__detail")), "{h}");
        assert!(tags(&h, "span").iter().any(|t| attr(t, "class") == Some("record__code")), "{h}");
    }

    #[test]
    fn the_limit_cards_are_laid_out_apart() {
        let h = render(&sample::overview());
        let limits = &h[h.find(">Limits</h2>").unwrap()..];
        let grid = limits.find("class=\"cards\"").unwrap_or_else(|| panic!("{limits}"));
        assert!(grid < limits.find(">Cityloom</h3>").unwrap(), "{limits}");
    }
}
