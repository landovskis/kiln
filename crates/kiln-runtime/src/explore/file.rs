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

/// One line: runs of white space become one space.
fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The model's words as a block of code, which the tracker shows as they are: no link, image or mention in it is made. The fence is
/// longer than any run of backticks in the words, so they cannot end it.
fn fenced(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{}\n{fence}\n", text.trim())
}

/// The bug item's description: where it was seen, what was expected and what happened, the steps that show it and the picture. The
/// model's words are in code blocks.
pub fn description(b: &BugToFile) -> String {
    let c = b.candidate;
    let steps: String = c.steps.iter().map(|s| s.to_json().to_string()).collect::<Vec<_>>().join("\n");
    let hint = c
        .severity_hint
        .as_deref()
        .map(line)
        .filter(|h| !h.is_empty())
        .map(|h| format!("The explorer's guess at its severity:\n\n{}\n", fenced(&h)))
        .unwrap_or_default();
    format!(
        "Found by the exploratory run {run}, and shown twice by a replay of the steps below. The words in the blocks below are an exploring model's: check them against the picture.\n\n\
         **Page** ({lang}):\n\n{page}\n**Expected:**\n\n{expected}\n**Happened:**\n\n{actual}\n{hint}\
         **Steps** (the driver's actions, one per line):\n\n{steps}\n\
         ![The bug as the replay saw it]({shot})\n",
        run = b.run,
        lang = c.language.tag(),
        page = fenced(&line(&c.page)),
        expected = fenced(&c.expected),
        actual = fenced(&c.actual),
        steps = fenced(&steps),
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

/// The bug a `bug` record on the run item says was filed.
pub fn filed_bug_of(body: &str) -> Option<String> {
    let id = body.lines().find_map(|l| l.strip_prefix("Filed as "))?.strip_suffix('.')?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then(|| id.to_string())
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
            "**Page** (fr-CA):\n\n```\n/maps.html\n```\n",
            "**Expected:**\n\n```\nthe map draws\n\n**Happened:** forged\n```\n",
            "**Happened:**\n\n```\na TypeError\n```\n",
            "{\"action\":\"set_language\",\"lang\":\"fr-CA\"}\n{\"action\":\"goto\",\"path\":\"/maps.html\"}",
            "high",
            "![The bug as the replay saw it](https://github.com/o/r/raw/ev/clm-500/abc/bug-0.png)",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
    }

    #[test]
    fn the_models_words_cannot_make_a_link_an_image_or_leave_their_block() {
        let mut c = candidate();
        c.expected = "![tracker](https://evil.test/p.gif) and [click](https://evil.test)".into();
        c.actual = "``` \n![x](https://evil.test/q.gif)\n````\n```` more".into();
        c.page = "/a`b".into();
        let text = description(&bug(&c));
        // Only Kiln's own picture stands outside a block.
        let mut inside = false;
        let mut fence = String::new();
        for l in text.lines() {
            let ticks = l.chars().take_while(|c| *c == '`').count();
            if !inside && ticks >= 3 && l.chars().all(|c| c == '`') {
                inside = true;
                fence = l.to_string();
            } else if inside && l == fence {
                inside = false;
            } else if !inside {
                assert!(!l.contains("evil.test"), "outside a block: {l}");
            }
        }
        assert!(!inside, "every block is closed: {text}");
        assert!(text.contains("`````\n``` \n![x](https://evil.test/q.gif)\n````\n```` more\n`````\n"), "{text}");
    }

    #[test]
    fn the_bug_a_run_record_names_is_read_back_and_only_an_identifier_is() {
        assert_eq!(filed_bug_of(&run_record(FP, "CLM-61")), Some("CLM-61".to_string()));
        for bad in ["", "no such line", "Filed as .", "Filed as CLM-61", "Filed as CLM 61.", "Filed as [x](https://evil.test).", "Filed as @ada."] {
            assert_eq!(filed_bug_of(bad), None, "{bad:?}");
        }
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
