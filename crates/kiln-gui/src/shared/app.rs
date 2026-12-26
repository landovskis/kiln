//! The application root: route in, screen out. Screens added by later tasks hook in at `screen`.

use leptos::prelude::*;

use crate::activity::view::ActivityScreen;
use crate::attention::view::AttentionScreen;
use crate::health::view::HealthScreen;
use crate::issue::view::IssueScreen;
use crate::overview::view::OverviewScreen;
use crate::pipeline::view::PipelineScreen;
use crate::run::view::RunScreen;
use crate::shared::browser::use_route;
use crate::shared::nav::nav_items;
use crate::shared::router::Route;
use crate::shared::shell::Shell;

#[component]
pub fn App() -> impl IntoView {
    let route = use_route();
    let nav = Signal::derive(move || nav_items(&route.get()));
    view! {
        <Shell nav=nav>{move || screen(&route.get())}</Shell>
    }
}

/// The screen for a route.
pub fn screen(route: &Route) -> AnyView {
    match route {
        Route::Overview => view! { <OverviewScreen /> }.into_any(),
        Route::Agent { issue, station, started_at } => {
            view! { <ActivityScreen issue=issue.clone() station=station.clone() started_at=*started_at /> }.into_any()
        }
        Route::Attention => view! { <AttentionScreen /> }.into_any(),
        Route::Pipeline(project) => view! { <PipelineScreen project=project.clone() /> }.into_any(),
        Route::Run(id) => view! { <RunScreen id=*id /> }.into_any(),
        Route::Issue(key) => view! { <IssueScreen key=key.clone() /> }.into_any(),
        Route::Health => view! { <HealthScreen /> }.into_any(),
    }
}
