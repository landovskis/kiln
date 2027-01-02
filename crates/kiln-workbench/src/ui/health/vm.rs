//! The Health view-model: providers, queue, webhooks, sweep, passes, and judging runs with no result.

use kiln_api::Health;

use crate::ui::shared::banner::{Freshness, freshness};
use crate::ui::shared::feed::Feed;
use crate::ui::shared::time::date_hhmm;

pub const NOT_RECORDED: &str = "Not recorded yet";
const NEVER_RECORDED: &str = "Never recorded without errors";
const NO_REPOSITORIES: &str = "No repository is recorded yet.";
pub const JUDGING_HEADING: &str = "Judging with no result";
pub const JUDGING_NOTE: &str = "These are not counted as failed tests.";
pub const NO_JUDGING: &str = "No judging runs without a result.";

#[derive(Debug, Clone, PartialEq)]
pub struct HealthPage {
    pub notice: Option<String>,
    pub data: Option<HealthVm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HealthVm {
    pub freshness: Freshness,
    /// Repositories, Providers, Queue, Webhooks, Sweep, Intake, plan and integrate passes.
    pub panels: Vec<PanelVm>,
    pub judging: JudgingVm,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PanelVm {
    pub heading: &'static str,
    pub body: PanelBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PanelBody {
    /// "Not recorded yet" and the reason the line gave (may be empty).
    Unrecorded {
        reason: String,
    },
    Empty(&'static str),
    Items(Vec<ItemVm>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemVm {
    pub title: String,
    /// A state word, when the item has one.
    pub chip: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgingVm {
    pub heading: &'static str,
    pub note: &'static str,
    pub runs: Vec<ItemVm>,
    pub empty: &'static str,
}

pub fn page(feed: &Feed<Health>) -> HealthPage {
    HealthPage { notice: feed.notice(), data: feed.data().map(|h| HealthVm::from_api(h).aged(feed.aged())) }
}

/// Queue and sweep messages from the health API embed timestamps in prose.
fn local_note(note: &str) -> String {
    let mut result = String::with_capacity(note.len());
    let mut start = 0;
    for (end, _) in note.match_indices(" UTC") {
        let Some(pos) = end.checked_sub(16).filter(|&pos| pos >= start) else { continue };
        let Some(stamp) = note.get(pos..end) else { continue };
        if let Ok(time) = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M") {
            result.push_str(&note[start..pos]);
            result.push_str(&date_hhmm(time.and_utc().timestamp()));
            start = end + 4;
        }
    }
    result.push_str(&note[start..]);
    result
}

/// The reason the line gave for a section it has no source for: `Some` only when an entry names it.
fn unrecorded_reason(entries: &[String], section: &str) -> Option<String> {
    entries.iter().find_map(|entry| {
        let rest = entry.strip_prefix(section)?;
        if rest.is_empty() {
            return Some(String::new());
        }
        rest.strip_prefix(':').map(|reason| reason.trim().to_string())
    })
}

/// A panel: the data when there is some; otherwise "Not recorded yet" if the line named the section; otherwise the empty text.
fn panel(health: &Health, heading: &'static str, items: Vec<ItemVm>, empty: &'static str) -> PanelVm {
    let body = if !items.is_empty() {
        PanelBody::Items(items)
    } else if let Some(reason) = unrecorded_reason(&health.unrecorded, heading) {
        PanelBody::Unrecorded { reason }
    } else {
        PanelBody::Empty(empty)
    };
    PanelVm { heading, body }
}

impl HealthVm {
    /// The same page, stale when the feed has gone too long without a good poll.
    pub fn aged(mut self, aged: bool) -> HealthVm {
        self.freshness = self.freshness.aged(aged);
        self
    }

    pub fn from_api(health: &Health) -> HealthVm {
        let repositories = health
            .repositories
            .iter()
            .map(|r| ItemVm {
                title: r.repo.clone(),
                chip: r.stale.then(|| "Stale".to_string()),
                lines: vec![r.recorded_at.map_or_else(|| NEVER_RECORDED.to_string(), |at| format!("Last recorded {}", date_hhmm(at)))],
            })
            .collect();
        let providers = health
            .providers
            .iter()
            .map(|p| ItemVm {
                title: p.name.clone(),
                chip: Some(p.state.clone()),
                // A reset time only when the line recorded one.
                lines: p.until.map(|at| format!("Resets at {}", date_hhmm(at))).into_iter().chain((!p.note.is_empty()).then(|| p.note.clone())).collect(),
            })
            .collect();
        let queue = health
            .queue
            .iter()
            .map(|q| ItemVm {
                title: q.key.clone(),
                chip: None,
                lines: [q.project.clone(), format!("Next step: {}", q.next_step)].into_iter().chain((!q.why.is_empty()).then(|| local_note(&q.why))).collect(),
            })
            .collect();
        let webhooks = health
            .webhooks
            .iter()
            .map(|w| ItemVm {
                title: w.source.clone(),
                chip: Some(w.state.clone()),
                lines: vec![w.last_delivery.map_or_else(|| "No delivery recorded".to_string(), |at| format!("Last delivery {}", date_hhmm(at)))],
            })
            .collect();
        let sweep = health
            .sweep
            .iter()
            .map(|s| ItemVm {
                title: s.last_at.map_or_else(|| "No sweep time recorded".to_string(), |at| format!("Last sweep {}", date_hhmm(at))),
                chip: None,
                lines: (!s.note.is_empty()).then(|| local_note(&s.note)).into_iter().collect(),
            })
            .collect();
        let passes: Vec<ItemVm> = health
            .passes
            .iter()
            .map(|p| ItemVm { title: crate::display_name(&p.loop_name).into(), chip: None, lines: vec![date_hhmm(p.ended_at), p.summary.clone()] })
            .collect();
        let runs = health
            .judging
            .iter()
            .map(|r| ItemVm {
                title: r.key.clone(),
                chip: None,
                lines: vec![date_hhmm(r.at), r.project.clone(), r.reason.clone(), format!("try {} of {}", r.attempt, r.of)],
            })
            .collect();
        HealthVm {
            freshness: freshness(&health.fresh),
            panels: vec![
                panel(health, "Repositories", repositories, NO_REPOSITORIES),
                panel(health, "Providers", providers, "No providers recorded."),
                panel(health, "Queue", queue, "Nothing is queued."),
                panel(health, "Webhooks", webhooks, "No webhook deliveries recorded."),
                panel(health, "Sweep", sweep, "No sweep recorded."),
                PanelVm {
                    heading: "Intake, plan and integrate passes",
                    body: if passes.is_empty() { PanelBody::Empty("No passes recorded yet.") } else { PanelBody::Items(passes) },
                },
            ],
            judging: JudgingVm { heading: JUDGING_HEADING, note: JUDGING_NOTE, runs, empty: NO_JUDGING },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::health::sample::{self, REASON};

    fn panel<'a>(vm: &'a HealthVm, heading: &str) -> &'a PanelVm {
        vm.panels.iter().find(|p| p.heading == heading).unwrap_or_else(|| panic!("{heading}"))
    }

    #[test]
    fn health_notes_convert_each_timestamp_and_leave_other_text_alone() {
        assert_eq!(local_note("due 2024-01-01 00:05 UTC, ended 2024-07-01 08:10 UTC."), "due 2024-01-01 00:05, ended 2024-07-01 08:10.");
        assert_eq!(local_note("é UTC / no time in UTC"), "é UTC / no time in UTC");
    }

    #[test]
    fn unrecorded_panels_say_not_recorded_yet_with_the_reason() {
        let vm = HealthVm::from_api(&sample::unrecorded());
        let headings: Vec<_> = vm.panels.iter().map(|p| p.heading).collect();
        assert_eq!(headings, ["Repositories", "Providers", "Queue", "Webhooks", "Sweep", "Intake, plan and integrate passes"]);
        for name in ["Providers", "Queue", "Webhooks", "Sweep"] {
            assert_eq!(panel(&vm, name).body, PanelBody::Unrecorded { reason: REASON.into() }, "{name}");
        }
        assert!(matches!(&panel(&vm, "Intake, plan and integrate passes").body, PanelBody::Items(items) if items.len() == 3));
    }

    #[test]
    fn an_empty_panel_without_an_unrecorded_entry_says_it_is_empty_not_unrecorded() {
        let mut h = sample::unrecorded();
        h.unrecorded = vec!["Queue: no store".into()];
        h.passes.clear();
        let vm = HealthVm::from_api(&h);
        assert_eq!(panel(&vm, "Queue").body, PanelBody::Unrecorded { reason: "no store".into() });
        assert_eq!(panel(&vm, "Providers").body, PanelBody::Empty("No providers recorded."));
        assert_eq!(panel(&vm, "Webhooks").body, PanelBody::Empty("No webhook deliveries recorded."));
        assert_eq!(panel(&vm, "Sweep").body, PanelBody::Empty("No sweep recorded."));
        assert_eq!(panel(&vm, "Intake, plan and integrate passes").body, PanelBody::Empty("No passes recorded yet."));
    }

    #[test]
    fn recorded_data_wins_over_an_unrecorded_entry() {
        let mut h = sample::recorded();
        h.unrecorded = vec![format!("Providers: {REASON}")];
        let vm = HealthVm::from_api(&h);
        assert!(matches!(panel(&vm, "Providers").body, PanelBody::Items(_)));
    }

    #[test]
    fn the_provider_reset_time_is_shown_when_recorded() {
        let vm = HealthVm::from_api(&sample::recorded());
        let PanelBody::Items(items) = &panel(&vm, "Providers").body else { panic!() };
        assert_eq!((items[0].title.as_str(), items[0].chip.as_deref()), ("claude", Some("limited")));
        assert_eq!(items[0].lines, ["Resets at 2024-02-29 14:52", "usage limit"]);
        assert_eq!((items[1].title.as_str(), items[1].chip.as_deref()), ("codex", Some("available")));
        assert!(items[1].lines.is_empty(), "no reset time is invented: {:?}", items[1].lines);
    }

    #[test]
    fn queue_webhooks_sweep_and_passes_show_what_is_recorded() {
        let vm = HealthVm::from_api(&sample::recorded());
        let items = |name| match &panel(&vm, name).body {
            PanelBody::Items(items) => items.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(items("Queue")[0].title, "CLM-904");
        assert_eq!(items("Queue")[0].lines, ["cityloom", "Next step: review", "waiting for a slot"]);
        assert_eq!(items("Webhooks")[0].chip.as_deref(), Some("healthy"));
        assert_eq!(items("Webhooks")[0].lines, ["Last delivery 2024-02-29 13:40"]);
        assert_eq!(items("Sweep")[0].title, "Last sweep 2024-02-29 13:23");
        assert_eq!(items("Sweep")[0].lines, ["3 stale items"]);
        let passes = items("Intake, plan and integrate passes");
        assert_eq!(passes[0].title, "integrate");
        assert_eq!(passes[0].lines, ["2024-02-29 13:52", "Integrate pass: 0 integrated, 0 handed back, 0 errors."]);
        assert_eq!(passes[1].title, "plan");
        assert_eq!(passes[1].lines[1], "Plan pass: 1 planned, 0 handed back.");
        let mut h = sample::recorded();
        h.webhooks[0].last_delivery = None;
        h.sweep.as_mut().unwrap().last_at = None;
        let vm = HealthVm::from_api(&h);
        assert!(matches!(&panel(&vm, "Webhooks").body, PanelBody::Items(i) if i[0].lines == ["No delivery recorded"]));
        assert!(matches!(&panel(&vm, "Sweep").body, PanelBody::Items(i) if i[0].title == "No sweep time recorded"));
    }

    #[test]
    fn judging_runs_with_no_result_are_listed_apart_and_never_counted_as_failed() {
        let vm = HealthVm::from_api(&sample::recorded());
        assert!(vm.panels.iter().all(|p| p.heading != JUDGING_HEADING), "judging is not one of the panels");
        assert_eq!((vm.judging.heading, vm.judging.note), ("Judging with no result", "These are not counted as failed tests."));
        assert_eq!(vm.judging.runs.len(), 2);
        assert_eq!(vm.judging.runs[0].title, "CLM-904");
        assert_eq!(vm.judging.runs[0].chip, None);
        assert_eq!(vm.judging.runs[0].lines, ["2024-02-29 13:40", "cityloom", "the judge timed out", "try 2 of 3"]);
        let all = format!("{:?}", vm.judging.runs);
        assert!(!all.to_lowercase().contains("fail"), "{all}");
        assert_eq!(HealthVm::from_api(&sample::unrecorded()).judging.empty, "No judging runs without a result.");
    }

    #[test]
    fn nothing_before_the_first_poll_and_a_notice_keeps_the_data() {
        assert_eq!(page(&Feed::default()), HealthPage { notice: None, data: None });
        let mut feed = Feed::<Health>::default();
        feed.apply(Ok(serde_json::to_string(&sample::recorded()).unwrap()), 1_709_214_800);
        feed.apply(Err(crate::ui::shared::api::ApiFailure::Busy), 1_709_214_805);
        let p = page(&feed);
        assert!(p.notice.is_some() && p.data.is_some());
    }

    #[test]
    fn an_aged_feed_shows_the_stale_warning_though_the_server_said_fresh() {
        use crate::ui::shared::banner::AGED_WARNING;
        use crate::ui::shared::feed::POLL_STALE_SECS;
        let mut feed = Feed::default();
        feed.apply(Ok(serde_json::to_string(&sample::recorded()).unwrap()), 1_000);
        assert_eq!(page(&feed).data.unwrap().freshness.warning, None);
        feed.age(1_000 + POLL_STALE_SECS + 1);
        assert_eq!(page(&feed).data.unwrap().freshness.warning, Some(AGED_WARNING));
    }

    #[test]
    fn with_no_repository_catalogued_the_panel_says_so() {
        let mut health = sample::recorded();
        health.repositories.clear();
        assert_eq!(panel(&HealthVm::from_api(&health), "Repositories").body, PanelBody::Empty(NO_REPOSITORIES));
    }

    #[test]
    fn only_a_stale_repository_is_marked() {
        let vm = HealthVm::from_api(&sample::recorded());
        let PanelBody::Items(items) = &panel(&vm, "Repositories").body else { panic!("no items") };
        assert_eq!(items.iter().map(|i| i.chip.as_deref()).collect::<Vec<_>>(), [None, Some("Stale")]);
    }
}
