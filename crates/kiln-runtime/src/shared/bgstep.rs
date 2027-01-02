//! Background steps: a gate or a build that runs as a detached host process, so it outlives the pass that started it.
//! A step is a row of the store's `steps` table (the lease: pid, expiry, whether it is heavy, where its exit status
//! goes) and three files (standard output, standard error, exit status). A later pass finds the step finished (the
//! exit file is there), running (the pid lives inside the lease) or dead (the lease ran out, or the process is gone
//! without an exit file), and the dead one is started again from its inputs.
//!
//! Atomicity: `start` and `restart` read the store and then write it, and the store gives them no transaction over
//! the two (`Store::begin_step` replaces a row, and the count of heavy steps is read separately). They are safe
//! under the pass lock `implement-<unit>.lock` (which excludes other processes and the same product) together with
//! the process-wide `STEP_WINDOW` mutex (which excludes other products' threads); nothing else may call them.

use rustix::io::Errno;
use rustix::process::{Pid, Signal, getpgid, getpgrp, getpid, getsid, kill_process_group, setsid, test_kill_process, test_kill_process_group};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::shared::shell::{Cmd, apply_env};
use crate::store::{Step, Store};

/// Taken by `start` and `restart` for their whole check-then-record sequence, so that two products' implement
/// workers (threads of one daemon) cannot both pass the heavy-step limit.
static STEP_WINDOW: Mutex<()> = Mutex::new(());

/// The guard of `STEP_WINDOW`; a poisoned mutex (a thread panicked while holding it) is recovered, not a panic.
fn step_window() -> MutexGuard<'static, ()> {
    STEP_WINDOW.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where a step's output goes. All three are made by the step's own start, never overwritten: the two logs are
/// created exclusively, and an exit file that is already there is a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFiles {
    pub out: PathBuf,
    pub err: PathBuf,
    /// The wrapper writes the command's exit status here (a number and a newline) once it ends.
    pub exit: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepState {
    /// There is no lease for the step.
    Absent,
    /// The lease is live, the process lives and has not written its exit status.
    Running,
    /// The exit file holds the command's status. Judged first: a step that finished in time is finished even if
    /// its lease has run out since (and even if the lease is the only thing left).
    Finished { exit: i32 },
    /// The lease ran out, or the process is gone and wrote no exit status (it was killed). Restartable.
    Dead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepError {
    /// Heavy steps are at their limit; nothing was made or started. Try again on the next pass.
    Busy,
    /// A lease for the issue's step is already there: collect it (`finish_step`) or, when `Dead`, `restart` it.
    Exists,
    /// `restart` found no lease, or one that is not dead.
    NotDead,
    /// An issue, step or head that could not be a name of one.
    Invalid(String),
    /// A log or exit file is already there, or cannot be made.
    Files(String),
    /// The process could not be started.
    Spawn(String),
    Store(String),
    /// `restart` could not show that the old step's process is Kiln's own (it then stopped nothing), or could not end
    /// it, so it started nothing (a second gate in the same worktree would be worse): a person has to look. Says why.
    Unverified(String),
}

/// Starts the wrapper detached. A trait because only `RealSpawner` starts anything: `Shell::run` waits for the
/// command to end and kills it at its timeout, which is the opposite of a step.
pub trait Spawner {
    /// Starts `wrapper` with standard output and error on the files, in a session of its own, and returns its pid.
    fn spawn(&self, wrapper: &Cmd, out: File, err: File) -> Result<u32, String>;
}

pub struct RealSpawner;

impl Spawner for RealSpawner {
    fn spawn(&self, wrapper: &Cmd, out: File, err: File) -> Result<u32, String> {
        let mut command = Command::new(&wrapper.program);
        command.args(&wrapper.args).stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err));
        if let Some(cwd) = &wrapper.cwd {
            command.current_dir(cwd);
        }
        apply_env(&mut command, wrapper);
        // SAFETY: setsid(2) is async-signal-safe and touches no memory; it makes the child the leader of a new
        // session and process group, so the terminal's signals and Kiln's own end never reach it, and the whole
        // step can be stopped through its group.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|e| format!("{} cannot be run: {e}", wrapper.program))?;
        let pid = child.id();
        // The step outlives this one; while Kiln runs, something has to collect the wrapper's status, or it stays a
        // zombie whose pid still answers `kill(pid, 0)`.
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }
}

/// The wrapper's shell text. It holds no value of the command: the exit file and the command arrive as positional
/// parameters (`$1`, then `$@`), which the shell never parses. The status is written through a temporary file and
/// renamed, so a reader sees the whole number or nothing.
const WRAPPER: &str = r#"exit_file=$1; shift; "$@"; code=$?; printf '%s\n' "$code" > "$exit_file.tmp" && mv -f "$exit_file.tmp" "$exit_file""#;

/// The command wrapped as `sh -c WRAPPER kiln-step <exit file> <program> <args…>`, with its directory and
/// environment as they were.
pub(crate) fn wrapper(cmd: &Cmd, exit: &Path) -> Cmd {
    let mut wrapped = cmd.clone();
    wrapped.program = "sh".to_string();
    wrapped.args = vec!["-c".to_string(), WRAPPER.to_string(), "kiln-step".to_string(), exit.to_string_lossy().into_owned(), cmd.program.clone()];
    wrapped.args.extend(cmd.args.iter().cloned());
    wrapped
}

pub(crate) fn valid_issue(issue: &str) -> bool {
    issue.split_once('-').is_some_and(|(key, n)| {
        key.starts_with(|c: char| c.is_ascii_uppercase())
            && key.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

fn valid_step(step: &str) -> bool {
    !step.is_empty() && step.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_head(head: &str) -> bool {
    !head.is_empty() && head.bytes().all(|b| b.is_ascii_hexdigit())
}

fn store_error(e: impl std::fmt::Display) -> StepError {
    StepError::Store(e.to_string())
}

/// Creates a log file that must not exist yet (mode 0600).
pub(crate) fn create_new(path: &Path) -> Result<File, StepError> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(|e| StepError::Files(format!("{} cannot be made: {e}", path.display())))
}

/// Starts `cmd` as the issue's `step` and records its lease: expiring `cmd.timeout` after `now`, heavy or not, with
/// the exit file's path as its `verdict_path`. Nothing is started, made or recorded when the issue's step already
/// has a lease (`Exists`, live or not: the caller collects or restarts it on purpose, a start never replaces one),
/// or when `heavy` and `heavy_limit` heavy steps hold a live lease (`Busy`).
///
/// The lease is written BEFORE the process starts (with pid 0, which poll reads as no process) and again with the
/// real pid after. A pass killed between the spawn and the second write leaves a lease with pid 0 that expires and is
/// found dead, and the process it started runs on unrecorded (its group is then beyond `restart`'s reach); a failed
/// second write stops the new group and takes the files back. The check-then-write is not atomic across processes; see the module note: the pass lock and `STEP_WINDOW`.
#[allow(clippy::too_many_arguments)]
pub fn start(
    spawner: &dyn Spawner,
    store: &Store,
    issue: &str,
    step: &str,
    head: &str,
    cmd: &Cmd,
    files: &StepFiles,
    heavy: bool,
    heavy_limit: u32,
    now: i64,
) -> Result<(), StepError> {
    let _window = step_window();
    start_locked(spawner, store, issue, step, head, cmd, files, heavy, heavy_limit, now)
}

/// `start` with `STEP_WINDOW` already held by the caller.
#[allow(clippy::too_many_arguments)]
fn start_locked(
    spawner: &dyn Spawner,
    store: &Store,
    issue: &str,
    step: &str,
    head: &str,
    cmd: &Cmd,
    files: &StepFiles,
    heavy: bool,
    heavy_limit: u32,
    now: i64,
) -> Result<(), StepError> {
    if !valid_issue(issue) || !valid_step(step) || !valid_head(head) || cmd.program.is_empty() {
        return Err(StepError::Invalid(format!("{issue} {step} {head} {}", cmd.program)));
    }
    if store.step(issue, step).map_err(store_error)?.is_some() {
        return Err(StepError::Exists);
    }
    if heavy && store.running_heavy(now).map_err(store_error)? >= heavy_limit {
        return Err(StepError::Busy);
    }
    for path in [&files.out, &files.err, &files.exit] {
        // Absolute, so a name can neither be read as an option by a program nor depend on a working directory.
        if !path.is_absolute() {
            return Err(StepError::Files(format!("{} is not an absolute path", path.display())));
        }
    }
    if files.exit.symlink_metadata().is_ok() {
        return Err(StepError::Files(format!("{} is already there", files.exit.display())));
    }
    let exit_path = files.exit.to_str().ok_or_else(|| StepError::Invalid("the exit file's path is not text".to_string()))?;
    let out = create_new(&files.out)?;
    let err = match create_new(&files.err) {
        Ok(file) => file,
        Err(e) => {
            let _ = std::fs::remove_file(&files.out);
            return Err(e);
        }
    };
    let lease = Step {
        issue: issue.to_string(),
        step: step.to_string(),
        head: head.to_string(),
        pid: 0,
        started_at: now,
        expires_at: now.saturating_add(i64::try_from(cmd.timeout.as_secs()).unwrap_or(i64::MAX)),
        heavy,
        verdict_path: Some(exit_path.to_string()),
    };
    let undo = |store: &Store| {
        let _ = store.finish_step(issue, step);
        let _ = std::fs::remove_file(&files.out);
        let _ = std::fs::remove_file(&files.err);
    };
    store.begin_step(&lease).map_err(store_error)?;
    match spawner.spawn(&wrapper(cmd, &files.exit), out, err) {
        Ok(pid) => store.begin_step(&Step { pid, ..lease }).map_err(|e| {
            // The group is the one just made by `setsid`: ours by construction.
            let _ = kill_group(pid);
            undo(store);
            store_error(e)
        }),
        Err(why) => {
            undo(store);
            Err(StepError::Spawn(why))
        }
    }
}

/// Starts the step again after it was found `Dead`: stops whatever the dead lease left running, releases the lease
/// and starts afresh (with `files` that are new: the old ones are the dead run's record and are never reused).
/// `NotDead` when there is no lease or it is not dead. Same lock rule as `start`.
#[allow(clippy::too_many_arguments)]
pub fn restart(
    spawner: &dyn Spawner,
    store: &Store,
    issue: &str,
    step: &str,
    head: &str,
    cmd: &Cmd,
    files: &StepFiles,
    heavy: bool,
    heavy_limit: u32,
    now: i64,
) -> Result<(), StepError> {
    let _window = step_window();
    if poll(store, issue, step, now)? != StepState::Dead {
        return Err(StepError::NotDead);
    }
    if let Some(old) = store.step(issue, step).map_err(store_error)? {
        stop(&old, cmd.cwd.as_deref()).map_err(StepError::Unverified)?;
    }
    store.finish_step(issue, step).map_err(store_error)?;
    start_locked(spawner, store, issue, step, head, cmd, files, heavy, heavy_limit, now)
}

/// Where the issue's step stands at `now`. Never changes anything: a `Finished` or `Dead` lease stays until the
/// caller releases (`Store::finish_step`) or restarts it.
pub fn poll(store: &Store, issue: &str, step: &str, now: i64) -> Result<StepState, StepError> {
    let Some(lease) = store.step(issue, step).map_err(store_error)? else {
        return Ok(StepState::Absent);
    };
    let exit = lease.verdict_path.as_deref().and_then(|path| std::fs::read_to_string(path).ok()).and_then(|text| text.trim().parse::<i32>().ok());
    Ok(match exit {
        Some(exit) => StepState::Finished { exit },
        // A pid is only trusted inside its lease: after the expiry it may belong to some other process.
        None if lease.expires_at <= now || !alive(lease.pid) => StepState::Dead,
        None => StepState::Running,
    })
}

/// Whether a process with this pid exists (a process of another user counts: `EPERM`). Pid 0 is "not started yet"
/// and never signalled, since `kill(0, …)` would reach Kiln's own group.
fn alive(pid: u32) -> bool {
    let Some(process) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    matches!(test_kill_process(process), Ok(()) | Err(Errno::PERM))
}

/// How long a killed group may take to be gone.
const GONE_WITHIN: Duration = Duration::from_secs(5);

/// Kills the process group and returns once nothing of it is left, or says that something still is.
///
/// One signal is not enough: on macOS a child that a member is forking just then misses it and lives on in the group.
/// The group exists as long as such a child does, so the signal is sent again until there is no group. A leader that is
/// this process's own child must have been waited for: as a zombie it keeps the group in existence.
pub(crate) fn kill_group(pid: u32) -> Result<(), String> {
    let Some(group) = i32::try_from(pid).ok().filter(|pid| *pid > 1).and_then(Pid::from_raw) else {
        return Ok(());
    };
    let deadline = Instant::now() + GONE_WITHIN;
    loop {
        // The caller has shown the group is its own.
        if kill_process_group(group, Signal::KILL) == Err(Errno::SRCH) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("process group {pid} was killed but is still there"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// What the wrapper's command line carries: its `$0`.
const MARKER: &str = "kiln-step";

fn ps(args: &[&str]) -> Option<String> {
    let out = Command::new("ps").args(args).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// How often a command line that cannot be read is asked for, and how long apart.
const COMMAND_ASKS: u32 = 50;
const COMMAND_ASK_EVERY: Duration = Duration::from_millis(20);

/// The command line `ask` (a `ps`) gives, asked again while it gives none. For a process that is just then in `exec`
/// `ps` cannot read the arguments and prints the bare name as `(sh)` (`[sh]` on Linux): that says nothing about whose
/// process it is. Empty when it stays unreadable.
fn command_line(mut ask: impl FnMut() -> Option<String>) -> String {
    let unread = |line: &str| line.is_empty() || (line.starts_with('(') && line.ends_with(')')) || (line.starts_with('[') && line.ends_with(']'));
    for _ in 0..COMMAND_ASKS {
        if let Some(line) = ask()
            && !unread(line.trim())
        {
            return line;
        }
        thread::sleep(COMMAND_ASK_EVERY);
    }
    String::new()
}

/// Stops what a dead lease left running and returns once it is gone, or says why it cannot be shown to be Kiln's own
/// (nothing is then killed) or that it outlived the kill. Never touches pid 0 or 1, Kiln itself, or Kiln's own process group.
///
/// - Nothing of the lease's group exists (`kill(-pid, 0)`: a group id cannot be reused while a member lives): done.
/// - The wrapper (pid) still lives: its command line (`ps -o command=`) must carry the wrapper marker `kiln-step`
///   AND this lease's own exit-file path (so a pid reused by an ordinary session leader, a login shell, or another
///   Kiln's step is not it), and it must lead its own session.
/// - The wrapper is gone but members remain (the gate's children): at least one member's working directory
///   (`lsof -d cwd -g <pgid>`) must lie inside `worktree`, the directory every gate runs in. Their own command lines
///   say nothing (`sleep`, `git`), and a group id with members cannot have been recycled by something else, so a
///   member under the worktree is the gate's.
///
/// Why these and not the start time: a command line carrying the lease's exit path cannot belong to anything
/// that was not started with it; the working directory is the one thing every member of a gate shares.
pub(crate) fn stop(lease: &Step, worktree: Option<&Path>) -> Result<(), String> {
    let pid = libc::pid_t::try_from(lease.pid).map_err(|_| "the lease's pid is out of range".to_string())?;
    let Some(process) = Pid::from_raw(pid) else {
        return Ok(()); // pid 0: the process never started
    };
    let my_group = getpgrp();
    if pid <= 1 || process == getpid() || process == my_group {
        return Err(format!("the lease's pid {pid} is Kiln's own or the system's"));
    }
    let group_exists = matches!(test_kill_process_group(process), Ok(()) | Err(Errno::PERM));
    if !group_exists {
        return Ok(());
    }
    if getpgid(Some(process)) == Ok(my_group) {
        return Err(format!("process {pid} is in Kiln's own process group"));
    }
    let ours = if alive(lease.pid) {
        let command = command_line(|| ps(&["-ww", "-o", "command=", "-p", &pid.to_string()]));
        let leader = getsid(Some(process)) == Ok(process);
        let exit = lease.verdict_path.as_deref().unwrap_or_default();
        leader && !exit.is_empty() && command.contains(MARKER) && command.contains(exit)
    } else {
        let inside = worktree.and_then(|dir| std::fs::canonicalize(dir).ok());
        let cwds = group_cwds(pid);
        match (inside, cwds) {
            (Some(dir), Some(cwds)) => cwds.iter().any(|cwd| std::fs::canonicalize(cwd).is_ok_and(|c| c.starts_with(&dir))),
            _ => false,
        }
    };
    if !ours {
        return Err(format!("process group {pid} cannot be shown to be the step's own, so it was left alone"));
    }
    kill_group(lease.pid)
}

/// The working directories of the members of process group `pgid`, or `None` when `lsof` cannot say.
fn group_cwds(pgid: libc::pid_t) -> Option<Vec<String>> {
    let out = Command::new("lsof").args(["-a", "-d", "cwd", "-Fn", "-g", &pgid.to_string()]).stdin(Stdio::null()).output().ok()?;
    // lsof exits 1 when it lists nothing; a listing is what is wanted.
    let text = String::from_utf8_lossy(&out.stdout);
    let cwds: Vec<String> = text.lines().filter_map(|l| l.strip_prefix('n')).map(str::to_string).collect();
    (!cwds.is_empty()).then_some(cwds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::{RealShell, Shell};
    use std::cell::{Cell, RefCell};
    use std::path::Path;
    use std::process::Command;

    const LONG: Duration = Duration::from_secs(600);

    /// Starts nothing: records each wrapper command and hands out pids that belong to no process.
    #[derive(Default)]
    struct Fake {
        spawned: RefCell<Vec<Cmd>>,
        seen_row: RefCell<Vec<bool>>,
        next: Cell<u32>,
        fail: Cell<bool>,
        store: Option<std::path::PathBuf>,
    }

    impl Spawner for Fake {
        fn spawn(&self, cmd: &Cmd, _out: File, _err: File) -> Result<u32, String> {
            self.spawned.borrow_mut().push(cmd.clone());
            if let Some(path) = &self.store {
                let store = Store::open(path).unwrap();
                self.seen_row.borrow_mut().push(store.step("CLM-1", "gate").unwrap().is_some());
            }
            if self.fail.get() {
                return Err("no such program".to_string());
            }
            self.next.set(self.next.get() + 1);
            Ok(2_000_000_000 + self.next.get())
        }
    }

    fn files(dir: &Path, name: &str) -> StepFiles {
        StepFiles { out: dir.join(format!("{name}.out")), err: dir.join(format!("{name}.err")), exit: dir.join(format!("{name}.exit")) }
    }

    fn store(dir: &Path) -> Store {
        Store::open(&dir.join("t.db")).unwrap()
    }

    fn cmd(timeout: Duration) -> Cmd {
        Cmd::new("true", &[], timeout)
    }

    #[allow(clippy::too_many_arguments)]
    fn begin(sp: &dyn Spawner, store: &Store, dir: &Path, issue: &str, name: &str, heavy: bool, limit: u32, now: i64) -> Result<(), StepError> {
        start(sp, store, issue, "gate", "abc123", &cmd(Duration::from_secs(60)), &files(dir, name), heavy, limit, now)
    }

    /// A spawner several threads share: starts nothing, hands out pids that belong to no process.
    struct SharedFake(std::sync::atomic::AtomicU32);

    impl Spawner for SharedFake {
        fn spawn(&self, _cmd: &Cmd, _out: File, _err: File) -> Result<u32, String> {
            Ok(2_000_000_000 + self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
        }
    }

    #[test]
    fn concurrent_starts_never_exceed_the_heavy_limit() {
        // A regression guard: without `STEP_WINDOW` the interleaving that over-admits is possible but not forced.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        drop(Store::open(&db).unwrap());
        let fake = SharedFake(std::sync::atomic::AtomicU32::new(1));
        let barrier = std::sync::Barrier::new(8);
        let results: Vec<Result<(), StepError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (1..=8)
                .map(|n| {
                    let (db, fake, barrier, dir) = (&db, &fake, &barrier, dir.path());
                    scope.spawn(move || {
                        let store = Store::open(db).unwrap();
                        barrier.wait();
                        begin(fake, &store, dir, &format!("CLM-{n}"), &format!("s{n}"), true, 3, 100)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 3, "{results:?}");
        assert_eq!(results.iter().filter(|r| **r == Err(StepError::Busy)).count(), 5, "{results:?}");
    }

    #[test]
    fn a_sixth_heavy_step_is_refused_while_five_run() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        for n in 1..=5 {
            begin(&fake, &store, dir.path(), &format!("CLM-{n}"), &format!("s{n}"), true, 5, 100).unwrap();
        }
        let got = begin(&fake, &store, dir.path(), "CLM-6", "s6", true, 5, 100);
        assert_eq!(got, Err(StepError::Busy));
        // Nothing was spawned, recorded or created for the sixth.
        assert_eq!(fake.spawned.borrow().len(), 5);
        assert!(store.step("CLM-6", "gate").unwrap().is_none());
        assert!(!dir.path().join("s6.out").exists() && !dir.path().join("s6.err").exists());
        // A light step is not counted, and a heavy one fits once a lease ends.
        begin(&fake, &store, dir.path(), "CLM-6", "s6", false, 5, 100).unwrap();
        assert!(store.finish_step("CLM-6", "gate").unwrap());
        assert!(store.finish_step("CLM-1", "gate").unwrap());
        begin(&fake, &store, dir.path(), "CLM-7", "s7", true, 5, 100).unwrap();
        // A lease past its expiry no longer counts.
        assert_eq!(begin(&fake, &store, dir.path(), "CLM-8", "s8", true, 5, 100), Err(StepError::Busy));
        begin(&fake, &store, dir.path(), "CLM-8", "s8", true, 5, 160).unwrap();
    }

    #[test]
    fn a_live_lease_for_the_same_issue_and_step_is_refused_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        begin(&fake, &store, dir.path(), "CLM-1", "a", true, 5, 100).unwrap();
        let lease = store.step("CLM-1", "gate").unwrap().unwrap();
        assert_eq!(begin(&fake, &store, dir.path(), "CLM-1", "b", true, 5, 110), Err(StepError::Exists));
        assert_eq!(store.step("CLM-1", "gate").unwrap().unwrap(), lease, "the live lease is untouched");
        assert_eq!(fake.spawned.borrow().len(), 1);
        assert!(!dir.path().join("b.out").exists());
        // Another step of the same issue, and the same step of another issue, are free.
        start(&fake, &store, "CLM-1", "capture", "abc123", &cmd(LONG), &files(dir.path(), "c"), false, 5, 110).unwrap();
        begin(&fake, &store, dir.path(), "CLM-2", "d", true, 5, 110).unwrap();
    }

    #[test]
    fn the_lease_is_recorded_before_the_process_starts_and_dropped_when_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let fake = Fake { store: Some(dir.path().join("t.db")), ..Default::default() };
        begin(&fake, &store, dir.path(), "CLM-1", "a", true, 5, 100).unwrap();
        assert_eq!(*fake.seen_row.borrow(), [true], "a kill between spawn and record cannot leave an unleased process");
        let lease = store.step("CLM-1", "gate").unwrap().unwrap();
        assert_eq!((lease.pid, lease.expires_at, lease.heavy, lease.head.as_str()), (2_000_000_001, 160, true, "abc123"));
        assert_eq!(lease.verdict_path, Some(dir.path().join("a.exit").to_string_lossy().into_owned()));
        // A program that cannot start leaves no lease and no empty logs.
        let fake = Fake { fail: Cell::new(true), ..Default::default() };
        let got = begin(&fake, &store, dir.path(), "CLM-2", "b", true, 5, 100);
        assert!(matches!(got, Err(StepError::Spawn(_))), "{got:?}");
        assert!(store.step("CLM-2", "gate").unwrap().is_none());
        assert!(!dir.path().join("b.out").exists() && !dir.path().join("b.err").exists());
    }

    #[test]
    fn log_files_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        std::fs::write(dir.path().join("a.err"), "keep").unwrap();
        let got = begin(&fake, &store, dir.path(), "CLM-1", "a", true, 5, 100);
        assert!(matches!(got, Err(StepError::Files(_))), "{got:?}");
        assert_eq!(std::fs::read_to_string(dir.path().join("a.err")).unwrap(), "keep");
        // The out file made a moment earlier is taken back, so the name is free once the err is gone; no lease was left.
        assert!(!dir.path().join("a.out").exists());
        assert!(store.step("CLM-1", "gate").unwrap().is_none());
        std::fs::write(dir.path().join("b.out"), "keep").unwrap();
        assert!(matches!(begin(&fake, &store, dir.path(), "CLM-1", "b", true, 5, 100), Err(StepError::Files(_))));
        assert_eq!(std::fs::read_to_string(dir.path().join("b.out")).unwrap(), "keep");
        // A stale exit file would read as a verdict of a run that never happened.
        std::fs::write(dir.path().join("c.exit"), "0\n").unwrap();
        assert!(matches!(begin(&fake, &store, dir.path(), "CLM-1", "c", true, 5, 100), Err(StepError::Files(_))));
        assert!(fake.spawned.borrow().is_empty());
    }

    #[test]
    fn names_that_are_not_an_issue_a_step_or_a_head_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        let run = |issue: &str, step: &str, head: &str| start(&fake, &store, issue, step, head, &cmd(LONG), &files(dir.path(), "x"), false, 5, 100);
        for (issue, step, head) in [
            ("clm-1", "gate", "abc"),
            ("CLM-", "gate", "abc"),
            ("CLM-1/../x", "gate", "abc"),
            ("CLM-1", "", "abc"),
            ("CLM-1", "a/b", "abc"),
            ("CLM-1", "gate", ""),
            ("CLM-1", "gate", "xyz"),
            ("CLM-1", "gate", "../abc"),
        ] {
            assert!(matches!(run(issue, step, head), Err(StepError::Invalid(_))), "{issue} {step} {head}");
        }
        assert!(fake.spawned.borrow().is_empty());
    }

    #[test]
    fn an_expired_lease_is_dead_and_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        begin(&fake, &store, dir.path(), "CLM-1", "a", true, 5, 100).unwrap();
        assert_eq!(poll(&store, "CLM-1", "gate", 160).unwrap(), StepState::Dead);
        // A plain start still refuses: the old lease has to be restarted on purpose.
        assert_eq!(begin(&fake, &store, dir.path(), "CLM-1", "b", true, 5, 160), Err(StepError::Exists));
        restart(&fake, &store, "CLM-1", "gate", "def456", &cmd(Duration::from_secs(60)), &files(dir.path(), "b"), true, 5, 160).unwrap();
        let lease = store.step("CLM-1", "gate").unwrap().unwrap();
        assert_eq!((lease.head.as_str(), lease.started_at, lease.expires_at, lease.pid), ("def456", 160, 220, 2_000_000_002));
        assert_eq!(store.running_heavy(160).unwrap(), 1);
        assert_eq!(fake.spawned.borrow().len(), 2);
        // Nothing to restart when there is no lease.
        assert_eq!(restart(&fake, &store, "CLM-9", "gate", "abc123", &cmd(LONG), &files(dir.path(), "z"), true, 5, 160), Err(StepError::NotDead));
        assert_eq!(poll(&store, "CLM-9", "gate", 160).unwrap(), StepState::Absent);
    }

    #[test]
    fn the_command_reaches_the_program_as_arguments_whatever_they_hold() {
        let dir = tempfile::tempdir().unwrap();
        let pwned = dir.path().join("pwned");
        let hostile = [
            "plain".to_string(),
            "with space".to_string(),
            "it's \"quoted\"".to_string(),
            format!("$(touch {})", pwned.display()),
            format!("`touch {}`", pwned.display()),
            format!("; touch {} #", pwned.display()),
            "line one\nline two".to_string(),
            "$HOME ${PATH} *".to_string(),
            "-n".to_string(),
            String::new(),
        ];
        let mut inner = Cmd::new("sh", &["-c", "for a in \"$@\"; do printf '[%s]' \"$a\"; done", "x"], Duration::from_secs(30));
        inner.args.extend(hostile.iter().cloned());
        let exit_file = dir.path().join("w.exit");
        let wrapper = wrapper(&inner, &exit_file);
        let out = RealShell { interrupted: || false }.run(&wrapper);
        let want: String = hostile.iter().map(|a| format!("[{a}]")).collect();
        assert_eq!((out.status, out.stdout), (Some(0), want));
        assert!(!pwned.exists(), "nothing in an argument was run");
        assert_eq!(std::fs::read_to_string(&exit_file).unwrap(), "0\n");
        // The exit file path is an argument too.
        let odd = dir.path().join("a b'c$(x).exit");
        RealShell { interrupted: || false }.run(&super::wrapper(&Cmd::new("sh", &["-c", "exit 4"], Duration::from_secs(30)), &odd));
        assert_eq!(std::fs::read_to_string(&odd).unwrap(), "4\n");
    }

    #[test]
    fn the_child_gets_the_commands_directory_and_exactly_its_environment() {
        let dir = tempfile::tempdir().unwrap();
        let mut inner = Cmd::new("sh", &["-c", "pwd; env | sort"], Duration::from_secs(30));
        inner.cwd = Some(dir.path().to_path_buf());
        inner.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap()), ("E2E_PORT".to_string(), "20007".to_string())]);
        let out = RealShell { interrupted: || false }.run(&wrapper(&inner, &dir.path().join("e.exit")));
        let seen: Vec<&str> = out.stdout.lines().collect();
        assert_eq!(std::fs::canonicalize(seen[0]).unwrap(), std::fs::canonicalize(dir.path()).unwrap());
        let names: Vec<&str> = seen[1..].iter().filter_map(|l| l.split('=').next()).collect();
        assert!(names.contains(&"E2E_PORT") && names.contains(&"PATH") && !names.contains(&"HOME"), "{names:?}");
    }

    /// Waits up to ten seconds for `poll` to say something other than `Running`.
    fn settle(path: &Path, issue: &str, now: i64) -> StepState {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = poll(&Store::open(path).unwrap(), issue, "gate", now).unwrap();
            if state != StepState::Running || Instant::now() > deadline {
                return state;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_killed_pass_leaves_a_step_the_next_pass_finds_finished_running_or_dead() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let go = dir.path().join("go");
        let script = format!("echo out; echo err >&2; while [ ! -e '{}' ]; do sleep 0.05; done; exit 7", go.display());
        let mut finishing = Cmd::new("sh", &["-c", &script], Duration::from_secs(600));
        finishing.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap())]);
        let mut hanging = Cmd::new("sh", &["-c", "sleep 600"], Duration::from_secs(600));
        hanging.env_only = finishing.env_only.clone();
        {
            // The "pass": starts two steps and goes away, taking every handle it had with it.
            let store = Store::open(&db).unwrap();
            let spawner = RealSpawner;
            start(&spawner, &store, "CLM-1", "gate", "abc123", &finishing, &files(dir.path(), "one"), true, 5, 1000).unwrap();
            start(&spawner, &store, "CLM-2", "gate", "abc123", &hanging, &files(dir.path(), "two"), true, 5, 1000).unwrap();
        }
        // The next pass opens the store afresh. Both run.
        let next = Store::open(&db).unwrap();
        assert_eq!(poll(&next, "CLM-1", "gate", 1001).unwrap(), StepState::Running);
        assert_eq!(poll(&next, "CLM-2", "gate", 1001).unwrap(), StepState::Running);
        // One ends: its exit status is read, and its logs hold what it wrote.
        std::fs::write(&go, "").unwrap();
        assert_eq!(settle(&db, "CLM-1", 1002), StepState::Finished { exit: 7 });
        assert_eq!(std::fs::read_to_string(dir.path().join("one.out")).unwrap(), "out\n");
        assert_eq!(std::fs::read_to_string(dir.path().join("one.err")).unwrap(), "err\n");
        // The other is killed from outside (its session): no exit file, pid gone, so it is dead; its lease says so too.
        let pid = next.step("CLM-2", "gate").unwrap().unwrap().pid;
        // SAFETY: kill(2) on the process group the step made for itself.
        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        assert_eq!(settle(&db, "CLM-2", 1003), StepState::Dead);
        // It is restartable at once, and the restart is the new running step.
        let mut again = Cmd::new("sh", &["-c", "exit 0"], Duration::from_secs(600));
        again.env_only = finishing.env_only.clone();
        restart(&RealSpawner, &next, "CLM-2", "gate", "abc123", &again, &files(dir.path(), "three"), true, 5, 1004).unwrap();
        assert_eq!(settle(&db, "CLM-2", 1005), StepState::Finished { exit: 0 });
    }

    #[test]
    fn a_restart_stops_what_the_dead_lease_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut hanging = Cmd::new("sh", &["-c", "sleep 600"], Duration::from_secs(5));
        hanging.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap())]);
        start(&RealSpawner, &store, "CLM-1", "gate", "abc123", &hanging, &files(dir.path(), "a"), false, 5, 100).unwrap();
        let pid = store.step("CLM-1", "gate").unwrap().unwrap().pid as libc::pid_t;
        assert_eq!(poll(&store, "CLM-1", "gate", 101).unwrap(), StepState::Running);
        // A step that runs inside its lease is not restarted.
        assert_eq!(restart(&RealSpawner, &store, "CLM-1", "gate", "abc123", &hanging, &files(dir.path(), "c"), false, 5, 101), Err(StepError::NotDead));
        // Past its lease it is dead as far as the loop goes, though the process still runs.
        assert_eq!(poll(&store, "CLM-1", "gate", 105).unwrap(), StepState::Dead);
        let mut quick = hanging.clone();
        quick.args = vec!["-c".to_string(), "exit 0".to_string()];
        restart(&RealSpawner, &store, "CLM-1", "gate", "abc123", &quick, &files(dir.path(), "b"), false, 5, 105).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        // SAFETY: signal 0 only asks whether the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the old process is gone");
    }

    #[test]
    fn an_exit_file_that_is_not_a_number_is_no_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        begin(&fake, &store, dir.path(), "CLM-1", "a", true, 5, 100).unwrap();
        // The fake pid belongs to nothing: with no exit file the step is dead, with a bad one still dead, with a good one finished.
        assert_eq!(poll(&store, "CLM-1", "gate", 101).unwrap(), StepState::Dead);
        std::fs::write(dir.path().join("a.exit"), "").unwrap();
        assert_eq!(poll(&store, "CLM-1", "gate", 101).unwrap(), StepState::Dead);
        std::fs::write(dir.path().join("a.exit"), "12x\n").unwrap();
        assert_eq!(poll(&store, "CLM-1", "gate", 101).unwrap(), StepState::Dead);
        std::fs::write(dir.path().join("a.exit"), "2\n").unwrap();
        assert_eq!(poll(&store, "CLM-1", "gate", 101).unwrap(), StepState::Finished { exit: 2 });
        // A finished step stays finished after its lease has run out: the verdict was reached in time.
        assert_eq!(poll(&store, "CLM-1", "gate", 9999).unwrap(), StepState::Finished { exit: 2 });
    }

    fn lease_of(pid: u32, exit: &Path) -> Step {
        Step {
            issue: "CLM-1".to_string(),
            step: "gate".to_string(),
            head: "abc123".to_string(),
            pid,
            started_at: 100,
            expires_at: 160,
            heavy: false,
            verdict_path: Some(exit.to_string_lossy().into_owned()),
        }
    }

    fn group_exists(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only asks whether the group exists.
        unsafe { libc::kill(-pid, 0) == 0 }
    }

    /// Waits up to ten seconds for the group's `sleep` to be running.
    fn wait_for_child(pgid: libc::pid_t) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && Command::new("pgrep").args(["-g", &pgid.to_string(), "sleep"]).output().map(|o| !o.status.success()).unwrap_or(true)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_gone(pid: libc::pid_t) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while group_exists(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !group_exists(pid)
    }

    #[test]
    fn a_session_leader_that_is_not_our_wrapper_is_not_killed_and_restart_says_why() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        let mut stranger = Command::new("sleep");
        stranger.arg("600");
        // SAFETY: setsid is async-signal-safe; this makes the stranger a session leader like a login shell.
        unsafe { stranger.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
        let mut stranger = stranger.spawn().unwrap();
        let pid = stranger.id();
        store.begin_step(&lease_of(pid, &dir.path().join("a.exit"))).unwrap();
        let got = restart(&fake, &store, "CLM-1", "gate", "abc123", &cmd(LONG), &files(dir.path(), "b"), false, 5, 200);
        assert!(matches!(got, Err(StepError::Unverified(_))), "{got:?}");
        assert!(fake.spawned.borrow().is_empty(), "no second gate was started");
        assert!(store.step("CLM-1", "gate").unwrap().is_some(), "the lease stays for a person to see");
        assert!(stranger.try_wait().unwrap().is_none(), "the stranger still runs");
        stranger.kill().unwrap();
        let _ = stranger.wait();
    }

    #[test]
    fn a_pid_is_alive_when_a_process_has_it_even_one_of_another_user() {
        assert!(super::alive(std::process::id()));
        assert!(super::alive(1), "init or launchd: a signal to it may not be permitted");
        for none in [0, i32::MAX as u32, u32::MAX] {
            assert!(!super::alive(none), "{none}");
        }
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        assert!(!super::alive(child.id()), "a child that has been waited for");
    }

    #[test]
    fn killing_a_group_that_does_not_exist_succeeds() {
        assert_eq!(super::kill_group(i32::MAX as u32), Ok(()));
        assert_eq!(super::kill_group(u32::MAX), Ok(()));
    }

    #[test]
    fn kilns_own_process_and_group_and_the_system_are_never_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        // SAFETY: getpid and getpgrp take no memory.
        let (me, group) = unsafe { (libc::getpid() as u32, libc::getpgrp() as u32) };
        for pid in [me, group, 1] {
            store.begin_step(&lease_of(pid, &dir.path().join("a.exit"))).unwrap();
            let got = restart(&fake, &store, "CLM-1", "gate", "abc123", &cmd(LONG), &files(dir.path(), "b"), false, 5, 200);
            assert!(matches!(got, Err(StepError::Unverified(_))), "{pid}: {got:?}");
        }
        assert!(fake.spawned.borrow().is_empty());
    }

    #[test]
    fn a_restart_reaches_what_a_dead_wrapper_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mut leaving = Cmd::new("sh", &["-c", "sleep 600 & wait"], Duration::from_secs(5));
        leaving.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap())]);
        leaving.cwd = Some(dir.path().to_path_buf());
        start(&RealSpawner, &store, "CLM-1", "gate", "abc123", &leaving, &files(dir.path(), "a"), false, 5, 100).unwrap();
        let pid = store.step("CLM-1", "gate").unwrap().unwrap().pid as libc::pid_t;
        // Let the shell start its child, then kill the wrapper alone: its children live on in the group.
        wait_for_child(pid);
        // SAFETY: kill(2) on the wrapper the test itself started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(settle(&dir.path().join("t.db"), "CLM-1", 101), StepState::Dead);
        assert!(group_exists(pid), "the leftover keeps the group alive");
        let mut quick = leaving.clone();
        quick.args = vec!["-c".to_string(), "exit 0".to_string()];
        restart(&RealSpawner, &store, "CLM-1", "gate", "abc123", &quick, &files(dir.path(), "b"), false, 5, 101).unwrap();
        assert!(wait_gone(pid), "the leftover was stopped");
        assert_eq!(settle(&dir.path().join("t.db"), "CLM-1", 102), StepState::Finished { exit: 0 });
    }

    #[test]
    fn a_command_line_that_cannot_be_read_yet_is_asked_for_again() {
        let ask = |answers: &[Option<&str>]| {
            let (mut answers, mut asked) = (answers.iter().map(|a| a.map(str::to_string)).collect::<Vec<_>>().into_iter(), 0);
            let line = command_line(|| {
                asked += 1;
                answers.next().flatten()
            });
            (line, asked)
        };
        let ours = "sh -c exit_file=$1 kiln-step /x/a.exit sleep 1\n";
        // What `ps` says of a process in the middle of `exec`, then of the same process after it.
        assert_eq!(ask(&[Some("(sh)\n"), Some("[sh]\n"), Some(""), None, Some(ours)]), (ours.to_string(), 5));
        // A line that can be read is the answer, whoever's it is.
        assert_eq!(ask(&[Some("-zsh\n"), Some(ours)]), ("-zsh\n".to_string(), 1));
        assert_eq!(ask(&[]), (String::new(), COMMAND_ASKS));
    }

    #[test]
    fn a_stop_reaches_the_children_a_step_is_starting() {
        let dir = tempfile::tempdir().unwrap();
        // Still starting children when the stop comes, so some are being forked as the signal is sent.
        let mut forking = Cmd::new("sh", &["-c", "i=0; while [ $i -lt 200 ]; do sleep 60 & i=$((i+1)); done; wait"], LONG);
        forking.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap())]);
        for round in 0..20 {
            let files = files(dir.path(), &format!("r{round}"));
            let (out, err) = (create_new(&files.out).unwrap(), create_new(&files.err).unwrap());
            let pid = RealSpawner.spawn(&wrapper(&forking, &files.exit), out, err).unwrap();
            // Each round stops it a little later, so the stops are spread over the forking whatever the machine's speed.
            std::thread::sleep(Duration::from_millis(3 * round));
            stop(&lease_of(pid, &files.exit), Some(dir.path())).unwrap();
            assert!(wait_gone(pid as libc::pid_t), "round {round}: a child of process group {pid} outlived the stop");
        }
    }

    #[test]
    fn leftovers_of_a_group_that_is_not_in_the_worktree_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        let mut leaving = Cmd::new("sh", &["-c", "sleep 600 & wait"], Duration::from_secs(5));
        leaving.env_only = Some(vec![("PATH".to_string(), std::env::var("PATH").unwrap())]);
        leaving.cwd = Some(elsewhere.path().to_path_buf());
        start(&RealSpawner, &store, "CLM-1", "gate", "abc123", &leaving, &files(dir.path(), "a"), false, 5, 100).unwrap();
        let pid = store.step("CLM-1", "gate").unwrap().unwrap().pid as libc::pid_t;
        wait_for_child(pid);
        // SAFETY: kill(2) on the wrapper the test itself started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(settle(&dir.path().join("t.db"), "CLM-1", 101), StepState::Dead);
        // The new gate says it runs in `dir`; the leftovers are in `elsewhere`, so they cannot be shown to be its own.
        let mut other = cmd(LONG);
        other.cwd = Some(dir.path().to_path_buf());
        let got = restart(&fake, &store, "CLM-1", "gate", "abc123", &other, &files(dir.path(), "b"), false, 5, 101);
        assert!(matches!(got, Err(StepError::Unverified(_))), "{got:?}");
        assert!(group_exists(pid));
        // SAFETY: cleanup of the test's own group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        assert!(wait_gone(pid));
    }

    #[test]
    fn files_must_be_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fake) = (store(dir.path()), Fake::default());
        for rel in [
            StepFiles { out: "-o.out".into(), err: dir.path().join("e"), exit: dir.path().join("x") },
            StepFiles { out: dir.path().join("o"), err: "e".into(), exit: dir.path().join("x") },
            StepFiles { out: dir.path().join("o"), err: dir.path().join("e"), exit: "-x.exit".into() },
        ] {
            let got = start(&fake, &store, "CLM-1", "gate", "abc123", &cmd(LONG), &rel, false, 5, 100);
            assert!(matches!(got, Err(StepError::Files(_))), "{got:?}");
        }
        assert!(fake.spawned.borrow().is_empty() && store.step("CLM-1", "gate").unwrap().is_none());
    }
}
