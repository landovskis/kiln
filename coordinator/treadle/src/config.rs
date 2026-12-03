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
    pub projects: Vec<ProjectConfig>,
    pub db_path: PathBuf,
    pub linear_token_file: PathBuf,
}

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct RawToml {
    allowed_authors: Option<Vec<String>>,
    db_path: Option<PathBuf>,
    linear_token_file: Option<PathBuf>,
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
    let mut closed = vec![done];
    for extra in ["Canceled", "Duplicate"] {
        if !closed.iter().any(|c| c == extra) {
            closed.push(extra.to_string());
        }
    }
    let wait_labels = ["needsReview", "needsSetup", "deployFailed", "blocked"].iter().map(|k| text(f, &format!("linear.labels.{k}"), &mut problems)).collect();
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
    if let Some(raw) = raw {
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
        projects,
        db_path,
        linear_token_file,
    })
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
}
