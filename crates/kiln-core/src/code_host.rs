//! The code host: where a repository's pull requests, their reviews and checks, and its CI runs live.
//!
//! Each loop asks only for the part it uses: a branch's factory PRs and the open ones (placement and the queue), the
//! merge runbook's reads, and what the merge station reads and does about one PR. [`CodeHost`] is all of them at once,
//! for a type that implements a whole host. The `kiln` crate implements the parts for today's host, and its tests
//! use fakes of each part. Pushing and other git work is not the host's: it goes through git.

use crate::approval::Review;
use crate::facts::PrFacts;
use crate::tracker::SourceError;

/// One line of `gh pr checks`, `bucket\tname\tlink`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    pub bucket: String,
    pub name: String,
    pub link: String,
}

/// Everything Kiln asks of a code host. Implemented for every type that has each part.
pub trait CodeHost: PrSource + OpenPrs + BranchHasPr + PrReads + PrHost {}

impl<T> CodeHost for T where T: PrSource + OpenPrs + BranchHasPr + PrReads + PrHost {}

/// What the code host knows of a branch's factory PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPrs {
    /// The factory PR of the branch: the open one if there is one.
    pub pr: Option<PrFacts>,
    /// Whether a factory PR of the branch was merged.
    pub merged: bool,
}

pub trait PrSource {
    /// Both answers for the branch, from one read.
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError>;
}

pub trait OpenPrs {
    /// The open PRs of the repository whose head is a work item's branch and whose author is a Bot.
    fn open_factory_prs(&self) -> Result<u32, SourceError>;
}

/// Whether a PR, of any author and any state, has the branch as its head.
pub trait BranchHasPr {
    fn has_pr(&self, branch: &str) -> Result<bool, SourceError>;
}

/// A PR's state, draft flag, base, head and merge state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrState {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub is_draft: bool,
    pub base: String,
    /// The full head sha.
    pub head: String,
    /// `mergeStateStatus`: `CLEAN`, `UNKNOWN`, `BEHIND`, ...
    pub merge_state: String,
}

/// One CI run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub id: u64,
    pub status: String,
    /// `None` while the run has none.
    pub conclusion: Option<String>,
    /// The commit the run is of.
    pub head_sha: String,
    pub url: String,
}

/// A PR as the merge runbook's step 9 reads it: its state, head, whether it comes from a fork, and its branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBranch {
    pub state: String,
    pub head: String,
    pub cross_repo: bool,
    pub branch: String,
}

/// What the merge runbook's step 8 reads after the merge: the PR's state and merge commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRead {
    /// `MERGED`, `OPEN`, ...
    pub state: String,
    /// `None` while the PR has no merge commit (the runbook's `null`).
    pub merge_commit: Option<String>,
}

/// The integration PR as the merge runbook's **Resume** item 1 reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationPr {
    /// The author's type: `Bot` for the PRs the factory's own identity opened.
    pub user_type: String,
    /// `open` or `closed`.
    pub state: String,
    pub draft: bool,
    pub base: String,
    /// `head.repo.full_name`: a fork's is not the repository's.
    pub head_repo: String,
    pub head_ref: String,
    pub head_sha: String,
    /// `created_at`, seconds since the epoch: CI patience counts from it.
    pub created_at: i64,
}

/// The merge runbook's reads. Failures are texts: a read that failed, was cut off or came
/// back unreadable is an `Err`, never an empty answer. The one empty `Ok` that means something is
/// `failed_log`: a log that was read and holds nothing (the runbook judges that RED).
pub trait PrReads {
    /// Steps 3.1, 6.4, 7.3 and 7.4: state, draft flag, base, head and `mergeStateStatus`.
    fn pr_view(&self, pr: u64) -> Result<PrState, String>;
    fn pr_body(&self, pr: u64) -> Result<String, String>;
    /// Steps 7.3 and 7.4: every review of the PR, every page.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, String>;
    /// Step 7.4: the login of a PR's author, which no approval of its own can count.
    fn pr_author(&self, pr: u64) -> Result<String, String>;
    /// Step 6.2: the check lines and what the host said beside them (such as `no checks reported`), however the
    /// read ended; an answer that is not a list of checks is an `Err`.
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String>;
    /// Step 7.1: the newest post-merge CI run of the base branch.
    fn postsubmit_latest(&self) -> Result<RunSummary, String>;
    /// The log of a run's failed jobs. `Err` is the runbook's `log not read`.
    fn failed_log(&self, run: u64) -> Result<String, String>;
    /// Which attempt of the run this is.
    fn run_attempt(&self, run: u64) -> Result<u32, String>;
    /// Step 8: the state and merge commit of the integration PR.
    fn merge_read(&self, pr: u64) -> Result<MergeRead, String>;
    /// Step 9: an included PR's state, head, whether it is from a fork, and its branch.
    fn pr_branch(&self, pr: u64) -> Result<PrBranch, String>;
    /// **Resume** item 1: the integration PR. A field
    /// that is missing or null (a deleted fork's repository), a time that does not parse or a
    /// failed or cut-off read is an `Err`, never a PR that happens to look right.
    fn integration_pr(&self, pr: u64) -> Result<IntegrationPr, String>;
}

/// What the merge station reads about one PR, and its one write: re-running a run's failed jobs.
pub trait PrHost {
    fn pr_view(&self, pr: u64) -> Result<PrState, String>;
    /// The check lines, and what the host said beside them.
    fn check_lines(&self, pr: u64) -> Result<(Vec<CheckLine>, String), String>;
    /// The files the PR changes.
    fn changed_files(&self, pr: u64) -> Result<Vec<String>, String>;
    fn failed_log(&self, run: u64) -> Result<String, String>;
    fn run_attempt(&self, run: u64) -> Result<u32, String>;
    /// Runs the run's failed jobs again.
    fn rerun_failed(&self, run: u64) -> Result<(), String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A code host held in memory: one open PR, #7, on `abc-1`; every write recorded.
    #[derive(Default)]
    struct Memory {
        reruns: RefCell<Vec<u64>>,
    }

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn pr_state() -> PrState {
        PrState { state: "OPEN".into(), is_draft: false, base: "main".into(), head: HEAD.into(), merge_state: "CLEAN".into() }
    }

    impl PrSource for Memory {
        fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
            let pr = (branch == "abc-1").then(|| PrFacts { number: 7, open: true, head: HEAD.into() });
            Ok(BranchPrs { pr, merged: false })
        }
    }
    impl OpenPrs for Memory {
        fn open_factory_prs(&self) -> Result<u32, SourceError> {
            Ok(1)
        }
    }
    impl BranchHasPr for Memory {
        fn has_pr(&self, branch: &str) -> Result<bool, SourceError> {
            Ok(branch == "abc-1")
        }
    }
    impl PrReads for Memory {
        fn pr_view(&self, _pr: u64) -> Result<PrState, String> {
            Ok(pr_state())
        }
        fn pr_body(&self, _pr: u64) -> Result<String, String> {
            Ok("Release: patch".into())
        }
        fn reviews(&self, _pr: u64) -> Result<Vec<Review>, String> {
            Ok(Vec::new())
        }
        fn pr_author(&self, _pr: u64) -> Result<String, String> {
            Ok("factory[bot]".into())
        }
        fn check_lines(&self, _pr: u64) -> Result<(Vec<CheckLine>, String), String> {
            Ok((vec![CheckLine { bucket: "pass".into(), name: "CI".into(), link: String::new() }], String::new()))
        }
        fn postsubmit_latest(&self) -> Result<RunSummary, String> {
            Ok(RunSummary { id: 1, status: "completed".into(), conclusion: Some("success".into()), head_sha: HEAD.into(), url: String::new() })
        }
        fn failed_log(&self, _run: u64) -> Result<String, String> {
            Ok(String::new())
        }
        fn run_attempt(&self, _run: u64) -> Result<u32, String> {
            Ok(1)
        }
        fn merge_read(&self, _pr: u64) -> Result<MergeRead, String> {
            Ok(MergeRead { state: "OPEN".into(), merge_commit: None })
        }
        fn pr_branch(&self, _pr: u64) -> Result<PrBranch, String> {
            Ok(PrBranch { state: "OPEN".into(), head: HEAD.into(), cross_repo: false, branch: "abc-1".into() })
        }
        fn integration_pr(&self, pr: u64) -> Result<IntegrationPr, String> {
            Err(format!("#{pr} is not an integration PR"))
        }
    }
    impl PrHost for Memory {
        fn pr_view(&self, _pr: u64) -> Result<PrState, String> {
            Ok(pr_state())
        }
        fn check_lines(&self, _pr: u64) -> Result<(Vec<CheckLine>, String), String> {
            Ok((Vec::new(), "no checks reported".into()))
        }
        fn changed_files(&self, _pr: u64) -> Result<Vec<String>, String> {
            Ok(vec!["src/lib.rs".into()])
        }
        fn failed_log(&self, _run: u64) -> Result<String, String> {
            Ok(String::new())
        }
        fn run_attempt(&self, _run: u64) -> Result<u32, String> {
            Ok(1)
        }
        fn rerun_failed(&self, run: u64) -> Result<(), String> {
            self.reruns.borrow_mut().push(run);
            Ok(())
        }
    }

    #[test]
    fn whatever_has_every_part_of_a_code_host_is_a_code_host() {
        let host: &dyn CodeHost = &Memory::default();
        assert_eq!(host.prs_for_branch("abc-1").unwrap().pr.map(|p| p.number), Some(7));
        assert_eq!(host.open_factory_prs().unwrap(), 1);
        assert!(!host.has_pr("abc-2").unwrap());
        assert_eq!(host.pr_body(7).unwrap(), "Release: patch");
        assert_eq!(host.changed_files(7).unwrap(), ["src/lib.rs"]);
    }

    #[test]
    fn a_loop_asks_only_for_the_part_it_uses() {
        fn rerun_if_failed(host: &dyn PrHost, run: u64) -> Result<(), String> {
            if host.failed_log(run)?.is_empty() { host.rerun_failed(run) } else { Ok(()) }
        }
        let memory = Memory::default();
        let host: &dyn CodeHost = &memory;
        rerun_if_failed(host, 41).unwrap();
        assert_eq!(*memory.reruns.borrow(), [41]);
    }

    #[test]
    fn a_branch_with_no_pr_has_neither_an_open_nor_a_merged_one() {
        let none = Memory::default().prs_for_branch("abc-9").unwrap();
        assert_eq!(none, BranchPrs { pr: None, merged: false });
    }
}
