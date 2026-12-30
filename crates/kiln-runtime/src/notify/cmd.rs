//! `kiln-runtime notify once`: one pass that reminds the people work items wait for.

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;

use kiln_core::tracker::{Assignee, Notifier, SourceError, WorkItemWriter};
use kiln_core::trust::Trust;

use super::{NotifyEnv, NotifyReport, remind_once};
use crate::linear::{LINEAR_URL, LinearClient};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::shared::source::SecretString;

/// What `notify once` was asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotifyArgs {
    pub config: PathBuf,
    pub root: PathBuf,
    pub dry_run: bool,
}

/// `notify once [--dry-run] --config <kiln.toml> [--root <repository>]`.
pub(crate) fn parse(args: &[String], usage: &str) -> Result<NotifyArgs, String> {
    if !matches!((args.first().map(String::as_str), args.get(1).map(String::as_str)), (Some("notify"), Some("once"))) {
        return Err(usage.to_string());
    }
    let mut rest = args.iter().skip(2);
    let (mut config, mut root, mut dry_run) = (None, PathBuf::from("."), false);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--dry-run" => dry_run = true,
            other => return Err(format!("unexpected argument {other}\n{usage}")),
        }
    }
    let config = config.ok_or_else(|| format!("--config is required\n{usage}"))?;
    Ok(NotifyArgs { config, root, dry_run })
}

/// A dry run's notifier and writer: reads who would be told, sends nothing and writes nothing.
struct Silent<'a> {
    real: &'a dyn Notifier,
    would: RefCell<Vec<String>>,
}

impl Notifier for Silent<'_> {
    fn email_of(&self, user_id: &str) -> Result<String, SourceError> {
        self.real.email_of(user_id)
    }
    fn assign_if_unassigned(&self, _: &str, _: &str) -> Result<Assignee, SourceError> {
        Ok(Assignee::Assigned)
    }
    fn mention(&self, id: &str, _: &str, text: &str) -> Result<(), SourceError> {
        self.would.borrow_mut().push(format!("{id}: {}", text.lines().next().unwrap_or_default()));
        Ok(())
    }
}

impl WorkItemWriter for Silent<'_> {
    fn post_comment(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Ok(())
    }
    fn set_state(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Ok(())
    }
    fn add_label(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Ok(())
    }
    fn remove_label(&self, _: &str, _: &str) -> Result<(), SourceError> {
        Ok(())
    }
}

/// Puts the silent parts in place of the real ones that notify and write.
fn silence<'a>(env: &mut NotifyEnv<'a>, silent: &'a Silent<'a>) {
    env.notifier = silent;
    env.writer = silent;
}

fn render(report: &NotifyReport, dry_run: bool) -> String {
    let verb = if dry_run { "would remind" } else { "reminded" };
    let mut text = format!("Notify: {verb} {} work item{}\n", report.reminded.len(), if report.reminded.len() == 1 { "" } else { "s" });
    text.extend(report.reminded.iter().map(|r| format!("  {verb} {r}\n")));
    let verb = if dry_run { "would hand back" } else { "handed back" };
    text.extend(report.handed_back.iter().map(|h| format!("  {verb} {h}\n")));
    text.extend(report.skipped.iter().map(|s| format!("  skipped {s}\n")));
    text.extend(report.errors.iter().map(|e| format!("  error: {e}\n")));
    text
}

/// One reminder pass against the real Linear. A live pass takes `notify.lock` beside the database, so two passes never
/// send the same reminder; a dry run takes none and sends nothing.
pub fn run_notify_loop(args: &LoopArgs, mode: Mode, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    let dry_run = mode == Mode::DryRun;
    let cfg = match crate::linear::team_projects::load_resolved(&args.root, &args.config) {
        Ok(cfg) => cfg,
        Err(message) => return LoopOutcome::Refused(message),
    };
    let notify = match &cfg.notify {
        Ok(notify) => notify,
        Err(problems) => return LoopOutcome::Refused(format!("the pass is refused: the [notify] section has problems: {}", problems.join("; "))),
    };
    let token = match SecretString::from_file(&cfg.tracker_token_file) {
        Ok(token) => token,
        Err(e) => return LoopOutcome::Refused(e.to_string()),
    };
    let _lock = if dry_run {
        None
    } else {
        match crate::pass_lock(&cfg.db_path.with_file_name("notify.lock"), out) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => return LoopOutcome::LockBusy,
            Err(message) => return LoopOutcome::Refused(message),
        }
    };
    let linear = LinearClient::new(LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    let silent = Silent { real: &linear, would: RefCell::new(Vec::new()) };
    let mut env = NotifyEnv::of_tracker(&cfg, notify, &trust, &linear, &super::system_ms);
    if dry_run {
        silence(&mut env, &silent);
    }
    let report = remind_once(&env);
    let _ = write!(out, "{}", render(&report, dry_run));
    for e in &report.errors {
        let _ = writeln!(err, "{e}");
    }
    outcome(&report, dry_run)
}

/// How a pass ended. Only a live one that told somebody or handed a work item back changed something.
fn outcome(report: &NotifyReport, dry_run: bool) -> LoopOutcome {
    let changed = !dry_run && !(report.reminded.is_empty() && report.handed_back.is_empty());
    if report.errors.is_empty() { LoopOutcome::Ok { changed } } else { LoopOutcome::Errors { changed } }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn notify_once_parses_its_options() {
        let a = parse(&v(&["notify", "once", "--dry-run", "--config", "k.toml", "--root", "r"]), "U").unwrap();
        assert_eq!(a, NotifyArgs { config: "k.toml".into(), root: "r".into(), dry_run: true });
        assert!(parse(&v(&["notify", "once"]), "U").unwrap_err().contains("--config is required"));
        assert!(parse(&v(&["notify", "now", "--config", "k"]), "U").is_err());
        assert!(parse(&v(&["notify", "once", "--max", "2", "--config", "k"]), "U").unwrap_err().contains("unexpected argument --max"));
    }

    #[test]
    fn a_report_lists_what_was_reminded_skipped_and_failed() {
        let report = NotifyReport {
            reminded: vec!["CLM-1 (In Review)".into()],
            skipped: vec!["CLM-2: x".into()],
            errors: vec!["CLM-3: y".into()],
            handed_back: vec!["CLM-4 (Spec review)".into()],
        };
        assert_eq!(
            render(&report, false),
            "Notify: reminded 1 work item\n  reminded CLM-1 (In Review)\n  handed back CLM-4 (Spec review)\n  skipped CLM-2: x\n  error: CLM-3: y\n"
        );
        let dry = render(&report, true);
        assert!(dry.starts_with("Notify: would remind 1 work item") && dry.contains("  would hand back CLM-4 (Spec review)\n"), "{dry}");
    }

    #[test]
    fn a_reminder_and_a_hand_back_are_changes_and_a_dry_run_makes_none() {
        let reminded = NotifyReport { reminded: vec!["CLM-1".into()], ..Default::default() };
        let handed_back = NotifyReport { handed_back: vec!["CLM-1".into()], ..Default::default() };
        for report in [&reminded, &handed_back] {
            assert_eq!(outcome(report, false), LoopOutcome::Ok { changed: true });
            assert_eq!(outcome(report, true), LoopOutcome::Ok { changed: false });
        }
        assert_eq!(outcome(&NotifyReport::default(), false), LoopOutcome::Ok { changed: false });
        let failed = NotifyReport { errors: vec!["x".into()], ..handed_back };
        assert_eq!(outcome(&failed, false), LoopOutcome::Errors { changed: true });
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        let trust = Trust::new(["bot".to_string()]);
        let tracker = crate::notify::testkit::Scripted { items: vec![], entered: 0, comments: vec![], fail_notify: false, calls: RefCell::default() };
        let mut env = crate::notify::testkit::scripted_env(&cfg, &trust, &tracker, &|| 0);
        let silent = Silent { real: &tracker, would: RefCell::default() };
        silence(&mut env, &silent);
        env.notifier.mention("CLM-1", "ada@example.com", "Waiting.").unwrap();
        env.notifier.assign_if_unassigned("CLM-1", "ada@example.com").unwrap();
        env.writer.add_label("CLM-1", "needs-review").unwrap();
        env.writer.remove_label("CLM-1", "needs-review").unwrap();
        env.writer.post_comment("CLM-1", "text").unwrap();
        env.writer.set_state("CLM-1", "Handed Back").unwrap();
        assert!(tracker.calls.borrow().is_empty(), "{:?}", tracker.calls.borrow());
        assert_eq!(*silent.would.borrow(), ["CLM-1: Waiting."]);
        // Who would be told is still asked of the tracker.
        assert_eq!(env.notifier.email_of("u-ada").unwrap(), "u-ada@example.com");
    }
}
