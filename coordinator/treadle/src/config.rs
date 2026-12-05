//! Treadle's configuration: the factory's `config.json` and Treadle's own TOML.

use std::path::{Path, PathBuf};

use treadle_core::place::PlaceConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub name: String,
    pub linear_project_id: String,
    pub team: String,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub repo: String,
    pub allowed_authors: Vec<String>,
    pub place: PlaceConfig,
    pub caps_in_flight: u32,
    pub caps_awaiting_approval: u32,
    pub rounds_accept: u32,
    pub worktrees: PathBuf,
    /// The repository's main checkout (the `--root`), where git's worktrees and branches are managed.
    pub main_checkout: PathBuf,
    /// `linear.states.done`.
    pub done_state: String,
    /// `linear.labels.feasible`.
    pub feasible_label: String,
    /// `linear.labels.needsReview`.
    pub needs_review_label: String,
    /// `linear.labels.needsSetup`.
    pub needs_setup_label: String,
    /// `linear.labels.deployFailed`.
    pub deploy_failed_label: String,
    pub projects: Vec<ProjectConfig>,
    pub db_path: PathBuf,
    pub linear_token_file: PathBuf,
    /// The optional `[runner]` section, checked as a whole: the commands that only read and report (the 2a ones) never
    /// look at it, so a problem here is held until a station command asks for it with [`Config::runner`].
    pub runner: Result<RunnerConfig, Vec<String>>,
    /// The optional `[intake]` section, held the same way as `runner`: only the intake loop asks for it.
    pub intake: Result<IntakeConfig, Vec<String>>,
    /// The optional `[merge]` section, held the same way as `intake`: only the merge loop asks for it.
    pub merge: Result<MergeConfig, Vec<String>>,
}

impl Config {
    /// The `[runner]` settings, or one problem per missing or bad key.
    pub fn runner(&self) -> Result<&RunnerConfig, &[String]> {
        self.runner.as_ref().map_err(Vec::as_slice)
    }

    /// The `[intake]` settings, or one problem per missing or bad key.
    pub fn intake(&self) -> Result<&IntakeConfig, &[String]> {
        self.intake.as_ref().map_err(Vec::as_slice)
    }

    /// The `[merge]` settings, or one problem per bad key.
    pub fn merge(&self) -> Result<&MergeConfig, &[String]> {
        self.merge.as_ref().map_err(Vec::as_slice)
    }
}

/// The merge loop's settings (`[merge]` in Treadle's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConfig {
    /// Whether the merge loop runs. Absent means off, so the off switch needs no key.
    pub enabled: bool,
    /// The integration worktree (the runbook's `<W>`). Default: `<main checkout>/../worktrees/integration`.
    pub integration_dir: PathBuf,
    /// How long the batch's test run may take, in minutes. Default 180.
    pub test_timeout_minutes: u32,
}

/// The intake loop's settings (`[intake]` in Treadle's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeConfig {
    /// Whether the intake loop runs. Absent means off, so the off switch needs no key.
    pub enabled: bool,
    /// The directory of the intake tools, an absolute path. No default.
    pub tools_dir: PathBuf,
}

/// How a station's Claude run is built and bounded (`[runner]` in Treadle's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerConfig {
    /// The Claude model, passed as `--model`. No default: the choice is the operator's.
    pub model: String,
    /// CPUs for a station's sandbox.
    pub cpus: u32,
    /// Memory for a station's sandbox, as `sbx --memory` takes it (for example `4g`).
    pub memory: String,
    /// How long a station may run before it is killed.
    pub timeout_seconds: u64,
    /// The repository a station's sandbox clones. No default: it is the operator's.
    pub source_repo: PathBuf,
    /// The git remote the coordinator's disposable clone (`source_repo`) fetches. No default: it is the operator's.
    pub source_remote: String,
    /// The numeric uid a station's Claude runs as inside the sandbox.
    pub restricted_uid: u32,
    /// `--allowedTools` for a station that only reads: in headless mode a tool outside this list is denied.
    pub claude_allowed_tools: Vec<String>,
}

/// What a read-only station may use unless `claude_allowed_tools` says otherwise: reading, searching and a few read-only
/// git and shell commands. Never bare `Bash`, which would allow every command, and no `git grep` (its `-O` runs a
/// command; `Grep` covers searching). The patterns use the `Bash(git *)` spelling `claude --help` documents.
///
/// Limits of this list, which the station's other defences cover instead:
/// - `Read` and `cat` can read any file the sandbox's uid can see (for example `/proc/self/environ`); only the sandbox
///   and `claude_cmd::UNSET_ENV` keep a secret out of reach, not this list.
/// - It relies on Claude Code splitting a compound command (`a && b`, `a; b`, pipes) and checking each part against the
///   allow and deny rules. That is unverified live.
/// - `git diff`, `git show` and `git log` write a file with `--output` and run drivers with `--ext-diff` and
///   `--textconv`; `claude_cmd` denies those options for every read-only station.
pub const DEFAULT_ALLOWED_TOOLS: [&str; 11] = [
    "Read",
    "Glob",
    "Grep",
    "Bash(git log *)",
    "Bash(git show *)",
    "Bash(git diff *)",
    "Bash(git status *)",
    "Bash(ls *)",
    "Bash(cat *)",
    "Bash(head *)",
    "Bash(wc *)",
];

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct RawToml {
    allowed_authors: Option<Vec<String>>,
    db_path: Option<PathBuf>,
    linear_token_file: Option<PathBuf>,
    runner: Option<toml::Value>,
    intake: Option<toml::Value>,
    merge: Option<toml::Value>,
    #[serde(default)]
    projects: Vec<RawProject>,
}

#[derive(Deserialize)]
struct RawProject {
    name: Option<String>,
    linear_project_id: Option<String>,
    team: Option<String>,
    #[serde(default)]
    paused: bool,
}

/// Whether an `http://` or `https://` address has a user name or password: an `@` before the first `/` after `://`.
/// An scp-like `git@host:path` has no secret in it and is not what this asks about.
fn http_userinfo(address: &str) -> bool {
    let lower = address.to_ascii_lowercase();
    let Some(rest) = ["http://", "https://"].iter().find(|scheme| lower.starts_with(**scheme)).map(|scheme| &address[scheme.len()..]) else {
        return false;
    };
    rest.split('/').next().is_some_and(|authority| authority.contains('@'))
}

fn get<'a>(config: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(config, |v, key| v.get(key))
}

/// A text that is not blank, or a problem.
fn text(config: &Value, path: &str, problems: &mut Vec<String>) -> String {
    match get(config, path) {
        None => problems.push(format!("{path} is missing")),
        Some(Value::String(s)) if !s.trim().is_empty() => return s.clone(),
        Some(_) => problems.push(format!("{path} must be a text that is not blank")),
    }
    String::new()
}

/// A whole number above 0, or a problem.
fn count(config: &Value, path: &str, problems: &mut Vec<String>) -> u32 {
    match get(config, path) {
        None => problems.push(format!("{path} is missing")),
        Some(v) => match v.as_u64().filter(|n| *n > 0).and_then(|n| u32::try_from(n).ok()) {
            Some(n) => return n,
            None => problems.push(format!("{path} must be a whole number above 0")),
        },
    }
    0
}

fn text_list(config: &Value, path: &str, problems: &mut Vec<String>) -> Vec<String> {
    match get(config, path) {
        None => problems.push(format!("{path} is missing")),
        Some(Value::Array(items)) => {
            let texts: Vec<String> = items.iter().filter_map(|v| v.as_str().filter(|s| !s.trim().is_empty())).map(str::to_string).collect();
            if texts.len() == items.len() {
                return texts;
            }
            problems.push(format!("{path} must be a list of texts that are not blank"));
        }
        Some(_) => problems.push(format!("{path} must be a list of texts that are not blank")),
    }
    Vec::new()
}

/// Reads `[runner]`: one problem per missing or bad key, whatever the others hold.
fn parse_runner(section: Option<&toml::Value>) -> Result<RunnerConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["runner must be a table".to_string()]),
    };
    let text = |key: &str, problems: &mut Vec<String>| match table.get(key) {
        None => {
            problems.push(format!("runner.{key} is missing"));
            None
        }
        Some(toml::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => {
            problems.push(format!("runner.{key} must be a text that is not blank"));
            None
        }
    };
    let model = text("model", &mut problems);
    let memory = text("memory", &mut problems).filter(|m| {
        let ok = m.len() > 1 && m[..m.len() - 1].bytes().all(|b| b.is_ascii_digit()) && m.ends_with(['m', 'g']) && !m.starts_with('0');
        if !ok {
            problems.push("runner.memory must be a whole number followed by m or g, such as 4g".to_string());
        }
        ok
    });
    let source_repo = text("source_repo", &mut problems).filter(|p| {
        let ok = Path::new(p).is_absolute();
        if !ok {
            problems.push("runner.source_repo must be an absolute path".to_string());
        }
        ok
    });
    // `git clone` and `git fetch` take it as an address: never something that reads as an option or a transport.
    let source_remote = text("source_remote", &mut problems).filter(|r| {
        let ok = !r.starts_with('-') && !r.contains("::") && !r.chars().any(char::is_whitespace);
        if !ok {
            problems.push("runner.source_remote must be a repository address (no spaces, not starting with -, no ::)".to_string());
            return false;
        }
        // The address lands in the clone's `.git/config`, which the sandbox mounts and Claude can read.
        if http_userinfo(r) {
            problems.push(
                "runner.source_remote must not carry a user name or password (https://user:token@host/...); use a credential helper, or an ssh address"
                    .to_string(),
            );
            return false;
        }
        true
    });
    // A whole number from 1 to `max`, or one problem naming the key.
    let number = |key: &str, max: u64, problems: &mut Vec<String>| match table.get(key) {
        None => {
            problems.push(format!("runner.{key} is missing"));
            None
        }
        Some(v) => {
            let n = v.as_integer().and_then(|n| u64::try_from(n).ok()).filter(|n| (1..=max).contains(n));
            if n.is_none() {
                problems.push(format!("runner.{key} must be a whole number from 1 to {max}"));
            }
            n
        }
    };
    let cpus = number("cpus", u32::MAX.into(), &mut problems).and_then(|n| u32::try_from(n).ok());
    let timeout_seconds = number("timeout_seconds", i64::MAX as u64, &mut problems);
    let restricted_uid = number("restricted_uid", u32::MAX.into(), &mut problems).and_then(|n| u32::try_from(n).ok());
    let claude_allowed_tools = match table.get("claude_allowed_tools") {
        None => Some(DEFAULT_ALLOWED_TOOLS.iter().map(|t| t.to_string()).collect()),
        Some(toml::Value::Array(items)) => {
            let tools: Vec<String> = items.iter().filter_map(|v| v.as_str().filter(|s| !s.trim().is_empty())).map(str::to_string).collect();
            if tools.is_empty() || tools.len() != items.len() {
                problems.push("runner.claude_allowed_tools must be a list of at least one text that is not blank".to_string());
                None
            } else if let Some(bad) = tools.iter().find(|t| ["Bash", "Write", "Edit", "NotebookEdit"].contains(&t.as_str())) {
                problems.push(format!("runner.claude_allowed_tools must not hold {bad}: it is the list for stations that only read"));
                None
            } else {
                Some(tools)
            }
        }
        Some(_) => {
            problems.push("runner.claude_allowed_tools must be a list of at least one text that is not blank".to_string());
            None
        }
    };
    match (model, cpus, memory, timeout_seconds, source_repo, source_remote, restricted_uid, claude_allowed_tools) {
        (
            Some(model),
            Some(cpus),
            Some(memory),
            Some(timeout_seconds),
            Some(source_repo),
            Some(source_remote),
            Some(restricted_uid),
            Some(claude_allowed_tools),
        ) if problems.is_empty() => Ok(RunnerConfig {
            model,
            cpus,
            memory,
            timeout_seconds,
            source_repo: PathBuf::from(source_repo),
            source_remote,
            restricted_uid,
            claude_allowed_tools,
        }),
        _ => Err(problems),
    }
}

/// Reads `[intake]`: one problem per missing or bad key, whatever the others hold.
fn parse_intake(section: Option<&toml::Value>) -> Result<IntakeConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["intake must be a table".to_string()]),
    };
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("intake.enabled must be true or false".to_string());
            false
        }
    };
    let tools_dir = match table.get("tools_dir") {
        None => {
            problems.push("intake.tools_dir is missing".to_string());
            None
        }
        Some(toml::Value::String(s)) if !s.trim().is_empty() => {
            if Path::new(s).is_absolute() {
                Some(PathBuf::from(s))
            } else {
                problems.push("intake.tools_dir must be an absolute path".to_string());
                None
            }
        }
        Some(_) => {
            problems.push("intake.tools_dir must be a text that is not blank".to_string());
            None
        }
    };
    match tools_dir {
        Some(tools_dir) if problems.is_empty() => Ok(IntakeConfig { enabled, tools_dir }),
        _ => Err(problems),
    }
}

/// The merge test run's default patience, in minutes.
const DEFAULT_TEST_TIMEOUT_MINUTES: u32 = 180;

/// Reads `[merge]`: every key is optional, one problem per bad key, whatever the others hold.
fn parse_merge(section: Option<&toml::Value>, main_checkout: &Path) -> Result<MergeConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["merge must be a table".to_string()]),
    };
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("merge.enabled must be true or false".to_string());
            false
        }
    };
    let mut integration_dir = main_checkout.join("..").join("worktrees").join("integration");
    match table.get("integration_dir") {
        None => {}
        Some(toml::Value::String(s)) if !s.trim().is_empty() => {
            if Path::new(s).is_absolute() {
                integration_dir = PathBuf::from(s);
            } else {
                problems.push("merge.integration_dir must be an absolute path".to_string());
            }
        }
        Some(_) => problems.push("merge.integration_dir must be a text that is not blank".to_string()),
    }
    let test_timeout_minutes = match table.get("test_timeout_minutes") {
        None => DEFAULT_TEST_TIMEOUT_MINUTES,
        Some(toml::Value::Integer(n)) if *n > 0 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push("merge.test_timeout_minutes must be a whole number above 0".to_string());
            DEFAULT_TEST_TIMEOUT_MINUTES
        }
    };
    if problems.is_empty() { Ok(MergeConfig { enabled, integration_dir, test_timeout_minutes }) } else { Err(problems) }
}

/// Reads the factory's configuration under `root` and Treadle's own TOML.
/// Returns every problem found, not the first.
pub fn load(root: &Path, treadle_toml: &Path) -> Result<Config, Vec<String>> {
    let mut problems = Vec::new();

    let factory_path = root.join(".claude").join("factory").join("config.json");
    let factory: Value = match std::fs::read_to_string(&factory_path) {
        Err(e) => {
            problems.push(format!("{} cannot be read: {e}", factory_path.display()));
            Value::Null
        }
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            problems.push(format!("{} is not valid JSON: {e}", factory_path.display()));
            Value::Null
        }),
    };
    let f = &factory;

    let intake = text(f, "linear.intake", &mut problems);
    let fallback = text_list(f, "linear.fallback", &mut problems);
    if fallback.contains(&intake) {
        problems.push("linear.fallback must not hold linear.intake".to_string());
    }
    let working = text(f, "linear.states.working", &mut problems);
    let review = text(f, "linear.states.review", &mut problems);
    let done = text(f, "linear.states.done", &mut problems);
    let done_state = done.clone();
    let mut closed = vec![done];
    for extra in ["Canceled", "Duplicate"] {
        if !closed.iter().any(|c| c == extra) {
            closed.push(extra.to_string());
        }
    }
    let deploy_failed_label = text(f, "linear.labels.deployFailed", &mut problems);
    let mut wait_labels = Vec::new();
    for key in ["needsReview", "needsSetup", "deployFailed", "blocked"] {
        wait_labels.push(if key == "deployFailed" { deploy_failed_label.clone() } else { text(f, &format!("linear.labels.{key}"), &mut problems) });
    }
    let (needs_review_label, needs_setup_label) = (wait_labels[0].clone(), wait_labels[1].clone());
    let feasible_label = text(f, "linear.labels.feasible", &mut problems);
    let repo = text(f, "github.repo", &mut problems);
    let worktrees = text(f, "worktrees", &mut problems);
    let caps_in_flight = count(f, "caps.inFlight", &mut problems);
    let caps_awaiting_approval = count(f, "caps.awaitingApproval", &mut problems);
    let rounds_accept = count(f, "rounds.accept", &mut problems);

    let raw: Option<RawToml> = match std::fs::read_to_string(treadle_toml) {
        Err(e) => {
            problems.push(format!("{} cannot be read: {e}", treadle_toml.display()));
            None
        }
        Ok(s) => match toml::from_str(&s) {
            Ok(raw) => Some(raw),
            Err(e) => {
                problems.push(format!("{} is not valid: {e}", treadle_toml.display()));
                None
            }
        },
    };

    let mut allowed_authors = Vec::new();
    let mut db_path = PathBuf::new();
    let mut linear_token_file = PathBuf::new();
    let mut projects = Vec::new();
    let mut runner = Err(Vec::new());
    let mut intake_section = Err(Vec::new());
    let mut merge_section = Err(Vec::new());
    if let Some(raw) = raw {
        runner = parse_runner(raw.runner.as_ref());
        intake_section = parse_intake(raw.intake.as_ref());
        merge_section = parse_merge(raw.merge.as_ref(), root);
        match raw.allowed_authors {
            Some(a) if a.is_empty() => problems.push("allowed_authors must list at least one Linear user id".to_string()),
            Some(a) if a.iter().any(|x| x.trim().is_empty()) => problems.push("allowed_authors must be a list of texts that are not blank".to_string()),
            Some(a) => allowed_authors = a,
            None => problems.push("allowed_authors is missing".to_string()),
        }
        match raw.db_path {
            Some(p) => db_path = p,
            None => problems.push("db_path is missing".to_string()),
        }
        match raw.linear_token_file {
            Some(p) => {
                check_token_file(&p, &mut problems);
                linear_token_file = p;
            }
            None => problems.push("linear_token_file is missing".to_string()),
        }
        for (i, p) in raw.projects.into_iter().enumerate() {
            let n = i + 1;
            let mut field = |value: Option<String>, name: &str| match value {
                Some(v) if !v.trim().is_empty() => v,
                _ => {
                    problems.push(format!("projects[{n}].{name} is missing or blank"));
                    String::new()
                }
            };
            let project = ProjectConfig {
                name: field(p.name, "name"),
                linear_project_id: field(p.linear_project_id, "linear_project_id"),
                team: field(p.team, "team"),
                paused: p.paused,
            };
            if projects.iter().any(|q: &ProjectConfig| q.linear_project_id == project.linear_project_id) && !project.linear_project_id.is_empty() {
                problems.push(format!("Linear project {} is listed more than once; one loop runs per project", project.linear_project_id));
            }
            projects.push(project);
        }
        if projects.is_empty() {
            problems.push("no [[projects]] are configured".to_string());
        }
    }

    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Config {
        repo,
        allowed_authors,
        place: PlaceConfig { intake, fallback, working, review, closed, wait_labels },
        caps_in_flight,
        caps_awaiting_approval,
        rounds_accept,
        worktrees: root.join(worktrees),
        main_checkout: root.to_path_buf(),
        done_state,
        feasible_label,
        needs_review_label,
        needs_setup_label,
        deploy_failed_label,
        projects,
        db_path,
        linear_token_file,
        runner,
        intake: intake_section,
        merge: merge_section,
    })
}

/// Who runs a loop, from `.claude/factory/owners.json` under `root`: `"skill"`
/// (the session's skill) or `"treadle"`. A file that cannot be read, that is not
/// JSON, or that gives the loop no such value is an error, never a default.
pub fn owner(root: &Path, loop_name: &str) -> Result<String, String> {
    let path = root.join(".claude").join("factory").join("owners.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{} cannot be read: {e}", path.display()))?;
    let owners: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    match owners.get(loop_name) {
        None => Err(format!("{} has no owner for the {loop_name} loop", path.display())),
        Some(Value::String(s)) if s == "skill" || s == "treadle" => Ok(s.clone()),
        Some(other) => Err(format!("{}: the owner of the {loop_name} loop must be \"skill\" or \"treadle\", not {other}", path.display())),
    }
}

/// Checks that the token file exists and that only its owner can use it. The
/// token itself is never read here.
fn check_token_file(path: &Path, problems: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Err(e) => problems.push(format!("linear_token_file {} cannot be read: {e}", path.display())),
        Ok(m) if m.permissions().mode() & 0o777 != 0o600 => {
            problems.push(format!("linear_token_file {} must have mode 0600, not {:04o}", path.display(), m.permissions().mode() & 0o777))
        }
        Ok(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A minimal factory config with the shape of the committed one.
    const FIXTURE: &str = r#"{
  "linear": {
    "team": "Cityloom",
    "intake": "Todo",
    "fallback": ["Triage", "Backlog"],
    "proposed": "Proposed",
    "states": {"working": "In Progress", "review": "In Review", "done": "Done"},
    "labels": {
      "feasible": "feasible",
      "needsReview": "needs-review",
      "needsSetup": "needs-setup",
      "deployFailed": "deploy-failed",
      "blocked": "blocked"
    }
  },
  "github": {
    "repo": "alandovskis/cityloom",
    "base": "main",
    "evidenceBranch": "factory-evidence"
  },
  "worktrees": "../worktrees",
  "caps": {"inFlight": 5, "awaitingApproval": 5},
  "rounds": {"red": 3, "green": 3, "review": 3, "evidence": 3, "accept": 3}
}"#;

    /// A root holding the factory's config.json, and a token file with mode 0600.
    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let factory = dir.path().join(".claude/factory");
        fs::create_dir_all(&factory).unwrap();
        fs::write(factory.join("config.json"), FIXTURE).unwrap();
        let token = dir.path().join("token");
        fs::write(&token, "secret").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        (dir, token)
    }

    fn toml_for(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("treadle.toml");
        fs::write(&path, body).unwrap();
        path
    }

    fn good_toml(token: &Path) -> String {
        format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/treadle.db\"\nlinear_token_file = \"{}\"\n\n\
             [[projects]]\nname = \"cityloom\"\nlinear_project_id = \"p1\"\nteam = \"Cityloom\"\npaused = false\n",
            token.display()
        )
    }

    #[test]
    fn an_unreadable_or_unknown_owners_value_is_an_error() {
        let (dir, _) = setup();
        let root = dir.path();
        // Missing file.
        assert!(owner(root, "deploy").unwrap_err().contains("cannot be read"));
        let write = |body: &str| fs::write(root.join(".claude/factory/owners.json"), body).unwrap();
        write("not json");
        assert!(owner(root, "deploy").unwrap_err().contains("not valid JSON"));
        write(r#"{"deploy": "robot"}"#);
        assert!(owner(root, "deploy").unwrap_err().contains("must be \"skill\" or \"treadle\""));
        write(r#"{"deploy": 3}"#);
        assert!(owner(root, "deploy").is_err());
        write(r#"{"merge": "treadle"}"#);
        assert!(owner(root, "deploy").unwrap_err().contains("no owner for the deploy loop"));
        write(r#"{"deploy": "skill"}"#);
        assert_eq!(owner(root, "deploy").unwrap(), "skill");
        write(r#"{"deploy": "treadle"}"#);
        assert_eq!(owner(root, "deploy").unwrap(), "treadle");
    }

    #[test]
    fn loads_the_committed_factory_config() {
        // The real file, not a copy: the manifest sits at
        // .claude/factory/coordinator/treadle/.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        assert!(root.join(".claude/factory/config.json").is_file());
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(&root, &toml).expect("loads");
        assert_eq!(cfg.rounds_accept, 3);
        assert_eq!(cfg.caps_in_flight, 5);
    }

    #[test]
    fn the_factory_config_is_read_into_place_names() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.repo, "alandovskis/cityloom");
        assert_eq!(cfg.worktrees, dir.path().join("../worktrees"));
        assert_eq!(cfg.place.fallback, ["Triage", "Backlog"]);
        assert_eq!(cfg.place.closed, ["Done", "Canceled", "Duplicate"]);
        assert_eq!(cfg.place.wait_labels.len(), 4);
        assert_eq!(cfg.allowed_authors, ["alex"]);
        assert_eq!(cfg.projects[0].linear_project_id, "p1");
    }

    #[test]
    fn the_deploy_loops_names_come_from_the_factory_config() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.done_state, "Done");
        assert_eq!(cfg.place.working, "In Progress");
        assert_eq!((cfg.feasible_label.as_str(), cfg.needs_review_label.as_str(), cfg.needs_setup_label.as_str()), ("feasible", "needs-review", "needs-setup"));
        assert_eq!(cfg.deploy_failed_label, "deploy-failed");
        assert_eq!(cfg.main_checkout, dir.path());
    }

    #[test]
    fn a_missing_feasible_label_is_a_problem() {
        let (dir, token) = setup();
        let factory = dir.path().join(".claude/factory/config.json");
        fs::write(&factory, FIXTURE.replace("\"feasible\": \"feasible\",", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("linear.labels.feasible")), "{problems:?}");
    }

    #[test]
    fn a_missing_deploy_failed_label_is_one_problem_not_an_empty_name() {
        let (dir, token) = setup();
        let factory = dir.path().join(".claude/factory/config.json");
        fs::write(&factory, FIXTURE.replace("\"deployFailed\": \"deploy-failed\",", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let problems = load(dir.path(), &toml).unwrap_err();
        assert_eq!(problems.iter().filter(|p| p.contains("linear.labels.deployFailed")).count(), 1, "{problems:?}");
    }

    #[test]
    fn a_project_listed_twice_is_an_error() {
        let (dir, token) = setup();
        let body = format!("{}\n[[projects]]\nname = \"again\"\nlinear_project_id = \"p1\"\nteam = \"Cityloom\"\npaused = true\n", good_toml(&token));
        let toml = toml_for(dir.path(), &body);
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("p1") && p.contains("more than once")), "{problems:?}");
    }

    #[test]
    fn every_problem_is_reported() {
        let (dir, _token) = setup();
        let factory = dir.path().join(".claude/factory/config.json");
        let without_repo = FIXTURE.replace("\"repo\": \"alandovskis/cityloom\",", "");
        fs::write(&factory, without_repo).unwrap();
        let toml = toml_for(dir.path(), "allowed_authors = []\ndb_path = \"/var/treadle.db\"\n");
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("github.repo")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("linear_token_file")), "{problems:?}");
    }

    #[test]
    fn a_token_file_that_others_can_read_is_a_problem() {
        let (dir, token) = setup();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("0600")), "{problems:?}");
        assert!(problems.iter().all(|p| !p.contains("secret")));
    }

    #[test]
    fn a_blank_allowed_author_is_a_problem() {
        let (dir, token) = setup();
        let body = good_toml(&token).replace("[\"alex\"]", "[\"alex\", \" \"]");
        let toml = toml_for(dir.path(), &body);
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("allowed_authors") && p.contains("not blank")), "{problems:?}");
    }

    #[test]
    fn an_empty_allowed_authors_is_a_problem() {
        let (dir, token) = setup();
        let body = good_toml(&token).replace("[\"alex\"]", "[]");
        let toml = toml_for(dir.path(), &body);
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p == "allowed_authors must list at least one Linear user id"), "{problems:?}");
    }

    #[test]
    fn merge_config_defaults_and_bad_values_are_named() {
        let (dir, token) = setup();
        let toml_with = |merge: &str| toml_for(dir.path(), &format!("{}\n[merge]\n{merge}", good_toml(&token)));
        // No section, and an empty one, give the defaults: off, beside the main checkout, 180 minutes.
        let cfg = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads without [merge]");
        let m = cfg.merge().expect("merge");
        assert!(!m.enabled);
        assert_eq!(m.integration_dir, dir.path().join("..").join("worktrees").join("integration"));
        assert_eq!(m.test_timeout_minutes, 180);
        assert_eq!(load(dir.path(), &toml_with("")).unwrap().merge().unwrap(), m);
        // Good values are read.
        let cfg = load(dir.path(), &toml_with("enabled = true\nintegration_dir = \"/srv/w\"\ntest_timeout_minutes = 30\n")).unwrap();
        let m = cfg.merge().unwrap();
        assert!((m.enabled, m.test_timeout_minutes, m.integration_dir.as_path()) == (true, 30, Path::new("/srv/w")));
        // Each bad key is named, all together.
        let cfg = load(dir.path(), &toml_with("enabled = \"yes\"\nintegration_dir = \"w\"\ntest_timeout_minutes = 0\n")).unwrap();
        assert_eq!(
            cfg.merge().unwrap_err(),
            [
                "merge.enabled must be true or false",
                "merge.integration_dir must be an absolute path",
                "merge.test_timeout_minutes must be a whole number above 0"
            ]
        );
        let cfg = load(dir.path(), &toml_with("integration_dir = \" \"\ntest_timeout_minutes = \"3\"\n")).unwrap();
        assert_eq!(
            cfg.merge().unwrap_err(),
            ["merge.integration_dir must be a text that is not blank", "merge.test_timeout_minutes must be a whole number above 0"]
        );
        let cfg = load(dir.path(), &toml_for(dir.path(), &format!("merge = 3\n{}", good_toml(&token)))).unwrap();
        assert_eq!(cfg.merge().unwrap_err(), ["merge must be a table"]);
    }

    fn intake_toml(token: &Path, intake: &str) -> String {
        format!("{}\n[intake]\n{intake}", good_toml(token))
    }

    #[test]
    fn a_missing_intake_section_is_one_problem_per_key() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads without [intake]");
        // `enabled` is optional, so `tools_dir` is the only key that can be missing.
        assert_eq!(cfg.intake().unwrap_err(), ["intake.tools_dir is missing"]);
    }

    #[test]
    fn a_good_intake_section_is_read() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = true\ntools_dir = \"/srv/intake-tools\"\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        let i = cfg.intake().expect("intake");
        assert!(i.enabled);
        assert_eq!(i.tools_dir, Path::new("/srv/intake-tools"));
    }

    #[test]
    fn a_relative_tools_dir_is_one_named_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = true\ntools_dir = \"tools\"\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.intake().unwrap_err(), ["intake.tools_dir must be an absolute path"]);
    }

    #[test]
    fn enabled_must_be_a_boolean() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = \"yes\"\ntools_dir = \"/srv/intake-tools\"\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.intake().unwrap_err(), ["intake.enabled must be true or false"]);
    }

    #[test]
    fn intake_defaults_to_not_enabled_when_only_tools_dir_is_given() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "tools_dir = \"/srv/intake-tools\"\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(!cfg.intake().expect("intake").enabled);
    }

    #[test]
    fn the_commands_that_never_read_intake_load_without_it() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER));
        let cfg = load(dir.path(), &toml).expect("loads without [intake]");
        assert!(cfg.runner().is_ok());
        assert!(cfg.intake().is_err());
    }

    #[test]
    fn an_intake_that_is_not_a_table_is_one_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("intake = 3\n{}", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.intake().unwrap_err(), ["intake must be a table"]);
    }

    fn runner_toml(token: &Path, runner: &str) -> String {
        format!("{}\n[runner]\n{runner}", good_toml(token))
    }

    const GOOD_RUNNER: &str = "model = \"claude-sonnet-5-5\"\ncpus = 2\nmemory = \"4g\"\ntimeout_seconds = 900\nsource_repo = \"/srv/cityloom\"\nsource_remote = \"https://example.com/o/r.git\"\nrestricted_uid = 2001\n";

    #[test]
    fn a_missing_runner_section_is_one_config_problem_per_key() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        // The 2a commands still load without the section.
        let cfg = load(dir.path(), &toml).expect("loads without [runner]");
        let problems = cfg.runner().unwrap_err();
        // The default list has no problem; every other key has exactly one.
        for key in ["model", "cpus", "memory", "timeout_seconds", "source_repo", "source_remote", "restricted_uid"] {
            assert_eq!(problems.iter().filter(|p| **p == format!("runner.{key} is missing")).count(), 1, "{problems:?}");
        }
        assert_eq!(problems.len(), 7, "{problems:?}");
    }

    #[test]
    fn a_good_runner_section_is_read_with_the_narrow_default_tools() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER));
        let cfg = load(dir.path(), &toml).expect("loads");
        let r = cfg.runner().expect("runner");
        assert_eq!((r.model.as_str(), r.cpus, r.memory.as_str(), r.timeout_seconds), ("claude-sonnet-5-5", 2, "4g", 900));
        assert_eq!((r.source_repo.as_path(), r.restricted_uid), (Path::new("/srv/cityloom"), 2001));
        assert_eq!(r.source_remote, "https://example.com/o/r.git");
        assert!(r.claude_allowed_tools.contains(&"Read".to_string()));
        assert!(r.claude_allowed_tools.contains(&"Bash(git log *)".to_string()));
        assert!(r.claude_allowed_tools.iter().all(|t| t != "Bash" && t != "Write" && t != "Edit"));
    }

    #[test]
    fn each_bad_runner_key_is_one_problem() {
        let (dir, token) = setup();
        let body = "model = \" \"\ncpus = 0\nmemory = \"lots\"\ntimeout_seconds = \"soon\"\nsource_repo = \"relative/path\"\nsource_remote = \"--upload-pack=x\"\nrestricted_uid = -1\nclaude_allowed_tools = [\"Read\", \"Bash\"]\n";
        let toml = toml_for(dir.path(), &runner_toml(&token, body));
        let cfg = load(dir.path(), &toml).expect("a bad [runner] does not stop 2a commands");
        let problems = cfg.runner().unwrap_err();
        for key in ["model", "cpus", "memory", "timeout_seconds", "source_repo", "source_remote", "restricted_uid", "claude_allowed_tools"] {
            assert_eq!(problems.iter().filter(|p| p.starts_with(&format!("runner.{key} "))).count(), 1, "{key}: {problems:?}");
        }
        assert_eq!(problems.len(), 8, "{problems:?}");
    }

    #[test]
    fn a_source_remote_with_a_user_name_or_password_is_one_named_problem() {
        let (dir, token) = setup();
        for remote in ["https://user:tok@example.com/o/r.git", "http://tok@example.com/o/r.git", "HTTPS://u:p@example.com", "https://u:p@example.com?x=/y"] {
            let body = GOOD_RUNNER.replace("https://example.com/o/r.git", remote);
            let toml = toml_for(dir.path(), &runner_toml(&token, &body));
            let problems = load(dir.path(), &toml).expect("loads").runner().unwrap_err().to_vec();
            assert_eq!(problems.len(), 1, "{remote}: {problems:?}");
            assert!(problems[0].starts_with("runner.source_remote must not carry a user name or password"), "{problems:?}");
            assert!(!problems[0].contains("tok") || problems[0].contains("token@host"), "the problem never repeats the address: {problems:?}");
        }
    }

    #[test]
    fn scp_like_ssh_and_plain_addresses_are_fine_and_an_at_sign_in_the_path_is_not_userinfo() {
        let (dir, token) = setup();
        for remote in
            ["git@github.com:o/r.git", "ssh://git@github.com/o/r.git", "https://example.com/o/r.git", "https://example.com/users/@me/r.git", "/srv/local/r.git"]
        {
            let body = GOOD_RUNNER.replace("https://example.com/o/r.git", remote);
            let toml = toml_for(dir.path(), &runner_toml(&token, &body));
            let cfg = load(dir.path(), &toml).expect("loads");
            assert_eq!(cfg.runner().expect(remote).source_remote, remote);
        }
    }

    #[test]
    fn a_number_too_big_for_a_u32_is_one_problem_naming_the_key() {
        let (dir, token) = setup();
        let body = GOOD_RUNNER.replace("cpus = 2", "cpus = 4294967296").replace("restricted_uid = 2001", "restricted_uid = 9999999999");
        let toml = toml_for(dir.path(), &runner_toml(&token, &body));
        let cfg = load(dir.path(), &toml).expect("loads");
        let problems = cfg.runner().unwrap_err();
        assert_eq!(problems.len(), 2, "{problems:?}");
        for key in ["cpus", "restricted_uid"] {
            assert_eq!(problems.iter().filter(|p| p.starts_with(&format!("runner.{key} "))).count(), 1, "{key}: {problems:?}");
        }
    }

    #[test]
    fn a_runner_that_is_not_a_table_is_one_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("runner = 3\n{}", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.runner().unwrap_err(), ["runner must be a table"]);
    }
}
