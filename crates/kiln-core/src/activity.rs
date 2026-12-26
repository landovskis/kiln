//! The actions an agent takes, read from its `stream-json` lines, masked before they are stored or shown.

use crate::claude::{REDACTED, redact};
use regex::Regex;
use serde_json::Value;
use std::ops::Range;
use std::sync::LazyLock;

/// The longest action text kept, the trailing `…` included.
const TEXT_MAX_CHARS: usize = 2000;

/// One tool use: the tool's name and its main argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub tool: String,
    pub text: String,
}

/// The actions in one line of the stream: each `tool_use` of an `assistant` event, subagents' included, masked and cut.
/// Any other line, parseable or not, has none.
pub fn actions_in(line: &str, secrets: &[String]) -> Vec<Action> {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if event["type"] != "assistant" {
        return Vec::new();
    }
    let Some(content) = event["message"]["content"].as_array() else {
        return Vec::new();
    };
    content
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| {
            let tool = block["name"].as_str()?;
            let text = cut(mask(&argument(tool, &block["input"]), secrets));
            Some(Action { tool: tool.to_string(), text })
        })
        .collect()
}

fn argument(tool: &str, input: &Value) -> String {
    let keys: &[&str] = match tool {
        "Bash" => &["command"],
        "Read" | "Edit" | "Write" => &["file_path"],
        "NotebookEdit" => &["notebook_path"],
        "Grep" | "Glob" => &["pattern", "path"],
        "WebFetch" => &["url"],
        "WebSearch" => &["query"],
        _ => &[],
    };
    keys.iter().filter_map(|key| input[*key].as_str()).collect::<Vec<_>>().join(" ")
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?:ghp_|ghs_|gho_|ghu_|github_pat_|lin_api_)[A-Za-z0-9_-]+"));
/// Group 1 is the password. The user part may hold an `@`, and so may the password: it runs to the last one.
static URL_PASSWORD: LazyLock<Regex> = LazyLock::new(|| pattern(r"[A-Za-z][A-Za-z0-9+.-]*://[^\s/:]*:([^\s/]+)@"));
/// The `NAME=` (or `NAME+=`) that announces a secret value. A long name with a digit is one [`redact`] has already
/// hidden, so what it said cannot be judged: its value is masked too.
static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    let hidden = regex::escape(REDACTED);
    pattern(&format!(r"(?i)(?:[\w.-]*(?:token|secret|key|password|credential|auth)[\w.-]*|{hidden})\+?="))
});
/// A shell word: quoted parts up to their closing quote (or the end), escapes and bare characters.
static SHELL_WORD: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r#"^(?:\\"(?:[^\\]|\\[^"])*(?:\\"|\\?$)|\$'(?:\\[\s\S]|[^'\\])*(?:'|\\?$)|"(?:\\[\s\S]|[^"\\])*(?:"|\\?$)|'[^']*(?:'|$)|\\[\s\S]|[^\s"'\\])+"#)
});
/// The rest of a double-quoted string, up to its closing quote.
static IN_DOUBLE_QUOTES: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^(?:\\[\s\S]|[^"\\])*"#));
static IN_SINGLE_QUOTES: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[^']*"));

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a fixed pattern compiles")
}

/// [`redact`], then the shapes it does not know: token prefixes, `NAME=value` and a password in an address.
fn mask(text: &str, secrets: &[String]) -> String {
    let text = redact(text, secrets);
    // All are found in the same text before any is replaced, so that no match hides the start of another.
    let mut spans: Vec<Range<usize>> = TOKEN.find_iter(&text).map(|m| m.range()).collect();
    spans.extend(URL_PASSWORD.captures_iter(&text).filter_map(|c| c.get(1)).map(|m| m.range()));
    spans.extend(SECRET_NAME.find_iter(&text).filter_map(|name| value_of(&text, name.range())));
    spans.sort_by_key(|span| span.start);

    let mut out = String::new();
    let mut done = 0;
    let mut spans = spans.into_iter().peekable();
    while let Some(mut span) = spans.next() {
        while let Some(next) = spans.next_if(|next| next.start <= span.end) {
            span.end = span.end.max(next.end);
        }
        out.push_str(&text[done..span.start]);
        out.push_str(REDACTED);
        done = span.end;
    }
    out.push_str(&text[done..]);
    out
}

/// Where the value after a `NAME=` lies, if there is one. In `"NAME=a b"` it is all up to the quote that closes the
/// name's own, spaces included; elsewhere it is one shell word.
fn value_of(text: &str, name: Range<usize>) -> Option<Range<usize>> {
    let rest = &text[name.end..];
    let quote = text[..name.start].chars().next_back().filter(|c| matches!(c, '"' | '\''));
    let value = match quote {
        Some(quote) if rest.starts_with(quote) => {
            // `"password=" file`: that quote closes the name's, and there is no value.
            let closes = rest[1..].chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, ';' | ')' | '|' | '&' | '<' | '>'));
            if closes { None } else { SHELL_WORD.find(rest) }
        }
        Some('"') => IN_DOUBLE_QUOTES.find(rest),
        Some(_) => IN_SINGLE_QUOTES.find(rest),
        None => SHELL_WORD.find(rest),
    }?;
    (!value.is_empty()).then(|| name.end..name.end + value.end())
}

fn cut(text: String) -> String {
    if text.chars().count() <= TEXT_MAX_CHARS {
        return text;
    }
    text.chars().take(TEXT_MAX_CHARS - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(tool: &str, input: &str) -> String {
        format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{tool}","input":{input}}}]}}}}"#)
    }
    fn bash(cmd: &str) -> String {
        one("Bash", &serde_json::json!({ "command": cmd }).to_string()).text
    }
    fn one(tool: &str, input: &str) -> Action {
        actions_in(&line(tool, input), &[]).remove(0)
    }

    #[test]
    fn each_tool_records_its_main_argument() {
        assert_eq!(one("Bash", r#"{"command":"cargo test -p kiln-runtime store::"}"#).text, "cargo test -p kiln-runtime store::");
        for t in ["Read", "Edit", "Write"] {
            assert_eq!(one(t, r#"{"file_path":"crates/kiln-core/src/lib.rs","content":"x"}"#).text, "crates/kiln-core/src/lib.rs");
        }
        assert_eq!(one("NotebookEdit", r#"{"notebook_path":"a.ipynb"}"#).text, "a.ipynb");
        assert_eq!(one("Grep", r#"{"pattern":"begin_run","path":"crates"}"#).text, "begin_run crates");
        assert_eq!(one("WebFetch", r#"{"url":"https://example.com/a"}"#).text, "https://example.com/a");
        assert_eq!(one("WebSearch", r#"{"query":"sqlite"}"#).text, "sqlite");
        assert_eq!(one("StructuredOutput", r#"{"verdict":"x"}"#), Action { tool: "StructuredOutput".into(), text: String::new() });
    }

    #[test]
    fn a_subagent_event_counts_and_other_lines_do_not() {
        let sub = line("Read", r#"{"file_path":"a"}"#).replacen('{', r#"{"parent_tool_use_id":"t1","#, 1);
        assert_eq!(actions_in(&sub, &[]).len(), 1);
        for other in ["", "not json", r#"{"type":"result"}"#, r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#] {
            assert!(actions_in(other, &[]).is_empty(), "{other}");
        }
    }

    #[test]
    fn credentials_are_masked_and_long_commands_cut() {
        for cmd in [
            r#"export X_TOKEN=\"ab cd\""#,
            "curl -H 'x-api-key: hunter2abc'",
            "echo ghp_abc123",
            "echo lin_api_abc",
            "PASSWORD=hunter2 run",
            r#"cat <<E\nclient_secret=hunter2\nE"#,
            "psql postgres://kiln:hunter2@kiln-postgres/db",
        ] {
            let text = one("Bash", &format!(r#"{{"command":"{cmd}"}}"#)).text;
            for leak in ["ab cd", "hunter2", "ghp_abc123", "lin_api_abc"] {
                assert!(!text.contains(leak), "{text}");
            }
        }
        let known = actions_in(&line("Bash", r#"{"command":"echo s3cr3t-value"}"#), &["s3cr3t-value".into()]);
        assert!(!known[0].text.contains("s3cr3t-value"));
        let long = one("Bash", &format!(r#"{{"command":"{}"}}"#, "echo ".repeat(1000)));
        assert_eq!(long.text.chars().count(), 2000);
        assert!(long.text.ends_with('…'));
    }

    #[test]
    fn glob_records_the_pattern_and_path() {
        assert_eq!(one("Glob", r#"{"pattern":"**/*.rs","path":"crates"}"#).text, "**/*.rs crates");
        assert_eq!(one("Grep", r#"{"pattern":"begin_run"}"#).text, "begin_run");
    }

    #[test]
    fn every_extra_pattern_is_masked_whatever_its_quoting() {
        for (cmd, leak) in [
            ("echo ghp_q1 ghs_q2 gho_q3 ghu_q4 github_pat_q5 lin_api_q6", "_q"),
            ("Api_Key=zq9 MY_AUTH=zq9 DbCredential=zq9 passwordFile=zq9 x-Secret+=zq9 run", "zq9"),
            ("PASSWORD='ab cd' run", "cd"),
            (r#"PASSWORD="ab \" cd" run"#, "cd"),
            (r#"PASSWORD="ab cd"#, "cd"),
            (r"PASSWORD=ab\ cd run", "cd"),
            (r"PASSWORD=$'ab\' cd' run", "cd"),
            (r#"bash -c "PASSWORD=\"ab cd\" run""#, "cd"),
            (r#"PASSWORD=ab"c d" run"#, "c d"),
            // One match's value must not swallow the next name and leave its value behind.
            (r#"grep "password=" f; echo SECRET="ab cd""#, "cd"),
            ("redis://:zq9@host/0", "zq9"),
            ("git clone https://me@corp.com:z@q9@host/r.git", "q9"),
        ] {
            let text = bash(cmd);
            assert!(!text.contains(leak) && text.contains("[redacted]"), "{cmd} -> {text}");
        }
    }

    #[test]
    fn masking_keeps_the_rest_of_the_command() {
        assert_eq!(bash("PASSWORD=hunter2 run"), "PASSWORD=[redacted] run");
        assert_eq!(bash("psql postgres://kiln:hunter2@kiln-postgres/db"), "psql postgres://kiln:[redacted]@kiln-postgres/db");
        assert_eq!(bash("curl http://localhost:80/x && ls a=b"), "curl http://localhost:80/x && ls a=b");
        assert_eq!(bash("echo héllo…"), "echo héllo…");
    }

    #[test]
    fn a_secret_across_the_cut_is_masked_first() {
        // The `@` that makes this a password lies past the cut: cutting first would leave its head unrecognised.
        let cmd = format!("{} psql://u:hunter2hunter2@host", "é ".repeat(990));
        let text = bash(&cmd);
        assert!(!text.contains("hun") && text.contains("psql://u:[redact"), "{text}");
    }

    #[test]
    fn the_cut_starts_one_char_over_the_limit() {
        let exact = "a ".repeat(TEXT_MAX_CHARS / 2);
        assert_eq!(bash(&exact), exact);
        let text = bash(&(exact + "a"));
        assert_eq!(text.chars().count(), TEXT_MAX_CHARS);
        assert!(text.ends_with('…'));
    }

    #[test]
    fn odd_lines_do_not_panic() {
        for odd in [
            "null",
            "[]",
            r#"{"type":"assistant"}"#,
            r#"{"type":"assistant","message":{"content":"x"}}"#,
            r#"{"type":"assistant","message":{"content":[1,null,{"type":"tool_use"},{"type":"tool_use","name":5}]}}"#,
        ] {
            assert!(actions_in(odd, &[]).is_empty(), "{odd}");
        }
        assert_eq!(one("Bash", "null").text, "");
        assert_eq!(one("Bash", r#"{"command":["a"]}"#).text, "");
    }

    #[test]
    fn a_quote_around_the_whole_assignment_bounds_its_value() {
        assert_eq!(bash(r#"curl -d "password=ab cd" host"#), r#"curl -d "password=[redacted]" host"#);
        assert_eq!(bash("env 'API_KEY=ab cd' run"), "env 'API_KEY=[redacted]' run");
        assert_eq!(bash(r#"grep "password=" src && ls"#), r#"grep "password=" src && ls"#);
    }

    #[test]
    fn a_name_that_redact_hides_still_masks_its_value() {
        let cmd = "OAUTH2_CLIENT_SECRET_FOR_STAGING=hunter2 run";
        assert_eq!(bash(cmd), "[redacted]=[redacted] run");
    }

    #[test]
    fn overlapping_matches_give_one_mark_and_an_empty_value_none() {
        assert_eq!(bash("TOKEN=ghp_abc run"), "TOKEN=[redacted] run");
        assert_eq!(bash("PASSWORD=postgres://u:pw@h run"), "PASSWORD=[redacted] run");
        assert_eq!(bash("PASSWORD= run"), "PASSWORD= run");
    }

    #[test]
    fn other_tools_arguments_are_masked_too() {
        assert_eq!(one("WebFetch", r#"{"url":"https://h/a?token=abc"}"#).text, "https://h/a?token=[redacted]");
        assert_eq!(one("Grep", r#"{"pattern":"ghp_abc","path":"src"}"#).text, "[redacted] src");
    }

    #[test]
    fn one_event_keeps_the_order_of_its_tool_uses() {
        let two = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"a"}},{"type":"tool_use","name":"Read","input":{"file_path":"b"}}]}}"#;
        assert_eq!(actions_in(two, &[]).into_iter().map(|a| a.text).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn a_captured_stream_yields_its_read() {
        let actions: Vec<Action> = include_str!("../tests/fixtures/claude-read.jsonl").lines().flat_map(|line| actions_in(line, &[])).collect();
        assert!(actions.iter().any(|a| a.tool == "Read" && a.text.ends_with("README.md")), "{actions:?}");
    }

    #[test]
    fn a_quote_that_closes_the_name_leaves_no_value() {
        for cmd in [
            "grep 'password=' src",
            r#"grep "password=""#,
            r#"(grep "password=")"#,
            r#"grep "password=";ls"#,
            r#"grep "password=">out"#,
            r#"wc "token="<in"#,
            r#"grep "password="|wc"#,
            r#"grep "password="&"#,
        ] {
            assert_eq!(bash(cmd), cmd);
        }
    }

    #[test]
    fn an_unterminated_value_is_masked_to_the_end() {
        for cmd in [r"PASSWORD=$'ab cd", r"PASSWORD='ab cd", r#"PASSWORD="ab cd"#, r#"PASSWORD=\"ab cd"#, r#"PASSWORD="ab cd\"#, r#"PASSWORD=\"ab cd\"#] {
            assert_eq!(bash(cmd), "PASSWORD=[redacted]", "{cmd}");
        }
    }

    #[test]
    fn every_known_secret_is_masked_in_any_tool() {
        let secrets = ["first-one".to_string(), "second-one".to_string()];
        let text = |tool: &str, input: &str| actions_in(&line(tool, input), &secrets).remove(0).text;
        assert_eq!(text("Read", r#"{"file_path":"/first-one/second-one"}"#), "/[redacted]/[redacted]");
        assert_eq!(text("Bash", r#"{"command":"TOKEN=x-first-one run"}"#), "TOKEN=[redacted] run");
    }
}
