//! What the import lets a commit change in Bazel's `BUILD.bazel` files and in `bazel/slices.bzl`. The content is
//! hostile: a file is read as Starlark tokens, so that text in a string or a comment is never taken for code, and
//! whatever is not one of the shapes known here is refused.

use crate::implement::import_rules::align;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

/// The attributes of a rule that list what it depends on.
const DEPENDENCY_ATTRIBUTES: &[&str] = &["deps", "crates", "dev_crates", "proc_macro_crates", "dev_proc_macro_crates", "proc_macro_deps"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind<'a> {
    /// A string, with its text when it is written `"..."` on one line with no prefix or escape.
    Str(Option<&'a str>),
    /// A name, keyword or number.
    Word(&'a str),
    /// A bracket, a separator or a run of operator characters.
    Mark(&'a str),
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    kind: Kind<'a>,
    start: usize,
    end: usize,
}

/// The tokens of a Starlark file; `None` for what is not read here: a control character but newline and tab (a carriage
/// return may end a line for Bazel and not for us), a string left open, brackets that do not pair, or any other
/// character outside strings and comments.
fn lex(text: &str) -> Option<Vec<Token<'_>>> {
    if text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return None;
    }
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let is_operator = |b: u8| b"=<>!+-*/%&|^~".contains(&b);
    let (mut tokens, mut open, mut at) = (Vec::new(), Vec::new(), 0);
    while at < bytes.len() {
        let (start, b) = (at, bytes[at]);
        let kind = match b {
            b' ' | b'\t' | b'\n' => {
                at += 1;
                continue;
            }
            b'#' => {
                at = text[at..].find('\n').map_or(text.len(), |n| at + n);
                continue;
            }
            b'"' | b'\'' => {
                let (end, plain) = string_end(text, at)?;
                at = end;
                Kind::Str(plain)
            }
            _ if is_word(b) => {
                while at < bytes.len() && is_word(bytes[at]) {
                    at += 1;
                }
                let word = &text[start..at];
                if matches!(word, "r" | "b" | "rb" | "br") && matches!(bytes.get(at), Some(b'"' | b'\'')) {
                    at = string_end(text, at)?.0;
                    Kind::Str(None)
                } else {
                    Kind::Word(word)
                }
            }
            b'(' | b'[' | b'{' => {
                open.push(b);
                at += 1;
                Kind::Mark(&text[start..at])
            }
            b')' | b']' | b'}' => {
                let pair = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                if open.pop() != Some(pair) {
                    return None;
                }
                at += 1;
                Kind::Mark(&text[start..at])
            }
            b',' | b':' | b'.' | b';' => {
                at += 1;
                Kind::Mark(&text[start..at])
            }
            _ if is_operator(b) => {
                while at < bytes.len() && is_operator(bytes[at]) {
                    at += 1;
                }
                Kind::Mark(&text[start..at])
            }
            _ => return None,
        };
        tokens.push(Token { kind, start, end: at });
    }
    open.is_empty().then_some(tokens)
}

/// Where the string whose quote is at `at` ends, and its text when it is a plain one.
fn string_end(text: &str, at: usize) -> Option<(usize, Option<&str>)> {
    let bytes = text.as_bytes();
    let quote = bytes[at];
    let is_triple = bytes[at..].starts_with(&[quote; 3]);
    let width = if is_triple { 3 } else { 1 };
    let (mut i, mut is_plain) = (at + width, quote == b'"' && !is_triple);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                is_plain = false;
                i += 2;
                continue;
            }
            b'\n' if !is_triple => return None,
            b if b == quote && (!is_triple || bytes[i..].starts_with(&[quote; 3])) => {
                return Some((i + width, is_plain.then(|| &text[at + 1..i])));
            }
            _ => i += 1,
        }
    }
    None
}

fn mark(tokens: &[Token], at: usize, is: &str) -> bool {
    tokens.get(at).is_some_and(|t| t.kind == Kind::Mark(is))
}

/// Whether the token at `at` is the first of its line, at the margin.
fn at_margin(text: &str, token: &Token) -> bool {
    token.start == 0 || text.as_bytes()[token.start - 1] == b'\n'
}

/// Whether the token at `at` is on a later line than the one before it, or there is none.
fn ends_line(text: &str, tokens: &[Token], at: usize) -> bool {
    tokens.get(at).is_none_or(|next| at == 0 || text[tokens[at - 1].end..next.start].contains('\n'))
}

/// A value that only lists: plain lists of strings, names, and `[dep + ":target" for dep in NAME]`, joined by `+`.
#[derive(Default)]
struct Value {
    /// Where the strings of its lists start.
    elements: Vec<usize>,
    /// The tokens that name something.
    names: Vec<usize>,
}

/// The value that starts at `at`, and the token after it.
fn value(tokens: &[Token], mut at: usize) -> Option<(Value, usize)> {
    let mut found = Value::default();
    loop {
        match tokens.get(at)?.kind {
            Kind::Word(_) => {
                found.names.push(at);
                at += 1;
            }
            Kind::Mark("[") if let Some((name, next)) = targets_of(tokens, at) => {
                found.names.push(name);
                at = next;
            }
            Kind::Mark("[") => {
                at += 1;
                while let Some(Token { kind: Kind::Str(_), start, .. }) = tokens.get(at) {
                    found.elements.push(*start);
                    at += 1;
                    if !mark(tokens, at, ",") {
                        break;
                    }
                    at += 1;
                }
                if !mark(tokens, at, "]") {
                    return None;
                }
                at += 1;
            }
            _ => return None,
        }
        if !mark(tokens, at, "+") {
            return Some((found, at));
        }
        at += 1;
    }
}

/// How many tokens `[dep + ":target" for dep in NAME]` has.
const COMPREHENSION: usize = 9;

/// The token of `NAME`, and the token after the whole, in the `[dep + ":target" for dep in NAME]` that starts at `at`: one target of each package that
/// `NAME` lists.
fn targets_of(tokens: &[Token], at: usize) -> Option<(usize, usize)> {
    let kinds: Vec<Kind> = tokens.get(at..at + COMPREHENSION)?.iter().map(|t| t.kind).collect();
    match kinds[..] {
        [
            _,
            Kind::Word(item),
            Kind::Mark("+"),
            Kind::Str(Some(target)),
            Kind::Word("for"),
            Kind::Word(again),
            Kind::Word("in"),
            Kind::Word(_),
            Kind::Mark("]"),
        ] if item == again && target.starts_with(':') => Some((at + 7, at + COMPREHENSION)),
        _ => None,
    }
}

/// Where the strings start that are elements of a dependency list: a list written in a dependency attribute of a
/// top-level call, or in the constant of this package (`_CRATES = [..]`) that such attributes, and nothing else, use.
fn dependency_elements(text: &str, tokens: &[Token]) -> HashSet<usize> {
    let mut attributes: Vec<Value> = Vec::new();
    // Each constant with the token that defines it; `None` for one defined twice or as something else.
    let mut constants: HashMap<&str, Option<(usize, Value)>> = HashMap::new();
    // The open brackets, each with whether it is that of a call.
    let mut open: Vec<bool> = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        match token.kind {
            Kind::Mark(bracket @ ("(" | "[" | "{")) => {
                let is_call = bracket == "(" && at > 0 && matches!(tokens[at - 1].kind, Kind::Word(_));
                open.push(is_call);
            }
            Kind::Mark(")" | "]" | "}") => drop(open.pop()),
            Kind::Word(name) if mark(tokens, at + 1, "=") => {
                if open.is_empty() && name.starts_with('_') && at_margin(text, token) {
                    let found = value(tokens, at + 2).filter(|(_, end)| ends_line(text, tokens, *end)).map(|(v, _)| (at, v));
                    constants.entry(name).and_modify(|c| *c = None).or_insert(found);
                } else if open == [true]
                    && DEPENDENCY_ATTRIBUTES.contains(&name)
                    && (mark(tokens, at - 1, "(") || mark(tokens, at - 1, ","))
                    && let Some((found, end)) = value(tokens, at + 2)
                    && (mark(tokens, end, ",") || mark(tokens, end, ")"))
                {
                    attributes.push(found);
                }
            }
            _ => {}
        }
    }
    let mut constants: HashMap<&str, (usize, Value)> = constants.into_iter().filter_map(|(name, c)| Some((name, c?))).collect();
    loop {
        let allowed: HashSet<usize> = attributes.iter().chain(constants.values().map(|(_, v)| v)).flat_map(|v| v.names.iter().copied()).collect();
        let is_dependency = |name: &str, defined: usize| {
            let mut uses = tokens.iter().enumerate().filter(|(at, t)| t.kind == Kind::Word(name) && *at != defined).map(|(at, _)| at).peekable();
            uses.peek().is_some() && uses.all(|at| allowed.contains(&at))
        };
        let kept: HashSet<&str> = constants.iter().filter(|(name, (at, _))| is_dependency(name, *at)).map(|(name, _)| *name).collect();
        if kept.len() == constants.len() {
            break;
        }
        constants.retain(|name, _| kept.contains(name));
    }
    attributes.iter().chain(constants.values().map(|(_, v)| v)).flat_map(|v| v.elements.iter().copied()).collect()
}

/// A `BUILD.bazel` as its dependency entries and everything else.
struct Split<'a> {
    /// Every line that is no entry, as it is written.
    rest: Vec<&'a str>,
    /// The entries before each line of `rest`, and after the last.
    entries: Vec<Vec<&'a str>>,
}

/// An entry is a line that is one string of a dependency list and its comma, the string a label or a crate's name.
fn split(text: &str) -> Option<Split<'_>> {
    static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
        // A part of a label: not empty, and not only dots, which would climb out of where it seems to be.
        let part = r"[A-Za-z0-9_.-]*[A-Za-z0-9_-][A-Za-z0-9_.-]*";
        let path = format!("{part}(?:/{part})*");
        Regex::new(&format!(r#"^"(//{path}(?::{part})?|(?://)?:{part}|[A-Za-z0-9_-]+)",$"#)).expect("a fixed pattern")
    });
    let elements = dependency_elements(text, &lex(text)?);
    let mut split = Split { rest: Vec::new(), entries: vec![Vec::new()] };
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let line_start = start;
        start += line.len();
        let line = line.strip_suffix('\n').unwrap_or(line);
        let at = line_start + line.len() - line.trim_start().len();
        match ENTRY.captures(line.trim()).filter(|_| elements.contains(&at)) {
            Some(entry) => split.entries.last_mut()?.push(entry.get(1)?.as_str()),
            None => {
                split.rest.push(line);
                split.entries.push(Vec::new());
            }
        }
    }
    Some(split)
}

/// The two sides of a `BUILD.bazel` that differ in their dependency entries only. A file that is absent or empty has
/// no list to change.
fn splits<'a>(old: &'a str, new: &'a str) -> Option<(Split<'a>, Split<'a>)> {
    if old.is_empty() || new.is_empty() {
        return None;
    }
    let (old, new) = (split(old)?, split(new)?);
    (old.rest == new.rest).then_some((old, new))
}

/// Whether the `BUILD.bazel` `new` is `old` with entries of its dependency lists added, removed or changed, and nothing
/// else.
pub fn is_string_entry_change(old: &str, new: &str) -> bool {
    splits(old, new).is_some()
}

/// Whether `new` is `old` with crates of this repository (`"//crates/..."`) added to dependency lists, and nothing else.
pub fn is_string_entry_addition(old: &str, new: &str) -> bool {
    splits(old, new).is_some_and(|(old, new)| {
        old.entries.iter().zip(&new.entries).all(|(old, new)| {
            let mut kept = old.iter().peekable();
            let added_are_ours = new.iter().all(|entry| kept.next_if_eq(&entry).is_some() || entry.starts_with("//crates/"));
            added_are_ours && kept.next().is_none()
        })
    })
}

/// `DEPENDS`: each slice with what it may use and why.
struct Depends<'a> {
    entries: BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>,
    /// The text between its braces.
    inside: std::ops::Range<usize>,
}

/// The one `DEPENDS = {..}` of the file, written out: `"slice": {"dep": "reason", ..}, ..` with no key twice.
fn depends(text: &str) -> Option<Depends<'_>> {
    let tokens = lex(text)?;
    let mut defined = (0..tokens.len()).filter(|&at| tokens[at].kind == Kind::Word("DEPENDS") && at_margin(text, &tokens[at]) && mark(&tokens, at + 1, "="));
    let (name, None) = (defined.next()?, defined.next()) else {
        return None;
    };
    let string = |at: usize| match tokens.get(at)?.kind {
        Kind::Str(plain) => plain,
        _ => None,
    };
    // The entries of the dictionary whose `{` is at `at`, each read by `entry`, and the token of its `}`.
    fn dictionary<'a, T>(
        tokens: &[Token<'a>],
        mut at: usize,
        key: &dyn Fn(usize) -> Option<&'a str>,
        entry: &dyn Fn(usize) -> Option<(T, usize)>,
    ) -> Option<(BTreeMap<&'a str, T>, usize)> {
        if !mark(tokens, at, "{") {
            return None;
        }
        at += 1;
        let mut entries = BTreeMap::new();
        while !mark(tokens, at, "}") {
            let name = key(at)?;
            if !mark(tokens, at + 1, ":") {
                return None;
            }
            let (value, next) = entry(at + 2)?;
            if entries.insert(name, value).is_some() {
                return None;
            }
            at = next;
            if mark(tokens, at, ",") {
                at += 1;
            } else if !mark(tokens, at, "}") {
                return None;
            }
        }
        Some((entries, at))
    }
    let slice = |at: usize| dictionary(&tokens, at, &string, &|at| Some((string(at)?, at + 1))).map(|(deps, close)| (deps, close + 1));
    let (entries, close) = dictionary(&tokens, name + 2, &string, &slice)?;
    ends_line(text, &tokens, close + 1).then(|| Depends { entries, inside: tokens[name + 2].end..tokens[close].start })
}

/// Whether `new` is `bazel/slices.bzl` `old` with entries added to `DEPENDS`, and nothing else: no old line changes,
/// every added line stands between the braces of `DEPENDS` in one of an entry's shapes, and no old entry is another.
pub fn is_depends_addition(old: &str, new: &str) -> bool {
    static SHAPE: LazyLock<Regex> = LazyLock::new(|| {
        let name = r#""[a-z0-9_]+""#;
        let why = r#""[^"\\]*""#;
        Regex::new(&format!(r"^(?:{name}: {why},|{name}: \{{|\}},|{name}: \{{{name}: {why},?\}},)$")).expect("a fixed pattern")
    });
    let (Some(of_old), Some(of_new), Some(lines)) = (depends(old), depends(new), align(old, new)) else {
        return false;
    };
    let stands_inside = |line: &str| {
        let start = line.as_ptr() as usize - new.as_ptr() as usize;
        of_new.inside.start <= start && start + line.len() <= of_new.inside.end
    };
    lines.iter().filter(|(_, added)| *added).all(|(line, _)| stands_inside(line) && SHAPE.is_match(line.trim()))
        && of_old.entries.iter().all(|(slice, deps)| of_new.entries.get(slice).is_some_and(|now| deps.iter().all(|(dep, why)| now.get(dep) == Some(why))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = r#"load("//bazel:crate.bzl", "cityloom_library", "cityloom_unit_test")

# The third-party crates.
_SERVER_CRATES = [
    "serde",
]
_CRATES = _SERVER_CRATES + [
    "leptos",
]
_DEV_CRATES = ["lopdf"]
_EDITOR = [
    "//crates/cityloom_city:lib",
]
_COMMAND_LINE = [
    "cli",
]
_SHARED = [
    "tests/a.rs",
]

cityloom_library(
    name = "lib",
    crate_features = _COMMAND_LINE,
    crates = _CRATES,
    deps = [
        "//crates/cityloom_shared:lib",
    ],
    visibility = [
        "//crates/cityloom_editor:__pkg__",
    ],
)

cityloom_unit_test(
    name = "unit",
    srcs = [
        "src/lib.rs",
    ],
    data = glob(["src/**"]) + [
        "//:web_pages",
    ],
    tags = [
        "manual",
    ],
    args = [
        "--exact",
    ],
    shared = _SHARED,
    dev_crates = _DEV_CRATES,
    replaced = {
        "//crates/cityloom_shared:lib": "//crates/cityloom_shared:testing",
    },
    deps = _EDITOR + [
        "//crates/cityloom_report:lib",
    ],
)
"#;

    const DEP: &str = "        \"//crates/cityloom_city:lib\",\n";

    /// `BUILD` with `lines` put right after the first occurrence of the line `after`.
    fn put(text: &str, after: &str, lines: &str) -> String {
        let marker = format!("{after}\n");
        assert!(text.contains(&marker), "{after}");
        text.replacen(&marker, &format!("{marker}{lines}"), 1)
    }
    fn without(text: &str, line: &str) -> String {
        let marker = format!("{line}\n");
        assert!(text.contains(&marker), "{line}");
        text.replacen(&marker, "", 1)
    }
    fn both_refuse(new: &str) {
        assert_ne!(new, BUILD);
        assert!(!is_string_entry_addition(BUILD, new), "red: {new}");
        assert!(!is_string_entry_change(BUILD, new), "green: {new}");
    }

    #[test]
    fn an_entry_of_a_dependency_list_may_be_added() {
        for after in ["    deps = [", "    deps = _EDITOR + [", "_EDITOR = [", "_CRATES = _SERVER_CRATES + [", "_SERVER_CRATES = ["] {
            let new = put(BUILD, after, DEP);
            assert!(is_string_entry_addition(BUILD, &new), "{after}");
            assert!(is_string_entry_change(BUILD, &new), "{after}");
        }
        assert!(is_string_entry_change(BUILD, BUILD) && is_string_entry_addition(BUILD, BUILD));
    }
    #[test]
    fn the_red_commit_adds_only_labels_of_this_repository() {
        for entry in ["serde", "@crates//:serde", "//tools:x", "//:web_pages", ":lib", "//crates/x:$(y)", ""] {
            let new = put(BUILD, "    deps = [", &format!("        \"{entry}\",\n"));
            assert!(!is_string_entry_addition(BUILD, &new), "{entry}");
        }
    }
    #[test]
    fn the_implementer_may_add_and_remove_third_party_names() {
        let new = put(BUILD, "_CRATES = _SERVER_CRATES + [", "    \"web-sys\",\n");
        assert!(is_string_entry_change(BUILD, &new));
        let new = without(BUILD, "        \"//crates/cityloom_shared:lib\",");
        assert!(is_string_entry_change(BUILD, &new));
        assert!(!is_string_entry_addition(BUILD, &new), "red removes nothing");
    }
    #[test]
    fn an_entry_that_is_no_label_or_crate_name_is_refused() {
        for entry in ["$(location //x)", "a b", "@evil//:x", "-Zflag=1"] {
            both_refuse(&put(BUILD, "    deps = [", &format!("        \"{entry}\",\n")));
        }
    }
    #[test]
    fn an_entry_in_srcs_is_refused() {
        both_refuse(&put(BUILD, "    srcs = [", DEP));
    }
    #[test]
    fn an_entry_in_data_is_refused() {
        both_refuse(&put(BUILD, "    data = glob([\"src/**\"]) + [", DEP));
    }
    #[test]
    fn an_entry_in_tags_is_refused() {
        both_refuse(&put(BUILD, "    tags = [", "        \"external\",\n"));
        both_refuse(&without(BUILD, "        \"manual\","));
    }
    #[test]
    fn an_entry_in_args_is_refused() {
        both_refuse(&put(BUILD, "    args = [", "        \"--skip\",\n"));
    }
    #[test]
    fn an_entry_in_visibility_is_refused() {
        both_refuse(&put(BUILD, "    visibility = [", "        \"//visibility:public\",\n"));
    }
    #[test]
    fn an_entry_in_a_list_that_is_used_for_something_else_is_refused() {
        both_refuse(&put(BUILD, "_COMMAND_LINE = [", "    \"testing\",\n"));
        both_refuse(&put(BUILD, "_SHARED = [", DEP));
        // A list nobody uses is nobody's dependency list, and one used both ways is not one.
        let unused = put(BUILD, "_DEV_CRATES = [\"lopdf\"]", "_OTHER = [\n]\n");
        assert!(!is_string_entry_change(&unused, &put(&unused, "_OTHER = [", DEP)));
        let both = put(BUILD, "    shared = _SHARED,", "    compile_data = _EDITOR,\n");
        assert!(!is_string_entry_change(&both, &put(&both, "_EDITOR = [", DEP)));
    }
    #[test]
    fn a_list_of_packages_that_deps_takes_a_target_of_is_a_dependency_list() {
        let build = "_DEPS = [\n    \"//crates/a\",\n]\n\nrust_library(\n    deps = [dep + \":lib\" for dep in _DEPS],\n)\n";
        let new = put(build, "_DEPS = [", "    \"//crates/b\",\n");
        assert!(is_string_entry_addition(build, &new));
        // As data it is no dependency list, and nor is one that the comprehension does more with.
        for other in [
            build.replace("deps =", "data ="),
            build.replace("dep + \":lib\"", "dep + \":lib\" + x"),
            build.replace("dep + \":lib\"", "other + \":lib\""),
            build.replace("in _DEPS]", "in _DEPS if dep]"),
        ] {
            let new = put(&other, "_DEPS = [", "    \"//crates/b\",\n");
            assert!(!is_string_entry_change(&other, &new), "{other}");
        }
    }
    #[test]
    fn a_label_that_climbs_out_of_crates_is_refused() {
        for entry in ["//crates/../tools:x", "//crates/./x:lib", "//crates//x:lib", "//crates/x/..:lib", "//crates/x:.."] {
            both_refuse(&put(BUILD, "    deps = [", &format!("        \"{entry}\",\n")));
        }
    }
    #[test]
    fn what_makes_a_list_a_dependency_list_is_exact() {
        let accepts = |old: &str, after: &str| is_string_entry_change(old, &put(old, after, DEP));
        for attribute in ["proc_macro_crates", "dev_proc_macro_crates", "proc_macro_deps"] {
            assert!(accepts(&format!("x(\n    {attribute} = [\n    ],\n)\n"), &format!("    {attribute} = [")), "{attribute}");
        }
        for (old, after) in [
            // A call within a call, and a select.
            ("x(\n    y = z(\n        deps = [\n        ],\n    ),\n)\n", "        deps = ["),
            ("x(\n    deps = select({\n        \"a\": [\n        ],\n    }),\n)\n", "        \"a\": ["),
            // A constant defined twice, one that another package could load, and one not at the margin.
            ("_X = [\n]\n_X = []\ny(deps = _X)\n", "_X = ["),
            ("X = [\n]\ny(deps = X)\n", "X = ["),
            ("  _X = [\n]\ny(deps = _X)\n", "  _X = ["),
            // `_A` feeds `_B`, which is data too: neither lists dependencies only.
            ("_A = [\n]\n_B = _A + []\ny(\n    data = _B,\n    deps = _B,\n)\n", "_A = ["),
            // A prefixed string is a string, whatever it holds.
            ("x(a = r\"\"\"\ndeps = [\n\"\"\")\n", "deps = ["),
            ("x(a = b\"\"\"\ny(deps = [\n])\n\"\"\")\n", "y(deps = ["),
        ] {
            assert!(!accepts(old, after), "{old}");
        }
    }
    #[test]
    fn red_adds_beside_old_entries_and_reorders_none() {
        let old = "x(\n    deps = [\n        \"//crates/a\",\n        \"//crates/b\",\n    ],\n)\n";
        let again = put(old, "        \"//crates/b\",", "        \"//crates/a\",\n");
        assert!(is_string_entry_addition(old, &again), "a duplicate fails Bazel, and hides nothing");
        let swapped = put(&without(old, "        \"//crates/a\","), "        \"//crates/b\",", "        \"//crates/a\",\n");
        assert!(is_string_entry_change(old, &swapped));
        let third = old.replace("//crates/b", "//third:b");
        let moved = put(&without(&third, "        \"//third:b\","), "    deps = [", "        \"//third:b\",\n");
        assert!(!is_string_entry_addition(&third, &moved));
    }
    #[test]
    fn a_line_that_is_not_one_string_entry_is_refused() {
        for line in [
            "        \"//crates/a:lib\", \"//crates/b:lib\",\n",
            "        \"//crates/a:lib\", # why\n",
            "        \"//crates/a:lib\"\n",
            "        '//crates/a:lib',\n",
            "        # a comment\n",
            "\n",
            "        _SHARED,\n",
        ] {
            both_refuse(&put(BUILD, "    deps = [", line));
        }
        both_refuse(&put(BUILD, "cityloom_library(", "    tags = [\"manual\"],\n"));
        both_refuse(&put(BUILD, "# The third-party crates.", "genrule(name = \"x\", cmd = \"true\", outs = [\"y\"])\n"));
    }
    #[test]
    fn a_line_that_only_looks_like_an_entry_of_deps_is_refused() {
        // In a string or after a comment: what opens the list is not code, so the entry is where the text says it is not.
        let string = put(BUILD, "    args = [", "        \"\"\"deps = [\n        \"//crates/a:lib\",\n        \"\"\",\n");
        assert!(!is_string_entry_change(&string, &put(&string, "        \"\"\"deps = [", DEP)));
        both_refuse(&put(BUILD, "    data = glob([\"src/**\"]) + [", &format!("        # deps = [\n{DEP}")));
        // A bare carriage return may end a comment for Bazel, and does not for us.
        both_refuse(&put(BUILD, "    deps = [", "        \"//crates/a:lib\",\r\n"));
        let hidden = put(BUILD, "# The third-party crates.", "# x\rexports_files([\"y\"])\n");
        assert!(!is_string_entry_change(&hidden, &put(&hidden, "    deps = [", DEP)));
    }
    #[test]
    fn what_is_not_read_as_starlark_is_refused() {
        for text in ["x(]\n", ")\n", "x = \"a\n", "x = \"\"\"a\n", "x = \"a\\", "x = 1 \\\n", "x = \u{e9}\n", "x = `a`\n", "x = \"a\"\u{0}\n"] {
            assert!(lex(text).is_none(), "{text:?}");
        }
        assert!(lex("# caf\u{e9} \u{2014} (\nx = \"caf\u{e9} ]\"\n").is_some());
    }
    #[test]
    fn a_new_an_emptied_or_an_unreadable_build_file_is_refused() {
        let new = "exports_files(\n    [\n    ],\n)\n";
        for (old, new) in [("", ""), ("", new), (new, ""), ("", BUILD), ("x = [\n", "x = [\n"), ("x = \"\n", "x = \"\n")] {
            assert!(!is_string_entry_change(old, new), "{old:?} {new:?}");
            assert!(!is_string_entry_addition(old, new), "{old:?} {new:?}");
        }
    }

    const SLICES: &str = r#""""Which crate may depend on which. DEPENDS = {"""

ORDER = [
    "sync",
    "shell",
]

# DEPENDS = {
DEPENDS = {
    "shell": {
        "sync": "The shell reads the sync's `records`.",
    },
    "street": {
        "shell": "The page's shell.",
    },
}

PLUGINS = {
    "street": "streets",
}

def editor_faults(crate, depends = DEPENDS):
    return []
"#;

    /// The line that opens the real `DEPENDS`, after the comment that looks like it.
    const OPEN: &str = "# DEPENDS = {\nDEPENDS = {";
    const PAIR: &str = "        \"sync\": \"A street syncs.\",\n";

    fn accepts(new: &str) -> bool {
        assert_ne!(new, SLICES);
        is_depends_addition(SLICES, new)
    }

    #[test]
    fn a_new_entry_of_depends_may_be_added() {
        assert!(accepts(&put(SLICES, "    \"street\": {", PAIR)));
        assert!(accepts(&put(SLICES, "        \"shell\": \"The page's shell.\",", PAIR)));
        let slice = format!("    \"city\": {{\n{PAIR}    }},\n");
        assert!(accepts(&put(
            SLICES,
            "# DEPENDS = {\nDEPENDS = {\n    \"shell\": {\n        \"sync\": \"The shell reads the sync's `records`.\",\n    },",
            &slice
        )));
        assert!(accepts(&put(SLICES, OPEN, "    \"city\": {\"sync\": \"Why.\"},\n")));
        assert!(is_depends_addition(SLICES, SLICES));
    }
    #[test]
    fn a_bare_string_is_no_entry() {
        assert!(!accepts(&put(SLICES, "    \"street\": {", "        \"x\",\n")));
        assert!(!accepts(&put(SLICES, OPEN, "    \"x\",\n")));
    }
    #[test]
    fn an_entry_in_another_list_or_dictionary_is_refused() {
        assert!(!accepts(&put(SLICES, "ORDER = [", "    \"x\",\n")));
        assert!(!accepts(&put(SLICES, "PLUGINS = {", "    \"city\": \"streets\",\n")));
        assert!(!accepts(&put(SLICES, "PLUGINS = {", &format!("    \"city\": {{\n{PAIR}    }},\n"))));
    }
    #[test]
    fn a_change_of_an_old_entry_is_refused() {
        assert!(!accepts(&without(SLICES, "        \"shell\": \"The page's shell.\",")));
        assert!(!accepts(&SLICES.replace("The page's shell.", "Other.")));
        // A second entry of the same key would replace the old one.
        assert!(!accepts(&put(SLICES, "        \"shell\": \"The page's shell.\",", "        \"shell\": \"Other.\",\n")));
        assert!(!accepts(&put(SLICES, OPEN, &format!("    \"street\": {{\n{PAIR}    }},\n"))));
        // An entry moved from one slice to another by splitting it.
        assert!(!accepts(&put(SLICES, "    \"shell\": {", "    },\n    \"city\": {\n")));
    }
    #[test]
    fn anything_but_an_entry_is_refused() {
        for line in [
            "        # a comment\n",
            "\n",
            "        \"sync\": ORDER,\n",
            "        \"sync\": \"a\" + \"b\",\n",
            "        \"sync\": \"why\", \"map\": \"why\",\n",
            "        \"sync\": \"why\\\",\n",
            "        ORDER[0]: \"why\",\n",
            "        \"sync\": \"why\",\r        \"x\": fail(),\n",
        ] {
            assert!(!accepts(&put(SLICES, "    \"street\": {", line)), "{line:?}");
        }
    }
    #[test]
    fn a_file_without_one_depends_is_refused() {
        for text in ["ORDER = []\n", "DEPENDS = {\n}\nDEPENDS = {\n}\n", "DEPENDS = {\n} + X\n", "DEPENDS = {\n    \"a\": {} \"b\": {},\n}\n"] {
            assert!(!is_depends_addition(text, text), "{text}");
        }
    }
    #[test]
    fn a_later_redefinition_is_refused() {
        assert!(!accepts(&format!("{SLICES}DEPENDS = {{\n}}\n")));
        assert!(!accepts(&put(SLICES, "PLUGINS = {\n    \"street\": \"streets\",\n}", "DEPENDS = {\n}\n")));
    }
    #[test]
    fn a_depends_in_a_string_or_a_comment_is_not_depends() {
        let pair = format!("    \"city\": {{\n{PAIR}    }},\n");
        assert!(!accepts(&put(SLICES, "# DEPENDS = {", &pair)));
        assert!(!accepts(&SLICES.replacen("DEPENDS = {\"\"\"", &format!("DEPENDS = {{\n{pair}\"\"\""), 1)));
        // A string that makes the real dictionary text.
        assert!(!accepts(&SLICES.replacen("DEPENDS = {\n", "_x = \"\"\"\n\"\"\"\nDEPENDS = {\n", 1)));
    }
}
