//! The silent-source warning: when sweeps keep finding changes that no webhook announced, say so once per window.

use std::io::Write;

use kiln_core::hooks::Source;
use kiln_core::wake::{should_warn, silent};

use crate::config::daemon::HooksConfig;
use crate::loops::LoopOutcome;
use crate::store::{Store, StoreError};

/// Whether a run found changes the webhooks should have announced: a run that acted, even if it then had errors.
pub fn outcome_found_changes(o: &LoopOutcome) -> bool {
    matches!(
        o,
        LoopOutcome::Ok { changed: true } | LoopOutcome::Errors { changed: true }
    )
}

/// The log line for a silent source, `quiet_min` minutes without a delivery. It holds no secret, address or payload.
fn line(source: Source, quiet_min: i64) -> String {
    match source {
        Source::Github => {
            format!(
                "kiln daemon: warning: no GitHub webhook delivery for {quiet_min} min although sweeps found changes; check the webhook and the tunnel"
            )
        }
        // Linear's signing and payload shape are not confirmed, so its silence is only information.
        Source::Linear => {
            format!(
                "kiln daemon: info: no Linear webhook delivery for {quiet_min} min although sweeps found changes (Linear delivery is not yet confirmed)"
            )
        }
    }
}

/// Records what a sweep found against each webhook source: sets its `silent` flag, and writes one line to `log` (and
/// remembers it in `last_warned`, which survives a restart) when it is silent and not warned about within the window.
pub fn note_sweep_result(
    store: &Store,
    found_changes: bool,
    now: i64,
    started_at: i64,
    cfg: &HooksConfig,
    log: &mut dyn Write,
) -> Result<(), StoreError> {
    for source in [Source::Github, Source::Linear] {
        let row = store.hook_source(source)?;
        let is_silent = silent(
            row.last_delivery,
            started_at,
            found_changes,
            now,
            cfg.silent_secs,
        );
        let warn = is_silent && should_warn(row.last_warned, now, cfg.silent_secs);
        if warn {
            let quiet_min =
                (i128::from(now) - i128::from(row.last_delivery.unwrap_or(started_at))) / 60;
            // A log that cannot be written must not stop the sweep; the flag and the window are still recorded.
            let _ = writeln!(
                log,
                "{}",
                line(source, i64::try_from(quiet_min).unwrap_or(i64::MAX))
            );
        }
        if is_silent != row.silent || warn {
            store.set_hook_source_silence(source, is_silent, warn.then_some(now))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg(silent_secs: u64) -> HooksConfig {
        HooksConfig {
            listen_port: 8731,
            public_host: "hooks.example".into(),
            github_secret_file: PathBuf::from("g"),
            linear_secret_file: PathBuf::from("l"),
            linear_org: "org".into(),
            default_branch: "main".into(),
            silent_secs,
            capture: false,
        }
    }

    fn open() -> (tempfile::TempDir, PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let store = Store::open(&path).unwrap();
        (dir, path, store)
    }

    fn run(store: &Store, found: bool, now: i64, started: i64, secs: u64) -> String {
        let mut log = Vec::new();
        note_sweep_result(store, found, now, started, &cfg(secs), &mut log).unwrap();
        String::from_utf8(log).unwrap()
    }

    #[test]
    fn silent_only_when_the_sweep_found_changes() {
        let (_d, _p, store) = open();
        assert_eq!(run(&store, false, 10_000, 0, 900), "");
        assert!(!store.hook_source(Source::Github).unwrap().silent);
        let out = run(&store, true, 10_000, 0, 900);
        assert!(out.contains("GitHub"), "{out}");
        assert!(store.hook_source(Source::Github).unwrap().silent);
        // A later sweep that finds nothing clears the flag.
        run(&store, false, 10_100, 0, 900);
        assert!(!store.hook_source(Source::Github).unwrap().silent);
    }

    #[test]
    fn never_heard_counts_from_start_up() {
        let (_d, _p, store) = open();
        // Started 100 s ago: not yet silent, even though the source never delivered.
        assert_eq!(run(&store, true, 1000, 900, 900), "");
        assert!(!store.hook_source(Source::Github).unwrap().silent);
        // Started 1000 s ago: silent.
        assert!(!run(&store, true, 1900, 900, 900).is_empty());
        assert!(store.hook_source(Source::Linear).unwrap().silent);
    }

    #[test]
    fn warning_fires_once_per_window_and_survives_a_restart() {
        let (_d, path, store) = open();
        let first = run(&store, true, 2000, 0, 900);
        assert_eq!(first.matches("GitHub").count(), 1, "{first}");
        assert!(first.contains("for 33 min"), "{first}");
        assert_eq!(run(&store, true, 2500, 0, 900), "");
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            run(&store, true, 2600, 0, 900),
            "",
            "a restart must not re-warn within the window"
        );
        let later = run(&store, true, 2000 + 900, 0, 900);
        assert_eq!(later.matches("GitHub").count(), 1, "{later}");
    }

    #[test]
    fn a_flip_flop_of_found_nothing_found_warns_once_per_window() {
        let (_d, _p, store) = open();
        let first = run(&store, true, 2000, 0, 900);
        assert_eq!(first.matches("GitHub").count(), 1, "{first}");
        assert_eq!(run(&store, false, 2100, 0, 900), "");
        let row = store.hook_source(Source::Github).unwrap();
        assert_eq!((row.silent, row.last_warned), (false, Some(2000)));
        assert_eq!(run(&store, true, 2200, 0, 900), "");
        assert_eq!(
            store.hook_source(Source::Github).unwrap().last_warned,
            Some(2000)
        );
    }

    #[test]
    fn a_delivering_source_is_not_silent() {
        let (_d, _p, store) = open();
        run(&store, true, 5000, 0, 900);
        assert!(store.hook_source(Source::Github).unwrap().silent);
        store.touch_hook_source(Source::Github, 4990).unwrap();
        let out = run(&store, true, 5000, 0, 900);
        assert!(!out.contains("GitHub"), "{out}");
        assert!(!store.hook_source(Source::Github).unwrap().silent);
        // Linear, which never delivered, is still silent.
        assert!(store.hook_source(Source::Linear).unwrap().silent);
    }

    #[test]
    fn linear_silence_is_logged_as_info_not_warning() {
        let (_d, _p, store) = open();
        let out = run(&store, true, 5000, 0, 900);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_eq!(
            lines[0],
            "kiln daemon: warning: no GitHub webhook delivery for 83 min although sweeps found changes; check the webhook and the tunnel"
        );
        assert_eq!(
            lines[1],
            "kiln daemon: info: no Linear webhook delivery for 83 min although sweeps found changes (Linear delivery is not yet confirmed)"
        );
        assert!(!out.contains("hooks.example"));
    }

    #[test]
    fn outcome_found_changes_only_for_changed_runs() {
        assert!(outcome_found_changes(&LoopOutcome::Ok { changed: true }));
        assert!(outcome_found_changes(&LoopOutcome::Errors {
            changed: true
        }));
        assert!(!outcome_found_changes(&LoopOutcome::Ok { changed: false }));
        assert!(!outcome_found_changes(&LoopOutcome::Errors {
            changed: false
        }));
        assert!(!outcome_found_changes(&LoopOutcome::LockBusy));
        assert!(!outcome_found_changes(&LoopOutcome::Refused("x".into())));
    }
}
