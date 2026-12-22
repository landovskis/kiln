//! What the stale sweeps remove beside the sandbox containers: Kiln's work-item networks that no sandbox is on any more,
//! and the database roles (with their databases) of work items Kiln no longer has.
//!
//! The work items Kiln still has are those with a worktree. Kiln's store keeps no row per workspace, so the worktree
//! folder itself is the record: `ensure_workspace` makes it (`<worktrees>/clm-<n>`) before any sandbox of its work item
//! exists, and removing it (`deploy::cleanup`) drops the work item's role. The folder `clm-<n>` is the work item `CLM-<n>`,
//! the issue identifier stations and gates put in their caller, so the spelling the role's name is hashed from.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::db::{Db, LiveWorkItems};
use super::docker_net::{DockerNetworks, ProxyAdmin};
use super::{CommandRunner, Process, SandboxError};
use crate::config::SandboxConfig;
use crate::implement::workspace::worktree_issue;
use crate::proxy::client::ProxyClient;

/// What a sweep removed, and what it could not do. Nothing in it stops the caller.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Swept {
    pub removed: Vec<String>,
    pub problems: Vec<String>,
}

/// The part of a stale sweep that is not the containers; run after them, so that their networks are idle by then.
pub(crate) trait StaleInfra {
    fn sweep(&self) -> Swept;
}

/// `StaleInfra` over Docker and the shared Postgres.
pub(crate) struct DockerStale<R: CommandRunner, P: ProxyAdmin> {
    networks: DockerNetworks<R, P>,
    db: Db<R>,
    /// The worktrees folder (`worktrees` in Kiln's configuration).
    worktrees: PathBuf,
    /// Seconds since the epoch.
    now: fn() -> i64,
}

impl DockerStale<Process, ProxyClient> {
    /// The sweep `[sandbox]` describes, for the work items whose worktrees are in `worktrees`.
    pub(crate) fn from_config(cfg: &SandboxConfig, worktrees: &Path) -> Result<DockerStale<Process, ProxyClient>, String> {
        let networks = DockerNetworks::new(Process, super::infra::proxy_client(cfg)?);
        Ok(DockerStale { networks, db: Db::from_config(Process, cfg)?, worktrees: worktrees.to_path_buf(), now: epoch_secs })
    }
}

impl<R: CommandRunner, P: ProxyAdmin> StaleInfra for DockerStale<R, P> {
    fn sweep(&self) -> Swept {
        let mut swept = self
            .networks
            .sweep_idle((self.now)())
            .unwrap_or_else(|e| Swept { removed: vec![], problems: vec![format!("the work item networks were not swept: {}", describe(&e))] });
        // `Db::sweep` looks the live work items up after it has listed the roles; a lookup that fails drops nothing.
        match self.db.sweep(|| live_work_items(&self.worktrees)) {
            Ok(dropped) => swept.removed.extend(dropped),
            Err(e) => swept.problems.push(format!("the database roles were not swept: {e}")),
        }
        swept
    }
}

/// The work items Kiln still has: one per worktree folder in `worktrees` (see the module's text). A folder that cannot be
/// read, or is not there, is an error, never an empty list: an empty list would have every role dropped.
pub(crate) fn live_work_items(worktrees: &Path) -> Result<LiveWorkItems, String> {
    let unreadable = |e: std::io::Error| format!("the worktrees folder {} cannot be read: {e}", worktrees.display());
    let mut work_items = Vec::new();
    for entry in std::fs::read_dir(worktrees).map_err(unreadable)? {
        if let Some(work_item) = entry.map_err(unreadable)?.file_name().to_str().and_then(worktree_issue) {
            work_items.push(work_item);
        }
    }
    work_items.sort();
    Ok(LiveWorkItems::from_lookup(work_items))
}

fn epoch_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0)
}

fn describe(error: &SandboxError) -> String {
    match error {
        SandboxError::Failed(why) => why.clone(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::registry::{Registration, State};
    use crate::sandbox::ExecOutput;
    use crate::sandbox::db::{DbLimits, role_name};
    use crate::shared::source::SecretString;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    /// Records each call (its argument vector and stdin) and answers from a queue.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<(Vec<String>, Option<String>)>>,
        answers: RefCell<VecDeque<ExecOutput>>,
    }

    impl CommandRunner for &Fake {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, _: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!(program, "docker");
            self.calls.borrow_mut().push((args.to_vec(), stdin.map(str::to_string)));
            Ok(self.answers.borrow_mut().pop_front().expect("an unexpected extra call"))
        }
    }

    /// The sweep never asks the proxy anything.
    struct NoProxy;

    impl ProxyAdmin for NoProxy {
        fn register(&self, _: &Registration) -> Result<(), String> {
            unreachable!()
        }
        fn set_state(&self, _: &str, _: State) -> Result<(), String> {
            unreachable!()
        }
        fn unregister(&self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn list(&self) -> Result<Vec<Registration>, String> {
            unreachable!()
        }
    }

    fn ok(stdout: &str) -> ExecOutput {
        ExecOutput { status: 0, stdout: stdout.into(), stderr: String::new() }
    }

    /// A role as the role listing gives it: its name in hex, on a line of its own.
    fn listed(role: &str) -> String {
        format!("{}\n", role.bytes().map(|b| format!("{b:02x}")).collect::<String>())
    }

    fn stale<'a>(fake: &'a Fake, worktrees: &Path) -> DockerStale<&'a Fake, NoProxy> {
        let db = Db::new(fake, SecretString::new("made-up-db-secret".into()), DbLimits::new(20, 600).unwrap());
        DockerStale { networks: DockerNetworks::new(fake, NoProxy), db, worktrees: worktrees.to_path_buf(), now: || 1_800_000_000 }
    }

    #[test]
    fn the_live_work_items_are_the_worktrees_spelled_as_their_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["clm-12", "clm-7", "clm-012", "clm-+3", "CLM-4", "clm-", "clm-x", "notes"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let live = live_work_items(dir.path()).unwrap();
        assert_eq!(live, LiveWorkItems::from_lookup(vec!["CLM-12".into(), "CLM-7".into()]));
        let err = live_work_items(&dir.path().join("missing")).unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
    }

    #[test]
    fn the_sweep_keeps_the_roles_of_work_items_with_a_worktree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("clm-12")).unwrap();
        let (kept, stale_role) = (role_name("CLM-12").unwrap(), role_name("CLM-13").unwrap());
        let fake = Fake::default();
        fake.answers.borrow_mut().extend([
            // No network of Kiln's.
            ok(""),
            // The roles.
            ok(&format!("{}{}", listed(&kept), listed(&stale_role))),
            // The stale role owns no database; then it is dropped.
            ok(""),
            ok(""),
        ]);
        let swept = stale(&fake, dir.path()).sweep();
        assert_eq!(swept, Swept { removed: vec![stale_role.clone()], problems: vec![] });
        let calls = fake.calls.borrow();
        assert_eq!(calls[0].0[..2], ["network".to_string(), "ls".to_string()], "the networks first");
        let drop = calls[3].1.as_deref().unwrap();
        assert!(drop.contains(&format!("DROP ROLE IF EXISTS \"{stale_role}\"")) && !drop.contains(&kept), "{drop}");
    }

    #[test]
    fn the_sweep_drops_no_role_when_the_lookup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        fake.answers.borrow_mut().extend([ok(""), ok(&listed(&role_name("CLM-13").unwrap()))]);
        // No worktrees folder: the lookup fails after the roles were listed.
        let swept = stale(&fake, &dir.path().join("missing")).sweep();
        assert_eq!(swept.removed, Vec::<String>::new());
        assert_eq!(swept.problems.len(), 1, "{:?}", swept.problems);
        assert!(swept.problems[0].contains("roles were not swept") && swept.problems[0].contains("cannot be read"), "{:?}", swept.problems);
        assert_eq!(fake.calls.borrow().len(), 2, "the network listing and the role listing, and nothing dropped");
    }
}
