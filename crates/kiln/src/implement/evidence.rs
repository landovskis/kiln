//! Evidence capture in code (no model): the gate report as text, the built site's changed pages as full-page screenshots,
//! non-site files as text, and each new test's own output, written into a new numbered scratch folder OUTSIDE every
//! worktree, scanned for secrets, and handed on as numbered steps `{n, caption, file}` to the evidence-check station.
//!
//! `plan_capture` is pure (paths and names in, a list of captures out; everything that is not a known shape is a
//! `Capture::Gap`, never a guess). `run_capture` runs the list. Every command is an argv (never a shell line) with
//! `workspace::host_env` as its whole environment. The docs server is a background process of its own session
//! (`bgstep`'s wrapper and its verified `stop`): a drop guard stops it whatever happens after it started.
//!
//! The secret scan is a bytes scan of every file the folder ends up holding. It is deliberately over-eager: a page
//! that documents `postgres://user:pass@host` or `Authorization: Bearer <20+ characters>` is a gap, and a person
//! rewords the page. It cannot see a secret drawn into the pixels of a screenshot, nor one inside a compressed
//! PNG/ZIP chunk; the pages are built from the repository and the server runs with a filtered environment, which is
//! what keeps secrets out of them.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use kiln_core::record::Flow;

use crate::gates::cmd::GateCmd;
use crate::implement::workspace::{host_env, issue_number, lies_inside};
use crate::shared::bgstep::{self, Spawner};
use crate::shared::shell::{Cmd, CmdOut, Shell};
use crate::store::Step as Lease;

/// How many `evidence-<k>` folders one issue may have before the numbering gives up.
const MAX_FOLDERS: u32 = 999;
/// The most a captured text file keeps of one stream, and the most a worktree file read as evidence may be.
const MAX_TEXT: usize = 1 << 20;
/// How many screenshots of a browser test's trace are kept.
const MAX_TRACE_SHOTS: usize = 6;
/// The site's address below the host (`baseUrl` of the website's configuration).
const BASE: &str = "cityloom";

/// A reason the evidence cannot be had. Never holds a secret's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap(pub String);

impl fmt::Display for Gap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One numbered piece of evidence for the evidence-check station.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub n: u32,
    pub caption: String,
    /// The file's name inside the evidence folder.
    pub file: String,
}

/// A program to run: argv only, in a directory relative to the worktree, with these extra variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

pub(crate) fn spec(program: &str, args: &[&str], cwd: &str) -> Spec {
    Spec {
        program: program.to_string(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: cwd.to_string(),
        env: Vec::new(),
    }
}

/// A new test, as the gate's report names it: the caller reads these from the report. A browser test's spec is the file
/// name under `tests/e2e/tests/`; the report does not carry its line yet, so the capturer builds none (only `Rust`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewTest {
    Rust {
        name: String,
    },
    #[allow(dead_code)]
    // the gate's report names a browser test without its line, so the capturer cannot build one yet
    Browser {
        spec: String,
        line: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSource {
    /// The gate's full report, given in the request.
    GateReport,
    /// A file of the worktree (the head), by its path relative to the worktree.
    WorktreeFile(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capture {
    /// Something that cannot be captured, or not safely: the run is refused before anything is started.
    Gap(String),
    Text {
        caption: String,
        file: String,
        source: TextSource,
    },
    /// `just docs-build`; a failing build is a gap. It is not a step: the pages are its evidence.
    Build(Spec),
    /// The docs server, which lives from here to the end of the run; `root` is the address that must answer.
    Server { spec: Spec, root: String },
    Screenshot {
        caption: String,
        file: String,
        url: String,
        out: PathBuf,
        spec: Spec,
    },
    /// A command whose output is the evidence (`cargo test <name> -- --exact`); it must exit 0.
    Run {
        caption: String,
        file: String,
        spec: Spec,
    },
    /// A browser test with its trace: its output is a step, and so are the screenshots the trace holds.
    Browser {
        caption: String,
        file: String,
        spec: Spec,
    },
}

// ---------------------------------------------------------------------------------------------------------- planning

/// Whether `segment` is one name of a path in a URL or a command: ASCII letters, digits, `_`, `-` and `.`, not
/// starting with `.` (so never `.` or `..`), not empty.
pub(crate) fn plain_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// A relative path made of plain segments only.
fn plain_path(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(plain_segment)
}

#[derive(Debug, PartialEq, Eq)]
enum Mapped {
    /// A site page, by its address below the site's root (`""` is the home page).
    Page(String),
    /// Not part of the site: its text is the evidence.
    Outside,
    /// Under `website/` and not a page (an image, a sidebar, a category file): not evidence-bearing, listed as skipped.
    Skipped,
    Gap(String),
}

/// What a docs file's leading front matter says of its address. `read_page_facts` reads it; `plan_capture` stays pure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontMatter {
    pub slug: Option<String>,
    pub id: Option<String>,
}

/// What is known of each changed path: its front matter, or why it cannot be shown (missing, deleted, a link, unreadable,
/// front matter that cannot be parsed). The pass must hand `plan_capture` only paths that exist at the head.
pub type Facts = BTreeMap<String, Result<FrontMatter, String>>;

/// The front matter's value of a `key: value` line: plain or quoted text only. Anything with YAML syntax that is not read here
/// (comments, flow collections, anchors, block scalars) is an error rather than a guess.
fn front_value(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let quoted = raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')));
    let value = if quoted { &raw[1..raw.len() - 1] } else { raw };
    let odd = value.is_empty()
        || value.contains('#')
        || value.contains('"')
        || value.contains('\'')
        || (!quoted && value.starts_with(['{', '[', '|', '>', '&', '*', '!', '%', '@', '`']));
    if odd {
        Err(format!(
            "the front matter value {raw:?} cannot be read plainly"
        ))
    } else {
        Ok(value.to_string())
    }
}

/// The `slug:` and `id:` of the leading `---` block of a docs file's text. No block: none. A block that never closes,
/// or a repeated or unreadable `slug`/`id`: an error.
pub fn parse_front_matter(text: &str) -> Result<FrontMatter, String> {
    // A byte order mark before the first line is not part of it.
    let mut lines = text.strip_prefix('\u{FEFF}').unwrap_or(text).lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Ok(FrontMatter::default());
    }
    let mut front = FrontMatter::default();
    for line in lines {
        if line.trim_end() == "---" {
            return Ok(front);
        }
        for (key, slot) in [("slug:", &mut front.slug), ("id:", &mut front.id)] {
            if let Some(rest) = line.strip_prefix(key) {
                if slot.is_some() {
                    return Err(format!("the front matter has {key} twice"));
                }
                *slot = Some(front_value(rest)?);
            }
        }
    }
    Err("the front matter is not closed (or is longer than the bounded read)".to_string())
}

/// One docs file's address. An explicit `slug` wins (`/` is the home page, `/x` is from the root, `x` is beside the file);
/// otherwise the path, with the last name replaced by `id` when there is one and a trailing `index` dropped. Shapes whose
/// address Docusaurus decides in ways not read here (`README`, a file named like its folder, an `id` on an index file,
/// number prefixes, an `id` with a slash) are gaps, never guesses.
fn doc_page(path: &str, rest: &str, front: &FrontMatter) -> Mapped {
    let gap = |why: &str| Mapped::Gap(format!("{path}: {why}"));
    let Some(stem) = rest
        .strip_suffix(".md")
        .or_else(|| rest.strip_suffix(".mdx"))
    else {
        return Mapped::Skipped;
    };
    if !plain_path(stem) {
        return gap("the name cannot be a page address");
    }
    let mut segments: Vec<&str> = stem.split('/').collect();
    if segments.last().is_some_and(|s| s.starts_with('_')) {
        return Mapped::Skipped; // a partial: not routed
    }
    if let Some(slug) = &front.slug {
        let absolute = slug.strip_prefix('/');
        let dir = segments[..segments.len() - 1].join("/");
        let address = match (absolute, dir.is_empty()) {
            (Some(""), _) => String::new(),
            (Some(abs), _) => abs.to_string(),
            (None, true) => slug.clone(),
            (None, false) => format!("{dir}/{slug}"),
        };
        return if address.is_empty() || plain_path(&address) {
            Mapped::Page(address)
        } else {
            gap(&format!("the slug {slug:?} is not a plain address"))
        };
    }
    let last = segments[segments.len() - 1];
    let folder_named = segments.len() >= 2 && segments[segments.len() - 2] == last;
    if last.eq_ignore_ascii_case("readme") || folder_named {
        return gap(
            "README and a file named like its folder are index pages by rules this does not read, so the address is not guessed",
        );
    }
    if let Some(id) = &front.id {
        if last == "index" || !plain_segment(id) {
            return gap(&format!(
                "the id {id:?} on this file gives an address this does not resolve"
            ));
        }
        *segments.last_mut().expect("a stem has a segment") = id;
    }
    if let Some(odd) = segments.iter().find(|s| {
        s.starts_with('_')
            || s.split_once('-')
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }) {
        return gap(&format!(
            "the name {odd} does not map to a page address by the rule (number prefix or underscore), so it is not guessed"
        ));
    }
    if segments.last() == Some(&"index") {
        segments.pop();
    }
    Mapped::Page(segments.join("/"))
}

fn map_path(path: &str, front: &FrontMatter) -> Mapped {
    const FR: &str = "website/i18n/fr-CA/docusaurus-plugin-content-docs/current/";
    if let Some(rest) = path.strip_prefix("website/docs/") {
        doc_page(path, rest, front)
    } else if let Some(rest) = path.strip_prefix(FR) {
        doc_page(path, rest, front)
    } else if path.starts_with("website/") {
        Mapped::Skipped
    } else if plain_text_path(path) {
        Mapped::Outside
    } else {
        Mapped::Gap(format!("{path} is not a path that can be read as evidence"))
    }
}

/// A path under the worktree that is read as text: relative, no `..`, no odd bytes.
fn plain_text_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(n) if !n.as_encoded_bytes().starts_with(b"-")))
        && path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'+' | b'@')
        })
}

/// A file name for a capture: its number and what it shows.
pub(crate) fn file_name(n: usize, what: &str, ext: &str) -> String {
    let slug: String = what
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{n:02}-{}.{ext}", slug.trim_matches('-'))
}

fn page_url(port: u16, lang_prefix: &str, page: &str) -> String {
    // `trailingSlash: false`: only the site's own root has a slash (`/cityloom/`), the language's root does not.
    let url = format!("http://localhost:{port}/{BASE}/{lang_prefix}{page}");
    if lang_prefix.is_empty() {
        url
    } else {
        url.trim_end_matches('/').to_string()
    }
}

/// What `plan_capture` makes: the captures in order, and the changed paths it left out as not evidence-bearing (they are named
/// in the gate report step's caption, so the evidence-check station sees them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub captures: Vec<Capture>,
    pub skipped: Vec<String>,
}

/// The captures for one issue at its head. `changed` are the paths the branch changes and that exist at the head (the pass
/// passes no deleted path: one is a gap here); `facts` come from `read_page_facts`; `new_tests` come from the gate's report.
/// `scratch_dir` is the evidence folder (from `new_evidence_dir`), where the files go. Names that would reach a URL or a command
/// are checked first; what does not fit a known shape is a `Capture::Gap`; a plan with nothing but the gate report is a gap.
pub fn plan_capture(
    flow: Flow,
    changed: &[String],
    facts: &Facts,
    new_tests: &[NewTest],
    port: u16,
    scratch_dir: &Path,
) -> Plan {
    let mut gaps: Vec<Capture> = changed
        .iter()
        .filter_map(|path| match facts.get(path) {
            Some(Ok(_)) => None,
            Some(Err(why)) => Some(Capture::Gap(format!("{path}: {why}"))),
            None => Some(Capture::Gap(format!(
                "{path} has no facts: it is not at the head (deleted?), so it cannot be shown"
            ))),
        })
        .collect();
    let (what, mut plan) = match flow {
        // The running app, in the app sandbox (`evidence_app`).
        Flow::Code => return crate::implement::evidence_app::plan_code(changed, port, scratch_dir),
        Flow::Docs => (
            "the pages changed, nothing else, the site built",
            plan_docs(changed, facts, port, scratch_dir),
        ),
        Flow::Tests => (
            "each new test, the faults it caught and those no new test caught",
            plan_tests(changed, new_tests, port),
        ),
    };
    let skipped_note = if plan.skipped.is_empty() {
        String::new()
    } else {
        format!(
            " Not shown, as not evidence-bearing: {}.",
            plan.skipped.join(", ")
        )
    };
    let caption = format!("The gate's full report for the head: {what}.{skipped_note}");
    plan.captures.insert(
        0,
        Capture::Text {
            caption,
            file: file_name(1, "gate-report", "txt"),
            source: TextSource::GateReport,
        },
    );
    if plan.captures.len() == 1 && gaps.is_empty() {
        gaps.push(Capture::Gap(
            "nothing to capture besides the gate report".to_string(),
        ));
    }
    plan.captures.extend(gaps);
    plan
}

fn plan_docs(changed: &[String], facts: &Facts, port: u16, dir: &Path) -> Plan {
    let mut caps = vec![Capture::Gap("placeholder for the gate report".to_string())];
    let (mut pages, mut texts, mut gaps, mut skipped): (
        Vec<String>,
        Vec<&String>,
        Vec<Capture>,
        Vec<String>,
    ) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for path in changed {
        let Some(Ok(front)) = facts.get(path) else {
            continue;
        }; // already a gap
        match map_path(path, front) {
            Mapped::Page(page) if !pages.contains(&page) => pages.push(page),
            Mapped::Page(_) => {}
            Mapped::Outside => texts.push(path),
            Mapped::Skipped => skipped.push(path.clone()),
            Mapped::Gap(why) => gaps.push(Capture::Gap(why)),
        }
    }
    if !pages.is_empty() {
        caps.push(Capture::Build(spec("just", &["docs-build"], "")));
        let port_text = port.to_string();
        caps.push(Capture::Server {
            spec: spec(
                "npx",
                &["docusaurus", "serve", "--no-open", "--port", &port_text],
                "website",
            ),
            root: page_url(port, "", ""),
        });
        for page in &pages {
            for (lang, prefix) in [("English", ""), ("fr-CA", "fr-CA/")] {
                let url = page_url(port, prefix, page);
                let shown = if page.is_empty() {
                    "home".to_string()
                } else {
                    page.clone()
                };
                let file = file_name(
                    caps.len(),
                    &format!("{shown}-{}", if prefix.is_empty() { "en" } else { "fr-CA" }),
                    "png",
                );
                let out = dir.join(&file);
                let args = [
                    "playwright",
                    "screenshot",
                    "--full-page",
                    url.as_str(),
                    out.to_str().unwrap_or_default(),
                ];
                caps.push(Capture::Screenshot {
                    caption: format!("Full-page screenshot of the {lang} page {url}, as a reader sees it (the page answered)"),
                    file,
                    url: url.clone(),
                    out: out.clone(),
                    spec: spec("npx", &args, "tests/e2e"),
                });
            }
        }
    }
    for path in texts {
        let file = file_name(caps.len(), path, "txt");
        caps.push(Capture::Text {
            caption: format!("{path} as it stands at the head, as text"),
            file,
            source: TextSource::WorktreeFile(path.clone()),
        });
    }
    caps.extend(gaps);
    caps.remove(0);
    Plan {
        captures: caps,
        skipped,
    }
}

fn plan_tests(changed: &[String], new_tests: &[NewTest], port: u16) -> Plan {
    let mut caps = Vec::new();
    for test in new_tests {
        match test {
            NewTest::Rust { name } => {
                let valid = !name.is_empty()
                    && !name.starts_with(':')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'));
                if !valid {
                    caps.push(Capture::Gap(format!(
                        "the new test name {name:?} is not a Rust test path, so it is not run"
                    )));
                    continue;
                }
                let file = file_name(caps.len() + 2, name, "txt");
                let run = spec("cargo", &["test", name, "--", "--exact"], "");
                caps.push(Capture::Run {
                    caption: format!("`cargo test {name} -- --exact` at the head: its output"),
                    file,
                    spec: run,
                });
            }
            NewTest::Browser {
                spec: spec_file,
                line,
            } => {
                let in_changed = changed
                    .iter()
                    .any(|c| c == &format!("tests/e2e/tests/{spec_file}"));
                if !plain_path(spec_file)
                    || !spec_file.ends_with(".spec.ts")
                    || *line == 0
                    || !in_changed
                {
                    caps.push(Capture::Gap(format!("the new browser test {spec_file:?} line {line} is not a spec file this branch changed, so it is not run")));
                    continue;
                }
                let file = file_name(caps.len() + 2, &format!("{spec_file}-{line}"), "txt");
                let target = format!("tests/{spec_file}:{line}");
                let mut run = spec(
                    "npx",
                    &["playwright", "test", &target, "--trace", "on"],
                    "tests/e2e",
                );
                run.env.push(("E2E_PORT".to_string(), port.to_string()));
                caps.push(Capture::Browser {
                    caption: format!("`npx playwright test {target}` at the head: its output, then screenshots from its trace"),
                    file,
                    spec: run,
                });
            }
        }
    }
    Plan {
        captures: caps,
        skipped: Vec::new(),
    }
}

// -------------------------------------------------------------------------------------------------------- the folder

/// A new `<scratch>/clm-<n>/evidence-<k>` folder (mode 0700), `k` the first number with no folder, made exclusively so an
/// existing one is never reused. The issue's folder must lie outside the main checkout and every worktree
/// (`GateCmd::issue_dir`, the check the gates use).
pub fn new_evidence_dir(gates: &GateCmd, issue: &str, wt: &Path) -> Result<PathBuf, Gap> {
    let number = issue
        .starts_with("CLM-")
        .then(|| issue_number(issue))
        .flatten()
        .ok_or_else(|| Gap(format!("{issue:?} is not an issue key")))?;
    let parent = gates
        .issue_dir(&gates.scratch_dir, &format!("clm-{number}"), wt)
        .map_err(|e| Gap(format!("no evidence folder: {e:?}")))?;
    for k in 1..=MAX_FOLDERS {
        let dir = parent.join(format!("evidence-{k}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Gap(format!("{} cannot be made: {e}", dir.display()))),
        }
    }
    Err(Gap(format!(
        "{} holds {MAX_FOLDERS} evidence folders",
        parent.display()
    )))
}

// ------------------------------------------------------------------------------------------------------ secret scan

fn find_all<'a>(bytes: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    bytes
        .windows(needle.len())
        .enumerate()
        .filter(move |(_, w)| *w == needle)
        .map(|(i, _)| i)
}

fn run_len(bytes: &[u8], from: usize, ok: fn(u8) -> bool) -> usize {
    bytes
        .get(from..)
        .map_or(0, |rest| rest.iter().take_while(|b| ok(**b)).count())
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn alnum_us(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn alnum_us_dash(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}
fn alnum_dash(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}
fn upper_digit(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}
fn credential(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

/// Whether `prefix` is followed by at least `min` characters of the class; `word_start` also asks for a non-letter before it
/// (so `task-...` and `disk-...` do not look like `sk-` keys).
fn token(bytes: &[u8], prefix: &str, min: usize, ok: fn(u8) -> bool, word_start: bool) -> bool {
    find_all(bytes, prefix.as_bytes()).any(|i| {
        (!word_start || i == 0 || !alnum(bytes[i - 1]))
            && run_len(bytes, i + prefix.len(), ok) >= min
    })
}

/// A URL of a database with a user and a password in it: `postgres://user:pass@`.
fn database_password(bytes: &[u8]) -> bool {
    ["postgres://", "postgresql://"].iter().any(|scheme| {
        find_all(bytes, scheme.as_bytes()).any(|i| {
            let rest = &bytes[i + scheme.len()..];
            let end = rest
                .iter()
                .take(200)
                .position(|b| {
                    matches!(
                        b,
                        b'@' | b'/' | b' ' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>' | b'`'
                    )
                })
                .unwrap_or(0);
            rest.get(end) == Some(&b'@')
                && rest[..end]
                    .iter()
                    .position(|b| *b == b':')
                    .is_some_and(|colon| colon > 0 && colon + 1 < end)
        })
    })
}

/// An `Authorization:` header with a credential after it (an optional scheme word, then 8 credential characters).
fn authorization_header(lower: &[u8]) -> bool {
    find_all(lower, b"authorization:").any(|i| {
        let mut at = i + b"authorization:".len();
        let skip = |at: usize| {
            at + lower.get(at..).map_or(0, |r| {
                r.iter().take_while(|b| matches!(**b, b' ' | b'\t')).count()
            })
        };
        at = skip(at);
        let word = run_len(lower, at, |b| b.is_ascii_alphabetic());
        if matches!(&lower[at..at + word], b"bearer" | b"basic" | b"token") {
            at = skip(at + word);
        }
        run_len(lower, at, credential) >= 8
    })
}

/// `Bearer <credential>`: 8 or more credential characters that look like a token (a digit, one of `_-.=/+~`, or an upper-case
/// letter after the first character), judged on the original bytes, so "Bearer authentication" and "Bearer Credentials" are prose.
fn bearer_credential(bytes: &[u8], lower: &[u8]) -> bool {
    find_all(lower, b"bearer ").any(|i| {
        if i > 0 && alnum(bytes[i - 1]) {
            return false;
        }
        let start = i + b"bearer ".len();
        let run = &bytes[start.min(bytes.len())..][..run_len(bytes, start, credential)];
        run.len() >= 8
            && run.iter().enumerate().any(|(n, b)| {
                b.is_ascii_digit()
                    || matches!(b, b'_' | b'-' | b'.' | b'=' | b'/' | b'+' | b'~')
                    || (n > 0 && b.is_ascii_uppercase())
            })
    })
}

/// `eyJ<header>.<payload>.<signature>`, each part base64url of some length.
fn jwt(bytes: &[u8]) -> bool {
    find_all(bytes, b"eyJ").any(|i| {
        if i > 0 && alnum(bytes[i - 1]) {
            return false;
        }
        let mut at = i + 3;
        for (n, min) in [(0, 7), (1, 10), (2, 10)] {
            let run = run_len(bytes, at, alnum_us_dash);
            if run < min {
                return false;
            }
            at += run;
            if n < 2 {
                if bytes.get(at) != Some(&b'.') {
                    return false;
                }
                at += 1;
            }
        }
        true
    })
}

/// `password=` or `passwd=` followed by a value (not a space, quote, `&`, `<`, `$`, `{`, `%`, `(` or the end).
fn password_value(lower: &[u8]) -> bool {
    ["password=", "passwd="].iter().any(|key| {
        find_all(lower, key.as_bytes()).any(|i| {
            lower.get(i + key.len()).is_some_and(|b| {
                !b.is_ascii_whitespace()
                    && !matches!(
                        b,
                        b'&' | b'"' | b'\'' | b'<' | b'>' | b'$' | b'{' | b'%' | b'(' | b'`'
                    )
            })
        })
    })
}

/// What kind of secret `bytes` hold, if any: a name for the pattern, never the value. `secrets` are values Kiln holds,
/// matched exactly (an empty one is ignored).
pub fn scan(bytes: &[u8], secrets: &[String]) -> Option<&'static str> {
    let lower = bytes.to_ascii_lowercase();
    let checks: Vec<(&'static str, bool)> = vec![
        (
            "a GitHub token",
            ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
                .iter()
                .any(|p| token(bytes, p, 20, alnum, false)),
        ),
        (
            "a GitHub fine-grained token",
            token(bytes, "github_pat_", 20, alnum_us, false),
        ),
        (
            "a Linear key",
            ["lin_api_", "lin_oauth_"]
                .iter()
                .any(|p| token(bytes, p, 20, alnum, false)),
        ),
        (
            "an Anthropic key",
            token(bytes, "sk-ant-", 10, alnum_us_dash, false),
        ),
        ("an sk- key", token(bytes, "sk-", 20, alnum_us_dash, true)),
        (
            "a Slack token",
            ["xoxa-", "xoxb-", "xoxp-", "xoxr-", "xoxs-"]
                .iter()
                .any(|p| token(bytes, p, 10, alnum_dash, false)),
        ),
        (
            "an AWS access key id",
            token(bytes, "AKIA", 16, upper_digit, true),
        ),
        (
            "a private key block",
            find_all(bytes, b"-----BEGIN ").any(|i| {
                bytes[i..]
                    .iter()
                    .take(60)
                    .collect::<Vec<_>>()
                    .windows(16)
                    .any(|w| w.iter().map(|b| **b).eq(*b"PRIVATE KEY-----"))
            }),
        ),
        ("an Authorization header", authorization_header(&lower)),
        ("a Bearer credential", bearer_credential(bytes, &lower)),
        ("a JSON web token", jwt(bytes)),
        (
            "a payment provider key",
            ["sk_live_", "pk_live_", "rk_live_"]
                .iter()
                .any(|p| token(bytes, p, 10, alnum, false)),
        ),
        (
            "a Google API key",
            token(bytes, "AIza", 35, alnum_us_dash, true),
        ),
        ("an npm token", token(bytes, "npm_", 30, alnum, true)),
        ("a password in a URL or form", password_value(&lower)),
        ("a database URL with a password", database_password(bytes)),
        (
            "a token value Kiln holds",
            secrets
                .iter()
                .filter(|s| !s.is_empty())
                .any(|s| find_all(bytes, s.as_bytes()).next().is_some()),
        ),
    ];
    checks.iter().find(|(_, hit)| *hit).map(|(name, _)| *name)
}

// ----------------------------------------------------------------------------------------------------------- running

#[derive(Debug, Clone)]
pub struct Timing {
    /// For one screenshot, one test or one unzip.
    pub step: Duration,
    /// For `just docs-build`.
    pub build: Duration,
    /// How many times the server's address is tried, and how long between tries (the whole wait is bounded).
    pub ready_attempts: u32,
    pub ready_every: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            step: Duration::from_secs(10 * 60),
            build: Duration::from_secs(30 * 60),
            ready_attempts: 90,
            ready_every: Duration::from_secs(1),
        }
    }
}

/// What a run needs from outside. `answers(url)` says whether the address answers 200 (`http_answers` is the real one).
pub struct Env<'a> {
    pub shell: &'a dyn Shell,
    pub spawner: &'a dyn Spawner,
    pub answers: &'a dyn Fn(&str) -> bool,
    /// Kiln's environment, which `host_env` filters.
    pub parent_env: Vec<(String, String)>,
    /// Token values (the Linear key, the App token, the database URL) that no capture may hold.
    pub secrets: Vec<String>,
    pub timing: Timing,
}

pub struct Request<'a> {
    pub issue: &'a str,
    pub worktree: &'a Path,
    /// From `new_evidence_dir`.
    pub dir: &'a Path,
    pub gate_report: &'a str,
    /// The issue's database, for the tests that need one.
    pub database_url: Option<&'a str>,
}

/// Whether the address answers 200: the real probe (no proxy, no redirect followed, five seconds).
pub fn http_answers(url: &str) -> bool {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .build()
        .into();
    agent
        .get(url)
        .call()
        .is_ok_and(|r| r.status().as_u16() == 200)
}

/// The docs server: stopped when this goes out of scope, whatever the reason (an error return, a panic). `stop` kills only
/// what `bgstep::stop` shows is the wrapper this run started (its command line carries its exit file's path).
struct Server {
    lease: Lease,
    worktree: PathBuf,
    stopped: bool,
}

impl Server {
    fn stop(&mut self) -> Result<(), String> {
        if std::mem::replace(&mut self.stopped, true) {
            return Ok(());
        }
        bgstep::stop(&self.lease, Some(&self.worktree))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn command(env: &Env, req: &Request, spec: &Spec, timeout: Duration) -> Cmd {
    let mut cmd = Cmd::new(&spec.program, &[], timeout);
    cmd.args = spec.args.clone();
    cmd.cwd = Some(req.worktree.join(&spec.cwd));
    let mut extra = spec.env.clone();
    extra.extend(
        req.database_url
            .map(|url| ("DATABASE_URL".to_string(), url.to_string())),
    );
    cmd.env_only = Some(host_env(env.parent_env.iter().cloned(), &extra));
    cmd
}

pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), Gap> {
    use std::io::Write;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Gap(format!("{} cannot be written: {e}", path.display())))?;
    file.write_all(bytes)
        .map_err(|e| Gap(format!("{} cannot be written: {e}", path.display())))
}

fn cap_text(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

fn transcript(spec: &Spec, out: &CmdOut) -> String {
    let status = out
        .status
        .map_or("none (timed out or not run)".to_string(), |s| s.to_string());
    let err = if out.stderr.is_empty() {
        String::new()
    } else {
        format!("\n[stderr]\n{}", cap_text(&out.stderr))
    };
    format!(
        "$ {} {}\nexit status: {status}\n\n{}{err}",
        spec.program,
        spec.args.join(" "),
        cap_text(&out.stdout)
    )
}

/// A regular, non-link file of the worktree, read through a handle opened without following a final link, whose parents
/// (canonicalised) stay inside the worktree. At most `limit` bytes: more is an error, or, with `cut`, just the first `limit`.
fn read_inside(worktree: &Path, rel: &str, limit: usize, cut: bool) -> Result<Vec<u8>, Gap> {
    let path = worktree.join(rel);
    let gone = |e: std::io::Error| {
        Gap(format!(
            "{rel} is not at the head (deleted?) or cannot be opened: {e}"
        ))
    };
    let inside = std::fs::canonicalize(worktree)
        .ok()
        .zip(path.parent().and_then(|p| std::fs::canonicalize(p).ok()))
        .is_some_and(|(wt, parent)| parent.starts_with(wt));
    if !inside {
        return Err(Gap(format!(
            "{rel} is outside the worktree (a link in its folders?)"
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(gone)?;
    let meta = file.metadata().map_err(gone)?;
    if !meta.is_file() {
        return Err(Gap(format!("{rel} is not a regular file")));
    }
    if !cut && meta.len() > limit as u64 {
        return Err(Gap(format!("{rel} is larger than {limit} bytes")));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| Gap(format!("{rel} cannot be read: {e}")))?;
    Ok(bytes)
}

pub(crate) fn read_worktree_file(worktree: &Path, rel: &str) -> Result<Vec<u8>, Gap> {
    read_inside(worktree, rel, MAX_TEXT, false)
}

/// How much of a docs file is read for its front matter.
const MAX_FRONT: usize = 16 * 1024;

/// What the plan needs to know of each changed path at the head: that it is a regular file inside the worktree, and, for a
/// docs page, its front matter (a bounded read, no link followed). The pass calls this, and passes only paths that exist.
pub fn read_page_facts(worktree: &Path, changed: &[String]) -> Facts {
    changed
        .iter()
        .map(|path| {
            let fact = if !plain_text_path(path) && !path.starts_with("website/") {
                Err("not a path that can be read as evidence".to_string())
            } else if path.ends_with(".md") || path.ends_with(".mdx") {
                read_inside(worktree, path, MAX_FRONT, true)
                    .map_err(|g| g.0)
                    .and_then(|bytes| parse_front_matter(&String::from_utf8_lossy(&bytes)))
            } else {
                read_inside(worktree, path, 0, true)
                    .map(|_| FrontMatter::default())
                    .map_err(|g| g.0)
            };
            (path.clone(), fact)
        })
        .collect()
}

fn start_server(
    env: &Env,
    req: &Request,
    spec: &Spec,
    root: &str,
    work: &Path,
) -> Result<Server, Gap> {
    if (env.answers)(root) {
        return Err(Gap(format!(
            "something already answers at {root}: the port is not the issue's own"
        )));
    }
    let open = |name: &str| {
        bgstep::create_new(&work.join(name))
            .map_err(|e| Gap(format!("the server's log cannot be made: {e:?}")))
    };
    let (out, err) = (open("server.out")?, open("server.err")?);
    let exit = work.join("server.exit");
    let wrapped = bgstep::wrapper(&command(env, req, spec, env.timing.build), &exit);
    let pid = env
        .spawner
        .spawn(&wrapped, out, err)
        .map_err(|e| Gap(format!("the docs server cannot be started: {e}")))?;
    // From here the guard stops it on every way out.
    let server = Server {
        lease: Lease {
            issue: req.issue.to_string(),
            step: "evidence-server".to_string(),
            head: String::new(),
            pid,
            started_at: 0,
            expires_at: 0,
            heavy: false,
            verdict_path: exit.to_str().map(str::to_string),
        },
        worktree: req.worktree.to_path_buf(),
        stopped: false,
    };
    for _ in 0..env.timing.ready_attempts {
        if (env.answers)(root) {
            return Ok(server);
        }
        if exit.symlink_metadata().is_ok() {
            return Err(Gap("the docs server ended before it answered".to_string()));
        }
        std::thread::sleep(env.timing.ready_every);
    }
    Err(Gap(format!(
        "the docs server did not answer at {root} in time"
    )))
}

/// The trace's screenshots of a browser test, copied into the evidence folder as steps.
fn trace_steps(
    env: &Env,
    req: &Request,
    work: &Path,
    index: usize,
    label: &str,
    steps: &mut Vec<Step>,
) -> Result<(), Gap> {
    let Some(zip) = std::fs::read_dir(work.join(format!("pw-{index}")))
        .ok()
        .and_then(|dirs| {
            let mut zips: Vec<PathBuf> = dirs
                .flatten()
                .map(|d| d.path().join("trace.zip"))
                .filter(|p| p.is_file())
                .collect();
            zips.sort();
            zips.into_iter().next()
        })
    else {
        return Ok(());
    };
    let shots = work.join(format!("trace-{index}"));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&shots)
        .map_err(|e| Gap(format!("{} cannot be made: {e}", shots.display())))?;
    let mut unzip = Cmd::new("unzip", &["-j", "-q", "-o"], env.timing.step);
    unzip.args.extend([
        zip.to_string_lossy().into_owned(),
        "resources/*".to_string(),
        "-d".to_string(),
        shots.to_string_lossy().into_owned(),
    ]);
    unzip.env_only = Some(host_env(env.parent_env.iter().cloned(), &[]));
    let out = env.shell.run(&unzip);
    // 11: the trace holds no screenshots.
    if !matches!(out.status, Some(0) | Some(11)) {
        return Err(Gap(format!(
            "the trace of {label} could not be unzipped (status {:?})",
            out.status
        )));
    }
    let mut images: Vec<PathBuf> = std::fs::read_dir(&shots)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    images.retain(|p| {
        p.extension().is_some_and(|e| e == "jpeg" || e == "png")
            && p.symlink_metadata().is_ok_and(|m| m.is_file())
    });
    images.sort();
    let total = images.len().min(MAX_TRACE_SHOTS);
    for (j, image) in images.iter().take(MAX_TRACE_SHOTS).enumerate() {
        let n = steps.len() as u32 + 1;
        let file = format!(
            "{n:02}-trace-{index}-{}.{}",
            j + 1,
            image.extension().and_then(|e| e.to_str()).unwrap_or("jpeg")
        );
        write_new(
            &req.dir.join(&file),
            &std::fs::read(image)
                .map_err(|e| Gap(format!("a trace screenshot cannot be read: {e}")))?,
        )?;
        steps.push(Step {
            n,
            caption: format!(
                "Screenshot {} of {total} taken by the browser while {label} ran",
                j + 1
            ),
            file,
        });
    }
    Ok(())
}

/// Runs the captures into `req.dir`. Refuses first (nothing started) when the plan holds a gap or was made for another folder.
/// The docs server, if the plan has one, is stopped on every way out. On EVERY way out (success, a failed step, a gap) the
/// work folder is deleted and every file of the evidence folder is scanned (`scan` and the exact token values); a hit deletes
/// the file and the run is a gap naming the file and the pattern.
pub fn run_capture(env: &Env, req: &Request, caps: &[Capture]) -> Result<Vec<Step>, Gap> {
    let gaps: Vec<&str> = caps
        .iter()
        .filter_map(|c| {
            if let Capture::Gap(why) = c {
                Some(why.as_str())
            } else {
                None
            }
        })
        .collect();
    if !gaps.is_empty() {
        return Err(Gap(gaps.join("; ")));
    }
    if lies_inside(req.dir, req.worktree) || !req.dir.is_dir() {
        return Err(Gap(format!(
            "{} is not an evidence folder outside the worktree",
            req.dir.display()
        )));
    }
    let name = req
        .dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let work = req.dir.with_file_name(format!("{name}.work"));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .map_err(|e| Gap(format!("{} cannot be made: {e}", work.display())))?;
    // Whatever the captures did, the server is down when `capture_all` returns (its guard), and then, on every exit, the work
    // folder (server logs, raw traces: unscanned) is gone and every file left in the evidence folder is scanned.
    let result = capture_all(env, req, caps, &work);
    let _ = std::fs::remove_dir_all(&work);
    match (result, sweep(req.dir, &env.secrets)) {
        (Ok(steps), Ok(())) => Ok(steps),
        (Ok(_), Err(swept)) | (Err(swept), Ok(())) => Err(swept),
        (Err(Gap(why)), Err(Gap(swept))) => Err(Gap(format!("{why}; {swept}"))),
    }
}

/// The captures themselves, in order. Holds the docs server's guard, so it is stopped when this returns or unwinds.
fn capture_all(env: &Env, req: &Request, caps: &[Capture], work: &Path) -> Result<Vec<Step>, Gap> {
    let work = work.to_path_buf();
    let mut server: Option<Server> = None;
    let mut steps: Vec<Step> = Vec::new();
    for (index, cap) in caps.iter().enumerate() {
        let next = steps.len() as u32 + 1;
        let step = |caption: &str, file: &str| Step {
            n: next,
            caption: caption.to_string(),
            file: file.to_string(),
        };
        match cap {
            Capture::Gap(_) => unreachable!("gaps were refused above"),
            Capture::Text {
                caption,
                file,
                source,
            } => {
                let bytes = match source {
                    TextSource::GateReport => req.gate_report.as_bytes().to_vec(),
                    TextSource::WorktreeFile(rel) => read_worktree_file(req.worktree, rel)?,
                };
                write_new(&req.dir.join(file), &bytes)?;
                steps.push(step(caption, file));
            }
            Capture::Build(build) => {
                let out = env.shell.run(&command(env, req, build, env.timing.build));
                if out.status != Some(0) {
                    return Err(Gap(format!(
                        "`{} {}` failed (status {:?}): the site cannot be shown",
                        build.program,
                        build.args.join(" "),
                        out.status
                    )));
                }
            }
            Capture::Server { spec, root } => {
                server = Some(start_server(env, req, spec, root, &work)?)
            }
            Capture::Screenshot {
                caption,
                file,
                url,
                out,
                spec,
            } => {
                if out != &req.dir.join(file) {
                    return Err(Gap(format!(
                        "the plan for {file} was made for another folder"
                    )));
                }
                if server.is_none() || !(env.answers)(url) {
                    return Err(Gap(format!(
                        "{url} does not answer, so it has no screenshot"
                    )));
                }
                let run = env.shell.run(&command(env, req, spec, env.timing.step));
                let made = std::fs::symlink_metadata(out).is_ok_and(|m| m.is_file() && m.len() > 0);
                if run.status != Some(0) || !made {
                    return Err(Gap(format!(
                        "the screenshot of {url} failed (status {:?})",
                        run.status
                    )));
                }
                steps.push(step(caption, file));
            }
            Capture::Run {
                caption,
                file,
                spec,
            } => {
                let out = env.shell.run(&command(env, req, spec, env.timing.step));
                write_new(&req.dir.join(file), transcript(spec, &out).as_bytes())?;
                if out.status != Some(0) {
                    return Err(Gap(format!(
                        "`{} {}` did not pass (status {:?})",
                        spec.program,
                        spec.args.join(" "),
                        out.status
                    )));
                }
                steps.push(step(caption, file));
            }
            Capture::Browser {
                caption,
                file,
                spec,
            } => {
                let mut spec = spec.clone();
                spec.args.extend([
                    "--output".to_string(),
                    work.join(format!("pw-{index}"))
                        .to_string_lossy()
                        .into_owned(),
                ]);
                let out = env.shell.run(&command(env, req, &spec, env.timing.step));
                write_new(&req.dir.join(file), transcript(&spec, &out).as_bytes())?;
                if out.status != Some(0) {
                    return Err(Gap(format!(
                        "the browser test `{}` did not pass (status {:?})",
                        spec.args.get(2).map_or("?", String::as_str),
                        out.status
                    )));
                }
                steps.push(step(caption, file));
                trace_steps(env, req, &work, index, file, &mut steps)?;
            }
        }
    }
    if let Some(mut server) = server.take() {
        server
            .stop()
            .map_err(|why| Gap(format!("the docs server may still be running: {why}")))?;
    }
    Ok(steps)
}

/// Scans every file of the folder; each file with a secret is deleted, and the gap names the files and patterns.
pub(crate) fn sweep(dir: &Path, secrets: &[String]) -> Result<(), Gap> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| Gap(format!("{} cannot be read: {e}", dir.display())))?;
    let mut hits = Vec::new();
    for entry in entries.flatten() {
        let (path, name) = (
            entry.path(),
            entry.file_name().to_string_lossy().into_owned(),
        );
        let regular = path.symlink_metadata().is_ok_and(|m| m.is_file());
        let found = if regular {
            match std::fs::read(&path) {
                Ok(bytes) => scan(&bytes, secrets).map(|p| format!("{name} holds {p}")),
                Err(e) => Some(format!("{name} cannot be read: {e}")),
            }
        } else {
            Some(format!("{name} is not a regular file"))
        };
        match found {
            Some(why) => {
                let _ = if regular {
                    std::fs::remove_file(&path)
                } else {
                    std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir_all(&path))
                };
                hits.push(why);
            }
            None => {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    if hits.is_empty() {
        Ok(())
    } else {
        Err(Gap(format!(
            "the evidence was not published: {}",
            hits.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs::File;

    /// `plan_capture` with every changed path existing and no front matter.
    fn plan_of(flow: Flow, changed: &[String], tests: &[NewTest], dir: &Path) -> Vec<Capture> {
        let facts: Facts = changed
            .iter()
            .map(|p| (p.clone(), Ok(FrontMatter::default())))
            .collect();
        plan_capture(flow, changed, &facts, tests, 20007, dir).captures
    }

    fn changed(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    fn dir() -> PathBuf {
        PathBuf::from("/scratch/clm-7/evidence-1")
    }

    // ---- the URL mapping

    fn real_root() -> Option<PathBuf> {
        crate::shared::testutil::cityloom_root().map(|r| std::fs::canonicalize(r).unwrap())
    }

    const FR: &str = "website/i18n/fr-CA/docusaurus-plugin-content-docs/current";

    fn page_of(front: FrontMatter, path: &str) -> Mapped {
        map_path(path, &front)
    }

    fn front(slug: Option<&str>, id: Option<&str>) -> FrontMatter {
        FrontMatter {
            slug: slug.map(String::from),
            id: id.map(String::from),
        }
    }

    /// Read from the real tree under `website/` (the front matter of each file is what decides the address).
    #[test]
    fn the_path_to_page_table_on_the_real_site() {
        let paths = [
            ("website/docs/intro.md", ""),
            ("website/docs/testing/coverage-matrix.md", "coverage-matrix"),
            ("website/docs/testing/test-inventory.md", "test-inventory"),
            ("website/docs/testing/index.md", "testing"),
            ("website/docs/architecture/index.md", "architecture"),
            ("website/docs/testing/levels.md", "testing/levels"),
            ("website/docs/coding-style.md", "coding-style"),
            (
                "website/docs/architecture/runtime.md",
                "architecture/runtime",
            ),
        ];
        let mut all: Vec<(String, String)> = paths
            .iter()
            .map(|(p, page)| (p.to_string(), page.to_string()))
            .collect();
        // The fr-CA mirrors have the same addresses.
        all.extend(
            paths
                .iter()
                .map(|(p, page)| (p.replace("website/docs", FR), page.to_string())),
        );
        let Some(root) = real_root() else { return };
        let facts = read_page_facts(
            &root,
            &all.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        );
        for (path, page) in all {
            let front = facts[&path]
                .clone()
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(
                map_path(&path, &front),
                Mapped::Page(page),
                "{path} {front:?}"
            );
        }
        // The slugs come from the files, not from the path rule.
        assert_eq!(
            facts["website/docs/intro.md"]
                .clone()
                .unwrap()
                .slug
                .as_deref(),
            Some("/")
        );
        assert_eq!(
            facts["website/docs/testing/levels.md"].clone().unwrap(),
            FrontMatter::default()
        );
        // The site's addresses, from its configuration: baseUrl /cityloom/, docs at the root, no trailing slash.
        let config = std::fs::read_to_string(root.join("website/docusaurus.config.ts")).unwrap();
        for line in [
            "baseUrl: \"/cityloom/\"",
            "routeBasePath: \"/\"",
            "trailingSlash: false",
        ] {
            assert!(config.contains(line), "{line}");
        }
    }

    #[test]
    fn the_path_to_page_rules_for_other_shapes() {
        fn page(slug: Option<&str>, id: Option<&str>, path: &str) -> Mapped {
            page_of(front(slug, id), path)
        }
        assert_eq!(
            page(None, None, "website/docs/a/b.md"),
            Mapped::Page("a/b".into())
        );
        assert_eq!(
            page(None, None, "website/docs/guide.mdx"),
            Mapped::Page("guide".into())
        );
        assert_eq!(
            page(None, None, "website/docs/index.md"),
            Mapped::Page("".into())
        );
        assert_eq!(
            page(None, Some("renamed"), "website/docs/a/b.md"),
            Mapped::Page("a/renamed".into())
        );
        assert_eq!(
            page(Some("x"), None, "website/docs/a/b.md"),
            Mapped::Page("a/x".into()),
            "a slug without a slash is beside the file"
        );
        assert_eq!(
            page(Some("/x/y"), Some("ignored"), "website/docs/a/b.md"),
            Mapped::Page("x/y".into()),
            "a slug wins over an id"
        );
        assert_eq!(
            page(Some("/"), None, &format!("{FR}/intro.md")),
            Mapped::Page("".into())
        );
        assert_eq!(page(None, None, "CLAUDE.md"), Mapped::Outside);
        assert_eq!(page(None, None, "docs/superpowers/x.md"), Mapped::Outside);
        // Not evidence-bearing: skipped, never a gap.
        for skipped in [
            "website/sidebars.ts",
            "website/docs/img/a.png",
            "website/docs/testing/_category_.json",
            "website/i18n/fr-CA/code.json",
            "website/docs/_partial.md",
            "website/README.md",
        ] {
            assert_eq!(page(None, None, skipped), Mapped::Skipped, "{skipped}");
        }
        // Ambiguous or unknown shapes: gaps, never guessed.
        fn gap(slug: Option<&str>, id: Option<&str>, path: &str) {
            assert!(
                matches!(page(slug, id, path), Mapped::Gap(_)),
                "{path} {slug:?} {id:?}"
            );
        }
        gap(None, None, "website/docs/README.md");
        gap(None, None, "website/docs/testing/testing.md");
        gap(None, Some("x"), "website/docs/testing/index.md");
        gap(None, Some("a/b"), "website/docs/x.md");
        gap(Some("/a b"), None, "website/docs/x.md");
        gap(Some("/a/"), None, "website/docs/x.md");
        gap(Some("/../x"), None, "website/docs/x.md");
        gap(Some("/a?b"), None, "website/docs/x.md");
        for odd in [
            "website/docs/01-intro.md",
            "website/docs/a b.md",
            "website/docs/../x.md",
            "website/docs/a?x.md",
            "website/docs/a#b.md",
            "website/docs/é.md",
        ] {
            gap(None, None, odd);
        }
    }

    #[test]
    fn front_matter_is_read_plainly_or_refused() {
        let ok = |t: &str| parse_front_matter(t).unwrap();
        assert_eq!(ok("no front matter\n"), FrontMatter::default());
        assert_eq!(
            ok("---\nid: a\nslug: /b\ntitle: T\n---\nbody slug: /no\n"),
            front(Some("/b"), Some("a"))
        );
        assert_eq!(ok("---\nslug: \"/q\"\n---\n"), front(Some("/q"), None));
        assert_eq!(
            ok("\u{FEFF}---\nslug: /\n---\n"),
            front(Some("/"), None),
            "a byte order mark does not hide the front matter"
        );
        assert_eq!(
            map_path(
                "website/docs/intro.md",
                &ok("\u{FEFF}---\nid: intro\nslug: /\n---\n")
            ),
            Mapped::Page("".into())
        );
        assert_eq!(ok("---\n  slug: /nested\n---\n"), FrontMatter::default());
        for bad in [
            "---\nslug: /a\nslug: /b\n---\n",
            "---\nslug: /a # c\n---\n",
            "---\nslug: [a]\n---\n",
            "---\nslug:\n---\n",
            "---\nslug: /a\nnever closed\n",
            "---\nid: &x a\n---\n",
        ] {
            assert!(parse_front_matter(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn page_facts_are_read_with_a_bounded_read_and_never_through_a_link() {
        let (_tmp, _gates, wt) = world();
        std::fs::create_dir_all(wt.join("website/docs")).unwrap();
        std::fs::write(wt.join("website/docs/a.md"), "---\nslug: /a1\n---\n").unwrap();
        std::fs::write(
            wt.join("website/docs/long.md"),
            format!("---\nslug: /l\n---\n{}", "x".repeat(100_000)),
        )
        .unwrap();
        std::fs::write(
            wt.join("website/docs/open.md"),
            format!("---\ntitle: {}", "x".repeat(100_000)),
        )
        .unwrap();
        std::os::unix::fs::symlink("/etc/hosts", wt.join("website/docs/link.md")).unwrap();
        std::fs::write(wt.join("website/logo.png"), [0u8; 4]).unwrap();
        let paths = changed(&[
            "website/docs/a.md",
            "website/docs/long.md",
            "website/docs/open.md",
            "website/docs/link.md",
            "website/docs/gone.md",
            "website/logo.png",
        ]);
        let facts = read_page_facts(&wt, &paths);
        assert_eq!(facts["website/docs/a.md"], Ok(front(Some("/a1"), None)));
        assert_eq!(facts["website/docs/long.md"], Ok(front(Some("/l"), None)));
        assert!(
            facts["website/docs/open.md"].is_err(),
            "front matter longer than the bounded read"
        );
        assert!(facts["website/docs/link.md"].is_err());
        assert!(facts["website/docs/gone.md"].is_err());
        assert_eq!(facts["website/logo.png"], Ok(FrontMatter::default()));
        // The plan turns each failure into a gap at plan time.
        let plan = plan_capture(Flow::Docs, &paths, &facts, &[], 20007, &dir());
        assert_eq!(
            plan.captures
                .iter()
                .filter(|c| matches!(c, Capture::Gap(_)))
                .count(),
            3,
            "{plan:?}"
        );
    }

    #[test]
    fn hostile_names_are_refused_and_never_reach_a_url_or_a_command() {
        let hostile = [
            "website/docs/a/../../b.md",
            "website/docs/a%2fb.md",
            "website/docs/a;b.md",
            "website/docs/$(x).md",
            "website/docs/a\nb.md",
            "website/docs/.hidden.md",
        ];
        let caps = plan_of(Flow::Docs, &changed(&hostile), &[], &dir());
        assert!(
            caps.iter().all(|c| !matches!(
                c,
                Capture::Screenshot { .. } | Capture::Server { .. } | Capture::Build(_)
            )),
            "{caps:?}"
        );
        assert_eq!(
            caps.iter().filter(|c| matches!(c, Capture::Gap(_))).count(),
            hostile.len()
        );
        // A hostile slug or id from the front matter is no address either.
        for bad in ["/a/../b", "/a b", "/a;b", "/$(x)", "//x", "/a%2fb"] {
            assert!(
                matches!(
                    page_of(front(Some(bad), None), "website/docs/x.md"),
                    Mapped::Gap(_)
                ),
                "{bad}"
            );
        }
        // Outside the site: a path with `..`, an absolute path or odd bytes is no text path either.
        for bad in [
            "../secret.md",
            "/etc/passwd",
            "a/../b.md",
            "a b.md",
            "-rf.md",
        ] {
            let caps = plan_of(Flow::Docs, &changed(&[bad]), &[], &dir());
            assert!(caps.iter().any(|c| matches!(c, Capture::Gap(_))), "{bad}");
            assert!(
                !caps.iter().any(|c| matches!(
                    c,
                    Capture::Text {
                        source: TextSource::WorktreeFile(_),
                        ..
                    }
                )),
                "{bad}"
            );
        }
        let tests = [
            NewTest::Rust {
                name: "a; rm -rf /".into(),
            },
            NewTest::Rust {
                name: "--help".into(),
            },
            NewTest::Browser {
                spec: "../x.spec.ts".into(),
                line: 3,
            },
        ];
        let caps = plan_of(
            Flow::Tests,
            &changed(&["tests/e2e/tests/../x.spec.ts"]),
            &tests,
            &dir(),
        );
        assert_eq!(
            caps.iter().filter(|c| matches!(c, Capture::Gap(_))).count(),
            3,
            "{caps:?}"
        );
    }

    // ---- the plans

    #[test]
    fn the_docs_plan_has_the_report_the_build_the_server_then_both_languages_per_page() {
        let paths = changed(&[
            "website/docs/testing/index.md",
            "website/docs/intro.md",
            &format!("{FR}/testing/index.md"),
            "CLAUDE.md",
        ]);
        let Some(root) = real_root() else { return };
        let facts = read_page_facts(&root, &paths[..3]);
        let mut facts = facts;
        facts.insert("CLAUDE.md".into(), Ok(FrontMatter::default()));
        let plan = plan_capture(Flow::Docs, &paths, &facts, &[], 20007, &dir());
        let caps = plan.captures;
        assert!(plan.skipped.is_empty());
        assert!(matches!(
            &caps[0],
            Capture::Text {
                source: TextSource::GateReport,
                ..
            }
        ));
        assert_eq!(caps[1], Capture::Build(spec("just", &["docs-build"], "")));
        assert_eq!(
            caps[2],
            Capture::Server {
                spec: spec(
                    "npx",
                    &["docusaurus", "serve", "--no-open", "--port", "20007"],
                    "website"
                ),
                root: "http://localhost:20007/cityloom/".into()
            }
        );
        let urls: Vec<&str> = caps
            .iter()
            .filter_map(|c| {
                if let Capture::Screenshot { url, .. } = c {
                    Some(url.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            urls,
            [
                "http://localhost:20007/cityloom/testing",
                "http://localhost:20007/cityloom/fr-CA/testing",
                "http://localhost:20007/cityloom/",
                "http://localhost:20007/cityloom/fr-CA"
            ]
        );
        let Capture::Screenshot {
            spec: shot, out, ..
        } = &caps[3]
        else {
            panic!("{caps:?}")
        };
        assert_eq!(shot.args[..3], ["playwright", "screenshot", "--full-page"]);
        assert_eq!(
            (shot.cwd.as_str(), out.parent().unwrap()),
            ("tests/e2e", dir().as_path())
        );
        assert!(
            matches!(&caps[7], Capture::Text { source: TextSource::WorktreeFile(p), .. } if p == "CLAUDE.md")
        );
        assert_eq!(caps.len(), 8);
    }

    #[test]
    fn a_docs_branch_with_only_text_files_builds_and_serves_nothing() {
        let caps = plan_of(Flow::Docs, &changed(&["CLAUDE.md"]), &[], &dir());
        assert_eq!(caps.len(), 2);
        assert!(caps.iter().all(|c| matches!(c, Capture::Text { .. })));
    }

    #[test]
    fn assets_are_skipped_and_named_in_the_gate_report_caption_not_a_gap() {
        let paths = changed(&["website/docs/img/a.png", "website/sidebars.ts", "CLAUDE.md"]);
        let facts: Facts = paths
            .iter()
            .map(|p| (p.clone(), Ok(FrontMatter::default())))
            .collect();
        let plan = plan_capture(Flow::Docs, &paths, &facts, &[], 20007, &dir());
        assert_eq!(
            plan.skipped,
            ["website/docs/img/a.png", "website/sidebars.ts"]
        );
        assert!(
            !plan.captures.iter().any(|c| matches!(c, Capture::Gap(_))),
            "{plan:?}"
        );
        let Capture::Text { caption, .. } = &plan.captures[0] else {
            panic!("{plan:?}")
        };
        assert!(
            caption.contains("website/docs/img/a.png") && caption.contains("website/sidebars.ts"),
            "{caption}"
        );
    }

    #[test]
    fn a_plan_with_nothing_left_after_skipping_is_a_gap() {
        let paths = changed(&[
            "website/docs/img/a.png",
            "website/docs/testing/_category_.json",
        ]);
        let facts: Facts = paths
            .iter()
            .map(|p| (p.clone(), Ok(FrontMatter::default())))
            .collect();
        let plan = plan_capture(Flow::Docs, &paths, &facts, &[], 20007, &dir());
        assert_eq!(plan.skipped.len(), 2);
        assert!(
            plan.captures
                .iter()
                .any(|c| matches!(c, Capture::Gap(why) if why.contains("nothing to capture"))),
            "{plan:?}"
        );
        // The tests flow with no new test is the same.
        let plan = plan_capture(Flow::Tests, &[], &BTreeMap::new(), &[], 20007, &dir());
        assert!(
            plan.captures
                .iter()
                .any(|c| matches!(c, Capture::Gap(why) if why.contains("nothing to capture"))),
            "{plan:?}"
        );
    }

    #[test]
    fn a_deleted_or_missing_changed_path_is_a_gap_at_plan_time() {
        let paths = changed(&["CLAUDE.md", "docs/gone.md"]);
        let mut facts: Facts = BTreeMap::new();
        facts.insert("CLAUDE.md".into(), Ok(FrontMatter::default()));
        let plan = plan_capture(Flow::Docs, &paths, &facts, &[], 20007, &dir());
        assert!(
            plan.captures
                .iter()
                .any(|c| matches!(c, Capture::Gap(why) if why.contains("docs/gone.md"))),
            "{plan:?}"
        );
    }

    #[test]
    fn the_tests_plan_has_the_report_and_each_new_tests_own_run() {
        let tests = [
            NewTest::Rust {
                name: "a::b::it_works".into(),
            },
            NewTest::Browser {
                spec: "street.spec.ts".into(),
                line: 12,
            },
        ];
        let caps = plan_of(
            Flow::Tests,
            &changed(&["tests/e2e/tests/street.spec.ts"]),
            &tests,
            &dir(),
        );
        assert_eq!(caps.len(), 3);
        let Capture::Run { spec: rust, .. } = &caps[1] else {
            panic!("{caps:?}")
        };
        assert_eq!(rust.args, ["test", "a::b::it_works", "--", "--exact"]);
        let Capture::Browser { spec: browser, .. } = &caps[2] else {
            panic!("{caps:?}")
        };
        assert_eq!(
            browser.args,
            [
                "playwright",
                "test",
                "tests/street.spec.ts:12",
                "--trace",
                "on"
            ]
        );
        assert_eq!(
            (browser.cwd.as_str(), browser.env.clone()),
            (
                "tests/e2e",
                vec![("E2E_PORT".to_string(), "20007".to_string())]
            )
        );
    }

    #[test]
    fn a_browser_test_the_branch_did_not_change_is_a_gap() {
        let tests = [NewTest::Browser {
            spec: "street.spec.ts".into(),
            line: 12,
        }];
        let caps = plan_of(
            Flow::Tests,
            &changed(&["tests/e2e/tests/other.spec.ts"]),
            &tests,
            &dir(),
        );
        assert!(matches!(&caps[1], Capture::Gap(_)));
        // The code flow's plan is `evidence_app`'s: with no page changed it holds the gate report alone.
        assert!(matches!(
            plan_of(Flow::Code, &[], &[], &dir()).as_slice(),
            [Capture::Text { .. }]
        ));
    }

    // ---- the folder

    fn world() -> (tempfile::TempDir, GateCmd, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (main, worktrees) = (root.join("main"), root.join("worktrees"));
        let wt = worktrees.join("clm-7");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        let gates = GateCmd {
            main,
            logs_dir: root.join("logs"),
            scratch_dir: root.join("scratch"),
            worktrees,
            docs_timeout: Duration::from_secs(60),
            tests_timeout: Duration::from_secs(60),
            parent_env: Vec::new(),
        };
        (tmp, gates, wt)
    }

    #[test]
    fn folder_numbering_never_reuses_a_folder() {
        let (_tmp, gates, wt) = world();
        let first = new_evidence_dir(&gates, "CLM-7", &wt).unwrap();
        assert!(first.ends_with("clm-7/evidence-1"));
        std::fs::write(first.join("keep"), "x").unwrap();
        // A hole is not filled, a file or a link named like a folder is skipped.
        std::fs::File::create(first.with_file_name("evidence-2")).unwrap();
        std::os::unix::fs::symlink("/tmp", first.with_file_name("evidence-3")).unwrap();
        let next = new_evidence_dir(&gates, "CLM-7", &wt).unwrap();
        assert!(next.ends_with("clm-7/evidence-4"), "{next:?}");
        assert!(first.join("keep").exists());
        assert_eq!(
            std::fs::metadata(&next).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn the_folder_must_lie_outside_the_main_checkout_and_the_worktrees() {
        let (_tmp, mut gates, wt) = world();
        gates.scratch_dir = gates.main.join("scratch");
        assert!(new_evidence_dir(&gates, "CLM-7", &wt).is_err());
        gates.scratch_dir = wt.join("scratch");
        assert!(new_evidence_dir(&gates, "CLM-7", &wt).is_err());
        gates.scratch_dir = gates.worktrees.join("clm-9/scratch");
        std::fs::create_dir_all(gates.worktrees.join("clm-9")).unwrap();
        assert!(new_evidence_dir(&gates, "CLM-7", &wt).is_err());
        for bad in ["clm-7", "CLM-", "CLM-7/../x", "CLM-x"] {
            assert!(new_evidence_dir(&gates, bad, &wt).is_err(), "{bad}");
        }
    }

    // ---- the secret scan

    fn made(parts: &[&str]) -> Vec<u8> {
        format!("some text before {} and after\n", parts.concat()).into_bytes()
    }

    #[test]
    fn each_secret_pattern_is_detected() {
        let a36 = "a1B2".repeat(9);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("a GitHub token", made(&["ghp_", &a36])),
            ("a GitHub token", made(&["ghs_", &a36])),
            (
                "a GitHub fine-grained token",
                made(&["github", "_pat_", &a36]),
            ),
            ("a Linear key", made(&["lin_", "api_", &a36])),
            ("a Linear key", made(&["lin_", "oauth_", &a36])),
            (
                "an Anthropic key",
                made(&["sk-", "ant-", "api03-abcDEF123456"]),
            ),
            ("an sk- key", made(&["sk", "-", &a36])),
            ("a Slack token", made(&["xo", "xb-", "123456789012-abcdef"])),
            (
                "an AWS access key id",
                made(&["AK", "IA", "ABCDEFGHIJKLMNOP"]),
            ),
            (
                "a private key block",
                made(&["-----BEGIN ", "RSA PRIVATE KEY-----"]),
            ),
            (
                "a private key block",
                made(&["-----BEGIN ", "PRIVATE KEY-----"]),
            ),
            (
                "an Authorization header",
                made(&["Authorization: ", "Bearer abcdefgh12345678"]),
            ),
            (
                "an Authorization header",
                made(&["authorization:", "abcdefgh12345678"]),
            ),
            ("a Bearer credential", made(&["Bea", "rer ", &a36])),
            (
                "a database URL with a password",
                made(&["postgres", "://app:hunter2@db.example/x"]),
            ),
            (
                "a database URL with a password",
                made(&["postgresql", "://app:hunter2@localhost"]),
            ),
        ];
        for (want, bytes) in cases {
            assert_eq!(
                scan(&bytes, &[]),
                Some(want),
                "{}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    #[test]
    fn exact_token_values_are_detected_even_when_they_have_no_known_shape() {
        let bytes = b"binary \x00\x01 zzKilnHeldValue99 \xff".to_vec();
        assert_eq!(
            scan(&bytes, &["zzKilnHeldValue99".to_string()]),
            Some("a token value Kiln holds")
        );
        assert_eq!(scan(&bytes, &[String::new()]), None);
    }

    #[test]
    fn ordinary_text_and_binaries_are_not_flagged() {
        let prose = "The task-force of disk-partition-layout tools said: use `Authorization: Bearer <token>`, see postgres://localhost/db and \
                     postgres://user@host, a sk- prefix, ghp_ short, Bearer tokens, AKIA, -----BEGIN CERTIFICATE-----";
        assert_eq!(scan(prose.as_bytes(), &[]), None);
        // A screenshot-like binary: a PNG signature and pseudo-random bytes.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for _ in 0..400_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            png.push((state >> 33) as u8);
        }
        assert_eq!(scan(&png, &[]), None);
    }

    // ---- running

    #[derive(Default)]
    struct FakeShell {
        calls: RefCell<Vec<Cmd>>,
        fail_screenshot: Cell<bool>,
        screenshot_bytes: RefCell<Vec<u8>>,
        test_status: Cell<Option<i32>>,
    }

    impl FakeShell {
        fn new() -> FakeShell {
            let fake = FakeShell::default();
            *fake.screenshot_bytes.borrow_mut() = b"\x89PNG\r\n\x1a\nfake image".to_vec();
            fake.test_status.set(Some(0));
            fake
        }
    }

    impl Shell for FakeShell {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            self.calls.borrow_mut().push(cmd.clone());
            let ok = |stdout: &str| CmdOut {
                stdout: stdout.to_string(),
                stderr: String::new(),
                status: Some(0),
            };
            match (
                cmd.program.as_str(),
                cmd.args.first().map(String::as_str),
                cmd.args.get(1).map(String::as_str),
            ) {
                ("npx", Some("playwright"), Some("screenshot")) if self.fail_screenshot.get() => {
                    CmdOut {
                        stdout: String::new(),
                        stderr: "boom".into(),
                        status: Some(1),
                    }
                }
                ("npx", Some("playwright"), Some("screenshot")) => {
                    std::fs::write(cmd.args.last().unwrap(), &*self.screenshot_bytes.borrow())
                        .unwrap();
                    ok("")
                }
                ("cargo", ..) | ("npx", Some("playwright"), Some("test")) => CmdOut {
                    stdout: "test ... ok".into(),
                    stderr: String::new(),
                    status: self.test_status.get(),
                },
                _ => ok(""),
            }
        }
    }

    /// Hands out pids that belong to no process and records the wrapper commands.
    #[derive(Default)]
    struct FakeSpawner {
        spawned: RefCell<Vec<Cmd>>,
    }

    impl Spawner for FakeSpawner {
        fn spawn(&self, wrapper: &Cmd, _out: File, _err: File) -> Result<u32, String> {
            self.spawned.borrow_mut().push(wrapper.clone());
            Ok(2_000_000_123)
        }
    }

    /// The first question (the port is free) is answered no, every later one yes.
    fn free_then_up() -> impl Fn(&str) -> bool {
        let asked = Cell::new(0);
        move |_| {
            asked.set(asked.get() + 1);
            asked.get() > 1
        }
    }

    fn parent() -> Vec<(String, String)> {
        [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/h"),
            ("GH_TOKEN", "t"),
            ("LINEAR_API_KEY", "k"),
            ("DATABASE_URL", "postgres://u:p@h/db"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn timing() -> Timing {
        Timing {
            step: Duration::from_secs(5),
            build: Duration::from_secs(5),
            ready_attempts: 3,
            ready_every: Duration::from_millis(5),
        }
    }

    struct Run {
        _tmp: tempfile::TempDir,
        wt: PathBuf,
        dir: PathBuf,
    }

    fn run_dir() -> Run {
        let (tmp, gates, wt) = world();
        std::fs::write(wt.join("CLAUDE.md"), "# Notes at the head\n").unwrap();
        let dir = new_evidence_dir(&gates, "CLM-7", &wt).unwrap();
        Run { _tmp: tmp, wt, dir }
    }

    fn request<'a>(run: &'a Run, report: &'a str) -> Request<'a> {
        Request {
            issue: "CLM-7",
            worktree: &run.wt,
            dir: &run.dir,
            gate_report: report,
            database_url: None,
        }
    }

    fn docs_plan(run: &Run) -> Vec<Capture> {
        plan_of(
            Flow::Docs,
            &changed(&["website/docs/intro.md", "CLAUDE.md"]),
            &[],
            &run.dir,
        )
    }

    #[test]
    fn a_docs_run_writes_numbered_steps_private_files_and_runs_only_argv_with_a_filtered_env() {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let steps = run_capture(
            &env,
            &request(&run, "PASS docs gate\nthe pages changed\n"),
            &docs_plan(&run),
        )
        .unwrap();
        let files: Vec<&str> = steps.iter().map(|s| s.file.as_str()).collect();
        assert_eq!(steps.iter().map(|s| s.n).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(
            files,
            [
                "01-gate-report.txt",
                "03-intro-en.png",
                "04-intro-fr-CA.png",
                "05-CLAUDE-md.txt"
            ]
        );
        for step in &steps {
            let meta = std::fs::metadata(run.dir.join(&step.file)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{}", step.file);
            assert!(!step.caption.is_empty());
        }
        assert_eq!(
            std::fs::read_to_string(run.dir.join(&steps[3].file)).unwrap(),
            "# Notes at the head\n"
        );
        for cmd in shell
            .calls
            .borrow()
            .iter()
            .chain(spawner.spawned.borrow().iter())
        {
            let names: Vec<&str> = cmd
                .env_only
                .as_ref()
                .expect("env_only")
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            assert!(
                !names.contains(&"GH_TOKEN") && !names.contains(&"LINEAR_API_KEY"),
                "{cmd:?}"
            );
            assert!(
                !["sh", "bash"].contains(&cmd.program.as_str())
                    || cmd.args[0] == "-c" && cmd.args[2] == "kiln-step",
                "{cmd:?}"
            );
        }
        assert_eq!(spawner.spawned.borrow()[0].args[2], "kiln-step");
        // The server's logs are outside the folder the steps are published from.
        assert!(
            std::fs::read_dir(&run.dir)
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with("server"))
        );
    }

    #[test]
    fn a_failing_build_or_a_planned_gap_starts_nothing() {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let mut plan = docs_plan(&run);
        plan.push(Capture::Gap("website/sidebars.ts is a site file".into()));
        let gap = run_capture(&env, &request(&run, "r"), &plan).unwrap_err();
        assert!(gap.0.contains("sidebars"));
        assert!(shell.calls.borrow().is_empty() && spawner.spawned.borrow().is_empty());
        assert_eq!(std::fs::read_dir(&run.dir).unwrap().count(), 0);
    }

    /// Spawns for real (the wrapper and its program) and remembers the pid.
    struct Recording(RefCell<Vec<u32>>);

    impl Spawner for Recording {
        fn spawn(&self, wrapper: &Cmd, out: File, err: File) -> Result<u32, String> {
            let pid = bgstep::RealSpawner.spawn(wrapper, out, err)?;
            self.0.borrow_mut().push(pid);
            Ok(pid)
        }
    }

    fn group_gone(pid: u32) -> bool {
        let gone = || {
            // SAFETY: signal 0 only asks whether the group exists.
            unsafe {
                libc::kill(-(pid as libc::pid_t), 0) == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
        };
        (0..100).any(|_| {
            gone() || {
                std::thread::sleep(Duration::from_millis(50));
                false
            }
        }) && gone()
    }

    fn with_real_server(plan: &mut [Capture]) {
        for cap in plan {
            if let Capture::Server { spec, .. } = cap {
                *spec = Spec {
                    program: "sleep".into(),
                    args: vec!["300".into()],
                    cwd: "".into(),
                    env: vec![],
                };
            }
        }
    }

    #[test]
    fn the_server_is_stopped_when_a_screenshot_fails() {
        let run = run_dir();
        let (shell, spawner, answers) = (
            FakeShell::new(),
            Recording(RefCell::new(vec![])),
            free_then_up(),
        );
        shell.fail_screenshot.set(true);
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let mut plan = docs_plan(&run);
        with_real_server(&mut plan);
        let gap = run_capture(&env, &request(&run, "r"), &plan).unwrap_err();
        assert!(gap.0.contains("screenshot"), "{gap}");
        let pid = spawner.0.borrow()[0];
        assert!(
            group_gone(pid),
            "the server's process group {pid} is still there"
        );
    }

    #[test]
    fn the_server_is_stopped_when_the_run_succeeds_and_when_it_never_answers() {
        let run = run_dir();
        let (shell, spawner) = (FakeShell::new(), Recording(RefCell::new(vec![])));
        let answers = free_then_up();
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let mut plan = docs_plan(&run);
        with_real_server(&mut plan);
        run_capture(&env, &request(&run, "r"), &plan).unwrap();
        assert!(group_gone(spawner.0.borrow()[0]));
        // Never answers: the first question (free) is no, then no again until the wait is over.
        let run = run_dir();
        let never = |_: &str| false;
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &never,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let mut plan = docs_plan(&run);
        with_real_server(&mut plan);
        let gap = run_capture(&env, &request(&run, "r"), &plan).unwrap_err();
        assert!(gap.0.contains("did not answer"), "{gap}");
        assert!(group_gone(spawner.0.borrow()[1]));
    }

    #[test]
    fn the_server_is_stopped_when_the_run_panics() {
        let run = run_dir();
        struct Panicky;
        impl Shell for Panicky {
            fn run(&self, cmd: &Cmd) -> CmdOut {
                if cmd.program == "npx" {
                    panic!("shell blew up");
                }
                CmdOut {
                    stdout: String::new(),
                    stderr: String::new(),
                    status: Some(0),
                }
            }
        }
        let (spawner, answers) = (Recording(RefCell::new(vec![])), free_then_up());
        let env = Env {
            shell: &Panicky,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let mut plan = docs_plan(&run);
        with_real_server(&mut plan);
        let req = request(&run, "r");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_capture(&env, &req, &plan)
        }));
        assert!(result.is_err());
        assert!(group_gone(spawner.0.borrow()[0]));
    }

    #[test]
    fn a_port_that_already_answers_is_a_gap_and_nothing_is_started() {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), |_: &str| true);
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let gap = run_capture(&env, &request(&run, "r"), &docs_plan(&run)).unwrap_err();
        assert!(gap.0.contains("already answers"), "{gap}");
        assert!(spawner.spawned.borrow().is_empty());
    }

    fn token_run(
        report: &str,
        screenshot: &[u8],
        secrets: Vec<String>,
    ) -> (Run, Result<Vec<Step>, Gap>) {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        *shell.screenshot_bytes.borrow_mut() = screenshot.to_vec();
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets,
            timing: timing(),
        };
        let result = run_capture(&env, &request(&run, report), &docs_plan(&run));
        (run, result)
    }

    #[test]
    fn a_capture_containing_a_token_is_a_gap_and_not_published() {
        let ghs = format!("ghs_{}", "Zz9".repeat(12));
        // In the gate report text.
        let (run, result) = token_run(
            &format!("report with {ghs} inside"),
            b"\x89PNGclean",
            vec![],
        );
        let gap = result.unwrap_err();
        assert!(
            gap.0.contains("01-gate-report.txt") && gap.0.contains("a GitHub token"),
            "{gap}"
        );
        assert!(!gap.0.contains(&ghs));
        assert!(!run.dir.join("01-gate-report.txt").exists());
        // In a screenshot's bytes (a PNG text chunk), by pattern.
        let png = [
            b"\x89PNG\r\n\x1a\ntEXt".as_slice(),
            format!("lin_api_{}", "Ab1".repeat(10)).as_bytes(),
        ]
        .concat();
        let (run, result) = token_run("clean report", &png, vec![]);
        let gap = result.unwrap_err();
        assert!(
            gap.0.contains("a Linear key") && gap.0.contains("intro-en.png"),
            "{gap}"
        );
        assert!(
            !run.dir.join("03-intro-en.png").exists() && !run.dir.join("02-intro-en.png").exists()
        );
        assert_eq!(
            std::fs::read_dir(&run.dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".png"))
                .count(),
            0
        );
        // The exact value of a token Kiln holds, which has no shape of its own.
        let (run, result) = token_run(
            "clean report",
            b"\x89PNG....opaque-app-token-value....",
            vec!["opaque-app-token-value".to_string()],
        );
        let gap = result.unwrap_err();
        assert!(gap.0.contains("a token value Kiln holds"), "{gap}");
        assert!(!gap.0.contains("opaque-app-token-value"));
        assert_eq!(
            std::fs::read_dir(&run.dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".png"))
                .count(),
            0
        );
        // A clean run passes.
        let (_run, result) = token_run(
            "clean report",
            b"\x89PNG\r\n\x1a\nclean",
            vec!["opaque-app-token-value".to_string()],
        );
        assert_eq!(result.unwrap().len(), 5 - 1);
    }

    #[test]
    fn a_non_site_file_is_captured_as_text_at_the_head_and_a_link_or_missing_file_is_a_gap() {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let plan = plan_of(Flow::Docs, &changed(&["CLAUDE.md"]), &[], &run.dir);
        let steps = run_capture(&env, &request(&run, "r"), &plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(run.dir.join(&steps[1].file)).unwrap(),
            "# Notes at the head\n"
        );
        assert!(steps[1].caption.contains("CLAUDE.md") && spawner.spawned.borrow().is_empty());
        // A link to a host file is never followed.
        std::os::unix::fs::symlink("/etc/hosts", run.wt.join("LINK.md")).unwrap();
        let run2 = run_dir();
        std::os::unix::fs::symlink("/etc/hosts", run2.wt.join("LINK.md")).unwrap();
        let plan = plan_of(Flow::Docs, &changed(&["LINK.md"]), &[], &run2.dir);
        assert!(
            run_capture(&env, &request(&run2, "r"), &plan)
                .unwrap_err()
                .0
                .contains("cannot be opened")
        );
        let run3 = run_dir();
        let plan = plan_of(Flow::Docs, &changed(&["GONE.md"]), &[], &run3.dir);
        assert!(
            run_capture(&env, &request(&run3, "r"), &plan)
                .unwrap_err()
                .0
                .contains("not at the head")
        );
    }

    #[test]
    fn a_tests_run_keeps_each_tests_output_and_a_failing_test_is_a_gap() {
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let tests = [
            NewTest::Rust {
                name: "a::it_works".into(),
            },
            NewTest::Browser {
                spec: "street.spec.ts".into(),
                line: 9,
            },
        ];
        let plan = plan_of(
            Flow::Tests,
            &changed(&["tests/e2e/tests/street.spec.ts"]),
            &tests,
            &run.dir,
        );
        let mut req = request(&run, "full tests report");
        req.database_url = Some("postgres://issue7");
        let steps = run_capture(&env, &req, &plan).unwrap();
        assert_eq!(steps.len(), 3);
        let text = std::fs::read_to_string(run.dir.join(&steps[1].file)).unwrap();
        assert!(
            text.starts_with("$ cargo test a::it_works -- --exact\nexit status: 0"),
            "{text}"
        );
        let calls = shell.calls.borrow();
        let browser = calls.iter().find(|c| c.program == "npx").unwrap();
        let env_of = |c: &Cmd, n: &str| {
            c.env_only
                .as_ref()
                .unwrap()
                .iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(env_of(browser, "E2E_PORT").as_deref(), Some("20007"));
        assert_eq!(
            env_of(browser, "DATABASE_URL").as_deref(),
            Some("postgres://issue7")
        );
        assert!(browser.args.iter().any(|a| a == "--output"));
        drop(calls);
        shell.test_status.set(Some(101));
        let run = run_dir();
        let plan = plan_of(Flow::Tests, &[], &tests[..1], &run.dir);
        assert!(
            run_capture(&env, &request(&run, "r"), &plan)
                .unwrap_err()
                .0
                .contains("did not pass")
        );
    }

    #[test]
    fn a_link_to_a_file_or_a_folder_outside_the_worktree_is_never_followed() {
        let run = run_dir();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.md"), "host file").unwrap();
        std::os::unix::fs::symlink(outside.path(), run.wt.join("linked")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.md"), run.wt.join("LINK.md"))
            .unwrap();
        for rel in ["linked/secret.md", "LINK.md"] {
            assert!(read_worktree_file(&run.wt, rel).is_err(), "{rel}");
        }
        assert!(read_worktree_file(&run.wt, "CLAUDE.md").is_ok());
    }

    #[test]
    fn a_token_in_an_earlier_file_is_deleted_when_a_later_step_fails() {
        let ghs = format!("ghs_{}", "Zz9".repeat(12));
        let run = run_dir();
        let (shell, spawner, answers) = (FakeShell::new(), FakeSpawner::default(), free_then_up());
        shell.fail_screenshot.set(true);
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let gap = run_capture(
            &env,
            &request(&run, &format!("report {ghs}")),
            &docs_plan(&run),
        )
        .unwrap_err();
        assert!(
            gap.0.contains("screenshot")
                && gap.0.contains("01-gate-report.txt")
                && gap.0.contains("a GitHub token"),
            "{gap}"
        );
        assert!(!gap.0.contains(&ghs));
        assert!(!run.dir.join("01-gate-report.txt").exists());
    }

    #[test]
    fn a_failing_tests_transcript_with_a_token_is_deleted() {
        let run = run_dir();
        struct Leaky;
        impl Shell for Leaky {
            fn run(&self, _cmd: &Cmd) -> CmdOut {
                CmdOut {
                    stdout: String::new(),
                    stderr: format!("panicked: key {}{}", "lin_api_", "Ab1".repeat(10)),
                    status: Some(101),
                }
            }
        }
        let (spawner, answers) = (FakeSpawner::default(), free_then_up());
        let env = Env {
            shell: &Leaky,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        let tests = [NewTest::Rust {
            name: "a::it_works".into(),
        }];
        let gap = run_capture(
            &env,
            &request(&run, "r"),
            &plan_of(Flow::Tests, &[], &tests, &run.dir),
        )
        .unwrap_err();
        assert!(
            gap.0.contains("did not pass") && gap.0.contains("a Linear key"),
            "{gap}"
        );
        assert_eq!(
            std::fs::read_dir(&run.dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains("a--it-works"))
                .count(),
            0
        );
    }

    #[test]
    fn the_work_folder_is_removed_on_success_and_on_failure() {
        let work_of = |run: &Run| run.dir.with_file_name("evidence-1.work");
        let (shell, spawner) = (FakeShell::new(), FakeSpawner::default());
        let run = run_dir();
        let answers = free_then_up();
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        run_capture(&env, &request(&run, "r"), &docs_plan(&run)).unwrap();
        assert!(!work_of(&run).exists() && run.dir.exists());
        let run = run_dir();
        shell.fail_screenshot.set(true);
        let answers = free_then_up();
        let env = Env {
            shell: &shell,
            spawner: &spawner,
            answers: &answers,
            parent_env: parent(),
            secrets: vec![],
            timing: timing(),
        };
        assert!(run_capture(&env, &request(&run, "r"), &docs_plan(&run)).is_err());
        assert!(!work_of(&run).exists());
    }

    #[test]
    fn the_added_secret_patterns_are_detected_and_clean_text_is_not_flagged() {
        let jwt = format!(
            "{}.{}.{}",
            "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "dBjftJeZ4CVPmB92K27uhbUJU1p1r"
        );
        let positive: Vec<(&str, String)> = vec![
            ("a JSON web token", format!("token {jwt} end")),
            (
                "a payment provider key",
                format!("{}{}", "sk_li", "ve_51Habcdefghij"),
            ),
            (
                "a payment provider key",
                format!("{}{}", "pk_li", "ve_51Habcdefghij"),
            ),
            (
                "a Google API key",
                format!("key={}{}", "AIza", "SyA-1234567890abcdefghijklmnopqrstu"),
            ),
            (
                "an npm token",
                format!(
                    "//registry:_authToken={}{}",
                    "npm_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"
                ),
            ),
            (
                "a password in a URL or form",
                "login?user=a&password=hunter2".into(),
            ),
            ("a password in a URL or form", "PASSWD=hunter2".into()),
            ("a Bearer credential", "send Bearer abcd1234 now".into()),
            ("a Bearer credential", "send Bearer aBcDeFgHiJ now".into()),
            (
                "a Bearer credential",
                "send Bearer eyJhbGciOiJIUzI1NiJ9 now".into(),
            ),
            (
                "an Authorization header",
                "Authorization: Bearer abcdefghijklmnop".into(),
            ),
        ];
        for (want, text) in &positive {
            assert_eq!(scan(text.as_bytes(), &[]), Some(*want), "{text}");
        }
        let clean = "eyJ short.token.x; eyJhbGciOiJIUzI1NiJ9 alone; sk_live_ short; pk_liv; AIza short; npm_install; run npm_config; \
                     password= and passwd=<secret> or password=$PASS or password=&x; Bearer tokens are; bearer abc; \
                     Bearer authentication; Bearer credentials; Bearer tokenization; Bearer Authentication; the Bearer scheme";
        assert_eq!(scan(clean.as_bytes(), &[]), None);
    }
}
