//! Test-only reading of the brand stylesheet (`kiln_ui::BRAND_CSS`, from the design system), so tests can say what
//! the stylesheet says.

pub const CSS: &str = kiln_ui::BRAND_CSS;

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

/// The stylesheet without its token tables (the regions between `tokens:start` and `tokens:end`).
pub fn without_tokens() -> String {
    let mut out = String::new();
    let mut rest = CSS;
    while let Some((before, after)) = rest.split_once("/* tokens:start */") {
        out.push_str(before);
        rest = after.split_once("/* tokens:end */").map_or("", |(_, tail)| tail);
    }
    out.push_str(rest);
    out
}

/// The custom properties of the dark (default) token table, the first one.
pub fn tokens() -> Vec<(String, String)> {
    let table = CSS.split("/* tokens:start */").nth(1).unwrap().split("/* tokens:end */").next().unwrap();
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

/// The declarations of the shared Forge rule whose selector is exactly `.class`.
#[cfg(test)]
pub fn shared_rule(class: &str) -> Option<&'static str> {
    kiln_ui::CSS.lines().find_map(|l| l.trim().strip_prefix('.')?.strip_prefix(class)?.strip_prefix(" {"))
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
