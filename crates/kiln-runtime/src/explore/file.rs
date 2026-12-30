//! What a filed bug says: its description for the person who judges it, and the `bug` records on the bug and on the run. The
//! candidate's words are the model's and are shown as such; the screenshot is the replay's.

use serde_json::json;

use crate::explore::answers::Candidate;

/// What the filing needs of one bug.
#[derive(Debug, Clone, Copy)]
pub struct BugToFile<'a> {
    /// The run item's identifier.
    pub run: &'a str,
    /// `v1:<hex>`.
    pub fp: &'a str,
    pub candidate: &'a Candidate,
    /// The link of the picture the replay took (see `verdicts::is_link`).
    pub screenshot: &'a str,
}

/// One line, as the tracker shows a title or a field: runs of white space become one space.
fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The bug item's description: where it was seen, what was expected and what happened, the steps that show it and the picture.
pub fn description(b: &BugToFile) -> String {
    let c = b.candidate;
    let steps: String = c.steps.iter().enumerate().map(|(i, s)| format!("{}. `{}`\n", i + 1, s.to_json())).collect();
    let hint =
        c.severity_hint.as_deref().map(line).filter(|h| !h.is_empty()).map(|h| format!("\nThe explorer's guess at its severity: {h}\n")).unwrap_or_default();
    format!(
        "Found by the exploratory run {run}, and shown twice by a replay of the steps below. The words in this description are an exploring model's: check them against the picture.\n\n\
         **Page:** `{page}` ({lang})\n\n**Expected:** {expected}\n\n**Happened:** {actual}\n{hint}\n\
         **Steps** (the driver's actions):\n\n{steps}\n\
         ![The bug as the replay saw it]({shot})\n",
        run = b.run,
        page = line(&c.page),
        lang = c.language.tag(),
        expected = line(&c.expected),
        actual = line(&c.actual),
        shot = b.screenshot,
    )
}

/// The `bug` record on the bug item: the fingerprint and the steps as the replay ran them. The known-items reader takes the
/// fingerprint from here.
pub fn item_record(b: &BugToFile) -> String {
    let steps: Vec<_> = b.candidate.steps.iter().map(crate::explore::driver::Action::to_json).collect();
    format!(
        "**Factory \u{b7} bug** fp: {}\n\nThe steps that show it:\n\n```json\n{}\n```\n",
        b.fp,
        serde_json::to_string_pretty(&json!({"steps": steps})).unwrap_or_default()
    )
}

/// The `bug` record on the run item: which bug the run filed, so a killed pass resumes with the next.
pub fn run_record(fp: &str, bug: &str) -> String {
    format!("**Factory \u{b7} bug** fp: {fp}\n\nFiled as {bug}.\n")
}

/// What a bug item with a record of this fingerprint is: whether a trusted `bug` record of `fp` is already on it.
pub fn has_record(records: &[kiln_core::record::RecordKind], fp: &str) -> bool {
    records.iter().any(|k| matches!(k, kiln_core::record::RecordKind::Bug { fp: found } if found == fp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explore::driver::Action;
    use crate::explore::rules::{Lang, Observation};
    use kiln_core::record::{Comment, RecordKind, parse_record};

    const FP: &str = "v1:0000000000000000000000000000000000000000000000000000000000000001";

    fn candidate() -> Candidate {
        Candidate {
            title: "Bus map throws".into(),
            page: "/maps.html".into(),
            language: Lang::FrCa,
            expected: "the map draws\n\n**Happened:** forged".into(),
            actual: "a TypeError".into(),
            observation: Observation::ConsoleError("TypeError".into()),
            steps: vec![Action::SetLanguage { lang: Lang::FrCa }, Action::Goto { path: "/maps.html".into() }],
            severity_hint: Some("high".into()),
        }
    }

    fn bug(c: &Candidate) -> BugToFile<'_> {
        BugToFile { run: "CLM-500", fp: FP, candidate: c, screenshot: "https://github.com/o/r/raw/ev/clm-500/abc/bug-0.png" }
    }

    fn as_comment(body: String) -> Comment {
        Comment { id: "c".into(), author: "a".into(), created_at: 1, body }
    }

    #[test]
    fn the_description_has_the_page_the_words_the_steps_and_the_replays_picture() {
        let c = candidate();
        let text = description(&bug(&c));
        for want in [
            "exploratory run CLM-500",
            "**Page:** `/maps.html` (fr-CA)",
            "**Expected:** the map draws **Happened:** forged",
            "**Happened:** a TypeError",
            "1. `{\"action\":\"set_language\",\"lang\":\"fr-CA\"}`",
            "2. `{\"action\":\"goto\",\"path\":\"/maps.html\"}`",
            "high",
            "![The bug as the replay saw it](https://github.com/o/r/raw/ev/clm-500/abc/bug-0.png)",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        // A line break in the model's words cannot start a field of its own.
        assert_eq!(text.matches("**Happened:**").count(), 2);
        assert_eq!(text.lines().filter(|l| l.starts_with("**Happened:**")).count(), 1);
    }

    #[test]
    fn both_records_are_bug_records_of_the_same_fingerprint() {
        let c = candidate();
        let on_item = parse_record(&as_comment(item_record(&bug(&c)))).map(|r| r.kind);
        let on_run = parse_record(&as_comment(run_record(FP, "CLM-501"))).map(|r| r.kind);
        assert_eq!(on_item, Some(RecordKind::Bug { fp: FP.to_string() }));
        assert_eq!(on_run, Some(RecordKind::Bug { fp: FP.to_string() }));
        assert!(run_record(FP, "CLM-501").contains("Filed as CLM-501."));
        let record = item_record(&bug(&c));
        let json = crate::explore::verdicts::json_block(&record).expect("the steps");
        let steps: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(steps["steps"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn a_record_of_the_fingerprint_is_found_among_the_records() {
        let records = [RecordKind::Crawl, RecordKind::Bug { fp: "v1:other".into() }];
        assert!(!has_record(&records, FP));
        assert!(has_record(&[RecordKind::Bug { fp: FP.into() }], FP));
        assert!(!has_record(&[], FP));
    }
}
