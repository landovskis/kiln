//! The sandbox as a Docker container. `Docker` builds the `docker` argument vectors and reads the answers; a
//! `CommandRunner` runs them, so tests use a recording fake and never touch a real container. Which network a container is
//! on and what it may reach there is `NetworkControl`'s (Task 10).
//!
//! Every container is hardened the same way: no capability but the five root's setup needs (`useradd`, `chown`, the clone),
//! `no-new-privileges` (a non-root exec starts with no effective capability and cannot gain one through a setuid binary), a
//! pid and memory ceiling, and no outside name resolution. Nothing is privileged, no host namespace is shared and no Docker
//! socket is mounted. The container only sleeps; Kiln runs everything in it with `docker exec`.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::time::Duration;

use super::net::{SOURCE_MOUNT, valid_mount_path, worktree_common_dir};
use super::{
    CREATE_TIMEOUT, CommandRunner, ExecOutput, ExecUser, HOST_FILE, Network, QUICK_TIMEOUT, Sandbox, SandboxError, SandboxSpec, TRANSFER_TIMEOUT,
    check_transfer, private_dir, read_regular,
};
use kiln_core::sandbox::{Caller, CallerRole};

/// The network side of a container: the network it is created on, its registration with the proxy and what it may reach.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 switches the commands over"))]
pub(crate) trait NetworkControl {
    /// Called before `docker create`: makes sure the container's network exists and returns its name.
    fn prepare(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<String, SandboxError>;
    /// Called after `docker start`: registers the container's address with the proxy, in state `None`.
    fn register(&self, name: &str, caller: &Caller) -> Result<(), SandboxError>;
    /// What `Sandbox::set_network` does.
    fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError>;
    /// The container is gone, or its creation failed: whatever `prepare` and `register` made for it goes.
    fn forget(&self, name: &str);
}

/// The capabilities root's setup needs, added back after `--cap-drop ALL`.
const CAPABILITIES: [&str; 5] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID"];
const PIDS_LIMIT: &str = "4096";
/// Nothing answers there, so no name outside resolves; Docker's embedded DNS still answers container names.
const DNS: &str = "127.0.0.1";

#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 switches the commands over"))]
pub struct Docker<R: CommandRunner> {
    runner: R,
    net: Box<dyn NetworkControl>,
    /// The image of a spec that names none (`[sandbox].image`).
    image: String,
}

/// What `docker create` takes besides the name and the network, checked before anything is made.
struct Layout {
    labels: [String; 3],
    memory: String,
    cpus: String,
    /// The `-v HOST:TARGET:ro` values.
    mounts: Vec<String>,
    /// A plain repository's path: it is copied in there, and it is the container's working directory.
    copied: Option<String>,
    image: String,
}

#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 switches the commands over"))]
impl<R: CommandRunner> Docker<R> {
    pub(crate) fn new(runner: R, net: Box<dyn NetworkControl>, image: String) -> Docker<R> {
        Docker { runner, net, image }
    }

    fn docker(&self, args: &[String], timeout: Duration, interruptible: bool) -> Result<ExecOutput, SandboxError> {
        if interruptible { self.runner.run_interruptible("docker", args, None, timeout) } else { self.runner.run("docker", args, None, timeout) }
    }

    /// Runs a `docker` verb that has no answer but success.
    fn succeeds(&self, args: &[String], timeout: Duration, interruptible: bool) -> Result<(), SandboxError> {
        let output = self.docker(args, timeout, interruptible)?;
        if output.status == 0 { Ok(()) } else { Err(SandboxError::Failed(failure(&args[0], &output))) }
    }

    /// Everything of `create` after the network is prepared; on an error the caller removes what was made.
    fn build(&self, spec: &SandboxSpec, layout: &Layout, network: &str) -> Result<(), SandboxError> {
        let name = spec.name.as_str();
        self.succeeds(&create_args(name, network, layout), CREATE_TIMEOUT, true)?;
        if let Some(path) = &layout.copied {
            // `--workdir` made the directory at create, so the repository's contents go into it.
            self.succeeds(&strings(&["cp", &format!("{path}/."), &format!("{name}:{path}")]), TRANSFER_TIMEOUT, true)?;
        }
        self.succeeds(&strings(&["start", name]), QUICK_TIMEOUT, true)?;
        if let Some(path) = &layout.copied {
            // `docker cp` keeps the host's owner; the copy is root's, as `sbx`'s clone was, until the setup steps give it away.
            let chown = strings(&["chown", "-R", "-h", "0:0", path]);
            let output = self.exec_as(true, name, ExecUser::Root, &[], None, &chown, TRANSFER_TIMEOUT)?;
            if output.status != 0 {
                return Err(SandboxError::Failed(format!("the copied repository could not be given to root: chown exited {}", output.status)));
            }
        }
        self.net.register(name, &spec.caller)
    }

    /// `docker exec`, its environment in a file only this user can read, which is removed when the command is done.
    #[allow(clippy::too_many_arguments)]
    fn exec_as(
        &self,
        interruptible: bool,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError> {
        check_name(name)?;
        let user = match user {
            ExecUser::Root => "0".to_string(),
            ExecUser::Uid(uid) => uid.to_string(),
        };
        let mut args = strings(&["exec", "--user", &user]);
        // Held until the command is done: dropping it removes the file and its directory, on every path.
        let _env_dir = match env {
            [] => None,
            env => {
                let (dir, path) = env_file(env)?;
                args.extend(["--env-file".to_string(), path]);
                Some(dir)
            }
        };
        if let Some(dir) = workdir {
            args.extend(["--workdir".to_string(), dir.to_string()]);
        }
        args.push(name.to_string());
        args.extend(argv.iter().cloned());
        let output = self.docker(&args, timeout, interruptible)?;
        // `docker exec` says so when the container is not there or not running; the command's own statuses are data.
        if matches!(output.status, 1 | 125 | 126 | 127) && daemon_says(&output, &["No such container", "is not running"]) {
            return Err(SandboxError::NotFound);
        }
        Ok(output)
    }

    /// `docker rm --force`; a container that is not there is removed.
    fn rm(&self, name: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["rm", "--force", name]), QUICK_TIMEOUT, false)?;
        if output.status == 0 || daemon_says(&output, &["No such container"]) { Ok(()) } else { Err(SandboxError::Failed(failure("rm", &output))) }
    }
}

impl<R: CommandRunner> Sandbox for Docker<R> {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
        let layout = layout(spec, &self.image)?;
        let network = match self.net.prepare(&spec.name, &spec.caller, spec.database) {
            Ok(network) => network,
            Err(e) => {
                self.net.forget(&spec.name);
                return Err(e);
            }
        };
        if let Err(e) = self.build(spec, &layout, &network) {
            // A create that failed or was interrupted may still have made the container.
            if let Err(rm) = self.rm(&spec.name) {
                eprintln!("kiln: the container {} of a failed create was not removed: {rm:?}", spec.name);
            }
            self.net.forget(&spec.name);
            return Err(e);
        }
        Ok(())
    }

    fn set_network(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        self.net.set(name, network)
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
        self.exec_as(true, name, user, env, workdir, argv, timeout)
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
        self.exec_as(false, name, user, env, workdir, argv, timeout)
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        check_name(name)?;
        let removed = match self.rm(name) {
            Ok(()) => Ok(()),
            // A removal that failed or hung is a removal only if the container is gone.
            Err(error @ (SandboxError::Failed(_) | SandboxError::TimedOut)) => match self.list_named(name) {
                Ok(names) if names.iter().any(|n| n == name) => Err(error),
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            },
            Err(other) => Err(other),
        };
        self.net.forget(name);
        removed
    }

    fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
        // The filter is a regular expression: only characters it reads literally (and `.`, which only widens it).
        if prefix.starts_with('-') || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
            return Err(SandboxError::Failed(format!("not a container name prefix: {prefix:?}")));
        }
        let output = self.docker(&strings(&["ps", "-a", "--filter", &format!("name=^{prefix}"), "--format", "{{.Names}}"]), QUICK_TIMEOUT, false)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("ps", &output)));
        }
        // Docker's filter also matches inside a name.
        Ok(output.stdout.lines().map(str::trim).filter(|n| n.starts_with(prefix) && !n.is_empty()).map(str::to_string).collect())
    }

    fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
        check_name(name)?;
        check_transfer(name, dest)?;
        let dir = private_dir()?;
        let host = dir.path().join(HOST_FILE);
        let staged = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&host).and_then(|mut file| {
            file.write_all(bytes)?;
            // The mode the file has in the container, whatever the umask: the one `sbx cp` left.
            file.set_permissions(std::fs::Permissions::from_mode(0o644))
        });
        staged.map_err(|e| SandboxError::Failed(format!("cannot stage the file for the sandbox: {e}")))?;
        let output = self.docker(&strings(&["cp", &host.to_string_lossy(), &format!("{name}:{dest}")]), TRANSFER_TIMEOUT, false)?;
        // Never NotFound: a failed upload is not evidence about any file.
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("cp", &output)));
        }
        // `docker cp` keeps the host's owner: the file is root's, as `sbx cp` left it.
        let output = self.exec_as(false, name, ExecUser::Root, &[], None, &strings(&["chown", "-h", "0:0", dest]), QUICK_TIMEOUT)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(format!("the copied file could not be given to root: chown exited {}", output.status)));
        }
        Ok(())
    }

    fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
        check_name(name)?;
        check_transfer(name, src)?;
        let dir = private_dir()?;
        let host = dir.path().join(HOST_FILE);
        let output = self.docker(&strings(&["cp", &format!("{name}:{src}"), &host.to_string_lossy()]), TRANSFER_TIMEOUT, false)?;
        if output.status != 0 {
            // Only the source path itself being absent is NotFound; a missing container or a dead daemon stays Failed.
            if daemon_says(&output, &[&format!("Could not find the file {src} in container")]) {
                return Err(SandboxError::NotFound);
            }
            return Err(SandboxError::Failed(failure("cp", &output)));
        }
        read_regular(&host, src, max)
    }
}

/// What a failed `docker` verb says: the verb, its status and its trimmed stderr.
fn failure(verb: &str, output: &ExecOutput) -> String {
    match output.stderr.trim() {
        "" => format!("docker {verb} exited {}", output.status),
        stderr => format!("docker {verb} exited {}: {stderr}", output.status),
    }
}

/// Whether the first line of stderr is the Docker daemon's own error, saying one of `what`.
fn daemon_says(output: &ExecOutput, what: &[&str]) -> bool {
    let first = output.stderr.trim_start().lines().next().unwrap_or("");
    first.starts_with("Error response from daemon:") && what.iter().any(|w| first.contains(w))
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// A container name as Docker takes it (`[A-Za-z0-9][A-Za-z0-9_.-]*`), which `docker` can never read as a flag.
fn check_name(name: &str) -> Result<(), SandboxError> {
    let mut bytes = name.bytes();
    let good = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric()) && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if good { Ok(()) } else { Err(SandboxError::Failed(format!("not a container name: {name:?}"))) }
}

/// A label value: Kiln's own work item and caller names, refused rather than passed on if they hold anything else.
fn label_value(what: &str, value: &str) -> Result<String, SandboxError> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        Ok(value.to_string())
    } else {
        Err(SandboxError::Failed(format!("the {what} cannot be a label: {value:?}")))
    }
}

/// Checks the spec and works out what `docker create` takes for it.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 13 switches the commands over"))]
fn layout(spec: &SandboxSpec, default_image: &str) -> Result<Layout, SandboxError> {
    check_name(&spec.name)?;
    let role = match spec.caller.role {
        CallerRole::Gate => "gate",
        CallerRole::Station => "station",
    };
    let work_item = label_value("work item", spec.caller.work_item.as_deref().unwrap_or("none"))?;
    let labels = [format!("kiln.role={role}"), format!("kiln.work_item={work_item}"), format!("kiln.caller={}", label_value("caller", &spec.caller.name)?)];
    // `--memory` reads a number with an optional unit; `--cpus 0` would mean no ceiling at all.
    if !spec.memory.starts_with(|c: char| c.is_ascii_digit()) || !spec.memory.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(SandboxError::Failed(format!("not a memory size: {:?}", spec.memory)));
    }
    if spec.cpus == 0 {
        return Err(SandboxError::Failed("a sandbox needs at least one cpu".into()));
    }
    let image = spec.image.clone().unwrap_or_else(|| default_image.to_string());
    if image.is_empty() || image.starts_with('-') || image.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(SandboxError::Failed(format!("not an image name: {image:?}")));
    }
    let path = |what: &str, path: &std::path::Path| -> Result<String, SandboxError> {
        match path.to_str() {
            Some(text) if valid_mount_path(text) && !text.trim_end_matches('/').is_empty() => Ok(text.to_string()),
            _ => Err(SandboxError::Failed(format!("{what} needs an absolute path without ':' or '..': {}", path.display()))),
        }
    };
    let mut mounts = Vec::new();
    let copied = match worktree_common_dir(&spec.source_repo) {
        // A linked worktree is mounted read-only where `clone_worktree` clones it from, and the repository's git directory,
        // which its `.git` file names, read-only at its own path. Nothing in the container can write either.
        Some(common) => {
            let (work, common) = (path("the worktree", &spec.source_repo)?, path("the repository's git directory", &common)?);
            mounts.extend([format!("{work}:{SOURCE_MOUNT}:ro"), format!("{common}:{common}:ro")]);
            None
        }
        // A plain repository is copied in at its own path, where `sbx` cloned it.
        None => Some(path("the repository", &spec.source_repo)?),
    };
    for (host, inside) in &spec.read_only_mounts {
        let host = path("a read-only mount", host)?;
        if !valid_mount_path(inside) {
            return Err(SandboxError::Failed(format!("a read-only mount needs absolute paths without ':' or '..': {host} -> {inside}")));
        }
        mounts.push(format!("{host}:{inside}:ro"));
    }
    Ok(Layout { labels, memory: spec.memory.clone(), cpus: spec.cpus.to_string(), mounts, copied, image })
}

/// The `docker create` argument vector. No port is published.
fn create_args(name: &str, network: &str, layout: &Layout) -> Vec<String> {
    let mut args = strings(&["create", "--name", name]);
    for label in &layout.labels {
        args.extend(["--label".to_string(), label.clone()]);
    }
    args.extend(strings(&["--network", network, "--init", "--cap-drop", "ALL"]));
    for capability in CAPABILITIES {
        args.extend(strings(&["--cap-add", capability]));
    }
    args.extend(strings(&["--security-opt", "no-new-privileges", "--pids-limit", PIDS_LIMIT, "--memory", &layout.memory, "--cpus", &layout.cpus]));
    // The image is built locally: a missing one is an error, never a pull of whatever a registry has under that name.
    args.extend(strings(&["--dns", DNS, "--pull", "never"]));
    for mount in &layout.mounts {
        args.extend(["-v".to_string(), mount.clone()]);
    }
    if let Some(path) = &layout.copied {
        args.extend(["--workdir".to_string(), path.clone()]);
    }
    args.extend([layout.image.clone(), "sleep".to_string(), "infinity".to_string()]);
    args
}

/// Writes `env` as a `--env-file` (`KEY=VALUE` lines, read literally) into a fresh directory only this user can enter, the
/// file itself 0600. A value that a line cannot hold is refused, naming only its key.
fn env_file(env: &[(String, String)]) -> Result<(tempfile::TempDir, String), SandboxError> {
    let mut text = String::new();
    for (key, value) in env {
        let key_ok = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !key_ok {
            return Err(SandboxError::Failed(format!("not an environment variable name: {key:?}")));
        }
        if value.contains(['\n', '\r', '\0']) {
            return Err(SandboxError::Failed(format!("the value of {key} cannot be passed: it is not one line")));
        }
        text.push_str(&format!("{key}={value}\n"));
    }
    let dir = tempfile::Builder::new().prefix("kiln-env-").tempdir().map_err(|e| SandboxError::Failed(format!("cannot make a private directory: {e}")))?;
    let path = dir.path().join("env");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| SandboxError::Failed(format!("cannot write the environment file: {e}")))?;
    let path = path.to_str().ok_or_else(|| SandboxError::Failed("the environment file's path is not UTF-8".into()))?.to_string();
    Ok((dir, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::net::SOURCE_MOUNT;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    /// What happened, in order: each `docker` argument vector joined by spaces, and each call of the network control.
    type Log = Rc<RefCell<Vec<String>>>;

    /// What an `--env-file` held when the command ran: its path, mode and text.
    type EnvFile = (PathBuf, u32, String);

    /// Records every `docker` call and answers from a queue.
    struct Fake {
        log: Log,
        calls: RefCell<Vec<Vec<String>>>,
        answers: RefCell<VecDeque<Result<ExecOutput, SandboxError>>>,
        /// The verb of each call that came through `run_interruptible`.
        interruptible: RefCell<Vec<String>>,
        env_files: RefCell<Vec<EnvFile>>,
        /// What `docker cp` from a container leaves at the host path, by sandbox path.
        files: RefCell<std::collections::HashMap<String, Vec<u8>>>,
        /// What the staged file of an upload held when `docker cp` ran: its mode and bytes.
        uploads: RefCell<Vec<(PathBuf, u32, Vec<u8>)>>,
    }

    impl Fake {
        fn new(log: &Log, answers: Vec<Result<ExecOutput, SandboxError>>) -> Fake {
            Fake {
                log: Rc::clone(log),
                calls: RefCell::default(),
                answers: RefCell::new(answers.into()),
                interruptible: RefCell::default(),
                env_files: RefCell::default(),
                files: RefCell::default(),
                uploads: RefCell::default(),
            }
        }
    }

    impl CommandRunner for &Fake {
        fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
            self.interruptible.borrow_mut().push(args[0].clone());
            self.run(program, args, stdin, timeout)
        }
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!((program, stdin), ("docker", None));
            self.calls.borrow_mut().push(args.to_vec());
            self.log.borrow_mut().push(format!("docker {}", args.join(" ")));
            if let Some(at) = args.iter().position(|a| a == "--env-file") {
                let path = PathBuf::from(&args[at + 1]);
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                self.env_files.borrow_mut().push((path.clone(), mode, std::fs::read_to_string(&path).unwrap()));
            }
            if args[0] == "cp" && args[1].starts_with('/') && !args[1].ends_with("/.") {
                let host = PathBuf::from(&args[1]);
                let mode = std::fs::metadata(&host).unwrap().permissions().mode() & 0o777;
                self.uploads.borrow_mut().push((host.clone(), mode, std::fs::read(&host).unwrap()));
            }
            let answer = self.answers.borrow_mut().pop_front().expect("an unexpected extra call");
            if args[0] == "cp"
                && let Some((_, src)) = args[1].split_once(':')
                && let Some(bytes) = self.files.borrow().get(src)
            {
                std::fs::write(&args[2], bytes).unwrap();
            }
            answer
        }
    }

    /// Records each call of the network control; `prepare` and `register` fail when told to.
    struct Net {
        log: Log,
        fail_prepare: bool,
        fail_register: bool,
    }

    impl NetworkControl for Net {
        fn prepare(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<String, SandboxError> {
            self.log.borrow_mut().push(format!("net prepare {name} {} db={needs_db}", caller.name));
            if self.fail_prepare { Err(SandboxError::Failed("no network".into())) } else { Ok("kiln-net-wi-12".into()) }
        }
        fn register(&self, name: &str, caller: &Caller) -> Result<(), SandboxError> {
            self.log.borrow_mut().push(format!("net register {name} {}", caller.name));
            if self.fail_register { Err(SandboxError::Failed("no proxy".into())) } else { Ok(()) }
        }
        fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
            self.log.borrow_mut().push(format!("net set {name} {network:?}"));
            Ok(())
        }
        fn forget(&self, name: &str) {
            self.log.borrow_mut().push(format!("net forget {name}"));
        }
    }

    fn docker<'a>(fake: &'a Fake, log: &Log) -> Docker<&'a Fake> {
        net_docker(fake, Net { log: Rc::clone(log), fail_prepare: false, fail_register: false })
    }

    fn net_docker(fake: &Fake, net: Net) -> Docker<&Fake> {
        Docker::new(fake, Box::new(net), "kiln-toolchain:2".into())
    }

    fn out(status: i32, stdout: &str, stderr: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status, stdout: stdout.into(), stderr: stderr.into() })
    }

    fn ok() -> Result<ExecOutput, SandboxError> {
        out(0, "", "")
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn spec(source: &Path) -> SandboxSpec {
        SandboxSpec {
            name: "kiln-gate-1-a".into(),
            source_repo: source.to_path_buf(),
            cpus: 2,
            memory: "4g".into(),
            network: Network::Registries(vec!["registry.npmjs.org".into()]),
            read_only_mounts: vec![("/srv/main".into(), "/opt/kiln/main".into())],
            image: None,
            caller: Caller::gate("WI-12", "red"),
            database: true,
        }
    }

    const HARDENING: &[&str] = &[
        "--init",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "CHOWN",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "FOWNER",
        "--cap-add",
        "SETUID",
        "--cap-add",
        "SETGID",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "4096",
        "--memory",
        "4g",
        "--cpus",
        "2",
        "--dns",
        "127.0.0.1",
        "--pull",
        "never",
    ];

    fn create_head(name: &str, role: &str, work_item: &str, caller: &str) -> Vec<String> {
        let mut args = strings(&["create", "--name", name]);
        for label in [format!("kiln.role={role}"), format!("kiln.work_item={work_item}"), format!("kiln.caller={caller}")] {
            args.extend(["--label".to_string(), label]);
        }
        args.extend(strings(&["--network", "kiln-net-wi-12"]));
        args.extend(strings(HARDENING));
        args
    }

    #[test]
    fn create_runs_hardened_on_the_prepared_network_with_its_labels() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok()]);
        docker(&fake, &log).create(&spec(Path::new("/srv/repo"))).unwrap();
        let mut create = create_head("kiln-gate-1-a", "gate", "WI-12", "red");
        create.extend(strings(&["-v", "/srv/main:/opt/kiln/main:ro", "--workdir", "/srv/repo", "kiln-toolchain:2", "sleep", "infinity"]));
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], create);
        // A plain repository is copied in at its own path before the container starts, then given to root.
        assert_eq!(calls[1], strings(&["cp", "/srv/repo/.", "kiln-gate-1-a:/srv/repo"]));
        assert_eq!(calls[2], strings(&["start", "kiln-gate-1-a"]));
        assert_eq!(calls[3], strings(&["exec", "--user", "0", "kiln-gate-1-a", "chown", "-R", "-h", "0:0", "/srv/repo"]));
        // The network is prepared before the container exists and the container registered once it runs.
        let log = log.borrow();
        assert_eq!(log[0], "net prepare kiln-gate-1-a red db=true");
        assert!(log[1].starts_with("docker create "));
        assert_eq!(log.last().unwrap(), "net register kiln-gate-1-a red");
        assert_eq!(log.len(), 6);
        // Nothing that widens the container: no privilege, no host namespace, no socket, no `none` network.
        for arg in calls.iter().flatten() {
            assert!(!arg.contains("privileged") && !arg.contains("docker.sock") && !arg.contains("--device"), "{arg}");
            for namespace in ["--pid", "--ipc", "--uts", "--userns", "--cgroupns"] {
                assert!(arg != namespace && !arg.starts_with(&format!("{namespace}=")), "{arg}");
            }
            assert!(arg != "host" && arg != "none", "{arg}");
        }
        assert_eq!(*fake.interruptible.borrow(), ["create", "cp", "start", "exec"]);
    }

    #[test]
    fn a_station_without_a_work_item_and_its_own_image_is_labelled_none() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok()]);
        let spec = SandboxSpec {
            name: "kiln-ideate-1-b".into(),
            read_only_mounts: vec![],
            image: Some("kiln-toolchain:3".into()),
            caller: Caller::station(None, "ideate"),
            database: false,
            ..spec(Path::new("/srv/repo"))
        };
        docker(&fake, &log).create(&spec).unwrap();
        let mut create = create_head("kiln-ideate-1-b", "station", "none", "ideate");
        create.extend(strings(&["--workdir", "/srv/repo", "kiln-toolchain:3", "sleep", "infinity"]));
        assert_eq!(fake.calls.borrow()[0], create);
        assert_eq!(log.borrow()[0], "net prepare kiln-ideate-1-b ideate db=false");
    }

    #[test]
    fn a_worktree_is_mounted_read_only_with_its_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let work = crate::sandbox::runner_testkit::linked_worktree(dir.path());
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok()]);
        docker(&fake, &log).create(&spec(&work)).unwrap();
        let (work, common) = (work.to_string_lossy().into_owned(), format!("{}/main/.git", dir.path().display()));
        let mut create = create_head("kiln-gate-1-a", "gate", "WI-12", "red");
        create.extend([
            "-v".to_string(),
            format!("{work}:{SOURCE_MOUNT}:ro"),
            "-v".to_string(),
            format!("{common}:{common}:ro"),
            "-v".to_string(),
            "/srv/main:/opt/kiln/main:ro".to_string(),
        ]);
        create.extend(strings(&["kiln-toolchain:2", "sleep", "infinity"]));
        // Nothing is copied: the setup steps clone the mount (`clone_worktree`).
        assert_eq!(*fake.calls.borrow(), [create, strings(&["start", "kiln-gate-1-a"])]);
    }

    #[test]
    fn create_refuses_what_it_cannot_pass_on_before_anything_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let bad_common = dir.path().join("a:b");
        let work = crate::sandbox::runner_testkit::linked_worktree(&bad_common);
        let base = spec(Path::new("/srv/repo"));
        let refused = [
            SandboxSpec { caller: Caller::gate("WI 12", "red"), ..base.clone() },
            SandboxSpec { caller: Caller::gate("WI-12\nkiln.role=x", "red"), ..base.clone() },
            SandboxSpec { caller: Caller::gate("WI-12", "red=1"), ..base.clone() },
            SandboxSpec { caller: Caller::gate("WI-12", ""), ..base.clone() },
            SandboxSpec { name: "-x".into(), ..base.clone() },
            SandboxSpec { name: "a:b".into(), ..base.clone() },
            SandboxSpec { image: Some("--privileged".into()), ..base.clone() },
            SandboxSpec { image: Some("a b".into()), ..base.clone() },
            SandboxSpec { image: Some(String::new()), ..base.clone() },
            SandboxSpec { memory: "-1".into(), ..base.clone() },
            SandboxSpec { memory: "4 g".into(), ..base.clone() },
            SandboxSpec { cpus: 0, ..base.clone() },
            SandboxSpec { source_repo: "relative".into(), ..base.clone() },
            SandboxSpec { source_repo: "/".into(), ..base.clone() },
            SandboxSpec { source_repo: "/a:b".into(), ..base.clone() },
            SandboxSpec { source_repo: work, ..base.clone() },
            SandboxSpec { read_only_mounts: vec![("/h".into(), "/in:rw".into())], ..base.clone() },
            SandboxSpec { read_only_mounts: vec![("rel".into(), "/in".into())], ..base.clone() },
            SandboxSpec { read_only_mounts: vec![("/h".into(), "/in/../x".into())], ..base.clone() },
        ];
        for spec in refused {
            let log = Log::default();
            let fake = Fake::new(&log, vec![]);
            assert!(matches!(docker(&fake, &log).create(&spec), Err(SandboxError::Failed(_))), "{spec:?}");
            assert!(log.borrow().is_empty(), "nothing is made for {spec:?}");
        }
    }

    #[test]
    fn a_failed_step_of_create_removes_what_it_made() {
        let rm = "docker rm --force kiln-gate-1-a";
        // The network cannot be prepared: no container is made.
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let net = Net { log: Rc::clone(&log), fail_prepare: true, fail_register: false };
        assert_eq!(net_docker(&fake, net).create(&spec(Path::new("/srv/repo"))), Err(SandboxError::Failed("no network".into())));
        assert_eq!(*log.borrow(), ["net prepare kiln-gate-1-a red db=true", "net forget kiln-gate-1-a"]);
        // create, cp, start or the chown fails, or the run is interrupted: the container goes, and so does its network's state.
        for at in 0..4 {
            for failure in [out(1, "", "boom"), Err(SandboxError::Interrupted)] {
                let log = Log::default();
                let mut answers: Vec<_> = (0..at).map(|_| ok()).collect();
                answers.extend([failure.clone(), ok()]);
                let fake = Fake::new(&log, answers);
                let result = docker(&fake, &log).create(&spec(Path::new("/srv/repo")));
                match &failure {
                    Err(e) => assert_eq!(result.as_ref(), Err(e)),
                    Ok(_) => assert!(matches!(&result, Err(SandboxError::Failed(m)) if m.contains("exited 1")), "{result:?}"),
                }
                let log = log.borrow();
                assert_eq!(log[log.len() - 2..], [rm.to_string(), "net forget kiln-gate-1-a".to_string()], "{at}");
                assert!(!log.iter().any(|l| l.starts_with("net register")));
            }
        }
        // The registration fails.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok(), ok()]);
        let net = Net { log: Rc::clone(&log), fail_prepare: false, fail_register: true };
        assert_eq!(net_docker(&fake, net).create(&spec(Path::new("/srv/repo"))), Err(SandboxError::Failed("no proxy".into())));
        let log = log.borrow();
        assert_eq!(log[log.len() - 2..], [rm.to_string(), "net forget kiln-gate-1-a".to_string()]);
    }

    #[test]
    fn set_network_is_the_network_controls() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        docker(&fake, &log).set_network("kiln-gate-1-a", &Network::None).unwrap();
        assert_eq!(*log.borrow(), ["net set kiln-gate-1-a None"]);
    }

    #[test]
    fn exec_passes_the_environment_in_a_private_file_not_the_argv() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(0, "hi", ""), ok()]);
        let docker = docker(&fake, &log);
        let env = vec![("HOME".to_string(), "/home/station".to_string()), ("TOKEN_LIKE".to_string(), "s3cr3t-value".to_string())];
        let result = docker.exec("n", ExecUser::Uid(2001), &env, Some("/work/repo"), &strings(&["git", "status"]), Duration::from_secs(5)).unwrap();
        assert_eq!(result, ExecOutput { status: 0, stdout: "hi".into(), stderr: String::new() });
        docker.exec("n", ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(5)).unwrap();
        let calls = fake.calls.borrow();
        let files = fake.env_files.borrow();
        let (path, mode, text) = &files[0];
        assert_eq!(
            calls[0],
            ["exec", "--user", "2001", "--env-file", &path.to_string_lossy(), "--workdir", "/work/repo", "n", "git", "status"].map(String::from).to_vec()
        );
        assert_eq!((*mode, text.as_str()), (0o600, "HOME=/home/station\nTOKEN_LIKE=s3cr3t-value\n"));
        // The file and its directory are gone once the command is done, and no value is in any argument.
        assert!(!path.exists() && !path.parent().unwrap().exists(), "{path:?}");
        assert!(calls.iter().flatten().all(|a| !a.contains("s3cr3t") && !a.contains("/home/station")));
        // No environment, no file.
        assert_eq!(calls[1], strings(&["exec", "--user", "0", "n", "id"]));
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn an_environment_a_file_cannot_hold_is_refused_and_the_file_goes_on_a_failure_too() {
        for env in [
            ("A".to_string(), "x\ny".to_string()),
            ("A".to_string(), "x\0".to_string()),
            ("A=B".to_string(), "x".to_string()),
            (String::new(), "x".to_string()),
        ] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![]);
            let refused = docker(&fake, &log).exec("n", ExecUser::Root, std::slice::from_ref(&env), None, &strings(&["id"]), Duration::from_secs(5));
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if !m.contains('x')), "{env:?}: {refused:?}");
            assert!(log.borrow().is_empty());
        }
        let log = Log::default();
        let fake = Fake::new(&log, vec![Err(SandboxError::TimedOut)]);
        let env = [("A".to_string(), "1".to_string())];
        assert_eq!(docker(&fake, &log).exec("n", ExecUser::Root, &env, None, &strings(&["id"]), Duration::from_secs(5)), Err(SandboxError::TimedOut));
        assert!(!fake.env_files.borrow()[0].0.exists());
    }

    #[test]
    fn exec_of_a_missing_container_is_not_found() {
        let log = Log::default();
        let fake = Fake::new(
            &log,
            vec![
                out(1, "", "Error response from daemon: No such container: n\n"),
                out(1, "", "Error response from daemon: container 74826d83 is not running\n"),
                out(125, "", "Error response from daemon: No such container: n\n"),
                // The command's own statuses and words are data.
                out(127, "", "OCI runtime exec failed: exec failed: unable to start container process: exec: \"x\": executable file not found in $PATH\n"),
                out(1, "", "No such container: n\n"),
                out(0, "", "Error response from daemon: No such container: n\n"),
                out(7, "", "boom"),
            ],
        );
        let docker = docker(&fake, &log);
        let run = || docker.exec("n", ExecUser::Root, &[], None, &strings(&["x"]), Duration::from_secs(1));
        for _ in 0..3 {
            assert_eq!(run(), Err(SandboxError::NotFound));
        }
        for status in [127, 1, 0, 7] {
            assert_eq!(run().unwrap().status, status);
        }
    }

    #[test]
    fn exec_can_be_interrupted_and_the_shielded_exec_rm_and_ps_cannot() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![Err(SandboxError::Interrupted), ok(), ok(), ok(), Err(SandboxError::TimedOut)]);
        let docker = docker(&fake, &log);
        assert_eq!(docker.exec("n", ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(1)), Err(SandboxError::Interrupted));
        docker.exec_shielded("n", ExecUser::Uid(2001), &[], None, &strings(&["pkill", "claude"]), Duration::from_secs(1)).unwrap();
        docker.remove("n").unwrap();
        docker.list_named("kiln-").unwrap();
        assert_eq!(docker.exec("n", ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(1)), Err(SandboxError::TimedOut));
        assert_eq!(*fake.interruptible.borrow(), ["exec", "exec"]);
        assert_eq!(fake.calls.borrow()[1], strings(&["exec", "--user", "2001", "n", "pkill", "claude"]));
    }

    #[test]
    fn remove_of_a_missing_container_is_ok() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), out(1, "", "Error response from daemon: No such container: gone\n")]);
        let docker = docker(&fake, &log);
        docker.remove("kiln-gate-1-a").unwrap();
        docker.remove("gone").unwrap();
        assert_eq!(*log.borrow(), ["docker rm --force kiln-gate-1-a", "net forget kiln-gate-1-a", "docker rm --force gone", "net forget gone"]);
    }

    #[test]
    fn remove_that_fails_while_the_container_exists_is_failed() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(1, "", "Error response from daemon: removal in progress"), out(0, "kiln-gate-1-a\n", "")]);
        let removed = docker(&fake, &log).remove("kiln-gate-1-a");
        assert_eq!(removed, Err(SandboxError::Failed("docker rm exited 1: Error response from daemon: removal in progress".into())));
        // One that timed out is removed only if the listing no longer has it.
        let log = Log::default();
        let fake = Fake::new(&log, vec![Err(SandboxError::TimedOut), out(0, "", "")]);
        assert_eq!(docker(&fake, &log).remove("kiln-gate-1-a"), Ok(()));
        assert_eq!(log.borrow().last().unwrap(), "net forget kiln-gate-1-a");
    }

    #[test]
    fn list_named_filters_by_prefix() {
        let log = Log::default();
        // Docker's filter matches anywhere in the name, so the answer is filtered again.
        let fake =
            Fake::new(&log, vec![out(0, "kiln-gate-1-a\nold-kiln-x\nkiln-clm-12\n\n", ""), out(0, "", ""), out(1, "", "Cannot connect to the Docker daemon")]);
        let docker = docker(&fake, &log);
        assert_eq!(docker.list_named("kiln-").unwrap(), strings(&["kiln-gate-1-a", "kiln-clm-12"]));
        assert_eq!(docker.list_named("kiln-").unwrap(), Vec::<String>::new());
        assert!(matches!(docker.list_named("kiln-"), Err(SandboxError::Failed(_))));
        assert_eq!(fake.calls.borrow()[0], strings(&["ps", "-a", "--filter", "name=^kiln-", "--format", "{{.Names}}"]));
        // A prefix the filter would read as more than a prefix is refused.
        for bad in ["kiln-(", "a b", "-x", "k*"] {
            assert!(matches!(docker.list_named(bad), Err(SandboxError::Failed(_))), "{bad}");
        }
        assert_eq!(fake.calls.borrow().len(), 3);
    }

    #[test]
    fn put_file_stages_privately_and_leaves_the_file_to_root() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), out(1, "", "Error response from daemon: no space")]);
        let docker = docker(&fake, &log);
        let secret = b"SECRET-TOKEN-0451";
        docker.put_file("n", "/tmp/gate-in/faults.json", secret).unwrap();
        let calls = fake.calls.borrow().clone();
        let uploads = fake.uploads.borrow().clone();
        let (host, mode, bytes) = &uploads[0];
        assert_eq!(calls[0], ["cp", &host.to_string_lossy(), "n:/tmp/gate-in/faults.json"].map(String::from).to_vec());
        assert_eq!((*mode, bytes.as_slice()), (0o644, &secret[..]));
        assert_eq!(calls[1], strings(&["exec", "--user", "0", "n", "chown", "-h", "0:0", "/tmp/gate-in/faults.json"]));
        assert!(!host.exists() && !host.parent().unwrap().exists());
        // The staging name is fixed, never the caller's; a failed copy is Failed, without the content.
        assert!(!calls[0][1].contains("faults"));
        let error = docker.put_file("n", "/tmp/x", secret).unwrap_err();
        assert_eq!(error, SandboxError::Failed("docker cp exited 1: Error response from daemon: no space".into()));
        assert!(!format!("{error:?}").contains("SECRET") && fake.calls.borrow().iter().flatten().all(|a| !a.contains("SECRET")));
        assert!(fake.uploads.borrow().iter().all(|(host, _, _)| !host.exists()));
    }

    #[test]
    fn put_file_whose_chown_fails_is_failed() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), out(1, "", "chown: changing ownership: Operation not permitted")]);
        assert!(matches!(docker(&fake, &log).put_file("n", "/x", b"1"), Err(SandboxError::Failed(m)) if m.contains("chown")));
    }

    #[test]
    fn get_file_refuses_more_than_max() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok()]);
        fake.files.borrow_mut().insert("/work/out.bundle".into(), b"0123456789".to_vec());
        let docker = docker(&fake, &log);
        assert_eq!(docker.get_file("n", "/work/out.bundle", 10), Ok(b"0123456789".to_vec()));
        let refused = docker.get_file("n", "/work/out.bundle", 9);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("too large") && m.contains('9')), "{refused:?}");
        let calls = fake.calls.borrow();
        assert_eq!(calls[0][..2], strings(&["cp", "n:/work/out.bundle"]));
        for call in calls.iter() {
            let host = Path::new(&call[2]);
            assert!(!host.exists() && !host.parent().unwrap().exists(), "{host:?} was left behind");
        }
    }

    #[test]
    fn get_file_of_a_missing_file_is_not_found_and_nothing_else_is() {
        let log = Log::default();
        let fake = Fake::new(
            &log,
            vec![
                out(1, "", "Error response from daemon: Could not find the file /work/none in container n\n"),
                out(1, "", "Error response from daemon: Could not find the file /work/other in container n\n"),
                out(1, "", "Error response from daemon: No such container: n\n"),
            ],
        );
        let docker = docker(&fake, &log);
        assert_eq!(docker.get_file("n", "/work/none", 10), Err(SandboxError::NotFound));
        assert!(matches!(docker.get_file("n", "/work/none", 10), Err(SandboxError::Failed(_))));
        assert!(matches!(docker.get_file("n", "/work/none", 10), Err(SandboxError::Failed(_))));
    }

    #[test]
    fn file_transfer_and_exec_refuse_names_and_paths_docker_could_misread() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let docker = docker(&fake, &log);
        for bad in ["", "-n", "a:b", "a\nb", "a b"] {
            assert!(matches!(docker.put_file(bad, "/x", b""), Err(SandboxError::Failed(_))), "name {bad:?}");
            assert!(matches!(docker.get_file(bad, "/x", 1), Err(SandboxError::Failed(_))), "name {bad:?}");
            assert!(matches!(docker.exec(bad, ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(1)), Err(SandboxError::Failed(_))));
            assert!(matches!(docker.remove(bad), Err(SandboxError::Failed(_))), "name {bad:?}");
        }
        for bad in ["", "x", "-x", "/a\nb"] {
            assert!(matches!(docker.put_file("n", bad, b""), Err(SandboxError::Failed(_))), "path {bad:?}");
            assert!(matches!(docker.get_file("n", bad, 1), Err(SandboxError::Failed(_))), "path {bad:?}");
        }
        assert!(log.borrow().is_empty(), "nothing is run for a refused name");
    }
    /// A network control over a throwaway internal network of its own, for the live tests.
    struct LiveNet(String);

    impl NetworkControl for LiveNet {
        fn prepare(&self, _name: &str, _caller: &Caller, _needs_db: bool) -> Result<String, SandboxError> {
            let made = crate::sandbox::Process.run("docker", &strings(&["network", "create", "--internal", &self.0]), None, Duration::from_secs(60))?;
            if made.status == 0 { Ok(self.0.clone()) } else { Err(SandboxError::Failed(made.stderr)) }
        }
        fn register(&self, _name: &str, _caller: &Caller) -> Result<(), SandboxError> {
            Ok(())
        }
        fn set(&self, _name: &str, _network: &Network) -> Result<(), SandboxError> {
            Ok(())
        }
        fn forget(&self, _name: &str) {
            let _ = crate::sandbox::Process.run("docker", &strings(&["network", "rm", &self.0]), None, Duration::from_secs(60));
        }
    }

    /// Runs `git` in `dir` with a test identity and no global or system configuration.
    fn host_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn live_spec(name: &str, source: &Path, mounts: Vec<(PathBuf, String)>) -> SandboxSpec {
        SandboxSpec {
            name: name.to_string(),
            source_repo: source.to_path_buf(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::None,
            read_only_mounts: mounts,
            image: None,
            caller: Caller::station(Some("WI-12"), "live"),
            database: false,
        }
    }

    fn live_docker(name: &str) -> Docker<crate::sandbox::Process> {
        Docker::new(crate::sandbox::Process, Box::new(LiveNet(format!("{name}-net"))), "kiln-toolchain:2".into())
    }

    /// Needs Docker and the local image `kiln-toolchain:2`:
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker::tests::a_container_runs_as_root_and_the_restricted_user_live --ignored`.
    /// Not `kiln-…`: a running daemon's sweep removes a container of that name.
    #[test]
    #[ignore]
    fn a_container_runs_as_root_and_the_restricted_user_live() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let main = dir.path().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&main).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        host_git(&repo, &["add", "a.txt"]);
        host_git(&repo, &["commit", "-q", "-m", "base"]);
        let head = host_git(&repo, &["rev-parse", "HEAD"]);
        let name = format!("live-docker-{}", std::process::id());
        let docker = live_docker(&name);
        docker.create(&live_spec(&name, &repo, vec![(main.clone(), "/opt/kiln/main".into())])).unwrap();
        let run = |user: ExecUser, env: &[(String, String)], argv: &[&str]| {
            let out = docker.exec(&name, user, env, None, &strings(argv), Duration::from_secs(120)).unwrap();
            println!("[{user:?}] {} -> {} {}{}", argv.join(" "), out.status, out.stdout, out.stderr);
            out
        };
        let at = repo.to_string_lossy().into_owned();
        // The copy is at its own path, root's, and a repository at the host's commit.
        assert_eq!(run(ExecUser::Root, &[], &["id", "-u"]).stdout.trim(), "0");
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%u:%g", &at, &format!("{at}/a.txt"), &format!("{at}/.git/HEAD")]).stdout, "0:0\n0:0\n0:0\n");
        assert_eq!(run(ExecUser::Root, &[], &["git", "-C", &at, "rev-parse", "HEAD"]).stdout.trim(), head);
        assert_ne!(run(ExecUser::Root, &[], &["touch", "/opt/kiln/main/probe"]).status, 0, "the mount is read-only");
        // Root has the five capabilities and no more; the restricted user has none.
        assert_eq!(run(ExecUser::Root, &[], &["grep", "CapEff", "/proc/self/status"]).stdout.split_whitespace().last(), Some("00000000000000cb"));
        assert_eq!(run(ExecUser::Root, &[], &["useradd", "-u", "2001", "-M", "station"]).status, 0);
        assert_eq!(run(ExecUser::Uid(2001), &[], &["id", "-u"]).stdout.trim(), "2001");
        assert_eq!(run(ExecUser::Uid(2001), &[], &["grep", "CapEff", "/proc/self/status"]).stdout.split_whitespace().last(), Some("0000000000000000"));
        let env = [("KILN_LIVE".to_string(), "one two 'three'".to_string())];
        assert_eq!(run(ExecUser::Uid(2001), &env, &["sh", "-c", "printf %s \"$KILN_LIVE\""]).stdout, "one two 'three'");
        // Files go in as root's, 0644, and come back byte for byte.
        let bytes: Vec<u8> = (0..=255u8).collect();
        docker.put_file(&name, "/tmp/kiln-live.bin", &bytes).unwrap();
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%u:%g %a", "/tmp/kiln-live.bin"]).stdout.trim(), "0:0 644");
        assert_eq!(docker.get_file(&name, "/tmp/kiln-live.bin", 1024).unwrap(), bytes);
        assert!(matches!(docker.get_file(&name, "/tmp/kiln-live.bin", 10), Err(SandboxError::Failed(_))));
        assert_eq!(docker.get_file(&name, "/tmp/kiln-none", 10), Err(SandboxError::NotFound));
        assert!(docker.list_named("live-docker-").unwrap().contains(&name));
        docker.remove(&name).unwrap();
        assert_eq!(docker.exec(&name, ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(30)), Err(SandboxError::NotFound));
        assert_eq!(docker.remove(&name), Ok(()), "gone already");
        assert!(!docker.list_named("live-docker-").unwrap().contains(&name));
    }

    /// Needs Docker and `kiln-toolchain:2`: a linked worktree's sandbox makes its clone from the read-only mount
    /// (`clone_worktree`), and nothing in it can write the worktree or the repository's git directory.
    #[test]
    #[ignore]
    fn a_worktree_container_clones_the_read_only_mount_live() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, work) = (dir.path().join("main"), dir.path().join("worktrees").join("wi-12"));
        std::fs::create_dir_all(&repo).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        host_git(&repo, &["add", "a.txt"]);
        host_git(&repo, &["commit", "-q", "-m", "base"]);
        host_git(&repo, &["worktree", "add", "-q", "-b", "wi-12", &work.to_string_lossy()]);
        let head = host_git(&work, &["rev-parse", "HEAD"]);
        let name = format!("live-docker-wt-{}", std::process::id());
        let docker = live_docker(&name);
        docker.create(&live_spec(&name, &work, vec![])).unwrap();
        let run = |argv: &[String]| {
            let out = docker.exec(&name, ExecUser::Root, &[], None, argv, Duration::from_secs(120)).unwrap();
            println!("{} -> {} {}{}", argv.join(" "), out.status, out.stdout, out.stderr);
            out
        };
        for step in crate::sandbox::clone_worktree("/work/repo") {
            assert_eq!(run(&step).status, 0);
        }
        assert_eq!(run(&strings(&["git", "-C", "/work/repo", "rev-parse", "HEAD"])).stdout.trim(), head);
        assert_eq!(run(&strings(&["git", "-C", "/work/repo", "symbolic-ref", "HEAD"])).stdout.trim(), "refs/heads/wi-12");
        // The path the worktree's `.git` file names (git writes the real path: `/private/var/…` on macOS).
        let common = worktree_common_dir(&work).unwrap().to_string_lossy().into_owned();
        assert_eq!(run(&strings(&["test", "-d", &format!("{common}/worktrees/wi-12")])).status, 0, "the git directory is mounted");
        for target in [format!("{SOURCE_MOUNT}/probe"), format!("{common}/probe"), format!("{common}/refs/heads/wi-12")] {
            let out = run(&strings(&["touch", &target]));
            assert!(out.status != 0 && out.stderr.contains("Read-only file system"), "{target} is writable");
        }
        docker.remove(&name).unwrap();
        assert!(!work.join("probe").exists() && !repo.join(".git/probe").exists());
    }
}
