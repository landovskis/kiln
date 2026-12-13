//! The navigation: five links, the active one marked.

use crate::shared::router::Route;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavItem {
    pub label: &'static str,
    pub href: String,
    /// True for the link of the current screen (`aria-current="page"`).
    pub current: bool,
}

/// Overview, Morning, Attention, Line, Health, with the one for `route` current. An issue page
/// belongs to no link, so none is current there.
pub fn nav_items(route: &Route) -> Vec<NavItem> {
    let item = |label, link: Route, current: bool| NavItem {
        label,
        href: link.href(),
        current,
    };
    vec![
        item("Overview", Route::Overview, *route == Route::Overview),
        item("Morning", Route::Morning, *route == Route::Morning),
        item("Attention", Route::Attention, *route == Route::Attention),
        item(
            "Line",
            Route::Line(String::new()),
            matches!(route, Route::Line(_)),
        ),
        item("Health", Route::Health, *route == Route::Health),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_links_in_order_with_the_current_one_marked() {
        let items = nav_items(&Route::Attention);
        let labels: Vec<_> = items.iter().map(|i| i.label).collect();
        assert_eq!(
            labels,
            ["Overview", "Morning", "Attention", "Line", "Health"]
        );
        let current: Vec<_> = items
            .iter()
            .filter(|i| i.current)
            .map(|i| i.label)
            .collect();
        assert_eq!(current, ["Attention"]);
        assert_eq!(items[3].href, "#/line");
    }

    #[test]
    fn a_project_line_marks_the_line_link_and_an_issue_marks_none() {
        let line = nav_items(&Route::Line("cityloom".into()));
        assert_eq!(
            line.iter()
                .filter(|i| i.current)
                .map(|i| i.label)
                .collect::<Vec<_>>(),
            ["Line"]
        );
        assert!(
            nav_items(&Route::Issue("CLM-1".into()))
                .iter()
                .all(|i| !i.current)
        );
    }
}
