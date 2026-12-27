//! Properties of the two barriers: what hides secrets, and what may leave a sandbox as commits. Each holds for every
//! generated input; a failing input is saved beside this file and run first from then on.

use kiln_core::activity::actions_in;
use kiln_core::claude::redact;
use kiln_core::import_check::{ImportLimits, Mode, RawEntry, check_import, is_documentation, is_guarded, is_test_file, parse_raw_diff};
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::FileFailurePersistence;

fn config() -> ProptestConfig {
    let saved = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/properties.proptest-regressions");
    ProptestConfig { failure_persistence: Some(Box::new(FileFailurePersistence::Direct(saved))), ..ProptestConfig::default() }
}

// ---- secrets

/// A secret Kiln knows: token characters, long enough not to turn up by chance. `redacted` is the marker's own word.
fn known_secret() -> impl Strategy<Value = String> {
    "[A-Za-z0-9_-]{8,48}".prop_filter("the marker's own word", |s| s != "redacted")
}

/// Text to hide a secret in: anything, or the pieces of shell quoting.
fn surroundings() -> impl Strategy<Value = String> {
    let pieces = vec!["\"", "'", "\\", "$(", ")", "`", "=", ":", ";", "&", " ", "\n", "#", "token", "Bearer", "-u", "curl", "[redacted]", "é", "x"];
    let shell = prop::collection::vec(select(pieces), 0..24).prop_map(|p| p.concat());
    prop_oneof![any::<String>(), shell]
}

fn action_line(tool: &str, command: &str) -> String {
    let block = serde_json::json!({ "type": "tool_use", "name": tool, "input": { "command": command } });
    serde_json::json!({ "type": "assistant", "message": { "content": [block] } }).to_string()
}

fn shown(command: &str, secrets: &[String]) -> String {
    actions_in(&action_line("Bash", command), secrets).remove(0).text
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn redacting_any_text_neither_panics_nor_changes_on_a_second_pass(text in surroundings()) {
        let once = redact(&text, &[]);
        prop_assert_eq!(redact(&once, &[]), once);
    }

    #[test]
    fn a_known_secret_never_survives(before in surroundings(), secret in known_secret(), after in surroundings()) {
        let text = format!("{before}{secret}{after}");
        let secrets = [secret.clone()];
        prop_assert!(!redact(&text, &secrets).contains(&secret));
        prop_assert!(!shown(&text, &secrets).contains(&secret));
        let tool = &actions_in(&action_line(&text, ""), &secrets)[0].tool;
        prop_assert!(!tool.contains(&secret));
    }

    #[test]
    fn known_secrets_that_overlap_or_nest_are_hidden_whole(whole in "Q[A-Z]{23}", first in 8..24usize, second in 0..16usize, swapped: bool) {
        // The first secret starts the whole and the second ends it, sharing at least one character or holding the other.
        let second = second.min(first - 1);
        let mut secrets = [whole[..first].to_string(), whole[second..].to_string()];
        if swapped {
            secrets.reverse();
        }
        let text = format!("run {whole} now");
        prop_assert_eq!(redact(&text, &secrets), "run [redacted] now");
    }

    #[test]
    fn a_value_announced_by_a_keyword_is_hidden(
        before in any::<String>(),
        keyword in select(vec!["Bearer ", "basic ", "token=", "TOKEN: ", "api_key=", "apikey ", "api-key: ", "x-api-key: ", "Authorization: "]),
        value in "Q[A-Z0-9]{11,30}",
    ) {
        let text = format!("{before} {keyword}{value} end");
        prop_assert!(!redact(&text, &[]).contains(&value));
    }

    #[test]
    fn a_token_known_by_its_shape_is_hidden_in_an_action(
        prefix in select(vec!["ghp_", "ghs_", "gho_", "github_pat_", "lin_api_", "lin_oauth_", "glpat-", "sk_live_", "xoxb-"]),
        body in "Q[A-Z0-9]{15,40}",
    ) {
        let command = format!("echo {prefix}{body} done");
        prop_assert!(!shown(&command, &[]).contains(&body));
    }

    #[test]
    fn known_secrets_are_replaced_before_an_action_is_cut(secret in "Q[A-Z]{11} Q[A-Z]{11}", before_edge in 14..25usize) {
        // As written, the command passes the 16 KiB at which an action is cut, `before_edge` bytes into the secret. With
        // the secrets replaced first it is far shorter and nothing is cut. Cut first, the start of the secret would show:
        // it takes two words, and at least 14 bytes of it before the edge, to outlast the drop of the last word.
        // The dot keeps the padding from matching across its own copies.
        let padding = format!("{}.", "p".repeat(999));
        let gap = " ".repeat(16 * 1024 - 16 * padding.len() - before_edge);
        let command = format!("{}{gap}{secret}", padding.repeat(16));
        let text = shown(&command, &[padding, secret]);
        prop_assert!(!text.contains('Q'), "{}", text);
    }

    #[test]
    fn an_action_is_never_longer_than_its_limits(command in any::<String>(), tool in ".{0,200}", times in 1..200usize) {
        let action = actions_in(&action_line(&tool, ""), &[]).remove(0);
        prop_assert!(action.tool.chars().count() <= 64);
        prop_assert!(shown(&command.repeat(times), &[]).chars().count() <= 2000);
    }

    #[test]
    fn any_line_of_a_stream_is_read_without_a_panic(line in any::<String>()) {
        actions_in(&line, &[]);
    }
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
