//! Runs one station in a disposable sandbox: create it, set up a restricted user, run Claude as that user, read the
//! answer, and remove the sandbox on every path. One `station_attempts` row is written when the run ends.
//!
//! The restricted-user recipe is the one phase 0 proved (`probes/restricted-claude.sh`, task 1): the sandbox is a
//! clone of `runner.source_repo` at the same absolute path, and Claude runs as a numeric uid that has no sudo and no
//! docker access. No credential value is read here: the sign-in files are copied inside the sandbox by `cp` as root.
//!
//! `sbx exec [flags] SANDBOX COMMAND [ARG...]` stops reading flags at the sandbox name (checked with a sandbox that
//! does not exist: `claude -p ... --model x` after the name reached "sandbox not found", not "unknown flag"), so
//! Claude's own `-p` and `--` flags pass through untouched and no `--` is added.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use serde_json::Value;
use treadle_core::claude::{StreamResult, classify_redacting, parse_stream, sanitise};
use treadle_core::facts::IssueKey;
use treadle_core::provider::{Outcome, Station};
use treadle_core::triage;

use crate::claude_cmd::{StationCommand, UNSET_ENV, build, new_nonce, station_prompt};
use crate::config::RunnerConfig;
use crate::sandbox::{CREATE_TIMEOUT, ExecUser, QUICK_TIMEOUT, Sandbox, SandboxError, SandboxSpec};
use crate::store::{StationAttempt, Store};

/// What a stale sweep removes: every sandbox this program made. Others (`p0-claude`) are left alone.
pub(crate) const SANDBOX_PREFIX: &str = "treadle-";
const PROVIDER: &str = "claude";
/// The restricted user's home inside the sandbox.
pub(crate) const HOME: &str = "/home/station";
/// Each setup command is quick; this stops one from hanging the run.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Claude runs under coreutils `timeout` for the run's timeout plus this, so a `claude` that outlives a lost `sbx exec`
/// ends itself.
const CLAUDE_BACKSTOP_SLACK_SECS: u64 = 60;
/// How much of a reason, an error or a note is kept in the attempt row.
const DETAIL_MAX_CHARS: usize = 200;

/// What one station run came to. `result` is set only for a `Succeeded` run, and has passed the station's validator.
#[derive(Debug, Clone, PartialEq)]
pub struct StationRun {
    pub outcome: Outcome,
    pub result: Option<Value>,
    pub model: Option<String>,
    /// The tools Claude was denied (a denied tool makes the run `Failed`).
    pub denials: Vec<String>,
    /// The sandbox the run used (empty when it failed before one was made).
    pub sandbox: String,
    /// The `station_attempts` row of the run (`None` when the row could not be written).
    pub attempt_id: Option<i64>,
}

/// What a station is asked, apart from how it is run.
pub struct StationJob<'a> {
    pub station: Station,
    pub issue: &'a IssueKey,
    /// The issue's text, as data for the prompt.
    pub issue_block: &'a str,
    /// The text of the station's agent file (`.claude/agents/<station>.md`).
    pub agent_file_text: &'a str,
    /// The station's JSON schema; `None` for a station that returns text (its result is the run's final text).
    pub schema: Option<&'a str>,
    /// Values the run knows it handed to Claude; each is redacted from a failure reason.
    pub secrets: &'a [String],
}

/// The ordered root commands that make the restricted user, as argument vectors (no shell). `uid` is numeric because
/// `sbx exec -u` does not find a user created at run time by name; `clone` is the sandbox's clone path.
pub fn setup_commands(uid: u32, clone: &str) -> Vec<Vec<String>> {
    let owner = format!("{uid}:{uid}");
    let claude_dir = format!("{HOME}/.claude");
    let credentials = format!("{claude_dir}/.credentials.json");
    let account = format!("{HOME}/.claude.json");
    let gitconfig = format!("{HOME}/.gitconfig");
    let uid_text = uid.to_string();
    let steps: Vec<Vec<&str>> = vec![
        vec!["useradd", "-u", &uid_text, "-m", "-d", HOME, "-s", "/bin/sh", "station"],
        vec!["mkdir", "-p", &claude_dir],
        vec!["cp", "/home/agent/.claude/.credentials.json", &credentials],
        vec!["cp", "/home/agent/.claude.json", &account],
        vec!["git", "config", "--file", &gitconfig, "safe.directory", clone],
        vec!["chown", "-R", &owner, HOME],
        vec!["chmod", "700", HOME, &claude_dir],
        vec!["chmod", "600", &credentials, &account],
    ];
    steps.into_iter().map(|step| step.into_iter().map(String::from).collect()).collect()
}

/// The command that stops this run's `claude` inside the sandbox: an argument vector, never `sh -c` (a shell
/// wrapper's own command line would match its own pattern). The marker holds only `[A-Za-z0-9:-]`.
pub fn stop_command(marker: &str) -> Vec<String> {
    ["pkill", "-TERM", "-f"].iter().map(|s| s.to_string()).chain([format!("claude -p .*{marker}")]).collect()
}

fn station_name(station: Station) -> String {
    format!("{station:?}").to_lowercase()
}

/// `treadle-<station>-<startEpochSecs>-<fragment>`, all `[a-z0-9-]`. The start time lets a later sweep tell an old
/// sandbox from a live one; `fragment` comes from its own random draw (not the run's marker nonce, which must stay
/// unguessable) and keeps two runs that start in the same second apart.
fn sandbox_name(station: Station, started_at: i64, fragment: &str) -> Result<String, String> {
    named(&station_name(station), started_at, fragment)
}

/// `sandbox_name` for any label: a station's name, or `selfcheck` for the start-up check.
pub(crate) fn named(label: &str, started_at: i64, fragment: &str) -> Result<String, String> {
    if started_at < 0 || fragment.is_empty() || !fragment.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("a sandbox name needs a non-negative start time and a hex fragment".to_string());
    }
    Ok(format!("{SANDBOX_PREFIX}{label}-{started_at}-{}", &fragment[..fragment.len().min(8)]))
}

/// The start time inside a name made by `sandbox_name`; `None` for any other `treadle-` name.
fn started_at_of(name: &str) -> Option<i64> {
    let mut parts = name.strip_prefix(SANDBOX_PREFIX)?.splitn(3, '-');
    let (_station, epoch, fragment) = (parts.next()?, parts.next()?, parts.next()?);
    if fragment.is_empty() || !epoch.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    epoch.parse().ok()
}

type Validator = fn(&Value) -> Result<(), String>;

/// The check a station's result must pass. A station without one cannot run: its answer could not be trusted.
fn validator(station: Station) -> Option<Validator> {
    match station {
        Station::Triage => Some(|v| triage::validate(v).map(|_| ())),
        Station::Planner => Some(|v| match v.as_str() {
            Some(text) if !text.trim().is_empty() => Ok(()),
            _ => Err("the text result is blank".to_string()),
        }),
        _ => None,
    }
}

pub(crate) fn describe(error: &SandboxError) -> String {
    match error {
        SandboxError::NotFound => "the sandbox was not found".to_string(),
        SandboxError::TimedOut => "the command timed out".to_string(),
        SandboxError::Interrupted => "interrupted".to_string(),
        SandboxError::Failed(message) => message.clone(),
    }
}

fn clip(text: &str, secrets: &[String]) -> String {
    sanitise(text, secrets).chars().take(DETAIL_MAX_CHARS).collect()
}

/// Removes the sandbox when dropped, unless `remove` already did. This is the net under a panic that gets past
/// `run_with`'s own handling; `remove` is the normal path and reports its error.
pub(crate) struct Guard<'a> {
    sandbox: &'a dyn Sandbox,
    name: String,
    armed: bool,
}

impl<'a> Guard<'a> {
    /// Armed from the start: build it before `create`, as a create that failed half-way may have left a sandbox.
    pub(crate) fn new(sandbox: &'a dyn Sandbox, name: String) -> Guard<'a> {
        Guard { sandbox, name, armed: true }
    }

    pub(crate) fn remove(&mut self) -> Option<String> {
        self.armed = false;
        self.sandbox.remove(&self.name).err().map(|e| describe(&e))
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Reached only while unwinding: there is no caller to tell, and the next start-up sweep removes a leftover.
            let _ = self.sandbox.remove(&self.name);
        }
    }
}

/// What the sandbox part of a run found, before the row is written.
struct Body {
    outcome: Outcome,
    result: Option<Value>,
    model: Option<String>,
    denials: Vec<String>,
    /// The attempt row's `detail`: a fixed phrase and small facts only, never text a model or the sandbox wrote. The
    /// outcome's reason (redacted, clipped) goes to the caller, not to the database.
    detail: String,
    /// More fixed phrases (a stop signal, a removal error).
    notes: Vec<String>,
}

impl Body {
    fn failed(reason: impl Into<String>, detail: impl Into<String>) -> Body {
        Body { outcome: Outcome::Failed { reason: reason.into() }, result: None, model: None, denials: Vec::new(), detail: detail.into(), notes: Vec::new() }
    }
}

/// Runs one station. The sandbox is removed on every path; the outcome is `Succeeded` only when Claude succeeded,
/// was denied no tool, and its structured result passes the station's validator.
pub fn run_station(sandbox: &dyn Sandbox, store: &Store, cfg: &RunnerConfig, job: &StationJob, now: &dyn Fn() -> i64) -> StationRun {
    run_with(sandbox, store, cfg, job, now, &parse_stream)
}

fn run_with(
    sandbox: &dyn Sandbox,
    store: &Store,
    cfg: &RunnerConfig,
    job: &StationJob,
    now: &dyn Fn() -> i64,
    parse: &dyn Fn(&str) -> Result<StreamResult, String>,
) -> StationRun {
    let started_at = now();
    // Everything that can fail before a sandbox exists is checked first, so a bad request costs no sandbox.
    let (name, body) = match prepare(cfg, job, started_at) {
        Err(reason) => (String::new(), Body::failed(reason, "the run could not be prepared")),
        Ok((name, command, check)) => {
            // Armed before `create`: a create that failed half-way may have left a sandbox behind.
            let mut guard = Guard::new(sandbox, name.clone());
            let mut body = catch_unwind(AssertUnwindSafe(|| execute(sandbox, cfg, job, &name, &command, check, parse)))
                // The panic's text may quote the model's output, so it is not kept.
                .unwrap_or_else(|_| Body::failed("internal error while running the station", "internal error"));
            if guard.remove().is_some() {
                body.notes.push("sandbox removal failed".to_string());
            }
            (name, body)
        }
    };
    finish(store, cfg, job, name, body, started_at, now())
}

/// The sandbox name, the command and the validator for a run, or why it cannot run.
fn prepare(cfg: &RunnerConfig, job: &StationJob, started_at: i64) -> Result<(String, StationCommand, Validator), String> {
    let check = validator(job.station).ok_or_else(|| format!("no validator for the {} station", station_name(job.station)))?;
    // Two separate draws: the nonce is in Claude's command line (a marker), the fragment is in the sandbox's name.
    let nonce = new_nonce()?;
    let name = sandbox_name(job.station, started_at, &new_nonce()?)?;
    let prompt = station_prompt(job.agent_file_text, job.issue_block, &cfg.claude_allowed_tools);
    let command = build(job.station, &prompt, job.schema, cfg, &job.issue.identifier, &nonce)?;
    Ok((name, command, check))
}

/// The run's argument vector: `build`'s, behind `timeout <timeout_seconds + 60> env -u NAME ...` (a `-u` for each of
/// [`UNSET_ENV`]). The `-u`s remove those variables even if the sandbox's environment holds them (the subscription
/// sign-in must be what is used). `timeout` is the backstop: a `claude` that outlives a lost `sbx exec` ends itself.
/// `env` replaces itself with `claude`, so `pkill -f 'claude -p .*<marker>'` still matches the process's command line
/// (the marker is the prompt's first bytes, well inside the 4096 that `pkill` reads).
fn claude_argv(command: &StationCommand, timeout_seconds: u64) -> Vec<String> {
    let unset = UNSET_ENV.iter().flat_map(|name| ["-u".to_string(), name.to_string()]);
    let backstop = timeout_seconds.saturating_add(CLAUDE_BACKSTOP_SLACK_SECS).to_string();
    ["timeout".to_string(), backstop, "env".to_string()].into_iter().chain(unset).chain(command.argv.iter().cloned()).collect()
}

/// Everything between creating the sandbox and removing it.
/// Creates the sandbox and makes the restricted user in it. The error is the reason (redacted, clipped) and the fixed
/// detail for the attempt row.
/// The reason and the fixed detail of a run that Treadle's own interrupt ended.
fn interrupted_run() -> (String, String) {
    ("the station was interrupted".to_string(), "interrupted".to_string())
}

pub(crate) fn provision(sandbox: &dyn Sandbox, cfg: &RunnerConfig, name: &str, secrets: &[String]) -> Result<(), (String, String)> {
    let spec = SandboxSpec { name: name.to_string(), source_repo: cfg.source_repo.clone(), cpus: cfg.cpus, memory: cfg.memory.clone() };
    if let Err(e) = sandbox.create(&spec) {
        if e == SandboxError::Interrupted {
            return Err(interrupted_run());
        }
        return Err((format!("the sandbox could not be created: {}", clip(&describe(&e), secrets)), "the sandbox could not be created".to_string()));
    }
    let clone = cfg.source_repo.to_string_lossy();
    for (index, step) in setup_commands(cfg.restricted_uid, &clone).iter().enumerate() {
        // Only the command's name and status: its stderr is the sandbox's, not ours to repeat.
        let (problem, detail) = match sandbox.exec(name, ExecUser::Root, &[], None, step, STEP_TIMEOUT) {
            Ok(output) if output.status == 0 => continue,
            Ok(output) => (format!("exited {}", output.status), format!("setup step {index} failed with status {}", output.status)),
            Err(SandboxError::Interrupted) => return Err(interrupted_run()),
            Err(e) => (describe(&e), format!("setup step {index} failed")),
        };
        return Err((format!("sandbox setup failed at step {index} ({}): {}", step[0], clip(&problem, secrets)), detail));
    }

    Ok(())
}

fn execute(
    sandbox: &dyn Sandbox,
    cfg: &RunnerConfig,
    job: &StationJob,
    name: &str,
    command: &StationCommand,
    check: Validator,
    parse: &dyn Fn(&str) -> Result<StreamResult, String>,
) -> Body {
    if let Err((reason, detail)) = provision(sandbox, cfg, name, job.secrets) {
        return Body::failed(reason, detail);
    }
    let clone = cfg.source_repo.to_string_lossy();

    let mut env = command.env.clone();
    env.push(("HOME".to_string(), HOME.to_string()));
    let timeout = Duration::from_secs(cfg.timeout_seconds);
    match sandbox.exec(name, ExecUser::Uid(cfg.restricted_uid), &env, Some(&clone), &claude_argv(command, cfg.timeout_seconds), timeout) {
        Ok(output) => interpret(job, check, output.status, &output.stdout, parse),
        Err(stopped @ (SandboxError::TimedOut | SandboxError::Interrupted)) => {
            // The host-side `sbx exec` is already killed; this stops Claude itself, which would otherwise outlive it
            // until the sandbox is removed. Shielded: an interrupt must not cut the cleanup short.
            let note = match sandbox.exec_shielded(name, ExecUser::Root, &[], None, &stop_command(&command.marker), STOP_TIMEOUT) {
                Ok(output) => match output.status {
                    0 => "stop signal sent to claude".to_string(),
                    1 => "stop signal matched nothing".to_string(),
                    other => format!("pkill failed with status {other}"),
                },
                Err(_) => "stop signal could not be sent".to_string(),
            };
            let (reason, detail) = if stopped == SandboxError::Interrupted {
                interrupted_run()
            } else {
                (format!("the station timed out after {} seconds", cfg.timeout_seconds), "timed out".to_string())
            };
            Body { notes: vec![note], ..Body::failed(reason, detail) }
        }
        Err(SandboxError::NotFound) => {
            // `sbx exec` exits 125 for "could not run the command", which is not always a missing sandbox.
            let (reason, detail) = match sandbox.list_named(name) {
                Ok(names) if names.iter().any(|n| n == name) => {
                    ("sbx could not run the command (exit 125) though the sandbox exists", "sbx exited 125 though the sandbox exists")
                }
                Ok(_) => ("the sandbox is gone", "the sandbox is gone"),
                Err(_) => ("sbx exited 125 and the sandbox list failed", "sbx exited 125 and the sandbox list failed"),
            };
            Body::failed(reason, detail)
        }
        Err(SandboxError::Failed(message)) => Body::failed(clip(&message, job.secrets), "the sandbox command failed"),
    }
}

/// The name of the field a validator message is about (they start with it in backticks), or a fixed word. A message
/// can quote a model value after the name, so nothing else of it is kept.
fn field_of(problem: &str) -> String {
    problem
        .strip_prefix('`')
        .and_then(|rest| rest.split_once('`'))
        .map(|(field, _)| field)
        .filter(|field| !field.is_empty() && field.len() <= 40 && field.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or("result")
        .to_string()
}

/// A tool name made safe for the row: it comes from the model's stream.
fn tool_name_for_row(name: &str) -> String {
    name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*')).take(40).collect()
}

/// Reads Claude's answer. `Succeeded` needs Claude's own success, no denied tool and a result the station accepts.
fn interpret(job: &StationJob, check: Validator, status: i32, stdout: &str, parse: &dyn Fn(&str) -> Result<StreamResult, String>) -> Body {
    let parsed = parse(stdout).ok();
    let (model, denials) = parsed.as_ref().map(|p| (p.model.clone(), p.permission_denials.clone())).unwrap_or_default();
    let outcome = classify_redacting(status, stdout, job.secrets);
    let detail = match (&outcome, &parsed) {
        (Outcome::Failed { .. }, None) => "claude gave no result event".to_string(),
        (Outcome::Failed { .. }, Some(p)) if p.is_error => "claude reported an error".to_string(),
        (Outcome::Failed { .. }, Some(_)) => format!("claude exited with status {status}"),
        (Outcome::LoginError, _) => "claude is not signed in".to_string(),
        (Outcome::LimitReached { reset_at }, _) => reset_at.map_or("limit reached".to_string(), |t| format!("limit reached; resets at {t}")),
        (Outcome::Succeeded, _) => String::new(),
    };
    let mut body = Body { outcome, result: None, model, denials, detail, notes: Vec::new() };
    if body.outcome != Outcome::Succeeded {
        return body;
    }
    if !body.denials.is_empty() {
        body.outcome = Outcome::Failed { reason: clip(&format!("Claude was denied: {}", body.denials.join(", ")), job.secrets) };
        let tools: Vec<String> = body.denials.iter().map(|t| tool_name_for_row(t)).collect();
        body.detail = format!("denied tool: {}", tools.join(", "));
        return body;
    }
    // A station without a schema returns the run's final text; otherwise a `null` structured output is no result at all.
    let (value, missing) = match job.schema {
        None => (parsed.and_then(|p| p.text).map(Value::String), "no text result"),
        Some(_) => (parsed.and_then(|p| p.result).filter(|v| !v.is_null()), "no structured result"),
    };
    match value {
        None => {
            body.outcome = Outcome::Failed { reason: missing.to_string() };
            body.detail = missing.to_string();
        }
        Some(value) => match check(&value) {
            Ok(()) => body.result = Some(value),
            Err(problem) => {
                body.outcome = Outcome::Failed { reason: clip(&format!("invalid result: {problem}"), job.secrets) };
                body.detail = format!("invalid result: {}", field_of(&problem));
            }
        },
    }
    body
}

/// Writes the attempt row and returns the run. A row that cannot be written is reported on stderr: the run's answer
/// is still the caller's.
fn finish(store: &Store, cfg: &RunnerConfig, job: &StationJob, sandbox: String, body: Body, started_at: i64, ended_at: i64) -> StationRun {
    let outcome_name = match &body.outcome {
        Outcome::Succeeded => "succeeded",
        Outcome::LimitReached { .. } => "limit_reached",
        Outcome::LoginError => "login_error",
        Outcome::Failed { .. } => "failed",
    };
    let detail = std::iter::once(body.detail.clone()).filter(|d| !d.is_empty()).chain(body.notes.iter().cloned()).collect::<Vec<_>>().join("; ");
    let attempt = StationAttempt {
        repo: job.issue.repo.clone(),
        issue: job.issue.identifier.clone(),
        station: station_name(job.station),
        provider: PROVIDER.to_string(),
        // The model the run reported; the configured one when it reported none but a sandbox ran.
        model: body.model.clone().or_else(|| (!sandbox.is_empty()).then(|| cfg.model.clone())),
        sandbox: sandbox.clone(),
        outcome: outcome_name.to_string(),
        detail,
        started_at,
        ended_at,
    };
    let attempt_id = match store.record_attempt(&attempt) {
        Ok(id) => Some(id),
        Err(e) => {
            eprintln!("treadle: the attempt of {} was not recorded: {e}", job.issue.identifier);
            None
        }
    };
    StationRun { outcome: body.outcome, result: body.result, model: body.model, denials: body.denials, sandbox, attempt_id }
}

/// Slack on top of the longest possible run, for clock steps and the time between the sandbox's name being drawn and
/// its first command.
const SWEEP_SLACK_SECS: u64 = 300;

/// How old a `treadle-` sandbox must be before a sweep may call it stale: the longest a live run can take, so a sweep
/// never removes a run that is still going. That is the create (`CREATE_TIMEOUT`), each setup step (`STEP_TIMEOUT`),
/// Claude's own timeout, the stop signal (`STOP_TIMEOUT`), the removal and its listing (two `QUICK_TIMEOUT`), and slack.
pub fn sweep_age_secs(cfg: &RunnerConfig) -> i64 {
    let steps = setup_commands(cfg.restricted_uid, &cfg.source_repo.to_string_lossy()).len() as u64;
    let total = cfg
        .timeout_seconds
        .saturating_add(CREATE_TIMEOUT.as_secs())
        .saturating_add(steps * STEP_TIMEOUT.as_secs())
        .saturating_add(STOP_TIMEOUT.as_secs())
        .saturating_add(2 * QUICK_TIMEOUT.as_secs())
        .saturating_add(SWEEP_SLACK_SECS);
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// What a start-up sweep did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sweep {
    pub removed: Vec<String>,
    /// `treadle-` sandboxes young enough to belong to a live run, left alone.
    pub skipped: Vec<String>,
}

/// Removes the `treadle-` sandboxes a dead run left behind: those started more than `max_age_secs` before `now`
/// (callers pass [`sweep_age_secs`]), and those whose name carries no start time (an unknown format).
/// A younger one may belong to another Treadle that is running now, so it is skipped and reported. Other
/// sandboxes (`p0-claude`) are never touched. A failure is reported on stderr and the sandbox is left for the next
/// sweep.
///
/// Limits: a coordinator killed with SIGKILL leaves its sandbox until that sandbox is old enough for a sweep.
/// Ctrl-C and SIGTERM of a station command are handled (the run is stopped and its sandbox removed), so only a
/// kill that cannot be caught leaves one.
pub fn remove_stale(sandbox: &dyn Sandbox, now: i64, max_age_secs: i64) -> Sweep {
    let mut sweep = Sweep::default();
    let names = match sandbox.list_named(SANDBOX_PREFIX) {
        Ok(names) => names,
        Err(e) => {
            eprintln!("treadle: the sandboxes could not be listed: {}", describe(&e));
            return sweep;
        }
    };
    for name in names.into_iter().filter(|n| n.starts_with(SANDBOX_PREFIX)) {
        if started_at_of(&name).is_some_and(|started| started >= now.saturating_sub(max_age_secs)) {
            sweep.skipped.push(name);
            continue;
        }
        match sandbox.remove(&name) {
            Ok(()) => sweep.removed.push(name),
            Err(e) => eprintln!("treadle: stale sandbox {name} was not removed: {}", describe(&e)),
        }
    }
    sweep
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecOutput;
    use std::cell::RefCell;
    use std::path::PathBuf;

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Create(SandboxSpec),
        Exec { name: String, user: ExecUser, env: Vec<(String, String)>, workdir: Option<String>, argv: Vec<String> },
        Remove(String),
        List(String),
    }

    /// A scripted sandbox: setup commands succeed, `claude` and `pkill` answer what the test set, and every call is
    /// recorded in order.
    struct Fake {
        calls: RefCell<Vec<Call>>,
        claude: Result<ExecOutput, SandboxError>,
        remove: Result<(), SandboxError>,
        listing: Vec<String>,
        /// `list_named` answers with the name it was asked about, as a sandbox that exists would.
        lists_what_is_asked: bool,
        /// What `pkill` exits with.
        pkill_status: i32,
        /// Index of a setup command that fails with this status.
        setup_fails_at: Option<(usize, i32)>,
        /// What `create` answers.
        create: Result<(), SandboxError>,
        /// How many commands came through `exec_shielded`.
        shielded: RefCell<Vec<String>>,
    }

    impl Fake {
        fn answering(output: Result<ExecOutput, SandboxError>) -> Fake {
            Fake {
                calls: RefCell::default(),
                claude: output,
                remove: Ok(()),
                listing: Vec::new(),
                lists_what_is_asked: false,
                pkill_status: 0,
                setup_fails_at: None,
                create: Ok(()),
                shielded: RefCell::default(),
            }
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
        fn removed(&self) -> Vec<String> {
            self.calls().into_iter().filter_map(|c| if let Call::Remove(n) = c { Some(n) } else { None }).collect()
        }
    }

    impl Sandbox for Fake {
        fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Create(spec.clone()));
            self.create.clone()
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
            match (user, argv[0].as_str()) {
                (ExecUser::Uid(_), "timeout") => self.claude.clone(),
                (ExecUser::Root, "pkill") => Ok(ExecOutput { status: self.pkill_status, stdout: String::new(), stderr: String::new() }),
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
    }

    fn cfg() -> RunnerConfig {
        RunnerConfig {
            model: "claude-sonnet-5-5".to_string(),
            cpus: 2,
            memory: "4g".to_string(),
            timeout_seconds: 900,
            source_repo: PathBuf::from("/srv/repo"),
            source_remote: "https://example.com/o/r.git".to_string(),
            restricted_uid: 2001,
            claude_allowed_tools: crate::config::DEFAULT_ALLOWED_TOOLS.iter().map(|t| t.to_string()).collect(),
        }
    }

    const VALID: &str = r#"{"verdict":"feasible","flow":"code","howToBuild":"b","howToTest":"t","howToExercise":"e"}"#;
    const PROMPT_TEXT: &str = "PROMPT-SENTINEL-do-the-thing";
    const NONE: &[String] = &[];
    const SECRET: &str = "sk-ant-oat01-ABCDEFGHIJKLMNOP";

    fn stream(structured: &str, denials: &str, is_error: bool, text: &str) -> String {
        format!(
            "{{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-sonnet-5-5\"}}\n\
             {{\"type\":\"result\",\"is_error\":{is_error},\"result\":{},\"structured_output\":{structured},\"permission_denials\":{denials},\
             \"modelUsage\":{{\"claude-sonnet-5-5\":{{}}}},\"usage\":{{\"input_tokens\":1,\"output_tokens\":2}}}}\n",
            serde_json::to_string(text).unwrap()
        )
    }

    fn done(stdout: String) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status: 0, stdout, stderr: String::new() })
    }

    fn key() -> IssueKey {
        IssueKey { repo: "o/r".into(), identifier: "CLM-12".into() }
    }

    fn job<'a>(issue: &'a IssueKey, secrets: &'a [String]) -> StationJob<'a> {
        StationJob {
            station: Station::Triage,
            issue,
            issue_block: PROMPT_TEXT,
            agent_file_text: "---\nname: triage\n---\nJudge the issue.\n",
            schema: Some(triage::TRIAGE_SCHEMA),
            secrets,
        }
    }

    fn new_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    fn run(fake: &Fake, store: &Store, secrets: &[String]) -> StationRun {
        let issue = key();
        let ticks = RefCell::new(100);
        let clock = || {
            *ticks.borrow_mut() += 5;
            *ticks.borrow()
        };
        run_station(fake, store, &cfg(), &job(&issue, secrets), &clock)
    }

    fn reason(run: &StationRun) -> String {
        match &run.outcome {
            Outcome::Failed { reason } => reason.clone(),
            other => panic!("not failed: {other:?}"),
        }
    }

    fn execs_of(fake: &Fake, user: ExecUser) -> Vec<Vec<String>> {
        fake.calls().into_iter().filter_map(|c| if let Call::Exec { user: u, argv, .. } = c { (u == user).then_some(argv) } else { None }).collect()
    }

    #[test]
    fn the_setup_is_this_exact_ordered_list_of_root_commands() {
        let steps = setup_commands(2001, "/srv/repo");
        let line = |i: usize| steps[i].join(" ");
        assert_eq!(steps.len(), 8);
        assert_eq!(line(0), "useradd -u 2001 -m -d /home/station -s /bin/sh station");
        assert_eq!(line(1), "mkdir -p /home/station/.claude");
        assert_eq!(line(2), "cp /home/agent/.claude/.credentials.json /home/station/.claude/.credentials.json");
        assert_eq!(line(3), "cp /home/agent/.claude.json /home/station/.claude.json");
        assert_eq!(line(4), "git config --file /home/station/.gitconfig safe.directory /srv/repo");
        assert_eq!(line(5), "chown -R 2001:2001 /home/station");
        assert_eq!(line(6), "chmod 700 /home/station /home/station/.claude");
        assert_eq!(line(7), "chmod 600 /home/station/.claude/.credentials.json /home/station/.claude.json");
        // No shell anywhere.
        assert!(steps.iter().all(|s| s[0] != "sh" && s[0] != "bash"));
    }

    #[test]
    fn the_stop_command_is_a_direct_pkill_with_a_regex_for_claude_and_the_marker() {
        assert_eq!(stop_command("treadle-run:CLM-12:0123456789abcdef:end"), ["pkill", "-TERM", "-f", "claude -p .*treadle-run:CLM-12:0123456789abcdef:end"]);
    }

    #[test]
    fn a_successful_run_removes_the_sandbox_once() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let run = run(&fake, &store, &[]);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert_eq!(run.result.unwrap()["verdict"], "feasible");
        assert_eq!(run.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(run.denials.is_empty());
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
        // create first, remove last.
        let calls = fake.calls();
        assert!(matches!(calls.first(), Some(Call::Create(spec)) if spec.name == run.sandbox && spec.source_repo.to_str() == Some("/srv/repo")));
        assert_eq!(calls.last(), Some(&Call::Remove(run.sandbox.clone())));
        // The setup ran as root, in order, then Claude as the restricted uid in the clone, with HOME set.
        assert_eq!(execs_of(&fake, ExecUser::Root), setup_commands(2001, "/srv/repo"));
        let claude = calls.iter().find_map(|c| match c {
            Call::Exec { user: ExecUser::Uid(2001), env, workdir, argv, name } => Some((env.clone(), workdir.clone(), argv.clone(), name.clone())),
            _ => None,
        });
        let (env, workdir, argv, name) = claude.unwrap();
        assert_eq!(env, vec![("HOME".to_string(), "/home/station".to_string())]);
        assert_eq!(workdir.as_deref(), Some("/srv/repo"));
        assert_eq!(name, run.sandbox);
        assert_eq!(
            &argv[..13],
            ["timeout", "960", "env", "-u", "ANTHROPIC_API_KEY", "-u", "GH_TOKEN", "-u", "GITHUB_TOKEN", "-u", "MCP_SENTINEL_TOKEN_NAME", "claude", "-p"]
        );
        assert!(argv[13].contains(PROMPT_TEXT) && argv[13].contains("Judge the issue.") && !argv[13].contains("name: triage"));
    }

    #[test]
    fn a_timeout_signals_claude_inside_then_removes_the_sandbox() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(Err(SandboxError::TimedOut));
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("timed out"));
        let calls = fake.calls();
        let n = calls.len();
        let Call::Exec { user, argv, name, .. } = &calls[n - 2] else { panic!("{calls:?}") };
        assert_eq!((*user, name), (ExecUser::Root, &run.sandbox));
        assert_eq!(&argv[..3], ["pkill", "-TERM", "-f"]);
        assert!(argv[3].starts_with("claude -p .*treadle-run:CLM-12:") && argv[3].ends_with(":end"));
        // The marker in the pattern is the one in Claude's prompt.
        let prompt = execs_of(&fake, ExecUser::Uid(2001)).remove(0)[13].clone();
        assert!(prompt.contains(argv[3].strip_prefix("claude -p .*").unwrap()));
        assert_eq!(calls[n - 1], Call::Remove(run.sandbox.clone()));
        // Nothing else waited on the sandbox after the timeout.
        assert_eq!(execs_of(&fake, ExecUser::Uid(2001)).len(), 1);
    }

    #[test]
    fn an_exec_failure_still_removes_the_sandbox() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(Err(SandboxError::Failed("sbx cannot be run: gone".into())));
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("sbx cannot be run"));
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
    }

    #[test]
    fn exit_125_is_the_sandbox_gone_only_when_the_listing_agrees() {
        let (_dir, store) = new_store();
        // Not listed: it is gone.
        let gone = Fake::answering(Err(SandboxError::NotFound));
        let run1 = run(&gone, &store, &[]);
        assert!(reason(&run1).contains("gone"), "{}", reason(&run1));
        assert!(gone.calls().contains(&Call::List(run1.sandbox.clone())));
        assert_eq!(gone.removed(), vec![run1.sandbox.clone()]);

        // Listed: the sandbox exists, so 125 was the command's own answer; no stop signal is sent.
        let (_dir2, store2) = new_store();
        let mut here = Fake::answering(Err(SandboxError::NotFound));
        here.lists_what_is_asked = true;
        let run2 = run(&here, &store2, &[]);
        let text = reason(&run2);
        assert!(text.contains("125") && !text.contains("gone"), "{text}");
        assert!(execs_of(&here, ExecUser::Root).iter().all(|a| a[0] != "pkill"));
        assert_eq!(here.removed(), vec![run2.sandbox.clone()]);
    }

    #[test]
    fn a_panic_in_parsing_still_removes_the_sandbox() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let issue = key();
        let panics = |_: &str| -> Result<StreamResult, String> { panic!("the parser blew up on: MODEL-TEXT") };
        let run = run_with(&fake, &store, &cfg(), &job(&issue, NONE), &|| 7, &panics);
        let text = reason(&run);
        assert!(text.contains("internal error") && !text.contains("MODEL-TEXT"), "{text}");
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
        assert_eq!(store.attempts().len(), 1);
    }

    #[test]
    fn a_setup_failure_removes_the_sandbox_and_never_runs_claude() {
        let (_dir, store) = new_store();
        let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        fake.setup_fails_at = Some((2, 1));
        let run = run(&fake, &store, &[]);
        let text = reason(&run);
        assert!(text.contains("setup") && text.contains("step 2") && text.contains("cp"), "{text}");
        assert!(!text.contains("boom"));
        assert!(execs_of(&fake, ExecUser::Uid(2001)).is_empty());
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
    }

    #[test]
    fn a_removal_error_is_recorded_and_never_turns_a_failure_into_success() {
        let (_dir, store) = new_store();
        let mut fake = Fake::answering(Err(SandboxError::Failed("sbx cannot be run: gone".into())));
        fake.remove = Err(SandboxError::Failed("rm hung".into()));
        let failed = run(&fake, &store, &[]);
        assert!(matches!(failed.outcome, Outcome::Failed { .. }));

        let mut fine = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        fine.remove = Err(SandboxError::Failed("rm hung".into()));
        let succeeded = run(&fine, &store, &[]);
        assert_eq!(succeeded.outcome, Outcome::Succeeded);

        let attempts = store.attempts();
        assert!(attempts[0].detail.contains("sandbox removal failed") && !attempts[0].detail.contains("rm hung"), "{}", attempts[0].detail);
        assert_eq!(attempts[0].outcome, "failed");
        assert_eq!(attempts[1].detail, "sandbox removal failed");
    }

    #[test]
    fn a_denied_tool_makes_the_run_failed_even_with_a_valid_result() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, r#"[{"tool_name":"Write"}]"#, false, "ok")));
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("Write"));
        assert_eq!(run.denials, vec!["Write".to_string()]);
        assert!(run.result.is_none());
        assert_eq!(store.attempts()[0].outcome, "failed");
    }

    #[test]
    fn a_missing_or_invalid_result_is_failed() {
        let (_dir, store) = new_store();
        let missing = run(&Fake::answering(done(stream("null", "[]", false, "just words"))), &store, &[]);
        assert!(reason(&missing).contains("no structured result"), "{}", reason(&missing));
        let invalid = run(&Fake::answering(done(stream(r#"{"verdict":"maybe"}"#, "[]", false, "ok"))), &store, &[]);
        assert!(reason(&invalid).contains("invalid result"), "{}", reason(&invalid));
        assert!(invalid.result.is_none());
    }

    #[test]
    fn the_intake_reads_a_bad_model_answer_from_the_reasons_this_runner_gives() {
        use crate::intake_pass::is_bad_answer;
        let (_dir, store) = new_store();
        let missing = run(&Fake::answering(done(stream("null", "[]", false, "just words"))), &store, &[]);
        let invalid = run(&Fake::answering(done(stream(r#"{"verdict":"maybe"}"#, "[]", false, "ok"))), &store, &[]);
        assert!(is_bad_answer(&reason(&missing)), "{}", reason(&missing));
        assert!(is_bad_answer(&reason(&invalid)), "{}", reason(&invalid));
        let nonzero = Ok(ExecOutput { status: 3, stdout: stream(VALID, "[]", false, "ok"), stderr: String::new() });
        assert!(!is_bad_answer(&reason(&run(&Fake::answering(nonzero), &store, &[]))));
        let denied = run(&Fake::answering(done(stream(VALID, r#"[{"tool_name":"Write"}]"#, false, "ok"))), &store, &[]);
        assert!(!is_bad_answer(&reason(&denied)), "{}", reason(&denied));
    }

    fn planner_job<'a>(issue: &'a IssueKey) -> StationJob<'a> {
        StationJob { station: Station::Planner, schema: None, ..job(issue, NONE) }
    }

    fn planner_run(fake: &Fake, store: &Store) -> StationRun {
        let issue = key();
        run_station(fake, store, &cfg(), &planner_job(&issue), &|| 1)
    }

    #[test]
    fn a_planner_run_returns_its_text_as_the_result() {
        let (_dir, store) = new_store();
        let run = planner_run(&Fake::answering(done(stream("null", "[]", false, "the plan"))), &store);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert_eq!(run.result, Some(serde_json::json!("the plan")));
    }

    #[test]
    fn a_planner_run_with_no_text_fails_with_no_text_result() {
        let (_dir, store) = new_store();
        let run = planner_run(&Fake::answering(done(stream("null", "[]", false, "  "))), &store);
        assert_eq!(reason(&run), "no text result");
        assert!(run.result.is_none());
    }

    #[test]
    fn a_denied_tool_still_fails_a_planner_run() {
        let (_dir, store) = new_store();
        let run = planner_run(&Fake::answering(done(stream("null", r#"[{"tool_name":"Write"}]"#, false, "the plan"))), &store);
        assert!(reason(&run).contains("Write"));
        assert!(run.result.is_none());
    }

    #[test]
    fn a_login_error_and_a_nonzero_exit_keep_their_outcomes() {
        let (_dir, store) = new_store();
        let signed_out = "{\"type\":\"result\",\"is_error\":true,\"api_error\":\"no_credential\",\"result\":\"x\"}\n".to_string();
        assert_eq!(run(&Fake::answering(done(signed_out)), &store, &[]).outcome, Outcome::LoginError);
        let nonzero = Ok(ExecOutput { status: 3, stdout: stream(VALID, "[]", false, "ok"), stderr: String::new() });
        assert!(reason(&run(&Fake::answering(nonzero), &store, &[])).contains("code 3"));
    }

    #[test]
    fn a_station_without_a_validator_fails_before_any_sandbox_is_made() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let issue = key();
        let planner = StationJob { station: Station::Reviewer, ..job(&issue, NONE) };
        let run = run_station(&fake, &store, &cfg(), &planner, &|| 1);
        assert!(reason(&run).contains("no validator"));
        assert!(fake.calls().is_empty());
        assert_eq!(run.sandbox, "");
        assert_eq!(store.attempts().len(), 1);
    }

    #[test]
    fn an_identifier_that_cannot_be_a_sandbox_name_fails_before_any_sandbox_is_made() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let issue = IssueKey { repo: "o/r".into(), identifier: "CLM-1;rm -rf".into() };
        let run = run_station(&fake, &store, &cfg(), &job(&issue, NONE), &|| 1);
        assert!(matches!(run.outcome, Outcome::Failed { .. }));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn two_runs_get_distinct_sandbox_names() {
        let (_dir, store) = new_store();
        let a = run(&Fake::answering(done(stream(VALID, "[]", false, "ok"))), &store, &[]);
        let b = run(&Fake::answering(done(stream(VALID, "[]", false, "ok"))), &store, &[]);
        assert_ne!(a.sandbox, b.sandbox);
        for name in [&a.sandbox, &b.sandbox] {
            assert!(name.starts_with("treadle-triage-105-"), "{name}");
            assert!(name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'), "{name}");
        }
    }

    #[test]
    fn a_sweep_removes_old_and_unparseable_treadle_sandboxes_and_leaves_young_and_others() {
        let mut fake = Fake::answering(done(String::new()));
        // now = 10_000, max age 1_200: a sandbox started before 8_800 is old.
        fake.listing = vec![
            "p0-claude".into(),
            "treadle-triage-1000-aaaaaaaa".into(),
            "treadle-triage-9500-bbbbbbbb".into(),
            "treadle-foo".into(),
            "treadle-triage-8800-cccccccc".into(),
            "treadle-triage-8799-dddddddd".into(),
            "p0-codex".into(),
        ];
        let sweep = remove_stale(&fake, 10_000, 1_200);
        assert_eq!(sweep.removed, ["treadle-triage-1000-aaaaaaaa", "treadle-foo", "treadle-triage-8799-dddddddd"]);
        assert_eq!(sweep.skipped, ["treadle-triage-9500-bbbbbbbb", "treadle-triage-8800-cccccccc"]);
        assert_eq!(fake.removed(), sweep.removed);
        assert_eq!(fake.calls()[0], Call::List("treadle-".into()));
    }

    #[test]
    fn the_sweep_age_covers_the_longest_possible_run() {
        let c = cfg();
        let steps = setup_commands(c.restricted_uid, "/srv/repo").len() as u64;
        let longest = c.timeout_seconds + CREATE_TIMEOUT.as_secs() + steps * STEP_TIMEOUT.as_secs() + STOP_TIMEOUT.as_secs() + 2 * QUICK_TIMEOUT.as_secs();
        let age = sweep_age_secs(&c);
        assert!(age >= longest as i64 + 300, "{age} < {longest} + 300");
        assert_eq!(age, 900 + 600 + 8 * 60 + 30 + 120 + 300);
        // A sandbox that has been running that long, less a second, is left alone by the sweep.
        let mut fake = Fake::answering(done(String::new()));
        fake.listing = vec![format!("treadle-triage-{}-aaaaaaaa", 100_000 - (age - 1)), format!("treadle-triage-{}-bbbbbbbb", 100_000 - (age + 1))];
        let sweep = remove_stale(&fake, 100_000, age);
        assert_eq!((sweep.skipped.len(), sweep.removed.len()), (1, 1));
        // Huge timeouts saturate instead of overflowing.
        let huge = RunnerConfig { timeout_seconds: u64::MAX, ..cfg() };
        assert_eq!(sweep_age_secs(&huge), i64::MAX);
    }

    #[test]
    fn a_name_carries_its_start_time_and_parses_back() {
        assert_eq!(started_at_of("treadle-triage-105-0123abcd"), Some(105));
        assert_eq!(started_at_of("treadle-foo"), None);
        assert_eq!(started_at_of("treadle-triage-soon-0123abcd"), None);
        assert_eq!(started_at_of("p0-claude"), None);
    }

    #[test]
    fn two_runs_in_the_same_second_get_distinct_names() {
        let (_dir, store) = new_store();
        let issue = key();
        let one = |fake: &Fake| run_station(fake, &store, &cfg(), &job(&issue, NONE), &|| 500);
        let a = one(&Fake::answering(done(stream(VALID, "[]", false, "ok"))));
        let b = one(&Fake::answering(done(stream(VALID, "[]", false, "ok"))));
        assert_ne!(a.sandbox, b.sandbox);
        assert!(a.sandbox.starts_with("treadle-triage-500-") && b.sandbox.starts_with("treadle-triage-500-"));
        // The fragment is its own draw: the marker nonce is not in the name.
        let prompt_marker = |fake: &Fake| execs_of(fake, ExecUser::Uid(2001))[0][13].rsplit_once("treadle-run:").unwrap().1.to_string();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let c = one(&fake);
        let nonce = prompt_marker(&fake).split(':').nth(1).unwrap().to_string();
        assert!(!c.sandbox.contains(&nonce[..8]));
    }

    #[test]
    fn claude_runs_behind_timeout_and_env_unsetting_the_host_credential_variables_and_pkill_still_matches_it() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        run(&fake, &store, NONE);
        let argv = execs_of(&fake, ExecUser::Uid(2001)).remove(0);
        assert_eq!(
            &argv[..12],
            ["timeout", "960", "env", "-u", "ANTHROPIC_API_KEY", "-u", "GH_TOKEN", "-u", "GITHUB_TOKEN", "-u", "MCP_SENTINEL_TOKEN_NAME", "claude"]
        );
        // `env` execs claude, so the process's command line is `claude -p <prompt> ... ` (the kernel joins argv with
        // spaces). The pattern `claude -p .*<marker>` is a regex: literal text, any characters, literal text.
        let cmdline = argv[11..].join(" ");
        let marker = cmdline.split("treadle-run:").nth(1).and_then(|m| m.split_whitespace().next()).map(|m| format!("treadle-run:{m}")).unwrap();
        let stop = stop_command(&marker);
        let (head, tail) = stop[3].split_once(".*").unwrap();
        let start = cmdline.find(head).expect("the cmdline starts with the pattern's head");
        assert!(cmdline[start + head.len()..].contains(tail), "the marker follows the head");
        // The wrapper's own line, which `env` replaces, would also match: no extra process matches differently.
        assert!(!argv[..11].join(" ").contains(head));
        // Whole-line match as procps sees it: the line starts `timeout 960 env ...` and holds the pattern well inside 4096 bytes.
        assert!(argv.join(" ").find(head).unwrap() < 200 && argv.join(" ").find(tail).unwrap() < 4096);
    }

    #[test]
    fn an_interrupt_during_claude_signals_it_inside_then_removes_the_sandbox_and_records_interrupted() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(Err(SandboxError::Interrupted));
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("interrupted"), "{}", reason(&run));
        let calls = fake.calls();
        let n = calls.len();
        let Call::Exec { user, argv, .. } = &calls[n - 2] else { panic!("{calls:?}") };
        assert_eq!((*user, &argv[..3]), (ExecUser::Root, &["pkill".to_string(), "-TERM".to_string(), "-f".to_string()][..]));
        assert_eq!(calls[n - 1], Call::Remove(run.sandbox.clone()));
        // The stop signal went through the shielded path, so an interrupt could not have cut it short.
        assert_eq!(*fake.shielded.borrow(), ["pkill"]);
        assert_eq!(store.attempts()[0].detail, "interrupted; stop signal sent to claude");
        assert_eq!(store.attempts()[0].outcome, "failed");
    }

    #[test]
    fn an_interrupt_during_create_still_removes_the_sandbox_and_records_interrupted() {
        let (_dir, store) = new_store();
        let mut fake = Fake::answering(done(String::new()));
        fake.create = Err(SandboxError::Interrupted);
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("interrupted"), "{}", reason(&run));
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
        assert!(execs_of(&fake, ExecUser::Uid(2001)).is_empty());
        assert!(execs_of(&fake, ExecUser::Root).is_empty());
        assert_eq!(store.attempts()[0].detail, "interrupted");
    }

    #[test]
    fn the_backstop_timeout_is_the_run_timeout_plus_a_minute() {
        let command = build(Station::Triage, "p", Some("{}"), &cfg(), "r1", "0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(&claude_argv(&command, 900)[..3], ["timeout", "960", "env"]);
        assert_eq!(&claude_argv(&command, 1)[..2], ["timeout", "61"]);
        assert_eq!(&claude_argv(&command, u64::MAX)[..2], ["timeout", &u64::MAX.to_string()]);
    }

    #[test]
    fn pkill_statuses_are_told_apart() {
        for (status, note) in [(0, "stop signal sent to claude"), (1, "stop signal matched nothing"), (2, "pkill failed with status 2")] {
            let (_dir, store) = new_store();
            let mut fake = Fake::answering(Err(SandboxError::TimedOut));
            fake.pkill_status = status;
            run(&fake, &store, NONE);
            let detail = store.attempts()[0].detail.clone();
            assert_eq!(detail, format!("timed out; {note}"));
        }
    }

    #[test]
    fn model_text_never_reaches_the_attempt_row_on_an_error_a_missing_result_or_an_invalid_one() {
        let (_dir, store) = new_store();
        let text = "MODEL-TEXT-XYZ";
        let errored = run(&Fake::answering(done(stream("null", "[]", true, text))), &store, NONE);
        assert!(reason(&errored).contains(text), "the caller's reason keeps the redacted text");
        run(&Fake::answering(done(stream("null", "[]", false, text))), &store, NONE);
        run(&Fake::answering(done(stream(&format!(r#"{{"verdict":"{text}"}}"#), "[]", false, text))), &store, NONE);
        run(&Fake::answering(done(format!("{text}\nnot json at all"))), &store, NONE);
        let details: Vec<String> = store.attempts().iter().map(|a| a.detail.clone()).collect();
        assert_eq!(details, ["claude reported an error", "no structured result", "invalid result: verdict", "claude gave no result event"]);
        for a in store.attempts() {
            for column in [&a.repo, &a.issue, &a.station, &a.provider, &a.sandbox, &a.outcome, &a.detail] {
                assert!(!column.contains(text), "{column}");
            }
        }
    }

    #[test]
    fn a_denied_tool_name_in_the_row_is_cleaned() {
        let (_dir, store) = new_store();
        run(&Fake::answering(done(stream(VALID, r#"[{"tool_name":"Bash MODEL TEXT;"}]"#, false, "ok"))), &store, NONE);
        assert_eq!(store.attempts()[0].detail, "denied tool: BashMODELTEXT");
    }

    #[test]
    fn the_drop_net_removes_an_armed_guard_once_and_leaves_a_disarmed_one_alone() {
        let fake = Fake::answering(done(String::new()));
        drop(Guard { sandbox: &fake, name: "treadle-x-1-aa".into(), armed: true });
        assert_eq!(fake.removed(), vec!["treadle-x-1-aa".to_string()]);

        let other = Fake::answering(done(String::new()));
        let mut guard = Guard { sandbox: &other, name: "treadle-y-1-bb".into(), armed: true };
        assert!(guard.remove().is_none());
        drop(guard);
        assert_eq!(other.removed(), vec!["treadle-y-1-bb".to_string()]);
    }

    #[test]
    fn the_attempt_row_has_provider_model_station_and_no_prompt_text() {
        let (_dir, store) = new_store();
        let secrets = [SECRET.to_string()];
        // A success, a failure whose text quotes the secret and the prompt, and a denial.
        run(&Fake::answering(done(stream(VALID, "[]", false, &format!("{PROMPT_TEXT} {SECRET}")))), &store, &secrets);
        run(&Fake::answering(done(stream("null", "[]", true, &format!("failed: {SECRET} {SECRET}")))), &store, &secrets);
        run(&Fake::answering(done(stream(VALID, r#"[{"tool_name":"Bash"}]"#, false, "ok"))), &store, &secrets);
        run(&Fake::answering(Err(SandboxError::Failed(format!("odd {SECRET}")))), &store, &secrets);

        let attempts = store.attempts();
        assert_eq!(attempts.len(), 4);
        let first = &attempts[0];
        assert_eq!(
            (first.repo.as_str(), first.issue.as_str(), first.station.as_str(), first.provider.as_str(), first.outcome.as_str()),
            ("o/r", "CLM-12", "triage", "claude", "succeeded")
        );
        assert_eq!(first.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(first.sandbox.starts_with("treadle-triage-105-"));
        assert_eq!((first.started_at, first.ended_at), (105, 110));
        for a in &attempts {
            for column in [&a.repo, &a.issue, &a.station, &a.provider, &a.sandbox, &a.outcome, &a.detail] {
                assert!(!column.contains(PROMPT_TEXT) && !column.contains(SECRET) && !column.contains("Judge the issue"), "{column}");
            }
            assert!(a.model.as_deref().is_none_or(|m| !m.contains(SECRET)));
            assert!(a.detail.chars().count() <= 400);
        }
        assert_eq!(attempts[1].outcome, "failed");
    }
}
