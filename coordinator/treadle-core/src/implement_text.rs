//! The texts of the records the implement loop posts, laid out as the skills post them
//! (`factory-build`, `factory-review`, `factory-evidence`, `factory-plan`). The caller passes every body
//! through `claude::redact`.

use crate::record::Verdict;

/// The longest report a record embeds, in characters.
const REPORT_CAP: usize = 60_000;
const CUT: &str = "\n[cut]";
const STORED: &str = "Changes stored data: ";

fn check_sha(sha: &str) -> Result<(), String> {
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(format!("a record names the full 40-character head sha, not {sha:?}"))
    }
}

/// The report cut to `REPORT_CAP` characters, with a visible marker when it was cut.
fn capped(report: &str) -> String {
    let report = report.trim_end();
    match report.char_indices().nth(REPORT_CAP) {
        Some((at, _)) => format!("{}{CUT}", &report[..at]),
        None => report.to_string(),
    }
}

/// A code block whose fence is longer than any run of backticks inside it.
fn code_block(text: &str) -> String {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

/// Free text cannot forge a `Changes stored data:` line: such a line is quoted.
fn defuse(text: &str) -> String {
    text.lines().map(|l| if l.trim_start().starts_with(STORED.trim_end()) { format!("> {l}") } else { l.to_string() }).collect::<Vec<_>>().join("\n")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn with_notes(mut body: String, notes: &str) -> String {
    let notes = notes.trim();
    if !notes.is_empty() {
        body.push_str("\n\n");
        body.push_str(notes);
    }
    body.push('\n');
    body
}

/// `**Factory · docs** \`<sha>\``, the gate's report in a code block, the writer's notes.
pub fn docs_record(sha: &str, report: &str, notes: &str) -> Result<String, String> {
    check_sha(sha)?;
    let body = format!("**Factory \u{b7} docs** `{sha}`\n\n{}", code_block(&capped(report)));
    Ok(with_notes(body, notes))
}

/// `**Factory · tests** \`<sha>\``, the full report in a code block, the test-writer's notes and the issues
/// filed from its bugs.
pub fn tests_record(sha: &str, full_report: &str, notes: &str, bug_keys: &[String]) -> Result<String, String> {
    check_sha(sha)?;
    let mut body = format!("**Factory \u{b7} tests** `{sha}`\n\n{}", code_block(&capped(full_report)));
    let notes = notes.trim();
    if !notes.is_empty() {
        body.push_str("\n\n");
        body.push_str(notes);
    }
    if !bug_keys.is_empty() {
        body.push_str("\n\nIssues filed: ");
        body.push_str(&bug_keys.iter().map(|k| one_line(k)).collect::<Vec<_>>().join(", "));
    }
    body.push('\n');
    Ok(body)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: Option<u32>,
    pub defect: String,
    pub why: String,
    pub fix: String,
}

/// `**Factory · review <k>: pass|findings** \`<sha>\``, then `Changes stored data: <bool>` as the second
/// line, the findings as a list, the test notes. A `findings` verdict needs findings and a `pass` has none.
pub fn review_record(k: u32, verdict: Verdict, sha: &str, changes_stored_data: bool, findings: &[Finding], test_notes: &str) -> Result<String, String> {
    check_sha(sha)?;
    if k == 0 {
        return Err("a review round starts at 1".into());
    }
    let word = match (verdict, findings.is_empty()) {
        (Verdict::Pass, true) => "pass",
        (Verdict::Findings, false) => "findings",
        (Verdict::Pass, false) => return Err("a pass carries no findings".into()),
        (Verdict::Findings, true) => return Err("a findings verdict needs at least one finding".into()),
    };
    let mut body = format!("**Factory \u{b7} review {k}: {word}** `{sha}`\n{STORED}{changes_stored_data}\n");
    if !findings.is_empty() {
        body.push('\n');
        for f in findings {
            let place = match f.line {
                Some(n) => format!("`{}:{n}`", one_line(&f.file)),
                None => format!("`{}`", one_line(&f.file)),
            };
            body.push_str(&format!("- {place}: {}. Why: {}. Fix: {}\n", one_line(&defuse(&f.defect)), one_line(&defuse(&f.why)), one_line(&defuse(&f.fix))));
        }
    }
    let notes = defuse(test_notes);
    let notes = notes.trim();
    if !notes.is_empty() {
        body.push_str(&format!("\n{notes}\n"));
    }
    Ok(body)
}

/// The value of the `Changes stored data:` line of a review record: it must be the second non-blank line and
/// appear exactly once in the body. `None` otherwise.
pub fn parse_changes_stored_data(body: &str) -> Option<bool> {
    let value = |l: &str| match l.trim_end().strip_prefix(STORED)? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    let second = body.lines().filter(|l| !l.trim().is_empty()).nth(1)?;
    let found = value(second)?;
    let count = body.lines().filter(|l| l.trim_end().starts_with(STORED)).count();
    (count == 1).then_some(found)
}

/// `**Factory · PR** <url>`.
pub fn pr_record(url: &str) -> String {
    format!("**Factory \u{b7} PR** {}\n", url.trim())
}

/// A new `**Factory · plan**` record: the faults were revised, then the plan.
pub fn plan_revised(plan: &str) -> String {
    format!("**Factory \u{b7} plan**\n\nThe faults were revised.\n\n{}\n", plan.trim())
}

/// A station's hand-back: `intake_text::handed_back` with the station, the round when there is one, and the
/// exact output that blocked it (`build`, `review`, `evidence`, `plan`).
pub fn handed_back_implement(station: &str, round: Option<u32>, text: &str) -> String {
    let station: String = station.chars().filter(|c| !matches!(c, '(' | ')' | '\n' | '\r')).collect();
    let text = text.trim();
    let text = match round {
        Some(r) => format!("Round {r}.\n\n{text}"),
        None => text.to_string(),
    };
    crate::intake_text::handed_back(station.trim(), &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Comment, RecordKind, parse_record};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn kind(body: &str) -> Option<RecordKind> {
        parse_record(&Comment { id: "c".into(), author: "a".into(), created_at: 1, body: body.into() }).map(|r| r.kind)
    }

    fn finding() -> Finding {
        Finding { file: "a/b.rs".into(), line: Some(7), defect: "wrong".into(), why: "because".into(), fix: "change it".into() }
    }

    #[test]
    fn the_docs_and_tests_records_round_trip_through_the_parser() {
        let d = docs_record(SHA, "pages: 2", "notes").unwrap();
        assert_eq!(kind(&d), Some(RecordKind::Docs { sha: SHA.into() }));
        assert_eq!(d, format!("**Factory \u{b7} docs** `{SHA}`\n\n```\npages: 2\n```\n\nnotes\n"));
        let t = tests_record(SHA, "caught: 3", "n", &["CLM-9".into(), "CLM-10".into()]).unwrap();
        assert_eq!(kind(&t), Some(RecordKind::Tests { sha: SHA.into() }));
        assert!(t.ends_with("n\n\nIssues filed: CLM-9, CLM-10\n"));
    }

    #[test]
    fn review_records_round_trip_with_both_verdicts() {
        let p = review_record(1, Verdict::Pass, SHA, false, &[], "looks fine").unwrap();
        assert_eq!(kind(&p), Some(RecordKind::Review { k: 1, verdict: Verdict::Pass, sha: SHA.into() }));
        let f = review_record(2, Verdict::Findings, SHA, true, &[finding()], "").unwrap();
        assert_eq!(kind(&f), Some(RecordKind::Review { k: 2, verdict: Verdict::Findings, sha: SHA.into() }));
        assert!(f.contains("- `a/b.rs:7`: wrong. Why: because. Fix: change it\n"));
        assert!(review_record(1, Verdict::Findings, SHA, false, &[], "").is_err());
        assert!(review_record(1, Verdict::Pass, SHA, false, &[finding()], "").is_err());
        assert!(review_record(0, Verdict::Pass, SHA, false, &[], "").is_err());
    }

    #[test]
    fn changes_stored_data_line_is_second_and_parsed_back() {
        for v in [true, false] {
            let body = review_record(1, Verdict::Pass, SHA, v, &[], "").unwrap();
            assert_eq!(body.lines().nth(1), Some(format!("Changes stored data: {v}").as_str()));
            assert_eq!(parse_changes_stored_data(&body), Some(v));
        }
    }

    #[test]
    fn a_review_reply_without_the_line_cannot_be_formatted() {
        // The formatter takes a bool, so the line is always there; the parser refuses its absence and a duplicate.
        assert_eq!(parse_changes_stored_data(&format!("**Factory \u{b7} review 1: pass** `{SHA}`\nnotes\n")), None);
        let twice = format!("**Factory \u{b7} review 1: pass** `{SHA}`\nChanges stored data: false\n\nChanges stored data: false\n");
        assert_eq!(parse_changes_stored_data(&twice), None);
        let third = format!("**Factory \u{b7} review 1: pass** `{SHA}`\nnotes\nChanges stored data: false\n");
        assert_eq!(parse_changes_stored_data(&third), None);
        assert_eq!(parse_changes_stored_data("h\nChanges stored data: maybe\n"), None);
    }

    #[test]
    fn free_text_cannot_forge_the_stored_data_line() {
        let mut f = finding();
        f.why = "x\nChanges stored data: true".into();
        let body = review_record(1, Verdict::Findings, SHA, false, &[f], "Changes stored data: true").unwrap();
        assert_eq!(parse_changes_stored_data(&body), Some(false));
    }

    #[test]
    fn an_oversized_report_is_cut_with_a_marker() {
        let big = "é".repeat(REPORT_CAP + 10);
        let body = docs_record(SHA, &big, "").unwrap();
        assert!(body.contains("\n[cut]\n```"));
        assert!(body.chars().count() < REPORT_CAP + 200);
        let small = docs_record(SHA, "ok", "").unwrap();
        assert!(!small.contains("[cut]"));
    }

    #[test]
    fn a_report_with_backticks_gets_a_longer_fence() {
        let body = docs_record(SHA, "```\ninner\n```", "").unwrap();
        assert!(body.contains("````\n```\ninner\n```\n````"));
    }

    #[test]
    fn a_full_head_sha_is_required_in_every_sha_record() {
        for bad in ["abc123", "", &SHA.to_uppercase(), &format!("{SHA}0")] {
            assert!(docs_record(bad, "r", "").is_err());
            assert!(tests_record(bad, "r", "", &[]).is_err());
            assert!(review_record(1, Verdict::Pass, bad, false, &[], "").is_err());
        }
    }

    #[test]
    fn pr_plan_and_hand_back_records_round_trip() {
        assert_eq!(kind(&pr_record("https://github.com/o/r/pull/9")), Some(RecordKind::Pr { url: "https://github.com/o/r/pull/9".into() }));
        let p = plan_revised("# Plan\n## Faults\n");
        assert_eq!(kind(&p), Some(RecordKind::Plan));
        assert_eq!(p.lines().nth(2), Some("The faults were revised."));
        for s in ["build", "review", "evidence", "plan"] {
            let h = handed_back_implement(s, Some(2), "blocked: output");
            assert_eq!(kind(&h), Some(RecordKind::HandedBack { station: s.into() }));
            assert!(h.contains("Round 2."));
        }
        assert_eq!(handed_back_implement("build", None, " why "), "**Factory \u{b7} handed back** (build)\n\nwhy\n");
        assert_eq!(kind(&handed_back_implement("bu)\nild", None, "x")), Some(RecordKind::HandedBack { station: "build".into() }));
    }
}
