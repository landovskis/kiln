//! The daemon's wake-up queue rules: what a new wake-up does to the rows that
//! are queued and not yet taken. No I/O and no clock; time is seconds passed in.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopKind {
    Deploy,
    Merge,
    Intake,
    Plan,
    Implement,
    Ideate,
    Feature,
    Explore,
}

impl LoopKind {
    pub fn name(self) -> &'static str {
        match self {
            LoopKind::Deploy => "deploy",
            LoopKind::Merge => "merge",
            LoopKind::Intake => "intake",
            LoopKind::Plan => "plan",
            LoopKind::Implement => "implement",
            LoopKind::Ideate => "ideate",
            LoopKind::Feature => "feature",
            LoopKind::Explore => "explore",
        }
    }

    pub fn parse(s: &str) -> Option<LoopKind> {
        match s {
            "deploy" => Some(LoopKind::Deploy),
            "merge" => Some(LoopKind::Merge),
            "intake" => Some(LoopKind::Intake),
            "plan" => Some(LoopKind::Plan),
            "implement" => Some(LoopKind::Implement),
            "ideate" => Some(LoopKind::Ideate),
            "feature" => Some(LoopKind::Feature),
            "explore" => Some(LoopKind::Explore),
            _ => None,
        }
    }

    /// Deploy, merge, ideate, feature and explore run once for every project.
    pub fn is_global(self) -> bool {
        matches!(self, LoopKind::Deploy | LoopKind::Merge | LoopKind::Ideate | LoopKind::Feature | LoopKind::Explore)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Sweep,
    Linear,
    Github,
    Start,
    Manual,
}

/// A request to run a loop of one product: the whole loop (`issue` None), for one project or
/// for every project (`project` None).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wake {
    pub kind: LoopKind,
    pub project: Option<String>,
    pub issue: Option<String>,
    pub product: String,
    pub reason: Reason,
}

impl Wake {
    /// Global kinds drop their project and issue, never their product.
    pub fn normalised(mut self) -> Wake {
        if self.kind.is_global() {
            self.project = None;
            self.issue = None;
        }
        self
    }

    fn same_key(&self, other: &Wake) -> bool {
        self.kind == other.kind && self.product == other.product && self.project == other.project && self.issue == other.issue
    }

    /// Whether this whole-loop wake makes `other` redundant: same kind and product, this
    /// one names no issue, and its project is `None` or `other`'s.
    fn covers(&self, other: &Wake) -> bool {
        self.kind == other.kind && self.product == other.product && self.issue.is_none() && (self.project.is_none() || self.project == other.project)
    }
}

/// A queued row that no worker has taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub wake: Wake,
    pub queued_at: i64,
    pub not_before: i64,
}

/// The merge window: the delay a wake-up waits for company, and the most it
/// may be pushed from its first queueing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub delay: i64,
    pub cap: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// A whole-loop row was added and replaced queued rows it covers.
    Absorbed,
    /// The row with the same key moved its `not_before`.
    Updated(Pending),
    /// A new row was queued.
    Added(Pending),
    /// A queued whole-loop row already covers the wake-up.
    Dropped,
}

/// The queue after `new` arrives at `now`, and what happened. `queue` holds
/// only rows not yet taken; a taken row never absorbs or delays a wake-up.
pub fn merge_into(queue: &[Pending], new: Wake, now: i64, w: Window) -> (Vec<Pending>, Merge) {
    let new = new.normalised();
    let mut out = queue.to_vec();

    if let Some(row) = out.iter_mut().find(|p| p.wake.same_key(&new)) {
        let moved = now.saturating_add(w.delay).min(row.queued_at.saturating_add(w.cap));
        row.not_before = row.not_before.max(moved);
        let updated = row.clone();
        return (out, Merge::Updated(updated));
    }
    if out.iter().any(|p| p.wake.covers(&new)) {
        return (out, Merge::Dropped);
    }
    let before = out.len();
    out.retain(|p| !new.covers(&p.wake));
    let absorbed = out.len() != before;
    let row = Pending { wake: new, queued_at: now, not_before: now.saturating_add(w.delay) };
    out.push(row.clone());
    (out, if absorbed { Merge::Absorbed } else { Merge::Added(row) })
}

/// The index of the oldest-queued row of `kind` and `product` that is due at `now`.
pub fn next_due(queue: &[Pending], kind: LoopKind, product: &str, now: i64) -> Option<usize> {
    queue
        .iter()
        .enumerate()
        .filter(|(_, p)| p.wake.kind == kind && p.wake.product == product && p.not_before <= now)
        .min_by_key(|(_, p)| p.queued_at)
        .map(|(i, _)| i)
}

/// How long a loop stays off after `streak` panics or timeouts in a row: 0 for none, then 60 s doubling to 600 s.
pub fn backoff_secs(streak: u32) -> u64 {
    if streak == 0 {
        return 0;
    }
    // 60 * 2^5 = 1920 is already past the cap, so the shift never needs to grow beyond 5.
    (60u64 << (streak - 1).min(5)).min(600)
}

/// Whether a loop's sweep is due: never swept, a full `sweep_secs` since the last, or the wall clock is behind the
/// last sweep by more than `sweep_secs` (it stepped back), so a bad clock never silences the sweep.
pub fn sweep_due(last_sweep: Option<i64>, now: i64, sweep_secs: u64) -> bool {
    let Some(last) = last_sweep else { return true };
    // i128 holds any difference of two i64 and any u64, so nothing here overflows.
    let elapsed = i128::from(now) - i128::from(last);
    let interval = i128::from(sweep_secs);
    elapsed >= interval || -elapsed > interval
}

/// Whether the machine slept between two ticks: the wall clock advanced more than the monotonic clock by over
/// `slack_secs`. The monotonic clock must be one that stops during system sleep (on macOS `Instant` is, being
/// `CLOCK_UPTIME_RAW`-like), so a sleep shows as wall time the monotonic clock never counted. Clocks that go backwards
/// count as no advance.
pub fn woke_from_sleep(prev_wall: i64, prev_mono_ms: u64, wall: i64, mono_ms: u64, slack_secs: u64) -> bool {
    let wall_ms = (i128::from(wall) - i128::from(prev_wall)) * 1000;
    let mono_ms = i128::from(mono_ms.saturating_sub(prev_mono_ms));
    wall_ms - mono_ms > i128::from(slack_secs) * 1000
}

/// Whether a webhook source counts as silent: a sweep found changes (so something happened that a delivery should
/// have announced) yet the source has been quiet for more than `silent_secs`. The quiet time runs from its last
/// delivery, or from `started_at` when it never delivered (never heard counts from start-up). A clock behind the last
/// delivery is not silence.
pub fn silent(last_delivery: Option<i64>, started_at: i64, sweep_found_changes: bool, now: i64, silent_secs: u64) -> bool {
    let since = last_delivery.unwrap_or(started_at);
    // i128 holds any difference of two i64 and any u64, so nothing here overflows.
    sweep_found_changes && i128::from(now) - i128::from(since) > i128::from(silent_secs)
}

/// Whether to warn about a silent source now: never warned, or a full `silent_secs` since the last warning (once per
/// window). A clock stepped back past the window also warns, so a bad clock never silences the warning for good.
pub fn should_warn(last_warned: Option<i64>, now: i64, silent_secs: u64) -> bool {
    let Some(last) = last_warned else { return true };
    let elapsed = i128::from(now) - i128::from(last);
    let window = i128::from(silent_secs);
    elapsed >= window || -elapsed > window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ideate_parses_and_names_itself() {
        assert_eq!(LoopKind::parse("ideate"), Some(LoopKind::Ideate));
        assert_eq!(LoopKind::Ideate.name(), "ideate");
        assert!(LoopKind::Ideate.is_global());
    }

    #[test]
    fn explore_parses_and_names_itself() {
        assert_eq!(LoopKind::parse("explore"), Some(LoopKind::Explore));
        assert_eq!(LoopKind::Explore.name(), "explore");
        assert!(LoopKind::Explore.is_global());
    }

    #[test]
    fn feature_parses_and_names_itself() {
        assert_eq!(LoopKind::parse("feature"), Some(LoopKind::Feature));
        assert_eq!(LoopKind::Feature.name(), "feature");
        assert!(LoopKind::Feature.is_global());
    }

    #[test]
    fn plan_parses_and_names_itself_and_runs_per_project() {
        assert_eq!(LoopKind::parse("plan"), Some(LoopKind::Plan));
        assert_eq!(LoopKind::Plan.name(), "plan");
        assert!(!LoopKind::Plan.is_global());
    }

    #[test]
    fn silent_table() {
        // (last_delivery, started_at, found, now, secs, want)
        let rows: [(Option<i64>, i64, bool, i64, u64, bool); 8] = [
            (Some(100), 0, true, 1100, 900, true),
            (Some(100), 0, true, 1000, 900, false), // exactly the window is not yet silent
            (Some(100), 0, false, 5000, 900, false),
            (None, 0, true, 901, 900, true),
            (None, 0, true, 900, 900, false),
            (Some(5000), 0, true, 100, 900, false), // clock behind the last delivery
            (Some(100), 0, true, 100, 0, false),
            (Some(100), 0, true, 101, 0, true),
        ];
        for (ld, st, f, now, secs, want) in rows {
            assert_eq!(silent(ld, st, f, now, secs), want, "{ld:?} {st} {f} {now} {secs}");
        }
    }

    #[test]
    fn should_warn_table() {
        assert!(should_warn(None, 10, 900));
        assert!(!should_warn(Some(100), 999, 900));
        assert!(should_warn(Some(100), 1000, 900));
        assert!(!should_warn(Some(100), 50, 900)); // a small step back stays quiet
        assert!(should_warn(Some(5000), 100, 900)); // a step back past the window warns
    }

    #[test]
    fn silent_never_panics_on_extreme_values() {
        for a in [i64::MIN, -1, 0, 1, i64::MAX] {
            for b in [i64::MIN, 0, i64::MAX] {
                for secs in [0, 1, u64::MAX] {
                    let _ = silent(Some(a), b, true, a, secs);
                    let _ = silent(None, b, true, a, secs);
                    let _ = should_warn(Some(a), b, secs);
                    let _ = should_warn(None, b, secs);
                }
            }
        }
    }

    #[test]
    fn backoff_secs_table() {
        let got: Vec<u64> = (0..=6).map(backoff_secs).collect();
        assert_eq!(got, [0, 60, 120, 240, 480, 600, 600]);
        assert_eq!(backoff_secs(u32::MAX), 600);
    }

    const W: Window = Window { delay: 3, cap: 30 };

    fn wake(kind: LoopKind, project: Option<&str>, issue: Option<&str>) -> Wake {
        Wake { kind, project: project.map(String::from), issue: issue.map(String::from), product: "web".to_string(), reason: Reason::Linear }
    }

    fn in_product(product: &str, mut w: Wake) -> Wake {
        w.product = product.to_string();
        w
    }

    fn feed(queue: Vec<Pending>, w: Wake, now: i64) -> (Vec<Pending>, Merge) {
        merge_into(&queue, w, now, W)
    }

    #[test]
    fn a_window_of_i64_max_does_not_overflow() {
        let huge = Window { delay: i64::MAX, cap: i64::MAX };
        let w = wake(LoopKind::Intake, Some("p"), None);
        let (q, m) = merge_into(&[], w.clone(), i64::MAX, huge);
        assert!(matches!(m, Merge::Added(ref p) if p.not_before == i64::MAX));
        let (_, m) = merge_into(&q, w, i64::MAX - 1, huge);
        assert!(matches!(m, Merge::Updated(_)));
        let (_, m) = merge_into(&[], wake(LoopKind::Merge, None, None), 5, huge);
        assert!(matches!(m, Merge::Added(ref p) if p.not_before == i64::MAX));
    }

    #[test]
    fn kind_names_round_trip() {
        for k in [LoopKind::Deploy, LoopKind::Merge, LoopKind::Intake, LoopKind::Implement] {
            assert_eq!(LoopKind::parse(k.name()), Some(k));
        }
        assert_eq!(LoopKind::parse("other"), None);
    }

    #[test]
    fn same_issue_moves_not_before_but_never_past_cap() {
        let w = wake(LoopKind::Implement, Some("p"), Some("CLM-1"));
        let (q, m) = feed(vec![], w.clone(), 100);
        assert!(matches!(m, Merge::Added(ref p) if p.not_before == 103));
        let (q, m) = feed(q, w.clone(), 102);
        assert!(matches!(m, Merge::Updated(ref p) if p.not_before == 105 && p.queued_at == 100));
        let (q, m) = feed(q, w.clone(), 125);
        assert!(matches!(m, Merge::Updated(ref p) if p.not_before == 128));
        let (q, m) = feed(q, w, 129);
        assert!(matches!(m, Merge::Updated(ref p) if p.not_before == 130));
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn a_burst_of_100_events_for_one_issue_is_one_row() {
        let w = wake(LoopKind::Intake, Some("p"), Some("CLM-1"));
        let mut q = vec![];
        for i in 0..100 {
            q = feed(q, w.clone(), 1000 + i / 10).0;
        }
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].queued_at, 1000);
    }

    #[test]
    fn whole_loop_row_absorbs_queued_issue_rows() {
        let mut q = vec![];
        for i in ["CLM-1", "CLM-2"] {
            q = feed(q, wake(LoopKind::Implement, Some("p"), Some(i)), 10).0;
        }
        let (q, m) = feed(q, wake(LoopKind::Implement, Some("p"), None), 11);
        assert_eq!(m, Merge::Absorbed);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].wake.issue, None);
    }

    #[test]
    fn issue_arriving_under_a_whole_loop_row_is_dropped() {
        let (q, _) = feed(vec![], wake(LoopKind::Implement, Some("p"), None), 10);
        let (q2, m) = feed(q.clone(), wake(LoopKind::Implement, Some("p"), Some("CLM-1")), 11);
        assert_eq!(m, Merge::Dropped);
        assert_eq!(q2, q);
    }

    #[test]
    fn a_whole_loop_row_for_one_project_leaves_other_projects_alone() {
        let (q, _) = feed(vec![], wake(LoopKind::Implement, Some("p"), None), 10);
        let (q, m) = feed(q, wake(LoopKind::Implement, Some("q"), Some("CLM-1")), 11);
        assert!(matches!(m, Merge::Added(_)));
        let (q, m) = feed(q, wake(LoopKind::Intake, Some("p"), Some("CLM-2")), 12);
        assert!(matches!(m, Merge::Added(_)));
        assert_eq!(q.len(), 3);
        let (q, _) = feed(q, wake(LoopKind::Implement, Some("p"), None), 13);
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn a_null_project_row_covers_every_project() {
        let (q, _) = feed(vec![], wake(LoopKind::Intake, Some("p"), Some("CLM-1")), 10);
        let (q, _) = feed(q, wake(LoopKind::Implement, Some("p"), Some("CLM-9")), 10);
        let (q, m) = feed(q, wake(LoopKind::Intake, None, None), 11);
        assert_eq!(m, Merge::Absorbed);
        assert_eq!(q.len(), 2);
        let (q, m) = feed(q, wake(LoopKind::Intake, Some("z"), Some("CLM-3")), 12);
        assert_eq!(m, Merge::Dropped);
        let (_, m) = feed(q, wake(LoopKind::Intake, Some("z"), None), 12);
        assert_eq!(m, Merge::Dropped);
    }

    #[test]
    fn global_kinds_drop_project_and_issue() {
        let w = wake(LoopKind::Merge, Some("p"), Some("CLM-1")).normalised();
        assert_eq!((w.project.clone(), w.issue.clone()), (None, None));
        let kept = wake(LoopKind::Intake, Some("p"), Some("CLM-1")).normalised();
        assert_eq!(kept.project.as_deref(), Some("p"));
        let (q, _) = feed(vec![], wake(LoopKind::Deploy, Some("p"), Some("CLM-1")), 10);
        let (q, m) = feed(q, wake(LoopKind::Deploy, Some("r"), None), 11);
        assert!(matches!(m, Merge::Updated(_)));
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].wake.project, None);
    }

    #[test]
    fn next_due_skips_rows_not_yet_due_and_other_kinds() {
        let row = |kind, issue, queued_at, not_before| Pending { wake: wake(kind, Some("p"), Some(issue)), queued_at, not_before };
        let q = vec![
            row(LoopKind::Intake, "a", 5, 100),
            row(LoopKind::Implement, "b", 1, 10),
            row(LoopKind::Intake, "c", 20, 30),
            row(LoopKind::Intake, "d", 10, 30),
        ];
        assert_eq!(next_due(&q, LoopKind::Intake, "web", 29), None);
        assert_eq!(next_due(&q, LoopKind::Intake, "web", 30), Some(3));
        assert_eq!(next_due(&q, LoopKind::Implement, "web", 30), Some(1));
        assert_eq!(next_due(&q, LoopKind::Merge, "web", 30), None);
    }

    #[test]
    fn rows_of_different_products_never_merge() {
        let (q, _) = feed(vec![], in_product("web", wake(LoopKind::Intake, Some("p"), Some("CLM-1"))), 10);
        let (q, m) = feed(q, in_product("api", wake(LoopKind::Intake, Some("p"), Some("CLM-1"))), 11);
        assert!(matches!(m, Merge::Added(_)));
        assert_eq!(q.len(), 2);
        let (q, m) = feed(q, in_product("web", wake(LoopKind::Intake, Some("p"), Some("CLM-1"))), 12);
        assert!(matches!(m, Merge::Updated(_)));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn a_whole_loop_wake_covers_only_its_own_products_rows() {
        let (q, _) = feed(vec![], in_product("web", wake(LoopKind::Implement, Some("p"), Some("CLM-1"))), 10);
        let (q, _) = feed(q, in_product("api", wake(LoopKind::Implement, Some("p"), Some("CLM-2"))), 10);
        let (q, m) = feed(q, in_product("web", wake(LoopKind::Implement, None, None)), 11);
        assert_eq!(m, Merge::Absorbed);
        assert_eq!(q.len(), 2);
        assert!(q.iter().any(|p| p.wake.product == "api" && p.wake.issue.as_deref() == Some("CLM-2")));
        let (q, m) = feed(q, in_product("api", wake(LoopKind::Implement, Some("p"), Some("CLM-3"))), 12);
        assert!(matches!(m, Merge::Added(_)));
        assert_eq!(q.len(), 3);
        let (_, m) = feed(q, in_product("web", wake(LoopKind::Implement, Some("p"), Some("CLM-4"))), 13);
        assert_eq!(m, Merge::Dropped);
    }

    #[test]
    fn next_due_takes_only_the_asked_products_rows() {
        let row = |product, queued_at| Pending { wake: in_product(product, wake(LoopKind::Intake, Some("p"), None)), queued_at, not_before: 0 };
        let q = vec![row("api", 1), row("web", 5)];
        assert_eq!(next_due(&q, LoopKind::Intake, "web", 10), Some(1));
        assert_eq!(next_due(&q, LoopKind::Intake, "api", 10), Some(0));
        assert_eq!(next_due(&q, LoopKind::Intake, "other", 10), None);
    }

    #[test]
    fn global_kinds_drop_project_and_issue_but_keep_the_product() {
        let w = in_product("api", wake(LoopKind::Merge, Some("p"), Some("CLM-1"))).normalised();
        assert_eq!((w.project, w.issue, w.product.as_str()), (None, None, "api"));
        let (q, _) = feed(vec![], in_product("web", wake(LoopKind::Deploy, Some("p"), None)), 10);
        let (q, m) = feed(q, in_product("api", wake(LoopKind::Deploy, Some("p"), None)), 11);
        assert!(matches!(m, Merge::Added(_)));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn sweep_is_due_after_ten_minutes_not_before() {
        assert!(!sweep_due(Some(1000), 1000, 600));
        assert!(!sweep_due(Some(1000), 1599, 600));
        assert!(sweep_due(Some(1000), 1600, 600));
        assert!(sweep_due(Some(1000), 5000, 600));
    }

    #[test]
    fn sweep_is_due_when_never_swept() {
        assert!(sweep_due(None, 0, 600));
        assert!(sweep_due(None, i64::MIN, u64::MAX));
    }

    #[test]
    fn sweep_is_due_when_the_clock_stepped_back_past_the_interval() {
        assert!(!sweep_due(Some(10_000), 9_500, 600), "a small step back is not due");
        assert!(!sweep_due(Some(10_000), 9_400, 600), "exactly the interval back is not yet due");
        assert!(sweep_due(Some(10_000), 9_399, 600));
        assert!(sweep_due(Some(i64::MAX), i64::MIN, 600), "extreme values do not overflow");
    }

    #[test]
    fn a_clock_jump_without_monotonic_advance_is_a_wake_from_sleep() {
        // one hour of wall time, one second of monotonic time
        assert!(woke_from_sleep(1000, 5_000, 4600, 6_000, 60));
    }

    #[test]
    fn a_normal_tick_is_not_a_wake_from_sleep() {
        assert!(!woke_from_sleep(1000, 5_000, 1001, 6_000, 60));
        assert!(!woke_from_sleep(1000, 5_000, 1000, 5_000, 60));
        assert!(!woke_from_sleep(1000, 5_000, 1000, 9_000, 60), "mono ahead of wall is not a sleep");
        assert!(!woke_from_sleep(1000, 9_000, 1001, 5_000, 60), "a backwards monotonic clock is no advance");
    }

    #[test]
    fn a_small_wall_drift_under_the_slack_is_not_a_wake_from_sleep() {
        assert!(!woke_from_sleep(1000, 0, 1060, 0, 60), "exactly the slack is not a wake");
        assert!(woke_from_sleep(1000, 0, 1061, 0, 60));
        assert!(!woke_from_sleep(i64::MIN, 0, i64::MAX, u64::MAX, u64::MAX));
    }
}
