//! Bisecting a red batch: the search that finds the work item that breaks CI.
//!
//! Pure rules, no I/O. The pass keeps a `BisectState` between runs (see `Store::bisect_state`) and asks these functions
//! what to do next. A search is a queue of groups of pull request numbers: the first is tried next, as an ordinary batch
//! built on the then-current `main`. A red group is split in two, in ascending PR number, and both halves go to the front
//! of the queue; a green group is merged and leaves it. A lone red item is the culprit, and the search ends there: the
//! groups still queued are not handed back, they stay approved and go in an ordinary batch next. The search spends at
//! most `max_runs` runs of CI over its whole life, and when that is spent with groups still queued and no culprit it
//! gives up. The run that made the batch red is not counted: the search begins after it.

use serde::{Deserialize, Serialize};

/// Where a search stands. Saved as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BisectState {
    /// The integration pull request of the red batch that began the search (0 when it was not known).
    pub origin_pr: u64,
    /// The runs of CI the search has used.
    pub runs_spent: u32,
    /// The groups of PR numbers still to try, the next first.
    pub pending: Vec<Vec<u64>>,
    /// The work items found to break CI.
    pub culprits: Vec<u64>,
}

/// What the pass does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BisectStep {
    /// Build a batch of exactly these PRs.
    Dispatch(Vec<u64>),
    /// The search is over. `culprits` is empty when nothing was found to break CI.
    Done { culprits: Vec<u64> },
    /// The run limit was reached with work items still under suspicion.
    GiveUp,
}

/// The state for a red batch of `red_prs`. A batch of one is its own culprit, at once.
pub fn start(red_prs: &[u64], origin_pr: u64) -> BisectState {
    let mut prs = red_prs.to_vec();
    prs.sort_unstable();
    prs.dedup();
    let mut s = BisectState { origin_pr, runs_spent: 0, pending: Vec::new(), culprits: Vec::new() };
    match prs.as_slice() {
        [] => {}
        [only] => s.culprits.push(*only),
        _ => s.pending = halves(&prs),
    }
    s
}

/// The two halves of a sorted group of at least two: the smaller first when the count is odd.
fn halves(sorted: &[u64]) -> Vec<Vec<u64>> {
    let (a, b) = sorted.split_at(sorted.len() / 2);
    vec![a.to_vec(), b.to_vec()]
}

/// What follows from `s`.
pub fn step(s: &BisectState, max_runs: u32) -> BisectStep {
    if !s.culprits.is_empty() {
        return BisectStep::Done { culprits: s.culprits.clone() };
    }
    match s.pending.first() {
        None => BisectStep::Done { culprits: Vec::new() },
        Some(_) if s.runs_spent >= max_runs => BisectStep::GiveUp,
        Some(group) => BisectStep::Dispatch(group.clone()),
    }
}

/// Removes the pending group `group` was built from: the first one that shares a member with it.
fn take_group(s: &mut BisectState, group: &[u64]) {
    if let Some(i) = s.pending.iter().position(|g| g.iter().any(|p| group.contains(p))) {
        s.pending.remove(i);
    }
}

/// The group `group` (what was built) came out red.
pub fn on_red(mut s: BisectState, group: &[u64], max_runs: u32) -> (BisectState, BisectStep) {
    s.runs_spent = s.runs_spent.saturating_add(1);
    take_group(&mut s, group);
    let mut built = group.to_vec();
    built.sort_unstable();
    built.dedup();
    match built.as_slice() {
        [] => {}
        [only] => s.culprits.push(*only),
        _ => {
            let mut pending = halves(&built);
            pending.append(&mut s.pending);
            s.pending = pending;
        }
    }
    let next = step(&s, max_runs);
    (s, next)
}

/// The group `group` (what was built) came out green and was merged.
pub fn on_green(mut s: BisectState, group: &[u64], max_runs: u32) -> (BisectState, BisectStep) {
    s.runs_spent = s.runs_spent.saturating_add(1);
    take_group(&mut s, group);
    let next = step(&s, max_runs);
    (s, next)
}

/// The group at the front has nobody left to build (every member dropped out): it goes without a run being spent.
pub fn skip(mut s: BisectState, max_runs: u32) -> (BisectState, BisectStep) {
    if !s.pending.is_empty() {
        s.pending.remove(0);
    }
    let next = step(&s, max_runs);
    (s, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatched(step: &BisectStep) -> Vec<u64> {
        match step {
            BisectStep::Dispatch(g) => g.clone(),
            other => panic!("expected a dispatch, got {other:?}"),
        }
    }

    #[test]
    fn a_red_batch_of_one_is_its_own_culprit_and_costs_no_run() {
        let s = start(&[7], 50);
        assert_eq!((s.runs_spent, s.culprits.clone(), s.pending.clone()), (0, vec![7], vec![]));
        assert_eq!(step(&s, 3), BisectStep::Done { culprits: vec![7] });
    }

    #[test]
    fn a_red_batch_of_nothing_has_nobody_to_blame() {
        let s = start(&[], 50);
        assert_eq!((s.pending.clone(), s.culprits.clone()), (vec![], vec![]));
        assert_eq!(step(&s, 3), BisectStep::Done { culprits: vec![] });
    }

    #[test]
    fn a_red_run_that_built_nothing_blames_nobody_and_adds_no_group() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, next) = on_red(s, &[], 3);
        assert_eq!((s.runs_spent, s.culprits.clone()), (1, vec![]));
        assert_eq!(s.pending, vec![vec![1, 2], vec![3, 4]], "no empty group is made");
        assert_eq!(dispatched(&next), vec![1, 2]);
    }

    #[test]
    fn a_red_batch_of_four_splits_into_two_halves() {
        let s = start(&[4, 2, 9, 3], 50);
        assert_eq!(s.pending, vec![vec![2, 3], vec![4, 9]], "halves by ascending number");
        assert_eq!(s.origin_pr, 50);
        assert_eq!(step(&s, 3), BisectStep::Dispatch(vec![2, 3]));
    }

    #[test]
    fn an_odd_batch_gives_the_smaller_half_first() {
        assert_eq!(start(&[1, 2, 3], 5).pending, vec![vec![1], vec![2, 3]]);
    }

    #[test]
    fn a_green_half_is_merged_and_the_other_is_tried_next() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, next) = on_green(s, &[1, 2], 3);
        assert_eq!(dispatched(&next), vec![3, 4]);
        assert_eq!((s.runs_spent, s.pending), (1, vec![vec![3, 4]]));
    }

    #[test]
    fn a_red_half_is_split_again_until_one_remains() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, next) = on_red(s, &[1, 2], 9);
        assert_eq!(dispatched(&next), vec![1]);
        assert_eq!(s.pending, vec![vec![1], vec![2], vec![3, 4]]);
        let (s, next) = on_green(s, &[1], 9);
        assert_eq!(dispatched(&next), vec![2]);
        let (s, next) = on_red(s, &[2], 9);
        assert_eq!(next, BisectStep::Done { culprits: vec![2] });
        assert_eq!(s.culprits, vec![2]);
        assert_eq!(s.runs_spent, 3);
    }

    #[test]
    fn a_search_that_finds_nothing_ends_when_every_group_is_green() {
        let s = start(&[1, 2], 50);
        let (s, next) = on_green(s, &[1], 9);
        assert_eq!(dispatched(&next), vec![2]);
        let (_, next) = on_green(s, &[2], 9);
        assert_eq!(next, BisectStep::Done { culprits: vec![] });
    }

    #[test]
    fn the_run_limit_gives_up_with_every_item_left() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, next) = on_red(s, &[1, 2], 1);
        assert_eq!(next, BisectStep::GiveUp);
        assert_eq!(s.pending, vec![vec![1], vec![2], vec![3, 4]], "everything under suspicion is still in the state");
    }

    #[test]
    fn a_culprit_found_on_the_last_run_is_done_not_given_up() {
        let s = start(&[1, 2], 50);
        let (_, next) = on_red(s, &[1], 1);
        assert_eq!(next, BisectStep::Done { culprits: vec![1] });
    }

    #[test]
    fn runs_are_counted_across_the_whole_search() {
        let s = start(&[1, 2, 3, 4, 5, 6, 7, 8], 50);
        let (s, next) = on_red(s, &[1, 2, 3, 4], 3);
        assert_eq!((s.runs_spent, dispatched(&next)), (1, vec![1, 2]));
        let (s, next) = on_green(s, &[1, 2], 3);
        assert_eq!((s.runs_spent, dispatched(&next)), (2, vec![3, 4]));
        let (s, next) = on_green(s, &[3, 4], 3);
        assert_eq!(s.runs_spent, 3);
        assert_eq!(next, BisectStep::GiveUp, "the limit is spent although the queue holds {:?}", s.pending);
    }

    #[test]
    fn a_group_that_lost_members_is_replaced_by_what_was_built() {
        let s = start(&[1, 2, 3, 4], 50);
        // #2 dropped out of the first half, so only #1 was built, and it was red.
        let (s, next) = on_red(s, &[1], 3);
        assert_eq!(next, BisectStep::Done { culprits: vec![1] });
        assert_eq!(s.culprits, vec![1]);
    }

    #[test]
    fn a_group_with_nobody_left_is_skipped_without_a_run() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, next) = skip(s, 3);
        assert_eq!(dispatched(&next), vec![3, 4]);
        assert_eq!(s.runs_spent, 0);
        let (_, next) = skip(s, 3);
        assert_eq!(next, BisectStep::Done { culprits: vec![] });
    }

    #[test]
    fn a_result_for_a_group_the_state_does_not_hold_still_costs_a_run() {
        let s = start(&[1, 2, 3, 4], 50);
        let (s, _) = on_green(s, &[9], 3);
        assert_eq!((s.runs_spent, s.pending.len()), (1, 2), "nothing is removed, so the limit still ends the search");
    }

    #[test]
    fn a_state_round_trips_through_json() {
        let s = BisectState { origin_pr: 50, runs_spent: 2, pending: vec![vec![1, 2], vec![5]], culprits: vec![9] };
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<BisectState>(&text).unwrap(), s);
        assert!(serde_json::from_str::<BisectState>("{\"origin_pr\": 1}").is_err(), "a row with a field missing is refused");
    }

    /// Runs a whole search against an oracle: a group is red when it holds a bad PR. Returns the end and the runs spent.
    fn search(n: u64, bad: &[u64], max_runs: u32) -> (BisectStep, u32) {
        let all: Vec<u64> = (1..=n).collect();
        let mut s = start(&all, 50);
        let mut step = step(&s, max_runs);
        let mut turns = 0;
        loop {
            turns += 1;
            assert!(turns <= 4 * n + 4, "the search does not end: n {n}, bad {bad:?}, {s:?}");
            let group = match &step {
                BisectStep::Dispatch(g) => g.clone(),
                _ => return (step, s.runs_spent),
            };
            (s, step) = if group.iter().any(|p| bad.contains(p)) { on_red(s, &group, max_runs) } else { on_green(s, &group, max_runs) };
        }
    }

    #[test]
    fn every_red_batch_of_up_to_eight_ends_in_done_or_give_up_within_the_limit() {
        for n in 1..=8u64 {
            for mask in 1u32..(1 << n) {
                let bad: Vec<u64> = (1..=n).filter(|p| mask & (1 << (p - 1)) != 0).collect();
                for max_runs in [1, 2, 3, 5, u32::MAX] {
                    let (end, runs) = search(n, &bad, max_runs);
                    assert!(matches!(end, BisectStep::Done { .. } | BisectStep::GiveUp));
                    assert!(runs <= max_runs, "n {n}, bad {bad:?}: {runs} runs > {max_runs}");
                    if let BisectStep::Done { culprits } = &end {
                        assert!(culprits.iter().all(|c| bad.contains(c)), "a culprit that is not bad: {culprits:?} of {bad:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn with_enough_runs_a_single_bad_item_is_always_found() {
        for n in 2..=8u64 {
            for bad in 1..=n {
                let (end, _) = search(n, &[bad], u32::MAX);
                assert_eq!(end, BisectStep::Done { culprits: vec![bad] }, "n {n}");
            }
        }
    }
}
