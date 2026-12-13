//! Test-only reading of `theme.css`, so tests can say what the stylesheet says.

const CSS: &str = include_str!("theme.css");

/// The body of the first rule that lists exactly `.class` among its selectors.
pub fn rule_for(class: &str) -> Option<String> {
    let want = format!(".{class}");
    let css = strip_comments(CSS);
    let mut from = 0;
    while let Some(open) = css[from..].find('{').map(|i| i + from) {
        let start = css[..open].rfind(['{', '}', ';']).map_or(0, |i| i + 1);
        let Some(close) = css[open..].find('}').map(|i| i + open) else {
            break;
        };
        let is_leaf = !css[open + 1..close].contains('{');
        if is_leaf && css[start..open].split(',').any(|s| s.trim() == want) {
            return Some(css[open + 1..close].trim().to_string());
        }
        from = open + 1;
    }
    None
}

/// The custom properties of the dark (default) token table.
pub fn tokens() -> Vec<(String, String)> {
    let table = CSS
        .split("/* tokens:start */")
        .nth(1)
        .unwrap()
        .split("@media")
        .next()
        .unwrap();
    table
        .lines()
        .filter_map(|line| line.trim().strip_suffix(';')?.split_once(':'))
        .filter(|(name, _)| name.starts_with("--"))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect()
}

fn strip_comments(css: &str) -> String {
    let mut out = String::new();
    let mut rest = css;
    while let Some(at) = rest.find("/*") {
        out.push_str(&rest[..at]);
        rest = rest[at..].split_once("*/").map_or("", |(_, tail)| tail);
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reader_finds_a_rule_in_a_selector_list_and_the_dark_tokens() {
        assert!(rule_for("title").unwrap().contains("overflow-wrap"));
        assert!(rule_for("no-such-class").is_none());
        assert!(tokens().iter().any(|(k, v)| k == "--bg" && v == "#0b0e13"));
    }
}
