//! The vocabulary the browser driver speaks: what the explore station may do, and what a recorded bug's steps may contain. The
//! station never gets a browser of its own; it sends one JSON action per call to the trusted driver in its sandbox (the script
//! `explore-driver`), which refuses anything outside this list. The replay runs the steps of a bug through the same driver, so
//! both read them with [`parse_action`]. The script mirrors these rules; its own tests pin the same cases.

use serde_json::Value;

use crate::explore::rules::Lang;

/// One thing the station may do in the app; an action not listed is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Go to a page of the app: a path on the app's own origin, never an address.
    Goto { path: String },
    /// Read the visible text of the first element matching the selector.
    ReadText { selector: String },
    /// Take a picture of the page; the name is where it is kept in the sandbox's scratch folder.
    Screenshot { name: String },
    /// Click the first element matching the selector.
    Click { selector: String },
    /// Type text into the first element matching the selector.
    Type { selector: String, text: String },
    /// Choose an option (by its value or its label) of a `select` element.
    Select { selector: String, value: String },
    /// Press one key (a name such as `Enter`, `Tab`, `Escape`, `ArrowDown`, or one letter or digit).
    Press { key: String },
    /// Wait until an element matching the selector is visible.
    WaitFor { selector: String },
    /// Read what the page logged as errors since it was opened.
    Console,
    /// Present the browser in a language of the app from now on.
    SetLanguage { lang: Lang },
}

/// The longest a path, a selector or a name may be.
const MAX_FIELD: usize = 300;

fn text<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, String> {
    match object.get(key) {
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= MAX_FIELD && !s.chars().any(char::is_control) => Ok(s),
        Some(_) => Err(format!("{key} must be a short plain text")),
        None => Err(format!("{key} is missing")),
    }
}

/// A path of the app: starts with one `/`, so neither `//host` nor `https://host` nor `file:` can be meant.
pub(crate) fn app_path(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//") && !path.contains('\\')
}

/// A picture's name: letters, digits, `-` and `_`, as the scratch folder's plain outputs are named (a `.png` is added by the driver).
fn picture_name(name: &str) -> bool {
    name.len() <= 60 && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Action {
    /// The action as the driver's JSON: what [`parse_action`] reads back, and what a recorded bug keeps.
    pub fn to_json(&self) -> Value {
        use serde_json::json;
        match self {
            Action::Goto { path } => json!({"action": "goto", "path": path}),
            Action::ReadText { selector } => json!({"action": "read_text", "selector": selector}),
            Action::Screenshot { name } => json!({"action": "screenshot", "name": name}),
            Action::Click { selector } => json!({"action": "click", "selector": selector}),
            Action::Type { selector, text } => json!({"action": "type", "selector": selector, "text": text}),
            Action::Select { selector, value } => json!({"action": "select", "selector": selector, "value": value}),
            Action::Press { key } => json!({"action": "press", "key": key}),
            Action::WaitFor { selector } => json!({"action": "wait_for", "selector": selector}),
            Action::Console => json!({"action": "console"}),
            Action::SetLanguage { lang } => json!({"action": "set_language", "lang": lang.tag()}),
        }
    }
}

/// A key's name: letters and digits, up to 20 (`Enter`, `ArrowDown`, `a`). Chords (`Control+a`) are not keys.
fn key_name(key: &str) -> bool {
    key.len() <= 20 && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The action one line of JSON says, or why it is refused: not an object, no or an unknown `action`, a field that is missing, wrong
/// or extra.
pub fn parse_action(line: &str) -> Result<Action, String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("the action is not JSON: {e}"))?;
    let Value::Object(object) = value else {
        return Err("the action must be a JSON object".to_string());
    };
    let Some(Value::String(name)) = object.get("action") else {
        return Err("the action has no name".to_string());
    };
    let (action, fields): (Action, &[&str]) = match name.as_str() {
        "goto" => {
            let path = text(&object, "path")?;
            if !app_path(path) {
                return Err("goto takes a path of the app, starting with one /".to_string());
            }
            (Action::Goto { path: path.to_string() }, &["action", "path"])
        }
        "read_text" => (Action::ReadText { selector: text(&object, "selector")?.to_string() }, &["action", "selector"]),
        "screenshot" => {
            let name = text(&object, "name")?;
            if !picture_name(name) {
                return Err("a picture's name is letters, digits, - and _".to_string());
            }
            (Action::Screenshot { name: name.to_string() }, &["action", "name"])
        }
        "click" => (Action::Click { selector: text(&object, "selector")?.to_string() }, &["action", "selector"]),
        "type" => {
            (Action::Type { selector: text(&object, "selector")?.to_string(), text: text(&object, "text")?.to_string() }, &["action", "selector", "text"])
        }
        "select" => {
            (Action::Select { selector: text(&object, "selector")?.to_string(), value: text(&object, "value")?.to_string() }, &["action", "selector", "value"])
        }
        "press" => {
            let key = text(&object, "key")?;
            if !key_name(key) {
                return Err("a key is a name such as Enter or one letter or digit".to_string());
            }
            (Action::Press { key: key.to_string() }, &["action", "key"])
        }
        "wait_for" => (Action::WaitFor { selector: text(&object, "selector")?.to_string() }, &["action", "selector"]),
        "console" => (Action::Console, &["action"]),
        "set_language" => {
            let lang = match text(&object, "lang")? {
                "en" => Lang::En,
                "fr-CA" => Lang::FrCa,
                _ => return Err("a language is en or fr-CA".to_string()),
            };
            (Action::SetLanguage { lang }, &["action", "lang"])
        }
        other => return Err(format!("{other:?} is not an action the driver knows")),
    };
    match object.keys().find(|k| !fields.contains(&k.as_str())) {
        Some(extra) => Err(format!("{extra:?} is not a field of this action")),
        None => Ok(action),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_actions_parse_with_exactly_their_fields() {
        assert_eq!(parse_action(r#"{"action":"goto","path":"/maps.html?x=1"}"#), Ok(Action::Goto { path: "/maps.html?x=1".into() }));
        assert_eq!(parse_action(r##"{"action":"read_text","selector":"#map h1"}"##), Ok(Action::ReadText { selector: "#map h1".into() }));
        assert_eq!(parse_action(r#"{"action":"screenshot","name":"step-2"}"#), Ok(Action::Screenshot { name: "step-2".into() }));
    }

    #[test]
    fn the_driver_refuses_an_action_outside_its_vocabulary() {
        for line in [
            r#"{"action":"eval","code":"1"}"#,
            r#"{"action":"GOTO","path":"/"}"#,
            r#"{"action":"hover","selector":"a"}"#,
            r#"{"action":"Click","selector":"a"}"#,
            r#"{"action":""}"#,
            r#"{"path":"/"}"#,
            r#"{"action":7}"#,
            r#"["goto","/"]"#,
            r#""goto""#,
            "goto /",
            "",
        ] {
            assert!(parse_action(line).is_err(), "{line}");
        }
    }

    #[test]
    fn goto_reaches_only_the_apps_own_pages() {
        for path in ["https://example.com/", "http://127.0.0.1:1/", "//evil.test/x", "file:///etc/passwd", "maps.html", "javascript:alert(1)", "/a\\b", ""] {
            let line = serde_json::json!({"action": "goto", "path": path}).to_string();
            assert!(parse_action(&line).is_err(), "{path}");
        }
    }

    #[test]
    fn a_missing_wrong_extra_or_unreasonable_field_is_refused() {
        for line in [
            r#"{"action":"goto"}"#,
            r#"{"action":"goto","path":5}"#,
            r#"{"action":"goto","path":"/","wait":1}"#,
            r#"{"action":"read_text","selector":""}"#,
            r#"{"action":"read_text","selector":"a\nb"}"#,
            r#"{"action":"screenshot","name":"../x"}"#,
            r#"{"action":"screenshot","name":"a.png"}"#,
            r#"{"action":"screenshot","name":"-a"}"#,
        ] {
            assert!(parse_action(line).is_err(), "{line}");
        }
        for control in ["\u{85}", "\u{7f}", "\u{0}"] {
            let line = serde_json::json!({"action": "read_text", "selector": format!("a{control}b")}).to_string();
            assert!(parse_action(&line).is_err(), "{control:?}");
        }
        let emoji = "\u{1F600}".repeat(MAX_FIELD);
        assert!(parse_action(&serde_json::json!({"action": "read_text", "selector": emoji}).to_string()).is_ok(), "characters, not bytes");
        let long = "a".repeat(MAX_FIELD + 1);
        assert!(parse_action(&serde_json::json!({"action": "read_text", "selector": long}).to_string()).is_err());
        let exact = "a".repeat(MAX_FIELD);
        assert!(parse_action(&serde_json::json!({"action": "read_text", "selector": exact}).to_string()).is_ok());
    }

    #[test]
    fn the_rest_of_the_vocabulary_parses_with_exactly_its_fields() {
        assert_eq!(parse_action(r#"{"action":"click","selector":"button.go"}"#), Ok(Action::Click { selector: "button.go".into() }));
        assert_eq!(
            parse_action(r##"{"action":"type","selector":"#q","text":"Rue Laurier"}"##),
            Ok(Action::Type { selector: "#q".into(), text: "Rue Laurier".into() })
        );
        assert_eq!(
            parse_action(r##"{"action":"select","selector":"#lang","value":"fr"}"##),
            Ok(Action::Select { selector: "#lang".into(), value: "fr".into() })
        );
        assert_eq!(parse_action(r#"{"action":"press","key":"Enter"}"#), Ok(Action::Press { key: "Enter".into() }));
        assert_eq!(parse_action(r#"{"action":"wait_for","selector":".done"}"#), Ok(Action::WaitFor { selector: ".done".into() }));
        assert_eq!(parse_action(r#"{"action":"console"}"#), Ok(Action::Console));
        assert_eq!(parse_action(r#"{"action":"set_language","lang":"fr-CA"}"#), Ok(Action::SetLanguage { lang: Lang::FrCa }));
        assert_eq!(parse_action(r#"{"action":"set_language","lang":"en"}"#), Ok(Action::SetLanguage { lang: Lang::En }));
    }

    #[test]
    fn every_action_writes_the_json_it_is_read_from() {
        for line in [
            r#"{"action":"goto","path":"/maps.html?x=1"}"#,
            r##"{"action":"read_text","selector":"#map h1"}"##,
            r#"{"action":"screenshot","name":"step-2"}"#,
            r#"{"action":"click","selector":"button.go"}"#,
            r##"{"action":"type","selector":"#q","text":"Rue Laurier"}"##,
            r##"{"action":"select","selector":"#lang","value":"fr"}"##,
            r#"{"action":"press","key":"Enter"}"#,
            r#"{"action":"wait_for","selector":".done"}"#,
            r#"{"action":"console"}"#,
            r#"{"action":"set_language","lang":"fr-CA"}"#,
            r#"{"action":"set_language","lang":"en"}"#,
        ] {
            let action = parse_action(line).unwrap();
            assert_eq!(action.to_json(), serde_json::from_str::<Value>(line).unwrap(), "{line}");
            assert_eq!(parse_action(&action.to_json().to_string()), Ok(action));
        }
    }

    #[test]
    fn the_new_actions_refuse_what_is_missing_extra_or_outside_their_values() {
        for line in [
            r#"{"action":"click"}"#,
            r##"{"action":"type","selector":"#q"}"##,
            r##"{"action":"type","selector":"#q","text":""}"##,
            r##"{"action":"select","selector":"#q"}"##,
            r#"{"action":"press","key":"Control+a"}"#,
            r#"{"action":"press","key":""}"#,
            r#"{"action":"press","key":"a","extra":1}"#,
            r#"{"action":"console","limit":5}"#,
            r#"{"action":"set_language","lang":"de"}"#,
            r#"{"action":"set_language","lang":"EN"}"#,
            r#"{"action":"set_language"}"#,
            r#"{"action":"wait_for","selector":"a\nb"}"#,
        ] {
            assert!(parse_action(line).is_err(), "{line}");
        }
    }
}
