//! Stamps the binary with the commit it was built from, as `KILN_PROXY_VERSION`: the proxy reports it on `GET /health`,
//! the proxy image is tagged with it, and the daemon expects the image of the same commit.
//!
//! `KILN_COMMIT` wins when set (the image build has no `.git`; `build-proxy-image.sh` passes the commit in), then
//! `git rev-parse --short HEAD`, then the package version.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=KILN_COMMIT");
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let version = match std::env::var("KILN_COMMIT") {
        Ok(commit) if !commit.trim().is_empty() => commit.trim().to_string(),
        _ => git(&manifest_dir, &["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION")),
    };
    for file in head_files(&manifest_dir) {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    println!("cargo:rustc-env=KILN_PROXY_VERSION={version}");
}

/// The trimmed output of a git command run in `dir`, or `None` when git is missing or fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The files whose change moves `HEAD`: the checkout's own `HEAD`, and the branch it names with `packed-refs`, both of
/// which a linked worktree keeps in the common git folder. Only those that exist are listed.
fn head_files(dir: &Path) -> Vec<PathBuf> {
    let (Some(git_dir), Some(common_dir)) =
        (git(dir, &["rev-parse", "--path-format=absolute", "--git-dir"]), git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]))
    else {
        return vec![];
    };
    let (git_dir, common_dir) = (PathBuf::from(git_dir), PathBuf::from(common_dir));
    let head = git_dir.join("HEAD");
    let mut files = vec![head.clone(), common_dir.join("packed-refs")];
    if let Some(branch) = std::fs::read_to_string(&head).ok().and_then(|h| h.strip_prefix("ref: ").map(|r| r.trim().to_string())) {
        files.push(common_dir.join(branch));
    }
    files.retain(|f| f.exists());
    files
}
