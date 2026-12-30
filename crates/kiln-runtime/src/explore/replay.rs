//! The replay: one candidate's driver steps run again, twice, in a sandbox of their own by a trusted script (`explore-replay.sh`), no
//! model. A candidate reproduces when its one observation shows both times. The bug's screenshot is taken by the replay, never by the
//! station: a picture is kept only when both runs reproduced it and no secret is in its bytes.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::explore::answers::Candidate;
use crate::gates::sandbox::GateSandboxJob;
use crate::implement::evidence::scan;
use crate::implement::evidence_app::AppRunner;

/// The script, in the factory folder's read-only mount.
pub const REPLAY_SCRIPT: &str = "/opt/kiln/factory/scripts/explore-replay.sh";
/// The two files the script writes: the verdict and the picture.
pub const VERDICT_FILE: &str = "replay.json";
pub const PICTURE_FILE: &str = "shot.png";

/// What the replay of one candidate came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replayed {
    /// Whether the observation showed in both runs.
    pub reproduced_twice: bool,
    /// The picture the second run took, when both reproduced it and nothing secret is in it.
    pub screenshot: Option<Vec<u8>>,
    /// Whether a secret was found in the picture (the bug is dropped and counted).
    pub leaked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    /// The job could not run or the script failed.
    Failed(String),
    /// What it wrote cannot be read as a verdict.
    Unreadable(String),
}

/// The candidate as the script gets it: Kiln's own writing of the parts a replay needs, never the model's raw text.
pub fn input_json(c: &Candidate) -> String {
    json!({
        "language": c.language.tag(),
        "observation": c.to_json()["observation"],
        "steps": c.steps.iter().map(crate::explore::driver::Action::to_json).collect::<Vec<_>>(),
    })
    .to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVerdict {
    runs: Vec<RawRun>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRun {
    reproduced: bool,
    #[allow(dead_code)]
    error: Option<String>,
}

/// What each of the two runs said, read strictly: exactly two runs, no other field.
pub fn parse_verdict(json: &str) -> Result<[bool; 2], String> {
    let raw: RawVerdict = serde_json::from_str(json).map_err(|e| format!("not a verdict: {e}"))?;
    match raw.runs.as_slice() {
        [first, second] => Ok([first.reproduced, second.reproduced]),
        other => Err(format!("a verdict has two runs, not {}", other.len())),
    }
}

/// What the replay's job is made of.
pub struct ReplayJob<'a> {
    /// The run item's identifier (`CLM-<n>`).
    pub run: &'a str,
    pub workspace: &'a Path,
    pub main: &'a Path,
    pub factory: &'a Path,
    pub sha: &'a str,
    pub base: &'a str,
    pub port: u16,
    pub out_dir: &'a Path,
    pub timeout: Duration,
    pub restricted_uid: u32,
}

/// The `app` step of the gate sandbox running the replay script on one candidate.
pub fn job_of(job: &ReplayJob, c: &Candidate) -> GateSandboxJob {
    GateSandboxJob {
        issue: job.run.to_string(),
        step: "app".to_string(),
        workspace: job.workspace.to_path_buf(),
        main: job.main.to_path_buf(),
        factory: job.factory.to_path_buf(),
        head: job.sha.to_string(),
        base: job.base.to_string(),
        red: None,
        port: job.port,
        faults_file: None,
        proved: None,
        out_dir: job.out_dir.to_path_buf(),
        timeout: job.timeout,
        command: Some(vec!["sh".to_string(), REPLAY_SCRIPT.to_string(), job.port.to_string(), input_json(c)]),
        restricted_uid: job.restricted_uid,
        outputs: vec![VERDICT_FILE.to_string(), PICTURE_FILE.to_string()],
        report: None,
    }
}

/// Runs the replay of one candidate and reads its verdict. The sandbox's own words are never repeated in an error: they may carry
/// what the app printed.
pub fn replay(runner: &dyn AppRunner, job: &ReplayJob, c: &Candidate, secrets: &[String]) -> Result<Replayed, ReplayError> {
    let result = runner.run(&job_of(job, c));
    if result.exit != 0 {
        return Err(ReplayError::Failed(format!("the replay's job exited {}", result.exit)));
    }
    let file = |name: &str| result.files.iter().find(|(n, _)| n == name).map(|(_, bytes)| bytes);
    let Some(verdict) = file(VERDICT_FILE) else {
        return Err(ReplayError::Failed("the replay wrote no verdict".to_string()));
    };
    let text = std::str::from_utf8(verdict).map_err(|_| ReplayError::Unreadable("replay.json is not text".to_string()))?;
    let runs = parse_verdict(text).map_err(ReplayError::Unreadable)?;
    let reproduced_twice = runs == [true, true];
    let picture = file(PICTURE_FILE).filter(|_| reproduced_twice);
    let leaked = picture.is_some_and(|bytes| scan(bytes, secrets).is_some());
    Ok(Replayed { reproduced_twice, screenshot: picture.filter(|_| !leaked).cloned(), leaked })
}

/// Something that replays a candidate. `label` names the job's folder apart from the run's other candidates.
pub trait Replayer {
    fn replay(&self, run: &str, sha: &str, label: &str, c: &Candidate) -> Result<Replayed, ReplayError>;
}

/// The real replayer: the app sandbox, the run's port, a private folder per candidate for what the job returns.
pub struct SandboxReplayer<'a> {
    pub runner: &'a dyn AppRunner,
    pub port_of: &'a dyn Fn(&str) -> Result<u16, String>,
    pub root: &'a Path,
    pub factory: &'a Path,
    pub base: String,
    pub scratch: &'a Path,
    pub timeout: Duration,
    pub restricted_uid: u32,
    pub secrets: &'a [String],
}

impl Replayer for SandboxReplayer<'_> {
    fn replay(&self, run: &str, sha: &str, label: &str, c: &Candidate) -> Result<Replayed, ReplayError> {
        let port = (self.port_of)(run).map_err(|e| ReplayError::Failed(format!("no port for the run's app: {e}")))?;
        let out_dir = self.scratch.join(format!("{run}-{label}"));
        std::fs::create_dir_all(&out_dir).map_err(|e| ReplayError::Failed(format!("the replay's folder cannot be made: {e}")))?;
        let job = ReplayJob {
            run,
            workspace: self.root,
            main: self.root,
            factory: self.factory,
            sha,
            base: &self.base,
            port,
            out_dir: &out_dir,
            timeout: self.timeout,
            restricted_uid: self.restricted_uid,
        };
        let result = replay(self.runner, &job, c, self.secrets);
        let _ = std::fs::remove_dir_all(&out_dir);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explore::driver::Action;
    use crate::explore::rules::{Lang, Observation};
    use crate::gates::sandbox::JobResult;
    use std::cell::RefCell;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-picture";

    fn candidate() -> Candidate {
        Candidate {
            title: "Bus map throws".into(),
            page: "/maps.html".into(),
            language: Lang::FrCa,
            expected: "it draws".into(),
            actual: "TypeError".into(),
            observation: Observation::ConsoleError("TypeError: x".into()),
            steps: vec![Action::SetLanguage { lang: Lang::FrCa }, Action::Goto { path: "/maps.html".into() }, Action::Console],
            severity_hint: None,
        }
    }

    fn job<'a>(dir: &'a Path) -> ReplayJob<'a> {
        ReplayJob {
            run: "CLM-500",
            workspace: dir,
            main: Path::new("/srv/main"),
            factory: Path::new("/srv/factory"),
            sha: "abc123",
            base: "origin/main",
            port: 20007,
            out_dir: dir,
            timeout: Duration::from_secs(600),
            restricted_uid: 2001,
        }
    }

    struct Fake {
        answer: JobResult,
        jobs: RefCell<Vec<GateSandboxJob>>,
    }

    impl AppRunner for Fake {
        fn run(&self, job: &GateSandboxJob) -> JobResult {
            self.jobs.borrow_mut().push(job.clone());
            self.answer.clone()
        }
    }

    fn fake(exit: i32, files: Vec<(&str, &[u8])>) -> Fake {
        Fake {
            answer: JobResult {
                exit,
                out: "the app printed hunter2".into(),
                files: files.into_iter().map(|(n, b)| (n.to_string(), b.to_vec())).collect(),
                dropped: vec![],
            },
            jobs: RefCell::default(),
        }
    }

    fn verdict(a: bool, b: bool) -> String {
        format!(r#"{{"runs":[{{"reproduced":{a},"error":null}},{{"reproduced":{b},"error":"x"}}]}}"#)
    }

    #[test]
    fn a_candidate_that_reproduces_once_but_not_twice_is_dropped() {
        let dir = Path::new("/w");
        for (a, b) in [(true, false), (false, true), (false, false)] {
            let v = verdict(a, b);
            let replayed = replay(&fake(0, vec![(VERDICT_FILE, v.as_bytes()), (PICTURE_FILE, PNG)]), &job(dir), &candidate(), &[]).unwrap();
            assert!(!replayed.reproduced_twice, "{a} {b}");
            assert_eq!(replayed.screenshot, None, "a picture of a bug that did not reproduce twice is not kept");
        }
    }

    #[test]
    fn the_screenshot_comes_from_the_replay_not_the_agent() {
        let dir = Path::new("/w");
        let v = verdict(true, true);
        let runner = fake(0, vec![(VERDICT_FILE, v.as_bytes()), (PICTURE_FILE, PNG)]);
        let replayed = replay(&runner, &job(dir), &candidate(), &[]).unwrap();
        assert_eq!(replayed, Replayed { reproduced_twice: true, screenshot: Some(PNG.to_vec()), leaked: false });
        // The job is the app step running the trusted script, and the candidate it gets is Kiln's writing of it.
        let sent = runner.jobs.borrow()[0].clone();
        assert_eq!((sent.step.as_str(), sent.issue.as_str(), sent.head.as_str(), sent.port), ("app", "CLM-500", "abc123", 20007));
        let command = sent.command.clone().unwrap();
        assert_eq!(&command[..3], ["sh", REPLAY_SCRIPT, "20007"]);
        let sent_candidate: serde_json::Value = serde_json::from_str(&command[3]).unwrap();
        assert_eq!(sent_candidate["language"], "fr-CA");
        assert_eq!(sent_candidate["observation"], serde_json::json!({"kind": "console_error", "text": "TypeError: x"}));
        assert_eq!(sent_candidate["steps"][1], serde_json::json!({"action": "goto", "path": "/maps.html"}));
        assert!(sent_candidate.get("title").is_none() && sent_candidate.get("actual").is_none(), "only what a replay needs");
        assert_eq!(sent.outputs, [VERDICT_FILE, PICTURE_FILE]);
        assert!(crate::gates::sandbox::valid_job(&sent).is_ok());
    }

    #[test]
    fn a_reproduced_bug_without_a_picture_has_none_and_a_secret_in_the_picture_is_withheld_and_counted() {
        let dir = Path::new("/w");
        let v = verdict(true, true);
        let none = replay(&fake(0, vec![(VERDICT_FILE, v.as_bytes())]), &job(dir), &candidate(), &[]).unwrap();
        assert_eq!((none.reproduced_twice, none.screenshot.clone(), none.leaked), (true, None, false));
        let leaking = [PNG, b" ghp_abcdefghijklmnopqrstuvwxyz0123456789"].concat();
        let by_pattern = replay(&fake(0, vec![(VERDICT_FILE, v.as_bytes()), (PICTURE_FILE, &leaking)]), &job(dir), &candidate(), &[]).unwrap();
        assert_eq!((by_pattern.screenshot, by_pattern.leaked), (None, true));
        let own = [PNG, b" hunter2inside"].concat();
        let by_value =
            replay(&fake(0, vec![(VERDICT_FILE, v.as_bytes()), (PICTURE_FILE, &own)]), &job(dir), &candidate(), &["hunter2inside".to_string()]).unwrap();
        assert_eq!((by_value.screenshot, by_value.leaked), (None, true));
    }

    #[test]
    fn a_failed_job_a_missing_or_garbled_verdict_is_an_error_that_never_repeats_the_sandbox_output() {
        let dir = Path::new("/w");
        for runner in [fake(1, vec![]), fake(0, vec![]), fake(0, vec![(PICTURE_FILE, PNG)])] {
            let Err(ReplayError::Failed(why)) = replay(&runner, &job(dir), &candidate(), &["hunter2".to_string()]) else { panic!("expected a failure") };
            assert!(!why.contains("hunter2"), "{why}");
        }
        for bad in [
            "{",
            r#"{"runs":[]}"#,
            &verdict(true, true).replace("]}", r#"],"x":1}"#),
            r#"{"runs":[{"reproduced":true,"error":null}]}"#,
            r#"{"runs":[{"reproduced":"yes","error":null},{"reproduced":true,"error":null}]}"#,
        ] {
            assert!(matches!(replay(&fake(0, vec![(VERDICT_FILE, bad.as_bytes())]), &job(dir), &candidate(), &[]), Err(ReplayError::Unreadable(_))), "{bad}");
        }
        assert!(matches!(replay(&fake(0, vec![(VERDICT_FILE, &[0xff, 0xfe][..])]), &job(dir), &candidate(), &[]), Err(ReplayError::Unreadable(_))));
    }

    #[test]
    fn the_sandbox_replayer_makes_and_removes_a_folder_per_candidate() {
        let scratch = tempfile::tempdir().unwrap();
        let v = verdict(true, true);
        let runner = fake(0, vec![(VERDICT_FILE, v.as_bytes()), (PICTURE_FILE, PNG)]);
        let port = |run: &str| -> Result<u16, String> { if run == "CLM-500" { Ok(20007) } else { Err("none".into()) } };
        let replayer = SandboxReplayer {
            runner: &runner,
            port_of: &port,
            root: Path::new("/srv/clone"),
            factory: Path::new("/srv/factory"),
            base: "origin/main".into(),
            scratch: scratch.path(),
            timeout: Duration::from_secs(60),
            restricted_uid: 2001,
            secrets: &[],
        };
        assert!(replayer.replay("CLM-500", "abc123", "v1-abc", &candidate()).unwrap().reproduced_twice);
        let sent = runner.jobs.borrow()[0].clone();
        assert_eq!(sent.out_dir, scratch.path().join("CLM-500-v1-abc"));
        assert!(!sent.out_dir.exists(), "removed after the run");
        assert!(matches!(replayer.replay("CLM-9", "abc123", "x", &candidate()), Err(ReplayError::Failed(m)) if m.contains("no port")));
    }
}
