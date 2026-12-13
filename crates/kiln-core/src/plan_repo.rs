//! The repository a plan is for: its first non-blank line, `Repo: owner/name`. The line is data, matched against the
//! product's configured repositories and never used as a path or command; a later line, or one in a code fence, is not
//! a repo line.

/// The repository the plan's first non-blank line names, `Ok(None)` when that line is anything else. `Repo:` with an
/// empty value, or one with whitespace inside, is an error.
pub fn plan_repo(plan: &str) -> Result<Option<String>, String> {
    let Some(first) = plan.lines().find(|line| !line.trim().is_empty()) else {
        return Ok(None);
    };
    let Some(value) = first.trim().strip_prefix("Repo: ") else {
        // `Repo:` alone (its trailing space trimmed away) is an empty value.
        return if first.trim() == "Repo:" {
            Err("the plan's Repo line names no repository".to_string())
        } else {
            Ok(None)
        };
    };
    let value = value.trim();
    if value.is_empty() {
        return Err("the plan's Repo line names no repository".to_string());
    }
    if value.contains(char::is_whitespace) {
        return Err("the plan's Repo line must hold one repository, owner/name".to_string());
    }
    Ok(Some(value.to_string()))
}

/// The listed spelling of the repository the plan names; a plan with no Repo line belongs to the primary (the first
/// listed). A name that is not listed is an error naming the choices.
pub fn plan_repo_for(plan: &str, product_repos: &[String]) -> Result<String, String> {
    let Some(named) = plan_repo(plan)? else {
        return product_repos
            .first()
            .cloned()
            .ok_or_else(|| "the product lists no repository".to_string());
    };
    match product_repos
        .iter()
        .find(|r| r.eq_ignore_ascii_case(&named))
    {
        Some(listed) => Ok(listed.clone()),
        None => {
            let shown: String = named
                .chars()
                .take(100)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "._/-".contains(c) {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            Err(format!(
                "the plan names {shown}, which is not one of: {}",
                product_repos.join(", ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repos() -> Vec<String> {
        vec!["o/App".to_string(), "o/site".to_string()]
    }

    #[test]
    fn no_line_is_none() {
        assert_eq!(plan_repo("## Change\nx\n"), Ok(None));
        assert_eq!(plan_repo("   \n\n"), Ok(None));
        assert_eq!(
            plan_repo_for("## Change\nx\n", &repos()),
            Ok("o/App".to_string())
        );
    }

    #[test]
    fn line_after_blank_lines() {
        assert_eq!(
            plan_repo("\n  \nRepo: o/site\n## Change\n"),
            Ok(Some("o/site".to_string()))
        );
    }

    #[test]
    fn empty_value_is_err() {
        assert!(plan_repo("Repo: \n## Change\n").is_err());
        assert!(plan_repo("Repo:\n## Change\n").is_err());
        assert!(plan_repo("Repo: o/a b\n").is_err());
    }

    #[test]
    fn case_insensitive_match_returns_listed_spelling() {
        assert_eq!(
            plan_repo_for("Repo: O/APP\n## Change\n", &repos()),
            Ok("o/App".to_string())
        );
    }

    #[test]
    fn echoed_repo_has_control_characters_replaced() {
        let err = plan_repo_for("Repo: x/\u{1b}[31my\n", &repos()).unwrap_err();
        assert_eq!(
            err,
            "the plan names x/??31my, which is not one of: o/App, o/site"
        );
    }

    #[test]
    fn foreign_repo_is_err() {
        let err = plan_repo_for("Repo: x/y\n## Change\n", &repos()).unwrap_err();
        assert_eq!(
            err,
            "the plan names x/y, which is not one of: o/App, o/site"
        );
    }

    #[test]
    fn only_the_first_non_blank_line_counts() {
        let plan = "## Change\n```\nRepo: o/site\n```\n";
        assert_eq!(plan_repo(plan), Ok(None));
        assert_eq!(plan_repo("```\nRepo: o/site\n```\n"), Ok(None));
        assert_eq!(
            plan_repo_for("## Change\nRepo: o/site\n", &repos()),
            Ok("o/App".to_string())
        );
    }
}
