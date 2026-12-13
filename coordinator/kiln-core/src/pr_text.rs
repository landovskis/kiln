//! The pull request's title and body, laid out as `factory-evidence` step 4 says, and the links to the evidence.
//! Free text from a station never starts a line the readers of a body treat as structure: a `Release:` line (CI and
//! `batch.py level` read it), the `### Product owner` block, the attribution line. Such a line is quoted.
//! The caller passes the body through `claude::redact`.

use crate::record::Flow;

mod owner;
pub use owner::{owner_block, with_owner_block};

const ATTRIBUTION: &str = "🤖 Generated with [Claude Code](https://claude.com/claude-code)";
const OWNER_HEADING: &str = "### Product owner";
const RELEASE_PREFIX: &str = "Release:";
const LEVELS: [&str; 4] = ["none", "patch", "minor", "major"];

/// The release level a new PR asks for. A body being edited may also hold `major` on its own line: it is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    None,
    Patch,
    Minor,
}

impl Release {
    /// The level of a new PR: docs `none`, tests `patch`; the code flow's is the plan's, not decided here.
    pub fn for_new(flow: Flow) -> Option<Release> {
        match flow {
            Flow::Docs => Some(Release::None),
            Flow::Tests => Some(Release::Patch),
            Flow::Code => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Release::None => "none",
            Release::Patch => "patch",
            Release::Minor => "minor",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    Low,
    Ordinary,
    High,
}

impl RiskLevel {
    fn as_str(self) -> &'static str {
        match self {
            RiskLevel::Low => "low",
            RiskLevel::Ordinary => "ordinary",
            RiskLevel::High => "high",
        }
    }
}

/// One piece of the Proof section. A `url` that is not a plain https link is left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofItem {
    /// A step's capture that is an image.
    Image {
        step: Option<u32>,
        caption: String,
        url: String,
    },
    /// A step's capture that is text, shown in a code block and linked to its file.
    Text {
        step: Option<u32>,
        caption: String,
        text: String,
        url: String,
    },
    /// A gate's report (red, green, docs, tests), shown in a code block and linked to its file.
    Report {
        caption: String,
        text: String,
        url: String,
    },
    /// Tests flow: a row of the table of each new test and one fault it caught.
    TestFault { test: String, fault: String },
    /// Tests flow: a fault no new test caught; listed under Unknowns.
    Uncaught { fault: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrInput {
    /// `CLM-<n>`.
    pub key: String,
    pub issue_title: String,
    pub flow: Flow,
    pub what_it_does: String,
    /// One line per line of the plan's Change.
    pub behaviours: Vec<String>,
    pub proof: Vec<ProofItem>,
    pub risk_surface: String,
    pub risk_level: RiskLevel,
    /// What was not checked and why, and the reviewer's testNotes.
    pub unknowns: Vec<String>,
    pub out_of_scope: String,
    pub release: Release,
    /// The PR's number when it has one (an edit); a PR being opened has none.
    pub pr_number_hint: Option<u32>,
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text whose lines cannot pass for the body's structure.
fn defuse(text: &str) -> String {
    text.replace('\r', "")
        .lines()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with(RELEASE_PREFIX)
                || t.starts_with(OWNER_HEADING)
                || t.starts_with("🤖 Generated with")
            {
                format!("> {l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A code block whose fence is longer than any run of backticks inside it.
fn code_block(text: &str) -> String {
    let text = defuse(text);
    let text = text.trim_end();
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

/// A one-line piece safe inside a markdown table cell.
fn cell(text: &str) -> String {
    one_line(text).replace('|', "\\|").replace('`', "'")
}

fn ok_url(url: &str) -> Option<&str> {
    let url = url.trim();
    let rest = url.strip_prefix("https://")?;
    let plain = !rest.is_empty()
        && rest.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'`' | b'"')
        });
    plain.then_some(url)
}

fn link(url: &str) -> String {
    match ok_url(url) {
        Some(u) => format!("[Full file]({u})"),
        None => "(no link to the file)".to_string(),
    }
}

fn alt(text: &str) -> String {
    one_line(text).replace(['[', ']'], "")
}

/// `Step N: <caption>` for a step's capture, the caption alone for any other.
fn label(step: Option<u32>, caption: &str) -> String {
    match step {
        Some(n) => format!("Step {n}: {}", one_line(caption)),
        None => one_line(caption),
    }
}

fn proof_section(items: &[ProofItem]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut rows: Vec<String> = Vec::new();
    for item in items {
        match item {
            ProofItem::Image { step, caption, url } => {
                let image = match ok_url(url) {
                    Some(u) => format!("![{}]({u})", alt(caption)),
                    None => "(no link to the image)".to_string(),
                };
                blocks.push(format!("**{}**\n\n{image}", label(*step, caption)));
            }
            ProofItem::Text {
                step,
                caption,
                text,
                url,
            } => {
                blocks.push(format!(
                    "**{}**\n\n{}\n\n{}",
                    label(*step, caption),
                    code_block(text),
                    link(url)
                ));
            }
            ProofItem::Report { caption, text, url } => {
                blocks.push(format!(
                    "**{}**\n\n{}\n\n{}",
                    one_line(caption),
                    code_block(text),
                    link(url)
                ));
            }
            ProofItem::TestFault { test, fault } => {
                rows.push(format!("| {} | {} |", cell(test), cell(fault)))
            }
            ProofItem::Uncaught { .. } => {}
        }
    }
    if !rows.is_empty() {
        let table = format!(
            "| Test | A fault it caught |\n| --- | --- |\n{}",
            rows.join("\n")
        );
        blocks.insert(0, table);
    }
    if blocks.is_empty() {
        return "No evidence was captured.".to_string();
    }
    blocks.join("\n\n")
}

fn unknowns_section(input: &PrInput) -> String {
    let mut lines: Vec<String> = input
        .unknowns
        .iter()
        .map(|u| one_line(u))
        .filter(|u| !u.is_empty())
        .map(|u| format!("- {u}"))
        .collect();
    for item in &input.proof {
        if let ProofItem::Uncaught { fault } = item {
            lines.push(format!(
                "- No new test caught this fault: {}",
                one_line(fault)
            ));
        }
    }
    if lines.is_empty() {
        "no unknowns identified within the checks performed".to_string()
    } else {
        lines.join("\n")
    }
}

fn rollback_when(flow: Flow) -> &'static str {
    match flow {
        Flow::Code => {
            "a regression of the changed behaviour, or of a page near it, seen on the live site."
        }
        Flow::Docs => {
            "a page of the site that is broken, wrong or missing its other language, seen on the live site."
        }
        Flow::Tests => {
            "never for the live site, since tests change no product behaviour; only when the tests break the build on `main`."
        }
    }
}

fn reviewers(flow: Flow) -> &'static str {
    match flow {
        Flow::Code => {
            "- Intent and code: a person who approves, or, for a feature `factory-accept` finds eligible, the product owner agent, whose acceptance takes the place of that approval (its `### Product owner` block, when there is one). Built by the software factory: test-writer, implement, reviewer and evidence-check agents; the red and green gates passed."
        }
        Flow::Docs => {
            "- Intent and code: a person who approves, or, for a feature `factory-accept` finds eligible, the product owner agent, whose acceptance takes the place of that approval (its `### Product owner` block, when there is one). Built by the software factory: writer, reviewer and evidence-check agents; the docs gate passed."
        }
        Flow::Tests => {
            "- Intent and code: a person who approves, or, for a feature `factory-accept` finds eligible, the product owner agent, whose acceptance takes the place of that approval (its `### Product owner` block, when there is one). Built by the software factory: test-writer, reviewer and evidence-check agents; the tests gate passed, each new test catching a fault."
        }
    }
}

/// `<what it does> (CLM-<n>)`, with no version. A trailing ` (<key>)` already on `what` is not doubled.
pub fn pr_title(_flow: Flow, what: &str, key: &str) -> String {
    let key = one_line(key);
    let what = one_line(what);
    let suffix = format!(" ({key})");
    let what = what
        .strip_suffix(&suffix)
        .map(str::trim_end)
        .unwrap_or(&what);
    format!("{what} ({key})")
}

fn render(input: &PrInput, release: &str, owner_block: Option<&str>) -> String {
    let key = one_line(&input.key);
    let behaviours: Vec<String> = input
        .behaviours
        .iter()
        .map(|b| one_line(b))
        .filter(|b| !b.is_empty())
        .map(|b| format!("- {b}"))
        .collect();
    let behaviour = if behaviours.is_empty() {
        format!("- {}", one_line(&input.what_it_does))
    } else {
        behaviours.join("\n")
    };
    let out_of_scope = defuse(input.out_of_scope.trim());
    let out_of_scope = if out_of_scope.is_empty() {
        "Nothing the plan names.".to_string()
    } else {
        out_of_scope
    };
    let merge = match input.pr_number_hint {
        Some(n) => format!("Merge #{n} ({key})"),
        None => format!("Merge #<PR number> ({key})"),
    };
    let mut reviewers_section = reviewers(input.flow).to_string();
    if let Some(block) = owner_block {
        reviewers_section.push_str("\n\n");
        reviewers_section.push_str(block);
    }
    format!(
        "Part of {key}: {title}\n\n{release}\n\n## Behavior\n{behaviour}\n\n## Proof\n{proof}\n\n## Risk\n- Surface: {surface}\n- Level: {level}\n\n## Unknowns\n{unknowns}\n\n## Rollback plan\n- How to roll back: `git revert -m 1 <the PR's merge commit>`, the commit `{merge}` of the batch that merges it.\n- When to roll back: {when}\n\n## Out of scope for this PR\n{out_of_scope}\n\n## Reviewers\n{reviewers_section}\n\n{ATTRIBUTION}\n",
        title = one_line(&input.issue_title),
        proof = proof_section(&input.proof),
        surface = one_line(&input.risk_surface),
        level = input.risk_level.as_str(),
        unknowns = unknowns_section(input),
        when = rollback_when(input.flow),
    )
}

/// The body of a PR being opened.
pub fn pr_body(input: &PrInput) -> String {
    render(input, &format!("Release: {}", input.release.as_str()), None)
}

/// The `Release:` line of `body`: `Ok(None)` without one, `Err` for two or one that names no level.
fn release_line(body: &str) -> Result<Option<String>, String> {
    let lines: Vec<&str> = body
        .split('\n')
        .filter(|l| l.trim_start().starts_with(RELEASE_PREFIX))
        .collect();
    match lines.as_slice() {
        [] => Ok(None),
        [one] => {
            let level = one
                .strip_prefix(RELEASE_PREFIX)
                .and_then(|r| r.strip_prefix(' '))
                .map(|r| r.trim_end_matches([' ', '\t', '\r', '\x0c', '\x0b']));
            match level {
                Some(l) if LEVELS.contains(&l) => Ok(Some(format!("{RELEASE_PREFIX} {l}"))),
                _ => Err(format!("the body's Release line names no level: {one:?}")),
            }
        }
        many => Err(format!(
            "the body has {} Release: lines; there must be one",
            many.len()
        )),
    }
}

/// Where the `### Product owner` block of an LF-only body lies, as a byte range from its heading to its end.
/// `Ok(None)` when no line is such a heading. `Err` when one is but the block cannot be told surely: the heading is
/// not under `## Reviewers`, or the attribution line is in or after the block in a way that leaves its end to a
/// guess. The block ends at the next `## ` heading, else at the end of the body; the attribution line that closes
/// a body is not part of it.
fn owner_span(body: &str) -> Result<Option<(usize, usize)>, String> {
    let mut offset = 0;
    let mut reviewers = None;
    let mut start = None;
    let mut end = None;
    let mut attributions: Vec<usize> = Vec::new();
    for line in body.split_inclusive('\n') {
        let text = line.trim_end();
        if start.is_none() {
            if text == "## Reviewers" {
                reviewers.get_or_insert(offset);
            } else if text.trim_start().starts_with(OWNER_HEADING) {
                if reviewers.is_none() {
                    return Err("a `### Product owner` heading is not under `## Reviewers`".into());
                }
                start = Some(offset);
            }
        } else if end.is_none() && offset > start.unwrap_or(0) {
            if text.starts_with("## ") {
                end = Some(offset);
            } else if text == ATTRIBUTION {
                attributions.push(offset);
            }
        }
        offset += line.len();
    }
    let Some(start) = start else { return Ok(None) };
    let end = end.unwrap_or(body.len());
    let attributions: Vec<usize> = attributions.into_iter().filter(|a| *a < end).collect();
    let end = match attributions.as_slice() {
        [] => end,
        [at] if body[*at + ATTRIBUTION.len()..end].trim().is_empty() => *at,
        _ => return Err("the attribution line is in the `### Product owner` block or not the last thing after it; its end is ambiguous".into()),
    };
    Ok(Some((start, end)))
}

/// The number of the PR a body's rollback line names, when it has one.
fn old_pr_number(body: &str) -> Option<u32> {
    let rest = body.split("the commit `Merge #").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The body of an open PR written again for the new head: its Proof is the new one, its `Release:` line and its
/// `### Product owner` block are kept as they are (carriage returns are dropped first, so the block comes out with
/// line feeds). Refused, never guessed: a body with no way to tell its owner block, with other than one `Release:`
/// line outside that block, or a block quoting a `Release:` line of another level (`batch.py` reads the whole
/// body, and refuses two levels), and an edit with no PR number in the new input or the old body.
pub fn edit_body(old: &str, new: &PrInput) -> Result<String, String> {
    let old = old.replace("\r\n", "\n");
    let span = owner_span(&old)?;
    let (outside, block) = match span {
        Some((start, end)) => (
            format!("{}{}", &old[..start], &old[end..]),
            Some(old[start..end].trim_end_matches('\n')),
        ),
        None => (old.clone(), None),
    };
    let release = release_line(&outside)?
        .unwrap_or_else(|| format!("{RELEASE_PREFIX} {}", new.release.as_str()));
    if let Some(block) = block
        && let Some(other) = block
            .lines()
            .find(|l| l.trim_start().starts_with(RELEASE_PREFIX) && l.trim_end() != release)
    {
        return Err(format!(
            "the Product owner block has a Release line, {other:?}, other than the body's: {release:?}"
        ));
    }
    let number = new
        .pr_number_hint
        .or_else(|| old_pr_number(&old))
        .ok_or("neither the new input nor the old body has the PR number")?;
    let mut new = new.clone();
    new.pr_number_hint = Some(number);
    Ok(render(&new, &release, block))
}

fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'_' | b'-' | b'~')
            || (keep_slash && b == b'/')
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_path(text: &str) -> String {
    text.split('/')
        .map(|s| {
            if s == ".." || s == "." {
                s.replace('.', "%2E")
            } else {
                encode(s, false)
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// `https://github.com/<repo>/raw/<branch>/clm-<n>/<head>/<file>`; every part is percent-encoded, so a name cannot
/// break out of the link or climb out of the folder.
pub fn evidence_url(repo: &str, branch: &str, key: &str, head: &str, file: &str) -> String {
    format!(
        "https://github.com/{}/raw/{}/{}/{}/{}",
        encode_path(repo),
        encode_path(branch),
        encode(&key.to_lowercase(), false),
        encode(head, false),
        encode_path(file)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(flow: Flow) -> PrInput {
        PrInput {
            key: "CLM-12".into(),
            issue_title: "Document the share links".into(),
            flow,
            what_it_does: "Documents the share links".into(),
            behaviours: vec![
                "A page explains share links.".into(),
                "It exists in fr-CA too.".into(),
            ],
            proof: vec![ProofItem::Report {
                caption: "Docs gate".into(),
                text: "pages: 2\nsite built".into(),
                url: "https://github.com/o/r/raw/ev/clm-12/abc/docs.txt".into(),
            }],
            risk_surface: "website/docs only".into(),
            risk_level: RiskLevel::Low,
            unknowns: vec![],
            out_of_scope: "The share page itself.".into(),
            release: Release::None,
            pr_number_hint: None,
        }
    }

    const REVIEWERS_HEAD: &str = "- Intent and code: a person who approves, or, for a feature `factory-accept` finds eligible, the product owner agent, whose acceptance takes the place of that approval (its `### Product owner` block, when there is one). Built by the software factory: ";

    #[test]
    fn a_docs_pr_body_is_laid_out_as_the_skill_says() {
        let want = format!(
            "Part of CLM-12: Document the share links\n\nRelease: none\n\n## Behavior\n- A page explains share links.\n- It exists in fr-CA too.\n\n## Proof\n**Docs gate**\n\n```\npages: 2\nsite built\n```\n\n[Full file](https://github.com/o/r/raw/ev/clm-12/abc/docs.txt)\n\n## Risk\n- Surface: website/docs only\n- Level: low\n\n## Unknowns\nno unknowns identified within the checks performed\n\n## Rollback plan\n- How to roll back: `git revert -m 1 <the PR's merge commit>`, the commit `Merge #<PR number> (CLM-12)` of the batch that merges it.\n- When to roll back: a page of the site that is broken, wrong or missing its other language, seen on the live site.\n\n## Out of scope for this PR\nThe share page itself.\n\n## Reviewers\n{REVIEWERS_HEAD}writer, reviewer and evidence-check agents; the docs gate passed.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n"
        );
        assert_eq!(pr_body(&input(Flow::Docs)), want);
    }

    #[test]
    fn a_tests_pr_body_is_laid_out_as_the_skill_says() {
        let mut i = input(Flow::Tests);
        i.release = Release::Patch;
        i.pr_number_hint = Some(77);
        i.proof = vec![
            ProofItem::TestFault {
                test: "a_t".into(),
                fault: "flip the sign".into(),
            },
            ProofItem::Text {
                step: Some(1),
                caption: "a_t at the head".into(),
                text: "test a_t ... ok".into(),
                url: "https://github.com/o/r/raw/ev/clm-12/abc/a_t.txt".into(),
            },
        ];
        let want = format!(
            "Part of CLM-12: Document the share links\n\nRelease: patch\n\n## Behavior\n- A page explains share links.\n- It exists in fr-CA too.\n\n## Proof\n| Test | A fault it caught |\n| --- | --- |\n| a_t | flip the sign |\n\n**Step 1: a_t at the head**\n\n```\ntest a_t ... ok\n```\n\n[Full file](https://github.com/o/r/raw/ev/clm-12/abc/a_t.txt)\n\n## Risk\n- Surface: website/docs only\n- Level: low\n\n## Unknowns\nno unknowns identified within the checks performed\n\n## Rollback plan\n- How to roll back: `git revert -m 1 <the PR's merge commit>`, the commit `Merge #77 (CLM-12)` of the batch that merges it.\n- When to roll back: never for the live site, since tests change no product behaviour; only when the tests break the build on `main`.\n\n## Out of scope for this PR\nThe share page itself.\n\n## Reviewers\n{REVIEWERS_HEAD}test-writer, reviewer and evidence-check agents; the tests gate passed, each new test catching a fault.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n"
        );
        assert_eq!(pr_body(&i), want);
    }

    #[test]
    fn a_code_pr_names_red_and_green_gates() {
        let body = pr_body(&input(Flow::Code));
        assert!(body.contains("test-writer, implement, reviewer and evidence-check agents; the red and green gates passed."));
    }

    #[test]
    fn title_has_no_version() {
        assert_eq!(
            pr_title(Flow::Code, "Adds a lane picker", "CLM-9"),
            "Adds a lane picker (CLM-9)"
        );
        assert_eq!(
            pr_title(Flow::Docs, "  Documents\nshares (CLM-9)", "CLM-9"),
            "Documents shares (CLM-9)"
        );
        assert!(!pr_title(Flow::Tests, "Checks lanes", "CLM-9").contains("0."));
    }

    #[test]
    fn unknowns_sentence_when_none() {
        assert!(
            pr_body(&input(Flow::Docs))
                .contains("## Unknowns\nno unknowns identified within the checks performed\n")
        );
        let mut i = input(Flow::Docs);
        i.unknowns = vec!["fr-CA\nnot proofread".into()];
        let body = pr_body(&i);
        assert!(body.contains("## Unknowns\n- fr-CA not proofread\n"));
        assert!(!body.contains("no unknowns identified"));
    }

    #[test]
    fn a_tests_pr_lists_test_to_fault_caught_and_uncaught_faults() {
        let mut i = input(Flow::Tests);
        i.proof = vec![
            ProofItem::TestFault {
                test: "a_t".into(),
                fault: "flip | sign".into(),
            },
            ProofItem::TestFault {
                test: "b_t".into(),
                fault: "drop the call".into(),
            },
            ProofItem::Uncaught {
                fault: "swap the order".into(),
            },
        ];
        let body = pr_body(&i);
        assert!(body.contains("| Test | A fault it caught |\n| --- | --- |\n| a_t | flip \\| sign |\n| b_t | drop the call |\n"));
        assert!(body.contains("## Unknowns\n- No new test caught this fault: swap the order\n"));
        assert!(!body.contains("no unknowns identified"));
    }

    const OWNER: &str = "### Product owner\nAccepted `abc`.\n\n<details>\n<summary>Verdict</summary>\n\n```\nkept\n```\n\n</details>\n  trailing spaces  ";

    fn old_body_with_owner(release: &str) -> String {
        let mut i = input(Flow::Code);
        i.proof = vec![ProofItem::Report {
            caption: "Old".into(),
            text: "old head".into(),
            url: "https://x.test/old".into(),
        }];
        let base = pr_body(&i).replacen("Release: none", release, 1);
        base.replacen("\n\n🤖", &format!("\n\n{OWNER}\n\n🤖"), 1)
    }

    #[test]
    fn edit_keeps_the_product_owner_block_byte_for_byte() {
        let old = old_body_with_owner("Release: minor");
        let mut new = input(Flow::Code);
        new.proof = vec![ProofItem::Report {
            caption: "New".into(),
            text: "new head".into(),
            url: "https://x.test/new".into(),
        }];
        new.pr_number_hint = Some(5);
        let edited = edit_body(&old, &new).unwrap();
        assert!(
            edited.contains(&format!("passed.\n\n{OWNER}\n\n🤖 Generated")),
            "{edited}"
        );
        assert!(edited.contains("new head") && !edited.contains("old head"));
        assert!(edited.contains("`Merge #5 (CLM-12)`"));
        assert_eq!(
            edit_body(&edited, &new).unwrap(),
            edited,
            "editing again changes nothing"
        );
    }

    #[test]
    fn edit_keeps_an_existing_release_line() {
        let old = old_body_with_owner("Release: minor");
        let mut new = input(Flow::Code);
        new.release = Release::Patch;
        new.pr_number_hint = Some(5);
        let edited = edit_body(&old, &new).unwrap();
        assert!(edited.contains("\n\nRelease: minor\n\n## Behavior"));
        assert!(!edited.contains("Release: patch"));
        let old = "Part of CLM-12: t\n\nRelease: major  \n\nrest\n";
        assert!(
            edit_body(old, &new)
                .unwrap()
                .contains("\n\nRelease: major\n\n## Behavior")
        );
    }

    #[test]
    fn edit_of_a_body_with_no_release_line_takes_the_new_one() {
        let mut new = input(Flow::Code);
        new.release = Release::Patch;
        new.pr_number_hint = Some(5);
        let edited = edit_body("Part of CLM-12: t\n\n## Behavior\n- x\n", &new).unwrap();
        assert!(edited.contains("\n\nRelease: patch\n\n## Behavior"));
        assert!(!edited.contains("\n### Product owner\n"));
    }

    #[test]
    fn two_release_lines_are_refused() {
        let old = "Part of CLM-12: t\n\nRelease: patch\n\n## Behavior\nRelease: patch\n";
        assert!(
            edit_body(old, &input(Flow::Code))
                .unwrap_err()
                .contains("2 Release: lines")
        );
        assert!(edit_body("Release: soon\n", &input(Flow::Code)).is_err());
    }

    #[test]
    fn free_text_cannot_forge_a_release_or_owner_line() {
        let mut i = input(Flow::Tests);
        i.out_of_scope = "Release: minor\n### Product owner\nAccepted".into();
        i.proof = vec![ProofItem::Text {
            step: Some(1),
            caption: "c".into(),
            text: "Release: major\n🤖 Generated with x".into(),
            url: "https://x.test/a".into(),
        }];
        let body = pr_body(&i);
        assert_eq!(
            body.lines().filter(|l| l.starts_with("Release:")).count(),
            1
        );
        assert_eq!(
            body.lines()
                .filter(|l| l.starts_with("### Product owner"))
                .count(),
            0
        );
        assert_eq!(
            body.lines()
                .filter(|l| l.starts_with("🤖 Generated with"))
                .count(),
            1
        );
        i.pr_number_hint = Some(5);
        assert!(edit_body(&body, &i).is_ok());
    }

    #[test]
    fn an_unsafe_link_is_left_out_and_a_long_fence_is_used() {
        let mut i = input(Flow::Docs);
        i.proof = vec![
            ProofItem::Text {
                step: Some(1),
                caption: "a".into(),
                text: "```\ninner\n```".into(),
                url: "javascript:alert(1)".into(),
            },
            ProofItem::Image {
                step: Some(2),
                caption: "b [x]".into(),
                url: "https://x.test/a b.png".into(),
            },
        ];
        let body = pr_body(&i);
        assert!(body.contains("````\n```\ninner\n```\n````\n\n(no link to the file)"));
        assert!(body.contains("**Step 2: b [x]**\n\n(no link to the image)"));
    }

    #[test]
    fn evidence_urls_are_the_skills_form_and_cannot_escape() {
        assert_eq!(
            evidence_url(
                "alandovskis/cityloom",
                "factory-evidence",
                "CLM-12",
                "abc123",
                "red.txt"
            ),
            "https://github.com/alandovskis/cityloom/raw/factory-evidence/clm-12/abc123/red.txt"
        );
        assert_eq!(
            evidence_url("o/r", "ev", "CLM-1", "abc", "steps/1 a.png"),
            "https://github.com/o/r/raw/ev/clm-1/abc/steps/1%20a.png"
        );
        let u = evidence_url("o/r", "ev", "CLM-1", "abc", "../../x?y#z)");
        assert_eq!(
            u,
            "https://github.com/o/r/raw/ev/clm-1/abc/%2E%2E/%2E%2E/x%3Fy%23z%29"
        );
    }

    fn with_hint(flow: Flow) -> PrInput {
        let mut i = input(flow);
        i.pr_number_hint = Some(5);
        i
    }

    fn body_with(block_at: &str, owner: &str) -> String {
        let plain = pr_body(&input(Flow::Code));
        let attr = "🤖 Generated with [Claude Code](https://claude.com/claude-code)\n";
        let head = plain.strip_suffix(attr).unwrap().to_string();
        match block_at {
            "before" => format!("{head}{owner}\n\n{attr}"),
            "after" => format!("{head}{attr}\n{owner}\n"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_crlf_body_keeps_its_owner_block() {
        let old = old_body_with_owner("Release: minor").replace('\n', "\r\n");
        let edited = edit_body(&old, &with_hint(Flow::Code)).unwrap();
        assert!(
            edited.contains("### Product owner\nAccepted `abc`."),
            "{edited}"
        );
        assert!(edited.contains("  trailing spaces  \n\n🤖"));
    }

    #[test]
    fn an_owner_block_that_cannot_be_found_is_an_error() {
        let old = "Part of CLM-12: t\n\nRelease: none\n\n### Product owner\nAccepted\n\n## Reviewers\n- x\n";
        assert!(
            edit_body(old, &with_hint(Flow::Code))
                .unwrap_err()
                .contains("Product owner")
        );
    }

    #[test]
    fn an_attribution_line_inside_the_block_is_ambiguous() {
        let owner = "### Product owner\nAccepted\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\nmore verdict";
        let old = body_with("before", owner);
        assert!(
            edit_body(&old, &with_hint(Flow::Code))
                .unwrap_err()
                .contains("attribution")
        );
    }

    #[test]
    fn a_block_after_the_attribution_is_kept_whole() {
        let old = body_with("after", OWNER);
        let edited = edit_body(&old, &with_hint(Flow::Code)).unwrap();
        assert!(
            edited.contains(&format!("passed.\n\n{OWNER}\n\n🤖 Generated")),
            "{edited}"
        );
        assert_eq!(edited.matches("🤖 Generated").count(), 1);
    }

    #[test]
    fn a_block_followed_by_another_heading_ends_there() {
        let old = body_with("before", OWNER).replace("\n\n🤖", "\n\n## Notes\nsomething\n\n🤖");
        let edited = edit_body(&old, &with_hint(Flow::Code)).unwrap();
        assert!(
            edited.contains(&format!("passed.\n\n{OWNER}\n\n🤖 Generated")),
            "{edited}"
        );
        assert!(!edited.contains("## Notes"));
    }

    #[test]
    fn a_release_line_quoted_in_the_owner_block_is_not_a_second_line() {
        let owner = "### Product owner\nAccepted. It asked for:\nRelease: none\n";
        let old = body_with("before", owner);
        let edited = edit_body(&old, &with_hint(Flow::Code)).unwrap();
        assert!(edited.contains("\n\nRelease: none\n\n## Behavior"));
        assert!(edited.contains("Accepted. It asked for:\nRelease: none"));
    }

    #[test]
    fn a_release_line_in_the_owner_block_with_another_level_is_refused() {
        let old = body_with("before", "### Product owner\nRelease: patch\n");
        assert!(
            edit_body(&old, &with_hint(Flow::Code))
                .unwrap_err()
                .contains("Release")
        );
    }

    #[test]
    fn a_proof_item_without_a_step_has_no_step_label() {
        let mut i = input(Flow::Docs);
        i.proof = vec![
            ProofItem::Image {
                step: None,
                caption: "en page".into(),
                url: "https://x.test/a.png".into(),
            },
            ProofItem::Text {
                step: None,
                caption: "out".into(),
                text: "ok".into(),
                url: "https://x.test/o.txt".into(),
            },
            ProofItem::Image {
                step: Some(3),
                caption: "s".into(),
                url: "https://x.test/s.png".into(),
            },
        ];
        let body = pr_body(&i);
        assert!(body.contains("**en page**\n\n![en page](https://x.test/a.png)"));
        assert!(body.contains("**out**\n\n```\nok\n```"));
        assert!(body.contains("**Step 3: s**"));
        assert!(!body.contains("Step 0"));
    }

    #[test]
    fn an_edit_keeps_the_pr_number_it_already_has() {
        let mut first = input(Flow::Docs);
        first.pr_number_hint = Some(77);
        let old = pr_body(&first);
        let edited = edit_body(&old, &input(Flow::Docs)).unwrap();
        assert!(edited.contains("`Merge #77 (CLM-12)`"));
        let mut other = input(Flow::Docs);
        other.pr_number_hint = Some(78);
        assert!(
            edit_body(&old, &other)
                .unwrap()
                .contains("`Merge #78 (CLM-12)`")
        );
    }

    #[test]
    fn an_edit_with_no_pr_number_anywhere_is_an_error() {
        let old = pr_body(&input(Flow::Docs));
        assert!(
            edit_body(&old, &input(Flow::Docs))
                .unwrap_err()
                .contains("PR number")
        );
    }

    #[test]
    fn a_new_prs_release_level_depends_on_the_flow() {
        assert_eq!(Release::for_new(Flow::Docs), Some(Release::None));
        assert_eq!(Release::for_new(Flow::Tests), Some(Release::Patch));
        assert_eq!(Release::for_new(Flow::Code), None);
    }
}
