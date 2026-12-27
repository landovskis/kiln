//! One ideate pass for one product: read the team's issues, ask the station for proposals when there is room, and
//! write the ones Kiln accepts into the `Proposed` state. Everything the pass touches is passed in, so the tests use fakes.

use crate::ideate::proposals::{Proposal, description, select};

use crate::ideate::{IdeateInput, IdeateRunner, run_ideate};
use crate::linear::write::ProposalWriter;
use crate::shared::source::{TeamIssue, TeamLister};
use kiln_core::station::Reply;
use kiln_core::task::Stop;

/// The most characters of the issue list given to the station; the oldest closed issues are cut first.
const MAX_ISSUES_BLOCK: usize = 40_000;
/// The most issue titles listed under one project.
const MAX_PROJECT_TITLES: usize = 50;

/// The station, behind a trait so the pass is tested with a fake.
pub(crate) trait IdeateStation {
    fn propose(&self, input: &IdeateInput) -> Reply<Vec<Proposal>>;
}

impl IdeateStation for IdeateRunner<'_> {
    fn propose(&self, input: &IdeateInput) -> Reply<Vec<Proposal>> {
        run_ideate(self, input)
    }
}

pub(crate) struct IdeateEnv<'a> {
    /// The product's Linear team, by name.
    pub team: &'a str,
    /// The product's repositories (owner/name), and the first of them.
    pub repos: &'a [String],
    pub primary: &'a str,
    /// The state proposals are created in (`linear.proposed`), and the done state (for cutting the issue list).
    pub proposed_state: &'a str,
    pub done_state: &'a str,
    /// `[ideate] max_open`.
    pub max_open: u32,
    /// The team's projects: id, name, whether the product pauses it.
    pub projects: &'a [(String, String, bool)],
    pub lister: &'a dyn TeamLister,
    pub creator: &'a dyn ProposalWriter,
    pub station: &'a dyn IdeateStation,
    /// The text of `.claude/agents/ideate.md`.
    pub agent_file: &'a str,
    /// Whether Kiln was asked to stop.
    pub interrupted: &'a dyn Fn() -> bool,
}

pub(crate) struct IdeateOpts {
    /// `--max`: lowers the room, never raises it.
    pub max: Option<u32>,
    pub dry_run: bool,
}

#[derive(Debug, Default)]
pub(crate) struct IdeateReport {
    /// Issues in the proposed state at the start, and the room this pass had.
    pub open: usize,
    pub room: usize,
    /// Identifiers of the issues created.
    pub proposed: Vec<String>,
    /// Title and reason of each proposal Kiln did not write.
    pub dropped: Vec<(String, String)>,
    pub notes: Vec<String>,
    /// What went wrong, one line each; a pass with any exits 1.
    pub errors: Vec<String>,
    pub stop: Option<Stop>,
    /// Dry run only: whether a real pass would run the station.
    pub would_run: bool,
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn number(identifier: &str) -> u64 {
    identifier.rsplit('-').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

fn is_closed(state: &str, done_state: &str) -> bool {
    state == done_state || ["canceled", "cancelled", "duplicate"].contains(&state.to_lowercase().as_str())
}

/// The issue list as the station reads it: every open issue, then as many closed ones as fit, newest first.
fn issues_block(issues: &[TeamIssue], done_state: &str) -> String {
    let line = |i: &TeamIssue| format!("{} [{}] {}\n", i.identifier, i.state, one_line(&i.title));
    let mut out = String::new();
    for issue in issues.iter().filter(|i| !is_closed(&i.state, done_state)) {
        let l = line(issue);
        if out.len() + l.len() > MAX_ISSUES_BLOCK {
            out.push_str("(the list is cut here)\n");
            return out;
        }
        out.push_str(&l);
    }
    let mut closed: Vec<&TeamIssue> = issues.iter().filter(|i| is_closed(&i.state, done_state)).collect();
    closed.sort_by_key(|i| std::cmp::Reverse(number(&i.identifier)));
    for issue in closed {
        let l = line(issue);
        if out.len() + l.len() > MAX_ISSUES_BLOCK {
            out.push_str("(older closed issues are left out)\n");
            break;
        }
        out.push_str(&l);
    }
    out
}

/// Each active project with the titles of the issues it holds, newest first.
fn projects_block(projects: &[(String, String, bool)], issues: &[TeamIssue]) -> String {
    let mut out = String::new();
    for (_, name, _) in projects.iter().filter(|(_, _, paused)| !paused) {
        let mut held: Vec<&TeamIssue> = issues.iter().filter(|i| i.project.as_deref() == Some(name)).collect();
        held.sort_by_key(|i| std::cmp::Reverse(number(&i.identifier)));
        let titles: Vec<String> = held.iter().take(MAX_PROJECT_TITLES).map(|i| one_line(&i.title)).collect();
        out.push_str(&format!("{name}: {}\n", if titles.is_empty() { "(no issues yet)".to_string() } else { titles.join("; ") }));
    }
    if out.is_empty() {
        out.push_str("(the team has no active project)\n");
    }
    out
}

/// One pass. Nothing is created unless the station answered and the issue list was read whole.
pub(crate) fn ideate_once(env: &IdeateEnv, opts: &IdeateOpts) -> IdeateReport {
    let mut report = IdeateReport::default();
    let issues = match env.lister.list_team_work_items(env.team) {
        Ok(issues) => issues,
        Err(e) => {
            report.errors.push(format!("the issues of {} could not be read: {e}", env.team));
            return report;
        }
    };
    report.open = issues.iter().filter(|i| i.state == env.proposed_state).count();
    let mut room = (env.max_open as usize).saturating_sub(report.open);
    if let Some(max) = opts.max {
        room = room.min(max as usize);
    }
    report.room = room;
    if room == 0 {
        return report;
    }
    if opts.dry_run {
        report.would_run = true;
        return report;
    }
    let issues_text = issues_block(&issues, env.done_state);
    let projects_text = projects_block(env.projects, &issues);
    let input = IdeateInput { agent_file: env.agent_file, issues_block: &issues_text, projects_block: &projects_text, room };
    let proposals = match env.station.propose(&input) {
        Reply::Done(proposals) => proposals,
        Reply::Failed(reason) | Reply::Bad(reason) | Reply::Wasted(reason) => {
            report.errors.push(format!("the ideate station failed: {reason}"));
            return report;
        }
        Reply::Stop(stop) => {
            report.stop = Some(stop);
            return report;
        }
    };
    let existing: Vec<String> = issues.iter().map(|i| i.title.clone()).collect();
    let active: Vec<String> = env.projects.iter().filter(|(_, _, paused)| !paused).map(|(_, name, _)| name.clone()).collect();
    let selection = select(proposals, &existing, &active, env.repos, env.primary, room);
    report.dropped = selection.dropped;
    report.notes = selection.notes;
    for checked in selection.create {
        if (env.interrupted)() {
            break;
        }
        let project_id =
            checked.project.as_deref().and_then(|name| env.projects.iter().find(|(_, n, paused)| !paused && n == name)).map(|(id, _, _)| id.as_str());
        match env.creator.create_proposal(env.team, &checked.proposal.title, &description(&checked), env.proposed_state, project_id) {
            Ok(identifier) => report.proposed.push(identifier),
            Err(e) => report.errors.push(format!("{}: {e}", checked.proposal.title)),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::source::SourceError;
    use std::cell::RefCell;

    /// (title, description, state, project id) of an issue created.
    type Made = (String, String, String, Option<String>);

    fn issue(id: &str, title: &str, state: &str, project: Option<&str>) -> TeamIssue {
        TeamIssue { identifier: id.into(), title: title.into(), state: state.into(), project: project.map(str::to_string) }
    }

    struct Lister(Result<Vec<TeamIssue>, SourceError>);
    impl TeamLister for Lister {
        fn list_team_work_items(&self, _: &str) -> Result<Vec<TeamIssue>, SourceError> {
            self.0.clone()
        }
    }

    #[derive(Default)]
    struct Creator {
        made: RefCell<Vec<Made>>,
        fail_on: Vec<String>,
    }
    impl ProposalWriter for Creator {
        fn create_proposal(&self, _: &str, title: &str, description: &str, state: &str, project_id: Option<&str>) -> Result<String, SourceError> {
            if self.fail_on.iter().any(|t| t == title) {
                return Err(SourceError::Malformed("refused".into()));
            }
            let mut made = self.made.borrow_mut();
            made.push((title.into(), description.into(), state.into(), project_id.map(str::to_string)));
            Ok(format!("CLM-{}", 100 + made.len()))
        }
    }

    struct Station {
        answer: Reply<Vec<Proposal>>,
        /// (room, issues block, projects block) of each call.
        calls: RefCell<Vec<(usize, String, String)>>,
    }
    impl Station {
        fn answering(answer: Reply<Vec<Proposal>>) -> Station {
            Station { answer, calls: RefCell::default() }
        }
    }
    impl IdeateStation for Station {
        fn propose(&self, input: &IdeateInput) -> Reply<Vec<Proposal>> {
            self.calls.borrow_mut().push((input.room, input.issues_block.to_string(), input.projects_block.to_string()));
            self.answer.clone()
        }
    }

    fn p(title: &str) -> Proposal {
        Proposal { title: title.into(), why: "src/map.rs".into(), done_when: vec!["it passes".into()], repo: None, project: None }
    }

    fn in_project(title: &str, project: &str) -> Proposal {
        Proposal { project: Some(project.into()), ..p(title) }
    }

    struct World {
        issues: Result<Vec<TeamIssue>, SourceError>,
        answer: Reply<Vec<Proposal>>,
        max_open: u32,
        fail_on: Vec<String>,
    }

    fn world(issues: Vec<TeamIssue>, answer: Reply<Vec<Proposal>>) -> World {
        World { issues: Ok(issues), answer, max_open: 5, fail_on: vec![] }
    }

    fn go(w: World, opts: IdeateOpts) -> (IdeateReport, Station, Creator) {
        let (lister, station, creator) = (Lister(w.issues), Station::answering(w.answer), Creator { fail_on: w.fail_on, ..Creator::default() });
        let projects = [("p-maps".to_string(), "Maps".to_string(), false), ("p-docs".to_string(), "Docs".to_string(), true)];
        let repos = ["o/primary".to_string()];
        let env = IdeateEnv {
            team: "Cityloom",
            repos: &repos,
            primary: "o/primary",
            proposed_state: "Proposed",
            done_state: "Done",
            max_open: w.max_open,
            projects: &projects,
            lister: &lister,
            creator: &creator,
            station: &station,
            agent_file: "agent",
            interrupted: &|| false,
        };
        let report = ideate_once(&env, &opts);
        (report, station, creator)
    }

    fn opts() -> IdeateOpts {
        IdeateOpts { max: None, dry_run: false }
    }

    fn proposed(n: usize) -> Vec<TeamIssue> {
        (0..n).map(|i| issue(&format!("CLM-{i}"), &format!("Open idea {i}"), "Proposed", None)).collect()
    }

    #[test]
    fn at_or_over_max_open_the_pass_is_idle_and_runs_no_station() {
        for open in [5, 7] {
            let (report, station, creator) = go(world(proposed(open), Reply::Done(vec![p("New")])), opts());
            assert!(station.calls.borrow().is_empty(), "{open}");
            assert!(creator.made.borrow().is_empty());
            assert_eq!((report.open, report.room, report.would_run), (open, 0, false));
            assert!(report.errors.is_empty());
        }
    }

    #[test]
    fn room_is_max_open_minus_open_and_max_lowers_it_never_raises_it() {
        let answer = Reply::Done(vec![p("One"), p("Two"), p("Three"), p("Four")]);
        let (report, station, creator) = go(world(proposed(2), answer.clone()), opts());
        assert_eq!(station.calls.borrow()[0].0, 3);
        assert_eq!(report.room, 3);
        let titles: Vec<_> = creator.made.borrow().iter().map(|m| m.0.clone()).collect();
        assert_eq!(titles, ["One", "Two", "Three"], "only the first `room` are written");
        let (report, station, creator) = go(world(proposed(2), answer.clone()), IdeateOpts { max: Some(1), dry_run: false });
        assert_eq!((report.room, station.calls.borrow()[0].0, creator.made.borrow().len()), (1, 1, 1));
        let (report, ..) = go(world(proposed(2), answer), IdeateOpts { max: Some(10), dry_run: false });
        assert_eq!(report.room, 3, "--max never raises it");
    }

    #[test]
    fn a_proposal_equal_to_a_canceled_title_is_dropped() {
        let issues = vec![issue("CLM-1", "Add a map test", "Canceled", None)];
        let (report, _, creator) = go(world(issues, Reply::Done(vec![p("add a MAP test!"), p("Another")])), opts());
        assert_eq!(creator.made.borrow().len(), 1);
        assert_eq!(report.dropped.len(), 1);
        assert_eq!(report.proposed, ["CLM-101"]);
    }

    #[test]
    fn proposals_are_created_in_the_proposed_state_with_the_project_id() {
        let (_, _, creator) = go(world(vec![], Reply::Done(vec![in_project("Mapped", "maps"), p("Loose")])), opts());
        let made = creator.made.borrow();
        assert_eq!(made[0].2, "Proposed");
        assert_eq!(made[0].3.as_deref(), Some("p-maps"));
        assert_eq!(made[1].3, None);
        assert!(made[0].1.contains("Done when:") && made[0].1.contains("Repo: o/primary"), "{}", made[0].1);
    }

    #[test]
    fn a_paused_project_is_created_without_a_project_and_noted() {
        let issues = vec![issue("CLM-1", "Old docs task", "Todo", Some("Docs")), issue("CLM-2", "Map task", "Todo", Some("Maps"))];
        let (report, station, creator) = go(world(issues, Reply::Done(vec![in_project("Docs idea", "Docs")])), opts());
        assert_eq!(creator.made.borrow()[0].3, None);
        assert_eq!(report.notes.len(), 1);
        let projects_block = station.calls.borrow()[0].2.clone();
        assert!(projects_block.contains("Maps") && projects_block.contains("Map task"), "{projects_block}");
        assert!(!projects_block.contains("Docs"), "a paused project is not offered: {projects_block}");
    }

    #[test]
    fn a_failed_create_is_recorded_and_the_rest_are_created() {
        let mut w = world(vec![], Reply::Done(vec![p("One"), p("Two"), p("Three")]));
        w.fail_on = vec!["Two".to_string()];
        let (report, _, creator) = go(w, opts());
        let titles: Vec<_> = creator.made.borrow().iter().map(|m| m.0.clone()).collect();
        assert_eq!(titles, ["One", "Three"]);
        assert_eq!(report.proposed.len(), 2);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("Two"), "{:?}", report.errors);
    }

    #[test]
    fn a_failed_station_writes_nothing() {
        let (report, _, creator) = go(world(vec![], Reply::Failed("no answer".into())), opts());
        assert!(creator.made.borrow().is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(report.stop.is_none());
    }

    #[test]
    fn a_bad_or_wasted_reply_ends_like_a_failed_one() {
        let (failed, ..) = go(world(vec![], Reply::Failed("x".into())), opts());
        for reply in [Reply::Bad("x".into()), Reply::Wasted("x".into())] {
            let (report, _, creator) = go(world(vec![], reply), opts());
            assert!(creator.made.borrow().is_empty());
            assert_eq!(report.errors, failed.errors);
            assert!(report.stop.is_none());
        }
    }

    #[test]
    fn a_stop_writes_nothing_and_sets_the_stop() {
        let stop = Stop { phrase: "Claude login failed", detail: "d".into() };
        let (report, _, creator) = go(world(vec![], Reply::Stop(stop.clone())), opts());
        assert!(creator.made.borrow().is_empty());
        assert_eq!(report.stop, Some(stop));
    }

    #[test]
    fn issues_that_cannot_be_read_stop_the_pass_before_any_station() {
        let mut w = world(vec![], Reply::Done(vec![p("One")]));
        w.issues = Err(SourceError::Transport("down".into()));
        let (report, station, creator) = go(w, opts());
        assert!(station.calls.borrow().is_empty() && creator.made.borrow().is_empty());
        assert_eq!(report.errors.len(), 1);
    }

    #[test]
    fn dry_run_reads_and_reports_but_runs_no_station_and_creates_nothing() {
        let (report, station, creator) = go(world(proposed(2), Reply::Done(vec![p("One")])), IdeateOpts { max: None, dry_run: true });
        assert!(station.calls.borrow().is_empty() && creator.made.borrow().is_empty());
        assert_eq!((report.open, report.room, report.would_run), (2, 3, true));
        let (report, ..) = go(world(proposed(5), Reply::Done(vec![])), IdeateOpts { max: None, dry_run: true });
        assert!(!report.would_run);
    }

    #[test]
    fn the_block_keeps_every_open_issue_and_cuts_the_oldest_closed_ones_first_but_the_duplicate_check_sees_all() {
        let mut issues: Vec<TeamIssue> =
            (1..=3000).map(|i| issue(&format!("CLM-{i}"), &format!("Finished work item number {i} {}", "x".repeat(40)), "Done", None)).collect();
        issues.push(issue("CLM-9000", "An open task", "Todo", None));
        issues.push(issue("CLM-9001", "Old cancelled idea", "Canceled", None));
        issues[0].title = "The very oldest done thing".into();
        let (report, station, creator) = go(world(issues, Reply::Done(vec![p("the very oldest done thing"), p("Fresh")])), opts());
        let block = station.calls.borrow()[0].1.clone();
        assert!(block.contains("An open task"), "open issues are always shown");
        assert!(block.contains("Finished work item number 3000"), "the newest closed ones stay");
        assert!(!block.contains("The very oldest done thing"), "the oldest closed ones go first");
        assert!(block.len() <= MAX_ISSUES_BLOCK + 200, "{}", block.len());
        assert_eq!(creator.made.borrow().len(), 1, "a title cut from the block is still a duplicate");
        assert_eq!(report.dropped.len(), 1);
    }
}
