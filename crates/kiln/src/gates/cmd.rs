//! The gates as commands: `gate.py docs` built as a host command for the issue's worktree, and the red, green and tests gates built as
//! jobs for the gate sandbox (the only place branch code runs), run as background steps (`bgstep`), and their verdicts read back. A gate runs on the host with an allow-listed
//! environment (`workspace::host_env`, one filter for every host command), in the issue's own worktree, never inside
//! the sandbox. The gate script is the main checkout's, not the branch's.
//!
//! Where a gate's files go: the docs gate's logs under `<logs_dir>/clm-<n>/`; the tests gate's everything (logs, the
//! plan's faults, the full report) under `<scratch_dir>/clm-<n>/`, never under the logs: the test-writer is shown the
//! logs' folder and must never see a fault or the full report. Both folders must lie outside the main checkout and
//! outside every `clm-<n>` worktree, since a gate needs a clean worktree and a log in it would be a change.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::config::{Config, GateSandboxConfig};
use crate::gates::faults;
use crate::gates::sandbox::{GateSandboxJob, valid_job};
use crate::implement::workspace::{host_env, issue_number, lies_inside};
use crate::shared::bgstep::StepFiles;
use crate::shared::shell::Cmd;

/// How many characters of a head name a log file.
const SHORT_HEAD: usize = 8;
/// How many files of one name may exist (`-2` … `-999`) before the naming gives up.
const MAX_SUFFIX: u32 = 999;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    /// An issue, base, head or file that is not what it must be (the reason names which, never a secret).
    Invalid(String),
    /// A log or scratch folder where a gate must not write.
    Unsafe(String),
    Io(String),
    /// `[implement]` does not load.
    Config(String),
}

/// A gate ready to start: the lease's step name, the command and the files its output goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRun {
    pub step: &'static str,
    pub cmd: Cmd,
    pub files: StepFiles,
}

/// A gate to run in the gate sandbox: the lease's step name, the validated job the subcommand takes and the files its output goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRun {
    pub step: &'static str,
    pub job: GateSandboxJob,
    pub files: StepFiles,
}

/// What the sandboxed gates take from `[implement.gate_sandbox]` and `[runner]`: the minutes each may run and the restricted user's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxLimits {
    pub red_timeout: Duration,
    pub green_timeout: Duration,
    pub restricted_uid: u32,
}

impl SandboxLimits {
    pub fn new(cfg: &GateSandboxConfig, restricted_uid: u32) -> SandboxLimits {
        let minutes = |m: u32| Duration::from_secs(u64::from(m) * 60);
        SandboxLimits {
            red_timeout: minutes(cfg.red_timeout_min),
            green_timeout: minutes(cfg.green_timeout_min),
            restricted_uid,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    Pass,
    /// The gate's whole standard output (its first line is `FAIL ...`).
    Fail(String),
    /// The gate's whole standard output without its trailing newline (`REFUSED ...`), which `needs_setup` reads.
    Refused(String),
    /// The gate crashed, was killed, or says one thing and exits another: nothing is known about the change.
    NoVerdict,
}

#[derive(Debug, Clone)]
pub struct GateCmd {
    /// The main checkout, where `.claude/factory/gate.py` is.
    pub main: PathBuf,
    /// The folder of the `clm-<n>` worktrees.
    pub worktrees: PathBuf,
    pub logs_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub docs_timeout: Duration,
    pub tests_timeout: Duration,
    /// The environment the gates filter their own from: Kiln's.
    pub parent_env: Vec<(String, String)>,
}

fn invalid(what: &str, value: &str) -> GateError {
    GateError::Invalid(format!("{what} {value:?} is not allowed"))
}

fn hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A base the gate takes as a revision: not empty, not an option, no space or control character.
pub(crate) fn plain_ref(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl GateCmd {
    pub fn from_config(cfg: &Config) -> Result<GateCmd, GateError> {
        let implement = cfg
            .implement()
            .map_err(|problems| GateError::Config(problems.join("; ")))?;
        Ok(GateCmd {
            main: cfg.main_checkout.clone(),
            worktrees: cfg.worktrees.clone(),
            logs_dir: implement.logs_dir.clone(),
            scratch_dir: implement.scratch_dir.clone(),
            docs_timeout: Duration::from_secs(u64::from(implement.gate_docs_timeout_min) * 60),
            tests_timeout: Duration::from_secs(u64::from(implement.gate_tests_timeout_min) * 60),
            parent_env: std::env::vars().collect(),
        })
    }

    /// The docs gate for the issue's worktree `wt` at `head`, in review round `round`; logs under `<logs_dir>/clm-<n>/`.
    /// `database_url` is the issue's database: always passed by the pass, so a gate never inherits Kiln's own.
    #[allow(clippy::too_many_arguments)]
    pub fn docs(
        &self,
        issue: &str,
        wt: &Path,
        base: &str,
        round: u32,
        head: &str,
        port: u16,
        database_url: Option<&str>,
    ) -> Result<GateRun, GateError> {
        let name = self.check(issue, base, head)?;
        let dir = self.issue_dir(&self.logs_dir, &name, wt)?;
        let files = free_files(&dir, "docs", round, head)?;
        Ok(self.run(
            "docs",
            wt,
            base,
            Vec::new(),
            files,
            self.docs_timeout,
            port,
            database_url,
        ))
    }

    /// The red gate for the issue's worktree `wt` at `head`, as a job for the gate sandbox; logs under `<logs_dir>/clm-<n>/`. The issue's
    /// database is not an argument: the sandbox makes its own.
    #[allow(clippy::too_many_arguments)] // a gate's whole request
    pub fn red(
        &self,
        limits: &SandboxLimits,
        issue: &str,
        wt: &Path,
        base: &str,
        round: u32,
        head: &str,
        port: u16,
    ) -> Result<SandboxRun, GateError> {
        self.sandbox_run(
            "red", limits, issue, wt, base, round, head, port, None, None,
        )
    }

    /// The green gate, as `red`, against the red commit `red_sha`.
    #[allow(clippy::too_many_arguments)] // a gate's whole request
    pub fn green(
        &self,
        limits: &SandboxLimits,
        issue: &str,
        wt: &Path,
        base: &str,
        round: u32,
        head: &str,
        red_sha: &str,
        port: u16,
    ) -> Result<SandboxRun, GateError> {
        self.sandbox_run(
            "green",
            limits,
            issue,
            wt,
            base,
            round,
            head,
            port,
            Some(red_sha),
            None,
        )
    }

    /// The tests gate as a job for the gate sandbox: its logs, the plan's faults (`faults_file`, under `<scratch_dir>/clm-<n>/`, as for
    /// the host gate) and the full report, which the sandbox hands back as the output `full-report-<head>.txt` of that folder (`tests_files`).
    #[allow(clippy::too_many_arguments)]
    pub fn sandbox_tests(
        &self,
        limits: &SandboxLimits,
        issue: &str,
        wt: &Path,
        base: &str,
        round: u32,
        head: &str,
        faults_file: &Path,
        proved: Option<&str>,
        port: u16,
    ) -> Result<SandboxRun, GateError> {
        self.sandbox_run(
            "tests",
            limits,
            issue,
            wt,
            base,
            round,
            head,
            port,
            None,
            Some((faults_file, proved)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn sandbox_run(
        &self,
        step: &'static str,
        limits: &SandboxLimits,
        issue: &str,
        wt: &Path,
        base: &str,
        round: u32,
        head: &str,
        port: u16,
        red: Option<&str>,
        tests: Option<(&Path, Option<&str>)>,
    ) -> Result<SandboxRun, GateError> {
        let name = self.check(issue, base, head)?;
        if red.is_some_and(|r| !hex(r)) {
            return Err(invalid("the red commit", red.unwrap_or_default()));
        }
        if let Some((_, Some(proved))) = tests
            && !hex(proved)
        {
            return Err(invalid("the proved head", proved));
        }
        let parent = if tests.is_some() {
            &self.scratch_dir
        } else {
            &self.logs_dir
        };
        let dir = self.issue_dir(parent, &name, wt)?;
        let (faults_file, proved, report) = match tests {
            Some((faults, proved)) => {
                under(&dir, "--faults", faults)?;
                (
                    Some(faults.to_path_buf()),
                    proved.map(str::to_string),
                    Some(format!("full-report-{head}.txt")),
                )
            }
            None => (None, None, None),
        };
        let timeout = match step {
            "red" => limits.red_timeout,
            "green" => limits.green_timeout,
            _ => self.tests_timeout,
        };
        let job = GateSandboxJob {
            issue: issue.to_string(),
            step: step.to_string(),
            workspace: wt.to_path_buf(),
            main: self.main.clone(),
            head: head.to_string(),
            base: base.to_string(),
            red: red.map(str::to_string),
            port,
            faults_file,
            proved,
            out_dir: dir.clone(),
            timeout,
            command: None,
            restricted_uid: limits.restricted_uid,
            outputs: report.iter().cloned().collect(),
            report,
        };
        valid_job(&job).map_err(GateError::Invalid)?;
        Ok(SandboxRun {
            step,
            job,
            files: free_files(&dir, step, round, head)?,
        })
    }

    /// The two files of one tests-gate run, both under `<scratch_dir>/clm-<n>/` (made if need be): the plan's faults the gate
    /// reads and the full report it writes. Named by the head: a run of the gate writes its report whole before it prints a verdict, so a report is read only after its own run.
    pub fn tests_files(
        &self,
        issue: &str,
        wt: &Path,
        head: &str,
    ) -> Result<(PathBuf, PathBuf), GateError> {
        let name = self.check(issue, "origin/main", head)?;
        let dir = self.issue_dir(&self.scratch_dir, &name, wt)?;
        Ok((
            dir.join(format!("faults-{head}.md")),
            dir.join(format!("full-report-{head}.txt")),
        ))
    }

    /// Validates what every gate takes and returns the issue's folder name `clm-<n>`.
    fn check(&self, issue: &str, base: &str, head: &str) -> Result<String, GateError> {
        let number = issue
            .starts_with("CLM-")
            .then(|| issue_number(issue))
            .flatten()
            .ok_or_else(|| invalid("the issue", issue))?;
        if !plain_ref(base) {
            return Err(invalid("the base", base));
        }
        if !hex(head) {
            return Err(invalid("the head", head));
        }
        Ok(format!("clm-{number}"))
    }

    /// The issue's folder under `parent`, made (private to the user) once it is shown to lie outside the main
    /// checkout, the issue's worktree `wt` and every `clm-*` worktree.
    pub(crate) fn issue_dir(
        &self,
        parent: &Path,
        name: &str,
        wt: &Path,
    ) -> Result<PathBuf, GateError> {
        let dir = parent.join(name);
        let mut forbidden = vec![self.main.clone(), wt.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(&self.worktrees) {
            forbidden.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("clm-"))
                    .map(|e| e.path()),
            );
        }
        if let Some(outer) = forbidden.iter().find(|outer| lies_inside(&dir, outer)) {
            return Err(GateError::Unsafe(format!(
                "{} is inside {}, which a gate must leave clean",
                dir.display(),
                outer.display()
            )));
        }
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| GateError::Io(format!("{} cannot be made: {e}", dir.display())))?;
        Ok(dir)
    }

    /// `python3 <main>/.claude/factory/gate.py <step> --repo <wt> --base <base> <flags>` in the worktree, with the filtered
    /// environment and the issue's port (and database).
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        step: &'static str,
        wt: &Path,
        base: &str,
        flags: Vec<String>,
        files: StepFiles,
        timeout: Duration,
        port: u16,
        database_url: Option<&str>,
    ) -> GateRun {
        let script = self
            .main
            .join(".claude/factory/gate.py")
            .to_string_lossy()
            .into_owned();
        let mut cmd = Cmd::new("python3", &[], timeout);
        cmd.args = vec![
            script,
            step.to_string(),
            "--repo".to_string(),
            wt.to_string_lossy().into_owned(),
            "--base".to_string(),
            base.to_string(),
        ];
        cmd.args.extend(flags);
        cmd.cwd = Some(wt.to_path_buf());
        let mut extra = vec![("E2E_PORT".to_string(), port.to_string())];
        extra.extend(database_url.map(|url| ("DATABASE_URL".to_string(), url.to_string())));
        cmd.env_only = Some(host_env(self.parent_env.iter().cloned(), &extra));
        GateRun { step, cmd, files }
    }
}

/// `file` is an absolute path of `dir` with no `.` or `..` in it.
fn under(dir: &Path, flag: &str, file: &Path) -> Result<(), GateError> {
    let clean = file.is_absolute()
        && file.starts_with(dir)
        && file
            .components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
    if clean {
        Ok(())
    } else {
        Err(GateError::Unsafe(format!(
            "{flag} {} is not under {}",
            file.display(),
            dir.display()
        )))
    }
}

/// The first of `<name>`, `<name>-2`, `<name>-3`, … none of whose three files exists, where `<name>` is
/// `<gate>-r<round>-<first eight of head>`.
fn free_files(dir: &Path, gate: &str, round: u32, head: &str) -> Result<StepFiles, GateError> {
    let stem = format!("{gate}-r{round}-{}", &head[..head.len().min(SHORT_HEAD)]);
    for n in 1..=MAX_SUFFIX {
        let name = if n == 1 {
            stem.clone()
        } else {
            format!("{stem}-{n}")
        };
        let files = StepFiles {
            out: dir.join(format!("{name}.out")),
            err: dir.join(format!("{name}.err")),
            exit: dir.join(format!("{name}.exit")),
        };
        if [&files.out, &files.err, &files.exit]
            .iter()
            .all(|f| f.symlink_metadata().is_err())
        {
            return Ok(files);
        }
    }
    Err(GateError::Io(format!(
        "{} holds {MAX_SUFFIX} runs of {stem}",
        dir.display()
    )))
}

/// What a finished gate said. The first line of standard output must be exactly `PASS`, `FAIL` or `REFUSED`, alone
/// or followed by a space and text, AND the exit status must be the one that goes with it (0, 1, 2); anything else
/// is `NoVerdict`. Deterministic edges: leading whitespace or an empty first line, a carriage return anywhere in
/// the first line, lower case, or a glued word (`PASSED`, `PASS:`) are no verdict; only the first line is looked at, so a
/// later `PASS` line cannot rescue a `FAIL` and a later `FAIL` cannot sink a `PASS` (those lines are report text).
pub fn verdict(out: &str, exit: i32) -> GateVerdict {
    let first = out.split('\n').next().unwrap_or_default();
    if first.contains('\r') {
        return GateVerdict::NoVerdict;
    }
    let word = |w: &str| {
        first
            .strip_prefix(w)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    match exit {
        0 if word("PASS") => GateVerdict::Pass,
        1 if word("FAIL") => GateVerdict::Fail(out.to_string()),
        2 if word("REFUSED") => GateVerdict::Refused(out.trim_end().to_string()),
        _ => GateVerdict::NoVerdict,
    }
}

/// For a refusal that means "install cargo-mutants first": the command to run. Any other refusal is `None`.
pub fn needs_setup(refused: &str) -> Option<String> {
    faults::setup_command(refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct World {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        gates: GateCmd,
    }

    fn parent_env() -> Vec<(String, String)> {
        [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/x"),
            ("LANG", "C"),
            ("TMPDIR", "/tmp"),
            ("CARGO_HOME", "/c"),
            ("RUSTUP_HOME", "/r"),
            ("NODE_OPTIONS", "--x"),
            ("GH_TOKEN", "g"),
            ("GITHUB_TOKEN", "g"),
            ("LINEAR_API_KEY", "l"),
            ("ANTHROPIC_API_KEY", "a"),
            ("SSH_AUTH_SOCK", "/s"),
            ("E2E_PORT", "1"),
            ("DATABASE_URL", "postgres://parent"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (main, worktrees) = (root.join("main"), root.join("worktrees"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(worktrees.join("clm-7")).unwrap();
        let gates = GateCmd {
            main,
            logs_dir: worktrees.join("implement-logs"),
            scratch_dir: worktrees.join("implement-scratch"),
            worktrees,
            docs_timeout: Duration::from_secs(30 * 60),
            tests_timeout: Duration::from_secs(120 * 60),
            parent_env: parent_env(),
        };
        World {
            _tmp: tmp,
            root,
            gates,
        }
    }

    impl World {
        fn wt(&self) -> PathBuf {
            self.gates.worktrees.join("clm-7")
        }
        fn docs(&self, round: u32) -> Result<GateRun, GateError> {
            self.gates.docs(
                "CLM-7",
                &self.wt(),
                "origin/main",
                round,
                "0123456789abcdef",
                20007,
                None,
            )
        }
        fn scratch7(&self) -> PathBuf {
            self.gates.scratch_dir.join("clm-7")
        }
        fn tests(&self, faults: &Path, proved: Option<&str>) -> Result<SandboxRun, GateError> {
            self.gates.sandbox_tests(
                &limits(),
                "CLM-7",
                &self.wt(),
                "origin/main",
                1,
                "0123456789abcdef",
                faults,
                proved,
                20007,
            )
        }
    }

    fn limits() -> SandboxLimits {
        SandboxLimits {
            red_timeout: Duration::from_secs(1800),
            green_timeout: Duration::from_secs(2700),
            restricted_uid: 2001,
        }
    }

    fn env_of(run: &GateRun) -> BTreeMap<String, String> {
        run.cmd
            .env_only
            .clone()
            .expect("a gate has an allow-listed environment")
            .into_iter()
            .collect()
    }

    #[test]
    fn the_gate_child_env_holds_exactly_the_allow_list() {
        let w = world();
        let env = env_of(&w.docs(1).unwrap());
        let names: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "CARGO_HOME",
                "DATABASE_URL",
                "E2E_PORT",
                "HOME",
                "LANG",
                "NODE_OPTIONS",
                "PATH",
                "RUSTUP_HOME",
                "TMPDIR"
            ]
        );
        assert_eq!(
            env["E2E_PORT"], "20007",
            "the issue's port replaces an inherited one"
        );
        // Without an issue database the parent's is the one that is kept, as before.
        assert_eq!(env["DATABASE_URL"], "postgres://parent");
    }

    #[test]
    fn the_docs_gate_gets_the_issues_database_when_given_one() {
        let w = world();
        let run = w
            .gates
            .docs(
                "CLM-7",
                &w.wt(),
                "origin/main",
                1,
                "0123456789abcdef",
                20007,
                Some("postgres://issue7"),
            )
            .unwrap();
        assert_eq!(env_of(&run)["DATABASE_URL"], "postgres://issue7");
    }

    #[test]
    fn the_docs_gate_runs_the_main_checkouts_gate_in_the_worktree() {
        let w = world();
        let run = w.docs(2).unwrap();
        let gate = w
            .gates
            .main
            .join(".claude/factory/gate.py")
            .to_string_lossy()
            .into_owned();
        let wt = w.wt();
        let args = [
            "docs",
            "--repo",
            wt.to_str().unwrap(),
            "--base",
            "origin/main",
        ];
        assert_eq!(run.cmd.program, "python3");
        assert_eq!(
            run.cmd.args,
            [gate.as_str()].into_iter().chain(args).collect::<Vec<_>>()
        );
        assert_eq!(
            (run.cmd.cwd.as_ref(), run.cmd.timeout, run.step),
            (Some(&w.wt()), Duration::from_secs(1800), "docs")
        );
        let dir = w.gates.logs_dir.join("clm-7");
        assert_eq!(
            run.files,
            StepFiles {
                out: dir.join("docs-r2-01234567.out"),
                err: dir.join("docs-r2-01234567.err"),
                exit: dir.join("docs-r2-01234567.exit")
            }
        );
        assert!(dir.is_dir());
    }

    #[test]
    fn log_names_move_on_to_a_suffix_and_never_reuse_a_file() {
        let w = world();
        let dir = w.gates.logs_dir.join("clm-7");
        let first = w.docs(1).unwrap();
        // Any one of the three files being there makes the name taken.
        std::fs::write(&first.files.err, "old").unwrap();
        let second = w.docs(1).unwrap();
        assert_eq!(second.files.out, dir.join("docs-r1-01234567-2.out"));
        std::fs::write(&second.files.exit, "0\n").unwrap();
        let third = w.docs(1).unwrap();
        assert_eq!(
            (third.files.out, third.files.err, third.files.exit),
            (
                dir.join("docs-r1-01234567-3.out"),
                dir.join("docs-r1-01234567-3.err"),
                dir.join("docs-r1-01234567-3.exit")
            )
        );
        assert_eq!(std::fs::read_to_string(&first.files.err).unwrap(), "old");
        // Another round or head is a name of its own.
        assert_eq!(
            w.docs(2).unwrap().files.out,
            dir.join("docs-r2-01234567.out")
        );
    }

    #[test]
    fn the_tests_gates_two_files_are_in_the_scratch_folder_named_by_the_head() {
        let w = world();
        let (faults, report) = w
            .gates
            .tests_files("CLM-7", &w.wt(), "0123456789abcdef")
            .unwrap();
        assert_eq!(faults, w.scratch7().join("faults-0123456789abcdef.md"));
        assert_eq!(
            report,
            w.scratch7().join("full-report-0123456789abcdef.txt")
        );
        assert!(!report.starts_with(&w.gates.logs_dir));
        // The sandbox tests job takes exactly these: the faults file in, the report as the output of the same folder.
        let run = w.tests(&faults, None).unwrap();
        assert_eq!(
            (run.job.faults_file.as_ref(), run.job.out_dir.as_path()),
            (Some(&faults), w.scratch7().as_path())
        );
        assert_eq!(
            run.job.report.as_deref(),
            report.file_name().and_then(|n| n.to_str())
        );
        assert!(w.gates.tests_files("CLM-7", &w.wt(), "not-hex").is_err());
        assert!(
            w.gates
                .tests_files("7", &w.wt(), "0123456789abcdef")
                .is_err()
        );
    }

    #[test]
    fn tests_gate_files_are_not_under_logs() {
        let w = world();
        let faults = w.scratch7().join("faults.json");
        let run = w.tests(&faults, Some("fedcba9876")).unwrap();
        let logs = &w.gates.logs_dir;
        for path in [
            &run.files.out,
            &run.files.err,
            &run.files.exit,
            &run.job.out_dir,
        ] {
            assert!(
                path.starts_with(w.scratch7()) && !path.starts_with(logs),
                "{path:?}"
            );
        }
        assert_eq!(run.job.faults_file, Some(faults));
        assert_eq!(run.job.proved.as_deref(), Some("fedcba9876"));
        assert_eq!(
            (run.job.base.as_str(), run.job.workspace.as_path(), run.step),
            ("origin/main", w.wt().as_path(), "tests")
        );
        assert_eq!(run.job.timeout, Duration::from_secs(7200));
        assert!(
            !w.gates.logs_dir.join("clm-7").exists(),
            "nothing of the tests gate is made under logs"
        );
        // A plan file anywhere but the issue's scratch folder is refused: under logs, beside it, or by `..`.
        let odd = [
            logs.join("clm-7/report.txt"),
            w.gates.scratch_dir.join("clm-8/report.txt"),
            w.scratch7().join("../clm-8/r.txt"),
            PathBuf::from("report.txt"),
            w.wt().join("report.txt"),
        ];
        for bad in odd {
            assert!(w.tests(&bad, None).is_err(), "faults {bad:?}");
        }
        // And without a proved head there is none.
        assert_eq!(
            w.tests(&w.scratch7().join("f"), None).unwrap().job.proved,
            None
        );
    }

    #[test]
    fn a_log_or_scratch_folder_inside_a_checkout_or_worktree_is_refused() {
        let w = world();
        let wt = w.wt();
        let g = |mutate: &dyn Fn(&mut GateCmd)| {
            let mut gates = GateCmd {
                parent_env: parent_env(),
                ..w.gates.clone()
            };
            mutate(&mut gates);
            gates
        };
        let docs =
            |gates: &GateCmd| gates.docs("CLM-7", &wt, "origin/main", 1, "abc123", 20007, None);
        let tests = |gates: &GateCmd| {
            gates.sandbox_tests(
                &limits(),
                "CLM-7",
                &wt,
                "origin/main",
                1,
                "abc123",
                &gates.scratch_dir.join("clm-7/f"),
                None,
                20007,
            )
        };
        assert!(docs(&g(&|_| {})).is_ok() && tests(&g(&|_| {})).is_ok());
        let inside_main = w.gates.main.join("logs");
        assert!(matches!(
            docs(&g(&|c| c.logs_dir = inside_main.clone())),
            Err(GateError::Unsafe(_))
        ));
        assert!(matches!(
            tests(&g(&|c| c.scratch_dir = inside_main.clone())),
            Err(GateError::Unsafe(_))
        ));
        // Inside this issue's worktree, or another issue's (the worktrees folder itself as the scratch folder puts clm-7 on the worktree).
        std::fs::create_dir_all(w.gates.worktrees.join("clm-9")).unwrap();
        for dir in [
            wt.join("logs"),
            w.gates.worktrees.join("clm-9/logs"),
            w.gates.worktrees.clone(),
            wt.clone(),
        ] {
            assert!(
                matches!(
                    docs(&g(&|c| c.logs_dir = dir.clone())),
                    Err(GateError::Unsafe(_))
                ),
                "{dir:?}"
            );
            assert!(
                matches!(
                    tests(&g(&|c| c.scratch_dir = dir.clone())),
                    Err(GateError::Unsafe(_))
                ),
                "{dir:?}"
            );
        }
        // A symlink into the checkout does not hide it.
        let link = w.root.join("link");
        std::os::unix::fs::symlink(&w.gates.main, &link).unwrap();
        assert!(matches!(
            docs(&g(&|c| c.logs_dir = link.clone())),
            Err(GateError::Unsafe(_))
        ));
        assert!(!w.gates.main.join("clm-7").exists());
    }

    #[test]
    fn names_that_could_leave_their_folder_are_refused() {
        let w = world();
        let (wt, ok) = (w.wt(), w.scratch7().join("f"));
        let docs = |issue: &str, base: &str, head: &str| {
            w.gates.docs(issue, &wt, base, 1, head, 20007, None)
        };
        for issue in [
            "CLM-7/../../x",
            "clm-7",
            "CLM-",
            "CLM-7 ",
            "../CLM-7",
            "CLM-7\n",
        ] {
            assert!(
                matches!(
                    docs(issue, "origin/main", "abc123"),
                    Err(GateError::Invalid(_))
                ),
                "{issue:?}"
            );
        }
        for head in ["", "../../x", "abc/def", "xyz", "abc123 "] {
            assert!(
                matches!(
                    docs("CLM-7", "origin/main", head),
                    Err(GateError::Invalid(_))
                ),
                "{head:?}"
            );
        }
        // A base that would be read as an option, or is empty, is refused; a proved head must be hex.
        for base in ["", "--help", "-x", "a\nb"] {
            assert!(
                matches!(docs("CLM-7", base, "abc123"), Err(GateError::Invalid(_))),
                "{base:?}"
            );
        }
        assert!(w.tests(&ok, Some("--x")).is_err());
        assert!(w.tests(&ok, Some("../x")).is_err());
        assert!(!w.root.join("x").exists() && !w.gates.logs_dir.join("x").exists());
    }

    #[test]
    fn the_verdict_needs_the_first_line_and_the_exit_status_to_agree() {
        let pass = "PASS docs gate: ok\nmore\n";
        assert_eq!(verdict(pass, 0), GateVerdict::Pass);
        assert_eq!(verdict("PASS\n", 0), GateVerdict::Pass);
        assert_eq!(verdict("PASS", 0), GateVerdict::Pass);
        assert_eq!(
            verdict("FAIL docs gate: 2 problems\n- a\n- b\n", 1),
            GateVerdict::Fail("FAIL docs gate: 2 problems\n- a\n- b\n".to_string())
        );
        let refused = "REFUSED tests gate: cargo-mutants is not at `.tools/bin`; run `cargo install cargo-mutants --root .tools`\n";
        assert_eq!(
            verdict(refused, 2),
            GateVerdict::Refused(refused.trim_end().to_string())
        );
        // A status that disagrees with the line is no verdict, whichever way.
        for (out, exit) in [
            (pass, 1),
            (pass, 2),
            (pass, 3),
            ("FAIL x\n", 0),
            ("FAIL x\n", 2),
            ("REFUSED x\n", 0),
            ("REFUSED x\n", 1),
            (pass, -1),
        ] {
            assert_eq!(verdict(out, exit), GateVerdict::NoVerdict, "{out:?} {exit}");
        }
        // A crash: nothing printed (exit 1), or a traceback.
        assert_eq!(verdict("", 1), GateVerdict::NoVerdict);
        assert_eq!(verdict("", 0), GateVerdict::NoVerdict);
        assert_eq!(
            verdict("Traceback (most recent call last):\n", 1),
            GateVerdict::NoVerdict
        );
    }

    #[test]
    fn a_verdict_line_is_read_strictly_and_only_the_first_line_counts() {
        // Leading whitespace, a carriage return, lower case, a glued word: none is a verdict.
        for line in [
            " PASS x\n",
            "\tPASS\n",
            "\nPASS x\n",
            "PASS x\r\n",
            "pass x\n",
            "Pass\n",
            "PASSED\n",
            "PASS: x\n",
            "PASSx\n",
        ] {
            assert_eq!(verdict(line, 0), GateVerdict::NoVerdict, "{line:?}");
        }
        // Later lines are the report, whatever they say: a PASS under a FAIL does not rescue it, a FAIL under a PASS does not sink it.
        assert!(matches!(
            verdict("FAIL x\nPASS y\n", 1),
            GateVerdict::Fail(_)
        ));
        assert_eq!(verdict("FAIL x\nPASS y\n", 0), GateVerdict::NoVerdict);
        assert_eq!(verdict("PASS x\nFAIL y\n", 0), GateVerdict::Pass);
        assert_eq!(verdict("PASS x\nPASS y\n", 1), GateVerdict::NoVerdict);
    }

    #[test]
    fn a_refusal_that_wants_cargo_mutants_names_its_setup_command() {
        let out = "REFUSED tests gate: cargo-mutants is not at /m/.tools/bin/cargo-mutants; run `cargo install cargo-mutants --root /m/.tools`\n";
        assert_eq!(
            needs_setup(out),
            Some("cargo install cargo-mutants --root /m/.tools".to_string())
        );
        assert_eq!(
            needs_setup("REFUSED tests gate: the faults file is missing\n"),
            None
        );
        assert_eq!(needs_setup("PASS\n"), None);
    }
}
