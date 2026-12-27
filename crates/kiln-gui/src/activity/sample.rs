//! A fixture `Activity` shared by the vm and view tests.

use kiln_api::{ActionRow, Activity, AgentState};

/// A running implement station that has read a file and run a command.
pub fn activity() -> Activity {
    let action = |seq, at, tool: &str, text: &str| ActionRow { seq, at, tool: tool.into(), text: text.into() };
    Activity {
        issue: "CLM-12".into(),
        station: "implement".into(),
        state: AgentState::Running,
        withheld: false,
        capped: false,
        earlier_not_shown: 0,
        last_action_age_secs: Some(6),
        actions: vec![
            action(1, 1_709_215_331, "Read", "crates/kiln-runtime/src/store/mod.rs"),
            action(2, 1_709_215_339, "Bash", "cargo test -p kiln-runtime store::"),
        ],
    }
}
