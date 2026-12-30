//! Telling the person a work item waits for, and reminding them.
//!
//! `on_wait` is called right after a loop moves a work item into a waiting state; `remind_once` is a pass over the team's
//! work items that reminds the person of those that have waited a period, read from the work item's history so a restart
//! does not reset the time. The rules are in `rules.rs`, the settings in `config.rs`.

pub(crate) mod cmd;
pub(crate) mod config;
pub(crate) mod rules;

use std::cell::RefCell;

use kiln_core::history::{ActorKind, entered_at};
use kiln_core::place::PlaceConfig;
use kiln_core::record::{Comment, Record, RecordKind, parse_record};
use kiln_core::tracker::{Assignee, Notifier, OwnIdentity, SourceError, TeamLister, Tracker, WorkItemHistory, WorkItemReader, WorkItemWriter};
use kiln_core::trust::Trust;

use crate::intake::intake_text::handed_back;
use crate::shared::handback::enter_handed_back;
use config::{Gate, NotifyConfig};
use rules::{RUN_NOTICE, UNTOLD_AFTER_MS, reminder_due, wait_text};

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
    /// Tells Kiln's own account from a person who made a request.
    pub identity: &'a dyn OwnIdentity,
    /// Milliseconds since the Unix epoch.
    pub now_ms: &'a dyn Fn() -> i64,
    /// Notifications that failed, for the pass's report: a notification is sent after the hand-back or move it tells of
    /// and never fails it. See [`NotifyEnv::take_failures`].
    pub failures: RefCell<Vec<String>>,
}

/// Who is told of a wait.
struct Told {
    /// Their email. `None` is nobody, unless `unread` says that it is not known.
    email: Option<String>,
    /// Why the person who made the request could not be read, for the pass's report.
    unread: Option<String>,
}

impl<'a> NotifyEnv<'a> {
    /// The environment of a tracker that has every part, and the settings the loop was started with.
    pub fn of_tracker<T: Tracker + Notifier + OwnIdentity>(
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
            identity: tracker,
            now_ms,
            failures: RefCell::default(),
        }
    }

    /// The person `gate` waits for on this work item. A feature request's gates wait for the person who made it, as nobody else
    /// can say what they want; when that is nobody Kiln may ask, or cannot be read, for the configured one.
    fn person(&self, id: &str, gate: Gate) -> Told {
        let (requester, unread) = match gate.is_the_requesters().then(|| self.requester(id)) {
            Some(Ok(requester)) => (requester, None),
            Some(Err(e)) => (None, Some(format!("{id}: who made it could not be read, so they were not told: {e}"))),
            None => (None, None),
        };
        Told { email: requester.or_else(|| self.cfg.person_for(gate).map(str::to_string)), unread }
    }

    /// The email of the trusted person who made the work item; `None` when it is known that no such person can be told: Kiln, a
    /// bot or a stranger made it, or they have no email a notification finds them by. An error says none of that.
    fn requester(&self, id: &str) -> Result<Option<String>, SourceError> {
        let creator = self.reader.creator(id)?;
        let person = creator.kind == ActorKind::Person && self.trust.allows(&creator.id);
        if !person || self.identity.own_user_id()? == creator.id {
            return Ok(None);
        }
        match self.notifier.email_of(&creator.id) {
            Ok(email) => Ok(Some(email)),
            Err(SourceError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The notifications that failed since the last call, each a line for the pass's report.
    pub fn take_failures(&self) -> Vec<String> {
        std::mem::take(&mut self.failures.borrow_mut())
    }
}

/// The failed notifications of a loop's pass, for its report; none when the loop notifies no one.
pub(crate) fn take_failures(notify: Option<&NotifyEnv>) -> Vec<String> {
    notify.map(NotifyEnv::take_failures).unwrap_or_default()
}

/// Milliseconds since the Unix epoch, from the system clock.
pub(crate) fn system_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_millis()).ok()).unwrap_or(0)
}

/// The environment a live loop notifies with, from the loaded configuration. A `[notify]` section with problems refuses
/// the pass, so no hand-back is made that cannot tell anyone.
pub(crate) fn live_env<'a, T: Tracker + Notifier + OwnIdentity>(
    cfg: &'a crate::config::Config,
    trust: &'a Trust,
    tracker: &'a T,
) -> Result<NotifyEnv<'a>, String> {
    let notify = cfg.notify.as_ref().map_err(|problems| format!("the pass is refused: the [notify] section has problems: {}", problems.join("; ")))?;
    Ok(NotifyEnv::of_tracker(cfg, notify, trust, tracker, &system_ms))
}

/// Tells the person for `gate` that the work item waits for them: assigns it to them when it has no assignee, and
/// mentions them (and the assignee, when someone else has it) in a comment. A work item with no one to tell is handed
/// back with the reason `no person configured`, except a hand-back (`Gate::HandBack`), which is already one: the
/// settings having no person leaves it as the hand-back made it, and one whose requester could not be read, which waits for
/// [`remind_once`] to try again. Without a `[notify]` section (`cfg.configured` is false) it
/// does nothing at all.
///
/// A notification is best-effort: it is sent after the hand-back or move it tells of, and a failure to assign or mention
/// never fails the caller. It is recorded in `env.failures` (the pass reports it, see [`take_failures`]) and `Ok` is
/// answered. `Err` is only the `no person configured` hand-back itself failing, which is a failed hand-back.
pub fn on_wait(env: &NotifyEnv, id: &str, gate: Gate) -> Result<(), String> {
    tell_or_hand_back(env, id, gate).map(|_| ())
}

/// [`on_wait`], answering whether the work item was handed back for want of a person to tell.
pub(crate) fn tell_or_hand_back(env: &NotifyEnv, id: &str, gate: Gate) -> Result<bool, String> {
    // No `[notify]` section: the feature is off, and nothing is told or handed back.
    if !env.cfg.configured {
        return Ok(false);
    }
    let Told { email, unread } = env.person(id, gate);
    let known = unread.is_none();
    env.failures.borrow_mut().extend(unread);
    match email {
        Some(person) => {
            let (_, failures) = notify_person(env, id, gate, &person);
            env.failures.borrow_mut().extend(failures);
            Ok(false)
        }
        // A hand-back is one already, and a bug is no deliverable to hand back: it waits where it is.
        None if matches!(gate, Gate::HandBack | Gate::Bug) || !known => Ok(false),
        None => hand_back_no_person(env, id, gate).map(|()| true),
    }
}

/// Tells the person for [`Gate::Bug`] that the exploratory run `run` filed `bugs` (their identifiers): once per run, on the run's
/// work item, which is assigned to them when it has no assignee. A run that filed nothing, a configuration with no `[notify]` section
/// or no person, and a run already told send nothing; there is never a hand-back, as a run is no deliverable. Best-effort as
/// [`on_wait`]: a failure is recorded in `env.failures`, never returned.
pub fn on_run_filed(env: &NotifyEnv, run: &str, bugs: &[String]) {
    if bugs.is_empty() || !env.cfg.configured {
        return;
    }
    let Some(person) = env.cfg.person_for(Gate::Bug) else { return };
    // Told by a pass that was killed before it posted the run's end: its notice is on the run item, in Kiln's own words.
    match env.reader.work_item(run) {
        Ok(item) if item.comments.iter().any(|c| env.trust.allows(&c.author) && c.body.starts_with(RUN_NOTICE)) => return,
        Ok(_) => {}
        Err(e) => {
            env.failures.borrow_mut().push(format!("{run}: the run could not be read, so it was not told whether the person knows: {e}"));
            return;
        }
    }
    let listed: String = bugs.iter().map(|b| format!("- {b}\n")).collect();
    let text = format!("{RUN_NOTICE}\n\n{listed}");
    let mut failures = Vec::new();
    let mut failed = |what: &str, e: SourceError| failures.push(format!("{run}: {what}: {e}"));
    let assignee = env.notifier.assign_if_unassigned(run, person).map_err(|e| failed("the run could not be assigned", e));
    if let Err(e) = env.notifier.mention(run, person, &text) {
        failed("the person could not be mentioned", e);
    }
    if let Ok(Assignee::AlreadyAssignedTo { email }) = assignee
        && let Err(e) = env.notifier.mention(run, &email, &text)
    {
        failed("the assignee could not be mentioned", e);
    }
    env.failures.borrow_mut().extend(failures);
}

/// Assigns the work item and mentions the person, each whether or not the other failed. Answers whether the person was
/// mentioned, which is what a later pass finds, and what failed.
fn notify_person(env: &NotifyEnv, id: &str, gate: Gate, person: &str) -> (bool, Vec<String>) {
    let mut failures = Vec::new();
    let mut failed = |what: &str, e: SourceError| failures.push(format!("{id}: {what}: {e}"));
    let text = wait_text(gate);
    let assignee = env.notifier.assign_if_unassigned(id, person).map_err(|e| failed("the work item could not be assigned", e));
    let mentioned = env.notifier.mention(id, person, text).map_err(|e| failed("the person could not be mentioned", e)).is_ok();
    if let Ok(Assignee::AlreadyAssignedTo { email }) = assignee
        && let Err(e) = env.notifier.mention(id, &email, text)
    {
        failed("the assignee could not be mentioned", e);
    }
    (mentioned, failures)
}

/// The reminders of a loop's sweep, for the gates it `minds`, as lines for its report: what was reminded and what could not
/// be. Two loops that mind one gate at the same time may both tell its person. Best-effort: it reads and writes nothing when
/// there can be nobody to tell (no person is configured, and no feature statuses, whose requests have a person of their own),
/// and an error is a line, never a failure of the sweep.
pub(crate) fn remind_in_sweep(env: &NotifyEnv, minds: fn(Gate) -> bool) -> Vec<String> {
    let has_requesters = minds(Gate::Answers) && env.place.feature.is_some();
    if !env.cfg.configured || !(env.cfg.has_person() || has_requesters) {
        return Vec::new();
    }
    let report = remind_of_gates(env, minds);
    let reminded = report.reminded.into_iter().map(|r| format!("notify: reminded {r}"));
    let handed_back = report.handed_back.into_iter().map(|h| format!("notify: handed back {h}: {NO_PERSON}"));
    reminded.chain(handed_back).chain(report.errors.into_iter().map(|e| format!("notify: {e}"))).collect()
}

/// The label, the comment, then the move, as every hand-back is written; a feature request gets no label, since nothing takes
/// one off it and it would still wait for a person in the status it is released to. The record names the status the item waited in: moved
/// there again, it waits for a person who can now be told.
fn hand_back_no_person(env: &NotifyEnv, id: &str, gate: Gate) -> Result<(), String> {
    let feature = env.place.feature.as_ref();
    let waited_in = match gate {
        Gate::Plan => env.place.plan_review.as_ref(),
        Gate::Pull => Some(&env.place.review),
        Gate::HandBack | Gate::Bug => None,
        Gate::Answers => feature.map(|f| &f.needs_answers),
        Gate::Spec => feature.map(|f| &f.spec_review),
    };
    let release = waited_in.map(|state| format!("\n\nName one in `[notify]` in Kiln's configuration, then move this item to {state}."));
    let why = format!("{NO_PERSON}{}", release.unwrap_or_default());
    if !gate.is_the_requesters() {
        env.writer.add_label(id, env.needs_review_label).map_err(|e| format!("{id}: the label could not be added: {e}"))?;
    }
    env.writer.post_comment(id, &handed_back("notify", &why)).map_err(|e| format!("{id}: the hand-back could not be posted: {e}"))?;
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
    /// Work items handed back, since no person is configured to be told of their wait.
    pub handed_back: Vec<String>,
}

/// Reminds the person of each work item of the team that has waited a period in `Plan Review`, `In Review`,
/// `Handed Back` or, for a feature request, `Needs answers` or `Spec review`, up to the maximum since it entered. A feature
/// request nobody was told of (the pass that moved it was killed before) is told of first, or handed back when there is
/// nobody to tell. A work item whose history or comments cannot be read is skipped, never reminded on a guess; a failure on
/// one work item does not stop the others.
pub fn remind_once(env: &NotifyEnv) -> NotifyReport {
    remind_of_gates(env, |_| true)
}

/// [`remind_once`] for the waits at the gates it `minds` alone.
fn remind_of_gates(env: &NotifyEnv, minds: fn(Gate) -> bool) -> NotifyReport {
    let mut report = NotifyReport::default();
    let feature = env.place.feature.as_ref();
    let waiting = [
        (env.place.plan_review.as_deref(), Gate::Plan),
        (Some(env.place.review.as_str()), Gate::Pull),
        (env.place.handed_back.as_deref(), Gate::HandBack),
        (feature.map(|f| f.needs_answers.as_str()), Gate::Answers),
        (feature.map(|f| f.spec_review.as_str()), Gate::Spec),
        (env.place.bug_review.as_deref(), Gate::Bug),
    ];
    let items = match env.lister.list_team_work_items(env.team) {
        Ok(items) => items,
        Err(e) => {
            report.errors.push(format!("the work items of {} could not be listed: {e}", env.team));
            return report;
        }
    };
    for item in items {
        let Some((state, gate)) = waiting.iter().find_map(|(s, g)| s.filter(|s| *s == item.state).map(|s| (s, *g))) else { continue };
        if !minds(gate) {
            continue;
        }
        if let Err(why) = remind_of(env, &item.identifier, state, gate, &mut report) {
            report.skipped.push(format!("{}: {why}", item.identifier));
        }
    }
    report
}

/// Reminds the person of one work item that waits in `state`, if it is time to. `Err` is why it is left alone.
fn remind_of(env: &NotifyEnv, id: &str, state: &str, gate: Gate, report: &mut NotifyReport) -> Result<(), String> {
    let nobody = || format!("no person configured for {state}");
    // A requester is looked up only when there is something to tell them.
    if !env.cfg.configured || !gate.is_the_requesters() && env.cfg.person_for(gate).is_none() {
        return Err(nobody());
    }
    let events = env.history.history(id).map_err(|e| format!("its history could not be read: {e}"))?;
    let entered = entered_at(&events, state).ok_or_else(|| format!("the history does not show when it entered {state}"))?;
    let item = env.reader.work_item(id).map_err(|e| format!("its comments could not be read: {e}"))?;
    // Moved since the team's work items were listed: it waits here no more, and a write would undo that move.
    if item.state != state {
        return Ok(());
    }
    let comments = item.comments;
    let records: Vec<Record> = comments.iter().filter_map(parse_record).filter(|r| env.trust.counts(r)).collect();
    let since_entry = || records.iter().filter(|r| r.created_at >= entered);
    let sent: Vec<i64> = since_entry().filter(|r| matches!(&r.kind, RecordKind::Reminder { state: s } if s == state)).map(|r| r.created_at).collect();
    let now = (env.now_ms)();
    if gate.is_the_requesters() {
        if !records.iter().any(|r| r.kind == RecordKind::Request) {
            return Err(format!("it is in {state} and has no request record, so it is no feature request of Kiln's"));
        }
        let begun = since_entry().any(|r| matches!(&r.kind, RecordKind::HandedBack { station } if station == "notify"));
        let told = |c: &Comment| c.created_at >= entered && env.trust.allows(&c.author) && c.body.starts_with(wait_text(gate));
        if begun || sent.is_empty() && !comments.iter().any(told) {
            // The pass that moved it here may still be running.
            if now >= entered.saturating_add(UNTOLD_AFTER_MS) {
                finish_telling(env, id, state, gate, begun, report);
            }
            return Ok(());
        }
    }
    let count = u32::try_from(sent.len()).unwrap_or(u32::MAX);
    if !reminder_due(entered, sent.iter().copied().max(), now, env.cfg.escalate_after_hours, env.cfg.escalate_max_reminders, count) {
        return Ok(());
    }
    let Told { email, unread } = env.person(id, gate);
    let known = unread.is_none();
    report.errors.extend(unread);
    let person = match email {
        Some(person) => person,
        None if known => return Err(nobody()),
        None => return Ok(()),
    };
    let body = format!("**Factory \u{b7} reminder** ({state})\n\n{}", wait_text(gate));
    match env.notifier.mention(id, &person, &body) {
        Ok(()) => report.reminded.push(format!("{id} ({state})")),
        Err(e) => report.errors.push(format!("{id}: the reminder could not be sent: {e}")),
    }
    Ok(())
}

/// Does what is left of [`on_wait`] for a work item whose pass was killed: tells the person, or hands it back when there is
/// nobody to tell. One whose requester cannot be read is left for the next pass. Of a hand-back that was `begun`, its record
/// posted, only the move is left.
fn finish_telling(env: &NotifyEnv, id: &str, state: &str, gate: Gate, begun: bool, report: &mut NotifyReport) {
    let item = format!("{id} ({state})");
    let handed_back = if begun {
        enter_handed_back(env.writer, env.place, id)
    } else {
        let Told { email, unread } = env.person(id, gate);
        let known = unread.is_none();
        report.errors.extend(unread);
        match email {
            Some(person) => {
                let (mentioned, failures) = notify_person(env, id, gate, &person);
                report.reminded.extend(mentioned.then_some(item));
                report.errors.extend(failures);
                return;
            }
            None if !known => return,
            None => hand_back_no_person(env, id, gate),
        }
    };
    match handed_back {
        Ok(()) => report.handed_back.push(item),
        Err(why) => report.errors.push(why),
    }
}

/// What a loop's tests need to be given a [`NotifyEnv`]: the parts a hand-back does not touch, and a configuration.
#[cfg(test)]
pub(crate) mod testkit {
    use super::*;
    use kiln_core::history::HistoryEvent;
    use kiln_core::tracker::{SourceError, TeamWorkItem, WorkItemText};

    /// Who made a work item that has no requester to tell.
    pub fn made_by_a_bot() -> kiln_core::history::Actor {
        kiln_core::history::Actor { id: "bot".into(), kind: ActorKind::Bot }
    }

    /// Reads nothing but who made a work item, which was no person: a hand-back reads none of it.
    pub struct Inert;

    impl WorkItemReader for Inert {
        fn creator(&self, _: &str) -> Result<kiln_core::history::Actor, SourceError> {
            Ok(made_by_a_bot())
        }
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            Err(SourceError::NotFound(format!("no {id}")))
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

    impl OwnIdentity for Inert {
        fn own_user_id(&self) -> Result<String, SourceError> {
            Err(SourceError::NotFound("this fake is nobody".into()))
        }
    }

    /// A tracker with work items waiting in a state since `entered`, that records what is written and notified, and whose
    /// notifications fail when `fail_notify` is set.
    pub struct Scripted {
        pub items: Vec<(&'static str, &'static str)>,
        pub entered: i64,
        /// The comments of every one of them.
        pub comments: Vec<Comment>,
        pub fail_notify: bool,
        pub calls: RefCell<Vec<String>>,
    }

    impl Notifier for Scripted {
        fn email_of(&self, user_id: &str) -> Result<String, SourceError> {
            Ok(format!("{user_id}@example.com"))
        }
        fn assign_if_unassigned(&self, id: &str, email: &str) -> Result<Assignee, SourceError> {
            if self.fail_notify {
                return Err(SourceError::Status(500));
            }
            self.calls.borrow_mut().push(format!("assign {id} {email}"));
            Ok(Assignee::Assigned)
        }
        fn mention(&self, id: &str, email: &str, text: &str) -> Result<(), SourceError> {
            if self.fail_notify {
                return Err(SourceError::Status(500));
            }
            self.calls.borrow_mut().push(format!("mention {id} {email} {}", text.lines().next().unwrap_or_default()));
            Ok(())
        }
    }
    impl WorkItemWriter for Scripted {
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
    impl WorkItemReader for Scripted {
        fn creator(&self, _: &str) -> Result<kiln_core::history::Actor, SourceError> {
            Ok(made_by_a_bot())
        }
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            let state = self.items.iter().find(|(i, _)| *i == id).map_or("", |(_, s)| s).to_string();
            Ok(WorkItemText { identifier: id.into(), title: String::new(), state, description: String::new(), labels: vec![], comments: self.comments.clone() })
        }
    }
    impl TeamLister for Scripted {
        fn list_team_work_items(&self, _: &str) -> Result<Vec<TeamWorkItem>, SourceError> {
            Ok(self
                .items
                .iter()
                .map(|(id, state)| TeamWorkItem { identifier: (*id).into(), title: String::new(), state: (*state).into(), project: None })
                .collect())
        }
    }
    impl WorkItemHistory for Scripted {
        fn history(&self, id: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            let state = self.items.iter().find(|(i, _)| *i == id).map_or("", |(_, s)| s);
            let actor = kiln_core::history::Actor { id: "bot".into(), kind: kiln_core::history::ActorKind::Bot };
            Ok(vec![HistoryEvent { at: self.entered, actor, change: kiln_core::history::Change::State { from: None, to: state.into() } }])
        }
    }

    /// An environment over a [`Scripted`] tracker, at `now_ms`; `Some(Err)`-free: the configuration is the caller's.
    pub fn scripted_env<'a>(cfg: &'a crate::config::Config, trust: &'a Trust, t: &'a Scripted, now_ms: &'a dyn Fn() -> i64) -> NotifyEnv<'a> {
        NotifyEnv {
            cfg: cfg.notify.as_ref().expect("a [notify] section"),
            place: &cfg.place,
            team: "Team",
            needs_review_label: &cfg.needs_review_label,
            trust,
            notifier: t,
            writer: t,
            reader: t,
            lister: t,
            history: t,
            identity: &Inert,
            now_ms,
            failures: RefCell::default(),
        }
    }

    /// A `[notify]` with one owner and the defaults.
    pub fn owner(email: &str) -> NotifyConfig {
        NotifyConfig {
            configured: true,
            owner: Some(email.to_string()),
            plan: None,
            pull: None,
            handback: None,
            escalate_after_hours: 4,
            escalate_max_reminders: 3,
        }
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
            identity: &Inert,
            now_ms: &|| 0,
            failures: RefCell::default(),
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
        creator: Option<Actor>,
        email: Option<&'static str>,
        own_id: Option<&'static str>,
        fails: Option<&'static str>,
        /// The state a work item is read in, when it is not the one it was listed in.
        moved_to: Option<&'static str>,
        /// The comments posted, whole.
        posted: RefCell<Vec<String>>,
        /// The text of every mention, whole.
        mentioned: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                calls: RefCell::default(),
                assignee: Assignee::Assigned,
                items: vec![],
                history_fails_for: None,
                entered: 0,
                reminders: vec![],
                creator: Some(testkit::made_by_a_bot()),
                email: None,
                own_id: Some("bot"),
                fails: None,
                moved_to: None,
                posted: RefCell::default(),
                mentioned: RefCell::default(),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Notifier for Fake {
        fn assign_if_unassigned(&self, id: &str, email: &str) -> Result<Assignee, SourceError> {
            if self.fails == Some("assign") {
                return Err(SourceError::Status(500));
            }
            self.calls.borrow_mut().push(format!("assign {id} {email}"));
            Ok(self.assignee.clone())
        }
        fn email_of(&self, user_id: &str) -> Result<String, SourceError> {
            assert_eq!(Some(user_id), self.creator.as_ref().map(|c| c.id.as_str()));
            if self.fails == Some("email") {
                return Err(SourceError::Status(500));
            }
            self.email.map(str::to_string).ok_or_else(|| SourceError::NotFound("no such user".into()))
        }
        fn mention(&self, id: &str, email: &str, text: &str) -> Result<(), SourceError> {
            if self.fails == Some("mention") {
                return Err(SourceError::Status(500));
            }
            self.mentioned.borrow_mut().push(text.to_string());
            self.calls.borrow_mut().push(format!("mention {id} {email} {}", text.lines().next().unwrap_or_default()));
            Ok(())
        }
    }
    impl WorkItemWriter for Fake {
        fn post_comment(&self, id: &str, body: &str) -> Result<(), SourceError> {
            self.posted.borrow_mut().push(body.to_string());
            self.calls.borrow_mut().push(format!("comment {id} {}", body.lines().next().unwrap_or_default()));
            Ok(())
        }
        fn set_state(&self, id: &str, state: &str) -> Result<(), SourceError> {
            if self.fails == Some("state") {
                return Err(SourceError::Status(500));
            }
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
        fn creator(&self, id: &str) -> Result<kiln_core::history::Actor, SourceError> {
            self.creator.clone().ok_or_else(|| SourceError::NotFound(id.to_string()))
        }
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            let listed = self.items.iter().find(|(i, _)| *i == id).map_or("", |(_, s)| s);
            Ok(WorkItemText {
                identifier: id.into(),
                title: String::new(),
                state: self.moved_to.unwrap_or(listed).into(),
                description: String::new(),
                labels: vec![],
                comments: self.reminders.clone(),
            })
        }
    }
    impl OwnIdentity for Fake {
        fn own_user_id(&self) -> Result<String, SourceError> {
            self.own_id.map(str::to_string).ok_or(SourceError::Status(500))
        }
    }
    impl TeamLister for Fake {
        fn list_team_work_items(&self, _: &str) -> Result<Vec<TeamWorkItem>, SourceError> {
            if self.fails == Some("list") {
                return Err(SourceError::Status(500));
            }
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
            feature: Some(kiln_core::place::FeatureStates {
                ideating: "Ideating".into(),
                needs_answers: "Needs answers".into(),
                spec_review: "Spec review".into(),
                spec_approved: "Spec approved".into(),
                in_delivery: "In delivery".into(),
            }),
            bug_review: Some("Bug review".into()),
        }
    }

    fn cfg(owner: Option<&str>) -> NotifyConfig {
        NotifyConfig {
            configured: true,
            owner: owner.map(str::to_string),
            plan: None,
            pull: None,
            handback: None,
            escalate_after_hours: 4,
            escalate_max_reminders: 3,
        }
    }

    fn run<T>(fake: &Fake, notify: &NotifyConfig, now: i64, f: impl FnOnce(&NotifyEnv) -> T) -> T {
        let (place, trust) = (place(), Trust::new(["bot".to_string(), "u-bo".to_string()]));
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
            identity: fake,
            now_ms: &clock,
            failures: RefCell::default(),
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
    fn on_wait_with_no_notify_section_does_nothing_for_every_gate() {
        for gate in [Gate::Plan, Gate::Pull, Gate::HandBack] {
            let fake = Fake::new();
            run(&fake, &NotifyConfig::default(), 0, |env| on_wait(env, "CLM-1", gate)).unwrap();
            assert_eq!(fake.calls(), Vec::<String>::new(), "{gate:?}");
        }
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
    fn one_notification_per_run_lists_the_filed_bugs_and_mentions_the_owner_once() {
        let fake = Fake::new();
        let bugs = ["CLM-12".to_string(), "CLM-13".to_string()];
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &bugs));
        assert_eq!(
            fake.calls(),
            ["assign CLM-9 ada@example.com", "mention CLM-9 ada@example.com An exploratory run filed bugs, and they wait for your judgment."]
        );
        let sent = fake.mentioned.borrow().clone();
        assert_eq!(sent.len(), 1, "once, not once per bug: {sent:?}");
        assert!(sent[0].contains("- CLM-12\n") && sent[0].contains("- CLM-13"), "{}", sent[0]);
    }

    #[test]
    fn a_run_that_files_nothing_sends_nothing() {
        let fake = Fake::new();
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &[]));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_run_is_told_once_whatever_the_pass_that_finished_it_did_again() {
        let mut fake = Fake::new();
        let bugs = ["CLM-12".to_string()];
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &bugs));
        fake.reminders = vec![Comment {
            id: "c1".into(),
            author: "bot".into(),
            created_at: 1,
            body: "An exploratory run filed bugs, and they wait for your judgment.\n\n- CLM-12\n\n@[Ada](u)".into(),
        }];
        let again = Fake { reminders: fake.reminders.clone(), ..Fake::new() };
        run(&again, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &bugs));
        assert!(again.calls().is_empty(), "{:?}", again.calls());
        // A stranger's comment of the same words is no notice.
        let faked = Fake { reminders: vec![Comment { author: "stranger".into(), ..fake.reminders[0].clone() }], ..Fake::new() };
        run(&faked, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &bugs));
        assert_eq!(faked.calls().len(), 2);
    }

    #[test]
    fn a_run_assigned_to_someone_else_mentions_them_too_and_a_failed_assignment_still_mentions_the_person() {
        let mut fake = Fake::new();
        fake.assignee = Assignee::AlreadyAssignedTo { email: "bo@example.com".into() };
        let bugs = ["CLM-12".to_string()];
        run(&fake, &cfg(Some("ada@example.com")), 0, |env| on_run_filed(env, "CLM-9", &bugs));
        assert_eq!(fake.calls().len(), 3, "{:?}", fake.calls());
        assert!(fake.calls()[2].starts_with("mention CLM-9 bo@example.com"));
        let mut down = Fake::new();
        down.fails = Some("assign");
        let failures = run(&down, &cfg(Some("ada@example.com")), 0, |env| {
            on_run_filed(env, "CLM-9", &bugs);
            env.take_failures()
        });
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(down.calls()[0].starts_with("mention CLM-9 ada@example.com"), "{:?}", down.calls());
    }

    #[test]
    fn a_run_with_no_person_or_no_notify_section_tells_and_hands_back_nothing() {
        let bugs = ["CLM-12".to_string()];
        for notify in [cfg(None), NotifyConfig::default()] {
            let fake = Fake::new();
            run(&fake, &notify, 0, |env| on_run_filed(env, "CLM-9", &bugs));
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        }
    }

    #[test]
    fn a_failed_run_notice_is_recorded_and_never_fails_the_run() {
        let mut fake = Fake::new();
        fake.fails = Some("mention");
        let bugs = ["CLM-12".to_string()];
        let failures = run(&fake, &cfg(Some("ada@example.com")), 0, |env| {
            on_run_filed(env, "CLM-9", &bugs);
            env.take_failures()
        });
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("CLM-9"));
    }

    #[test]
    fn a_reminder_covers_an_item_waiting_in_bug_review() {
        let mut fake = Fake::new();
        fake.items = vec![("CLM-12", "Bug review"), ("CLM-13", "Todo")];
        let owner = cfg(Some("ada@example.com"));
        assert!(run(&fake, &owner, 4 * H - 1, remind_once).reminded.is_empty(), "before the period");
        let report = run(&fake, &owner, 4 * H, remind_once);
        assert_eq!(report.reminded, ["CLM-12 (Bug review)"]);
        assert_eq!(fake.calls(), ["mention CLM-12 ada@example.com **Factory \u{b7} reminder** (Bug review)"]);
        // With no person named, the bug waits: it is not handed back, as it is no deliverable.
        let nobody = Fake { items: fake.items.clone(), ..Fake::new() };
        let report = run(&nobody, &cfg(None), 100 * H, remind_once);
        assert!(report.handed_back.is_empty() && report.reminded.is_empty() && nobody.calls().is_empty());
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

    #[test]
    fn a_failed_notification_is_recorded_and_never_fails_on_wait() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.notify = Ok(testkit::owner("ada@example.com"));
        let trust = Trust::new(["bot".to_string()]);
        let tracker = testkit::Scripted { items: vec![], entered: 0, comments: vec![], fail_notify: true, calls: Default::default() };
        let env = testkit::scripted_env(&cfg, &trust, &tracker, &|| 0);
        assert_eq!(on_wait(&env, "CLM-1", Gate::HandBack), Ok(()));
        let failures = env.take_failures();
        assert_eq!(failures.len(), 2);
        assert!(failures[0].starts_with("CLM-1: the work item could not be assigned"), "{failures:?}");
        assert!(failures[1].starts_with("CLM-1: the person could not be mentioned"), "{failures:?}");
        assert!(env.take_failures().is_empty(), "taken once");
    }

    #[test]
    fn a_late_first_reminder_does_not_cause_a_burst_in_a_pass() {
        let mut fake = Fake::new();
        fake.items = vec![("CLM-1", "Handed Back")];
        let owner = cfg(Some("ada@example.com"));
        // The first goes out at 40 h; at 41 h the second and third, overdue by the entry time, must not.
        assert_eq!(run(&fake, &owner, 40 * H, remind_once).reminded.len(), 1);
        fake.reminders = vec![Comment { id: "c1".into(), author: "bot".into(), created_at: 40 * H, body: "**Factory \u{b7} reminder** (Handed Back)".into() }];
        assert!(run(&fake, &owner, 41 * H, remind_once).reminded.is_empty());
        assert!(run(&fake, &owner, 44 * H - 1, remind_once).reminded.is_empty());
        assert_eq!(run(&fake, &owner, 44 * H, remind_once).reminded.len(), 1);
    }

    fn bo() -> Option<Actor> {
        Some(Actor { id: "u-bo".into(), kind: ActorKind::Person })
    }

    #[test]
    fn a_questions_gate_assigns_the_requester_and_falls_back_to_the_owner() {
        let owner = cfg(Some("ada@example.com"));
        let told = |fake: &Fake, gate: Gate| {
            let failures = run(fake, &owner, 0, |env| {
                on_wait(env, "CLM-1", gate).unwrap();
                env.take_failures()
            });
            (fake.calls()[0].clone(), failures)
        };
        let requester = || Fake { creator: bo(), email: Some("bo@example.com"), ..Fake::new() };
        for gate in [Gate::Answers, Gate::Spec] {
            let fake = requester();
            assert_eq!(told(&fake, gate), ("assign CLM-1 bo@example.com".to_string(), vec![]));
            assert_eq!(fake.calls()[1], format!("mention CLM-1 bo@example.com {}", wait_text(gate)));
            // Nobody to tell: not a person, not trusted, without an email, and Kiln itself.
            for fake in [
                Fake { creator: Some(Actor { id: "u-bo".into(), kind: ActorKind::App }), ..requester() },
                Fake { creator: Some(Actor { id: "u-eve".into(), kind: ActorKind::Person }), ..requester() },
                Fake { email: None, ..requester() },
                Fake { own_id: Some("u-bo"), ..requester() },
            ] {
                assert_eq!(told(&fake, gate), ("assign CLM-1 ada@example.com".to_string(), vec![]), "{gate:?} {:?} {:?}", fake.creator, fake.own_id);
            }
            // Not read: the owner is told, and the report says why it was not the requester.
            for fake in unreadable_requesters() {
                let (first, failures) = told(&fake, gate);
                assert_eq!(first, "assign CLM-1 ada@example.com", "{gate:?}");
                assert!(matches!(failures.as_slice(), [f] if f.starts_with("CLM-1: who made it could not be read")), "{failures:?}");
            }
        }
        // The other gates are the configured person's, whoever made the work item.
        for gate in [Gate::Plan, Gate::Pull, Gate::HandBack] {
            assert_eq!(told(&requester(), gate).0, "assign CLM-1 ada@example.com", "{gate:?}");
        }
    }

    /// A requester of whom one thing cannot be read: who they are, whether they are Kiln, their email.
    fn unreadable_requesters() -> [Fake; 3] {
        let requester = || Fake { creator: bo(), email: Some("bo@example.com"), ..Fake::new() };
        [Fake { creator: None, ..requester() }, Fake { own_id: None, ..requester() }, Fake { fails: Some("email"), ..requester() }]
    }

    #[test]
    fn a_requester_who_cannot_be_read_and_no_owner_leaves_the_item_waiting_until_one_can_be_told() {
        for unread in unreadable_requesters() {
            run(&unread, &cfg(None), 0, |env| {
                assert_eq!(tell_or_hand_back(env, "CLM-1", Gate::Answers), Ok(false), "it is not handed back");
                let failures = env.take_failures();
                assert!(matches!(failures.as_slice(), [f] if f.starts_with("CLM-1: who made it could not be read")), "{failures:?}");
            });
            assert!(unread.calls().is_empty());
            // The repair of a lost notification tries again, and a reminder that is due is not sent on a guess either.
            for (comments, now) in [(vec![], 2 * H), (vec![said(H, "bot", wait_text(Gate::Answers))], 5 * H)] {
                let waits = waiting("Needs answers", comments.clone());
                let fake = Fake { creator: unread.creator.clone(), own_id: unread.own_id, fails: unread.fails, ..waits };
                let report = run(&fake, &cfg(None), now, remind_once);
                assert!(fake.calls().is_empty() && report.handed_back.is_empty() && report.skipped.is_empty(), "{report:?}");
                assert!(matches!(report.errors.as_slice(), [e] if e.starts_with("CLM-1: who made it could not be read")), "{report:?}");
                let report = run(&waiting("Needs answers", comments), &cfg(None), now, remind_once);
                assert_eq!(report.reminded, ["CLM-1 (Needs answers)"], "once it can be read");
            }
        }
    }

    #[test]
    fn a_work_item_that_left_its_status_since_it_was_listed_is_left_alone() {
        let begun = said(H, "bot", "**Factory \u{b7} handed back** (notify)\n\nno person configured");
        let nobodys = |comments| Fake { creator: Some(testkit::made_by_a_bot()), ..waiting("Needs answers", comments) };
        for (fake, notify) in [
            (nobodys(vec![]), cfg(None)),
            (nobodys(vec![begun]), cfg(None)),
            (waiting("Spec review", vec![]), cfg(Some("ada@example.com"))),
            (waiting("Plan Review", vec![]), cfg(Some("ada@example.com"))),
        ] {
            let fake = Fake { moved_to: Some("Ideating"), ..fake };
            assert_eq!(run(&fake, &notify, 9 * H, remind_once), NotifyReport::default());
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        }
    }

    #[test]
    fn a_person_is_mentioned_even_when_the_item_cannot_be_assigned() {
        let fake = Fake { fails: Some("assign"), ..Fake::new() };
        let failures = run(&fake, &cfg(Some("ada@example.com")), 0, |env| {
            on_wait(env, "CLM-1", Gate::Pull).unwrap();
            env.take_failures()
        });
        assert_eq!(fake.calls(), [format!("mention CLM-1 ada@example.com {}", wait_text(Gate::Pull))]);
        assert!(matches!(failures.as_slice(), [f] if f.contains("could not be assigned")), "{failures:?}");
        // A repair that got as far has told them, and says what failed.
        let fake = Fake { fails: Some("assign"), ..waiting("Needs answers", vec![]) };
        let report = run(&fake, &cfg(None), 2 * H, remind_once);
        assert_eq!((report.reminded.len(), report.errors.len(), fake.calls().len()), (1, 1, 1), "{report:?}");
    }

    #[test]
    fn a_hand_back_for_want_of_a_person_names_the_status_to_move_the_item_to() {
        for (gate, state) in [(Gate::Plan, "Plan Review"), (Gate::Pull, "In Review"), (Gate::Answers, "Needs answers"), (Gate::Spec, "Spec review")] {
            let fake = Fake::new();
            run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", gate)).unwrap();
            let posted = fake.posted.borrow();
            // The reason stands alone in its paragraph: the metrics group hand-backs by it.
            assert!(
                posted[0].contains(")\n\nno person configured\n\n") && posted[0].trim_end().ends_with(&format!("move this item to {state}.")),
                "{posted:?}"
            );
        }
    }

    #[test]
    fn a_feature_item_handed_back_for_want_of_a_person_is_in_its_status_again_once_moved_there() {
        use kiln_core::facts::{IssueFacts, IssueKey};
        use kiln_core::place::{Place, place as placed};
        for (gate, state, then) in [(Gate::Answers, "Needs answers", Place::FeatureAwaitAnswers), (Gate::Spec, "Spec review", Place::FeatureAwaitSpecApproval)]
        {
            let fake = Fake::new();
            run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", gate)).unwrap();
            // Nothing takes a wait label off a feature item, and one would hide the status a person moves it to.
            let labels = fake.calls().iter().filter_map(|c| c.strip_prefix("label CLM-1 ")).map(str::to_string).collect();
            let key = IssueKey { repo: "o/r".into(), identifier: "CLM-1".into() };
            let facts = IssueFacts { key, state: state.into(), labels, records: vec![], worktree: None, pr: None, merged_pr: false };
            assert_eq!(placed(&facts, &place(), &Trust::new(["bot".to_string()])).place, then, "{:?}", fake.calls());
        }
    }

    #[test]
    fn a_requester_who_can_be_told_needs_no_configured_person() {
        let fake = Fake { creator: bo(), email: Some("bo@example.com"), ..Fake::new() };
        run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", Gate::Answers)).unwrap();
        assert!(fake.calls()[0].starts_with("assign CLM-1 bo@example.com"), "{:?}", fake.calls());
        let fake = Fake::new();
        run(&fake, &cfg(None), 0, |env| on_wait(env, "CLM-1", Gate::Answers)).unwrap();
        assert_eq!(fake.calls().last().unwrap(), "state CLM-1 Handed Back", "nobody at all: handed back as any gate is");
    }

    fn said(at: i64, author: &str, body: &str) -> Comment {
        Comment { id: format!("c{at}"), author: author.into(), created_at: at, body: body.into() }
    }

    /// A feature item in `state` since `H`, with these comments after its request record.
    fn waiting(state: &'static str, comments: Vec<Comment>) -> Fake {
        let request = said(1, "bot", "**Factory \u{b7} request**\n\nBuild a bus map.");
        let reminders = [vec![request], comments].concat();
        Fake { items: vec![("CLM-1", state)], entered: H, reminders, creator: bo(), email: Some("bo@example.com"), ..Fake::new() }
    }

    #[test]
    fn reminders_cover_needs_answers_and_spec_review() {
        let owner = cfg(Some("ada@example.com"));
        for (state, gate) in [("Needs answers", Gate::Answers), ("Spec review", Gate::Spec)] {
            let told = said(H, "bot", &format!("{}\n\n@[bo](u-bo)", wait_text(gate)));
            let fake = waiting(state, vec![told.clone()]);
            assert!(run(&fake, &owner, 5 * H - 1, remind_once).reminded.is_empty(), "before the period");
            assert_eq!(run(&fake, &owner, 5 * H, remind_once).reminded, [format!("CLM-1 ({state})")]);
            assert_eq!(fake.calls(), [format!("mention CLM-1 bo@example.com **Factory \u{b7} reminder** ({state})")], "the requester is reminded");
            // The next one is due a period after it, and there are at most three.
            let reminder = |n: i64| said(H + 4 * n * H, "bot", &format!("**Factory \u{b7} reminder** ({state})"));
            let fake = waiting(state, vec![told.clone(), reminder(1)]);
            assert!(run(&fake, &owner, 9 * H - 1, remind_once).reminded.is_empty());
            assert_eq!(run(&fake, &owner, 9 * H, remind_once).reminded.len(), 1);
            let fake = waiting(state, vec![told, reminder(1), reminder(2), reminder(3)]);
            assert!(run(&fake, &owner, 100 * H, remind_once).reminded.is_empty());
        }
    }

    #[test]
    fn a_wait_nobody_was_told_of_is_told_once_without_waiting_a_period() {
        let owner = cfg(Some("ada@example.com"));
        let ten_minutes = 600_000;
        for (state, gate) in [("Needs answers", Gate::Answers), ("Spec review", Gate::Spec)] {
            // One told in an earlier stay, and words like it from a stranger, do not count.
            let before = said(H - 1, "bot", wait_text(gate));
            let fake = waiting(state, vec![before, said(H, "stranger", wait_text(gate))]);
            assert!(run(&fake, &owner, H + ten_minutes - 1, remind_once).reminded.is_empty(), "the pass that moved it may still be about to tell");
            assert_eq!(run(&fake, &owner, H + ten_minutes, remind_once).reminded, [format!("CLM-1 ({state})")]);
            assert_eq!(fake.calls(), ["assign CLM-1 bo@example.com".to_string(), format!("mention CLM-1 bo@example.com {}", wait_text(gate))]);
            // Its own comment, or a reminder, is found by the next pass.
            for body in [format!("{}\n\n@[bo](u-bo)", wait_text(gate)), format!("**Factory \u{b7} reminder** ({state})")] {
                let fake = waiting(state, vec![said(H + ten_minutes, "bot", &body)]);
                assert!(run(&fake, &owner, H + ten_minutes + 1, remind_once).reminded.is_empty(), "{body}");
                assert!(fake.calls().is_empty());
            }
        }
        // The other statuses have only their reminders.
        for state in ["Plan Review", "In Review", "Handed Back", "Ideating", "Spec approved", "In delivery"] {
            assert!(run(&waiting(state, vec![]), &owner, H + ten_minutes, remind_once).reminded.is_empty(), "{state}");
        }
    }

    #[test]
    fn an_item_with_no_request_record_is_nobodys_wait() {
        let mut fake = waiting("Needs answers", vec![]);
        fake.reminders.clear();
        let report = run(&fake, &cfg(Some("ada@example.com")), 50 * H, remind_once);
        assert!(fake.calls().is_empty() && report.reminded.is_empty());
        assert!(report.skipped[0].starts_with("CLM-1: ") && report.skipped[0].contains("request"), "{report:?}");
        // A record of a stranger's is none.
        let mut fake = waiting("Needs answers", vec![]);
        fake.reminders[0].author = "stranger".into();
        run(&fake, &cfg(Some("ada@example.com")), 50 * H, remind_once);
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_hand_back_for_want_of_a_person_that_was_cut_short_is_finished() {
        let nobody = |comments| Fake { creator: Some(testkit::made_by_a_bot()), ..waiting("Needs answers", comments) };
        let grace = rules::UNTOLD_AFTER_MS;
        // Killed before anything was written.
        let fake = nobody(vec![]);
        assert!(run(&fake, &cfg(None), H + grace - 1, remind_once).handed_back.is_empty());
        let report = run(&fake, &cfg(None), H + grace, remind_once);
        assert_eq!(fake.calls(), ["comment CLM-1 **Factory \u{b7} handed back** (notify)", "state CLM-1 Handed Back"]);
        assert_eq!(report.handed_back, ["CLM-1 (Needs answers)"]);
        // Killed after the record: only the move is left.
        let fake = nobody(vec![said(H, "bot", "**Factory \u{b7} handed back** (notify)\n\nno person configured")]);
        run(&fake, &cfg(None), H + grace, remind_once);
        assert_eq!(fake.calls(), ["state CLM-1 Handed Back"]);
        // One of an earlier stay is done with, and a failure is said.
        let fake = Fake { fails: Some("state"), ..nobody(vec![said(H - 1, "bot", "**Factory \u{b7} handed back** (notify)")]) };
        let report = run(&fake, &cfg(None), H + grace, remind_once);
        assert_eq!(fake.calls().len(), 1);
        assert!(report.handed_back.is_empty() && report.errors[0].starts_with("CLM-1: "), "{report:?}");
    }

    #[test]
    fn a_hand_back_that_was_begun_is_finished_even_when_a_person_can_be_told_now() {
        let fake = waiting("Spec review", vec![said(H, "bot", "**Factory \u{b7} handed back** (notify)")]);
        run(&fake, &cfg(Some("ada@example.com")), 5 * H, remind_once);
        assert_eq!(fake.calls(), ["state CLM-1 Handed Back"]);
    }

    #[test]
    fn without_a_notify_section_no_feature_wait_is_told_or_handed_back() {
        let fake = Fake { creator: Some(testkit::made_by_a_bot()), ..waiting("Needs answers", vec![]) };
        run(&fake, &NotifyConfig::default(), 50 * H, remind_once);
        run(&fake, &NotifyConfig::default(), 50 * H, |env| remind_in_sweep(env, |_| true));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn the_sweep_tells_a_requester_when_no_person_is_configured() {
        let fake = waiting("Needs answers", vec![]);
        assert_eq!(run(&fake, &cfg(None), 5 * H, |env| remind_in_sweep(env, |_| true)), ["notify: reminded CLM-1 (Needs answers)"]);
        let fake = Fake { creator: Some(testkit::made_by_a_bot()), ..waiting("Needs answers", vec![]) };
        assert_eq!(run(&fake, &cfg(None), 5 * H, |env| remind_in_sweep(env, |_| true)), ["notify: handed back CLM-1 (Needs answers): no person configured"]);
    }

    #[test]
    fn a_wait_that_could_not_be_told_is_an_error_and_is_tried_again() {
        let fake = Fake { fails: Some("mention"), ..waiting("Needs answers", vec![]) };
        for _ in 0..2 {
            let report = run(&fake, &cfg(Some("ada@example.com")), 5 * H, remind_once);
            assert!(report.reminded.is_empty() && report.errors[0].starts_with("CLM-1: "), "{report:?}");
        }
        assert_eq!(fake.calls(), ["assign CLM-1 bo@example.com"; 2]);
    }

    #[test]
    fn a_wait_that_was_told_of_is_not_handed_back_when_nobody_is_left_to_remind() {
        let told = said(H, "bot", wait_text(Gate::Spec));
        let fake = Fake { creator: Some(testkit::made_by_a_bot()), ..waiting("Spec review", vec![told]) };
        let report = run(&fake, &cfg(None), 5 * H, remind_once);
        assert!(fake.calls().is_empty() && report.skipped == ["CLM-1: no person configured for Spec review"], "{report:?}");
    }

    #[test]
    fn the_sweep_reads_nothing_when_there_can_be_nobody_to_tell() {
        // A listing that is made fails, and is a line of the report.
        let fake = Fake { fails: Some("list"), ..Fake::new() };
        let without_features = PlaceConfig { feature: None, ..place() };
        let (owner, nobody, off) = (cfg(Some("ada@example.com")), cfg(None), NotifyConfig::default());
        for (notify, place, listed, why) in [
            (&owner, &without_features, true, "the owner is told of the other waits"),
            (&nobody, &place(), true, "a feature request has a person of its own"),
            (&nobody, &without_features, false, "nobody to tell"),
            (&off, &place(), false, "no [notify] section"),
        ] {
            let lines = run(&fake, notify, 5 * H, |env| remind_in_sweep(&NotifyEnv { place, failures: RefCell::default(), ..*env }, |_| true));
            assert_eq!(lines.len(), usize::from(listed), "{why}: {lines:?}");
            assert!(lines.iter().all(|line| line.contains("could not be listed")), "{why}: {lines:?}");
        }
    }
}
