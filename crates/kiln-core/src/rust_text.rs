//! Rust source read by a Rust lexer (`proc-macro2`'s): which bytes are code, which items are built only for tests, and
//! what is around a line. The brackets and items are found in its tokens; nothing is parsed beyond that. What cannot be
//! read is `None`, never a guess.

use proc_macro2::{TokenStream, TokenTree, extra::invalidate_current_thread_spans};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Space,
    Comment,
    /// A string or character literal.
    Text,
}

/// A Rust file and what each of its bytes is.
pub struct Source<'a> {
    pub text: &'a str,
    kinds: Vec<Kind>,
}

impl<'a> Source<'a> {
    /// `None` when it is no Rust: a literal, a comment or a bracket is not closed.
    pub fn read(text: &'a str) -> Option<Source<'a>> {
        // The lexer passes over a byte order mark, and its positions with it.
        if text.starts_with('\u{feff}') {
            return None;
        }
        // Between two tokens there are only spaces and comments.
        let mut kinds = vec![Kind::Space; text.len()];
        let mut at = 0;
        for (range, kind) in tokens(text)? {
            mark_comments(text, at..range.start, &mut kinds);
            at = range.end;
            kinds[range].fill(kind);
        }
        mark_comments(text, at..text.len(), &mut kinds);
        Some(Source { text, kinds })
    }

    /// The byte at `i` when it is code, else 0.
    fn code(&self, i: usize) -> u8 {
        if self.kinds.get(i) == Some(&Kind::Code) { self.text.as_bytes()[i] } else { 0 }
    }

    /// `range` with spaces for all that is not code, each byte in its place.
    pub fn code_only(&self, range: Range<usize>) -> String {
        let blank = |(i, c): (usize, char)| if self.kinds[range.start + i] == Kind::Code { c.to_string() } else { " ".repeat(c.len_utf8()) };
        self.text[range.clone()].char_indices().map(blank).collect()
    }

    /// The words that are code: names and keywords.
    pub fn code_words(&self) -> HashSet<&'a str> {
        self.words(Kind::Code)
    }

    /// The words inside string literals, where a format string names what it reads: `"{MAX}"`, `"{:>MAX$}"`.
    pub fn quoted_words(&self) -> HashSet<&'a str> {
        self.words(Kind::Text)
    }

    fn words(&self, kind: Kind) -> HashSet<&'a str> {
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*").expect("a fixed pattern"));
        WORD.find_iter(self.text).filter(|w| self.kinds[w.start()] == kind).map(|w| w.as_str()).collect()
    }

    /// Whether the line that starts at `start` starts inside a literal or a comment.
    pub fn starts_inside(&self, start: usize) -> bool {
        start > 0 && matches!(self.kinds[start - 1], Kind::Comment | Kind::Text)
    }

    /// Whether a line of code is not what it reads like: it holds a comment, or a name or a space that is not ASCII.
    pub fn is_odd(&self, range: Range<usize>) -> bool {
        let bytes = &self.text.as_bytes()[range.clone()];
        self.kinds[range].iter().zip(bytes).any(|(kind, b)| *kind == Kind::Comment || *kind != Kind::Text && !b.is_ascii())
    }

    /// Whether a literal of `range` holds a bracket or a semicolon, which would be counted as code.
    pub fn quotes_punctuation(&self, range: Range<usize>) -> bool {
        range.into_iter().any(|i| self.kinds[i] == Kind::Text && matches!(self.text.as_bytes()[i], b'(' | b')' | b'[' | b']' | b'{' | b'}' | b';'))
    }

    /// The first byte of code at or after `i`.
    fn next_code(&self, i: usize) -> Option<usize> {
        (i..self.kinds.len()).find(|&j| self.kinds[j] == Kind::Code)
    }

    /// Where the bracket closed at `close` opens.
    fn opening(&self, close: usize) -> Option<usize> {
        let mut depth = 0;
        (0..=close).rev().find(|&i| {
            depth += bracket(self.code(i));
            depth == 0
        })
    }

    /// The first byte of code of `range`, outside any bracket opened in it, that `found` accepts; a bracket that closes
    /// one opened before the range ends the search.
    fn top_level(&self, range: Range<usize>, found: impl Fn(usize) -> bool) -> Option<usize> {
        let mut depth = 0;
        for i in range {
            if depth == 0 && self.kinds[i] == Kind::Code && found(i) {
                return Some(i);
            }
            depth += bracket(self.code(i));
            if depth < 0 {
                return None;
            }
        }
        None
    }

    /// Where the bracket opened at `open` closes.
    fn closing(&self, open: usize) -> Option<usize> {
        let mut depth = 0;
        (open..self.kinds.len()).find(|&i| {
            depth += bracket(self.code(i));
            depth == 0
        })
    }

    /// Whether the braces at `open` and `close` are a generic argument (`W<{ 0 }>`, `W<1, { 0 }, 2>`), not a block.
    fn is_argument(&self, open: usize, close: usize) -> bool {
        let before = || (0..open).rev().find(|&i| self.kinds[i] == Kind::Code).map(|i| self.code(i));
        match self.next_code(close + 1).map(|i| self.code(i)) {
            Some(b'>') => true,
            Some(b',') => matches!(before(), Some(b'<' | b',')),
            _ => false,
        }
    }

    /// For the start of each line, the bracket directly around it; a line in none has none.
    pub fn enclosing(&self) -> HashMap<usize, Block> {
        self.brackets().0
    }

    /// What `enclosing` gives, and each bracket with where it closes.
    fn brackets(&self) -> (HashMap<usize, Block>, Vec<(Block, usize)>) {
        let mut around = HashMap::new();
        let mut closed = Vec::new();
        let mut open: Vec<Block> = Vec::new();
        let mut header = vec![0]; // for each open bracket and the file, where the header of a block in it would start
        for i in 0..self.kinds.len() {
            if (i == 0 || self.text.as_bytes()[i - 1] == b'\n')
                && let Some(block) = open.last()
            {
                around.insert(i, block.clone());
            }
            let start = header.last().copied().unwrap_or(0);
            match self.code(i) {
                b'(' | b'[' | b'{' => {
                    open.push(Block { open: i, header: start..i });
                    header.push(i + 1);
                }
                b @ (b')' | b']' | b'}') => {
                    header.pop();
                    let block = open.pop();
                    if b == b'}' && block.as_ref().is_some_and(|block| !self.is_argument(block.open, i)) {
                        header.pop();
                        header.push(i + 1);
                    }
                    closed.extend(block.map(|block| (block, i)));
                }
                b';' => {
                    header.pop();
                    header.push(i + 1);
                }
                _ => {}
            }
        }
        (around, closed)
    }

    /// The file with each field of a struct's value on a line of its own (`S { a, b }` as `S {`, `a,`, `b,`, `}`), as
    /// rustfmt writes a long one, so that a field added to it is an added line. `is_struct` tells by a block's header
    /// whether its braces hold a struct's fields. Left as they are: a pattern, a value with a `..` or braces inside it,
    /// one in a macro, and one with a field over several lines.
    pub fn one_field_a_line(&self, is_struct: impl Fn(&str) -> bool) -> String {
        let (_, blocks) = self.brackets();
        let macros = self.macro_bodies();
        let mut values: Vec<(Range<usize>, Vec<&str>)> = blocks
            .iter()
            .filter(|(block, _)| self.code(block.open) == b'{' && is_struct(&self.header(block)))
            .filter(|(block, close)| {
                !self.has_rest(block.open) && !macros.iter().any(|m| m.contains(&block.open)) && !self.is_pattern(*close, &blocks, &is_struct)
            })
            .filter_map(|(block, close)| Some((block.open + 1..*close, self.field_lines(block.open + 1..*close)?)))
            .collect();
        values.sort_by_key(|(body, _)| body.start);
        let (mut text, mut at) = (String::new(), 0);
        for (body, lines) in values {
            text.push_str(&self.text[at..body.start]);
            text.push('\n');
            for line in lines {
                text.push_str(line);
                text.push_str(if line.starts_with("//") || line.ends_with(',') { "\n" } else { ",\n" });
            }
            at = body.end;
        }
        text.push_str(&self.text[at..]);
        text
    }

    /// Whether the struct's braces that close at `close` are a pattern or in one: the first code after them, or after
    /// the brackets and the struct around them, is `=`, `=>`, `|`, `:`, `if` or `in`. (So is `S { a } == b`, which is none.)
    fn is_pattern(&self, close: usize, blocks: &[(Block, usize)], is_struct: &impl Fn(&str) -> bool) -> bool {
        let mut at = close;
        while let Some(next) = self.next_code(at + 1) {
            match self.code(next) {
                b'=' | b'|' | b':' => return true,
                b',' | b')' | b']' | b'}' => {}
                _ => return matches!(self.word(next), "if" | "in"),
            }
            let around = blocks.iter().filter(|(block, end)| block.open < at && at < *end).min_by_key(|(_, end)| *end);
            match around {
                Some((block, end)) if self.code(block.open) != b'{' || is_struct(&self.header(block)) => at = *end,
                _ => return false,
            }
        }
        false
    }

    /// The fields of a struct's `body`, each with its comma, and the `//` comments between them; `None` when it has
    /// none, or one that holds braces, a line break or a comment.
    fn field_lines(&self, body: Range<usize>) -> Option<Vec<&'a str>> {
        let mut lines = Vec::new();
        let mut at = body.start;
        loop {
            at += self.text[at..body.end].len() - self.text[at..body.end].trim_start().len();
            if at == body.end {
                break;
            }
            let rest = &self.text[at..body.end];
            let is_comment = rest.starts_with("//");
            let end = if is_comment {
                rest.find('\n').map_or(body.end, |n| at + n)
            } else {
                self.top_level(at..body.end, |i| self.code(i) == b',').map_or(body.end, |comma| comma + 1)
            };
            if !is_comment && ((at..end).any(|i| self.kinds[i] == Kind::Comment || self.code(i) == b'{') || self.text[at..end].trim_end().contains('\n')) {
                return None;
            }
            lines.push(self.text[at..end].trim_end());
            at = end;
        }
        (!lines.is_empty()).then_some(lines)
    }

    /// The code before a block's brace, back to the last `;`, `{` or `}` beside it: `match x`, `pub enum E`, `impl T for
    /// S`. Empty for a bracket of another kind.
    pub fn header(&self, block: &Block) -> String {
        if self.code(block.open) == b'{' { self.code_only(block.header.clone()).trim().to_string() } else { String::new() }
    }

    /// Whether the braces at `open` hold a `..` of their own: `S { a, ..b }`.
    pub fn has_rest(&self, open: usize) -> bool {
        let close = self.closing(open).unwrap_or(self.kinds.len());
        let follows = |i: usize| (0..i).rev().find(|&j| self.kinds[j] == Kind::Code).is_some_and(|j| matches!(self.code(j), b'{' | b','));
        self.top_level(open + 1..close, |i| self.code(i) == b'.' && self.code(i + 1) == b'.' && follows(i)).is_some()
    }

    /// Where the outer attribute (`#[..]`) that the code at `at` stands under ends, if it does.
    pub fn attribute_above(&self, at: usize) -> Option<usize> {
        let before = (0..at).rev().find(|&i| self.kinds[i] == Kind::Code).filter(|&i| self.code(i) == b']')?;
        self.text[..self.opening(before)?].ends_with('#').then_some(before)
    }

    /// The words of code that are not a method or a field after a dot.
    pub fn free_words(&self) -> HashSet<&'a str> {
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*").expect("a fixed pattern"));
        WORD.find_iter(self.text).filter(|w| self.kinds[w.start()] == Kind::Code && !self.text[..w.start()].ends_with('.')).map(|w| w.as_str()).collect()
    }

    /// The words that the code has once.
    pub fn words_once(&self) -> HashSet<&'a str> {
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*").expect("a fixed pattern"));
        let mut count: HashMap<&str, usize> = HashMap::new();
        for word in WORD.find_iter(self.text).filter(|w| self.kinds[w.start()] == Kind::Code) {
            *count.entry(word.as_str()).or_default() += 1;
        }
        count.into_iter().filter(|(_, n)| *n == 1).map(|(word, _)| word).collect()
    }

    /// The functions that start a line in a block whose header `is_theirs` accepts.
    pub fn methods_in(&self, is_theirs: impl Fn(&str) -> bool) -> HashSet<&'a str> {
        static METHOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^\S\n]*(?:[a-z]+ )*fn (?:r#)?([A-Za-z_]\w*)").expect("a fixed pattern"));
        let around = self.enclosing();
        let is_in = |at: usize| around.get(&at).is_some_and(|block| is_theirs(&self.header(block)));
        METHOD.captures_iter(self.text).filter(|c| c.get(0).is_some_and(|m| is_in(m.start()))).filter_map(|c| c.get(1)).map(|m| m.as_str()).collect()
    }

    /// The names called as a method: `v.len()`, `v.into::<T>()`.
    pub fn called(&self) -> HashSet<&'a str> {
        static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.\s*(?:r#)?([A-Za-z_]\w*)\s*(?:\(|::)").expect("a fixed pattern"));
        CALL.captures_iter(self.text).filter_map(|c| c.get(1)).filter(|m| self.kinds[m.start()] == Kind::Code).map(|m| m.as_str()).collect()
    }

    /// The pattern of each arm of the `match` whose braces open at `open`; `None` when they cannot be told apart.
    pub fn arm_patterns(&self, open: usize) -> Option<Vec<String>> {
        let arrow = |i: usize| self.code(i) == b'=' && self.code(i + 1) == b'>';
        let end = self.closing(open)?;
        let mut patterns = Vec::new();
        let mut i = open + 1;
        while let Some(start) = self.next_code(i).filter(|s| *s < end) {
            let at = self.top_level(start..end, arrow)?;
            // The body before it was cut at a comma of its own.
            if self.top_level(start..at, |j| self.code(j) == b',').is_some() {
                return None;
            }
            patterns.push(self.code_only(start..at).trim().to_string());
            let body = self.next_code(at + 2)?;
            i = if self.code(body) == b'{' {
                let after = self.closing(body)? + 1;
                self.next_code(after).filter(|n| self.code(*n) == b',').map_or(after, |n| n + 1)
            } else {
                let comma = self.body_end(body, end)?;
                // A body that ends in a brace needs no comma (`unsafe { 1 }`): the next arm would be read as part of it.
                if self.top_level(body..comma, arrow).is_some() {
                    return None;
                }
                comma + 1
            };
        }
        Some(patterns)
    }

    /// The comma that ends the arm's body at `from`, or `end`; one in a turbofish (`collect::<Result<A, B>>()`) does not.
    fn body_end(&self, mut from: usize, end: usize) -> Option<usize> {
        loop {
            let is_turbofish = |i: usize| self.code(i) == b'<' && self.text[..i].ends_with("::");
            let at = self.top_level(from..end, |i| self.code(i) == b',' || is_turbofish(i)).unwrap_or(end);
            if at == end || self.code(at) == b',' {
                return Some(at);
            }
            let mut depth = 0;
            let close = (at..end).find(|&i| {
                match self.code(i) {
                    b'<' => depth += 1,
                    b'>' if self.code(i - 1) != b'-' => depth -= 1,
                    _ => {}
                }
                depth == 0
            })?;
            if self.code_only(at..close).contains(['{', ';', '=']) {
                return None;
            }
            from = close + 1;
        }
    }

    /// Whether an item can start at `at`: first in the file or a block, after another item or statement, or after an
    /// inner attribute (`#![..]`). After an outer attribute it cannot: taking the item out would leave the attribute to
    /// what follows.
    fn may_start_item(&self, at: usize) -> bool {
        let Some(before) = (0..at).rev().find(|&i| self.kinds[i] == Kind::Code) else {
            return true;
        };
        match self.code(before) {
            b';' | b'{' | b'}' => true,
            b']' => self.opening(before).is_some_and(|open| self.text[..open].ends_with("#!")),
            _ => false,
        }
    }

    /// The bracketed bodies of the outermost macro calls and definitions: `name!(..)`, `macro_rules! name { .. }`.
    pub fn macro_bodies(&self) -> Vec<Range<usize>> {
        static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w\s*!\s*(?:(?:r#)?\w+\s*)?[({\[]").expect("a fixed pattern"));
        let mut bodies: Vec<Range<usize>> = Vec::new();
        for call in CALL.find_iter(&self.code_only(0..self.text.len())) {
            let open = call.end() - 1;
            if bodies.last().is_none_or(|b| open >= b.end) {
                bodies.push(open..self.closing(open).unwrap_or(self.text.len()));
            }
        }
        bodies
    }

    /// The keyword or name at `i`.
    fn word(&self, i: usize) -> &'a str {
        let end = (i..self.kinds.len()).find(|&j| !is_word(self.code(j))).unwrap_or(self.kinds.len());
        &self.text[i..end]
    }

    /// Where the item after a `#[cfg(test)]` starts (its other attributes passed over), and whether only a semicolon
    /// ends it (`use a::{b, c};`); `None` when what follows is not an item.
    fn item_kind(&self, after: usize) -> Option<(usize, bool)> {
        let mut i = self.next_code(after)?;
        while self.code(i) == b'#' && self.code(i + 1) == b'[' {
            i = self.next_code(self.closing(i + 1)? + 1)?;
        }
        let start = i;
        let mut last = "";
        loop {
            let word = self.word(i);
            let next = i + word.len();
            match word {
                "macro_rules" if self.code(next) != b'!' => return None, // any other use of the name
                "fn" | "mod" | "impl" | "trait" | "struct" | "enum" | "macro_rules" => return Some((start, false)),
                "use" | "static" | "type" => return Some((start, true)),
                "pub" | "unsafe" | "async" | "const" => {}
                "" => return None,
                _ => return (last == "const").then_some((start, true)), // `const NAME`
            }
            last = word;
            i = self.next_code(next)?;
            if word == "pub" && self.code(i) == b'(' {
                i = self.next_code(self.closing(i)? + 1)?;
            }
        }
    }

    /// Just past the item that starts at `start`: its semicolon, or the brace that closes it. A brace followed by `>` or
    /// `,` is a generic argument (`W<{ 0 }>`), which this does not read past.
    fn item_end(&self, start: usize, ends_at_semicolon: bool) -> Option<usize> {
        let end = self.top_level(start..self.kinds.len(), |i| self.code(i) == b';' || self.code(i) == b'{' && !ends_at_semicolon)?;
        if self.code(end) == b';' {
            return Some(end + 1);
        }
        let close = self.closing(end)?;
        (!self.is_argument(end, close)).then_some(close + 1)
    }

    /// The file without each item under `#[cfg(test)]` or `#[cfg(all(test, ..))]`; never `any(test, ..)` or `not(test)`,
    /// which are product code. Only an item is taken out, where an item can start (`may_start_item`): such an attribute
    /// on an arm, a field, a parameter or a statement stays, and so does one in the body of a macro, which may drop it.
    /// `None` when an item does not end.
    pub fn without_test_items(&self) -> Option<ProductCode> {
        static CFG_TEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[cfg\((?:test|all\(\s*test\s*,[^\[\]]*\))\)\]").expect("a fixed pattern"));
        let macros = self.macro_bodies();
        let (mut text, mut test_items, mut at) = (String::new(), 0, 0);
        for found in CFG_TEST.find_iter(self.text) {
            let start = found.start();
            if start < at || self.code(start) != b'#' || !self.may_start_item(start) || macros.iter().any(|m| m.contains(&start)) {
                continue;
            }
            let Some((from, ends_at_semicolon)) = self.item_kind(found.end()) else {
                continue;
            };
            text.push_str(&self.text[at..start]);
            at = self.item_end(from, ends_at_semicolon)?;
            test_items += 1;
        }
        text.push_str(&self.text[at..]);
        Some(ProductCode { text, test_items })
    }
}

/// Where each token of `text` is, in order, and what it is; a bracket is a token of its own.
fn tokens(text: &str) -> Option<Vec<(Range<usize>, Kind)>> {
    let found = lex(text);
    // The lexer keeps each text it has read until told otherwise, and the daemon runs for weeks.
    invalidate_current_thread_spans();
    found
}

fn lex(text: &str) -> Option<Vec<(Range<usize>, Kind)>> {
    let stream: TokenStream = text.parse().ok()?;
    let mut found: Vec<(Range<usize>, Kind)> = Vec::new();
    let mut open = vec![(stream.into_iter(), None)];
    while let Some((rest, close)) = open.last_mut() {
        let Some(token) = rest.next() else {
            found.extend(close.take().map(|range| (range, Kind::Code)));
            open.pop();
            continue;
        };
        let range = token.span().byte_range();
        // A doc comment comes as the tokens of `#[doc = ".."]`, each with the place of the whole comment.
        if found.last().is_some_and(|(last, _)| range.start < last.end) {
            continue;
        }
        // A lifetime against a string (`'r"x"`): Rust ends the lifetime at the quote, this lexer reads `r"x"`.
        if matches!(token, TokenTree::Literal(_))
            && found.last().is_some_and(|(last, _)| last.end == range.start && text[..last.end].ends_with('\'') && last.len() == 1)
        {
            return None;
        }
        match token {
            TokenTree::Group(group) => {
                found.push((group.span_open().byte_range(), Kind::Code));
                open.push((group.stream().into_iter(), Some(group.span_close().byte_range())));
            }
            TokenTree::Punct(p) if p.as_char() == '#' && text[range.clone()].starts_with('/') => found.push((range, Kind::Comment)),
            TokenTree::Literal(_) if !text[range.clone()].starts_with(|c: char| c.is_ascii_digit()) => found.push((range, Kind::Text)),
            _ => found.push((range, Kind::Code)),
        }
    }
    Some(found)
}

/// Mark the comments of `gap`, which holds nothing else but spaces.
fn mark_comments(text: &str, gap: Range<usize>, kinds: &mut [Kind]) {
    let mut i = gap.start;
    while let Some(start) = text[i..gap.end].find('/').map(|at| i + at) {
        let rest = &text[start..gap.end];
        let len = if rest.starts_with("//") { rest.find('\n').unwrap_or(rest.len()) } else { block_comment_len(rest) };
        kinds[start..start + len].fill(Kind::Comment);
        i = start + len;
    }
}

/// Comments nest.
fn block_comment_len(text: &str) -> usize {
    let (mut depth, mut i) = (0, 0);
    while i < text.len() {
        let two = &text.as_bytes()[i..(i + 2).min(text.len())];
        match two {
            b"/*" => (depth, i) = (depth + 1, i + 2),
            b"*/" => (depth, i) = (depth - 1, i + 2),
            _ => i += 1,
        }
        if depth == 0 {
            return i;
        }
    }
    text.len()
}

/// The bracket around a line: where it opens, and the range of its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub open: usize,
    header: Range<usize>,
}

/// A Rust file without the items built only for tests, and how many there were.
#[derive(Debug, PartialEq, Eq)]
pub struct ProductCode {
    pub text: String,
    pub test_items: usize,
}

/// 1 for a bracket that opens, -1 for one that closes.
fn bracket(b: u8) -> i32 {
    match b {
        b'(' | b'[' | b'{' => 1,
        b')' | b']' | b'}' => -1,
        _ => 0,
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str) -> String {
        Source::read(src).map_or("unread".into(), |s| s.code_only(0..src.len()))
    }

    #[test]
    fn comments_strings_and_characters_are_not_code() {
        assert_eq!(code("a // b\nc"), "a      c");
        assert_eq!(code("a/* b /* c */ d */e"), "a                 e");
        assert_eq!(code("a/**//***//* é */b//"), "a                 b  ");
        assert_eq!(code("/// d\nfn /** e */ a"), "      fn          a");
        assert_eq!(code(r#"f("a\"b",1)"#), "f(      ,1)");
        assert_eq!(code(r##"f(r#"a"b"#,br"c\",x)"##), "f(        ,      ,x)");
        assert_eq!(code(r"['{','\'','\u{7d}']<'a,'b>"), "[   ,    ,        ]<'a,'b>");
        assert_eq!(code(r#"r#r"\"";"#), "r#r    ;", "a raw name, then a string");
        // A lifetime against a string: read as one, or not at all.
        for src in [r#"'r"\"";"#, r#"'r#r"\"";"#] {
            assert!(["unread".to_string(), src.replace("\"\\\"\"", "    ")].contains(&code(src)), "{src}: {}", code(src));
        }
        assert_eq!(code("'é';\u{2028}x"), "    ;   x");
    }
    #[test]
    fn a_file_that_does_not_close_is_not_read() {
        for src in ["\"a", "r#\"a\"", "/* a", "'\\x", "fn a() {", "(]", "\u{feff}a"] {
            assert_eq!(code(src), "unread", "{src}");
        }
    }
    #[test]
    fn words_come_from_code_or_from_strings() {
        let source = Source::read("let a_1 = \"{b:>c$}\"; // d").unwrap();
        assert_eq!(source.code_words(), HashSet::from(["let", "a_1"]));
        assert_eq!(source.quoted_words(), HashSet::from(["b", "c"]));
    }
    #[test]
    fn test_items_are_taken_out_whole() {
        let product = |src: &str| Source::read(src)?.without_test_items().map(|p| (p.text, p.test_items));
        let gone = |item: &str| assert_eq!(product(&format!("a;\n#[cfg(test)]\n{item}\nb")), Some(("a;\n\nb".into(), 1)), "{item}");
        gone("mod t;");
        gone("mod t { fn a() {} }");
        gone("use a::{b, c};");
        gone("const A: [u8; 2] = [1, 2];");
        gone("static A: S = S { a: 1 };");
        gone("pub(in crate::a) const unsafe fn f() -> [u8; 2] { x }");
        gone("#[allow(dead_code)]\n// }\nstruct S(u8);");
        gone("macro_rules! m { () => {} }");
        let kept = |src: &str| assert_eq!(product(src), Some((src.into(), 0)), "{src}");
        kept("m! { #[cfg(test)]\nfn a() {} }");
        kept("m! /* x */ { #[cfg(test)]\nfn a() {} }");
        kept("match x { #[cfg(test)]\nA => 1, B => { x } }");
        kept("#[cfg(test)]\nlet a = 1;");
        kept("#[cfg(test)]\nunsafe { x }");
        kept("#[inline]\n#[cfg(test)]\nfn a() {}");
        kept("#[cfg(any(test, x))]\nfn a() {}");
        assert_eq!(product("#[cfg(test)]\nmod t"), None);
        assert_eq!(product("#[cfg(test)]\nmod t {"), None);
        assert_eq!(product("#[cfg(test)]\nfn a() -> W<{ 0 }\u{2028}> { x }"), None);
        assert_eq!(product("fn f() { #[cfg(test)] const A: u8 = 1 } fn g() { a; }"), None);
        assert_eq!(product("#[cfg(test)]\nmod t { #[cfg(test)]\nfn a() {} }\nb"), Some(("\nb".into(), 1)), "one inside another");
    }
    #[test]
    fn a_line_comes_with_the_braces_around_it() {
        let src = "x;\n/// Doc.\npub enum E {\n    A { x: u8 }, // {\n    B(\n        C\n    )\n}\nimpl T<[u8; 3]> for S {\nD\n}\nF";
        let source = Source::read(src).unwrap();
        let around = source.enclosing();
        let header = |what: &str| {
            let at = src.find(what).unwrap();
            around.get(&src[..at].rfind('\n').map_or(0, |n| n + 1)).map(|b| source.header(b))
        };
        assert_eq!(header("B(").as_deref(), Some("pub enum E"));
        assert_eq!(header("C\n").as_deref(), Some(""), "in round brackets");
        assert_eq!(header("D\n").as_deref(), Some("impl T<[u8; 3]> for S"));
        assert_eq!(header("F"), None);
        let header_of_last = |src: &str| {
            let source = Source::read(src).unwrap();
            source.enclosing().get(&(src.rfind('\n').unwrap() + 1)).map(|b| source.header(b))
        };
        assert_eq!(header_of_last("match k { A => P { a: 1 }, B => {\n} }").as_deref(), Some(", B =>"), "the arm before is not in it");
        assert_eq!(header_of_last("match f::<1, { 0 }, { 1 }>() {\n}").as_deref(), Some("match f::<1, { 0 }, { 1 }>()"));
    }
    #[test]
    fn the_arms_of_a_match_are_told_apart() {
        let patterns = |src: &str| Source::read(src).unwrap().arm_patterns(0);
        let src = "{ A | B => f(1, 2), /* => */ C { x, .. } if y => { g(); } D => { 1 }, _ => 2 }";
        assert_eq!(patterns(src).unwrap(), ["A | B", "C { x, .. } if y", "D", "_"]);
        assert_eq!(patterns("{ A, B }"), None);
        assert_eq!(patterns("{ A => unsafe { 1 } _ => 2, }"), None);
        assert_eq!(patterns("{ A => |a, B(x)| B(x), _ => 2, }"), None, "a comma between a closure's parameters");
        assert_eq!(patterns("{ A => f::<B<C, D>, fn(u8) -> E>(1), _ => a::<{ 1 }>(), }").as_deref(), None, "a block in a turbofish");
        assert_eq!(patterns("{ A => f::<B<C, D>, fn(u8) -> E>(1), _ => a < b, }").unwrap(), ["A", "_"]);
        assert_eq!(patterns("{ A => f::<fn(u8) -> E, G>(1), _ => 1 }").unwrap(), ["A", "_"]);
    }
}
