//! Properties of what may leave a sandbox as commits. Each holds for every generated input; a failing input is saved
//! beside this file and run first from then on.

use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::FileFailurePersistence;

use crate::implement::import_check::{ImportLimits, Mode, RawEntry, check_import, is_documentation, is_guarded, is_test_file, parse_raw_diff};

fn config() -> ProptestConfig {
    let saved = concat!(env!("CARGO_MANIFEST_DIR"), "/src/implement/import_properties.proptest-regressions");
    ProptestConfig { failure_persistence: Some(Box::new(FileFailurePersistence::Direct(saved))), ..ProptestConfig::default() }
}

// ---- imports

const LIMITS: ImportLimits = ImportLimits { max_bytes: 5 * 1024 * 1024, max_files: 500 };
const ABSENT: &str = "000000";

fn mode() -> impl Strategy<Value = Mode> {
    select(vec![Mode::Docs, Mode::Tests, Mode::Red, Mode::Green])
}

/// A path made mostly of the names the rules look for, so that the rules are reached.
fn path() -> impl Strategy<Value = String> {
    let names = vec![
        "crates",
        "x",
        "src",
        "tests",
        "Tests",
        "tests.rs",
        "build.rs",
        "lib.rs",
        "Cargo.toml",
        "scripts",
        "ci",
        ".github",
        ".claude",
        "website",
        "docs",
        "i18n",
        "a.md",
        "en.ftl",
        "LICENSE",
        "e2e",
        "fixtures",
    ];
    prop_oneof![9 => prop::collection::vec(select(names), 1..6).prop_map(|p| p.join("/")), 1 => "[ -~]{0,30}"]
}

/// An ordinary addition, change or deletion of `path`.
fn entry(path: &str, change: char) -> RawEntry {
    let (old, new) = match change {
        'A' => (ABSENT, "100644"),
        'D' => ("100644", ABSENT),
        _ => ("100644", "100644"),
    };
    RawEntry { old_mode: old.into(), new_mode: new.into(), status: change, path: path.into() }
}

fn change() -> impl Strategy<Value = char> {
    select(vec!['A', 'M', 'D'])
}

fn accepts(mode: Mode, entry: RawEntry, stubs: bool) -> bool {
    check_import(mode, &[entry], 10, true, &LIMITS, &|_| stubs).is_ok()
}

/// `text` with the ASCII letters that `upper` picks in upper case.
fn recased(text: &str, upper: &[bool]) -> String {
    text.chars().zip(upper.iter().cycle()).map(|(c, &up)| if up { c.to_ascii_uppercase() } else { c }).collect()
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn any_bytes_are_read_as_a_raw_diff_without_a_panic(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        let _ = parse_raw_diff(&bytes);
    }

    #[test]
    fn a_raw_diff_reads_back_as_it_was_written(paths in prop::collection::vec("[^\\x00]{1,40}", 0..8), status in change()) {
        let entries: Vec<RawEntry> = paths.iter().map(|p| entry(p, status)).collect();
        let z: String = entries.iter().map(|e| format!(":{} {} abc def {}\0{}\0", e.old_mode, e.new_mode, e.status, e.path)).collect();
        prop_assert_eq!(parse_raw_diff(z.as_bytes()), Ok(entries));
    }

    #[test]
    fn any_path_is_judged_without_a_panic(path in any::<String>(), mode in mode(), change in change()) {
        accepts(mode, entry(&path, change), true);
    }

    #[test]
    fn a_path_that_leaves_the_repository_or_names_git_is_refused(
        before in path(),
        bad in select(vec!["..", ".", "", ".git", ".GIT", ".Git", "a\\b", "a\"b", "a\nb", "é"]),
        after in path(),
        mode in mode(),
        change in change(),
    ) {
        for path in [format!("{before}/{bad}/{after}"), format!("/{before}")] {
            prop_assert!(!accepts(mode, entry(&path, change), true), "{:?}", path);
        }
    }

    #[test]
    fn a_link_or_a_submodule_is_refused(path in path(), special in select(vec!["120000", "160000"]), mode in mode()) {
        let added = RawEntry { old_mode: ABSENT.into(), new_mode: special.into(), status: 'A', path: path.clone() };
        let removed = RawEntry { old_mode: special.into(), new_mode: ABSENT.into(), status: 'D', path };
        prop_assert!(!accepts(mode, added, true));
        prop_assert!(!accepts(mode, removed, true));
    }

    #[test]
    fn a_guarded_folder_stays_closed_however_it_is_capitalised(
        folder in select(vec![".github/", ".claude/", "scripts/"]),
        rest in path(),
        upper in prop::collection::vec(any::<bool>(), 1..12),
        mode in select(vec![Mode::Docs, Mode::Green]),
        change in change(),
    ) {
        let path = format!("{}{rest}", recased(folder, &upper));
        prop_assert!(!accepts(mode, entry(&path, change), true), "{:?}", path);
    }

    #[test]
    fn what_a_flow_accepts_is_what_it_may_change(path in path(), change in change()) {
        let lower = path.to_ascii_lowercase();
        if accepts(Mode::Docs, entry(&path, change), true) {
            prop_assert!(is_documentation(&path) && !is_guarded(&lower), "docs took {:?}", path);
        }
        if accepts(Mode::Green, entry(&path, change), true) {
            prop_assert!(!is_guarded(&lower) && !is_test_file(&lower), "green took {:?}", path);
        }
        // With no proof that a change is stubs only, the red commit holds tests alone.
        if accepts(Mode::Red, entry(&path, change), false) {
            prop_assert!(is_test_file(&path) && change != 'D', "red took {:?}", path);
        }
    }
}
