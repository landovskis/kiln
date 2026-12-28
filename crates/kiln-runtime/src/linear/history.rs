//! A work item's state and label history, read from Linear.
//!
//! Checked against Linear on 2026-12-28 (through the Linear MCP, which does not show the GraphQL schema):
//! - Confirmed: an issue's activity has a time, an actor, and status changes naming the old and new status, and users can
//!   be apps (the MCP's issue filters tell an `app` user from a person).
//! - Not confirmed here, taken from Linear's public GraphQL schema as known: `Issue.history(first, after)` is a
//!   connection of `IssueHistory` with `createdAt`, `actor { id app }`, `botActor { id }`, `fromState { name }`,
//!   `toState { name }`, `addedLabels { name }`, `removedLabels { name }`, and `pageInfo`. The schema was not
//!   introspected, and the order of the nodes was not confirmed: they are read as newest first and sorted by time, with
//!   a stable sort so changes of one node keep their order. Equal times from different nodes may be misordered if
//!   Linear returns oldest first.
//! - How an actor is told: a set `botActor` is an integration (`Bot`); a user with `app: true` is an app (`App`); a user
//!   with `app: false` and no `botActor` is a person (`Person`). Anything else (no actor, or no boolean `app`) is
//!   `Unknown`, never guessed to be a person. `externalUser` is not read for history: such an actor is `Unknown`.
//! - The history holds no node for the creation of an issue; a node with a `toState` and no `fromState` is its first state.

use kiln_core::history::{Actor, ActorKind, Change, HistoryEvent};
use kiln_core::tracker::WorkItemHistory;
use serde_json::{Value, json};

use super::{LinearClient, PAGE, missing, next_cursor, parse_time};
use crate::shared::source::SourceError;

impl WorkItemHistory for LinearClient {
    fn history(&self, identifier: &str) -> Result<Vec<HistoryEvent>, SourceError> {
        let query = format!(
            "query($id: String!, $after: String) {{ issue(id: $id) {{ \
             history(first: {PAGE}, after: $after) {{ \
             nodes {{ createdAt actor {{ id app }} botActor {{ id }} fromState {{ name }} toState {{ name }} \
             addedLabels {{ name }} removedLabels {{ name }} }} pageInfo {{ hasNextPage endCursor }} }} }} }}"
        );
        // Newest first, as Linear lists them: the nodes are reversed at the end, not the changes of one node.
        let mut nodes: Vec<Vec<HistoryEvent>> = Vec::new();
        let mut after: Option<String> = None;
        for pages in 1.. {
            let data = self.query(&query, json!({ "id": identifier, "after": after }))?;
            let issue = data.get("issue").filter(|i| !i.is_null()).ok_or_else(|| SourceError::NotFound(format!("no work item {identifier}")))?;
            let page = issue.get("history").ok_or_else(|| missing("issue.history"))?;
            for node in page.get("nodes").and_then(Value::as_array).ok_or_else(|| missing("history.nodes"))? {
                nodes.push(events_of(node)?);
            }
            match next_cursor(page, after.as_deref(), pages)? {
                Some(c) => after = Some(c),
                None => break,
            }
        }
        let mut events: Vec<HistoryEvent> = nodes.into_iter().rev().flatten().collect();
        events.sort_by_key(|e| e.at);
        Ok(events)
    }
}

/// The changes of one history node, in the order of the node: the state, the labels added, the labels removed. A node
/// with none of them (an assignee change) gives nothing.
fn events_of(node: &Value) -> Result<Vec<HistoryEvent>, SourceError> {
    let name = |v: &Value| v.pointer("/name").and_then(Value::as_str).map(str::to_string);
    let names = |key: &str| -> Result<Vec<String>, SourceError> {
        match node.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(list) => list.as_array().ok_or_else(|| missing(key))?.iter().map(|l| name(l).ok_or_else(|| missing(&format!("{key} name")))).collect(),
        }
    };
    let state = |key: &str| node.get(key).filter(|s| !s.is_null()).map(|s| name(s).ok_or_else(|| missing(&format!("{key} name")))).transpose();
    let (from, to) = (state("fromState")?, state("toState")?);
    let (added, removed) = (names("addedLabels")?, names("removedLabels")?);
    if to.is_none() && added.is_empty() && removed.is_empty() {
        return Ok(Vec::new());
    }
    let at = parse_time(node.get("createdAt").and_then(Value::as_str).ok_or_else(|| missing("history createdAt"))?)?;
    let actor = actor_of(node);
    let mut out = Vec::new();
    let mut push = |change| out.push(HistoryEvent { at, actor: actor.clone(), change });
    if let Some(to) = to {
        push(Change::State { from, to });
    }
    added.into_iter().for_each(|l| push(Change::LabelAdded(l)));
    removed.into_iter().for_each(|l| push(Change::LabelRemoved(l)));
    Ok(out)
}

/// Who made the change; a person only when Linear says the user is no app and no integration acted.
fn actor_of(node: &Value) -> Actor {
    let id_of = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    if let Some(bot) = node.get("botActor").filter(|b| !b.is_null()) {
        return Actor { id: id_of(bot), kind: ActorKind::Bot };
    }
    match node.get("actor").filter(|a| !a.is_null()) {
        Some(user) => {
            let kind = match user.get("app").and_then(Value::as_bool) {
                Some(true) => ActorKind::App,
                Some(false) => ActorKind::Person,
                None => ActorKind::Unknown,
            };
            Actor { id: id_of(user), kind }
        }
        None => Actor { id: String::new(), kind: ActorKind::Unknown },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::source::SecretString;
    use crate::shared::testutil::serve;

    fn client(url: String) -> LinearClient {
        LinearClient::new(url, SecretString::new("lin_api_SECRET".into()))
    }

    fn node(at: &str, actor: Value, change: Value) -> Value {
        let mut n = json!({"createdAt": at, "actor": actor, "botActor": null, "fromState": null, "toState": null, "addedLabels": [], "removedLabels": []});
        for (k, v) in change.as_object().unwrap() {
            n[k] = v.clone();
        }
        n
    }

    fn person() -> Value {
        json!({"id": "u1", "app": false})
    }

    fn page(nodes: Vec<Value>, next: Option<&str>) -> String {
        let info = json!({"hasNextPage": next.is_some(), "endCursor": next});
        json!({"data": {"issue": {"history": {"nodes": nodes, "pageInfo": info}}}}).to_string()
    }

    #[test]
    fn history_reads_every_page() {
        let url = serve(|_, req| {
            let body = if req["variables"]["after"].is_null() {
                page(vec![node("2026-12-01T10:00:02.000Z", person(), json!({"fromState": {"name": "Plan Review"}, "toState": {"name": "Todo"}}))], Some("c1"))
            } else {
                page(
                    vec![
                        node("2026-12-01T10:00:01.000Z", person(), json!({"addedLabels": [{"name": "needs-review"}]})),
                        node("2026-12-01T10:00:00.000Z", person(), json!({"toState": {"name": "Plan Review"}})),
                    ],
                    None,
                )
            };
            (200, body)
        });
        let events = client(url).history("CLM-1").unwrap();
        let shape: Vec<(i64, Change)> = events.into_iter().map(|e| (e.at, e.change)).collect();
        assert_eq!(
            shape,
            [
                (1_796_119_200_000, Change::State { from: None, to: "Plan Review".into() }),
                (1_796_119_201_000, Change::LabelAdded("needs-review".into())),
                (1_796_119_202_000, Change::State { from: Some("Plan Review".into()), to: "Todo".into() }),
            ]
        );
    }

    #[test]
    fn a_node_with_a_state_and_labels_gives_each_change() {
        let url = serve(|_, _| {
            let n = node(
                "2026-12-01T10:00:00.000Z",
                person(),
                json!({"fromState": {"name": "A"}, "toState": {"name": "B"}, "addedLabels": [{"name": "x"}], "removedLabels": [{"name": "y"}]}),
            );
            (200, page(vec![n], None))
        });
        let events = client(url).history("CLM-1").unwrap();
        assert_eq!(
            events.into_iter().map(|e| e.change).collect::<Vec<_>>(),
            [Change::State { from: Some("A".into()), to: "B".into() }, Change::LabelAdded("x".into()), Change::LabelRemoved("y".into())]
        );
    }

    #[test]
    fn a_repeated_cursor_is_an_error() {
        let url = serve(|_, req| {
            let n = node("2026-12-01T10:00:00.000Z", person(), json!({"toState": {"name": "A"}}));
            let _ = req;
            (200, page(vec![n], Some("same")))
        });
        assert!(matches!(client(url).history("CLM-1"), Err(SourceError::Malformed(_))));
    }

    #[test]
    fn a_failed_page_is_an_error_not_a_short_list() {
        let url = serve(|_, req| {
            if req["variables"]["after"].is_null() {
                (200, page(vec![node("2026-12-01T10:00:00.000Z", person(), json!({"toState": {"name": "A"}}))], Some("c1")))
            } else {
                (500, "boom".to_string())
            }
        });
        assert_eq!(client(url).history("CLM-1"), Err(SourceError::Status(500)));
    }

    #[test]
    fn an_unknown_actor_kind_is_unknown_not_person() {
        let url = serve(|_, _| {
            let change = json!({"toState": {"name": "A"}});
            let nodes = vec![
                node("2026-12-01T10:00:05.000Z", person(), change.clone()),
                node("2026-12-01T10:00:04.000Z", json!({"id": "u2"}), change.clone()),
                node("2026-12-01T10:00:03.000Z", json!({"id": "u3", "app": true}), change.clone()),
                node("2026-12-01T10:00:02.000Z", Value::Null, change.clone()),
                {
                    let mut n = node("2026-12-01T10:00:01.000Z", json!({"id": "u4", "app": false}), change.clone());
                    n["botActor"] = json!({"id": "b1"});
                    n
                },
            ];
            (200, page(nodes, None))
        });
        let kinds: Vec<(String, ActorKind)> = client(url).history("CLM-1").unwrap().into_iter().map(|e| (e.actor.id, e.actor.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("b1".to_string(), ActorKind::Bot),
                (String::new(), ActorKind::Unknown),
                ("u3".to_string(), ActorKind::App),
                ("u2".to_string(), ActorKind::Unknown),
                ("u1".to_string(), ActorKind::Person),
            ]
        );
    }

    #[test]
    fn a_missing_issue_is_not_found() {
        let url = serve(|_, _| (200, json!({"data": {"issue": null}}).to_string()));
        assert!(matches!(client(url).history("CLM-1"), Err(SourceError::NotFound(_))));
    }
}
