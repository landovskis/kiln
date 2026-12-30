//! The monthly figures. No I/O: the command reads the tracker and hands over the facts.
//!
//! Definitions (the design's "Measuring"): a request starts when its work item is created and ends at the work item's
//! last move to Done; Cancelled work items are left out; a work item whose history could not be read is left out and
//! counted. A request belongs to the (UTC) month it ended in. Human wait is the time in `Plan Review`, `In Review` and
//! `Handed Back`, and for a feature request in `Needs answers` and `Spec review`; past work has none of these but `In
//! Review`, so its wait is the time in `In Review` plus the time a wait label was on.
//!
//! Change failure is over **deployed batches**, as the PRD defines it, not over requests. A batch is what the merge loop
//! merges together and the deploy loop deploys together; its identity is its merge sha, which every work item of the batch
//! carries in its trusted `merged` record (the newest merge of the work item counts: an earlier merge of a reworked item is
//! another batch's). Per batch the figures read, from its work items' trusted records of that newest merge:
//!
//! - **deployed at**: the earliest trusted `deployed` record of any of its work items;
//! - **failed at**: the earliest trusted `handed back (deploy)` or `deploy-fix` record of any of its work items.
//!
//! A batch belongs to the (UTC) month it was deployed in; one that failed its deploy and was never deployed belongs to the
//! month of its failure. A batch that is merged and not yet deployed, or whose records could not be read, is in no month.
//! The **denominator** of a month is the batches that belong to it (deployed that month, plus failed and never deployed
//! that month). A batch **failed** when it has a failure record, or, if deployed, when a work item of it has a valid bug
//! related to it created from the deploy to 7 days after. A failed batch is counted once, however many of its work items
//! carry the record. The rate is failed over denominator, and there is none (`None`) when the denominator is zero.
//! Work items with no `merged` record (past work) are in no batch.

use kiln_core::history::{Change, HistoryEvent, entered_at, label_time, time_in_states};

const DAY_MS: i64 = 86_400_000;
/// A bug this soon after a request was done counts against it.
const BUG_WINDOW_MS: i64 = 7 * DAY_MS;
/// What a hand-back with no record of its reason is counted under.
pub const NO_REASON: &str = "no reason recorded";

/// What the figures need to be told of the team's names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricsCfg {
    pub done: String,
    pub in_review: String,
    pub plan_review: Option<String>,
    pub handed_back: Option<String>,
    /// The statuses in which a feature request waits for a person: its questions and its specification. Empty without a
    /// feature loop.
    pub feature_waits: Vec<String>,
    /// The labels that say a work item waits for a person.
    pub wait_labels: Vec<String>,
}

/// One move of a work item into `Handed Back`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandBack {
    /// Milliseconds since the Unix epoch.
    pub at: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItemFacts {
    pub identifier: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: i64,
    /// When the tracker says the work item was completed; the last move to Done in the history is preferred.
    pub done_at: Option<i64>,
    pub cancelled: bool,
    /// `None` when the history could not be read.
    pub history: Option<Vec<HistoryEvent>>,
    /// Whether it carries the bug label.
    pub is_bug: bool,
    /// Every work item it is related to, whichever way the relation was made.
    pub related_to: Vec<String>,
    pub hand_backs: Vec<HandBack>,
    /// The batch it was merged in; `None` with no trusted `merged` record, or when its comments were not read.
    pub merge: Option<MergeFacts>,
    /// Whether it carries a trusted `request` record: a feature work item, whose lead time is reported apart.
    pub is_feature: bool,
    /// Milliseconds since the Unix epoch of its trusted `request` record, the start of a feature's lead time; `None` makes
    /// the creation stand in for it.
    pub requested_at: Option<i64>,
    /// `Some` for an exploratory run's work item, read from its trusted records: not a request, and left out of every per-request figure.
    pub run: Option<RunFacts>,
    /// Whether its history shows a move out of `Bug review` (what a person does to a bug that is real).
    pub left_bug_review: bool,
}

/// What an exploratory run's trusted records say of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFacts {
    /// Milliseconds since the Unix epoch of its `run finished` record; `None` while it is open.
    pub finished_at: Option<i64>,
    /// What its explore record holds.
    pub candidates: u32,
    /// What its replay record shows twice.
    pub reproduced: u32,
    /// The bug records it posted: what it filed.
    pub filed: u32,
}

/// What a work item's trusted records of its newest merge say of the batch it was merged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFacts {
    /// The merge sha: the batch's identity.
    pub sha: String,
    /// Milliseconds since the Unix epoch of its trusted `deployed` record.
    pub deployed_at: Option<i64>,
    /// Of its earliest trusted `handed back (deploy)` or `deploy-fix` record.
    pub failed_at: Option<i64>,
}

/// One month's figures: the row the workbench's overview shows.
pub use kiln_api::MetricsRow as MonthFigures;

/// `2026-12` for milliseconds since the Unix epoch.
pub fn month_of(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(|| "1970-01".to_string(), |t| t.format("%Y-%m").to_string())
}

/// How near a move into `Handed Back` and a `handed back` record are when the record is that move's own, in milliseconds.
const SAME_HAND_BACK_MS: i64 = 600_000;

/// Every hand-back of a work item: each trusted `handed back` record is one, with its reason; a move into `Handed Back`
/// that no record lies near is one too, with no reason. A move and a record within [`SAME_HAND_BACK_MS`] are the same
/// hand-back, and a record serves one move. The deploy loop and past work hand back with a record and a label and no
/// move, so the records are what is counted.
pub fn hand_backs_of(history: &[HistoryEvent], handed_back: Option<&str>, records: &[(i64, String)]) -> Vec<HandBack> {
    let mut moves: Vec<i64> =
        history.iter().filter(|e| matches!(&e.change, Change::State { to, .. } if Some(to.as_str()) == handed_back)).map(|e| e.at).collect();
    let mut sorted: Vec<&(i64, String)> = records.iter().collect();
    sorted.sort_by_key(|r| r.0);
    let mut out = Vec::new();
    for (at, reason) in sorted {
        let nearest = moves.iter().enumerate().min_by_key(|(_, m)| (**m - *at).abs()).filter(|(_, m)| (**m - *at).abs() <= SAME_HAND_BACK_MS).map(|(i, _)| i);
        if let Some(i) = nearest {
            moves.remove(i);
        }
        out.push(HandBack { at: *at, reason: reason.clone() });
    }
    out.extend(moves.into_iter().map(|at| HandBack { at, reason: NO_REASON.to_string() }));
    out.sort_by_key(|h| h.at);
    out
}

/// When the work item ended: its last move to Done when the history says so, else the tracker's completion time.
fn ended_at(item: &WorkItemFacts, cfg: &MetricsCfg) -> Option<i64> {
    let from_history = item.history.as_deref().and_then(|h| entered_at(h, &cfg.done));
    item.done_at.and(from_history.or(item.done_at))
}

/// Milliseconds the work item waited for a person before it ended, and whether the built line's states measured it (else
/// past work's `In Review` and wait labels did).
fn human_wait(history: &[HistoryEvent], cfg: &MetricsCfg, until: i64) -> (i64, bool) {
    let visits = |state: &Option<String>| state.as_deref().is_some_and(|s| history.iter().any(|e| matches!(&e.change, Change::State { to, .. } if to == s)));
    let feature = cfg.feature_waits.iter().any(|s| visits(&Some(s.clone())));
    if feature || visits(&cfg.plan_review) || visits(&cfg.handed_back) {
        let own = [cfg.plan_review.as_deref(), Some(cfg.in_review.as_str()), cfg.handed_back.as_deref()];
        let states: Vec<&str> = own.into_iter().flatten().chain(cfg.feature_waits.iter().map(String::as_str)).collect();
        (time_in_states(history, &states, until), true)
    } else {
        let labels: Vec<&str> = cfg.wait_labels.iter().map(String::as_str).collect();
        (time_in_states(history, &[cfg.in_review.as_str()], until) + label_time(history, &labels, until), false)
    }
}

/// A batch as its work items say it.
struct Batch<'a> {
    items: Vec<&'a WorkItemFacts>,
    deployed_at: Option<i64>,
    failed_at: Option<i64>,
}

fn earliest(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The batches, by merge sha.
fn batches_of(items: &[WorkItemFacts]) -> Vec<Batch<'_>> {
    let mut by_sha: std::collections::BTreeMap<&str, Batch> = std::collections::BTreeMap::new();
    for item in items {
        let Some(merge) = &item.merge else { continue };
        let batch = by_sha.entry(merge.sha.as_str()).or_insert(Batch { items: Vec::new(), deployed_at: None, failed_at: None });
        batch.items.push(item);
        batch.deployed_at = earliest(batch.deployed_at, merge.deployed_at);
        batch.failed_at = earliest(batch.failed_at, merge.failed_at);
    }
    by_sha.into_values().collect()
}

/// Whether a deployed batch has a valid bug: a work item of the batch has a bug related to it, created from the deploy to 7
/// days after.
fn has_valid_bug(batch: &Batch, deployed: i64, items: &[WorkItemFacts]) -> bool {
    batch.items.iter().any(|item| {
        let related = |other: &WorkItemFacts| other.related_to.contains(&item.identifier) || item.related_to.contains(&other.identifier);
        items.iter().any(|o| o.is_bug && !o.cancelled && related(o) && o.created_at >= deployed && o.created_at <= deployed + BUG_WINDOW_MS)
    })
}

fn median(sorted: &[i64]) -> i64 {
    match sorted.len() {
        0 => 0,
        n if n % 2 == 1 => sorted[n / 2],
        n => (sorted[n / 2 - 1] + sorted[n / 2]) / 2,
    }
}

/// Nearest rank.
fn p90(sorted: &[i64]) -> i64 {
    let n = sorted.len();
    if n == 0 { 0 } else { sorted[(n * 9).div_ceil(10) - 1] }
}

#[derive(Default)]
struct Month {
    leads_ms: Vec<i64>,
    feature_leads_ms: Vec<i64>,
    wait_ms: i64,
    batches: u32,
    failed_batches: u32,
    hand_backs: Vec<String>,
    left_out: u32,
    built_line: u32,
    past_work: u32,
    explore: kiln_api::ExploreFigures,
}

/// Whether the bug was made by a run: it is related to a run's work item, whichever way the relation was made.
fn of_a_run(bug: &WorkItemFacts, items: &[WorkItemFacts]) -> bool {
    bug.is_bug
        && bug.run.is_none()
        && items.iter().any(|r| r.run.is_some() && (bug.related_to.contains(&r.identifier) || r.related_to.contains(&bug.identifier)))
}

/// The figures of every month that has a request, a feature, a batch, a left-out work item or a hand-back, oldest month first.
pub fn months(items: &[WorkItemFacts], cfg: &MetricsCfg) -> Vec<MonthFigures> {
    let mut by_month: std::collections::BTreeMap<String, Month> = std::collections::BTreeMap::new();
    // A run's work item is made in the done state to keep a record: it is no request, whatever its dates say.
    for item in items.iter().filter(|i| !i.cancelled && i.run.is_none()) {
        for hb in &item.hand_backs {
            by_month.entry(month_of(hb.at)).or_default().hand_backs.push(hb.reason.clone());
        }
        let Some(done) = ended_at(item, cfg) else { continue };
        let month = by_month.entry(month_of(done)).or_default();
        if item.is_feature {
            month.feature_leads_ms.push((done - item.requested_at.unwrap_or(item.created_at)).max(0));
            continue;
        }
        let Some(history) = &item.history else {
            month.left_out += 1;
            continue;
        };
        let lead = (done - item.created_at).max(0);
        month.leads_ms.push(lead);
        let (wait, built_line) = human_wait(history, cfg, done);
        month.wait_ms += wait.clamp(0, lead);
        month.built_line += u32::from(built_line);
        month.past_work += u32::from(!built_line);
    }
    for run in items.iter().filter_map(|i| i.run.as_ref()) {
        let Some(at) = run.finished_at else { continue };
        let explore = &mut by_month.entry(month_of(at)).or_default().explore;
        explore.runs += 1;
        explore.candidates += run.candidates;
        explore.reproduced += run.reproduced;
        explore.filed += run.filed;
    }
    for bug in items.iter().filter(|b| of_a_run(b, items)) {
        let explore = &mut by_month.entry(month_of(bug.created_at)).or_default().explore;
        if bug.cancelled {
            explore.rejected += 1;
        } else if bug.left_bug_review {
            explore.valid += 1;
        }
    }
    for batch in batches_of(items) {
        let Some(at) = batch.deployed_at.or(batch.failed_at) else { continue };
        let month = by_month.entry(month_of(at)).or_default();
        month.batches += 1;
        month.failed_batches += u32::from(batch.failed_at.is_some() || batch.deployed_at.is_some_and(|d| has_valid_bug(&batch, d, items)));
    }
    by_month
        .into_iter()
        .map(|(month, m)| {
            let requests = m.leads_ms.len() as u32;
            let mut leads: Vec<i64> = m.leads_ms.iter().map(|ms| ms / 1000).collect();
            leads.sort_unstable();
            let mut feature_leads: Vec<i64> = m.feature_leads_ms.iter().map(|ms| ms / 1000).collect();
            feature_leads.sort_unstable();
            let lead_total: i64 = m.leads_ms.iter().sum();
            let mut reasons: Vec<(String, u32)> = Vec::new();
            for r in &m.hand_backs {
                match reasons.iter_mut().find(|(text, _)| text == r) {
                    Some((_, n)) => *n += 1,
                    None => reasons.push((r.clone(), 1)),
                }
            }
            reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            MonthFigures {
                month,
                requests,
                lead_median_s: median(&leads),
                lead_p90_s: p90(&leads),
                features: feature_leads.len() as u32,
                feature_lead_median_s: median(&feature_leads),
                human_wait_share: if lead_total > 0 { m.wait_ms as f64 / lead_total as f64 } else { 0.0 },
                batches: m.batches,
                failed_batches: m.failed_batches,
                change_failure_rate: (m.batches > 0).then(|| f64::from(m.failed_batches) / f64::from(m.batches)),
                hand_backs: m.hand_backs.len() as u32,
                hand_back_reasons: reasons,
                left_out: m.left_out,
                built_line: m.built_line,
                past_work: m.past_work,
                explore: m.explore,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::history::{Actor, ActorKind};

    const H: i64 = 3_600_000;
    /// 2026-12-01T00:00:00Z
    const DEC: i64 = 1_796_083_200_000;

    fn cfg() -> MetricsCfg {
        MetricsCfg {
            done: "Done".into(),
            in_review: "In Review".into(),
            plan_review: Some("Plan Review".into()),
            handed_back: Some("Handed Back".into()),
            feature_waits: vec!["Needs answers".into(), "Spec review".into()],
            wait_labels: vec!["needs-review".into()],
        }
    }

    fn ev(at: i64, change: Change) -> HistoryEvent {
        HistoryEvent { at, actor: Actor { id: "u".into(), kind: ActorKind::Person }, change }
    }

    fn mv(at: i64, from: Option<&str>, to: &str) -> HistoryEvent {
        ev(at, Change::State { from: from.map(str::to_string), to: to.into() })
    }

    fn item(id: &str, created: i64, done: Option<i64>, history: Vec<HistoryEvent>) -> WorkItemFacts {
        WorkItemFacts {
            identifier: id.into(),
            created_at: created,
            done_at: done,
            cancelled: false,
            history: Some(history),
            is_bug: false,
            related_to: vec![],
            hand_backs: vec![],
            merge: None,
            is_feature: false,
            requested_at: None,
            run: None,
            left_bug_review: false,
        }
    }

    /// An exploratory run's work item, made in the done state at `DEC`, finished `hours` later.
    fn run_item(id: &str, hours: i64, candidates: u32, reproduced: u32, filed: u32) -> WorkItemFacts {
        let mut r = item(id, DEC, Some(DEC), vec![]);
        r.history = None;
        r.run = Some(RunFacts { finished_at: Some(DEC + hours * H), candidates, reproduced, filed });
        r
    }

    /// A request created at `DEC`, done `hours` later.
    fn done_in(id: &str, hours: i64) -> WorkItemFacts {
        item(id, DEC, Some(DEC + hours * H), vec![mv(DEC, None, "Todo"), mv(DEC + hours * H, Some("Todo"), "Done")])
    }

    fn one(items: &[WorkItemFacts]) -> MonthFigures {
        let got = months(items, &cfg());
        assert_eq!(got.len(), 1, "{got:?}");
        got.into_iter().next().unwrap()
    }

    #[test]
    fn lead_time_runs_from_creation_to_the_last_done() {
        let m = one(&[done_in("A-1", 10)]);
        assert_eq!((m.month.as_str(), m.requests, m.lead_median_s, m.lead_p90_s), ("2026-12", 1, 10 * 3600, 10 * 3600));
    }

    /// A feature work item: created at `DEC`, its `request` record `request_h` hours later, done `hours` after the creation.
    fn feature(id: &str, request_h: i64, hours: i64) -> WorkItemFacts {
        WorkItemFacts { is_feature: true, requested_at: Some(DEC + request_h * H), ..done_in(id, hours) }
    }

    #[test]
    fn feature_items_are_left_out_of_the_per_request_figures() {
        let m = one(&[done_in("A-1", 10), feature("F-1", 0, 100)]);
        assert_eq!((m.requests, m.lead_median_s, m.lead_p90_s, m.left_out, m.built_line, m.past_work), (1, 10 * 3600, 10 * 3600, 0, 0, 1));
        assert_eq!(m.human_wait_share, 0.0);
    }

    #[test]
    fn a_features_lead_time_runs_from_the_request_to_its_done() {
        let m = one(&[feature("F-1", 2, 10), feature("F-2", 0, 20), feature("F-3", 1, 31)]);
        assert_eq!((m.requests, m.features, m.feature_lead_median_s), (0, 3, 20 * 3600));
        // With no `request` time known, the creation stands in for it.
        let m = one(&[WorkItemFacts { requested_at: None, ..feature("F-1", 0, 6) }]);
        assert_eq!((m.features, m.feature_lead_median_s), (1, 6 * 3600));
    }

    #[test]
    fn a_cancelled_feature_is_left_out() {
        let m = one(&[feature("F-1", 0, 10), WorkItemFacts { cancelled: true, ..feature("F-2", 0, 50) }]);
        assert_eq!((m.features, m.feature_lead_median_s, m.left_out), (1, 10 * 3600, 0));
    }

    #[test]
    fn a_feature_not_done_has_no_lead_time() {
        let mut f = feature("F-1", 0, 10);
        f.done_at = None;
        assert!(months(&[f], &cfg()).is_empty());
    }

    #[test]
    fn a_cancelled_item_is_left_out() {
        let mut gone = done_in("A-2", 5);
        gone.cancelled = true;
        let m = one(&[done_in("A-1", 10), gone]);
        assert_eq!((m.requests, m.left_out), (1, 0));
    }

    #[test]
    fn a_reopened_item_counts_to_its_last_done() {
        let history = vec![
            mv(DEC, None, "Todo"),
            mv(DEC + H, Some("Todo"), "Done"),
            mv(DEC + 2 * H, Some("Done"), "In Progress"),
            mv(DEC + 5 * H, Some("In Progress"), "Done"),
        ];
        let m = one(&[item("A-1", DEC, Some(DEC + 5 * H), history)]);
        assert_eq!(m.lead_median_s, 5 * 3600);
    }

    #[test]
    fn an_item_that_is_not_done_is_no_request() {
        assert!(months(&[item("A-1", DEC, None, vec![mv(DEC, None, "Todo")])], &cfg()).is_empty());
    }

    #[test]
    fn human_wait_is_time_in_plan_review_in_review_and_handed_back() {
        let history = vec![
            mv(DEC, None, "Todo"),
            mv(DEC + H, Some("Todo"), "Plan Review"),
            mv(DEC + 2 * H, Some("Plan Review"), "In Progress"),
            mv(DEC + 4 * H, Some("In Progress"), "Handed Back"),
            mv(DEC + 5 * H, Some("Handed Back"), "In Progress"),
            mv(DEC + 8 * H, Some("In Progress"), "In Review"),
            mv(DEC + 10 * H, Some("In Review"), "Done"),
        ];
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)]);
        assert!((m.human_wait_share - 0.4).abs() < 1e-9, "{}", m.human_wait_share);
    }

    #[test]
    fn a_feature_requests_human_wait_is_its_time_in_needs_answers_and_spec_review() {
        for state in ["Needs answers", "Spec review"] {
            let history = vec![
                mv(DEC, None, "Ideating"),
                mv(DEC + H, Some("Ideating"), state),
                // Handed back's label is on all the while: it is the past's measure, and is not added.
                ev(DEC + H, Change::LabelAdded("needs-review".into())),
                mv(DEC + 4 * H, Some(state), "Ideating"),
                mv(DEC + 10 * H, Some("Ideating"), "Done"),
            ];
            let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)]);
            assert!((m.human_wait_share - 0.3).abs() < 1e-9, "{state}: {}", m.human_wait_share);
        }
    }

    #[test]
    fn past_work_uses_in_review_and_label_time() {
        let history = vec![
            mv(DEC, None, "Todo"),
            mv(DEC + 2 * H, Some("Todo"), "In Review"),
            mv(DEC + 4 * H, Some("In Review"), "In Progress"),
            ev(DEC + 5 * H, Change::LabelAdded("needs-review".into())),
            ev(DEC + 7 * H, Change::LabelRemoved("needs-review".into())),
            mv(DEC + 10 * H, Some("In Progress"), "Done"),
        ];
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)]);
        assert!((m.human_wait_share - 0.4).abs() < 1e-9, "{}", m.human_wait_share);
    }

    #[test]
    fn an_item_with_no_history_is_left_out_and_counted() {
        let mut blind = done_in("A-2", 5);
        blind.history = None;
        let m = one(&[done_in("A-1", 10), blind]);
        assert_eq!((m.requests, m.left_out, m.lead_median_s), (1, 1, 10 * 3600));
    }

    #[test]
    fn a_run_item_is_not_a_request_in_lead_time_cost_or_the_workbench_lists() {
        let m = one(&[done_in("A-1", 10), run_item("R-1", 1, 3, 2, 1)]);
        assert_eq!((m.requests, m.lead_median_s, m.left_out, m.past_work + m.built_line), (1, 10 * 3600, 0, 1), "{m:?}");
        // A month with only runs has runs and no requests, and no lead time.
        let only = one(&[run_item("R-1", 1, 3, 2, 1)]);
        assert_eq!((only.requests, only.lead_median_s, only.human_wait_share), (0, 0, 0.0));
        assert_eq!(only.explore.runs, 1);
    }

    #[test]
    fn the_runs_counts_are_summed_in_the_month_each_finished() {
        let mut open = run_item("R-4", 1, 9, 9, 9);
        open.run.as_mut().unwrap().finished_at = None;
        let may = RunFacts { finished_at: Some(DEC - 40 * 24 * H), candidates: 1, reproduced: 0, filed: 0 };
        let mut earlier = run_item("R-5", 1, 0, 0, 0);
        earlier.run = Some(may);
        let got = months(&[run_item("R-1", 1, 3, 2, 1), run_item("R-2", 5, 4, 1, 1), run_item("R-3", 24 * 31, 7, 7, 5), open, earlier], &cfg());
        let by: Vec<_> = got.iter().map(|m| (m.month.as_str(), m.explore.runs, m.explore.candidates, m.explore.reproduced, m.explore.filed)).collect();
        assert_eq!(by, [("2026-10", 1, 1, 0, 0), ("2026-12", 2, 7, 3, 2), ("2027-01", 1, 7, 7, 5)]);
    }

    #[test]
    fn valid_and_rejected_are_read_from_the_bug_items_final_states() {
        let mut valid = bug("B-1", "R-1", DEC + H);
        valid.left_bug_review = true;
        let mut rejected = bug("B-2", "R-1", DEC + 2 * H);
        rejected.cancelled = true;
        let waiting = bug("B-3", "R-1", DEC + 3 * H);
        // A bug of the ordinary kind (the label, no run) is none of the runs'.
        let mut ordinary = bug("B-4", "A-1", DEC + 4 * H);
        ordinary.left_bug_review = true;
        let mut last_month = bug("B-5", "R-0", DEC - 40 * 24 * H);
        last_month.left_bug_review = true;
        let got = months(
            &[run_item("R-1", 1, 3, 3, 3), run_item("R-0", -40 * 24, 1, 1, 1), valid, rejected, waiting, ordinary, last_month, done_in("A-1", 2)],
            &cfg(),
        );
        let dec = got.iter().find(|m| m.month == "2026-12").unwrap();
        assert_eq!((dec.explore.valid, dec.explore.rejected, dec.explore.filed), (1, 1, 3), "{dec:?}");
        let oct = got.iter().find(|m| m.month == "2026-10").unwrap();
        assert_eq!((oct.explore.valid, oct.explore.rejected), (1, 0), "a bug counts in the month it was filed");
    }

    #[test]
    fn a_bug_is_the_runs_whichever_item_holds_the_relation() {
        let mut run = run_item("R-1", 1, 1, 1, 1);
        run.related_to = vec!["B-1".into()];
        let mut b = bug("B-1", "A-9", DEC + H);
        b.related_to.clear();
        b.left_bug_review = true;
        let m = one(&[run, b]);
        assert_eq!((m.explore.valid, m.explore.rejected), (1, 0));
    }

    #[test]
    fn a_month_with_no_run_has_no_explore_figures() {
        assert!(one(&[done_in("A-1", 10)]).explore.is_empty());
    }

    fn bug(id: &str, of: &str, created: i64) -> WorkItemFacts {
        let mut b = item(id, created, None, vec![]);
        b.is_bug = true;
        b.related_to = vec![of.into()];
        b
    }

    const SHA_1: &str = "1111111111111111111111111111111111111111";
    const SHA_2: &str = "2222222222222222222222222222222222222222";

    /// A request merged in batch `sha`, deployed at `deployed` and failed at `failed`.
    fn merged(mut item: WorkItemFacts, sha: &str, deployed: Option<i64>, failed: Option<i64>) -> WorkItemFacts {
        item.merge = Some(MergeFacts { sha: sha.into(), deployed_at: deployed, failed_at: failed });
        item
    }

    fn rate(m: &MonthFigures) -> (u32, u32, Option<f64>) {
        (m.batches, m.failed_batches, m.change_failure_rate)
    }

    #[test]
    fn a_batch_of_several_items_is_counted_once() {
        let at = Some(DEC + 11 * H);
        let items = [
            merged(done_in("A-1", 10), SHA_1, at, None),
            merged(done_in("A-2", 10), SHA_1, Some(DEC + 12 * H), None),
            merged(done_in("A-3", 10), SHA_1, at, None),
            merged(done_in("A-4", 10), SHA_2, at, None),
        ];
        let m = one(&items);
        assert_eq!((m.requests, rate(&m)), (4, (2, 0, Some(0.0))));
    }

    #[test]
    fn a_failed_batch_is_counted_once_however_many_items_carry_the_record() {
        let items = [
            merged(done_in("A-1", 10), SHA_1, Some(DEC + 11 * H), Some(DEC + 9 * H)),
            merged(done_in("A-2", 10), SHA_1, Some(DEC + 11 * H), Some(DEC + 9 * H)),
            merged(done_in("A-3", 10), SHA_1, Some(DEC + 11 * H), None),
            merged(done_in("A-4", 10), SHA_2, Some(DEC + 11 * H), None),
        ];
        assert_eq!(rate(&one(&items)), (2, 1, Some(0.5)));
    }

    #[test]
    fn one_item_failing_fails_its_whole_batch() {
        let items = [merged(done_in("A-1", 10), SHA_1, Some(DEC + 11 * H), None), merged(done_in("A-2", 10), SHA_1, Some(DEC + 11 * H), Some(DEC + 9 * H))];
        assert_eq!(rate(&one(&items)), (1, 1, Some(1.0)));
    }

    #[test]
    fn a_batch_that_failed_and_was_never_deployed_is_in_the_denominator_in_the_month_it_failed() {
        // Not Done: the deploy failed and nobody has finished it.
        let stuck = merged(item("A-1", DEC, None, vec![mv(DEC, None, "Todo")]), SHA_1, None, Some(DEC + 9 * H));
        let ok = merged(done_in("A-2", 10), SHA_2, Some(DEC + 11 * H), None);
        let m = one(&[stuck, ok]);
        assert_eq!((m.requests, rate(&m)), (1, (2, 1, Some(0.5))));
    }

    #[test]
    fn a_fix_batch_is_a_batch_of_its_own() {
        // The fix item is merged and deployed in its own batch; the batch it fixes failed.
        let items = [merged(done_in("A-1", 10), SHA_1, Some(DEC + 11 * H), Some(DEC + 9 * H)), merged(done_in("FIX-1", 20), SHA_2, Some(DEC + 21 * H), None)];
        assert_eq!(rate(&one(&items)), (2, 1, Some(0.5)));
    }

    #[test]
    fn a_batch_belongs_to_the_month_it_was_deployed_in() {
        let jan = DEC + 40 * DAY_MS;
        let a = merged(done_in("A-1", 10), SHA_1, Some(DEC + 11 * H), Some(DEC + 9 * H));
        // Merged (and built) in December, deployed in January.
        let b = merged(item("A-2", DEC, Some(jan + H), vec![mv(DEC, None, "Todo"), mv(jan + H, Some("Todo"), "Done")]), SHA_2, Some(jan), None);
        let got = months(&[a, b], &cfg());
        assert_eq!(got.iter().map(|m| (m.month.as_str(), rate(m))).collect::<Vec<_>>(), [("2026-12", (1, 1, Some(1.0))), ("2027-01", (1, 0, Some(0.0)))]);
    }

    #[test]
    fn a_deployed_batch_whose_failure_was_in_the_month_before_is_counted_where_it_was_deployed() {
        // The deploy failed at the end of November and the batch was deployed in December.
        let a = merged(done_in("A-1", 10), SHA_1, Some(DEC + 11 * H), Some(DEC - H));
        let m = one(&[a]);
        assert_eq!((m.month.as_str(), rate(&m)), ("2026-12", (1, 1, Some(1.0))));
    }

    #[test]
    fn work_items_with_no_merge_record_are_in_no_batch_and_there_is_no_rate_without_batches() {
        let m = one(&[done_in("A-1", 10), done_in("A-2", 10)]);
        assert_eq!((m.requests, rate(&m)), (2, (0, 0, None)));
    }

    #[test]
    fn a_batch_merged_and_not_yet_deployed_or_failed_is_in_no_month() {
        let waiting = merged(done_in("A-1", 10), SHA_1, None, None);
        assert_eq!(rate(&one(&[waiting, done_in("A-2", 10)])), (0, 0, None));
    }

    #[test]
    fn a_valid_bug_within_seven_days_of_the_deploy_fails_the_batch() {
        let deployed = DEC + 11 * H;
        let items = [
            merged(done_in("A-1", 10), SHA_1, Some(deployed), None),
            merged(done_in("A-2", 10), SHA_1, Some(deployed), None),
            merged(done_in("A-3", 10), SHA_2, Some(deployed), None),
            bug("BUG-1", "A-2", deployed + 6 * DAY_MS),
        ];
        assert_eq!(rate(&one(&items)), (2, 1, Some(0.5)));
    }

    #[test]
    fn a_bug_edge_is_inclusive_at_the_deploy_and_at_seven_days() {
        let deployed = DEC + 11 * H;
        for at in [deployed, deployed + 7 * DAY_MS] {
            let items = [merged(done_in("A-1", 10), SHA_1, Some(deployed), None), bug("BUG-1", "A-1", at)];
            assert_eq!(rate(&one(&items)), (1, 1, Some(1.0)), "{at}");
        }
    }

    #[test]
    fn a_bug_after_seven_days_does_not_count() {
        let deployed = DEC + 11 * H;
        let items = [merged(done_in("A-1", 10), SHA_1, Some(deployed), None), bug("BUG-1", "A-1", deployed + 7 * DAY_MS + 1)];
        assert_eq!(rate(&one(&items)), (1, 0, Some(0.0)));
    }

    #[test]
    fn a_bug_found_before_the_deploy_does_not_count() {
        let deployed = DEC + 11 * H;
        let items = [merged(done_in("A-1", 10), SHA_1, Some(deployed), None), bug("BUG-1", "A-1", deployed - 1)];
        assert_eq!(rate(&one(&items)), (1, 0, Some(0.0)));
    }

    #[test]
    fn a_cancelled_bug_does_not_count() {
        let deployed = DEC + 11 * H;
        let mut b = bug("BUG-1", "A-1", deployed + H);
        b.cancelled = true;
        assert_eq!(rate(&one(&[merged(done_in("A-1", 10), SHA_1, Some(deployed), None), b])), (1, 0, Some(0.0)));
    }

    #[test]
    fn a_work_item_that_is_not_a_bug_does_not_fail_a_batch() {
        let deployed = DEC + 11 * H;
        let mut other = bug("X-1", "A-1", deployed + H);
        other.is_bug = false;
        assert_eq!(rate(&one(&[merged(done_in("A-1", 10), SHA_1, Some(deployed), None), other])), (1, 0, Some(0.0)));
    }

    #[test]
    fn a_bug_related_the_other_way_counts() {
        let deployed = DEC + 11 * H;
        let mut a = merged(done_in("A-1", 10), SHA_1, Some(deployed), None);
        a.related_to = vec!["BUG-1".into()];
        let mut b = bug("BUG-1", "X-9", deployed + H);
        b.related_to.clear();
        assert_eq!(rate(&one(&[a, b])), (1, 1, Some(1.0)));
    }

    #[test]
    fn a_bug_of_another_batchs_item_does_not_fail_this_one() {
        let deployed = DEC + 11 * H;
        let items = [
            merged(done_in("A-1", 10), SHA_1, Some(deployed), None),
            merged(done_in("A-2", 10), SHA_2, Some(deployed), None),
            bug("BUG-1", "A-2", deployed + H),
        ];
        assert_eq!(rate(&one(&items)), (2, 1, Some(0.5)));
    }

    #[test]
    fn the_median_and_p90_of_a_month() {
        let items: Vec<_> = (1..=10).map(|n| done_in(&format!("A-{n}"), n)).collect();
        let m = one(&items);
        assert_eq!((m.lead_median_s, m.lead_p90_s), ((5 * 3600 + 6 * 3600) / 2, 9 * 3600));
        let m = one(&[done_in("A-1", 1), done_in("A-2", 2), done_in("A-3", 30)]);
        assert_eq!((m.lead_median_s, m.lead_p90_s), (2 * 3600, 30 * 3600));
    }

    #[test]
    fn requests_fall_in_the_month_they_ended() {
        let jan = DEC + 40 * DAY_MS;
        let late = item("A-2", DEC, Some(jan), vec![mv(DEC, None, "Todo"), mv(jan, Some("Todo"), "Done")]);
        let got = months(&[done_in("A-1", 10), late], &cfg());
        assert_eq!(got.iter().map(|m| (m.month.as_str(), m.requests)).collect::<Vec<_>>(), [("2026-12", 1), ("2027-01", 1)]);
    }

    #[test]
    fn hand_backs_are_counted_by_reason_in_the_month_they_happened() {
        let mut a = done_in("A-1", 10);
        a.hand_backs = vec![
            HandBack { at: DEC + H, reason: "tests fail".into() },
            HandBack { at: DEC + 2 * H, reason: "no person configured".into() },
            HandBack { at: DEC + 3 * H, reason: "tests fail".into() },
        ];
        let m = one(&[a]);
        assert_eq!(m.hand_backs, 3);
        assert_eq!(m.hand_back_reasons, [("tests fail".to_string(), 2), ("no person configured".to_string(), 1)]);
    }

    fn reasons(h: &[HandBack]) -> Vec<(i64, &str)> {
        h.iter().map(|h| (h.at, h.reason.as_str())).collect()
    }

    #[test]
    fn a_record_is_a_hand_back_with_its_reason_and_needs_no_move() {
        let records = [(5_000_000, "second".to_string()), (1_000_000, "first".to_string())];
        assert_eq!(reasons(&hand_backs_of(&[], Some("Handed Back"), &records)), [(1_000_000, "first"), (5_000_000, "second")]);
        assert_eq!(reasons(&hand_backs_of(&[], None, &records)).len(), 2);
    }

    #[test]
    fn a_move_into_handed_back_and_its_record_are_one_hand_back() {
        let history = [mv(1_000_000, Some("Todo"), "Handed Back")];
        let got = hand_backs_of(&history, Some("Handed Back"), &[(1_300_000, "why".to_string())]);
        assert_eq!(reasons(&got), [(1_300_000, "why")]);
        // The record before the move serves it just the same.
        let got = hand_backs_of(&history, Some("Handed Back"), &[(700_000, "why".to_string())]);
        assert_eq!(reasons(&got), [(700_000, "why")]);
    }

    #[test]
    fn a_move_with_no_record_near_it_is_a_hand_back_with_no_reason_and_a_far_record_stays_its_own() {
        let history = [mv(1_000_000, Some("Todo"), "Handed Back")];
        let got = hand_backs_of(&history, Some("Handed Back"), &[(1_000_000 + SAME_HAND_BACK_MS + 1, "deploy".to_string())]);
        assert_eq!(reasons(&got), [(1_000_000, NO_REASON), (1_000_000 + SAME_HAND_BACK_MS + 1, "deploy")]);
        // Exactly the window apart is still one.
        let got = hand_backs_of(&history, Some("Handed Back"), &[(1_000_000 + SAME_HAND_BACK_MS, "same".to_string())]);
        assert_eq!(reasons(&got), [(1_000_000 + SAME_HAND_BACK_MS, "same")]);
    }

    #[test]
    fn a_record_serves_one_move_and_the_nearer_move_gets_it() {
        let history = [mv(1_000_000, Some("Todo"), "Handed Back"), mv(1_100_000, Some("Todo"), "Handed Back")];
        let got = hand_backs_of(&history, Some("Handed Back"), &[(1_090_000, "one".to_string())]);
        assert_eq!(reasons(&got), [(1_000_000, NO_REASON), (1_090_000, "one")]);
    }

    #[test]
    fn a_move_to_another_state_is_no_hand_back() {
        let history = [mv(1_000_000, Some("Todo"), "In Review")];
        assert!(hand_backs_of(&history, Some("Handed Back"), &[]).is_empty());
    }

    #[test]
    fn the_work_kinds_are_counted_by_the_rule_that_measured_each_request() {
        let built = vec![mv(DEC, None, "Todo"), mv(DEC + H, Some("Todo"), "Plan Review"), mv(DEC + 2 * H, Some("Plan Review"), "Done")];
        let past = vec![mv(DEC, None, "Todo"), mv(DEC + 2 * H, Some("Todo"), "Done")];
        let m =
            one(&[item("A-1", DEC, Some(DEC + 2 * H), built), item("A-2", DEC, Some(DEC + 2 * H), past.clone()), item("A-3", DEC, Some(DEC + 2 * H), past)]);
        assert_eq!((m.built_line, m.past_work, m.requests), (1, 2, 3));
    }

    #[test]
    fn a_hand_back_alone_makes_it_work_of_the_built_line() {
        let history = vec![
            mv(DEC, None, "Todo"),
            mv(DEC + 2 * H, Some("Todo"), "Handed Back"),
            mv(DEC + 4 * H, Some("Handed Back"), "Todo"),
            mv(DEC + 10 * H, Some("Todo"), "Done"),
        ];
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)]);
        assert!((m.human_wait_share - 0.2).abs() < 1e-9, "{}", m.human_wait_share);
    }

    #[test]
    fn a_request_done_the_moment_it_was_made_has_no_share_rather_than_nan() {
        let m = one(&[item("A-1", DEC, Some(DEC), vec![mv(DEC, None, "Todo"), mv(DEC, Some("Todo"), "Done")])]);
        assert_eq!((m.requests, m.human_wait_share, m.change_failure_rate), (1, 0.0, None));
    }

    #[test]
    fn a_month_with_only_a_hand_back_has_no_requests_and_no_rates_to_speak_of() {
        let mut a = item("A-1", DEC, None, vec![]);
        a.hand_backs = vec![HandBack { at: DEC, reason: "r".into() }];
        let m = one(&[a]);
        assert_eq!((m.requests, m.hand_backs, m.human_wait_share, m.change_failure_rate, m.lead_median_s, m.lead_p90_s), (0, 1, 0.0, None, 0, 0));
    }

    #[test]
    fn the_month_is_utc() {
        assert_eq!(month_of(DEC), "2026-12");
        assert_eq!(month_of(DEC - 1), "2026-11");
    }
}
