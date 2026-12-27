//! Turns Claude's `--output-format stream-json` output into one outcome. Pure:
//! it reads text and decides; running the process is the runner's job.
//!
//! Field names come from captured streams (tests/fixtures/claude-*.jsonl): the
//! `result` event carries `is_error`, `result`, `structured_output`,
//! `permission_denials[].tool_name`, `usage`, `modelUsage`, and `api_error`;
//! the `rate_limit_event` carries `rate_limit_info.unifiedWindows.*.utilization`.

use crate::provider::Outcome;
use serde_json::Value;
use std::ops::Range;

/// Token counts reported by the result event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// What one Claude run reported.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamResult {
    pub result: Option<serde_json::Value>,
    /// The result event's `result` string; `None` when absent or blank. What a station without a schema returns.
    pub text: Option<String>,
    pub is_error: bool,
    /// Claude gave up because its answers did not fit the `--json-schema`: a bad answer, not a failure of Claude's.
    /// The event's `subtype` says so; its value is the one named in the CLI, not yet seen in a captured stream.
    pub answer_refused: bool,
    pub permission_denials: Vec<String>,
    pub rate_limit_utilization: Option<f64>,
    pub model: Option<String>,
    pub usage: Option<Usage>,
}

/// The longest reason text kept.
const REASON_MAX_CHARS: usize = 200;

/// A denied tool as a name: `Bash` also carries the command's first two words (`Bash(git rev-parse)`), which says what the
/// allow-list lacks without putting the model's text in a row or a log. Only letters, digits and `_ . -` of each are kept.
fn denied_tool(denial: &Value) -> String {
    let name = string_at(denial, "tool_name").unwrap_or_else(|| "unknown".to_string());
    if name != "Bash" {
        return name;
    }
    let words: Vec<String> = denial
        .get("tool_input")
        .and_then(|input| string_at(input, "command"))
        .map(|command| {
            command
                .split_whitespace()
                .take(2)
                .map(|word| word.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')).take(24).collect::<String>())
                .filter(|word| !word.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if words.is_empty() { name } else { format!("Bash({})", words.join(" ")) }
}

/// Parses the stream: one JSON object per line, unparseable lines skipped.
/// The last `result` event decides; without one this is an error.
pub fn parse_stream(output: &str) -> Result<StreamResult, String> {
    let mut result_event: Option<Value> = None;
    let mut init_model: Option<String> = None;
    let mut utilization: Option<f64> = None;

    for event in output.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        match event.get("type").and_then(Value::as_str) {
            Some("result") => result_event = Some(event),
            Some("system") if event.get("subtype").and_then(Value::as_str) == Some("init") => {
                init_model = string_at(&event, "model");
            }
            Some("rate_limit_event") => {
                if let Some(u) = max_utilization(&event) {
                    utilization = Some(u);
                }
            }
            _ => {}
        }
    }

    let event = result_event.ok_or_else(|| "no result event".to_string())?;
    let result =
        event.get("structured_output").cloned().or_else(|| event.get("result").and_then(Value::as_str).and_then(|text| serde_json::from_str(text).ok()));
    let text = string_at(&event, "result").filter(|t| !t.trim().is_empty());
    let permission_denials = event.get("permission_denials").and_then(Value::as_array).map(|all| all.iter().map(denied_tool).collect()).unwrap_or_default();
    let model = event.get("modelUsage").and_then(Value::as_object).and_then(|m| m.keys().next().cloned()).or(init_model);
    let usage =
        event.get("usage").and_then(|u| Some(Usage { input_tokens: u.get("input_tokens")?.as_u64()?, output_tokens: u.get("output_tokens")?.as_u64()? }));

    Ok(StreamResult {
        result,
        text,
        // Fail closed: a result that does not say is not a success.
        is_error: event.get("is_error").and_then(Value::as_bool).unwrap_or(true),
        answer_refused: event.get("subtype").and_then(Value::as_str) == Some("error_max_structured_output_retries"),
        permission_denials,
        rate_limit_utilization: utilization,
        model,
        usage,
    })
}

fn string_at(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The highest utilization among the windows of a rate-limit event: the one
/// closest to its limit is the binding one.
fn max_utilization(event: &Value) -> Option<f64> {
    event.get("rate_limit_info")?.get("unifiedWindows")?.as_object()?.values().filter_map(|w| w.get("utilization")?.as_f64()).reduce(f64::max)
}

/// Decides how a run ended. Only shapes seen in captured streams are
/// recognised: a signed-out run is a result event with `is_error` and
/// `api_error` "no_credential" (captures/claude-signed-out-*.json), and an
/// expired sign-in one with `is_error`, `terminal_reason` "api_error", no
/// `api_error`, and a `result` starting "Failed to authenticate: "
/// (tests/fixtures/claude-oauth-expired.jsonl). A key the provider refuses is
/// one with `is_error`, `terminal_reason` "api_error" and `api_error_status` 401
/// (tests/fixtures/claude-key-refused.jsonl). Not 403: that is also the proxy's
/// answer to a request its policy refuses. No usage or rate-limit error has been captured, so `LimitReached` is never returned
/// and text that merely mentions a limit is a plain `Failed`.
///
/// `Succeeded` does NOT mean there were no permission denials: a denied write
/// exits 0. The runner must check `StreamResult::permission_denials` itself.
pub fn classify(exit_code: i32, output: &str) -> Outcome {
    classify_redacting(exit_code, output, &[])
}

/// Like `classify`, also redacting each of `secrets` (exact match) from any
/// failure reason, for values the runner knows it handed to Claude.
pub fn classify_redacting(exit_code: i32, output: &str, secrets: &[String]) -> Outcome {
    let parsed = match parse_stream(output) {
        Ok(p) => p,
        Err(e) => {
            return failed(format!("{e} (exit {exit_code}): {}", first_line(output)), secrets);
        }
    };
    if parsed.is_error && (result_event_api_error(output).as_deref() == Some("no_credential") || is_expired_sign_in(output) || is_refused_key(output)) {
        return Outcome::LoginError;
    }
    if parsed.is_error {
        return failed(format!("Claude reported an error (exit {exit_code}): {}", result_event_text(output)), secrets);
    }
    if exit_code != 0 {
        return failed(format!("Claude exited with code {exit_code}"), secrets);
    }
    Outcome::Succeeded
}

fn last_result_event(output: &str) -> Option<Value> {
    output.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).rfind(|e| e.get("type").and_then(Value::as_str) == Some("result"))
}

fn result_event_api_error(output: &str) -> Option<String> {
    string_at(&last_result_event(output)?, "api_error")
}

/// The captured shape of an expired OAuth sign-in: the result ended on an API error that names no `api_error`, and
/// says it failed to authenticate.
fn is_expired_sign_in(output: &str) -> bool {
    let Some(event) = last_result_event(output) else {
        return false;
    };
    string_at(&event, "terminal_reason").as_deref() == Some("api_error")
        && string_at(&event, "api_error").is_none()
        && string_at(&event, "result").is_some_and(|r| r.starts_with("Failed to authenticate: "))
}

/// The captured shape of a refused API key: the result ended on an API error whose status is 401.
fn is_refused_key(output: &str) -> bool {
    last_result_event(output).is_some_and(|event| {
        string_at(&event, "terminal_reason").as_deref() == Some("api_error") && event.get("api_error_status").and_then(Value::as_u64) == Some(401)
    })
}

fn result_event_text(output: &str) -> String {
    last_result_event(output).and_then(|e| string_at(&e, "result")).unwrap_or_default()
}

fn first_line(output: &str) -> &str {
    output.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn failed(reason: String, secrets: &[String]) -> Outcome {
    Outcome::Failed { reason: sanitise(&reason, secrets) }
}

pub(crate) const REDACTED: &str = "[redacted]";

/// Words that announce a secret value right after them.
const SECRET_KEYWORDS: [&str; 8] = ["bearer", "basic", "token", "api_key", "apikey", "api-key", "x-api-key", "authorization"];

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// Characters allowed between a keyword and its value.
fn is_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\'')
}

/// Whether a run of token characters looks like a secret by itself: an `sk-`
/// key anywhere in it, or a long mix of letters and digits.
fn looks_secret(run: &str) -> bool {
    let sk_key = run.find("sk-").is_some_and(|i| run.len() - i - 3 >= 8);
    let long_mixed = run.len() >= 32 && run.chars().any(|c| c.is_ascii_alphabetic()) && run.chars().any(|c| c.is_ascii_digit());
    sk_key || long_mixed
}

/// Redacts secrets, then trims to the reason limit (see [`redact`]).
pub fn sanitise(text: &str, secrets: &[String]) -> String {
    redact(text, secrets).chars().take(REASON_MAX_CHARS).collect()
}

/// Redacts secrets and keeps the whole text. Known secret values are
/// replaced exactly; then `sk-` keys, long letter-and-digit runs, and the
/// value following a keyword such as `Bearer`, `token=` or `x-api-key:`.
pub fn redact(text: &str, secrets: &[String]) -> String {
    redact_except(text, secrets, &[])
}

/// [`redact`] for a text that names `commits` Kiln itself knows: a full commit id is a long letter-and-digit run too, and
/// a record whose own commit is blanked is one Kiln cannot read back. Only these exact ids stay, and not one that is a known
/// secret or follows a secret's keyword.
pub fn redact_except(text: &str, secrets: &[String], commits: &[&str]) -> String {
    let text = replace_known(text, secrets);
    let mut out = String::new();
    let mut done = 0;
    for span in redact_spans(&text, commits) {
        out.push_str(&text[done..span.start]);
        out.push_str(REDACTED);
        done = span.end;
    }
    out.push_str(&text[done..]);
    out
}

/// Replaces each known secret value exactly. All are found in the text as it stands before any is replaced, so that
/// secrets inside or across one another leave no part behind.
pub(crate) fn replace_known(text: &str, secrets: &[String]) -> String {
    let mut spans = Vec::new();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        // A secret can start again inside its own occurrence, so the search goes on one character further.
        let step = secret.chars().next().map_or(1, char::len_utf8);
        let mut from = 0;
        while let Some(at) = text[from..].find(secret.as_str()).map(|i| from + i) {
            spans.push(at..at + secret.len());
            from = at + step;
        }
    }
    spans.sort_by_key(|span| span.start);

    let mut out = String::new();
    let mut done = 0;
    let mut spans = spans.into_iter().peekable();
    while let Some(mut span) = spans.next() {
        // Only what overlaps is one secret on the screen: two that merely touch stay two.
        while let Some(next) = spans.next_if(|next| next.start < span.end) {
            span.end = span.end.max(next.end);
        }
        out.push_str(&text[done..span.start]);
        out.push_str(REDACTED);
        done = span.end;
    }
    out.push_str(&text[done..]);
    out
}

/// The byte ranges [`redact_except`] hides by their shape or the keyword before them, in order.
pub(crate) fn redact_spans(text: &str, commits: &[&str]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut pending = false;
    let mut start = 0;
    while let Some(c) = text[start..].chars().next() {
        let token = is_token_char(c);
        let end = text[start..].find(|n| is_token_char(n) != token).map_or(text.len(), |i| start + i);
        let run = &text[start..end];
        if !token {
            pending = pending && run.chars().all(is_separator);
        } else {
            if pending || (looks_secret(run) && !commits.contains(&run)) {
                spans.push(start..end);
            }
            pending = SECRET_KEYWORDS.iter().any(|k| run.eq_ignore_ascii_case(k));
        }
        start = end;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRUCTURED: &str = include_str!("../tests/fixtures/claude-structured.jsonl");
    const DENIED: &str = include_str!("../tests/fixtures/claude-denied-write.jsonl");
    const SIGNED_OUT: &str = include_str!("../tests/fixtures/claude-signed-out.jsonl");
    /// Only the result event of the stream was captured.
    const OAUTH_EXPIRED: &str = include_str!("../tests/fixtures/claude-oauth-expired.jsonl");

    /// The image's Claude against a stub that answers every request 401, with the proxy's placeholder for a key.
    const KEY_REFUSED: &str = include_str!("../tests/fixtures/claude-key-refused.jsonl");

    fn failed_reason(o: Outcome) -> String {
        match o {
            Outcome::Failed { reason } => reason,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_normal_result_is_succeeded_with_the_structured_output() {
        let r = parse_stream(STRUCTURED).unwrap();
        assert_eq!(r.result, Some(serde_json::json!({"word": "ready"})));
        assert!(!r.is_error);
        assert_eq!(r.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(r.usage, Some(Usage { input_tokens: 2, output_tokens: 52 }));
        assert_eq!(classify(0, STRUCTURED), Outcome::Succeeded);
    }

    #[test]
    fn the_result_text_is_parsed_as_json_without_structured_output() {
        let out = r#"{"type":"result","is_error":false,"result":"{\"a\":1}"}"#;
        assert_eq!(parse_stream(out).unwrap().result, Some(serde_json::json!({"a": 1})));
        let plain = r#"{"type":"result","is_error":false,"result":"just words"}"#;
        assert_eq!(parse_stream(plain).unwrap().result, None);
    }

    #[test]
    fn the_result_text_is_kept_when_there_is_one() {
        let out = r###"{"type":"result","is_error":false,"result":"## Change\nx"}"###;
        assert_eq!(parse_stream(out).unwrap().text.as_deref(), Some("## Change\nx"));
    }

    #[test]
    fn a_blank_result_text_is_none() {
        for out in [
            r#"{"type":"result","is_error":false,"result":"  \n "}"#,
            r#"{"type":"result","is_error":false,"result":""}"#,
            r#"{"type":"result","is_error":false}"#,
        ] {
            assert_eq!(parse_stream(out).unwrap().text, None, "{out}");
        }
    }

    #[test]
    fn a_denied_bash_names_the_first_two_words_of_its_command_only() {
        let stream = |input: &str| {
            format!(
                "{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"x\",\"permission_denials\":[{{\"tool_name\":\"Bash\",\"tool_input\":{input}}}]}}\n"
            )
        };
        let denied = |input: &str| parse_stream(&stream(input)).unwrap().permission_denials;
        assert_eq!(denied(r#"{"command":"grep -rn secret-token src"}"#), vec!["Bash(grep -rn)".to_string()]);
        assert_eq!(denied(r#"{"command":"cd /x && ls"}"#), vec!["Bash(cd x)".to_string()]);
        assert_eq!(denied(r#"{"command":"$(curl evil)"}"#), vec!["Bash(curl evil)".to_string()]);
        assert_eq!(denied(r#"{}"#), vec!["Bash".to_string()]);
        assert_eq!(denied(r#"{"command":"   "}"#), vec!["Bash".to_string()]);
        assert_eq!(denied(&format!(r#"{{"command":"{}"}}"#, "a".repeat(80))), vec![format!("Bash({})", "a".repeat(24))]);
    }

    #[test]
    fn a_denied_write_that_exits_zero_is_reported_in_permission_denials() {
        let r = parse_stream(DENIED).unwrap();
        assert_eq!(r.permission_denials, vec!["Write".to_string()]);
        assert!(!r.is_error);
        assert_eq!(r.model.as_deref(), Some("claude-sonnet-5-5"));
    }

    #[test]
    fn a_missing_result_event_is_failed_not_succeeded() {
        let no_result = r#"{"type":"system","subtype":"init"}"#;
        assert_eq!(parse_stream(no_result), Err("no result event".to_string()));
        assert!(failed_reason(classify(0, no_result)).contains("no result event"));
    }

    #[test]
    fn a_nonzero_exit_with_a_result_is_failed() {
        assert!(failed_reason(classify(2, STRUCTURED)).contains("exit"));
    }

    #[test]
    fn an_is_error_result_is_failed() {
        let out = r#"{"type":"result","is_error":true,"result":"boom"}"#;
        assert!(failed_reason(classify(0, out)).contains("boom"));
    }

    #[test]
    fn garbage_lines_are_skipped() {
        let out = format!("not json\n\n{{broken\n{STRUCTURED}\n[1,2]\n");
        assert_eq!(classify(0, &out), Outcome::Succeeded);
    }

    #[test]
    fn a_captured_signed_out_stream_is_a_login_error() {
        assert_eq!(classify(1, SIGNED_OUT), Outcome::LoginError);
    }

    #[test]
    fn a_captured_expired_sign_in_is_a_login_error() {
        assert_eq!(classify(1, OAUTH_EXPIRED), Outcome::LoginError);
        // The text is recognised only in a result that ended on an API error.
        let other = OAUTH_EXPIRED.replace(r#""terminal_reason":"api_error""#, r#""terminal_reason":"completed""#);
        assert!(matches!(classify(1, &other), Outcome::Failed { .. }));
        let other = OAUTH_EXPIRED.replace("Failed to authenticate: ", "Failed to read: ");
        assert!(matches!(classify(1, &other), Outcome::Failed { .. }));
    }

    #[test]
    fn a_captured_refused_key_is_a_login_error_and_no_other_api_error_is() {
        assert_eq!(classify(1, KEY_REFUSED), Outcome::LoginError);
        // 403 is also what the proxy answers when its policy refuses a request, which says nothing about the key.
        for (from, to) in [
            (r#""api_error_status":401"#, r#""api_error_status":403"#),
            (r#""api_error_status":401"#, r#""api_error_status":"401""#),
            (r#""api_error_status":401"#, r#""api_error_status":null"#),
            (r#""terminal_reason":"api_error""#, r#""terminal_reason":"completed""#),
            (r#""is_error":true"#, r#""is_error":false"#),
        ] {
            let other = KEY_REFUSED.replace(from, to);
            assert_ne!(other, KEY_REFUSED, "{from}");
            assert!(matches!(classify(1, &other), Outcome::Failed { .. }), "{to}");
        }
    }

    #[test]
    fn a_login_error_and_a_limit_are_never_guessed_from_free_text() {
        // No limit shape has been captured, so none is recognised.
        for text in ["You have hit your usage limit", "rate limit reached, resets at 5pm", "Not logged in"] {
            let out = format!(r#"{{"type":"result","is_error":true,"result":"{text}"}}"#);
            assert!(matches!(classify(1, &out), Outcome::Failed { .. }), "{text}");
            assert!(matches!(classify(1, text), Outcome::Failed { .. }), "{text}");
        }
    }

    #[test]
    fn the_reason_is_trimmed_and_carries_no_bearer_token() {
        let long = "x".repeat(500);
        let out = format!(r#"{{"type":"result","is_error":true,"result":"Bearer abc.DEF-123 sk-ant-oat01-SECRETVALUE {long}"}}"#);
        let reason = failed_reason(classify(1, &out));
        assert!(reason.chars().count() <= 200);
        assert!(!reason.contains("abc.DEF-123"));
        assert!(!reason.contains("SECRETVALUE"));
        assert!(!reason.contains("sk-ant"));
        let raw = failed_reason(classify(1, "Authorization: Bearer tok123456 sk-abcdef123456"));
        assert!(!raw.contains("tok123456") && !raw.contains("abcdef123456"));
    }

    #[test]
    fn the_rate_limit_event_utilization_is_read() {
        // five_hour 0.21, seven_day 0.49: the higher one is the binding window.
        let r = parse_stream(STRUCTURED).unwrap();
        assert_eq!(r.rate_limit_utilization, Some(0.49));
        let none = parse_stream(r#"{"type":"result","is_error":false}"#).unwrap();
        assert_eq!(none.rate_limit_utilization, None);
    }

    #[test]
    fn a_result_without_is_error_fails_closed() {
        let out = r#"{"type":"result","result":"fine"}"#;
        assert!(parse_stream(out).unwrap().is_error);
        assert!(matches!(classify(0, out), Outcome::Failed { .. }));
    }

    fn reason_of(text: &str) -> String {
        failed_reason(classify(1, text))
    }

    #[test]
    fn other_secret_shapes_are_redacted() {
        let cases = [
            (r#"{"token":"AAAA-secret-1"}"#, "AAAA-secret-1"),
            ("api_key=hunter2value", "hunter2value"),
            (r#"{"apiKey":"zzz-secret-2"}"#, "zzz-secret-2"),
            ("Authorization:Bearer nospace-secret-3", "nospace-secret-3"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("x-api-key: header-secret-4", "header-secret-4"),
            ("token plainsecret5", "plainsecret5"),
            ("failed:sk-ant-oat01-MIDWORD6 end", "MIDWORD6"),
            ("xsk-abcdefghij7", "abcdefghij7"),
            ("leaked 0123456789abcdefghijklmnopqrstuvwxyz0123 here", "0123456789abcdefghijklmnopqrstuvwxyz0123"),
        ];
        for (text, secret) in cases {
            assert!(!reason_of(text).contains(secret), "{text}");
            let wrapped = format!(r#"{{"type":"result","is_error":true,"result":{text:?}}}"#);
            assert!(!reason_of(&wrapped).contains(secret), "{wrapped}");
        }
    }

    #[test]
    fn an_sk_key_is_hidden_from_eight_characters_after_its_prefix() {
        assert_eq!(redact("k sk-1234567 end", &[]), "k sk-1234567 end");
        assert_eq!(redact("k sk-12345678 end", &[]), "k [redacted] end");
        // What comes before the prefix does not count towards the eight.
        assert_eq!(redact("k abcdef-sk-1234567 end", &[]), "k abcdef-sk-1234567 end");
        assert_eq!(redact("k abcdef-sk-12345678 end", &[]), "k [redacted] end");
    }

    #[test]
    fn known_secrets_inside_or_across_one_another_leave_no_part_behind() {
        let hidden = |text: &str, secrets: &[&str]| redact(text, &secrets.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(hidden("run zz-abcdEFGH-yy now", &["abcdEFGH", "zz-abcdEFGH-yy"]), "run [redacted] now");
        assert_eq!(hidden("run abcdEFGHijkl now", &["abcdEFGH", "EFGHijkl"]), "run [redacted] now");
        assert_eq!(hidden("run abababababab! now", &["abababab"]), "run [redacted]! now");
        assert_eq!(hidden("run abcdEFGHabcdEFGH now", &["abcdEFGH"]), "run [redacted][redacted] now");
        assert_eq!(hidden("run ééééééééé now", &["éééééééé"]), "run [redacted] now");
    }

    #[test]
    fn exact_secrets_are_redacted() {
        let out = r#"{"type":"result","is_error":true,"result":"bad value hunter2 here"}"#;
        let o = classify_redacting(1, out, &["hunter2".to_string(), String::new()]);
        let reason = failed_reason(o);
        assert!(!reason.contains("hunter2") && reason.contains("here"));
    }

    #[test]
    fn a_normal_sentence_is_left_intact() {
        let out = r#"{"type":"result","is_error":true,"result":"The build failed on step 3 of 7."}"#;
        assert_eq!(reason_of(out), "Claude reported an error (exit 1): The build failed on step 3 of 7.");
    }

    #[test]
    fn a_record_keeps_the_commit_it_names_and_nothing_else_that_looks_secret() {
        let (head, other) = ("1dfe5a6c84f4344cc9f70e083334335b52d0391f", "b41ea4189317bdce5a47ea9eb20503ed81240234");
        let kept = |text: &str, secrets: &[String]| redact_except(text, secrets, &[head]);
        assert_eq!(kept(&format!("red `{head}` {other}"), &[]), format!("red `{head}` [redacted]"));
        assert_eq!(kept(&format!("{head}0 token={head}"), &[]), "[redacted] token=[redacted]");
        assert_eq!(kept(head, &[head.to_string()]), "[redacted]");
        assert_eq!(redact(head, &[]), "[redacted]");
    }

    #[test]
    fn redact_keeps_a_long_text_whole_and_sanitise_still_clips() {
        let secret = vec!["hunter2-the-secret".to_string()];
        let long = format!("{} hunter2-the-secret", "word ".repeat(100));
        let redacted = redact(&long, &secret);
        assert!(redacted.len() > 400 && !redacted.contains("hunter2"));
        assert_eq!(sanitise(&long, &secret).chars().count(), 200);
    }
}
