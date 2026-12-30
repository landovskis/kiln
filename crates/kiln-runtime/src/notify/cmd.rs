//! `kiln-runtime notify once`: one pass that reminds the people work items wait for.

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;

use kiln_core::tracker::{Assignee, Notifier, SourceError};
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

/// A dry run's notifier: says what it would send and sends nothing.
struct Silent {
    would: RefCell<Vec<String>>,
}

impl Notifier for Silent {
    fn assign_if_unassigned(&self, _: &str, _: &str) -> Result<Assignee, SourceError> {
        Ok(Assignee::Assigned)
    }
    fn mention(&self, id: &str, _: &str, text: &str) -> Result<(), SourceError> {
        self.would.borrow_mut().push(format!("{id}: {}", text.lines().next().unwrap_or_default()));
        Ok(())
    }
}

fn render(report: &NotifyReport, dry_run: bool) -> String {
    let verb = if dry_run { "would remind" } else { "reminded" };
    let mut text = format!("Notify: {verb} {} work item{}\n", report.reminded.len(), if report.reminded.len() == 1 { "" } else { "s" });
    text.extend(report.reminded.iter().map(|r| format!("  {verb} {r}\n")));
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
    let silent = Silent { would: RefCell::new(Vec::new()) };
    let mut env = NotifyEnv::of_tracker(&cfg, notify, &trust, &linear, &super::system_ms);
    if dry_run {
        env.notifier = &silent;
    }
    let report = remind_once(&env);
    let _ = write!(out, "{}", render(&report, dry_run));
    for e in &report.errors {
        let _ = writeln!(err, "{e}");
    }
    if report.errors.is_empty() {
        LoopOutcome::Ok { changed: !dry_run && !report.reminded.is_empty() }
    } else {
        LoopOutcome::Errors { changed: !dry_run && !report.reminded.is_empty() }
    }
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
        let report = NotifyReport { reminded: vec!["CLM-1 (In Review)".into()], skipped: vec!["CLM-2: x".into()], errors: vec!["CLM-3: y".into()] };
        assert_eq!(render(&report, false), "Notify: reminded 1 work item\n  reminded CLM-1 (In Review)\n  skipped CLM-2: x\n  error: CLM-3: y\n");
        assert!(render(&report, true).starts_with("Notify: would remind 1 work item"));
    }
}
