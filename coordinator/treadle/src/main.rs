mod claude_cmd;
mod cleanup;
mod config;
mod deploy_github;
mod deploy_pass;
mod gitfacts;
mod github;
mod linear;
mod projects;
mod runner;
mod sandbox;
mod selfcheck;
mod shadow;
mod site;
mod source;
mod source_repo;
mod status;
mod store;
#[cfg(test)]
mod testutil;
mod triage_cmd;
mod write;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use config::Config;
use deploy_github::{DeployReads, LocalGit};
use deploy_pass::{Action, LocalWorktrees, PassReport, Reads, Writes, deploy_once};
use shadow::ShadowReport;
use site::Site;
use source::SecretString;
use treadle_core::trust::Trust;

const USAGE: &str = "usage:
  treadle shadow once --config <treadle.toml> [--root <repository>]
  treadle shadow compare <status.md> --config <treadle.toml> [--root <repository>]
  treadle deploy once [--apply] --config <treadle.toml> [--root <repository>]
  treadle station run triage <ISSUE> --config <treadle.toml> [--root <repository>]
  treadle triage compare [--limit <N>] --config <treadle.toml> [--root <repository>]";

/// The exit code of a station command that Ctrl-C or SIGTERM ended (128 + SIGINT, as a shell reports it).
const EXIT_INTERRUPTED: u8 = 130;

/// The live site the deploy loop probes (`.claude/agents/deploy.md`, step 3).
const SITE: &str = "https://cityloom.app";

struct Args {
    status_file: Option<PathBuf>,
    config: PathBuf,
    root: PathBuf,
    /// `deploy once` rather than `shadow`.
    deploy: bool,
    /// `--apply`: act, when `owners.json` gives the loop to Treadle. Without it, a dry run.
    apply: bool,
    /// `station run triage` or `triage compare`.
    triage: Option<triage_cmd::TriageCmd>,
}

/// `station run triage <ISSUE>` and `triage compare [--limit N]`.
fn parse_triage(args: &[String]) -> Result<Args, String> {
    let mut rest = args.iter();
    let command = match (rest.next().map(String::as_str), rest.next().map(String::as_str), rest.next().map(String::as_str)) {
        (Some("station"), Some("run"), Some("triage")) => None,
        (Some("triage"), Some("compare"), _) => Some(triage_cmd::DEFAULT_LIMIT),
        _ => return Err(USAGE.to_string()),
    };
    // `triage compare` has no further positional word, so the third word was already an option.
    let mut rest = args.iter().skip(if command.is_some() { 2 } else { 3 });
    let (mut config, mut root, mut limit, mut identifier) = (None, PathBuf::from("."), command, None);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--limit" if limit.is_some() => {
                let n = rest.next().ok_or("--limit needs a number")?;
                limit = Some(n.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--limit must be a whole number above 0, not {n}"))?);
            }
            other if command.is_none() && identifier.is_none() && triage_cmd::valid_identifier(other) => identifier = Some(other.to_string()),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    let triage = match (limit, identifier) {
        (Some(limit), None) => triage_cmd::TriageCmd::Compare { limit },
        (None, Some(identifier)) => triage_cmd::TriageCmd::Run { identifier },
        _ => return Err(format!("station run triage needs an issue identifier such as CLM-12\n{USAGE}")),
    };
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file: None, config, root, deploy: false, apply: false, triage: Some(triage) })
}

fn parse(args: &[String]) -> Result<Args, String> {
    if matches!(args.first().map(String::as_str), Some("station" | "triage")) {
        return parse_triage(args);
    }
    let mut rest = args.iter();
    let deploy = match rest.next().map(String::as_str) {
        Some("shadow") => false,
        Some("deploy") => true,
        _ => return Err(USAGE.to_string()),
    };
    let command = match (deploy, rest.next().map(String::as_str)) {
        (false, Some(c @ ("once" | "compare"))) => c.to_string(),
        (true, Some("once")) => "once".to_string(),
        _ => return Err(USAGE.to_string()),
    };
    let (mut status_file, mut config, mut root, mut apply) = (None, None, PathBuf::from("."), false);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            "--apply" if deploy => apply = true,
            other if command == "compare" && status_file.is_none() && !other.starts_with("--") => status_file = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if command == "compare" && status_file.is_none() {
        return Err(format!("compare needs a status file\n{USAGE}"));
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file, config, root, deploy, apply, triage: None })
}

/// Runs one pass against the real sources. The token is read only once the
/// configuration, which checks the token file's mode, has loaded.
fn run_pass(args: &Args) -> Result<(Config, ShadowReport), String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let issues = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let git = gitfacts::GitFacts::new(cfg.worktrees.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let report = shadow::shadow_once(&cfg, &issues, &prs, &git, &store, i64::try_from(now).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    Ok((cfg, report))
}

/// The text `shadow once` prints, and whether it succeeded: not when a project
/// or team, or an issue, could not be read (the table is printed all the same).
fn once_result(report: &ShadowReport, cfg: &Config) -> (String, bool) {
    (status::render_status(report, cfg), report.errors.is_empty())
}

/// Whether this run is a dry run: always, unless `--apply` was given and
/// `owners.json` gives the deploy loop to Treadle. `--apply` without that is
/// refused, so the skill and Treadle never both act.
fn deploy_dry_run(root: &Path, apply: bool) -> Result<bool, String> {
    if !apply {
        return Ok(true);
    }
    match config::owner(root, "deploy")?.as_str() {
        "treadle" => Ok(false),
        owner => Err(format!(
            "--apply is refused: .claude/factory/owners.json gives the deploy loop to \"{owner}\", not \"treadle\"; run without --apply for a dry run"
        )),
    }
}

/// One line of the dry run or the pass for an action.
fn describe(action: &Action) -> String {
    match action {
        Action::PostDeployed { identifier, merge_sha, nothing_to_deploy, .. } => {
            let note = if *nothing_to_deploy { " (nothing to deploy)" } else { "" };
            format!("post deployed{note}, close {identifier} ({merge_sha})")
        }
        Action::HandBack { identifier, merge_sha, .. } => format!("hand back {identifier} (deploy failed, {merge_sha})"),
        Action::Finish { identifier, merge_sha, .. } => format!("finish {identifier}: close and remove its worktree ({merge_sha})"),
        Action::Wait { merge_sha, why } => format!("wait {merge_sha}: {why}"),
    }
}

/// The text of a pass, and whether it succeeded: not when a read failed, or
/// (not a dry run) a step did.
fn render_pass(report: &PassReport, dry_run: bool) -> (String, bool) {
    let mut out = String::new();
    let verb = if dry_run { "would " } else { "" };
    if report.plan.actions.is_empty() {
        out.push_str("nothing to do\n");
    }
    for action in &report.plan.actions {
        let waits = matches!(action, Action::Wait { .. });
        out.push_str(&format!("{}{}\n", if waits { "" } else { verb }, describe(action)));
    }
    for e in &report.plan.errors {
        out.push_str(&format!("error: {e}\n"));
    }
    for f in &report.failures {
        out.push_str(&format!("error: {f}\n"));
    }
    if dry_run {
        out.push_str(
            "dry run: nothing was changed in Linear, the worktrees or the Treadle database (origin/main was fetched: its remote-tracking ref is updated)\n",
        );
    }
    (out, report.plan.errors.is_empty() && report.failures.is_empty())
}

/// The Treadle database, opened (and so created) only when applying: a dry run
/// leaves no file or folder behind.
fn open_store(path: &Path, dry_run: bool) -> Result<Option<store::Store>, String> {
    if dry_run {
        return Ok(None);
    }
    store::Store::open(path).map(Some).map_err(|e| e.to_string())
}

/// Whether the key may write: its user must be an allowed author, or Treadle's
/// own `deployed` records would not be trusted and every pass would post another.
fn require_allowed_writer(linear: &linear::LinearClient, allowed_authors: &[String]) -> Result<(), String> {
    let viewer = linear.viewer_id().map_err(|e| format!("the Linear key's user could not be read: {e}"))?;
    if Trust::new(allowed_authors.iter().cloned()).allows(&viewer) {
        return Ok(());
    }
    Err(format!("--apply is refused: the Linear key belongs to user {viewer}, who is not in allowed_authors; Treadle's own records would not be trusted"))
}

fn run_deploy(args: &Args) -> Result<bool, String> {
    let dry_run = deploy_dry_run(&args.root, args.apply)?;
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    if !dry_run {
        require_allowed_writer(&linear, &cfg.allowed_authors)?;
    }
    let prs = github::GitHub::new(cfg.repo.clone(), github::Gh);
    let deploys = DeployReads::new(cfg.repo.clone(), github::Gh, LocalGit::new(cfg.main_checkout.clone()));
    let site = Site::new(SITE.to_string());
    let store = open_store(&cfg.db_path, dry_run)?;
    let worktrees = LocalWorktrees { main_checkout: cfg.main_checkout.clone(), worktrees: cfg.worktrees.clone() };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let now = i64::try_from(now).map_err(|e| e.to_string())?;
    let reads = Reads { cfg: &cfg, issues: &linear, prs: &prs, deploys: &deploys, site: &site };
    let writes = Writes { issues: &linear, worktrees: &worktrees, store: store.as_ref() };
    let (text, ok) = render_pass(&deploy_once(&reads, &writes, dry_run, now), dry_run);
    print!("{text}");
    Ok(ok)
}

/// The `[runner]` settings a station command needs, or the exit code and the problems (one per line).
fn station_config_refusal(cfg: &Config) -> Result<&config::RunnerConfig, (u8, String)> {
    cfg.runner().map_err(|problems| (triage_cmd::EXIT_REFUSED, problems.join("\n")))
}

/// Runs a triage command against the real Linear, `sbx`, git and clock. Returns the exit code.
fn run_triage(args: &Args, command: &triage_cmd::TriageCmd) -> Result<u8, String> {
    let cfg = config::load(&args.root, &args.config).map_err(|problems| problems.join("\n"))?;
    let runner = station_config_refusal(&cfg).map_err(|(_, problems)| problems)?;
    // The read-only key: Linear is only read.
    let token = SecretString::from_file(&cfg.linear_token_file).map_err(|e| e.to_string())?;
    let secrets = vec![token.expose().to_string()];
    let linear = linear::LinearClient::new(linear::LINEAR_URL.to_string(), token).with_repo(cfg.repo.clone());
    let store = store::Store::open(&cfg.db_path).map_err(|e| e.to_string())?;
    // Stations run sandboxes: an interrupt must end the running one and remove it, not leave Claude running.
    sandbox::install_signal_handlers();
    let sbx = sandbox::Sbx::new(sandbox::Process);
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0);
    let env = triage_cmd::Env {
        cfg: &cfg,
        runner,
        root: &args.root,
        issues: &linear,
        sandbox: &sbx,
        git: &sandbox::Process,
        store: &store,
        now: &now,
        interrupted: &sandbox::interrupted,
        secrets: &secrets,
    };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    Ok(match command {
        triage_cmd::TriageCmd::Run { identifier } => triage_cmd::station_run(&env, identifier, &mut out, &mut err),
        triage_cmd::TriageCmd::Compare { limit } => triage_cmd::compare(&env, *limit, &mut out, &mut err),
    })
}

fn run(args: &[String]) -> Result<bool, String> {
    let args = parse(args)?;
    if let Some(command) = &args.triage {
        // Exit codes 0 and 1 are the commands' own; a refusal is the `Err` below (exit 2).
        return match run_triage(&args, command)? {
            triage_cmd::EXIT_OK => Ok(true),
            triage_cmd::EXIT_FAILED => Ok(false),
            _ => Err(String::new()),
        };
    }
    if args.deploy {
        return run_deploy(&args);
    }
    // Read the saved table first, so a bad path fails before any network use.
    let saved = match &args.status_file {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| format!("{} cannot be read: {e}", path.display()))?),
        None => None,
    };
    let (cfg, report) = run_pass(&args)?;
    let Some(saved) = saved else {
        let (text, ok) = once_result(&report, &cfg);
        print!("{text}");
        return Ok(ok);
    };
    let (text, ok) = status::render_comparison(&report, &status::compare(&report, &saved));
    print!("{text}");
    Ok(ok)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = run(&args);
    // Set only by the handlers a station command installs: the run was ended by Ctrl-C or SIGTERM, and its sandbox
    // was removed on the way out.
    if sandbox::interrupted() {
        eprintln!("treadle: interrupted");
        return ExitCode::from(EXIT_INTERRUPTED);
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn once_fails_when_anything_could_not_be_read_and_still_prints_the_table() {
        let cfg = testutil::config(vec![testutil::project("p1", false)]);
        let mut report = ShadowReport { decisions: vec![], unplaced: vec![], errors: vec![], at: 1_796_205_600 };
        assert!(once_result(&report, &cfg).1);
        report.errors = vec![shadow::ProjectError { project: "name-p1".into(), message: "CLM-12: boom".into() }];
        let (text, ok) = once_result(&report, &cfg);
        assert!(!ok);
        assert!(text.contains("| Issue |") && text.contains("Project name-p1 could not be read: CLM-12: boom"));
    }

    #[test]
    fn once_takes_a_config_and_defaults_the_root() {
        let a = parse(&v(&["shadow", "once", "--config", "t.toml"])).unwrap();
        assert_eq!((a.status_file, a.root), (None, PathBuf::from(".")));
    }

    #[test]
    fn compare_needs_a_status_file_and_a_config() {
        assert!(parse(&v(&["shadow", "compare", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["shadow", "compare", "s.md"])).is_err());
        let a = parse(&v(&["shadow", "compare", "s.md", "--config", "t.toml", "--root", "r"])).unwrap();
        assert_eq!(a.status_file, Some(PathBuf::from("s.md")));
    }

    fn root_with_owner(owner: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(owner) = owner {
            std::fs::create_dir_all(dir.path().join(".claude/factory")).unwrap();
            std::fs::write(dir.path().join(".claude/factory/owners.json"), format!(r#"{{"deploy": "{owner}"}}"#)).unwrap();
        }
        dir
    }

    #[test]
    fn a_key_whose_user_is_not_an_allowed_author_may_not_write() {
        let url = testutil::serve(|_, req| {
            assert!(req["query"].as_str().unwrap().contains("viewer"));
            (200, serde_json::json!({"data": {"viewer": {"id": "u-9"}}}).to_string())
        });
        let client = || linear::LinearClient::new(url.clone(), SecretString::new("k".into()));
        assert_eq!(require_allowed_writer(&client(), &v(&["u-1", "u-9"])), Ok(()));
        let refused = require_allowed_writer(&client(), &v(&["u-1"])).unwrap_err();
        assert!(refused.contains("u-9") && refused.contains("allowed_authors"), "{refused}");
    }

    #[test]
    fn deploy_once_is_a_dry_run_unless_apply_is_given() {
        let a = parse(&v(&["deploy", "once", "--config", "t.toml"])).unwrap();
        assert!(a.deploy && !a.apply);
        // A dry run needs no owners.json at all, and never acts.
        let none = root_with_owner(None);
        assert_eq!(deploy_dry_run(none.path(), a.apply), Ok(true));
        let a = parse(&v(&["deploy", "once", "--apply", "--config", "t.toml"])).unwrap();
        assert!(a.apply);
        // --apply belongs to deploy only.
        assert!(parse(&v(&["shadow", "once", "--apply", "--config", "t.toml"])).is_err());
        assert!(parse(&v(&["deploy", "compare", "--config", "t.toml"])).is_err());
    }

    #[test]
    fn apply_is_refused_when_owners_json_does_not_give_the_deploy_loop_to_treadle() {
        let skill = root_with_owner(Some("skill"));
        let e = deploy_dry_run(skill.path(), true).unwrap_err();
        assert!(e.contains("--apply is refused") && e.contains("\"skill\""), "{e}");
        // A missing file is an error too, not a default.
        let none = root_with_owner(None);
        assert!(deploy_dry_run(none.path(), true).unwrap_err().contains("cannot be read"));
    }

    #[test]
    fn a_dry_run_leaves_no_database_file_or_folder_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("treadle.db");
        assert!(open_store(&path, true).unwrap().is_none());
        assert!(!dir.path().join("state").exists());
        assert!(open_store(&path, false).unwrap().is_some());
        assert!(path.exists());
    }

    #[test]
    fn apply_runs_when_owners_json_says_treadle() {
        let treadle = root_with_owner(Some("treadle"));
        assert_eq!(deploy_dry_run(treadle.path(), true), Ok(false));
        // Without --apply the file is not even consulted: still a dry run.
        assert_eq!(deploy_dry_run(treadle.path(), false), Ok(true));
    }

    fn pass(actions: Vec<Action>, errors: &[&str], failures: &[&str]) -> PassReport {
        PassReport {
            plan: deploy_pass::Plan { actions, errors: errors.iter().map(|e| e.to_string()).collect() },
            failures: failures.iter().map(|e| e.to_string()).collect(),
        }
    }

    #[test]
    fn the_dry_run_prints_one_line_per_action_and_exits_1_on_a_read_error() {
        let actions = vec![
            Action::PostDeployed { identifier: "CLM-1".into(), branch: "b1".into(), merge_sha: "abc".into(), body: String::new(), nothing_to_deploy: false },
            Action::HandBack { identifier: "CLM-2".into(), merge_sha: "def".into(), body: String::new() },
            Action::Finish { identifier: "CLM-3".into(), branch: "b3".into(), merge_sha: "abc".into() },
            Action::Wait { merge_sha: "fed".into(), why: "the deploy is still running".into() },
        ];
        let (text, ok) = render_pass(&pass(actions.clone(), &[], &[]), true);
        assert!(ok);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[0].starts_with("would post deployed") && lines[0].contains("CLM-1"));
        assert!(lines[1].starts_with("would hand back CLM-2"));
        assert!(lines[2].starts_with("would finish CLM-3"));
        assert_eq!(lines[3], "wait fed: the deploy is still running");
        assert!(lines[4].starts_with("dry run: nothing was changed in Linear, the worktrees or the Treadle database"));

        let (text, ok) = render_pass(&pass(actions, &["abc: the live site could not be reached (timed out)"], &[]), true);
        assert!(!ok);
        assert!(text.contains("error: abc: the live site could not be reached (timed out)"), "{text}");
        // A failed step of an applied pass fails it too, and an empty plan says so.
        let (text, ok) = render_pass(&pass(vec![], &[], &["CLM-9: labelled failed: boom"]), false);
        assert!(!ok && text.contains("nothing to do") && text.contains("error: CLM-9: labelled failed: boom"), "{text}");
    }

    #[test]
    fn anything_else_prints_the_usage() {
        assert!(parse(&v(&["run"])).is_err());
        assert!(parse(&v(&["shadow", "once", "--config", "t", "--bogus"])).is_err());
    }
}
