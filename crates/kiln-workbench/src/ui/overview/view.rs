//! The Overview markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`.

use kiln_api::{Overview, Running};
use kiln_ui::{Record, RecordList, StatusTag};
use leptos::prelude::*;

use crate::ui::overview::running::{self, RunningView};
use crate::ui::overview::vm::{CompletedItem, MetricsMonth, OverviewPage, ProgressVm, WaitingItem, page};
use crate::ui::shared::banner::Freshness;
use crate::ui::shared::browser::use_feed;
use crate::ui::shared::rows::{RowView, RowVm};
use crate::ui::shared::strings;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, FreshnessLine, Notice, Waiting};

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

/// Progress and the overview cards. Its children are the "Running" card's
/// section, which has its own feed. They are drawn once: a new reading of the overview changes what is around them and
/// leaves them, and a reader's focus among them, alone.
#[component]
pub fn OverviewView(#[prop(into)] page: Signal<OverviewPage>, children: Children) -> impl IntoView {
    let notice = Memo::new(move |_| page.with(|p| p.notice.clone()));
    let overview = Memo::new(move |_| page.with(|p| p.overview.clone()));
    let recorded = Memo::new(move |_| overview.with(|o| o.as_ref().map(|vm| (vm.freshness.clone(), vm.unlisted.clone(), vm.no_projects))));
    // A memo for each card's rows: a new reading that leaves them alone leaves their elements, and a reader's focus.
    let progress = Memo::new(move |_| overview.with(|o| o.as_ref().and_then(|vm| vm.progress.clone())));
    let completed_rows = Memo::new(move |_| overview.with(|o| o.as_ref().map(|vm| vm.completed.clone())));
    let attention_rows = Memo::new(move |_| overview.with(|o| o.as_ref().map(|vm| (vm.waiting.clone(), vm.check.clone()))));
    let completed = move || match completed_rows.get() {
        Some(items) => view! { <CompletedList items=items /> }.into_any(),
        None => view! { <Waiting text=strings::READING_COMPLETED.en /> }.into_any(),
    };
    let metrics_rows = Memo::new(move |_| overview.with(|o| o.as_ref().map(|vm| vm.metrics.clone())));
    let metrics = move || match metrics_rows.get() {
        Some(months) => view! { <MetricsList months=months /> }.into_any(),
        None => view! { <Waiting text=strings::READING_METRICS.en /> }.into_any(),
    };
    let attention = move || match attention_rows.get() {
        Some((waiting, check)) => view! { <AttentionList waiting=waiting check=check /> }.into_any(),
        None => view! { <Waiting text=strings::READING_ATTENTION.en /> }.into_any(),
    };
    view! {
        <section aria-labelledby="overview-title">
            <h1 id="overview-title">"Overview"</h1>
            {move || view! { <Notice text=notice.get() /> }}
            {move || {
                recorded
                    .get()
                    .map(|(freshness, unlisted, no_projects)| view! { <Recorded freshness=freshness unlisted=unlisted no_projects=no_projects /> })
            }}
            {move || progress.get().map(|data| view! { <ProgressPanel data=data /> }.into_any())}
            <ul class="cards">
                <li class="card">
                    <h2>{strings::RECENTLY_COMPLETED.en}</h2>
                    {completed}
                </li>
                <li class="card">
                    <h2>{strings::NEEDS_ATTENTION.en}</h2>
                    {attention}
                </li>
                <li class="card">
                    <h2>{strings::DELIVERY.en}</h2>
                    {metrics}
                </li>
                <li class="card">{children()}</li>
            </ul>
        </section>
    }
}

#[component]
fn ProgressPanel(data: ProgressVm) -> impl IntoView {
    view! {
        <section class="card" aria-labelledby="progress-title" style:margin-bottom="var(--space-3)">
            <h2 id="progress-title" style:color=(!data.stalled.is_empty()).then_some("var(--notice-error-text)")>{show(&data.heading)}</h2>
            <div class="stack">
                <div>
                    <div>{show(&data.daemon)}" · "<a href="#/health">{strings::DAEMON_HEALTH.en}</a></div>
                    {data.sweep.map(|line| view! { <div class="muted">{show(&line)}</div> })}
                    {data.implementation.map(|line| view! { <div class="record__detail">{show(&line)}</div> })}
                </div>
                {(!data.stalled.is_empty()).then(|| view! {
                    <RecordList>{data.stalled.into_iter().map(|item| {
                        let detail = move || view! {
                            <div class="muted">{show(&item.milestone)}</div>
                            <div>{show(&item.failure)}</div>
                            <strong style:color="var(--notice-error-text)">{show(&item.reason)}</strong>
                        };
                        let aside = move || view! { <span class="muted mono">{show(&item.project)}</span> };
                        view! { <Record code=item.key title=item.title href=item.href detail=detail aside=aside /> }
                    }).collect_view()}</RecordList>
                })}
            </div>
        </section>
    }
}

/// When the line last recorded, and what the configuration leaves out.
#[component]
fn Recorded(freshness: Freshness, unlisted: Option<String>, no_projects: Option<&'static str>) -> impl IntoView {
    view! {
        <FreshnessLine freshness=freshness />
        {unlisted.map(|text| view! { <p class="note">{text}</p> })}
        {no_projects.map(|text| view! { <Empty text=text /> })}
    }
}

#[component]
fn CompletedList(items: Vec<CompletedItem>) -> impl IntoView {
    if items.is_empty() {
        return view! { <Empty text=strings::NOTHING_COMPLETED.en /> }.into_any();
    }
    view! { <RecordList>{items.into_iter().map(|item| view! { <CompletedRowView item=item /> }).collect_view()}</RecordList> }.into_any()
}

#[component]
fn CompletedRowView(item: CompletedItem) -> impl IntoView {
    let when = item.when;
    let detail = move || show(&when);
    let aside = move || view! { <span class="muted mono">{show(&item.project)}</span> };
    view! { <Record code=item.key title=item.title href=item.href detail=detail aside=aside /> }
}

/// The delivery figures, a block for each month.
#[component]
fn MetricsList(months: Vec<MetricsMonth>) -> impl IntoView {
    if months.is_empty() {
        return view! { <Empty text=strings::NOTHING_MEASURED.en /> }.into_any();
    }
    view! { <RecordList>{months.into_iter().map(|month| view! { <MetricsMonthView month=month /> }).collect_view()}</RecordList> }.into_any()
}

#[component]
fn MetricsMonthView(month: MetricsMonth) -> impl IntoView {
    let detail = move || {
        view! {
            <div>{show(&month.lead)}</div>
            {month.feature_lead.as_ref().map(|text| view! { <div>{show(text)}</div> })}
            <div>{show(&month.human_wait)}</div>
            <div>{show(&month.change_failure)}</div>
            <div class="muted">{show(&month.kinds)}</div>
            <div>{show(&month.hand_backs)}</div>
            {month.reasons.iter().map(|reason| view! { <div class="muted">{show(reason)}</div> }).collect_view()}
            {month.left_out.map(|text| view! { <div class="note">{show(&text)}</div> })}
        }
    };
    view! { <Record code=month.month title=month.requests detail=detail /> }
}

/// What waits for a person, then what one should look at.
#[component]
fn AttentionList(waiting: Vec<WaitingItem>, check: Vec<RowVm>) -> impl IntoView {
    if waiting.is_empty() && check.is_empty() {
        return view! { <Empty text=strings::NOTHING_NEEDS_ATTENTION.en /> }.into_any();
    }
    view! {
        <RecordList>
            {waiting.into_iter().map(|item| view! { <WaitingRowView item=item /> }).collect_view()}
            {check.into_iter().map(|row| view! { <RowView row=row /> }).collect_view()}
        </RecordList>
    }
    .into_any()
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
    use crate::ui::overview::sample;
    use crate::ui::shared::feed::Feed;
    use crate::ui::shared::testing::{attr, html, said, tags};
    use crate::ui::shared::theme::shared_rule;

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

    /// Above the "Running" heading, so that neither reads as part of that section.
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
        let mut o = sample::overview();
        o.completed[0].title = Some(sample::HOSTILE.into());
        o.completed[0].project = "<b>p</b>".into();
        let h = render(&o);
        assert!(tags(&h, "b").is_empty(), "{h}");
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(!h.contains("<img"), "{h}");
        assert!(tags(&h, "img").is_empty());
        assert!(tags(&h, "script").is_empty());
    }

    #[test]
    fn hostile_text_in_every_stored_field_stays_text() {
        let mut o = sample::overview();
        o.waiting[0].key = "<i>k</i>".into();
        o.waiting[0].title = Some("<b onclick=x>now</b>".into());
        o.waiting[0].project = "<u>w</u>".into();
        o.completed[0].key = "<script>alert(1)</script>".into();
        o.completed[0].title = Some("<s>t</s>".into());
        o.waiting[0].detail = "&lt;i&gt;<svg onload=x>".into();
        o.metrics[1].hand_back_reasons = vec![("<svg onload=x>reason".into(), 1)];
        o.metrics[1].month = "<u>2024</u>".into();
        let h = render(&o);
        for tag in ["script", "b", "svg", "u", "s", "i", "img"] {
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
        o.completed[0].title = Some("C".repeat(5_000));
        let h = render(&o);
        let titles = tags(&h, "a").into_iter().filter(|t| attr(t, "class") == Some("record__title")).count();
        assert!(titles >= 1, "{h}");
        assert!(h.contains(&"W".repeat(5_000)) && h.contains(&"C".repeat(5_000)));
        let css = shared_rule("record__title").expect("a title rule");
        assert!(css.contains("overflow-wrap: anywhere"), "{css}");
        let tag = shared_rule("status-tag").expect("a tag rule");
        assert!(tag.contains("overflow-wrap: break-word") && tag.contains("max-width: 100%"), "{tag}");
    }

    #[test]
    fn approve_rows_say_approve_on_github_as_plain_text_and_nothing_approves() {
        let h = render(&sample::overview());
        assert_eq!(h.matches("Approve on GitHub").count(), 2);
        assert_eq!(tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(), 0);
        // Every link is an in-app link to an issue; none leads away.
        assert!(tags(&h, "a").iter().all(|t| attr(t, "href").is_some_and(|h| h.starts_with("#/issue/"))));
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
        feed.apply(Err(crate::ui::shared::api::ApiFailure::Busy), 1_709_214_725);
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

    fn with_rows() -> Overview {
        let mut o = sample::overview();
        o.check = vec![sample::row(Some("CLM-7"), "Unknown place", "#/issue/CLM-7")];
        o.no_action = vec![sample::row(Some("CLM-8"), "Waiting for the provider", "#/issue/CLM-8")];
        o
    }

    #[test]
    fn a_row_link_that_is_not_a_route_never_becomes_an_anchor_and_row_text_stays_text() {
        let mut o = sample::overview();
        o.waiting.clear();
        o.completed.clear();
        o.check = vec![
            sample::row(None, "a", "javascript:alert(1)"),
            sample::row(None, "b", "https://evil.example/"),
            sample::row(None, "c", "//evil.example"),
            sample::row(None, "<script>x</script>", "data:text/html,x"),
        ];
        o.check.extend([sample::row(None, "h", " #/overview"), sample::row(None, "j", "\" onmouseover=\"x")]);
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
        o.check = vec![hostile, long];
        o.waiting.clear();
        o.completed.clear();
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
    fn the_metrics_card_shows_lead_time_and_says_how_many_were_left_out() {
        let h = render(&sample::overview());
        let text = said(&h);
        for want in [
            "Delivery",
            "2024-02",
            "4 requests",
            "Lead time: median 2 h 00 min, 90th percentile 25 h 00 min",
            "Waiting for a person: 38% of lead time",
            "Changes that failed: 25% of 4 deployed batches",
            "Waiting time measured on 2 requests of the built line and 1 of past work",
            "3 hand-backs",
            "2 x tests do not pass",
            "2 work items left out: their history could not be read.",
            "2024-01",
            "1 request",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert!(text.find("2024-02").unwrap() < text.find("2024-01").unwrap(), "{text}");
        assert_eq!(text.matches("left out").count(), 1, "only the month with some says so: {text}");
    }

    #[test]
    fn the_card_shows_the_feature_figure_in_both_languages() {
        let text = said(&render(&sample::overview()));
        assert!(text.contains("Feature lead time: median 72 h 00 min"), "{text}");
        assert_eq!(text.matches("Feature lead time").count(), 1, "only the month with features says so: {text}");
        for t in [strings::METRICS_FEATURE_LEAD, strings::METRICS_FEATURE_LEAD_ONE] {
            assert!(t.fr.contains("{median}") && !t.fr.is_empty() && t.fr != t.en, "{t:?}");
        }
        assert!(strings::METRICS_FEATURE_LEAD.fr.contains("{count}"));
    }

    #[test]
    fn the_metrics_card_says_so_when_nothing_was_measured_and_before_the_first_reading() {
        let mut o = sample::overview();
        o.metrics.clear();
        assert!(said(&render(&o)).contains("No figures yet. Run kiln-runtime metrics to measure the line."));
        let before = said(&html(|| view! { <OverviewView page=OverviewPage { notice: None, overview: None }>""</OverviewView> }.into_any()));
        assert!(before.contains("Waiting for the first reading of the delivery figures."), "{before}");
    }

    #[test]
    fn hand_back_reasons_from_the_tracker_stay_text() {
        let mut o = sample::overview();
        o.metrics[1].hand_back_reasons = vec![(sample::HOSTILE.into(), 1), ("<script>alert(1)</script>".into(), 2)];
        o.metrics[1].month = "<b>m</b>".into();
        let h = render(&o);
        for tag in ["img", "script", "b"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;") && h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{h}");
    }

    #[test]
    fn progress_precedes_completions_and_distinguishes_silence_from_shutdown() {
        let mut o = sample::overview();
        o.progress = Some(kiln_api::Progress {
            stalled: vec![kiln_api::StalledIssue {
                key: "CLM-152".into(),
                title: None,
                project: "Cycling".into(),
                phase: "planned, to build".into(),
                last_success: Some(("planner".into(), 10)),
                station: "testwriter".into(),
                failures: 6,
                detail: sample::HOSTILE.into(),
                ended_at: 120,
            }],
            ..Default::default()
        });
        let h = render(&o);
        assert!(h.contains("var(--notice-error-text)"));
        assert!(h.contains("#/issue/CLM-152") && h.contains("#/health") && !h.contains("<img"));
        let text = said(&h);
        assert!(text.find("1 issue stalled").unwrap() < text.find("Recently Completed").unwrap());
        for phrase in
            ["Why stalled?", "No heartbeat recorded", "planner succeeded", "testwriter failed 6 times in a row", "Last attempt at 1970-01-01 00:02 UTC"]
        {
            assert!(text.contains(phrase), "{text}");
        }
        for (age, expected) in [(15, "heartbeat received"), (60, "No daemon heartbeat for 1 min")] {
            o.progress.as_mut().unwrap().heartbeat_age_s = Some(age);
            assert!(said(&render(&o)).contains(expected));
        }
        o.progress.as_mut().unwrap().stopped_at = Some(180);
        assert!(said(&render(&o)).contains("Daemon stopped at 1970-01-01 00:03 UTC"));
    }

    #[test]
    fn older_readings_keep_the_four_cards_in_order() {
        let mut feed = Feed::<Overview>::default();
        feed.apply(Ok(serde_json::to_string(&with_rows()).unwrap()), 1_709_214_800);
        for page in [page(&feed), OverviewPage { notice: None, overview: None }] {
            let h = html(move || view! { <OverviewView page=Signal::stored(page)><p>"the running list"</p></OverviewView> }.into_any());
            assert_eq!(tags(&h, "li").iter().filter(|t| attr(t, "class") == Some("card")).count(), 4, "{h}");
            let order = [">Recently Completed</h2>", ">Needs Attention</h2>", ">Delivery</h2>", "the running list"];
            let at: Vec<usize> = order.iter().map(|part| h.find(part).unwrap_or_else(|| panic!("{part}: {h}"))).collect();
            assert!(at.windows(2).all(|w| w[0] < w[1]), "{at:?} {h}");
            assert_eq!(h.matches("<h2").count(), 3, "{h}");
            let text = said(&h);
            for gone in ["Projects", "Limits", "In flight", "No action", "Waiting for you", "Loops in flight", "Waiting for the provider"] {
                assert!(!text.contains(gone), "{gone}: {text}");
            }
        }
    }

    #[test]
    fn needs_attention_holds_waiting_then_check_rows() {
        let text = said(&render(&with_rows()));
        let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part}: {text}"));
        assert!(at("Handed back: needs a decision") < at("detail of Unknown place"), "{text}");
    }

    #[test]
    fn rows_link_to_the_issue_and_show_title_or_key() {
        let h = render(&sample::overview());
        let hrefs: Vec<_> = tags(&h, "a").iter().filter_map(|t| attr(t, "href")).collect();
        assert_eq!(hrefs, ["#/issue/CLM-890", "#/issue/TOOLS-2", "#/issue/CLM-904", "#/issue/CLM-901", "#/issue/TOOLS-6"]);
        let text = said(&h);
        for want in ["CLM-890 Done thing", "TOOLS-2 TOOLS-2", "completed 2024-02-29 13:40 UTC", "CLM-904 Widen the street editor", "CLM-901 CLM-901"] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn status_is_written_as_text() {
        let h = render(&sample::overview());
        let mut chips = texts(&h, "span", "status-tag");
        chips.sort();
        assert_eq!(chips, ["Approve", "Approve", "Decide"]);
        assert!(!h.contains("status-tag--"), "{h}");
    }

    #[test]
    fn empty_cards_say_so() {
        let mut o = sample::overview();
        o.completed.clear();
        o.waiting.clear();
        let text = said(&render(&o));
        assert!(text.contains("Nothing completed in the last 7 days.") && text.contains("Nothing needs your attention."), "{text}");
        // A check row alone is something to attend to.
        o.check = vec![sample::row(None, "c", "#/health")];
        assert!(!said(&render(&o)).contains("Nothing needs your attention."));
        let before = said(&html(|| view! { <OverviewView page=OverviewPage { notice: None, overview: None }>""</OverviewView> }.into_any()));
        assert!(before.contains("Waiting for the first reading of completed issues."), "{before}");
        assert!(before.contains("Waiting for the first reading of what needs attention."), "{before}");
    }
}
