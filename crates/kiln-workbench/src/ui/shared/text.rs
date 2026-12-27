//! The only way a stored string reaches a view.
//!
//! A `String` rendered by Leptos is a text node, so markup in it is shown, never run. Views must not
//! use `inner_html` (a test scans the sources for it) and must pass every stored string through here.

use leptos::prelude::*;

/// A stored string as a text node.
pub fn show(s: &str) -> impl IntoView + use<> {
    s.to_string()
}

/// A project as screens name it: "Cityloom · web".
pub fn project_label(product: &str, project: &str) -> String {
    format!("{product} · {project}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::shared::testing::html;

    #[test]
    fn show_makes_a_text_node_so_markup_is_escaped() {
        let h = html(|| view! { <p>{show("<img src=x onerror=alert(1)>")}</p> }.into_any());
        assert!(h.contains("&lt;img src=x onerror=alert(1)&gt;"), "{h}");
        assert!(!h.contains("<img"));
    }

    #[test]
    fn no_source_file_writes_html_from_data() {
        fn walk(dir: &std::path::Path, hits: &mut Vec<String>, files: &mut usize) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, hits, files);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    *files += 1;
                    let text = std::fs::read_to_string(&path).unwrap();
                    // Built from pieces so this test does not match itself.
                    for word in [["inner", "_html"].concat(), ["inner", "HTML"].concat()] {
                        if text.contains(&word) && !path.ends_with("text.rs") {
                            hits.push(format!("{}: {word}", path.display()));
                        }
                    }
                }
            }
        }
        let mut hits = Vec::new();
        let mut files = 0;
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui"), &mut hits, &mut files);
        // A wrong root would find nothing and pass.
        assert!(files >= 10, "scanned only {files} files");
        assert!(hits.is_empty(), "{hits:?}");
    }
}
