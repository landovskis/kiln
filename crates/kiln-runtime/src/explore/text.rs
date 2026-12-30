//! The exploratory loop's record texts. Pure: no I/O. Each record's first line is a header `kiln_core::record::parse_record` reads;
//! the tests read every text back through it.

use kiln_core::record::StopReason;

use crate::config::ExploreConfig;

/// The `run started` record: the build's `main` sha and the limits the run goes by.
pub fn run_started(cfg: &ExploreConfig, sha: &str) -> String {
    format!(
        "**Factory \u{b7} run started** `{sha}`\n\nLimits: {} turns, {} minutes of exploring, {} minutes of crawling, {} candidates, {} bugs.\n",
        cfg.max_turns, cfg.max_minutes, cfg.crawl_minutes, cfg.max_candidates, cfg.max_bugs
    )
}

/// What a run came to, as far as its records say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunStats {
    pub filed: u32,
    pub left_out: u32,
}

/// The `run finished` record: why the run stopped, then its figures.
pub fn run_finished(reason: StopReason, stats: RunStats) -> String {
    format!("**Factory \u{b7} run finished** {}\n\nFiled {} bugs; left out {} for the bug limit.\n", reason.phrase(), stats.filed, stats.left_out)
}

/// The first line of the comment that pauses the loop; it is not a record, and the pass looks for it to post it once.
pub const PAUSE_HEAD: &str = "Exploratory runs are paused";

/// The comment that pauses the loop after `failed` runs in a row, mentioning the owner (the notifier adds the mention).
pub fn pause_comment(failed: u32) -> String {
    format!("{PAUSE_HEAD}: the last {failed} runs failed. Comment `resume` here, as a trusted person, to start them again.")
}

/// Whether a comment's text is the word that lifts the pause.
pub fn is_resume(body: &str) -> bool {
    body.trim().eq_ignore_ascii_case("resume")
}

/// The title of a day's run item.
pub fn run_title(date: &str) -> String {
    format!("Exploratory run {date}")
}

/// What the run item says of itself, for a person who opens it.
pub const RUN_DESCRIPTION: &str = "A run of Kiln's exploratory testing. It is made in Done so that no loop works on it; its comments are the run's record, and the bugs it found are related to it.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::explore::testkit::settings;
    use kiln_core::record::{Comment, RecordKind, parse_record};

    fn read(body: String) -> Option<RecordKind> {
        parse_record(&Comment { id: "c".into(), author: "kiln".into(), created_at: 1, body }).map(|r| r.kind)
    }

    #[test]
    fn the_started_record_reads_back_with_the_sha_and_names_the_limits() {
        let text = run_started(&settings(true), "abc123");
        assert_eq!(read(text.clone()), Some(RecordKind::RunStarted { sha: "abc123".into() }));
        assert!(text.contains("60 turns, 30 minutes of exploring, 10 minutes of crawling, 10 candidates, 5 bugs"), "{text}");
    }

    #[test]
    fn the_finished_record_reads_back_with_every_reason() {
        for reason in [
            StopReason::Finished,
            StopReason::TurnLimit,
            StopReason::TimeLimit,
            StopReason::BugLimit,
            StopReason::CostCap,
            StopReason::CrawlFailed,
            StopReason::Interrupted,
        ] {
            assert_eq!(read(run_finished(reason, RunStats::default())), Some(RecordKind::RunFinished { reason }), "{reason:?}");
        }
        assert!(run_finished(StopReason::BugLimit, RunStats { filed: 5, left_out: 2 }).contains("Filed 5 bugs; left out 2"));
    }

    #[test]
    fn the_pause_comment_is_no_record_and_names_the_way_back() {
        let text = pause_comment(3);
        assert!(read(text.clone()).is_none());
        assert!(text.starts_with(PAUSE_HEAD) && text.contains("last 3 runs") && text.contains("`resume`"), "{text}");
    }

    #[test]
    fn only_the_word_resume_lifts_the_pause() {
        for yes in ["resume", " Resume \n", "RESUME"] {
            assert!(is_resume(yes), "{yes:?}");
        }
        for no in ["", "please resume", "resume now", "do not resume", "resumed"] {
            assert!(!is_resume(no), "{no:?}");
        }
    }

    #[test]
    fn a_run_is_titled_by_its_date() {
        assert_eq!(run_title("2026-12-30"), "Exploratory run 2026-12-30");
    }
}
