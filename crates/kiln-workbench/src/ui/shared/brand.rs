//! The page's stylesheet, put together from the design system's parts: the brand's `@font-face` rules, the shared Forge
//! rules (site header, loader), Kiln's own rules, and what this app keeps apart from the shared ones.

/// Forge's `.title` is a headline and its `.card p` a muted blurb. Here a `.title` is any stored name (a heading, or text in a
/// row) and a card holds facts, so both keep the browser's own type, and a card fills its grid cell. `:where()` keeps these
/// as weak as the rules they undo, so Kiln's rules still win. The token field fills its form.
const APP_CSS: &str = "
:where(:root[data-brand='kiln']) .title { font-family: revert; font-size: revert; font-weight: revert; line-height: revert; letter-spacing: revert; }
:where(:root[data-brand='kiln']) .card { max-width: none; }
:where(:root[data-brand='kiln']) .card p { margin: revert; color: revert; }
.token-form .form-field { width: 100%; }
.work-item { min-width: 0; overflow-wrap: anywhere; }
.work-meta, .work-section, .work-log > summary { display: flex; align-items: center; flex-wrap: wrap; gap: var(--space-3); }
.work-meta .key { color: var(--muted); }
.work-item #issue-title { margin: var(--space-3) 0; font-size: clamp(1.45rem, 3vw, 2rem); line-height: 1.2; max-width: 44ch; }
:root[data-brand='kiln'] .work-item .phases { display: grid; grid-template-columns: repeat(5,minmax(0,1fr)); align-items: stretch; gap: var(--space-1); padding: 0; margin: var(--space-4) 0; }
:root[data-brand='kiln'] .work-item .phases .phase { display: flex; flex-wrap: wrap; align-items: center; justify-content: center; gap: var(--space-1); text-align: center; border: 0; border-radius: 0; border-top: 3px solid var(--line); background: transparent; padding: 0.55rem 0; font-size: clamp(.75rem,2vw,.9rem); }
:root[data-brand='kiln'] .work-item .phases .past, :root[data-brand='kiln'] .work-item .phases .here { border-color: var(--accent); }
:root[data-brand='kiln'] .work-item .phases .here { background: var(--surface-2); color: var(--accent); }
.work-active { color: var(--accent); }
.work-facts { display: grid; grid-template-columns: 1fr 1fr .65fr; margin: var(--space-3) 0; padding: var(--space-3) 0; border-block: 1px solid var(--line); }
.work-facts > div { padding: 0 var(--space-3); border-left: 1px solid var(--line); }
.work-facts > div:first-child { border: 0; padding-left: 0; }
.work-facts dt { color: var(--muted); font-size: .9rem; }
.work-facts dd { margin: .25rem 0 0; font-weight: 600; }
.work-facts dd span { display: block; margin-top: .25rem; font-size: .8rem; font-weight: 400; }
.work-section { margin: var(--space-4) 0 var(--space-2); justify-content: space-between; }
.work-section h2 { margin: 0; }
.work-item .data-table { border: 1px solid var(--line); border-radius: var(--radius); }
.work-item th { background: var(--surface-2); }
:root[data-brand='kiln'] .work-item :is(td,th) { padding: var(--space-2); }
.work-item td.mono { font-size: .85rem; white-space: nowrap; }
.work-item td.key, .work-item td a { overflow-wrap: normal; word-break: normal; }
.work-item td a { white-space: nowrap; }
.work-item td.key { max-width: 16rem; overflow-wrap: break-word; }
:root[data-brand='kiln'] .work-item td.detail { min-width: 11em; }
.work-log { border-block-start: 1px solid var(--line); padding: var(--space-1) 0; }
.work-log:first-of-type { margin-top: var(--space-4); }
.work-log summary { cursor: pointer; min-height: var(--touch); font-weight: 600; }
.work-log > summary::before { content: '▸'; color: var(--accent); }
.work-log[open] > summary::before { content: '▾'; }
.work-log > summary span { margin-left: auto; font-weight: 400; }
@media (max-width: 42rem) {
  .work-facts { grid-template-columns: 1fr; gap: var(--space-3); }
  .work-facts > div { padding: 0; border: 0; }
  .work-facts dd span { display: inline-block; margin-left: var(--space-2); }
  .work-item .phases .status-tag { font-size: .7rem; padding-inline: .2rem; }
  .work-meta { gap: var(--space-2); }
}
";

/// The whole stylesheet. `font_url` says where the page finds a font file, given its name and bytes; a file it has no
/// address for keeps its relative one, and the text falls back to a system face.
pub fn stylesheet(font_url: impl Fn(&str, &[u8]) -> Option<String>) -> String {
    let mut fonts = kiln_ui::BRAND_FONTS_CSS.to_string();
    for (name, bytes) in kiln_ui::BRAND_FONT_FILES {
        if let Some(url) = font_url(name, bytes) {
            fonts = fonts.replace(&format!("./{name}"), &url);
        }
    }
    [fonts.as_str(), kiln_ui::CSS, kiln_ui::BRAND_CSS, APP_CSS].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_font_file_is_loaded_from_the_address_given_for_it() {
        let css = stylesheet(|name, bytes| {
            assert!(bytes.starts_with(b"wOF2"), "{name}");
            Some(format!("blob:{name}"))
        });
        assert!(!css.contains("url('./"), "a font file has no address");
        assert_eq!(css.matches("url('blob:").count(), kiln_ui::BRAND_FONT_FILES.len());
        assert!(css.contains("font-family: 'IBM Plex Sans'") && css.contains("font-family: 'IBM Plex Mono'"));
    }

    #[test]
    fn a_font_without_an_address_leaves_the_rest_of_the_stylesheet_whole() {
        let css = stylesheet(|_, _| None);
        assert!(css.contains("url('./ibm-plex-sans.woff2')") && css.contains(kiln_ui::BRAND_CSS));
    }

    #[test]
    fn fonts_come_first_then_the_shared_rules_then_kilns_then_the_apps() {
        let css = stylesheet(|_, _| None);
        let at = |part: &str| css.find(part).expect("a part of the stylesheet");
        let order = [at("@font-face"), at(kiln_ui::CSS), at(kiln_ui::BRAND_CSS), at(APP_CSS)];
        assert!(order.is_sorted(), "{order:?}");
    }
}
