//! A work item's state and label changes, with who made them and when, and the rules that read them.
//!
//! The rules do no I/O: they take the events a tracker part ([`crate::tracker::WorkItemHistory`]) read, oldest first.
//! The history holds no event for the work item's creation, so a work item's first state is known only when the first
//! `State` change names it in `from`: a stay in it before that change has no start and is never counted.

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    /// The tracker's id of the actor; empty when the tracker names none.
    pub id: String,
    pub kind: ActorKind,
}

/// What made a change. `Unknown` is for an actor a person cannot be told from: a rule that trusts a person refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorKind {
    Person,
    /// An integration acting for itself (a bot).
    Bot,
    /// An app's own user.
    App,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The state changed; `from` is `None` for the first state.
    State {
        from: Option<String>,
        to: String,
    },
    LabelAdded(String),
    LabelRemoved(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEvent {
    /// Milliseconds since the Unix epoch.
    pub at: i64,
    pub actor: Actor,
    pub change: Change,
}

/// The latest event that moved the work item out of `state`, whatever it moved to. A later move back into `state` is
/// not an exit and does not hide it.
pub fn last_move_out_of<'a>(ev: &'a [HistoryEvent], state: &str) -> Option<&'a HistoryEvent> {
    ev.iter().rev().find(|e| matches!(&e.change, Change::State { from: Some(f), .. } if f == state))
}

/// When the work item last entered `state`.
pub fn entered_at(ev: &[HistoryEvent], state: &str) -> Option<i64> {
    ev.iter().rev().find_map(|e| match &e.change {
        Change::State { to, .. } if to == state => Some(e.at),
        _ => None,
    })
}

/// Milliseconds the work item spent in any of `states`. A stay still open counts until `until`; a move from one of
/// `states` to another is one stay.
pub fn time_in_states(ev: &[HistoryEvent], states: &[&str], until: i64) -> i64 {
    let mut total = 0;
    let mut since: Option<i64> = None;
    for e in ev {
        let Change::State { to, .. } = &e.change else { continue };
        let inside = states.contains(&to.as_str());
        match (since, inside) {
            (None, true) => since = Some(e.at),
            (Some(start), false) => {
                total += (e.at - start).max(0);
                since = None;
            }
            _ => {}
        }
    }
    total + since.map_or(0, |start| (until - start).max(0))
}

/// Milliseconds during which the work item had at least one of `labels`, from its being added to its being removed; a
/// label still on counts until `until`.
pub fn label_time(ev: &[HistoryEvent], labels: &[&str], until: i64) -> i64 {
    let mut total = 0;
    let mut on: Vec<&str> = Vec::new();
    let mut since: Option<i64> = None;
    for e in ev {
        match &e.change {
            Change::LabelAdded(l) if labels.contains(&l.as_str()) && !on.contains(&l.as_str()) => on.push(l),
            Change::LabelRemoved(l) => on.retain(|o| o != l),
            _ => continue,
        }
        match (since, on.is_empty()) {
            (None, false) => since = Some(e.at),
            (Some(start), true) => {
                total += (e.at - start).max(0);
                since = None;
            }
            _ => {}
        }
    }
    total + since.map_or(0, |start| (until - start).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person() -> Actor {
        Actor { id: "u1".into(), kind: ActorKind::Person }
    }

    fn moved(at: i64, from: Option<&str>, to: &str) -> HistoryEvent {
        HistoryEvent { at, actor: person(), change: Change::State { from: from.map(str::to_string), to: to.to_string() } }
    }

    fn label(at: i64, name: &str, added: bool) -> HistoryEvent {
        let change = if added { Change::LabelAdded(name.to_string()) } else { Change::LabelRemoved(name.to_string()) };
        HistoryEvent { at, actor: person(), change }
    }

    #[test]
    fn last_move_out_of_finds_the_latest_exit() {
        let ev = [moved(1, None, "A"), moved(2, Some("A"), "B"), moved(3, Some("B"), "A"), moved(4, Some("A"), "C")];
        assert_eq!(last_move_out_of(&ev, "A").unwrap().at, 4);
        assert_eq!(last_move_out_of(&ev, "B").unwrap().at, 3);
        assert!(last_move_out_of(&ev, "C").is_none());
    }

    #[test]
    fn a_move_back_in_after_the_exit_is_not_an_exit() {
        let ev = [moved(1, None, "A"), moved(2, Some("A"), "B"), moved(3, Some("B"), "A")];
        assert_eq!(last_move_out_of(&ev, "A").unwrap().at, 2);
    }

    #[test]
    fn entered_at_is_the_latest_entry() {
        let ev = [moved(1, None, "A"), moved(2, Some("A"), "B"), moved(3, Some("B"), "A")];
        assert_eq!(entered_at(&ev, "A"), Some(3));
        assert_eq!(entered_at(&ev, "B"), Some(2));
        assert_eq!(entered_at(&ev, "Z"), None);
    }

    #[test]
    fn time_in_states_sums_stays_and_counts_an_open_stay_until_now() {
        let ev = [moved(0, None, "Todo"), moved(10, Some("Todo"), "Work"), moved(30, Some("Work"), "Review"), moved(35, Some("Review"), "Work")];
        assert_eq!(time_in_states(&ev, &["Work"], 100), 20 + 65);
        // Work to Review is one stay when both count.
        assert_eq!(time_in_states(&ev, &["Work", "Review"], 100), 90);
        assert_eq!(time_in_states(&ev, &["Done"], 100), 0);
    }

    #[test]
    fn label_time_counts_add_to_remove() {
        let ev = [label(5, "wait", true), label(15, "wait", false), label(20, "wait", true), label(25, "other", true)];
        assert_eq!(label_time(&ev, &["wait"], 50), 10 + 30);
        // Two labels on at once count once.
        let overlap = [label(0, "a", true), label(5, "b", true), label(10, "a", false), label(20, "b", false)];
        assert_eq!(label_time(&overlap, &["a", "b"], 50), 20);
    }
}
