//! The pre-implement hooks: the executables of `.kiln/hooks/pre-implement.d` in the served repository's main checkout, run in the
//! order of their names in an issue's workspace before the issue's first step of a pass. They prepare what the gates need that
//! the branch does not hold (the map tiles `[implement.gate_sandbox] tiles_dir` names, for one).
//!
//! The scripts are read from the main checkout, never from the issue's workspace: the workspace holds the branch, which
//! stations write, and the hooks run on the host outside the sandbox, so only merged code may be one. They get the host's
//! allow-listed environment (`workspace::host_env`: no token of any service) plus `KILN_ISSUE` and `KILN_MAIN_CHECKOUT`.
//! A file that is not executable, and a name that starts with a dot, is skipped, as `run-parts` does. The first hook that fails
//! (exits non-zero, times out, cannot start) ends the run and the issue is not worked this pass.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::implement::workspace::host_env;
use crate::shared::shell::{Cmd, Shell};

/// Where the hooks are, relative to the main checkout.
pub const HOOKS_DIR: &str = ".kiln/hooks/pre-implement.d";

/// How much of a failed hook's output the error carries.
const TAIL_CHARS: usize = 2000;

/// The hooks of `main`, by name. A missing folder is no hooks; a folder that cannot be read is an error, so a hook is never
/// skipped by accident.
fn hooks_of(main: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = main.join(HOOKS_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{} cannot be read: {e}", dir.display())),
    };
    let mut hooks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{} cannot be read: {e}", dir.display()))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        // `metadata` follows a link: a link to a script of the checkout is a script.
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            hooks.push(path);
        }
    }
    hooks.sort();
    Ok(hooks)
}

fn tail(out: &crate::shared::shell::CmdOut) -> String {
    let all = format!("{}{}", out.stdout, out.stderr);
    let all = all.trim();
    let skip = all.chars().count().saturating_sub(TAIL_CHARS);
    all.chars().skip(skip).collect()
}

/// Runs the hooks of `main` for `issue` in `dir`, each within `timeout`. `parent_env` is Kiln's own environment, of which only
/// the allow-listed part reaches a hook. `say` is told of each hook before it runs and
/// of each line it prints, as it prints it: a slow hook must report its percent done there.
pub fn run_pre_implement(
    shell: &dyn Shell,
    main: &Path,
    issue: &str,
    dir: &Path,
    timeout: Duration,
    parent_env: impl Iterator<Item = (String, String)>,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let hooks = hooks_of(main)?;
    if hooks.is_empty() {
        return Ok(());
    }
    let env = host_env(parent_env, &[("KILN_ISSUE".to_string(), issue.to_string()), ("KILN_MAIN_CHECKOUT".to_string(), main.display().to_string())]);
    for hook in hooks {
        let name = hook.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut cmd = Cmd::new(&hook.to_string_lossy(), &[], timeout);
        cmd.cwd = Some(dir.to_path_buf());
        cmd.env_only = Some(env.clone());
        say(&format!("{issue}: running the pre-implement hook {name} (limit {} minutes)", timeout.as_secs() / 60));
        let out = shell.run_streaming(&cmd, &mut |line| say(&format!("{issue}: {name}: {}", line.replace(char::is_control, ""))));
        match out.status {
            Some(0) => {}
            Some(code) => return Err(format!("the pre-implement hook {name} failed (exit {code}): {}", tail(&out))),
            None => {
                return Err(format!(
                    "the pre-implement hook {name} did not finish within {} minutes, or could not be run: {}",
                    timeout.as_secs() / 60,
                    tail(&out)
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::{CmdOut, Recorder};

    const T: Duration = Duration::from_secs(600);

    fn script(main: &Path, name: &str, mode: u32) {
        let dir = main.join(HOOKS_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }

    fn parent() -> impl Iterator<Item = (String, String)> {
        [("PATH", "/bin"), ("GITHUB_TOKEN", "t0ps3cret"), ("HOME", "/h")].into_iter().map(|(a, b)| (a.to_string(), b.to_string()))
    }

    fn run(shell: &Recorder, main: &Path) -> Result<(), String> {
        run_pre_implement(shell, main, "CLM-7", Path::new("/work/CLM-7"), T, parent(), &mut |_| {})
    }

    #[test]
    fn a_hooks_output_is_logged_under_its_name_without_control_characters() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-tiles", 0o755);
        let shell = Recorder::new(vec![Recorder::ok("\u{1b}[32mdownload 10%\n\ndownload 20%\n")]);
        let mut said = Vec::new();
        assert_eq!(run_pre_implement(&shell, main.path(), "CLM-7", Path::new("/work/CLM-7"), T, parent(), &mut |l| said.push(l.to_string())), Ok(()));
        assert_eq!(said[1..], ["CLM-7: 10-tiles: [32mdownload 10%", "CLM-7: 10-tiles: download 20%"]);
    }

    #[test]
    fn each_hook_is_announced_before_it_runs() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-first", 0o755);
        script(main.path(), "20-second", 0o755);
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        let mut said = Vec::new();
        let mut say = |line: &str| said.push((shell.calls.borrow().len(), line.to_string()));
        assert_eq!(run_pre_implement(&shell, main.path(), "CLM-7", Path::new("/work/CLM-7"), T, parent(), &mut say), Ok(()));
        assert_eq!(
            said,
            [
                (0, "CLM-7: running the pre-implement hook 10-first (limit 10 minutes)".to_string()),
                (1, "CLM-7: running the pre-implement hook 20-second (limit 10 minutes)".to_string()),
            ]
        );
    }

    #[test]
    fn no_hooks_folder_runs_nothing() {
        let main = tempfile::tempdir().unwrap();
        let shell = Recorder::new(vec![]);
        assert_eq!(run(&shell, main.path()), Ok(()));
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn executables_run_in_name_order_in_the_workspace_and_others_are_skipped() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "20-second", 0o755);
        script(main.path(), "10-first", 0o755);
        script(main.path(), "README", 0o644);
        script(main.path(), ".hidden", 0o755);
        let shell = Recorder::new(vec![Recorder::ok(""), Recorder::ok("")]);
        assert_eq!(run(&shell, main.path()), Ok(()));
        let calls = shell.calls.borrow();
        let ran: Vec<_> = calls.iter().map(|c| PathBuf::from(&c.program).file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(ran, ["10-first", "20-second"]);
        assert!(calls.iter().all(|c| c.cwd.as_deref() == Some(Path::new("/work/CLM-7")) && c.args.is_empty() && c.timeout == T));
    }

    #[test]
    fn a_hook_gets_the_allow_listed_environment_and_no_credential() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-tiles", 0o755);
        let shell = Recorder::new(vec![Recorder::ok("")]);
        run(&shell, main.path()).unwrap();
        let env: std::collections::BTreeMap<_, _> = shell.calls.borrow()[0].env_only.clone().expect("an allow-listed environment").into_iter().collect();
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(env.get("KILN_ISSUE").map(String::as_str), Some("CLM-7"));
        assert_eq!(env.get("KILN_MAIN_CHECKOUT").map(String::as_str), Some(main.path().to_str().unwrap()));
        assert!(!env.contains_key("GITHUB_TOKEN"), "{env:?}");
    }

    #[test]
    fn the_first_failure_stops_the_run_and_says_which_hook_and_why() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-tiles", 0o755);
        script(main.path(), "20-never", 0o755);
        let shell = Recorder::new(vec![CmdOut { stdout: String::new(), stderr: "osmium: command not found\n".into(), status: Some(127) }]);
        let why = run(&shell, main.path()).unwrap_err();
        assert!(why.contains("10-tiles") && why.contains("exit 127") && why.contains("osmium: command not found"), "{why}");
        assert_eq!(shell.calls.borrow().len(), 1);
    }

    #[test]
    fn a_hook_that_times_out_or_cannot_start_is_a_failure() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-tiles", 0o755);
        let shell = Recorder::new(vec![CmdOut { stdout: "half".into(), stderr: String::new(), status: None }]);
        let why = run(&shell, main.path()).unwrap_err();
        assert!(why.contains("10-tiles") && why.contains("10 minutes") && why.contains("half"), "{why}");
    }

    #[test]
    fn only_the_end_of_a_long_output_is_carried() {
        let main = tempfile::tempdir().unwrap();
        script(main.path(), "10-tiles", 0o755);
        let long = format!("{}END", "x".repeat(10_000));
        let shell = Recorder::new(vec![CmdOut { stdout: long, stderr: String::new(), status: Some(1) }]);
        let why = run(&shell, main.path()).unwrap_err();
        assert!(why.ends_with("END") && why.len() < 2200, "{}", why.len());
    }
}
