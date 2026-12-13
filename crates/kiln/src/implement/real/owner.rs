//! The product owner's station on the host (`ClaudeImplementStations::product_owner`), a child module of `implement_real.rs`.
//!
//! It runs in a sandbox provisioned with the app role (the host builds nothing for it): the worktree is copied in, a fresh scratch
//! folder is made inside the sandbox, and the agent writes its pictures and scripts there. What comes back is data: the reply as
//! the validator read it, and the plain `.png` and `.cjs` files of that folder, scanned for the credential in the sandbox
//! (`runner_owner`). The host never executes any of it.
//!
//! Its input is `product_owner_inputs` and nothing else: the issue block below holds the paths and numbers of the run and what
//! `OwnerInputs::render` says. No record, evidence, report or note of the implementer or the reviewer can reach it.

use std::path::Path;

use kiln_core::accept::OwnerInputs;
use kiln_core::accept_verdict::OWNER_SCHEMA;
use kiln_core::facts::IssueKey;
use kiln_core::provider::{Outcome, Station};

use super::{ClaudeImplementStations, STOP_LIMIT, STOP_LOGIN, Stop, agent_name, is_bad_answer};
use crate::gates::sandbox::CLONE;
use crate::implement::pass::{OwnerRun, Ran};
use crate::sandbox::runner::{StationJob, StationMode, StationRun, run_station};
use crate::sandbox::runner_provision::{Provisioning, Role};

/// Where the sandbox keeps `node` (the one the image's package manager installs).
const NODE_DIR: &str = "/usr/bin";

/// The station's input: the run's own words, then the inputs. `scratch` is the folder inside the sandbox.
pub(super) fn owner_block(inputs: &OwnerInputs, head: &str, port: u16, scratch: &str) -> String {
    format!(
        "Worktree: {CLONE}\nHead: {head}\nScratch folder: {scratch}\nE2E_PORT: {port}\nNode folder: {NODE_DIR}\nDATABASE_URL: in your environment\n\n{}",
        inputs.render()
    )
}

/// The job: a provisioned station in the default mode on the issue's worktree, whose scratch folder is read out after its answer.
pub(super) fn owner_job<'a>(
    key: &'a IssueKey,
    block: &'a str,
    agent_file: &'a str,
    dir: &'a Path,
    provisioning: Provisioning<'a>,
    secrets: &'a [String],
) -> StationJob<'a> {
    StationJob {
        station: Station::ProductOwner,
        issue: key,
        issue_block: block,
        agent_file_text: agent_file,
        schema: Some(OWNER_SCHEMA),
        mode: StationMode::Default,
        provision: Some(Role::App),
        provisioning: Some(provisioning),
        secrets,
        workspace: Some(dir),
        export_from: None,
        max_bundle_bytes: 0,
        files: &[],
    }
}

/// What a finished run comes to: the reply text and the files, or why there are none.
pub(super) fn owner_ran(run: StationRun) -> Ran<OwnerRun> {
    let stop = match run.outcome {
        Outcome::LoginError => Some(STOP_LOGIN),
        Outcome::LimitReached { .. } => Some(STOP_LIMIT),
        _ => None,
    };
    let (reply, files) = (run.reply.clone(), run.files.clone());
    match (crate::intake::triage_cmd::run_result(run), reply) {
        (Ok(_), Some(raw)) => Ran::Done(OwnerRun { raw, files }),
        (Ok(_), None) => Ran::Failed("the product owner left no reply".to_string()),
        (Err(detail), _) => match stop {
            Some(phrase) => Ran::Stop(Stop { phrase, detail }),
            None if is_bad_answer(&detail) => Ran::Bad(detail),
            None => Ran::Failed(detail),
        },
    }
}

impl ClaudeImplementStations<'_> {
    /// `ImplementStations::product_owner`: `dir` is the issue's worktree on the host, `scratch` the new folder in the sandbox.
    pub(super) fn owner(
        &self,
        inputs: &OwnerInputs,
        head: &str,
        port: u16,
        scratch: &Path,
        dir: &Path,
    ) -> Ran<OwnerRun> {
        let agent = format!(".claude/agents/{}.md", agent_name(Station::ProductOwner));
        let agent_file = match std::fs::read_to_string(self.root.join(&agent)) {
            Ok(text) => text,
            Err(e) => return Ran::Failed(format!("{agent} cannot be read: {e}")),
        };
        let Some(scratch) = scratch
            .to_str()
            .filter(|s| crate::sandbox::runner_owner::valid_dir(s))
        else {
            return Ran::Failed(
                "the product owner's scratch folder is not a plain folder below /tmp".to_string(),
            );
        };
        let implement = match self.cfg.implement() {
            Ok(implement) => implement,
            Err(problems) => {
                return Ran::Failed(format!(
                    "[implement] does not load: {}",
                    problems.join("; ")
                ));
            }
        };
        let Some(gate) = implement.gate_sandbox.as_ref() else {
            return Ran::Failed(
                "[implement.gate_sandbox] is required: the product owner runs the app in a sandbox"
                    .to_string(),
            );
        };
        let block = owner_block(inputs, head, port, scratch);
        let key = IssueKey {
            repo: self.cfg.repo.clone(),
            identifier: inputs.key().to_string(),
        };
        let provisioning = Provisioning {
            gate,
            main: self.root,
            port,
            out_dir: Some(scratch),
        };
        let job = owner_job(&key, &block, &agent_file, dir, provisioning, self.secrets);
        owner_ran(run_station(
            self.sandbox,
            self.store,
            self.runner,
            &job,
            self.now,
        ))
    }
}

#[cfg(test)]
mod tests {
    use kiln_core::accept::{OwnerIssue, product_owner_inputs};
    use kiln_core::record::Comment;

    use super::*;
    use crate::config::GateSandboxConfig;

    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const PLAN: &str = "**Factory \u{b7} plan**\n\n## Change\nDraw the street.\n\n## Where\nIMPLEMENTER-WHERE-NOTE\n\n## Release\nminor\n";

    fn comment(author: &str, body: &str, at: i64) -> Comment {
        Comment {
            id: format!("c{at}"),
            author: author.into(),
            created_at: at,
            body: body.into(),
        }
    }

    fn inputs() -> OwnerInputs {
        let issue = OwnerIssue {
            key: "CLM-7".into(),
            title: "Draw a street".into(),
            description: "As a person I draw.".into(),
        };
        let comments = [
            comment("alex", "Please make it blue.", 1_800_000_000_000),
            comment(
                "bot",
                "**Factory \u{b7} green** `abc`\nIMPLEMENTER-NOTE the implementer said it works",
                2,
            ),
            comment(
                "bot",
                "**Factory \u{b7} review 1: pass** `abc`\nREVIEWER-NOTE all fine",
                3,
            ),
            comment("bot", "a plain comment of the factory's own account", 4),
            comment("github-app", "EVIDENCE-LINK https://x/evidence.png", 5),
        ];
        let machine = ["bot".to_string(), "github-app".to_string()];
        product_owner_inputs(&issue, &comments, &machine, PLAN, &[]).unwrap()
    }

    #[test]
    fn the_station_input_has_no_implementer_or_reviewer_text() {
        let block = owner_block(&inputs(), HEAD, 20007, "/tmp/owner-1");
        // Exactly the run's own words, then the inputs: nothing else is in it.
        let expected = format!(
            "Worktree: /work/repo\nHead: {HEAD}\nScratch folder: /tmp/owner-1\nE2E_PORT: 20007\nNode folder: /usr/bin\nDATABASE_URL: in your environment\n\n{}",
            inputs().render()
        );
        assert_eq!(block, expected);
        for text in [
            "IMPLEMENTER",
            "REVIEWER",
            "EVIDENCE",
            "Factory",
            "plain comment of the factory",
            "Where",
            "Release",
            "review",
            "green",
        ] {
            assert!(!block.contains(text), "{text}: {block}");
        }
        assert!(
            block.contains("Please make it blue.")
                && block.contains("Draw the street.")
                && block.contains("As a person I draw."),
            "{block}"
        );
    }

    #[test]
    fn the_job_is_a_provisioned_app_station_that_returns_its_folder_and_nothing_is_added() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("provision.sh"), b"#!/bin/bash\n").unwrap();
        let gate = GateSandboxConfig {
            cpus: 4,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 30,
            app_timeout_min: 30,
            provision_script: tmp.path().join("provision.sh"),
            tiles_dir: "/srv/tiles".into(),
            registries: vec!["index.crates.io".into()],
            template: None,
        };
        let key = IssueKey {
            repo: "o/r".into(),
            identifier: "CLM-7".into(),
        };
        let block = owner_block(&inputs(), HEAD, 20007, "/tmp/owner-1");
        let dir = Path::new("/work/clm-7");
        let secrets = vec!["s3cret".to_string()];
        let provisioning = Provisioning {
            gate: &gate,
            main: Path::new("/srv/main"),
            port: 20007,
            out_dir: Some("/tmp/owner-1"),
        };
        let job = owner_job(&key, &block, "AGENT", dir, provisioning, &secrets);
        assert_eq!(
            (job.station, job.mode, job.provision),
            (Station::ProductOwner, StationMode::Default, Some(Role::App))
        );
        assert_eq!(job.issue_block, block);
        assert_eq!(
            (
                job.schema,
                job.workspace,
                job.export_from.as_deref(),
                job.max_bundle_bytes
            ),
            (Some(OWNER_SCHEMA), Some(dir), None, 0)
        );
        assert!(
            job.files.is_empty(),
            "no file is put into the sandbox besides the worktree"
        );
        assert_eq!(job.provisioning.unwrap().out_dir, Some("/tmp/owner-1"));
        assert_eq!(job.secrets, &secrets[..]);
    }

    #[test]
    fn a_run_comes_back_as_its_reply_and_files_or_as_why_not() {
        let ok = StationRun {
            outcome: Outcome::Succeeded,
            result: Some(serde_json::json!({"verdict": "cannot-judge"})),
            model: None,
            denials: vec![],
            sandbox: String::new(),
            attempt_id: None,
            bundle: None,
            reply: Some("RAW".into()),
            files: vec![("a.png".into(), vec![1])],
        };
        assert_eq!(
            owner_ran(ok.clone()),
            Ran::Done(OwnerRun {
                raw: "RAW".into(),
                files: vec![("a.png".into(), vec![1])]
            })
        );
        assert!(matches!(
            owner_ran(StationRun {
                reply: None,
                ..ok.clone()
            }),
            Ran::Failed(_)
        ));
        assert!(matches!(
            owner_ran(StationRun {
                outcome: Outcome::LoginError,
                result: None,
                ..ok.clone()
            }),
            Ran::Stop(_)
        ));
        assert!(matches!(
            owner_ran(StationRun {
                outcome: Outcome::Failed {
                    reason: "REFUSED credential scan: x".into()
                },
                result: None,
                ..ok
            }),
            Ran::Failed(_)
        ));
    }
}
