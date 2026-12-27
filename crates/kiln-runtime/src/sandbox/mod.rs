//! The sandboxes: the interface (`kiln-core`'s `Sandbox`), its Docker implementation (`docker`, behind the proxy's networks,
//! `docker_net`), and what runs in them. A `CommandRunner` runs the host's commands, so tests use a recording fake and never touch
//! a real sandbox.

pub(crate) mod claude_cmd;
pub(crate) mod db;
pub mod docker;
pub(crate) mod docker_net;
pub(crate) mod infra;
#[cfg(test)]
mod live_docker;
#[cfg(test)]
mod live_testkit;
mod recorder;
pub(crate) mod runner;
pub(crate) mod runner_owner;
pub(crate) mod runner_provision;
pub(crate) mod runner_scan;
#[cfg(test)]
pub(crate) mod runner_testkit;
pub(crate) mod selfcheck;
pub(crate) mod source_repo;
pub(crate) mod stale;
pub(crate) mod worktree;

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{Config, SandboxConfig};
use crate::proxy::client::ProxyClient;
use crate::shared::shell::kill_leftovers;
use docker::Docker;
use docker_net::DockerNetworks;
use stale::DockerStale;

pub use kiln_core::sandbox::Caller;
use kiln_core::sandbox::Guarded;
pub use kiln_core::sandbox::{ExecOutput, ExecUser, Network, Sandbox, SandboxError, SandboxSpec, Watch};
pub(crate) use worktree::{clone_worktree, worktree_common_dir};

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
/// the way out. `docker` runs in its own process group, so the terminal's SIGINT reaches only Kiln, and without a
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

/// Runs a program with an argument vector (no shell) and a hard timeout.
pub trait CommandRunner {
    fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError>;
    /// `run`, but an interrupt of Kiln kills the program and gives `Interrupted`. Runners that cannot be
    /// interrupted (the test fakes) need not override it.
    fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run(program, args, stdin, timeout)
    }
    /// `run_interruptible` (with no standard input) that shows `watch` the standard output as it arrives. The default,
    /// for runners that cannot stream (the test fakes), hands over the lines once the program has ended.
    fn run_watched(&self, program: &str, args: &[String], timeout: Duration, watch: &mut dyn Watch) -> Result<ExecOutput, SandboxError> {
        let output = self.run_interruptible(program, args, None, timeout)?;
        let mut watch = Guarded::new(watch);
        output.stdout.lines().for_each(|line| watch.line(line));
        Ok(output)
    }
}

impl CommandRunner for &dyn CommandRunner {
    fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        (**self).run(program, args, stdin, timeout)
    }
    fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        (**self).run_interruptible(program, args, stdin, timeout)
    }
    fn run_watched(&self, program: &str, args: &[String], timeout: Duration, watch: &mut dyn Watch) -> Result<ExecOutput, SandboxError> {
        (**self).run_watched(program, args, timeout, watch)
    }
}

/// The `[sandbox]` settings, which every command that makes sandboxes needs.
pub(crate) fn sandbox_config(cfg: &Config) -> Result<&SandboxConfig, String> {
    match cfg.sandbox() {
        Ok(Some(sandbox)) => Ok(sandbox),
        Ok(None) => Err("[sandbox] is not configured: the sandboxes need it".to_string()),
        Err(problems) => Err(format!("the [sandbox] section has problems: {}", problems.join("; "))),
    }
}

/// The sandboxes every command and every pass of the daemon makes: Docker containers on their work items' networks behind
/// the proxy, once `infra::ensure` has made sure the proxy, OPA and Postgres run. Called once per command or pass; an
/// error is why no sandbox can be made.
pub fn backend(cfg: &SandboxConfig) -> Result<Docker<Process>, String> {
    let infra::Infra { proxy, db, .. } = infra::ensure_for_backend(cfg)?;
    Ok(Docker::new(Process, Box::new(DockerNetworks::new(Process, proxy)), cfg.image.clone()).with_db(db))
}

/// `backend` for `cfg`'s `[sandbox]`, and the stale sweep's part beside the sandboxes (`DockerStale`): what every command
/// that makes sandboxes is given.
pub(crate) fn backends(cfg: &Config) -> Result<(Docker<Process>, DockerStale<Process, ProxyClient>), String> {
    let sandbox = sandbox_config(cfg)?;
    Ok((backend(sandbox)?, DockerStale::from_config(sandbox)?))
}

/// The real runner: spawns the program and kills it (and its process group) at the timeout, and, for
/// `run_interruptible`, when Kiln is interrupted.
#[derive(Debug)]
pub struct Process;

impl CommandRunner for Process {
    fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &|| false, None)
    }

    fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, stdin, timeout, &interrupted, None)
    }

    fn run_watched(&self, program: &str, args: &[String], timeout: Duration, watch: &mut dyn Watch) -> Result<ExecOutput, SandboxError> {
        self.run_polling(program, args, None, timeout, &interrupted, Some(watch))
    }
}

impl Process {
    /// The environment a program is started with, beyond what it inherits.
    fn prepare_env(command: &mut Command, program: &str) {
        // A host `git` that wants a password must fail, not wait on a terminal until the timeout.
        if Path::new(program).file_name().is_some_and(|name| name == "git") {
            command.env("GIT_TERMINAL_PROMPT", "0");
        }
    }

    /// Runs the program, polling every 10 ms for its exit, the deadline and `interrupted`. At each poll `watch` gets the
    /// whole lines of standard output that arrived since the last one, and a tick.
    fn run_polling(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
        interrupted: &dyn Fn() -> bool,
        watch: Option<&mut dyn Watch>,
    ) -> Result<ExecOutput, SandboxError> {
        if interrupted() {
            return Err(SandboxError::Interrupted);
        }
        let mut command = Command::new(program);
        command.args(args).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Its own process group, so the timeout can stop the program's children too.
        command.process_group(0);
        Self::prepare_env(&mut command, program);
        let mut child = command.spawn().map_err(|e| SandboxError::Failed(format!("{program} cannot be run: {e}")))?;
        let pid = child.id();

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
        // How much of standard output `watch` has had.
        let mut delivered = 0;
        let mut watch = watch.map(Guarded::new);
        let mut was_interrupted = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if interrupted() => {
                    was_interrupted = true;
                    break None;
                }
                Ok(None) if Instant::now() >= deadline => break None,
                Ok(None) => {
                    if let Some(watch) = &mut watch {
                        delivered = deliver_lines(&stdout.bytes, delivered, watch);
                        watch.tick();
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(SandboxError::Failed(format!("waiting for {program}: {e}"))),
            }
        };
        let Some(status) = status else {
            let _ = child.kill();
            let _ = child.wait();
            kill_leftovers(program, pid);
            // What arrived since the last poll; an unfinished last line is not a line.
            if let Some(watch) = &mut watch {
                deliver_lines(&stdout.bytes, delivered, watch);
            }
            return Err(if was_interrupted { SandboxError::Interrupted } else { SandboxError::TimedOut });
        };
        // The program is gone, but a child of it may still hold a pipe open. Wait a
        // little for the ends, then keep what was read and stop the leftovers.
        let drain_deadline = Instant::now() + DRAIN_GRACE;
        let (stdout, out_done) = (stdout.bytes, stdout.done);
        let (stderr, err_done) = (stderr.bytes, stderr.done);
        let finished = [out_done, err_done].iter().all(|done| done.recv_timeout(drain_deadline.saturating_duration_since(Instant::now())).is_ok());
        if !finished {
            kill_leftovers(program, pid);
        }
        drop(writer);
        let text = |bytes: Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&bytes.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        // The program has ended, so what follows its last newline is a whole line too. The buffer is taken, not copied;
        // what a leftover child still writes is not read.
        let stdout = std::mem::take(&mut *stdout.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(watch) = &mut watch {
            String::from_utf8_lossy(&stdout[delivered..]).lines().for_each(|line| watch.line(line));
        }
        // A signal gives no code; -1 keeps it distinct from a command's own statuses.
        Ok(ExecOutput { status: status.code().unwrap_or(-1), stdout: into_text(stdout), stderr: text(stderr) })
    }
}

/// Hands `watch` the lines of `bytes` that end after `from`, and returns where the next one starts. The lock is let go
/// before `watch` is called, so a slow watcher never stops the pipe being read.
fn deliver_lines(bytes: &Mutex<Vec<u8>>, from: usize, watch: &mut dyn Watch) -> usize {
    let (text, next) = {
        let bytes = bytes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(last_newline) = bytes[from..].iter().rposition(|&byte| byte == b'\n') else {
            return from;
        };
        let next = from + last_newline + 1;
        // Cut after a newline, so no character is split.
        (String::from_utf8_lossy(&bytes[from..next]).into_owned(), next)
    };
    text.lines().for_each(|line| watch.line(line));
    next
}

/// `bytes` as text, without a second copy when they are UTF-8.
fn into_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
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

/// The longest making a sandbox may take (a clone of the repository is part of it); listing and removing are quick.
pub(crate) const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const QUICK_TIMEOUT: Duration = Duration::from_secs(60);

/// The name of the staging file inside the private directory: fixed, never taken from the caller.
const HOST_FILE: &str = "payload";

/// A file copy may take a while (a git bundle), unlike `ls` and `rm`.
pub(crate) const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

/// A fresh directory only this user can enter (mode 0700); it and what is in it are removed on drop.
fn private_dir() -> Result<tempfile::TempDir, SandboxError> {
    tempfile::Builder::new().prefix("kiln-cp-").tempdir().map_err(|e| SandboxError::Failed(format!("cannot make a private directory: {e}")))
}

/// Refuses a sandbox name or path that `docker cp` could read as a flag or as another `CONTAINER:PATH` split.
fn check_transfer(name: &str, path: &str) -> Result<(), SandboxError> {
    let odd = |text: &str| text.chars().any(|c| c == '\0' || c == '\n' || c == '\r');
    if name.is_empty() || name.starts_with('-') || name.contains(':') || odd(name) {
        return Err(SandboxError::Failed("the sandbox name cannot be used for a file copy".into()));
    }
    // An absolute path also rules out a leading `-`.
    if !path.starts_with('/') || odd(path) {
        return Err(SandboxError::Failed("the sandbox path must be absolute and on one line".into()));
    }
    Ok(())
}

/// Reads what `docker cp` left at `host`, which the untrusted sandbox influenced: only a regular file (not a symlink to a host
/// file, a directory or a FIFO, judged before opening so nothing blocks), and at most `max` bytes, the cap and the read in one step.
fn read_regular(host: &Path, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
    use std::os::unix::fs::OpenOptionsExt;
    let meta = std::fs::symlink_metadata(host).map_err(|e| SandboxError::Failed(format!("docker cp left no file: {e}")))?;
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
    file.take(max.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| SandboxError::Failed(format!("cannot read the copied file: {e}")))?;
    if bytes.len() as u64 > max {
        return Err(SandboxError::Failed(format!("{src} is too large: the limit is {max} bytes")));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::delays_that_leave_children;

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
        let out =
            std::process::Command::new(std::env::current_exe().unwrap()).args([path.as_str(), "--exact", "--test-threads=1"]).env(CHILD, "1").output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "child test {path} did not pass:\n{text}");
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_copied_file_is_read_only_if_it_is_a_regular_file_within_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("plain"), vec![7u8; 11]).unwrap();
        assert_eq!(read_regular(&at("plain"), "/work/f", 11), Ok(vec![7u8; 11]));
        let big = read_regular(&at("plain"), "/work/f", 10);
        assert!(matches!(&big, Err(SandboxError::Failed(t)) if t.contains("/work/f is too large")), "{big:?}");
        // A link to a host file, a directory, and a FIFO, which is judged before it is opened, so this does not wait for a writer.
        std::fs::write(at("host-secret"), b"HOST SECRET").unwrap();
        std::os::unix::fs::symlink(at("host-secret"), at("link")).unwrap();
        std::fs::create_dir(at("dir")).unwrap();
        let fifo = std::ffi::CString::new(at("fifo").to_str().unwrap()).unwrap();
        // SAFETY: mkfifo(3) on a NUL-terminated path in our own temp directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        for odd in ["link", "dir", "fifo"] {
            let refused = read_regular(&at(odd), "/work/f", 100);
            assert!(matches!(&refused, Err(SandboxError::Failed(t)) if t.contains("not a regular file")), "{odd}: {refused:?}");
            assert!(!format!("{refused:?}").contains("SECRET"));
        }
        assert!(matches!(read_regular(&at("none"), "/work/f", 100), Err(SandboxError::Failed(_))));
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
    fn a_timeout_reaches_the_children_a_program_is_starting() {
        // Spread over the forking, so some children are being forked as the signal is sent.
        let leaked = delays_that_leave_children((1..=20).map(|round| Duration::from_millis(5 * round)), |script, delay| {
            assert_eq!(Process.run("sh", &strings(&["-c", script]), None, delay), Err(SandboxError::TimedOut));
        });
        assert!(leaked.is_empty(), "a child outlived the timeouts of {leaked:?}");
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
        let result = Process.run_polling("sh", &strings(&["-c", &script]), None, Duration::from_secs(30), &|| flag.load(Ordering::SeqCst), None);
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
        let dir = tempfile::tempdir().unwrap();
        // The shell under the programs' names, printing the variable. A link, not a script written here: Linux refuses to
        // run a file that is open for writing ("Text file busy"), and a child another test forks can still hold it open.
        let printed = |name: &str| {
            let path = dir.path().join(name);
            std::os::unix::fs::symlink("/bin/sh", &path).unwrap();
            let args = strings(&["-c", "echo \"[${GIT_TERMINAL_PROMPT-unset}]\""]);
            Process.run(path.to_str().unwrap(), &args, None, Duration::from_secs(5)).unwrap().stdout.trim().to_string()
        };
        assert_eq!(printed("git"), "[0]");
        if std::env::var_os("GIT_TERMINAL_PROMPT").is_none() {
            assert_eq!(printed("docker"), "[unset]");
        }
    }

    #[test]
    fn a_program_is_not_started_once_the_interrupt_is_already_set() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let result = Process.run_polling("touch", &strings(&[marker.to_str().unwrap()]), None, Duration::from_secs(5), &|| true, None);
        assert_eq!(result, Err(SandboxError::Interrupted));
        assert!(!marker.exists());
    }

    #[test]
    fn plain_run_ignores_the_interrupt_flag_so_cleanup_can_still_run() {
        let result = Process.run_polling("sh", &strings(&["-c", "exit 0"]), None, Duration::from_secs(5), &|| false, None).unwrap();
        assert_eq!(result.status, 0);
        // `run` (rm, ls, the shielded exec) passes a flag that is never set.
        in_own_process("plain_run_ignores_the_interrupt_flag_so_cleanup_can_still_run", || {
            INTERRUPTED.store(true, Ordering::SeqCst);
            let plain = Process.run("sh", &strings(&["-c", "exit 4"]), None, Duration::from_secs(5));
            let interruptible = Process.run_interruptible("sh", &strings(&["-c", "exit 4"]), None, Duration::from_secs(5));
            INTERRUPTED.store(false, Ordering::SeqCst);
            assert_eq!(plain.unwrap().status, 4);
            assert_eq!(interruptible, Err(SandboxError::Interrupted));
        });
    }

    #[test]
    fn sigterm_and_sigint_set_the_flag_through_the_installed_handlers() {
        in_own_process("sigterm_and_sigint_set_the_flag_through_the_installed_handlers", || {
            install_signal_handlers();
            for signal in [libc::SIGTERM, libc::SIGINT] {
                INTERRUPTED.store(false, Ordering::SeqCst);
                // SAFETY: raise(3) to this process, whose handler only stores to the atomic.
                unsafe { libc::raise(signal) };
                assert!(interrupted(), "signal {signal}");
            }
            INTERRUPTED.store(false, Ordering::SeqCst);
        });
    }

    #[test]
    fn install_signal_handlers_is_a_no_op_once_the_daemon_owns_signals() {
        in_own_process("install_signal_handlers_is_a_no_op_once_the_daemon_owns_signals", || {
            set_daemon_owns_signals();
            crate::daemon::shutdown::install();
            install_signal_handlers();
            // SAFETY: raise(3) to this process, whose handler only increments an atomic.
            unsafe { libc::raise(libc::SIGTERM) };
            assert_eq!(crate::daemon::shutdown::signals(), 1);
            assert!(!interrupted(), "the pass's handler replaced the daemon's");
            unsafe { libc::raise(libc::SIGTERM) };
            assert_eq!(crate::daemon::shutdown::signals(), 2, "a second signal must not kill the process");
            assert!(!interrupted());
        });
    }

    #[test]
    fn install_signal_handlers_still_installs_when_the_daemon_does_not_own_signals() {
        in_own_process("install_signal_handlers_still_installs_when_the_daemon_does_not_own_signals", || {
            crate::daemon::shutdown::install();
            install_signal_handlers();
            // SAFETY: raise(3) to this process, whose handler only stores to the atomic.
            unsafe { libc::raise(libc::SIGTERM) };
            assert!(interrupted());
            assert_eq!(crate::daemon::shutdown::signals(), 0);
            INTERRUPTED.store(false, Ordering::SeqCst);
        });
    }

    /// Records each line with when it arrived, and counts the ticks.
    #[derive(Default)]
    struct Recorder {
        lines: Vec<(Instant, String)>,
        ticks: usize,
    }

    impl Watch for Recorder {
        fn line(&mut self, line: &str) {
            self.lines.push((Instant::now(), line.to_string()));
        }
        fn tick(&mut self) {
            self.ticks += 1;
        }
    }

    impl Recorder {
        fn texts(&self) -> Vec<&str> {
            self.lines.iter().map(|(_, line)| line.as_str()).collect()
        }
    }

    fn watched(runner: &dyn CommandRunner, script: &str, timeout: Duration) -> (Result<ExecOutput, SandboxError>, Recorder) {
        let mut seen = Recorder::default();
        let result = runner.run_watched("sh", &strings(&["-c", script]), timeout, &mut seen);
        (result, seen)
    }

    /// `a`, two seconds, `b`: a watcher that waits for the program to end gets both at once.
    fn assert_streams(runner: &dyn CommandRunner) {
        let (result, seen) = watched(runner, "echo a; sleep 2; echo b", Duration::from_secs(20));
        assert_eq!(result.unwrap().status, 0);
        assert_eq!(seen.texts(), ["a", "b"]);
        let apart = seen.lines[1].0 - seen.lines[0].0;
        assert!(apart >= Duration::from_secs(1), "only {apart:?} apart");
    }

    #[test]
    fn lines_arrive_while_the_program_runs() {
        assert_streams(&Process);
    }

    #[test]
    fn a_dyn_runner_streams_too() {
        let dynamic: &dyn CommandRunner = &Process;
        // Through `impl CommandRunner for &dyn CommandRunner`, as `Docker<&dyn CommandRunner>` calls it.
        assert_streams(&dynamic);
    }

    #[test]
    fn a_line_split_across_writes_arrives_once_and_whole() {
        // The first write ends inside the two bytes of `é`.
        let (result, seen) = watched(&Process, r"printf 'h\303'; sleep 1; printf '\251llo\nlast'", Duration::from_secs(20));
        assert_eq!(result.unwrap().stdout, "héllo\nlast");
        assert_eq!(seen.texts(), ["héllo", "last"]);
    }

    #[test]
    fn the_full_output_is_still_returned() {
        let (result, seen) = watched(&Process, "echo a; echo err >&2; echo b; exit 3", Duration::from_secs(20));
        assert_eq!(result.unwrap(), ExecOutput { status: 3, stdout: "a\nb\n".into(), stderr: "err\n".into() });
        assert_eq!(seen.texts(), ["a", "b"]);
    }

    #[test]
    fn the_lines_are_those_of_the_returned_output() {
        // Far more than a pipe holds, over several polls, with an empty line, a CRLF and bytes that are not UTF-8.
        let script = r"printf '\nx\r\nbad\377\342\n'; i=0; while [ $i -lt 3 ]; do head -c 200000 /dev/zero | tr '\0' y; echo; seq 1 5000; sleep 0.1; i=$((i+1)); done; printf tail";
        let (result, seen) = watched(&Process, script, Duration::from_secs(20));
        let stdout = result.unwrap().stdout;
        assert_eq!(seen.texts(), stdout.lines().collect::<Vec<_>>());
        assert_eq!(seen.texts()[..3], ["", "x", "bad\u{fffd}\u{fffd}"]);
        assert_eq!(seen.texts().len(), 3 + 3 * 5001 + 1);
    }

    #[test]
    fn a_child_that_keeps_the_pipe_open_does_not_repeat_or_lose_lines() {
        let (result, seen) = watched(&Process, r"sleep 30 & printf 'a\nb'", Duration::from_secs(20));
        assert_eq!(result.unwrap().stdout, "a\nb");
        assert_eq!(seen.texts(), ["a", "b"]);
    }

    #[test]
    fn a_timeout_still_delivers_what_arrived() {
        let (result, seen) = watched(&Process, "echo a; sleep 30", Duration::from_secs(1));
        assert_eq!(result, Err(SandboxError::TimedOut));
        assert_eq!(seen.texts(), ["a"]);
    }

    #[test]
    fn a_killed_program_delivers_no_half_line() {
        let (result, seen) = watched(&Process, r"printf 'a\nhalf'; sleep 30", Duration::from_secs(1));
        assert_eq!(result, Err(SandboxError::TimedOut));
        assert_eq!(seen.texts(), ["a"]);
    }

    #[test]
    fn a_quiet_program_still_ticks() {
        let (result, seen) = watched(&Process, "sleep 1", Duration::from_secs(20));
        assert_eq!(result.unwrap().status, 0);
        assert!(seen.ticks > 10, "{} ticks", seen.ticks);
        assert_eq!(seen.texts(), Vec::<&str>::new());
    }

    #[test]
    fn an_interrupt_stops_a_watched_program() {
        in_own_process("an_interrupt_stops_a_watched_program", || {
            let raiser = thread::spawn(|| {
                thread::sleep(Duration::from_millis(500));
                request_interrupt();
            });
            let (result, seen) = watched(&Process, "echo a; sleep 30", Duration::from_secs(20));
            raiser.join().unwrap();
            assert_eq!(result, Err(SandboxError::Interrupted));
            assert_eq!(seen.texts(), ["a"]);
        });
    }

    /// Panics at the first call of the kind asked for, and counts the calls it gets.
    struct Panics {
        on_tick: bool,
        lines: usize,
        ticks: usize,
    }

    impl Watch for Panics {
        fn line(&mut self, _line: &str) {
            self.lines += 1;
            assert!(self.on_tick, "a watcher's own bug, in line");
        }
        fn tick(&mut self) {
            self.ticks += 1;
            assert!(!self.on_tick, "a watcher's own bug, in tick");
        }
    }

    #[test]
    fn a_panicking_watcher_changes_nothing_and_is_not_called_again() {
        for on_tick in [false, true] {
            let mut seen = Panics { on_tick, lines: 0, ticks: 0 };
            let script = strings(&["-c", "echo a; sleep 1; echo b; exit 3"]);
            let result = Process.run_watched("sh", &script, Duration::from_secs(20), &mut seen);
            assert_eq!(result, Ok(ExecOutput { status: 3, stdout: "a\nb\n".into(), stderr: String::new() }), "on_tick {on_tick}");
            if on_tick {
                // The first tick may come before or after `a` is read.
                assert!(seen.ticks == 1 && seen.lines <= 1, "{} ticks, {} lines", seen.ticks, seen.lines);
            } else {
                assert_eq!(seen.lines, 1);
            }
        }
    }

    #[test]
    fn a_panicking_watcher_does_not_hide_a_timeout() {
        let mut seen = Panics { on_tick: false, lines: 0, ticks: 0 };
        let result = Process.run_watched("sh", &strings(&["-c", "echo a; sleep 30"]), Duration::from_secs(1), &mut seen);
        assert_eq!(result, Err(SandboxError::TimedOut));
        assert_eq!(seen.lines, 1);
    }

    #[test]
    fn a_runner_that_cannot_stream_guards_its_watcher_too() {
        struct Ended;
        impl CommandRunner for Ended {
            fn run(&self, _program: &str, _args: &[String], _stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
                Ok(ExecOutput { status: 0, stdout: "a\nb\n".into(), stderr: String::new() })
            }
        }
        let mut seen = Panics { on_tick: false, lines: 0, ticks: 0 };
        let result = Ended.run_watched("x", &[], Duration::from_secs(1), &mut seen);
        assert_eq!(result.unwrap().stdout, "a\nb\n");
        assert_eq!(seen.lines, 1);
    }

    #[test]
    fn a_missing_program_is_failed() {
        assert!(matches!(Process.run("kiln-no-such-program", &[], None, Duration::from_secs(1)), Err(SandboxError::Failed(_))));
    }
}
