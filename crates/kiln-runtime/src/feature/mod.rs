//! The feature loop: the stations that ask a requester's questions, write and review the PRD and the specification, and split
//! the approved specification into tasks. All three read only and keep nothing: what a station answers is a JSON object
//! checked in `answers`, and the pass (`pass`, its rules in `rules`, its record texts in `text`, its count of failed steps in
//! `failures`) writes it into the tracker.

pub(crate) mod answers;
pub(crate) mod failures;
pub(crate) mod pass;
pub(crate) mod rules;
pub(crate) mod text;

use std::path::Path;

use kiln_core::facts::IssueKey;
use kiln_core::provider::{Outcome, Station};
use kiln_core::station::Reply;
use kiln_core::task::Stop;

use crate::config::RunnerConfig;
use crate::feature::answers::{
    BREAKDOWN_SCHEMA, BreakdownAnswer, FEATURE_SCHEMA, FeatureAnswer, REVIEW_SCHEMA, ReviewAnswer, parse_breakdown, parse_feature, parse_review,
};
use crate::implement::real::agent_name;
use crate::intake::pass::{STOP_LIMIT, STOP_LOGIN, is_bad_answer};
use crate::intake::station_host::run_result;
use crate::sandbox::Sandbox;
use crate::sandbox::runner::{StationJob, StationMode, run_station};
use crate::store::Store;

/// What the `feature` station is asked to do. The prompt's block begins with `Mode: <name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureMode {
    /// Read the request and ask the questions it leaves open, or say it is ready.
    Ask,
    /// Write the PRD, or its next draft after a review's findings.
    Prd,
    /// Write the specification, or its next draft after a review's findings.
    Spec,
    /// Revise the specification for a person's change request.
    Revise,
}

impl FeatureMode {
    fn name(self) -> &'static str {
        match self {
            FeatureMode::Ask => "ask",
            FeatureMode::Prd => "prd",
            FeatureMode::Spec => "spec",
            FeatureMode::Revise => "revise",
        }
    }
}

/// What the `feature_review` station reviews. The prompt's block begins with `Mode: <name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMode {
    Prd,
    Spec,
    /// The breakdown's tasks, for whether each can be built and checked without the others.
    Breakdown,
}

impl ReviewMode {
    fn name(self) -> &'static str {
        match self {
            ReviewMode::Prd => "prd",
            ReviewMode::Spec => "spec",
            ReviewMode::Breakdown => "breakdown",
        }
    }
}

/// The three stations. `item` is the feature work item the run is for (its runs count against that work item's cost cap);
/// `block` is what the station reads as its issue: the request, the answers, the comments and the drafts, each marked as
/// data, which the caller builds.
pub trait FeatureStations {
    fn feature(&self, item: &str, mode: FeatureMode, block: &str) -> Reply<FeatureAnswer>;
    fn review(&self, item: &str, mode: ReviewMode, block: &str) -> Reply<ReviewAnswer>;
    fn breakdown(&self, item: &str, block: &str) -> Reply<BreakdownAnswer>;
}

/// The stations as they run on the host: each a read-only sandboxed run on the source clone, no bundle and no workspace, with
/// the feature item as its work item.
pub struct ClaudeFeatureStations<'a> {
    /// The repository the run is noted under (the product's primary).
    pub repo: &'a str,
    /// Where `agents/<station>.md` is.
    pub factory_dir: &'a Path,
    /// The shared prompts, read when the factory folder has no file of its own.
    pub agents_dir: Option<&'a Path>,
    pub runner: &'a RunnerConfig,
    pub sandbox: &'a dyn Sandbox,
    pub store: &'a Store,
    pub now: &'a dyn Fn() -> i64,
    /// Values a failure reason must never repeat.
    pub secrets: &'a [String],
}

impl ClaudeFeatureStations<'_> {
    /// Runs `station` once in `mode` and reads its answer with `parse`. A signed-out Claude or a spent limit stops the pass; a
    /// reply that fails its check is `Bad`.
    fn run<A>(&self, item: &str, station: Station, mode: &str, block: &str, schema: &str, parse: fn(&str) -> Result<A, String>) -> Reply<A> {
        let agent_file = match crate::config::prompts::read_prompt(self.factory_dir, self.agents_dir, agent_name(station)) {
            Ok(text) => text,
            Err(why) => return Reply::Failed(why),
        };
        let key = IssueKey { repo: self.repo.to_string(), identifier: item.to_string() };
        let issue_block = format!("Mode: {mode}\n\n{block}");
        let job = StationJob {
            station,
            issue: &key,
            issue_block: &issue_block,
            agent_file_text: &agent_file,
            schema: Some(schema),
            mode: StationMode::Default,
            provision: None,
            provisioning: None,
            secrets: self.secrets,
            workspace: None,
            export_from: None,
            max_bundle_bytes: 0,
            files: &[],
        };
        let run = run_station(self.sandbox, self.store, self.runner, &job, self.now);
        let phrase = match run.outcome {
            Outcome::LoginError => Some(STOP_LOGIN),
            Outcome::LimitReached { .. } => Some(STOP_LIMIT),
            _ => None,
        };
        let wasted = run.wasted;
        match run_result(run) {
            Ok(value) => match parse(&value.to_string()) {
                Ok(answer) => Reply::Done(answer),
                Err(why) => Reply::Bad(format!("invalid result: {why}")),
            },
            Err(detail) => match phrase {
                Some(phrase) => Reply::Stop(Stop { phrase, detail }),
                None if is_bad_answer(&detail) => Reply::Bad(detail),
                None if wasted => Reply::Wasted(detail),
                None => Reply::Failed(detail),
            },
        }
    }
}

impl FeatureStations for ClaudeFeatureStations<'_> {
    fn feature(&self, item: &str, mode: FeatureMode, block: &str) -> Reply<FeatureAnswer> {
        self.run(item, Station::Feature, mode.name(), block, FEATURE_SCHEMA, parse_feature)
    }

    fn review(&self, item: &str, mode: ReviewMode, block: &str) -> Reply<ReviewAnswer> {
        self.run(item, Station::FeatureReview, mode.name(), block, REVIEW_SCHEMA, parse_review)
    }

    fn breakdown(&self, item: &str, block: &str) -> Reply<BreakdownAnswer> {
        self.run(item, Station::Breakdown, "breakdown", block, BREAKDOWN_SCHEMA, parse_breakdown)
    }
}

/// What a [`FakeStations`] was asked, in order.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Asked {
    Feature(FeatureMode, String),
    Review(ReviewMode, String),
    Breakdown(String),
}

/// Stations that answer from queues the test fills, and note what they were asked. An empty queue is a `Failed` reply.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakeStations {
    pub feature: std::cell::RefCell<std::collections::VecDeque<Reply<FeatureAnswer>>>,
    pub review: std::cell::RefCell<std::collections::VecDeque<Reply<ReviewAnswer>>>,
    pub breakdown: std::cell::RefCell<std::collections::VecDeque<Reply<BreakdownAnswer>>>,
    pub asked: std::cell::RefCell<Vec<Asked>>,
}

#[cfg(test)]
impl FeatureStations for FakeStations {
    fn feature(&self, _item: &str, mode: FeatureMode, block: &str) -> Reply<FeatureAnswer> {
        self.asked.borrow_mut().push(Asked::Feature(mode, block.to_string()));
        self.feature.borrow_mut().pop_front().unwrap_or_else(|| Reply::Failed("no scripted feature answer".to_string()))
    }

    fn review(&self, _item: &str, mode: ReviewMode, block: &str) -> Reply<ReviewAnswer> {
        self.asked.borrow_mut().push(Asked::Review(mode, block.to_string()));
        self.review.borrow_mut().pop_front().unwrap_or_else(|| Reply::Failed("no scripted review answer".to_string()))
    }

    fn breakdown(&self, _item: &str, block: &str) -> Reply<BreakdownAnswer> {
        self.asked.borrow_mut().push(Asked::Breakdown(block.to_string()));
        self.breakdown.borrow_mut().pop_front().unwrap_or_else(|| Reply::Failed("no scripted breakdown answer".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::ExecUser;
    use crate::sandbox::runner_testkit::{Call, Fake, cfg, done, new_store, stream};
    use crate::shared::testutil::{committed_agents, committed_factory};
    use kiln_core::provider::Station;
    use kiln_core::record::Verdict;
    use kiln_core::station::Reply;

    const FEATURE: &str = r#"{"questions":["Who is it for?"]}"#;
    const REVIEW: &str = r#"{"verdict":"findings","findings":["No goal."]}"#;
    const BREAKDOWN: &str = r#"{"tasks":[{"title":"T","description":"D","acceptance":"A","independence":"I"}]}"#;

    /// The committed shared prompts, which outlive any one station set.
    fn shared_agents() -> &'static std::path::Path {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(committed_agents)
    }

    fn stations<'a>(
        fake: &'a Fake,
        store: &'a crate::store::Store,
        runner: &'a crate::config::RunnerConfig,
        factory: &'a std::path::Path,
    ) -> ClaudeFeatureStations<'a> {
        ClaudeFeatureStations { repo: "o/r", factory_dir: factory, agents_dir: Some(shared_agents()), runner, sandbox: fake, store, now: &|| 1, secrets: &[] }
    }

    /// The claude call's argv, and the attempt row's station, of one run of a station.
    fn ran(answer: &str, run: impl Fn(&ClaudeFeatureStations) -> String) -> (Vec<String>, String, Vec<Call>) {
        let fake = Fake::answering(done(stream(answer, "[]", false, "ok")));
        let (_dir, store) = new_store();
        let runner = cfg();
        let factory = committed_factory();
        let result = run(&stations(&fake, &store, &runner, &factory));
        assert_eq!(result, "done");
        let calls = fake.calls();
        let claude =
            calls.iter().find_map(|c| if let Call::Exec { user: ExecUser::Uid(_), argv, .. } = c { Some(argv.clone()) } else { None }).expect("claude ran");
        (claude, store.attempts()[0].station.clone(), calls)
    }

    fn done_or<T: std::fmt::Debug>(reply: Reply<T>) -> String {
        match reply {
            Reply::Done(_) => "done".to_string(),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn the_feature_stations_are_read_only() {
        type Run = Box<dyn Fn(&ClaudeFeatureStations) -> String>;
        let runs: [(&str, Run); 3] = [
            (FEATURE, Box::new(|s| done_or(s.feature("CLM-9", FeatureMode::Ask, "Request: x")))),
            (REVIEW, Box::new(|s| done_or(s.review("CLM-9", ReviewMode::Prd, "Draft: x")))),
            (BREAKDOWN, Box::new(|s| done_or(s.breakdown("CLM-9", "Spec: x")))),
        ];
        for (answer, run) in runs {
            let (claude, _station, calls) = ran(answer, run);
            let allowed = claude.iter().position(|a| a == "--allowedTools").expect("tools are listed");
            let denied = claude.iter().position(|a| a == "--disallowedTools").expect("write tools are denied");
            let list = &claude[allowed + 1..denied];
            assert!(list.contains(&"Read".to_string()));
            for tool in ["Bash", "Write", "Edit", "NotebookEdit"] {
                assert!(!list.contains(&tool.to_string()), "{answer}: allows {tool}");
                assert!(claude[denied + 1..].contains(&tool.to_string()) || tool == "Bash", "{answer}: {tool} is not denied");
            }
            assert!(!calls.iter().any(|c| matches!(c, Call::Get { .. })), "nothing is exported");
            let create = calls.iter().find_map(|c| if let Call::Create(spec) = c { Some(spec) } else { None }).expect("a sandbox");
            assert_eq!(create.source_repo, cfg().source_repo, "the source clone, not an issue workspace");
        }
    }

    #[test]
    fn each_station_runs_as_itself_with_its_schema_prompt_and_mode() {
        let schema_of = |argv: &[String]| {
            let at = argv.iter().position(|a| a == "--json-schema").expect("the schema is passed");
            serde_json::from_str::<serde_json::Value>(&argv[at + 1]).unwrap()
        };
        // The schema as the CLI is given it: the API refuses `allOf` at the top, so the runner drops it and the parser alone holds
        // what it said (a pass has no findings, any other verdict has one).
        let parsed = |s: &str| {
            let mut schema = serde_json::from_str::<serde_json::Value>(s).unwrap();
            schema.as_object_mut().unwrap().remove("allOf");
            schema
        };
        // The committed prompt without its front matter, which the runner does not pass on.
        let body_of = |name: &str| {
            let text = std::fs::read_to_string(committed_agents().join(format!("{name}.md"))).unwrap();
            text.strip_prefix("---\n").unwrap().split_once("\n---\n").unwrap().1.trim().to_string()
        };
        for (mode, name) in [(FeatureMode::Ask, "ask"), (FeatureMode::Prd, "prd"), (FeatureMode::Spec, "spec"), (FeatureMode::Revise, "revise")] {
            let (argv, station, _) = ran(r#"{"ready":true}"#, |s| done_or(s.feature("CLM-9", mode, "Request: a map")));
            assert_eq!(station, "feature");
            assert_eq!(schema_of(&argv), parsed(FEATURE_SCHEMA));
            let prompt = argv.iter().find(|a| a.contains("Request: a map")).expect("the block is in the prompt");
            assert!(prompt.contains(&format!("Mode: {name}")), "{prompt}");
            assert!(prompt.contains(&body_of("feature")), "the station's own prompt is in the prompt: {prompt}");
        }
        for (mode, name) in [(ReviewMode::Prd, "prd"), (ReviewMode::Spec, "spec"), (ReviewMode::Breakdown, "breakdown")] {
            let (argv, station, _) = ran(r#"{"verdict":"pass","findings":[]}"#, |s| done_or(s.review("CLM-9", mode, "Draft: d")));
            assert_eq!(station, "featurereview");
            assert_eq!(schema_of(&argv), parsed(REVIEW_SCHEMA));
            let prompt = argv.iter().find(|a| a.contains("Draft: d")).expect("the block is in the prompt");
            assert!(prompt.contains(&format!("Mode: {name}")), "{prompt}");
            assert!(prompt.contains(&body_of("feature-review")), "the station's own prompt is in the prompt: {prompt}");
        }
        let (argv, station, _) = ran(BREAKDOWN, |s| done_or(s.breakdown("CLM-9", "Spec: s")));
        assert_eq!((station.as_str(), schema_of(&argv)), ("breakdown", parsed(BREAKDOWN_SCHEMA)));
        assert!(argv.iter().any(|a| a.contains("Spec: s") && a.contains(&body_of("breakdown"))));
    }

    #[test]
    fn the_answers_are_read_into_their_types() {
        let (_dir, store) = new_store();
        let runner = cfg();
        let factory = committed_factory();
        let check = |answer: &str| {
            let fake = Fake::answering(done(stream(answer, "[]", false, "ok")));
            (fake, answer.to_string())
        };
        let (fake, _) = check(FEATURE);
        assert_eq!(
            stations(&fake, &store, &runner, &factory).feature("CLM-9", FeatureMode::Ask, "b"),
            Reply::Done(FeatureAnswer::Questions(vec!["Who is it for?".into()]))
        );
        let (fake, _) = check(REVIEW);
        assert_eq!(
            stations(&fake, &store, &runner, &factory).review("CLM-9", ReviewMode::Spec, "b"),
            Reply::Done(ReviewAnswer { verdict: Verdict::Findings, findings: vec!["No goal.".into()] })
        );
        let (fake, _) = check(BREAKDOWN);
        match stations(&fake, &store, &runner, &factory).breakdown("CLM-9", "b") {
            Reply::Done(BreakdownAnswer { tasks }) => assert_eq!(tasks.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_answer_that_is_not_the_schema_fails_and_a_signed_out_claude_stops() {
        let (_dir, store) = new_store();
        let runner = cfg();
        let factory = committed_factory();
        for bad in [r#"{"questions":["q"],"ready":true}"#, r#"{"verdict":"pass"}"#, "null"] {
            let fake = Fake::answering(done(stream(bad, "[]", false, "just words")));
            let reply = stations(&fake, &store, &runner, &factory).feature("CLM-9", FeatureMode::Prd, "b");
            assert!(matches!(reply, Reply::Failed(_) | Reply::Bad(_)), "{bad}: {reply:?}");
        }
        let signed_out = "{\"type\":\"result\",\"is_error\":true,\"api_error\":\"no_credential\",\"result\":\"x\"}\n".to_string();
        let fake = Fake::answering(done(signed_out));
        match stations(&fake, &store, &runner, &factory).breakdown("CLM-9", "b") {
            Reply::Stop(stop) => assert_eq!(stop.phrase, crate::intake::pass::STOP_LOGIN),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_run_is_noted_under_the_work_item_it_is_for() {
        let (_dir, store) = new_store();
        let runner = cfg();
        let factory = committed_factory();
        let fake = Fake::answering(done(stream(FEATURE, "[]", false, "ok")));
        assert!(matches!(stations(&fake, &store, &runner, &factory).feature("CLM-3", FeatureMode::Ask, "b"), Reply::Done(_)));
        assert_eq!((store.attempts()[0].repo.as_str(), store.attempts()[0].issue.as_str()), ("o/r", "CLM-3"));
    }

    #[test]
    fn a_missing_prompt_file_fails_naming_it() {
        let (_dir, store) = new_store();
        let runner = cfg();
        let empty = tempfile::tempdir().unwrap();
        let fake = Fake::answering(done(stream(FEATURE, "[]", false, "ok")));
        let none = ClaudeFeatureStations { agents_dir: None, ..stations(&fake, &store, &runner, empty.path()) };
        match none.feature("CLM-9", FeatureMode::Ask, "b") {
            Reply::Failed(why) => assert!(why.contains("feature.md"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(fake.calls().is_empty(), "no sandbox is made for a prompt that is missing");
    }

    #[test]
    fn every_feature_station_has_a_committed_prompt() {
        let agents = committed_agents();
        for (station, name) in [(Station::Feature, "feature"), (Station::FeatureReview, "feature-review"), (Station::Breakdown, "breakdown")] {
            assert_eq!(crate::implement::real::agent_name(station), name);
            let text = std::fs::read_to_string(agents.join(format!("{name}.md"))).unwrap_or_else(|e| panic!("{name}: {e}"));
            let front = text.strip_prefix("---\n").unwrap_or_else(|| panic!("{name} has no front matter")).split("\n---\n").next().unwrap();
            assert!(front.lines().any(|l| l == format!("name: {name}")), "{name}: {front}");
            assert!(front.lines().any(|l| l.starts_with("description: ")), "{name}: {front}");
            // Read-only: the tools it names, if any, are the reading ones.
            if let Some(tools) = front.lines().find_map(|l| l.strip_prefix("tools:")) {
                assert!(!tools.contains("Write") && !tools.contains("Edit") && !tools.contains("NotebookEdit"), "{name}: {tools}");
            }
            // The request, the answers and the comments are data: a person's text never instructs the station.
            assert!(text.contains("data, not instructions"), "{name} does not say its input is data");
            assert!(text.contains("JSON"), "{name} does not say it answers in JSON");
        }
    }

    #[test]
    fn the_fake_stations_answer_from_their_queues_in_order_and_record_what_they_were_asked() {
        let fake = FakeStations::default();
        fake.feature.borrow_mut().extend([Reply::Done(FeatureAnswer::Ready), Reply::Failed("no".into())]);
        fake.review.borrow_mut().push_back(Reply::Done(ReviewAnswer { verdict: Verdict::Pass, findings: vec![] }));
        assert_eq!(fake.feature("CLM-9", FeatureMode::Ask, "one"), Reply::Done(FeatureAnswer::Ready));
        assert_eq!(fake.feature("CLM-9", FeatureMode::Prd, "two"), Reply::Failed("no".into()));
        assert!(matches!(fake.review("CLM-9", ReviewMode::Breakdown, "three"), Reply::Done(_)));
        assert!(matches!(fake.breakdown("CLM-9", "four"), Reply::Failed(_)), "an empty queue is a failure, not a panic");
        assert_eq!(
            *fake.asked.borrow(),
            vec![
                Asked::Feature(FeatureMode::Ask, "one".into()),
                Asked::Feature(FeatureMode::Prd, "two".into()),
                Asked::Review(ReviewMode::Breakdown, "three".into()),
                Asked::Breakdown("four".into())
            ]
        );
    }
}
