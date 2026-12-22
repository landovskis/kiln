//! What the stale sweeps remove beside the sandbox containers: Kiln's work-item networks that no sandbox is on any more
//! (every sweep, `StaleInfra`), and the database roles (with their databases) of work items Kiln no longer has (the
//! daemon's pass only, `sweep_roles`).
//!
//! The work items Kiln still has are those with a worktree. Kiln's store keeps no row per workspace, so the worktree
//! folder itself is the record: `ensure_workspace` makes it (`<worktrees>/clm-<n>`) before any sandbox of its work item
//! exists, and removing it (`deploy::cleanup`) drops the work item's role. The folder `clm-<n>` is the work item `CLM-<n>`,
//! the issue identifier stations and gates put in their caller, so the spelling the role's name is hashed from.
//!
//! The database is shared by every repository on the host, and each paired repository has its own worktrees folder, so
//! the roles are swept only where every folder is known: the daemon, over all of them (`git::repos::worktree_folders`).
//! A command or a gate job knows its own repository's folder only, and would drop the roles of the others' live work
//! items, so its sweep leaves the roles alone.

use std::path::PathBuf;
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

/// The part of a command's or a gate job's stale sweep that is not the containers; run after them, so that their networks
/// are idle by then. It never touches the database roles (see the module's text).
pub(crate) trait StaleInfra {
    fn sweep(&self) -> Swept;
}

/// `StaleInfra` over Docker: the work-item networks no sandbox is on.
pub(crate) struct DockerStale<R: CommandRunner, P: ProxyAdmin> {
    networks: DockerNetworks<R, P>,
    /// Seconds since the epoch.
    now: fn() -> i64,
}

impl DockerStale<Process, ProxyClient> {
    /// The sweep `[sandbox]` describes.
    pub(crate) fn from_config(cfg: &SandboxConfig) -> Result<DockerStale<Process, ProxyClient>, String> {
        Ok(DockerStale { networks: DockerNetworks::new(Process, super::infra::proxy_client(cfg)?), now: epoch_secs })
    }
}

impl<R: CommandRunner, P: ProxyAdmin> StaleInfra for DockerStale<R, P> {
    fn sweep(&self) -> Swept {
        self.networks
            .sweep_idle((self.now)())
            .unwrap_or_else(|e| Swept { removed: vec![], problems: vec![format!("the work item networks were not swept: {}", describe(&e))] })
    }
}

/// Drops the roles, with their databases, of the work items that have no worktree in any of `worktree_folders` (every
/// worktrees folder on the host). For the daemon's pass only (see the module's text). `worktree_folders` is asked after
/// the roles are listed (`Db::sweep`); folders that cannot be named, or one that cannot be read, drop nothing.
///
/// One daemon per Docker host: a second daemon, of another configuration, on the same host shares the database but not
/// the worktrees folders, and its sweep would drop this one's live roles. That is not supported.
pub(crate) fn sweep_roles<R: CommandRunner>(db: &Db<R>, worktree_folders: impl FnOnce() -> Result<Vec<PathBuf>, String>) -> Swept {
    match db.sweep(|| live_work_items(&worktree_folders()?)) {
        Ok(removed) => Swept { removed, problems: vec![] },
        Err(e) => Swept { removed: vec![], problems: vec![format!("the database roles were not swept: {e}")] },
    }
}

/// The work items Kiln still has: one per worktree folder in any of `folders` (see the module's text). A folder that
/// cannot be read, or is not there, and no folder at all, are errors, never an empty list: an empty list would have every
/// role dropped.
pub(crate) fn live_work_items(folders: &[PathBuf]) -> Result<LiveWorkItems, String> {
    if folders.is_empty() {
        return Err("there is no worktrees folder to look in".to_string());
    }
    let mut work_items = Vec::new();
    for folder in folders {
        let unreadable = |e: std::io::Error| format!("the worktrees folder {} cannot be read: {e}", folder.display());
        for entry in std::fs::read_dir(folder).map_err(unreadable)? {
            if let Some(work_item) = entry.map_err(unreadable)?.file_name().to_str().and_then(worktree_issue) {
                work_items.push(work_item);
            }
        }
    }
    work_items.sort();
    work_items.dedup();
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

    fn stale(fake: &Fake) -> DockerStale<&Fake, NoProxy> {
        DockerStale { networks: DockerNetworks::new(fake, NoProxy), now: || 1_800_000_000 }
    }

    fn db(fake: &Fake) -> Db<&Fake> {
        Db::new(fake, SecretString::new("made-up-db-secret".into()), DbLimits::new(20, 600).unwrap())
    }

    #[test]
    fn the_live_work_items_are_the_worktrees_spelled_as_their_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["clm-12", "clm-7", "clm-012", "clm-+3", "CLM-4", "clm-", "clm-x", "notes"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let live = live_work_items(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(live, LiveWorkItems::from_lookup(vec!["CLM-12".into(), "CLM-7".into()]));
        let err = live_work_items(&[dir.path().join("missing")]).unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
        // No folder to look in is no lookup at all, never "no live work item".
        assert!(live_work_items(&[]).is_err());
    }

    #[test]
    fn the_live_work_items_are_those_of_every_worktrees_folder_and_one_unreadable_folder_fails_them_all() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(a.path().join("clm-12")).unwrap();
        std::fs::create_dir(b.path().join("clm-30")).unwrap();
        std::fs::create_dir(b.path().join("clm-12")).unwrap();
        let live = live_work_items(&[a.path().to_path_buf(), b.path().to_path_buf()]).unwrap();
        assert_eq!(live, LiveWorkItems::from_lookup(vec!["CLM-12".into(), "CLM-30".into()]));
        assert!(live_work_items(&[a.path().to_path_buf(), b.path().join("missing")]).is_err());
    }

    #[test]
    fn the_role_sweep_keeps_the_roles_of_work_items_with_a_worktree_in_any_folder() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(a.path().join("clm-12")).unwrap();
        // A live work item only in the second repository's folder.
        std::fs::create_dir(b.path().join("clm-30")).unwrap();
        let (first, second, stale_role) = (role_name("CLM-12").unwrap(), role_name("CLM-30").unwrap(), role_name("CLM-13").unwrap());
        let fake = Fake::default();
        fake.answers.borrow_mut().extend([
            // The roles.
            ok(&format!("{}{}{}", listed(&first), listed(&second), listed(&stale_role))),
            // The stale role owns no database; then it is dropped.
            ok(""),
            ok(""),
        ]);
        let folders = vec![a.path().to_path_buf(), b.path().to_path_buf()];
        let swept = sweep_roles(&db(&fake), || Ok(folders));
        assert_eq!(swept, Swept { removed: vec![stale_role.clone()], problems: vec![] });
        let calls = fake.calls.borrow();
        assert_eq!(calls.len(), 3, "{calls:?}");
        let drop = calls[2].1.as_deref().unwrap();
        assert!(drop.contains(&format!("DROP ROLE IF EXISTS \"{stale_role}\"")) && !drop.contains(&first) && !drop.contains(&second), "{drop}");
    }

    #[test]
    fn the_role_sweep_drops_nothing_when_the_folders_cannot_be_named_or_read() {
        let dir = tempfile::tempdir().unwrap();
        for folders in [Err("kiln.toml cannot be read".to_string()), Ok(vec![dir.path().to_path_buf(), dir.path().join("missing")])] {
            let fake = Fake::default();
            fake.answers.borrow_mut().extend([ok(&listed(&role_name("CLM-13").unwrap()))]);
            // The folders are looked up after the roles were listed.
            let swept = sweep_roles(&db(&fake), || folders);
            assert_eq!(swept.removed, Vec::<String>::new());
            assert_eq!(swept.problems.len(), 1, "{:?}", swept.problems);
            assert!(swept.problems[0].contains("roles were not swept"), "{:?}", swept.problems);
            assert_eq!(fake.calls.borrow().len(), 1, "the role listing, and nothing dropped");
        }
    }

    #[test]
    fn the_sweep_of_a_command_or_gate_job_sweeps_networks_and_no_database_role() {
        let fake = Fake::default();
        // No network of Kiln's.
        fake.answers.borrow_mut().extend([ok("")]);
        let swept = stale(&fake).sweep();
        assert_eq!(swept, Swept::default());
        let calls = fake.calls.borrow();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0[..2], ["network".to_string(), "ls".to_string()]);
        assert!(calls.iter().all(|(args, stdin)| !args.iter().any(|a| a.contains("psql")) && stdin.is_none()), "{calls:?}");
    }
}
