//! When a person is reminded, and what is said to them. No I/O.

use super::config::Gate;

const HOUR_MS: i64 = 3_600_000;

/// How long after a feature item entered a person's status its notification is taken for lost: the pass that moved it there
/// sends one within seconds, and was cut short when there is still none.
pub const UNTOLD_AFTER_MS: i64 = 10 * 60 * 1000;

/// Whether a reminder is due: the work item entered its state at `entered_at`, and `sent_since_entry` reminders went
/// out since, the newest at `last_sent_at`. The first is due one period after the entry, each next one one period after
/// the previous one (so a late reminder is not followed by a burst of overdue ones), and none after `max`. Reminders
/// that cannot be dated are not guessed at: none is due. Times are milliseconds.
pub fn reminder_due(entered_at: i64, last_sent_at: Option<i64>, now: i64, period_hours: u32, max: u32, sent_since_entry: u32) -> bool {
    if sent_since_entry >= max {
        return false;
    }
    let anchor = if sent_since_entry == 0 { Some(entered_at) } else { last_sent_at };
    anchor.is_some_and(|from| now >= from.saturating_add(i64::from(period_hours).saturating_mul(HOUR_MS)))
}

/// The text a person is notified with when a work item enters a waiting state.
pub fn wait_text(gate: Gate) -> &'static str {
    match gate {
        Gate::Plan => "A plan is waiting for your approval.",
        Gate::Pull => "A pull request is waiting for your review.",
        Gate::HandBack => "The factory handed this work item back and waits for your decision.",
        Gate::Answers => "The factory has questions about this request and waits for your answers.",
        Gate::Spec => "A specification is waiting for your approval.",
        Gate::Bug => "A bug an exploratory run found is waiting for your judgment.",
    }
}

/// The words a run's notice starts with: what a pass that finds it on the run item knows the person was told.
pub const RUN_NOTICE: &str = "An exploratory run filed bugs, and they wait for your judgment.";

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;

    #[test]
    fn no_reminder_before_the_period() {
        assert!(!reminder_due(1_000, None, 1_000 + 4 * H - 1, 4, 3, 0));
        assert!(!reminder_due(1_000, None, 1_000, 4, 3, 0));
    }

    #[test]
    fn one_reminder_at_the_period() {
        assert!(reminder_due(1_000, None, 1_000 + 4 * H, 4, 3, 0));
        assert!(reminder_due(1_000, None, 1_000 + 40 * H, 4, 3, 0), "a restart late in the period still sends");
    }

    #[test]
    fn none_after_the_maximum() {
        assert!(!reminder_due(1_000, Some(1_000 + 12 * H), 1_000 + 400 * H, 4, 3, 3));
        assert!(!reminder_due(1_000, None, 1_000 + 400 * H, 4, 0, 0));
    }

    #[test]
    fn the_next_is_due_one_period_after_the_last() {
        assert!(!reminder_due(0, Some(5 * H), 9 * H - 1, 4, 3, 1));
        assert!(reminder_due(0, Some(5 * H), 9 * H, 4, 3, 1), "exactly one period after the last");
        assert!(!reminder_due(0, Some(9 * H), 13 * H - 1, 4, 3, 2));
        assert!(reminder_due(0, Some(9 * H), 13 * H, 4, 3, 2));
    }

    #[test]
    fn a_late_first_reminder_does_not_cause_a_burst() {
        // The first goes out at 40 h (the process was down), not at 4 h.
        assert!(reminder_due(0, None, 40 * H, 4, 3, 0));
        assert!(!reminder_due(0, Some(40 * H), 41 * H, 4, 3, 1), "the second is not overdue");
        assert!(!reminder_due(0, Some(40 * H), 44 * H - 1, 4, 3, 1));
        assert!(reminder_due(0, Some(40 * H), 44 * H, 4, 3, 1));
    }

    #[test]
    fn a_count_with_no_time_is_not_due() {
        // Reminders were sent but none can be dated: nothing is guessed.
        assert!(!reminder_due(0, None, 400 * H, 4, 3, 1));
    }

    #[test]
    fn each_gate_has_its_own_text() {
        let texts =
            [wait_text(Gate::Plan), wait_text(Gate::Pull), wait_text(Gate::HandBack), wait_text(Gate::Answers), wait_text(Gate::Spec), wait_text(Gate::Bug)];
        assert!(texts.iter().all(|t| !t.is_empty()));
        for (i, a) in texts.iter().enumerate() {
            assert!(texts[i + 1..].iter().all(|b| a != b), "{a} is used twice");
        }
    }
}
