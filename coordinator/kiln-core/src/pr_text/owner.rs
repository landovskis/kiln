//! The PR body's `### Product owner` block: built for an accepted head, put under `## Reviewers` or taken out. Nothing else of the
//! body is touched, byte for byte; a body whose block cannot be told surely is refused, never guessed at.

use super::*;

/// The most characters of the verdict the block shows (the record on the issue holds all of it).
const VERDICT_SHOWN: usize = 20_000;

/// The block that says the product owner accepted `head`: the screenshots' links (published acceptance files only: a link that is
/// not a plain https one is refused) and the record's verdict in a collapsed `<details>`.
pub fn owner_block(head: &str, links: &[String], verdict_json: &str) -> Result<String, String> {
    if !matches!(head.len(), 40 | 64)
        || !head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!("{head:?} is not a full commit id"));
    }
    let mut out = format!("{OWNER_HEADING}\nAccepted `{head}`.\n");
    if !links.is_empty() {
        out.push_str("\nScreenshots:\n");
        for link in links {
            let url = ok_url(link).ok_or_else(|| {
                format!("{link:?} is not a plain https link, so the block does not show it")
            })?;
            out.push_str(&format!("- {url}\n"));
        }
    }
    let verdict = match verdict_json.trim_end().char_indices().nth(VERDICT_SHOWN) {
        Some((at, _)) => format!("{}\n[cut]", &verdict_json.trim_end()[..at]),
        None => verdict_json.trim_end().to_string(),
    };
    // A line of the verdict that begins `## ` would end the block for whoever reads the body.
    let verdict = verdict
        .lines()
        .map(|l| {
            if l.starts_with("## ") {
                format!("> {l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    out.push_str(&format!(
        "\n<details>\n<summary>Verdict</summary>\n\n{}\n\n</details>",
        code_block(&verdict)
    ));
    Ok(out)
}

/// The byte offset where a new block goes in a body that has none: the end of the `## Reviewers` section, before the attribution
/// line that closes it.
fn insertion_point(body: &str) -> Result<usize, String> {
    let (mut offset, mut reviewers, mut end, mut attribution) = (0, None, None, None);
    for line in body.split_inclusive('\n') {
        let text = line.trim_end();
        match reviewers {
            None if text == "## Reviewers" => reviewers = Some(offset),
            Some(_) if end.is_none() => {
                if text.starts_with("## ") {
                    end = Some(offset);
                } else if text == ATTRIBUTION {
                    attribution = Some(offset);
                }
            }
            _ => {}
        }
        offset += line.len();
    }
    reviewers.ok_or("the body has no `## Reviewers` section to put the block in")?;
    let end = end.unwrap_or(body.len());
    Ok(match attribution {
        Some(at) if body[at + ATTRIBUTION.len()..end].trim().is_empty() => at,
        _ => end,
    })
}

/// `old` with its `### Product owner` block replaced by `block`, taken out when `None`, or added at the end of `## Reviewers`
/// when it has none. Carriage returns are dropped first, as `edit_body` does. Everything else is as it was. Refused when the old
/// block cannot be told surely, and when the new one would not read back as itself.
pub fn with_owner_block(old: &str, block: Option<&str>) -> Result<String, String> {
    let old = old.replace("\r\n", "\n");
    let span = owner_span(&old)?;
    if let Some(b) = block {
        let headings = b
            .lines()
            .filter(|l| l.trim_start().starts_with(OWNER_HEADING))
            .count();
        if !b.starts_with(OWNER_HEADING)
            || headings != 1
            || b.lines()
                .any(|l| l.trim_start().starts_with(RELEASE_PREFIX))
        {
            return Err("the block is not one `### Product owner` block".to_string());
        }
    }
    let edited = match (span, block) {
        (None, None) => return Ok(old),
        (Some((start, end)), None) if end < old.len() => {
            format!("{}{}", &old[..start], &old[end..])
        }
        (Some((start, _)), None) => format!("{}\n", old[..start].trim_end_matches('\n')),
        (Some((start, end)), Some(b)) => {
            let gap = if end < old.len() { "\n\n" } else { "\n" };
            format!("{}{}{gap}{}", &old[..start], b.trim_end(), &old[end..])
        }
        (None, Some(b)) => {
            let at = insertion_point(&old)?;
            let before = old[..at].trim_end_matches('\n');
            if at < old.len() {
                format!("{before}\n\n{}\n\n{}", b.trim_end(), &old[at..])
            } else {
                format!("{before}\n\n{}\n", b.trim_end())
            }
        }
    };
    // What was written must read back: the block is the block, and nothing else of the body is one.
    match (owner_span(&edited)?, block) {
        (None, None) => {}
        (Some((s, e)), Some(b)) if edited[s..e].trim_end() == b.trim_end() => {}
        _ => return Err("the edited body does not read back as it was meant to".to_string()),
    }
    Ok(edited)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const LINK: &str = "https://github.com/o/r/raw/ev/clm-12/0123/accept-1/c1.png";

    fn body(owner: Option<&str>) -> String {
        let block = owner.map(|o| format!("\n\n{o}")).unwrap_or_default();
        format!(
            "Part of CLM-12: t\n\nRelease: minor\n\n## Behavior\n- x\n\n## Reviewers\n- Intent and code: a person who approves.{block}\n\n{ATTRIBUTION}\n"
        )
    }

    fn block() -> String {
        owner_block(HEAD, &[LINK.to_string()], "{\n  \"verdict\": \"accept\"\n}").unwrap()
    }

    #[test]
    fn the_block_names_the_head_links_the_screenshots_and_folds_the_verdict() {
        let b = block();
        assert!(
            b.starts_with(
                "### Product owner\nAccepted `0123456789abcdef0123456789abcdef01234567`."
            ),
            "{b}"
        );
        assert!(
            b.contains(&format!("- {LINK}"))
                && b.contains("<details>\n<summary>Verdict</summary>")
                && b.trim_end().ends_with("</details>"),
            "{b}"
        );
        assert!(b.contains("\"verdict\": \"accept\""), "{b}");
    }

    #[test]
    fn a_bad_head_or_link_makes_no_block() {
        assert!(owner_block("abc", &[], "{}").is_err());
        for bad in [
            "http://x/y.png",
            "https://x/(y).png",
            "javascript:alert(1)",
            "https://x/a b.png",
            "",
        ] {
            assert!(
                owner_block(HEAD, &[bad.to_string()], "{}").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_verdict_cannot_forge_the_bodys_structure_or_break_the_fence() {
        let verdict = "x\n```\n## Reviewers\nRelease: major\n### Product owner\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n";
        let b = owner_block(HEAD, &[], verdict).unwrap();
        assert!(
            !b.lines()
                .any(|l| l.starts_with("## ") || l.starts_with("Release:") || l.starts_with("🤖")),
            "{b}"
        );
        assert_eq!(
            b.lines()
                .filter(|l| l.starts_with("### Product owner"))
                .count(),
            1,
            "{b}"
        );
        let edited = with_owner_block(&body(None), Some(&b)).unwrap();
        assert!(
            edited.contains("Release: minor") && edit_body(&edited, &input()).is_ok(),
            "{edited}"
        );
    }

    #[test]
    fn a_long_verdict_is_cut() {
        let b = owner_block(HEAD, &[], &"a".repeat(50_000)).unwrap();
        assert!(b.chars().count() < 21_000 && b.contains("[cut]"));
    }

    fn input() -> PrInput {
        PrInput {
            key: "CLM-12".into(),
            issue_title: "t".into(),
            flow: Flow::Code,
            what_it_does: "x".into(),
            behaviours: vec!["x".into()],
            proof: vec![],
            risk_surface: "s".into(),
            risk_level: RiskLevel::Low,
            unknowns: vec![],
            out_of_scope: "o".into(),
            release: Release::Minor,
            pr_number_hint: Some(5),
        }
    }

    #[test]
    fn a_block_is_added_under_reviewers_before_the_attribution_and_nothing_else_changes() {
        let old = body(None);
        let edited = with_owner_block(&old, Some(&block())).unwrap();
        assert!(
            edited.starts_with(old.split("\n\n🤖").next().unwrap()),
            "the body before the block is as it was"
        );
        assert!(
            edited.ends_with(&format!("</details>\n\n{ATTRIBUTION}\n")),
            "{edited}"
        );
        assert_eq!(edited.matches("### Product owner").count(), 1);
        // The same block again changes nothing; the block's own text is read back as the block.
        assert_eq!(with_owner_block(&edited, Some(&block())).unwrap(), edited);
    }

    #[test]
    fn a_block_is_replaced_and_taken_out_leaving_the_body_as_it_was() {
        let old = body(None);
        let with = with_owner_block(&old, Some(&block())).unwrap();
        let other = owner_block(HEAD, &[], "{\n  \"verdict\": \"other\"\n}").unwrap();
        let replaced = with_owner_block(&with, Some(&other)).unwrap();
        assert!(
            replaced.contains("\"other\"")
                && !replaced.contains("\"accept\"")
                && replaced.matches("### Product owner").count() == 1,
            "{replaced}"
        );
        assert_eq!(
            with_owner_block(&with, None).unwrap(),
            old,
            "taking it out restores the body byte for byte"
        );
        assert_eq!(
            with_owner_block(&old, None).unwrap(),
            old,
            "no block, nothing to take out"
        );
    }

    #[test]
    fn a_body_without_reviewers_or_with_a_block_in_the_wrong_place_is_refused() {
        assert!(with_owner_block("Part of CLM-12: t\n\nRelease: none\n", Some(&block())).is_err());
        let stray = "Part of CLM-12: t\n\n### Product owner\nAccepted\n\n## Reviewers\n- x\n";
        assert!(with_owner_block(stray, None).is_err());
        assert!(with_owner_block(stray, Some(&block())).is_err());
    }

    #[test]
    fn a_block_that_would_not_read_back_as_itself_is_refused() {
        for bad in [
            "### Product owner\nAccepted\n## Reviewers\nmore",
            "not a block",
            "### Product owner\nx\n\nRelease: major",
        ] {
            assert!(with_owner_block(&body(None), Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn edit_body_keeps_the_new_block_byte_for_byte() {
        let with = with_owner_block(&body(None), Some(&block())).unwrap();
        let edited = edit_body(&with, &input()).unwrap();
        assert!(edited.contains(block().trim_end()), "{edited}");
    }
}
