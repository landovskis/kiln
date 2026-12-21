//! Rust source read as text, as `gate.py` reads it (`faults.py`: `code_mask`, `test_items`): which bytes are code, and
//! which items are built only for tests. Nothing is parsed beyond that. What cannot be read is `None`, never a guess.

use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// True for each byte of code, false inside comments, strings and character literals.
pub fn code_mask(src: &str) -> Vec<bool> {
    static RAW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r##"^[bc]?r(#*)""##).expect("a fixed pattern"));
    let bytes = src.as_bytes();
    let mut mask = vec![true; bytes.len()];
    let find = |what: &str, from: usize| src.get(from..).and_then(|rest| rest.find(what)).map(|at| from + at);
    let mut i = 0;
    while i < bytes.len() {
        // A lifetime's quote counts too: `'r"x"` is a lifetime and a plain string.
        let word_before = i > 0 && (is_word(bytes[i - 1]) || bytes[i - 1] == b'\'' && mask[i - 1]);
        let end = match bytes[i] {
            b'/' if bytes[i..].starts_with(b"//") => find("\n", i).unwrap_or(bytes.len()),
            b'/' if bytes[i..].starts_with(b"/*") => block_comment_end(bytes, i),
            b'b' | b'c' | b'r' if !word_before && RAW.is_match(&src[i..]) => {
                let open = RAW.captures(&src[i..]).expect("matched above");
                let close = format!("\"{}", &open[1]);
                find(&close, i + open[0].len()).map_or(bytes.len(), |at| at + close.len())
            }
            b'"' => string_end(bytes, i),
            b'\'' => char_end(src, i),
            _ => i,
        };
        if end == i {
            i += 1;
        } else {
            let end = end.min(bytes.len());
            mask[i..end].fill(false);
            i = end;
        }
    }
    mask
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

/// Comments nest.
fn block_comment_end(bytes: &[u8], start: usize) -> usize {
    let (mut depth, mut j) = (1, start + 2);
    while j < bytes.len() && depth > 0 {
        if bytes[j..].starts_with(b"/*") {
            (depth, j) = (depth + 1, j + 2);
        } else if bytes[j..].starts_with(b"*/") {
            (depth, j) = (depth - 1, j + 2);
        } else {
            j += 1;
        }
    }
    j
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    while j < bytes.len() && bytes[j] != b'"' {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    j + 1
}

/// The end of a character literal, or `start` for a lifetime.
fn char_end(src: &str, start: usize) -> usize {
    let mut rest = src[start + 1..].chars();
    match rest.next() {
        // The escaped character may itself be a quote, so the search starts after it.
        Some('\\') => {
            let escaped = rest.next().map_or(0, char::len_utf8);
            let from = start + 2 + escaped;
            src[from..].find('\'').map_or(src.len(), |at| from + at + 1)
        }
        Some(c) if rest.next() == Some('\'') => start + 1 + c.len_utf8() + 1,
        _ => start,
    }
}

/// The words of the code of `src`: names and keywords, none from a comment or a literal.
pub fn code_words(src: &str) -> HashSet<&str> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*").expect("a fixed pattern"));
    let mask = code_mask(src);
    WORD.find_iter(src).filter(|w| mask[w.start()]).map(|w| w.as_str()).collect()
}

/// A Rust file without the items built only for tests, and how many there were.
pub struct ProductCode {
    pub text: String,
    pub test_items: usize,
}

/// `src` without each item under `#[cfg(test)]` or `#[cfg(all(test, ..))]`; never `any(test, ..)` or `not(test)`, which
/// are product code. Only an item is taken out, where an item can start (`may_start_item`): such an attribute on an arm,
/// a field, a parameter or a statement stays, and so does one in the braces of a macro, which may drop it. `None` when
/// an item does not end, or for a space that Rust reads as one and few readers see.
pub fn without_test_items(src: &str) -> Option<ProductCode> {
    static CFG_TEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[cfg\((?:test|all\(\s*test\s*,[^\[\]]*\))\)\]").expect("a fixed pattern"));
    if src.contains(['\u{85}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let mask = code_mask(src);
    let macros = macro_bodies(src, &mask);
    let (mut text, mut test_items, mut at) = (String::new(), 0, 0);
    for found in CFG_TEST.find_iter(src) {
        if found.start() < at || !mask[found.start()] || !may_start_item(src, &mask, found.start()) || macros.iter().any(|m| m.contains(&found.start())) {
            continue;
        }
        let Some((from, ends_at_semicolon)) = item_kind(src, &mask, found.end()) else {
            continue;
        };
        text.push_str(&src[at..found.start()]);
        at = item_end(src, &mask, from, ends_at_semicolon)?;
        test_items += 1;
    }
    text.push_str(&src[at..]);
    Some(ProductCode { text, test_items })
}

/// The last byte of code before `i` that is not a space.
fn previous_code(src: &str, mask: &[bool], i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    (0..i).rev().find(|&j| mask[j] && !bytes[j].is_ascii_whitespace())
}

/// Whether an item can start at `at`: first in the file or a block, after another item or statement, or after an inner
/// attribute (`#![..]`). After an outer attribute it cannot: taking the item out would leave the attribute to what
/// follows.
fn may_start_item(src: &str, mask: &[bool], at: usize) -> bool {
    let Some(before) = previous_code(src, mask, at) else {
        return true;
    };
    match src.as_bytes()[before] {
        b';' | b'{' | b'}' => true,
        b']' => opening(src, mask, before).is_some_and(|open| src[..open].ends_with("#!")),
        _ => false,
    }
}

/// The bracketed bodies of the outermost macro calls and definitions: `name!(..)`, `macro_rules! name { .. }`.
fn macro_bodies(src: &str, mask: &[bool]) -> Vec<std::ops::Range<usize>> {
    static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9_]\s*!\s*(?:[A-Za-z_]\w*\s*)?[({\[]").expect("a fixed pattern"));
    let mut bodies: Vec<std::ops::Range<usize>> = Vec::new();
    for call in CALL.find_iter(src).filter(|c| mask[c.start()]) {
        let open = call.end() - 1;
        if bodies.last().is_none_or(|b| open >= b.end) {
            bodies.push(open..closing(src, mask, open).unwrap_or(src.len()));
        }
    }
    bodies
}

/// The first byte of code at or after `i` that is not a space.
fn next_code(src: &str, mask: &[bool], i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    (i..bytes.len()).find(|&j| mask[j] && !bytes[j].is_ascii_whitespace())
}

/// Where the item after a `#[cfg(test)]` starts (its other attributes passed over), and whether only a semicolon ends
/// it (`use a::{b, c};`); `None` when what follows is not an item.
fn item_kind(src: &str, mask: &[bool], after: usize) -> Option<(usize, bool)> {
    let bytes = src.as_bytes();
    let mut i = next_code(src, mask, after)?;
    while src[i..].starts_with("#[") {
        i = next_code(src, mask, closing(src, mask, i + 1)? + 1)?;
    }
    let start = i;
    let mut last = "";
    loop {
        let len = bytes[i..].iter().take_while(|b| is_word(**b)).count();
        let word = &src[i..i + len];
        match word {
            "macro_rules" if !src[i + len..].starts_with('!') => return None, // any other use of the name
            "fn" | "mod" | "impl" | "trait" | "struct" | "enum" | "macro_rules" => return Some((start, false)),
            "use" | "static" | "type" => return Some((start, true)),
            "pub" | "unsafe" | "async" | "const" => {}
            "" => return None,
            _ => return (last == "const").then_some((start, true)), // `const NAME`
        }
        last = word;
        i = next_code(src, mask, i + len)?;
        if word == "pub" && bytes[i] == b'(' {
            i = next_code(src, mask, closing(src, mask, i)? + 1)?;
        }
    }
}

/// Where the bracket opened at `open` closes.
fn closing(src: &str, mask: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, b) in src.bytes().enumerate().skip(open).filter(|(i, _)| mask[*i]) {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(i);
        }
    }
    None
}

/// Where the bracket closed at `close` opens.
fn opening(src: &str, mask: &[bool], close: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth = 0;
    for i in (0..=close).rev().filter(|i| mask[*i]) {
        match bytes[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(i);
        }
    }
    None
}

/// Just past the item that starts at `start`: its semicolon, or the brace that closes it. A brace followed by `>` or `,`
/// is a generic argument (`W<{ 0 }>`), which this does not read past.
fn item_end(src: &str, mask: &[bool], start: usize, ends_at_semicolon: bool) -> Option<usize> {
    let mut depth = 0;
    for (i, b) in src.bytes().enumerate().skip(start).filter(|(i, _)| mask[*i]) {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
        if depth == 0 && (b == b';' || b == b'}' && !ends_at_semicolon) {
            let next = next_code(src, mask, i + 1).map(|n| src.as_bytes()[n]);
            return (b == b';' || !matches!(next, Some(b'>' | b','))).then_some(i + 1);
        }
    }
    None
}

/// The braces around a place in the source, and the code before them back to the last `;`, `{` or `}`: `match x`,
/// `pub enum E`, `impl T for S`.
pub struct Enclosing {
    pub header: String,
    pub open: usize,
}

pub fn enclosing(src: &str, mask: &[bool], at: usize) -> Option<Enclosing> {
    let bytes = src.as_bytes();
    let mut depth = 0;
    let open = (0..at).rev().filter(|i| mask[*i]).find(|&i| {
        match bytes[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => depth -= 1,
            _ => {}
        }
        depth < 0
    })?;
    if bytes[open] != b'{' {
        return None;
    }
    let from = (0..open).rev().find(|&i| mask[i] && matches!(bytes[i], b';' | b'{' | b'}')).map_or(0, |i| i + 1);
    Some(Enclosing { header: code_only(&src[from..open], &mask[from..open]).trim().to_string(), open })
}

/// `src` with a space for each byte that is not code.
fn code_only(src: &str, mask: &[bool]) -> String {
    src.char_indices().map(|(i, c)| if mask[i] { c } else { ' ' }).collect()
}

/// The pattern of each arm of the `match` whose braces open at `open`; `None` when they cannot be told apart.
pub fn arm_patterns(src: &str, mask: &[bool], open: usize) -> Option<Vec<String>> {
    let bytes = src.as_bytes();
    let end = closing(src, mask, open)?;
    let mut patterns = Vec::new();
    let mut i = open + 1;
    while let Some(start) = next_code(src, mask, i).filter(|s| *s < end) {
        let arrow = top_level(src, mask, start..end, |j| bytes[j..].starts_with(b"=>"))?;
        patterns.push(code_only(&src[start..arrow], &mask[start..arrow]).trim().to_string());
        let body = next_code(src, mask, arrow + 2)?;
        i = if bytes[body] == b'{' {
            let after = closing(src, mask, body)? + 1;
            next_code(src, mask, after).filter(|n| bytes[*n] == b',').map_or(after, |n| n + 1)
        } else {
            top_level(src, mask, body..end, |j| bytes[j] == b',').map_or(end, |j| j + 1)
        };
    }
    Some(patterns)
}

/// The first byte of code of `range`, outside any bracket opened in it, that `found` accepts.
fn top_level(src: &str, mask: &[bool], range: std::ops::Range<usize>, found: impl Fn(usize) -> bool) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth = 0;
    for i in range.filter(|i| mask[*i]) {
        if depth == 0 && found(i) {
            return Some(i);
        }
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str) -> String {
        src.bytes().zip(code_mask(src)).map(|(b, is_code)| if is_code { b as char } else { '.' }).collect()
    }

    #[test]
    fn comments_strings_and_characters_are_not_code() {
        assert_eq!(code("a // b\nc"), "a ....\nc");
        assert_eq!(code("a /* b /* c */ d */ e"), "a ................. e");
        assert_eq!(code(r#"f("a\"b", 1)"#), "f(......, 1)");
        assert_eq!(code(r##"f(r#"a"b"#, br"c\", x)"##), "f(........, ......, x)");
        assert_eq!(code(r"['{', '\'', '\\', '\u{7d}'] <'a, 'b>"), "[..., ...., ...., ........] <'a, 'b>");
        assert_eq!(code("'é'; x"), "....; x");
        assert_eq!(code("r#type \"open"), "r#type .....");
        assert_eq!(code("bar\"x\""), "bar...");
    }
    #[test]
    fn words_come_from_code_alone() {
        assert_eq!(code_words("let a_1 = \"b\"; // c"), HashSet::from(["let", "a_1"]));
    }
    #[test]
    fn test_items_are_taken_out_whole() {
        let product = |src: &str| without_test_items(src).map(|p| (p.text, p.test_items));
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
        kept("m! { #[cfg(test)]\nA => 1, B => { x } }");
        kept("#[cfg(test)]\nlet a = 1;");
        kept("#[cfg(test)]\nunsafe { x }");
        kept("#[inline]\n#[cfg(test)]\nfn a() {}");
        kept("#[cfg(any(test, x))]\nfn a() {}");
        assert_eq!(product("#[cfg(test)]\nmod t {"), None);
        assert_eq!(product("fn f() { #[cfg(test)] const A: u8 = 1 } fn g() { a; }"), None);
        assert_eq!(product("#[cfg(test)]\nmod t { #[cfg(test)]\nfn a() {} }\nb"), Some(("\nb".into(), 1)), "one inside another");
    }
    #[test]
    fn the_enclosing_braces_come_with_their_header() {
        let src = "x;\n/// Doc.\npub enum E {\n    A { x: u8 }, // {\n    B(\n        C\n    )\n}\nD";
        let mask = code_mask(src);
        let header = |what: char| enclosing(src, &mask, src.rfind(what).unwrap()).map(|e| e.header);
        assert_eq!(header('B').as_deref(), Some("pub enum E"));
        assert_eq!(header('C'), None, "in round brackets");
        assert_eq!(header('D'), None);
    }
    #[test]
    fn the_arms_of_a_match_are_told_apart() {
        let src = "{ A | B => f(1, 2), /* => */ C { x, .. } if y => { g(); } D => { 1 }, _ => 2 }";
        let patterns = arm_patterns(src, &code_mask(src), 0).unwrap();
        assert_eq!(patterns, ["A | B", "C { x, .. } if y", "D", "_"]);
        assert_eq!(arm_patterns("{ A, B }", &[true; 8], 0), None);
    }
}
