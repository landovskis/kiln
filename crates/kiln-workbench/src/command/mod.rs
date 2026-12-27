//! The `kiln-workbench` program's parts: its configuration and the request handler it serves.

pub mod config;

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::server::hidden::load_token;
use crate::server::http::{Req, Resp};
use crate::server::reader::Reader;
use crate::server::router::{App, WorkbenchConfig};
use crate::server::static_files::static_response;

use config::{BIND_ADDRESS, Config};

/// The address the server binds: loopback only, on the configured port.
pub fn bind_addr(config: &Config) -> SocketAddr {
    SocketAddr::from((BIND_ADDRESS, config.port))
}

/// What to tell someone whose file still sets keys that are no longer read; `None` when it sets none.
pub fn ignored_keys(config: &Config) -> Option<String> {
    let mut keys = Vec::new();
    if config.repo.is_some() {
        keys.push("repo");
    }
    if !config.projects.is_empty() {
        keys.push("projects");
    }
    (!keys.is_empty()).then(|| format!("{} no longer used: the repositories and projects come from the store", keys.join(" and ")))
}

/// Builds the app over the read-only store; a configured token file must load.
pub fn build_app(config: &Config, now: Box<dyn Fn() -> i64 + Send + Sync>) -> Result<App, String> {
    if let Some(said) = ignored_keys(config) {
        eprintln!("kiln-workbench: {said}");
    }
    let workbench = WorkbenchConfig { stale_after_secs: config.stale_after_secs, heavy_builds: None, hidden_token_file: config.hidden_token_file.clone() };
    // The reader opens nothing here: a missing database reads as empty and is never created.
    // Phase 3 (the daemon) supplies the real judging and hidden-test sources; until then the
    // defaults (judging unavailable, no hidden reports) stay.
    let mut app = App::new(Reader::open(&config.db_path), workbench, config.port, now);
    if let Some(file) = &config.hidden_token_file {
        let token = load_token(file).map_err(|e| format!("hidden_token_file {}: {e}", file.display()))?;
        app = app.with_hidden_token(token);
    }
    Ok(app)
}

/// `/api/` goes to the app; every other path is a file of `static_dir`.
pub fn handler(app: App, static_dir: PathBuf) -> impl Fn(Req) -> Resp + Send + Sync + 'static {
    move |req: Req| {
        let path = req.path.split('?').next().unwrap_or("");
        if path == "/api" || path.starts_with("/api/") { app.handle(&req) } else { static_response(&static_dir, &req.path) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::serve::serve_on;
    use crate::server::testdb::{self, TempDir};
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn raw(port: u16, request: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        // A .wasm body is not text; only the head and the text bodies are read.
        String::from_utf8_lossy(&out).into_owned()
    }

    fn get(port: u16, host: &str, path: &str) -> String {
        raw(port, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"))
    }

    fn config(dir: &TempDir, port: u16) -> Config {
        Config { db_path: dir.db(), repo: None, port, static_dir: dir.path().join("site"), hidden_token_file: None, stale_after_secs: 1800, projects: vec![] }
    }

    #[test]
    fn the_listener_is_always_loopback() {
        let dir = TempDir::new();
        let addr = bind_addr(&config(&dir, 8788));
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), 8788);
    }

    #[test]
    fn the_server_binds_127_0_0_1_and_nothing_else() {
        let dir = TempDir::new();
        let c = config(&dir, 0);
        // The address the binary asks for, then the address the socket really holds.
        assert_eq!(bind_addr(&c).ip(), std::net::IpAddr::from([127, 0, 0, 1]));
        let app = build_app(&c, Box::new(|| 0)).unwrap();
        let h = serve_on(bind_addr(&c), handler(app, c.static_dir.clone())).unwrap();
        let bound = h.addr().expect("an IP listener");
        assert_eq!(bound.ip(), std::net::IpAddr::from([127, 0, 0, 1]), "{bound}");
        assert_eq!(bound.port(), h.port());
        h.stop();
    }

    /// The webhook listener is a separate program of phase 3 that does not exist here yet, so there is no
    /// port to compare with. What is checked: this program has no key that could make it listen for webhooks or
    /// share a port, the shipped example uses one fixed port for the API only, and `docs/coordinator.md` says the API
    /// stays on a port other than the webhook listener's.
    #[test]
    fn the_api_has_its_own_port_and_no_key_offers_a_webhook_port() {
        let minimal = "db_path = \"/d\"\nrepo = \"o/r\"\nport = 8788\nstatic_dir = \"/s\"\n";
        for line in ["webhook_port = 8787", "webhook = true", "webhook_listener = \"127.0.0.1:8787\"", "listen = \"0.0.0.0:8787\"", "ports = [8788, 8787]"] {
            let err = Config::parse(&format!("{minimal}{line}\n")).unwrap_err();
            assert!(err.contains("unknown field"), "{line}: {err}");
        }
        let example = Config::parse(include_str!("../../../../deploy/kiln-workbench.example.toml")).unwrap();
        assert_eq!(example.port, 8788);
        // The folder build-workbench.sh writes, which `docs/coordinator.md` names too.
        assert!(example.static_dir.ends_with("crates/kiln-workbench/dist"), "{:?}", example.static_dir);
        assert!(include_str!("../../../../scripts/build-workbench.sh").contains("crates/kiln-workbench"));
        let readme = include_str!("../../../../docs/coordinator.md");
        assert!(readme.contains("other than the webhook listener's"), "docs/coordinator.md no longer says the API port differs from the webhook listener's");
        assert!(readme.contains("There is no bind option"), "docs/coordinator.md no longer says there is no bind option");
    }

    #[test]
    fn the_guide_says_how_to_leave_the_old_names() {
        let guide = include_str!("../../../../docs/coordinator.md");
        for said in [
            "launchctl bootout gui/$(id -u)/app.cityloom.kiln.gui",
            "kiln-workbench.toml",
            "crates/kiln-workbench/dist",
            "deploy/kiln.workbench.plist.example",
            "rm -rf crates/kiln-gui crates/kiln-gui-server crates/kiln-gui-bin",
            "started it by hand",
        ] {
            assert!(guide.contains(said), "docs/coordinator.md does not say {said}");
        }
        let plist = include_str!("../../../../deploy/kiln.workbench.plist.example");
        assert!(plist.contains("<string>app.cityloom.kiln.workbench</string>"), "{plist}");
    }

    /// The example that writes a fixture database needs `test-support`; without it cargo skips the example in silence.
    #[test]
    fn lint_compiles_the_fixture_example() {
        let justfile = include_str!("../../../../justfile");
        assert!(justfile.contains("cargo clippy --all-targets --features kiln-workbench/test-support -- -D warnings"), "{justfile}");
    }

    #[test]
    fn a_configured_token_file_that_cannot_load_stops_the_start() {
        let dir = TempDir::new();
        let mut c = config(&dir, 1);
        c.hidden_token_file = Some(dir.path().join("nope"));
        let err = build_app(&c, Box::new(|| 0)).err().expect("must fail");
        assert!(err.contains("nope"), "{err}");
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn end_to_end_over_a_real_socket() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        std::fs::create_dir_all(dir.path().join("site")).unwrap();
        std::fs::write(dir.path().join("site/index.html"), "<h1>fixture</h1>").unwrap();

        let port = free_port();
        let c = config(&dir, port);
        let app = build_app(&c, Box::new(|| 200)).unwrap();
        let h = serve_on(bind_addr(&c), handler(app, c.static_dir.clone())).unwrap();
        assert_eq!(h.port(), port);
        let host = format!("127.0.0.1:{port}");

        let r = get(port, &host, "/api/overview");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.to_ascii_lowercase().contains("content-type: application/json"), "{r}");
        let body = r.split("\r\n\r\n").nth(1).unwrap();
        serde_json::from_str::<serde_json::Value>(body).unwrap();

        let r = get(port, "evil.test", "/api/overview");
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");

        let r = get(port, &host, "/");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.to_ascii_lowercase().contains("content-type: text/html"), "{r}");
        assert!(r.ends_with("<h1>fixture</h1>"), "{r}");

        let r = get(port, &host, "/../Cargo.toml");
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        let r = get(port, "evil.test", "/");
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        h.stop();
    }

    /// The head of a raw response, lowercased, as lines.
    fn head(response: &str) -> Vec<String> {
        response.split("\r\n\r\n").next().unwrap().to_ascii_lowercase().lines().map(str::to_string).collect()
    }

    #[test]
    fn every_route_class_forbids_framing_and_the_api_forbids_sniffing() {
        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "Plan", "intake", 100);
        std::fs::create_dir_all(dir.path().join("site")).unwrap();
        std::fs::write(dir.path().join("site/index.html"), "<h1>fixture</h1>").unwrap();
        let port = free_port();
        let c = config(&dir, port);
        let app = build_app(&c, Box::new(|| 200)).unwrap();
        let h = serve_on(bind_addr(&c), handler(app, c.static_dir.clone())).unwrap();
        let host = format!("127.0.0.1:{port}");

        let responses = [
            ("api 200", get(port, &host, "/api/overview"), "200"),
            ("api 404", get(port, &host, "/api/nope"), "404"),
            ("static 200", get(port, &host, "/"), "200"),
            ("static 404", get(port, &host, "/nope.js"), "404"),
            ("guard 403", get(port, "evil.test", "/api/overview"), "403"),
            ("guard 403 static", get(port, "evil.test", "/"), "403"),
            ("guard 405", raw(port, &format!("POST /api/overview HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")), "405"),
        ];
        for (what, r, status) in &responses {
            assert!(r.starts_with(&format!("HTTP/1.1 {status}")), "{what}: {r}");
            let lines = head(r);
            assert!(lines.contains(&"x-frame-options: deny".to_string()), "{what}: {lines:?}");
            assert!(lines.contains(&"content-security-policy: frame-ancestors 'none'".to_string()), "{what}: {lines:?}");
            assert!(lines.contains(&"x-content-type-options: nosniff".to_string()), "{what}: {lines:?}");
            if *status == "403" || *status == "405" {
                assert!(lines.contains(&"cache-control: no-store".to_string()), "{what}: {lines:?}");
            }
        }
        h.stop();
    }

    /// The hidden-test report appears only on its own route with the token. Every other route this program
    /// answers (all API routes, an unknown API path, and the static `/` with unknown files) never carries it.
    #[test]
    fn a_planted_hidden_report_is_in_no_response_but_its_own() {
        use crate::server::hidden::HiddenSource;
        use std::os::unix::fs::PermissionsExt;

        const MARKER: &str = "PLANTED-HIDDEN-MARKER-91c";
        const TOKEN: &str = "bin-test-token-value";
        struct Planted;
        impl HiddenSource for Planted {
            fn report(&self, _key: &str) -> Option<String> {
                Some(MARKER.into())
            }
            fn available(&self, _key: &str) -> bool {
                true
            }
        }

        let dir = TempDir::new();
        let db = testdb::full(&dir.db());
        testdb::decision(&db, "o/r", "CLM-1", "WaitingForPerson", "implement", 100);
        testdb::catalog_repo(&db, "o/r", true, (5, 5), Some(100));
        testdb::catalog_project(&db, "o/r", "p1", "Cityloom", "cityloom", false);
        std::fs::create_dir_all(dir.path().join("site")).unwrap();
        std::fs::write(dir.path().join("site/index.html"), "<h1>fixture</h1>").unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, TOKEN).unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let port = free_port();
        let mut c = config(&dir, port);
        c.hidden_token_file = Some(token_file);
        let app = build_app(&c, Box::new(|| 200)).unwrap().with_hidden(Box::new(Planted));
        let h = serve_on(bind_addr(&c), handler(app, c.static_dir.clone())).unwrap();
        let host = format!("127.0.0.1:{port}");

        let others = [
            "/",
            "/index.html",
            "/api/overview",
            "/api/health",
            "/api/line/cityloom",
            "/api/line/nothing",
            "/api/issue/CLM-1",
            "/api/issue/CLM-404",
            "/api/nothing",
            "/missing.js",
        ];
        for path in others {
            let r = get(port, &host, path);
            assert!(r.starts_with("HTTP/1.1 "), "{path}: {r}");
            assert!(!r.contains(MARKER), "{path} leaks the planted report: {r}");
            assert!(!r.contains(TOKEN), "{path} leaks the token: {r}");
        }
        // Its own route: refused without the token, given with it.
        let r = get(port, &host, "/api/issue/CLM-1/hidden-tests");
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
        assert!(!r.contains(MARKER), "{r}");
        let r = raw(port, &format!("GET /api/issue/CLM-1/hidden-tests HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains(MARKER), "{r}");
        assert!(r.to_ascii_lowercase().contains("cache-control: no-store"), "{r}");
        h.stop();
    }

    #[test]
    fn serves_the_built_index_when_dist_exists() {
        let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist");
        let index_path = dist.join("index.html");
        if !index_path.exists() {
            eprintln!("skipped: {} is absent; run ./scripts/build-workbench.sh first", index_path.display());
            return;
        }
        let dir = TempDir::new();
        testdb::full(&dir.db());
        let port = free_port();
        let mut c = config(&dir, port);
        c.static_dir = dist.canonicalize().unwrap();
        let app = build_app(&c, Box::new(|| 200)).unwrap();
        let h = serve_on(bind_addr(&c), handler(app, c.static_dir.clone())).unwrap();
        let host = format!("127.0.0.1:{port}");

        let r = get(port, &host, "/");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.to_ascii_lowercase().contains("content-type: text/html"), "{r}");
        assert!(r.contains("<title>Kiln</title>"), "{r}");
        assert!(r.contains(".js"), "index.html names no .js file: {r}");
        // The wasm file index.html names: the first quoted string that ends in .wasm.
        let wasm_name =
            r.split(['"', '\'']).find(|s| s.ends_with(".wasm")).map(|s| s.trim_start_matches('/').to_string()).expect("index.html names no .wasm file");
        let r = get(port, &host, &format!("/{wasm_name}"));
        assert!(r.starts_with("HTTP/1.1 200"), "{r:.300}");
        assert!(r.to_ascii_lowercase().contains("content-type: application/wasm"), "{:.300}", r);
        h.stop();
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let dir = TempDir::new();
        let c = config(&dir, 1);
        let app = build_app(&c, Box::new(|| 0)).unwrap();
        let _ = app;
        assert!(!dir.db().exists());
    }
}
