mod config;
mod gitfacts;
mod github;
mod linear;
mod projects;
mod shadow;
mod source;
mod status;
mod store;
#[cfg(test)]
mod testutil;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use config::Config;
use shadow::ShadowReport;
use source::SecretString;

const USAGE: &str = "usage:
  treadle shadow once --config <treadle.toml> [--root <repository>]
  treadle shadow compare <status.md> --config <treadle.toml> [--root <repository>]";

struct Args {
    status_file: Option<PathBuf>,
    config: PathBuf,
    root: PathBuf,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut rest = args.iter();
    if rest.next().map(String::as_str) != Some("shadow") {
        return Err(USAGE.to_string());
    }
    let command = match rest.next().map(String::as_str) {
        Some(c @ ("once" | "compare")) => c.to_string(),
        _ => return Err(USAGE.to_string()),
    };
    let (mut status_file, mut config, mut root) = (None, None, PathBuf::from("."));
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--config" => config = Some(PathBuf::from(rest.next().ok_or("--config needs a file")?)),
            "--root" => root = PathBuf::from(rest.next().ok_or("--root needs a folder")?),
            other if command == "compare" && status_file.is_none() && !other.starts_with("--") => status_file = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if command == "compare" && status_file.is_none() {
        return Err(format!("compare needs a status file\n{USAGE}"));
    }
    let config = config.ok_or_else(|| format!("--config is required\n{USAGE}"))?;
    Ok(Args { status_file, config, root })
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

fn run(args: &[String]) -> Result<bool, String> {
    let args = parse(args)?;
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
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("{message}");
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

    #[test]
    fn anything_else_prints_the_usage() {
        assert!(parse(&v(&["run"])).is_err());
        assert!(parse(&v(&["shadow", "once", "--config", "t", "--bogus"])).is_err());
    }
}
