//! Telling a person a work item waits for them: assign it, and mention them in a comment.
//!
//! Checked against Linear's documentation on 2026-12-28 (through the Linear MCP's documentation search and tool schemas):
//! - Confirmed: Linear documents `@[displayName](userId)` as the syntax "to mention Linear user accounts" in comments
//!   made by its Zapier integration, which writes comments through the public API; and the MCP's comment body is
//!   Markdown that accepts `<user id="..." />` tags for mentions. A mention notifies the person ("A team member
//!   mentions you in a comment").
//! - Not confirmed: that the GraphQL `commentCreate` `body` renders `@[displayName](userId)` as a mention (no page of
//!   the documentation says so for the raw API, and no comment was written to find out: that would name a person on a
//!   real work item). It is used on the strength of the Zapier page. If Linear shows it as plain text, the person is
//!   still named and the work item is still assigned to them, but is not notified by the mention.
//! - Not confirmed: `users(filter: {email: {eq: $email}})` and `issueUpdate(input: {assigneeId})`. They are taken from
//!   Linear's public GraphQL schema as known (`UserFilter.email` is a string comparator, `IssueUpdateInput.assigneeId`);
//!   the documentation search does not show the schema. A wrong query comes back as an error, which refuses the
//!   notification: nothing is guessed, and an email that matches no user, or more than one, is an error.

use kiln_core::tracker::{Assignee, Notifier};
use serde_json::{Value, json};

use super::LinearClient;
use super::write::COMMENT;
use crate::shared::source::SourceError;

/// The query and its argument are in Linear's published schema (read on 2026-12-29); `email` and `active` are taken from the
/// schema as known. No user was looked up live.
const USER_BY_ID: &str = "query($id: String!) { user(id: $id) { email active } }";

const USER: &str = "query($email: String!) { users(first: 2, filter: { email: { eq: $email } }) { nodes { id displayName } pageInfo { hasNextPage } } }";

impl LinearClient {
    /// The one user with that email: `(id, displayName)`. None or several is [`SourceError::NotFound`].
    fn user_by_email(&self, email: &str) -> Result<(String, String), SourceError> {
        let data = self.query(USER, json!({ "email": email }))?;
        let nodes = data.pointer("/users/nodes").and_then(Value::as_array).ok_or_else(|| SourceError::Malformed("users: missing".to_string()))?;
        let more = data.pointer("/users/pageInfo/hasNextPage").and_then(Value::as_bool).unwrap_or(false);
        match (nodes.as_slice(), more) {
            ([], _) => Err(SourceError::NotFound("no Linear user has that email".to_string())),
            ([user], false) => {
                let field = |k: &str| user.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
                match (field("id"), field("displayName")) {
                    (Some(id), Some(name)) => Ok((id, name)),
                    _ => Err(SourceError::Malformed("users: a user without an id or a display name".to_string())),
                }
            }
            _ => Err(SourceError::NotFound("more than one Linear user has that email, so it names nobody".to_string())),
        }
    }
}

impl Notifier for LinearClient {
    fn assign_if_unassigned(&self, id: &str, person_email: &str) -> Result<Assignee, SourceError> {
        let (user_id, _) = self.user_by_email(person_email)?;
        let data = self.lookup(id, "assignee { id email }", "")?;
        match data.pointer("/issue/assignee").filter(|a| !a.is_null()) {
            None => {
                self.update(&data, json!({ "assigneeId": user_id }))?;
                Ok(Assignee::Assigned)
            }
            Some(a) if a.get("id").and_then(Value::as_str) == Some(user_id.as_str()) => Ok(Assignee::Assigned),
            Some(a) => match a.get("email").and_then(Value::as_str) {
                Some(email) => Ok(Assignee::AlreadyAssignedTo { email: email.to_string() }),
                None => Err(SourceError::Malformed("the assignee has no email".to_string())),
            },
        }
    }

    fn mention(&self, id: &str, person_email: &str, text: &str) -> Result<(), SourceError> {
        let (user_id, name) = self.user_by_email(person_email)?;
        let data = self.lookup(id, "", "")?;
        let body = format!("{text}\n\n@[{name}]({user_id})");
        self.mutate(COMMENT, json!({ "issueId": LinearClient::issue_id(&data), "body": body }), "commentCreate")
    }

    fn email_of(&self, user_id: &str) -> Result<String, SourceError> {
        let data = self.query(USER_BY_ID, json!({ "id": user_id }))?;
        let user = data.get("user").filter(|u| u.get("active") == Some(&Value::Bool(true)));
        let email = user.and_then(|u| u.get("email")).and_then(Value::as_str).filter(|e| !e.is_empty());
        let email = email.ok_or_else(|| SourceError::NotFound("no active Linear user with an email has that id".to_string()))?;
        // A notification names people by email, so one that does not lead back to them is of no use.
        let (named, _) = self.user_by_email(email)?;
        if named != user_id {
            return Err(SourceError::NotFound("their email is another Linear user's".to_string()));
        }
        Ok(email.to_string())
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

    /// A server that answers the user lookup, the issue lookup (with `assignee`) and the mutations, and records each request.
    fn server(users: Value, assignee: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let url = serve(move |_, req| {
            log.lock().unwrap().push(req.clone());
            let q = req["query"].as_str().unwrap_or_default();
            let body = if q.contains("users(") {
                json!({"data": {"users": {"nodes": users, "pageInfo": {"hasNextPage": false}}}})
            } else if q.contains("commentCreate") {
                json!({"data": {"commentCreate": {"success": true}}})
            } else if q.contains("issueUpdate") {
                json!({"data": {"issueUpdate": {"success": true}}})
            } else {
                json!({"data": {"issue": {"id": "uuid-1", "assignee": assignee}}})
            };
            (200, body.to_string())
        });
        (url, seen)
    }

    fn ada() -> Value {
        json!([{"id": "u-ada", "displayName": "ada"}])
    }

    fn mutations(seen: &Arc<Mutex<Vec<Value>>>, name: &str) -> Vec<Value> {
        seen.lock().unwrap().iter().filter(|r| r["query"].as_str().unwrap_or_default().contains(name)).cloned().collect()
    }

    #[test]
    fn an_unassigned_item_is_assigned() {
        let (url, seen) = server(ada(), Value::Null);
        assert_eq!(client(url).assign_if_unassigned("CLM-1", "ada@example.com").unwrap(), Assignee::Assigned);
        let updates = mutations(&seen, "issueUpdate");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["variables"]["input"], json!({"assigneeId": "u-ada"}));
        let lookups = mutations(&seen, "users(");
        assert_eq!(lookups[0]["variables"]["email"], "ada@example.com");
    }

    #[test]
    fn an_assigned_item_is_kept_and_reported() {
        let (url, seen) = server(ada(), json!({"id": "u-bo", "email": "bo@example.com"}));
        assert_eq!(client(url).assign_if_unassigned("CLM-1", "ada@example.com").unwrap(), Assignee::AlreadyAssignedTo { email: "bo@example.com".to_string() });
        assert!(mutations(&seen, "issueUpdate").is_empty());
    }

    #[test]
    fn an_item_already_assigned_to_the_person_is_assigned() {
        let (url, seen) = server(ada(), json!({"id": "u-ada", "email": "ada@example.com"}));
        assert_eq!(client(url).assign_if_unassigned("CLM-1", "ada@example.com").unwrap(), Assignee::Assigned);
        assert!(mutations(&seen, "issueUpdate").is_empty());
    }

    #[test]
    fn an_unknown_email_is_an_error() {
        let (url, seen) = server(json!([]), Value::Null);
        assert!(matches!(client(url.clone()).assign_if_unassigned("CLM-1", "x@example.com"), Err(SourceError::NotFound(_))));
        let why = client(url).mention("CLM-1", "x@example.com", "hi").unwrap_err();
        assert!(matches!(&why, SourceError::NotFound(m) if m.starts_with("no Linear user")), "{why}");
        assert!(mutations(&seen, "issueUpdate").is_empty() && mutations(&seen, "commentCreate").is_empty());
    }

    #[test]
    fn a_mention_posts_a_comment_naming_the_person() {
        let (url, seen) = server(ada(), Value::Null);
        client(url).mention("CLM-1", "ada@example.com", "**Factory \u{b7} reminder** (In Review)\nWaiting.").unwrap();
        let comments = mutations(&seen, "commentCreate");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["variables"]["issueId"], "uuid-1");
        assert_eq!(comments[0]["variables"]["body"], "**Factory \u{b7} reminder** (In Review)\nWaiting.\n\n@[ada](u-ada)");
    }

    #[test]
    fn two_users_with_the_email_are_an_error() {
        let (url, _) = server(json!([{"id": "a", "displayName": "a"}, {"id": "b", "displayName": "b"}]), Value::Null);
        assert!(matches!(client(url).assign_if_unassigned("CLM-1", "ada@example.com"), Err(SourceError::NotFound(_))));
    }

    #[test]
    fn an_active_users_email_is_found_by_their_id_when_it_names_them_alone() {
        let ask = |user: Value, named: Value| {
            let url = serve(move |_, req| {
                if req["query"].as_str().unwrap().contains("users(") {
                    assert_eq!(req["variables"], json!({"email": "ada@example.com"}));
                    return (200, json!({"data": {"users": {"nodes": named, "pageInfo": {"hasNextPage": false}}}}).to_string());
                }
                assert_eq!(req["variables"], json!({"id": "u-ada"}));
                (200, json!({"data": {"user": user}}).to_string())
            });
            client(url).email_of("u-ada")
        };
        let active = || json!({"email": "ada@example.com", "active": true});
        assert_eq!(ask(active(), ada()).unwrap(), "ada@example.com");
        for user in
            [json!(null), json!({"email": "ada@example.com", "active": false}), json!({"email": "ada@example.com"}), json!({"email": "", "active": true})]
        {
            assert!(matches!(ask(user.clone(), ada()), Err(SourceError::NotFound(_))), "{user}");
        }
        // An email that a notification could not find them by is none: nobody has it, somebody else has, or several have.
        let bo = json!({"id": "u-bo", "displayName": "bo"});
        for named in [json!([]), json!([bo]), json!([ada()[0], bo])] {
            assert!(matches!(ask(active(), named.clone()), Err(SourceError::NotFound(_))), "{named}");
        }
        // Not read is not the same as nobody.
        assert!(matches!(ask(active(), json!(null)), Err(SourceError::Malformed(_))));
    }
}
