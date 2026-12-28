//! Telling the person a work item waits for, and reminding them.
//!
//! `on_wait` is called right after a loop moves a work item into a waiting state; `remind_once` is a pass over the team's
//! work items that reminds the person of those that have waited a period, read from the work item's history so a restart
//! does not reset the time. The rules are in `rules.rs`, the settings in `config.rs`.

pub(crate) mod cmd;
pub(crate) mod config;
pub(crate) mod rules;

use kiln_core::history::entered_at;
use kiln_core::place::PlaceConfig;
use kiln_core::record::{RecordKind, parse_record};
use kiln_core::tracker::{Assignee, Notifier, TeamLister, Tracker, WorkItemHistory, WorkItemReader, WorkItemWriter};
use kiln_core::trust::Trust;

use crate::intake::intake_text::handed_back;
use crate::shared::handback::enter_handed_back;
use config::{Gate, NotifyConfig};
use rules::{reminder_due, wait_text};

/// The reason of a hand-back made because no person is configured to be told.
const NO_PERSON: &str = "no person configured";

/// What a notification needs: the people, the tracker parts it reads and writes, and the clock.
pub struct NotifyEnv<'a> {
    pub cfg: &'a NotifyConfig,
    pub place: &'a PlaceConfig,
    /// The team whose work items `remind_once` reads.
    pub team: &'a str,
    pub needs_review_label: &'a str,
    pub trust: &'a Trust,
    pub notifier: &'a dyn Notifier,
    pub writer: &'a dyn WorkItemWriter,
    pub reader: &'a dyn WorkItemReader,
    pub lister: &'a dyn TeamLister,
    pub history: &'a dyn WorkItemHistory,
    /// Milliseconds since the Unix epoch.
    pub now_ms: &'a dyn Fn() -> i64,
}

impl<'a> NotifyEnv<'a> {
    /// The environment of a tracker that has every part, and the settings the loop was started with.
    pub fn of_tracker<T: Tracker + Notifier>(
        cfg: &'a crate::config::Config,
        notify: &'a NotifyConfig,
        trust: &'a Trust,
        tracker: &'a T,
        now_ms: &'a dyn Fn() -> i64,
    ) -> Self {
        NotifyEnv {
            cfg: notify,
            place: &cfg.place,
            team: &cfg.linear_team,
            needs_review_label: &cfg.needs_review_label,
            trust,
            notifier: tracker,
            writer: tracker,
            reader: tracker,
            lister: tracker,
            history: tracker,
            now_ms,
        }
    }
}

/// Milliseconds since the Unix epoch, from the system clock.
pub(crate) fn system_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_millis()).ok()).unwrap_or(0)
}

/// The environment a live loop notifies with, from the loaded configuration. A `[notify]` section with problems refuses
/// the pass, so no hand-back is made that cannot tell anyone.
pub(crate) fn live_env<'a, T: Tracker + Notifier>(cfg: &'a crate::config::Config, trust: &'a Trust, tracker: &'a T) -> Result<NotifyEnv<'a>, String> {
    let notify = cfg.notify.as_ref().map_err(|problems| format!("the pass is refused: the [notify] section has problems: {}", problems.join("; ")))?;
    Ok(NotifyEnv::of_tracker(cfg, notify, trust, tracker, &system_ms))
}

/// Tells the person for `gate` that the work item waits for them: assigns it to them when it has no assignee, and
/// mentions them (and the assignee, when someone else has it) in a comment. A work item with no one to tell is handed
/// back with the reason `no person configured`, except a hand-back (`Gate::HandBack`), which is already one: the
/// settings having no person leaves it as the hand-back made it.
pub fn on_wait(env: &NotifyEnv, id: &str, gate: Gate) -> Result<(), String> {
    let Some(person) = env.cfg.person_for(gate) else {
        return if gate == Gate::HandBack { Ok(()) } else { hand_back_no_person(env, id) };
    };
    let failed = |what: &str, e: kiln_core::tracker::SourceError| format!("{id}: {what}: {e}");
    let assignee = env.notifier.assign_if_unassigned(id, person).map_err(|e| failed("the work item could not be assigned", e))?;
    let text = wait_text(gate);
    env.notifier.mention(id, person, text).map_err(|e| failed("the person could not be mentioned", e))?;
    if let Assignee::AlreadyAssignedTo { email } = assignee {
        env.notifier.mention(id, &email, text).map_err(|e| failed("the assignee could not be mentioned", e))?;
    }
    Ok(())
}

/// The label, the comment, then the move, as every hand-back is written.
fn hand_back_no_person(env: &NotifyEnv, id: &str) -> Result<(), String> {
    env.writer.add_label(id, env.needs_review_label).map_err(|e| format!("{id}: the label could not be added: {e}"))?;
    env.writer.post_comment(id, &handed_back("notify", NO_PERSON)).map_err(|e| format!("{id}: the hand-back could not be posted: {e}"))?;
    enter_handed_back(env.writer, env.place, id)
}

/// What a reminder pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyReport {
    /// Each work item reminded, with its state.
    pub reminded: Vec<String>,
    /// Work items left alone, and why: an unreadable history or comments, or no person to remind.
    pub skipped: Vec<String>,
    /// Reminders that could not be sent.
    pub errors: Vec<String>,
}

/// Reminds the person of each work item of the team that has waited a period in `Plan Review`, `In Review` or
/// `Handed Back`, up to the maximum since it entered. A work item whose history or comments cannot be read is skipped,
/// never reminded on a guess; a failure on one work item does not stop the others.
pub fn remind_once(env: &NotifyEnv) -> NotifyReport {
    let mut report = NotifyReport::default();
    let waiting =
        [(env.place.plan_review.as_deref(), Gate::Plan), (Some(env.place.review.as_str()), Gate::Pull), (env.place.handed_back.as_deref(), Gate::HandBack)];
    let items = match env.lister.list_team_work_items(env.team) {
        Ok(items) => items,
        Err(e) => {
            report.errors.push(format!("the work items of {} could not be listed: {e}", env.team));
            return report;
        }
    };
    for item in items {
        let Some((state, gate)) = waiting.iter().find_map(|(s, g)| s.filter(|s| *s == item.state).map(|s| (s, *g))) else { continue };
        let id = item.identifier.as_str();
        let Some(person) = env.cfg.person_for(gate) else {
            report.skipped.push(format!("{id}: no person configured for {state}"));
            continue;
        };
        let events = match env.history.history(id) {
            Ok(events) => events,
            Err(e) => {
                report.skipped.push(format!("{id}: its history could not be read: {e}"));
                continue;
            }
        };
        let Some(entered) = entered_at(&events, state) else {
            report.skipped.push(format!("{id}: the history does not show when it entered {state}"));
            continue;
        };
        let comments = match env.reader.work_item(id) {
            Ok(text) => text.comments,
            Err(e) => {
                report.skipped.push(format!("{id}: its comments could not be read: {e}"));
                continue;
            }
        };
        let sent = comments
            .iter()
            .filter_map(parse_record)
            .filter(|r| env.trust.counts(r) && r.created_at >= entered && matches!(&r.kind, RecordKind::Reminder { state: s } if s == state))
            .count();
        let sent = u32::try_from(sent).unwrap_or(u32::MAX);
        if !reminder_due(entered, (env.now_ms)(), env.cfg.escalate_after_hours, env.cfg.escalate_max_reminders, sent) {
            continue;
        }
        let body = format!("**Factory \u{b7} reminder** ({state})\n\n{}", wait_text(gate));
        match env.notifier.mention(id, person, &body) {
            Ok(()) => report.reminded.push(format!("{id} ({state})")),
            Err(e) => report.errors.push(format!("{id}: the reminder could not be sent: {e}")),
        }
    }
    report
}

/// What a loop's tests need to be given a [`NotifyEnv`]: the parts a hand-back does not touch, and a configuration.
#[cfg(test)]
pub(crate) mod testkit {
    use super::*;
    use kiln_core::history::HistoryEvent;
    use kiln_core::tracker::{SourceError, TeamWorkItem, WorkItemText};

    /// Reads nothing: a hand-back reads none of it.
    pub struct Inert;

    impl WorkItemReader for Inert {
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            Err(SourceError::NotFound(format!("no {id}")))
        }
        fn recent_with_labels(&self, _: &str, _: &[String], _: usize) -> Result<Vec<WorkItemText>, SourceError> {
            Ok(vec![])
        }
    }
    impl TeamLister for Inert {
        fn list_team_work_items(&self, _: &str) -> Result<Vec<TeamWorkItem>, SourceError> {
            Ok(vec![])
        }
    }
    impl WorkItemHistory for Inert {
        fn history(&self, _: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            Ok(vec![])
        }
    }

    /// A `[notify]` with one owner and the defaults.
    pub fn owner(email: &str) -> NotifyConfig {
        NotifyConfig { owner: Some(email.to_string()), plan: None, pull: None, handback: None, escalate_after_hours: 4, escalate_max_reminders: 3 }
    }

    /// The environment of a loop test whose configuration has a `[notify]` (`cfg.notify` is `Ok`); `None` when it has not.
    pub fn env<'a, W: Notifier + WorkItemWriter>(cfg: &'a crate::config::Config, trust: &'a Trust, w: &'a W) -> Option<NotifyEnv<'a>> {
        let notify = cfg.notify.as_ref().ok()?;
        Some(NotifyEnv {
            cfg: notify,
            place: &cfg.place,
            team: "Team",
            needs_review_label: &cfg.needs_review_label,
            trust,
            notifier: w,
            writer: w,
            reader: &Inert,
            lister: &Inert,
            history: &Inert,
            now_ms: &|| 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::history::{Actor, ActorKind, Change, HistoryEvent};
    use kiln_core::record::Comment;
    use kiln_core::tracker::{SourceError, TeamWorkItem, WorkItemText};
    use std::cell::RefCell;

    const H: i64 = 3_600_000;

    struct Fake {
        calls: RefCell<Vec<String>>,
        assignee: Assignee,
        items: Vec<(&'static str, &'static str)>,
        history_fails_for: Option<&'static str>,
        entered: i64,
        reminders: Vec<Comment>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { calls: RefCell::default(), assignee: Assignee::Assigned, items: vec![], history_fails_for: None, entered: 0, reminders: vec![] }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Notifier for Fake {
        fn assign_if_unassigned(&self, id: &str, email: &str) -> Result<Assignee, SourceError> {
            self.calls.borrow_mut().push(format!("assign {id} {email}"));
            Ok(self.assignee.clone())
        }
        fn mention(&self, id: &str, email: &str, text: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("mention {id} {email} {}", text.lines().next().unwrap_or_default()));
            Ok(())
        }
    }
    impl WorkItemWriter for Fake {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.calls.borrow_mut().push(format!("comment {id} {}", body.lines().next().unwrap_or_default()));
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
        fn remove_label(&self, _: &str, _: &str) -> Result<(), SourceError> {
            Ok(())
        }
    }
    impl WorkItemReader for Fake {
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            Ok(WorkItemText { identifier: id.into(), title: String::new(), description: String::new(), labels: vec![], comments: self.reminders.clone() })
        }
        fn recent_with_labels(&self, _: &str, _: &[String], _: usize) -> Result<Vec<WorkItemText>, SourceError> {
            Ok(vec![])
        }
    }
    impl TeamLister for Fake {
        fn list_team_work_items(&self, _: &str) -> Result<Vec<TeamWorkItem>, SourceError> {
            Ok(self
                .items
                .iter()
                .map(|(id, state)| TeamWorkItem { identifier: (*id).into(), title: String::new(), state: (*state).into(), project: None })
                .collect())
        }
    }
    impl WorkItemHistory for Fake {
        fn history(&self, id: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            if self.history_fails_for == Some(id) {
                return Err(SourceError::Transport("down".into()));
            }
            let state = self.items.iter().find(|(i, _)| *i == id).map_or("", |(_, s)| s);
            Ok(vec![HistoryEvent {
                at: self.entered,
                actor: Actor { id: "bot".into(), kind: ActorKind::Bot },
                change: Change::State { from: None, to: state.into() },
            }])
        }
    }

    fn place() -> PlaceConfig {
        PlaceConfig {
            intake: "Todo".into(),
            fallback: vec![],
            working: "In Progress".into(),
            review: "In Review".into(),
            closed: vec![],
            wait_labels: vec!["needs-review".into()],
            plan_review: Some("Plan Review".into()),
            handed_back: Some("Handed Back".into()),
        }
    }

    fn cfg(owner: Option<&str>) -> NotifyConfig {
        NotifyConfig { owner: owner.map(str::to_string), plan: None, pull: None, handback: None, escalate_after_hours: 4, escalate_max_reminders: 3 }
    }

    fn run<T>(fake: &Fake, notify: &NotifyConfig, now: i64, f: impl FnOnce(&NotifyEnv) -> T) -> T {
        let (place, trust) = (place(), Trust::new(["bot".to_string()]));
        let clock = move || now;
        let env = NotifyEnv {
            cfg: notify,
            place: &place,
            team: "Team",
            needs_review_label: "needs-review",
            trust: &trust,
            notifier: fake,
            writer: fake,
            reader: fake,
            lister: fake,
            history: fake,
            now_ms: &clock,
        };
        f(&env)
    }

    #[test]
    fn on_wait_assigns_and_mentions() {
        let fake = Fake::new();
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_wait(env, "CLM-1", Gate::Pull)).unwrap();
        assert_eq!(fake.calls(), ["assign CLM-1 ada@example.com", "mention CLM-1 ada@example.com A pull request is waiting for your review."]);
    }

    #[test]
    fn on_wait_mentions_an_existing_assignee_as_well() {
        let mut fake = Fake::new();
        fake.assignee = Assignee::AlreadyAssignedTo { email: "bo@example.com".into() };
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_wait(env, "CLM-1", Gate::Plan)).unwrap();
        assert_eq!(fake.calls().len(), 3);
        assert!(fake.calls()[2].starts_with("mention CLM-1 bo@example.com"));
    }

    #[test]
    fn on_wait_with_no_person_hands_the_item_back_with_reason_no_person_configured() {
        let fake = Fake::new();
        run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", Gate::Plan)).unwrap();
        assert_eq!(fake.calls(), ["label CLM-1 needs-review", "comment CLM-1 **Factory \u{b7} handed back** (notify)", "state CLM-1 Handed Back"]);
    }

    #[test]
    fn on_wait_for_a_hand_back_with_no_person_does_nothing() {
        let fake = Fake::new();
        run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", Gate::HandBack)).unwrap();
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn remind_once_skips_an_item_whose_history_is_unreadable() {
        let mut fake = Fake::new();
        fake.items = vec![("CLM-1", "In Review"), ("CLM-2", "In Review")];
        fake.history_fails_for = Some("CLM-1");
        let report = run(&fake, &cfg(Some("ada@example.com")), 5 * H, remind_once);
        assert_eq!(report.reminded, ["CLM-2 (In Review)"]);
        assert_eq!(report.skipped.len(), 1);
        assert!(report.skipped[0].starts_with("CLM-1: its history could not be read"));
        assert!(fake.calls().iter().all(|c| !c.contains("CLM-1")));
    }

    #[test]
    fn remind_once_posts_one_reminder_record_per_period() {
        let mut fake = Fake::new();
        fake.items = vec![("CLM-1", "Handed Back"), ("CLM-2", "Todo")];
        let owner = cfg(Some("ada@example.com"));
        assert!(run(&fake, &owner, 4 * H - 1, remind_once).reminded.is_empty(), "before the period");
        let report = run(&fake, &owner, 4 * H, remind_once);
        assert_eq!(report.reminded, ["CLM-1 (Handed Back)"]);
        assert_eq!(fake.calls(), ["mention CLM-1 ada@example.com **Factory \u{b7} reminder** (Handed Back)"]);
        // The record is read back: the next is due one period later, not at once.
        fake.reminders =
            vec![Comment { id: "c1".into(), author: "bot".into(), created_at: 4 * H, body: "**Factory \u{b7} reminder** (Handed Back)\n\nx".into() }];
        assert!(run(&fake, &owner, 7 * H, remind_once).reminded.is_empty());
        assert_eq!(run(&fake, &owner, 8 * H, remind_once).reminded, ["CLM-1 (Handed Back)"]);
        // A reminder of an earlier stay, or from an author that does not count, is not counted.
        fake.reminders = vec![
            Comment { id: "c1".into(), author: "bot".into(), created_at: -1, body: "**Factory \u{b7} reminder** (Handed Back)".into() },
            Comment { id: "c2".into(), author: "stranger".into(), created_at: 4 * H, body: "**Factory \u{b7} reminder** (Handed Back)".into() },
        ];
        assert_eq!(run(&fake, &owner, 4 * H, remind_once).reminded, ["CLM-1 (Handed Back)"]);
    }

    #[test]
    fn remind_once_stops_after_the_maximum() {
        let mut fake = Fake::new();
        fake.items = vec![("CLM-1", "Plan Review")];
        fake.reminders = (1..=3)
            .map(|n| Comment { id: format!("c{n}"), author: "bot".into(), created_at: n * 4 * H, body: "**Factory \u{b7} reminder** (Plan Review)".into() })
            .collect();
        assert!(run(&fake, &cfg(Some("ada@example.com")), 100 * H, remind_once).reminded.is_empty());
    }
}
