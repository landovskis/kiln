//! The hash router: one page, deep links without server routes.

/// A screen. `Pipeline("")` is every product's board (the nav link); otherwise the named product's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Overview,
    Pipeline(String),
    Issue(String),
    /// One loop run, by its stored id.
    Run(i64),
    /// One station run's actions.
    Agent {
        issue: String,
        station: String,
        started_at: i64,
    },
    /// Every project, to pause and resume.
    Projects,
    Health,
}

impl Route {
    /// The route of a `location.hash` such as `#/line/street%20editor`. Anything unknown, malformed
    /// or empty is the Overview.
    pub fn parse(hash: &str) -> Route {
        let path = hash.strip_prefix('#').unwrap_or(hash);
        let Some(path) = path.strip_prefix('/') else {
            return Route::Overview;
        };
        let segments: Vec<&str> = path.split('/').collect();
        let named = |segment: &str| decode(segment).filter(|name| !name.is_empty());
        match segments.as_slice() {
            ["overview"] => Route::Overview,
            ["health"] => Route::Health,
            ["projects"] => Route::Projects,
            // `line` is the page's old name: its links still open the pipeline.
            ["pipeline"] | ["line"] => Route::Pipeline(String::new()),
            ["pipeline", name] | ["line", name] => named(name).map_or(Route::Overview, Route::Pipeline),
            ["run", text] => number(text).map_or(Route::Overview, Route::Run),
            ["agent", issue, station, started] => match (named(issue), named(station), number(started)) {
                (Some(issue), Some(station), Some(started_at)) => Route::Agent { issue, station, started_at },
                _ => Route::Overview,
            },
            ["issue", key] => named(key).map_or(Route::Overview, Route::Issue),
            _ => Route::Overview,
        }
    }

    /// The hash that `parse` reads back to this route.
    pub fn href(&self) -> String {
        match self {
            Route::Overview => "#/overview".to_string(),
            Route::Health => "#/health".to_string(),
            Route::Projects => "#/projects".to_string(),
            Route::Pipeline(name) if name.is_empty() => "#/pipeline".to_string(),
            Route::Pipeline(name) => format!("#/pipeline/{}", encode(name)),
            Route::Run(id) => format!("#/run/{id}"),
            Route::Issue(key) => format!("#/issue/{}", encode(key)),
            Route::Agent { issue, station, started_at } => format!("#/agent/{}/{}/{started_at}", encode(issue), encode(station)),
        }
    }
}

/// A positive number written as its own digits only: no sign, no leading zero, nothing a number parse would also take.
fn number(text: &str) -> Option<i64> {
    text.parse::<i64>().ok().filter(|n| *n > 0 && n.to_string() == text)
}

/// Percent-encodes everything but the unreserved characters, so a segment never holds `/`, `#`, `?` or `%`.
pub fn encode(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Reads percent-escapes; `None` for a bad escape or bytes that are not UTF-8.
fn decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok().filter(|_| hex.bytes().all(|b| b.is_ascii_hexdigit()))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Route> {
        vec![
            Route::Overview,
            Route::Pipeline("cityloom".into()),
            Route::Issue("CLM-904".into()),
            Route::Run(12),
            Route::Health,
            Route::Projects,
            agent("CLM-904", "implement", 100),
        ]
    }

    fn agent(issue: &str, station: &str, started_at: i64) -> Route {
        Route::Agent { issue: issue.into(), station: station.into(), started_at }
    }

    #[test]
    fn route_parse_round_trips() {
        for route in all() {
            assert_eq!(Route::parse(&route.href()), route, "{}", route.href());
        }
        assert_eq!(Route::parse("#/pipeline/street%20editor"), Route::Pipeline("street editor".into()));
        assert_eq!(Route::Pipeline("street editor".into()).href(), "#/pipeline/street%20editor");
        assert_eq!(Route::parse(&Route::Pipeline(String::new()).href()), Route::Pipeline(String::new()));
    }

    #[test]
    fn the_projects_page_has_a_route() {
        assert_eq!(Route::parse("#/projects"), Route::Projects);
        assert_eq!(Route::Projects.href(), "#/projects");
    }

    #[test]
    fn an_agent_route_round_trips() {
        let route = agent("batch 1227/09", "just test", 1_709_214_720);
        assert_eq!(route.href(), "#/agent/batch%201227%2F09/just%20test/1709214720");
        assert_eq!(Route::parse(&route.href()), route);
        assert_eq!(Route::parse("#/run/12"), Route::Run(12));
    }

    #[test]
    fn the_removed_morning_page_s_links_open_the_overview() {
        assert_eq!(Route::parse("#/morning"), Route::Overview);
    }

    #[test]
    fn the_removed_attention_page_s_links_open_the_overview() {
        assert_eq!(Route::parse("#/attention"), Route::Overview);
    }

    #[test]
    fn the_line_s_old_links_open_the_pipeline() {
        assert_eq!(Route::parse("#/line"), Route::Pipeline(String::new()));
        assert_eq!(Route::parse("#/line/cityloom"), Route::Pipeline("cityloom".into()));
    }

    #[test]
    fn segments_with_slashes_and_odd_bytes_round_trip() {
        for name in ["a/b", "../x", "100%", "caf\u{e9}", "' OR 1=1", "a#b?c", "\u{0}"] {
            let route = Route::Issue(name.to_string());
            let href = route.href();
            assert!(href.starts_with("#/issue/") && !href[8..].contains('/'), "{href}");
            assert_eq!(Route::parse(&href), route, "{href}");
        }
    }

    #[test]
    fn unknown_or_malformed_hashes_fall_back_to_the_overview() {
        for hash in [
            "",
            "#",
            "#/",
            "#/nowhere",
            "#/issue",
            "#/issue/",
            "#/line/a/b",
            "#/run",
            "#/run/",
            "#/run/0",
            "#/run/-3",
            "#/run/x",
            "#/run/+4",
            "#/run/04",
            "#/run/1/2",
            "#/issue/%zz",
            "#/issue/%ff",
            "#/morning",
            "#/morning/extra",
            "#/agent",
            "#/agent/CLM-1",
            "#/agent/CLM-1/implement",
            "#/agent//implement/100",
            "#/agent/CLM-1//100",
            "#/agent/CLM-1/implement/0",
            "#/agent/CLM-1/implement/-1",
            "#/agent/CLM-1/implement/0100",
            "#/agent/CLM-1/implement/x",
            "#/agent/CLM-1/implement/100/x",
            "overview",
        ] {
            assert_eq!(Route::parse(hash), Route::Overview, "{hash:?}");
        }
    }

    #[test]
    fn a_hash_without_the_leading_hash_sign_is_read_too() {
        assert_eq!(Route::parse("/health"), Route::Health);
    }
}
