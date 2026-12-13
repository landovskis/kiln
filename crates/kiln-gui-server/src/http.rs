//! Pure request and response types and the loopback guard. No I/O.

/// A request, reduced to what the guard and the handlers need.
pub struct Req {
    pub method: String,
    pub path: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
}

/// A response.
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Adds the headers every response carries, whoever built it: no framing by any page. Idempotent.
pub fn harden(mut resp: Resp) -> Resp {
    for (name, value) in [
        ("X-Frame-Options", "DENY"),
        ("Content-Security-Policy", "frame-ancestors 'none'"),
    ] {
        if !resp
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            resp.headers.push((name.to_string(), value.to_string()));
        }
    }
    resp
}

/// Checks every request first: Host, Origin, then method.
pub struct Guard {
    pub port: u16,
}

impl Guard {
    pub fn check(&self, req: &Req) -> Result<(), Resp> {
        let hosts = self.hosts();
        let host_ok = req
            .host
            .as_deref()
            .is_some_and(|h| hosts.iter().any(|a| a == h));
        let origin_ok = req.origin.as_deref().is_none_or(|o| {
            o.strip_prefix("http://")
                .is_some_and(|h| hosts.iter().any(|a| a == h))
        });
        if !host_ok || !origin_ok {
            return Err(fixed(403, "forbidden", &[]));
        }
        if req.method != "GET" {
            return Err(fixed(405, "method not allowed", &[("Allow", "GET")]));
        }
        Ok(())
    }

    /// The three exact `Host` forms for the bound port.
    fn hosts(&self) -> [String; 3] {
        let p = self.port;
        [
            format!("localhost:{p}"),
            format!("127.0.0.1:{p}"),
            format!("[::1]:{p}"),
        ]
    }
}

/// A fixed JSON error that echoes nothing from the request.
fn fixed(status: u16, error: &str, extra: &[(&str, &str)]) -> Resp {
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    Resp {
        status,
        headers,
        body: format!("{{\"error\":\"{error}\"}}").into_bytes(),
    }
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
            let resp = g
                .check(&req(m, Some("localhost:4321"), None))
                .err()
                .unwrap_or_else(|| panic!("{m} allowed"));
            assert_eq!(resp.status, 405, "{m}");
            assert!(
                resp.headers.iter().any(|(k, v)| k == "Allow" && v == "GET"),
                "{m}"
            );
        }
    }

    #[test]
    fn host_is_checked_before_method() {
        let g = Guard { port: PORT };
        assert_eq!(
            status(g.check(&req("POST", Some("evil.test"), None))),
            Some(403)
        );
    }

    #[test]
    fn an_error_response_names_no_request_data() {
        let g = Guard { port: PORT };
        let bad_host = g
            .check(&req(
                "GET",
                Some("evil.test:4321"),
                Some("http://evil.test"),
            ))
            .err()
            .unwrap();
        let bad_method = g
            .check(&req("POST", Some("localhost:4321"), None))
            .err()
            .unwrap();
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
        let bad_host = g
            .check(&req("GET", Some("evil.test:4321"), None))
            .err()
            .unwrap();
        let bad_method = g
            .check(&req("POST", Some("localhost:4321"), None))
            .err()
            .unwrap();
        for r in [bad_host, bad_method] {
            assert!(
                r.headers
                    .iter()
                    .any(|(k, v)| k == "Cache-Control" && v == "no-store")
            );
            assert!(
                r.headers
                    .iter()
                    .any(|(k, v)| k == "X-Content-Type-Options" && v == "nosniff")
            );
        }
    }

    #[test]
    fn hardening_adds_the_anti_framing_headers_once_to_any_response() {
        let plain = Resp {
            status: 200,
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: vec![],
        };
        let h = harden(plain);
        let count = |name: &str, value: &str| {
            h.headers
                .iter()
                .filter(|(k, v)| k == name && v == value)
                .count()
        };
        assert_eq!(count("X-Frame-Options", "DENY"), 1);
        assert_eq!(
            count("Content-Security-Policy", "frame-ancestors 'none'"),
            1
        );
        assert_eq!(count("Content-Type", "text/html"), 1);
        // Hardening twice does not repeat a header.
        let twice = harden(h);
        assert_eq!(
            twice
                .headers
                .iter()
                .filter(|(k, _)| k == "X-Frame-Options")
                .count(),
            1
        );
    }
}
