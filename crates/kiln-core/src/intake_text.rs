//! The texts of the records the intake posts, laid out as the skills post them.

use crate::triage::{Flow, TriageResult};

/// The feasible record: `Flow:` is its second non-blank line and `From:` its
/// third, as the triage skill's **Reading `From:`** demands. A newline or CR
/// in `from_state` becomes a space, so a state name never adds a line.
pub fn triage_feasible(flow: Flow, from_state: &str, r: &TriageResult) -> String {
    let flow = match flow {
        Flow::Code => "code",
        Flow::Docs => "docs",
        Flow::Tests => "tests",
    };
    let from: String = from_state
        .chars()
        .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
        .collect();
    format!(
        "**Factory \u{b7} triage: feasible**\nFlow: {flow}\nFrom: {from}\n\n## How to build\n{}\n\n## How to test\n{}\n\n## How to exercise\n{}\n",
        r.how_to_build.trim(),
        r.how_to_test.trim(),
        r.how_to_exercise.trim()
    )
}

/// Reads a `triage_feasible` body back: the flow and the three texts (build, test, exercise).
/// The layout is the one `triage_feasible` writes: the header, `Flow:`, `From:`, then the three
/// `## How to ...` headings. The FIRST occurrence of each heading, in order, ends the section before it, so a
/// text that itself holds a later heading line is cut there; `None` for a body that does not have that layout.
pub fn parse_feasible(body: &str) -> Option<(Flow, [String; 3])> {
    let mut lines = body.lines().filter(|l| !l.trim().is_empty());
    if lines.next()?.trim_end() != "**Factory \u{b7} triage: feasible**" {
        return None;
    }
    let flow = match lines.next()?.strip_prefix("Flow: ")?.trim_end() {
        "code" => Flow::Code,
        "docs" => Flow::Docs,
        "tests" => Flow::Tests,
        _ => return None,
    };
    lines.next()?.strip_prefix("From: ")?;
    let rest = body.split_once("\n## How to build\n")?.1;
    let (build, rest) = rest.split_once("\n## How to test\n")?;
    let (test, exercise) = rest.split_once("\n## How to exercise\n")?;
    let text = |t: &str| t.trim().to_string();
    Some((flow, [text(build), text(test), text(exercise)]))
}

/// A station's hand-back: the header, then the question or reason.
pub fn handed_back(station: &str, text: &str) -> String {
    format!(
        "**Factory \u{b7} handed back** ({station})\n\n{}\n",
        text.trim()
    )
}

/// The plan's record: the header, then the plan as the model wrote it.
pub fn plan(plan: &str) -> String {
    format!("**Factory \u{b7} plan**\n\n{}\n", plan.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Comment, Flow as RFlow, RecordKind, parse_record};

    fn result(flow: Flow) -> TriageResult {
        TriageResult {
            verdict: crate::triage::Verdict::Feasible,
            flow,
            how_to_build: "build it".into(),
            how_to_test: "test it".into(),
            how_to_exercise: "exercise it".into(),
            question: None,
        }
    }

    fn kind(body: &str) -> Option<RecordKind> {
        parse_record(&Comment {
            id: "c".into(),
            author: "a".into(),
            created_at: 1,
            body: body.into(),
        })
        .map(|r| r.kind)
    }

    #[test]
    fn the_feasible_record_has_flow_second_and_from_third_non_blank_line() {
        let t = triage_feasible(Flow::Docs, "Todo", &result(Flow::Docs));
        let lines: Vec<&str> = t.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines[0], "**Factory \u{b7} triage: feasible**");
        assert_eq!(lines[1], "Flow: docs");
        assert_eq!(lines[2], "From: Todo");
        assert_eq!(
            t,
            "**Factory \u{b7} triage: feasible**\nFlow: docs\nFrom: Todo\n\n## How to build\nbuild it\n\n## How to test\ntest it\n\n## How to exercise\nexercise it\n"
        );
    }

    #[test]
    fn parse_record_reads_the_flow_back() {
        for (flow, want) in [
            (Flow::Code, RFlow::Code),
            (Flow::Docs, RFlow::Docs),
            (Flow::Tests, RFlow::Tests),
        ] {
            let t = triage_feasible(flow, "Todo", &result(flow));
            assert_eq!(kind(&t), Some(RecordKind::TriageFeasible { flow: want }));
        }
    }

    #[test]
    fn parse_record_reads_a_handed_back_station() {
        assert_eq!(
            kind(&handed_back("triage", "Which one?")),
            Some(RecordKind::HandedBack {
                station: "triage".into()
            })
        );
        assert_eq!(
            handed_back("plan", "  why \n"),
            "**Factory \u{b7} handed back** (plan)\n\nwhy\n"
        );
    }

    #[test]
    fn parse_record_reads_the_plan_header() {
        assert_eq!(kind(&plan("# Plan\n")), Some(RecordKind::Plan));
        assert_eq!(
            plan("\n  # Plan\n\n"),
            "**Factory \u{b7} plan**\n\n# Plan\n"
        );
    }

    #[test]
    fn a_from_state_with_a_newline_is_rejected_by_the_caller_contract() {
        let t = triage_feasible(Flow::Code, "To\ndo\r\nnow\rx", &result(Flow::Code));
        let lines: Vec<&str> = t.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines[2], "From: To do  now x");
        assert!(!t.contains('\r'));
        assert_eq!(lines[3], "## How to build");
    }

    #[test]
    fn the_texts_contain_the_models_text_verbatim_after_the_header() {
        let body = "intro\n**Factory \u{b7} plan**\nmore";
        let t = plan(body);
        assert_eq!(t, format!("**Factory \u{b7} plan**\n\n{body}\n"));
        assert_eq!(kind(&t), Some(RecordKind::Plan));
        assert_eq!(t.lines().filter(|l| l.starts_with("**Factory")).count(), 2);
        let h = handed_back("plan", "**Factory \u{b7} plan**");
        assert_eq!(
            kind(&h),
            Some(RecordKind::HandedBack {
                station: "plan".into()
            })
        );
        assert!(h.ends_with("\n\n**Factory \u{b7} plan**\n"));
    }

    #[test]
    fn parse_feasible_round_trips_all_three_flows() {
        for flow in [Flow::Code, Flow::Docs, Flow::Tests] {
            let t = triage_feasible(flow, "Todo", &result(flow));
            assert_eq!(
                parse_feasible(&t),
                Some((
                    flow,
                    [
                        "build it".to_string(),
                        "test it".to_string(),
                        "exercise it".to_string()
                    ]
                ))
            );
        }
    }

    #[test]
    fn parse_feasible_takes_the_first_heading_of_each_in_order() {
        // Chosen: a heading line inside the build text ends the build section there. The texts a model writes
        // do not hold these headings; a cut text is better than a wrong flow.
        let mut r = result(Flow::Code);
        r.how_to_build = "a\n## How to test\nnot the test".into();
        let (_, texts) = parse_feasible(&triage_feasible(Flow::Code, "Todo", &r)).unwrap();
        assert_eq!(texts[0], "a");
        assert_eq!(texts[1], "not the test\n\n## How to test\ntest it".trim());
    }

    #[test]
    fn parse_feasible_is_none_for_a_malformed_body() {
        let good = triage_feasible(Flow::Code, "Todo", &result(Flow::Code));
        assert_eq!(parse_feasible(""), None);
        assert_eq!(
            parse_feasible(&good.replace("Flow: code", "Flow: mystery")),
            None
        );
        assert_eq!(parse_feasible(&good.replace("From: Todo\n", "")), None);
        assert_eq!(
            parse_feasible(&good.replace("## How to exercise", "## Exercise")),
            None
        );
        assert_eq!(parse_feasible(&handed_back("triage", "q")), None);
    }
}
