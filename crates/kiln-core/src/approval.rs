//! A person's approval of a pull request's head, read from its reviews.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

/// One review, as the REST `pulls/<n>/reviews` array gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub user_id: u64,
    pub login: String,
    pub user_type: String,
    pub association: String,
    pub state: ReviewState,
    pub commit_id: String,
    /// Seconds since the Unix epoch; 0 for a pending review, which has none.
    pub submitted_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Person { login: String },
    Waits(Wait),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    NoApprovalOfThisHead,
    ChangesRequested(Vec<String>),
}

/// Reads the REST array of reviews. An unknown `state` or a missing field is an error.
pub fn parse_reviews(json: &str) -> Result<Vec<Review>, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("reviews are not JSON: {e}"))?;
    let array = v.as_array().ok_or("reviews are not an array")?;
    array
        .iter()
        .enumerate()
        .map(|(i, r)| parse_review(r).map_err(|e| format!("review {i}: {e}")))
        .collect()
}

fn parse_review(r: &serde_json::Value) -> Result<Review, String> {
    fn text(v: &serde_json::Value, field: &str) -> Result<String, String> {
        v.get(field)
            .and_then(|f| f.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("no `{field}`"))
    }
    let user = r.get("user").filter(|u| u.is_object()).ok_or("no `user`")?;
    let user_id = user
        .get("id")
        .and_then(|i| i.as_u64())
        .ok_or("no `user.id`")?;
    let state = match text(r, "state")?.as_str() {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "COMMENTED" => ReviewState::Commented,
        "DISMISSED" => ReviewState::Dismissed,
        "PENDING" => ReviewState::Pending,
        other => return Err(format!("unknown state `{other}`")),
    };
    // A pending review is not submitted yet and has no time.
    let submitted_at = match (r.get("submitted_at").and_then(|s| s.as_str()), state) {
        (Some(s), _) => parse_time(s)?,
        (None, ReviewState::Pending) => 0,
        (None, _) => return Err("no `submitted_at`".into()),
    };
    Ok(Review {
        user_id,
        login: text(user, "login").map_err(|e| format!("user: {e}"))?,
        user_type: text(user, "type").map_err(|e| format!("user: {e}"))?,
        association: text(r, "author_association")?,
        state,
        commit_id: text(r, "commit_id")?,
        submitted_at,
    })
}

/// `2026-12-05T14:00:02Z` as seconds since the epoch.
pub fn parse_time(s: &str) -> Result<i64, String> {
    let bad = || format!("bad time `{s}`");
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return Err(bad());
    }
    let n = |r: std::ops::Range<usize>| s[r].parse::<i64>().map_err(|_| bad());
    let (y, m, d, h, mi, sec) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return Err(bad());
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Ok(days * 86_400 + h * 3600 + mi * 60 + sec)
}

/// Each reviewer's latest submitted review that is not a comment (a pending review is not submitted).
fn latest_per_reviewer(reviews: &[Review]) -> Vec<&Review> {
    let mut latest: BTreeMap<u64, &Review> = BTreeMap::new();
    for r in reviews
        .iter()
        .filter(|r| !matches!(r.state, ReviewState::Commented | ReviewState::Pending))
    {
        match latest.get(&r.user_id) {
            Some(prev) if prev.submitted_at > r.submitted_at => {}
            _ => {
                latest.insert(r.user_id, r);
            }
        }
    }
    latest.into_values().collect()
}

/// The logins whose latest non-`Commented` review is `ChangesRequested`.
pub fn changes_requested(reviews: &[Review]) -> Vec<String> {
    latest_per_reviewer(reviews)
        .into_iter()
        .filter(|r| r.state == ReviewState::ChangesRequested)
        .map(|r| r.login.clone())
        .collect()
}

/// Whether a person approves `head` of a pull request by `pr_author`.
pub fn approval(reviews: &[Review], head: &str, pr_author: &str) -> Approval {
    let blocking = changes_requested(reviews);
    if !blocking.is_empty() {
        return Approval::Waits(Wait::ChangesRequested(blocking));
    }
    // Only a full sha names a head.
    if head.len() != 40 {
        return Approval::Waits(Wait::NoApprovalOfThisHead);
    }
    latest_per_reviewer(reviews)
        .into_iter()
        .filter(|r| {
            r.state == ReviewState::Approved
                && r.commit_id == head
                && matches!(r.association.as_str(), "OWNER" | "MEMBER" | "COLLABORATOR")
                && r.user_type != "Bot"
                && !r.login.eq_ignore_ascii_case(pr_author)
        })
        .max_by_key(|r| r.submitted_at)
        .map_or(Approval::Waits(Wait::NoApprovalOfThisHead), |r| {
            Approval::Person {
                login: r.login.clone(),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "92a9077b0000000000000000000000000000abcd";
    const OLD: &str = "1111111100000000000000000000000000000000";

    fn review(user_id: u64, login: &str, state: ReviewState, commit: &str, at: i64) -> Review {
        Review {
            user_id,
            login: login.into(),
            user_type: "User".into(),
            association: "MEMBER".into(),
            state,
            commit_id: commit.into(),
            submitted_at: at,
        }
    }

    fn person(login: &str) -> Approval {
        Approval::Person {
            login: login.into(),
        }
    }

    #[test]
    fn approved_by_a_member_at_the_head() {
        let r = [review(1, "bob", ReviewState::Approved, HEAD, 10)];
        assert_eq!(approval(&r, HEAD, "alice"), person("bob"));
        for assoc in ["OWNER", "MEMBER", "COLLABORATOR"] {
            let mut r = r.clone();
            r[0].association = assoc.into();
            assert_eq!(approval(&r, HEAD, "alice"), person("bob"), "{assoc}");
        }
    }

    #[test]
    fn an_approval_of_an_older_head_does_not_count() {
        let r = [review(1, "bob", ReviewState::Approved, OLD, 10)];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn no_reviews_wait_for_an_approval() {
        assert_eq!(
            approval(&[], HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn a_bot_or_the_author_cannot_approve() {
        let mut bot = review(1, "ci[bot]", ReviewState::Approved, HEAD, 10);
        bot.user_type = "Bot".into();
        assert_eq!(
            approval(&[bot], HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
        let own = review(2, "alice", ReviewState::Approved, HEAD, 10);
        assert_eq!(
            approval(&[own], HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
        let own = review(2, "Alice", ReviewState::Approved, HEAD, 10);
        assert_eq!(
            approval(&[own], HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn an_outside_contributor_cannot_approve() {
        for assoc in [
            "CONTRIBUTOR",
            "NONE",
            "FIRST_TIMER",
            "FIRST_TIME_CONTRIBUTOR",
            "MANNEQUIN",
            "",
        ] {
            let mut r = review(1, "bob", ReviewState::Approved, HEAD, 10);
            r.association = assoc.into();
            assert_eq!(
                approval(&[r], HEAD, "alice"),
                Approval::Waits(Wait::NoApprovalOfThisHead),
                "{assoc}"
            );
        }
    }

    #[test]
    fn latest_review_per_reviewer_wins() {
        let r = [
            review(1, "bob", ReviewState::Approved, HEAD, 10),
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 20),
        ];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::ChangesRequested(vec!["bob".into()]))
        );
        // Listed out of order, the later one still wins.
        let r = [
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 20),
            review(1, "bob", ReviewState::Approved, HEAD, 10),
        ];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::ChangesRequested(vec!["bob".into()]))
        );
        // Changes requested, then approved: the approval is the latest.
        let r = [
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 10),
            review(1, "bob", ReviewState::Approved, HEAD, 20),
        ];
        assert_eq!(approval(&r, HEAD, "alice"), person("bob"));
    }

    #[test]
    fn a_comment_after_an_approval_changes_nothing() {
        let r = [
            review(1, "bob", ReviewState::Approved, HEAD, 10),
            review(1, "bob", ReviewState::Commented, HEAD, 20),
        ];
        assert_eq!(approval(&r, HEAD, "alice"), person("bob"));
        let r = [
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 10),
            review(1, "bob", ReviewState::Commented, HEAD, 20),
        ];
        assert_eq!(changes_requested(&r), vec!["bob".to_string()]);
    }

    #[test]
    fn one_reviewer_requesting_changes_blocks_another_approval() {
        let r = [
            review(1, "bob", ReviewState::Approved, HEAD, 10),
            review(2, "carol", ReviewState::ChangesRequested, HEAD, 20),
        ];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::ChangesRequested(vec!["carol".into()]))
        );
    }

    #[test]
    fn a_dismissed_approval_does_not_count() {
        let r = [
            review(1, "bob", ReviewState::Approved, HEAD, 10),
            review(1, "bob", ReviewState::Dismissed, HEAD, 20),
        ];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
        // A dismissed request for changes no longer blocks.
        let r = [
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 10),
            review(1, "bob", ReviewState::Dismissed, HEAD, 20),
            review(2, "carol", ReviewState::Approved, HEAD, 30),
        ];
        assert_eq!(approval(&r, HEAD, "alice"), person("carol"));
    }

    #[test]
    fn a_pending_review_counts_for_nothing() {
        let r = [
            review(1, "bob", ReviewState::Approved, HEAD, 10),
            review(1, "bob", ReviewState::Pending, HEAD, 0),
        ];
        assert_eq!(approval(&r, HEAD, "alice"), person("bob"));
        let r = [review(1, "bob", ReviewState::Pending, HEAD, 0)];
        assert_eq!(
            approval(&r, HEAD, "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn a_short_sha_never_matches() {
        let r = [review(1, "bob", ReviewState::Approved, "92a9077", 10)];
        assert_eq!(
            approval(&r, "92a9077", "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
        let r = [review(1, "bob", ReviewState::Approved, HEAD, 10)];
        assert_eq!(
            approval(&r, "92a9077", "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
        assert_eq!(
            approval(&r, "", "alice"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn changes_requested_lists_each_login_once() {
        let r = [
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 10),
            review(1, "bob", ReviewState::ChangesRequested, HEAD, 20),
            review(2, "carol", ReviewState::ChangesRequested, HEAD, 5),
        ];
        assert_eq!(
            changes_requested(&r),
            vec!["bob".to_string(), "carol".to_string()]
        );
    }

    const CHANGES_THEN_APPROVED: &str =
        include_str!("../tests/fixtures/reviews-changes-requested-then-approved.json");
    const APPROVED_TWICE: &str = include_str!("../tests/fixtures/reviews-approved-twice.json");

    #[test]
    fn parse_reviews_reads_a_real_fixture() {
        let r = parse_reviews(CHANGES_THEN_APPROVED).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].state, ReviewState::ChangesRequested);
        assert_eq!(r[1].state, ReviewState::Approved);
        assert_eq!(r[1].login, "alandovskis");
        assert_eq!(r[1].user_id, 61091411);
        assert_eq!(r[1].user_type, "User");
        assert_eq!(r[1].association, "MEMBER");
        assert_eq!(r[1].commit_id.len(), 40);
        // 2026-12-05T14:00:02Z is 1796479202; the approval came 2h34m59s later.
        assert_eq!(r[0].submitted_at, 1_796_479_202);
        assert_eq!(
            r[1].submitted_at - r[0].submitted_at,
            2 * 3600 + 34 * 60 + 59
        );
        // The later approval of the head wins over the earlier request for changes.
        assert_eq!(
            approval(&r, &r[1].commit_id, "someone-else"),
            person("alandovskis")
        );
        assert_eq!(
            approval(&r, &r[1].commit_id, "alandovskis"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn a_later_approval_of_a_new_head_replaces_an_older_one() {
        let r = parse_reviews(APPROVED_TWICE).unwrap();
        assert_eq!(r.len(), 2);
        assert_ne!(r[0].commit_id, r[1].commit_id);
        assert_eq!(approval(&r, &r[1].commit_id, "x"), person("alandovskis"));
        assert_eq!(
            approval(&r, &r[0].commit_id, "x"),
            Approval::Waits(Wait::NoApprovalOfThisHead)
        );
    }

    #[test]
    fn parse_reviews_rejects_an_unknown_state() {
        let json = r#"[{"user":{"id":1,"login":"a","type":"User"},"author_association":"MEMBER","state":"MAYBE","commit_id":"abc","submitted_at":"2026-12-05T14:00:02Z"}]"#;
        let e = parse_reviews(json).unwrap_err();
        assert!(e.contains("MAYBE"), "{e}");
    }

    #[test]
    fn parse_reviews_rejects_a_missing_field_and_bad_json() {
        let ok = r#"{"user":{"id":1,"login":"a","type":"User"},"author_association":"MEMBER","state":"APPROVED","commit_id":"abc","submitted_at":"2026-12-05T14:00:02Z"}"#;
        assert_eq!(parse_reviews(&format!("[{ok}]")).unwrap().len(), 1);
        assert_eq!(parse_reviews("[]").unwrap(), vec![]);
        for field in [
            "user",
            "author_association",
            "state",
            "commit_id",
            "submitted_at",
        ] {
            let mut v: serde_json::Value = serde_json::from_str(ok).unwrap();
            v.as_object_mut().unwrap().remove(field);
            assert!(parse_reviews(&format!("[{v}]")).is_err(), "{field}");
        }
        for sub in ["id", "login", "type"] {
            let mut v: serde_json::Value = serde_json::from_str(ok).unwrap();
            v["user"].as_object_mut().unwrap().remove(sub);
            assert!(parse_reviews(&format!("[{v}]")).is_err(), "user.{sub}");
        }
        assert!(parse_reviews("{}").is_err());
        assert!(parse_reviews("not json").is_err());
        assert!(
            parse_reviews(&format!(
                "[{}]",
                ok.replace("2026-12-05T14:00:02Z", "yesterday")
            ))
            .is_err()
        );
    }

    #[test]
    fn a_pending_review_may_have_no_submission_time() {
        let json = r#"[{"user":{"id":1,"login":"a","type":"User"},"author_association":"MEMBER","state":"PENDING","commit_id":"abc"}]"#;
        let r = parse_reviews(json).unwrap();
        assert_eq!((r[0].state, r[0].submitted_at), (ReviewState::Pending, 0));
    }
}
