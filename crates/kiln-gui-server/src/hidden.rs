//! The hidden-test details endpoint: the judge's private report on a handed-back issue.
//!
//! The report is read from a `HiddenSource` and shown only to a request that presents the
//! separate bearer token, read from a file at start-up. Every response of this route carries
//! `Cache-Control: no-store`. The server logs no request data.

use std::fmt;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::http::{Req, Resp};
use crate::router::{App, error, json, route_key};

/// Where hidden-test reports come from.
pub trait HiddenSource: Send + Sync {
    /// The report on `key`, if there is one.
    fn report(&self, key: &str) -> Option<String>;

    /// Whether a report on `key` exists, without reading it into a response.
    fn available(&self, _key: &str) -> bool {
        false
    }
}

/// No hidden-test source is wired in.
pub struct Unavailable;

impl HiddenSource for Unavailable {
    fn report(&self, _key: &str) -> Option<String> {
        None
    }
}

/// The bearer token. It never prints itself.
pub struct Token(Vec<u8>);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

impl Token {
    /// Whether `presented` equals the token, comparing every byte of the longer of the two.
    pub fn matches(&self, presented: &str) -> bool {
        let (a, b) = (self.0.as_slice(), presented.as_bytes());
        // Fold every difference, including in length, into one byte; no early exit.
        let mut diff = a.len() ^ b.len();
        for i in 0..a.len().max(b.len()) {
            diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
        }
        diff == 0
    }

    #[cfg(test)]
    pub(crate) fn for_test(text: &str) -> Token {
        Token(text.as_bytes().to_vec())
    }
}

/// Why the token file was not accepted. None of these carries the token.
#[derive(Debug, PartialEq, Eq)]
pub enum TokenError {
    /// There is no file at that path.
    Missing,
    /// It is not a regular file, or could not be read as text.
    Unreadable,
    /// A group or other permission bit is set.
    TooPermissive,
    /// It holds nothing, or only whitespace (after one trailing newline is dropped).
    Empty,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TokenError::Missing => "the hidden-test token file does not exist",
            TokenError::Unreadable => "the hidden-test token file is not a readable regular file",
            TokenError::TooPermissive => {
                "the hidden-test token file must not be accessible to group or others (mode 0600)"
            }
            TokenError::Empty => "the hidden-test token file is empty",
        })
    }
}

impl std::error::Error for TokenError {}

/// Reads the token from `path`: a regular file with no group or other permission, not empty.
pub fn load_token(path: &Path) -> Result<Token, TokenError> {
    let mut file = std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            TokenError::Missing
        } else {
            TokenError::Unreadable
        }
    })?;
    // The mode of the opened file, so it cannot change between the check and the read.
    let meta = file.metadata().map_err(|_| TokenError::Unreadable)?;
    if !meta.is_file() {
        return Err(TokenError::Unreadable);
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(TokenError::TooPermissive);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| TokenError::Unreadable)?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    if text.trim().is_empty() {
        return Err(TokenError::Empty);
    }
    Ok(Token(text.as_bytes().to_vec()))
}

/// Answers `GET /api/issue/{raw}/hidden-tests`.
pub(crate) fn respond(app: &App, raw: &str, req: &Req) -> Resp {
    let mut resp = answer(app, raw, req);
    resp.headers
        .push(("Cache-Control".to_string(), "no-store".to_string()));
    resp
}

fn answer(app: &App, raw: &str, req: &Req) -> Resp {
    let Some(key) = route_key(raw) else {
        return error(404, "not found");
    };
    // With no token the route does not exist; nothing says whether one was ever set.
    let Some(token) = &app.hidden_token else {
        return error(404, "not available");
    };
    let presented = req
        .authorization
        .as_deref()
        .and_then(|v| v.strip_prefix("Bearer "));
    if !presented.is_some_and(|p| token.matches(p)) {
        let mut resp = error(401, "token required");
        resp.headers
            .push(("WWW-Authenticate".to_string(), "Bearer".to_string()));
        return resp;
    }
    match app.hidden.report(&key) {
        Some(report) => json(
            200,
            serde_json::to_vec(&serde_json::json!({ "report": report })).unwrap_or_default(),
        ),
        None => error(404, "no report"),
    }
}

#[cfg(test)]
pub(crate) struct Fixed {
    key: String,
    report: String,
}

#[cfg(test)]
impl Fixed {
    pub(crate) fn new(key: &str, report: &str) -> Fixed {
        Fixed {
            key: key.into(),
            report: report.into(),
        }
    }
}

#[cfg(test)]
impl HiddenSource for Fixed {
    fn report(&self, key: &str) -> Option<String> {
        (key == self.key).then(|| self.report.clone())
    }

    fn available(&self, key: &str) -> bool {
        key == self.key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::support::*;
    use crate::testdb::TempDir;

    const TOKEN: &str = "s3cret-token-value";
    const MARKER: &str = "HIDDEN-MARKER-7f3";

    fn with_auth(path: &str, value: Option<&str>) -> Req {
        let mut r = request(path);
        r.authorization = value.map(Into::into);
        r
    }

    fn header<'a>(resp: &'a Resp, name: &str) -> Option<&'a str> {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn fixture(dir: &TempDir) -> App {
        let db = db(dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        put(&db, "p1", "CLM-2", "Plan", "intake", 100, None);
        app(dir)
            .with_hidden(Box::new(Fixed::new("CLM-1", MARKER)))
            .with_hidden_token(Token::for_test(TOKEN))
    }

    fn token_file(dir: &TempDir, name: &str, mode: u32, content: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn no_token_or_wrong_token_is_401() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let right = format!("Bearer {TOKEN}");
        let wrong = [
            "Bearer nope",
            "Bearer ",
            "Bearer",
            "bearer s3cret-token-value x",
            TOKEN,
            "Basic czNjcmV0",
            "",
            &format!("Bearer {TOKEN} "),
            &format!("Bearer {}", &TOKEN[..5]),
        ];
        let mut cases: Vec<Option<&str>> = vec![None];
        cases.extend(wrong.iter().map(|w| Some(*w)));
        for auth in cases {
            let resp = app.handle(&with_auth("/api/issue/CLM-1/hidden-tests", auth));
            assert_eq!(resp.status, 401, "{auth:?}");
            assert_eq!(
                String::from_utf8(resp.body.clone()).unwrap(),
                "{\"error\":\"token required\"}"
            );
            assert_eq!(header(&resp, "WWW-Authenticate"), Some("Bearer"));
            assert_eq!(header(&resp, "Cache-Control"), Some("no-store"));
        }
        assert_eq!(
            app.handle(&with_auth("/api/issue/CLM-1/hidden-tests", Some(&right)))
                .status,
            200
        );
    }

    #[test]
    fn a_right_token_returns_the_report_with_no_store() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let resp = app.handle(&with_auth(
            "/api/issue/CLM-1/hidden-tests",
            Some(&format!("Bearer {TOKEN}")),
        ));
        assert_eq!(resp.status, 200);
        assert_eq!(header(&resp, "Cache-Control"), Some("no-store"));
        assert_eq!(header(&resp, "Content-Type"), Some("application/json"));
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body, serde_json::json!({ "report": MARKER }));
    }

    #[test]
    fn a_source_with_no_report_is_404_even_with_the_token() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let resp = app.handle(&with_auth(
            "/api/issue/CLM-2/hidden-tests",
            Some(&format!("Bearer {TOKEN}")),
        ));
        assert_eq!(resp.status, 404);
        assert_eq!(
            String::from_utf8(resp.body.clone()).unwrap(),
            "{\"error\":\"no report\"}"
        );
        assert_eq!(header(&resp, "Cache-Control"), Some("no-store"));
        // Without the token it is still 401: the answer does not tell whether a report exists.
        assert_eq!(app_status(&app, "/api/issue/CLM-2/hidden-tests", None), 401);
    }

    fn app_status(app: &App, path: &str, auth: Option<&str>) -> u16 {
        app.handle(&with_auth(path, auth)).status
    }

    #[test]
    fn with_no_token_configured_the_route_is_404_and_reveals_nothing() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "Plan", "intake", 100, None);
        let app = app(&dir).with_hidden(Box::new(Fixed::new("CLM-1", MARKER)));
        for auth in [None, Some("Bearer anything")] {
            let resp = app.handle(&with_auth("/api/issue/CLM-1/hidden-tests", auth));
            assert_eq!(resp.status, 404);
            assert_eq!(
                String::from_utf8(resp.body.clone()).unwrap(),
                "{\"error\":\"not available\"}"
            );
            assert_eq!(header(&resp, "Cache-Control"), Some("no-store"));
            assert!(header(&resp, "WWW-Authenticate").is_none());
        }
    }

    #[test]
    fn a_bad_key_is_404_with_no_store() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        for key in ["..", "%2e%2e", "a%2Fb", "%00", "%27"] {
            let resp = app.handle(&with_auth(
                &format!("/api/issue/{key}/hidden-tests"),
                Some(&format!("Bearer {TOKEN}")),
            ));
            assert_eq!(resp.status, 404, "{key}");
            assert_eq!(header(&resp, "Cache-Control"), Some("no-store"), "{key}");
        }
    }

    #[test]
    fn only_get_reaches_the_route() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let mut req = with_auth(
            "/api/issue/CLM-1/hidden-tests",
            Some(&format!("Bearer {TOKEN}")),
        );
        req.method = "POST".into();
        assert_eq!(app.handle(&req).status, 405);
    }

    #[test]
    fn matches_is_exact() {
        let t = Token::for_test("abc");
        assert!(t.matches("abc"));
        for no in [
            "abd",
            "ab",
            "abcd",
            "",
            "ABC",
            "abc\n",
            "\u{e9}bc",
            "abc\u{e9}",
            "xbc",
        ] {
            assert!(!t.matches(no), "{no:?}");
        }
        let u = Token::for_test("t\u{f6}ken-\u{1f510}");
        assert!(u.matches("t\u{f6}ken-\u{1f510}"));
        assert!(!u.matches("token-\u{1f510}"));
        assert!(!u.matches("t\u{f6}ken-"));
        assert!(!Token::for_test("").matches("a"));
    }

    #[test]
    fn a_wide_token_file_is_refused() {
        let dir = TempDir::new();
        for mode in [0o644, 0o640, 0o604, 0o660, 0o666, 0o601, 0o710] {
            let path = token_file(&dir, &format!("t{mode:o}"), mode, "abc\n");
            assert_eq!(
                load_token(&path).err(),
                Some(TokenError::TooPermissive),
                "{mode:o}"
            );
        }
        for mode in [0o600, 0o400] {
            let path = token_file(&dir, &format!("ok{mode:o}"), mode, "abc\n");
            let token = load_token(&path).unwrap_or_else(|e| panic!("{mode:o}: {e}"));
            assert!(token.matches("abc"), "one trailing newline is dropped");
        }
    }

    #[test]
    fn the_token_file_is_trimmed_by_one_newline_only_and_must_not_be_empty() {
        let dir = TempDir::new();
        let t = load_token(&token_file(&dir, "a", 0o600, "abc\n\n")).unwrap();
        assert!(t.matches("abc\n"));
        let t = load_token(&token_file(&dir, "b", 0o600, "abc")).unwrap();
        assert!(t.matches("abc"));
        assert_eq!(
            load_token(&token_file(&dir, "c", 0o600, "")).err(),
            Some(TokenError::Empty)
        );
        assert_eq!(
            load_token(&token_file(&dir, "d", 0o600, "\n")).err(),
            Some(TokenError::Empty)
        );
        // Only whitespace after the one trailing newline is gone: no usable token.
        for (name, content) in [
            ("e", "   \n"),
            ("f", "\t"),
            ("g", "\n\n"),
            ("h", " \r\n"),
            ("i", "  "),
        ] {
            assert_eq!(
                load_token(&token_file(&dir, name, 0o600, content)).err(),
                Some(TokenError::Empty),
                "{content:?}"
            );
        }
        // A token with inner or edge whitespace is otherwise kept as written.
        assert!(
            load_token(&token_file(&dir, "j", 0o600, " a b \n"))
                .unwrap()
                .matches(" a b ")
        );
    }

    #[test]
    fn a_missing_or_non_file_token_path_is_a_distinct_error() {
        let dir = TempDir::new();
        assert_eq!(
            load_token(&dir.path().join("nope")).err(),
            Some(TokenError::Missing)
        );
        assert_eq!(load_token(dir.path()).err(), Some(TokenError::Unreadable));
        let bin = dir.path().join("bin");
        std::fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_token(&bin).err(), Some(TokenError::Unreadable));
    }

    #[test]
    fn token_and_errors_print_no_secret() {
        let dir = TempDir::new();
        let token = load_token(&token_file(&dir, "a", 0o600, "very-secret-value\n")).unwrap();
        assert_eq!(format!("{token:?}"), "Token(<redacted>)");
        assert_eq!(format!("{token:#?}"), "Token(<redacted>)");
        for e in [
            TokenError::Missing,
            TokenError::Unreadable,
            TokenError::TooPermissive,
            TokenError::Empty,
        ] {
            assert!(!format!("{e} {e:?}").contains("very-secret"));
        }
    }

    #[test]
    fn the_report_never_appears_elsewhere() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let paths = [
            "/api/overview",
            "/api/line/cityloom",
            "/api/issue/CLM-1",
            "/api/issue/CLM-2",
            "/api/attention",
            "/api/morning",
            "/api/health",
        ];
        let bearer = format!("Bearer {TOKEN}");
        for path in paths {
            for auth in [None, Some(bearer.as_str())] {
                let resp = app.handle(&with_auth(path, auth));
                assert_eq!(resp.status, 200, "{path}");
                assert!(
                    !String::from_utf8_lossy(&resp.body).contains(MARKER),
                    "{path} body"
                );
                assert!(
                    resp.headers
                        .iter()
                        .all(|(k, v)| !k.contains(MARKER) && !v.contains(MARKER)),
                    "{path} headers"
                );
            }
        }
        // The hidden endpoint for another key, with and without the token.
        for auth in [None, Some(bearer.as_str())] {
            let resp = app.handle(&with_auth("/api/issue/CLM-2/hidden-tests", auth));
            assert!(!String::from_utf8_lossy(&resp.body).contains(MARKER));
            assert!(
                resp.headers
                    .iter()
                    .all(|(k, v)| !k.contains(MARKER) && !v.contains(MARKER))
            );
        }
        // The issue says a token is needed, and nothing more.
        let (_, issue) = get(&app, "/api/issue/CLM-1");
        assert_eq!(issue["hidden_tests"], "NeedsToken");
    }

    #[test]
    fn the_token_never_appears_in_any_response_or_in_the_log_output() {
        let dir = TempDir::new();
        let app = fixture(&dir);
        let right = format!("Bearer {TOKEN}");
        let wrong = "Bearer wrong-token-value";
        let paths = [
            "/api/overview",
            "/api/line/cityloom",
            "/api/issue/CLM-1",
            "/api/issue/CLM-2",
            "/api/attention",
            "/api/morning",
            "/api/health",
            "/api/issue/CLM-1/hidden-tests",
            "/api/issue/CLM-2/hidden-tests",
            "/api/issue/../hidden-tests",
            "/api/nothing",
        ];
        for path in paths {
            for auth in [None, Some(right.as_str()), Some(wrong)] {
                let resp = app.handle(&with_auth(path, auth));
                let body = String::from_utf8_lossy(&resp.body).into_owned();
                let headers: String = resp
                    .headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}\n"))
                    .collect();
                for secret in [TOKEN, "wrong-token-value", right.as_str(), wrong] {
                    assert!(!body.contains(secret), "{path} body leaks");
                    assert!(!headers.contains(secret), "{path} headers leak");
                }
            }
        }
    }

    /// The limit: this finds the logging macros and crates by their text in the sources of this
    /// crate. It cannot see a dependency that logs, nor a logger reached by another name.
    #[test]
    fn the_server_has_no_logging_of_request_data() {
        let forbidden = [
            ["print", "ln!"].concat(),
            ["eprint", "ln!"].concat(),
            ["eprint", "!"].concat(),
            ["print", "!"].concat(),
            ["db", "g!"].concat(),
            ["lo", "g::"].concat(),
            ["trac", "ing::"].concat(),
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.clone()];
        let mut scanned = 0;
        while let Some(dir) = files.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    scanned += 1;
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (n, line) in text.lines().enumerate() {
                        for bad in &forbidden {
                            let found = line.match_indices(bad.as_str()).any(|(i, _)| {
                                !line[..i]
                                    .chars()
                                    .next_back()
                                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
                            });
                            assert!(!found, "{}:{} uses {bad}", path.display(), n + 1);
                        }
                    }
                }
            }
        }
        assert!(scanned >= 8, "scanned only {scanned} files");
    }
}
