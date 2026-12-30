//! The `[notify]` section of `kiln.toml`.

/// The waits a person is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// A plan waiting for approval (`Plan Review`).
    Plan,
    /// A pull request waiting for review (`In Review`).
    Pull,
    /// A hand-back waiting for a decision (`Handed Back`).
    HandBack,
    /// A feature request's questions waiting for answers (`Needs answers`).
    Answers,
    /// A feature's specification waiting for approval (`Spec review`).
    Spec,
    /// A bug an exploratory run found, waiting for a person to judge it (`Bug review`). Told once per run, on the run's work item.
    Bug,
}

impl Gate {
    /// Whether the wait is for the person who made the request, before the configured one.
    pub fn is_the_requesters(self) -> bool {
        matches!(self, Gate::Answers | Gate::Spec)
    }
}

/// The people to notify (Linear users, by email) and how often to remind them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyConfig {
    /// Whether `kiln.toml` has a `[notify]` section. Without one nobody is notified and nothing is handed back for want of a person.
    pub configured: bool,
    pub owner: Option<String>,
    pub plan: Option<String>,
    pub pull: Option<String>,
    pub handback: Option<String>,
    pub escalate_after_hours: u32,
    pub escalate_max_reminders: u32,
}

impl Default for NotifyConfig {
    /// No one to tell, the default reminders: what a configuration without a `[notify]` section holds.
    fn default() -> Self {
        NotifyConfig {
            configured: false,
            owner: None,
            plan: None,
            pull: None,
            handback: None,
            escalate_after_hours: DEFAULT_ESCALATE_AFTER_HOURS,
            escalate_max_reminders: DEFAULT_ESCALATE_MAX_REMINDERS,
        }
    }
}

impl NotifyConfig {
    /// Whether anyone is named to be told: the owner or a person of a gate.
    pub fn has_person(&self) -> bool {
        [&self.owner, &self.plan, &self.pull, &self.handback].iter().any(|p| p.is_some())
    }

    /// The person for the gate: its own key, else the owner.
    pub fn person_for(&self, gate: Gate) -> Option<&str> {
        let own = match gate {
            Gate::Plan => &self.plan,
            Gate::Pull => &self.pull,
            Gate::HandBack => &self.handback,
            // The requesters' (the owner stands in when they cannot be told) and the owner's alone: no key of their own yet.
            Gate::Answers | Gate::Spec | Gate::Bug => &None,
        };
        own.as_deref().or(self.owner.as_deref())
    }
}

const DEFAULT_ESCALATE_AFTER_HOURS: u32 = 4;
const DEFAULT_ESCALATE_MAX_REMINDERS: u32 = 3;
const KEYS: [&str; 6] = ["owner", "plan", "pull", "handback", "escalate_after_hours", "escalate_max_reminders"];

/// Reads `[notify]`: every key is optional, one problem per bad key, whatever the others hold. A person is an email.
pub(crate) fn parse_notify(section: Option<&toml::Value>) -> Result<NotifyConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["notify must be a table".to_string()]),
    };
    let mut person = |key: &str| match table.get(key) {
        None => None,
        Some(toml::Value::String(s)) if s.contains('@') && !s.contains(char::is_whitespace) => Some(s.clone()),
        Some(_) => {
            problems.push(format!("notify.{key} must be an email address"));
            None
        }
    };
    let (owner, plan, pull, handback) = (person("owner"), person("plan"), person("pull"), person("handback"));
    let mut count = |key: &str, default: u32| match table.get(key) {
        None => default,
        Some(toml::Value::Integer(n)) if *n > 0 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push(format!("notify.{key} must be a whole number above 0"));
            default
        }
    };
    let escalate_after_hours = count("escalate_after_hours", DEFAULT_ESCALATE_AFTER_HOURS);
    let escalate_max_reminders = count("escalate_max_reminders", DEFAULT_ESCALATE_MAX_REMINDERS);
    let mut unknown: Vec<&String> = table.keys().filter(|k| !KEYS.contains(&k.as_str())).collect();
    unknown.sort();
    problems.extend(unknown.into_iter().map(|k| format!("notify.{k} is not a setting")));
    if problems.is_empty() {
        Ok(NotifyConfig { configured: section.is_some(), owner, plan, pull, handback, escalate_after_hours, escalate_max_reminders })
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_text: &str) -> Result<NotifyConfig, Vec<String>> {
        let value: toml::Value = toml::from_str(toml_text).unwrap();
        parse_notify(value.get("notify"))
    }

    #[test]
    fn defaults_are_four_hours_and_three_reminders() {
        let c = parse("[notify]\nowner = \"ada@example.com\"\n").unwrap();
        assert_eq!((c.escalate_after_hours, c.escalate_max_reminders), (4, 3));
        assert_eq!(c.owner.as_deref(), Some("ada@example.com"));
        let absent = parse_notify(None).unwrap();
        assert_eq!((absent.owner, absent.escalate_after_hours, absent.escalate_max_reminders), (None, 4, 3));
    }

    #[test]
    fn an_absent_section_is_told_from_an_empty_one() {
        assert!(!parse_notify(None).unwrap().configured);
        assert!(parse("[notify]\n").unwrap().configured);
        assert!(parse("[notify]\nplan = \"a@b.c\"\n").unwrap().configured);
    }

    #[test]
    fn a_person_is_named_by_the_owner_or_any_gate() {
        assert!(!parse_notify(None).unwrap().has_person());
        assert!(parse("[notify]\nowner = \"a@b.c\"\n").unwrap().has_person());
        assert!(parse("[notify]\npull = \"a@b.c\"\n").unwrap().has_person());
    }

    #[test]
    fn an_unknown_key_is_refused() {
        let problems = parse("[notify]\nowner = \"ada@example.com\"\nescalate = 3\n").unwrap_err();
        assert_eq!(problems, ["notify.escalate is not a setting"]);
    }

    #[test]
    fn a_per_gate_person_overrides_the_owner() {
        let c = parse("[notify]\nowner = \"o@example.com\"\npull = \"p@example.com\"\n").unwrap();
        assert_eq!(c.person_for(Gate::Pull), Some("p@example.com"));
        assert_eq!(c.person_for(Gate::Plan), Some("o@example.com"));
        assert_eq!(c.person_for(Gate::HandBack), Some("o@example.com"));
        assert_eq!(parse_notify(None).unwrap().person_for(Gate::Plan), None);
    }

    #[test]
    fn the_feature_gates_are_the_owners_until_they_have_keys_of_their_own() {
        let c = parse("[notify]\nowner = \"o@example.com\"\nplan = \"p@example.com\"\nhandback = \"h@example.com\"\n").unwrap();
        assert_eq!(c.person_for(Gate::Answers), Some("o@example.com"));
        assert_eq!(c.person_for(Gate::Spec), Some("o@example.com"));
        assert_eq!(parse_notify(None).unwrap().person_for(Gate::Answers), None);
    }

    #[test]
    fn a_bug_is_the_owners_to_judge_and_no_requesters() {
        let c = parse("[notify]\nowner = \"o@example.com\"\nplan = \"p@example.com\"\n").unwrap();
        assert_eq!(c.person_for(Gate::Bug), Some("o@example.com"));
        assert!(!Gate::Bug.is_the_requesters());
        assert_eq!(parse_notify(None).unwrap().person_for(Gate::Bug), None);
    }

    #[test]
    fn a_bad_value_is_a_problem_each() {
        let problems = parse("[notify]\nowner = \"nobody\"\nescalate_after_hours = 0\nescalate_max_reminders = \"x\"\nhandback = 3\n").unwrap_err();
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(parse("notify = 3").is_err());
    }
}
