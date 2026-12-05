//! Treadle's write path to Linear: comments, states and labels.

use serde_json::{Value, json};

use crate::linear::LinearClient;
use crate::source::SourceError;

/// Writes to an issue, found by its full identifier (`CLM-95`).
pub trait IssueWriter {
    fn post_comment(&self, identifier: &str, body: &str) -> Result<(), SourceError>;
    /// Moves the issue to the state of that name in its team.
    fn set_state(&self, identifier: &str, state: &str) -> Result<(), SourceError>;
    /// Adds the label of that name, keeping the issue's other labels.
    fn add_label(&self, identifier: &str, label: &str) -> Result<(), SourceError>;
    /// Removes the label of that name; an absent label is not an error.
    fn remove_label(&self, identifier: &str, label: &str) -> Result<(), SourceError>;
}

/// A list of `{ id name }` nodes; `hasNextPage` is asked so a cut list is seen.
const LIST: &str = "{ nodes { id name } pageInfo { hasNextPage } }";

const COMMENT: &str = "mutation($issueId: String!, $body: String!) { commentCreate(input: { issueId: $issueId, body: $body }) { success } }";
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
    fn lookup(&self, identifier: &str, fields: &str, extra: &str) -> Result<Value, SourceError> {
        let data = self.query(&format!("query($id: String!) {{ issue(id: $id) {{ id {fields} }} {extra} }}"), json!({ "id": identifier }))?;
        if data.pointer("/issue/id").and_then(Value::as_str).is_none() {
            return Err(SourceError::Malformed(format!("no issue {identifier}")));
        }
        Ok(data)
    }

    fn issue_id(data: &Value) -> &str {
        data.pointer("/issue/id").and_then(Value::as_str).unwrap_or_default()
    }

    /// Sends a mutation; only its own field, `field`, answering `success: true` is accepted.
    fn mutate(&self, query: &str, variables: Value, field: &str) -> Result<(), SourceError> {
        let data = self.query(query, variables)?;
        match data.pointer(&format!("/{field}/success")).and_then(Value::as_bool) {
            Some(true) => Ok(()),
            Some(false) => Err(SourceError::Malformed(format!("{field} was refused"))),
            None => Err(SourceError::Malformed(format!("no {field} in the answer"))),
        }
    }

    fn update(&self, data: &Value, input: Value) -> Result<(), SourceError> {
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
        let Some(id) = by_name(&held, label, "label on the issue")? else { return Ok(()) };
        self.update(&data, json!({ "removedLabelIds": [id] }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SecretString;
    use crate::testutil::serve;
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
