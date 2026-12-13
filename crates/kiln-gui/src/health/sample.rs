//! Fixtures `Health` shared by the vm and view tests.

use kiln_api::{
    Fresh, Health, JudgingRun, PassNote, ProviderState, QueueRow, SweepState, WebhookState,
};

pub const HOSTILE: &str = "<img src=x onerror=alert(1)>";
pub const REASON: &str = "Recorded by the phase 3 daemon, which has not run yet.";

/// A fresh database before phase 3 ran: only passes and judging runs exist.
pub fn unrecorded() -> Health {
    Health {
        fresh: Fresh {
            as_of: Some(1_709_214_720),
            stale: false,
        },
        providers: vec![],
        queue: vec![],
        webhooks: vec![],
        sweep: None,
        passes: vec![
            PassNote {
                loop_name: "merge".into(),
                ended_at: 1_709_214_720,
                summary: "Merge pass: 0 merged, 0 handed back, 0 errors.".into(),
            },
            PassNote {
                loop_name: "intake".into(),
                ended_at: 1_709_210_000,
                summary: "Intake pass: 2 taken, 1 planned, 0 handed back.".into(),
            },
        ],
        judging: vec![],
        unrecorded: ["Providers", "Queue", "Webhooks", "Sweep"]
            .iter()
            .map(|n| format!("{n}: {REASON}"))
            .collect(),
    }
}

/// Everything recorded: a provider limited until a time and one with no reset, a queue row, a webhook,
/// a sweep, and two judging runs with no result.
pub fn recorded() -> Health {
    Health {
        providers: vec![
            ProviderState {
                name: "claude".into(),
                state: "limited".into(),
                until: Some(1_709_218_320),
                note: "usage limit".into(),
            },
            ProviderState {
                name: "codex".into(),
                state: "available".into(),
                until: None,
                note: String::new(),
            },
        ],
        queue: vec![QueueRow {
            key: "CLM-904".into(),
            project: "cityloom".into(),
            next_step: "review".into(),
            why: "waiting for a slot".into(),
        }],
        webhooks: vec![WebhookState {
            source: "github".into(),
            last_delivery: Some(1_709_214_000),
            state: "healthy".into(),
        }],
        sweep: Some(SweepState {
            last_at: Some(1_709_213_000),
            note: "3 stale items".into(),
        }),
        judging: vec![
            JudgingRun {
                key: "CLM-904".into(),
                project: "cityloom".into(),
                at: 1_709_214_000,
                reason: "the judge timed out".into(),
                attempt: 2,
                of: 3,
            },
            JudgingRun {
                key: "CLM-901".into(),
                project: "cityloom".into(),
                at: 1_709_213_000,
                reason: "no answer".into(),
                attempt: 1,
                of: 3,
            },
        ],
        unrecorded: vec![],
        ..unrecorded()
    }
}
