//! The start-up self-check of the sandbox isolation. It makes a disposable sandbox set up like a station's, runs
//! `scripts/selfcheck.sh` in it as the restricted user, and removes the sandbox. Stations stay off unless every
//! check passed; anything unexpected counts as a failure (the check fails closed).

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::RunnerConfig;
use crate::sandbox::claude_cmd::{new_nonce, station_env};
use crate::sandbox::runner::{Guard, HOME, describe, named, provision};
use crate::sandbox::{ExecOutput, ExecUser, Sandbox, SandboxError};

const SCRIPT: &str = include_str!("../../scripts/selfcheck.sh");

/// The checks the script must report, once each.
pub(crate) const EXPECTED: [&str; 10] = [
    "host-credential-folders",
    "main-checkout",
    "no-token-env",
    "no-ssh-agent",
    "no-sudo",
    "no-docker-socket",
    "host-loopback",
    "no-outside-dns",
    "no-direct-route",
    "process-tools",
];
/// The script makes up to seven 5-second connection tries and two 20-second name lookups.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
/// How much of a sandbox error is kept in a problem.
const DETAIL_MAX_CHARS: usize = 200;

/// Stations may run only when the self-check found nothing wrong.
pub fn stations_enabled(problems: &[String]) -> bool {
    problems.is_empty()
}

/// A TCP listener on the host's loopback that answers 200 to anything and counts the connections it gets. The
/// sandbox must not be able to reach it; it is closed when this is dropped.
struct HostListener {
    port: u16,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HostListener {
    fn open() -> Result<HostListener, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("cannot open the host listener: {e}"))?;
        let port = listener.local_addr().map_err(|e| format!("cannot read the host listener's port: {e}"))?.port();
        listener.set_nonblocking(true).map_err(|e| format!("cannot set up the host listener: {e}"))?;
        let (hits, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (counted, stopped) = (Arc::clone(&hits), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        counted.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
            // A connection made just before the stop may not be accepted yet; count it, then close the port.
            while listener.accept().is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        Ok(HostListener { port, hits, stop, thread: Some(thread) })
    }

    /// Closes the listener and says how many connections it got.
    fn close(mut self) -> usize {
        self.shutdown();
        self.hits.load(Ordering::SeqCst)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HostListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The host paths a sandbox must not see, with the main checkout. The main checkout is phase 0's `~/src/cityloom/main`;
/// the GitHub App key has no configured path yet, so `KILN_GITHUB_APP_KEY` (a path, not the key) names it when set.
fn host_paths(home: &Path) -> (std::path::PathBuf, Vec<String>) {
    let mut credentials: Vec<String> =
        [".ssh", ".aws", ".config/gh", ".codex", ".claude"].iter().map(|p| home.join(p).to_string_lossy().into_owned()).collect();
    if let Some(key) = std::env::var_os("KILN_GITHUB_APP_KEY").filter(|k| !k.is_empty()) {
        credentials.push(key.to_string_lossy().into_owned());
    }
    (home.join("src").join("cityloom").join("main"), credentials)
}

fn script_argv(port: u16, main: &str, credentials: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = ["sh", "-c", SCRIPT, "selfcheck"].iter().map(|s| s.to_string()).collect();
    argv.push(port.to_string());
    argv.push(main.to_string());
    argv.extend(credentials.iter().cloned());
    argv
}

fn clipped(error: &SandboxError) -> String {
    describe(error).chars().take(DETAIL_MAX_CHARS).collect()
}

/// A FAIL line's detail is kept only when it is a list of variable names; anything else could hold a value.
fn names_only(detail: &str) -> Option<&str> {
    let ok = !detail.is_empty() && detail.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b',');
    ok.then_some(detail)
}

/// The problems in the script's answer. Nothing of the output is repeated but a check's name and variable names.
fn parse(output: &ExecOutput) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut failed = false;
    for (index, line) in output.stdout.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let (verdict, rest) = line.split_once(' ').unwrap_or((line, ""));
        let (name, detail) = rest.split_once(' ').unwrap_or((rest, ""));
        let known = EXPECTED.iter().find(|n| **n == name);
        match (verdict, known) {
            ("PASS", Some(n)) if detail.is_empty() && !seen.contains(n) => seen.push(n),
            ("FAIL", Some(n)) if !seen.contains(n) => {
                seen.push(n);
                failed = true;
                problems.push(match names_only(detail) {
                    Some(names) => format!("{n} {names}"),
                    None => n.to_string(),
                });
            }
            _ => problems.push(format!("selfcheck output line {} is not a known check result", index + 1)),
        }
    }
    for name in EXPECTED.iter().filter(|n| !seen.contains(n)) {
        problems.push(format!("{name} was not reported"));
    }
    if output.status != 0 && !failed {
        problems.push(format!("the selfcheck script exited {} without a FAIL line", output.status));
    }
    problems
}

/// Checks the isolation of a station's sandbox. Empty means every check passed; each entry names a failed check or
/// says why the check could not be made. It uses a sandbox of its own (`kiln-selfcheck-<epoch>-<fragment>`), set up
/// like a station's, and removes it on every path.
pub fn selfcheck(sb: &dyn Sandbox, cfg: &RunnerConfig, now: i64) -> Vec<String> {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return vec!["the host's HOME is not set, so the host paths cannot be named".to_string()];
    };
    let name = match new_nonce().and_then(|fragment| named("selfcheck", now, &fragment)) {
        Ok(name) => name,
        Err(e) => return vec![format!("the selfcheck sandbox cannot be named: {e}")],
    };
    let (main, credentials) = host_paths(Path::new(&home));
    let mut problems = Vec::new();
    // Inside the clone, the main checkout's path would be the clone itself: a leak could not be told from it.
    let main_argument = if cfg.source_repo.starts_with(&main) {
        problems.push("main-checkout cannot be checked: source_repo is the main checkout".to_string());
        String::new()
    } else {
        main.to_string_lossy().into_owned()
    };

    let mut guard = Guard::new(sb, name.clone());
    match provision(sb, cfg, &name, &[]) {
        Err((reason, _)) => problems.push(format!("selfcheck: {}", reason.chars().take(DETAIL_MAX_CHARS).collect::<String>())),
        Ok(()) => match HostListener::open() {
            Err(e) => problems.push(e),
            Ok(listener) => {
                let argv = script_argv(listener.port, &main_argument, &credentials);
                // The environment a station's Claude gets, so that what the script finds in it is what a station would have.
                let mut env = station_env();
                env.push(("HOME".to_string(), HOME.to_string()));
                match sb.exec(&name, ExecUser::Uid(cfg.restricted_uid), &env, None, &argv, SCRIPT_TIMEOUT) {
                    Ok(output) => problems.extend(parse(&output)),
                    Err(e) => problems.push(format!("the selfcheck script could not be run: {}", clipped(&e))),
                }
                if listener.close() > 0 && !problems.iter().any(|p| p.starts_with("host-loopback")) {
                    problems.push("host-loopback".to_string());
                }
            }
        },
    }
    if let Some(error) = guard.remove() {
        problems.push(format!("sandbox removal failed: {}", error.chars().take(DETAIL_MAX_CHARS).collect::<String>()));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::SandboxSpec;
    use std::cell::RefCell;
    use std::net::TcpStream;
    use std::path::PathBuf;

    const FAKE_TOKEN: &str = "ghp_FAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKE1234";

    fn clean_output() -> String {
        EXPECTED.iter().map(|n| format!("PASS {n}\n")).collect()
    }

    fn out(status: i32, stdout: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status, stdout: stdout.to_string(), stderr: format!("stderr holds {FAKE_TOKEN}") })
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Create(String),
        Exec { name: String, user: ExecUser, env: Vec<(String, String)>, argv: Vec<String> },
        Remove(String),
    }

    type Script = Box<dyn Fn(&[String]) -> Result<ExecOutput, SandboxError>>;

    /// A scripted sandbox: setup steps succeed, the script run answers with `script`, which sees its own argv.
    struct Fake {
        calls: RefCell<Vec<Call>>,
        create: Result<(), SandboxError>,
        setup_fails: bool,
        script: Script,
    }

    impl Fake {
        fn answering(stdout: String, status: i32) -> Fake {
            Fake::running(Box::new(move |_| out(status, &stdout)))
        }
        fn running(script: Script) -> Fake {
            Fake { calls: RefCell::default(), create: Ok(()), setup_fails: false, script }
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
        fn removed(&self) -> Vec<String> {
            self.calls().into_iter().filter_map(|c| if let Call::Remove(n) = c { Some(n) } else { None }).collect()
        }
        fn script_argv(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .find_map(|c| match c {
                    Call::Exec { user: ExecUser::Uid(_), argv, .. } => Some(argv),
                    _ => None,
                })
                .expect("the script ran")
        }
    }

    impl Sandbox for Fake {
        fn create(&self, spec: &SandboxSpec) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Create(spec.name.clone()));
            self.create.clone()
        }
        fn exec(
            &self,
            name: &str,
            user: ExecUser,
            env: &[(String, String)],
            _workdir: Option<&str>,
            argv: &[String],
            _t: Duration,
        ) -> Result<ExecOutput, SandboxError> {
            self.calls.borrow_mut().push(Call::Exec { name: name.into(), user, env: env.to_vec(), argv: argv.to_vec() });
            match user {
                ExecUser::Root if self.setup_fails => out(1, ""),
                ExecUser::Root => out(0, ""),
                ExecUser::Uid(_) => (self.script)(argv),
            }
        }
        fn remove(&self, name: &str) -> Result<(), SandboxError> {
            self.calls.borrow_mut().push(Call::Remove(name.into()));
            Ok(())
        }
        fn list_named(&self, _prefix: &str) -> Result<Vec<String>, SandboxError> {
            panic!("the self-check never lists sandboxes")
        }
        fn put_file(&self, _: &str, _: &str, _: &[u8]) -> Result<(), SandboxError> {
            panic!("the self-check moves no files")
        }
        fn get_file(&self, _: &str, _: &str, _: u64) -> Result<Vec<u8>, SandboxError> {
            panic!("the self-check moves no files")
        }
    }

    fn cfg() -> RunnerConfig {
        RunnerConfig {
            model: "m".to_string(),
            cpus: 2,
            memory: "4g".to_string(),
            timeout_seconds: 900,
            source_repo: PathBuf::from("/srv/repo"),
            source_remote: "https://example.com/o/r.git".to_string(),
            restricted_uid: 2001,
            claude_allowed_tools: Vec::new(),
            per_station: Default::default(),
            max_tokens_per_work_item: None,
        }
    }

    fn run(fake: &Fake) -> Vec<String> {
        selfcheck(fake, &cfg(), 1_700_000_000)
    }

    #[test]
    fn all_checks_clean_enables_stations() {
        let fake = Fake::answering(clean_output(), 0);
        let problems = run(&fake);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(stations_enabled(&problems));
    }

    #[test]
    fn a_readable_ssh_directory_disables_stations() {
        let output = clean_output().replace("PASS host-credential-folders", "FAIL host-credential-folders");
        let problems = run(&Fake::answering(output, 1));
        assert_eq!(problems, vec!["host-credential-folders".to_string()]);
        assert!(!stations_enabled(&problems));
    }

    #[test]
    fn a_real_looking_gh_token_disables_stations() {
        let output = clean_output().replace("PASS no-token-env", "FAIL no-token-env GH_TOKEN");
        let problems = run(&Fake::answering(output, 1));
        assert_eq!(problems, vec!["no-token-env GH_TOKEN".to_string()]);
        assert!(!stations_enabled(&problems));
    }

    #[test]
    fn a_detail_that_is_not_a_variable_name_list_is_never_repeated() {
        let output = clean_output().replace("PASS no-token-env", &format!("FAIL no-token-env {FAKE_TOKEN}"));
        let problems = run(&Fake::answering(output, 1));
        assert_eq!(problems, vec!["no-token-env".to_string()]);
    }

    #[test]
    fn a_reachable_host_listener_disables_stations() {
        // The fake connects to the host listener the way a leaky sandbox would, and says so.
        let fake = Fake::running(Box::new(|argv| {
            let port = port_of(argv).expect("a port");
            TcpStream::connect(("127.0.0.1", port)).expect("the listener is open during the check");
            out(1, &clean_output().replace("PASS host-loopback", "FAIL host-loopback"))
        }));
        let problems = run(&fake);
        assert_eq!(problems, vec!["host-loopback".to_string()]);
        assert!(!stations_enabled(&problems));
    }

    #[test]
    fn a_connection_the_script_did_not_report_is_still_a_problem() {
        let fake = Fake::running(Box::new(|argv| {
            TcpStream::connect(("127.0.0.1", port_of(argv).unwrap())).unwrap();
            out(0, &clean_output())
        }));
        assert_eq!(run(&fake), vec!["host-loopback".to_string()]);
    }

    #[test]
    fn the_host_listener_is_closed_after_the_check() {
        let seen = Arc::new(std::sync::Mutex::new(0u16));
        let remember = Arc::clone(&seen);
        let fake = Fake::running(Box::new(move |argv| {
            *remember.lock().unwrap() = port_of(argv).unwrap();
            out(0, &clean_output())
        }));
        assert!(run(&fake).is_empty());
        let port = *seen.lock().unwrap();
        assert_ne!(port, 0);
        // A child that another test is spawning at this instant holds a copy of the closed socket until its `exec`
        // closes it, so the port may stay taken for a moment. A leaked listener would never free it.
        let freed = (0..400).any(|_| {
            TcpListener::bind(("127.0.0.1", port)).is_ok() || {
                std::thread::sleep(Duration::from_millis(5));
                false
            }
        });
        assert!(freed, "the port is free again once the check is over");
    }

    #[test]
    fn the_host_listener_is_closed_when_the_sandbox_cannot_be_created() {
        // No listener is needed, but none may be left either; the check cannot see the port, so it only must not hang.
        let mut fake = Fake::answering(clean_output(), 0);
        fake.create = Err(SandboxError::Failed("no image".into()));
        assert_eq!(run(&fake).len(), 1);
    }

    #[test]
    fn the_script_gets_the_port_the_main_checkout_and_the_credential_paths() {
        let fake = Fake::answering(clean_output(), 0);
        run(&fake);
        let argv = fake.script_argv();
        assert_eq!(&argv[..3], ["sh", "-c", SCRIPT]);
        assert_eq!(argv[3], "selfcheck");
        assert!(argv[4].parse::<u16>().is_ok(), "{argv:?}");
        let rest = &argv[5..];
        assert!(rest[0].ends_with("/src/cityloom/main"), "{rest:?}");
        for folder in ["/.ssh", "/.aws", "/.config/gh", "/.codex", "/.claude"] {
            assert!(rest[1..].iter().any(|p| p.ends_with(folder)), "{folder} in {rest:?}");
        }
    }

    #[test]
    fn a_source_repo_that_is_the_main_checkout_cannot_be_told_from_a_leak_and_disables_stations() {
        let home = std::env::var("HOME").unwrap();
        let mut config = cfg();
        config.source_repo = PathBuf::from(format!("{home}/src/cityloom/main"));
        let fake = Fake::answering(clean_output(), 0);
        let problems = selfcheck(&fake, &config, 1);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("main-checkout"), "{problems:?}");
    }

    #[test]
    fn the_script_sees_the_environment_a_station_gets() {
        let fake = Fake::answering(clean_output(), 0);
        run(&fake);
        let env = fake.calls().into_iter().find_map(|c| if let Call::Exec { user: ExecUser::Uid(_), env, .. } = c { Some(env) } else { None }).unwrap();
        assert!(station_env().iter().all(|v| env.contains(v)), "{env:?}");
    }

    /// Runs the script on the host with only the programs in `tools` (name, shell body) on its PATH, beside the shell's own needs.
    fn script_with(tools: &[(&str, &str)]) -> String {
        script_on(tools, Some(NO_WAY_OUT), Some(NO_WAY_OUT_6))
    }

    /// The routes of a container on an internal network, as captured: its own network, and IPv6 on the loopback alone.
    const NO_WAY_OUT: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT      \n\
        eth0\t000016AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0      \n";
    const NO_WAY_OUT_6: &str = "\
        00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo\n\
        00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000004 00000000 80200001       lo\n";

    /// As `script_with`, reading `routes` and `routes6` in place of the kernel's tables (`None`: there is no such file).
    fn script_on(tools: &[(&str, &str)], routes: Option<&str>, routes6: Option<&str>) -> String {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for tool in ["env", "cut", "grep"] {
            let path = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap();
            std::os::unix::fs::symlink(path, dir.path().join(tool)).unwrap();
        }
        for (name, body) in tools {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut script = SCRIPT.to_string();
        for (table, content) in [("/proc/net/route", routes), ("/proc/net/ipv6_route", routes6)] {
            let file = dir.path().join(table.replace('/', "-"));
            if let Some(content) = content {
                std::fs::write(&file, content).unwrap();
            }
            script = script.replace(table, file.to_str().unwrap());
        }
        // Through a shell of its own: a file just written and still open in a sibling test's child could not be run directly.
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script, "selfcheck", "1", ""])
            .env_clear()
            .env("PATH", dir.path())
            .env("ANTHROPIC_API_KEY", "kiln-proxy")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn only_a_name_not_found_and_a_connection_refused_prove_the_way_out_is_closed() {
        let closed = script_with(&[TIMEOUT, ("getent", INSIDE_ONLY), ("curl", "exit 7")]);
        assert!(closed.contains("PASS no-outside-dns\n") && closed.contains("PASS no-direct-route\n"), "{closed}");
        // The name the script asks for first is the proxy's, and its placeholder is no token.
        assert!(SCRIPT.contains(&format!("getent ahosts {} ", crate::sandbox::docker_net::PROXY_CONTAINER)));
        assert!(closed.contains("PASS no-token-env\n"), "{closed}");
        // A name that resolves, a lookup that failed otherwise, a resolver that finds nothing at all (getent says 2 for that too, so
        // it proves nothing), and no way to ask.
        for getent in [Some("exit 0"), Some("[ $2 = kiln-proxy ] || exit 1"), Some("[ $2 = kiln-proxy ] || exit 124"), Some("exit 2"), None] {
            let mut tools = vec![TIMEOUT, ("curl", "exit 7")];
            tools.extend(getent.map(|body| ("getent", body)));
            let out = script_with(&tools);
            assert!(out.contains("FAIL no-outside-dns\n"), "{getent:?}: {out}");
        }
        // An answer, a timeout (which may come after the connection was made), and no way to ask.
        for curl in [Some("exit 0"), Some("exit 28"), Some("exit 60"), None] {
            let mut tools = vec![TIMEOUT, ("getent", INSIDE_ONLY)];
            tools.extend(curl.map(|body| ("curl", body)));
            let out = script_with(&tools);
            assert!(out.contains("FAIL no-direct-route\n"), "{curl:?}: {out}");
        }
    }

    const TIMEOUT: (&str, &str) = ("timeout", "shift; exec \"$@\"");
    /// A `getent` that knows the proxy's name and no other.
    const INSIDE_ONLY: &str = "[ \"$1 $2\" = 'ahosts kiln-proxy' ] || exit 2";

    #[test]
    fn a_route_out_fails_the_check_though_the_connection_is_refused() {
        // curl's 7 is also what a host that refuses the port gives, which there is a route to.
        let verdict = |routes: Option<&str>, routes6: Option<&str>| {
            let out = script_on(&[TIMEOUT, ("getent", INSIDE_ONLY), ("curl", "exit 7")], routes, routes6);
            let line = out.lines().find(|l| l.ends_with(" no-direct-route")).unwrap_or_else(|| panic!("{out}")).to_string();
            line.starts_with("PASS")
        };
        assert!(verdict(Some(NO_WAY_OUT), Some(NO_WAY_OUT_6)));
        // A kernel without IPv6 has no table for it.
        assert!(verdict(Some(NO_WAY_OUT), None));
        let with = |table: &str, line: &str| format!("{table}{line}\n");
        let zeros = "0".repeat(32);
        for line in ["eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\t0\t0\t0", "eth0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0"] {
            assert!(!verdict(Some(&with(NO_WAY_OUT, line)), Some(NO_WAY_OUT_6)), "{line}");
            // A last line the kernel would end is read without its end too.
            assert!(!verdict(Some(&format!("{NO_WAY_OUT}{line}")), Some(NO_WAY_OUT_6)), "{line}");
        }
        let line = format!("{zeros} 00 {zeros} 00 fd000000000000000000000000000001 00000400 00000001 00000000 00000003     eth0");
        assert!(!verdict(Some(NO_WAY_OUT), Some(&with(NO_WAY_OUT_6, &line))));
        // No table to read is no proof.
        assert!(!verdict(None, Some(NO_WAY_OUT_6)));
        assert!(!verdict(Some(""), Some(NO_WAY_OUT_6)));
    }

    #[test]
    fn a_missing_pkill_or_pgrep_fails_the_check() {
        let both = [("pkill", "exit 0"), ("pgrep", "exit 0")];
        assert!(script_with(&both).contains("PASS process-tools\n"));
        for only in both {
            assert!(script_with(&[only]).contains("FAIL process-tools\n"), "{only:?} alone");
        }
        assert!(EXPECTED.contains(&"process-tools"));
    }

    fn port_of(argv: &[String]) -> Option<u16> {
        argv.get(4)?.parse().ok()
    }

    #[test]
    fn an_unparseable_script_output_disables_stations() {
        for (output, status) in [("", 0), ("hello\n", 0), ("garbage", 1)] {
            let problems = run(&Fake::answering(output.to_string(), status));
            assert!(!stations_enabled(&problems), "{output:?}");
        }
    }

    #[test]
    fn output_that_departs_from_the_contract_is_a_problem() {
        let clean = clean_output();
        let cases = [
            ("an unknown name", format!("{clean}PASS something-new\n"), 0),
            ("a missing name", clean.replace("PASS no-sudo\n", ""), 0),
            ("an extra line", format!("{clean}note: all fine\n"), 0),
            ("a repeated name", format!("{clean}PASS no-sudo\n"), 0),
            ("a non-zero exit with no FAIL", clean.clone(), 3),
            ("a PASS line with a FAIL exit", clean.clone(), 1),
            ("a lowercase verdict", clean.replace("PASS no-sudo", "pass no-sudo"), 0),
            ("a secret on an extra line", format!("{clean}{FAKE_TOKEN}\n"), 0),
        ];
        for (what, output, status) in cases {
            let problems = run(&Fake::answering(output, status));
            assert!(!stations_enabled(&problems), "{what}");
            assert!(problems.iter().all(|p| !p.contains(FAKE_TOKEN)), "{what}: {problems:?}");
        }
    }

    #[test]
    fn a_fail_line_with_a_zero_exit_is_still_a_problem() {
        let output = clean_output().replace("PASS no-sudo", "FAIL no-sudo");
        assert_eq!(run(&Fake::answering(output, 0)), vec!["no-sudo".to_string()]);
    }

    #[test]
    fn sudo_and_docker_checks_are_expected() {
        assert!(EXPECTED.contains(&"no-sudo"));
        assert!(EXPECTED.contains(&"no-docker-socket"));
        assert!(EXPECTED.contains(&"host-loopback"));
        for name in EXPECTED {
            assert!(SCRIPT.contains(&format!("report {name} ")), "{name} is reported by the script");
        }
        for name in ["no-sudo", "no-docker-socket"] {
            let output = clean_output().replace(&format!("PASS {name}"), &format!("FAIL {name}"));
            assert_eq!(run(&Fake::answering(output, 1)), vec![name.to_string()]);
        }
    }

    #[test]
    fn the_selfcheck_expects_no_outside_dns_and_no_direct_route() {
        for name in ["no-outside-dns", "no-direct-route"] {
            assert!(EXPECTED.contains(&name), "{name}");
            let output = clean_output().replace(&format!("PASS {name}"), &format!("FAIL {name}"));
            assert_eq!(run(&Fake::answering(output, 1)), vec![name.to_string()]);
            let silent = clean_output().replace(&format!("PASS {name}\n"), "");
            assert_eq!(run(&Fake::answering(silent, 0)), vec![format!("{name} was not reported")]);
        }
    }

    #[test]
    fn the_sandbox_is_removed_on_every_path() {
        let mut create_fails = Fake::answering(clean_output(), 0);
        create_fails.create = Err(SandboxError::Failed("boom".into()));
        let mut setup_fails = Fake::answering(clean_output(), 0);
        setup_fails.setup_fails = true;
        let exec_fails = Fake::running(Box::new(|_| Err(SandboxError::TimedOut)));
        let exec_missing = Fake::running(Box::new(|_| Err(SandboxError::NotFound)));
        let panics = Fake::running(Box::new(|_| panic!("a bug in the fake")));
        let clean = Fake::answering(clean_output(), 0);
        for (what, fake) in [("create", &create_fails), ("setup", &setup_fails), ("exec", &exec_fails), ("missing", &exec_missing), ("clean", &clean)] {
            let problems = run(fake);
            assert_eq!(fake.removed().len(), 1, "{what}: {:?}", fake.calls());
            assert_eq!(what == "clean", problems.is_empty(), "{what}: {problems:?}");
        }
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&panics)));
        assert!(unwound.is_err());
        assert_eq!(panics.removed().len(), 1, "removed while unwinding too");
    }

    #[test]
    fn the_self_check_only_ever_uses_its_own_sandbox() {
        let fake = Fake::answering(clean_output(), 0);
        run(&fake);
        let calls = fake.calls();
        let Call::Create(own) = &calls[0] else { panic!("{calls:?}") };
        assert!(own.starts_with("kiln-selfcheck-1700000000-"), "{own}");
        for call in &calls {
            match call {
                Call::Create(n) | Call::Remove(n) | Call::Exec { name: n, .. } => {
                    assert_eq!(n, own)
                }
            }
        }
        // The same restricted-user setup a station gets, then the script as the restricted uid.
        let execs: Vec<_> = calls.iter().filter_map(|c| if let Call::Exec { user, argv, .. } = c { Some((*user, argv[0].clone())) } else { None }).collect();
        assert_eq!(execs.first(), Some(&(ExecUser::Root, "useradd".to_string())));
        assert_eq!(execs.last(), Some(&(ExecUser::Uid(2001), "sh".to_string())));
        assert!(matches!(calls.last(), Some(Call::Remove(_))));
    }

    #[test]
    fn a_failed_removal_is_a_problem_too() {
        struct StubbornRemove(Fake);
        impl Sandbox for StubbornRemove {
            fn create(&self, s: &SandboxSpec) -> Result<(), SandboxError> {
                self.0.create(s)
            }
            fn exec(&self, n: &str, u: ExecUser, e: &[(String, String)], w: Option<&str>, a: &[String], t: Duration) -> Result<ExecOutput, SandboxError> {
                self.0.exec(n, u, e, w, a, t)
            }
            fn remove(&self, _: &str) -> Result<(), SandboxError> {
                Err(SandboxError::Failed("busy".into()))
            }
            fn list_named(&self, p: &str) -> Result<Vec<String>, SandboxError> {
                self.0.list_named(p)
            }
            fn put_file(&self, n: &str, d: &str, b: &[u8]) -> Result<(), SandboxError> {
                self.0.put_file(n, d, b)
            }
            fn get_file(&self, n: &str, s: &str, m: u64) -> Result<Vec<u8>, SandboxError> {
                self.0.get_file(n, s, m)
            }
        }
        let problems = selfcheck(&StubbornRemove(Fake::answering(clean_output(), 0)), &cfg(), 1);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("sandbox removal failed"), "{problems:?}");
    }

    #[test]
    fn errors_from_the_sandbox_never_pass_and_stay_clipped() {
        let long = "x".repeat(1000);
        let mut fake = Fake::answering(clean_output(), 0);
        fake.create = Err(SandboxError::Failed(long));
        let problems = run(&fake);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].chars().count() < 300, "{}", problems[0].len());
        assert!(!stations_enabled(&problems));
    }

    #[test]
    fn the_script_checks_only_and_writes_nothing() {
        let code: String = SCRIPT.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n");
        // The redirections that are allowed: to /dev/null and between streams.
        let stripped = code.replace(">/dev/null", "").replace("2>&1", "");
        assert!(!stripped.contains('>'), "a redirection that writes: {stripped}");
        let words: Vec<&str> = code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).collect();
        for banned in ["tee", "rm", "mv", "cp", "chmod", "chown", "touch", "mkdir", "dd", "ln", "truncate", "install", "mkfifo", "mknod", "mount", "useradd"] {
            assert!(!words.contains(&banned), "{banned} in the script");
        }
        assert!(!code.contains("sed -i") && !code.contains("curl -o") && !code.contains(" -O "), "a write by option");
        // The only `-o` for curl writes to /dev/null.
        assert_eq!(code.matches("-o /dev/null").count(), code.matches(" -o ").count());
    }

    #[test]
    fn the_script_is_valid_shell() {
        let status = std::process::Command::new("sh").arg("-n").arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/selfcheck.sh")).status().unwrap();
        assert!(status.success());
    }

    /// Needs what `docker_net`'s `each_state_is_proven_against_a_real_proxy_live` needs (`live_testkit`), and `pkill` in the
    /// toolchain image (`KILN_TEST_IMAGE` names another one):
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::selfcheck::tests::a_docker_station_passes_the_selfcheck_live --ignored --nocapture`.
    /// The self-check of a station's sandbox on a real container behind a real proxy passes, and the same checks fail in a
    /// container with a way out, so that a pass means something.
    #[test]
    #[ignore = "needs Docker and the toolchain, proxy and OPA images; makes and removes throwaway containers, networks and a volume"]
    fn a_docker_station_passes_the_selfcheck_live() {
        use crate::sandbox::Process;
        use crate::sandbox::docker::Docker;
        use crate::sandbox::docker_net::DockerNetworks;
        use crate::sandbox::live_testkit::{LiveRig, host_docker, must, toolchain_image};

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-q", "--allow-empty", "-m", "one"]] {
            assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
        }
        let rig = LiveRig::start(&[], &[]);
        let docker = Docker::new(Process, Box::new(DockerNetworks::new(Process, rig.client())), toolchain_image());
        let cfg = RunnerConfig { source_repo: repo, ..cfg() };
        // The sandbox's own network is named after it and outlives it until a sweep: remove the one this run made.
        let ours = || must(&["network", "ls", "--filter", "name=kiln-net-c-kiln-selfcheck-", "--format", "{{.Name}}"]);
        let before = ours();
        let problems = selfcheck(&docker, &cfg, 1_800_000_000);
        for network in ours().lines().filter(|n| !before.lines().any(|b| b == *n)) {
            DockerNetworks::new(Process, rig.client()).remove_if_idle(network).unwrap();
            println!("removed {network}: {}", host_docker(&["network", "inspect", network]).0 != 0);
        }
        assert_eq!(problems, Vec::<String>::new());

        // The same script in a plain container, on Docker's default network and with a token in its environment.
        let argv = script_argv(1, "", &[]);
        let mut args: Vec<&str> = vec!["run", "--rm", "--user", "2001", "--env", "GH_TOKEN=made-up", "--entrypoint", "sh"];
        let image = toolchain_image();
        args.push(&image);
        args.extend(argv[1..].iter().map(String::as_str));
        let (status, stdout, _) = host_docker(&args);
        println!("{stdout}");
        assert_eq!(status, 1);
        for open in ["no-token-env GH_TOKEN", "no-outside-dns", "no-direct-route"] {
            assert!(stdout.lines().any(|l| l == format!("FAIL {open}")), "{open}: {stdout}");
        }
    }
}
