//! Reading back what `factory-accept` wrote: the verdict a record carries, as the text between the fences under its `Verdict:`
//! line (`implement_text::verdict_block` wrote it). Only the first `Verdict:` line outside a fence counts, and the fence must
//! close the record: a record whose block cannot be read whole is not read at all.

/// The verdict text of a `rejected`, `accepted` or `deferred` record's comment, `None` when it holds no readable block.
pub fn verdict_in_record(body: &str) -> Option<String> {
    let mut lines = body.lines();
    lines.find(|l| l.trim_end() == "Verdict:")?;
    let fence = lines.next()?.trim_end();
    if fence.len() < 3 || !fence.bytes().all(|b| b == b'`') {
        return None;
    }
    let mut text: Vec<&str> = Vec::new();
    for line in lines.by_ref() {
        if line.trim_end() == fence {
            // Nothing but blank lines may follow the closing fence.
            return lines.all(|l| l.trim().is_empty()).then(|| text.join("\n"));
        }
        text.push(line);
    }
    None
}

/// The links a record lists under its `Screenshots:` header, in order (`- <n>: <url>` lines up to the first blank line).
pub fn screenshots_in_record(body: &str) -> Vec<String> {
    let mut lines = body.lines();
    if lines.by_ref().all(|l| l.trim_end() != "Screenshots:") {
        return Vec::new();
    }
    lines
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| {
            l.strip_prefix("- ")?
                .split_once(": ")
                .map(|(_, url)| url.trim().to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implement_text::{deferred_record, rejected_record};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn the_screenshot_links_of_a_record_are_read_back_in_order() {
        let body = crate::implement_text::accepted_record(
            SHA,
            &[(1, "https://x/a.png".into()), (2, "https://x/b.png".into())],
            "{}",
        )
        .unwrap();
        assert_eq!(
            screenshots_in_record(&body),
            ["https://x/a.png", "https://x/b.png"]
        );
        assert!(
            screenshots_in_record(&crate::implement_text::accepted_record(SHA, &[], "{}").unwrap())
                .is_empty()
        );
    }

    #[test]
    fn the_verdict_a_record_was_written_with_is_read_back_whole() {
        let verdict = "{\n  \"a\": \"```x```\"\n}";
        let body = rejected_record(1, SHA, &[(1, "https://x/a.png".into())], verdict).unwrap();
        assert_eq!(verdict_in_record(&body).as_deref(), Some(verdict));
        let body = deferred_record(SHA, "why", &[], Some(verdict)).unwrap();
        assert_eq!(verdict_in_record(&body).as_deref(), Some(verdict));
    }

    #[test]
    fn a_record_without_a_whole_block_gives_nothing() {
        let no_block = deferred_record(SHA, "why", &[], None).unwrap();
        assert_eq!(verdict_in_record(&no_block), None);
        assert_eq!(
            verdict_in_record("Verdict:\n```\n{\n"),
            None,
            "never closed"
        );
        assert_eq!(verdict_in_record("Verdict:\nnot a fence\n"), None);
        assert_eq!(
            verdict_in_record("Verdict:\n```\n{}\n```\nmore text\n"),
            None,
            "text after the block"
        );
    }
}
