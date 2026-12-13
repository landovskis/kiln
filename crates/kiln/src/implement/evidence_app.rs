//! The code flow's evidence of the running app: the app is built and served in the `app` gate sandbox, which takes the screenshots
//! (English and fr-CA, one page each) and hands them back as data. The host never runs the branch's code or the app: this module
//! holds no shell, no process and no server, only a `AppRunner`, which in the real pass is `gates::sandbox::run_job`.
//!
//! What comes back is what `run_job` lets out of a sandbox (an allow-listed name, a size cap, the picture's magic bytes) and
//! nothing else: a screenshot that was not asked for is ignored, one that was asked for and did not come is a gap. Everything the
//! evidence folder ends up holding is scanned for secrets (`evidence::sweep`), and a secret found deletes the file and makes the
//! whole capture a gap: nothing is published, and the folder is removed. Pages that were planned and gave no screenshot are a gap.
//!
//! The pages shown are the ones of the app the branch changes: a changed `web/<page>.html`, and the page of a changed
//! file below `web/` a page loads (its script or style sheet, an imported script, a picture: read from the pages' own references). A branch that changes no page has nothing a person could see (server,
//! model): its evidence is the red and green gate reports alone, no app job is run, and the PR says so (`factory-evidence` 1.3).
//!
//! The screenshots are the INITIAL loads of the changed pages, not the feature exercised: their captions and the PR say so. A page
//! that needs a project opens as a redirect to `index.html?missing=1` when cold; the capture cannot tell (carried: live, the capture
//! should run the plan's named spec or a seeded project). Limits: a reference is a quoted string (an unquoted `url()` or a template
//! literal is missed); a changed file loaded by more than 6 pages (`app.css`, `boot.js`) is a gap by design.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_core::record::Flow;

use crate::config::GateSandboxConfig;
use crate::gates::cmd::GateCmd;
use crate::gates::sandbox::{GateSandboxJob, JobResult, lease_for, run_job};
use crate::implement::evidence::{
    self, Capture, Facts, Gap, Plan, TextSource, file_name, new_evidence_dir, plain_segment,
    plan_capture, spec, sweep, write_new,
};
use crate::implement::pass::{CaptureError, CaptureReq, Captured, Capturer, Shot};
use crate::sandbox::Sandbox;
use crate::store::{Step as Lease, Store};

/// The trusted capture script, run in place from the read-only main checkout (as `gate.py` is).
pub const APP_SCRIPT: &str = "/opt/kiln/main/.claude/factory/capture-app.sh";
/// The step name of the capture's lease (the host capture's too: one capture at a time per issue).
const CAPTURE_STEP: &str = "capture";
/// The most of the gate reports the PR's code block shows.
const TEXT_SHOWN: usize = 8000;
/// The longest an output name may be (`gates::sandbox`'s rule).
const NAME_MAX: usize = 64;
/// The most pages one capture shows.
const MAX_PAGES: usize = 6;
const MAX_FILES: usize = 200;
const MAX_FILE: usize = 8 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

// -------------------------------------------------------------------------------------------------------- the plan

/// The captures of a code-flow branch: the gate reports, then each changed page in English and in fr-CA. Anything that is not a
/// known shape is a `Capture::Gap`. Called by `plan_capture` for `Flow::Code`.
pub fn plan_code(changed: &[String], port: u16, dir: &Path) -> Plan {
    let caption = "The red gate's report (the new tests failing) and the green gate's report at the head (the same tests passing)".to_string();
    let mut caps = vec![Capture::Text {
        caption,
        file: file_name(1, "gate-report", "txt"),
        source: TextSource::GateReport,
    }];
    let (mut pages, mut gaps): (Vec<&str>, Vec<Capture>) = (Vec::new(), Vec::new());
    for path in changed {
        if web_asset_of(path).is_some() {
            // `AppCapturer` swaps every asset a page loads for its pages: one left is loaded by none.
            gaps.push(Capture::Gap(format!("{path}: no page of the app loads it, so it cannot be shown (a person decides; a file that is not at the top level of web/, such as a font or a glyph file, or any file no page names literally in its text, is a case)")));
            continue;
        }
        let Some(name) = path
            .strip_prefix("web/")
            .and_then(|rest| rest.strip_suffix(".html"))
        else {
            continue;
        };
        if !plain_segment(name) {
            gaps.push(Capture::Gap(format!(
                "{path}: not a plain page name, so it is not served or shown"
            )));
        } else if !pages.contains(&name) {
            pages.push(name);
        }
    }
    if pages.len() > MAX_PAGES {
        gaps.push(Capture::Gap(format!(
            "the branch changes more than {MAX_PAGES} pages of the app ({}): too many to show",
            pages.len()
        )));
        pages.clear();
    }
    for page in pages {
        for (label, lang, tag) in [("English", "en-CA", "en"), ("fr-CA", "fr-CA", "fr-CA")] {
            let url = format!("http://127.0.0.1:{port}/{page}.html");
            let file = file_name(caps.len() + 1, &format!("{page}-{tag}"), "png");
            if file.len() > NAME_MAX {
                gaps.push(Capture::Gap(format!("web/{page}.html: its screenshot's file name is longer than {NAME_MAX} characters")));
                break;
            }
            caps.push(Capture::Screenshot {
                caption: format!("Full-page screenshot of the initial load of the requested URL {url} ({label}) in the running app (the page as first opened, which may be a redirect page; not the feature exercised)"),
                out: dir.join(&file),
                spec: spec("npx", &["playwright", "screenshot", "--full-page", "--lang", lang, &url, &file], "tests/e2e"),
                file,
                url,
            });
        }
    }
    caps.extend(gaps);
    Plan {
        captures: caps,
        skipped: Vec::new(),
    }
}

/// The pages (`web/<page>.html`) and what each page, script and style sheet of the folder names, read from the worktree: a bounded
/// read of a few files as text, never a link followed and nothing run. A page that loads a script, or a script that imports one, names
/// it in a quoted string (`src="boot.js"`, `href="v/{{build}}/app.css"`, `from "./city.js"`), so the strings are the references.
struct Site {
    /// Why the folder cannot be read whole (too many files, too many bytes): nothing is then mapped.
    limit: Option<String>,
    /// The names of the folder's pages (`index.html`).
    pages: Vec<String>,
    /// For each page, script and style sheet of the folder (by its name), the paths its strings name.
    refs: BTreeMap<String, BTreeSet<String>>,
}

/// The longest a quoted string may be to count as a path.
const PATH_MAX: usize = 200;

/// The paths a text names in quotes, relative to the web folder: the build's template prefix, a query, a fragment and `./` are dropped;
/// an address with a scheme or a host and a path that goes above the folder are not paths of it.
fn quoted_paths(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut chars = text.char_indices();
    while let Some((start, quote)) = chars.next() {
        if quote != '"' && quote != '\'' {
            continue;
        }
        let rest = &text[start + 1..];
        let Some(end) = rest.find([quote, '\n']) else {
            break;
        };
        if rest[end..].starts_with(quote) {
            let raw = &rest[..end];
            if raw.len() <= PATH_MAX {
                let path = raw.split(['?', '#']).next().unwrap_or_default();
                let path = path.strip_prefix("v/{{build}}/").unwrap_or(path);
                let path = path.trim_start_matches("./").trim_start_matches('/');
                if !path.is_empty()
                    && !path.contains("://")
                    && !path.starts_with("../")
                    && !path.contains("/../")
                {
                    found.insert(path.to_string());
                }
            }
            // Skip the string, so its closing quote does not open another.
            for _ in 0..rest[..=end].chars().count() {
                chars.next();
            }
        }
    }
    found
}

/// The most the folder's text files may hold in all, and the most names it may list.
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_LISTED: usize = 2000;

/// Reads the folder `web/` of the worktree if it is a plain directory (a link to one is not followed: nothing then maps, which is a
/// gap), within the caps on files and bytes. The strings kept are only those that name a file of the folder, so what a branch writes
/// into a file cannot grow what is held.
fn read_site(root: &Path) -> Site {
    let mut site = Site {
        limit: None,
        pages: Vec::new(),
        refs: BTreeMap::new(),
    };
    let web = root.join("web");
    match std::fs::symlink_metadata(&web) {
        Ok(m) if m.is_dir() => {}
        Ok(m) if m.file_type().is_symlink() => {
            site.limit = Some("web/ is a link, not a folder, so nothing in it is read".into());
            return site;
        }
        // No `web/` at all names no page.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return site,
        _ => {
            site.limit = Some("web/ could not be listed".into());
            return site;
        }
    }
    let Ok(entries) = std::fs::read_dir(&web) else {
        site.limit = Some("web/ could not be listed".into());
        return site;
    };
    let mut all: Vec<String> = Vec::new();
    for (listed, entry) in entries.enumerate() {
        if listed >= MAX_LISTED {
            site.limit = Some(format!(
                "web/ lists more than {MAX_LISTED} entries: too many files to read"
            ));
            return site;
        }
        let Ok(entry) = entry else {
            site.limit = Some("a web entry could not be listed".into());
            return site;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let plain_file = entry.path().symlink_metadata().map(|m| m.is_file());
        if is_code(&name) && !(plain_file.as_ref().is_ok_and(|f| *f) && plain_segment(&name)) {
            // A link, a folder, an odd name or an entry that cannot be examined may be a page or a script that names anything.
            site.limit = Some(format!("web/{name} could not be read as a plain file"));
            return site;
        }
        if plain_file.is_ok_and(|f| f) && plain_segment(&name) {
            all.push(name);
        }
    }
    all.sort();
    let readable: Vec<&String> = all.iter().filter(|n| is_code(n)).collect();
    if readable.len() > MAX_FILES {
        site.limit = Some(format!(
            "web/ holds {} pages, scripts and style sheets, more than {MAX_FILES}: too many files to read",
            readable.len()
        ));
        return site;
    }
    let known: BTreeSet<&String> = all.iter().collect();
    let mut total = 0usize;
    for name in readable {
        // A file that cannot be read as text may name anything: no change can be mapped to pages, so every one is a gap.
        let text = evidence::read_worktree_file(root, &format!("web/{name}"))
            .ok()
            .and_then(|b| {
                total += b.len();
                String::from_utf8(b).ok()
            });
        let Some(text) = text else {
            site.limit = Some(format!("web/{name} could not be read as text"));
            return site;
        };
        if total > MAX_BYTES {
            site.limit = Some(format!(
                "web/'s pages, scripts and style sheets hold more than {MAX_BYTES} bytes: too large to read"
            ));
            return site;
        }
        // A page's links to other pages are not what it loads.
        let refs = quoted_paths(&text)
            .into_iter()
            .filter(|r| !r.ends_with(".html") && known.contains(r))
            .collect();
        if name.to_ascii_lowercase().ends_with(".html") {
            site.pages.push(name.clone());
        }
        site.refs.insert(name.clone(), refs);
    }
    site
}

/// A page, script or style sheet by its name, whatever the case.
fn is_code(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".html", ".js", ".css"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

impl Site {
    /// The pages that load `rel` (a path below `web/`), directly or through the scripts and style sheets they load.
    fn pages_of(&self, rel: &str) -> Vec<String> {
        self.pages
            .iter()
            .filter(|page| {
                let (mut seen, mut queue) = (BTreeSet::new(), vec![page.as_str()]);
                while let Some(file) = queue.pop() {
                    for reference in self.refs.get(file).into_iter().flatten() {
                        if seen.insert(reference.as_str()) {
                            queue.push(reference.as_str());
                        }
                    }
                }
                seen.contains(rel)
            })
            .cloned()
            .collect()
    }
}

/// A file below `web/` that a page may load, as its path below `web/`: not a page, and not what is vendored, built or data.
fn web_asset_of(path: &str) -> Option<&str> {
    let rel = path.strip_prefix("web/")?;
    let outside = ["vendor/", "pkg/", "data/"]
        .iter()
        .any(|dir| rel.starts_with(dir));
    (!rel.ends_with(".html") && !outside).then_some(rel)
}

/// What the script is given for one screenshot.
struct Shown {
    lang: String,
    url: String,
    file: String,
    caption: String,
}

fn shown_of(cap: &Capture, port: u16) -> Result<Option<Shown>, Gap> {
    let Capture::Screenshot {
        caption,
        file,
        url,
        spec,
        ..
    } = cap
    else {
        return Ok(None);
    };
    let lang = spec
        .args
        .iter()
        .position(|a| a == "--lang")
        .and_then(|i| spec.args.get(i + 1))
        .cloned()
        .unwrap_or_default();
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let url_ok = url
        .strip_prefix(&format!("http://127.0.0.1:{port}/"))
        .is_some_and(plain);
    if !(plain(&lang) && plain(file) && file.ends_with(".png") && url_ok) {
        return Err(Gap(format!(
            "the plan for {file} is not one the app sandbox takes"
        )));
    }
    Ok(Some(Shown {
        lang,
        url: url.clone(),
        file: file.clone(),
        caption: caption.clone(),
    }))
}

// ------------------------------------------------------------------------------------------------------- the capture

/// Runs a job in a sandbox and answers what came out. The real one is `SandboxRunner`.
pub trait AppRunner {
    fn run(&self, job: &GateSandboxJob) -> JobResult;
}

/// `gates::sandbox::run_job` with the real (or a fake) sandbox.
pub struct SandboxRunner<'a> {
    pub sandbox: &'a dyn Sandbox,
    pub cfg: &'a GateSandboxConfig,
    pub now: &'a dyn Fn() -> i64,
}

impl AppRunner for SandboxRunner<'_> {
    fn run(&self, job: &GateSandboxJob) -> JobResult {
        run_job(self.sandbox, self.cfg, job, self.now)
    }
}

/// The capture of the code flow: in the `app` gate sandbox, never on the host. A heavy lease is held for it, so the limit on
/// heavy steps counts it.
pub struct AppCapturer<'a> {
    pub gate: &'a GateCmd,
    pub runner: &'a dyn AppRunner,
    pub store: &'a Store,
    pub heavy_limit: u32,
    /// The main checkout (mounted read-only in the sandbox: the trusted script comes from it).
    pub main: PathBuf,
    /// The base the branch is judged against (`origin/main`).
    pub base: String,
    pub restricted_uid: u32,
    pub timeout: Duration,
    /// Token values no capture may hold.
    pub secrets: Vec<String>,
}

fn gap(why: impl Into<String>) -> CaptureError {
    CaptureError::Gap(why.into())
}

/// One line of the sandbox's output, short, with nothing that pings anyone, and withheld when it holds a secret.
fn excerpt(out: &str, secrets: &[String]) -> String {
    let line: String = out
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    match evidence::scan(out.as_bytes(), secrets) {
        Some(what) => format!("(its output is withheld: it holds {what})"),
        None => line.replace('@', "@\u{200b}"),
    }
}

impl Capturer for AppCapturer<'_> {
    fn capture(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        if req.flow != Flow::Code {
            return Err(gap(
                "the app sandbox captures only the code flow's evidence",
            ));
        }
        match self.store.running_heavy(req.now) {
            Ok(running) if running >= self.heavy_limit => return Err(CaptureError::Busy),
            Ok(_) => {}
            Err(e) => return Err(gap(e.to_string())),
        }
        let lease = Lease {
            issue: req.issue.to_string(),
            step: CAPTURE_STEP.to_string(),
            head: req.head.to_string(),
            pid: 0,
            started_at: req.now,
            expires_at: req.now
                + i64::try_from(lease_for(self.timeout).as_secs()).unwrap_or(i64::MAX / 2),
            heavy: true,
            verdict_path: None,
        };
        self.store
            .begin_step(&lease)
            .map_err(|e| gap(e.to_string()))?;
        let result = self.capture_held(req);
        let _ = self.store.finish_step(req.issue, CAPTURE_STEP);
        result
    }
}

impl AppCapturer<'_> {
    fn capture_held(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        let dir = new_evidence_dir(self.gate, req.issue, req.dir).map_err(|g| gap(g.0))?;
        let result = self.in_sandbox(req, &dir);
        if result.is_err() {
            // Nothing of a capture that failed is kept: it may hold what the scan found.
            let _ = std::fs::remove_dir_all(&dir);
        }
        result
    }

    /// The changed paths with each script, style sheet or picture a page loads swapped for the pages that load it (what no page loads
    /// stays, and the plan makes it a gap).
    fn changed_with_pages(&self, req: &CaptureReq) -> Result<Vec<String>, String> {
        let (mut out, mut site) = (Vec::<String>::new(), None);
        let mut add = |path: String| {
            if !out.contains(&path) {
                out.push(path);
            }
        };
        for path in req.changed {
            let Some(rel) = web_asset_of(path) else {
                add(path.clone());
                continue;
            };
            let site = site.get_or_insert_with(|| read_site(req.dir));
            if let Some(limit) = &site.limit {
                return Err(format!("{path} cannot be mapped to a page: {limit}"));
            }
            let pages = site.pages_of(rel);
            if pages.is_empty() {
                add(path.clone());
            }
            pages
                .into_iter()
                .for_each(|page| add(format!("web/{page}")));
        }
        Ok(out)
    }

    fn in_sandbox(&self, req: &CaptureReq, dir: &Path) -> Result<Captured, CaptureError> {
        let plan = plan_capture(
            Flow::Code,
            &self.changed_with_pages(req).map_err(gap)?,
            &Facts::new(),
            &[],
            req.port,
            dir,
        );
        let gaps: Vec<&str> = plan
            .captures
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
            return Err(gap(gaps.join("; ")));
        }
        let mut shots = Vec::new();
        for cap in &plan.captures {
            shots.extend(shown_of(cap, req.port).map_err(|g| gap(g.0))?);
        }
        let caption = plan_caption(&plan);
        let report = report_file(&plan).ok_or_else(|| gap("the plan has no gate report"))?;
        if shots.is_empty() {
            // Nothing a person sees: the gate reports alone, and no app job.
            write_new(&dir.join(&report), req.gate_report.as_bytes()).map_err(|g| gap(g.0))?;
            sweep(dir, &self.secrets).map_err(|g| gap(g.0))?;
            let shot = Shot {
                n: 1,
                caption,
                file: report,
                text: Some(req.gate_report.chars().take(TEXT_SHOWN).collect()),
            };
            return Ok(Captured {
                dir: dir.to_path_buf(),
                shots: vec![shot],
                skipped: plan.skipped,
            });
        }
        let mut command: Vec<String> = ["sh", APP_SCRIPT, &req.port.to_string()]
            .map(String::from)
            .to_vec();
        for shot in &shots {
            command.extend([shot.lang.clone(), shot.url.clone(), shot.file.clone()]);
        }
        let job = GateSandboxJob {
            issue: req.issue.to_string(),
            step: "app".to_string(),
            workspace: req.dir.to_path_buf(),
            main: self.main.clone(),
            head: req.head.to_string(),
            base: self.base.clone(),
            red: None,
            port: req.port,
            faults_file: None,
            proved: None,
            out_dir: dir.to_path_buf(),
            timeout: self.timeout,
            command: Some(command),
            restricted_uid: self.restricted_uid,
            outputs: shots.iter().map(|s| s.file.clone()).collect(),
            report: None,
        };
        let result = self.runner.run(&job);
        if result.exit != 0 {
            return Err(gap(format!(
                "the app could not be captured in its sandbox (exit {}): {}",
                result.exit,
                excerpt(&result.out, &self.secrets)
            )));
        }
        if !result.dropped.is_empty() {
            let named: Vec<String> = result
                .dropped
                .iter()
                .map(|d| excerpt(d, &self.secrets))
                .collect();
            return Err(gap(format!(
                "the app sandbox's outputs were refused: {}",
                named.join("; ")
            )));
        }
        if result.files.is_empty() {
            return Err(gap(
                "the capture has no screenshot of the running app: the sandbox returned none",
            ));
        }
        let mut steps = vec![evidence::Step {
            n: 1,
            caption,
            file: report,
        }];
        write_new(&dir.join(&steps[0].file), req.gate_report.as_bytes()).map_err(|g| gap(g.0))?;
        for shot in &shots {
            let bytes = result
                .files
                .iter()
                .find(|(name, _)| *name == shot.file)
                .map(|(_, bytes)| bytes)
                .ok_or_else(|| {
                    gap(format!(
                        "{}: the app sandbox returned no such screenshot",
                        shot.file
                    ))
                })?;
            if !bytes.starts_with(&PNG_MAGIC) || bytes.len() > MAX_FILE {
                return Err(gap(format!(
                    "{}: not a picture within the size cap",
                    shot.file
                )));
            }
            write_new(&dir.join(&shot.file), bytes).map_err(|g| gap(g.0))?;
            steps.push(evidence::Step {
                n: u32::try_from(steps.len() + 1).unwrap_or(u32::MAX),
                caption: shot.caption.clone(),
                file: shot.file.clone(),
            });
        }
        // The scan covers every file the folder holds: the report as well as the pictures (a text chunk of one included).
        sweep(dir, &self.secrets).map_err(|g| gap(g.0))?;
        let shots = steps
            .iter()
            .map(|s| Shot {
                n: s.n,
                caption: s.caption.clone(),
                file: s.file.clone(),
                text: (s.n == 1).then(|| req.gate_report.chars().take(TEXT_SHOWN).collect()),
            })
            .collect();
        Ok(Captured {
            dir: dir.to_path_buf(),
            shots,
            skipped: plan.skipped,
        })
    }
}

fn report_file(plan: &Plan) -> Option<String> {
    plan.captures.iter().find_map(|c| {
        if let Capture::Text {
            file,
            source: TextSource::GateReport,
            ..
        } = c
        {
            Some(file.clone())
        } else {
            None
        }
    })
}

fn plan_caption(plan: &Plan) -> String {
    plan.captures
        .iter()
        .find_map(|c| {
            if let Capture::Text {
                caption,
                source: TextSource::GateReport,
                ..
            } = c
            {
                Some(caption.clone())
            } else {
                None
            }
        })
        .unwrap_or_default()
}

/// The pass's one `Capturer`: the code flow's evidence is the app sandbox's, every other flow's is the host's.
pub struct RoutedCapturer<'a> {
    pub host: &'a dyn Capturer,
    pub app: &'a dyn Capturer,
}

impl Capturer for RoutedCapturer<'_> {
    fn capture(&self, req: &CaptureReq) -> Result<Captured, CaptureError> {
        if req.flow == Flow::Code {
            self.app.capture(req)
        } else {
            self.host.capture(req)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const HEAD: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    const TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

    fn png(extra: &[u8]) -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(extra);
        bytes
    }

    struct World {
        _tmp: tempfile::TempDir,
        gate: GateCmd,
        wt: PathBuf,
        store: Store,
    }

    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (main, worktrees) = (root.join("main"), root.join("worktrees"));
        let wt = worktrees.join("clm-7");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(wt.join("web")).unwrap();
        let gate = GateCmd {
            main,
            logs_dir: root.join("logs"),
            scratch_dir: root.join("scratch"),
            worktrees,
            docs_timeout: Duration::from_secs(60),
            tests_timeout: Duration::from_secs(60),
            parent_env: Vec::new(),
        };
        let store = Store::open(&root.join("t.db")).unwrap();
        World {
            _tmp: tmp,
            gate,
            wt,
            store,
        }
    }

    /// A runner that records its jobs and answers with `answer`.
    struct Fake<'a> {
        jobs: RefCell<Vec<GateSandboxJob>>,
        answer: Box<dyn Fn(&GateSandboxJob) -> JobResult + 'a>,
    }

    impl AppRunner for Fake<'_> {
        fn run(&self, job: &GateSandboxJob) -> JobResult {
            self.jobs.borrow_mut().push(job.clone());
            (self.answer)(job)
        }
    }

    fn pictures(job: &GateSandboxJob) -> JobResult {
        JobResult {
            exit: 0,
            out: String::new(),
            files: job
                .outputs
                .iter()
                .map(|n| (n.clone(), png(n.as_bytes())))
                .collect(),
            dropped: vec![],
        }
    }

    fn fake<'a>(answer: impl Fn(&GateSandboxJob) -> JobResult + 'a) -> Fake<'a> {
        Fake {
            jobs: RefCell::default(),
            answer: Box::new(answer),
        }
    }

    fn capturer<'a>(
        w: &'a World,
        runner: &'a dyn AppRunner,
        limit: u32,
        secrets: Vec<String>,
    ) -> AppCapturer<'a> {
        AppCapturer {
            gate: &w.gate,
            runner,
            store: &w.store,
            heavy_limit: limit,
            main: w.gate.main.clone(),
            base: "origin/main".into(),
            restricted_uid: 2001,
            timeout: Duration::from_secs(600),
            secrets,
        }
    }

    fn req<'a>(w: &'a World, changed: &'a [String], report: &'a str) -> CaptureReq<'a> {
        CaptureReq {
            issue: "CLM-7",
            dir: &w.wt,
            head: HEAD,
            port: 20007,
            flow: Flow::Code,
            changed,
            gate_report: report,
            database_url: "",
            now: 1_800_000_000,
        }
    }

    /// A small site: pages that load a script and style sheets (some by the build's template path), scripts that import others.
    fn site(w: &World) {
        let web = w.wt.join("web");
        let files = [
            (
                "index.html",
                "<script src=\"v/{{build}}/home.js\"></script><link href=\"v/{{build}}/home.css\" rel=\"stylesheet\">",
            ),
            (
                "street.html",
                "<script src=\"boot.js\"></script><script src=\"v/{{build}}/app.js\"></script><link href=\"v/{{build}}/app.css\"><link href=\"v/{{build}}/editor.css\">",
            ),
            (
                "intersection.html",
                "<a class=\"brand\" href=\"index.html\">x</a><script src=\"boot.js\"></script><script src=\"v/{{build}}/junction.js\"></script><link href=\"v/{{build}}/app.css\">",
            ),
            (
                "map.html",
                "<a href=\"index.html\">x</a><script src='map.js'></script><link href=\"app.css\">",
            ),
            ("app.js", "import { placeParam } from \"./city.js\";\n"),
            ("junction.js", "import { placeParam } from \"./city.js\";\n"),
            (
                "map.js",
                "import { createMapCanvas } from \"./mapcanvas.js\";\n",
            ),
            ("city.js", ""),
            ("home.js", ""),
            ("boot.js", ""),
            ("mapcanvas.js", ""),
            ("app.css", ""),
            ("editor.css", ""),
            ("home.css", ""),
            ("orphan.js", "nothing loads me"),
        ];
        for (name, text) in files {
            std::fs::write(web.join(name), text).unwrap();
        }
    }

    /// The pages the job was given, in order, for one change.
    fn pages_for(changed: &[&str]) -> Result<Vec<String>, String> {
        let w = world();
        site(&w);
        let runner = fake(pictures);
        let changed = paths(changed);
        match capturer(&w, &runner, 5, vec![]).capture(&req(&w, &changed, "r")) {
            Ok(_) => {
                let jobs = runner.jobs.borrow();
                let urls: Vec<String> = jobs
                    .iter()
                    .flat_map(|j| j.command.clone().unwrap())
                    .filter(|a| a.starts_with("http://"))
                    .collect();
                let mut pages: Vec<String> = urls
                    .iter()
                    .map(|u| u.rsplit('/').next().unwrap().to_string())
                    .collect();
                pages.dedup();
                Ok(pages)
            }
            Err(e) => Err(format!("{e:?}")),
        }
    }

    #[test]
    fn a_page_script_or_style_sheet_is_shown_by_the_pages_that_load_it() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            pages_for(&["web/junction.js"]),
            Ok(s(&["intersection.html"]))
        );
        assert_eq!(pages_for(&["web/app.js"]), Ok(s(&["street.html"])));
        assert_eq!(
            pages_for(&["web/home.js", "web/home.css"]),
            Ok(s(&["index.html"]))
        );
        // A style sheet several pages load plans each of them; an imported script is the pages' that load its importers.
        assert_eq!(
            pages_for(&["web/app.css"]),
            Ok(s(&["intersection.html", "map.html", "street.html"]))
        );
        assert_eq!(
            pages_for(&["web/city.js"]),
            Ok(s(&["intersection.html", "street.html"]))
        );
        assert_eq!(pages_for(&["web/mapcanvas.js"]), Ok(s(&["map.html"])));
        assert_eq!(
            pages_for(&["web/boot.js", "web/street.html"]),
            Ok(s(&["intersection.html", "street.html"]))
        );
    }

    #[test]
    fn a_link_to_another_page_does_not_hand_it_the_pages_scripts() {
        // Every fixture page links to index.html, which loads home.js: home.js is still the home page's alone.
        assert_eq!(
            pages_for(&["web/home.js"]),
            Ok(vec!["index.html".to_string()])
        );
        assert_eq!(
            pages_for(&["web/home.css"]),
            Ok(vec!["index.html".to_string()])
        );
    }

    #[test]
    fn the_real_web_folder_maps_each_script_to_its_pages() {
        let Some(root) = crate::shared::testutil::cityloom_root() else {
            return;
        };
        let site = read_site(&root);
        assert!(site.limit.is_none(), "{:?}", site.limit);
        let pages = |rel: &str| site.pages_of(rel);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(pages("junction.js"), s(&["intersection.html"]));
        assert_eq!(pages("app.js"), s(&["street.html"]));
        assert_eq!(pages("home.js"), s(&["index.html"]));
        assert_eq!(pages("home.css"), s(&["about.html", "index.html"]));
        for map in ["map.js", "mapcanvas.js", "report.js"] {
            assert_eq!(pages(map), s(&["map.html"]), "{map}");
        }
        assert_eq!(
            pages("city.js"),
            s(&["intersection.html", "map.html", "street.html"])
        );
        assert_eq!(
            pages("editor.css"),
            s(&["compare.html", "intersection.html", "street.html"])
        );
        assert_eq!(pages("tray.css"), s(&["intersection.html", "street.html"]));
    }

    #[test]
    fn a_web_folder_over_the_file_or_byte_cap_is_a_gap() {
        let many = world();
        site(&many);
        for n in 0..=MAX_FILES {
            std::fs::write(many.wt.join(format!("web/f{n}.js")), "").unwrap();
        }
        let runner = fake(pictures);
        let why = gap_of(capturer(&many, &runner, 5, vec![]).capture(&req(
            &many,
            &paths(&["web/junction.js"]),
            "r",
        )));
        assert!(why.contains("too many files"), "{why}");
        let big = world();
        site(&big);
        for n in 0..9 {
            std::fs::write(big.wt.join(format!("web/big{n}.js")), vec![b'a'; 1_000_000]).unwrap();
        }
        let why = gap_of(capturer(&big, &runner, 5, vec![]).capture(&req(
            &big,
            &paths(&["web/junction.js"]),
            "r",
        )));
        assert!(why.contains("too large"), "{why}");
        assert!(runner.jobs.borrow().is_empty());
        // A branch that changes no web file is not held up by the folder's size.
        assert!(
            capturer(&big, &runner, 5, vec![])
                .capture(&req(&big, &paths(&["crates/x/a.rs"]), "r"))
                .is_ok()
        );
    }

    #[test]
    fn a_linked_web_folder_makes_every_asset_a_gap() {
        let w = world();
        site(&w);
        let elsewhere = w.wt.join("elsewhere");
        std::fs::rename(w.wt.join("web"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, w.wt.join("web")).unwrap();
        let runner = fake(pictures);
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/junction.js"]),
            "r",
        )));
        assert!(why.contains("is a link"), "{why}");
        assert!(runner.jobs.borrow().is_empty());
    }

    #[test]
    fn a_web_entry_that_is_not_a_plain_file_makes_every_changed_web_file_a_gap() {
        // (what replaces the entry, the entry, the changed file, the part of the gap naming it)
        let cases = [
            (
                "a linked script",
                "junction.js",
                "web/city.js",
                "web/junction.js",
            ),
            (
                "a linked page",
                "intersection.html",
                "web/city.js",
                "web/intersection.html",
            ),
            (
                "a folder named like a script",
                "boot.js",
                "web/app.css",
                "web/boot.js",
            ),
            (
                "a name that is not plain",
                "cafe\u{301}.js",
                "web/city.js",
                "cafe",
            ),
        ];
        for (what, entry, changed, named) in cases {
            let w = world();
            site(&w);
            let path = w.wt.join("web").join(entry);
            let _ = std::fs::remove_file(&path);
            match what {
                "a linked script" | "a linked page" => {
                    std::fs::write(w.wt.join("elsewhere"), "x").unwrap();
                    std::os::unix::fs::symlink(w.wt.join("elsewhere"), &path).unwrap();
                }
                "a folder named like a script" => std::fs::create_dir(&path).unwrap(),
                _ => std::fs::write(&path, "x").unwrap(),
            }
            let runner = fake(pictures);
            let why =
                gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(&w, &paths(&[changed]), "r")));
            assert!(
                why.contains(named) && why.contains("could not be read as a plain file"),
                "{what}: {why}"
            );
            assert!(runner.jobs.borrow().is_empty(), "{what}");
        }
    }

    #[test]
    fn a_web_that_is_a_file_cannot_be_listed() {
        let w = world();
        site(&w);
        std::fs::remove_dir_all(w.wt.join("web")).unwrap();
        std::fs::write(w.wt.join("web"), "x").unwrap();
        let runner = fake(pictures);
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/junction.js"]),
            "r",
        )));
        assert!(why.contains("web/ could not be listed"), "{why}");
        assert!(runner.jobs.borrow().is_empty());
    }

    #[test]
    fn a_page_that_cannot_be_read_as_text_makes_every_changed_web_file_a_gap() {
        let cases: [(&str, Vec<u8>); 2] = [
            ("too large", vec![b'a'; 1_100_000]),
            ("not text", vec![0xff, 0xfe, 0x00, 0xc3, 0x28]),
        ];
        for (name, bytes) in cases {
            let w = world();
            site(&w);
            // intersection.html loads city.js through junction.js, as street.html does through app.js: the readable page alone would
            // be the only page of the change.
            std::fs::write(w.wt.join("web/intersection.html"), bytes).unwrap();
            let runner = fake(pictures);
            let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
                &w,
                &paths(&["web/city.js"]),
                "r",
            )));
            assert!(
                why.contains("web/intersection.html could not be read as text"),
                "{name}: {why}"
            );
            assert!(runner.jobs.borrow().is_empty(), "{name}");
        }
        // The same for a script or a style sheet.
        let w = world();
        site(&w);
        std::fs::write(w.wt.join("web/junction.js"), [0xffu8, 0xfe]).unwrap();
        let runner = fake(pictures);
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/app.css"]),
            "r",
        )));
        assert!(
            why.contains("web/junction.js could not be read as text"),
            "{why}"
        );
    }

    #[test]
    fn a_web_folder_listing_more_than_the_name_cap_is_a_gap() {
        let w = world();
        site(&w);
        for n in 0..=MAX_LISTED {
            std::fs::write(w.wt.join(format!("web/n{n}.txt")), "").unwrap();
        }
        let runner = fake(pictures);
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/junction.js"]),
            "r",
        )));
        assert!(why.contains("lists more than 2000 entries"), "{why}");
    }

    #[test]
    fn a_web_file_no_page_loads_is_a_gap_never_a_skip() {
        for changed in [
            &["web/orphan.js"][..],
            &["web/icon-192.png"],
            &["web/fonts/x.woff2"],
            &["crates/x/a.rs", "web/nothing.css"],
        ] {
            let why = pages_for(changed).unwrap_err();
            assert!(
                why.contains("no page of the app loads it"),
                "{changed:?}: {why}"
            );
        }
        // Vendored code, the built module and the data are not the branch's pages.
        for changed in [
            &["web/vendor/maplibre.js"][..],
            &["web/pkg/x.js"],
            &["web/data/metro/a.json"],
        ] {
            assert_eq!(pages_for(changed), Ok(vec![]), "{changed:?}");
        }
    }

    #[test]
    fn more_than_six_pages_is_a_gap() {
        let plan = plan_code(
            &paths(&[
                "web/a.html",
                "web/b.html",
                "web/c.html",
                "web/d.html",
                "web/e.html",
                "web/f.html",
                "web/g.html",
            ]),
            20007,
            Path::new("/e"),
        );
        assert!(
            plan.captures
                .iter()
                .any(|c| matches!(c, Capture::Gap(why) if why.contains("more than 6")))
        );
        assert!(
            !plan
                .captures
                .iter()
                .any(|c| matches!(c, Capture::Screenshot { .. }))
        );
        let six = plan_code(
            &paths(&[
                "web/a.html",
                "web/b.html",
                "web/c.html",
                "web/d.html",
                "web/e.html",
                "web/f.html",
            ]),
            20007,
            Path::new("/e"),
        );
        assert!(!six.captures.iter().any(|c| matches!(c, Capture::Gap(_))));
    }

    #[test]
    fn every_script_and_style_sheet_of_the_real_web_folder_has_a_page() {
        // The mapping is read from the pages' own references, so it cannot rot; this fails when a file of web/ is loaded by nothing.
        let Some(root) = crate::shared::testutil::cityloom_root() else {
            return;
        };
        let web = root.join("web");
        let mut loose = Vec::new();
        for entry in std::fs::read_dir(&web).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_file()
                && (name.ends_with(".js") || name.ends_with(".css"))
                && read_site(&root).pages_of(&name).is_empty()
            {
                loose.push(name);
            }
        }
        assert!(loose.is_empty(), "files of web/ no page loads: {loose:?}");
    }

    fn paths(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    fn gap_of(r: Result<Captured, CaptureError>) -> String {
        match r {
            Err(CaptureError::Gap(why)) => why,
            other => panic!("not a gap: {other:?}"),
        }
    }

    #[test]
    fn the_plan_has_the_reports_then_both_languages_per_page_and_gaps_for_the_rest() {
        let plan = plan_code(
            &paths(&["crates/x/src/a.rs", "web/map.html", "web/about.html"]),
            20007,
            Path::new("/e"),
        );
        let files: Vec<&str> = plan
            .captures
            .iter()
            .map(|c| match c {
                Capture::Text { file, .. } | Capture::Screenshot { file, .. } => file.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            files,
            [
                "01-gate-report.txt",
                "02-map-en.png",
                "03-map-fr-CA.png",
                "04-about-en.png",
                "05-about-fr-CA.png"
            ]
        );
        let Capture::Screenshot { url, spec, .. } = &plan.captures[2] else {
            panic!()
        };
        assert_eq!(url, "http://127.0.0.1:20007/map.html");
        assert!(
            spec.args.windows(2).any(|w| w == ["--lang", "fr-CA"]),
            "{spec:?}"
        );
        // A branch with no page of the app has the gate reports alone: nothing to show is no gap.
        for none in [
            paths(&["crates/x/src/a.rs"]),
            paths(&["web/vendor/m.js", "web/pkg/a.wasm"]),
            paths(&[]),
        ] {
            let plan = plan_code(&none, 20007, Path::new("/e"));
            assert!(
                matches!(plan.captures.as_slice(), [Capture::Text { .. }]),
                "{none:?}: {plan:?}"
            );
        }
        // The pictures say what they are: the first load of the page, not the feature exercised.
        let Capture::Screenshot { caption, .. } = &plan.captures[1] else {
            panic!()
        };
        assert!(
            caption.contains("initial load")
                && caption.contains("requested URL")
                && caption.contains("not the feature exercised"),
            "{caption}"
        );
        let hostile = plan_code(
            &paths(&["web/a b.html", "web/../x.html"]),
            20007,
            Path::new("/e"),
        );
        assert_eq!(
            hostile
                .captures
                .iter()
                .filter(|c| matches!(c, Capture::Gap(_)))
                .count(),
            2
        );
        assert!(
            !hostile
                .captures
                .iter()
                .any(|c| matches!(c, Capture::Screenshot { .. }))
        );
    }

    #[test]
    fn plan_capture_plans_the_code_flow_with_this_plan() {
        let changed = paths(&["web/map.html"]);
        let plan = plan_capture(
            Flow::Code,
            &changed,
            &Facts::new(),
            &[],
            20007,
            Path::new("/e"),
        );
        assert_eq!(plan, plan_code(&changed, 20007, Path::new("/e")));
    }

    #[test]
    fn the_code_flow_captures_in_the_app_sandbox_never_on_the_host() {
        let w = world();
        site(&w);
        let during = RefCell::new(None);
        let runner = fake(|job| {
            *during.borrow_mut() = Some(w.store.running_heavy(1_800_000_000).unwrap());
            pictures(job)
        });
        let changed = paths(&["crates/x/src/a.rs", "web/map.js"]);
        let captured = capturer(&w, &runner, 5, vec![])
            .capture(&req(&w, &changed, "red\n\ngreen"))
            .unwrap();
        // One job, the app step, the trusted script from the read-only main mount, over a copy of the issue's workspace.
        let jobs = runner.jobs.borrow();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(
            (
                job.step.as_str(),
                job.workspace.as_path(),
                job.head.as_str(),
                job.port
            ),
            ("app", w.wt.as_path(), HEAD, 20007)
        );
        let command = job.command.clone().unwrap();
        assert_eq!(command[..3], ["sh", APP_SCRIPT, "20007"]);
        assert_eq!(
            command[3..],
            [
                "en-CA",
                "http://127.0.0.1:20007/map.html",
                "02-map-en.png",
                "fr-CA",
                "http://127.0.0.1:20007/map.html",
                "03-map-fr-CA.png"
            ]
        );
        assert_eq!(job.outputs, ["02-map-en.png", "03-map-fr-CA.png"]);
        assert!(job.red.is_none() && job.faults_file.is_none() && job.report.is_none());
        crate::gates::sandbox::valid_job(job).unwrap();
        // The capture held a heavy lease while it ran, and let it go.
        assert_eq!(
            (
                *during.borrow(),
                w.store.running_heavy(1_800_000_000).unwrap()
            ),
            (Some(1), 0)
        );
        // What came back is in the evidence folder, outside the worktree, with the report first.
        assert!(!captured.dir.starts_with(&w.wt));
        let names: Vec<&str> = captured.shots.iter().map(|s| s.file.as_str()).collect();
        assert_eq!(
            names,
            ["01-gate-report.txt", "02-map-en.png", "03-map-fr-CA.png"]
        );
        assert_eq!(captured.shots[0].text.as_deref(), Some("red\n\ngreen"));
        assert_eq!(
            std::fs::read_to_string(captured.dir.join("01-gate-report.txt")).unwrap(),
            "red\n\ngreen"
        );
        assert!(
            std::fs::read(captured.dir.join("02-map-en.png"))
                .unwrap()
                .starts_with(&PNG_MAGIC)
        );
        assert_eq!(
            captured.shots.iter().map(|s| s.n).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn the_heavy_limit_is_kept_and_other_flows_are_not_captured_here() {
        let w = world();
        let runner = fake(pictures);
        let changed = paths(&["web/map.html"]);
        let busy = capturer(&w, &runner, 1, vec![]);
        w.store
            .begin_step(&Lease {
                issue: "CLM-9".into(),
                step: "red".into(),
                head: HEAD.into(),
                pid: 0,
                started_at: 1_800_000_000,
                expires_at: 1_800_009_999,
                heavy: true,
                verdict_path: None,
            })
            .unwrap();
        assert_eq!(
            busy.capture(&req(&w, &changed, "r")),
            Err(CaptureError::Busy)
        );
        assert!(runner.jobs.borrow().is_empty());
        let mut docs = req(&w, &changed, "r");
        docs.flow = Flow::Docs;
        assert!(matches!(
            capturer(&w, &runner, 5, vec![]).capture(&docs),
            Err(CaptureError::Gap(_))
        ));
        assert!(runner.jobs.borrow().is_empty());
    }

    #[test]
    fn a_secret_in_a_capture_fails_closed() {
        let changed = paths(&["web/map.html"]);
        type Answer = Box<dyn Fn(&GateSandboxJob) -> JobResult>;
        let cases: Vec<(&str, Answer, &str)> = vec![
            (
                "a token in a picture's text chunk",
                Box::new(|job| {
                    let mut r = pictures(job);
                    r.files[0].1 = png(format!("tEXt Comment\0{TOKEN}").as_bytes());
                    r
                }),
                "gate report",
            ),
            ("a token in the gate report", Box::new(pictures), TOKEN),
            (
                "a token value Kiln holds",
                Box::new(|job| {
                    let mut r = pictures(job);
                    r.files[1].1 = png(b"tEXt the-exact-secret-value");
                    r
                }),
                "gate report",
            ),
        ];
        for (name, answer, report) in cases {
            let w = world();
            let runner = fake(answer);
            let report = if report == "gate report" {
                "clean report".to_string()
            } else {
                format!("report with {report}")
            };
            let result = capturer(&w, &runner, 5, vec!["the-exact-secret-value".into()])
                .capture(&req(&w, &changed, &report));
            let why = gap_of(result);
            assert!(
                !why.contains(TOKEN) && !why.contains("the-exact-secret-value"),
                "{name}: {why}"
            );
            assert!(why.contains("not published"), "{name}: {why}");
            // Nothing is left of the capture: no folder holds the token.
            let folder = w.gate.scratch_dir.join("clm-7/evidence-1");
            assert!(!folder.exists(), "{name}: {folder:?}");
            assert_eq!(w.store.running_heavy(1_800_000_000).unwrap(), 0, "{name}");
        }
    }

    #[test]
    fn a_secret_in_the_sandbox_output_is_not_repeated_in_the_gap() {
        let w = world();
        let runner = fake(|_| JobResult {
            exit: 1,
            out: format!("boom {TOKEN}\n"),
            files: vec![],
            dropped: vec![],
        });
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/map.html"]),
            "r",
        )));
        assert!(
            why.contains("exit 1") && why.contains("withheld") && !why.contains(TOKEN),
            "{why}"
        );
        let runner = fake(|_| JobResult {
            exit: 1,
            out: "failed @everyone\n".into(),
            files: vec![],
            dropped: vec![],
        });
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/map.html"]),
            "r",
        )));
        assert!(
            !why.contains("@everyone") && why.contains("failed"),
            "{why}"
        );
    }

    #[test]
    fn a_capture_with_no_screenshots_is_a_gap() {
        let changed = paths(&["web/map.html"]);
        let w = world();
        // The sandbox ran and returned nothing.
        let none = fake(|_| JobResult {
            exit: 0,
            out: String::new(),
            files: vec![],
            dropped: vec![],
        });
        assert!(
            gap_of(capturer(&w, &none, 5, vec![]).capture(&req(&w, &changed, "r")))
                .contains("no screenshot")
        );
        // One of two came back; one was dropped by the runner; a wrong picture; a failing run.
        let half = fake(|job| JobResult {
            files: pictures(job).files.into_iter().take(1).collect(),
            ..pictures(job)
        });
        assert!(
            gap_of(capturer(&w, &half, 5, vec![]).capture(&req(&w, &changed, "r")))
                .contains("03-map-fr-CA.png")
        );
        let dropped = fake(|job| JobResult {
            dropped: vec!["02-map-en.png: too large".into()],
            ..pictures(job)
        });
        assert!(
            gap_of(capturer(&w, &dropped, 5, vec![]).capture(&req(&w, &changed, "r")))
                .contains("too large")
        );
        let wrong = fake(|job| JobResult {
            files: job
                .outputs
                .iter()
                .map(|n| (n.clone(), b"not a picture".to_vec()))
                .collect(),
            ..pictures(job)
        });
        assert!(
            gap_of(capturer(&w, &wrong, 5, vec![]).capture(&req(&w, &changed, "r")))
                .contains("picture")
        );
        let failing = fake(|job| JobResult {
            exit: 2,
            out: "REFUSED gate sandbox: x\n".into(),
            ..pictures(job)
        });
        assert!(
            gap_of(capturer(&w, &failing, 5, vec![]).capture(&req(&w, &changed, "r")))
                .contains("exit 2")
        );
        // No gap leaves a folder or a lease behind.
        assert_eq!(w.store.running_heavy(1_800_000_000).unwrap(), 0);
        assert!(
            std::fs::read_dir(w.gate.scratch_dir.join("clm-7"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_planned_page_with_no_screenshot_is_a_gap() {
        let w = world();
        let none = fake(|_| JobResult {
            exit: 0,
            out: String::new(),
            files: vec![],
            dropped: vec![],
        });
        let why = gap_of(capturer(&w, &none, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/map.html"]),
            "r",
        )));
        assert!(why.contains("no screenshot"), "{why}");
        assert_eq!(none.jobs.borrow().len(), 1);
    }

    #[test]
    fn a_branch_with_no_page_is_evidenced_by_the_gate_reports_alone() {
        let w = world();
        let runner = fake(pictures);
        let backend = paths(&["crates/cityloom_server/src/a.rs", "Cargo.lock"]);
        let captured = capturer(&w, &runner, 5, vec![])
            .capture(&req(&w, &backend, "red\n\ngreen"))
            .unwrap();
        assert!(runner.jobs.borrow().is_empty(), "no app job is started");
        assert_eq!(captured.shots.len(), 1);
        assert_eq!(
            (
                captured.shots[0].file.as_str(),
                captured.shots[0].text.as_deref()
            ),
            ("01-gate-report.txt", Some("red\n\ngreen"))
        );
        assert_eq!(
            std::fs::read_to_string(captured.dir.join("01-gate-report.txt")).unwrap(),
            "red\n\ngreen"
        );
        assert_eq!(w.store.running_heavy(1_800_000_000).unwrap(), 0);
        // The report is still scanned.
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(&w, &backend, TOKEN)));
        assert!(
            why.contains("not published") && !why.contains(TOKEN),
            "{why}"
        );
    }

    #[test]
    fn what_the_runner_dropped_is_scanned_before_it_is_shown() {
        let w = world();
        let runner = fake(|job| JobResult {
            dropped: vec![format!("02-map-en.png: {TOKEN} @all")],
            ..pictures(job)
        });
        let why = gap_of(capturer(&w, &runner, 5, vec![]).capture(&req(
            &w,
            &paths(&["web/map.html"]),
            "r",
        )));
        assert!(
            !why.contains(TOKEN) && !why.contains("@all") && why.contains("withheld"),
            "{why}"
        );
    }

    #[test]
    fn a_picture_that_was_not_asked_for_is_ignored() {
        let w = world();
        let runner = fake(|job| {
            let mut r = pictures(job);
            r.files.push(("extra.png".into(), png(b"x")));
            r
        });
        let captured = capturer(&w, &runner, 5, vec![])
            .capture(&req(&w, &paths(&["web/map.html"]), "r"))
            .unwrap();
        assert!(!captured.dir.join("extra.png").exists());
        assert_eq!(captured.shots.len(), 3);
    }

    #[test]
    fn the_routed_capturer_sends_the_code_flow_to_the_app_sandbox_and_the_rest_to_the_host() {
        struct Named(&'static str, RefCell<Vec<&'static str>>);
        impl Capturer for Named {
            fn capture(&self, _: &CaptureReq) -> Result<Captured, CaptureError> {
                self.1.borrow_mut().push(self.0);
                Err(CaptureError::Busy)
            }
        }
        let (host, app) = (
            Named("host", RefCell::default()),
            Named("app", RefCell::default()),
        );
        let w = world();
        let changed = paths(&[]);
        let routed = RoutedCapturer {
            host: &host,
            app: &app,
        };
        for flow in [Flow::Docs, Flow::Tests, Flow::Code] {
            let mut r = req(&w, &changed, "r");
            r.flow = flow;
            let _ = routed.capture(&r);
        }
        assert_eq!(
            (host.1.borrow().len(), app.1.borrow().clone()),
            (2, vec!["app"])
        );
    }
}
