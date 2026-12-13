//! Reading SonarCloud's verdict on one pull request: the four calls `merge.md` makes (`api/project_pull_requests/list`,
//! `api/issues/search`, `api/hotspots/search`, `api/qualitygates/project_status`), over `ureq`. Fail closed: a call that
//! fails, answers with anything but 200, is not JSON, lacks a field this module reads, or was made for another commit
//! than the head asked about is an `Err`, never "clean". The token, when one is configured, goes only in the
//! `Authorization` header: never in a URL, never in an error. Redirects are never followed, so the header cannot be
//! forwarded to another host.

use std::time::Duration;

use serde_json::Value;

use crate::shared::source::SecretString;

const USER_AGENT: &str = "cityloom-merge";
const TIMEOUT: Duration = Duration::from_secs(30);
/// `ps=500` is Sonar's largest page, and `merge.md` stops at more issues than one page holds.
const PAGE_SIZE: u64 = 500;
/// No answer is read past this many bytes.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONDITIONS: usize = 20;

/// Where and what to read.
pub struct SonarReads {
    /// The Sonar host (`https://sonarcloud.io`). Plain `http` is accepted for a loopback host only (the tests').
    pub base_url: String,
    pub project_key: String,
    /// Sent as `Authorization: Bearer` when set; the calls `merge.md` makes work without one.
    pub token: Option<SecretString>,
}

/// One open Sonar issue the pull request brings in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SonarIssue {
    pub rule: String,
    pub severity: String,
    /// The path without the project key's prefix.
    pub file: String,
    pub line: Option<u64>,
    pub message: String,
}

/// What Sonar says about a pull request's head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SonarReport {
    pub issues: Vec<SonarIssue>,
    /// Security hotspots still to review: a person's review, never the station's.
    pub hotspots_to_review: u64,
    /// The quality gate's status is `OK`.
    pub gate_ok: bool,
    /// The conditions that are in `ERROR` (metric, value, threshold), when the gate is not.
    pub gate_conditions: Vec<String>,
}

impl SonarReport {
    #[allow(dead_code)] // the merge station judges the report field by field; the whole-report answer is read by the tests
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty() && self.hotspots_to_review == 0 && self.gate_ok
    }
}

/// `host` is one of the loopback names, followed by a port, a path or nothing.
fn loopback(rest: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|h| {
        rest.strip_prefix(h)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([':', '/']))
    })
}

/// The base URL without a trailing slash, when it is one this module may send a request to.
fn base_of(url: &str) -> Result<&str, String> {
    let ok_chars = !url.is_empty()
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '\\'));
    let ok_scheme = url
        .strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty())
        || url.strip_prefix("http://").is_some_and(loopback);
    if !ok_chars || !ok_scheme {
        return Err("the Sonar base URL must be https (http only for localhost) and carry no credentials, query or fragment".to_string());
    }
    Ok(url.trim_end_matches('/'))
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn text<'a>(value: &'a Value, key: &str, what: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{what} has no `{key}`"))
}

fn total(value: &Value, what: &str) -> Result<u64, String> {
    value
        .pointer("/paging/total")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{what} has no `paging.total`"))
}

impl SonarReads {
    /// What Sonar says about pull request `pr` analysed at `head`. Four calls, none skipped.
    pub fn pr_findings(&self, pr: u64, head: &str) -> Result<SonarReport, String> {
        let base = base_of(&self.base_url)?;
        if self.project_key.trim().is_empty() {
            return Err("the Sonar project key is empty".to_string());
        }
        if !is_sha(head) {
            return Err("the head to read Sonar for is not a full lowercase sha".to_string());
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build()
            .into();
        let number = pr.to_string();
        let key = self.project_key.as_str();

        // 1. The analysis Sonar holds must be of this head: a stale one says nothing about it.
        let list = self.get(
            &agent,
            base,
            "api/project_pull_requests/list",
            &[("project", key)],
        )?;
        let listed = list
            .get("pullRequests")
            .and_then(Value::as_array)
            .ok_or("api/project_pull_requests/list has no `pullRequests`")?;
        let entry = listed
            .iter()
            .find(|p| p.get("key").and_then(Value::as_str) == Some(number.as_str()))
            .ok_or_else(|| format!("PR #{pr} is not listed by Sonar (not analysed yet)"))?;
        let analysed = entry
            .pointer("/commit/sha")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("PR #{pr} is listed by Sonar with no commit"))?;
        if analysed != head {
            return Err(format!(
                "Sonar's last analysed sha {analysed} is not the head {head}"
            ));
        }

        // 2. The issues the PR brings in, whatever their severity. More than one page is a person's call.
        let page = PAGE_SIZE.to_string();
        let found = self.get(
            &agent,
            base,
            "api/issues/search",
            &[
                ("componentKeys", key),
                ("pullRequest", &number),
                ("resolved", "false"),
                ("ps", &page),
            ],
        )?;
        let count = total(&found, "api/issues/search")?;
        if count > PAGE_SIZE {
            return Err(format!(
                "Sonar reports {count} issues for PR #{pr}: too many to fix here, a person decides"
            ));
        }
        let rows = found
            .get("issues")
            .and_then(Value::as_array)
            .ok_or("api/issues/search has no `issues`")?;
        if rows.len() as u64 != count {
            return Err(format!(
                "api/issues/search says {count} issues and lists {}",
                rows.len()
            ));
        }
        let prefix = format!("{key}:");
        let issues = rows
            .iter()
            .map(|row| {
                let component = text(row, "component", "an issue")?;
                Ok(SonarIssue {
                    rule: text(row, "rule", "an issue")?.to_string(),
                    severity: text(row, "severity", "an issue")?.to_string(),
                    file: component
                        .strip_prefix(&prefix)
                        .unwrap_or(component)
                        .to_string(),
                    line: row.get("line").and_then(Value::as_u64),
                    message: text(row, "message", "an issue")?.to_string(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;

        // 3. Hotspots wait for a person's review.
        let hotspots = self.get(
            &agent,
            base,
            "api/hotspots/search",
            &[
                ("projectKey", key),
                ("pullRequest", &number),
                ("status", "TO_REVIEW"),
            ],
        )?;
        let hotspots_to_review = total(&hotspots, "api/hotspots/search")?;

        // 4. The quality gate: coverage and duplication count here too, not only issues.
        let gate = self.get(
            &agent,
            base,
            "api/qualitygates/project_status",
            &[("projectKey", key), ("pullRequest", &number)],
        )?;
        let status = gate
            .pointer("/projectStatus/status")
            .and_then(Value::as_str)
            .ok_or("api/qualitygates/project_status has no `projectStatus.status`")?;
        let gate_ok = status == "OK";
        let mut gate_conditions = Vec::new();
        if !gate_ok {
            for c in gate
                .pointer("/projectStatus/conditions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(MAX_CONDITIONS)
            {
                if c.get("status").and_then(Value::as_str) == Some("ERROR") {
                    let field = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("?");
                    gate_conditions.push(format!(
                        "{} is {} (threshold {} {})",
                        field("metricKey"),
                        field("actualValue"),
                        field("comparator"),
                        field("errorThreshold")
                    ));
                }
            }
            if gate_conditions.is_empty() {
                gate_conditions.push(format!("the quality gate reads {status}"));
            }
        }
        Ok(SonarReport {
            issues,
            hotspots_to_review,
            gate_ok,
            gate_conditions,
        })
    }

    /// One GET with its parameters encoded by the HTTP client (never spliced into the URL), judged: 200 and JSON.
    fn get(
        &self,
        agent: &ureq::Agent,
        base: &str,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<Value, String> {
        let mut request = agent
            .get(format!("{base}/{path}"))
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {}", token.expose()));
        }
        for (name, value) in params {
            request = request.query(*name, *value);
        }
        let mut response = request
            .call()
            .map_err(|e| self.scrub(&format!("{path} failed: {e}")))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(format!("{path} answered HTTP {status}"));
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(|e| self.scrub(&format!("{path}: the answer could not be read (over {MAX_BODY_BYTES} bytes, or cut off): {e}")))?;
        serde_json::from_str(&body).map_err(|_| format!("{path} did not answer with JSON"))
    }

    /// An error text without the token, whatever put it there.
    fn scrub(&self, message: &str) -> String {
        match &self.token {
            Some(token) if !token.expose().is_empty() => {
                message.replace(token.expose(), "<redacted>")
            }
            _ => message.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::{Request, serve_http};
    use std::sync::{Arc, Mutex};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const KEY: &str = "alandovskis_cityloom";

    type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

    /// A Sonar that answers all four calls for PR 7 from `answer(path-without-query)`; `None` falls back to the clean answer.
    fn sonar(answer: impl Fn(&str) -> Option<(u16, String)> + Send + 'static) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let url = serve_http(move |r: &Request| {
            log.lock()
                .unwrap()
                .push((r.path.clone(), r.headers.clone()));
            let route = r.path.split('?').next().unwrap_or("");
            answer(route).unwrap_or_else(|| clean(route))
        });
        (url, seen)
    }

    fn clean(route: &str) -> (u16, String) {
        let body = match route {
            "/api/project_pull_requests/list" => {
                format!(
                    r#"{{"pullRequests":[{{"key":"6","commit":{{"sha":"aaaa"}}}},{{"key":"7","commit":{{"sha":"{HEAD}"}}}}]}}"#
                )
            }
            "/api/issues/search" => r#"{"paging":{"total":0},"issues":[]}"#.to_string(),
            "/api/hotspots/search" => r#"{"paging":{"total":0},"hotspots":[]}"#.to_string(),
            "/api/qualitygates/project_status" => {
                r#"{"projectStatus":{"status":"OK","conditions":[]}}"#.to_string()
            }
            other => return (404, format!("no route {other}")),
        };
        (200, body)
    }

    fn reads(url: &str) -> SonarReads {
        SonarReads {
            base_url: url.to_string(),
            project_key: KEY.to_string(),
            token: None,
        }
    }

    #[test]
    fn a_clean_pull_request_reads_clean_with_the_four_calls_and_their_parameters() {
        let (url, seen) = sonar(|_| None);
        let report = reads(&url).pr_findings(7, HEAD).unwrap();
        assert_eq!(
            report,
            SonarReport {
                issues: vec![],
                hotspots_to_review: 0,
                gate_ok: true,
                gate_conditions: vec![]
            }
        );
        assert!(report.is_clean());
        let seen = seen.lock().unwrap();
        let paths: Vec<&str> = seen.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                format!("/api/project_pull_requests/list?project={KEY}"),
                format!(
                    "/api/issues/search?componentKeys={KEY}&pullRequest=7&resolved=false&ps=500"
                ),
                format!("/api/hotspots/search?projectKey={KEY}&pullRequest=7&status=TO_REVIEW"),
                format!("/api/qualitygates/project_status?projectKey={KEY}&pullRequest=7"),
            ]
        );
        for (_, headers) in seen.iter() {
            assert!(
                headers.contains(&("user-agent".to_string(), "cityloom-merge".to_string())),
                "{headers:?}"
            );
        }
    }

    #[test]
    fn issues_hotspots_and_a_failed_gate_are_reported_not_hidden() {
        let (url, _) = sonar(|route| {
            match route {
            "/api/issues/search" => Some((
                200,
                format!(r#"{{"paging":{{"total":2}},"issues":[{{"rule":"rust:S3776","severity":"CRITICAL","component":"{KEY}:crates/a/src/b.rs","line":42,"message":"too complex"}},{{"rule":"x:y","severity":"MINOR","component":"{KEY}:c.rs","message":"no line"}}]}}"#),
            )),
            "/api/hotspots/search" => Some((200, r#"{"paging":{"total":3}}"#.to_string())),
            "/api/qualitygates/project_status" => Some((
                200,
                r#"{"projectStatus":{"status":"ERROR","conditions":[{"status":"OK","metricKey":"x"},{"status":"ERROR","metricKey":"new_coverage","actualValue":"61.0","comparator":"LT","errorThreshold":"80"}]}}"#.to_string(),
            )),
            _ => None,
        }
        });
        let report = reads(&url).pr_findings(7, HEAD).unwrap();
        assert_eq!(report.issues.len(), 2);
        assert_eq!(
            report.issues[0],
            SonarIssue {
                rule: "rust:S3776".into(),
                severity: "CRITICAL".into(),
                file: "crates/a/src/b.rs".into(),
                line: Some(42),
                message: "too complex".into()
            }
        );
        assert_eq!(report.issues[1].line, None);
        assert_eq!(report.hotspots_to_review, 3);
        assert!(!report.gate_ok && !report.is_clean());
        assert_eq!(
            report.gate_conditions,
            vec!["new_coverage is 61.0 (threshold LT 80)".to_string()]
        );
    }

    #[test]
    fn a_stale_analysis_is_an_error_naming_both_shas_and_a_missing_one_is_an_error() {
        let other = "f".repeat(40);
        let stale = other.clone();
        let (url, _) = sonar(move |route| {
            (route == "/api/project_pull_requests/list").then(|| {
                (
                    200,
                    format!(r#"{{"pullRequests":[{{"key":"7","commit":{{"sha":"{stale}"}}}}]}}"#),
                )
            })
        });
        let err = reads(&url).pr_findings(7, HEAD).unwrap_err();
        assert!(err.contains(&other) && err.contains(HEAD), "{err}");
        let (url, _) = sonar(|route| {
            (route == "/api/project_pull_requests/list").then(|| {
                (
                    200,
                    r#"{"pullRequests":[{"key":"6","commit":{"sha":"a"}}]}"#.to_string(),
                )
            })
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("not listed")
        );
        let (url, _) = sonar(|route| {
            (route == "/api/project_pull_requests/list")
                .then(|| (200, r#"{"pullRequests":[{"key":"7"}]}"#.to_string()))
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("no commit")
        );
    }

    #[test]
    fn every_call_failing_is_an_error_whatever_the_cause() {
        let routes = [
            "/api/project_pull_requests/list",
            "/api/issues/search",
            "/api/hotspots/search",
            "/api/qualitygates/project_status",
        ];
        for route in routes {
            for (status, body) in [
                (500, "boom"),
                (404, ""),
                (302, ""),
                (200, "not json"),
                (200, "{}"),
                (200, "[]"),
                (200, "null"),
            ] {
                let (url, _) = sonar(move |r| (r == route).then(|| (status, body.to_string())));
                let err = reads(&url).pr_findings(7, HEAD).unwrap_err();
                assert!(
                    err.contains(route.trim_start_matches('/')),
                    "{route} {status} {body}: {err}"
                );
            }
        }
        // A server that is not there at all.
        let gone = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        assert!(reads(&gone).pr_findings(7, HEAD).is_err());
    }

    #[test]
    fn a_missing_paging_total_or_a_missing_gate_status_is_an_error() {
        let (url, _) = sonar(|route| {
            (route == "/api/issues/search").then(|| (200, r#"{"issues":[]}"#.to_string()))
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("paging.total")
        );
        let (url, _) = sonar(|route| {
            (route == "/api/hotspots/search").then(|| (200, r#"{"hotspots":[]}"#.to_string()))
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("paging.total")
        );
        let (url, _) = sonar(|route| {
            (route == "/api/qualitygates/project_status")
                .then(|| (200, r#"{"projectStatus":{}}"#.to_string()))
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("projectStatus.status")
        );
        // An issue row without its fields is not read as no issue.
        let (url, _) = sonar(|route| {
            (route == "/api/issues/search").then(|| {
                (
                    200,
                    r#"{"paging":{"total":1},"issues":[{"rule":"r"}]}"#.to_string(),
                )
            })
        });
        assert!(reads(&url).pr_findings(7, HEAD).is_err());
    }

    #[test]
    fn more_issues_than_one_page_or_a_short_list_is_an_error_not_a_truncated_read() {
        let (url, seen) = sonar(|route| {
            (route == "/api/issues/search")
                .then(|| (200, r#"{"paging":{"total":501},"issues":[]}"#.to_string()))
        });
        let err = reads(&url).pr_findings(7, HEAD).unwrap_err();
        assert!(err.contains("501") && err.contains("person"), "{err}");
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "nothing is read after the overflow"
        );
        let (url, _) = sonar(|route| {
            (route == "/api/issues/search")
                .then(|| (200, r#"{"paging":{"total":3},"issues":[]}"#.to_string()))
        });
        assert!(
            reads(&url)
                .pr_findings(7, HEAD)
                .unwrap_err()
                .contains("lists 0")
        );
    }

    #[test]
    fn an_answer_over_the_size_cap_is_an_error() {
        let big = "x".repeat(MAX_BODY_BYTES as usize + 10);
        let (url, _) = sonar(move |route| {
            (route == "/api/hotspots/search")
                .then(|| (200, format!(r#"{{"paging":{{"total":0}},"pad":"{big}"}}"#)))
        });
        assert!(reads(&url).pr_findings(7, HEAD).is_err());
    }

    #[test]
    fn values_are_encoded_as_parameters_and_cannot_add_one() {
        let (url, seen) = sonar(|_| None);
        let mut r = reads(&url);
        r.project_key = "a b&pullRequest=9#x".to_string();
        let _ = r.pr_findings(7, HEAD);
        let seen = seen.lock().unwrap();
        let (path, _) = &seen[0];
        assert!(
            path.starts_with("/api/project_pull_requests/list?project="),
            "{path}"
        );
        assert!(
            !path.contains(' ') && !path.contains('#') && !path.contains("&pullRequest"),
            "{path}"
        );
        assert!(path.contains("%26"), "{path}");
        for (path, _) in seen.iter().skip(1) {
            assert!(path.contains("%26") && !path.contains(' '), "{path}");
        }
    }

    #[test]
    fn the_token_is_only_ever_a_bearer_header_and_never_in_a_url_or_an_error() {
        let token = "tok-SECRETSECRET123";
        let (url, seen) = sonar(move |route| {
            (route == "/api/issues/search").then(|| (500, format!("oops {token}")))
        });
        let mut r = reads(&url);
        r.token = Some(SecretString::new(token.to_string()));
        let err = r.pr_findings(7, HEAD).unwrap_err();
        assert!(!err.contains(token), "{err}");
        let seen = seen.lock().unwrap();
        for (path, headers) in seen.iter() {
            assert!(!path.contains(token), "{path}");
            assert!(
                headers.contains(&("authorization".to_string(), format!("Bearer {token}"))),
                "{headers:?}"
            );
        }
        // Without a token no Authorization header is sent.
        let (url, seen) = sonar(|_| None);
        reads(&url).pr_findings(7, HEAD).unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(_, h)| h.iter().all(|(n, _)| n != "authorization"))
        );
    }

    #[test]
    fn a_redirect_is_not_followed_so_the_token_goes_nowhere_else() {
        let (url, seen) = sonar(|route| {
            (route == "/api/project_pull_requests/list").then(|| (301, String::new()))
        });
        let mut r = reads(&url);
        r.token = Some(SecretString::new("tok-x".to_string()));
        assert!(r.pr_findings(7, HEAD).unwrap_err().contains("301"));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_base_url_that_is_not_https_or_loopback_or_carries_credentials_sends_nothing() {
        for bad in [
            "http://sonar.example",
            "ftp://x",
            "https://user:pw@sonar.example",
            "https://sonar.example?x=1",
            "",
            "https://",
            "http://127.0.0.1.evil.example",
        ] {
            let r = SonarReads {
                base_url: bad.to_string(),
                project_key: KEY.to_string(),
                token: Some(SecretString::new("t".into())),
            };
            assert!(
                r.pr_findings(7, HEAD).unwrap_err().contains("base URL"),
                "{bad}"
            );
        }
        assert_eq!(
            base_of("https://sonarcloud.io/").unwrap(),
            "https://sonarcloud.io"
        );
        assert_eq!(
            base_of("http://localhost:9000").unwrap(),
            "http://localhost:9000"
        );
    }

    #[test]
    fn a_head_that_is_not_a_full_sha_is_refused_before_any_call() {
        let (url, seen) = sonar(|_| None);
        assert!(reads(&url).pr_findings(7, "main").is_err());
        assert!(seen.lock().unwrap().is_empty());
    }
}
