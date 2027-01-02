//! Kiln's configuration: the factory's `config.json` and Kiln's own TOML.

pub(crate) mod daemon;
pub(crate) mod prompts;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::daemon::{DaemonConfig, HooksConfig, parse_daemon, parse_hooks};
use kiln_core::place::{FeatureStates, PlaceConfig};
use kiln_core::provider::Station;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub name: String,
    pub tracker_project_id: String,
    pub team: String,
    pub paused: bool,
}

/// One repository of a product, with the https address the deploy loop probes for it (set only with a `[workspace]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductRepo {
    /// `owner/name`.
    pub repo: String,
    pub site: Option<String>,
    /// The repository's Sonar project, in place of `[implement.sonar] project_key` (set only with a `[workspace]`).
    pub sonar_project_key: Option<String>,
    /// In place of `[implement.sonar] pull_requests` (set only with a `[workspace]`).
    pub sonar_pull_requests: Option<bool>,
}

/// A product: one Linear team whose projects Kiln runs a loop for (found when a pass starts, see `team_projects`),
/// shipped from one or more repositories. The first repository is the product's primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductConfig {
    pub name: String,
    /// The product's Linear team.
    pub team: String,
    /// Names of the team's projects that are paused; every other project of the team runs.
    pub paused_projects: Vec<String>,
    /// The product's repositories in the order listed; never empty once loaded.
    pub repos: Vec<ProductRepo>,
}

impl ProductConfig {
    /// The first repository listed (`owner/name`).
    pub fn primary(&self) -> &str {
        self.repos.first().map_or("", |r| r.repo.as_str())
    }
}

/// The `[workspace]` section: the absolute directory that holds one checkout per repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceConfig {
    pub dir: PathBuf,
}

/// The workspace directory and every repository of every product, distinct, product order then listed order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairings {
    pub dir: PathBuf,
    pub repos: Vec<String>,
    /// The product of each of `repos`, in the same order; the first that lists a repository.
    pub products: Vec<String>,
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
    /// The factory folder of this repository: `config.json`, the station prompts and the merge scripts. Canonical, and outside
    /// every checkout, so that nothing a branch holds can change what Kiln reads or runs.
    pub factory_dir: PathBuf,
    /// The station prompts every repository shares; a file of the same name in `factory_dir`'s `agents/` replaces one.
    /// Canonical, and outside every checkout. `None`: only `factory_dir`'s are read.
    pub agents_dir: Option<PathBuf>,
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
    /// `linear.labels.bug`: the label of a bug, which `metrics` counts as a failed change; `None` when not configured.
    pub bug_label: Option<String>,
    /// `linear.labels.exploratoryRun`: the label of an exploratory run's work item; `None` when not configured.
    pub exploratory_run_label: Option<String>,
    pub projects: Vec<ProjectConfig>,
    /// The `[[products]]`: their teams' projects are added to `projects` by `team_projects::resolve`, not by `load`.
    pub products: Vec<ProductConfig>,
    /// The optional `[workspace]`; when set every product lists its repos.
    pub workspace: Option<WorkspaceConfig>,
    pub db_path: PathBuf,
    pub tracker_token_file: PathBuf,
    /// The optional `[runner]` section, checked as a whole: what only reads and reports never
    /// looks at it, so a problem here is held until a station asks for it with [`Config::runner`].
    pub runner: Result<RunnerConfig, Vec<String>>,
    /// The optional `[budget]` section, held the same way as `runner`. Its cap reaches the stations through
    /// [`RunnerConfig::max_tokens_per_work_item`]: a bad section makes `runner` a problem, so no station starts uncapped.
    pub budget: Result<BudgetConfig, Vec<String>>,
    /// The optional `[deploy]` section, held the same way as `runner`: only the deploy loop asks for it.
    pub deploy: Result<DeployConfig, Vec<String>>,
    /// The optional `[intake]` section, held the same way as `runner`: only the intake loop asks for it.
    pub intake: Result<IntakeConfig, Vec<String>>,
    /// The optional `[plan]` section, held the same way as `intake`: only the plan loop asks for it.
    pub plan: Result<PlanConfig, Vec<String>>,
    /// The optional `[ideate]` section, held the same way as `intake`: only the ideate loop asks for it.
    pub ideate: Result<IdeateConfig, Vec<String>>,
    /// The optional `[feature]` section, held the same way as `intake`: only the feature loop asks for it.
    pub feature: Result<FeatureConfig, Vec<String>>,
    /// The optional `[explore]` section, held the same way as `intake`: only the exploratory loop asks for it.
    pub explore: Result<ExploreConfig, Vec<String>>,
    /// The optional `[notify]` section, held the same way as `merge`: only the loops that notify ask for it.
    pub notify: Result<crate::notify::config::NotifyConfig, Vec<String>>,
    /// The optional `[merge]` section, held the same way as `intake`: only the merge loop asks for it.
    pub merge: Result<MergeConfig, Vec<String>>,
    /// `rounds.red`: how many times the implement loop sends a failing red gate back (0 when the key is missing, as below).
    pub rounds_red: u32,
    /// `rounds.green`: how many times the implement loop sends a failing gate back. Needed only by the implement loop:
    /// when the key is missing this is 0 and [`Config::implement`] reports it.
    pub rounds_green: u32,
    /// `rounds.review`: how many review rounds the implement loop allows (0 when the key is missing, as above).
    pub rounds_review: u32,
    /// `rounds.evidence`: how many evidence rounds the implement loop allows (0 when the key is missing, as above).
    pub rounds_evidence: u32,
    /// `github.base`, the branch pull requests target (blank when the key is missing).
    pub github_base: String,
    /// `github.evidenceBranch`, where evidence is pushed (blank when the key is missing).
    pub evidence_branch: String,
    /// `linear.team` (blank when the key is missing).
    pub linear_team: String,
    /// `linear.states.*` and the triage state (blank when a name is missing).
    pub states: StateNames,
    /// The optional `[implement]` section together with the factory keys the implement loop needs, held the same way
    /// as `merge`: only the implement loop asks for it, so a problem in either never stops the rest of the file loading.
    pub implement: Result<ImplementConfig, Vec<String>>,
    /// `[daemon]`, defaults applied. Held like `merge`: only the daemon asks, so a bad key never stops the rest of the file loading.
    pub daemon: Result<DaemonConfig, Vec<String>>,
    /// `[hooks]`, `None` when the section is absent (no receiver).
    pub hooks: Result<Option<HooksConfig>, Vec<String>>,
    /// The optional `[sandbox]` table, held like `merge`: only what starts the proxy and the sandboxes asks for it. `Ok(None)`
    /// when absent and no loop that makes sandboxes (`[implement]`, `[intake]`, `[ideate]`) is enabled; absent while one is enabled is a problem.
    pub sandbox: Result<Option<SandboxConfig>, Vec<String>>,
}

/// The Linear state names the implement loop moves issues between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateNames {
    /// `linear.states.working`.
    pub working: String,
    /// `linear.states.review`.
    pub review: String,
    /// The first of `linear.fallback`: where an issue that is not ready goes back to (the factory names no separate key).
    pub triage: String,
    /// `linear.states.done`.
    pub done: String,
}

impl Config {
    /// The product that lists this clone's repository (`self.repo`), if any.
    fn product_of_repo(&self) -> Option<&ProductConfig> {
        self.products.iter().find(|p| p.repos.iter().any(|r| r.repo.eq_ignore_ascii_case(&self.repo)))
    }

    /// Whether this clone's repository is the primary (first listed) repository of its product.
    pub fn is_primary(&self) -> bool {
        self.product_of_repo().is_some_and(|p| p.primary().eq_ignore_ascii_case(&self.repo))
    }

    /// The Linear team the ideate loop works in for this clone: its product's, else the factory's `linear.team`.
    pub fn ideate_team(&self) -> &str {
        self.product_of_repo().map_or(self.linear_team.as_str(), |p| p.team.as_str())
    }

    /// The name of the product that lists this clone's repository, else the repository.
    pub fn product_name(&self) -> &str {
        self.product_of_repo().map_or(self.repo.as_str(), |p| p.name.as_str())
    }

    /// The unit a worker serves for this clone: the name of the product that lists its repository, else the repository.
    pub fn unit(&self) -> &str {
        self.product_name()
    }

    /// The repositories of the product that lists this clone's repository, in listed order; empty when none does.
    pub fn product_repos(&self) -> Vec<String> {
        self.product_of_repo().map(|p| p.repos.iter().map(|r| r.repo.clone()).collect()).unwrap_or_default()
    }

    /// The `[daemon]` settings, defaults applied, or one problem per bad key.
    pub fn daemon(&self) -> Result<&DaemonConfig, &[String]> {
        self.daemon.as_ref().map_err(Vec::as_slice)
    }

    /// The `[hooks]` settings (`Ok(None)` when the receiver is not configured), or one problem per bad key.
    pub fn hooks(&self) -> Result<Option<&HooksConfig>, &[String]> {
        self.hooks.as_ref().map(Option::as_ref).map_err(Vec::as_slice)
    }

    /// The `[runner]` settings, or one problem per missing or bad key.
    pub fn runner(&self) -> Result<&RunnerConfig, &[String]> {
        self.runner.as_ref().map_err(Vec::as_slice)
    }

    /// The `[budget]` settings, or one problem per bad key.
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn budget(&self) -> Result<&BudgetConfig, &[String]> {
        self.budget.as_ref().map_err(Vec::as_slice)
    }

    /// The `[deploy]` settings, or one problem per bad key.
    pub fn deploy(&self) -> Result<&DeployConfig, &[String]> {
        self.deploy.as_ref().map_err(Vec::as_slice)
    }

    /// The `[intake]` settings, or one problem per missing or bad key.
    pub fn intake(&self) -> Result<&IntakeConfig, &[String]> {
        self.intake.as_ref().map_err(Vec::as_slice)
    }

    /// The `[plan]` settings, or one problem per bad key.
    pub fn plan(&self) -> Result<&PlanConfig, &[String]> {
        self.plan.as_ref().map_err(Vec::as_slice)
    }

    /// The `[ideate]` settings, or one problem per bad key.
    pub fn ideate(&self) -> Result<&IdeateConfig, &[String]> {
        self.ideate.as_ref().map_err(Vec::as_slice)
    }

    /// The `[feature]` settings, or one problem per bad key.
    pub fn feature(&self) -> Result<&FeatureConfig, &[String]> {
        self.feature.as_ref().map_err(Vec::as_slice)
    }

    /// The `[explore]` settings, or one problem per bad key.
    pub fn explore(&self) -> Result<&ExploreConfig, &[String]> {
        self.explore.as_ref().map_err(Vec::as_slice)
    }

    /// The `[merge]` settings, or one problem per bad key.
    pub fn merge(&self) -> Result<&MergeConfig, &[String]> {
        self.merge.as_ref().map_err(Vec::as_slice)
    }

    /// The `[sandbox]` settings (`Ok(None)` when not configured and not needed), or one problem per bad or missing key.
    pub fn sandbox(&self) -> Result<Option<&SandboxConfig>, &[String]> {
        self.sandbox.as_ref().map(Option::as_ref).map_err(Vec::as_slice)
    }

    /// Whether the implement loop is on. It alone prepares a pull request that is behind, red or in conflict.
    pub fn implement_on(&self) -> bool {
        self.implement().is_ok_and(|i| i.enabled)
    }

    /// The `[implement]` settings and the factory keys the loop needs, or one problem per bad or missing key.
    pub fn implement(&self) -> Result<&ImplementConfig, &[String]> {
        self.implement.as_ref().map_err(Vec::as_slice)
    }

    /// Whether Sonar analyses pull requests, so the merge paths require its check and read its findings. Only
    /// `[implement.sonar] pull_requests = false` says it does not; a section that is absent or does not load changes nothing.
    pub fn pr_analysis(&self) -> bool {
        self.implement().ok().and_then(|i| i.sonar.as_ref()).is_none_or(|s| s.pull_requests)
    }
}

/// The Docker sandboxes and the services behind them (`[sandbox]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    /// The toolchain image every sandbox runs. Default `kiln-toolchain:3`.
    pub image: String,
    /// The file holding the real API key, which only the credential proxy reads.
    pub api_key_file: PathBuf,
    /// The file holding the proxy's admin token.
    pub admin_token_file: PathBuf,
    /// The file holding the secret that protects the sandboxes' Postgres.
    pub db_secret_file: PathBuf,
    /// The directory holding the OPA policy (`kiln.rego`, `data.json`).
    pub policy_dir: PathBuf,
    /// Where the proxy keeps its usage file. Default `~/.local/share/kiln/proxy`; created by the infrastructure, not checked here.
    pub state_dir: PathBuf,
    /// The proxy's admin port on the host. Default 47830.
    pub admin_port: u16,
    /// The connections one sandbox's database role may hold. Default 20.
    pub db_connection_limit: u32,
    /// How long a statement may run in a sandbox's database, in seconds. Default 600.
    pub db_statement_timeout_secs: u32,
}

/// The implement loop's settings (`[implement]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementConfig {
    /// Whether the implement loop runs. Absent means off, so the off switch needs no key.
    pub enabled: bool,
    /// Where each issue's sandbox imports and captures are staged. Default: `implement-scratch` in `BESIDE_MAIN`, whatever the `worktrees` key says.
    pub scratch_dir: PathBuf,
    /// Where gate and capture logs are kept. Default: `implement-logs` in `BESIDE_MAIN`, whatever the `worktrees` key says.
    pub logs_dir: PathBuf,
    /// How many heavy steps (site build, tests gate, evidence capture builds) run at once.
    pub heavy_limit: u32,
    /// How long the docs gate may run, in minutes.
    pub gate_docs_timeout_min: u32,
    /// How long the tests gate may run, in minutes.
    pub gate_tests_timeout_min: u32,
    /// How long each pre-implement hook (`.kiln/hooks/pre-implement.d/*` of the main checkout) may run, in minutes.
    pub pre_implement_timeout_min: u32,
    /// The most a station's commit bundle may add, in bytes.
    pub max_import_bytes: u64,
    /// Where to read SonarCloud's findings. Required while the loop is enabled (a live pass refuses without it: the merge station reads
    /// Sonar for the PR's head); a dry run needs none.
    pub sonar: Option<SonarConfig>,
    /// The sandbox the gates run in. Required while the loop is enabled (a live pass refuses without it: the code flow's gates
    /// run branch code, which only the sandbox may); a dry run needs none.
    pub gate_sandbox: Option<GateSandboxConfig>,
}

/// The sandbox the code flow's gates run in (`[implement.gate_sandbox]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSandboxConfig {
    /// CPUs the gate sandbox gets.
    pub cpus: u32,
    /// Its memory, as `docker --memory` takes it (`8g`).
    pub memory: String,
    /// How long the red gate may run, in minutes.
    pub red_timeout_min: u32,
    /// How long the green gate may run, in minutes.
    pub green_timeout_min: u32,
    /// How long a run of the app (the product owner's, the evidence capture's) may take, in minutes.
    pub app_timeout_min: u32,
    /// The trusted script that provisions the sandbox once its network is closed (an absolute path).
    pub provision_script: PathBuf,
    /// The network tiles the app's tests read (an absolute path).
    pub tiles_dir: PathBuf,
    /// The registry hosts (`index.crates.io`, no scheme or path) the sandbox may reach over https while it fetches, and only then.
    pub registries: Vec<String>,
}

/// Where the implement loop reads SonarCloud (`[implement.sonar]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SonarConfig {
    /// The Sonar host. Default `https://sonarcloud.io`, the one `merge.md` calls.
    pub base_url: String,
    /// The project's key (`componentKeys` and `projectKey` in the calls). No default: it is the operator's.
    pub project_key: String,
    /// A file holding a Sonar token, if the host needs one. The calls `merge.md` makes are unauthenticated GETs, so it is optional.
    pub token_file: Option<PathBuf>,
    /// Whether Sonar analyses pull requests (`pull_requests`, default true).
    pub pull_requests: bool,
}

/// The merge loop's settings (`[merge]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConfig {
    /// Whether the merge loop runs. Absent means off, so the off switch needs no key.
    pub enabled: bool,
    /// The integration worktree (the runbook's `<W>`). Default: `integration` in `BESIDE_MAIN`, whatever the `worktrees` key says.
    pub integration_dir: PathBuf,
    /// How long the batch's test run may take, in minutes. Default 180.
    pub test_timeout_minutes: u32,
    /// The most runs of CI a search for the work item that breaks CI may spend, over the whole search. Default 3.
    pub bisect_max_runs: u32,
}

/// The deploy loop's settings (`[deploy]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployConfig {
    /// Whether the deploy loop may act. Absent means off, so the off switch needs no key.
    pub enabled: bool,
    /// How long after a merge its deploy may take to appear and finish, in minutes. Default 120.
    pub timeout_minutes: u32,
    /// Whether a failed deploy files an Urgent fix work item and a Done fix closes its batch. Default true; false is the off
    /// switch, and a failed deploy is handed back as before.
    pub file_fix: bool,
}

/// The intake loop's settings (`[intake]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeConfig {
    /// Whether the intake loop runs. Absent means off, so the off switch needs no key.
    pub enabled: bool,
}

/// The plan loop's settings (`[plan]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanConfig {
    /// Whether the plan loop runs. Absent means off, as for intake: the two are switched apart.
    pub enabled: bool,
    /// Milliseconds since the Unix epoch: a plan posted at or after this time waits for a person's approval before the
    /// implement loop builds it. Absent means no plan needs approval.
    pub require_approval_from: Option<i64>,
}

/// The ideate loop's settings (`[ideate]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdeateConfig {
    /// Whether the ideate loop runs. Absent means off.
    pub enabled: bool,
    /// How many proposals may wait in `Proposed` before the loop stops adding more. Default 5.
    pub max_open: u32,
    /// How many hours pass between the daemon's ideate passes. Default 24.
    pub interval_hours: u32,
    /// `linear.proposed` of the factory's configuration: the state proposals are created in.
    pub proposed_state: String,
}

/// The feature loop's settings (`[feature]` in Kiln's TOML). The five statuses it needs are `linear.states.ideating` and
/// the four after it, read into [`PlaceConfig::feature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureConfig {
    /// Whether the feature loop runs. Absent means off.
    pub enabled: bool,
    /// How many rounds of questions a request may have, from the person's last release, before it is handed back. Default 3.
    pub question_rounds: u32,
    /// How many reviews a PRD, a specification or a breakdown may have, counted the same way, before it is handed back. Default 3.
    pub review_rounds: u32,
    /// How many feature work items one pass takes a step on. Default 3.
    pub max_per_pass: u32,
    /// The most tasks one specification may be broken into. Default 10.
    pub max_tasks: u32,
    /// The longest record, in characters, Kiln posts; a longer draft hands the item back. Default 30000.
    pub max_record_chars: usize,
}

/// The exploratory loop's settings (`[explore]` in Kiln's TOML). While it is enabled `linear.states.bugReview` and the labels
/// `linear.labels.exploratoryRun` and `linear.labels.bug` must be set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExploreConfig {
    /// Whether the exploratory loop runs. Absent means off.
    pub enabled: bool,
    /// A run is due when no run item was created in this many hours. Default 24.
    pub interval_hours: u32,
    /// The most turns the explore station may take. Default 60.
    pub max_turns: u32,
    /// The most wall-clock minutes the explore station may take. Default 30.
    pub max_minutes: u32,
    /// The most minutes the crawl may take. Default 10.
    pub crawl_minutes: u32,
    /// The most candidate bugs one run takes from the station. Default 10.
    pub max_candidates: u32,
    /// The most bugs one run files. Default 5.
    pub max_bugs: u32,
    /// Runs that fail in a row before the loop pauses itself. Default 3.
    pub max_failed_runs: u32,
    /// The most known bug items one run reads; over it nothing starts. Default 300.
    pub known_items_max: u32,
}

/// How a station's Claude run is built and bounded (`[runner]` in Kiln's TOML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerConfig {
    /// The Claude model, passed as `--model`. No default: the choice is the operator's.
    pub model: String,
    /// CPUs for a station's sandbox.
    pub cpus: u32,
    /// Memory for a station's sandbox, as `docker --memory` takes it (for example `4g`).
    pub memory: String,
    /// How long a station may run before it is killed.
    pub timeout_seconds: u64,
    /// The repository a station's sandbox clones. The operator's, or with a `[workspace]` the repository's own `source`
    /// folder.
    pub source_repo: PathBuf,
    /// The git remote the coordinator's disposable clone (`source_repo`) fetches. The operator's, or with a `[workspace]`
    /// the repository's GitHub address.
    pub source_remote: String,
    /// The numeric uid a station's Claude runs as inside the sandbox.
    pub restricted_uid: u32,
    /// `--allowedTools` for a station that only reads: in headless mode a tool outside this list is denied.
    pub claude_allowed_tools: Vec<String>,
    /// Settings that differ for one station (`[runner.stations.<station>]`), keyed by [`station_key`].
    pub per_station: BTreeMap<String, StationOverride>,
    /// `[budget] max_tokens_per_work_item`: the most tokens a work item may have spent before a station starts for it. `None`
    /// is no cap, and then nothing reads the count.
    pub max_tokens_per_work_item: Option<u64>,
}

/// What a work item may spend (`[budget]` in Kiln's TOML).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BudgetConfig {
    /// The most tokens a work item may have spent, over its whole life, before a station starts for it. `None` (the default) is no cap.
    pub max_tokens_per_work_item: Option<u64>,
}

/// What one station changes in the shared `[runner]` settings; a key left out keeps the shared value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StationOverride {
    pub model: Option<String>,
    pub memory: Option<String>,
    pub timeout_seconds: Option<u64>,
}

impl RunnerConfig {
    /// The settings for one station: the shared values with that station's override on top.
    pub fn for_station(&self, station: Station) -> RunnerConfig {
        let mut config = self.clone();
        if let Some(o) = self.per_station.get(station_key(station)) {
            if let Some(model) = &o.model {
                config.model = model.clone();
            }
            if let Some(memory) = &o.memory {
                config.memory = memory.clone();
            }
            if let Some(timeout) = o.timeout_seconds {
                config.timeout_seconds = timeout;
            }
        }
        config
    }
}

const STATIONS: [Station; 17] = [
    Station::Triage,
    Station::Planner,
    Station::TestWriter,
    Station::Implement,
    Station::Writer,
    Station::Reviewer,
    Station::Capture,
    Station::EvidenceCheck,
    Station::Merge,
    Station::ProductOwner,
    Station::Ideate,
    Station::Walkthrough,
    Station::Feature,
    Station::FeatureReview,
    Station::Breakdown,
    Station::Explore,
    Station::Dedupe,
];

/// The name a station goes by in `[runner.stations.<name>]`.
pub fn station_key(station: Station) -> &'static str {
    match station {
        Station::Triage => "triage",
        Station::Planner => "planner",
        Station::TestWriter => "test_writer",
        Station::Implement => "implement",
        Station::Writer => "writer",
        Station::Reviewer => "reviewer",
        Station::Capture => "capture",
        Station::EvidenceCheck => "evidence_check",
        Station::Merge => "merge",
        Station::ProductOwner => "product_owner",
        Station::Ideate => "ideate",
        Station::Walkthrough => "walkthrough",
        Station::Feature => "feature",
        Station::FeatureReview => "feature_review",
        Station::Breakdown => "breakdown",
        Station::Explore => "explore",
        Station::Dedupe => "dedupe",
    }
}

/// `4g`, `512m`: a whole number above 0 and a unit, as `docker --memory` takes it.
fn valid_memory(m: &str) -> bool {
    m.len() > 1 && m[..m.len() - 1].bytes().all(|b| b.is_ascii_digit()) && m.ends_with(['m', 'g']) && !m.starts_with('0')
}

/// Reads `[runner.stations.*]`: one problem per unknown station, unknown key or bad value.
fn parse_stations(table: &toml::Table, problems: &mut Vec<String>) -> BTreeMap<String, StationOverride> {
    let mut out = BTreeMap::new();
    let stations = match table.get("stations") {
        None => return out,
        Some(toml::Value::Table(t)) => t,
        Some(_) => {
            problems.push("runner.stations must be a table".to_string());
            return out;
        }
    };
    for (name, value) in stations {
        let path = format!("runner.stations.{name}");
        if !STATIONS.iter().any(|s| station_key(*s) == name) {
            problems.push(format!("{path} is not a station"));
            continue;
        }
        let toml::Value::Table(t) = value else {
            problems.push(format!("{path} must be a table"));
            continue;
        };
        let mut o = StationOverride { model: None, memory: None, timeout_seconds: None };
        for (key, v) in t {
            match (key.as_str(), v) {
                ("model", toml::Value::String(s)) if !s.trim().is_empty() => o.model = Some(s.clone()),
                ("model", _) => problems.push(format!("{path}.model must be a text that is not blank")),
                ("memory", toml::Value::String(s)) if valid_memory(s) => o.memory = Some(s.clone()),
                ("memory", _) => problems.push(format!("{path}.memory must be a whole number followed by m or g, such as 4g")),
                ("timeout_seconds", toml::Value::Integer(n)) if *n > 0 => o.timeout_seconds = Some(*n as u64),
                ("timeout_seconds", _) => problems.push(format!("{path}.timeout_seconds must be a whole number from 1 to {}", i64::MAX)),
                _ => problems.push(format!("{path}.{key} is not a setting")),
            }
        }
        out.insert(name.clone(), o);
    }
    out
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
    /// The factory folder of the one repository; with a `[workspace]` each `[[products.repos]]` names its own.
    factory_dir: Option<String>,
    /// The shared station prompts, one folder for every repository.
    agents_dir: Option<String>,
    allowed_authors: Option<Vec<String>>,
    db_path: Option<PathBuf>,
    tracker_token_file: Option<PathBuf>,
    /// The old name of `tracker_token_file`, still read.
    linear_token_file: Option<PathBuf>,
    runner: Option<toml::Value>,
    budget: Option<toml::Value>,
    deploy: Option<toml::Value>,
    intake: Option<toml::Value>,
    plan: Option<toml::Value>,
    ideate: Option<toml::Value>,
    feature: Option<toml::Value>,
    explore: Option<toml::Value>,
    notify: Option<toml::Value>,
    merge: Option<toml::Value>,
    implement: Option<toml::Value>,
    daemon: Option<toml::Value>,
    hooks: Option<toml::Value>,
    sandbox: Option<toml::Value>,
    #[serde(default)]
    projects: Vec<RawProject>,
    #[serde(default)]
    products: Vec<RawProduct>,
    /// Only to refuse the old `[[teams]]`.
    teams: Option<toml::Value>,
    workspace: Option<RawWorkspace>,
}

#[derive(Deserialize)]
struct RawWorkspace {
    dir: Option<String>,
    /// Only to refuse it here: `agents_dir` is top-level.
    agents_dir: Option<toml::Value>,
}

#[derive(Deserialize)]
struct RawProduct {
    name: Option<String>,
    team: Option<String>,
    #[serde(default)]
    paused_projects: Vec<String>,
    #[serde(default)]
    repos: Vec<RawProductRepo>,
    /// Only to refuse it here: `agents_dir` is top-level.
    agents_dir: Option<toml::Value>,
}

#[derive(Deserialize)]
struct RawProductRepo {
    /// Only to refuse it here: `agents_dir` is top-level.
    agents_dir: Option<toml::Value>,
    repo: Option<String>,
    site: Option<String>,
    factory_dir: Option<String>,
    sonar_project_key: Option<String>,
    sonar_pull_requests: Option<bool>,
}

#[derive(Deserialize)]
struct RawProject {
    name: Option<String>,
    tracker_project_id: Option<String>,
    /// The old name of `tracker_project_id`, still read.
    linear_project_id: Option<String>,
    team: Option<String>,
    #[serde(default)]
    paused: bool,
}

/// A key read under its new name or its old one. Both at once is a problem, and the new name's value is kept.
/// `prefix` places the key (`projects[1].`, `hooks.`) in the problem.
pub(crate) fn renamed<T>(new: Option<T>, old: Option<T>, prefix: &str, new_name: &str, old_name: &str, problems: &mut Vec<String>) -> Option<T> {
    match (new, old) {
        (Some(new), Some(_)) => {
            problems.push(format!("{prefix}{new_name} and {prefix}{old_name} are both set; keep {new_name}"));
            Some(new)
        }
        (new, old) => new.or(old),
    }
}

/// Whether a git remote address carries a credential, which anyone who can read the repository's `.git/config` would
/// then have. The one rule for `runner.source_remote` and for the remotes of every repository a sandbox mounts:
/// - `scheme://userinfo@host/...`: any userinfo at all, even a user name alone, since a token is often put there as the
///   user name (`https://<token>@host`, `https://:<token>@host`). The exception is `ssh://`, `git+ssh://` and
///   `ssh+git://`, where a user name without a password (`ssh://git@host/...`, with no `:` or `%` in it) is how the
///   address names the SSH user. Only a valid scheme before `://` makes the address a URL.
/// - scp-like `user@host:path`: a password (`user:password@host:path`); `git@host:path` carries none.
/// - A local path carries none. An `@` after the authority (in the path) is not userinfo.
pub(crate) fn remote_carries_credentials(address: &str) -> bool {
    if let Some((scheme, rest)) = address.split_once("://").filter(|(scheme, _)| is_url_scheme(scheme)) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let Some((userinfo, _host)) = authority.rsplit_once('@') else {
            return false;
        };
        let ssh = ["ssh", "git+ssh", "ssh+git"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
        // `%` may encode a `:` (`git%3Atoken`): an SSH user name with one is refused as a password.
        return !ssh || userinfo.contains([':', '%']);
    }
    address.split_once('@').is_some_and(|(user, _)| user.contains(':') && !user.contains('/'))
}

/// A URL scheme (RFC 3986): a letter, then letters, digits, `+`, `-` and `.`. Anything else before `://` (`u:p@host:a`)
/// makes the address scp-like or a path, not a URL.
fn is_url_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// What to do about an address `remote_carries_credentials` refuses.
pub(crate) const REMOTE_CREDENTIALS_REMEDY: &str =
    "take the user name and password out of the address and use a credential helper, or an SSH address (git@host:path or ssh://git@host/path)";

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

/// A text that is not blank when the key is present; `None` when it is absent; a problem when it is present but blank or
/// not text.
fn optional_text(config: &Value, path: &str, problems: &mut Vec<String>) -> Option<String> {
    match get(config, path) {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => {
            problems.push(format!("{path} must be a text that is not blank"));
            None
        }
    }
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
/// `paired` is the source clone and remote of a `[workspace]` repository, which then take the place of `source_repo` and
/// `source_remote`: those two are neither needed nor read.
fn parse_runner(section: Option<&toml::Value>, paired: Option<(PathBuf, String)>) -> Result<RunnerConfig, Vec<String>> {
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
        let ok = valid_memory(m);
        if !ok {
            problems.push("runner.memory must be a whole number followed by m or g, such as 4g".to_string());
        }
        ok
    });
    let (source_repo, source_remote) = match paired {
        Some((path, remote)) => (Some(path), Some(remote)),
        None => {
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
                if remote_carries_credentials(r) {
                    problems
                        .push(format!("runner.source_remote must not carry a password, or a user name outside an SSH address; {REMOTE_CREDENTIALS_REMEDY}"));
                    return false;
                }
                true
            });
            (source_repo.map(PathBuf::from), source_remote)
        }
    };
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
    let per_station = parse_stations(table, &mut problems);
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
            source_repo,
            source_remote,
            restricted_uid,
            claude_allowed_tools,
            per_station,
            max_tokens_per_work_item: None,
        }),
        _ => Err(problems),
    }
}

const BUDGET_KEYS: [&str; 1] = ["max_tokens_per_work_item"];

/// Reads `[budget]`: its one key is optional, and no cap is the default.
fn parse_budget(section: Option<&toml::Value>) -> Result<BudgetConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["budget must be a table".to_string()]),
    };
    for key in table.keys().filter(|k| !BUDGET_KEYS.contains(&k.as_str())) {
        problems.push(format!("budget.{key} is not a setting of the budget"));
    }
    let max_tokens_per_work_item = match table.get("max_tokens_per_work_item") {
        None => None,
        Some(toml::Value::Integer(n)) if *n >= 1 => Some(*n as u64),
        Some(_) => {
            problems.push("budget.max_tokens_per_work_item must be a whole number of 1 or more".to_string());
            None
        }
    };
    if problems.is_empty() { Ok(BudgetConfig { max_tokens_per_work_item }) } else { Err(problems) }
}

/// How long a deploy may take after its merge, unless `[deploy] timeout_minutes` says otherwise.
pub const DEFAULT_DEPLOY_TIMEOUT_MINUTES: u32 = 120;

const DEPLOY_KEYS: [&str; 3] = ["enabled", "timeout_minutes", "file_fix"];

/// Reads `[deploy]`: every key is optional, one problem per bad key.
fn parse_deploy(section: Option<&toml::Value>) -> Result<DeployConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["deploy must be a table".to_string()]),
    };
    for key in table.keys().filter(|k| !DEPLOY_KEYS.contains(&k.as_str())) {
        problems.push(format!("deploy.{key} is not a setting of the deploy loop"));
    }
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(enabled)) => *enabled,
        Some(_) => {
            problems.push("deploy.enabled must be true or false".to_string());
            false
        }
    };
    let timeout_minutes = match table.get("timeout_minutes") {
        None => DEFAULT_DEPLOY_TIMEOUT_MINUTES,
        Some(toml::Value::Integer(n)) if *n >= 1 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push("deploy.timeout_minutes must be a whole number of 1 or more".to_string());
            DEFAULT_DEPLOY_TIMEOUT_MINUTES
        }
    };
    let file_fix = match table.get("file_fix") {
        None => true,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("deploy.file_fix must be true or false".to_string());
            true
        }
    };
    if problems.is_empty() { Ok(DeployConfig { enabled, timeout_minutes, file_fix }) } else { Err(problems) }
}

/// Reads `[intake]`: every key is optional, one problem per bad key.
fn parse_intake(section: Option<&toml::Value>) -> Result<IntakeConfig, Vec<String>> {
    let enabled = match section {
        None => None,
        Some(toml::Value::Table(t)) => t.get("enabled"),
        Some(_) => return Err(vec!["intake must be a table".to_string()]),
    };
    match enabled {
        None => Ok(IntakeConfig { enabled: false }),
        Some(toml::Value::Boolean(enabled)) => Ok(IntakeConfig { enabled: *enabled }),
        Some(_) => Err(vec!["intake.enabled must be true or false".to_string()]),
    }
}

const PLAN_KEYS: [&str; 2] = ["enabled", "require_approval_from"];

/// Reads `[plan]`: like `[intake]`, its one key is optional.
fn parse_plan(section: Option<&toml::Value>) -> Result<PlanConfig, Vec<String>> {
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["plan must be a table".to_string()]),
    };
    let mut problems = Vec::new();
    for key in table.keys().filter(|k| !PLAN_KEYS.contains(&k.as_str())) {
        problems.push(format!("plan.{key} is not a setting of the plan loop"));
    }
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(enabled)) => *enabled,
        Some(_) => {
            problems.push("plan.enabled must be true or false".to_string());
            false
        }
    };
    let require_approval_from = match table.get("require_approval_from") {
        None => None,
        Some(toml::Value::String(s)) => match parse_utc_ms(s) {
            Some(ms) => Some(ms),
            None => {
                problems.push("plan.require_approval_from must be an RFC 3339 UTC time such as 2026-12-28T00:00:00Z".to_string());
                None
            }
        },
        Some(_) => {
            problems.push("plan.require_approval_from must be an RFC 3339 UTC time such as 2026-12-28T00:00:00Z".to_string());
            None
        }
    };
    if problems.is_empty() { Ok(PlanConfig { enabled, require_approval_from }) } else { Err(problems) }
}

/// An RFC 3339 time in UTC (`2026-12-28T00:00:00Z`) as milliseconds since the Unix epoch.
fn parse_utc_ms(s: &str) -> Option<i64> {
    let utc = s.as_bytes().get(10) == Some(&b'T') && s.ends_with('Z');
    utc.then(|| chrono::DateTime::parse_from_rfc3339(s).ok()).flatten().map(|t| t.timestamp_millis())
}

/// The closed state of work that was given up; the factory configuration has no key for it.
pub(crate) const CANCELED: &str = "Canceled";

const DEFAULT_IDEATE_MAX_OPEN: u32 = 5;
pub(crate) const DEFAULT_IDEATE_INTERVAL_HOURS: u32 = 24;

/// Reads `[ideate]`: every key is optional, one problem per bad key, whatever the others hold.
fn parse_ideate(section: Option<&toml::Value>, factory: &Value) -> Result<IdeateConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["ideate must be a table".to_string()]),
    };
    let mut enabled = false;
    let mut max_open = DEFAULT_IDEATE_MAX_OPEN;
    let mut interval_hours = DEFAULT_IDEATE_INTERVAL_HOURS;
    let whole = |value: &toml::Value| match value {
        toml::Value::Integer(n) if *n > 0 && u32::try_from(*n).is_ok() => Some(*n as u32),
        _ => None,
    };
    if let Some(value) = table.get("enabled") {
        match value {
            toml::Value::Boolean(b) => enabled = *b,
            _ => problems.push("ideate.enabled must be true or false".to_string()),
        }
    }
    if let Some(value) = table.get("max_open") {
        match whole(value) {
            Some(n) => max_open = n,
            None => problems.push("ideate.max_open must be a whole number above 0".to_string()),
        }
    }
    if let Some(value) = table.get("interval_hours") {
        match whole(value) {
            Some(n) => interval_hours = n,
            None => problems.push("ideate.interval_hours must be a whole number above 0".to_string()),
        }
    }
    let mut unknown: Vec<&String> = table.keys().filter(|k| !["enabled", "max_open", "interval_hours"].contains(&k.as_str())).collect();
    unknown.sort();
    problems.extend(unknown.into_iter().map(|k| format!("ideate.{k} is not a setting")));
    let proposed_state = text(factory, "linear.proposed", &mut problems);
    if problems.is_empty() { Ok(IdeateConfig { enabled, max_open, interval_hours, proposed_state }) } else { Err(problems) }
}

const DEFAULT_FEATURE_QUESTION_ROUNDS: u32 = 3;
const DEFAULT_FEATURE_REVIEW_ROUNDS: u32 = 3;
const DEFAULT_FEATURE_MAX_PER_PASS: u32 = 3;
const DEFAULT_FEATURE_MAX_TASKS: u32 = 10;
const DEFAULT_FEATURE_MAX_RECORD_CHARS: usize = 30000;

/// The `linear.states` keys of the feature statuses, in the order of [`FeatureStates`].
const FEATURE_STATE_KEYS: [&str; 5] = ["ideating", "needsAnswers", "specReview", "specApproved", "inDelivery"];

/// Reads the five feature statuses: all of them, or `None` with the keys that are missing. A blank or non-text one is a problem.
fn feature_states(factory: &Value, problems: &mut Vec<String>) -> (Option<FeatureStates>, Vec<&'static str>) {
    let [ideating, needs_answers, spec_review, spec_approved, in_delivery] =
        FEATURE_STATE_KEYS.map(|key| optional_text(factory, &format!("linear.states.{key}"), problems));
    let missing: Vec<&'static str> = FEATURE_STATE_KEYS
        .iter()
        .zip([&ideating, &needs_answers, &spec_review, &spec_approved, &in_delivery])
        .filter(|(_, v)| v.is_none())
        .map(|(key, _)| *key)
        .collect();
    match (ideating, needs_answers, spec_review, spec_approved, in_delivery) {
        (Some(ideating), Some(needs_answers), Some(spec_review), Some(spec_approved), Some(in_delivery)) => {
            (Some(FeatureStates { ideating, needs_answers, spec_review, spec_approved, in_delivery }), missing)
        }
        _ => (None, missing),
    }
}

/// One line for each two of the statuses the feature loop tells apart that have the same name: a work item in such a status
/// would be taken for the other's.
fn same_statuses(place: &PlaceConfig) -> Vec<String> {
    let Some(f) = &place.feature else { return Vec::new() };
    // The first closed state is the configured one; the others are the tracker's own.
    let mut keyed: Vec<(String, &String)> = FEATURE_STATE_KEYS
        .iter()
        .zip([&f.ideating, &f.needs_answers, &f.spec_review, &f.spec_approved, &f.in_delivery])
        .map(|(key, state)| (*key, state))
        .chain([("working", &place.working), ("review", &place.review)])
        .chain(place.plan_review.as_ref().map(|s| ("planReview", s)))
        .chain(place.handed_back.as_ref().map(|s| ("handedBack", s)))
        .chain(place.closed.first().map(|s| ("done", s)))
        .map(|(key, state)| (format!("linear.states.{key}"), state))
        .collect();
    keyed.push(("linear.intake".to_string(), &place.intake));
    keyed.extend(place.fallback.iter().map(|s| ("linear.fallback".to_string(), s)));
    keyed.extend(place.closed.iter().skip(1).map(|s| ("a closed state of the tracker".to_string(), s)));
    let mut problems = Vec::new();
    for (i, (key, state)) in keyed.iter().enumerate() {
        for (other, _) in keyed[i + 1..].iter().filter(|(other, s)| s == state && other != key) {
            problems.push(format!("{key} and {other} are both {state:?}: [feature] is enabled and needs them to be different"));
        }
    }
    problems
}

/// Reads `[feature]`: every key is optional, one problem per bad key, whatever the others hold. While it is enabled each
/// of the five statuses in `missing_states` is a problem too, and so is each line of `same_states`.
fn parse_feature(section: Option<&toml::Value>, missing_states: &[&str], same_states: Vec<String>) -> Result<FeatureConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["feature must be a table".to_string()]),
    };
    let mut enabled = false;
    if let Some(value) = table.get("enabled") {
        match value {
            toml::Value::Boolean(b) => enabled = *b,
            _ => problems.push("feature.enabled must be true or false".to_string()),
        }
    }
    let mut whole = |key: &str, default: u32| match table.get(key) {
        None => default,
        Some(toml::Value::Integer(n)) if *n > 0 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push(format!("feature.{key} must be a whole number above 0"));
            default
        }
    };
    let question_rounds = whole("question_rounds", DEFAULT_FEATURE_QUESTION_ROUNDS);
    let review_rounds = whole("review_rounds", DEFAULT_FEATURE_REVIEW_ROUNDS);
    let max_per_pass = whole("max_per_pass", DEFAULT_FEATURE_MAX_PER_PASS);
    let max_tasks = whole("max_tasks", DEFAULT_FEATURE_MAX_TASKS);
    let max_record_chars = whole("max_record_chars", DEFAULT_FEATURE_MAX_RECORD_CHARS as u32) as usize;
    let known = ["enabled", "question_rounds", "review_rounds", "max_per_pass", "max_tasks", "max_record_chars"];
    let mut unknown: Vec<&String> = table.keys().filter(|k| !known.contains(&k.as_str())).collect();
    unknown.sort();
    problems.extend(unknown.into_iter().map(|k| format!("feature.{k} is not a setting")));
    if enabled {
        problems.extend(missing_states.iter().map(|key| format!("linear.states.{key} is missing: [feature] is enabled and needs all five feature statuses")));
        problems.extend(same_states);
    }
    if problems.is_empty() { Ok(FeatureConfig { enabled, question_rounds, review_rounds, max_per_pass, max_tasks, max_record_chars }) } else { Err(problems) }
}

const DEFAULT_EXPLORE_INTERVAL_HOURS: u32 = 24;
const DEFAULT_EXPLORE_MAX_TURNS: u32 = 60;
const DEFAULT_EXPLORE_MAX_MINUTES: u32 = 30;
const DEFAULT_EXPLORE_CRAWL_MINUTES: u32 = 10;
const DEFAULT_EXPLORE_MAX_CANDIDATES: u32 = 10;
const DEFAULT_EXPLORE_MAX_BUGS: u32 = 5;
const DEFAULT_EXPLORE_MAX_FAILED_RUNS: u32 = 3;
const DEFAULT_EXPLORE_KNOWN_ITEMS_MAX: u32 = 300;

/// One line for each of `bug_review` and the other statuses that has the same name: a bug waiting for judging would be taken for
/// the other's.
fn explore_same_statuses(place: &PlaceConfig) -> Vec<String> {
    let Some(bug_review) = &place.bug_review else { return Vec::new() };
    let mut others: Vec<(String, &String)> = vec![("linear.states.working".into(), &place.working), ("linear.states.review".into(), &place.review)];
    others.extend(place.plan_review.as_ref().map(|s| ("linear.states.planReview".to_string(), s)));
    others.extend(place.handed_back.as_ref().map(|s| ("linear.states.handedBack".to_string(), s)));
    if let Some(f) = &place.feature {
        for (key, state) in FEATURE_STATE_KEYS.iter().zip([&f.ideating, &f.needs_answers, &f.spec_review, &f.spec_approved, &f.in_delivery]) {
            others.push((format!("linear.states.{key}"), state));
        }
    }
    others.push(("linear.intake".into(), &place.intake));
    others.extend(place.fallback.iter().map(|s| ("linear.fallback".to_string(), s)));
    others.extend(place.closed.iter().map(|s| ("a closed state".to_string(), s)));
    others
        .into_iter()
        .filter(|(_, state)| *state == bug_review)
        .map(|(key, _)| format!("linear.states.bugReview and {key} are both {bug_review:?}: [explore] is enabled and needs them to be different"))
        .collect()
}

/// Reads `[explore]`: every key is optional, one problem per bad key, whatever the others hold. While it is enabled each of
/// `missing` (the status and the two labels it needs) is a problem too, and so is each line of `same_states`.
fn parse_explore(section: Option<&toml::Value>, missing: &[&str], same_states: Vec<String>) -> Result<ExploreConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["explore must be a table".to_string()]),
    };
    let mut enabled = false;
    if let Some(value) = table.get("enabled") {
        match value {
            toml::Value::Boolean(b) => enabled = *b,
            _ => problems.push("explore.enabled must be true or false".to_string()),
        }
    }
    let mut whole = |key: &str, default: u32| match table.get(key) {
        None => default,
        Some(toml::Value::Integer(n)) if *n > 0 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push(format!("explore.{key} must be a whole number above 0"));
            default
        }
    };
    let interval_hours = whole("interval_hours", DEFAULT_EXPLORE_INTERVAL_HOURS);
    let max_turns = whole("max_turns", DEFAULT_EXPLORE_MAX_TURNS);
    let max_minutes = whole("max_minutes", DEFAULT_EXPLORE_MAX_MINUTES);
    let crawl_minutes = whole("crawl_minutes", DEFAULT_EXPLORE_CRAWL_MINUTES);
    let max_candidates = whole("max_candidates", DEFAULT_EXPLORE_MAX_CANDIDATES);
    let max_bugs = whole("max_bugs", DEFAULT_EXPLORE_MAX_BUGS);
    let max_failed_runs = whole("max_failed_runs", DEFAULT_EXPLORE_MAX_FAILED_RUNS);
    let known_items_max = whole("known_items_max", DEFAULT_EXPLORE_KNOWN_ITEMS_MAX);
    let known = ["enabled", "interval_hours", "max_turns", "max_minutes", "crawl_minutes", "max_candidates", "max_bugs", "max_failed_runs", "known_items_max"];
    let mut unknown: Vec<&String> = table.keys().filter(|k| !known.contains(&k.as_str())).collect();
    unknown.sort();
    problems.extend(unknown.into_iter().map(|k| format!("explore.{k} is not a setting")));
    if enabled {
        problems.extend(missing.iter().map(|key| format!("{key} is missing: [explore] is enabled and needs it")));
        problems.extend(same_states);
    }
    if problems.is_empty() {
        Ok(ExploreConfig { enabled, interval_hours, max_turns, max_minutes, crawl_minutes, max_candidates, max_bugs, max_failed_runs, known_items_max })
    } else {
        Err(problems)
    }
}

/// The merge test run's default patience, in minutes.
const DEFAULT_TEST_TIMEOUT_MINUTES: u32 = 180;

/// The keys `[merge]` knows.
const MERGE_KEYS: [&str; 4] = ["enabled", "integration_dir", "test_timeout_minutes", "bisect_max_runs"];

/// The runs of CI a bisect of a red batch may spend, unless `[merge] bisect_max_runs` says otherwise.
pub const DEFAULT_BISECT_MAX_RUNS: u32 = 3;

/// Reads `[merge]`: every key is optional, one problem per bad key, whatever the others hold.
fn parse_merge(section: Option<&toml::Value>, main_checkout: &Path) -> Result<MergeConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["merge must be a table".to_string()]),
    };
    for key in table.keys().filter(|k| !MERGE_KEYS.contains(&k.as_str())) {
        problems.push(format!("merge.{key} is not a setting of the merge loop"));
    }
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("merge.enabled must be true or false".to_string());
            false
        }
    };
    let mut integration_dir = worktrees_dir(main_checkout, BESIDE_MAIN).join("integration");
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
    let bisect_max_runs = match table.get("bisect_max_runs") {
        None => DEFAULT_BISECT_MAX_RUNS,
        Some(toml::Value::Integer(n)) if *n >= 0 && u32::try_from(*n).is_ok() => *n as u32,
        Some(_) => {
            problems.push("merge.bisect_max_runs must be a whole number of 0 or more (0 turns the search off)".to_string());
            DEFAULT_BISECT_MAX_RUNS
        }
    };
    if problems.is_empty() { Ok(MergeConfig { enabled, integration_dir, test_timeout_minutes, bisect_max_runs }) } else { Err(problems) }
}

/// The docs gate's default patience, in minutes (a site build and its checks).
const DEFAULT_GATE_DOCS_TIMEOUT_MIN: u32 = 30;
/// The tests gate's default patience, in minutes (the whole suite).
const DEFAULT_GATE_TESTS_TIMEOUT_MIN: u32 = 120;
const DEFAULT_PRE_IMPLEMENT_TIMEOUT_MIN: u32 = 30;
/// The largest commit bundle a station may hand back, by default.
const DEFAULT_MAX_IMPORT_BYTES: u64 = 5 * 1024 * 1024;

/// A bare host name: dot-separated labels of letters, digits and hyphens, none empty, none starting or ending with a hyphen,
/// with at least one dot. No scheme, port, path, credentials or wildcard.
pub(crate) fn valid_host(h: &str) -> bool {
    h.contains('.')
        && h.split('.').all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// Reads `[implement.gate_sandbox]`: every key is required, one problem per missing or bad key.
fn parse_gate_sandbox(t: &toml::Table, problems: &mut Vec<String>) -> Option<GateSandboxConfig> {
    let before = problems.len();
    let whole = |key: &str, problems: &mut Vec<String>| match t.get(key) {
        Some(toml::Value::Integer(n)) if *n > 0 && *n <= i64::from(u32::MAX) => Some(*n as u32),
        None => {
            problems.push(format!("implement.gate_sandbox.{key} is missing"));
            None
        }
        Some(_) => {
            problems.push(format!("implement.gate_sandbox.{key} must be a whole number above 0"));
            None
        }
    };
    let absolute = |key: &str, problems: &mut Vec<String>| match t.get(key) {
        Some(toml::Value::String(s)) if !s.trim().is_empty() && Path::new(s).is_absolute() => Some(PathBuf::from(s)),
        Some(toml::Value::String(s)) if !s.trim().is_empty() => {
            problems.push(format!("implement.gate_sandbox.{key} must be an absolute path"));
            None
        }
        None => {
            problems.push(format!("implement.gate_sandbox.{key} is missing"));
            None
        }
        Some(_) => {
            problems.push(format!("implement.gate_sandbox.{key} must be a text that is not blank"));
            None
        }
    };
    let cpus = whole("cpus", problems);
    let memory = match t.get("memory") {
        Some(toml::Value::String(s)) if valid_memory(s) => Some(s.clone()),
        None => {
            problems.push("implement.gate_sandbox.memory is missing".to_string());
            None
        }
        Some(_) => {
            problems.push("implement.gate_sandbox.memory must be a whole number followed by m or g, such as 4g".to_string());
            None
        }
    };
    let red_timeout_min = whole("red_timeout_min", problems);
    let green_timeout_min = whole("green_timeout_min", problems);
    let app_timeout_min = whole("app_timeout_min", problems);
    let provision_script = absolute("provision_script", problems);
    let tiles_dir = absolute("tiles_dir", problems);
    let registries = match t.get("registries") {
        None => {
            problems.push("implement.gate_sandbox.registries is missing".to_string());
            None
        }
        Some(toml::Value::Array(a)) if a.is_empty() => {
            problems.push("implement.gate_sandbox.registries must hold at least one host".to_string());
            None
        }
        Some(toml::Value::Array(a)) => {
            let hosts: Vec<String> = a.iter().filter_map(|v| v.as_str().filter(|h| valid_host(h)).map(str::to_string)).collect();
            if hosts.len() == a.len() {
                Some(hosts)
            } else {
                problems.push("implement.gate_sandbox.registries must be a list of host names".to_string());
                None
            }
        }
        Some(_) => {
            problems.push("implement.gate_sandbox.registries must be a list of host names".to_string());
            None
        }
    };
    if t.contains_key("template") {
        problems.push("implement.gate_sandbox.template is no longer a setting: every sandbox is made from [sandbox].image".to_string());
    }
    if problems.len() > before {
        return None;
    }
    Some(GateSandboxConfig {
        cpus: cpus?,
        memory: memory?,
        red_timeout_min: red_timeout_min?,
        green_timeout_min: green_timeout_min?,
        app_timeout_min: app_timeout_min?,
        provision_script: provision_script?,
        tiles_dir: tiles_dir?,
        registries: registries?,
    })
}

/// An image name: letters, digits and `. _ - : /`, not starting with `-`.
pub(crate) fn valid_image(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

/// Reads `[implement]`: every key is optional, one problem per bad key, whatever the others hold.
pub fn parse_implement(section: Option<&toml::Value>, main_checkout: &Path) -> Result<ImplementConfig, Vec<String>> {
    let mut problems = Vec::new();
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["implement must be a table".to_string()]),
    };
    let enabled = match table.get("enabled") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("implement.enabled must be true or false".to_string());
            false
        }
    };
    // An absolute path, or the default when the key is absent.
    let path = |table: &toml::Table, section: &str, key: &str, default: PathBuf, problems: &mut Vec<String>| match table.get(key) {
        None => default,
        Some(toml::Value::String(s)) if !s.trim().is_empty() => {
            if Path::new(s).is_absolute() {
                return PathBuf::from(s);
            }
            problems.push(format!("{section}.{key} must be an absolute path"));
            default
        }
        Some(_) => {
            problems.push(format!("{section}.{key} must be a text that is not blank"));
            default
        }
    };
    let scratch_dir = path(table, "implement", "scratch_dir", worktrees_dir(main_checkout, BESIDE_MAIN).join("implement-scratch"), &mut problems);
    let logs_dir = path(table, "implement", "logs_dir", worktrees_dir(main_checkout, BESIDE_MAIN).join("implement-logs"), &mut problems);
    // A whole number above 0 (and within `max`), or the default when the key is absent.
    let number = |key: &str, default: u64, max: u64, problems: &mut Vec<String>| match table.get(key) {
        None => default,
        Some(toml::Value::Integer(n)) if *n > 0 && (*n as u64) <= max => *n as u64,
        Some(_) => {
            problems.push(format!("implement.{key} must be a whole number above 0"));
            default
        }
    };
    let limit = u32::MAX.into();
    let heavy_limit = number("heavy_limit", 5, limit, &mut problems) as u32;
    let gate_docs_timeout_min = number("gate_docs_timeout_min", DEFAULT_GATE_DOCS_TIMEOUT_MIN.into(), limit, &mut problems) as u32;
    let gate_tests_timeout_min = number("gate_tests_timeout_min", DEFAULT_GATE_TESTS_TIMEOUT_MIN.into(), limit, &mut problems) as u32;
    let pre_implement_timeout_min = number("pre_implement_timeout_min", DEFAULT_PRE_IMPLEMENT_TIMEOUT_MIN.into(), limit, &mut problems) as u32;
    let max_import_bytes = number("max_import_bytes", DEFAULT_MAX_IMPORT_BYTES, i64::MAX as u64, &mut problems);
    let sonar = match table.get("sonar") {
        None => None,
        Some(toml::Value::Table(t)) => {
            let text = |key: &str, default: Option<&str>, problems: &mut Vec<String>| match t.get(key) {
                None => {
                    match default {
                        Some(d) => return Some(d.to_string()),
                        None => problems.push(format!("implement.sonar.{key} is missing")),
                    }
                    None
                }
                Some(toml::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
                Some(_) => {
                    problems.push(format!("implement.sonar.{key} must be a text that is not blank"));
                    None
                }
            };
            let base_url = text("base_url", Some("https://sonarcloud.io"), &mut problems);
            let project_key = text("project_key", None, &mut problems);
            let pull_requests = match t.get("pull_requests") {
                None => true,
                Some(toml::Value::Boolean(b)) => *b,
                Some(_) => {
                    problems.push("implement.sonar.pull_requests must be true or false".to_string());
                    true
                }
            };
            let token_file = t.get("token_file").map(|_| path(t, "implement.sonar", "token_file", PathBuf::new(), &mut problems));
            match (base_url, project_key) {
                (Some(base_url), Some(project_key)) => Some(SonarConfig { base_url, project_key, token_file, pull_requests }),
                _ => None,
            }
        }
        Some(_) => {
            problems.push("implement.sonar must be a table".to_string());
            None
        }
    };
    let gate_sandbox = match table.get("gate_sandbox") {
        None => None,
        Some(toml::Value::Table(t)) => parse_gate_sandbox(t, &mut problems),
        Some(_) => {
            problems.push("implement.gate_sandbox must be a table".to_string());
            None
        }
    };
    if problems.is_empty() {
        Ok(ImplementConfig {
            enabled,
            scratch_dir,
            logs_dir,
            heavy_limit,
            gate_docs_timeout_min,
            gate_tests_timeout_min,
            pre_implement_timeout_min,
            max_import_bytes,
            sonar,
            gate_sandbox,
        })
    } else {
        Err(problems)
    }
}

/// Whether `name` is `owner/name`, each part made of `[A-Za-z0-9_.-]` and neither part `.` or `..`, so it can
/// never name a path outside the workspace.
pub fn valid_repo(name: &str) -> bool {
    let part = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    matches!(name.split_once('/'), Some((o, r)) if part(o) && part(r))
}

/// `address` as a site to probe: an `https://` address with a host, no user name or password and no blanks, without a
/// trailing slash. `None` for anything else.
fn site_address(address: &str) -> Option<String> {
    let lower = address.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").map(|_| &address["https://".len()..])?;
    let host = rest.split('/').next().unwrap_or("");
    let plain = !host.is_empty() && !host.contains('@') && !address.chars().any(|c| c.is_whitespace() || c.is_control());
    plain.then(|| address.trim_end_matches('/').to_string())
}

/// The one check of `[workspace]` and `[[products]]`, shared by `load` and `pairings` so they report the same problems.
fn parse_workspace_and_products(
    workspace: Option<RawWorkspace>,
    raw_products: Vec<RawProduct>,
    has_old_teams: bool,
    has_projects: bool,
    problems: &mut Vec<String>,
) -> (Option<WorkspaceConfig>, Vec<ProductConfig>) {
    if has_old_teams {
        problems.push("`[[teams]]` was renamed `[[products]]`: give each product its `team` and its `[[products.repos]]`".to_string());
    }
    let workspace_config = workspace.map(|w| {
        let dir = match w.dir.filter(|d| !d.trim().is_empty()) {
            Some(d) => d,
            None => {
                problems.push("workspace.dir is missing or blank".to_string());
                String::new()
            }
        };
        if !dir.is_empty() && !Path::new(&dir).is_absolute() {
            problems.push("workspace.dir must be an absolute path".to_string());
        }
        if has_projects {
            problems.push("[[projects]] cannot be used with [workspace]; list the team's projects by team".to_string());
        }
        WorkspaceConfig { dir: PathBuf::from(dir) }
    });
    let mut products: Vec<ProductConfig> = Vec::new();
    for (i, p) in raw_products.into_iter().enumerate() {
        let n = i + 1;
        let name = p.name.filter(|v| !v.trim().is_empty()).unwrap_or_else(|| {
            problems.push(format!("products[{n}].name is missing or blank"));
            String::new()
        });
        let team = p.team.filter(|v| !v.trim().is_empty()).unwrap_or_else(|| {
            problems.push(format!("products[{n}].team is missing or blank"));
            String::new()
        });
        if p.paused_projects.iter().any(|x| x.trim().is_empty()) {
            problems.push(format!("products[{n}].paused_projects must be a list of texts that are not blank"));
        }
        if !name.is_empty() && products.iter().any(|q| q.name.eq_ignore_ascii_case(&name)) {
            problems.push(format!("product {name} is listed more than once"));
        }
        if !team.is_empty() && products.iter().any(|q| q.team.eq_ignore_ascii_case(&team)) {
            problems.push(format!("team {team} is in more than one product (products[{n}])"));
        }
        if p.repos.is_empty() {
            problems.push(format!("products[{n}] has no [[products.repos]]"));
        } else if workspace_config.is_none() {
            problems.push(format!("products[{n}].repos need [workspace]"));
        }
        let mut repos: Vec<ProductRepo> = Vec::new();
        for (j, r) in p.repos.into_iter().enumerate() {
            let m = j + 1;
            let at = format!("products[{n}].repos[{m}]");
            let repo = match r.repo.filter(|v| !v.trim().is_empty()) {
                None => {
                    problems.push(format!("{at}.repo is missing or blank"));
                    String::new()
                }
                Some(v) if !valid_repo(&v) => {
                    problems.push(format!("{at}.repo \"{v}\" must be owner/name, each part letters, digits, _, . or -"));
                    v
                }
                Some(v) => {
                    let taken = repos.iter().any(|q| q.repo.eq_ignore_ascii_case(&v))
                        || products.iter().any(|q| q.repos.iter().any(|x| x.repo.eq_ignore_ascii_case(&v)));
                    if taken {
                        problems.push(format!("repo {v} is listed more than once; a repo belongs to at most one product"));
                    }
                    v
                }
            };
            let site = r.site.as_deref().and_then(|s| {
                let site = site_address(s);
                if workspace_config.is_none() {
                    problems.push(format!("{at}.site needs [workspace]"));
                } else if site.is_none() {
                    problems.push(format!("{at}.site \"{s}\" must be an https address with a host and no user name, password or blanks"));
                }
                site
            });
            let sonar_fields = [("sonar_project_key", r.sonar_project_key.is_some()), ("sonar_pull_requests", r.sonar_pull_requests.is_some())];
            for (field, set) in sonar_fields {
                if set && workspace_config.is_none() {
                    problems.push(format!("{at}.{field} needs [workspace]"));
                }
            }
            // It goes into the query of a Sonar address.
            if r.sonar_project_key.as_deref().is_some_and(|k| k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))) {
                problems.push(format!("{at}.sonar_project_key must be letters, digits, -, _, . or :"));
            }
            repos.push(ProductRepo { repo, site, sonar_project_key: r.sonar_project_key, sonar_pull_requests: r.sonar_pull_requests });
        }
        products.push(ProductConfig { name, team, paused_projects: p.paused_projects, repos });
    }
    (workspace_config, products)
}

/// The workspace directory and its distinct repositories, read from Kiln's TOML alone (no factory config).
/// `Ok(None)` when there is no `[workspace]`.
pub fn pairings(kiln_toml: &Path) -> Result<Option<Pairings>, Vec<String>> {
    let text = std::fs::read_to_string(kiln_toml).map_err(|e| vec![format!("{} cannot be read: {e}", kiln_toml.display())])?;
    let raw: RawToml = toml::from_str(&text).map_err(|e| vec![format!("{} is not valid: {e}", kiln_toml.display())])?;
    let mut problems = Vec::new();
    let (workspace, products) = parse_workspace_and_products(raw.workspace, raw.products, raw.teams.is_some(), !raw.projects.is_empty(), &mut problems);
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(workspace.map(|w| {
        let mut repos: Vec<String> = Vec::new();
        let mut names = Vec::new();
        for (r, product) in products.into_iter().flat_map(|p| p.repos.into_iter().map(move |r| (r.repo, p.name.clone()))) {
            if !repos.iter().any(|known| known.eq_ignore_ascii_case(&r)) {
                repos.push(r);
                names.push(product);
            }
        }
        Pairings { dir: w.dir, repos, products: names }
    }))
}

/// The worktrees directory beside the main checkout, relative to it: where the integration, scratch and logs directories
/// are by default (whatever the factory's `worktrees` key says), and where a `[workspace]` clone must keep its worktrees.
pub(crate) const BESIDE_MAIN: &str = "../worktrees";

/// The worktrees directory with no `.` or `..`, so an issue's worktree has one absolute name a station's sandbox can
/// mount and recreate inside (`<main>/../worktrees` does not resolve there: it has no `main`). The root's links are
/// resolved first, so `..` names the directory the OS and git see. A root that is not there is resolved by name if
/// absolute, and left as it is if relative.
pub(crate) fn worktrees_dir(root: &Path, worktrees: &str) -> PathBuf {
    match std::fs::canonicalize(root) {
        Ok(real) => crate::loops::lexically_normal(&real.join(worktrees)),
        Err(_) if root.is_absolute() => crate::loops::lexically_normal(&root.join(worktrees)),
        Err(_) => root.join(worktrees),
    }
}

/// Reads `[sandbox]`: one problem per missing or bad key. `home` expands a leading `~/` and the default `state_dir`;
/// `required` makes an absent table a problem (a loop that makes sandboxes is enabled). `mounted` are the host's folders that
/// sandboxes mount, each with what it is: no secret, nor the state directory (which holds copies), may be in one.
fn parse_sandbox(
    section: Option<&toml::Value>,
    home: Option<&Path>,
    required: bool,
    mounted: &[(&str, PathBuf)],
) -> Result<Option<SandboxConfig>, Vec<String>> {
    let table = match section {
        None if required => {
            return Err(vec!["[sandbox] is missing: it is required while [implement], [intake], [ideate], [feature] or [explore] is enabled".to_string()]);
        }
        None => return Ok(None),
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["sandbox must be a table".to_string()]),
    };
    let mut problems = Vec::new();
    // An empty or relative HOME would make `~/x` a path relative to wherever Kiln was started.
    let home = home.filter(|h| h.is_absolute());
    // An absolute path, or one under `~/`; `None` (with a problem) otherwise.
    let expand = |text: &str, key: &str, problems: &mut Vec<String>| -> Option<PathBuf> {
        if let Some(rest) = text.strip_prefix("~/") {
            return match home {
                Some(home) => Some(home.join(rest)),
                None => {
                    problems.push(format!("sandbox.{key} needs the home directory, and HOME is not set to an absolute path"));
                    None
                }
            };
        }
        if Path::new(text).is_absolute() {
            return Some(PathBuf::from(text));
        }
        problems.push(format!("sandbox.{key} must be an absolute path, or start with ~/"));
        None
    };
    let path = |key: &str, default: Option<&str>, problems: &mut Vec<String>| match table.get(key) {
        None => match default {
            Some(d) => expand(d, key, problems),
            None => {
                problems.push(format!("sandbox.{key} is missing"));
                None
            }
        },
        Some(toml::Value::String(s)) if !s.trim().is_empty() => expand(s, key, problems),
        Some(_) => {
            problems.push(format!("sandbox.{key} must be a text that is not blank"));
            None
        }
    };
    let image = match table.get("image") {
        None => Some("kiln-toolchain:3".to_string()),
        Some(toml::Value::String(s)) if valid_image(s) => Some(s.clone()),
        Some(_) => {
            problems.push("sandbox.image must be an image name such as kiln-toolchain:3".to_string());
            None
        }
    };
    let api_key_file = path("api_key_file", None, &mut problems);
    let admin_token_file = path("admin_token_file", None, &mut problems);
    let db_secret_file = path("db_secret_file", None, &mut problems);
    let policy_dir = path("policy_dir", None, &mut problems);
    let state_dir = path("state_dir", Some("~/.local/share/kiln/proxy"), &mut problems);
    for (key, file) in [("api_key_file", &api_key_file), ("admin_token_file", &admin_token_file), ("db_secret_file", &db_secret_file)] {
        if let Some(file) = file {
            check_secret_file(key, file, &mut problems);
        }
    }
    for (key, path) in
        [("api_key_file", &api_key_file), ("admin_token_file", &admin_token_file), ("db_secret_file", &db_secret_file), ("state_dir", &state_dir)]
    {
        let Some(path) = path else { continue };
        if let Some((what, folder)) = mounted.iter().find(|(_, folder)| resolved(path).starts_with(resolved(folder))) {
            problems.push(format!(
                "sandbox.{key} {} is inside {what} ({}), which sandboxes mount and can read: keep it elsewhere",
                path.display(),
                folder.display()
            ));
        }
    }
    if let Some(dir) = &policy_dir {
        if !dir.is_dir() {
            problems.push(format!("sandbox.policy_dir {} is not a directory", dir.display()));
        } else if !dir.join("kiln.rego").is_file() {
            problems.push(format!("sandbox.policy_dir {} does not hold kiln.rego", dir.display()));
        }
    }
    // A whole number from 1 to `max`, or the default when the key is absent.
    let number = |key: &str, default: u32, max: u32, problems: &mut Vec<String>| match table.get(key) {
        None => Some(default),
        Some(toml::Value::Integer(n)) if *n > 0 && *n <= i64::from(max) => u32::try_from(*n).ok(),
        Some(_) => {
            problems.push(if max == u32::MAX {
                format!("sandbox.{key} must be a whole number above 0")
            } else {
                format!("sandbox.{key} must be a whole number from 1 to {max}")
            });
            None
        }
    };
    let admin_port = number("admin_port", 47830, u16::MAX.into(), &mut problems).and_then(|n| u16::try_from(n).ok());
    let db_connection_limit = number("db_connection_limit", 20, u32::MAX, &mut problems);
    let db_statement_timeout_secs = number("db_statement_timeout_secs", 600, u32::MAX, &mut problems);
    const KEYS: [&str; 9] = [
        "image",
        "api_key_file",
        "admin_token_file",
        "db_secret_file",
        "policy_dir",
        "state_dir",
        "admin_port",
        "db_connection_limit",
        "db_statement_timeout_secs",
    ];
    let mut unknown: Vec<&String> = table.keys().filter(|k| !KEYS.contains(&k.as_str())).collect();
    unknown.sort();
    problems.extend(unknown.into_iter().map(|k| format!("sandbox.{k} is not a setting")));
    match (image, api_key_file, admin_token_file, db_secret_file, policy_dir, state_dir, admin_port, db_connection_limit, db_statement_timeout_secs) {
        (
            Some(image),
            Some(api_key_file),
            Some(admin_token_file),
            Some(db_secret_file),
            Some(policy_dir),
            Some(state_dir),
            Some(admin_port),
            Some(db_connection_limit),
            Some(db_statement_timeout_secs),
        ) if problems.is_empty() => Ok(Some(SandboxConfig {
            image,
            api_key_file,
            admin_token_file,
            db_secret_file,
            policy_dir,
            state_dir,
            admin_port,
            db_connection_limit,
            db_statement_timeout_secs,
        })),
        _ => Err(problems),
    }
}

/// Where `path` leads: its links resolved as far as it exists, and what does not exist yet taken by name.
fn resolved(path: &Path) -> PathBuf {
    let real = path.ancestors().find_map(|start| Some((std::fs::canonicalize(start).ok()?, path.strip_prefix(start).ok()?)));
    crate::loops::lexically_normal(&real.map_or_else(|| path.to_path_buf(), |(start, rest)| start.join(rest)))
}

/// Checks that a `[sandbox]` secret file is a regular, non-empty file that only its owner can use (0600 or 0400).
/// The secret itself is never read here, and never appears in a problem.
fn check_secret_file(key: &str, path: &Path, problems: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Err(e) => problems.push(format!("sandbox.{key} {} cannot be read: {e}", path.display())),
        Ok(m) if !m.is_file() => problems.push(format!("sandbox.{key} {} is not a regular file", path.display())),
        Ok(m) if m.len() == 0 => problems.push(format!("sandbox.{key} {} is empty", path.display())),
        Ok(m) if m.permissions().mode() & 0o077 != 0 => problems.push(format!(
            "sandbox.{key} {} must be usable by its owner only (mode 0600 or 0400), not {:04o}",
            path.display(),
            m.permissions().mode() & 0o777
        )),
        Ok(_) => {}
    }
}

/// Reads the factory's configuration under `root` and Kiln's own TOML.
/// Returns every problem found, not the first.
pub fn load(root: &Path, kiln_toml: &Path) -> Result<Config, Vec<String>> {
    let mut problems = Vec::new();

    let raw: Option<RawToml> = match std::fs::read_to_string(kiln_toml) {
        Err(e) => {
            problems.push(format!("{} cannot be read: {e}", kiln_toml.display()));
            None
        }
        Ok(s) => match toml::from_str(&s) {
            Ok(raw) => Some(raw),
            Err(e) => {
                problems.push(format!("{} is not valid: {e}", kiln_toml.display()));
                None
            }
        },
    };

    let factory_dir = raw.as_ref().and_then(|raw| factory_dir(raw, root, &mut problems));
    if raw.as_ref().is_some_and(agents_dir_under_a_table) {
        problems.push("agents_dir is a top-level setting, one folder for every repository: move it above the first table".to_string());
    }
    let agents_dir = raw.as_ref().and_then(|raw| raw.agents_dir.as_deref()).and_then(|value| checked_folder("agents_dir", value, &mut problems));
    let factory: Value = match &factory_dir {
        None => Value::Null,
        Some(dir) => {
            let path = dir.join("config.json");
            match std::fs::read_to_string(&path) {
                Err(e) => {
                    problems.push(format!("{} cannot be read: {e}", path.display()));
                    Value::Null
                }
                Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                    problems.push(format!("{} is not valid JSON: {e}", path.display()));
                    Value::Null
                }),
            }
        }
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
    let plan_review = optional_text(f, "linear.states.planReview", &mut problems);
    let handed_back = optional_text(f, "linear.states.handedBack", &mut problems);
    let (feature_place, missing_feature_states) = feature_states(f, &mut problems);
    let bug_review = optional_text(f, "linear.states.bugReview", &mut problems);
    let exploratory_run_label = optional_text(f, "linear.labels.exploratoryRun", &mut problems);
    let done_state = done.clone();
    let mut closed = vec![done];
    for extra in [CANCELED, "Duplicate"] {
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
    let bug_label = optional_text(f, "linear.labels.bug", &mut problems);
    let repo = text(f, "github.repo", &mut problems);
    let worktrees = text(f, "worktrees", &mut problems);
    let caps_in_flight = count(f, "caps.inFlight", &mut problems);
    let caps_awaiting_approval = count(f, "caps.awaitingApproval", &mut problems);
    let rounds_accept = count(f, "rounds.accept", &mut problems);

    // What only the implement loop needs: a missing key is a problem for that loop, not for every command.
    let mut implement_keys = Vec::new();
    let rounds_red = count(f, "rounds.red", &mut implement_keys);
    let rounds_green = count(f, "rounds.green", &mut implement_keys);
    let rounds_review = count(f, "rounds.review", &mut implement_keys);
    let rounds_evidence = count(f, "rounds.evidence", &mut implement_keys);
    let github_base = text(f, "github.base", &mut implement_keys);
    let evidence_branch = text(f, "github.evidenceBranch", &mut implement_keys);
    let linear_team = text(f, "linear.team", &mut implement_keys);
    let triage = fallback.first().cloned().unwrap_or_default();
    if triage.is_empty() {
        implement_keys.push("linear.fallback must name the triage state first".to_string());
    }
    let states = StateNames { working: working.clone(), review: review.clone(), triage, done: done_state.clone() };
    let place = PlaceConfig { intake, fallback, working, review, closed, wait_labels, plan_review, handed_back, feature: feature_place, bug_review };

    let mut allowed_authors = Vec::new();
    let mut db_path = PathBuf::new();
    let mut tracker_token_file = PathBuf::new();
    let mut projects = Vec::new();
    let mut products = Vec::new();
    let mut workspace = None;
    let mut runner = Err(Vec::new());
    let mut budget = Err(Vec::new());
    let mut deploy_section = Err(Vec::new());
    let mut intake_section = Err(Vec::new());
    let mut plan_section = Err(Vec::new());
    let mut ideate_section = Err(Vec::new());
    let mut feature_section = Err(Vec::new());
    let mut explore_section = Err(Vec::new());
    let mut notify_section = Err(Vec::new());
    let mut merge_section = Err(Vec::new());
    let mut implement_section = Err(Vec::new());
    let mut daemon = Err(Vec::new());
    let mut hooks = Err(Vec::new());
    let mut sandbox = Err(Vec::new());
    if let Some(raw) = raw {
        let paired = paired_repository(&raw, root);
        let has_sonar = raw.implement.as_ref().is_some_and(|i| i.get("sonar").is_some());
        runner = parse_runner(raw.runner.as_ref(), paired.as_ref().map(|(dir, repo)| crate::git::repos::source_of(dir, repo)));
        budget = parse_budget(raw.budget.as_ref());
        // The stations read the cap from the runner's settings. A cap that cannot be read must not leave them without one.
        runner = match (runner, &budget) {
            (Ok(runner), Ok(b)) => Ok(RunnerConfig { max_tokens_per_work_item: b.max_tokens_per_work_item, ..runner }),
            (Ok(_), Err(problems)) => Err(problems.clone()),
            (Err(mut problems), Err(more)) => {
                problems.extend(more.iter().cloned());
                Err(problems)
            }
            (runner, Ok(_)) => runner,
        };
        deploy_section = parse_deploy(raw.deploy.as_ref());
        intake_section = parse_intake(raw.intake.as_ref());
        plan_section = parse_plan(raw.plan.as_ref());
        ideate_section = parse_ideate(raw.ideate.as_ref(), f);
        feature_section = parse_feature(raw.feature.as_ref(), &missing_feature_states, same_statuses(&place));
        let missing_explore: Vec<&str> = [
            ("linear.states.bugReview", place.bug_review.is_some()),
            ("linear.labels.exploratoryRun", exploratory_run_label.is_some()),
            ("linear.labels.bug", bug_label.is_some()),
        ]
        .into_iter()
        .filter(|(_, set)| !set)
        .map(|(key, _)| key)
        .collect();
        explore_section = parse_explore(raw.explore.as_ref(), &missing_explore, explore_same_statuses(&place));
        notify_section = crate::notify::config::parse_notify(raw.notify.as_ref());
        merge_section = parse_merge(raw.merge.as_ref(), root);
        implement_section = match (parse_implement(raw.implement.as_ref(), root), implement_keys.is_empty()) {
            (Ok(section), true) => Ok(section),
            (Ok(_), false) => Err(implement_keys),
            (Err(mut problems), _) => {
                problems.extend(implement_keys);
                Err(problems)
            }
        };
        daemon = parse_daemon(raw.daemon.as_ref());
        hooks = parse_hooks(raw.hooks.as_ref(), root);
        // Needed while a loop that makes sandboxes is on. A section that failed to read says nothing about being on: its own problem shows.
        let needed = implement_section.as_ref().is_ok_and(|i| i.enabled)
            || intake_section.as_ref().is_ok_and(|i| i.enabled)
            || ideate_section.as_ref().is_ok_and(|i| i.enabled)
            || feature_section.as_ref().is_ok_and(|f| f.enabled)
            || explore_section.as_ref().is_ok_and(|e| e.enabled);
        // The folders a station's or a gate's sandbox mounts, read-only but readable by what runs there.
        let mut mounted = vec![("the main checkout", root.to_path_buf()), ("the worktrees", worktrees_dir(root, BESIDE_MAIN))];
        if !worktrees.is_empty() {
            mounted.push(("the worktrees", worktrees_dir(root, &worktrees)));
        }
        let source = if paired.is_some() { "the source clone" } else { "runner.source_repo" };
        mounted.extend(runner.as_ref().ok().map(|r| (source, r.source_repo.clone())));
        let gate = implement_section.as_ref().ok().and_then(|i| i.gate_sandbox.as_ref());
        mounted.extend(gate.map(|g| ("implement.gate_sandbox.tiles_dir", g.tiles_dir.clone())));
        sandbox = parse_sandbox(raw.sandbox.as_ref(), std::env::var_os("HOME").map(PathBuf::from).as_deref(), needed, &mounted);
        match raw.allowed_authors {
            Some(a) if a.is_empty() => problems.push("allowed_authors must list at least one tracker user id".to_string()),
            Some(a) if a.iter().any(|x| x.trim().is_empty()) => problems.push("allowed_authors must be a list of texts that are not blank".to_string()),
            Some(a) => allowed_authors = a,
            None => problems.push("allowed_authors is missing".to_string()),
        }
        match raw.db_path {
            Some(p) => db_path = p,
            None => problems.push("db_path is missing".to_string()),
        }
        match renamed(raw.tracker_token_file, raw.linear_token_file, "", "tracker_token_file", "linear_token_file", &mut problems) {
            Some(p) => {
                check_token_file(&p, &mut problems);
                tracker_token_file = p;
            }
            None => problems.push("tracker_token_file is missing".to_string()),
        }
        for (i, p) in raw.projects.into_iter().enumerate() {
            let n = i + 1;
            let both = &mut Vec::new();
            let mut field = |value: Option<String>, name: &str| match value {
                Some(v) if !v.trim().is_empty() => v,
                _ => {
                    problems.push(format!("projects[{n}].{name} is missing or blank"));
                    String::new()
                }
            };
            let project = ProjectConfig {
                name: field(p.name, "name"),
                tracker_project_id: field(
                    renamed(p.tracker_project_id, p.linear_project_id, &format!("projects[{n}]."), "tracker_project_id", "linear_project_id", both),
                    "tracker_project_id",
                ),
                team: field(p.team, "team"),
                paused: p.paused,
            };
            problems.append(both);
            if projects.iter().any(|q: &ProjectConfig| q.tracker_project_id == project.tracker_project_id) && !project.tracker_project_id.is_empty() {
                problems.push(format!("Project {} is listed more than once; one loop runs per project", project.tracker_project_id));
            }
            projects.push(project);
        }
        (workspace, products) = parse_workspace_and_products(raw.workspace, raw.products, raw.teams.is_some(), !projects.is_empty(), &mut problems);
        if projects.is_empty() && products.is_empty() {
            problems.push("no [[projects]] or [[products]] are configured".to_string());
        }
        if let Some((_, repo)) = &paired {
            apply_repository_sonar(&products, repo, has_sonar, &mut implement_section, &mut problems);
        }
    }

    // A folder inside a checkout is only known once `worktrees` has been read.
    let folders: Vec<(&str, &PathBuf)> =
        [("factory_dir", &factory_dir), ("agents_dir", &agents_dir)].into_iter().filter_map(|(key, dir)| Some((key, dir.as_ref()?))).collect();
    if !folders.is_empty() {
        let mut checkouts = vec![root.to_path_buf(), worktrees_dir(root, BESIDE_MAIN)];
        checkouts.extend(workspace.as_ref().map(|w: &WorkspaceConfig| w.dir.clone()));
        if !worktrees.is_empty() {
            checkouts.push(worktrees_dir(root, &worktrees));
        }
        for (key, dir) in folders {
            if checkouts.iter().any(|c| dir.starts_with(std::fs::canonicalize(c).unwrap_or_else(|_| c.clone()))) {
                problems.push(format!("{key} {} is inside a checkout: a branch could change what Kiln reads and runs", dir.display()));
            }
        }
    }

    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Config {
        repo,
        allowed_authors,
        place,
        caps_in_flight,
        caps_awaiting_approval,
        rounds_accept,
        worktrees: worktrees_dir(root, &worktrees),
        factory_dir: factory_dir.unwrap_or_default(),
        agents_dir,
        main_checkout: root.to_path_buf(),
        done_state,
        feasible_label,
        needs_review_label,
        needs_setup_label,
        deploy_failed_label,
        bug_label,
        projects,
        products,
        workspace,
        db_path,
        tracker_token_file,
        runner,
        budget,
        deploy: deploy_section,
        intake: intake_section,
        plan: plan_section,
        ideate: ideate_section,
        feature: feature_section,
        explore: explore_section,
        exploratory_run_label,
        notify: notify_section,
        merge: merge_section,
        rounds_red,
        rounds_green,
        rounds_review,
        rounds_evidence,
        github_base,
        evidence_branch,
        linear_team,
        states,
        implement: implement_section,
        daemon,
        hooks,
        sandbox,
    })
}

/// Puts the Sonar settings `repo` has of its own over those of `[implement.sonar]`. Without that table they have nothing
/// to override, which is a problem rather than a setting silently dropped.
fn apply_repository_sonar(
    products: &[ProductConfig],
    repo: &str,
    has_sonar: bool,
    implement: &mut Result<ImplementConfig, Vec<String>>,
    problems: &mut Vec<String>,
) {
    let listed =
        products.iter().enumerate().flat_map(|(n, p)| p.repos.iter().enumerate().map(move |(m, r)| (format!("products[{}].repos[{}]", n + 1, m + 1), r)));
    let Some((at, entry)) = listed.into_iter().find(|(_, r)| r.repo.eq_ignore_ascii_case(repo)) else {
        return;
    };
    let field = match (&entry.sonar_project_key, entry.sonar_pull_requests) {
        (None, None) => return,
        (Some(_), _) => "sonar_project_key",
        (None, Some(_)) => "sonar_pull_requests",
    };
    if !has_sonar {
        problems.push(format!("{at}.{field} needs [implement.sonar]"));
    } else if let Ok(ImplementConfig { sonar: Some(sonar), .. }) = implement {
        sonar.project_key = entry.sonar_project_key.clone().unwrap_or_else(|| sonar.project_key.clone());
        sonar.pull_requests = entry.sonar_pull_requests.unwrap_or(sonar.pull_requests);
    }
}

/// With a `[workspace]`, its directory and the repository `root` is the clone of, spelled as `[[products.repos]]` has it.
fn paired_repository(raw: &RawToml, root: &Path) -> Option<(PathBuf, String)> {
    let dir = PathBuf::from(raw.workspace.as_ref()?.dir.as_deref()?);
    let found = crate::git::repos::repo_of_root(&dir, root)?;
    let listed = raw.products.iter().flat_map(|p| &p.repos).filter_map(|r| r.repo.as_deref()).find(|r| r.eq_ignore_ascii_case(&found));
    Some((dir, listed.map_or(found.clone(), str::to_string)))
}

/// One line for each `[runner]` key that is set but not read because there is a `[workspace]`; the values are not repeated.
pub fn ignored_runner_keys(kiln_toml: &Path) -> Vec<String> {
    let Some(raw) = std::fs::read_to_string(kiln_toml).ok().and_then(|s| toml::from_str::<RawToml>(&s).ok()) else {
        return Vec::new();
    };
    let Some(runner) = raw.workspace.as_ref().and(raw.runner.as_ref()) else {
        return Vec::new();
    };
    ["source_repo", "source_remote"]
        .iter()
        .filter(|key| runner.get(**key).is_some())
        .map(|key| format!("runner.{key} is ignored: with a [workspace] each repository has its own source clone"))
        .collect()
}

/// The factory folder for the checkout at `root`: the top-level `factory_dir`, or with a `[workspace]` the one of the
/// `[[products.repos]]` that `root` is a clone of. Canonical; `None` with the problem said.
fn factory_dir(raw: &RawToml, root: &Path, problems: &mut Vec<String>) -> Option<PathBuf> {
    let (key, value) = match &raw.workspace {
        None => ("factory_dir".to_string(), raw.factory_dir.as_deref()),
        Some(workspace) => {
            let dir = workspace.dir.as_deref().unwrap_or_default();
            if raw.factory_dir.is_some() {
                problems.push("factory_dir: with a [workspace] give it on each [[products.repos]]".to_string());
            }
            let Some(repo) = crate::git::repos::repo_of_root(Path::new(dir), root) else {
                problems.push(format!("{} is not a clone under the workspace {dir} (<dir>/<owner>/<name>/main), so it has no factory_dir", root.display()));
                return None;
            };
            let entry = raw.products.iter().flat_map(|p| &p.repos).find(|r| r.repo.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&repo)));
            (format!("factory_dir of the repository {repo} ([[products.repos]])"), entry.and_then(|r| r.factory_dir.as_deref()))
        }
    };
    let Some(value) = value else {
        problems.push(format!("{key} is missing"));
        return None;
    };
    checked_folder(&key, value, problems)
}

/// Whether `agents_dir` was written under a table, where it would otherwise be dropped unread.
fn agents_dir_under_a_table(raw: &RawToml) -> bool {
    raw.workspace.as_ref().is_some_and(|w| w.agents_dir.is_some())
        || raw.products.iter().any(|p| p.agents_dir.is_some() || p.repos.iter().any(|r| r.agents_dir.is_some()))
}

/// The folder a setting names that Kiln reads or runs files from: absolute, existing and with no link in it. Canonical;
/// `None` with the problem said.
fn checked_folder(key: &str, value: &str, problems: &mut Vec<String>) -> Option<PathBuf> {
    if !Path::new(value).is_absolute() {
        problems.push(format!("{key} must be an absolute path"));
        return None;
    }
    match std::fs::canonicalize(value) {
        Ok(dir) if dir.is_dir() => {
            // A link could lead into a checkout, where a branch could change what is read or run through it.
            let before = problems.len();
            refuse_links(&dir, key.split(' ').next().unwrap_or(key), problems);
            (problems.len() == before).then_some(dir)
        }
        _ => {
            problems.push(format!("{key} {value} is not a folder"));
            None
        }
    }
}

/// Says every symbolic link at or below `dir`, and what could not be looked at.
fn refuse_links(dir: &Path, key: &str, problems: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir).and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>()) {
        Ok(entries) => entries,
        Err(e) => return problems.push(format!("{} cannot be read: {e}", dir.display())),
    };
    for entry in entries {
        match entry.file_type() {
            Ok(kind) if kind.is_symlink() => problems.push(format!("{} is a link: {key} holds files and folders only", entry.path().display())),
            Ok(kind) if kind.is_dir() => refuse_links(&entry.path(), key, problems),
            Ok(_) => {}
            Err(e) => problems.push(format!("{} cannot be read: {e}", entry.path().display())),
        }
    }
}

/// Checks that the token file exists and that only its owner can use it. The
/// token itself is never read here.
fn check_token_file(path: &Path, problems: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Err(e) => problems.push(format!("tracker_token_file {} cannot be read: {e}", path.display())),
        Ok(m) if m.permissions().mode() & 0o777 != 0o600 => {
            problems.push(format!("tracker_token_file {} must have mode 0600, not {:04o}", path.display(), m.permissions().mode() & 0o777))
        }
        Ok(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::{Fixture, factory_of};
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
    fn setup() -> (Fixture, PathBuf) {
        let dir = Fixture::new(FIXTURE);
        let token = dir.path().join("token");
        fs::write(&token, "secret").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        (dir, token)
    }

    fn toml_for(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("kiln.toml");
        // A body with no factory_dir of its own names the fixture's; with a [workspace] each repository names one.
        let named = body.contains("factory_dir") || body.contains("[workspace]");
        let body = if named { body.to_string() } else { format!("factory_dir = \"{}\"\n{body}", factory_of(dir).display()) };
        fs::write(&path, body).unwrap();
        path
    }

    /// `kiln.toml` for `root` with `factory_dir` at `folder`.
    fn toml_naming(root: &Path, token: &Path, folder: &str) -> PathBuf {
        let path = root.join("kiln.toml");
        fs::write(&path, format!("factory_dir = \"{folder}\"\n{}", good_toml(token))).unwrap();
        path
    }

    #[test]
    fn config_json_is_read_from_factory_dir_not_the_checkout() {
        let (dir, token) = setup();
        fs::write(dir.path().join("config.json"), FIXTURE.replace("\"inFlight\": 5", "\"inFlight\": 9")).unwrap();
        let cfg = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads");
        assert_eq!(cfg.caps_in_flight, 5);
        assert_eq!(cfg.factory_dir, factory_of(dir.path()).canonicalize().unwrap());
    }

    #[test]
    fn a_missing_factory_dir_is_refused_by_name() {
        let (dir, token) = setup();
        let path = dir.path().join("kiln.toml");
        fs::write(&path, good_toml(&token)).unwrap();
        let problems = load(dir.path(), &path).unwrap_err().join("\n");
        assert!(problems.contains("factory_dir is missing"), "{problems}");
    }

    #[test]
    fn a_factory_dir_that_is_relative_or_no_folder_is_refused() {
        let (dir, token) = setup();
        let problems = load(dir.path(), &toml_naming(dir.path(), &token, "factory")).unwrap_err().join("\n");
        assert!(problems.contains("factory_dir must be an absolute path"), "{problems}");
        let problems = load(dir.path(), &toml_naming(dir.path(), &token, "/nowhere/at/all")).unwrap_err().join("\n");
        assert!(problems.contains("is not a folder"), "{problems}");
    }

    #[test]
    fn a_factory_dir_inside_a_checkout_is_refused() {
        let (dir, token) = setup();
        let inside = dir.path().join("inside");
        fs::create_dir_all(&inside).unwrap();
        fs::write(inside.join("config.json"), FIXTURE).unwrap();
        // Named directly, and through a link that lies outside the checkout.
        let link = factory_of(dir.path()).with_file_name("link");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        for folder in [&inside, &link] {
            let problems = load(dir.path(), &toml_naming(dir.path(), &token, folder.to_str().unwrap())).unwrap_err().join("\n");
            assert!(problems.contains("is inside a checkout"), "{problems}");
        }
    }

    #[test]
    fn a_workspace_takes_factory_dir_from_the_repository_of_the_root() {
        let (dir, token) = setup();
        let ws = dir.path().join("ws");
        for repo in ["o/app", "o/site", "o/none"] {
            fs::create_dir_all(ws.join(repo).join("main")).unwrap();
        }
        let other = factory_of(dir.path()).with_file_name("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("config.json"), FIXTURE.replace("\"inFlight\": 5", "\"inFlight\": 2")).unwrap();
        let shared = shared_agents(dir.path());
        let path = dir.path().join("kiln.toml");
        fs::write(
            &path,
            format!(
                "agents_dir = \"{}\"\nallowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n[workspace]\ndir = \"{}\"\n\
                 [[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"O/App\"\nfactory_dir = \"{}\"\n\
                 [[products.repos]]\nrepo = \"o/site\"\nfactory_dir = \"{}\"\n[[products.repos]]\nrepo = \"o/none\"\n",
                shared.display(),
                token.display(),
                ws.display(),
                factory_of(dir.path()).display(),
                other.display()
            ),
        )
        .unwrap();
        let (app, site) = (load(&ws.join("o/app/main"), &path).expect("loads"), load(&ws.join("o/site/main"), &path).expect("loads"));
        assert_eq!((app.caps_in_flight, site.caps_in_flight), (5, 2));
        let shared = Some(shared.canonicalize().unwrap());
        assert_eq!((app.agents_dir, site.agents_dir), (shared.clone(), shared));
        let problems = load(&ws.join("o/none/main"), &path).unwrap_err().join("\n");
        assert!(problems.contains("factory_dir") && problems.contains("o/none") && problems.contains("is missing"), "{problems}");
    }

    fn refusal(root: &Path, path: &Path) -> String {
        load(root, path).unwrap_err().join("\n")
    }

    #[test]
    fn a_link_inside_factory_dir_is_refused() {
        let (dir, token) = setup();
        let theirs = dir.path().join("config.json");
        fs::write(&theirs, FIXTURE).unwrap();
        let folder = factory_of(dir.path());
        let toml = toml_for(dir.path(), &good_toml(&token));
        // config.json itself, then a file further down, which the prompts and scripts are read from.
        fs::remove_file(folder.join("config.json")).unwrap();
        std::os::unix::fs::symlink(&theirs, folder.join("config.json")).unwrap();
        let problems = refusal(dir.path(), &toml);
        assert!(problems.contains("is a link"), "{problems}");
        fs::remove_file(folder.join("config.json")).unwrap();
        fs::write(folder.join("config.json"), FIXTURE).unwrap();
        fs::create_dir_all(folder.join("agents")).unwrap();
        std::os::unix::fs::symlink(&theirs, folder.join("agents/triage.md")).unwrap();
        let problems = refusal(dir.path(), &toml);
        assert!(problems.contains("agents/triage.md is a link"), "{problems}");
    }

    /// The shared prompts folder beside the checkout at `root`, made.
    fn shared_agents(root: &Path) -> PathBuf {
        let folder = root.with_file_name("shared-agents");
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// `kiln.toml` for `root` with `agents_dir` at `folder`.
    fn toml_with_agents(root: &Path, token: &Path, folder: &str) -> PathBuf {
        toml_for(root, &format!("agents_dir = \"{folder}\"\n{}", good_toml(token)))
    }

    #[test]
    fn agents_dir_is_optional_and_canonical() {
        let (dir, token) = setup();
        assert_eq!(load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads").agents_dir, None);
        let shared = shared_agents(dir.path());
        let cfg = load(dir.path(), &toml_with_agents(dir.path(), &token, shared.to_str().unwrap())).expect("loads");
        assert_eq!(cfg.agents_dir, Some(shared.canonicalize().unwrap()));
    }

    #[test]
    fn a_bad_agents_dir_is_refused_by_name() {
        let (dir, token) = setup();
        let inside = dir.path().join("agents");
        fs::create_dir_all(&inside).unwrap();
        for (value, why) in [
            ("agents", "agents_dir must be an absolute path"),
            ("/no/such/folder", "agents_dir /no/such/folder is not a folder"),
            (inside.to_str().unwrap(), "is inside a checkout"),
        ] {
            let problems = refusal(dir.path(), &toml_with_agents(dir.path(), &token, value));
            assert!(problems.contains("agents_dir") && problems.contains(why), "{value}: {problems}");
        }
    }

    #[test]
    fn agents_dir_under_a_table_is_refused_rather_than_ignored() {
        let (dir, token) = setup();
        for tail in [
            "[workspace]\ndir = \"/srv/ws\"\nagents_dir = \"/srv/agents\"\n",
            "[[products]]\nname = \"C\"\nteam = \"C\"\nagents_dir = \"/srv/agents\"\n",
            "[[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"o/app\"\nagents_dir = \"/srv/agents\"\n",
        ] {
            let problems = refusal(Path::new("/srv/ws/o/app/main"), &toml_for(dir.path(), &ws_body(&token, tail)));
            assert!(problems.contains("agents_dir is a top-level setting"), "{tail}: {problems}");
        }
    }

    #[test]
    fn a_link_inside_agents_dir_is_refused() {
        let (dir, token) = setup();
        let shared = shared_agents(dir.path());
        fs::create_dir_all(shared.join("sub")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("config.json"), shared.join("sub/triage.md")).unwrap();
        let problems = refusal(dir.path(), &toml_with_agents(dir.path(), &token, shared.to_str().unwrap()));
        assert!(problems.contains("triage.md is a link: agents_dir holds files and folders only"), "{problems}");
    }

    #[test]
    fn a_factory_dir_under_a_workspace_or_the_worktrees_folder_is_refused() {
        let (dir, token) = setup();
        let beside = dir.path().with_file_name("worktrees").join("factory");
        fs::create_dir_all(&beside).unwrap();
        fs::write(beside.join("config.json"), FIXTURE).unwrap();
        let problems = refusal(dir.path(), &toml_naming(dir.path(), &token, beside.to_str().unwrap()));
        assert!(problems.contains("is inside a checkout"), "{problems}");
        let problems = refusal(dir.path(), &toml_with_agents(dir.path(), &token, beside.to_str().unwrap()));
        assert!(problems.contains("agents_dir") && problems.contains("is inside a checkout"), "{problems}");
        // Under the workspace, in no repository's clone.
        let ws = dir.path().with_file_name("ws");
        fs::create_dir_all(ws.join("factory")).unwrap();
        fs::write(ws.join("factory/config.json"), FIXTURE).unwrap();
        let body = format!(
            "[workspace]\ndir = \"{}\"\n[[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"o/app\"\nfactory_dir = \"{}\"\n",
            ws.display(),
            ws.join("factory").display()
        );
        let problems = refusal(&ws.join("o/app/main"), &toml_for(dir.path(), &ws_body(&token, &body)));
        assert!(problems.contains("is inside a checkout"), "{problems}");
    }

    #[test]
    fn a_top_level_factory_dir_with_a_workspace_is_refused() {
        let (dir, token) = setup();
        let body = format!("factory_dir = \"/f\"\n{}", ws_body(&token, "[workspace]\ndir = \"/srv/ws\"\n"));
        let problems = refusal(Path::new("/srv/ws/o/app/main"), &toml_for(dir.path(), &body));
        assert!(problems.contains("give it on each [[products.repos]]"), "{problems}");
    }

    #[test]
    fn a_factory_dir_that_is_a_file_or_has_no_readable_config_is_refused_by_path() {
        let (dir, token) = setup();
        let config = factory_of(dir.path()).join("config.json");
        let problems = refusal(dir.path(), &toml_naming(dir.path(), &token, config.to_str().unwrap()));
        assert!(problems.contains("is not a folder"), "{problems}");
        let toml = toml_for(dir.path(), &good_toml(&token));
        fs::write(&config, "{").unwrap();
        let problems = refusal(dir.path(), &toml);
        assert!(problems.contains(&format!("{} is not valid JSON", config.display())), "{problems}");
        fs::remove_file(&config).unwrap();
        let problems = refusal(dir.path(), &toml);
        assert!(problems.contains(&format!("{} cannot be read", config.display())), "{problems}");
    }

    fn good_toml(token: &Path) -> String {
        format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n\n\
             [[projects]]\nname = \"cityloom\"\ntracker_project_id = \"p1\"\nteam = \"Cityloom\"\npaused = false\n",
            token.display()
        )
    }

    #[test]
    fn an_image_name_is_plain() {
        for good in ["kiln-toolchain:1", "kiln/toolchain:2026.12", "a"] {
            assert!(valid_image(good), "{good}");
        }
        for bad in ["", "-x", "a b", "a;b", "a$b", "a\nb"] {
            assert!(!valid_image(bad), "{bad:?}");
        }
    }

    #[test]
    fn loads_the_committed_factory_config() {
        // The real file, not a copy.
        let (dir, token) = setup();
        let body = format!("factory_dir = \"{}\"\n{}", crate::shared::testutil::committed_factory().display(), good_toml(&token));
        let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("loads");
        assert_eq!(cfg.rounds_accept, 3);
        assert_eq!(cfg.caps_in_flight, 5);
    }

    /// `kiln-workbench` reads its own table from the same file.
    #[test]
    fn a_workbench_table_is_accepted() {
        let (dir, token) = setup();
        let body = format!("{}\n[workbench]\nport = 1\nstatic_dir = \"/s\"\n", good_toml(&token));
        load(dir.path(), &toml_for(dir.path(), &body)).expect("loads");
    }

    fn ws_body(token: &Path, tail: &str) -> String {
        format!("allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n{tail}", token.display())
    }

    fn repo(repo: &str, site: Option<&str>) -> ProductRepo {
        ProductRepo { repo: repo.into(), site: site.map(str::to_string), sonar_project_key: None, sonar_pull_requests: None }
    }

    /// `load`'s problems for `tail` after the three required keys.
    fn load_problems(tail: &str) -> String {
        let (dir, token) = setup();
        load(dir.path(), &toml_for(dir.path(), &ws_body(&token, tail))).unwrap_err().join("\n")
    }

    #[test]
    fn products_parse() {
        let (dir, token) = setup();
        let body = ws_body(
            &token,
            "[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"Cityloom\"\nteam = \"Cityloom\"\npaused_projects = [\"Docs\"]\n\
             [[products.repos]]\nrepo = \"o/app\"\nfactory_dir = \"FACTORY\"\n[[products.repos]]\nrepo = \"o/site\"\nsite = \"https://a.example.org/\"\n",
        )
        .replace("FACTORY", factory_of(dir.path()).to_str().unwrap());
        let cfg = load(Path::new("/srv/ws/o/app/main"), &toml_for(dir.path(), &body)).expect("loads");
        assert!(cfg.projects.is_empty(), "load reads no Linear: resolving is a later step");
        assert_eq!(cfg.workspace.unwrap().dir, PathBuf::from("/srv/ws"));
        assert_eq!(
            cfg.products,
            [ProductConfig {
                name: "Cityloom".into(),
                team: "Cityloom".into(),
                paused_projects: vec!["Docs".into()],
                repos: vec![repo("o/app", None), repo("o/site", Some("https://a.example.org"))],
            }],
            "a trailing slash on the site is dropped"
        );
        assert_eq!(cfg.products[0].primary(), "o/app");
    }

    #[test]
    fn old_teams_table_is_refused_with_rename_hint() {
        let problems = load_problems("[[teams]]\nname = \"Cityloom\"\n");
        assert!(problems.contains("`[[teams]]` was renamed `[[products]]`"), "{problems}");
        let dir = tempfile::tempdir().unwrap();
        let err = pairings(&toml_for(dir.path(), "[workspace]\ndir = \"/srv/ws\"\n[[teams]]\nname = \"A\"\nrepo = \"o/a\"\n")).unwrap_err().join("\n");
        assert!(err.contains("`[[teams]]` was renamed `[[products]]`"), "{err}");
    }

    #[test]
    fn a_bad_product_is_refused_and_no_projects_at_all_still_is() {
        let ws = "[workspace]\ndir = \"/srv/ws\"\n";
        let r = "[[products.repos]]\nrepo = \"o/a\"\n";
        assert!(load_problems(&format!("{ws}[[products]]\nname = \" \"\nteam = \"T\"\n{r}")).contains("products[1].name is missing or blank"));
        assert!(load_problems(&format!("{ws}[[products]]\nname = \"A\"\n{r}")).contains("products[1].team is missing or blank"));
        assert!(load_problems(&format!("{ws}[[products]]\nname = \"A\"\nteam = \"T\"\npaused_projects = [\"\"]\n{r}")).contains("products[1].paused_projects"));
        let twice = format!("{ws}[[products]]\nname = \"A\"\nteam = \"T\"\n{r}[[products]]\nname = \"A\"\nteam = \"U\"\n[[products.repos]]\nrepo = \"o/b\"\n");
        assert!(load_problems(&twice).contains("product A is listed more than once"));
        let cased = twice.replacen("name = \"A\"\nteam = \"U\"", "name = \"a\"\nteam = \"U\"", 1);
        assert!(load_problems(&cased).contains("product a is listed more than once"), "{}", load_problems(&cased));
        assert!(load_problems("").contains("no [[projects]] or [[products]] are configured"));
        assert!(
            load_problems(&format!("{ws}[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\n"))
                .contains("products[1].repos[1].repo is missing or blank")
        );
    }

    #[test]
    fn product_without_repos_refused() {
        let problems = load_problems("[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n");
        assert!(problems.contains("products[1] has no [[products.repos]]"), "{problems}");
    }

    #[test]
    fn repo_in_two_products_refused() {
        let body = "[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\n\
                    [[products]]\nname = \"B\"\nteam = \"U\"\n[[products.repos]]\nrepo = \"O/A\"\n";
        let problems = load_problems(body);
        assert!(problems.contains("repo O/A is listed more than once"), "{problems}");
        let twice = "[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\n[[products.repos]]\nrepo = \"o/A\"\n";
        assert!(load_problems(twice).contains("listed more than once"));
        let dir = tempfile::tempdir().unwrap();
        assert!(pairings(&toml_for(dir.path(), body)).unwrap_err().join("\n").contains("repo O/A is listed more than once"));
    }

    #[test]
    fn team_in_two_products_refused_case_insensitively() {
        let body = "[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"Cityloom\"\n[[products.repos]]\nrepo = \"o/a\"\n\
                    [[products]]\nname = \"B\"\nteam = \"CITYLOOM\"\n[[products.repos]]\nrepo = \"o/b\"\n";
        let problems = load_problems(body);
        assert!(problems.contains("team CITYLOOM is in more than one product"), "{problems}");
    }

    #[test]
    fn product_site_needs_workspace() {
        let problems = load_problems("[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\nsite = \"https://a.example.org\"\n");
        assert!(problems.contains("products[1].repos[1].site needs [workspace]"), "{problems}");
        assert!(problems.contains("products[1].repos need [workspace]"), "{problems}");
    }

    #[test]
    fn product_site_validated_like_before() {
        let ws = "[workspace]\ndir = \"/srv/ws\"\n";
        for bad in ["http://a.example.org", "a.example.org", "https://", "https://u:p@a.example.org", "https://a b.example.org", "ftp://a.example.org"] {
            let problems = load_problems(&format!("{ws}[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\nsite = \"{bad}\"\n"));
            assert!(problems.contains("products[1].repos[1].site"), "{bad}: {problems}");
        }
    }

    #[test]
    fn pairings_lists_every_product_repo_once() {
        let dir = tempfile::tempdir().unwrap();
        let body = "[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/one\"\n[[products.repos]]\nrepo = \"o/two\"\n\
                    [[products]]\nname = \"B\"\nteam = \"U\"\n[[products.repos]]\nrepo = \"o/three\"\n";
        let p = pairings(&toml_for(dir.path(), body)).unwrap().unwrap();
        assert_eq!(p.dir, PathBuf::from("/srv/ws"));
        assert_eq!(p.repos, ["o/one", "o/two", "o/three"]);
        assert!(pairings(&toml_for(dir.path(), "[[projects]]\nname = \"p\"\n")).unwrap().is_none());
    }

    #[test]
    fn is_primary_is_the_first_repo() {
        let product = ProductConfig { name: "A".into(), team: "T".into(), paused_projects: vec![], repos: vec![repo("o/app", None), repo("o/site", None)] };
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.products = vec![product];
        cfg.repo = "O/App".into();
        assert!(cfg.is_primary(), "case-insensitive");
        cfg.repo = "o/site".into();
        assert!(!cfg.is_primary());
        cfg.repo = "o/none".into();
        assert!(!cfg.is_primary());
    }

    #[test]
    fn product_repos_are_those_of_the_product_that_lists_the_clones_repo() {
        let a = ProductConfig { name: "A".into(), team: "T".into(), paused_projects: vec![], repos: vec![repo("o/app", None), repo("o/site", None)] };
        let b = ProductConfig { name: "B".into(), team: "U".into(), paused_projects: vec![], repos: vec![repo("o/other", None)] };
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.products = vec![a, b];
        cfg.repo = "o/site".into();
        assert_eq!(cfg.product_repos(), ["o/app", "o/site"]);
        cfg.repo = "o/other".into();
        assert_eq!(cfg.product_repos(), ["o/other"]);
        cfg.repo = "o/none".into();
        assert!(cfg.product_repos().is_empty());
    }

    #[test]
    fn a_repo_name_that_could_leave_the_workspace_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../x", "a/..", "a/b/c", "a b/c", "/c", "a/"] {
            let body = format!("[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"{bad}\"\n");
            let problems = pairings(&toml_for(dir.path(), &body)).unwrap_err().join("\n");
            assert!(problems.contains(bad), "{bad}: {problems}");
            assert!(!valid_repo(bad), "{bad}");
        }
        for good in ["o/r.js", "o-1/r_2"] {
            let body = format!("[workspace]\ndir = \"/srv/ws\"\n[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"{good}\"\n");
            assert!(pairings(&toml_for(dir.path(), &body)).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_relative_workspace_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let body = "[workspace]\ndir = \"ws\"\n";
        assert!(pairings(&toml_for(dir.path(), body)).unwrap_err().join("\n").contains("workspace.dir must be an absolute path"));
    }

    #[test]
    fn projects_beside_a_workspace_are_refused() {
        let (dir, token) = setup();
        let body = format!("{}[workspace]\ndir = \"/srv/ws\"\n", good_toml(&token));
        let problems = load(dir.path(), &toml_for(dir.path(), &body)).unwrap_err().join("\n");
        assert!(problems.contains("[[projects]] cannot be used with [workspace]; list the team's projects by team"), "{problems}");
    }

    /// A station's sandbox mounts an issue's worktree by its path and clones to that path inside, where `main/..`
    /// does not resolve (there is no `main` there): the default `../worktrees` is resolved by name.
    #[test]
    fn the_worktrees_directory_is_named_without_dot_dot() {
        let (dir, token) = setup();
        let cfg = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads");
        assert!(!cfg.worktrees.components().any(|c| c == std::path::Component::ParentDir), "{}", cfg.worktrees.display());
        assert!(cfg.worktrees.is_absolute(), "{}", cfg.worktrees.display());
        // A root that is not there yet (nothing to resolve links in) is resolved by name; a relative one is kept.
        assert_eq!(worktrees_dir(Path::new("/nonexistent/ws/main"), "../worktrees"), PathBuf::from("/nonexistent/ws/worktrees"));
        assert_eq!(worktrees_dir(Path::new("nonexistent/main"), "../worktrees"), PathBuf::from("nonexistent/main/../worktrees"));
    }

    /// `..` after a link names the link target's parent, as git and the OS see it: a root reached by a link gives the
    /// same worktrees directory as its real path, whichever of the two a caller passes.
    #[test]
    fn a_root_reached_by_a_link_gives_the_worktrees_beside_its_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("data").join("main");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("link");
        std::fs::create_dir_all(&link).unwrap();
        std::os::unix::fs::symlink(&real, link.join("main")).unwrap();
        let beside_real = std::fs::canonicalize(dir.path()).unwrap().join("data").join("worktrees");
        assert_eq!(worktrees_dir(&link.join("main"), "../worktrees"), beside_real);
        assert_eq!(worktrees_dir(&real, "../worktrees"), beside_real);
    }

    #[test]
    fn the_factory_config_is_read_into_place_names() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.repo, "alandovskis/cityloom");
        assert_eq!(cfg.worktrees, fs::canonicalize(dir.path()).unwrap().parent().unwrap().join("worktrees"));
        assert_eq!(cfg.place.fallback, ["Triage", "Backlog"]);
        assert_eq!(cfg.place.closed, ["Done", "Canceled", "Duplicate"]);
        assert_eq!(cfg.place.wait_labels.len(), 4);
        assert_eq!(cfg.allowed_authors, ["alex"]);
        assert_eq!(cfg.projects[0].tracker_project_id, "p1");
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
        let factory = factory_of(dir.path()).join("config.json");
        fs::write(&factory, FIXTURE.replace("\"feasible\": \"feasible\",", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("linear.labels.feasible")), "{problems:?}");
    }

    #[test]
    fn the_new_states_are_optional_and_read_when_present() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!((cfg.place.plan_review, cfg.place.handed_back), (None, None));

        let factory = factory_of(dir.path()).join("config.json");
        let with = FIXTURE.replace("\"done\": \"Done\"", "\"done\": \"Done\", \"planReview\": \"Plan Review\", \"handedBack\": \"Handed Back\"");
        fs::write(&factory, with).unwrap();
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.place.plan_review.as_deref(), Some("Plan Review"));
        assert_eq!(cfg.place.handed_back.as_deref(), Some("Handed Back"));
    }

    #[test]
    fn the_bug_label_is_optional_and_read_when_present() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        assert_eq!(load(dir.path(), &toml).expect("loads").bug_label, None);

        let factory = factory_of(dir.path()).join("config.json");
        fs::write(&factory, FIXTURE.replace("\"blocked\": \"blocked\"", "\"blocked\": \"blocked\", \"bug\": \"Bug\"")).unwrap();
        assert_eq!(load(dir.path(), &toml).expect("loads").bug_label.as_deref(), Some("Bug"));

        fs::write(&factory, FIXTURE.replace("\"blocked\": \"blocked\"", "\"blocked\": \"blocked\", \"bug\": \" \"")).unwrap();
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("linear.labels.bug")), "{problems:?}");
    }

    #[test]
    fn a_blank_new_state_is_a_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let factory = factory_of(dir.path()).join("config.json");
        fs::write(&factory, FIXTURE.replace("\"done\": \"Done\"", "\"done\": \"Done\", \"planReview\": \"  \", \"handedBack\": 3")).unwrap();
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("linear.states.planReview")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("linear.states.handedBack")), "{problems:?}");
    }

    #[test]
    fn a_missing_deploy_failed_label_is_one_problem_not_an_empty_name() {
        let (dir, token) = setup();
        let factory = factory_of(dir.path()).join("config.json");
        fs::write(&factory, FIXTURE.replace("\"deployFailed\": \"deploy-failed\",", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let problems = load(dir.path(), &toml).unwrap_err();
        assert_eq!(problems.iter().filter(|p| p.contains("linear.labels.deployFailed")).count(), 1, "{problems:?}");
    }

    #[test]
    fn a_project_listed_twice_is_an_error() {
        let (dir, token) = setup();
        let body = format!("{}\n[[projects]]\nname = \"again\"\ntracker_project_id = \"p1\"\nteam = \"Cityloom\"\npaused = true\n", good_toml(&token));
        let toml = toml_for(dir.path(), &body);
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("p1") && p.contains("more than once")), "{problems:?}");
    }

    #[test]
    fn the_tracker_keys_name_no_tracker() {
        let (dir, token) = setup();
        let body = format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n\n\
             [[projects]]\nname = \"cityloom\"\ntracker_project_id = \"p1\"\nteam = \"Cityloom\"\n",
            token.display()
        );
        let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("loads");
        assert_eq!(cfg.tracker_token_file, token);
        assert_eq!(cfg.projects[0].tracker_project_id, "p1");
    }

    #[test]
    fn the_old_linear_key_names_are_still_read() {
        let (dir, token) = setup();
        let body = format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\nlinear_token_file = \"{}\"\n\n\
             [[projects]]\nname = \"cityloom\"\nlinear_project_id = \"p1\"\nteam = \"Cityloom\"\n",
            token.display()
        );
        let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("loads");
        assert_eq!(cfg.tracker_token_file, token);
        assert_eq!(cfg.projects[0].tracker_project_id, "p1");
    }

    #[test]
    fn a_key_given_under_both_names_is_a_problem() {
        let (dir, token) = setup();
        let body = format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{t}\"\nlinear_token_file = \"{t}\"\n\n\
             [[projects]]\nname = \"cityloom\"\ntracker_project_id = \"p1\"\nlinear_project_id = \"p1\"\nteam = \"Cityloom\"\n",
            t = token.display()
        );
        let problems = load(dir.path(), &toml_for(dir.path(), &body)).unwrap_err();
        assert!(problems.contains(&"tracker_token_file and linear_token_file are both set; keep tracker_token_file".to_string()), "{problems:?}");
        assert!(
            problems.contains(&"projects[1].tracker_project_id and projects[1].linear_project_id are both set; keep tracker_project_id".to_string()),
            "{problems:?}"
        );
    }

    #[test]
    fn a_missing_token_file_is_named_by_its_new_name() {
        let (dir, _token) = setup();
        let problems = load(dir.path(), &toml_for(dir.path(), "allowed_authors = [\"a\"]\ndb_path = \"/x\"\n")).unwrap_err();
        assert!(problems.iter().any(|p| p == "tracker_token_file is missing"), "{problems:?}");
    }

    #[test]
    fn every_problem_is_reported() {
        let (dir, _token) = setup();
        let factory = factory_of(dir.path()).join("config.json");
        let without_repo = FIXTURE.replace("\"repo\": \"alandovskis/cityloom\",", "");
        fs::write(&factory, without_repo).unwrap();
        let toml = toml_for(dir.path(), "allowed_authors = []\ndb_path = \"/var/kiln.db\"\n");
        let problems = load(dir.path(), &toml).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("github.repo")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("tracker_token_file")), "{problems:?}");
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
        assert!(problems.iter().any(|p| p == "allowed_authors must list at least one tracker user id"), "{problems:?}");
    }

    #[test]
    fn deploy_config_is_off_by_default_and_bad_values_are_named() {
        let (dir, token) = setup();
        let toml_with = |deploy: &str| toml_for(dir.path(), &format!("{}\n{deploy}", good_toml(&token)));
        let cfg = load(dir.path(), &toml_with("")).expect("loads without [deploy]");
        assert!(!cfg.deploy().expect("deploy").enabled);
        assert!(!load(dir.path(), &toml_with("[deploy]\n")).unwrap().deploy().unwrap().enabled);
        assert!(load(dir.path(), &toml_with("[deploy]\nenabled = true\n")).unwrap().deploy().unwrap().enabled);
        let cfg = load(dir.path(), &toml_with("[deploy]\nenabled = \"yes\"\n")).expect("a bad [deploy] stops no other command");
        assert_eq!(cfg.deploy().unwrap_err(), ["deploy.enabled must be true or false"]);
    }

    #[test]
    fn budget_parses_and_refuses_unknown_keys() {
        let (dir, token) = setup();
        let toml_with = |budget: &str| toml_for(dir.path(), &runner_toml(&token, &format!("{GOOD_RUNNER}{budget}")));
        let none = load(dir.path(), &toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER))).unwrap();
        assert_eq!(none.budget().unwrap().max_tokens_per_work_item, None, "no section is no cap");
        assert_eq!(none.runner().unwrap().max_tokens_per_work_item, None);
        assert_eq!(load(dir.path(), &toml_with("[budget]\n")).unwrap().budget().unwrap().max_tokens_per_work_item, None);
        let capped = load(dir.path(), &toml_with("[budget]\nmax_tokens_per_work_item = 2000000\n")).unwrap();
        assert_eq!(capped.budget().unwrap().max_tokens_per_work_item, Some(2_000_000));
        assert_eq!(capped.runner().unwrap().max_tokens_per_work_item, Some(2_000_000), "the stations read it from the runner's settings");
        for bad in ["0", "-1", "\"100\"", "2.5", "true"] {
            let cfg = load(dir.path(), &toml_with(&format!("[budget]\nmax_tokens_per_work_item = {bad}\n"))).unwrap();
            let want = ["budget.max_tokens_per_work_item must be a whole number of 1 or more"];
            assert_eq!(cfg.budget().unwrap_err(), want, "{bad}");
            // A cap that cannot be read must not leave the stations running without one.
            assert_eq!(cfg.runner().unwrap_err(), want, "{bad}");
        }
        let cfg = load(dir.path(), &toml_with("[budget]\nmax_tokens_per_work_items = 5\n")).unwrap();
        assert_eq!(cfg.budget().unwrap_err(), ["budget.max_tokens_per_work_items is not a setting of the budget"], "a misspelt key is refused");
        let cfg = load(dir.path(), &toml_for(dir.path(), &format!("budget = 5\n{}", good_toml(&token)))).unwrap();
        assert_eq!(cfg.budget().unwrap_err(), ["budget must be a table"]);
    }

    #[test]
    fn file_fix_defaults_to_true_and_false_turns_the_fix_off() {
        let (dir, token) = setup();
        let toml_with = |deploy: &str| toml_for(dir.path(), &format!("{}\n[deploy]\n{deploy}", good_toml(&token)));
        assert!(load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).unwrap().deploy().unwrap().file_fix);
        assert!(load(dir.path(), &toml_with("")).unwrap().deploy().unwrap().file_fix);
        assert!(!load(dir.path(), &toml_with("file_fix = false\n")).unwrap().deploy().unwrap().file_fix);
        let cfg = load(dir.path(), &toml_with("file_fix = \"no\"\n")).unwrap();
        assert_eq!(cfg.deploy().unwrap_err(), ["deploy.file_fix must be true or false"]);
    }

    #[test]
    fn timeout_minutes_defaults_to_120_and_must_be_positive() {
        let (dir, token) = setup();
        let toml_with = |deploy: &str| toml_for(dir.path(), &format!("{}\n[deploy]\n{deploy}", good_toml(&token)));
        let none = toml_for(dir.path(), &good_toml(&token));
        assert_eq!(load(dir.path(), &none).unwrap().deploy().unwrap().timeout_minutes, 120);
        assert_eq!(load(dir.path(), &toml_with("")).unwrap().deploy().unwrap().timeout_minutes, 120);
        assert_eq!(load(dir.path(), &toml_with("timeout_minutes = 45\n")).unwrap().deploy().unwrap().timeout_minutes, 45);
        for bad in ["0", "-1", "\"90\"", "2.5", "true"] {
            let cfg = load(dir.path(), &toml_with(&format!("timeout_minutes = {bad}\n"))).unwrap();
            assert_eq!(cfg.deploy().unwrap_err(), ["deploy.timeout_minutes must be a whole number of 1 or more"], "{bad}");
        }
        let cfg = load(dir.path(), &toml_with("timeout_minute = 5\n")).unwrap();
        assert_eq!(cfg.deploy().unwrap_err(), ["deploy.timeout_minute is not a setting of the deploy loop"], "a misspelt key is refused");
    }

    #[test]
    fn bisect_max_runs_defaults_to_three_and_zero_turns_the_search_off() {
        let (dir, token) = setup();
        let toml_with = |merge: &str| toml_for(dir.path(), &format!("{}\n[merge]\n{merge}", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml_with("")).unwrap().merge().unwrap().bisect_max_runs, 3);
        assert_eq!(load(dir.path(), &toml_with("bisect_max_runs = 5\n")).unwrap().merge().unwrap().bisect_max_runs, 5);
        let cfg = load(dir.path(), &toml_with("bisect_max_run = 2\n")).unwrap();
        assert_eq!(cfg.merge().unwrap_err(), ["merge.bisect_max_run is not a setting of the merge loop"], "a misspelt key is refused");
        assert_eq!(load(dir.path(), &toml_with("bisect_max_runs = 0\n")).unwrap().merge().unwrap().bisect_max_runs, 0, "0 is the off switch");
        for bad in ["-1", "\"3\"", "2.5", "true"] {
            let cfg = load(dir.path(), &toml_with(&format!("bisect_max_runs = {bad}\n"))).unwrap();
            assert_eq!(cfg.merge().unwrap_err(), ["merge.bisect_max_runs must be a whole number of 0 or more (0 turns the search off)"], "{bad}");
        }
    }

    #[test]
    fn merge_config_defaults_and_bad_values_are_named() {
        let (dir, token) = setup();
        let toml_with = |merge: &str| toml_for(dir.path(), &format!("{}\n[merge]\n{merge}", good_toml(&token)));
        // No section, and an empty one, give the defaults: off, beside the main checkout, 180 minutes.
        let cfg = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads without [merge]");
        let m = cfg.merge().expect("merge");
        assert!(!m.enabled);
        assert_eq!(m.integration_dir, worktrees_dir(dir.path(), BESIDE_MAIN).join("integration"));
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

    fn ideate_cfg(ideate: Option<&str>) -> Config {
        let (dir, token) = setup();
        let body = match ideate {
            Some(keys) => format!("{}\n[ideate]\n{keys}", good_toml(&token)),
            None => good_toml(&token),
        };
        load(dir.path(), &toml_for(dir.path(), &body)).expect("loads")
    }

    #[test]
    fn notify_is_read_from_its_section_and_refuses_unknown_keys() {
        let (dir, token) = setup();
        let with = |keys: &str| load(dir.path(), &toml_for(dir.path(), &format!("{}\n[notify]\n{keys}", good_toml(&token)))).expect("loads");
        let ok = with("owner = \"ada@example.com\"\n").notify.unwrap();
        assert_eq!((ok.owner.as_deref(), ok.escalate_after_hours), (Some("ada@example.com"), 4));
        assert_eq!(with("owner = \"ada@example.com\"\nbogus = 1\n").notify.unwrap_err(), ["notify.bogus is not a setting"]);
        assert!(load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).unwrap().notify.is_ok());
    }

    #[test]
    fn ideate_is_off_and_defaulted_when_absent() {
        let cfg = ideate_cfg(None);
        let i = cfg.ideate().expect("ideate");
        assert!(!i.enabled);
        assert_eq!((i.max_open, i.interval_hours), (5, 24));
        assert_eq!(cfg.ideate().unwrap(), ideate_cfg(Some("")).ideate().unwrap());
    }

    #[test]
    fn ideate_names_the_proposed_state_from_the_factory_config() {
        assert_eq!(ideate_cfg(None).ideate().unwrap().proposed_state, "Proposed");
    }

    #[test]
    fn the_ideate_team_and_product_name_follow_the_product_else_the_factory() {
        let mut cfg = crate::shared::testutil::config(vec![]);
        cfg.repo = "o/site".into();
        assert_eq!((cfg.ideate_team(), cfg.product_name()), ("Cityloom", "o/site"));
        cfg.products =
            vec![ProductConfig { name: "Web".into(), team: "WebTeam".into(), paused_projects: vec![], repos: vec![repo("o/app", None), repo("o/site", None)] }];
        assert_eq!((cfg.ideate_team(), cfg.product_name()), ("WebTeam", "Web"));
    }

    #[test]
    fn ideate_reads_its_keys() {
        let cfg = ideate_cfg(Some("enabled = true\nmax_open = 3\ninterval_hours = 6\n"));
        let i = cfg.ideate().expect("ideate");
        assert!(i.enabled);
        assert_eq!((i.max_open, i.interval_hours), (3, 6));
    }

    #[test]
    fn ideate_refuses_zero_max_open_and_zero_interval() {
        let cfg = ideate_cfg(Some("max_open = 0\ninterval_hours = 0\n"));
        assert_eq!(cfg.ideate().unwrap_err(), ["ideate.max_open must be a whole number above 0", "ideate.interval_hours must be a whole number above 0"]);
    }

    #[test]
    fn ideate_refuses_bad_types_unknown_keys_and_a_non_table() {
        let cfg = ideate_cfg(Some("enabled = \"yes\"\nmax_open = \"5\"\nmax_opened = 5\n"));
        assert_eq!(
            cfg.ideate().unwrap_err(),
            ["ideate.enabled must be true or false", "ideate.max_open must be a whole number above 0", "ideate.max_opened is not a setting"]
        );
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("ideate = 3\n{}", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml).unwrap().ideate().unwrap_err(), ["ideate must be a table"]);
    }

    const FEATURE_STATES: &str = "\"done\": \"Done\", \"ideating\": \"Ideating\", \"needsAnswers\": \"Needs answers\", \"specReview\": \"Spec review\", \"specApproved\": \"Spec approved\", \"inDelivery\": \"In delivery\"";

    fn feature_cfg(feature: Option<&str>, states: bool) -> Result<Config, Vec<String>> {
        let (dir, token) = setup();
        if states {
            fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"done\": \"Done\"", FEATURE_STATES)).unwrap();
        }
        let body = match feature {
            Some(keys) => format!("{}\n[feature]\n{keys}", good_toml(&token)),
            None => good_toml(&token),
        };
        load(dir.path(), &toml_for(dir.path(), &body))
    }

    #[test]
    fn feature_settings_default_and_refuse_unknown_keys() {
        let cfg = feature_cfg(None, false).expect("loads");
        let expected = FeatureConfig { enabled: false, question_rounds: 3, review_rounds: 3, max_per_pass: 3, max_tasks: 10, max_record_chars: 30000 };
        assert_eq!(cfg.feature(), Ok(&expected));
        assert_eq!(feature_cfg(Some(""), false).unwrap().feature(), Ok(&expected));
        // Off, the five statuses are not needed, and none are placed.
        assert_eq!(cfg.place.feature, None);

        let cfg = feature_cfg(Some("enabled = true\nquestion_rounds = 2\nreview_rounds = 4\nmax_per_pass = 5\nmax_tasks = 7\nmax_record_chars = 1000\n"), true)
            .unwrap();
        assert_eq!(
            cfg.feature(),
            Ok(&FeatureConfig { enabled: true, question_rounds: 2, review_rounds: 4, max_per_pass: 5, max_tasks: 7, max_record_chars: 1000 })
        );

        let cfg = feature_cfg(Some("enabled = \"yes\"\nmax_tasks = \"5\"\nmax_taskz = 5\nzzz = 1\n"), false).unwrap();
        assert_eq!(
            cfg.feature().unwrap_err(),
            [
                "feature.enabled must be true or false",
                "feature.max_tasks must be a whole number above 0",
                "feature.max_taskz is not a setting",
                "feature.zzz is not a setting"
            ]
        );
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("feature = 3\n{}", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml).unwrap().feature().unwrap_err(), ["feature must be a table"]);
    }

    #[test]
    fn a_zero_round_limit_is_a_problem() {
        let cfg = feature_cfg(Some("question_rounds = 0\nreview_rounds = 0\nmax_per_pass = 0\nmax_tasks = 0\nmax_record_chars = 0\n"), false).unwrap();
        assert_eq!(
            cfg.feature().unwrap_err(),
            [
                "feature.question_rounds must be a whole number above 0",
                "feature.review_rounds must be a whole number above 0",
                "feature.max_per_pass must be a whole number above 0",
                "feature.max_tasks must be a whole number above 0",
                "feature.max_record_chars must be a whole number above 0",
            ]
        );
        let cfg = feature_cfg(Some("question_rounds = -1\n"), false).unwrap();
        assert_eq!(cfg.feature().unwrap_err(), ["feature.question_rounds must be a whole number above 0"]);
    }

    #[test]
    fn feature_statuses_are_required_when_enabled() {
        // Enabled with none of the five keys: one problem per key, each naming it.
        let cfg = feature_cfg(Some("enabled = true\n"), false).unwrap();
        let problems = cfg.feature().unwrap_err();
        for key in ["ideating", "needsAnswers", "specReview", "specApproved", "inDelivery"] {
            assert!(problems.iter().any(|p| p.contains(&format!("linear.states.{key}"))), "{key}: {problems:?}");
        }
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert_eq!(cfg.place.feature, None);

        // One missing: only that one.
        let (dir, token) = setup();
        let partial = FEATURE_STATES.replace(", \"inDelivery\": \"In delivery\"", "");
        fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"done\": \"Done\"", &partial)).unwrap();
        let toml = toml_for(dir.path(), &format!("{}\n[feature]\nenabled = true\n", good_toml(&token)));
        let cfg = load(dir.path(), &toml).unwrap();
        assert_eq!(cfg.feature().unwrap_err().len(), 1);
        assert!(cfg.feature().unwrap_err()[0].contains("linear.states.inDelivery"));
        assert_eq!(cfg.place.feature, None, "a part of the five places nothing");

        // All five: read into the place settings.
        let cfg = feature_cfg(Some("enabled = true\n"), true).unwrap();
        assert!(cfg.feature().unwrap().enabled);
        assert_eq!(
            cfg.place.feature,
            Some(FeatureStates {
                ideating: "Ideating".into(),
                needs_answers: "Needs answers".into(),
                spec_review: "Spec review".into(),
                spec_approved: "Spec approved".into(),
                in_delivery: "In delivery".into(),
            })
        );

        // Off, the keys may be there or not; a blank one is still a problem, as for planReview.
        assert!(feature_cfg(None, true).unwrap().place.feature.is_some());
        let (dir, token) = setup();
        fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"done\": \"Done\"", "\"done\": \"Done\", \"ideating\": \" \"")).unwrap();
        let problems = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("linear.states.ideating")), "{problems:?}");
    }

    #[test]
    fn two_statuses_of_one_name_are_a_problem_of_the_feature_loop_naming_both() {
        let all = FEATURE_STATES.replace("\"done\"", "\"planReview\": \"Plan Review\", \"handedBack\": \"Handed Back\", \"done\"");
        let loaded = |from: &str, to: &str, enabled: bool| {
            let (dir, token) = setup();
            let states = all.replace(from, to);
            assert!(from == to || states != all, "{from}");
            fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"done\": \"Done\"", &states)).unwrap();
            load(dir.path(), &toml_for(dir.path(), &format!("{}\n[feature]\nenabled = {enabled}\n", good_toml(&token)))).unwrap()
        };
        assert!(loaded("", "", true).feature().is_ok(), "all different");
        for (from, to, a, b) in [
            ("\"Ideating\"", "\"Todo\"", "linear.states.ideating", "linear.intake"),
            ("\"Ideating\"", "\"Triage\"", "linear.states.ideating", "linear.fallback"),
            ("\"Spec approved\"", "\"In delivery\"", "linear.states.specApproved", "linear.states.inDelivery"),
            ("\"Needs answers\"", "\"Handed Back\"", "linear.states.needsAnswers", "linear.states.handedBack"),
            ("\"Spec review\"", "\"Plan Review\"", "linear.states.specReview", "linear.states.planReview"),
            ("\"Needs answers\"", "\"In Progress\"", "linear.states.needsAnswers", "linear.states.working"),
            ("\"Spec review\"", "\"In Review\"", "linear.states.specReview", "linear.states.review"),
            ("\"In delivery\"", "\"Done\"", "linear.states.inDelivery", "linear.states.done"),
            ("\"In delivery\"", "\"Canceled\"", "linear.states.inDelivery", "closed"),
            ("\"Handed Back\"", "\"Plan Review\"", "linear.states.planReview", "linear.states.handedBack"),
        ] {
            let cfg = loaded(from, to, true);
            let problems = cfg.feature().unwrap_err();
            assert_eq!(problems.len(), 1, "{from} is {to}: {problems:?}");
            assert!(problems[0].contains(a) && problems[0].contains(b) && problems[0].contains(to), "{problems:?}");
            assert!(loaded(from, to, false).feature().is_ok(), "off, it is nobody's problem");
        }
    }

    fn intake_toml(token: &Path, intake: &str) -> String {
        format!("{}\n[intake]\n{intake}", good_toml(token))
    }

    #[test]
    fn a_missing_intake_section_is_off_and_needs_no_keys() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads without [intake]");
        assert_eq!(cfg.intake(), Ok(&IntakeConfig { enabled: false }));
    }

    #[test]
    fn a_good_intake_section_is_read() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = true\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(cfg.intake().expect("intake").enabled);
    }

    #[test]
    fn enabled_must_be_a_boolean() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = \"yes\"\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.intake().unwrap_err(), ["intake.enabled must be true or false"]);
    }

    #[test]
    fn the_commands_that_never_read_intake_load_without_it() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER));
        let cfg = load(dir.path(), &toml).expect("loads without [intake]");
        assert!(cfg.runner().is_ok());
        assert!(!cfg.intake().expect("intake").enabled);
    }

    #[test]
    fn an_intake_that_is_not_a_table_is_one_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("intake = 3\n{}", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.intake().unwrap_err(), ["intake must be a table"]);
    }

    #[test]
    fn a_missing_plan_section_is_off_and_needs_no_keys() {
        let (dir, token) = setup();
        let cfg = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads without [plan]");
        assert_eq!(cfg.plan(), Ok(&PlanConfig { enabled: false, require_approval_from: None }));
    }

    #[test]
    fn a_plan_section_is_its_own_switch_apart_from_intake() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("{}\n[plan]\nenabled = true\n", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(cfg.plan().expect("plan").enabled);
        assert!(!cfg.intake().expect("intake").enabled, "[plan] does not turn intake on");
        let toml = toml_for(dir.path(), &intake_toml(&token, "enabled = true\n"));
        assert!(!load(dir.path(), &toml).unwrap().plan().expect("plan").enabled, "[intake] does not turn planning on");
    }

    #[test]
    fn require_approval_from_parses_an_rfc3339_utc_time() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("{}\n[plan]\nenabled = true\nrequire_approval_from = \"2026-12-28T00:00:00Z\"\n", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.plan(), Ok(&PlanConfig { enabled: true, require_approval_from: Some(1_798_416_000_000) }));
    }

    #[test]
    fn a_misspelt_plan_key_is_refused_rather_than_leaving_approval_off() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("{}\n[plan]\nenabled = true\nrequire_approval_form = \"2026-12-28T00:00:00Z\"\n", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("a bad [plan] stops no other command");
        assert_eq!(cfg.plan().unwrap_err(), ["plan.require_approval_form is not a setting of the plan loop"]);
    }

    #[test]
    fn a_bad_time_is_a_problem() {
        let (dir, token) = setup();
        for bad in ["\"tomorrow\"", "\"2026-12-28\"", "\"2026-12-28T00:00:00+01:00\"", "5"] {
            let toml = toml_for(dir.path(), &format!("{}\n[plan]\nrequire_approval_from = {bad}\n", good_toml(&token)));
            let problems = load(dir.path(), &toml).unwrap().plan().unwrap_err().to_vec();
            assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
            assert!(problems[0].starts_with("plan.require_approval_from must be"), "{problems:?}");
        }
    }

    #[test]
    fn a_bad_plan_section_is_one_problem() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("{}\n[plan]\nenabled = 1\n", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml).unwrap().plan().unwrap_err(), ["plan.enabled must be true or false"]);
        let toml = toml_for(dir.path(), &format!("plan = 3\n{}", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml).unwrap().plan().unwrap_err(), ["plan must be a table"]);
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
        for remote in [
            "https://user:tok@example.com/o/r.git",
            "http://tok@example.com/o/r.git",
            "HTTPS://u:p@example.com",
            "https://u:p@example.com?x=/y",
            "https://:tok@example.com/o/r.git",
            "ssh://u:tok@example.com/o/r.git",
            "u:tok@example.com:o/r.git",
        ] {
            let body = GOOD_RUNNER.replace("https://example.com/o/r.git", remote);
            let toml = toml_for(dir.path(), &runner_toml(&token, &body));
            let problems = load(dir.path(), &toml).expect("loads").runner().unwrap_err().to_vec();
            assert_eq!(problems.len(), 1, "{remote}: {problems:?}");
            assert!(problems[0].starts_with("runner.source_remote must not carry a password"), "{problems:?}");
            assert!(!problems[0].contains("tok") || problems[0].contains("token@host"), "the problem never repeats the address: {problems:?}");
        }
    }

    #[test]
    fn scp_like_ssh_and_plain_addresses_are_fine_and_an_at_sign_in_the_path_is_not_userinfo() {
        let (dir, token) = setup();
        for remote in [
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
            "git+ssh://git@github.com/o/r.git",
            "https://example.com/o/r.git",
            "https://example.com/users/@me/r.git",
            "/srv/local/r.git",
        ] {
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

    fn implement_toml(token: &Path, implement: &str) -> String {
        format!("{}\n[implement]\n{implement}", good_toml(token))
    }

    fn implement_of(body: &str) -> Result<ImplementConfig, Vec<String>> {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &implement_toml(&token, body));
        let cfg = load(dir.path(), &toml).expect("a bad [implement] never stops the other commands loading");
        cfg.implement().cloned().map_err(<[String]>::to_vec)
    }

    #[test]
    fn an_absent_implement_section_is_off_with_defaults() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        let i = cfg.implement().expect("implement");
        assert!(!i.enabled);
        assert_eq!(i.heavy_limit, 5);
        assert_eq!(i.max_import_bytes, 5 * 1024 * 1024);
        assert_eq!((i.gate_docs_timeout_min, i.gate_tests_timeout_min), (30, 120));
        assert_eq!(i.pre_implement_timeout_min, 30);
        assert_eq!(i.scratch_dir, worktrees_dir(dir.path(), BESIDE_MAIN).join("implement-scratch"));
        assert_eq!(i.logs_dir, worktrees_dir(dir.path(), BESIDE_MAIN).join("implement-logs"));
        assert_eq!(i.sonar, None);
    }

    #[test]
    fn a_good_implement_section_is_read() {
        let i = implement_of(
            "enabled = true\nscratch_dir = \"/s\"\nlogs_dir = \"/l\"\nheavy_limit = 2\n\
             gate_docs_timeout_min = 7\ngate_tests_timeout_min = 9\npre_implement_timeout_min = 4\nmax_import_bytes = 1000\n\
             [implement.sonar]\nbase_url = \"https://sonar.example\"\nproject_key = \"k\"\ntoken_file = \"/etc/sonar\"\n",
        )
        .expect("good");
        assert!(i.enabled);
        assert_eq!((i.scratch_dir, i.logs_dir), (PathBuf::from("/s"), PathBuf::from("/l")));
        assert_eq!((i.heavy_limit, i.gate_docs_timeout_min, i.gate_tests_timeout_min, i.max_import_bytes), (2, 7, 9, 1000));
        assert_eq!(i.pre_implement_timeout_min, 4);
        let sonar = i.sonar.expect("sonar");
        assert_eq!((sonar.base_url.as_str(), sonar.project_key.as_str(), sonar.token_file), ("https://sonar.example", "k", Some(PathBuf::from("/etc/sonar"))));
    }

    #[test]
    fn a_sonar_section_needs_only_a_project_key_and_defaults_to_the_public_host_without_a_token() {
        let i = implement_of("[implement.sonar]\nproject_key = \"alandovskis_cityloom\"\n").expect("good");
        let sonar = i.sonar.expect("sonar");
        assert_eq!((sonar.base_url.as_str(), sonar.token_file), ("https://sonarcloud.io", None));
        assert_eq!(implement_of("[implement.sonar]\n").unwrap_err(), ["implement.sonar.project_key is missing"]);
    }

    #[test]
    fn pull_request_analysis_is_on_unless_the_sonar_section_turns_it_off() {
        let on = implement_of("[implement.sonar]\nproject_key = \"k\"\n").expect("good");
        assert!(on.sonar.expect("sonar").pull_requests);
        let off = implement_of("[implement.sonar]\nproject_key = \"k\"\npull_requests = false\n").expect("good");
        assert!(!off.sonar.expect("sonar").pull_requests);
    }

    #[test]
    fn the_merge_paths_expect_pull_request_analysis_unless_it_is_turned_off() {
        let of = |body: &str| {
            let (dir, token) = setup();
            let toml = toml_for(dir.path(), &implement_toml(&token, body));
            load(dir.path(), &toml).expect("loads").pr_analysis()
        };
        assert!(of(""), "no [implement.sonar]");
        assert!(of("[implement.sonar]\nproject_key = \"k\"\n"));
        assert!(!of("[implement.sonar]\nproject_key = \"k\"\npull_requests = false\n"));
        assert!(of("heavy_limit = 0\n[implement.sonar]\nproject_key = \"k\"\npull_requests = false\n"), "a section that does not load turns nothing off");
    }

    #[test]
    fn each_bad_implement_key_is_one_named_problem() {
        for (body, problem) in [
            ("scratch_dir = \"rel\"", "implement.scratch_dir must be an absolute path"),
            ("logs_dir = \"rel\"", "implement.logs_dir must be an absolute path"),
            ("enabled = \"yes\"", "implement.enabled must be true or false"),
            ("heavy_limit = 0", "implement.heavy_limit must be a whole number above 0"),
            ("heavy_limit = \"5\"", "implement.heavy_limit must be a whole number above 0"),
            ("gate_docs_timeout_min = 0", "implement.gate_docs_timeout_min must be a whole number above 0"),
            ("gate_tests_timeout_min = -1", "implement.gate_tests_timeout_min must be a whole number above 0"),
            ("pre_implement_timeout_min = 0", "implement.pre_implement_timeout_min must be a whole number above 0"),
            ("max_import_bytes = 0", "implement.max_import_bytes must be a whole number above 0"),
            ("[implement.sonar]\nproject_key = \"k\"\ntoken_file = \"rel\"", "implement.sonar.token_file must be an absolute path"),
            ("[implement.sonar]\nproject_key = \"k\"\nbase_url = \"  \"", "implement.sonar.base_url must be a text that is not blank"),
            ("[implement.sonar]\nproject_key = \"k\"\npull_requests = \"no\"", "implement.sonar.pull_requests must be true or false"),
        ] {
            assert_eq!(implement_of(body).unwrap_err(), [problem], "{body}");
        }
    }

    #[test]
    fn an_implement_that_is_not_a_table_is_one_problem_and_does_not_stop_loading() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("implement = 3\n{}", good_toml(&token)));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.implement().unwrap_err(), ["implement must be a table"]);
        assert!(cfg.merge().is_ok());
    }

    #[test]
    fn the_rounds_and_names_the_implement_loop_needs_come_from_the_factory_config() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(cfg.implement().is_ok());
        assert_eq!((cfg.rounds_green, cfg.rounds_review, cfg.rounds_evidence), (3, 3, 3));
        assert_eq!((cfg.github_base.as_str(), cfg.evidence_branch.as_str(), cfg.linear_team.as_str()), ("main", "factory-evidence", "Cityloom"));
        assert_eq!(cfg.states, StateNames { working: "In Progress".into(), review: "In Review".into(), triage: "Triage".into(), done: "Done".into() });
    }

    #[test]
    fn a_missing_rounds_green_is_one_problem_for_the_implement_loop_only() {
        let (dir, token) = setup();
        fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"green\": 3, ", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("the other commands still load");
        assert_eq!(cfg.implement().unwrap_err(), ["rounds.green is missing"]);
        assert_eq!(cfg.rounds_accept, 3);
    }

    const GOOD_SANDBOX: &str = "[implement.gate_sandbox]\ncpus = 4\nmemory = \"8g\"\nred_timeout_min = 30\ngreen_timeout_min = 90\napp_timeout_min = 45\n\
                                provision_script = \"/opt/kiln/provision.sh\"\ntiles_dir = \"/srv/cityloom/tiles\"\n\
                                registries = [\"index.crates.io\", \"static.crates.io\", \"registry.npmjs.org\"]\n";

    #[test]
    fn rounds_red_is_read_from_the_factory_config() {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(cfg.implement().is_ok());
        assert_eq!(cfg.rounds_red, 3);
    }

    #[test]
    fn a_missing_rounds_red_is_reported() {
        let (dir, token) = setup();
        fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"red\": 3, ", "")).unwrap();
        let toml = toml_for(dir.path(), &good_toml(&token));
        let cfg = load(dir.path(), &toml).expect("the other commands still load");
        assert_eq!(cfg.implement().unwrap_err(), ["rounds.red is missing"]);
        assert_eq!(cfg.rounds_accept, 3);
    }

    #[test]
    fn gate_sandbox_settings_parse() {
        let i = implement_of(GOOD_SANDBOX).expect("good");
        let g = i.gate_sandbox.expect("gate_sandbox");
        assert_eq!((g.cpus, g.memory.as_str()), (4, "8g"));
        assert_eq!((g.red_timeout_min, g.green_timeout_min, g.app_timeout_min), (30, 90, 45));
        assert_eq!((g.provision_script, g.tiles_dir), (PathBuf::from("/opt/kiln/provision.sh"), PathBuf::from("/srv/cityloom/tiles")));
        assert_eq!(g.registries, ["index.crates.io", "static.crates.io", "registry.npmjs.org"]);
    }

    #[test]
    fn a_template_is_refused_and_the_message_names_the_sandbox_image() {
        for value in ["\"kiln-toolchain:1\"", "3"] {
            assert_eq!(
                implement_of(&format!("{GOOD_SANDBOX}template = {value}\n")).unwrap_err(),
                ["implement.gate_sandbox.template is no longer a setting: every sandbox is made from [sandbox].image"]
            );
        }
    }

    #[test]
    fn an_absent_gate_sandbox_is_none_and_each_bad_key_is_one_named_problem() {
        assert_eq!(implement_of("").expect("good").gate_sandbox, None);
        let p = |key: &str, value: &str| {
            GOOD_SANDBOX
                .lines()
                .map(|l| if l.starts_with(&format!("{key} = ")) { format!("{key} = {value}") } else { l.to_string() })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for (body, problem) in [
            (p("cpus", "0"), "implement.gate_sandbox.cpus must be a whole number above 0"),
            (p("cpus", "\"4\""), "implement.gate_sandbox.cpus must be a whole number above 0"),
            (p("memory", "\"8\""), "implement.gate_sandbox.memory must be a whole number followed by m or g, such as 4g"),
            (p("memory", "\"0g\""), "implement.gate_sandbox.memory must be a whole number followed by m or g, such as 4g"),
            (p("red_timeout_min", "0"), "implement.gate_sandbox.red_timeout_min must be a whole number above 0"),
            (p("green_timeout_min", "-1"), "implement.gate_sandbox.green_timeout_min must be a whole number above 0"),
            (p("app_timeout_min", "0"), "implement.gate_sandbox.app_timeout_min must be a whole number above 0"),
            (p("provision_script", "\"rel.sh\""), "implement.gate_sandbox.provision_script must be an absolute path"),
            (p("tiles_dir", "\"rel\""), "implement.gate_sandbox.tiles_dir must be an absolute path"),
            (p("tiles_dir", "3"), "implement.gate_sandbox.tiles_dir must be a text that is not blank"),
            (p("registries", "[]"), "implement.gate_sandbox.registries must hold at least one host"),
            (p("registries", "\"index.crates.io\""), "implement.gate_sandbox.registries must be a list of host names"),
            (p("registries", "[\"https://index.crates.io\"]"), "implement.gate_sandbox.registries must be a list of host names"),
            (p("registries", "[\"index.crates.io/x\"]"), "implement.gate_sandbox.registries must be a list of host names"),
            (p("registries", "[\"http://index.crates.io\"]"), "implement.gate_sandbox.registries must be a list of host names"),
            (p("registries", "[\"\"]"), "implement.gate_sandbox.registries must be a list of host names"),
        ] {
            assert_eq!(implement_of(&body).unwrap_err(), [problem], "{body}");
        }
        let missing = GOOD_SANDBOX.lines().filter(|l| !l.starts_with("cpus")).collect::<Vec<_>>().join("\n");
        assert_eq!(implement_of(&missing).unwrap_err(), ["implement.gate_sandbox.cpus is missing"]);
        assert_eq!(implement_of("gate_sandbox = 3").unwrap_err(), ["implement.gate_sandbox must be a table"]);
    }

    #[test]
    fn a_bad_section_and_a_missing_key_are_both_reported() {
        let (dir, token) = setup();
        fs::write(factory_of(dir.path()).join("config.json"), FIXTURE.replace("\"evidenceBranch\": \"factory-evidence\"", "\"x\": 1")).unwrap();
        let toml = toml_for(dir.path(), &implement_toml(&token, "heavy_limit = 0\n"));
        let cfg = load(dir.path(), &toml).expect("loads");
        assert_eq!(cfg.implement().unwrap_err(), ["implement.heavy_limit must be a whole number above 0", "github.evidenceBranch is missing"]);
    }

    #[test]
    fn the_committed_config_has_what_the_implement_loop_needs() {
        let (dir, token) = setup();
        let body = format!("factory_dir = \"{}\"\n{}", crate::shared::testutil::committed_factory().display(), good_toml(&token));
        let toml = toml_for(dir.path(), &body);
        let cfg = load(dir.path(), &toml).expect("loads");
        assert!(cfg.implement().is_ok(), "{:?}", cfg.implement());
        assert_eq!((cfg.github_base.as_str(), cfg.states.triage.as_str()), ("main", "Triage"));
    }

    fn runner_with(extra: &str) -> Result<RunnerConfig, Vec<String>> {
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &runner_toml(&token, &format!("{GOOD_RUNNER}{extra}")));
        let cfg = load(dir.path(), &toml).expect("loads");
        cfg.runner().cloned().map_err(<[String]>::to_vec)
    }

    #[test]
    fn a_station_without_an_override_gets_the_shared_runner_values() {
        let runner = runner_with("").expect("runner");
        assert!(runner.per_station.is_empty());
        assert_eq!(runner.for_station(Station::Merge), runner);
    }

    #[test]
    fn a_station_override_replaces_only_the_keys_it_gives() {
        let runner = runner_with("[runner.stations.merge]\nmodel = \"claude-opus-5\"\ntimeout_seconds = 3600\n").expect("runner");
        let merge = runner.for_station(Station::Merge);
        assert_eq!((merge.model.as_str(), merge.memory.as_str(), merge.timeout_seconds, merge.cpus), ("claude-opus-5", "4g", 3600, 2));
        assert_eq!(runner.for_station(Station::Reviewer), runner);
        let tw = runner_with("[runner.stations.test_writer]\nmemory = \"8g\"\n").expect("runner").for_station(Station::TestWriter);
        assert_eq!((tw.memory.as_str(), tw.model.as_str()), ("8g", "claude-sonnet-5-5"));
    }

    #[test]
    fn the_feature_stations_take_overrides_under_their_own_names() {
        let runner = runner_with(
            "[runner.stations.feature]\nmodel = \"claude-opus-5\"\n[runner.stations.feature_review]\nmemory = \"8g\"\n[runner.stations.breakdown]\ntimeout_seconds = 900\n[runner.stations.explore]\ntimeout_seconds = 2400\nmodel = \"claude-opus-5\"\n",
        )
        .expect("runner");
        assert_eq!(runner.for_station(Station::Feature).model, "claude-opus-5");
        assert_eq!(runner.for_station(Station::FeatureReview).memory, "8g");
        assert_eq!(runner.for_station(Station::Breakdown).timeout_seconds, 900);
        assert_eq!((runner.for_station(Station::Explore).timeout_seconds, runner.for_station(Station::Explore).model.as_str()), (2400, "claude-opus-5"));
        // The others, and the stations' own keys, are untouched.
        assert_eq!(runner.for_station(Station::Feature).memory, "4g");
        assert_eq!(runner.for_station(Station::Ideate), runner);
        assert_eq!(
            [Station::Feature, Station::FeatureReview, Station::Breakdown, Station::Explore, Station::Dedupe].map(station_key),
            ["feature", "feature_review", "breakdown", "explore", "dedupe"]
        );
        // Every station has its own key.
        let keys: std::collections::BTreeSet<_> = STATIONS.iter().map(|s| station_key(*s)).collect();
        assert_eq!(keys.len(), STATIONS.len());
        assert!(runner_with("[runner.stations.featurereview]\nmodel = \"m\"\n").is_err());
    }

    #[test]
    fn a_bad_station_override_is_one_named_problem() {
        for (extra, problem) in [
            ("[runner.stations.mege]\nmodel = \"m\"\n", "runner.stations.mege is not a station"),
            ("[runner.stations.merge]\nmodel = \" \"\n", "runner.stations.merge.model must be a text that is not blank"),
            ("[runner.stations.merge]\nmemory = \"0g\"\n", "runner.stations.merge.memory must be a whole number followed by m or g, such as 4g"),
            ("[runner.stations.merge]\ntimeout_seconds = 0\n", "runner.stations.merge.timeout_seconds must be a whole number from 1 to 9223372036854775807"),
            ("[runner.stations.merge]\ncolour = 1\n", "runner.stations.merge.colour is not a setting"),
        ] {
            assert_eq!(runner_with(extra).unwrap_err(), [problem], "{extra}");
        }
    }

    /// The shipped example with its commented settings switched on: `# [header]`, `# key = value` and continuation lines.
    ///
    /// The example's hand-listed `[[projects]]` block is dropped: a `[workspace]` refuses it.
    fn example_uncommented() -> String {
        let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/kiln.example.toml")).unwrap();
        let mut on = false;
        let mut in_projects = false;
        text.lines()
            .filter(|line| {
                if line.starts_with("[[projects]]") {
                    in_projects = true;
                }
                if line.is_empty() {
                    in_projects = false;
                }
                !in_projects
            })
            .map(|line| {
                let rest = line.strip_prefix("# ").unwrap_or("");
                let setting = rest.starts_with('[') || rest.contains(" = ") || rest.starts_with(' ');
                if rest.starts_with('[') {
                    on = true;
                }
                if line.is_empty() {
                    on = false;
                }
                if on && setting { rest.to_string() } else { line.to_string() }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_shipped_example_loads_with_its_commented_settings_switched_on() {
        let (dir, token) = setup();
        let files = sandbox_files();
        let f = files.path().display().to_string();
        let example = example_uncommented()
            .replace("/srv/kiln/factory/cityloom-site", factory_of(dir.path()).to_str().unwrap())
            .replace("/srv/kiln/factory/cityloom", factory_of(dir.path()).to_str().unwrap())
            .replace("/etc/kiln/tracker-token", &token.display().to_string())
            .replace("/etc/kiln/api-key", &format!("{f}/api-key"))
            .replace("/etc/kiln/proxy-admin-token", &format!("{f}/admin-token"))
            .replace("/etc/kiln/db-secret", &format!("{f}/db-secret"))
            .replace("/srv/kiln/policy", &format!("{f}/policy"));
        let toml = toml_for(dir.path(), &example);
        let clone = Path::new("/srv/kiln/workspace/alandovskis/cityloom/main");
        let cfg = load(clone, &toml).expect("the example loads");
        let sandbox = cfg.sandbox().expect("sandbox").expect("the example sets [sandbox]");
        assert_eq!(
            (sandbox.image.as_str(), sandbox.admin_port, sandbox.db_connection_limit, sandbox.db_statement_timeout_secs),
            ("kiln-toolchain:3", 47830, 20, 600)
        );
        assert_eq!(cfg.workspace.as_ref().map(|w| w.dir.as_path()), Some(Path::new("/srv/kiln/workspace")));
        assert_eq!(cfg.products[0].primary(), "alandovskis/cityloom");
        let i = cfg.implement().expect("implement");
        assert!(i.enabled);
        assert_eq!((i.heavy_limit, i.gate_docs_timeout_min, i.gate_tests_timeout_min, i.max_import_bytes), (5, 30, 120, 5_242_880));
        assert_eq!(i.sonar.as_ref().map(|s| s.project_key.as_str()), Some("alandovskis_cityloom"));
        let g = i.gate_sandbox.as_ref().expect("gate_sandbox");
        assert_eq!((g.cpus, g.memory.as_str(), g.red_timeout_min, g.green_timeout_min, g.app_timeout_min), (4, "8g", 30, 90, 45));
        assert_eq!(g.registries.len(), 3);
        let merge = cfg.runner().expect("runner").for_station(Station::Merge);
        assert_eq!((merge.model.as_str(), merge.timeout_seconds), ("claude-opus-5", 3600));
        assert!(cfg.intake().is_ok() && cfg.merge().is_ok());
        assert_eq!(cfg.daemon().expect("daemon").sweep_secs, 600);
        let hooks = cfg.hooks().expect("hooks ok").expect("hooks");
        assert_eq!((hooks.listen_port, hooks.public_host.as_str(), hooks.capture), (8731, "hooks.example.com", false));
    }

    #[test]
    fn daemon_and_hooks_load_with_defaults() {
        let (dir, token) = setup();
        let plain = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads");
        assert_eq!(plain.daemon().expect("daemon").sweep_secs, 600);
        assert_eq!(plain.hooks(), Ok(None));
    }

    #[test]
    fn a_bad_daemon_key_does_not_stop_load_but_daemon_returns_the_problems() {
        let (dir, token) = setup();
        let body = format!("{}\n[daemon]\nsweep_secs = 0\ncolour = 1\n", good_toml(&token));
        let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("load still succeeds");
        let problems = cfg.daemon().unwrap_err();
        assert!(problems.contains(&"daemon.sweep_secs must be a whole number above 0".to_string()), "{problems:?}");
        assert!(problems.contains(&"daemon.colour is not a setting".to_string()), "{problems:?}");
        assert!(cfg.hooks().is_ok() && cfg.merge().is_ok());
    }

    #[test]
    fn a_bad_hooks_key_does_not_stop_load_but_hooks_returns_the_problems() {
        let (dir, token) = setup();
        // A typo in [hooks] must not stop what a loop needs: load succeeds.
        let body = format!("{}\n[hooks]\nlisten = \"0.0.0.0\"\n", good_toml(&token));
        let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("load still succeeds");
        let problems = cfg.hooks().unwrap_err();
        assert!(problems.iter().any(|p| p.contains("hooks.listen")) && problems.contains(&"hooks.public_host is missing".to_string()), "{problems:?}");
        assert!(cfg.daemon().is_ok());
    }

    /// A directory holding the three secret files (mode 0600, not empty) and a policy directory with `kiln.rego`.
    fn sandbox_files() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["api-key", "admin-token", "db-secret"] {
            let path = dir.path().join(name);
            fs::write(&path, "s3cret\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::create_dir(dir.path().join("policy")).unwrap();
        fs::write(dir.path().join("policy/kiln.rego"), "package kiln\n").unwrap();
        dir
    }

    /// The `[sandbox]` body naming the files of `sandbox_files`, plus `extra`.
    fn sandbox_body(dir: &Path, extra: &str) -> String {
        format!(
            "api_key_file = \"{d}/api-key\"\nadmin_token_file = \"{d}/admin-token\"\ndb_secret_file = \"{d}/db-secret\"\npolicy_dir = \"{d}/policy\"\n{extra}",
            d = dir.display()
        )
    }

    fn sandbox_of(body: &str, home: Option<&str>, required: bool) -> Result<Option<SandboxConfig>, Vec<String>> {
        let table: toml::Value = toml::from_str(&format!("[sandbox]\n{body}")).unwrap();
        parse_sandbox(table.get("sandbox"), home.map(Path::new), required, &[])
    }

    #[test]
    fn a_secret_file_or_the_state_dir_inside_a_folder_sandboxes_mount_is_refused() {
        let files = sandbox_files();
        let d = files.path();
        let inside = |body: &str, folder: &Path| {
            let table: toml::Value = toml::from_str(&format!("[sandbox]\n{body}")).unwrap();
            parse_sandbox(table.get("sandbox"), None, true, &[("the main checkout", folder.to_path_buf())])
        };
        let body = sandbox_body(d, "state_dir = \"/nonexistent/state\"\n");
        // The folder that holds the three files: one problem each, naming the setting, the path and the folder, and never a value.
        let problems = inside(&body, d).unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
        for (problem, (key, file)) in problems.iter().zip([("api_key_file", "api-key"), ("admin_token_file", "admin-token"), ("db_secret_file", "db-secret")]) {
            let start = format!("sandbox.{key} {} is inside the main checkout ({})", d.join(file).display(), d.display());
            assert!(problem.starts_with(&start) && !problem.contains("s3cret"), "{problem}");
        }
        // A folder beside them, one whose name only starts the same, and one that is not there, hold none of them.
        fs::create_dir(d.join("repo")).unwrap();
        fs::create_dir(d.join("api")).unwrap();
        for folder in ["repo", "api", "nowhere"] {
            assert!(inside(&body, &d.join(folder)).is_ok(), "{folder}");
        }
        // What counts is where a path leads: through a link of the setting's, through one of the folder's, and `..`.
        fs::rename(d.join("api-key"), d.join("repo/api-key")).unwrap();
        std::os::unix::fs::symlink(d.join("repo/api-key"), d.join("api-key")).unwrap();
        std::os::unix::fs::symlink(d.join("repo"), d.join("link")).unwrap();
        for folder in ["repo", "link", "policy/../repo"] {
            let problems = inside(&body, &d.join(folder)).unwrap_err();
            assert!(problems.len() == 1 && problems[0].starts_with("sandbox.api_key_file "), "{folder}: {problems:?}");
        }
        // The state directory need not exist yet: the part that does says where it will be.
        fs::remove_file(d.join("api-key")).unwrap();
        fs::rename(d.join("repo/api-key"), d.join("api-key")).unwrap();
        for state in ["repo", "repo/new/state", "link/state", "policy/../link/new/../state"] {
            let body = sandbox_body(d, &format!("state_dir = \"{}\"\n", d.join(state).display()));
            let problems = inside(&body, &d.join("repo")).unwrap_err();
            assert!(problems.len() == 1 && problems[0].starts_with("sandbox.state_dir "), "{state}: {problems:?}");
        }
    }

    #[test]
    fn the_folders_sandboxes_mount_are_the_checkout_the_worktrees_the_source_repository_and_the_tiles() {
        let (dir, token) = setup();
        let outside = sandbox_files();
        let beside = tempfile::tempdir().unwrap();
        let (source, tiles) = (beside.path().join("source"), beside.path().join("tiles"));
        let gate = GOOD_SANDBOX.replace("/srv/cityloom/tiles", tiles.to_str().unwrap());
        let runner = GOOD_RUNNER.replace("/srv/cityloom", source.to_str().unwrap());
        let problems_with = |state: &Path| {
            let sandbox = sandbox_body(outside.path(), &format!("state_dir = \"{}\"\n", state.display()));
            let body = format!("{}\n{gate}\n[sandbox]\n{sandbox}", runner_toml(&token, &runner));
            let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("a bad [sandbox] never stops another command loading");
            cfg.implement().expect("[implement] reads");
            cfg.sandbox().map(|_| ()).map_err(<[String]>::to_vec)
        };
        assert_eq!(problems_with(&outside.path().join("state")), Ok(()));
        for (folder, what) in [
            (dir.path().to_path_buf(), "the main checkout"),
            (worktrees_dir(dir.path(), BESIDE_MAIN), "the worktrees"),
            (source, "runner.source_repo"),
            (tiles, "implement.gate_sandbox.tiles_dir"),
        ] {
            let problems = problems_with(&folder.join("state")).unwrap_err();
            assert!(problems.len() == 1 && problems[0].contains(&format!("is inside {what} (")), "{what}: {problems:?}");
        }
    }

    #[test]
    fn the_sandbox_table_reads_with_its_defaults() {
        let files = sandbox_files();
        let d = files.path();
        let sandbox = sandbox_of(&sandbox_body(d, ""), Some("/home/kiln"), true).expect("reads").expect("present");
        assert_eq!(
            sandbox,
            SandboxConfig {
                image: "kiln-toolchain:3".into(),
                api_key_file: d.join("api-key"),
                admin_token_file: d.join("admin-token"),
                db_secret_file: d.join("db-secret"),
                policy_dir: d.join("policy"),
                state_dir: PathBuf::from("/home/kiln/.local/share/kiln/proxy"),
                admin_port: 47830,
                db_connection_limit: 20,
                db_statement_timeout_secs: 600,
            }
        );
        let extra = "image = \"kiln-toolchain:3\"\nstate_dir = \"~/proxy-state\"\nadmin_port = 4000\ndb_connection_limit = 5\ndb_statement_timeout_secs = 30\n";
        let set = sandbox_of(&sandbox_body(d, extra), Some("/home/kiln"), true).unwrap().unwrap();
        assert_eq!(
            (set.image.as_str(), set.state_dir, set.admin_port, set.db_connection_limit, set.db_statement_timeout_secs),
            ("kiln-toolchain:3", PathBuf::from("/home/kiln/proxy-state"), 4000, 5, 30)
        );
    }

    #[test]
    fn a_secret_file_path_is_required() {
        let files = sandbox_files();
        let d = files.path();
        let problems = sandbox_of(&format!("policy_dir = \"{}/policy\"\n", d.display()), Some("/home/kiln"), true).unwrap_err();
        assert_eq!(problems, ["sandbox.api_key_file is missing", "sandbox.admin_token_file is missing", "sandbox.db_secret_file is missing"]);
    }

    #[test]
    fn a_secret_file_must_be_a_non_empty_regular_file_only_its_owner_can_use() {
        let files = sandbox_files();
        let d = files.path();
        let mode = |name: &str, mode: u32| fs::set_permissions(d.join(name), fs::Permissions::from_mode(mode)).unwrap();
        mode("api-key", 0o400);
        assert!(sandbox_of(&sandbox_body(d, ""), Some("/h"), true).is_ok(), "0400 is owner-only");
        mode("api-key", 0o640);
        mode("admin-token", 0o604);
        fs::write(d.join("db-secret"), "").unwrap();
        let problems = sandbox_of(&sandbox_body(d, ""), Some("/h"), true).unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].starts_with("sandbox.api_key_file ") && problems[0].contains("0640"), "{problems:?}");
        assert!(problems[1].starts_with("sandbox.admin_token_file ") && problems[1].contains("0604"), "{problems:?}");
        assert!(problems[2].starts_with("sandbox.db_secret_file ") && problems[2].contains("is empty"), "{problems:?}");
        assert!(problems.iter().all(|p| !p.contains("s3cret")), "no secret in a problem");
        fs::remove_file(d.join("admin-token")).unwrap();
        fs::create_dir(d.join("api-key-dir")).unwrap();
        let body = sandbox_body(d, "").replace("/api-key\"", "/api-key-dir\"");
        let problems = sandbox_of(&body, Some("/h"), true).unwrap_err();
        assert!(problems.iter().any(|p| p.starts_with("sandbox.api_key_file ") && p.contains("not a regular file")), "{problems:?}");
        assert!(problems.iter().any(|p| p.starts_with("sandbox.admin_token_file ") && p.contains("cannot be read")), "{problems:?}");
    }

    #[test]
    fn the_policy_dir_must_hold_kiln_rego() {
        let files = sandbox_files();
        let d = files.path();
        fs::remove_file(d.join("policy/kiln.rego")).unwrap();
        let problems = sandbox_of(&sandbox_body(d, ""), Some("/h"), true).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("sandbox.policy_dir ") && problems[0].contains("kiln.rego"), "{problems:?}");
        let body = sandbox_body(d, "").replace("/policy\"", "/nowhere\"");
        assert!(sandbox_of(&body, Some("/h"), true).unwrap_err()[0].contains("is not a directory"));
    }

    #[test]
    fn the_state_dir_need_not_exist_but_paths_must_be_absolute() {
        let files = sandbox_files();
        let d = files.path();
        let ok = sandbox_of(&sandbox_body(d, "state_dir = \"/nonexistent/state\"\n"), None, true);
        assert_eq!(ok.unwrap().unwrap().state_dir, PathBuf::from("/nonexistent/state"));
        let problems = sandbox_of(&sandbox_body(d, "state_dir = \"relative\"\n"), None, true).unwrap_err();
        assert_eq!(problems, ["sandbox.state_dir must be an absolute path, or start with ~/"]);
        let problems = sandbox_of(&sandbox_body(d, ""), None, true).unwrap_err();
        assert_eq!(problems, ["sandbox.state_dir needs the home directory, and HOME is not set to an absolute path"]);
        // An empty or relative HOME would make a path relative to wherever Kiln was started.
        for home in ["", "home/kiln"] {
            let problems = sandbox_of(&sandbox_body(d, ""), Some(home), true).unwrap_err();
            assert_eq!(problems, ["sandbox.state_dir needs the home directory, and HOME is not set to an absolute path"], "{home:?}");
        }
    }

    #[test]
    fn bad_sandbox_keys_are_one_problem_each() {
        let files = sandbox_files();
        let extra = "image = \"-x\"\nadmin_port = 70000\ndb_connection_limit = 0\ndb_statement_timeout_secs = \"1\"\ncolour = 1\n";
        let problems = sandbox_of(&sandbox_body(files.path(), &format!("state_dir = \"/s\"\n{extra}")), None, true).unwrap_err();
        assert_eq!(
            problems,
            [
                "sandbox.image must be an image name such as kiln-toolchain:3",
                "sandbox.admin_port must be a whole number from 1 to 65535",
                "sandbox.db_connection_limit must be a whole number above 0",
                "sandbox.db_statement_timeout_secs must be a whole number above 0",
                "sandbox.colour is not a setting",
            ]
        );
        assert_eq!(parse_sandbox(Some(&toml::Value::Integer(3)), None, true, &[]).unwrap_err(), ["sandbox must be a table"]);
    }

    #[test]
    fn the_sandbox_is_required_only_while_a_loop_that_makes_sandboxes_is_enabled() {
        let (dir, token) = setup();
        let sandbox = |cfg: &Config| cfg.sandbox().map(|s| s.is_some()).map_err(<[String]>::to_vec);
        let off = load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads");
        assert_eq!(sandbox(&off), Ok(false), "nothing enabled: no table, no problem");
        for section in ["[implement]\nenabled = true\n", "[intake]\nenabled = true\n", "[ideate]\nenabled = true\n"] {
            let body = format!("{}\n{section}", good_toml(&token));
            let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("a missing [sandbox] never stops another command loading");
            let problems = cfg.sandbox().unwrap_err();
            assert_eq!(problems.len(), 1, "{section}: {problems:?}");
            assert!(problems[0].starts_with("[sandbox] is missing") && problems[0].contains("implement"), "{problems:?}");
            let files = sandbox_files();
            let body = format!("{body}\n[sandbox]\n{}", sandbox_body(files.path(), "state_dir = \"/s\"\n"));
            let cfg = load(dir.path(), &toml_for(dir.path(), &body)).expect("loads");
            assert_eq!(sandbox(&cfg), Ok(true), "{section}");
        }
        let files = sandbox_files();
        let body = format!("{}\n[sandbox]\n{}", good_toml(&token), sandbox_body(files.path(), "state_dir = \"/s\"\n"));
        assert_eq!(sandbox(&load(dir.path(), &toml_for(dir.path(), &body)).unwrap()), Ok(true), "given while off, it is still read");
    }

    #[test]
    fn the_sandbox_is_required_while_the_feature_loop_is_enabled() {
        let cfg = feature_cfg(Some("enabled = true\n"), true).expect("loads");
        assert!(cfg.feature().is_ok_and(|f| f.enabled));
        let problems = cfg.sandbox().unwrap_err();
        assert!(problems.len() == 1 && problems[0].starts_with("[sandbox] is missing") && problems[0].contains("[feature]"), "{problems:?}");
        assert_eq!(feature_cfg(Some("enabled = false\n"), true).expect("loads").sandbox().map_err(<[String]>::to_vec), Ok(None));
    }

    const EXPLORE_KEYS: &str = "\"done\": \"Done\", \"bugReview\": \"Bug review\"";

    fn explore_cfg(explore: Option<&str>, keys: bool) -> Result<Config, Vec<String>> {
        let (dir, token) = setup();
        if keys {
            let json = FIXTURE
                .replace("\"done\": \"Done\"", EXPLORE_KEYS)
                .replace("\"blocked\": \"blocked\"", "\"blocked\": \"blocked\", \"bug\": \"Bug\", \"exploratoryRun\": \"Exploratory run\"");
            fs::write(factory_of(dir.path()).join("config.json"), json).unwrap();
        }
        let body = match explore {
            Some(keys) => format!("{}\n[explore]\n{keys}", good_toml(&token)),
            None => good_toml(&token),
        };
        load(dir.path(), &toml_for(dir.path(), &body))
    }

    #[test]
    fn explore_settings_default_and_refuse_unknown_keys() {
        let cfg = explore_cfg(None, false).expect("loads");
        let expected = crate::loops::explore::testkit::settings(false);
        assert_eq!(cfg.explore(), Ok(&expected));
        assert_eq!(explore_cfg(Some(""), false).unwrap().explore(), Ok(&expected));
        assert_eq!(cfg.place.bug_review, None);
        assert_eq!(cfg.exploratory_run_label, None);

        let cfg = explore_cfg(
            Some("enabled = true\ninterval_hours = 12\nmax_turns = 5\nmax_minutes = 6\ncrawl_minutes = 7\nmax_candidates = 8\nmax_bugs = 2\nmax_failed_runs = 4\nknown_items_max = 50\n"),
            true,
        )
        .expect("loads");
        assert_eq!(
            cfg.explore(),
            Ok(&ExploreConfig {
                enabled: true,
                interval_hours: 12,
                max_turns: 5,
                max_minutes: 6,
                crawl_minutes: 7,
                max_candidates: 8,
                max_bugs: 2,
                max_failed_runs: 4,
                known_items_max: 50
            })
        );
        assert_eq!(cfg.place.bug_review.as_deref(), Some("Bug review"));
        assert_eq!(cfg.exploratory_run_label.as_deref(), Some("Exploratory run"));

        let cfg = explore_cfg(Some("enabled = \"yes\"\nmax_bugs = \"5\"\nmax_bugz = 5\n"), false).unwrap();
        assert_eq!(
            cfg.explore().unwrap_err(),
            ["explore.enabled must be true or false", "explore.max_bugs must be a whole number above 0", "explore.max_bugz is not a setting"]
        );
        let (dir, token) = setup();
        let toml = toml_for(dir.path(), &format!("explore = 3\n{}", good_toml(&token)));
        assert_eq!(load(dir.path(), &toml).unwrap().explore().unwrap_err(), ["explore must be a table"]);
    }

    #[test]
    fn a_zero_or_negative_explore_limit_is_refused() {
        for key in ["interval_hours", "max_turns", "max_minutes", "crawl_minutes", "max_candidates", "max_bugs", "max_failed_runs", "known_items_max"] {
            for value in ["0", "-1"] {
                let cfg = explore_cfg(Some(&format!("{key} = {value}\n")), false).unwrap();
                assert_eq!(cfg.explore().unwrap_err(), [format!("explore.{key} must be a whole number above 0")], "{key} = {value}");
            }
        }
    }

    #[test]
    fn the_status_and_labels_are_required_when_explore_is_enabled() {
        let cfg = explore_cfg(Some("enabled = true\n"), false).unwrap();
        let problems = cfg.explore().unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
        for key in ["linear.states.bugReview", "linear.labels.exploratoryRun", "linear.labels.bug"] {
            assert!(problems.iter().any(|p| p.contains(key)), "{key}: {problems:?}");
        }
        // Off, the missing keys are nobody's problem.
        assert!(explore_cfg(Some("enabled = false\n"), false).unwrap().explore().is_ok());
        assert!(explore_cfg(Some("enabled = true\n"), true).unwrap().explore().is_ok_and(|e| e.enabled));
    }

    #[test]
    fn bug_review_must_differ_from_every_other_status_when_explore_is_enabled() {
        for (from, other) in [("\"working\": \"In Progress\"", "linear.states.working"), ("\"review\": \"In Review\"", "linear.states.review")] {
            let (dir, token) = setup();
            let name = from.split(": ").nth(1).unwrap();
            let json = FIXTURE
                .replace("\"done\": \"Done\"", &format!("\"done\": \"Done\", \"bugReview\": {name}"))
                .replace("\"blocked\": \"blocked\"", "\"blocked\": \"blocked\", \"bug\": \"Bug\", \"exploratoryRun\": \"Run\"");
            fs::write(factory_of(dir.path()).join("config.json"), json).unwrap();
            let toml = toml_for(dir.path(), &format!("{}\n[explore]\nenabled = true\n", good_toml(&token)));
            let problems = load(dir.path(), &toml).unwrap().explore().unwrap_err().to_vec();
            assert!(problems.iter().any(|p| p.contains("linear.states.bugReview") && p.contains(other)), "{other}: {problems:?}");
        }
    }

    #[test]
    fn the_sandbox_is_required_while_the_explore_loop_is_enabled() {
        let cfg = explore_cfg(Some("enabled = true\n"), true).expect("loads");
        let problems = cfg.sandbox().unwrap_err();
        assert!(problems.len() == 1 && problems[0].starts_with("[sandbox] is missing") && problems[0].contains("[explore]"), "{problems:?}");
        assert_eq!(explore_cfg(Some("enabled = false\n"), true).expect("loads").sandbox().map_err(<[String]>::to_vec), Ok(None));
    }

    /// A workspace with repositories `O/App` and `o/site`, their clones' folders, and `runner` as the `[runner]` body.
    fn paired_toml(dir: &Path, token: &Path, runner: &str, app_extra: &str, tail: &str) -> (PathBuf, PathBuf) {
        let ws = dir.join("ws");
        for repo in ["O/App", "o/site"] {
            fs::create_dir_all(ws.join(repo).join("main")).unwrap();
        }
        let factory = factory_of(dir).display().to_string();
        let path = dir.join("kiln.toml");
        fs::write(
            &path,
            format!(
                "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n[workspace]\ndir = \"{}\"\n\
                 [[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"O/App\"\nfactory_dir = \"{factory}\"\n{app_extra}\
                 [[products.repos]]\nrepo = \"o/site\"\nfactory_dir = \"{factory}\"\n[runner]\n{runner}{tail}",
                token.display(),
                ws.display(),
            ),
        )
        .unwrap();
        (ws, path)
    }

    const PAIRED_RUNNER: &str = "model = \"m\"\ncpus = 2\nmemory = \"4g\"\ntimeout_seconds = 900\nrestricted_uid = 2001\n";

    #[test]
    fn each_repository_of_a_workspace_has_its_own_source_clone() {
        let (dir, token) = setup();
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "", "");
        for repo in ["O/App", "o/site"] {
            let cfg = load(&ws.join(repo).join("main"), &path).expect("loads");
            let runner = cfg.runner().expect("needs no source keys");
            assert_eq!(runner.source_repo, ws.join(repo).join("source"));
            assert_eq!(runner.source_remote, format!("https://github.com/{repo}.git"));
        }
    }

    #[test]
    fn a_workspace_ignores_the_source_keys_and_says_so() {
        let (dir, token) = setup();
        let set = format!("{PAIRED_RUNNER}source_repo = \"not/absolute\"\nsource_remote = \"https://u:p@example.com/x.git\"\n");
        let (ws, path) = paired_toml(dir.path(), &token, &set, "", "");
        let cfg = load(&ws.join("o/site/main"), &path).expect("loads");
        assert_eq!(cfg.runner().expect("ignored, not checked").source_repo, ws.join("o/site/source"));
        let warnings = ignored_runner_keys(&path);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("runner.source_repo") && warnings[1].contains("runner.source_remote"), "{warnings:?}");
        assert!(warnings.iter().all(|w| !w.contains("u:p")), "no value is repeated");
    }

    #[test]
    fn without_a_workspace_no_source_key_is_ignored() {
        let (dir, token) = setup();
        assert!(ignored_runner_keys(&toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER))).is_empty());
    }

    #[test]
    fn the_source_remote_is_spelled_as_the_configuration_spells_the_repository() {
        let (dir, token) = setup();
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "", "");
        fs::create_dir_all(ws.join("o/app/main")).unwrap();
        let cfg = load(&ws.join("o/app/main"), &path).expect("loads");
        let runner = cfg.runner().unwrap();
        assert_eq!(runner.source_remote, "https://github.com/O/App.git");
        assert_eq!(runner.source_repo, ws.join("O/App/source"));
    }

    const SONAR: &str = "[implement.sonar]\nproject_key = \"global\"\n";

    #[test]
    fn a_repository_overrides_the_sonar_project() {
        let (dir, token) = setup();
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "sonar_project_key = \"o_app\"\nsonar_pull_requests = false\n", SONAR);
        let app = load(&ws.join("O/App/main"), &path).expect("loads");
        let sonar = app.implement().unwrap().sonar.clone().unwrap();
        assert_eq!((sonar.project_key.as_str(), sonar.pull_requests, sonar.base_url.as_str()), ("o_app", false, "https://sonarcloud.io"));
        assert!(!app.pr_analysis());
        let site = load(&ws.join("o/site/main"), &path).expect("loads");
        let sonar = site.implement().unwrap().sonar.clone().unwrap();
        assert_eq!((sonar.project_key.as_str(), sonar.pull_requests), ("global", true));
    }

    #[test]
    fn a_sonar_key_without_the_sonar_table_is_refused() {
        let (dir, token) = setup();
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "sonar_project_key = \"o_app\"\n", "");
        let problems = load(&ws.join("O/App/main"), &path).unwrap_err().join("\n");
        assert!(problems.contains("sonar_project_key") && problems.contains("[implement.sonar]"), "{problems}");
    }

    #[test]
    fn a_sonar_key_that_is_blank_or_not_a_key_is_refused() {
        let (dir, token) = setup();
        for bad in ["", "a b", "a&component=x"] {
            let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, &format!("sonar_project_key = \"{bad}\"\n"), SONAR);
            let problems = load(&ws.join("O/App/main"), &path).unwrap_err().join("\n");
            assert!(problems.contains("products[1].repos[1].sonar_project_key"), "{bad:?}: {problems}");
        }
    }

    #[test]
    fn a_sonar_key_needs_a_workspace() {
        let problems = load_problems("[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\nsonar_project_key = \"k\"\n");
        assert!(problems.contains("products[1].repos[1].sonar_project_key needs [workspace]"), "{problems}");
    }

    #[test]
    fn a_secret_inside_a_workspaces_source_clone_is_named_as_that() {
        let (dir, token) = setup();
        let outside = sandbox_files();
        let ws = dir.path().join("ws");
        let state = ws.join("O/App/source/state");
        let sandbox = sandbox_body(outside.path(), &format!("state_dir = \"{}\"\n", state.display()));
        let tail = format!("[implement]\nenabled = false\n[sandbox]\n{sandbox}");
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "", &tail);
        let cfg = load(&ws.join("O/App/main"), &path).expect("loads");
        let problems = cfg.sandbox().map(|_| ()).unwrap_err().join("\n");
        assert!(problems.contains("is inside the source clone (") && !problems.contains("runner.source_repo"), "{problems}");
    }
}
