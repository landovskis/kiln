//! What may leave a sandbox as commits: the path predicates ported from `gate.py` and the rules of the import.
//!
//! The import is a path barrier only. The content of a changed file (`#[cfg(test)]` code in an ordinary file, say) is
//! for `gate.py docs` and `gate.py tests` to judge.

use std::cell::OnceCell;
use std::collections::HashSet;

use regex::Regex;

use kiln_core::record::Flow;

#[cfg(test)]
use crate::implement::import_rules::is_stub_diff;

/// Only the test-writer writes these (`gate.py` `TEST_FILES`).
pub const TEST_FILES: &[&str] =
    &["**/tests.rs", "*/**/tests/**", "tests/e2e/tests/**", "tests/e2e/fixtures/**", "tests/e2e/tiers.json", "scripts/ci/spec-map.json"];

/// What the implementer may not change either (`gate.py` `GUARDED`): the test files and the checks.
pub const GUARDED: &[&str] = &[
    "**/tests.rs",
    "*/**/tests/**",
    "tests/e2e/tests/**",
    "tests/e2e/fixtures/**",
    "tests/e2e/tiers.json",
    "scripts/ci/spec-map.json",
    ".github/**",
    "scripts/**",
    ".claude/**",
    ".kiln/**",
    "bazel/**",
    ".bazelrc",
    ".bazelversion",
    ".bazelignore",
    "REPO.bazel",
    "user.bazelrc",
    "MODULE.bazel",
    "third_party/BUILD.bazel",
    "tools/**",
    "justfile",
    "tests/e2e/playwright.config.ts",
    "crates/cityloom_editor/src/*_guard.rs",
    "crates/cityloom_editor/src/guard_sources.rs",
    "crates/cityloom_shared/src/shared/contrast.rs",
];

/// The documentation site's configuration, code and dependencies (`gate.py` `SITE_CONFIGURATION`).
pub const SITE_CONFIGURATION: &[&str] =
    &["website/docusaurus.config.ts", "website/package.json", "website/package-lock.json", "website/tsconfig.json", "website/src/**"];

/// The paths of the first rule of `scripts/ci/spec-map.json`, the one marked `docs`: documentation as CI counts it.
pub const DOCUMENTATION: &[&str] = &["website/**", "docs/**", "**/*.md", "LICENSE*"];

/// `gate.py`'s (`ci_changes.py`'s) `glob`: `**` crosses folders (`**/` may be empty), `*` and `?` stay inside one.
pub fn glob(pattern: &str, path: &str) -> bool {
    let mut out = String::from("^(?:");
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("**/") {
            out.push_str("(?:.*/)?");
            rest = r;
        } else if let Some(r) = rest.strip_prefix("**") {
            out.push_str("(?s:.*)");
            rest = r;
        } else if let Some(r) = rest.strip_prefix('*') {
            out.push_str("[^/]*");
            rest = r;
        } else if let Some(r) = rest.strip_prefix('?') {
            out.push_str("[^/]");
            rest = r;
        } else {
            let c = rest.chars().next().unwrap_or_default();
            out.push_str(&regex::escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    out.push_str(")$");
    // The pattern is escaped, so it always compiles; if it ever did not, panicking fails closed.
    Regex::new(&out).expect("a glob translates to a valid regular expression").is_match(path)
}

fn any_glob(patterns: &[&str], path: &str) -> bool {
    patterns.iter().any(|p| glob(p, path))
}

pub fn is_test_file(path: &str) -> bool {
    any_glob(TEST_FILES, path)
}

pub fn is_guarded(path: &str) -> bool {
    any_glob(GUARDED, path)
}

pub fn is_documentation(path: &str) -> bool {
    any_glob(DOCUMENTATION, path)
}

/// Whether a path is a check but for the case of its letters: `repo.bazel` is read as `REPO.bazel` on a file system that
/// ignores case, and lowercasing the path alone does not find a pattern that has capitals.
fn is_check_by_another_case(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    !is_check(path) && GUARDED.iter().filter(|p| !TEST_FILES.contains(p)).any(|p| glob(&p.to_ascii_lowercase(), &lower))
}

fn is_site_configuration(path: &str) -> bool {
    any_glob(SITE_CONFIGURATION, path)
}

/// Guarded files the red commit may add to, and only add to (`gate.py` `RED_ADDITIONS`; `test-writer.md` step 2: the
/// slices' dependencies and the tables the new code's guards need, and the feature list a new test file goes in): the
/// caller proves the additions with `stub_only`.
pub const RED_ADDITIONS: &[&str] =
    &["bazel/slices.bzl", "crates/cityloom_editor/src/dependency_guard.rs", "crates/cityloom_editor/src/i18n_guard.rs", "scripts/ci/features.json"];

/// A file that makes its folder a package of Bazel's, and says what is built there; by any case, since the host's file
/// system may ignore it.
pub fn is_build_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case("BUILD.bazel") || name.eq_ignore_ascii_case("BUILD")
}

/// A Fluent resource of a slice: a new message goes in both languages, additions only.
fn is_fluent_resource(path: &str) -> bool {
    glob("crates/**/i18n/*.ftl", path)
}

/// A guarded path that is not a test file: a check or the factory's own file.
fn is_check(path: &str) -> bool {
    GUARDED.iter().filter(|p| !TEST_FILES.contains(p)).any(|p| glob(p, path))
}

/// One line of `git diff --raw -z --no-renames`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub old_mode: String,
    pub new_mode: String,
    pub status: char,
    pub path: String,
}

/// Parse `git diff --raw -z --no-renames`: `:<old mode> <new mode> <old sha> <new sha> <status> NUL <path> NUL` per file.
pub fn parse_raw_diff(z: &[u8]) -> Result<Vec<RawEntry>, String> {
    if z.last().is_some_and(|b| *b != 0) {
        return Err("the raw diff is cut short: it does not end in NUL".into());
    }
    let mut parts: Vec<&[u8]> = z.split(|b| *b == 0).collect();
    if parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    if !parts.len().is_multiple_of(2) {
        return Err("the raw diff ends in the middle of an entry".into());
    }
    let mut entries = Vec::new();
    for pair in parts.chunks(2) {
        let meta = std::str::from_utf8(pair[0]).map_err(|_| "a raw diff header is not UTF-8")?;
        let path = std::str::from_utf8(pair[1]).map_err(|_| "a path of the raw diff is not UTF-8")?.to_string();
        let fields: Vec<&str> = meta.strip_prefix(':').ok_or_else(|| format!("a raw diff header does not start with ':': {meta:?}"))?.split(' ').collect();
        let [old_mode, new_mode, _old_sha, _new_sha, status] = fields[..] else {
            return Err(format!("a raw diff header has the wrong fields: {meta:?}"));
        };
        let mut chars = status.chars();
        let (Some(status), None) = (chars.next(), chars.next()) else {
            return Err(format!("a raw diff status is not one letter: {status:?}"));
        };
        if !status.is_ascii_uppercase() {
            return Err(format!("a raw diff status is not a letter: {status:?}"));
        }
        for mode in [old_mode, new_mode] {
            if mode.len() != 6 || !mode.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
                return Err(format!("a raw diff mode is not six octal digits: {mode:?}"));
            }
        }
        entries.push(RawEntry { old_mode: old_mode.into(), new_mode: new_mode.into(), status, path });
    }
    Ok(entries)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLimits {
    pub max_bytes: u64,
    pub max_files: usize,
}

const ABSENT: &str = "000000";

/// Why a path cannot be taken from a sandbox at all, whatever the flow.
fn bad_path(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        Some("is empty")
    } else if path.starts_with('/') {
        Some("is absolute")
    } else if !path.is_ascii() {
        Some("is non-ASCII (no tracked path is, and a case-insensitive worktree may fold it onto another)")
    } else if path.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        Some("is quoted or holds a backslash or a control character")
    } else if path.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c.eq_ignore_ascii_case(".git")) {
        Some("leaves the repository or names .git, or has an empty part")
    } else {
        None
    }
}

/// What a station's commits are held to: the three flows of `gate.py`, the code flow split into its red and green
/// halves (the test-writer's commits, then the implementer's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Docs,
    Tests,
    Red,
    Green,
}

impl Mode {
    /// The mode of a flow that has exactly one. `Flow::Code` has two (`Red` for the test-writer, `Green` for the
    /// implementer), so it has none here: the caller says which station it is importing from. `None` never becomes a
    /// default, so a code-flow call that forgot to choose cannot be taken for the more permissive half.
    pub fn of(flow: Flow) -> Option<Mode> {
        match flow {
            Flow::Docs => Some(Mode::Docs),
            Flow::Tests => Some(Mode::Tests),
            Flow::Code => None,
        }
    }
}

/// The whole rule for one path in one mode, in `gate.py`'s order (`docs`, `_only_tests`); `None` accepts it.
/// `stub_only(path)` is the caller's proof that the change to a source file is stubs and nothing else (red only).
fn decide(mode: Mode, path: &str, deleted: bool, stub_only: &dyn Fn(&str) -> bool) -> Option<&'static str> {
    match mode {
        Mode::Red => {
            let lower = path.to_ascii_lowercase();
            if is_crate_named_tests(&lower) {
                Some("a crate named `tests`, whose files would pass as tests, which the red commit may not do")
            } else if any_glob(
                &[
                    "crates/**/src/bin/tests.rs",
                    "crates/**/src/bin/tests/**",
                    "crates/**/examples/tests.rs",
                    "crates/**/examples/tests/**",
                    "crates/**/benches/tests.rs",
                    "crates/**/benches/tests/**",
                ],
                &lower,
            ) {
                Some("a program named `tests`, which is built as any other program is, which the red commit may not do")
            } else if is_build_script(path) {
                Some("a build script, which runs when the crate is built, which the red commit may not add or change")
            } else if is_build_file(path) && !is_check(path) {
                // Before the test files: a build file in a tests folder is no test.
                if deleted {
                    Some("a build file, which the red commit may add to but not delete")
                } else if stub_only(path) {
                    None
                } else {
                    Some("a build file changed beyond added dependencies on crates of this repository, which the red commit may only add")
                }
            } else if TEST_FILES.contains(&path) {
                deleted.then_some("a test file, which the red commit may add to but not delete")
            } else if RED_ADDITIONS.contains(&path) || is_fluent_resource(path) {
                if deleted {
                    Some("a guard table, slice list, feature list or message file, which the red commit may add to but not delete")
                } else if stub_only(path) {
                    None
                } else {
                    Some("a guard table, slice list, feature list or message file changed beyond additions, which the red commit may only add to")
                }
            } else if is_check(path) {
                Some("a check or the factory's own file, which the red commit may not change")
            } else if is_test_file(path) {
                deleted.then_some("a test, which the red commit may add to but not delete")
            } else if deleted {
                Some("a source file, which the red commit may not delete")
            } else if stub_only(path) {
                None
            } else {
                Some("a source file changed beyond stubs (todo!() or placeholder bodies), which the red commit may not do")
            }
        }
        Mode::Green => {
            if is_test_file(path) {
                Some("a test file, which the implementer may not change")
            } else if is_guarded(path) {
                Some("a check or the factory's own file, which the implementer may not change")
            } else {
                None
            }
        }
        Mode::Docs => {
            if is_guarded(path) {
                Some("a check, a test or the factory's own file, which the documentation flow may not change")
            } else if is_site_configuration(path) {
                Some("the documentation site's configuration, code or dependencies, which the documentation flow may not change")
            } else if !is_documentation(path) {
                Some("not documentation, and the documentation flow changes only documentation")
            } else {
                None
            }
        }
        Mode::Tests => {
            // `gate.py`'s `TESTS_FLOW_FILES` is empty: nothing that is no test is let through here either.
            if path.starts_with("tests/e2e/") {
                Some("browser tests, which the tests flow cannot prove yet")
            } else if is_build_file(path) {
                // Before the test files: a build file in a tests folder is no test.
                Some("a build file, which the tests flow may not add, change or delete")
            } else if is_check(path) {
                Some("a check or the factory's own file, which the tests flow may not change")
            } else if path.starts_with("website/") || is_documentation(path) {
                Some("documentation, which the tests flow may not change")
            } else if is_test_file(path) {
                deleted.then_some("a test, which the tests flow may add to but not delete")
            } else {
                None // an ordinary file may hold #[cfg(test)] code: `gate.py tests` judges its content
            }
        }
    }
}

/// A crate's folder named `tests`, directly in `crates/` or in a group of crates there.
fn is_crate_named_tests(lower: &str) -> bool {
    lower.starts_with("crates/tests/") || glob("crates/*/tests/cargo.toml", lower)
}

/// A crate's build script, at the depth of a crate of `crates/` or of a group there; a module of that name is not one.
fn is_build_script(path: &str) -> bool {
    glob("crates/*/build.rs", path)
        || (glob("crates/*/*/build.rs", path) && !any_glob(&["crates/*/src/*", "crates/*/tests/*", "crates/*/benches/*", "crates/*/examples/*"], path))
}

/// Every reason the commits of a bundle may not be imported into the issue's worktree (empty: they may).
pub fn check_import(
    mode: Mode,
    entries: &[RawEntry],
    bytes: u64,
    parent_ok: bool,
    limits: &ImportLimits,
    stub_only: &dyn Fn(&str) -> bool,
) -> Result<(), Vec<String>> {
    let mut faults = Vec::new();
    if !parent_ok {
        faults.push("the commits do not start at the worktree's head".to_string());
    }
    if bytes > limits.max_bytes {
        faults.push(format!("the bundle is {bytes} bytes, over the limit of {}", limits.max_bytes));
    }
    if entries.len() > limits.max_files {
        faults.push(format!("{} files changed, over the limit of {}", entries.len(), limits.max_files));
    }
    let mut seen: HashSet<String> = HashSet::new();
    for e in entries {
        let path = &e.path;
        if let Some(why) = bad_path(path) {
            faults.push(format!("{path:?}: the path {why}"));
            continue;
        }
        if !seen.insert(path.to_lowercase()) {
            faults.push(format!("{path}: collides with another path that differs only in case"));
        }
        let (old, new) = (e.old_mode.as_str(), e.new_mode.as_str());
        let deleted = new == ABSENT;
        if old == "120000" || new == "120000" {
            faults.push(format!("{path}: a symbolic link"));
        } else if old == "160000" || new == "160000" {
            faults.push(format!("{path}: a submodule"));
        } else if e.status == 'T' || (old != ABSENT && !deleted && old != new) {
            faults.push(format!("{path}: its mode changes from {old} to {new}"));
        } else if old == ABSENT && new != "100644" {
            faults.push(format!("{path}: a new file with mode {new}, not 100644"));
        }
        // One proof for each entry, of the path the change holds: the case variant below names no file to read.
        let proof = OnceCell::new();
        let proven = |_: &str| *proof.get_or_init(|| stub_only(path));
        let exact = decide(mode, path, deleted, &proven);
        if let Some(why) = exact {
            faults.push(format!("{path}: {why}"));
        }
        // The host's worktree may ignore case: a variant of a refused path would land on that path. The path is ASCII
        // here, so ASCII lowercasing is the folding. A crate folder `Tests/` is refused too: accepted false refusal.
        let lower = path.to_ascii_lowercase();
        if lower != *path
            && let Some(why) = decide(mode, &lower, deleted, &proven)
            && exact != Some(why)
        {
            faults.push(format!("{path}: a case variant of {lower}, which is refused ({why})"));
        }
        if is_check_by_another_case(path) {
            faults.push(format!("{path}: a case variant of a check or the factory's own file"));
        }
    }
    if faults.is_empty() { Ok(()) } else { Err(faults) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: ImportLimits = ImportLimits { max_bytes: 5 * 1024 * 1024, max_files: 500 };

    fn entry(old: &str, new: &str, status: char, path: &str) -> RawEntry {
        RawEntry { old_mode: old.into(), new_mode: new.into(), status, path: path.into() }
    }
    fn added(path: &str) -> RawEntry {
        entry("000000", "100644", 'A', path)
    }
    fn modified(path: &str) -> RawEntry {
        entry("100644", "100644", 'M', path)
    }
    fn check(mode: Mode, entries: &[RawEntry]) -> Result<(), Vec<String>> {
        check_import(mode, entries, 10, true, &LIMITS, &|_| false)
    }
    fn refused(mode: Mode, entries: &[RawEntry]) -> Vec<String> {
        check(mode, entries).expect_err("should be refused")
    }

    // ---- the docs flow
    #[test]
    fn the_docs_flow_refuses_a_code_file() {
        assert_eq!(refused(Mode::Docs, &[modified("crates/x/src/lib.rs")]).len(), 1);
    }
    #[test]
    fn the_docs_flow_refuses_a_test_file() {
        assert_eq!(refused(Mode::Docs, &[added("crates/x/src/tests.rs")]).len(), 1);
    }
    #[test]
    fn the_docs_flow_accepts_a_page_and_its_french_mirror() {
        let fr = "website/i18n/fr-CA/docusaurus-plugin-content-docs/current/x.md";
        assert_eq!(check(Mode::Docs, &[added("website/docs/x.md"), added(fr)]), Ok(()));
    }
    #[test]
    fn the_docs_flow_accepts_claude_md() {
        assert_eq!(check(Mode::Docs, &[modified("CLAUDE.md")]), Ok(()));
    }
    #[test]
    fn the_docs_flow_refuses_the_site_configuration() {
        assert_eq!(refused(Mode::Docs, &[modified("website/src/pages/index.tsx")]).len(), 1);
        assert_eq!(refused(Mode::Docs, &[modified("website/package.json")]).len(), 1);
    }
    #[test]
    fn the_docs_flow_refuses_a_markdown_file_under_a_guarded_folder() {
        assert_eq!(refused(Mode::Docs, &[modified(".claude/notes.md")]).len(), 1);
        assert_eq!(refused(Mode::Docs, &[modified("scripts/README.md")]).len(), 1);
    }

    // ---- the tests flow
    #[test]
    fn the_tests_flow_accepts_a_tests_rs_file() {
        assert_eq!(check(Mode::Tests, &[modified("crates/x/src/tests.rs")]), Ok(()));
    }
    #[test]
    fn the_tests_flow_refuses_a_spec_and_its_fixtures_as_the_gate_does() {
        for path in ["tests/e2e/tests/a.spec.ts", "tests/e2e/fixtures/a.json"] {
            assert!(refused(Mode::Tests, &[added(path)])[0].contains("browser tests"), "{path}");
        }
    }
    #[test]
    fn the_tests_flow_accepts_an_ordinary_file_because_the_gate_judges_its_content() {
        assert_eq!(check(Mode::Tests, &[modified("crates/x/src/lib.rs")]), Ok(()));
    }
    #[test]
    fn the_tests_flow_refuses_the_feature_list_and_the_contrast_measures_as_the_gate_does() {
        // The four paths the flow could change under Cargo; `gate.py`'s own list is pinned empty by test_gate.py.
        for path in ["scripts/ci/features.json", "scripts/ci/spec-map.json", "tests/e2e/tiers.json", "crates/cityloom_shared/src/shared/contrast.rs"] {
            assert_eq!(refused(Mode::Tests, &[modified(path)]).len(), 1, "{path}");
        }
    }
    #[test]
    fn the_tests_flow_refuses_guarded_paths() {
        for path in [".github/workflows/x.yml", "scripts/x.py", ".claude/x", "crates/cityloom_editor/src/i18n_guard.rs"] {
            assert_eq!(refused(Mode::Tests, &[modified(path)]).len(), 1, "{path}");
        }
    }
    #[test]
    fn the_tests_flow_refuses_a_build_file_by_any_case_wherever_it_is() {
        for path in ["crates/x/tests/build.bazel", "crates/x/tests/BUILD.bazel", "crates/x/tests/fixtures/Build", "crates/x/BUILD.bazel"] {
            for change in [added(path), modified(path), entry("100644", "000000", 'D', path)] {
                assert!(!refused(Mode::Tests, &[change]).is_empty(), "{path}");
            }
        }
        assert_eq!(check(Mode::Tests, &[added("crates/x/tests/build.rs.txt")]), Ok(()));
    }
    #[test]
    fn the_tests_flow_refuses_documentation() {
        assert_eq!(refused(Mode::Tests, &[modified("website/docs/x.md")]).len(), 1);
        assert_eq!(refused(Mode::Tests, &[modified("README.md")]).len(), 1);
    }
    #[test]
    fn deleting_an_existing_test_is_refused_in_the_tests_flow() {
        let gone = entry("100644", "000000", 'D', "crates/x/src/tests.rs");
        assert_eq!(refused(Mode::Tests, &[gone]).len(), 1);
    }

    // ---- the code flow
    #[test]
    fn the_code_flow_refuses_guarded_paths_and_accepts_the_rest() {
        assert_eq!(refused(Mode::Green, &[modified("scripts/x.py"), modified("crates/x/src/tests.rs")]).len(), 2);
        assert_eq!(check(Mode::Green, &[modified("crates/x/src/lib.rs"), modified("website/docs/x.md")]), Ok(()));
    }

    // ---- the red and green modes
    fn stubs_in(paths: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |p| paths.contains(&p)
    }
    fn red(entries: &[RawEntry], stub_only: &dyn Fn(&str) -> bool) -> Result<(), Vec<String>> {
        check_import(Mode::Red, entries, 10, true, &LIMITS, stub_only)
    }

    #[test]
    fn red_refuses_what_cargo_finds_by_the_name_tests_and_build_scripts_in_a_group_of_crates() {
        let all = |_: &str| true;
        for path in [
            "crates/x/src/bin/tests.rs",
            "crates/x/src/bin/tests/main.rs",
            "crates/x/examples/tests.rs",
            "crates/x/benches/tests/main.rs",
            "crates/g/x/build.rs",
            "crates/g/x/src/bin/tests.rs",
            "crates/g/tests/Cargo.toml",
        ] {
            assert!(red(&[added(path)], &all).is_err(), "{path}");
        }
        assert_eq!(red(&[added("crates/x/src/tests.rs"), added("crates/g/x/src/build.rs"), added("crates/g/x/tests/build.rs")], &all), Ok(()));
    }

    #[test]
    fn red_refuses_a_build_script_and_a_crate_named_tests() {
        let all = |_: &str| true;
        for path in ["crates/x/build.rs", "crates/tests/Cargo.toml", "crates/tests/build.rs", "crates/tests/src/lib.rs", "crates/Tests/src/lib.rs"] {
            assert!(red(&[added(path)], &all).is_err(), "{path}");
        }
        assert!(red(&[modified("crates/x/build.rs")], &all).is_err(), "an old build script");
        // A module that is only named like one, and a crate's own tests, are what they were.
        assert_eq!(red(&[added("crates/x/src/build.rs"), added("crates/x/tests/build.rs")], &all), Ok(()));
    }

    #[test]
    fn red_allows_tests_and_stub_only_source() {
        let entries = [
            added("crates/x/src/tests.rs"),
            modified("crates/x/src/view/tests.rs"),
            added("tests/e2e/tests/a.spec.ts"),
            added("tests/e2e/fixtures/a.json"),
            modified("tests/e2e/tiers.json"),
            modified("scripts/ci/spec-map.json"),
            added("crates/x/tests/a.rs"),
            modified("crates/x/src/lib.rs"),
            added("crates/x/src/new.rs"),
        ];
        assert_eq!(red(&entries, &stubs_in(&["crates/x/src/lib.rs", "crates/x/src/new.rs"])), Ok(()));
    }
    #[test]
    fn red_proves_stubs_only_of_the_path_in_the_change() {
        // The lowercased variant is checked against the guarded paths, but it names no file of the change to read.
        let asked = std::cell::RefCell::new(Vec::new());
        let proof = |p: &str| {
            asked.borrow_mut().push(p.to_string());
            p == "crates/x/src/New.rs"
        };
        assert_eq!(red(&[added("crates/x/src/New.rs")], &proof), Ok(()));
        assert_eq!(*asked.borrow(), ["crates/x/src/New.rs"]);
    }
    #[test]
    fn red_refuses_source_beyond_stubs() {
        let faults = red(&[modified("crates/x/src/lib.rs")], &|_| false).unwrap_err();
        assert_eq!(faults.len(), 1);
        assert!(faults[0].contains("crates/x/src/lib.rs") && faults[0].contains("stubs"), "{faults:?}");
        // Only the path the caller proved is let through.
        let faults = red(&[modified("a.rs"), modified("b.rs")], &stubs_in(&["a.rs"])).unwrap_err();
        assert_eq!(faults.len(), 1);
        assert!(faults[0].starts_with("b.rs"));
        // Deleting a source file is no stub, whatever the caller says.
        let gone = entry("100644", "000000", 'D', "a.rs");
        assert_eq!(red(&[gone], &|_| true).unwrap_err().len(), 1);
    }
    #[test]
    fn red_still_refuses_github_claude_scripts_and_layout_guard() {
        for path in [
            ".github/workflows/x.yml",
            "scripts/x.py",
            ".claude/x",
            "crates/cityloom_editor/src/layout_guard.rs",
            "crates/cityloom_shared/src/shared/contrast.rs",
            "scripts/include/tests/x.py",
        ] {
            let faults = red(&[modified(path)], &|_| true).unwrap_err();
            assert_eq!(faults.len(), 1, "{path}: {faults:?}");
            assert!(faults[0].contains(path) && faults[0].contains("red commit"), "{faults:?}");
        }
    }
    #[test]
    fn red_allows_additions_to_the_dependency_guard() {
        let paths = ["crates/cityloom_editor/src/dependency_guard.rs", "crates/cityloom_editor/src/i18n_guard.rs", "scripts/ci/features.json"];
        let entries: Vec<RawEntry> = paths.iter().map(|p| modified(p)).collect();
        assert_eq!(red(&entries, &|p| paths.contains(&p)), Ok(()));
    }
    #[test]
    fn red_refuses_a_removed_guard_entry() {
        for path in ["crates/cityloom_editor/src/dependency_guard.rs", "scripts/ci/features.json"] {
            // The caller found more than additions: refused, with the path and the rule.
            let faults = red(&[modified(path)], &|_| false).unwrap_err();
            assert!(faults[0].contains(path) && faults[0].contains("additions"), "{faults:?}");
            assert_eq!(red(&[entry("100644", "000000", 'D', path)], &|_| true).unwrap_err().len(), 1);
        }
    }
    #[test]
    fn red_allows_new_fluent_messages_in_both_languages() {
        let both = ["crates/cityloom_editor/src/street/i18n/en.ftl", "crates/cityloom_editor/src/street/i18n/fr.ftl"];
        let entries = [modified(both[0]), modified(both[1])];
        assert_eq!(red(&entries, &|p| both.contains(&p)), Ok(()));
    }
    #[test]
    fn red_refuses_a_changed_fluent_message() {
        let path = "crates/cityloom_editor/src/street/i18n/en.ftl";
        let faults = red(&[modified(path)], &|_| false).unwrap_err();
        assert!(faults[0].contains(path), "{faults:?}");
    }
    #[test]
    fn red_allows_cfg_test_mod_tests() {
        let path = "crates/x/src/lib.rs";
        assert_eq!(red(&[modified(path)], &|_| true), Ok(()));
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n#[cfg(test)]\nmod tests;\n"));
        assert!(is_stub_diff("", "#[cfg(test)] mod tests;\n"));
    }
    #[test]
    fn red_refuses_deleting_a_test() {
        for path in ["crates/x/src/tests.rs", "tests/e2e/tiers.json", "tests/e2e/tests/a.spec.ts"] {
            assert_eq!(red(&[entry("100644", "000000", 'D', path)], &|_| true).unwrap_err().len(), 1, "{path}");
        }
    }
    #[test]
    fn red_refuses_a_case_variant_of_a_guarded_path() {
        let faults = red(&[added("Scripts/x.py")], &|_| true).unwrap_err();
        assert!(faults.iter().any(|f| f.contains("case variant")), "{faults:?}");
    }
    #[test]
    fn green_allows_source() {
        let entries = [modified("crates/x/src/lib.rs"), added("crates/x/src/new.rs"), modified("website/docs/x.md"), modified("Cargo.toml")];
        assert_eq!(check(Mode::Green, &entries), Ok(()));
        assert_eq!(check(Mode::Green, &[entry("100644", "000000", 'D', "crates/x/src/old.rs")]), Ok(()));
    }
    #[test]
    fn green_refuses_a_test_change() {
        for path in ["crates/x/src/tests.rs", "crates/x/tests/a.rs", "tests/e2e/tests/a.spec.ts", "tests/e2e/fixtures/a.json", "tests/e2e/tiers.json"] {
            let faults = refused(Mode::Green, &[modified(path)]);
            assert_eq!(faults.len(), 1, "{path}");
            assert!(faults[0].contains("test file"), "{faults:?}");
        }
        for path in [".github/x.yml", "scripts/x.py", ".claude/x", "crates/cityloom_editor/src/layout_guard.rs"] {
            assert_eq!(refused(Mode::Green, &[modified(path)]).len(), 1, "{path}");
        }
    }
    #[test]
    fn the_modes_of_the_flows() {
        assert_eq!(Mode::of(Flow::Docs), Some(Mode::Docs));
        assert_eq!(Mode::of(Flow::Tests), Some(Mode::Tests));
        assert_eq!(Mode::of(Flow::Code), None);
    }

    // ---- the rules of every flow
    #[test]
    fn symlink_120000_refused() {
        let link = entry("000000", "120000", 'A', "crates/x/src/link.rs");
        assert!(refused(Mode::Green, &[link])[0].contains("symbolic link"));
    }
    #[test]
    fn submodule_160000_refused() {
        let module = entry("000000", "160000", 'A', "vendor/x");
        assert!(refused(Mode::Green, &[module])[0].contains("submodule"));
    }
    #[test]
    fn mode_change_refused() {
        let chmod = entry("100644", "100755", 'M', "crates/x/src/lib.rs");
        assert!(refused(Mode::Green, &[chmod])[0].contains("mode"));
        let kind = entry("100644", "120000", 'T', "crates/x/src/lib.rs");
        assert!(!refused(Mode::Green, &[kind]).is_empty());
    }
    #[test]
    fn a_new_executable_is_refused_and_an_untouched_mode_is_not() {
        assert!(!refused(Mode::Green, &[entry("000000", "100755", 'A', "a.sh")]).is_empty());
        assert_eq!(check(Mode::Green, &[entry("100755", "100755", 'M', "a.sh")]), Ok(()));
    }
    #[test]
    fn case_colliding_paths_refused() {
        let faults = refused(Mode::Green, &[added("crates/x/A.rs"), added("crates/x/a.rs")]);
        assert!(faults[0].contains("case"));
    }
    #[test]
    fn quoted_or_dotdot_or_absolute_path_refused() {
        for path in ["\"a b.rs\"", "../x.rs", "a/../../x.rs", "/etc/passwd", "a\\b.rs", ".git/hooks/pre-commit", "a//b.rs", "", "a\nb.rs"] {
            assert!(!refused(Mode::Green, &[added(path)]).is_empty(), "{path:?}");
        }
    }
    #[test]
    fn oversize_refused() {
        let faults = check_import(Mode::Green, &[added("a.rs")], LIMITS.max_bytes + 1, true, &LIMITS, &|_| false).unwrap_err();
        assert!(faults[0].contains("bytes"));
        assert_eq!(check_import(Mode::Green, &[added("a.rs")], LIMITS.max_bytes, true, &LIMITS, &|_| false), Ok(()));
    }
    #[test]
    fn too_many_files_refused() {
        let many: Vec<RawEntry> = (0..501).map(|n| added(&format!("f{n}.rs"))).collect();
        assert!(refused(Mode::Green, &many)[0].contains("501 files"));
        assert_eq!(check(Mode::Green, &many[..500]), Ok(()));
    }
    #[test]
    fn wrong_parent_refused() {
        let faults = check_import(Mode::Green, &[added("a.rs")], 1, false, &LIMITS, &|_| false).unwrap_err();
        assert!(faults[0].contains("head"));
    }
    #[test]
    fn every_violation_is_listed() {
        let faults =
            check_import(Mode::Docs, &[added("a.rs"), entry("000000", "120000", 'A', "website/docs/l.md")], LIMITS.max_bytes + 1, false, &LIMITS, &|_| false)
                .unwrap_err();
        assert_eq!(faults.len(), 4);
    }

    #[test]
    fn case_variants_of_guarded_paths_are_refused_in_every_flow() {
        for mode in [Mode::Green, Mode::Docs, Mode::Tests] {
            for path in ["Scripts/x.py", ".GitHub/workflows/x.yml", ".CLAUDE/x", "Scripts/README.md", "Crates/x/src/Tests.rs"] {
                if mode == Mode::Tests && path.ends_with("Tests.rs") {
                    continue; // the tests flow may write test files: the variant landing on one is no harm
                }
                let faults = refused(mode, &[added(path)]);
                assert!(faults.iter().any(|f| f.contains("case variant")), "{mode:?} {path}: {faults:?}");
            }
        }
    }
    #[test]
    fn a_mixed_case_test_file_path_is_refused_in_the_docs_flow() {
        // Documentation by its exact form, a test file only once lowercased: only the case rule can refuse it.
        let faults = refused(Mode::Docs, &[added("docs/Tests/a.md")]);
        assert!(faults.iter().all(|f| f.contains("case variant")), "{faults:?}");
        assert!(!refused(Mode::Docs, &[added("Crates/x/Tests.rs")]).is_empty());
    }
    #[test]
    fn case_variants_of_the_site_configuration_are_refused_in_the_docs_flow() {
        for path in ["website/Package.json", "website/Docusaurus.config.ts", "website/SRC/x.tsx", "website/pacKage.json"] {
            let faults = refused(Mode::Docs, &[modified(path)]);
            assert!(faults.iter().any(|f| f.contains("case variant")), "{path}: {faults:?}");
        }
    }
    #[test]
    fn case_variants_of_documentation_are_refused_in_the_tests_flow() {
        for path in ["CLAUDE.MD", "Website/docs/a.txt"] {
            let faults = refused(Mode::Tests, &[modified(path)]);
            assert!(faults.iter().any(|f| f.contains("case variant")), "{path}: {faults:?}");
        }
        assert!(!refused(Mode::Tests, &[modified("docs/X.MD")]).is_empty());
    }
    #[test]
    fn the_tests_flow_decides_in_gate_pys_order_checks_before_test_files() {
        for path in ["scripts/include/tests/x.py", ".claude/tests/x", "SCRIPTS/include/tests/test_x.py", ".CLAUDE/tests/x"] {
            assert!(!refused(Mode::Tests, &[added(path)]).is_empty(), "{path}");
        }
        // documentation before test files, too
        assert!(!refused(Mode::Tests, &[added("docs/tests/a.md")]).is_empty());
        assert_eq!(check(Mode::Tests, &[added("crates/x/tests/a.rs")]), Ok(()));
    }
    #[test]
    fn a_non_ascii_path_is_refused_in_every_flow() {
        for mode in [Mode::Green, Mode::Docs, Mode::Tests] {
            for path in ["\u{17f}cripts/x.py", "website/pac\u{212a}age.json", "docs/caf\u{e9}.md", "a/\u{212a}.rs"] {
                let faults = refused(mode, &[added(path)]);
                assert!(faults.iter().any(|f| f.contains("non-ASCII")), "{mode:?} {path}");
            }
        }
    }
    #[test]
    fn deleting_a_tests_flow_file_is_refused_in_the_tests_flow() {
        for path in ["scripts/ci/spec-map.json", "tests/e2e/tiers.json", "scripts/ci/features.json", "crates/cityloom_shared/src/shared/contrast.rs"] {
            let gone = entry("100644", "000000", 'D', path);
            assert_eq!(refused(Mode::Tests, &[gone]).len(), 1, "{path}");
        }
    }
    #[test]
    fn deleting_a_guarded_file_is_refused_in_the_code_and_docs_flows() {
        let gone = entry("100644", "000000", 'D', "scripts/x.py");
        assert_eq!(refused(Mode::Green, std::slice::from_ref(&gone)).len(), 1);
        assert_eq!(refused(Mode::Docs, &[gone]).len(), 1);
    }
    #[test]
    fn a_type_change_on_a_guarded_path_is_refused_with_both_reasons() {
        let kind = entry("100644", "100755", 'T', ".github/x.yml");
        for mode in [Mode::Green, Mode::Docs, Mode::Tests] {
            assert_eq!(refused(mode, std::slice::from_ref(&kind)).len(), 2, "{mode:?}");
        }
    }

    #[test]
    fn the_build_and_the_guards_are_checks() {
        for path in [
            "bazel/crate.bzl",
            ".bazelrc",
            ".bazelversion",
            ".bazelignore",
            "REPO.bazel",
            "user.bazelrc",
            "MODULE.bazel",
            "third_party/BUILD.bazel",
            "tools/bazel",
            "justfile",
            "crates/cityloom_editor/src/figures_guard.rs",
            "crates/cityloom_editor/src/guard_sources.rs",
            "crates/cityloom_shared/src/shared/contrast.rs",
        ] {
            assert_eq!(refused(Mode::Green, &[modified(path)]).len(), 1, "{path}");
        }
    }
    #[test]
    fn red_takes_the_slices_only_with_a_proof_of_their_additions() {
        assert_eq!(red(&[modified("bazel/slices.bzl")], &|_| true), Ok(()));
        for entry in [modified("bazel/slices.bzl"), entry("100644", "000000", 'D', "bazel/slices.bzl")] {
            let faults = red(std::slice::from_ref(&entry), &|_| false).unwrap_err();
            assert!(faults.len() == 1 && faults[0].contains("red commit"), "{faults:?}");
        }
        assert_eq!(refused(Mode::Green, &[modified("bazel/slices.bzl")]).len(), 1);
        assert!(red(&[modified("Bazel/slices.bzl")], &|p| p == "bazel/slices.bzl").is_err());
    }
    #[test]
    fn a_build_file_in_a_tests_folder_is_not_a_test_to_the_red_commit() {
        for path in ["crates/x/tests/BUILD.bazel", "crates/x/tests/BUILD", "crates/x/tests/build.bazel", "tests/e2e/tests/BUILD.bazel"] {
            assert!(red(&[added(path)], &|_| false).is_err(), "{path}");
            assert!(red(&[entry("100644", "000000", 'D', path)], &|_| true).is_err(), "{path}");
        }
    }
    #[test]
    fn a_case_variant_of_a_check_with_capitals_is_refused() {
        for mode in [Mode::Green, Mode::Docs, Mode::Tests, Mode::Red] {
            for path in ["repo.bazel", "module.bazel", "Module.Bazel", "third_party/build.bazel"] {
                let faults = check_import(mode, &[added(path)], 10, true, &LIMITS, &|_| true).expect_err(path);
                assert!(faults.iter().any(|f| f.contains("case variant")), "{mode:?} {path}: {faults:?}");
            }
        }
    }

    #[test]
    fn a_hook_kiln_runs_on_its_host_is_the_factorys_own() {
        let hook = ".kiln/hooks/pre-implement.d/10-tiles";
        for mode in [Mode::Green, Mode::Docs, Mode::Tests, Mode::Red] {
            for path in [hook, ".Kiln/hooks/pre-implement.d/10-tiles"] {
                let changed = entry("100755", "100755", 'M', path);
                assert!(check_import(mode, &[changed], 10, true, &LIMITS, &|_| true).is_err(), "{mode:?} {path}");
            }
        }
    }

    // ---- the raw diff
    #[test]
    fn a_raw_diff_is_parsed() {
        let z = b":100644 100644 aaa bbb M\0a/b.rs\0:000000 100644 000 ccc A\0n w.md\0";
        let got = parse_raw_diff(z).unwrap();
        assert_eq!(got, vec![modified("a/b.rs"), added("n w.md")]);
        assert_eq!(parse_raw_diff(b""), Ok(vec![]));
    }
    #[test]
    fn a_malformed_raw_diff_is_an_error() {
        for z in [
            &b":100644 100644 aaa bbb M\0scripts"[..],
            b":100644 100644 aaa bbb M\0a\0:100644 100644 aaa bb",
            b":100644 100644 aaa bbb M\0a\0:000000",
            b":100644 100644 aaa bbb M",
            b":100644 100644 aaa bbb M\0a\0:100644 100644 aaa bbb M\0b",
            b":100644 100644 aaa bbb M\0a\0:100644",
            b":100644 100644 aaa bbb M\0",
            b"100644 100644 aaa bbb M\0a\0",
            b":100644 100644 aaa M\0a\0",
            b":100644 100644 aaa bbb MM\0a\0",
            b":10064 100644 aaa bbb M\0a\0",
            b":100644 100644 aaa bbb M\0\xff\0",
        ] {
            assert!(parse_raw_diff(z).is_err(), "{z:?}");
        }
    }

    // ---- the globs
    #[test]
    fn the_glob_follows_the_ci_rules() {
        assert!(glob("**/tests.rs", "tests.rs"));
        assert!(glob("**/tests.rs", "a/b/tests.rs"));
        assert!(!glob("**/tests.rs", "a/mytests.rs"));
        assert!(glob("*/**/tests/**", "crates/x/tests/a/b.rs"));
        assert!(!glob("*/**/tests/**", "tests/a.rs"));
        assert!(glob("scripts/**", "scripts/a/b"));
        assert!(!glob("scripts/*", "scripts/a/b"));
        assert!(glob("LICENSE*", "LICENSE-MIT"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("a?c", "a/c"));
        assert!(glob("a.b", "a.b"));
        assert!(!glob("a.b", "axb"));
    }
    #[test]
    fn the_predicates_agree_with_the_python_ones_on_examples() {
        assert!(is_test_file("tests/e2e/tests/a.spec.ts"));
        assert!(is_guarded("tests/e2e/tests/a.spec.ts"));
        assert!(!is_test_file(".github/x.yml"));
        assert!(is_guarded(".github/x.yml"));
        assert!(!is_guarded("crates/x/src/lib.rs"));
        assert!(is_documentation("a/b/x.md"));
        assert!(!is_documentation("crates/x/src/lib.rs"));
    }

    // ---- drift against gate.py
    const GATE_PY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../factory/cityloom/scripts/gate.py");

    /// The strings of the tuple literal `NAME = ( ... )` of a Python file; `OTHER +` stands for that tuple's strings.
    fn python_tuple(text: &str, name: &str) -> Result<Vec<String>, String> {
        let head = format!("\n{name} = ");
        let start = text.find(&head).ok_or(format!("{name} is not in the file"))? + head.len();
        let (mut out, mut depth, mut chars) = (Vec::new(), 0usize, text[start..].chars().peekable());
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut Vec<String>| -> Result<(), String> {
            match word.as_str() {
                "" => {}
                "TEST_FILES" => out.extend(python_tuple(text, "TEST_FILES")?),
                other => {
                    return Err(format!("{name} uses {other}, which the drift test cannot read"));
                }
            }
            word.clear();
            Ok(())
        };
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    flush(&mut word, &mut out)?;
                    let mut s = String::new();
                    loop {
                        match chars.next() {
                            Some('"') => break,
                            Some('\\') => return Err("a backslash in a string".into()),
                            Some(c) => s.push(c),
                            None => return Err("an unterminated string".into()),
                        }
                    }
                    out.push(s);
                }
                '#' => {
                    flush(&mut word, &mut out)?;
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '(' => depth += 1,
                ')' => {
                    flush(&mut word, &mut out)?;
                    depth = depth.checked_sub(1).ok_or("unbalanced")?;
                    if depth == 0 {
                        return Ok(out);
                    }
                }
                c if c.is_alphanumeric() || c == '_' => word.push(c),
                _ => flush(&mut word, &mut out)?,
            }
        }
        Err(format!("{name} is not closed"))
    }

    fn drift(gate_py: &str) -> Vec<String> {
        let mut faults = Vec::new();
        for (name, ours) in [("TEST_FILES", TEST_FILES), ("GUARDED", GUARDED), ("SITE_CONFIGURATION", SITE_CONFIGURATION), ("RED_ADDITIONS", RED_ADDITIONS)] {
            match python_tuple(gate_py, name) {
                Ok(theirs) if theirs == ours => {}
                Ok(theirs) => faults.push(format!("{name} drifted: gate.py has {theirs:?}, Kiln has {ours:?}")),
                Err(e) => faults.push(e),
            }
        }
        faults
    }

    #[test]
    fn the_guarded_set_is_gate_pys() {
        let text = std::fs::read_to_string(GATE_PY).expect("the gate is at factory/cityloom/scripts/gate.py");
        assert_eq!(drift(&text), Vec::<String>::new());
    }
    #[test]
    fn a_change_to_a_list_in_gate_py_fails_the_drift_check() {
        let text = std::fs::read_to_string(GATE_PY).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("kiln-drift-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        let copy = dir.join("gate.py");
        for (from, to) in [
            ("\"tests/e2e/tiers.json\",\n    \"scripts/ci/spec-map.json\",\n)", "\"tests/e2e/tiers.json\",\n)"),
            ("    \".claude/**\",\n", "    \".claude/**\",\n    \"extra/**\",\n"),
            ("\"website/src/**\",", "\"website/src/**\",\n    \"website/more/**\","),
        ] {
            assert!(text.contains(from), "{from}");
            std::fs::write(&copy, text.replacen(from, to, 1)).unwrap();
            let changed = std::fs::read_to_string(&copy).unwrap();
            assert!(!drift(&changed).is_empty(), "{to}");
        }
    }
    #[test]
    fn the_documentation_rule_matches_the_spec_map() {
        // cityloom's own file, which this repository does not hold: `CITYLOOM_ROOT` names a checkout, else the test is skipped.
        let Some(root) = std::env::var_os("CITYLOOM_ROOT") else {
            eprintln!("skipped: set CITYLOOM_ROOT to a cityloom checkout to run this test");
            return;
        };
        let text = std::fs::read_to_string(std::path::Path::new(&root).join("scripts/ci/spec-map.json")).expect("the spec map is at scripts/ci");
        let map: serde_json::Value = serde_json::from_str(&text).unwrap();
        let first = &map["rules"][0];
        assert_eq!(first["docs"], serde_json::Value::Bool(true));
        let paths: Vec<&str> = first["paths"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
        assert_eq!(paths, DOCUMENTATION);
        let docs_rules = map["rules"].as_array().unwrap().iter().filter(|r| r.get("docs").is_some()).count();
        assert_eq!(docs_rules, 1, "another rule marked docs: is_documentation must be extended");
    }
}
