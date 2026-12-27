//! Importing the commits a writing station made: the bundle is hostile input. It is parsed, verified, fetched into a
//! private ref, judged by the flow-aware path and mode checks of `crate::implement::import_check`, and only then is the
//! issue's worktree fast-forwarded. Any refusal leaves the worktree, its index and every ref but the private one as
//! they were, and the private ref and the scratch file are removed on every path (a drop guard covers a panic). A refused change's
//! bundle is then kept for a person (`keep_refused`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::implement::import_check::{ImportLimits, Mode, RawEntry, check_import, parse_raw_diff};
use crate::implement::import_rules::{check_green_extras, check_red_commits, is_red_change};

use crate::git::host::GitHost;
use crate::implement::import_modes::{dependencies_section, is_manifest_or_lock, read_change, version_line_changed};

/// The ref the runner's `git bundle create <base>..HEAD` produces, and the only one an import accepts.
const BUNDLE_REF: &str = "HEAD";
/// The header of a bundle (prerequisites and refs) is a few lines; a larger one is not a bundle.
const MAX_HEADER: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 64;
/// The folder under `scratch` that holds the bundles of refused changes, and how many of them it holds.
const REFUSED_DIR: &str = "refused";
const REFUSED_KEPT: usize = 20;

/// What an import is told besides the bundle: the plan (its `## Dependencies` section names the manifests the green
/// commits may touch) and the issue key the red commit's `Factory-Red:` line must carry. Both default to nothing, which
/// refuses: no plan allows no manifest change, no key refuses a red import.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportCtx<'a> {
    pub plan: &'a str,
    pub red_key: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// The worktree's head after the import (`expect_head` when nothing changed).
    pub head: String,
    /// The commits the import added, oldest first (empty for a no-op).
    pub commits: Vec<String>,
}

/// Why nothing was imported: every reason, in words for the hand-back. A failure of git or of the disk is a refusal
/// too (it starts "import failed"), since in both the answer is the same: nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRefusal(pub Vec<String>);

fn refuse<T>(why: impl Into<String>) -> Result<T, ImportRefusal> {
    Err(ImportRefusal(vec![why.into()]))
}

fn failed<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> ImportRefusal {
    let what = what.to_string();
    move |e| ImportRefusal(vec![format!("import failed: {what}: {e}")])
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

struct Header {
    prerequisites: Vec<String>,
    refs: Vec<(String, String)>,
}

/// Reads the text header of a git bundle (`# v2|v3 git bundle`, `-<sha> comment` prerequisites, `<sha> <ref>` refs, a
/// blank line) by hand: it is the bundle's own claim about what it needs and holds, read before git is involved.
fn parse_header(bytes: &[u8]) -> Result<Header, String> {
    let window = &bytes[..bytes.len().min(MAX_HEADER)];
    let end = window.windows(2).position(|w| w == b"\n\n").ok_or("the bytes are not a git bundle (no header)")?;
    let text = std::str::from_utf8(&window[..end]).map_err(|_| "the bytes are not a git bundle (the header is not UTF-8)")?;
    let mut lines = text.lines();
    let version = match lines.next() {
        Some("# v2 git bundle") => 2,
        Some("# v3 git bundle") => 3,
        _ => return Err("the bytes are not a git bundle (no signature)".into()),
    };
    let mut header = Header { prerequisites: Vec::new(), refs: Vec::new() };
    for (count, line) in lines.enumerate() {
        if count >= MAX_HEADER_LINES {
            return Err("the bundle header is too long".into());
        }
        if let Some(capability) = line.strip_prefix('@') {
            if version != 3 || capability != "object-format=sha1" {
                return Err(format!("the bundle asks for a capability that is not accepted: @{capability}"));
            }
        } else if let Some(rest) = line.strip_prefix('-') {
            let sha = rest.split(' ').next().unwrap_or("");
            if !is_full_sha(sha) {
                return Err(format!("a bundle prerequisite is not a full sha: {line:?}"));
            }
            header.prerequisites.push(sha.to_string());
        } else if let Some((sha, name)) = line.split_once(' ') {
            if !is_full_sha(sha) || name.is_empty() {
                return Err(format!("a bundle ref line is malformed: {line:?}"));
            }
            header.refs.push((sha.to_string(), name.to_string()));
        } else {
            return Err(format!("a bundle header line is malformed: {line:?}"));
        }
    }
    Ok(header)
}

/// Removes the private ref on every way out of the import, a panic included. A ref that was never made is not an error.
struct RefGuard<'g, 'a> {
    git: &'g GitHost<'a>,
    name: String,
}

impl Drop for RefGuard<'_, '_> {
    fn drop(&mut self) {
        let _ = self.git.delete_ref(&self.name);
    }
}

/// Paths of the base and of the change that a case-insensitive worktree would put on top of each other: a new path
/// (or one of its directories) that equals a tracked or another new one when lowercased but is not byte-equal.
/// Only ASCII paths reach here from a bundle (the checks refuse the rest), so no Unicode normalisation is needed;
/// the tracked side is compared with full Unicode lowercasing and never panics on any text.
fn case_collisions(tracked: &[String], entries: &[RawEntry]) -> Vec<String> {
    fn prefixes(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/').map(move |(at, _)| &path[..at]).chain(std::iter::once(path))
    }
    let mut seen: HashMap<String, String> = HashMap::new();
    for path in tracked {
        for part in prefixes(path) {
            seen.entry(part.to_lowercase()).or_insert_with(|| part.to_string());
        }
    }
    let mut faults = Vec::new();
    for entry in entries {
        for part in prefixes(&entry.path) {
            match seen.get(&part.to_lowercase()) {
                Some(known) if known != part => faults.push(format!("{}: {part} collides, differing only in case, with {known}", entry.path)),
                Some(_) => {}
                None => {
                    seen.insert(part.to_lowercase(), part.to_string());
                }
            }
        }
    }
    faults
}

/// Keeps the bundle of a refused change in `scratch`'s `refused` folder, owner-only, so that a person can read what was
/// refused; only the newest `REFUSED_KEPT` stay. It is never fetched or run from there. The file is named for the issue
/// when its key is known.
fn keep_refused(scratch: &Path, key: Option<&str>, nonce: &str, bundle: &[u8]) -> std::io::Result<PathBuf> {
    let folder = scratch.join(REFUSED_DIR);
    std::fs::create_dir_all(&folder)?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    let key = key.filter(|k| k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).unwrap_or("import");
    let path = folder.join(format!("{key}-{nonce}.bundle"));
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(bundle)?;
    // The bundle is kept by now: a failure to clear old ones is said, and does not hide where this one is.
    if let Err(e) = drop_old_bundles(&folder) {
        eprintln!("kiln: old refused commits could not be removed from {}: {e}", folder.display());
    }
    Ok(path)
}

/// Removes the oldest bundles of `folder` beyond `REFUSED_KEPT`. Anything else a person put there is left alone.
fn drop_old_bundles(folder: &Path) -> std::io::Result<()> {
    let mut held = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() && entry.path().extension().is_some_and(|e| e == "bundle") {
            held.push((meta.modified()?, entry.path()));
        }
    }
    held.sort();
    for (_, old) in held.iter().take(held.len().saturating_sub(REFUSED_KEPT)) {
        std::fs::remove_file(old)?;
    }
    Ok(())
}

/// Takes the commits of a station's `bundle` into the issue's worktree (`git.repo`) when, and only when, they pass the
/// checks of `mode`. `expect_head` is the commit the station worked from and the worktree must still be at: the
/// bundle's one prerequisite must be exactly it. `scratch` is an absolute directory for the private bundle file.
pub fn import_bundle(
    git: &GitHost,
    mode: Mode,
    bundle: &[u8],
    expect_head: &str,
    limits: &ImportLimits,
    scratch: &Path,
    ctx: &ImportCtx,
) -> Result<Imported, ImportRefusal> {
    let tip = checked_tip(git, mode, bundle, expect_head, limits, scratch, ctx, &|tip| git.ff_only(tip).map_err(failed("fast-forwarding the worktree")))?;
    let head = git.rev_parse("HEAD").map_err(failed("reading the new head"))?;
    let commits = if tip.is_some() { git.rev_list(&format!("{expect_head}..{head}")).map_err(failed("listing the imported commits"))? } else { Vec::new() };
    Ok(Imported { head, commits })
}

/// Keeps the commits of an implementer's `bundle` at the ref `name`, for a person, after the same checks as a green import. The
/// branch, the worktree and its index stay as they are. The kept commits, oldest first; none when the bundle changes nothing.
pub fn keep_bundle(
    git: &GitHost,
    bundle: &[u8],
    expect_head: &str,
    limits: &ImportLimits,
    scratch: &Path,
    ctx: &ImportCtx,
    name: &str,
) -> Result<Vec<String>, ImportRefusal> {
    let keep = |tip: &str| git.keep_disputed(name, tip).map_err(failed("keeping the commits"));
    match checked_tip(git, Mode::Green, bundle, expect_head, limits, scratch, ctx, &keep)? {
        Some(tip) => git.rev_list(&format!("{expect_head}..{tip}")).map_err(failed("listing the kept commits")),
        None => Ok(Vec::new()),
    }
}

/// Fetches the bundle into a private ref, runs the checks of `mode` on its commits and hands the tip to `land` while that ref still
/// holds it. `None`, and `land` not called, when the bundle changes nothing.
#[allow(clippy::too_many_arguments)]
fn checked_tip(
    git: &GitHost,
    mode: Mode,
    bundle: &[u8],
    expect_head: &str,
    limits: &ImportLimits,
    scratch: &Path,
    ctx: &ImportCtx,
    land: &dyn Fn(&str) -> Result<(), ImportRefusal>,
) -> Result<Option<String>, ImportRefusal> {
    if !is_full_sha(expect_head) {
        return refuse("import failed: the expected head is not a full lowercase sha");
    }
    if !scratch.is_absolute() {
        return refuse("import failed: the scratch directory is not an absolute path");
    }
    // Read the bundle's own header first: what it claims decides, before any git command touches the repository.
    let header = parse_header(bundle).map_err(|why| ImportRefusal(vec![why]))?;
    let [(claimed_tip, ref_name)] = header.refs.as_slice() else {
        return refuse(format!("the bundle holds {} refs; exactly one ({BUNDLE_REF}) is accepted", header.refs.len()));
    };
    if ref_name != BUNDLE_REF {
        return refuse(format!("the bundle's ref is {ref_name:?}, not {BUNDLE_REF}"));
    }
    // The size of the incoming bundle is the size the limit speaks of; the commits must start at the worktree's head.
    let bytes = bundle.len() as u64;
    let parent_ok = header.prerequisites.as_slice() == [expect_head.to_string()];
    check_import(mode, &[], bytes, parent_ok, limits, &|_| false).map_err(ImportRefusal)?;

    std::fs::create_dir_all(scratch).map_err(failed("scratch directory"))?;
    let dir = tempfile::Builder::new().prefix("import-").rand_bytes(16).tempdir_in(scratch).map_err(failed("scratch directory"))?;
    // Owner-only before anything is written into it (the umask may have made it wider).
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).map_err(failed("scratch directory"))?;
    let nonce = dir.path().file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("import-")).unwrap_or("x").to_string();
    let file = dir.path().join("station.bundle");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)
        .and_then(|mut f| f.write_all(bundle).and_then(|()| f.sync_all()))
        .map_err(failed("scratch file"))?;

    let import_ref = format!("refs/kiln/import/{nonce}");
    let _guard = RefGuard { git, name: import_ref.clone() };
    git.bundle_verify(&file).map_err(|e| ImportRefusal(vec![format!("the bundle does not verify: {e}")]))?;
    git.fetch_bundle(&file, &format!("{BUNDLE_REF}:{import_ref}")).map_err(failed("fetching the bundle"))?;
    let tip = git.rev_parse(&import_ref).map_err(failed("reading the fetched tip"))?;
    if tip != *claimed_tip {
        return refuse("the fetched commit is not the one the bundle header names");
    }

    let head = git.rev_parse("HEAD").map_err(failed("reading the worktree head"))?;
    // Already in the worktree (a second import of the same bundle): nothing to do, and nothing was changed.
    if git.merge_base(&tip, &head).is_ok_and(|base| base == tip) {
        return Ok(None);
    }
    if head != expect_head {
        return refuse("the worktree head moved since the station started");
    }
    if !git.merge_base(expect_head, &tip).is_ok_and(|base| base == expect_head) {
        return refuse("the bundle's commits do not descend from the worktree's head, so cannot be fast-forwarded");
    }

    let raw = git.diff_raw(expect_head, &import_ref).map_err(failed("diffing the bundle"))?;
    let entries = parse_raw_diff(&raw).map_err(|why| ImportRefusal(vec![format!("the change cannot be read: {why}")]))?;
    let tracked = git.ls_tree(expect_head).map_err(failed("listing the tracked paths"))?;
    let mut faults = case_collisions(&tracked, &entries);
    // The red commit may change source only by stubs: the host reads the file before (at the worktree's head, empty for a
    // new file) and after (the imported tip) from its own repository, as text, and `is_red_change` judges the two. Nothing
    // of the clone is run. A file that cannot be read is no proof, and says why.
    let unread = RefCell::new(Vec::new());
    let stub_only = |path: &str| -> bool {
        if mode != Mode::Red {
            return false;
        }
        match read_change(git, &entries, expect_head, &import_ref, path) {
            Ok((old, new)) => is_red_change(path, &old, &new),
            Err(why) => {
                unread.borrow_mut().push(format!("{path}: cannot be judged as a stub change: {why}"));
                false
            }
        }
    };
    if let Err(more) = check_import(mode, &entries, bytes, parent_ok, limits, &stub_only) {
        faults.extend(more);
    }
    faults.extend(unread.into_inner());
    match mode {
        Mode::Red => {
            // The commits are on the accepted path: they start at the head the checks above pinned (`parent_ok`, the
            // fast-forward test). The first one carries the issue's `Factory-Red:` line.
            match git.commit_messages(&format!("{expect_head}..{import_ref}")) {
                Ok(commits) => {
                    if let Err(more) = check_red_commits(&commits, ctx.red_key.unwrap_or(""), true) {
                        faults.extend(more);
                    }
                }
                Err(e) => faults.push(format!("import failed: reading the commit messages: {e}")),
            }
        }
        Mode::Green => {
            // The red point of the green gate is the last commit with the trailer: the implementer may not make one.
            match git.commit_messages(&format!("{expect_head}..{import_ref}")) {
                Ok(commits) => {
                    for commit in commits.iter().filter(|c| c.message.lines().any(|l| l.trim_start().starts_with("Factory-Red:"))) {
                        faults.push(format!("{}: a green commit carries a `Factory-Red:` line, which only the test-writer's red commit may", commit.sha));
                    }
                }
                Err(e) => faults.push(format!("import failed: reading the commit messages: {e}")),
            }
            let changed: Vec<String> = entries.iter().filter(|e| is_manifest_or_lock(&e.path)).map(|e| e.path.clone()).collect();
            let version = version_line_changed(git, &entries, expect_head, &import_ref).unwrap_or_else(|why| {
                faults.push(why);
                false
            });
            if let Err(more) = check_green_extras(&changed, &dependencies_section(ctx.plan), version) {
                faults.extend(more);
            }
        }
        Mode::Docs | Mode::Tests => {}
    }
    if !faults.is_empty() {
        // The refusal stands whether or not its commits can be kept.
        match keep_refused(scratch, ctx.red_key, &nonce, bundle) {
            Ok(path) => eprintln!("kiln: the refused commits are kept in {}", path.display()),
            Err(e) => eprintln!("kiln: the refused commits could not be kept: {e}"),
        }
        return Err(ImportRefusal(faults));
    }
    if entries.is_empty() {
        return Ok(None);
    }
    land(&tip)?;
    Ok(Some(tip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implement::import_check::ImportLimits;
    use crate::shared::shell::{Cmd, CmdOut, RealShell, Shell};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn identify(dir: &Path) {
        git(dir, &["config", "user.name", "T"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn commit_file(dir: &Path, file: &str, content: &str, message: &str) -> String {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// Stages `path` with exactly this mode and content, bypassing the working tree (how a hostile station would).
    fn commit_plumbing(dir: &Path, mode: &str, path: &str, content: &str, message: &str) -> String {
        let mut child =
            Command::new("git").current_dir(dir).args(["hash-object", "-w", "--stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(content.as_bytes()).unwrap();
        let blob = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
        git(dir, &["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    struct World {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        repo: PathBuf,
        station: PathBuf,
        scratch: PathBuf,
        base: String,
    }

    impl World {
        /// The issue's worktree (`repo`) at `base`, and the station's clone of it.
        fn new() -> World {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let repo = root.join("repo");
            std::fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            identify(&repo);
            commit_file(&repo, "README.md", "readme\n", "readme");
            commit_file(&repo, "docs/guide.md", "guide\n", "guide");
            commit_file(&repo, "src/lib.rs", "pub fn f() {}\n", "lib");
            let base = commit_file(&repo, "tests/e2e/tests/a.spec.ts", "test\n", "spec");
            let station = root.join("station");
            git(&root, &["clone", "-q", repo.to_str().unwrap(), station.to_str().unwrap()]);
            identify(&station);
            World { _tmp: tmp, scratch: root.join("scratch"), root, repo, station, base }
        }

        /// The bundle of the station's commits after `from`, as the runner makes it (`git bundle create <from>..HEAD`).
        fn bundle_from(&self, from: &str) -> Vec<u8> {
            let file = self.root.join(format!("out-{}.bundle", from.len()));
            git(&self.station, &["bundle", "create", file.to_str().unwrap(), &format!("{from}..HEAD")]);
            std::fs::read(file).unwrap()
        }

        fn bundle(&self) -> Vec<u8> {
            self.bundle_from(&self.base)
        }

        fn host<'a>(&self, shell: &'a dyn Shell) -> GitHost<'a> {
            GitHost { shell, repo: self.repo.clone() }
        }

        fn snapshot(&self) -> Vec<String> {
            ["rev-parse", "HEAD", "for-each-ref", "ls-files", "status"]
                .iter()
                .map(|verb| match *verb {
                    "rev-parse" => git(&self.repo, &["rev-parse", "HEAD"]),
                    "HEAD" => git(&self.repo, &["symbolic-ref", "-q", "HEAD"]),
                    "for-each-ref" => git(&self.repo, &["for-each-ref"]),
                    "ls-files" => git(&self.repo, &["ls-files", "-s"]),
                    _ => git(&self.repo, &["status", "--porcelain", "--ignored", "-uall"]),
                })
                .collect()
        }

        fn import(&self, mode: Mode, bundle: &[u8], expect: &str) -> Result<Imported, ImportRefusal> {
            self.import_with(mode, bundle, expect, &ImportCtx::default())
        }

        fn import_with(&self, mode: Mode, bundle: &[u8], expect: &str, ctx: &ImportCtx) -> Result<Imported, ImportRefusal> {
            let shell = RealShell { interrupted: || false };
            import_bundle(&self.host(&shell), mode, bundle, expect, &limits(), &self.scratch, ctx)
        }

        /// A new file in the issue's worktree that the station's clone then has too: the new base.
        fn rebase_on(&mut self, file: &str, content: &str) {
            self.base = commit_file(&self.repo, file, content, "base file");
            git(&self.station, &["pull", "-q", "origin", "main"]);
        }

        /// Runs the import and, for a refusal, checks nothing of the issue's worktree changed and nothing is left behind.
        fn refused(&self, mode: Mode, bundle: &[u8], expect: &str) -> Vec<String> {
            self.refused_with(mode, bundle, expect, &ImportCtx::default())
        }

        fn refused_with(&self, mode: Mode, bundle: &[u8], expect: &str, ctx: &ImportCtx) -> Vec<String> {
            let before = self.snapshot();
            let refusal = self.import_with(mode, bundle, expect, ctx).expect_err("the import should be refused");
            assert_eq!(self.snapshot(), before, "a refused import changed the worktree or its refs");
            assert_eq!(git(&self.repo, &["for-each-ref", "refs/kiln"]), "", "a private ref was left");
            self.assert_scratch_empty();
            assert!(!refusal.0.is_empty());
            refusal.0
        }

        fn assert_scratch_empty(&self) {
            if self.scratch.exists() {
                let left = std::fs::read_dir(&self.scratch).unwrap().filter(|e| e.as_ref().unwrap().file_name() != REFUSED_DIR).count();
                assert_eq!(left, 0, "scratch files were left");
            }
        }
    }

    fn limits() -> ImportLimits {
        ImportLimits { max_bytes: 5 * 1024 * 1024, max_files: 500 }
    }

    fn mentions(faults: &[String], text: &str) -> bool {
        faults.iter().any(|f| f.contains(text))
    }

    fn kept(w: &World) -> Vec<PathBuf> {
        let mut files: Vec<_> = std::fs::read_dir(w.scratch.join(REFUSED_DIR)).map(|d| d.map(|e| e.unwrap().path()).collect()).unwrap_or_default();
        files.sort();
        files
    }

    #[test]
    fn refused_commits_are_kept_for_a_person() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { g() }\n", "not docs");
        let bundle = w.bundle();
        w.refused_with(Mode::Docs, &bundle, &w.base, &ImportCtx { plan: "", red_key: Some("CLM-7") });
        let files = kept(&w);
        assert_eq!(files.len(), 1);
        assert!(files[0].file_name().unwrap().to_str().unwrap().starts_with("CLM-7-"), "{files:?}");
        assert_eq!(std::fs::read(&files[0]).unwrap(), bundle);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&files[0]), 0o600);
        assert_eq!(mode(&w.scratch.join(REFUSED_DIR)), 0o700);
    }

    #[test]
    fn only_the_newest_refused_commits_stay_and_an_accepted_import_keeps_none() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        w.import(Mode::Docs, &w.bundle(), &w.base).unwrap();
        assert_eq!(kept(&w), Vec::<PathBuf>::new());

        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { g() }\n", "not docs");
        let folder = w.scratch.join(REFUSED_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        for i in 0..REFUSED_KEPT {
            let old = std::fs::File::create(folder.join(format!("old-{i:02}.bundle"))).unwrap();
            old.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64 + 1)).unwrap();
        }
        w.refused(Mode::Docs, &w.bundle(), &w.base);
        let files = kept(&w);
        assert_eq!(files.len(), REFUSED_KEPT);
        assert!(!folder.join("old-00.bundle").exists(), "the oldest goes first");
        assert!(folder.join("old-01.bundle").exists());
    }

    #[test]
    fn what_a_person_puts_beside_the_kept_commits_is_left_alone() {
        let w = World::new();
        let folder = w.scratch.join(REFUSED_DIR);
        std::fs::create_dir_all(folder.join("unpacked")).unwrap();
        let old = |name: &str, secs: u64| {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
        };
        old("notes.txt", 1);
        for i in 0..REFUSED_KEPT {
            old(&format!("old-{i:02}.bundle"), i as u64 + 2);
        }
        std::fs::File::open(folder.join("unpacked")).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { g() }\n", "not docs");
        w.refused(Mode::Docs, &w.bundle(), &w.base);
        assert!(folder.join("notes.txt").exists() && folder.join("unpacked").exists());
        assert!(!folder.join("old-00.bundle").exists() && folder.join("old-01.bundle").exists());
    }

    #[test]
    fn a_refusal_stands_when_the_commits_cannot_be_kept() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { g() }\n", "not docs");
        std::fs::create_dir_all(&w.scratch).unwrap();
        std::fs::write(w.scratch.join(REFUSED_DIR), "in the way").unwrap();
        let faults = w.refused(Mode::Docs, &w.bundle(), &w.base);
        assert!(mentions(&faults, "src/lib.rs"), "{faults:?}");
    }

    #[test]
    fn a_docs_only_bundle_fast_forwards_the_worktree() {
        let w = World::new();
        let first = commit_file(&w.station, "docs/new.md", "new\n", "doc one");
        let tip = commit_file(&w.station, "docs/more.md", "more\n", "doc two");
        let imported = w.import(Mode::Docs, &w.bundle(), &w.base).unwrap();
        assert_eq!(imported, Imported { head: tip.clone(), commits: vec![first, tip.clone()] });
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), tip);
        assert_eq!(std::fs::read_to_string(w.repo.join("docs/more.md")).unwrap(), "more\n");
        assert_eq!(git(&w.repo, &["status", "--porcelain"]), "");
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
        w.assert_scratch_empty();
    }

    #[test]
    fn a_disputed_bundle_is_checked_and_kept_off_the_branch() {
        const KEPT: &str = "refs/kiln/disputed/clm-7";
        let w = World::new();
        let shell = RealShell { interrupted: || false };
        let keep = |bundle: &[u8]| keep_bundle(&w.host(&shell), bundle, &w.base, &limits(), &w.scratch, &ImportCtx::default(), KEPT);
        // The checks of a green import hold: a commit that says it is the red one is refused, and nothing is kept.
        commit_file(&w.station, "src/lib.rs", "pub fn f() { todo!() }\n", "stub\n\nFactory-Red: CLM-7");
        assert!(mentions(&keep(&w.bundle()).unwrap_err().0, "Factory-Red"));
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
        git(&w.station, &["reset", "-q", "--hard", &w.base]);
        for content in ["pub fn f() { g() }\n", "pub fn f() { h() }\n"] {
            // The second dispute replaces what the first one kept.
            git(&w.station, &["reset", "-q", "--hard", &w.base]);
            let tip = commit_file(&w.station, "src/lib.rs", content, "code");
            assert_eq!(keep(&w.bundle()).unwrap(), std::slice::from_ref(&tip));
            assert_eq!(git(&w.repo, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/kiln"]), format!("{KEPT} {tip}"));
            assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), w.base, "the branch stays");
            assert_eq!(git(&w.repo, &["status", "--porcelain"]), "");
        }
        w.assert_scratch_empty();
        // What the hand-back tells a person to run brings the code back.
        git(&w.repo, &["cherry-pick", &format!("{}..{KEPT}", &w.base[..12])]);
        assert_eq!(std::fs::read_to_string(w.repo.join("src/lib.rs")).unwrap(), "pub fn f() { h() }\n");
    }

    const HIDING_PATHS: [&str; 5] = ["x", "docs/x", "scripts/evil", ".github/x", "tests/e2e/tests/x"];

    /// The worktree's base tracks a `.gitmodules` that says `ignore = all` for the paths (git reads that file from the
    /// worktree, so a plain `git diff` would not list a gitlink added there); the station adds only a gitlink.
    fn world_that_hides_gitlinks() -> World {
        let mut w = World::new();
        let config: String =
            HIDING_PATHS.iter().map(|p| format!("[submodule \"{p}\"]\n\tpath = {p}\n\turl = https://example.invalid/x.git\n\tignore = all\n")).collect();
        w.base = commit_file(&w.repo, ".gitmodules", &config, "gitmodules");
        git(&w.station, &["pull", "-q", "origin", "main"]);
        w
    }

    #[test]
    fn a_gitlink_hidden_by_ignore_all_is_refused_as_a_submodule() {
        for mode in [Mode::Docs, Mode::Tests] {
            for path in HIDING_PATHS {
                let w = world_that_hides_gitlinks();
                git(&w.station, &["update-index", "--add", "--cacheinfo", &format!("160000,{},{path}", w.base)]);
                git(&w.station, &["commit", "-q", "-m", "hidden gitlink"]);
                let faults = w.refused(mode, &w.bundle(), &w.base);
                assert!(mentions(&faults, "submodule"), "{mode:?} {path}: {faults:?}");
            }
        }
    }

    #[test]
    fn a_gitlink_with_a_gitmodules_added_by_the_bundle_itself_is_refused() {
        for mode in [Mode::Docs, Mode::Tests] {
            for path in HIDING_PATHS {
                let w = World::new();
                let config = format!("[submodule \"x\"]\n\tpath = {path}\n\turl = https://example.invalid/x.git\n\tignore = all\n");
                commit_plumbing(&w.station, "100644", ".gitmodules", &config, "gitmodules");
                git(&w.station, &["update-index", "--add", "--cacheinfo", &format!("160000,{},{path}", w.base)]);
                git(&w.station, &["commit", "-q", "-m", "gitlink"]);
                let faults = w.refused(mode, &w.bundle(), &w.base);
                assert!(mentions(&faults, "submodule"), "{mode:?} {path}: {faults:?}");
            }
        }
    }

    #[test]
    fn the_merge_target_is_the_checked_sha_not_the_ref() {
        let w = World::new();
        let tip = commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let spy = Spy { real: RealShell { interrupted: || false }, seen: Default::default(), merges: Default::default() };
        import_bundle(&w.host(&spy), Mode::Docs, &w.bundle(), &w.base, &limits(), &w.scratch, &ImportCtx::default()).unwrap();
        assert_eq!(*spy.merges.borrow(), vec![tip]);
    }

    #[test]
    fn a_symlink_is_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "120000", "docs/link.md", "/etc/passwd", "link");
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "symbolic link"));
    }

    #[test]
    fn a_submodule_is_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "100644", "docs/ok.md", "ok\n", "ok");
        git(&w.station, &["update-index", "--add", "--cacheinfo", &format!("160000,{},docs/sub", w.base)]);
        git(&w.station, &["commit", "-q", "-m", "submodule"]);
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "submodule"));
    }

    #[test]
    fn a_new_executable_file_is_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "100755", "docs/run.md", "x\n", "exec");
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "100755"));
    }

    #[test]
    fn an_exec_bit_flip_on_an_existing_file_is_refused() {
        let w = World::new();
        git(&w.station, &["update-index", "--chmod=+x", "docs/guide.md"]);
        git(&w.station, &["commit", "-q", "-m", "chmod"]);
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "mode changes"));
    }

    #[test]
    fn a_guarded_path_is_refused_whatever_the_flow() {
        for mode in [Mode::Docs, Mode::Tests, Mode::Green] {
            let w = World::new();
            commit_file(&w.station, ".github/workflows/x.yml", "on: push\n", "workflow");
            assert!(mentions(&w.refused(mode, &w.bundle(), &w.base), ".github/workflows/x.yml"), "{mode:?}");
        }
    }

    #[test]
    fn a_path_that_differs_only_in_case_from_an_existing_one_is_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "100644", "Readme.md", "x\n", "case");
        let faults = w.refused(Mode::Docs, &w.bundle(), &w.base);
        assert!(mentions(&faults, "Readme.md") && mentions(&faults, "README.md"), "{faults:?}");
    }

    #[test]
    fn a_directory_that_differs_only_in_case_from_an_existing_one_is_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "100644", "Docs/new.md", "x\n", "case");
        let faults = w.refused(Mode::Docs, &w.bundle(), &w.base);
        assert!(mentions(&faults, "Docs") && mentions(&faults, "docs"), "{faults:?}");
    }

    #[test]
    fn a_case_variant_of_an_existing_test_file_is_refused_in_the_tests_flow() {
        let w = World::new();
        commit_plumbing(&w.station, "100644", "tests/e2e/tests/A.spec.ts", "x\n", "case");
        assert!(mentions(&w.refused(Mode::Tests, &w.bundle(), &w.base), "A.spec.ts"));
    }

    #[test]
    fn two_new_paths_that_differ_only_in_case_are_refused() {
        let w = World::new();
        commit_plumbing(&w.station, "100644", "docs/x/a.md", "1\n", "one");
        commit_plumbing(&w.station, "100644", "docs/X/b.md", "2\n", "two");
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "docs/X"));
    }

    #[test]
    fn a_non_ascii_existing_path_neither_panics_nor_blocks_an_ordinary_import() {
        let w = World::new();
        commit_plumbing(&w.repo, "100644", "docs/caf\u{e9}.md", "x\n", "accent");
        git(&w.repo, &["reset", "-q", "--hard"]);
        let base = git(&w.repo, &["rev-parse", "HEAD"]);
        git(&w.station, &["pull", "-q", "origin", "main"]);
        let tip = commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let imported = w.import(Mode::Docs, &w.bundle_from(&base), &base).unwrap();
        assert_eq!(imported.head, tip);
    }

    #[test]
    fn an_oversize_bundle_is_refused_before_anything_is_fetched() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let bundle = w.bundle();
        let before = w.snapshot();
        let shell = RealShell { interrupted: || false };
        let small = ImportLimits { max_bytes: bundle.len() as u64 - 1, max_files: 500 };
        let refusal = import_bundle(&w.host(&shell), Mode::Docs, &bundle, &w.base, &small, &w.scratch, &ImportCtx::default()).unwrap_err();
        assert!(mentions(&refusal.0, "over the limit"), "{refusal:?}");
        assert_eq!(w.snapshot(), before);
        w.assert_scratch_empty();
        // exactly at the limit is fine
        let exact = ImportLimits { max_bytes: bundle.len() as u64, max_files: 500 };
        import_bundle(&w.host(&shell), Mode::Docs, &bundle, &w.base, &exact, &w.scratch, &ImportCtx::default()).unwrap();
    }

    #[test]
    fn too_many_files_are_refused() {
        let w = World::new();
        commit_file(&w.station, "docs/a.md", "a\n", "a");
        commit_file(&w.station, "docs/b.md", "b\n", "b");
        let before = w.snapshot();
        let shell = RealShell { interrupted: || false };
        let few = ImportLimits { max_bytes: 5 << 20, max_files: 1 };
        let refusal = import_bundle(&w.host(&shell), Mode::Docs, &w.bundle(), &w.base, &few, &w.scratch, &ImportCtx::default()).unwrap_err();
        assert!(mentions(&refusal.0, "files changed"), "{refusal:?}");
        assert_eq!(w.snapshot(), before);
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
    }

    #[test]
    fn a_bundle_that_starts_elsewhere_than_the_worktree_head_is_refused() {
        let w = World::new();
        let older = git(&w.repo, &["rev-parse", "HEAD~1"]);
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        // the station's commits are bundled after an older commit than the worktree head
        let faults = w.refused(Mode::Docs, &w.bundle_from(&older), &w.base);
        assert!(mentions(&faults, "start at the worktree's head"), "{faults:?}");
    }

    #[test]
    fn bytes_that_are_not_a_bundle_are_refused() {
        let w = World::new();
        for bytes in [b"".to_vec(), b"not a bundle".to_vec(), b"# v2 git bundle\n".to_vec(), vec![0xff; 64], b"# v9 git bundle\n\n".to_vec()] {
            w.refused(Mode::Docs, &bytes, &w.base);
        }
    }

    #[test]
    fn a_bundle_cut_short_is_refused_and_leaves_nothing() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let bundle = w.bundle();
        w.refused(Mode::Docs, &bundle[..bundle.len() - 20], &w.base);
    }

    #[test]
    fn a_bundle_with_a_ref_other_than_head_is_refused() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        git(&w.station, &["branch", "extra"]);
        let file = w.root.join("two.bundle");
        git(&w.station, &["bundle", "create", file.to_str().unwrap(), &format!("{}..HEAD", w.base), "extra", "--not", &w.base]);
        let faults = w.refused(Mode::Docs, &std::fs::read(&file).unwrap(), &w.base);
        assert!(mentions(&faults, "ref"), "{faults:?}");
        // a named branch instead of HEAD is not the expected ref either
        let named = w.root.join("named.bundle");
        git(&w.station, &["bundle", "create", named.to_str().unwrap(), &format!("{}..extra", w.base)]);
        w.refused(Mode::Docs, &std::fs::read(&named).unwrap(), &w.base);
    }

    #[test]
    fn a_header_that_lies_about_its_parent_is_refused_as_not_a_descendant() {
        let w = World::new();
        // the station's tip hangs off an older commit, but the header claims the worktree head as its prerequisite
        let older = git(&w.repo, &["rev-parse", "HEAD~1"]);
        git(&w.station, &["checkout", "-q", "--detach", &older]);
        commit_file(&w.station, "docs/side.md", "side\n", "side");
        let mut bundle = w.bundle_from(&older);
        let honest = format!("-{older}");
        let lie = format!("-{}", w.base);
        let at = bundle.windows(honest.len()).position(|win| win == honest.as_bytes()).unwrap();
        bundle[at..at + lie.len()].copy_from_slice(lie.as_bytes());
        let faults = w.refused(Mode::Docs, &bundle, &w.base);
        assert!(mentions(&faults, "descend"), "{faults:?}");
    }

    #[test]
    fn a_worktree_that_moved_since_the_station_started_is_refused() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        commit_file(&w.repo, "docs/other.md", "other\n", "moved");
        let faults = w.refused(Mode::Docs, &w.bundle(), &w.base);
        assert!(mentions(&faults, "moved"), "{faults:?}");
    }

    #[test]
    fn an_untracked_file_in_the_way_makes_the_fast_forward_fail_and_changes_nothing() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "station\n", "doc");
        std::fs::write(w.repo.join("docs/new.md"), "mine\n").unwrap();
        let before = w.snapshot();
        assert!(w.import(Mode::Docs, &w.bundle(), &w.base).is_err());
        assert_eq!(w.snapshot(), before);
        assert_eq!(std::fs::read_to_string(w.repo.join("docs/new.md")).unwrap(), "mine\n");
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
        w.assert_scratch_empty();
    }

    #[test]
    fn a_second_import_of_the_same_bundle_is_a_noop() {
        let w = World::new();
        let tip = commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let bundle = w.bundle();
        w.import(Mode::Docs, &bundle, &w.base).unwrap();
        let before = w.snapshot();
        let again = w.import(Mode::Docs, &bundle, &w.base).unwrap();
        assert_eq!(again, Imported { head: tip, commits: vec![] });
        assert_eq!(w.snapshot(), before);
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
    }

    #[test]
    fn commits_that_change_nothing_are_a_noop_success() {
        let w = World::new();
        commit_file(&w.station, "docs/tmp.md", "x\n", "add");
        git(&w.station, &["rm", "-q", "docs/tmp.md"]);
        git(&w.station, &["commit", "-q", "-m", "remove"]);
        let before = w.snapshot();
        let imported = w.import(Mode::Docs, &w.bundle(), &w.base).unwrap();
        assert_eq!(imported, Imported { head: w.base.clone(), commits: vec![] });
        assert_eq!(w.snapshot(), before);
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
    }

    #[test]
    fn the_tests_flow_takes_tests_and_ordinary_files_and_refuses_the_rest() {
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "t\n", "test");
        commit_file(&w.station, "src/lib.rs", "pub fn f() {}\n#[cfg(test)]\nmod t {}\n", "inline tests");
        let tip = git(&w.station, &["rev-parse", "HEAD"]);
        assert_eq!(w.import(Mode::Tests, &w.bundle(), &w.base).unwrap().head, tip);

        let w = World::new();
        git(&w.station, &["rm", "-q", "tests/e2e/tests/a.spec.ts"]);
        git(&w.station, &["commit", "-q", "-m", "delete a test"]);
        assert!(mentions(&w.refused(Mode::Tests, &w.bundle(), &w.base), "may add to but not delete"));

        let w = World::new();
        commit_file(&w.station, "docs/new.md", "n\n", "docs");
        assert!(mentions(&w.refused(Mode::Tests, &w.bundle(), &w.base), "documentation"));
    }

    #[test]
    fn the_docs_flow_refuses_a_code_file() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn g() {}\n", "code");
        assert!(mentions(&w.refused(Mode::Docs, &w.bundle(), &w.base), "not documentation"));
    }

    #[test]
    fn a_relative_scratch_directory_or_a_short_head_is_refused() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let shell = RealShell { interrupted: || false };
        let bundle = w.bundle();
        assert!(import_bundle(&w.host(&shell), Mode::Docs, &bundle, &w.base, &limits(), Path::new("scratch"), &ImportCtx::default()).is_err());
        assert!(import_bundle(&w.host(&shell), Mode::Docs, &bundle, &w.base[..10], &limits(), &w.scratch, &ImportCtx::default()).is_err());
        assert!(import_bundle(&w.host(&shell), Mode::Docs, &bundle, "HEAD", &limits(), &w.scratch, &ImportCtx::default()).is_err());
    }

    /// Runs real git and records the scratch file's and directory's modes while git reads the bundle.
    struct Spy {
        real: RealShell,
        seen: std::cell::RefCell<Vec<(u32, u32, PathBuf)>>,
        merges: std::cell::RefCell<Vec<String>>,
    }

    impl Shell for Spy {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            if cmd.args.iter().any(|a| a == "verify") {
                let file = PathBuf::from(cmd.args.last().unwrap());
                let dir = file.parent().unwrap().to_path_buf();
                let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                self.seen.borrow_mut().push((mode(&dir), mode(&file), file));
            }
            if cmd.args.iter().any(|a| a == "--ff-only") {
                self.merges.borrow_mut().push(cmd.args.last().unwrap().clone());
            }
            self.real.run(cmd)
        }
    }

    #[test]
    fn the_scratch_file_is_private_and_removed() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let spy = Spy { real: RealShell { interrupted: || false }, seen: Default::default(), merges: Default::default() };
        import_bundle(&w.host(&spy), Mode::Docs, &w.bundle(), &w.base, &limits(), &w.scratch, &ImportCtx::default()).unwrap();
        let seen = spy.seen.borrow();
        assert_eq!(seen.len(), 1);
        let (dir_mode, file_mode, file) = &seen[0];
        assert_eq!((*dir_mode, *file_mode), (0o700, 0o600));
        assert!(file.is_absolute() && file.starts_with(&w.scratch));
        assert!(!file.exists() && !file.parent().unwrap().exists());
        w.assert_scratch_empty();
    }

    #[test]
    fn two_imports_use_different_unpredictable_names() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let spy = Spy { real: RealShell { interrupted: || false }, seen: Default::default(), merges: Default::default() };
        let bundle = w.bundle();
        import_bundle(&w.host(&spy), Mode::Docs, &bundle, &w.base, &limits(), &w.scratch, &ImportCtx::default()).unwrap();
        import_bundle(&w.host(&spy), Mode::Docs, &bundle, &w.base, &limits(), &w.scratch, &ImportCtx::default()).unwrap();
        let seen = spy.seen.borrow();
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0].2, seen[1].2);
    }

    /// Panics when git is asked to diff: the scratch directory and the private ref must still go.
    struct Panicky(RealShell);

    impl Shell for Panicky {
        fn run(&self, cmd: &Cmd) -> CmdOut {
            if cmd.args.iter().any(|a| a == "diff") {
                panic!("boom");
            }
            self.0.run(cmd)
        }
    }

    #[test]
    fn a_panic_mid_import_still_removes_the_file_and_the_private_ref() {
        let w = World::new();
        commit_file(&w.station, "docs/new.md", "new\n", "doc");
        let before = w.snapshot();
        let bundle = w.bundle();
        let panicky = Panicky(RealShell { interrupted: || false });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            import_bundle(&w.host(&panicky), Mode::Docs, &bundle, &w.base, &limits(), &w.scratch, &ImportCtx::default())
        }));
        assert!(result.is_err());
        assert_eq!(w.snapshot(), before);
        assert_eq!(git(&w.repo, &["for-each-ref", "refs/kiln"]), "");
        w.assert_scratch_empty();
    }

    // ---- the red and green modes (Kiln 2f)
    const RED: &str = "red tests\n\nFactory-Red: CLM-12";

    fn red(key: &str) -> ImportCtx<'_> {
        ImportCtx { plan: "", red_key: Some(key) }
    }

    fn green(plan: &str) -> ImportCtx<'_> {
        ImportCtx { plan, red_key: None }
    }

    #[test]
    fn a_red_bundle_with_the_trailer_on_its_first_commit_imports() {
        let w = World::new();
        let first = commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "more\n", RED);
        let tip = commit_file(&w.station, "tests/e2e/tests/c.spec.ts", "more\n", "a second commit needs no trailer");
        let imported = w.import_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")).unwrap();
        assert_eq!(imported, Imported { head: tip.clone(), commits: vec![first, tip.clone()] });
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), tip);
    }

    #[test]
    fn a_red_bundle_without_the_trailer_is_refused() {
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "more\n", "red tests");
        let faults = w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12"));
        assert!(mentions(&faults, "Factory-Red: CLM-12"), "{faults:?}");
        // The trailer on a later commit is not enough: the first one carries it.
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "more\n", "red tests");
        commit_file(&w.station, "tests/e2e/tests/c.spec.ts", "more\n", RED);
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "first new commit"));
        // Another issue's trailer does not count.
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "more\n", "red\n\nFactory-Red: CLM-13");
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "Factory-Red: CLM-12"));
    }

    #[test]
    fn a_red_import_without_an_issue_key_is_refused() {
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/b.spec.ts", "more\n", RED);
        assert!(mentions(&w.refused(Mode::Red, &w.bundle(), &w.base), "issue key"));
    }

    #[test]
    fn a_red_bundle_that_edits_non_stub_source_is_refused() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { std::process::exit(1) }\n", RED);
        let faults = w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12"));
        assert!(mentions(&faults, "src/lib.rs") && mentions(&faults, "beyond stubs"), "{faults:?}");
    }

    #[test]
    fn a_red_bundle_with_tests_inside_a_source_file_imports() {
        let tests = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn g_is_two() {\n        let got = super::g();\n        assert_eq!(got, 2);\n    }\n}\n";
        let w = World::new();
        let tip =
            commit_file(&w.station, "src/lib.rs", &format!("pub fn f() {{}}\npub const MAX: u8 = 2;\npub fn g() -> u8 {{\n    todo!()\n}}\n\n{tests}"), RED);
        w.import_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")).unwrap();
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), tip);
        // The same tests beside the code that makes them pass.
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", &format!("pub fn f() {{}}\npub fn g() -> u8 {{\n    2\n}}\n\n{tests}"), RED);
        let faults = w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12"));
        assert!(mentions(&faults, "src/lib.rs") && mentions(&faults, "beyond stubs"), "{faults:?}");
    }

    #[test]
    fn a_red_bundle_that_adds_stubs_to_source_imports() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() {}\n\npub fn g() -> bool {\n    todo!()\n}\n", RED);
        commit_file(&w.station, "src/new.rs", "pub fn h() -> u8 {\n    todo!()\n}\n", "a new stub file: the old content is empty");
        w.import_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")).unwrap();
        assert_eq!(std::fs::read_to_string(w.repo.join("src/new.rs")).unwrap(), "pub fn h() -> u8 {\n    todo!()\n}\n");
        // A new file that holds behaviour is no stub, whatever the old content was.
        let w = World::new();
        commit_file(&w.station, "src/new.rs", "pub fn h() -> u8 {\n    7\n}\n", RED);
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "src/new.rs"));
    }

    #[test]
    fn a_red_bundle_that_rewrites_a_file_over_several_commits_is_judged_against_the_base() {
        // The first commit changes behaviour, the second only adds a stub: judged against the previous commit the second would
        // pass, against the base (the worktree's head) the whole change does not.
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() { std::process::exit(1) }\n", RED);
        commit_file(&w.station, "src/lib.rs", "pub fn f() { std::process::exit(1) }\n\npub fn g() -> bool {\n    todo!()\n}\n", "a stub");
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "src/lib.rs"));
        // Behaviour added and taken out again nets to a stub: judged against the base it imports.
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() {}\n\npub fn g() -> bool {\n    std::process::exit(1)\n}\n", RED);
        commit_file(&w.station, "src/lib.rs", "pub fn f() {}\n\npub fn g() -> bool {\n    todo!()\n}\n", "back to a stub");
        w.import_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")).unwrap();
    }

    const GUARD: &str = "const ALLOWED: &[&str] = &[\n    \"street\",\n];\n";
    const GUARD_PATH: &str = "crates/cityloom_editor/src/dependency_guard.rs";

    #[test]
    fn a_red_bundle_adding_a_dependency_guard_entry_imports_and_one_removing_it_is_refused() {
        let mut w = World::new();
        w.rebase_on(GUARD_PATH, GUARD);
        commit_file(&w.station, GUARD_PATH, "const ALLOWED: &[&str] = &[\n    \"street\",\n    \"junction\",\n];\n", RED);
        w.import_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")).unwrap();

        let mut w = World::new();
        w.rebase_on(GUARD_PATH, GUARD);
        commit_file(&w.station, GUARD_PATH, "const ALLOWED: &[&str] = &[\n];\n", RED);
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), GUARD_PATH));
    }

    #[test]
    fn a_red_bundle_with_a_binary_or_oversize_source_is_refused() {
        let w = World::new();
        let blob = w.station.join("src/bin.rs");
        std::fs::write(&blob, [0xff_u8, 0xfe, 0x00, 0x01]).unwrap();
        git(&w.station, &["add", "src/bin.rs"]);
        git(&w.station, &["commit", "-q", "-m", RED]);
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "src/bin.rs"));

        let w = World::new();
        let big = format!("pub fn f() {{}}\n{}", "// padding\n".repeat(60_000));
        commit_file(&w.station, "src/big.rs", &big, RED);
        assert!(mentions(&w.refused_with(Mode::Red, &w.bundle(), &w.base, &red("CLM-12")), "src/big.rs"));
    }

    #[test]
    fn a_green_bundle_touching_tests_is_refused_and_one_changing_source_imports() {
        let w = World::new();
        commit_file(&w.station, "tests/e2e/tests/a.spec.ts", "changed\n", "green");
        assert!(mentions(&w.refused_with(Mode::Green, &w.bundle(), &w.base, &green("")), "tests/e2e/tests/a.spec.ts"));
        let w = World::new();
        let tip = commit_file(&w.station, "src/lib.rs", "pub fn f() -> u8 {\n    7\n}\n", "green");
        assert_eq!(w.import_with(Mode::Green, &w.bundle(), &w.base, &green("")).unwrap().head, tip);
    }

    #[test]
    fn a_green_commit_may_not_carry_a_red_trailer() {
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() -> u8 {\n    7\n}\n", "green one");
        let late = commit_file(&w.station, "src/lib.rs", "pub fn f() -> u8 {\n    8\n}\n", "green two\n\nFactory-Red: CLM-12");
        let faults = w.refused_with(Mode::Green, &w.bundle(), &w.base, &green(""));
        assert!(mentions(&faults, &late) && mentions(&faults, "Factory-Red"), "{faults:?}");
        let w = World::new();
        commit_file(&w.station, "src/lib.rs", "pub fn f() -> u8 {\n    7\n}\n", "green\n\nFactory-Red: CLM-99");
        assert!(mentions(&w.refused_with(Mode::Green, &w.bundle(), &w.base, &green("")), "Factory-Red"), "any key");
    }

    #[test]
    fn a_green_bundle_adding_a_dependency_the_plan_does_not_name_is_refused() {
        let w = World::new();
        commit_file(&w.station, "Cargo.toml", "[dependencies]\nserde = \"1\"\n", "green");
        let faults = w.refused_with(Mode::Green, &w.bundle(), &w.base, &green("## Dependencies\n\nNone.\n\n## Other\n\n`Cargo.toml` is mentioned here.\n"));
        assert!(mentions(&faults, "Cargo.toml") && mentions(&faults, "Dependencies"), "{faults:?}");
        let w = World::new();
        commit_file(&w.station, "Cargo.toml", "[dependencies]\nserde = \"1\"\n", "green");
        assert!(mentions(&w.refused_with(Mode::Green, &w.bundle(), &w.base, &green("")), "Cargo.toml"));
        // Named in the Dependencies section: allowed.
        let w = World::new();
        commit_file(&w.station, "Cargo.toml", "[dependencies]\nserde = \"1\"\n", "green");
        w.import_with(Mode::Green, &w.bundle(), &w.base, &green("## Dependencies\n\n- `Cargo.toml`: serde\n\n## Next\n")).unwrap();
    }

    #[test]
    fn a_green_bundle_raising_the_version_line_is_refused_even_when_the_manifest_is_named() {
        let version_manifest = "crates/cityloom_editor/Cargo.toml";
        let plan = format!("## Dependencies\n\n- `{version_manifest}`\n");
        let mut w = World::new();
        w.rebase_on(version_manifest, "[package]\nname = \"cityloom_editor\"\nversion = \"0.37.0\"\n");
        commit_file(&w.station, version_manifest, "[package]\nname = \"cityloom_editor\"\nversion = \"0.38.0\"\n", "green");
        assert!(mentions(&w.refused_with(Mode::Green, &w.bundle(), &w.base, &green(&plan)), "version line"));
        // A change elsewhere in that manifest is the plan's business.
        let mut w = World::new();
        w.rebase_on(version_manifest, "[package]\nname = \"cityloom_editor\"\nversion = \"0.37.0\"\n");
        commit_file(&w.station, version_manifest, "[package]\nname = \"cityloom_editor\"\nversion = \"0.37.0\"\n\n[dependencies]\nserde = \"1\"\n", "green");
        w.import_with(Mode::Green, &w.bundle(), &w.base, &green(&plan)).unwrap();
    }

    /// Imports a green commit that rewrites the editor's manifest from `old` to `new`, the plan naming that manifest.
    fn import_of_manifest_edit(old: &str, new: &str) -> Result<Imported, ImportRefusal> {
        let version_manifest = "crates/cityloom_editor/Cargo.toml";
        let plan = format!("## Dependencies\n\n- `{version_manifest}`\n");
        let mut w = World::new();
        w.rebase_on(version_manifest, old);
        commit_file(&w.station, version_manifest, new, "green");
        w.import_with(Mode::Green, &w.bundle(), &w.base, &green(&plan))
    }

    #[test]
    fn a_version_change_is_refused_however_the_manifest_is_written() {
        for (old, new) in [
            ("[package] # x\nversion = \"1\"\n", "[package] # x\nversion = \"2\"\n"),
            ("[ package ]\nversion = \"1\"\n", "[ package ]\nversion = \"2\"\n"),
            ("[\"package\"]\nversion = \"1\"\n", "[\"package\"]\nversion = \"2\"\n"),
            ("[package]\n\"version\" = \"1\"\n", "[package]\n\"version\" = \"2\"\n"),
            ("package.version = \"1\"\n", "package.version = \"2\"\n"),
            ("[package]\ndescription = \"\"\"\n[x]\n\"\"\"\nversion = \"1\"\n", "[package]\ndescription = \"\"\"\n[x]\n\"\"\"\nversion = \"2\"\n"),
            ("[package]\nversion = \"1\"\n", "[package]\nversion.workspace = true\n"),
            ("[package]\nversion.workspace = true\n", "[package]\n"),
        ] {
            let refusal = import_of_manifest_edit(old, new).err().unwrap_or_else(|| panic!("accepted: {old:?} -> {new:?}"));
            assert!(mentions(&refusal.0, "version line"), "{old:?} -> {new:?}: {:?}", refusal.0);
        }
    }

    #[test]
    fn an_edit_that_leaves_the_version_alone_imports() {
        for (old, new) in [
            ("[package]\nversion = \"1\" # a\n", "[package]\nversion = \"1\" # b\n"),
            ("[package]\nversion = \"1\"\n", "[package] # x\nversion = '1' # y\n"),
            ("[package]\nversion.workspace = true\n", "[package]\nversion = { workspace = true } # x\n"),
        ] {
            import_of_manifest_edit(old, new).unwrap_or_else(|e| panic!("refused: {old:?} -> {new:?}: {:?}", e.0));
        }
    }

    #[test]
    fn a_manifest_that_is_not_toml_is_refused_naming_the_side_and_line() {
        let good = "[package]\nversion = \"1\"\n";
        let broken = "[package]\nversion = \"1\"\n[broken\n";
        for (old, new, side) in [(good, broken, "after"), (broken, good, "before")] {
            let refusal = import_of_manifest_edit(old, new).expect_err("accepted");
            let want = format!("{side} the change it is not valid TOML (line 3)");
            assert!(mentions(&refusal.0, &want), "{:?}", refusal.0);
        }
    }

    #[test]
    fn dependencies_section_is_cut_at_the_next_heading() {
        assert_eq!(dependencies_section("# Plan\n\n## Dependencies\n\nA\nB\n\n## Tasks\n\nC\n").trim(), "A\nB");
        assert_eq!(dependencies_section("## Tasks\n\nC\n"), "");
        assert_eq!(dependencies_section("## Dependencies\nA").trim(), "A");
        assert_eq!(dependencies_section("### Dependencies\n\nA\n"), "");
    }
}
