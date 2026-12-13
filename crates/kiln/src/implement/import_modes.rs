//! What the host adds to `kiln_core::import_check` for the red and green import modes: the old and new content of a
//! path, read from the host's own repository (never from a station's clone, and nothing from it is run), the plan's
//! `## Dependencies` section, and which paths are manifests or locks. The rules themselves are in kiln-core.

use kiln_core::import_check::RawEntry;
use kiln_core::import_rules::VERSION_MANIFEST;

use crate::git::host::GitHost;

/// The most of one file's old or new content the host reads to judge a red change. A source file over it cannot be
/// proved to be stubs only, so the red import refuses it (it is far above any source file of the project).
const MAX_CONTENT: u64 = 512 * 1024;

const NO_FILE: &str = "000000";

/// The text of the plan's `## Dependencies` section: after that heading line up to the next `## ` heading (or the end).
/// Empty when the plan has no such section, which names no manifest.
pub fn dependencies_section(plan: &str) -> String {
    let mut lines = plan
        .lines()
        .skip_while(|l| l.trim_end() != "## Dependencies")
        .skip(1);
    let mut section = String::new();
    for line in lines.by_ref().take_while(|l| !l.starts_with("## ")) {
        section.push_str(line);
        section.push('\n');
    }
    section
}

/// A dependency manifest or lock file (Rust and npm), wherever it is in the tree.
///
/// `check_green_extras` compares at the level of paths: a manifest is allowed when the plan names it. Whether the
/// dependencies it adds are the ones the plan names, by crate or package name, is not compared here (a later step may
/// read the added lines of the manifest against the section's names).
pub fn is_manifest_or_lock(path: &str) -> bool {
    matches!(
        path.rsplit('/').next(),
        Some(
            "Cargo.toml"
                | "Cargo.lock"
                | "package.json"
                | "package-lock.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
        )
    )
}

/// The value of the `version` key of the `[package]` table, as written (whitespace around `=` ignored).
fn package_version(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "version"
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// The content of `path` before (at `from`) and after (at `to`) the change; empty for the side where the file is absent. Errors
/// (too large, binary or not UTF-8, unreadable) are words for the refusal.
pub fn read_change(
    git: &GitHost,
    entries: &[RawEntry],
    from: &str,
    to: &str,
    path: &str,
) -> Result<(String, String), String> {
    let entry = entries
        .iter()
        .find(|e| e.path == path)
        .ok_or_else(|| "it is not in the change".to_string())?;
    let side = |rev: &str, mode: &str| -> Result<String, String> {
        if mode == NO_FILE {
            return Ok(String::new());
        }
        let size = git.blob_size(rev, path).map_err(|e| e.to_string())?;
        if size > MAX_CONTENT {
            return Err(format!(
                "it is {size} bytes, over the {MAX_CONTENT} the host reads to judge a change"
            ));
        }
        git.blob_text(rev, path).map_err(|e| e.to_string())
    };
    Ok((side(from, &entry.old_mode)?, side(to, &entry.new_mode)?))
}

/// Whether the change moves the `version` of the editor's manifest: false when it is not in the change. A manifest that
/// cannot be read is an error with its reason (the caller refuses on it), never a pass.
pub fn version_line_changed(
    git: &GitHost,
    entries: &[RawEntry],
    from: &str,
    to: &str,
) -> Result<bool, String> {
    if !entries.iter().any(|e| e.path == VERSION_MANIFEST) {
        return Ok(false);
    }
    let (old, new) = read_change(git, entries, from, to, VERSION_MANIFEST)
        .map_err(|why| format!("{VERSION_MANIFEST}: {why}"))?;
    Ok(package_version(&old) != package_version(&new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_version_is_the_one_of_the_package_table() {
        let manifest =
            "[package]\nname = \"x\"\nversion = \"0.37.0\"\n\n[dependencies]\nversion = \"9\"\n";
        assert_eq!(package_version(manifest).as_deref(), Some("\"0.37.0\""));
        assert_eq!(
            package_version("[package]\nversion=\"1\"\n"),
            package_version("[package]\n version = \"1\"\n")
        );
        assert_eq!(package_version("[dependencies]\nversion = \"9\"\n"), None);
        assert_eq!(package_version(""), None);
    }

    #[test]
    fn manifests_and_locks_are_found_by_file_name_anywhere() {
        for path in [
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "Cargo.lock",
            "website/package.json",
            "website/package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
        ] {
            assert!(is_manifest_or_lock(path), "{path}");
        }
        for path in [
            "src/Cargo.toml.bak",
            "docs/package.json.md",
            "src/lib.rs",
            "Cargo",
        ] {
            assert!(!is_manifest_or_lock(path), "{path}");
        }
    }
}
