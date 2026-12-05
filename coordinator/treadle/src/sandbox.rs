//! The sandbox interface and its `sbx` implementation. `Sbx` builds the
//! `sbx` argument vectors and reads the answers; a `CommandRunner` runs them,
//! so tests use a recording fake and never touch a real sandbox.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// What a sandbox is created from and with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    pub name: String,
    pub source_repo: PathBuf,
    pub cpus: u32,
    pub memory: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Who a command runs as. `Uid` is passed as the decimal number: `sbx exec -u`
/// does not find a user created at run time by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecUser {
    Root,
    Uid(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    NotFound,
    TimedOut,
    /// Treadle itself was asked to stop (Ctrl-C, SIGTERM): the command was killed before it finished.
    Interrupted,
    Failed(String),
}

/// Set by the SIGINT and SIGTERM handlers; read by [`interrupted`] and by `Process::run_interruptible`.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Whether Treadle was asked to stop since [`install_signal_handlers`].
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// The handler: only an atomic store (async-signal-safe). A second signal restores the default action and raises
/// itself again, so a Treadle stuck outside a command (waiting on the network) still dies on the second Ctrl-C.
extern "C" fn on_signal(signal: libc::c_int) {
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: signal(2) and raise(3) are async-signal-safe and touch no memory of ours.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}

/// Makes SIGINT and SIGTERM set the flag instead of ending the process, so a running station's sandbox is removed on
/// the way out. `sbx` runs in its own process group, so the terminal's SIGINT reaches only Treadle, and without a
/// handler no `Drop` runs and Claude keeps running in the sandbox. Call only for commands that run stations.
pub fn install_signal_handlers() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: installs a handler that only stores to an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
}

pub trait Sandbox {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError>;
    /// Runs `argv` in the sandbox. `env` values are visible in the host process
    /// list for the lifetime of the `sbx` process; that is acceptable only
    /// because callers pass non-secret variables (such as `HOME`). A secret must never
    /// be put here. `workdir` is the directory inside the sandbox.
    fn exec(
        &self,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError>;
    /// `exec` that an interrupt of Treadle does not cut short: for the cleanup after an interrupt (the stop signal to
    /// Claude), which must still run. Implementations that cannot be interrupted need not override it.
    fn exec_shielded(
        &self,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        self.exec(name, user, env, workdir, argv, timeout)
    }
    /// Removes a sandbox; one that is already gone is not an error.
    fn remove(&self, name: &str) -> Result<(), SandboxError>;
    fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError>;
}

/// Runs a program with an argument vector (no shell) and a hard timeout.
pub trait CommandRunner {
    fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError>;
    /// `run`, but an interrupt of Treadle kills the program and gives `Interrupted`. Runners that cannot be
    /// interrupted (the test fakes) need not override it.
    fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run(program, args, stdin, timeout)
    }
}

/// The real runner: spawns the program and kills it (and its process group) at the timeout, and, for
/// `run_interruptible`, when Treadle is interrupted.
pub struct Process;

impl CommandRunner for Process {
    fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &|| false)
    }

    fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &interrupted)
    }
}

impl Process {
    /// Runs the program, polling every 10 ms for its exit, the deadline and `interrupted`.
    fn run_polling(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ExecOutput, SandboxError> {
        if interrupted() {
            return Err(SandboxError::Interrupted);
        }
        let mut command = Command::new(program);
        command.args(args).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Its own process group, so the timeout can stop the program's children too.
        command.process_group(0);
        // A host `git` that wants a password must fail, not wait on a terminal until the timeout.
        if Path::new(program).file_name().is_some_and(|name| name == "git") {
            command.env("GIT_TERMINAL_PROMPT", "0");
        }
        let mut child = command.spawn().map_err(|e| SandboxError::Failed(format!("{program} cannot be run: {e}")))?;
        let pid = child.id() as libc::pid_t;

        // Every pipe is served from its own thread, so a full pipe never blocks the program.
        let writer = child.stdin.take().zip(stdin).map(|(mut pipe, text)| {
            let text = text.to_string();
            thread::spawn(move || {
                // The program may exit without reading; that is its answer, not ours.
                let _ = pipe.write_all(text.as_bytes());
            })
        });
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());

        let deadline = Instant::now() + timeout;
        let mut was_interrupted = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if interrupted() => {
                    was_interrupted = true;
                    break None;
                }
                Ok(None) if Instant::now() >= deadline => break None,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(SandboxError::Failed(format!("waiting for {program}: {e}"))),
            }
        };
        let Some(status) = status else {
            // SAFETY: kill(2) on the group this call created; no memory is touched.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(if was_interrupted { SandboxError::Interrupted } else { SandboxError::TimedOut });
        };
        // The program is gone, but a child of it may still hold a pipe open. Wait a
        // little for the ends, then keep what was read and stop the leftovers.
        let drain_deadline = Instant::now() + DRAIN_GRACE;
        let (stdout, out_done) = (stdout.bytes, stdout.done);
        let (stderr, err_done) = (stderr.bytes, stderr.done);
        let finished = [out_done, err_done].iter().all(|done| done.recv_timeout(drain_deadline.saturating_duration_since(Instant::now())).is_ok());
        if !finished {
            // SAFETY: kill(2) on the group this call created; no memory is touched.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        drop(writer);
        let text = |bytes: Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&bytes.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        // A signal gives no code; -1 keeps it distinct from a command's own statuses.
        Ok(ExecOutput { status: status.code().unwrap_or(-1), stdout: text(stdout), stderr: text(stderr) })
    }
}

/// How long after the program exits its output pipes may stay open.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// A pipe being read on a thread: what has arrived so far, and a signal at its end.
struct Drain {
    bytes: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

/// Reads a pipe to its end on a thread.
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

/// The longest `sbx create` may take (it may pull an image); `ls` and `rm` are quick.
pub(crate) const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const QUICK_TIMEOUT: Duration = Duration::from_secs(60);

/// `sbx` exits 125 when it could not run the command, for example no such sandbox.
const SBX_COULD_NOT_RUN: i32 = 125;

/// What a failed `sbx` verb says: the verb, its status and (trimmed) stderr.
fn failure(verb: &str, output: &ExecOutput) -> String {
    let stderr = output.stderr.trim();
    if stderr.is_empty() { format!("sbx {verb} exited {}", output.status) } else { format!("sbx {verb} exited {}: {stderr}", output.status) }
}

pub struct Sbx<R: CommandRunner> {
    runner: R,
}

impl<R: CommandRunner> Sbx<R> {
    pub fn new(runner: R) -> Sbx<R> {
        Sbx { runner }
    }

    fn sbx(&self, args: &[&str], timeout: Duration) -> Result<ExecOutput, SandboxError> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        self.runner.run("sbx", &args, None, timeout)
    }

    /// Runs an `sbx` verb that has no answer but success. Only `create` may be interrupted: `rm` and `ls` are the
    /// cleanup after one.
    fn succeeds(&self, args: &[&str], timeout: Duration, interruptible: bool) -> Result<(), SandboxError> {
        let output = if interruptible {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            self.runner.run_interruptible("sbx", &args, None, timeout)?
        } else {
            self.sbx(args, timeout)?
        };
        if output.status == 0 { Ok(()) } else { Err(SandboxError::Failed(failure(args[0], &output))) }
    }
}

/// The `sbx exec` argument vector.
fn exec_args(name: &str, user: ExecUser, env: &[(String, String)], workdir: Option<&str>, argv: &[String]) -> Vec<String> {
    let mut args = vec![
        "exec".to_string(),
        "--user".to_string(),
        match user {
            ExecUser::Root => "root".to_string(),
            ExecUser::Uid(uid) => uid.to_string(),
        },
    ];
    for (key, value) in env {
        args.push("--env".into());
        args.push(format!("{key}={value}"));
    }
    if let Some(dir) = workdir {
        args.push("--workdir".into());
        args.push(dir.into());
    }
    args.push(name.into());
    args.extend(argv.iter().cloned());
    args
}

/// `sbx exec` exits 125 when it could not run the command: that is not the command's own status.
fn exec_answer(output: ExecOutput) -> Result<ExecOutput, SandboxError> {
    if output.status == SBX_COULD_NOT_RUN { Err(SandboxError::NotFound) } else { Ok(output) }
}

impl<R: CommandRunner> Sandbox for Sbx<R> {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
        let (cpus, source) = (spec.cpus.to_string(), spec.source_repo.to_string_lossy());
        // No `--publish`: a sandbox never opens a port on the host.
        let args = [
            "create",
            "claude",
            &source,
            "--clone",
            "--name",
            &spec.name,
            "--skills",
            "off",
            "--static-mcp",
            "none",
            "--cpus",
            &cpus,
            "--memory",
            &spec.memory,
            "--no-progress",
        ];
        self.succeeds(&args, CREATE_TIMEOUT, true)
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
        exec_answer(self.runner.run_interruptible("sbx", &exec_args(name, user, env, workdir, argv), None, timeout)?)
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
        exec_answer(self.runner.run("sbx", &exec_args(name, user, env, workdir, argv), None, timeout)?)
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let error = match self.succeeds(&["rm", "--force", name], QUICK_TIMEOUT, false) {
            Ok(()) => return Ok(()),
            Err(error @ (SandboxError::Failed(_) | SandboxError::TimedOut)) => error,
            Err(other) => return Err(other),
        };
        // sbx has no stable "not found" text; ask the listing instead of guessing at it.
        // A removal that failed or hung is a removal only if the sandbox is gone.
        if self.list_named(name)?.iter().any(|n| n == name) { Err(error) } else { Ok(()) }
    }

    fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
        let output = self.sbx(&["ls", "--format", "json"], QUICK_TIMEOUT)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("ls", &output)));
        }
        // No sandboxes may print nothing or `null` rather than `[]`.
        let listing: Vec<serde_json::Value> = if output.stdout.trim().is_empty() {
            Vec::new()
        } else {
            serde_json::from_str::<Option<Vec<_>>>(&output.stdout)
                .map_err(|e| SandboxError::Failed(format!("sbx ls gave no listing: {e}")))?
                .unwrap_or_default()
        };
        Ok(listing.iter().filter_map(|s| s["name"].as_str()).filter(|n| n.starts_with(prefix)).map(str::to_string).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// The two tests that touch the process-wide flag take this, so they never interleave.
    static PROCESS_FLAG: Mutex<()> = Mutex::new(());

    /// Program, arguments and stdin of one call.
    type Call = (String, Vec<String>, Option<String>);

    /// Records every call and answers from a queue.
    struct Fake {
        calls: RefCell<Vec<Call>>,
        answers: RefCell<VecDeque<Result<ExecOutput, SandboxError>>>,
        /// The verb (`args[0]`, or `exec`'s command word) of each call that came through `run_interruptible`.
        interruptible: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<ExecOutput, SandboxError>>) -> Fake {
            Fake { calls: RefCell::default(), answers: RefCell::new(answers.into()), interruptible: RefCell::default() }
        }
    }

    impl CommandRunner for &Fake {
        fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
            self.interruptible.borrow_mut().push(args[0].clone());
            self.run(program, args, stdin, timeout)
        }
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            self.calls.borrow_mut().push((program.to_string(), args.to_vec(), stdin.map(str::to_string)));
            self.answers.borrow_mut().pop_front().expect("an unexpected extra call")
        }
    }

    fn out(status: i32, stdout: &str, stderr: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status, stdout: stdout.into(), stderr: stderr.into() })
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// A real `sbx ls --format json` listing (0.55.0), plus a sandbox of ours.
    const LISTING: &str = r#"[
  {"name": "p0-claude", "id": "c08d23b5-bd17-4b75-9280-23d7cb5a060f", "agent": "claude", "status": "running",
   "last_used_at": "2026-12-04T01:56:58.660926Z", "cpus": 2, "memory": "4g", "memory_mib": 4096, "created_at": "2026-12-03T12:42:41Z"},
  {"name": "p0-codex", "id": "1db7d790-8bb0-4b2d-a24a-0183478f26af", "agent": "codex", "status": "stopped",
   "last_used_at": "2026-12-03T13:08:54.793777Z", "cpus": 2, "memory": "4g", "memory_mib": 4096, "created_at": "2026-12-03T12:43:08Z"},
  {"name": "treadle-clm-12", "id": "x", "agent": "claude", "status": "running"}
]"#;

    #[test]
    fn create_uses_the_fixed_flags_and_never_publishes_a_port() {
        let fake = Fake::new(vec![out(0, "", "")]);
        let spec = SandboxSpec { name: "treadle-clm-12".into(), source_repo: "/src/repo".into(), cpus: 4, memory: "8g".into() };
        Sbx::new(&fake).create(&spec).unwrap();
        let calls = fake.calls.borrow();
        assert_eq!(calls[0].0, "sbx");
        assert_eq!(
            calls[0].1,
            strings(&[
                "create",
                "claude",
                "/src/repo",
                "--clone",
                "--name",
                "treadle-clm-12",
                "--skills",
                "off",
                "--static-mcp",
                "none",
                "--cpus",
                "4",
                "--memory",
                "8g",
                "--no-progress"
            ])
        );
        assert!(!calls[0].1.iter().any(|a| a == "-p" || a == "--publish"));
    }

    #[test]
    fn a_failing_create_is_failed_with_the_error_text() {
        let fake = Fake::new(vec![out(1, "", "no space\n")]);
        let spec = SandboxSpec { name: "n".into(), source_repo: "/r".into(), cpus: 1, memory: "1g".into() };
        assert_eq!(Sbx::new(&fake).create(&spec), Err(SandboxError::Failed("sbx create exited 1: no space".into())));
    }

    #[test]
    fn exec_passes_user_by_number_and_env_by_flag_never_in_argv_text() {
        let fake = Fake::new(vec![out(0, "hi", ""), out(0, "", "")]);
        let sbx = Sbx::new(&fake);
        let env = vec![("GIT_AUTHOR_NAME".to_string(), "treadle".to_string())];
        let result = sbx.exec("n", ExecUser::Uid(1001), &env, Some("/work"), &strings(&["git", "status"]), Duration::from_secs(5)).unwrap();
        assert_eq!(result, ExecOutput { status: 0, stdout: "hi".into(), stderr: String::new() });
        sbx.exec("n", ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(5)).unwrap();
        let calls = fake.calls.borrow();
        assert_eq!(calls[0].1, strings(&["exec", "--user", "1001", "--env", "GIT_AUTHOR_NAME=treadle", "--workdir", "/work", "n", "git", "status"]));
        assert_eq!(calls[1].1, strings(&["exec", "--user", "root", "n", "id"]));
        // The variable's value is only ever the right-hand side of an --env pair.
        for (_, args, stdin) in calls.iter() {
            assert_eq!(stdin, &None);
            for (i, a) in args.iter().enumerate() {
                if a.contains("treadle") && a != "GIT_AUTHOR_NAME=treadle" {
                    panic!("the value leaks into argv text at {i}: {a}");
                }
            }
        }
    }

    #[test]
    fn only_create_and_exec_can_be_interrupted_and_the_shielded_exec_rm_and_ls_cannot() {
        let ok = || out(0, "[]", "");
        let fake = Fake::new(vec![ok(), ok(), ok(), ok(), ok()]);
        let sbx = Sbx::new(&fake);
        let spec = SandboxSpec { name: "n".into(), source_repo: "/r".into(), cpus: 1, memory: "1g".into() };
        sbx.create(&spec).unwrap();
        sbx.exec("n", ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(1)).unwrap();
        sbx.exec_shielded("n", ExecUser::Root, &[], None, &strings(&["pkill"]), Duration::from_secs(1)).unwrap();
        sbx.remove("n").unwrap();
        sbx.list_named("t").unwrap();
        assert_eq!(*fake.interruptible.borrow(), ["create", "exec"]);
        // The shielded exec is the same sbx command line as exec.
        assert_eq!(fake.calls.borrow()[2].1, strings(&["exec", "--user", "root", "n", "pkill"]));
    }

    #[test]
    fn an_interrupted_exec_is_interrupted_not_a_failure() {
        let fake = Fake::new(vec![Err(SandboxError::Interrupted)]);
        assert_eq!(Sbx::new(&fake).exec("n", ExecUser::Root, &[], None, &strings(&["x"]), Duration::from_secs(1)), Err(SandboxError::Interrupted));
    }

    #[test]
    fn exec_exit_125_is_not_found_and_a_timeout_is_timed_out() {
        let fake = Fake::new(vec![out(125, "", "no such sandbox"), Err(SandboxError::TimedOut), out(7, "", "boom")]);
        let sbx = Sbx::new(&fake);
        let run = || sbx.exec("n", ExecUser::Root, &[], None, &strings(&["x"]), Duration::from_secs(1));
        assert_eq!(run(), Err(SandboxError::NotFound));
        assert_eq!(run(), Err(SandboxError::TimedOut));
        // The command's own status is data, not an error.
        assert_eq!(run().unwrap().status, 7);
    }

    #[test]
    fn remove_forces_and_names_the_sandbox() {
        let fake = Fake::new(vec![out(0, "", "")]);
        Sbx::new(&fake).remove("n").unwrap();
        assert_eq!(fake.calls.borrow()[0].1, strings(&["rm", "--force", "n"]));
    }

    #[test]
    fn remove_of_a_missing_sandbox_is_ok() {
        // rm fails, and the listing no longer holds the name.
        let fake = Fake::new(vec![out(1, "", "sandbox not found"), out(0, LISTING, "")]);
        assert_eq!(Sbx::new(&fake).remove("gone"), Ok(()));
    }

    #[test]
    fn remove_that_fails_while_the_sandbox_exists_is_failed() {
        let fake = Fake::new(vec![out(1, "", "in use"), out(0, LISTING, "")]);
        assert_eq!(Sbx::new(&fake).remove("p0-claude"), Err(SandboxError::Failed("sbx rm exited 1: in use".into())));
    }

    #[test]
    fn remove_that_times_out_is_ok_only_if_the_sandbox_is_gone() {
        let fake = Fake::new(vec![Err(SandboxError::TimedOut), out(0, LISTING, "")]);
        assert_eq!(Sbx::new(&fake).remove("p0-claude"), Err(SandboxError::TimedOut));
        let fake = Fake::new(vec![Err(SandboxError::TimedOut), out(0, "[]", "")]);
        assert_eq!(Sbx::new(&fake).remove("p0-claude"), Ok(()));
    }

    #[test]
    fn list_named_takes_null_or_nothing_as_an_empty_list() {
        for text in ["null", "", "  \n"] {
            let fake = Fake::new(vec![out(0, text, "")]);
            assert_eq!(Sbx::new(&fake).list_named("t").unwrap(), Vec::<String>::new(), "{text:?}");
        }
    }

    #[test]
    fn a_failure_names_the_verb_and_status_even_without_stderr() {
        let spec = SandboxSpec { name: "n".into(), source_repo: "/r".into(), cpus: 1, memory: "1g".into() };
        assert_eq!(Sbx::new(&Fake::new(vec![out(2, "", "")])).create(&spec), Err(SandboxError::Failed("sbx create exited 2".into())));
        assert_eq!(Sbx::new(&Fake::new(vec![out(2, "", " bad\n")])).create(&spec), Err(SandboxError::Failed("sbx create exited 2: bad".into())));
    }

    #[test]
    fn list_named_returns_only_the_prefix() {
        let fake = Fake::new(vec![out(0, LISTING, ""), out(0, "[]", "")]);
        let sbx = Sbx::new(&fake);
        assert_eq!(sbx.list_named("treadle-").unwrap(), vec!["treadle-clm-12".to_string()]);
        assert_eq!(sbx.list_named("treadle-").unwrap(), Vec::<String>::new());
        assert_eq!(fake.calls.borrow()[0].1, strings(&["ls", "--format", "json"]));
    }

    #[test]
    fn list_named_rejects_output_that_is_not_a_listing() {
        let fake = Fake::new(vec![out(0, "not json", "")]);
        assert!(matches!(Sbx::new(&fake).list_named("t"), Err(SandboxError::Failed(_))));
    }

    #[test]
    fn process_captures_output_status_and_stdin() {
        let result = Process.run("sh", &strings(&["-c", "cat; echo err >&2; exit 3"]), Some("in"), Duration::from_secs(10)).unwrap();
        assert_eq!(result, ExecOutput { status: 3, stdout: "in".into(), stderr: "err\n".into() });
    }

    #[test]
    fn process_does_not_deadlock_on_large_output() {
        let result = Process.run("sh", &strings(&["-c", "head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2"]), None, Duration::from_secs(20)).unwrap();
        assert_eq!((result.stdout.len(), result.stderr.len()), (1_000_000, 1_000_000));
    }

    #[test]
    fn process_kills_at_the_timeout_including_its_children() {
        let started = Instant::now();
        // The shell's child holds the pipes open; the group kill must reach it.
        let result = Process.run("sh", &strings(&["-c", "sleep 30 & sleep 30"]), None, Duration::from_millis(300));
        assert_eq!(result, Err(SandboxError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    }

    #[test]
    fn process_returns_when_a_child_keeps_the_pipes_open_after_the_program_exits() {
        let started = Instant::now();
        let result = Process.run("sh", &strings(&["-c", "sleep 30 & echo hi"]), None, Duration::from_secs(20)).unwrap();
        assert_eq!((result.status, result.stdout.as_str()), (0, "hi\n"));
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    }

    #[test]
    fn an_interrupt_kills_the_running_program_and_its_children_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > {}; sleep 30", pidfile.display());
        // An injected flag, not the process-wide one: parallel tests never see it.
        let flag = Arc::new(AtomicBool::new(false));
        let raised = Arc::clone(&flag);
        let raiser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            raised.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = Process.run_polling("sh", &strings(&["-c", &script]), None, Duration::from_secs(30), &|| flag.load(Ordering::SeqCst));
        raiser.join().unwrap();
        assert_eq!(result, Err(SandboxError::Interrupted));
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        // The background `sleep` is gone too: the whole process group was killed.
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the process exists.
        // A killed orphan can linger as a zombie when PID 1 never reaps (a CI container): that is dead.
        let running = || {
            // SAFETY: signal 0 only checks that the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat.rsplit(')').next().map(|rest| !rest.trim_start().starts_with('Z')).unwrap_or(true),
                Err(_) => true,
            }
        };
        while running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!running(), "the child {pid} is still running");
    }

    #[test]
    fn a_host_git_never_prompts_for_credentials_and_other_programs_get_no_extra_variable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Stand-ins named like the programs: they print the variable instead of doing anything.
        let make = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\necho \"[${GIT_TERMINAL_PROMPT-unset}]\"\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().to_string()
        };
        let git = Process.run(&make("git"), &[], None, Duration::from_secs(5)).unwrap();
        assert_eq!(git.stdout.trim(), "[0]");
        if std::env::var_os("GIT_TERMINAL_PROMPT").is_none() {
            let other = Process.run(&make("sbx"), &[], None, Duration::from_secs(5)).unwrap();
            assert_eq!(other.stdout.trim(), "[unset]");
        }
    }

    #[test]
    fn a_program_is_not_started_once_the_interrupt_is_already_set() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let result = Process.run_polling("touch", &strings(&[marker.to_str().unwrap()]), None, Duration::from_secs(5), &|| true);
        assert_eq!(result, Err(SandboxError::Interrupted));
        assert!(!marker.exists());
    }

    #[test]
    fn plain_run_ignores_the_interrupt_flag_so_cleanup_can_still_run() {
        let result = Process.run_polling("sh", &strings(&["-c", "exit 0"]), None, Duration::from_secs(5), &|| false).unwrap();
        assert_eq!(result.status, 0);
        // `run` (rm, ls, the shielded exec) passes a flag that is never set.
        let _guard = PROCESS_FLAG.lock().unwrap_or_else(|e| e.into_inner());
        INTERRUPTED.store(true, Ordering::SeqCst);
        let plain = Process.run("sh", &strings(&["-c", "exit 4"]), None, Duration::from_secs(5));
        let interruptible = Process.run_interruptible("sh", &strings(&["-c", "exit 4"]), None, Duration::from_secs(5));
        INTERRUPTED.store(false, Ordering::SeqCst);
        assert_eq!(plain.unwrap().status, 4);
        assert_eq!(interruptible, Err(SandboxError::Interrupted));
    }

    #[test]
    fn sigterm_and_sigint_set_the_flag_through_the_installed_handlers() {
        let _guard = PROCESS_FLAG.lock().unwrap_or_else(|e| e.into_inner());
        install_signal_handlers();
        for signal in [libc::SIGTERM, libc::SIGINT] {
            INTERRUPTED.store(false, Ordering::SeqCst);
            // SAFETY: raise(3) to this process, whose handler only stores to the atomic.
            unsafe { libc::raise(signal) };
            assert!(interrupted(), "signal {signal}");
        }
        INTERRUPTED.store(false, Ordering::SeqCst);
        // Put the default back, so a later signal in this test process is not swallowed.
        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: restores the default action.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
    }

    #[test]
    fn a_missing_program_is_failed() {
        assert!(matches!(Process.run("treadle-no-such-program", &[], None, Duration::from_secs(1)), Err(SandboxError::Failed(_))));
    }
}
