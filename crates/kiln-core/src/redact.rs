//! Hides secrets in text before it is stored, logged or sent anywhere. Pure: it reads text and returns text.
//!
//! What it finds: the exact values it is told of, `sk-` keys, long letter-and-digit runs, and the value after a keyword
//! such as `Bearer`, `token=` or `x-api-key:`.

use std::ops::Range;

/// The longest reason text kept.
const REASON_MAX_CHARS: usize = 200;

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
pub fn redact_reason(text: &str, secrets: &[String]) -> String {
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
    fn a_record_keeps_the_commit_it_names_and_nothing_else_that_looks_secret() {
        let (head, other) = ("1dfe5a6c84f4344cc9f70e083334335b52d0391f", "b41ea4189317bdce5a47ea9eb20503ed81240234");
        let kept = |text: &str, secrets: &[String]| redact_except(text, secrets, &[head]);
        assert_eq!(kept(&format!("red `{head}` {other}"), &[]), format!("red `{head}` [redacted]"));
        assert_eq!(kept(&format!("{head}0 token={head}"), &[]), "[redacted] token=[redacted]");
        assert_eq!(kept(head, &[head.to_string()]), "[redacted]");
        assert_eq!(redact(head, &[]), "[redacted]");
    }

    #[test]
    fn redact_keeps_a_long_text_whole_and_redact_reason_still_clips() {
        let secret = vec!["hunter2-the-secret".to_string()];
        let long = format!("{} hunter2-the-secret", "word ".repeat(100));
        let redacted = redact(&long, &secret);
        assert!(redacted.len() > 400 && !redacted.contains("hunter2"));
        assert_eq!(redact_reason(&long, &secret).chars().count(), 200);
    }
}
