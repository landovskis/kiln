//! Fixtures and fake sources for tests. The fakes record every call, so a test
//! can show that only reads happened.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kiln_core::facts::{IssueKey, PrFacts, RawIssue, WorktreeFacts};
use kiln_core::place::PlaceConfig;

use crate::config::{Config, ImplementConfig, ProjectConfig, StateNames};
use crate::shared::source::{BranchPrs, GitSource, IssueSource, PrSource, SourceError};

pub fn project(id: &str, paused: bool) -> ProjectConfig {
    ProjectConfig { name: format!("name-{id}"), tracker_project_id: id.to_string(), team: "Cityloom".to_string(), paused }
}

pub fn project_in(id: &str, team: &str) -> ProjectConfig {
    ProjectConfig { team: team.to_string(), ..project(id, false) }
}

/// An `[implement]` section that is on or off, with nothing else the loop would need.
pub fn implement_config(enabled: bool) -> ImplementConfig {
    ImplementConfig {
        enabled,
        scratch_dir: "s".into(),
        logs_dir: "l".into(),
        heavy_limit: 5,
        gate_docs_timeout_min: 30,
        gate_tests_timeout_min: 60,
        pre_implement_timeout_min: 30,
        max_import_bytes: 1 << 20,
        sonar: None,
        gate_sandbox: None,
    }
}

pub fn config(projects: Vec<ProjectConfig>) -> Config {
    Config {
        repo: "o/r".to_string(),
        factory_dir: PathBuf::from("/f"),
        allowed_authors: vec![],
        place: PlaceConfig {
            intake: "Todo".to_string(),
            fallback: vec!["Triage".to_string(), "Backlog".to_string()],
            working: "In Progress".to_string(),
            review: "In Review".to_string(),
            closed: vec!["Done".to_string(), "Canceled".to_string(), "Duplicate".to_string()],
            wait_labels: vec!["S-needs-review".to_string()],
        },
        caps_in_flight: 5,
        caps_awaiting_approval: 3,
        rounds_accept: 3,
        worktrees: PathBuf::from("w"),
        main_checkout: PathBuf::from("."),
        done_state: "Done".to_string(),
        feasible_label: "S-feasible".to_string(),
        needs_review_label: "S-needs-review".to_string(),
        needs_setup_label: "S-needs-setup".to_string(),
        deploy_failed_label: "S-deploy-failed".to_string(),
        projects,
        products: vec![],
        workspace: None,
        db_path: PathBuf::from("db"),
        tracker_token_file: PathBuf::from("t"),
        runner: Err(Vec::new()),
        deploy: Err(Vec::new()),
        intake: Err(Vec::new()),
        plan: Err(Vec::new()),
        ideate: Err(Vec::new()),
        merge: Err(Vec::new()),
        rounds_red: 3,
        rounds_green: 3,
        rounds_review: 3,
        rounds_evidence: 3,
        github_base: "main".to_string(),
        evidence_branch: "factory-evidence".to_string(),
        linear_team: "Cityloom".to_string(),
        states: StateNames { working: "In Progress".to_string(), review: "In Review".to_string(), triage: "Triage".to_string(), done: "Done".to_string() },
        implement: Err(Vec::new()),
        daemon: Ok(Default::default()),
        hooks: Ok(None),
        sandbox: Ok(None),
    }
}

pub fn issue(n: u32, state: &str, project_id: Option<&str>) -> RawIssue {
    RawIssue {
        key: IssueKey { repo: "o/r".to_string(), identifier: format!("CLM-{n}") },
        title: format!("Title {n}"),
        state: state.to_string(),
        labels: vec![],
        project_id: project_id.map(str::to_string),
        branch: format!("factory/clm-{n}"),
        comments: vec![],
    }
}

#[derive(Default)]
pub struct FakeIssues {
    /// What the team's read answers: every issue of the team, whatever its project.
    pub by_team: HashMap<String, Result<Vec<RawIssue>, SourceError>>,
    pub calls: RefCell<Vec<String>>,
}

impl IssueSource for FakeIssues {
    fn work_items_for_team(&self, team: &str, states: &[String], done_state: &str, done_since: i64) -> Result<Vec<RawIssue>, SourceError> {
        self.calls.borrow_mut().push(format!("work_items_for_team {team} {} done {done_state} since {done_since}", states.join(",")));
        self.by_team.get(team).cloned().unwrap_or(Ok(vec![]))
    }
}

#[derive(Default)]
pub struct FakeOthers {
    pub calls: RefCell<Vec<String>>,
    /// Branches that have a merged factory PR.
    pub merged: HashSet<String>,
    /// Issue identifiers whose worktree cannot be read.
    pub failing_worktrees: HashSet<String>,
    /// The factory PR of a branch, open or not.
    pub prs: HashMap<String, PrFacts>,
}

impl PrSource for FakeOthers {
    fn prs_for_branch(&self, branch: &str) -> Result<BranchPrs, SourceError> {
        self.calls.borrow_mut().push(format!("prs_for_branch {branch}"));
        Ok(BranchPrs { pr: self.prs.get(branch).cloned(), merged: self.merged.contains(branch) })
    }
}

impl GitSource for FakeOthers {
    fn worktree(&self, identifier: &str) -> Result<Option<WorktreeFacts>, SourceError> {
        self.calls.borrow_mut().push(format!("worktree {identifier}"));
        if self.failing_worktrees.contains(identifier) {
            return Err(SourceError::Command(format!("{identifier} is not a repository")));
        }
        Ok(None)
    }
}

/// One request a local test server received.
pub struct Request {
    pub path: String,
    /// Header (name lower-cased, value) pairs.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v.as_str())
    }
}

/// A local HTTP server: `handler(request)` gives (status, body). Returns its base URL.
pub fn serve_http(handler: impl Fn(&Request) -> (u16, String) + Send + 'static) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap_or(0);
            let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
                }
            }
            let length = headers.iter().find(|(n, _)| n == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let (status, answer) = handler(&Request { path, headers, body });
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    url
}

/// A local GraphQL server: `handler(authorization, request json)` gives (status, body).
/// Returns the endpoint URL.
pub fn serve(handler: impl Fn(&str, &serde_json::Value) -> (u16, String) + Send + 'static) -> String {
    let base = serve_http(move |r| {
        let request = serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null);
        handler(r.header("authorization"), &request)
    });
    format!("{base}/graphql")
}

/// A product of these repositories (the first is the primary), for a test that routes by repository.
pub fn product_of(repos: &[&str]) -> crate::config::ProductConfig {
    crate::config::ProductConfig {
        name: "Prod".to_string(),
        team: "Cityloom".to_string(),
        paused_projects: vec![],
        repos: repos.iter().map(|r| crate::config::ProductRepo { repo: (*r).to_string(), site: None }).collect(),
    }
}

/// A plan record's comment body: the header, then the plan.
pub fn plan_body(plan: &str) -> String {
    crate::intake::intake_text::plan(plan)
}

/// A checkout for a test and, beside it, its factory folder: a factory folder inside a checkout is refused.
pub struct Fixture {
    _outer: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    pub fn new(config_json: &str) -> Fixture {
        let outer = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(outer.path()).unwrap().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(factory_of(&root)).unwrap();
        std::fs::write(factory_of(&root).join("config.json"), config_json).unwrap();
        Fixture { _outer: outer, root }
    }

    /// The checkout.
    pub fn path(&self) -> &Path {
        &self.root
    }
}

/// The factory folder beside the checkout at `root`.
pub fn factory_of(root: &Path) -> PathBuf {
    root.with_file_name("factory")
}

/// The factory folder this repository commits for CityLoom.
pub fn committed_factory() -> PathBuf {
    std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../factory/cityloom")).unwrap()
}

/// A root that holds only what this repository commits of the factory: `.claude/factory` is a link to `scripts/factory`,
/// so `config.json` and the gates are found where the code looks for them in a cityloom checkout. The
/// root's name holds a hash of the link's target, so two checkouts testing at once do not share a link.
pub fn committed_root() -> PathBuf {
    let factory_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/factory");
    let target = std::fs::canonicalize(factory_dir).unwrap();
    let mut hasher = DefaultHasher::new();
    target.hash(&mut hasher);
    let root = std::env::temp_dir().join(format!("kiln-committed-root-{}-{:x}", std::process::id() / 100_000, hasher.finish()));
    let factory = root.join(".claude/factory");
    std::fs::create_dir_all(factory.parent().unwrap()).unwrap();
    // Another test thread may make it first; the link is the same.
    let _ = std::os::unix::fs::symlink(target, &factory);
    root
}

/// A cityloom checkout (its `web/`, `website/` and `.claude/skills`), named by `CITYLOOM_ROOT`; `None` skips the tests that read
/// the product's own files, which are not in this repository.
pub fn cityloom_root() -> Option<PathBuf> {
    let root = std::env::var_os("CITYLOOM_ROOT").map(PathBuf::from);
    if root.is_none() {
        eprintln!("skipped: set CITYLOOM_ROOT to a cityloom checkout to run this test");
    }
    root
}

/// Has `run` stop a shell script that keeps starting children, once per delay, and gives the delays after which a child
/// lived on. `run` gets the script and the delay, and returns once it has killed the script's process group.
///
/// The children write to `/dev/null`: one that held the output pipes could be caught later, when those are drained.
pub fn delays_that_leave_children(delays: impl IntoIterator<Item = Duration>, run: impl Fn(&str, Duration)) -> Vec<Duration> {
    let dir = tempfile::tempdir().unwrap();
    let mut stopped = 0;
    let mut leaked = Vec::new();
    for (round, delay) in delays.into_iter().enumerate() {
        let pidfile = dir.path().join(round.to_string());
        let script = format!("echo $$ > '{}'; i=0; while [ $i -lt 200 ]; do sleep 60 >/dev/null 2>&1 & i=$((i+1)); done; wait", pidfile.display());
        run(&script, delay);
        // Without a pid the script was stopped before it started any child.
        let Some(pid) = std::fs::read_to_string(&pidfile).ok().and_then(|pid| pid.trim().parse::<libc::pid_t>().ok()) else {
            continue;
        };
        stopped += 1;
        // SAFETY: kill(2) takes only numbers; the group is the script's own. Signal 0 only asks whether it exists.
        let signal = |signal| unsafe { libc::kill(-pid, signal) == 0 };
        // What was killed may take a moment to be reaped.
        let deadline = Instant::now() + Duration::from_secs(1);
        while signal(0) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if signal(0) {
            leaked.push(delay);
            signal(libc::SIGKILL);
        }
    }
    assert!(stopped > 0, "no script got as far as starting children");
    leaked
}

/// Makes `dir` a real repository whose HEAD is one commit after its fork from `origin/main`, which has moved on since (another
/// issue was merged). Gives the fork: the only one of the two that is an ancestor of HEAD.
pub fn branch_main_has_passed(dir: &Path) -> String {
    let git = |args: &[&str]| {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(identity).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "fork"]);
    let fork = git(&["rev-parse", "HEAD"]);
    git(&["commit", "-q", "--allow-empty", "-m", "another issue, merged since"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&["checkout", "-q", "-b", "work", &fork]);
    git(&["commit", "-q", "--allow-empty", "-m", "the issue's work"]);
    fork
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_root_links_this_checkout() {
        let factory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/factory").canonicalize().unwrap();
        let root = committed_root();
        assert_eq!(root.join(".claude/factory").canonicalize().unwrap(), factory);
        let mut hasher = DefaultHasher::new();
        factory.hash(&mut hasher);
        assert!(root.to_str().unwrap().ends_with(&format!("-{:x}", hasher.finish())));
    }
}
