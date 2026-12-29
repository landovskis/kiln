//! Whether the optional statuses (`linear.states.planReview`, `linear.states.handedBack` and the five feature statuses) exist in
//! the team.

use kiln_core::place::PlaceConfig;
use kiln_core::tracker::TeamStates;

/// Each configured new status must exist in the team, or nothing is run. A key left unset is not checked.
pub(crate) fn check_new_states(states: &dyn TeamStates, team: &str, place: &PlaceConfig) -> Result<(), String> {
    let mut keyed = vec![("linear.states.planReview", place.plan_review.as_ref()), ("linear.states.handedBack", place.handed_back.as_ref())];
    if let Some(f) = &place.feature {
        keyed.extend([
            ("linear.states.ideating", Some(&f.ideating)),
            ("linear.states.needsAnswers", Some(&f.needs_answers)),
            ("linear.states.specReview", Some(&f.spec_review)),
            ("linear.states.specApproved", Some(&f.spec_approved)),
            ("linear.states.inDelivery", Some(&f.in_delivery)),
        ]);
    }
    for (key, state) in keyed {
        let Some(state) = state else { continue };
        match states.state_exists(team, state) {
            Ok(true) => {}
            Ok(false) => return Err(format!("the team {team} has no state named {state:?} ({key})")),
            Err(e) => return Err(format!("the states of {team} could not be read: {e}")),
        }
    }
    Ok(())
}

/// The check as a loop makes it where it builds its live environment: a status the team lacks refuses the pass, before any
/// work is done.
pub(crate) fn refuse_missing_states(states: &dyn TeamStates, cfg: &crate::config::Config) -> Result<(), String> {
    check_new_states(states, &cfg.linear_team, &cfg.place).map_err(|why| format!("the pass is refused: {why}"))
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
            feature: None,
        }
    }

    #[test]
    fn a_pass_is_refused_before_any_work_when_the_team_lacks_a_configured_status() {
        let mut cfg = crate::shared::testutil::config(vec![crate::shared::testutil::project("p1", false)]);
        cfg.place = place(Some("Plan Review"), Some("Handed Back"));
        let lacking = Team { has: vec!["Handed Back"], asked: RefCell::default() };
        let e = refuse_missing_states(&lacking, &cfg).unwrap_err();
        assert!(e.starts_with("the pass is refused: ") && e.contains("linear.states.planReview"), "{e}");
        let present = Team { has: vec!["Plan Review", "Handed Back"], asked: RefCell::default() };
        assert_eq!(refuse_missing_states(&present, &cfg), Ok(()));
        // Not configured: the feature is off, and the team is not even asked.
        cfg.place = place(None, None);
        let none = Team { has: vec![], asked: RefCell::default() };
        assert_eq!(refuse_missing_states(&none, &cfg), Ok(()));
        assert!(none.asked.borrow().is_empty());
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
    fn each_feature_status_must_exist_once_the_feature_statuses_are_configured() {
        let mut with_feature = place(None, None);
        with_feature.feature = Some(kiln_core::place::FeatureStates {
            ideating: "Ideating".into(),
            needs_answers: "Needs answers".into(),
            spec_review: "Spec review".into(),
            spec_approved: "Spec approved".into(),
            in_delivery: "In delivery".into(),
        });
        let all = vec!["Ideating", "Needs answers", "Spec review", "Spec approved", "In delivery"];
        let team = Team { has: all.clone(), asked: RefCell::default() };
        assert!(check_new_states(&team, "Cityloom", &with_feature).is_ok());
        assert_eq!(*team.asked.borrow(), all);
        for (missing, key) in all.iter().zip(["ideating", "needsAnswers", "specReview", "specApproved", "inDelivery"]) {
            let team = Team { has: all.iter().copied().filter(|s| s != missing).collect(), asked: RefCell::default() };
            let e = check_new_states(&team, "Cityloom", &with_feature).unwrap_err();
            assert!(e.contains(&format!("linear.states.{key}")) && e.contains(missing), "{e}");
        }
    }

    #[test]
    fn unset_states_are_not_checked() {
        let team = Team { has: vec![], asked: RefCell::default() };
        assert!(check_new_states(&team, "Cityloom", &place(None, None)).is_ok());
        assert!(team.asked.borrow().is_empty());
    }
}
