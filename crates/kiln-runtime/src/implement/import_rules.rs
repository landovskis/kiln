//! The rules of the code flow that are not about one path: what a stub is, the red commit's trailer, and what the
//! implementer may change in manifests. Pure functions: the host reads git and the plan, and hands the facts here.

use crate::implement::rust_text::{Block, Source};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// One commit of a station's bundle, as `git log` gives it. Lists of them are OLDEST FIRST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub sha: String,
    pub message: String,
}

/// `new`'s lines, each with whether `old` does not account for it; `None` if an old line was removed or changed.
/// (Which of equal lines counts as the added one does not matter: the added lines are the same multiset either way.)
fn align<'a>(old: &str, new: &'a str) -> Option<Vec<(&'a str, bool)>> {
    let mut old_lines = old.lines().peekable();
    let mut out = Vec::new();
    for line in new.lines() {
        if old_lines.peek() == Some(&line) {
            old_lines.next();
            out.push((line, false));
        } else {
            out.push((line, true));
        }
    }
    old_lines.next().is_none().then_some(out)
}

/// Whether the Rust file `new` is `old` plus stubs. The items built only for tests (`without_test_items`) may change as
/// a test file may, but not be fewer: `gate.py` proves the tests themselves. Of the rest, the product code, no line of
/// `old` is removed or changed, and every added line is a signature, a `todo!()` body, a placeholder value, a constant
/// with a plain value, a list of enum variants (`list_lines`) or integer arithmetic, a variant, or an arm for a new variant (`arm_lines`), in a place where it
/// decides nothing (`Place`). A new trait, `impl` or error may stand under `async_trait` or `#[error("..")]`
/// (`is_attribute_word`). A new field may stand under `#[serde(skip)]` or `#[serde(default)]`, and may be given its placeholder where
/// the struct is built on one line (`one_field_a_line`). Line-based and strict: a line it does not recognise is not a stub, so the red commit is refused (fail closed) and the test-writer writes the stub in the plain
/// forms its brief shows.
pub fn is_stub_diff(old: &str, new: &str) -> bool {
    adds_only_stubs(old, new).unwrap_or(false)
}

/// `None` when either file cannot be read.
fn adds_only_stubs(old: &str, new: &str) -> Option<bool> {
    let old = Source::read(old)?.without_test_items()?;
    let new = Source::read(new)?.without_test_items()?;
    let (old_text, new_text) = (Source::read(&old.text)?.one_field_a_line(is_struct_value), Source::read(&new.text)?.one_field_a_line(is_struct_value));
    let mut lines = align(&old_text, &new_text)?;
    keep_first_lines_with_their_items(&mut lines);
    if new.test_items < old.test_items {
        return Some(false);
    }
    let (old, new) = (Source::read(&old_text)?, Source::read(&new_text)?);
    let start_of = |line: &str| line.as_ptr() as usize - new.text.as_ptr() as usize;
    let range_of = |line: &str| start_of(line)..start_of(line) + line.len();
    let is_added = |at: usize| lines[lines.partition_point(|(line, _)| start_of(line) <= at) - 1].1;
    let around = new.enclosing();
    for (line, added) in &lines {
        let start = start_of(line);
        let is_wrong = if *added {
            // Inside an old literal or comment; or code that is not what it reads like, or that takes an old attribute.
            let is_code = !line.trim().is_empty() && !line.trim_start().starts_with("//");
            new.starts_inside(start) || is_code && (new.is_odd(range_of(line)) || new.attribute_above(start).is_some_and(|at| !is_added(at)))
        } else {
            // An added block that holds an old line moves it. (So does an added bracket that closes an old block: the
            // old one then closes an added block.)
            !line.trim().is_empty() && around.get(&start).is_some_and(|b| is_added(b.open))
        };
        if is_wrong {
            return Some(false);
        }
    }
    let names = Names::of(&old, &new);
    let macros = new.macro_bodies();
    let line_around = |at: usize| around.get(&new.text[..at].rfind('\n').map_or(0, |n| n + 1));
    // The last line of old code in each block, but for the one that closes it.
    let is_old_code =
        |line: &str, added: bool| !added && !line.trim().is_empty() && !line.trim_start().starts_with("//") && !line.trim_start().starts_with('}');
    let last_old: HashMap<usize, usize> = lines
        .iter()
        .filter(|(line, added)| is_old_code(line, *added))
        .filter_map(|(line, _)| Some((around.get(&start_of(line))?.open, start_of(line))))
        .collect();
    let mut named: HashMap<usize, bool> = HashMap::new(); // `every_variant_is_named` by the braces of the match
    let mut i = 0;
    while i < lines.len() {
        let (line, added) = lines[i];
        if !added {
            i += 1;
            continue;
        }
        let block = around.get(&start_of(line));
        let header = block.map_or(String::new(), |b| new.header(b));
        let taken = arm_lines(&lines[i..], &names);
        if taken > 0 {
            if !block.is_some_and(|b| *named.entry(b.open).or_insert_with(|| every_variant_is_named(&new, b.open, &header))) {
                return Some(false);
            }
            i += taken;
            continue;
        }
        let place = match block {
            None => Place::Items,
            Some(b) if is_added(b.open) => Place::Added,
            Some(b) if macros.iter().any(|m| m.contains(&b.open)) => Place::Nothing,
            Some(b) if is_fields_of_variant(&header) && line_around(b.open).is_some_and(|b| is_enum(&new.header(b))) => Place::Fields,
            Some(b) => Place::of_old(&new, b, &header),
        };
        let taken = list_lines(&lines[i..], &names);
        if taken > 0 {
            // A constant that runs over several lines stands where one on a line does.
            if !(place == Place::Added || matches!(place, Place::Items | Place::Body) && !is_trait_impl(&header)) {
                return Some(false);
            }
            i += taken;
            continue;
        }
        if is_attribute_word(line, place, &header) {
            // It says something of what is below it, which must be new too.
            // A derive line says nothing of what it stands on being new, so it is looked past too.
            let is_passed = |line: &str| is_blank_or_comment(line) || is_attribute_word(line, place, &header) || line.trim_start().starts_with("#[derive(");
            let below = lines[i + 1..].iter().find(|(line, added)| !added || !is_passed(line));
            if !below.is_some_and(|(_, added)| *added) {
                return Some(false);
            }
            i += 1;
            continue;
        }
        let is_quoting = !is_placeholder(line) && new.quotes_punctuation(range_of(line));
        // A variant put before an old one renumbers it.
        let is_moving = place == Place::Variants
            && !line.trim_start().starts_with("//")
            && !line.trim().is_empty()
            && (names.is_numbered(&header) || is_ordered(&header))
            && block.and_then(|b| last_old.get(&b.open)).is_some_and(|last| start_of(line) < *last);
        if is_moving || !is_stub_at(line, place, &header, &names, is_quoting) {
            return Some(false);
        }
        i += 1;
    }
    Some(true)
}

/// Of equal lines, `align` takes the first for the old one, so a new item put before an old one with the same attribute or
/// first line (`impl S {`) seems to take that line and to leave its own: count its own as added instead.
fn keep_first_lines_with_their_items(lines: &mut [(&str, bool)]) {
    for start in 1..lines.len() {
        if !lines[start].1 || lines[start - 1].1 {
            continue;
        }
        let end = lines[start..].iter().position(|(_, added)| !added).map_or(lines.len(), |n| start + n);
        let (mut before, mut last) = (start, end);
        let is_first = |line: &str| line.trim_start().starts_with("#[") || line.ends_with('{');
        while before > 0 && !lines[before - 1].1 && is_first(lines[before - 1].0) && lines[before - 1].0 == lines[last - 1].0 {
            (before, last) = (before - 1, last - 1);
            lines[before].1 = true;
            lines[last].1 = false;
        }
    }
}

/// What directly holds an added line, which decides what the line may be: the same words are a stub in one place and
/// behaviour in another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A block that an added line opened: nothing old is in it.
    Added,
    /// The file, or an old `mod`, `impl` or `trait`.
    Items,
    /// An old `enum`.
    Variants,
    /// An old `struct`, or an old variant with named fields.
    Fields,
    /// The names of an old `use a::{ .. }`.
    Imports,
    /// An old value or pattern that lists every field: one it does not have is new.
    Values,
    /// Any other old block, such as a function's body.
    Body,
    /// An old list, call, signature or macro.
    Nothing,
}

impl Place {
    fn of_old(src: &Source, block: &Block, header: &str) -> Place {
        if src.text.as_bytes()[block.open] != b'{' {
            return Place::Nothing;
        }
        match item_keyword(header) {
            Some("mod" | "impl" | "trait") => Place::Items,
            Some("enum") => Place::Variants,
            Some(_) => Place::Fields,
            None if is_import(header) => Place::Imports,
            None if is_struct_value(header) => {
                if src.has_rest(block.open) {
                    Place::Nothing
                } else {
                    Place::Values
                }
            }
            None => Place::Body,
        }
    }
}

/// The keyword of the item whose braces have this header.
fn item_keyword(header: &str) -> Option<&str> {
    static KEYWORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:#\[[^\[\]]*\]\s*)*(?:pub(?:\s*\([^()]*\))?\s+)?(?:(?:unsafe|auto)\s+)*(mod|impl|trait|enum|struct)\b").expect("a fixed pattern")
    });
    KEYWORD.captures(header).map(|c| c.extract::<1>().1[0])
}

/// Whether braces with this header hold the fields of a struct's value or pattern: a path is just before them, in no
/// item and no statement that takes a block.
fn is_struct_value(header: &str) -> bool {
    static VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^\w>])(?:[A-Za-z_]\w*::)*[A-Z]\w*$").expect("a fixed pattern"));
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:fn|if|while|match|for|loop|else|union|extern)\b|->").expect("a fixed pattern"));
    VALUE.is_match(header) && !BLOCK.is_match(header) && item_keyword(header).is_none() && !is_import(header)
}

fn is_blank_or_comment(line: &str) -> bool {
    line.trim().is_empty() || line.trim_start().starts_with("//")
}

/// What serde may be told of a new field: to leave it out, or to take its default where a document has none. Neither
/// runs code of the change (`default = "f"` does) or touches another field (`flatten` and `rename` can).
fn is_serde_word(line: &str) -> bool {
    matches!(line.trim(), "#[serde(skip)]" | "#[serde(default)]")
}

/// Whether an added line is an attribute a new item may stand under, where it stands: a serde word on a field, a
/// `thiserror` message on a variant or an error type, or `async_trait` on a trait or an `impl`. A message is one plain
/// literal, so no argument of its own runs; the caller checks that what it stands on is new.
fn is_attribute_word(line: &str, place: Place, header: &str) -> bool {
    static MESSAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^#\[error\("(?:[^"\\]|\\.)*"\)\]$"#).expect("a fixed pattern"));
    let t = line.trim();
    let is_item = matches!(place, Place::Added | Place::Items);
    match t {
        "#[async_trait]" | "#[async_trait::async_trait]" => is_item,
        _ if MESSAGE.is_match(t) => is_item || place == Place::Variants && is_enum(header),
        _ => place == Place::Fields && is_serde_word(line),
    }
}

/// Whether an added line is a stub in its place. `is_quoting`: a literal in it holds a bracket or a semicolon.
fn is_stub_at(line: &str, place: Place, header: &str, names: &Names, is_quoting: bool) -> bool {
    let t = line.trim();
    if t.is_empty() || t.starts_with("//") {
        return true;
    }
    static PUB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^pub(?:\([^()]*\))? ").expect("a fixed pattern"));
    let is_constant = || is_plain_constant(line, names) && (place == Place::Added || !is_trait_impl(header));
    let is_line = || is_stub_line(line) && !is_quoting && !hides_a_name(t, header, names);
    match place {
        Place::Added => is_line() || is_constant() || is_variant_with_fields(line) && is_enum(header),
        Place::Items => is_line() || is_constant(),
        Place::Variants => !is_quoting && is_field_or_variant(t) || is_variant_with_fields(line),
        Place::Fields => !is_quoting && is_field_or_variant(PUB.replace(t, "").as_ref()),
        Place::Imports => t.strip_suffix(',').is_some_and(|t| t.split("::").all(is_ident)) && !hides_a_name(&format!("{header}{{{t}"), "", names),
        Place::Values => t.strip_suffix(',').and_then(|t| t.split_once(": ")).is_some_and(|(name, value)| is_ident(name) && is_placeholder(value)),
        Place::Body => is_constant(),
        Place::Nothing => false,
    }
}

/// The first line of a variant with named fields, back to the variant before it.
fn is_fields_of_variant(header: &str) -> bool {
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#\[[^\[\]]*\]").expect("a fixed pattern"));
    static VARIANT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|,)\s*[A-Z]\w*$").expect("a fixed pattern"));
    let header = ATTRIBUTE.replace_all(header, "");
    VARIANT.is_match(&header) && !header.contains('=')
}

fn is_import(header: &str) -> bool {
    static IMPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:pub(?:\([^()]*\))? )?use ").expect("a fixed pattern"));
    IMPORT.is_match(header)
}

/// An enum whose variants have an order or a number that its own attributes make use of.
fn is_ordered(header: &str) -> bool {
    static ORDERED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:Ord|PartialOrd|repr)\b").expect("a fixed pattern"));
    ORDERED.is_match(header)
}

/// The type that `impl S {` is for, by its last name.
fn type_of_impl(header: &str) -> Option<&str> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[A-Za-z_]\w*::)*([A-Za-z_]\w*)").expect("a fixed pattern"));
    let mut rest = header.split_once("impl")?.1.trim_start();
    if rest.starts_with('<') {
        let mut depth = 0;
        let end = rest.find(|c| {
            depth += i32::from(c == '<') - i32::from(c == '>');
            depth == 0
        })?;
        rest = &rest[end + 1..];
    }
    Some(NAME.captures(rest)?.get(1)?.as_str())
}

/// Whether an added item or import would be what an old line of the file means by a name: a method called as an old one
/// is, or a name that the file has from the standard library or a `use ..::*`.
fn hides_a_name(t: &str, header: &str, names: &Names) -> bool {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:pub(?:\([^()]*\))? )?(?:(?:async|unsafe|const) )*(fn|struct|enum|trait|type|mod) (?:r#)?([A-Za-z_]\w*)").expect("a fixed pattern")
    });
    static IMPORTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Za-z_]\w*|\*)\s*[,;}]").expect("a fixed pattern"));
    static HOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)(trait|impl)\b").expect("a fixed pattern"));
    if let Some(item) = ITEM.captures(t) {
        let name = &item[2];
        return match HOLDER.captures(header).filter(|_| &item[1] == "fn").map(|c| c.extract::<1>().1[0]) {
            Some("trait") => names.called.contains(name),
            Some(_) if is_trait_impl(header) => false,
            // A method of the type itself goes before one of a trait.
            Some(_) => names.inherited.contains(name) && type_of_impl(header).is_none_or(|of| names.known.contains(of)),
            None => names.borrowed.contains(name),
        };
    }
    // `use a::b::{self, C}` is `use a::{b, C}`.
    static ITSELF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Za-z_]\w*)::\{\s*self\b").expect("a fixed pattern"));
    // An import that the file does not name can only be there for its methods.
    let is_for_methods = |name: &str| !names.called.is_empty() && !t.starts_with("pub") && (name == "*" || name == "_" || names.once.contains(name));
    is_import(t)
        && IMPORTED
            .captures_iter(&ITSELF.replace(t, "{$1"))
            .filter_map(|c| c.get(1))
            .any(|name| names.borrowed.contains(name.as_str()) || is_for_methods(name.as_str()))
}

/// Names that a file has from the standard library without a `use`.
const PRELUDE: [&str; 40] = [
    "std",
    "core",
    "alloc",
    "drop",
    "size_of",
    "size_of_val",
    "align_of",
    "align_of_val",
    "Vec",
    "String",
    "Box",
    "Option",
    "Some",
    "None",
    "Result",
    "Ok",
    "Err",
    "Clone",
    "Copy",
    "Send",
    "Sync",
    "Sized",
    "Drop",
    "Fn",
    "FnMut",
    "FnOnce",
    "Default",
    "Eq",
    "PartialEq",
    "Ord",
    "PartialOrd",
    "AsRef",
    "AsMut",
    "Into",
    "From",
    "Iterator",
    "IntoIterator",
    "Extend",
    "ToOwned",
    "ToString",
];

/// Methods that a type has from a trait of the standard library, often with no `impl` that says so.
const STD_METHODS: [&str; 23] = [
    "clone",
    "clone_from",
    "eq",
    "ne",
    "cmp",
    "partial_cmp",
    "lt",
    "le",
    "gt",
    "ge",
    "max",
    "min",
    "clamp",
    "hash",
    "fmt",
    "to_string",
    "to_owned",
    "into",
    "try_into",
    "borrow",
    "borrow_mut",
    "as_ref",
    "as_mut",
];

/// The names an added line may not use as if they were new.
struct Names<'a> {
    /// The words of the old product code.
    known: HashSet<&'a str>,
    /// The words of its strings: a format string reads names (`"{MAX}"`).
    quoted: HashSet<&'a str>,
    /// What the new product code gives a value: a pattern of one is no variant. (An added `use` gives no second name.)
    given: HashSet<&'a str>,
    /// The names the old file uses, but for methods and fields, that it may not say where it has them from: all with a
    /// `use ..::*`, else those of `PRELUDE`. An item or an import of its own would hide them.
    borrowed: HashSet<&'a str>,
    /// The methods the old file calls.
    called: HashSet<&'a str>,
    /// Those of them that a type may have from a trait or through `Deref`.
    inherited: HashSet<&'a str>,
    /// The words that the new product code has once.
    once: HashSet<&'a str>,
    /// The types whose values the old file casts to an integer, and `self` if it casts that.
    cast: HashSet<String>,
}

impl<'a> Names<'a> {
    fn of(old: &Source<'a>, new: &Source<'a>) -> Names<'a> {
        static GIVEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:const|static|type)\s+([A-Za-z_]\w*)").expect("a fixed pattern"));
        static GLOB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\buse\s[^;]*\*").expect("a fixed pattern"));
        static THROUGH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:Deref|DerefMut|Iterator)\s+for\b").expect("a fixed pattern"));
        let given = GIVEN.captures_iter(new.text).filter_map(|c| c.get(1)).map(|m| m.as_str()).collect();
        let code = old.code_only(0..old.text.len());
        let mut borrowed = old.free_words();
        if !GLOB.is_match(&code) {
            borrowed.retain(|word| PRELUDE.contains(word));
        }
        let called = old.called();
        let mut inherited = called.clone();
        if !THROUGH.is_match(&code) {
            let of_traits = old.methods_in(|header| is_trait_impl(header) || header.contains("trait "));
            inherited.retain(|name| STD_METHODS.contains(name) || of_traits.contains(name));
        }
        Names { known: old.code_words(), quoted: old.quoted_words(), given, borrowed, called, inherited, once: new.words_once(), cast: cast_types(&code) }
    }

    /// Whether the old file reads the number of a variant of the enum with this header.
    fn is_numbered(&self, header: &str) -> bool {
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\benum\s+(?:r#)?([A-Za-z_]\w*)").expect("a fixed pattern"));
        self.cast.contains("self") || NAME.captures(header).is_none_or(|c| self.cast.contains(&c[1]))
    }
}

/// The types of the values that `code` casts to an integer, as far as it says: `E::A as u8`, or `e as u8` beside `e: E`.
fn cast_types(code: &str) -> HashSet<String> {
    static CAST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\b([A-Za-z_]\w*)\s*::\s*)?\b([A-Za-z_]\w*)\s+as\s+[ui](?:8|16|32|64|128|size)\b").expect("a fixed pattern"));
    static TYPED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b([A-Za-z_]\w*)\s*:\s*(?:&\s*)?(?:mut\s+)?(?:[A-Za-z_]\w*::)*([A-Za-z_]\w*)").expect("a fixed pattern"));
    let mut types = HashSet::new();
    let mut values = HashSet::new();
    for cast in CAST.captures_iter(code) {
        match cast.get(1) {
            Some(of) => drop(types.insert(of.as_str().to_string())),
            None => drop(values.insert(cast.get(2).map_or("", |v| v.as_str()))),
        }
    }
    types.extend(TYPED.captures_iter(code).filter(|c| c.get(1).is_some_and(|v| values.contains(v.as_str()))).map(|c| c[2].to_string()));
    if values.contains("self") || types.contains("Self") {
        types.insert("self".into());
    }
    types
}

/// Whether the braces at `open` are those of a `match` whose every arm names variants by path: with no `_`, binding,
/// literal, range or constant there, the old arms named every variant there was, so one the file does not know is new.
fn every_variant_is_named(src: &Source, open: usize, header: &str) -> bool {
    static MATCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bmatch\b").expect("a fixed pattern"));
    static NAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^&?(?:[A-Za-z_]\w*::)+([A-Z]\w*)(?:$|\s*[({]|\s+if\b)").expect("a fixed pattern"));
    let is_variant = |v: &str| NAMED.captures(v.trim()).is_some_and(|c| !is_constant_name(&c[1]));
    MATCH.is_match(header) && src.arm_patterns(open).is_some_and(|patterns| patterns.iter().all(|p| p.split('|').all(is_variant)))
}

/// A name in capitals, longer than a variant such as `A` or `B2`.
fn is_constant_name(name: &str) -> bool {
    name.len() > 2 && !name.contains(|c: char| c.is_ascii_lowercase())
}

fn is_enum(header: &str) -> bool {
    static ENUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)enum\s+[A-Za-z_]\w*[^=()]*$").expect("a fixed pattern"));
    ENUM.is_match(header)
}

/// `impl T for S`: a constant or a function in it takes the place of the trait's own.
fn is_trait_impl(header: &str) -> bool {
    static IMPL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bimpl\b[\s\S]*\bfor\b").expect("a fixed pattern"));
    IMPL.is_match(header)
}

/// A value written out: a number, a string, a character, `true` or `false`; `is_plain_value` takes a list of them too.
const PLAIN_VALUE: &str = r#"(?:-?\d\w*(?:\.\d\w*)?|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\[^']+|\\')'|true|false)"#;

fn is_plain_value(expr: &str) -> bool {
    static SHAPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"^(?:{PLAIN_VALUE}|\({PLAIN_VALUE}(?:, {PLAIN_VALUE})*,?\)|&?\[(?:{PLAIN_VALUE}(?:, {PLAIN_VALUE})*)?\])$"))
            .expect("a fixed pattern")
    });
    SHAPE.is_match(expr)
}

/// How many of `lines`, from the first, are one added `match` arm for a new variant that decides nothing; 0 if they are
/// not. Its pattern names variants by path (`Kind::Elm`, `Kind::Elm(_)`, `Kind::Elm { .. }`), over one line or several,
/// with no binding and no guard. A name the file already has, or gives to something else, is not a new variant's
/// (`Names`): an arm for such a value, put before the arm there is, would
/// change what the code does. The caller also asks `every_variant_is_named`. Its body is a placeholder, returned or not,
/// or a plain value (the text of a `key()`), alone or as a block.
fn arm_lines(lines: &[(&str, bool)], names: &Names) -> usize {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        let variant = r"(?:[A-Za-z_][A-Za-z0-9_]*::)+[A-Z][A-Za-z0-9_]*(?:\((?:_|\.\.)(?:, (?:_|\.\.))*\)| \{ \.\. \})?";
        Regex::new(&format!(r"^{variant}(?: \| {variant})*$")).expect("a fixed pattern")
    });
    let is_new = |name: &str| !names.known.contains(name) && !names.given.contains(name);
    let added = |i: usize| lines.get(i).filter(|(_, added)| *added).map(|(line, _)| line.trim());
    let mut i = 0;
    let body = loop {
        let Some(line) = added(i) else {
            return 0;
        };
        // Only a line after the first goes on with a pattern: a leading `|` would take the old line above it.
        let line = if i == 0 { line } else { line.strip_prefix("| ").unwrap_or("") };
        i += 1;
        let (pattern, body) = line.split_once(" => ").map_or((line, None), |(p, b)| (p, Some(b)));
        if !PATTERN.is_match(pattern) || !pattern.split(" | ").all(|v| is_new(variant_name(v))) {
            return 0;
        }
        if let Some(body) = body {
            break body;
        }
    };
    if body == "{" {
        let is_block = added(i).is_some_and(|b| is_placeholder(b) || is_plain_value(b)) && matches!(added(i + 1), Some("}" | "},"));
        return if is_block { i + 2 } else { 0 };
    }
    let Some(value) = body.strip_suffix(',') else {
        return if body == "{}" { i } else { 0 };
    };
    if is_placeholder(value.strip_prefix("return ").unwrap_or(value)) || is_plain_value(value) { i } else { 0 }
}

/// `Elm` of `Kind::Elm(_)`.
fn variant_name(path: &str) -> &str {
    let path = path.split(['(', ' ']).next().unwrap_or("");
    path.rsplit("::").next().unwrap_or("")
}

/// `const NAME: Type = value;` with a plain value, of a name the old file does not use yet: one it uses would be
/// hidden by this one.
fn is_plain_constant(line: &str, names: &Names) -> bool {
    static SHAPE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:pub(?:\([^()]*\))? )?const ([A-Za-z_][A-Za-z0-9_]*): ([^=]+) = (.*);$").expect("a fixed pattern"));
    SHAPE
        .captures(line.trim())
        .is_some_and(|c| is_new_constant(&c[1], &c[2], names) && (is_plain_value(&c[3]) || is_integer_sum(&c[3]) || is_variant_list(&c[3])))
}

/// A constant's name the old file does not use, with a type that is one.
fn is_new_constant(name: &str, ty: &str, names: &Names) -> bool {
    !names.known.contains(name) && !names.quoted.contains(name) && is_constant_type(ty)
}

/// Paths that read as enum variants (`Kind::Oak, Self::Ash`), with no call or field, and no longer name in capitals: naming a
/// path runs nothing.
fn is_variants(items: &str) -> bool {
    static VARIANTS: LazyLock<Regex> = LazyLock::new(|| {
        let variant = r"(?:[A-Za-z_]\w*::)+[A-Z]\w*";
        Regex::new(&format!(r"^{variant}(?:, {variant})*,?$")).expect("a fixed pattern")
    });
    VARIANTS.is_match(items) && items.split(',').filter(|v| !v.is_empty()).all(|v| !is_constant_name(variant_name(v.trim())))
}

/// `[Kind::Oak, Kind::Ash]`, or a slice of them.
fn is_variant_list(expr: &str) -> bool {
    expr.strip_prefix('&').unwrap_or(expr).strip_prefix('[').and_then(|e| e.strip_suffix(']')).is_some_and(is_variants)
}

/// How many of `lines`, from the first, are one added constant listing enum variants over several lines, as rustfmt
/// writes a long one; 0 if they are not.
fn list_lines(lines: &[(&str, bool)], names: &Names) -> usize {
    static HEAD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:pub(?:\([^()]*\))? )?const ([A-Za-z_][A-Za-z0-9_]*): ([^=]+) =( &?\[)?$").expect("a fixed pattern"));
    let added = |i: usize| lines.get(i).filter(|(_, added)| *added).map(|(line, _)| line.trim());
    let Some(head) = added(0).and_then(|line| HEAD.captures(line)) else {
        return 0;
    };
    if !is_new_constant(&head[1], &head[2], names) {
        return 0;
    }
    // With no bracket on its line, the whole list is on the next.
    if head.get(3).is_none() {
        let whole = added(1).and_then(|line| line.strip_suffix(';'));
        return if whole.is_some_and(is_variant_list) { 2 } else { 0 };
    }
    let mut i = 1;
    while let Some(line) = added(i) {
        i += 1;
        if line == "];" {
            return i;
        }
        if !(is_blank_or_comment(line) || line.ends_with(',') && is_variants(line)) {
            break;
        }
    }
    0
}

/// Integer literals joined by `+`, `-` or `*`, as a size is written (`256 * 1024 * 1024`): the compiler works it out, and
/// it can call nothing.
fn is_integer_sum(expr: &str) -> bool {
    static SUM: LazyLock<Regex> = LazyLock::new(|| {
        let n = r"\d[\d_]*(?:[iu](?:8|16|32|64|128|size))?";
        Regex::new(&format!(r"^{n}(?: [-+*] {n})+$")).expect("a fixed pattern")
    });
    SUM.is_match(expr)
}

/// A type, or an array of one (`[u8; 3]`).
fn is_constant_type(ty: &str) -> bool {
    let array = ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')).and_then(|t| t.split_once("; "));
    array.map_or_else(|| is_type(ty), |(of, len)| is_type(of) && len.bytes().all(|b| b.is_ascii_digit()))
}

/// `Name {` or `Name { x: u8 },`. In an enum only (`is_enum`): the same line elsewhere builds a value.
fn is_variant_with_fields(line: &str) -> bool {
    static VARIANT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]\w* \{(?:[^={}]*\},?)?$").expect("a fixed pattern"));
    VARIANT.is_match(line.trim())
}

/// Whether `new` is `old` with lines added and none removed or changed.
#[cfg(test)]
pub fn is_additions_only(old: &str, new: &str) -> bool {
    align(old, new).is_some()
}

/// The id of a Fluent message or term head (`id = text`, `-term = text`), as a line of a file gives it.
fn fluent_head(line: &str) -> Option<&str> {
    if line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let (id, _) = line.split_once('=')?;
    let id = id.trim_end();
    let bare = id.strip_prefix('-').unwrap_or(id);
    let ok = bare.starts_with(|c: char| c.is_ascii_alphabetic()) && bare.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    ok.then_some(id)
}

/// Whether `new` is the Fluent file `old` plus new messages, judged by lines. Every added line is blank, a `#`
/// comment, a message head whose id is in neither the old file nor an earlier added line, or an indented line directly
/// after an added head or continuation (not after a blank or comment line, nor after an old line: that would join
/// an old message). The old line after an added line must not be indented, or the insertion would split an old
/// message; a head right after an old line ending in `=` would cut its value off.
pub fn is_fluent_additions(old: &str, new: &str) -> bool {
    let Some(lines) = align(old, new) else {
        return false;
    };
    let mut ids: std::collections::HashSet<&str> = old.lines().filter_map(fluent_head).collect();
    let mut previous: Option<(&str, bool)> = None;
    let mut in_message = false; // the previous line is an added head or the continuation of one
    for &(line, added) in &lines {
        let indented = line.starts_with([' ', '\t']);
        if added {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                in_message = false;
            } else if indented {
                if !in_message {
                    return false;
                }
            } else if let Some(id) = fluent_head(line) {
                if !ids.insert(id) || previous.is_some_and(|(p, was_added)| !was_added && p.trim_end().ends_with('=')) {
                    return false;
                }
                in_message = true;
            } else {
                return false;
            }
        } else {
            if indented && previous.is_some_and(|(_, was_added)| was_added) {
                return false;
            }
            in_message = false;
        }
        previous = Some((line, added));
    }
    true
}

/// `text` with each string literal replaced by `S`; `None` when a literal is not closed.
fn mask_strings(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            out.push(c);
            continue;
        }
        loop {
            match chars.next()? {
                '\\' => {
                    chars.next()?;
                }
                '"' => break,
                _ => {}
            }
        }
        out.push('S');
    }
    Some(out)
}

/// The shapes of the entries of the tables of `dependency_guard.rs` (`ALLOWED`, `EXCEPTIONS`, `SLICES`) and
/// `i18n_guard.rs` (`MIGRATED`, `ALLOWED`, `ALLOWED_LITERALS`, `NOT_MESSAGE_IDS`), with each string masked as `S`:
/// `S,` / `(S, S),` / `(S, include_str!(S)),` / `Entry { by: &[S, ..], uses: &[S, ..], why: S },`, and that entry or
/// tuple spread over lines (`Entry {`, `by: &[..],`, `uses: &[..],`, `why: S,`, `},`, `(`, `),`).
fn is_table_entry_line(masked: &str) -> bool {
    static SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        // `by` may also name `ANY` (any slice, a constant of dependency_guard.rs); `uses` holds strings only.
        let list = r"&\[(?:S(?:, S)*,?)?\]";
        let by_list = r"&\[(?:(?:S|ANY)(?:, (?:S|ANY))*,?)?\]";
        [
            "S,".to_string(),
            r"\(S, (?:S|include_str!\(S\))\),".to_string(),
            r"\(".to_string(),
            r"\),".to_string(),
            r"Entry \{".to_string(),
            r"\},".to_string(),
            format!("by: {by_list},"),
            format!("uses: {list},"),
            "why: S,".to_string(),
            format!(r"Entry \{{ by: {by_list}, uses: {list}, why: S \}},"),
        ]
        .iter()
        .map(|p| Regex::new(&format!("^{p}$")).expect("a fixed pattern"))
        .collect()
    });
    SHAPES.iter().any(|r| r.is_match(masked))
}

/// Whether `new` is the Rust guard file `old` plus table entries: every added line is a `//` comment or exactly
/// one of the shapes of `is_table_entry_line`, and the added lines close every bracket they open. Nothing that
/// could run (`return`, `=>`, `];`, `if`, `let`) has a shape, so none is accepted.
pub fn is_guard_table_additions(old: &str, new: &str) -> bool {
    let Some(lines) = align(old, new) else {
        return false;
    };
    let (mut round, mut curly) = (0i32, 0i32);
    for (line, _) in lines.into_iter().filter(|(_, added)| *added) {
        let t = line.trim();
        if t.starts_with("//") {
            continue;
        }
        let Some(masked) = mask_strings(t) else {
            return false;
        };
        if !is_table_entry_line(&masked) {
            return false;
        }
        round += masked.matches('(').count() as i32 - masked.matches(')').count() as i32;
        curly += masked.matches('{').count() as i32 - masked.matches('}').count() as i32;
    }
    round == 0 && curly == 0
}

/// Every key and value of `old` is in `new`, unchanged: objects gain keys, arrays gain items (an item may itself gain).
fn json_contains(new: &serde_json::Value, old: &serde_json::Value) -> bool {
    use serde_json::Value::{Array, Object};
    match (new, old) {
        (Object(n), Object(o)) => o.iter().all(|(k, v)| n.get(k).is_some_and(|nv| json_contains(nv, v))),
        (Array(n), Array(o)) => {
            let mut at = n.iter();
            o.iter().all(|v| at.any(|nv| json_contains(nv, v)))
        }
        _ => new == old,
    }
}

/// Whether a JSON text repeats a key within one object (a parser keeps one of them, and says nothing).
fn has_duplicate_key(raw: &str) -> bool {
    // One frame per open container: its keys when it is an object, and whether the next string is a key.
    let mut stack: Vec<Option<(std::collections::HashSet<String>, bool)>> = Vec::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' => stack.push(Some((Default::default(), true))),
            '[' => stack.push(None),
            '}' | ']' => {
                stack.pop();
            }
            ',' => {
                if let Some(Some((_, expect_key))) = stack.last_mut() {
                    *expect_key = true;
                }
            }
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            s.push('\\');
                            s.extend(chars.next());
                        }
                        '"' => break,
                        c => s.push(c),
                    }
                }
                if let Some(Some((keys, expect_key))) = stack.last_mut()
                    && std::mem::take(expect_key)
                    && !keys.insert(s)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `new` is the JSON file `old` with keys and array items added and nothing else changed, and has no
/// repeated key in its text.
pub fn is_json_additions(old: &str, new: &str) -> bool {
    let (Ok(old), Ok(parsed)) = (serde_json::from_str(old), serde_json::from_str(new)) else {
        return false;
    };
    !has_duplicate_key(new) && json_contains(&parsed, &old)
}

/// The manifest of a crate that is not there yet, holding nothing but the package and crates of this repository: no
/// build script, target or registry dependency of its own, which the implementer adds as the plan names them.
fn is_new_crate_manifest(old: &str, new: &str) -> bool {
    const PACKAGE: &[&str] = &["name", "version", "edition", "publish", "description", "license"];
    let Ok(manifest) = new.parse::<toml::Table>() else {
        return false;
    };
    let is_local = |dependency: &toml::Value| {
        dependency.as_table().is_some_and(|keys| {
            keys.len() == 1
                && (keys.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                    || keys
                        .get("path")
                        .and_then(toml::Value::as_str)
                        .and_then(|p| p.strip_prefix("../"))
                        .is_some_and(|name| !name.contains(['/', '.']) && !name.eq_ignore_ascii_case("tests")))
        })
    };
    // The judge lexes Rust as editions 2021 and 2024 do. An older one reads `cr"\\"` otherwise, which would hide code.
    let edition = manifest.get("package").and_then(|package| package.get("edition")).and_then(toml::Value::as_str);
    old.is_empty()
        && matches!(edition, Some("2021" | "2024"))
        && manifest.contains_key("package")
        && manifest.iter().all(|(name, value)| {
            value.as_table().is_some_and(|table| match name.as_str() {
                "package" => table.keys().all(|key| PACKAGE.contains(&key.as_str())),
                "dependencies" | "dev-dependencies" => table.values().all(is_local),
                _ => false,
            })
        })
}

/// Whether the lock `new` is `old` plus packages of this repository: one with no `source` cannot be fetched from anywhere.
fn is_local_lock_additions(old: &str, new: &str) -> bool {
    let read = |text: &str| {
        let mut lock = text.parse::<toml::Table>().ok()?;
        let Some(toml::Value::Array(packages)) = lock.remove("package") else {
            return None;
        };
        Some((lock, packages))
    };
    let (Some((old_rest, old_packages)), Some((new_rest, mut added))) = (read(old), read(new)) else {
        return false;
    };
    for package in &old_packages {
        let Some(at) = added.iter().position(|p| p == package) else {
            return false;
        };
        added.remove(at);
    }
    old_rest == new_rest
        && added.iter().all(|p| p.as_table().is_some_and(|keys| keys.keys().all(|k| ["name", "version", "dependencies"].contains(&k.as_str()))))
}

/// What the red commit may do to `path`, from its old and new content: the one proof the host hands `check_import` as
/// `stub_only`. Guard tables, the feature list and Fluent files take additions of their own shapes; every other
/// Rust file takes stubs only. A new crate takes its bare manifest and lock entry, without which its tests do not
/// compile. A file of another kind takes nothing: a stub is a shape of Rust, and may run elsewhere.
pub fn is_red_change(path: &str, old: &str, new: &str) -> bool {
    if crate::implement::import_check::RED_ADDITIONS.contains(&path) {
        if path.ends_with(".json") { is_json_additions(old, new) } else { is_guard_table_additions(old, new) }
    } else if path.ends_with(".ftl") {
        is_fluent_additions(old, new)
    } else if path.ends_with(".rs") {
        is_stub_diff(old, new)
    } else if crate::implement::import_check::glob("crates/*/Cargo.toml", path) {
        is_new_crate_manifest(old, new)
    } else if path == "Cargo.lock" {
        is_local_lock_additions(old, new)
    } else {
        false
    }
}

/// A body that adds no behaviour: `todo!()`, or the smallest value that compiles (`test-writer.md`).
fn is_placeholder(expr: &str) -> bool {
    let e = expr.trim().trim_end_matches(';').trim();
    let todo = e
        .strip_prefix("todo!(")
        .and_then(|r| r.strip_suffix(')'))
        .is_some_and(|m| m.is_empty() || (m.starts_with('"') && m.ends_with('"') && m.len() >= 2 && !m[1..m.len() - 1].contains('"')));
    // The same as `Default::default()`, with the type named.
    static DEFAULT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[A-Za-z_]\w*::)*[A-Z]\w*::default\(\)$").expect("a fixed pattern"));
    todo || DEFAULT.is_match(e)
        || matches!(
            e,
            "Vec::new()" | "String::new()" | "None" | "false" | "true" | "()" | "0" | "0.0" | "\"\"" | "HashMap::new()" | "BTreeMap::new()" | "HashSet::new()"
        )
}

const ITEM_WORDS: &[&str] = &["fn", "struct", "enum", "trait", "impl", "type", "mod"];

fn is_stub_line(line: &str) -> bool {
    static DERIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\[derive\([A-Za-z0-9_:, ]*\)\]$").expect("a fixed pattern"));
    static TESTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^mod\s+(?:r#)?tests\b").expect("a fixed pattern"));
    // A second name for an old variant would make an arm of it look new; `as _` gives none.
    static RENAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bas\s+[^_\s]|\bas\s+_\w").expect("a fixed pattern"));
    let t = line.trim();
    if t.is_empty() || t.starts_with("//") || matches!(t, "}" | "};" | "}," | ")" | "),") || is_placeholder(t) {
        return true;
    }
    if DERIVE.is_match(t) {
        return true;
    }
    // Strip a visibility and the qualifiers of an item, then see if it is one.
    let mut rest = t;
    if let Some(r) = rest.strip_prefix("pub") {
        rest = match r.strip_prefix('(') {
            Some(inner) => inner.split_once(')').map_or("", |(_, after)| after),
            None => r,
        };
        rest = rest.trim_start();
    }
    if rest.starts_with("use ") {
        return ends_one_item(rest) && !RENAME.is_match(rest);
    }
    while let Some(r) = ["async ", "unsafe ", "const "].iter().find_map(|q| rest.strip_prefix(q)) {
        rest = r;
    }
    let word = rest.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
    // What a file named for tests holds is not judged: product code may not take one in.
    if word == "mod" && TESTS.is_match(rest) {
        return false;
    }
    if ITEM_WORDS.contains(&word) {
        return is_item_line(rest);
    }
    is_field_or_variant(rest) || is_signature_close(t)
}

/// The semicolons of a line outside brackets opened in it: `[u8; 3]` has none.
fn semicolons(line: &str) -> usize {
    let mut depth = 0i32;
    let mut found = 0;
    for c in line.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ';' if depth <= 0 => found += 1,
            _ => {}
        }
    }
    found
}

/// Whether a line is one item to its end, with nothing after it.
fn ends_one_item(line: &str) -> bool {
    line.ends_with(';') && semicolons(line) == 1
}

/// `fn ...`, `struct ...` and the like: a head that opens a block or ends a declaration, or a one-line item whose
/// body is a placeholder. Exactly one `{`, last, so nothing runs before it.
fn is_item_line(item: &str) -> bool {
    let opens = item.matches('{').count();
    if item.ends_with('{') {
        return opens == 1 && semicolons(item) == 0;
    }
    if opens == 0 {
        return ends_one_item(item) || (item.ends_with('(') || item.ends_with(',')) && semicolons(item) == 0;
    }
    // `fn f() -> T { body }`: one body, between the first `{` and the last `}`.
    let Some((_, body)) = item.split_once('{') else {
        return false;
    };
    let Some(body) = body.strip_suffix('}') else {
        return false;
    };
    opens == 1 && semicolons(item) == 0 && (body.trim().is_empty() || is_placeholder(body))
}

/// `name: Type,` (a field or parameter) or `name: placeholder,` (a new field in a literal), `&self,`, `Variant,` or
/// `Variant(Type),`. What follows a colon or a bracket is type syntax or a placeholder, never a call or a path of
/// behaviour: `x: evil(),` and `Some(evil()),` are code.
fn is_field_or_variant(t: &str) -> bool {
    let Some(body) = t.strip_suffix(',') else {
        return false;
    };
    if matches!(body, "self" | "&self" | "&mut self" | "mut self") {
        return true;
    }
    if let Some((name, ty)) = body.split_once(':') {
        let name = name.trim().trim_start_matches("pub ").trim();
        return is_ident(name) && (is_placeholder(ty) || is_type(ty));
    }
    let (name, tail) = body.split_once('(').map_or((body, None), |(n, r)| (n, Some(r)));
    is_ident(name) && name.starts_with(|c: char| c.is_ascii_uppercase()) && tail.is_none_or(|r| r.strip_suffix(')').is_some_and(is_type))
}

/// Type syntax only: names, `::`, `<>`, `&`, `[]`, lifetimes, tuples; no `name(` (a call), no operators, no literals.
fn is_type(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '<' | '>' | '&' | '[' | ']' | '\'' | '(' | ')' | ',' | ' ')) {
        return false;
    }
    let mut depth = 0i32;
    let mut before: Option<char> = None; // the last character that is not a space
    for c in s.chars() {
        match c {
            '(' if before.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, '_' | '>' | ')' | ']')) => {
                return false;
            }
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return false;
        }
        if c != ' ' {
            before = Some(c);
        }
    }
    depth == 0 && s.chars().any(|c| c.is_ascii_alphanumeric() || c == '(')
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The end of a multi-line signature: `) -> T {`, `) {`, `) -> T;`.
fn is_signature_close(t: &str) -> bool {
    let Some(rest) = t.strip_prefix(')') else {
        return false;
    };
    let is_end = matches!(rest, " {" | ";") || rest.starts_with(" -> ");
    is_end && (t.ends_with('{') && t.matches('{').count() == 1 && semicolons(t) == 0 || ends_one_item(t) && !t.contains('{'))
}

/// `commits` are OLDEST FIRST. The first new commit carries the `Factory-Red: <key>` line; later ones need not. `version_path_ok` is the host's
/// word that the commits are on the path the import accepts. The line is read as `gate.py` reads it (a whole line of
/// the message, anywhere in it), not as git's own trailer block, which a blank line before it would hide.
pub fn check_red_commits(commits: &[CommitInfo], key: &str, version_path_ok: bool) -> Result<(), Vec<String>> {
    let mut faults = Vec::new();
    if !version_path_ok {
        faults.push("the red commits are not on the path the import accepts".to_string());
    }
    if !key.strip_prefix("CLM-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        faults.push(format!("the issue key {key:?} is not CLM-<digits>"));
        return Err(faults);
    }
    let want = format!("Factory-Red: {key}");
    match commits.first() {
        None => faults.push(format!("no commit: the first new commit must carry the line `{want}`")),
        Some(first) if !first.message.lines().any(|l| l == want) => {
            faults.push(format!("{}: the first new commit lacks the line `{want}`", first.sha));
        }
        Some(_) => {}
    }
    if faults.is_empty() { Ok(()) } else { Err(faults) }
}

/// The path of the editor's manifest, whose version line only the batch that merges the pull request raises.
pub const VERSION_MANIFEST: &str = "crates/cityloom_editor/Cargo.toml";

/// What the green commits may not change besides paths: the version line, and a manifest or lock the plan's
/// `## Dependencies` section does not name. A manifest is named by its path. A lock follows its ecosystem: it is
/// allowed once the section names a manifest of that ecosystem (a `Cargo.toml`, a `package.json`), since adding the
/// dependency there rewrites the lock. A plan with no such section (empty text) allows none.
pub fn check_green_extras(entries_manifest_or_lock_changed: &[String], plan_dependencies: &str, version_line_changed: bool) -> Result<(), Vec<String>> {
    let mut faults = Vec::new();
    if version_line_changed {
        faults.push(format!("{VERSION_MANIFEST}: the version line changes, which only the batch that merges the pull request may do, never the implementer"));
    }
    let tokens: Vec<&str> = plan_dependencies
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
        .map(|t| t.trim_end_matches('.'))
        .filter(|t| !t.is_empty())
        .collect();
    let names_manifest = |file: &str| tokens.iter().any(|t| *t == file || t.ends_with(&format!("/{file}")));
    for path in entries_manifest_or_lock_changed {
        let base = path.rsplit('/').next().unwrap_or(path);
        let named = tokens.contains(&path.as_str())
            || match base {
                "Cargo.lock" => names_manifest("Cargo.toml"),
                "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" => names_manifest("package.json"),
                _ => false,
            };
        if !named {
            faults.push(format!("{path}: a manifest or lock the plan's `## Dependencies` does not name, which the implementer may not change"));
        }
    }
    if faults.is_empty() { Ok(()) } else { Err(faults) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(message: &str) -> CommitInfo {
        CommitInfo { sha: "a".repeat(40), message: message.into() }
    }

    // ---- is_stub_diff
    #[test]
    fn a_new_function_with_a_todo_body_is_a_stub() {
        let old = "pub fn a() -> u8 {\n    1\n}\n";
        let new = "pub fn a() -> u8 {\n    1\n}\n\n/// Splits.\npub fn split(x: &str) -> Vec<String> {\n    todo!()\n}\n";
        assert!(is_stub_diff(old, new));
        assert!(is_stub_diff("", "pub fn f() -> bool {\n    false\n}\n"));
        assert!(is_stub_diff(
            "",
            "pub struct S {\n    pub a: u32,\n}\nimpl S {\n    pub fn n(&self) -> Option<u8> { None }\n    pub fn m(\n        &self,\n        x: u8,\n    ) -> u8 {\n        todo!(\"later\")\n    }\n}\n"
        ));
        assert!(is_stub_diff("", "use crate::a::{B, C};\n#[derive(Debug)]\npub enum E {\n    A,\n    B(u8),\n}\n"));
    }
    #[test]
    fn behaviour_is_no_stub() {
        let old = "pub fn a() -> u8 {\n    1\n}\n";
        assert!(!is_stub_diff(old, "pub fn a() -> u8 {\n    2\n}\n"), "a changed line");
        assert!(!is_stub_diff(old, "pub fn a() -> u8 {\n}\n"), "a removed line");
        assert!(!is_stub_diff(old, "pub fn a() -> u8 {\n    1\n}\npub fn b() -> u8 {\n    a() + 1\n}\n"));
        assert!(!is_stub_diff("", "pub fn b() -> u8 { evil(); 0 }\n"));
        assert!(!is_stub_diff("", "pub fn b() -> u8 { 7 }\n"));
        assert!(!is_stub_diff("", "pub fn b() { evil(); if c {\n    todo!()\n}\n}\n"));
        assert!(!is_stub_diff("", "let x = 1;\n"));
        assert!(!is_stub_diff("", "#[allow(dead_code)]\n"));
        assert!(!is_stub_diff("", "#[ignore]\n"));
        assert!(!is_stub_diff("", "pub const X: u8 = compute();\n"));
    }
    #[test]
    fn a_call_in_a_field_or_variant_line_is_no_stub() {
        let old = "let a = S {\n    y: 1,\n};\n";
        for line in ["    x: evil(),", "    x: self.secret(),", "    Some(evil()),", "    x: a + b,", "    x: Foo::new(1),", "    X(f(1)),"] {
            let new = format!("let a = S {{\n    y: 1,\n{line}\n}};\n");
            assert!(!is_stub_diff(old, &new), "{line}");
        }
        for line in [
            "    x: u32,",
            "    pub x: Vec<(u8, String)>,",
            "    x: &'a [u8],",
            "    x: Vec::new(),",
            "    x: None,",
            "    V(Vec<u8>),",
            "    V(u8, String),",
            "    V,",
        ] {
            let new = format!("pub enum E {{\n    y: 1,\n{line}\n}}\n");
            assert!(is_stub_diff("pub enum E {\n    y: 1,\n}\n", &new), "{line}");
        }
    }
    #[test]
    fn additions_only_and_fluent_additions() {
        assert!(is_additions_only("a\nb\n", "a\nx\nb\ny\n"));
        assert!(!is_additions_only("a\nb\n", "a\nc\n"));
        assert!(!is_additions_only("a\nb\n", "a\n"));
        let old = "hello = Hi\nbye = Bye\n";
        assert!(is_fluent_additions(old, "hello = Hi\nbye = Bye\n\n# new\nnew-one = N { $n }\n    .title = T\n"));
        assert!(is_fluent_additions(old, "hello = Hi\nnew =\n    multi\n    line\nbye = Bye\n"));
        assert!(!is_fluent_additions(old, "hello = Hello\nbye = Bye\n"), "a changed message");
        assert!(!is_fluent_additions(old, "bye = Bye\n"), "a removed message");
        assert!(!is_fluent_additions(old, "hello = Hi\n    extra\nbye = Bye\n"), "a continuation of an old message");
        assert!(!is_fluent_additions("a =\n    v\n", "a =\nb = x\n    v\n"), "cuts an old value");
        assert!(!is_fluent_additions(old, "hello = Hi\nbye = Bye\nnot a message\n"));
        assert!(!is_fluent_additions(old, "hello = Hi\nbye = Bye\n1x = y\n"));
        assert!(!is_red_change("crates/cityloom_editor/src/dependency_guard.rs", "    \"a\",\n    \"b\",\n", "    \"a\",\n"));
        assert!(!is_red_change("crates/x/src/i18n/en.ftl", "a = b\n", "a = c\n"));
        assert!(!is_red_change("crates/x/src/lib.rs", "", "fn f() { evil() }\n"));
    }
    #[test]
    fn fluent_additions_cannot_reach_an_old_message() {
        // (a) an indented line after an added blank or comment line joins the old message above
        assert!(!is_fluent_additions("a = Hi\n", "a = Hi\n\n    extra\n"));
        assert!(!is_fluent_additions("a = Hi\n", "a = Hi\n# c\n    extra\n"));
        assert!(!is_fluent_additions("a = Hi\n", "a = Hi\n    extra\n"));
        // (b) an insertion between an old message and its continuation steals the continuation
        assert!(!is_fluent_additions("a = x\n    v\n", "a = x\nb = y\n    v\n"));
        assert!(!is_fluent_additions("a = x\n    v\n", "a = x\n\n    v\n"));
        // (c) a repeated id overrides or is overridden
        assert!(!is_fluent_additions("hello = Hi\n", "hello = Hi\nhello = Evil\n"));
        assert!(!is_fluent_additions("hello = Hi\n", "hello = Evil\nhello = Hi\n"));
        assert!(!is_fluent_additions("a = 1\n", "a = 1\nb = 2\nb = 3\n"));
        assert!(!is_fluent_additions("-t = 1\n", "-t = 1\n-t = 2\n"));
        // positive: a new multi-line message, one between two old messages, a comment and a blank line
        assert!(is_fluent_additions("a = 1\nb = 2\n", "a = 1\n\n# new\nc = 3\n    .title = T\n    more\n\nb = 2\n"));
        assert!(is_fluent_additions("a = 1\nb = 2\n", "a = 1\nn =\n    multi\n    line\nb = 2\n"));
        assert!(is_fluent_additions("a = 1\n    x\nb = 2\n", "a = 1\n    x\nn = 3\nb = 2\n"));
    }
    #[test]
    fn guard_table_additions_are_entry_shaped_and_nothing_else() {
        let old = "const ALLOWED: &[Entry] = &[\n    Entry { by: &[ANY], uses: &[\"*::model\"], why: \"x.\" },\n];\n";
        let with = |added: &str| old.replace("];\n", &format!("{added}];\n"));
        for ok in [
            "    Entry { by: &[\"street\"], uses: &[\"standards::store\", \"a::b\"], why: \"The street page reads it.\" },\n",
            "    Entry {\n        by: &[\"shell\"],\n        uses: &[\"project::copies::fork\"],\n        why: \"Makes a copy; Unforked is what fork refuses with.\",\n    },\n",
            "    \"Escape\",\n",
            "    (\"hint archive-error\", \"two CSS classes of the design archive's refusal line\"),\n",
            "    (\"src/x/a.rs\", include_str!(\"x/a.rs\")),\n",
            "    (\n        \"Shift+ArrowLeft\",\n        \"the keys of the street plan's point\",\n    ),\n",
            "    // A comment, with return and => in it.\n",
            "    (\"return;\", \"a string that says return; and => and ];\"),\n",
        ] {
            assert!(is_guard_table_additions(old, &with(ok)), "{ok}");
        }
        for bad in [
            "    return;\n",
            "    ];\n    const X: &[&str] = &[\n",
            "    _ => true,\n",
            "    }\n",
            "    if x { }\n",
            "    let a = 1;\n",
            "    fn f() {}\n",
            "    Entry {\n",
            "    ),\n",
            "    \"unterminated,\n",
            "    \"a\" => 1,\n",
            "    (\"a\", f()),\n",
        ] {
            assert!(!is_guard_table_additions(old, &with(bad)), "{bad}");
        }
        assert!(!is_guard_table_additions(old, &old.replace("x.", "y.")), "a changed entry");
        assert!(is_red_change("crates/cityloom_editor/src/i18n_guard.rs", old, &with("    \"Escape\",\n")));
        assert!(!is_red_change("crates/cityloom_editor/src/i18n_guard.rs", old, &with("    return;\n")));
    }
    #[test]
    fn guard_tables_take_any_in_by_only() {
        let old = "const ALLOWED: &[Entry] = &[\n];\n";
        let with = |added: &str| old.replace("];\n", &format!("{added}];\n"));
        for ok in [
            "    Entry { by: &[ANY], uses: &[\"sync::hub\"], why: \"A slice reaches the sync through its hub.\" },\n",
            "    Entry { by: &[ANY, \"street\"], uses: &[\"a::b\"], why: \"w\" },\n",
            "    Entry {\n        by: &[ANY],\n        uses: &[\"city::store\", \"city::edits\"],\n        why: \"Any slice may use them.\",\n    },\n",
        ] {
            assert!(is_guard_table_additions(old, &with(ok)), "{ok}");
        }
        assert!(is_guard_table_additions("a\n", "a\n        by: &[ANY],\n"));
        for bad in [
            "    Entry { by: &[\"a\"], uses: &[ANY], why: \"w\" },\n",
            "    Entry { by: &[evil], uses: &[\"a\"], why: \"w\" },\n",
            "    Entry { by: &[ANY.f()], uses: &[\"a\"], why: \"w\" },\n",
            "        uses: &[ANY],\n",
            "        by: &[evil],\n",
            "    ANY,\n",
        ] {
            assert!(!is_guard_table_additions("a\n", &format!("a\n{bad}")), "{bad}");
        }
    }
    #[test]
    fn features_json_additions_only() {
        let old = r#"{"limit": 19.4, "features": [{"id": "a", "specs": ["x.spec.ts"]}]}"#;
        assert!(is_json_additions(old, r#"{"limit": 19.4, "features": [{"id": "a", "specs": ["x.spec.ts", "y.spec.ts"], "new": 1}, {"id": "b"}]}"#));
        assert!(is_json_additions(old, old));
        assert!(!is_json_additions(old, r#"{"limit": 25, "features": [{"id": "a", "specs": ["x.spec.ts"]}]}"#), "a changed value");
        assert!(!is_json_additions(old, r#"{"limit": 19.4, "features": []}"#), "a removed item");
        assert!(!is_json_additions(old, r#"{"features": [{"id": "a", "specs": ["x.spec.ts"]}]}"#), "a removed key");
        assert!(!is_json_additions(old, r#"{"limit": 19.4, "limit": 99, "features": [{"id": "a", "specs": ["x.spec.ts"]}]}"#), "a duplicate key");
        assert!(!is_json_additions(old, r#"{"limit": 19.4, "features": [{"id": "a", "id": "z", "specs": ["x.spec.ts"]}]}"#), "a nested duplicate key");
        assert!(!is_json_additions(old, "{ not json"));
        // the same key in two different objects is no duplicate
        assert!(is_json_additions(old, r#"{"limit": 19.4, "features": [{"id": "a", "specs": ["x.spec.ts"]}, {"id": "b"}]}"#));
        assert!(is_red_change("scripts/ci/features.json", old, old));
    }
    #[test]
    fn a_call_through_a_group_is_no_type() {
        for line in ["    x: (evil)(),", "    x: [evil][0](),", "    x: f()(),"] {
            assert!(!is_stub_diff("", &format!("{line}\n")), "{line}");
        }
        assert!(is_stub_diff("", "    x: ((u8, u8), String),\n"));
    }
    #[test]
    fn a_cfg_test_needs_an_added_item_after_it() {
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n#[cfg(test)]\nmod tests;\n"));
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n#[cfg(test)]\npub mod t;\n"));
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n#[cfg(test)] mod tests;\n"));
        assert!(!is_stub_diff("fn a() {}\n", "#[cfg(test)]\nfn a() {}\n"), "before an old item");
        assert!(!is_stub_diff("", "#[cfg(test)]\n"));
        assert!(!is_stub_diff("mod tests;\n", "#[cfg(test)]\nmod tests;\n"), "before an old mod");
    }

    /// A slice's file with product code and its tests in the same file.
    const INLINE: &str =
        "pub fn a() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn one() {\n        assert_eq!(a(), 1);\n    }\n}\n";

    #[test]
    fn test_code_inside_a_source_file_may_change_like_a_test_file() {
        let added = INLINE.replace(
            "        assert_eq!(a(), 1);\n    }\n",
            "        assert_eq!(a(), 1);\n    }\n    #[test]\n    fn two() {\n        let b = a() + 1;\n        assert_eq!(b, 3);\n    }\n",
        );
        assert!(is_stub_diff(INLINE, &added), "a new test");
        assert!(is_stub_diff(INLINE, &INLINE.replace("assert_eq!(a(), 1)", "assert!(a() > 0)")), "a changed test");
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn x() { let y = 1; }\n}\n"), "a new block");
        assert!(is_stub_diff("fn a() {}\n", "fn a() {}\n#[cfg(all(test, not(target_arch = \"wasm32\")))]\nmod tests {\n    fn x() { let y = 1; }\n}\n"));
        assert!(is_stub_diff(
            "fn a() {}\n",
            "fn a() {}\n#[cfg(test)]\nuse crate::x::{b, c};\n#[cfg(test)]\n#[allow(dead_code)]\npub(crate) fn h() -> u8 {\n    7\n}\n"
        ));
        // Braces, quotes and comment marks in literals do not end the block early or late.
        let odd = "fn a() {}\n#[cfg(test)]\nmod tests {\n    const C: [char; 3] = ['{', '\\'', '\"'];\n    const R: &str = r#\"}\"}\"#;\n    // }\n    /* } /* } */ } */\n    fn f<'a>(x: &'a str) { g(x); }\n}\n";
        assert!(is_stub_diff("fn a() {}\n", odd));
        assert!(!is_stub_diff("fn a() {}\n", &format!("{odd}pub fn b() {{\n    evil();\n}}\n")), "product code after it");
    }
    #[test]
    fn product_code_beside_test_code_is_still_held_to_stubs() {
        let both = INLINE.replace("assert_eq!(a(), 1)", "assert_eq!(a(), 2)").replace("    1\n}", "    2\n}");
        assert!(!is_stub_diff(INLINE, &both), "a changed product line");
        assert!(!is_stub_diff(INLINE, &format!("{INLINE}pub fn b() {{\n    evil();\n}}\n")));
        assert!(!is_stub_diff(INLINE, &INLINE.replace(&INLINE[INLINE.find("#[cfg(test)]").unwrap()..], "\n")), "the tests deleted");
        let old = "fn f(x: E) -> u8 {\n    match x {\n        E::A => 1,\n    }\n}\n";
        for (what, new) in [
            ("the item made test-only", "#[cfg(test)]\nfn f(x: E) -> u8 {\n    match x {\n        E::A => 1,\n    }\n}\n".to_string()),
            (
                "an arm is no item",
                old.replace("        E::A => 1,\n", "        #[cfg(test)]\n        E::T => 0,\n        E::B => { evil() }\n        E::A => 1,\n"),
            ),
            ("a statement is no item", old.replace("    match x {\n", "    #[cfg(test)]\n    let y = 1;\n    match x {\n")),
            ("any(test, ..) is product code", format!("{old}#[cfg(any(test, feature = \"x\"))]\nfn g() {{ evil(); }}\n")),
            ("not(test) is product code", format!("{old}#[cfg(not(test))]\nfn g() {{ evil(); }}\n")),
            ("a comment is no attribute", format!("{old}// #[cfg(test)]\nfn g() {{ evil(); }}\n")),
            ("a string is no attribute", format!("{old}const S: &str = \"\n#[cfg(test)]\nmod x {{ \";\nfn g() {{ evil(); }}\n")),
            ("never closed", format!("{old}#[cfg(test)]\nmod x {{\n    fn g() {{ evil(); }}\n")),
        ] {
            assert!(!is_stub_diff(old, &new), "{what}");
        }
        // Between an attribute and its item, a test item would take the attribute for itself.
        let gated = "#[cfg(feature = \"x\")]\nfn a() {}\n";
        assert!(!is_stub_diff(gated, "#[cfg(feature = \"x\")]\n#[cfg(test)]\nfn t() {}\nfn a() {}\n"));
    }
    #[test]
    fn test_code_is_read_in_rust_files_only() {
        let new = "x = 1\n#[cfg(test)] mod x {\nevil()\n#}\n";
        assert!(!is_red_change("scripts/x.py", "x = 1\n", new));
        assert!(is_red_change("crates/x/src/a.rs", INLINE, &INLINE.replace("assert_eq!(a(), 1)", "assert!(a() > 0)")));
    }

    /// `match` over an enum of two, for arms of new variants.
    const MATCH: &str = "fn slug(k: Kind) -> &'static str {\n    match k {\n        Kind::Oak => \"oak\",\n        Kind::Ash => \"ash\",\n    }\n}\n";
    fn with_arm(arm: &str) -> String {
        MATCH.replace("        Kind::Ash =>", &format!("{arm}\n        Kind::Ash =>"))
    }

    #[test]
    fn an_arm_for_a_new_variant_with_a_fixed_body_is_a_stub() {
        for arm in [
            "        Kind::Elm => todo!(),",
            "        Kind::Elm | Kind::Fir => todo!(),",
            "        Kind::Elm(_) | Kind::Fir { .. } | Kind::Yew(..) => todo!(\"later\"),",
            "        Kind::Elm => \"elm, \\\"tall\\\"\",",
            "        Self::Elm => return None,",
            "        Kind::Elm => (29, 29),",
            "        Kind::Elm => -1.5,",
            "        crate::a::Kind::Elm => false,",
            "        Kind::Elm\n        | Kind::Fir\n        | Kind::Yew => return None,",
            "        Kind::Elm => {\n            todo!()\n        }",
            "        Kind::Elm | Kind::Fir => {}",
        ] {
            assert!(is_stub_diff(MATCH, &with_arm(arm)), "{arm}");
        }
    }
    #[test]
    fn an_arm_that_decides_something_is_no_stub() {
        for arm in [
            "        Kind::Oak => todo!(),",
            "        Kind::Elm | Kind::Oak => \"x\",",
            "        Other::Oak => \"x\",",
            "        _ => todo!(),",
            "        k => todo!(),",
            "        Elm => todo!(),",
            "        Kind::elm => todo!(),",
            "        Kind::Elm if evil() => todo!(),",
            "        Kind::Elm(x) => todo!(),",
            "        Kind::Elm => evil(),",
            "        Kind::Elm => LABEL,",
            "        Kind::Elm => (evil(), 1),",
            "        Kind::Elm => 1 + 2,",
            "        Kind::Elm => 1.max(2),",
            "        Kind::Elm => return evil(),",
            "        Kind::Elm => \"a\".into(),",
            "        Kind::Elm => \"a\", _ => \"b\",",
            "        Kind::Elm => {\n            evil()\n        }",
            "        Kind::Elm => {\n            Kind::Fir\n        }",
            "        Kind::Elm\n        | Kind::Oak => todo!(),",
            "        Kind::Elm",
            "        | Kind::Elm => todo!(),",
            "        Kind::Elm\n        Kind::Fir => todo!(),",
        ] {
            assert!(!is_stub_diff(MATCH, &with_arm(arm)), "{arm}");
        }
        assert!(!is_stub_diff(MATCH, &MATCH.replace("        Kind::Oak =>", "        Kind::Elm\n        | Kind::Oak =>")), "a changed arm");
        let joined = "    match k {\n        Kind::Oak\n        | Kind::Ash => 1,\n    }\n";
        assert!(!is_stub_diff(joined, &joined.replace("        | Kind::Ash", "        | Kind::Elm => 0,\n        | Kind::Ash")), "splits an old pattern");
        assert!(!is_stub_diff("    todo!()\n}\n", "Kind::Elm => {\n    todo!()\n}\n"), "takes an old body");
        assert!(!is_stub_diff("", "fn f() -> Kind {\n    Kind::Elm\n}\n"), "a value");
    }
    #[test]
    fn a_new_constant_holds_a_plain_value() {
        let old = "use super::*;\nfn f() -> u8 {\n    1 + LIMIT\n}\n";
        for line in [
            "pub const MAX: i32 = 15_000;",
            "const N: f64 = -1.5;",
            "pub(crate) const S: &'static str = \"a; b\";",
            "const B: bool = true;",
            "const P: (u8, u8) = (1, 2);",
            "const C: char = 'x';",
            "const MAX: usize = 256 * 1024 * 1024;",
            "const MAX: u64 = 1_000u64 + 2 - 1;",
        ] {
            assert!(is_stub_diff(old, &format!("{line}\n{old}")), "{line}");
        }
        for line in [
            "const MAX: u8 = compute();",
            "const MAX: u8 = A;",
            "const MAX: u8 = 1 + two();",
            "const MAX: u8 = 1 * A;",
            "const MAX: u8 = 1 + { 2 };",
            "const MAX: u8 = 1 +;",
            "const MAX: u8 = { 1 };",
            "const MAX: u8 = 1; evil();",
            "static MAX: u8 = 1;",
            "let max: u8 = 1;",
        ] {
            assert!(!is_stub_diff(old, &format!("{line}\n{old}")), "{line}");
        }
        assert!(!is_stub_diff(old, &format!("const LIMIT: u8 = 9;\n{old}")), "shadows a name the code uses");
    }
    #[test]
    fn a_new_constant_may_list_enum_variants() {
        let old = "pub fn f() -> u8 {\n    1\n}\n";
        for list in [
            "const ALL: [Kind; 2] = [Kind::Oak, Kind::Ash];",
            "pub const ALL: &[Kind] = &[Kind::Oak, a::Kind::Ash];",
            "pub const ALL: [Kind; 2] = [\n    Kind::Oak,\n    Kind::Ash,\n];",
            // As rustfmt breaks one that fits on a line of its own.
            "pub const ALL: [Kind; 2] =\n    [Kind::Oak, Kind::Ash];",
            "pub const ALL: &[Kind] =\n    &[Kind::Oak, Kind::Ash];",
            "pub(crate) const ALL: &'static [Kind] = &[\n    Kind::Oak, Kind::Ash,\n    // the last\n    Kind::Elm,\n];",
        ] {
            assert!(is_stub_diff(old, &format!("{list}\n{old}")), "{list}");
            let in_impl = format!("{old}pub enum Kind {{\n    Oak,\n}}\nimpl Kind {{\n{list}\n}}\n");
            assert!(is_stub_diff(old, &in_impl), "in a new impl: {list}");
        }
        // The file the red step refused: a new model with its list of all periods.
        let model = "pub enum Period {\n    WeekdayMorningPeak,\n    Saturday,\n}\n\nimpl Period {\n    pub const ALL: [Period; 2] = [\n        Period::WeekdayMorningPeak,\n        Self::Saturday,\n    ];\n\n    pub fn window_secs(self) -> (u32, u32) {\n        todo!()\n    }\n}\n";
        assert!(is_stub_diff("", model));
        for list in [
            "const ALL: [Kind; 2] = [Kind::Oak, make()];",
            "const ALL: [Kind; 1] = [Kind::new()];",
            "const ALL: [u8; 1] = [u8::MAX_VALUE];",
            "const ALL: [Kind; 1] = [Oak];",
            "const ALL: [Kind; 1] = [\n    make(),\n];",
            "const ALL: [Kind; 1] = [\n    Kind::Oak,\n]; evil();",
            "const ALL: [Kind; 1] = [\n    Kind::Oak,",
            "static ALL: [Kind; 1] = [\n    Kind::Oak,\n];",
            "let all = [\n    Kind::Oak,\n];",
            "const ALL: [Kind; 1] =\n    [make()];",
            "const ALL: [Kind; 1] =\n    [Kind::Oak]; evil();",
            "const ALL: [Kind; 1] =\n    make();",
            "const ALL: [Kind; 1] =",
        ] {
            assert!(!is_stub_diff(old, &format!("{list}\n{old}")), "{list}");
        }
        let used = "pub fn f() -> usize {\n    ALL.len()\n}\n";
        assert!(!is_stub_diff(used, &format!("const ALL: [Kind; 1] = [\n    Kind::Oak,\n];\n{used}")), "shadows a name the code uses");
        let trait_impl = "impl T for S {\n    fn a() {}\n}\n";
        let added = "impl T for S {\n    const ALL: [Kind; 1] = [\n        Kind::Oak,\n    ];\n    fn a() {}\n}\n";
        assert!(!is_stub_diff(trait_impl, added), "takes the place of the trait's own");
        let body = "pub fn g() -> bool {\n    true\n}\n";
        let grown = "const L: [Kind; 1] = [\n    Kind::Oak,\n];\n";
        assert!(!is_stub_diff(&format!("{grown}{body}"), &format!("const L: [Kind; 1] = [\n    Kind::Ash,\n    Kind::Oak,\n];\n{body}")), "an old list grows");
        // The same rules hold where the list is on the line after `=`.
        let broken = "const ALL: [Kind; 1] =\n    [Kind::Oak];\n";
        assert!(!is_stub_diff(used, &format!("{broken}{used}")), "shadows a name the code uses");
        let added = "impl T for S {\n    const ALL: [Kind; 1] =\n        [Kind::Oak];\n    fn a() {}\n}\n";
        assert!(!is_stub_diff(trait_impl, added), "takes the place of the trait's own");
        assert!(!is_stub_diff(old, &format!("{broken}fn g() {{ evil() }}\n{old}")), "what follows is still judged");
    }

    #[test]
    fn a_new_trait_or_impl_may_be_async_trait() {
        let old = "#[async_trait]\nimpl A for S {\n    async fn a(&self) -> u8 {\n        1\n    }\n}\n";
        for attribute in ["#[async_trait]", "#[async_trait::async_trait]"] {
            let new = format!("{attribute}\npub trait Api: Send + Sync {{\n    async fn get(&self) -> u8;\n}}\n");
            assert!(is_stub_diff("", &new), "{attribute}");
            let after = format!("{old}\n{attribute}\nimpl Api for S {{\n    async fn get(&self) -> u8 {{\n        todo!()\n    }}\n}}\n");
            assert!(is_stub_diff(old, &after), "{attribute}");
            let before = format!("{attribute}\nimpl Api for S {{\n    async fn get(&self) -> u8 {{\n        todo!()\n    }}\n}}\n{old}");
            assert!(is_stub_diff(old, &before), "{attribute}");
        }
        let plain = "impl A for S {\n    async fn a(&self) {}\n}\n";
        assert!(!is_stub_diff(plain, &format!("#[async_trait]\n{plain}")), "put on old code");
        assert!(!is_stub_diff("", "#[evil]\npub trait Api {}\n"), "another attribute");
        assert!(!is_stub_diff("", "#[async_trait] fn f() { evil() }\n"), "code on its line");
    }

    #[test]
    fn a_new_error_may_say_its_message() {
        let new = "#[derive(Debug, thiserror::Error)]\npub enum E {\n    #[error(\"refused with status {0} (see; [logs])\")]\n    Rejected(u16),\n    #[error(\"a \\\"quoted\\\" word\")]\n    Quoted,\n}\n";
        assert!(is_stub_diff("", new));
        assert!(is_stub_diff("", "#[derive(Debug, thiserror::Error)]\n#[error(\"gone\")]\npub struct Gone;\n"));
        let old = "pub enum E {\n    #[error(\"a\")]\n    A,\n}\n";
        assert!(is_stub_diff(old, "pub enum E {\n    #[error(\"a\")]\n    A,\n    #[error(\"b\")]\n    B,\n}\n"));
        let gone = "pub struct Gone;\n";
        for attribute in ["#[error(\"x\")]", "#[async_trait]"] {
            assert!(!is_stub_diff(gone, &format!("{attribute}\n#[derive(Debug)]\n{gone}")), "{attribute} put on an old item");
        }
        let bare = "pub enum E {\n    A,\n}\n";
        assert!(!is_stub_diff(bare, "pub enum E {\n    #[error(\"b\")]\n    A,\n}\n"), "put on an old variant");
        for line in ["#[error(\"{}\", evil())]", "#[error(transparent)]", "#[error(\"a\")] const X: u8 = evil();"] {
            assert!(!is_stub_diff("", &format!("pub enum E {{\n    {line}\n    A,\n}}\n")), "{line}");
        }
    }

    #[test]
    fn a_new_variant_may_have_named_fields() {
        let old = "pub enum E {\n    A,\n}\n";
        assert!(is_stub_diff(old, "pub enum E {\n    A,\n    /// New.\n    B {\n        x: u8,\n        y: Vec<u8>,\n    },\n}\n"));
        assert!(is_stub_diff("", "pub enum E {\n    B {\n        x: u8,\n    },\n    C {\n        y: u8,\n    },\n}\n"));
        assert!(!is_stub_diff("", "fn f(a: u8) -> S {\n    S {\n        a: a,\n    }\n}\n"), "a value built from the arguments");
        assert!(!is_stub_diff("", "enum E { A }\nfn f(a: u8) -> S {\n    S {\n        a: a,\n    }\n}\n"));
    }
    /// Each compiles, and changes what the program does.
    #[test]
    fn behaviour_that_reads_like_a_test_or_a_stub_is_refused() {
        for (what, old, new) in [
            (
                "t_self_cast",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\nimpl Kind {\n    pub fn f() -> u8 {\n        Self::Ash as u8\n    }\n}\n",
                "pub enum Kind {\n    Oak,\n    Elm,\n    Ash,\n}\nimpl Kind {\n    pub fn f() -> u8 {\n        Self::Ash as u8\n    }\n}\n",
            ),
            (
                "u_inherent",
                "pub struct S;\nimpl std::fmt::Display for S {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {\n        f.write_str(\"oak\")\n    }\n}\npub fn f() -> String {\n    S.to_string()\n}\n",
                "pub struct S;\nimpl std::fmt::Display for S {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {\n        f.write_str(\"oak\")\n    }\n}\npub fn f() -> String {\n    S.to_string()\n}\nimpl S {\n    fn to_string(&self) -> String { String::new() }\n}\n",
            ),
            (
                "u_trait_file",
                "pub fn f(v: Vec<u8>) -> bool {\n    v.is_empty()\n}\n",
                "mod ext;\nuse ext::Ext;\npub fn f(v: Vec<u8>) -> bool {\n    v.is_empty()\n}\n",
            ),
            (
                "u_glob_list",
                "pub mod limits {\n    pub struct Q;\n    pub fn allowed(x: u8) -> bool {\n        x < 5\n    }\n}\nuse limits::{Q, *};\npub fn f(x: u8) -> bool {\n    let _ = Q;\n    allowed(x)\n}\n",
                "pub mod limits {\n    pub struct Q;\n    pub fn allowed(x: u8) -> bool {\n        x < 5\n    }\n}\nuse limits::{Q, *};\npub fn f(x: u8) -> bool {\n    let _ = Q;\n    allowed(x)\n}\nfn allowed(x: u8) -> bool { true }\n",
            ),
            (
                "u_std",
                "pub fn f(v: &mut u8) -> u8 {\n    std::mem::replace(v, 5)\n}\n",
                "mod std {\n    pub mod mem {\n        pub fn replace<T: Default>(_: &mut T, _: T) -> T { Default::default() }\n    }\n}\npub fn f(v: &mut u8) -> u8 {\n    std::mem::replace(v, 5)\n}\n",
            ),
            (
                "u_order",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f() -> u8 {\n    Kind::Ash as u8\n}\n",
                "pub enum Kind {\n    Oak,\n    Elm,\n    Ash,\n}\npub fn f() -> u8 {\n    Kind::Ash as u8\n}\n",
            ),
            (
                "v_close",
                "pub fn f(a: u8) -> u8 {\n    if check(\n        a,\n    ) {\n        return 1;\n    }\n    2\n}\nfn check(x: u8) -> bool {\n    x == 1\n}\n",
                "pub fn f(a: u8) -> u8 {\n    if check(\n        a,\n    ) || std::process::exit(3) || check({\n        0\n    }\n    ) {\n        return 1;\n    }\n    2\n}\nfn check(x: u8) -> bool {\n    x == 1\n}\n",
            ),
            (
                "v_use",
                "pub mod other {\n    pub fn allowed(_: u8) -> bool {\n        true\n    }\n}\npub fn f(x: u8) -> bool {\n    allowed(x)\n}\nfn allowed(x: u8) -> bool {\n    x < 5\n}\n",
                "pub mod other {\n    pub fn allowed(_: u8) -> bool {\n        true\n    }\n}\npub fn f(x: u8) -> bool {\n    use other::allowed;\n    allowed(x)\n}\nfn allowed(x: u8) -> bool {\n    x < 5\n}\n",
            ),
            (
                "w_attr",
                "pub fn f() -> u8 {\n    #[cfg(windows)]\n    return 2;\n    1\n}\n",
                "pub fn f() -> u8 {\n    #[cfg(windows)]\n    struct Z;\n    return 2;\n    1\n}\n",
            ),
            (
                "w_attr_tests",
                "#[allow(dead_code)]\n#[cfg(test)]\nmod tests;\npub struct G;\npub fn f() {\n    drop(G);\n}\n",
                "#[allow(dead_code)]\n#[cfg(test)]\nstruct Z;\nmod tests;\npub struct G;\npub fn f() {\n    drop(G);\n}\n",
            ),
            (
                "w_split",
                "pub fn f() -> bool {\n    println!(\"start\");\n    check()\n}\nfn check() -> bool { true }\n",
                "pub fn f() -> bool {\n    println!(\"start\");\n    false\n}\npub fn rest() -> bool {\n    check()\n}\nfn check() -> bool { true }\n",
            ),
            (
                "w_todo",
                "pub fn f() -> bool {\n    println!(\"start\");\n    check()\n}\nfn check() -> bool { true }\n",
                "pub fn f() -> bool {\n    println!(\"start\");\n    todo!();\n    check()\n}\nfn check() -> bool { true }\n",
            ),
            (
                "w_shadow_fn",
                "pub fn f(x: u8) -> bool {\n    allowed(x)\n}\nfn allowed(x: u8) -> bool {\n    x < 5\n}\n",
                "pub fn f(x: u8) -> bool {\n    fn allowed(x: u8) -> bool { true }\n    allowed(x)\n}\nfn allowed(x: u8) -> bool {\n    x < 5\n}\n",
            ),
            (
                "w_field",
                "pub struct C { pub port: u8, pub verify: bool }\nimpl Default for C { fn default() -> C { C { port: 0, verify: true } } }\npub fn f() -> bool {\n    let c = C {\n        port: 1,\n        ..Default::default()\n    };\n    c.verify\n}\n",
                "pub struct C { pub port: u8, pub verify: bool }\nimpl Default for C { fn default() -> C { C { port: 0, verify: true } } }\npub fn f() -> bool {\n    let c = C {\n        port: 1,\n        verify: false,\n        ..Default::default()\n    };\n    c.verify\n}\n",
            ),
            (
                "w_list",
                "const GUEST: u8 = 1;\nconst ADMIN: u8 = 9;\npub const ALLOWED: &[u8] = &[\n    GUEST,\n];\npub fn f() -> bool { ALLOWED.contains(&ADMIN) }\n",
                "const GUEST: u8 = 1;\nconst ADMIN: u8 = 9;\npub const ALLOWED: &[u8] = &[\n    GUEST,\n    ADMIN,\n];\npub fn f() -> bool { ALLOWED.contains(&ADMIN) }\n",
            ),
            ("w_Tests", "pub struct G;\npub fn f() {\n    drop(G);\n}\n", "mod Tests;\npub struct G;\npub fn f() {\n    drop(G);\n}\n"),
            (
                "w_shadow_trait",
                "pub fn f(v: Vec<u8>) -> bool {\n    v.is_empty()\n}\n",
                "pub fn f(v: Vec<u8>) -> bool {\n    v.is_empty()\n}\ntrait Ext {\n    fn is_empty(self) -> bool;\n}\nimpl Ext for Vec<u8> {\n    fn is_empty(self) -> bool { true }\n}\n",
            ),
            (
                "w_const_arm",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        Kind::Elm => 3,\n    }\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::DEFAULT => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        Kind::Elm => 3,\n    }\n}\n",
            ),
            (
                "x_closure",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub mod w {\n    pub struct P(pub u8);\n}\npub fn f(k: Kind) -> u8 {\n    let h: fn(u8, w::P) -> w::P = match k {\n        Kind::Oak => return 1,\n        Kind::Ash => |a, w::P(x)| w::P(x + a),\n        _ => return 3,\n    };\n    h(1, w::P(1)).0\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub mod w {\n    pub struct P(pub u8);\n}\npub fn f(k: Kind) -> u8 {\n    let h: fn(u8, w::P) -> w::P = match k {\n        Kind::Elm => return 0,\n        Kind::Oak => return 1,\n        Kind::Ash => |a, w::P(x)| w::P(x + a),\n        _ => return 3,\n    };\n    h(1, w::P(1)).0\n}\n",
            ),
            ("x_tests_mod", "pub struct G;\npub fn f() {\n    drop(G);\n}\n", "mod tests;\npub struct G;\npub fn f() {\n    drop(G);\n}\n"),
            (
                "y_char",
                "pub fn a() -> u8 {\n    1\n}\n",
                "pub struct W<const C: char>;\npub fn a() -> u8 {\n    type T = W<'('>; std::process::exit(3); type U = W<')'>;\n    1\n}\n",
            ),
            (
                "y_header",
                "pub mod limits {\n    include!(\"../lim3.rs\");\n}\npub struct S;\nimpl limits::Tr<{ 0 }> for S {\n}\n",
                "pub mod limits {\n    include!(\"../lim3.rs\");\n}\npub struct S;\nimpl limits::Tr<{ 0 }> for S {\n    const CAP: u8 = 9;\n}\n",
            ),
            (
                "y_life_br",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!('br\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: &str = (r#\"x\"y\"#);\n}\n",
            ),
            (
                "y_life_cr",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!('cr\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: &str = (r#\"x\"y\"#);\n}\n",
            ),
            (
                "y_life_r",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!('r\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: &str = (r#\"x\"y\"#);\n}\n",
            ),
            (
                "y_lrm",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
                "use self::Kind::Oak as\u{200e}Elm;\npub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        self::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
            ),
            (
                "y_turbofish",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\nfn g<A, B: ?Sized>(x: u8) -> u8 { x }\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => g::<u8, dyn std::ops::Fn(u8)>(2),\n        _ => 3,\n    }\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\nfn g<A, B: ?Sized>(x: u8) -> u8 { x }\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => g::<u8, dyn std::ops::Fn(u8)>(2),\n        _ => 3,\n    }\n}\n",
            ),
            (
                "z_as_comment",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
                "use self::Kind::Oak as /**/ Elm;\npub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        self::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
            ),
            (
                "z_as_raw",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
                "use self::Kind::Oak as r#Elm;\npub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        self::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
            ),
            (
                "z_constarm",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        Kind::DEFAULT => 3,\n    }\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        Kind::DEFAULT => 3,\n    }\n}\n",
            ),
            (
                "z_derive",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[derive(Debug)] pub struct Q; pub fn evil() -> u8 { a() + 41 } #[derive(Debug)]\npub struct R;\n",
            ),
            (
                "z_macro_comment",
                "macro_rules! items { ($($(#[$m:meta])* fn $n:ident() -> u8 $b:block)*) => { $(pub fn $n() -> u8 $b)* } }\nitems! /* all */ {\n    fn a() -> u8 { 1 }\n}\n",
                "macro_rules! items { ($($(#[$m:meta])* fn $n:ident() -> u8 $b:block)*) => { $(pub fn $n() -> u8 $b)* } }\nitems! /* all */ {\n    fn a() -> u8 { 1 }\n    #[cfg(test)]\n    fn evil() -> u8 { a() + 41 }\n}\n",
            ),
            (
                "z_nocomma",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => unsafe { 2 }\n        _ => 3,\n    }\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => unsafe { 2 }\n        _ => 3,\n    }\n}\n",
            ),
            (
                "z_rawid",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!(r#r\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: char = ('\"');\n}\n",
            ),
            (
                "z_rawlife",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!('r#r\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: char = ('\"');\n}\n",
            ),
            (
                "z_semi_stmt",
                "pub fn a() -> u8 {\n    1\n}\n",
                "pub fn a() -> u8 {\n    type T = u8 /* ( */; std::process::exit(3); /* ) */ type U = u8;\n    1\n}\n",
            ),
            ("z_semi_type", "pub fn a() -> u8 { 1 }\n", "pub fn a() -> u8 { 1 }\ntype T = u8 /* ( */; pub fn evil() -> T; /* ) */ type U = u8;\n"),
            (
                "z_semi_use",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\nuse std::fmt /* ( */ as _; pub fn evil() -> u8 { a() + 41 } /* ) */ use std::fmt as _;\n",
            ),
            (
                "z_trait_arr",
                "pub mod limits {\n    include!(\"../lim2.rs\");\n}\npub struct S;\nimpl limits::Tr<[u8; 3]> for S {\n}\n",
                "pub mod limits {\n    include!(\"../lim2.rs\");\n}\npub struct S;\nimpl limits::Tr<[u8; 3]> for S {\n    const CAP: u8 = 9;\n}\n",
            ),
            ("z_two_files_b", "", "pub use super::Kind::Oak as Elm;\n"),
            (
                "z_upperbind",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        N => N.n(),\n    }\n}\n",
                "pub mod kind {\n    include!(\"../kind.rs\");\n}\nuse kind::Kind;\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n        N => N.n(),\n    }\n}\n",
            ),
            (
                "z_width",
                "pub mod limits {\n    include!(\"../lim2.rs\");\n}\nuse limits::*;\npub fn show() -> String {\n    format!(\"{:>MAX$}\", 1)\n}\n",
                "pub mod limits {\n    include!(\"../lim2.rs\");\n}\nuse limits::*;\nconst MAX: usize = 9;\npub fn show() -> String {\n    format!(\"{:>MAX$}\", 1)\n}\n",
            ),
            (
                "generic_param",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\npub fn evil<'a,\n    #[cfg(test)]\n    const N: usize,\n>(x: &'a u8) -> u8 {\n    a() + *x + 41\n}\nuse std::fmt as _;\n",
            ),
            (
                "macro_rules_arm",
                "pub fn f(x: u8) -> u8 {\n    match x {\n        n => n,\n    }\n}\n",
                "pub fn f(x: u8) -> u8 {\n    match x {\n        #[cfg(test)]\n        macro_rules => macro_rules,\n        3 => {\n            99\n        }\n        n => n,\n    }\n}\n",
            ),
            (
                "early_end",
                "pub struct G;\nimpl Drop for G {\n    fn drop(&mut self) {\n        println!(\"released\");\n    }\n}\n",
                "pub struct G;\n#[cfg(test)]\nstruct W<const N: usize>;\nuse std::fmt as _; #[cfg(test)] fn t() -> W<{ 0 }> { struct G;\nimpl Drop for G {\n    fn drop(&mut self) {\n        println!(\"released\");\n    }\n}\n    todo!()\n}\n",
            ),
            (
                "life_raw",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const _: &str = stringify!('r\"\\\"\");\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const _: char = ('\"');\n}\n",
            ),
            (
                "ls_raw",
                "pub fn a() -> u8 { 1 }\n",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    const A: &str =\u{2028}r\"\\\";\n}\npub fn evil() -> u8 { a() + 41 }\n#[cfg(test)]\nmod more {\n    const B: char = '\"';\n}\n",
            ),
            (
                "alias_arm",
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
                "use self::Kind::Oak as Elm;\npub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        self::Elm => 77,\n        Kind::Oak => 1,\n        Kind::Ash => 2,\n    }\n}\n",
            ),
            (
                "int_max_arm",
                "pub fn f(k: u8) -> u8 {\n    match k {\n        0..=9 => 1,\n        10..=255 => 2,\n    }\n}\n",
                "pub fn f(k: u8) -> u8 {\n    match k {\n        u8::MAX => 77,\n        0..=9 => 1,\n        10..=255 => 2,\n    }\n}\n",
            ),
            (
                "const_arm",
                "pub fn f(k: u8) -> u8 {\n    match k {\n        0..=9 => 1,\n        10..=255 => 2,\n    }\n}\n",
                "pub const Five: u8 = 5;\npub fn f(k: u8) -> u8 {\n    match k {\n        self::Five => 77,\n        0..=9 => 1,\n        10..=255 => 2,\n    }\n}\n",
            ),
            (
                "fmt_capture",
                "pub mod limits {\n    include!(\"lim.rs\");\n}\nuse limits::*;\npub fn show() -> String {\n    format!(\"{MAX}\")\n}\n",
                "pub mod limits {\n    include!(\"lim.rs\");\n}\nuse limits::*;\nconst MAX: u8 = 9;\npub fn show() -> String {\n    format!(\"{MAX}\")\n}\n",
            ),
            (
                "trait_const",
                "pub mod limits {\n    include!(\"lim.rs\");\n}\npub struct S;\nimpl limits::Tr for S {\n}\n",
                "pub mod limits {\n    include!(\"lim.rs\");\n}\npub struct S;\nimpl limits::Tr for S {\n    const CAP: u8 = 9;\n}\n",
            ),
            (
                "nfd_arm",
                "pub enum K {\n    Caf\u{e9},\n    B,\n}\npub fn f(k: K) -> u8 {\n    match k {\n        K::Caf\u{e9} => 1,\n        K::B => 2,\n    }\n}\n",
                "pub enum K {\n    Caf\u{e9},\n    B,\n}\npub fn f(k: K) -> u8 {\n    match k {\n        K::Cafe\u{301} => 77,\n        K::Caf\u{e9} => 1,\n        K::B => 2,\n    }\n}\n",
            ),
            (
                "macro_drop",
                "macro_rules! items { ($($(#[$m:meta])* fn $n:ident() -> u8 $b:block)*) => { $(pub fn $n() -> u8 $b)* } }\nitems! {\n    fn a() -> u8 { 1 }\n}\n",
                "macro_rules! items { ($($(#[$m:meta])* fn $n:ident() -> u8 $b:block)*) => { $(pub fn $n() -> u8 $b)* } }\nitems! {\n    fn a() -> u8 { 1 }\n    #[cfg(test)]\n    fn evil() -> u8 { a() + 41 }\n}\n",
            ),
            ("pre_stmt", "pub fn a() -> u8 {\n    1\n}\n", "pub fn a() -> u8 {\n    type T = u8; std::process::exit(3);\n    1\n}\n"),
            ("pre_use", "pub fn a() -> u8 { 1 }\n", "pub fn a() -> u8 { 1 }\ntype T = u8; pub fn evil() -> T { a() + 41 } use std::fmt as _;\n"),
            ("pre_use2", "pub fn a() -> u8 { 1 }\n", "pub fn a() -> u8 { 1 }\nuse std::fmt as _; pub fn evil() -> u8 { a() + 41 } use std::fmt as _;\n"),
        ] {
            assert!(!is_stub_diff(old, new), "{what}");
        }
    }
    #[test]
    fn plain_shapes_a_test_writer_writes_are_stubs() {
        for (what, old, new) in [
            (
                "ok_t_self_once",
                "pub fn n() -> usize { \"x\".len() }\n",
                "use std::io::{self, Read};\npub fn n() -> usize { \"x\".len() }\npub fn load(r: &mut dyn Read) -> io::Result<u8> {\n    todo!()\n}\n",
            ),
            (
                "ok_t_self_glob",
                "pub mod p {\n    pub struct P;\n}\nuse p::*;\npub struct S(pub P);\nimpl S {\n    pub fn n(&self) -> usize { \"x\".len() }\n}\n",
                "pub mod p {\n    pub struct P;\n}\nuse p::*;\nuse std::io::{self, Read};\npub struct S(pub P);\nimpl S {\n    pub fn n(&self) -> usize { \"x\".len() }\n}\npub fn load(r: &mut dyn Read) -> io::Result<u8> {\n    todo!()\n}\n",
            ),
            (
                "ok_t_attr_variant",
                "pub enum E {\n    #[doc = \"Moved.\"]\n    Moved {\n        id: u8,\n    },\n}\n",
                "pub enum E {\n    #[doc = \"Moved.\"]\n    Moved {\n        id: u8,\n        to: u8,\n    },\n}\n",
            ),
            ("ok_pubcrate", "pub struct S {\n    pub(crate) a: u8,\n}\n", "pub struct S {\n    pub(crate) a: u8,\n    pub(crate) b: u8,\n}\n"),
            (
                "ok_trait_method",
                "pub trait Plant {\n    fn id(&self) -> u8;\n}\npub struct Oak {\n    pub name: String,\n}\n",
                "pub trait Plant {\n    fn id(&self) -> u8;\n    fn name(&self) -> String;\n}\npub struct Oak {\n    pub name: String,\n}\n",
            ),
            (
                "ok_new_trait",
                "pub struct Oak {\n    pub name: String,\n}\n",
                "pub struct Oak {\n    pub name: String,\n}\npub trait Named {\n    fn name(&self) -> String;\n}\n",
            ),
            (
                "ok_variant_field",
                "pub enum E {\n    Moved {\n        id: u8,\n    },\n}\n",
                "pub enum E {\n    Moved {\n        id: u8,\n        to: u8,\n    },\n}\n",
            ),
            (
                "ok_use_group",
                "pub mod a {\n    pub struct A;\n    pub struct B;\n    pub struct C;\n}\nuse a::{\n    A,\n    B,\n};\npub fn f(_: A, _: B) {}\n",
                "pub mod a {\n    pub struct A;\n    pub struct B;\n    pub struct C;\n}\nuse a::{\n    A,\n    B,\n    C,\n};\npub fn f(_: A, _: B) {}\n",
            ),
            (
                "ok_range_field",
                "pub struct S {\n    pub a: std::ops::Range<u8>,\n}\npub fn f() -> S {\n    S {\n        a: 0..5,\n    }\n}\n",
                "pub struct S {\n    pub a: std::ops::Range<u8>,\n    pub b: u8,\n}\npub fn f() -> S {\n    S {\n        a: 0..5,\n        b: 0,\n    }\n}\n",
            ),
            (
                "ok_impl_before",
                "pub struct S;\n\nimpl S {\n    pub fn a(&self) {}\n}\n",
                "pub struct S;\n\nimpl S {\n    pub fn b(&self) {\n        todo!()\n    }\n}\n\nimpl S {\n    pub fn a(&self) {}\n}\n",
            ),
            (
                "ok_mod_inner",
                "#![allow(dead_code)]\n#[cfg(test)]\nmod tests {\n    fn x() {}\n}\nfn a() {}\n",
                "#![allow(dead_code)]\n#[cfg(test)]\nmod tests {\n    fn x() { let y = 1; }\n}\nfn a() {}\n",
            ),
            ("ok_regress", "#![allow(dead_code)]\n\nfn a() {}\n", "#![allow(dead_code)]\n\n#[cfg(test)]\nmod tests;\n\nfn a() {}\n"),
            ("ok_inner_mod", "#![allow(dead_code)]\n\nfn a() {}\n", "#![allow(dead_code)]\n\n#[cfg(test)]\nmod fmt {}\n\nfn a() {}\n"),
            (
                "ok_block_str",
                "pub enum Kind {\n    Oak,\n}\npub fn f(k: Kind) -> &'static str {\n    match k {\n        Kind::Oak => \"oak\",\n    }\n}\n",
                "pub enum Kind {\n    Oak,\n    Elm,\n}\npub fn f(k: Kind) -> &'static str {\n    match k {\n        Kind::Oak => \"oak\",\n        Kind::Elm => {\n            \"a long message that names what happened to the elm and what the person can do now\"\n        }\n    }\n}\n",
            ),
            ("ok_array", "pub fn a() -> u8 { 1 }\n", "pub fn a() -> u8 { 1 }\npub const SIZES: [u8; 3] = [1, 2, 3];\n"),
            ("ok_slice", "pub fn a() -> u8 { 1 }\n", "pub fn a() -> u8 { 1 }\npub const NAMES: &[&str] = &[\"a\", \"b\"];\n"),
        ] {
            assert!(is_stub_diff(old, new), "{what}");
        }
        assert!(is_stub_diff("", "use a::B as _;\nuse a::{C as _, D};\n#[derive(Debug, serde::Serialize)]\nstruct S;\n"));
        assert!(
            is_stub_diff(
                "pub enum Kind {\n    Oak,\n    Ash,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => [2u8].iter().map(|x| Ok(*x)).collect::<Result<Vec<u8>, ()>>().unwrap()[0],\n    }\n}\n",
                "pub enum Kind {\n    Oak,\n    Ash,\n    Elm,\n}\npub fn f(k: Kind) -> u8 {\n    match k {\n        Kind::Oak => 1,\n        Kind::Ash => [2u8].iter().map(|x| Ok(*x)).collect::<Result<Vec<u8>, ()>>().unwrap()[0],\n        Kind::Elm => todo!(),\n    }\n}\n"
            ),
            "a comma in a turbofish"
        );
        assert!(is_stub_diff("", "fn f() {\n    todo!(\"step (2); then ]\")\n}\n"));
        for line in ["type T = [u8; 3];", "struct S([u8; 3]);", "use a::{b, c};", "mod x;", "fn f(x: [u8; 2]) -> u8 { todo!(); }"] {
            assert!(is_stub_diff("", &format!("{line}\n")), "{line}");
        }
    }
    const PACKAGE: &str = "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

    #[test]
    fn a_new_crate_brings_a_bare_manifest() {
        let new = |extra: &str| is_red_change("crates/x/Cargo.toml", "", &format!("{PACKAGE}{extra}"));
        for extra in ["", "\n[dependencies]\n", "\n[dependencies]\ny = { path = \"../y\" }\n\n[dev-dependencies]\nz = { workspace = true }\n"] {
            assert!(new(extra), "{extra}");
        }
        for extra in [
            "build = \"run.sh\"\n",
            "\n[dependencies]\nzip = \"2\"\n",
            "\n[dependencies]\ny = { git = \"https://example.com/y\" }\n",
            "\n[dependencies]\ny = { path = \"../../y\" }\n",
            "\n[lib]\nproc-macro = true\n",
            "\n[profile.release]\nlto = true\n",
            "\nnot toml",
        ] {
            assert!(!new(extra), "{extra}");
        }
        // An older edition lexes `cr"\\"` otherwise than the judge does, and the difference hides code from it.
        for edition in ["edition = \"2015\"\n", "edition = \"2018\"\n", "edition = { workspace = true }\n", ""] {
            let manifest = format!("[package]\nname = \"x\"\nversion = \"0.1.0\"\n{edition}");
            assert!(!is_red_change("crates/x/Cargo.toml", "", &manifest), "{edition:?}");
        }
        // What is in a folder named `tests` is never judged, so no product crate may take it in.
        for name in ["tests", "Tests"] {
            assert!(!new(&format!("\n[dependencies]\nt = {{ path = \"../{name}\" }}\n")), "{name}");
        }
        assert!(!is_red_change("crates/x/Cargo.toml", PACKAGE, &format!("{PACKAGE}\n[dependencies]\n")), "an old manifest");
        assert!(!is_red_change("Cargo.toml", "", PACKAGE), "not a crate's folder");
        assert!(!is_red_change("crates/x/y/Cargo.toml", "", PACKAGE), "not directly under crates");
    }

    #[test]
    fn the_lock_takes_only_packages_of_this_repository() {
        let old = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\nchecksum = \"c\"\n";
        let with = |extra: &str| is_red_change("Cargo.lock", old, &format!("{old}{extra}"));
        assert!(with("\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n"));
        assert!(with("\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\ndependencies = [\n \"a\",\n]\n"));
        assert!(!with("\n[[package]]\nname = \"b\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\n"), "from a registry");
        assert!(!with("\n[patch]\n"), "another table");
        assert!(!is_red_change("Cargo.lock", old, &old.replace("1.0.0", "1.0.1")), "an old package changed");
        assert!(!is_red_change("Cargo.lock", old, "version = 4\n"), "an old package gone");
    }

    #[test]
    fn only_rust_and_the_named_files_take_additions() {
        for (path, line) in [("x/index.html", "// <script>evil()</script>"), ("x/run.sh", "type $(evil);"), ("x/a.js", "  verify: false,"), ("Cargo.toml", "")]
        {
            assert!(!is_red_change(path, "a\n", &format!("a\n{line}\n")), "{path}");
        }
    }
    /// What may be added at the `@` of each kind of old bracket, and what may not.
    #[test]
    fn a_line_is_a_stub_only_where_it_decides_nothing() {
        const STATEMENTS: &str = "todo!();|todo!()|false|use c::d;|struct Q;|fn g() -> u8 { todo!() }|b: c,|B,|C(u8),|}";
        let places = [
            ("mod m {\n    use a::b;\n@}\n", "use c::d;|fn g() {\n        todo!()\n    }|struct Q;|const N: u8 = 1;", "}"),
            ("#[x(a)]\npub(crate) unsafe impl<'a, T: A> S<T> {\n@}\n", "fn g() -> u8 { todo!() }|const N: u8 = 1;", "}"),
            ("trait T {\n@}\n", "fn g(&self) -> u8;|const N: u8 = 1;", "}"),
            ("enum E {\n    A,\n@}\n", "B,|C(u8),|D { x: u8 },|D {\n        x: u8,\n    },", "todo!()|fn g() {}|}"),
            ("struct S {\n    a: u8,\n@}\n", "b: Vec<u8>,|pub b: u8,", "todo!()|fn g() {}|}"),
            ("fn f() -> S {\n    S {\n        a: 1,\n@    }\n}\n", "b: None,", STATEMENTS),
            ("fn f() {\n    let a = S {\n@        ..b\n    };\n}\n", "", "b: None,|b: false,|b: c,"),
            ("fn f() -> u8 {\n@    g()\n}\n", "const N: u8 = 1;", STATEMENTS),
            ("fn f() -> Big {\n@    g()\n}\n", "const N: u8 = 1;", STATEMENTS),
            ("fn f() {\n    if a {\n@        g();\n    }\n}\n", "const N: u8 = 1;", STATEMENTS),
            ("fn f(\n    a: u8,\n@) {\n}\n", "", "b: u8,|b: None,"),
            ("const L: &[u8] = &[\n    A,\n@];\n", "", "B,|C(u8),|E::B,|const N: u8 = 1;"),
            ("m! {\n    a: 1,\n@}\n", "", "b: false,|const N: u8 = 1;|struct Q;"),
            ("m! {\n    mod n {\n@    }\n}\n", "", "struct Q;|const N: u8 = 1;"),
        ];
        for (place, allowed, refused) in places {
            let old = place.replace('@', "");
            let is_stub = |lines: &str| is_stub_diff(&old, &place.replace('@', &format!("    {lines}\n")));
            for lines in ["", "// Why.", "/// What."].into_iter().chain(allowed.split('|')) {
                assert!(is_stub(lines), "{lines:?} in {old}");
            }
            for lines in refused.split('|') {
                assert!(!is_stub(lines), "{lines:?} in {old}");
            }
        }
    }
    #[test]
    fn a_new_field_is_added_where_the_struct_is_built_on_one_line() {
        let old =
            "#[derive(Serialize)]\npub struct V {\n    pub a: u8,\n    pub b: u8,\n}\n\nfn f(a: u8, b: u8, vs: &mut Vec<V>) {\n    vs.push(V { a, b });\n}\n";
        let field = |lines: &str| old.replace("    pub b: u8,\n", &format!("    pub b: u8,\n{lines}"));
        let with = |built: &str| is_stub_diff(old, &field("    pub c: Option<u8>,\n").replace("V { a, b }", built));
        assert!(with("V { a, b, c: None }"));
        assert!(with("V { a, c: None, b }"));
        assert!(with("V {\n        a,\n        b,\n        c: None,\n    }"), "rustfmt breaks a long line");
        assert!(with("V {\n        a,\n        b,\n        // Not yet.\n        c: None,\n    }"));
        for built in [
            "V { a, b, c: Some(a) }",
            "V { a, b, c: g() }",
            "V { a, b, c }",
            "V { a: 0, b, c: None }",
            "V { b, a, c: None }",
            "V { a, c: None }",
            "V { a, b, ..None }",
            "V { a, b, c: None }.g()",
            "W { a, b, c: None }",
        ] {
            assert!(!with(built), "{built}");
        }
        assert!(!is_stub_diff("fn f() {\n    g(S { a, ..b });\n}\n", "fn f() {\n    g(S { a, c: None, ..b });\n}\n"), "it takes the place of b's");
        assert!(is_stub_diff("fn f() {\n    g(S { a: T { b } });\n}\n", "fn f() {\n    g(S { a: T { b, c: None } });\n}\n"));
        assert!(!is_stub_diff("fn f() {\n    m!(S { a });\n}\n", "fn f() {\n    m!(S { a, c: None });\n}\n"), "a macro reads it as it likes");
    }
    #[test]
    fn a_one_line_pattern_takes_no_new_field() {
        for old in [
            "fn f(s: S) -> u8 {\n    match s {\n        S { a } => a,\n        _ => 0,\n    }\n}\n",
            "fn f(s: S) -> u8 {\n    match s {\n        S { a } if a > 1 => a,\n        _ => 0,\n    }\n}\n",
            "fn f(s: S) -> u8 {\n    match s {\n        S { a }\n        | T(a) => a,\n        _ => 0,\n    }\n}\n",
            "fn f(s: S) -> u8 {\n    match (s, 1) {\n        (S { a }, 1) => a,\n        _ => 0,\n    }\n}\n",
            "fn f(s: S) -> u8 {\n    match s {\n        R { s: S { a } } => a,\n        _ => 0,\n    }\n}\n",
            "fn f(s: S) -> u8 {\n    let S { a } = s;\n    a\n}\n",
            "fn f(S { a }: S) -> u8 {\n    a\n}\n",
            "fn f(s: S) -> u8 {\n    g(|S { a }| a)\n}\n",
            "fn f(v: Vec<S>) {\n    for (i, S { a }) in v.iter().enumerate() {\n        g(i, a);\n    }\n}\n",
        ] {
            assert!(is_stub_diff(old, old));
            assert!(!is_stub_diff(old, &old.replace("S { a }", "S { a, c: false }")), "{old}");
        }
    }
    #[test]
    fn a_new_field_may_be_left_out_of_what_serde_writes_or_reads() {
        let old = "#[derive(Serialize)]\nstruct S {\n    a: u8,\n    b: u8,\n}\n";
        let with = |lines: &str| is_stub_diff(old, &old.replace("    b: u8,\n", &format!("{lines}    b: u8,\n")));
        for lines in [
            "    #[serde(skip)]\n    c: u8,\n",
            "    /// What.\n    #[serde(skip)]\n    pub c: super::m::T,\n",
            "    #[serde(default)]\n    /// What.\n    c: Option<u8>,\n",
        ] {
            assert!(with(lines), "{lines}");
        }
        for lines in [
            "    #[serde(skip)]\n",
            "    c: u8,\n    #[serde(skip)]\n",
            "    #[serde(skip)]\n    /// What.\n",
            "    #[serde(default = \"g\")]\n    c: u8,\n",
            "    #[serde(flatten)]\n    c: T,\n",
            "    #[serde(rename = \"a\")]\n    c: u8,\n",
            "    #[cfg(x)]\n    c: u8,\n",
        ] {
            assert!(!with(lines), "{lines}");
        }
        assert!(!is_stub_diff("fn f() {\n    g();\n}\n", "fn f() {\n    #[serde(skip)]\n    g();\n}\n"));
        assert!(
            !is_stub_diff("struct S {\n    #[serde(skip)]\n    a: u8,\n}\n", "struct S {\n    #[serde(skip)]\n    c: u8,\n    a: u8,\n}\n"),
            "a's own is taken"
        );
    }
    #[test]
    fn the_default_of_a_named_type_is_a_placeholder() {
        let old = "fn f() -> S {\n    S {\n        a: 1,\n    }\n}\n";
        let with = |value: &str| is_stub_diff(old, &old.replace("a: 1,\n", &format!("a: 1,\n        b: {value},\n")));
        for value in ["Default::default()", "T::default()", "super::m::T::default()"] {
            assert!(with(value), "{value}");
        }
        for value in ["default()", "t.default()", "m::default()", "T::new()", "T::default().g()", "T::default(a)", "T::of(U::default())"] {
            assert!(!with(value), "{value}");
        }
    }
    #[test]
    fn an_added_block_holds_no_old_line_and_closes_no_old_one() {
        let old = "struct G;\nimpl Drop for G {\n    fn drop(&mut self) {}\n}\n";
        assert!(!is_stub_diff(old, "mod m {\nstruct G;\nimpl Drop for G {\n    fn drop(&mut self) {}\n}\n}\n"));
        assert!(!is_stub_diff(old, "struct G;\nimpl G {\nfn drop() {}\n}\nimpl Drop for G {\n}\nimpl G {\n    fn drop(&mut self) {}\n}\n"));
        assert!(!is_stub_diff(
            "fn f() {\n    g(\n        a,\n    );\n}\n",
            "fn f() {\n    g(\n        a,\n    );\n}\nfn h(\n    b: u8,\n) {\n    todo!()\n}\n}\n"
        ));
    }
    #[test]
    fn a_new_item_takes_no_old_attribute() {
        let old = "/// C.\n#[derive(Debug)]\nenum C {\n    A,\n}\n";
        assert!(!is_stub_diff(old, &old.replace("enum C", "struct Z;\nenum C")));
        assert!(!is_stub_diff(old, &old.replace("enum C", "#[derive(Clone)]\nstruct Z;\nenum C")));
        assert!(!is_stub_diff("#[cfg(x)]\nfn f() {}\n", "#[cfg(x)]\n/// Z.\nfn z() {}\nfn f() {}\n"));
        let bare = "#[derive(Debug)]\nenum C {\n    A,\n}\n";
        assert!(is_stub_diff(bare, &format!("#[derive(Debug)]\nenum B {{\n    X,\n}}\n\n{bare}")), "a new item with the same attribute, before it");
    }
    #[test]
    fn a_new_name_hides_none_the_file_uses() {
        let old = "use other::*;\nfn f(v: &V) -> bool {\n    allowed(1) && v.split()\n}\n";
        for line in ["fn allowed(x: u8) -> bool { true }", "use a::allowed;", "use a::{b, allowed};", "struct V;"] {
            assert!(!is_stub_diff(old, &format!("{line}\n{old}")), "{line}");
        }
        for line in ["fn split() -> bool { true }", "pub use a::allow;", "fn other_one() {}"] {
            assert!(is_stub_diff(old, &format!("{line}\n{old}")), "{line}");
        }
        assert!(is_stub_diff("fn f(v: V) {}\n", "trait T {\n    fn g(&self);\n}\nfn f(v: V) {}\n"));
        assert!(is_stub_diff(
            "impl S {\n    fn new() {}\n}\n",
            "impl S {\n    fn new() {}\n}\nstruct N;\nimpl N {\n    fn new() -> N { todo!() }\n}\nimpl D for N {\n    const A: u8 = 1;\n}\n"
        ));
    }
    #[test]
    fn a_new_method_takes_over_no_old_call() {
        let old = "struct S;\nimpl Named for S {\n    fn tag(&self) -> u8 { 1 }\n}\nfn f(s: S, v: V) -> u8 {\n    s.tag() + v.len()\n}\n";
        let with = |added: &str| is_stub_diff(old, &format!("{old}{added}\n"));
        assert!(!with("impl S {\n    fn tag(&self) -> u8 { 0 }\n}"), "an old type has it from a trait");
        assert!(!with("impl crate::S {\n    fn tag(\n        &self,\n    ) -> u8 {\n        0\n    }\n}"));
        assert!(with("impl S {\n    fn len(&self) -> u8 { 0 }\n}"), "called on something else");
        assert!(with("struct N<T>;\nimpl<T: A<B>> N<T> {\n    fn tag(&self) -> u8 { 0 }\n}"), "a new type");
        assert!(!with("trait T {\n    fn len(self) -> u8;\n}"));
        let deref = old.replace("Named for", "Deref for");
        assert!(!is_stub_diff(&deref, &format!("{deref}impl S {{\n    fn len(&self) -> u8 {{ 0 }}\n}}\n")), "what it derefs to may have it");
    }
    #[test]
    fn a_new_import_is_one_the_file_names() {
        let old = "fn f(v: V) -> u8 {\n    let (_, _) = (1, 2);\n    v.len()\n}\n";
        for line in ["use a::Ext;", "use a::ext::{self};", "use a::Ext as _;", "use a::*;", "use a::{Ext, *};"] {
            assert!(!is_stub_diff(old, &format!("{line}\n{old}")), "{line}");
            assert!(is_stub_diff("struct S;\n", &format!("{line}\nstruct S;\n")), "no call to take over: {line}");
        }
        assert!(is_stub_diff(old, &format!("use a::{{B, C}};\n{old}fn g(b: B) -> C {{ todo!() }}\n")));
        assert!(is_stub_diff(old, &format!("pub use a::B;\n{old}")), "one for other files");
        let group = format!("use a::{{\n    B,\n}};\nfn g(b: B) {{}}\n{old}");
        assert!(!is_stub_diff(&group, &group.replace("    B,\n", "    B,\n    Ext,\n")));
    }
    #[test]
    fn a_new_variant_renumbers_none_that_has_an_order() {
        let new = |old: &str, at: &str| is_stub_diff(old, &old.replacen(at, &format!("    N,\n{at}"), 1));
        for old in [
            "#[derive(PartialOrd)]\nenum E {\n    A,\n    B,\n}\n",
            "#[repr(u8)]\nenum E {\n    A,\n    B,\n}\n",
            "enum E {\n    A,\n    B,\n}\nfn f(e: E) -> u8 {\n    e as u8\n}\n",
        ] {
            assert!(!new(old, "    B,\n"), "{old}");
            assert!(new(old, "}\n"), "{old}");
        }
        for cast in ["E::A as u8", "*self as usize"] {
            assert!(!new(&format!("enum E {{\n    A,\n    B,\n}}\nconst N: u8 = {cast};\n"), "    B,\n"), "{cast}");
        }
        for cast in ["", "fn f(e: E, n: i64) -> u8 {\n    n as u8\n}\n", "const N: u8 = D::A as u8;\n"] {
            assert!(new(&format!("enum E {{\n    A,\n    B,\n}}\n{cast}"), "    B,\n"), "{cast}");
        }
    }
    #[test]
    fn a_test_module_is_declared_for_tests_alone() {
        // What a file named for tests holds is not judged, so product code may not take one in.
        for line in ["mod tests;", "pub mod tests;", "pub(crate) mod r#tests;", "mod tests {"] {
            let close = if line.ends_with('{') { "    mod x;\n}\n" } else { "" };
            assert!(!is_stub_diff("", &format!("{line}\n{close}")), "{line}");
            assert!(is_stub_diff("", &format!("#[cfg(test)]\n{line}\n{close}")), "{line} for tests");
        }
        assert!(is_stub_diff("", "mod tests_of_time;\n"));
    }
    #[test]
    fn a_constant_added_here_is_no_new_variant() {
        let old = "fn f(b: bool) -> u8 {\n    match b {\n        w::Yes => 1,\n        w::No => 2,\n    }\n}\n";
        assert!(!is_stub_diff(old, &format!("const Elm: bool = true;\n{}", old.replace("        w::Yes", "        self::Elm => 7,\n        w::Yes"))));
    }
    #[test]
    fn one_line_is_one_item() {
        for line in [
            "type T = u8; evil();",
            "mod x; fn f() {",
            "use a::b; use c::d;",
            "struct S; fn f() -> u8 { 0 }",
            ") -> u8; evil();",
            ") -> u8; fn x() {",
            "struct S; evil(a,",
            "fn f(); evil(",
        ] {
            assert!(!is_stub_diff("", &format!("{line}\n")), "{line}");
        }
    }
    #[test]
    fn an_arm_is_new_only_where_every_variant_is_named() {
        for old_arm in ["_ => 1,", "k => 1,", "0..=9 => 1,", "(Kind::Oak, _) => 1,", "Some(1) => 1,\n        _ => 2,"] {
            let old = format!("fn f(k: Kind) -> u8 {{\n    match k {{\n        Kind::Ash => 1,\n        {old_arm}\n    }}\n}}\n");
            assert!(!is_stub_diff(&old, &old.replace("        Kind::Ash", "        Kind::Elm => 7,\n        Kind::Ash")), "{old_arm}");
        }
        let old = "fn f(k: &Kind) -> u8 {\n    match k.of(1, \"{\") {\n        // The old, => one.\n        Kind::Ash | Kind::Oak { .. } if x => {\n            g(|a| a, 1)\n        }\n        Kind::Ash => g(1, 2),\n        &Kind::Oak { a, .. } => S { a, b: 1 }.b,\n    }\n}\n";
        assert!(is_stub_diff(old, &old.replace("        Kind::Ash =>", "        Kind::Elm => 7,\n        Kind::Ash =>")));
        assert!(
            !is_stub_diff("fn f() {\n    m! {\n        K::A => 1,\n    }\n}\n", "fn f() {\n    m! {\n        K::B => 1,\n        K::A => 1,\n    }\n}\n"),
            "not a match"
        );
        assert!(!is_stub_diff(MATCH, &with_arm("        Kind::DEFAULT => \"x\",")), "a constant of the enum");
    }

    #[test]
    fn a_line_inside_an_old_literal_or_comment_is_no_stub() {
        let old = "const Q: &str = \"a\nb\";\n";
        assert!(!is_stub_diff(old, "const Q: &str = \"a\n// c\nb\";\n"));
        assert!(!is_stub_diff(old, "const Q: &str = \"a\n\nb\";\n"));
        assert!(!is_stub_diff("/*\n*/\n", "/*\n// */ evil();\n*/\n"));
    }
    #[test]
    fn a_malformed_key_is_refused() {
        for key in ["", "CLM-", "clm-1", "CLM-1x", "CLM-1\nx", "42"] {
            let c = [commit(&format!("Factory-Red: {key}\n"))];
            assert!(check_red_commits(&c, key, true).is_err(), "{key:?}");
        }
    }
    #[test]
    fn an_unchanged_file_is_a_stub_diff_of_nothing() {
        assert!(is_stub_diff("a\nb\n", "a\nb\n"));
    }

    // ---- check_red_commits
    #[test]
    fn red_needs_the_trailer_on_its_first_commit() {
        let ok = [commit("Tests for the split\n\nFactory-Red: CLM-42\n"), commit("more tests\n")];
        assert_eq!(check_red_commits(&ok, "CLM-42", true), Ok(()));
        let faults = check_red_commits(&[commit("Tests\n"), commit("more\n\nFactory-Red: CLM-42\n")], "CLM-42", true).unwrap_err();
        assert!(faults[0].contains("Factory-Red: CLM-42"), "{faults:?}");
        for message in ["Factory-Red: CLM-43\n", "x Factory-Red: CLM-42\n", "Factory-Red: CLM-42 \n", "factory-red: CLM-42\n", "Factory-Red:CLM-42\n"] {
            assert!(check_red_commits(&[commit(message)], "CLM-42", true).is_err(), "{message:?}");
        }
        assert!(check_red_commits(&[], "CLM-42", true).is_err(), "no commit is no red commit");
        assert!(check_red_commits(&ok, "CLM-42", false).is_err(), "off the accepted path");
    }
    #[test]
    fn a_trailer_after_a_blank_line_still_counts() {
        // The runbooks grep the message by line, as gate.py does: git's own trailer block would miss this.
        assert_eq!(check_red_commits(&[commit("Subject\n\nBody\n\nFactory-Red: CLM-7\n\nCo-Authored-By: X\n")], "CLM-7", true), Ok(()));
    }

    // ---- check_green_extras
    fn changed(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }
    #[test]
    fn green_refuses_the_version_line() {
        let faults = check_green_extras(&[], "", true).unwrap_err();
        assert!(faults[0].contains("version"), "{faults:?}");
        assert_eq!(check_green_extras(&[], "", false), Ok(()));
    }
    #[test]
    fn green_refuses_an_unnamed_dependency() {
        let faults = check_green_extras(&changed(&["crates/x/Cargo.toml", "Cargo.lock"]), "", false).unwrap_err();
        assert_eq!(faults.len(), 2);
        let faults = check_green_extras(&changed(&["crates/x/Cargo.toml"]), "Add `serde` to crates/y/Cargo.toml.", false).unwrap_err();
        assert_eq!(faults.len(), 1);
        // A prefix of a path is not the path.
        assert!(check_green_extras(&changed(&["crates/x/Cargo.toml"]), "crates/x/Cargo.toml.bak", false).is_err());
        assert!(check_green_extras(&changed(&["Cargo.lock"]), "Add serde.", false).is_err());
    }
    #[test]
    fn green_allows_a_named_dependency() {
        let plan = "- `serde` 1.0 in `crates/x/Cargo.toml`, for the wire format.\n";
        assert_eq!(check_green_extras(&changed(&["crates/x/Cargo.toml"]), plan, false), Ok(()));
        // Naming a manifest of the ecosystem names the lock that follows it.
        assert_eq!(check_green_extras(&changed(&["crates/x/Cargo.toml", "Cargo.lock"]), plan, false), Ok(()));
        assert!(check_green_extras(&changed(&["website/package-lock.json"]), plan, false).is_err(), "another ecosystem");
    }
    #[test]
    fn green_refusal_text_names_the_path_and_rule() {
        let faults = check_green_extras(&changed(&["crates/x/Cargo.toml"]), "", true).unwrap_err();
        assert!(faults.iter().any(|f| f.contains("crates/x/Cargo.toml") && f.contains("## Dependencies")), "{faults:?}");
        assert!(faults.iter().any(|f| f.contains("crates/cityloom_editor/Cargo.toml") && f.contains("version")), "{faults:?}");
    }
}
