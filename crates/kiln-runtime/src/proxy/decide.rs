//! Asking OPA whether a request may go through. Any doubt is a refusal.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use super::registry::{CallerWire, Registration, State};
use super::usage::UsageInput;

/// What a sandbox asked for. `path` has no query string and is `None` for a CONNECT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Request {
    pub state: State,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub allow: bool,
    pub reason: String,
}

pub(crate) trait Decider: Send + Sync {
    fn decide(&self, reg: &Registration, req: &Request, usage: &UsageInput) -> Decision;
}

/// The document OPA is asked about: exactly what `kiln.rego` reads.
pub(crate) fn input(reg: &Registration, req: &Request, usage: &UsageInput) -> Value {
    let caller = CallerWire::from(&reg.caller);
    json!({
        "caller": {
            "work_item": caller.work_item,
            "role": caller.role,
            "name": caller.name,
            "container": reg.container,
        },
        "request": req,
        "usage": usage,
    })
}

/// How often at most the log says that the policy is unavailable: a stopped OPA refuses every request of every sandbox.
const LOG_EVERY: Duration = Duration::from_secs(60);

type Log = Box<dyn Fn(&str) + Send + Sync>;

pub(crate) struct Opa {
    url: String,
    agent: ureq::Agent,
    log: Log,
    unavailable: Mutex<Sparse>,
}

impl Opa {
    pub fn new(url: &str) -> Opa {
        Opa::with_log(url, Box::new(|line| eprintln!("kiln-proxy: {line}")))
    }

    fn with_log(url: &str, log: Log) -> Opa {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(2))).build().into();
        Opa { url: url.trim_end_matches('/').to_string(), agent, log, unavailable: Mutex::default() }
    }

    /// The refusal of a request OPA did not decide, logged: no decision log of OPA's has it.
    fn unavailable(&self, reg: &Registration, why: &str) -> Decision {
        let reason = format!("policy unavailable: {why}");
        let due = self.unavailable.lock().unwrap_or_else(|e| e.into_inner()).due(Instant::now());
        if let Some(skipped) = due {
            let before = if skipped == 0 { String::new() } else { format!(" ({skipped} more since the last such line)") };
            (self.log)(&format!("{reason}; a request of {} was refused{before}", reg.container));
        }
        Decision { allow: false, reason }
    }

    fn ask(&self, input: Value) -> Result<Decision, String> {
        let endpoint = format!("{}/v1/data/kiln/decision", self.url);
        let mut response = self.agent.post(&endpoint).send_json(json!({ "input": input })).map_err(|e| e.to_string())?;
        let answer: Value = response.body_mut().read_json().map_err(|e| e.to_string())?;
        let result = answer.get("result").ok_or("no result in the answer")?;
        let allow = result.get("allow").and_then(Value::as_bool).ok_or("result has no boolean allow")?;
        let reason = result.get("reason").and_then(Value::as_str).ok_or("result has no string reason")?;
        Ok(Decision { allow, reason: reason.to_string() })
    }
}

/// Lets one log line through per `LOG_EVERY`, and counts the others.
#[derive(Default)]
struct Sparse {
    last: Option<Instant>,
    skipped: u64,
}

impl Sparse {
    /// Whether a line is due at `now`: `Some` of how many were not let through since the last one, or `None`.
    fn due(&mut self, now: Instant) -> Option<u64> {
        if self.last.is_some_and(|last| now.saturating_duration_since(last) < LOG_EVERY) {
            self.skipped += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.skipped))
    }
}

impl Decider for Opa {
    fn decide(&self, reg: &Registration, req: &Request, usage: &UsageInput) -> Decision {
        self.ask(input(reg, req, usage)).unwrap_or_else(|why| self.unavailable(reg, &why))
    }
}

#[cfg(test)]
mod tests {
    use kiln_core::sandbox::Caller;

    use super::super::usage::Counts;
    use super::*;

    fn reg(caller: Caller) -> Registration {
        Registration { registries: vec![], container: "kiln-gate-x".into(), addresses: vec!["172.20.0.5".parse().unwrap()], caller, state: State::Provider }
    }

    fn counts(r: u64, t: u64) -> Counts {
        Counts { requests_hour: r, tokens_day: t }
    }

    #[test]
    fn the_input_has_the_shape_the_policy_reads() {
        let req = Request { state: State::Provider, host: "api.example.test".into(), port: 443, method: "POST".into(), path: Some("/v1/messages".into()) };
        let usage = UsageInput { container: counts(3, 700), work_item: Some(counts(5, 900)) };
        assert_eq!(
            input(&reg(Caller::station(Some("WI-12"), "builder")), &req, &usage),
            json!({
                "caller": {"work_item": "WI-12", "role": "station", "name": "builder", "container": "kiln-gate-x"},
                "request": {"state": "Provider", "host": "api.example.test", "port": 443, "method": "POST", "path": "/v1/messages"},
                "usage": {
                    "container": {"requests_hour": 3, "tokens_day": 700},
                    "work_item": {"requests_hour": 5, "tokens_day": 900},
                },
            })
        );
    }

    #[test]
    fn a_caller_without_a_work_item_has_a_null_one_and_no_work_item_usage() {
        let req = Request { state: State::Registries, host: "h.test".into(), port: 443, method: "CONNECT".into(), path: None };
        let usage = UsageInput { container: counts(0, 0), work_item: None };
        assert_eq!(
            input(&reg(Caller::station(None, "ideate")), &req, &usage),
            json!({
                "caller": {"work_item": null, "role": "station", "name": "ideate", "container": "kiln-gate-x"},
                "request": {"state": "Registries", "host": "h.test", "port": 443, "method": "CONNECT", "path": null},
                "usage": {"container": {"requests_hour": 0, "tokens_day": 0}},
            })
        );
    }

    fn some_request() -> (Registration, Request, UsageInput) {
        (
            reg(Caller::gate("WI-12", "red")),
            Request { state: State::None, host: "h.test".into(), port: 443, method: "CONNECT".into(), path: None },
            UsageInput { container: counts(0, 0), work_item: Some(counts(0, 0)) },
        )
    }

    #[test]
    fn an_unreachable_policy_refuses() {
        let (r, req, u) = some_request();
        let d = Opa::new("http://127.0.0.1:9").decide(&r, &req, &u);
        assert!(!d.allow);
        assert!(d.reason.starts_with("policy unavailable"), "{}", d.reason);
    }

    /// An `Opa` whose log lines are kept.
    fn logged(url: &str) -> (Opa, std::sync::Arc<Mutex<Vec<String>>>) {
        let lines = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&lines);
        (Opa::with_log(url, Box::new(move |line| sink.lock().unwrap().push(line.to_string()))), lines)
    }

    #[test]
    fn a_policy_that_cannot_be_asked_or_gives_no_usable_answer_is_logged_and_never_floods_the_log() {
        let (r, req, u) = some_request();
        let (opa, lines) = logged("http://127.0.0.1:9");
        for _ in 0..50 {
            assert!(!opa.decide(&r, &req, &u).allow);
        }
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("policy unavailable") && lines[0].contains("kiln-gate-x"), "{lines:?}");

        let (url, handle) = stub(200, "{}");
        let (opa, lines) = logged(&url);
        opa.decide(&r, &req, &u);
        handle.join().unwrap();
        assert!(lines.lock().unwrap()[0].contains("no result in the answer"));
        // A decision, even a refusal, is OPA's own to log.
        let (url, handle) = stub(200, r#"{"result":{"allow":false,"reason":"host not in registries"}}"#);
        let (opa, lines) = logged(&url);
        opa.decide(&r, &req, &u);
        handle.join().unwrap();
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn a_line_a_minute_is_logged_with_how_many_were_not() {
        let start = Instant::now();
        let mut sparse = Sparse::default();
        let at = |secs| start + Duration::from_secs(secs);
        assert_eq!(sparse.due(at(0)), Some(0));
        assert_eq!([sparse.due(at(1)), sparse.due(at(59))], [None, None]);
        assert_eq!(sparse.due(at(60)), Some(2));
        assert_eq!(sparse.due(at(61)), None);
        assert_eq!(sparse.due(at(500)), Some(1));
    }

    /// Answers one request with `body` and returns the stub's URL and what the request was.
    fn stub(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<(String, String)>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = std::thread::spawn(move || {
            let mut request = server.recv().unwrap();
            let mut sent = String::new();
            std::io::Read::read_to_string(request.as_reader(), &mut sent).unwrap();
            let line = format!("{} {}", request.method(), request.url());
            request.respond(tiny_http::Response::from_string(body).with_status_code(status)).unwrap();
            (line, sent)
        });
        (url, handle)
    }

    #[test]
    fn a_malformed_answer_refuses() {
        for (status, body) in [(200, "{}"), (200, r#"{"result":{"allow":"yes","reason":"x"}}"#), (200, "nope"), (500, "{}")] {
            let (url, handle) = stub(status, body);
            let (r, req, u) = some_request();
            let d = Opa::new(&url).decide(&r, &req, &u);
            handle.join().unwrap();
            assert!(!d.allow, "{body}");
            assert!(d.reason.starts_with("policy unavailable"), "{}", d.reason);
        }
    }

    #[test]
    fn a_well_formed_answer_is_taken_and_the_input_is_posted() {
        let (url, handle) = stub(200, r#"{"result":{"allow":true,"reason":"allowed"}}"#);
        let (r, req, u) = some_request();
        let d = Opa::new(&url).decide(&r, &req, &u);
        let (line, sent) = handle.join().unwrap();
        assert_eq!(d, Decision { allow: true, reason: "allowed".into() });
        assert_eq!(line, "POST /v1/data/kiln/decision");
        assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), json!({"input": input(&r, &req, &u)}));
    }

    /// Runs the real policy (needs docker) on what `input` serializes, to catch drift between the two.
    #[test]
    #[ignore = "runs openpolicyagent/opa in docker"]
    fn the_real_policy_reads_the_input() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        fn run(input: &Value) -> Value {
            let policy = concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy");
            let mut child = Command::new("docker")
                .args(["run", "--rm", "-i", "-v", &format!("{policy}:/p:ro"), "openpolicyagent/opa:1.23.3"])
                .args(["eval", "-d", "/p", "-I", "-f", "raw", "data.kiln.decision"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            serde_json::from_slice(&out.stdout).unwrap()
        }

        let provider =
            Request { state: State::Provider, host: "api.anthropic.com".into(), port: 443, method: "POST".into(), path: Some("/v1/messages".into()) };
        let usage = UsageInput { container: counts(3, 700), work_item: Some(counts(5, 900)) };
        let station = run(&input(&reg(Caller::station(Some("WI-12"), "builder")), &provider, &usage));
        assert_eq!(station["allow"], true, "{station}");

        let connect = Request { state: State::Registries, host: "github.com".into(), port: 443, method: "CONNECT".into(), path: None };
        let usage = UsageInput { container: counts(0, 0), work_item: None };
        let nobody = run(&input(&reg(Caller::station(None, "ideate")), &connect, &usage));
        assert_eq!(nobody["allow"], true, "{nobody}");

        let usage = UsageInput { container: counts(3, 700), work_item: Some(counts(5, 900)) };
        let gate = run(&input(&reg(Caller::gate("WI-12", "red")), &provider, &usage));
        assert_eq!(gate["allow"], false, "{gate}");
        assert_eq!(gate["reason"], "provider not allowed for a gate");
    }
}
