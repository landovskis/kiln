//! The sandbox a station or a gate runs in: what it is created with, what it may reach, and what Kiln asks of it.
//!
//! Only the interface lives here. The `kiln-runtime` crate implements it over Docker, and its tests use recording fakes.
//! Every branch and every station output is untrusted, so the contract fails closed: a sandbox that cannot change its
//! network refuses to, and the caller then runs no branch code in it.

use std::path::PathBuf;
use std::time::Duration;

/// What a sandbox may reach.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Network {
    /// Nothing (a sandbox-scoped deny of every host).
    None,
    /// Exactly these package-registry hosts (`host` or `host:port`), for the fetch step.
    Registries(Vec<String>),
    /// The model provider and the two crates.io download hosts, for the implementer's run: it may add a crate.
    ProviderAndCrates,
    /// The model provider only, as the station sandboxes have it. As a `set_network` target: from a sandbox created with `Registries`, the registry rules removed
    /// and the provider still allowed (RULING 12).
    #[default]
    Provider,
}

/// What kind of run asks for a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRole {
    Gate,
    Station,
}

/// Who a sandbox is for: the work item (none for a run that has none, such as ideation), the kind of run and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub work_item: Option<String>,
    pub role: CallerRole,
    /// The gate step (`red`, `green`, `app`) or the station key as `[runner.stations.<key>]` names it.
    pub name: String,
}

impl Caller {
    pub fn gate(work_item: &str, step: &str) -> Caller {
        Caller { work_item: Some(work_item.to_string()), role: CallerRole::Gate, name: step.to_string() }
    }

    pub fn station(work_item: Option<&str>, station: &str) -> Caller {
        Caller { work_item: work_item.map(str::to_string), role: CallerRole::Station, name: station.to_string() }
    }
}

/// What a sandbox is created from and with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    pub name: String,
    pub source_repo: PathBuf,
    pub cpus: u32,
    pub memory: String,
    pub network: Network,
    /// Host path -> in-sandbox path, mounted read-only beside the sandbox's own clone of `source_repo`.
    pub read_only_mounts: Vec<(PathBuf, String)>,
    /// A local image to use instead of the backend's own (`[sandbox].image`); it is never pulled.
    pub image: Option<String>,
    /// Who the sandbox is for.
    pub caller: Caller,
    /// Whether the sandbox gets a throwaway database: gates and provisioned stations.
    pub database: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Who a command runs as. `Uid` is passed as the decimal number, so the user
/// need not be in the image.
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

/// Follows a command while it runs. It only looks: it is given nothing that could change the command, its timeout or what
/// an interrupt does to it. Both methods are called on the thread that asked for the command, though, so they must be
/// quick: while one runs nothing checks on the command, a kill that falls due waits for it, and a command that ends
/// meanwhile counts as finished even if that was after its deadline.
pub trait Watch {
    /// One whole line of the command's standard output, without its line ending (`\n` or `\r\n`). A command that is killed
    /// (timeout, interrupt) may leave a last line unfinished; that one is not delivered.
    fn line(&mut self, line: &str);
    /// Called at every poll, about every 10 ms while the command runs, with output or without.
    fn tick(&mut self);
}

pub trait Sandbox {
    fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError>;
    /// Changes what a sandbox can reach, after the fetch step (`Network::None`, or `Network::Provider` for a model sandbox created with
    /// registries: RULING 12) or for it (`Network::Registries`).
    /// An `Err` means the network may be open: the caller must not run branch code in the sandbox. The default
    /// refuses, so an implementation that cannot do it fails closed.
    fn set_network(&self, _name: &str, _network: &Network) -> Result<(), SandboxError> {
        Err(SandboxError::Failed("this sandbox cannot change its network".into()))
    }
    /// Runs `argv` in the sandbox. `env` is passed in a file only Kiln's user can read, never
    /// in an argument, but everything in the sandbox can read it: nothing may be put here that the
    /// sandbox must not know (a host's credential). `workdir` is the directory inside the sandbox.
    fn exec(
        &self,
        name: &str,
        user: ExecUser,
        env: &[(String, String)],
        workdir: Option<&str>,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, SandboxError>;
    /// `exec` that shows `watch` the standard output as it arrives; all of it is still returned. The default, for an
    /// implementation that cannot stream, runs `exec` and then hands over the lines: no ticks, and none on an error.
    #[allow(clippy::too_many_arguments)]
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
        let output = self.exec(name, user, env, workdir, argv, timeout)?;
        output.stdout.lines().for_each(|line| watch.line(line));
        Ok(output)
    }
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
    /// The `DATABASE_URL` of the database `create` made for a sandbox whose spec asked for one (`SandboxSpec::database`). It
    /// holds the password of the work item's role: it goes only into the sandbox's environment, never into an argument
    /// vector, a log or an error text. The default has none.
    fn database_url(&self, _name: &str) -> Result<String, SandboxError> {
        Err(SandboxError::Failed("no database".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    /// Records each `exec`; implements only what the trait requires.
    #[derive(Default)]
    struct Fake {
        execs: RefCell<Vec<(String, ExecUser, Vec<String>)>>,
    }

    impl Sandbox for Fake {
        fn create(&self, _spec: &SandboxSpec) -> Result<(), SandboxError> {
            Ok(())
        }
        fn exec(
            &self,
            name: &str,
            user: ExecUser,
            _env: &[(String, String)],
            _workdir: Option<&str>,
            argv: &[String],
            _timeout: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            self.execs.borrow_mut().push((name.to_string(), user, argv.to_vec()));
            Ok(ExecOutput { status: 0, stdout: "ran".into(), stderr: String::new() })
        }
        fn remove(&self, _name: &str) -> Result<(), SandboxError> {
            Ok(())
        }
        fn list_named(&self, _prefix: &str) -> Result<Vec<String>, SandboxError> {
            Ok(Vec::new())
        }
        fn put_file(&self, _name: &str, _dest: &str, _bytes: &[u8]) -> Result<(), SandboxError> {
            Ok(())
        }
        fn get_file(&self, _name: &str, _src: &str, _max: u64) -> Result<Vec<u8>, SandboxError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn a_sandbox_that_cannot_change_its_network_refuses_so_branch_code_never_runs_with_it_open() {
        let fake = Fake::default();
        for network in [Network::None, Network::Provider, Network::Registries(vec!["registry.npmjs.org".into()])] {
            assert!(matches!(fake.set_network("s", &network), Err(SandboxError::Failed(_))), "{network:?}");
        }
    }

    #[test]
    fn a_sandbox_that_makes_no_database_has_no_database_url() {
        assert_eq!(Fake::default().database_url("s"), Err(SandboxError::Failed("no database".into())));
    }

    #[test]
    fn a_shielded_exec_is_a_plain_exec_unless_the_sandbox_says_otherwise() {
        let fake = Fake::default();
        let argv = vec!["pkill".to_string(), "claude".to_string()];
        let out = fake.exec_shielded("s", ExecUser::Uid(1001), &[], None, &argv, Duration::from_secs(5)).unwrap();
        assert_eq!(out.stdout, "ran");
        assert_eq!(*fake.execs.borrow(), [("s".to_string(), ExecUser::Uid(1001), argv)]);
    }

    #[test]
    fn a_watched_exec_is_an_exec_then_its_lines_unless_the_sandbox_says_otherwise() {
        struct Lines(Vec<String>);
        impl Watch for Lines {
            fn line(&mut self, line: &str) {
                self.0.push(line.to_string());
            }
            fn tick(&mut self) {}
        }
        let fake = Fake::default();
        let mut seen = Lines(Vec::new());
        let argv = vec!["claude".to_string()];
        let out = fake.exec_watched("s", ExecUser::Uid(1001), &[], None, &argv, Duration::from_secs(5), &mut seen).unwrap();
        assert_eq!(out.stdout, "ran");
        assert_eq!(seen.0, ["ran"]);
        assert_eq!(*fake.execs.borrow(), [("s".to_string(), ExecUser::Uid(1001), argv)]);
    }

    #[test]
    fn a_sandbox_is_offline_only_when_asked_and_reaches_its_provider_by_default() {
        assert_eq!(Network::default(), Network::Provider);
        let spec = SandboxSpec {
            name: "kiln-gate-1-a".into(),
            source_repo: "/srv/main".into(),
            cpus: 2,
            memory: "4g".into(),
            network: Network::None,
            read_only_mounts: vec![("/srv/tiles".into(), "/tiles".into())],
            image: None,
            caller: Caller::gate("WI-12", "red"),
            database: true,
        };
        assert_eq!(spec.clone(), spec);
    }

    #[test]
    fn a_caller_names_its_work_item_role_and_name() {
        assert_eq!(Caller::gate("WI-12", "red"), Caller { work_item: Some("WI-12".into()), role: CallerRole::Gate, name: "red".into() });
        assert_eq!(
            Caller::station(Some("WI-12"), "implement"),
            Caller { work_item: Some("WI-12".into()), role: CallerRole::Station, name: "implement".into() }
        );
        assert_eq!(Caller::station(None, "ideate").work_item, None);
    }

    #[test]
    fn the_trait_is_object_safe() {
        let boxed: Box<dyn Sandbox> = Box::new(Fake::default());
        assert_eq!(boxed.list_named("kiln-").unwrap(), Vec::<String>::new());
    }
}
