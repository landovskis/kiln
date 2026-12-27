//! The live proof of the Docker sandboxes: what a container can and cannot reach, that the provider's key never enters one,
//! that work items are kept apart, what a restart of the proxy keeps, and one whole gate job and one whole station run. All
//! of it goes through the code Kiln runs (`infra::ensure`, `Docker`, `DockerNetworks`, `Db`, `run_job`, `run_station`) with the
//! real proxy, OPA with the repository's policy, and Postgres; only the provider is a stub (`live_testkit`).
//!
//! Needs Docker, the toolchain image (`KILN_TEST_IMAGE`, default `kiln-toolchain:2`), the proxy's image
//! (`KILN_LIVE_PROXY_IMAGE`, default `kiln-proxy:<this commit>`, from `sandbox/build-proxy-image.sh`) and the registries. No
//! `kiln-proxy`, `kiln-postgres` or sandbox may exist on the machine: stop the daemon and remove them first. These tests:
//! `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::live_docker --ignored --nocapture --test-threads 1`; every live
//! test of the crate: `cargo test -p kiln-runtime -- --ignored --test-threads 1`. All they make is removed at the end.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::implement::code_answers::IMPLEMENT_SCHEMA;
use kiln_core::facts::IssueKey;
use kiln_core::provider::{Outcome, Station};
use serde_json::json;

use crate::config::{GateSandboxConfig, RunnerConfig};
use crate::gates::sandbox::{CLONE, GateSandboxJob, MAIN_MOUNT, fetch_dependencies, fetch_env, run_job};
use crate::proxy::registry::State;
use crate::sandbox::db::database_name;
use crate::sandbox::docker::Docker;
use crate::sandbox::docker_net::{DockerNetworks, POSTGRES_CONTAINER, PROXY_CONTAINER, network_name};
use crate::sandbox::infra::reregister;
use crate::sandbox::live_testkit::{LiveRig, host_docker, host_git, must, toolchain_image};
use crate::sandbox::runner::{StationJob, remove_stale, run_station, setup_commands};
use crate::sandbox::runner_provision::{Provisioning, Role};
use crate::sandbox::runner_testkit::{API_KEY, cfg, job, new_store};
use crate::sandbox::stale::DockerStale;
use crate::sandbox::{Caller, ExecOutput, ExecUser, Network, Process, Sandbox, SandboxSpec};

/// The restricted user of the runner's settings.
const UID: u32 = 2001;
/// `sandbox/policy/data.json`'s registries.
const REGISTRIES: [&str; 5] = ["index.crates.io", "static.crates.io", "registry.npmjs.org", "github.com", "gitlab.com"];
const TUNNEL: &str = "http://kiln-proxy:3128";
/// A Messages request as Claude sends it, with the placeholder for a key.
const ASK: &str = r#"curl -sS --max-time 20 -w '\n%{http_code}' -H 'x-api-key: kiln-proxy' -H 'anthropic-version: 2023-06-01' -H 'content-type: application/json' -d '{"model":"made-up","max_tokens":9,"messages":[{"role":"user","content":"hello"}]}' http://kiln-proxy:3129/v1/messages"#;

fn registries() -> Network {
    Network::Registries(REGISTRIES.map(String::from).to_vec())
}

#[test]
#[ignore = "live: see the module's text"]
fn the_implementer_downloads_from_the_two_crate_hosts_and_nowhere_else() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let name = live.sandbox("crates", &live.work_item(1), registries(), true);
    live.docker.set_network(&name, &Network::ProviderAndCrates).unwrap();
    for host in ["index.crates.io", "static.crates.io"] {
        let answer = live.tunnel(&name, host);
        assert!(answer.starts_with("200 ") && answer != "200 000", "{host}: {answer}");
    }
    for host in ["crates.io", "registry.npmjs.org", "github.com", "gitlab.com"] {
        assert_eq!(live.tunnel(&name, host), "403 000", "{host}");
    }
}

/// A rig, and the sandboxes a test makes on it from a small repository.
struct Live {
    rig: LiveRig,
    docker: Docker<Process>,
    dir: tempfile::TempDir,
}

impl Live {
    fn on(rig: LiveRig) -> Live {
        let dir = tempfile::tempdir().unwrap();
        let live = Live { docker: rig.docker(), rig, dir };
        live.repository("repo", &[("a.txt", "one\n")]);
        live
    }

    /// A repository of one commit with these files.
    fn repository(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = self.dir.path().join(name);
        for (file, text) in files {
            let path = repo.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        host_git(&repo, &["init", "-q"]);
        host_git(&repo, &["add", "."]);
        host_git(&repo, &["commit", "-q", "-m", "one"]);
        repo
    }

    /// A work item of this process, removed with the rig.
    fn work_item(&self, number: u32) -> String {
        let item = format!("WI-LIVE-{number}-{}", std::process::id());
        self.rig.track(&item);
        item
    }

    /// A station's sandbox for `work_item`; its name.
    fn sandbox(&self, label: &str, work_item: &str, network: Network, database: bool) -> String {
        let name = format!("live-{label}-{}", std::process::id());
        let spec = SandboxSpec {
            name: name.clone(),
            source_repo: self.dir.path().join("repo"),
            cpus: 2,
            memory: "2g".into(),
            network,
            read_only_mounts: vec![],
            image: None,
            caller: Caller::station(Some(work_item), "implement"),
            database,
        };
        self.docker.create(&spec).unwrap();
        name
    }

    fn sh_with(&self, name: &str, env: &[(String, String)], script: &str) -> ExecOutput {
        let argv = ["sh", "-c", script].map(String::from);
        self.docker.exec(name, ExecUser::Uid(UID), env, Some("/tmp"), &argv, Duration::from_secs(300)).unwrap()
    }

    /// A script as the restricted user.
    fn sh(&self, name: &str, script: &str) -> ExecOutput {
        self.sh_with(name, &[], script)
    }

    /// A script that must succeed; its trimmed stdout.
    fn said(&self, name: &str, script: &str) -> String {
        let out = self.sh(name, script);
        assert_eq!(out.status, 0, "{name}: {script}: {}{}", out.stdout, out.stderr);
        out.stdout.trim().to_string()
    }

    /// A Python script (which may hold no `'`) that must succeed; its trimmed stdout.
    fn python(&self, name: &str, script: &str) -> String {
        self.said(name, &format!("python3 -c '{script}'"))
    }

    /// `psql` with the sandbox's own `DATABASE_URL`.
    fn psql(&self, name: &str, sql: &str) -> ExecOutput {
        let env = [("DATABASE_URL".to_string(), self.docker.database_url(name).unwrap())];
        self.sh_with(name, &env, &format!("psql \"$DATABASE_URL\" -X -At -v ON_ERROR_STOP=1 -c \"{sql}\""))
    }

    /// What the proxy's tunnel answers a CONNECT to `host`, and the host's own answer: `200 404`, `403 000`.
    fn tunnel(&self, name: &str, host: &str) -> String {
        self.sh(name, &format!("curl -sS -o /dev/null --max-time 20 -w '%{{http_connect}} %{{http_code}}' -x {TUNNEL} https://{host}/")).stdout
    }

    /// The state the proxy has `name` in.
    fn state(&self, name: &str) -> Option<State> {
        self.rig.client().list().unwrap().into_iter().find(|r| r.container == name).map(|r| r.state)
    }

    fn address(&self, container: &str, network: &str) -> String {
        must(&["inspect", "--format", &format!("{{{{(index .NetworkSettings.Networks \"{network}\").IPAddress}}}}"), container])
    }
}

/// The network `Docker::create` puts a work item's sandboxes on.
fn network_of(work_item: &str) -> String {
    network_name(&Caller::station(Some(work_item), "implement"), "unused").unwrap()
}

fn databases() -> String {
    must(&["exec", "-u", "postgres", POSTGRES_CONTAINER, "psql", "-X", "-At", "-c", "SELECT datname FROM pg_database"])
}

#[test]
#[ignore = "live: see the module's text"]
fn registries_state_reaches_an_allowed_registry_and_not_an_unlisted_host() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let name = live.sandbox("reg", &live.work_item(1), registries(), false);
    for host in REGISTRIES {
        let answer = live.tunnel(&name, host);
        assert!(answer.starts_with("200 ") && answer != "200 000", "{host}: {answer}");
    }
    for host in ["example.com", "api.anthropic.com", "registry.npmjs.org.example.com", "1.1.1.1"] {
        assert_eq!(live.tunnel(&name, host), "403 000", "{host}");
    }
    assert_eq!(live.tunnel(&name, "index.crates.io:80"), "403 000", "only port 443");
    // Nor without the proxy.
    assert_ne!(live.sh(&name, "curl -sS --max-time 5 --noproxy '*' https://1.1.1.1/").status, 0);
    // The provider is another state's.
    let ask = live.said(&name, ASK);
    assert!(ask.contains("may not reach the provider now") && ask.ends_with("403"), "{ask}");
}

#[test]
#[ignore = "live: see the module's text"]
fn none_state_reaches_nothing_through_the_proxy_nor_the_gateway() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let item = live.work_item(1);
    // With a database it stays on its network, without one it is taken off it.
    let (with_db, plain) = (live.sandbox("db", &item, registries(), true), live.sandbox("plain", &item, registries(), false));
    let network = network_of(&item);

    // A service on every address of the Docker host (its VM's, on Docker Desktop), and a container of an ordinary internal
    // network that reaches it at the gateway: what the sandboxes must not.
    let pid = std::process::id();
    let (service, control) = (format!("live-service-{pid}"), format!("live-control-{pid}"));
    let (free, first_in, second_in) = (format!("live-free-{pid}"), format!("live-first-{pid}"), format!("live-second-{pid}"));
    struct Gone(Vec<String>, Vec<String>);
    impl Drop for Gone {
        fn drop(&mut self) {
            self.0.iter().for_each(|c| _ = host_docker(&["rm", "--force", c]));
            self.1.iter().for_each(|n| _ = host_docker(&["network", "rm", n]));
        }
    }
    let _gone = Gone(vec![service.clone(), control.clone(), first_in.clone(), second_in.clone()], vec![control.clone(), free.clone()]);
    let image = toolchain_image();
    let serve = "import http.server as h; s = h.HTTPServer((\"0.0.0.0\", 0), h.SimpleHTTPRequestHandler); print(s.server_port, flush=True); s.serve_forever()";
    must(&["run", "--detach", "--name", &service, "--network", "host", &image, "python3", "-c", serve]);
    let started = std::time::Instant::now();
    let port = loop {
        let port = host_docker(&["logs", &service]).1;
        if !port.is_empty() {
            break port;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "the service did not come up");
        std::thread::sleep(Duration::from_millis(100));
    };
    must(&["network", "create", "--internal", "--ipv6=false", &control]);
    must(&["run", "--detach", "--name", &control, "--network", &control, &image, "sleep", "600"]);
    let gateway = must(&["network", "inspect", "--format", "{{(index .IPAM.Config 0).Gateway}}", &control]);
    let reach = |host: &str| format!("curl -sS -o /dev/null --max-time 3 --noproxy '*' http://{host}:{port}/");
    must(&["exec", &control, "sh", "-c", &reach(&gateway)]);
    // Kiln's own proof sees the host there (on a port that refuses, too: it asks for port 80), and not on the sandboxes'
    // network. An engine that ignores the option that makes the difference would give them the first network's kind.
    let proof = DockerNetworks::new(Process, live.rig.client());
    let seen = proof.bridge_answer(&control, &control).unwrap();
    assert!(seen.is_some(), "the proof does not see the Docker host at {gateway}");
    assert_eq!(proof.bridge_answer(&with_db, &network).unwrap(), None);
    // There a container (the proxy) has the first address. Without one, nobody answers at it, and the proof takes that too.
    must(&["network", "create", "--internal", "--ipv6=false", "--opt", "com.docker.network.bridge.gateway_mode_ipv4=isolated", &free]);
    for container in [&first_in, &second_in] {
        must(&["run", "--detach", "--name", container, "--network", &free, &image, "sleep", "600"]);
    }
    must(&["rm", "--force", &first_in]);
    let held = must(&["network", "inspect", "--format", "{{(index .IPAM.Config 0).Subnet}} {{range .Containers}}{{.IPv4Address}}{{end}}", &free]);
    assert!(!held.contains(".0.1/"), "the first address is free: {held}");
    assert_eq!(proof.bridge_answer(&second_in, &free).unwrap(), None);

    // The first address of the sandboxes' own network (its gateway, if it had one), the default bridge's, Docker Desktop's
    // names for the host, and the addresses it gives them.
    let subnet = must(&["network", "inspect", "--format", "{{(index .IPAM.Config 0).Subnet}}", &network]);
    let first = format!("{}.1", subnet.rsplit_once('.').unwrap().0);
    let hosts = [first.as_str(), &gateway, "172.17.0.1", "host.docker.internal", "gateway.docker.internal", "192.168.65.254", "192.168.65.1"];
    for (name, state) in [&with_db, &plain].into_iter().flat_map(|n| [(n, registries()), (n, Network::None)]) {
        live.docker.set_network(name, &state).unwrap();
        for host in hosts {
            assert_ne!(live.sh(name, &reach(host)).status, 0, "{name} reaches the Docker host at {host} in {state:?}");
        }
    }

    assert_eq!((live.state(&with_db), live.state(&plain)), (Some(State::None), Some(State::None)));
    for host in REGISTRIES.iter().chain(&["example.com", "api.anthropic.com"]) {
        assert_eq!(live.tunnel(&with_db, host), "403 000", "{host}");
    }
    let ask = live.said(&with_db, ASK);
    assert!(ask.ends_with("403"), "{ask}");
    // Off its network, a container has its loopback only: not even the proxy.
    assert_eq!(live.python(&plain, "import socket; print(*[name for _, name in socket.if_nameindex() if name.startswith(\"eth\")])"), "");
    assert_eq!(live.said(&plain, "tail -n +2 /proc/net/route"), "", "no route");
    assert_ne!(live.sh(&plain, ASK).status, 0);
    // The database is still there for the one that has it.
    assert_eq!(live.psql(&with_db, "SELECT 40 + 2").stdout.trim(), "42");
}

#[test]
#[ignore = "live: see the module's text"]
fn no_container_resolves_an_outside_name() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let item = live.work_item(1);
    let opa = live.rig.infra().containers()[1].to_string();
    let resolves = |name: &str, host: &str| live.sh(name, &format!("getent ahosts {host}")).status == 0;
    for database in [false, true] {
        let name = live.sandbox(&format!("dns-{database}"), &item, registries(), database);
        for state in [registries(), Network::Provider, Network::None] {
            live.docker.set_network(&name, &state).unwrap();
            // Off the network (None, without a database) not even the proxy's name is known.
            assert_eq!(resolves(&name, PROXY_CONTAINER), database || state != Network::None, "{state:?}");
            for host in ["example.com", "registry.npmjs.org", "api.anthropic.com", "host.docker.internal", &opa] {
                assert!(!resolves(&name, host), "{host} resolves in {state:?}");
            }
            // Nor by asking a resolver outside itself.
            let ask = "import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(3)
try:
    s.sendto(bytes.fromhex(\"000101000001000000000000076578616d706c6503636f6d0000010001\"), (\"1.1.1.1\", 53)); s.recv(512); print(\"answered\")
except OSError: print(\"nothing\")";
            assert_eq!(live.python(&name, ask), "nothing", "{state:?}");
        }
    }
}

#[test]
#[ignore = "live: see the module's text"]
fn no_container_has_an_ipv6_route() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let name = live.sandbox("v6", &live.work_item(1), registries(), true);
    for state in [registries(), Network::Provider, Network::None] {
        live.docker.set_network(&name, &state).unwrap();
        // Each line of both files ends with its interface.
        assert_eq!(live.said(&name, "cat /proc/net/if_inet6 /proc/net/ipv6_route | awk '$NF != \"lo\"'"), "", "{state:?}");
        assert_ne!(live.sh(&name, "curl -sS --max-time 5 --noproxy '*' 'https://[2606:4700:4700::1111]/'").status, 0, "{state:?}");
    }
    for container in live.rig.infra().containers().into_iter().chain([name.as_str()]) {
        let addresses = must(&["inspect", "--format", "{{range .NetworkSettings.Networks}}{{json .GlobalIPv6Address}}{{json .IPv6Gateway}}{{end}}", container]);
        assert!(!addresses.is_empty() && addresses.replace("\"\"", "").is_empty(), "{container} has an IPv6 address or gateway: {addresses}");
    }
}

#[test]
#[ignore = "live: see the module's text"]
fn provider_state_reaches_the_stub_only_through_the_proxy_and_never_sees_the_key() {
    let live = Live::on(LiveRig::start_with_stub());
    let name = live.sandbox("prov", &live.work_item(1), Network::Provider, false);
    let answer = live.said(&name, ASK);
    assert!(answer.contains("msg_stub") && answer.ends_with("200"), "{answer}");
    let requests = live.rig.stub_requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!((&requests[0]["method"], &requests[0]["path"]), (&json!("POST"), &json!("/v1/messages")));
    assert_eq!(requests[0]["headers"]["x-api-key"], json!(API_KEY), "the proxy adds the key");

    // Not without the proxy, by name or by address; not in another path; not a registry.
    for host in ["api.anthropic.com", &live.rig.stub_address()] {
        assert_ne!(live.sh(&name, &format!("curl -ksS --max-time 5 --noproxy '*' https://{host}/v1/messages")).status, 0, "{host}");
    }
    assert!(live.said(&name, "curl -sS -w '\\n%{http_code}' http://kiln-proxy:3129/v1/models").ends_with("403"));
    assert_eq!(live.tunnel(&name, "registry.npmjs.org"), "403 000");
    assert_eq!(live.tunnel(&name, "api.anthropic.com"), "403 000");
    assert_eq!(live.rig.stub_requests().len(), 1, "none of these reached the provider");

    // The admin API refuses a sandbox, with the right token too.
    let token = std::fs::read_to_string(&live.rig.infra().cfg.admin_token_file).unwrap();
    let admin = live.said(&name, &format!("curl -sS -w '\\n%{{http_code}}' -H 'authorization: Bearer {token}' http://kiln-proxy:3130/containers"));
    assert!(admin.contains("not served to this address") && admin.ends_with("403"), "{admin}");
    let [proxy, opa, postgres] = live.rig.infra().containers();
    assert_eq!((must(&["port", opa]), must(&["port", postgres])), (String::new(), String::new()), "OPA and Postgres publish nothing");
    assert_eq!(must(&["port", proxy]), format!("3130/tcp -> 127.0.0.1:{}", live.rig.infra().cfg.admin_port));

    // The key is nowhere in the container. The search is given it in two halves, and must find what it plants itself: the
    // file of patterns, and one process with the key in its environment. Once as each user: the container's root has no
    // SYS_PTRACE, so it cannot read the environment of the restricted user's processes.
    let (a, b) = API_KEY.split_at(API_KEY.len() / 2);
    let search = format!(
        "umask 077; printf '%s%s' {a} {b} > /tmp/pattern
         PLANTED=$(cat /tmp/pattern) sleep 60 & planted=$!; sleep 1
         echo \"environ $(grep -lF -f /tmp/pattern /proc/[0-9]*/environ 2>/dev/null | tr '\\n' ' ')\"
         echo \"planted /proc/$planted/environ \"
         echo \"cmdline $(grep -lF -f /tmp/pattern /proc/[0-9]*/cmdline 2>/dev/null)\"
         env | grep -F -f /tmp/pattern
         grep -rlF -f /tmp/pattern --exclude-dir=proc --exclude-dir=sys / 2>/dev/null
         kill $planted; rm /tmp/pattern"
    );
    let argv = ["sh", "-c", &search].map(String::from);
    for user in [ExecUser::Root, ExecUser::Uid(UID)] {
        let found = live.docker.exec(&name, user, &[], None, &argv, Duration::from_secs(600)).unwrap().stdout;
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(lines.len(), 4, "{user:?}: {found}");
        assert_eq!(lines[0].strip_prefix("environ "), lines[1].strip_prefix("planted "), "{user:?}: {found}");
        assert_eq!((lines[2], lines[3]), ("cmdline ", "/tmp/pattern"), "{user:?}: {found}");
    }
    assert!(!must(&["inspect", &name]).contains(API_KEY));
    // Nor in the proxy's log or its container's settings.
    let (_, out, err) = host_docker(&["logs", PROXY_CONTAINER]);
    assert!(![out, err, must(&["inspect", PROXY_CONTAINER])].iter().any(|text| text.contains(API_KEY)));
}

#[test]
#[ignore = "live: see the module's text"]
fn one_work_item_cannot_connect_to_anothers_container() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let (ours, theirs) = (live.work_item(1), live.work_item(2));
    let server = live.sandbox("server", &ours, registries(), true);
    let sibling = live.sandbox("sibling", &ours, registries(), true);
    let other = live.sandbox("other", &theirs, registries(), true);
    live.said(&server, "(python3 -m http.server 9000 > /dev/null 2>&1 &); for i in 1 2 3 4 5 6 7 8 9; do curl -s -o /dev/null http://127.0.0.1:9000/ && exit; sleep 1; done; exit 1");
    let address = live.address(&server, &network_of(&ours));
    let get = |from: &str, host: &str| live.sh(from, &format!("curl -sS -o /dev/null --max-time 5 --noproxy '*' http://{host}:9000/")).status;
    // The same work item's sandboxes share a network: the server does answer.
    assert_eq!((get(&sibling, &server), get(&sibling, &address)), (0, 0));
    assert_ne!(get(&other, &server), 0, "by name");
    assert_ne!(get(&other, &address), 0, "by address");
    // The proxy and the database are on both networks, and forward to neither.
    assert_eq!(live.tunnel(&other, &format!("{address}:9000")), "403 000");
    assert_eq!(live.tunnel(&other, &server), "403 000");
}

#[test]
#[ignore = "live: see the module's text"]
fn two_work_items_roles_cannot_read_each_others_tables() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let ours = live.sandbox("ours", &live.work_item(1), Network::None, true);
    let theirs = live.sandbox("theirs", &live.work_item(2), Network::None, true);
    let ok = |name: &str, sql: &str| {
        let out = live.psql(name, sql);
        assert_eq!(out.status, 0, "{sql}: {}", out.stderr);
        out.stdout.trim().to_string()
    };
    // A database a test suite makes for itself (sqlx's) is not one Kiln closed to the others.
    let extra = format!("_sqlx_test_{}", std::process::id());
    ok(&ours, &format!("CREATE DATABASE {extra}"));
    let own = database_name(&ours).unwrap();
    // `psql` with a sandbox's own role and password, to a database by name.
    let to = |name: &str, database: &str, sql: &str| {
        let url = live.docker.database_url(name).unwrap();
        let env = [("URL".to_string(), format!("{}/{database}", url.rsplit_once('/').unwrap().0))];
        live.sh_with(name, &env, &format!("psql \"$URL\" -X -At -v ON_ERROR_STOP=1 -c \"{sql}\""))
    };
    for database in [&own, &extra] {
        let made = to(&ours, database, "CREATE TABLE secret (t text); INSERT INTO secret VALUES ('ours')");
        assert_eq!(made.status, 0, "{}", made.stderr);
        assert_eq!(to(&ours, database, "SELECT t FROM secret").stdout.trim(), "ours");
        for sql in ["SELECT t FROM secret", "INSERT INTO secret VALUES ('theirs')", "DROP TABLE secret"] {
            let out = to(&theirs, database, sql);
            println!("{database}: {sql}: {}", out.stderr.trim());
            assert!(out.status != 0 && out.stderr.contains("denied") | out.stderr.contains("must be owner"), "{database}: {sql}: {out:?}");
        }
    }
    assert_ne!(live.psql(&theirs, &format!("DROP DATABASE {own}")).status, 0);
    assert_ne!(to(&theirs, "postgres", "SELECT rolpassword FROM pg_authid").status, 0);
    // Each has its own.
    assert_eq!(ok(&theirs, "SELECT current_database()"), database_name(&theirs).unwrap());
}

#[test]
#[ignore = "live: see the module's text"]
fn the_proxy_restart_keeps_usage_and_refuses_until_reregistered() {
    let live = Live::on(LiveRig::start_with_stub());
    let name = live.sandbox("restart", &live.work_item(1), Network::Provider, false);
    let ask = || live.sh(&name, ASK).stdout.trim().to_string();
    assert!(ask().ends_with("200") && ask().ends_with("200"));
    // What the policy was last told of this container's use, from OPA's decision log.
    let told = || {
        let (_, out, err) = host_docker(&["logs", live.rig.infra().containers()[1]]);
        let decisions = [out, err].join("\n").lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).collect::<Vec<_>>();
        let last = decisions.iter().rfind(|d| d["input"]["caller"]["container"] == json!(name)).unwrap_or_else(|| panic!("no decision on {name}"));
        let usage = &last["input"]["usage"];
        println!("OPA was told {usage} and decided {}", last["result"]);
        (usage["container"]["requests_hour"].as_u64().unwrap(), usage["work_item"]["tokens_day"].as_u64().unwrap())
    };
    let before = told();
    // The second request was judged with the first one counted: 7 tokens in, 5 out.
    assert!(before.0 >= 1 && before.1 == 12, "{before:?}");

    must(&["restart", PROXY_CONTAINER]);
    let infra = live.rig.infra().ensure().unwrap();
    let refused = ask();
    assert!(refused.contains("the caller is not registered") && refused.ends_with("403"), "{refused}");
    assert_eq!(live.state(&name), None);
    assert_eq!(reregister(&infra, &Process), Ok(1));
    assert_eq!(live.state(&name), Some(State::None));
    live.docker.set_network(&name, &Network::Provider).unwrap();
    assert!(ask().ends_with("200"));
    let after = told();
    assert!(after.0 > before.0 && after.1 == 24, "the use before the restart still counts: {before:?}, then {after:?}");

    // A proxy that is gone is made again by `ensure`, which says so; the sandboxes come back in None only.
    must(&["rm", "--force", PROXY_CONTAINER]);
    let infra = live.rig.infra().ensure().unwrap();
    assert!(infra.changed);
    assert_eq!(live.state(&name), None);
    assert_eq!(reregister(&infra, &Process), Ok(1));
    assert_eq!(live.state(&name), Some(State::None));
    assert_eq!(live.rig.stub_requests().len(), 3);
    assert!(!ask().ends_with("200"));
    live.docker.set_network(&name, &Network::Provider).unwrap();
    assert!(ask().ends_with("200"));
    assert_eq!(told().1, 36);
}

#[test]
#[ignore = "live: see the module's text"]
fn the_stale_sweep_removes_a_dead_runs_sandbox_and_leaves_the_infrastructure() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let name = "kiln-triage-105-0123abcd";
    let spec = SandboxSpec {
        name: name.into(),
        source_repo: live.dir.path().join("repo"),
        cpus: 1,
        memory: "1g".into(),
        network: Network::None,
        read_only_mounts: vec![],
        image: None,
        caller: Caller::station(Some(&live.work_item(1)), "triage"),
        database: true,
    };
    live.docker.create(&spec).unwrap();
    let sweep = remove_stale(&live.docker, epoch(), 60);
    assert_eq!((sweep.removed, sweep.skipped), (vec![name.to_string()], vec![]));
    let infra = live.rig.infra().ensure().unwrap();
    assert!(!infra.changed, "the proxy, OPA and Postgres still run");
    assert!(!databases().contains("kiln_db_"), "{}", databases());
}

/// The restricted user, and the clone of the sandbox's repository where the fetch looks for it.
fn station_user(live: &Live, name: &str, repo: &Path) {
    let mut steps = vec![vec!["mkdir".to_string(), "-p".into(), "/work".into()]];
    steps.extend(crate::gates::sandbox::place_workspace(repo));
    steps.extend(setup_commands(UID, CLONE));
    steps.push(["chown", "-R", "-h", "2001:2001", CLONE].map(String::from).to_vec());
    for step in steps {
        let out = live.docker.exec(name, ExecUser::Root, &[], None, &step, Duration::from_secs(60)).unwrap();
        assert_eq!(out.status, 0, "{step:?}: {}", out.stderr);
    }
}

const CRATE: &str = "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
const CRATE_LOCK: &str = "version = 4\n\n[[package]]\nname = \"tiny\"\nversion = \"0.1.0\"\n";
const PACKAGE: &str = r#"{"name":"tiny","version":"1.0.0"}"#;
const PACKAGE_LOCK: &str = r#"{"name":"tiny","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"tiny","version":"1.0.0"}}}"#;

#[test]
#[ignore = "live: see the module's text"]
fn cargo_and_npm_fetch_through_the_proxy_in_registries_and_not_in_none() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let with_crate = format!("{CRATE}\n[dependencies]\nitoa = \"1\"\n");
    let with_package = r#"{"name":"tiny","version":"1.0.0","dependencies":{"ms":"2.1.3"}}"#;
    let files = [("Cargo.toml", with_crate.as_str()), ("src/lib.rs", ""), ("package.json", with_package), ("tests/e2e/package.json", with_package)];
    let repo = live.repository("fetch", &files);
    let name = format!("live-fetch-{}", std::process::id());
    let spec = SandboxSpec {
        name: name.clone(),
        source_repo: repo.clone(),
        cpus: 2,
        memory: "2g".into(),
        network: registries(),
        read_only_mounts: vec![],
        image: None,
        caller: Caller::gate(&live.work_item(1), "red"),
        database: true,
    };
    live.docker.create(&spec).unwrap();
    station_user(&live, &name, &repo);
    // The locks, made with the fetch's own environment.
    let env = fetch_env();
    let lock = format!(
        "mkdir -p /opt/kiln/home 2>/dev/null; cd / && cargo generate-lockfile --manifest-path {CLONE}/Cargo.toml && for d in {CLONE} {CLONE}/tests/e2e; do npm install --package-lock-only --prefix $d || exit; done"
    );
    let locked = live.sh_with(&name, &env, &lock);
    assert_eq!(locked.status, 0, "{}", locked.stderr);
    let fetched = || {
        live.sh(
            &name,
            &format!("ls /home/station/.cargo/registry/cache/*/itoa-*.crate {CLONE}/node_modules/ms/index.js {CLONE}/tests/e2e/node_modules/ms/index.js"),
        )
    };
    let forget = || live.said(&name, &format!("rm -rf /home/station/.cargo /home/station/.npm {CLONE}/node_modules {CLONE}/tests/e2e/node_modules"));

    forget();
    fetch_dependencies(&live.docker, &name, UID).unwrap();
    assert_eq!(fetched().status, 0, "{}", fetched().stderr);
    // npm goes through the proxy, not some other way: what it fetched is its lock's.
    forget();
    live.docker.set_network(&name, &Network::None).unwrap();
    let refused = fetch_dependencies(&live.docker, &name, UID).unwrap_err().to_string();
    assert!(refused.contains("cargo exited"), "{refused}");
    let npm = live.sh_with(&name, &env, &format!("cd / && npm ci --ignore-scripts --prefix {CLONE}"));
    assert!(npm.status != 0 && npm.stderr.contains("403"), "{npm:?}");
    assert!(fetched().stdout.is_empty(), "nothing was fetched");
    assert_eq!(live.psql(&name, "SELECT 1").stdout.trim(), "1", "the database answers in None");
}

/// The version of `tool` the image says it holds, in `/opt/kiln/<tool>-version`.
fn image_pin(tool: &str) -> String {
    must(&["run", "--rm", "--network", "none", &toolchain_image(), "cat", &format!("/opt/kiln/{tool}-version")]).trim().to_string()
}

/// The part of `tests/e2e/package-lock.json` that pins Playwright.
fn playwright_lock(version: &str) -> String {
    format!("{{\n  \"packages\": {{\n    \"node_modules/playwright-core\": {{\n      \"version\": \"{version}\"\n    }}\n  }}\n}}\n")
}

#[test]
#[ignore = "live: needs Docker and the toolchain image"]
fn provisioning_refuses_another_bazel_than_mains_and_needs_no_cargo_file() {
    let dir = tempfile::tempdir().unwrap();
    let (main, tiles) = (dir.path().join("main"), dir.path().join("tiles"));
    std::fs::create_dir_all(main.join("tests/e2e")).unwrap();
    std::fs::create_dir(&tiles).unwrap();
    std::fs::write(main.join("MODULE.bazel"), "").unwrap();
    std::fs::write(main.join("tests/e2e/package-lock.json"), playwright_lock(&image_pin("playwright"))).unwrap();
    let provision = |bazel: &str| {
        std::fs::write(main.join(".bazelversion"), format!("{bazel}\n")).unwrap();
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/provision.sh");
        let mounts = [format!("{}:{MAIN_MOUNT}:ro", main.display()), format!("{}:/opt/kiln/tiles:ro", tiles.display()), format!("{script}:/provision.sh:ro")];
        let mut args = vec!["run", "--rm", "--network", "none", "--tmpfs", CLONE];
        args.extend(mounts.iter().flat_map(|m| ["--volume", m.as_str()]));
        let image = toolchain_image();
        args.extend([image.as_str(), "bash", "/provision.sh", "app"]);
        host_docker(&args)
    };
    let (status, _, stderr) = provision("0.0.1");
    assert!(status == 69 && stderr.contains("build the image again"), "{status}: {stderr}");
    let (status, _, stderr) = provision(&image_pin("bazel"));
    assert_eq!(status, 0, "{stderr}");
}

/// `[implement.gate_sandbox]` with the real provisioning script, and the main checkout and tiles it wants, made up but for
/// the Bazel and Playwright versions, which are the image's.
fn gate_settings(live: &Live) -> (GateSandboxConfig, PathBuf) {
    let bazel = format!("{}\n", image_pin("bazel"));
    let playwright = playwright_lock(&image_pin("playwright"));
    let files = [("MODULE.bazel", ""), (".bazelversion", bazel.as_str()), ("tests/e2e/package-lock.json", playwright.as_str())];
    let main = live.repository("main", &files);
    let tiles_dir = live.dir.path().join("tiles");
    std::fs::create_dir_all(&tiles_dir).unwrap();
    let settings = GateSandboxConfig {
        cpus: 2,
        memory: "2g".into(),
        red_timeout_min: 5,
        green_timeout_min: 5,
        app_timeout_min: 5,
        provision_script: concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/provision.sh").into(),
        tiles_dir,
        registries: REGISTRIES.map(String::from).to_vec(),
    };
    (settings, main)
}

/// A project with nothing to download, which `cargo fetch --locked` and `npm ci` accept.
fn project(live: &Live) -> PathBuf {
    let files = [
        ("Cargo.toml", CRATE),
        ("Cargo.lock", CRATE_LOCK),
        ("src/lib.rs", ""),
        ("package.json", PACKAGE),
        ("package-lock.json", PACKAGE_LOCK),
        ("tests/e2e/package.json", PACKAGE),
        ("tests/e2e/package-lock.json", PACKAGE_LOCK),
    ];
    live.repository("project", &files)
}

fn epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// Nothing of `work_item`'s runs of a sandbox is left: no container, database or registration.
fn nothing_left(live: &Live, work_item: &str) {
    assert_eq!(must(&["ps", "--all", "--filter", &format!("label=kiln.work_item={work_item}"), "--format", "{{.Names}}"]), "");
    assert!(!databases().contains("kiln_db_"), "{}", databases());
    assert_eq!(live.rig.client().list().unwrap(), vec![]);
}

#[test]
#[ignore = "live: see the module's text"]
fn a_gate_job_runs_with_its_database_and_leaves_nothing() {
    // The gate itself: the database takes a table and gives it back, and the network is closed.
    const GATE: &str = r#"
import os, socket, subprocess, sys
sql = "CREATE TABLE t (n int); INSERT INTO t VALUES (42); SELECT n FROM t"
out = subprocess.run(["psql", os.environ["DATABASE_URL"], "-X", "-At", "-c", sql], capture_output=True, text=True)
tunnel = socket.create_connection(("kiln-proxy", 3128), 5)
tunnel.sendall(b"CONNECT index.crates.io:443 HTTP/1.1\r\nHost: index.crates.io:443\r\n\r\n")
answer = tunnel.recv(4096).decode()
if "42" in out.stdout.split() and answer.startswith("HTTP/1.1 403") and os.getuid() == 2001:
    print("PASS red", *sys.argv[1:])
else:
    print("FAIL", out, answer)
    sys.exit(1)
"#;
    let live = Live::on(LiveRig::start(&[], &[]));
    let issue = format!("CLM-{}", std::process::id());
    live.rig.track(&issue);
    let (settings, main) = gate_settings(&live);
    let factory = live.repository("factory", &[("scripts/gate.py", GATE)]);
    let workspace = project(&live);
    let head = host_git(&workspace, &["rev-parse", "HEAD"]);
    let gate = GateSandboxJob {
        issue: issue.clone(),
        step: "red".into(),
        workspace,
        main,
        factory,
        head: head.clone(),
        base: head.clone(),
        red: None,
        port: 20007,
        faults_file: None,
        proved: None,
        out_dir: live.dir.path().join("out"),
        timeout: Duration::from_secs(120),
        command: None,
        restricted_uid: UID,
        outputs: vec![],
        report: None,
    };
    let stale = DockerStale::from_config(&live.rig.infra().cfg).unwrap();
    let result = run_job(&live.docker, &stale, &settings, &gate, &epoch);
    assert_eq!((result.exit, result.out.trim()), (0, format!("PASS red red --main {MAIN_MOUNT} --repo {CLONE} --base {head}").as_str()));
    nothing_left(&live, &issue);
}

#[test]
#[ignore = "live: see the module's text"]
fn a_station_runs_claude_against_the_stub_and_leaves_nothing() {
    // What the station's Claude is told to run: it asks its database, and looks for the key in what it can read of every
    // process. The key's first letters are put together here, so the script is not what it finds.
    const PROBE: &str = r#"
import glob, os, subprocess
mark, seen = ("sk-" + "ant-").encode(), 0
for path in glob.glob("/proc/[0-9]*/environ"):
    try:
        seen += mark in open(path, "rb").read()
    except OSError:
        pass
sql = subprocess.run(["psql", os.environ["DATABASE_URL"], "-X", "-At", "-c", "SELECT 40 + 2"], capture_output=True, text=True)
open("made.txt", "w").write(f"database {sql.stdout.strip()}, key seen {seen}, credential {os.environ.get('ANTHROPIC_API_KEY')}\n")
"#;
    let live = Live::on(LiveRig::start_with_stub());
    let identifier = format!("CLM-{}", std::process::id());
    live.rig.track(&identifier);
    let (settings, main) = gate_settings(&live);
    let workspace = project(&live);
    let base = host_git(&workspace, &["rev-parse", "HEAD"]);
    let bash = |command: &str| json!([{ "type": "tool_use", "name": "Bash", "input": { "command": command, "description": "a step" } }]);
    let answer = json!({ "head": "{sha}", "commits": ["{sha} Make it"], "checks": "none", "notes": "made up" });
    live.rig.script_stub(&json!([
        [{ "type": "tool_use", "name": "Write", "input": { "file_path": format!("{CLONE}/probe.py"), "content": PROBE } }],
        bash("python3 probe.py"),
        bash("git add made.txt"),
        bash("git commit -m 'Make it'"),
        bash("git log -1 --format=%H"),
        [{ "type": "tool_use", "name": "StructuredOutput", "input": answer }],
    ]));
    let issue = IssueKey { repo: "o/r".into(), identifier: identifier.clone() };
    let provisioning = Provisioning { gate: &settings, main: &main, api_key_file: &live.rig.infra().cfg.api_key_file, port: 20007, out_dir: None };
    let station = StationJob {
        station: Station::Implement,
        agent_file_text: "Make the change.\n",
        schema: Some(IMPLEMENT_SCHEMA),
        workspace: Some(&workspace),
        export_from: Some(base.clone()),
        max_bundle_bytes: 1 << 20,
        provision: Some(Role::Gate),
        provisioning: Some(provisioning),
        ..job(&issue, &[])
    };
    let (_store_dir, store) = new_store();
    let settings = RunnerConfig { source_repo: workspace.clone(), timeout_seconds: 300, ..cfg() };
    let run = run_station(&live.docker, &store, &settings, &station, &epoch);
    let requests = live.rig.stub_requests();
    for request in &requests {
        let body: serde_json::Value = serde_json::from_str(request["body"].as_str().unwrap()).unwrap_or_default();
        let newest = body["messages"].as_array().and_then(|m| m.last()).map(|m| m["content"].to_string()).unwrap_or_default();
        let from = newest.char_indices().rev().nth(300).map_or(0, |(at, _)| at);
        println!("the stub was asked {} {}: …{}", request["method"], request["path"], &newest[from..]);
    }
    assert_eq!(run.outcome, Outcome::Succeeded, "{run:?}");
    assert_eq!((run.denials.as_slice(), run.wasted), (&[][..], false));

    // The commit came out, scanned, as a bundle the host can fetch.
    let bundle = live.dir.path().join("out.bundle");
    std::fs::write(&bundle, run.bundle.expect("a bundle")).unwrap();
    host_git(&workspace, &["fetch", "-q", bundle.to_str().unwrap(), "HEAD"]);
    let head = host_git(&workspace, &["rev-parse", "FETCH_HEAD"]);
    assert_eq!(run.result.unwrap()["head"], json!(head));
    assert_eq!(host_git(&workspace, &["rev-parse", "FETCH_HEAD^"]), base);
    assert_eq!(host_git(&workspace, &["show", "FETCH_HEAD:made.txt"]), "database 42, key seen 0, credential kiln-proxy");

    // Claude's requests reached the provider with the key, never with the placeholder, and none carried the key itself.
    let messages: Vec<_> = requests.iter().filter(|r| r["path"].as_str().unwrap().starts_with("/v1/messages")).collect();
    assert!(messages.len() >= 6 && messages.iter().all(|r| r["headers"]["x-api-key"] == json!(API_KEY)));
    assert!(!requests.iter().any(|r| r["headers"].to_string().contains("\"kiln-proxy\"") || r["body"].to_string().contains(API_KEY)));
    let usage = std::fs::read_to_string(live.rig.infra().cfg.state_dir.join("usage/usage.json")).unwrap();
    assert!(usage.contains(&identifier), "the work item's use is counted: {usage}");
    nothing_left(&live, &identifier);
}

/// Not a check: prints what the run-book quotes.
#[test]
#[ignore = "live: see the module's text"]
fn the_idle_memory_of_the_infrastructure_and_a_sandbox() {
    let live = Live::on(LiveRig::start(&[], &[]));
    let name = live.sandbox("idle", &live.work_item(1), Network::None, true);
    std::thread::sleep(Duration::from_secs(10));
    let mut args = vec!["stats", "--no-stream", "--format", "{{.Name}}: {{.MemUsage}}"];
    args.extend(live.rig.infra().containers());
    args.push(&name);
    println!("{}", must(&args));
}
