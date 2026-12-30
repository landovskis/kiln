//! What the replay and the dedupe step decided about each candidate, as the records that carry it between passes, and the rule that
//! decides. Both records are Kiln's own words: the candidate is named by its place in the explore record, its fingerprint is a hash,
//! and the one link is the replay's screenshot, so nothing the model wrote can reach them.

use serde_json::{Value, json};

use crate::explore::rules::{Known, is_known, select_for_filing};

/// What became of one candidate at the replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Shown both times, with a picture the replay took.
    Reproduced,
    /// Not shown in one of the two runs.
    NotReproduced,
    /// Its fingerprint is a known bug's (in any state): not replayed.
    Known(String),
    /// An earlier candidate of the same run has its fingerprint: not replayed.
    Repeat,
    /// Shown both times but with no picture: never filed.
    NoScreenshot,
    /// A secret was found in the picture: dropped.
    Secret,
    /// The replay's verdict could not be read.
    Unreadable,
}

impl Verdict {
    fn phrase(&self) -> String {
        match self {
            Verdict::Reproduced => "reproduced".to_string(),
            Verdict::NotReproduced => "not reproduced".to_string(),
            Verdict::Known(id) => format!("known {id}"),
            Verdict::Repeat => "repeat".to_string(),
            Verdict::NoScreenshot => "no screenshot".to_string(),
            Verdict::Secret => "secret".to_string(),
            Verdict::Unreadable => "unreadable".to_string(),
        }
    }

    fn parse(text: &str) -> Option<Verdict> {
        match text {
            "reproduced" => Some(Verdict::Reproduced),
            "not reproduced" => Some(Verdict::NotReproduced),
            "repeat" => Some(Verdict::Repeat),
            "no screenshot" => Some(Verdict::NoScreenshot),
            "secret" => Some(Verdict::Secret),
            "unreadable" => Some(Verdict::Unreadable),
            other => other.strip_prefix("known ").filter(|id| identifier(id)).map(|id| Verdict::Known(id.to_string())),
        }
    }
}

/// A work item identifier: upper-case team key, a hyphen, a number.
pub fn identifier(text: &str) -> bool {
    let Some((team, number)) = text.split_once('-') else { return false };
    team.starts_with(|c: char| c.is_ascii_uppercase())
        && team.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// A link that can stand in a Markdown image without leaving it: `https`, nothing a parser would take for the end of it.
pub fn is_link(text: &str) -> bool {
    text.starts_with("https://") && text.len() > 8 && !text.chars().any(|c| c.is_whitespace() || c.is_control() || "()[]<>\"'`\\".contains(c))
}

/// A fingerprint as the rules write it: `v1:` and 64 hex digits.
fn is_fingerprint(text: &str) -> bool {
    text.strip_prefix("v1:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

/// The JSON block of a record, between Kiln's own fences.
pub fn json_block(body: &str) -> Option<&str> {
    body.split("```json\n").nth(1)?.split("\n```").next()
}

fn object_of(body: &str) -> Result<serde_json::Map<String, Value>, String> {
    let json = json_block(body).ok_or("the record has no JSON block")?;
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("the record's JSON is not an object".to_string()),
        Err(e) => Err(format!("the record's JSON is not JSON: {e}")),
    }
}

/// One candidate at the replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayEntry {
    /// The candidate's place in the explore record, from 0.
    pub index: usize,
    pub fp: String,
    pub verdict: Verdict,
    /// The link of the picture the replay took; only a reproduced candidate has one.
    pub screenshot: Option<String>,
}

/// The `replay` record.
pub fn replay_record(entries: &[ReplayEntry]) -> String {
    let count = |want: fn(&Verdict) -> bool| entries.iter().filter(|e| want(&e.verdict)).count();
    let verdicts: Vec<Value> =
        entries.iter().map(|e| json!({"index": e.index, "fp": e.fp, "verdict": e.verdict.phrase(), "screenshot": e.screenshot})).collect();
    format!(
        "**Factory \u{b7} replay**\n\n{} candidates: {} reproduced twice, {} known or repeated, {} not reproduced, {} otherwise dropped.\n\n```json\n{}\n```\n",
        entries.len(),
        count(|v| matches!(v, Verdict::Reproduced)),
        count(|v| matches!(v, Verdict::Known(_) | Verdict::Repeat)),
        count(|v| matches!(v, Verdict::NotReproduced)),
        count(|v| matches!(v, Verdict::NoScreenshot | Verdict::Secret | Verdict::Unreadable)),
        serde_json::to_string_pretty(&json!({"verdicts": verdicts})).unwrap_or_default()
    )
}

/// Reads a `replay` record back, strictly: a reproduced candidate has a picture's link, no other has one.
pub fn parse_replay(body: &str) -> Result<Vec<ReplayEntry>, String> {
    let map = object_of(body)?;
    let list = map.get("verdicts").and_then(Value::as_array).ok_or("`verdicts` is missing")?;
    list.iter()
        .map(|item| {
            let fp = item.get("fp").and_then(Value::as_str).filter(|f| is_fingerprint(f)).ok_or("a verdict has no fingerprint")?;
            let index = item.get("index").and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok()).ok_or("a verdict has no index")?;
            let verdict = item.get("verdict").and_then(Value::as_str).and_then(Verdict::parse).ok_or("a verdict is not one the replay writes")?;
            let screenshot = match item.get("screenshot") {
                Some(Value::Null) | None => None,
                Some(Value::String(link)) if is_link(link) => Some(link.clone()),
                Some(_) => return Err("a verdict's screenshot is not a link".to_string()),
            };
            if (verdict == Verdict::Reproduced) != screenshot.is_some() {
                return Err("only a reproduced candidate has a screenshot, and it must".to_string());
            }
            Ok(ReplayEntry { index, fp: fp.to_string(), verdict, screenshot })
        })
        .collect()
}

/// What the dedupe step did with a reproduced candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// To be filed.
    Selected,
    /// Over the run's limit: only counted.
    LeftOut,
    /// Its fingerprint is a known bug's.
    Known(String),
    /// The station says it repeats this known bug.
    Duplicate(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupeEntry {
    pub index: usize,
    pub fp: String,
    pub outcome: Outcome,
}

impl Outcome {
    fn phrase(&self) -> String {
        match self {
            Outcome::Selected => "selected".to_string(),
            Outcome::LeftOut => "left out".to_string(),
            Outcome::Known(id) => format!("known {id}"),
            Outcome::Duplicate(id) => format!("duplicate of {id}"),
        }
    }

    fn parse(text: &str) -> Option<Outcome> {
        match text {
            "selected" => Some(Outcome::Selected),
            "left out" => Some(Outcome::LeftOut),
            other => {
                let id_of = |prefix: &str| other.strip_prefix(prefix).filter(|id| identifier(id)).map(str::to_string);
                id_of("known ").map(Outcome::Known).or_else(|| id_of("duplicate of ").map(Outcome::Duplicate))
            }
        }
    }
}

/// The `dedupe` record: the counts the loop's next step reads, and each reproduced candidate's outcome.
pub fn dedupe_record(entries: &[DedupeEntry]) -> String {
    let count = |want: fn(&Outcome) -> bool| entries.iter().filter(|e| want(&e.outcome)).count();
    let items: Vec<Value> = entries.iter().map(|e| json!({"index": e.index, "fp": e.fp, "outcome": e.outcome.phrase()})).collect();
    format!(
        "**Factory \u{b7} dedupe** selected {}, left out {}\n\n{} known by fingerprint, {} repeats of a known bug.\n\n```json\n{}\n```\n",
        count(|o| matches!(o, Outcome::Selected)),
        count(|o| matches!(o, Outcome::LeftOut)),
        count(|o| matches!(o, Outcome::Known(_))),
        count(|o| matches!(o, Outcome::Duplicate(_))),
        serde_json::to_string_pretty(&json!({"outcomes": items})).unwrap_or_default()
    )
}

pub fn parse_dedupe_record(body: &str) -> Result<Vec<DedupeEntry>, String> {
    let map = object_of(body)?;
    let list = map.get("outcomes").and_then(Value::as_array).ok_or("`outcomes` is missing")?;
    list.iter()
        .map(|item| {
            let fp = item.get("fp").and_then(Value::as_str).filter(|f| is_fingerprint(f)).ok_or("an outcome has no fingerprint")?;
            let index = item.get("index").and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok()).ok_or("an outcome has no index")?;
            let outcome = item.get("outcome").and_then(Value::as_str).and_then(Outcome::parse).ok_or("an outcome is not one the dedupe step writes")?;
            Ok(DedupeEntry { index, fp: fp.to_string(), outcome })
        })
        .collect()
}

/// The verdict on a candidate before any replay: known by fingerprint (any state), or a repeat of an earlier one of the run. `None`
/// means it is to be replayed.
pub fn before_replay(fp: &str, earlier: &[ReplayEntry], known: &[Known]) -> Option<Verdict> {
    if let Some(k) = is_known(fp, known) {
        return Some(Verdict::Known(k.id.clone()));
    }
    earlier.iter().any(|e| e.fp == fp).then_some(Verdict::Repeat)
}

/// What the dedupe step decides for the reproduced candidates (index and fingerprint, in order): a fingerprint match of a known bug in
/// any state is decided without asking; the others are asked about, and those that repeat nothing are cut to `max_bugs`. `ask` gives
/// the known bug a candidate repeats; an error stops the step, so that nothing is written and the next pass asks again.
pub fn decide(
    reproduced: &[(usize, String)],
    known: &[Known],
    max_bugs: u32,
    ask: &mut dyn FnMut(usize) -> Result<Option<String>, String>,
) -> Result<Vec<DedupeEntry>, String> {
    let mut decided: Vec<(usize, String, Option<Outcome>)> = Vec::new();
    for (index, fp) in reproduced {
        let outcome = match is_known(fp, known) {
            Some(k) => Some(Outcome::Known(k.id.clone())),
            None => ask(*index)?.map(Outcome::Duplicate),
        };
        decided.push((*index, fp.clone(), outcome));
    }
    let open: Vec<usize> = decided.iter().filter(|(_, _, outcome)| outcome.is_none()).map(|(index, _, _)| *index).collect();
    let (selected, _left_out) = select_for_filing(open, max_bugs);
    Ok(decided
        .into_iter()
        .map(|(index, fp, outcome)| {
            let outcome = outcome.unwrap_or_else(|| if selected.contains(&index) { Outcome::Selected } else { Outcome::LeftOut });
            DedupeEntry { index, fp, outcome }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(n: u8) -> String {
        format!("v1:{}", format!("{n:02x}").repeat(32))
    }

    fn known(id: &str, fp: Option<String>) -> Known {
        Known { id: id.into(), title: "t".into(), state: "Cancelled".into(), fp, reason: Some("by design".into()) }
    }

    fn entry(index: usize, n: u8, verdict: Verdict, shot: Option<&str>) -> ReplayEntry {
        ReplayEntry { index, fp: fp(n), verdict, screenshot: shot.map(str::to_string) }
    }

    #[test]
    fn the_replay_record_reads_back_what_it_wrote() {
        let entries = vec![
            entry(0, 1, Verdict::Reproduced, Some("https://github.com/o/r/raw/ev/clm-5/abc/bug-0.png")),
            entry(1, 2, Verdict::NotReproduced, None),
            entry(2, 3, Verdict::Known("CLM-9".into()), None),
            entry(3, 4, Verdict::Repeat, None),
            entry(4, 5, Verdict::NoScreenshot, None),
            entry(5, 6, Verdict::Secret, None),
            entry(6, 7, Verdict::Unreadable, None),
        ];
        let record = replay_record(&entries);
        assert!(
            record.starts_with("**Factory \u{b7} replay**\n\n7 candidates: 1 reproduced twice, 2 known or repeated, 1 not reproduced, 3 otherwise dropped."),
            "{record}"
        );
        assert_eq!(parse_replay(&record), Ok(entries));
        let parsed = kiln_core::record::parse_record(&kiln_core::record::Comment { id: "c".into(), author: "a".into(), created_at: 1, body: record });
        assert_eq!(parsed.map(|r| r.kind), Some(kiln_core::record::RecordKind::Replay));
    }

    #[test]
    fn a_replay_record_that_is_not_ours_is_refused() {
        let shot = "https://x.test/a.png";
        let block = |v: Value| format!("**Factory \u{b7} replay**\n\n```json\n{v}\n```\n");
        let ok = |verdict: &str, screenshot: Value| json!({"verdicts": [{"index": 0, "fp": fp(1), "verdict": verdict, "screenshot": screenshot}]});
        assert!(parse_replay(&block(ok("reproduced", json!(shot)))).is_ok());
        for bad in [
            ok("reproduced", Value::Null),
            ok("not reproduced", json!(shot)),
            ok("reproduced", json!("http://x.test/a.png")),
            ok("reproduced", json!("https://x.test/a.png) ![x](https://evil.test/b.png")),
            ok("reproduced", json!("https://x.test/a b.png")),
            ok("known clm-4", Value::Null),
            ok("known ", Value::Null),
            ok("maybe", Value::Null),
            json!({"verdicts": [{"index": 0, "fp": "v1:xyz", "verdict": "repeat", "screenshot": null}]}),
            json!({"verdicts": [{"index": -1, "fp": fp(1), "verdict": "repeat", "screenshot": null}]}),
            json!({"verdicts": [{"fp": fp(1), "verdict": "repeat", "screenshot": null}]}),
            json!({"nothing": []}),
            json!([]),
        ] {
            assert!(parse_replay(&block(bad.clone())).is_err(), "{bad}");
        }
        assert!(parse_replay("**Factory \u{b7} replay**\n\nno block").is_err());
        assert!(parse_replay("**Factory \u{b7} replay**\n\n```json\nnot json\n```\n").is_err());
    }

    #[test]
    fn an_identifier_is_a_team_key_a_hyphen_and_a_number_and_each_part_is_checked() {
        for good in ["CLM-1", "CLM-12", "A-0", "A1-5", "AB2-30"] {
            assert!(identifier(good), "{good}");
        }
        for bad in [
            "",
            "-",
            "CLM",
            "CLM-",
            "-1",
            "clm-1",
            "Clm-1",
            "1LM-1",
            "1-1",
            "C_M-1",
            "CLM-1x",
            "CLM-x1",
            "CLM-1-2",
            "CLM--1",
            " CLM-1",
            "CLM-1 ",
            "CLM-\u{661}",
        ] {
            assert!(!identifier(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_fingerprint_is_v1_and_sixty_four_lower_case_hex_digits() {
        let hex = "0123456789abcdef".repeat(4);
        assert!(is_fingerprint(&format!("v1:{hex}")));
        for bad in [
            format!("v1:{}", &hex[1..]),
            format!("v1:{hex}0"),
            format!("v1:{}", hex.to_uppercase()),
            format!("v1:{}g", &hex[1..]),
            format!("v2:{hex}"),
            hex.clone(),
            "v1:".to_string(),
        ] {
            assert!(!is_fingerprint(&bad), "{bad}");
        }
    }

    #[test]
    fn a_link_is_https_with_nothing_that_ends_a_markdown_image() {
        assert!(is_link("https://github.com/o/r/raw/factory-evidence/clm-5/abc/bug-0.png"));
        for bad in [
            "",
            "https://",
            "http://a.test/x.png",
            "https://a.test/x y.png",
            "https://a.test/x.png)",
            "https://a.test/(x).png",
            "https://a.test/x\n.png",
            "https://a.test/<x>",
            "https://a.test/\"x",
            "https://a.test/`x",
            "https://a.test/[x]",
            "https://a.test/\\x",
        ] {
            assert!(!is_link(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_dedupe_record_reads_back_and_its_header_is_the_loops_count() {
        let entries = vec![
            DedupeEntry { index: 0, fp: fp(1), outcome: Outcome::Selected },
            DedupeEntry { index: 1, fp: fp(2), outcome: Outcome::LeftOut },
            DedupeEntry { index: 2, fp: fp(3), outcome: Outcome::Known("CLM-9".into()) },
            DedupeEntry { index: 3, fp: fp(4), outcome: Outcome::Duplicate("CLM-3".into()) },
        ];
        let record = dedupe_record(&entries);
        assert!(record.starts_with("**Factory \u{b7} dedupe** selected 1, left out 1\n"), "{record}");
        assert_eq!(parse_dedupe_record(&record), Ok(entries));
        let parsed = kiln_core::record::parse_record(&kiln_core::record::Comment { id: "c".into(), author: "a".into(), created_at: 1, body: record });
        assert_eq!(parsed.map(|r| r.kind), Some(kiln_core::record::RecordKind::Dedupe { selected: 1, left_out: 1 }));
        let bad = |outcome: &str| format!("```json\n{}\n```", json!({"outcomes": [{"index": 0, "fp": fp(1), "outcome": outcome}]}));
        assert!(parse_dedupe_record(&bad("selected")).is_ok());
        for outcome in ["", "duplicate of ", "duplicate of nope", "known x", "filed"] {
            assert!(parse_dedupe_record(&bad(outcome)).is_err(), "{outcome}");
        }
    }

    #[test]
    fn before_a_replay_a_fingerprint_of_a_known_bug_in_any_state_or_of_an_earlier_candidate_is_decided() {
        let earlier = [entry(0, 1, Verdict::Reproduced, Some("https://x.test/a.png"))];
        let kn = [known("CLM-9", Some(fp(2))), known("CLM-10", None)];
        assert_eq!(before_replay(&fp(2), &earlier, &kn), Some(Verdict::Known("CLM-9".into())));
        assert_eq!(before_replay(&fp(1), &earlier, &kn), Some(Verdict::Repeat));
        assert_eq!(before_replay(&fp(3), &earlier, &kn), None);
        assert_eq!(before_replay(&fp(3), &[], &[]), None);
    }

    #[test]
    fn a_fingerprint_match_in_any_state_is_dropped_without_asking_the_dedupe_station() {
        let kn = [known("CLM-9", Some(fp(1)))];
        let mut asked = Vec::new();
        let entries = decide(&[(0, fp(1)), (1, fp(2))], &kn, 5, &mut |i| {
            asked.push(i);
            Ok(None)
        })
        .unwrap();
        assert_eq!(asked, [1], "only the candidate no fingerprint matched is asked about");
        assert_eq!(entries[0].outcome, Outcome::Known("CLM-9".into()));
        assert_eq!(entries[1].outcome, Outcome::Selected);
    }

    #[test]
    fn a_cancelled_bug_with_a_by_design_reason_blocks_a_reworded_duplicate() {
        let kn = [known("CLM-4", Some(fp(9)))];
        let entries = decide(&[(0, fp(1))], &kn, 5, &mut |_| Ok(Some("CLM-4".into()))).unwrap();
        assert_eq!(entries, [DedupeEntry { index: 0, fp: fp(1), outcome: Outcome::Duplicate("CLM-4".into()) }]);
    }

    #[test]
    fn only_max_bugs_are_selected_and_the_rest_are_left_out_after_duplicates_took_no_room() {
        let reproduced: Vec<(usize, String)> = (0..5).map(|i| (i, fp(u8::try_from(i).unwrap()))).collect();
        let entries = decide(&reproduced, &[], 2, &mut |i| Ok((i == 0).then(|| "CLM-1".to_string()))).unwrap();
        let outcomes: Vec<&Outcome> = entries.iter().map(|e| &e.outcome).collect();
        assert_eq!(
            outcomes,
            [&Outcome::Duplicate("CLM-1".into()), &Outcome::Selected, &Outcome::Selected, &Outcome::LeftOut, &Outcome::LeftOut],
            "the duplicate took no room; the first two others are selected in order"
        );
        let none = decide(&reproduced, &[], 0, &mut |_| Ok(None)).unwrap();
        assert!(none.iter().all(|e| e.outcome == Outcome::LeftOut));
    }

    #[test]
    fn a_station_that_cannot_answer_stops_the_step() {
        assert_eq!(decide(&[(0, fp(1))], &[], 5, &mut |_| Err("down".into())), Err("down".into()));
    }
}
