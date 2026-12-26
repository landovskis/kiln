//! The catalogue of the page's strings, in English and French. Only the English renders until the whole GUI gets a
//! language switch.

/// One string in both languages. A placeholder is written `{name}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Text {
    pub en: &'static str,
    pub fr: &'static str,
}

impl Text {
    /// The English text with `{name}` replaced by `value`.
    pub fn fill(&self, name: &str, value: &str) -> String {
        self.en.replace(&format!("{{{name}}}"), value)
    }
}

/// Declares each string as a constant and lists it in `CATALOGUE`, so none can be left out of it.
macro_rules! catalogue {
    ($($name:ident = $key:literal: $en:literal, $fr:literal;)*) => {
        $(pub const $name: Text = Text { en: $en, fr: $fr };)*
        /// Every string, by key.
        pub const CATALOGUE: &[(&str, Text)] = &[$(($key, $name)),*];
    };
}

catalogue! {
    RUNNING_NOW = "running_now": "Running now", "En cours";
    NOTHING_RUNNING = "nothing_running": "Nothing is running.", "Rien n\u{2019}est en cours.";
    READING_RUNNING = "reading_running": "Waiting for the first reading of what is running.", "En attente du premier relev\u{e9} de ce qui est en cours.";
    RUNNING_OLD = "running_old": "This list has not updated for a while. It may be old.", "Cette liste n'a pas \u{e9}t\u{e9} actualis\u{e9}e depuis un moment. Elle est peut-\u{ea}tre p\u{e9}rim\u{e9}e.";
    GATE_NAME = "gate_name": "{name} gate", "contr\u{f4}le {name}";
    RUNNING_FOR = "running_for": "running {time}", "en cours depuis {time}";
    LAST_ACTION = "last_action": "last action {time} ago", "derni\u{e8}re action il y a {time}";
    FINISHED_WAITING = "finished_waiting": "finished, waiting to be collected", "termin\u{e9}, en attente de collecte";
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `{name}`s of a text, sorted.
    fn placeholders(text: &str) -> Vec<&str> {
        let mut names: Vec<&str> = text.split('{').skip(1).map(|part| part.split_once('}').expect("a closed placeholder").0).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn every_text_has_both_languages_with_the_same_placeholders() {
        for (key, text) in CATALOGUE {
            assert!(key.is_ascii() && !key.is_empty(), "{key}");
            assert!(!text.en.trim().is_empty() && !text.fr.trim().is_empty(), "{key}");
            assert_eq!(placeholders(text.en), placeholders(text.fr), "{key}");
        }
        let mut keys: Vec<_> = CATALOGUE.iter().map(|(key, _)| *key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), CATALOGUE.len(), "a key is used twice");
        for key in ["running_now", "nothing_running", "running_for", "last_action", "finished_waiting"] {
            assert!(keys.contains(&key), "{key}");
        }
    }

    #[test]
    fn filling_replaces_the_placeholder_in_the_english_text() {
        let text = Text { en: "last action {time} ago", fr: "il y a {time}" };
        assert_eq!(text.fill("time", "6 s"), "last action 6 s ago");
    }
}
