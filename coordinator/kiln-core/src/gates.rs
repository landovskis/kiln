//! The per-PR gates of the merge loop: already in main, checks, conflicts, release level, approval.
//! Ported from the `factory-merge` skill, section 3, steps 1 to 5.

use crate::approval::{Approval, Wait};

/// One line of `gh pr checks`, `bucket\tname\tlink`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    pub bucket: String,
    pub name: String,
    pub link: String,
}

/// Reads tab-separated check lines. Empty lines are skipped; a line that is not three fields
/// becomes an `unparsed line: <raw>` bucket, so that `judge_checks` cannot read it as a pass.
pub fn parse_check_lines(stdout: &str) -> Vec<CheckLine> {
    stdout
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.splitn(3, '\t').collect();
            match f[..] {
                [bucket, name, link] => CheckLine {
                    bucket: bucket.to_string(),
                    name: name.to_string(),
                    link: link.to_string(),
                },
                _ => CheckLine {
                    bucket: format!("unparsed line: {l}"),
                    name: String::new(),
                    link: String::new(),
                },
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecksVerdict {
    Failed,
    Pending,
    Passed,
    NoneDocsOnly,
    NoneNotStarted,
    Unreadable(String),
}

fn is_documentation(path: &str) -> bool {
    if path.starts_with("website/") {
        return false;
    }
    path.starts_with("docs/")
        || path.ends_with(".md")
        || (!path.contains('/') && path.starts_with("LICENSE"))
}

/// The skill's step 2, in its order. `changed_files` is `None` when the diff could not be read.
pub fn judge_checks(
    lines: &[CheckLine],
    stderr: &str,
    changed_files: Option<&[String]>,
) -> ChecksVerdict {
    let bucket = |b: &str| lines.iter().any(|l| l.bucket == b);
    if bucket("fail") || bucket("cancel") {
        return ChecksVerdict::Failed;
    }
    if bucket("pending") {
        return ChecksVerdict::Pending;
    }
    if !lines.is_empty()
        && lines
            .iter()
            .all(|l| l.bucket == "pass" || l.bucket == "skipping")
    {
        return ChecksVerdict::Passed;
    }
    if lines.is_empty() && stderr.contains("no checks reported") {
        return match changed_files {
            Some(files) if !files.is_empty() && files.iter().all(|f| is_documentation(f)) => {
                ChecksVerdict::NoneDocsOnly
            }
            Some(_) => ChecksVerdict::NoneNotStarted,
            None => ChecksVerdict::Unreadable(format!(
                "no checks reported, and the changed files could not be read: {}",
                stderr.trim()
            )),
        };
    }
    let seen: Vec<String> = lines
        .iter()
        .map(|l| format!("{}\t{}\t{}", l.bucket, l.name, l.link))
        .collect();
    ChecksVerdict::Unreadable(format!(
        "check lines: [{}]; standard error: {}",
        seen.join(" | "),
        stderr.trim()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictOutcome {
    Clean,
    Conflicts(Vec<String>),
    Unreadable(String),
}

/// Output of `batch.py conflicts` and its exit status.
pub fn parse_conflicts(stdout: &str, exit: i32) -> ConflictOutcome {
    let trimmed = stdout.trim();
    if exit == 0 && trimmed == "clean" {
        return ConflictOutcome::Clean;
    }
    if exit == 1 && !stdout.contains("Traceback") {
        let paths: Vec<String> = stdout
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if !paths.is_empty() && !paths.iter().any(|p| p == "clean") {
            return ConflictOutcome::Conflicts(paths);
        }
    }
    ConflictOutcome::Unreadable(format!("exit {exit}: {trimmed}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Patch,
    Minor,
    Major,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LevelOutcome {
    Level(Level),
    Major,
    NoneForProductCode,
    Refused(String),
    Unreadable(String),
}

/// Output of `batch.py level` and its exit status.
pub fn parse_level(stdout: &str, exit: i32) -> LevelOutcome {
    let trimmed = stdout.trim();
    if exit == 0 {
        match trimmed {
            "patch" => return LevelOutcome::Level(Level::Patch),
            "minor" => return LevelOutcome::Level(Level::Minor),
            "none" => return LevelOutcome::Level(Level::None),
            "major" => return LevelOutcome::Major,
            _ => {}
        }
    }
    if exit == 1 && !stdout.contains("Traceback") {
        let first = stdout.lines().next().unwrap_or("");
        if first.starts_with("the release level is none") {
            return LevelOutcome::NoneForProductCode;
        }
        return LevelOutcome::Refused(trimmed.to_string());
    }
    LevelOutcome::Unreadable(format!("exit {exit}: {trimmed}"))
}

/// What the reads of one PR found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFacts {
    pub number: u64,
    pub issue: Option<String>,
    pub head: String,
    pub merge_state: String,
    /// `None` when the ancestry could not be read.
    pub already_in_main: Option<bool>,
    pub checks: ChecksVerdict,
    pub conflicts: ConflictOutcome,
    pub level: LevelOutcome,
    pub approval: Approval,
}

/// What the gates decided; the string is the reason line for the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Approved {
        head: String,
        login: String,
        level: Level,
    },
    BackToImplement(String),
    HandBack(String),
    Waits(String),
    Leave(String),
}

fn wait_reason(w: &Wait) -> String {
    match w {
        Wait::NoApprovalOfThisHead => "not approved: no person's approval of this head".to_string(),
        Wait::ChangesRequested(who) => {
            format!("not approved: changes requested by {}", who.join(", "))
        }
    }
}

/// The five steps in the skill's order; the first that decides ends the PR.
pub fn gate(p: &PrFacts) -> Gate {
    let approved = matches!(p.approval, Approval::Person { .. });
    let dirty = p.merge_state == "DIRTY";

    // 1. Already in main.
    match p.already_in_main {
        Some(false) => {}
        Some(true) => return Gate::Leave("the head is already in main".to_string()),
        None => return Gate::Leave("whether the head is in main could not be read".to_string()),
    }

    // 2. Its own checks; a wait takes "Before it waits", the trial merge.
    match &p.checks {
        ChecksVerdict::Failed => return Gate::BackToImplement("a check failed".to_string()),
        ChecksVerdict::Unreadable(out) => {
            return Gate::Leave(format!("the checks could not be read: {out}"));
        }
        ChecksVerdict::Pending | ChecksVerdict::NoneNotStarted => {
            let pending = p.checks == ChecksVerdict::Pending;
            let what = if pending {
                "a check is pending"
            } else {
                "CI has not started"
            };
            return match &p.conflicts {
                ConflictOutcome::Conflicts(paths) => Gate::BackToImplement(format!(
                    "{what}, and it conflicts beyond the version line: {}",
                    paths.join(", ")
                )),
                ConflictOutcome::Unreadable(out) => Gate::Leave(format!(
                    "{what}, and the trial merge could not be read: {out}"
                )),
                ConflictOutcome::Clean if !pending && dirty && !approved => {
                    Gate::BackToImplement(format!("{what}, it is DIRTY and not approved"))
                }
                ConflictOutcome::Clean => Gate::Waits(what.to_string()),
            };
        }
        ChecksVerdict::Passed | ChecksVerdict::NoneDocsOnly => {}
    }

    // 3. Conflicts.
    match &p.conflicts {
        ConflictOutcome::Clean => {}
        ConflictOutcome::Conflicts(paths) => {
            return Gate::BackToImplement(format!(
                "it conflicts beyond the version line: {}",
                paths.join(", ")
            ));
        }
        ConflictOutcome::Unreadable(out) => {
            return Gate::Leave(format!("the trial merge could not be read: {out}"));
        }
    }

    // 4. Release level.
    let level = match &p.level {
        LevelOutcome::Level(l) => *l,
        LevelOutcome::Major => return Gate::HandBack("a major release is not batched".to_string()),
        LevelOutcome::NoneForProductCode => {
            return Gate::HandBack(
                "the release level is none, and product code needs a release level".to_string(),
            );
        }
        LevelOutcome::Refused(out) => {
            return Gate::Leave(format!("the release level was refused: {out}"));
        }
        LevelOutcome::Unreadable(out) => {
            return Gate::Leave(format!("the release level could not be read: {out}"));
        }
    };

    // 5. Approved?
    match &p.approval {
        Approval::Person { login } => Gate::Approved {
            head: p.head.clone(),
            login: login.clone(),
            level,
        },
        Approval::Waits(w) if dirty => {
            Gate::BackToImplement(format!("{}, and it is DIRTY", wait_reason(w)))
        }
        Approval::Waits(w) => Gate::Waits(wait_reason(w)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(bucket: &str) -> CheckLine {
        CheckLine {
            bucket: bucket.into(),
            name: "ci".into(),
            link: "https://x/1".into(),
        }
    }
    fn files(f: &[&str]) -> Vec<String> {
        f.iter().map(|s| s.to_string()).collect()
    }
    const NONE_REPORTED: &str = "no checks reported on the 'x' branch";

    #[test]
    fn parse_check_lines_reads_tab_separated_lines() {
        let got = parse_check_lines("pass\tbuild\thttps://a/1\nfail\ttest\thttps://a/2\n\n");
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            CheckLine {
                bucket: "pass".into(),
                name: "build".into(),
                link: "https://a/1".into()
            }
        );
        assert_eq!(got[1].bucket, "fail");
        assert_eq!(got[1].name, "test");
    }

    #[test]
    fn a_truncated_line_is_never_a_pass() {
        for raw in ["pass\n", "pass\tname\n"] {
            let lines = parse_check_lines(raw);
            assert_eq!(lines.len(), 1);
            match judge_checks(&lines, "", None) {
                ChecksVerdict::Unreadable(out) => assert!(out.contains(raw.trim_end()), "{out}"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_tab_inside_the_last_field_keeps_the_bucket() {
        let lines = parse_check_lines("fail\tname\thttps://a\tb\n");
        assert_eq!(lines[0].bucket, "fail");
        assert_eq!(judge_checks(&lines, "", None), ChecksVerdict::Failed);
    }

    #[test]
    fn an_empty_changed_file_list_is_not_docs_only() {
        assert_eq!(
            judge_checks(&[], NONE_REPORTED, Some(&[])),
            ChecksVerdict::NoneNotStarted
        );
    }

    #[test]
    fn gate_no_check_line_clean_and_unapproved_waits() {
        let p = PrFacts {
            checks: ChecksVerdict::NoneNotStarted,
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Waits(_)));
    }

    #[test]
    fn gate_no_check_line_with_conflicts_is_back_to_implement() {
        let p = PrFacts {
            checks: ChecksVerdict::NoneNotStarted,
            conflicts: ConflictOutcome::Conflicts(vec!["z.rs".into()]),
            ..facts()
        };
        match gate(&p) {
            Gate::BackToImplement(r) => assert!(r.contains("z.rs")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gate_no_check_line_with_an_unreadable_trial_merge_is_leave() {
        let p = PrFacts {
            checks: ChecksVerdict::NoneNotStarted,
            conflicts: ConflictOutcome::Unreadable("TRIAL-OUT".into()),
            ..facts()
        };
        match gate(&p) {
            Gate::Leave(r) => assert!(r.contains("TRIAL-OUT")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_line_without_tabs_is_never_a_pass() {
        let lines = parse_check_lines("something odd\n");
        assert!(matches!(
            judge_checks(&lines, "", None),
            ChecksVerdict::Unreadable(_)
        ));
    }

    #[test]
    fn judge_checks_fail_or_cancel_is_failed() {
        assert_eq!(
            judge_checks(&[line("pass"), line("fail")], "", None),
            ChecksVerdict::Failed
        );
        assert_eq!(
            judge_checks(&[line("cancel"), line("pending")], "", None),
            ChecksVerdict::Failed
        );
    }

    #[test]
    fn judge_checks_pending_is_pending() {
        assert_eq!(
            judge_checks(&[line("pass"), line("pending")], "", None),
            ChecksVerdict::Pending
        );
    }

    #[test]
    fn judge_checks_pass_and_skipping_is_passed() {
        assert_eq!(
            judge_checks(&[line("pass"), line("skipping")], "", None),
            ChecksVerdict::Passed
        );
    }

    #[test]
    fn judge_checks_an_unknown_bucket_is_unreadable_with_the_output() {
        let v = judge_checks(&[line("pass"), line("weird")], "boom", None);
        match v {
            ChecksVerdict::Unreadable(out) => {
                assert!(out.contains("weird") && out.contains("boom"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn judge_checks_nothing_and_no_report_text_is_unreadable() {
        assert!(matches!(
            judge_checks(&[], "HTTP 502", Some(&files(&["docs/a.md"]))),
            ChecksVerdict::Unreadable(_)
        ));
    }

    #[test]
    fn a_docs_only_batch_with_no_checks_goes_on() {
        let f = files(&[
            "docs/a/b.png",
            "README.md",
            "LICENSE",
            "LICENSE-MIT",
            "notes/x.md",
        ]);
        assert_eq!(
            judge_checks(&[], NONE_REPORTED, Some(&f)),
            ChecksVerdict::NoneDocsOnly
        );
    }

    #[test]
    fn website_files_are_not_docs_only() {
        let f = files(&["docs/a.md", "website/docs/b.md"]);
        assert_eq!(
            judge_checks(&[], NONE_REPORTED, Some(&f)),
            ChecksVerdict::NoneNotStarted
        );
    }

    #[test]
    fn product_code_with_no_checks_is_not_started() {
        let f = files(&["docs/a.md", "src/main.rs"]);
        assert_eq!(
            judge_checks(&[], NONE_REPORTED, Some(&f)),
            ChecksVerdict::NoneNotStarted
        );
        // a LICENSE file below the root is not the root's licence
        assert_eq!(
            judge_checks(&[], NONE_REPORTED, Some(&files(&["src/LICENSE"]))),
            ChecksVerdict::NoneNotStarted
        );
    }

    #[test]
    fn no_checks_and_an_unreadable_diff_is_unreadable() {
        assert!(matches!(
            judge_checks(&[], NONE_REPORTED, None),
            ChecksVerdict::Unreadable(_)
        ));
    }

    #[test]
    fn parse_conflicts_clean() {
        assert_eq!(parse_conflicts("clean\n", 0), ConflictOutcome::Clean);
    }

    #[test]
    fn parse_conflicts_paths() {
        assert_eq!(
            parse_conflicts("a.rs\nb/c.rs\n", 1),
            ConflictOutcome::Conflicts(vec!["a.rs".into(), "b/c.rs".into()])
        );
    }

    #[test]
    fn parse_conflicts_traceback_is_unreadable() {
        match parse_conflicts("Traceback (most recent call last):\nboom\n", 1) {
            ConflictOutcome::Unreadable(out) => assert!(out.contains("Traceback")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_conflicts_exit_2_and_odd_pairs_are_unreadable() {
        match parse_conflicts("REFUSED no such ref\n", 2) {
            ConflictOutcome::Unreadable(out) => assert!(out.contains("REFUSED")),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse_conflicts("clean", 1),
            ConflictOutcome::Unreadable(_)
        ));
        assert!(matches!(
            parse_conflicts("a.rs", 0),
            ConflictOutcome::Unreadable(_)
        ));
        assert!(matches!(
            parse_conflicts("", 1),
            ConflictOutcome::Unreadable(_)
        ));
    }

    #[test]
    fn parse_level_patch_minor_none() {
        assert_eq!(parse_level("patch\n", 0), LevelOutcome::Level(Level::Patch));
        assert_eq!(parse_level("minor\n", 0), LevelOutcome::Level(Level::Minor));
        assert_eq!(parse_level("none\n", 0), LevelOutcome::Level(Level::None));
    }

    #[test]
    fn parse_level_major() {
        assert_eq!(parse_level("major\n", 0), LevelOutcome::Major);
    }

    #[test]
    fn parse_level_none_for_product_code() {
        let out = "the release level is none, but src/a.rs is product code\nmore\n";
        assert_eq!(parse_level(out, 1), LevelOutcome::NoneForProductCode);
    }

    #[test]
    fn parse_level_other_exit_1_is_refused() {
        assert_eq!(
            parse_level("REFUSED bad body\n", 1),
            LevelOutcome::Refused("REFUSED bad body".into())
        );
    }

    #[test]
    fn parse_level_anything_else_is_unreadable() {
        assert!(matches!(
            parse_level("huge\n", 0),
            LevelOutcome::Unreadable(_)
        ));
        assert!(matches!(
            parse_level("patch\n", 2),
            LevelOutcome::Unreadable(_)
        ));
        assert!(matches!(
            parse_level("Traceback\n", 1),
            LevelOutcome::Unreadable(_)
        ));
        assert!(matches!(parse_level("", 0), LevelOutcome::Unreadable(_)));
    }

    fn person() -> Approval {
        Approval::Person {
            login: "ann".into(),
        }
    }
    fn unapproved() -> Approval {
        Approval::Waits(Wait::NoApprovalOfThisHead)
    }
    fn facts() -> PrFacts {
        PrFacts {
            number: 7,
            issue: Some("CLM-7".into()),
            head: "a".repeat(40),
            merge_state: "CLEAN".into(),
            already_in_main: Some(false),
            checks: ChecksVerdict::Passed,
            conflicts: ConflictOutcome::Clean,
            level: LevelOutcome::Level(Level::Minor),
            approval: person(),
        }
    }

    #[test]
    fn gate_head_already_in_main_is_leave() {
        let p = PrFacts {
            already_in_main: Some(true),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Leave(_)));
    }

    #[test]
    fn gate_a_failed_check_is_back_to_implement_even_when_approved() {
        let p = PrFacts {
            checks: ChecksVerdict::Failed,
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::BackToImplement(_)));
    }

    #[test]
    fn gate_a_pending_check_with_conflicts_is_back_to_implement() {
        let p = PrFacts {
            checks: ChecksVerdict::Pending,
            conflicts: ConflictOutcome::Conflicts(vec!["a.rs".into()]),
            ..facts()
        };
        match gate(&p) {
            Gate::BackToImplement(r) => assert!(r.contains("a.rs")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gate_a_pending_check_and_clean_waits() {
        let p = PrFacts {
            checks: ChecksVerdict::Pending,
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Waits(_)));
    }

    #[test]
    fn gate_a_pending_check_with_an_unreadable_trial_merge_is_leave() {
        let p = PrFacts {
            checks: ChecksVerdict::Pending,
            conflicts: ConflictOutcome::Unreadable("exit 2: REFUSED".into()),
            ..facts()
        };
        match gate(&p) {
            Gate::Leave(r) => assert!(r.contains("REFUSED")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gate_no_check_line_dirty_and_unapproved_is_back_to_implement() {
        let p = PrFacts {
            checks: ChecksVerdict::NoneNotStarted,
            merge_state: "DIRTY".into(),
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::BackToImplement(_)));
    }

    #[test]
    fn gate_no_check_line_dirty_but_approved_waits() {
        let p = PrFacts {
            checks: ChecksVerdict::NoneNotStarted,
            merge_state: "DIRTY".into(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Waits(_)));
    }

    #[test]
    fn gate_a_pending_check_dirty_and_unapproved_waits() {
        // the DIRTY rule is for "no check line" only
        let p = PrFacts {
            checks: ChecksVerdict::Pending,
            merge_state: "DIRTY".into(),
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Waits(_)));
    }

    #[test]
    fn gate_conflicts_beyond_the_version_line_go_back_approved_or_not() {
        for approval in [person(), unapproved()] {
            let p = PrFacts {
                conflicts: ConflictOutcome::Conflicts(vec!["x.rs".into()]),
                approval,
                ..facts()
            };
            match gate(&p) {
                Gate::BackToImplement(r) => assert!(r.contains("x.rs")),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn gate_major_is_hand_back_approved_or_not() {
        for approval in [person(), unapproved()] {
            let p = PrFacts {
                level: LevelOutcome::Major,
                approval,
                ..facts()
            };
            assert!(matches!(gate(&p), Gate::HandBack(_)));
        }
    }

    #[test]
    fn gate_none_for_product_code_is_hand_back() {
        let p = PrFacts {
            level: LevelOutcome::NoneForProductCode,
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::HandBack(_)));
    }

    #[test]
    fn gate_dirty_and_unapproved_is_back_to_implement() {
        let p = PrFacts {
            merge_state: "DIRTY".into(),
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::BackToImplement(_)));
    }

    #[test]
    fn gate_behind_and_unapproved_waits() {
        let p = PrFacts {
            merge_state: "BEHIND".into(),
            approval: unapproved(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Waits(_)));
    }

    #[test]
    fn gate_changes_requested_waits_and_names_who() {
        let p = PrFacts {
            approval: Approval::Waits(Wait::ChangesRequested(vec!["bob".into()])),
            ..facts()
        };
        match gate(&p) {
            Gate::Waits(r) => assert!(r.contains("bob")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gate_approved_and_clean_is_approved() {
        let p = facts();
        assert_eq!(
            gate(&p),
            Gate::Approved {
                head: "a".repeat(40),
                login: "ann".into(),
                level: Level::Minor
            }
        );
    }

    #[test]
    fn gate_behind_and_approved_is_approved() {
        let p = PrFacts {
            merge_state: "BEHIND".into(),
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Approved { .. }));
    }

    #[test]
    fn gate_every_unreadable_is_leave_with_the_output() {
        let cases = [
            PrFacts {
                already_in_main: None,
                ..facts()
            },
            PrFacts {
                checks: ChecksVerdict::Unreadable("CHK-OUT".into()),
                ..facts()
            },
            PrFacts {
                conflicts: ConflictOutcome::Unreadable("CONF-OUT".into()),
                ..facts()
            },
            PrFacts {
                level: LevelOutcome::Unreadable("LVL-OUT".into()),
                ..facts()
            },
            PrFacts {
                level: LevelOutcome::Refused("REF-OUT".into()),
                ..facts()
            },
        ];
        let needles = ["in main", "CHK-OUT", "CONF-OUT", "LVL-OUT", "REF-OUT"];
        for (p, needle) in cases.iter().zip(needles) {
            match gate(p) {
                Gate::Leave(r) => assert!(r.contains(needle), "{r}"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn gate_the_first_step_that_decides_wins() {
        // in main beats a failed check; a failed check beats a major level
        let p = PrFacts {
            already_in_main: Some(true),
            checks: ChecksVerdict::Failed,
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::Leave(_)));
        let p = PrFacts {
            checks: ChecksVerdict::Failed,
            level: LevelOutcome::Major,
            ..facts()
        };
        assert!(matches!(gate(&p), Gate::BackToImplement(_)));
    }
}
