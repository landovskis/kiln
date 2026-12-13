//! The hash router: one page, deep links without server routes.

/// A screen. `Line("")` is the line of the default project (the nav link); the Line screen picks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Overview,
    Morning,
    Attention,
    Line(String),
    Issue(String),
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
            ["morning"] => Route::Morning,
            ["attention"] => Route::Attention,
            ["health"] => Route::Health,
            ["line"] => Route::Line(String::new()),
            ["line", name] => named(name).map_or(Route::Overview, Route::Line),
            ["issue", key] => named(key).map_or(Route::Overview, Route::Issue),
            _ => Route::Overview,
        }
    }

    /// The hash that `parse` reads back to this route.
    pub fn href(&self) -> String {
        match self {
            Route::Overview => "#/overview".to_string(),
            Route::Morning => "#/morning".to_string(),
            Route::Attention => "#/attention".to_string(),
            Route::Health => "#/health".to_string(),
            Route::Line(name) if name.is_empty() => "#/line".to_string(),
            Route::Line(name) => format!("#/line/{}", encode(name)),
            Route::Issue(key) => format!("#/issue/{}", encode(key)),
        }
    }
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
            out.push(
                u8::from_str_radix(hex, 16)
                    .ok()
                    .filter(|_| hex.bytes().all(|b| b.is_ascii_hexdigit()))?,
            );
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
            Route::Morning,
            Route::Attention,
            Route::Line("cityloom".into()),
            Route::Issue("CLM-904".into()),
            Route::Health,
        ]
    }

    #[test]
    fn route_parse_round_trips() {
        for route in all() {
            assert_eq!(Route::parse(&route.href()), route, "{}", route.href());
        }
        assert_eq!(
            Route::parse("#/line/street%20editor"),
            Route::Line("street editor".into())
        );
        assert_eq!(
            Route::Line("street editor".into()).href(),
            "#/line/street%20editor"
        );
        assert_eq!(
            Route::parse(&Route::Line(String::new()).href()),
            Route::Line(String::new())
        );
    }

    #[test]
    fn segments_with_slashes_and_odd_bytes_round_trip() {
        for name in [
            "a/b",
            "../x",
            "100%",
            "caf\u{e9}",
            "' OR 1=1",
            "a#b?c",
            "\u{0}",
        ] {
            let route = Route::Issue(name.to_string());
            let href = route.href();
            assert!(
                href.starts_with("#/issue/") && !href[8..].contains('/'),
                "{href}"
            );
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
            "#/issue/%zz",
            "#/issue/%ff",
            "#/morning/extra",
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
