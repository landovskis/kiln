//! `kiln-runtime metrics --config <kiln.toml> [--root <repository>]`: reads the team's work items and their history from
//! the tracker, prints the monthly figures and stores them in `metrics_months` for the workbench. It reads the tracker
//! only, and writes nothing but that table.

use std::io::Write;
use std::path::PathBuf;

use kiln_core::history::{Change, HistoryEvent};
use kiln_core::record::{Comment, RecordKind, parse_record};
use kiln_core::tracker::{TeamFactsLister, WorkItemHistory, WorkItemReader};
use kiln_core::trust::Trust;

use super::rules::{BatchFacts, MetricsCfg, MonthFigures, NO_REASON, WorkItemFacts, months, pair_hand_backs};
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

/// What the tracker gave, as facts for the rules, and the reads that failed.
pub(crate) struct Collected {
    pub items: Vec<WorkItemFacts>,
    pub batches: Vec<BatchFacts>,
    pub problems: Vec<String>,
}

/// Reads every work item of the team and, of each that is not cancelled, its history; and the comments of those that
/// were ever handed back. A history that cannot be read leaves the work item with none, which the rules leave out and
/// count.
pub(crate) fn collect(src: &Sources, set: &Settings) -> Result<Collected, String> {
    let listed = src.facts.list_team_facts(set.team).map_err(|e| format!("the work items of {} could not be listed: {e}", set.team))?;
    let mut out = Collected { items: Vec::new(), batches: Vec::new(), problems: Vec::new() };
    let mut failed_batches: Vec<(String, Option<String>)> = Vec::new();
    for fact in listed {
        let id = fact.identifier;
        let history = if fact.cancelled {
            None
        } else {
            match src.history.history(&id) {
                Ok(h) => Some(h),
                Err(e) => {
                    out.problems.push(format!("{id}: its history could not be read: {e}"));
                    None
                }
            }
        };
        let mut hand_backs = Vec::new();
        if let (Some(h), Some(state)) = (&history, set.cfg.handed_back.as_deref())
            && enters(h, state)
        {
            match src.reader.work_item(&id) {
                Ok(text) => {
                    let records = records_of(&text.comments, set.trust);
                    hand_backs = pair_hand_backs(h, state, &records.hand_backs);
                    if records.deploy_failed {
                        failed_batches.push((id.clone(), records.deploy_fix));
                    }
                }
                Err(e) => {
                    out.problems.push(format!("{id}: its comments could not be read, so its hand-back reasons are unknown: {e}"));
                    hand_backs = pair_hand_backs(h, state, &[]);
                }
            }
        }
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
    let mut text = String::from("Month    Requests  Lead median  Lead p90  Human wait  Change failure  Hand-backs  Left out\n");
    for r in rows {
        text.push_str(&format!(
            "{:<7}  {:>8}  {:>11}  {:>8}  {:>10}  {:>14}  {:>10}  {:>8}\n",
            r.month,
            r.requests,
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
         Plan Review, In Review and Handed Back; work from before those states existed counts In Review and the time a wait\n\
         label was on. Change failure counts a failed deploy, its fix, or a bug within 7 days of Done. Left out: work items\n\
         whose history could not be read.\n",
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
    let rows = months(&collected.items, &collected.batches, &set.cfg);
    let _ = write!(out, "{}", render(&rows));
    for problem in &collected.problems {
        let _ = writeln!(err, "{problem}");
    }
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
    }

    impl TeamFactsLister for Memory {
        fn list_team_facts(&self, _: &str) -> Result<Vec<TeamWorkItemFacts>, SourceError> {
            if self.fail_listing { Err(SourceError::Status(500)) } else { Ok(self.items.clone()) }
        }
    }
    impl WorkItemHistory for Memory {
        fn history(&self, id: &str) -> Result<Vec<HistoryEvent>, SourceError> {
            self.histories.iter().find(|(i, _)| *i == id).map(|(_, h)| h.clone()).ok_or(SourceError::Status(500))
        }
    }
    impl WorkItemReader for Memory {
        fn work_item(&self, id: &str) -> Result<WorkItemText, SourceError> {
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
                wait_labels: vec![],
            },
            bug_label: Some("Bug"),
            trust,
        }
    }

    fn run(memory: &Memory) -> (LoopOutcome, String, String, Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let trust = Trust::new(["alex".to_string()]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = execute(&Sources { facts: memory, history: memory, reader: memory }, &settings(&trust), &mut store, "o/r", 500, &mut out, &mut err);
        (outcome, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), store, dir)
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

    #[test]
    fn a_work_item_whose_history_cannot_be_read_is_left_out_and_counted_and_the_run_fails() {
        let memory = Memory { items: vec![fact("CLM-1", &[], Some(DEC + 10 * H))], ..Memory::default() };
        let (outcome, out, err, ..) = run(&memory);
        assert!(matches!(outcome, LoopOutcome::Errors { changed: true }));
        assert!(err.contains("CLM-1: its history could not be read"), "{err}");
        assert!(out.contains("2026-12") && out.lines().nth(1).unwrap().trim_end().ends_with("1"), "{out}");
    }

    #[test]
    fn a_failed_deploy_and_its_fix_make_the_work_items_of_the_batch_fail() {
        let history = |done: i64| {
            vec![mv(DEC, None, "Todo"), mv(DEC + H, Some("Todo"), "Handed Back"), mv(DEC + 2 * H, Some("Handed Back"), "Todo"), mv(done, Some("Todo"), "Done")]
        };
        let fix_record = |id: &str| comment(id, DEC + 2 * H, "**Factory \u{b7} deploy-fix** CLM-9");
        let hand = |id: &str| comment(id, DEC + H, "**Factory \u{b7} handed back** (deploy)\n\nthe site is down");
        let memory = Memory {
            items: vec![fact("CLM-1", &[], Some(DEC + 9 * H)), fact("CLM-2", &[], Some(DEC + 9 * H)), fact("CLM-3", &[], Some(DEC + 9 * H))],
            histories: vec![
                ("CLM-1", history(DEC + 9 * H)),
                ("CLM-2", history(DEC + 9 * H)),
                ("CLM-3", vec![mv(DEC, None, "Todo"), mv(DEC + 9 * H, Some("Todo"), "Done")]),
            ],
            comments: vec![("CLM-1", vec![hand("a"), fix_record("b")]), ("CLM-2", vec![hand("c"), fix_record("d")])],
            ..Memory::default()
        };
        let trust = Trust::new(["alex".to_string()]);
        let collected = collect(&Sources { facts: &memory, history: &memory, reader: &memory }, &settings(&trust)).unwrap();
        assert_eq!(collected.batches, [BatchFacts { items: vec!["CLM-1".into(), "CLM-2".into()], fix: Some("CLM-9".into()) }]);
        let rows = months(&collected.items, &collected.batches, &settings(&trust).cfg);
        assert!((rows[0].change_failure_rate - 2.0 / 3.0).abs() < 1e-9);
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
