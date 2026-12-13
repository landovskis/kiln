//! The sandbox interface and its `sbx` implementation. `Sbx` builds the
//! `sbx` argument vectors and reads the answers; a `CommandRunner` runs them,
//! so tests use a recording fake and never touch a real sandbox.

pub(crate) mod claude_cmd;
pub(crate) mod runner;
pub(crate) mod runner_owner;
pub(crate) mod runner_provision;
pub(crate) mod runner_scan;
#[cfg(test)]
pub(crate) mod runner_testkit;
pub(crate) mod selfcheck;
pub(crate) mod source_repo;

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

mod net;
pub use net::Network;
pub(crate) use net::worktree_common_dir;

/// What a sandbox is created from and with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    pub name: String,
    pub source_repo: PathBuf,
    pub cpus: u32,
    pub memory: String,
    pub network: Network,
    /// Host path -> in-sandbox path, mounted read-only (`HOST:TARGET:ro`) next to the primary workspace.
    pub read_only_mounts: Vec<(PathBuf, String)>,
    /// A local template image (`sbx create --template <tag> --pull never`) with the toolchain in it, for a provisioned sandbox.
    pub template: Option<String>,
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
    /// Kiln itself was asked to stop (Ctrl-C, SIGTERM): the command was killed before it finished.
    Interrupted,
    Failed(String),
}

/// Set by the SIGINT and SIGTERM handlers; read by [`interrupted`] and by `Process::run_interruptible`.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Whether Kiln was asked to stop since [`install_signal_handlers`].
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Asks in-flight passes to stop and clean up, as Ctrl-C does. For the daemon, which handles its own signals.
pub fn request_interrupt() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// The handler: only an atomic store (async-signal-safe). A second signal restores the default action and raises
/// itself again, so a Kiln stuck outside a command (waiting on the network) still dies on the second Ctrl-C.
extern "C" fn on_signal(signal: libc::c_int) {
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: signal(2) and raise(3) are async-signal-safe and touch no memory of ours.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}

/// Set once by the daemon, which installs its own handlers and sets this flag itself (`request_interrupt`) when its
/// grace period ends or a second signal arrives.
static DAEMON_OWNS_SIGNALS: AtomicBool = AtomicBool::new(false);

/// From now on [`install_signal_handlers`] installs nothing: the passes the daemon runs call it, and it must not
/// replace the daemon's handlers. The once-commands never call this, so they behave as before.
pub fn set_daemon_owns_signals() {
    DAEMON_OWNS_SIGNALS.store(true, Ordering::SeqCst);
}

/// Makes SIGINT and SIGTERM set the flag instead of ending the process, so a running station's sandbox is removed on
/// the way out. `sbx` runs in its own process group, so the terminal's SIGINT reaches only Kiln, and without a
/// handler no `Drop` runs and Claude keeps running in the sandbox. Call only for commands that run stations.
pub fn install_signal_handlers() {
    if DAEMON_OWNS_SIGNALS.load(Ordering::SeqCst) {
        return;
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: installs a handler that only stores to an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
}

pub trait Sandbox {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError>;
    /// Changes what a sandbox can reach, after the fetch step (`Network::None`, or `Network::Provider` for a model sandbox created with
    /// registries: RULING 12) or for it (`Network::Registries`).
    /// An `Err` means the network may be open: the caller must not run branch code in the sandbox. The default
    /// refuses, so an implementation that cannot do it fails closed.
    fn set_network(&self, _name: &str, _network: &Network) -> Result<(), SandboxError> {
        Err(SandboxError::Failed(
            "this sandbox cannot change its network".into(),
        ))
    }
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
    /// `exec` that an interrupt of Kiln does not cut short: for the cleanup after an interrupt (the stop signal to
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
    /// Writes `bytes` to the absolute path `dest` inside the sandbox. The content is never in an argument vector,
    /// a log or an error text.
    fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError>;
    /// Reads the file at the absolute path `src` inside the sandbox; one larger than `max` bytes is refused.
    fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError>;
}

/// Runs a program with an argument vector (no shell) and a hard timeout.
pub trait CommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError>;
    /// `run`, but an interrupt of Kiln kills the program and gives `Interrupted`. Runners that cannot be
    /// interrupted (the test fakes) need not override it.
    fn run_interruptible(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        self.run(program, args, stdin, timeout)
    }
}

/// The real runner: spawns the program and kills it (and its process group) at the timeout, and, for
/// `run_interruptible`, when Kiln is interrupted.
pub struct Process;

impl CommandRunner for Process {
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &|| false)
    }

    fn run_interruptible(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &interrupted)
    }
}

impl Process {
    /// The environment a program is started with, beyond what it inherits.
    fn prepare_env(command: &mut Command, program: &str) {
        let name = Path::new(program).file_name();
        // A host `git` that wants a password must fail, not wait on a terminal until the timeout.
        if name.is_some_and(|name| name == "git") {
            command.env("GIT_TERMINAL_PROMPT", "0");
        }
        // `sbx` hands its own environment's SSH agent on to the sandbox, where the self-check (rightly) fails: a station
        // must not reach the host's keys. A daemon started by launchd or from a login shell inherits the variable.
        if name.is_some_and(|name| name == "sbx") {
            command.env_remove("SSH_AUTH_SOCK");
        }
    }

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
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Its own process group, so the timeout can stop the program's children too.
        command.process_group(0);
        Self::prepare_env(&mut command, program);
        let mut child = command
            .spawn()
            .map_err(|e| SandboxError::Failed(format!("{program} cannot be run: {e}")))?;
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
            return Err(if was_interrupted {
                SandboxError::Interrupted
            } else {
                SandboxError::TimedOut
            });
        };
        // The program is gone, but a child of it may still hold a pipe open. Wait a
        // little for the ends, then keep what was read and stop the leftovers.
        let drain_deadline = Instant::now() + DRAIN_GRACE;
        let (stdout, out_done) = (stdout.bytes, stdout.done);
        let (stderr, err_done) = (stderr.bytes, stderr.done);
        let finished = [out_done, err_done].iter().all(|done| {
            done.recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
                .is_ok()
        });
        if !finished {
            // SAFETY: kill(2) on the group this call created; no memory is touched.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        drop(writer);
        let text = |bytes: Arc<Mutex<Vec<u8>>>| {
            String::from_utf8_lossy(&bytes.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
        };
        // A signal gives no code; -1 keeps it distinct from a command's own statuses.
        Ok(ExecOutput {
            status: status.code().unwrap_or(-1),
            stdout: text(stdout),
            stderr: text(stderr),
        })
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
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&chunk[..n]);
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
    if stderr.is_empty() {
        format!("sbx {verb} exited {}", output.status)
    } else {
        format!("sbx {verb} exited {}: {stderr}", output.status)
    }
}

pub struct Sbx<R: CommandRunner> {
    runner: R,
    /// Which sandboxes this process created with `Network::Registries`, and the hosts allowed to them (RULING 12).
    registries: Mutex<net::RegistryState>,
}

impl<R: CommandRunner> Sbx<R> {
    pub fn new(runner: R) -> Sbx<R> {
        Sbx {
            runner,
            registries: Mutex::default(),
        }
    }

    fn sbx(&self, args: &[&str], timeout: Duration) -> Result<ExecOutput, SandboxError> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        self.runner.run("sbx", &args, None, timeout)
    }

    /// Runs an `sbx` verb that has no answer but success. Only `create` may be interrupted: `rm` and `ls` are the
    /// cleanup after one.
    fn succeeds(
        &self,
        args: &[&str],
        timeout: Duration,
        interruptible: bool,
    ) -> Result<(), SandboxError> {
        let output = if interruptible {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            self.runner.run_interruptible("sbx", &args, None, timeout)?
        } else {
            self.sbx(args, timeout)?
        };
        if output.status == 0 {
            Ok(())
        } else {
            Err(SandboxError::Failed(failure(args[0], &output)))
        }
    }
}

/// The `sbx exec` argument vector.
fn exec_args(
    name: &str,
    user: ExecUser,
    env: &[(String, String)],
    workdir: Option<&str>,
    argv: &[String],
) -> Vec<String> {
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
    if output.status == SBX_COULD_NOT_RUN {
        Err(SandboxError::NotFound)
    } else {
        Ok(output)
    }
}

impl<R: CommandRunner> Sandbox for Sbx<R> {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
        // No `--publish`: a sandbox never opens a port on the host.
        let args = net::create_args(spec)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.succeeds(&args, CREATE_TIMEOUT, true)?;
        self.note_created(spec);
        Ok(())
    }

    fn set_network(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        self.apply_network(name, network)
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
        exec_answer(self.runner.run_interruptible(
            "sbx",
            &exec_args(name, user, env, workdir, argv),
            None,
            timeout,
        )?)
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
        exec_answer(self.runner.run(
            "sbx",
            &exec_args(name, user, env, workdir, argv),
            None,
            timeout,
        )?)
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        self.forget(name);
        let error = match self.succeeds(&["rm", "--force", name], QUICK_TIMEOUT, false) {
            Ok(()) => return Ok(()),
            Err(error @ (SandboxError::Failed(_) | SandboxError::TimedOut)) => error,
            Err(other) => return Err(other),
        };
        // sbx has no stable "not found" text; ask the listing instead of guessing at it.
        // A removal that failed or hung is a removal only if the sandbox is gone.
        if self.list_named(name)?.iter().any(|n| n == name) {
            Err(error)
        } else {
            Ok(())
        }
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
        Ok(listing
            .iter()
            .filter_map(|s| s["name"].as_str())
            .filter(|n| n.starts_with(prefix))
            .map(str::to_string)
            .collect())
    }
    fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
        check_transfer(name, dest)?;
        let dir = private_dir()?;
        let host = dir.path().join(HOST_FILE);
        std::fs::write(&host, bytes).map_err(|e| {
            SandboxError::Failed(format!("cannot stage the file for the sandbox: {e}"))
        })?;
        let target = format!("{name}:{dest}");
        let output = self.copy(&host.to_string_lossy(), &target)?;
        // Never NotFound: a failed upload is not evidence about any file, and "no such file" may be a missing directory or a dead daemon.
        if output.status == 0 {
            Ok(())
        } else {
            Err(SandboxError::Failed(failure("cp", &output)))
        }
    }

    fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
        check_transfer(name, src)?;
        let dir = private_dir()?;
        let host = dir.path().join(HOST_FILE);
        let output = self.copy(&format!("{name}:{src}"), &host.to_string_lossy())?;
        if output.status != 0 {
            // Only the source path itself being absent is NotFound. Any other "no such file" (the daemon's socket, a missing
            // `sbx`) is an outage and stays Failed. The wording is unproven until the live test has run.
            let stderr = output.stderr.to_lowercase();
            if stderr.contains(&src.to_lowercase())
                && (stderr.contains("no such file") || stderr.contains("not found"))
            {
                return Err(SandboxError::NotFound);
            }
            return Err(SandboxError::Failed(failure("cp", &output)));
        }
        read_regular(&host, src, max)
    }
}

/// The name of the staging file inside the private directory: fixed, never taken from the caller.
const HOST_FILE: &str = "payload";

/// A file copy may take a while (a git bundle), unlike `ls` and `rm`.
pub(crate) const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

/// A fresh directory only this user can enter (mode 0700); it and what is in it are removed on drop.
fn private_dir() -> Result<tempfile::TempDir, SandboxError> {
    tempfile::Builder::new()
        .prefix("kiln-cp-")
        .tempdir()
        .map_err(|e| SandboxError::Failed(format!("cannot make a private directory: {e}")))
}

/// Refuses a sandbox name or path that `sbx cp` could read as a flag or as another `SANDBOX:PATH` split.
fn check_transfer(name: &str, path: &str) -> Result<(), SandboxError> {
    let odd = |text: &str| text.chars().any(|c| c == '\0' || c == '\n' || c == '\r');
    if name.is_empty() || name.starts_with('-') || name.contains(':') || odd(name) {
        return Err(SandboxError::Failed(
            "the sandbox name cannot be used for a file copy".into(),
        ));
    }
    // `sbx cp` takes only an absolute sandbox path, which also rules out a leading `-`.
    if !path.starts_with('/') || odd(path) {
        return Err(SandboxError::Failed(
            "the sandbox path must be absolute and on one line".into(),
        ));
    }
    Ok(())
}

impl<R: CommandRunner> Sbx<R> {
    /// `sbx cp from to`, where one side is `SANDBOX:PATH`. A non-zero status is returned as data for the caller to judge.
    fn copy(&self, from: &str, to: &str) -> Result<ExecOutput, SandboxError> {
        self.sbx(&["cp", from, to], TRANSFER_TIMEOUT)
    }
}

/// Reads what `sbx cp` left at `host`, which the untrusted sandbox influenced: only a regular file (not a symlink to a host
/// file, a directory or a FIFO, judged before opening so nothing blocks), and at most `max` bytes, the cap and the read in one step.
fn read_regular(host: &Path, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
    use std::os::unix::fs::OpenOptionsExt;
    let meta = std::fs::symlink_metadata(host)
        .map_err(|e| SandboxError::Failed(format!("sbx cp left no file: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(SandboxError::Failed(format!("{src} is not a regular file")));
    }
    // O_NOFOLLOW and O_NONBLOCK close the gap between the check and the open.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(host)
        .map_err(|e| SandboxError::Failed(format!("cannot read the copied file: {e}")))?;
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| SandboxError::Failed(format!("cannot read the copied file: {e}")))?;
    if bytes.len() as u64 > max {
        return Err(SandboxError::Failed(format!(
            "{src} is too large: the limit is {max} bytes"
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Runs `body` in a child copy of this test binary that runs only the test `name`. The two tests that set the
    /// process-wide interrupt flag need the real global, and every `RealShell` and `Process` command in the other tests
    /// reads it, so setting it in the shared test process fails unrelated tests that happen to run at that moment. In
    /// the child the flag belongs to that one test. The parent fails unless the child ran the test and it passed.
    fn in_own_process(name: &str, body: impl FnOnce()) {
        const CHILD: &str = "KILN_TEST_OWN_PROCESS";
        if std::env::var_os(CHILD).is_some() {
            body();
            return;
        }
        let path = format!("sandbox::tests::{name}");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([path.as_str(), "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("1 passed"),
            "child test {path} did not pass:\n{text}"
        );
    }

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
            Fake {
                calls: RefCell::default(),
                answers: RefCell::new(answers.into()),
                interruptible: RefCell::default(),
            }
        }
    }

    impl CommandRunner for &Fake {
        fn run_interruptible(
            &self,
            program: &str,
            args: &[String],
            stdin: Option<&str>,
            timeout: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            self.interruptible.borrow_mut().push(args[0].clone());
            self.run(program, args, stdin, timeout)
        }
        fn run(
            &self,
            program: &str,
            args: &[String],
            stdin: Option<&str>,
            _timeout: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            self.calls.borrow_mut().push((
                program.to_string(),
                args.to_vec(),
                stdin.map(str::to_string),
            ));
            self.answers
                .borrow_mut()
                .pop_front()
                .expect("an unexpected extra call")
        }
    }

    fn out(status: i32, stdout: &str, stderr: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput {
            status,
            stdout: stdout.into(),
            stderr: stderr.into(),
        })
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
  {"name": "kiln-clm-12", "id": "x", "agent": "claude", "status": "running"}
]"#;

    #[test]
    fn create_uses_the_fixed_flags_and_never_publishes_a_port() {
        let fake = Fake::new(vec![out(0, "", "")]);
        let spec = SandboxSpec {
            name: "kiln-clm-12".into(),
            source_repo: "/src/repo".into(),
            cpus: 4,
            memory: "8g".into(),
            network: Network::default(),
            read_only_mounts: vec![],
            template: None,
        };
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
                "kiln-clm-12",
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
        let spec = SandboxSpec {
            name: "n".into(),
            source_repo: "/r".into(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::default(),
            read_only_mounts: vec![],
            template: None,
        };
        assert_eq!(
            Sbx::new(&fake).create(&spec),
            Err(SandboxError::Failed("sbx create exited 1: no space".into()))
        );
    }

    #[test]
    fn exec_passes_user_by_number_and_env_by_flag_never_in_argv_text() {
        let fake = Fake::new(vec![out(0, "hi", ""), out(0, "", "")]);
        let sbx = Sbx::new(&fake);
        let env = vec![("GIT_AUTHOR_NAME".to_string(), "kiln".to_string())];
        let result = sbx
            .exec(
                "n",
                ExecUser::Uid(1001),
                &env,
                Some("/work"),
                &strings(&["git", "status"]),
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            result,
            ExecOutput {
                status: 0,
                stdout: "hi".into(),
                stderr: String::new()
            }
        );
        sbx.exec(
            "n",
            ExecUser::Root,
            &[],
            None,
            &strings(&["id"]),
            Duration::from_secs(5),
        )
        .unwrap();
        let calls = fake.calls.borrow();
        assert_eq!(
            calls[0].1,
            strings(&[
                "exec",
                "--user",
                "1001",
                "--env",
                "GIT_AUTHOR_NAME=kiln",
                "--workdir",
                "/work",
                "n",
                "git",
                "status"
            ])
        );
        assert_eq!(calls[1].1, strings(&["exec", "--user", "root", "n", "id"]));
        // The variable's value is only ever the right-hand side of an --env pair.
        for (_, args, stdin) in calls.iter() {
            assert_eq!(stdin, &None);
            for (i, a) in args.iter().enumerate() {
                if a.contains("kiln") && a != "GIT_AUTHOR_NAME=kiln" {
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
        let spec = SandboxSpec {
            name: "n".into(),
            source_repo: "/r".into(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::default(),
            read_only_mounts: vec![],
            template: None,
        };
        sbx.create(&spec).unwrap();
        sbx.exec(
            "n",
            ExecUser::Root,
            &[],
            None,
            &strings(&["id"]),
            Duration::from_secs(1),
        )
        .unwrap();
        sbx.exec_shielded(
            "n",
            ExecUser::Root,
            &[],
            None,
            &strings(&["pkill"]),
            Duration::from_secs(1),
        )
        .unwrap();
        sbx.remove("n").unwrap();
        sbx.list_named("t").unwrap();
        assert_eq!(*fake.interruptible.borrow(), ["create", "exec"]);
        // The shielded exec is the same sbx command line as exec.
        assert_eq!(
            fake.calls.borrow()[2].1,
            strings(&["exec", "--user", "root", "n", "pkill"])
        );
    }

    #[test]
    fn an_interrupted_exec_is_interrupted_not_a_failure() {
        let fake = Fake::new(vec![Err(SandboxError::Interrupted)]);
        assert_eq!(
            Sbx::new(&fake).exec(
                "n",
                ExecUser::Root,
                &[],
                None,
                &strings(&["x"]),
                Duration::from_secs(1)
            ),
            Err(SandboxError::Interrupted)
        );
    }

    #[test]
    fn exec_exit_125_is_not_found_and_a_timeout_is_timed_out() {
        let fake = Fake::new(vec![
            out(125, "", "no such sandbox"),
            Err(SandboxError::TimedOut),
            out(7, "", "boom"),
        ]);
        let sbx = Sbx::new(&fake);
        let run = || {
            sbx.exec(
                "n",
                ExecUser::Root,
                &[],
                None,
                &strings(&["x"]),
                Duration::from_secs(1),
            )
        };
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
        assert_eq!(
            Sbx::new(&fake).remove("p0-claude"),
            Err(SandboxError::Failed("sbx rm exited 1: in use".into()))
        );
    }

    #[test]
    fn remove_that_times_out_is_ok_only_if_the_sandbox_is_gone() {
        let fake = Fake::new(vec![Err(SandboxError::TimedOut), out(0, LISTING, "")]);
        assert_eq!(
            Sbx::new(&fake).remove("p0-claude"),
            Err(SandboxError::TimedOut)
        );
        let fake = Fake::new(vec![Err(SandboxError::TimedOut), out(0, "[]", "")]);
        assert_eq!(Sbx::new(&fake).remove("p0-claude"), Ok(()));
    }

    #[test]
    fn list_named_takes_null_or_nothing_as_an_empty_list() {
        for text in ["null", "", "  \n"] {
            let fake = Fake::new(vec![out(0, text, "")]);
            assert_eq!(
                Sbx::new(&fake).list_named("t").unwrap(),
                Vec::<String>::new(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_failure_names_the_verb_and_status_even_without_stderr() {
        let spec = SandboxSpec {
            name: "n".into(),
            source_repo: "/r".into(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::default(),
            read_only_mounts: vec![],
            template: None,
        };
        assert_eq!(
            Sbx::new(&Fake::new(vec![out(2, "", "")])).create(&spec),
            Err(SandboxError::Failed("sbx create exited 2".into()))
        );
        assert_eq!(
            Sbx::new(&Fake::new(vec![out(2, "", " bad\n")])).create(&spec),
            Err(SandboxError::Failed("sbx create exited 2: bad".into()))
        );
    }

    #[test]
    fn list_named_returns_only_the_prefix() {
        let fake = Fake::new(vec![out(0, LISTING, ""), out(0, "[]", "")]);
        let sbx = Sbx::new(&fake);
        assert_eq!(
            sbx.list_named("kiln-").unwrap(),
            vec!["kiln-clm-12".to_string()]
        );
        assert_eq!(sbx.list_named("kiln-").unwrap(), Vec::<String>::new());
        assert_eq!(
            fake.calls.borrow()[0].1,
            strings(&["ls", "--format", "json"])
        );
    }

    #[test]
    fn list_named_rejects_output_that_is_not_a_listing() {
        let fake = Fake::new(vec![out(0, "not json", "")]);
        assert!(matches!(
            Sbx::new(&fake).list_named("t"),
            Err(SandboxError::Failed(_))
        ));
    }

    /// What a download leaves at the host path.
    type Leave = Box<dyn Fn(&Path)>;

    /// A stand-in for `sbx cp` over an in-memory sandbox: `SANDBOX:/path` on one side, a host path on the other.
    /// Records every argument vector, and what the host file held when the copy ran.
    #[derive(Default)]
    struct CpFake {
        files: RefCell<std::collections::HashMap<String, Vec<u8>>>,
        argvs: RefCell<Vec<Vec<String>>>,
        host_paths: RefCell<Vec<PathBuf>>,
        /// When set, every copy fails with this stderr.
        fail: RefCell<Option<(i32, String)>>,
        /// When set, a download leaves what this makes at the host path instead of the file's bytes.
        leave: RefCell<Option<Leave>>,
    }

    impl CommandRunner for &CpFake {
        fn run(
            &self,
            program: &str,
            args: &[String],
            stdin: Option<&str>,
            _timeout: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            assert_eq!((program, args[0].as_str(), stdin), ("sbx", "cp", None));
            self.argvs.borrow_mut().push(args.to_vec());
            if let Some((status, stderr)) = self.fail.borrow().clone() {
                return out(status, "", &stderr);
            }
            let (from, to) = (&args[1], &args[2]);
            if let Some((_, path)) = to.split_once(":/") {
                let host = PathBuf::from(from);
                self.host_paths.borrow_mut().push(host.clone());
                self.files
                    .borrow_mut()
                    .insert(format!("/{path}"), std::fs::read(host).unwrap());
                return out(0, "", "");
            }
            let (_, path) = from.split_once(":/").expect("one side is a sandbox path");
            match self.files.borrow().get(&format!("/{path}")) {
                Some(bytes) => {
                    self.host_paths.borrow_mut().push(PathBuf::from(to));
                    match &*self.leave.borrow() {
                        Some(leave) => leave(Path::new(to)),
                        None => std::fs::write(to, bytes).unwrap(),
                    }
                    out(0, "", "")
                }
                None => out(
                    1,
                    "",
                    &format!("Error: stat /{path}: no such file or directory"),
                ),
            }
        }
    }

    #[test]
    fn get_file_returns_the_bytes_and_refuses_over_the_cap() {
        let fake = CpFake::default();
        fake.files
            .borrow_mut()
            .insert("/work/out.bundle".into(), b"0123456789".to_vec());
        let sbx = Sbx::new(&fake);
        assert_eq!(
            sbx.get_file("n", "/work/out.bundle", 10),
            Ok(b"0123456789".to_vec())
        );
        let args = fake.argvs.borrow()[0].clone();
        assert_eq!(
            (args[0].as_str(), args[1].as_str()),
            ("cp", "n:/work/out.bundle")
        );
        let refused = sbx.get_file("n", "/work/out.bundle", 9);
        assert!(
            matches!(&refused, Err(SandboxError::Failed(text)) if text.contains("too large") && text.contains('9')),
            "{refused:?}"
        );
        // The temporary host file is gone on both paths.
        for path in fake.host_paths.borrow().iter() {
            assert!(!path.exists(), "{path:?} was left behind");
            assert!(
                !path.parent().unwrap().exists(),
                "{path:?}'s directory was left behind"
            );
        }
    }

    #[test]
    fn put_file_writes_without_the_content_in_the_logs_or_errors() {
        let secret = b"SECRET-TOKEN-0451";
        let fake = CpFake::default();
        let sbx = Sbx::new(&fake);
        sbx.put_file("n", "/work/in.txt", secret).unwrap();
        assert_eq!(fake.files.borrow()["/work/in.txt"], secret.to_vec());
        *fake.fail.borrow_mut() = Some((1, "Error: permission denied".into()));
        let error = sbx.put_file("n", "/work/in.txt", secret).unwrap_err();
        assert_eq!(
            error,
            SandboxError::Failed("sbx cp exited 1: Error: permission denied".into())
        );
        for argv in fake.argvs.borrow().iter() {
            assert_eq!(argv.len(), 3);
            for arg in argv {
                assert!(!arg.contains("SECRET"), "{arg}");
            }
        }
        assert!(!format!("{error:?}").contains("SECRET"));
        // The host file is removed after a failure too, and its name came from nowhere the caller controls.
        for path in fake.host_paths.borrow().iter() {
            assert!(!path.exists(), "{path:?} was left behind");
        }
        assert!(
            fake.argvs
                .borrow()
                .iter()
                .all(|argv| !argv[1].contains("in.txt"))
        );
    }

    #[test]
    fn a_binary_file_survives_the_round_trip() {
        let bytes: Vec<u8> = (0..=255u8).chain((0..=255u8).rev()).collect();
        let fake = CpFake::default();
        let sbx = Sbx::new(&fake);
        sbx.put_file("n", "/tmp/blob.bin", &bytes).unwrap();
        assert_eq!(sbx.get_file("n", "/tmp/blob.bin", 4096), Ok(bytes));
        assert_eq!(
            sbx.get_file("n", "/tmp/empty", 4096),
            Err(SandboxError::NotFound)
        );
    }

    #[test]
    fn a_missing_source_file_is_not_found_and_nothing_else_is() {
        let fake = CpFake::default();
        assert_eq!(
            Sbx::new(&fake).get_file("n", "/work/none", 10),
            Err(SandboxError::NotFound)
        );
        // Outages that also say "no such file" or "not found" stay Failed, for get and for put.
        let outages = [
            "Error: dial unix /Users/a/.sbx/sandboxd.sock: connect: no such file or directory",
            "sh: sbx: command not found",
            "Error: sandbox \"n\" not found",
            "Error: stat /work/out: no such file or directory",
        ];
        for text in outages {
            let fake = Fake::new(vec![out(1, "", text), out(1, "", text)]);
            let sbx = Sbx::new(&fake);
            let wanted = SandboxError::Failed(format!("sbx cp exited 1: {text}"));
            // The last text names /work/out, not the file asked for.
            assert_eq!(
                sbx.get_file("n", "/work/none", 10),
                Err(wanted.clone()),
                "{text}"
            );
            assert_eq!(sbx.put_file("n", "/work/none", b"x"), Err(wanted), "{text}");
        }
        // A put into a missing sandbox-side directory is Failed even when the text names the path.
        let fake = Fake::new(vec![out(
            1,
            "",
            "Error: stat /missing/dir/f: no such file or directory",
        )]);
        assert!(matches!(
            Sbx::new(&fake).put_file("n", "/missing/dir/f", b"x"),
            Err(SandboxError::Failed(_))
        ));
        let fake = Fake::new(vec![out(1, "", "disk full")]);
        assert_eq!(
            Sbx::new(&fake).get_file("n", "/work/none", 10),
            Err(SandboxError::Failed("sbx cp exited 1: disk full".into()))
        );
    }

    #[test]
    fn get_file_reads_only_a_regular_file() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("host-secret");
        std::fs::write(&target, b"HOST SECRET").unwrap();
        let fake = CpFake::default();
        fake.files
            .borrow_mut()
            .insert("/work/f".into(), b"x".to_vec());
        let sbx = Sbx::new(&fake);
        let link = target.clone();
        *fake.leave.borrow_mut() = Some(Box::new(move |to| {
            std::os::unix::fs::symlink(&link, to).unwrap()
        }));
        let refused = sbx.get_file("n", "/work/f", 100);
        assert!(
            matches!(&refused, Err(SandboxError::Failed(t)) if t.contains("not a regular file")),
            "{refused:?}"
        );
        assert!(!format!("{refused:?}").contains("SECRET"));
        *fake.leave.borrow_mut() = Some(Box::new(|to| std::fs::create_dir(to).unwrap()));
        assert!(
            matches!(sbx.get_file("n", "/work/f", 100), Err(SandboxError::Failed(t)) if t.contains("not a regular file"))
        );
        // A FIFO is judged before it is opened, so this returns instead of waiting for a writer.
        *fake.leave.borrow_mut() = Some(Box::new(|to| {
            let path = std::ffi::CString::new(to.to_str().unwrap()).unwrap();
            // SAFETY: mkfifo(3) on a NUL-terminated path in our own temp directory.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }));
        assert!(
            matches!(sbx.get_file("n", "/work/f", 100), Err(SandboxError::Failed(t)) if t.contains("not a regular file"))
        );
        // The link's target is untouched, and an over-cap file is refused by the bounded read.
        assert_eq!(std::fs::read(&target).unwrap(), b"HOST SECRET");
        *fake.leave.borrow_mut() = Some(Box::new(|to| std::fs::write(to, vec![7u8; 11]).unwrap()));
        let big = sbx.get_file("n", "/work/f", 10);
        assert!(
            matches!(&big, Err(SandboxError::Failed(t)) if t.contains("too large")),
            "{big:?}"
        );
        assert_eq!(sbx.get_file("n", "/work/f", 11), Ok(vec![7u8; 11]));
    }

    #[test]
    fn file_transfer_refuses_names_and_paths_sbx_could_misread() {
        let fake = CpFake::default();
        let sbx = Sbx::new(&fake);
        for bad in ["", "-n", "a:b", "a\nb", "a\0b"] {
            assert!(
                matches!(sbx.put_file(bad, "/x", b""), Err(SandboxError::Failed(_))),
                "name {bad:?}"
            );
            assert!(
                matches!(sbx.get_file(bad, "/x", 1), Err(SandboxError::Failed(_))),
                "name {bad:?}"
            );
        }
        for bad in ["", "x", "-x", "/a\nb", "/a\0b"] {
            assert!(
                matches!(sbx.put_file("n", bad, b""), Err(SandboxError::Failed(_))),
                "path {bad:?}"
            );
            assert!(
                matches!(sbx.get_file("n", bad, 1), Err(SandboxError::Failed(_))),
                "path {bad:?}"
            );
        }
        assert!(
            fake.argvs.borrow().is_empty(),
            "nothing is run for a refused name"
        );
    }

    /// Needs a real `sbx` and a running sandbox named by KILN_LIVE_SANDBOX; unproven until run by hand:
    /// `KILN_LIVE_SANDBOX=<name> cargo test sbx_file_round_trip_live -- --ignored`.
    #[test]
    #[ignore]
    fn sbx_file_round_trip_live() {
        let name =
            std::env::var("KILN_LIVE_SANDBOX").expect("KILN_LIVE_SANDBOX names a running sandbox");
        let sbx = Sbx::new(Process);
        let bytes: Vec<u8> = (0..=255u8).collect();
        sbx.put_file(&name, "/tmp/kiln-round-trip.bin", &bytes)
            .unwrap();
        assert_eq!(
            sbx.get_file(&name, "/tmp/kiln-round-trip.bin", 1024)
                .unwrap(),
            bytes
        );
        assert!(matches!(
            sbx.get_file(&name, "/tmp/kiln-round-trip.bin", 10),
            Err(SandboxError::Failed(_))
        ));
        assert_eq!(
            sbx.get_file(&name, "/tmp/kiln-does-not-exist", 10),
            Err(SandboxError::NotFound)
        );
    }

    #[test]
    fn sbx_is_started_without_the_hosts_ssh_agent() {
        let removed = |program: &str| {
            let mut command = Command::new(program);
            Process::prepare_env(&mut command, program);
            command
                .get_envs()
                .any(|(name, value)| name == "SSH_AUTH_SOCK" && value.is_none())
        };
        assert!(removed("sbx"));
        assert!(removed("/opt/homebrew/bin/sbx"));
        assert!(
            !removed("git"),
            "a host git may need its agent for an ssh remote"
        );
        assert!(!removed("sh"));
    }

    #[test]
    fn process_captures_output_status_and_stdin() {
        let result = Process
            .run(
                "sh",
                &strings(&["-c", "cat; echo err >&2; exit 3"]),
                Some("in"),
                Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(
            result,
            ExecOutput {
                status: 3,
                stdout: "in".into(),
                stderr: "err\n".into()
            }
        );
    }

    #[test]
    fn process_does_not_deadlock_on_large_output() {
        let result = Process
            .run(
                "sh",
                &strings(&[
                    "-c",
                    "head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2",
                ]),
                None,
                Duration::from_secs(20),
            )
            .unwrap();
        assert_eq!(
            (result.stdout.len(), result.stderr.len()),
            (1_000_000, 1_000_000)
        );
    }

    #[test]
    fn process_kills_at_the_timeout_including_its_children() {
        let started = Instant::now();
        // The shell's child holds the pipes open; the group kill must reach it.
        let result = Process.run(
            "sh",
            &strings(&["-c", "sleep 30 & sleep 30"]),
            None,
            Duration::from_millis(300),
        );
        assert_eq!(result, Err(SandboxError::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn process_returns_when_a_child_keeps_the_pipes_open_after_the_program_exits() {
        let started = Instant::now();
        let result = Process
            .run(
                "sh",
                &strings(&["-c", "sleep 30 & echo hi"]),
                None,
                Duration::from_secs(20),
            )
            .unwrap();
        assert_eq!((result.status, result.stdout.as_str()), (0, "hi\n"));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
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
        let result = Process.run_polling(
            "sh",
            &strings(&["-c", &script]),
            None,
            Duration::from_secs(30),
            &|| flag.load(Ordering::SeqCst),
        );
        raiser.join().unwrap();
        assert_eq!(result, Err(SandboxError::Interrupted));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        // The background `sleep` is gone too: the whole process group was killed.
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the process exists.
        // A killed orphan can linger as a zombie when PID 1 never reaps (a CI container): that is dead.
        let running = || {
            // SAFETY: signal 0 only checks that the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat
                    .rsplit(')')
                    .next()
                    .map(|rest| !rest.trim_start().starts_with('Z'))
                    .unwrap_or(true),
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
            std::fs::write(
                &path,
                "#!/bin/sh\necho \"[${GIT_TERMINAL_PROMPT-unset}]\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().to_string()
        };
        let git = Process
            .run(&make("git"), &[], None, Duration::from_secs(5))
            .unwrap();
        assert_eq!(git.stdout.trim(), "[0]");
        if std::env::var_os("GIT_TERMINAL_PROMPT").is_none() {
            let other = Process
                .run(&make("sbx"), &[], None, Duration::from_secs(5))
                .unwrap();
            assert_eq!(other.stdout.trim(), "[unset]");
        }
    }

    #[test]
    fn a_program_is_not_started_once_the_interrupt_is_already_set() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let result = Process.run_polling(
            "touch",
            &strings(&[marker.to_str().unwrap()]),
            None,
            Duration::from_secs(5),
            &|| true,
        );
        assert_eq!(result, Err(SandboxError::Interrupted));
        assert!(!marker.exists());
    }

    #[test]
    fn plain_run_ignores_the_interrupt_flag_so_cleanup_can_still_run() {
        let result = Process
            .run_polling(
                "sh",
                &strings(&["-c", "exit 0"]),
                None,
                Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
        assert_eq!(result.status, 0);
        // `run` (rm, ls, the shielded exec) passes a flag that is never set.
        in_own_process(
            "plain_run_ignores_the_interrupt_flag_so_cleanup_can_still_run",
            || {
                INTERRUPTED.store(true, Ordering::SeqCst);
                let plain = Process.run(
                    "sh",
                    &strings(&["-c", "exit 4"]),
                    None,
                    Duration::from_secs(5),
                );
                let interruptible = Process.run_interruptible(
                    "sh",
                    &strings(&["-c", "exit 4"]),
                    None,
                    Duration::from_secs(5),
                );
                INTERRUPTED.store(false, Ordering::SeqCst);
                assert_eq!(plain.unwrap().status, 4);
                assert_eq!(interruptible, Err(SandboxError::Interrupted));
            },
        );
    }

    #[test]
    fn sigterm_and_sigint_set_the_flag_through_the_installed_handlers() {
        in_own_process(
            "sigterm_and_sigint_set_the_flag_through_the_installed_handlers",
            || {
                install_signal_handlers();
                for signal in [libc::SIGTERM, libc::SIGINT] {
                    INTERRUPTED.store(false, Ordering::SeqCst);
                    // SAFETY: raise(3) to this process, whose handler only stores to the atomic.
                    unsafe { libc::raise(signal) };
                    assert!(interrupted(), "signal {signal}");
                }
                INTERRUPTED.store(false, Ordering::SeqCst);
            },
        );
    }

    #[test]
    fn install_signal_handlers_is_a_no_op_once_the_daemon_owns_signals() {
        in_own_process(
            "install_signal_handlers_is_a_no_op_once_the_daemon_owns_signals",
            || {
                set_daemon_owns_signals();
                crate::daemon::shutdown::install();
                install_signal_handlers();
                // SAFETY: raise(3) to this process, whose handler only increments an atomic.
                unsafe { libc::raise(libc::SIGTERM) };
                assert_eq!(crate::daemon::shutdown::signals(), 1);
                assert!(!interrupted(), "the pass's handler replaced the daemon's");
                unsafe { libc::raise(libc::SIGTERM) };
                assert_eq!(
                    crate::daemon::shutdown::signals(),
                    2,
                    "a second signal must not kill the process"
                );
                assert!(!interrupted());
            },
        );
    }

    #[test]
    fn install_signal_handlers_still_installs_when_the_daemon_does_not_own_signals() {
        in_own_process(
            "install_signal_handlers_still_installs_when_the_daemon_does_not_own_signals",
            || {
                crate::daemon::shutdown::install();
                install_signal_handlers();
                // SAFETY: raise(3) to this process, whose handler only stores to the atomic.
                unsafe { libc::raise(libc::SIGTERM) };
                assert!(interrupted());
                assert_eq!(crate::daemon::shutdown::signals(), 0);
                INTERRUPTED.store(false, Ordering::SeqCst);
            },
        );
    }

    #[test]
    fn a_missing_program_is_failed() {
        assert!(matches!(
            Process.run("kiln-no-such-program", &[], None, Duration::from_secs(1)),
            Err(SandboxError::Failed(_))
        ));
    }
}
