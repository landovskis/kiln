//! The texts of the records the implement loop posts, laid out as the skills post them
//! (`factory-build`, `factory-review`, `factory-evidence`, `factory-plan`). The caller passes every body
//! through `claude::redact`.

use crate::record::Verdict;

/// The longest report a record embeds, in characters.
const REPORT_CAP: usize = 60_000;
const CUT: &str = "\n[cut]";
const STORED: &str = "Changes stored data: ";
const FIXES: &str = "Fixes rejection: ";
const FOR_REJECTION: &str = "For rejection: ";

fn check_sha(sha: &str) -> Result<(), String> {
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(format!(
            "a record names the full 40-character head sha, not {sha:?}"
        ))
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

/// Free text cannot forge a `Changes stored data:`, `Fixes rejection:` or `For rejection:` line (such a line is quoted) and cannot ping anyone (an
/// `@` is followed by a zero-width space, so no mention forms): a station's notes are a model's words about the branch's text.
fn defuse(text: &str) -> String {
    let forged = |l: &str| {
        [STORED, FIXES, FOR_REJECTION]
            .iter()
            .any(|p| l.trim_start().starts_with(p.trim_end()))
    };
    text.lines()
        .map(|l| {
            if forged(l) {
                format!("> {l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace('@', "@\u{200b}")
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
    let body = format!(
        "**Factory \u{b7} docs** `{sha}`\n\n{}",
        code_block(&capped(report))
    );
    Ok(with_notes(body, notes))
}

/// `**Factory · tests** \`<sha>\``, the full report in a code block, the test-writer's notes and the issues
/// filed from its bugs.
pub fn tests_record(
    sha: &str,
    full_report: &str,
    notes: &str,
    bug_keys: &[String],
) -> Result<String, String> {
    check_sha(sha)?;
    let mut body = format!(
        "**Factory \u{b7} tests** `{sha}`\n\n{}",
        code_block(&capped(full_report))
    );
    let notes = notes.trim();
    if !notes.is_empty() {
        body.push_str("\n\n");
        body.push_str(notes);
    }
    if !bug_keys.is_empty() {
        body.push_str("\n\nIssues filed: ");
        body.push_str(
            &bug_keys
                .iter()
                .map(|k| one_line(k))
                .collect::<Vec<_>>()
                .join(", "),
        );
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
pub fn review_record(
    k: u32,
    verdict: Verdict,
    sha: &str,
    changes_stored_data: bool,
    findings: &[Finding],
    test_notes: &str,
) -> Result<String, String> {
    check_sha(sha)?;
    if k == 0 {
        return Err("a review round starts at 1".into());
    }
    let word = match (verdict, findings.is_empty()) {
        (Verdict::Pass, true) => "pass",
        (Verdict::Findings, false) => "findings",
        (Verdict::Pass, false) => return Err("a pass carries no findings".into()),
        (Verdict::Findings, true) => {
            return Err("a findings verdict needs at least one finding".into());
        }
    };
    let mut body =
        format!("**Factory \u{b7} review {k}: {word}** `{sha}`\n{STORED}{changes_stored_data}\n");
    if !findings.is_empty() {
        body.push('\n');
        for f in findings {
            let place = match f.line {
                Some(n) => format!("`{}:{n}`", one_line(&f.file)),
                None => format!("`{}`", one_line(&f.file)),
            };
            body.push_str(&format!(
                "- {place}: {}. Why: {}. Fix: {}\n",
                one_line(&defuse(&f.defect)),
                one_line(&defuse(&f.why)),
                one_line(&defuse(&f.fix))
            ));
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
    let count = body
        .lines()
        .filter(|l| l.trim_end().starts_with(STORED))
        .count();
    (count == 1).then_some(found)
}

/// `**Factory · red** \`<sha>\``, the red gate's report in a code block, the test-writer's notes.
pub fn red_record(sha: &str, report: &str, notes: &str) -> Result<String, String> {
    check_sha(sha)?;
    let body = format!(
        "**Factory \u{b7} red** `{sha}`\n\n{}",
        code_block(&capped(report))
    );
    Ok(with_notes(body, &defuse(notes)))
}

/// A `red` record of a rejection round (`factory-build` **A rejection round**): `For rejection: <k>` directly under the header,
/// then as `red_record`. It is the line that says the tests are the round's, so a later pass does not write them again.
pub fn red_record_for_rejection(
    sha: &str,
    k: u32,
    report: &str,
    notes: &str,
) -> Result<String, String> {
    check_sha(sha)?;
    if k == 0 {
        return Err("a rejection round starts at 1".into());
    }
    let body = format!(
        "**Factory \u{b7} red** `{sha}`\n{FOR_REJECTION}{k}\n\n{}",
        code_block(&capped(report))
    );
    Ok(with_notes(body, &defuse(notes)))
}

/// The rejection a `red` record says its tests are for: the `For rejection: <k>` line directly under its header (the first other
/// non-blank line ends the lines there), and none otherwise.
pub fn red_for_rejection(body: &str) -> Option<u32> {
    let line = body
        .lines()
        .skip(1)
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let k = line.strip_prefix(FOR_REJECTION)?;
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse().ok().filter(|k| *k > 0)
}

/// `**Factory · green** \`<sha>\``, directly under it one `Fixes rejection: <k>` line per rejection fixed,
/// then the note on the red commit's sha (after a rebase) when there is one, the gate's report in a code block
/// and the implementer's notes. The notes cannot forge a `Fixes rejection:` line.
pub fn green_record(
    sha: &str,
    fixes_rejection: &[u32],
    report: &str,
    notes: &str,
    red_sha_note: Option<&str>,
) -> Result<String, String> {
    check_sha(sha)?;
    let mut body = format!("**Factory \u{b7} green** `{sha}`\n");
    for k in fixes_rejection {
        body.push_str(&format!("{FIXES}{k}\n"));
    }
    body.push('\n');
    if let Some(note) = red_sha_note
        .map(|n| one_line(&defuse(n)))
        .filter(|n| !n.is_empty())
    {
        body.push_str(&format!("{note}\n\n"));
    }
    body.push_str(&code_block(&capped(report)));
    Ok(with_notes(body, &defuse(notes)))
}

/// `**Factory · judging** \`<sha>\``: a judgment is about to be dispatched.
pub fn judging_record(sha: &str) -> Result<String, String> {
    check_sha(sha)?;
    Ok(format!("**Factory \u{b7} judging** `{sha}`\n"))
}

/// `**Factory · judging void** \`<sha>\``, then a line saying what happened.
pub fn judging_void_record(sha: &str, what: &str) -> Result<String, String> {
    check_sha(sha)?;
    Ok(format!(
        "**Factory \u{b7} judging void** `{sha}`\n\n{}\n",
        one_line(what)
    ))
}

/// `Screenshots:` with a link a line, each with its criterion's number; nothing when there are none.
fn screenshots_block(screenshots: &[(u32, String)]) -> String {
    if screenshots.is_empty() {
        return String::new();
    }
    let lines: String = screenshots
        .iter()
        .map(|(n, url)| format!("- {n}: {}\n", one_line(url)))
        .collect();
    format!("\nScreenshots:\n{lines}")
}

fn verdict_block(verdict_json: &str) -> String {
    format!("\nVerdict:\n{}\n", code_block(verdict_json.trim_end()))
}

/// `**Factory · accepted** \`<sha>\``, the screenshots, the verdict (from `verdict_for_record`).
pub fn accepted_record(
    sha: &str,
    screenshots: &[(u32, String)],
    verdict_json: &str,
) -> Result<String, String> {
    check_sha(sha)?;
    Ok(format!(
        "**Factory \u{b7} accepted** `{sha}`\n{}{}",
        screenshots_block(screenshots),
        verdict_block(verdict_json)
    ))
}

/// `**Factory · rejected <k>** \`<sha>\``, the screenshots, the verdict.
pub fn rejected_record(
    k: u32,
    sha: &str,
    screenshots: &[(u32, String)],
    verdict_json: &str,
) -> Result<String, String> {
    check_sha(sha)?;
    if k == 0 {
        return Err("a rejection round starts at 1".into());
    }
    Ok(format!(
        "**Factory \u{b7} rejected {k}** `{sha}`\n{}{}",
        screenshots_block(screenshots),
        verdict_block(verdict_json)
    ))
}

/// `**Factory · deferred** \`<sha>\``, `Reason: <why>`, and the screenshots and verdict of a verdict that passed
/// the gate in this run.
pub fn deferred_record(
    sha: &str,
    reason: &str,
    screenshots: &[(u32, String)],
    verdict_json: Option<&str>,
) -> Result<String, String> {
    check_sha(sha)?;
    let mut body = format!(
        "**Factory \u{b7} deferred** `{sha}`\nReason: {}\n{}",
        one_line(reason),
        screenshots_block(screenshots)
    );
    if let Some(v) = verdict_json {
        body.push_str(&verdict_block(v));
    }
    Ok(body)
}

/// The verdict as a record embeds it: its `ideas` left out (they go in the report only), every other key kept
/// in order, pretty-printed with two spaces and no escaped non-ASCII, as `factory-accept` step 9's one-liner does.
pub fn verdict_for_record(raw_json: &str) -> Result<String, String> {
    let mut value: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|e| format!("the verdict is not JSON: {e}"))?;
    let object = value
        .as_object_mut()
        .ok_or("the verdict is not a JSON object")?;
    object.shift_remove("ideas");
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

/// `**Factory · PR** <url>`.
pub fn pr_record(url: &str) -> String {
    format!("**Factory \u{b7} PR** {}\n", url.trim())
}

/// A new `**Factory · plan**` record: the faults were revised, then the plan.
pub fn plan_revised(plan: &str) -> String {
    format!(
        "**Factory \u{b7} plan**\n\nThe faults were revised.\n\n{}\n",
        plan.trim()
    )
}

/// A station's hand-back: `intake_text::handed_back` with the station, the round when there is one, and the
/// exact output that blocked it (`build`, `review`, `evidence`, `plan`).
pub fn handed_back_implement(station: &str, round: Option<u32>, text: &str) -> String {
    let station: String = station
        .chars()
        .filter(|c| !matches!(c, '(' | ')' | '\n' | '\r'))
        .collect();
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
        parse_record(&Comment {
            id: "c".into(),
            author: "a".into(),
            created_at: 1,
            body: body.into(),
        })
        .map(|r| r.kind)
    }

    fn finding() -> Finding {
        Finding {
            file: "a/b.rs".into(),
            line: Some(7),
            defect: "wrong".into(),
            why: "because".into(),
            fix: "change it".into(),
        }
    }

    #[test]
    fn the_docs_and_tests_records_round_trip_through_the_parser() {
        let d = docs_record(SHA, "pages: 2", "notes").unwrap();
        assert_eq!(kind(&d), Some(RecordKind::Docs { sha: SHA.into() }));
        assert_eq!(
            d,
            format!("**Factory \u{b7} docs** `{SHA}`\n\n```\npages: 2\n```\n\nnotes\n")
        );
        let t = tests_record(SHA, "caught: 3", "n", &["CLM-9".into(), "CLM-10".into()]).unwrap();
        assert_eq!(kind(&t), Some(RecordKind::Tests { sha: SHA.into() }));
        assert!(t.ends_with("n\n\nIssues filed: CLM-9, CLM-10\n"));
    }

    #[test]
    fn review_records_round_trip_with_both_verdicts() {
        let p = review_record(1, Verdict::Pass, SHA, false, &[], "looks fine").unwrap();
        assert_eq!(
            kind(&p),
            Some(RecordKind::Review {
                k: 1,
                verdict: Verdict::Pass,
                sha: SHA.into()
            })
        );
        let f = review_record(2, Verdict::Findings, SHA, true, &[finding()], "").unwrap();
        assert_eq!(
            kind(&f),
            Some(RecordKind::Review {
                k: 2,
                verdict: Verdict::Findings,
                sha: SHA.into()
            })
        );
        assert!(f.contains("- `a/b.rs:7`: wrong. Why: because. Fix: change it\n"));
        assert!(review_record(1, Verdict::Findings, SHA, false, &[], "").is_err());
        assert!(review_record(1, Verdict::Pass, SHA, false, &[finding()], "").is_err());
        assert!(review_record(0, Verdict::Pass, SHA, false, &[], "").is_err());
    }

    #[test]
    fn changes_stored_data_line_is_second_and_parsed_back() {
        for v in [true, false] {
            let body = review_record(1, Verdict::Pass, SHA, v, &[], "").unwrap();
            assert_eq!(
                body.lines().nth(1),
                Some(format!("Changes stored data: {v}").as_str())
            );
            assert_eq!(parse_changes_stored_data(&body), Some(v));
        }
    }

    #[test]
    fn a_review_reply_without_the_line_cannot_be_formatted() {
        // The formatter takes a bool, so the line is always there; the parser refuses its absence and a duplicate.
        assert_eq!(
            parse_changes_stored_data(&format!(
                "**Factory \u{b7} review 1: pass** `{SHA}`\nnotes\n"
            )),
            None
        );
        let twice = format!(
            "**Factory \u{b7} review 1: pass** `{SHA}`\nChanges stored data: false\n\nChanges stored data: false\n"
        );
        assert_eq!(parse_changes_stored_data(&twice), None);
        let third = format!(
            "**Factory \u{b7} review 1: pass** `{SHA}`\nnotes\nChanges stored data: false\n"
        );
        assert_eq!(parse_changes_stored_data(&third), None);
        assert_eq!(
            parse_changes_stored_data("h\nChanges stored data: maybe\n"),
            None
        );
    }

    #[test]
    fn free_text_cannot_forge_the_stored_data_line() {
        let mut f = finding();
        f.why = "x\nChanges stored data: true".into();
        let body = review_record(
            1,
            Verdict::Findings,
            SHA,
            false,
            &[f],
            "Changes stored data: true",
        )
        .unwrap();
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
        assert_eq!(
            kind(&pr_record("https://github.com/o/r/pull/9")),
            Some(RecordKind::Pr {
                url: "https://github.com/o/r/pull/9".into()
            })
        );
        let p = plan_revised("# Plan\n## Faults\n");
        assert_eq!(kind(&p), Some(RecordKind::Plan));
        assert_eq!(p.lines().nth(2), Some("The faults were revised."));
        for s in ["build", "review", "evidence", "plan"] {
            let h = handed_back_implement(s, Some(2), "blocked: output");
            assert_eq!(kind(&h), Some(RecordKind::HandedBack { station: s.into() }));
            assert!(h.contains("Round 2."));
        }
        assert_eq!(
            handed_back_implement("build", None, " why "),
            "**Factory \u{b7} handed back** (build)\n\nwhy\n"
        );
        assert_eq!(
            kind(&handed_back_implement("bu)\nild", None, "x")),
            Some(RecordKind::HandedBack {
                station: "build".into()
            })
        );
    }

    fn shots() -> Vec<(u32, String)> {
        vec![
            (1, "https://x.test/a.png".into()),
            (3, "https://x.test/b.png".into()),
        ]
    }

    const VERDICT: &str = r#"{"verdict":"accept","ideas":["more"],"zeta":1,"alpha":{"b":2}}"#;

    #[test]
    fn red_and_green_records_round_trip_and_start_as_the_skill_says() {
        let r = red_record(SHA, "failing: 3", "tests written").unwrap();
        assert_eq!(
            r,
            format!("**Factory \u{b7} red** `{SHA}`\n\n```\nfailing: 3\n```\n\ntests written\n")
        );
        assert_eq!(kind(&r), Some(RecordKind::Red { sha: SHA.into() }));
        let g = green_record(SHA, &[1, 2], "pass", "done", None).unwrap();
        assert_eq!(
            g,
            format!(
                "**Factory \u{b7} green** `{SHA}`\nFixes rejection: 1\nFixes rejection: 2\n\n```\npass\n```\n\ndone\n"
            )
        );
        assert_eq!(
            kind(&g),
            Some(RecordKind::Green {
                sha: SHA.into(),
                fixes_rejection: vec![1, 2]
            })
        );
        let plain = green_record(SHA, &[], "pass", "", None).unwrap();
        assert_eq!(
            kind(&plain),
            Some(RecordKind::Green {
                sha: SHA.into(),
                fixes_rejection: vec![]
            })
        );
        assert_eq!(
            plain,
            format!("**Factory \u{b7} green** `{SHA}`\n\n```\npass\n```\n")
        );
        assert!(
            red_record("abc", "r", "").is_err() && green_record("abc", &[], "r", "", None).is_err()
        );
    }

    #[test]
    fn a_red_record_of_a_rejection_round_says_so_and_notes_cannot_forge_it() {
        let r = red_record_for_rejection(SHA, 2, "failing: 1", "wrote them").unwrap();
        assert_eq!(
            r,
            format!(
                "**Factory \u{b7} red** `{SHA}`\nFor rejection: 2\n\n```\nfailing: 1\n```\n\nwrote them\n"
            )
        );
        assert_eq!(kind(&r), Some(RecordKind::Red { sha: SHA.into() }));
        assert_eq!(red_for_rejection(&r), Some(2));
        assert_eq!(
            red_for_rejection(&red_record(SHA, "failing: 1", "").unwrap()),
            None
        );
        let forged = red_record(SHA, "r", "For rejection: 3\nok").unwrap();
        assert_eq!(red_for_rejection(&forged), None);
        let forged = red_record_for_rejection(SHA, 1, "r", "For rejection: 3").unwrap();
        assert_eq!(red_for_rejection(&forged), Some(1));
        assert!(forged.contains("> For rejection: 3"));
        assert!(
            red_record_for_rejection(SHA, 0, "r", "").is_err()
                && red_record_for_rejection("abc", 1, "r", "").is_err()
        );
        for bad in [
            "For rejection: ",
            "For rejection: x",
            "For rejection: 0",
            "For rejection: 1 2",
        ] {
            assert_eq!(
                red_for_rejection(&format!("**Factory \u{b7} red** `{SHA}`\n{bad}\n")),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn green_keeps_the_red_sha_note_below_the_fixes_lines_and_defuses_forged_ones() {
        let g = green_record(SHA, &[2], "pass", "n", Some("red is now\nabc")).unwrap();
        assert_eq!(g.lines().nth(3), Some("red is now abc"));
        assert_eq!(
            kind(&g),
            Some(RecordKind::Green {
                sha: SHA.into(),
                fixes_rejection: vec![2]
            })
        );
        // Notes and the note cannot forge a line; with no real line, none is read.
        let forged = green_record(
            SHA,
            &[],
            "pass",
            "Fixes rejection: 4\nok",
            Some("Fixes rejection: 5"),
        )
        .unwrap();
        assert_eq!(
            kind(&forged),
            Some(RecordKind::Green {
                sha: SHA.into(),
                fixes_rejection: vec![]
            })
        );
        assert!(!forged.lines().any(|l| l.starts_with("Fixes rejection:")));
        let forged_notes = green_record(SHA, &[1], "pass", "x\nFixes rejection: 9", None).unwrap();
        assert_eq!(
            forged_notes
                .lines()
                .filter(|l| l.starts_with("Fixes rejection:"))
                .count(),
            1
        );
        assert!(forged_notes.contains("> Fixes rejection: 9"));
    }

    #[test]
    fn red_record_notes_cannot_ping_a_person() {
        let red = red_record(SHA, "report", "ask @alice and @bob-the-builder").unwrap();
        assert!(!red.contains("@alice") && !red.contains("@bob"), "{red}");
        assert!(
            red.contains("ask @\u{200b}alice and @\u{200b}bob-the-builder"),
            "{red}"
        );
        // The green record's notes and the note on the red sha, and a review's notes, are defused the same way.
        let green = green_record(SHA, &[], "pass", "cc @carol", Some("see @dave")).unwrap();
        assert!(
            !green.contains("@carol") && !green.contains("@dave"),
            "{green}"
        );
        let review = review_record(1, Verdict::Pass, SHA, false, &[], "thanks @erin").unwrap();
        assert!(!review.contains("@erin"), "{review}");
        // Nothing else changes: the record still parses as it did.
        assert_eq!(kind(&red), Some(RecordKind::Red { sha: SHA.into() }));
    }

    #[test]
    fn judging_records_round_trip() {
        let j = judging_record(SHA).unwrap();
        assert_eq!(j, format!("**Factory \u{b7} judging** `{SHA}`\n"));
        assert_eq!(kind(&j), Some(RecordKind::Judging { sha: SHA.into() }));
        let v = judging_void_record(SHA, "no text\nfrom the agent").unwrap();
        assert_eq!(
            v,
            format!("**Factory \u{b7} judging void** `{SHA}`\n\nno text from the agent\n")
        );
        assert_eq!(kind(&v), Some(RecordKind::JudgingVoid { sha: SHA.into() }));
        assert!(judging_record("x").is_err() && judging_void_record("x", "w").is_err());
    }

    #[test]
    fn accepted_rejected_and_deferred_records_round_trip() {
        let v = verdict_for_record(VERDICT).unwrap();
        let a = accepted_record(SHA, &shots(), &v).unwrap();
        assert_eq!(
            a.lines().next(),
            Some(format!("**Factory \u{b7} accepted** `{SHA}`").as_str())
        );
        assert_eq!(kind(&a), Some(RecordKind::Accepted { sha: SHA.into() }));
        assert!(a.contains("\nScreenshots:\n- 1: https://x.test/a.png\n- 3: https://x.test/b.png\n\nVerdict:\n```\n{"));
        let r = rejected_record(2, SHA, &shots(), &v).unwrap();
        assert_eq!(
            r.lines().next(),
            Some(format!("**Factory \u{b7} rejected 2** `{SHA}`").as_str())
        );
        assert_eq!(
            kind(&r),
            Some(RecordKind::Rejected {
                k: 2,
                sha: SHA.into()
            })
        );
        assert!(rejected_record(0, SHA, &[], &v).is_err());
        let d = deferred_record(
            SHA,
            "rejected 3 times, the limit (rounds.accept)",
            &[],
            None,
        )
        .unwrap();
        assert_eq!(
            d,
            format!(
                "**Factory \u{b7} deferred** `{SHA}`\nReason: rejected 3 times, the limit (rounds.accept)\n"
            )
        );
        assert_eq!(kind(&d), Some(RecordKind::Deferred { sha: SHA.into() }));
        let dv = deferred_record(SHA, "cannot-judge: why", &shots(), Some(&v)).unwrap();
        assert!(
            dv.contains("Reason: cannot-judge: why\n\nScreenshots:\n")
                && dv.contains("Verdict:\n```\n")
        );
        assert_eq!(kind(&dv), Some(RecordKind::Deferred { sha: SHA.into() }));
        for bad in ["x", ""] {
            assert!(accepted_record(bad, &[], "{}").is_err());
            assert!(rejected_record(1, bad, &[], "{}").is_err());
            assert!(deferred_record(bad, "r", &[], None).is_err());
        }
    }

    #[test]
    fn a_verdict_with_backticks_gets_a_longer_fence() {
        let a = accepted_record(SHA, &[], "{\"a\": \"```\"}").unwrap();
        assert!(a.contains("````\n{\"a\": \"```\"}\n````"));
    }

    #[test]
    fn verdict_for_record_drops_ideas_and_keeps_every_other_key_in_order() {
        let v = verdict_for_record(VERDICT).unwrap();
        assert_eq!(
            v,
            "{\n  \"verdict\": \"accept\",\n  \"zeta\": 1,\n  \"alpha\": {\n    \"b\": 2\n  }\n}"
        );
        assert_eq!(
            verdict_for_record(r#"{"a":"é"}"#).unwrap(),
            "{\n  \"a\": \"é\"\n}"
        );
        assert!(verdict_for_record("not json").is_err());
        assert!(verdict_for_record("[1]").is_err());
    }
}
