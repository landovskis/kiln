//! Kiln's write path to Linear: comments, states and labels.

use kiln_core::claude::redact;
use serde_json::{Value, json};

use crate::linear::LinearClient;
use crate::shared::source::SourceError;
use kiln_core::tracker::{FixFiled, WorkItemRequest};
pub use kiln_core::tracker::{ProposalWriter, WorkItemCreator as IssueCreator, WorkItemWriter as IssueWriter};

/// A list of `{ id name }` nodes; `hasNextPage` is asked so a cut list is seen.
const LIST: &str = "{ nodes { id name } pageInfo { hasNextPage } }";

pub(super) const COMMENT: &str = "mutation($issueId: String!, $body: String!) { commentCreate(input: { issueId: $issueId, body: $body }) { success } }";
const UPDATE: &str = "mutation($id: String!, $input: IssueUpdateInput!) { issueUpdate(id: $id, input: $input) { success } }";

type Named<'a> = Vec<(&'a str, &'a str)>;

/// The (id, name) of each node of a list, an error naming the list when it is
/// missing, has a node without an id or a name, or has more pages than were read.
fn named<'a>(data: &'a Value, pointer: &str) -> Result<Named<'a>, SourceError> {
    let bad = |why: &str| SourceError::Malformed(format!("{pointer}: {why}"));
    let list = data.pointer(pointer).ok_or_else(|| bad("missing"))?;
    if list.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool).ok_or_else(|| bad("no pageInfo.hasNextPage"))? {
        return Err(bad("has more entries than were read"));
    }
    let nodes = list.get("nodes").and_then(Value::as_array).ok_or_else(|| bad("no nodes"))?;
    nodes
        .iter()
        .map(|n| match (n.get("id").and_then(Value::as_str), n.get("name").and_then(Value::as_str)) {
            (Some(id), Some(name)) => Ok((id, name)),
            _ => Err(bad("a node without an id or a name")),
        })
        .collect()
}

/// The one entry of that name; none is `Ok(None)`, several are an error naming it.
fn by_name<'a>(entries: &Named<'a>, name: &str, what: &str) -> Result<Option<&'a str>, SourceError> {
    let mut ids: Vec<&str> = entries.iter().filter(|(_, n)| *n == name).map(|(id, _)| *id).collect();
    ids.dedup();
    match ids.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(id)),
        _ => Err(SourceError::Malformed(format!("more than one {what} named {name:?}"))),
    }
}

impl LinearClient {
    /// The issue found by identifier, with `fields` of it, and `extra` beside it.
    pub(super) fn lookup(&self, identifier: &str, fields: &str, extra: &str) -> Result<Value, SourceError> {
        let data = self.query(&format!("query($id: String!) {{ issue(id: $id) {{ id {fields} }} {extra} }}"), json!({ "id": identifier }))?;
        if data.pointer("/issue/id").and_then(Value::as_str).is_none() {
            return Err(SourceError::Malformed(format!("no issue {identifier}")));
        }
        Ok(data)
    }

    pub(super) fn issue_id(data: &Value) -> &str {
        data.pointer("/issue/id").and_then(Value::as_str).unwrap_or_default()
    }

    /// Sends a mutation; only its own field, `field`, answering `success: true` is accepted.
    pub(super) fn mutate(&self, query: &str, variables: Value, field: &str) -> Result<(), SourceError> {
        let data = self.query(query, variables)?;
        match data.pointer(&format!("/{field}/success")).and_then(Value::as_bool) {
            Some(true) => Ok(()),
            Some(false) => Err(SourceError::Malformed(format!("{field} was refused"))),
            None => Err(SourceError::Malformed(format!("no {field} in the answer"))),
        }
    }

    pub(super) fn update(&self, data: &Value, input: Value) -> Result<(), SourceError> {
        self.mutate(UPDATE, json!({ "id": LinearClient::issue_id(data), "input": input }), "issueUpdate")
    }

    /// The issue's labels, and the id of the label of that name: the issue's
    /// team's own label wins over a workspace label of the same name.
    fn labels(&self, identifier: &str, label: &str) -> Result<(Value, Option<String>), SourceError> {
        let fields = format!("labels(first: 250) {LIST} team {{ labels(first: 250) {LIST} }}");
        let extra = format!("issueLabels(first: 250, filter: {{ team: {{ null: true }} }}) {LIST}");
        let data = self.lookup(identifier, &fields, &extra)?;
        let team = named(&data, "/issue/team/labels")?;
        let workspace = named(&data, "/issueLabels")?;
        named(&data, "/issue/labels")?;
        let id = match by_name(&team, label, "team label")? {
            Some(id) => Some(id),
            None => by_name(&workspace, label, "workspace label")?,
        };
        let id = id.map(str::to_string);
        Ok((data, id))
    }
}

impl IssueWriter for LinearClient {
    fn post_comment(&self, identifier: &str, body: &str) -> Result<(), SourceError> {
        let data = self.lookup(identifier, "", "")?;
        self.mutate(COMMENT, json!({ "issueId": LinearClient::issue_id(&data), "body": body }), "commentCreate")
    }

    fn set_state(&self, identifier: &str, state: &str) -> Result<(), SourceError> {
        let data = self.lookup(identifier, &format!("team {{ states(first: 250) {LIST} }}"), "")?;
        let states = named(&data, "/issue/team/states")?;
        let id = by_name(&states, state, "state")?.ok_or_else(|| SourceError::Malformed(format!("no state named {state:?}")))?;
        self.update(&data, json!({ "stateId": id }))
    }

    fn add_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
        let (data, id) = self.labels(identifier, label)?;
        let id = id.ok_or_else(|| SourceError::Malformed(format!("no label named {label:?}")))?;
        if named(&data, "/issue/labels")?.iter().any(|(held, _)| *held == id) {
            return Ok(());
        }
        self.update(&data, json!({ "addedLabelIds": [id] }))
    }

    fn remove_label(&self, identifier: &str, label: &str) -> Result<(), SourceError> {
        let (data, _) = self.labels(identifier, label)?;
        let held = named(&data, "/issue/labels")?;
        let Some(id) = by_name(&held, label, "label on the issue")? else {
            return Ok(());
        };
        self.update(&data, json!({ "removedLabelIds": [id] }))
    }
}

/// The longest title and description filed, in characters.
const MAX_TITLE: usize = 200;
const MAX_DESCRIPTION: usize = 20_000;
const CUT: &str = "\n\n[cut: too long]";
const RELATED: &str = "related";

const TEAM_FOR_BUG: &str = "query TeamForBug($id: String!, $team: String!) { issue(id: $id) { id } \
     teams(first: 2, filter: { name: { eq: $team } }) { nodes { id name states(first: 250) { nodes { id name } pageInfo { hasNextPage } } } pageInfo { hasNextPage } } }";
const TEAM_STATES: &str = "query TeamStates($team: String!) { \
     teams(first: 2, filter: { name: { eq: $team } }) { nodes { id name states(first: 250) { nodes { id name } pageInfo { hasNextPage } } } pageInfo { hasNextPage } } }";
const CREATE_BUG: &str = "mutation CreateBug($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { id identifier } } }";
const ISSUE_ID: &str = "query IssueId($id: String!) { issue(id: $id) { id } }";
const RELATE_BUG: &str = "mutation RelateBug($input: IssueRelationCreateInput!) { issueRelationCreate(input: $input) { success } }";
/// Relations and candidates are read this many to a page, and no more than `MAX_BUG_PAGES` pages of each.
const BUG_PAGE: u32 = 50;
const MAX_BUG_PAGES: usize = 10;
/// A filing whose relation failed is found again within this window (an ISO duration, as Linear reads it).
const ORPHAN_WINDOW: &str = "-P7D";
const ORPHAN_BUG: &str = "query OrphanBug($team: ID!, $states: [String!]!, $creator: ID!, $title: String!, $since: DateTimeOrDuration!, $after: String) { \
     issues(first: 50, after: $after, filter: { team: { id: { eq: $team } }, state: { name: { in: $states } }, creator: { id: { eq: $creator } }, \
       title: { eq: $title }, createdAt: { gte: $since } }) { \
       nodes { id identifier title creator { id } state { name } team { id } relations(first: 1) { nodes { id } } inverseRelations(first: 1) { nodes { id } } } \
       pageInfo { hasNextPage endCursor } } }";

/// The query for one direction of the source issue's relations, each with the issue on its far side.
fn bug_relations(op: &str, list: &str, side: &str) -> String {
    format!(
        "query {op}($id: String!, $after: String) {{ issue(id: $id) {{ id team {{ id }} {list}(first: {BUG_PAGE}, after: $after) {{ \
         nodes {{ type {side} {{ id identifier title creator {{ id }} }} }} pageInfo {{ hasNextPage endCursor }} }} }} }}"
    )
}

/// The team, the source issue and the Triage state a bug is filed with: resolved once, so the
/// search for an earlier filing looks in the very team the filing is made in.
struct Target {
    source_id: String,
    team_id: String,
    /// The state the work item is filed in: Triage for a bug, the intake state for a fix.
    state_id: String,
}

/// The bug Kiln filed earlier, and whether it hangs off the source issue yet.
#[allow(dead_code)] // read by `file_bug_once` alone, which the pass does not call (see there)
struct Filed {
    id: String,
    identifier: String,
    source_id: String,
    related: bool,
}

fn text_at<'a>(node: &'a Value, pointer: &str) -> Result<&'a str, SourceError> {
    node.pointer(pointer).and_then(Value::as_str).ok_or_else(|| SourceError::Malformed(format!("{pointer}: missing")))
}

/// A title as filed: secrets redacted, one line, cut to its limit, never empty.
fn bug_title(title: &str, secret: &str) -> Result<String, SourceError> {
    let redacted = redact(title, &[secret.to_string()]);
    let one_line: String = redacted.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let words: Vec<&str> = one_line.split_whitespace().collect();
    let cut: String = words.join(" ").chars().take(MAX_TITLE).collect();
    let cut = cut.trim_end().to_string();
    if cut.is_empty() {
        return Err(SourceError::Malformed("a bug needs a title".to_string()));
    }
    Ok(cut)
}

/// A description as filed: secrets redacted, cut to its limit.
fn bug_description(text: &str, secret: &str) -> String {
    let redacted = redact(text, &[secret.to_string()]);
    if redacted.chars().count() <= MAX_DESCRIPTION {
        return redacted;
    }
    let keep = MAX_DESCRIPTION - CUT.chars().count();
    redacted.chars().take(keep).chain(CUT.chars()).collect()
}

impl LinearClient {
    /// Reads pages of a list until `visit` finds something; more than `MAX_BUG_PAGES` pages is an error.
    fn paged<T>(
        &self,
        query: &str,
        mut vars: Value,
        pointer: &str,
        mut visit: impl FnMut(&Value, &Value) -> Result<Option<T>, SourceError>,
    ) -> Result<Option<T>, SourceError> {
        let mut after: Option<String> = None;
        for pages in 1.. {
            vars["after"] = json!(after);
            let data = self.query(query, vars.clone())?;
            let page = data.pointer(pointer).ok_or_else(|| SourceError::Malformed(format!("{pointer}: missing")))?;
            if let Some(found) = visit(&data, page)? {
                return Ok(Some(found));
            }
            match crate::linear::next_cursor(page, after.as_deref(), pages)? {
                Some(_) if pages >= MAX_BUG_PAGES => {
                    return Err(SourceError::Malformed(format!("{pointer}: more than {MAX_BUG_PAGES} pages")));
                }
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }
        Ok(None)
    }

    /// The earlier filing of that title for the source issue, if any. Only an issue
    /// Kiln's own account created counts. One related to the source counts in any
    /// state and team: it is found among the source's own relations. One that hangs off
    /// no issue at all counts if it is recent, in Triage and in the team (that of
    /// `target`, else the source's): a filing whose relation failed.
    fn filed(&self, related_to: &str, title: &str, target: Option<&Target>) -> Result<Option<Filed>, SourceError> {
        let title = bug_title(title, self.secret())?;
        let creator = self.viewer_id()?;
        let mut source: Option<(String, String)> = None;
        for (op, list, side) in [("BugRelations", "relations", "relatedIssue"), ("BugInverseRelations", "inverseRelations", "issue")] {
            let found = self.paged(&bug_relations(op, list, side), json!({ "id": related_to }), &format!("/issue/{list}"), |data, page| {
                if data.get("issue").is_none_or(Value::is_null) {
                    return Err(SourceError::Malformed(format!("no issue {related_to}")));
                }
                source = Some((text_at(data, "/issue/id")?.to_string(), text_at(data, "/issue/team/id")?.to_string()));
                for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| SourceError::Malformed(format!("{list}: no nodes")))? {
                    if node.get("type").and_then(Value::as_str) != Some(RELATED) {
                        continue;
                    }
                    let bug = format!("/{side}");
                    let far = node.pointer(&bug).ok_or_else(|| SourceError::Malformed(format!("{list}: no {side}")))?;
                    if text_at(far, "/title")? == title && text_at(far, "/creator/id")? == creator {
                        return Ok(Some((text_at(far, "/id")?.to_string(), text_at(far, "/identifier")?.to_string())));
                    }
                }
                Ok(None)
            })?;
            if let Some((id, identifier)) = found {
                let source_id = source.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();
                return Ok(Some(Filed { id, identifier, source_id, related: true }));
            }
        }
        let (source_id, source_team) = source.ok_or_else(|| SourceError::Malformed(format!("no issue {related_to}")))?;
        let (source_id, team_id) = match target {
            Some(t) => (t.source_id.clone(), t.team_id.clone()),
            None => (source_id, source_team),
        };
        let vars = json!({ "team": team_id, "states": self.filed_states(), "creator": creator, "title": title, "since": ORPHAN_WINDOW });
        let found = self.paged(ORPHAN_BUG, vars, "/issues", |_, page| {
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| SourceError::Malformed("issues: no nodes".to_string()))? {
                let empty = |list: &str| -> Result<bool, SourceError> {
                    let nodes = node.pointer(&format!("/{list}/nodes")).and_then(Value::as_array);
                    Ok(nodes.ok_or_else(|| SourceError::Malformed(format!("issues: no {list}")))?.is_empty())
                };
                let ours = text_at(node, "/title")? == title
                    && text_at(node, "/creator/id")? == creator
                    && text_at(node, "/team/id")? == team_id
                    && self.filed_states().contains(&text_at(node, "/state/name")?);
                if ours && empty("relations")? && empty("inverseRelations")? {
                    return Ok(Some((text_at(node, "/id")?.to_string(), text_at(node, "/identifier")?.to_string())));
                }
            }
            Ok(None)
        })?;
        Ok(found.map(|(id, identifier)| Filed { id, identifier, source_id, related: false }))
    }

    /// The source issue, the team of that name and its Triage state.
    fn target(&self, team: &str, related_to: &str) -> Result<Target, SourceError> {
        self.target_in(team, related_to, self.triage_state())
    }

    /// The source issue, the team of that name and its state of that name.
    fn target_in(&self, team: &str, related_to: &str, state: &str) -> Result<Target, SourceError> {
        let data = self.query(TEAM_FOR_BUG, json!({ "id": related_to, "team": team }))?;
        let source_id = data.pointer("/issue/id").and_then(Value::as_str).ok_or_else(|| SourceError::Malformed(format!("no issue {related_to}")))?;
        let teams = data.pointer("/teams").ok_or_else(|| SourceError::Malformed("teams: missing".to_string()))?;
        if teams.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool) != Some(false) {
            return Err(SourceError::Malformed("teams: has more entries than were read".to_string()));
        }
        let [team_node] = teams.get("nodes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() else {
            return Err(SourceError::Malformed(format!("not exactly one team named {team:?}")));
        };
        let states = named(team_node, "/states")?;
        let state_id = by_name(&states, state, "state")?.ok_or_else(|| SourceError::Malformed(format!("no state named {state:?}")))?;
        Ok(Target { source_id: source_id.to_string(), team_id: text_at(team_node, "/id")?.to_string(), state_id: state_id.to_string() })
    }

    /// Creates the work item in the target's state, with the priority if there is one. Returns its id and identifier.
    fn create_issue(&self, target: &Target, project_id: &str, title: &str, description: &str, priority: Option<u8>) -> Result<(String, String), SourceError> {
        let mut input = json!({ "teamId": target.team_id, "stateId": target.state_id, "title": title, "description": description });
        if !project_id.is_empty() {
            input["projectId"] = json!(project_id);
        }
        if let Some(priority) = priority {
            input["priority"] = json!(priority);
        }
        let data = self.query(CREATE_BUG, json!({ "input": input }))?;
        match data.pointer("/issueCreate/success").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => {
                return Err(SourceError::Malformed("issueCreate was refused".to_string()));
            }
            None => {
                return Err(SourceError::Malformed("no issueCreate in the answer".to_string()));
            }
        }
        let issue =
            data.pointer("/issueCreate/issue").filter(|i| !i.is_null()).ok_or_else(|| SourceError::Malformed("issueCreate answered no issue".to_string()))?;
        Ok((text_at(issue, "/id")?.to_string(), text_at(issue, "/identifier")?.to_string()))
    }

    /// Creates the bug in Triage and relates it to the source; `title` and `description` are already clean.
    fn create_in(&self, target: &Target, project_id: &str, title: &str, description: &str, related_to: &str) -> Result<String, SourceError> {
        let (id, identifier) = self.create_issue(target, project_id, title, description, None)?;
        self.relate_bug(&id, &identifier, &target.source_id, related_to, self.triage_state())?;
        Ok(identifier)
    }

    /// The id of the issue of that identifier.
    fn issue_uuid(&self, identifier: &str) -> Result<String, SourceError> {
        let data = self.query(ISSUE_ID, json!({ "id": identifier }))?;
        data.pointer("/issue/id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| SourceError::Malformed(format!("no issue {identifier}")))
    }

    fn relate_bug(&self, bug_id: &str, bug: &str, source_id: &str, related_to: &str, state: &str) -> Result<(), SourceError> {
        let input = json!({ "issueId": bug_id, "relatedIssueId": source_id, "type": RELATED });
        self.mutate(RELATE_BUG, json!({ "input": input }), "issueRelationCreate")
            .map_err(|e| SourceError::Malformed(format!("{bug} is filed in {state} but could not be related to {related_to}: {e}")))
    }

    /// Files the bug unless the source issue already has it; one that is filed but not
    /// yet related only gets its relation. Returns the bug's identifier. The team is
    /// resolved once: the search for an earlier filing and the filing use the same one.
    #[allow(dead_code)] // the pass finds a bug (`find_filed`) and files it (`create_in_triage`) in two steps, with its own record between; this one call is for a caller that has none
    pub fn file_bug_once(&self, team: &str, project_id: &str, title: &str, description: &str, related_to: &str) -> Result<String, SourceError> {
        let title = bug_title(title, self.secret())?;
        let description = bug_description(description, self.secret());
        let target = self.target(team, related_to)?;
        match self.filed(related_to, &title, Some(&target))? {
            Some(Filed { identifier, related: true, .. }) => Ok(identifier),
            Some(Filed { id, identifier, source_id, related: false }) => {
                self.relate_bug(&id, &identifier, &source_id, related_to, self.triage_state())?;
                Ok(identifier)
            }
            None => self.create_in(&target, project_id, &title, &description, related_to),
        }
    }
}

impl LinearClient {
    /// The id of the team of that name and its states.
    fn team_and_states(&self, team: &str) -> Result<(String, Vec<(String, String)>), SourceError> {
        let data = self.query(TEAM_STATES, json!({ "team": team }))?;
        let teams = data.pointer("/teams").ok_or_else(|| SourceError::Malformed("teams: missing".to_string()))?;
        if teams.pointer("/pageInfo/hasNextPage").and_then(Value::as_bool) != Some(false) {
            return Err(SourceError::Malformed("teams: has more entries than were read".to_string()));
        }
        let [team_node] = teams.get("nodes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() else {
            return Err(SourceError::NotFound(format!("there is no team named {team} (names are compared exactly)")));
        };
        let states = named(team_node, "/states")?.into_iter().map(|(id, name)| (id.to_string(), name.to_string())).collect();
        Ok((text_at(team_node, "/id")?.to_string(), states))
    }

    /// Whether the team has a state of that name.
    pub fn state_exists(&self, team: &str, state: &str) -> Result<bool, SourceError> {
        Ok(self.team_and_states(team)?.1.iter().any(|(_, name)| name == state))
    }
}

impl ProposalWriter for LinearClient {
    fn create_proposal(&self, team: &str, title: &str, description: &str, state: &str, project_id: Option<&str>) -> Result<String, SourceError> {
        let title = bug_title(title, self.secret())?;
        let description = bug_description(description, self.secret());
        let (team_id, states) = self.team_and_states(team)?;
        let matching: Vec<&str> = states.iter().filter(|(_, name)| name == state).map(|(id, _)| id.as_str()).collect();
        let [state_id] = matching.as_slice() else {
            return Err(SourceError::Malformed(format!("not exactly one state named {state:?}")));
        };
        let mut input = json!({ "teamId": team_id, "stateId": state_id, "title": title, "description": description });
        if let Some(project) = project_id {
            input["projectId"] = json!(project);
        }
        let data = self.query(CREATE_BUG, json!({ "input": input }))?;
        match data.pointer("/issueCreate/success").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => return Err(SourceError::Malformed("issueCreate was refused".to_string())),
            None => return Err(SourceError::Malformed("no issueCreate in the answer".to_string())),
        }
        let issue =
            data.pointer("/issueCreate/issue").filter(|i| !i.is_null()).ok_or_else(|| SourceError::Malformed("issueCreate answered no issue".to_string()))?;
        Ok(text_at(issue, "/identifier")?.to_string())
    }
}

impl IssueCreator for LinearClient {
    fn create_in_triage(&self, team: &str, project_id: &str, title: &str, description: &str, related_to: &str) -> Result<String, SourceError> {
        let title = bug_title(title, self.secret())?;
        let description = bug_description(description, self.secret());
        let target = self.target(team, related_to)?;
        self.create_in(&target, project_id, &title, &description, related_to)
    }

    fn create_work_item(&self, req: &WorkItemRequest) -> Result<FixFiled, SourceError> {
        let title = bug_title(req.title, self.secret())?;
        let description = bug_description(req.description, self.secret());
        let Some((first, others)) = req.related_to.split_first() else {
            return Err(SourceError::Malformed("a new work item needs one to relate to".to_string()));
        };
        // Everything is resolved before anything is created: an unknown work item files nothing.
        let target = self.target_in(req.team, first, req.state)?;
        let mut sources = vec![(first.as_str(), target.source_id.clone())];
        for other in others {
            sources.push((other.as_str(), self.issue_uuid(other)?));
        }
        let (id, identifier) = self.create_issue(&target, req.project_id, &title, &description, Some(req.priority))?;
        // A relation that fails does not undo the work item: it is answered, so that the caller can record it.
        let unrelated = sources
            .into_iter()
            .filter_map(|(related_to, source_id)| {
                self.relate_bug(&id, &identifier, &source_id, related_to, req.state).err().map(|e| (related_to.to_string(), e.to_string()))
            })
            .collect();
        Ok(FixFiled { identifier, unrelated })
    }

    fn relate_fix(&self, fix: &str, related_to: &[String]) -> Result<Vec<(String, String)>, SourceError> {
        let mut fix_id = String::new();
        let mut related: Vec<String> = Vec::new();
        for (op, list, side) in [("BugRelations", "relations", "relatedIssue"), ("BugInverseRelations", "inverseRelations", "issue")] {
            self.paged(&bug_relations(op, list, side), json!({ "id": fix }), &format!("/issue/{list}"), |data, page| {
                if data.get("issue").is_none_or(Value::is_null) {
                    return Err(SourceError::Malformed(format!("no issue {fix}")));
                }
                fix_id = text_at(data, "/issue/id")?.to_string();
                for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| SourceError::Malformed(format!("{list}: no nodes")))? {
                    if node.get("type").and_then(Value::as_str) == Some(RELATED) {
                        let far = node.pointer(&format!("/{side}")).ok_or_else(|| SourceError::Malformed(format!("{list}: no {side}")))?;
                        related.push(text_at(far, "/identifier")?.to_string());
                    }
                }
                Ok(None::<()>)
            })?;
        }
        let mut unrelated = Vec::new();
        for item in related_to.iter().filter(|item| !related.contains(item)) {
            let done = self.issue_uuid(item).and_then(|source_id| self.relate_bug(&fix_id, fix, &source_id, item, "its state"));
            if let Err(e) = done {
                unrelated.push((item.clone(), e.to_string()));
            }
        }
        Ok(unrelated)
    }

    fn looks_in(&self, state: &str) -> bool {
        self.filed_states().contains(&state)
    }

    /// Searches in the source issue's team; `file_bug_once` searches in the team it files in.
    fn find_filed(&self, related_to: &str, title: &str) -> Result<Option<String>, SourceError> {
        Ok(self.filed(related_to, title, None)?.map(|f| f.identifier))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::source::SecretString;
    use crate::shared::testutil::serve;
    use std::sync::{Arc, Mutex};

    fn client(url: String) -> LinearClient {
        LinearClient::new(url, SecretString::new("lin_api_SECRET".into()))
    }

    const FEASIBLE: &str = "S-feasible · faisable";
    const REVIEW: &str = "S-review · révision";

    fn list(nodes: Value) -> Value {
        json!({ "nodes": nodes, "pageInfo": { "hasNextPage": false } })
    }

    /// The lookup answer: the issue holds the labels `held`.
    fn lookup(held: Value) -> Value {
        json!({"data": {
            "issue": {"id": "uuid-95", "labels": list(held),
                "team": {"states": list(json!([{"id": "st-todo", "name": "Todo"}, {"id": "st-prog", "name": "In Progress"}])),
                         "labels": list(json!([{"id": "l-feasible", "name": FEASIBLE}, {"id": "l-other", "name": "other"}]))}},
            "issueLabels": list(json!([{"id": "l-review", "name": REVIEW}]))
        }})
    }

    type Writes = Arc<Mutex<Vec<(String, Value)>>>;

    /// A server that answers the lookup with `answer` and every mutation with
    /// `mutation(query)`; it records the mutations and the lookups' queries.
    fn fake(answer: Value, mutation: impl Fn(&str) -> String + Send + 'static) -> (String, Writes, Writes) {
        let writes: Writes = Arc::default();
        let lookups: Writes = Arc::default();
        let (w, l) = (writes.clone(), lookups.clone());
        let url = serve(move |auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            let query = req["query"].as_str().unwrap().to_string();
            if query.starts_with("mutation") {
                w.lock().unwrap().push((query.clone(), req["variables"].clone()));
                return (200, mutation(&query));
            }
            assert_eq!(req["variables"]["id"], "CLM-95", "the issue is found by its identifier");
            l.lock().unwrap().push((query, req["variables"].clone()));
            (200, answer.to_string())
        });
        (url, writes, lookups)
    }

    fn ok(query: &str) -> String {
        let name = if query.contains("commentCreate") { "commentCreate" } else { "issueUpdate" };
        json!({"data": {name: {"success": true}}}).to_string()
    }

    fn recording(held: Value) -> (String, Writes) {
        let (url, writes, _) = fake(lookup(held), ok);
        (url, writes)
    }

    #[test]
    fn filed_work_items_are_looked_for_in_triage_and_the_fix_state_only() {
        let plain = LinearClient::new(String::new(), crate::shared::source::SecretString::new("k".into()));
        assert!(plain.looks_in("Triage") && !plain.looks_in("Todo"));
        let with = plain.with_fix_state("Todo".to_string());
        assert!(with.looks_in("Triage") && with.looks_in("Todo") && !with.looks_in("Done"));
    }

    #[test]
    fn a_comment_is_created_on_the_issue_found_by_identifier() {
        let (url, writes, lookups) = fake(json!({"data": {"issue": {"id": "uuid-95"}}}), ok);
        let body = "line \"one\"\n{ not: graphql }";
        client(url).post_comment("CLM-95", body).unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "one write after the lookup");
        assert!(writes[0].0.contains("commentCreate") && !writes[0].0.contains("not: graphql"), "the body is a variable, never in the query");
        assert_eq!(writes[0].1, json!({"issueId": "uuid-95", "body": body}));
        let lookups = lookups.lock().unwrap();
        assert!(!lookups[0].0.contains("labels") && !lookups[0].0.contains("states"), "a comment needs only the issue id: {}", lookups[0].0);
    }

    #[test]
    fn a_state_is_set_by_name_in_the_issues_team() {
        let (url, writes) = recording(json!([]));
        client(url).set_state("CLM-95", "In Progress").unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, json!({"id": "uuid-95", "input": {"stateId": "st-prog"}}));
    }

    #[test]
    fn adding_a_label_sends_only_the_added_id() {
        let (url, writes) = recording(json!([{"id": "l-other", "name": "other"}]));
        let c = client(url);
        c.add_label("CLM-95", FEASIBLE).unwrap();
        c.add_label("CLM-95", REVIEW).unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes[0].1, json!({"id": "uuid-95", "input": {"addedLabelIds": ["l-feasible"]}}), "a team label");
        assert_eq!(writes[1].1, json!({"id": "uuid-95", "input": {"addedLabelIds": ["l-review"]}}), "a workspace label");
    }

    #[test]
    fn adding_a_label_the_issue_holds_sends_no_update() {
        let (url, writes) = recording(json!([{"id": "l-feasible", "name": FEASIBLE}]));
        client(url).add_label("CLM-95", FEASIBLE).unwrap();
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn removing_a_label_sends_only_the_removed_id() {
        let (url, writes) = recording(json!([{"id": "l-other", "name": "other"}, {"id": "l-feasible", "name": FEASIBLE}]));
        client(url).remove_label("CLM-95", FEASIBLE).unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, json!({"id": "uuid-95", "input": {"removedLabelIds": ["l-feasible"]}}));
    }

    #[test]
    fn removing_an_absent_label_is_not_an_error() {
        let (url, writes) = recording(json!([{"id": "l-other", "name": "other"}]));
        client(url).remove_label("CLM-95", FEASIBLE).unwrap();
        assert!(writes.lock().unwrap().is_empty(), "no update is sent");
    }

    #[test]
    fn an_unknown_state_or_label_name_is_an_error_naming_it() {
        let (url, writes) = recording(json!([]));
        let c = client(url);
        let state = c.set_state("CLM-95", "Nowhere").unwrap_err();
        assert!(matches!(&state, SourceError::Malformed(m) if m.contains("Nowhere")), "{state:?}");
        let label = c.add_label("CLM-95", "S-feasible - faisable").unwrap_err();
        assert!(matches!(&label, SourceError::Malformed(m) if m.contains("S-feasible - faisable")), "{label:?}");
        assert!(writes.lock().unwrap().is_empty(), "nothing is written");
    }

    #[test]
    fn an_unknown_issue_is_an_error_naming_it() {
        let (url, writes, _) = fake(json!({"data": {"issue": null}}), ok);
        let c = client(url);
        for error in [c.post_comment("CLM-95", "b"), c.set_state("CLM-95", "Todo"), c.add_label("CLM-95", FEASIBLE), c.remove_label("CLM-95", FEASIBLE)] {
            assert!(matches!(&error, Err(SourceError::Malformed(m)) if m.contains("CLM-95")), "{error:?}");
        }
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_list_with_more_pages_is_an_error_naming_it_never_a_cut_list() {
        let cases: [(&str, &str); 4] =
            [("/issue/team/states", "state"), ("/issue/labels", "label"), ("/issue/team/labels", "label"), ("/issueLabels", "label")];
        for (pointer, kind) in cases {
            let mut answer = lookup(json!([]));
            *answer.pointer_mut(&format!("/data{pointer}/pageInfo/hasNextPage")).unwrap() = json!(true);
            let (url, writes, _) = fake(answer, ok);
            let c = client(url);
            let error = if kind == "state" { c.set_state("CLM-95", "Todo") } else { c.add_label("CLM-95", FEASIBLE) }.unwrap_err();
            assert!(matches!(&error, SourceError::Malformed(m) if m.contains(pointer)), "{pointer}: {error:?}");
            if kind == "label" {
                let error = c.remove_label("CLM-95", FEASIBLE).unwrap_err();
                assert!(matches!(&error, SourceError::Malformed(m) if m.contains(pointer)), "{pointer}: {error:?}");
            }
            assert!(writes.lock().unwrap().is_empty(), "{pointer}: nothing is written");
        }
    }

    #[test]
    fn the_lookups_ask_whether_a_list_has_more() {
        let (url, _, lookups) = fake(lookup(json!([])), ok);
        let c = client(url);
        c.set_state("CLM-95", "Todo").unwrap();
        c.add_label("CLM-95", FEASIBLE).unwrap();
        for (query, _) in lookups.lock().unwrap().iter() {
            assert_eq!(query.matches("first: 250").count(), query.matches("hasNextPage").count(), "{query}");
        }
    }

    #[test]
    fn a_team_label_wins_over_a_workspace_label_of_the_same_name() {
        let mut answer = lookup(json!([]));
        answer["data"]["issueLabels"] = list(json!([{"id": "l-workspace-dup", "name": "other"}]));
        let (url, writes, _) = fake(answer, ok);
        client(url).add_label("CLM-95", "other").unwrap();
        assert_eq!(writes.lock().unwrap()[0].1, json!({"id": "uuid-95", "input": {"addedLabelIds": ["l-other"]}}));
    }

    #[test]
    fn two_labels_of_one_name_in_a_list_are_an_error_naming_it() {
        let mut answer = lookup(json!([]));
        answer["data"]["issue"]["team"]["labels"] = list(json!([{"id": "a", "name": "twin"}, {"id": "b", "name": "twin"}]));
        let (url, writes, _) = fake(answer, ok);
        let error = client(url).add_label("CLM-95", "twin").unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("twin")), "{error:?}");
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn two_states_of_one_name_are_an_error_naming_it() {
        let mut answer = lookup(json!([]));
        answer["data"]["issue"]["team"]["states"] = list(json!([{"id": "a", "name": "Todo"}, {"id": "b", "name": "Todo"}]));
        let (url, _, _) = fake(answer, ok);
        let error = client(url).set_state("CLM-95", "Todo").unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("Todo")), "{error:?}");
    }

    #[test]
    fn a_node_without_an_id_or_a_name_is_an_error_not_skipped() {
        for node in [json!({"id": "x"}), json!({"name": "Todo"})] {
            let mut answer = lookup(json!([]));
            answer["data"]["issue"]["team"]["states"] = list(json!([node, {"id": "st-todo", "name": "Todo"}]));
            let (url, writes, _) = fake(answer, ok);
            let error = client(url).set_state("CLM-95", "Todo").unwrap_err();
            assert!(matches!(&error, SourceError::Malformed(m) if m.contains("/issue/team/states")), "{error:?}");
            assert!(writes.lock().unwrap().is_empty());
        }
    }

    fn all_writes(c: &LinearClient) -> [Result<(), SourceError>; 4] {
        [c.post_comment("CLM-95", "b"), c.set_state("CLM-95", "Todo"), c.add_label("CLM-95", FEASIBLE), c.remove_label("CLM-95", "other")]
    }

    #[test]
    fn a_refused_mutation_is_an_error_not_ignored() {
        let (url, _, _) = fake(lookup(json!([{"id": "l-other", "name": "other"}])), |q| {
            let name = if q.contains("commentCreate") { "commentCreate" } else { "issueUpdate" };
            json!({"data": {name: {"success": false}}}).to_string()
        });
        for result in all_writes(&client(url)) {
            assert!(matches!(&result, Err(SourceError::Malformed(m)) if m.contains("refused")), "{result:?}");
        }
    }

    #[test]
    fn a_graphql_error_on_a_mutation_is_an_error() {
        let (url, _, _) = fake(lookup(json!([{"id": "l-other", "name": "other"}])), |_| json!({"errors": [{"message": "Forbidden"}]}).to_string());
        for result in all_writes(&client(url)) {
            assert!(matches!(&result, Err(SourceError::Malformed(m)) if m.contains("Forbidden")), "{result:?}");
        }
    }

    #[test]
    fn one_mutations_answer_does_not_satisfy_the_other() {
        let (url, _, _) = fake(lookup(json!([{"id": "l-other", "name": "other"}])), |q| {
            let name = if q.contains("commentCreate") { "issueUpdate" } else { "commentCreate" };
            json!({"data": {name: {"success": true}}}).to_string()
        });
        for result in all_writes(&client(url)) {
            assert!(result.is_err(), "{result:?}");
        }
    }

    #[test]
    fn the_token_never_appears_in_an_error_or_debug_output() {
        let url = serve(|_, _| (401, r#"{"errors":[{"message":"Authentication required"}]}"#.to_string()));
        let c = client(url);
        for error in all_writes(&c).into_iter().map(Result::unwrap_err) {
            assert_eq!(error, SourceError::Status(401));
            assert!(!error.to_string().contains("lin_api_SECRET"));
            assert!(!format!("{error:?}").contains("lin_api_SECRET"));
        }
        assert!(!format!("{c:?}").contains("lin_api_SECRET"));
    }
}

#[cfg(test)]
mod filing_tests {
    use super::*;
    use crate::shared::source::SecretString;
    use crate::shared::testutil::serve;
    use std::sync::{Arc, Mutex};

    const KEY: &str = "lin_api_SECRET";

    #[derive(Default)]
    struct State {
        /// Every request: (operation name, variables, query text).
        ops: Vec<(String, Value, String)>,
        /// The issues filed: id, identifier, title, creator, state, team.
        issues: Vec<Value>,
        /// (issue, related issue) of each relation created.
        relations: Vec<(String, String)>,
        fail_relation: bool,
        /// Source issues (by id) whose relation fails.
        fail_relation_to: Vec<String>,
        echo_key: bool,
        extra_candidates: Vec<Value>,
        /// The team the source issue is in.
        source_team: String,
    }

    impl State {
        fn all(&self) -> Vec<Value> {
            self.issues.iter().chain(&self.extra_candidates).cloned().collect()
        }

        /// The issue of that id as a relation shows it; one not known is another person's.
        fn node(&self, id: &str) -> Value {
            let known = self.all().into_iter().find(|i| i["id"] == id);
            known.unwrap_or_else(
                || json!({"id": id, "identifier": format!("CLM-{}", id.trim_start_matches("uuid-")), "title": "another", "creator": {"id": "someone"}}),
            )
        }
    }

    type Shared = Arc<Mutex<State>>;

    fn list(nodes: Value) -> Value {
        json!({ "nodes": nodes, "pageInfo": { "hasNextPage": false } })
    }

    fn op(query: &str) -> String {
        let rest = query.strip_prefix("mutation ").or_else(|| query.strip_prefix("query ")).unwrap_or(query);
        rest.split(['(', ' ', '{']).next().unwrap_or("").to_string()
    }

    fn fake() -> (LinearClient, Shared) {
        let state: Shared = Arc::default();
        state.lock().unwrap().source_team = "team-1".to_string();
        let s = state.clone();
        let url = serve(move |auth, req| {
            assert_eq!(auth, KEY);
            let query = req["query"].as_str().unwrap().to_string();
            let vars = req["variables"].clone();
            let name = if query.contains("viewer {") { "Viewer".to_string() } else { op(&query) };
            let mut st = s.lock().unwrap();
            st.ops.push((name.clone(), vars.clone(), query));
            if st.echo_key {
                return (200, json!({"errors": [{"message": format!("bad request, headers were Authorization: {auth}")}]}).to_string());
            }
            let answer = match name.as_str() {
                "Viewer" => json!({"data": {"viewer": {"id": "me"}}}),
                "TeamForBug" => {
                    let issue = if vars["id"] == "CLM-95" { json!({"id": "uuid-95"}) } else { Value::Null };
                    let team = list(json!([{"id": "team-1", "name": "Cityloom", "states": list(json!([
                        {"id": "st-triage", "name": "Triage"}, {"id": "st-todo", "name": "Todo"}]))}]));
                    json!({"data": {"issue": issue, "teams": team}})
                }
                "IssueId" => {
                    let id = match vars["id"].as_str() {
                        Some("CLM-95") => json!({"id": "uuid-95"}),
                        Some("CLM-96") => json!({"id": "uuid-96"}),
                        Some("CLM-97") => json!({"id": "uuid-97"}),
                        Some("CLM-101") => json!({"id": "uuid-101"}),
                        _ => Value::Null,
                    };
                    json!({"data": {"issue": id}})
                }
                "CreateBug" => {
                    let n = st.issues.len() + 1;
                    let input = &vars["input"];
                    st.issues.push(json!({"id": format!("uuid-{}", 100 + n), "identifier": format!("CLM-{}", 100 + n), "title": input["title"],
                        "creator": {"id": "me"}, "state": {"name": if input["stateId"] == "st-todo" { "Todo" } else { "Triage" }}, "team": {"id": input["teamId"]}}));
                    json!({"data": {"issueCreate": {"success": true, "issue": {"id": format!("uuid-{}", 100 + n), "identifier": format!("CLM-{}", 100 + n)}}}})
                }
                "RelateBug" => {
                    if st.fail_relation || st.fail_relation_to.iter().any(|f| vars["input"]["relatedIssueId"] == *f) {
                        json!({"errors": [{"message": "relation service down"}]})
                    } else {
                        let input = &vars["input"];
                        st.relations.push((input["issueId"].as_str().unwrap().to_string(), input["relatedIssueId"].as_str().unwrap().to_string()));
                        json!({"data": {"issueRelationCreate": {"success": true}}})
                    }
                }
                "BugRelations" | "BugInverseRelations" => {
                    let outgoing = name == "BugRelations";
                    let asked = format!("uuid-{}", vars["id"].as_str().unwrap_or_default().trim_start_matches("CLM-"));
                    let nodes: Vec<Value> = st
                        .relations
                        .iter()
                        .filter(|(from, to)| if outgoing { *from == asked } else { *to == asked })
                        .map(|(from, to)| {
                            let far = st.node(if outgoing { to } else { from });
                            if outgoing { json!({"type": "related", "relatedIssue": far}) } else { json!({"type": "related", "issue": far}) }
                        })
                        .collect();
                    let list_name = if outgoing { "relations" } else { "inverseRelations" };
                    json!({"data": {"issue": {"id": asked, "team": {"id": st.source_team}, list_name: list(json!(nodes))}}})
                }
                "OrphanBug" => {
                    let nodes: Vec<Value> = st
                        .all()
                        .into_iter()
                        .filter(|i| {
                            i["title"] == vars["title"]
                                && i["creator"]["id"] == vars["creator"]
                                && i["team"]["id"] == vars["team"]
                                && vars["states"].as_array().unwrap().contains(&i["state"]["name"])
                        })
                        .map(|mut i| {
                            let id = i["id"].as_str().unwrap().to_string();
                            let any = |side: usize| -> Value {
                                let hit = st.relations.iter().any(|r| if side == 0 { r.0 == id } else { r.1 == id });
                                json!({"nodes": if hit { vec![json!({"id": "rel"})] } else { vec![] }})
                            };
                            i["relations"] = any(0);
                            i["inverseRelations"] = any(1);
                            i
                        })
                        .collect();
                    json!({"data": {"issues": list(json!(nodes))}})
                }
                other => panic!("unexpected operation {other}"),
            };
            (200, answer.to_string())
        });
        (LinearClient::new(url, SecretString::new(KEY.into())), state)
    }

    fn names(state: &Shared) -> Vec<String> {
        state.lock().unwrap().ops.iter().map(|(n, _, _)| n.clone()).collect()
    }

    const TITLE: &str = "empty street panics";

    fn file(c: &LinearClient) -> Result<String, SourceError> {
        c.file_bug_once("Cityloom", "proj-1", TITLE, "test `x` fails: boom", "CLM-95")
    }

    #[test]
    fn the_mutations_run_in_order_with_their_values_as_variables() {
        let (c, state) = fake();
        let id = c.create_in_triage("Cityloom", "proj-1", TITLE, "the description", "CLM-95").unwrap();
        assert_eq!(id, "CLM-101");
        let st = state.lock().unwrap();
        let ops: Vec<&str> = st.ops.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(ops, ["TeamForBug", "CreateBug", "RelateBug"]);
        assert_eq!(
            st.ops[1].1,
            json!({"input": {"teamId": "team-1", "stateId": "st-triage", "projectId": "proj-1", "title": TITLE, "description": "the description"}})
        );
        assert_eq!(st.ops[2].1, json!({"input": {"issueId": "uuid-101", "relatedIssueId": "uuid-95", "type": "related"}}));
    }

    #[test]
    fn an_empty_project_id_files_the_bug_with_no_project() {
        // The implement pass passes the issue's project, which is empty for an issue in none: the input must hold no `projectId`
        // (Linear refuses an empty one), and the bug is filed all the same.
        let (c, state) = fake();
        assert_eq!(c.create_in_triage("Cityloom", "", TITLE, "the description", "CLM-95").unwrap(), "CLM-101");
        let st = state.lock().unwrap();
        assert_eq!(st.ops[1].1, json!({"input": {"teamId": "team-1", "stateId": "st-triage", "title": TITLE, "description": "the description"}}));
    }

    fn work_item_request<'a>(related_to: &'a [String]) -> kiln_core::tracker::WorkItemRequest<'a> {
        kiln_core::tracker::WorkItemRequest {
            team: "Cityloom",
            project_id: "proj-1",
            state: "Todo",
            title: TITLE,
            description: "the description",
            related_to,
            priority: 1,
        }
    }

    #[test]
    fn create_work_item_sends_the_priority_and_the_state_asked_for() {
        let (c, state) = fake();
        let related = ["CLM-95".to_string()];
        assert_eq!(c.create_work_item(&work_item_request(&related)).unwrap(), FixFiled { identifier: "CLM-101".into(), unrelated: vec![] });
        let st = state.lock().unwrap();
        let create = st.ops.iter().find(|(n, _, _)| n == "CreateBug").expect("the work item is created");
        assert_eq!(
            create.1,
            json!({"input": {"teamId": "team-1", "stateId": "st-todo", "projectId": "proj-1", "title": TITLE, "description": "the description", "priority": 1}})
        );
    }

    #[test]
    fn create_work_item_relates_to_each_work_item() {
        let (c, state) = fake();
        let related = ["CLM-95".to_string(), "CLM-96".to_string()];
        assert_eq!(c.create_work_item(&work_item_request(&related)).unwrap().identifier, "CLM-101");
        let st = state.lock().unwrap();
        assert_eq!(st.relations, [("uuid-101".to_string(), "uuid-95".to_string()), ("uuid-101".to_string(), "uuid-96".to_string())]);
        assert_eq!(names_of(&st), ["TeamForBug", "IssueId", "CreateBug", "RelateBug", "RelateBug"], "the work items are resolved before anything is created");
    }

    #[test]
    fn create_work_item_needs_a_work_item_to_relate_to_and_creates_nothing_for_an_unknown_one() {
        let (c, state) = fake();
        let error = c.create_work_item(&work_item_request(&[])).unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m == "a new work item needs one to relate to"), "{error:?}");
        let related = ["CLM-95".to_string(), "CLM-404".to_string()];
        let error = c.create_work_item(&work_item_request(&related)).unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("CLM-404")), "{error:?}");
        assert!(!names_of(&state.lock().unwrap()).contains(&"CreateBug".to_string()));
    }

    #[test]
    fn a_failed_relation_does_not_hide_the_new_item_and_names_what_failed() {
        let (c, state) = fake();
        state.lock().unwrap().fail_relation_to = vec!["uuid-95".to_string()];
        let related = ["CLM-95".to_string(), "CLM-96".to_string()];
        let filed = c.create_work_item(&work_item_request(&related)).unwrap();
        assert_eq!(filed.identifier, "CLM-101", "the fix exists, and is answered");
        let [(item, why)] = filed.unrelated.as_slice() else { panic!("{filed:?}") };
        assert!(item == "CLM-95" && why.contains("CLM-101") && why.contains("CLM-95") && why.contains("Todo"), "{filed:?}");
        assert_eq!(state.lock().unwrap().relations, [("uuid-101".to_string(), "uuid-96".to_string())], "the other relation is made");
    }

    #[test]
    fn a_fix_whose_relation_failed_is_found_again_in_the_intake_state() {
        let (c, state) = fake();
        let c = c.with_fix_state("Todo".to_string());
        state.lock().unwrap().fail_relation = true;
        let related = ["CLM-95".to_string()];
        let filed = c.create_work_item(&work_item_request(&related)).unwrap();
        assert_eq!(filed.unrelated.len(), 1);
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap(), Some("CLM-101".to_string()), "the fix hangs off nothing, in the intake state");
        // Without the intake state the search looks in Triage alone, and misses it.
        let (plain, state) = fake();
        state.lock().unwrap().fail_relation = true;
        plain.create_work_item(&work_item_request(&related)).unwrap();
        assert_eq!(plain.find_filed("CLM-95", TITLE).unwrap(), None);
    }

    #[test]
    fn relate_fix_relates_only_what_is_missing() {
        let (c, state) = fake();
        let related = ["CLM-95".to_string(), "CLM-96".to_string(), "CLM-97".to_string()];
        c.create_work_item(&WorkItemRequest { related_to: &related[..1], ..work_item_request(&related) }).unwrap();
        assert_eq!(state.lock().unwrap().relations.len(), 1);
        assert_eq!(c.relate_fix("CLM-101", &related).unwrap(), vec![]);
        let relations = state.lock().unwrap().relations.clone();
        assert_eq!(
            relations,
            [("uuid-101".to_string(), "uuid-95".to_string()), ("uuid-101".to_string(), "uuid-96".to_string()), ("uuid-101".to_string(), "uuid-97".to_string())],
            "one relation each, none twice"
        );
        assert_eq!(c.relate_fix("CLM-101", &related).unwrap(), vec![]);
        assert_eq!(state.lock().unwrap().relations.len(), 3, "a second call relates nothing");
        state.lock().unwrap().relations.pop();
        state.lock().unwrap().fail_relation = true;
        let failed = c.relate_fix("CLM-101", &related).unwrap();
        let [(item, why)] = failed.as_slice() else { panic!("{failed:?}") };
        assert!(item == "CLM-97" && why.contains("CLM-101"), "{item} {why}");
    }

    fn names_of(st: &State) -> Vec<String> {
        st.ops.iter().filter(|(n, _, _)| n != "Viewer").map(|(n, _, _)| n.clone()).collect()
    }

    #[test]
    fn filing_twice_files_once() {
        let (c, state) = fake();
        assert_eq!(file(&c).unwrap(), "CLM-101");
        assert_eq!(file(&c).unwrap(), "CLM-101", "the second pass finds the first's issue");
        let st = state.lock().unwrap();
        assert_eq!(st.issues.len(), 1);
        assert_eq!(st.relations, [("uuid-101".to_string(), "uuid-95".to_string())]);
    }

    #[test]
    fn a_relation_failure_after_create_is_reported_and_the_next_pass_adds_only_the_relation() {
        let (c, state) = fake();
        state.lock().unwrap().fail_relation = true;
        let error = file(&c).unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("CLM-101") && m.contains("CLM-95")), "{error:?}");
        assert_eq!(state.lock().unwrap().issues.len(), 1, "the issue stands");
        {
            let mut st = state.lock().unwrap();
            st.fail_relation = false;
            st.ops.clear();
        }
        assert_eq!(file(&c).unwrap(), "CLM-101");
        let st = state.lock().unwrap();
        assert_eq!(st.issues.len(), 1, "no second issue");
        assert_eq!(st.relations, [("uuid-101".to_string(), "uuid-95".to_string())]);
        assert!(!st.ops.iter().any(|(n, _, _)| n == "CreateBug"));
    }

    #[test]
    fn a_lookalike_of_someone_else_or_outside_triage_does_not_count() {
        let (c, state) = fake();
        let lookalike = |creator: &str, team: &str, st: &str| json!({"id": "uuid-x", "identifier": "CLM-9", "title": TITLE, "creator": {"id": creator}, "state": {"name": st}, "team": {"id": team}});
        state.lock().unwrap().extra_candidates =
            vec![lookalike("someone", "team-1", "Triage"), lookalike("me", "team-2", "Triage"), lookalike("me", "team-1", "Done")];
        assert_eq!(file(&c).unwrap(), "CLM-101", "filed anew");
        assert!(state.lock().unwrap().relations.contains(&("uuid-101".to_string(), "uuid-95".to_string())));
    }

    #[test]
    fn a_related_one_in_any_state_counts() {
        let (c, state) = fake();
        state.lock().unwrap().extra_candidates = vec![json!({"id": "uuid-7", "identifier": "CLM-7", "title": TITLE, "creator": {"id": "me"},
            "state": {"name": "Done"}, "team": {"id": "team-2"}})];
        state.lock().unwrap().relations.push(("uuid-7".to_string(), "uuid-95".to_string()));
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap(), Some("CLM-7".to_string()));
    }

    #[test]
    fn nothing_filed_is_none() {
        let (c, _) = fake();
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap(), None);
    }

    #[test]
    fn the_key_never_appears_in_an_error_or_debug_output() {
        let (c, state) = fake();
        state.lock().unwrap().echo_key = true;
        for error in
            [c.create_in_triage("Cityloom", "proj-1", TITLE, "d", "CLM-95").unwrap_err(), c.find_filed("CLM-95", TITLE).unwrap_err(), file(&c).unwrap_err()]
        {
            assert!(matches!(&error, SourceError::Malformed(m) if m.contains("bad request")), "{error:?}");
            assert!(!error.to_string().contains(KEY) && !format!("{error:?}").contains(KEY), "{error:?}");
        }
        assert!(!format!("{c:?}").contains(KEY));
    }

    #[test]
    fn a_secret_in_the_text_is_not_sent() {
        let (c, state) = fake();
        c.create_in_triage("Cityloom", "proj-1", &format!("leak {KEY}"), &format!("key {KEY} and more"), "CLM-95").unwrap();
        let st = state.lock().unwrap();
        assert!(!st.ops.iter().any(|(_, v, q)| v.to_string().contains(KEY) || q.contains(KEY)));
    }

    #[test]
    fn a_hostile_title_is_a_variable_never_part_of_the_query() {
        let (c, state) = fake();
        let hostile = "x\"} } \n mutation { issueDelete(id: \"1\") { success } }";
        let description = "d\"}\n{";
        c.find_filed("CLM-95", hostile).unwrap();
        c.create_in_triage("Cityloom", "proj-1", hostile, description, "CLM-95").unwrap();
        let st = state.lock().unwrap();
        let create = st.ops.iter().find(|(n, _, _)| n == "CreateBug").unwrap();
        let sent_title = "x\"} } mutation { issueDelete(id: \"1\") { success } }";
        assert_eq!(create.1["input"]["title"], sent_title, "one line, carried whole");
        assert_eq!(create.1["input"]["description"], description);
        for (_, _, query) in &st.ops {
            assert!(!query.contains("issueDelete"), "{query}");
        }
        let find = st.ops.iter().find(|(n, _, _)| n == "OrphanBug").unwrap();
        assert_eq!(find.1["title"], sent_title, "the search uses the same title");
    }

    #[test]
    fn lengths_are_capped_and_an_empty_title_files_nothing() {
        let (c, state) = fake();
        c.create_in_triage("Cityloom", "proj-1", &"t".repeat(500), &"é".repeat(30_000), "CLM-95").unwrap();
        {
            let st = state.lock().unwrap();
            let input = &st.ops[1].1["input"];
            assert_eq!(input["title"].as_str().unwrap().chars().count(), 200);
            assert!(input["description"].as_str().unwrap().chars().count() <= 20_000);
        }
        state.lock().unwrap().ops.clear();
        for title in ["", "  \n\t ", "\u{0}"] {
            assert!(matches!(c.create_in_triage("Cityloom", "proj-1", title, "d", "CLM-95"), Err(SourceError::Malformed(_))), "{title:?}");
            assert!(matches!(c.find_filed("CLM-95", title), Err(SourceError::Malformed(_))));
        }
        assert!(state.lock().unwrap().ops.is_empty(), "no request for a title that cannot be filed");
    }

    #[test]
    fn an_unknown_source_issue_or_team_is_an_error_and_files_nothing() {
        let (c, state) = fake();
        let error = c.create_in_triage("Cityloom", "proj-1", TITLE, "d", "CLM-1").unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("CLM-1")), "{error:?}");
        assert!(!names(&state).contains(&"CreateBug".to_string()));
    }

    #[test]
    fn graphql_errors_refusals_and_a_null_issue_are_errors() {
        let answers = [
            ("CreateBug", json!({"errors": [{"message": "Forbidden"}]}), "Forbidden"),
            ("CreateBug", json!({"data": {"issueCreate": {"success": false, "issue": null}}}), "refused"),
            ("CreateBug", json!({"data": {"issueCreate": {"success": true, "issue": null}}}), "issueCreate"),
            ("RelateBug", json!({"data": {"issueRelationCreate": {"success": false}}}), "refused"),
        ];
        for (when, answer, expect) in answers {
            let url = serve(move |_, req| {
                let query = req["query"].as_str().unwrap();
                if query.contains("viewer {") {
                    return (200, json!({"data": {"viewer": {"id": "me"}}}).to_string());
                }
                match op(query).as_str() {
                    "TeamForBug" => (
                        200,
                        json!({"data": {"issue": {"id": "uuid-95"}, "teams": list(json!([{"id": "team-1", "name": "Cityloom",
                            "states": list(json!([{"id": "st-triage", "name": "Triage"}]))}]))}})
                        .to_string(),
                    ),
                    n if n == when => (200, answer.to_string()),
                    "CreateBug" => (200, json!({"data": {"issueCreate": {"success": true, "issue": {"id": "u", "identifier": "CLM-101"}}}}).to_string()),
                    other => panic!("{other}"),
                }
            });
            let c = LinearClient::new(url, SecretString::new(KEY.into()));
            let error = c.create_in_triage("Cityloom", "proj-1", TITLE, "d", "CLM-95").unwrap_err();
            assert!(matches!(&error, SourceError::Malformed(m) if m.contains(expect)), "{when}: {error:?}");
        }
    }

    #[test]
    fn a_failing_server_is_a_typed_error_never_a_panic() {
        let c = LinearClient::new(serve(|_, _| (500, "{}".to_string())), SecretString::new(KEY.into()));
        assert_eq!(c.create_in_triage("Cityloom", "proj-1", TITLE, "d", "CLM-95").unwrap_err(), SourceError::Status(500));
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap_err(), SourceError::Status(500));
        let down = LinearClient::new("http://127.0.0.1:1/graphql".to_string(), SecretString::new(KEY.into()));
        assert!(matches!(file(&down), Err(SourceError::Transport(_))));
    }

    fn candidate(id: &str, identifier: &str, team: &str, state: &str) -> Value {
        json!({"id": id, "identifier": identifier, "title": TITLE, "creator": {"id": "me"}, "state": {"name": state}, "team": {"id": team}})
    }

    const TO_95: (&str, &str) = ("uuid-101", "uuid-95");

    #[test]
    fn a_bug_related_to_another_source_is_not_adopted() {
        let (c, state) = fake();
        state.lock().unwrap().extra_candidates = vec![candidate("uuid-8", "CLM-8", "team-1", "Triage")];
        state.lock().unwrap().relations.push(("uuid-8".to_string(), "uuid-96".to_string()));
        assert_eq!(file(&c).unwrap(), "CLM-101", "a new bug for this source");
        let st = state.lock().unwrap();
        assert_eq!(st.issues.len(), 1);
        assert!(!st.relations.contains(&("uuid-8".to_string(), "uuid-95".to_string())), "CLM-8 is not linked to a second source");
        assert!(st.relations.contains(&(TO_95.0.to_string(), TO_95.1.to_string())));
    }

    #[test]
    fn a_bug_with_a_relation_in_the_other_direction_only_is_not_adopted() {
        let (c, state) = fake();
        state.lock().unwrap().extra_candidates = vec![candidate("uuid-8", "CLM-8", "team-1", "Triage")];
        state.lock().unwrap().relations.push(("uuid-96".to_string(), "uuid-8".to_string()));
        assert_eq!(file(&c).unwrap(), "CLM-101");
        assert!(!state.lock().unwrap().relations.contains(&("uuid-8".to_string(), "uuid-95".to_string())));
    }

    #[test]
    fn a_true_orphan_only_gets_its_relation() {
        let (c, state) = fake();
        state.lock().unwrap().extra_candidates = vec![candidate("uuid-8", "CLM-8", "team-1", "Triage")];
        assert_eq!(file(&c).unwrap(), "CLM-8");
        let st = state.lock().unwrap();
        assert!(st.issues.is_empty() && !st.ops.iter().any(|(n, _, _)| n == "CreateBug"));
        assert_eq!(st.relations, [("uuid-8".to_string(), "uuid-95".to_string())]);
    }

    #[test]
    fn many_same_titled_bugs_elsewhere_do_not_stop_a_filing() {
        let (c, state) = fake();
        state.lock().unwrap().extra_candidates = (0..120)
            .map(|n| {
                candidate(&format!("uuid-x{n}"), &format!("CLM-x{n}"), if n % 2 == 0 { "team-2" } else { "team-1" }, if n % 3 == 0 { "Done" } else { "Todo" })
            })
            .collect();
        assert_eq!(file(&c).unwrap(), "CLM-101");
        let st = state.lock().unwrap();
        let orphan = st.ops.iter().find(|(n, _, _)| n == "OrphanBug").unwrap();
        assert_eq!(orphan.1["team"], "team-1");
        assert_eq!(orphan.1["states"], json!(["Triage"]));
        assert_eq!(orphan.1["creator"], "me");
        assert_eq!(orphan.1["since"], "-P7D", "only recent filings are looked at");
        assert!(orphan.2.contains("createdAt") && orphan.2.contains("team: { id: { eq: $team } }"), "{}", orphan.2);
    }

    #[test]
    fn the_orphan_search_uses_the_team_the_filing_is_made_in() {
        let (c, state) = fake();
        state.lock().unwrap().source_team = "team-src".to_string();
        state.lock().unwrap().fail_relation = true;
        assert!(file(&c).is_err());
        state.lock().unwrap().fail_relation = false;
        assert_eq!(file(&c).unwrap(), "CLM-101", "found again, though the source is in another team");
        let st = state.lock().unwrap();
        assert_eq!(st.issues.len(), 1);
        assert_eq!(st.relations, [(TO_95.0.to_string(), TO_95.1.to_string())]);
        assert!(st.ops.iter().filter(|(n, _, _)| n == "OrphanBug").all(|(_, v, _)| v["team"] == "team-1"));
    }

    /// A server whose lists answer `page(operation, after)`; it counts the requests.
    fn paged_server(page: impl Fn(&str, Option<&str>) -> Value + Send + 'static) -> (LinearClient, Arc<Mutex<usize>>) {
        let count = Arc::new(Mutex::new(0));
        let n = count.clone();
        let url = serve(move |_, req| {
            let query = req["query"].as_str().unwrap();
            if query.contains("viewer {") {
                return (200, json!({"data": {"viewer": {"id": "me"}}}).to_string());
            }
            *n.lock().unwrap() += 1;
            (200, page(&op(query), req["variables"]["after"].as_str()).to_string())
        });
        (LinearClient::new(url, SecretString::new(KEY.into())), count)
    }

    fn relations_page(list: &str, nodes: Value, next: Option<&str>) -> Value {
        let info = json!({"hasNextPage": next.is_some(), "endCursor": next});
        json!({"data": {"issue": {"id": "uuid-95", "team": {"id": "team-1"}, list: {"nodes": nodes, "pageInfo": info}}}})
    }

    #[test]
    fn a_match_on_the_second_page_of_relations_is_found() {
        let (c, _) = paged_server(|op, after| match (op, after) {
            ("BugRelations", None) => relations_page("relations", json!([]), Some("c1")),
            ("BugRelations", Some("c1")) => relations_page(
                "relations",
                json!([{"type": "blocks", "relatedIssue": {"id": "b", "identifier": "CLM-6", "title": TITLE, "creator": {"id": "me"}}},
                       {"type": "related", "relatedIssue": {"id": "a", "identifier": "CLM-5", "title": TITLE, "creator": {"id": "me"}}}]),
                None,
            ),
            other => panic!("{other:?}"),
        });
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap(), Some("CLM-5".to_string()), "a blocking relation does not count");
    }

    #[test]
    fn a_match_on_the_second_page_of_candidates_is_found() {
        let orphan = |after: Option<&str>| {
            let (nodes, info) = match after {
                None => (json!([]), json!({"hasNextPage": true, "endCursor": "c1"})),
                _ => (
                    json!([{"id": "uuid-8", "identifier": "CLM-8", "title": TITLE, "creator": {"id": "me"}, "state": {"name": "Triage"},
                              "team": {"id": "team-1"}, "relations": {"nodes": []}, "inverseRelations": {"nodes": []}}]),
                    json!({"hasNextPage": false}),
                ),
            };
            json!({"data": {"issues": {"nodes": nodes, "pageInfo": info}}})
        };
        let (c, _) = paged_server(move |op, after| match op {
            "BugRelations" => relations_page("relations", json!([]), None),
            "BugInverseRelations" => relations_page("inverseRelations", json!([]), None),
            "OrphanBug" => orphan(after),
            other => panic!("{other}"),
        });
        assert_eq!(c.find_filed("CLM-95", TITLE).unwrap(), Some("CLM-8".to_string()));
    }

    #[test]
    fn endless_pages_are_a_typed_error_after_a_bounded_number_of_requests() {
        let (c, count) = paged_server(|_, after| {
            let next = format!("c{}", after.map_or(0, |a| a[1..].parse::<usize>().unwrap() + 1));
            relations_page("relations", json!([]), Some(&next))
        });
        let error = c.find_filed("CLM-95", TITLE).unwrap_err();
        assert!(matches!(&error, SourceError::Malformed(m) if m.contains("pages")), "{error:?}");
        assert!(*count.lock().unwrap() <= 10, "{}", count.lock().unwrap());
    }

    #[test]
    fn an_empty_key_is_not_replaced_in_error_text() {
        let url = serve(|_, _| (200, json!({"errors": [{"message": "Forbidden"}]}).to_string()));
        let c = LinearClient::new(url, SecretString::new(String::new()));
        assert!(matches!(c.viewer_id(), Err(SourceError::Malformed(m)) if m == "GraphQL errors: Forbidden"));
    }
}

#[cfg(test)]
mod proposal_tests {
    use super::*;
    use crate::shared::source::SecretString;
    use crate::shared::testutil::serve;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    /// A server with one team that has the states Todo and Proposed; it records every request.
    fn fake(teams: Value, created: Value) -> (LinearClient, Seen) {
        let seen: Seen = Arc::default();
        let s = seen.clone();
        let url = serve(move |auth, req| {
            assert_eq!(auth, "lin_api_SECRET");
            let query = req["query"].as_str().unwrap().to_string();
            s.lock().unwrap().push((query.clone(), req["variables"].clone()));
            if query.starts_with("mutation") {
                return (200, created.to_string());
            }
            (200, json!({"data": {"teams": teams}}).to_string())
        });
        (LinearClient::new(url, SecretString::new("lin_api_SECRET".into())), seen)
    }

    fn one_team() -> Value {
        json!({"nodes": [{"id": "team-1", "name": "Cityloom", "states": {"nodes": [
            {"id": "st-todo", "name": "Todo"}, {"id": "st-prop", "name": "Proposed"}], "pageInfo": {"hasNextPage": false}}}],
            "pageInfo": {"hasNextPage": false}})
    }

    fn made() -> Value {
        json!({"data": {"issueCreate": {"success": true, "issue": {"id": "uuid-9", "identifier": "CLM-9"}}}})
    }

    #[test]
    fn create_proposal_sends_team_title_description_state_and_project() {
        let (c, seen) = fake(one_team(), made());
        let id = c.create_proposal("Cityloom", "Add a map test", "why\n\nDone when:\n* x\n", "Proposed", Some("proj-1")).unwrap();
        assert_eq!(id, "CLM-9");
        let seen = seen.lock().unwrap();
        let input = &seen.last().unwrap().1["input"];
        assert_eq!(input["teamId"], "team-1");
        assert_eq!(input["stateId"], "st-prop");
        assert_eq!(input["title"], "Add a map test");
        assert_eq!(input["description"], "why\n\nDone when:\n* x\n");
        assert_eq!(input["projectId"], "proj-1");
    }

    #[test]
    fn create_proposal_without_a_project_sends_none() {
        let (c, seen) = fake(one_team(), made());
        c.create_proposal("Cityloom", "t", "d", "Proposed", None).unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.last().unwrap().1["input"].get("projectId").is_none());
    }

    #[test]
    fn create_proposal_to_a_missing_state_creates_nothing() {
        let (c, seen) = fake(one_team(), made());
        let err = c.create_proposal("Cityloom", "t", "d", "Nope", None).unwrap_err().to_string();
        assert!(err.contains("Nope"), "{err}");
        assert!(seen.lock().unwrap().iter().all(|(q, _)| !q.starts_with("mutation")));
    }

    #[test]
    fn a_refused_creation_is_an_error() {
        let (c, _) = fake(one_team(), json!({"data": {"issueCreate": {"success": false, "issue": null}}}));
        assert!(c.create_proposal("Cityloom", "t", "d", "Proposed", None).is_err());
    }

    #[test]
    fn the_title_is_one_line_and_cut() {
        let (c, seen) = fake(one_team(), made());
        c.create_proposal("Cityloom", "a\nb  lin_api_SECRET", "d", "Proposed", None).unwrap();
        let seen = seen.lock().unwrap();
        let title = seen.last().unwrap().1["input"]["title"].as_str().unwrap().to_string();
        assert!(!title.contains('\n') && !title.contains("lin_api_SECRET"), "{title}");
    }

    #[test]
    fn a_missing_state_is_reported_by_state_exists() {
        let (c, _) = fake(one_team(), made());
        assert!(c.state_exists("Cityloom", "Proposed").unwrap());
        assert!(!c.state_exists("Cityloom", "Nope").unwrap());
    }

    #[test]
    fn an_unknown_team_is_an_error_for_state_exists() {
        let (c, _) = fake(json!({"nodes": [], "pageInfo": {"hasNextPage": false}}), made());
        assert!(c.state_exists("Nobody", "Proposed").is_err());
    }
}
