//! Pure request and response types and the loopback guard. No I/O.
//!
//! The guard stops web pages, which cannot forge `Host` or `Origin`. It does not stop another program on this machine,
//! which can send what it likes.

/// A request, reduced to what the guard and the handlers need.
pub struct Req {
    pub method: String,
    pub path: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
    pub content_type: Option<String>,
    /// Read for a `POST` only, and only once the guard has let it through.
    pub body: Vec<u8>,
}

/// A response.
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Adds the headers every response carries, whoever built it: no framing by any page. Idempotent.
pub fn harden(mut resp: Resp) -> Resp {
    for (name, value) in [("X-Frame-Options", "DENY"), ("Content-Security-Policy", "frame-ancestors 'none'")] {
        if !resp.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
            resp.headers.push((name.to_string(), value.to_string()));
        }
    }
    resp
}

/// The project id, still percent-encoded, of the one path that takes a `POST`: `/api/project/<id>/pause`.
pub(crate) fn pause_path(path: &str) -> Option<&str> {
    path.strip_prefix("/api/project/")?.strip_suffix("/pause").filter(|id| !id.contains('/'))
}

/// Checks every request first: Host, Origin, then method. A `POST` is let through only to pause a project, and then
/// only with an `Origin` of ours, which a page of ours always sends, and a JSON body.
pub struct Guard {
    pub port: u16,
}

impl Guard {
    pub fn check(&self, req: &Req) -> Result<(), Resp> {
        let hosts = self.hosts();
        let host_ok = req.host.as_deref().is_some_and(|h| hosts.iter().any(|a| a == h));
        let origin_ok = req.origin.as_deref().is_none_or(|o| o.strip_prefix("http://").is_some_and(|h| hosts.iter().any(|a| a == h)));
        if !host_ok || !origin_ok {
            return Err(fixed(403, "forbidden", &[]));
        }
        let path = req.path.split('?').next().unwrap_or("");
        match req.method.as_str() {
            "GET" => Ok(()),
            "POST" if pause_path(path).is_some() => {
                if req.origin.is_none() {
                    return Err(fixed(403, "forbidden", &[]));
                }
                let media_type = req.content_type.as_deref().and_then(|t| t.split(';').next()).map(str::trim);
                if !media_type.is_some_and(|t| t.eq_ignore_ascii_case("application/json")) {
                    return Err(fixed(415, "unsupported media type", &[]));
                }
                Ok(())
            }
            _ => Err(fixed(405, "method not allowed", &[("Allow", "GET")])),
        }
    }

    /// The three exact `Host` forms for the bound port.
    fn hosts(&self) -> [String; 3] {
        let p = self.port;
        [format!("localhost:{p}"), format!("127.0.0.1:{p}"), format!("[::1]:{p}")]
    }
}

/// A fixed JSON error that echoes nothing from the request.
pub(crate) fn fixed(status: u16, error: &str, extra: &[(&str, &str)]) -> Resp {
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    Resp { status, headers, body: format!("{{\"error\":\"{error}\"}}").into_bytes() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORT: u16 = 4321;

    fn req(method: &str, host: Option<&str>, origin: Option<&str>) -> Req {
        Req {
            method: method.into(),
            path: "/".into(),
            host: host.map(Into::into),
            origin: origin.map(Into::into),
            authorization: None,
            content_type: None,
            body: Vec::new(),
        }
    }

    fn status(r: Result<(), Resp>) -> Option<u16> {
        r.err().map(|r| r.status)
    }

    #[test]
    fn host_table() {
        let g = Guard { port: PORT };
        for h in ["localhost:4321", "127.0.0.1:4321", "[::1]:4321"] {
            assert!(g.check(&req("GET", Some(h), None)).is_ok(), "{h}");
        }
        for h in [
            Some("evil.test:4321"),
            Some("127.0.0.1:4322"),
            Some("LOCALHOST.:4321"),
            Some("LOCALHOST:4321"),
            Some("localhost"),
            Some("localhost:4321.evil.test"),
            Some(""),
            None,
        ] {
            assert_eq!(status(g.check(&req("GET", h, None))), Some(403), "{h:?}");
        }
    }

    #[test]
    fn origin_must_match_or_be_absent() {
        let g = Guard { port: PORT };
        let ok = |o| g.check(&req("GET", Some("localhost:4321"), o));
        assert!(ok(None).is_ok());
        assert!(ok(Some("http://127.0.0.1:4321")).is_ok());
        assert!(ok(Some("http://localhost:4321")).is_ok());
        assert!(ok(Some("http://[::1]:4321")).is_ok());
        assert_eq!(status(ok(Some("https://evil.test"))), Some(403));
        assert_eq!(status(ok(Some("null"))), Some(403));
        assert_eq!(status(ok(Some("https://localhost:4321"))), Some(403));
        assert_eq!(status(ok(Some("http://localhost:1"))), Some(403));
    }

    #[test]
    fn only_get_is_allowed() {
        let g = Guard { port: PORT };
        for m in ["POST", "PUT", "DELETE", "HEAD", "OPTIONS"] {
            let resp = g.check(&req(m, Some("localhost:4321"), None)).err().unwrap_or_else(|| panic!("{m} allowed"));
            assert_eq!(resp.status, 405, "{m}");
            assert!(resp.headers.iter().any(|(k, v)| k == "Allow" && v == "GET"), "{m}");
        }
    }

    const PAUSE: &str = "/api/project/p1/pause";
    const JSON: Option<&str> = Some("application/json");
    const OURS: Option<&str> = Some("http://localhost:4321");

    fn post(path: &str, origin: Option<&str>, content_type: Option<&str>) -> Req {
        Req { path: path.into(), content_type: content_type.map(Into::into), ..req("POST", Some("localhost:4321"), origin) }
    }

    #[test]
    fn a_pause_post_needs_our_origin_and_json() {
        let g = Guard { port: PORT };
        for content_type in ["application/json", "application/json; charset=utf-8", "Application/JSON"] {
            for origin in ["http://localhost:4321", "http://127.0.0.1:4321", "http://[::1]:4321"] {
                assert!(g.check(&post(PAUSE, Some(origin), Some(content_type))).is_ok(), "{origin} {content_type}");
            }
        }
        for origin in [None, Some("http://evil.test"), Some("null"), Some("https://localhost:4321"), Some("http://localhost:1")] {
            assert_eq!(status(g.check(&post(PAUSE, origin, JSON))), Some(403), "{origin:?}");
        }
        for content_type in [None, Some("text/plain"), Some("application/x-www-form-urlencoded"), Some("application/jsonx"), Some("")] {
            assert_eq!(status(g.check(&post(PAUSE, OURS, content_type))), Some(415), "{content_type:?}");
        }
    }

    #[test]
    fn a_post_anywhere_else_is_405() {
        let g = Guard { port: PORT };
        for path in ["/", "/api/overview", "/api/projects", "/api/project/p1", "/api/project/p1/pause/x", "/api/project/pause", "/project/p1/pause"] {
            assert_eq!(status(g.check(&post(path, OURS, JSON))), Some(405), "{path}");
        }
        for method in ["PUT", "DELETE", "PATCH", "OPTIONS"] {
            let req = Req { method: method.into(), ..post(PAUSE, OURS, JSON) };
            assert_eq!(status(g.check(&req)), Some(405), "{method}");
        }
    }

    #[test]
    fn a_pause_post_with_a_foreign_host_is_refused() {
        let g = Guard { port: PORT };
        let req = Req { host: Some("evil.test:4321".into()), ..post(PAUSE, OURS, JSON) };
        assert_eq!(status(g.check(&req)), Some(403));
    }

    #[test]
    fn host_is_checked_before_method() {
        let g = Guard { port: PORT };
        assert_eq!(status(g.check(&req("POST", Some("evil.test"), None))), Some(403));
    }

    #[test]
    fn an_error_response_names_no_request_data() {
        let g = Guard { port: PORT };
        let bad_host = g.check(&req("GET", Some("evil.test:4321"), Some("http://evil.test"))).err().unwrap();
        let bad_method = g.check(&req("POST", Some("localhost:4321"), None)).err().unwrap();
        for r in [bad_host, bad_method] {
            let body = String::from_utf8(r.body).unwrap();
            assert!(!body.contains("evil"));
            assert!(!body.contains("localhost"));
            assert!(!body.contains("POST"));
            assert!(body.starts_with("{\"error\":"));
        }
    }

    #[test]
    fn the_guards_errors_forbid_caching_and_sniffing() {
        let g = Guard { port: PORT };
        let bad_host = g.check(&req("GET", Some("evil.test:4321"), None)).err().unwrap();
        let bad_method = g.check(&req("POST", Some("localhost:4321"), None)).err().unwrap();
        for r in [bad_host, bad_method] {
            assert!(r.headers.iter().any(|(k, v)| k == "Cache-Control" && v == "no-store"));
            assert!(r.headers.iter().any(|(k, v)| k == "X-Content-Type-Options" && v == "nosniff"));
        }
    }

    #[test]
    fn hardening_adds_the_anti_framing_headers_once_to_any_response() {
        let plain = Resp { status: 200, headers: vec![("Content-Type".into(), "text/html".into())], body: vec![] };
        let h = harden(plain);
        let count = |name: &str, value: &str| h.headers.iter().filter(|(k, v)| k == name && v == value).count();
        assert_eq!(count("X-Frame-Options", "DENY"), 1);
        assert_eq!(count("Content-Security-Policy", "frame-ancestors 'none'"), 1);
        assert_eq!(count("Content-Type", "text/html"), 1);
        // Hardening twice does not repeat a header.
        let twice = harden(h);
        assert_eq!(twice.headers.iter().filter(|(k, _)| k == "X-Frame-Options").count(), 1);
    }
}
