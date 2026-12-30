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

use super::db::{DatabaseUrl, Db};
use super::worktree::{SOURCE_MOUNT, worktree_common_dir};
use super::{
    CREATE_TIMEOUT, CommandRunner, ExecOutput, ExecUser, HOST_FILE, Network, QUICK_TIMEOUT, Sandbox, SandboxError, SandboxSpec, TRANSFER_TIMEOUT, Watch,
    check_transfer, private_dir, read_regular,
};
use crate::config::{REMOTE_CREDENTIALS_REMEDY, remote_carries_credentials};
use crate::gates::warm_image::ImageStore;
use kiln_core::sandbox::{Caller, CallerRole};

/// How `exec_as` runs `docker exec`.
enum Run<'a> {
    /// An interrupt of Kiln kills it.
    Interruptible,
    /// It runs on after an interrupt: cleanup.
    Shielded,
    /// Interruptible, showing the watcher the output as it arrives.
    Watched(&'a mut dyn Watch),
}

/// The network side of a container: the network it is created on, its registration with the proxy and what it may reach.
pub(crate) trait NetworkControl {
    /// Called before `docker create`: makes sure the container's network exists and returns its name.
    fn prepare(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<String, SandboxError>;
    /// Called after `docker start`: registers the container's address with the proxy, in state `None`.
    fn register(&self, name: &str, caller: &Caller) -> Result<(), SandboxError>;
    /// What `Sandbox::set_network` does.
    fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError>;
    /// The container is gone, or its creation failed: whatever `prepare` and `register` made for it goes.
    fn forget(&self, name: &str);
    /// What `Sandbox::work_item_tokens` does.
    fn work_item_tokens(&self, work_item: &str) -> Result<u64, String>;
}

/// The capabilities root's setup needs, added back after `--cap-drop ALL`.
const CAPABILITIES: [&str; 5] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETUID", "SETGID"];
const PIDS_LIMIT: &str = "4096";
/// `docker commit` of a warm image writes about 20 GB (81 s measured).
const COMMIT_TIMEOUT: Duration = Duration::from_secs(1800);
/// Nothing answers there, so no name outside resolves; Docker's embedded DNS still answers container names.
const DNS: &str = "127.0.0.1";
/// How much of its log Docker keeps for a sandbox, whose main process prints nothing.
const LOG_MAX_SIZE: &str = "10m";
const LOG_MAX_FILES: &str = "3";
/// The keys `git config --get-regexp` lists of a mounted repository: each remote's URL and push URL.
const REMOTE_URL_KEYS: &str = r"^remote\..*\.(url|pushurl)$";

pub struct Docker<R: CommandRunner> {
    runner: R,
    net: Box<dyn NetworkControl>,
    /// The image of a spec that names none (`[sandbox].image`).
    image: String,
    /// The shared Postgres's administrator: a spec with `database` gets a database of its own there.
    db: Option<Db<R>>,
    /// The URL of each database this process made, by sandbox name. Only in memory: never written anywhere, never logged.
    urls: std::sync::Mutex<std::collections::HashMap<String, DatabaseUrl>>,
}

/// What `docker create` takes besides the name and the network, checked before anything is made.
struct Layout {
    labels: [String; 4],
    memory: String,
    cpus: String,
    /// Read-only bind mounts: host path, container path.
    mounts: Vec<(String, String)>,
    /// A plain repository's path: it is cloned there from its read-only mount.
    clone_to: Option<String>,
    image: String,
}

impl<R: CommandRunner> Docker<R> {
    pub(crate) fn new(runner: R, net: Box<dyn NetworkControl>, image: String) -> Docker<R> {
        Docker { runner, net, image, db: None, urls: std::sync::Mutex::default() }
    }

    /// The same, making each database a spec asks for with `db`.
    pub(crate) fn with_db(mut self, db: Db<R>) -> Docker<R> {
        self.db = Some(db);
        self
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
        self.succeeds(&strings(&["start", name]), QUICK_TIMEOUT, true)?;
        if let Some(path) = &layout.clone_to {
            // The clone: the repository's objects and refs (its local branches as `origin/*`), its HEAD
            // checked out, and none of its config (remote URLs, credential helpers), hooks or untracked files. Root's until the
            // setup steps give it away. Its origin is the read-only mount, not the host's remote URL.
            let clone = strings(&["git", "clone", "--quiet", "--no-local", SOURCE_MOUNT, path]);
            let output = self.exec_as(Run::Interruptible, name, ExecUser::Root, &[], None, &clone, CREATE_TIMEOUT)?;
            if output.status != 0 {
                return Err(SandboxError::Failed(format!("the repository could not be cloned: git clone exited {}", output.status)));
            }
        }
        self.net.register(name, &spec.caller)?;
        self.net.set(name, &spec.network)
    }

    /// A fresh directory in the container that only root can enter, for a file on its way in or out.
    fn stage_dir(&self, name: &str) -> Result<String, SandboxError> {
        let output = self.root_step(name, &strings(&["mktemp", "-d", "/tmp/kiln-xfer.XXXXXXXX"]))?;
        let dir = output.stdout.trim_end_matches('\n');
        let fresh = dir.strip_prefix("/tmp/kiln-xfer.").is_some_and(|tail| tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_alphanumeric()));
        match (output.status, fresh) {
            (0, true) => Ok(dir.to_string()),
            (0, false) => Err(SandboxError::Failed("mktemp gave no directory of ours".into())),
            (status, _) => Err(SandboxError::Failed(format!("no staging directory could be made: mktemp exited {status}"))),
        }
    }

    /// Removes a staging directory; what is left in it is only ever ours.
    fn drop_stage(&self, name: &str, dir: &str) {
        if !matches!(self.root_step(name, &strings(&["rm", "-rf", "--", dir])), Ok(output) if output.status == 0) {
            eprintln!("kiln: the staging directory {dir} in sandbox {name} was not removed");
        }
    }

    /// A root command of a file transfer: not interruptible, so that cleanup can copy too. A container that is not there makes the
    /// transfer fail; it says nothing about the file.
    fn root_step(&self, name: &str, argv: &[String]) -> Result<ExecOutput, SandboxError> {
        match self.exec_as(Run::Shielded, name, ExecUser::Root, &[], None, argv, TRANSFER_TIMEOUT) {
            Err(SandboxError::NotFound) => Err(SandboxError::Failed(format!("the sandbox {name} is not there"))),
            other => other,
        }
    }

    /// `put_file` once the staging directory exists: the copy into it, then the checked move into place.
    fn put_staged(&self, name: &str, host: &std::path::Path, dir: &str, dest: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["cp", &host.to_string_lossy(), &format!("{name}:{dir}/{HOST_FILE}")]), TRANSFER_TIMEOUT, false)?;
        // Never NotFound: a failed upload is not evidence about any file.
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("cp", &output)));
        }
        let why = match self.root_step(name, &strings(&["sh", "-c", TRANSFER_SCRIPT, "sh", "put", dir, HOST_FILE, dest]))?.status {
            0 => return Ok(()),
            3 => "a directory on the way is a link or not root's alone".to_string(),
            4 => "its directory does not exist".to_string(),
            5 => "it is a directory".to_string(),
            status => format!("the move exited {status}"),
        };
        Err(SandboxError::Failed(format!("{dest} was not placed: {why}")))
    }

    /// `get_file` once the staging directory exists: the checked read into it, then the copy out.
    fn get_staged(&self, name: &str, src: &str, max: u64, dir: &str, host: &std::path::Path) -> Result<Vec<u8>, SandboxError> {
        let limit = max.saturating_add(1).to_string();
        match self.root_step(name, &strings(&["sh", "-c", TRANSFER_SCRIPT, "sh", "get", dir, HOST_FILE, src, &limit]))?.status {
            0 => {}
            4 => return Err(SandboxError::NotFound),
            3 => return Err(SandboxError::Failed(format!("a directory on the way to {src} is a link"))),
            5 => return Err(SandboxError::Failed(format!("{src} is not a regular file"))),
            6 => {
                return Err(SandboxError::Failed(format!(
                    "{src} is not read: it has other hard links, or is neither root's nor the restricted user's, or is root's, not readable by all, in a \
                     directory others can write"
                )));
            }
            status => return Err(SandboxError::Failed(format!("reading {src} exited {status}"))),
        }
        let output = self.docker(&strings(&["cp", &format!("{name}:{dir}/{HOST_FILE}"), &host.to_string_lossy()]), TRANSFER_TIMEOUT, false)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("cp", &output)));
        }
        read_regular(host, src, max)
    }

    /// `docker exec`, its environment in a file only this user can read, which is removed when the command is done.
    #[allow(clippy::too_many_arguments)]
    fn exec_as(
        &self,
        run: Run<'_>,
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
        let output = match run {
            Run::Interruptible => self.docker(&args, timeout, true),
            Run::Shielded => self.docker(&args, timeout, false),
            Run::Watched(watch) => self.runner.run_watched("docker", &args, timeout, watch),
        }?;
        // `docker exec` says so when the container is not there or not running; the command's own statuses are data.
        if matches!(output.status, 1 | 125 | 126 | 127) && daemon_says(&output, &["No such container", "is not running"]) {
            return Err(SandboxError::NotFound);
        }
        Ok(output)
    }

    /// Refuses a repository the container would mount with a remote URL that carries a credential
    /// (`config::remote_carries_credentials`): the repository is mounted with its `.git/config`, where branch code can read
    /// it. git reads the repository's config as it would for any command there (its `.git/config`, the worktree's
    /// `config.worktree`, and what they include), but not the host user's global and system config, which are not mounted
    /// (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), nor settings handed to Kiln in its environment
    /// (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`), nor another file or repository named there instead of this one
    /// (`GIT_CONFIG`, `GIT_DIR`, `GIT_COMMON_DIR`). Fail closed: a git that cannot answer refuses too. The error names the
    /// key, never the URL. `repo` is absolute.
    ///
    /// What it does not look at: `url.<base>.insteadOf` and `pushInsteadOf` (a rewrite can add a credential to a URL that
    /// has none), `http.<url>.extraHeader` (an `Authorization` header) and `credential.*` (a helper or a stored user name).
    /// A credential put there is still readable in the container.
    fn check_remotes(&self, repo: &std::path::Path) -> Result<(), SandboxError> {
        let unread = |why: String| SandboxError::Failed(format!("the remote URLs of {} could not be read: {why}", repo.display()));
        let mut args = strings(&[
            "-u",
            "GIT_CONFIG_PARAMETERS",
            "-u",
            "GIT_CONFIG_COUNT",
            "-u",
            "GIT_CONFIG",
            "-u",
            "GIT_DIR",
            "-u",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_GLOBAL=/dev/null",
            "GIT_CONFIG_NOSYSTEM=1",
            "git",
            "-C",
        ]);
        args.push(repo.to_string_lossy().into_owned());
        args.extend(strings(&["config", "-z", "--get-regexp", REMOTE_URL_KEYS]));
        // `env`: the runner passes no environment of its own.
        let output = self.runner.run("env", &args, None, QUICK_TIMEOUT).map_err(|e| unread(format!("{e:?}")))?;
        match output.status {
            0 => {}
            // No key matched: no remote.
            1 if output.stdout.is_empty() => return Ok(()),
            status => return Err(unread(format!("git config exited {status}"))),
        }
        // `-z`: each entry is the key, a newline and the value, ended by a NUL.
        for entry in output.stdout.split('\0').filter(|e| !e.is_empty()) {
            let (key, url) = entry.split_once('\n').unwrap_or((entry, ""));
            if remote_carries_credentials(url) {
                return Err(SandboxError::Failed(format!(
                    "the repository {} has a credential in a remote URL ({key}), which its sandbox could read; {REMOTE_CREDENTIALS_REMEDY}",
                    repo.display()
                )));
            }
        }
        Ok(())
    }

    /// The work item whose role owns the database of `spec`, or `None` for a spec without one. A spec that asks for a database
    /// and names no work item, or a `Docker` without the shared Postgres's administrator, is refused: nothing is made.
    fn database_owner<'s>(&self, spec: &'s SandboxSpec) -> Result<Option<&'s str>, SandboxError> {
        if !spec.database {
            return Ok(None);
        }
        let Some(work_item) = spec.caller.work_item.as_deref() else {
            return Err(SandboxError::Failed("a sandbox with a database needs a work item: its role owns the database".into()));
        };
        if self.db.is_none() {
            return Err(SandboxError::Failed("the sandbox needs a database, and the shared Postgres's administrator is not set up".into()));
        }
        Ok(Some(work_item))
    }

    /// Makes the work item's role (or brings it back to what it should be) and the sandbox's database, owned by it.
    fn make_database(&self, work_item: &str, name: &str) -> Result<DatabaseUrl, SandboxError> {
        let db = self.db.as_ref().ok_or_else(|| SandboxError::Failed("the shared Postgres's administrator is not set up".into()))?;
        db.ensure_role(work_item)
            .and_then(|()| db.create_database(work_item, name))
            .map_err(|e| SandboxError::Failed(format!("the sandbox's database could not be made: {e}")))
    }

    /// Drops the sandbox's database (one that is not there is not an error) and forgets its URL. A failure is told on
    /// standard error, never with the URL; the role's sweep drops what is left when the work item is done.
    fn drop_database(&self, name: &str) {
        self.urls.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
        if let Some(db) = &self.db
            && let Err(e) = db.drop_database(name)
        {
            eprintln!("kiln: the database of sandbox {name} was not dropped: {e}");
        }
    }

    /// `docker rm --force`; a container that is not there is removed.
    fn rm(&self, name: &str) -> Result<(), SandboxError> {
        let output = self.docker(&strings(&["rm", "--force", name]), QUICK_TIMEOUT, false)?;
        if output.status == 0 || daemon_says(&output, &["No such container"]) { Ok(()) } else { Err(SandboxError::Failed(failure("rm", &output))) }
    }
}

impl<R: CommandRunner> Sandbox for Docker<R> {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
        let owner = self.database_owner(spec)?;
        let layout = layout(spec, &self.image)?;
        self.check_remotes(&spec.source_repo)?;
        // A read-only mount that is a git work tree (the main checkout of a gate or a provisioned station) brings its
        // `.git/config` in too.
        for (host, _) in spec.read_only_mounts.iter().filter(|(host, _)| is_work_tree(host)) {
            self.check_remotes(host)?;
        }
        // The database first, so the container never runs without it. One that could not be made is not dropped here. That
        // is not what protects another sandbox's database: `remove` drops the database of the name it is given, whoever made
        // it. Unique container names do, since the database's name comes from the container's.
        let url = owner.map(|work_item| self.make_database(work_item, &spec.name)).transpose()?;
        let undo_database = || {
            if url.is_some() {
                self.drop_database(&spec.name);
            }
        };
        let network = match self.net.prepare(&spec.name, &spec.caller, spec.database) {
            Ok(network) => network,
            Err(e) => {
                self.net.forget(&spec.name);
                undo_database();
                return Err(e);
            }
        };
        if let Err(e) = self.build(spec, &layout, &network) {
            // A create that failed or was interrupted may still have made the container.
            if let Err(rm) = self.rm(&spec.name) {
                eprintln!("kiln: the container {} of a failed create was not removed: {rm:?}", spec.name);
            }
            self.net.forget(&spec.name);
            undo_database();
            return Err(e);
        }
        if let Some(url) = url {
            self.urls.lock().unwrap_or_else(|e| e.into_inner()).insert(spec.name.clone(), url);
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
        self.exec_as(Run::Interruptible, name, user, env, workdir, argv, timeout)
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
        self.exec_as(Run::Watched(watch), name, user, env, workdir, argv, timeout)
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
        self.exec_as(Run::Shielded, name, user, env, workdir, argv, timeout)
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
        // Once the container is gone its database goes too: always asked (`IF EXISTS`), so a sandbox a dead process made
        // and a sweep removes loses its database as well. A drop that fails is told; the removal still counts.
        if removed.is_ok() {
            self.drop_database(name);
        }
        removed
    }

    fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
        // The filter is a regular expression: only characters it reads literally (and `.`, which only widens it).
        if prefix.starts_with('-') || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
            return Err(SandboxError::Failed(format!("not a container name prefix: {prefix:?}")));
        }
        // Sandboxes only, by the label `create` gives each: the proxy, OPA and the database (`infra`) have Kiln's prefix too,
        // and the callers remove what is listed.
        let name = format!("name=^{prefix}");
        let output = self.docker(&strings(&["ps", "-a", "--filter", &name, "--filter", "label=kiln.role", "--format", "{{.Names}}"]), QUICK_TIMEOUT, false)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("ps", &output)));
        }
        // Docker's filter also matches inside a name.
        Ok(output.stdout.lines().map(str::trim).filter(|n| n.starts_with(prefix) && !n.is_empty()).map(str::to_string).collect())
    }

    fn put_file(&self, name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
        check_name(name)?;
        check_transfer(name, dest)?;
        let host_dir = private_dir()?;
        let host = host_dir.path().join(HOST_FILE);
        let staged = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&host).and_then(|mut file| {
            file.write_all(bytes)?;
            // The mode the file has in the container, whatever the umask.
            file.set_permissions(std::fs::Permissions::from_mode(0o644))
        });
        staged.map_err(|e| SandboxError::Failed(format!("cannot stage the file for the sandbox: {e}")))?;
        // `docker cp` writes with the daemon's authority and follows links in the container, so it only ever writes into a
        // directory of root's; the script moves the file into place after checking the way there.
        let dir = self.stage_dir(name)?;
        let placed = self.put_staged(name, &host, &dir, dest);
        if placed.is_err() {
            self.drop_stage(name, &dir);
        }
        placed
    }

    fn work_item_tokens(&self, work_item: &str) -> Result<u64, String> {
        self.net.work_item_tokens(work_item)
    }

    fn database_url(&self, name: &str) -> Result<String, SandboxError> {
        let urls = self.urls.lock().unwrap_or_else(|e| e.into_inner());
        urls.get(name).map(|url| url.expose().to_string()).ok_or_else(|| SandboxError::Failed("no database".into()))
    }

    fn get_file(&self, name: &str, src: &str, max: u64) -> Result<Vec<u8>, SandboxError> {
        check_name(name)?;
        check_transfer(name, src)?;
        let host_dir = private_dir()?;
        let host = host_dir.path().join(HOST_FILE);
        // Likewise `docker cp` out of the container would follow a planted link to a file only root may read: the file is
        // read in the container with the rights of whoever controls the way to it, into a directory of root's.
        let dir = self.stage_dir(name)?;
        let got = self.get_staged(name, src, max, &dir, &host);
        self.drop_stage(name, &dir);
        got
    }
}

/// Docker's images, which need nothing of a sandbox's network or database.
#[derive(Debug)]
pub(crate) struct DockerCli<R>(pub(crate) R);

impl<R: CommandRunner> DockerCli<R> {
    fn docker(&self, args: &[String], timeout: Duration) -> Result<ExecOutput, SandboxError> {
        self.0.run("docker", args, None, timeout)
    }
}

impl<R: CommandRunner> ImageStore for DockerCli<R> {
    fn id(&self, image: &str) -> Result<String, SandboxError> {
        check_image(image)?;
        let output = self.docker(&strings(&["image", "inspect", "--format", "{{.Id}}", image]), QUICK_TIMEOUT)?;
        match output.stdout.trim() {
            id if output.status == 0 && !id.is_empty() => Ok(id.to_string()),
            _ => Err(SandboxError::Failed(failure("image inspect", &output))),
        }
    }

    // A listing, not `inspect`: an image that is not there is then an empty answer, never an error text to read.
    fn exists(&self, tag: &str) -> Result<bool, SandboxError> {
        Ok(self.tagged(tag)?.iter().any(|t| t == tag))
    }

    /// Not interruptible: a killed `docker commit` leaves the daemon to finish or not, and the caller could not tell.
    fn commit(&self, sandbox: &str, tag: &str) -> Result<(), SandboxError> {
        check_name(sandbox)?;
        check_image(tag)?;
        let output = self.docker(&strings(&["commit", sandbox, tag]), COMMIT_TIMEOUT)?;
        if output.status == 0 { Ok(()) } else { Err(SandboxError::Failed(failure("commit", &output))) }
    }

    fn tagged(&self, repo: &str) -> Result<Vec<String>, SandboxError> {
        check_image(repo)?;
        let output = self.docker(&strings(&["images", "--format", "{{.Repository}}:{{.Tag}}", repo]), QUICK_TIMEOUT)?;
        if output.status != 0 {
            return Err(SandboxError::Failed(failure("images", &output)));
        }
        Ok(output.stdout.lines().map(str::trim).filter(|t| !t.is_empty() && !t.ends_with(":<none>")).map(str::to_string).collect())
    }

    fn remove_image(&self, tag: &str) -> Result<(), SandboxError> {
        check_image(tag)?;
        let output = self.docker(&strings(&["image", "rm", tag]), QUICK_TIMEOUT)?;
        if output.status == 0 || daemon_says(&output, &["No such image"]) { Ok(()) } else { Err(SandboxError::Failed(failure("image rm", &output))) }
    }
}

/// The root script that checks the way to a path in the container and moves a staged file there (`put DIR FILE PATH`) or
/// reads the file into the staging directory (`get DIR FILE PATH MAX`). A planted link, hard link or a directory someone
/// else can change must not let Kiln's root write or read anywhere the restricted user could not:
/// - every directory on the way must be a real directory (exit 3 if one is a link, 4 if one is missing);
/// - the first directory on the way that is not root's alone (owned by another user, or writable by others without the
///   sticky bit) decides who may be redirected: a `put` there is refused (3); a `get` reads as its owner (or `nobody`) with
///   the owner's primary group, so whatever is swapped in later is read with that user's rights only;
/// - `put` replaces the name itself (`mv -T`, which never follows a link at the destination);
/// - `get` refuses a link or anything but a regular file (5) and reads at most MAX bytes. When root reads, it opens the file
///   first (no link followed, never blocking on a FIFO) and judges the open file, so a swap after the check changes nothing.
///   Refused (6) are a file with another hard link, a file whose owner is neither root nor the restricted user (the account
///   `station` that the setup makes; without it, root alone), whoever may read it, and root's own file in a sticky shared
///   directory (which the user could have moved there) that not everyone may read. Root's world-readable file there (the
///   published bundle) is read.
const TRANSFER_SCRIPT: &str = r#"set -eu
mode=$1 tmp=$2 file=$3 path=$4 max=${5:-0}
who=0 shared=0 d=
set -f
IFS=/
for c in ${path%/*}; do
  [ -n "$c" ] || continue
  d="$d/$c"
  if [ -L "$d" ]; then exit 3; fi
  if [ ! -d "$d" ]; then exit 4; fi
  if [ "$who" != 0 ]; then continue; fi
  u=$(stat -c %u -- "$d")
  a=$(stat -c %a -- "$d")
  shared=0
  if [ "$u" != 0 ]; then who=$u
  elif [ $((0$a & 022)) -ne 0 ]; then
    if [ $((0$a & 01000)) -eq 0 ]; then who=65534; else shared=1; fi
  fi
done
IFS=' '
case $mode in
put)
  if [ "$who" != 0 ]; then exit 3; fi
  if [ -d "$path" ] && [ ! -L "$path" ]; then exit 5; fi
  chown 0:0 "$tmp/$file"
  chmod 644 "$tmp/$file"
  mv -T -f -- "$tmp/$file" "$path"
  rmdir -- "$tmp"
  ;;
get)
  if [ -L "$path" ]; then exit 5; fi
  if [ ! -e "$path" ]; then exit 4; fi
  if [ "$who" = 0 ]; then
    perl -e '
      use Fcntl; my ($p, $max, $shared) = @ARGV;
      sysopen(my $f, $p, O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or exit($!{ENOENT} ? 4 : $!{ELOOP} ? 5 : 1);
      my @s = stat($f) or exit 1;
      -f _ or exit 5;
      my $station = getpwnam("station");
      exit 6 if $s[4] != 0 && !(defined $station && $s[4] == $station);
      exit 6 if $s[3] != 1 || ($shared && $s[4] == 0 && !($s[2] & 4));
      fcntl($f, F_SETFL, fcntl($f, F_GETFL, 0) & ~O_NONBLOCK) or exit 1;
      binmode $f; binmode STDOUT;
      while ($max > 0) {
        my $n = sysread($f, my $chunk, $max < 65536 ? $max : 65536);
        defined $n or exit 1; last if $n == 0;
        print $chunk or exit 1; $max -= $n;
      }
      close STDOUT or exit 1;
    ' "$path" "$max" "$shared" > "$tmp/$file"
  else
    if [ ! -f "$path" ]; then exit 5; fi
    gid=$(getent passwd "$who" | cut -d: -f4)
    [ -n "$gid" ] || gid=65534
    setpriv --reuid="$who" --regid="$gid" --clear-groups -- head -c "$max" -- "$path" > "$tmp/$file"
  fi
  ;;
*) exit 2 ;;
esac
"#;

/// What a failed `docker` verb says: the verb, its status and its trimmed stderr.
pub(super) fn failure(verb: &str, output: &ExecOutput) -> String {
    match output.stderr.trim() {
        "" => format!("docker {verb} exited {}", output.status),
        stderr => format!("docker {verb} exited {}: {stderr}", output.status),
    }
}

/// Whether the first line of stderr is the Docker daemon's own error, saying one of `what`.
pub(super) fn daemon_says(output: &ExecOutput, what: &[&str]) -> bool {
    let first = output.stderr.trim_start().lines().next().unwrap_or("");
    first.starts_with("Error response from daemon:") && what.iter().any(|w| first.contains(w))
}

pub(super) fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// A container name as Docker takes it (`[A-Za-z0-9][A-Za-z0-9_.-]*`), which `docker` can never read as a flag.
pub(super) fn check_name(name: &str) -> Result<(), SandboxError> {
    let mut bytes = name.bytes();
    let good = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric()) && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if good { Ok(()) } else { Err(SandboxError::Failed(format!("not a container name: {name:?}"))) }
}

/// An image reference, which `docker` can never read as a flag.
fn check_image(image: &str) -> Result<(), SandboxError> {
    let bad = image.is_empty() || image.starts_with('-') || image.contains(|c: char| c.is_whitespace() || c.is_control());
    if bad { Err(SandboxError::Failed(format!("not an image name: {image:?}"))) } else { Ok(()) }
}

/// A label value: Kiln's own work item and caller names, refused rather than passed on if they hold anything else.
pub(super) fn label_value(what: &str, value: &str) -> Result<String, SandboxError> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        Ok(value.to_string())
    } else {
        Err(SandboxError::Failed(format!("the {what} cannot be a label: {value:?}")))
    }
}

/// Checks the spec and works out what `docker create` takes for it.
fn layout(spec: &SandboxSpec, default_image: &str) -> Result<Layout, SandboxError> {
    check_name(&spec.name)?;
    let role = match spec.caller.role {
        CallerRole::Gate => "gate",
        CallerRole::Station => "station",
    };
    let work_item = label_value("work item", spec.caller.work_item.as_deref().unwrap_or("none"))?;
    let caller = label_value("caller", &spec.caller.name)?;
    // `kiln.database` tells the network control, in any process, whether the container keeps its network in state None.
    let labels =
        [format!("kiln.role={role}"), format!("kiln.work_item={work_item}"), format!("kiln.caller={caller}"), format!("kiln.database={}", spec.database)];
    // `--memory` reads a number with an optional unit; `--memory 0` and `--cpus 0` would mean no ceiling at all.
    let digits = spec.memory.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.bytes().all(|b| b == b'0') || !spec.memory.is_ascii() {
        return Err(SandboxError::Failed(format!("not a memory size: {:?}", spec.memory)));
    }
    if spec.cpus == 0 {
        return Err(SandboxError::Failed("a sandbox needs at least one cpu".into()));
    }
    let image = spec.image.clone().unwrap_or_else(|| default_image.to_string());
    check_image(&image)?;
    let path = |what: &str, path: &std::path::Path| -> Result<String, SandboxError> {
        match path.to_str() {
            Some(text) if bind_path(text) && !text.trim_end_matches('/').is_empty() => Ok(text.to_string()),
            _ => Err(SandboxError::Failed(format!("{what} needs an absolute path without ':', ',', '\"' or '..': {}", path.display()))),
        }
    };
    let mut mounts = Vec::new();
    let clone_to = match worktree_common_dir(&spec.source_repo) {
        // A linked worktree is mounted read-only where `clone_worktree` clones it from, and the repository's git directory,
        // which its `.git` file names, read-only at its own path. Nothing in the container can write either.
        Some(common) => {
            let (work, common) = (path("the worktree", &spec.source_repo)?, path("the repository's git directory", &common)?);
            mounts.extend([(work, SOURCE_MOUNT.to_string()), (common.clone(), common)]);
            None
        }
        // A plain repository is mounted read-only at the same place and cloned from there to its own path.
        None => {
            let repo = path("the repository", &spec.source_repo)?;
            mounts.push((repo.clone(), SOURCE_MOUNT.to_string()));
            Some(repo)
        }
    };
    for (host, inside) in &spec.read_only_mounts {
        let host = path("a read-only mount", host)?;
        if !bind_path(inside) {
            return Err(SandboxError::Failed(format!("a read-only mount needs absolute paths without ':', ',', '\"' or '..': {host} -> {inside}")));
        }
        mounts.push((host, inside.clone()));
    }
    Ok(Layout { labels, memory: spec.memory.clone(), cpus: spec.cpus.to_string(), mounts, clone_to, image })
}

/// Whether `path` is a git work tree: it has a `.git` (a folder, or the file of a linked worktree). A `.git` that cannot
/// be looked at (other than not being there, or `path` being a file) counts as one, so that its remotes are asked for and
/// a git that cannot answer refuses the create.
fn is_work_tree(path: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(path.join(".git")) {
        Ok(_) => true,
        Err(e) => !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory),
    }
}

/// A path a `--mount` value can hold: absolute, without `..` or a control character that splits it, and none of the `,` and `"`
/// that separate and quote its fields (nor `:`, which separates them in Docker's short form).
fn bind_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains([':', '\n', '\0', ',', '"']) && !path.split('/').any(|part| part == "..")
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
    args.extend(log_limits(LOG_MAX_SIZE, LOG_MAX_FILES));
    // `--mount`, not `-v`: a source that is missing fails the create instead of becoming an empty directory.
    for (src, dst) in &layout.mounts {
        args.extend(["--mount".to_string(), format!("type=bind,src={src},dst={dst},readonly")]);
    }
    args.extend([layout.image.clone(), "sleep".to_string(), "infinity".to_string()]);
    args
}

/// The options that bound what Docker keeps of a container's output, which is without limit otherwise. They are the
/// `json-file` driver's, so it is named: the daemon's own default may be a driver that refuses them.
pub(super) fn log_limits(max_size: &str, max_files: &str) -> Vec<String> {
    strings(&["--log-driver", "json-file", "--log-opt", &format!("max-size={max_size}"), "--log-opt", &format!("max-file={max_files}")])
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
        /// The argument vector of each `env … git` call (a repository's remote URLs), kept out of `calls` and the log.
        git_calls: RefCell<Vec<Vec<String>>>,
        /// What `git config --get-regexp` answers: no remote at all unless a test says otherwise.
        remotes: RefCell<Result<ExecOutput, SandboxError>>,
        /// What it answers for a repository named here (its `-C` path), instead of `remotes`.
        remotes_of: RefCell<std::collections::HashMap<String, Result<ExecOutput, SandboxError>>>,
        /// The SQL each `psql` call was given on standard input, in order.
        sql: RefCell<Vec<String>>,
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
                git_calls: RefCell::default(),
                remotes: RefCell::new(out(1, "", "")),
                remotes_of: RefCell::default(),
                sql: RefCell::default(),
            }
        }
    }

    impl CommandRunner for &Fake {
        fn run_interruptible(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
            self.interruptible.borrow_mut().push(args[0].clone());
            self.run(program, args, stdin, timeout)
        }
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _timeout: Duration) -> Result<ExecOutput, SandboxError> {
            if program == "env" {
                self.git_calls.borrow_mut().push(args.to_vec());
                let repo = &args[args.iter().position(|a| a == "-C").expect("git -C <repo>") + 1];
                if let Some(answer) = self.remotes_of.borrow().get(repo) {
                    return answer.clone();
                }
                return self.remotes.borrow().clone();
            }
            assert_eq!(program, "docker");
            // Only the administrator's `psql` (`Db`) takes standard input: its SQL.
            if let Some(sql) = stdin {
                assert_eq!(args[..6], strings(&["exec", "-i", "-u", "postgres", "kiln-postgres", "psql"]), "{args:?}");
                self.sql.borrow_mut().push(sql.to_string());
            }
            self.calls.borrow_mut().push(args.to_vec());
            self.log.borrow_mut().push(format!("docker {}", args.join(" ")));
            if let Some(at) = args.iter().position(|a| a == "--env-file") {
                let path = PathBuf::from(&args[at + 1]);
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                self.env_files.borrow_mut().push((path.clone(), mode, std::fs::read_to_string(&path).unwrap()));
            }
            if args[0] == "cp" && args[1].starts_with('/') {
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
        fail_set: bool,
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
            if self.fail_set { Err(SandboxError::Failed("no proof".into())) } else { Ok(()) }
        }
        fn forget(&self, name: &str) {
            self.log.borrow_mut().push(format!("net forget {name}"));
        }
        fn work_item_tokens(&self, work_item: &str) -> Result<u64, String> {
            self.log.borrow_mut().push(format!("net tokens {work_item}"));
            if work_item == "WI-12" { Ok(1234) } else { Err("no proxy".into()) }
        }
    }

    fn docker<'a>(fake: &'a Fake, log: &Log) -> Docker<&'a Fake> {
        net_docker(fake, Net { log: Rc::clone(log), fail_prepare: false, fail_register: false, fail_set: false })
    }

    fn net_docker(fake: &Fake, net: Net) -> Docker<&Fake> {
        Docker::new(fake, Box::new(net), "kiln-toolchain:3".into())
    }

    /// The made-up database secret of the tests with a database.
    const DB_SECRET: &str = "made-up-db-secret";

    /// `docker` with the shared Postgres's administrator, over the same fake runner.
    fn db_docker<'a>(fake: &'a Fake, log: &Log) -> Docker<&'a Fake> {
        let db =
            crate::sandbox::db::Db::new(fake, crate::shared::source::SecretString::new(DB_SECRET.into()), crate::sandbox::db::DbLimits::new(20, 600).unwrap());
        docker(fake, log).with_db(db)
    }

    /// The log line of a `psql` call of the administrator.
    const PSQL: &str = "docker exec -i -u postgres kiln-postgres psql -X -q -At -v ON_ERROR_STOP=1 -v VERBOSITY=verbose -d postgres";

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
            database: false,
        }
    }

    /// `spec` of a sandbox that asks for a database.
    fn db_spec(source: &Path) -> SandboxSpec {
        SandboxSpec { database: true, ..spec(source) }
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
        "--log-driver",
        "json-file",
        "--log-opt",
        "max-size=10m",
        "--log-opt",
        "max-file=3",
    ];

    /// A bind mount as `create` passes it.
    fn bind(src: &str, dst: &str) -> [String; 2] {
        ["--mount".to_string(), format!("type=bind,src={src},dst={dst},readonly")]
    }

    /// The container-side directory `mktemp` answers with in the file transfer tests.
    const TMP: &str = "/tmp/kiln-xfer.AbC12345";

    fn mktemp() -> Result<ExecOutput, SandboxError> {
        out(0, &format!("{TMP}\n"), "")
    }

    fn create_head(name: &str, role: &str, work_item: &str, caller: &str, database: bool) -> Vec<String> {
        let mut args = strings(&["create", "--name", name]);
        let labels = [format!("kiln.role={role}"), format!("kiln.work_item={work_item}"), format!("kiln.caller={caller}"), format!("kiln.database={database}")];
        for label in labels {
            args.extend(["--label".to_string(), label]);
        }
        args.extend(strings(&["--network", "kiln-net-wi-12"]));
        args.extend(strings(HARDENING));
        args
    }

    #[test]
    fn create_runs_hardened_on_the_prepared_network_with_its_labels() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok()]);
        docker(&fake, &log).create(&spec(Path::new("/srv/repo"))).unwrap();
        let mut create = create_head("kiln-gate-1-a", "gate", "WI-12", "red", false);
        create.extend(bind("/srv/repo", SOURCE_MOUNT));
        create.extend(bind("/srv/main", "/opt/kiln/main"));
        create.extend(strings(&["kiln-toolchain:3", "sleep", "infinity"]));
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], create);
        assert_eq!(calls[1], strings(&["start", "kiln-gate-1-a"]));
        // A plain repository is mounted read-only and cloned, as root, at its own path: its objects and refs, not its
        // config, its untracked files or its hooks.
        assert_eq!(calls[2], strings(&["exec", "--user", "0", "kiln-gate-1-a", "git", "clone", "--quiet", "--no-local", SOURCE_MOUNT, "/srv/repo"]));
        assert_eq!(calls.len(), 3);
        // The network is prepared before the container exists; once it runs it is registered and given the spec's network.
        let log = log.borrow();
        assert_eq!(log[0], "net prepare kiln-gate-1-a red db=false");
        assert!(log[1].starts_with("docker create "));
        assert_eq!(log[4..], ["net register kiln-gate-1-a red", r#"net set kiln-gate-1-a Registries(["registry.npmjs.org"])"#]);
        assert_eq!(log.len(), 6);
        // Nothing that widens the container: no privilege, no host namespace, no socket, no `none` network, no `-v`.
        for arg in calls.iter().flatten() {
            assert!(!arg.contains("privileged") && !arg.contains("docker.sock") && !arg.contains("--device") && arg != "-v", "{arg}");
            for namespace in ["--pid", "--ipc", "--uts", "--userns", "--cgroupns"] {
                assert!(arg != namespace && !arg.starts_with(&format!("{namespace}=")), "{arg}");
            }
            assert!(arg != "host" && arg != "none", "{arg}");
        }
        assert_eq!(*fake.interruptible.borrow(), ["create", "start", "exec"]);
    }

    #[test]
    fn a_station_without_a_work_item_and_its_own_image_is_labelled_none() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok()]);
        let spec = SandboxSpec {
            name: "kiln-ideate-1-b".into(),
            network: Network::Provider,
            read_only_mounts: vec![],
            image: Some("kiln-toolchain:3".into()),
            caller: Caller::station(None, "ideate"),
            database: false,
            ..spec(Path::new("/srv/repo"))
        };
        docker(&fake, &log).create(&spec).unwrap();
        let mut create = create_head("kiln-ideate-1-b", "station", "none", "ideate", false);
        create.extend(bind("/srv/repo", SOURCE_MOUNT));
        create.extend(strings(&["kiln-toolchain:3", "sleep", "infinity"]));
        assert_eq!(fake.calls.borrow()[0], create);
        assert_eq!(log.borrow()[0], "net prepare kiln-ideate-1-b ideate db=false");
        assert_eq!(log.borrow().last().unwrap(), "net set kiln-ideate-1-b Provider");
    }

    #[test]
    fn a_worktree_is_mounted_read_only_with_its_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let work = crate::sandbox::runner_testkit::linked_worktree(dir.path());
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok()]);
        docker(&fake, &log).create(&spec(&work)).unwrap();
        let (work, common) = (work.to_string_lossy().into_owned(), format!("{}/main/.git", dir.path().display()));
        let mut create = create_head("kiln-gate-1-a", "gate", "WI-12", "red", false);
        create.extend(bind(&work, SOURCE_MOUNT));
        create.extend(bind(&common, &common));
        create.extend(bind("/srv/main", "/opt/kiln/main"));
        create.extend(strings(&["kiln-toolchain:3", "sleep", "infinity"]));
        // Nothing is cloned here: the setup steps clone the mount (`clone_worktree`).
        assert_eq!(*fake.calls.borrow(), [create, strings(&["start", "kiln-gate-1-a"])]);
        assert_eq!(log.borrow().last().unwrap(), r#"net set kiln-gate-1-a Registries(["registry.npmjs.org"])"#);
    }

    fn remote_listing(entries: &[(&str, &str)]) -> Result<ExecOutput, SandboxError> {
        out(0, &entries.iter().map(|(key, url)| format!("{key}\n{url}\0")).collect::<String>(), "")
    }

    #[test]
    fn a_source_whose_remote_url_carries_credentials_is_refused_before_anything_is_made() {
        for url in [
            "https://someone:made-up-token@example.test/o/r.git",
            "https://made-up-token@example.test/o/r.git",
            "ssh://someone:made-up-token@example.test/o/r.git",
            "someone:made-up-token@example.test:o/r.git",
        ] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![]);
            *fake.remotes.borrow_mut() = remote_listing(&[("remote.origin.url", "https://example.test/o/r.git"), ("remote.mirror.pushurl", url)]);
            let Err(SandboxError::Failed(why)) = docker(&fake, &log).create(&spec(Path::new("/srv/repo"))) else { panic!("{url} was not refused") };
            assert!(why.contains("remote.mirror.pushurl") && why.contains("/srv/repo"), "{why}");
            assert!(!why.contains("made-up-token") && !why.contains(url), "the error never repeats the URL: {why}");
            assert!(log.borrow().is_empty(), "no network, no container: {:?}", log.borrow());
            let git = strings(&[
                "-u",
                "GIT_CONFIG_PARAMETERS",
                "-u",
                "GIT_CONFIG_COUNT",
                "-u",
                "GIT_CONFIG",
                "-u",
                "GIT_DIR",
                "-u",
                "GIT_COMMON_DIR",
                "GIT_CONFIG_GLOBAL=/dev/null",
                "GIT_CONFIG_NOSYSTEM=1",
                "git",
                "-C",
                "/srv/repo",
                "config",
                "-z",
                "--get-regexp",
                r"^remote\..*\.(url|pushurl)$",
            ]);
            assert_eq!(*fake.git_calls.borrow(), [git], "the repository's own config and its worktree's, never the host user's");
        }
    }

    #[test]
    fn a_source_with_plain_remote_urls_or_none_is_used_and_one_git_cannot_read_is_refused() {
        let plain = remote_listing(&[
            ("remote.origin.url", "git@example.test:o/r.git"),
            ("remote.upstream.url", "https://example.test/o/r.git"),
            ("remote.local.url", "/srv/other@copy"),
            ("remote.file.url", "file:///srv/other"),
        ]);
        for remotes in [out(1, "", ""), plain] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![ok(), ok(), ok()]);
            *fake.remotes.borrow_mut() = remotes;
            docker(&fake, &log).create(&spec(Path::new("/srv/repo"))).unwrap();
        }
        for remotes in [out(128, "", "fatal: not a git repository"), out(1, "remote.x.url\n", ""), Err(SandboxError::TimedOut)] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![]);
            *fake.remotes.borrow_mut() = remotes;
            let Err(SandboxError::Failed(why)) = docker(&fake, &log).create(&spec(Path::new("/srv/repo"))) else { panic!("not refused") };
            assert!(why.contains("remote URLs of /srv/repo could not be read"), "{why}");
            assert!(log.borrow().is_empty());
        }
    }

    #[test]
    fn a_read_only_mount_that_is_a_git_work_tree_has_its_remotes_checked_too() {
        let dir = tempfile::tempdir().unwrap();
        let (main, plain) = (dir.path().join("main"), dir.path().join("tiles"));
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        let (main_text, plain_text) = (main.to_str().unwrap().to_string(), plain.to_str().unwrap().to_string());
        let with_mounts = SandboxSpec {
            read_only_mounts: vec![(plain.clone(), "/opt/kiln/tiles".into()), (main.clone(), "/opt/kiln/main".into())],
            ..spec(Path::new("/srv/repo"))
        };
        // The main checkout's remote carries a token: refused before anything is made, naming the main checkout.
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        fake.remotes_of.borrow_mut().insert(main_text.clone(), remote_listing(&[("remote.origin.url", "https://made-up-token@example.test/o/r.git")]));
        let Err(SandboxError::Failed(why)) = docker(&fake, &log).create(&with_mounts) else { panic!("not refused") };
        assert!(why.contains(&main_text) && why.contains("remote.origin.url") && !why.contains("made-up-token"), "{why}");
        assert!(log.borrow().is_empty(), "no network, no container: {:?}", log.borrow());
        // The source and the work tree are asked; the folder that is not one is not.
        let asked: Vec<String> = fake.git_calls.borrow().iter().map(|a| a[a.iter().position(|x| x == "-C").unwrap() + 1].clone()).collect();
        assert_eq!(asked, ["/srv/repo".to_string(), main_text.clone()]);
        assert!(!asked.contains(&plain_text));
        // With plain remotes the sandbox is made.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok()]);
        fake.remotes_of.borrow_mut().insert(main_text.clone(), remote_listing(&[("remote.origin.url", "git@example.test:o/r.git")]));
        docker(&fake, &log).create(&with_mounts).unwrap();
    }

    #[test]
    fn a_work_tree_is_a_folder_with_a_git_folder_or_a_git_file() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, linked, file) = (dir.path().join("plain"), dir.path().join("linked"), dir.path().join("file"));
        std::fs::create_dir_all(dir.path().join("main/.git")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: /srv/main/.git/worktrees/x\n").unwrap();
        std::fs::write(&file, "not a folder").unwrap();
        assert!(is_work_tree(&dir.path().join("main")));
        assert!(is_work_tree(&linked), "a linked worktree's .git is a file");
        assert!(!is_work_tree(&plain));
        assert!(!is_work_tree(&file), "a file mount is no work tree");
        assert!(!is_work_tree(&dir.path().join("missing")));
    }

    #[test]
    fn a_remote_url_in_the_worktree_config_is_checked_too() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        host_git(&repo, &["config", "remote.origin.url", "git@example.test:o/r.git"]);
        let docker = Docker::new(crate::sandbox::Process, Box::new(LiveNet("unused-net".into())), "kiln-toolchain:3".into());
        docker.check_remotes(&repo).unwrap();
        // `extensions.worktreeConfig`: `.git/config.worktree` is read by git and mounted with the rest.
        host_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        host_git(&repo, &["config", "--worktree", "remote.mirror.url", "https://made-up-token@example.test/o/r.git"]);
        let Err(SandboxError::Failed(why)) = docker.check_remotes(&repo) else { panic!("not refused") };
        assert!(why.contains("remote.mirror.url") && !why.contains("made-up-token"), "{why}");
    }

    #[test]
    fn a_remote_url_in_an_included_config_is_checked_too() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        let included = dir.path().join("included.gitconfig");
        std::fs::write(&included, "[remote \"extra\"]\n\turl = https://made-up-token@example.test/o/r.git\n").unwrap();
        host_git(&repo, &["config", "include.path", included.to_str().unwrap()]);
        let docker = Docker::new(crate::sandbox::Process, Box::new(LiveNet("unused-net".into())), "kiln-toolchain:3".into());
        let Err(SandboxError::Failed(why)) = docker.check_remotes(&repo) else { panic!("not refused") };
        assert!(why.contains("remote.extra.url") && !why.contains("made-up-token"), "{why}");
    }

    /// Runs what it is given on the host with one more environment variable, as if Kiln had been started with it.
    struct WithEnv(String);

    impl CommandRunner for WithEnv {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
            let mut all = strings(&[&self.0, program]);
            all.extend(args.iter().cloned());
            crate::sandbox::Process.run("env", &all, stdin, timeout)
        }
    }

    #[test]
    fn a_remote_url_is_checked_whatever_git_variable_kiln_was_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, other) = (dir.path().join("repo"), dir.path().join("other"));
        for (at, url) in [(&repo, "https://made-up-token@example.test/o/r.git"), (&other, "git@example.test:o/r.git")] {
            std::fs::create_dir_all(at).unwrap();
            host_git(at, &["init", "-q", "-b", "main"]);
            host_git(at, &["config", "remote.origin.url", url]);
        }
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        let other_git = other.join(".git").display().to_string();
        // Each makes `git config` read something other than the repository's own config.
        for variable in [format!("GIT_CONFIG={}", empty.display()), format!("GIT_DIR={other_git}"), format!("GIT_COMMON_DIR={other_git}")] {
            let docker = Docker::new(WithEnv(variable.clone()), Box::new(LiveNet("unused-net".into())), "kiln-toolchain:3".into());
            let checked = docker.check_remotes(&repo);
            assert!(matches!(&checked, Err(SandboxError::Failed(why)) if why.contains("remote.origin.url")), "{variable}: {checked:?}");
        }
    }

    #[test]
    fn credentials_are_looked_for_in_a_urls_user_part() {
        for url in [
            "https://u:p@example.test/r",
            "https://token@example.test",
            "https://:made-up-token@example.test/r",
            "HTTPS://u@example.test/r",
            "http://u@example.test:8080/r",
            "git://u@example.test/r",
            "ftp://u@example.test/r",
            "ssh://u:p@example.test/r",
            "git+ssh://u:p@example.test/r",
            "ssh+git://:p@example.test/r",
            "u:p@example.test:r",
            // Not a scheme before `://`: the scp rule, which finds the password.
            "u:p@example.test:a://b",
            "u:p@example.test:/x?y=z://w",
            // A password hidden by percent-encoding.
            "ssh://git%3Amade-up-token@example.test/r",
            "git+ssh://git%3amade-up-token@example.test/r",
            // A valid scheme that is not SSH: no user name either.
            "svn+ssh.v2://git@example.test/r",
        ] {
            assert!(remote_carries_credentials(url), "{url}");
        }
        for url in [
            "git@example.test:o/r.git",
            "ssh://git@example.test/o/r.git",
            "SSH://git@example.test:2222/o/r.git",
            "git+ssh://git@example.test/o/r.git",
            "ssh+git://git@example.test/o/r.git",
            "https://example.test/o/r.git",
            "https://example.test/a@b",
            "/srv/a@b",
            "file:///srv/a@b",
            "example.test:r",
            "/srv/a://b",
            "git@example.test:a://b",
            // Not a scheme, so not a URL: an scp-like user name alone is no credential.
            "1ssh://git@example.test:r",
            "://git@example.test:r",
            "",
        ] {
            assert!(!remote_carries_credentials(url), "{url}");
        }
    }

    #[test]
    fn an_images_id_is_dockers_own() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(0, "sha256:abc\n", ""), out(1, "", "Error response from daemon: No such image: x")]);
        let docker = DockerCli(&fake);
        assert_eq!(ImageStore::id(&docker, "kiln-toolchain:3").unwrap(), "sha256:abc");
        assert!(ImageStore::id(&docker, "x").is_err());
        assert_eq!(log.borrow()[0], "docker image inspect --format {{.Id}} kiln-toolchain:3");
    }

    #[test]
    fn an_image_is_listed_by_its_repository_and_tag() {
        let log = Log::default();
        let listed = "kiln-warm:a\nkiln-warm:b\nkiln-warm:<none>\n";
        let fake = Fake::new(&log, vec![out(0, "kiln-warm:a\n", ""), ok(), out(0, listed, ""), out(1, "", "no daemon")]);
        let docker = DockerCli(&fake);
        assert!(docker.exists("kiln-warm:a").unwrap());
        assert!(!docker.exists("kiln-warm:c").unwrap());
        assert_eq!(docker.tagged("kiln-warm").unwrap(), ["kiln-warm:a", "kiln-warm:b"]);
        assert!(docker.exists("kiln-warm:a").is_err(), "a daemon that cannot answer does not say there is none");
        assert_eq!(log.borrow()[0], "docker images --format {{.Repository}}:{{.Tag}} kiln-warm:a");
        assert_eq!(log.borrow()[2], "docker images --format {{.Repository}}:{{.Tag}} kiln-warm");
    }

    #[test]
    fn a_commit_is_not_cut_short_by_an_interrupt() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(0, "sha256:abc\n", ""), out(1, "", "no space")]);
        let docker = DockerCli(&fake);
        docker.commit("kiln-warm-1-a", "kiln-warm:a").unwrap();
        assert!(matches!(docker.commit("kiln-warm-1-a", "kiln-warm:a"), Err(SandboxError::Failed(why)) if why.contains("no space")));
        assert_eq!(log.borrow()[0], "docker commit kiln-warm-1-a kiln-warm:a");
        assert!(fake.interruptible.borrow().is_empty());
    }

    #[test]
    fn an_image_that_is_already_gone_is_removed() {
        let log = Log::default();
        let gone = out(1, "", "Error response from daemon: No such image: kiln-warm:a");
        let used = out(1, "", "Error response from daemon: conflict: unable to remove repository reference");
        let fake = Fake::new(&log, vec![ok(), gone, used]);
        let docker = DockerCli(&fake);
        docker.remove_image("kiln-warm:a").unwrap();
        docker.remove_image("kiln-warm:a").unwrap();
        assert!(docker.remove_image("kiln-warm:a").is_err(), "one in use is kept, and said");
        assert_eq!(log.borrow()[0], "docker image rm kiln-warm:a");
    }

    #[test]
    fn what_docker_would_read_as_a_flag_is_no_image() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let docker = DockerCli(&fake);
        for bad in ["", "-f", "a b"] {
            assert!(ImageStore::id(&docker, bad).is_err() && docker.exists(bad).is_err() && docker.tagged(bad).is_err());
            assert!(docker.remove_image(bad).is_err() && docker.commit("kiln-warm-1-a", bad).is_err());
        }
        assert!(docker.commit("-a", "kiln-warm:a").is_err());
        assert!(log.borrow().is_empty());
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
            SandboxSpec { memory: "0".into(), ..base.clone() },
            SandboxSpec { memory: "0m".into(), ..base.clone() },
            SandboxSpec { memory: "00g".into(), ..base.clone() },
            SandboxSpec { source_repo: "/srv/a,b".into(), ..base.clone() },
            SandboxSpec { source_repo: "/srv/a\"b".into(), ..base.clone() },
            SandboxSpec { read_only_mounts: vec![("/h".into(), "/in,readonly=false".into())], ..base.clone() },
            SandboxSpec { read_only_mounts: vec![("/h,x".into(), "/in".into())], ..base.clone() },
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
        let tail = [rm.to_string(), "net forget kiln-gate-1-a".to_string()];
        // The network cannot be prepared: no container is made.
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let net = Net { log: Rc::clone(&log), fail_prepare: true, fail_register: false, fail_set: false };
        assert_eq!(net_docker(&fake, net).create(&spec(Path::new("/srv/repo"))), Err(SandboxError::Failed("no network".into())));
        assert_eq!(*log.borrow(), ["net prepare kiln-gate-1-a red db=false", "net forget kiln-gate-1-a"]);
        // create, start or the clone fails, or the run is interrupted: the container goes, and so does its network's state.
        for at in 0..3 {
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
                assert_eq!(log[log.len() - 2..], tail, "{at}");
                assert!(!log.iter().any(|l| l.starts_with("net register")));
            }
        }
        // The registration fails, or the spec's network cannot be set (its proof fails).
        for (fail_register, fail_set, why) in [(true, false, "no proxy"), (false, true, "no proof")] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok()]);
            let net = Net { log: Rc::clone(&log), fail_prepare: false, fail_register, fail_set };
            assert_eq!(net_docker(&fake, net).create(&spec(Path::new("/srv/repo"))), Err(SandboxError::Failed(why.into())));
            let log = log.borrow();
            assert_eq!(log[log.len() - 2..], tail, "{why}");
            assert_eq!(log.iter().any(|l| l.starts_with("net set")), fail_set, "{why}");
        }
    }

    #[test]
    fn docker_create_makes_and_remove_drops_the_database() {
        use crate::sandbox::db::{database_name, role_name, role_password};
        let (role, database) = (role_name("WI-12").unwrap(), database_name("kiln-gate-1-a").unwrap());
        let log = Log::default();
        // The role, the database, then the container (create, start, clone); then its removal and the drop.
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok(), ok(), ok(), ok(), ok()]);
        let docker = db_docker(&fake, &log);
        docker.create(&db_spec(Path::new("/srv/repo"))).unwrap();
        {
            let log = log.borrow();
            // The database exists before the container: the role first, then the database it owns, then the network.
            assert_eq!(log[..3], [PSQL.to_string(), PSQL.to_string(), "net prepare kiln-gate-1-a red db=true".to_string()]);
            let sql = fake.sql.borrow();
            assert!(sql[0].contains(&format!("CREATE ROLE \"{role}\"")), "{}", sql[0]);
            assert!(sql[1].starts_with(&format!("CREATE DATABASE \"{database}\" OWNER \"{role}\"")), "{}", sql[1]);
            // The container says so, for the network control in any process: it keeps its network in state None.
            assert!(log[3].starts_with("docker create ") && log[3].contains(" --label kiln.database=true "), "{}", log[3]);
        }
        let password = role_password(&crate::shared::source::SecretString::new(DB_SECRET.into()), "WI-12");
        let url = format!("postgres://{role}:{password}@kiln-postgres:5432/{database}");
        assert_eq!(docker.database_url("kiln-gate-1-a"), Ok(url));
        assert_eq!(docker.database_url("kiln-gate-2-b"), Err(SandboxError::Failed("no database".into())), "only a sandbox it made has one");
        // The password and the secret are never in an argument vector, and only the verifier goes to Postgres.
        for line in log.borrow().iter().chain(fake.sql.borrow().iter()) {
            assert!(!line.contains(&password) && !line.contains(DB_SECRET), "{line}");
        }

        docker.remove("kiln-gate-1-a").unwrap();
        let log = log.borrow();
        // The container goes first, then the database.
        let tail = ["docker rm --force kiln-gate-1-a".to_string(), "net forget kiln-gate-1-a".to_string(), PSQL.to_string(), PSQL.to_string()];
        assert_eq!(log[log.len() - 4..], tail);
        assert_eq!(fake.sql.borrow().last().unwrap(), &format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE);\n"));
        assert_eq!(docker.database_url("kiln-gate-1-a"), Err(SandboxError::Failed("no database".into())));
    }

    #[test]
    fn a_failed_create_drops_the_database_it_made_and_a_failed_drop_still_removes() {
        // The container cannot start: it goes, its network's state goes, then its database.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), out(1, "", "boom"), ok(), ok(), ok()]);
        let docker = db_docker(&fake, &log);
        assert!(docker.create(&db_spec(Path::new("/srv/repo"))).is_err());
        let tail = ["docker rm --force kiln-gate-1-a".to_string(), "net forget kiln-gate-1-a".to_string(), PSQL.to_string(), PSQL.to_string()];
        assert_eq!(log.borrow()[log.borrow().len() - 4..], tail);
        assert!(fake.sql.borrow().last().unwrap().starts_with("DROP DATABASE IF EXISTS"));
        assert!(docker.database_url("kiln-gate-1-a").is_err());
        // The database cannot be made: no network, no container.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), out(1, "", "psql:<stdin>:1: ERROR:  53100: could not extend file\n")]);
        let refused = db_docker(&fake, &log).create(&db_spec(Path::new("/srv/repo")));
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("database") && m.contains("53100")), "{refused:?}");
        assert_eq!(*log.borrow(), [PSQL, PSQL]);
        // The network cannot be prepared: the database made for it goes.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok(), ok()]);
        let net = Net { log: Rc::clone(&log), fail_prepare: true, fail_register: false, fail_set: false };
        let db =
            crate::sandbox::db::Db::new(&fake, crate::shared::source::SecretString::new(DB_SECRET.into()), crate::sandbox::db::DbLimits::new(20, 600).unwrap());
        assert!(net_docker(&fake, net).with_db(db).create(&db_spec(Path::new("/srv/repo"))).is_err());
        assert_eq!(*log.borrow(), [PSQL, PSQL, "net prepare kiln-gate-1-a red db=true", "net forget kiln-gate-1-a", PSQL, PSQL]);
        assert!(fake.sql.borrow().last().unwrap().starts_with("DROP DATABASE IF EXISTS"));
        // A container that is still there keeps its database.
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(1, "", "Error response from daemon: removal in progress"), out(0, "kiln-gate-1-a\n", "")]);
        assert!(db_docker(&fake, &log).remove("kiln-gate-1-a").is_err());
        assert!(!log.borrow().iter().any(|l| l.contains("psql")), "{:?}", log.borrow());
        // A drop that fails is told, and the container's removal still counts.
        let log = Log::default();
        let gone = || out(1, "", "Error response from daemon: No such container: kiln-postgres\n");
        let fake = Fake::new(&log, vec![ok(), gone(), gone()]);
        assert_eq!(db_docker(&fake, &log).remove("kiln-gate-1-a"), Ok(()));
        assert_eq!(*log.borrow(), ["docker rm --force kiln-gate-1-a", "net forget kiln-gate-1-a", PSQL, PSQL]);
    }

    #[test]
    fn a_database_spec_without_a_work_item_is_refused() {
        let no_work_item = SandboxSpec { caller: Caller::station(None, "implement"), ..db_spec(Path::new("/srv/repo")) };
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let refused = db_docker(&fake, &log).create(&no_work_item);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("work item")), "{refused:?}");
        assert!(log.borrow().is_empty() && fake.git_calls.borrow().is_empty(), "nothing is made or asked: {:?}", log.borrow());
        // Nor is one made without the shared Postgres's administrator: fail closed.
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let refused = docker(&fake, &log).create(&db_spec(Path::new("/srv/repo")));
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("database")), "{refused:?}");
        assert!(log.borrow().is_empty());
        // A sandbox without a database touches no database, made or removed.
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(), ok(), ok()]);
        let plain = SandboxSpec { database: false, caller: Caller::station(None, "ideate"), ..db_spec(Path::new("/srv/repo")) };
        docker(&fake, &log).create(&plain).unwrap();
        assert!(!log.borrow().iter().any(|l| l.contains("psql")));
    }

    #[test]
    fn two_sandboxes_of_one_work_item_get_two_databases_of_its_role() {
        use crate::sandbox::db::{database_name, role_name};
        let log = Log::default();
        let fake = Fake::new(&log, vec![ok(); 10]);
        let docker = db_docker(&fake, &log);
        docker.create(&db_spec(Path::new("/srv/repo"))).unwrap();
        docker.create(&SandboxSpec { name: "kiln-gate-2-b".into(), caller: Caller::gate("WI-12", "green"), ..db_spec(Path::new("/srv/repo")) }).unwrap();
        let (a, b) = (docker.database_url("kiln-gate-1-a").unwrap(), docker.database_url("kiln-gate-2-b").unwrap());
        let role = role_name("WI-12").unwrap();
        assert!(a.starts_with(&format!("postgres://{role}:")) && b.starts_with(&format!("postgres://{role}:")));
        assert!(a.ends_with(&database_name("kiln-gate-1-a").unwrap()) && b.ends_with(&database_name("kiln-gate-2-b").unwrap()));
        assert_ne!(a, b);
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

    /// The lines a watched exec handed over.
    #[derive(Default)]
    struct Lines(Vec<String>);

    impl Watch for Lines {
        fn line(&mut self, line: &str) {
            self.0.push(line.to_string());
        }
        fn tick(&mut self) {}
    }

    #[test]
    fn a_watched_exec_has_the_same_arguments_as_exec() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(0, "a\nb\n", ""), out(0, "a\nb\n", "")]);
        let docker = docker(&fake, &log);
        let env = [("A".to_string(), "1".to_string())];
        let argv = strings(&["claude", "-p"]);
        let timeout = Duration::from_secs(5);
        let plain = docker.exec("n", ExecUser::Uid(2001), &env, Some("/work/repo"), &argv, timeout).unwrap();
        let mut seen = Lines::default();
        let watched = docker.exec_watched("n", ExecUser::Uid(2001), &env, Some("/work/repo"), &argv, timeout, &mut seen).unwrap();
        assert_eq!(plain, watched);
        assert_eq!(seen.0, ["a", "b"]);
        let files = fake.env_files.borrow();
        let calls = fake.calls.borrow();
        // Only the environment file's own path differs, and the watched one is removed too.
        let without_path = |call: &[String], at: usize| call.iter().map(|arg| arg.replace(&*files[at].0.to_string_lossy(), "ENV")).collect::<Vec<_>>();
        assert_eq!(without_path(&calls[0], 0), without_path(&calls[1], 1));
        assert_eq!((files[1].1, files[1].2.as_str()), (0o600, "A=1\n"));
        assert!(!files[1].0.exists());
        assert_eq!(*fake.interruptible.borrow(), ["exec", "exec"]);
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
    fn a_watched_exec_of_a_missing_container_is_not_found() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(1, "", "Error response from daemon: No such container: n\n")]);
        let mut seen = Lines::default();
        let got = docker(&fake, &log).exec_watched("n", ExecUser::Root, &[], None, &strings(&["x"]), Duration::from_secs(1), &mut seen);
        assert_eq!(got, Err(SandboxError::NotFound));
        assert!(seen.0.is_empty());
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
    fn a_work_items_tokens_are_read_through_the_network_control_and_a_failure_is_an_error() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![]);
        let docker = docker(&fake, &log);
        assert_eq!(docker.work_item_tokens("WI-12"), Ok(1234));
        assert_eq!(docker.work_item_tokens("WI-13"), Err("no proxy".to_string()));
        assert_eq!(*log.borrow(), ["net tokens WI-12", "net tokens WI-13"]);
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
        // Only what `create` labelled: `kiln-proxy`, `kiln-opa` and `kiln-postgres` have the prefix too, and a sweep removes
        // what this lists.
        assert_eq!(fake.calls.borrow()[0], strings(&["ps", "-a", "--filter", "name=^kiln-", "--filter", "label=kiln.role", "--format", "{{.Names}}"]));
        // A prefix the filter would read as more than a prefix is refused.
        for bad in ["kiln-(", "a b", "-x", "k*"] {
            assert!(matches!(docker.list_named(bad), Err(SandboxError::Failed(_))), "{bad}");
        }
        assert_eq!(fake.calls.borrow().len(), 3);
    }

    #[test]
    fn the_proxys_image_does_not_carry_the_label_of_a_sandbox() {
        // A container has its image's labels too: with `kiln.role` the proxy would be listed as a sandbox.
        let instructions = include_str!("../../sandbox/proxy.Dockerfile").lines().filter(|l| !l.starts_with('#'));
        assert_eq!(instructions.filter(|l| l.contains("kiln.role")).collect::<Vec<_>>(), Vec::<&str>::new());
    }

    #[test]
    fn put_file_stages_in_a_root_only_directory_and_moves_it_into_place_as_root() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![mktemp(), ok(), ok(), mktemp(), out(1, "", "Error response from daemon: no space"), ok()]);
        let docker = docker(&fake, &log);
        let secret = b"SECRET-TOKEN-0451";
        docker.put_file("n", "/tmp/gate-in/faults.json", secret).unwrap();
        let calls = fake.calls.borrow().clone();
        let uploads = fake.uploads.borrow().clone();
        let (host, mode, bytes) = &uploads[0];
        assert_eq!(calls[0], strings(&["exec", "--user", "0", "n", "mktemp", "-d", "/tmp/kiln-xfer.XXXXXXXX"]));
        assert_eq!(calls[1], vec!["cp".to_string(), host.to_string_lossy().into_owned(), format!("n:{TMP}/payload")]);
        assert_eq!(calls[2], strings(&["exec", "--user", "0", "n", "sh", "-c", TRANSFER_SCRIPT, "sh", "put", TMP, "payload", "/tmp/gate-in/faults.json"]));
        assert_eq!((*mode, bytes.as_slice()), (0o644, &secret[..]));
        assert!(!host.exists() && !host.parent().unwrap().exists());
        // The staging name is fixed, never the caller's; a failed copy is Failed, without the content, and the directory goes.
        assert!(!calls[1][1].contains("faults"));
        let error = docker.put_file("n", "/tmp/x", secret).unwrap_err();
        assert_eq!(error, SandboxError::Failed("docker cp exited 1: Error response from daemon: no space".into()));
        assert_eq!(fake.calls.borrow()[5], strings(&["exec", "--user", "0", "n", "rm", "-rf", "--", TMP]));
        assert!(!format!("{error:?}").contains("SECRET") && fake.calls.borrow().iter().flatten().all(|a| !a.contains("SECRET")));
        assert!(fake.uploads.borrow().iter().all(|(host, _, _)| !host.exists()));
        assert!(fake.interruptible.borrow().is_empty());
    }

    #[test]
    fn put_file_refuses_a_destination_it_cannot_place_safely() {
        // 3: a directory on the way is a link, or others can change it; 4: the directory is missing; 5: the destination is a directory.
        for (status, says) in [(3, "a link or not root's alone"), (4, "does not exist"), (5, "is a directory"), (1, "exited 1")] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![mktemp(), ok(), out(status, "", ""), ok()]);
            let refused = docker(&fake, &log).put_file("n", "/tmp/x/f", b"1");
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains(says)), "{status}: {refused:?}");
            assert_eq!(fake.calls.borrow()[3], strings(&["exec", "--user", "0", "n", "rm", "-rf", "--", TMP]), "{status}");
        }
        // An answer from mktemp that is not a fresh directory of ours is refused before anything is copied.
        for answer in ["/etc\n", "/tmp/kiln-xfer.AbC12345/../x\n", "", "/tmp/kiln-xfer.AbC1234\n"] {
            let log = Log::default();
            let fake = Fake::new(&log, vec![out(0, answer, "")]);
            assert!(matches!(docker(&fake, &log).put_file("n", "/tmp/x/f", b"1"), Err(SandboxError::Failed(_))), "{answer:?}");
            assert_eq!(fake.calls.borrow().len(), 1);
        }
        // A container that is not there is a failed upload, not a missing file.
        let log = Log::default();
        let fake = Fake::new(&log, vec![out(1, "", "Error response from daemon: No such container: n")]);
        assert!(matches!(docker(&fake, &log).put_file("n", "/tmp/x/f", b"1"), Err(SandboxError::Failed(_))));
    }

    #[test]
    fn get_file_refuses_more_than_max() {
        let log = Log::default();
        let fake = Fake::new(&log, vec![mktemp(), ok(), ok(), ok(), mktemp(), ok(), ok(), ok()]);
        fake.files.borrow_mut().insert(format!("{TMP}/payload"), b"0123456789".to_vec());
        let docker = docker(&fake, &log);
        assert_eq!(docker.get_file("n", "/work/out.bundle", 10), Ok(b"0123456789".to_vec()));
        let refused = docker.get_file("n", "/work/out.bundle", 9);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("too large") && m.contains('9')), "{refused:?}");
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], strings(&["exec", "--user", "0", "n", "mktemp", "-d", "/tmp/kiln-xfer.XXXXXXXX"]));
        // Read in the container as whoever controls the way to the file, at most one byte over the limit.
        assert_eq!(calls[1], strings(&["exec", "--user", "0", "n", "sh", "-c", TRANSFER_SCRIPT, "sh", "get", TMP, "payload", "/work/out.bundle", "11"]));
        assert_eq!(calls[2][..2], strings(&["cp", &format!("n:{TMP}/payload")]));
        assert_eq!(calls[3], strings(&["exec", "--user", "0", "n", "rm", "-rf", "--", TMP]));
        assert_eq!(calls[5].last().unwrap(), "10");
        for call in [&calls[2], &calls[6]] {
            let host = Path::new(&call[2]);
            assert!(!host.exists() && !host.parent().unwrap().exists(), "{host:?} was left behind");
        }
    }

    #[test]
    fn get_file_of_a_missing_file_is_not_found_and_nothing_else_is() {
        let run = |answers: Vec<Result<ExecOutput, SandboxError>>| {
            let log = Log::default();
            let fake = Fake::new(&log, answers);
            let got = docker(&fake, &log).get_file("n", "/work/none", 10);
            (got, fake.calls.borrow().clone())
        };
        let rm = strings(&["exec", "--user", "0", "n", "rm", "-rf", "--", TMP]);
        let (got, calls) = run(vec![mktemp(), out(4, "", ""), ok()]);
        assert_eq!(got, Err(SandboxError::NotFound));
        assert_eq!(calls.last().unwrap(), &rm);
        // 6: root would be reading a file the user could have planted (another hard link, or root's in a shared directory).
        for (status, says) in [(3, "link"), (5, "not a regular file"), (6, "other hard links, or"), (1, "exited 1")] {
            let (got, calls) = run(vec![mktemp(), out(status, "", ""), ok()]);
            assert!(matches!(&got, Err(SandboxError::Failed(m)) if m.contains(says)), "{status}: {got:?}");
            assert_eq!(calls.last().unwrap(), &rm);
        }
        let (got, calls) = run(vec![mktemp(), ok(), out(1, "", "Error response from daemon: No such container: n\n"), ok()]);
        assert!(matches!(got, Err(SandboxError::Failed(_))));
        assert_eq!(calls.last().unwrap(), &rm);
        // A container that is not there is Failed, not a missing file.
        let (got, _) = run(vec![out(1, "", "Error response from daemon: No such container: n\n")]);
        assert!(matches!(got, Err(SandboxError::Failed(_))), "{got:?}");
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
        fn work_item_tokens(&self, _work_item: &str) -> Result<u64, String> {
            Ok(0)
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
        Docker::new(crate::sandbox::Process, Box::new(LiveNet(format!("{name}-net"))), "kiln-toolchain:3".into())
    }

    /// Needs Docker and the local image `kiln-toolchain:3`:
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
        // What a clone must not bring: the remote's address, a credential helper, untracked and ignored files. (An address that carries
        // a credential is refused before anything is made: `a_source_whose_remote_url_carries_credentials_is_refused_before_anything_is_made`.)
        host_git(&repo, &["remote", "add", "origin", "https://example.invalid/o/r.git"]);
        host_git(&repo, &["config", "credential.helper", "store"]);
        host_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        host_git(&repo, &["branch", "side"]);
        std::fs::write(repo.join("untracked.env"), "SECRET=1\n").unwrap();
        let name = format!("live-docker-{}", std::process::id());
        let docker = live_docker(&name);
        docker.create(&live_spec(&name, &repo, vec![(main.clone(), "/opt/kiln/main".into())])).unwrap();
        let run = |user: ExecUser, env: &[(String, String)], argv: &[&str]| {
            let out = docker.exec(&name, user, env, None, &strings(argv), Duration::from_secs(120)).unwrap();
            println!("[{user:?}] {} -> {} {}{}", argv.join(" "), out.status, out.stdout, out.stderr);
            out
        };
        let at = repo.to_string_lossy().into_owned();
        // The clone is at its own path, root's, at the host's commit, with the host's local branches as `origin/*`, its
        // origin the read-only mount, and none of the host's config or untracked files.
        assert_eq!(run(ExecUser::Root, &[], &["id", "-u"]).stdout.trim(), "0");
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%u:%g", &at, &format!("{at}/a.txt"), &format!("{at}/.git/HEAD")]).stdout, "0:0\n0:0\n0:0\n");
        assert_eq!(run(ExecUser::Root, &[], &["git", "-C", &at, "rev-parse", "HEAD"]).stdout.trim(), head);
        let refs = run(ExecUser::Root, &[], &["git", "-C", &at, "for-each-ref", "--format=%(refname)"]).stdout;
        assert_eq!(refs, "refs/heads/main\nrefs/remotes/origin/HEAD\nrefs/remotes/origin/main\nrefs/remotes/origin/side\n");
        assert_eq!(run(ExecUser::Root, &[], &["git", "-C", &at, "remote", "get-url", "origin"]).stdout.trim(), SOURCE_MOUNT);
        let config = run(ExecUser::Root, &[], &["git", "-C", &at, "config", "--local", "--list"]).stdout;
        assert!(!config.contains("example.invalid") && !config.contains("credential"), "{config}");
        assert_ne!(run(ExecUser::Root, &[], &["test", "-e", &format!("{at}/untracked.env")]).status, 0);
        assert_ne!(run(ExecUser::Root, &[], &["touch", "/opt/kiln/main/probe"]).status, 0, "the mount is read-only");
        // Root has the five capabilities and no more; the restricted user has none.
        assert_eq!(run(ExecUser::Root, &[], &["grep", "CapEff", "/proc/self/status"]).stdout.split_whitespace().last(), Some("00000000000000cb"));
        assert_eq!(run(ExecUser::Root, &[], &["useradd", "-u", "2001", "-M", "station"]).status, 0);
        assert_eq!(run(ExecUser::Uid(2001), &[], &["id", "-u"]).stdout.trim(), "2001");
        assert_eq!(run(ExecUser::Uid(2001), &[], &["grep", "CapEff", "/proc/self/status"]).stdout.split_whitespace().last(), Some("0000000000000000"));
        let env = [("KILN_LIVE".to_string(), "one two 'three'".to_string())];
        assert_eq!(run(ExecUser::Uid(2001), &env, &["sh", "-c", "printf %s \"$KILN_LIVE\""]).stdout, "one two 'three'");
        // A link or a directory the restricted user plants cannot send Kiln's root write or read anywhere else.
        assert_eq!(run(ExecUser::Root, &[], &["sh", "-c", "echo ROOT-ONLY > /root/secret && chmod 600 /root/secret"]).status, 0);
        let plant = "mkdir -p /tmp/x && ln -s /etc/kiln-test /tmp/x/f && ln -s /etc /tmp/x/e && ln -s /root /tmp/x/d \
                     && ln -s /root/secret /tmp/x/s && ln -s /etc/kiln-test3 /tmp/kiln-new && echo mine > /tmp/x/own && chmod 600 /tmp/x/own";
        assert_eq!(run(ExecUser::Uid(2001), &[], &["sh", "-c", plant]).status, 0);
        for dest in ["/tmp/x/f", "/tmp/x/e/kiln-test2", "/tmp/x/new"] {
            let refused = docker.put_file(&name, dest, b"planted");
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("not root's alone")), "{dest}: {refused:?}");
        }
        // In the sticky /tmp the user's link at the destination is replaced, never followed.
        docker.put_file(&name, "/tmp/kiln-new", b"placed").unwrap();
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%F %u:%g %a", "/tmp/kiln-new"]).stdout.trim(), "regular file 0:0 644");
        assert_ne!(run(ExecUser::Root, &[], &["sh", "-c", "ls /etc/kiln-test /etc/kiln-test2 /etc/kiln-test3"]).status, 0, "nothing landed in /etc");
        assert!(matches!(docker.get_file(&name, "/tmp/x/d/secret", 100), Err(SandboxError::Failed(m)) if m.contains("link")));
        assert!(matches!(docker.get_file(&name, "/tmp/x/s", 100), Err(SandboxError::Failed(m)) if m.contains("not a regular file")));
        // What the user may read, Kiln reads: its own 0600 file in its own directory, read with its rights.
        assert_eq!(docker.get_file(&name, "/tmp/x/own", 100).unwrap(), b"mine\n");
        // A hard link to a root-only file in the sticky /tmp (root makes it here, so `protected_hardlinks` does not matter), and a
        // root file there that the user could have moved in, are not read as root.
        let link =
            "echo ROOT-ONLY-2 > /root/secret2 && chmod 600 /root/secret2 && ln /root/secret2 /tmp/hl && echo r > /tmp/rootfile && chmod 600 /tmp/rootfile";
        assert_eq!(run(ExecUser::Root, &[], &["sh", "-c", link]).status, 0);
        for src in ["/tmp/hl", "/tmp/rootfile"] {
            let refused = docker.get_file(&name, src, 100);
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("other hard links, or")), "{src}: {refused:?}");
        }
        // In the sticky /tmp the restricted user's own file is read; a third account's is not, though root could read it.
        let owned = "for u in 2001 3001; do echo $u > /tmp/of-$u && chown $u:$u /tmp/of-$u && chmod 600 /tmp/of-$u; done";
        assert_eq!(run(ExecUser::Root, &[], &["sh", "-c", owned]).status, 0);
        assert_eq!(docker.get_file(&name, "/tmp/of-2001", 100).unwrap(), b"2001\n");
        let refused = docker.get_file(&name, "/tmp/of-3001", 100);
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("neither root's nor the restricted user's")), "{refused:?}");
        // A directory of a uid with no account is read as that uid with the group `nobody`.
        assert_eq!(run(ExecUser::Root, &[], &["sh", "-c", "mkdir /tmp/y && echo z > /tmp/y/f && chown -R 3001:3001 /tmp/y"]).status, 0);
        assert_eq!(docker.get_file(&name, "/tmp/y/f", 100).unwrap(), b"z\n");
        // A FIFO is refused without waiting for a writer.
        assert_eq!(run(ExecUser::Uid(2001), &[], &["mkfifo", "/tmp/x/fifo"]).status, 0);
        assert!(matches!(docker.get_file(&name, "/tmp/x/fifo", 100), Err(SandboxError::Failed(m)) if m.contains("not a regular file")));
        // A directory root made in the sticky /tmp is root's alone.
        assert_eq!(run(ExecUser::Root, &[], &["mkdir", "-p", "/tmp/gate-in"]).status, 0);
        docker.put_file(&name, "/tmp/gate-in/faults.json", b"{}").unwrap();
        assert_eq!(docker.get_file(&name, "/tmp/gate-in/faults.json", 10).unwrap(), b"{}");
        // Files go in as root's, 0644, and come back byte for byte.
        let bytes: Vec<u8> = (0..=255u8).collect();
        docker.put_file(&name, "/tmp/kiln-live.bin", &bytes).unwrap();
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%u:%g %a", "/tmp/kiln-live.bin"]).stdout.trim(), "0:0 644");
        // Root's world-readable file in the sticky /tmp (as the provisioned station's published bundle is) is read.
        assert_eq!(docker.get_file(&name, "/tmp/kiln-live.bin", 1024).unwrap(), bytes);
        assert!(matches!(docker.get_file(&name, "/tmp/kiln-live.bin", 10), Err(SandboxError::Failed(_))));
        assert_eq!(docker.get_file(&name, "/tmp/kiln-none", 10), Err(SandboxError::NotFound));
        assert_eq!(run(ExecUser::Root, &[], &["sh", "-c", "ls -d /tmp/kiln-xfer.* 2>/dev/null | wc -l"]).stdout.trim(), "0", "no staging directory is left");
        assert!(docker.list_named("live-docker-").unwrap().contains(&name));
        docker.remove(&name).unwrap();
        assert_eq!(docker.exec(&name, ExecUser::Root, &[], None, &strings(&["id"]), Duration::from_secs(30)), Err(SandboxError::NotFound));
        assert_eq!(docker.remove(&name), Ok(()), "gone already");
        assert!(!docker.list_named("live-docker-").unwrap().contains(&name));
    }

    /// A throwaway internal network that a throwaway Postgres joins as the container is prepared, for the live database test.
    struct LiveDbNet {
        network: String,
        postgres: String,
    }

    impl NetworkControl for LiveDbNet {
        fn prepare(&self, _name: &str, _caller: &Caller, _needs_db: bool) -> Result<String, SandboxError> {
            for args in [vec!["network", "create", "--internal", &self.network], vec!["network", "connect", &self.network, &self.postgres]] {
                let done = crate::sandbox::Process.run("docker", &strings(&args), None, Duration::from_secs(60))?;
                if done.status != 0 {
                    return Err(SandboxError::Failed(done.stderr));
                }
            }
            Ok(self.network.clone())
        }
        fn register(&self, _name: &str, _caller: &Caller) -> Result<(), SandboxError> {
            Ok(())
        }
        fn set(&self, _name: &str, _network: &Network) -> Result<(), SandboxError> {
            Ok(())
        }
        fn work_item_tokens(&self, _work_item: &str) -> Result<u64, String> {
            Ok(0)
        }
        fn forget(&self, _name: &str) {
            let _ = crate::sandbox::Process.run(
                "docker",
                &strings(&["network", "disconnect", "--force", &self.network, &self.postgres]),
                None,
                Duration::from_secs(60),
            );
            let _ = crate::sandbox::Process.run("docker", &strings(&["network", "rm", &self.network]), None, Duration::from_secs(60));
        }
    }

    /// Removes the live test's containers and network however it ends.
    struct LiveCleanup(Vec<String>, String);

    impl Drop for LiveCleanup {
        fn drop(&mut self) {
            for container in &self.0 {
                let _ = std::process::Command::new("docker").args(["rm", "--force", "--volumes", container]).output();
            }
            let _ = std::process::Command::new("docker").args(["network", "rm", &self.1]).output();
        }
    }

    /// Needs Docker, `kiln-toolchain:3` and `postgres:18.7`; makes and removes a throwaway Postgres, network and sandbox:
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker::tests::a_sandbox_reaches_its_own_database_as_the_restricted_user_live --ignored`.
    /// A sandbox made with `database: true` gets a database of its work item's role, which the restricted user reaches with
    /// the `DATABASE_URL` from the exec's environment file (never an argument); removing the sandbox drops the database.
    #[test]
    #[ignore]
    fn a_sandbox_reaches_its_own_database_as_the_restricted_user_live() {
        let pid = std::process::id();
        let (name, postgres, network) = (format!("live-docker-db-{pid}"), format!("live-docker-db-{pid}-pg"), format!("live-docker-db-{pid}-net"));
        let _cleanup = LiveCleanup(vec![name.clone(), postgres.clone()], network.clone());
        let dir = tempfile::tempdir().unwrap();
        let admin_env = dir.path().join("admin.env");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&admin_env)
            .and_then(|mut f| f.write_all(b"POSTGRES_PASSWORD=made-up-admin-password\n"))
            .unwrap();
        let started = std::process::Command::new("docker")
            .args(["run", "--detach", "--name", &postgres, "--env-file", &admin_env.to_string_lossy(), "postgres:18.7"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        while !std::process::Command::new("docker")
            .args(["exec", &postgres, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(std::time::Instant::now() < deadline, "postgres never became ready");
            std::thread::sleep(Duration::from_millis(500));
        }
        let db = crate::sandbox::db::Db::new(
            crate::sandbox::Process,
            crate::shared::source::SecretString::new(DB_SECRET.into()),
            crate::sandbox::db::DbLimits::new(5, 60).unwrap(),
        )
        .in_container(&postgres);
        let docker =
            Docker::new(crate::sandbox::Process, Box::new(LiveDbNet { network: network.clone(), postgres: postgres.clone() }), "kiln-toolchain:3".into())
                .with_db(db);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        docker.create(&SandboxSpec { database: true, ..live_spec(&name, &repo, vec![]) }).unwrap();
        let url = docker.database_url(&name).unwrap();
        let database = crate::sandbox::db::database_name(&name).unwrap();
        assert!(url.starts_with(&format!("postgres://{}:", crate::sandbox::db::role_name("WI-12").unwrap())) && url.ends_with(&database));
        let run =
            |user: ExecUser, env: &[(String, String)], argv: &[&str]| docker.exec(&name, user, env, None, &strings(argv), Duration::from_secs(60)).unwrap();
        assert_eq!(run(ExecUser::Root, &[], &["useradd", "-u", "2001", "-M", "station"]).status, 0);
        let env = [("DATABASE_URL".to_string(), url.clone())];
        let own = run(ExecUser::Uid(2001), &env, &["sh", "-c", "psql \"$DATABASE_URL\" -X -At -c 'select current_user, current_database()'"]);
        assert_eq!(own.status, 0, "{}", own.stderr);
        assert_eq!(own.stdout.trim(), format!("{}|{database}", crate::sandbox::db::role_name("WI-12").unwrap()));
        // The role itself, without the URL's password, does not get in.
        let role = crate::sandbox::db::role_name("WI-12").unwrap();
        let bare = run(
            ExecUser::Uid(2001),
            &[],
            &["sh", "-c", &format!("PGCONNECT_TIMEOUT=5 PGPASSWORD=made-up-wrong psql -w -h {postgres} -U {role} -d {database} -c 'select 1'")],
        );
        assert_ne!(bare.status, 0);
        assert!(bare.stderr.contains("password authentication failed"), "{}", bare.stderr);
        // A station's files go into a folder root makes first (`runner::execute`), which `put_file` accepts and the
        // restricted user reads; one the user made itself is refused.
        assert_eq!(run(ExecUser::Root, &[], &["mkdir", "-p", "-m", "0755", "--", "/tmp/evidence"]).status, 0);
        docker.put_file(&name, "/tmp/evidence/1.png", b"PNG").unwrap();
        assert_eq!(run(ExecUser::Uid(2001), &[], &["cat", "/tmp/evidence/1.png"]).stdout, "PNG");
        assert_eq!(run(ExecUser::Root, &[], &["stat", "-c", "%U %a", "/tmp/evidence"]).stdout.trim(), "root 755");
        // A folder the user made first, even under the evidence folder's name, keeps its owner through `mkdir -p` and is
        // refused: the run fails rather than root writing where the user could redirect it.
        for folder in ["/tmp/mine", "/tmp/evidence-early"] {
            assert_eq!(run(ExecUser::Uid(2001), &[], &["mkdir", folder]).status, 0);
            assert_eq!(run(ExecUser::Root, &[], &["mkdir", "-p", "-m", "0755", "--", folder]).status, 0);
            let refused = docker.put_file(&name, &format!("{folder}/1.png"), b"PNG");
            assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("not root's alone")), "{folder}: {refused:?}");
        }
        let exists = || {
            let out = std::process::Command::new("docker")
                .args(["exec", "-u", "postgres", &postgres, "psql", "-At", "-c", &format!("SELECT count(*) FROM pg_database WHERE datname = '{database}'")])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        assert_eq!(exists(), "1");
        docker.remove(&name).unwrap();
        assert_eq!(exists(), "0", "the database went with the sandbox");
        assert!(docker.database_url(&name).is_err());
    }

    /// Needs Docker and `kiln-toolchain:3`: a bind mount whose source is missing fails the create (with `-v` it would have
    /// become an empty directory), and nothing is left behind.
    #[test]
    #[ignore]
    fn a_missing_mount_source_fails_the_create_live() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        host_git(&repo, &["init", "-q", "-b", "main"]);
        let name = format!("live-docker-mount-{}", std::process::id());
        let docker = live_docker(&name);
        let spec = live_spec(&name, &repo, vec![(dir.path().join("missing"), "/opt/kiln/main".into())]);
        let refused = docker.create(&spec);
        println!("{refused:?}");
        assert!(matches!(&refused, Err(SandboxError::Failed(m)) if m.contains("docker create")), "{refused:?}");
        assert!(!docker.list_named("live-docker-mount-").unwrap().contains(&name));
    }

    /// Needs Docker and `kiln-toolchain:3`: a linked worktree's sandbox makes its clone from the read-only mount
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
