//! The daemon's side of the admin API (see `admin.rs`). No error it returns holds the token.

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq::Body;
use ureq::http::Response;

use super::admin::valid_name;
use super::registry::{Registration, State};
use crate::shared::source::SecretString;

const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct ProxyClient {
    /// Scheme and authority of the admin port, no trailing slash, e.g. `http://127.0.0.1:3130`.
    base: String,
    token: SecretString,
    agent: ureq::Agent,
}

impl ProxyClient {
    pub fn new(base: &str, token: SecretString) -> ProxyClient {
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(TIMEOUT)).http_status_as_error(false).max_redirects(0).proxy(None).build().into();
        ProxyClient { base: base.trim_end_matches('/').to_string(), token, agent }
    }

    /// The commit the proxy was built from.
    pub fn health(&self) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        struct Health {
            version: String,
        }
        let response = self.agent.get(format!("{}/health", self.base)).call();
        let health: Health = self.json("ask the proxy's health", response)?;
        Ok(health.version)
    }

    pub fn register(&self, registration: &Registration) -> Result<(), String> {
        let path = self.container_path(&registration.container)?;
        self.put("register", &path, registration)
    }

    pub fn set_state(&self, container: &str, state: State, registries: &[String]) -> Result<(), String> {
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(skip_serializing_if = "<[String]>::is_empty")]
            registries: &'a [String],
            state: State,
        }
        let path = format!("{}/state", self.container_path(container)?);
        self.put("set the network state", &path, &Body { state, registries })
    }

    pub fn unregister(&self, container: &str) -> Result<(), String> {
        let path = self.container_path(container)?;
        let response = self.agent.delete(&path).header("Authorization", self.bearer()).call();
        self.answer("unregister", response).map(|_| ())
    }

    pub fn list(&self) -> Result<Vec<Registration>, String> {
        let response = self.agent.get(format!("{}/containers", self.base)).header("Authorization", self.bearer()).call();
        self.json("list the registrations", response)
    }

    /// The tokens a work item has spent over its whole life, as the proxy counts them (0 for one it has never seen).
    pub fn work_item_tokens(&self, id: &str) -> Result<u64, String> {
        #[derive(serde::Deserialize)]
        struct Tokens {
            tokens: u64,
        }
        if !valid_name(id) {
            return Err(format!("{id:?} is not a work item name"));
        }
        let response = self.agent.get(format!("{}/work-items/{id}/usage", self.base)).header("Authorization", self.bearer()).call();
        let tokens: Tokens = self.json("read the work item's tokens", response)?;
        Ok(tokens.tokens)
    }

    fn container_path(&self, container: &str) -> Result<String, String> {
        if !valid_name(container) {
            return Err(format!("{container:?} is not a container name"));
        }
        Ok(format!("{}/containers/{container}", self.base))
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token.expose())
    }

    /// Puts `body` at `url`; the answer has nothing worth reading.
    fn put<T: Serialize>(&self, what: &str, url: &str, body: &T) -> Result<(), String> {
        let response = self.agent.put(url).header("Authorization", self.bearer()).send_json(body);
        self.answer(what, response).map(|_| ())
    }

    fn json<T: DeserializeOwned>(&self, what: &str, response: Result<Response<Body>, ureq::Error>) -> Result<T, String> {
        let mut response = self.answer(what, response)?;
        response.body_mut().read_json().map_err(|e| self.scrub(format!("could not {what}: the proxy's answer is not understood: {e}")))
    }

    /// The response when it is a success; otherwise an error naming its status and the proxy's reason.
    fn answer(&self, what: &str, response: Result<Response<Body>, ureq::Error>) -> Result<Response<Body>, String> {
        let mut response = response.map_err(|e| self.scrub(format!("could not {what}: the proxy at {} is unreachable: {e}", self.base)))?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let reason = response.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
        let reason = reason.lines().next().unwrap_or_default().trim().to_string();
        Err(self.scrub(format!("could not {what}: the proxy answered {status}: {reason}")))
    }

    /// `text` with the token taken out, should anything (a stranger on the port, say) have echoed it back.
    fn scrub(&self, text: String) -> String {
        text.replace(self.token.expose(), "<redacted>")
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use kiln_core::sandbox::Caller;

    use super::super::PROXY_VERSION;
    use super::super::server::testing::{self, TOKEN};
    use super::*;

    fn registration(container: &str, ip: &str) -> Registration {
        Registration {
            registries: vec![],
            container: container.into(),
            addresses: vec![ip.parse().unwrap()],
            caller: Caller::station(Some("WI-12"), "implement"),
            state: State::None,
        }
    }

    #[test]
    fn round_trip_against_a_running_server() {
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        let (ports, _) = testing::start(shared.clone(), 16);
        let client = ProxyClient::new(&format!("http://{}/", ports.admin), SecretString::new(TOKEN.into()));

        assert_eq!(client.health().unwrap(), PROXY_VERSION);
        assert_eq!(client.list().unwrap(), vec![]);
        let a = registration("kiln-station-a", "172.20.0.5");
        let b = registration("kiln-gate-b", "172.20.0.6");
        client.register(&a).unwrap();
        client.register(&b).unwrap();
        assert_eq!(client.list().unwrap(), vec![b.clone(), a.clone()]);

        client.set_state("kiln-station-a", State::Registries, &["registry.example.test".into()]).unwrap();
        assert_eq!(shared.registry.by_address("172.20.0.5".parse().unwrap()).unwrap().registries, ["registry.example.test"]);
        client.set_state("kiln-station-a", State::Provider, &[]).unwrap();
        assert_eq!(shared.registry.by_address("172.20.0.5".parse().unwrap()).unwrap().state, State::Provider);
        let err = client.set_state("kiln-nobody", State::None, &[]).unwrap_err();
        assert!(err.contains("404") && err.contains("no such container"), "{err}");

        client.unregister("kiln-gate-b").unwrap();
        client.unregister("kiln-gate-b").unwrap();
        let listed = client.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, State::Provider);

        assert!(client.unregister("../health").is_err());
        assert!(client.register(&registration("bad/name", "172.20.0.7")).is_err());
    }

    #[test]
    fn a_work_items_tokens_are_read_through_the_admin_api() {
        use kiln_core::sandbox::Caller;
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        shared.usage.add(&Caller::gate("WI-12", "red"), "kiln-gate-a", 1, 300, 0);
        shared.usage.add(&Caller::gate("WI-12", "green"), "kiln-gate-b", 1, 400, 0);
        let (ports, _) = testing::start(shared, 16);
        let client = ProxyClient::new(&format!("http://{}", ports.admin), SecretString::new(TOKEN.into()));
        assert_eq!(client.work_item_tokens("WI-12"), Ok(700));
        assert_eq!(client.work_item_tokens("WI-404"), Ok(0));
        assert!(client.work_item_tokens("../health").is_err(), "a name that is no name is not asked");
        let wrong = ProxyClient::new(&format!("http://{}", ports.admin), SecretString::new("made-up-wrong-token-9876543210".into()));
        assert!(wrong.work_item_tokens("WI-12").unwrap_err().contains("401"));
    }

    #[test]
    fn errors_never_hold_the_token() {
        let (shared, _dir) = testing::shared("127.0.0.0/8");
        let (ports, _) = testing::start(shared, 16);
        let wrong = "made-up-wrong-token-9876543210";
        let client = ProxyClient::new(&format!("http://{}", ports.admin), SecretString::new(wrong.into()));
        let err = client.list().unwrap_err();
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains(wrong) && !err.contains(TOKEN), "{err}");
        // A wrong token still reads the health: it needs none.
        assert_eq!(client.health().unwrap(), PROXY_VERSION);

        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let err = ProxyClient::new(&format!("http://{closed}"), SecretString::new(TOKEN.into())).list().unwrap_err();
        assert!(err.contains("unreachable") && !err.contains(TOKEN), "{err}");

        // A stranger on the port that echoes the request back gets no token into the error.
        let echo = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = echo.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = echo.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let seen = String::from_utf8_lossy(&buf[..n]).replace("\r\n", " | ");
            write!(s, "HTTP/1.1 500 Oops\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{seen}", seen.len()).unwrap();
        });
        let err = ProxyClient::new(&format!("http://{addr}"), SecretString::new(TOKEN.into())).list().unwrap_err();
        server.join().unwrap();
        assert!(err.contains("500") && err.contains("<redacted>"), "{err}");
        assert!(!err.contains(TOKEN), "{err}");
    }
}
