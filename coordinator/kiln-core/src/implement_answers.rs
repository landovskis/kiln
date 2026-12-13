//! The answers of the implement loop's stations (writer, test-writer,
//! reviewer, evidence-check, merge station), checked in code. Each agent
//! replies with one JSON object (its file in `.claude/agents/`, **Report**);
//! the `validate_*` function is the authority and the `*_SCHEMA` constant
//! states the same rules for `--json-schema`. Extra fields are ignored,
//! except beside a `question`.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterDone {
    pub head: String,
    pub commits: Vec<String>,
    pub pages: Vec<String>,
    pub checks: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterAnswer {
    Done(WriterDone),
    Question(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bug {
    pub test: String,
    pub code: String,
    pub failure: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestWriterDone {
    pub head: String,
    pub tests: Vec<String>,
    pub bugs: Vec<Bug>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestWriterAnswer {
    Done(TestWriterDone),
    Question(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Pass,
    Findings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: u64,
    pub defect: String,
    pub why: String,
    pub fix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerAnswer {
    pub verdict: ReviewVerdict,
    pub findings: Vec<Finding>,
    pub test_notes: String,
    pub changes_stored_data: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceVerdict {
    Pass,
    Gaps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub behaviour: String,
    pub steps: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceAnswer {
    pub verdict: EvidenceVerdict,
    pub gaps: Vec<String>,
    pub proof: Vec<Proof>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    Fixed,
    Rerun,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeAnswer {
    pub outcome: MergeOutcome,
    pub commits: Vec<String>,
    pub reason: String,
}

/// `--json-schema` for the writer: a done object or a question object.
pub const WRITER_SCHEMA: &str = r#"{
  "type": "object",
  "oneOf": [
    {
      "required": ["head", "commits", "pages", "checks", "notes"],
      "properties": {
        "head": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$" },
        "commits": { "type": "array", "minItems": 1, "items": { "type": "string", "pattern": "\\S" } },
        "pages": { "type": "array", "items": { "type": "string", "pattern": "\\S" } },
        "checks": { "type": "string" },
        "notes": { "type": "string" }
      },
      "not": { "required": ["question"] }
    },
    {
      "required": ["question"],
      "properties": { "question": { "type": "string", "pattern": "\\S" } },
      "additionalProperties": false
    }
  ]
}"#;

/// `--json-schema` for the test-writer (tests flow).
pub const TEST_WRITER_SCHEMA: &str = r#"{
  "type": "object",
  "oneOf": [
    {
      "required": ["head", "tests", "bugs", "notes"],
      "properties": {
        "head": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$" },
        "tests": { "type": "array", "items": { "type": "string", "pattern": "\\S" } },
        "bugs": {
          "type": "array",
          "items": {
            "type": "object",
            "required": ["test", "code", "failure"],
            "properties": {
              "test": { "type": "string", "pattern": "\\S" },
              "code": { "type": "string" },
              "failure": { "type": "string" }
            }
          }
        },
        "notes": { "type": "string" }
      },
      "not": { "required": ["question"] }
    },
    {
      "required": ["question"],
      "properties": { "question": { "type": "string", "pattern": "\\S" } },
      "additionalProperties": false
    }
  ]
}"#;

/// `--json-schema` for the reviewer.
pub const REVIEWER_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["verdict", "findings", "testNotes", "changesStoredData"],
  "properties": {
    "verdict": { "type": "string", "enum": ["pass", "findings"] },
    "findings": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["file", "line", "defect", "why", "fix"],
        "properties": {
          "file": { "type": "string" },
          "line": { "type": "integer", "minimum": 0 },
          "defect": { "type": "string", "pattern": "\\S" },
          "why": { "type": "string" },
          "fix": { "type": "string" }
        }
      }
    },
    "testNotes": { "type": "string" },
    "changesStoredData": { "type": "boolean" }
  },
  "allOf": [
    {
      "if": { "properties": { "verdict": { "const": "pass" } } },
      "then": { "properties": { "findings": { "maxItems": 0 } } },
      "else": { "properties": { "findings": { "minItems": 1 } } }
    }
  ]
}"#;

/// `--json-schema` for the evidence check.
pub const EVIDENCE_CHECK_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["verdict", "gaps", "proof"],
  "properties": {
    "verdict": { "type": "string", "enum": ["pass", "gaps"] },
    "gaps": { "type": "array", "items": { "type": "string", "pattern": "\\S" } },
    "proof": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["behaviour", "steps"],
        "properties": {
          "behaviour": { "type": "string", "pattern": "\\S" },
          "steps": { "type": "array", "minItems": 1, "items": { "type": "integer", "minimum": 1 } }
        }
      }
    }
  },
  "allOf": [
    {
      "if": { "properties": { "verdict": { "const": "pass" } } },
      "then": { "properties": { "gaps": { "maxItems": 0 }, "proof": { "minItems": 1 } } },
      "else": { "properties": { "gaps": { "minItems": 1 } } }
    }
  ]
}"#;

/// `--json-schema` for the merge station (the Kiln split of `merge.md`).
pub const MERGE_STATION_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["outcome", "commits", "reason"],
  "properties": {
    "outcome": { "type": "string", "enum": ["fixed", "rerun", "stop"] },
    "commits": { "type": "array", "items": { "type": "string", "pattern": "\\S" } },
    "reason": { "type": "string" }
  },
  "allOf": [
    {
      "if": { "properties": { "outcome": { "const": "fixed" } } },
      "then": { "properties": { "commits": { "minItems": 1 } } },
      "else": {
        "properties": { "commits": { "maxItems": 0 }, "reason": { "pattern": "\\S" } }
      }
    }
  ]
}"#;

/// Model text quoted for an error: `{:?}` (one line, escaped), at most 80 chars.
pub(crate) fn shown(text: &str) -> String {
    let cut: String = text.chars().take(80).collect();
    if cut.len() < text.len() {
        format!("{cut:?} (cut)")
    } else {
        format!("{cut:?}")
    }
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    match value.get(key) {
        None => Err(format!("`{key}` is missing")),
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

pub(crate) fn text_field(value: &Value, key: &str) -> Result<String, String> {
    string_field(value, key).map(str::to_string)
}

pub(crate) fn filled_field(value: &Value, key: &str) -> Result<String, String> {
    let s = string_field(value, key)?;
    if s.trim().is_empty() {
        return Err(format!("`{key}` must not be empty"));
    }
    Ok(s.to_string())
}

fn array_field<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    match value.get(key) {
        None => Err(format!("`{key}` is missing")),
        Some(Value::Array(a)) => Ok(a),
        Some(_) => Err(format!("`{key}` must be an array")),
    }
}

pub(crate) fn strings_field(value: &Value, key: &str) -> Result<Vec<String>, String> {
    array_field(value, key)?
        .iter()
        .map(|item| match item {
            Value::String(s) if !s.trim().is_empty() => Ok(s.clone()),
            _ => Err(format!("`{key}` must hold non-empty strings")),
        })
        .collect()
}

pub(crate) fn object<'a>(value: &'a Value, what: &str) -> Result<&'a Value, String> {
    if value.is_object() {
        Ok(value)
    } else {
        Err(format!("{what} must be a JSON object"))
    }
}

pub(crate) fn head_field(value: &Value) -> Result<String, String> {
    sha_field(value, "head")
}

/// A full lowercase commit sha under `key`.
pub(crate) fn sha_field(value: &Value, key: &str) -> Result<String, String> {
    let sha = string_field(value, key)?;
    let hex = sha
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !hex || (sha.len() != 40 && sha.len() != 64) {
        return Err(format!(
            "`{key}` is not a full lowercase commit sha: {}",
            shown(sha)
        ));
    }
    Ok(sha.to_string())
}

/// The `{ "question": ... }` form: `Some` when the key is present, which then
/// must be a non-blank string and the only key.
pub(crate) fn question_form(value: &Value) -> Result<Option<String>, String> {
    let map = value
        .as_object()
        .ok_or("the answer must be a JSON object")?;
    let Some(q) = map.get("question") else {
        return Ok(None);
    };
    let Value::String(q) = q else {
        return Err("`question` must be a string".to_string());
    };
    if q.trim().is_empty() {
        return Err("`question` must not be empty".to_string());
    }
    if map.len() > 1 {
        return Err("`question` must be the only field of a question answer".to_string());
    }
    Ok(Some(q.clone()))
}

fn uint(value: &Value, key: &str) -> Result<u64, String> {
    match value.get(key) {
        None => Err(format!("`{key}` is missing")),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

/// Checks a writer reply against `.claude/agents/writer.md` (**Report**).
pub(crate) fn validate_writer(value: &Value) -> Result<WriterAnswer, String> {
    if let Some(q) = question_form(value)? {
        return Ok(WriterAnswer::Question(q));
    }
    let head = head_field(value)?;
    let commits = strings_field(value, "commits")?;
    if commits.is_empty() {
        return Err("`commits` must list at least one commit".to_string());
    }
    Ok(WriterAnswer::Done(WriterDone {
        head,
        commits,
        pages: strings_field(value, "pages")?,
        checks: text_field(value, "checks")?,
        notes: text_field(value, "notes")?,
    }))
}

/// Checks a test-writer reply of the tests flow against
/// `.claude/agents/test-writer.md` (**The tests flow**). No tests and no
/// question is valid: the pass hands back.
pub(crate) fn validate_test_writer(value: &Value) -> Result<TestWriterAnswer, String> {
    if let Some(q) = question_form(value)? {
        return Ok(TestWriterAnswer::Question(q));
    }
    let head = head_field(value)?;
    let tests = strings_field(value, "tests")?;
    let bugs = array_field(value, "bugs")?
        .iter()
        .map(|b| {
            let b = object(b, "a `bugs` entry")?;
            Ok(Bug {
                test: filled_field(b, "test")?,
                code: text_field(b, "code")?,
                failure: text_field(b, "failure")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(TestWriterAnswer::Done(TestWriterDone {
        head,
        tests,
        bugs,
        notes: text_field(value, "notes")?,
    }))
}

/// Checks a reviewer reply against `.claude/agents/reviewer.md` (**Report**).
pub(crate) fn validate_reviewer(value: &Value) -> Result<ReviewerAnswer, String> {
    object(value, "the answer")?;
    let verdict = match string_field(value, "verdict")? {
        "pass" => ReviewVerdict::Pass,
        "findings" => ReviewVerdict::Findings,
        other => {
            return Err(format!(
                "`verdict` is not pass or findings: {}",
                shown(other)
            ));
        }
    };
    let findings = array_field(value, "findings")?
        .iter()
        .map(|f| {
            let f = object(f, "a `findings` entry")?;
            Ok(Finding {
                file: text_field(f, "file")?,
                line: uint(f, "line")?,
                defect: filled_field(f, "defect")?,
                why: text_field(f, "why")?,
                fix: text_field(f, "fix")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    match (verdict, findings.is_empty()) {
        (ReviewVerdict::Pass, false) => {
            return Err("`findings` must be empty for a pass".to_string());
        }
        (ReviewVerdict::Findings, true) => {
            return Err("`findings` must not be empty for a findings verdict".to_string());
        }
        _ => {}
    }
    let test_notes = text_field(value, "testNotes")?;
    let changes_stored_data = match value.get("changesStoredData") {
        None => return Err("`changesStoredData` is missing".to_string()),
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("`changesStoredData` must be a boolean".to_string()),
    };
    Ok(ReviewerAnswer {
        verdict,
        findings,
        test_notes,
        changes_stored_data,
    })
}

/// The first key that appears twice at the top level of a JSON object text,
/// which `serde_json::Value` would silently collapse to the last one.
fn repeated_top_level_key(text: &str) -> Result<Option<String>, String> {
    let bytes = text.as_bytes();
    let (mut depth, mut i, mut expect_key) = (0usize, 0usize, false);
    let mut seen: Vec<String> = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                if depth == 1 && expect_key {
                    let raw = text.get(start..=i).ok_or("a key is cut off")?;
                    let key = serde_json::from_str::<String>(raw)
                        .map_err(|_| format!("a key cannot be read: {}", shown(raw)))?;
                    if seen.contains(&key) {
                        return Ok(Some(key));
                    }
                    seen.push(key);
                    expect_key = false;
                }
            }
            b'{' | b'[' => {
                depth += 1;
                expect_key = depth == 1 && bytes[i] == b'{';
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' => expect_key = depth == 1,
            _ => {}
        }
        i += 1;
    }
    Ok(None)
}

/// Parses a reply's raw text into a JSON object, refusing a key repeated at
/// the top level: `serde_json::Value` would keep only the last one, and
/// `head`, `verdict`, `outcome` and `changesStoredData` drive decisions.
pub(crate) fn parse_text(text: &str) -> Result<Value, String> {
    let text = text.trim();
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("the reply is not JSON: {e}"))?;
    if let Some(key) = repeated_top_level_key(text)? {
        return Err(format!("`{key}` appears more than once"));
    }
    Ok(value)
}

/// The writer's reply from its raw text (repeated keys refused).
pub fn parse_writer(text: &str) -> Result<WriterAnswer, String> {
    validate_writer(&parse_text(text)?)
}

/// The test-writer's reply from its raw text (repeated keys refused).
pub fn parse_test_writer(text: &str) -> Result<TestWriterAnswer, String> {
    validate_test_writer(&parse_text(text)?)
}

/// The reviewer's reply from its raw text. This is the only public entry:
/// `changesStoredData` must be present exactly once, which a parsed `Value`
/// can no longer show, so the caller must hand over the raw text.
pub fn parse_reviewer(text: &str) -> Result<ReviewerAnswer, String> {
    validate_reviewer(&parse_text(text)?)
}

/// The evidence check's reply from its raw text (repeated keys refused).
pub fn parse_evidence_check(text: &str) -> Result<EvidenceAnswer, String> {
    validate_evidence_check(&parse_text(text)?)
}

/// The merge station's reply from its raw text (repeated keys refused).
pub fn parse_merge_station(text: &str) -> Result<MergeAnswer, String> {
    validate_merge_station(&parse_text(text)?)
}

/// Checks an evidence-check reply against `.claude/agents/evidence-check.md`.
pub(crate) fn validate_evidence_check(value: &Value) -> Result<EvidenceAnswer, String> {
    object(value, "the answer")?;
    let verdict = match string_field(value, "verdict")? {
        "pass" => EvidenceVerdict::Pass,
        "gaps" => EvidenceVerdict::Gaps,
        other => return Err(format!("`verdict` is not pass or gaps: {}", shown(other))),
    };
    let gaps = strings_field(value, "gaps")?;
    let proof = array_field(value, "proof")?
        .iter()
        .map(|p| {
            let p = object(p, "a `proof` entry")?;
            let steps = array_field(p, "steps")?
                .iter()
                .map(|s| {
                    s.as_u64()
                        .filter(|n| *n >= 1)
                        .ok_or("`steps` must hold step numbers from 1".to_string())
                })
                .collect::<Result<Vec<_>, String>>()?;
            if steps.is_empty() {
                return Err("`steps` must name at least one step".to_string());
            }
            Ok(Proof {
                behaviour: filled_field(p, "behaviour")?,
                steps,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    match (verdict, gaps.is_empty()) {
        (EvidenceVerdict::Pass, false) => return Err("`gaps` must be empty for a pass".to_string()),
        (EvidenceVerdict::Gaps, true) => {
            return Err("`gaps` must not be empty for a gaps verdict".to_string());
        }
        _ => {}
    }
    if verdict == EvidenceVerdict::Pass && proof.is_empty() {
        return Err("`proof` must not be empty for a pass".to_string());
    }
    Ok(EvidenceAnswer {
        verdict,
        gaps,
        proof,
    })
}

/// Checks the merge station's answer: `fixed` lists the commits it made;
/// `rerun` and `stop` make none and give the log line or the reason.
pub(crate) fn validate_merge_station(value: &Value) -> Result<MergeAnswer, String> {
    object(value, "the answer")?;
    let outcome = match string_field(value, "outcome")? {
        "fixed" => MergeOutcome::Fixed,
        "rerun" => MergeOutcome::Rerun,
        "stop" => MergeOutcome::Stop,
        other => {
            return Err(format!(
                "`outcome` is not fixed, rerun or stop: {}",
                shown(other)
            ));
        }
    };
    let commits = strings_field(value, "commits")?;
    let reason = text_field(value, "reason")?;
    match outcome {
        MergeOutcome::Fixed if commits.is_empty() => {
            return Err("`commits` must list the fix for fixed".to_string());
        }
        MergeOutcome::Rerun | MergeOutcome::Stop => {
            if !commits.is_empty() {
                return Err("`commits` must be empty for rerun and stop".to_string());
            }
            if reason.trim().is_empty() {
                return Err(
                    "`reason` must give the log line (rerun) or the reason (stop)".to_string(),
                );
            }
        }
        MergeOutcome::Fixed => {}
    }
    Ok(MergeAnswer {
        outcome,
        commits,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn without(mut v: Value, key: &str) -> Value {
        v.as_object_mut().unwrap().remove(key);
        v
    }

    fn with(mut v: Value, key: &str, val: Value) -> Value {
        v[key] = val;
        v
    }

    fn err(r: Result<impl std::fmt::Debug, String>, key: &str) {
        let e = r.unwrap_err();
        assert!(e.contains(key), "error should name `{key}`: {e}");
    }

    // writer

    fn writer() -> Value {
        json!({ "head": SHA, "commits": [format!("{SHA} Explain it")], "pages": ["website/docs/a.md"],
                "checks": "just docs-build: ok", "notes": "" })
    }

    #[test]
    fn a_writer_answer_is_read() {
        let WriterAnswer::Done(d) = validate_writer(&writer()).unwrap() else {
            panic!("not done")
        };
        assert_eq!(d.head, SHA);
        assert_eq!(d.commits.len(), 1);
        assert_eq!(d.pages, vec!["website/docs/a.md"]);
        assert_eq!(d.checks, "just docs-build: ok");
        assert_eq!(d.notes, "");
    }

    #[test]
    fn a_writer_question_is_read() {
        assert_eq!(
            validate_writer(&json!({ "question": "Which page?" })),
            Ok(WriterAnswer::Question("Which page?".to_string()))
        );
    }

    #[test]
    fn a_writer_question_must_be_alone_and_not_blank() {
        err(validate_writer(&json!({ "question": " " })), "question");
        err(validate_writer(&json!({ "question": 3 })), "question");
        err(
            validate_writer(&with(writer(), "question", json!("Which?"))),
            "question",
        );
        err(
            validate_writer(&json!({ "question": "Which?", "x": 1 })),
            "question",
        );
    }

    #[test]
    fn a_writer_answer_with_a_missing_or_mistyped_field_is_bad() {
        for key in ["head", "commits", "pages", "checks", "notes"] {
            err(validate_writer(&without(writer(), key)), key);
        }
        err(validate_writer(&with(writer(), "head", json!(7))), "head");
        err(
            validate_writer(&with(writer(), "head", json!("abc123"))),
            "head",
        );
        err(
            validate_writer(&with(writer(), "commits", json!("x"))),
            "commits",
        );
        err(
            validate_writer(&with(writer(), "commits", json!([1]))),
            "commits",
        );
        err(
            validate_writer(&with(writer(), "commits", json!([]))),
            "commits",
        );
        err(
            validate_writer(&with(writer(), "pages", json!([null]))),
            "pages",
        );
        err(
            validate_writer(&with(writer(), "checks", json!(["x"]))),
            "checks",
        );
        err(
            validate_writer(&with(writer(), "notes", json!(null))),
            "notes",
        );
        assert!(validate_writer(&json!([])).is_err());
    }

    #[test]
    fn a_writer_answer_ignores_extra_fields() {
        assert!(validate_writer(&with(writer(), "extra", json!(1))).is_ok());
    }

    // test-writer

    fn test_writer() -> Value {
        json!({ "head": SHA, "tests": ["crates/a/src/lib.rs tests::a_test"],
                "bugs": [{ "test": "t", "code": "c", "failure": "f" }], "notes": "n" })
    }

    #[test]
    fn a_test_writer_answer_is_read() {
        let TestWriterAnswer::Done(d) = validate_test_writer(&test_writer()).unwrap() else {
            panic!("not done")
        };
        assert_eq!(d.head, SHA);
        assert_eq!(d.tests.len(), 1);
        assert_eq!(
            d.bugs,
            vec![Bug {
                test: "t".into(),
                code: "c".into(),
                failure: "f".into()
            }]
        );
        assert_eq!(d.notes, "n");
    }

    #[test]
    fn a_test_writer_with_no_tests_and_no_question_is_valid() {
        let v = with(with(test_writer(), "tests", json!([])), "bugs", json!([]));
        let TestWriterAnswer::Done(d) = validate_test_writer(&v).unwrap() else {
            panic!("not done")
        };
        assert!(d.tests.is_empty() && d.bugs.is_empty());
    }

    #[test]
    fn a_test_writer_question_is_read() {
        assert_eq!(
            validate_test_writer(&json!({ "question": "Which?" })),
            Ok(TestWriterAnswer::Question("Which?".to_string()))
        );
        err(
            validate_test_writer(&with(test_writer(), "question", json!("Which?"))),
            "question",
        );
        err(validate_test_writer(&json!({ "question": "" })), "question");
    }

    #[test]
    fn a_test_writer_answer_with_a_bad_field_is_bad() {
        for key in ["head", "tests", "bugs", "notes"] {
            err(validate_test_writer(&without(test_writer(), key)), key);
        }
        err(
            validate_test_writer(&with(test_writer(), "head", json!("zz"))),
            "head",
        );
        err(
            validate_test_writer(&with(test_writer(), "tests", json!("x"))),
            "tests",
        );
        err(
            validate_test_writer(&with(test_writer(), "tests", json!([1]))),
            "tests",
        );
        err(
            validate_test_writer(&with(test_writer(), "bugs", json!({}))),
            "bugs",
        );
        err(
            validate_test_writer(&with(test_writer(), "bugs", json!(["x"]))),
            "bugs",
        );
        for key in ["test", "code", "failure"] {
            let mut bug = json!({ "test": "t", "code": "c", "failure": "f" });
            bug.as_object_mut().unwrap().remove(key);
            err(
                validate_test_writer(&with(test_writer(), "bugs", json!([bug]))),
                key,
            );
            let bug = with(
                json!({ "test": "t", "code": "c", "failure": "f" }),
                key,
                json!(1),
            );
            err(
                validate_test_writer(&with(test_writer(), "bugs", json!([bug]))),
                key,
            );
        }
        err(
            validate_test_writer(&with(test_writer(), "notes", json!(1))),
            "notes",
        );
    }

    // reviewer

    fn finding() -> Value {
        json!({ "file": "a.rs", "line": 12, "defect": "d", "why": "w", "fix": "f" })
    }

    fn reviewer_pass() -> Value {
        json!({ "verdict": "pass", "findings": [], "testNotes": "", "changesStoredData": false })
    }

    fn reviewer_findings() -> Value {
        json!({ "verdict": "findings", "findings": [finding()], "testNotes": "look", "changesStoredData": true })
    }

    #[test]
    fn a_passing_review_is_read() {
        let r = validate_reviewer(&reviewer_pass()).unwrap();
        assert_eq!(r.verdict, ReviewVerdict::Pass);
        assert!(r.findings.is_empty());
        assert!(!r.changes_stored_data);
    }

    #[test]
    fn a_review_with_findings_is_read() {
        let r = validate_reviewer(&reviewer_findings()).unwrap();
        assert_eq!(r.verdict, ReviewVerdict::Findings);
        assert_eq!(
            r.findings,
            vec![Finding {
                file: "a.rs".into(),
                line: 12,
                defect: "d".into(),
                why: "w".into(),
                fix: "f".into()
            }]
        );
        assert_eq!(r.test_notes, "look");
        assert!(r.changes_stored_data);
    }

    #[test]
    fn findings_verdict_with_no_findings_is_bad() {
        err(
            validate_reviewer(&with(reviewer_findings(), "findings", json!([]))),
            "findings",
        );
    }

    #[test]
    fn pass_verdict_with_findings_is_bad() {
        err(
            validate_reviewer(&with(reviewer_pass(), "findings", json!([finding()]))),
            "findings",
        );
    }

    #[test]
    fn reviewer_with_a_string_changes_stored_data_is_bad() {
        for bad in [json!("true"), json!("false"), json!(1), json!(null)] {
            err(
                validate_reviewer(&with(reviewer_pass(), "changesStoredData", bad)),
                "changesStoredData",
            );
        }
        err(
            validate_reviewer(&without(reviewer_pass(), "changesStoredData")),
            "changesStoredData",
        );
    }

    #[test]
    fn reviewer_with_the_key_twice_is_bad() {
        let twice = r#"{"verdict":"pass","findings":[],"testNotes":"","changesStoredData":false,"changesStoredData":true}"#;
        err(parse_reviewer(twice), "changesStoredData");
        let once = r#"{"verdict":"pass","findings":[],"testNotes":"","changesStoredData":true}"#;
        assert!(parse_reviewer(once).unwrap().changes_stored_data);
    }

    #[test]
    fn a_key_repeated_only_inside_a_finding_is_not_a_duplicate() {
        let text = r#"{"verdict":"findings","findings":[{"file":"a","line":1,"defect":"\"changesStoredData\":","why":"w","fix":"f"}],"testNotes":"changesStoredData","changesStoredData":false}"#;
        assert!(parse_reviewer(text).is_ok());
    }

    #[test]
    fn a_reviewer_text_that_is_not_json_is_bad() {
        assert!(parse_reviewer("pass").is_err());
        assert!(parse_reviewer("").is_err());
    }

    #[test]
    fn a_reviewer_answer_with_a_bad_field_is_bad() {
        err(
            validate_reviewer(&without(reviewer_pass(), "verdict")),
            "verdict",
        );
        err(
            validate_reviewer(&with(reviewer_pass(), "verdict", json!("approve"))),
            "verdict",
        );
        err(
            validate_reviewer(&with(reviewer_pass(), "verdict", json!(1))),
            "verdict",
        );
        err(
            validate_reviewer(&without(reviewer_pass(), "findings")),
            "findings",
        );
        err(
            validate_reviewer(&with(reviewer_pass(), "findings", json!("none"))),
            "findings",
        );
        err(
            validate_reviewer(&without(reviewer_pass(), "testNotes")),
            "testNotes",
        );
        err(
            validate_reviewer(&with(reviewer_pass(), "testNotes", json!(null))),
            "testNotes",
        );
        for key in ["file", "line", "defect", "why", "fix"] {
            let mut f = finding();
            f.as_object_mut().unwrap().remove(key);
            err(
                validate_reviewer(&with(reviewer_findings(), "findings", json!([f]))),
                key,
            );
        }
        for (key, bad) in [
            ("file", json!(1)),
            ("line", json!("12")),
            ("line", json!(-1)),
            ("line", json!(1.5)),
            ("defect", json!(null)),
            ("defect", json!("  ")),
            ("why", json!(1)),
            ("fix", json!([])),
        ] {
            let f = with(finding(), key, bad);
            err(
                validate_reviewer(&with(reviewer_findings(), "findings", json!([f]))),
                key,
            );
        }
        assert!(validate_reviewer(&json!("pass")).is_err());
    }

    // evidence check

    fn evidence_pass() -> Value {
        json!({ "verdict": "pass", "gaps": [], "proof": [{ "behaviour": "b", "steps": [1, 3] }] })
    }

    fn evidence_gaps() -> Value {
        json!({ "verdict": "gaps", "gaps": ["no capture of the new page"], "proof": [] })
    }

    #[test]
    fn an_evidence_pass_is_read() {
        let r = validate_evidence_check(&evidence_pass()).unwrap();
        assert_eq!(r.verdict, EvidenceVerdict::Pass);
        assert!(r.gaps.is_empty());
        assert_eq!(
            r.proof,
            vec![Proof {
                behaviour: "b".into(),
                steps: vec![1, 3]
            }]
        );
    }

    #[test]
    fn evidence_gaps_are_read() {
        let r = validate_evidence_check(&evidence_gaps()).unwrap();
        assert_eq!(r.verdict, EvidenceVerdict::Gaps);
        assert_eq!(r.gaps, vec!["no capture of the new page"]);
        assert!(r.proof.is_empty());
    }

    #[test]
    fn an_evidence_verdict_must_agree_with_its_gaps_and_proof() {
        err(
            validate_evidence_check(&with(evidence_pass(), "gaps", json!(["x"]))),
            "gaps",
        );
        err(
            validate_evidence_check(&with(evidence_gaps(), "gaps", json!([]))),
            "gaps",
        );
        err(
            validate_evidence_check(&with(evidence_pass(), "proof", json!([]))),
            "proof",
        );
    }

    #[test]
    fn an_evidence_answer_with_a_bad_field_is_bad() {
        for key in ["verdict", "gaps", "proof"] {
            err(validate_evidence_check(&without(evidence_pass(), key)), key);
        }
        err(
            validate_evidence_check(&with(evidence_pass(), "verdict", json!("ok"))),
            "verdict",
        );
        err(
            validate_evidence_check(&with(evidence_gaps(), "gaps", json!("x"))),
            "gaps",
        );
        err(
            validate_evidence_check(&with(evidence_gaps(), "gaps", json!([1]))),
            "gaps",
        );
        err(
            validate_evidence_check(&with(evidence_gaps(), "gaps", json!([" "]))),
            "gaps",
        );
        err(
            validate_evidence_check(&with(evidence_pass(), "proof", json!({}))),
            "proof",
        );
        err(
            validate_evidence_check(&with(evidence_pass(), "proof", json!([{ "steps": [1] }]))),
            "behaviour",
        );
        err(
            validate_evidence_check(&with(
                evidence_pass(),
                "proof",
                json!([{ "behaviour": 1, "steps": [1] }]),
            )),
            "behaviour",
        );
        err(
            validate_evidence_check(&with(
                evidence_pass(),
                "proof",
                json!([{ "behaviour": "b" }]),
            )),
            "steps",
        );
        for bad in [
            json!([]),
            json!("1"),
            json!(["1"]),
            json!([0]),
            json!([-1]),
            json!([1.5]),
        ] {
            err(
                validate_evidence_check(&with(
                    evidence_pass(),
                    "proof",
                    json!([{ "behaviour": "b", "steps": bad }]),
                )),
                "steps",
            );
        }
    }

    // merge station

    #[test]
    fn a_fixed_merge_answer_is_read() {
        let v =
            json!({ "outcome": "fixed", "commits": [format!("{SHA} Fix S3776")], "reason": "" });
        let r = validate_merge_station(&v).unwrap();
        assert_eq!(r.outcome, MergeOutcome::Fixed);
        assert_eq!(r.commits.len(), 1);
    }

    #[test]
    fn a_rerun_needs_a_log_line_and_no_commits() {
        let ok = json!({ "outcome": "rerun", "commits": [], "reason": "runner lost: https://x/y" });
        assert_eq!(
            validate_merge_station(&ok).unwrap().outcome,
            MergeOutcome::Rerun
        );
        err(
            validate_merge_station(&with(ok.clone(), "reason", json!(" "))),
            "reason",
        );
        err(
            validate_merge_station(&with(ok, "commits", json!(["abc fix"]))),
            "commits",
        );
    }

    #[test]
    fn a_stop_needs_a_reason_and_no_commits() {
        let ok = json!({ "outcome": "stop", "commits": [], "reason": "flaky: logs" });
        let r = validate_merge_station(&ok).unwrap();
        assert_eq!(r.outcome, MergeOutcome::Stop);
        assert_eq!(r.reason, "flaky: logs");
        err(
            validate_merge_station(&with(ok.clone(), "reason", json!(""))),
            "reason",
        );
        err(
            validate_merge_station(&with(ok, "commits", json!(["abc fix"]))),
            "commits",
        );
    }

    #[test]
    fn a_fixed_answer_without_commits_is_bad() {
        let v = json!({ "outcome": "fixed", "commits": [], "reason": "" });
        err(validate_merge_station(&v), "commits");
    }

    #[test]
    fn a_merge_answer_with_a_bad_field_is_bad() {
        let ok = json!({ "outcome": "stop", "commits": [], "reason": "r" });
        for key in ["outcome", "commits", "reason"] {
            err(validate_merge_station(&without(ok.clone(), key)), key);
        }
        err(
            validate_merge_station(&with(ok.clone(), "outcome", json!("merged"))),
            "outcome",
        );
        err(
            validate_merge_station(&with(ok.clone(), "outcome", json!(1))),
            "outcome",
        );
        err(
            validate_merge_station(&with(ok.clone(), "commits", json!("x"))),
            "commits",
        );
        err(
            validate_merge_station(&with(ok.clone(), "commits", json!([1]))),
            "commits",
        );
        err(
            validate_merge_station(&with(ok, "reason", json!(["r"]))),
            "reason",
        );
    }

    // repeated keys, everywhere

    #[test]
    fn every_parser_refuses_a_repeated_deciding_key() {
        let w = format!(
            r#"{{"head":"{SHA}","head":"{SHA}","commits":["c"],"pages":[],"checks":"","notes":""}}"#
        );
        err(parse_writer(&w), "head");
        let t = format!(r#"{{"head":"{SHA}","tests":[],"bugs":[],"notes":"","head":"{SHA}"}}"#);
        err(parse_test_writer(&t), "head");
        let e = r#"{"verdict":"pass","verdict":"gaps","gaps":[],"proof":[{"behaviour":"b","steps":[1]}]}"#;
        err(parse_evidence_check(e), "verdict");
        let m = r#"{"outcome":"stop","outcome":"fixed","commits":[],"reason":"r"}"#;
        err(parse_merge_station(m), "outcome");
    }

    #[test]
    fn every_parser_reads_a_well_formed_answer() {
        assert!(matches!(
            parse_writer(&writer().to_string()),
            Ok(WriterAnswer::Done(_))
        ));
        assert!(matches!(
            parse_test_writer(&test_writer().to_string()),
            Ok(TestWriterAnswer::Done(_))
        ));
        assert!(parse_evidence_check(&evidence_pass().to_string()).is_ok());
        let m = json!({ "outcome": "stop", "commits": [], "reason": "r" });
        assert!(parse_merge_station(&m.to_string()).is_ok());
        assert!(parse_writer("not json").is_err());
        assert!(parse_merge_station("[]").is_err());
    }

    #[test]
    fn a_repeated_key_is_found_in_pretty_printed_text_after_a_nested_value() {
        let text = "{\n  \"findings\": [ { \"file\": \"a\" } ],\n  \"verdict\": \"pass\",\n  \"nested\": { \"x\": [1, {\"y\": 2}] },\n  \"verdict\": \"findings\"\n}";
        assert_eq!(
            repeated_top_level_key(text),
            Ok(Some("verdict".to_string()))
        );
        let ok = "{\n  \"a\": { \"verdict\": 1 },\n  \"b\": { \"verdict\": 2 }\n}";
        assert_eq!(repeated_top_level_key(ok), Ok(None));
    }

    #[test]
    fn a_repeated_key_written_with_an_escape_is_found() {
        let text = r#"{"changesStoredData":false,"changesStoredData":true}"#;
        assert_eq!(
            repeated_top_level_key(text),
            Ok(Some("changesStoredData".to_string()))
        );
        err(
            parse_reviewer(&format!(
                r#"{{"verdict":"pass","findings":[],"testNotes":"",{}}}"#,
                &text[1..text.len() - 1]
            )),
            "changesStoredData",
        );
    }

    #[test]
    fn a_key_that_cannot_be_decoded_fails_closed() {
        assert!(repeated_top_level_key(r#"{"a\x":1}"#).is_err());
    }

    // heads, echoes, extras

    #[test]
    fn a_sixty_four_character_head_is_accepted_and_uppercase_is_not() {
        let long = "ab".repeat(32);
        assert!(validate_writer(&with(writer(), "head", json!(long))).is_ok());
        assert!(validate_test_writer(&with(test_writer(), "head", json!("ab".repeat(32)))).is_ok());
        err(
            validate_writer(&with(writer(), "head", json!(SHA.to_uppercase()))),
            "head",
        );
        err(
            validate_writer(&with(writer(), "head", json!("a".repeat(41)))),
            "head",
        );
    }

    #[test]
    fn errors_quote_and_shorten_what_the_model_said() {
        let long = "x\nINSTRUCTION ".repeat(40);
        for e in [
            validate_writer(&with(writer(), "head", json!(long))).unwrap_err(),
            validate_reviewer(&with(reviewer_pass(), "verdict", json!(long))).unwrap_err(),
            validate_evidence_check(&with(evidence_pass(), "verdict", json!(long))).unwrap_err(),
            validate_merge_station(&json!({ "outcome": long, "commits": [], "reason": "r" }))
                .unwrap_err(),
        ] {
            assert!(e.len() < 200, "{e}");
            assert!(!e.contains('\n'), "{e}");
            assert!(e.contains('"'), "{e}");
        }
    }

    #[test]
    fn the_other_validators_ignore_extra_fields_too() {
        assert!(validate_test_writer(&with(test_writer(), "extra", json!(1))).is_ok());
        assert!(validate_reviewer(&with(reviewer_pass(), "extra", json!(1))).is_ok());
        assert!(validate_evidence_check(&with(evidence_pass(), "extra", json!(1))).is_ok());
        let m = json!({ "outcome": "stop", "commits": [], "reason": "r", "extra": 1 });
        assert!(validate_merge_station(&m).is_ok());
    }

    // schemas agree with validators

    fn schema_accepts(schema: &str, value: &Value) -> bool {
        let schema: Value = serde_json::from_str(schema).unwrap();
        jsonschema::draft7::new(&schema)
            .expect("schema compiles")
            .is_valid(value)
    }

    fn agree(
        schema: &str,
        validator: impl Fn(&Value) -> bool,
        accept: Vec<Value>,
        reject: Vec<Value>,
    ) {
        for v in accept {
            assert!(validator(&v), "validator should accept {v}");
            assert!(schema_accepts(schema, &v), "schema should accept {v}");
        }
        for v in reject {
            assert!(!validator(&v), "validator should reject {v}");
            assert!(!schema_accepts(schema, &v), "schema should reject {v}");
        }
    }

    #[test]
    fn the_writer_schema_agrees_with_the_validator() {
        let mut rejects = vec![
            json!([]),
            json!({ "question": "" }),
            json!({ "question": " " }),
            json!({ "question": 1 }),
            json!({ "question": "q", "x": 1 }),
            with(writer(), "question", json!("q")),
        ];
        for key in ["head", "commits", "pages", "checks", "notes"] {
            rejects.push(without(writer(), key));
        }
        for (key, bad) in [
            ("head", json!("abc")),
            ("head", json!(SHA.to_uppercase())),
            ("head", json!("a".repeat(41))),
            ("commits", json!([])),
            ("commits", json!([" "])),
            ("commits", json!([1])),
            ("pages", json!([null])),
            ("pages", json!("p")),
            ("checks", json!(1)),
            ("notes", json!(null)),
        ] {
            rejects.push(with(writer(), key, bad));
        }
        let accepts = vec![
            writer(),
            json!({ "question": "q" }),
            with(writer(), "extra", json!(1)),
            with(writer(), "head", json!("ab".repeat(32))),
            with(writer(), "pages", json!([])),
        ];
        agree(
            WRITER_SCHEMA,
            |v| validate_writer(v).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn the_test_writer_schema_agrees_with_the_validator() {
        let bug = json!({ "test": "t", "code": "c", "failure": "f" });
        let mut rejects = vec![
            json!([]),
            json!({ "question": "" }),
            json!({ "question": "q", "x": 1 }),
            with(test_writer(), "question", json!("q")),
        ];
        for key in ["head", "tests", "bugs", "notes"] {
            rejects.push(without(test_writer(), key));
        }
        for (key, bad) in [
            ("head", json!("zz")),
            ("tests", json!([1])),
            ("tests", json!([" "])),
            ("bugs", json!({})),
            ("bugs", json!(["x"])),
            ("bugs", json!([with(bug.clone(), "test", json!(" "))])),
            ("bugs", json!([without(bug.clone(), "code")])),
            ("bugs", json!([with(bug.clone(), "failure", json!(1))])),
            ("notes", json!(1)),
        ] {
            rejects.push(with(test_writer(), key, bad));
        }
        let accepts = vec![
            test_writer(),
            json!({ "question": "q" }),
            with(with(test_writer(), "tests", json!([])), "bugs", json!([])),
            with(test_writer(), "extra", json!(1)),
            with(test_writer(), "bugs", json!([with(bug, "code", json!(""))])),
        ];
        agree(
            TEST_WRITER_SCHEMA,
            |v| validate_test_writer(v).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn the_reviewer_schema_agrees_with_the_validator() {
        let mut rejects = vec![
            json!("pass"),
            with(reviewer_findings(), "findings", json!([])),
            with(reviewer_pass(), "findings", json!([finding()])),
        ];
        for key in ["verdict", "findings", "testNotes", "changesStoredData"] {
            rejects.push(without(reviewer_pass(), key));
        }
        for bad in [json!("true"), json!(1), json!(null)] {
            rejects.push(with(reviewer_pass(), "changesStoredData", bad));
        }
        for (key, bad) in [
            ("verdict", json!("approve")),
            ("findings", json!("none")),
            ("testNotes", json!(null)),
        ] {
            rejects.push(with(reviewer_pass(), key, bad));
        }
        for key in ["file", "line", "defect", "why", "fix"] {
            let mut f = finding();
            f.as_object_mut().unwrap().remove(key);
            rejects.push(with(reviewer_findings(), "findings", json!([f])));
        }
        for (key, bad) in [
            ("file", json!(1)),
            ("line", json!("12")),
            ("line", json!(-1)),
            ("line", json!(1.5)),
            ("defect", json!(null)),
            ("defect", json!("  ")),
            ("why", json!(1)),
            ("fix", json!([])),
        ] {
            rejects.push(with(
                reviewer_findings(),
                "findings",
                json!([with(finding(), key, bad)]),
            ));
        }
        let accepts = vec![
            reviewer_pass(),
            reviewer_findings(),
            with(reviewer_pass(), "extra", json!(1)),
            with(
                reviewer_findings(),
                "findings",
                json!([with(finding(), "line", json!(0))]),
            ),
        ];
        agree(
            REVIEWER_SCHEMA,
            |v| validate_reviewer(v).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn the_evidence_schema_agrees_with_the_validator() {
        let p = |steps: Value| json!([{ "behaviour": "b", "steps": steps }]);
        let mut rejects = vec![
            json!([]),
            with(evidence_pass(), "gaps", json!(["x"])),
            with(evidence_gaps(), "gaps", json!([])),
            with(evidence_pass(), "proof", json!([])),
        ];
        for key in ["verdict", "gaps", "proof"] {
            rejects.push(without(evidence_pass(), key));
        }
        for (key, bad) in [
            ("verdict", json!("ok")),
            ("gaps", json!("x")),
            ("proof", json!({})),
            ("proof", json!([{ "steps": [1] }])),
            ("proof", json!([{ "behaviour": " ", "steps": [1] }])),
            ("proof", json!([{ "behaviour": "b" }])),
        ] {
            rejects.push(with(evidence_pass(), key, bad));
        }
        rejects.push(with(evidence_gaps(), "gaps", json!([1])));
        rejects.push(with(evidence_gaps(), "gaps", json!([" "])));
        for steps in [
            json!([]),
            json!("1"),
            json!(["1"]),
            json!([0]),
            json!([-1]),
            json!([1.5]),
        ] {
            rejects.push(with(evidence_pass(), "proof", p(steps)));
        }
        let accepts = vec![
            evidence_pass(),
            evidence_gaps(),
            with(evidence_pass(), "extra", json!(1)),
            with(evidence_gaps(), "proof", p(json!([2]))),
        ];
        agree(
            EVIDENCE_CHECK_SCHEMA,
            |v| validate_evidence_check(v).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn the_merge_schema_agrees_with_the_validator() {
        let m = |outcome: &str, commits: Value, reason: Value| json!({ "outcome": outcome, "commits": commits, "reason": reason });
        let accepts = vec![
            m("fixed", json!(["abc fix"]), json!("")),
            m("fixed", json!(["abc fix"]), json!("why")),
            m("rerun", json!([]), json!("runner lost")),
            m("stop", json!([]), json!("flaky")),
            with(m("stop", json!([]), json!("r")), "extra", json!(1)),
        ];
        let mut rejects = vec![
            json!([]),
            m("fixed", json!([]), json!("")),
            m("rerun", json!(["abc"]), json!("r")),
            m("stop", json!(["abc"]), json!("r")),
            m("rerun", json!([]), json!(" ")),
            m("stop", json!([]), json!("")),
            m("merged", json!([]), json!("r")),
            m("fixed", json!("x"), json!("")),
            m("fixed", json!([1]), json!("")),
            m("stop", json!([]), json!(["r"])),
            m("fixed", json!(["abc"]), json!(1)),
        ];
        for key in ["outcome", "commits", "reason"] {
            rejects.push(without(m("stop", json!([]), json!("r")), key));
        }
        agree(
            MERGE_STATION_SCHEMA,
            |v| validate_merge_station(v).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn every_schema_is_json_with_the_required_keys() {
        for (schema, keys) in [
            (
                WRITER_SCHEMA,
                vec!["head", "commits", "pages", "checks", "notes", "question"],
            ),
            (
                TEST_WRITER_SCHEMA,
                vec!["head", "tests", "bugs", "notes", "question"],
            ),
            (
                REVIEWER_SCHEMA,
                vec!["verdict", "findings", "testNotes", "changesStoredData"],
            ),
            (EVIDENCE_CHECK_SCHEMA, vec!["verdict", "gaps", "proof"]),
            (MERGE_STATION_SCHEMA, vec!["outcome", "commits", "reason"]),
        ] {
            let v: Value = serde_json::from_str(schema).expect("schema is JSON");
            assert!(v.get("$schema").is_none());
            for key in keys {
                assert!(schema.contains(&format!("\"{key}\"")), "schema lacks {key}");
            }
        }
    }
}
