//! The actions an agent takes, read from its `stream-json` lines, masked before they are stored or shown.

use crate::claude::{REDACTED, replace_known};
use crate::secret_scan::secrets_in;
use serde_json::Value;

/// The longest action text kept, the trailing `…` included.
const TEXT_MAX_CHARS: usize = 2000;
/// The longest tool name kept. It comes from the model's stream like the rest.
const TOOL_MAX_CHARS: usize = 64;
/// How much of a text the patterns look at.
const WINDOW: usize = 16 * 1024;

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
            let text = cut(mask(&argument(tool, &block["input"]), secrets), TEXT_MAX_CHARS);
            Some(Action { tool: cut(mask(tool, secrets), TOOL_MAX_CHARS), text })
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

/// Replaces the known secrets, then what [`secrets_in`] finds.
///
/// The shapes are looked for in no more than [`WINDOW`] bytes, which bounds their cost on a huge command. A longer text
/// is cut there first, and its last word dropped: half of a password or token would not be recognised.
fn mask(text: &str, secrets: &[String]) -> String {
    let mut text = replace_known(text, secrets);
    let cut_short = text.len() > WINDOW;
    if cut_short {
        let end = (0..=WINDOW).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        text.truncate(text[..end].trim_end_matches(|c: char| !c.is_whitespace()).len());
    }

    // All are found in the same text before any is replaced, so that no match hides the start of another.
    let mut spans = secrets_in(&text);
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
    if cut_short {
        out.push('…');
    }
    out
}

fn cut(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    text.chars().take(max - 1).chain(['…']).collect()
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
            (r#"python -c 'os.environ["DB_PASSWORD"]="zq9"'"#, "zq9"),
            ("config['password'] = 'ab cd9'", "cd9"),
            (r#"process.env["API_KEY"] = "zq9""#, "zq9"),
            (r#"node -e "process.env[\"API_KEY\"] = \"zq9\"""#, "zq9"),
            ("curl -U me:zq9 h", "zq9"),
            ("curl -Ume:zq9 h", "zq9"),
            ("curl -sU me:zq9 h", "zq9"),
            ("curl --proxy-user me:zq9 h", "zq9"),
            ("curl --proxy-user=me:zq9 h", "zq9"),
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

    /// Each command must lose `leaks` and still say that something was hidden.
    fn hidden(cases: &[(&str, &[&str])]) {
        for (cmd, leaks) in cases {
            let text = bash(cmd);
            assert!(leaks.iter().all(|leak| !text.contains(leak)) && text.contains("[redacted]"), "{cmd} -> {text}");
        }
    }

    #[test]
    fn a_spaced_value_inside_a_quoted_argument_is_masked_whole() {
        assert_eq!(bash(r#"sqlcmd "Server=db;Password=ab cd9;""#), r#"sqlcmd "Server=db;Password=[redacted]""#);
        assert_eq!(bash(r#"curl -d "user=me&password=correct horse battery" https://h"#), r#"curl -d "user=me&password=[redacted]" https://h"#);
        assert_eq!(bash("curl 'https://h?token=abc' && rm -rf /x"), "curl 'https://h?token=[redacted]' && rm -rf /x");
        assert_eq!(bash("curl 'https://h?token=abc&x=1'"), "curl 'https://h?token=[redacted]&x=1'");
        hidden(&[
            (r#"env "PASSWORD=ab;cd9" run"#, &["cd9"]),
            (r#"psql 'host=a password=ab cd9' x"#, &["cd9"]),
            ("echo start # don't\npsql 'host=a password=ab cd9'", &["cd9"]),
            ("cat <<E\ndon't\nE\npsql 'host=a password=ab cd9'", &["cd9"]),
            (r#""PASSWORD=ab"cd9 run"#, &["cd9"]),
        ]);
    }

    #[test]
    fn substitutions_and_lists_are_part_of_the_value() {
        hidden(&[
            ("TOKEN=$(echo hunter2)", &["hunter2"]),
            ("TOKEN=$(echo $(echo a) hunter2) run", &["hunter2"]),
            ("PASSWORD=`echo hunter2` run", &["hunter2"]),
            (r#"docker run -e "DB_PASSWORD=$(cat "/run/x y9")" i"#, &["y9"]),
            ("PASSWORD=(hunter2 x9)", &["hunter2", "x9"]),
            ("PASSWORD=$(echo hunter2 x9", &["hunter2", "x9"]),
        ]);
    }

    #[test]
    fn a_quoted_name_still_announces_its_value() {
        hidden(&[
            (r#"helm i --set "auth.password"=hunter2"#, &["hunter2"]),
            ("run -e 'PASSWORD'=hunter2", &["hunter2"]),
            (r#"sh -c "set \"password\"=hunter2""#, &["hunter2"]),
        ]);
    }

    #[test]
    fn a_url_password_survives_no_redacted_scheme_and_no_slash() {
        for cmd in [
            "echo token postgres://kiln:hunter2@db",
            "Authorization: token postgres://kiln:hunter2@db",
            "echo Basic postgres://kiln:hunter2@db",
            "psql postgres://kiln:hu/nter2@db",
        ] {
            let text = bash(cmd);
            assert!(!text.contains("nter2") && text.contains("@db"), "{cmd} -> {text}");
        }
        assert_eq!(bash("curl http://host:80/path@x"), "curl http://host:80/path@x");
    }

    #[test]
    fn awkward_quoting_does_not_leave_a_tail() {
        hidden(&[(r"env 'PASSWORD=it'\''s hunter2' run", &["hunter2"]), (r#"echo "x"PASSWORD=" hunter2""#, &["hunter2"])]);
    }

    #[test]
    fn secret_flags_are_masked() {
        hidden(&[
            ("login --password hunter2", &["hunter2"]),
            ("gh --token hunter2 x", &["hunter2"]),
            ("x --api-key=hunter2", &["hunter2"]),
            ("x --client-secret 'ab cd9'", &["cd9"]),
            (r#"sh -c "x --password hunter2""#, &["hunter2"]),
            (r#"x "--password" hunter2"#, &["hunter2"]),
            ("x --authorization hunter2", &["hunter2"]),
        ]);
        assert_eq!(bash("x --password hunter2 --verbose"), "x --password [redacted] --verbose");
        assert_eq!(bash("git log --author alex -p"), "git log --author alex -p");
        assert_eq!(bash("x --password --verbose"), "x --password --verbose");
    }

    #[test]
    fn a_user_and_password_flag_loses_the_password() {
        assert_eq!(bash("curl -u me:hunter2 https://h"), "curl -u me:[redacted] https://h");
        assert_eq!(bash("curl --user me:hunter2 https://h"), "curl --user me:[redacted] https://h");
        assert_eq!(bash(r#"curl -u "me:ab cd9" h"#), r#"curl -u "me:[redacted]" h"#);
        hidden(&[("curl -ume:hunter2 h", &["hunter2"]), ("curl --user=me:hunter2 h", &["hunter2"])]);
        for plain in ["sudo -u root ls", "docker run -u 1000:1000 i", "date -u +%H:%M", "git push -u origin a:b"] {
            assert_eq!(bash(plain), plain);
        }
    }

    #[test]
    fn keys_with_colons_and_spaced_equals_are_masked() {
        hidden(&[
            (r#"curl -d '{"password": "hunter2"}' h"#, &["hunter2"]),
            (r#"curl -d "{\"password\": \"ab cd9\"}" h"#, &["cd9"]),
            (r#"curl -d "{\"apiKey\":\"hunter2\"}" h"#, &["hunter2"]),
            (r#"echo {"password":"hunter2"}"#, &["hunter2"]),
            ("cat <<E\nclient_secret: hunter2\nE", &["hunter2"]),
            (r#"curl -H "X-Auth-Token:hunter2" h"#, &["hunter2"]),
            ("password = hunter2", &["hunter2"]),
            (r#"db_password = "ab cd9""#, &["cd9"]),
            (r#"password= "hunter2""#, &["hunter2"]),
            ("TOKEN := hunter2", &["hunter2"]),
        ]);
        assert_eq!(bash(r#"x '{"password": "hunter2", "user": "me"}'"#), r#"x '{"password": [redacted], "user": "me"}'"#);
        for plain in ["cargo test auth::tests", "sed -n 1p src/auth.rs:42", "curl https://auth.example.com:8080/x", "git log --format=Author: x"] {
            assert_eq!(bash(plain), plain);
        }
    }

    #[test]
    fn a_subscript_and_a_proxy_user_leave_the_rest_alone() {
        assert_eq!(bash("config['password'] = 'x' and more"), "config['password'] = [redacted] and more");
        assert_eq!(bash("curl -U me:zq9 https://h"), "curl -U me:[redacted] https://h");
        assert_eq!(bash("curl --proxy-user me:zq9 https://h"), "curl --proxy-user me:[redacted] https://h");
        // `-U` is another command's own flag: only curl's takes a password.
        for plain in ["pip install -U git+https://h/r", "psql -U postgres", "x[\"name\"] = 1", "curl -U me h"] {
            assert_eq!(bash(plain), plain);
        }
    }

    /// The words are listed in three places (`NAME`, `may_announce`, `says_secret`), which differ on purpose: this says
    /// that each word is heard in each form, and where the differences are.
    #[test]
    fn every_secret_word_is_announced_in_every_form() {
        const WORDS: [&str; 12] = ["token", "secret", "key", "password", "passwd", "passphrase", "credential", "auth", "pass", "pwd", "sig", "pgpass"];
        let forms = |name: &str| [format!("{name}=zq9v"), format!(r#"{{"{name}": "zq9v"}}"#), format!("'{name}' => 'zq9v'"), format!("x --{name} zq9v")];
        let announced = |name: &str| forms(name).map(|cmd| !bash(&cmd).contains("zq9v"));
        for word in WORDS {
            for name in [word.to_string(), format!("db_{word}"), word.to_ascii_uppercase()] {
                // `PWD` alone is the shell's directory: only as a flag does it say password.
                let expected = if name == "PWD" { [false, false, false, true] } else { [true; 4] };
                assert_eq!(announced(&name), expected, "{name}");
            }
        }
        // The other exceptions, as `[=, :, =>, --]`.
        for (name, expected) in [
            // An author is no authorization: only an assignment is hidden.
            ("author", [true, false, false, false]),
            ("authorization", [true, true, true, true]),
            // A short word that is a piece of another word says nothing.
            ("bypass", [false, false, false, false]),
            ("design", [false, false, false, false]),
        ] {
            assert_eq!(announced(name), expected, "{name}");
        }
    }

    #[test]
    fn a_huge_command_is_quick_and_short() {
        for unit in [
            "key=\\\n",
            "a=1;",
            "curl -su ",
            "-x9=> ",
            "key=",
            "a_key=1&",
            "\"key=",
            "'key: ",
            "key=$(",
            "--token ",
            "-u a:",
            "curl -U a:",
            "--proxy-user a:",
            "\"key\"]=",
            "a://b:",
            "ghp_",
            "\"key=;x ",
            "-u$(\n",
            "--user `",
            "Cookie: ",
            "-----BEGIN PRIVATE KEY-----",
            "eyJaaaaaa.",
        ] {
            let cmd = unit.repeat((1 << 20) / unit.len());
            let started = std::time::Instant::now();
            let text = bash(&cmd);
            let took = started.elapsed();
            println!("{unit:?}: {took:?}");
            assert!(text.chars().count() <= TEXT_MAX_CHARS, "{unit}");
            assert!(took.as_secs() < 3, "{unit}: {took:?}");
        }
        // Substitutions that do close, each inside the one before.
        for open in ["-u$( ", "-u$(-u$( "] {
            let depth = WINDOW / (open.len() + 2);
            let cmd = open.repeat(depth) + &")".repeat(depth * open.matches('(').count());
            let started = std::time::Instant::now();
            bash(&cmd);
            let took = started.elapsed();
            println!("nested {open:?}: {took:?}");
            assert!(took.as_secs() < 3, "nested {open}: {took:?}");
        }
    }

    #[test]
    fn a_user_value_too_long_for_a_password_is_hidden_whole() {
        let long = format!("curl -u \"$(printf {}) me:hunter2\" h", "x ".repeat(600));
        assert_eq!(bash(&long), "curl -u [redacted] h");
    }

    #[test]
    fn the_window_leaves_no_half_seen_secret() {
        // The `@` lies beyond the window, and masking has to shrink the text for the end of the window to show at all.
        let head = format!("K_TOKEN={} ", "x.".repeat(WINDOW / 2 - 20));
        let text = bash(&format!("{head}psql://u:{}@host", "hunter2!".repeat(20)));
        assert!(!text.contains("hunter") && text.ends_with('…'), "{text}");
    }

    #[test]
    fn odd_text_does_not_panic() {
        for cmd in ["password=\\é", "password=\"é", "token:", "--token", "-u", "password=$(", "é\\", "'password=é'é", "password==", "\"password\\"] {
            bash(cmd);
        }
    }

    #[test]
    fn a_flag_value_may_start_with_one_dash() {
        assert_eq!(bash("x --password -Xy9 -v"), "x --password [redacted] -v");
    }

    #[test]
    fn the_edges_of_a_user_flag_and_the_window() {
        assert_eq!(bash("curl -u 'me:ab cd9' h"), "curl -u 'me:[redacted]' h");
        assert_eq!(bash("curl -u me: h"), "curl -u me: h");
        hidden(&[(r#"curl -u me:"ab cd9" h"#, &["cd9"])]);
        assert_eq!(bash(&"z.".repeat(WINDOW)), "…");
        // A two-byte character lies across the end of the window.
        let cmd = format!("K_TOKEN={} é", "x.".repeat((WINDOW - 10) / 2));
        assert!(!cmd.is_char_boundary(WINDOW));
        assert_eq!(bash(&cmd), "K_TOKEN=[redacted] …");
    }

    #[test]
    fn bundled_short_flags_of_curl_lose_the_password() {
        assert_eq!(bash("curl -su me:hunter2 https://h"), "curl -su me:[redacted] https://h");
        assert_eq!(bash("curl -sSu me:hunter2 https://h"), "curl -sSu me:[redacted] https://h");
        hidden(&[("curl -sume:hunter2 h", &["hunter2"])]);
        assert_eq!(bash("grep -ru a:b src"), "grep -ru a:b src");
    }

    #[test]
    fn a_line_continuation_is_spacing() {
        for cmd in [
            "curl -u \\\n  me:hunter2 https://h",
            "curl --user \\\n  me:hunter2 https://h",
            "curl -u \\\r\n  me:hunter2 https://h",
            "x --password \\\n  hunter2",
            "password = \\\n  hunter2",
            "password \\\n  = hunter2",
            "PASSWORD=\\\nhunter2",
            "PASSWORD=hun\\\nter2",
            "PASS\\\nWORD=hunter2",
            "password= \\\nhunter2",
            "-u me:\\\n&hunter2",
        ] {
            let text = bash(cmd);
            assert!(!text.contains("hun") && !text.contains("ter2") && text.contains("[redacted]"), "{cmd:?} -> {text:?}");
        }
        assert_eq!(bash("x --password \\\n  hunter2 -v"), "x --password \\\n  [redacted] -v");
        assert_eq!(bash("ls \\\n  é"), "ls \\\n  é");
    }

    #[test]
    fn a_keyword_before_a_flag_does_not_save_its_value() {
        hidden(&[
            ("gh auth token --password hunter2", &["hunter2"]),
            ("vault login -method=token --password hunter2", &["hunter2"]),
            ("echo token -u me:hunter2", &["hunter2"]),
            ("echo basic --client-secret hunter2", &["hunter2"]),
            ("PASSWORD=Bearer hunter2", &["hunter2"]),
        ]);
    }

    #[test]
    fn a_separator_inside_quotes_ends_a_value_only_before_another_setting() {
        hidden(&[
            (r#"sqlcmd "Password=ab; cd9;""#, &["cd9"]),
            (r#"x "password=ab&&cd9""#, &["cd9"]),
            (r#"x "Password=ab;;cd9""#, &["cd9"]),
            (r#"x "Password=ab; cd9""#, &["cd9"]),
        ]);
        assert_eq!(bash(r#"x "Password=ab; User=me""#), r#"x "Password=[redacted]; User=me""#);
    }

    #[test]
    fn a_hash_rocket_announces_the_value_not_its_own_head() {
        assert_eq!(bash("h = {'password' => 'hunter2', 'u' => 1}"), "h = {'password' => [redacted], 'u' => 1}");
        hidden(&[("password => hunter2", &["hunter2"]), ("password=>&,hunter2", &["hunter2"]), ("password => )]hunter2", &["hunter2"])]);
    }

    /// Every credential shape these tests know, in one place: none may come through [`actions_in`].
    #[test]
    fn no_credential_shape_reaches_an_action() {
        const SHAPES: &[&str] = &[
            r#"export X_TOKEN="hunter2 cd9""#,
            "curl -H 'x-api-key: hunter2abc'",
            "curl -H \"X-Auth-Token:hunter2\" h",
            "echo ghp_hunter2 ghs_hunter2 gho_hunter2 ghu_hunter2 github_pat_hunter2 lin_api_hunter2",
            "PASSWORD=hunter2 run",
            "cat <<E\nclient_secret=hunter2\nE",
            "cat <<E\nclient_secret: hunter2\nE",
            "psql postgres://kiln:hunter2@kiln-postgres/db",
            "redis://:hunter2@host/0",
            "git clone https://me@corp.com:p@hunter2@host/r.git",
            "psql postgres://kiln:hu/hunter2@db",
            "echo token postgres://kiln:hunter2@db",
            "Authorization: token postgres://kiln:hunter2@db",
            "Authorization: Bearer hunter2",
            "echo Basic hunter2",
            "OAUTH2_CLIENT_SECRET_FOR_STAGING=hunter2 run",
            "Api_Key=hunter2 MY_AUTH=hunter2 DbCredential=hunter2 passwordFile=hunter2 x-Secret+=hunter2",
            "PASSWORD='ab cd9' run",
            r#"PASSWORD="ab \" cd9" run"#,
            r#"PASSWORD="ab cd9"#,
            r"PASSWORD=ab\ cd9 run",
            r"PASSWORD=$'ab\' cd9' run",
            r#"bash -c "PASSWORD=\"ab cd9\" run""#,
            r#"PASSWORD=ab"c cd9" run"#,
            r#"grep "password=" f; echo SECRET="ab cd9""#,
            r#""PASSWORD=ab cd9""#,
            r#"sqlcmd "Server=db;Password=ab cd9;""#,
            r#"sqlcmd "Password=ab; cd9;""#,
            r#"x "password=ab&&cd9""#,
            r#"curl -d "user=me&password=correct cd9 battery" https://h"#,
            "echo # don't\npsql 'host=a password=ab cd9'",
            "TOKEN=$(echo hunter2)",
            "PASSWORD=`echo hunter2` run",
            r#"docker run -e "DB_PASSWORD=$(cat "/run/x cd9")" i"#,
            "PASSWORD=(hunter2 cd9)",
            r#"helm i --set "auth.password"=hunter2"#,
            "run -e 'PASSWORD'=hunter2",
            r"env 'PASSWORD=it'\''s hunter2' run",
            r#"echo "x"PASSWORD=" hunter2""#,
            "login --password hunter2",
            "x --api-key=hunter2",
            "x --client-secret 'ab cd9'",
            r#"sh -c "x --password hunter2""#,
            r#"x "--password" hunter2"#,
            "x --password -hunter2",
            "gh auth token --password hunter2",
            "vault login -method=token --password hunter2",
            "curl -u me:hunter2 h",
            "curl --user me:hunter2 h",
            "curl --user=me:hunter2 h",
            "curl -ume:hunter2 h",
            r#"curl -u "me:ab cd9" h"#,
            "curl -su me:hunter2 h",
            "curl -sSu me:hunter2 h",
            "echo token -u me:hunter2",
            "curl -u \\\n me:hunter2 h",
            "curl --user \\\n me:hunter2 h",
            "x --password \\\n hunter2",
            "password = \\\n hunter2",
            r#"curl -d '{"password": "hunter2"}' h"#,
            r#"curl -d "{\"password\": \"ab cd9\"}" h"#,
            r#"curl -d "{\"apiKey\":\"hunter2\"}" h"#,
            "http -uuser:hunter2 h",
            "mytool -uguest:hunter2",
            "docker login -uqueue:hunter2",
            "$CURL -uubuntu:hunter2 h",
            "CURL -uuser:hunter2",
            "xh -ulouis:hunter2 h",
            "svc -uu:hunter2",
            "http -uguest:hunter2 && curl h",
            "curl h; http -uuser:hunter2",
            "curl -suuser:hunter2 h",
            "password = hunter2",
            r#"db_password = "ab cd9""#,
            r#"password= "hunter2""#,
            "TOKEN := hunter2",
            "{'password' => 'hunter2'}",
            "echo ghr_hunter2 lin_oauth_hunter2 glpat-hunter2",
            "stripe listen sk_live_hunter2 pk_live_hunter2 rk_live_hunter2",
            "echo xoxa-hunter2 xoxb-1-hunter2 xoxp-hunter2 xoxr-hunter2 xoxs-hunter2",
            "echo eyJhbGciOi.eyJzdWIiOi.hunter2 x",
            "echo '-----BEGIN PRIVATE KEY-----\nhunter2\n-----END PRIVATE KEY-----' > k",
            "cat > k <<E\n-----BEGIN RSA PRIVATE KEY-----\nhunter2\ncd9\n-----END RSA PRIVATE KEY-----\nE",
            "echo '-----BEGIN OPENSSH PRIVATE KEY-----\nhunter2 cd9'",
            "echo '-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nhunter2\n-----END PGP PRIVATE KEY BLOCK-----'",
            "passwd=hunter2 run",
            "PGPASS=hunter2 DB_PASS=hunter2 MYSQL_PWD=hunter2 PASSPHRASE=hunter2 PASSWD=hunter2 run",
            "mysql_pwd=hunter2 db.pass=hunter2 x",
            r#"sqlcmd "Server=db;Pwd=hunter2;""#,
            "gpg --passphrase hunter2 -d f",
            "gpg --passphrase=hunter2 -d f",
            "x --passwd hunter2",
            "x --db-pass hunter2",
            "curl -d 'user=me&pass=hunter2' h",
            "curl 'https://h/b?sv=1&sig=hunter2'",
            "curl https://h/b?sig=hunter2",
            r#"{"passphrase": "hunter2"}"#,
            "curl -H 'Cookie: a=1; b=hunter2; c=cd9' h",
            r#"curl -H "Set-Cookie: sid=hunter2; Path=/" h"#,
            "curl -H 'cookie:sid=hunter2' h",
            "curl --header=Cookie:sid=hunter2 h",
            "curl -HCookie:sid=hunter2 h",
            "cat <<E\nCookie: a=1; b=hunter2\nE",
            r#"curl -d '{"Cookie": "a=1; b=hunter2"}' h"#,
            r#"bash -c "curl -H \"Cookie: a=1; b=hunter2\" h""#,
        ];
        for cmd in SHAPES {
            let text = bash(cmd);
            assert!(!text.contains("hunter2") && !text.contains("cd9") && text.contains("[redacted]"), "{cmd:?} -> {text:?}");
        }
        // These have an alphabet of their own.
        hidden(&[
            ("aws configure set id AKIAIOSFODNN7EXAMPLE", &["IOSFODNN7"]),
            ("echo npm_abcdefghijklmnopqrstuvwxyzabcdefghij", &["ghijklmnop"]),
            ("curl https://h/x?k=AIzaabcdefghijklmnopqrstuvwxyzabcdefghi", &["ghijklmnop"]),
        ]);
    }

    #[test]
    fn a_cookie_header_is_hidden_whole_and_a_private_key_by_its_body() {
        assert_eq!(bash("curl -H 'Cookie: a=1; b=2' https://h"), "curl -H 'Cookie: [redacted]' https://h");
        assert_eq!(bash(r#"curl -H "Set-Cookie: a=1; b=2" h"#), r#"curl -H "Set-Cookie: [redacted]" h"#);
        assert_eq!(
            bash("cat <<E\n-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\nE"),
            "cat <<E\n-----BEGIN PRIVATE KEY-----[redacted]-----END PRIVATE KEY-----\nE"
        );
    }

    #[test]
    fn names_and_shapes_that_only_look_like_a_credential_stay_visible() {
        for plain in [
            "make bypass=1",
            "jest --passWithNoTests src",
            "figma design=x assign=y signal=9",
            "PWD=/tmp/a OLDPWD=/tmp/b env",
            "echo $PWD/src ${OLDPWD}/x",
            r#"docker run -v "$PWD:/app" -v $OLDPWD:/old i"#,
            "GIT_ASKPASS=/bin/true git fetch",
            "compass: north",
            "npm_config_registry=https://r npm_package_version=1 npm ci",
            "cargo test cookie::tests",
            r#"grep -rn "Cookie:" src && ls"#,
            "cat '-----BEGIN CERTIFICATE-----' AKIA eyJ",
            "x --bypass now",
        ] {
            assert_eq!(bash(plain), plain);
        }
    }

    #[test]
    fn a_tool_name_is_masked_and_cut() {
        let secrets = ["s3cr3t-value".to_string()];
        let name = |name: &str| actions_in(&line(name, "{}"), &secrets).remove(0).tool;
        assert_eq!(name("mcp__linear__get_issue"), "mcp__linear__get_issue");
        assert_eq!(name("x-s3cr3t-value"), "x-[redacted]");
        assert_eq!(name("ghp_hunter2"), "[redacted]");
        let long = name(&"ab ".repeat(1000));
        assert_eq!(long.chars().count(), 64);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_hash_rocket_after_a_name_that_says_no_secret_is_read_as_equals() {
        assert_eq!(bash("AUTHORITY => hunter2"), "AUTHORITY =[redacted] hunter2");
        assert_eq!(bash("author => x"), "author =[redacted] x");
        assert_eq!(bash("author=> cd9"), "author=[redacted] cd9");
        // The short words change nothing about an author's name.
        assert_eq!(bash("author_pass =>x:cd9"), "author_pass =[redacted]");
    }

    /// Each command must be shown exactly so: what is hidden, and what stays readable around it.
    fn shows(cases: &[(&str, &str)]) {
        for (cmd, want) in cases {
            assert_eq!(bash(cmd), *want, "{cmd}");
        }
    }

    #[test]
    fn a_user_flag_far_into_a_command_still_hides_only_the_password() {
        // The limit on a `-u` value is on its length, not on where in the command it ends.
        let before = "x".repeat(1100);
        assert_eq!(bash(&format!("{before}; curl -u me:hunter2 h")), format!("{before}; curl -u me:[redacted] h"));
    }

    #[test]
    fn a_name_inside_an_over_long_user_value_still_hides_what_follows_it() {
        // The `-u` value ends at the space, the password's at the closing quote.
        let long = "x".repeat(1100);
        assert_eq!(bash(&format!(r#"sh -c "x -u {long}password=ab cd9" y"#)), r#"sh -c "x -u [redacted]" y"#);
    }

    #[test]
    fn a_url_password_may_start_with_a_slash_and_an_empty_one_is_not_marked() {
        shows(&[("psql postgres://kiln:/hunter2@db", "psql postgres://kiln:[redacted]@db"), ("psql postgres://kiln:@db", "psql postgres://kiln:@db")]);
    }

    #[test]
    fn a_user_flag_value_is_hidden_from_its_colon_to_its_end() {
        shows(&[
            // A password that ends in the letter the user starts with is not a quoted pair.
            ("curl -u admin:pizza h", "curl -u admin:[redacted] h"),
            // No user, and a password of digits, is not a `uid:gid` pair.
            ("curl -u :8675309 h", "curl -u :[redacted] h"),
            ("curl -u $U:hunter2 h", "curl -u $U:[redacted] h"),
            ("curl -u $'me:hunter2' h", "curl -u $'me:[redacted] h"),
        ]);
    }

    #[test]
    fn an_arrow_announces_a_value_after_a_quoted_name_or_a_space() {
        shows(&[
            ("h = {'password'=>'hunter2'}", "h = {'password'=>[redacted]}"),
            ("password =>hunter2 run", "password =>[redacted] run"),
            ("password=> hunter2 run", "password=> [redacted] run"),
            // Attached on both sides it reads as `=`: the value starts at the `>`.
            ("echo sig=>out.txt", "echo sig=[redacted]"),
            ("(sig=>", "(sig=[redacted]"),
            ("`sig=>", "`sig=[redacted]"),
            // Nothing follows, so nothing is hidden.
            ("sig =>", "sig =>"),
        ]);
    }

    #[test]
    fn a_colon_or_a_flag_needs_the_value_apart_from_the_name() {
        shows(&[("password : hunter2", "password : [redacted]"), ("x --password;ls", "x --password;ls")]);
    }

    #[test]
    fn a_name_with_nothing_after_it_inside_quotes_or_brackets_hides_nothing() {
        for cmd in [
            r#"grep "(Cookie:" src"#,
            "-u``: ",
            "x=`id -u`: ok",
            "`auth=`",
            "x=`echo sig=` y",
            "(password=)",
            r#"printf $'a' 'sig=' x"#,
            r#"echo 'a' $'b' 'sig=' x"#,
        ] {
            assert_eq!(bash(cmd), cmd);
        }
    }

    #[test]
    fn a_bracket_or_an_ansi_quote_does_not_move_where_quoting_ends() {
        shows(&[
            ("echo $x 'sig=' src", "echo $x 'sig=' src"),
            ("grep '(sig=' src", "grep '(sig=' src"),
            (r"echo $'it\'s' 'sig=' src", r"echo $'it\'s' 'sig=' src"),
            ("password => $'ab' next", "password => [redacted] next"),
            (r"password => $'ab\'cd9' next", "password => [redacted] next"),
            ("$'$'sig=$'", "$'$'sig=[redacted]"),
            ("sig=>$'$'\t", "sig=[redacted]\t"),
        ]);
    }

    #[test]
    fn a_value_stops_where_its_quoting_or_word_ends() {
        shows(&[
            (r#"sh -c "x --password '" y"#, r#"sh -c "x --password [redacted]" y"#),
            (r#"sh -c "x --password (" y"#, r#"sh -c "x --password [redacted]" y"#),
            (r#"sh -c "x --password=(" y"#, r#"sh -c "x --password=[redacted]" y"#),
            (r#"sh -c "x --password $'" y"#, r#"sh -c "x --password [redacted]" y"#),
            (r#"h="password==$'" y"#, r#"h="password==[redacted]" y"#),
            ("sh -c \"x --user\t:$'\t\" y", "sh -c \"x --user\t:[redacted]\t\" y"),
            (r#"echo "PASSWORD:=\"" done"#, r#"echo "PASSWORD:=[redacted]" done"#),
            (r#"curl -H "Cookie: a=\"" h"#, r#"curl -H "Cookie: [redacted]" h"#),
            (r#"bash -c "curl -u me:hunter2 h""#, r#"bash -c "curl -u me:[redacted] h""#),
            (r#"echo "-u$:pw ""#, r#"echo "-u$:[redacted] ""#),
            (r#"(env 'PASSWORD=it'\''s hunter2') && ls"#, r#"(env 'PASSWORD=[redacted]') && ls"#),
            ("( sig=hunter2)", "( sig=[redacted])"),
            ("`sig=hunter2` x", "`sig=[redacted]` x"),
            // A `;` parts two settings only when a name and `=` follow it: a bare `=` is still the password.
            (r#"sh -c "PASSWORD=ab;=cd9" x"#, r#"sh -c "PASSWORD=[redacted]" x"#),
        ]);
    }

    #[test]
    fn an_awkward_value_is_hidden_to_its_exact_end() {
        // These record where hiding starts and stops today, so that a change to it is noticed. They are not all chosen
        // behaviour: hiding more or less can be right, as long as no part of a secret shows.
        shows(&[
            ("$'-u: ", "$'-u: "),
            ("$'-u:: ", "$'-u:[redacted] "),
            ("$'--user=\t:--user", "$'--user=\t:[redacted]"),
            ("$'-u\n:-", "$'-u\n:-"),
            ("$'-u:$'", "$'-u:[redacted]'"),
            ("-u::", "-u:[redacted]"),
            ("-u'::,", "-u':[redacted]"),
            (r#"'-u":='"#, r#"'-u":[redacted]'"#),
            (r#"\"-u:\""#, r#"\"-u:[redacted]"#),
            (r#"echo ""Cookie:="\"" x"#, r#"echo ""Cookie:[redacted]"#),
            (r#"pass:=\"\_ "#, "pass:=[redacted]"),
            (r#""secret="+= "#, r#""secret=[redacted] "#),
            ("\"sig='\n", "\"sig=[redacted]"),
            (r#"key'=>`'"#, r#"key'=>[redacted]'"#),
            ("pass\"=>x\\\n", "pass\"=>[redacted]"),
        ]);
    }
}
