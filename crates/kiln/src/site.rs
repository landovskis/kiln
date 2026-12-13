//! The live site, probed after a deploy: `/` answers 200, `/api/me` answers
//! 401 (accounts on, nobody signed in) or 503 with `account-unavailable`
//! (accounts off).

use std::time::Duration;

use crate::shared::source::SourceError;

/// What the live site answers. A status of any kind is an answer; only a
/// connection or protocol failure is an error.
pub trait SiteProbe {
    fn home(&self) -> Result<u16, SourceError>;
    fn me(&self) -> Result<(u16, String), SourceError>;
}

#[derive(Debug)]
pub struct Site {
    base: String,
    agent: ureq::Agent,
}

impl Site {
    /// `base` is the site's URL without a trailing slash.
    pub fn new(base: String) -> Site {
        // A status is an answer, and a redirect is reported, not followed.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build()
            .into();
        Site { base, agent }
    }

    fn get(&self, path: &str) -> Result<(u16, String), SourceError> {
        let mut response = self
            .agent
            .get(&format!("{}{path}", self.base))
            .header("User-Agent", "cityloom-deploy")
            .call()
            .map_err(|e| SourceError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| SourceError::Transport(e.to_string()))?;
        Ok((status, body))
    }
}

impl SiteProbe for Site {
    fn home(&self) -> Result<u16, SourceError> {
        self.get("/").map(|(status, _)| status)
    }

    fn me(&self) -> Result<(u16, String), SourceError> {
        self.get("/api/me")
    }
}

/// Why the site check did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteFailure {
    /// The site answered, and not as it should: the line gives the answers as they were.
    Answered(String),
    /// No answer was got (connection, timeout): nothing is known of the site.
    Unreachable(String),
}

/// `Ok` when the site answers as it should.
pub fn check(p: &dyn SiteProbe) -> Result<(), SiteFailure> {
    let unreachable = |e: SourceError| SiteFailure::Unreachable(e.to_string());
    let answered = |line: String| SiteFailure::Answered(line);
    let home = p.home().map_err(unreachable)?;
    if home != 200 {
        return Err(answered(format!("site /: {home}")));
    }
    let (status, body) = p.me().map_err(unreachable)?;
    match status {
        401 => Ok(()),
        503 if body.contains("account-unavailable") => Ok(()),
        503 => Err(answered(
            "/api/me: 503 without account-unavailable".to_string(),
        )),
        other => Err(answered(format!("/api/me: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::serve_http;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A local server: `handler(path)` gives (status, body); every request's
    /// `User-Agent` is pushed to `agents`. Returns the base URL.
    fn serve(
        agents: Arc<Mutex<Vec<String>>>,
        handler: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> String {
        serve_http(move |r| {
            let agent = r.header("user-agent");
            if !agent.is_empty() {
                agents.lock().unwrap().push(agent.to_string());
            }
            handler(&r.path)
        })
    }

    fn site(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Site {
        Site::new(serve(Arc::new(Mutex::new(Vec::new())), handler))
    }

    #[test]
    fn home_200_and_me_401_pass() {
        let s = site(|path| {
            if path == "/" {
                (200, "ok".into())
            } else {
                (401, String::new())
            }
        });
        assert_eq!(check(&s), Ok(()));
    }

    #[test]
    fn me_503_with_account_unavailable_passes() {
        let s = site(|path| {
            if path == "/" {
                (200, "ok".into())
            } else {
                (503, "account-unavailable".into())
            }
        });
        assert_eq!(check(&s), Ok(()));
    }

    #[test]
    fn me_503_without_the_body_text_fails_with_the_answer() {
        let s = site(|path| {
            if path == "/" {
                (200, "ok".into())
            } else {
                (503, "bad gateway".into())
            }
        });
        assert_eq!(
            check(&s),
            Err(SiteFailure::Answered(
                "/api/me: 503 without account-unavailable".to_string()
            ))
        );
    }

    #[test]
    fn home_500_fails_with_the_status() {
        let s = site(|_| (500, "boom".into()));
        assert_eq!(
            check(&s),
            Err(SiteFailure::Answered("site /: 500".to_string()))
        );
    }

    #[test]
    fn me_other_status_fails_with_the_status() {
        let s = site(|path| {
            if path == "/" {
                (200, "ok".into())
            } else {
                (200, "{}".into())
            }
        });
        assert_eq!(
            check(&s),
            Err(SiteFailure::Answered("/api/me: 200".to_string()))
        );
    }

    #[test]
    fn a_redirect_is_reported_not_followed() {
        let s = site(|_| (302, String::new()));
        assert_eq!(s.home().unwrap(), 302);
    }

    #[test]
    fn a_connection_failure_is_unreachable_not_an_answer() {
        let url = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let failure = check(&Site::new(url)).unwrap_err();
        assert!(
            matches!(&failure, SiteFailure::Unreachable(m) if m.starts_with("request failed")),
            "{failure:?}"
        );
    }

    #[test]
    fn both_requests_send_the_cityloom_deploy_user_agent() {
        let agents = Arc::new(Mutex::new(Vec::new()));
        let s = Site::new(serve(agents.clone(), |path| {
            if path == "/" {
                (200, "ok".into())
            } else {
                (401, String::new())
            }
        }));
        check(&s).unwrap();
        assert_eq!(
            *agents.lock().unwrap(),
            vec!["cityloom-deploy".to_string(), "cityloom-deploy".to_string()]
        );
    }
}
