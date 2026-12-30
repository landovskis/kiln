//! A hand-back as a board status: the move into Handed Back, and the rule that reads who moved a work item out of it.
//!
//! `labels_to_clear` does no I/O: it takes the history a tracker part read, oldest first.

use kiln_core::history::{ActorKind, Change, HistoryEvent, entered_at, last_move_out_of};
use kiln_core::place::PlaceConfig;
use kiln_core::tracker::WorkItemWriter;

/// Moves the work item to the Handed Back status; nothing when the status is not configured. Called last in a
/// hand-back, after its label and comment, so a pass cut short leaves the work item findable by its label.
pub(crate) fn enter_handed_back(writer: &dyn WorkItemWriter, place: &PlaceConfig, id: &str) -> Result<(), String> {
    let Some(state) = &place.handed_back else { return Ok(()) };
    writer.set_state(id, state).map_err(|e| format!("{id}: the issue could not be moved to {state}: {e}"))
}

/// The wait labels among `labels_now` to remove: those of a work item that is out of `handed_back` now, whose latest
/// move out came after its latest entry and was made by a person `trusted` says is trusted, and only the labels whose
/// latest addition came before that move: a label added later is held for a new reason, and a label with no addition
/// in the history cannot be told, so both stay. The caller lists only work items that are not in `handed_back` now:
/// the rule reads the history, not the current state. A work item still in it,
/// one with no entry into it, or one moved out by a bot, an app, an unknown actor or an untrusted person keeps its
/// labels: nothing is guessed.
pub(crate) fn labels_to_clear(
    events: &[HistoryEvent],
    labels_now: &[String],
    wait_labels: &[String],
    handed_back: &str,
    trusted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let Some(entered) = entered_at(events, handed_back) else { return vec![] };
    let Some(out) = last_move_out_of(events, handed_back) else { return vec![] };
    if out.at <= entered || out.actor.kind != ActorKind::Person || !trusted(&out.actor.id) {
        return vec![];
    }
    let added_before_exit = |label: &String| {
        let latest = events.iter().rev().find(|e| matches!(&e.change, Change::LabelAdded(l) if l == label));
        latest.is_some_and(|e| e.at < out.at)
    };
    wait_labels.iter().filter(|w| labels_now.contains(w) && added_before_exit(w)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::history::Actor;
    use kiln_core::tracker::SourceError;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Writer {
        calls: RefCell<Vec<String>>,
    }

    impl WorkItemWriter for Writer {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("comment {id} {body}"));
            Ok(())
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("state {id} {state}"));
            Ok(())
        }
        fn add_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("label {id} {label}"));
            Ok(())
        }
        fn remove_label(&self, id: &str, label: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("unlabel {id} {label}"));
            Ok(())
        }
    }

    fn place(handed_back: Option<&str>) -> PlaceConfig {
        PlaceConfig {
            intake: "Todo".into(),
            fallback: vec![],
            working: "In Progress".into(),
            review: "In Review".into(),
            closed: vec![],
            wait_labels: vec!["needs-review".into()],
            plan_review: None,
            handed_back: handed_back.map(str::to_string),
            feature: None,
            bug_review: None,
        }
    }

    #[test]
    fn enter_sets_the_state_when_configured() {
        let w = Writer::default();
        enter_handed_back(&w, &place(Some("Handed Back")), "CLM-1").unwrap();
        assert_eq!(*w.calls.borrow(), ["state CLM-1 Handed Back"]);
    }

    #[test]
    fn enter_does_nothing_when_unset() {
        let w = Writer::default();
        enter_handed_back(&w, &place(None), "CLM-1").unwrap();
        assert!(w.calls.borrow().is_empty());
    }

    fn actor(kind: ActorKind) -> Actor {
        Actor { id: "u1".into(), kind }
    }

    fn moved(at: i64, by: Actor, from: Option<&str>, to: &str) -> HistoryEvent {
        HistoryEvent { at, actor: by, change: Change::State { from: from.map(str::to_string), to: to.to_string() } }
    }

    fn added(at: i64, name: &str) -> HistoryEvent {
        HistoryEvent { at, actor: actor(ActorKind::Bot), change: Change::LabelAdded(name.to_string()) }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn clear(events: &[HistoryEvent], trusted: bool) -> Vec<String> {
        labels_to_clear(events, &strings(&["needs-review", "other"]), &strings(&["needs-review", "blocked"]), "Handed Back", &|_| trusted)
    }

    #[test]
    fn labels_to_clear_names_wait_labels_when_a_trusted_person_moved_it_out() {
        let ev = [
            added(1, "needs-review"),
            moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"),
            moved(2, actor(ActorKind::Person), Some("Handed Back"), "In Progress"),
        ];
        assert_eq!(clear(&ev, true), ["needs-review"]);
    }

    #[test]
    fn labels_to_clear_keeps_a_label_added_after_the_move_out() {
        let ev = [
            added(1, "needs-review"),
            moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"),
            moved(2, actor(ActorKind::Person), Some("Handed Back"), "In Progress"),
            added(3, "needs-review"),
        ];
        assert!(clear(&ev, true).is_empty());
    }

    #[test]
    fn labels_to_clear_keeps_a_label_with_no_add_in_the_history() {
        let ev = [moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"), moved(2, actor(ActorKind::Person), Some("Handed Back"), "In Progress")];
        assert!(clear(&ev, true).is_empty());
    }

    #[test]
    fn labels_to_clear_clears_only_the_labels_added_before_the_move_out() {
        let ev = [
            added(1, "needs-review"),
            moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"),
            moved(2, actor(ActorKind::Person), Some("Handed Back"), "In Progress"),
            added(3, "blocked"),
        ];
        let now = strings(&["needs-review", "blocked"]);
        assert_eq!(labels_to_clear(&ev, &now, &strings(&["needs-review", "blocked"]), "Handed Back", &|_| true), ["needs-review"]);
    }

    #[test]
    fn labels_to_clear_is_empty_while_it_is_still_in_handed_back() {
        let ev = [
            moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"),
            moved(2, actor(ActorKind::Person), Some("Handed Back"), "In Progress"),
            moved(3, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"),
        ];
        assert!(clear(&ev, true).is_empty());
    }

    #[test]
    fn labels_to_clear_is_empty_when_the_mover_is_not_trusted() {
        let by = |kind| [moved(1, actor(ActorKind::Bot), Some("In Progress"), "Handed Back"), moved(2, actor(kind), Some("Handed Back"), "In Progress")];
        assert!(clear(&by(ActorKind::Person), false).is_empty());
        for kind in [ActorKind::Bot, ActorKind::App, ActorKind::Unknown] {
            assert!(clear(&by(kind), true).is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn labels_to_clear_is_empty_when_history_has_no_entry_into_handed_back() {
        let ev = [moved(1, actor(ActorKind::Person), None, "Todo"), moved(2, actor(ActorKind::Person), Some("Todo"), "In Progress")];
        assert!(clear(&ev, true).is_empty());
        assert!(clear(&[], true).is_empty());
    }
}
