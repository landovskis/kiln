//! The navigation: four links, the active one marked.

use crate::ui::shared::router::Route;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavItem {
    pub label: &'static str,
    pub href: String,
    /// True for the link of the current screen (`aria-current="page"`).
    pub current: bool,
}

/// Overview, Pipeline, Projects, Health, with the one for `route` current. An issue's or a
/// run's page belongs to no link, so none is current there.
pub fn nav_items(route: &Route) -> Vec<NavItem> {
    let item = |label, link: Route, current: bool| NavItem { label, href: link.href(), current };
    vec![
        item("Overview", Route::Overview, *route == Route::Overview),
        item("Pipeline", Route::Pipeline(String::new()), matches!(route, Route::Pipeline(_))),
        item("Projects", Route::Projects, *route == Route::Projects),
        item("Health", Route::Health, *route == Route::Health),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_links_in_order_with_the_current_one_marked() {
        let items = nav_items(&Route::Health);
        let labels: Vec<_> = items.iter().map(|i| i.label).collect();
        assert_eq!(labels, ["Overview", "Pipeline", "Projects", "Health"]);
        let current: Vec<_> = items.iter().filter(|i| i.current).map(|i| i.label).collect();
        assert_eq!(current, ["Health"]);
        assert_eq!(items[1].href, "#/pipeline");
        assert_eq!(items[2].href, "#/projects");
        let projects = nav_items(&Route::Projects);
        assert_eq!(projects.iter().filter(|i| i.current).map(|i| i.label).collect::<Vec<_>>(), ["Projects"]);
    }

    #[test]
    fn a_project_pipeline_marks_the_pipeline_link_and_an_issue_or_a_run_marks_none() {
        let line = nav_items(&Route::Pipeline("cityloom".into()));
        assert_eq!(line.iter().filter(|i| i.current).map(|i| i.label).collect::<Vec<_>>(), ["Pipeline"]);
        assert!(nav_items(&Route::Issue("CLM-1".into())).iter().all(|i| !i.current));
        assert!(nav_items(&Route::Run(3)).iter().all(|i| !i.current));
    }
}
