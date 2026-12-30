//! Properties of the barrier that hides secrets. Each holds for every
//! generated input; a failing input is saved beside this file and run first from then on.

use kiln_core::activity::actions_in;
use kiln_core::redact::redact;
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
    fn known_secrets_are_replaced_before_an_action_is_cut(secret in "Q[A-Z]{11} Q[A-Z]{11}", before_edge in 13..25usize) {
        // As written, the command passes the 16 KiB at which an action is cut, `before_edge` bytes into the secret. With
        // the secrets replaced first it is far shorter and nothing is cut. Cut first, the start of the secret would show:
        // it takes two words, and at least 13 bytes of it before the edge, to outlast the drop of the last word.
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
