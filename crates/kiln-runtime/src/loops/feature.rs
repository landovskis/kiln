//! The feature loop as a plain function, which the daemon calls. It runs once per product, in the clone of the product's
//! primary repository, as intake does.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kiln_core::station::Reply;
use kiln_core::trust::Trust;

use crate::config::Config;
use crate::feature::answers::{BreakdownAnswer, FeatureAnswer, ReviewAnswer};
use crate::feature::failures::{FailedSteps, FailureLog};
use crate::feature::pass::{FeatureEnv, FeatureReport, feature_once, settings};
use crate::feature::{ClaudeFeatureStations, FeatureMode, FeatureStations, ReviewMode};
use crate::intake::station_host;
use crate::linear::LINEAR_URL;
use crate::loops::ideate::{ProductEnd, ideate_each_product};
use crate::loops::{LoopArgs, LoopOutcome, Mode};
use crate::sandbox;
use crate::shared::shell::RealShell;
use crate::shared::source::SecretString;

/// Why a feature pass may not run, or `Ok`: it needs `[feature] enabled = true` and the feature statuses. A dry run needs
/// them too, since without them there is nothing to read.
pub(crate) fn feature_refusal(cfg: &Config) -> Result<(), String> {
    settings(cfg).map(|_| ()).map_err(|why| format!("the pass is refused: {why}"))
}

/// The feature loop's lock sits beside the database, next to the other loops'.
pub(crate) fn feature_lock_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("feature.lock")
}

/// One feature pass over every product against the real Linear, Docker sandboxes and clock, written to `out` and `err`.
/// `Mode::DryRun` takes no lock, opens no database and runs no station.
///
/// A pass that Claude stopped (the login or the usage limit) ends the run: the products after it are left out.
///
/// `changed` is true when a live pass took a step on a work item.
pub fn run_feature_loop(args: &LoopArgs, mode: Mode, out: &mut dyn Write, err: &mut dyn Write) -> LoopOutcome {
    ideate_each_product(
        args,
        &RealShell { interrupted: sandbox::interrupted },
        err,
        &|a| crate::linear::team_projects::load_resolved(&a.root, &a.config),
        &mut |_, cfg, err| {
            feature_pass_once(&cfg, LINEAR_URL, mode, out, err).unwrap_or_else(|message| ProductEnd { outcome: LoopOutcome::Refused(message), stopped: false })
        },
    )
}

/// Stands in for the stations and the count of failed steps in a dry run, which reaches neither.
struct DryRun;

const NOT_IN_A_DRY_RUN: &str = "a dry run calls no station and counts no failure";

impl FeatureStations for DryRun {
    fn feature(&self, _: &str, _: FeatureMode, _: &str) -> Reply<FeatureAnswer> {
        Reply::Failed(NOT_IN_A_DRY_RUN.to_string())
    }
    fn review(&self, _: &str, _: ReviewMode, _: &str) -> Reply<ReviewAnswer> {
        Reply::Failed(NOT_IN_A_DRY_RUN.to_string())
    }
    fn breakdown(&self, _: &str, _: &str) -> Reply<BreakdownAnswer> {
        Reply::Failed(NOT_IN_A_DRY_RUN.to_string())
    }
}

impl FailureLog for DryRun {
    fn failed_steps(&self, _: &str) -> Result<Option<FailedSteps>, String> {
        Err(NOT_IN_A_DRY_RUN.to_string())
    }
    fn set_failed_steps(&self, _: &str, _: &FailedSteps) -> Result<(), String> {
        Err(NOT_IN_A_DRY_RUN.to_string())
    }
    fn clear_failed_steps(&self, _: &str) -> Result<(), String> {
        Err(NOT_IN_A_DRY_RUN.to_string())
    }
}

/// The text of a pass, and whether it succeeded: not when a step failed or Claude stopped it.
fn render_report(report: &FeatureReport, dry_run: bool) -> (String, bool) {
    let steps = match report.lines.len() {
        1 => "1 step".to_string(),
        n => format!("{n} steps"),
    };
    let mut text = if dry_run {
        format!("Feature dry run: {steps} would be taken, {} left alone\n", report.skipped.len())
    } else {
        format!("Feature: {steps}, {} handed back, {} left alone\n", report.handed_back, report.skipped.len())
    };
    text.extend(report.lines.iter().map(|l| format!("  {l}\n")));
    text.extend(report.notes.iter().map(|n| format!("  {n}\n")));
    text.extend(report.skipped.iter().map(|s| format!("  skipped {s}\n")));
    text.extend(report.errors.iter().map(|e| format!("  error: {e}\n")));
    if let Some(stop) = &report.stop {
        text.push_str(&format!("  stopped: {}: {}\n", stop.phrase, stop.detail));
    }
    (text, report.errors.is_empty() && report.stop.is_none())
}

/// One pass for one product's configuration. `Err` is a refusal.
fn feature_pass_once(cfg: &Config, linear_url: &str, mode: Mode, out: &mut dyn Write, err: &mut dyn Write) -> Result<ProductEnd, String> {
    let dry_run = mode == Mode::DryRun;
    feature_refusal(cfg)?;
    let token = SecretString::from_file(&cfg.tracker_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = super::filing_client(cfg, linear_url, token);
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);

    // A dry run opens no database and takes no lock: it leaves nothing behind.
    let (mut _lock, mut store) = (None, None);
    if !dry_run {
        match crate::begin_live_pass_with(&feature_lock_path(&cfg.db_path), &cfg.db_path, out)? {
            Some((l, st)) => (_lock, store) = (Some(l), Some(st)),
            None => return Ok(ProductEnd { outcome: LoopOutcome::LockBusy, stopped: false }),
        }
    }
    // Only a live pass makes sandboxes: a dry run needs no `[sandbox]` and touches no container.
    let mut backends = None;
    let mut claude = None;
    if let Some(store) = &store {
        let runner = crate::station_config_refusal(cfg)?;
        crate::require_allowed_writer(&linear, &cfg.allowed_authors)?;
        let (docker, stale) = &*backends.insert(sandbox::backends(cfg).map_err(|why| format!("the sandboxes cannot be made: {why}"))?);
        // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
        sandbox::install_signal_handlers();
        station_host::prepare_host(runner, docker, stale, &sandbox::Process, &now, err)?;
        claude = Some(ClaudeFeatureStations { repo: &cfg.repo, factory_dir: &cfg.factory_dir, runner, sandbox: docker, store, now: &now, secrets: &secrets });
    }

    let trust = Trust::new(cfg.allowed_authors.iter().cloned());
    crate::shared::states::refuse_missing_states(&linear, cfg, true)?;
    let notify = crate::notify::live_env(cfg, &trust, &linear)?;
    let env = FeatureEnv {
        cfg,
        trust: &trust,
        queue: &linear,
        reader: &linear,
        writer: &linear,
        creator: &linear,
        history: &linear,
        identity: &linear,
        stations: claude.as_ref().map_or(&DryRun as &dyn FeatureStations, |c| c),
        failures: store.as_ref().map_or(&DryRun as &dyn FailureLog, |s| s),
        notify: Some(&notify),
        secrets: &secrets,
        interrupted: &sandbox::interrupted,
        dry_run,
    };
    let report = feature_once(&env);
    let (text, ok) = render_report(&report, dry_run);
    let _ = write!(out, "{text}");
    Ok(product_end(&report, dry_run, ok))
}

/// How a pass ended. Only a live one that took a step changed something.
fn product_end(report: &FeatureReport, dry_run: bool, ok: bool) -> ProductEnd {
    let changed = !dry_run && !report.lines.is_empty();
    ProductEnd { outcome: if ok { LoopOutcome::Ok { changed } } else { LoopOutcome::Errors { changed } }, stopped: report.stop.is_some() }
}

/// A configuration with a feature loop, for the tests of what starts it.
#[cfg(test)]
pub(crate) mod testkit {
    use crate::config::{Config, FeatureConfig};
    use kiln_core::place::FeatureStates;

    pub fn settings(enabled: bool) -> FeatureConfig {
        FeatureConfig { enabled, question_rounds: 3, review_rounds: 3, max_per_pass: 3, max_tasks: 10, max_record_chars: 30_000 }
    }

    pub fn statuses(cfg: &mut Config) {
        cfg.place.handed_back = Some("Handed Back".into());
        cfg.place.feature = Some(FeatureStates {
            ideating: "Ideating".into(),
            needs_answers: "Needs answers".into(),
            spec_review: "Spec review".into(),
            spec_approved: "Spec approved".into(),
            in_delivery: "In delivery".into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::Recorder;
    use crate::shared::testutil::serve;
    use kiln_core::task::Stop;
    use kiln_core::tracker::{OwnIdentity, WorkItemCreator};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    /// A configuration with the loop on, whose token and database are in `dir`.
    fn cfg(dir: &Path, enabled: bool) -> Config {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.feature = Ok(testkit::settings(enabled));
        testkit::statuses(&mut cfg);
        cfg.notify = Ok(crate::notify::testkit::owner("ada@example.com"));
        cfg.allowed_authors = vec!["u-kiln".into(), "u-ada".into()];
        cfg.db_path = dir.join("state/kiln.db");
        cfg.tracker_token_file = dir.join("token");
        std::fs::write(&cfg.tracker_token_file, "lin_api_SECRET").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cfg.tracker_token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        cfg
    }

    /// A Linear that knows Kiln as `u-kiln` and holds CLM-1, a trusted person's request in Ideating; and every query it got.
    fn linear() -> (String, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let url = serve(move |_, req| {
            let query = req["query"].as_str().unwrap_or_default().to_string();
            log.lock().unwrap().push(query.clone());
            let end = json!({"hasNextPage": false, "endCursor": null});
            let ada = json!({"id": "u-ada", "app": false});
            let data: Value = if query.contains("viewer") {
                json!({"viewer": {"id": "u-kiln"}})
            } else if query.contains("teams(") {
                let names = ["Todo", "Handed Back", "Ideating", "Needs answers", "Spec review", "Spec approved", "In delivery", "Canceled"];
                let states: Vec<Value> = names.iter().map(|n| json!({"id": format!("s-{n}"), "name": n})).collect();
                json!({"teams": {"nodes": [{"id": "t", "name": "Cityloom", "states": {"nodes": states, "pageInfo": end}}], "pageInfo": end}})
            } else if query.contains("issues(") {
                let nodes = if req["variables"]["state"] == "Ideating" {
                    vec![json!({"identifier": "CLM-1", "title": "A bus map", "priority": 0, "createdAt": "2026-12-01T10:00:00.000Z", "branchName": "b",
                        "state": {"name": "Ideating"}, "labels": {"nodes": []}, "project": null, "children": {"nodes": []},
                        "inverseRelations": {"nodes": [], "pageInfo": end}})]
                } else {
                    vec![]
                };
                json!({"issues": {"nodes": nodes, "pageInfo": end}})
            } else if query.contains("history(") {
                let moved = json!({"createdAt": "2026-12-01T10:00:00.000Z", "actor": ada, "botActor": null, "fromState": null,
                    "toState": {"name": "Ideating"}, "addedLabels": null, "removedLabels": null});
                json!({"issue": {"history": {"nodes": [moved], "pageInfo": end}}})
            } else if query.contains("creator") {
                json!({"issue": {"creator": ada, "botActor": null}})
            } else {
                json!({"issue": {"id": "uuid-1", "identifier": "CLM-1", "title": "A bus map", "state": {"name": "Ideating"}, "description": "Build it.",
                    "labels": {"nodes": []}, "comments": {"nodes": [], "pageInfo": end}}})
            };
            (200, json!({"data": data}).to_string())
        });
        (url, asked)
    }

    fn run(cfg: &Config, url: &str, mode: Mode) -> (Result<LoopOutcome, String>, String) {
        let mut out = Vec::new();
        let ended = feature_pass_once(cfg, url, mode, &mut out, &mut Vec::new());
        (ended.map(|end| end.outcome), String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_feature_loop_is_skipped_when_not_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let (url, asked) = linear();
        for mode in [Mode::Live, Mode::DryRun] {
            let why = run(&cfg(dir.path(), false), &url, mode).0.unwrap_err();
            assert!(why.starts_with("the pass is refused: ") && why.contains("[feature] enabled is not true"), "{why}");
        }
        assert!(asked.lock().unwrap().is_empty(), "nothing is read");
        assert!(!dir.path().join("state").exists(), "no lock and no database");
    }

    #[test]
    fn a_configuration_with_no_notify_section_refuses_the_pass() {
        let dir = tempfile::tempdir().unwrap();
        let (url, asked) = linear();
        let mut cfg = cfg(dir.path(), true);
        cfg.notify = Ok(Default::default());
        for mode in [Mode::Live, Mode::DryRun] {
            let why = run(&cfg, &url, mode).0.unwrap_err();
            assert!(why.starts_with("the pass is refused: ") && why.contains("[notify]"), "{why}");
        }
        assert!(asked.lock().unwrap().is_empty(), "nothing is read");
        // One that names nobody is enough: the person who made a request is told of it.
        cfg.notify = Ok(crate::notify::config::NotifyConfig { owner: None, ..crate::notify::testkit::owner("") });
        assert_eq!(run(&cfg, &url, Mode::DryRun).0, Ok(LoopOutcome::Ok { changed: false }));
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (url, asked) = linear();
        let (ended, out) = run(&cfg(dir.path(), true), &url, Mode::DryRun);
        assert_eq!(ended, Ok(LoopOutcome::Ok { changed: false }), "{out}");
        assert!(out.starts_with("Feature dry run: ") && out.contains("CLM-1: would "), "{out}");
        assert!(asked.lock().unwrap().iter().all(|q| !q.contains("mutation")), "{asked:?}");
        assert!(!dir.path().join("state").exists(), "no lock and no database");
    }

    #[test]
    fn a_second_pass_while_one_runs_is_skipped_saying_so() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path(), true);
        let (url, asked) = linear();
        assert_eq!(feature_lock_path(&cfg.db_path), dir.path().join("state/feature.lock"));
        let held = crate::begin_live_pass_with(&feature_lock_path(&cfg.db_path), &cfg.db_path, &mut Vec::new()).unwrap().unwrap();
        let (ended, out) = run(&cfg, &url, Mode::Live);
        assert_eq!(ended, Ok(LoopOutcome::LockBusy));
        assert!(out.contains("another pass is running"), "{out}");
        assert!(asked.lock().unwrap().is_empty());
        // Once it is over a pass goes on: here to the runner, which this configuration has not.
        drop(held);
        assert_eq!(run(&cfg, &url, Mode::Live).0.unwrap_err(), crate::station_config_refusal(&cfg).err().unwrap());
    }

    #[test]
    fn the_live_wiring_finds_what_it_filed_and_knows_kiln() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path(), true);
        cfg.place.intake = "Next up".into();
        let (url, asked) = linear();
        let client = super::super::filing_client(&cfg, &url, SecretString::new("lin_api_SECRET".into()));
        assert!(client.looks_in("Next up") && client.looks_in("Triage"));
        assert_eq!(client.own_user_id().unwrap(), "u-kiln");
        // The pass itself, with a client that did not look there, or no identity, would be refused.
        let (ended, out) = run(&cfg, &url, Mode::DryRun);
        assert_eq!(ended, Ok(LoopOutcome::Ok { changed: false }), "{out}");
        assert!(asked.lock().unwrap().iter().any(|q| q.contains("viewer")));
    }

    #[test]
    fn a_status_the_team_lacks_refuses_the_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path(), true);
        cfg.place.feature.as_mut().unwrap().spec_review = "Review the spec".into();
        let why = run(&cfg, &linear().0, Mode::DryRun).0.unwrap_err();
        assert!(why.contains("Review the spec") && why.contains("linear.states.specReview"), "{why}");
    }

    #[test]
    fn only_a_live_pass_that_took_a_step_changed_something() {
        let idle = FeatureReport::default();
        let stepped = FeatureReport { lines: vec!["CLM-1: a step".into()], ..Default::default() };
        assert_eq!(product_end(&stepped, false, true).outcome, LoopOutcome::Ok { changed: true });
        assert_eq!(product_end(&stepped, false, false).outcome, LoopOutcome::Errors { changed: true });
        assert_eq!(product_end(&stepped, true, true).outcome, LoopOutcome::Ok { changed: false });
        assert_eq!(product_end(&idle, false, true).outcome, LoopOutcome::Ok { changed: false });
    }

    #[test]
    fn a_reminder_is_no_step_and_changes_nothing() {
        let reminded = FeatureReport { notes: vec!["notify: reminded CLM-1 (Spec review)".into()], ..Default::default() };
        assert_eq!(product_end(&reminded, false, true).outcome, LoopOutcome::Ok { changed: false });
    }

    #[test]
    fn a_claude_stop_leaves_out_the_products_after_it_and_an_error_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kiln.toml");
        let product = |name: &str| format!("[[products]]\nname = \"{name}\"\nteam = \"{name}\"\n[[products.repos]]\nrepo = \"o/{name}\"\n");
        std::fs::write(&config, format!("[workspace]\ndir = \"{}\"\n{}{}", dir.path().join("ws").display(), product("a"), product("b"))).unwrap();
        let args = LoopArgs { config, root: dir.path().join("root") };
        let stopped = FeatureReport { stop: Some(Stop { phrase: "Claude login failed", detail: "expired".into() }), ..Default::default() };
        let failed = FeatureReport { errors: vec!["CLM-3: down".into()], ..Default::default() };
        for (report, products) in [(stopped, 1), (failed, 2)] {
            let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
            let mut ran = 0;
            let load = |_: &LoopArgs| Ok(crate::shared::testutil::config(vec![]));
            ideate_each_product(&args, &shell, &mut Vec::new(), &load, &mut |_, _, _| {
                ran += 1;
                product_end(&report, false, false)
            });
            assert_eq!(ran, products, "{report:?}");
        }
    }

    #[test]
    fn a_report_lists_what_was_done_left_alone_and_failed() {
        let done = FeatureReport {
            lines: vec!["CLM-1: draft 1 of the PRD is posted".into()],
            skipped: vec!["CLM-2: waits".into()],
            notes: vec!["notify: reminded CLM-3 (Spec review)".into()],
            handed_back: 1,
            ..Default::default()
        };
        let (text, ok) = render_report(&done, false);
        assert!(ok);
        assert_eq!(
            text,
            "Feature: 1 step, 1 handed back, 1 left alone\n  CLM-1: draft 1 of the PRD is posted\n  notify: reminded CLM-3 (Spec review)\n  skipped CLM-2: waits\n"
        );
        assert!(render_report(&done, true).0.starts_with("Feature dry run: 1 step would be taken, 1 left alone\n"));
        let failed = FeatureReport { errors: vec!["CLM-3: down".into()], ..Default::default() };
        assert_eq!(render_report(&failed, false), ("Feature: 0 steps, 0 handed back, 0 left alone\n  error: CLM-3: down\n".to_string(), false));
        let stopped = FeatureReport { stop: Some(Stop { phrase: "Claude login failed", detail: "expired".into() }), ..Default::default() };
        let (text, ok) = render_report(&stopped, false);
        assert!(!ok && text.contains("  stopped: Claude login failed: expired\n"), "{text}");
    }
}
