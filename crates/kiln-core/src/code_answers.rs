//! The answers of the code flow's two stations that write code: the
//! implementer (green) and the red test-writer. Each agent replies with one
//! JSON object (`.claude/agents/implement.md` and `test-writer.md`,
//! **Report**); the parse function is the authority and the `*_SCHEMA`
//! constant states the same rules for `--json-schema`.

use serde_json::Value;

use crate::implement_answers::{
    filled_field, head_field, object, parse_text, question_form, sha_field, strings_field,
    text_field,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementDone {
    pub head: String,
    pub commits: Vec<String>,
    pub checks: String,
    pub notes: String,
}

/// A test the implementer believes is wrong, handed back whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispute {
    pub test: String,
    pub asserts: String,
    pub why: String,
    pub should: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplementAnswer {
    Done(ImplementDone),
    Dispute(Dispute),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedDone {
    pub red: String,
    pub tests: Vec<String>,
    pub stubs: Vec<String>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedAnswer {
    Done(RedDone),
    Question(String),
}

/// `--json-schema` for the implementer: a done object or a dispute object.
pub const IMPLEMENT_SCHEMA: &str = r#"{
  "type": "object",
  "oneOf": [
    {
      "required": ["head", "commits", "checks", "notes"],
      "properties": {
        "head": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$" },
        "commits": { "type": "array", "minItems": 1, "items": { "type": "string", "pattern": "\\S" } },
        "checks": { "type": "string" },
        "notes": { "type": "string" }
      },
      "not": { "required": ["dispute"] }
    },
    {
      "required": ["dispute"],
      "properties": {
        "dispute": {
          "type": "object",
          "required": ["test", "asserts", "why", "should"],
          "properties": {
            "test": { "type": "string", "pattern": "\\S" },
            "asserts": { "type": "string", "pattern": "\\S" },
            "why": { "type": "string", "pattern": "\\S" },
            "should": { "type": "string", "pattern": "\\S" }
          }
        }
      },
      "additionalProperties": false
    }
  ]
}"#;

/// `--json-schema` for the red test-writer: a done object or a question object.
pub const RED_TEST_WRITER_SCHEMA: &str = r#"{
  "type": "object",
  "oneOf": [
    {
      "required": ["red", "tests", "stubs", "notes"],
      "properties": {
        "red": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$" },
        "tests": { "type": "array", "minItems": 1, "items": { "type": "string", "pattern": "\\S" } },
        "stubs": { "type": "array", "items": { "type": "string", "pattern": "\\S" } },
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

/// The `{ "dispute": {...} }` form: `Some` when the key is present, which
/// then must be the only key and hold four non-blank strings.
fn dispute_form(value: &Value) -> Result<Option<Dispute>, String> {
    let map = value
        .as_object()
        .ok_or("the answer must be a JSON object")?;
    let Some(d) = map.get("dispute") else {
        return Ok(None);
    };
    if map.len() > 1 {
        return Err("`dispute` must be the only field of a dispute answer".to_string());
    }
    let d = object(d, "`dispute`")?;
    Ok(Some(Dispute {
        test: filled_field(d, "test")?,
        asserts: filled_field(d, "asserts")?,
        why: filled_field(d, "why")?,
        should: filled_field(d, "should")?,
    }))
}

/// The implementer's reply from its raw text (repeated keys refused), checked
/// against `.claude/agents/implement.md` (**Report**).
pub fn parse_implement(raw: &str) -> Result<ImplementAnswer, String> {
    let value = parse_text(raw)?;
    if let Some(d) = dispute_form(&value)? {
        return Ok(ImplementAnswer::Dispute(d));
    }
    let head = head_field(&value)?;
    let commits = strings_field(&value, "commits")?;
    if commits.is_empty() {
        return Err("`commits` must list at least one commit".to_string());
    }
    Ok(ImplementAnswer::Done(ImplementDone {
        head,
        commits,
        checks: text_field(&value, "checks")?,
        notes: text_field(&value, "notes")?,
    }))
}

/// The red test-writer's reply from its raw text (repeated keys refused),
/// checked against `.claude/agents/test-writer.md` (**Report**). A red commit
/// needs tests.
pub fn parse_red(raw: &str) -> Result<RedAnswer, String> {
    let value = parse_text(raw)?;
    if let Some(q) = question_form(&value)? {
        return Ok(RedAnswer::Question(q));
    }
    let red = sha_field(&value, "red")?;
    let tests = strings_field(&value, "tests")?;
    if tests.is_empty() {
        return Err("`tests` must list at least one test".to_string());
    }
    Ok(RedAnswer::Done(RedDone {
        red,
        tests,
        stubs: strings_field(&value, "stubs")?,
        notes: text_field(&value, "notes")?,
    }))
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

    fn done() -> Value {
        json!({ "head": SHA, "commits": [format!("{SHA} Make it green")], "checks": "cargo test: ok", "notes": "" })
    }

    fn dispute() -> Value {
        json!({ "dispute": { "test": "a::b", "asserts": "x is 1", "why": "x is 2 by the spec", "should": "assert 2" } })
    }

    fn red() -> Value {
        json!({ "red": SHA, "tests": ["a::b"], "stubs": ["a.rs fn f()"], "notes": "" })
    }

    fn text(v: &Value) -> String {
        v.to_string()
    }

    #[test]
    fn an_implement_done_answer_is_read() {
        let ImplementAnswer::Done(d) = parse_implement(&text(&done())).unwrap() else {
            panic!("not done")
        };
        assert_eq!(d.head, SHA);
        assert_eq!(d.commits, vec![format!("{SHA} Make it green")]);
        assert_eq!(d.checks, "cargo test: ok");
        assert_eq!(d.notes, "");
    }

    #[test]
    fn an_implement_dispute_is_read() {
        let ImplementAnswer::Dispute(d) = parse_implement(&text(&dispute())).unwrap() else {
            panic!("not a dispute")
        };
        assert_eq!((d.test.as_str(), d.asserts.as_str()), ("a::b", "x is 1"));
        assert_eq!(
            (d.why.as_str(), d.should.as_str()),
            ("x is 2 by the spec", "assert 2")
        );
    }

    #[test]
    fn a_dispute_needs_all_four_fields_filled() {
        for key in ["test", "asserts", "why", "should"] {
            let mut d = dispute();
            d["dispute"].as_object_mut().unwrap().remove(key);
            err(parse_implement(&text(&d)), key);
            for blank in [json!(""), json!("  "), json!(1)] {
                let mut d = dispute();
                d["dispute"][key] = blank;
                err(parse_implement(&text(&d)), key);
            }
        }
        err(
            parse_implement(&text(&json!({ "dispute": "no" }))),
            "dispute",
        );
    }

    #[test]
    fn a_dispute_beside_head_or_any_other_field_is_bad() {
        let both = with(dispute(), "head", json!(SHA));
        err(parse_implement(&text(&both)), "dispute");
        let both = with(done(), "dispute", dispute()["dispute"].clone());
        err(parse_implement(&text(&both)), "dispute");
        err(
            parse_implement(&text(&with(dispute(), "notes", json!("")))),
            "dispute",
        );
    }

    #[test]
    fn an_implement_answer_with_a_bad_field_is_bad() {
        for key in ["head", "commits", "checks", "notes"] {
            err(parse_implement(&text(&without(done(), key))), key);
        }
        for (key, bad) in [
            ("head", json!("abc")),
            ("head", json!(SHA.to_uppercase())),
            ("commits", json!([])),
            ("commits", json!([" "])),
            ("commits", json!("c")),
            ("checks", json!(1)),
            ("notes", json!(null)),
        ] {
            err(parse_implement(&text(&with(done(), key, bad))), key);
        }
        assert!(parse_implement("not json").is_err());
        assert!(parse_implement("[]").is_err());
        assert!(parse_implement(&text(&with(done(), "extra", json!(1)))).is_ok());
    }

    #[test]
    fn a_repeated_key_in_an_implement_answer_is_bad() {
        let raw = format!(
            r#"{{ "head": "{}", "head": "{SHA}", "commits": ["c"], "checks": "", "notes": "" }}"#,
            "b".repeat(40)
        );
        err(parse_implement(&raw), "head");
    }

    #[test]
    fn a_red_answer_is_read() {
        let RedAnswer::Done(d) = parse_red(&text(&red())).unwrap() else {
            panic!("not done")
        };
        assert_eq!(d.red, SHA);
        assert_eq!(d.tests, vec!["a::b".to_string()]);
        assert_eq!(d.stubs, vec!["a.rs fn f()".to_string()]);
        assert_eq!(d.notes, "");
        assert!(parse_red(&text(&with(red(), "stubs", json!([])))).is_ok());
    }

    #[test]
    fn a_red_question_is_read_and_must_be_alone() {
        assert_eq!(
            parse_red(r#"{"question":"which one?"}"#).unwrap(),
            RedAnswer::Question("which one?".to_string())
        );
        err(
            parse_red(&text(&with(red(), "question", json!("q")))),
            "question",
        );
        err(parse_red(r#"{"question":" "}"#), "question");
    }

    #[test]
    fn a_red_answer_needs_a_full_sha_and_tests() {
        for key in ["red", "tests", "stubs", "notes"] {
            err(parse_red(&text(&without(red(), key))), key);
        }
        for (key, bad) in [
            ("red", json!("abc")),
            ("red", json!(SHA.to_uppercase())),
            ("tests", json!([])),
            ("tests", json!([" "])),
            ("stubs", json!([1])),
            ("stubs", json!("s")),
            ("notes", json!(1)),
        ] {
            err(parse_red(&text(&with(red(), key, bad))), key);
        }
        assert!(parse_red(&text(&with(red(), "red", json!("ab".repeat(32))))).is_ok());
        assert!(parse_red(&text(&with(red(), "extra", json!(1)))).is_ok());
    }

    #[test]
    fn a_repeated_key_in_a_red_answer_is_bad() {
        let raw = format!(
            r#"{{ "red": "{}", "red": "{SHA}", "tests": ["t"], "stubs": [], "notes": "" }}"#,
            "b".repeat(40)
        );
        err(parse_red(&raw), "red");
    }

    fn schema_accepts(schema: &str, value: &Value) -> bool {
        let schema: Value = serde_json::from_str(schema).unwrap();
        jsonschema::draft7::new(&schema)
            .expect("schema compiles")
            .is_valid(value)
    }

    fn agree(schema: &str, parse: impl Fn(&str) -> bool, accept: Vec<Value>, reject: Vec<Value>) {
        for v in accept {
            assert!(parse(&text(&v)), "parser should accept {v}");
            assert!(schema_accepts(schema, &v), "schema should accept {v}");
        }
        for v in reject {
            assert!(!parse(&text(&v)), "parser should reject {v}");
            assert!(!schema_accepts(schema, &v), "schema should reject {v}");
        }
    }

    #[test]
    fn the_implement_schema_agrees_with_the_parser() {
        let mut rejects = vec![
            json!([]),
            with(dispute(), "head", json!(SHA)),
            with(dispute(), "notes", json!("")),
            with(done(), "dispute", dispute()["dispute"].clone()),
            json!({ "dispute": "no" }),
        ];
        for key in ["head", "commits", "checks", "notes"] {
            rejects.push(without(done(), key));
        }
        for (key, bad) in [
            ("head", json!("abc")),
            ("head", json!(SHA.to_uppercase())),
            ("head", json!("a".repeat(41))),
            ("commits", json!([])),
            ("commits", json!([" "])),
            ("commits", json!([1])),
            ("checks", json!(1)),
            ("notes", json!(null)),
        ] {
            rejects.push(with(done(), key, bad));
        }
        for key in ["test", "asserts", "why", "should"] {
            let mut d = dispute();
            d["dispute"].as_object_mut().unwrap().remove(key);
            rejects.push(d);
            for blank in [json!(""), json!("  "), json!(1)] {
                let mut d = dispute();
                d["dispute"][key] = blank;
                rejects.push(d);
            }
        }
        let accepts = vec![
            done(),
            dispute(),
            with(done(), "extra", json!(1)),
            with(done(), "head", json!("ab".repeat(32))),
        ];
        agree(
            IMPLEMENT_SCHEMA,
            |t| parse_implement(t).is_ok(),
            accepts,
            rejects,
        );
    }

    #[test]
    fn the_red_schema_agrees_with_the_parser() {
        let mut rejects = vec![
            json!([]),
            json!({ "question": "" }),
            json!({ "question": " " }),
            json!({ "question": 1 }),
            json!({ "question": "q", "x": 1 }),
            with(red(), "question", json!("q")),
        ];
        for key in ["red", "tests", "stubs", "notes"] {
            rejects.push(without(red(), key));
        }
        for (key, bad) in [
            ("red", json!("abc")),
            ("red", json!(SHA.to_uppercase())),
            ("red", json!("a".repeat(41))),
            ("tests", json!([])),
            ("tests", json!([" "])),
            ("tests", json!([1])),
            ("stubs", json!([null])),
            ("stubs", json!([" "])),
            ("stubs", json!("s")),
            ("notes", json!(1)),
        ] {
            rejects.push(with(red(), key, bad));
        }
        let accepts = vec![
            red(),
            json!({ "question": "q" }),
            with(red(), "extra", json!(1)),
            with(red(), "red", json!("ab".repeat(32))),
            with(red(), "stubs", json!([])),
        ];
        agree(
            RED_TEST_WRITER_SCHEMA,
            |t| parse_red(t).is_ok(),
            accepts,
            rejects,
        );
    }
}
