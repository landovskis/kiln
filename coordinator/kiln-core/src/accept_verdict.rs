//! The product-owner's verdict, by shape only. The agent replies with one
//! JSON object (`.claude/agents/product-owner.md`, Judging, **Report**); the
//! proof it carries (real screenshots, scripts that made them) is checked by
//! `gate.py verdict`, never here. The parse function is the authority and
//! `OWNER_SCHEMA` states the same rules for `--json-schema`.

use serde_json::{Map, Value};

use crate::implement_answers::{filled_field, object, parse_text, sha_field, shown};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    Accept,
    Reject,
    CannotJudge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Criterion {
    pub id: u32,
    pub did: String,
    pub saw: String,
    pub screenshot: String,
    pub script: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerFinding {
    pub criterion: u32,
    pub observed: String,
    pub steps: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerVerdict {
    pub verdict: OwnerKind,
    pub head: String,
    pub criteria: Vec<Criterion>,
    pub findings: Vec<OwnerFinding>,
    pub reason: Option<String>,
    /// Each criterion's `(id, screenshot)`, in order.
    pub screenshots: Vec<(u32, String)>,
}

/// `--json-schema` for the product owner. Cross-entry rules (criteria 1 to 4
/// once each, a finding naming a listed criterion, no id twice) are beyond a
/// schema and are the parser's alone.
pub const OWNER_SCHEMA: &str = r##"{
  "type": "object",
  "required": ["verdict", "head"],
  "additionalProperties": false,
  "properties": {
    "verdict": { "enum": ["accept", "reject", "cannot-judge"] },
    "head": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$" },
    "criteria": { "type": "array", "items": { "$ref": "#/definitions/criterion" } },
    "findings": { "type": "array", "items": { "$ref": "#/definitions/finding" } },
    "reason": { "type": "string", "pattern": "\\S" },
    "ideas": { "type": "array", "items": { "type": "string" } }
  },
  "allOf": [
    {
      "if": { "properties": { "verdict": { "const": "accept" } } },
      "then": {
        "required": ["criteria", "findings"],
        "properties": { "criteria": { "minItems": 4, "maxItems": 4 }, "findings": { "maxItems": 0 } },
        "not": { "required": ["reason"] }
      }
    },
    {
      "if": { "properties": { "verdict": { "const": "reject" } } },
      "then": {
        "required": ["criteria", "findings"],
        "properties": { "criteria": { "minItems": 1 }, "findings": { "minItems": 1 } },
        "not": { "required": ["reason"] }
      }
    },
    {
      "if": { "properties": { "verdict": { "const": "cannot-judge" } } },
      "then": { "required": ["reason"] }
    }
  ],
  "definitions": {
    "criterion": {
      "type": "object",
      "required": ["id", "did", "saw", "screenshot", "script"],
      "additionalProperties": false,
      "properties": {
        "id": { "type": "integer", "minimum": 1, "maximum": 4294967295 },
        "did": { "type": "string", "pattern": "\\S" },
        "saw": { "type": "string", "pattern": "\\S" },
        "screenshot": { "type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9.-]*\\.png$" },
        "script": { "type": "string", "pattern": "^([^\\s/\\\\.][^/\\\\]*|\\.([^\\s/\\\\.][^/\\\\]*)?|\\.\\.[^/\\\\]+)([/\\\\]([^/\\\\.][^/\\\\]*|\\.([^/\\\\.][^/\\\\]*)?|\\.\\.[^/\\\\]+)?)*$" }
      }
    },
    "finding": {
      "type": "object",
      "required": ["criterion", "observed", "steps"],
      "additionalProperties": false,
      "properties": {
        "criterion": { "type": "integer", "minimum": 1, "maximum": 4294967295 },
        "observed": { "type": "string", "pattern": "\\S" },
        "steps": { "type": "string", "pattern": "\\S" }
      }
    }
  }
}"##;

fn only_keys(map: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), String> {
    match map.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("{what} has an unknown key {}", shown(k))),
        None => Ok(()),
    }
}

/// A positive number that fits `u32`.
fn id_field(value: &Value, key: &str) -> Result<u32, String> {
    let n = value
        .get(key)
        .ok_or_else(|| format!("`{key}` is missing"))?;
    n.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("`{key}` must be a positive whole number"))
}

/// `[A-Za-z0-9][A-Za-z0-9.-]*\.png`, a plain file name in the scratch folder.
fn png_name(name: &str) -> bool {
    let first = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    first
        && name.ends_with(".png")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// A path relative to the scratch folder: not blank, not absolute, never
/// stepping up with `..`.
fn script_path(path: &str) -> bool {
    !path.trim().is_empty()
        && !path.starts_with('/')
        && !path.split(['/', '\\']).any(|part| part == "..")
}

fn criterion(value: &Value) -> Result<Criterion, String> {
    let map = object(value, "a criteria entry")?
        .as_object()
        .ok_or("a criteria entry must be a JSON object")?;
    only_keys(
        map,
        &["id", "did", "saw", "screenshot", "script"],
        "a criteria entry",
    )?;
    let screenshot = filled_field(value, "screenshot")?;
    if !png_name(&screenshot) {
        return Err(format!(
            "`screenshot` is not a plain `.png` file name: {}",
            shown(&screenshot)
        ));
    }
    let script = filled_field(value, "script")?;
    if !script_path(&script) {
        return Err(format!(
            "`script` is not a path inside the scratch folder: {}",
            shown(&script)
        ));
    }
    Ok(Criterion {
        id: id_field(value, "id")?,
        did: filled_field(value, "did")?,
        saw: filled_field(value, "saw")?,
        screenshot,
        script,
    })
}

fn finding(value: &Value) -> Result<OwnerFinding, String> {
    let map = object(value, "a findings entry")?
        .as_object()
        .ok_or("a findings entry must be a JSON object")?;
    only_keys(map, &["criterion", "observed", "steps"], "a findings entry")?;
    Ok(OwnerFinding {
        criterion: id_field(value, "criterion")?,
        observed: filled_field(value, "observed")?,
        steps: filled_field(value, "steps")?,
    })
}

/// The list under `key`: `None` when the key is absent, an error unless it is an array.
fn list<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Vec<Value>>, String> {
    match value.get(key) {
        None => Ok(None),
        Some(Value::Array(a)) => Ok(Some(a)),
        Some(_) => Err(format!("`{key}` must be an array")),
    }
}

/// The product owner's verdict from its raw text (repeated keys refused),
/// checked for shape against `.claude/agents/product-owner.md` (**Report**).
/// `ideas` is checked and left out of the result. Whether the screenshots and
/// scripts are real is `gate.py verdict`'s to say.
pub fn parse_owner_verdict(raw: &str) -> Result<OwnerVerdict, String> {
    let value = parse_text(raw)?;
    let map = value
        .as_object()
        .ok_or("the verdict must be a JSON object")?;
    only_keys(
        map,
        &["verdict", "head", "criteria", "findings", "reason", "ideas"],
        "the verdict",
    )?;
    let verdict = match map.get("verdict").and_then(Value::as_str) {
        Some("accept") => OwnerKind::Accept,
        Some("reject") => OwnerKind::Reject,
        Some("cannot-judge") => OwnerKind::CannotJudge,
        _ => return Err("`verdict` must be `accept`, `reject` or `cannot-judge`".to_string()),
    };
    let head = sha_field(&value, "head")?;
    if let Some(ideas) = list(&value, "ideas")?
        && ideas.iter().any(|i| !i.is_string())
    {
        return Err("`ideas` must hold strings".to_string());
    }
    let reason = match (verdict, map.contains_key("reason")) {
        (OwnerKind::CannotJudge, _) => Some(filled_field(&value, "reason")?),
        (_, true) => return Err("`reason` is given only with `cannot-judge`".to_string()),
        (_, false) => None,
    };
    let (criteria, findings) = (list(&value, "criteria")?, list(&value, "findings")?);
    if verdict != OwnerKind::CannotJudge && (criteria.is_none() || findings.is_none()) {
        return Err(format!(
            "a verdict of `{}` needs both `criteria` and `findings`",
            if verdict == OwnerKind::Accept {
                "accept"
            } else {
                "reject"
            }
        ));
    }
    let criteria: Vec<Criterion> = criteria.map_or(Ok(vec![]), |a| {
        a.iter().map(criterion).collect::<Result<_, _>>()
    })?;
    let findings: Vec<OwnerFinding> = findings.map_or(Ok(vec![]), |a| {
        a.iter().map(finding).collect::<Result<_, _>>()
    })?;
    for (i, c) in criteria.iter().enumerate() {
        if criteria[..i].iter().any(|earlier| earlier.id == c.id) {
            return Err(format!("`criteria` names criterion {} twice", c.id));
        }
    }
    if let Some(f) = findings
        .iter()
        .find(|f| !criteria.iter().any(|c| c.id == f.criterion))
    {
        return Err(format!(
            "a finding names `criterion` {}, which is not in `criteria`",
            f.criterion
        ));
    }
    match verdict {
        OwnerKind::Accept => {
            let mut ids: Vec<u32> = criteria.iter().map(|c| c.id).collect();
            ids.sort_unstable();
            if ids != [1, 2, 3, 4] {
                return Err(
                    "an accept needs one entry in `criteria` for each of 1 to 4".to_string()
                );
            }
            if !findings.is_empty() {
                return Err("an accept has no `findings`".to_string());
            }
        }
        OwnerKind::Reject => {
            if findings.is_empty() {
                return Err("a reject needs at least one entry in `findings`".to_string());
            }
        }
        OwnerKind::CannotJudge => {}
    }
    let screenshots = criteria
        .iter()
        .map(|c| (c.id, c.screenshot.clone()))
        .collect();
    Ok(OwnerVerdict {
        verdict,
        head,
        criteria,
        findings,
        reason,
        screenshots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn criterion(id: u32) -> Value {
        json!({ "id": id, "did": "opened the page", "saw": "the street", "screenshot": format!("c{id}.png"), "script": format!("c{id}.py") })
    }

    fn accept() -> Value {
        json!({ "verdict": "accept", "head": SHA, "criteria": [criterion(1), criterion(2), criterion(3), criterion(4)], "findings": [], "ideas": ["a map"] })
    }

    fn reject() -> Value {
        json!({
            "verdict": "reject", "head": SHA,
            "criteria": [criterion(1), criterion(2)],
            "findings": [{ "criterion": 2, "observed": "nothing moved", "steps": "click twice" }]
        })
    }

    fn cannot() -> Value {
        json!({ "verdict": "cannot-judge", "head": SHA, "reason": "the app did not start" })
    }

    fn with(mut v: Value, key: &str, val: Value) -> Value {
        v[key] = val;
        v
    }

    fn without(mut v: Value, key: &str) -> Value {
        v.as_object_mut().unwrap().remove(key);
        v
    }

    fn err(r: Result<impl std::fmt::Debug, String>, key: &str) {
        let e = r.unwrap_err();
        assert!(e.contains(key), "error should name `{key}`: {e}");
    }

    fn text(v: &Value) -> String {
        v.to_string()
    }

    #[test]
    fn an_accept_with_four_criteria_is_read() {
        let v = parse_owner_verdict(&text(&accept())).unwrap();
        assert_eq!(v.verdict, OwnerKind::Accept);
        assert_eq!(v.head, SHA);
        assert_eq!(v.criteria.len(), 4);
        assert_eq!(
            v.criteria[2],
            Criterion {
                id: 3,
                did: "opened the page".into(),
                saw: "the street".into(),
                screenshot: "c3.png".into(),
                script: "c3.py".into()
            }
        );
        assert!(v.findings.is_empty());
        assert_eq!(v.reason, None);
        assert_eq!(
            v.screenshots,
            vec![
                (1, "c1.png".to_string()),
                (2, "c2.png".to_string()),
                (3, "c3.png".to_string()),
                (4, "c4.png".to_string())
            ]
        );
    }

    #[test]
    fn a_reject_with_findings_is_read() {
        let v = parse_owner_verdict(&text(&reject())).unwrap();
        assert_eq!(v.verdict, OwnerKind::Reject);
        assert_eq!(v.criteria.len(), 2);
        assert_eq!(
            v.findings,
            vec![OwnerFinding {
                criterion: 2,
                observed: "nothing moved".into(),
                steps: "click twice".into()
            }]
        );
        assert_eq!(v.screenshots.len(), 2);
    }

    #[test]
    fn a_cannot_judge_with_a_reason_and_no_criteria_is_read() {
        let v = parse_owner_verdict(&text(&cannot())).unwrap();
        assert_eq!(v.verdict, OwnerKind::CannotJudge);
        assert_eq!(v.reason.as_deref(), Some("the app did not start"));
        assert!(v.criteria.is_empty() && v.findings.is_empty() && v.screenshots.is_empty());
        let given = with(
            with(cannot(), "criteria", json!([criterion(1)])),
            "findings",
            json!([]),
        );
        assert_eq!(
            parse_owner_verdict(&text(&given)).unwrap().screenshots,
            vec![(1, "c1.png".to_string())]
        );
    }

    #[test]
    fn a_cannot_judge_needs_a_filled_reason_and_the_others_refuse_one() {
        err(
            parse_owner_verdict(&text(&without(cannot(), "reason"))),
            "reason",
        );
        err(
            parse_owner_verdict(&text(&with(cannot(), "reason", json!(" ")))),
            "reason",
        );
        err(
            parse_owner_verdict(&text(&with(cannot(), "reason", json!(1)))),
            "reason",
        );
        err(
            parse_owner_verdict(&text(&with(accept(), "reason", json!("x")))),
            "reason",
        );
        err(
            parse_owner_verdict(&text(&with(reject(), "reason", json!("")))),
            "reason",
        );
    }

    #[test]
    fn an_unknown_key_is_refused_anywhere_but_ideas_is_kept_out() {
        err(
            parse_owner_verdict(&text(&with(accept(), "extra", json!(1)))),
            "extra",
        );
        let mut v = accept();
        v["criteria"][0]["extra"] = json!(1);
        err(parse_owner_verdict(&text(&v)), "extra");
        let mut v = reject();
        v["findings"][0]["extra"] = json!(1);
        err(parse_owner_verdict(&text(&v)), "extra");
        assert!(parse_owner_verdict(&text(&without(accept(), "ideas"))).is_ok());
        err(
            parse_owner_verdict(&text(&with(accept(), "ideas", json!("x")))),
            "ideas",
        );
        err(
            parse_owner_verdict(&text(&with(accept(), "ideas", json!([1])))),
            "ideas",
        );
    }

    #[test]
    fn ideas_may_be_any_strings_blank_included() {
        let v = with(accept(), "ideas", json!(["", " ", "a map"]));
        assert!(parse_owner_verdict(&text(&v)).is_ok());
        assert!(schema_accepts(&v));
        assert!(schema_accepts(&with(accept(), "ideas", json!([]))));
    }

    #[test]
    fn a_screenshot_must_be_a_plain_png_name() {
        for bad in [
            "../x.png", "a/b.png", "x.jpg", ".x.png", "-x.png", "x.png/", "x y.png", "x.PNG",
            ".png", "", "x.png\n", "/x.png",
        ] {
            let mut v = accept();
            v["criteria"][0]["screenshot"] = json!(bad);
            err(parse_owner_verdict(&text(&v)), "screenshot");
        }
        for good in ["a.png", "1-b.c.png", "A9.png"] {
            let mut v = accept();
            v["criteria"][0]["screenshot"] = json!(good);
            assert!(parse_owner_verdict(&text(&v)).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_script_is_a_path_inside_the_scratch_folder() {
        for bad in ["", " ", "/abs.py", "../x.py", "a/../x.py", "a\\..\\x.py"] {
            let mut v = accept();
            v["criteria"][0]["script"] = json!(bad);
            err(parse_owner_verdict(&text(&v)), "script");
        }
        let mut v = accept();
        v["criteria"][0]["script"] = json!("sub/run.py");
        assert!(parse_owner_verdict(&text(&v)).is_ok());
    }

    #[test]
    fn an_accept_needs_exactly_criteria_one_to_four_and_no_findings() {
        let mut v = accept();
        v["criteria"].as_array_mut().unwrap().pop();
        err(parse_owner_verdict(&text(&v)), "criteria");
        let mut v = accept();
        v["criteria"][3] = criterion(5);
        err(parse_owner_verdict(&text(&v)), "criteria");
        let mut v = accept();
        v["criteria"][3] = criterion(3);
        err(parse_owner_verdict(&text(&v)), "criteria");
        let v = with(
            accept(),
            "findings",
            json!([{ "criterion": 1, "observed": "o", "steps": "s" }]),
        );
        err(parse_owner_verdict(&text(&v)), "findings");
        err(
            parse_owner_verdict(&text(&without(accept(), "findings"))),
            "findings",
        );
        err(
            parse_owner_verdict(&text(&without(accept(), "criteria"))),
            "criteria",
        );
    }

    #[test]
    fn a_reject_needs_findings_that_name_listed_criteria() {
        err(
            parse_owner_verdict(&text(&with(reject(), "findings", json!([])))),
            "findings",
        );
        err(
            parse_owner_verdict(&text(&without(reject(), "findings"))),
            "findings",
        );
        err(
            parse_owner_verdict(&text(&without(reject(), "criteria"))),
            "criteria",
        );
        err(
            parse_owner_verdict(&text(&with(reject(), "criteria", json!([])))),
            "criteria",
        );
        let mut v = reject();
        v["findings"][0]["criterion"] = json!(3);
        err(parse_owner_verdict(&text(&v)), "criterion");
        let mut v = reject();
        v["criteria"][1] = criterion(1);
        err(parse_owner_verdict(&text(&v)), "criteria");
    }

    #[test]
    fn criteria_and_findings_fields_are_held_to_their_types() {
        for (key, bad) in [
            ("id", json!(0)),
            ("id", json!(-1)),
            ("id", json!("1")),
            ("id", json!(1.5)),
            ("id", json!(4294967296u64)),
            ("did", json!(" ")),
            ("did", json!(1)),
            ("saw", json!("")),
            ("script", json!(null)),
        ] {
            let mut v = accept();
            v["criteria"][0][key] = bad;
            err(parse_owner_verdict(&text(&v)), key);
        }
        for key in ["id", "did", "saw", "screenshot", "script"] {
            let mut v = accept();
            v["criteria"][0].as_object_mut().unwrap().remove(key);
            err(parse_owner_verdict(&text(&v)), key);
        }
        for (key, bad) in [
            ("criterion", json!("2")),
            ("criterion", json!(0)),
            ("observed", json!(" ")),
            ("steps", json!("")),
            ("steps", json!(1)),
        ] {
            let mut v = reject();
            v["findings"][0][key] = bad;
            err(parse_owner_verdict(&text(&v)), key);
        }
        for key in ["criterion", "observed", "steps"] {
            let mut v = reject();
            v["findings"][0].as_object_mut().unwrap().remove(key);
            err(parse_owner_verdict(&text(&v)), key);
        }
        err(
            parse_owner_verdict(&text(&with(accept(), "criteria", json!({})))),
            "criteria",
        );
        err(
            parse_owner_verdict(&text(&with(accept(), "criteria", json!([1, 2, 3, 4])))),
            "criteria",
        );
    }

    #[test]
    fn the_verdict_and_head_are_checked() {
        for bad in [json!("pass"), json!("Accept"), json!(1), json!(null)] {
            err(
                parse_owner_verdict(&text(&with(accept(), "verdict", bad))),
                "verdict",
            );
        }
        err(
            parse_owner_verdict(&text(&without(accept(), "verdict"))),
            "verdict",
        );
        err(
            parse_owner_verdict(&text(&without(accept(), "head"))),
            "head",
        );
        err(
            parse_owner_verdict(&text(&with(accept(), "head", json!("abc")))),
            "head",
        );
        err(
            parse_owner_verdict(&text(&with(accept(), "head", json!(SHA.to_uppercase())))),
            "head",
        );
        assert!(parse_owner_verdict("not json").is_err());
        assert!(parse_owner_verdict("[]").is_err());
    }

    #[test]
    fn a_repeated_top_level_key_is_refused() {
        let raw = format!(
            r#"{{ "verdict": "reject", "verdict": "accept", "head": "{SHA}", "criteria": [], "findings": [] }}"#
        );
        err(parse_owner_verdict(&raw), "verdict");
    }

    fn schema_accepts(value: &Value) -> bool {
        let schema: Value = serde_json::from_str(OWNER_SCHEMA).unwrap();
        jsonschema::draft7::new(&schema)
            .expect("schema compiles")
            .is_valid(value)
    }

    #[test]
    fn the_schema_agrees_with_the_parser() {
        let mut rejects = vec![
            json!([]),
            with(accept(), "extra", json!(1)),
            with(accept(), "reason", json!("x")),
            with(accept(), "ideas", json!("x")),
            with(
                accept(),
                "findings",
                json!([{ "criterion": 1, "observed": "o", "steps": "s" }]),
            ),
            without(accept(), "findings"),
            without(accept(), "criteria"),
            without(accept(), "head"),
            with(accept(), "head", json!("abc")),
            with(accept(), "verdict", json!("pass")),
            with(reject(), "findings", json!([])),
            without(reject(), "findings"),
            with(reject(), "reason", json!("x")),
            without(cannot(), "reason"),
            with(cannot(), "reason", json!(" ")),
            with(cannot(), "criteria", json!([1])),
        ];
        let mut short = accept();
        short["criteria"].as_array_mut().unwrap().pop();
        rejects.push(short);
        for (key, bad) in [
            ("id", json!(0)),
            ("id", json!("1")),
            ("did", json!(" ")),
            ("saw", json!("")),
            ("screenshot", json!("../x.png")),
            ("screenshot", json!(".x.png")),
            ("screenshot", json!("x.jpg")),
            ("screenshot", json!("a/b.png")),
            ("script", json!("")),
            ("script", json!("/abs.py")),
            ("script", json!("../x.py")),
            ("extra", json!(1)),
        ] {
            let mut v = accept();
            v["criteria"][0][key] = bad;
            rejects.push(v);
        }
        for (key, bad) in [
            ("criterion", json!(0)),
            ("observed", json!(" ")),
            ("steps", json!("")),
            ("extra", json!(1)),
        ] {
            let mut v = reject();
            v["findings"][0][key] = bad;
            rejects.push(v);
        }
        let accepts = vec![
            accept(),
            without(accept(), "ideas"),
            reject(),
            cannot(),
            with(cannot(), "criteria", json!([criterion(1)])),
            with(
                with(cannot(), "criteria", json!([criterion(1)])),
                "findings",
                json!([{ "criterion": 1, "observed": "o", "steps": "s" }]),
            ),
            with(cannot(), "ideas", json!([])),
        ];
        for v in accepts {
            assert!(
                parse_owner_verdict(&text(&v)).is_ok(),
                "parser should accept {v}"
            );
            assert!(schema_accepts(&v), "schema should accept {v}");
        }
        for v in rejects {
            assert!(
                parse_owner_verdict(&text(&v)).is_err(),
                "parser should reject {v}"
            );
            assert!(!schema_accepts(&v), "schema should reject {v}");
        }
    }
}
