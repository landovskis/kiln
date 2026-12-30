//! The planner's reply and the plan's checks: factory-plan's step 3, without
//! the posting. The plan is model output, so it is data: headings count only
//! at a line's start outside a code fence, and a problem names a section, never
//! quoting more than a short heading.

use crate::intake::triage::Flow;

/// What the planner answered: one question, or a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Question(String),
    Plan(String),
}

/// A question is a first non-blank line starting `QUESTION:`; anything else
/// is a plan. Blank text, and a question with no words, are errors.
pub fn parse_reply(text: &str) -> Result<Reply, String> {
    let Some(first) = text.lines().find(|line| !line.trim().is_empty()) else {
        return Err("the reply is blank".to_string());
    };
    match first.trim().strip_prefix("QUESTION:") {
        Some(question) if question.trim().is_empty() => Err("the reply's question is empty".to_string()),
        Some(question) => Ok(Reply::Question(question.trim().to_string())),
        None => Ok(Reply::Plan(text.to_string())),
    }
}

/// The `## ` headings a flow's plan must have, in order.
fn required(flow: Flow) -> &'static [&'static str] {
    match flow {
        Flow::Code => &["Change", "Where", "Slice dependencies", "Tests", "Strings", "Release", "Out of scope"],
        Flow::Docs => &["Change", "Where", "Facts", "Translation", "Out of scope"],
        Flow::Tests => &["Change", "Where", "Tests", "Faults", "Release", "Out of scope"],
    }
}

struct Section<'a> {
    heading: &'a str,
    body: Vec<&'a str>,
}

fn is_fence(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("```") || line.starts_with("~~~")
}

/// The `## ` sections of a plan, and whether a code fence is left open.
fn sections(plan: &str) -> (Vec<Section<'_>>, bool) {
    let mut found: Vec<Section> = Vec::new();
    let mut in_fence = false;
    for line in plan.lines() {
        if is_fence(line) {
            in_fence = !in_fence;
        } else if !in_fence && let Some(heading) = line.strip_prefix("## ") {
            found.push(Section { heading: heading.trim(), body: Vec::new() });
            continue;
        }
        if let Some(section) = found.last_mut() {
            section.body.push(line);
        }
    }
    (found, in_fence)
}

/// The body of the plan's one `## Change` section (outside code fences), up to the next `## ` heading. `None` when the plan has
/// no such section, more than one, or a code fence left open: what cannot be read cleanly is not guessed at.
pub fn change_section(plan: &str) -> Option<String> {
    let (found, open_fence) = sections(plan);
    if open_fence {
        return None;
    }
    let mut changes = found.iter().filter(|s| s.heading == "Change");
    let section = changes.next()?;
    if changes.next().is_some() {
        return None;
    }
    Some(section.body.join("\n"))
}

/// The line without its list marker (`-`, `*`, `+` or `1.`, then a space), or
/// the line itself.
fn strip_marker(line: &str) -> &str {
    let line = line.trim();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return rest.trim_start();
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    match line[digits..].strip_prefix(". ") {
        Some(rest) if digits > 0 => rest.trim_start(),
        _ => line,
    }
}

/// The items outside code fences: each non-blank line that is not indented
/// under an earlier one, with its marker stripped, and its indented
/// continuation lines.
fn items(body: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in body {
        if is_fence(line) {
            in_fence = !in_fence;
        } else if in_fence || line.trim().is_empty() {
        } else if line.starts_with(char::is_whitespace) && !found.is_empty() && !is_marked(line) {
            if let Some(last) = found.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else {
            found.push(strip_marker(line).to_string());
        }
    }
    found
}

fn is_marked(line: &str) -> bool {
    strip_marker(line).len() != line.trim().len()
}

fn has_content(body: &[&str]) -> bool {
    body.iter().any(|line| !line.trim().is_empty())
}

fn mentions(text: &str, word: &str) -> bool {
    text.to_lowercase().contains(&word.to_lowercase())
}

const KNOWN_EXTENSIONS: [&str; 19] =
    ["rs", "toml", "md", "mdx", "json", "ts", "tsx", "js", "css", "ftl", "py", "sh", "yml", "yaml", "html", "sql", "lock", "txt", "mjs"];

/// A word that looks like a file: a path whose last segment has an extension,
/// or a bare name with a known extension.
fn names_a_file(item: &str) -> bool {
    item.split_whitespace().any(|token| {
        if token.contains("://") {
            return false;
        }
        let token = token.trim_start_matches(|c: char| "`,;:()[]\"'!?*_.".contains(c));
        // A line, symbol or possessive after the name: `a.rs:42`, `a.rs::Type`, `a.rs#L10`, `a.rs's`.
        let token = token.split([':', '#', '(', '\'']).next().unwrap_or("");
        let token = token.trim_end_matches(|c: char| "`,;:()[]\"'!?*_.".contains(c));
        let last = token.rsplit('/').next().unwrap_or("");
        let Some((name, ext)) = last.rsplit_once('.') else {
            return false;
        };
        if name.is_empty() {
            return false;
        }
        if token.contains('/') {
            (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.chars().any(|c| c.is_ascii_alphabetic())
        } else {
            KNOWN_EXTENSIONS.contains(&ext)
        }
    })
}

/// A heading short enough to show: plan text is data.
fn shown(heading: &str) -> String {
    let short: String = heading.chars().take(30).collect();
    if short.len() < heading.len() { format!("{short}...") } else { short }
}

/// The problems of a plan for a flow; empty means it passes.
pub fn check_plan(flow: Flow, plan: &str) -> Vec<String> {
    let (found, open_fence) = sections(plan);
    let wanted = required(flow);
    let mut problems = Vec::new();
    if open_fence {
        problems.push("a code fence is never closed".to_string());
    }
    for name in wanted {
        match found.iter().filter(|s| s.heading == *name).count() {
            0 => problems.push(format!("## {name} is missing")),
            1 => {}
            _ => problems.push(format!("## {name} appears more than once")),
        }
    }
    // A code plan may also name the manifests it changes: the green import takes a change to one only if it does.
    let optional = |heading: &str| flow == Flow::Code && heading == "Dependencies";
    if found.iter().filter(|s| optional(s.heading)).count() > 1 {
        problems.push("## Dependencies appears more than once".to_string());
    }
    for section in &found {
        if !wanted.contains(&section.heading) && !optional(section.heading) {
            problems.push(format!("unexpected heading ## {}", shown(section.heading)));
        }
    }
    if problems.is_empty() && found.iter().map(|s| s.heading).filter(|h| !optional(h)).ne(wanted.iter().copied()) {
        problems.push("the headings are out of order".to_string());
    }
    if !problems.is_empty() {
        return problems;
    }
    for section in &found {
        section_problems(flow, section, &mut problems);
    }
    if flow == Flow::Tests {
        let (refused, others) = faults_problems(plan);
        problems.extend(others);
        if refused || has_browser_test(plan) {
            problems.push(UNPROVABLE.to_string());
        }
    }
    problems
}

/// What the tests flow's proof cannot cover yet: browser tests, and faults in markup or styles.
const UNPROVABLE: &str = "the tests flow cannot prove browser tests or markup and style faults yet: a person has to take this issue";

/// The kinds `faults.py` reads (`KINDS`), with the keys an entry must and may have (`_KEYS`).
const FAULT_KINDS: [(&str, &str); 2] = [("rust", "functions"), ("ftl", "messages")];

/// A planner's text shown in a problem: ASCII letters, digits and `_-.` only (anything else becomes `_`, so no link, mention,
/// markup or control or bidi character gets through), cut to 40 characters.
fn shown_name(name: &str) -> String {
    let plain: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "_-.".contains(c) { c } else { '_' }).collect();
    if plain.chars().count() > 40 { format!("{}...", plain.chars().take(40).collect::<String>()) } else { plain }
}

/// Whether a fault may name this file, as `faults.py`'s `_file_ok` says: a source file under `crates/`, in plain characters. The plan
/// is a model's text, and the plan's check reads the file on the host. `testdata/fault_files.json` holds both to one list.
fn fault_file_ok(kind: &str, file: &serde_json::Value) -> bool {
    let (Some(file), Some(end)) = (file.as_str(), fault_file_end(kind)) else {
        return false;
    };
    let plain = |part: &str| !matches!(part, "" | "." | "..") && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    file.len() <= 200 && file.ends_with(end) && file.strip_prefix("crates/").is_some_and(|rest| rest.split('/').all(plain))
}

fn fault_file_end(kind: &str) -> Option<&'static str> {
    match kind {
        "rust" => Some(".rs"),
        "ftl" => Some(".ftl"),
        _ => None,
    }
}

/// The json the faults gate reads from a plan, found as `faults.py`'s `read_spec` finds it: after the first `## Faults`
/// anywhere in the text, up to the next `\n## `, the first fence of ```` ```json ```` (spaces, then a line end) up to a
/// closing fence at the start of a line. `None` when there is none.
fn gate_block(plan: &str) -> Option<&str> {
    const OPEN: &str = "```json";
    let rest = plan.split_once("## Faults")?.1;
    let section = rest.split("\n## ").next().unwrap_or(rest);
    let mut from = 0;
    while let Some(at) = section[from..].find(OPEN) {
        let after = from + at + OPEN.len();
        let spaces = section[after..].len() - section[after..].trim_start().len();
        // `\s*\n`: the whitespace run must hold a line end, and the block starts after the last one in the run.
        if let Some(last) = section[after..after + spaces].rfind('\n') {
            let start = after + last + 1;
            if let Some(end) = section[start..].find("\n```") {
                return Some(&section[start..start + end]);
            }
        }
        from = after;
    }
    None
}

/// The problems of the plan's faults as `faults.py`'s `read_spec` would find them, without running it, and whether they
/// hold a kind the proof cannot apply yet (`markup`, `css`, whatever their case or the spaces around them): what the gate
/// would refuse (no json block, not json, not an object, a kind it does not know, an entry that is not an object with exactly
/// its keys, nothing to fault). The gate's refusal ends the plan as an infrastructure failure, so the plan check says it first.
fn faults_problems(plan: &str) -> (bool, Vec<String>) {
    let Some(json) = gate_block(plan) else {
        return (false, vec!["## Faults has no json block the faults gate can read".to_string()]);
    };
    let kinds = match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(kinds)) => kinds,
        Ok(_) => return (false, vec!["## Faults is not a JSON object".to_string()]),
        Err(why) => return (false, vec![format!("## Faults is not JSON: line {} column {}", why.line(), why.column())]),
    };
    let (mut refused, mut problems) = (false, Vec::new());
    for (kind, entries) in &kinds {
        let Some((_, names)) = FAULT_KINDS.iter().find(|(k, _)| k == kind) else {
            let lower = kind.trim().to_lowercase();
            if lower == "markup" || lower == "css" {
                refused = true;
            } else {
                problems.push(format!("## Faults has a kind the faults gate does not know: \"{}\"", shown_name(kind)));
            }
            continue;
        };
        let Some(list) = entries.as_array() else {
            problems.push(format!("## Faults: {kind} must be a list"));
            continue;
        };
        for entry in list {
            let Some(entry) = entry.as_object() else {
                problems.push(format!("## Faults: an entry of {kind} is not an object"));
                continue;
            };
            if let Some(key) = entry.keys().find(|k| !["file", names].contains(&k.as_str())) {
                problems.push(format!("## Faults: {kind} has an entry with an unknown key \"{}\"", shown_name(key)));
            }
            match entry.get("file") {
                None => problems.push(format!("## Faults: an entry of {kind} has no file")),
                Some(file) if !fault_file_ok(kind, file) => problems.push(format!(
                    "## Faults: a file of {kind} must be a path under crates/ that ends in {}, not {}",
                    fault_file_end(kind).unwrap_or_default(),
                    shown_name(file.as_str().unwrap_or("something else than text"))
                )),
                Some(_) => {}
            }
            let listed =
                entry.get(*names).and_then(|v| v.as_array()).is_some_and(|l| !l.is_empty() && l.iter().all(|n| n.as_str().is_some_and(|n| !n.is_empty())));
            if !listed {
                problems.push(format!("## Faults: an entry of {kind} must list its {names}, not empty"));
            }
        }
    }
    let named = FAULT_KINDS.iter().any(|(kind, _)| kinds.get(*kind).and_then(|v| v.as_array()).is_some_and(|l| !l.is_empty()));
    if !named && !refused && problems.is_empty() {
        problems.push("## Faults names nothing to fault".to_string());
    }
    (refused, problems)
}

fn section_problems(flow: Flow, section: &Section, problems: &mut Vec<String>) {
    let name = section.heading;
    let body = &section.body;
    let listed = items(body);
    let mut need = |ok: bool, what: &str| {
        if !ok {
            problems.push(format!("## {name} {what}"));
        }
    };
    match name {
        "Change" | "Where" | "Strings" | "Translation" | "Out of scope" => {
            need(has_content(body), "is empty");
        }
        "Slice dependencies" => {
            let none = listed.first().is_some_and(|first| {
                let word: String =
                    first.trim_start_matches(|c: char| "*_`".contains(c) || c.is_whitespace()).chars().take_while(|c| c.is_alphabetic()).collect();
                word.eq_ignore_ascii_case("none")
            });
            if !none {
                need(!listed.is_empty(), "must say None or list its dependencies");
                need(
                    listed.iter().all(|i| ["ALLOWED", "EXCEPTIONS", "SLICES"].iter().any(|t| i.contains(t))),
                    "has a line that names none of ALLOWED, EXCEPTIONS, SLICES",
                );
            }
        }
        "Tests" => need(!listed.is_empty(), "must list at least one test"),
        "Facts" => {
            need(!listed.is_empty(), "must list at least one fact");
            need(listed.iter().all(|i| names_a_file(i)), "has a fact that names no file");
        }
        "Faults" => {
            let blocks = body.iter().filter(|line| line.trim_start().starts_with("```json")).count();
            need(blocks == 1, "must hold exactly one json block");
        }
        "Release" => {
            let text = body.join("\n");
            if flow == Flow::Tests {
                need(mentions(&text, "patch") && !mentions(&text, "minor") && !mentions(&text, "major"), "must say patch");
            } else {
                need(mentions(&text, "minor") || mentions(&text, "patch"), "must say minor or patch");
            }
        }
        _ => {}
    }
    if flow == Flow::Docs && name == "Where" {
        let text = body.join("\n");
        need(text.contains("website/docs/") && text.contains("website/i18n/fr-CA/"), "must give both the English and the fr-CA path");
    }
}

/// Whether a `## Tests` item names a browser test.
pub fn has_browser_test(plan: &str) -> bool {
    let (found, _) = sections(plan);
    found.iter().filter(|s| s.heading == "Tests").flat_map(|s| items(&s.body)).any(|item| is_browser_item(&item))
}

/// An item whose kind (its text before the first `:` or `,`) is `browser`, or
/// that names a spec under `tests/e2e/` or Playwright as a word.
fn is_browser_item(item: &str) -> bool {
    let kind = item.split([':', ',']).next().unwrap_or("");
    let kind = kind.trim_matches(|c: char| "*_`".contains(c) || c.is_whitespace());
    kind.eq_ignore_ascii_case("browser")
        || mentions(item, "tests/e2e/")
        || item.split(|c: char| !c.is_alphanumeric()).any(|word| word.eq_ignore_ascii_case("playwright"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "## Change\nOne thing.\n\n## Where\nsrc/a.rs\n\n## Slice dependencies\nNone\n\n## Tests\n- model: a.rs, a_test\n\n## Strings\nNone\n\n## Release\npatch, a fix\n\n## Out of scope\nNothing\n";
    const DOCS: &str = "## Change\nA page.\n\n## Where\n- website/docs/a.md and website/i18n/fr-CA/docusaurus-plugin-content-docs/current/a.md\n\n## Facts\n- It is so: src/a.rs\n\n## Translation\nNothing new\n\n## Out of scope\nNothing\n";
    const TESTS: &str = "## Change\nA test.\n\n## Where\ntests/a.rs\n\n## Tests\n- model: a.rs, a_test\n\n## Faults\n```json\n{ \"rust\": [{\"file\": \"crates/x/src/a.rs\", \"functions\": [\"f\"]}] }\n```\n\n## Release\npatch\n\n## Out of scope\nNothing\n";

    fn replace(plan: &str, from: &str, to: &str) -> String {
        assert!(plan.contains(from));
        plan.replacen(from, to, 1)
    }

    fn has(problems: &[String], word: &str) -> bool {
        problems.iter().any(|p| p.contains(word))
    }

    // parse_reply

    #[test]
    fn a_question_line_is_a_question() {
        assert_eq!(parse_reply("\n  QUESTION: Which page?\nmore"), Ok(Reply::Question("Which page?".to_string())));
    }

    #[test]
    fn a_question_later_in_the_text_is_not_a_question() {
        let text = "## Change\nQUESTION: x\n";
        assert_eq!(parse_reply(text), Ok(Reply::Plan(text.to_string())));
    }

    #[test]
    fn blank_text_is_an_error() {
        assert!(parse_reply(" \n\t\n").is_err());
        assert!(parse_reply("QUESTION:  ").is_err());
    }

    #[test]
    fn anything_else_is_a_plan() {
        assert_eq!(parse_reply("hello"), Ok(Reply::Plan("hello".to_string())));
    }

    // check_plan

    #[test]
    fn a_complete_code_plan_passes() {
        assert_eq!(check_plan(Flow::Code, CODE), Vec::<String>::new());
        assert_eq!(check_plan(Flow::Docs, DOCS), Vec::<String>::new());
        assert_eq!(check_plan(Flow::Tests, TESTS), Vec::<String>::new());
    }

    #[test]
    fn an_empty_plan_fails() {
        for flow in [Flow::Code, Flow::Docs, Flow::Tests] {
            assert!(!check_plan(flow, "").is_empty());
        }
    }

    #[test]
    fn a_missing_heading_is_named() {
        let plan = replace(CODE, "## Strings\nNone\n\n", "");
        let problems = check_plan(Flow::Code, &plan);
        assert_eq!(problems, vec!["## Strings is missing"]);
    }

    #[test]
    fn headings_out_of_order_fail() {
        let plan = replace(CODE, "## Where", "## Tmp");
        let plan = replace(&plan, "## Tests", "## Where");
        let plan = replace(&plan, "## Tmp", "## Tests");
        let problems = check_plan(Flow::Code, &plan);
        assert!(has(&problems, "out of order"));
    }

    #[test]
    fn a_duplicate_heading_fails() {
        let plan = format!("{CODE}\n## Where\nagain\n");
        assert!(has(&check_plan(Flow::Code, &plan), "## Where appears more than once"));
    }

    #[test]
    fn an_extra_heading_fails_and_is_cut_short() {
        let long = "x".repeat(500);
        let plan = replace(CODE, "## Tests", &format!("## {long}\nhi\n\n## Tests"));
        let problems = check_plan(Flow::Code, &plan);
        assert!(has(&problems, "unexpected heading"));
        assert!(problems.iter().all(|p| p.len() < 80));
    }

    #[test]
    fn a_heading_inside_a_code_fence_does_not_count() {
        let plan = replace(CODE, "## Strings\nNone\n\n", "```\n## Strings\n```\n\n");
        assert!(has(&check_plan(Flow::Code, &plan), "## Strings is missing"));
        // and a fenced extra heading is no extra heading
        let plan = replace(CODE, "None\n\n## Tests", "None\n```\n## Extra\n```\n\n## Tests");
        assert_eq!(check_plan(Flow::Code, &plan), Vec::<String>::new());
    }

    #[test]
    fn an_unclosed_fence_fails() {
        let plan = format!("{CODE}\n```\ntext\n");
        assert!(has(&check_plan(Flow::Code, &plan), "never closed"));
    }

    #[test]
    fn slice_dependencies_may_say_none() {
        assert!(check_plan(Flow::Code, CODE).is_empty());
        let plan = replace(CODE, "None\n\n## Tests", "none.\n\n## Tests");
        assert!(check_plan(Flow::Code, &plan).is_empty());
    }

    #[test]
    fn a_dependency_line_must_name_a_table() {
        let plan = replace(CODE, "None\n\n## Tests", "- street uses city::store\n\n## Tests");
        assert!(has(&check_plan(Flow::Code, &plan), "## Slice dependencies"));
        let plan = replace(CODE, "None\n\n## Tests", "- street uses city::store (ALLOWED): why\n\n## Tests");
        assert!(check_plan(Flow::Code, &plan).is_empty());
        let plan = replace(CODE, "None\n\n## Tests", "Some prose only.\n\n## Tests");
        assert!(has(&check_plan(Flow::Code, &plan), "## Slice dependencies"));
    }

    #[test]
    fn tests_must_list_at_least_one_test() {
        let plan = replace(CODE, "- model: a.rs, a_test\n", "");
        assert_eq!(check_plan(Flow::Code, &plan), vec!["## Tests must list at least one test"]);
        let plan = replace(CODE, "- model: a.rs, a_test", "1. model: a.rs");
        assert!(check_plan(Flow::Code, &plan).is_empty());
    }

    #[test]
    fn the_release_must_say_its_level() {
        let plan = replace(CODE, "patch, a fix", "big");
        assert!(has(&check_plan(Flow::Code, &plan), "## Release"));
        let plan = replace(TESTS, "## Release\npatch", "## Release\nminor");
        assert!(has(&check_plan(Flow::Tests, &plan), "## Release"));
    }

    #[test]
    fn a_docs_plan_needs_both_language_paths() {
        let plan = replace(DOCS, " and website/i18n/fr-CA/docusaurus-plugin-content-docs/current/a.md", "");
        assert!(has(&check_plan(Flow::Docs, &plan), "## Where"));
        let plan = replace(DOCS, "website/docs/a.md and ", "");
        assert!(has(&check_plan(Flow::Docs, &plan), "## Where"));
    }

    #[test]
    fn each_docs_fact_names_a_file() {
        let plan = replace(DOCS, "- It is so: src/a.rs", "- It is so: src/a.rs\n- It is also so");
        assert_eq!(check_plan(Flow::Docs, &plan), vec!["## Facts has a fact that names no file"]);
    }

    #[test]
    fn a_tests_plan_needs_a_faults_section_with_content() {
        let plan = replace(TESTS, "```json\n{ \"rust\": [{\"file\": \"crates/x/src/a.rs\", \"functions\": [\"f\"]}] }\n```\n", "");
        assert!(has(&check_plan(Flow::Tests, &plan), "## Faults"));
        let plan = replace(TESTS, "```json", "```text");
        assert!(has(&check_plan(Flow::Tests, &plan), "## Faults"));
    }

    #[test]
    fn a_truncated_plan_ending_mid_heading_fails() {
        let plan = replace(CODE, "## Out of scope\nNothing\n", "## Out of sc");
        assert!(!check_plan(Flow::Code, &plan).is_empty());
        let plan = replace(CODE, "## Out of scope\nNothing\n", "##");
        assert!(has(&check_plan(Flow::Code, &plan), "## Out of scope is missing"));
    }

    const REFUSAL: &str = "the tests flow cannot prove browser tests or markup and style faults yet: a person has to take this issue";

    fn tests_with_faults(json: &str) -> String {
        replace(TESTS, "{ \"rust\": [{\"file\": \"crates/x/src/a.rs\", \"functions\": [\"f\"]}] }", json)
    }

    #[test]
    fn a_tests_plan_with_a_markup_fault_is_refused() {
        let plan = tests_with_faults(r#"{ "markup": [{"file": "crates/x/src/a.rs", "functions": ["draw"]}] }"#);
        assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL]);
    }

    #[test]
    fn a_tests_plan_with_a_css_fault_is_refused() {
        let plan = tests_with_faults(r#"{ "css": [{"file": "a.css", "rule": ".a"}] }"#);
        assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL]);
    }

    #[test]
    fn a_tests_plan_with_a_playwright_spec_is_refused() {
        for item in ["- browser: tests/e2e/street.spec.ts, name", "- model: tests/e2e/street.spec.ts, name", "- Playwright: a spec"] {
            let plan = replace(TESTS, "- model: a.rs, a_test", item);
            assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL], "{item}");
        }
    }

    #[test]
    fn a_tests_plan_with_rust_and_ftl_faults_passes() {
        let plan =
            tests_with_faults(r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": ["f"]}], "ftl": [{"file": "crates/x/src/a.ftl", "messages": ["m"]}] }"#);
        assert_eq!(check_plan(Flow::Tests, &plan), Vec::<String>::new());
    }

    #[test]
    fn a_refused_kind_is_found_whatever_its_case_or_spacing() {
        for key in ["Markup", "CSS", " css ", "Css"] {
            let plan = tests_with_faults(&format!(r#"{{ "rust": [{{"file": "crates/x/src/a.rs", "functions": ["f"]}}], "{key}": [{{"file": "a"}}] }}"#));
            assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL], "{key}");
        }
    }

    #[test]
    fn a_refused_kind_among_valid_ones_still_refuses_once() {
        let plan = tests_with_faults(
            r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": ["f"]}], "ftl": [{"file": "crates/x/src/a.ftl", "messages": ["m"]}], "markup": [{"file": "b.rs"}], "css": [{"file": "a.css"}] }"#,
        );
        let plan = replace(&plan, "- model: a.rs, a_test", "- model: a.rs, a_test\n- browser: tests/e2e/a.spec.ts, x");
        assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL]);
    }

    #[test]
    fn a_kind_the_gate_does_not_know_is_a_problem_naming_it_whatever_its_list() {
        // faults.py `read_spec` raises on any kind but rust and ftl, an empty list included (`markup` and `css` too).
        for key in ["html", "js", "ts", "wasm", "toml", "sql", "something"] {
            for list in [r#"[{"file": "a", "functions": ["f"]}]"#, "[]"] {
                let plan = tests_with_faults(&format!(r#"{{ "rust": [{{"file": "crates/x/src/a.rs", "functions": ["f"]}}], "{key}": {list} }}"#));
                assert_eq!(check_plan(Flow::Tests, &plan), vec![format!("## Faults has a kind the faults gate does not know: \"{key}\"")], "{key}");
            }
        }
        // Kinds are case-sensitive for the gate.
        let plan = tests_with_faults(r#"{ "Rust": [{"file": "crates/x/src/a.rs", "functions": ["f"]}] }"#);
        assert!(has(&check_plan(Flow::Tests, &plan), "does not know"));
        // Empty markup and css lists are still the gate's refusal.
        let plan = tests_with_faults(r#"{ "rust": [], "markup": [], "css": [] }"#);
        assert_eq!(check_plan(Flow::Tests, &plan), vec![REFUSAL]);
    }

    #[test]
    fn an_unknown_kind_is_shown_bounded_and_without_control_or_backtick_characters() {
        let long = "x".repeat(500);
        let plan = tests_with_faults(&format!(r#"{{ "rust": [], "a`b\nc\u0007{long}": [] }}"#));
        let problems = check_plan(Flow::Tests, &plan);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].chars().count() < 120, "{}", problems[0]);
        assert!(!problems[0].contains('`') && !problems[0].chars().any(char::is_control), "{}", problems[0]);
    }

    #[test]
    fn a_mixed_plan_with_unknown_and_refused_kinds_reports_both_once() {
        let plan = tests_with_faults(
            r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": ["f"]}], "html": [{"file": "a"}], "css": [{"file": "a.css"}], "markup": [{"file": "b"}] }"#,
        );
        assert_eq!(check_plan(Flow::Tests, &plan), vec!["## Faults has a kind the faults gate does not know: \"html\"".to_string(), REFUSAL.to_string()]);
    }

    #[test]
    fn rust_and_ftl_entries_have_the_keys_the_gate_reads() {
        for json in [
            r#"{ "rust": [{"file": "crates/x/src/a.rs"}] }"#,
            r#"{ "rust": [{"functions": ["f"]}] }"#,
            r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": [""]}] }"#,
            r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": []}] }"#,
            r#"{ "rust": [{"file": "crates/x/src/a.rs", "functions": ["f"], "nth": 1}] }"#,
            r#"{ "ftl": [{"file": "crates/x/src/a.ftl", "functions": ["f"]}] }"#,
            r#"{ "rust": ["a.rs"] }"#,
            r#"{ "rust": {"file": "crates/x/src/a.rs"} }"#,
        ] {
            let problems = check_plan(Flow::Tests, &tests_with_faults(json));
            assert!(!problems.is_empty(), "{json}");
            assert!(problems.iter().all(|p| p.starts_with("## Faults")), "{json}: {problems:?}");
        }
    }

    #[test]
    fn a_fault_file_is_taken_and_refused_as_faults_py_does() {
        // The list test_faults.py holds `read_spec` to: the two rules cannot come apart unseen.
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../factory/cityloom/scripts/testdata/fault_files.json")).unwrap();
        let cases: serde_json::Value = serde_json::from_str(&text).unwrap();
        let problems = |case: &serde_json::Value| {
            let names = if case[0] == "rust" { "functions" } else { "messages" };
            let spec = serde_json::json!({ case[0].as_str().unwrap(): [{ "file": case[1], names: ["f"] }] });
            check_plan(Flow::Tests, &tests_with_faults(&spec.to_string()))
        };
        for case in cases["taken"].as_array().unwrap() {
            assert_eq!(problems(case), Vec::<String>::new(), "{case}");
        }
        assert!(cases["refused"].as_array().unwrap().len() > 30);
        for case in cases["refused"].as_array().unwrap() {
            let found = problems(case);
            assert_eq!(found.len(), 1, "{case}: {found:?}");
            assert!(found[0].contains("a path under crates/"), "{case}: {found:?}");
        }
    }

    #[test]
    fn a_refused_fault_file_is_shown_bounded_and_plain() {
        let file = format!("../`@someone`\u{202e}{}", "x".repeat(500));
        let found = check_plan(Flow::Tests, &tests_with_faults(&serde_json::json!({ "ftl": [{ "file": file, "messages": ["*"] }] }).to_string()));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].chars().count() < 160 && !found[0].contains(['`', '@', '\u{202e}']), "{found:?}");
    }

    #[test]
    fn an_empty_faults_section_is_still_the_old_problem_only() {
        let plan = replace(TESTS, "```json\n{ \"rust\": [{\"file\": \"crates/x/src/a.rs\", \"functions\": [\"f\"]}] }\n```\n", "");
        let problems = check_plan(Flow::Tests, &plan);
        assert!(has(&problems, "## Faults") && !problems.iter().any(|p| p == REFUSAL), "{problems:?}");
    }

    #[test]
    fn other_flows_are_not_refused_for_markup_css_or_browser_tests() {
        let code = replace(CODE, "- model: a.rs, a_test", "- browser: tests/e2e/a.spec.ts, x\n- model: a.rs, a_test\n- Playwright: markup css");
        assert_eq!(check_plan(Flow::Code, &code), Vec::<String>::new());
        // The docs flow has no tests or faults sections to read, but its own text may say anything about them.
        let docs = replace(DOCS, "A page.", "A page about markup, css and Playwright tests/e2e/.");
        assert_eq!(check_plan(Flow::Docs, &docs), Vec::<String>::new());
    }

    #[test]
    fn a_spec_that_names_nothing_to_fault_is_a_problem() {
        for json in ["{}", r#"{ "rust": [] }"#, r#"{ "rust": [], "ftl": [] }"#] {
            let problems = check_plan(Flow::Tests, &tests_with_faults(json));
            assert_eq!(problems, vec!["## Faults names nothing to fault"], "{json}");
        }
    }

    #[test]
    fn json_the_gate_cannot_read_is_a_problem() {
        for json in ["{ \"rust\": ", "[1, 2]", "\"rust\"", "nope"] {
            let problems = check_plan(Flow::Tests, &tests_with_faults(json));
            assert_eq!(problems.len(), 1, "{json}: {problems:?}");
            assert!(problems[0].starts_with("## Faults is not JSON") || problems[0] == "## Faults is not a JSON object", "{json}: {problems:?}");
        }
    }

    #[test]
    fn the_block_is_read_as_the_gate_reads_it() {
        // The gate takes the first `## Faults` anywhere (here in the Change), then the first ```json fence after it.
        let early = replace(TESTS, "A test.", "A test. See ## Faults below:\n```json\n{\"html\": [{}]}\n```");
        // That earlier block ends the "section" at the next "\n## ", which is `## Where`: the gate sees the html block.
        let problems = check_plan(Flow::Tests, &early);
        assert!(has(&problems, "does not know"), "{problems:?}");
        // An earlier mention with no fence before the next heading: the gate finds no block at all.
        let none = replace(TESTS, "A test.", "A test, see ## Faults below.");
        assert!(has(&check_plan(Flow::Tests, &none), "no json block"), "{:?}", check_plan(Flow::Tests, &none));
        // An indented fence is a fence for the gate (its regex has no anchor), and a closing fence it needs is at column 0.
        let indented = replace(TESTS, "```json\n", "  ```json\n");
        assert_eq!(check_plan(Flow::Tests, &indented), Vec::<String>::new());
        let indented_close = replace(TESTS, "\n```\n\n## Release", "\n  ```\n\n## Release");
        assert!(has(&check_plan(Flow::Tests, &indented_close), "no json block") || has(&check_plan(Flow::Tests, &indented_close), "Faults"));
        // The opening fence may be followed by spaces before the line end.
        let spaced = replace(TESTS, "```json\n", "```json  \n");
        assert_eq!(check_plan(Flow::Tests, &spaced), Vec::<String>::new());
    }

    #[test]
    fn a_shown_name_has_only_plain_characters() {
        for (key, shown) in [("[x](http://a.co)", "_x__http___a.co_"), ("@name", "_name"), ("a\u{202e}b", "a_b"), ("ok_name-1.2", "ok_name-1.2")] {
            let plan = tests_with_faults(&format!(r#"{{ "rust": [{{"file": "crates/x/src/a.rs", "functions": ["f"]}}], "{key}": [] }}"#));
            assert_eq!(check_plan(Flow::Tests, &plan), vec![format!("## Faults has a kind the faults gate does not know: \"{shown}\"")], "{key}");
        }
    }

    // has_browser_test

    fn tests_with(item: &str) -> String {
        replace(CODE, "- model: a.rs, a_test", item)
    }

    #[test]
    fn a_browser_test_in_tests_is_found() {
        for item in [
            "- browser: tests/street.spec.ts, name (ui)",
            "- Browser, tests/street.spec.ts, name (ui)",
            "- **browser**: x",
            "- model: a\n- model: tests/e2e/a.spec.ts (ui)",
            "- model: a\n- model: run under Playwright (ui)",
            "browser: a plain line",
        ] {
            assert!(has_browser_test(&tests_with(item)), "{item}");
        }
    }

    #[test]
    fn a_native_test_naming_browser_things_is_not_a_browser_test() {
        for item in ["- model: a.rs, uses browser_ports", "- component: view/tests.rs, BrowserPage renders", "- view-model: a.rs, Playwrights is not the tool"]
        {
            assert!(!has_browser_test(&tests_with(item)), "{item}");
        }
    }

    #[test]
    fn browser_words_in_another_section_do_not_count() {
        let plan = replace(CODE, "One thing.", "A browser Playwright tests/e2e/ change.");
        assert!(!has_browser_test(&plan));
        assert!(!has_browser_test(CODE));
    }

    // fences, line ends and heading shapes

    #[test]
    fn tilde_and_indented_fences_hide_headings() {
        for fence in ["~~~", "  ```", "   ~~~"] {
            let plan = replace(CODE, "## Strings\nNone\n\n", &format!("{fence}\n## Strings\n{}\n\n", fence.trim_start()));
            assert!(has(&check_plan(Flow::Code, &plan), "## Strings is missing"), "{fence}");
        }
    }

    #[test]
    fn crlf_input_passes() {
        let plan = CODE.replace('\n', "\r\n");
        assert_eq!(check_plan(Flow::Code, &plan), Vec::<String>::new());
        let plan = TESTS.replace('\n', "\r\n");
        assert_eq!(check_plan(Flow::Tests, &plan), Vec::<String>::new());
    }

    #[test]
    fn a_heading_with_trailing_spaces_counts() {
        let plan = replace(CODE, "## Where\n", "## Where   \n");
        assert_eq!(check_plan(Flow::Code, &plan), Vec::<String>::new());
    }

    #[test]
    fn a_deeper_heading_is_not_a_section() {
        let plan = replace(CODE, "## Where", "### Where");
        assert!(has(&check_plan(Flow::Code, &plan), "## Where is missing"));
    }

    #[test]
    fn a_longer_heading_is_not_the_required_one() {
        let plan = replace(CODE, "## Change\n", "## Changes\n");
        let problems = check_plan(Flow::Code, &plan);
        assert!(has(&problems, "## Change is missing"));
        assert!(has(&problems, "unexpected heading ## Changes"));
        let plan = replace(CODE, "## Change\n", "## Chang\n");
        assert!(has(&check_plan(Flow::Code, &plan), "## Change is missing"));
    }

    #[test]
    fn two_json_blocks_in_faults_fail() {
        let plan = replace(TESTS, "```\n\n## Release", "```\n```json\n{}\n```\n\n## Release");
        assert!(has(&check_plan(Flow::Tests, &plan), "## Faults"));
    }

    #[test]
    fn a_tests_release_must_say_patch_only() {
        for level in ["minor", "major", "minor, not patch"] {
            let plan = replace(TESTS, "## Release\npatch", &format!("## Release\n{level}"));
            assert!(has(&check_plan(Flow::Tests, &plan), "## Release"), "{level}");
        }
        assert!(check_plan(Flow::Tests, TESTS).is_empty());
    }

    // items

    #[test]
    fn a_plain_line_or_a_plus_bullet_is_a_test() {
        for item in ["+ model: a.rs, a_test", "model: a.rs, a_test", "2. model: a.rs"] {
            assert!(check_plan(Flow::Code, &tests_with(item)).is_empty(), "{item}");
        }
    }

    #[test]
    fn none_in_any_form_passes_but_nonetheless_does_not() {
        for none in ["None", "- None", "**None**", "None.", "none", "* None, as nothing is new"] {
            let plan = replace(CODE, "None\n\n## Tests", &format!("{none}\n\n## Tests"));
            assert!(check_plan(Flow::Code, &plan).is_empty(), "{none}");
        }
        for not in ["Nonetheless a dependency.", "Nonexistent", ""] {
            let plan = replace(CODE, "None\n\n## Tests", &format!("{not}\n\n## Tests"));
            assert!(has(&check_plan(Flow::Code, &plan), "## Slice dependencies"), "{not}");
        }
    }

    // names_a_file

    #[test]
    fn what_looks_like_a_file_counts() {
        for text in [
            "see `Cargo.toml`.",
            "(see a.rs).",
            "in src/a/b.rs",
            "in src/a/b.rs, then",
            "web/app.css;",
            "docs/page.mdx.",
            "x.ftl",
            "tests/e2e/a.spec.ts",
            "src/a.rs:42",
            "src/a.rs::Foo",
            "src/a.rs#L10",
            "Cargo.toml:3",
            "src/a.rs's",
            "Cargo.lock",
            "notes.txt",
            "x.mjs",
        ] {
            assert!(names_a_file(text), "{text}");
        }
    }

    #[test]
    fn what_only_looks_like_a_file_does_not_count() {
        for text in [
            "e.g. a thing",
            "e.g.:",
            "0.37:foo.rs",
            "i.e. so",
            "version 0.37 now",
            "use and/or here",
            "see https://example.com/page.html",
            "no file here.",
            "v1.2",
            "src/a/",
            "docs/1.2",
            "https://x.y/a.rs",
            "https://x.y/a.rs:42",
        ] {
            assert!(!names_a_file(text), "{text}");
        }
    }

    #[test]
    fn change_section_is_none_for_an_open_fence_none_or_two() {
        assert_eq!(change_section("## Change\nx\n\n## Where\ny\n").as_deref(), Some("x\n"));
        assert_eq!(change_section("## Change\nx\n```\nopen\n"), None);
        assert_eq!(change_section("## Where\ny\n"), None);
        assert_eq!(change_section("## Change\nx\n## Change\ny\n"), None);
    }

    #[test]
    fn a_code_plan_may_name_the_manifests_it_changes() {
        let plan = |extra: &str| {
            format!(
                "## Change\n- a\n## Where\n- `src/a.rs`\n## Slice dependencies\nNone\n{extra}## Tests\n- `a_test` in `src/a.rs`\n## Strings\nNone\n## Release\npatch\n## Out of scope\nNothing\n"
            )
        };
        let without = check_plan(Flow::Code, &plan(""));
        assert_eq!(check_plan(Flow::Code, &plan("## Dependencies\n- `crates/x/Cargo.toml`: serde\n")), without);
        let twice = check_plan(Flow::Code, &plan("## Dependencies\n- a\n## Dependencies\n- b\n"));
        assert!(twice.iter().any(|p| p.contains("more than once")), "{twice:?}");
        assert!(!check_plan(Flow::Docs, "## Dependencies\n- a\n").iter().all(|p| !p.contains("unexpected heading ## Dependencies")));
    }
}
