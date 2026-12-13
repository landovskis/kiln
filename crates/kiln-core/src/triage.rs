//! The triage station's result, checked in code. The agent replies with one
//! JSON object (`.claude/agents/triage.md`, **Report**); `validate` is the
//! authority, and `TRIAGE_SCHEMA` states the same rules for `--json-schema`.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Feasible,
    NeedsReview,
    NeedsSetup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Code,
    Docs,
    Tests,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageResult {
    pub verdict: Verdict,
    pub flow: Flow,
    pub how_to_build: String,
    pub how_to_test: String,
    pub how_to_exercise: String,
    pub question: Option<String>,
}

/// The schema handed to `--json-schema`: the same rules as `validate`, in
/// plain draft-07 (no `$schema` key).
pub const TRIAGE_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["verdict", "flow", "howToBuild", "howToTest", "howToExercise"],
  "properties": {
    "verdict": { "type": "string", "enum": ["feasible", "needs-review", "needs-setup"] },
    "flow": { "type": "string", "enum": ["code", "docs", "tests"] },
    "howToBuild": { "type": "string" },
    "howToTest": { "type": "string" },
    "howToExercise": { "type": "string" },
    "question": { "type": "string" }
  },
  "allOf": [
    {
      "if": { "properties": { "verdict": { "enum": ["needs-review", "needs-setup"] } } },
      "then": {
        "required": ["question"],
        "properties": { "question": { "type": "string", "pattern": "\\S" } }
      }
    }
  ]
}"#;

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    match value.get(key) {
        None => Err(format!("`{key}` is missing")),
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// Checks a triage reply against the rules in `.claude/agents/triage.md`,
/// naming the first problem. Extra fields are ignored.
pub fn validate(value: &Value) -> Result<TriageResult, String> {
    if !value.is_object() {
        return Err("the result must be a JSON object".to_string());
    }
    let verdict = match string_field(value, "verdict")? {
        "feasible" => Verdict::Feasible,
        "needs-review" => Verdict::NeedsReview,
        "needs-setup" => Verdict::NeedsSetup,
        other => {
            return Err(format!(
                "`verdict` is not feasible, needs-review or needs-setup: {other}"
            ));
        }
    };
    let flow = match string_field(value, "flow")? {
        "code" => Flow::Code,
        "docs" => Flow::Docs,
        "tests" => Flow::Tests,
        other => return Err(format!("`flow` is not code, docs or tests: {other}")),
    };
    let how_to_build = string_field(value, "howToBuild")?.to_string();
    let how_to_test = string_field(value, "howToTest")?.to_string();
    let how_to_exercise = string_field(value, "howToExercise")?.to_string();
    let question = match value.get("question") {
        None => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("`question` must be a string".to_string()),
    };
    if verdict != Verdict::Feasible && question.is_none() {
        return Err(
            "`question` is required and must not be empty for needs-review and needs-setup"
                .to_string(),
        );
    }
    Ok(TriageResult {
        verdict,
        flow,
        how_to_build,
        how_to_test,
        how_to_exercise,
        question,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn base(verdict: &str) -> Value {
        json!({
            "verdict": verdict, "flow": "code",
            "howToBuild": "b", "howToTest": "t", "howToExercise": "e"
        })
    }

    fn with(mut v: Value, key: &str, val: Value) -> Value {
        v[key] = val;
        v
    }

    #[test]
    fn feasible_needs_no_question() {
        let r = validate(&base("feasible")).unwrap();
        assert_eq!(r.verdict, Verdict::Feasible);
        assert_eq!(r.flow, Flow::Code);
        assert_eq!(r.how_to_build, "b");
        assert_eq!(r.how_to_test, "t");
        assert_eq!(r.how_to_exercise, "e");
        assert_eq!(r.question, None);
        let empty = validate(&with(base("feasible"), "question", json!(""))).unwrap();
        assert_eq!(empty.question, None);
    }

    #[test]
    fn needs_review_without_a_question_is_invalid() {
        for q in [None, Some(""), Some("  \n")] {
            let v = match q {
                Some(q) => with(base("needs-review"), "question", json!(q)),
                None => base("needs-review"),
            };
            let e = validate(&v).unwrap_err();
            assert!(e.contains("question"), "{e}");
        }
        let ok = validate(&with(base("needs-review"), "question", json!("Which?"))).unwrap();
        assert_eq!(ok.verdict, Verdict::NeedsReview);
        assert_eq!(ok.question.as_deref(), Some("Which?"));
    }

    #[test]
    fn needs_setup_without_a_question_is_invalid() {
        for q in [None, Some(""), Some(" ")] {
            let v = match q {
                Some(q) => with(base("needs-setup"), "question", json!(q)),
                None => base("needs-setup"),
            };
            assert!(validate(&v).unwrap_err().contains("question"));
        }
        let ok = validate(&with(
            base("needs-setup"),
            "question",
            json!("run is blank"),
        ))
        .unwrap();
        assert_eq!(ok.verdict, Verdict::NeedsSetup);
    }

    #[test]
    fn an_unknown_flow_or_verdict_is_invalid() {
        assert!(
            validate(&with(base("feasible"), "flow", json!("deploy")))
                .unwrap_err()
                .contains("flow")
        );
        assert!(validate(&with(base("feasible"), "flow", json!("Code"))).is_err());
        assert!(
            validate(&base("needs_review"))
                .unwrap_err()
                .contains("verdict")
        );
        assert!(validate(&base("Feasible")).is_err());
        for (f, want) in [
            ("code", Flow::Code),
            ("docs", Flow::Docs),
            ("tests", Flow::Tests),
        ] {
            assert_eq!(
                validate(&with(base("feasible"), "flow", json!(f)))
                    .unwrap()
                    .flow,
                want
            );
        }
    }

    #[test]
    fn flow_is_required_for_every_verdict() {
        for verdict in ["feasible", "needs-review", "needs-setup"] {
            let mut v = with(base(verdict), "question", json!("q?"));
            v.as_object_mut().unwrap().remove("flow");
            assert!(validate(&v).unwrap_err().contains("flow"), "{verdict}");
        }
    }

    #[test]
    fn extra_fields_are_ignored_but_wrong_types_are_invalid() {
        assert!(validate(&with(base("feasible"), "confidence", json!(0.9))).is_ok());
        assert!(validate(&json!([1])).is_err());
        for key in [
            "verdict",
            "flow",
            "howToBuild",
            "howToTest",
            "howToExercise",
        ] {
            assert!(
                validate(&with(base("feasible"), key, json!(3)))
                    .unwrap_err()
                    .contains(key),
                "{key}"
            );
            let mut v = base("feasible");
            v.as_object_mut().unwrap().remove(key);
            assert!(validate(&v).unwrap_err().contains(key), "missing {key}");
        }
        assert!(
            validate(&with(base("feasible"), "question", json!(3)))
                .unwrap_err()
                .contains("question")
        );
        assert!(validate(&with(base("feasible"), "question", Value::Null)).is_err());
    }

    /// A minimal checker over the schema's own structure: `type`, `required`,
    /// `enum`, `properties`, `minLength`, `pattern` (only `\S`), and
    /// `allOf` of `if`/`then`. Anything else in the schema panics, so a
    /// feature the checker does not know cannot pass silently.
    fn check(schema: &Value, v: &Value) -> bool {
        let Some(obj) = schema.as_object() else {
            panic!("schema node must be an object")
        };
        for (key, rule) in obj {
            let ok = match key.as_str() {
                "type" => match rule.as_str().unwrap() {
                    "object" => v.is_object(),
                    "string" => v.is_string(),
                    t => panic!("unknown type {t}"),
                },
                "required" => rule
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|k| v.get(k.as_str().unwrap()).is_some()),
                "enum" => rule.as_array().unwrap().contains(v),
                "properties" => rule
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(k, sub)| v.get(k).is_none_or(|x| check(sub, x))),
                "minLength" => v
                    .as_str()
                    .is_none_or(|s| s.chars().count() >= rule.as_u64().unwrap() as usize),
                "pattern" => {
                    assert_eq!(rule, "\\S", "checker only knows the pattern \\S");
                    v.as_str()
                        .is_none_or(|s| s.chars().any(|c| !c.is_whitespace()))
                }
                "allOf" => rule.as_array().unwrap().iter().all(|s| check(s, v)),
                "if" => true, // handled with "then"
                "then" => !check(&obj["if"], v) || check(rule, v),
                "description" | "title" | "additionalProperties" => {
                    assert!(key != "additionalProperties" || rule == &json!(true));
                    true
                }
                k => panic!("checker does not know the keyword {k}"),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn schema() -> Value {
        serde_json::from_str(TRIAGE_SCHEMA).expect("TRIAGE_SCHEMA is JSON")
    }

    #[test]
    fn the_schema_has_no_dollar_schema_key() {
        assert!(schema().get("$schema").is_none());
    }

    #[test]
    fn the_schema_and_validate_agree_on_ten_samples() {
        let q = |v: &str| with(base(v), "question", json!("Which one?"));
        let mut no_flow = q("needs-review");
        no_flow.as_object_mut().unwrap().remove("flow");
        let samples: Vec<(Value, bool)> = vec![
            (base("feasible"), true),
            (with(base("feasible"), "flow", json!("docs")), true),
            (with(base("feasible"), "extra", json!({"a": 1})), true),
            (q("needs-review"), true),
            (with(q("needs-setup"), "flow", json!("tests")), true),
            (base("needs-review"), false),
            (with(base("needs-setup"), "question", json!("   ")), false),
            (with(base("feasible"), "flow", json!("deploy")), false),
            (no_flow, false),
            (with(base("feasible"), "howToTest", json!(7)), false),
        ];
        let schema = schema();
        for (i, (sample, valid)) in samples.iter().enumerate() {
            assert_eq!(
                validate(sample).is_ok(),
                *valid,
                "validate, sample {i}: {sample}"
            );
            assert_eq!(
                check(&schema, sample),
                *valid,
                "schema, sample {i}: {sample}"
            );
        }
    }

    #[test]
    fn the_checker_rejects_what_a_wrong_schema_forbids() {
        // Drop the if/then from the schema: needs-review without a question
        // now slips through, and the agreement test would catch it.
        let mut weak = schema();
        weak.as_object_mut().unwrap().remove("allOf");
        assert!(check(&weak, &base("needs-review")));
        assert!(!check(&schema(), &base("needs-review")));
        // A narrowed enum rejects a sample the real schema accepts.
        let mut narrow = schema();
        narrow["properties"]["flow"]["enum"] = json!(["code"]);
        assert!(!check(
            &narrow,
            &with(base("feasible"), "flow", json!("docs"))
        ));
    }
}
