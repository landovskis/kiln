//! Network policy of a sandbox and the `sbx create` argument vector (RULING 8, in the task report).
//!
//! What `sbx` can do: rules are global or scoped to one sandbox; a deny beats an allow; the global policy is the
//! user's (here `default-deny-all`, but it may be allow-all or balanced). There is no per-sandbox default mode, so
//! "only these hosts" cannot be built from a sandbox-scoped deny of everything plus allows. The construction is:
//!
//! * `Network::None`: a sandbox-scoped deny of `**` (at creation with `--deny-network`, or added by `set_network`),
//!   which beats every allow, the sandbox's own provider rules included; the allow rules that Kiln added are
//!   removed; the result is checked with `sbx policy check`, and a host still allowed is an error.
//! * `Network::Registries(hosts)`: sandbox-scoped allow rules for the hosts. Only sound while the global default
//!   denies, so `set_network` first checks that an unlisted canary host is denied for the sandbox and refuses
//!   otherwise.
//! * `Network::Provider`: whatever a station sandbox has (the provider's own kit rules); no extra flag. As a
//!   `set_network` target it is the one transition RULING 12 defines: from a sandbox this process created with
//!   `Registries`, remove exactly the registry allow rules and prove that every registry is denied and the provider
//!   is still allowed. Used by the model sandboxes that are provisioned (they must reach their provider, not the registries).

use std::path::{Path, PathBuf};

use super::{CommandRunner, ExecOutput, Network, QUICK_TIMEOUT, SandboxError, SandboxSpec, Sbx, failure};

/// A host nothing allows: a Registries sandbox must be denied it, and a None sandbox a registry.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
const CANARY_UNLISTED: &str = "kiln-canary.invalid";
/// The model provider, which a deny of everything must also cut.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
const PROVIDER_HOST: &str = "api.anthropic.com:443";
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
const CANARY_REGISTRY: &str = "registry.npmjs.org";
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
const ALL_HOSTS: &str = "**";

/// A host `sbx policy allow network` takes, as `host` or `host:port`: dot-separated labels of letters, digits and
/// `-` (at least two, none empty, none starting or ending with `-`), nothing that widens the rule or splits the argument.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) && matches!(p.parse::<u32>(), Ok(1..=65535)));
    let labels: Vec<&str> = name.split('.').collect();
    port_ok
        && labels.len() >= 2
        && labels.iter().all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// A path `sbx create` takes as `HOST:TARGET:ro`: absolute, and without the `:` that separates the parts.
pub(crate) fn valid_mount_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains([':', '\n', '\0']) && !path.split('/').any(|part| part == "..")
}

/// The repository's own git directory when `source` is a linked worktree (its `.git` is a file reading
/// `gitdir: <repo>/.git/worktrees/<name>`), else `None`. `sbx create --clone` refuses a worktree.
pub(crate) fn worktree_common_dir(source: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(source.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
    let parent = gitdir.parent()?;
    (parent.file_name()? == "worktrees").then(|| parent.parent().map(Path::to_path_buf)).flatten()
}

/// Where a linked worktree is mounted, read-only, in its sandbox: only the sandbox's own clone is made from it.
pub(crate) const SOURCE_MOUNT: &str = "/opt/kiln/source";

/// The empty host directory that a worktree's sandbox gets as its workspace, since `sbx` mounts its workspace read-write
/// and the worktree may not be that. `Sbx::create` makes it and `Sbx::remove` deletes it, with whatever was left in it;
/// the prefix keeps it apart from anything else in the temporary directory.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
pub(crate) fn workspace_stub(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("kiln-sandbox-workspace-{name}"))
}

/// The root commands that make a sandbox's own clone of the mounted worktree at `target`: every ref of the repository as
/// it is (so `origin/<base>` is the host's remote-tracking ref, not its local branch), the worktree's branch checked out,
/// and a git directory and objects of its own. A station's commits stay in it until they are exported as a bundle and
/// imported; nothing in the sandbox can write to the host's worktree or git directory, which are mounted read-only.
pub(crate) fn clone_worktree(target: &str) -> Vec<Vec<String>> {
    clone_steps(SOURCE_MOUNT, target)
}

/// `clone_worktree` from `source`. `--no-local` reads the source through git's transport only (no copy of its object
/// files), so no ownership exception is needed; `--mirror` takes every ref and the source's HEAD, which is the worktree's
/// branch.
fn clone_steps(source: &str, target: &str) -> Vec<Vec<String>> {
    let git_dir = format!("{target}/.git");
    let steps: [Vec<&str>; 3] = [
        vec!["git", "clone", "--quiet", "--no-local", "--mirror", source, &git_dir],
        vec!["git", "--git-dir", &git_dir, "config", "--bool", "core.bare", "false"],
        // The index and the files of HEAD; a fresh clone has neither, so nothing is lost.
        vec!["git", "-C", target, "read-tree", "--reset", "-u", "HEAD"],
    ];
    steps.into_iter().map(|step| step.into_iter().map(String::from).collect()).collect()
}

/// The `sbx create` argument vector. A spec with the default network and no mounts gives exactly the vector the
/// station sandboxes always had. A linked worktree cannot be cloned by `sbx`, and a mounted one would be written to (as
/// would the repository's git directory, which its `.git` file points to): the worktree is mounted read-only at
/// `SOURCE_MOUNT` and the git directory read-only at its own path, the workspace is an empty directory of the sandbox's
/// own, and the sandbox's clone is made from the mount (`clone_worktree`).
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
pub(super) fn create_args(spec: &SandboxSpec) -> Result<Vec<String>, SandboxError> {
    let mut args: Vec<String> = ["create", "claude"].iter().map(|s| s.to_string()).collect();
    let common = worktree_common_dir(&spec.source_repo);
    match &common {
        Some(common) => {
            let (stub, work, common) = (workspace_stub(&spec.name), spec.source_repo.to_string_lossy(), common.to_string_lossy());
            let stub = stub.to_string_lossy();
            for (what, path) in [("the sandbox's workspace", &stub), ("the worktree", &work), ("the repository's git directory", &common)] {
                if !valid_mount_path(path) {
                    return Err(SandboxError::Failed(format!("{what} needs an absolute path without ':' or '..': {path}")));
                }
            }
            args.extend([stub.into_owned(), format!("{work}:{SOURCE_MOUNT}:ro"), format!("{common}:ro")]);
        }
        None => args.push(spec.source_repo.to_string_lossy().into_owned()),
    }
    for (host, inside) in &spec.read_only_mounts {
        let host = host.to_string_lossy();
        if !valid_mount_path(&host) || !valid_mount_path(inside) {
            return Err(SandboxError::Failed(format!("a read-only mount needs absolute paths without ':' or '..': {host} -> {inside}")));
        }
        args.push(format!("{host}:{inside}:ro"));
    }
    if common.is_none() {
        args.push("--clone".into());
    }
    if let Some(template) = &spec.image {
        if template.starts_with('-') || template.contains(char::is_whitespace) {
            return Err(SandboxError::Failed(format!("not an image name: {template}")));
        }
        args.extend(["--template".to_string(), template.clone(), "--pull".into(), "never".into()]);
    }
    let tail = ["--name", &spec.name, "--skills", "off", "--static-mcp", "none", "--cpus", &spec.cpus.to_string(), "--memory", &spec.memory];
    args.extend(tail.iter().map(|s| s.to_string()));
    if spec.network == Network::None {
        args.extend(["--deny-network".to_string(), ALL_HOSTS.to_string()]);
    }
    args.push("--no-progress".into());
    Ok(args)
}

/// What the check of one host in one sandbox says.
///
/// `sbx` exits 0 for an allowed host and 1 for a denied one, with the same JSON either way. Exit 1 counts only as the
/// answer "denied" (JSON `allowed: false`); any other status, or an exit 1 whose JSON says allowed, is an error, so a
/// failing `sbx` is never read as a denial.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
fn allowed(output: &ExecOutput) -> Result<bool, SandboxError> {
    if !matches!(output.status, 0 | 1) {
        return Err(SandboxError::Failed(failure("policy check", output)));
    }
    let answer: serde_json::Value = serde_json::from_str(&output.stdout)
        .map_err(|e| SandboxError::Failed(format!("{}: sbx policy check gave no answer: {e}", failure("policy check", output))))?;
    let allowed = answer["allowed"].as_bool().ok_or_else(|| SandboxError::Failed("sbx policy check did not say allowed or not".into()))?;
    if allowed && output.status == 1 {
        return Err(SandboxError::Failed(failure("policy check", output)));
    }
    Ok(allowed)
}

/// The hosts to prove denied: those of the non-editable allow rules (a wildcard's label replaced by a canary name; an
/// entry that is still a pattern is skipped), `PROVIDER_HOST` and the registry canary. In order, without repeats.
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
fn surviving_targets(rules: &[serde_json::Value]) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    let kit = rules.iter().filter(|r| r["decision"] == "allow" && r["editable"] != true);
    for resource in kit.filter_map(|r| r["resources"].as_array()).flatten().filter_map(|v| v.as_str()) {
        let concrete = match resource.strip_prefix("**.").or_else(|| resource.strip_prefix("*.")) {
            Some(rest) => format!("kiln-canary.{rest}"),
            None => resource.to_string(),
        };
        if !concrete.contains(['*', '?', '[', '\\']) {
            targets.push(concrete);
        }
    }
    targets.extend([PROVIDER_HOST.to_string(), CANARY_REGISTRY.to_string()]);
    let mut seen = std::collections::HashSet::new();
    targets.retain(|t| seen.insert(t.clone()));
    targets
}

/// What this process knows about the sandboxes it made with registries (the state RULING 12's transition needs; it is
/// never inferred from what `sbx` lists).
#[derive(Debug, Default)]
#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
pub(super) struct RegistryState {
    /// Created with `Network::Registries`, and not yet moved on to the provider.
    created: std::collections::HashSet<String>,
    /// The hosts `set_network(Registries)` allowed, by sandbox.
    allowed: std::collections::HashMap<String, Vec<String>>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "Task 15 removes sbx"))]
impl<R: CommandRunner> Sbx<R> {
    fn state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.registries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The sandbox is gone or closed for good: nothing is known of its registries any more.
    pub(super) fn forget(&self, name: &str) {
        let mut state = self.state();
        state.created.remove(name);
        state.allowed.remove(name);
    }

    /// Called once a sandbox was created.
    pub(super) fn note_created(&self, spec: &SandboxSpec) {
        if matches!(spec.network, Network::Registries(_)) {
            self.state().created.insert(spec.name.clone());
        }
    }

    /// RULING 12: from a sandbox created with registries to the provider alone. The registry allow rules (those whose every
    /// resource is a host this process allowed) are removed by id; then every registry host must be denied over tcp and udp
    /// and the provider allowed, or this is an error and the caller destroys the sandbox. One try only.
    fn registries_to_provider(&self, name: &str) -> Result<(), SandboxError> {
        let hosts = {
            let mut state = self.state();
            if !state.created.remove(name) {
                return Err(SandboxError::Failed("the provider-only network is set only on a sandbox created with registries".into()));
            }
            // Allowed to this sandbox by this process, or it is not one whose registries are known to be the ones to remove.
            state.allowed.remove(name).ok_or_else(|| SandboxError::Failed("no registries were allowed to this sandbox".into()))?
        };
        let rules = self.scoped_rules(name)?;
        let ours = |rule: &&serde_json::Value| {
            rule["decision"] == "allow"
                && rule["editable"] == true
                && rule["resources"].as_array().is_some_and(|l| !l.is_empty() && l.iter().all(|r| r.as_str().is_some_and(|r| hosts.iter().any(|h| h == r))))
        };
        for rule in rules.iter().filter(ours) {
            let id = rule["id"].as_str().ok_or_else(|| SandboxError::Failed("a policy rule has no id".into()))?;
            self.ok(&["policy", "rm", "network", "--sandbox", name, "--id", id, "--force"])?;
        }
        for host in &hosts {
            for protocol in ["tcp", "udp"] {
                if self.host_allowed_on(name, host, protocol)? {
                    return Err(SandboxError::Failed(format!("the sandbox can still reach {host} over {protocol} after the registries were removed")));
                }
            }
        }
        if !self.host_allowed_on(name, PROVIDER_HOST, "tcp")? {
            return Err(SandboxError::Failed(format!("the sandbox cannot reach {PROVIDER_HOST} after the registries were removed")));
        }
        Ok(())
    }

    fn ok(&self, args: &[&str]) -> Result<ExecOutput, SandboxError> {
        let output = self.sbx(args, QUICK_TIMEOUT)?;
        if output.status == 0 { Ok(output) } else { Err(SandboxError::Failed(failure(args[0], &output))) }
    }

    fn host_allowed(&self, name: &str, host: &str) -> Result<bool, SandboxError> {
        allowed(&self.sbx(&["policy", "check", "network", "--json", "--sandbox", name, host], QUICK_TIMEOUT)?)
    }

    /// Whether `host` is allowed for the sandbox on `protocol` (`tcp` or `udp`).
    fn host_allowed_on(&self, name: &str, host: &str, protocol: &str) -> Result<bool, SandboxError> {
        allowed(&self.sbx(&["policy", "check", "network", "--json", "--sandbox", name, "--protocol", protocol, host], QUICK_TIMEOUT)?)
    }

    /// The sandbox-scoped network rules that apply to `name`.
    fn scoped_rules(&self, name: &str) -> Result<Vec<serde_json::Value>, SandboxError> {
        let output = self.ok(&["policy", "ls", name, "--json", "--type", "network"])?;
        let listing: serde_json::Value =
            serde_json::from_str(&output.stdout).map_err(|e| SandboxError::Failed(format!("sbx policy ls gave no listing: {e}")))?;
        let scope = format!("sandbox:{name}");
        let rules = listing["rules"].as_array().ok_or_else(|| SandboxError::Failed("sbx policy ls gave no rules".into()))?;
        Ok(rules.iter().filter(|r| r["scope"] == scope.as_str() && r["resource_type"] == "network").cloned().collect())
    }

    pub(super) fn apply_network(&self, name: &str, network: &Network) -> Result<(), SandboxError> {
        match network {
            Network::Provider => self.registries_to_provider(name),
            Network::Registries(hosts) => {
                if hosts.is_empty() || !hosts.iter().all(|h| valid_host(h)) {
                    return Err(SandboxError::Failed("the registry hosts must be host or host:port names of at least two labels (no wildcards)".into()));
                }
                if self.state().allowed.contains_key(name) {
                    return Err(SandboxError::Failed("registries are allowed to a sandbox once".into()));
                }
                // Registries is only as strict as the GLOBAL default: sbx has no per-sandbox default mode, so the allow
                // rules add to whatever the global policy and the sandbox's kit (provider) rules already let through.
                // Those stay during the fetch. Without a deny-by-default global policy this would not be "only these
                // hosts" (and the canary check refuses it).
                if self.host_allowed(name, CANARY_UNLISTED)? {
                    return Err(SandboxError::Failed("the global network policy does not deny by default: no registries-only sandbox".into()));
                }
                self.ok(&["policy", "allow", "network", "--sandbox", name, &hosts.join(",")])?;
                self.state().allowed.insert(name.to_string(), hosts.clone());
                Ok(())
            }
            Network::None => {
                // Closed for good: the transition to the provider is no longer open to it, whatever follows.
                self.forget(name);
                let rules = self.scoped_rules(name)?;
                let denied_all = |protocol: &str| {
                    rules.iter().any(|r| {
                        r["decision"] == "deny"
                            && r["resources"].as_array().is_some_and(|l| l.iter().any(|h| h == ALL_HOSTS))
                            && r["actions"].as_array().is_some_and(|a| a.iter().any(|x| x == format!("net:connect:{protocol}").as_str()))
                    })
                };
                // The deny first: from that moment nothing is reachable, whatever else fails. A deny of one protocol
                // does not stand in for the other.
                if !(denied_all("tcp") && denied_all("udp")) {
                    self.ok(&["policy", "deny", "network", "--sandbox", name, ALL_HOSTS, "--protocol", "tcp,udp"])?;
                }
                // Then the allow rules Kiln added (editable); the kit's own provider rules are not editable.
                for rule in rules.iter().filter(|r| r["decision"] == "allow" && r["editable"] == true) {
                    let id = rule["id"].as_str().ok_or_else(|| SandboxError::Failed("a policy rule has no id".into()))?;
                    self.ok(&["policy", "rm", "network", "--sandbox", name, "--id", id, "--force"])?;
                }
                // The proof is what the deny had to override: every host a rule that stays (the kit's provider
                // allows) lets through, the provider itself, and a registry. All must be denied, on tcp and udp.
                for target in surviving_targets(&rules) {
                    for protocol in ["tcp", "udp"] {
                        if self.host_allowed_on(name, &target, protocol)? {
                            return Err(SandboxError::Failed(format!("the sandbox can still reach {target} over {protocol} after set_network none")));
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{Caller, Sandbox};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    struct Fake {
        calls: RefCell<Vec<Vec<String>>>,
        answers: RefCell<VecDeque<Result<ExecOutput, SandboxError>>>,
    }
    impl Fake {
        fn new(answers: Vec<Result<ExecOutput, SandboxError>>) -> Fake {
            Fake { calls: RefCell::default(), answers: RefCell::new(answers.into()) }
        }
        fn argv(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|c| c.join(" ")).collect()
        }
    }
    impl CommandRunner for &Fake {
        fn run(&self, program: &str, args: &[String], _: Option<&str>, _: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!(program, "sbx");
            self.calls.borrow_mut().push(args.to_vec());
            self.answers.borrow_mut().pop_front().expect("an unexpected extra call")
        }
    }
    fn out(status: i32, stdout: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status, stdout: stdout.into(), stderr: String::new() })
    }
    fn spec(network: Network) -> SandboxSpec {
        SandboxSpec {
            name: "g1".into(),
            source_repo: "/src/repo".into(),
            cpus: 2,
            memory: "4g".into(),
            network,
            read_only_mounts: vec![],
            image: None,
            caller: Caller::station(None, "test"),
            database: false,
        }
    }
    const DENIED: &str = r#"{"allowed": false, "target": "x:443"}"#;
    const ALLOWED: &str = r#"{"allowed": true, "target": "x:443"}"#;
    /// `sbx policy ls g1 --json`: the kit's own rule (not editable) and a rule Kiln added.
    const RULES: &str = r#"{"rules": [
      {"id": "kit1", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": false, "resources": ["api.anthropic.com:443"]},
      {"id": "mine1", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": true, "resources": ["registry.npmjs.org"]},
      {"id": "global", "scope": "global", "resource_type": "network", "decision": "deny", "editable": false, "resources": ["**"]}]}"#;

    #[test]
    fn a_template_is_created_from_without_pulling() {
        let mut spec = spec(Network::default());
        spec.image = Some("kiln-toolchain:1".into());
        let args = create_args(&spec).unwrap();
        let at = args.iter().position(|a| a == "--template").unwrap();
        assert_eq!(&args[at..at + 4], ["--template", "kiln-toolchain:1", "--pull", "never"]);
        spec.image = Some("--evil".into());
        assert!(create_args(&spec).is_err());
        spec.image = None;
        assert!(!create_args(&spec).unwrap().iter().any(|a| a == "--template"));
    }

    #[test]
    fn a_denied_check_exits_1_with_its_answer_and_that_is_not_an_error() {
        let out = |status: i32, allowed: bool| ExecOutput { status, stdout: format!("{{\"allowed\": {allowed}}}"), stderr: String::new() };
        assert_eq!(allowed(&out(0, true)), Ok(true));
        assert_eq!(allowed(&out(1, false)), Ok(false));
        assert!(allowed(&out(1, true)).is_err(), "an exit 1 that says allowed contradicts itself");
        assert_eq!(allowed(&out(0, false)), Ok(false));
        assert!(allowed(&out(2, false)).is_err());
        assert!(allowed(&ExecOutput { status: 1, stdout: String::new(), stderr: "boom".into() }).is_err(), "no JSON is no answer");
    }

    #[test]
    fn a_linked_worktree_and_its_git_directory_are_mounted_read_only_beside_an_empty_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("main");
        let work = dir.path().join("worktrees").join("clm-1");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join(".git"), format!("gitdir: {}/.git/worktrees/clm-1\n", repo.display())).unwrap();
        let spec = SandboxSpec {
            name: "n".into(),
            source_repo: work.clone(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::default(),
            read_only_mounts: vec![("/opt/main".into(), "/opt/kiln/main".into())],
            image: None,
            caller: Caller::station(None, "test"),
            database: false,
        };
        let args = create_args(&spec).unwrap();
        assert!(!args.iter().any(|a| a == "--clone"), "{args:?}");
        let (work, common) = (work.to_string_lossy().into_owned(), format!("{}/.git", repo.display()));
        assert_eq!(
            args[2..6],
            [
                workspace_stub("n").to_string_lossy().into_owned(),
                format!("{work}:{SOURCE_MOUNT}:ro"),
                format!("{common}:ro"),
                "/opt/main:/opt/kiln/main:ro".to_string()
            ]
        );
        // Neither the worktree nor the repository's git directory is mounted writable, at any place.
        let writable = |path: &str| args.iter().any(|a| a == path || (a.starts_with(&format!("{path}:")) && !a.ends_with(":ro")));
        assert!(!writable(&work) && !writable(&common), "{args:?}");
        // A plain repository (a `.git` directory) is still cloned.
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        let spec = SandboxSpec { source_repo: plain, ..spec };
        assert!(create_args(&spec).unwrap().iter().any(|a| a == "--clone"));
    }

    /// Runs `git` in `dir` with Kiln's test identity and no global or system configuration.
    fn git(dir: &Path, args: &[&str]) -> String {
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

    /// Runs one root step of the clone as an argument vector, as `sbx exec` would.
    fn run_step(step: &[String]) {
        let out = std::process::Command::new(&step[0]).args(&step[1..]).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(out.status.success(), "{step:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn the_sandbox_clone_is_made_from_the_mount_alone() {
        let steps = clone_worktree("/work/repo");
        assert_eq!(steps[0], ["git", "clone", "--quiet", "--no-local", "--mirror", SOURCE_MOUNT, "/work/repo/.git"]);
        assert!(steps.iter().all(|step| step[0] == "git"), "{steps:?}");
    }

    #[test]
    fn the_clone_of_a_worktree_has_its_refs_and_branch_and_its_commits_stay_in_the_clone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "main moves on"]);
        // The remote-tracking ref the stations are told to diff against ("Base ref: origin/main") is not the local main.
        git(&repo, &["update-ref", "refs/remotes/origin/main", &base]);
        git(&repo, &["tag", "v1", &base]);
        let work = dir.path().join("worktrees").join("clm-1");
        git(&repo, &["worktree", "add", "-q", "-b", "alex/clm-1", &work.to_string_lossy(), &base]);
        std::fs::write(work.join("b.txt"), "two\n").unwrap();
        git(&work, &["add", "b.txt"]);
        git(&work, &["commit", "-q", "-m", "work"]);
        let refs = |at: &Path| git(at, &["for-each-ref", "--format=%(refname) %(objectname)"]);
        let (host_refs, host_head) = (refs(&repo), git(&work, &["rev-parse", "HEAD"]));

        let clone = dir.path().join("sandbox").join("clone");
        for step in clone_steps(&work.to_string_lossy(), &clone.to_string_lossy()) {
            run_step(&step);
        }
        assert_eq!(refs(&clone), host_refs, "every ref of the host, as it is");
        assert_eq!(git(&clone, &["symbolic-ref", "HEAD"]), "refs/heads/alex/clm-1");
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&clone, &["status", "--porcelain"]), "", "the worktree's files, checked out and clean");
        assert_eq!(std::fs::read_to_string(clone.join("b.txt")).unwrap(), "two\n");
        assert!(clone.join(".git").is_dir(), "a git directory of its own, not a link to the host's");
        assert!(!clone.join(".git/objects/info/alternates").exists(), "no objects borrowed from the host");

        // A station stages and commits in the clone: the host's branch, index and refs do not move.
        std::fs::write(clone.join("c.txt"), "three\n").unwrap();
        git(&clone, &["add", "c.txt"]);
        git(&clone, &["commit", "-q", "-m", "station"]);
        assert_ne!(git(&clone, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), host_head);
        assert_eq!(git(&work, &["status", "--porcelain"]), "");
        assert_eq!(refs(&repo), host_refs);
    }

    #[test]
    fn create_with_no_network_builds_the_deny_all_arguments() {
        let args = create_args(&spec(Network::None)).unwrap();
        let text = args.join(" ");
        assert!(text.contains("--deny-network **"), "{text}");
        assert!(!text.contains("--allow-network") && !text.contains("--publish"));
        assert_eq!(args.last().unwrap(), "--no-progress");
        let mounted = SandboxSpec { read_only_mounts: vec![("/opt/main".into(), "/opt/kiln/main".into())], ..spec(Network::None) };
        assert_eq!(create_args(&mounted).unwrap()[3], "/opt/main:/opt/kiln/main:ro");
        for bad in [("rel", "/in"), ("/h:x", "/in"), ("/h", "/in:rw"), ("/h", "/in/../x")] {
            let bad = SandboxSpec { read_only_mounts: vec![(bad.0.into(), bad.1.into())], ..spec(Network::None) };
            assert!(create_args(&bad).is_err());
        }
    }

    #[test]
    fn existing_station_sandboxes_are_unchanged() {
        let expected: Vec<String> = "create claude /src/repo --clone --name g1 --skills off --static-mcp none --cpus 2 --memory 4g --no-progress"
            .split(' ')
            .map(String::from)
            .collect();
        assert_eq!(create_args(&spec(Network::Provider)).unwrap(), expected);
        assert_eq!(Network::default(), Network::Provider);
        // And a registries sandbox is created the same way: its allow rules come from set_network.
        assert_eq!(create_args(&spec(Network::Registries(vec!["registry.npmjs.org".into()]))).unwrap(), expected);
    }

    #[test]
    fn registries_are_allowed_only_while_fetching() {
        let fake = Fake::new(vec![out(0, DENIED), out(0, "")]);
        let sbx = Sbx::new(&fake);
        sbx.set_network("g1", &Network::Registries(vec!["registry.npmjs.org".into(), "crates.io:443".into()])).unwrap();
        assert_eq!(
            fake.argv(),
            ["policy check network --json --sandbox g1 kiln-canary.invalid", "policy allow network --sandbox g1 registry.npmjs.org,crates.io:443"]
        );
        // A global policy that allows the canary is not deny-by-default: refused, and nothing is allowed.
        let fake = Fake::new(vec![out(0, ALLOWED)]);
        assert!(matches!(Sbx::new(&fake).set_network("g1", &Network::Registries(vec!["crates.io".into()])), Err(SandboxError::Failed(_))));
        assert_eq!(fake.calls.borrow().len(), 1);
        // Hosts that widen the rule or split the argument are refused before any call.
        for bad in ["**", "*.io", "a b.com", "-x.com", "a,b.com", "", "localhost"] {
            let fake = Fake::new(vec![]);
            assert!(Sbx::new(&fake).set_network("g1", &Network::Registries(vec![bad.into()])).is_err(), "{bad}");
        }
        assert!(Sbx::new(&Fake::new(vec![])).set_network("g1", &Network::Registries(vec![])).is_err());
    }

    const CHECK: &str = "policy check network --json --sandbox g1 --protocol";

    /// Four denied answers: api.anthropic.com and registry.npmjs.org, tcp and udp.
    fn all_denied() -> Vec<Result<ExecOutput, SandboxError>> {
        vec![out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, DENIED)]
    }

    #[test]
    fn set_network_none_removes_the_rules() {
        let mut answers = vec![out(0, RULES), out(0, ""), out(0, "")];
        answers.extend(all_denied());
        let fake = Fake::new(answers);
        Sbx::new(&fake).set_network("g1", &Network::None).unwrap();
        assert_eq!(
            fake.argv(),
            [
                "policy ls g1 --json --type network",
                "policy deny network --sandbox g1 ** --protocol tcp,udp",
                "policy rm network --sandbox g1 --id mine1 --force",
                &format!("{CHECK} tcp api.anthropic.com:443"),
                &format!("{CHECK} udp api.anthropic.com:443"),
                &format!("{CHECK} tcp registry.npmjs.org"),
                &format!("{CHECK} udp registry.npmjs.org"),
            ]
        );
        // The kit's rule (not editable) and the global one are never removed.
        assert!(!fake.argv().iter().any(|a| a.contains("rm") && (a.contains("kit1") || a.contains("global"))));
    }

    #[test]
    fn a_failed_set_network_fails_closed() {
        // The deny cannot be added: an error, so the caller must not run branch code.
        let fake = Fake::new(vec![out(0, RULES), out(1, "")]);
        assert!(matches!(Sbx::new(&fake).set_network("g1", &Network::None), Err(SandboxError::Failed(_))));
        // A rule that cannot be removed.
        let fake = Fake::new(vec![out(0, RULES), out(0, ""), out(1, "")]);
        assert!(Sbx::new(&fake).set_network("g1", &Network::None).is_err());
        // An unreadable listing or check, and a timeout.
        assert!(Sbx::new(&Fake::new(vec![out(0, "not json")])).set_network("g1", &Network::None).is_err());
        assert!(Sbx::new(&Fake::new(vec![out(0, RULES), out(0, ""), out(0, ""), out(0, "{}")])).set_network("g1", &Network::None).is_err());
        assert_eq!(Sbx::new(&Fake::new(vec![Err(SandboxError::TimedOut)])).set_network("g1", &Network::None), Err(SandboxError::TimedOut));
        // The provider is not a state a sandbox never created with registries can be put into (RULING 12).
        assert!(Sbx::new(&Fake::new(vec![])).set_network("g1", &Network::Provider).is_err());
    }

    #[test]
    fn an_ignored_deny_is_an_error_whichever_check_shows_it() {
        // The provider host stays allowed (the `**` deny did nothing): on tcp, or on udp only.
        for allowed_at in [0, 1] {
            let mut answers = vec![out(0, RULES), out(0, ""), out(0, "")];
            answers.extend((0..2).map(|i| out(0, if i == allowed_at { ALLOWED } else { DENIED })));
            let err = Sbx::new(&Fake::new(answers)).set_network("g1", &Network::None).unwrap_err();
            assert!(matches!(&err, SandboxError::Failed(m) if m.contains("api.anthropic.com")), "{err:?}");
        }
        // The registry canary alone being allowed is an error too.
        let mut answers = vec![out(0, RULES), out(0, ""), out(0, ""), out(0, DENIED), out(0, DENIED), out(0, ALLOWED)];
        answers.truncate(6);
        assert!(Sbx::new(&Fake::new(answers)).set_network("g1", &Network::None).is_err());
    }

    #[test]
    fn a_kit_allow_that_stays_allowed_is_an_error_and_wildcards_get_a_canary_label() {
        let rules = r#"{"rules": [
          {"id": "k", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": false,
           "actions": ["net:connect:tcp"], "resources": ["foo.example.com", "*.wild.example.org:443", "**", "a?.x.com"]}]}"#;
        let targets = surviving_targets(&serde_json::from_str::<serde_json::Value>(rules).unwrap()["rules"].as_array().unwrap().clone());
        assert_eq!(targets, ["foo.example.com", "kiln-canary.wild.example.org:443", "api.anthropic.com:443", "registry.npmjs.org"]);
        let fake = Fake::new(vec![out(0, rules), out(0, ""), out(0, ALLOWED)]);
        let err = Sbx::new(&fake).set_network("g1", &Network::None).unwrap_err();
        assert!(matches!(&err, SandboxError::Failed(m) if m.contains("foo.example.com")), "{err:?}");
        assert_eq!(fake.argv()[2], format!("{CHECK} tcp foo.example.com"));
    }

    #[test]
    fn a_none_sandbox_already_denied_on_both_protocols_is_not_denied_twice_but_a_tcp_only_deny_is_added_to() {
        let deny = |actions: &str| {
            format!(
                r#"{{"rules": [{{"id": "d", "scope": "sandbox:g1", "resource_type": "network", "decision": "deny", "editable": true, "actions": {actions}, "resources": ["**"]}}]}}"#
            )
        };
        let mut answers = vec![out(0, &deny(r#"["net:connect:tcp", "net:connect:udp"]"#))];
        answers.extend(all_denied());
        let fake = Fake::new(answers);
        Sbx::new(&fake).set_network("g1", &Network::None).unwrap();
        assert_eq!(fake.calls.borrow().len(), 5);
        let mut answers = vec![out(0, &deny(r#"["net:connect:tcp"]"#)), out(0, "")];
        answers.extend(all_denied());
        let fake = Fake::new(answers);
        Sbx::new(&fake).set_network("g1", &Network::None).unwrap();
        assert!(fake.argv()[1].starts_with("policy deny network --sandbox g1 ** --protocol tcp,udp"));
    }

    #[test]
    fn registry_hosts_are_host_or_host_port_names() {
        for good in ["registry.npmjs.org", "crates.io:443", "static.crates.io", "a-b.c1.io:65535"] {
            assert!(valid_host(good), "{good}");
        }
        for bad in [
            "",
            "localhost",
            "a..b.com",
            ".a.com",
            "a.com.",
            "a.com:",
            "a.com:0",
            "a.com:65536",
            "a.com:80:81",
            "a.com:x",
            "-a.com",
            "a-.com",
            "*.a.com",
            "a_b.com",
            "a.com/x",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn provision_sh_has_valid_bash_syntax() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let out = std::process::Command::new("bash").arg("-n").arg(&script).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = std::fs::read_to_string(&script).unwrap();
        assert!(text.contains("set -euo pipefail"));
        // The sandbox's database is made on the shared Postgres by `Sandbox::create`: the script prints no URL.
        assert!(!text.contains("DATABASE_URL"));
    }

    #[test]
    fn provision_sh_takes_only_a_role_and_checks_it_first() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        for args in [vec![], vec!["other"], vec!["gate", "extra"], vec![""], vec!["gate;id"]] {
            let out = std::process::Command::new("bash").arg(&script).args(&args).output().unwrap();
            assert_eq!(out.status.code(), Some(64), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty(), "no output on stdout for a refused argument");
        }
        // The check precedes everything with a side effect.
        let text = std::fs::read_to_string(&script).unwrap();
        let check = text.find("gate | app) ;;").unwrap();
        for effect in ["rustup", "mkdir", "ln -s", "rm -rf"] {
            assert!(text.find(effect).unwrap() > check, "{effect} before the role check");
        }
    }

    #[test]
    fn provision_sh_leaves_the_clone_before_any_tool_and_never_writes_through_a_symlink() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let text = std::fs::read_to_string(&script).unwrap();
        let cd = text.lines().position(|l| l == "cd /").expect("the script leaves the clone with `cd /`");
        // EVERY invocation of a tool that reads configuration from the working directory is after the `cd /`.
        let mut seen = 0;
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with('#') {
                continue;
            }
            if code.contains("cargo ") || code.contains("npx ") || code.contains("npm ") || code.contains("rustup ") || code.contains("rustc ") {
                seen += 1;
                assert!(n > cd, "line {} runs a tool before `cd /`: {line}", n + 1);
            }
        }
        assert!(seen >= 1, "expected the tool check, saw {seen}");
        let first_tool = text.lines().position(|l| l.contains("the image's toolchain")).expect("the toolchain check");
        for var in ["CARGO_HOME", "RUSTUP_HOME", "npm_config_userconfig", "npm_config_cache"] {
            assert!(text.lines().position(|l| l.starts_with(&format!("export {var}="))).is_some_and(|n| n < first_tool), "{var}");
        }
        // Every write into the clone goes through the checked helpers.
        for (n, line) in text.lines().enumerate() {
            if line.contains("WORKSPACE_DIR") && (line.contains("ln -s") || line.contains("mkdir") || line.contains("install ")) {
                panic!("line {} writes into the clone directly: {line}", n + 1);
            }
        }
        assert!(text.contains("-L \"$path\"") && text.contains("clone_dir \"$WORKSPACE_DIR/web/data\""));
    }

    #[test]
    fn a_hostile_cargo_config_in_the_working_directory_has_no_effect_on_a_refused_run() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox/provision.sh");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cargo")).unwrap();
        let config = dir.path().join(".cargo/config.toml");
        std::fs::write(&config, "[build]\nrustc-wrapper = \"/nonexistent/hostile\"\n").unwrap();
        std::fs::write(dir.path().join(".npmrc"), "registry=http://hostile.invalid/\n").unwrap();
        let out = std::process::Command::new("bash").arg(&script).arg("bad").current_dir(dir.path()).output().unwrap();
        assert_eq!(out.status.code(), Some(64));
        assert!(out.stdout.is_empty());
        let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, [".cargo", ".npmrc"], "nothing was added to the directory");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[build]\nrustc-wrapper = \"/nonexistent/hostile\"\n");
    }

    // ---- RULING 12: Registries -> Provider, for the model sandboxes that are provisioned.

    const REG_RULES: &str = r#"{"rules": [
      {"id": "kit1", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": false, "resources": ["api.anthropic.com:443"]},
      {"id": "reg1", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": true, "resources": ["registry.npmjs.org", "crates.io:443"]},
      {"id": "other", "scope": "sandbox:g1", "resource_type": "network", "decision": "allow", "editable": true, "resources": ["example.org"]}]}"#;

    /// A sandbox created with registries whose rules were allowed, as the provisioned model sandbox is.
    fn with_registries(rest: Vec<Result<ExecOutput, SandboxError>>) -> Fake {
        let mut answers = vec![out(0, ""), out(0, DENIED), out(0, "")];
        answers.extend(rest);
        Fake::new(answers)
    }
    fn registries() -> Network {
        Network::Registries(vec!["registry.npmjs.org".into(), "crates.io:443".into()])
    }
    fn made_with_registries(sbx: &Sbx<&Fake>) {
        sbx.create(&spec(registries())).unwrap();
        sbx.set_network("g1", &registries()).unwrap();
    }

    #[test]
    fn set_network_provider_from_registries_removes_only_the_registry_rules_and_proves_it() {
        // ls, rm reg1 only, then every registry host denied on tcp and udp, then the provider allowed.
        let fake = with_registries(vec![out(0, REG_RULES), out(0, ""), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, ALLOWED)]);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        let before = fake.calls.borrow().len();
        sbx.set_network("g1", &Network::Provider).unwrap();
        let argv = fake.argv();
        assert_eq!(
            argv[before..],
            [
                "policy ls g1 --json --type network".to_string(),
                "policy rm network --sandbox g1 --id reg1 --force".to_string(),
                format!("{CHECK} tcp registry.npmjs.org"),
                format!("{CHECK} udp registry.npmjs.org"),
                format!("{CHECK} tcp crates.io:443"),
                format!("{CHECK} udp crates.io:443"),
                format!("{CHECK} tcp api.anthropic.com:443"),
            ]
        );
        // No deny is added (the provider must stay reachable), and neither the kit's rule nor an unrelated one is removed.
        assert!(!argv[before..].iter().any(|a| a.contains("policy deny") || a.contains("kit1") || a.contains("other")));
        // The transition happens once.
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
    }

    #[test]
    fn set_network_provider_fails_closed_when_a_registry_stays_reachable() {
        // Over tcp, or over udp only, on the first or the second host.
        for (at, host) in [(0, "registry.npmjs.org"), (1, "registry.npmjs.org"), (2, "crates.io:443"), (3, "crates.io:443")] {
            let checks: Vec<_> = (0..4).map(|i| out(0, if i == at { ALLOWED } else { DENIED })).collect();
            let fake = with_registries([vec![out(0, REG_RULES), out(0, "")], checks, vec![out(0, ALLOWED)]].concat());
            let sbx = Sbx::new(&fake);
            made_with_registries(&sbx);
            let err = sbx.set_network("g1", &Network::Provider).unwrap_err();
            assert!(matches!(&err, SandboxError::Failed(m) if m.contains(host)), "{at}: {err:?}");
            // A failed transition cannot be retried into success.
            assert!(sbx.set_network("g1", &Network::Provider).is_err());
        }
        // A rule that cannot be removed, an unreadable listing and a timeout are errors as well.
        for answers in [vec![out(0, REG_RULES), out(1, "")], vec![out(0, "not json")], vec![Err(SandboxError::TimedOut)]] {
            let fake = with_registries(answers);
            let sbx = Sbx::new(&fake);
            made_with_registries(&sbx);
            assert!(sbx.set_network("g1", &Network::Provider).is_err());
        }
    }

    #[test]
    fn set_network_provider_fails_closed_when_the_provider_is_blocked() {
        let fake = with_registries(vec![out(0, REG_RULES), out(0, ""), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, DENIED)]);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        let err = sbx.set_network("g1", &Network::Provider).unwrap_err();
        assert!(matches!(&err, SandboxError::Failed(m) if m.contains("api.anthropic.com")), "{err:?}");
        // An answer that says neither way is not a yes.
        let fake = with_registries(vec![out(0, REG_RULES), out(0, ""), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, DENIED), out(0, "{}")]);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
    }

    #[test]
    fn set_network_provider_from_any_other_sandbox_is_refused() {
        // Never created here.
        let fake = Fake::new(vec![]);
        assert!(Sbx::new(&fake).set_network("g1", &Network::Provider).is_err());
        assert!(fake.calls.borrow().is_empty(), "nothing is asked of sbx");
        // Created as a station sandbox, as a none sandbox, or with registries under another name.
        for network in [Network::Provider, Network::None, registries()] {
            let fake = Fake::new(vec![out(0, ""), out(0, DENIED), out(0, "")]);
            let sbx = Sbx::new(&fake);
            sbx.create(&SandboxSpec { name: if network == registries() { "other".into() } else { "g1".into() }, ..spec(network) }).unwrap();
            let before = fake.calls.borrow().len();
            assert!(sbx.set_network("g1", &Network::Provider).is_err());
            assert_eq!(fake.calls.borrow().len(), before, "refused before any call");
        }
        // A create that failed leaves nothing to transition.
        let fake = Fake::new(vec![out(1, "")]);
        let sbx = Sbx::new(&fake);
        assert!(sbx.create(&spec(registries())).is_err());
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
    }

    #[test]
    fn a_created_sandbox_whose_registries_were_never_allowed_is_refused_the_provider() {
        let fake = Fake::new(vec![out(0, "")]);
        let sbx = Sbx::new(&fake);
        sbx.create(&spec(registries())).unwrap();
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
        assert_eq!(fake.calls.borrow().len(), 1, "refused before any policy call");
    }

    #[test]
    fn registries_cannot_be_allowed_twice_for_one_sandbox() {
        let fake = Fake::new(vec![out(0, ""), out(0, DENIED), out(0, "")]);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        let before = fake.calls.borrow().len();
        assert!(sbx.set_network("g1", &Network::Registries(vec!["crates.io".into()])).is_err());
        assert_eq!(fake.calls.borrow().len(), before, "refused before any policy call");
    }

    #[test]
    fn removing_or_closing_a_sandbox_forgets_what_was_known_of_its_registries() {
        // remove
        let fake = Fake::new(vec![out(0, ""), out(0, DENIED), out(0, ""), out(0, "")]);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        sbx.remove("g1").unwrap();
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
        // none
        let mut answers = vec![out(0, ""), out(0, DENIED), out(0, ""), out(0, RULES), out(0, ""), out(0, "")];
        answers.extend(all_denied());
        let fake = Fake::new(answers);
        let sbx = Sbx::new(&fake);
        made_with_registries(&sbx);
        sbx.set_network("g1", &Network::None).unwrap();
        let before = fake.calls.borrow().len();
        assert!(sbx.set_network("g1", &Network::Provider).is_err());
        assert_eq!(fake.calls.borrow().len(), before);
    }
}
