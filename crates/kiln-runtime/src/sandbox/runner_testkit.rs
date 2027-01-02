//! The scripted sandbox and the small builders the runner's tests share (also used by `runner_provision`'s tests).

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use crate::gates::verification::VerificationService;
use crate::intake::triage;
use kiln_core::facts::IssueKey;
use kiln_core::provider::{Outcome, Station};
use std::path::Path;

use crate::config::RunnerConfig;
use crate::sandbox::runner::{StationJob, StationMode, StationRun};
use crate::sandbox::{ExecOutput, ExecUser, Network, Sandbox, SandboxError, SandboxSpec};
use crate::store::Store;

/// What the fake's `database_url` gives: the shape `Docker` makes on the shared Postgres (made-up role and password).
pub(crate) const DATABASE_URL: &str = "postgres://kiln_wi_x:pw@kiln-postgres:5432/kiln_db_y";

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Call {
    Create(SandboxSpec),
    SetNetwork(String, Network),
    Exec { name: String, user: ExecUser, env: Vec<(String, String)>, workdir: Option<String>, argv: Vec<String> },
    Remove(String),
    List(String),
    Put { name: String, dest: String, bytes: Vec<u8> },
    Get { name: String, src: String, max: u64 },
    DatabaseUrl(String),
}

/// A scripted sandbox: setup commands succeed, `claude` and `pkill` answer what the test set, and every call is
/// recorded in order.
pub(crate) struct Fake {
    pub(crate) calls: RefCell<Vec<Call>>,
    pub(crate) claude: Result<ExecOutput, SandboxError>,
    /// What happens on the host while `claude` runs.
    pub(crate) meanwhile: Box<dyn Fn()>,
    pub(crate) remove: Result<(), SandboxError>,
    pub(crate) listing: Vec<String>,
    /// `list_named` answers with the name it was asked about, as a sandbox that exists would.
    pub(crate) lists_what_is_asked: bool,
    /// What `pkill` exits with.
    pub(crate) pkill_status: i32,
    /// What `pgrep -u` exits with: 1 finds nobody, 0 finds a survivor.
    pub(crate) pgrep_status: i32,
    /// What root's look for the scan's tools prints as missing.
    pub(crate) tools_missing: Vec<&'static str>,
    /// The commit the credential scan of a clean range prints.
    pub(crate) scan_head: String,
    /// What the export scripts exit with, by name (`object`, `bundle`, `verify`, `publish`); 0 when not listed.
    pub(crate) script_status: Vec<(&'static str, i32)>,
    /// The next answers of `pgrep -u`, before `pgrep_status` is used.
    pub(crate) pgrep_script: RefCell<Vec<i32>>,
    /// Index of a setup command that fails with this status.
    pub(crate) setup_fails_at: Option<(usize, i32)>,
    /// What `create` answers.
    pub(crate) create: Result<(), SandboxError>,
    /// How many commands came through `exec_shielded`.
    pub(crate) shielded: RefCell<Vec<String>>,
    /// What `get_file` answers.
    pub(crate) bundle: Result<Vec<u8>, SandboxError>,
    /// Files by their path in the sandbox: `get_file` answers these before it answers `bundle`.
    pub(crate) files: Vec<(String, Vec<u8>)>,
    /// What `find` (the listing of a scratch folder) prints.
    pub(crate) find_stdout: String,
    /// What `git rev-list --count` prints.
    pub(crate) commits: String,
    /// What `put_file` answers.
    pub(crate) put: Result<(), SandboxError>,
    /// What `database_url` answers.
    pub(crate) database: Result<String, SandboxError>,
    /// The status and stderr of a failing `provision.sh`.
    pub(crate) provision_fails: Option<(i32, String)>,
    /// The networks `set_network` refuses.
    pub(crate) network_fails: Vec<Network>,
    /// A command (by its first word) that exits with this status, whoever runs it.
    /// A destination `put_file` refuses.
    pub(crate) put_fails_at: Option<String>,
    pub(crate) exec_fails: Option<(String, i32)>,
    /// The line `check_fetch.py` refuses the branch with.
    pub(crate) fetch_refused: Option<&'static str>,
    /// What `work_item_tokens` answers: nothing spent, unless a test says otherwise.
    pub(crate) tokens: Result<u64, String>,
    /// The work items `work_item_tokens` was asked about. Kept apart from `calls`, which is the sandbox's own.
    pub(crate) token_reads: RefCell<Vec<String>>,
    /// A command (by its first word) whose `exec` is an error (an interrupt, say).
    pub(crate) exec_error: Option<(String, SandboxError)>,
}

impl Fake {
    pub(crate) fn answering(output: Result<ExecOutput, SandboxError>) -> Fake {
        Fake {
            calls: RefCell::default(),
            claude: output,
            meanwhile: Box::new(|| {}),
            remove: Ok(()),
            listing: Vec::new(),
            lists_what_is_asked: false,
            pkill_status: 0,
            pgrep_status: 1,
            tools_missing: Vec::new(),
            script_status: Vec::new(),
            pgrep_script: RefCell::default(),
            scan_head: "89abcdef0123456789abcdef0123456789abcdef".to_string(),
            setup_fails_at: None,
            create: Ok(()),
            shielded: RefCell::default(),
            bundle: Ok(b"BUNDLE".to_vec()),
            files: Vec::new(),
            find_stdout: String::new(),
            commits: "2".to_string(),
            put: Ok(()),
            database: Ok(DATABASE_URL.to_string()),
            network_fails: Vec::new(),
            put_fails_at: None,
            provision_fails: None,
            exec_fails: None,
            fetch_refused: None,
            exec_error: None,
            tokens: Ok(0),
            token_reads: RefCell::default(),
        }
    }
    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }
    pub(crate) fn removed(&self) -> Vec<String> {
        self.calls().into_iter().filter_map(|c| if let Call::Remove(n) = c { Some(n) } else { None }).collect()
    }
}

impl Sandbox for Fake {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
        self.calls.borrow_mut().push(Call::Create(spec.clone()));
        self.create.clone()
    }
    fn set_network(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        self.calls.borrow_mut().push(Call::SetNetwork(name.into(), network.clone()));
        if self.network_fails.contains(network) { Err(SandboxError::Failed("the network said no".into())) } else { Ok(()) }
    }
    fn exec_shielded(
        &self,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        self.shielded.borrow_mut().push(argv[0].clone());
        self.exec(name, user, env, workdir, argv, timeout)
    }
    fn exec(
        &self,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        _timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        let setup_index = self.calls.borrow().iter().filter(|c| matches!(c, Call::Exec { user: ExecUser::Root, argv, .. } if argv[0] != "pkill")).count();
        self.calls.borrow_mut().push(Call::Exec { name: name.into(), user, env: env.to_vec(), workdir: workdir.map(str::to_string), argv: argv.to_vec() });
        let ok = Ok(ExecOutput { status: 0, stdout: String::new(), stderr: String::new() });
        // The line added to the user's bazelrc is no `sh` a test means to break.
        if let Some((command, error)) = &self.exec_error
            && *command == argv[0]
            && !argv.last().is_some_and(|a| a.ends_with(".bazelrc"))
        {
            return Err(error.clone());
        }
        if let Some((command, status)) = &self.exec_fails
            && *command == argv[0]
        {
            return Ok(ExecOutput { status: *status, stdout: String::new(), stderr: "boom".into() });
        }
        match (user, argv[0].as_str()) {
            (ExecUser::Root, "bash") => Ok(match &self.provision_fails {
                Some((status, stderr)) => ExecOutput { status: *status, stdout: String::new(), stderr: stderr.clone() },
                None => ExecOutput { status: 0, stdout: "provision: installing\n".to_string(), stderr: String::new() },
            }),
            (ExecUser::Uid(_), "npm" | "cp") => ok,
            (ExecUser::Uid(_), "python3") => Ok(self.fetch_refused.map_or_else(
                || ExecOutput { status: 0, stdout: String::new(), stderr: String::new() },
                |line| ExecOutput { status: 1, stdout: format!("{line}\n"), stderr: String::new() },
            )),
            (ExecUser::Uid(_), "bazel") => {
                let listed = argv.get(2).filter(|_| argv[1] == "query").and_then(|q| q.split('@').nth(1)).and_then(|q| q.split('/').next());
                Ok(ExecOutput { status: 0, stdout: listed.map_or_else(String::new, |hub| format!("@{hub}//:serde\n")), stderr: String::new() })
            }
            (ExecUser::Uid(_), "sh") if script_name(&argv[2]) == "unknown" => ok,
            (ExecUser::Uid(_), "timeout") => {
                (self.meanwhile)();
                self.claude.clone()
            }
            (ExecUser::Uid(_), "git") if git_command(argv) == "rev-list" => {
                Ok(ExecOutput { status: 0, stdout: format!("{}\n", self.commits), stderr: String::new() })
            }
            (ExecUser::Uid(_), "git") if matches!(git_command(argv), "bundle" | "update-ref") => ok,
            // The credential scan's first script prints the commit whose objects it wrote out.
            (ExecUser::Root, "sh") if script_name(&argv[2]) == "object" => {
                let status = self.script_status.iter().find(|(n, _)| *n == "object").map_or(0, |(_, s)| *s);
                Ok(ExecOutput { status, stdout: format!("{}\n", self.scan_head), stderr: String::new() })
            }
            (ExecUser::Root, "sh") if script_name(&argv[2]) != "unknown" => {
                let status = self.script_status.iter().find(|(n, _)| *n == script_name(&argv[2])).map_or(0, |(_, s)| *s);
                let stdout =
                    if script_name(&argv[2]) == "tools" { self.tools_missing.iter().map(|t| format!("missing {t}\n")).collect() } else { String::new() };
                Ok(ExecOutput { status, stdout, stderr: String::new() })
            }
            (ExecUser::Root, "find") => Ok(ExecOutput { status: 0, stdout: self.find_stdout.clone(), stderr: String::new() }),
            (ExecUser::Root, "pgrep") => Ok(ExecOutput {
                status: {
                    let mut script = self.pgrep_script.borrow_mut();
                    if script.is_empty() { self.pgrep_status } else { script.remove(0) }
                },
                stdout: String::new(),
                stderr: String::new(),
            }),
            (ExecUser::Root, "pkill") => Ok(ExecOutput { status: 1, stdout: String::new(), stderr: "Operation not permitted".into() }),
            (ExecUser::Uid(_), "pkill") => Ok(ExecOutput { status: self.pkill_status, stdout: String::new(), stderr: String::new() }),
            (ExecUser::Root, _) => match self.setup_fails_at {
                Some((i, status)) if i == setup_index => Ok(ExecOutput { status, stdout: String::new(), stderr: "boom".into() }),
                _ => ok,
            },
            _ => panic!("an unexpected command {argv:?}"),
        }
    }
    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        self.calls.borrow_mut().push(Call::Remove(name.into()));
        self.remove.clone()
    }
    fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
        self.calls.borrow_mut().push(Call::List(prefix.into()));
        if self.lists_what_is_asked {
            return Ok(vec![prefix.to_string()]);
        }
        Ok(self.listing.iter().filter(|n| n.starts_with(prefix)).cloned().collect())
    }

    fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
        self.calls.borrow_mut().push(Call::Put { name: name.into(), dest: dest.into(), bytes: bytes.to_vec() });
        if self.put_fails_at.as_deref() == Some(dest) {
            return Err(SandboxError::Failed("full".into()));
        }
        self.put.clone()
    }

    fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
        self.calls.borrow_mut().push(Call::Get { name: name.into(), src: src.into(), max });
        match self.files.iter().find(|(path, _)| path == src) {
            Some((_, bytes)) => Ok(bytes.clone()),
            None => self.bundle.clone(),
        }
    }

    fn database_url(&self, name: &str) -> Result<String, SandboxError> {
        self.calls.borrow_mut().push(Call::DatabaseUrl(name.into()));
        self.database.clone()
    }

    fn work_item_tokens(&self, work_item: &str) -> Result<u64, String> {
        self.token_reads.borrow_mut().push(work_item.into());
        self.tokens.clone()
    }
}

pub(crate) fn cfg() -> RunnerConfig {
    RunnerConfig {
        model: "claude-sonnet-5-5".to_string(),
        cpus: 2,
        memory: "4g".to_string(),
        timeout_seconds: 900,
        source_repo: PathBuf::from("/srv/repo"),
        source_remote: "https://example.com/o/r.git".to_string(),
        restricted_uid: 2001,
        claude_allowed_tools: crate::config::DEFAULT_ALLOWED_TOOLS.iter().map(|t| t.to_string()).collect(),
        per_station: Default::default(),
        max_tokens_per_work_item: None,
    }
}

/// The made-up provider key of the provisioned stations' tests.
pub(crate) const API_KEY: &str = "sk-ant-api03-LEAKEDVALUE0123456789abcdef";

/// A file holding `API_KEY` that only its owner may read.
pub(crate) fn api_key_file(dir: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let file = dir.join("api-key");
    std::fs::write(&file, format!("{API_KEY}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    file
}

/// `[sandbox]` settings whose key file is `api_key_file`'s; the other paths are only names.
pub(crate) fn sandbox_settings(dir: &std::path::Path) -> crate::config::SandboxConfig {
    crate::config::SandboxConfig {
        image: "kiln-toolchain:3".into(),
        api_key_file: api_key_file(dir),
        admin_token_file: dir.join("admin-token"),
        db_secret_file: dir.join("db-secret"),
        policy_dir: dir.join("policy"),
        state_dir: dir.join("state"),
        admin_port: 47830,
        db_connection_limit: 20,
        db_statement_timeout_secs: 600,
    }
}

pub(crate) const VALID: &str = r#"{"verdict":"feasible","flow":"code","howToBuild":"b","howToTest":"t","howToExercise":"e"}"#;
pub(crate) const PROMPT_TEXT: &str = "PROMPT-SENTINEL-do-the-thing";
pub(crate) const NONE: &[String] = &[];

pub(crate) fn stream(structured: &str, denials: &str, is_error: bool, text: &str) -> String {
    format!(
        "{{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-sonnet-5-5\"}}\n\
         {{\"type\":\"result\",\"is_error\":{is_error},\"result\":{},\"structured_output\":{structured},\"permission_denials\":{denials},\
         \"modelUsage\":{{\"claude-sonnet-5-5\":{{}}}},\"usage\":{{\"input_tokens\":1,\"output_tokens\":2}}}}\n",
        serde_json::to_string(text).unwrap()
    )
}

/// The stream line of one tool use.
pub(crate) fn tool_line(tool: &str, input: &serde_json::Value) -> String {
    serde_json::json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "name": tool, "input": input }] } }).to_string()
}

/// What is stored of the one feed in `dir`'s database: its `withheld` flag and its action texts.
pub(crate) fn feed_of(dir: &tempfile::TempDir) -> (bool, Vec<String>) {
    let db = rusqlite::Connection::open(dir.path().join("t.db")).unwrap();
    let withheld = db.query_row("SELECT withheld FROM station_feeds", [], |r| r.get(0)).unwrap();
    let mut statement = db.prepare("SELECT text FROM station_actions ORDER BY seq").unwrap();
    let texts = statement.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    (withheld, texts)
}

pub(crate) fn done(stdout: String) -> Result<ExecOutput, SandboxError> {
    Ok(ExecOutput { status: 0, stdout, stderr: String::new() })
}

pub(crate) fn key() -> IssueKey {
    IssueKey { repo: "o/r".into(), identifier: "CLM-12".into() }
}

pub(crate) fn job<'a>(issue: &'a IssueKey, secrets: &'a [String]) -> StationJob<'a> {
    StationJob {
        station: Station::Triage,
        issue,
        issue_block: PROMPT_TEXT,
        agent_file_text: "---\nname: triage\n---\nJudge the issue.\n",
        schema: Some(triage::TRIAGE_SCHEMA),
        mode: StationMode::Default,
        provision: None,
        provisioning: None,
        secrets,
        workspace: None,
        export_from: None,
        max_bundle_bytes: 0,
        files: &[],
    }
}

pub(crate) fn new_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("t.db")).unwrap();
    (dir, store)
}

pub(crate) fn reason(run: &StationRun) -> String {
    match &run.outcome {
        Outcome::Failed { reason } => reason.clone(),
        other => panic!("not failed: {other:?}"),
    }
}

pub(crate) fn execs_of(fake: &Fake, user: ExecUser) -> Vec<Vec<String>> {
    fake.calls().into_iter().filter_map(|c| if let Call::Exec { user: u, argv, .. } = c { (u == user).then_some(argv) } else { None }).collect()
}

pub(crate) const WORKSPACE: &str = "/work/clm-12";

/// A linked worktree `clm-12` in `dir`, as far as Kiln looks at one: a `.git` file that points into the repository's git
/// directory (`<dir>/main/.git`).
pub(crate) fn linked_worktree(dir: &std::path::Path) -> std::path::PathBuf {
    let work = dir.join("worktrees").join("clm-12");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join(".git"), format!("gitdir: {}/main/.git/worktrees/clm-12\n", dir.display())).unwrap();
    work
}

/// The git subcommand of an argument vector (after `git` and its global options).
fn git_command(argv: &[String]) -> &str {
    argv.iter().skip(1).find(|a| !a.starts_with("--")).map_or("", String::as_str)
}

/// Which of the scan's root scripts an `sh -c` argument is.
pub(crate) fn script_name(script: &str) -> &'static str {
    use crate::sandbox::runner_scan::{BUNDLE_SCRIPT, OBJECT_SCRIPT, PUBLISH_SCRIPT, TOOLS_SCRIPT, VERIFY_SCRIPT};
    [("tools", TOOLS_SCRIPT), ("object", OBJECT_SCRIPT), ("bundle", BUNDLE_SCRIPT), ("verify", VERIFY_SCRIPT), ("publish", PUBLISH_SCRIPT)]
        .into_iter()
        .find(|(_, text)| *text == script)
        .map_or("unknown", |(name, _)| name)
}

pub(crate) const TAG: &str = "kiln-warm:one";

/// The warm images of the station tests: one image, of one commit of main.
#[derive(Debug)]
pub(crate) struct OneImage;

impl VerificationService for OneImage {
    fn environment(&self) -> &crate::gates::verification::Environment {
        &crate::gates::verification::CITYLOOM
    }
    fn base_of(&self, _: &Path, _: &Path, head: Option<&str>) -> Result<String, String> {
        assert_eq!(head, None, "a station's base is of the workspace's own head");
        Ok("5".repeat(40))
    }
    fn build(&self, _: &dyn Sandbox, _: &Path, base: &str, _: u32, _: &str, _: u32) -> Result<String, String> {
        assert_eq!(base, "5".repeat(40));
        Ok(TAG.into())
    }
    fn exists(&self, _: &str) -> bool {
        true
    }
}
