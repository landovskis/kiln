//! `kiln`: the person's own command, for setting Kiln up on this machine. The loops and the daemon are `kiln-runtime`'s.

mod login;

use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

const USAGE: &str = "usage:
  kiln login claude";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    LoginClaude,
}

fn parse(args: &[String]) -> Result<Cmd, String> {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["login", "claude"] => Ok(Cmd::LoginClaude),
        ["login", other] => Err(format!("kiln login: unknown provider `{other}`; only `claude` is known")),
        _ => Err(USAGE.to_string()),
    }
}

/// `sbx` on the PATH.
struct RealSbx;

impl login::Sbx for RealSbx {
    fn run(&self, args: &[String], interactive: bool) -> Result<login::Answer, String> {
        let mut cmd = Command::new("sbx");
        cmd.args(args);
        if interactive {
            let status = cmd.status().map_err(|e| format!("sbx cannot be run: {e}"))?;
            return Ok(login::Answer { status: status.code().unwrap_or(-1), stdout: String::new(), stderr: String::new() });
        }
        let out = cmd.stdin(Stdio::null()).output().map_err(|e| format!("sbx cannot be run: {e}"))?;
        Ok(login::Answer {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// An empty git repository with one commit, for the sandboxes to clone: they need a repository, not Kiln's.
fn empty_repo(dir: &Path) -> Result<(), String> {
    let git = |args: &[&str]| -> Result<(), String> {
        let out = Command::new("git")
            .args(["-c", "user.name=kiln", "-c", "user.email=kiln@localhost", "-c", "commit.gpgsign=false", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .map_err(|e| format!("git cannot be run: {e}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim())) }
    };
    git(&["init", "-q"])?;
    git(&["commit", "-q", "--allow-empty", "-m", "kiln login"])
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    match parse(&args) {
        Ok(Cmd::LoginClaude) => {
            let repo = match tempfile::tempdir().map_err(|e| e.to_string()).and_then(|d| empty_repo(d.path()).map(|()| d)) {
                Ok(repo) => repo,
                Err(e) => {
                    let _ = writeln!(err, "kiln login claude: the scratch repository could not be made: {e}");
                    return ExitCode::from(1);
                }
            };
            ExitCode::from(login::login_claude(&RealSbx, repo.path(), &std::process::id().to_string(), &mut out, &mut err))
        }
        Err(message) => {
            let _ = writeln!(err, "{message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn login_claude_is_the_one_command() {
        assert_eq!(parse(&v(&["login", "claude"])), Ok(Cmd::LoginClaude));
        assert!(parse(&v(&["login", "gpt"])).unwrap_err().contains("only `claude`"));
        for bad in [&[][..], &["login"], &["login", "claude", "extra"], &["daemon"]] {
            assert_eq!(parse(&v(bad)), Err(USAGE.to_string()), "{bad:?}");
        }
    }

    #[test]
    fn the_scratch_repository_has_a_commit() {
        let dir = tempfile::tempdir().unwrap();
        empty_repo(dir.path()).unwrap();
        let out = Command::new("git").arg("-C").arg(dir.path()).args(["rev-parse", "HEAD"]).output().unwrap();
        assert!(out.status.success());
    }
}
