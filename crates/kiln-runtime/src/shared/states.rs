//! Whether the optional statuses `linear.states.planReview` and `linear.states.handedBack` exist in the team.

use kiln_core::place::PlaceConfig;
use kiln_core::tracker::TeamStates;

/// Each configured new status must exist in the team, or nothing is run. A key left unset is not checked.
#[allow(dead_code)] // the loops call it at start-up once the later tasks wire it in
pub(crate) fn check_new_states(states: &dyn TeamStates, team: &str, place: &PlaceConfig) -> Result<(), String> {
    for (key, state) in [("linear.states.planReview", &place.plan_review), ("linear.states.handedBack", &place.handed_back)] {
        let Some(state) = state else { continue };
        match states.state_exists(team, state) {
            Ok(true) => {}
            Ok(false) => return Err(format!("the team {team} has no state named {state:?} ({key})")),
            Err(e) => return Err(format!("the states of {team} could not be read: {e}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::tracker::SourceError;
    use std::cell::RefCell;

    struct Team {
        has: Vec<&'static str>,
        asked: RefCell<Vec<String>>,
    }

    impl TeamStates for Team {
        fn state_exists(&self, _: &str, state: &str) -> Result<bool, SourceError> {
            self.asked.borrow_mut().push(state.to_string());
            Ok(self.has.contains(&state))
        }
    }

    fn place(plan_review: Option<&str>, handed_back: Option<&str>) -> PlaceConfig {
        PlaceConfig {
            intake: "Todo".into(),
            fallback: vec![],
            working: "In Progress".into(),
            review: "In Review".into(),
            closed: vec![],
            wait_labels: vec![],
            plan_review: plan_review.map(Into::into),
            handed_back: handed_back.map(Into::into),
        }
    }

    #[test]
    fn a_configured_state_the_team_lacks_is_refused_naming_its_key() {
        let team = Team { has: vec!["Handed Back"], asked: RefCell::default() };
        let e = check_new_states(&team, "Cityloom", &place(Some("Plan Review"), Some("Handed Back"))).unwrap_err();
        assert!(e.contains("linear.states.planReview") && e.contains("Plan Review") && e.contains("Cityloom"), "{e}");
        let team = Team { has: vec!["Plan Review"], asked: RefCell::default() };
        let e = check_new_states(&team, "Cityloom", &place(Some("Plan Review"), Some("Handed Back"))).unwrap_err();
        assert!(e.contains("linear.states.handedBack"), "{e}");
        let team = Team { has: vec!["Plan Review", "Handed Back"], asked: RefCell::default() };
        assert!(check_new_states(&team, "Cityloom", &place(Some("Plan Review"), Some("Handed Back"))).is_ok());
        assert_eq!(*team.asked.borrow(), ["Plan Review", "Handed Back"]);
    }

    #[test]
    fn unset_states_are_not_checked() {
        let team = Team { has: vec![], asked: RefCell::default() };
        assert!(check_new_states(&team, "Cityloom", &place(None, None)).is_ok());
        assert!(team.asked.borrow().is_empty());
    }
}
