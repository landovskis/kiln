//! `kiln-runtime metrics --config <kiln.toml> [--root <repository>]`: reads the team's work items and their history from
//! the tracker, prints the monthly figures and stores them in `metrics_months` for the workbench. It reads the tracker
//! only, and writes nothing but that table.

use std::io::Write;
use std::path::PathBuf;

use kiln_core::history::{Change, HistoryEvent};
use kiln_core::record::{Comment, Record, RecordKind, parse_record};
use kiln_core::tracker::{SourceError, TeamFactsLister, WorkItemHistory, WorkItemReader};
use kiln_core::trust::Trust;

use super::rules::{MergeFacts, MetricsCfg, MonthFigures, NO_REASON, RunFacts, WorkItemFacts, hand_backs_of, months};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome};
use crate::merge::plan::of_newest_merge;
use crate::shared::source::SecretString;
use crate::store::Store;

/// What `metrics` was asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MetricsArgs {
    pub config: PathBuf,
    pub root: PathBuf,
}

/// `metrics --config <kiln.toml> [--root <repository>]`.
pub(crate) fn parse(args: &[String], usage: &str) -> Result<MetricsArgs, String> {
    if args.first().map(String::as_str) != Some("metrics") {
        return Err(usage.to_string());
    }
    let mut rest = args.iter().skip(1);
    let (mut config, mut root) = (None, PathBuf::from("."));
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            other => return Err(format!("unexpected argument {other}\n{usage}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE_HINT}"))?;
    Ok(MetricsArgs { config, root })
}

const USAGE_HINT: &str = "usage: kiln-runtime metrics --config <kiln.toml> [--root <repository>]";

/// The tracker parts `metrics` reads.
pub(crate) struct Sources<'a> {
    pub facts: &'a dyn TeamFactsLister,
    pub history: &'a dyn WorkItemHistory,
    pub reader: &'a dyn WorkItemReader,
}

/// The names and people the figures depend on.
pub(crate) struct Settings<'a> {
    pub team: &'a str,
    pub cfg: MetricsCfg,
    /// The bug label; `None` means no work item is a valid bug.
    pub bug_label: Option<&'a str>,
    /// The label of an exploratory run's work item; `None` means no work item is one.
    pub run_label: Option<&'a str>,
    /// The state a bug an exploratory run filed waits in.
    pub bug_review: Option<&'a str>,
    pub trust: &'a Trust,
}

/// The most work items, in percent of those that are not cancelled, that may fail to be read before the run stores nothing: a
/// run that read too little would replace good figures with poor ones.
const MAX_UNREADABLE_PERCENT: u32 = 10;

/// The longest a hand-back reason is kept, in characters.
const REASON_CHARS: usize = 120;

/// The reason a hand-back gives: the first line of its text under the header.
fn reason_of(body: &str) -> String {
    let line = body.lines().skip(1).map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    if line.is_empty() { NO_REASON.to_string() } else { line.chars().take(REASON_CHARS).collect() }
}

/// What a work item's trusted records say of its hand-backs and of a failed deploy.
struct Records {
    /// The time and reason of each `handed back` record.
    hand_backs: Vec<(i64, String)>,
    /// The batch it was merged in and what became of its deploy.
    merge: Option<MergeFacts>,
    /// When its earliest trusted `request` record was made: it is a feature work item.
    requested_at: Option<i64>,
}

fn records_of(comments: &[Comment], trust: &Trust) -> Records {
    let parsed: Vec<(&Comment, Record)> = comments.iter().filter_map(|c| parse_record(c).map(|r| (c, r))).collect();
    let hand_backs = parsed
        .iter()
        .filter(|(_, r)| trust.counts(r) && matches!(r.kind, RecordKind::HandedBack { .. }))
        .map(|(c, r)| (r.created_at, reason_of(&c.body)))
        .collect();
    let all: Vec<Record> = parsed.into_iter().map(|(_, r)| r).collect();
    let requested_at = all.iter().filter(|r| trust.counts(r) && r.kind == RecordKind::Request).map(|r| r.created_at).min();
    Records { hand_backs, merge: merge_facts(&all, trust), requested_at }
}

/// The batch of the work item's newest trusted `merged` record, with the time of the earliest trusted `deployed` record and
/// of the earliest `handed back (deploy)` or `deploy-fix` record of that merge. `None` when it has no trusted `merged` record.
fn merge_facts(records: &[Record], trust: &Trust) -> Option<MergeFacts> {
    let sha = records
        .iter()
        .filter(|r| trust.counts(r))
        .filter_map(|r| match &r.kind {
            RecordKind::Merged { sha, .. } => Some((r.created_at, sha)),
            _ => None,
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, sha)| sha.clone())?;
    let current = of_newest_merge(records, trust);
    let earliest = |keep: &dyn Fn(&RecordKind) -> bool| current.iter().filter(|r| keep(&r.kind)).map(|r| r.created_at).min();
    Some(MergeFacts {
        sha,
        deployed_at: earliest(&|k| matches!(k, RecordKind::Deployed { .. })),
        failed_at: earliest(&|k| matches!(k, RecordKind::DeployFix { .. }) || matches!(k, RecordKind::HandedBack { station } if station == "deploy")),
    })
}

/// What a run's trusted records say of it: when it finished, and what it found.
fn run_facts(comments: &[Comment], trust: &Trust) -> RunFacts {
    use crate::explore::verdicts::{Verdict, parse_replay};
    let mut facts = RunFacts::default();
    for (comment, record) in comments.iter().filter_map(|c| parse_record(c).map(|r| (c, r))).filter(|(_, r)| trust.counts(r)) {
        match record.kind {
            RecordKind::RunFinished { .. } => facts.finished_at = facts.finished_at.map_or(Some(record.created_at), |at| Some(at.min(record.created_at))),
            RecordKind::Explore { .. } => {
                let n = crate::explore::text::explored_of_record(&comment.body).map_or(0, |e| e.candidates.len());
                facts.candidates = facts.candidates.max(u32::try_from(n).unwrap_or(u32::MAX));
            }
            RecordKind::Replay => {
                let n = parse_replay(&comment.body).map_or(0, |entries| entries.iter().filter(|e| e.verdict == Verdict::Reproduced).count());
                facts.reproduced = facts.reproduced.max(u32::try_from(n).unwrap_or(u32::MAX));
            }
            RecordKind::Bug { .. } => facts.filed += 1,
            _ => {}
        }
    }
    facts
}

/// Whether a person moved the bug out of `state` (`Bug review`) and it has not been moved back: the last move of its state is to
/// another one, and it was in `state` before.
fn left_review(history: &[HistoryEvent], state: &str) -> bool {
    let moves: Vec<(Option<&str>, &str)> = history
        .iter()
        .filter_map(|e| match &e.change {
            Change::State { from, to } => Some((from.as_deref(), to.as_str())),
            _ => None,
        })
        .collect();
    moves.last().is_some_and(|(_, to)| *to != state) && moves.iter().any(|(from, _)| *from == Some(state))
}

fn enters(history: &[HistoryEvent], state: &str) -> bool {
    history.iter().any(|e| matches!(&e.change, Change::State { to, .. } if to == state))
}

fn added_any(history: &[HistoryEvent], labels: &[String]) -> bool {
    history.iter().any(|e| matches!(&e.change, Change::LabelAdded(l) if labels.contains(l)))
}

/// A tracker answer that says to stop asking: a 429, or a GraphQL `RATELIMITED` error.
fn rate_limited(e: &SourceError) -> bool {
    match e {
        SourceError::Status(429) => true,
        SourceError::Malformed(text) | SourceError::Transport(text) => text.to_ascii_uppercase().contains("RATELIMITED"),
        _ => false,
    }
}

/// What the tracker gave, as facts for the rules, and the reads that failed.
pub(crate) struct Collected {
    pub items: Vec<WorkItemFacts>,
    pub problems: Vec<String>,
    /// The work items that are not cancelled, and how many of them a read failed for (history or comments).
    pub read: u32,
    pub unreadable: u32,
}

/// Reads every work item of the team and, of each that is not cancelled, its history; and the comments of those that were
/// done (the batches of the change failure rate are read from their `merged` and `deployed` records) and of those whose
/// history shows a hand-back: a move into `Handed Back`, or a wait label (which includes the deploy-failed one) ever
/// added, which is how the deploy loop and past work hand back (a label and a record, no move). A batch whose deploy failed
/// and was never finished is not done, and has the deploy-failed label added. A history that cannot be
/// read leaves the work item with none, which the rules leave out and count. A rate limit stops the run: the rest would
/// all read as unreadable.
pub(crate) fn collect(src: &Sources, set: &Settings) -> Result<Collected, String> {
    let listed = src.facts.list_team_facts(set.team).map_err(|e| format!("the work items of {} could not be listed: {e}", set.team))?;
    let mut out = Collected { items: Vec::new(), problems: Vec::new(), read: 0, unreadable: 0 };
    let stop = |id: &str, e: &SourceError| {
        format!("Linear is rate limiting the reads (at {id}: {e}); the run stopped, nothing was stored and the stored figures were kept")
    };
    for fact in listed {
        let id = fact.identifier;
        let mut unreadable = false;
        // A run's work item is no request: only its records are read, for the runs' own figures.
        if set.run_label.is_some_and(|label| fact.labels.iter().any(|l| l == label)) {
            let mut run = RunFacts::default();
            if !fact.cancelled {
                out.read += 1;
                match src.reader.work_item(&id) {
                    Ok(text) => run = run_facts(&text.comments, set.trust),
                    Err(e) if rate_limited(&e) => return Err(stop(&id, &e)),
                    Err(e) => {
                        out.problems.push(format!("{id}: its comments could not be read, so what the run found is unknown: {e}"));
                        out.unreadable += 1;
                    }
                }
            }
            out.items.push(WorkItemFacts {
                created_at: fact.created_at,
                done_at: fact.completed_at,
                cancelled: fact.cancelled,
                is_bug: false,
                related_to: fact.related_to,
                history: None,
                hand_backs: Vec::new(),
                merge: None,
                is_feature: false,
                requested_at: None,
                run: Some(run),
                left_bug_review: false,
                identifier: id,
            });
            continue;
        }
        let history = if fact.cancelled {
            None
        } else {
            out.read += 1;
            match src.history.history(&id) {
                Ok(h) => Some(h),
                Err(e) if rate_limited(&e) => return Err(stop(&id, &e)),
                Err(e) => {
                    out.problems.push(format!("{id}: its history could not be read: {e}"));
                    unreadable = true;
                    None
                }
            }
        };
        let mut hand_backs = Vec::new();
        let mut merge = None;
        let mut requested_at = None;
        if let Some(h) = &history {
            let state = set.cfg.handed_back.as_deref();
            let handed_back = state.is_some_and(|s| enters(h, s)) || added_any(h, &set.cfg.wait_labels);
            let done = fact.completed_at.is_some() || enters(h, &set.cfg.done);
            if handed_back || done {
                match src.reader.work_item(&id) {
                    Ok(text) => {
                        let records = records_of(&text.comments, set.trust);
                        hand_backs = hand_backs_of(h, state, &records.hand_backs);
                        merge = records.merge;
                        requested_at = records.requested_at;
                    }
                    Err(e) if rate_limited(&e) => return Err(stop(&id, &e)),
                    Err(e) => {
                        out.problems.push(format!("{id}: its comments could not be read, so its hand-backs and its batch are unknown: {e}"));
                        unreadable = true;
                        hand_backs = hand_backs_of(h, state, &[]);
                    }
                }
            }
        }
        out.unreadable += u32::from(unreadable);
        let left_bug_review = history.as_deref().zip(set.bug_review).is_some_and(|(h, state)| left_review(h, state));
        out.items.push(WorkItemFacts {
            created_at: fact.created_at,
            done_at: fact.completed_at,
            cancelled: fact.cancelled,
            is_bug: set.bug_label.is_some_and(|b| fact.labels.iter().any(|l| l == b)),
            related_to: fact.related_to,
            history,
            hand_backs,
            merge,
            is_feature: requested_at.is_some(),
            requested_at,
            run: None,
            left_bug_review,
            identifier: id,
        });
    }
    Ok(out)
}

/// `1d 2h`, `3h 5m`, `42s`.
fn duration(secs: i64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, _) => format!("{m}m"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

fn percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

/// `25% (1/4)`, or `-` when no batch was deployed or failed its deploy in the month.
fn failure(r: &MonthFigures) -> String {
    match r.change_failure_rate {
        Some(rate) if r.batches > 0 => format!("{} ({}/{})", percent(rate), r.failed_batches, r.batches),
        _ => "-".to_string(),
    }
}

/// The table, and under it each month's hand-back reasons.
pub(crate) fn render(rows: &[MonthFigures]) -> String {
    if rows.is_empty() {
        return "Metrics: no work items\n".to_string();
    }
    let mut text = format!(
        "{:<7}  {:>8}  {:>10}  {:>9}  {:>11}  {:>10}  {:>11}  {:>16}  {:>10}  {:>8}\n",
        "Month", "Requests", "Built line", "Past work", "Lead median", "Lead p90", "Human wait", "Change failure*", "Hand-backs", "Left out"
    );
    for r in rows {
        text.push_str(&format!(
            "{:<7}  {:>8}  {:>10}  {:>9}  {:>11}  {:>10}  {:>11}  {:>16}  {:>10}  {:>8}\n",
            r.month,
            r.requests,
            r.built_line,
            r.past_work,
            duration(r.lead_median_s),
            duration(r.lead_p90_s),
            percent(r.human_wait_share),
            failure(r),
            r.hand_backs,
            r.left_out
        ));
    }
    for r in rows.iter().filter(|r| r.features > 0) {
        text.push_str(&format!("Features {}: {} done, lead time median {} (request to Done)\n", r.month, r.features, duration(r.feature_lead_median_s)));
    }
    for r in rows.iter().filter(|r| !r.explore.is_empty()) {
        let e = &r.explore;
        let plural = |n: u32, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        text.push_str(&format!(
            "Exploratory runs {}: {}, {}, {} reproduced, {} filed; of the bugs filed: {} valid, {} rejected\n",
            r.month,
            plural(e.runs, "run", "runs"),
            plural(e.candidates, "candidate", "candidates"),
            e.reproduced,
            e.filed,
            e.valid,
            e.rejected
        ));
    }
    for r in rows.iter().filter(|r| !r.hand_back_reasons.is_empty()) {
        text.push_str(&format!("Hand-backs {}:\n", r.month));
        text.extend(r.hand_back_reasons.iter().map(|(reason, n)| format!("  {n} x {reason}\n")));
    }
    text.push_str(
        "Lead time runs from creation to the last move to Done; cancelled work items are left out. Feature work items (those with a\n\
         request record) are not among the requests: their lead time runs from the request record to Done and is listed apart. Human wait is the time in\n\
         Plan Review, In Review and Handed Back for the requests in the Built line column; for those in Past work, which had\n\
         none of those states, it is the time in In Review plus the time a wait label was on. *Change failure is over batches (one\n\
         merge sha): failed / batches deployed in the month plus those that failed and were never deployed; failed is a deploy\n\
         hand-back or fix, or a bug within 7 days of the deploy; - is no batch. Left out: work items whose history could not\n\
         be read.\n",
    );
    text
}

/// One run: collect, print, store. Nothing is stored when the work items could not be listed.
pub(crate) fn execute(src: &Sources, set: &Settings, store: &mut Store, repo: &str, now_s: i64, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let collected = match collect(src, set) {
        Ok(c) => c,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return LoopOutcome::Errors { changed: false };
        }
    };
    for problem in &collected.problems {
        let _ = writeln!(err, "{problem}");
    }
    if collected.unreadable * 100 > MAX_UNREADABLE_PERCENT * collected.read {
        let _ = writeln!(
            err,
            "{} of {} work items could not be read, more than {MAX_UNREADABLE_PERCENT}%: nothing was stored and the stored figures were kept",
            collected.unreadable, collected.read
        );
        return LoopOutcome::Errors { changed: false };
    }
    let rows = months(&collected.items, &set.cfg);
    let _ = write!(out, "{}", render(&rows));
    if let Err(e) = store.replace_metrics_months(repo, &rows, now_s) {
        let _ = writeln!(err, "{e}");
        return LoopOutcome::Errors { changed: false };
    }
    let _ = writeln!(out, "Stored {} month{} for {repo}.", rows.len(), if rows.len() == 1 { "" } else { "s" });
    // A history or comments that could not be read are shown as left out or as no reason; the run still reports failure.
    if collected.problems.is_empty() { LoopOutcome::Ok { changed: true } } else { LoopOutcome::Errors { changed: true } }
}

/// `metrics` against the real Linear and the configured database.
pub fn run_metrics(args: &LoopArgs, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let cfg = match crate::linear::team_projects::load_resolved(&args.root, &args.config) {
        Ok(cfg) => cfg,
        Err(message) => return LoopOutcome::Refused(message),
    };
    let token = match SecretString::from_file(&cfg.tracker_token_file) {
        Ok(token) => token,
        Err(e) => return LoopOutcome::Refused(e.to_string()),
    };
    let mut store = match Store::open(&cfg.db_path) {
        Ok(store) => store,
        Err(e) => return LoopOutcome::Refused(e.to_string()),
    };
    let linear = LinearClient::new(LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let settings = Settings {
        team: &cfg.linear_team,
        cfg: figures_cfg(&cfg),
        bug_label: cfg.bug_label.as_deref(),
        run_label: cfg.exploratory_run_label.as_deref(),
        bug_review: cfg.place.bug_review.as_deref(),
        trust: &trust,
    };
    let now_s = crate::notify::system_ms() / 1000;
    execute(&Sources { facts: &linear, history: &linear, reader: &linear }, &settings, &mut store, &cfg.repo, now_s, out, err)
}

/// The names the figures need, from the configuration.
fn figures_cfg(cfg: &crate::config::Config) -> MetricsCfg {
    let place = &cfg.place;
    MetricsCfg {
        done: cfg.done_state.clone(),
        in_review: place.review.clone(),
        plan_review: place.plan_review.clone(),
        handed_back: place.handed_back.clone(),
        feature_waits: place.feature.as_ref().map(|f| vec![f.needs_answers.clone(), f.spec_review.clone()]).unwrap_or_default(),
        wait_labels: place.wait_labels.clone(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_figures_are_told_the_two_statuses_a_feature_request_waits_in() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        assert!(super::figures_cfg(&cfg).feature_waits.is_empty(), "no feature loop");
        crate::loops::feature::testkit::statuses(&mut cfg);
        assert_eq!(super::figures_cfg(&cfg).feature_waits, ["Needs answers", "Spec review"]);
    }

    #[test]
    fn a_hand_back_over_the_budget_is_grouped_under_the_reason_budget() {
        let text = crate::sandbox::runner::budget_hand_back("REFUSED budget: CLM-7 has spent 1200 tokens, and its cap is 1000", "writer").unwrap();
        for station in ["triage", "plan", "implement"] {
            assert_eq!(reason_of(&crate::intake::intake_text::handed_back(station, &text)), "budget", "{station}");
        }
    }

    use super::super::rules::month_of;
    use super::*;
    use kiln_core::history::{Actor, ActorKind};
    use kiln_core::tracker::{SourceError, TeamWorkItemFacts, WorkItemText};

    const H: i64 = 3_600_000;
    /// 2026-12-01T00:00:00Z
    const DEC: i64 = 1_796_083_200_000;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// A tracker held in memory: work items with their history and comments.
    #[derive(Default)]
    struct Memory {
        items: Vec<TeamWorkItemFacts>,
        histories: Vec<(&'static str, Vec<HistoryEvent>)>,
        comments: Vec<(&'static str, Vec<Comment>)>,
        fail_listing: bool,
        /// The work item whose history the tracker refuses with a rate limit.
        rate_limited: Option<&'static str>,
        /// The work items whose comments were read.
        comment_reads: std::cell::RefCell<Vec<String>>,
    }

    impl TeamFactsLister for Memory {
        fn list_team_facts(&self, _: &str) -> Result<Vec<TeamWorkItemFacts>, SourceError> {
            if self.fail_listing { Err(SourceError::Status(500)) } else { Ok(self.items.clone()) }
        }
    }
    impl WorkItemHistory for Memory {
        fn history(&self, id: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            if self.rate_limited == Some(id) {
                return Err(SourceError::Status(429));
            }
            self.histories.iter().find(|(i, _)| *i == id).map(|(_, h)| h.clone()).ok_or(SourceError::Status(500))
        }
    }
    impl WorkItemReader for Memory {
        fn creator(&self, id: &str) -> Result<kiln_core::history::Actor, SourceError> {
            Err(SourceError::NotFound(format!("this fake reads no creator ({id})")))
        }
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            self.comment_reads.borrow_mut().push(id.to_string());
            let comments = self.comments.iter().find(|(i, _)| *i == id).map(|(_, c)| c.clone()).unwrap_or_default();
            Ok(WorkItemText { identifier: id.into(), title: String::new(), state: String::new(), description: String::new(), labels: vec![], comments })
        }
    }

    fn mv(at: i64, from: Option<&str>, to: &str) -> HistoryEvent {
        HistoryEvent { at, actor: Actor { id: "u".into(), kind: ActorKind::Person }, change: Change::State { from: from.map(str::to_string), to: to.into() } }
    }

    fn fact(id: &str, labels: &[&str], done: Option<i64>) -> TeamWorkItemFacts {
        TeamWorkItemFacts {
            identifier: id.into(),
            created_at: DEC,
            completed_at: done,
            cancelled: false,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            related_to: vec![],
        }
    }

    fn settings(trust: &Trust) -> Settings<'_> {
        Settings {
            run_label: Some("exploratoryRun"),
            bug_review: Some("Bug review"),
            team: "Cityloom",
            cfg: MetricsCfg {
                done: "Done".into(),
                in_review: "In Review".into(),
                plan_review: Some("Plan Review".into()),
                handed_back: Some("Handed Back".into()),
                feature_waits: vec![],
                wait_labels: vec!["needs-review".into(), "deploy-failed".into()],
            },
            bug_label: Some("Bug"),
            trust,
        }
    }

    /// The comments of an exploratory run that found three candidates, reproduced two, filed one bug, and finished.
    fn run_comments() -> Vec<Comment> {
        use crate::explore::answers::{Candidate, Explored};
        use crate::explore::driver::Action;
        use crate::explore::file::run_record;
        use crate::explore::rules::{Lang, Observation};
        use crate::explore::verdicts::{ReplayEntry, Verdict, replay_record};
        let candidate = |title: &str| Candidate {
            title: title.into(),
            page: "/maps.html".into(),
            language: Lang::En,
            expected: "it draws".into(),
            actual: "an error".into(),
            observation: Observation::ConsoleError(title.into()),
            steps: vec![Action::Console],
            severity_hint: None,
        };
        let explored = Explored { candidates: vec![candidate("a"), candidate("b"), candidate("c")], ..Explored::default() };
        let fp = |n: u8| format!("v1:{}", format!("{n:02x}").repeat(32));
        let entry = |index: usize, verdict: Verdict| {
            let screenshot = (verdict == Verdict::Reproduced).then(|| "https://github.com/o/r/raw/ev/a.png".to_string());
            ReplayEntry { index, fp: fp(index as u8), verdict, screenshot }
        };
        let replays = replay_record(&[entry(0, Verdict::Reproduced), entry(1, Verdict::Reproduced), entry(2, Verdict::NotReproduced)]);
        let at = |t: i64, body: String| Comment { id: "c".into(), author: "alex".into(), created_at: t, body };
        vec![
            at(DEC + H, crate::explore::text::explore_record(&explored, 0)),
            at(DEC + 2 * H, replays),
            at(DEC + 3 * H, run_record(&fp(0), "B-1")),
            at(DEC + 4 * H, crate::explore::text::run_finished(kiln_core::record::StopReason::Finished, Default::default())),
        ]
    }

    #[test]
    fn a_run_item_is_read_for_its_records_never_for_its_history_and_is_no_request() {
        let memory = Memory {
            items: vec![fact("R-1", &["exploratoryRun"], Some(DEC)), fact("A-1", &[], Some(DEC + 10 * H))],
            histories: vec![("A-1", vec![mv(DEC, None, "Todo"), mv(DEC + 10 * H, Some("Todo"), "Done")])],
            comments: vec![("R-1", run_comments())],
            ..Memory::default()
        };
        let (outcome, out, err, store, _dir) = run(&memory);
        assert_eq!(outcome, LoopOutcome::Ok { changed: true }, "{err}");
        let row: MonthFigures =
            serde_json::from_str(&store.db.query_row("SELECT json FROM metrics_months WHERE month = '2026-12'", [], |r| r.get::<_, String>(0)).unwrap())
                .unwrap();
        assert_eq!(row.requests, 1, "only the request");
        assert_eq!((row.explore.runs, row.explore.candidates, row.explore.reproduced, row.explore.filed), (1, 3, 2, 1));
        assert!(out.contains("Exploratory runs 2026-12: 1 run, 3 candidates, 2 reproduced, 1 filed"), "{out}");
    }

    #[test]
    fn a_bug_moved_out_of_bug_review_and_back_still_waits() {
        let out = vec![mv(DEC, None, "Bug review"), mv(DEC + H, Some("Bug review"), "To triage")];
        assert!(left_review(&out, "Bug review"));
        let back = vec![mv(DEC, None, "Bug review"), mv(DEC + H, Some("Bug review"), "To triage"), mv(DEC + 2 * H, Some("To triage"), "Bug review")];
        assert!(!left_review(&back, "Bug review"));
        assert!(!left_review(&[mv(DEC, None, "Bug review")], "Bug review"), "never moved");
        assert!(left_review(
            &[mv(DEC, None, "Bug review"), mv(DEC + H, Some("Bug review"), "To triage"), mv(DEC + 2 * H, Some("To triage"), "Done")],
            "Bug review"
        ));
        assert!(!left_review(&[], "Bug review"));
        assert!(!left_review(&[mv(DEC, None, "To triage"), mv(DEC + H, Some("To triage"), "Done")], "Bug review"), "never in Bug review");
    }

    #[test]
    fn a_runs_records_from_a_stranger_count_for_nothing() {
        let stranger: Vec<Comment> = run_comments().into_iter().map(|c| Comment { author: "eve".into(), ..c }).collect();
        let memory = Memory { items: vec![fact("R-1", &["exploratoryRun"], Some(DEC))], comments: vec![("R-1", stranger)], ..Memory::default() };
        let (_, _, _, store, _dir) = run(&memory);
        let n: i64 = store.db.query_row("SELECT COUNT(*) FROM metrics_months", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "no request and no finished run: no month");
    }

    #[test]
    fn a_bug_of_a_run_is_valid_once_its_history_shows_it_left_bug_review_and_rejected_when_cancelled() {
        let mut cancelled = fact("B-2", &["Bug"], None);
        cancelled.cancelled = true;
        cancelled.related_to = v(&["R-1"]);
        let mut valid = fact("B-1", &["Bug"], None);
        valid.related_to = v(&["R-1"]);
        let mut waiting = fact("B-3", &["Bug"], None);
        waiting.related_to = v(&["R-1"]);
        let memory = Memory {
            items: vec![fact("R-1", &["exploratoryRun"], Some(DEC)), valid, cancelled, waiting],
            histories: vec![
                ("B-1", vec![mv(DEC, None, "Bug review"), mv(DEC + H, Some("Bug review"), "To triage")]),
                ("B-3", vec![mv(DEC, None, "Bug review")]),
            ],
            comments: vec![("R-1", run_comments())],
            ..Memory::default()
        };
        let (_, out, err, store, _dir) = run(&memory);
        let row: MonthFigures =
            serde_json::from_str(&store.db.query_row("SELECT json FROM metrics_months WHERE month = '2026-12'", [], |r| r.get::<_, String>(0)).unwrap())
                .unwrap();
        assert_eq!((row.explore.valid, row.explore.rejected), (1, 1), "{err}");
        assert!(out.contains("of the bugs filed: 1 valid, 1 rejected"), "{out}");
    }

    fn run(memory: &Memory) -> (LoopOutcome, String, String, Store, tempfile::TempDir) {
        run_over(memory, &[])
    }

    /// A run over a database that already holds `prior` figures for the repository.
    fn run_over(memory: &Memory, prior: &[MonthFigures]) -> (LoopOutcome, String, String, Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        store.replace_metrics_months("o/r", prior, 1).unwrap();
        let trust = Trust::new(["alex".to_string()]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = execute(&Sources { facts: memory, history: memory, reader: memory }, &settings(&trust), &mut store, "o/r", 500, &mut out, &mut err);
        (outcome, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), store, dir)
    }

    fn stored(store: &Store) -> Vec<(String, i64)> {
        let mut stmt = store.db.prepare("SELECT month, computed_at FROM metrics_months WHERE repo = 'o/r' ORDER BY month").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    fn prior_row() -> MonthFigures {
        MonthFigures {
            month: "2026-10".into(),
            requests: 7,
            lead_median_s: 1,
            lead_p90_s: 2,
            features: 0,
            feature_lead_median_s: 0,
            human_wait_share: 0.0,
            change_failure_rate: Some(0.0),
            batches: 0,
            failed_batches: 0,
            built_line: 0,
            past_work: 7,
            hand_backs: 0,
            hand_back_reasons: vec![],
            left_out: 0,
            explore: Default::default(),
        }
    }

    fn label_event(at: i64, change: Change) -> HistoryEvent {
        HistoryEvent { at, actor: Actor { id: "u".into(), kind: ActorKind::Person }, change }
    }

    fn comment(id: &str, at: i64, body: &str) -> Comment {
        Comment { id: id.into(), author: "alex".into(), created_at: at, body: body.into() }
    }

    #[test]
    fn metrics_prints_a_table_and_writes_the_months() {
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 10 * H)), fact("CLM-2", &[], Some(DEC + 30 * H)), fact("CLM-3", &["Bug"], None)],
            histories: vec![
                (
                    "CLM-1",
                    vec![
                        mv(DEC, None, "Todo"),
                        mv(DEC + 4 * H, Some("Todo"), "Handed Back"),
                        mv(DEC + 5 * H, Some("Handed Back"), "In Progress"),
                        mv(DEC + 10 * H, Some("In Progress"), "Done"),
                    ],
                ),
                ("CLM-2", vec![mv(DEC, None, "Todo"), mv(DEC + 30 * H, Some("Todo"), "Done")]),
                ("CLM-3", vec![mv(DEC, None, "Todo")]),
            ],
            comments: vec![(
                "CLM-1",
                vec![
                    comment("c1", DEC + 4 * H, "**Factory \u{b7} handed back** (implement)\n\ntests do not pass\nmore"),
                    comment("c2", DEC + 4 * H, "**Factory \u{b7} handed back** (implement)\n\nforged"),
                ],
            )],
            ..Memory::default()
        };
        let mut memory = memory;
        memory.comments[0].1[1].author = "stranger".into();
        let (outcome, out, err, store, _dir) = run(&memory);
        assert!(matches!(outcome, LoopOutcome::Ok { changed: true }), "{outcome:?} {err}");
        assert!(out.contains("2026-12"), "{out}");
        assert!(out.contains("Lead median") && out.contains("20h 0m"), "{out}");
        assert!(out.contains("1 x tests do not pass") && !out.contains("forged"), "{out}");
        assert!(out.contains("Stored 1 month for o/r."), "{out}");
        let (json, at): (String, i64) = store
            .db
            .query_row("SELECT json, computed_at FROM metrics_months WHERE repo = 'o/r' AND month = '2026-12'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        let row: MonthFigures = serde_json::from_str(&json).unwrap();
        assert_eq!((at, row.requests, row.hand_backs, row.left_out), (500, 2, 1, 0));
        assert_eq!(row.hand_back_reasons, [("tests do not pass".to_string(), 1)]);
        assert_eq!(month_of(DEC), row.month);
    }

    #[test]
    fn a_work_item_with_a_trusted_request_record_is_a_feature_measured_from_its_request() {
        let mut memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 30 * H)), fact("CLM-2", &[], Some(DEC + 30 * H))],
            histories: vec![
                ("CLM-1", vec![mv(DEC, None, "Todo"), mv(DEC + 30 * H, Some("Todo"), "Done")]),
                ("CLM-2", vec![mv(DEC, None, "Todo"), mv(DEC + 30 * H, Some("Todo"), "Done")]),
            ],
            comments: vec![
                ("CLM-1", vec![comment("r", DEC + 10 * H, "**Factory \u{b7} request**\nBuild a thing.")]),
                ("CLM-2", vec![comment("r2", DEC + 10 * H, "**Factory \u{b7} request**\nforged")]),
            ],
            ..Memory::default()
        };
        memory.comments[1].1[0].author = "stranger".into();
        let (outcome, out, err, store, _dir) = run(&memory);
        assert!(matches!(outcome, LoopOutcome::Ok { changed: true }), "{outcome:?} {err}");
        let json: String = store.db.query_row("SELECT json FROM metrics_months WHERE month = '2026-12'", [], |r| r.get(0)).unwrap();
        let row: MonthFigures = serde_json::from_str(&json).unwrap();
        assert_eq!((row.requests, row.features, row.feature_lead_median_s), (1, 1, 20 * 3600), "{row:?}");
        assert!(out.contains("Features 2026-12: 1 done, lead time median 20h 0m"), "{out}");
    }

    #[test]
    fn an_empty_team_prints_no_work_items() {
        let (outcome, out, _, store, _dir) = run(&Memory::default());
        assert!(matches!(outcome, LoopOutcome::Ok { .. }));
        assert_eq!(out.lines().next(), Some("Metrics: no work items"));
        let n: i64 = store.db.query_row("SELECT COUNT(*) FROM metrics_months", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn a_failed_listing_stores_nothing_and_fails() {
        let (outcome, out, err, store, _dir) = run(&Memory { fail_listing: true, ..Memory::default() });
        assert!(matches!(outcome, LoopOutcome::Errors { changed: false }));
        assert!(out.is_empty() && err.contains("could not be listed"), "{err}");
        let n: i64 = store.db.query_row("SELECT COUNT(*) FROM metrics_months", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    /// `n` work items done the same way, each with a history.
    fn crowd(n: usize) -> (Vec<TeamWorkItemFacts>, Vec<(&'static str, Vec<HistoryEvent>)>) {
        let ids: Vec<&'static str> = (0..n).map(|i| &*Box::leak(format!("CLM-{i}").into_boxed_str())).collect();
        let items = ids.iter().map(|id| fact(id, &[], Some(DEC + 10 * H))).collect();
        let histories = ids.iter().map(|id| (*id, vec![mv(DEC, None, "Todo"), mv(DEC + 10 * H, Some("Todo"), "Done")])).collect();
        (items, histories)
    }

    #[test]
    fn a_few_unreadable_histories_are_left_out_counted_and_the_run_fails_but_stores() {
        // Two of twenty is 10%, which is allowed.
        let (items, mut histories) = crowd(20);
        histories.truncate(18);
        let memory = Memory { items, histories, ..Memory::default() };
        let (outcome, out, err, store, _dir) = run_over(&memory, &[prior_row()]);
        assert!(matches!(outcome, LoopOutcome::Errors { changed: true }), "{outcome:?}");
        assert!(err.contains("CLM-18: its history could not be read") && err.contains("CLM-19: its history could not be read"), "{err}");
        assert!(out.contains("2026-12"), "{out}");
        assert_eq!(stored(&store), [("2026-12".to_string(), 500)], "the old figures are replaced by the new ones");
        let row: MonthFigures = store
            .db
            .query_row("SELECT json FROM metrics_months WHERE month = '2026-12'", [], |r| Ok(serde_json::from_str(&r.get::<_, String>(0)?).unwrap()))
            .unwrap();
        assert_eq!((row.requests, row.left_out), (18, 2));
    }

    #[test]
    fn more_than_a_tenth_unreadable_stores_nothing_and_keeps_what_was_stored() {
        // Three of twenty is 15%.
        let (items, mut histories) = crowd(20);
        histories.truncate(17);
        let memory = Memory { items, histories, ..Memory::default() };
        let (outcome, out, err, store, _dir) = run_over(&memory, &[prior_row()]);
        assert!(matches!(outcome, LoopOutcome::Errors { changed: false }), "{outcome:?}");
        assert!(err.contains("3 of 20 work items could not be read") && err.contains("the stored figures were kept"), "{err}");
        assert!(out.is_empty(), "{out}");
        assert_eq!(stored(&store), [("2026-10".to_string(), 1)]);
    }

    #[test]
    fn a_cancelled_work_item_is_not_one_that_could_not_be_read() {
        let (mut items, histories) = crowd(10);
        items.extend((0..5).map(|i| TeamWorkItemFacts { cancelled: true, completed_at: None, ..fact(&format!("X-{i}"), &[], None) }));
        let memory = Memory { items, histories, ..Memory::default() };
        let (outcome, _, err, ..) = run(&memory);
        assert!(matches!(outcome, LoopOutcome::Ok { .. }), "{outcome:?} {err}");
    }

    #[test]
    fn a_rate_limit_stops_the_run_and_stores_nothing() {
        let (items, histories) = crowd(30);
        let memory = Memory { items, histories, rate_limited: Some("CLM-12"), ..Memory::default() };
        let (outcome, out, err, store, _dir) = run_over(&memory, &[prior_row()]);
        assert!(matches!(outcome, LoopOutcome::Errors { changed: false }), "{outcome:?}");
        assert!(err.contains("rate limiting") && err.contains("CLM-12") && err.contains("the stored figures were kept"), "{err}");
        assert!(out.is_empty());
        assert_eq!(stored(&store), [("2026-10".to_string(), 1)]);
    }

    #[test]
    fn a_graphql_rate_limit_error_is_one_too() {
        assert!(rate_limited(&SourceError::Status(429)));
        assert!(rate_limited(&SourceError::Malformed("GraphQL errors: Rate limit exceeded [RATELIMITED]".into())));
        assert!(!rate_limited(&SourceError::Status(500)));
        assert!(!rate_limited(&SourceError::Malformed("no data in the answer".into())));
    }

    /// What the deploy loop writes when a deploy fails: the deploy-failed label, the `handed back (deploy)` record, and the
    /// work item moved to working (never to `Handed Back`); then the `deploy-fix` record; the label goes when the fix is done.
    fn deploy_failed_history(done: i64) -> Vec<HistoryEvent> {
        vec![
            mv(DEC, None, "Todo"),
            mv(DEC + H, Some("Todo"), "In Progress"),
            label_event(DEC + 3 * H, Change::LabelAdded("deploy-failed".into())),
            label_event(DEC + 8 * H, Change::LabelRemoved("deploy-failed".into())),
            mv(done, Some("In Progress"), "Done"),
        ]
    }

    const SHA_1: &str = "1111111111111111111111111111111111111111";
    const SHA_2: &str = "2222222222222222222222222222222222222222";

    fn merged_record(id: &str, at: i64, sha: &str) -> Comment {
        comment(id, at, &format!("**Factory \u{b7} merged** https://github.com/o/r/pull/9 `{sha}` (batch https://github.com/o/r/pull/50, no version)"))
    }

    fn deployed_record(id: &str, at: i64) -> Comment {
        comment(id, at, "**Factory \u{b7} deployed** https://github.com/o/r/actions/runs/1")
    }

    fn plain_history(done: i64) -> Vec<HistoryEvent> {
        vec![mv(DEC, None, "Todo"), mv(done, Some("Todo"), "Done")]
    }

    fn batch_figures(memory: &Memory) -> (Vec<Option<MergeFacts>>, Vec<MonthFigures>) {
        let trust = Trust::new(["alex".to_string()]);
        let collected = collect(&Sources { facts: memory, history: memory, reader: memory }, &settings(&trust)).unwrap();
        let rows = months(&collected.items, &settings(&trust).cfg);
        (collected.items.into_iter().map(|i| i.merge).collect(), rows)
    }

    #[test]
    fn batches_are_read_from_the_merged_and_deployed_records_of_done_work_items() {
        let memory = Memory {
            items: vec![
                fact("CLM-1", &[], Some(DEC + 9 * H)),
                fact("CLM-2", &[], Some(DEC + 9 * H)),
                fact("CLM-3", &[], Some(DEC + 9 * H)),
                fact("CLM-4", &[], Some(DEC + 9 * H)),
            ],
            histories: vec![
                ("CLM-1", plain_history(DEC + 9 * H)),
                ("CLM-2", plain_history(DEC + 9 * H)),
                ("CLM-3", plain_history(DEC + 9 * H)),
                ("CLM-4", plain_history(DEC + 9 * H)),
            ],
            comments: vec![
                ("CLM-1", vec![merged_record("a", DEC + 2 * H, SHA_1), deployed_record("b", DEC + 8 * H)]),
                ("CLM-2", vec![merged_record("c", DEC + 2 * H, SHA_1), deployed_record("d", DEC + 7 * H)]),
                ("CLM-3", vec![merged_record("e", DEC + 3 * H, SHA_2), deployed_record("f", DEC + 8 * H)]),
            ],
            ..Memory::default()
        };
        let (merges, rows) = batch_figures(&memory);
        assert_eq!(
            merges,
            [
                Some(MergeFacts { sha: SHA_1.into(), deployed_at: Some(DEC + 8 * H), failed_at: None }),
                Some(MergeFacts { sha: SHA_1.into(), deployed_at: Some(DEC + 7 * H), failed_at: None }),
                Some(MergeFacts { sha: SHA_2.into(), deployed_at: Some(DEC + 8 * H), failed_at: None }),
                None,
            ]
        );
        assert_eq!((rows[0].requests, rows[0].batches, rows[0].failed_batches, rows[0].change_failure_rate), (4, 2, 0, Some(0.0)));
    }

    #[test]
    fn a_record_of_a_stranger_or_of_an_earlier_merge_is_not_this_batchs() {
        let mut forged = merged_record("x", DEC + 5 * H, SHA_2);
        forged.author = "stranger".into();
        let mut forged_fail = comment("y", DEC + 6 * H, "**Factory \u{b7} handed back** (deploy)\n\nforged");
        forged_fail.author = "stranger".into();
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 9 * H))],
            histories: vec![("CLM-1", plain_history(DEC + 9 * H))],
            comments: vec![(
                "CLM-1",
                vec![
                    // An old merge failed its deploy; the rework's merge was deployed.
                    merged_record("a", DEC + H, SHA_1),
                    comment("b", DEC + 2 * H, "**Factory \u{b7} handed back** (deploy)\n\nold failure"),
                    merged_record("c", DEC + 4 * H, SHA_2),
                    deployed_record("d", DEC + 8 * H),
                    forged,
                    forged_fail,
                ],
            )],
            ..Memory::default()
        };
        let (merges, _) = batch_figures(&memory);
        assert_eq!(merges, [Some(MergeFacts { sha: SHA_2.into(), deployed_at: Some(DEC + 8 * H), failed_at: None })]);
    }

    #[test]
    fn a_failed_deploy_as_the_deploy_loop_writes_it_makes_its_batch_fail_once_and_counts_its_hand_backs() {
        let hand = |id: &str| comment(id, DEC + 3 * H, "**Factory \u{b7} handed back** (deploy)\n\nthe site is down");
        let fix = |id: &str| comment(id, DEC + 4 * H, "**Factory \u{b7} deploy-fix** CLM-9");
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 9 * H)), fact("CLM-2", &[], Some(DEC + 9 * H)), fact("CLM-3", &[], Some(DEC + 9 * H))],
            histories: vec![
                ("CLM-1", deploy_failed_history(DEC + 9 * H)),
                ("CLM-2", deploy_failed_history(DEC + 9 * H)),
                ("CLM-3", vec![mv(DEC, None, "Todo"), mv(DEC + 9 * H, Some("Todo"), "Done")]),
            ],
            comments: vec![
                ("CLM-1", vec![merged_record("m1", DEC + 2 * H, SHA_1), hand("a"), fix("b")]),
                ("CLM-2", vec![merged_record("m2", DEC + 2 * H, SHA_1), hand("c"), fix("d")]),
                ("CLM-3", vec![merged_record("m3", DEC + 5 * H, SHA_2), deployed_record("e", DEC + 8 * H)]),
            ],
            ..Memory::default()
        };
        let (_, rows) = batch_figures(&memory);
        assert_eq!((rows[0].batches, rows[0].failed_batches, rows[0].change_failure_rate), (2, 1, Some(0.5)));
        assert_eq!((rows[0].hand_backs, rows[0].hand_back_reasons.clone()), (2, vec![("the site is down".to_string(), 2)]));
    }

    #[test]
    fn past_work_handed_back_with_a_label_and_a_record_and_no_status_is_a_hand_back() {
        let history = vec![
            mv(DEC, None, "Todo"),
            label_event(DEC + 2 * H, Change::LabelAdded("needs-review".into())),
            label_event(DEC + 3 * H, Change::LabelRemoved("needs-review".into())),
            mv(DEC + 9 * H, Some("Todo"), "Done"),
        ];
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 9 * H))],
            histories: vec![("CLM-1", history)],
            comments: vec![("CLM-1", vec![comment("a", DEC + 2 * H, "**Factory \u{b7} handed back** (implement)\n\nthe plan is unclear")])],
            ..Memory::default()
        };
        let (outcome, out, err, ..) = run(&memory);
        assert!(matches!(outcome, LoopOutcome::Ok { .. }), "{outcome:?} {err}");
        assert!(out.contains("1 x the plan is unclear"), "{out}");
    }

    #[test]
    fn only_done_or_handed_back_work_items_have_their_comments_read() {
        let (mut items, mut histories) = crowd(5);
        // A work item still in progress that was never handed back is not read.
        items.push(TeamWorkItemFacts { completed_at: None, ..fact("W-0", &[], None) });
        histories.push(("W-0", vec![mv(DEC, None, "Todo"), mv(DEC + H, Some("Todo"), "In Progress")]));
        items.push(fact("W-1", &[], Some(DEC + 10 * H)));
        histories
            .push(("W-1", vec![mv(DEC, None, "Todo"), label_event(DEC + H, Change::LabelAdded("blocked".into())), mv(DEC + 10 * H, Some("Todo"), "Done")]));
        items.push(fact("W-2", &[], Some(DEC + 10 * H)));
        histories.push((
            "W-2",
            vec![mv(DEC, None, "Todo"), label_event(DEC + H, Change::LabelAdded("needs-review".into())), mv(DEC + 10 * H, Some("Todo"), "Done")],
        ));
        items.push(fact("W-3", &[], Some(DEC + 10 * H)));
        histories.push(("W-3", vec![mv(DEC, None, "Todo"), mv(DEC + H, Some("Todo"), "Handed Back"), mv(DEC + 10 * H, Some("Handed Back"), "Done")]));
        let memory = Memory { items, histories, ..Memory::default() };
        run(&memory);
        assert_eq!(memory.comment_reads.borrow().iter().filter(|id| id.starts_with("W-")).collect::<Vec<_>>(), ["W-1", "W-2", "W-3"]);
    }

    #[test]
    fn the_table_says_which_work_each_figure_covers_and_that_failure_is_a_share_of_batches() {
        let row = MonthFigures { built_line: 3, past_work: 1, batches: 4, failed_batches: 1, change_failure_rate: Some(0.25), ..prior_row() };
        let table = render(&[row]);
        assert!(table.contains("Built line") && table.contains("Past work") && table.contains("Change failure*"), "{table}");
        assert!(table.contains("25% (1/4)") && table.contains("Change failure is over batches"), "{table}");
        let none = render(&[prior_row()]);
        assert!(none.lines().nth(1).unwrap().contains(" -  "), "{none}");
        assert!(table.lines().nth(1).unwrap().contains("  3  ") || table.lines().nth(1).unwrap().contains(" 3 "), "{table}");
    }

    #[test]
    fn metrics_parses_its_options() {
        let a = parse(&v(&["metrics", "--config", "k.toml", "--root", "r"]), "U").unwrap();
        assert_eq!(a, MetricsArgs { config: "k.toml".into(), root: "r".into() });
        assert!(parse(&v(&["metrics"]), "U").unwrap_err().contains("--config is required"));
        assert!(parse(&v(&["metrics", "--max", "2", "--config", "k"]), "U").unwrap_err().contains("unexpected argument --max"));
        assert!(parse(&v(&["notify"]), "U").is_err());
    }

    #[test]
    fn durations_are_short() {
        assert_eq!([duration(42), duration(300), duration(3 * 3600 + 5 * 60), duration(26 * 3600)], ["42s", "5m", "3h 5m", "1d 2h"]);
    }
}
