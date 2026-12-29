//! Linear, through its GraphQL API. The read methods use a read-only key; the
//! write methods (see `write.rs`) need a key with write access.

pub(crate) mod history;
pub(crate) mod notify;
pub(crate) mod plan_routing;
pub(crate) mod projects;
pub(crate) mod team_projects;
pub(crate) mod write;

use chrono::DateTime;
use std::time::Duration;

use kiln_core::facts::{IssueKey, RawIssue};
use kiln_core::record::Comment;
use serde_json::{Value, json};

use kiln_core::tracker::Candidate;

use crate::intake::queue::{QueueSource, WorkingIssue};
use crate::shared::source::{IssueReader, IssueSource, IssueText, SecretString, SourceError, TeamIssue, TeamLister};

pub const LINEAR_URL: &str = "https://api.linear.app/graphql";
const PAGE: u32 = 50;
/// No listing is read past this many pages.
const MAX_PAGES: usize = 1000;

const COMMENT_FIELDS: &str = "nodes { id body createdAt user { id } botActor { id } externalUser { id } } pageInfo { hasNextPage endCursor }";

#[derive(Debug)]
pub struct LinearClient {
    base_url: String,
    token: SecretString,
    repo: String,
    /// The name of the team's Triage state.
    triage_state: String,
    /// The state Kiln files its fix work items in, besides Triage for bugs; set where fixes are filed.
    fix_state: Option<String>,
    agent: ureq::Agent,
}

impl LinearClient {
    pub fn new(base_url: String, token: SecretString) -> LinearClient {
        let agent: ureq::Agent = crate::shared::tls::trusted(ureq::Agent::config_builder()).timeout_global(Some(Duration::from_secs(30))).build().into();
        LinearClient { base_url, token, repo: String::new(), triage_state: "Triage".to_string(), fix_state: None, agent }
    }

    /// The repository the issues belong to; it keys what is saved.
    pub fn with_repo(mut self, repo: String) -> LinearClient {
        self.repo = repo;
        self
    }

    /// The name of the state bugs are filed in (`Triage` unless the team renamed it).
    pub fn with_triage_state(mut self, name: String) -> LinearClient {
        self.triage_state = name;
        self
    }

    /// The state the fix work items are filed in, so a fix whose relation failed is found again there.
    pub fn with_fix_state(mut self, name: String) -> LinearClient {
        self.fix_state = Some(name);
        self
    }

    /// The states a work item Kiln filed and did not relate may be in.
    pub(crate) fn filed_states(&self) -> Vec<&str> {
        std::iter::once(self.triage_state.as_str()).chain(self.fix_state.as_deref()).collect()
    }

    pub(crate) fn triage_state(&self) -> &str {
        &self.triage_state
    }

    pub(crate) fn secret(&self) -> &str {
        self.token.expose()
    }

    pub(crate) fn query(&self, query: &str, variables: Value) -> Result<Value, SourceError> {
        // A personal API key is sent as it is, without `Bearer`. A refused request is read, not turned into an error by the
        // library, because Linear answers a rate limit with a 400 whose body says `RATELIMITED`.
        let mut response = self
            .agent
            .post(&self.base_url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", self.token.expose())
            .send_json(json!({ "query": query, "variables": variables }))
            .map_err(|e| SourceError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let body: Result<Value, _> = response.body_mut().read_json();
        let rate_limited = status == 429 || body.as_ref().is_ok_and(is_rate_limited);
        if rate_limited {
            return Err(SourceError::Status(429));
        }
        if status >= 400 {
            return Err(SourceError::Status(status));
        }
        let body = body.map_err(|e| SourceError::Malformed(e.to_string()))?;
        if let Some(errors) = body.get("errors") {
            let messages: Vec<&str> = errors.as_array().into_iter().flatten().filter_map(|e| e.get("message")?.as_str()).collect();
            // A server may echo the request, so the key is cut out of what it says.
            let mut said = messages.join("; ");
            if !self.token.expose().is_empty() {
                said = said.replace(self.token.expose(), "<redacted>");
            }
            return Err(SourceError::Malformed(format!("GraphQL errors: {said}")));
        }
        body.get("data").cloned().ok_or_else(|| SourceError::Malformed("no data in the answer".to_string()))
    }

    /// The Linear user id the key belongs to.
    pub fn viewer_id(&self) -> Result<String, SourceError> {
        let data = self.query("query { viewer { id } }", json!({}))?;
        data.pointer("/viewer/id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string).ok_or_else(|| missing("the key's user"))
    }

    /// The rest of an issue's comments after the first page.
    fn more_comments(&self, issue_id: &str, mut after: String, out: &mut Vec<Comment>) -> Result<(), SourceError> {
        let query = format!("query($id: String!, $after: String) {{ issue(id: $id) {{ comments(first: {PAGE}, after: $after) {{ {COMMENT_FIELDS} }} }} }}");
        for pages in 2.. {
            let data = self.query(&query, json!({ "id": issue_id, "after": after }))?;
            let page = data.pointer("/issue/comments").ok_or_else(|| missing("issue.comments"))?;
            out.extend(comments_of(page)?);
            match next_cursor(page, Some(&after), pages)? {
                Some(c) => after = c,
                None => break,
            }
        }
        Ok(())
    }

    fn raw_issue(&self, node: &Value) -> Result<RawIssue, SourceError> {
        let text = |p: &str| node.pointer(p).and_then(Value::as_str).map(str::to_string);
        let need = |p: &str| text(p).ok_or_else(|| missing(p));
        let id = need("/id")?;
        let comments_page = node.pointer("/comments").ok_or_else(|| missing("comments"))?;
        let mut comments = comments_of(comments_page)?;
        if let Some(cursor) = next_cursor(comments_page, None, 1)? {
            self.more_comments(&id, cursor, &mut comments)?;
        }
        Ok(RawIssue {
            key: IssueKey { repo: self.repo.clone(), identifier: need("/identifier")? },
            title: need("/title")?,
            state: need("/state/name")?,
            labels: node
                .pointer("/labels/nodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|l| l.get("name")?.as_str().map(str::to_string))
                .collect(),
            project_id: text("/project/id"),
            branch: need("/branchName")?,
            comments,
        })
    }
}

impl IssueSource for LinearClient {
    fn work_items_for_team(&self, team: &str, states: &[String], done_state: &str, done_since: i64) -> Result<Vec<RawIssue>, SourceError> {
        // The open states, or the done state if updated since `done_since`:
        // Linear may close an issue when its PR merges, and it then waits for its deploy.
        let query = format!(
            "query($team: String!, $states: [String!], $done: String!, $since: DateTimeOrDuration!, $after: String) {{ \
             issues(first: {PAGE}, after: $after, filter: {{ team: {{ name: {{ eq: $team }} }}, or: [ \
             {{ state: {{ name: {{ in: $states }} }} }}, \
             {{ state: {{ name: {{ eq: $done }} }}, updatedAt: {{ gte: $since }} }} ] }}) {{ \
             nodes {{ id identifier title state {{ name }} labels {{ nodes {{ name }} }} project {{ id }} branchName \
             comments(first: {PAGE}) {{ {COMMENT_FIELDS} }} }} pageInfo {{ hasNextPage endCursor }} }} }}"
        );
        let since = iso_time(done_since);
        let mut issues = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let variables = json!({ "team": team, "states": states, "done": done_state, "since": since, "after": after });
            let data = self.query(&query, variables)?;
            let page = data.get("issues").ok_or_else(|| missing("issues"))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("issues.nodes"))? {
                issues.push(self.raw_issue(node)?);
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(issues)
    }
}

impl TeamLister for LinearClient {
    fn list_team_work_items(&self, team: &str) -> Result<Vec<TeamIssue>, SourceError> {
        let query = format!(
            "query($team: String!, $after: String) {{ \
             issues(first: {PAGE}, after: $after, includeArchived: true, filter: {{ team: {{ name: {{ eq: $team }} }} }}) {{ \
             nodes {{ identifier title state {{ name }} project {{ name }} }} pageInfo {{ hasNextPage endCursor }} }} }}"
        );
        let mut issues = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "team": team, "after": after }))?;
            let page = data.get("issues").ok_or_else(|| missing("issues"))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("issues.nodes"))? {
                let text =
                    |pointer: &str| node.pointer(pointer).and_then(Value::as_str).map(str::to_string).ok_or_else(|| missing(&format!("issue {pointer}")));
                issues.push(TeamIssue {
                    identifier: text("/identifier")?,
                    title: text("/title")?,
                    state: text("/state/name")?,
                    project: node.pointer("/project/name").and_then(Value::as_str).map(str::to_string),
                });
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(issues)
    }
}

/// The page sizes of the facts query. Linear refuses a query whose complexity passes 10,000, counting each connection as
/// its `first` times what its nodes cost, so a page of issues each with labels and both directions of relations must stay
/// small: with these the worst case is about 1,500.
const FACTS_PAGE: usize = 25;
const FACTS_LABELS: usize = 20;
const FACTS_RELATIONS: usize = 10;

impl kiln_core::tracker::TeamFactsLister for LinearClient {
    fn list_team_facts(&self, team: &str) -> Result<Vec<kiln_core::tracker::TeamWorkItemFacts>, SourceError> {
        let query = format!(
            "query($team: String!, $after: String) {{ \
             issues(first: {FACTS_PAGE}, after: $after, includeArchived: true, filter: {{ team: {{ name: {{ eq: $team }} }} }}) {{ \
             nodes {{ identifier createdAt completedAt state {{ type }} \
             labels(first: {FACTS_LABELS}) {{ nodes {{ name }} pageInfo {{ hasNextPage }} }} \
             relations(first: {FACTS_RELATIONS}) {{ nodes {{ relatedIssue {{ identifier }} }} pageInfo {{ hasNextPage }} }} \
             inverseRelations(first: {FACTS_RELATIONS}) {{ nodes {{ issue {{ identifier }} }} pageInfo {{ hasNextPage }} }} }} \
             pageInfo {{ hasNextPage endCursor }} }} }}"
        );
        let mut items = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "team": team, "after": after }))?;
            let page = data.get("issues").ok_or_else(|| missing("issues"))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("issues.nodes"))? {
                items.push(facts_of(node)?);
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(items)
    }
}

/// One work item's facts. Relations beyond a page are an error: a shorter list would hide a failure.
fn facts_of(node: &Value) -> Result<kiln_core::tracker::TeamWorkItemFacts, SourceError> {
    let text = |p: &str| node.pointer(p).and_then(Value::as_str).map(str::to_string);
    let identifier = text("/identifier").ok_or_else(|| missing("issue identifier"))?;
    // More labels than a page would hide the bug label: the run fails rather than count a shorter list.
    if node.pointer("/labels/pageInfo/hasNextPage").and_then(Value::as_bool) != Some(false) {
        return Err(SourceError::Malformed(format!("{identifier} has more labels than one page, which are not read")));
    }
    let mut related_to = Vec::new();
    for (field, far) in [("relations", "relatedIssue"), ("inverseRelations", "issue")] {
        let page = node.get(field).ok_or_else(|| missing(&format!("{identifier} {field}")))?;
        if page.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool) != Some(false) {
            return Err(SourceError::Malformed(format!("{identifier} has more {field} than one page, which are not read")));
        }
        for relation in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing(&format!("{identifier} {field}.nodes")))? {
            let other =
                relation.pointer(&format!("/{far}/identifier")).and_then(Value::as_str).ok_or_else(|| missing(&format!("{identifier} relation {far}")))?;
            related_to.push(other.to_string());
        }
    }
    Ok(kiln_core::tracker::TeamWorkItemFacts {
        created_at: parse_time(&text("/createdAt").ok_or_else(|| missing(&format!("{identifier} createdAt")))?)?,
        completed_at: text("/completedAt").map(|t| parse_time(&t)).transpose()?,
        cancelled: text("/state/type").as_deref() == Some("canceled"),
        labels: label_names(node),
        related_to,
        identifier,
    })
}

const TEXT_FIELDS: &str = "id identifier title state { name } description labels { nodes { name } }";

impl LinearClient {
    /// An issue node as a station is shown it, with every page of its comments.
    fn issue_text(&self, node: &Value) -> Result<IssueText, SourceError> {
        let text = |p: &str| node.pointer(p).and_then(Value::as_str).map(str::to_string);
        let id = text("/id").ok_or_else(|| missing("id"))?;
        let comments_page = node.pointer("/comments").ok_or_else(|| missing("comments"))?;
        let mut comments = comments_of(comments_page)?;
        if let Some(cursor) = next_cursor(comments_page, None, 1)? {
            self.more_comments(&id, cursor, &mut comments)?;
        }
        Ok(IssueText {
            identifier: text("/identifier").ok_or_else(|| missing("identifier"))?,
            title: text("/title").ok_or_else(|| missing("title"))?,
            state: text("/state/name").unwrap_or_default(),
            description: text("/description").unwrap_or_default(),
            labels: node
                .pointer("/labels/nodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|l| l.get("name")?.as_str().map(str::to_string))
                .collect(),
            comments,
        })
    }
}

impl IssueReader for LinearClient {
    fn work_item(&self, identifier: &str) -> Result<IssueText, SourceError> {
        // Linear takes an identifier such as `CLM-12` where an id is asked for.
        let query = format!("query($id: String!) {{ issue(id: $id) {{ {TEXT_FIELDS} comments(first: {PAGE}) {{ {COMMENT_FIELDS} }} }} }}");
        let data = self.query(&query, json!({ "id": identifier }))?;
        match data.get("issue").filter(|node| !node.is_null()) {
            Some(node) => self.issue_text(node),
            None => Err(SourceError::Malformed(format!("issue {identifier} was not found"))),
        }
    }

    fn recent_with_labels(&self, team: &str, labels: &[String], limit: usize) -> Result<Vec<IssueText>, SourceError> {
        let mut issues = Vec::new();
        if limit == 0 {
            return Ok(issues);
        }
        let size = limit.min(PAGE as usize);
        let query = format!(
            "query($team: String!, $labels: [String!], $after: String) {{ \
             issues(first: {size}, after: $after, orderBy: createdAt, filter: {{ team: {{ name: {{ eq: $team }} }}, labels: {{ name: {{ in: $labels }} }} }}) {{ \
             nodes {{ {TEXT_FIELDS} comments(first: {PAGE}) {{ {COMMENT_FIELDS} }} }} pageInfo {{ hasNextPage endCursor }} }} }}"
        );
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "team": team, "labels": labels, "after": after }))?;
            let page = data.get("issues").ok_or_else(|| missing("issues"))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("issues.nodes"))? {
                if issues.len() == limit {
                    return Ok(issues);
                }
                issues.push(self.issue_text(node)?);
            }
            if issues.len() == limit {
                return Ok(issues);
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(issues)
    }
}

impl LinearClient {
    /// The id and name of every project of the team, found by the team's name.
    pub fn team_projects(&self, team: &str) -> Result<Vec<(String, String)>, SourceError> {
        let query = format!(
            "query($team: String!, $after: String) {{ teams(filter: {{ name: {{ eq: $team }} }}) {{ \
             nodes {{ projects(first: {PAGE}, after: $after) {{ nodes {{ id name }} pageInfo {{ hasNextPage endCursor }} }} }} }} }}"
        );
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "team": team, "after": after }))?;
            let page = data
                .pointer("/teams/nodes/0/projects")
                .ok_or_else(|| SourceError::NotFound(format!("there is no team named {team} (names are compared exactly)")))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("projects.nodes"))? {
                let text = |key: &str| node.get(key).and_then(Value::as_str).map(str::to_string).ok_or_else(|| missing(&format!("project {key}")));
                found.push((text("id")?, text("name")?));
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(found)
    }
}

// The names of Linear's GraphQL fields for sub-issues and relations. They are
// unproven against the live API (the tests use the documented shape): if the
// first live read fails or finds nothing, these are the lines to check.
const SUB_ISSUES_FIELD: &str = "children";
/// The relations that point at the issue: a `blocks` relation here names the issue that blocks it.
const RELATIONS_FIELD: &str = "inverseRelations";
const BLOCKS_RELATION: &str = "blocks";
/// A blocker with this state type is done.
const COMPLETED_TYPE: &str = "completed";

impl LinearClient {
    /// Every page of the team's issues whose state is named `state`, as raw nodes.
    fn issues_in_state(&self, team: &str, state: &str, fields: &str) -> Result<Vec<Value>, SourceError> {
        let query = format!(
            "query($team: String!, $state: String!, $after: String) {{ \
             issues(first: {PAGE}, after: $after, filter: {{ team: {{ name: {{ eq: $team }} }}, state: {{ name: {{ eq: $state }} }} }}) {{ \
             nodes {{ {fields} }} pageInfo {{ hasNextPage endCursor }} }} }}"
        );
        let mut nodes = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "team": team, "state": state, "after": after }))?;
            let page = data.get("issues").ok_or_else(|| missing("issues"))?;
            nodes.extend(page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("issues.nodes"))?.iter().cloned());
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        Ok(nodes)
    }
}

fn label_names(node: &Value) -> Vec<String> {
    node.pointer("/labels/nodes").and_then(Value::as_array).into_iter().flatten().filter_map(|l| l.get("name")?.as_str().map(str::to_string)).collect()
}

fn candidate_of(node: &Value) -> Result<Candidate, SourceError> {
    let text = |p: &str| node.pointer(p).and_then(Value::as_str).map(str::to_string).ok_or_else(|| missing(p));
    let sub_issues = node.get(SUB_ISSUES_FIELD).and_then(|c| c.get("nodes")).and_then(Value::as_array).ok_or_else(|| missing(SUB_ISSUES_FIELD))?;
    let relations = node.get(RELATIONS_FIELD).ok_or_else(|| missing(RELATIONS_FIELD))?;
    let mut open_blockers = Vec::new();
    // More relations than one page: the rest are unread, so the pass fails closed.
    let mut unreadable_blocker = relations.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool) != Some(false);
    for relation in relations.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("relations.nodes"))? {
        match relation.get("type").and_then(Value::as_str) {
            Some(BLOCKS_RELATION) => {}
            Some(_) => continue,
            None => {
                unreadable_blocker = true;
                continue;
            }
        }
        let blocker = relation.pointer("/issue/identifier").and_then(Value::as_str);
        match (blocker, relation.pointer("/issue/state/type").and_then(Value::as_str)) {
            (Some(_), Some(COMPLETED_TYPE)) => {}
            (Some(id), Some(_)) => open_blockers.push(id.to_string()),
            _ => unreadable_blocker = true,
        }
    }
    Ok(Candidate {
        identifier: text("/identifier")?,
        title: text("/title")?,
        branch: text("/branchName")?,
        status: text("/state/name")?,
        priority: node.get("priority").and_then(Value::as_u64).and_then(|p| u8::try_from(p).ok()).ok_or_else(|| missing("priority"))?,
        labels: label_names(node),
        project_id: node.pointer("/project/id").and_then(Value::as_str).map(str::to_string),
        created_at: parse_time(&text("/createdAt")?)?,
        has_sub_issues: !sub_issues.is_empty(),
        open_blockers,
        unreadable_blocker,
    })
}

impl QueueSource for LinearClient {
    fn candidates(&self, team: &str, state: &str) -> Result<Vec<Candidate>, SourceError> {
        let fields = format!(
            "identifier title priority createdAt branchName state {{ name }} labels {{ nodes {{ name }} }} project {{ id }} \
             {SUB_ISSUES_FIELD}(first: 1) {{ nodes {{ id }} }} \
             {RELATIONS_FIELD}(first: {PAGE}) {{ nodes {{ type issue {{ identifier state {{ type }} }} }} pageInfo {{ hasNextPage }} }}"
        );
        self.issues_in_state(team, state, &fields)?.iter().map(candidate_of).collect()
    }

    fn working_items(&self, team: &str, working_state: &str) -> Result<Vec<WorkingIssue>, SourceError> {
        let nodes = self.issues_in_state(team, working_state, "identifier branchName labels { nodes { name } } project { id }")?;
        nodes
            .iter()
            .map(|n| {
                let text = |p: &str| n.get(p).and_then(Value::as_str).map(str::to_string).ok_or_else(|| missing(p));
                Ok(WorkingIssue {
                    identifier: text("identifier")?,
                    branch: text("branchName")?,
                    labels: label_names(n),
                    project_id: n.pointer("/project/id").and_then(Value::as_str).map(str::to_string),
                })
            })
            .collect()
    }
}

/// `2026-12-02T10:00:00Z` for seconds since the Unix epoch, as a Linear filter takes it.
fn iso_time(secs: i64) -> String {
    crate::shadow::status::utc_time(secs).replace(" UTC", "Z").replace(' ', "T")
}

/// Whether a GraphQL answer says the key is rate limited.
fn is_rate_limited(body: &Value) -> bool {
    body.get("errors").and_then(Value::as_array).into_iter().flatten().any(|e| e.pointer("/extensions/code").and_then(Value::as_str) == Some("RATELIMITED"))
}

fn missing(what: &str) -> SourceError {
    SourceError::Malformed(format!("{what} is missing"))
}

/// The cursor of the next page after `pages_read` pages, given the cursor
/// that fetched the page just read; `None` on the last page. A cursor that
/// does not advance, or too many pages, is an error: it would never end.
pub(crate) fn next_cursor(page: &Value, previous: Option<&str>, pages_read: usize) -> Result<Option<String>, SourceError> {
    match page.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool) {
        Some(false) => return Ok(None),
        Some(true) => {}
        None => {
            return Err(SourceError::Malformed("hasNextPage is missing or not a boolean".to_string()));
        }
    }
    let cursor =
        page.pointer("/pageInfo/endCursor").and_then(Value::as_str).ok_or_else(|| SourceError::Malformed("a next page without a cursor".to_string()))?;
    if previous == Some(cursor) {
        return Err(SourceError::Malformed("the page cursor did not advance".to_string()));
    }
    if pages_read >= MAX_PAGES {
        return Err(SourceError::Malformed(format!("more than {MAX_PAGES} pages")));
    }
    Ok(Some(cursor.to_string()))
}

fn comments_of(page: &Value) -> Result<Vec<Comment>, SourceError> {
    page.get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| missing("comments.nodes"))?
        .iter()
        .map(|c| {
            let field = |k: &str| c.get(k).and_then(Value::as_str).ok_or_else(|| missing(&format!("comment {k}")));
            Ok(Comment { id: field("id")?.to_string(), author: author_of(c), created_at: parse_time(field("createdAt")?)?, body: field("body")?.to_string() })
        })
        .collect()
}

/// The Linear user id of a comment's author. An integration's or a synced
/// comment (`botActor`, `externalUser`) and a comment with no user have none,
/// and an empty author never counts. The display name is never used: it can be
/// changed, and ids are what the allowed authors are.
fn author_of(comment: &Value) -> String {
    let set = |k: &str| comment.get(k).is_some_and(|v| !v.is_null());
    if set("botActor") || set("externalUser") {
        return String::new();
    }
    comment.pointer("/user/id").and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Milliseconds since the epoch of an RFC 3339 UTC time such as
/// `2026-12-01T10:20:30.123Z`, so two records in the same second still order.
/// Anything finer than a millisecond is dropped.
fn parse_time(s: &str) -> Result<i64, SourceError> {
    // RFC 3339 also allows offsets, and `t` or a space between date and time.
    let utc = s.as_bytes().get(10) == Some(&b'T') && s.ends_with('Z');
    utc.then(|| DateTime::parse_from_rfc3339(s).ok())
        .flatten()
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| SourceError::Malformed(format!("time {s:?} is not RFC 3339 UTC")))
}

impl kiln_core::tracker::OwnIdentity for LinearClient {
    fn own_user_id(&self) -> Result<String, SourceError> {
        self.viewer_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::testutil::serve;

    #[test]
    fn a_linear_time_must_be_a_real_utc_time() {
        for bad in ["2026-13-01T00:00:00Z", "2026-02-30T00:00:00.000Z", "2024-02-29T12:00:01+00:00", "2024-02-29 12:00:01Z", "2024-02-29t12:00:01Z"] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_linear_client_is_a_whole_tracker() {
        fn is_a_tracker<T: kiln_core::tracker::Tracker>() {}
        is_a_tracker::<LinearClient>();
    }

    /// 2026-12-02 10:00:00 UTC.
    const SINCE: i64 = 1_796_205_600 - 7 * 86_400;

    fn client(url: String) -> LinearClient {
        LinearClient::new(url, SecretString::new("lin_api_SECRET".into())).with_repo("o/r".into())
    }

    fn comment(n: usize) -> Value {
        json!({"id": format!("c{n}"), "body": format!("comment {n}"), "createdAt": "2026-12-01T10:00:00.000Z", "user": {"id": "user-1"}, "botActor": null, "externalUser": null})
    }

    #[test]
    fn a_teams_projects_are_read_by_the_teams_name_and_paged() {
        let url = serve(|_, req| {
            let query = req["query"].as_str().unwrap();
            assert!(query.trim_start().starts_with("query") && !query.contains("mutation"), "{query}");
            assert!(query.contains("teams(filter: { name: { eq: $team } })"), "{query}");
            assert_eq!(req["variables"]["team"], "Cityloom");
            let (nodes, more, cursor) = if req["variables"]["after"].is_null() {
                (json!([{"id": "p1", "name": "CityLoom"}]), true, "c1")
            } else {
                assert_eq!(req["variables"]["after"], "c1");
                (json!([{"id": "p2", "name": "Docs"}]), false, "c2")
            };
            let body = json!({"data": {"teams": {"nodes": [{"projects": {"nodes": nodes, "pageInfo": {"hasNextPage": more, "endCursor": cursor}}}]}}});
            (200, body.to_string())
        });
        assert_eq!(client(url).team_projects("Cityloom").unwrap(), [("p1".to_string(), "CityLoom".to_string()), ("p2".to_string(), "Docs".to_string())]);
    }

    #[test]
    fn an_unknown_team_is_an_error() {
        let url = serve(|_, _| (200, json!({"data": {"teams": {"nodes": []}}}).to_string()));
        let err = client(url).team_projects("Nope").unwrap_err().to_string();
        assert_eq!(err, "there is no team named Nope (names are compared exactly)");
    }

    #[test]
    fn issues_are_paged_to_the_end() {
        let url = serve(|auth, req| {
            assert_eq!(auth, "lin_api_SECRET", "sent as it is, without Bearer");
            let query = req["query"].as_str().unwrap();
            assert!(query.contains("user { id }") && query.contains("botActor") && query.contains("externalUser"), "{query}");
            assert!(!query.contains("user { name"), "a display name is never asked for");
            assert_eq!(req["variables"]["team"], "Cityloom");
            assert_eq!(req["variables"]["states"], json!(["Todo", "In Progress"]));
            assert_eq!(req["variables"]["done"], "Done");
            assert_eq!(req["variables"]["since"], "2026-11-25T10:00:00Z", "seven days before the pass, as a Linear time");
            assert!(query.contains("team: { name: { eq: $team } }") && query.contains("updatedAt: { gte: $since }"), "{query}");
            assert!(!query.contains("$project"), "issues are read by team, not by project");
            match req["variables"]["after"].as_str() {
                None => (200, include_str!("../../tests/fixtures/linear_issues_page1.json").to_string()),
                Some("cursor-1") => (200, include_str!("../../tests/fixtures/linear_issues_page2.json").to_string()),
                other => panic!("unexpected cursor {other:?}"),
            }
        });
        let issues = client(url).work_items_for_team("Cityloom", &["Todo".into(), "In Progress".into()], "Done", SINCE).unwrap();
        let ids: Vec<&str> = issues.iter().map(|i| i.key.identifier.as_str()).collect();
        assert_eq!(ids, ["CLM-12", "CLM-13"]);
        assert_eq!(issues[0].key.repo, "o/r");
        assert_eq!(issues[0].labels, ["feasible"]);
        assert_eq!(issues[0].project_id.as_deref(), Some("proj-1"));
        assert_eq!(issues[1].project_id, None);
        assert_eq!(issues[0].branch, "alex/clm-12-show-the-bus-stops");
        assert_eq!(issues[0].comments.len(), 2);
        assert_eq!(issues[0].comments[0].created_at, 1_796_120_430_000);
        assert_eq!(issues[0].comments[1].created_at, 1_796_120_700_500, "milliseconds are kept");
        assert_eq!(issues[0].comments[0].author, "user-1", "the author is the Linear user id");
        assert_eq!(issues[0].comments[1].author, "", "no user: no author");
    }

    #[test]
    fn list_team_issues_follows_every_page() {
        let url = serve(|auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            let query = req["query"].as_str().unwrap();
            assert!(query.contains("team: { name: { eq: $team } }"), "{query}");
            assert!(!query.contains("state: { name"), "no state filter: every state is read: {query}");
            assert!(query.contains("includeArchived: true"), "archived issues keep their titles in the duplicate check: {query}");
            assert_eq!(req["variables"]["team"], "Cityloom");
            let node = |id: &str| json!({"identifier": id, "title": format!("t {id}"), "state": {"name": "Todo"}, "project": null});
            let (nodes, next) = match req["variables"]["after"].as_str() {
                None => (vec![node("CLM-1"), node("CLM-2")], Some("c1")),
                Some("c1") => (vec![node("CLM-3")], Some("c2")),
                Some("c2") => (vec![node("CLM-4")], None),
                other => panic!("unexpected cursor {other:?}"),
            };
            let info = match next {
                Some(c) => json!({"hasNextPage": true, "endCursor": c}),
                None => json!({"hasNextPage": false, "endCursor": null}),
            };
            (200, json!({"data": {"issues": {"nodes": nodes, "pageInfo": info}}}).to_string())
        });
        let issues = client(url).list_team_work_items("Cityloom").unwrap();
        let ids: Vec<&str> = issues.iter().map(|i| i.identifier.as_str()).collect();
        assert_eq!(ids, ["CLM-1", "CLM-2", "CLM-3", "CLM-4"]);
    }

    #[test]
    fn list_team_issues_returns_issues_of_every_state_and_their_project() {
        let url = serve(|_, _| {
            let body = json!({"data": {"issues": {"nodes": [
                {"identifier": "CLM-1", "title": "A", "state": {"name": "Canceled"}, "project": {"name": "Maps"}},
                {"identifier": "CLM-2", "title": "B", "state": {"name": "Proposed"}, "project": null}
            ], "pageInfo": {"hasNextPage": false, "endCursor": null}}}});
            (200, body.to_string())
        });
        let issues = client(url).list_team_work_items("Cityloom").unwrap();
        assert_eq!(
            issues,
            [
                TeamIssue { identifier: "CLM-1".into(), title: "A".into(), state: "Canceled".into(), project: Some("Maps".into()) },
                TeamIssue { identifier: "CLM-2".into(), title: "B".into(), state: "Proposed".into(), project: None },
            ]
        );
    }

    fn facts_page(nodes: Value) -> (u16, String) {
        (200, json!({"data": {"issues": {"nodes": nodes, "pageInfo": {"hasNextPage": false, "endCursor": null}}}}).to_string())
    }

    #[test]
    fn team_facts_read_creation_completion_cancellation_labels_and_relations_both_ways() {
        use kiln_core::tracker::{TeamFactsLister, TeamWorkItemFacts};
        let url = serve(|_, req| {
            let query = req["query"].as_str().unwrap();
            for part in ["createdAt", "completedAt", "state { type }", "includeArchived: true"] {
                assert!(query.contains(part), "{part}");
            }
            // Linear refuses a query whose worst case (every connection full, each multiplied by its `first`) passes its cap.
            for part in [
                format!("issues(first: {FACTS_PAGE}"),
                format!("labels(first: {FACTS_LABELS}"),
                format!("relations(first: {FACTS_RELATIONS}"),
                format!("inverseRelations(first: {FACTS_RELATIONS}"),
            ] {
                assert!(query.contains(&part), "{part}: {query}");
            }
            facts_page(json!([
                {"identifier": "CLM-1", "createdAt": "2026-12-01T10:00:00.000Z", "completedAt": "2026-12-02T10:00:00.000Z", "state": {"type": "completed"},
                 "labels": {"nodes": [{"name": "Bug"}], "pageInfo": {"hasNextPage": false}},
                 "relations": {"nodes": [{"relatedIssue": {"identifier": "CLM-2"}}], "pageInfo": {"hasNextPage": false}},
                 "inverseRelations": {"nodes": [{"issue": {"identifier": "CLM-3"}}], "pageInfo": {"hasNextPage": false}}},
                {"identifier": "CLM-2", "createdAt": "2026-12-01T10:00:00.000Z", "completedAt": null, "state": {"type": "canceled"}, "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
                 "relations": {"nodes": [], "pageInfo": {"hasNextPage": false}}, "inverseRelations": {"nodes": [], "pageInfo": {"hasNextPage": false}}}
            ]))
        });
        let got = client(url).list_team_facts("Cityloom").unwrap();
        assert_eq!(
            got,
            [
                TeamWorkItemFacts {
                    identifier: "CLM-1".into(),
                    created_at: 1_796_119_200_000,
                    completed_at: Some(1_796_205_600_000),
                    cancelled: false,
                    labels: vec!["Bug".into()],
                    related_to: vec!["CLM-2".into(), "CLM-3".into()],
                },
                TeamWorkItemFacts {
                    identifier: "CLM-2".into(),
                    created_at: 1_796_119_200_000,
                    completed_at: None,
                    cancelled: true,
                    labels: vec![],
                    related_to: vec![]
                },
            ]
        );
    }

    #[test]
    fn the_facts_query_stays_well_under_linears_complexity_cap() {
        // A node costs 1; a connection costs its `first` times what each of its nodes costs.
        let per_issue = 1 + FACTS_LABELS + 2 * FACTS_RELATIONS * (1 + 1) + 1;
        assert!(FACTS_PAGE * per_issue < 5_000, "{}", FACTS_PAGE * per_issue);
    }

    #[test]
    fn team_facts_fail_when_a_work_item_has_more_labels_than_a_page() {
        use kiln_core::tracker::TeamFactsLister;
        let url = serve(|_, _| {
            facts_page(json!([{"identifier": "CLM-1", "createdAt": "2026-12-01T10:00:00.000Z", "completedAt": null, "state": {"type": "started"},
                "labels": {"nodes": [], "pageInfo": {"hasNextPage": true}},
                "relations": {"nodes": [], "pageInfo": {"hasNextPage": false}}, "inverseRelations": {"nodes": [], "pageInfo": {"hasNextPage": false}}}]))
        });
        assert!(matches!(client(url).list_team_facts("Cityloom"), Err(SourceError::Malformed(m)) if m.contains("labels")));
    }

    #[test]
    fn a_rate_limited_answer_is_a_429_whatever_status_linear_gave_it() {
        let url = serve(|_, _| (400, json!({"errors": [{"message": "Rate limit exceeded", "extensions": {"code": "RATELIMITED"}}]}).to_string()));
        assert_eq!(client(url).viewer_id().unwrap_err(), SourceError::Status(429));
        let url = serve(|_, _| (400, json!({"errors": [{"message": "bad query"}]}).to_string()));
        assert_eq!(client(url).viewer_id().unwrap_err(), SourceError::Status(400));
        let url = serve(|_, _| (200, json!({"errors": [{"message": "Rate limit exceeded", "extensions": {"code": "RATELIMITED"}}]}).to_string()));
        assert_eq!(client(url).viewer_id().unwrap_err(), SourceError::Status(429));
    }

    #[test]
    fn team_facts_fail_when_a_work_item_has_more_relations_than_a_page() {
        use kiln_core::tracker::TeamFactsLister;
        let url = serve(|_, _| {
            facts_page(
                json!([{"identifier": "CLM-1", "createdAt": "2026-12-01T10:00:00.000Z", "completedAt": null, "state": {"type": "started"}, "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
                "relations": {"nodes": [], "pageInfo": {"hasNextPage": true}}, "inverseRelations": {"nodes": [], "pageInfo": {"hasNextPage": false}}}]),
            )
        });
        assert!(matches!(client(url).list_team_facts("Cityloom"), Err(SourceError::Malformed(_))));
    }

    #[test]
    fn a_team_issue_without_a_title_or_state_is_an_error_not_skipped() {
        let url = serve(|_, _| {
            let body = json!({"data": {"issues": {"nodes": [{"identifier": "CLM-1", "state": {"name": "Todo"}, "project": null}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}}}});
            (200, body.to_string())
        });
        assert!(matches!(client(url).list_team_work_items("Cityloom"), Err(SourceError::Malformed(_))));
    }

    fn queue_node(id: &str, status: &str, relations: Value, children: Value) -> Value {
        json!({"identifier": id, "title": format!("title {id}"), "priority": 2, "createdAt": "2026-12-01T10:00:00.000Z",
               "branchName": format!("alex/{}", id.to_lowercase()), "state": {"name": status}, "labels": {"nodes": [{"name": "P-high"}, {"name": "x"}]},
               "children": {"nodes": children}, "inverseRelations": {"nodes": relations, "pageInfo": {"hasNextPage": false}}})
    }

    fn page(nodes: Vec<Value>, next: Option<&str>) -> String {
        json!({"data": {"issues": {"nodes": nodes, "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}}}}).to_string()
    }

    #[test]
    fn candidates_read_priority_labels_children_and_blockers_from_the_graphql_shape() {
        let url = serve(|auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            let query = req["query"].as_str().unwrap();
            for field in ["priority", "createdAt", "branchName", "state { name }", "children", "inverseRelations", "state { type }"] {
                assert!(query.contains(field), "{field} in {query}");
            }
            assert!(query.contains("state: { name: { eq: $state } }"), "{query}");
            assert_eq!(req["variables"]["team"], "Cityloom");
            assert_eq!(req["variables"]["state"], "Todo");
            let blockers = json!([
                {"type": "blocks", "issue": {"identifier": "CLM-30", "state": {"type": "started"}}},
                {"type": "blocks", "issue": {"identifier": "CLM-29", "state": {"type": "completed"}}},
                {"type": "related", "issue": {"identifier": "CLM-28", "state": {"type": "started"}}},
            ]);
            (200, page(vec![queue_node("CLM-31", "Todo", blockers, json!([{"id": "c1"}])), queue_node("CLM-32", "Backlog", json!([]), json!([]))], None))
        });
        let got = client(url).candidates("Cityloom", "Todo").unwrap();
        assert_eq!(got.len(), 2);
        let c = &got[0];
        assert_eq!((c.identifier.as_str(), c.title.as_str(), c.branch.as_str(), c.status.as_str()), ("CLM-31", "title CLM-31", "alex/clm-31", "Todo"));
        assert_eq!(c.priority, 2);
        assert_eq!(c.labels, ["P-high", "x"]);
        assert_eq!(c.created_at, 1_796_119_200_000);
        assert!(c.has_sub_issues);
        assert_eq!(c.open_blockers, ["CLM-30"], "completed and non-blocking relations are not open blockers");
        assert!(!c.unreadable_blocker);
        assert_eq!(got[1].status, "Backlog", "the status is as Linear returns it");
        assert!(!got[1].has_sub_issues && got[1].open_blockers.is_empty());
    }

    #[test]
    fn the_queue_reads_the_project_of_candidates_and_working_issues() {
        let mut with = queue_node("CLM-31", "Todo", json!([]), json!([]));
        with["project"] = json!({"id": "proj-1"});
        let mut none = queue_node("CLM-32", "Todo", json!([]), json!([]));
        none["project"] = json!(null);
        let url = serve(move |_, req| {
            assert!(req["query"].as_str().unwrap().contains("project { id }"), "{}", req["query"]);
            (200, page(vec![with.clone(), none.clone(), queue_node("CLM-33", "Todo", json!([]), json!([]))], None))
        });
        let got = client(url.clone()).candidates("Cityloom", "Todo").unwrap();
        assert_eq!([got[0].project_id.as_deref(), got[1].project_id.as_deref(), got[2].project_id.as_deref()], [Some("proj-1"), None, None]);
        let working = client(url).working_items("Cityloom", "In Progress").unwrap();
        assert_eq!(working[0].project_id.as_deref(), Some("proj-1"));
    }

    #[test]
    fn a_blocker_without_a_state_type_is_unreadable() {
        let relations = json!([{"type": "blocks", "issue": {"identifier": "CLM-30", "state": {}}}]);
        let url = serve(move |_, _| (200, page(vec![queue_node("CLM-31", "Todo", relations.clone(), json!([]))], None)));
        let c = client(url).candidates("Cityloom", "Todo").unwrap().remove(0);
        assert!(c.unreadable_blocker);
        assert!(c.open_blockers.is_empty());
        let relations = json!([{"type": "blocks", "issue": null}]);
        let url = serve(move |_, _| (200, page(vec![queue_node("CLM-31", "Todo", relations.clone(), json!([]))], None)));
        assert!(client(url).candidates("Cityloom", "Todo").unwrap()[0].unreadable_blocker);
    }

    #[test]
    fn more_relations_than_one_page_are_unreadable() {
        let mut node = queue_node("CLM-31", "Todo", json!([]), json!([]));
        node["inverseRelations"]["pageInfo"]["hasNextPage"] = json!(true);
        let url = serve(move |_, _| (200, page(vec![node.clone()], None)));
        assert!(client(url).candidates("Cityloom", "Todo").unwrap()[0].unreadable_blocker);
    }

    #[test]
    fn queue_issues_are_paged_to_the_end() {
        let url = serve(|_, req| match req["variables"]["after"].as_str() {
            None => (200, page(vec![queue_node("CLM-1", "Todo", json!([]), json!([]))], Some("k1"))),
            Some("k1") => (200, page(vec![queue_node("CLM-2", "Todo", json!([]), json!([]))], None)),
            other => panic!("unexpected cursor {other:?}"),
        });
        let ids: Vec<String> = client(url).candidates("Cityloom", "Todo").unwrap().into_iter().map(|c| c.identifier).collect();
        assert_eq!(ids, ["CLM-1", "CLM-2"]);
    }

    #[test]
    fn working_issues_carry_their_branch_and_labels() {
        let url = serve(|_, req| {
            assert_eq!(req["variables"]["state"], "In Progress");
            let node = json!({"identifier": "CLM-5", "branchName": "alex/clm-5", "labels": {"nodes": [{"name": "S-blocked"}]}});
            (200, page(vec![node], None))
        });
        let got = client(url).working_items("Cityloom", "In Progress").unwrap();
        assert_eq!(got, [WorkingIssue { identifier: "CLM-5".into(), branch: "alex/clm-5".into(), labels: vec!["S-blocked".into()], project_id: None }]);
    }

    #[test]
    fn a_queue_page_without_its_fields_is_an_error() {
        let url = serve(|_, _| (200, page(vec![json!({"identifier": "CLM-1"})], None)));
        assert!(client(url).candidates("Cityloom", "Todo").is_err());
    }

    #[test]
    fn the_viewer_is_the_user_the_key_belongs_to() {
        let url = serve(|auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            assert!(req["query"].as_str().unwrap().contains("viewer"));
            (200, json!({"data": {"viewer": {"id": "u-9"}}}).to_string())
        });
        assert_eq!(client(url).viewer_id().unwrap(), "u-9");
        let url = serve(|_, _| (200, json!({"data": {"viewer": null}}).to_string()));
        assert!(client(url).viewer_id().is_err());
    }

    #[test]
    fn the_author_is_the_user_id_never_the_name_and_bots_have_none() {
        let page = |comment: Value| json!({"nodes": [comment], "pageInfo": {"hasNextPage": false, "endCursor": null}});
        let author = |extra: Value| {
            let mut c = json!({"id": "c", "body": "b", "createdAt": "2026-12-01T10:00:00.000Z"});
            c.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            comments_of(&page(c)).unwrap()[0].author.clone()
        };
        assert_eq!(author(json!({"user": {"id": "u-7", "name": "Alex"}})), "u-7");
        assert_eq!(author(json!({"user": {"id": "u-7"}, "botActor": null, "externalUser": null})), "u-7");
        assert_eq!(author(json!({"user": {"id": "u-7"}, "botActor": {"id": "bot"}})), "", "an integration's comment never counts");
        assert_eq!(author(json!({"user": {"id": "u-7"}, "externalUser": {"id": "ext"}})), "", "a synced comment never counts");
        assert_eq!(author(json!({"user": null, "externalUser": {"id": "ext"}})), "");
        assert_eq!(author(json!({"user": null})), "");
    }

    #[test]
    fn an_issue_with_more_than_one_page_of_comments_is_read_whole() {
        // 120 comments: pages of 50, 50 and 20.
        let url = serve(|_, req| {
            let vars = &req["variables"];
            let page = |from: usize, to: usize, next: Option<&str>| json!({"nodes": (from..to).map(comment).collect::<Vec<_>>(), "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}});
            let answer = if vars["id"].is_null() {
                let node = json!({"id": "id-1", "identifier": "CLM-1", "title": "t", "state": {"name": "Todo"}, "labels": {"nodes": []},
                    "project": {"id": "proj-1"}, "branchName": "b", "comments": page(0, 50, Some("k1"))});
                json!({"data": {"issues": {"nodes": [node], "pageInfo": {"hasNextPage": false, "endCursor": null}}}})
            } else {
                assert_eq!(vars["id"], "id-1");
                let comments = match vars["after"].as_str() {
                    Some("k1") => page(50, 100, Some("k2")),
                    Some("k2") => page(100, 120, None),
                    other => panic!("unexpected cursor {other:?}"),
                };
                json!({"data": {"issue": {"comments": comments}}})
            };
            (200, answer.to_string())
        });
        let issues = client(url).work_items_for_team("Cityloom", &["Todo".into()], "Done", SINCE).unwrap();
        let bodies: Vec<String> = issues[0].comments.iter().map(|c| c.body.clone()).collect();
        assert_eq!(bodies.len(), 120);
        assert_eq!(bodies[0], "comment 0");
        assert_eq!(bodies[119], "comment 119");
    }

    #[test]
    fn the_token_never_appears_in_an_error_or_debug_output() {
        let url = serve(|_, _| (401, r#"{"errors":[{"message":"Authentication required"}]}"#.to_string()));
        let c = client(url);
        let error = c.work_items_for_team("Cityloom", &[], "Done", SINCE).unwrap_err();
        assert_eq!(error, SourceError::Status(401));
        assert!(!error.to_string().contains("lin_api_SECRET"));
        assert!(!format!("{error:?}").contains("lin_api_SECRET"));
        assert!(!format!("{c:?}").contains("lin_api_SECRET"));
    }

    fn stuck_issues_page() -> String {
        json!({"data": {"issues": {"nodes": [], "pageInfo": {"hasNextPage": true, "endCursor": "same"}}}}).to_string()
    }

    #[test]
    fn a_repeated_cursor_on_issues_is_an_error_not_a_loop() {
        let url = serve(|_, _| (200, stuck_issues_page()));
        assert!(matches!(client(url).work_items_for_team("Cityloom", &[], "Done", SINCE), Err(SourceError::Malformed(m)) if m.contains("cursor")));
    }

    #[test]
    fn a_repeated_cursor_on_comments_is_an_error_not_a_loop() {
        let url = serve(|_, req| {
            let comments = json!({"nodes": [], "pageInfo": {"hasNextPage": true, "endCursor": "same"}});
            let answer = if req["variables"]["id"].is_null() {
                let node = json!({"id": "id-1", "identifier": "CLM-1", "title": "t", "state": {"name": "Todo"}, "labels": {"nodes": []},
                    "project": null, "branchName": "b", "comments": comments});
                json!({"data": {"issues": {"nodes": [node], "pageInfo": {"hasNextPage": false, "endCursor": null}}}})
            } else {
                json!({"data": {"issue": {"comments": comments}}})
            };
            (200, answer.to_string())
        });
        assert!(matches!(client(url).work_items_for_team("Cityloom", &[], "Done", SINCE), Err(SourceError::Malformed(m)) if m.contains("cursor")));
    }

    #[test]
    fn a_cursor_that_always_advances_stops_at_the_page_cap() {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let url = serve(move |_, _| {
            let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (200, json!({"data": {"issues": {"nodes": [], "pageInfo": {"hasNextPage": true, "endCursor": format!("c{n}")}}}}).to_string())
        });
        assert!(matches!(client(url).work_items_for_team("Cityloom", &[], "Done", SINCE), Err(SourceError::Malformed(m)) if m.contains("pages")));
    }

    #[test]
    fn a_has_next_page_that_is_not_a_boolean_is_an_error() {
        let page = json!({"nodes": [], "pageInfo": {"hasNextPage": "yes", "endCursor": "x"}});
        assert!(matches!(next_cursor(&page, None, 1), Err(SourceError::Malformed(_))));
    }

    #[test]
    fn times_are_read_as_epoch_milliseconds() {
        assert_eq!(parse_time("1970-01-01T00:00:00.000Z").unwrap(), 0);
        assert_eq!(parse_time("2024-02-29T12:00:01Z").unwrap(), 1_709_208_001_000);
        assert_eq!(parse_time("2024-02-29T12:00:01.7Z").unwrap(), 1_709_208_001_700, "a short fraction is a fraction");
        assert_eq!(parse_time("2024-02-29T12:00:01.123456Z").unwrap(), 1_709_208_001_123, "finer than a millisecond is dropped");
        assert!(parse_time("yesterday").is_err());
    }

    #[test]
    fn two_records_a_millisecond_apart_order_by_time_not_by_comment_id() {
        let at = |id: &str, t: &str| json!({"id": id, "body": "b", "createdAt": t, "user": {"id": "u"}});
        // The later one has the smaller id, so only the milliseconds can order them.
        let page = json!({"nodes": [at("z", "2026-12-01T10:00:00.001Z"), at("a", "2026-12-01T10:00:00.002Z")]});
        let comments = comments_of(&page).unwrap();
        assert_eq!(comments[1].created_at - comments[0].created_at, 1);
    }

    #[test]
    fn a_time_is_formatted_for_a_linear_filter() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_time(SINCE), "2026-11-25T10:00:00Z");
    }

    fn text_node(n: usize, labels: &[&str], comments: Value) -> Value {
        json!({"id": format!("id-{n}"), "identifier": format!("CLM-{n}"), "title": format!("Title {n}"), "description": format!("Description {n}"),
            "labels": {"nodes": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()}, "comments": comments})
    }

    fn one_page(comments: Vec<Value>) -> Value {
        json!({"nodes": comments, "pageInfo": {"hasNextPage": false, "endCursor": null}})
    }

    #[test]
    fn one_issue_is_read_by_identifier_with_description_labels_and_every_comment() {
        let url = serve(|auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            let query = req["query"].as_str().unwrap();
            assert!(query.trim_start().starts_with("query") && !query.contains("mutation"), "{query}");
            let vars = &req["variables"];
            assert!(vars["after"].is_null() == (query.contains("description") && query.contains("labels")), "{query}");
            assert!(query.contains("user { id }"), "{query}");
            let page = |from: usize, to: usize, next: Option<&str>| json!({"nodes": (from..to).map(comment).collect::<Vec<_>>(), "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}});
            let answer = if vars["after"].is_null() {
                assert_eq!(vars["id"], "CLM-7");
                json!({"data": {"issue": text_node(7, &["bug", "S-feasible"], page(0, 50, Some("k1")))}})
            } else {
                assert_eq!((vars["id"].as_str(), vars["after"].as_str()), (Some("id-7"), Some("k1")));
                json!({"data": {"issue": {"comments": page(50, 60, None)}}})
            };
            (200, answer.to_string())
        });
        let issue = client(url).work_item("CLM-7").unwrap();
        assert_eq!((issue.identifier.as_str(), issue.title.as_str(), issue.description.as_str()), ("CLM-7", "Title 7", "Description 7"));
        assert_eq!(issue.labels, ["bug", "S-feasible"]);
        assert_eq!(issue.comments.len(), 60);
        assert_eq!(issue.comments[59].body, "comment 59");
    }

    #[test]
    fn an_issue_is_read_with_its_state_and_asked_for_it() {
        let url = serve(|_, req| {
            let query = req["query"].as_str().unwrap();
            assert!(query.contains("state { name }"), "{query}");
            let mut node = text_node(7, &[], one_page(vec![]));
            node["state"] = json!({"name": "Done"});
            (200, json!({"data": {"issue": node}}).to_string())
        });
        assert_eq!(client(url).work_item("CLM-7").unwrap().state, "Done");
        let url = serve(|_, _| (200, json!({"data": {"issue": text_node(7, &[], one_page(vec![]))}}).to_string()));
        assert_eq!(client(url).work_item("CLM-7").unwrap().state, "", "an answer with no state reads as an unknown one");
    }

    #[test]
    fn an_issue_with_no_description_has_an_empty_one_and_an_unknown_issue_is_an_error() {
        let url = serve(|_, _| {
            let mut node = text_node(7, &[], one_page(vec![]));
            node["description"] = Value::Null;
            (200, json!({"data": {"issue": node}}).to_string())
        });
        assert_eq!(client(url).work_item("CLM-7").unwrap().description, "");
        let url = serve(|_, _| (200, json!({"data": {"issue": null}}).to_string()));
        assert!(matches!(client(url).work_item("CLM-404"), Err(SourceError::Malformed(m)) if m.contains("CLM-404")));
    }

    #[test]
    fn recent_issues_with_the_labels_are_paged_and_cut_at_the_limit() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let url = serve(move |_, req| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let query = req["query"].as_str().unwrap();
            assert!(query.trim_start().starts_with("query") && !query.contains("mutation"), "{query}");
            assert!(
                query.contains("orderBy: createdAt") && query.contains("labels: { name: { in: $labels } }") && query.contains("team: { name: { eq: $team } }"),
                "{query}"
            );
            let vars = &req["variables"];
            assert_eq!((vars["team"].as_str(), &vars["labels"]), (Some("Cityloom"), &json!(["a", "b", "c"])));
            let page = |from: usize, next: Option<&str>| {
                let nodes: Vec<Value> = (from..from + 2).map(|n| text_node(n, &["a"], one_page(vec![comment(n)]))).collect();
                json!({"data": {"issues": {"nodes": nodes, "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}}}})
            };
            let answer = match vars["after"].as_str() {
                None => page(10, Some("p1")),
                Some("p1") => page(8, Some("p2")),
                other => panic!("a third page was asked for ({other:?}): the limit was reached"),
            };
            (200, answer.to_string())
        });
        let issues = client(url).recent_with_labels("Cityloom", &["a".into(), "b".into(), "c".into()], 3).unwrap();
        let ids: Vec<&str> = issues.iter().map(|i| i.identifier.as_str()).collect();
        assert_eq!(ids, ["CLM-10", "CLM-11", "CLM-8"]);
        assert_eq!(issues[0].comments.len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_limit_of_zero_asks_for_nothing() {
        let url = serve(|_, _| panic!("no request is made for a limit of 0"));
        assert!(client(url).recent_with_labels("Cityloom", &["a".into()], 0).unwrap().is_empty());
    }
}
