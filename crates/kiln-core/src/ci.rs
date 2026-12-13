//! Judging CI results and failed logs for the integration PR.
//! Ported from the `integrate` runbook: step 5.4 (the local failure grep), 6.1 (the required
//! checks), 6.3 (the judgment of the list, in order) and "A failed check".

use crate::gates::CheckLine;
use regex::Regex;
use std::sync::LazyLock;

/// Minutes of patience for a pending check, counted from the PR's creation or the re-run's start.
pub const CI_PATIENCE_MINUTES: u32 = 120;
/// Waits of a minute each for a required check that is not listed, before "CI did not start".
pub const MISSING_CHECK_WAITS: u32 = 10;
/// The most lines quoted from a log.
pub const MAX_LINES: usize = 40;
/// The most infrastructure or batch lines quoted from a failed run's log.
const MAX_RUN_LINES: usize = 20;

// The runbook's grep patterns, verbatim (the `grep -E` alternations; the regex crate reads these
// the same way, line by line).
static LOCAL_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"test result: FAILED|FAILED \(|✘|Error: expect|^[[:space:]]*[1-9][0-9]* (failed|flaky)|error\[E[0-9]+\]|^[[:space:]]*--> [^ ]+\.rs:[0-9]+:[0-9]+|Diff in |Code style issues")
        .expect("the 5.4 pattern")
});
static FAILED_TEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^test .* FAILED$|^---- ").expect("the test-name pattern"));
static INFRASTRUCTURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)The runner has received a shutdown signal|lost communication with the server|Operation timed out|Connection timed out|network timeout|spurious network error|ETIMEDOUT|ECONNRESET|(HTTP|status code:?|status:) *50[0-4]|50[0-4] (Internal Server Error|Bad Gateway|Service Unavailable|Gateway Time-?out)")
        .expect("the infrastructure pattern")
});
static THE_BATCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"test result: FAILED|panicked at|error\[E[0-9]+\]|could not compile|Diff in |Code style issues|AssertionError|FAILED \(|✘|Error: expect|[1-9][0-9]* (failed|flaky)")
        .expect("the batch pattern")
});

fn matching(re: &Regex, log: &str, cap: usize) -> Vec<String> {
    log.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| re.is_match(l))
        .take(cap)
        .map(str::to_string)
        .collect()
}

/// Runbook 5.4: the lines of the two local logs that show a real failure, or `None` when none does
/// (a broken setup: the failure is not shown to be the batch's). `error[E0463]` lines are dropped
/// before the cap of 40.
pub fn local_failure(test_log: &str, format_log: &str) -> Option<Vec<String>> {
    let lines: Vec<String> = test_log
        .lines()
        .chain(format_log.lines())
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| LOCAL_FAILURE.is_match(l) && !l.contains("error[E0463]"))
        .take(MAX_LINES)
        .map(str::to_string)
        .collect();
    if lines.is_empty() { None } else { Some(lines) }
}

/// Runbook 5.4: `^test .* FAILED$` and `^---- ` lines, at most 40.
pub fn failed_test_names(log: &str) -> Vec<String> {
    matching(&FAILED_TEST, log, MAX_LINES)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedCheck {
    Red(String),
    Infrastructure { run: u64, lines: Vec<String> },
    LogNotRead,
}

/// The number after `/actions/runs/` in a check's link.
pub fn run_id_of(link: &str) -> Option<u64> {
    let rest = link.split_once("/actions/runs/")?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// "A failed check": the log of one failed run (`None` = `gh run view` failed) judged. It is an
/// infrastructure failure only when no line matches the batch pattern and at least one matches the
/// infrastructure pattern; an empty log, or one that matches neither, is RED.
pub fn classify_failed_log(log: Option<&str>, run: u64) -> FailedCheck {
    let Some(log) = log else {
        return FailedCheck::LogNotRead;
    };
    let batch = matching(&THE_BATCH, log, MAX_RUN_LINES);
    if !batch.is_empty() {
        return FailedCheck::Red(format!(
            "run {run} shows a failure of the batch:\n{}",
            batch.join("\n")
        ));
    }
    let infra = matching(&INFRASTRUCTURE, log, MAX_RUN_LINES);
    if infra.is_empty() {
        return FailedCheck::Red(format!(
            "run {run} failed and its log shows neither the batch's failure nor an infrastructure error"
        ));
    }
    FailedCheck::Infrastructure { run, lines: infra }
}

/// Whether the one re-run per batch may still be used: not already used in this run, and every
/// failed run on its first attempt. An unread attempt count (`attempts` empty) never allows it.
pub fn may_rerun(rerun_used: bool, attempts: &[u32]) -> bool {
    !rerun_used && !attempts.is_empty() && attempts.iter().all(|&a| a == 1)
}

/// The check `CI` only sums up the others: when it is the only `fail` or `cancel`, the batch is RED
/// without a log being read.
pub fn only_ci_summary_failed(lines: &[CheckLine]) -> bool {
    let mut failed = lines
        .iter()
        .filter(|l| l.bucket == "fail" || l.bucket == "cancel")
        .peekable();
    failed.peek().is_some() && failed.all(|l| l.name == "CI")
}

/// Which checks 6.1 requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Required {
    pub ci: bool,
    pub sonar: bool,
    pub documentation: bool,
}

/// 6.1: documentation is `website/`, `docs/`, any `*.md` and a `LICENSE*` file at the root. Any
/// other file requires `CI` and `SonarCloud analysis`; any `website/` file requires `Documentation`.
pub fn required_checks(changed: &[String]) -> Required {
    let is_doc = |p: &str| {
        p.starts_with("website/")
            || p.starts_with("docs/")
            || p.ends_with(".md")
            || (!p.contains('/') && p.starts_with("LICENSE"))
    };
    let product = changed.iter().any(|p| !is_doc(p));
    Required {
        ci: product,
        sonar: product,
        documentation: changed.iter().any(|p| p.starts_with("website/")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiState {
    /// Every line passes (or none is required and none is reported): go to 6.4.
    Pass,
    /// A line is pending within the patience: wait a minute and read again.
    Pending,
    /// The failed lines: take "A failed check".
    Failed(Vec<CheckLine>),
    /// A required check is not listed yet: wait a minute, count it, read again.
    NotStarted,
    /// No check line where one is expected: the read may have failed; read again (at most five times).
    ReadAgain,
    /// Stop at CI, with the reason.
    Stop(String),
}

/// Runbook 6.3, in its order. The exit status of `--watch` is not an input: it never decides.
pub fn judge_ci(
    lines: &[CheckLine],
    stderr: &str,
    required: &Required,
    minutes_waited: u32,
    rerun_used: bool,
    missing_waits: u32,
) -> CiState {
    let has = |b: &str| lines.iter().any(|l| l.bucket == b);
    if lines.is_empty() && (!stderr.contains("no checks reported") || rerun_used) {
        return CiState::ReadAgain;
    }
    if has("pending") && minutes_waited < CI_PATIENCE_MINUTES {
        return CiState::Pending;
    }
    if has("fail") || has("cancel") {
        return CiState::Failed(
            lines
                .iter()
                .filter(|l| l.bucket == "fail" || l.bucket == "cancel")
                .cloned()
                .collect(),
        );
    }
    if has("pending") {
        return CiState::Stop(format!(
            "a check is still pending after {CI_PATIENCE_MINUTES} minutes"
        ));
    }
    let listed = |name: &str| lines.iter().any(|l| l.name == name);
    let missing: Vec<&str> = [
        (required.ci, "CI"),
        (required.sonar, "SonarCloud analysis"),
        (required.documentation, "Documentation"),
    ]
    .into_iter()
    .filter(|(needed, name)| *needed && !listed(name))
    .map(|(_, name)| name)
    .collect();
    if !missing.is_empty() {
        if missing_waits < MISSING_CHECK_WAITS {
            return CiState::NotStarted;
        }
        return CiState::Stop(format!(
            "CI did not start: {} not listed after {MISSING_CHECK_WAITS} waits",
            missing.join(", ")
        ));
    }
    if let Some(odd) = lines
        .iter()
        .find(|l| l.bucket != "pass" && l.bucket != "skipping")
    {
        return CiState::Stop(format!(
            "check {} is {}, which is neither pass nor skipping",
            odd.name, odd.bucket
        ));
    }
    CiState::Pass
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPILER_AND_REFUSED: &str =
        include_str!("../tests/fixtures/ci-compiler-and-refused.log");
    const E0463: &str = include_str!("../tests/fixtures/ci-e0463.log");
    const FORMAT_DIFF: &str = include_str!("../tests/fixtures/ci-format-diff.log");
    const INFRA_RUNNER: &str = include_str!("../tests/fixtures/ci-infra-runner.log");
    const INFRA_AND_TEST: &str = include_str!("../tests/fixtures/ci-infra-and-failing-test.log");
    const INFRA_502: &str = include_str!("../tests/fixtures/ci-infra-registry-502.log");
    const NONE_REPORTED: &str = "no checks reported on the 'x' branch";

    fn l(bucket: &str, name: &str) -> CheckLine {
        CheckLine {
            bucket: bucket.into(),
            name: name.into(),
            link: format!("https://github.com/o/r/actions/runs/77/job/{name}"),
        }
    }
    fn files(f: &[&str]) -> Vec<String> {
        f.iter().map(|s| s.to_string()).collect()
    }
    fn req_all() -> Required {
        Required {
            ci: true,
            sonar: true,
            documentation: false,
        }
    }
    fn req_none() -> Required {
        Required {
            ci: false,
            sonar: false,
            documentation: false,
        }
    }
    fn all_pass() -> Vec<CheckLine> {
        vec![l("pass", "CI"), l("pass", "SonarCloud analysis")]
    }

    #[test]
    fn a_compiler_error_wins_over_a_refused_connection_in_the_same_log() {
        let got = local_failure(COMPILER_AND_REFUSED, "").expect("a real failure");
        assert!(got.iter().any(|x| x.contains("error[E0425]")));
        assert!(
            got.iter()
                .any(|x| x.contains("--> src/street/map.rs:42:13"))
        );
    }

    #[test]
    fn error_e0463_alone_is_not_a_real_failure() {
        assert_eq!(local_failure(E0463, ""), None);
    }

    #[test]
    fn only_a_format_finding_is_red() {
        let got = local_failure("all fine\n", FORMAT_DIFF).expect("a format finding");
        assert_eq!(got, vec!["Diff in /work/src/street/map.rs:10:".to_string()]);
    }

    #[test]
    fn a_clean_log_and_a_broken_setup_show_no_failure() {
        assert_eq!(
            local_failure("could not compile alone\nconnection refused\n", ""),
            None
        );
    }

    #[test]
    fn local_failure_caps_at_40_after_dropping_e0463() {
        let mut log = String::new();
        for _ in 0..30 {
            log.push_str("error[E0463]: nope\n");
        }
        for i in 0..60 {
            log.push_str(&format!("error[E0308]: mismatch {i}\n"));
        }
        let got = local_failure(&log, "").unwrap();
        assert_eq!(got.len(), 40);
        assert_eq!(got[0], "error[E0308]: mismatch 0");
    }

    #[test]
    fn local_failure_reads_playwright_and_cargo_markers() {
        for line in [
            "test result: FAILED. 1 passed; 1 failed",
            "  3 failed",
            "  1 flaky",
            "Code style issues found",
            "✘ 3 [chromium] x",
        ] {
            assert!(local_failure(line, "").is_some(), "{line}");
        }
        assert_eq!(local_failure("  0 failed\n", ""), None);
    }

    #[test]
    fn failed_test_names_caps_at_40() {
        let mut log = String::from("test ok_one ... ok\n");
        for i in 0..50 {
            log.push_str(&format!("test t{i} ... FAILED\n"));
        }
        log.push_str("---- t0 stdout ----\n");
        let got = failed_test_names(&log);
        assert_eq!(got.len(), 40);
        assert_eq!(got[0], "test t0 ... FAILED");
    }

    #[test]
    fn failed_test_names_reads_both_forms() {
        let got =
            failed_test_names("test a ... FAILED\nnoise\n---- a stdout ----\ntest b ... ok\n");
        assert_eq!(
            got,
            vec![
                "test a ... FAILED".to_string(),
                "---- a stdout ----".to_string()
            ]
        );
    }

    #[test]
    fn ci_only_failed_is_red_without_a_log() {
        assert!(only_ci_summary_failed(&[
            l("fail", "CI"),
            l("pass", "SonarCloud analysis")
        ]));
        assert!(only_ci_summary_failed(&[l("cancel", "CI")]));
        assert!(!only_ci_summary_failed(&[
            l("fail", "CI"),
            l("fail", "SonarCloud analysis")
        ]));
        assert!(!only_ci_summary_failed(&[l("pass", "CI")]));
        assert!(!only_ci_summary_failed(&[]));
    }

    #[test]
    fn a_runner_shutdown_is_infrastructure() {
        match classify_failed_log(Some(INFRA_RUNNER), 77) {
            FailedCheck::Infrastructure { run, lines } => {
                assert_eq!(run, 77);
                assert!(lines.iter().any(|x| x.contains("shutdown signal")));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_registry_502_is_infrastructure_case_insensitively() {
        assert!(matches!(
            classify_failed_log(Some(INFRA_502), 5),
            FailedCheck::Infrastructure { run: 5, .. }
        ));
        assert!(matches!(
            classify_failed_log(Some("the RUNNER HAS RECEIVED A SHUTDOWN SIGNAL"), 5),
            FailedCheck::Infrastructure { .. }
        ));
    }

    #[test]
    fn a_log_with_infrastructure_words_and_a_failing_test_is_red() {
        match classify_failed_log(Some(INFRA_AND_TEST), 77) {
            FailedCheck::Red(why) => assert!(why.contains("test result: FAILED")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_batch_pattern_is_case_sensitive() {
        assert!(matches!(
            classify_failed_log(Some("ECONNRESET\nTEST RESULT: FAILED"), 1),
            FailedCheck::Infrastructure { .. }
        ));
    }

    #[test]
    fn an_empty_log_is_red_not_infrastructure() {
        assert!(matches!(
            classify_failed_log(Some(""), 1),
            FailedCheck::Red(_)
        ));
        assert!(matches!(
            classify_failed_log(Some("something odd happened\n"), 1),
            FailedCheck::Red(_)
        ));
    }

    #[test]
    fn a_missing_log_is_log_not_read() {
        assert_eq!(classify_failed_log(None, 1), FailedCheck::LogNotRead);
    }

    #[test]
    fn a_second_infrastructure_failure_is_a_stop() {
        assert!(may_rerun(false, &[1]));
        assert!(may_rerun(false, &[1, 1]));
        // already re-run in this run
        assert!(!may_rerun(true, &[1]));
        // a failed run that is already on its second attempt
        assert!(!may_rerun(false, &[1, 2]));
        // an attempt count that could not be read is never taken as the first
        assert!(!may_rerun(false, &[]));
    }

    #[test]
    fn run_id_of_reads_the_number_after_actions_runs() {
        assert_eq!(
            run_id_of("https://github.com/o/r/actions/runs/12345/job/678"),
            Some(12345)
        );
        assert_eq!(run_id_of("https://github.com/o/r/actions/runs/9"), Some(9));
    }

    #[test]
    fn run_id_of_rejects_a_non_actions_link() {
        assert_eq!(run_id_of("https://sonarcloud.io/dashboard?id=x"), None);
        assert_eq!(run_id_of(""), None);
        assert_eq!(run_id_of("https://github.com/o/r/actions/runs/"), None);
        assert_eq!(run_id_of("https://github.com/o/r/actions/runs/abc"), None);
    }

    #[test]
    fn required_checks_docs_only() {
        let r = required_checks(&files(&[
            "docs/a.md",
            "README.md",
            "LICENSE",
            "website/index.html",
        ]));
        assert_eq!(
            r,
            Required {
                ci: false,
                sonar: false,
                documentation: true
            }
        );
        assert_eq!(
            required_checks(&files(&["docs/a.md", "LICENSE-MIT"])),
            req_none()
        );
        assert_eq!(required_checks(&[]), req_none());
    }

    #[test]
    fn required_checks_product_code() {
        assert_eq!(
            required_checks(&files(&["src/lib.rs", "docs/a.md"])),
            Required {
                ci: true,
                sonar: true,
                documentation: false
            }
        );
        assert_eq!(
            required_checks(&files(&["sub/LICENSE"])),
            Required {
                ci: true,
                sonar: true,
                documentation: false
            }
        );
    }

    #[test]
    fn required_checks_website() {
        assert_eq!(
            required_checks(&files(&["website/a.html", "src/x.rs"])),
            Required {
                ci: true,
                sonar: true,
                documentation: true
            }
        );
        assert_eq!(
            required_checks(&files(&["website/a.css"])),
            Required {
                ci: false,
                sonar: false,
                documentation: true
            }
        );
    }

    #[test]
    fn judge_ci_1_no_lines_without_no_checks_reported_is_read_again() {
        assert_eq!(
            judge_ci(&[], "boom", &req_none(), 0, false, 0),
            CiState::ReadAgain
        );
        assert_eq!(
            judge_ci(&[], "", &req_all(), 0, false, 0),
            CiState::ReadAgain
        );
    }

    #[test]
    fn judge_ci_1_no_lines_after_a_rerun_is_read_again_even_if_none_reported() {
        assert_eq!(
            judge_ci(&[], NONE_REPORTED, &req_none(), 0, true, 0),
            CiState::ReadAgain
        );
    }

    #[test]
    fn judge_ci_2_pending_within_patience_waits_even_with_a_failure_listed() {
        assert_eq!(
            judge_ci(&[l("pending", "CI")], "", &req_all(), 119, false, 0),
            CiState::Pending
        );
        let mixed = vec![l("fail", "build"), l("pending", "CI")];
        assert_eq!(
            judge_ci(&mixed, "", &req_all(), 5, false, 0),
            CiState::Pending
        );
    }

    #[test]
    fn judge_ci_3_fail_or_cancel_is_failed_with_those_lines() {
        let lines = vec![l("pass", "CI"), l("cancel", "build"), l("fail", "lint")];
        match judge_ci(&lines, "", &req_all(), 0, false, 0) {
            CiState::Failed(f) => assert_eq!(f, vec![l("cancel", "build"), l("fail", "lint")]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn judge_ci_3_a_failure_wins_over_a_pending_past_the_patience() {
        let lines = vec![l("fail", "build"), l("pending", "CI")];
        assert!(matches!(
            judge_ci(&lines, "", &req_all(), 120, false, 0),
            CiState::Failed(_)
        ));
    }

    #[test]
    fn judge_ci_4_pending_past_120_minutes_is_a_stop() {
        match judge_ci(
            &[l("pending", "CI"), l("pass", "SonarCloud analysis")],
            "",
            &req_all(),
            120,
            false,
            0,
        ) {
            CiState::Stop(why) => assert!(why.contains("pending")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn judge_ci_5_a_missing_required_check_waits_then_stops_after_ten_waits() {
        let only_ci = vec![l("pass", "CI")];
        assert_eq!(
            judge_ci(&only_ci, "", &req_all(), 0, false, 0),
            CiState::NotStarted
        );
        assert_eq!(
            judge_ci(&only_ci, "", &req_all(), 0, false, 9),
            CiState::NotStarted
        );
        match judge_ci(&only_ci, "", &req_all(), 0, false, 10) {
            CiState::Stop(why) => assert!(why.contains("CI did not start")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn judge_ci_5_no_checks_reported_with_one_required_waits_then_stops() {
        assert_eq!(
            judge_ci(&[], NONE_REPORTED, &req_all(), 0, false, 3),
            CiState::NotStarted
        );
        assert!(matches!(
            judge_ci(&[], NONE_REPORTED, &req_all(), 0, false, 10),
            CiState::Stop(_)
        ));
    }

    #[test]
    fn judge_ci_5_each_required_check_is_looked_for_by_name() {
        let req = Required {
            ci: true,
            sonar: true,
            documentation: true,
        };
        let lines = vec![l("pass", "CI"), l("pass", "SonarCloud analysis")];
        assert_eq!(judge_ci(&lines, "", &req, 0, false, 0), CiState::NotStarted);
        let lines = vec![
            l("pass", "CI"),
            l("pass", "SonarCloud analysis"),
            l("skipping", "Documentation"),
        ];
        assert_eq!(judge_ci(&lines, "", &req, 0, false, 0), CiState::Pass);
    }

    #[test]
    fn judge_ci_6_a_line_that_is_neither_pass_nor_skipping_is_a_stop() {
        let lines = vec![
            l("pass", "CI"),
            l("pass", "SonarCloud analysis"),
            l("weird", "SonarCloud Code Analysis"),
        ];
        assert!(matches!(
            judge_ci(&lines, "", &req_all(), 0, false, 0),
            CiState::Stop(_)
        ));
    }

    #[test]
    fn judge_ci_7_no_line_and_nothing_required_passes() {
        assert_eq!(
            judge_ci(&[], NONE_REPORTED, &req_none(), 0, false, 0),
            CiState::Pass
        );
    }

    #[test]
    fn judge_ci_8_every_line_pass_or_skipping_passes() {
        let mut lines = all_pass();
        lines.push(l("skipping", "SonarCloud Code Analysis"));
        assert_eq!(judge_ci(&lines, "", &req_all(), 0, false, 0), CiState::Pass);
    }

    #[test]
    fn a_pending_check_never_passes_by_watch_exit_status() {
        // `--watch` may end before a late check appears or finishes: only the lines decide.
        let lines = vec![l("pass", "CI"), l("pending", "SonarCloud analysis")];
        assert_eq!(
            judge_ci(&lines, "", &req_all(), 3, false, 0),
            CiState::Pending
        );
    }
}
