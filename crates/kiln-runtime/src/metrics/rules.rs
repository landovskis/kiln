//! The monthly figures. No I/O: the command reads the tracker and hands over the facts.
//!
//! Definitions (the design's "Measuring"): a request starts when its work item is created and ends at the work item's
//! last move to Done; Cancelled work items are left out; a work item whose history could not be read is left out and
//! counted. A request belongs to the (UTC) month it ended in. Human wait is the time in `Plan Review`, `In Review` and
//! `Handed Back`; past work has no `Plan Review` or `Handed Back`, so its wait is the time in `In Review` plus the time a
//! wait label was on. A request failed when it is in a batch that failed its deploy, is related to the fix filed for such
//! a batch, or has a valid bug related to it that was created within 7 days after it was done.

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
}

/// A batch whose deploy failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFacts {
    /// The work items of the batch.
    pub items: Vec<String>,
    /// The fix work item filed for it, once there is one.
    pub fix: Option<String>,
}

/// One month's figures: the row the workbench's overview shows.
pub use kiln_api::MetricsRow as MonthFigures;

/// `2026-12` for milliseconds since the Unix epoch.
pub fn month_of(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(|| "1970-01".to_string(), |t| t.format("%Y-%m").to_string())
}

/// The moves into `Handed Back` of a history, each with the reason of the record nearest to it in time (each record
/// serves one move); a move with no record left has [`NO_REASON`].
pub fn pair_hand_backs(history: &[HistoryEvent], handed_back: &str, records: &[(i64, String)]) -> Vec<HandBack> {
    let mut unused: Vec<&(i64, String)> = records.iter().collect();
    history
        .iter()
        .filter(|e| matches!(&e.change, Change::State { to, .. } if to == handed_back))
        .map(|e| {
            let nearest = unused.iter().enumerate().min_by_key(|(_, r)| (r.0 - e.at).abs()).map(|(i, _)| i);
            let reason = nearest.map_or_else(|| NO_REASON.to_string(), |i| unused.remove(i).1.clone());
            HandBack { at: e.at, reason }
        })
        .collect()
}

/// When the work item ended: its last move to Done when the history says so, else the tracker's completion time.
fn ended_at(item: &WorkItemFacts, cfg: &MetricsCfg) -> Option<i64> {
    let from_history = item.history.as_deref().and_then(|h| entered_at(h, &cfg.done));
    item.done_at.and(from_history.or(item.done_at))
}

/// Milliseconds the work item waited for a person before it ended.
fn human_wait(history: &[HistoryEvent], cfg: &MetricsCfg, until: i64) -> i64 {
    let visits = |state: &Option<String>| state.as_deref().is_some_and(|s| history.iter().any(|e| matches!(&e.change, Change::State { to, .. } if to == s)));
    if visits(&cfg.plan_review) || visits(&cfg.handed_back) {
        let states: Vec<&str> = [cfg.plan_review.as_deref(), Some(cfg.in_review.as_str()), cfg.handed_back.as_deref()].into_iter().flatten().collect();
        time_in_states(history, &states, until)
    } else {
        let labels: Vec<&str> = cfg.wait_labels.iter().map(String::as_str).collect();
        time_in_states(history, &[cfg.in_review.as_str()], until) + label_time(history, &labels, until)
    }
}

/// Whether a request failed: see the module's text.
fn failed(item: &WorkItemFacts, done: i64, items: &[WorkItemFacts], batches: &[BatchFacts]) -> bool {
    let related = |other: &WorkItemFacts| other.related_to.contains(&item.identifier) || item.related_to.contains(&other.identifier);
    let in_failed_batch = batches.iter().any(|b| b.items.contains(&item.identifier));
    let fixed = batches.iter().filter_map(|b| b.fix.as_deref()).any(|fix| items.iter().any(|o| o.identifier == fix && related(o)));
    let bug = items.iter().any(|o| o.is_bug && !o.cancelled && related(o) && o.created_at >= done && o.created_at <= done + BUG_WINDOW_MS);
    in_failed_batch || fixed || bug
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
    wait_ms: i64,
    failed: u32,
    hand_backs: Vec<String>,
    left_out: u32,
}

/// The figures of every month that has a request, a left-out work item or a hand-back, oldest month first.
pub fn months(items: &[WorkItemFacts], batches: &[BatchFacts], cfg: &MetricsCfg) -> Vec<MonthFigures> {
    let mut by_month: std::collections::BTreeMap<String, Month> = std::collections::BTreeMap::new();
    for item in items.iter().filter(|i| !i.cancelled) {
        for hb in &item.hand_backs {
            by_month.entry(month_of(hb.at)).or_default().hand_backs.push(hb.reason.clone());
        }
        let Some(done) = ended_at(item, cfg) else { continue };
        let month = by_month.entry(month_of(done)).or_default();
        let Some(history) = &item.history else {
            month.left_out += 1;
            continue;
        };
        let lead = (done - item.created_at).max(0);
        month.leads_ms.push(lead);
        month.wait_ms += human_wait(history, cfg, done).clamp(0, lead);
        month.failed += u32::from(failed(item, done, items, batches));
    }
    by_month
        .into_iter()
        .map(|(month, m)| {
            let requests = m.leads_ms.len() as u32;
            let mut leads: Vec<i64> = m.leads_ms.iter().map(|ms| ms / 1000).collect();
            leads.sort_unstable();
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
                human_wait_share: if lead_total > 0 { m.wait_ms as f64 / lead_total as f64 } else { 0.0 },
                change_failure_rate: if requests > 0 { f64::from(m.failed) / f64::from(requests) } else { 0.0 },
                hand_backs: m.hand_backs.len() as u32,
                hand_back_reasons: reasons,
                left_out: m.left_out,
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
        }
    }

    /// A request created at `DEC`, done `hours` later.
    fn done_in(id: &str, hours: i64) -> WorkItemFacts {
        item(id, DEC, Some(DEC + hours * H), vec![mv(DEC, None, "Todo"), mv(DEC + hours * H, Some("Todo"), "Done")])
    }

    fn one(items: &[WorkItemFacts], batches: &[BatchFacts]) -> MonthFigures {
        let got = months(items, batches, &cfg());
        assert_eq!(got.len(), 1, "{got:?}");
        got.into_iter().next().unwrap()
    }

    #[test]
    fn lead_time_runs_from_creation_to_the_last_done() {
        let m = one(&[done_in("A-1", 10)], &[]);
        assert_eq!((m.month.as_str(), m.requests, m.lead_median_s, m.lead_p90_s), ("2026-12", 1, 10 * 3600, 10 * 3600));
    }

    #[test]
    fn a_cancelled_item_is_left_out() {
        let mut gone = done_in("A-2", 5);
        gone.cancelled = true;
        let m = one(&[done_in("A-1", 10), gone], &[]);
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
        let m = one(&[item("A-1", DEC, Some(DEC + 5 * H), history)], &[]);
        assert_eq!(m.lead_median_s, 5 * 3600);
    }

    #[test]
    fn an_item_that_is_not_done_is_no_request() {
        assert!(months(&[item("A-1", DEC, None, vec![mv(DEC, None, "Todo")])], &[], &cfg()).is_empty());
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
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)], &[]);
        assert!((m.human_wait_share - 0.4).abs() < 1e-9, "{}", m.human_wait_share);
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
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)], &[]);
        assert!((m.human_wait_share - 0.4).abs() < 1e-9, "{}", m.human_wait_share);
    }

    #[test]
    fn an_item_with_no_history_is_left_out_and_counted() {
        let mut blind = done_in("A-2", 5);
        blind.history = None;
        let m = one(&[done_in("A-1", 10), blind], &[]);
        assert_eq!((m.requests, m.left_out, m.lead_median_s), (1, 1, 10 * 3600));
    }

    fn bug(id: &str, of: &str, created: i64) -> WorkItemFacts {
        let mut b = item(id, created, None, vec![]);
        b.is_bug = true;
        b.related_to = vec![of.into()];
        b
    }

    #[test]
    fn change_failure_counts_a_failed_batch_a_fix_item_and_a_valid_bug_within_seven_days() {
        let fix = {
            let mut f = item("FIX-1", DEC + 20 * H, None, vec![]);
            f.related_to = vec!["A-2".into()];
            f
        };
        let items = [done_in("A-1", 10), done_in("A-2", 10), done_in("A-3", 10), done_in("A-4", 10), fix, bug("BUG-1", "A-3", DEC + 10 * H + 6 * DAY_MS)];
        let batches = [BatchFacts { items: vec!["A-1".into()], fix: Some("FIX-1".into()) }];
        let m = one(&items, &batches);
        assert_eq!(m.requests, 4);
        assert!((m.change_failure_rate - 0.75).abs() < 1e-9, "{}", m.change_failure_rate);
    }

    #[test]
    fn a_bug_after_seven_days_does_not_count() {
        let items = [done_in("A-1", 10), bug("BUG-1", "A-1", DEC + 10 * H + 7 * DAY_MS + 1)];
        assert_eq!(one(&items, &[]).change_failure_rate, 0.0);
    }

    #[test]
    fn a_bug_found_before_the_item_was_done_does_not_count() {
        let items = [done_in("A-1", 10), bug("BUG-1", "A-1", DEC + H)];
        assert_eq!(one(&items, &[]).change_failure_rate, 0.0);
    }

    #[test]
    fn a_cancelled_bug_does_not_count() {
        let mut b = bug("BUG-1", "A-1", DEC + 11 * H);
        b.cancelled = true;
        assert_eq!(one(&[done_in("A-1", 10), b], &[]).change_failure_rate, 0.0);
    }

    #[test]
    fn a_bug_related_the_other_way_counts() {
        let mut a = done_in("A-1", 10);
        a.related_to = vec!["BUG-1".into()];
        let mut b = bug("BUG-1", "X-9", DEC + 11 * H);
        b.related_to.clear();
        assert_eq!(one(&[a, b], &[]).change_failure_rate, 1.0);
    }

    #[test]
    fn the_median_and_p90_of_a_month() {
        let items: Vec<_> = (1..=10).map(|n| done_in(&format!("A-{n}"), n)).collect();
        let m = one(&items, &[]);
        assert_eq!((m.lead_median_s, m.lead_p90_s), ((5 * 3600 + 6 * 3600) / 2, 9 * 3600));
        let m = one(&[done_in("A-1", 1), done_in("A-2", 2), done_in("A-3", 30)], &[]);
        assert_eq!((m.lead_median_s, m.lead_p90_s), (2 * 3600, 30 * 3600));
    }

    #[test]
    fn requests_fall_in_the_month_they_ended() {
        let jan = DEC + 40 * DAY_MS;
        let late = item("A-2", DEC, Some(jan), vec![mv(DEC, None, "Todo"), mv(jan, Some("Todo"), "Done")]);
        let got = months(&[done_in("A-1", 10), late], &[], &cfg());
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
        let m = one(&[a], &[]);
        assert_eq!(m.hand_backs, 3);
        assert_eq!(m.hand_back_reasons, [("tests fail".to_string(), 2), ("no person configured".to_string(), 1)]);
    }

    #[test]
    fn a_hand_back_takes_the_reason_of_the_nearest_record() {
        let history =
            [mv(100, None, "Todo"), mv(1_000, Some("Todo"), "Handed Back"), mv(2_000, Some("Handed Back"), "Todo"), mv(5_000, Some("Todo"), "Handed Back")];
        let records = [(5_010, "second".to_string()), (990, "first".to_string())];
        let got = pair_hand_backs(&history, "Handed Back", &records);
        assert_eq!(got.iter().map(|h| (h.at, h.reason.as_str())).collect::<Vec<_>>(), [(1_000, "first"), (5_000, "second")]);
        let got = pair_hand_backs(&history, "Handed Back", &[]);
        assert!(got.iter().all(|h| h.reason == NO_REASON) && got.len() == 2);
    }

    #[test]
    fn a_record_before_the_move_can_be_the_nearest() {
        let history = [mv(1_000, Some("Todo"), "Handed Back"), mv(5_000, Some("Todo"), "Handed Back")];
        let got = pair_hand_backs(&history, "Handed Back", &[(1_300, "near".to_string()), (200, "stray".to_string())]);
        assert_eq!(got.iter().map(|h| h.reason.as_str()).collect::<Vec<_>>(), ["near", "stray"]);
    }

    #[test]
    fn a_hand_back_alone_makes_it_work_of_the_built_line() {
        let history = vec![
            mv(DEC, None, "Todo"),
            mv(DEC + 2 * H, Some("Todo"), "Handed Back"),
            mv(DEC + 4 * H, Some("Handed Back"), "Todo"),
            mv(DEC + 10 * H, Some("Todo"), "Done"),
        ];
        let m = one(&[item("A-1", DEC, Some(DEC + 10 * H), history)], &[]);
        assert!((m.human_wait_share - 0.2).abs() < 1e-9, "{}", m.human_wait_share);
    }

    #[test]
    fn a_request_done_the_moment_it_was_made_has_no_share_rather_than_nan() {
        let m = one(&[item("A-1", DEC, Some(DEC), vec![mv(DEC, None, "Todo"), mv(DEC, Some("Todo"), "Done")])], &[]);
        assert_eq!((m.requests, m.human_wait_share, m.change_failure_rate), (1, 0.0, 0.0));
    }

    #[test]
    fn a_month_with_only_a_hand_back_has_no_requests_and_no_rates_to_speak_of() {
        let mut a = item("A-1", DEC, None, vec![]);
        a.hand_backs = vec![HandBack { at: DEC, reason: "r".into() }];
        let m = one(&[a], &[]);
        assert_eq!((m.requests, m.hand_backs, m.human_wait_share, m.change_failure_rate, m.lead_median_s, m.lead_p90_s), (0, 1, 0.0, 0.0, 0, 0));
    }

    #[test]
    fn the_month_is_utc() {
        assert_eq!(month_of(DEC), "2026-12");
        assert_eq!(month_of(DEC - 1), "2026-11");
    }
}
