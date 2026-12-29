//! `kiln-runtime metrics --config <kiln.toml> [--root <repository>]`: reads the team's work items and their history from
//! the tracker, prints the monthly figures and stores them in `metrics_months` for the workbench. It reads the tracker
//! only, and writes nothing but that table.

use std::io::Write;
use std::path::PathBuf;

use kiln_core::history::{Change, HistoryEvent};
use kiln_core::record::{Comment, RecordKind, parse_record};
use kiln_core::tracker::{SourceError, TeamFactsLister, WorkItemHistory, WorkItemReader};
use kiln_core::trust::Trust;

use super::rules::{BatchFacts, MetricsCfg, MonthFigures, NO_REASON, WorkItemFacts, hand_backs_of, months};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome};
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
    deploy_failed: bool,
    deploy_fix: Option<String>,
}

fn records_of(comments: &[Comment], trust: &Trust) -> Records {
    let mut out = Records { hand_backs: Vec::new(), deploy_failed: false, deploy_fix: None };
    let mut fix_at = i64::MIN;
    for (comment, record) in comments.iter().filter_map(|c| parse_record(c).map(|r| (c, r))).filter(|(_, r)| trust.counts(r)) {
        match record.kind {
            RecordKind::HandedBack { station } => {
                out.deploy_failed |= station == "deploy";
                out.hand_backs.push((record.created_at, reason_of(&comment.body)));
            }
            RecordKind::DeployFix { fix } if record.created_at >= fix_at => {
                fix_at = record.created_at;
                out.deploy_fix = Some(fix);
            }
            _ => {}
        }
    }
    out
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
    pub batches: Vec<BatchFacts>,
    pub problems: Vec<String>,
    /// The work items that are not cancelled, and how many of them a read failed for (history or comments).
    pub read: u32,
    pub unreadable: u32,
}

/// Reads every work item of the team and, of each that is not cancelled, its history; and the comments of those whose
/// history shows a hand-back: a move into `Handed Back`, or a wait label (which includes the deploy-failed one) ever
/// added, which is how the deploy loop and past work hand back (a label and a record, no move). A history that cannot be
/// read leaves the work item with none, which the rules leave out and count. A rate limit stops the run: the rest would
/// all read as unreadable.
pub(crate) fn collect(src: &Sources, set: &Settings) -> Result<Collected, String> {
    let listed = src.facts.list_team_facts(set.team).map_err(|e| format!("the work items of {} could not be listed: {e}", set.team))?;
    let mut out = Collected { items: Vec::new(), batches: Vec::new(), problems: Vec::new(), read: 0, unreadable: 0 };
    let mut failed_batches: Vec<(String, Option<String>)> = Vec::new();
    let stop = |id: &str, e: &SourceError| {
        format!("Linear is rate limiting the reads (at {id}: {e}); the run stopped, nothing was stored and the stored figures were kept")
    };
    for fact in listed {
        let id = fact.identifier;
        let mut unreadable = false;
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
        if let Some(h) = &history {
            let state = set.cfg.handed_back.as_deref();
            let handed_back = state.is_some_and(|s| enters(h, s)) || added_any(h, &set.cfg.wait_labels);
            if handed_back {
                match src.reader.work_item(&id) {
                    Ok(text) => {
                        let records = records_of(&text.comments, set.trust);
                        hand_backs = hand_backs_of(h, state, &records.hand_backs);
                        if records.deploy_failed {
                            failed_batches.push((id.clone(), records.deploy_fix));
                        }
                    }
                    Err(e) if rate_limited(&e) => return Err(stop(&id, &e)),
                    Err(e) => {
                        out.problems.push(format!("{id}: its comments could not be read, so its hand-backs are unknown: {e}"));
                        unreadable = true;
                        hand_backs = hand_backs_of(h, state, &[]);
                    }
                }
            }
        }
        out.unreadable += u32::from(unreadable);
        out.items.push(WorkItemFacts {
            created_at: fact.created_at,
            done_at: fact.completed_at,
            cancelled: fact.cancelled,
            is_bug: set.bug_label.is_some_and(|b| fact.labels.iter().any(|l| l == b)),
            related_to: fact.related_to,
            history,
            hand_backs,
            identifier: id,
        });
    }
    // The work items one fix was filed for are one batch; one with no fix yet stands alone.
    for (id, fix) in failed_batches {
        match fix.as_deref().and_then(|f| out.batches.iter_mut().find(|b: &&mut BatchFacts| b.fix.as_deref() == Some(f))) {
            Some(batch) => batch.items.push(id),
            None => out.batches.push(BatchFacts { items: vec![id], fix }),
        }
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

/// The table, and under it each month's hand-back reasons.
pub(crate) fn render(rows: &[MonthFigures]) -> String {
    if rows.is_empty() {
        return "Metrics: no work items\n".to_string();
    }
    let mut text = format!(
        "{:<7}  {:>8}  {:>10}  {:>9}  {:>11}  {:>10}  {:>11}  {:>34}  {:>10}  {:>8}\n",
        "Month", "Requests", "Built line", "Past work", "Lead median", "Lead p90", "Human wait", "Change failure (share of requests)", "Hand-backs", "Left out"
    );
    for r in rows {
        text.push_str(&format!(
            "{:<7}  {:>8}  {:>10}  {:>9}  {:>11}  {:>10}  {:>11}  {:>34}  {:>10}  {:>8}\n",
            r.month,
            r.requests,
            r.built_line,
            r.past_work,
            duration(r.lead_median_s),
            duration(r.lead_p90_s),
            percent(r.human_wait_share),
            percent(r.change_failure_rate),
            r.hand_backs,
            r.left_out
        ));
    }
    for r in rows.iter().filter(|r| !r.hand_back_reasons.is_empty()) {
        text.push_str(&format!("Hand-backs {}:\n", r.month));
        text.extend(r.hand_back_reasons.iter().map(|(reason, n)| format!("  {n} x {reason}\n")));
    }
    text.push_str(
        "Lead time runs from creation to the last move to Done; cancelled work items are left out. Human wait is the time in\n\
         Plan Review, In Review and Handed Back for the requests in the Built line column; for those in Past work, which had\n\
         none of those states, it is the time in In Review plus the time a wait label was on. Change failure is the share of\n\
         requests with a failed deploy, its fix, or a bug within 7 days of Done. Left out: work items whose history could not\n\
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
    let rows = months(&collected.items, &collected.batches, &set.cfg);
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
        cfg: MetricsCfg {
            done: cfg.done_state.clone(),
            in_review: cfg.place.review.clone(),
            plan_review: cfg.place.plan_review.clone(),
            handed_back: cfg.place.handed_back.clone(),
            wait_labels: cfg.place.wait_labels.clone(),
        },
        bug_label: cfg.bug_label.as_deref(),
        trust: &trust,
    };
    let now_s = crate::notify::system_ms() / 1000;
    execute(&Sources { facts: &linear, history: &linear, reader: &linear }, &settings, &mut store, &cfg.repo, now_s, out, err)
}

#[cfg(test)]
mod tests {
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
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
            self.comment_reads.borrow_mut().push(id.to_string());
            let comments = self.comments.iter().find(|(i, _)| *i == id).map(|(_, c)| c.clone()).unwrap_or_default();
            Ok(WorkItemText { identifier: id.into(), title: String::new(), state: String::new(), description: String::new(), labels: vec![], comments })
        }
        fn recent_with_labels(&self, _: &str, _: &[String], _: usize) -> Result<Vec<WorkItemText>, SourceError> {
            Ok(vec![])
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
            team: "Cityloom",
            cfg: MetricsCfg {
                done: "Done".into(),
                in_review: "In Review".into(),
                plan_review: Some("Plan Review".into()),
                handed_back: Some("Handed Back".into()),
                wait_labels: vec!["needs-review".into(), "deploy-failed".into()],
            },
            bug_label: Some("Bug"),
            trust,
        }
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
            human_wait_share: 0.0,
            change_failure_rate: 0.0,
            built_line: 0,
            past_work: 7,
            hand_backs: 0,
            hand_back_reasons: vec![],
            left_out: 0,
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

    #[test]
    fn a_failed_deploy_as_the_deploy_loop_writes_it_makes_its_batch_fail_and_counts_its_hand_backs() {
        let hand = |id: &str| comment(id, DEC + 3 * H, "**Factory \u{b7} handed back** (deploy)\n\nthe site is down");
        let fix = |id: &str| comment(id, DEC + 4 * H, "**Factory \u{b7} deploy-fix** CLM-9");
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 9 * H)), fact("CLM-2", &[], Some(DEC + 9 * H)), fact("CLM-3", &[], Some(DEC + 9 * H))],
            histories: vec![
                ("CLM-1", deploy_failed_history(DEC + 9 * H)),
                ("CLM-2", deploy_failed_history(DEC + 9 * H)),
                ("CLM-3", vec![mv(DEC, None, "Todo"), mv(DEC + 9 * H, Some("Todo"), "Done")]),
            ],
            comments: vec![("CLM-1", vec![hand("a"), fix("b")]), ("CLM-2", vec![hand("c"), fix("d")])],
            ..Memory::default()
        };
        let trust = Trust::new(["alex".to_string()]);
        let collected = collect(&Sources { facts: &memory, history: &memory, reader: &memory }, &settings(&trust)).unwrap();
        assert_eq!(collected.batches, [BatchFacts { items: vec!["CLM-1".into(), "CLM-2".into()], fix: Some("CLM-9".into()) }]);
        let rows = months(&collected.items, &collected.batches, &settings(&trust).cfg);
        assert!((rows[0].change_failure_rate - 2.0 / 3.0).abs() < 1e-9);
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
    fn only_work_items_that_were_handed_back_have_their_comments_read() {
        let (mut items, mut histories) = crowd(5);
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
        // `blocked` is not one of this configuration's wait labels.
        assert_eq!(*memory.comment_reads.borrow(), ["W-2", "W-3"]);
    }

    #[test]
    fn the_table_says_which_work_each_figure_covers_and_that_failure_is_a_share_of_requests() {
        let row = MonthFigures { built_line: 3, past_work: 1, ..prior_row() };
        let table = render(&[row]);
        assert!(table.contains("Built line") && table.contains("Past work") && table.contains("Change failure (share of requests)"), "{table}");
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
