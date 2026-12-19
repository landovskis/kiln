//! `kiln login claude`: signs Claude in where Kiln's sandboxes take their sign-in from (the sbx `claude` kit), then checks
//! from a second, new sandbox that the sign-in is there. Nothing is read or written outside sbx: the person signs in inside
//! a throwaway sandbox, and both sandboxes are removed.

use std::io::Write;
use std::path::Path;

use kiln_core::claude::classify;
use kiln_core::provider::Outcome;

/// What an `sbx` command answered.
pub struct Answer {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The `sbx` command. `interactive` hands it the terminal (and reads no output); otherwise its output is captured.
pub trait Sbx {
    fn run(&self, args: &[String], interactive: bool) -> Result<Answer, String>;
}

/// The question the check asks: any answer will do, only how the run ends is read.
const CHECK_PROMPT: &str = "Say ok.";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// `sbx create`, with the flags Kiln's own sandboxes use that do not depend on its configuration.
fn create_args(name: &str, repo: &Path) -> Vec<String> {
    let repo = repo.to_string_lossy();
    strings(&["create", "claude", &repo, "--clone", "--name", name, "--skills", "off", "--static-mcp", "none", "--no-progress"])
}

fn first_line(text: &str) -> &str {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

/// Creates `name`, runs `body`, and removes the sandbox whatever `body` answered.
fn in_sandbox<T>(sbx: &dyn Sbx, name: &str, repo: &Path, body: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let created = sbx.run(&create_args(name, repo), false)?;
    if created.status != 0 {
        let _ = sbx.run(&strings(&["rm", "--force", name]), false);
        return Err(format!("sbx create exited {}: {}", created.status, first_line(&created.stderr)));
    }
    let result = body();
    match sbx.run(&strings(&["rm", "--force", name]), false) {
        Ok(a) if a.status == 0 => result,
        Ok(a) => result.and(Err(format!("the sandbox {name} could not be removed: {}", first_line(&a.stderr)))),
        Err(e) => result.and(Err(format!("the sandbox {name} could not be removed: {e}"))),
    }
}

/// How the check found Claude.
#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    SignedIn,
    NotSignedIn,
    Failed(String),
}

/// Asks Claude one question in a new sandbox and reads how the run ended, as Kiln reads a station's run.
pub fn check(sbx: &dyn Sbx, name: &str, repo: &Path) -> Result<Check, String> {
    in_sandbox(sbx, name, repo, || {
        let args = strings(&["exec", name, "claude", "-p", CHECK_PROMPT, "--output-format", "stream-json", "--verbose"]);
        let answer = sbx.run(&args, false)?;
        Ok(match classify(answer.status, &answer.stdout) {
            Outcome::Succeeded => Check::SignedIn,
            Outcome::LoginError => Check::NotSignedIn,
            // A limit means the sign-in was accepted.
            Outcome::LimitReached { .. } => Check::SignedIn,
            Outcome::Failed { reason } => Check::Failed(reason),
        })
    })
}

/// The whole command: sign in inside `kiln-login-<tag>`, then check from `kiln-login-check-<tag>`. `repo` is an empty git
/// repository the sandboxes clone. Answers the exit code: 0 signed in, 1 not (or a failure), with the reason on `err`.
pub fn login_claude(sbx: &dyn Sbx, repo: &Path, tag: &str, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let login = format!("kiln-login-{tag}");
    let _ = writeln!(out, "Starting Claude in a throwaway sandbox ({login}). Sign in with /login, then leave with /exit.");
    let signed = in_sandbox(sbx, &login, repo, || {
        let answer = sbx.run(&strings(&["exec", "-it", &login, "claude"]), true)?;
        // Leaving Claude with Ctrl-C ends it with a status; the check below says whether the sign-in took.
        let _ = answer.status;
        Ok(())
    });
    if let Err(e) = signed {
        let _ = writeln!(err, "kiln login claude: {e}");
        return 1;
    }
    let _ = writeln!(out, "Checking the sign-in from a new sandbox...");
    match check(sbx, &format!("kiln-login-check-{tag}"), repo) {
        Ok(Check::SignedIn) => {
            let _ = writeln!(out, "Claude is signed in for Kiln's sandboxes.");
            0
        }
        Ok(Check::NotSignedIn) => {
            let _ = writeln!(err, "kiln login claude: a new sandbox is still not signed in to Claude; run `kiln login claude` again and sign in with /login");
            1
        }
        Ok(Check::Failed(reason)) => {
            let _ = writeln!(err, "kiln login claude: the check could not tell: {reason}");
            1
        }
        Err(e) => {
            let _ = writeln!(err, "kiln login claude: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;

    use super::*;

    const SIGNED_IN: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok"}"#;
    const SIGNED_OUT: &str =
        r#"{"type":"result","subtype":"success","is_error":true,"api_error":"no_credential","result":"Not logged in · Please run /login"}"#;

    /// Answers in order; records every call with whether it was interactive.
    struct Fake {
        answers: RefCell<VecDeque<Answer>>,
        calls: RefCell<Vec<(Vec<String>, bool)>>,
    }

    impl Fake {
        fn new(answers: Vec<(i32, &str, &str)>) -> Fake {
            let answers = answers.into_iter().map(|(status, stdout, stderr)| Answer { status, stdout: stdout.into(), stderr: stderr.into() }).collect();
            Fake { answers: RefCell::new(answers), calls: RefCell::new(Vec::new()) }
        }
        fn verbs(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|(a, i)| format!("{}{}", if *i { "tty " } else { "" }, a.join(" "))).collect()
        }
    }

    impl Sbx for Fake {
        fn run(&self, args: &[String], interactive: bool) -> Result<Answer, String> {
            self.calls.borrow_mut().push((args.to_vec(), interactive));
            Ok(self.answers.borrow_mut().pop_front().unwrap_or(Answer { status: 0, stdout: String::new(), stderr: String::new() }))
        }
    }

    fn run(fake: &Fake) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = login_claude(fake, &PathBuf::from("/tmp/r"), "7", &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    const CREATE: &str = "--clone --skills off --static-mcp none --no-progress";

    #[test]
    fn it_signs_in_in_one_sandbox_and_checks_from_a_new_one() {
        // create, tty claude, rm, create, check, rm
        let fake = Fake::new(vec![(0, "", ""), (0, "", ""), (0, "", ""), (0, "", ""), (0, SIGNED_IN, ""), (0, "", "")]);
        let (code, out, err) = run(&fake);
        assert_eq!((code, err.as_str()), (0, ""));
        let create = |n: &str| format!("create claude /tmp/r --clone --name {n} --skills off --static-mcp none --no-progress");
        assert_eq!(
            fake.verbs(),
            [
                create("kiln-login-7"),
                "tty exec -it kiln-login-7 claude".to_string(),
                "rm --force kiln-login-7".to_string(),
                create("kiln-login-check-7"),
                "exec kiln-login-check-7 claude -p Say ok. --output-format stream-json --verbose".to_string(),
                "rm --force kiln-login-check-7".to_string(),
            ]
        );
        assert!(out.contains("/login") && out.ends_with("Claude is signed in for Kiln's sandboxes.\n"), "{out}");
        assert!(CREATE.split(' ').all(|f| fake.verbs()[0].contains(f)));
    }

    #[test]
    fn a_new_sandbox_still_signed_out_exits_1_and_says_so() {
        let fake = Fake::new(vec![(0, "", ""), (0, "", ""), (0, "", ""), (0, "", ""), (1, SIGNED_OUT, ""), (0, "", "")]);
        let (code, _, err) = run(&fake);
        assert_eq!(code, 1);
        assert!(err.contains("still not signed in"), "{err}");
        assert_eq!(fake.verbs().last().unwrap(), "rm --force kiln-login-check-7", "the check's sandbox is removed");
    }

    #[test]
    fn an_expired_sign_in_is_not_signed_in() {
        let expired = r#"{"type":"result","is_error":true,"terminal_reason":"api_error","result":"Failed to authenticate: OAuth session expired and could not be refreshed"}"#;
        let fake = Fake::new(vec![(0, "", ""), (1, expired, ""), (0, "", "")]);
        assert_eq!(check(&fake, "c", Path::new("/r")), Ok(Check::NotSignedIn));
    }

    #[test]
    fn a_failed_create_stops_before_claude_and_removes_what_it_left() {
        let fake = Fake::new(vec![(1, "", "info: a kit\nerror: image is not cached\n")]);
        let (code, _, err) = run(&fake);
        assert_eq!(code, 1);
        assert!(err.contains("sbx create exited 1: info: a kit"), "{err}");
        assert_eq!(fake.verbs()[1..], ["rm --force kiln-login-7"]);
    }

    #[test]
    fn a_check_that_cannot_tell_exits_1_with_the_reason() {
        let fake = Fake::new(vec![(0, "", ""), (0, "", ""), (0, "", ""), (0, "", ""), (1, "not json", ""), (0, "", "")]);
        let (code, _, err) = run(&fake);
        assert_eq!(code, 1);
        assert!(err.contains("the check could not tell"), "{err}");
    }
}
