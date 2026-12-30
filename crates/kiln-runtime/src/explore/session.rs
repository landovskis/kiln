//! The limits of one exploring session. The model reaches the app only through the trusted driver, one action at a time; the driver
//! counts the actions and the minutes and answers `stop` once a limit is reached, and the sandbox's own timeout kills a session that
//! ignores it. What the station is allowed (its network, its environment, its tools) is the product owner's provisioned sandbox, see
//! `docs/superpowers/specs/2026-12-29-exploratory-testing-stage-3-proof.md`.

use kiln_core::record::StopReason;

/// What bounds a session, from `[explore]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_turns: u32,
    pub max_minutes: u32,
}

/// Why the session stops now, if it does: the turn limit once `turns` actions were taken, the time limit once `elapsed_secs` reach
/// `max_minutes`. The time limit wins when both hold, since it is the one that also cuts a stuck action short.
pub fn stop_reason(turns: u32, elapsed_secs: u64, limits: Limits) -> Option<StopReason> {
    if elapsed_secs >= u64::from(limits.max_minutes) * 60 {
        Some(StopReason::TimeLimit)
    } else if turns >= limits.max_turns {
        Some(StopReason::TurnLimit)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits { max_turns: 60, max_minutes: 30 };

    #[test]
    fn a_session_inside_both_limits_goes_on() {
        assert_eq!(stop_reason(0, 0, LIMITS), None);
        assert_eq!(stop_reason(59, 30 * 60 - 1, LIMITS), None);
    }

    #[test]
    fn a_session_that_runs_over_its_wall_clock_is_stopped_and_reports_time_limit() {
        assert_eq!(stop_reason(1, 30 * 60, LIMITS), Some(StopReason::TimeLimit));
        assert_eq!(stop_reason(1, 99_999, LIMITS), Some(StopReason::TimeLimit));
    }

    #[test]
    fn a_session_that_takes_its_last_turn_reports_turn_limit() {
        assert_eq!(stop_reason(60, 5, LIMITS), Some(StopReason::TurnLimit));
        assert_eq!(stop_reason(61, 5, LIMITS), Some(StopReason::TurnLimit));
    }

    #[test]
    fn both_limits_at_once_report_the_time_limit() {
        assert_eq!(stop_reason(60, 30 * 60, LIMITS), Some(StopReason::TimeLimit));
    }
}
