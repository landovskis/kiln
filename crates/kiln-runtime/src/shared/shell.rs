//! The one door commands go through: a `Cmd` is a program and its argument list (never a shell
//! line), run by a `Shell`. `RealShell` spawns; `Recorder` is the test double.

use std::fmt;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::shared::bgstep::kill_group;

/// One command to run. `env` values are never printed: `Debug` shows names only.
#[derive(Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env_remove: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    /// Names of environment variables whose values are never logged.
    pub secret_env: Vec<String>,
    /// A command past its point of no return (a push, a pull request created or merged): an interrupt of
    /// Kiln does not kill it half-way, since that would leave it neither done nor undone. Its caller
    /// checks for the interrupt before starting it.
    pub shielded: bool,
    /// When set, the child gets exactly these variables plus `GIT_TERMINAL_PROMPT=0` and nothing inherited;
    /// `env` and `env_remove` are then not consulted. For commands that must not see Kiln's own environment.
    pub env_only: Option<Vec<(String, String)>>,
}

impl Cmd {
    pub fn new(program: &str, args: &[&str], timeout: Duration) -> Cmd {
        Cmd {
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: None,
            env_remove: Vec::new(),
            env: Vec::new(),
            timeout,
            secret_env: Vec::new(),
            shielded: false,
            env_only: None,
        }
    }
}

impl fmt::Debug for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("Cmd")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_remove", &self.env_remove)
            .field("env_names", &names)
            .field("env_only_names", &self.env_only.as_ref().map(|vars| vars.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()))
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOut {
    pub stdout: String,
    pub stderr: String,
    /// `None`: timed out, killed, or could not be run.
    pub status: Option<i32>,
}

pub trait Shell {
    fn run(&self, cmd: &Cmd) -> CmdOut;

    /// `run`, handing `line` each line of stdout and stderr (a `\r` ends one too; blank lines are dropped). This default, for
    /// shells that only answer whole, hands them over once the command is done; `RealShell` does so while it runs.
    fn run_streaming(&self, cmd: &Cmd, line: &mut dyn FnMut(&str)) -> CmdOut {
        let out = self.run(cmd);
        for text in [&out.stdout, &out.stderr] {
            Lines::default().take(text.as_bytes(), true, line);
        }
        out
    }
}

/// Cuts a growing output into lines, remembering how much of it has been handed over.
#[derive(Default)]
struct Lines {
    taken: usize,
}

impl Lines {
    /// Hands `line` what is new in `all`. The unfinished last line waits, unless `ended`.
    fn take(&mut self, all: &[u8], ended: bool, line: &mut dyn FnMut(&str)) {
        let new = &all[self.taken..];
        let end = if ended { new.len() } else { new.iter().rposition(|b| matches!(b, b'\n' | b'\r')).map_or(0, |at| at + 1) };
        for text in new[..end].split(|b| matches!(b, b'\n' | b'\r')) {
            let text = String::from_utf8_lossy(text);
            if !text.trim().is_empty() {
                line(&text);
            }
        }
        self.taken += end;
    }
}

/// What the standard error of a command that Kiln's interrupt ended says.
pub const INTERRUPTED_MARK: &str = "kiln was interrupted (Ctrl-C or SIGTERM): the command was stopped";

/// How long after the program exits its output pipes may stay open.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

pub struct RealShell {
    /// Whether Kiln was asked to stop (`sandbox::interrupted`). The commands run in their own process
    /// groups, so the terminal's Ctrl-C never reaches them: this is how one that is running is stopped.
    pub interrupted: fn() -> bool,
}

struct Drain {
    bytes: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

fn drain<T: Read + Send + 'static>(pipe: Option<T>) -> Drain {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (sender, done) = mpsc::channel();
    let shared = Arc::clone(&bytes);
    thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                shared.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
            }
        }
        let _ = sender.send(());
    });
    Drain { bytes, done }
}

fn text(bytes: &Mutex<Vec<u8>>) -> String {
    String::from_utf8_lossy(&bytes.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

/// Sets the child's environment as `cmd` says: exactly `env_only`, or the inherited one with `env_remove` and `env`
/// applied; `GIT_TERMINAL_PROMPT=0` either way (a `git` that wants a password must fail, not wait on a terminal).
pub(crate) fn apply_env(command: &mut Command, cmd: &Cmd) {
    if let Some(only) = &cmd.env_only {
        command.env_clear();
        for (name, value) in only {
            command.env(name, value);
        }
    } else {
        for name in &cmd.env_remove {
            command.env_remove(name);
        }
        for (name, value) in &cmd.env {
            command.env(name, value);
        }
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
}

/// Kills what is left of the process group that `program` led as `pid`; the program itself has been waited for.
pub(crate) fn kill_leftovers(program: &str, pid: u32) {
    if let Err(why) = kill_group(pid) {
        eprintln!("kiln: {program} left processes behind: {why}");
    }
}

impl Shell for RealShell {
    fn run(&self, cmd: &Cmd) -> CmdOut {
        self.run_streaming(cmd, &mut |_| {})
    }

    fn run_streaming(&self, cmd: &Cmd, line: &mut dyn FnMut(&str)) -> CmdOut {
        // An interrupt that is already there starts nothing.
        if !cmd.shielded && (self.interrupted)() {
            return CmdOut { stdout: String::new(), stderr: INTERRUPTED_MARK.to_string(), status: None };
        }
        let mut command = Command::new(&cmd.program);
        command.args(&cmd.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Its own process group, so a timeout stops the program's children too.
        command.process_group(0);
        if let Some(cwd) = &cmd.cwd {
            command.current_dir(cwd);
        }
        apply_env(&mut command, cmd);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                return CmdOut { stdout: String::new(), stderr: format!("{} cannot be run: {e}", cmd.program), status: None };
            }
        };
        let pid = child.id();
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + cmd.timeout;
        let mut stopped = false;
        let mut pipes = [(&stdout, Lines::default()), (&stderr, Lines::default())];
        let mut hand_over = |ended: bool| {
            for (pipe, lines) in &mut pipes {
                lines.take(&pipe.bytes.lock().unwrap_or_else(|e| e.into_inner()), ended, line);
            }
        };
        let status = loop {
            hand_over(false);
            match child.try_wait() {
                Ok(Some(status)) => break status.code().or(Some(-1)),
                Ok(None) if Instant::now() >= deadline => break None,
                Ok(None) if !cmd.shielded && (self.interrupted)() => {
                    stopped = true;
                    break None;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break None,
            }
        };
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            kill_leftovers(&cmd.program, pid);
        }
        // A child of the program may still hold a pipe open: wait a little, then stop it.
        let grace = Instant::now() + DRAIN_GRACE;
        let finished = [&stdout.done, &stderr.done].iter().all(|done| done.recv_timeout(grace.saturating_duration_since(Instant::now())).is_ok());
        if !finished {
            kill_leftovers(&cmd.program, pid);
        }
        hand_over(true);
        let mut stderr = text(&stderr.bytes);
        if stopped {
            stderr.push_str(INTERRUPTED_MARK);
        }
        CmdOut { stdout: text(&stdout.bytes), stderr, status }
    }
}

/// The test double: records every command, answers from a script in order, and panics on a
/// command nothing was scripted for.
#[cfg(test)]
pub struct Recorder {
    pub calls: std::cell::RefCell<Vec<Cmd>>,
    script: std::cell::RefCell<std::collections::VecDeque<CmdOut>>,
}

#[cfg(test)]
impl Recorder {
    pub fn new(script: Vec<CmdOut>) -> Recorder {
        Recorder { calls: Default::default(), script: std::cell::RefCell::new(script.into()) }
    }

    pub fn ok(stdout: &str) -> CmdOut {
        CmdOut { stdout: stdout.to_string(), stderr: String::new(), status: Some(0) }
    }
}

#[cfg(test)]
impl Shell for Recorder {
    fn run(&self, cmd: &Cmd) -> CmdOut {
        self.calls.borrow_mut().push(cmd.clone());
        self.script.borrow_mut().pop_front().unwrap_or_else(|| panic!("unscripted command: {cmd:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::delays_that_leave_children;

    #[test]
    fn a_streamed_command_hands_over_each_line_while_it_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        // It ends only once the first line has been taken: a shell that reads after the exit times out here.
        let script = format!("echo 'ten percent'; while [ ! -e {} ]; do sleep 0.05; done; printf '20%%\\r30%%\\n\\nlast' >&2", seen.display());
        let cmd = Cmd::new("sh", &["-c", &script], Duration::from_secs(10));
        let mut lines = Vec::new();
        let out = RealShell { interrupted: || false }.run_streaming(&cmd, &mut |line| {
            lines.push(line.to_string());
            std::fs::write(&seen, "").unwrap();
        });
        assert_eq!(out.status, Some(0), "{out:?}");
        assert_eq!(lines, ["ten percent", "20%", "30%", "last"]);
        assert_eq!(out.stdout, "ten percent\n", "the output is still collected");
    }
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The real shell with an interrupt that never comes.
    fn real() -> RealShell {
        RealShell { interrupted: || false }
    }

    #[test]
    fn real_shell_kills_a_command_that_times_out() {
        let started = Instant::now();
        let out = real().run(&Cmd::new("sleep", &["30"], Duration::from_secs(1)));
        assert_eq!(out.status, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn real_shell_kills_the_children_of_a_command_that_times_out() {
        let started = Instant::now();
        // The shell's child holds the pipes; the group kill must free them.
        let out = real().run(&Cmd::new("sh", &["-c", "sleep 30 & wait"], Duration::from_secs(1)));
        assert_eq!(out.status, None);
        assert!(started.elapsed() < Duration::from_millis(1900));
    }

    #[test]
    fn a_timeout_reaches_the_children_a_command_is_starting() {
        // Spread over the forking, so some children are being forked as the signal is sent.
        let leaked = delays_that_leave_children((1..=20).map(|round| Duration::from_millis(5 * round)), |script, delay| {
            assert_eq!(real().run(&Cmd::new("sh", &["-c", script], delay)).status, None);
        });
        assert!(leaked.is_empty(), "a child outlived the timeouts of {leaked:?}");
    }

    #[test]
    fn real_shell_removes_the_named_env_vars() {
        // SAFETY: set before the command is spawned; no other test reads this name.
        unsafe { std::env::set_var("KILN_SHELL_TEST_GONE", "present") };
        let mut cmd = Cmd::new("sh", &["-c", "printf '%s|%s' \"${KILN_SHELL_TEST_GONE-unset}\" \"${KILN_SHELL_TEST_ADDED-unset}\""], Duration::from_secs(10));
        cmd.env_remove = vec!["KILN_SHELL_TEST_GONE".to_string()];
        cmd.env = vec![("KILN_SHELL_TEST_ADDED".to_string(), "yes".to_string())];
        let out = real().run(&cmd);
        assert_eq!((out.status, out.stdout.as_str()), (Some(0), "unset|yes"));
    }

    #[test]
    fn real_shell_gives_output_status_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Cmd::new("sh", &["-c", "pwd; echo err >&2; exit 3"], Duration::from_secs(10));
        cmd.cwd = Some(dir.path().to_path_buf());
        let out = real().run(&cmd);
        assert_eq!(out.status, Some(3));
        assert_eq!(out.stderr.trim(), "err");
        assert_eq!(std::fs::canonicalize(out.stdout.trim()).unwrap(), std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn a_program_that_cannot_be_run_has_no_status() {
        let out = real().run(&Cmd::new("/nonexistent/kiln-program", &[], Duration::from_secs(1)));
        assert_eq!(out.status, None);
        assert!(out.stderr.contains("cannot be run"));
    }

    #[test]
    fn debug_of_a_cmd_never_prints_env_values() {
        let mut cmd = Cmd::new("gh", &["pr", "merge"], Duration::from_secs(1));
        cmd.env = vec![("GH_TOKEN".to_string(), "ghs_SECRET".to_string())];
        cmd.secret_env = vec!["GH_TOKEN".to_string()];
        let shown = format!("{cmd:?}");
        assert!(shown.contains("GH_TOKEN") && !shown.contains("ghs_SECRET"));
    }

    #[test]
    #[should_panic(expected = "unscripted command")]
    fn the_recorder_panics_on_an_unscripted_command() {
        Recorder::new(vec![]).run(&Cmd::new("git", &[], Duration::from_secs(1)));
    }

    static STOP: AtomicBool = AtomicBool::new(false);

    #[test]
    fn an_interrupt_kills_a_running_command_and_its_children_at_once() {
        let shell = RealShell { interrupted: || STOP.load(Ordering::SeqCst) };
        let stopper = thread::spawn(|| {
            thread::sleep(Duration::from_millis(300));
            STOP.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let out = shell.run(&Cmd::new("sh", &["-c", "sleep 30 & wait"], Duration::from_secs(60)));
        stopper.join().unwrap();
        STOP.store(false, Ordering::SeqCst);
        assert_eq!(out.status, None);
        assert!(out.stderr.contains(INTERRUPTED_MARK), "{}", out.stderr);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[test]
    fn a_command_is_not_started_once_the_interrupt_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let out = RealShell { interrupted: || true }.run(&Cmd::new("touch", &[marker.to_str().unwrap()], Duration::from_secs(5)));
        assert_eq!(out.status, None);
        assert!(out.stderr.contains(INTERRUPTED_MARK));
        assert!(!marker.exists());
    }

    #[test]
    fn a_shielded_command_runs_to_its_end_whatever_the_interrupt() {
        let mut cmd = Cmd::new("sh", &["-c", "sleep 0.3; echo done"], Duration::from_secs(10));
        cmd.shielded = true;
        let out = RealShell { interrupted: || true }.run(&cmd);
        assert_eq!((out.status, out.stdout.trim()), (Some(0), "done"));
    }
}
