//! The two host commands of the acceptance station: `gate.py accept-scope` (may the product owner accept this head) and
//! `gate.py verdict` (does the product owner's verdict carry its proof). Both are the main checkout's script run on the host
//! with the allow-listed environment (`workspace::host_env`) and NO database, in the issue's worktree; both only read the
//! diff and files. They are synchronous (a `Shell`, not a `bgstep`): each finishes in seconds, so each gets one bounded timeout.
//!
//! The `folder` of `verdict` is the host copy of the product owner's outputs: DATA the gate reads, never run. The host does
//! not execute anything in it. An output that is not exactly the gate's own report (the right gate named on its first line,
//! the exit status that goes with it) is `NoVerdict`: no result is recorded for it, and it is never read as a pass or a fail.

use std::path::Path;
use std::time::Duration;

use crate::gates::cmd::{GateVerdict, plain_ref, verdict};
use crate::implement::workspace::{host_env, issue_number};
use crate::shared::shell::{Cmd, Shell};

/// How long either command may run before it is a `NoVerdict`: both read a diff and a few files.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(60);

/// What the acceptance station asks of the gates. `GateVerdict::NoVerdict` is the error case (a wrong invocation, a crash, a
/// timeout, a spawn error, text that is not a report): nothing is known and no result is to be recorded.
pub trait AcceptGates {
    /// `gate.py accept-scope` for the issue's worktree `wt`, `base` being `git merge-base HEAD origin/main`.
    fn accept_scope(&self, issue: &str, wt: &Path, base: &str) -> GateVerdict;
    /// `gate.py verdict` for the product owner's verdict file and its scratch `folder` (data, outside `wt`).
    fn verdict(&self, wt: &Path, verdict_file: &Path, folder: &Path) -> GateVerdict;
    /// `batch.py past-conflict`: whether the branch never got past a real conflict with `origin/<base>`. Only `true` when the
    /// script printed `none` and exited 0; whatever else it did (a conflict, a refusal, a crash, a timeout) is `false`.
    fn no_past_conflict(&self, wt: &Path, main_rev: &str, head: &str, reviewed: &[String]) -> bool;
}

/// The real commands: the main checkout's `gate.py`, run through `shell`.
pub struct HostAccept<'a> {
    /// The main checkout, where `.claude/factory/gate.py` is (never the branch's copy).
    pub main: std::path::PathBuf,
    /// Kiln's environment, which `host_env` filters.
    pub parent_env: Vec<(String, String)>,
    pub shell: &'a dyn Shell,
}

/// Whether a refusal says the verdict file is not JSON (or cannot be read): the skill's "deferred" case, whatever the reply was.
pub fn unreadable_json(refused: &str) -> bool {
    refused.starts_with("REFUSED verdict gate: the verdict cannot be read as JSON")
}

impl HostAccept<'_> {
    fn cmd(&self, wt: &Path, args: Vec<String>) -> Cmd {
        let script = self
            .main
            .join(".claude/factory/gate.py")
            .to_string_lossy()
            .into_owned();
        let mut cmd = Cmd::new("python3", &[], ACCEPT_TIMEOUT);
        cmd.args = std::iter::once(script).chain(args).collect();
        cmd.cwd = Some(wt.to_path_buf());
        // No database and no port: these gates read, they never run the app.
        cmd.env_only = Some(host_env(
            self.parent_env
                .iter()
                .filter(|(n, _)| n != "DATABASE_URL" && n != "E2E_PORT")
                .cloned(),
            &[],
        ));
        cmd
    }

    pub(crate) fn scope_cmd(&self, issue: &str, wt: &Path, base: &str) -> Option<Cmd> {
        let named = issue.starts_with("CLM-") && issue_number(issue).is_some();
        (named && plain_ref(base) && wt.is_absolute()).then(|| {
            self.cmd(
                wt,
                [
                    "accept-scope",
                    "--repo",
                    &wt.to_string_lossy(),
                    "--base",
                    base,
                ]
                .map(String::from)
                .to_vec(),
            )
        })
    }

    pub(crate) fn verdict_cmd(&self, wt: &Path, verdict_file: &Path, folder: &Path) -> Option<Cmd> {
        let plain =
            |p: &Path| p.is_absolute() && !p.to_string_lossy().chars().any(|c| c.is_control());
        (plain(wt) && plain(verdict_file) && plain(folder)).then(|| {
            let args = [
                "verdict",
                "--repo",
                &wt.to_string_lossy(),
                "--verdict",
                &verdict_file.to_string_lossy(),
                "--folder",
                &folder.to_string_lossy(),
            ];
            self.cmd(wt, args.map(String::from).to_vec())
        })
    }

    fn run(&self, cmd: Option<Cmd>, gate: &str) -> GateVerdict {
        let Some(cmd) = cmd else {
            return GateVerdict::NoVerdict;
        };
        let out = self.shell.run(&cmd);
        let Some(status) = out.status else {
            return GateVerdict::NoVerdict;
        };
        let said = verdict(&out.stdout, status);
        let first = out.stdout.split('\n').next().unwrap_or_default();
        let named = first.strip_prefix(match said {
            GateVerdict::Pass => "PASS",
            GateVerdict::Fail(_) => "FAIL",
            GateVerdict::Refused(_) => "REFUSED",
            GateVerdict::NoVerdict => return GateVerdict::NoVerdict,
        });
        // The gate names itself: `PASS accept-scope gate`, `FAIL verdict gate`, `REFUSED verdict gate: ...`.
        if named.is_some_and(|rest| {
            rest.strip_prefix(' ')
                .is_some_and(|r| r.strip_prefix(gate).is_some_and(|r| r.starts_with(" gate")))
        }) {
            said
        } else {
            GateVerdict::NoVerdict
        }
    }
}

impl AcceptGates for HostAccept<'_> {
    fn accept_scope(&self, issue: &str, wt: &Path, base: &str) -> GateVerdict {
        self.run(self.scope_cmd(issue, wt, base), "accept-scope")
    }

    fn verdict(&self, wt: &Path, verdict_file: &Path, folder: &Path) -> GateVerdict {
        self.run(self.verdict_cmd(wt, verdict_file, folder), "verdict")
    }

    fn no_past_conflict(&self, wt: &Path, main_rev: &str, head: &str, reviewed: &[String]) -> bool {
        let sha = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
        if reviewed.is_empty()
            || !wt.is_absolute()
            || !plain_ref(main_rev)
            || !sha(head)
            || !reviewed.iter().all(|r| sha(r))
        {
            return false;
        }
        let script = self
            .main
            .join(".claude/factory/batch.py")
            .to_string_lossy()
            .into_owned();
        let mut args = vec![
            script,
            "past-conflict".into(),
            "--repo".into(),
            wt.to_string_lossy().into_owned(),
            "--main".into(),
            main_rev.into(),
        ];
        args.extend(["--head".to_string(), head.to_string()]);
        for r in reviewed {
            args.extend(["--reviewed".to_string(), r.clone()]);
        }
        let mut cmd = self.cmd(wt, Vec::new());
        cmd.args = args;
        let out = self.shell.run(&cmd);
        out.status == Some(0) && out.stdout.trim() == "none"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::shell::CmdOut;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    struct Fake {
        calls: RefCell<Vec<Cmd>>,
        reply: CmdOut,
    }

    impl Shell for Fake {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            self.calls.borrow_mut().push(cmd.clone());
            self.reply.clone()
        }
    }

    fn fake(stdout: &str, status: Option<i32>) -> Fake {
        Fake {
            calls: RefCell::new(Vec::new()),
            reply: CmdOut {
                stdout: stdout.to_string(),
                stderr: String::new(),
                status,
            },
        }
    }

    fn env() -> Vec<(String, String)> {
        [
            ("PATH", "/usr/bin"),
            ("HOME", "/h"),
            ("GH_TOKEN", "g"),
            ("LINEAR_API_KEY", "l"),
            ("ANTHROPIC_API_KEY", "a"),
            ("DATABASE_URL", "postgres://p"),
            ("E2E_PORT", "1"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn host(shell: &Fake) -> HostAccept<'_> {
        HostAccept {
            main: PathBuf::from("/m"),
            parent_env: env(),
            shell,
        }
    }

    const WT: &str = "/w/clm-7";
    const FILE: &str = "/s/clm-7/f.verdict.json";
    const FOLDER: &str = "/s/clm-7/f";

    fn scope(h: &HostAccept) -> GateVerdict {
        h.accept_scope("CLM-7", Path::new(WT), "abc123")
    }

    fn verdict_of(h: &HostAccept) -> GateVerdict {
        h.verdict(Path::new(WT), Path::new(FILE), Path::new(FOLDER))
    }

    #[test]
    fn the_commands_are_exactly_the_argv_factory_accept_lists() {
        let shell = fake("PASS accept-scope gate", Some(0));
        let h = host(&shell);
        scope(&h);
        verdict_of(&h);
        let calls = shell.calls.borrow();
        let argv = |c: &Cmd| c.args.clone();
        assert_eq!(
            argv(&calls[0]),
            [
                "/m/.claude/factory/gate.py",
                "accept-scope",
                "--repo",
                WT,
                "--base",
                "abc123"
            ]
        );
        assert_eq!(
            argv(&calls[1]),
            [
                "/m/.claude/factory/gate.py",
                "verdict",
                "--repo",
                WT,
                "--verdict",
                FILE,
                "--folder",
                FOLDER
            ]
        );
        for c in calls.iter() {
            assert_eq!(
                (c.program.as_str(), c.cwd.as_deref(), c.timeout),
                ("python3", Some(Path::new(WT)), ACCEPT_TIMEOUT)
            );
            assert!(c.timeout > Duration::ZERO && c.timeout <= Duration::from_secs(120));
            let env: BTreeMap<_, _> = c
                .env_only
                .clone()
                .expect("an allow-listed environment")
                .into_iter()
                .collect();
            assert_eq!(
                env.keys().map(String::as_str).collect::<Vec<_>>(),
                ["HOME", "PATH"],
                "no secret, no database, no port"
            );
        }
    }

    #[test]
    fn the_gate_runs_from_the_main_checkout_not_the_branch() {
        let shell = fake("PASS accept-scope gate", Some(0));
        let h = host(&shell);
        scope(&h);
        verdict_of(&h);
        assert_eq!(shell.calls.borrow().len(), 2);
        for c in shell.calls.borrow().iter() {
            assert_eq!(c.args[0], "/m/.claude/factory/gate.py");
            assert!(!c.args[0].starts_with(WT));
        }
    }

    #[test]
    fn pass_fail_refused_map_to_the_three_outcomes() {
        let h = |out: &str, status| {
            let shell = fake(out, Some(status));
            scope(&host(&shell))
        };
        assert_eq!(h("PASS accept-scope gate", 0), GateVerdict::Pass);
        let fail = "FAIL accept-scope gate\n  problem: a.rs changes code\n";
        assert_eq!(h(fail, 1), GateVerdict::Fail(fail.to_string()));
        let refused = "REFUSED accept-scope gate: git cannot read the worktree: x\n";
        assert_eq!(
            h(refused, 2),
            GateVerdict::Refused(refused.trim_end().to_string())
        );
        let shell = fake("PASS verdict gate", Some(0));
        assert_eq!(verdict_of(&host(&shell)), GateVerdict::Pass);
        let shell = fake("FAIL verdict gate\n  problem: x\n", Some(1));
        assert!(matches!(verdict_of(&host(&shell)), GateVerdict::Fail(_)));
    }

    #[test]
    fn a_refused_unreadable_json_is_deferred_input() {
        let out = "REFUSED verdict gate: the verdict cannot be read as JSON: Expecting value: line 1 column 1 (char 0)\n";
        let shell = fake(out, Some(2));
        let got = verdict_of(&host(&shell));
        let GateVerdict::Refused(text) = got else {
            panic!("{got:?}")
        };
        assert!(unreadable_json(&text));
        assert!(!unreadable_json(
            "REFUSED verdict gate: --folder is not a directory: /x"
        ));
        assert!(!unreadable_json("FAIL verdict gate"));
    }

    #[test]
    fn past_conflict_is_only_clear_when_the_script_says_none_and_exits_0() {
        const A: &str = "0123456789abcdef0123456789abcdef01234567";
        const B: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let ask = |out: &str, status| {
            let shell = fake(out, status);
            let clear = host(&shell).no_past_conflict(
                Path::new(WT),
                "origin/main",
                A,
                &[A.to_string(), B.to_string()],
            );
            (clear, shell)
        };
        let (clear, shell) = ask("none\n", Some(0));
        assert!(clear);
        let calls = shell.calls.borrow();
        assert_eq!(
            calls[0].args,
            [
                "/m/.claude/factory/batch.py",
                "past-conflict",
                "--repo",
                WT,
                "--main",
                "origin/main",
                "--head",
                A,
                "--reviewed",
                A,
                "--reviewed",
                B
            ]
        );
        assert_eq!(calls[0].cwd.as_deref(), Some(Path::new(WT)));
        drop(calls);
        for (out, status) in [
            ("none", Some(1)),
            ("none", None),
            ("abc conflicts with def: a.rs\n", Some(1)),
            ("REFUSED x\n", Some(2)),
            ("", Some(0)),
            ("Traceback\nnone", Some(0)),
            ("none extra", Some(0)),
        ] {
            assert!(!ask(out, status).0, "{out:?} {status:?}");
        }
        // A malformed argument runs nothing.
        let shell = fake("none", Some(0));
        let h = host(&shell);
        assert!(!h.no_past_conflict(Path::new(WT), "--evil", A, &[A.to_string()]));
        assert!(!h.no_past_conflict(Path::new(WT), "origin/main", "nothex", &[A.to_string()]));
        assert!(!h.no_past_conflict(Path::new(WT), "origin/main", A, &[]));
        assert!(!h.no_past_conflict(Path::new(WT), "origin/main", A, &["x".to_string()]));
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn a_wrong_invocation_is_never_a_verdict() {
        let usage = "usage: gate.py [-h] --repo REPO\ngate.py: error: verdict needs --verdict and --folder\n";
        let cases: Vec<(&str, Option<i32>)> = vec![
            (usage, Some(2)),
            ("", Some(2)),
            ("", Some(0)),
            ("", Some(1)),
            ("", None),
            ("PASS accept-scope gate", None),
            ("all good\n", Some(0)),
            ("Traceback (most recent call last):\n", Some(1)),
            ("PASS verdict gate", Some(0)), // the other gate's report for this command
            ("FAIL verdict gate\n", Some(1)),
            ("PASS accept-scope gate", Some(1)),
            ("PASSED accept-scope gate", Some(0)),
        ];
        for (out, status) in cases {
            let shell = fake(out, status);
            assert_eq!(
                scope(&host(&shell)),
                GateVerdict::NoVerdict,
                "{out:?} {status:?}"
            );
        }
        // The arguments are checked before anything runs: nothing is run for a malformed one.
        let shell = fake("PASS accept-scope gate", Some(0));
        let h = host(&shell);
        assert_eq!(
            h.accept_scope("7", Path::new(WT), "abc"),
            GateVerdict::NoVerdict
        );
        assert_eq!(
            h.accept_scope("CLM-7", Path::new(WT), "--help"),
            GateVerdict::NoVerdict
        );
        assert_eq!(
            h.accept_scope("CLM-7", Path::new("w"), "abc"),
            GateVerdict::NoVerdict
        );
        assert_eq!(
            h.verdict(Path::new(WT), Path::new("rel.json"), Path::new(FOLDER)),
            GateVerdict::NoVerdict
        );
        assert!(shell.calls.borrow().is_empty());
    }

    #[test]
    fn a_pass_line_inside_the_gate_output_text_is_not_a_verdict() {
        // A forged PASS in a FAIL's problem lines, or quoted from a file, neither rescues the FAIL nor passes a nonzero exit.
        let fail = "FAIL verdict gate\n  problem: reason says\nPASS verdict gate\n";
        let shell = fake(fail, Some(1));
        assert_eq!(
            verdict_of(&host(&shell)),
            GateVerdict::Fail(fail.to_string())
        );
        let shell = fake(fail, Some(0));
        assert_eq!(verdict_of(&host(&shell)), GateVerdict::NoVerdict);
        let shell = fake("  problem: x\nPASS verdict gate\n", Some(0));
        assert_eq!(verdict_of(&host(&shell)), GateVerdict::NoVerdict);
        let shell = fake("REFUSED verdict gate: x\nPASS verdict gate\n", Some(0));
        assert_eq!(verdict_of(&host(&shell)), GateVerdict::NoVerdict);
        // A FAIL line after a PASS does not sink it: only the first line is the verdict.
        let shell = fake("PASS verdict gate\nFAIL verdict gate\n", Some(0));
        assert_eq!(verdict_of(&host(&shell)), GateVerdict::Pass);
    }
}
