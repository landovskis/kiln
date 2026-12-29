//! The plan of one merge pass: records for merged batches, hand-backs for red
//! ones, whether the deploy is clear, and what to dispatch. Pure: every read
//! comes in as a parameter. Ports `factory-merge` sections 1 (items 1 to 4),
//! 2, 4 (the table) and 5 (the records).

use kiln_core::record::{Record, RecordKind};
use kiln_core::trust::Trust;

const HANDED_BACK_MERGE: &str = "**Factory \u{b7} handed back** (merge)";

/// The `<N>` of a `.../pull/<N>` URL.
fn pr_number_of(url: &str) -> Option<u64> {
    url.rsplit_once("/pull/")?.1.parse().ok()
}

fn is_head(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `- #<N> <40-hex> CLM-<n> <level>` or `- #<N> <40-hex> <level>`.
fn parse_batch_line(line: &str) -> Result<BatchLine, String> {
    let bad = || format!("not a batch line: `{line}`");
    let words: Vec<&str> = line.strip_prefix("- ").ok_or_else(bad)?.split_whitespace().collect();
    let (pr, head, issue, level) = match words[..] {
        [pr, head, level] => (pr, head, None, level),
        [pr, head, issue, level] => (pr, head, Some(issue), level),
        _ => return Err(bad()),
    };
    let pr = pr.strip_prefix('#').and_then(|n| n.parse::<u64>().ok()).ok_or_else(bad)?;
    if !is_head(head) || level.is_empty() || !level.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(bad());
    }
    if let Some(i) = issue {
        let digits = i.strip_prefix("CLM-").ok_or_else(bad)?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
    }
    Ok(BatchLine { pr, head: head.to_string(), issue: issue.map(String::from), level: level.to_string() })
}

/// A PR the gates approved: one `PR:` line of the dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedPr {
    pub number: u64,
    pub head: String,
    /// `CLM-<n>`.
    pub issue: Option<String>,
    pub login: String,
}

#[cfg(test)]
impl ApprovedPr {
    /// `PR: #<N> head <head> issue CLM-<n> approval person <login>`; a PR with
    /// no issue has no `issue` words.
    pub fn line(&self) -> String {
        match &self.issue {
            Some(issue) => format!("PR: #{} head {} issue {} approval person {}", self.number, self.head, issue, self.login),
            None => format!("PR: #{} head {} approval person {}", self.number, self.head, self.login),
        }
    }
}

/// An integration PR that was merged, as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedBatch {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub merge_commit: String,
    /// Its author's `user.type` is `Bot`; any other counts for nothing.
    pub bot: bool,
    pub lines: Vec<BatchLine>,
}

/// One `- #<N> <head> [CLM-<n>] <level>` line of an integration PR's body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchLine {
    pub pr: u64,
    pub head: String,
    pub issue: Option<String>,
    pub level: String,
}

/// An integration PR closed unmerged, with its branch kept. `lines` are its
/// parsed body (the caller reports a body that does not parse, and dispatches
/// nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedBatch {
    pub number: u64,
    pub url: String,
    pub bot: bool,
    pub lines: Vec<BatchLine>,
}

/// The body of an integration PR: its list of PRs.
pub fn parse_batch_body(body: &str) -> Result<Vec<BatchLine>, String> {
    let mut out = Vec::new();
    for raw in body.replace('\r', "").lines() {
        if raw.starts_with("- ") {
            out.push(parse_batch_line(raw)?);
        }
    }
    if out.is_empty() {
        return Err("the body has no `- #<N> <head> ...` line".to_string());
    }
    Ok(out)
}

/// `Release <version>: ...` gives the version; `Release: ...` gives `None`.
pub fn version_of_title(title: &str) -> Option<String> {
    let rest = title.strip_prefix("Release")?;
    let version = rest.split_once(':')?.0.strip_prefix(' ')?;
    if version.is_empty() || version.contains(char::is_whitespace) {
        return None;
    }
    Some(version.to_string())
}

/// One issue as the merge pass read it. `comments` are the bodies of every
/// comment (every page), whoever wrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueView {
    pub identifier: String,
    pub state: String,
    pub labels: Vec<String>,
    pub updated_at: i64,
    pub records: Vec<Record>,
    pub comments: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchSet {
    New,
    Resume(u64),
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenIntegration {
    None,
    One(u64),
    Many,
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    No(String),
    Batch(Vec<ApprovedPr>),
    Resume {
        number: u64,
        approved: Vec<ApprovedPr>,
    },
    /// `Resume: #<B>` alone: the integration PR is closed and its branch deleted.
    NothingApproved(u64),
}

#[cfg(test)]
impl Dispatch {
    pub fn set(&self) -> DispatchSet {
        match self {
            Dispatch::Batch(_) => DispatchSet::New,
            Dispatch::Resume { number, .. } => DispatchSet::Resume(*number),
            Dispatch::No(_) | Dispatch::NothingApproved(_) => DispatchSet::None,
        }
    }
}

/// Section 4's table, after section 1's reads and section 2's clearance.
pub fn decide_dispatch(deploy_clear: bool, open: &OpenIntegration, approved: &[ApprovedPr], reads_complete: bool) -> Dispatch {
    if !reads_complete {
        return Dispatch::No("a read was incomplete: dispatching nothing this pass".to_string());
    }
    let number = match open {
        OpenIntegration::None => None,
        OpenIntegration::One(n) => Some(*n),
        OpenIntegration::Many => {
            return Dispatch::No("two or more integration PRs are open".to_string());
        }
        OpenIntegration::Unreadable(why) => {
            return Dispatch::No(format!("the open integration PRs could not be read: {why}"));
        }
    };
    if !deploy_clear {
        return Dispatch::No("the deploy is not clear".to_string());
    }
    let mut list = approved.to_vec();
    list.sort_by_key(|p| p.number);
    match (number, list.is_empty()) {
        (None, true) => Dispatch::No("no PR is approved".to_string()),
        (None, false) => Dispatch::Batch(list),
        (Some(number), true) => Dispatch::NothingApproved(number),
        (Some(number), false) => Dispatch::Resume { number, approved: list },
    }
}

/// What section 1's missing-records read found for one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissingRecord {
    /// Post the `merged` record (see `merged_record_body`).
    Post { issue: String, pr: u64, pr_url: String, batch_url: String, merge_commit: String, version: Option<String> },
    /// The head is not shown to be in the merge commit: post nothing, report.
    NotProved { issue: String, why: String },
}

/// Merged integration PRs whose listed PRs have no counted `merged` record.
/// `issues` are the ones in the review or working state, or in the done state
/// and updated in the last seven days (the caller filters). `head_in_merge(head,
/// merge commit)` is `Some(true)` for `ancestor 0`, `Some(false)` for 1, `None`
/// when it could not be read.
pub fn missing_records(batches: &[MergedBatch], issues: &[IssueView], head_in_merge: &dyn Fn(&str, &str) -> Option<bool>, trust: &Trust) -> Vec<MissingRecord> {
    let mut out = Vec::new();
    for batch in batches.iter().filter(|b| b.bot) {
        for l in &batch.lines {
            let Some(id) = &l.issue else { continue };
            let Some(issue) = issues.iter().find(|i| &i.identifier == id) else {
                continue;
            };
            let counted = || issue.records.iter().filter(|r| trust.counts(r));
            let Some(pr_url) = counted().find_map(|r| match &r.kind {
                RecordKind::Pr { url } if pr_number_of(url) == Some(l.pr) => Some(url.clone()),
                _ => None,
            }) else {
                continue;
            };
            if counted().any(|r| matches!(&r.kind, RecordKind::Merged { url, .. } if pr_number_of(url) == Some(l.pr))) {
                continue;
            }
            match head_in_merge(&l.head, &batch.merge_commit) {
                Some(true) => out.push(MissingRecord::Post {
                    issue: id.clone(),
                    pr: l.pr,
                    pr_url,
                    batch_url: batch.url.clone(),
                    merge_commit: batch.merge_commit.clone(),
                    version: version_of_title(&batch.title),
                }),
                Some(false) => out.push(MissingRecord::NotProved {
                    issue: id.clone(),
                    why: format!("#{} head {} is not in merge commit {} of {}", l.pr, l.head, batch.merge_commit, batch.url),
                }),
                None => out.push(MissingRecord::NotProved {
                    issue: id.clone(),
                    why: format!("whether #{} head {} is in merge commit {} could not be read", l.pr, l.head, batch.merge_commit),
                }),
            }
        }
    }
    out
}

/// An issue to hand back for a red batch whose report was lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandBack {
    Post {
        issue: String,
        pr: u64,
        integration_pr_url: String,
        body: String,
    },
    /// A read failed: dispatch nothing, report it.
    Unreadable(String),
}

/// Section 1, item 2. `pr_state(N)` is `(state, headRefOid)`; `issues(CLM-n)`
/// the issue with all its comments.
pub fn red_hand_backs(
    closed_unmerged: &[ClosedBatch],
    pr_state: &dyn Fn(u64) -> Option<(String, String)>,
    issues: &dyn Fn(&str) -> Option<IssueView>,
) -> Vec<HandBack> {
    let mut out = Vec::new();
    for batch in closed_unmerged.iter().filter(|b| b.bot) {
        for l in &batch.lines {
            let Some(id) = &l.issue else { continue };
            let Some((state, head)) = pr_state(l.pr) else {
                out.push(HandBack::Unreadable(format!("the state of #{} (listed by {}) could not be read", l.pr, batch.url)));
                continue;
            };
            if state != "OPEN" || head != l.head {
                continue;
            }
            let Some(issue) = issues(id) else {
                out.push(HandBack::Unreadable(format!("{id} (listed by {}) could not be read", batch.url)));
                continue;
            };
            let marker = format!("Integration PR: {}", batch.url);
            let done = issue.comments.iter().any(|c| c.starts_with(HANDED_BACK_MERGE) && c.replace('\r', "").lines().any(|x| x.trim_end() == marker));
            if done {
                continue;
            }
            let reason = format!(
                "The integration PR {} was found closed, unmerged, with its branch kept: a red batch whose report was lost, or a person closed it and kept the branch, or the batch was thrown away and its branch could not be deleted. #{} is still open at `{}`.",
                batch.url, l.pr, l.head
            );
            out.push(HandBack::Post {
                issue: id.clone(),
                pr: l.pr,
                integration_pr_url: batch.url.clone(),
                body: handed_back_merge_body(&reason, Some(&batch.url)),
            });
        }
    }
    out
}

/// One merged factory PR's issue, for the deploy clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedIssue {
    pub issue: String,
    pub deployed: bool,
    pub deploy_failed: bool,
    /// A deploy failure a person cleared: the issue has a trusted deploy hand-back record and no longer the label. It is
    /// not a merge waiting for its deploy; its own deploy is judged again by the deploy loop, and the batch behind it may
    /// merge, which is what carries a fix to `main`.
    pub acknowledged: bool,
}

/// The trusted records of the work item's newest merge: those posted at or after its newest trusted `merged` record (all the
/// trusted ones when it has none). A `deployed` record, a deploy hand-back or a deploy fix from before it belongs to an earlier
/// merge of the same work item (rework) and says nothing of this one. A record posted in the same millisecond as the `merged`
/// record counts as this merge's.
pub fn of_newest_merge<'a>(records: &'a [Record], trust: &Trust) -> Vec<&'a Record> {
    let newest = records.iter().filter(|r| trust.counts(r) && matches!(r.kind, RecordKind::Merged { .. })).map(|r| r.created_at).max();
    records.iter().filter(|r| trust.counts(r) && newest.is_none_or(|merged| r.created_at >= merged)).collect()
}

/// The issue as the deploy clause sees it, or `None` when it has no trusted `merged` record and no batch was just posted
/// for it. A record posted now is for a batch whose deploy has not been recorded.
pub fn merged_issue_of(issue: &str, records: &[Record], labels: &[String], trust: &Trust, deploy_failed_label: &str, just_posted: bool) -> Option<MergedIssue> {
    if !(just_posted || records.iter().any(|r| trust.counts(r) && matches!(r.kind, RecordKind::Merged { .. }))) {
        return None;
    }
    let deploy_failed = labels.iter().any(|l| l == deploy_failed_label);
    // Only the newest merge's records count: a deploy or a failure of an earlier merge of the same work item says nothing of this one.
    let current = of_newest_merge(records, trust);
    let deployed = !just_posted && current.iter().any(|r| matches!(r.kind, RecordKind::Deployed { .. }));
    let handed_back = current.iter().any(|r| matches!(&r.kind, RecordKind::HandedBack { station } if station == "deploy"));
    Some(MergedIssue { issue: issue.to_string(), deployed, deploy_failed, acknowledged: !just_posted && handed_back && !deploy_failed })
}

/// The newest Postsubmit run on the base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostsubmitRun {
    pub status: String,
    pub conclusion: Option<String>,
}

/// Section 2. `Err` is why the deploy is not clear.
pub fn deploy_clear(missing_records_done: bool, merged: &[MergedIssue], newest_postsubmit: Option<&PostsubmitRun>) -> Result<(), String> {
    if !missing_records_done {
        return Err("the missing-records read is not done whole".to_string());
    }
    if let Some(m) = merged.iter().find(|m| m.deploy_failed) {
        return Err(format!("{} has a failed deploy waiting for a person", m.issue));
    }
    if let Some(m) = merged.iter().find(|m| !m.deployed && !m.acknowledged) {
        return Err(format!("{} is merged and not yet deployed", m.issue));
    }
    match newest_postsubmit {
        None => Err("the newest Postsubmit run could not be read".to_string()),
        Some(r) if r.status == "completed" && r.conclusion.as_deref() == Some("success") => Ok(()),
        Some(r) if r.status != "completed" => Err(format!("the newest Postsubmit run is {}", r.status)),
        Some(r) => {
            Err(format!("the newest Postsubmit run ended {}: main is red or its deploy failed", r.conclusion.as_deref().unwrap_or("without a conclusion")))
        }
    }
}

/// `**Factory · merged** <pr url> `<sha>` (batch <batch url>, <version>)`.
pub fn merged_record_body(pr_url: &str, sha: &str, batch_url: &str, version: Option<&str>) -> String {
    format!("**Factory \u{b7} merged** {pr_url} `{sha}` (batch {batch_url}, {})", version.unwrap_or("no version"))
}

/// `**Factory · handed back** (merge)`, the reason, and the `Integration PR:` line.
pub fn handed_back_merge_body(reason: &str, integration_pr_url: Option<&str>) -> String {
    let mut body = format!("{HANDED_BACK_MERGE}\n\n{}", reason.trim_end());
    if let Some(url) = integration_pr_url {
        body.push_str(&format!("\n\nIntegration PR: {url}"));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_core::record::{Comment, parse_record};

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const MERGE: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    const BATCH_URL: &str = "https://github.com/o/r/pull/50";

    fn trust() -> Trust {
        Trust::new(["alex".to_string()])
    }

    fn line(pr: u64, head: &str, issue: Option<&str>) -> BatchLine {
        BatchLine { pr, head: head.into(), issue: issue.map(String::from), level: "patch".into() }
    }

    fn batch(bot: bool, lines: Vec<BatchLine>) -> MergedBatch {
        MergedBatch { number: 50, url: BATCH_URL.into(), title: "Release 0.37.0: CLM-1".into(), merge_commit: MERGE.into(), bot, lines }
    }

    fn rec(author: &str, kind: RecordKind) -> Record {
        Record { comment_id: "c".into(), author: author.into(), created_at: 1, kind }
    }

    fn pr_record(n: u64) -> Record {
        rec("alex", RecordKind::Pr { url: format!("https://github.com/o/r/pull/{n}") })
    }

    fn merged_record(n: u64) -> Record {
        rec("alex", RecordKind::Merged { url: format!("https://github.com/o/r/pull/{n}"), sha: "abc".into() })
    }

    fn issue(id: &str, records: Vec<Record>) -> IssueView {
        IssueView { identifier: id.into(), state: "In Review".into(), labels: vec![], updated_at: 0, records, comments: vec![] }
    }

    fn proves(_: &str, _: &str) -> Option<bool> {
        Some(true)
    }

    fn approved(n: u64) -> ApprovedPr {
        ApprovedPr { number: n, head: H1.into(), issue: Some(format!("CLM-{n}")), login: "sam".into() }
    }

    #[test]
    fn approved_pr_line_is_the_dispatch_line() {
        assert_eq!(approved(7).line(), format!("PR: #7 head {H1} issue CLM-7 approval person sam"));
        let none = ApprovedPr { issue: None, ..approved(7) };
        assert_eq!(none.line(), format!("PR: #7 head {H1} approval person sam"));
    }

    #[test]
    fn parse_batch_body_reads_both_line_forms_and_crlf() {
        let body = format!("Batch of two.\r\n\r\n- #12 {H1} CLM-34 minor\r\n- #13 {H2} patch\r\n");
        assert_eq!(
            parse_batch_body(&body).unwrap(),
            vec![
                BatchLine { pr: 12, head: H1.into(), issue: Some("CLM-34".into()), level: "minor".into() },
                BatchLine { pr: 13, head: H2.into(), issue: None, level: "patch".into() },
            ]
        );
    }

    #[test]
    fn parse_batch_body_rejects_a_stray_list_line() {
        let ok = format!("- #12 {H1} CLM-34 minor\n");
        assert!(parse_batch_body(&format!("{ok}- remember to be careful\n")).is_err());
        assert!(parse_batch_body(&format!("{ok}- #13 abc CLM-35 minor\n")).is_err(), "short head");
        assert!(parse_batch_body(&format!("{ok}- #13 {H2} CLM-35\n")).is_err(), "no level");
        assert!(parse_batch_body(&format!("{ok}- #13 {H2} CLM-35 minor extra\n")).is_err(), "extra word");
        assert!(parse_batch_body(&format!("{ok}- #x {H2} minor\n")).is_err(), "bad number");
        assert!(parse_batch_body(&format!("{ok}- #13 {}z minor\n", &H2[..39])).is_err(), "non-hex head");
        assert!(parse_batch_body("just prose\n").is_err(), "no line at all");
        assert!(parse_batch_body("").is_err());
    }

    #[test]
    fn version_of_title_reads_the_version_or_none() {
        assert_eq!(version_of_title("Release 0.37.0: CLM-1, CLM-2"), Some("0.37.0".to_string()));
        assert_eq!(version_of_title("Release: CLM-1"), None);
        assert_eq!(version_of_title("Something else"), None);
    }

    #[test]
    fn version_of_title_rejects_an_empty_or_spaced_version() {
        assert_eq!(version_of_title("Release  : CLM-1"), None);
        assert_eq!(version_of_title("Release 1 2: CLM-1"), None);
    }

    #[test]
    fn a_non_bot_integration_pr_counts_for_nothing() {
        let b = batch(false, vec![line(12, H1, Some("CLM-1"))]);
        let issues = [issue("CLM-1", vec![pr_record(12)])];
        assert!(missing_records(&[b], &issues, &proves, &trust()).is_empty());
    }

    #[test]
    fn a_merged_batch_with_no_record_is_posted_once() {
        let b = batch(true, vec![line(12, H1, Some("CLM-1")), line(13, H2, None)]);
        let issues = [issue("CLM-1", vec![pr_record(12)]), issue("CLM-2", vec![pr_record(13)])];
        let got = missing_records(&[b], &issues, &proves, &trust());
        assert_eq!(
            got,
            vec![MissingRecord::Post {
                issue: "CLM-1".into(),
                pr: 12,
                pr_url: "https://github.com/o/r/pull/12".into(),
                batch_url: BATCH_URL.into(),
                merge_commit: MERGE.into(),
                version: Some("0.37.0".into()),
            }]
        );
        // With the record posted, nothing is missing.
        let done = [issue("CLM-1", vec![pr_record(12), merged_record(12)])];
        let b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        assert!(missing_records(&[b], &done, &proves, &trust()).is_empty());
    }

    #[test]
    fn a_record_from_an_untrusted_author_neither_proves_the_pr_nor_the_merge() {
        let b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        let forged_merged =
            [issue("CLM-1", vec![pr_record(12), rec("mallory", RecordKind::Merged { url: "https://github.com/o/r/pull/12".into(), sha: "abc".into() })])];
        assert_eq!(missing_records(std::slice::from_ref(&b), &forged_merged, &proves, &trust()).len(), 1);
        let forged_pr = [issue("CLM-1", vec![rec("mallory", RecordKind::Pr { url: "https://github.com/o/r/pull/12".into() })])];
        assert!(missing_records(&[b], &forged_pr, &proves, &trust()).is_empty());
    }

    #[test]
    fn a_pr_record_for_another_pr_is_not_this_batch() {
        let b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        let issues = [issue("CLM-1", vec![pr_record(99)])];
        assert!(missing_records(&[b], &issues, &proves, &trust()).is_empty());
    }

    #[test]
    fn a_title_without_a_version_posts_no_version() {
        let mut b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        b.title = "Release: CLM-1".into();
        let issues = [issue("CLM-1", vec![pr_record(12)])];
        match &missing_records(&[b], &issues, &proves, &trust())[0] {
            MissingRecord::Post { version, .. } => assert_eq!(*version, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_head_not_in_the_merge_commit_is_reported_not_posted() {
        let b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        let issues = [issue("CLM-1", vec![pr_record(12)])];
        let got = missing_records(&[b], &issues, &|_, _| Some(false), &trust());
        assert!(matches!(&got[..], [MissingRecord::NotProved { issue, .. }] if issue == "CLM-1"), "{got:?}");
    }

    #[test]
    fn an_unreadable_ancestor_check_posts_nothing() {
        let b = batch(true, vec![line(12, H1, Some("CLM-1"))]);
        let issues = [issue("CLM-1", vec![pr_record(12)])];
        let got = missing_records(&[b], &issues, &|_, _| None, &trust());
        assert!(matches!(&got[..], [MissingRecord::NotProved { .. }]), "{got:?}");
    }

    fn closed(bot: bool, lines: Vec<BatchLine>) -> ClosedBatch {
        ClosedBatch { number: 60, url: "https://github.com/o/r/pull/60".into(), bot, lines }
    }

    fn open_at_h1(_: u64) -> Option<(String, String)> {
        Some(("OPEN".into(), H1.into()))
    }

    #[test]
    fn red_hand_back_posts_for_an_open_pr_at_the_listed_head() {
        let c = closed(true, vec![line(12, H1, Some("CLM-1")), line(13, H2, None)]);
        let got = red_hand_backs(&[c], &open_at_h1, &|id| Some(issue(id, vec![])));
        assert_eq!(got.len(), 1, "{got:?}");
        match &got[0] {
            HandBack::Post { issue, pr, integration_pr_url, body } => {
                assert_eq!((issue.as_str(), *pr, integration_pr_url.as_str()), ("CLM-1", 12, "https://github.com/o/r/pull/60"));
                assert!(body.starts_with("**Factory \u{b7} handed back** (merge)"));
                assert!(body.lines().any(|l| l == "Integration PR: https://github.com/o/r/pull/60"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn red_hand_back_skips_a_pr_already_handed_back_for_that_integration_pr() {
        let c = closed(true, vec![line(12, H1, Some("CLM-1"))]);
        let handed = handed_back_merge_body("red", Some("https://github.com/o/r/pull/60"));
        let got = red_hand_backs(std::slice::from_ref(&c), &open_at_h1, &|id| Some(IssueView { comments: vec![handed.clone()], ..issue(id, vec![]) }));
        assert!(got.is_empty(), "{got:?}");
        // A hand-back for another integration PR does not count.
        let other = handed_back_merge_body("red", Some("https://github.com/o/r/pull/61"));
        let got = red_hand_backs(&[c], &open_at_h1, &|id| Some(IssueView { comments: vec![other.clone()], ..issue(id, vec![]) }));
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn red_hand_back_skips_a_pr_that_moved() {
        let c = closed(true, vec![line(12, H1, Some("CLM-1"))]);
        let moved = |_: u64| Some(("OPEN".to_string(), H2.to_string()));
        assert!(red_hand_backs(std::slice::from_ref(&c), &moved, &|id| Some(issue(id, vec![]))).is_empty());
        let merged = |_: u64| Some(("MERGED".to_string(), H1.to_string()));
        assert!(red_hand_backs(std::slice::from_ref(&c), &merged, &|id| Some(issue(id, vec![]))).is_empty());
        let closed_pr = |_: u64| Some(("CLOSED".to_string(), H1.to_string()));
        assert!(red_hand_backs(&[c], &closed_pr, &|id| Some(issue(id, vec![]))).is_empty());
    }

    #[test]
    fn red_hand_back_ignores_a_non_bot_closed_pr() {
        let c = closed(false, vec![line(12, H1, Some("CLM-1"))]);
        assert!(red_hand_backs(&[c], &open_at_h1, &|id| Some(issue(id, vec![]))).is_empty());
    }

    #[test]
    fn red_hand_back_reports_a_read_that_failed() {
        let c = closed(true, vec![line(12, H1, Some("CLM-1"))]);
        let got = red_hand_backs(std::slice::from_ref(&c), &|_| None, &|id| Some(issue(id, vec![])));
        assert!(matches!(&got[..], [HandBack::Unreadable(_)]), "{got:?}");
        let got = red_hand_backs(&[c], &open_at_h1, &|_| None);
        assert!(matches!(&got[..], [HandBack::Unreadable(_)]), "{got:?}");
    }

    #[test]
    fn dispatch_table_none_open_and_nothing_approved_is_no_dispatch() {
        assert!(matches!(decide_dispatch(true, &OpenIntegration::None, &[], true), Dispatch::No(_)));
    }

    #[test]
    fn dispatch_table_none_open_and_approved_is_a_new_batch_in_number_order() {
        let got = decide_dispatch(true, &OpenIntegration::None, &[approved(9), approved(3)], true);
        assert_eq!(got, Dispatch::Batch(vec![approved(3), approved(9)]));
        assert_eq!(got.set(), DispatchSet::New);
    }

    #[test]
    fn dispatch_table_open_and_approved_resumes_with_the_list() {
        let got = decide_dispatch(true, &OpenIntegration::One(50), &[approved(4)], true);
        assert_eq!(got, Dispatch::Resume { number: 50, approved: vec![approved(4)] });
        assert_eq!(got.set(), DispatchSet::Resume(50));
    }

    #[test]
    fn dispatch_table_open_and_nothing_approved_closes_it() {
        let got = decide_dispatch(true, &OpenIntegration::One(50), &[], true);
        assert_eq!(got, Dispatch::NothingApproved(50));
        assert_eq!(got.set(), DispatchSet::None);
    }

    #[test]
    fn dispatch_table_uncertain_reads_dispatch_nothing() {
        assert!(matches!(decide_dispatch(true, &OpenIntegration::None, &[approved(1)], false), Dispatch::No(_)));
        assert!(matches!(decide_dispatch(true, &OpenIntegration::One(50), &[], false), Dispatch::No(_)));
        assert!(matches!(decide_dispatch(true, &OpenIntegration::Unreadable("boom".into()), &[approved(1)], true), Dispatch::No(r) if r.contains("boom")));
    }

    #[test]
    fn dispatch_table_two_open_integration_prs_dispatch_nothing() {
        assert!(matches!(decide_dispatch(true, &OpenIntegration::Many, &[approved(1)], true), Dispatch::No(_)));
        assert!(matches!(decide_dispatch(true, &OpenIntegration::Many, &[], true), Dispatch::No(_)));
    }

    #[test]
    fn dispatch_table_deploy_not_clear_dispatches_nothing() {
        for open in [OpenIntegration::None, OpenIntegration::One(50)] {
            for list in [vec![], vec![approved(1)]] {
                assert!(matches!(decide_dispatch(false, &open, &list, true), Dispatch::No(_)), "{open:?} {list:?}");
            }
        }
    }

    fn clear_merged() -> Vec<MergedIssue> {
        vec![MergedIssue { issue: "CLM-1".into(), deployed: true, deploy_failed: false, acknowledged: false }]
    }

    fn green() -> PostsubmitRun {
        PostsubmitRun { status: "completed".into(), conclusion: Some("success".into()) }
    }

    #[test]
    fn deploy_clear_when_all_three_hold() {
        assert_eq!(deploy_clear(true, &clear_merged(), Some(&green())), Ok(()));
        assert_eq!(deploy_clear(true, &[], Some(&green())), Ok(()));
    }

    #[test]
    fn deploy_clear_fails_alone_on_missing_records_not_done() {
        assert!(deploy_clear(false, &clear_merged(), Some(&green())).is_err());
    }

    #[test]
    fn deploy_clear_fails_alone_on_an_undeployed_or_failed_merge() {
        let undeployed = [MergedIssue { issue: "CLM-1".into(), deployed: false, deploy_failed: false, acknowledged: false }];
        assert!(deploy_clear(true, &undeployed, Some(&green())).unwrap_err().contains("CLM-1"));
        let failed = [MergedIssue { issue: "CLM-2".into(), deployed: true, deploy_failed: true, acknowledged: false }];
        assert!(deploy_clear(true, &failed, Some(&green())).unwrap_err().contains("CLM-2"));
    }

    #[test]
    fn an_acknowledged_failure_is_not_a_merge_waiting_for_its_deploy() {
        let acknowledged = [MergedIssue { issue: "CLM-1".into(), deployed: false, deploy_failed: false, acknowledged: true }];
        assert_eq!(deploy_clear(true, &acknowledged, Some(&green())), Ok(()));
        // Still a failed deploy waiting for a person while the label is on, and the other conditions stand.
        let labelled = [MergedIssue { deploy_failed: true, ..acknowledged[0].clone() }];
        assert!(deploy_clear(true, &labelled, Some(&green())).unwrap_err().contains("CLM-1"));
        assert!(deploy_clear(false, &acknowledged, Some(&green())).is_err());
        let red = PostsubmitRun { status: "completed".into(), conclusion: Some("failure".into()) };
        assert!(deploy_clear(true, &acknowledged, Some(&red)).is_err(), "main still has to be green");
        assert!(deploy_clear(true, &acknowledged, None).is_err());
    }

    fn comment(id: &str, author: &str, body: &str) -> Comment {
        Comment { id: id.into(), author: author.into(), created_at: 1, body: body.into() }
    }

    fn merged_of(comments: &[Comment], labels: &[&str], just_posted: bool) -> Option<MergedIssue> {
        let records: Vec<Record> = comments.iter().filter_map(parse_record).collect();
        let labels: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        merged_issue_of("CLM-1", &records, &labels, &trust(), "S-deploy-failed", just_posted)
    }

    const MERGED_BODY: &str = "**Factory \u{b7} merged** https://github.com/o/r/pull/9 `abc1234` (batch https://github.com/o/r/pull/50, 0.1.0)";
    const HANDED_BACK_DEPLOY: &str = "**Factory \u{b7} handed back** (deploy)\nFAILED: x";

    #[test]
    fn a_failure_a_person_cleared_is_acknowledged_and_only_then() {
        let merged = comment("a", "alex", MERGED_BODY);
        let handed = comment("b", "alex", HANDED_BACK_DEPLOY);
        let ack = |m: Option<MergedIssue>| m.map(|m| (m.deployed, m.deploy_failed, m.acknowledged));
        assert_eq!(ack(merged_of(&[merged.clone(), handed.clone()], &[], false)), Some((false, false, true)));
        assert_eq!(ack(merged_of(&[merged.clone(), handed.clone()], &["S-deploy-failed"], false)), Some((false, true, false)), "the label is still on");
        assert_eq!(
            ack(merged_of(&[merged.clone(), comment("c", "stranger", HANDED_BACK_DEPLOY)], &[], false)),
            Some((false, false, false)),
            "an untrusted record"
        );
        assert_eq!(ack(merged_of(std::slice::from_ref(&merged), &[], false)), Some((false, false, false)), "no hand-back record");
        let other_station = comment("d", "alex", "**Factory \u{b7} handed back** (merge)\nwhy");
        assert_eq!(ack(merged_of(&[merged.clone(), other_station], &[], false)), Some((false, false, false)), "only a deploy hand-back");
        assert_eq!(ack(merged_of(&[merged.clone(), handed.clone()], &[], true)), Some((false, false, false)), "a batch merged just now is not yet deployed");
        let deployed = comment("e", "alex", "**Factory \u{b7} deployed** https://runs/1");
        assert_eq!(ack(merged_of(&[merged, deployed], &[], false)), Some((true, false, false)));
        assert_eq!(merged_of(&[], &[], false), None, "not merged");
        let deployed_only = comment("f", "alex", "**Factory \u{b7} deployed** https://runs/1");
        assert_eq!(merged_of(&[deployed_only, handed.clone()], &[], false), None, "trusted records of other kinds are not a merge");
        assert_eq!(merged_of(&[comment("g", "stranger", MERGED_BODY)], &[], false), None, "an untrusted merged record is not a merge");
    }

    fn comment_at(id: &str, at: i64, body: &str) -> Comment {
        Comment { id: id.into(), author: "alex".into(), created_at: at, body: body.into() }
    }

    #[test]
    fn a_deployed_record_of_an_older_merge_does_not_make_a_re_merged_item_deployed() {
        let deployed = |comments: &[Comment]| merged_of(comments, &[], false).map(|m| m.deployed);
        let old_merge = comment_at("a", 10, MERGED_BODY);
        let old_deploy = comment_at("b", 20, "**Factory \u{b7} deployed** https://runs/1");
        assert_eq!(deployed(&[old_merge.clone(), old_deploy.clone()]), Some(true));
        // Rework merged again after that deploy: the new merge has not been deployed.
        let new_merge = comment_at("c", 30, MERGED_BODY);
        assert_eq!(deployed(&[old_merge.clone(), old_deploy.clone(), new_merge.clone()]), Some(false));
        // Until its own deploy is recorded.
        let new_deploy = comment_at("d", 40, "**Factory \u{b7} deployed** https://runs/2");
        assert_eq!(deployed(&[old_merge, old_deploy, new_merge, new_deploy]), Some(true));
    }

    #[test]
    fn a_hand_back_of_an_older_merge_acknowledges_nothing() {
        let ack = |comments: &[Comment]| merged_of(comments, &[], false).map(|m| m.acknowledged);
        let old_merge = comment_at("a", 10, MERGED_BODY);
        let hand_back = comment_at("b", 20, HANDED_BACK_DEPLOY);
        assert_eq!(ack(&[old_merge.clone(), hand_back.clone()]), Some(true));
        // Rework merged again after the failure: that merge has not been deployed, and nothing has acknowledged it.
        let new_merge = comment_at("c", 30, MERGED_BODY);
        assert_eq!(ack(&[old_merge.clone(), hand_back.clone(), new_merge.clone()]), Some(false));
        // Whatever order the comments are listed in.
        assert_eq!(ack(&[new_merge, hand_back.clone(), old_merge]), Some(false));
        // Only a trusted `merged` record dates the merge: neither a later record of another kind nor a stranger's.
        let later_note = comment_at("e", 50, "**Factory \u{b7} reminder** (In Review)");
        let stranger = Comment { author: "stranger".into(), ..comment_at("f", 60, MERGED_BODY) };
        assert_eq!(ack(&[comment_at("a", 10, MERGED_BODY), comment_at("b", 20, HANDED_BACK_DEPLOY), later_note, stranger]), Some(true));
        // A failure of the new merge acknowledges it again.
        let new_failure = comment_at("d", 40, HANDED_BACK_DEPLOY);
        assert_eq!(ack(&[comment_at("a", 10, MERGED_BODY), hand_back, comment_at("c", 30, MERGED_BODY), new_failure]), Some(true));
    }

    #[test]
    fn deploy_clear_fails_alone_on_the_newest_postsubmit_run() {
        let running = PostsubmitRun { status: "in_progress".into(), conclusion: None };
        let red = PostsubmitRun { status: "completed".into(), conclusion: Some("failure".into()) };
        assert!(deploy_clear(true, &clear_merged(), Some(&running)).is_err());
        assert!(deploy_clear(true, &clear_merged(), Some(&red)).is_err());
        assert!(deploy_clear(true, &clear_merged(), None).is_err(), "an unread run is not green");
    }

    #[test]
    fn merged_record_body_is_the_skills_text_and_round_trips() {
        let body = merged_record_body("https://github.com/o/r/pull/12", H1, BATCH_URL, Some("0.37.0"));
        assert_eq!(body, format!("**Factory \u{b7} merged** https://github.com/o/r/pull/12 `{H1}` (batch {BATCH_URL}, 0.37.0)"));
        let none = merged_record_body("https://github.com/o/r/pull/12", H1, BATCH_URL, None);
        assert!(none.ends_with(", no version)"));
        for b in [body, none] {
            let r = parse_record(&Comment { id: "c".into(), author: "a".into(), created_at: 1, body: b }).unwrap();
            assert_eq!(r.kind, RecordKind::Merged { url: "https://github.com/o/r/pull/12".into(), sha: H1.into() });
        }
    }

    #[test]
    fn handed_back_merge_body_round_trips_and_carries_the_integration_pr_line() {
        let with = handed_back_merge_body("Red: tests failed", Some(BATCH_URL));
        assert!(with.starts_with("**Factory \u{b7} handed back** (merge)\n"));
        assert!(with.contains("Red: tests failed"));
        assert!(with.lines().any(|l| l == format!("Integration PR: {BATCH_URL}")));
        let without = handed_back_merge_body("major release", None);
        assert!(!without.contains("Integration PR:"));
        for b in [with, without] {
            let r = parse_record(&Comment { id: "c".into(), author: "a".into(), created_at: 1, body: b }).unwrap();
            assert_eq!(r.kind, RecordKind::HandedBack { station: "merge".into() });
        }
    }

    #[test]
    fn the_records_the_implement_loop_writes_are_read_by_the_merge_loops_readers() {
        use crate::implement::text;
        use kiln_core::record::Verdict;
        let read =
            |body: String| parse_record(&Comment { id: "c".into(), author: "alex".into(), created_at: 1, body }).expect("a record the old readers parse");
        let docs = read(text::docs_record(H1, "pages: 2", "notes").unwrap());
        let tests = read(text::tests_record(H1, "caught: 3", "notes", &[]).unwrap());
        let review = read(text::review_record(1, Verdict::Pass, H1, false, &[], "").unwrap());
        let pr = read(text::pr_record("https://github.com/o/r/pull/7"));
        assert_eq!(docs.kind, RecordKind::Docs { sha: H1.into() });
        assert_eq!(tests.kind, RecordKind::Tests { sha: H1.into() });
        assert_eq!(review.kind, RecordKind::Review { k: 1, verdict: Verdict::Pass, sha: H1.into() });
        // The merge loop's missing-records reader finds the PR by Kiln's own `PR` record, as it does the skill's.
        let issues = [issue("CLM-7", vec![docs, review, pr])];
        let batches = [batch(true, vec![line(7, H1, Some("CLM-7"))])];
        let missing = missing_records(&batches, &issues, &proves, &trust());
        assert!(matches!(missing.as_slice(), [MissingRecord::Post { issue, pr: 7, .. }] if issue == "CLM-7"), "{missing:?}");
    }
}
