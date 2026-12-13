//! The one edit the acceptance step makes of a PR's body: the `### Product owner` block, set or taken out. A child module of
//! `github_write`, whose private reads and writes it uses. Nothing but that block changes: `with_owner_block` refuses a body whose
//! block it cannot read, and a result that does not read back as exactly the block asked for.

use kiln_core::pr_text::with_owner_block;
use serde_json::Value;

use super::{PrError, Pub, private_body, scrub};

impl Pub<'_> {
    /// Sets (`Some`) or removes (`None`) the block of the open PR `number`, as the App. Writes nothing when the body already holds
    /// exactly what was asked for.
    pub fn set_owner_block(&self, number: u64, block: Option<&str>) -> Result<(), PrError> {
        let failed = |why: String| PrError::Failed(why);
        let token = self
            .fresh()
            .map_err(|e| failed(format!("no token of the App: {}", scrub(&e, &[]))))?;
        let secret = [token.expose()];
        let n = number.to_string();
        let read = self.gh(
            &["pr", "view", &n, "--repo", self.repo, "--json", "body"],
            &token,
            false,
        );
        if read.status != Some(0) {
            return Err(failed(format!(
                "gh pr view failed (status {:?}): {}",
                read.status,
                scrub(&read.stderr, &secret)
            )));
        }
        let old = serde_json::from_str::<Value>(&read.stdout)
            .ok()
            .and_then(|v| v.get("body").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| {
                failed("the body of the PR could not be read from gh's answer".to_string())
            })?;
        let body = with_owner_block(&old, block).map_err(|e| {
            failed(format!(
                "the body of #{number} is not edited: {}",
                scrub(&e, &secret)
            ))
        })?;
        if body == old {
            return Ok(());
        }
        let (_dir, file) = private_body(&body, token.expose()).map_err(failed)?;
        let out = self.gh(
            &[
                "pr",
                "edit",
                &n,
                "--repo",
                self.repo,
                "--body-file",
                &file.to_string_lossy(),
            ],
            &token,
            true,
        );
        if out.status != Some(0) {
            return Err(failed(format!(
                "gh pr edit failed (status {:?}): {}",
                out.status,
                scrub(&out.stderr, &secret)
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::host::GitHost;
    use crate::merge::batch_cmd::Secret;
    use crate::shared::shell::{CmdOut, Recorder, Shell};

    const TOKEN: &str = "ghs_TOPSECRETTOKEN0123";
    const OLD: &str =
        "Part of CLM-7: x\n\nRelease: none\n\n## Reviewers\n- a\n\n---\nattribution\n";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn token() -> Result<Secret, String> {
        Ok(Secret::for_test(TOKEN))
    }

    fn publisher<'a>(shell: &'a dyn Shell, tok: &'a dyn Fn() -> Result<Secret, String>) -> Pub<'a> {
        Pub {
            git: GitHost {
                shell,
                repo: PathBuf::from("/m"),
            },
            shell,
            token: tok,
            repo: "o/r",
            base: "main",
            evidence_branch: "factory-evidence",
        }
    }

    fn body_json(body: &str) -> CmdOut {
        Recorder::ok(&serde_json::json!({ "body": body }).to_string())
    }

    #[test]
    fn the_block_is_read_then_written_with_one_edit_that_touches_no_title() {
        let shell = Recorder::new(vec![body_json(OLD), Recorder::ok("")]);
        let block = kiln_core::pr_text::owner_block(HEAD, &[], "{}").unwrap();
        publisher(&shell, &token)
            .set_owner_block(12, Some(&block))
            .unwrap();
        let calls = shell.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].args,
            ["pr", "view", "12", "--repo", "o/r", "--json", "body"]
        );
        assert_eq!(calls[1].args[..5], ["pr", "edit", "12", "--repo", "o/r"]);
        assert!(!calls[1].args.iter().any(|a| a == "--title"));
        assert!(
            !format!("{:?}", calls.iter().map(|c| &c.args).collect::<Vec<_>>()).contains(TOKEN),
            "the token is never in argv"
        );
    }

    #[test]
    fn a_body_that_already_says_it_is_not_written_again_and_an_unreadable_one_is_refused() {
        // Removing a block that is not there changes nothing, so nothing is written.
        let shell = Recorder::new(vec![body_json(OLD)]);
        publisher(&shell, &token).set_owner_block(12, None).unwrap();
        assert_eq!(shell.calls.borrow().len(), 1, "only the read ran");
        // A body with no `## Reviewers` cannot take a block: refused after the read, nothing written.
        let shell = Recorder::new(vec![body_json("just text")]);
        let block = kiln_core::pr_text::owner_block(HEAD, &[], "{}").unwrap();
        assert!(matches!(
            publisher(&shell, &token).set_owner_block(12, Some(&block)),
            Err(PrError::Failed(_))
        ));
        assert_eq!(shell.calls.borrow().len(), 1);
        // A read that fails or is not a body writes nothing.
        for out in [
            Recorder::ok("not json"),
            Recorder::ok("{}"),
            CmdOut {
                stdout: String::new(),
                stderr: "boom".into(),
                status: Some(1),
            },
        ] {
            let shell = Recorder::new(vec![out]);
            assert!(publisher(&shell, &token).set_owner_block(12, None).is_err());
            assert_eq!(shell.calls.borrow().len(), 1);
        }
    }
}
