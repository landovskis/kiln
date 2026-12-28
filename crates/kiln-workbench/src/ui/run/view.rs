//! The Run markup: thin functions over the view-model that bind and decide nothing. Every stored string goes
//! through `shared::text::show`.

use kiln_api::Run;
use leptos::prelude::*;

use crate::ui::run::vm::{NO_SUCH_RUN, NOTHING_RAN, RunPage, RunState, RunVm, TaskVm, page, run_path};
use crate::ui::shared::browser::use_feed;
use crate::ui::shared::text::show;
use crate::ui::shared::widgets::{Empty, FreshnessLine, Notice, Waiting};

const FIRST_READING: &str = "Waiting for the first reading from the store.";

#[component]
pub fn RunScreen(id: i64) -> impl IntoView {
    let feed = use_feed::<Run>(run_path(id));
    let current = Memo::new(move |_| feed.with(page));
    move || view! { <RunView page=current.get() /> }
}

#[component]
pub fn RunView(page: RunPage) -> AnyView {
    let labelled = matches!(page.state, RunState::Ready(_)).then_some("run-title");
    let body = match page.state {
        RunState::Ready(vm) => view! { <RunBody vm=*vm /> }.into_any(),
        RunState::NotFound { back } => view! {
            <p>{NO_SUCH_RUN}</p>
            <p>
                <a href=back>"Back to the overview"</a>
            </p>
        }
        .into_any(),
        RunState::Loading => view! { <Waiting text=FIRST_READING /> }.into_any(),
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
fn RunBody(vm: RunVm) -> impl IntoView {
    let item = match vm.item_href {
        Some(href) => view! { <a class="issue-link mono key" href=href>{show(&vm.item)}</a> }.into_any(),
        None => view! { <span class="mono key">{show(&vm.item)}</span> }.into_any(),
    };
    let project = vm.project.map(|(name, href)| {
        view! {
            " "
            <a class="issue-link title" href=href>
                {show(&name)}
            </a>
        }
    });
    let tasks = if vm.tasks.is_empty() {
        view! { <Empty text=NOTHING_RAN /> }.into_any()
    } else {
        view! { <ol class="stack">{vm.tasks.into_iter().map(|task| view! { <TaskView task=task /> }).collect_view()}</ol> }.into_any()
    };
    view! {
        <h1 id="run-title" class="title">
            {show(&vm.title)}
        </h1>
        <p class="row">{item} {project} " " <span class="mono muted">{vm.at}</span></p>
        <p>
            <span class=vm.tone.class()>{show(&vm.end)}</span>
        </p>
        <FreshnessLine freshness=vm.freshness />
        <h2>"Tasks"</h2>
        <p class="muted">"Times are UTC. Each gate is checked before the task's first run and after each run."</p>
        {tasks}
    }
}

#[component]
fn TaskView(task: TaskVm) -> impl IntoView {
    view! {
        <li>
            <h3 class="key">{show(&task.name)}</h3>
            <ul class="stack">{task.events.into_iter().map(|e| view! { <li class="detail">{show(&e)}</li> }).collect_view()}</ul>
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::run::sample::{self, HOSTILE};
    use crate::ui::shared::api::ApiFailure;
    use crate::ui::shared::feed::Feed;
    use crate::ui::shared::testing::{attr, html, said, tags};

    fn render(run: &Run) -> String {
        let mut feed = Feed::<Run>::default();
        feed.apply(Ok(serde_json::to_string(run).unwrap()), 1_709_214_800);
        let page = page(&feed);
        html(move || view! { <RunView page=page /> }.into_any())
    }

    fn hrefs(h: &str) -> Vec<&str> {
        tags(h, "a").iter().filter_map(|t| attr(t, "href")).collect()
    }

    #[test]
    fn the_run_shows_its_header_end_and_tasks_in_order() {
        let h = render(&sample::run());
        let text = said(&h);
        for want in [
            "Deploy run #41",
            "CLM-906",
            "cityloom",
            "2024-02-29 13:50 UTC",
            "blocked at wait for the deploy: deployed still running (CI pending)",
            "move to deploying",
            "Run 1: ran: moved",
            "Check before the first run: deployed still running: CI pending",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert!(text.find("move to deploying").unwrap() < text.find("Check before the first run: deployed").unwrap());
        assert_eq!(hrefs(&h), ["#/issue/CLM-906", "#/pipeline/Cityloom"]);
        assert_eq!(tags(&h, "h1").len(), 1);
        assert!(tags(&h, "span").iter().any(|t| attr(t, "class") == Some("status-tag status-tag--warning")), "{h}");
    }

    #[test]
    fn hostile_names_render_as_text_and_nothing_acts() {
        let mut run = sample::run();
        run.summary.item = HOSTILE.into();
        run.tasks[0].task = "<script>x</script>".into();
        run.tasks[0].rounds[0].detail = HOSTILE.into();
        let h = render(&run);
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        for tag in ["img", "script"] {
            assert!(tags(&h, tag).is_empty(), "{tag}: {h}");
        }
        assert_eq!(tags(&h, "button").len() + tags(&h, "form").len() + tags(&h, "input").len(), 0);
    }

    #[test]
    fn a_run_with_no_task_says_so_and_an_unknown_one_links_back() {
        let mut run = sample::run();
        run.tasks.clear();
        assert!(said(&render(&run)).contains("No task was reached."));
        let mut feed = Feed::<Run>::default();
        feed.apply(Err(ApiFailure::Status(404)), 1);
        let gone = page(&feed);
        let h = html(move || view! { <RunView page=gone /> }.into_any());
        assert!(said(&h).contains("No run has that number."));
        assert_eq!(hrefs(&h), ["#/overview"]);
        assert!(said(&html(|| view! { <RunView page=page(&Feed::default()) /> }.into_any())).contains("Waiting for the first reading"));
    }
}
