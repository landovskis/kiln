//! The vocabulary the browser driver speaks: what the explore station may do, and what a recorded bug's steps may contain. The
//! station never gets a browser of its own; it sends one JSON action per call to the trusted driver in its sandbox (the script
//! `explore-driver`), which refuses anything outside this list. The replay runs the steps of a bug through the same driver, so
//! both read them with [`parse_action`]. The script mirrors these rules; its own tests pin the same cases.

use serde_json::Value;

/// One thing the station may do in the app. More are added with the station (`click`, `type`, ...); an action not listed is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Go to a page of the app: a path on the app's own origin, never an address.
    Goto { path: String },
    /// Read the visible text of the first element matching the selector.
    ReadText { selector: String },
    /// Take a picture of the page; the name is where it is kept in the sandbox's scratch folder.
    Screenshot { name: String },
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
            r#"{"action":"click","selector":"a"}"#,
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
}
