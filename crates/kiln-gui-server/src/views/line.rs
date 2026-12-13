//! `GET /api/line/{project}`.

use kiln_api::{Column, IssueCard, Line, LineColumn, fresh, waits_for_person};

use super::waiting_detail;
use crate::reader::ReadError;
use crate::router::App;

const COLUMNS: [Column; 7] = [
    Column::Triage,
    Column::Implement,
    Column::Review,
    Column::Merge,
    Column::HandedBack,
    Column::Done,
    Column::Other,
];

/// `Ok(None)` when no configured project has that name.
pub fn line(app: &App, project: &str) -> Result<Option<Line>, ReadError> {
    let Some(entry) = app.config.projects.iter().find(|p| p.name == project) else {
        return Ok(None);
    };
    let rows = app.reader.latest_decisions(&app.config.repo)?;
    let mut columns: Vec<LineColumn> = COLUMNS
        .iter()
        .map(|&column| LineColumn {
            column,
            cards: Vec::new(),
        })
        .collect();
    for row in rows
        .into_iter()
        .filter(|r| r.project_id == entry.linear_project_id)
    {
        let column = row.place.column();
        let card = IssueCard {
            waits_for: waits_for_person(&row.place, row.owner)
                .map(|w| waiting_detail(w).to_string()),
            key: row.identifier,
            title: row.title,
            place: row.place,
            owner: row.owner,
            pr: row.pr,
            at: row.at,
        };
        if let Some(c) = columns.iter_mut().find(|c| c.column == column) {
            c.cards.push(card);
        }
    }
    let newest = app.reader.newest_decision_at(&app.config.repo)?;
    Ok(Some(Line {
        fresh: fresh(newest, app.now(), app.config.stale_after_secs),
        project: entry.name.clone(),
        columns,
    }))
}

#[cfg(test)]
mod tests {
    use kiln_api::{Column, Line};

    use crate::router::support::*;
    use crate::testdb::TempDir;

    fn line(app: &crate::router::App, project: &str) -> Line {
        let (status, v) = get(app, &format!("/api/line/{project}"));
        assert_eq!(status, 200);
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn columns_follow_the_place_mapping() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(
            &db,
            "p1",
            "CLM-1",
            "TriageQueue",
            "intake",
            100,
            Some("one"),
        );
        put(
            &db,
            "p1",
            "CLM-2",
            "BuildImplement",
            "implement",
            101,
            Some("two"),
        );
        put(&db, "p1", "CLM-3", "ReviewOwed", "implement", 102, None);
        put(&db, "p1", "CLM-4", "InReview", "merge", 103, None);
        put(
            &db,
            "p1",
            "CLM-5",
            "WaitingForPerson",
            "implement",
            104,
            None,
        );
        put(&db, "p1", "CLM-6", "Closed", "—", 105, None);
        put(&db, "p1", "CLM-7", "Banana", "—", 106, None);
        put(&db, "p2", "CLM-8", "Plan", "intake", 107, None);
        let l = line(&app(&dir), "cityloom");
        assert_eq!(l.project, "cityloom");
        let keys = |c: Column| {
            l.columns
                .iter()
                .find(|x| x.column == c)
                .unwrap()
                .cards
                .iter()
                .map(|k| k.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(Column::Triage), ["CLM-1"]);
        assert_eq!(keys(Column::Implement), ["CLM-2"]);
        assert_eq!(keys(Column::Review), ["CLM-3"]);
        assert_eq!(keys(Column::Merge), ["CLM-4"]);
        assert_eq!(keys(Column::HandedBack), ["CLM-5"]);
        assert_eq!(keys(Column::Done), ["CLM-6"]);
        assert_eq!(keys(Column::Other), ["CLM-7"]);
        let card = &l.columns[0].cards[0];
        assert_eq!((card.title.as_deref(), card.at), (Some("one"), 100));
    }

    #[test]
    fn unknown_project_is_404() {
        let dir = TempDir::new();
        let (status, v) = get(&app(&dir), "/api/line/nope");
        assert_eq!(status, 404);
        assert_eq!(v["error"], "not found");
    }

    #[test]
    fn waits_for_text_names_you_for_approval_and_handback() {
        let dir = TempDir::new();
        let db = db(&dir);
        put(&db, "p1", "CLM-1", "InReview", "merge", 100, None);
        put(
            &db,
            "p1",
            "CLM-2",
            "WaitingForPerson",
            "implement",
            100,
            None,
        );
        put(&db, "p1", "CLM-3", "InReview", "deploy", 100, None);
        let l = line(&app(&dir), "cityloom");
        let waits = |k: &str| {
            l.columns
                .iter()
                .flat_map(|c| &c.cards)
                .find(|c| c.key == k)
                .unwrap()
                .waits_for
                .clone()
        };
        assert_eq!(
            waits("CLM-1").as_deref(),
            Some("PR awaiting your approval on GitHub")
        );
        assert_eq!(
            waits("CLM-2").as_deref(),
            Some("Handed back: decide whether the code, the plan or a test is wrong")
        );
        assert_eq!(waits("CLM-3"), None);
    }
}
