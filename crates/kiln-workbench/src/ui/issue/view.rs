//! The Issue markup: thin functions over the view-model that bind and decide nothing. Every stored
//! string goes through `shared::text::show`. The token typed into the field is read once, the field
//! is emptied at once, and the value is handed on as the argument of one call.

use kiln_api::{HiddenTestsAccess, Issue};
use kiln_ui::{Button, ButtonKind, DataTable, EventItem, EventList, FormField, StatusTag, TextInput};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::ui::issue::vm::{
    ATTEMPT_COLUMNS, AttemptRow, FormVm, HIDDEN_UNAVAILABLE, HiddenState, IssuePage, IssueState, IssueVm, NO_SUCH_ISSUE, PanelVm, PastEvent, PhaseStep,
    StateCell, hidden_access, issue_path, page, panel, submit,
};
use crate::ui::shared::browser::{BrowserApi, use_feed};
use crate::ui::shared::strings;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, FreshnessLine, Notice, Waiting, Warning};

const FIRST_READING: &str = "Waiting for the first reading from the store.";
const NO_HISTORY: &str = "No place history yet.";
const NO_DEPLOY: &str = "No deploy actions yet.";
const NO_ATTEMPTS: &str = "No attempts recorded.";

#[component]
pub fn IssueScreen(key: String) -> impl IntoView {
    provide_context(StoredValue::new(std::collections::BTreeSet::<String>::new()));
    let feed = use_feed::<Issue>(issue_path(&key));
    let current = Memo::new(move |_| feed.with(page));
    let access = Memo::new(move |_| feed.with(hidden_access));
    view! {
        {move || view! { <IssueView page=current.get() /> }}
        <HiddenSection key=key access=access />
    }
}

#[component]
pub fn IssueView(page: IssuePage) -> AnyView {
    // Only the ready page has the heading the section can be named by.
    let labelled = matches!(page.state, IssueState::Ready(_)).then_some("issue-title");
    let body = match page.state {
        IssueState::Ready(vm) => view! { <IssueBody vm=*vm /> }.into_any(),
        IssueState::NotFound { back } => view! {
            <p>{NO_SUCH_ISSUE}</p>
            <p>
                <a href=back>"Back to the overview"</a>
            </p>
        }
        .into_any(),
        IssueState::Loading => view! { <Waiting text=FIRST_READING /> }.into_any(),
    };
    view! {
        <section aria-labelledby=labelled>
            <Notice text=page.notice />
            {body}
        </section>
    }
    .into_any()
}

#[component]
fn IssueBody(vm: IssueVm) -> impl IntoView {
    let stalled_phase = vm.stalled && vm.phases.iter().any(|phase| phase.step == crate::ui::issue::vm::Step::Here);
    let status_tone = if vm.stalled { kiln_ui::StatusTone::Stopped } else { kiln_ui::StatusTone::Neutral };
    let failure_tone = if vm.stalled { kiln_ui::NoticeTone::Error } else { kiln_ui::NoticeTone::Warning };
    let heading = vm.title.as_deref().unwrap_or(strings::UNTITLED_WORK_ITEM.en);
    view! {
        <div class="work-item">
            <h1 id="issue-title" class="title">{show(heading)}</h1>
            {(!stalled_phase && !vm.state.eq_ignore_ascii_case("In Progress")).then(|| view! {
                <StatusTag tone=status_tone>{show(&vm.state)}</StatusTag>
            })}
            <PhaseStrip steps=vm.phases aside=vm.aside stalled=stalled_phase />
            {vm.tasks.map(|tasks| view! { <TaskStrip tasks=tasks stalled=vm.stalled /> })}
            {vm.last_failure.map(|text| view! { <kiln_ui::Notice tone=failure_tone>{show(&text)}</kiln_ui::Notice> })}
            {vm.running.map(|task| view! { <p class="work-active">{show(&task)}</p> })}
            <FreshnessLine freshness=vm.freshness />
            <div class="work-section">
                <h2>"Attempts"</h2>
                <span class="muted">"Newest first · Times are local."</span>
            </div>
            <AttemptsTable rows=vm.attempts />
            <WorkLog id="places".to_string()>
                <summary>"Place history"<span class="mono muted">{vm.history.len()}</span></summary>
                <PlaceHistory items=vm.history />
            </WorkLog>
            <WorkLog id="deploy".to_string()>
                <summary>"Deploy actions"<span class="mono muted">{vm.deploy.len()}</span></summary>
                <HistoryList items=vm.deploy empty=NO_DEPLOY />
            </WorkLog>
            <p class="note">{show(&vm.records_note)}</p>
        </div>
    }
    .into_any()
}

/// Remember expanded sections across feed updates, scoped to this issue screen.
#[component]
fn WorkLog(id: String, children: Children) -> impl IntoView {
    let expanded = use_context::<StoredValue<std::collections::BTreeSet<String>>>();
    let open = expanded.is_some_and(|value| value.with_value(|ids| ids.contains(&id)));
    let toggle = move |event: web_sys::Event| {
        if let Some(value) = expanded {
            let is_open = event_target::<web_sys::Element>(&event).has_attribute("open");
            value.update_value(|ids| {
                if is_open {
                    ids.insert(id.clone());
                } else {
                    ids.remove(&id);
                }
            });
        }
    };
    view! { <details class="work-log" open=open on:toggle=toggle>{children()}</details> }
}

/// Keep every timestamp accessible without treating repeated observations as progress.
#[component]
fn PlaceHistory(items: Vec<PastEvent>) -> impl IntoView {
    if items.is_empty() {
        return view! { <Empty text=NO_HISTORY /> }.into_any();
    }
    let groups = items
        .chunk_by(|a, b| a.what == b.what)
        .map(|group| {
            let event = group[0].clone();
            let repeats = (group.len() > 1).then(|| {
                let times = group[1..].iter().map(|e| view! { <div class="mono muted">{e.at_text()}</div> }).collect_view();
                let label = if group.len() == 2 { "1 earlier observation".into() } else { format!("{} earlier observations", group.len() - 1) };
                let id = format!("place-{}", group.last().unwrap().at);
                view! { <WorkLog id=id><summary>{label}</summary>{times}</WorkLog> }
            });
            view! { <EventItem date=event.at_text() datetime=event.at_machine()>{show(&event.what)}{repeats}</EventItem> }
        })
        .collect_view();
    view! { <EventList>{groups}</EventList> }.into_any()
}

/// The phases in order; the one the issue is in is `aria-current` and strong, so it is told apart without colour.
#[component]
fn PhaseStrip(steps: Vec<PhaseStep>, aside: Option<&'static str>, stalled: bool) -> impl IntoView {
    let aside = aside.map(|text| view! { <p class="note">{text}</p> });
    view! {
        <ol class="row phases" aria-label="Phases">
            {steps
                .into_iter()
                .map(|step| {
                    let here = (step.step == crate::ui::issue::vm::Step::Here).then_some("step");
                    let name = match here {
                        Some(_) => view! { <strong>{step.name}</strong> }.into_any(),
                        None => step.name.into_any(),
                    };
                    view! {
                        <li class=step.step.class() aria-current=here>
                            {name}
                            {step.completion.map(|completion| {
                                let title = format!("Completed {}", crate::ui::shared::time::date_hhmm(completion.at));
                                let label = completion.label();
                                view! {
                                    <time datetime=crate::ui::shared::time::machine_time(completion.at) title=title>
                                        <StatusTag tone=kiln_ui::StatusTone::Good>{label}</StatusTag>
                                    </time>
                                }
                            })}
                            {(stalled && here.is_some()).then(|| view! {
                                <StatusTag tone=kiln_ui::StatusTone::Stopped>{strings::STALLED.en}</StatusTag>
                            })}
                        </li>
                    }
                })
                .collect_view()}
        </ol>
        {aside}
    }
}

#[component]
fn TaskStrip(tasks: super::tasks::Tasks, stalled: bool) -> impl IntoView {
    let label = format!("{} tasks", tasks.phase);
    let steps = tasks
        .names
        .iter()
        .enumerate()
        .map(|(index, &name)| {
            let current = tasks.current == Some(name);
            let marker = if current && stalled { "!".to_string() } else { (index + 1).to_string() };
            view! {
                <li aria-current=current.then_some("step") class:task-stalled=current && stalled>
                    <span aria-hidden="true">{marker}</span>
                    {name}
                </li>
            }
        })
        .collect_view();
    view! {
        <div class="work-tasks">
            <div class="task-heading" id="task-heading">{label}</div>
            <ol aria-labelledby="task-heading">{steps}</ol>
        </div>
    }
}

#[component]
fn HistoryList(items: Vec<PastEvent>, empty: &'static str) -> impl IntoView {
    if items.is_empty() {
        view! { <Empty text=empty /> }.into_any()
    } else {
        view! {
            <EventList>
                {items.into_iter().map(|e| view! { <EventItem date=e.at_text() datetime=e.at_machine()>{show(&e.what)}</EventItem> }).collect_view()}
            </EventList>
        }
        .into_any()
    }
}

#[component]
fn AttemptsTable(rows: Vec<AttemptRow>) -> impl IntoView {
    if rows.is_empty() {
        return view! { <Empty text=NO_ATTEMPTS /> }.into_any();
    }
    view! {
        <DataTable id="attempts" caption="Attempts" caption_hidden=true>
            <thead>
                <tr>{ATTEMPT_COLUMNS.into_iter().map(|name| view! { <th scope="col">{name}</th> }).collect_view()}</tr>
            </thead>
            <tbody>{rows.into_iter().rev().map(|row| view! { <AttemptRowView row=row /> }).collect_view()}</tbody>
        </DataTable>
    }
    .into_any()
}

#[component]
fn AttemptRowView(row: AttemptRow) -> impl IntoView {
    let tone = match row.outcome {
        "Succeeded" => kiln_ui::StatusTone::Good,
        "Failed" | "Login error" => kiln_ui::StatusTone::Stopped,
        _ => kiln_ui::StatusTone::Warning,
    };
    let note = row.note.map(|note| view! { " " <span class="note">{note}</span> });
    let station = match row.activity {
        Some(href) => view! { <a class="issue-link" href=href>{show(&row.station)}</a> }.into_any(),
        None => show(&row.station).into_any(),
    };
    view! {
        <tr>
            <td class="mono">{show(&row.time)}</td>
            <td class="key">{station}</td>
            <td class="key">{show(&row.provider)}" "<small class="muted attempt-model">{show(&row.model)}</small></td>
            <td><StatusTag tone=tone>{row.outcome}</StatusTag></td>
            <td class="detail">{show(&row.detail)} {note}</td>
        </tr>
    }
}

/// The hidden-test part of the screen. It sits beside the polled data, not inside it, so a poll
/// neither opens it, closes it nor loses what is typed.
#[component]
pub fn HiddenSection(key: String, access: Memo<Option<HiddenTestsAccess>>) -> AnyView {
    let body = move || match access.get() {
        None => ().into_any(),
        Some(HiddenTestsAccess::Unavailable) => view! {
            <section aria-labelledby="hidden-title">
                <h2 id="hidden-title">"Hidden tests"</h2>
                <Empty text=HIDDEN_UNAVAILABLE />
            </section>
        }
        .into_any(),
        // The panel's state is made here, so it starts closed each time a token is needed.
        Some(HiddenTestsAccess::NeedsToken) => view! {
            <section aria-labelledby="hidden-title">
                <h2 id="hidden-title">"Hidden tests"</h2>
                <TokenPanel key=key.clone() />
            </section>
        }
        .into_any(),
    };
    body.into_any()
}

/// The closed-until-asked panel and the one request it can make.
#[component]
fn TokenPanel(key: String) -> impl IntoView {
    let state = RwSignal::new(HiddenState::Closed);
    // Leaving the screen drops any report held.
    on_cleanup(move || {
        let _ = state.try_set(HiddenState::Closed);
    });
    let current = Memo::new(move |_| state.with(panel));
    let on_open = Callback::new(move |()| state.update(HiddenState::open));
    let on_close = Callback::new(move |()| state.update(HiddenState::close));
    let on_submit = Callback::new(move |input: NodeRef<leptos::html::Input>| {
        // Read and empty the field here, in the handler, before anything is spawned.
        let token = take_from(input)();
        let key = key.clone();
        spawn_local(async move { submit(&BrowserApi, &key, &state, move || token).await });
    });
    move || view! { <HiddenPanelView panel=current.get() on_open=on_open on_close=on_close on_submit=on_submit /> }
}

#[component]
pub fn HiddenPanelView(panel: PanelVm, on_open: Callback<()>, on_close: Callback<()>, on_submit: Callback<NodeRef<leptos::html::Input>>) -> AnyView {
    let open = panel.open.map(|label| view! { <Button kind=ButtonKind::Outline on:click=move |_| on_open.run(())>{label}</Button> });
    let close = panel.close.map(|label| view! { <Button kind=ButtonKind::Outline on:click=move |_| on_close.run(())>{label}</Button> });
    let busy = panel.busy.map(|text| view! { <Waiting text=text /> });
    let message = panel.message.map(|text| view! { <Warning text=text /> });
    let form = panel.form.map(|form| view! { <TokenForm form=form on_submit=on_submit /> });
    let report = panel.report.map(|report| {
        view! {
            <Warning text=report.warning />
            <pre class="report">{show(&report.text)}</pre>
        }
    });
    view! {
        <div class="hidden-panel">{open} {busy} {message} {form} {report} {close}</div>
    }
    .into_any()
}

impl StateCell for RwSignal<HiddenState> {
    fn with_state<R>(&self, f: impl FnOnce(&mut HiddenState) -> R) -> Option<R> {
        self.try_update(f)
    }
}

/// Reads the token field and empties it in one step: the `take_token` of `submit`.
fn take_from(input: NodeRef<leptos::html::Input>) -> impl FnOnce() -> String {
    move || {
        input.get().map_or_else(String::new, |field| {
            let token = field.value();
            field.set_value("");
            token
        })
    }
}

/// The token field. Submitting hands the field itself to `on_submit`, which reads and clears it.
#[component]
fn TokenForm(form: FormVm, on_submit: Callback<NodeRef<leptos::html::Input>>) -> impl IntoView {
    let field = NodeRef::<leptos::html::Input>::new();
    let send = move |event: SubmitEvent| {
        event.prevent_default();
        on_submit.run(field);
    };
    view! {
        <form class="token-form" on:submit=send>
            <FormField id="hidden-token" label=form.label error=form.error.map(str::to_string)>
                <TextInput kind="password" {..} autocomplete="off" spellcheck="false" required=true node_ref=field />
            </FormField>
            <Button submit=true>{form.submit}</Button>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::issue::sample::{self, HOSTILE, TOKEN};
    use crate::ui::issue::vm::{HiddenState, panel, request_report, submit};
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::feed::Feed;
    use crate::ui::shared::testing::{FakeApi, attr, block_on, html, said, tags};
    use crate::ui::shared::theme::{rule_for, shared_rule};
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll, Waker};

    fn render_page(feed: &Feed<Issue>) -> String {
        let page = page(feed);
        html(move || view! { <IssueView page=page /> }.into_any())
    }

    fn render(issue: &Issue) -> String {
        let mut feed = Feed::<Issue>::default();
        feed.apply(Ok(serde_json::to_string(issue).unwrap()), 1_709_214_800);
        render_page(&feed)
    }

    fn hrefs(h: &str) -> Vec<&str> {
        tags(h, "a").iter().filter_map(|t| attr(t, "href")).collect()
    }

    /// The text of each `<name ...>...</name>` cell, in order (`th` is not `thead`).
    fn cells(h: &str, name: &str) -> Vec<String> {
        h.split(&format!("<{name}"))
            .skip(1)
            .filter(|part| part.starts_with([' ', '>']))
            .map(|part| said(&format!("<{name}{}", &part[..part.find(&format!("</{name}>")).unwrap()])))
            .collect()
    }

    fn panel_html(state: &HiddenState) -> String {
        let vm = panel(state);
        html(move || {
            view! { <HiddenPanelView panel=vm on_open=Callback::new(|_| {}) on_close=Callback::new(|_| {}) on_submit=Callback::new(|_: NodeRef<leptos::html::Input>| {}) /> }
                .into_any()
        })
    }

    fn section_html(access: Option<HiddenTestsAccess>) -> String {
        html(move || {
            let access = Memo::new(move |_| access);
            view! { <HiddenSection key="CLM-904".to_string() access=access /> }.into_any()
        })
    }

    #[test]
    fn latest_failure_explains_sandbox_creation_before_attempts_and_clears_on_success() {
        let mut i = sample::issue();
        i.stalled = true;
        i.stalled_attempt = Some(i.attempts.len() - 1);
        i.state = Some("In Progress".into());
        let latest = i.attempts.last_mut().unwrap();
        latest.station = "testwriter".into();
        latest.outcome = kiln_api::AttemptOutcome::Failed;
        latest.detail = "provisioning failed at create".into();
        let h = render(&i);
        assert!(h.contains("status-tag--stopped") && h.contains("notice--error"));
        let text = said(&h);
        assert_eq!(text.matches("Stalled").count(), 1);
        let phase = h.split_once("aria-current=\"step\"").unwrap().1.split_once("</li>").unwrap().0;
        assert!(phase.contains("Build") && phase.contains("Stalled"), "{phase}");
        let tasks = h.split_once("Build tasks").unwrap().1.split_once("</ol>").unwrap().0;
        let active = tasks.split_once("aria-current=\"step\"").unwrap().1.split_once("</li>").unwrap().0;
        assert!(active.contains("Write failing tests") && tasks.contains("task-stalled"), "{tasks}");
        assert!(tasks.contains("Green gate") && tasks.contains("Prepare PR"));
        assert!(!text.contains("Linear") && !text.contains("In Progress"));
        let why = "Kiln could not create the sandbox for the test writer.";
        assert!(text.find(why).unwrap() < text.find("Attempts").unwrap());
        assert!(text.contains("The underlying error was not recorded."));
        i.attempts.last_mut().unwrap().detail.push_str(" · warm image build · npm ci exited 1");
        let text = said(&render(&i));
        assert!(text.contains(&format!("{why} warm image build · npm ci exited 1")));
        assert!(!text.contains("underlying error"));
        i.stalled = false;
        i.stalled_attempt = None;
        i.attempts.last_mut().unwrap().outcome = kiln_api::AttemptOutcome::Succeeded;
        let text = said(&render(&i));
        assert!(!text.contains("Last attempt failed") && !text.contains("Stalled"));
        assert!(!text.contains("In Progress"));
    }

    #[test]
    fn the_header_omits_the_project_and_key() {
        let h = render(&sample::issue());
        let text = said(&h);
        for want in ["Widen the street editor", "implementing", "Last recorded 2024-02-29 13:52"] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert!(!text.contains("CLM-904") && !text.to_lowercase().contains("cityloom"));
        assert!(!hrefs(&h).contains(&"#/pipeline/Cityloom"), "{h}");
        assert!(tags(&h, "span").iter().any(|t| attr(t, "class").is_some_and(|c| c == "status-tag")), "{h}");
    }

    #[test]
    fn an_untitled_issue_has_a_generic_heading() {
        let mut i = sample::issue();
        i.title = None;
        i.state = None;
        let text = said(&render(&i));
        assert!(text.contains("Untitled work item") && !text.contains("CLM-904"), "{text}");
        assert!(text.contains("unknown"));
    }

    #[test]
    fn repeated_placements_keep_their_timestamps_in_one_disclosure() {
        let mut issue = sample::issue();
        let mut repeat = issue.place_history[1].clone();
        repeat.at += 60;
        issue.place_history.push(repeat);
        let text = said(&render(&issue));
        assert_eq!(text.matches("Build loop - to build").count(), 1);
        assert!(text.contains("1 earlier observation"));
        assert!(text.contains("13:41") && text.contains("13:40"));
        assert!(text.find("Attempts").unwrap() < text.find("Place history").unwrap());
    }

    #[test]
    fn place_history_is_a_list_newest_first() {
        let h = render(&sample::issue());
        let items = cells(h.split("Place history").nth(1).unwrap().split("</ol>").next().unwrap(), "li");
        assert_eq!(
            items,
            ["2024-02-29 13:40Build loop - to build", "2024-02-29 13:06Intake loop - triaged, to plan", "2024-02-29 12:33Intake loop - to triage"]
        );
        assert!(said(&h).contains("Times are local."));
    }

    #[test]
    fn attempts_table_has_time_station_provider_model_outcome() {
        let h = render(&sample::issue());
        let text = said(&h);
        assert!(!text.contains("Last success") && !text.contains("Latest attempt"));
        assert!(!cells(&h, "dt").iter().any(|label| label == "Attempts"));
        assert_eq!(cells(&h, "th"), ["Finished", "Station", "Provider / Model", "Outcome", "Detail"]);
        assert!(tags(&h, "th").iter().all(|t| attr(t, "scope") == Some("col")));
        let body = cells(&h, "td");
        assert_eq!(body.len(), 5 * 5);
        assert_eq!(&body[20..], ["2024-02-29 13:41", "implement", "claude sonnet", "Succeeded", "built"]);
        assert_eq!(&body[15..20], ["2024-02-29 13:42", "implement", "codex not recorded", "Limit reached", "weekly limit"]);
        assert_eq!(body[13], "Login error");
        assert_eq!(body[8], "Failed");
        assert_eq!(body[3], "No result");
    }

    #[test]
    fn station_names_link_to_available_activity() {
        let h = render(&sample::issue());
        let links: Vec<_> = hrefs(&h).into_iter().filter(|h| h.starts_with("#/agent/")).collect();
        let attempts = h.split_once("<tbody").unwrap().1.split_once("</tbody>").unwrap().0;
        assert_eq!(cells(attempts, "a"), ["implement", "review", "implement", "implement"]);
        // A "No result" row is the judging source's: it has no station run to show.
        assert_eq!(
            links,
            [
                "#/agent/CLM-904/implement/1709214300",
                "#/agent/CLM-904/review/1709214200",
                "#/agent/CLM-904/implement/1709214100",
                "#/agent/CLM-904/implement/1709214000",
            ]
        );
    }

    #[test]
    fn a_wide_table_scrolls_inside_its_wrapper_not_the_page() {
        let h = render(&sample::issue());
        let scroller = tags(&h, "div").into_iter().find(|t| attr(t, "class") == Some("data-table")).expect("the shared table's box");
        assert_eq!((attr(scroller, "tabindex"), attr(scroller, "aria-labelledby")), (Some("0"), Some("attempts")), "the keyboard reaches it: {h}");
        assert_eq!(attr(tags(&h, "caption")[0], "id"), Some("attempts"));
        let rule = kiln_ui::CSS.lines().find(|l| l.starts_with(".data-table {")).expect("a .data-table rule");
        assert!(rule.contains("overflow-x: auto"), "{rule}");
    }

    #[test]
    fn a_no_result_judging_run_says_no_result_with_reason_and_try_and_is_not_labelled_failed() {
        let mut i = sample::issue();
        i.attempts.retain(|a| a.outcome == kiln_api::AttemptOutcome::NoResult);
        let h = render(&i);
        let text = said(&h);
        let row = cells(&h, "td");
        assert_eq!(row[3], "No result");
        assert_eq!(row[4], "the judge gave no result (timed out), try 2 of 3 Not counted as a failed test.");
        assert!(!text.contains("Failed"), "{text}");
        assert!(!text.to_lowercase().contains("failed test") || text.contains("Not counted as a failed test."));
    }

    #[test]
    fn a_failed_row_carries_no_note_and_no_failed_test_count_is_shown() {
        let text = said(&render(&sample::issue()));
        assert_eq!(text.matches("Not counted as a failed test.").count(), 1);
        assert!(!text.to_lowercase().contains("failed test count") && !text.to_lowercase().contains("failed tests"), "{text}");
    }

    #[test]
    fn records_and_logs_note_is_shown_as_not_stored() {
        let h = render(&sample::issue());
        let notes: Vec<_> = tags(&h, "p").into_iter().filter(|t| attr(t, "class") == Some("note")).collect();
        assert_eq!(notes.len(), 1, "{h}");
        assert!(said(&h).contains("Records and logs for this issue are not stored here."));
    }

    #[test]
    fn deploy_actions_are_listed() {
        let h = render(&sample::issue());
        let items = cells(h.split("Deploy actions").nth(1).unwrap().split("</ol>").next().unwrap(), "li");
        assert_eq!(items, ["2024-02-29 13:48watch - deploy to staging"]);
        assert!(tags(&h, "time").iter().any(|t| attr(t, "datetime") == Some("2024-02-29T13:48:20Z")), "{h}");
        let mut i = sample::issue();
        i.deploy_actions.clear();
        assert!(said(&render(&i)).contains("No deploy actions yet."));
    }

    #[test]
    fn an_unknown_issue_says_so_with_a_link_to_the_overview() {
        let mut feed = Feed::<Issue>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let h = render_page(&feed);
        assert!(said(&h).contains("No issue is called that."), "{h}");
        assert_eq!(hrefs(&h), ["#/overview"]);
    }

    #[test]
    fn loading_and_a_poll_failure_with_the_last_data() {
        assert!(said(&render_page(&Feed::default())).contains("Waiting for the first reading from the store."));
        let mut feed = Feed::<Issue>::default();
        feed.apply(Ok(serde_json::to_string(&sample::issue()).unwrap()), 1_709_214_720);
        feed.apply(Err(ApiFailure::Unreachable), 1_709_214_725);
        let text = said(&render_page(&feed));
        assert!(text.contains("Could not reach the line's store. Showing the last data from 2024-02-29 13:52."), "{text}");
        assert!(text.contains("Widen the street editor"));
    }

    #[test]
    fn hostile_strings_render_as_text_and_the_page_has_no_buttons_or_forms() {
        let mut i = sample::issue();
        i.title = Some(HOSTILE.into());
        i.project = "<script>alert(1)</script>".into();
        i.state = Some("<b onclick=x>s</b>".into());
        i.attempts[0].station = "<svg onload=x>".into();
        i.attempts[0].detail = HOSTILE.into();
        i.deploy_actions[0].detail = HOSTILE.into();
        i.records_note = HOSTILE.into();
        let h = render(&i);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        for tag in ["img", "script", "svg", "b", "iframe"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert!(hrefs(&h).iter().all(|h| ["#/pipeline/", "#/run/", "#/agent/"].iter().any(|p| h.starts_with(p))), "{h}");
        assert_eq!(tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(), 0);
        assert!(tags(&h, "a").iter().all(|t| attr(t, "rel").is_none() && attr(t, "target").is_none()));
    }

    #[test]
    fn the_strip_shows_completion_times_without_a_runs_list() {
        let h = render(&sample::issue());
        let steps = tags(h.split_once("</ol>").unwrap().0, "li");
        let current: Vec<_> = steps.iter().filter(|t| attr(t, "aria-current") == Some("step")).collect();
        assert_eq!(current.len(), 1, "{h}");
        assert_eq!(attr(current[0], "class"), Some("chip phase here"));
        assert_eq!(tags(&h, "strong").len(), 1, "{h}");
        let text = said(&h);
        assert!(text.contains("Intake46m agoPlanBuildIntegrateDeploy"), "{text}");
        assert!(h.contains("Completed 2024-02-29 13:06"), "{h}");
        assert!(!text.contains("Runs") && !hrefs(&h).iter().any(|href| href.starts_with("#/run/")));
        let mut i = sample::issue();
        i.runs.clear();
        assert!(!said(&render(&i)).contains(" ago"));
    }

    #[test]
    fn the_hidden_tests_panel_is_closed_until_asked() {
        // What this shows is the markup: only the open button. That no request is made on load or on
        // polls is proved against the fake port in vm.rs (`loading_and_polling_never_ask_...`).
        let h = section_html(Some(HiddenTestsAccess::NeedsToken));
        assert_eq!(tags(&h, "button").len(), 1, "{h}");
        assert_eq!(said(&h).matches("Show hidden-test details").count(), 1, "{h}");
        assert!(tags(&h, "input").is_empty() && tags(&h, "pre").is_empty() && tags(&h, "form").is_empty(), "{h}");
        assert_eq!(attr(tags(&h, "button")[0], "type"), Some("button"));
        assert!(!said(&h).contains("not available"));
    }

    #[test]
    fn without_hidden_tests_the_panel_says_so_and_has_no_button() {
        let h = section_html(Some(HiddenTestsAccess::Unavailable));
        assert!(said(&h).contains("Hidden-test details are not available for this issue."), "{h}");
        assert!(tags(&h, "button").is_empty() && tags(&h, "input").is_empty());
        let none = section_html(None);
        assert!(tags(&none, "section").is_empty() && !none.contains("Hidden"), "{none}");
    }

    #[test]
    fn the_token_field_is_a_labelled_password_input_that_is_not_remembered() {
        let h = panel_html(&HiddenState::Asking { message: None });
        let input = tags(&h, "input");
        assert_eq!(input.len(), 1, "{h}");
        let input = input[0];
        assert_eq!(attr(input, "type"), Some("password"));
        assert_eq!(attr(input, "autocomplete"), Some("off"));
        assert_eq!(attr(input, "spellcheck"), Some("false"));
        assert!(attr(input, "value").is_none() && attr(input, "name").is_none_or(|n| !n.is_empty()));
        let id = attr(input, "id").expect("an id for the label");
        assert!(tags(&h, "label").iter().any(|t| attr(t, "for") == Some(id)), "{h}");
        assert!(said(&h).contains("Hidden-test token"));
        assert_eq!(tags(&h, "form").len(), 1);
        assert!(tags(&h, "button").iter().any(|t| attr(t, "type") == Some("submit")));
        assert!(h.contains(">Show<"), "{h}");
        assert!(tags(&h, "form").iter().all(|t| attr(t, "action").is_none() && attr(t, "method").is_none()));
    }

    #[test]
    fn the_buttons_and_the_field_are_44px_targets() {
        assert!(shared_rule("btn").expect("a .btn rule").contains("min-height: var(--touch)"));
        let h = panel_html(&HiddenState::Asking { message: None });
        assert!(tags(&h, "button").iter().all(|t| attr(t, "class").is_some_and(|c| c.starts_with("btn "))), "{h}");
        assert_eq!(attr(tags(&h, "input")[0], "class"), Some("form-field__control"));
        let field = kiln_ui::CSS.lines().find(|l| l.starts_with(".form-field__control {")).expect("a field rule");
        assert!(field.contains("min-height: var(--field-height)"), "{field}");
        assert!(kiln_ui::CSS.contains("--field-height: var(--touch);"));
    }

    #[test]
    fn entering_a_token_requests_with_a_bearer_header_and_shows_the_report_as_text() {
        let api = FakeApi::default();
        let report = format!("line one\n{HOSTILE}\n  indented");
        api.answers.borrow_mut().push_back(Ok(serde_json::json!({ "report": report }).to_string()));
        let mut state = HiddenState::default();
        state.open();
        assert!(state.begin());
        state.finish(block_on(request_report(&api, "CLM-904", TOKEN)));
        assert_eq!(*api.bearer_calls.borrow(), [("/api/issue/CLM-904/hidden-tests".to_string(), format!("Bearer {TOKEN}"))]);
        let h = panel_html(&state);
        let pre = tags(&h, "pre");
        assert_eq!(pre.len(), 1, "{h}");
        assert_eq!(attr(pre[0], "class"), Some("report"));
        assert!(h.contains("line one\n&lt;img src=x onerror=alert(1)&gt;\n  indented"), "{h}");
        assert!(tags(&h, "img").is_empty());
        assert!(rule_for("report").expect("a .report rule").replace(' ', "").contains("white-space:pre-wrap"));
        assert!(rule_for("report").unwrap().replace(' ', "").contains("overflow-wrap:anywhere"));
    }

    #[test]
    fn the_exposure_warning_is_shown_beside_the_report() {
        let h = panel_html(&HiddenState::Showing("secret findings".into()));
        let text = said(&h);
        assert!(text.contains("This is the judge's private report. Do not paste it into the writer's context or share it."), "{text}");
        assert!(text.contains("secret findings"));
        assert!(h.find("This is the judge's").unwrap() < h.find("<pre").unwrap(), "the warning comes first: {h}");
        assert!(text.contains("Hide hidden-test details"));
        // Closing drops it.
        let closed = panel_html(&HiddenState::Closed);
        assert!(!closed.contains("secret findings") && !closed.contains("private report"), "{closed}");
    }

    #[test]
    fn a_401_asks_for_the_token_again_without_showing_the_report() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Err(ApiFailure::Status(401)));
        let mut state = HiddenState::default();
        state.open();
        assert!(state.begin());
        state.finish(block_on(request_report(&api, "CLM-904", TOKEN)));
        let h = panel_html(&state);
        assert!(said(&h).contains("That token was not accepted."), "{h}");
        let field = tags(&h, "input")[0];
        assert_eq!((attr(field, "aria-invalid"), attr(field, "aria-describedby")), (Some("true"), Some("hidden-token-error")), "{h}");
        assert!(!h.contains("notice"), "the refusal is said once, at the field: {h}");
        assert_eq!(tags(&h, "input").len(), 1, "the field is back, empty: {h}");
        assert!(attr(tags(&h, "input")[0], "value").is_none());
        assert!(tags(&h, "pre").is_empty() && !said(&h).contains("private report"));
        assert!(!h.contains(TOKEN));
    }

    #[test]
    fn a_404_a_network_failure_and_other_statuses_each_say_their_own_words() {
        let say = |failure: ApiFailure| {
            let mut state = HiddenState::default();
            state.open();
            assert!(state.begin());
            state.finish(Err(failure));
            panel_html(&state)
        };
        let none = say(ApiFailure::Status(404));
        assert!(said(&none).contains("No hidden-test report for this issue.") && tags(&none, "input").is_empty(), "{none}");
        let down = say(ApiFailure::Unreachable);
        assert!(said(&down).contains("Could not reach the line's store."), "{down}");
        assert!(down.contains("notice--warning") && !down.contains("aria-invalid"), "the token is not at fault: {down}");
        assert_eq!(tags(&down, "input").len(), 1, "the panel stays open: {down}");
        let other = say(ApiFailure::Status(500));
        assert!(said(&other).contains("Could not read the hidden-test details."), "{other}");
        assert_eq!(tags(&other, "input").len(), 1);
    }

    #[test]
    fn while_checking_there_is_no_field_to_submit_again() {
        let mut state = HiddenState::default();
        state.open();
        assert!(state.begin());
        let h = panel_html(&state);
        assert!(said(&h).contains("Checking the token."), "{h}");
        assert!(tags(&h, "input").is_empty() && tags(&h, "form").is_empty() && tags(&h, "button").is_empty(), "{h}");
        assert!(tags(&h, "div").iter().any(|t| attr(t, "role") == Some("status")), "{h}");
    }

    fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn a_late_answer_after_the_owner_is_disposed_lands_nowhere() {
        let api = FakeApi::default();
        api.hold.set(true);
        api.answers.borrow_mut().push_back(Ok(serde_json::json!({ "report": "late secret" }).to_string()));
        let owner = Owner::new();
        owner.set();
        let state = RwSignal::new(HiddenState::default());
        state.update(HiddenState::open);
        let mut request = pin!(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
        assert!(poll(request.as_mut()).is_pending());
        assert_eq!(state.get_untracked(), HiddenState::Checking);
        // The route changed: the screen's owner goes, and with it the signal.
        owner.cleanup();
        api.hold.set(false);
        assert!(poll(request.as_mut()).is_ready());
        assert_eq!(state.try_get_untracked(), None, "nothing was left to hold the report");
    }

    #[test]
    fn a_section_names_only_headings_that_exist() {
        let mut gone = Feed::<Issue>::default();
        gone.apply(Err(ApiFailure::Status(404)), 1);
        let mut ready = Feed::<Issue>::default();
        ready.apply(Ok(serde_json::to_string(&sample::issue()).unwrap()), 1);
        let pages = [render_page(&Feed::default()), render_page(&gone), render_page(&ready)];
        let sections = [section_html(Some(HiddenTestsAccess::NeedsToken)), section_html(Some(HiddenTestsAccess::Unavailable))];
        let mut named = 0;
        for h in pages.iter().chain(&sections) {
            for tag in tags(h, "section") {
                let Some(id) = attr(tag, "aria-labelledby") else {
                    continue;
                };
                assert!(h.contains(&format!(" id=\"{id}\"")), "{id} is missing: {h}");
                named += 1;
            }
        }
        assert!(named >= 3);
        assert!(tags(&pages[0], "section").iter().all(|t| attr(t, "aria-labelledby").is_none()), "loading names nothing");
    }

    #[test]
    fn the_token_is_not_kept_in_storage_url_or_dom() {
        let api = FakeApi::default();
        api.answers.borrow_mut().push_back(Err(ApiFailure::Status(401)));
        api.answers.borrow_mut().push_back(Ok(serde_json::json!({ "report": "findings" }).to_string()));
        let state = RefCell::new(HiddenState::default());
        let mut seen = vec![panel_html(&state.borrow())];
        state.borrow_mut().open();
        seen.push(panel_html(&state.borrow()));
        // A wrong try, then the right one, each with its request held open to see "during".
        for _ in 0..2 {
            api.hold.set(true);
            let mut request = pin!(submit(&api, "CLM-904", &state, || TOKEN.to_string()));
            assert!(poll(request.as_mut()).is_pending());
            seen.push(panel_html(&state.borrow()));
            api.hold.set(false);
            assert!(poll(request.as_mut()).is_ready());
            seen.push(panel_html(&state.borrow()));
        }
        seen.push(html(|| view! { <IssueView page=page(&Feed::default()) /> }.into_any()));
        for text in &seen {
            assert!(!text.contains(TOKEN), "{text}");
        }
        // Everything the fake recorded: the token is in the header of each bearer call and nowhere else.
        let calls = api.bearer_calls.borrow();
        assert_eq!(calls.len(), 2);
        for (path, header) in calls.iter() {
            assert_eq!(header, &format!("Bearer {TOKEN}"));
            assert!(!path.contains(TOKEN));
        }
        assert!(api.asked.borrow().iter().all(|p| !p.contains(TOKEN)), "{:?}", api.asked);
        assert!(api.events.borrow().iter().all(|e| !e.contains(TOKEN)), "{:?}", api.events);
        // The URLs and links never hold it.
        for url in [
            crate::ui::issue::vm::hidden_path("CLM-904"),
            crate::ui::issue::vm::issue_path("CLM-904"),
            crate::ui::shared::router::Route::Issue("CLM-904".into()).href(),
        ] {
            assert!(!url.contains(TOKEN));
        }
        // The crate has nowhere to keep or print it: no web storage, cookie, console or logging in any source.
        let words = [
            ["local", "Storage"].concat(),
            ["session", "Storage"].concat(),
            ["document", ".cookie"].concat(),
            ["web_sys::", "console"].concat(),
            ["leptos::", "logging"].concat(),
            ["lo", "g!("].concat(),
            ["console", "_log"].concat(),
            ["tracing", "::"].concat(),
            ["print", "ln!"].concat(),
            ["eprint", "ln!"].concat(),
            ["dbg", "!("].concat(),
        ];
        let mut hits = Vec::new();
        fn walk(dir: &std::path::Path, words: &[String], hits: &mut Vec<String>, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, words, hits, files);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    files.push(path.display().to_string());
                    let text = std::fs::read_to_string(&path).unwrap();
                    for word in words {
                        if text.contains(word.as_str()) {
                            hits.push(format!("{}: {word}", path.display()));
                        }
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        walk(&root.join("src/ui"), &words, &mut hits, &mut files);
        // The scan must have looked at the crate: a wrong root would find nothing and pass.
        assert!(files.len() >= 10, "scanned only {files:?}");
        for must in ["issue/vm.rs", "issue/view.rs", "shared/browser.rs"] {
            assert!(files.iter().any(|f| f.ends_with(must)), "{must} not scanned: {files:?}");
        }
        assert!(hits.is_empty(), "{hits:?}");
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(!manifest.contains("\"Storage\"") && !manifest.contains("\"Console\"") && !manifest.contains("tracing"), "{manifest}");
    }
}
