//! Runs one station in a disposable sandbox: create it, set up a restricted user, run Claude as that user, read the
//! answer, and remove the sandbox on every path. One `station_attempts` row is written when the run ends.
//!
//! The restricted-user recipe is the one phase 0 proved (`probes/restricted-claude.sh`, task 1): the sandbox is a
//! clone of `runner.source_repo` at the same absolute path, and Claude runs as a numeric uid that has no sudo and no
//! docker access. No model credential is in the sandbox: Claude is given the proxy as its base URL and a placeholder
//! for the key (`claude_cmd::station_env`), and the proxy adds the real one.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::feature::answers as feature;
use crate::gates::sandbox::{FETCH_TIMEOUT, NETWORK_SLACK, PROVISION_TIMEOUT};
use crate::gates::warm_image::WARM_BUILD_TIME;
use crate::ideate::proposals as ideate;
use crate::implement::accept_verdict::{OWNER_SCHEMA, parse_owner_verdict};
use crate::implement::answers;
use crate::implement::code_answers;
use crate::intake::triage;
use kiln_core::claude::{StreamResult, classify_redacting, parse_stream};
use kiln_core::facts::IssueKey;
use kiln_core::provider::{Outcome, Station};
use kiln_core::redact::redact;
use serde_json::Value;

use crate::config::RunnerConfig;
use crate::config::station_key;
use crate::git::host::{COMMIT_EMAIL, COMMIT_NAME};
use crate::sandbox::claude_cmd::{StationCommand, UNSET_ENV, allowed_tools, build, new_nonce, station_prompt, writes};
use crate::sandbox::infra::KEY_REFUSED;
use crate::sandbox::recorder::Recorder;
use crate::sandbox::runner_provision::{Provisioning, Role, provision_model_sandbox};
use crate::sandbox::runner_scan::{KeyForms, Refusal, ScanResult, refused_run, scan_run};
use crate::sandbox::{CREATE_TIMEOUT, Caller, ExecUser, QUICK_TIMEOUT, Sandbox, SandboxError, SandboxSpec, TRANSFER_TIMEOUT};
use crate::store::feed::RunKey;
use crate::store::{StationAttempt, Store};

/// What a stale sweep removes: every sandbox this program made. Others (`p0-claude`) are left alone.
pub(crate) const SANDBOX_PREFIX: &str = "kiln-";
const PROVIDER: &str = "claude";
/// The restricted user's home inside the sandbox.
pub(crate) const HOME: &str = "/home/station";
/// The restricted user's runtime folder (`XDG_RUNTIME_DIR`), in its home, where it can write: `just` writes every scripted recipe
/// there before it runs it.
pub(crate) const RUNTIME_DIR: &str = "/home/station/.run";
/// Each setup command is quick; this stops one from hanging the run.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Claude runs under coreutils `timeout` for the run's timeout plus this, so a `claude` that outlives a lost `docker exec`
/// ends itself.
const CLAUDE_BACKSTOP_SLACK_SECS: u64 = 60;
/// How much of a reason, an error or a note is kept in the attempt row.
const DETAIL_MAX_CHARS: usize = 200;
/// Where a writing station's commits are bundled inside its sandbox, and read from. A full file path.
pub(crate) const BUNDLE_PATH: &str = "/tmp/out.bundle";

/// What one station run came to. `result` is set only for a `Succeeded` run, and has passed the station's validator.
#[derive(Debug, Clone, PartialEq)]
pub struct StationRun {
    pub outcome: Outcome,
    pub result: Option<Value>,
    pub model: Option<String>,
    /// The tools Claude was denied. A denied call never ran; the run is judged by its result all the same.
    pub denials: Vec<String>,
    /// Claude ran and the run came to nothing: it timed out, or its work was refused or could not be read. False for what every issue
    /// would meet (no sandbox, Claude's own error) and for Kiln's interrupt.
    pub wasted: bool,
    /// The sandbox the run used (empty when it failed before one was made).
    pub sandbox: String,
    /// The `station_attempts` row of the run (`None` when the row could not be written).
    pub attempt_id: Option<i64>,
    /// The commits a writing station made after `export_from`, as a git bundle, when it answered with a valid result that
    /// is not a question and made any. Unchecked bytes from the sandbox: the import (a later task) judges them.
    pub bundle: Option<Vec<u8>>,
    /// The product owner's reply as the validator read it (the reply text when it is the JSON object the structured result is, else
    /// the structured result written out): the text a verdict file is made of. `None` for every other station.
    pub reply: Option<String>,
    /// The product owner's pictures: each plain `.png` file of its scratch folder, read out after the credential scan. Data only.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Which form of a station a job asks for. The test-writer's red mode (a failing test on a stub, answered with
/// `parse_red`) is the only one that differs; every other station has `Default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StationMode {
    #[default]
    Default,
    Red,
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
    /// The form of the station (see [`StationMode`]); picks the validator and, for the code flow, the schema.
    pub mode: StationMode,
    /// Whether the model's sandbox is provisioned like a gate or app sandbox (registries, fetch, a database, then the provider
    /// alone) and with which role; `None` for every station that does not run the project's code.
    pub provision: Option<Role>,
    /// What provisioning needs (the settings, the main checkout, the port); required with `provision`.
    pub provisioning: Option<Provisioning<'a>>,
    /// Values the run knows it handed to Claude; each is redacted from a failure reason.
    pub secrets: &'a [String],
    /// The issue's worktree on the host. The sandbox gets its own clone of it at the same path: `Sandbox::create` makes one of
    /// a plain repository, and a linked worktree is mounted read-only and cloned inside the sandbox (`clone_worktree`). The host
    /// directory is never mutated. A station that writes needs one and never falls back to `cfg.source_repo`; the others
    /// default to `cfg.source_repo`.
    pub workspace: Option<&'a Path>,
    /// The base commit (a full lowercase sha): after a writing station answers, its commits `<base>..HEAD` are bundled and
    /// returned in [`StationRun::bundle`].
    pub export_from: Option<String>,
    /// The most the bundle may be, in bytes (`[implement] max_import_bytes`); read only with `export_from`.
    pub max_bundle_bytes: u64,
    /// Files put in the sandbox before the run, as (destination, bytes). Each destination is a full file path.
    pub files: &'a [(String, Vec<u8>)],
}

/// The job of the test-writer, owned: its text is built here from only what that station may see. `job()` borrows it.
pub struct TestWriterJob {
    issue: IssueKey,
    block: String,
    agent_file_text: String,
    workspace: PathBuf,
    base: String,
    max_bundle_bytes: u64,
    secrets: Vec<String>,
}

impl TestWriterJob {
    pub fn job(&self) -> StationJob<'_> {
        StationJob {
            station: Station::TestWriter,
            issue: &self.issue,
            issue_block: &self.block,
            agent_file_text: &self.agent_file_text,
            schema: Some(answers::TEST_WRITER_SCHEMA),
            mode: StationMode::Default,
            provision: None,
            provisioning: None,
            secrets: &self.secrets,
            workspace: Some(&self.workspace),
            export_from: Some(self.base.clone()),
            max_bundle_bytes: self.max_bundle_bytes,
            files: &[],
        }
    }
}

/// The plan without its `## Faults` section (up to the next `## ` heading), outside code fences. `Err` when a Faults heading
/// is left after the cut (one inside a fence, or `### Faults`): what cannot be cut cleanly is not guessed at.
pub(crate) fn plan_without_faults(plan: &str) -> Result<String, String> {
    let (mut kept, mut in_fence, mut skipping) = (String::new(), false, false);
    for line in plan.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && let Some(heading) = line.strip_prefix("## ") {
            skipping = heading.trim().eq_ignore_ascii_case("faults");
        }
        if !skipping {
            kept.push_str(line);
        }
    }
    if kept.to_lowercase().contains("## faults") {
        return Err("the plan still has a Faults heading after its section was cut; the test-writer is not given it".to_string());
    }
    Ok(kept)
}

/// The test-writer's job. Its parameters are all it is ever given: the plan (its `## Faults` section is cut here), the brief
/// report and the findings. No parameter carries the faults or the full tests report, so neither can reach the job's text, its
/// command line, a sandbox file or a path. The workspace holds the issue's code, never the faults.
#[allow(clippy::too_many_arguments)]
pub fn test_writer_job(
    issue: &IssueKey,
    plan_text: &str,
    brief_report: &str,
    findings: &str,
    agent_file_text: &str,
    workspace: &Path,
    base: &str,
    max_bundle_bytes: u64,
    secrets: &[String],
) -> Result<TestWriterJob, String> {
    let plan = plan_without_faults(plan_text)?;
    let block = format!("Plan (without its faults):\n{plan}\n\nBrief report:\n{brief_report}\n\nFindings:\n{findings}\n");
    Ok(TestWriterJob {
        issue: issue.clone(),
        block,
        agent_file_text: agent_file_text.to_string(),
        workspace: workspace.to_path_buf(),
        base: base.to_string(),
        max_bundle_bytes,
        secrets: secrets.to_vec(),
    })
}

/// The ordered root commands that make the restricted user, as argument vectors. `uid` is what every command of the user is run as
/// (`ExecUser::Uid`); `clone` is the sandbox's clone path. `~/.claude` starts empty: no sign-in is copied, since the proxy
/// holds the credential.
pub fn setup_commands(uid: u32, clone: &str) -> Vec<Vec<String>> {
    let owner = format!("{uid}:{uid}");
    let claude_dir = format!("{HOME}/.claude");
    let gitconfig = format!("{HOME}/.gitconfig");
    let uid_text = uid.to_string();
    let steps: Vec<Vec<&str>> = vec![
        vec!["useradd", "-u", &uid_text, "-m", "-d", HOME, "-s", "/bin/sh", "station"],
        vec!["mkdir", "-p", &claude_dir],
        vec!["git", "config", "--file", &gitconfig, "safe.directory", clone],
        // The identity of a station's commits, Kiln's own (`git::host`): a writing station may not set one itself.
        vec!["git", "config", "--file", &gitconfig, "user.name", COMMIT_NAME],
        vec!["git", "config", "--file", &gitconfig, "user.email", COMMIT_EMAIL],
        vec!["chown", "-R", &owner, HOME],
        vec!["chmod", "700", HOME, &claude_dir],
    ];
    steps.into_iter().map(|step| step.into_iter().map(String::from).collect()).collect()
}

/// `setup_commands` for a provisioned station, whose warm image holds the user and its home: no `useradd`, and only what
/// is made here changes owner (the home holds the Bazel caches, which a recursive change would copy whole).
pub(crate) fn warm_setup_commands(uid: u32, clone: &str) -> Vec<Vec<String>> {
    let owner = format!("{uid}:{uid}");
    let mut steps = setup_commands(uid, clone);
    steps.retain(|step| step[0] != "useradd" && step[0] != "chown");
    let chown = ["chown", "-R", "-h", &owner, &format!("{HOME}/.claude"), &format!("{HOME}/.gitconfig")].map(String::from).to_vec();
    steps.insert(steps.len() - 1, chown);
    steps
}

/// The root commands that make a station's clone of a linked worktree, which is mounted read-only: the clone at the worktree's
/// own path (`clone_worktree`), owned by the station's user, who commits in it when the station writes. `sweep_age_secs`
/// counts them.
fn worktree_steps(uid: u32, clone: &str) -> Vec<Vec<String>> {
    let owner = format!("{uid}:{uid}");
    let mut steps = crate::sandbox::clone_worktree(clone);
    steps.push(["chown", "-R", "-h", owner.as_str(), clone].map(String::from).to_vec());
    steps
}

/// The command that stops this run's `claude` inside the sandbox: an argument vector, never `sh -c` (a shell
/// wrapper's own command line would match its own pattern). The marker holds only `[A-Za-z0-9:-]`.
pub fn stop_command(marker: &str) -> Vec<String> {
    ["pkill", "-TERM", "-f"].iter().map(|s| s.to_string()).chain([format!("claude -p .*{marker}")]).collect()
}

fn station_name(station: Station) -> String {
    format!("{station:?}").to_lowercase()
}

/// `kiln-<station>-<startEpochSecs>-<fragment>`, all `[a-z0-9-]`. The start time lets a later sweep tell an old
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

/// The start time inside a name made by `sandbox_name`; `None` for any other `kiln-` name.
fn started_at_of(name: &str) -> Option<i64> {
    let mut parts = name.strip_prefix(SANDBOX_PREFIX)?.splitn(3, '-');
    let (_station, epoch, fragment) = (parts.next()?, parts.next()?, parts.next()?);
    if fragment.is_empty() || !epoch.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    epoch.parse().ok()
}

/// Checks a result: the structured value, and the result event's raw text when there is any.
type Validator = fn(&Value, Option<&str>) -> Result<(), String>;

/// Checks a model's answer with a `parse_*` entry of the implement answers, which take the RAW text so that a key repeated at
/// the top level is refused (`serde_json::Value` keeps only the last). The text is used when it is a JSON object that means
/// the same as the structured result; one that means something else is refused; with no such text the structured result,
/// written out, is what there is to check.
fn reply<T>(value: &Value, raw: Option<&str>, parse: fn(&str) -> Result<T, String>) -> Result<(), String> {
    let text = match raw.map(str::trim).filter(|t| t.starts_with('{')) {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) if &parsed == value => text.to_string(),
            Ok(_) => {
                return Err("`result` the reply text and the structured result differ".to_string());
            }
            Err(_) => value.to_string(),
        },
        None => value.to_string(),
    };
    parse(&text).map(|_| ())
}

/// The text the validator read: the reply text when it is the JSON object the structured result is, else the structured result
/// written out (what `reply` hands to the `parse_*`). Nothing is added, dropped or reordered.
fn reply_text(value: &Value, raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|t| t.starts_with('{')) {
        Some(text) if serde_json::from_str::<Value>(text).is_ok_and(|parsed| &parsed == value) => text.to_string(),
        _ => value.to_string(),
    }
}

/// The check a station's result must pass. A station without one cannot run: its answer could not be trusted.
fn validator(station: Station, mode: StationMode) -> Option<Validator> {
    match station {
        Station::Triage => Some(|v, _| triage::validate(v).map(|_| ())),
        Station::Planner => Some(|v, _| match v.as_str() {
            Some(text) if !text.trim().is_empty() => Ok(()),
            _ => Err("the text result is blank".to_string()),
        }),
        Station::Writer => Some(|v, raw| reply(v, raw, answers::parse_writer)),
        Station::TestWriter => match mode {
            StationMode::Default => Some(|v, raw| reply(v, raw, answers::parse_test_writer)),
            StationMode::Red => Some(|v, raw| reply(v, raw, code_answers::parse_red)),
        },
        Station::Implement => Some(|v, raw| reply(v, raw, code_answers::parse_implement)),
        Station::ProductOwner => Some(|v, raw| reply(v, raw, parse_owner_verdict)),
        Station::Reviewer => Some(|v, raw| reply(v, raw, answers::parse_reviewer)),
        Station::EvidenceCheck => Some(|v, raw| reply(v, raw, answers::parse_evidence_check)),
        Station::Merge => Some(|v, raw| reply(v, raw, answers::parse_merge_station)),
        Station::Ideate => Some(|v, raw| reply(v, raw, ideate::parse_proposals)),
        Station::Walkthrough => Some(|v, raw| reply(v, raw, answers::parse_walkthrough)),
        Station::Feature => Some(|v, raw| reply(v, raw, feature::parse_feature)),
        Station::FeatureReview => Some(|v, raw| reply(v, raw, feature::parse_review)),
        Station::Breakdown => Some(|v, raw| reply(v, raw, feature::parse_breakdown)),
        Station::Explore => Some(|v, raw| reply(v, raw, crate::explore::answers::validate_explore)),
        Station::Dedupe => Some(|v, raw| reply(v, raw, crate::explore::dedupe::validate_dedupe)),
        Station::Capture => None,
    }
}

/// The schema the code flow's stations are asked to answer with, by station and mode (`None` for the others, whose caller
/// names it). A job whose schema is not this one is refused: the answer would be checked against the wrong form.
fn code_schema(station: Station, mode: StationMode) -> Option<&'static str> {
    // No wildcard: a new station or mode must be placed here, or it does not compile.
    match (station, mode) {
        (Station::Implement, StationMode::Default | StationMode::Red) => Some(code_answers::IMPLEMENT_SCHEMA),
        (Station::ProductOwner, StationMode::Default | StationMode::Red) => Some(OWNER_SCHEMA),
        (Station::TestWriter, StationMode::Red) => Some(code_answers::RED_TEST_WRITER_SCHEMA),
        (Station::Explore, StationMode::Default | StationMode::Red) => Some(crate::explore::answers::EXPLORE_SCHEMA),
        (Station::Dedupe, StationMode::Default | StationMode::Red) => Some(crate::explore::dedupe::DEDUPE_SCHEMA),
        (Station::TestWriter, StationMode::Default) => None,
        (
            Station::Triage
            | Station::Planner
            | Station::Writer
            | Station::Reviewer
            | Station::Capture
            | Station::EvidenceCheck
            | Station::Merge
            | Station::Ideate
            | Station::Walkthrough
            | Station::Feature
            | Station::FeatureReview
            | Station::Breakdown,
            StationMode::Default | StationMode::Red,
        ) => None,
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

pub(crate) fn clip(text: &str, secrets: &[String]) -> String {
    redact(text, secrets).chars().take(DETAIL_MAX_CHARS).collect()
}

/// Removes the sandbox when dropped, unless `remove` already did. This is the net under a panic that gets past
/// `run_with`'s own handling; `remove` is the normal path and reports its error.
pub(crate) struct Guard<'a> {
    verification: Option<&'a dyn crate::gates::verification::VerificationService>,
    sandbox: &'a dyn Sandbox,
    name: String,
    armed: bool,
}

impl<'a> Guard<'a> {
    /// Armed from the start: build it before `create`, as a create that failed half-way may have left a sandbox.
    pub(crate) fn new(sandbox: &'a dyn Sandbox, name: String) -> Guard<'a> {
        Guard { verification: None, sandbox, name, armed: true }
    }

    pub(crate) fn remove(&mut self) -> Option<String> {
        self.armed = false;
        let result = match self.verification {
            Some(service) => service.release(self.sandbox, &self.name),
            None => self.sandbox.remove(&self.name),
        };
        result.err().map(|e| describe(&e))
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Reached only while unwinding: there is no caller to tell, and the next start-up sweep removes a leftover.
            let _ = self.remove();
        }
    }
}

/// What the sandbox part of a run found, before the row is written.
struct Body {
    outcome: Outcome,
    result: Option<Value>,
    model: Option<String>,
    denials: Vec<String>,
    wasted: bool,
    /// The attempt row's `detail`: a fixed phrase and small facts only, never text a model or the sandbox wrote. The
    /// outcome's reason (redacted, clipped) goes to the caller, not to the database.
    detail: String,
    /// More fixed phrases (the denied tools, a stop signal, a removal error).
    notes: Vec<String>,
    bundle: Option<Vec<u8>>,
    reply: Option<String>,
    files: Vec<(String, Vec<u8>)>,
    /// The credential scan refused what the station's work holds: its recorded actions are deleted.
    withhold: bool,
}

impl Body {
    fn failed(reason: impl Into<String>, detail: impl Into<String>) -> Body {
        Body {
            outcome: Outcome::Failed { reason: reason.into() },
            result: None,
            model: None,
            denials: Vec::new(),
            wasted: false,
            detail: detail.into(),
            notes: Vec::new(),
            bundle: None,
            reply: None,
            files: Vec::new(),
            withhold: false,
        }
    }

    /// This answered run, turned into a failure: no result, bundle, reply or file survives it.
    fn fail(&mut self, reason: impl Into<String>, detail: impl Into<String>) {
        let reason = reason.into();
        self.wasted = reason != INTERRUPTED_REASON;
        self.outcome = Outcome::Failed { reason };
        self.result = None;
        self.bundle = None;
        self.reply = None;
        self.files.clear();
        self.detail = detail.into();
    }
}

/// Runs one station. The sandbox is removed on every path; the outcome is `Succeeded` only when Claude succeeded
/// and its structured result passes the station's validator.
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
    // The station's own model, memory and timeout (`[runner.stations.<name>]`) on top of the shared settings.
    let cfg = &cfg.for_station(job.station);
    let started_at = now();
    // Noted while it runs, for the workbench; the note outlives a run that dies only until the lease has passed: the run's timeout and
    // five minutes' slack for the sandbox's setup and removal, renewed while Claude runs.
    let (repo, issue, station) = (job.issue.repo.as_str(), job.issue.identifier.as_str(), station_name(job.station));
    let lease_secs = i64::try_from(cfg.timeout_seconds).unwrap_or(i64::MAX / 2).saturating_add(300);
    let noted = store.begin_run_briefly(repo, issue, &station, started_at, started_at.saturating_add(lease_secs));
    let mut recorder = Recorder::new(store, RunKey { repo, issue, station: &station, started_at }, job.secrets, lease_secs, now);
    if let Err(e) = noted {
        recorder.report("the run was not noted", &e);
    }
    // Everything that can fail before a sandbox exists is checked first, so a bad request costs no sandbox.
    let (name, body) = match prepare(sandbox, cfg, job, started_at) {
        Err(reason) => (String::new(), Body::failed(reason, "the run could not be prepared")),
        Ok((name, command, check)) => {
            // Armed before `create`: a create that failed half-way may have left a sandbox behind.
            let mut guard = Guard::new(sandbox, name.clone());
            guard.verification = job.provisioning.map(|p| p.warm);
            let mut body = catch_unwind(AssertUnwindSafe(|| execute(sandbox, cfg, job, &name, &command, check, parse, &mut recorder)))
                // The panic's text may quote the model's output, so it is not kept.
                .unwrap_or_else(|_| Body::failed("internal error while running the station", "internal error"));
            // Before the removal, which takes a while: what a refused scan hides goes at once.
            recorder.finish(body.withhold);
            if guard.remove().is_some() {
                body.notes.push("sandbox removal failed".to_string());
            }
            (name, body)
        }
    };
    let run = finish(store, cfg, job, name, body, started_at, now());
    // The usual wait, not the brief one: the run is over, and a note left behind lists it as running.
    if let Err(e) = store.end_run(repo, issue, &station) {
        eprintln!("kiln: the run of {issue} was not cleared: {e}");
    }
    run
}

/// How the reason of a station refused because its work item has spent its token cap begins; `budget_hand_back` knows it by this.
const BUDGET_REFUSED: &str = "REFUSED budget: ";
/// Whether a station's failure reason says its work item has spent its token cap (and not that the cap could not be read).
pub(crate) fn is_budget_refusal(why: &str) -> bool {
    why.starts_with(BUDGET_REFUSED)
}

/// The text of the hand-back of a work item whose station was refused for its token cap: the reason `budget` alone on the first
/// line (`metrics` groups hand-backs by it), then what happened and how a person lifts the cap. `None` for any other failure,
/// the unreadable count included. `what` names the station, as `ask`'s do.
pub(crate) fn budget_hand_back(why: &str, what: &str) -> Option<String> {
    let detail = why.strip_prefix(BUDGET_REFUSED)?;
    Some(format!(
        "budget\n\nThe {what} was not started: {detail}. The cap counts the tokens a work item spends over its whole life. Raise `[budget] max_tokens_per_work_item` in Kiln's configuration to let it go on."
    ))
}

/// How the reason of a station refused because the tokens its work item has spent cannot be read begins. It also begins
/// `REFUSED budget`, but [`budget_hand_back`] does not take it: nothing says the work item is over its cap, and the next pass reads
/// again. The feature loop counts it as a failed step like any other, so an item is handed back after three in a row.
const BUDGET_UNREADABLE: &str = "REFUSED budget unreadable: ";

/// Holds a work item to `[budget] max_tokens_per_work_item`: its station is refused when the work item has spent the cap, or when
/// what it has spent cannot be read. No cap, or no work item (ideation), reads nothing.
fn check_budget(sandbox: &dyn Sandbox, cfg: &RunnerConfig, job: &StationJob) -> Result<(), String> {
    let (Some(cap), Some(work_item)) = (cfg.max_tokens_per_work_item, work_item(job)) else { return Ok(()) };
    match sandbox.work_item_tokens(work_item) {
        Ok(spent) if spent < cap => Ok(()),
        Ok(spent) => Err(format!("{BUDGET_REFUSED}{work_item} has spent {spent} tokens, and its cap is {cap}")),
        Err(why) => Err(format!("{BUDGET_UNREADABLE}the tokens {work_item} has spent cannot be read, so its cap of {cap} cannot be checked: {why}")),
    }
}

/// The sandbox name, the command and the validator for a run, or why it cannot run.
fn prepare(sandbox: &dyn Sandbox, cfg: &RunnerConfig, job: &StationJob, started_at: i64) -> Result<(String, StationCommand, Validator), String> {
    let check = validator(job.station, job.mode).ok_or_else(|| format!("no validator for the {} station", station_name(job.station)))?;
    if let Some(expected) = code_schema(job.station, job.mode)
        && job.schema != Some(expected)
    {
        return Err(format!("the {} station is run with its own schema only", station_name(job.station)));
    }
    // The role goes with the station and its mode: the implementer and the red test-writer run the gate's tools, the product owner
    // the app's; no other station is provisioned, and settings without a role are a mistake.
    let role = match (job.station, job.mode) {
        (Station::Implement, _) | (Station::TestWriter, StationMode::Red) => Some(Role::Gate),
        (Station::ProductOwner | Station::Explore, _) => Some(Role::App),
        _ => None,
    };
    if job.provision != role || (role.is_none() && job.provisioning.is_some()) {
        return Err(format!(
            "REFUSED provisioning: the {} station is {}",
            station_name(job.station),
            match role {
                Some(_) => "run provisioned, with the role of its kind",
                None => "never provisioned",
            }
        ));
    }
    if job.provision.is_some() {
        if job.provisioning.is_none() {
            return Err("REFUSED provisioning: no gate sandbox settings are configured".to_string());
        }
        if job.workspace.is_none() {
            return Err("REFUSED provisioning: a provisioned station works in its issue's workspace".to_string());
        }
    }
    if writes(job.station) && job.workspace.is_none() {
        return Err(format!("the {} station needs a workspace: it never works in the source repository", station_name(job.station)));
    }
    if let Some(workspace) = job.workspace
        && (!workspace.is_absolute() || workspace.to_string_lossy().contains(['\n', '\r', '\0']))
    {
        return Err("the workspace must be an absolute path on one line".to_string());
    }
    if let Some(base) = &job.export_from {
        if !writes(job.station) {
            return Err(format!("the {} station writes nothing to export", station_name(job.station)));
        }
        if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("the export base must be a full lowercase commit sha".to_string());
        }
    }
    for (dest, _) in job.files {
        check_destination(dest)?;
    }
    check_budget(sandbox, cfg, job)?;
    // Two separate draws: the nonce is in Claude's command line (a marker), the fragment is in the sandbox's name.
    let nonce = new_nonce()?;
    let name = sandbox_name(job.station, started_at, &new_nonce()?)?;
    let prompt = station_prompt(job.agent_file_text, job.issue_block, &allowed_tools(job.station, cfg));
    let command = build(job.station, &prompt, job.schema, cfg, &job.issue.identifier, &nonce)?;
    Ok((name, command, check))
}

/// A file's destination in the sandbox must be a full file path: absolute, on one line, with no empty, `.` or `..` segment (so
/// it never names a directory, a trailing `/` included).
fn check_destination(dest: &str) -> Result<(), String> {
    let segments_ok = dest.strip_prefix('/').is_some_and(|rest| rest.split('/').all(|seg| !matches!(seg, "" | "." | "..")));
    if !segments_ok || dest.contains(['\n', '\r', '\0']) {
        return Err("a file's destination in the sandbox must be a full file path".to_string());
    }
    Ok(())
}

/// The run's argument vector: `build`'s, behind `timeout <timeout_seconds + 60> env -u NAME ...` (a `-u` for each of
/// [`UNSET_ENV`]). The `-u`s remove those variables even if the sandbox's environment holds them.
/// `timeout` is the backstop: a `claude` that outlives a lost `docker exec` ends itself.
/// `env` replaces itself with `claude`, so `pkill -f 'claude -p .*<marker>'` still matches the process's command line
/// (the marker is the prompt's first bytes, well inside the 4096 that `pkill` reads).
fn claude_argv(command: &StationCommand, timeout_seconds: u64) -> Vec<String> {
    let unset = UNSET_ENV.iter().flat_map(|name| ["-u".to_string(), name.to_string()]);
    let backstop = timeout_seconds.saturating_add(CLAUDE_BACKSTOP_SLACK_SECS).to_string();
    ["timeout".to_string(), backstop, "env".to_string()].into_iter().chain(unset).chain(command.argv.iter().cloned()).collect()
}

/// The reason of a run that Kiln's own interrupt ended.
pub(crate) const INTERRUPTED_REASON: &str = "the station was interrupted";

/// The reason and the fixed detail of a run that Kiln's own interrupt ended.
pub(crate) fn interrupted_run() -> (String, String) {
    (INTERRUPTED_REASON.to_string(), "interrupted".to_string())
}

/// The work item a station's sandbox is for: its issue, except for ideation, whose "issue" is only the run's own name.
pub(crate) fn work_item<'a>(job: &'a StationJob) -> Option<&'a str> {
    (job.station != Station::Ideate).then_some(job.issue.identifier.as_str())
}

/// Creates the sandbox and makes the restricted user in it. The error is the reason (redacted, clipped) and the fixed
/// detail for the attempt row.
pub(crate) fn provision(sandbox: &dyn Sandbox, cfg: &RunnerConfig, name: &str, secrets: &[String]) -> Result<(), (String, String)> {
    provision_from(sandbox, cfg, &cfg.source_repo, Caller::station(None, "selfcheck"), name, secrets)
}

/// `provision` for a sandbox cloned from `source`: its own copy of that directory, at the same path.
fn provision_from(sandbox: &dyn Sandbox, cfg: &RunnerConfig, source: &Path, caller: Caller, name: &str, secrets: &[String]) -> Result<(), (String, String)> {
    let spec = SandboxSpec {
        name: name.to_string(),
        source_repo: source.to_path_buf(),
        cpus: cfg.cpus,
        memory: cfg.memory.clone(),
        network: Default::default(),
        read_only_mounts: vec![],
        image: None,
        caller,
        database: false,
    };
    if let Err(e) = sandbox.create(&spec) {
        if e == SandboxError::Interrupted {
            return Err(interrupted_run());
        }
        return Err((format!("the sandbox could not be created: {}", clip(&describe(&e), secrets)), "the sandbox could not be created".to_string()));
    }
    let clone = source.to_string_lossy();
    // `Sandbox::create` clones a plain repository at its path itself; a linked worktree's clone is made here.
    let mut steps = if crate::sandbox::worktree_common_dir(source).is_some() { worktree_steps(cfg.restricted_uid, &clone) } else { Vec::new() };
    steps.extend(setup_commands(cfg.restricted_uid, &clone));
    for (index, step) in steps.iter().enumerate() {
        // Only the command's name and status: its stderr is the sandbox's, not ours to repeat.
        let (problem, detail) = match sandbox.exec(name, ExecUser::Root, &[], None, step, STEP_TIMEOUT) {
            Ok(output) if output.status == 0 => continue,
            Ok(output) => (format!("exited {}", output.status), format!("setup step {index} failed with status {}", output.status)),
            Err(SandboxError::Interrupted) => return Err(interrupted_run()),
            Err(e) => (describe(&e), format!("setup step {index} failed")),
        };
        let command = crate::gates::sandbox::command_name(step);
        return Err((format!("sandbox setup failed at step {index} ({command}): {}", clip(&problem, secrets)), detail));
    }

    Ok(())
}

/// Everything between creating the sandbox and removing it. `recorder` watches Claude's command, and only that one.
#[allow(clippy::too_many_arguments)]
fn execute(
    sandbox: &dyn Sandbox,
    cfg: &RunnerConfig,
    job: &StationJob,
    name: &str,
    command: &StationCommand,
    check: Validator,
    parse: &dyn Fn(&str) -> Result<StreamResult, String>,
    recorder: &mut Recorder,
) -> Body {
    // The issue's worktree, when there is one: the sandbox clones that, never the coordinator's source clone.
    let source = job.workspace.unwrap_or(&cfg.source_repo);
    // A provisioned station gets a different sandbox (registries, fetch, database, then the provider) and the clone's place
    // that `provision.sh` expects; every other station is made as always.
    let mut extra_env: Vec<(String, String)> = Vec::new();
    // What the scan of a provisioned station looks for.
    let mut keys: Option<KeyForms> = None;
    let clone = if job.provision.is_some() {
        match provision_model_sandbox(sandbox, cfg, job, name) {
            Ok(provisioned) => {
                extra_env = provisioned.env;
                keys = Some(provisioned.keys);
                provisioned.clone
            }
            Err((reason, detail)) => return Body::failed(reason, detail),
        }
    } else {
        if let Err((reason, detail)) = provision_from(sandbox, cfg, source, Caller::station(work_item(job), station_key(job.station)), name, job.secrets) {
            return Body::failed(reason, detail);
        }
        source.to_string_lossy().into_owned()
    };
    // `put_file` places a file only in a directory that exists and is root's alone, so root makes each file's folder first
    // (0755: the station's user reads the files, and cannot change what is in it). `check_destination` made every
    // destination an absolute file path, so its folder is the part before the last `/`.
    let mut folders: Vec<&str> = Vec::new();
    for (dest, _) in job.files {
        if let Some((folder, _)) = dest.rsplit_once('/')
            && !folder.is_empty()
            && !folders.contains(&folder)
        {
            folders.push(folder);
        }
    }
    for folder in folders {
        let mkdir: Vec<String> = ["mkdir", "-p", "-m", "0755", "--", folder].map(String::from).to_vec();
        let failed = match sandbox.exec(name, ExecUser::Root, &[], None, &mkdir, STEP_TIMEOUT) {
            Ok(output) if output.status == 0 => continue,
            Ok(output) => format!("mkdir exited {}", output.status),
            Err(SandboxError::Interrupted) => {
                let (reason, detail) = interrupted_run();
                return Body::failed(reason, detail);
            }
            Err(e) => describe(&e),
        };
        return Body::failed(
            format!("a file could not be placed in the sandbox: its folder {folder} could not be made: {}", clip(&failed, job.secrets)),
            "a file could not be placed in the sandbox",
        );
    }
    for (dest, bytes) in job.files {
        match sandbox.put_file(name, dest, bytes) {
            Ok(()) => {}
            Err(SandboxError::Interrupted) => {
                let (reason, detail) = interrupted_run();
                return Body::failed(reason, detail);
            }
            // The content is never in the error; the destination is ours.
            Err(e) => {
                return Body::failed(
                    format!("a file could not be placed in the sandbox: {}", clip(&describe(&e), job.secrets)),
                    "a file could not be placed in the sandbox",
                );
            }
        }
    }

    let mut env = command.env.clone();
    env.push(("HOME".to_string(), HOME.to_string()));
    env.push(("XDG_RUNTIME_DIR".to_string(), RUNTIME_DIR.to_string()));
    env.extend(extra_env);
    let timeout = Duration::from_secs(cfg.timeout_seconds);
    // No sandbox holds the provider's key, but its forms are at hand for the scan: they are masked in what is recorded too.
    if let Some(keys) = &keys {
        recorder.mask_too(keys.forms());
    }
    let argv = claude_argv(command, cfg.timeout_seconds);
    match sandbox.exec_watched(name, ExecUser::Uid(cfg.restricted_uid), &env, Some(clone.as_str()), &argv, timeout, recorder) {
        Ok(output) => {
            let mut body = interpret(job, check, output.status, &output.stdout, parse);
            let Some(mut keys) = keys else {
                return match &job.export_from {
                    Some(base) => export_bundle(sandbox, cfg, job, name, &clone, &env, base, body),
                    None => body,
                };
            };
            // A provisioned station's answer and commits are scanned for the provider's API key before anything leaves; the commit
            // that was scanned is the one that is exported.
            let mut scanned = ScanResult::NoExport;
            if let Some(result) = &body.result {
                let answer = match result {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let base = job.export_from.as_deref().filter(|_| result.get("question").is_none());
                match scan_run(sandbox, cfg.restricted_uid, name, &mut keys, &answer, base) {
                    Ok(tip) => scanned = tip,
                    Err(refusal) => {
                        let (reason, detail) = refused_run(&refusal);
                        body.fail(reason, detail);
                        // Only what the station's own work brought about counts against its issue, and hides what it did.
                        body.wasted = matches!(refusal, Refusal::At(_));
                        body.withhold = body.wasted;
                        return body;
                    }
                }
            }
            // The scan made the bundle itself (as root) and verified it; here it is only read out.
            let body = match scanned {
                ScanResult::Bundle => read_bundle(sandbox, job, name, body),
                ScanResult::NoExport | ScanResult::NoCommits => body,
            };
            take_outputs(sandbox, job, name, &keys, body)
        }
        Err(stopped @ (SandboxError::TimedOut | SandboxError::Interrupted)) => {
            // The host-side `docker exec` is already killed; this stops Claude itself, which would otherwise outlive it
            // until the sandbox is removed. As Claude's own user: root in the container may not signal another user's processes.
            // Shielded: an interrupt must not cut the cleanup short.
            let note = match sandbox.exec_shielded(name, ExecUser::Uid(cfg.restricted_uid), &[], None, &stop_command(&command.marker), STOP_TIMEOUT) {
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
            Body { notes: vec![note], wasted: stopped == SandboxError::TimedOut, ..Body::failed(reason, detail) }
        }
        Err(SandboxError::NotFound) => {
            // The backend says "not found" for a command that could not be started; the listing says whether the sandbox is gone.
            let (reason, detail) = match sandbox.list_named(name) {
                Ok(names) if names.iter().any(|n| n == name) => {
                    ("the command could not be run though the sandbox exists", "the command could not be run though the sandbox exists")
                }
                Ok(_) => ("the sandbox is gone", "the sandbox is gone"),
                Err(_) => ("the command could not be run and the sandbox list failed", "the command could not be run and the sandbox list failed"),
            };
            Body::failed(reason, detail)
        }
        Err(SandboxError::Failed(message)) => Body::failed(clip(&message, job.secrets), "the sandbox command failed"),
    }
}

/// After a writing station answered with a valid result that is not a question: bundles its commits `<base>..HEAD` as the
/// restricted user in the clone and reads the bundle out, at most `max_bundle_bytes`. No commits is no bundle, not a failure
/// (the answer and the import judge that); a bundle that cannot be made or read, or is too large, fails the run.
#[allow(clippy::too_many_arguments)]
fn export_bundle(
    sandbox: &dyn Sandbox,
    cfg: &RunnerConfig,
    job: &StationJob,
    name: &str,
    clone: &str,
    env: &[(String, String)],
    base: &str,
    mut body: Body,
) -> Body {
    let answered = body.outcome == Outcome::Succeeded && body.result.as_ref().is_some_and(|v| v.get("question").is_none());
    if !answered {
        return body;
    }
    let range = format!("{base}..HEAD");
    let run = |argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        sandbox.exec(name, ExecUser::Uid(cfg.restricted_uid), env, Some(clone), &argv, STEP_TIMEOUT)
    };
    let counted = match run(&["git", "rev-list", "--count", &range]) {
        Ok(output) if output.status == 0 => output.stdout.trim().parse::<u64>().ok(),
        Err(SandboxError::Interrupted) => {
            let (reason, detail) = interrupted_run();
            body.fail(reason, detail);
            return body;
        }
        _ => None,
    };
    match counted {
        None => body.fail("the commits could not be counted in the sandbox", "the commits could not be counted"),
        Some(0) => {}
        Some(_) => match run(&["git", "bundle", "create", BUNDLE_PATH, &range]) {
            Ok(output) if output.status == 0 => body = read_bundle(sandbox, job, name, body),
            Err(SandboxError::Interrupted) => {
                let (reason, detail) = interrupted_run();
                body.fail(reason, detail);
            }
            _ => body.fail("the commits could not be bundled in the sandbox", "the commits could not be bundled"),
        },
    }
    body
}

/// After the scan of a provisioned station that returns pictures: its scratch folder's plain files are read out as data and scanned for
/// the API key. Any failure refuses the whole run: nothing of it leaves.
fn take_outputs(sandbox: &dyn Sandbox, job: &StationJob, name: &str, keys: &KeyForms, mut body: Body) -> Body {
    let Some(dir) = job.provisioning.and_then(|p| p.out_dir) else {
        return body;
    };
    if body.outcome != Outcome::Succeeded || body.result.is_none() {
        return body;
    }
    match crate::sandbox::runner_owner::take(sandbox, name, dir, keys) {
        Ok(files) => body.files = files,
        Err(crate::sandbox::runner_owner::Refused::Interrupted) => {
            let (reason, detail) = interrupted_run();
            body.fail(reason, detail);
        }
        Err(crate::sandbox::runner_owner::Refused::At(place)) => {
            body.fail(format!("REFUSED credential scan: the outputs ({place})"), format!("the outputs were refused ({place})"));
            body.withhold = place == crate::sandbox::runner_owner::KEY_IN_OUTPUTS;
        }
    }
    body
}

/// Reads the finished bundle out of the sandbox, at most `max_bundle_bytes`.
fn read_bundle(sandbox: &dyn Sandbox, job: &StationJob, name: &str, mut body: Body) -> Body {
    match sandbox.get_file(name, BUNDLE_PATH, job.max_bundle_bytes) {
        Ok(bytes) => body.bundle = Some(bytes),
        Err(SandboxError::Interrupted) => {
            let (reason, detail) = interrupted_run();
            body.fail(reason, detail);
        }
        Err(e) => body
            .fail(format!("the commit bundle could not be read from the sandbox: {}", clip(&describe(&e), job.secrets)), "the commit bundle could not be read"),
    }
    body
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

/// The row's words for an answer the validator refused: the field and the shape of what the answer holds there, never its value.
fn invalid_detail(problem: &str, answer: &Value) -> String {
    let field = field_of(problem);
    let shape = match answer.get(&field) {
        Some(value) => shape_of(value),
        // The fallback word names no field: the message is about the whole answer.
        None if field == "result" => shape_of(answer),
        // The validators name a field of an entry (`proof[].steps`) by its bare name.
        None if holds_key(answer, &field) => "in a nested entry".to_string(),
        None => "missing".to_string(),
    };
    format!("invalid result: {field} ({shape})")
}

/// Whether `key` is a key of this value or of anything inside it.
fn holds_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|v| holds_key(v, key)),
        Value::Array(items) => items.iter().any(|v| holds_key(v, key)),
        _ => false,
    }
}

/// What kind of JSON value this is, and for an array its length and the kinds it holds.
fn shape_of(value: &Value) -> String {
    match value {
        Value::Array(items) if items.is_empty() => "empty array".to_string(),
        Value::Array(items) => {
            let mut kinds: Vec<&str> = Vec::new();
            for kind in items.iter().map(kind_of) {
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            format!("array of {}: {}", items.len(), kinds.join(", "))
        }
        other => kind_of(other).to_string(),
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(text) if text.trim().is_empty() => "blank string",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The row's note of the denied tools: how many calls, then each tool once with its count, cut to `DETAIL_MAX_CHARS`.
fn denied_note(denials: &[String]) -> String {
    let mut tools: Vec<(String, usize)> = Vec::new();
    for name in denials.iter().map(|t| tool_name_for_row(t)) {
        match tools.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, count)) => *count += 1,
            None => tools.push((name, 1)),
        }
    }
    let listed: Vec<String> = tools.into_iter().map(|(name, count)| if count > 1 { format!("{name} x{count}") } else { name }).collect();
    format!("denied tools ({}): {}", denials.len(), listed.join(", ")).chars().take(DETAIL_MAX_CHARS).collect()
}

/// A tool name made safe for the row: it comes from the model's stream.
fn tool_name_for_row(name: &str) -> String {
    // A space is kept only inside the parentheses `Bash(git status)` has, where the stream's own cleaner put it.
    let mut inside = false;
    name.chars()
        .filter(|&c| {
            match c {
                '(' => inside = true,
                ')' => inside = false,
                _ => {}
            }
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*' | '(' | ')' | '.') || (c == ' ' && inside)
        })
        .take(40)
        .collect()
}

/// Reads Claude's answer. `Succeeded` needs Claude's own success and a result the station accepts. A denied tool is noted in the
/// row and decides nothing: the call never ran, and Claude often reaches a good answer another way.
fn interpret(job: &StationJob, check: Validator, status: i32, stdout: &str, parse: &dyn Fn(&str) -> Result<StreamResult, String>) -> Body {
    let parsed = parse(stdout).ok();
    let raw = parsed.as_ref().and_then(|p| p.text.clone());
    let (model, denials) = parsed.as_ref().map(|p| (p.model.clone(), p.permission_denials.clone())).unwrap_or_default();
    let outcome = classify_redacting(status, stdout, job.secrets);
    let detail = match (&outcome, &parsed) {
        (Outcome::Failed { .. }, None) => "claude gave no result event".to_string(),
        (Outcome::Failed { .. }, Some(p)) if p.is_error => "claude reported an error".to_string(),
        (Outcome::Failed { .. }, Some(_)) => format!("claude exited with status {status}"),
        (Outcome::LoginError, _) => KEY_REFUSED.to_string(),
        (Outcome::LimitReached { reset_at }, _) => reset_at.map_or("limit reached".to_string(), |t| format!("limit reached; resets at {t}")),
        (Outcome::Succeeded, _) => String::new(),
    };
    let mut notes = Vec::new();
    if !denials.is_empty() {
        notes.push(denied_note(&denials));
    }
    let mut body = Body { outcome, result: None, model, denials, wasted: false, detail, notes, bundle: None, reply: None, files: Vec::new(), withhold: false };
    if parsed.as_ref().is_some_and(|p| p.answer_refused) {
        body.outcome = Outcome::Failed { reason: "invalid result: Claude gave no answer that fits the schema".to_string() };
        body.detail = "invalid result: no answer fitted the schema".to_string();
    }
    if body.outcome != Outcome::Succeeded {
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
        Some(value) => match check(&value, raw.as_deref()) {
            Ok(()) => {
                if job.station == Station::ProductOwner {
                    body.reply = Some(reply_text(&value, raw.as_deref()));
                }
                body.result = Some(value);
            }
            Err(problem) => {
                body.outcome = Outcome::Failed { reason: clip(&format!("invalid result: {problem}"), job.secrets) };
                body.detail = invalid_detail(&problem, &value);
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
            eprintln!("kiln: the attempt of {} was not recorded: {e}", job.issue.identifier);
            None
        }
    };
    StationRun {
        outcome: body.outcome,
        result: body.result,
        model: body.model,
        denials: body.denials,
        wasted: body.wasted,
        sandbox,
        attempt_id,
        bundle: body.bundle,
        reply: body.reply,
        files: body.files,
    }
}

/// Slack on top of the longest possible run, for clock steps and the time between the sandbox's name being drawn and
/// its first command.
const SWEEP_SLACK_SECS: u64 = 300;

/// How old a `kiln-` sandbox must be before a sweep may call it stale: the longest a live run can take, so a sweep
/// never removes a run that is still going. That is the create (`CREATE_TIMEOUT`), each setup step (`STEP_TIMEOUT`, with a
/// linked worktree's clone steps, since a run's workspace may be one),
/// Claude's own timeout, the stop signal (`STOP_TIMEOUT`), the removal and its listing (two `QUICK_TIMEOUT`), and slack.
/// A provisioned station does more before Claude, which a gate's `lease_for` counts too: a warm build, `provision.sh`, the
/// fetch and the changes of network. It is added for every station, since a name does not say which kind it is.
pub fn sweep_age_secs(cfg: &RunnerConfig) -> i64 {
    let source = cfg.source_repo.to_string_lossy();
    let steps = (worktree_steps(cfg.restricted_uid, &source).len() + setup_commands(cfg.restricted_uid, &source).len()) as u64;
    // The longest timeout any station has: a merge run with its own longer timeout is a live run too.
    let timeout = cfg.per_station.values().filter_map(|o| o.timeout_seconds).fold(cfg.timeout_seconds, u64::max);
    let total = timeout
        .saturating_add(CREATE_TIMEOUT.as_secs())
        // A writing station's export: the commit count, the bundle and its copy out.
        .saturating_add(2 * STEP_TIMEOUT.as_secs())
        .saturating_add(TRANSFER_TIMEOUT.as_secs())
        .saturating_add(steps * STEP_TIMEOUT.as_secs())
        .saturating_add(STOP_TIMEOUT.as_secs())
        .saturating_add(2 * QUICK_TIMEOUT.as_secs())
        // A provisioned station's sandbox is named before its warm image is, perhaps, built.
        .saturating_add(WARM_BUILD_TIME.as_secs())
        .saturating_add(PROVISION_TIMEOUT.as_secs())
        .saturating_add(FETCH_TIMEOUT.as_secs())
        .saturating_add(NETWORK_SLACK.as_secs())
        .saturating_add(SWEEP_SLACK_SECS);
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// What a start-up sweep did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sweep {
    pub removed: Vec<String>,
    /// `kiln-` sandboxes young enough to belong to a live run, left alone.
    pub skipped: Vec<String>,
}

/// Removes the `kiln-` sandboxes a dead run left behind: those started more than `max_age_secs` before `now`
/// (callers pass [`sweep_age_secs`]), and those whose name carries no start time (an unknown format).
/// A younger one may belong to another Kiln that is running now, so it is skipped and reported. Other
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
            eprintln!("kiln: the sandboxes could not be listed: {}", describe(&e));
            return sweep;
        }
    };
    // A gate or app sandbox is another module's (`gates::sandbox`), which sweeps its own by its own, longer, age. A warm
    // build's (`gates::warm_image`) has no start time in its name: its key's lock says whether it is running.
    let others = [crate::gates::sandbox::GATE_PREFIX, crate::gates::warm_image::WARM_PREFIX];
    for name in names.into_iter().filter(|n| n.starts_with(SANDBOX_PREFIX) && !others.iter().any(|p| n.starts_with(p))) {
        if started_at_of(&name).is_some_and(|started| started >= now.saturating_sub(max_age_secs)) {
            sweep.skipped.push(name);
            continue;
        }
        match sandbox.remove(&name) {
            Ok(()) => sweep.removed.push(name),
            Err(e) => eprintln!("kiln: stale sandbox {name} was not removed: {}", describe(&e)),
        }
    }
    sweep
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sandbox::ExecOutput;
    use std::cell::RefCell;
    use std::path::Path;

    use crate::sandbox::runner_testkit::*;

    const SECRET: &str = "sk-ant-oat01-ABCDEFGHIJKLMNOP";

    fn run(fake: &Fake, store: &Store, secrets: &[String]) -> StationRun {
        let issue = key();
        let ticks = RefCell::new(100);
        let clock = || {
            *ticks.borrow_mut() += 5;
            *ticks.borrow()
        };
        run_station(fake, store, &cfg(), &job(&issue, secrets), &clock)
    }

    #[test]
    fn the_setup_is_this_exact_ordered_list_of_root_commands() {
        let steps = setup_commands(2001, "/srv/repo");
        let line = |i: usize| steps[i].join(" ");
        assert_eq!(steps.len(), 7);
        assert_eq!(line(0), "useradd -u 2001 -m -d /home/station -s /bin/sh station");
        assert_eq!(line(1), "mkdir -p /home/station/.claude");
        assert_eq!(line(2), "git config --file /home/station/.gitconfig safe.directory /srv/repo");
        // A station commits, and may not set an identity itself (`git -c` is denied, `git config` is not allowed).
        assert_eq!(line(3), "git config --file /home/station/.gitconfig user.name Kiln");
        assert_eq!(line(4), "git config --file /home/station/.gitconfig user.email kiln@users.noreply.github.com");
        assert_eq!(line(5), "chown -R 2001:2001 /home/station");
        assert_eq!(line(6), "chmod 700 /home/station /home/station/.claude");
    }

    #[test]
    fn a_station_reaches_the_provider_through_the_proxy_with_a_placeholder_key() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        run(&fake, &store, &[]);
        let (env, argv) = fake
            .calls()
            .into_iter()
            .find_map(|c| if let Call::Exec { user: ExecUser::Uid(_), env, argv, .. } = c { Some((env, argv)) } else { None })
            .expect("claude ran");
        assert_eq!(
            env,
            [
                ("ANTHROPIC_BASE_URL", "http://kiln-proxy:3129"),
                ("ANTHROPIC_API_KEY", "kiln-proxy"),
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
                ("DISABLE_TELEMETRY", "1"),
                ("DISABLE_ERROR_REPORTING", "1"),
                ("HOME", "/home/station"),
                ("XDG_RUNTIME_DIR", "/home/station/.run"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
        // The placeholder is not taken out again on the way to Claude; the code host's tokens still are.
        let claude = argv.iter().position(|a| a == "claude").unwrap();
        assert_eq!(argv[..claude], ["timeout", "960", "env", "-u", "GH_TOKEN", "-u", "GITHUB_TOKEN", "-u", "MCP_SENTINEL_TOKEN_NAME"]);
        // The settings are in the command itself: a file in the station's home could be changed by what its user runs before Claude.
        assert!(argv.windows(2).any(|w| w == ["--settings", r#"{"skipWebFetchPreflight":true}"#]), "{argv:?}");
    }

    #[test]
    fn no_sign_in_file_is_copied_into_a_station() {
        let steps = setup_commands(2001, "/srv/repo");
        for arg in steps.iter().flatten() {
            assert!(!arg.contains(".credentials") && !arg.contains(".claude.json") && !arg.contains("/home/agent"), "{arg}");
        }
        assert!(steps.iter().all(|s| s[0] != "cp"), "{steps:?}");
        // `~/.claude` starts empty.
        assert!(steps.iter().flatten().all(|a| !a.contains("/.claude/")), "{steps:?}");
    }

    #[test]
    fn the_stop_command_is_a_direct_pkill_with_a_regex_for_claude_and_the_marker() {
        assert_eq!(stop_command("kiln-run:CLM-12:0123456789abcdef:end"), ["pkill", "-TERM", "-f", "claude -p .*kiln-run:CLM-12:0123456789abcdef:end"]);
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
        // `just` writes a scripted recipe into the runtime folder, so it is one in the user's home.
        for (name, value) in [("HOME", "/home/station"), ("XDG_RUNTIME_DIR", "/home/station/.run")] {
            assert!(env.contains(&(name.to_string(), value.to_string())), "{env:?}");
        }
        assert_eq!(workdir.as_deref(), Some("/srv/repo"));
        assert_eq!(name, run.sandbox);
        assert_eq!(&argv[..11], ["timeout", "960", "env", "-u", "GH_TOKEN", "-u", "GITHUB_TOKEN", "-u", "MCP_SENTINEL_TOKEN_NAME", "claude", "-p"]);
        assert!(argv[11].contains(PROMPT_TEXT) && argv[11].contains("Judge the issue.") && !argv[11].contains("name: triage"));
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
        assert_eq!((*user, name), (ExecUser::Uid(2001), &run.sandbox));
        assert_eq!(&argv[..3], ["pkill", "-TERM", "-f"]);
        assert!(argv[3].starts_with("claude -p .*kiln-run:CLM-12:") && argv[3].ends_with(":end"));
        // The marker in the pattern is the one in Claude's prompt.
        let prompt = execs_of(&fake, ExecUser::Uid(2001)).remove(0)[11].clone();
        assert!(prompt.contains(argv[3].strip_prefix("claude -p .*").unwrap()));
        assert_eq!(calls[n - 1], Call::Remove(run.sandbox.clone()));
        // Nothing else waited on the sandbox after the timeout.
        assert_eq!(execs_of(&fake, ExecUser::Uid(2001)).len(), 2, "claude and the stop signal");
    }

    #[test]
    fn an_exec_failure_still_removes_the_sandbox() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(Err(SandboxError::Failed("docker cannot be run: gone".into())));
        let run = run(&fake, &store, &[]);
        assert!(reason(&run).contains("docker cannot be run"));
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
    }

    #[test]
    fn not_found_is_the_sandbox_gone_only_when_the_listing_agrees() {
        let (_dir, store) = new_store();
        // Not listed: it is gone.
        let gone = Fake::answering(Err(SandboxError::NotFound));
        let run1 = run(&gone, &store, &[]);
        assert!(reason(&run1).contains("gone"), "{}", reason(&run1));
        assert!(gone.calls().contains(&Call::List(run1.sandbox.clone())));
        assert_eq!(gone.removed(), vec![run1.sandbox.clone()]);

        // Listed: the sandbox exists, so only the command could not be run; no stop signal is sent.
        let (_dir2, store2) = new_store();
        let mut here = Fake::answering(Err(SandboxError::NotFound));
        here.lists_what_is_asked = true;
        let run2 = run(&here, &store2, &[]);
        let text = reason(&run2);
        assert!(text.contains("could not be run") && !text.contains("gone"), "{text}");
        assert!(execs_of(&here, ExecUser::Uid(2001)).iter().all(|a| a[0] != "pkill"));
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
        assert!(text.contains("setup") && text.contains("step 2") && text.contains("(git config)"), "{text}");
        assert!(!text.contains("boom"));
        assert!(execs_of(&fake, ExecUser::Uid(2001)).is_empty());
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
    }

    #[test]
    fn a_removal_error_is_recorded_and_never_turns_a_failure_into_success() {
        let (_dir, store) = new_store();
        let mut fake = Fake::answering(Err(SandboxError::Failed("docker cannot be run: gone".into())));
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
    fn a_denied_tool_is_recorded_and_the_run_is_judged_by_its_result() {
        let (_dir, store) = new_store();
        let denied = r#"[{"tool_name":"Write"},{"tool_name":"Bash","tool_input":{"command":"python3 -c x"}}]"#;
        let good = run(&Fake::answering(done(stream(VALID, denied, false, "ok"))), &store, &[]);
        assert_eq!(good.outcome, Outcome::Succeeded);
        assert_eq!(good.denials, vec!["Write".to_string(), "Bash(python3 -c)".to_string()]);
        assert!(good.result.is_some());
        // A denial excuses nothing: a missing or invalid answer and Claude's own error fail as they do without one.
        assert!(reason(&run(&Fake::answering(done(stream("null", denied, false, "ok"))), &store, &[])).contains("no structured result"));
        assert!(reason(&run(&Fake::answering(done(stream(r#"{"verdict":"maybe"}"#, denied, false, "ok"))), &store, &[])).contains("invalid result"));
        assert!(matches!(run(&Fake::answering(done(stream(VALID, denied, true, "ok"))), &store, &[]).outcome, Outcome::Failed { .. }));
        let rows: Vec<(String, String)> = store.attempts().into_iter().map(|a| (a.outcome, a.detail)).collect();
        let note = "denied tools (2): Write, Bash(python3 -c)";
        let row = |outcome: &str, detail: &str| (outcome.to_string(), detail.to_string());
        assert_eq!(
            rows,
            [
                row("succeeded", note),
                row("failed", &format!("no structured result; {note}")),
                row("failed", &format!("invalid result: verdict (string); {note}")),
                row("failed", &format!("claude reported an error; {note}")),
            ]
        );
    }

    #[test]
    fn repeated_denials_are_counted_and_many_do_not_fill_the_row() {
        let (_dir, store) = new_store();
        let detail_of = |names: Vec<String>| {
            let denied = format!("[{}]", names.iter().map(|n| format!(r#"{{"tool_name":"{n}"}}"#)).collect::<Vec<_>>().join(","));
            run(&Fake::answering(done(stream(VALID, &denied, false, "ok"))), &store, &[]);
            store.attempts().last().unwrap().detail.clone()
        };
        let repeated = [vec!["Edit".to_string(); 20], vec!["Write".to_string()], vec!["Edit".to_string(); 2]].concat();
        assert_eq!(detail_of(repeated), "denied tools (23): Edit x22, Write");
        let many = detail_of((0..100).map(|n| format!("Tool{n}")).collect());
        assert!(many.starts_with("denied tools (100): Tool0, Tool1,") && many.chars().count() == DETAIL_MAX_CHARS, "{many}");
    }

    #[test]
    fn a_clipped_detail_hides_a_secret_before_it_cuts_and_counts_characters() {
        let secret = vec!["hunter2-the-secret".to_string()];
        // The secret starts ten characters before the limit and runs past it: cutting first would leave its front part
        // behind, and redacting first leaves the marker ending exactly at the limit.
        let text = format!("{}{} tail", "é".repeat(DETAIL_MAX_CHARS - 10), secret[0]);
        let clipped = clip(&text, &secret);
        assert_eq!(clipped.chars().count(), DETAIL_MAX_CHARS);
        assert!(!clipped.contains("hunter2") && clipped.contains("[redacted]"), "{clipped}");
        assert_eq!(clip("short", &[]), "short");
    }

    #[test]
    fn a_run_is_wasted_only_when_claude_ran_and_its_work_cannot_be_used() {
        let (_dir, store) = new_store();
        let issue = key();
        let writer = |fake: &Fake| run_job(fake, &store, &cfg(), &writer_job(&issue, &[]));
        let answered = || done(stream(&writer_done(), "[]", false, "ok"));
        assert!(run(&Fake::answering(Err(SandboxError::TimedOut)), &store, NONE).wasted, "a timeout");
        let mut fake = Fake::answering(answered());
        fake.bundle = Err(SandboxError::Failed("too large".into()));
        assert!(writer(&fake).wasted, "commits that cannot be read");
        // An answer, good or bad, is not waste; neither is an interrupt, or what every issue would meet.
        assert!(!writer(&Fake::answering(answered())).wasted);
        assert!(!run(&Fake::answering(done(stream("null", "[]", false, "ok"))), &store, NONE).wasted);
        assert!(!run(&Fake::answering(Err(SandboxError::Interrupted)), &store, NONE).wasted);
        let mut fake = Fake::answering(answered());
        fake.bundle = Err(SandboxError::Interrupted);
        assert!(!writer(&fake).wasted, "interrupted while the commits are read");
        assert!(!run(&Fake::answering(done(stream("null", "[]", true, "usage limit reached"))), &store, NONE).wasted);
        assert!(!run(&Fake::answering(Err(SandboxError::Failed("no host".into()))), &store, NONE).wasted);
    }

    #[test]
    fn an_invalid_result_names_the_shape_of_the_field_and_never_its_value() {
        let secret = "MODEL-TEXT-XYZ";
        for (value, shape) in [
            (json!({ "tests": null }), "tests (null)"),
            (json!({ "tests": true }), "tests (boolean)"),
            (json!({ "tests": 3 }), "tests (number)"),
            (json!({ "tests": "" }), "tests (blank string)"),
            (json!({ "tests": secret }), "tests (string)"),
            (json!({ "tests": { secret: 1 } }), "tests (object)"),
            (json!({ "tests": [] }), "tests (empty array)"),
            (json!({ "tests": [{ "name": secret }, { "name": secret }] }), "tests (array of 2: object)"),
            (json!({ "tests": [secret, " ", secret] }), "tests (array of 3: string, blank string)"),
        ] {
            assert_eq!(invalid_detail("`tests` must be a list", &value), format!("invalid result: {shape}"));
        }
        // The validators name a field of an entry bare: it is nested when the answer holds it there, else it was not sent.
        let nested = json!({ "proof": [{ "steps": [] }] });
        assert_eq!(invalid_detail("`steps` must name at least one step", &nested), "invalid result: steps (in a nested entry)");
        let mixed = json!({ "proof": [{ "behaviour": "x" }, { "steps": [1] }] });
        assert_eq!(invalid_detail("`behaviour` is missing", &mixed), "invalid result: behaviour (in a nested entry)");
        assert_eq!(invalid_detail("`behaviour` is missing", &nested), "invalid result: behaviour (missing)");
        let unasked: Value = serde_json::from_str(&VALID.replace("\"feasible\"", "\"needs-review\"")).unwrap();
        assert!(unasked.get("question").is_none_or(Value::is_null) && unasked["verdict"] == "needs-review", "{unasked}");
        let problem = triage::validate(&unasked).unwrap_err();
        assert_eq!(invalid_detail(&problem, &unasked), "invalid result: question (missing)", "{problem}");
        // A message that names no field is about the whole answer.
        assert_eq!(invalid_detail(&format!("{secret} is odd"), &json!({ "a": 1 })), "invalid result: result (object)");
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
    fn an_answer_claude_could_not_fit_to_the_schema_is_a_bad_answer_not_an_error_of_claude() {
        use crate::intake::pass::is_bad_answer;
        let (_dir, store) = new_store();
        // What the CLI ends with once its own check of the answer has refused it too often.
        let refused = |is_error: bool| {
            stream("null", "[]", is_error, "").replace(r#""type":"result""#, r#""type":"result","subtype":"error_max_structured_output_retries""#)
        };
        for (status, is_error) in [(1, true), (0, true), (0, false)] {
            let run = run(&Fake::answering(Ok(ExecOutput { status, stdout: refused(is_error), stderr: String::new() })), &store, &[]);
            assert_eq!(reason(&run), "invalid result: Claude gave no answer that fits the schema", "{status} {is_error}");
            assert!(is_bad_answer(&reason(&run)) && !run.wasted, "asked once more, then handed back");
            assert_eq!(store.attempts().last().unwrap().detail, "invalid result: no answer fitted the schema");
        }
    }

    #[test]
    fn the_intake_reads_a_bad_model_answer_from_the_reasons_this_runner_gives() {
        use crate::intake::pass::is_bad_answer;
        let (_dir, store) = new_store();
        let missing = run(&Fake::answering(done(stream("null", "[]", false, "just words"))), &store, &[]);
        let invalid = run(&Fake::answering(done(stream(r#"{"verdict":"maybe"}"#, "[]", false, "ok"))), &store, &[]);
        assert!(is_bad_answer(&reason(&missing)), "{}", reason(&missing));
        assert!(is_bad_answer(&reason(&invalid)), "{}", reason(&invalid));
        let nonzero = Ok(ExecOutput { status: 3, stdout: stream(VALID, "[]", false, "ok"), stderr: String::new() });
        assert!(!is_bad_answer(&reason(&run(&Fake::answering(nonzero), &store, &[]))));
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
    fn a_denied_tool_leaves_a_planner_run_its_text() {
        let (_dir, store) = new_store();
        let run = planner_run(&Fake::answering(done(stream("null", r#"[{"tool_name":"Write"}]"#, false, "the plan"))), &store);
        assert_eq!((run.outcome, run.result), (Outcome::Succeeded, Some(json!("the plan"))));
        assert_eq!(store.attempts()[0].detail, "denied tools (1): Write");
    }

    #[test]
    fn a_login_error_and_a_nonzero_exit_keep_their_outcomes() {
        let (_dir, store) = new_store();
        let signed_out = "{\"type\":\"result\",\"is_error\":true,\"api_error\":\"no_credential\",\"result\":\"x\"}\n".to_string();
        assert_eq!(run(&Fake::answering(done(signed_out)), &store, &[]).outcome, Outcome::LoginError);
        // The row says what to do: the proxy reads the key only when it starts.
        let detail = store.attempts()[0].detail.clone();
        assert!(detail.contains("the provider refused the API key") && detail.ends_with("docker restart kiln-proxy"), "{detail}");
        let nonzero = Ok(ExecOutput { status: 3, stdout: stream(VALID, "[]", false, "ok"), stderr: String::new() });
        assert!(reason(&run(&Fake::answering(nonzero), &store, &[])).contains("code 3"));
    }

    #[test]
    fn a_station_with_no_validator_still_fails_prepare() {
        let (_dir, store) = new_store();
        let station = Station::Capture;
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let issue = key();
        let job = StationJob { station, ..job(&issue, NONE) };
        let run = run_station(&fake, &store, &cfg(), &job, &|| 1);
        assert!(reason(&run).contains("no validator"), "{station:?}");
        assert!(fake.calls().is_empty());
        assert_eq!(run.sandbox, "");
        assert_eq!(store.attempts().len(), 1);
    }

    /// `run_station` under a cap of 1000 tokens per work item, with `fake` answering how many the work item has spent.
    fn run_capped(fake: &Fake, store: &Store, cap: Option<u64>, job: &StationJob) -> StationRun {
        run_station(fake, store, &RunnerConfig { max_tokens_per_work_item: cap, ..cfg() }, job, &|| 1)
    }

    #[test]
    fn a_station_over_its_budget_is_refused_before_a_sandbox_exists() {
        let (_dir, store) = new_store();
        let issue = key();
        for spent in [1000, 1001, u64::MAX] {
            let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
            fake.tokens = Ok(spent);
            let run = run_capped(&fake, &store, Some(1000), &job(&issue, NONE));
            assert!(reason(&run).starts_with("REFUSED budget"), "{spent}: {}", reason(&run));
            assert!(reason(&run).contains("CLM-12"), "it names the work item: {}", reason(&run));
            assert!(fake.calls().is_empty(), "{spent}: no sandbox was made or asked");
            assert_eq!(run.sandbox, "");
            assert_eq!(*fake.token_reads.borrow(), ["CLM-12"]);
        }
        // One token under the cap is still allowed.
        let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        fake.tokens = Ok(999);
        let run = run_capped(&fake, &store, Some(1000), &job(&issue, NONE));
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(!fake.calls().is_empty());
    }

    #[test]
    fn an_unreadable_count_refuses() {
        let (_dir, store) = new_store();
        let issue = key();
        let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        fake.tokens = Err("could not read the work item's tokens: the proxy is unreachable".into());
        let run = run_capped(&fake, &store, Some(1000), &job(&issue, NONE));
        let why = reason(&run);
        assert!(why.starts_with("REFUSED budget"), "{why}");
        assert!(why.contains("the proxy is unreachable"), "it says why: {why}");
        assert!(!why.starts_with(BUDGET_REFUSED), "nothing says the work item is over its cap: {why}");
        assert!(fake.calls().is_empty());
        assert_eq!(run.sandbox, "");
    }

    #[test]
    fn no_cap_means_no_read() {
        let (_dir, store) = new_store();
        let issue = key();
        let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        // A count that cannot be read would refuse, were it read.
        fake.tokens = Err("the proxy is unreachable".into());
        let run = run_capped(&fake, &store, None, &job(&issue, NONE));
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(fake.token_reads.borrow().is_empty());
    }

    #[test]
    fn ideate_has_no_work_item_and_no_cap() {
        let (_dir, store) = new_store();
        let issue = IssueKey { repo: "o/r".into(), identifier: "IDEATE-0".into() };
        let mut fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        fake.tokens = Ok(u64::MAX);
        let ideate = StationJob { station: Station::Ideate, schema: Some(crate::ideate::proposals::IDEATE_SCHEMA), ..job(&issue, NONE) };
        let run = run_capped(&fake, &store, Some(1), &ideate);
        assert!(!matches!(&run.outcome, Outcome::Failed { reason } if reason.starts_with("REFUSED budget")), "{:?}", run.outcome);
        assert!(fake.token_reads.borrow().is_empty());
        assert!(!fake.calls().is_empty(), "the station ran");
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
            assert!(name.starts_with("kiln-triage-105-"), "{name}");
            assert!(name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'), "{name}");
        }
    }

    #[test]
    fn a_sweep_removes_old_and_unparseable_kiln_sandboxes_and_leaves_young_and_others() {
        let mut fake = Fake::answering(done(String::new()));
        // now = 10_000, max age 1_200: a sandbox started before 8_800 is old.
        fake.listing = vec![
            "p0-claude".into(),
            "kiln-triage-1000-aaaaaaaa".into(),
            "kiln-triage-9500-bbbbbbbb".into(),
            "kiln-foo".into(),
            "kiln-triage-8800-cccccccc".into(),
            "kiln-triage-8799-dddddddd".into(),
            "p0-codex".into(),
        ];
        let sweep = remove_stale(&fake, 10_000, 1_200);
        assert_eq!(sweep.removed, ["kiln-triage-1000-aaaaaaaa", "kiln-foo", "kiln-triage-8799-dddddddd"]);
        assert_eq!(sweep.skipped, ["kiln-triage-9500-bbbbbbbb", "kiln-triage-8800-cccccccc"]);
        assert_eq!(fake.removed(), sweep.removed);
        assert_eq!(fake.calls()[0], Call::List("kiln-".into()));
    }

    #[test]
    fn the_station_sweep_spares_a_gate_sandbox_of_any_age() {
        let mut fake = Fake::answering(done(String::new()));
        fake.listing = vec!["kiln-gate-1-aaaaaaaa".into(), "kiln-gate-odd".into(), "kiln-triage-1-bbbbbbbb".into()];
        let sweep = remove_stale(&fake, 10_000_000, 1_200);
        assert_eq!(sweep.removed, ["kiln-triage-1-bbbbbbbb"]);
        assert!(sweep.skipped.is_empty());
    }

    #[test]
    fn the_station_sweep_spares_a_warm_build_whatever_its_key_looks_like() {
        let mut fake = Fake::answering(done(String::new()));
        // A key of hex digits, and one of digits alone, which reads as a start time.
        fake.listing = vec!["kiln-warm-abcdef0123456789-aaaaaaaa".into(), "kiln-warm-1111111111111111-bbbbbbbb".into()];
        let sweep = remove_stale(&fake, i64::MAX, 1_200);
        assert!(sweep.removed.is_empty() && sweep.skipped.is_empty(), "{sweep:?}");
        assert!(fake.removed().is_empty());
    }

    #[test]
    fn the_sweep_age_covers_the_longest_possible_run() {
        let c = cfg();
        use crate::gates::sandbox::{FETCH_TIMEOUT, NETWORK_SLACK, PROVISION_TIMEOUT};
        // The setup and a linked worktree's clone steps (three, and the chown).
        let steps = setup_commands(c.restricted_uid, "/srv/repo").len() as u64 + 4;
        let longest = c.timeout_seconds
            + CREATE_TIMEOUT.as_secs()
            + steps * STEP_TIMEOUT.as_secs()
            + STOP_TIMEOUT.as_secs()
            + 2 * QUICK_TIMEOUT.as_secs()
            + 2 * STEP_TIMEOUT.as_secs()
            + TRANSFER_TIMEOUT.as_secs()
            + crate::gates::warm_image::WARM_BUILD_TIME.as_secs()
            // What a provisioned station does before Claude, as `lease_for` counts it.
            + PROVISION_TIMEOUT.as_secs()
            + FETCH_TIMEOUT.as_secs()
            + NETWORK_SLACK.as_secs();
        let age = sweep_age_secs(&c);
        assert!(age >= longest as i64 + 300, "{age} < {longest} + 300");
        assert_eq!(age, 900 + 600 + 11 * 60 + 30 + 120 + 300 + 2 * 60 + 300 + 2 * 3600 + 1800 + 1800 + 300);
        // A sandbox that has been running that long, less a second, is left alone by the sweep.
        let mut fake = Fake::answering(done(String::new()));
        fake.listing = vec![format!("kiln-triage-{}-aaaaaaaa", 100_000 - (age - 1)), format!("kiln-triage-{}-bbbbbbbb", 100_000 - (age + 1))];
        let sweep = remove_stale(&fake, 100_000, age);
        assert_eq!((sweep.skipped.len(), sweep.removed.len()), (1, 1));
        // A station with a longer timeout of its own sets the age: its live run must not be swept.
        let mut long = cfg();
        long.per_station.insert("merge".into(), crate::config::StationOverride { model: None, memory: None, timeout_seconds: Some(3600) });
        assert_eq!(sweep_age_secs(&long), age + (3600 - 900));
        // Huge timeouts saturate instead of overflowing.
        let huge = RunnerConfig { timeout_seconds: u64::MAX, ..cfg() };
        assert_eq!(sweep_age_secs(&huge), i64::MAX);
    }

    #[test]
    fn a_name_carries_its_start_time_and_parses_back() {
        assert_eq!(started_at_of("kiln-triage-105-0123abcd"), Some(105));
        assert_eq!(started_at_of("kiln-foo"), None);
        assert_eq!(started_at_of("kiln-triage-soon-0123abcd"), None);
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
        assert!(a.sandbox.starts_with("kiln-triage-500-") && b.sandbox.starts_with("kiln-triage-500-"));
        // The fragment is its own draw: the marker nonce is not in the name.
        let prompt_marker = |fake: &Fake| execs_of(fake, ExecUser::Uid(2001))[0][11].rsplit_once("kiln-run:").unwrap().1.to_string();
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
        assert_eq!(&argv[..10], ["timeout", "960", "env", "-u", "GH_TOKEN", "-u", "GITHUB_TOKEN", "-u", "MCP_SENTINEL_TOKEN_NAME", "claude"]);
        // `env` execs claude, so the process's command line is `claude -p <prompt> ... ` (the kernel joins argv with
        // spaces). The pattern `claude -p .*<marker>` is a regex: literal text, any characters, literal text.
        let cmdline = argv[9..].join(" ");
        let marker = cmdline.split("kiln-run:").nth(1).and_then(|m| m.split_whitespace().next()).map(|m| format!("kiln-run:{m}")).unwrap();
        let stop = stop_command(&marker);
        let (head, tail) = stop[3].split_once(".*").unwrap();
        let start = cmdline.find(head).expect("the cmdline starts with the pattern's head");
        assert!(cmdline[start + head.len()..].contains(tail), "the marker follows the head");
        // The wrapper's own line, which `env` replaces, would also match: no extra process matches differently.
        assert!(!argv[..9].join(" ").contains(head));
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
        assert_eq!((*user, &argv[..3]), (ExecUser::Uid(2001), &["pkill".to_string(), "-TERM".to_string(), "-f".to_string()][..]));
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
        assert_eq!(details, ["claude reported an error", "no structured result", "invalid result: verdict (string)", "claude gave no result event"]);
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
        assert_eq!(store.attempts()[0].detail, "denied tools (1): BashMODELTEXT");
    }

    #[test]
    fn the_drop_net_removes_an_armed_guard_once_and_leaves_a_disarmed_one_alone() {
        let fake = Fake::answering(done(String::new()));
        drop(Guard { verification: None, sandbox: &fake, name: "kiln-x-1-aa".into(), armed: true });
        assert_eq!(fake.removed(), vec!["kiln-x-1-aa".to_string()]);

        let other = Fake::answering(done(String::new()));
        let mut guard = Guard { verification: None, sandbox: &other, name: "kiln-y-1-bb".into(), armed: true };
        assert!(guard.remove().is_none());
        drop(guard);
        assert_eq!(other.removed(), vec!["kiln-y-1-bb".to_string()]);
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
        assert!(first.sandbox.starts_with("kiln-triage-105-"));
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

    // ---- the writing stations

    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn writer_done() -> String {
        format!(r#"{{"head":"{HEAD}","commits":["{HEAD} Explain it"],"pages":[],"checks":"ok","notes":""}}"#)
    }

    fn writer_job<'a>(issue: &'a IssueKey, files: &'a [(String, Vec<u8>)]) -> StationJob<'a> {
        StationJob {
            station: Station::Writer,
            schema: Some(crate::implement::answers::WRITER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            export_from: Some(BASE.to_string()),
            max_bundle_bytes: 1000,
            files,
            ..job(issue, NONE)
        }
    }

    fn run_job(fake: &Fake, store: &Store, cfg: &RunnerConfig, job: &StationJob) -> StationRun {
        run_station(fake, store, cfg, job, &|| 100)
    }

    fn git_execs(fake: &Fake) -> Vec<Vec<String>> {
        execs_of(fake, ExecUser::Uid(2001)).into_iter().filter(|argv| argv[0] == "git").collect()
    }

    fn gets(fake: &Fake) -> Vec<Call> {
        fake.calls().into_iter().filter(|c| matches!(c, Call::Get { .. })).collect()
    }

    #[test]
    fn the_workspace_not_the_source_repo_is_cloned() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let issue = key();
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!(run.outcome, Outcome::Succeeded, "{run:?}");
        let calls = fake.calls();
        assert!(matches!(calls.first(), Some(Call::Create(spec)) if spec.source_repo == Path::new(WORKSPACE)), "{calls:?}");
        assert!(!calls.iter().any(|c| matches!(c, Call::Create(spec) if spec.source_repo == Path::new("/srv/repo"))));
        assert_eq!(execs_of(&fake, ExecUser::Root), setup_commands(2001, WORKSPACE));
        let claude = calls.iter().find_map(|c| match c {
            Call::Exec { user: ExecUser::Uid(2001), workdir, argv, .. } if argv[0] == "timeout" => Some(workdir.clone()),
            _ => None,
        });
        assert_eq!(claude, Some(Some(WORKSPACE.to_string())));
        // A writing station with no workspace is refused before any sandbox is made: it must never fall back to the source repo.
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let refused = run_job(&fake, &store, &cfg(), &StationJob { workspace: None, ..writer_job(&issue, &[]) });
        assert!(reason(&refused).contains("workspace"), "{}", reason(&refused));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_station_on_a_linked_worktree_works_in_its_own_clone_at_the_worktree_path() {
        let dir = tempfile::tempdir().unwrap();
        let work = crate::sandbox::runner_testkit::linked_worktree(dir.path());
        let (_store_dir, store) = new_store();
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let issue = key();
        let run = run_job(&fake, &store, &cfg(), &StationJob { workspace: Some(&work), ..writer_job(&issue, &[]) });
        assert_eq!(run.outcome, Outcome::Succeeded, "{run:?}");
        // The clone is made from the read-only mount, at the worktree's own path, and belongs to the station's user (a writing
        // station commits in it); only then is the user set up.
        let at = work.to_string_lossy().into_owned();
        let mut expected = crate::sandbox::clone_worktree(&at);
        expected.push(["chown", "-R", "-h", "2001:2001", &at].map(String::from).to_vec());
        expected.extend(setup_commands(2001, &at));
        assert_eq!(execs_of(&fake, ExecUser::Root), expected);
        let claude = fake.calls().into_iter().find_map(|c| match c {
            Call::Exec { user: ExecUser::Uid(2001), workdir, argv, .. } if argv[0] == "timeout" => Some(workdir),
            _ => None,
        });
        assert_eq!(claude, Some(Some(at)));
    }

    #[test]
    fn the_host_worktree_path_is_never_exec_workdir_for_a_write() {
        let (_dir, store) = new_store();
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let issue = key();
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!(run.outcome, Outcome::Succeeded);
        // `Sandbox::create` makes the sandbox's own copy at the workspace's path: every write-station command runs in
        // that sandbox, in that copy, and none in the coordinator's source clone.
        let mut ran = 0;
        for call in fake.calls() {
            if let Call::Exec { name, user, workdir, .. } = call {
                assert_eq!(name, run.sandbox);
                assert_ne!(workdir.as_deref(), Some("/srv/repo"));
                if matches!(user, ExecUser::Uid(_)) {
                    assert_eq!(workdir.as_deref(), Some(WORKSPACE));
                    ran += 1;
                }
            }
        }
        assert_eq!(ran, 3, "claude, the commit count and the bundle all run as the restricted user in the clone");
    }

    #[test]
    fn a_bundle_is_exported_after_a_valid_writer_answer_and_not_after_an_invalid_one() {
        let (_dir, store) = new_store();
        let issue = key();
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert_eq!(run.bundle.as_deref(), Some(&b"BUNDLE"[..]));
        let range = format!("{BASE}..HEAD");
        assert_eq!(
            git_execs(&fake),
            [vec!["git", "rev-list", "--count", &range], vec!["git", "bundle", "create", "/tmp/out.bundle", &range]]
                .map(|v| v.into_iter().map(String::from).collect::<Vec<_>>())
        );
        assert_eq!(gets(&fake), vec![Call::Get { name: run.sandbox.clone(), src: "/tmp/out.bundle".into(), max: 1000 }]);

        // An answer the validator refuses: no export, nothing fetched.
        let bad = writer_done().replace(HEAD, "not-a-sha");
        let fake = Fake::answering(done(stream(&bad, "[]", false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert!(reason(&run).starts_with("invalid result:"), "{}", reason(&run));
        assert!(run.bundle.is_none() && git_execs(&fake).is_empty() && gets(&fake).is_empty());

        // A question has no commits to bring back; a range with none is no bundle either, and not a failure.
        let fake = Fake::answering(done(stream(r#"{"question":"which page?"}"#, "[]", false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_none() && git_execs(&fake).is_empty());
        let mut fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        fake.commits = "0".to_string();
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert!(run.bundle.is_none() && git_execs(&fake).len() == 1 && gets(&fake).is_empty());

        // A denied tool does not hold back the commits of a valid answer; a failed run exports nothing.
        let fake = Fake::answering(done(stream(&writer_done(), r#"[{"tool_name":"Bash"}]"#, false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert_eq!((run.outcome, run.bundle.as_deref()), (Outcome::Succeeded, Some(&b"BUNDLE"[..])));
        let fake = Fake::answering(done(stream(&writer_done(), "[]", true, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert!(matches!(run.outcome, Outcome::Failed { .. }) && run.bundle.is_none() && git_execs(&fake).is_empty());

        // A station that does not write refuses a base to export from.
        let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
        let refused = run_job(&fake, &store, &cfg(), &StationJob { export_from: Some(BASE.into()), ..job(&issue, NONE) });
        assert!(reason(&refused).contains("export"), "{}", reason(&refused));
        // The base is a full lowercase sha, so it cannot be an option or a range.
        for base in ["--output=x", "main", "abc", &BASE.to_uppercase(), &format!("{BASE}..{BASE}")] {
            let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
            let refused = run_job(&fake, &store, &cfg(), &StationJob { export_from: Some(base.to_string()), ..writer_job(&issue, &[]) });
            assert!(reason(&refused).contains("base"), "{base}: {}", reason(&refused));
            assert!(fake.calls().is_empty());
        }
    }

    #[test]
    fn an_oversize_bundle_is_a_failed_run() {
        let (_dir, store) = new_store();
        let issue = key();
        let mut fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        fake.bundle = Err(SandboxError::Failed("/tmp/out.bundle is too large: the limit is 1000 bytes".into()));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert!(reason(&run).contains("bundle"), "{}", reason(&run));
        assert!(run.bundle.is_none() && run.result.is_none());
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
        assert_eq!(store.attempts().last().unwrap().outcome, "failed");
        // A bundle that cannot be made is the same.
        let mut broken = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        broken.commits = "x".to_string();
        let run = run_job(&broken, &store, &cfg(), &writer_job(&issue, &[]));
        assert!(reason(&run).contains("commits") && run.bundle.is_none(), "{}", reason(&run));
    }

    #[test]
    fn files_are_put_before_claude_runs_at_full_paths_and_a_directory_is_refused() {
        let (_dir, store) = new_store();
        let issue = key();
        let files = vec![("/tmp/evidence/1.png".to_string(), b"PNG".to_vec())];
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &files));
        assert_eq!(run.outcome, Outcome::Succeeded);
        let calls = fake.calls();
        let put = calls.iter().position(|c| matches!(c, Call::Put { .. })).expect("put");
        let claude = calls.iter().position(|c| matches!(c, Call::Exec { argv, .. } if argv[0] == "timeout")).unwrap();
        assert!(put < claude);
        assert_eq!(calls[put], Call::Put { name: run.sandbox.clone(), dest: "/tmp/evidence/1.png".into(), bytes: b"PNG".to_vec() });
        // A destination that names a directory, is relative or climbs is refused before any sandbox is made.
        for dest in ["/tmp/evidence/", "/tmp/evidence/.", "relative.png", "/tmp/../etc/x", "/", ""] {
            let files = vec![(dest.to_string(), b"x".to_vec())];
            let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
            let refused = run_job(&fake, &store, &cfg(), &writer_job(&issue, &files));
            assert!(reason(&refused).contains("file"), "{dest}: {}", reason(&refused));
            assert!(fake.calls().is_empty(), "{dest}");
        }
        // A put that fails fails the run, before Claude, and the content is never in the reason.
        let mut fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        fake.put = Err(SandboxError::Failed("disk full".into()));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &files));
        assert!(matches!(run.outcome, Outcome::Failed { .. }) && !reason(&run).contains("PNG"));
        assert!(execs_of(&fake, ExecUser::Uid(2001)).is_empty());
        assert_eq!(fake.removed(), vec![run.sandbox.clone()]);
    }

    #[test]
    fn the_folders_of_the_files_are_made_as_roots_before_the_files_are_put() {
        // `Docker::put_file` places a file only in a directory that exists and is root's alone; nothing else makes
        // `/tmp/evidence`, where the evidence check finds its pictures.
        let (_dir, store) = new_store();
        let issue = key();
        let files = vec![
            ("/tmp/evidence/1.png".to_string(), b"PNG".to_vec()),
            ("/tmp/evidence/2.png".to_string(), b"PNG".to_vec()),
            ("/tmp/other/a.txt".to_string(), b"x".to_vec()),
        ];
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &files));
        assert_eq!(run.outcome, Outcome::Succeeded);
        let calls = fake.calls();
        let mkdirs: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| matches!(c, Call::Exec { user: ExecUser::Root, argv, .. } if argv[0] == "mkdir" && argv.contains(&"0755".to_string())))
            .map(|(i, _)| i)
            .collect();
        let made: Vec<&Call> = mkdirs.iter().map(|&i| &calls[i]).collect();
        let mkdir = |dir: &str| Call::Exec {
            name: run.sandbox.clone(),
            user: ExecUser::Root,
            env: vec![],
            workdir: None,
            argv: ["mkdir", "-p", "-m", "0755", "--", dir].map(String::from).to_vec(),
        };
        // Once per folder, as root (root's alone, readable by the station's user), before the first file is put.
        assert_eq!(made, [&mkdir("/tmp/evidence"), &mkdir("/tmp/other")]);
        let first_put = calls.iter().position(|c| matches!(c, Call::Put { .. })).unwrap();
        assert!(mkdirs.iter().all(|&i| i < first_put), "{calls:?}");
        // The index of the first folder's `mkdir` among the root commands, for the failing run below.
        let at = calls[..mkdirs[0]].iter().filter(|c| matches!(c, Call::Exec { user: ExecUser::Root, argv, .. } if argv[0] != "pkill")).count();
        // No files, no folder.
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        run_job(&fake, &store, &cfg(), &writer_job(&issue, &[]));
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Exec { argv, .. } if argv.contains(&"0755".to_string()))));
        // A folder that cannot be made fails the run before any file is put.
        let mut fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        fake.setup_fails_at = Some((at, 1));
        let run = run_job(&fake, &store, &cfg(), &writer_job(&issue, &files));
        assert!(reason(&run).contains("could not be placed"), "{}", reason(&run));
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Put { .. })));
    }

    #[test]
    fn per_station_model_and_timeout_are_used() {
        let (_dir, store) = new_store();
        let issue = key();
        let mut config = cfg();
        config.per_station.insert(
            "merge".to_string(),
            crate::config::StationOverride { model: Some("claude-opus-5".into()), memory: Some("8g".into()), timeout_seconds: Some(3600) },
        );
        let answer = r#"{"outcome":"rerun","commits":[],"reason":"the log line"}"#;
        let fake = Fake::answering(done(stream(answer, "[]", false, "ok")));
        let job = StationJob {
            station: Station::Merge,
            schema: Some(crate::implement::answers::MERGE_STATION_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            ..job(&issue, NONE)
        };
        let run = run_job(&fake, &store, &config, &job);
        assert_eq!(run.outcome, Outcome::Succeeded, "{run:?}");
        let argv = execs_of(&fake, ExecUser::Uid(2001)).remove(0);
        assert_eq!(&argv[..2], ["timeout", "3660"]);
        let at = argv.iter().position(|a| a == "--model").unwrap();
        assert_eq!(argv[at + 1], "claude-opus-5");
        assert!(matches!(fake.calls().first(), Some(Call::Create(spec)) if spec.memory == "8g"));
        assert_eq!(store.attempts().last().unwrap().model.as_deref(), Some("claude-sonnet-5-5"), "the model the run reported is the row's");
        // Another station keeps the shared settings.
        let fake = Fake::answering(done(stream(&writer_done(), "[]", false, "ok")));
        run_job(&fake, &store, &config, &StationJob { export_from: None, ..writer_job(&issue, &[]) });
        let argv = execs_of(&fake, ExecUser::Uid(2001)).remove(0);
        assert_eq!(&argv[..2], ["timeout", "960"]);
    }

    #[test]
    fn a_reviewer_reply_with_a_repeated_key_is_an_invalid_result_and_a_plain_one_passes() {
        let (_dir, store) = new_store();
        let issue = key();
        let job = StationJob { station: Station::Reviewer, schema: Some(crate::implement::answers::REVIEWER_SCHEMA), ..job(&issue, NONE) };
        let reply = |tail: &str| format!(r#"{{"verdict":"pass","findings":[],"testNotes":"","changesStoredData":false{tail}}}"#);
        // A Value keeps only the last `changesStoredData`; the raw text shows two.
        let structured = r#"{"verdict":"pass","findings":[],"testNotes":"","changesStoredData":true}"#;
        let fake = Fake::answering(done(stream(structured, "[]", false, &reply(r#","changesStoredData":true"#))));
        let run = run_job(&fake, &store, &cfg(), &job);
        assert!(reason(&run).starts_with("invalid result:") && reason(&run).contains("more than once"), "{}", reason(&run));
        assert_eq!(store.attempts().last().unwrap().detail, "invalid result: changesStoredData (boolean)");
        // The same reply written once passes.
        let once = reply("");
        let fake = Fake::answering(done(stream(&once, "[]", false, &once)));
        assert_eq!(run_job(&fake, &store, &cfg(), &job).outcome, Outcome::Succeeded);
        // No text, only the structured result: that is what there is to check.
        let fake = Fake::answering(done(stream(&once, "[]", false, "")));
        assert_eq!(run_job(&fake, &store, &cfg(), &job).outcome, Outcome::Succeeded);
        // Text that says something else than the structured result is refused.
        let fake = Fake::answering(done(stream(&once, "[]", false, &reply("").replace("false", "true"))));
        assert!(reason(&run_job(&fake, &store, &cfg(), &job)).contains("differ"));
        // A review station reads and does not write: it has no workspace to export from.
        assert!(fake.calls().iter().all(|c| !matches!(c, Call::Get { .. })));
    }

    #[test]
    fn every_station_that_runs_has_the_validator_of_its_answer() {
        let ok = |station, text: &str| validator(station, StationMode::Default).expect("a validator")(&serde_json::from_str(text).unwrap(), Some(text));
        let ok_in = |station, mode, text: &str| validator(station, mode).expect("a validator")(&serde_json::from_str(text).unwrap(), Some(text));
        assert!(ok(Station::Writer, &writer_done()).is_ok());
        assert!(ok(Station::Writer, r#"{"question":"q"}"#).is_ok());
        assert!(ok(Station::TestWriter, &format!(r#"{{"head":"{HEAD}","tests":[],"bugs":[],"notes":""}}"#)).is_ok());
        assert!(ok(Station::EvidenceCheck, r#"{"verdict":"pass","gaps":[],"proof":[{"behaviour":"b","steps":[1]}]}"#).is_ok());
        assert!(ok(Station::Merge, r#"{"outcome":"stop","commits":[],"reason":"r"}"#).is_ok());
        assert!(ok(Station::Merge, r#"{"outcome":"fixed","commits":[],"reason":""}"#).is_err());
        assert!(ok(Station::Reviewer, r#"{"verdict":"pass"}"#).is_err());

        // The feature stations: each takes its own answer only.
        assert!(ok(Station::Feature, r#"{"questions":["Who?"]}"#).is_ok());
        assert!(ok(Station::Feature, r#"{"questions":["Who?"],"ready":true}"#).is_err());
        assert!(ok(Station::Feature, r#"{"verdict":"pass","findings":[]}"#).is_err());
        assert!(ok(Station::FeatureReview, r#"{"verdict":"pass","findings":[]}"#).is_ok());
        assert!(ok(Station::FeatureReview, r#"{"verdict":"findings","findings":[]}"#).is_err());
        assert!(ok(Station::FeatureReview, r#"{"ready":true}"#).is_err());
        let task = r#"{"title":"t","description":"d","acceptance":"a","independence":"i"}"#;
        assert!(ok(Station::Breakdown, &format!(r#"{{"tasks":[{task}]}}"#)).is_ok());
        assert!(ok(Station::Breakdown, r#"{"tasks":[]}"#).is_err());
        assert!(ok(Station::Breakdown, r#"{"ready":true}"#).is_err());

        // The implementer: a done object or a dispute, nothing else.
        let done = format!(r#"{{"head":"{HEAD}","commits":["{HEAD} Make it pass"],"checks":"ok","notes":""}}"#);
        let dispute = r#"{"dispute":{"test":"t","asserts":"a","why":"w","should":"s"}}"#;
        assert!(ok(Station::Implement, &done).is_ok());
        assert!(ok(Station::Implement, dispute).is_ok());
        assert!(ok(Station::Implement, &format!(r#"{{"head":"{HEAD}","commits":[],"checks":"ok","notes":""}}"#)).is_err(), "no commit");
        assert!(ok(Station::Implement, r#"{"question":"q"}"#).is_err(), "a question is the red test-writer's form");
        assert!(ok(Station::Implement, &format!(r#"{{"head":"{HEAD}","tests":["t"],"stubs":[],"red":"{HEAD}","notes":""}}"#)).is_err());

        // The product owner: the verdict's shape.
        let cannot = format!(r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"the app did not start"}}"#);
        assert!(ok(Station::ProductOwner, &cannot).is_ok());
        assert!(ok(Station::ProductOwner, &format!(r#"{{"verdict":"accept","head":"{HEAD}"}}"#)).is_err(), "an accept needs its criteria");
        assert!(ok(Station::ProductOwner, &format!(r#"{{"verdict":"maybe","head":"{HEAD}"}}"#)).is_err());
        assert!(ok(Station::ProductOwner, &format!(r#"{{"verdict":"cannot-judge","head":"{HEAD}"}}"#)).is_err(), "cannot-judge needs a reason");

        // The test-writer in red mode takes the red answer, and only that; its default mode is unchanged.
        let red = format!(r#"{{"red":"{HEAD}","tests":["t"],"stubs":[],"notes":""}}"#);
        assert!(ok_in(Station::TestWriter, StationMode::Red, &red).is_ok());
        assert!(ok_in(Station::TestWriter, StationMode::Red, r#"{"question":"q"}"#).is_ok());
        assert!(ok_in(Station::TestWriter, StationMode::Red, &format!(r#"{{"red":"{HEAD}","tests":[],"stubs":[],"notes":""}}"#)).is_err(), "red needs tests");
        assert!(ok_in(Station::TestWriter, StationMode::Red, &format!(r#"{{"head":"{HEAD}","tests":[],"bugs":[],"notes":""}}"#)).is_err());
        assert!(ok_in(Station::TestWriter, StationMode::Default, &red).is_err(), "the default mode does not take a red answer");
        // The mode changes the test-writer's check only.
        assert!(ok_in(Station::Writer, StationMode::Red, &writer_done()).is_ok());
    }

    #[test]
    fn the_feature_stations_have_a_validator_and_no_fixed_code_schema() {
        // The feature stations' callers name their schema; `code_schema` leaves them to it, so any is not checked there.
        for station in [Station::Feature, Station::FeatureReview, Station::Breakdown] {
            assert_eq!(code_schema(station, StationMode::Default), None, "{station:?}");
            assert_eq!(code_schema(station, StationMode::Red), None, "{station:?}");
            assert!(validator(station, StationMode::Default).is_some(), "{station:?}");
        }
    }

    #[test]
    fn a_job_without_mode_still_parses_as_default() {
        assert_eq!(StationMode::default(), StationMode::Default);
        let issue = key();
        assert_eq!(job(&issue, NONE).mode, StationMode::Default);
    }

    #[test]
    fn the_schema_goes_with_the_station_and_mode_or_the_job_is_refused() {
        use crate::implement::{
            accept_verdict::OWNER_SCHEMA,
            code_answers::{IMPLEMENT_SCHEMA, RED_TEST_WRITER_SCHEMA},
        };
        assert_eq!(code_schema(Station::Implement, StationMode::Default), Some(IMPLEMENT_SCHEMA));
        assert_eq!(code_schema(Station::ProductOwner, StationMode::Default), Some(OWNER_SCHEMA));
        assert_eq!(code_schema(Station::TestWriter, StationMode::Red), Some(RED_TEST_WRITER_SCHEMA));
        assert_eq!(code_schema(Station::TestWriter, StationMode::Default), None);
        assert_eq!(code_schema(Station::Writer, StationMode::Red), None);
        let (_dir, store) = new_store();
        let issue = key();
        for (station, mode, wrong) in [
            (Station::Implement, StationMode::Default, Some(OWNER_SCHEMA)),
            (Station::ProductOwner, StationMode::Default, None),
            (Station::TestWriter, StationMode::Red, Some(crate::implement::answers::TEST_WRITER_SCHEMA)),
        ] {
            let fake = Fake::answering(done(stream(VALID, "[]", false, "ok")));
            let job = StationJob { station, mode, schema: wrong, workspace: Some(Path::new(WORKSPACE)), ..job(&issue, NONE) };
            let run = run_station(&fake, &store, &cfg(), &job, &|| 1);
            assert!(reason(&run).contains("schema"), "{station:?}: {}", reason(&run));
            assert!(fake.calls().is_empty());
        }
    }

    const FAULT_MARKER: &str = "FAULT-SECRET-91bc";

    #[test]
    fn test_writer_job_text_has_no_fault_section() {
        let faults = format!("## Faults\n\n{FAULT_MARKER}\n```json\n[{{\"file\":\"a.rs\",\"fault\":\"{FAULT_MARKER}\"}}]\n```\n");
        let plans = [
            format!("## Change\nc\n\n## Tests\nt\n\n{faults}\n## Release\npatch\n\n## Out of scope\nnone\n"),
            format!("## Change\nc\n\n## Tests\nt\n\n## Release\npatch\n\n{faults}"),
            format!("## Change\nc\n\n## faults\n{FAULT_MARKER}\n\n## Release\npatch\n"),
            format!("{faults}\n## Change\nc\n"),
            "## Change\nc\n\n## Tests\nt\n".to_string(),
        ];
        // The full report is not a parameter at all: the signature is the guard, so nothing here pretends to test it.
        let brief = "tests: 3".to_string();
        let issue = key();
        for plan in &plans {
            let job = test_writer_job(&issue, plan, &brief, "finding: one", "AGENT", Path::new(WORKSPACE), BASE, 1000, NONE).expect("a job");
            let StationJob { station, issue_block, files, workspace, export_from, .. } = job.job();
            assert_eq!(station, Station::TestWriter);
            assert!(files.is_empty() && workspace == Some(Path::new(WORKSPACE)) && export_from.as_deref() == Some(BASE));
            for secret in ["## Faults", "## faults", FAULT_MARKER] {
                assert!(!issue_block.contains(secret), "{secret} in {issue_block}");
            }
            let prompt = crate::sandbox::claude_cmd::station_prompt("AGENT", issue_block, &crate::sandbox::claude_cmd::allowed_tools(station, &cfg()));
            let argv = build(station, &prompt, None, &cfg(), "CLM-12", "0123456789abcdef0123456789abcdef").unwrap().argv.join(" ");
            for secret in ["## Faults", FAULT_MARKER] {
                assert!(!argv.contains(secret), "{secret}");
            }
            // What is wanted stays: the plan's other sections, the brief report and the findings.
            assert!(issue_block.contains("## Change") && issue_block.contains("tests: 3") && issue_block.contains("finding: one"));
        }
        // A Faults heading the section cut cannot reach (inside a fence) is not guessed at: the job is refused.
        let fenced = "## Change\nc\n\n## Tests\n```\n## Faults\nx\n```\n";
        let err = test_writer_job(&issue, fenced, &brief, "", "AGENT", Path::new(WORKSPACE), BASE, 1000, NONE).err().expect("refused");
        assert!(err.contains("Faults"), "{err}");
    }

    #[test]
    fn the_fault_cut_holds_against_heading_and_line_ending_variants() {
        let issue = key();
        let m = FAULT_MARKER;
        let fenced = format!("```json\n[\"{m}\"]\n```\n");
        let crlf = |text: String| text.replace('\n', "\r\n");
        // (plan, whether the job is refused). Every plan that gives a job must show neither the heading nor the fault text.
        let cases: Vec<(String, bool)> = vec![
            (format!("## Change\nc\n\n## Faults   \n{m}\n\n## Release\npatch\n"), false),
            (format!("## Change\nc\n\n##  Faults\t\n{m}\n\n## Release\npatch\n"), false),
            (crlf(format!("## Change\nc\n\n## Faults\n{m}\n{fenced}\n## Release\npatch\n")), false),
            (format!("## Change\nc\n\n## Faults\n{m}"), false),
            ("## Change\nc\n\n## Faults".to_string(), false),
            ("## Change\nc\n\n## Faults\n".to_string(), false),
            (format!("## Change\nc\n\n## Faults\n{fenced}\n## Release\npatch\n"), false),
            (format!("## Change\nc\n\n## Faults\n```json\n[\"{m}\"]\n\n## Release\npatch\n"), false),
            (format!("## Change\nc\n\n## Faults\n{m}\n\n## Tests\nt\n\n## Faults\n{m}-again\n\n## Release\npatch\n"), false),
            (format!("## Change\nc\n\n## Tests\n```\nunclosed\n\n## Faults\n{m}\n"), true),
            (format!("## Change\nc\n\n### Faults\n{m}\n"), true),
        ];
        for (plan, refused) in &cases {
            let made = test_writer_job(&issue, plan, "tests: 3", "finding", "AGENT", Path::new(WORKSPACE), BASE, 1000, NONE);
            let job = match (made, refused) {
                (Err(err), true) => {
                    assert!(err.contains("Faults"), "{plan:?}: {err}");
                    continue;
                }
                (Ok(job), false) => job,
                (other, _) => panic!("{plan:?}: refused = {refused}, got {:?}", other.map(|_| ()).err()),
            };
            let StationJob { station, issue_block, .. } = job.job();
            let prompt = crate::sandbox::claude_cmd::station_prompt("AGENT", issue_block, &crate::sandbox::claude_cmd::allowed_tools(station, &cfg()));
            let argv = build(station, &prompt, None, &cfg(), "CLM-12", "0123456789abcdef0123456789abcdef").unwrap().argv.join(" ");
            for text in [issue_block, prompt.as_str(), argv.as_str()] {
                assert!(!text.to_lowercase().contains("## faults") && !text.contains(m), "{plan:?} leaks into {text:?}");
            }
            assert!(issue_block.contains("## Change"), "{plan:?}");
        }
    }

    /// The recording of what a station's agent does.
    mod recording {
        use std::cell::Cell;

        use kiln_core::sandbox::Watch;
        use rusqlite::Connection;

        use super::*;
        use crate::sandbox::SandboxSpec;

        /// What the agent's command does with its watcher while it runs.
        type Script<'a> = Box<dyn Fn(&mut dyn Watch) + 'a>;

        /// The fake, whose agent command drives the watcher itself; it answers as the fake does.
        struct Live<'a> {
            fake: Fake,
            script: Script<'a>,
        }

        impl Sandbox for Live<'_> {
            fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
                self.fake.create(spec)
            }
            fn exec(
                &self,
                name: &str,
                user: ExecUser,
                env: &[(String, String)],
                workdir: Option<&str>,
                argv: &[String],
                timeout: Duration,
            ) -> Result<ExecOutput, SandboxError> {
                self.fake.exec(name, user, env, workdir, argv, timeout)
            }
            fn exec_watched(
                &self,
                name: &str,
                user: ExecUser,
                env: &[(String, String)],
                workdir: Option<&str>,
                argv: &[String],
                timeout: Duration,
                watch: &mut dyn Watch,
            ) -> Result<ExecOutput, SandboxError> {
                assert_eq!(argv[0], "timeout", "only the agent's command is watched");
                (self.script)(watch);
                self.fake.exec(name, user, env, workdir, argv, timeout)
            }
            fn remove(&self, name: &str) -> Result<(), SandboxError> {
                self.fake.remove(name)
            }
            fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
                self.fake.list_named(prefix)
            }
            fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
                self.fake.put_file(name, dest, bytes)
            }
            fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
                self.fake.get_file(name, src, max)
            }
        }

        fn read(path: &str) -> String {
            tool_line("Read", &json!({ "file_path": path }))
        }

        fn answer() -> String {
            stream(VALID, "[]", false, "ok")
        }

        fn run_live(store: &Store, output: Result<ExecOutput, SandboxError>, now: &dyn Fn() -> i64, script: impl Fn(&mut dyn Watch)) -> StationRun {
            let issue = key();
            let live = Live { fake: Fake::answering(output), script: Box::new(script) };
            run_station(&live, store, &cfg(), &job(&issue, NONE), now)
        }

        fn other(dir: &tempfile::TempDir) -> Connection {
            Connection::open(dir.path().join("t.db")).unwrap()
        }

        fn texts(db: &Connection) -> Vec<String> {
            let mut statement = db.prepare("SELECT text FROM station_actions ORDER BY seq").unwrap();
            statement.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        }

        fn number(db: &Connection, sql: &str) -> i64 {
            db.query_row(sql, [], |r| r.get(0)).unwrap()
        }

        #[test]
        fn actions_are_stored_while_the_station_runs() {
            let (dir, store) = new_store();
            let seen = RefCell::new(Vec::new());
            let run = run_live(&store, done(answer()), &|| 1000, |watch| {
                watch.line(&read("a.rs"));
                watch.tick();
                *seen.borrow_mut() = texts(&other(&dir));
            });
            assert_eq!(run.outcome, Outcome::Succeeded);
            assert_eq!(*seen.borrow(), ["a.rs"]);
            let feed: (String, String, String, i64, i64) = other(&dir)
                .query_row("SELECT repo, issue, station, run_started_at, last_action_at FROM station_feeds", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap();
            assert_eq!(feed, ("o/r".into(), "CLM-12".into(), "triage".into(), 1000, 1000));
        }

        #[test]
        fn a_quiet_long_run_renews_its_lease() {
            let (dir, store) = new_store();
            let clock = Cell::new(1000);
            let seen = RefCell::new(Vec::new());
            run_live(&store, done(answer()), &|| clock.get(), |watch| {
                let lease = || {
                    let row: (i64, i64) = other(&dir).query_row("SELECT started_at, expires_at FROM station_runs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                    seen.borrow_mut().push(row);
                };
                lease();
                // Setting up the sandbox took this long: the first tick renews at once.
                clock.set(1500);
                watch.tick();
                lease();
                clock.set(1559);
                watch.tick();
                lease();
                clock.set(1561);
                watch.tick();
                lease();
            });
            // 900 seconds of timeout and 300 of slack.
            assert_eq!(*seen.borrow(), [(1000, 2200), (1000, 2700), (1000, 2700), (1000, 2761)]);
            assert_eq!(number(&other(&dir), "SELECT COUNT(*) FROM station_runs"), 0);
        }

        #[test]
        fn a_store_that_cannot_write_leaves_the_run_unchanged() {
            let (dir, store) = new_store();
            let clock = Cell::new(1000);
            let run = run_live(&store, done(answer()), &|| clock.get(), |watch| {
                let db = other(&dir);
                db.execute_batch("BEGIN IMMEDIATE").unwrap();
                watch.line(&read("a.rs"));
                watch.tick();
                db.execute_batch("ROLLBACK").unwrap();
                db.execute_batch("DROP TABLE station_actions; DROP TABLE station_feeds; DROP TABLE station_runs").unwrap();
                clock.set(1100);
                watch.line(&read("b.rs"));
                watch.tick();
            });
            assert_eq!(run.outcome, Outcome::Succeeded);
            assert_eq!(run.result.unwrap()["verdict"], "feasible");
            assert!(run.attempt_id.is_some());
        }

        #[test]
        fn a_timeout_an_interrupt_and_a_failed_answer_keep_the_feed() {
            for output in [Err(SandboxError::TimedOut), Err(SandboxError::Interrupted), done(stream("null", "[]", true, "no"))] {
                let (dir, store) = new_store();
                let run = run_live(&store, output, &|| 1000, |watch| watch.line(&read("a.rs")));
                assert_ne!(run.outcome, Outcome::Succeeded);
                assert_eq!(texts(&other(&dir)), ["a.rs"], "{run:?}");
                assert_eq!(number(&other(&dir), "SELECT withheld FROM station_feeds"), 0);
            }
        }

        #[test]
        fn a_panic_while_the_station_runs_still_stores_what_was_seen() {
            let (dir, store) = new_store();
            let run = run_live(&store, done(answer()), &|| 1000, |watch| {
                watch.line(&read("a.rs"));
                panic!("made by the test");
            });
            assert_eq!(reason(&run), "internal error while running the station");
            assert_eq!(texts(&other(&dir)), ["a.rs"]);
        }

        #[test]
        fn a_huge_write_line_stores_only_the_path() {
            let (dir, store) = new_store();
            let line = tool_line("Write", &json!({ "file_path": "big.txt", "content": "x".repeat(5 * 1024 * 1024) }));
            let run = run(&Fake::answering(done(format!("{line}\n{}", answer()))), &store, &[]);
            assert_eq!(run.outcome, Outcome::Succeeded);
            assert_eq!(texts(&other(&dir)), ["big.txt"]);
        }

        #[test]
        fn after_five_thousand_actions_the_feed_is_capped() {
            for (actions, capped) in [(5000, 0), (5001, 1)] {
                let (dir, store) = new_store();
                let lines: String = (0..actions).map(|n| read(&format!("f{n}")) + "\n").collect();
                let run = run(&Fake::answering(done(lines + &answer())), &store, &[]);
                assert_eq!(run.outcome, Outcome::Succeeded);
                let db = other(&dir);
                assert_eq!(number(&db, "SELECT COUNT(*) FROM station_actions"), 5000);
                assert_eq!(number(&db, "SELECT capped FROM station_feeds"), capped, "{actions}");
            }
        }

        #[test]
        fn the_jobs_secrets_are_masked() {
            let (dir, store) = new_store();
            let line = tool_line("Bash", &json!({ "command": "echo plain-words-secret" }));
            run(&Fake::answering(done(format!("{line}\n{}", answer()))), &store, &["plain-words-secret".to_string()]);
            let stored = texts(&other(&dir));
            assert!(stored.len() == 1 && !stored[0].contains("plain-words"), "{stored:?}");
        }
    }
}
