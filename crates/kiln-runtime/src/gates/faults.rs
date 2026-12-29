//! The faults gate, run on the coordinator's source clone: `gate.py faults` for one plan. The gate's report is data;
//! only its exit code and the one `cargo-mutants` refusal are read.
//!
//! Unreached while the `tests` flow is off: `gate.py` has no `faults` gate, and no loop asks for this check.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::faults::{FaultsCheck, FaultsOutcome};

use crate::gates::cmd::factory_script;
use crate::sandbox::{CommandRunner, SandboxError};

/// The faults run builds and tests every mutant, so it takes a long time.
const FAULTS_TIMEOUT: Duration = Duration::from_secs(7200);
/// How much of the gate's report is kept.
const REPORT_LIMIT: usize = 4000;
pub(crate) const DEFAULT_SETUP: &str = "cargo install cargo-mutants --version 27.1.0 --locked --root .tools";

pub struct GateFaults<'a> {
    pub runner: &'a dyn CommandRunner,
    /// The factory folder (`factory_dir`), whose `scripts/` hold `gate.py`.
    pub factory: PathBuf,
    pub clone: PathBuf,
    /// Where the plan file is written: outside the clone, so the gate never sees it as a change.
    pub scratch: PathBuf,
}

impl FaultsCheck for GateFaults<'_> {
    /// `browser` is not passed on: the Bazel proof cannot run browser tests, and the plan check refuses such plans first.
    fn check(&self, plan: &str, _browser: bool) -> FaultsOutcome {
        let file = match write_plan(&self.scratch, plan) {
            Ok(file) => file,
            Err(why) => return FaultsOutcome::Unavailable(why),
        };
        let outcome = self.run_gate(&file);
        let _ = std::fs::remove_file(&file);
        outcome
    }
}

impl GateFaults<'_> {
    fn run_gate(&self, file: &Path) -> FaultsOutcome {
        let clone = self.clone.to_string_lossy().to_string();
        let args = vec![
            factory_script(&self.factory, "gate.py"),
            "faults".to_string(),
            // The clone is the main checkout here: it holds no branch.
            "--main".to_string(),
            clone.clone(),
            "--repo".to_string(),
            clone,
            "--faults".to_string(),
            file.to_string_lossy().to_string(),
        ];
        match self.runner.run("python3", &args, None, FAULTS_TIMEOUT) {
            Ok(out) => match out.status {
                0 => FaultsOutcome::Passed,
                // A crash exits 1 with nothing on stdout: the gate never gave a verdict.
                1 if out.stdout.trim().is_empty() => FaultsOutcome::Unavailable("the faults gate produced no report".to_string()),
                1 => FaultsOutcome::Failed(cut(&out.stdout)),
                2 => match setup_command(&out.stdout) {
                    Some(command) => FaultsOutcome::NeedsSetup(command),
                    None => FaultsOutcome::Unavailable("the faults gate refused to run".to_string()),
                },
                _ => FaultsOutcome::Unavailable(format!("the faults gate exited {}", out.status)),
            },
            Err(SandboxError::TimedOut) => FaultsOutcome::Unavailable("the faults gate timed out".to_string()),
            Err(SandboxError::Interrupted) => FaultsOutcome::Unavailable("the faults gate was interrupted".to_string()),
            Err(_) => FaultsOutcome::Unavailable("the faults gate could not be run".to_string()),
        }
    }
}

/// Writes the plan to a new file under `scratch` with a name no other run has, and returns its path.
fn write_plan(scratch: &Path, plan: &str) -> Result<PathBuf, String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(scratch).map_err(|_| "the scratch directory cannot be made".to_string())?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!("faults-plan-{}-{nanos}-{}.md", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let path = scratch.join(name);
    // `create_new` never follows or overwrites anything that is already there.
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|_| "the plan file cannot be made".to_string())?;
    if file.write_all(plan.as_bytes()).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err("the plan file cannot be written".to_string());
    }
    Ok(path)
}

/// For the refusal that means "install cargo-mutants" (it is not where the gate looks, or it cannot list): the backticked
/// install command the gate names, if that is an install of cargo-mutants, else the documented one. A refusal that names no
/// such command and does not say cargo-mutants "is not at" somewhere, or text that is not a refusal, is `None`.
pub(crate) fn setup_command(stdout: &str) -> Option<String> {
    if !(stdout.contains("REFUSED") && stdout.contains("cargo-mutants")) {
        return None;
    }
    let quoted = stdout.split('`').skip(1).step_by(2).map(str::trim).find(|c| c.starts_with("cargo install cargo-mutants ") && !c.contains('\n'));
    if quoted.is_none() && !stdout.contains("is not at") {
        return None;
    }
    Some(quoted.unwrap_or(DEFAULT_SETUP).to_string())
}

/// The first `REPORT_LIMIT` characters.
fn cut(text: &str) -> String {
    text.chars().take(REPORT_LIMIT).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecOutput;
    use std::cell::RefCell;

    type Call = (String, Vec<String>, Option<String>);

    /// Answers with one canned result and records the argv, and whether the plan file existed during the call.
    struct Fake {
        answer: Result<ExecOutput, SandboxError>,
        calls: RefCell<Vec<Call>>,
        plan_seen: RefCell<Option<String>>,
    }

    impl Fake {
        fn exit(status: i32, stdout: &str) -> Fake {
            Fake::answering(Ok(ExecOutput { status, stdout: stdout.to_string(), stderr: String::new() }))
        }
        fn answering(answer: Result<ExecOutput, SandboxError>) -> Fake {
            Fake { answer, calls: RefCell::default(), plan_seen: RefCell::default() }
        }
    }

    impl CommandRunner for Fake {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            self.calls.borrow_mut().push((program.to_string(), args.to_vec(), stdin.map(str::to_string)));
            if let Some(at) = args.iter().position(|a| a == "--faults") {
                *self.plan_seen.borrow_mut() = std::fs::read_to_string(&args[at + 1]).ok();
            }
            self.answer.clone()
        }
    }

    fn run_with(fake: &Fake, browser: bool) -> FaultsOutcome {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("clone");
        std::fs::create_dir(&clone).unwrap();
        let gate = GateFaults { runner: fake, factory: "/f".into(), clone, scratch: dir.path().join("scratch") };
        gate.check("## Faults\n", browser)
    }

    #[test]
    fn exit_0_is_passed() {
        assert_eq!(run_with(&Fake::exit(0, "ok"), false), FaultsOutcome::Passed);
    }

    #[test]
    fn exit_1_is_failed_with_the_report() {
        assert_eq!(run_with(&Fake::exit(1, "problem: a survived"), false), FaultsOutcome::Failed("problem: a survived".to_string()));
        // Multi-byte characters across the cut point: a byte-slicing cut would panic or split one.
        let long = format!("{}{}", "é✓".repeat(3000), "end");
        let FaultsOutcome::Failed(cut) = run_with(&Fake::exit(1, &long), false) else { panic!() };
        assert_eq!(cut.chars().count(), REPORT_LIMIT);
        assert!(cut.starts_with("é✓é✓") && !cut.contains("end"));
    }

    #[test]
    fn exit_1_with_no_report_is_unavailable() {
        for stdout in ["", "  \n\t"] {
            assert_eq!(run_with(&Fake::exit(1, stdout), false), FaultsOutcome::Unavailable("the faults gate produced no report".to_string()));
        }
    }

    #[test]
    fn a_missing_cargo_mutants_is_needs_setup_with_its_command() {
        let text = "REFUSED faults gate: cargo-mutants 27.1.0 is not at /m/.tools/bin/cargo-mutants (x): in the main checkout, run `cargo install cargo-mutants --version 27.1.0 --locked --root .tools`";
        assert_eq!(
            run_with(&Fake::exit(2, text), false),
            FaultsOutcome::NeedsSetup("cargo install cargo-mutants --version 27.1.0 --locked --root .tools".to_string())
        );
        // No backticked command in the text: the documented default.
        let bare = "REFUSED faults gate: cargo-mutants 27.1.0 is not at /m/x";
        assert_eq!(run_with(&Fake::exit(2, bare), false), FaultsOutcome::NeedsSetup(DEFAULT_SETUP.to_string()));
        // A backticked command that is not an install of cargo-mutants is not passed on.
        let odd = "REFUSED faults gate: cargo-mutants 27.1.0 is not at /m/x: run `rm -rf /`";
        assert_eq!(run_with(&Fake::exit(2, odd), false), FaultsOutcome::NeedsSetup(DEFAULT_SETUP.to_string()));
    }

    #[test]
    fn a_failed_listing_that_names_the_install_command_is_needs_setup_too() {
        // gate.py's refusal when `cargo mutants --list` fails says nothing of "is not at".
        let text = "REFUSED faults gate: `cargo mutants --list` exited 101: is cargo-mutants 27.1.0 installed? in the main checkout, run `cargo install cargo-mutants --version 27.1.0 --locked --root .tools`";
        assert_eq!(
            run_with(&Fake::exit(2, text), false),
            FaultsOutcome::NeedsSetup("cargo install cargo-mutants --version 27.1.0 --locked --root .tools".to_string())
        );
        // A configured install command (another root, say) is passed on as it is, not replaced by the default.
        let other = "REFUSED faults gate: cargo-mutants 27.1.0 is not at /m/x: run `cargo install cargo-mutants --version 27.1.0 --locked --root /opt/t`";
        assert_eq!(
            run_with(&Fake::exit(2, other), false),
            FaultsOutcome::NeedsSetup("cargo install cargo-mutants --version 27.1.0 --locked --root /opt/t".to_string())
        );
        // Without that command, a refusal that merely mentions cargo-mutants is still some other refusal.
        let FaultsOutcome::Unavailable(_) = run_with(&Fake::exit(2, "REFUSED faults gate: cargo-mutants 27.1.0 is odd"), false) else { panic!() };
    }

    #[test]
    fn another_refusal_is_unavailable() {
        let FaultsOutcome::Unavailable(why) = run_with(&Fake::exit(2, "REFUSED faults gate: a fault is left by a stopped run"), false) else { panic!() };
        assert!(!why.contains("stopped run"));
        let FaultsOutcome::Unavailable(_) = run_with(&Fake::exit(2, "cargo-mutants is not at, but nobody refused"), false) else { panic!() };
    }

    #[test]
    fn an_unknown_exit_is_unavailable() {
        assert!(matches!(run_with(&Fake::exit(3, "boom"), false), FaultsOutcome::Unavailable(_)));
        assert!(matches!(run_with(&Fake::exit(-1, ""), false), FaultsOutcome::Unavailable(_)));
    }

    #[test]
    fn a_timeout_is_unavailable() {
        assert!(matches!(run_with(&Fake::answering(Err(SandboxError::TimedOut)), false), FaultsOutcome::Unavailable(_)));
        assert!(matches!(run_with(&Fake::answering(Err(SandboxError::Failed("no python3".into()))), false), FaultsOutcome::Unavailable(_)));
    }

    #[test]
    fn the_plan_file_is_outside_the_clone_and_browser_adds_no_flag() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("clone");
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&clone).unwrap();
        let fake = Fake::exit(0, "");
        let gate = GateFaults { runner: &fake, factory: "/f".into(), clone: clone.clone(), scratch: scratch.clone() };
        gate.check("the plan text", false);
        gate.check("the plan text", true);
        let calls = fake.calls.borrow();
        let (program, args, stdin) = &calls[0];
        assert_eq!(program, "python3");
        assert!(stdin.is_none());
        let clone_text = clone.to_string_lossy().to_string();
        let file = args[args.iter().position(|a| a == "--faults").unwrap() + 1].clone();
        let started = ["/f/scripts/gate.py", "faults", "--main", &clone_text, "--repo", &clone_text, "--faults"];
        assert_eq!(args[..7], started);
        assert!(Path::new(&file).starts_with(&scratch) && !Path::new(&file).starts_with(&clone));
        assert!(args.iter().all(|a| !a.contains("the plan text")));
        assert!(!args.contains(&"--browser".to_string()));
        assert_eq!(args.len(), 8);
        assert_eq!(*fake.plan_seen.borrow(), Some("the plan text".to_string()));
        // Removed afterwards, and a second run uses another name.
        assert!(!Path::new(&file).exists());
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        let (_, second, _) = &calls[1];
        assert_ne!(second[second.iter().position(|a| a == "--faults").unwrap() + 1], file);
        assert!(!second.contains(&"--browser".to_string()));
        assert_eq!(second.len(), 8);
    }

    #[test]
    fn the_check_leaves_the_clones_tools_alone() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("clone");
        std::fs::create_dir(&clone).unwrap();
        let fake = Fake::exit(0, "");
        let gate = GateFaults { runner: &fake, factory: "/f".into(), clone: clone.clone(), scratch: dir.path().join("scratch") };

        // Nothing is linked in, and what is there is neither replaced nor a reason to refuse.
        assert_eq!(gate.check("p", false), FaultsOutcome::Passed);
        assert!(std::fs::symlink_metadata(clone.join(".tools")).is_err());
        std::fs::create_dir(clone.join(".tools")).unwrap();
        std::fs::write(clone.join(".tools/keep"), "x").unwrap();
        assert_eq!(gate.check("p", false), FaultsOutcome::Passed);
        assert!(clone.join(".tools/keep").exists());
    }
}
