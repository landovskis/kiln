//! What the live tests of the sandboxes' network share: a real proxy with the default policy, OPA, and a real Postgres, all
//! throwaway. Test-only.

use std::time::{Duration, Instant};

use crate::proxy::PROXY_VERSION;
use crate::proxy::client::ProxyClient;
use crate::sandbox::Process;
use crate::sandbox::db::{Db, DbLimits};
use crate::sandbox::docker_net::{POSTGRES_CONTAINER, PROXY_CONTAINER};
use crate::shared::source::SecretString;

const TOKEN: &str = "made-up-live-admin-token-0123456789";

/// The toolchain image the live tests run: `KILN_TEST_IMAGE`, or `[sandbox] image`'s default.
pub(crate) fn toolchain_image() -> String {
    std::env::var("KILN_TEST_IMAGE").unwrap_or_else(|_| "kiln-toolchain:2".to_string())
}

/// Runs `docker` on the host; the status, stdout and stderr.
pub(crate) fn host_docker(args: &[&str]) -> (i32, String, String) {
    let out = std::process::Command::new("docker").args(args).stdin(std::process::Stdio::null()).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).trim().to_string())
}

pub(crate) fn must(args: &[&str]) -> String {
    let (status, stdout, stderr) = host_docker(args);
    assert_eq!(status, 0, "docker {args:?}: {stderr}");
    stdout
}

/// Everything a live test starts, removed however it ends.
pub(crate) struct LiveRig {
    egress: String,
    opa: String,
    volume: String,
    admin: String,
    /// The test's own sandboxes and networks, which go too.
    sandboxes: Vec<String>,
    networks: Vec<String>,
}

impl Drop for LiveRig {
    fn drop(&mut self) {
        for container in self.sandboxes.iter().map(String::as_str).chain([PROXY_CONTAINER, POSTGRES_CONTAINER, &self.opa]) {
            host_docker(&["rm", "--force", "--volumes", container]);
        }
        for network in self.networks.iter().chain([&self.egress]) {
            host_docker(&["network", "rm", network]);
        }
        host_docker(&["volume", "rm", &self.volume]);
    }
}

impl LiveRig {
    /// Starts it, and waits until the proxy answers. Fails, touching nothing, if this machine has a `kiln-proxy` or a
    /// `kiln-postgres` already. The proxy's image is `KILN_LIVE_PROXY_IMAGE`, or `kiln-proxy:<this commit>`.
    pub(crate) fn start(sandboxes: &[String], networks: &[String]) -> LiveRig {
        for infra in [PROXY_CONTAINER, POSTGRES_CONTAINER] {
            assert_ne!(host_docker(&["inspect", infra]).0, 0, "a container named {infra} exists already; this test would replace it");
        }
        let image = std::env::var("KILN_LIVE_PROXY_IMAGE").unwrap_or_else(|_| format!("kiln-proxy:{PROXY_VERSION}"));
        let toolchain = toolchain_image();
        let pid = std::process::id();
        let mut rig = LiveRig {
            egress: format!("live-egress-{pid}"),
            opa: format!("live-opa-{pid}"),
            volume: format!("live-proxy-{pid}"),
            admin: String::new(),
            sandboxes: sandboxes.to_vec(),
            networks: networks.to_vec(),
        };
        must(&["network", "create", &rig.egress]);
        let subnet = must(&["network", "inspect", "--format", "{{(index .IPAM.Config 0).Subnet}}", &rig.egress]);
        let policy = format!("{}:/policy:ro", concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy"));
        let opa = ["openpolicyagent/opa:1.23.3", "run", "--server", "--addr", ":8181", "/policy"];
        must(&[&["run", "-d", "--name", &rig.opa, "--network", &rig.egress, "-v", &policy][..], &opa].concat());
        // Kiln reaches it with `docker exec` as its own superuser, so nothing uses this password.
        let password = ["--env", "POSTGRES_PASSWORD=made-up-admin-password", "postgres:18.7"];
        must(&[&["run", "-d", "--name", POSTGRES_CONTAINER, "--network", &rig.egress][..], &password].concat());
        // The proxy's secrets, 0600 and its own, in a volume.
        let secrets =
            format!("printf %s made-up-provider-key > /s/key && printf %s {TOKEN} > /s/token && chown -R 10001:10001 /s && chmod 600 /s/key /s/token");
        let volume = format!("{}:/s", rig.volume);
        must(&["run", "--rm", "--user", "0", "-v", &volume, &toolchain, "sh", "-c", &secrets]);
        let opa_url = format!("http://{}:8181", rig.opa);
        let container = ["run", "-d", "--name", PROXY_CONTAINER, "--network", &rig.egress, "-p", "127.0.0.1::3130", "-v", &volume, &image];
        let proxy = ["proxy", "--key-file", "/s/key", "--admin-token-file", "/s/token", "--opa", &opa_url, "--usage-file", "/s/usage.json"];
        must(&[&container[..], &proxy, &["--admin-from", &subnet]].concat());
        let port = must(&["port", PROXY_CONTAINER, "3130"]);
        rig.admin = format!("http://{}", port.lines().next().unwrap());
        let started = Instant::now();
        while let Err(e) = rig.client().list() {
            assert!(started.elapsed() < Duration::from_secs(30), "the proxy did not come up: {e:?} {:?}", host_docker(&["logs", PROXY_CONTAINER]));
            std::thread::sleep(Duration::from_millis(250));
        }
        // Ready once it answers over TCP: the server the image starts to initialise listens on its socket only.
        while host_docker(&["exec", POSTGRES_CONTAINER, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]).0 != 0 {
            assert!(started.elapsed() < Duration::from_secs(90), "Postgres did not come up: {:?}", host_docker(&["logs", POSTGRES_CONTAINER]));
            std::thread::sleep(Duration::from_millis(250));
        }
        rig
    }

    /// The administrator of this rig's Postgres.
    pub(crate) fn db(&self) -> Db<Process> {
        Db::new(Process, SecretString::new("made-up-live-db-secret".into()), DbLimits::new(5, 60).unwrap())
    }

    pub(crate) fn client(&self) -> ProxyClient {
        ProxyClient::new(&self.admin, SecretString::new(TOKEN.into()))
    }
}
