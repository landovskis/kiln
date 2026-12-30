//! The feature stations' answers, checked in code. Each station replies with one JSON object
//! (`factory/cityloom/agents/{feature,feature-review,breakdown}.md`); `parse_feature`, `parse_review` and `parse_breakdown` read
//! it from the raw text (a key repeated at the top level is refused), and the `*_SCHEMA`s state the same shapes for
//! `--json-schema`. The schema and its parser agree, which the tests below hold them to.

use kiln_core::record::Verdict;
use serde::Serialize;
use serde_json::Value;

use crate::implement::answers::{filled_field, object, parse_text, shown, strings_field, text_field};

/// What the `feature` station answered: questions for the requester, that it needs none, or the document it was asked to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureAnswer {
    /// One or more questions, each non-blank.
    Questions(Vec<String>),
    /// The request is clear enough: no question is left.
    Ready,
    /// A PRD, a specification or a revision, as Markdown; never blank.
    Document(String),
}

/// What the `feature_review` station answered: the verdict and, for `Findings`, what to fix (at least one); none for `Pass`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewAnswer {
    pub verdict: Verdict,
    pub findings: Vec<String>,
}

/// One task of a breakdown: every field is non-blank. Written as JSON it has the shape it is read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSpec {
    pub title: String,
    pub description: String,
    pub acceptance: String,
    /// Why the task can be built and checked without the others.
    pub independence: String,
}

/// What the `breakdown` station answered: at least one task; they are built and merged in any order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakdownAnswer {
    pub tasks: Vec<TaskSpec>,
}

/// `--json-schema` for the `feature` station: exactly one of `questions`, `ready` (true) and `document`, and no other key.
pub const FEATURE_SCHEMA: &str = r#"{
  "type": "object",
  "minProperties": 1,
  "maxProperties": 1,
  "additionalProperties": false,
  "properties": {
    "questions": { "type": "array", "minItems": 1, "items": { "type": "string", "pattern": "\\S" } },
    "ready": { "const": true },
    "document": { "type": "string", "pattern": "\\S" }
  }
}"#;

/// `--json-schema` for the `feature_review` station: a verdict, and findings that are empty for a pass and not for the other.
pub const REVIEW_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["verdict", "findings"],
  "properties": {
    "verdict": { "type": "string", "enum": ["pass", "findings"] },
    "findings": { "type": "array", "items": { "type": "string", "pattern": "\\S" } }
  },
  "allOf": [
    {
      "if": { "properties": { "verdict": { "const": "pass" } } },
      "then": { "properties": { "findings": { "maxItems": 0 } } },
      "else": { "properties": { "findings": { "minItems": 1 } } }
    }
  ]
}"#;

/// `--json-schema` for the `breakdown` station.
pub const BREAKDOWN_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["tasks"],
  "properties": {
    "tasks": {
      "type": "array",
      "minItems": 1,
      "items": {
        "type": "object",
        "required": ["title", "description", "acceptance", "independence"],
        "properties": {
          "title": { "type": "string", "pattern": "\\S" },
          "description": { "type": "string", "pattern": "\\S" },
          "acceptance": { "type": "string", "pattern": "\\S" },
          "independence": { "type": "string", "pattern": "\\S" }
        }
      }
    }
  }
}"#;

fn validate_feature(value: &Value) -> Result<FeatureAnswer, String> {
    let map = object(value, "the answer")?.as_object().ok_or("the answer must be a JSON object")?;
    if map.len() != 1 {
        return Err(format!("the answer must be exactly one of `questions`, `ready` and `document`, and nothing else: it has {} keys", map.len()));
    }
    if value.get("questions").is_some() {
        let questions = strings_field(value, "questions")?;
        if questions.is_empty() {
            return Err("`questions` must not be empty".to_string());
        }
        return Ok(FeatureAnswer::Questions(questions));
    }
    if let Some(ready) = value.get("ready") {
        return if ready == &Value::Bool(true) { Ok(FeatureAnswer::Ready) } else { Err(format!("`ready` must be true: {}", shown(&ready.to_string()))) };
    }
    if value.get("document").is_some() {
        return filled_field(value, "document").map(FeatureAnswer::Document);
    }
    Err("the answer must be one of `questions`, `ready` and `document`".to_string())
}

fn validate_review(value: &Value) -> Result<ReviewAnswer, String> {
    object(value, "the answer")?;
    let verdict = match text_field(value, "verdict")?.as_str() {
        "pass" => Verdict::Pass,
        "findings" => Verdict::Findings,
        other => return Err(format!("`verdict` is not pass or findings: {}", shown(other))),
    };
    let findings = strings_field(value, "findings")?;
    match (verdict, findings.is_empty()) {
        (Verdict::Pass, false) => Err("`findings` must be empty for a pass".to_string()),
        (Verdict::Findings, true) => Err("`findings` must not be empty for a findings verdict".to_string()),
        _ => Ok(ReviewAnswer { verdict, findings }),
    }
}

fn validate_breakdown(value: &Value) -> Result<BreakdownAnswer, String> {
    object(value, "the answer")?;
    let list = match value.get("tasks") {
        None => return Err("`tasks` is missing".to_string()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err("`tasks` must be an array".to_string()),
    };
    if list.is_empty() {
        return Err("`tasks` must not be empty".to_string());
    }
    let tasks = list
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let at = |e: String| format!("`tasks` entry {}: {e}", i + 1);
            let item = object(item, "a `tasks` entry").map_err(at)?;
            Ok(TaskSpec {
                title: filled_field(item, "title").map_err(at)?,
                description: filled_field(item, "description").map_err(at)?,
                acceptance: filled_field(item, "acceptance").map_err(at)?,
                independence: filled_field(item, "independence").map_err(at)?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(BreakdownAnswer { tasks })
}

/// The `feature` station's reply from its raw text (repeated keys refused).
pub fn parse_feature(text: &str) -> Result<FeatureAnswer, String> {
    validate_feature(&parse_text(text)?)
}

/// The `feature_review` station's reply from its raw text (repeated keys refused).
pub fn parse_review(text: &str) -> Result<ReviewAnswer, String> {
    validate_review(&parse_text(text)?)
}

/// The `breakdown` station's reply from its raw text (repeated keys refused).
pub fn parse_breakdown(text: &str) -> Result<BreakdownAnswer, String> {
    validate_breakdown(&parse_text(text)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::record::Verdict;
    use serde_json::{Value, json};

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

    fn schema_accepts(schema: &str, value: &Value) -> bool {
        let schema: Value = serde_json::from_str(schema).unwrap();
        jsonschema::draft7::new(&schema).expect("schema compiles").is_valid(value)
    }

    fn agree(schema: &str, validator: impl Fn(&Value) -> bool, accept: Vec<Value>, reject: Vec<Value>) {
        for v in accept {
            assert!(validator(&v), "validator should accept {v}");
            assert!(schema_accepts(schema, &v), "schema should accept {v}");
        }
        for v in reject {
            assert!(!validator(&v), "validator should reject {v}");
            assert!(!schema_accepts(schema, &v), "schema should reject {v}");
        }
    }

    // the feature station

    #[test]
    fn a_feature_answer_is_read_in_each_of_its_three_forms() {
        assert_eq!(parse_feature(r#"{"questions":["Who?","When?"]}"#), Ok(FeatureAnswer::Questions(vec!["Who?".into(), "When?".into()])));
        assert_eq!(parse_feature(r#"{"ready":true}"#), Ok(FeatureAnswer::Ready));
        assert_eq!(parse_feature(r##"{"document":"# PRD\nText"}"##), Ok(FeatureAnswer::Document("# PRD\nText".into())));
    }

    #[test]
    fn a_reply_with_two_of_questions_ready_document_is_refused() {
        for text in [
            r#"{"questions":["Who?"],"ready":true}"#,
            r#"{"questions":["Who?"],"document":"text"}"#,
            r#"{"ready":true,"document":"text"}"#,
            r#"{"questions":["Who?"],"ready":true,"document":"text"}"#,
        ] {
            assert!(parse_feature(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_reply_with_none_of_them_is_refused() {
        for text in ["{}", r#"{"verdict":"pass"}"#, "[]", "null", "not json"] {
            assert!(parse_feature(text).is_err(), "{text}");
        }
    }

    #[test]
    fn an_empty_document_is_refused() {
        err(parse_feature(r#"{"document":""}"#), "document");
        err(parse_feature(r#"{"document":" \n\t "}"#), "document");
        err(parse_feature(r#"{"document":7}"#), "document");
    }

    #[test]
    fn questions_must_be_a_list_of_filled_strings() {
        err(parse_feature(r#"{"questions":[]}"#), "questions");
        err(parse_feature(r#"{"questions":[" "]}"#), "questions");
        err(parse_feature(r#"{"questions":[1]}"#), "questions");
        err(parse_feature(r#"{"questions":"Who?"}"#), "questions");
    }

    #[test]
    fn ready_means_true_and_nothing_else() {
        for text in [r#"{"ready":false}"#, r#"{"ready":"true"}"#, r#"{"ready":1}"#, r#"{"ready":null}"#] {
            err(parse_feature(text), "ready");
        }
    }

    #[test]
    fn a_repeated_top_level_key_is_refused() {
        err(parse_feature(r#"{"ready":true,"ready":true}"#), "ready");
        err(parse_feature(r#"{"document":"a","document":"b"}"#), "document");
        err(parse_review(r#"{"verdict":"pass","verdict":"findings","findings":[]}"#), "verdict");
        err(parse_breakdown(r#"{"tasks":[],"tasks":[]}"#), "tasks");
    }

    #[test]
    fn the_feature_schema_agrees_with_its_validator() {
        let rejects = vec![
            json!([]),
            json!("text"),
            json!({}),
            json!({ "questions": [] }),
            json!({ "questions": [" "] }),
            json!({ "questions": [1] }),
            json!({ "questions": "Who?" }),
            json!({ "ready": false }),
            json!({ "ready": "true" }),
            json!({ "ready": null }),
            json!({ "document": "" }),
            json!({ "document": " \n " }),
            json!({ "document": 1 }),
            json!({ "document": null }),
            json!({ "questions": ["Who?"], "ready": true }),
            json!({ "questions": ["Who?"], "document": "text" }),
            json!({ "ready": true, "document": "text" }),
            json!({ "questions": ["Who?"], "ready": true, "document": "text" }),
            // A form with anything beside it is not the form: the reply is the one key and nothing else.
            json!({ "extra": 1 }),
            json!({ "document": "# PRD", "extra": 1 }),
            json!({ "ready": true, "notes": "x" }),
            json!({ "questions": ["Who?"], "ready": null }),
        ];
        let accepts =
            vec![json!({ "questions": ["Who?"] }), json!({ "questions": ["Who?", "When?"] }), json!({ "ready": true }), json!({ "document": "# PRD" })];
        agree(FEATURE_SCHEMA, |v| parse_feature(&v.to_string()).is_ok(), accepts, rejects);
    }

    // the review station

    fn review_pass() -> Value {
        json!({ "verdict": "pass", "findings": [] })
    }

    fn review_findings() -> Value {
        json!({ "verdict": "findings", "findings": ["The goal is not measurable.", "No user is named."] })
    }

    #[test]
    fn a_review_answer_is_read() {
        assert_eq!(parse_review(&review_pass().to_string()), Ok(ReviewAnswer { verdict: Verdict::Pass, findings: vec![] }));
        assert_eq!(
            parse_review(&review_findings().to_string()),
            Ok(ReviewAnswer { verdict: Verdict::Findings, findings: vec!["The goal is not measurable.".into(), "No user is named.".into()] })
        );
    }

    #[test]
    fn a_pass_with_findings_and_findings_without_any_are_refused() {
        err(parse_review(&with(review_pass(), "findings", json!(["x"])).to_string()), "findings");
        err(parse_review(&with(review_findings(), "findings", json!([])).to_string()), "findings");
    }

    #[test]
    fn a_review_with_a_bad_field_is_refused() {
        for key in ["verdict", "findings"] {
            err(parse_review(&without(review_pass(), key).to_string()), key);
        }
        err(parse_review(&with(review_pass(), "verdict", json!("approve")).to_string()), "verdict");
        err(parse_review(&with(review_pass(), "verdict", json!(1)).to_string()), "verdict");
        err(parse_review(&with(review_findings(), "findings", json!([" "])).to_string()), "findings");
        err(parse_review(&with(review_findings(), "findings", json!([1])).to_string()), "findings");
        err(parse_review(&with(review_findings(), "findings", json!("none")).to_string()), "findings");
        assert!(parse_review("[]").is_err());
    }

    #[test]
    fn the_review_schema_agrees_with_its_validator() {
        let mut rejects =
            vec![json!([]), json!("pass"), json!({}), with(review_pass(), "findings", json!(["x"])), with(review_findings(), "findings", json!([]))];
        for key in ["verdict", "findings"] {
            rejects.push(without(review_pass(), key));
        }
        for (key, bad) in [("verdict", json!("approve")), ("verdict", json!(null)), ("findings", json!("none")), ("findings", json!(null))] {
            rejects.push(with(review_pass(), key, bad));
        }
        for bad in [json!([" "]), json!([1]), json!([null]), json!(["ok", ""])] {
            rejects.push(with(review_findings(), "findings", bad));
        }
        let accepts = vec![review_pass(), review_findings(), with(review_pass(), "extra", json!(1)), with(review_findings(), "findings", json!(["one"]))];
        agree(REVIEW_SCHEMA, |v| parse_review(&v.to_string()).is_ok(), accepts, rejects);
    }

    // the breakdown station

    fn task() -> Value {
        json!({ "title": "Add the map layer", "description": "Draw the stops.", "acceptance": "The stops show.", "independence": "Touches only the map." })
    }

    fn breakdown() -> Value {
        json!({ "tasks": [task(), with(task(), "title", json!("Add the legend"))] })
    }

    #[test]
    fn a_breakdown_is_read_in_order() {
        let BreakdownAnswer { tasks } = parse_breakdown(&breakdown().to_string()).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(
            tasks[0],
            TaskSpec {
                title: "Add the map layer".into(),
                description: "Draw the stops.".into(),
                acceptance: "The stops show.".into(),
                independence: "Touches only the map.".into()
            }
        );
        assert_eq!(tasks[1].title, "Add the legend");
    }

    #[test]
    fn a_breakdown_task_with_a_blank_title_is_refused() {
        for title in [json!(""), json!("  \n"), json!(null), json!(3)] {
            err(parse_breakdown(&json!({ "tasks": [with(task(), "title", title)] }).to_string()), "title");
        }
    }

    #[test]
    fn a_breakdown_task_without_the_other_fields_is_refused() {
        for key in ["description", "acceptance", "independence"] {
            err(parse_breakdown(&json!({ "tasks": [without(task(), key)] }).to_string()), key);
            err(parse_breakdown(&json!({ "tasks": [with(task(), key, json!(" "))] }).to_string()), key);
            err(parse_breakdown(&json!({ "tasks": [with(task(), key, json!(1))] }).to_string()), key);
        }
        err(parse_breakdown(&json!({ "tasks": ["a task"] }).to_string()), "tasks");
    }

    #[test]
    fn a_breakdown_with_no_tasks_is_refused() {
        err(parse_breakdown(r#"{"tasks":[]}"#), "tasks");
        err(parse_breakdown("{}"), "tasks");
        err(parse_breakdown(r#"{"tasks":"x"}"#), "tasks");
    }

    #[test]
    fn the_breakdown_schema_agrees_with_its_validator() {
        let mut rejects = vec![json!([]), json!({}), json!({ "tasks": [] }), json!({ "tasks": "x" }), json!({ "tasks": ["x"] }), json!({ "tasks": [{}] })];
        for key in ["title", "description", "acceptance", "independence"] {
            rejects.push(json!({ "tasks": [without(task(), key)] }));
            rejects.push(json!({ "tasks": [with(task(), key, json!(""))] }));
            rejects.push(json!({ "tasks": [with(task(), key, json!(" \n "))] }));
            rejects.push(json!({ "tasks": [with(task(), key, json!(1))] }));
            rejects.push(json!({ "tasks": [task(), with(task(), key, json!(null))] }));
        }
        let accepts = vec![breakdown(), json!({ "tasks": [task()] }), json!({ "tasks": [with(task(), "extra", json!(1))], "extra": 1 })];
        agree(BREAKDOWN_SCHEMA, |v| parse_breakdown(&v.to_string()).is_ok(), accepts, rejects);
    }
}
