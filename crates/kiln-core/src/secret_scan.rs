//! Finds the secrets in a command line: what [`redact`](crate::claude::redact) finds, and what it does not know, which is
//! token prefixes, a password in an address, and the value that follows a name, flag or key announcing a secret. It reads shell quoting and
//! substitutions, because where such a value ends depends on them. It errs towards hiding too much.

use crate::claude::{REDACTED, redact_spans};
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// What the scanner can be inside of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Single,
    /// `$'…'`, where a backslash escapes.
    Ansi,
    Double,
    /// `\"…\"`: quotes within a quoted argument.
    Escaped,
    /// `$(…)` or `(…)`.
    Paren,
    Backtick,
}

/// Something that says a value follows at `value`.
#[derive(Debug, Clone, Copy)]
struct Announced {
    value: usize,
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `NAME=value`: the value may hold spaces when an enclosing quote says where it ends.
    Assigned,
    /// `"key": value`: a quoted value ends where JSON goes on.
    Keyed,
    /// `--password value`: one word.
    Flag,
    /// `-u user:password`: one word, of which only the password is hidden.
    User,
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a fixed pattern compiles")
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?:ghp_|ghs_|gho_|ghu_|github_pat_|lin_api_)[A-Za-z0-9_-]+"));
/// An address up to where its password starts. [`redact`](crate::claude::redact) may have hidden the scheme.
static URL_USER: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r"(?:[A-Za-z][A-Za-z0-9+.-]*|{})://[^\s/:]*:", regex::escape(REDACTED))));
/// A name that may announce a secret. A known secret already replaced may have been one too.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"(?i)[\w.-]*(?:token|secret|key|password|credential|auth)[\w.-]*|{}", regex::escape(REDACTED))));
static CONTINUED: LazyLock<Regex> = LazyLock::new(|| pattern(r"\\\r?\n"));
/// `-u` or `--user`, whose value may be attached.
static USER_FLAG: LazyLock<Regex> = LazyLock::new(|| pattern(r#"(?:^|[\s"'])(?:--user(?:=|[ \t]+)|-u[ \t]*)"#));
/// Short flags bundled with a `u` last (`-sSu`): a second reading beside [`USER_FLAG`], as `-uuser:pw` is also a `-u`.
static BUNDLED_USER_FLAG: LazyLock<Regex> = LazyLock::new(|| pattern(r#"(?:^|[\s"'])-[A-Za-z]+u[ \t]*"#));

/// The byte ranges of `text` to hide, in no order and possibly overlapping.
///
/// [`redact_spans`] and the scan each read the text as it stands, so that neither hides from the other what announces a
/// secret. The scan also reads it as a shell does, with continued lines joined.
pub(crate) fn secrets_in(text: &str) -> Vec<Range<usize>> {
    let mut spans = scan(text);
    let (joined, breaks) = join_lines(text);
    if !breaks.is_empty() {
        // The text as written is scanned too, so that joining lines only ever hides more. A value there that is nothing
        // but the backslash says nothing.
        spans.retain(|span| !text[span.clone()].trim_matches(|c: char| c == '\\' || c.is_whitespace()).is_empty());
        // A position in `joined` is this far further on in `text`.
        let place = |at: usize| at + breaks[..breaks.partition_point(|(from, _)| *from <= at)].last().map_or(0, |(_, removed)| *removed);
        spans.extend(scan(&joined).into_iter().map(|span| place(span.start)..place(span.end - 1) + 1));
    }
    spans
}

/// `text` without its backslash-newlines, and for each one where it was and how many bytes are gone by then.
fn join_lines(text: &str) -> (String, Vec<(usize, usize)>) {
    let mut joined = String::with_capacity(text.len());
    let mut breaks = Vec::new();
    let mut done = 0;
    let mut removed = 0;
    for found in CONTINUED.find_iter(text) {
        joined.push_str(&text[done..found.start()]);
        removed += found.len();
        breaks.push((joined.len(), removed));
        done = found.end();
    }
    joined.push_str(&text[done..]);
    (joined, breaks)
}

fn scan(text: &str) -> Vec<Range<usize>> {
    let mut spans = redact_spans(text, &[]);
    // What `redact` hides may have been a name: a long one with a digit. What it said cannot be judged.
    let mut announced: Vec<Announced> = spans.iter().filter_map(|run| after_name(text, run.clone(), true)).collect();
    spans.extend(TOKEN.find_iter(text).map(|m| m.range()));
    spans.extend(URL_USER.find_iter(text).filter_map(|m| url_password(text, m.end())));

    announced.extend(NAME.find_iter(text).filter_map(|name| after_name(text, name.range(), name.as_str() == REDACTED)));
    let user = |found: regex::Match| Announced { value: found.end(), kind: Kind::User };
    announced.extend(USER_FLAG.find_iter(text).map(user));
    // Other commands bundle a `u` too (`grep -ru`), so this reading is for what follows `curl`.
    if let Some(curl) = text.find("curl") {
        announced.extend(BUNDLED_USER_FLAG.find_iter(text).filter(|found| found.start() > curl).map(user));
    }
    announced.sort_by_key(|a| a.value);

    // Two readings of the quoting: a stray apostrophe (a comment, a heredoc) misleads the first, a quoted argument
    // over several lines the second. The one that hides more wins.
    let mut readings = [Reading::new(false), Reading::new(true)];
    for Announced { value, kind } in announced {
        let [whole, lines] = readings.each_mut().map(|reading| reading.at(text, value));
        let mut end = value_end(text, value, whole, kind);
        if lines != whole {
            end = end.max(value_end(text, value, lines, kind));
        }
        if kind == Kind::User {
            spans.extend(password_of(text, value..end));
        } else if end > value {
            spans.push(value..end);
            // Every later value lies within this one.
            if end == text.len() {
                break;
            }
        }
    }
    spans
}

/// The password that starts at `start`: it runs to the last `@` of the word, and may hold a `/`.
fn url_password(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = &text[start..];
    let word = &rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())];
    let at = word.rfind('@').filter(|at| *at > 0)?;
    // `host:80/path@x` has a port there, not a password.
    let digits = word.len() - word.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let port = digits > 0 && word[digits..].starts_with(['/', '?', '#']);
    (!port).then(|| start..start + at)
}

/// The part of a `user:password` word to hide. A `uid:gid` pair is not one.
fn password_of(text: &str, word: Range<usize>) -> Option<Range<usize>> {
    let value = &text[word.clone()];
    // `date -u +%H:%M`.
    if value.starts_with('+') {
        return None;
    }
    let (user, password) = value.split_once(':')?;
    let closing = value.chars().next().filter(|c| matches!(c, '"' | '\'') && value.len() > 1 && value.ends_with(*c));
    let end = word.end - usize::from(closing.is_some());
    let start = word.start + user.len() + 1;
    let numbers = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    (start < end && !(numbers(user) && numbers(password))).then_some(start..end)
}

/// Whether the name says secret, leaving out `author` and its like: asked of the forms where prose is common.
fn says_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "secret", "key", "password", "credential"].iter().any(|k| name.contains(k))
        || name.match_indices("auth").any(|(i, _)| {
            let after = &name[i + 4..];
            !after.starts_with("or") || after.starts_with("oriz") || after.starts_with("oris")
        })
}

fn spaces(text: &str) -> usize {
    text.len() - text.trim_start_matches([' ', '\t']).len()
}

/// What follows a name: an operator and a value, a flag's value, or nothing of interest.
/// A `hidden` name is one that was blanked, so it counts as saying secret.
fn after_name(text: &str, name: Range<usize>, hidden: bool) -> Option<Announced> {
    let word = &text[name.clone()];
    let mut i = name.end;
    // The name may be quoted itself: `"password": x`, `'PASSWORD'=x`.
    let quote = [r#"\""#, r"\'", "\"", "'"].iter().find(|q| text[i..].starts_with(**q));
    i += quote.map_or(0, |q| q.len());
    let before = spaces(&text[i..]);
    let rest = &text[i + before..];

    // Ruby's and PHP's `'password' => x`.
    // `NAME=>file` is a redirect, not one of these.
    if let Some(after) = rest.strip_prefix("=>")
        && (quote.is_some() || before > 0 || spaces(after) > 0)
        && (hidden || says_secret(word))
    {
        let value = i + before + 2 + spaces(after);
        return Some(Announced { value, kind: Kind::Keyed });
    }
    if let Some(operator) = ["+=", ":=", "?=", "==", "="].iter().find(|o| rest.starts_with(**o)) {
        let after = i + before + operator.len();
        let gap = spaces(&text[after..]);
        // `NAME = value` and `name= "value"`, but in `NAME= command` the value is empty.
        let skip = before > 0 || text[after + gap..].starts_with(['"', '\'', '\\']);
        return Some(Announced { value: after + if skip { gap } else { 0 }, kind: Kind::Assigned });
    }
    if let Some(after) = rest.strip_prefix(':') {
        let gap = spaces(after);
        let key = quote.is_some() || text[..name.start].ends_with(['"', '\'']);
        // Not `auth::tests`, `auth://` or `auth.rs:42`.
        let apart = (gap > 0 || key) && !after.starts_with([':', '/']);
        return (apart && (hidden || says_secret(word))).then(|| Announced { value: i + before + 1 + gap, kind: Kind::Keyed });
    }
    let flag = word.starts_with("--") && before > 0 && !rest.starts_with("--") && says_secret(word);
    flag.then(|| Announced { value: i + before, kind: Kind::Flag })
}

/// Takes one character or pair at `i`, entering or leaving what it opens or closes. `escaped` says whether `\"` opens a
/// quoted part here. Returns where to go on.
fn step(text: &str, i: usize, stack: &mut Vec<Frame>, escaped: bool) -> usize {
    let rest = &text[i..];
    let Some(c) = rest.chars().next() else {
        return text.len();
    };
    let one = i + c.len_utf8();
    let pair = one + rest[c.len_utf8()..].chars().next().map_or(0, char::len_utf8);
    let top = stack.last().copied();
    let open = |stack: &mut Vec<Frame>, frame, next| {
        stack.push(frame);
        next
    };
    let close = |stack: &mut Vec<Frame>, next| {
        stack.pop();
        next
    };
    match (top, c) {
        (Some(Frame::Single), '\'') => close(stack, one),
        (Some(Frame::Single), _) => one,
        (Some(Frame::Ansi), '\'') => close(stack, one),
        (Some(Frame::Escaped), '\\') if rest.starts_with(r#"\""#) => close(stack, pair),
        (Some(Frame::Ansi | Frame::Escaped), '\\') => pair,
        (Some(Frame::Ansi | Frame::Escaped), _) => one,
        (_, '\\') if escaped && rest.starts_with(r#"\""#) => open(stack, Frame::Escaped, pair),
        (_, '\\') => pair,
        (Some(Frame::Double), '"') => close(stack, one),
        (_, '"') => open(stack, Frame::Double, one),
        (Some(Frame::Backtick), '`') => close(stack, one),
        (_, '`') => open(stack, Frame::Backtick, one),
        (_, '$') if rest.starts_with("$(") => open(stack, Frame::Paren, pair),
        (Some(Frame::Double), _) => one,
        (_, '$') if rest.starts_with("$'") => open(stack, Frame::Ansi, pair),
        (_, '\'') => open(stack, Frame::Single, one),
        (_, '(') => open(stack, Frame::Paren, one),
        (Some(Frame::Paren), ')') => close(stack, one),
        _ => one,
    }
}

/// The quoting around each position of a text, read once from the left.
struct Reading {
    stack: Vec<Frame>,
    at: usize,
    /// Forget the quoting at each new line.
    by_line: bool,
}

impl Reading {
    fn new(by_line: bool) -> Self {
        Reading { stack: Vec::new(), at: 0, by_line }
    }

    /// What encloses `position`. Positions must not go backwards.
    fn at(&mut self, text: &str, position: usize) -> Option<Frame> {
        while self.at < position {
            let rest = &text[self.at..];
            let bare = matches!(self.stack.last(), None | Some(Frame::Paren | Frame::Backtick));
            if self.by_line && rest.starts_with('\n') {
                self.stack.clear();
                self.at += 1;
            } else if bare && rest.starts_with('#') && text[..self.at].chars().next_back().is_none_or(char::is_whitespace) {
                // A comment: its apostrophes open nothing.
                self.at += rest.find('\n').unwrap_or(rest.len());
            } else {
                let in_double = self.stack.last() == Some(&Frame::Double);
                self.at = step(text, self.at, &mut self.stack, in_double);
            }
        }
        self.stack.last().copied()
    }
}

/// Whether a quote that is followed by `after` ends the word it closes.
fn ends_word(after: &str) -> bool {
    after.chars().next().is_none_or(|c| c.is_whitespace() || ";)|<>&,}]".contains(c))
}

/// Whether a `;` or `&` followed by `after`, inside a quoted argument, parts two settings rather than being part of a
/// password: only a `name=` after it says so.
fn parts_settings(after: &str) -> bool {
    let after = after.trim_start_matches(' ');
    let name = after.trim_start_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'));
    name.len() < after.len() && name.starts_with('=')
}

/// Where the value that starts at `start`, enclosed by `outer`, ends.
fn value_end(text: &str, start: usize, outer: Option<Frame>, kind: Kind) -> usize {
    let mut closer = match outer {
        Some(Frame::Double) => Some("\""),
        Some(Frame::Single | Frame::Ansi) => Some("'"),
        Some(Frame::Escaped) => Some(r#"\""#),
        Some(Frame::Paren | Frame::Backtick) | None => None,
    };
    // What the value itself has opened.
    let mut open: Vec<Frame> = Vec::new();
    let mut i = start;
    while let Some(c) = text[i..].chars().next() {
        let rest = &text[i..];
        if let Some(&top) = open.last() {
            // The enclosing quote closes whatever simple quote the value left open.
            let simple = matches!(top, Frame::Single | Frame::Double | Frame::Escaped);
            if simple && closer.is_some_and(|q| q.len() == 1 && rest.starts_with(q)) && !(top == Frame::Double && outer == Some(Frame::Double)) {
                open.clear();
                continue;
            }
            i = step(text, i, &mut open, top == Frame::Double);
            if kind == Kind::Keyed && open.is_empty() && text[i..].starts_with([',', '}', ']']) {
                break;
            }
        } else if let Some(quote) = closer {
            if let Some(after) = rest.strip_prefix(quote) {
                if outer == Some(Frame::Single) && rest.starts_with(r"'\''") {
                    i += 4;
                    continue;
                }
                if ends_word(after) {
                    break;
                }
                // Text joined to the closing quote is still the same word.
                closer = None;
                i += quote.len();
                continue;
            }
            let spaced = matches!(kind, Kind::Flag | Kind::User) && c.is_whitespace() && i > start;
            if c == '\n' || spaced || (matches!(c, ';' | '&') && parts_settings(&rest[1..])) {
                break;
            }
            match outer {
                Some(Frame::Double) if rest.starts_with(r#"\""#) || rest.starts_with("$(") || c == '`' => i = step(text, i, &mut open, true),
                Some(Frame::Double) if c == '\'' && i == start => i = step(text, i, &mut open, false),
                Some(Frame::Single) if c == '"' && i == start => i = step(text, i, &mut open, false),
                Some(Frame::Double) if c == '\\' => i = step(text, i, &mut Vec::new(), false),
                _ => i += c.len_utf8(),
            }
        } else {
            let ends = c.is_whitespace() || (c == ')' && outer == Some(Frame::Paren)) || (c == '`' && outer == Some(Frame::Backtick));
            if ends {
                break;
            }
            i = step(text, i, &mut open, true);
        }
    }
    i
}
