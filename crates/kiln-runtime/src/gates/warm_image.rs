//! The warm image: the toolchain image with a main commit's dependencies fetched and every configuration the gates use
//! compiled. Every gate and station sandbox starts from one, each with its own copy.
//!
//! A warm build runs the commit's repository rules and npm's download while the registries are open, and compiles
//! nothing. The network is then closed, so that no build script or macro of any crate runs with it, and the container is
//! committed only when every build has passed. Any failure or interrupt before that leaves no image: the next call builds
//! again. An image is named by `image_key`, built once however many ask (a file lock per key in the state folder), and
//! the two last used are kept.
//!
//! A job takes its image through `WarmImages` (`create_warm`): the base commit is found on main, never taken from the
//! branch. `bazel_fetch` is the fetch of the warm build and of a job's checked fetch alike.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::gates::sandbox::{Stop, argv, base_env, fetch_env, must};
use crate::git::host::GitHost;
use crate::sandbox::claude_cmd::new_nonce;
use crate::sandbox::docker::DockerCli;
use crate::sandbox::runner::{HOME, describe};
use crate::sandbox::{Caller, ExecUser, Network, Sandbox, SandboxError, SandboxSpec, clone_worktree, worktree_common_dir};
use crate::sandbox::{Process, interrupted, sandbox_config};
use crate::shared::lock::{PassLock, try_lock};
use crate::shared::shell::RealShell;
use kiln_core::sandbox::CallerRole;

/// What of a commit decides its dependencies and toolchains: files and folders of the served repository.
pub const KEY_PATHS: &[&str] = &[".bazelversion", ".bazelrc", "MODULE.bazel", "bazel", "third_party", "package-lock.json", "tests/e2e/package-lock.json"];

/// The hosts a warm build fetches from: the policy's `warm_image_hosts` and `registries` (`sandbox/policy/data.json`),
/// which decide; the sandbox is only proven to reach the first.
pub(crate) const REGISTRIES: &[&str] = &[
    "bcr.bazel.build",
    "releases.bazel.build",
    "static.rust-lang.org",
    "github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "index.crates.io",
    "static.crates.io",
    "registry.npmjs.org",
    "gitlab.com",
];

/// The repository of the images' tags.
const REPO: &str = "kiln-warm";
/// How many images are kept.
const KEPT: usize = 2;
/// The caller the policy allows the warm hosts (`kiln.rego`), and the prefix of its containers' names, which the station
/// sweep leaves alone.
const CALLER: &str = "warm-image";
pub(crate) const WARM_PREFIX: &str = "kiln-warm-";
/// How much of a key names its lock file and its containers.
const KEY_DIGITS: usize = 16;

/// Where the commit's tree is while it is fetched and built; it is removed before the image is committed.
pub(crate) const FETCH_TREE: &str = "/work/fetch";
/// The one output base of the fetch tree and of every clone, set in the restricted user's bazelrc: Bazel would name one
/// after each workspace's path, and a clone would find an empty one.
pub(crate) const OUTPUT_BASE: &str = "/home/station/ob";
/// Where the hubs' labels are written for `--target_pattern_file`: root's folder, which the restricted user only reads.
const LABELS_DIR: &str = "/opt/kiln/labels";

/// The wasm type-check's targets and the browser build's, as CityLoom's `scripts/ci/bazel.sh` and `scripts/build.sh`
/// name them (`gate.py` has the first too).
const WASM_TARGETS: [&str; 4] = [
    "//crates/cityloom_editor:web",
    "//crates/cityloom_report_pdf:web",
    "//crates/cycling/cityloom_cyclemodel:web",
    "//crates/transit/cityloom_transitmodel:web",
];
const BINDGEN: [&str; 2] = ["//crates/cityloom_editor:bindgen", "//crates/cityloom_report_pdf:bindgen"];
const PROGRAMS: [&str; 2] = ["//crates/cityloom_api:cityloom_api", "//crates/streets/cityloom_streetmodel_builder:cityloom_streetmodel_builder"];
const WASM_PLATFORM: &str = "--platforms=//bazel/triples:wasm";

const SETUP_TIMEOUT: Duration = Duration::from_secs(600);
/// One download step: `bazel fetch`, an analysis, `npm ci`.
const FETCH_TIMEOUT: Duration = Duration::from_secs(1800);
/// One configuration's compile (the slowest took 12 minutes on 4 CPUs).
const BUILD_TIMEOUT: Duration = Duration::from_secs(3600);
const LOCK_POLL: Duration = Duration::from_millis(100);

/// The images of the Docker daemon.
pub trait ImageStore {
    /// The id of a local image.
    fn id(&self, image: &str) -> Result<String, SandboxError>;
    fn exists(&self, tag: &str) -> Result<bool, SandboxError>;
    /// Makes the image `tag` from a sandbox.
    fn commit(&self, sandbox: &str, tag: &str) -> Result<(), SandboxError>;
    /// The tags of `repo` that exist.
    fn tagged(&self, repo: &str) -> Result<Vec<String>, SandboxError>;
    /// One that is not there is not an error.
    fn remove_image(&self, tag: &str) -> Result<(), SandboxError>;
}

/// What a job takes its warm image from.
pub(crate) trait WarmImages: std::fmt::Debug {
    /// The commit of main that `head` (with `None`, the HEAD of `workspace`) forked from, as `main` (the main checkout)
    /// has main: the base of the job's fetch, and the commit its image is of.
    fn base_of(&self, main: &Path, workspace: &Path, head: Option<&str>) -> Result<String, String>;
    /// The tag of the warm image of `base`, built first when there is none (`ensure`).
    fn image(&self, sandbox: &dyn Sandbox, main: &Path, base: &str, cpus: u32, memory: &str, uid: u32) -> Result<String, String>;
    fn exists(&self, tag: &str) -> bool;
}

/// Creates `spec`'s sandbox from the warm image of `base`, which `spec.image` is set to. An image that another job's
/// pruning removed between `ensure` and the create is made again, once.
pub(crate) fn create_warm(sandbox: &dyn Sandbox, warm: &dyn WarmImages, main: &Path, base: &str, uid: u32, spec: &mut SandboxSpec) -> Result<(), Stop> {
    let mut again = true;
    loop {
        let tag = warm
            .image(sandbox, main, base, spec.cpus, &spec.memory, uid)
            .map_err(|why| if why == Stop::Interrupted.to_string() { Stop::Interrupted } else { Stop::Failed(why) })?;
        spec.image = Some(tag.clone());
        let Err(e) = sandbox.create(spec) else { return Ok(()) };
        // A failed create may still have left something behind.
        let _ = sandbox.remove(&spec.name);
        if e == SandboxError::Interrupted {
            return Err(Stop::Interrupted);
        }
        if !again || warm.exists(&tag) {
            return Err(Stop::Failed(format!("the sandbox could not be created: {}", describe(&e))));
        }
        again = false;
    }
}

/// The real `WarmImages`: the main checkout's git, and Docker's images.
#[derive(Debug)]
pub(crate) struct MainWarm<I> {
    images: I,
    /// The toolchain image (`[sandbox].image`).
    toolchain: String,
    /// `origin/<github.base>`.
    main_ref: String,
    /// The folder of Kiln's store: the same for every job on the host.
    state_dir: PathBuf,
}

impl MainWarm<DockerCli<Process>> {
    pub(crate) fn from_config(cfg: &Config) -> Result<Self, String> {
        let state_dir = cfg.db_path.parent().ok_or("db_path is in no folder")?.to_path_buf();
        Ok(Self::on_docker(sandbox_config(cfg)?.image.clone(), format!("origin/{}", cfg.github_base), state_dir))
    }

    pub(crate) fn on_docker(toolchain: String, main_ref: String, state_dir: PathBuf) -> Self {
        MainWarm { images: DockerCli(Process), toolchain, main_ref, state_dir }
    }
}

const SHELL: RealShell = RealShell { interrupted };

impl<I: ImageStore + std::fmt::Debug> WarmImages for MainWarm<I> {
    fn base_of(&self, main: &Path, workspace: &Path, head: Option<&str>) -> Result<String, String> {
        let host = |repo: &Path| GitHost { shell: &SHELL, repo: repo.to_path_buf() };
        let head = match head {
            Some(head) => head.to_string(),
            None => host(workspace).rev_parse("HEAD").map_err(|e| format!("the workspace's head cannot be read: {e}"))?,
        };
        host(main).merge_base(&self.main_ref, &head).map_err(|e| format!("where {head} left {} cannot be found: {e}", self.main_ref))
    }

    fn image(&self, sandbox: &dyn Sandbox, main: &Path, base: &str, cpus: u32, memory: &str, uid: u32) -> Result<String, String> {
        let git = GitHost { shell: &SHELL, repo: main.to_path_buf() };
        let job = WarmJob {
            git: &git,
            rev: base,
            main_ref: &self.main_ref,
            toolchain: &self.toolchain,
            cpus,
            memory,
            uid,
            state_dir: &self.state_dir,
            interrupted: &interrupted,
        };
        ensure(sandbox, &self.images, &job)
    }

    fn exists(&self, tag: &str) -> bool {
        // An image that cannot be looked up is taken to be there: the create's own failure is then told.
        self.images.exists(tag).unwrap_or(true)
    }
}

/// How long a warm build may take, for the leases of jobs that may have to make one first (about 21 minutes was measured
/// for the parts of one on 4 CPUs).
pub(crate) const WARM_BUILD_TIME: Duration = Duration::from_secs(2 * 3600);

/// What a warm image is made from and with.
pub struct WarmJob<'a> {
    /// The main checkout.
    pub git: &'a GitHost<'a>,
    /// The commit of main: a job's base.
    pub rev: &'a str,
    /// The ref `rev` must be in the history of (`origin/<github.base>`): a warm build runs its repository rules with the
    /// network open and its image serves other jobs.
    pub main_ref: &'a str,
    /// The toolchain image (`[sandbox].image`).
    pub toolchain: &'a str,
    pub cpus: u32,
    pub memory: &'a str,
    /// The restricted user's numeric id.
    pub uid: u32,
    /// Where Kiln keeps its state: the locks and the record of the images' use.
    pub state_dir: &'a Path,
    pub interrupted: &'a dyn Fn() -> bool,
}

/// The key of the image of `rev`: a hash of the git object of each of `KEY_PATHS` there, the toolchain image and every
/// command of the build (`recipe`, which holds the uid). A path the commit lacks is an error.
pub fn image_key(git: &GitHost, rev: &str, toolchain_image_id: &str, uid: u32) -> Result<String, String> {
    key_with(git, rev, toolchain_image_id, &recipe(uid))
}

fn key_with(git: &GitHost, rev: &str, toolchain_image_id: &str, recipe: &[Vec<String>]) -> Result<String, String> {
    let commit = git.rev_parse(&format!("{rev}^{{commit}}")).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    // What the build does with them, so that a Kiln that builds differently does not take an old image.
    hash.update(format!("{toolchain_image_id}\n{recipe:?}\n"));
    for path in KEY_PATHS {
        let object = git.rev_parse(&format!("{commit}:{path}")).map_err(|e| format!("{path} of {commit} cannot be read: {e}"))?;
        hash.update(format!("{path} {object}\n"));
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The tag of the warm image of `job.rev`, building it first when there is none: pass it as `SandboxSpec::image`. It can
/// be removed again once two other keys have been used since; a sandbox of it then cannot be made (nothing is pulled).
pub fn ensure(sandbox: &dyn Sandbox, images: &dyn ImageStore, job: &WarmJob) -> Result<String, String> {
    check_interrupt(job)?;
    let commit = job.git.rev_parse(&format!("{}^{{commit}}", job.rev)).map_err(|e| e.to_string())?;
    // Fails closed: what git cannot answer is not main's.
    if !job.git.is_ancestor(&commit, job.main_ref) {
        return Err(format!("{commit} is not a commit of main ({}): no warm image is made or used for it", job.main_ref));
    }
    let toolchain = images.id(job.toolchain).map_err(|e| format!("the toolchain image {}: {}", job.toolchain, describe(&e)))?;
    let key = image_key(job.git, &commit, &toolchain, job.uid)?;
    let tag = format!("{REPO}:{key}");
    if use_existing(images, job, &tag)? {
        return Ok(tag);
    }
    let key16 = &key[..KEY_DIGITS];
    let _building = wait_for(&key_lock(job.state_dir, key16), job.interrupted)?;
    // Another process may have built it while this one waited.
    if use_existing(images, job, &tag)? {
        return Ok(tag);
    }
    remove_left_over(sandbox, job, key16)?;
    build(sandbox, images, job, &commit, &toolchain, &tag, key16)?;
    if let Err(why) = prune(images, job, &tag) {
        eprintln!("kiln: old warm images were not removed: {why}");
    }
    Ok(tag)
}

fn check_interrupt(job: &WarmJob) -> Result<(), String> {
    if (job.interrupted)() { Err(Stop::Interrupted.to_string()) } else { Ok(()) }
}

fn key_lock(state_dir: &Path, key16: &str) -> PathBuf {
    state_dir.join(format!("warm-{key16}.lock"))
}

fn wait_for(path: &Path, interrupted: &dyn Fn() -> bool) -> Result<PassLock, String> {
    loop {
        if let Some(lock) = try_lock(path)? {
            return Ok(lock);
        }
        if interrupted() {
            return Err(Stop::Interrupted.to_string());
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The lock of the record of use, held while an image is looked up or removed.
fn record_lock(job: &WarmJob) -> Result<PassLock, String> {
    wait_for(&job.state_dir.join("warm-images.lock"), job.interrupted)
}

/// The tags, the last used first.
fn used(job: &WarmJob) -> Result<Vec<String>, String> {
    match std::fs::read_to_string(job.state_dir.join("warm-images")) {
        Ok(text) => Ok(text.lines().map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("the record of the warm images cannot be read: {e}")),
    }
}

/// Puts `tag` first in the record. The record's lock is held by the caller.
fn record(job: &WarmJob, tag: &str) -> Result<(), String> {
    let mut tags = used(job)?;
    tags.retain(|t| t != tag);
    tags.insert(0, tag.to_string());
    tags.truncate(16);
    let (file, next) = (job.state_dir.join("warm-images"), job.state_dir.join("warm-images.new"));
    std::fs::write(&next, tags.join("\n") + "\n")
        .and_then(|()| std::fs::rename(&next, &file))
        .map_err(|e| format!("the record of the warm images cannot be written: {e}"))
}

/// Whether the image is there; if so, it is recorded as used.
fn use_existing(images: &dyn ImageStore, job: &WarmJob, tag: &str) -> Result<bool, String> {
    let _record = record_lock(job)?;
    let there = images.exists(tag).map_err(|e| format!("the warm image cannot be looked up: {}", describe(&e)))?;
    if there {
        record(job, tag)?;
    }
    Ok(there)
}

/// Records `tag`, just committed, as used again (others may have been while the commit ran), then removes every image
/// but the `KEPT` last used.
fn prune(images: &dyn ImageStore, job: &WarmJob, tag: &str) -> Result<(), String> {
    let _record = record_lock(job)?;
    record(job, tag)?;
    let tagged = images.tagged(REPO).map_err(|e| describe(&e))?;
    let kept: Vec<String> = used(job)?.into_iter().filter(|t| tagged.contains(t)).take(KEPT).collect();
    for tag in tagged.iter().filter(|t| !kept.contains(t)) {
        // One a container still runs from stays until a later build.
        if let Err(e) = images.remove_image(tag) {
            eprintln!("kiln: the warm image {tag} was not removed: {}", describe(&e));
        }
    }
    Ok(())
}

/// Removes the containers of warm builds that died: those whose key's lock nobody holds (this call holds `key16`'s).
fn remove_left_over(sandbox: &dyn Sandbox, job: &WarmJob, key16: &str) -> Result<(), String> {
    let names = sandbox.list_named(WARM_PREFIX).map_err(|e| format!("the sandboxes cannot be listed: {}", describe(&e)))?;
    for name in names {
        let Some(other) = name.strip_prefix(WARM_PREFIX).and_then(|rest| rest.split_once('-')).map(|(key, _)| key) else { continue };
        if other.len() != KEY_DIGITS || !other.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let held = if other == key16 { None } else { try_lock(&key_lock(job.state_dir, other))? };
        if (other == key16 || held.is_some())
            && let Err(e) = sandbox.remove(&name)
        {
            eprintln!("kiln: the sandbox {name} of a dead warm build was not removed: {}", describe(&e));
        }
    }
    Ok(())
}

/// Removes the sandbox when it goes out of scope.
struct Destroy<'a> {
    sandbox: &'a dyn Sandbox,
    name: &'a str,
}

impl Drop for Destroy<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.sandbox.remove(self.name) {
            eprintln!("kiln: the warm build's sandbox {} was not removed: {}", self.name, describe(&e));
        }
    }
}

/// The compiles, each configuration the gates use, without the network.
fn builds() -> Vec<Vec<String>> {
    let tests = ["//crates/...", "//bazel:all"];
    let build = |flags: &[&str], targets: &[&str]| argv(&[&["bazel", "build", "--nofetch"], flags, targets].concat());
    vec![
        build(&["--config=erase"], &tests),
        build(&["--config=ci", "--config=erase"], &tests),
        // Without `--config=erase`, as the gate and CI type-check.
        build(&["--config=ci", WASM_PLATFORM], &WASM_TARGETS),
        build(&["--config=rustfmt"], &["//..."]),
        build(&["--config=release-wasm"], &BINDGEN),
        build(&["--config=erase"], &PROGRAMS),
    ]
}

/// `must`, telling on standard error what the command said when it failed: a failed warm build is not otherwise seen.
fn run(
    sandbox: &dyn Sandbox,
    name: &str,
    user: ExecUser,
    env: &[(String, String)],
    workdir: &str,
    command: &[String],
    timeout: Duration,
) -> Result<String, Stop> {
    let shown = command.iter().take(6).cloned().collect::<Vec<_>>().join(" ");
    match sandbox.exec(name, user, env, Some(workdir), command, timeout) {
        Ok(output) if output.status == 0 => Ok(output.stdout),
        Ok(output) => {
            let lines: Vec<&str> = output.stderr.lines().collect();
            for line in &lines[lines.len().saturating_sub(20)..] {
                eprintln!("kiln: {}", line.replace(char::is_control, ""));
            }
            Err(Stop::Failed(format!("`{shown}` exited {}", output.status)))
        }
        Err(SandboxError::Interrupted) => Err(Stop::Interrupted),
        Err(e) => Err(Stop::Failed(format!("`{shown}`: {}", describe(&e)))),
    }
}

/// A label of one of `hub`'s own targets and nothing a command line or a pattern file could read as anything else.
fn hub_label(hub: &str, label: &str) -> bool {
    label
        .strip_prefix('@')
        .and_then(|l| l.strip_prefix(hub))
        .and_then(|l| l.strip_prefix("//:"))
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b)))
}

const HUBS: [&str; 3] = ["crates", "crates_web", "crates_server"];

/// `bazel fetch` and the analyses of the other configurations.
fn configuration_fetches() -> Vec<Vec<String>> {
    let bazel = |args: &[&str]| argv(&[&["bazel"], args].concat());
    vec![
        bazel(&["fetch", "//...", "@crates//...", "@crates_web//...", "@crates_server//..."]),
        bazel(&["build", "--nobuild", "--config=rustfmt", "//..."]),
        bazel(&[&["build", "--nobuild", WASM_PLATFORM][..], &WASM_TARGETS].concat()),
        bazel(&[&["build", "--nobuild", "--config=release-wasm"][..], &BINDGEN].concat()),
    ]
}

fn hub_query(hub: &str) -> Vec<String> {
    argv(&["bazel", "query", &format!("kind(alias, @{hub}//:all)")])
}

fn labels_folder() -> Vec<String> {
    argv(&["mkdir", "-p", LABELS_DIR])
}

/// The two label files (`host`, then `web` for the wasm platform) and the analysis of each.
fn hub_analyses() -> [(String, Vec<String>); 2] {
    [("host", None), ("web", Some(WASM_PLATFORM))].map(|(file, platform)| {
        let path = format!("{LABELS_DIR}/{file}");
        let mut command = argv(&["bazel", "build", "--nobuild"]);
        command.extend(platform.map(str::to_string));
        command.push(format!("--target_pattern_file={path}"));
        (path, command)
    })
}

/// Fetches what every gate configuration of the workspace `tree` needs, with the network open and nothing compiled.
/// `bazel fetch` alone misses the toolchains of the other configurations and every crate no target uses (the hubs' targets
/// are tagged `manual`), so each configuration and every hub target is then analysed (`--nobuild`). `env` carries the
/// proxy, unless the user's bazelrc does. It runs the tree's repository rules: a job's tree must have been checked.
/// `time` says how long the next command may run, or why none may.
pub(crate) fn bazel_fetch(
    sandbox: &dyn Sandbox,
    name: &str,
    uid: u32,
    env: &[(String, String)],
    tree: &str,
    time: &dyn Fn() -> Result<Duration, Stop>,
) -> Result<(), Stop> {
    let bazel = |command: &[String]| run(sandbox, name, ExecUser::Uid(uid), env, tree, command, time()?);
    for command in configuration_fetches() {
        bazel(&command)?;
    }

    let labels = |hub: &str| -> Result<String, Stop> {
        let listed = bazel(&hub_query(hub))?;
        let mut checked = String::new();
        for label in listed.lines() {
            if !hub_label(hub, label) {
                return Err(Stop::Failed(format!("{hub} lists a label that is not one of its targets")));
            }
            checked.push_str(label);
            checked.push('\n');
        }
        if checked.is_empty() {
            return Err(Stop::Failed(format!("{hub} lists no target")));
        }
        Ok(checked)
    };
    let [crates, crates_web, crates_server] = HUBS;
    let (host, web, server) = (labels(crates)?, labels(crates_web)?, labels(crates_server)?);
    must(sandbox, name, ExecUser::Root, &[], None, &labels_folder(), SETUP_TIMEOUT)?;
    for ((path, command), text) in hub_analyses().into_iter().zip([host + &server, web]) {
        sandbox.put_file(name, &path, text.as_bytes()).map_err(|e| Stop::Failed(format!("the hubs' labels could not be written: {}", describe(&e))))?;
        bazel(&command)?;
    }
    Ok(())
}

/// What makes the fetch tree of the clone `Sandbox::create` made (`repo`), and the restricted user. As root.
fn setup(repo: &Path, linked_worktree: bool, commit: &str, uid: u32) -> Vec<Vec<String>> {
    let owner = format!("{uid}:{uid}");
    // The main checkout's clone becomes the fetch tree, at the commit; the commit may be one no local branch has.
    let mut setup = vec![argv(&["mkdir", "-p", "/work"])];
    if linked_worktree {
        setup.extend(clone_worktree(FETCH_TREE));
    } else {
        setup.push(argv(&["mv", &repo.to_string_lossy(), FETCH_TREE]));
    }
    setup.extend([
        argv(&["git", "-C", FETCH_TREE, "fetch", "--quiet", "origin", commit]),
        argv(&["git", "-C", FETCH_TREE, "checkout", "--quiet", "--detach", commit]),
        argv(&["useradd", "-u", &uid.to_string(), "-m", "-d", HOME, "-s", "/bin/sh", "station"]),
        argv(&["chown", "-R", "-h", &owner, FETCH_TREE]),
    ]);
    setup
}

fn write_bazelrc() -> Vec<String> {
    argv(&["sh", "-c", &format!("echo 'startup --output_base={OUTPUT_BASE}' > {HOME}/.bazelrc")])
}

fn npm_fetches() -> Vec<Vec<String>> {
    [FETCH_TREE.to_string(), format!("{FETCH_TREE}/tests/e2e")].iter().map(|tree| argv(&["npm", "ci", "--ignore-scripts", "--prefix", tree])).collect()
}

/// After the compiles. The server's files are committed; a running one's would be stale in every sandbox.
fn shutdown() -> Vec<String> {
    argv(&["bazel", "shutdown"])
}

/// The image keeps the caches and the output base, not the tree: a job writes its own fetch tree there.
fn remove_tree() -> Vec<String> {
    argv(&["rm", "-rf", FETCH_TREE])
}

/// Every command of a warm build, what differs from job to job as placeholders: what the image's key covers. A command
/// the build runs belongs here (a test holds them together).
fn recipe(uid: u32) -> Vec<Vec<String>> {
    let repo = Path::new("<repo>");
    let mut commands = setup(repo, false, "<commit>", uid);
    commands.extend(setup(repo, true, "<commit>", uid));
    commands.push(write_bazelrc());
    commands.extend(npm_fetches());
    commands.extend(configuration_fetches());
    commands.extend(HUBS.map(hub_query));
    commands.push(labels_folder());
    commands.extend(hub_analyses().map(|(_, command)| command));
    commands.extend(builds());
    commands.extend([shutdown(), remove_tree()]);
    commands
}

/// Everything between the sandbox's creation and its commit.
fn warm(sandbox: &dyn Sandbox, job: &WarmJob, commit: &str, name: &str) -> Result<(), Stop> {
    let open = Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect());
    let failed = |what: &str, e: SandboxError| Stop::Failed(format!("{what}: {}", describe(&e)));
    sandbox.set_network(name, &open).map_err(|e| failed("the registries could not be allowed", e))?;

    let (uid, user) = (job.uid, ExecUser::Uid(job.uid));
    for command in setup(&job.git.repo, worktree_common_dir(&job.git.repo).is_some(), commit, uid) {
        run(sandbox, name, ExecUser::Root, &[], "/", &command, SETUP_TIMEOUT)?;
    }
    run(sandbox, name, user, &[], "/", &write_bazelrc(), SETUP_TIMEOUT)?;

    let env = fetch_env();
    for command in npm_fetches() {
        run(sandbox, name, user, &env, "/", &command, FETCH_TIMEOUT)?;
    }
    bazel_fetch(sandbox, name, uid, &env, FETCH_TREE, &|| Ok(FETCH_TIMEOUT))?;

    // No network from here on. If this cannot be shown, nothing is compiled.
    sandbox.set_network(name, &Network::None).map_err(|e| failed("the network could not be closed", e))?;
    let env = base_env();
    for command in builds() {
        run(sandbox, name, user, &env, FETCH_TREE, &command, BUILD_TIMEOUT)?;
    }
    run(sandbox, name, user, &env, FETCH_TREE, &shutdown(), SETUP_TIMEOUT)?;
    run(sandbox, name, ExecUser::Root, &[], "/", &remove_tree(), SETUP_TIMEOUT)?;
    Ok(())
}

/// Builds `tag` in a sandbox of its own and commits it.
fn build(sandbox: &dyn Sandbox, images: &dyn ImageStore, job: &WarmJob, commit: &str, toolchain: &str, tag: &str, key16: &str) -> Result<(), String> {
    let name = format!("{WARM_PREFIX}{key16}-{}", new_nonce()?.chars().take(8).collect::<String>());
    let spec = SandboxSpec {
        name: name.clone(),
        source_repo: job.git.repo.clone(),
        cpus: job.cpus,
        memory: job.memory.to_string(),
        network: Network::Registries(REGISTRIES.iter().map(|h| h.to_string()).collect()),
        read_only_mounts: vec![],
        // By id: the image the key was made of, whatever the tag names by now.
        image: Some(toolchain.to_string()),
        caller: Caller { work_item: None, role: CallerRole::Gate, name: CALLER.to_string() },
        database: false,
    };
    if let Err(e) = sandbox.create(&spec) {
        // A failed create may still have left something behind.
        let _ = sandbox.remove(&name);
        return Err(format!("the warm build's sandbox could not be created: {}", describe(&e)));
    }
    let _destroy = Destroy { sandbox, name: &name };
    warm(sandbox, job, commit, &name).map_err(|why| match why {
        Stop::Interrupted => why.to_string(),
        Stop::Failed(why) | Stop::Rejected(why) => format!("the warm image was not built: {why}"),
    })?;
    check_interrupt(job)?;
    // Recorded first, so that another build's pruning does not take the image for an old one; one that never appears
    // takes no place.
    {
        let _record = record_lock(job)?;
        record(job, tag)?;
    }
    images.commit(&name, tag).map_err(|e| {
        // A commit that did not answer may still have tagged something.
        if let Err(rm) = images.remove_image(tag) {
            eprintln!("kiln: the warm image {tag} of a failed commit was not removed: {}", describe(&rm));
        }
        format!("the warm image could not be committed: {}", describe(&e))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use kiln_core::sandbox::ExecOutput;

    /// A main checkout with every key path and a source file.
    struct Main {
        dir: tempfile::TempDir,
    }

    impl Main {
        fn new() -> Main {
            let main = Main { dir: tempfile::tempdir().unwrap() };
            main.git(&["init", "-q", "-b", "main"]);
            for path in KEY_PATHS {
                // `bazel` and `third_party` are folders: a file inside stands for them.
                let file = if matches!(*path, "bazel" | "third_party") { format!("{path}/a") } else { path.to_string() };
                main.write(&file, "one");
            }
            main.write("src/lib.rs", "one");
            main.commit();
            main
        }

        fn git(&self, args: &[&str]) {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(self.dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        fn write(&self, file: &str, text: &str) {
            let path = self.dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn commit(&self) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", "c"]);
        }

        fn host(&self) -> GitHost<'_> {
            GitHost { shell: &SHELL, repo: self.dir.path().to_path_buf() }
        }

        fn head(&self) -> String {
            self.host().rev_parse("HEAD").unwrap()
        }

        fn key(&self) -> String {
            image_key(&self.host(), "HEAD", "sha256:t", 2001).unwrap()
        }
    }

    /// The sandbox and the image store, with one log of what both were asked.
    #[derive(Default, Debug)]
    struct Fake {
        log: Mutex<Vec<String>>,
        /// The tags that exist.
        tags: Mutex<Vec<String>>,
        /// Containers there before the call.
        containers: Mutex<Vec<String>>,
        /// An exec whose arguments hold this text answers with the value.
        fail: Option<(&'static str, Result<i32, SandboxError>)>,
        fail_network: Option<Network>,
        fail_commit: bool,
        /// The state folder whose record other calls write two tags into while the commit runs.
        used_during_commit: Option<PathBuf>,
        /// What each hub query answers instead of two good labels.
        labels: Option<&'static str>,
        /// How long each build takes.
        build_takes: Duration,
    }

    impl Fake {
        fn say(&self, what: String) {
            self.log.lock().unwrap().push(what);
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn tags(&self) -> Vec<String> {
            self.tags.lock().unwrap().clone()
        }
        fn created(&self) -> usize {
            self.log().iter().filter(|l| l.starts_with("create ")).count()
        }
        fn position(&self, part: &str) -> usize {
            let log = self.log();
            log.iter().position(|l| l.contains(part)).unwrap_or_else(|| panic!("no {part:?} in {log:#?}"))
        }
    }

    impl Sandbox for Fake {
        fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
            assert!(!spec.database && spec.read_only_mounts.is_empty());
            assert_eq!((spec.caller.role, spec.caller.name.as_str(), spec.caller.work_item.clone()), (CallerRole::Gate, CALLER, None));
            assert_eq!(spec.image.as_deref(), Some("sha256:t"), "made from the image the key names");
            self.say(format!("create {}", spec.name));
            Ok(())
        }
        fn set_network(&self, _name: &str, network: &Network) -> Result<(), SandboxError> {
            self.say(match network {
                Network::Registries(hosts) => format!("net Registries {}", hosts.join(",")),
                other => format!("net {other:?}"),
            });
            if self.fail_network.as_ref() == Some(network) { Err(SandboxError::Failed("no".into())) } else { Ok(()) }
        }
        fn exec(
            &self,
            _name: &str,
            user: ExecUser,
            env: &[(String, String)],
            workdir: Option<&str>,
            argv: &[String],
            _timeout: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            let user = match user {
                ExecUser::Root => 0,
                ExecUser::Uid(uid) => uid,
            };
            let command = argv.join(" ");
            let proxy = if env.iter().any(|(k, _)| k == "HTTPS_PROXY") { " proxy" } else { "" };
            self.say(format!("exec {user}{proxy} [{}] {command}", workdir.unwrap_or("")));
            if command.contains("--nofetch") {
                std::thread::sleep(self.build_takes);
            }
            if let Some((part, answer)) = &self.fail
                && command.contains(part)
            {
                return answer.clone().map(|status| ExecOutput { status, stdout: String::new(), stderr: "boom".into() });
            }
            let mut stdout = String::new();
            if command.starts_with("bazel query") {
                let hub = command.split('@').nth(1).unwrap().split('/').next().unwrap();
                stdout = self.labels.map_or_else(|| format!("@{hub}//:serde\n@{hub}//:once_cell-1.0.2+a\n"), str::to_string);
            }
            Ok(ExecOutput { status: 0, stdout, stderr: String::new() })
        }
        fn remove(&self, name: &str) -> Result<(), SandboxError> {
            self.say(format!("remove {name}"));
            Ok(())
        }
        fn list_named(&self, prefix: &str) -> Result<Vec<String>, SandboxError> {
            Ok(self.containers.lock().unwrap().iter().filter(|n| n.starts_with(prefix)).cloned().collect())
        }
        fn put_file(&self, _name: &str, dest: &str, bytes: &[u8]) -> Result<(), SandboxError> {
            self.say(format!("put {dest} {}", String::from_utf8_lossy(bytes).replace('\n', " ")));
            Ok(())
        }
        fn get_file(&self, _name: &str, _src: &str, _max: u64) -> Result<Vec<u8>, SandboxError> {
            unreachable!("nothing is read out of a warm build")
        }
    }

    impl ImageStore for &Fake {
        fn id(&self, image: &str) -> Result<String, SandboxError> {
            (**self).id(image)
        }
        fn exists(&self, tag: &str) -> Result<bool, SandboxError> {
            (**self).exists(tag)
        }
        fn commit(&self, sandbox: &str, tag: &str) -> Result<(), SandboxError> {
            (**self).commit(sandbox, tag)
        }
        fn tagged(&self, repo: &str) -> Result<Vec<String>, SandboxError> {
            (**self).tagged(repo)
        }
        fn remove_image(&self, tag: &str) -> Result<(), SandboxError> {
            (**self).remove_image(tag)
        }
    }

    impl ImageStore for Fake {
        fn id(&self, image: &str) -> Result<String, SandboxError> {
            assert_eq!(image, "kiln-toolchain:3");
            Ok("sha256:t".into())
        }
        fn exists(&self, tag: &str) -> Result<bool, SandboxError> {
            Ok(self.tags().iter().any(|t| t == tag))
        }
        fn commit(&self, _sandbox: &str, tag: &str) -> Result<(), SandboxError> {
            self.say(format!("commit {tag}"));
            if self.fail_commit {
                return Err(SandboxError::TimedOut);
            }
            self.tags.lock().unwrap().push(tag.to_string());
            if let Some(state) = &self.used_during_commit {
                let others = ["kiln-warm:x", "kiln-warm:y"];
                self.tags.lock().unwrap().extend(others.map(String::from));
                std::fs::write(state.join("warm-images"), format!("{}\n{}\n{tag}\n", others[0], others[1])).unwrap();
            }
            Ok(())
        }
        fn tagged(&self, repo: &str) -> Result<Vec<String>, SandboxError> {
            Ok(self.tags().into_iter().filter(|t| t.starts_with(&format!("{repo}:"))).collect())
        }
        fn remove_image(&self, tag: &str) -> Result<(), SandboxError> {
            self.say(format!("remove image {tag}"));
            self.tags.lock().unwrap().retain(|t| t != tag);
            Ok(())
        }
    }

    fn run(fake: &Fake, main: &Main, state: &Path, interrupted: &dyn Fn() -> bool) -> Result<String, String> {
        let host = main.host();
        let rev = main.head();
        let job =
            WarmJob { git: &host, rev: &rev, toolchain: "kiln-toolchain:3", main_ref: "main", cpus: 4, memory: "8g", uid: 2001, state_dir: state, interrupted };
        ensure(fake, fake, &job)
    }

    fn warm(fake: &Fake, main: &Main, state: &Path) -> Result<String, String> {
        run(fake, main, state, &|| false)
    }

    #[test]
    fn the_key_changes_with_each_key_path_and_the_toolchain_image() {
        let main = Main::new();
        let mut seen = vec![main.key()];
        for path in KEY_PATHS {
            let file = if matches!(*path, "bazel" | "third_party") { format!("{path}/new") } else { path.to_string() };
            main.write(&file, "two");
            main.commit();
            let key = main.key();
            assert!(!seen.contains(&key), "{path}");
            seen.push(key);
        }
        assert_ne!(image_key(&main.host(), "HEAD", "sha256:other", 2001).unwrap(), main.key());
        assert!(main.key().len() == 64 && main.key().bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn the_key_does_not_change_with_a_source_file() {
        let main = Main::new();
        let before = main.key();
        main.write("src/lib.rs", "two");
        main.commit();
        assert_eq!(main.key(), before);
    }

    #[test]
    fn a_commit_without_a_key_path_is_an_error() {
        let main = Main::new();
        main.git(&["rm", "-q", ".bazelversion"]);
        main.commit();
        assert!(image_key(&main.host(), "HEAD", "sha256:t", 2001).is_err());
    }

    #[test]
    fn an_image_that_is_there_makes_no_sandbox() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let tag = format!("kiln-warm:{}", main.key());
        fake.tags.lock().unwrap().push(tag.clone());
        assert_eq!(warm(&fake, &main, state.path()).unwrap(), tag);
        assert_eq!(fake.log(), Vec::<String>::new());
    }

    #[test]
    fn a_missing_image_is_fetched_then_built_with_no_network_then_committed() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let tag = warm(&fake, &main, state.path()).unwrap();
        assert_eq!(tag, format!("kiln-warm:{}", main.key()));
        let log = fake.log();
        assert!(log[0].starts_with(&format!("create kiln-warm-{}-", &main.key()[..16])), "{}", log[0]);
        assert_eq!(log[1], format!("net Registries {}", REGISTRIES.join(",")));
        let closed = fake.position("net None");
        let commit = fake.position("commit ");
        assert_eq!(commit, log.len() - 2, "{log:#?}");
        assert!(log[log.len() - 1].starts_with("remove kiln-warm-"));

        let sha = main.head();
        assert!(fake.position(&format!("git -C {FETCH_TREE} checkout --quiet --detach {sha}")) < closed);
        assert!(fake.position("useradd -u 2001") < closed);
        assert!(fake.position(&format!("startup --output_base={OUTPUT_BASE}")) < closed);
        for tree in [FETCH_TREE.to_string(), format!("{FETCH_TREE}/tests/e2e")] {
            assert!(fake.position(&format!("npm ci --ignore-scripts --prefix {tree}")) < closed);
        }

        // The spike's fetch, in its order, all with the network open and as the restricted user through the proxy.
        let wasm = WASM_TARGETS.join(" ");
        let fetch = [
            "bazel fetch //... @crates//... @crates_web//... @crates_server//...".to_string(),
            "bazel build --nobuild --config=rustfmt //...".to_string(),
            format!("bazel build --nobuild --platforms=//bazel/triples:wasm {wasm}"),
            format!("bazel build --nobuild --config=release-wasm {}", BINDGEN.join(" ")),
            "bazel query kind(alias, @crates//:all)".to_string(),
            "bazel query kind(alias, @crates_web//:all)".to_string(),
            "bazel query kind(alias, @crates_server//:all)".to_string(),
            "bazel build --nobuild --target_pattern_file=/opt/kiln/labels/host".to_string(),
            "bazel build --nobuild --platforms=//bazel/triples:wasm --target_pattern_file=/opt/kiln/labels/web".to_string(),
        ];
        let got: Vec<&String> = log[..closed].iter().filter(|l| l.contains("] bazel ")).collect();
        let want: Vec<String> = fetch.iter().map(|c| format!("exec 2001 proxy [{FETCH_TREE}] {c}")).collect();
        assert_eq!(got, want.iter().collect::<Vec<_>>());
        assert!(fake.position("put /opt/kiln/labels/host @crates//:serde @crates//:once_cell-1.0.2+a @crates_server//:serde") < closed);
        assert!(fake.position("put /opt/kiln/labels/web @crates_web//:serde") < closed);

        // Nothing is compiled before the network closes; after it, Bazel fetches nothing and has no proxy.
        let built: Vec<&String> = log[closed..].iter().filter(|l| l.contains("] bazel ")).collect();
        let want: Vec<String> = [
            "bazel build --nofetch --config=erase //crates/... //bazel:all".to_string(),
            "bazel build --nofetch --config=ci --config=erase //crates/... //bazel:all".to_string(),
            format!("bazel build --nofetch --config=ci --platforms=//bazel/triples:wasm {wasm}"),
            "bazel build --nofetch --config=rustfmt //...".to_string(),
            format!("bazel build --nofetch --config=release-wasm {}", BINDGEN.join(" ")),
            "bazel build --nofetch --config=erase //crates/cityloom_api:cityloom_api //crates/streets/cityloom_streetmodel_builder:cityloom_streetmodel_builder"
                .to_string(),
            "bazel shutdown".to_string(),
        ]
        .iter()
        .map(|c| format!("exec 2001 [{FETCH_TREE}] {c}"))
        .collect();
        assert_eq!(built, want.iter().collect::<Vec<_>>());
        // The tree does not go into the image: a job's checked fetch writes its own there, into an absent folder.
        assert!(fake.position(&format!("exec 0 [/] rm -rf {FETCH_TREE}")) > fake.position("bazel shutdown"));
        assert!(fake.position(&format!("rm -rf {FETCH_TREE}")) < commit);
    }

    #[test]
    fn a_failing_step_commits_nothing_and_removes_the_sandbox() {
        let steps: [(&str, Result<i32, SandboxError>); 7] = [
            ("git -C", Ok(128)),
            ("npm ci", Ok(1)),
            ("bazel fetch", Ok(1)),
            ("bazel query", Ok(7)),
            ("--target_pattern_file", Ok(1)),
            ("--nofetch --config=ci", Ok(1)),
            ("--nofetch --config=release-wasm", Err(SandboxError::TimedOut)),
        ];
        for (part, answer) in steps {
            let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
            let fake = Fake { fail: Some((part, answer)), ..Fake::default() };
            assert!(warm(&fake, &main, state.path()).is_err(), "{part}");
            assert_eq!(fake.tags(), Vec::<String>::new(), "{part}");
            let log = fake.log();
            assert!(!log.iter().any(|l| l.starts_with("commit")), "{part}");
            assert!(log.last().unwrap().starts_with("remove kiln-warm-"), "{part}");
            if !part.contains("--nofetch") {
                assert!(!log.iter().any(|l| l.contains("--nofetch") || l == "net None"), "{part}");
            }
        }
    }

    #[test]
    fn nothing_is_compiled_when_the_network_cannot_be_closed() {
        let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
        let fake = Fake { fail_network: Some(Network::None), ..Fake::default() };
        assert!(warm(&fake, &main, state.path()).is_err());
        assert!(!fake.log().iter().any(|l| l.contains("--nofetch") || l.starts_with("commit")));
        assert!(fake.log().last().unwrap().starts_with("remove "));
    }

    #[test]
    fn a_label_that_is_not_a_hubs_target_is_refused() {
        for bad in ["", "//evil:target\n", "@crates//:a b\n", "@crates//:a\n--output_base=/x\n", "@other//:a\n"] {
            let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
            let fake = Fake { labels: Some(bad), ..Fake::default() };
            assert!(warm(&fake, &main, state.path()).is_err(), "{bad:?}");
            assert!(!fake.log().iter().any(|l| l.starts_with("put ") || l.starts_with("commit")), "{bad:?}");
        }
    }

    #[test]
    fn an_interrupted_command_commits_nothing() {
        let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
        let fake = Fake { fail: Some(("--nofetch --config=erase", Err(SandboxError::Interrupted))), ..Fake::default() };
        assert_eq!(warm(&fake, &main, state.path()), Err("interrupted".to_string()));
        assert!(!fake.log().iter().any(|l| l.starts_with("commit")));
        assert!(fake.log().last().unwrap().starts_with("remove "));
    }

    #[test]
    fn an_interrupt_after_the_last_command_commits_nothing() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let stopped = || fake.log().iter().any(|l| l.contains("bazel shutdown"));
        assert_eq!(run(&fake, &main, state.path(), &stopped), Err("interrupted".to_string()));
        assert!(!fake.log().iter().any(|l| l.starts_with("commit")));
        assert!(fake.log().last().unwrap().starts_with("remove "));
    }

    #[test]
    fn a_failed_commit_leaves_no_tag_behind() {
        let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
        let fake = Fake { fail_commit: true, ..Fake::default() };
        assert!(warm(&fake, &main, state.path()).is_err());
        let tag = format!("kiln-warm:{}", main.key());
        assert!(fake.position(&format!("remove image {tag}")) > fake.position("commit "));
    }

    #[test]
    fn two_calls_for_one_key_build_once() {
        let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
        let fake = Fake { build_takes: Duration::from_millis(50), ..Fake::default() };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| warm(&fake, &main, state.path()));
            let second = scope.spawn(|| warm(&fake, &main, state.path()));
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(first.unwrap(), second.unwrap());
        assert_eq!(fake.created(), 1, "{:#?}", fake.log());
    }

    #[test]
    fn a_call_waiting_for_another_build_stops_at_an_interrupt() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let _held = try_lock(&key_lock(state.path(), &main.key()[..16])).unwrap().unwrap();
        let asked = std::cell::Cell::new(0);
        let stopped = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        assert_eq!(run(&fake, &main, state.path(), &stopped), Err("interrupted".to_string()));
        assert_eq!(fake.created(), 0);
    }

    #[test]
    fn containers_a_dead_build_left_are_removed_but_not_those_of_a_running_one() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let mine = format!("kiln-warm-{}-0000aaaa", &main.key()[..16]);
        let dead = "kiln-warm-1111111111111111-0000bbbb".to_string();
        let running = "kiln-warm-2222222222222222-0000cccc".to_string();
        fake.containers.lock().unwrap().extend([mine.clone(), dead.clone(), running.clone()]);
        let _held = try_lock(&key_lock(state.path(), "2222222222222222")).unwrap().unwrap();
        warm(&fake, &main, state.path()).unwrap();
        let log = fake.log();
        assert!(log.contains(&format!("remove {mine}")) && log.contains(&format!("remove {dead}")));
        assert!(!log.contains(&format!("remove {running}")));
    }

    #[test]
    fn only_the_two_last_used_images_remain_after_a_build() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        fake.tags.lock().unwrap().push("kiln-warm:unrecorded".into());
        let first = warm(&fake, &main, state.path()).unwrap();
        assert_eq!(fake.tags(), std::slice::from_ref(&first));
        let old_rev = main.head();
        main.write(".bazelversion", "two");
        main.commit();
        let second = warm(&fake, &main, state.path()).unwrap();
        // The first is used again, so the second is now the older one.
        let host = main.host();
        let job = WarmJob {
            git: &host,
            rev: &old_rev,
            toolchain: "kiln-toolchain:3",
            main_ref: "main",
            cpus: 4,
            memory: "8g",
            uid: 2001,
            state_dir: state.path(),
            interrupted: &|| false,
        };
        assert_eq!(ensure(&fake, &fake, &job).unwrap(), first);
        main.write(".bazelversion", "three");
        main.commit();
        let third = warm(&fake, &main, state.path()).unwrap();
        let mut tags = fake.tags();
        tags.sort();
        let mut want = vec![first, third];
        want.sort();
        assert_eq!(tags, want, "{second} goes");
    }

    #[test]
    fn a_commit_that_main_does_not_have_is_refused() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        main.git(&["checkout", "-q", "-b", "work"]);
        main.write("src/lib.rs", "two");
        main.commit();
        let why = warm(&fake, &main, state.path()).unwrap_err();
        assert!(why.contains("not a commit of main"), "{why}");
        // Not even when an image of the same key is there.
        fake.tags.lock().unwrap().push(format!("kiln-warm:{}", main.key()));
        assert!(warm(&fake, &main, state.path()).is_err());
        assert_eq!(fake.log(), Vec::<String>::new());
    }

    #[test]
    fn the_key_changes_with_the_uid_and_with_any_command_of_the_build() {
        let main = Main::new();
        let host = main.host();
        assert_ne!(image_key(&host, "HEAD", "sha256:t", 2002).unwrap(), main.key());
        let commands = recipe(2001);
        assert_eq!(key_with(&host, "HEAD", "sha256:t", &commands).unwrap(), main.key());
        for at in 0..commands.len() {
            let mut changed = commands.clone();
            changed[at].push("--more".into());
            assert_ne!(key_with(&host, "HEAD", "sha256:t", &changed).unwrap(), main.key(), "{:?}", commands[at]);
        }
    }

    #[test]
    fn every_command_of_a_build_is_in_what_the_key_hashes() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        warm(&fake, &main, state.path()).unwrap();
        let (sha, repo) = (main.head(), main.dir.path().to_string_lossy().into_owned());
        let hashed: Vec<String> = recipe(2001).iter().map(|c| c.join(" ")).collect();
        let ran: Vec<String> = fake
            .log()
            .iter()
            .filter(|l| l.starts_with("exec "))
            .map(|l| l.split_once("] ").unwrap().1.replace(&sha, "<commit>").replace(&repo, "<repo>"))
            .collect();
        assert!(ran.len() > 20);
        for command in ran {
            assert!(hashed.contains(&command), "{command}");
        }
    }

    #[test]
    fn an_image_others_were_used_after_while_it_was_committed_is_kept() {
        let (main, state) = (Main::new(), tempfile::tempdir().unwrap());
        let fake = Fake { used_during_commit: Some(state.path().to_path_buf()), ..Fake::default() };
        let tag = warm(&fake, &main, state.path()).unwrap();
        let tags = fake.tags();
        assert!(tags.contains(&tag) && tags.len() == KEPT, "{tags:?}");
    }

    fn main_warm<'a>(fake: &'a Fake, state: &Path) -> MainWarm<&'a Fake> {
        MainWarm { images: fake, toolchain: "kiln-toolchain:3".into(), main_ref: "main".into(), state_dir: state.to_path_buf() }
    }

    #[test]
    fn a_jobs_base_is_where_its_head_left_main_as_main_has_it() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let fork = main.head();
        main.git(&["checkout", "-q", "-b", "work"]);
        main.write("src/lib.rs", "two");
        main.commit();
        let head = main.head();
        main.git(&["checkout", "-q", "main"]);
        main.write("src/other.rs", "merged later");
        main.commit();
        let warm = main_warm(&fake, state.path());
        let dir = main.dir.path();
        assert_eq!(warm.base_of(dir, dir, Some(&head)).unwrap(), fork);
        // With no head named, the workspace's own, whatever the refs of the workspace say main is.
        let clone = tempfile::tempdir().unwrap();
        main.git(&["clone", "-q", ".", clone.path().to_str().unwrap()]);
        main.git(&["-C", clone.path().to_str().unwrap(), "checkout", "-q", &head]);
        main.git(&["-C", clone.path().to_str().unwrap(), "update-ref", "refs/heads/main", &head]);
        assert_eq!(warm.base_of(dir, clone.path(), None).unwrap(), fork);
        assert!(warm.base_of(dir, dir, Some(&"f".repeat(40))).is_err());
    }

    #[test]
    fn a_jobs_image_is_ensured_for_its_base_on_the_configured_main() {
        let (main, state, fake) = (Main::new(), tempfile::tempdir().unwrap(), Fake::default());
        let warm = main_warm(&fake, state.path());
        let tag = warm.image(&fake, main.dir.path(), &main.head(), 4, "8g", 2001).unwrap();
        assert_eq!(tag, format!("kiln-warm:{}", main.key()));
        assert!(warm.exists(&tag) && !warm.exists("kiln-warm:other"));
        main.git(&["checkout", "-q", "-b", "work"]);
        main.write("src/lib.rs", "two");
        main.commit();
        assert!(warm.image(&fake, main.dir.path(), &main.head(), 4, "8g", 2001).unwrap_err().contains("not a commit of main"));
    }

    #[test]
    fn the_built_targets_are_those_of_cityloom_s_scripts() {
        let Some(root) = crate::shared::testutil::cityloom_root() else { return };
        let script = std::fs::read_to_string(root.join("scripts/ci/bazel.sh")).unwrap();
        let case = |name: &str| script.split_once(&format!("  {name})\n")).unwrap().1.split_once(";;").unwrap().0.to_string();
        let wasm = case("wasm");
        let listed = wasm.split_once("targets=(//").unwrap().1.split_once(')').unwrap().0;
        assert_eq!(format!("//{listed}").split_whitespace().collect::<Vec<_>>(), WASM_TARGETS);
        let browser = case("browser");
        for target in BINDGEN.iter().chain(&PROGRAMS) {
            assert!(browser.split_whitespace().any(|w| w == *target), "{target}");
        }
    }

    #[test]
    fn the_hosts_are_the_policys_warm_and_gate_lists() {
        const DATA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/policy/data.json"));
        let data: serde_json::Value = serde_json::from_str(DATA).unwrap();
        let mut policy: Vec<&str> = ["warm_image_hosts", "registries"].iter().flat_map(|k| data[k].as_array().unwrap()).map(|v| v.as_str().unwrap()).collect();
        let mut ours = REGISTRIES.to_vec();
        policy.sort_unstable();
        policy.dedup();
        ours.sort_unstable();
        assert_eq!(ours, policy);
        // The proof asks for the first one: a warm-only host, so a policy without the warm list is told at once.
        assert!(data["warm_image_hosts"].as_array().unwrap().iter().any(|h| h == REGISTRIES[0]));
        assert!(!data["registries"].as_array().unwrap().iter().any(|h| h == REGISTRIES[0]));
    }
}
