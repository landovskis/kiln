//! The ideate station's proposals, checked in code. The agent replies with one
//! JSON object (`.claude/agents/ideate.md`); `parse_proposals` reads it, and
//! `select` decides which proposals Kiln writes. `IDEATE_SCHEMA` states the
//! shape for `--json-schema`.

use serde_json::Value;

/// The longest title Kiln writes.
pub const MAX_TITLE: usize = 120;

/// The schema handed to `--json-schema`, in plain draft-07.
pub const IDEATE_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["proposals"],
  "properties": {
    "proposals": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["title", "why", "done_when"],
        "properties": {
          "title": { "type": "string" },
          "why": { "type": "string" },
          "done_when": { "type": "array", "items": { "type": "string" } },
          "repo": { "type": ["string", "null"] },
          "project": { "type": ["string", "null"] }
        }
      }
    }
  }
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub title: String,
    pub why: String,
    pub done_when: Vec<String>,
    pub repo: Option<String>,
    pub project: Option<String>,
}

/// A proposal that passed the checks, with its repository settled and its
/// project (the name as the team spells it) validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub proposal: Proposal,
    pub repo: String,
    pub project: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub create: Vec<Checked>,
    /// Title and the reason it was dropped.
    pub dropped: Vec<(String, String)>,
    /// Things worth telling the person that do not drop a proposal.
    pub notes: Vec<String>,
}

fn text_field(item: &Value, key: &str) -> Result<String, String> {
    match item.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("`{key}` must be a string")),
        None => Err(format!("`{key}` is missing")),
    }
}

fn optional_text(item: &Value, key: &str) -> Result<Option<String>, String> {
    match item.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{key}` must be a string or null")),
    }
}

/// Reads the station's reply, naming the first problem. Whether a proposal is
/// good enough to write is `select`'s call, not this one's.
pub fn parse_proposals(text: &str) -> Result<Vec<Proposal>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("the reply is not JSON: {e}"))?;
    let list = match value.get("proposals") {
        Some(Value::Array(list)) => list,
        Some(_) => return Err("`proposals` must be an array".to_string()),
        None => return Err("`proposals` is missing".to_string()),
    };
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let at = |e: String| format!("proposal {}: {e}", i + 1);
        if !item.is_object() {
            return Err(at("must be an object".to_string()));
        }
        let done_when = match item.get("done_when") {
            Some(Value::Array(items)) => items
                .iter()
                .map(|d| d.as_str().map(str::to_string).ok_or_else(|| at("`done_when` must hold strings".to_string())))
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(at("`done_when` must be an array".to_string())),
            None => return Err(at("`done_when` is missing".to_string())),
        };
        out.push(Proposal {
            title: text_field(item, "title").map_err(at)?,
            why: text_field(item, "why").map_err(at)?,
            done_when,
            repo: optional_text(item, "repo").map_err(at)?,
            project: optional_text(item, "project").map_err(at)?,
        });
    }
    Ok(out)
}

/// A title with case, punctuation and whitespace folded away: the key the
/// duplicate check compares. Only letters and digits stay, so "e-mail" and
/// "email" are one title.
pub fn normalise_title(title: &str) -> String {
    title.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Decides which proposals Kiln writes. `existing_titles` are the team's
/// issues in every state; `projects` are the non-paused project names; `repos`
/// are the product's repositories. At most `room` proposals are created.
pub fn select(proposals: Vec<Proposal>, existing_titles: &[String], projects: &[String], repos: &[String], primary: &str, room: usize) -> Selection {
    let mut seen: Vec<String> = existing_titles.iter().map(|t| normalise_title(t)).collect();
    let mut out = Selection::default();
    for mut proposal in proposals {
        if out.create.len() >= room {
            break;
        }
        let original = proposal.title.clone();
        let mut drop = |reason: &str| out.dropped.push((original.clone(), reason.to_string()));
        proposal.title = proposal.title.trim().to_string();
        proposal.done_when.retain(|d| !d.trim().is_empty());
        if proposal.title.is_empty() {
            drop("the title is empty");
            continue;
        }
        if proposal.title.chars().count() > MAX_TITLE {
            drop("the title is longer than 120 characters");
            continue;
        }
        if proposal.why.trim().is_empty() {
            drop("it says nothing about why");
            continue;
        }
        if proposal.done_when.is_empty() {
            drop("it has no done-when");
            continue;
        }
        let repo = match proposal.repo.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            None => primary.to_string(),
            Some(r) => match repos.iter().find(|known| known.as_str() == r) {
                Some(known) => known.clone(),
                None => {
                    drop("its repository is not one of the product's");
                    continue;
                }
            },
        };
        let key = normalise_title(&proposal.title);
        if seen.contains(&key) {
            drop("an issue with this title exists");
            continue;
        }
        seen.push(key);
        let project = match proposal.project.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            None => None,
            Some(wanted) => match projects.iter().find(|p| p.eq_ignore_ascii_case(wanted)) {
                Some(known) => Some(known.clone()),
                None => {
                    out.notes.push(format!("{}: project \"{wanted}\" is not an active project of the team; created with no project", proposal.title));
                    None
                }
            },
        };
        out.create.push(Checked { proposal, repo, project });
    }
    out
}

/// Model text must not open or close the `>>>` block the description ends with.
fn defuse(line: &str) -> String {
    if line.trim_start().starts_with(">>>") { format!("> {line}") } else { line.to_string() }
}

/// The issue description: why, the done-when list, then the collapsible block
/// that names the repository.
pub fn description(c: &Checked) -> String {
    let why: Vec<String> = c.proposal.why.trim().lines().map(defuse).collect();
    let mut out = why.join("\n");
    out.push_str("\n\nDone when:\n");
    for item in &c.proposal.done_when {
        let one_line = item.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("* {one_line}\n"));
    }
    out.push_str(&format!("\n>>> Agent notes\nRepo: {}\nProposed by Kiln's ideate loop.\n>>>\n", c.repo));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn p(title: &str) -> Proposal {
        Proposal {
            title: title.to_string(),
            why: "src/map.rs has no test for the empty case".to_string(),
            done_when: vec!["the empty map renders".to_string()],
            repo: None,
            project: None,
        }
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| i.to_string()).collect()
    }

    fn pick(proposals: Vec<Proposal>, existing: &[&str], room: usize) -> Selection {
        select(proposals, &s(existing), &s(&["Maps", "Auth"]), &s(&["o/primary", "o/other"]), "o/primary", room)
    }

    #[test]
    fn a_title_equal_after_folding_is_a_duplicate() {
        let sel = pick(vec![p("Fix  the Map!")], &["fix the map"], 5);
        assert!(sel.create.is_empty());
        assert_eq!(sel.dropped.len(), 1);
        assert_eq!(sel.dropped[0].0, "Fix  the Map!");
    }

    #[test]
    fn a_proposal_without_done_when_is_dropped() {
        let mut bad = p("Add a test");
        bad.done_when.clear();
        let mut blank = p("Add another");
        blank.done_when = s(&["  "]);
        let sel = pick(vec![bad, blank], &[], 5);
        assert!(sel.create.is_empty());
        assert_eq!(sel.dropped.len(), 2);
    }

    #[test]
    fn a_blank_title_or_why_is_dropped() {
        let mut no_why = p("Add a test");
        no_why.why = " ".to_string();
        let sel = pick(vec![p("  "), no_why], &[], 5);
        assert!(sel.create.is_empty());
        assert_eq!(sel.dropped.len(), 2);
    }

    #[test]
    fn punctuation_inside_a_word_folds_away_too() {
        for (a, b) in
            [("Add e-mail check", "Add email check"), ("Don't crash", "Dont crash"), ("Fix CI/CD", "fix cicd"), ("Add  a MAP test!", "add a map test")]
        {
            assert_eq!(normalise_title(a), normalise_title(b), "{a:?} vs {b:?}");
        }
        assert_ne!(normalise_title("a b"), normalise_title("ab c"));
    }

    #[test]
    fn a_title_over_120_characters_is_dropped() {
        let long = "x".repeat(121);
        let ok = "y".repeat(120);
        let sel = pick(vec![p(&long), p(&format!("  {ok}  "))], &[], 5);
        assert_eq!(sel.create.len(), 1);
        assert_eq!(sel.create[0].proposal.title, ok);
        assert_eq!(sel.dropped.len(), 1);
    }

    #[test]
    fn only_the_first_room_proposals_are_selected() {
        let sel = pick(vec![p("One"), p("Two"), p("Three")], &[], 2);
        let titles: Vec<_> = sel.create.iter().map(|c| c.proposal.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);
    }

    #[test]
    fn a_duplicate_does_not_use_up_room() {
        let sel = pick(vec![p("One"), p("Two"), p("Three")], &["one"], 2);
        let titles: Vec<_> = sel.create.iter().map(|c| c.proposal.title.as_str()).collect();
        assert_eq!(titles, ["Two", "Three"]);
    }

    #[test]
    fn an_unknown_or_paused_project_is_created_without_a_project_and_noted() {
        let mut one = p("One");
        one.project = Some("Billing".to_string());
        let mut two = p("Two");
        two.project = Some("maps".to_string());
        let sel = pick(vec![one, two], &[], 5);
        assert_eq!(sel.create.len(), 2);
        assert_eq!(sel.create[0].project, None);
        assert_eq!(sel.create[1].project.as_deref(), Some("Maps"));
        assert_eq!(sel.notes.len(), 1);
        assert!(sel.notes[0].contains("Billing"), "{:?}", sel.notes);
    }

    #[test]
    fn a_missing_repo_means_the_primary_and_an_unknown_repo_drops() {
        let mut other = p("Two");
        other.repo = Some("o/other".to_string());
        let mut unknown = p("Three");
        unknown.repo = Some("x/nope".to_string());
        let sel = pick(vec![p("One"), other, unknown], &[], 5);
        let repos: Vec<_> = sel.create.iter().map(|c| c.repo.as_str()).collect();
        assert_eq!(repos, ["o/primary", "o/other"]);
        assert_eq!(sel.dropped.len(), 1);
        assert_eq!(sel.dropped[0].0, "Three");
    }

    #[test]
    fn two_proposals_with_one_title_create_one() {
        let sel = pick(vec![p("Same"), p("same!")], &[], 5);
        assert_eq!(sel.create.len(), 1);
        assert_eq!(sel.dropped.len(), 1);
    }

    #[test]
    fn the_description_has_why_done_when_and_one_agent_notes_block() {
        let mut one = p("One");
        one.why = "line one\n>>>\nline three".to_string();
        one.done_when = s(&["first", "  >>>  "]);
        let c = Checked { proposal: one, repo: "o/primary".to_string(), project: None };
        let d = description(&c);
        assert!(d.starts_with("line one\n"), "{d}");
        assert!(d.contains("Done when:\n* first\n"), "{d}");
        assert!(d.contains(">>> Agent notes\nRepo: o/primary\n"), "{d}");
        let lines: Vec<_> = d.lines().collect();
        assert_eq!(lines.iter().filter(|l| l.trim() == ">>>").count(), 1, "{d}");
        assert_eq!(lines.last().copied(), Some(">>>"), "{d}");
    }

    #[test]
    fn parse_proposals_reads_the_schema_shape() {
        let text = json!({"proposals": [
            {"title": "A", "why": "w", "done_when": ["d"], "repo": "o/r", "project": null},
            {"title": "B", "why": "w", "done_when": []}
        ]})
        .to_string();
        let got = parse_proposals(&text).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].repo.as_deref(), Some("o/r"));
        assert_eq!(got[0].project, None);
        assert_eq!(got[1].repo, None);
    }

    #[test]
    fn parse_proposals_refuses_text_that_is_not_the_schema_shape() {
        for bad in [
            "not json",
            "[]",
            r#"{"proposals": 1}"#,
            r#"{}"#,
            r#"{"proposals": [{"why": "w", "done_when": []}]}"#,
            r#"{"proposals": [{"title": 1, "why": "w", "done_when": []}]}"#,
            r#"{"proposals": [{"title": "t", "why": "w", "done_when": "x"}]}"#,
            r#"{"proposals": [{"title": "t", "why": "w", "done_when": [1]}]}"#,
            r#"{"proposals": [{"title": "t", "why": "w", "done_when": [], "repo": 1}]}"#,
        ] {
            assert!(parse_proposals(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_schema_agrees_with_the_parser() {
        let schema: Value = serde_json::from_str(IDEATE_SCHEMA).unwrap();
        let validator = jsonschema::draft7::new(&schema).unwrap();
        for (text, ok) in [
            (r#"{"proposals": []}"#, true),
            (r#"{"proposals": [{"title": "t", "why": "w", "done_when": ["d"], "repo": null}]}"#, true),
            (r#"{"proposals": 1}"#, false),
            (r#"{"proposals": [{"why": "w", "done_when": []}]}"#, false),
            (r#"{"proposals": [{"title": "t", "why": "w", "done_when": [1]}]}"#, false),
        ] {
            let value: Value = serde_json::from_str(text).unwrap();
            assert_eq!(validator.is_valid(&value), ok, "schema: {text}");
            assert_eq!(parse_proposals(text).is_ok(), ok, "parser: {text}");
        }
    }
}
