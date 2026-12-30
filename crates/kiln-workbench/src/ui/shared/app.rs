//! The application root: route in, screen out. Screens added by later tasks hook in at `screen`.

use leptos::prelude::*;

use crate::ui::activity::view::ActivityScreen;
use crate::ui::health::view::HealthScreen;
use crate::ui::issue::view::IssueScreen;
use crate::ui::overview::view::OverviewScreen;
use crate::ui::pipeline::view::PipelineScreen;
use crate::ui::projects::view::ProjectsScreen;
use crate::ui::run::view::RunScreen;
use crate::ui::shared::browser::use_route;
use crate::ui::shared::nav::nav_items;
use crate::ui::shared::router::Route;
use crate::ui::shared::shell::Shell;

#[component]
pub fn App() -> impl IntoView {
    let route = use_route();
    let nav = Signal::derive(move || nav_items(&route.get()));
    let shown = Memo::new(move |_| screen_of(&route.get()));
    let product = Memo::new(move |previous: Option<&String>| match route.get() {
        Route::Pipeline(product) => product,
        _ => previous.cloned().unwrap_or_default(),
    });
    view! {
        <Shell nav=nav>
            {move || screen(&shown.get(), product.into())}
        </Shell>
    }
}

/// The route whose screen shows `route`. The Pipeline's one screen shows every product, so that choosing one leaves its
/// filter, and a reader's focus on it, alone.
fn screen_of(route: &Route) -> Route {
    match route {
        Route::Pipeline(_) => Route::Pipeline(String::new()),
        other => other.clone(),
    }
}

/// The screen for a route. The Pipeline's product is read from `product`, not from `route`, so that it can change under
/// the screen.
fn screen(route: &Route, product: Signal<String>) -> AnyView {
    match route {
        Route::Overview => view! { <OverviewScreen /> }.into_any(),
        Route::Agent { issue, station, started_at } => {
            view! { <ActivityScreen issue=issue.clone() station=station.clone() started_at=*started_at /> }.into_any()
        }
        Route::Pipeline(_) => view! { <PipelineScreen product=product /> }.into_any(),
        Route::Run(id) => view! { <RunScreen id=*id /> }.into_any(),
        Route::Issue(key) => view! { <IssueScreen key=key.clone() /> }.into_any(),
        Route::Projects => view! { <ProjectsScreen /> }.into_any(),
        Route::Health => view! { <HealthScreen /> }.into_any(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_the_product_keeps_the_screen() {
        let board = |product: &str| screen_of(&Route::Pipeline(product.into()));
        assert_eq!(board("Cityloom"), board("Kiln"));
        assert_eq!(board(""), board("Kiln"));
        assert_ne!(screen_of(&Route::Issue("CLM-1".into())), screen_of(&Route::Issue("CLM-2".into())));
        assert_ne!(screen_of(&Route::Overview), board(""));
    }
}
