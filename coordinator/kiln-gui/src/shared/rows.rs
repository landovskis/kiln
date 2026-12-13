//! A row that points somewhere (Attention and Morning): the API's `AttentionRow` as plain strings, and
//! its markup. A link from the server becomes an anchor only when it is exactly a route of this app.

use kiln_api::AttentionRow;
use leptos::prelude::*;

use crate::shared::router::Route;
use crate::shared::text::show;

/// The server's `href` when it is exactly what `Route::href` writes for the route it parses to;
/// anything else (another scheme, an unknown route, a different spelling) is `None`.
pub fn checked_href(href: &str) -> Option<String> {
    let spelled = Route::parse(href).href();
    (spelled == href).then_some(spelled)
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowLink {
    /// A link inside the app.
    Anchor { label: String, href: String },
    /// The server's link did not check out: its label, as text.
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowVm {
    pub key: Option<String>,
    pub title: String,
    pub detail: String,
    pub link: RowLink,
}

/// `key_fallback`: when the server's link does not check out but the row has a key, link to that issue.
pub fn row_vm(row: &AttentionRow, key_fallback: bool) -> RowVm {
    let label = if row.link.label.is_empty() {
        "Open".to_string()
    } else {
        row.link.label.clone()
    };
    let href = checked_href(&row.link.href).or_else(|| {
        key_fallback
            .then(|| row.key.as_ref().map(|key| Route::Issue(key.clone()).href()))
            .flatten()
    });
    RowVm {
        key: row.key.clone(),
        title: row.title.clone(),
        detail: row.detail.clone(),
        link: match href {
            Some(href) => RowLink::Anchor { label, href },
            None => RowLink::Text(label),
        },
    }
}

#[component]
pub fn RowView(row: RowVm) -> impl IntoView {
    let key = row
        .key
        .as_ref()
        .map(|key| view! { <span class="mono key">{show(key)}</span> });
    let link = match &row.link {
        RowLink::Anchor { label, href } => {
            view! { <a class="issue-link" href=href.clone()>{show(label)}</a> }.into_any()
        }
        RowLink::Text(label) => view! { <span class="muted">{show(label)}</span> }.into_any(),
    };
    view! {
        <li class="row">
            {key}
            <span class="title">{show(&row.title)}</span>
            <span class="detail">{show(&row.detail)}</span>
            {link}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testing::{attr, html, said, tags};
    use kiln_api::Link;

    fn row(key: Option<&str>, href: &str) -> AttentionRow {
        AttentionRow {
            key: key.map(str::to_string),
            title: "t".into(),
            detail: "d".into(),
            link: Link {
                label: "go".into(),
                href: href.into(),
            },
        }
    }

    #[test]
    fn only_the_exact_spelling_of_a_known_route_is_accepted() {
        for ok in [
            "#/overview",
            "#/morning",
            "#/attention",
            "#/health",
            "#/line",
            "#/line/cityloom",
            "#/line/a%20b",
            "#/issue/CLM-904",
        ] {
            assert_eq!(checked_href(ok).as_deref(), Some(ok), "{ok}");
        }
        for bad in [
            "",
            "javascript:alert(1)",
            "https://example.com/",
            "//example.com",
            "#/nowhere",
            "#",
            "#/issue/a/b",
            "#/issue/%61",
            "#/issue/CLM-1?x=1",
            "/overview",
            " #/overview",
            "#/overview ",
            "#/overview/",
            "#/line/a%2fb ",
        ] {
            assert_eq!(checked_href(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_good_link_is_an_anchor_and_a_bad_one_is_text() {
        let vm = row_vm(&row(Some("K-1"), "#/health"), false);
        assert_eq!(
            vm.link,
            RowLink::Anchor {
                label: "go".into(),
                href: "#/health".into()
            }
        );
        assert_eq!(
            row_vm(&row(Some("K-1"), "javascript:x"), false).link,
            RowLink::Text("go".into())
        );
        assert_eq!(
            row_vm(&row(Some("K-1"), "javascript:x"), true).link,
            RowLink::Anchor {
                label: "go".into(),
                href: "#/issue/K-1".into()
            }
        );
        assert_eq!(
            row_vm(&row(None, "javascript:x"), true).link,
            RowLink::Text("go".into())
        );
    }

    #[test]
    fn an_empty_label_still_reads_as_something() {
        let mut r = row(None, "#/health");
        r.link.label.clear();
        assert_eq!(
            row_vm(&r, false).link,
            RowLink::Anchor {
                label: "Open".into(),
                href: "#/health".into()
            }
        );
    }

    #[test]
    fn the_view_draws_an_anchor_only_for_an_anchor() {
        let a = html(|| {
            view! { <RowView row=row_vm(&row(Some("K-1"), "#/health"), false) /> }.into_any()
        });
        assert_eq!(
            tags(&a, "a")
                .iter()
                .map(|t| attr(t, "href"))
                .collect::<Vec<_>>(),
            [Some("#/health")]
        );
        let t = html(|| {
            view! { <RowView row=row_vm(&row(Some("K-1"), "javascript:x"), false) /> }.into_any()
        });
        assert!(tags(&t, "a").is_empty() && !t.contains("javascript"), "{t}");
        assert!(said(&t).contains("go"));
    }
}
