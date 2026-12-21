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
        let word_before = i > 0 && is_word(bytes[i - 1]);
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
/// are product code. Only an item is taken out: such an attribute on an arm, a field or a statement stays, and so does
/// one below another attribute, which would be left to hold what follows. `None` when an item does not end.
pub fn without_test_items(src: &str) -> Option<ProductCode> {
    static CFG_TEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[cfg\((?:test|all\(\s*test\s*,[^\[\]]*\))\)\]").expect("a fixed pattern"));
    let mask = code_mask(src);
    let (mut text, mut test_items, mut at) = (String::new(), 0, 0);
    for found in CFG_TEST.find_iter(src) {
        if found.start() < at || !mask[found.start()] || last_code_byte(src, &mask, found.start()) == Some(b']') {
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

fn last_code_byte(src: &str, mask: &[bool], before: usize) -> Option<u8> {
    let bytes = src.as_bytes();
    (0..before).rev().find(|&i| mask[i] && !bytes[i].is_ascii_whitespace()).map(|i| bytes[i])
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

/// Just past the item that starts at `start`: its semicolon, or the brace that closes it.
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
            return Some(i + 1);
        }
    }
    None
}

/// The line that opens the braces `at` is in, trimmed.
pub fn enclosing_line<'a>(src: &'a str, mask: &[bool], at: usize) -> Option<&'a str> {
    let mut depth = 0;
    for (i, b) in src.bytes().enumerate().take(at).filter(|(i, _)| mask[*i]).collect::<Vec<_>>().into_iter().rev() {
        match b {
            b'}' => depth += 1,
            b'{' if depth == 0 => {
                let from = src[..i].rfind('\n').map_or(0, |n| n + 1);
                return src[from..].lines().next().map(str::trim);
            }
            b'{' => depth -= 1,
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
        let gone = |item: &str| assert_eq!(product(&format!("a\n#[cfg(test)]\n{item}\nb")), Some(("a\n\nb".into(), 1)), "{item}");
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
    fn the_enclosing_line_skips_closed_braces() {
        let src = "enum E {\n    A { x: u8 }, // {\n    B\n}\nC";
        let mask = code_mask(src);
        assert_eq!(enclosing_line(src, &mask, src.find('B').unwrap()), Some("enum E {"));
        assert_eq!(enclosing_line(src, &mask, src.find('C').unwrap()), None);
    }
}
