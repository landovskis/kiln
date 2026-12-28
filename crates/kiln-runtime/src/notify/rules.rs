//! When a person is reminded, and what is said to them. No I/O.

use super::config::Gate;

const HOUR_MS: i64 = 3_600_000;

/// Whether a reminder is due: the work item entered its state at `entered_at` and `sent_since_entry` reminders went
/// out since. The first is due one period after the entry, the next one period after that, and none after `max`.
/// Times are milliseconds.
pub fn reminder_due(entered_at: i64, now: i64, period_hours: u32, max: u32, sent_since_entry: u32) -> bool {
    if sent_since_entry >= max {
        return false;
    }
    let due = entered_at.saturating_add(i64::from(period_hours).saturating_mul(HOUR_MS).saturating_mul(i64::from(sent_since_entry) + 1));
    now >= due
}

/// The text a person is notified with when a work item enters a waiting state.
pub fn wait_text(gate: Gate) -> &'static str {
    match gate {
        Gate::Plan => "A plan is waiting for your approval.",
        Gate::Pull => "A pull request is waiting for your review.",
        Gate::HandBack => "The factory handed this work item back and waits for your decision.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;

    #[test]
    fn no_reminder_before_the_period() {
        assert!(!reminder_due(1_000, 1_000 + 4 * H - 1, 4, 3, 0));
        assert!(!reminder_due(1_000, 1_000, 4, 3, 0));
    }

    #[test]
    fn one_reminder_at_the_period() {
        assert!(reminder_due(1_000, 1_000 + 4 * H, 4, 3, 0));
        assert!(reminder_due(1_000, 1_000 + 40 * H, 4, 3, 0), "a restart late in the period still sends");
    }

    #[test]
    fn none_after_the_maximum() {
        assert!(!reminder_due(1_000, 1_000 + 400 * H, 4, 3, 3));
        assert!(!reminder_due(1_000, 1_000 + 400 * H, 4, 0, 0));
    }

    #[test]
    fn the_next_is_due_one_period_after_the_last() {
        assert!(!reminder_due(0, 8 * H - 1, 4, 3, 1));
        assert!(reminder_due(0, 8 * H, 4, 3, 1));
        assert!(!reminder_due(0, 12 * H - 1, 4, 3, 2));
        assert!(reminder_due(0, 12 * H, 4, 3, 2));
    }

    #[test]
    fn each_gate_has_its_own_text() {
        let texts = [wait_text(Gate::Plan), wait_text(Gate::Pull), wait_text(Gate::HandBack)];
        assert!(texts.iter().all(|t| !t.is_empty()));
        assert!(texts[0] != texts[1] && texts[1] != texts[2] && texts[0] != texts[2]);
    }
}
