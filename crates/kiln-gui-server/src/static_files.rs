//! Serves the built front end from a directory, never from outside it.

use std::path::{Path, PathBuf};

use crate::http::Resp;
use crate::router::error;

/// The file `path` names under `dir` (`/` is `index.html`), or a fixed 404.
pub fn static_response(dir: &Path, path: &str) -> Resp {
    match read(dir, path) {
        Some((body, content_type)) => Resp {
            status: 200,
            headers: vec![
                ("Content-Type".to_string(), content_type.to_string()),
                ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
                ("Cache-Control".to_string(), "no-cache".to_string()),
            ],
            body,
        },
        None => not_found(),
    }
}

fn not_found() -> Resp {
    error(404, "not found")
}

fn read(dir: &Path, path: &str) -> Option<(Vec<u8>, &'static str)> {
    let rel = relative(path)?;
    let root = dir.canonicalize().ok()?;
    // Canonicalizing resolves symlinks, so one that leads out of `root` fails the prefix test.
    let file = root.join(&rel).canonicalize().ok()?;
    if !file.starts_with(&root) || !file.is_file() {
        return None;
    }
    let body = std::fs::read(&file).ok()?;
    Some((body, content_type(&file)))
}

/// The decoded path under the directory, if it is made only of plain names.
fn relative(path: &str) -> Option<PathBuf> {
    let path = path.split('?').next().unwrap_or("");
    let decoded = decode(path)?;
    if decoded.contains(['\\', '\0']) {
        return None;
    }
    let rel = decoded.strip_prefix('/')?;
    if rel.is_empty() {
        return Some(PathBuf::from("index.html"));
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        // An empty part is a second slash (`//etc/passwd`), an absolute path in disguise.
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// Percent-decodes once; a bad escape or bytes that are not UTF-8 give `None`.
fn decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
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
    String::from_utf8(out).ok()
}

fn content_type(file: &Path) -> &'static str {
    match file.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdb::TempDir;

    /// `<tmp>/secret.txt` outside, `<tmp>/site/` served, with symlinks inside pointing out.
    fn site() -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(site.join("sub")).unwrap();
        std::fs::write(site.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(site.join("app.js"), "x").unwrap();
        std::fs::write(site.join("app.wasm"), [0u8, 97, 115, 109]).unwrap();
        std::fs::write(site.join("sub/a.css"), "b{}").unwrap();
        std::fs::write(site.join("blob.xyz"), "z").unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "TOP SECRET").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), site.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), site.join("up")).unwrap();
        (tmp, site)
    }

    fn header<'a>(r: &'a Resp, name: &str) -> Option<&'a str> {
        r.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn root_is_index_html_and_types_follow_the_extension() {
        let (_t, site) = site();
        let r = static_response(&site, "/");
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"<h1>hi</h1>");
        assert_eq!(header(&r, "Content-Type"), Some("text/html; charset=utf-8"));
        for (path, ty) in [
            ("/app.js", "text/javascript"),
            ("/app.wasm", "application/wasm"),
            ("/sub/a.css", "text/css"),
            ("/blob.xyz", "application/octet-stream"),
            ("/app.js?v=3", "text/javascript"),
        ] {
            let r = static_response(&site, path);
            assert_eq!(r.status, 200, "{path}");
            assert!(
                header(&r, "Content-Type").unwrap().starts_with(ty),
                "{path}"
            );
            assert_eq!(
                header(&r, "X-Content-Type-Options"),
                Some("nosniff"),
                "{path}"
            );
            assert_eq!(header(&r, "Cache-Control"), Some("no-cache"), "{path}");
        }
    }

    #[test]
    fn static_paths_cannot_escape_the_directory() {
        let (_t, site) = site();
        for path in [
            "/../secret.txt",
            "/..%2fsecret.txt",
            "/%2e%2e/secret.txt",
            "/%2E%2E/secret.txt",
            "/%252e%252e/secret.txt",
            "/..%2E/x",
            "/..%2E/secret.txt",
            "/%2e./secret.txt",
            "/sub/../../secret.txt",
            "/../Cargo.toml",
            "/%2e%2e/x",
            "//etc/passwd",
            "/%2fetc/passwd",
            "/etc/passwd",
            "/sub/%2e%2e/%2e%2e/secret.txt",
            "/..\\secret.txt",
            "/%5Csecret.txt",
            "/a%00b",
            "/%00",
            "/link.txt",
            "/up/secret.txt",
            "/%",
            "/%zz",
            "/%FF",
            "/missing.js",
            "/sub",
            "/sub/",
        ] {
            let r = static_response(&site, path);
            assert_eq!(r.status, 404, "{path}");
            assert_eq!(r.body, br#"{"error":"not found"}"#, "{path}");
        }
    }
}
