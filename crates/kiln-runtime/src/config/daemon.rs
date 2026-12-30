//! The `[daemon]` and `[hooks]` sections of Kiln's TOML, and the check every secret file passes before it is read.

use std::path::{Path, PathBuf};

/// Per-loop deadlines in seconds: a run past its deadline exits the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deadlines {
    pub deploy: u64,
    pub merge: u64,
    pub intake: u64,
    pub plan: u64,
    pub implement: u64,
    pub ideate: u64,
    pub feature: u64,
    pub explore: u64,
}

/// The daemon's settings (`[daemon]`); every key has a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    pub sweep_secs: u64,
    pub merge_window_secs: u64,
    pub merge_window_cap_secs: u64,
    pub grace_secs: u64,
    pub lock_retry_secs: u64,
    pub lock_retry_max: u32,
    pub deadlines: Deadlines,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig {
            sweep_secs: 600,
            merge_window_secs: 3,
            merge_window_cap_secs: 30,
            grace_secs: 60,
            lock_retry_secs: 30,
            lock_retry_max: 20,
            deadlines: Deadlines { deploy: 1800, merge: 3600, intake: 3600, plan: 3600, implement: 7200, ideate: 3600, feature: 3600, explore: 7200 },
        }
    }
}

/// The webhook receiver's settings (`[hooks]`). It listens on 127.0.0.1 only; the address is not a setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HooksConfig {
    pub listen_port: u16,
    pub public_host: String,
    pub code_host_secret_file: PathBuf,
    pub tracker_secret_file: PathBuf,
    pub tracker_org: String,
    pub default_branch: String,
    pub silent_secs: u64,
    pub capture: bool,
}

const DAEMON_KEYS: [&str; 14] = [
    "sweep_secs",
    "merge_window_secs",
    "merge_window_cap_secs",
    "grace_secs",
    "lock_retry_secs",
    "lock_retry_max",
    "deadline_deploy_secs",
    "deadline_merge_secs",
    "deadline_intake_secs",
    "deadline_plan_secs",
    "deadline_implement_secs",
    "deadline_ideate_secs",
    "deadline_feature_secs",
    "deadline_explore_secs",
];

const HOOKS_KEYS: [&str; 11] = [
    "listen_port",
    "public_host",
    "code_host_secret_file",
    "github_secret_file",
    "tracker_secret_file",
    "tracker_org",
    "linear_secret_file",
    "linear_org",
    "default_branch",
    "silent_secs",
    "capture",
];

/// Names every key of `table` that is not in `known` as a problem.
fn refuse_unknown(table: &toml::Table, section: &str, known: &[&str], problems: &mut Vec<String>) {
    for key in table.keys().filter(|k| !known.contains(&k.as_str())) {
        if section == "hooks" && key == "listen" {
            problems.push("hooks.listen is not a setting: the receiver always listens on 127.0.0.1".to_string());
        } else {
            problems.push(format!("{section}.{key} is not a setting"));
        }
    }
}

/// The longest any duration setting may be: a day. A larger value is a typo, and would overflow the wake-up arithmetic.
const MAX_SECS: u64 = 86_400;
/// The most lock retries a wake-up may have.
const MAX_RETRIES: u64 = 1000;

/// A whole number above 0 and not above `max`, or the default when the key is absent.
fn whole(table: &toml::Table, section: &str, key: &str, default: u64, max: u64, problems: &mut Vec<String>) -> u64 {
    match table.get(key) {
        None => default,
        Some(toml::Value::Integer(n)) if *n > max as i64 => {
            problems.push(format!("{section}.{key} must not be above {max}"));
            default
        }
        Some(toml::Value::Integer(n)) if *n > 0 => *n as u64,
        Some(_) => {
            problems.push(format!("{section}.{key} must be a whole number above 0"));
            default
        }
    }
}

/// A text that is not blank, or a problem (the key is required).
fn required_text(table: &toml::Table, key: &str, problems: &mut Vec<String>) -> Option<String> {
    match table.get(key) {
        None => problems.push(format!("hooks.{key} is missing")),
        Some(toml::Value::String(s)) if !s.trim().is_empty() => return Some(s.clone()),
        Some(_) => problems.push(format!("hooks.{key} must be a text that is not blank")),
    }
    None
}

/// A required text read under its new name, or its old one when only that is set. Both at once is a problem.
fn renamed_text(table: &toml::Table, key: &str, old: &str, problems: &mut Vec<String>) -> Option<String> {
    match (table.contains_key(key), table.contains_key(old)) {
        (true, true) => {
            problems.push(format!("hooks.{key} and hooks.{old} are both set; keep {key}"));
            required_text(table, key, problems)
        }
        (false, true) => required_text(table, old, problems),
        _ => required_text(table, key, problems),
    }
}

/// Reads `[daemon]`: every key optional, one problem per unknown or bad key.
pub fn parse_daemon(section: Option<&toml::Value>) -> Result<DaemonConfig, Vec<String>> {
    let empty = toml::Table::new();
    let table = match section {
        None => &empty,
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["daemon must be a table".to_string()]),
    };
    let d = DaemonConfig::default();
    let mut problems = Vec::new();
    refuse_unknown(table, "daemon", &DAEMON_KEYS, &mut problems);
    let lock_retry_max = whole(table, "daemon", "lock_retry_max", u64::from(d.lock_retry_max), MAX_RETRIES, &mut problems);
    let mut w = |key: &str, default: u64| whole(table, "daemon", key, default, MAX_SECS, &mut problems);
    let sweep_secs = w("sweep_secs", d.sweep_secs);
    let merge_window_secs = w("merge_window_secs", d.merge_window_secs);
    let merge_window_cap_secs = w("merge_window_cap_secs", d.merge_window_cap_secs);
    let grace_secs = w("grace_secs", d.grace_secs);
    let lock_retry_secs = w("lock_retry_secs", d.lock_retry_secs);
    let deadlines = Deadlines {
        deploy: w("deadline_deploy_secs", d.deadlines.deploy),
        merge: w("deadline_merge_secs", d.deadlines.merge),
        intake: w("deadline_intake_secs", d.deadlines.intake),
        plan: w("deadline_plan_secs", d.deadlines.plan),
        implement: w("deadline_implement_secs", d.deadlines.implement),
        ideate: w("deadline_ideate_secs", d.deadlines.ideate),
        feature: w("deadline_feature_secs", d.deadlines.feature),
        explore: w("deadline_explore_secs", d.deadlines.explore),
    };
    let lock_retry_max = u32::try_from(lock_retry_max).unwrap_or_else(|_| {
        problems.push("daemon.lock_retry_max must be a whole number above 0".to_string());
        d.lock_retry_max
    });
    if merge_window_cap_secs < merge_window_secs && problems.is_empty() {
        problems.push("daemon.merge_window_cap_secs must not be below daemon.merge_window_secs".to_string());
    }
    if problems.is_empty() {
        Ok(DaemonConfig { sweep_secs, merge_window_secs, merge_window_cap_secs, grace_secs, lock_retry_secs, lock_retry_max, deadlines })
    } else {
        Err(problems)
    }
}

/// Reads `[hooks]`: `None` when the section is absent. Relative secret-file paths resolve under `root`, as the
/// factory's `worktrees` setting does. The files themselves are checked when the receiver starts, not here.
pub fn parse_hooks(section: Option<&toml::Value>, root: &Path) -> Result<Option<HooksConfig>, Vec<String>> {
    let table = match section {
        None => return Ok(None),
        Some(toml::Value::Table(t)) => t,
        Some(_) => return Err(vec!["hooks must be a table".to_string()]),
    };
    let mut problems = Vec::new();
    refuse_unknown(table, "hooks", &HOOKS_KEYS, &mut problems);
    let listen_port = match table.get("listen_port") {
        None => 8731,
        Some(toml::Value::Integer(n)) if (1..=65535).contains(n) => *n as u16,
        Some(_) => {
            problems.push("hooks.listen_port must be a whole number from 1 to 65535".to_string());
            8731
        }
    };
    let public_host = required_text(table, "public_host", &mut problems).filter(|h| {
        let ok = crate::config::valid_host(h);
        if !ok {
            problems.push("hooks.public_host must be a bare host name such as hooks.example.com".to_string());
        }
        ok
    });
    let resolve = |s: String| {
        if Path::new(&s).is_absolute() { PathBuf::from(s) } else { root.join(s) }
    };
    let code_host_secret_file = renamed_text(table, "code_host_secret_file", "github_secret_file", &mut problems).map(resolve);
    let tracker_secret_file = renamed_text(table, "tracker_secret_file", "linear_secret_file", &mut problems).map(resolve);
    let tracker_org = renamed_text(table, "tracker_org", "linear_org", &mut problems);
    let default_branch = match table.get("default_branch") {
        None => "main".to_string(),
        Some(toml::Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(_) => {
            problems.push("hooks.default_branch must be a text that is not blank".to_string());
            "main".to_string()
        }
    };
    let silent_secs = whole(table, "hooks", "silent_secs", 1800, MAX_SECS, &mut problems);
    let capture = match table.get("capture") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            problems.push("hooks.capture must be true or false".to_string());
            false
        }
    };
    match (public_host, code_host_secret_file, tracker_secret_file, tracker_org) {
        (Some(public_host), Some(code_host_secret_file), Some(tracker_secret_file), Some(tracker_org)) if problems.is_empty() => {
            Ok(Some(HooksConfig { listen_port, public_host, code_host_secret_file, tracker_secret_file, tracker_org, default_branch, silent_secs, capture }))
        }
        _ => Err(problems),
    }
}

/// Reads a secret file for the receiver: refuses a file that is missing, unreadable, empty (after one trailing newline, `\n` or `\r\n`)
/// or that group or others can reach. An error names the path and never the contents.
pub fn read_secret_0600(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let shown = path.display();
    // Open first and judge the handle, so the file checked is the file read.
    let mut file = std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("secret file {shown} is missing"),
        _ => format!("secret file {shown} cannot be read: {e}"),
    })?;
    let meta = file.metadata().map_err(|e| format!("secret file {shown} cannot be read: {e}"))?;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!("secret file {shown} must be readable by its owner only (mode 0600 or 0400), not {mode:04o}"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| format!("secret file {shown} cannot be read: {e}"))?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.is_empty() {
        return Err(format!("secret file {shown} is empty"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn table(body: &str) -> toml::Value {
        toml::from_str::<toml::Value>(body).unwrap()
    }

    const GOOD_HOOKS: &str =
        "public_host = \"hooks.example.com\"\ncode_host_secret_file = \"/etc/kiln/gh\"\ntracker_secret_file = \"/etc/kiln/lin\"\ntracker_org = \"org-1\"\n";

    #[test]
    fn daemon_defaults_match_the_spec() {
        let want = DaemonConfig {
            sweep_secs: 600,
            merge_window_secs: 3,
            merge_window_cap_secs: 30,
            grace_secs: 60,
            lock_retry_secs: 30,
            lock_retry_max: 20,
            deadlines: Deadlines { deploy: 1800, merge: 3600, intake: 3600, plan: 3600, implement: 7200, ideate: 3600, feature: 3600, explore: 7200 },
        };
        assert_eq!(parse_daemon(None).unwrap(), want);
        assert_eq!(parse_daemon(Some(&table(""))).unwrap(), want);
        let set = parse_daemon(Some(&table("sweep_secs = 5\nlock_retry_max = 2\ndeadline_merge_secs = 9\n"))).unwrap();
        assert_eq!((set.sweep_secs, set.lock_retry_max, set.deadlines.merge, set.deadlines.deploy), (5, 2, 9, 1800));
        assert_eq!(parse_daemon(Some(&table("deadline_feature_secs = 11\n"))).unwrap().deadlines.feature, 11);
        assert_eq!(parse_daemon(Some(&table("deadline_explore_secs = 12\n"))).unwrap().deadlines.explore, 12);
        let hooks = parse_hooks(Some(&table(GOOD_HOOKS)), Path::new("/r")).unwrap().unwrap();
        assert_eq!((hooks.listen_port, hooks.silent_secs, hooks.default_branch.as_str(), hooks.capture), (8731, 1800, "main", false));
    }

    #[test]
    fn huge_values_are_refused() {
        assert_eq!(parse_daemon(Some(&table("sweep_secs = 86401\n"))).unwrap_err(), ["daemon.sweep_secs must not be above 86400"]);
        assert_eq!(
            parse_daemon(Some(&table("deadline_merge_secs = 9223372036854775807\n"))).unwrap_err(),
            ["daemon.deadline_merge_secs must not be above 86400"]
        );
        assert_eq!(parse_daemon(Some(&table("lock_retry_max = 1001\n"))).unwrap_err(), ["daemon.lock_retry_max must not be above 1000"]);
        let ok = parse_daemon(Some(&table("sweep_secs = 86400\nlock_retry_max = 1000\ndeadline_implement_secs = 86400\n"))).unwrap();
        assert_eq!((ok.sweep_secs, ok.lock_retry_max, ok.deadlines.implement), (86_400, 1000, 86_400));
        let hooks = format!("{GOOD_HOOKS}silent_secs = 86401\n");
        assert_eq!(parse_hooks(Some(&table(&hooks)), Path::new("/r")).unwrap_err(), ["hooks.silent_secs must not be above 86400"]);
    }

    #[test]
    fn unknown_daemon_key_is_refused() {
        assert_eq!(parse_daemon(Some(&table("colour = 1\n"))).unwrap_err(), ["daemon.colour is not a setting"]);
        for (body, problem) in [
            ("sweep_secs = 0\n", "daemon.sweep_secs must be a whole number above 0"),
            ("grace_secs = \"x\"\n", "daemon.grace_secs must be a whole number above 0"),
            ("lock_retry_max = -1\n", "daemon.lock_retry_max must be a whole number above 0"),
            ("merge_window_secs = 40\n", "daemon.merge_window_cap_secs must not be below daemon.merge_window_secs"),
        ] {
            assert_eq!(parse_daemon(Some(&table(body))).unwrap_err(), [problem], "{body}");
        }
        let extra = format!("{GOOD_HOOKS}colour = 1\n");
        assert_eq!(parse_hooks(Some(&table(&extra)), Path::new("/r")).unwrap_err(), ["hooks.colour is not a setting"]);
        let listen = format!("{GOOD_HOOKS}listen = \"0.0.0.0\"\n");
        let problems = parse_hooks(Some(&table(&listen)), Path::new("/r")).unwrap_err();
        assert!(problems.len() == 1 && problems[0].contains("hooks.listen") && problems[0].contains("127.0.0.1"), "{problems:?}");
    }

    #[test]
    fn hooks_absent_means_no_receiver() {
        assert_eq!(parse_hooks(None, Path::new("/r")), Ok(None));
    }

    #[test]
    fn hooks_requires_both_secret_files_and_public_host() {
        let problems = parse_hooks(Some(&table("")), Path::new("/r")).unwrap_err();
        for key in ["public_host", "code_host_secret_file", "tracker_secret_file", "tracker_org"] {
            assert!(problems.contains(&format!("hooks.{key} is missing")), "{key}: {problems:?}");
        }
        let bad = GOOD_HOOKS.replace("hooks.example.com", "https://x.example.com/path");
        assert_eq!(parse_hooks(Some(&table(&bad)), Path::new("/r")).unwrap_err(), ["hooks.public_host must be a bare host name such as hooks.example.com"]);
        let rel = GOOD_HOOKS.replace("/etc/kiln/gh", "secrets/gh");
        let h = parse_hooks(Some(&table(&rel)), Path::new("/r")).unwrap().unwrap();
        assert_eq!(h.code_host_secret_file, Path::new("/r/secrets/gh"));
        assert_eq!(h.tracker_secret_file, Path::new("/etc/kiln/lin"));
        assert_eq!(parse_hooks(Some(&table("listen_port = 0\n")), Path::new("/r")).unwrap_err().iter().filter(|p| p.contains("listen_port")).count(), 1);
    }

    #[test]
    fn the_old_linear_hooks_names_are_still_read() {
        let body = GOOD_HOOKS.replace("tracker_secret_file", "linear_secret_file").replace("tracker_org", "linear_org");
        let h = parse_hooks(Some(&table(&body)), Path::new("/r")).unwrap().unwrap();
        assert_eq!((h.tracker_secret_file.as_path(), h.tracker_org.as_str()), (Path::new("/etc/kiln/lin"), "org-1"));
    }

    #[test]
    fn a_hooks_key_given_under_both_names_is_a_problem() {
        let body = format!("{GOOD_HOOKS}linear_secret_file = \"/etc/kiln/t\"\nlinear_org = \"org-2\"\n");
        let problems = parse_hooks(Some(&table(&body)), Path::new("/r")).unwrap_err();
        assert!(
            problems.contains(&"hooks.tracker_secret_file and hooks.linear_secret_file are both set; keep tracker_secret_file".to_string()),
            "{problems:?}"
        );
        assert!(problems.contains(&"hooks.tracker_org and hooks.linear_org are both set; keep tracker_org".to_string()), "{problems:?}");
    }

    #[test]
    fn the_code_host_secret_names_no_host_and_its_old_name_is_still_read() {
        let h = parse_hooks(Some(&table(GOOD_HOOKS)), Path::new("/r")).unwrap().unwrap();
        assert_eq!(h.code_host_secret_file, Path::new("/etc/kiln/gh"));
        let old_body = GOOD_HOOKS.replace("code_host_secret_file", "github_secret_file");
        let old = parse_hooks(Some(&table(&old_body)), Path::new("/r")).unwrap().unwrap();
        assert_eq!(old.code_host_secret_file, Path::new("/etc/kiln/gh"));
        let both = format!("{GOOD_HOOKS}github_secret_file = \"/etc/kiln/x\"\n");
        let problems = parse_hooks(Some(&table(&both)), Path::new("/r")).unwrap_err();
        assert!(
            problems.contains(&"hooks.code_host_secret_file and hooks.github_secret_file are both set; keep code_host_secret_file".to_string()),
            "{problems:?}"
        );
        let none = parse_hooks(Some(&table("")), Path::new("/r")).unwrap_err();
        assert!(none.contains(&"hooks.code_host_secret_file is missing".to_string()), "{none:?}");
    }

    fn secret(mode: u32, body: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        (dir, path)
    }

    #[test]
    fn secret_file_with_mode_0644_is_refused() {
        for mode in [0o644, 0o640, 0o604, 0o660, 0o666] {
            let (_dir, path) = secret(mode, b"hunter2\n");
            let err = read_secret_0600(&path).unwrap_err();
            assert!(err.contains(&path.display().to_string()) && err.contains("0600"), "{mode:o}: {err}");
        }
    }

    #[test]
    fn secret_file_0600_is_read() {
        let (_dir, path) = secret(0o600, b"hunter2\n");
        assert_eq!(read_secret_0600(&path).unwrap(), b"hunter2");
        let (_dir, path) = secret(0o400, b"x");
        assert_eq!(read_secret_0600(&path).unwrap(), b"x");
        let (dir, path) = secret(0o600, b"");
        assert!(read_secret_0600(&path).unwrap_err().contains("empty"));
        fs::write(&path, b"\n").unwrap();
        assert!(read_secret_0600(&path).unwrap_err().contains("empty"));
        assert!(read_secret_0600(&dir.path().join("missing")).unwrap_err().contains("missing"));
    }

    #[test]
    fn secret_file_of_only_a_crlf_is_empty() {
        let (_dir, path) = secret(0o600, b"\r\n");
        assert!(read_secret_0600(&path).unwrap_err().contains("empty"));
        let (_dir, path) = secret(0o600, b"abc\r\n");
        assert_eq!(read_secret_0600(&path).unwrap(), b"abc");
    }

    #[test]
    fn secret_value_never_appears_in_an_error() {
        let (_dir, path) = secret(0o644, b"s3cr3t-value");
        assert!(!read_secret_0600(&path).unwrap_err().contains("s3cr3t-value"));
        let (_dir, path) = secret(0o000, b"s3cr3t-value");
        let err = read_secret_0600(&path).unwrap_err();
        assert!(!err.contains("s3cr3t-value") && err.contains(&path.display().to_string()), "{err}");
    }
}
