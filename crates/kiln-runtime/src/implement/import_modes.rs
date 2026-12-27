//! What the host adds to `crate::implement::import_check` for the red and green import modes: the old and new content of a
//! path, read from the host's own repository (never from a station's clone, and nothing from it is run), the plan's
//! `## Dependencies` section, and which paths are dependency files.
//! The rules themselves are in `implement::import_check` and `implement::import_rules`.

use crate::implement::import_check::{RawEntry, glob, is_build_file};
use crate::implement::starlark_text::is_string_entry_change;

use crate::git::host::GitHost;

/// The most of one file's old or new content the host reads to judge a red change. A source file over it cannot be
/// proved to be stubs only, so the red import refuses it (it is far above any source file of the project).
const MAX_CONTENT: u64 = 512 * 1024;

const NO_FILE: &str = "000000";

/// The text of the plan's `## Dependencies` section: after that heading line up to the next `## ` heading (or the end).
/// Empty when the plan has no such section, which names no file.
pub fn dependencies_section(plan: &str) -> String {
    let mut lines = plan.lines().skip_while(|l| l.trim_end() != "## Dependencies").skip(1);
    let mut section = String::new();
    for line in lines.by_ref().take_while(|l| !l.starts_with("## ")) {
        section.push_str(line);
        section.push('\n');
    }
    section
}

/// A file that says what the code depends on, which the implementer changes only as the plan says: Bazel's build files,
/// its third-party crates and their locks, and npm's.
///
/// `check_green_extras` compares at the level of paths. `build_file_faults` reads what changes in a build file; the
/// content of the others is judged by the checked fetch.
pub fn is_dependency_file(path: &str) -> bool {
    is_build_file(path)
        || matches!(path, "third_party/crates.MODULE.bazel" | "MODULE.bazel.lock")
        || glob("third_party/*.lock", path)
        || matches!(path.rsplit('/').next(), Some("package.json" | "package-lock.json"))
}

/// The content of `path` before (at `from`) and after (at `to`) the change; empty for the side where the file is absent. Errors
/// (too large, binary or not UTF-8, unreadable) are words for the refusal.
pub fn read_change(git: &GitHost, entries: &[RawEntry], from: &str, to: &str, path: &str) -> Result<(String, String), String> {
    let entry = entries.iter().find(|e| e.path == path).ok_or_else(|| "it is not in the change".to_string())?;
    let side = |rev: &str, mode: &str| -> Result<String, String> {
        if mode == NO_FILE {
            return Ok(String::new());
        }
        let size = git.blob_size(rev, path).map_err(|e| e.to_string())?;
        if size > MAX_CONTENT {
            return Err(format!("it is {size} bytes, over the {MAX_CONTENT} the host reads to judge a change"));
        }
        git.blob_text(rev, path).map_err(|e| e.to_string())
    };
    Ok((side(from, &entry.old_mode)?, side(to, &entry.new_mode)?))
}

/// Why the build files of the change are more than changes to the entries of their dependency lists. One that cannot be
/// read is refused with its reason.
pub fn build_file_faults(git: &GitHost, entries: &[RawEntry], from: &str, to: &str) -> Vec<String> {
    let judge = |entry: &RawEntry| {
        if entry.old_mode == NO_FILE || entry.new_mode == NO_FILE {
            return Some("the implementer may not add or remove a build file".to_string());
        }
        match read_change(git, entries, from, to, &entry.path) {
            Ok((old, new)) if is_string_entry_change(&old, &new) => None,
            Ok(_) => Some("changed beyond the entries of a dependency list, one string to a line".to_string()),
            Err(why) => Some(why),
        }
    };
    entries.iter().filter(|e| is_build_file(&e.path)).filter_map(|e| Some(format!("{}: {}", e.path, judge(e)?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_files_are_bazels_and_npms() {
        for path in [
            "BUILD.bazel",
            "crates/a/BUILD.bazel",
            "crates/a/BUILD",
            "crates/a/Build.Bazel",
            "third_party/crates.MODULE.bazel",
            "third_party/crates.lock",
            "third_party/crates_web.lock",
            "MODULE.bazel.lock",
            "website/package.json",
            "tests/e2e/package-lock.json",
        ] {
            assert!(is_dependency_file(path), "{path}");
        }
        for path in ["Cargo.toml", "Cargo.lock", "third_party/sub/x.lock", "x/crates.MODULE.bazel", "src/lib.rs", "docs/package.json.md", "a/BUILD.bazel.bak"] {
            assert!(!is_dependency_file(path), "{path}");
        }
    }
}
