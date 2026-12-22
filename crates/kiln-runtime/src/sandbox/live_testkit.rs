//! What the live tests of the sandboxes share: the proxy, OPA and Postgres as `infra::ensure` runs them, with the
//! repository's policy, all throwaway; and, for the tests that need a provider, a stub in its place. Test-only.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::proxy::PROXY_VERSION;
use crate::proxy::client::ProxyClient;
use crate::sandbox::Process;
use crate::sandbox::db::Db;
use crate::sandbox::docker::Docker;
use crate::sandbox::docker_net::{DockerNetworks, POSTGRES_CONTAINER, PROXY_CONTAINER};
use crate::sandbox::infra::{LiveInfra, proxy_client};
use crate::sandbox::runner_testkit::sandbox_settings;

/// The rigs of one test process take turns: there is one `kiln-proxy` on a Docker host.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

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

/// `git` in `repo` on the host, with a made-up identity; its stdout.
pub(crate) fn host_git(repo: &Path, args: &[&str]) -> String {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.test"];
    let out = std::process::Command::new("git").arg("-C").arg(repo).args(identity).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Everything a live test starts, removed however it ends.
pub(crate) struct LiveRig {
    /// The secret files, Kiln's state and the stub's files.
    dir: tempfile::TempDir,
    live: LiveInfra,
    /// The stub's container and the proxy image that trusts it.
    stub: Option<(String, String)>,
    /// The test's own sandboxes, networks and work items, which go too.
    sandboxes: Vec<String>,
    networks: Vec<String>,
    work_items: RefCell<Vec<String>>,
    _turn: MutexGuard<'static, ()>,
}

impl Drop for LiveRig {
    fn drop(&mut self) {
        let listed = |args: &[&str]| host_docker(args).1.lines().map(String::from).collect::<Vec<_>>();
        let (mut containers, mut networks) = (self.sandboxes.clone(), self.networks.clone());
        for item in self.work_items.borrow().iter() {
            let label = format!("label=kiln.work_item={item}");
            containers.extend(listed(&["ps", "--all", "--filter", &label, "--format", "{{.Names}}"]));
            networks.extend(listed(&["network", "ls", "--filter", &label, "--format", "{{.Name}}"]));
        }
        containers.extend(self.stub.iter().map(|(container, _)| container.clone()));
        containers.extend(self.live.containers().map(String::from));
        for container in &containers {
            host_docker(&["rm", "--force", "--volumes", container]);
        }
        networks.extend(self.live.networks().map(String::from));
        for network in &networks {
            host_docker(&["network", "rm", network]);
        }
        host_docker(&["volume", "rm", self.live.volume()]);
        if let Some((_, image)) = &self.stub {
            host_docker(&["image", "rm", image]);
        }
    }
}

impl LiveRig {
    /// Starts the infrastructure with `ensure`. Fails, touching nothing, if this machine has a `kiln-proxy`, a
    /// `kiln-postgres` or a sandbox of Kiln's already. The proxy's image is `KILN_LIVE_PROXY_IMAGE`, or
    /// `kiln-proxy:<this commit>`; its tag is the version it must report. The named sandboxes and networks are removed
    /// with the rig.
    pub(crate) fn start(sandboxes: &[String], networks: &[String]) -> LiveRig {
        LiveRig::new(sandboxes, networks, false)
    }

    /// The same, with a stub in the provider's place (`live_stub.py`): on the proxy's egress network it answers to the
    /// provider's name, with a certificate of a throwaway authority. The proxy runs from an image that adds only that
    /// authority (`SSL_CERT_FILE`), which no setting of Kiln's can do.
    pub(crate) fn start_with_stub() -> LiveRig {
        LiveRig::new(&[], &[], true)
    }

    fn new(sandboxes: &[String], networks: &[String], stub: bool) -> LiveRig {
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        for infra in [PROXY_CONTAINER, POSTGRES_CONTAINER] {
            assert_ne!(host_docker(&["inspect", infra]).0, 0, "a container named {infra} exists already; this test would replace it");
        }
        assert_eq!(must(&["ps", "--all", "--filter", "label=kiln.role", "--format", "{{.Names}}"]), "", "Kiln has sandboxes on this machine");
        let prefix = format!("kiln-live-{}", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = sandbox_settings(dir.path());
        cfg.image = toolchain_image();
        cfg.policy_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy"));
        cfg.admin_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        for (file, secret) in [(&cfg.admin_token_file, "made-up-live-admin-token-0123456789"), (&cfg.db_secret_file, "made-up-live-db-secret-0123456789")] {
            std::fs::write(file, secret).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let base = std::env::var("KILN_LIVE_PROXY_IMAGE").unwrap_or_else(|_| format!("kiln-proxy:{PROXY_VERSION}"));
        let version = base.rsplit_once(':').expect("the proxy image has a tag").1.to_string();
        let stub = stub.then(|| (format!("{prefix}-stub"), format!("{prefix}-proxy:stub")));
        let image = stub.as_ref().map_or(base.clone(), |(_, image)| image.clone());
        let rig = LiveRig {
            live: LiveInfra::new(&prefix, cfg, image, version),
            dir,
            stub,
            sandboxes: sandboxes.to_vec(),
            networks: networks.to_vec(),
            work_items: RefCell::default(),
            _turn: turn,
        };
        if let Some((_, image)) = &rig.stub {
            rig.build_trusting_image(&base, image);
        }
        rig.live.ensure().unwrap();
        if let Some((container, _)) = &rig.stub {
            rig.start_stub(container);
        }
        rig
    }

    fn stub_dir(&self) -> PathBuf {
        self.dir.path().join("stub")
    }

    /// `docker run` options of a container that works in the stub's folder as this user.
    fn in_stub_dir(&self) -> [String; 4] {
        // SAFETY: getuid and getgid cannot fail and touch no memory.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        ["--user".into(), format!("{uid}:{gid}"), "-v".into(), format!("{}:/stub", self.stub_dir().display())]
    }

    /// A throwaway authority, a certificate of it for the provider's name, and the proxy's image with the authority added.
    fn build_trusting_image(&self, base: &str, image: &str) {
        let dir = self.stub_dir();
        std::fs::create_dir(&dir).unwrap();
        let options = self.in_stub_dir();
        let script = "set -e; cd /stub
            key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out \"$1\"; }
            key ca.key; key leaf.key
            openssl req -x509 -new -key ca.key -days 2 -subj '/CN=made-up root' -out ca.pem
            printf 'subjectAltName=DNS:api.anthropic.com\\nbasicConstraints=CA:FALSE\\n' > leaf.ext
            openssl req -new -key leaf.key -subj '/CN=stub' | openssl x509 -req -CA ca.pem -CAkey ca.key -days 2 -extfile leaf.ext -out leaf.pem";
        let toolchain = toolchain_image();
        let mut args = vec!["run", "--rm", "--network", "none"];
        args.extend(options.iter().map(String::as_str));
        args.extend([toolchain.as_str(), "sh", "-c", script]);
        must(&args);
        let context = self.dir.path().join("image");
        std::fs::create_dir(&context).unwrap();
        std::fs::copy(dir.join("ca.pem"), context.join("ca.pem")).unwrap();
        std::fs::set_permissions(context.join("ca.pem"), std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(context.join("Dockerfile"), format!("FROM {base}\nCOPY ca.pem /ca.pem\nENV SSL_CERT_FILE=/ca.pem\n")).unwrap();
        must(&["build", "--quiet", "--tag", image, context.to_str().unwrap()]);
    }

    fn start_stub(&self, container: &str) {
        std::fs::write(self.stub_dir().join("stub.py"), include_str!("live_stub.py")).unwrap();
        self.script_stub(&serde_json::json!([]));
        let (options, toolchain) = (self.in_stub_dir(), toolchain_image());
        let mut args = vec!["run", "--detach", "--name", container, "--network", self.live.networks()[0], "--network-alias", "api.anthropic.com"];
        args.extend(options.iter().map(String::as_str));
        args.extend([toolchain.as_str(), "python3", "/stub/stub.py"]);
        must(&args);
        let started = Instant::now();
        while !self.stub_dir().join("ready").exists() {
            assert!(started.elapsed() < Duration::from_secs(30), "the stub did not come up: {:?}", host_docker(&["logs", container]));
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// What the stub answers a station's Claude with, turn by turn: each a list of content blocks (see `live_stub.py`).
    pub(crate) fn script_stub(&self, turns: &serde_json::Value) {
        std::fs::write(self.stub_dir().join("turns.json"), turns.to_string()).unwrap();
    }

    /// Every request the stub was sent, in order: `method`, `path`, `headers` (names in lower case) and `body`.
    pub(crate) fn stub_requests(&self) -> Vec<serde_json::Value> {
        let log = std::fs::read_to_string(self.stub_dir().join("requests.jsonl")).unwrap_or_default();
        log.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// The stub's address on the egress network.
    pub(crate) fn stub_address(&self) -> String {
        let (container, _) = self.stub.as_ref().expect("a rig with a stub");
        must(&["inspect", "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", container])
    }

    /// The containers and networks of `work_item` (their label) are removed with the rig.
    pub(crate) fn track(&self, work_item: &str) {
        self.work_items.borrow_mut().push(work_item.to_string());
    }

    /// `ensure`'s infrastructure: its settings, its names, and `ensure` itself to run again.
    pub(crate) fn infra(&self) -> &LiveInfra {
        &self.live
    }

    /// The sandboxes as `sandbox::backend` makes them, on this rig.
    pub(crate) fn docker(&self) -> Docker<Process> {
        Docker::new(Process, Box::new(DockerNetworks::new(Process, self.client())), toolchain_image()).with_db(self.db())
    }

    /// The administrator of this rig's Postgres.
    pub(crate) fn db(&self) -> Db<Process> {
        Db::from_config(Process, &self.live.cfg).unwrap()
    }

    pub(crate) fn client(&self) -> ProxyClient {
        proxy_client(&self.live.cfg).unwrap()
    }
}
