//! The catalogue of the page's strings, in English and French. Only the English renders until the whole workbench gets a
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

    /// The English text with every `{name}` of `values` replaced.
    pub fn fill_all(&self, values: &[(&str, &str)]) -> String {
        values.iter().fold(self.en.to_string(), |text, (name, value)| text.replace(&format!("{{{name}}}"), value))
    }
}

/// The form of a counted string for `count`, each language by its own rule: English takes `one` for 1 only, French for
/// 0 and 1.
pub fn plural(count: u32, one: Text, other: Text) -> Text {
    Text { en: if count == 1 { one.en } else { other.en }, fr: if count <= 1 { one.fr } else { other.fr } }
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
    DAEMON_STALE = "daemon_stale": "Daemon status out of date", "État du démon périmé";
    DAEMON_UNKNOWN = "daemon_unknown": "Daemon status unknown · No heartbeat recorded", "État du démon inconnu · Aucun signal enregistré";
    DAEMON_STOPPED = "daemon_stopped": "Daemon stopped at {time}", "Démon arrêté à {time}";
    DAEMON_OK = "daemon_ok": "Daemon heartbeat received within the last minute", "Signal du démon reçu dans la dernière minute";
    DAEMON_LATE = "daemon_late": "No daemon heartbeat for {age}", "Aucun signal du démon depuis {age}";
    DAEMON_HEALTH = "daemon_health": "Daemon health", "État du démon";
    LAST_SWEEP = "last_sweep": "Last sweep started at {time}", "Dernier balayage lancé à {time}";
    LAST_IMPLEMENTATION = "last_implementation": "Implementation ended at {time} · {advanced} advanced · {back} handed back", "Implémentation terminée à {time} · {advanced} en progrès · {back} renvoyés";
    STALLED_ONE = "stalled_one": "1 issue stalled", "1 ticket bloqué";
    STALLED_MANY = "stalled_many": "{count} issues stalled", "{count} tickets bloqués";
    NO_FAILURES = "no_failures": "No unresolved station failures in active work", "Aucun échec de poste non résolu dans les travaux en cours";
    STATION_SUCCESS = "station_success": "{station} succeeded at {time}", "{station} a réussi à {time}";
    UNTITLED_WORK_ITEM = "untitled_work_item": "Untitled work item", "Élément de travail sans titre";
    STALLED = "stalled": "Stalled", "Bloqué";
    STALL_REASON = "stall_reason": "Why stalled? {reason}", "Pourquoi ce blocage? {reason}";
    NO_REASON = "no_reason": "Kiln recorded no failure details.", "Kiln n’a enregistré aucun détail sur l’échec.";
    SANDBOX_CREATE = "sandbox_create": "Kiln could not create the sandbox for {station}.", "Kiln n’a pas pu créer le bac à sable pour {station}.";
    NO_CAUSE = "no_cause": "The underlying error was not recorded.", "L’erreur sous-jacente n’a pas été enregistrée.";
    LAST_FAILURE = "last_failure": "Last attempt failed · {station} · {time} — {reason}", "Dernière tentative échouée · {station} · {time} — {reason}";
    FAILED_ONCE = "failed_once": "{station} failed at {time}", "Échec de {station} à {time}";
    FAILED_MANY = "failed_many": "{station} failed {count} times in a row · Last attempt at {time}", "{station} a échoué {count} fois de suite · Dernière tentative à {time}";
    RUNNING_NOW = "running_now": "Running", "En cours";
    RECENTLY_COMPLETED = "recently_completed": "Recently Completed", "Termin\u{e9}s r\u{e9}cemment";
    NEEDS_ATTENTION = "needs_attention": "Needs Attention", "\u{c0} traiter";
    NOTHING_COMPLETED = "nothing_completed": "Nothing completed in the last 7 days.", "Rien n\u{2019}a \u{e9}t\u{e9} termin\u{e9} au cours des 7 derniers jours.";
    NOTHING_NEEDS_ATTENTION = "nothing_needs_attention": "Nothing needs your attention.", "Rien ne demande votre attention.";
    COMPLETED_AT = "completed_at": "completed {time}", "termin\u{e9} le {time}";
    READING_COMPLETED = "reading_completed": "Waiting for the first reading of completed issues.", "En attente du premier relev\u{e9} des tickets termin\u{e9}s.";
    READING_ATTENTION = "reading_attention": "Waiting for the first reading of what needs attention.", "En attente du premier relev\u{e9} de ce qui est \u{e0} traiter.";
    NOTHING_RUNNING = "nothing_running": "Nothing is running.", "Rien n\u{2019}est en cours.";
    READING_RUNNING = "reading_running": "Waiting for the first reading of what is running.", "En attente du premier relev\u{e9} de ce qui est en cours.";
    RUNNING_OLD = "running_old": "This list has not updated for a while. It may be old.", "Cette liste n'a pas \u{e9}t\u{e9} actualis\u{e9}e depuis un moment. Elle est peut-\u{ea}tre p\u{e9}rim\u{e9}e.";
    GATE_NAME = "gate_name": "{name} gate", "contr\u{f4}le {name}";
    RUNNING_FOR = "running_for": "running {time}", "en cours depuis {time}";
    LAST_ACTION = "last_action": "last action {time} ago", "derni\u{e8}re action il y a {time}";
    FINISHED_WAITING = "finished_waiting": "finished, waiting to be collected", "termin\u{e9}, en attente de collecte";
    ACTIVITY = "activity": "Activity", "Activit\u{e9}";
    ACTIONS_LINK = "actions_link": "Actions", "Actions";
    READING_ACTIVITY = "reading_activity": "Waiting for the first reading of this run.", "En attente du premier relev\u{e9} de cette ex\u{e9}cution.";
    NO_SUCH_RUN = "no_such_run": "No such run is recorded.", "Aucune ex\u{e9}cution de ce type n\u{2019}est enregistr\u{e9}e.";
    BACK_TO_OVERVIEW = "back_to_overview": "Back to the overview", "Retour \u{e0} la vue d\u{2019}ensemble";
    ACTIVITY_OLD = "activity_old": "This page has not updated for a while. It may be old.", "Cette page n\u{2019}a pas \u{e9}t\u{e9} actualis\u{e9}e depuis un moment. Elle est peut-\u{ea}tre p\u{e9}rim\u{e9}e.";
    STARTED = "started": "Started {time}", "D\u{e9}marr\u{e9}e le {time}";
    TIMES_LOCAL = "times_local": "Times are local.", "Les heures sont locales.";
    WITHHELD = "withheld": "The credential scan refused this run\u{2019}s output, so its actions were removed.", "L\u{2019}analyse des identifiants a refus\u{e9} la sortie de cette ex\u{e9}cution\u{a0}; ses actions ont donc \u{e9}t\u{e9} supprim\u{e9}es.";
    CAPPED = "capped": "This run did more than is kept. Its later actions were not recorded.", "Cette ex\u{e9}cution a d\u{e9}pass\u{e9} ce qui est conserv\u{e9}. Ses derni\u{e8}res actions n\u{2019}ont pas \u{e9}t\u{e9} enregistr\u{e9}es.";
    EARLIER_ONE_NOT_SHOWN = "earlier_one_not_shown": "{count} earlier action not shown", "{count} action ant\u{e9}rieure non affich\u{e9}e";
    EARLIER_NOT_SHOWN = "earlier_not_shown": "{count} earlier actions not shown", "{count} actions ant\u{e9}rieures non affich\u{e9}es";
    NO_ACTIONS = "no_actions": "No actions are recorded for this run.", "Aucune action n\u{2019}est enregistr\u{e9}e pour cette ex\u{e9}cution.";
    STATE_RUNNING = "state_running": "running", "en cours";
    STATE_INTERRUPTED = "state_interrupted": "interrupted", "interrompue";
    STATE_SUCCEEDED = "state_succeeded": "succeeded", "r\u{e9}ussie";
    STATE_LIMIT_REACHED = "state_limit_reached": "limit reached", "limite atteinte";
    STATE_LOGIN_ERROR = "state_login_error": "login error", "erreur de connexion";
    STATE_FAILED = "state_failed": "failed", "\u{e9}chou\u{e9}e";
    STATE_NO_RESULT = "state_no_result": "no result", "aucun r\u{e9}sultat";
    DELIVERY = "delivery": "Delivery", "Livraison";
    NOTHING_MEASURED = "nothing_measured": "No figures yet. Run kiln-runtime metrics to measure the line.", "Aucun chiffre pour l\u{2019}instant. Lancez kiln-runtime metrics pour mesurer la cha\u{ee}ne.";
    READING_METRICS = "reading_metrics": "Waiting for the first reading of the delivery figures.", "En attente du premier relev\u{e9} des chiffres de livraison.";
    METRICS_REQUEST = "metrics_request": "{count} request", "{count} demande";
    METRICS_REQUESTS = "metrics_requests": "{count} requests", "{count} demandes";
    METRICS_LEAD = "metrics_lead": "Lead time: median {median}, 90th percentile {p90}", "D\u{e9}lai de livraison\u{a0}: m\u{e9}diane {median}, 90e centile {p90}";
    METRICS_FEATURE_LEAD_ONE = "metrics_feature_lead_one": "Feature lead time: {median} (1 feature, request to done)", "D\u{e9}lai de livraison d\u{2019}une fonctionnalit\u{e9}\u{a0}: {median} (1 fonctionnalit\u{e9}, de la demande \u{e0} la fin)";
    METRICS_FEATURE_LEAD = "metrics_feature_lead": "Feature lead time: median {median} ({count} features, request to done)", "D\u{e9}lai de livraison des fonctionnalit\u{e9}s\u{a0}: m\u{e9}diane {median} ({count} fonctionnalit\u{e9}s, de la demande \u{e0} la fin)";
    METRICS_WAIT = "metrics_wait": "Waiting for a person: {share} of lead time", "Attente d\u{2019}une personne\u{a0}: {share} du d\u{e9}lai de livraison";
    METRICS_FAILURE = "metrics_failure": "Changes that failed: {share} of {count} deployed batches", "Changements en \u{e9}chec\u{a0}: {share} des {count} lots d\u{e9}ploy\u{e9}s";
    METRICS_FAILURE_ONE = "metrics_failure_one": "Changes that failed: {share} of 1 deployed batch", "Changements en \u{e9}chec\u{a0}: {share} du lot d\u{e9}ploy\u{e9}";
    METRICS_NO_BATCH = "metrics_no_batch": "Changes that failed: no deployed batch", "Changements en \u{e9}chec\u{a0}: aucun lot d\u{e9}ploy\u{e9}";
    METRICS_KINDS = "metrics_kinds": "Waiting time measured on {built} requests of the built line and {past} of past work", "Temps d\u{2019}attente mesur\u{e9} sur {built} demandes de la cha\u{ee}ne actuelle et {past} du travail pass\u{e9}";
    METRICS_HAND_BACK = "metrics_hand_back": "{count} hand-back", "{count} renvoi";
    METRICS_HAND_BACKS = "metrics_hand_backs": "{count} hand-backs", "{count} renvois";
    METRICS_REASON = "metrics_reason": "{count} x {reason}", "{count} x {reason}";
    METRICS_LEFT_OUT_ONE = "metrics_left_out_one": "{count} work item left out: its history could not be read.", "{count} ticket \u{e9}cart\u{e9}\u{a0}: son historique n\u{2019}a pas pu \u{ea}tre lu.";
    METRICS_LEFT_OUT = "metrics_left_out": "{count} work items left out: their history could not be read.", "{count} tickets \u{e9}cart\u{e9}s\u{a0}: leur historique n\u{2019}a pas pu \u{ea}tre lu.";
    PROJECTS = "projects": "Projects", "Projets";
    CHANGES_APPLY = "changes_apply": "A change applies from the next pass.", "Un changement s\u{2019}applique \u{e0} partir du prochain passage.";
    READING_PROJECTS = "reading_projects": "Waiting for the first reading from the line.", "En attente du premier relev\u{e9} de la cha\u{ee}ne.";
    NO_PROJECTS = "no_projects": "No projects are recorded yet.", "Aucun projet n\u{2019}est encore enregistr\u{e9}.";
    PROJECT_RUNNING = "project_running": "Running", "Actif";
    PROJECT_PAUSED = "project_paused": "Paused", "En pause";
    PAUSE = "pause": "Pause", "Suspendre";
    RESUME = "resume": "Resume", "Reprendre";
    ACTION_NAMED = "action_named": "{action} {name}", "{action} {name}";
    CONFIRM_RESUME = "confirm_resume": "Resume {name}? Kiln may start work on it, which spends API credit.", "Reprendre {name}\u{a0}? Kiln pourrait commencer \u{e0} y travailler, ce qui consomme du cr\u{e9}dit d\u{2019}API.";
    CHANGE_BUSY = "change_busy": "The store is busy. Nothing changed; try again.", "La base de donn\u{e9}es est occup\u{e9}e. Rien n\u{2019}a chang\u{e9}\u{a0}; r\u{e9}essayez.";
    CHANGE_NOT_RECORDED = "change_not_recorded": "Nothing is recorded yet. Start a kiln-runtime daemon of this version (upgrade and restart an older one). It records the projects after its first live run of a loop.", "Rien n\u{2019}est encore enregistr\u{e9}. D\u{e9}marrez un d\u{e9}mon kiln-runtime de cette version (mettez \u{e0} jour et red\u{e9}marrez un d\u{e9}mon plus ancien). Il enregistre les projets apr\u{e8}s sa premi\u{e8}re ex\u{e9}cution r\u{e9}elle d\u{2019}une boucle.";
    CHANGE_FAILED = "change_failed": "The change could not be saved.", "Le changement n\u{2019}a pas pu \u{ea}tre enregistr\u{e9}.";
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
        for key in ["running_now", "nothing_running", "running_for", "last_action", "finished_waiting"].into_iter().chain([
            "activity",
            "withheld",
            "capped",
            "earlier_not_shown",
            "no_actions",
            "no_such_run",
            "actions_link",
            "started",
        ]) {
            assert!(keys.contains(&key), "{key}");
        }
    }

    #[test]
    fn a_count_takes_each_language_s_own_singular() {
        let form = |count| {
            let text = plural(count, EARLIER_ONE_NOT_SHOWN, EARLIER_NOT_SHOWN);
            let n = count.to_string();
            (text.fill("count", &n), text.fr.replace("{count}", &n))
        };
        let both = |en: &str, fr: &str| (en.to_string(), fr.to_string());
        // English counts 0 as a plural, French as a singular.
        assert_eq!(form(0), both("0 earlier actions not shown", "0 action ant\u{e9}rieure non affich\u{e9}e"));
        assert_eq!(form(1), both("1 earlier action not shown", "1 action ant\u{e9}rieure non affich\u{e9}e"));
        assert_eq!(form(2), both("2 earlier actions not shown", "2 actions ant\u{e9}rieures non affich\u{e9}es"));
    }

    #[test]
    fn filling_several_placeholders_replaces_each() {
        let text = Text { en: "median {median}, p90 {p90}", fr: "mediane {median}, p90 {p90}" };
        assert_eq!(text.fill_all(&[("median", "2 h"), ("p90", "1 d")]), "median 2 h, p90 1 d");
    }

    #[test]
    fn filling_replaces_the_placeholder_in_the_english_text() {
        let text = Text { en: "last action {time} ago", fr: "il y a {time}" };
        assert_eq!(text.fill("time", "6 s"), "last action 6 s ago");
    }
}
