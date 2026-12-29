//! Routes `GET /api/...` to the views, and the one `POST` to the writer, and turns store errors into fixed JSON errors.

use std::path::PathBuf;

use kiln_api::{ApiError, PauseState};
use serde::Serialize;

use crate::server::hidden::{self, HiddenSource, Token};
use crate::server::http::{Guard, Req, Resp, pause_path};
use crate::server::judging::{JudgingSource, Unavailable};
use crate::server::reader::{ReadError, Reader};
use crate::server::views;
use crate::server::writer::{self, WriteError};

/// What heavy builds, when known, are counted against.
pub const HEAVY_BUILD_LIMIT: u32 = 5;
/// Longest route key accepted, in bytes.
const MAX_KEY: usize = 100;

pub struct WorkbenchConfig {
    /// Default 1800.
    pub stale_after_secs: i64,
    pub heavy_builds: Option<u32>,
    /// Where the hidden-test token is read from; the binary calls `hidden::load_token` on it.
    pub hidden_token_file: Option<PathBuf>,
}

pub struct App {
    pub(crate) reader: Reader,
    pub(crate) config: WorkbenchConfig,
    guard: Guard,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    pub(crate) judging: Box<dyn JudgingSource>,
    pub(crate) hidden: Box<dyn HiddenSource>,
    pub(crate) hidden_token: Option<Token>,
}

impl App {
    pub fn new(reader: Reader, config: WorkbenchConfig, port: u16, now: Box<dyn Fn() -> i64 + Send + Sync>) -> App {
        App { reader, config, guard: Guard { port }, now, judging: Box::new(Unavailable), hidden: Box::new(hidden::Unavailable), hidden_token: None }
    }

    /// Reads judging runs from `judging` instead of reporting none.
    pub fn with_judging(mut self, judging: Box<dyn JudgingSource>) -> App {
        self.judging = judging;
        self
    }

    /// Reads hidden-test reports from `hidden` instead of reporting none.
    pub fn with_hidden(mut self, hidden: Box<dyn HiddenSource>) -> App {
        self.hidden = hidden;
        self
    }

    /// Turns the hidden-test endpoint on, for requests that present `token`.
    pub fn with_hidden_token(mut self, token: Token) -> App {
        self.hidden_token = Some(token);
        self
    }

    pub(crate) fn now(&self) -> i64 {
        (self.now)()
    }

    pub fn handle(&self, req: &Req) -> Resp {
        if let Err(resp) = self.guard.check(req) {
            return resp;
        }
        let path = req.path.split('?').next().unwrap_or("");
        if req.method == "POST" {
            return match pause_path(path) {
                Some(id) => self.set_pause(id, &req.body),
                None => not_found(),
            };
        }
        let parts: Vec<&str> = path.split('/').collect();
        match parts.as_slice() {
            ["", "api", "overview"] => self.respond(views::overview::overview(self).map(Some)),
            ["", "api", "projects"] => self.respond(views::projects::projects(self).map(Some)),
            ["", "api", "health"] => self.respond(views::health::health(self).map(Some)),
            ["", "api", "pipeline"] => self.respond(views::pipeline::pipeline(self, None)),
            // A product's name is free text, only compared with the catalog's: any character may be in it.
            ["", "api", "pipeline", raw] => match decoded(raw) {
                Some(product) => self.respond(views::pipeline::pipeline(self, Some(&product))),
                None => not_found(),
            },
            ["", "api", "run", raw] => match raw.parse::<i64>() {
                Ok(id) if id > 0 => self.respond(views::run::run(self, id)),
                _ => not_found(),
            },
            ["", "api", "running"] => self.respond(views::running::running(self).map(Some)),
            ["", "api", "agent", issue, station, started_at] => match (route_key(issue), route_key(station), timestamp(started_at)) {
                (Some(issue), Some(station), Some(started_at)) => self.respond(views::activity::activity(self, &issue, &station, started_at)),
                _ => not_found(),
            },
            ["", "api", "issue", raw, "hidden-tests"] => hidden::respond(self, raw, req),
            ["", "api", "issue", raw] => match route_key(raw) {
                Some(key) => self.respond(views::issue::issue(self, &key)),
                None => not_found(),
            },
            _ => not_found(),
        }
    }

    /// `POST /api/project/<id>/pause`: the one request that writes.
    fn set_pause(&self, raw_id: &str, body: &[u8]) -> Resp {
        let Some(id) = route_key(raw_id) else {
            return not_found();
        };
        // An object only: serde would also read the struct from an array.
        let object = body.trim_ascii_start().starts_with(b"{");
        let Some(state) = object.then(|| serde_json::from_slice::<PauseState>(body).ok()).flatten() else {
            return error(400, "bad request");
        };
        match writer::set_pause(self.reader.path(), &id, state.paused, self.now()) {
            Ok(()) => self.respond(Ok(Some(state))),
            Err(WriteError::NotRecorded) => error(
                409,
                "no projects are recorded yet: start a `kiln-runtime` daemon of this version (upgrade and restart an older one); it records them after its first live run of a loop",
            ),
            Err(WriteError::UnknownProject) => not_found(),
            Err(WriteError::Busy) => error(503, "store busy"),
            Err(WriteError::Broken(_)) => error(500, "store unwritable"),
        }
    }

    fn respond<T: Serialize>(&self, result: Result<Option<T>, ReadError>) -> Resp {
        match result {
            Ok(Some(body)) => match serde_json::to_vec(&body) {
                Ok(body) => json(200, body),
                Err(_) => error(500, "store unreadable"),
            },
            Ok(None) => not_found(),
            Err(ReadError::Busy) => error(503, "store busy"),
            Err(ReadError::Broken(_)) => error(500, "store unreadable"),
        }
    }
}

/// A path segment, percent-decoded once, if it is a plausible name or key.
pub(crate) fn route_key(raw: &str) -> Option<String> {
    let text = decoded(raw)?;
    let ok = text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'.' | b'-'));
    // Dots are allowed in names, but a bare dot segment is a path trick.
    (ok && text != "." && text != "..").then_some(text)
}

/// A path segment, percent-decoded once: not empty, not too long, valid UTF-8.
fn decoded(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            // Exactly two hex digits: `from_str_radix` alone would take a leading `+`.
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.is_empty() && text.len() <= MAX_KEY).then_some(text)
}

/// A path segment that is a time: digits only, within `i64`.
fn timestamp(raw: &str) -> Option<i64> {
    // The digits are checked first: `parse` alone would take a leading `+`.
    raw.bytes().all(|b| b.is_ascii_digit()).then(|| raw.parse().ok())?
}

pub(crate) fn json(status: u16, body: Vec<u8>) -> Resp {
    Resp {
        status,
        headers: vec![("Content-Type".to_string(), "application/json".to_string()), ("X-Content-Type-Options".to_string(), "nosniff".to_string())],
        body,
    }
}

pub(crate) fn error(status: u16, message: &str) -> Resp {
    json(status, serde_json::to_vec(&ApiError { error: message.to_string() }).unwrap_or_default())
}

fn not_found() -> Resp {
    error(404, "not found")
}

#[cfg(test)]
pub(crate) mod support {
    use super::*;
    use crate::server::testdb::{self, TempDir};

    pub const REPO: &str = "o/r";
    pub const NOW: i64 = 10_000;

    pub fn config() -> WorkbenchConfig {
        WorkbenchConfig { stale_after_secs: 1800, heavy_builds: None, hidden_token_file: None }
    }

    pub fn app(dir: &TempDir) -> App {
        App::new(Reader::open(&dir.db()), config(), 4321, Box::new(|| NOW))
    }

    /// A full store with the catalog the tests share: one repository, the product `Cityloom` and its three projects.
    pub fn db(dir: &TempDir) -> rusqlite::Connection {
        let db = testdb::full(&dir.db());
        testdb::catalog_repo(&db, REPO, true, (5, 5), None);
        for (id, name, paused) in [("p1", "cityloom", false), ("p2", "my site", true), ("p3", "third", false)] {
            testdb::catalog_project(&db, REPO, id, "Cityloom", name, paused);
        }
        db
    }

    pub fn put(db: &rusqlite::Connection, project: &str, key: &str, place: &str, owner: &str, at: i64, title: Option<&str>) {
        db.execute(
            "INSERT INTO decisions (repo, project_id, identifier, place, owner, at, title, state, pr_number, pr_head) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'Todo', NULL, NULL)",
            rusqlite::params![REPO, project, key, place, owner, at, title],
        )
        .unwrap();
        // The recording pass that wrote the row also recorded its repository.
        db.execute("UPDATE catalog_repos SET recorded_at = MAX(COALESCE(recorded_at, 0), ?1)", [at]).unwrap();
    }

    pub fn put_attempt(db: &rusqlite::Connection, issue: &str, outcome: &str, ended: i64) {
        db.execute(
            "INSERT INTO station_attempts (repo, issue, station, provider, model, sandbox, outcome, detail, started_at, ended_at) \
             VALUES (?1, ?2, 'build', 'claude', 'm1', 'x', ?3, 'redacted note', ?4, ?4)",
            rusqlite::params![REPO, issue, outcome, ended],
        )
        .unwrap();
    }

    pub fn request(path: &str) -> Req {
        Req {
            method: "GET".into(),
            path: path.into(),
            host: Some("localhost:4321".into()),
            origin: None,
            authorization: None,
            content_type: None,
            body: Vec::new(),
        }
    }

    pub fn get(app: &App, path: &str) -> (u16, serde_json::Value) {
        let resp = app.handle(&request(path));
        assert!(resp.headers.iter().any(|(k, v)| k == "Content-Type" && v == "application/json"), "{path}");
        (resp.status, serde_json::from_slice(&resp.body).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::support::*;
    use super::{App, Req, route_key};
    use crate::server::testdb::TempDir;
    use crate::server::testdb::catalog_project;
    use crate::ui::projects::vm::page;
    use crate::ui::shared::feed::Feed;
    use kiln_api::Projects;

    #[test]
    fn odd_keys_are_404_and_never_reach_sql_as_text() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, Some("t"));
        let app = app(&dir);
        let long = "A".repeat(5000);
        for key in ["../x", "%2e%2e%2fx", "%00", "%27%20OR%201%3D1", "'%20OR%201=1", "", "%", "%zz", "a%2Fb", "..", ".", "%22", long.as_str()] {
            for route in ["issue", "line"] {
                let (status, body) = get(&app, &format!("/api/{route}/{key}"));
                assert_eq!(status, 404, "{route} {key:.20}");
                assert_eq!(body["error"], "not found");
            }
        }
        // A product name with a space, percent-encoded, still routes.
        catalog_project(&db, REPO, "p4", "My Shop", "shop", false);
        assert_eq!(get(&app, "/api/pipeline/My%20Shop").0, 200);
    }

    #[test]
    fn hostile_agent_paths_are_404() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute("INSERT INTO station_runs (repo, issue, station, started_at, expires_at) VALUES (?1, 'CLM-1', 'implement', 100, 20000)", [REPO]).unwrap();
        let app = app(&dir);
        assert_eq!(get(&app, "/api/agent/CLM-1/implement/100").0, 200);
        let long = "A".repeat(5000);
        let mut paths = Vec::new();
        for key in ["../x", "%2e%2e%2fx", "%00", "%27%20OR%201%3D1", "'%20OR%201=1", "", "%", "%zz", "a%2Fb", "..", ".", "%22", long.as_str()] {
            paths.push(format!("/api/agent/{key}/implement/100"));
            paths.push(format!("/api/agent/CLM-1/{key}/100"));
        }
        for started_at in ["x", "-1", "+100", "", "100.0", "1%30", "9223372036854775808", long.as_str()] {
            paths.push(format!("/api/agent/CLM-1/implement/{started_at}"));
        }
        for path in ["/api/agent", "/api/agent/CLM-1", "/api/agent/CLM-1/implement", "/api/agent/CLM-1/implement/100/x", "/api/running/x"] {
            paths.push(path.to_string());
        }
        for path in paths {
            let (status, body) = get(&app, &path);
            assert_eq!(status, 404, "{path:.60}");
            assert_eq!(body["error"], "not found");
        }
    }

    #[test]
    fn route_key_decodes_once_and_validates() {
        let hundred = "k".repeat(100);
        let accepted = [("CLM-1", "CLM-1"), ("CLM%2D1", "CLM-1"), ("my%20site", "my site"), ("a.b_c", "a.b_c"), (hundred.as_str(), hundred.as_str())];
        for (raw, want) in accepted {
            assert_eq!(route_key(raw).as_deref(), Some(want), "{raw}");
        }
        // `%2541` decodes once to `%41`, whose `%` is not allowed.
        let long = "k".repeat(101);
        let huge = "k".repeat(5000);
        for raw in [
            "",
            "%2e%2e",
            "%2E%2E",
            ".",
            "..",
            "%00",
            "%2F",
            "%2f",
            "%5C",
            "%FF",
            "%C3%A9",
            "%4",
            "%",
            "%zz",
            "%+4",
            "%-4",
            "% 4",
            "%2541",
            "'",
            "%27",
            "a/b",
            long.as_str(),
            huge.as_str(),
        ] {
            assert_eq!(route_key(raw), None, "{raw:.20}");
        }
    }

    #[test]
    fn a_key_matching_only_after_a_naive_decode_is_refused_by_the_router() {
        let dir = TempDir::new();
        let db = db(&dir);
        for key in ["a/b", "..", "a b'c", "x\u{0}y"] {
            put(&db, "p1", key, "Plan", "intake", 100, Some("t"));
        }
        db.execute("INSERT INTO decisions (repo, project_id, identifier, place, owner, at) VALUES (?1, 'p1', 'a/b', 'Plan', 'intake', 101)", [REPO]).unwrap();
        let app = app(&dir);
        assert_eq!(get(&app, "/api/issue/a%2Fb").0, 404);
        assert_eq!(get(&app, "/api/issue/a%2fb").0, 404);
        assert_eq!(get(&app, "/api/issue/%2e%2e").0, 404);
        assert_eq!(get(&app, "/api/issue/a%20b%27c").0, 404);
        assert_eq!(get(&app, "/api/issue/x%00y").0, 404);
    }

    #[test]
    fn unknown_routes_are_404_and_a_query_is_ignored() {
        let dir = TempDir::new();
        let app = app(&dir);
        for path in ["/", "/api", "/api/nothing", "/api/overview/extra", "/api/pipeline/", "/api/pipeline/a/b", "/api/line/cityloom", "/api/issue/"] {
            assert_eq!(get(&app, path).0, 404, "{path}");
        }
        assert_eq!(get(&app, "/api/overview?x=1").0, 200);
    }

    #[test]
    fn the_guard_runs_first() {
        let dir = TempDir::new();
        let app = app(&dir);
        let mut req = request("/api/overview");
        req.host = Some("evil.test".into());
        assert_eq!(app.handle(&req).status, 403);
    }

    fn post(app: &App, path: &str, body: &str) -> (u16, String) {
        let req = Req {
            method: "POST".into(),
            origin: Some("http://localhost:4321".into()),
            content_type: Some("application/json".into()),
            body: body.into(),
            ..request(path)
        };
        let resp = app.handle(&req);
        assert!(resp.headers.iter().any(|(k, v)| k == "Content-Type" && v == "application/json"), "{path}");
        (resp.status, String::from_utf8(resp.body).unwrap())
    }

    fn stored(db: &rusqlite::Connection) -> Vec<(String, bool, i64)> {
        db.prepare("SELECT project_id, paused, changed_at FROM project_pauses")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn post_pauses_a_project() {
        let dir = TempDir::new();
        let db = db(&dir);
        let app = app(&dir);
        assert_eq!(post(&app, "/api/project/p1/pause", r#"{"paused":true}"#), (200, r#"{"paused":true}"#.to_string()));
        assert_eq!(stored(&db), [("p1".to_string(), true, NOW)]);
        assert_eq!(get(&app, "/api/projects").1["projects"][0]["paused"], true);
        assert_eq!(post(&app, "/api/project/p1/pause", r#"{"paused":false}"#), (200, r#"{"paused":false}"#.to_string()));
        assert_eq!(get(&app, "/api/projects").1["projects"][0]["paused"], false);
    }

    #[test]
    fn what_the_projects_page_sends_is_what_the_server_takes() {
        let dir = TempDir::new();
        let db = db(&dir);
        catalog_project(&db, REPO, "id with spaces", "Cityloom", "odd", false);
        let app = app(&dir);
        // The page's own reading of the list gives the request its button makes.
        let button = |app: &App| {
            let mut feed = Feed::<Projects>::default();
            feed.apply(Ok(get(app, "/api/projects").1.to_string()), NOW);
            let groups = page(&feed).groups.unwrap();
            groups.into_iter().flat_map(|g| g.rows).find(|r| r.name == "odd").unwrap()
        };
        for action in ["Pause", "Resume"] {
            let row = button(&app);
            assert_eq!(row.action, action);
            assert_eq!(post(&app, &row.path, &row.body), (200, row.body.clone()), "{action}");
        }
        assert_eq!(button(&app).action, "Pause");
        assert_eq!(stored(&db), [("id with spaces".to_string(), false, NOW)]);
    }

    #[test]
    fn a_pause_decodes_the_id_and_ignores_a_query() {
        let dir = TempDir::new();
        let db = db(&dir);
        assert_eq!(post(&app(&dir), "/api/project/p%31/pause?x=1", r#"{"paused":true}"#).0, 200);
        assert_eq!(stored(&db), [("p1".to_string(), true, NOW)]);
    }

    #[test]
    fn a_pause_of_an_unknown_or_odd_id_is_404_and_writes_nothing() {
        let dir = TempDir::new();
        let db = db(&dir);
        let app = app(&dir);
        for id in ["p9", "", "..", "%00", "p1%27"] {
            assert_eq!(post(&app, &format!("/api/project/{id}/pause"), r#"{"paused":true}"#).0, 404, "{id}");
        }
        assert_eq!(stored(&db), []);
    }

    #[test]
    fn a_body_that_is_not_the_pause_state_is_400_and_writes_nothing() {
        let dir = TempDir::new();
        let db = db(&dir);
        let app = app(&dir);
        for body in
            ["", "not json", r#"{"paused":1,"x":2}"#, r#"{"paused":true,"x":2}"#, r#"{"paused":"true"}"#, "{}", "true", "[true]", r#"{"paused":true}{}"#]
        {
            assert_eq!(post(&app, "/api/project/p1/pause", body).0, 400, "{body}");
        }
        assert_eq!(stored(&db), []);
    }

    #[test]
    fn a_pause_without_a_database_says_how_to_make_one() {
        let dir = TempDir::new();
        let (status, body) = post(&app(&dir), "/api/project/p1/pause", r#"{"paused":true}"#);
        assert_eq!(status, 409, "{body}");
        assert!(
            body.contains(
                "start a `kiln-runtime` daemon of this version (upgrade and restart an older one); it records them after its first live run of a loop"
            ),
            "{body}"
        );
        assert!(!dir.db().exists());
    }

    #[test]
    fn a_pause_of_a_locked_store_is_503() {
        let dir = TempDir::new();
        let db = db(&dir);
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert_eq!(post(&app(&dir), "/api/project/p1/pause", r#"{"paused":true}"#), (503, r#"{"error":"store busy"}"#.to_string()));
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(stored(&db), []);
    }

    #[test]
    fn a_pause_of_an_unwritable_store_is_500_without_detail() {
        let dir = TempDir::new();
        std::fs::write(dir.db(), "this is not a database, and it is long enough to be read as one").unwrap();
        assert_eq!(post(&app(&dir), "/api/project/p1/pause", r#"{"paused":true}"#), (500, r#"{"error":"store unwritable"}"#.to_string()));
    }

    #[test]
    fn the_pause_path_has_nothing_to_get() {
        let dir = TempDir::new();
        let _db = db(&dir);
        assert_eq!(get(&app(&dir), "/api/project/p1/pause").0, 404);
    }

    #[test]
    fn busy_store_gives_503() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let app = app(&dir);
        for path in
            ["/api/overview", "/api/projects", "/api/pipeline", "/api/pipeline/Cityloom", "/api/issue/CLM-1", "/api/running", "/api/agent/CLM-1/implement/100"]
        {
            let resp = app.handle(&request(path));
            assert_eq!(resp.status, 503, "{path}");
            assert_eq!(String::from_utf8(resp.body).unwrap(), "{\"error\":\"store busy\"}");
        }
        db.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn an_unreadable_store_gives_500_without_detail() {
        let dir = TempDir::new();
        std::fs::write(dir.db(), "this is not a database, and it is long enough to be read as one").unwrap();
        let resp = app(&dir).handle(&request("/api/overview"));
        assert_eq!(resp.status, 500);
        assert_eq!(String::from_utf8(resp.body).unwrap(), "{\"error\":\"store unreadable\"}");
    }

    #[test]
    fn every_success_carries_the_newest_decision_time() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        put(&db, "p2", "CLM-2", "Plan", "intake", 9_900, None);
        let app = app(&dir);
        for path in ["/api/overview", "/api/pipeline/Cityloom", "/api/issue/CLM-1"] {
            let (status, body) = get(&app, path);
            assert_eq!(status, 200, "{path}");
            assert_eq!(body["fresh"], serde_json::json!({"as_of": 9900, "stale": false}), "{path}");
        }
    }
}
