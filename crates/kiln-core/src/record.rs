//! The factory's `**Factory · <record>**` comments.

/// A Linear comment, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub author: String,
    /// Milliseconds since the Unix epoch; records are ordered by it.
    pub created_at: i64,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Code,
    Docs,
    Tests,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Findings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordKind {
    TriageFeasible {
        flow: Flow,
    },
    Plan,
    Red {
        sha: String,
    },
    Green {
        sha: String,
        fixes_rejection: Vec<u32>,
    },
    Docs {
        sha: String,
    },
    Tests {
        sha: String,
    },
    Review {
        k: u32,
        verdict: Verdict,
        sha: String,
    },
    Pr {
        url: String,
    },
    /// An empty `sha` means the header carried no valid sha; it still counts, since it only stops.
    Judging {
        sha: String,
    },
    JudgingVoid {
        sha: String,
    },
    Accepted {
        sha: String,
    },
    Rejected {
        k: u32,
        sha: String,
    },
    /// An empty `sha` means the header carried no valid sha; it still counts, since it only stops.
    Deferred {
        sha: String,
    },
    Merged {
        url: String,
        sha: String,
    },
    Deployed {
        url: String,
    },
    HandedBack {
        station: String,
    },
    /// A reminder that the work item still waits in `state`.
    Reminder {
        state: String,
    },
    /// The guided walkthrough posted on the PR for the head `sha`.
    Walkthrough {
        sha: String,
    },
    /// The Urgent work item filed after this item's deploy failed.
    DeployFix {
        fix: String,
    },
    /// A feature work item's request, copied from its description once.
    Request,
    /// The questions of round `round`, numbered in the body.
    Questions {
        round: u32,
    },
    /// The station's answer that nothing is missing.
    Ready,
    /// A draft of the PRD.
    Prd {
        draft: u32,
    },
    /// A draft of the specification.
    Spec {
        draft: u32,
    },
    /// Review `k` of PRD draft `draft`.
    PrdReview {
        draft: u32,
        k: u32,
        verdict: Verdict,
    },
    /// Review `k` of specification draft `draft`.
    SpecReview {
        draft: u32,
        k: u32,
        verdict: Verdict,
    },
    /// A draft of the tasks the approved specification is to be split into; none of them exists yet.
    BreakdownDraft {
        draft: u32,
    },
    /// Review `k` of breakdown draft `draft`.
    BreakdownReview {
        draft: u32,
        k: u32,
        verdict: Verdict,
    },
    /// The identifiers of the tasks made from the specification, one per line.
    Breakdown {
        tasks: Vec<String>,
    },
    /// Posted on a task: the feature work item it was made for.
    Task {
        feature: String,
    },
    /// An exploratory run began on the build of `main` at `sha`.
    RunStarted {
        sha: String,
    },
    /// What the crawl saw.
    Crawl,
    /// The candidate bugs the explore station returned. `stopped` is `Finished` when the station ended on its own, and the limit
    /// (`TurnLimit` or `TimeLimit`) when it was cut.
    Explore {
        stopped: StopReason,
    },
    /// Each candidate's replay verdict.
    Replay,
    /// Which reproduced bugs are new: `selected` are to be filed and `left_out` were over the limit.
    Dedupe {
        selected: u32,
        left_out: u32,
    },
    /// A bug an exploratory run filed: its fingerprint (`v1:<hex>`) and the steps that show it.
    Bug {
        fp: String,
    },
    /// An exploratory run ended, and why.
    RunFinished {
        reason: StopReason,
    },
}

/// Why an exploratory run ended. Every one is a normal end: nothing is handed back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Finished,
    TurnLimit,
    TimeLimit,
    BugLimit,
    CostCap,
    CrawlFailed,
    Interrupted,
}

impl StopReason {
    /// The words a `run finished` header carries.
    pub fn phrase(self) -> &'static str {
        match self {
            StopReason::Finished => "finished",
            StopReason::TurnLimit => "turn limit",
            StopReason::TimeLimit => "time limit",
            StopReason::BugLimit => "bug limit",
            StopReason::CostCap => "cost cap",
            StopReason::CrawlFailed => "crawl failed",
            StopReason::Interrupted => "interrupted",
        }
    }

    pub fn parse(s: &str) -> Option<StopReason> {
        [
            StopReason::Finished,
            StopReason::TurnLimit,
            StopReason::TimeLimit,
            StopReason::BugLimit,
            StopReason::CostCap,
            StopReason::CrawlFailed,
            StopReason::Interrupted,
        ]
        .into_iter()
        .find(|r| r.phrase() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub comment_id: String,
    pub author: String,
    /// Milliseconds since the Unix epoch; records are ordered by it.
    pub created_at: i64,
    pub kind: RecordKind,
}

const HEADER_START: &str = "**Factory \u{b7} ";

/// Reads a comment as a record, from its first line only. Anything that is
/// not exactly a header of the table in the factory's README gives `None`.
pub fn parse_record(c: &Comment) -> Option<Record> {
    let mut lines = c.body.lines();
    let first = lines.next()?.trim_end();
    let rest = first.strip_prefix(HEADER_START)?;
    let (name, tail) = rest.split_once("**")?;
    let tail = tail.trim();

    let kind = match name {
        "triage: feasible" => RecordKind::TriageFeasible { flow: flow_of(lines.find(|l| !l.trim().is_empty())) },
        "plan" => RecordKind::Plan,
        "red" => RecordKind::Red { sha: sha(tail)? },
        "green" => RecordKind::Green { sha: sha(tail)?, fixes_rejection: fixes_rejection(lines) },
        "docs" => RecordKind::Docs { sha: sha(tail)? },
        "tests" => RecordKind::Tests { sha: sha(tail)? },
        "walkthrough" => RecordKind::Walkthrough { sha: sha(tail)? },
        "PR" => RecordKind::Pr { url: url_first(tail)?.0 },
        "judging" => RecordKind::Judging { sha: sha(tail).unwrap_or_default() },
        "judging void" => RecordKind::JudgingVoid { sha: sha(tail)? },
        "accepted" => RecordKind::Accepted { sha: sha(tail)? },
        "deferred" => RecordKind::Deferred { sha: sha(tail).unwrap_or_default() },
        "merged" => {
            let (url, after) = url_first(tail)?;
            let sha_word = after.split_whitespace().find(|w| w.starts_with('`'))?;
            RecordKind::Merged { url, sha: sha(sha_word)? }
        }
        "deployed" => RecordKind::Deployed { url: url_first(tail)?.0 },
        "handed back" => {
            let station = tail.strip_prefix('(')?.strip_suffix(')')?;
            if station.is_empty() {
                return None;
            }
            RecordKind::HandedBack { station: station.to_string() }
        }
        "deploy-fix" => RecordKind::DeployFix { fix: tail.split_whitespace().next()?.to_string() },
        "request" => RecordKind::Request,
        "ready" => RecordKind::Ready,
        "questions" => RecordKind::Questions { round: numbered(tail, "round")? },
        "prd" => RecordKind::Prd { draft: numbered(tail, "draft")? },
        "spec" => RecordKind::Spec { draft: numbered(tail, "draft")? },
        "prd review" => {
            let (draft, k, verdict) = draft_review(tail)?;
            RecordKind::PrdReview { draft, k, verdict }
        }
        "spec review" => {
            let (draft, k, verdict) = draft_review(tail)?;
            RecordKind::SpecReview { draft, k, verdict }
        }
        "breakdown draft" => RecordKind::BreakdownDraft { draft: numbered(tail, "draft")? },
        "breakdown review" => {
            let (draft, k, verdict) = draft_review(tail)?;
            RecordKind::BreakdownReview { draft, k, verdict }
        }
        "breakdown" => {
            let tasks: Vec<String> = lines.map(str::trim).skip_while(|l| l.is_empty()).map_while(identifier).map(str::to_string).collect();
            if tasks.is_empty() {
                return None;
            }
            RecordKind::Breakdown { tasks }
        }
        "task" => RecordKind::Task { feature: identifier(tail)?.to_string() },
        "run started" => RecordKind::RunStarted { sha: sha(tail)? },
        "crawl" => RecordKind::Crawl,
        "explore" => RecordKind::Explore { stopped: explore_stop(tail)? },
        "replay" => RecordKind::Replay,
        "dedupe" => {
            let (selected, left_out) = tail.strip_prefix("selected ")?.split_once(", left out ")?;
            RecordKind::Dedupe { selected: number(selected)?, left_out: number(left_out)? }
        }
        "bug" => RecordKind::Bug { fp: fingerprint(tail)? },
        "run finished" => RecordKind::RunFinished { reason: StopReason::parse(tail)? },
        "reminder" => {
            let state = tail.strip_prefix('(')?.strip_suffix(')')?;
            if state.is_empty() {
                return None;
            }
            RecordKind::Reminder { state: state.to_string() }
        }
        _ => {
            if let Some(k) = name.strip_prefix("rejected ") {
                RecordKind::Rejected { k: number(k)?, sha: sha(tail)? }
            } else {
                let r = name.strip_prefix("review ")?;
                let (k, verdict) = r.split_once(": ")?;
                let verdict = match verdict {
                    "pass" => Verdict::Pass,
                    "findings" => Verdict::Findings,
                    _ => return None,
                };
                RecordKind::Review { k: number(k)?, verdict, sha: sha(tail)? }
            }
        }
    };

    Some(Record { comment_id: c.id.clone(), author: c.author.clone(), created_at: c.created_at, kind })
}

/// A record without a `Flow:` line is `code`, as the factory's README says.
fn flow_of(line: Option<&str>) -> Flow {
    match line.map(str::trim) {
        Some("Flow: docs") => Flow::Docs,
        Some("Flow: tests") => Flow::Tests,
        _ => Flow::Code,
    }
}

/// The `Fixes rejection: <k>` lines directly under the header; the first
/// other non-blank line ends them.
fn fixes_rejection<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<u32> {
    lines.map(str::trim).filter(|l| !l.is_empty()).map_while(|l| number(l.strip_prefix("Fixes rejection: ")?)).collect()
}

/// `(<word> N)`, the whole of a header's tail.
fn numbered(tail: &str, word: &str) -> Option<u32> {
    word_number(tail.strip_prefix('(')?.strip_suffix(')')?, word)
}

/// `<word> N`.
fn word_number(s: &str, word: &str) -> Option<u32> {
    number(s.strip_prefix(word)?.strip_prefix(' ')?)
}

/// `(draft N) k: pass` or `(draft N) k: findings`, the whole of a review header's tail.
fn draft_review(tail: &str) -> Option<(u32, u32, Verdict)> {
    let (draft, rest) = tail.strip_prefix('(')?.split_once(") ")?;
    let (k, verdict) = rest.split_once(": ")?;
    let verdict = match verdict {
        "pass" => Verdict::Pass,
        "findings" => Verdict::Findings,
        _ => return None,
    };
    Some((word_number(draft, "draft")?, number(k)?, verdict))
}

/// The tail of an `explore` header: nothing, or the limit that cut the station.
fn explore_stop(tail: &str) -> Option<StopReason> {
    match tail {
        "" => Some(StopReason::Finished),
        _ => StopReason::parse(tail).filter(|r| matches!(r, StopReason::TurnLimit | StopReason::TimeLimit)),
    }
}

/// `fp: v1:<hex>`, the whole of a `bug` header's tail: a versioned fingerprint of lower-case hex.
fn fingerprint(tail: &str) -> Option<String> {
    let fp = tail.strip_prefix("fp: ")?;
    let (version, hex) = fp.split_once(':')?;
    let digits = version.strip_prefix('v')?;
    if number(digits).is_none() || hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    Some(fp.to_string())
}

/// A line that is one work item identifier alone, such as `CLM-12`.
fn identifier(line: &str) -> Option<&str> {
    let (team, n) = line.split_once('-')?;
    (!team.is_empty() && team.bytes().all(|b| b.is_ascii_alphanumeric()) && number(n).is_some()).then_some(line)
}

fn number(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// A sha in backticks, the only thing on the rest of the line.
fn sha(s: &str) -> Option<String> {
    let inner = s.strip_prefix('`')?.strip_suffix('`')?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(inner.to_string())
}

/// The first whitespace-delimited token, which must be an http(s) URL, and
/// what follows it; the agents add trailing words after the URL.
fn url_first(s: &str) -> Option<(String, &str)> {
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    let (url, after) = s.split_at(end);
    let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    if host.is_empty() {
        return None;
    }
    Some((url.to_string(), after))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> Option<RecordKind> {
        parse_record(&Comment { id: "c1".into(), author: "bot".into(), created_at: 7, body: body.into() }).map(|r| r.kind)
    }

    fn s(x: &str) -> String {
        x.to_string()
    }

    #[test]
    fn the_exploratory_run_headers_parse() {
        assert_eq!(parse("**Factory \u{b7} run started** `abc123`\nlimits"), Some(RecordKind::RunStarted { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} crawl**\nobservations"), Some(RecordKind::Crawl));
        assert_eq!(parse("**Factory \u{b7} explore**\n[]"), Some(RecordKind::Explore { stopped: StopReason::Finished }));
        assert_eq!(parse("**Factory \u{b7} explore** turn limit\n[]"), Some(RecordKind::Explore { stopped: StopReason::TurnLimit }));
        assert_eq!(parse("**Factory \u{b7} explore** time limit"), Some(RecordKind::Explore { stopped: StopReason::TimeLimit }));
        assert_eq!(parse("**Factory \u{b7} dedupe** selected 3, left out 1"), Some(RecordKind::Dedupe { selected: 3, left_out: 1 }));
        assert_eq!(parse("**Factory \u{b7} replay**\nverdicts"), Some(RecordKind::Replay));
        assert_eq!(parse("**Factory \u{b7} bug** fp: v1:0a1b2c\nsteps"), Some(RecordKind::Bug { fp: s("v1:0a1b2c") }));
        for (phrase, reason) in [
            ("finished", StopReason::Finished),
            ("turn limit", StopReason::TurnLimit),
            ("time limit", StopReason::TimeLimit),
            ("bug limit", StopReason::BugLimit),
            ("cost cap", StopReason::CostCap),
            ("crawl failed", StopReason::CrawlFailed),
            ("interrupted", StopReason::Interrupted),
        ] {
            assert_eq!(parse(&format!("**Factory \u{b7} run finished** {phrase}")), Some(RecordKind::RunFinished { reason }), "{phrase}");
            assert_eq!(reason.phrase(), phrase);
        }
    }

    #[test]
    fn a_malformed_exploratory_header_is_not_a_record() {
        for body in [
            "**Factory \u{b7} run started**",
            "**Factory \u{b7} run started** abc123",
            "**Factory \u{b7} run started** `xyz`",
            "**Factory \u{b7} bug**",
            "**Factory \u{b7} bug** v1:0a1b2c",
            "**Factory \u{b7} bug** fp: 0a1b2c",
            "**Factory \u{b7} bug** fp: v1:",
            "**Factory \u{b7} bug** fp: v:0a",
            "**Factory \u{b7} bug** fp: v1:ZZ",
            "**Factory \u{b7} run finished**",
            "**Factory \u{b7} run finished** done",
            "**Factory \u{b7} explore** cost cap",
            "**Factory \u{b7} explore** finished",
            "**Factory \u{b7} dedupe**",
            "**Factory \u{b7} dedupe** selected 3",
            "**Factory \u{b7} dedupe** selected x, left out 1",
            "**Factory \u{b7} dedupe** selected 3, left out",
            "**Factory \u{b7} bug** fp: v1:AB",
            "**Factory \u{b7} bug** fp: vx:0a",
            "**Factory \u{b7} bug** fp: v1:0a extra",
        ] {
            assert_eq!(parse(body), None, "{body}");
        }
    }

    #[test]
    fn parses_every_header_of_the_readme_table() {
        assert_eq!(parse("**Factory \u{b7} triage: feasible**\nFlow: tests\nhow to build"), Some(RecordKind::TriageFeasible { flow: Flow::Tests }));
        assert_eq!(parse("**Factory \u{b7} triage: feasible**\n\nFlow: docs\n"), Some(RecordKind::TriageFeasible { flow: Flow::Docs }));
        assert_eq!(parse("**Factory \u{b7} triage: feasible**\nhow to build"), Some(RecordKind::TriageFeasible { flow: Flow::Code }));
        assert_eq!(parse("**Factory \u{b7} plan**\n# Plan"), Some(RecordKind::Plan));
        assert_eq!(parse("**Factory \u{b7} red** `abc123`\nreport"), Some(RecordKind::Red { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} green** `abc123`"), Some(RecordKind::Green { sha: s("abc123"), fixes_rejection: vec![] }));
        assert_eq!(parse("**Factory \u{b7} docs** `abc123`"), Some(RecordKind::Docs { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} tests** `abc123`"), Some(RecordKind::Tests { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} review 1: pass** `abc123`"), Some(RecordKind::Review { k: 1, verdict: Verdict::Pass, sha: s("abc123") }));
        assert_eq!(
            parse("**Factory \u{b7} review 2: findings** `abc123`\n- a finding"),
            Some(RecordKind::Review { k: 2, verdict: Verdict::Findings, sha: s("abc123") })
        );
        assert_eq!(parse("**Factory \u{b7} PR** https://github.com/o/r/pull/9"), Some(RecordKind::Pr { url: s("https://github.com/o/r/pull/9") }));
        assert_eq!(parse("**Factory \u{b7} judging** `abc123`"), Some(RecordKind::Judging { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} judging void** `abc123`"), Some(RecordKind::JudgingVoid { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} accepted** `abc123`\nverdict"), Some(RecordKind::Accepted { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} rejected 3** `abc123`\nfindings"), Some(RecordKind::Rejected { k: 3, sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} deferred** `abc123`"), Some(RecordKind::Deferred { sha: s("abc123") }));
        assert_eq!(
            parse("**Factory \u{b7} merged** https://github.com/o/r/pull/9 `def456`"),
            Some(RecordKind::Merged { url: s("https://github.com/o/r/pull/9"), sha: s("def456") })
        );
        assert_eq!(
            parse("**Factory \u{b7} deployed** https://github.com/o/r/actions/runs/1"),
            Some(RecordKind::Deployed { url: s("https://github.com/o/r/actions/runs/1") })
        );
        assert_eq!(parse("**Factory \u{b7} handed back** (build)\nwhy"), Some(RecordKind::HandedBack { station: s("build") }));
        assert_eq!(parse("**Factory \u{b7} walkthrough** `abc123`\nbody"), Some(RecordKind::Walkthrough { sha: s("abc123") }));
    }

    #[test]
    fn a_deploy_fix_record_names_the_fix() {
        assert_eq!(parse("**Factory \u{b7} deploy-fix** CLM-150"), Some(RecordKind::DeployFix { fix: s("CLM-150") }));
        assert_eq!(parse("**Factory \u{b7} deploy-fix** CLM-150\nwhy"), Some(RecordKind::DeployFix { fix: s("CLM-150") }));
        assert_eq!(parse("**Factory \u{b7} deploy-fix**"), None, "a fix with no identifier is no record");
    }

    const CLM95_DEPLOYED: &str = "**Factory \u{b7} deployed** https://github.com/alandovskis/cityloom/actions/runs/46292014168 (nothing to deploy)\n\n#344 merged as `3b9266b1`; its Postsubmit run passed every check and skipped Build for deploy and Deploy to Railway, as nothing the site is built from changed (tests and the version only). https://cityloom.app/ answers 200, and `/api/me` answers 401 `{\"error\":\"signed-out\"}`.";

    #[test]
    fn deployed_reads_the_url_and_ignores_trailing_words() {
        assert_eq!(parse(CLM95_DEPLOYED), Some(RecordKind::Deployed { url: s("https://github.com/alandovskis/cityloom/actions/runs/46292014168") }));
        assert_eq!(parse("**Factory \u{b7} deployed** soon"), None);
        assert_eq!(parse("**Factory \u{b7} deployed** ftp://x/y done"), None);
        assert_eq!(parse("**Factory \u{b7} deployed**"), None);
    }

    #[test]
    fn pr_and_merged_read_real_first_lines_and_ignore_trailing_words() {
        let url = s("https://github.com/alandovskis/cityloom/pull/344");
        assert_eq!(parse("**Factory \u{b7} PR** https://github.com/alandovskis/cityloom/pull/344"), Some(RecordKind::Pr { url: url.clone() }));
        assert_eq!(parse("**Factory \u{b7} PR** https://github.com/alandovskis/cityloom/pull/344 (updated)"), Some(RecordKind::Pr { url: url.clone() }));
        assert_eq!(parse("**Factory \u{b7} PR** soon"), None);
        let sha = s("3b9266b1d6429be3d83e26d46adebbc7ea5345c1");
        assert_eq!(
            parse("**Factory \u{b7} merged** https://github.com/alandovskis/cityloom/pull/344 `3b9266b1d6429be3d83e26d46adebbc7ea5345c1`"),
            Some(RecordKind::Merged { url: url.clone(), sha: sha.clone() })
        );
        let base = "**Factory \u{b7} merged** https://github.com/alandovskis/cityloom/pull/344";
        assert_eq!(parse(&format!("{base} as `3b9266b1d6429be3d83e26d46adebbc7ea5345c1` (squash)")), Some(RecordKind::Merged { url, sha }));
        assert_eq!(parse(base), None);
        assert_eq!(parse(&format!("{base} 3b9266b1")), None);
        assert_eq!(parse(&format!("{base} `zzz`")), None);
        assert_eq!(parse("**Factory \u{b7} merged** soon `abc123`"), None);
    }

    #[test]
    fn the_record_keeps_the_comments_id_author_and_time() {
        let r = parse_record(&Comment { id: "c9".into(), author: "alex".into(), created_at: 42, body: "**Factory \u{b7} plan**".into() }).unwrap();
        assert_eq!((r.comment_id.as_str(), r.author.as_str(), r.created_at), ("c9", "alex", 42));
    }

    #[test]
    fn green_reads_only_fixes_lines_directly_under_the_header() {
        assert_eq!(
            parse("**Factory \u{b7} green** `abc123`\nFixes rejection: 1\nFixes rejection: 2\nreport"),
            Some(RecordKind::Green { sha: s("abc123"), fixes_rejection: vec![1, 2] })
        );
        assert_eq!(
            parse("**Factory \u{b7} green** `abc123`\nreport\nFixes rejection: 1"),
            Some(RecordKind::Green { sha: s("abc123"), fixes_rejection: vec![] })
        );
    }

    #[test]
    fn deferred_and_judging_parse_without_a_valid_sha() {
        let deferred = Some(RecordKind::Deferred { sha: String::new() });
        let judging = Some(RecordKind::Judging { sha: String::new() });
        assert_eq!(parse("**Factory \u{b7} deferred**"), deferred);
        assert_eq!(parse("**Factory \u{b7} deferred** because I said so"), deferred);
        assert_eq!(parse("**Factory \u{b7} judging**"), judging);
        assert_eq!(parse("**Factory \u{b7} deferred** `abc123`"), Some(RecordKind::Deferred { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} accepted**"), None);
    }

    #[test]
    fn not_a_record_returns_none() {
        for body in [
            "",
            "   ",
            "Factory \u{b7} plan",
            "**Factory \u{b7} plan",
            "**Factory \u{2022} plan**",
            "**Factory - plan**",
            "**Factory \u{b7} **",
            "**Factory \u{b7} unknown**",
            "intro\n**Factory \u{b7} plan**",
            "**Factory \u{b7} red**",
            "**Factory \u{b7} red** ``",
            "**Factory \u{b7} red** abc123",
            "**Factory \u{b7} review x: pass** `abc`",
            "**Factory \u{b7} review 1: maybe** `abc`",
            "**Factory \u{b7} rejected** `abc`",
            "**Factory \u{b7} handed back**",
            "**Factory \u{b7} walkthrough**",
            "**Factory \u{b7} walkthrough** abc123",
        ] {
            assert_eq!(parse(body), None, "{body:?}");
        }
    }

    #[test]
    fn a_walkthrough_record_parses_with_its_sha() {
        assert_eq!(parse("**Factory \u{b7} walkthrough** `abc123`"), Some(RecordKind::Walkthrough { sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} walkthrough**"), None);
        assert_eq!(parse("**Factory \u{b7} walkthrough** abc123"), None);
        assert_eq!(parse("**Factory \u{b7} walkthrough** ``"), None);
    }

    #[test]
    fn a_reminder_record_parses_with_its_state() {
        assert_eq!(parse("**Factory \u{b7} reminder** (Plan Review)\nstill waiting"), Some(RecordKind::Reminder { state: s("Plan Review") }));
        assert_eq!(parse("**Factory \u{b7} reminder**"), None);
        assert_eq!(parse("**Factory \u{b7} reminder** ()"), None);
    }

    #[test]
    fn the_feature_headers_parse_with_their_numbers_and_verdicts() {
        assert_eq!(parse("**Factory \u{b7} request**\nBuild a thing."), Some(RecordKind::Request));
        assert_eq!(parse("**Factory \u{b7} questions** (round 2)\n1. Why?"), Some(RecordKind::Questions { round: 2 }));
        assert_eq!(parse("**Factory \u{b7} ready**"), Some(RecordKind::Ready));
        assert_eq!(parse("**Factory \u{b7} prd** (draft 3)\n# PRD"), Some(RecordKind::Prd { draft: 3 }));
        assert_eq!(parse("**Factory \u{b7} spec** (draft 1)\n# Spec"), Some(RecordKind::Spec { draft: 1 }));
        assert_eq!(parse("**Factory \u{b7} prd review** (draft 2) 1: pass"), Some(RecordKind::PrdReview { draft: 2, k: 1, verdict: Verdict::Pass }));
        assert_eq!(
            parse("**Factory \u{b7} prd review** (draft 2) 3: findings\n- a finding"),
            Some(RecordKind::PrdReview { draft: 2, k: 3, verdict: Verdict::Findings })
        );
        assert_eq!(parse("**Factory \u{b7} spec review** (draft 4) 2: pass"), Some(RecordKind::SpecReview { draft: 4, k: 2, verdict: Verdict::Pass }));
        assert_eq!(
            parse("**Factory \u{b7} spec review** (draft 4) 1: findings\n- a finding"),
            Some(RecordKind::SpecReview { draft: 4, k: 1, verdict: Verdict::Findings })
        );
        assert_eq!(parse("**Factory \u{b7} breakdown**\nCLM-1\nCLM-2\n"), Some(RecordKind::Breakdown { tasks: vec![s("CLM-1"), s("CLM-2")] }));
        assert_eq!(parse("**Factory \u{b7} task** CLM-9"), Some(RecordKind::Task { feature: s("CLM-9") }));
        assert_eq!(parse("**Factory \u{b7} task** CLM-9\nwhy"), Some(RecordKind::Task { feature: s("CLM-9") }));
    }

    #[test]
    fn a_breakdowns_draft_and_review_are_not_the_breakdown_itself() {
        assert_eq!(parse("**Factory \u{b7} breakdown draft** (draft 2)\nCLM-1"), Some(RecordKind::BreakdownDraft { draft: 2 }));
        assert_eq!(
            parse("**Factory \u{b7} breakdown review** (draft 2) 1: findings\n1. One."),
            Some(RecordKind::BreakdownReview { draft: 2, k: 1, verdict: Verdict::Findings })
        );
        assert_eq!(
            parse("**Factory \u{b7} breakdown review** (draft 3) 1: pass"),
            Some(RecordKind::BreakdownReview { draft: 3, k: 1, verdict: Verdict::Pass })
        );
        for bad in ["breakdown draft**", "breakdown draft** (draft x)", "breakdown review** (draft 1)", "breakdown review** (draft 1) 1: maybe"] {
            assert_eq!(parse(&format!("**Factory \u{b7} {bad}")), None, "{bad}");
        }
    }

    #[test]
    fn a_task_record_names_one_work_item_and_nothing_else() {
        // It exempts a work item's plan from approval, so a header that is not exactly Kiln's is no record.
        for tail in ["", " CLM", " CLM-", " CLM-x", " CLM-9 and more", " CLM-9 CLM-10", " <feature id>", " `CLM-9`"] {
            assert_eq!(parse(&format!("**Factory \u{b7} task**{tail}")), None, "{tail:?}");
        }
    }

    #[test]
    fn a_breakdown_names_its_tasks_one_per_line_and_stops_at_the_first_other_line() {
        assert_eq!(parse("**Factory \u{b7} breakdown**\n\nCLM-1\n  CLM-2  \n"), Some(RecordKind::Breakdown { tasks: vec![s("CLM-1"), s("CLM-2")] }));
        assert_eq!(parse("**Factory \u{b7} breakdown**\nCLM-1\nthree tasks in all\nCLM-3"), Some(RecordKind::Breakdown { tasks: vec![s("CLM-1")] }));
        for not_an_identifier in ["-5", "CLM-", "CLM-x", "CL M-1", "CLM_1-1", "CLM-1 and CLM-2", "CLM"] {
            assert_eq!(
                parse(&format!("**Factory \u{b7} breakdown**\nCLM-1\n{not_an_identifier}\nCLM-2")),
                Some(RecordKind::Breakdown { tasks: vec![s("CLM-1")] }),
                "{not_an_identifier}"
            );
        }
        // A breakdown naming no task says nothing the loop can use.
        assert_eq!(parse("**Factory \u{b7} breakdown**"), None);
        assert_eq!(parse("**Factory \u{b7} breakdown**\nnothing to do"), None);
    }

    #[test]
    fn prd_review_and_spec_review_are_not_the_generic_review() {
        assert_eq!(parse("**Factory \u{b7} prd review** (draft 1) 1: pass `abc123`"), None, "not a code review with a sha either");
        // And the generic header is still the generic one, whatever words follow.
        assert_eq!(parse("**Factory \u{b7} review 1: pass** `abc123`"), Some(RecordKind::Review { k: 1, verdict: Verdict::Pass, sha: s("abc123") }));
        assert_eq!(parse("**Factory \u{b7} review 1: pass** (draft 1)"), None, "the generic review needs its sha");
    }

    #[test]
    fn a_bad_feature_header_is_not_a_record() {
        for body in [
            "**Factory \u{b7} questions**",
            "**Factory \u{b7} questions** (round x)",
            "**Factory \u{b7} questions** (round )",
            "**Factory \u{b7} questions** (round -1)",
            "**Factory \u{b7} questions** round 1",
            "**Factory \u{b7} questions** (draft 1)",
            "**Factory \u{b7} prd**",
            "**Factory \u{b7} prd** (draft x)",
            "**Factory \u{b7} prd** (draft 99999999999)",
            "**Factory \u{b7} prd** (round 1)",
            "**Factory \u{b7} spec** (draft )",
            "**Factory \u{b7} spec** draft 1",
            "**Factory \u{b7} prd review** (draft x) 1: pass",
            "**Factory \u{b7} prd review** (draft 1) x: pass",
            "**Factory \u{b7} prd review** (draft 1) 1: maybe",
            "**Factory \u{b7} prd review** (draft 1)",
            "**Factory \u{b7} prd review** 1: pass",
            "**Factory \u{b7} spec review** (draft 1) 1:pass",
            "**Factory \u{b7} spec review** (draft ) 1: pass",
            "**Factory \u{b7} spec review** (draft 1) : pass",
            "**Factory \u{b7} task**",
            "**Factory \u{b7} prd review** (draft 1) 1: pass `abc123`",
        ] {
            assert_eq!(parse(body), None, "{body:?}");
        }
    }
}
