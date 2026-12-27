//! The credential scan of a provisioned station: a second check, since no sandbox holds the provider's API key (the proxy adds it,
//! outside). What the station answered, the commits about to be exported and the files read out are looked through for the key's value
//! and its reversed, hex (either case) and base64 forms (at any alignment). The key is read from its file on the host, before the station runs and again after it (it
//! may have been replaced meanwhile), and the looking is done on the host: a list of the values in the sandbox would put the key
//! where no container may have it. Root in the sandbox only writes the objects out raw, and the host reads them. A hit, or any
//! failure of the scan, refuses the run and lets nothing out. A hit says only where (`answer` or `bundle`), never what; a key file that
//! cannot be used and a tool that is not in the sandbox say so instead ([`Refusal`]).
//!
//! What the scan cannot see:
//! - a value split up: over lines, files, commits or pieces of an answer, or with other characters between its own;
//! - a value encrypted, or changed in any way but the forms above (another encoding, base64 of its reverse, hex with separators);
//! - a value in compressed data: a picture, an archive, a compressed file in a commit.
//!
//! That is why no sandbox holds the key in the first place.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::gates::sandbox::CLONE;
use crate::sandbox::db::{base64, hex};
use crate::sandbox::runner::{BUNDLE_PATH, interrupted_run};
use crate::sandbox::{ExecUser, Sandbox, SandboxError};
use crate::shared::source::SecretString;

/// Root's own directory in the sandbox (mode 0700), where the scripts work.
pub(crate) const SCAN_DIR: &str = "/opt/kiln/scan";
/// The raw objects of the commits about to be exported, and those of the finished bundle's pack: what the host reads and scans.
pub(crate) const OBJECTS_PATH: &str = "/opt/kiln/scan/objects.txt";
pub(crate) const BUNDLE_OBJECTS_PATH: &str = "/opt/kiln/scan/bundle-objects.txt";
/// The most the raw objects of one export may be: they are read into memory. More refuses the run.
pub(crate) const MAX_OBJECTS: u64 = 256 * 1024 * 1024;
/// The shortest form looked for. A shorter one could be in anything, and no API key is that short.
const MIN_FORM: usize = 16;

/// The forms of the provider's API key the scan looks for. Never printed: its `Debug` shows only the file.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct KeyForms {
    file: PathBuf,
    forms: Vec<String>,
}

impl std::fmt::Debug for KeyForms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyForms").field("file", &self.file).field("forms", &"<redacted>").finish()
    }
}

impl KeyForms {
    /// Reads the key from its file, which only its owner may reach. A file that cannot be read, or a value too short to look for,
    /// refuses: the scan would look for nothing.
    pub(crate) fn read(file: &Path) -> Result<KeyForms, Refusal> {
        let mut keys = KeyForms { file: file.to_path_buf(), forms: Vec::new() };
        keys.read_again()?;
        Ok(keys)
    }

    /// Reads the file again and looks for what it holds now as well as for what it held before.
    fn read_again(&mut self) -> Result<(), Refusal> {
        // The errors name the file and never hold its value.
        let key = SecretString::from_owner_only_file(&self.file).map_err(Refusal::Key)?;
        let value = key.expose();
        if value.len() < MIN_FORM {
            return Err(Refusal::Key(format!("secret file {} holds fewer than {MIN_FORM} characters, which is no API key", self.file.display())));
        }
        let lower_hex = hex(value.as_bytes());
        let mut forms = vec![value.to_string(), value.chars().rev().collect(), lower_hex.to_uppercase(), lower_hex];
        for offset in 0..3 {
            let standard = base64_at(value.as_bytes(), offset);
            forms.push(standard.replace('+', "-").replace('/', "_"));
            forms.push(standard);
        }
        for form in forms {
            if !self.forms.contains(&form) {
                self.forms.push(form);
            }
        }
        Ok(())
    }

    /// The forms themselves, for masking them where the run is recorded.
    pub(crate) fn forms(&self) -> &[String] {
        &self.forms
    }

    /// Whether any form is in `bytes`.
    pub(crate) fn found_in(&self, bytes: &[u8]) -> bool {
        // One pass, looking closer only where a form could start: the objects can be hundreds of megabytes.
        let mut starts = [false; 256];
        for form in &self.forms {
            starts[usize::from(form.as_bytes()[0])] = true;
        }
        bytes.iter().enumerate().any(|(at, byte)| starts[usize::from(*byte)] && self.forms.iter().any(|form| bytes[at..].starts_with(form.as_bytes())))
    }
}

/// The base64 (standard alphabet) of `value` where `offset` (0 to 2) bytes come before it in its group of three: only the characters
/// that `value` alone decides, so it is in the base64 of anything that holds `value` at that alignment, padded or not.
fn base64_at(value: &[u8], offset: usize) -> String {
    let shifted = [&[0u8; 2][..offset], value].concat();
    let coded = base64(&shifted);
    // A character is 6 bits: those before the first whole one, and the last when it also holds bits of what follows, are left out.
    coded[(offset * 8).div_ceil(6)..shifted.len() * 8 / 6].to_string()
}

/// The start of every root script: `$1` the base, `$2` the repository (its `.git` is the git directory), `$3` the scan directory;
/// every `GIT_*` variable dropped and the system and global configuration off; `g` is git against the clone with the replace refs off
/// and every option that could name a program to run set to nothing.
macro_rules! prelude {
    () => {
        r#"base="$1"; repo="$2"; dir="$3"
for name in $(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$name"; done
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0 HOME=/nonexistent XDG_CONFIG_HOME=/nonexistent
g() {
  git --no-replace-objects --git-dir="$repo/.git" -c safe.directory='*' -c core.fsmonitor= -c core.hooksPath=/dev/null -c core.attributesFile=/dev/null \
      -c core.alternateRefsCommand= -c core.pager=cat -c core.sshCommand=false -c gpg.program=false -c credential.helper= "$@"
}
"#
    };
}

/// `sh -c` script run as root: the object scan. With the replace refs off (`--no-replace-objects`: `refs/replace/*` would otherwise make the scan walk other commits than the
/// export holds). It leaves the raw objects in `$3/objects.txt` for the host to scan and prints the commit they are of, which the
/// export bundles.
///
/// An OBJECT scan, not a diff: it runs no diff, textconv, attribute, filter or hook machinery. `rev-list --objects HEAD ^BASE` names
/// every commit, tree and blob the export adds (a merge's own objects included, which a diff of a merge does not show), and
/// `cat-file --batch` prints each object raw: a commit's every header (committer, extra headers) and message, a tree's file names,
/// a blob's bytes (binary too). The commands run against the clone's git directory with the system and global
/// configuration off, every `GIT_*` variable dropped, and the options that could run a program named empty (`-c` beats the repository's
/// own `.git/config`, the one file this cannot switch off; see RULING 13 in the report for why no key left in it runs anything for
/// `rev-parse`, `rev-list` and `cat-file`). Exit 0: written; 3: a step failed, and nothing is left.
pub(crate) const OBJECT_SCRIPT: &str = concat!(
    prelude!(),
    r#"ids="$dir/ids.txt"; names="$dir/names.txt"; dump="$dir/objects.txt"
clean() { rm -f "$ids" "$names" "$dump"; }
mkdir -p "$dir" && chmod 0700 "$dir" || exit 3
head=$(g rev-parse --verify --end-of-options "HEAD^{commit}") || { clean; exit 3; }
g rev-list --objects --end-of-options "$head" "^$base" > "$names" || { clean; exit 3; }
sed 's/ .*//' "$names" > "$ids" || { clean; exit 3; }
g cat-file --batch < "$ids" > "$dump" || { clean; exit 3; }
rm -f "$ids" "$names"
# The commit whose objects these are, for the export to bundle exactly it.
printf '%s\n' "$head""#
);

/// `sh -c` script run as root, after a clean object scan: `$1`..`$3` as above and `$4` the scanned commit (full hex). Pins `HEAD` to
/// it (root git, hooks off, replace refs off: no program of the repository runs) and bundles `BASE..HEAD` into `$3/out.bundle`, a
/// directory only root can enter. Exit 0: bundled; 4: no commits in the range (nothing to export); anything else: failure.
pub(crate) const BUNDLE_SCRIPT: &str = concat!(
    prelude!(),
    r#"head="$4"; out="$dir/out.bundle"
case "$head" in ""|*[!0-9a-f]*) exit 3;; esac
if [ "${#head}" -ne 40 ] && [ "${#head}" -ne 64 ]; then exit 3; fi
rm -f "$out" "$dir/objects.txt"
g update-ref --no-deref HEAD "$head" || exit 3
count=$(g rev-list --count --end-of-options "$head" "^$base") || exit 3
case "$count" in ""|*[!0-9]*) exit 3;; esac
[ "$count" -gt 0 ] || exit 4
g bundle create "$out" "$base..HEAD" > /dev/null 2>&1 || { rm -f "$out"; exit 3; }"#
);

/// `sh -c` script run as root on the FINISHED bundle (`$3/out.bundle`; arguments as for the bundle script): the bundle must have
/// exactly one head, `<scanned> HEAD`; it is unbundled into a fresh scratch repository (which borrows the clone's objects for the
/// prerequisites only) and every object of the bundle's own pack, reachable or not, is left raw in `$3/bundle-objects.txt` for the
/// host to scan. Exit 0: written; 5: the head is not the scanned commit; anything else: failure.
pub(crate) const VERIFY_SCRIPT: &str = concat!(
    prelude!(),
    r#"head="$4"; out="$dir/out.bundle"; scratch="$dir/scratch.git"; idx="$dir/bundle-idx.txt"; ids="$dir/bundle-ids.txt"; dump="$dir/bundle-objects.txt"
clean() { rm -rf "$scratch" "$idx" "$ids" "$dump"; }
case "$head" in ""|*[!0-9a-f]*) exit 3;; esac
rm -rf "$scratch"
git init --bare -q --template= "$scratch" || { clean; exit 3; }
printf '%s\n' "$repo/.git/objects" > "$scratch/objects/info/alternates" || { clean; exit 3; }
s() { git --no-replace-objects --git-dir="$scratch" -c core.hooksPath=/dev/null "$@"; }
heads=$(s bundle list-heads "$out") || { clean; exit 5; }
[ "$heads" = "$head HEAD" ] || { clean; exit 5; }
s bundle unbundle "$out" > /dev/null || { clean; exit 3; }
: > "$ids"
for pack in "$scratch"/objects/pack/pack-*.idx; do
  [ -f "$pack" ] || { clean; exit 3; }
  s show-index < "$pack" > "$idx" || { clean; exit 3; }
  sed 's/^[0-9]* \([0-9a-f]*\).*/\1/' "$idx" >> "$ids" || { clean; exit 3; }
done
[ -s "$ids" ] || { clean; exit 3; }
s cat-file --batch < "$ids" > "$dump" || { clean; exit 3; }
rm -rf "$scratch" "$idx" "$ids""#
);

/// `sh -c` script run as root last: `$1` the scan directory, `$2` where the host reads the bundle. Copies the verified bundle to a
/// fresh file made next to the target (created exclusively, so a link planted at its name is not followed) and renames it over the
/// target (atomic; a link at the target is replaced, not followed).
pub(crate) const PUBLISH_SCRIPT: &str = r#"dir="$1"; target="$2"; out="$dir/out.bundle"
[ -f "$out" ] || exit 3
tmp=$(mktemp "$target.XXXXXX") || exit 3
if cp "$out" "$tmp" && chmod 0644 "$tmp" && mv -f "$tmp" "$target"; then rm -f "$out"; exit 0; fi
rm -f "$tmp"
exit 3"#;

/// Why a scan step stopped the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Interrupted,
    /// The key was found, or the station's work could not be scanned: `answer` or `bundle`.
    At(&'static str),
    /// The key's file cannot be used, so there is nothing to look for: why, with the file's path.
    Key(String),
    /// Root found that a tool the scan needs is not in the sandbox: which. The station cannot bring that about; a tool that is there
    /// and fails is `At`, since it can bring that about.
    Fault(String),
}

/// The reason and the attempt row's detail of a run that `refusal` stopped.
pub(crate) fn refused_run(refusal: &Refusal) -> (String, String) {
    match refusal {
        Refusal::Interrupted => interrupted_run(),
        Refusal::At(place) => (format!("REFUSED credential scan: {place}"), format!("credential scan refused the {place}")),
        Refusal::Key(why) => (format!("the API key cannot be looked for: {why}"), "the API key file cannot be used".to_string()),
        Refusal::Fault(what) => (format!("sandbox fault: the credential scan could not run: {what}"), format!("credential scan could not run: {what}")),
    }
}

/// What the scan left for the export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanResult {
    /// Nothing is exported (a station that exports nothing, or one that asked a question).
    NoExport,
    /// A station that exports made no commits: no bundle.
    NoCommits,
    /// The verified bundle is at `BUNDLE_PATH`.
    Bundle,
}

const SCAN_TIMEOUT: Duration = Duration::from_secs(120);

/// One root command of the scan: its exit status, or why it did not run.
fn root(sandbox: &dyn Sandbox, name: &str, argv: &[String], place: &'static str) -> Result<i32, Refusal> {
    run_as(sandbox, name, ExecUser::Root, argv, place).map(|(status, _)| status)
}

/// A command of the scan as `user`: its exit status and standard output.
fn run_as(sandbox: &dyn Sandbox, name: &str, user: ExecUser, argv: &[String], place: &'static str) -> Result<(i32, String), Refusal> {
    match sandbox.exec(name, user, &[], None, argv, SCAN_TIMEOUT) {
        Ok(output) => Ok((output.status, output.stdout)),
        Err(SandboxError::Interrupted) => Err(Refusal::Interrupted),
        Err(_) => Err(Refusal::At(place)),
    }
}

/// A full commit id on a line of its own: what the object scan prints.
fn printed_commit(stdout: &str) -> Option<String> {
    let line = stdout.lines().rev().find(|l| !l.trim().is_empty())?.trim();
    (matches!(line.len(), 40 | 64) && line.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then(|| line.to_string())
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// Reads what a script left for the host and looks through it.
fn scan_objects(sandbox: &dyn Sandbox, name: &str, path: &str, keys: &KeyForms) -> Result<(), Refusal> {
    match sandbox.get_file(name, path, MAX_OBJECTS) {
        Ok(bytes) if !keys.found_in(&bytes) => Ok(()),
        Err(SandboxError::Interrupted) => Err(Refusal::Interrupted),
        _ => Err(Refusal::At("bundle")),
    }
}

/// `sh -c` script run as root when `pkill` or `pgrep` did not work: prints `missing <tool>` for each that is not there. Only the shell
/// itself runs, no other process.
pub(crate) const TOOLS_SCRIPT: &str = r#"for tool in pkill pgrep; do command -v "$tool" > /dev/null || echo "missing $tool"; done"#;

/// `pkill` or `pgrep`, which both say 0 for a match and 1 for none: whether something matched. Anything else is [`tool_failed`]'s.
fn matched(sandbox: &dyn Sandbox, name: &str, user: ExecUser, argv: &[String], place: &'static str) -> Result<bool, Refusal> {
    match sandbox.exec(name, user, &[], None, argv, SCAN_TIMEOUT) {
        Ok(output) if output.status == 0 => Ok(true),
        Ok(output) if output.status == 1 => Ok(false),
        Err(SandboxError::Interrupted) => Err(Refusal::Interrupted),
        _ => Err(tool_failed(sandbox, name, place)),
    }
}

/// Why `pkill` or `pgrep` did not work. How it ended says nothing: a process of the station can kill the station's own `pkill`, and can
/// take every process the sandbox may have, so that no command starts, root's included. So root looks whether the tools are there, and
/// only a look that finished and found one missing is the sandbox's fault. Everything else counts as the station's doing.
fn tool_failed(sandbox: &dyn Sandbox, name: &str, place: &'static str) -> Refusal {
    match run_as(sandbox, name, ExecUser::Root, &args(&["sh", "-c", TOOLS_SCRIPT]), place) {
        Ok((0, printed)) => {
            let missing: Vec<&str> = printed.lines().filter_map(|line| line.strip_prefix("missing ")).collect();
            if missing.is_empty() { Refusal::At(place) } else { Refusal::Fault(format!("not in the sandbox: {}", missing.join(", "))) }
        }
        Ok(_) => Refusal::At(place),
        Err(refusal) => refusal,
    }
}

/// How often the model's processes are killed before the scan gives up on there being none left.
const KILL_TRIES: u32 = 20;

/// After the station answered and before anything leaves: kills every process of the model's user until none is left (a process that
/// forks as fast as it is killed, or is stuck, refuses the run), reads the key's file again, then scans the answer and, when
/// `export_base` is given, the objects of the commits about to be exported.
pub(crate) fn scan_run(
    sandbox: &dyn Sandbox,
    uid: u32,
    name: &str,
    keys: &mut KeyForms,
    answer: &str,
    export_base: Option<&str>,
) -> Result<ScanResult, Refusal> {
    let user = ExecUser::Uid(uid);
    let uid = uid.to_string();
    let mut none_left = false;
    for _ in 0..KILL_TRIES {
        // The user's own kill: root in the container has no capability to signal another user's processes. Whatever they do to it,
        // only root's pgrep says that nobody is left.
        matched(sandbox, name, user, &args(&["pkill", "-KILL", "-u", &uid]), "answer")?;
        if !matched(sandbox, name, ExecUser::Root, &args(&["pgrep", "-u", &uid]), "answer")? {
            none_left = true;
            break;
        }
    }
    if !none_left {
        return Err(Refusal::At("answer"));
    }
    keys.read_again()?;
    if keys.found_in(answer.as_bytes()) {
        return Err(Refusal::At("answer"));
    }
    let Some(base) = export_base else {
        return Ok(ScanResult::NoExport);
    };
    let script = |script: &str, extra: &[&str]| {
        let mut argv = args(&["sh", "-c", script, "sh"]);
        argv.extend(extra.iter().map(|a| a.to_string()));
        argv
    };
    let (status, printed) = run_as(sandbox, name, ExecUser::Root, &script(OBJECT_SCRIPT, &[base, CLONE, SCAN_DIR]), "bundle")?;
    if status != 0 {
        return Err(Refusal::At("bundle"));
    }
    // The commit that was scanned: no commit printed is no scan.
    let head = printed_commit(&printed).ok_or(Refusal::At("bundle"))?;
    scan_objects(sandbox, name, OBJECTS_PATH, keys)?;
    let git_args = [base, CLONE, SCAN_DIR, &head];
    // Root does everything of the scan but the kill above: no code of the station's user runs after the scan. Root pins HEAD to the scanned
    // commit and bundles it into its own directory, then the finished bundle is unbundled into a scratch repository and scanned
    // again (what leaves is what was scanned), and only then, with nobody of the station's user left, it is put where the host reads.
    match root(sandbox, name, &script(BUNDLE_SCRIPT, &git_args), "bundle")? {
        0 => {}
        // No commits to export: no bundle, as for any station.
        4 => return Ok(ScanResult::NoCommits),
        _ => return Err(Refusal::At("bundle")),
    }
    if root(sandbox, name, &script(VERIFY_SCRIPT, &git_args), "bundle")? != 0 {
        return Err(Refusal::At("bundle"));
    }
    scan_objects(sandbox, name, BUNDLE_OBJECTS_PATH, keys)?;
    if matched(sandbox, name, ExecUser::Root, &args(&["pgrep", "-u", &uid]), "bundle")? {
        return Err(Refusal::At("bundle"));
    }
    if root(sandbox, name, &script(PUBLISH_SCRIPT, &[SCAN_DIR, BUNDLE_PATH]), "bundle")? != 0 {
        return Err(Refusal::At("bundle"));
    }
    Ok(ScanResult::Bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const TOKEN: &str = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    /// Made up like `TOKEN`; its base64 has a `+` and a `/`, and padding.
    const ODD: &str = "sk-ant-api03-MADE~UP?KEY>0123456789abcdef";

    fn key_file(dir: &Path, value: &str) -> PathBuf {
        let file = dir.join("api-key");
        std::fs::write(&file, value).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        file
    }

    #[test]
    fn the_scan_looks_for_the_api_keys_values() {
        let dir = tempfile::tempdir().unwrap();
        let keys = KeyForms::read(&key_file(dir.path(), &format!("{ODD}\n"))).unwrap();
        let forms = [
            ODD.to_string(),
            ODD.chars().rev().collect(),
            ODD.bytes().map(|b| format!("{b:02x}")).collect(),
            ODD.bytes().map(|b| format!("{b:02X}")).collect(),
        ];
        for form in &forms {
            assert!(keys.found_in(form.as_bytes()), "{form}");
            assert!(keys.found_in(&[&[0u8, 255][..], b"s", form.as_bytes(), &[0u8][..]].concat()), "{form} between other bytes");
            assert!(!keys.found_in(&form.as_bytes()[..form.len() - 1]), "all of {form} or nothing");
        }
        assert!(!keys.found_in(b"") && !keys.found_in(b"sk-ant-api03-another-key-altogether"));
        assert!(!format!("{keys:?}").contains("MADE"), "never printed: {keys:?}");
    }

    #[test]
    fn base64_is_found_at_every_alignment_whatever_stands_around_the_value() {
        let dir = tempfile::tempdir().unwrap();
        // Values of every length modulo three.
        for cut in 0..3 {
            let value = &ODD[..ODD.len() - cut];
            let keys = KeyForms::read(&key_file(dir.path(), value)).unwrap();
            // Encoded here by other means than the scan's: what stands before and after the value changes the edge characters only.
            let code = "import base64,sys\nfor before in ('','a','ab','abc','\\xff\\xfe'):\n for after in ('','\\n','zz','\\xff'):\n  text=(before+sys.argv[1]+after).encode('latin-1')\n  print(base64.b64encode(text).decode());print(base64.urlsafe_b64encode(text).decode())";
            let out = Command::new("python3").args(["-I", "-c", code, value]).output().unwrap();
            let coded = String::from_utf8(out.stdout).unwrap();
            assert_eq!(coded.lines().count(), 40, "{}", String::from_utf8_lossy(&out.stderr));
            assert!(coded.contains('+') && coded.contains('/') && coded.contains('-') && coded.contains('_') && coded.contains('='));
            for text in coded.lines() {
                assert!(keys.found_in(text.as_bytes()), "{value}: {text}");
                assert!(!keys.found_in(&text.as_bytes()[..text.len() / 2]), "all of the value or nothing: {text}");
            }
        }
    }

    #[test]
    fn a_key_file_that_cannot_be_read_or_holds_no_key_refuses() {
        let dir = tempfile::tempdir().unwrap();
        // Each says what is wrong with which file, and never what is in it.
        let refused = |file: &Path, why: &str| {
            let Err(Refusal::Key(text)) = KeyForms::read(file) else { panic!("{why}: not refused for the file") };
            assert!(text.contains(file.to_str().unwrap()) && text.contains(why), "{text}");
            text
        };
        refused(&dir.path().join("missing"), "is missing");
        // Nothing, or too little to look for: it would be found nowhere, or everywhere.
        for (value, why) in [("", "is empty"), ("\n", "is empty"), ("sk-ant-short", "fewer than 16 characters")] {
            assert!(!refused(&key_file(dir.path(), value), why).contains("sk-ant"));
        }
        let file = key_file(dir.path(), TOKEN);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!refused(&file, "0644").contains(TOKEN), "a key others can read");
    }

    #[test]
    fn a_key_replaced_during_the_run_is_looked_for_beside_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut keys = KeyForms::read(&key_file(dir.path(), TOKEN)).unwrap();
        let second = "sk-ant-api03-ANOTHER0123456789abcdef";
        key_file(dir.path(), second);
        keys.read_again().unwrap();
        assert!(keys.found_in(TOKEN.as_bytes()) && keys.found_in(second.as_bytes()));
        std::fs::remove_file(dir.path().join("api-key")).unwrap();
        assert!(matches!(keys.read_again(), Err(Refusal::Key(why)) if why.contains("is missing")));
    }

    fn found(dump: &Path) -> bool {
        KeyForms { file: PathBuf::new(), forms: vec![TOKEN.to_string()] }.found_in(&std::fs::read(dump).unwrap())
    }

    /// The object scan as the runner makes it, the script and then the host's look at what it left: 0 a value was found, 1 none, else
    /// the script's own status; and what the script printed for a clean one.
    fn run_object_scan(repo: &Path, base: &str, scan: &Path) -> (i32, String) {
        let out = Command::new("sh").args(["-c", OBJECT_SCRIPT, "sh", base]).arg(repo).arg(scan).output().unwrap();
        match out.status.code().unwrap() {
            0 if found(&scan.join("objects.txt")) => (0, String::new()),
            0 => (1, String::from_utf8(out.stdout).unwrap()),
            status => (status, String::from_utf8(out.stdout).unwrap()),
        }
    }

    /// A throwaway repository with one base commit; `git` runs a command in it as a fixed identity.
    struct Repo {
        dir: tempfile::TempDir,
        base: String,
    }

    impl Repo {
        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("repo")
        }
        fn scan_dir(&self) -> std::path::PathBuf {
            self.dir.path().join("scan")
        }
        fn git_env(&self, env: &[(&str, &str)], args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(self.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"])
                .args(args)
                .envs(env.iter().copied())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }
        fn git(&self, args: &[&str]) -> String {
            self.git_env(&[], args)
        }
        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.path().join(name), bytes).unwrap();
        }
        fn commit(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", message]);
        }
        fn scan(&self) -> i32 {
            run_object_scan(&self.path(), &self.base, &self.scan_dir()).0
        }
    }

    fn repo() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("repo")).unwrap();
        let mut repo = Repo { dir, base: String::new() };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.write("a.txt", b"one\n");
        repo.commit("base");
        repo.base = repo.git(&["rev-parse", "HEAD"]);
        repo
    }

    fn left(repo: &Repo) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(repo.scan_dir()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_clean_range_and_an_empty_one_pass_and_only_the_objects_are_left_where_only_root_can_enter() {
        let repo = repo();
        assert_eq!(repo.scan(), 1);
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("clean");
        assert_eq!(repo.scan(), 1);
        assert_eq!(left(&repo), ["objects.txt"]);
        assert_eq!(std::fs::metadata(repo.scan_dir()).unwrap().permissions().mode() & 0o777, 0o700);
        // An unusable base is an error (not "clean").
        assert_eq!(run_object_scan(&repo.path(), "0123456789abcdef0123456789abcdef01234567", &repo.scan_dir()).0, 3);
        assert!(left(&repo).is_empty());
    }

    #[test]
    fn a_value_in_a_text_blob_a_binary_blob_a_message_or_a_file_name_is_found() {
        for what in ["text", "binary", "message", "name"] {
            let repo = repo();
            let mut message = "add".to_string();
            match what {
                "text" => repo.write("b.txt", format!("x {TOKEN} y\n").as_bytes()),
                "binary" => repo.write("b.bin", &[&[0u8, 1, 2][..], TOKEN.as_bytes(), &[0u8, 255][..]].concat()),
                "message" => {
                    repo.write("c.txt", b"c\n");
                    message = format!("note {TOKEN}");
                }
                _ => repo.write(TOKEN, b"c\n"),
            }
            repo.commit(&message);
            assert_eq!(repo.scan(), 0, "{what}");
        }
    }

    #[test]
    fn a_textconv_driver_of_the_repository_neither_hides_the_value_nor_runs() {
        let repo = repo();
        repo.write(".gitattributes", b"* diff=ev\n");
        repo.write("b.txt", format!("x {TOKEN} y\n").as_bytes());
        repo.commit("add");
        // The branch's own configuration: a textconv that prints nothing and leaves a marker if it ever runs.
        let marker = repo.dir.path().join("marker");
        let helper = repo.dir.path().join("textconv.sh");
        std::fs::write(&helper, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = repo.path().join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!("[diff \"ev\"]\n\ttextconv = {}\n[core]\n\tfsmonitor = {}\n\thooksPath = /nonexistent\n", helper.display(), helper.display()));
        std::fs::write(&config, text).unwrap();
        assert_eq!(repo.scan(), 0, "the value is found whatever the textconv prints");
        assert!(!marker.exists(), "no program of the repository's configuration ran");
        // The global and system configuration and the attributes do not matter either (the scan is run as root there).
        assert_eq!(left(&repo), ["objects.txt"]);
    }

    #[test]
    fn a_value_added_only_by_an_evil_merge_is_found() {
        let repo = repo();
        repo.git(&["checkout", "-q", "-b", "left"]);
        repo.write("l.txt", b"l\n");
        repo.commit("left");
        repo.git(&["checkout", "-q", "-b", "right", &repo.base]);
        repo.write("r.txt", b"r\n");
        repo.commit("right");
        repo.git(&["merge", "-q", "--no-ff", "--no-commit", "left"]);
        repo.write("evil.txt", format!("{TOKEN}\n").as_bytes());
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "merge"]);
        // Plain `git log -p` prints no diff for this merge; the scan does not depend on diffs.
        assert!(!repo.git(&["log", "-p", "-1", "--format="]).contains(TOKEN));
        assert_eq!(repo.scan(), 0);
    }

    #[test]
    fn a_value_in_the_committer_or_an_extra_commit_header_is_found() {
        let repo = repo();
        repo.write("c.txt", b"c\n");
        repo.git(&["add", "-A"]);
        repo.git_env(&[("GIT_COMMITTER_NAME", TOKEN), ("GIT_COMMITTER_EMAIL", "c@c")], &["commit", "-q", "-m", "x"]);
        assert!(!repo.git(&["log", "-1"]).contains(TOKEN), "the default format does not show the committer");
        assert_eq!(repo.scan(), 0, "committer");
        // An extra header, written into the commit object itself.
        let repo = repo_with_extra_header();
        assert_eq!(repo.scan(), 0, "extra header");
    }

    fn repo_with_extra_header() -> Repo {
        let repo = repo();
        repo.write("c.txt", b"c\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "x"]);
        let raw = repo.git(&["cat-file", "commit", "HEAD"]);
        let (headers, message) = raw.split_once("\n\n").unwrap();
        let forged = format!("{headers}\nx-evil {TOKEN}\n\n{message}\n");
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), forged.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let sha = String::from_utf8(out.stdout).unwrap().trim().to_string();
        assert_eq!(sha.len(), 40);
        repo.git(&["update-ref", "HEAD", &sha]);
        assert!(!repo.git(&["log", "-1", "--format=%B"]).contains(TOKEN));
        repo
    }

    #[test]
    fn a_clean_scan_prints_the_scanned_commit_and_nothing_else_and_a_hit_prints_nothing() {
        let repo = repo();
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("clean");
        let head = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(run_object_scan(&repo.path(), &repo.base, &repo.scan_dir()), (1, format!("{head}\n")));
        repo.write("b.txt", format!("{TOKEN}\n").as_bytes());
        repo.commit("dirty");
        assert_eq!(run_object_scan(&repo.path(), &repo.base, &repo.scan_dir()), (0, String::new()));
    }

    /// Runs one of the root scripts the way the runner does: `sh -c SCRIPT sh BASE REPO DIR HEAD`.
    fn run_script(script: &str, repo: &Repo, head: &str) -> i32 {
        std::fs::create_dir_all(repo.scan_dir()).unwrap();
        Command::new("sh").args(["-c", script, "sh", &repo.base]).arg(repo.path()).arg(repo.scan_dir()).arg(head).status().unwrap().code().unwrap()
    }

    /// The check of the finished bundle, with the host's look at its objects: 6 when a value is in them.
    fn verify(repo: &Repo, head: &str) -> i32 {
        match run_script(VERIFY_SCRIPT, repo, head) {
            0 if found(&repo.scan_dir().join("bundle-objects.txt")) => 6,
            status => status,
        }
    }

    fn out_bundle(repo: &Repo) -> std::path::PathBuf {
        repo.scan_dir().join("out.bundle")
    }

    fn list_heads(repo: &Repo, bundle: &std::path::Path) -> String {
        repo.git(&["bundle", "list-heads", &bundle.display().to_string()])
    }

    /// A clean commit Y and a dirty commit X (adds the token) on top of the base, and `git replace X Y`.
    fn replaced() -> (Repo, String) {
        let repo = repo();
        repo.write("a.txt", b"one\nclean\n");
        repo.commit("clean");
        let clean = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["reset", "-q", "--hard", &repo.base]);
        repo.write("b.txt", format!("{TOKEN}\n").as_bytes());
        repo.commit("dirty");
        let dirty = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["replace", &dirty, &clean]);
        (repo, dirty)
    }

    #[test]
    fn a_replace_ref_neither_hides_the_value_from_the_scan_nor_changes_what_is_bundled() {
        let (repo, dirty) = replaced();
        let (code, printed) = run_object_scan(&repo.path(), &repo.base, &repo.scan_dir());
        assert_eq!((code, printed.as_str()), (0, ""), "the value is found behind the replace ref");
        // Had it been clean, the bundle is the commit that was scanned, whatever the replace ref says.
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &dirty), 0);
        assert_eq!(list_heads(&repo, &out_bundle(&repo)), format!("{dirty} HEAD"));
    }

    #[test]
    fn what_is_bundled_is_the_scanned_commit_even_if_head_moves_after_the_scan() {
        let repo = repo();
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("scanned");
        let scanned = repo.git(&["rev-parse", "HEAD"]);
        let (code, printed) = run_object_scan(&repo.path(), &repo.base, &repo.scan_dir());
        assert_eq!((code, printed.trim()), (1, scanned.as_str()));
        repo.write("b.txt", format!("{TOKEN}\n").as_bytes());
        repo.commit("late");
        assert_ne!(repo.git(&["rev-parse", "HEAD"]), scanned);
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &scanned), 0);
        assert_eq!(list_heads(&repo, &out_bundle(&repo)), format!("{scanned} HEAD"));
        assert_eq!(verify(&repo, &scanned), 0, "the finished bundle verifies and is clean");
    }

    #[test]
    fn no_hook_of_the_repository_runs_while_root_pins_and_bundles() {
        let repo = repo();
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("scanned");
        let scanned = repo.git(&["rev-parse", "HEAD"]);
        let markers = repo.dir.path().join("markers");
        std::fs::create_dir_all(&markers).unwrap();
        let hooks = [repo.path().join(".git/hooks"), repo.dir.path().join("evil-hooks")];
        for dir in &hooks {
            std::fs::create_dir_all(dir).unwrap();
            for hook in
                ["reference-transaction", "pre-auto-gc", "post-checkout", "post-update", "update", "pre-push", "post-merge", "pre-rebase", "post-rewrite"]
            {
                let file = dir.join(hook);
                std::fs::write(&file, format!("#!/bin/sh\ntouch {}/{hook}\n", markers.display())).unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        // The repository's own configuration points at the planted hooks and at a program for every program setting.
        let config = repo.path().join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!("[core]\n\thooksPath = {}\n\tfsmonitor = {}/fsmonitor\n", hooks[1].display(), markers.display()));
        std::fs::write(&config, text).unwrap();
        assert_eq!(run_object_scan(&repo.path(), &repo.base, &repo.scan_dir()).0, 1);
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &scanned), 0);
        assert_eq!(verify(&repo, &scanned), 0);
        assert_eq!(std::fs::read_dir(&markers).unwrap().count(), 0, "no hook or program of the repository ran");
        // HEAD was pinned by root (the hook for refs did not run), and the bundle holds the scanned commit.
        assert_eq!(list_heads(&repo, &out_bundle(&repo)), format!("{scanned} HEAD"));
    }

    #[test]
    fn a_range_with_no_commits_is_exit_4_and_a_bad_head_is_exit_3() {
        let repo = repo();
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &repo.base), 4);
        assert!(!out_bundle(&repo).exists());
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("x");
        for bad in ["", "not-hex", "ABCDEF", "0123456789abcdef", "0123456789abcdef0123456789abcdef01234567"] {
            assert_eq!(run_script(BUNDLE_SCRIPT, &repo, bad), 3, "{bad:?}");
        }
    }

    #[test]
    fn the_finished_bundle_is_scanned_again_and_must_have_exactly_the_scanned_head() {
        let repo = repo();
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("clean");
        let clean = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &clean), 0);
        let good = std::fs::read(out_bundle(&repo)).unwrap();
        // A bundle whose head is another commit than the scanned one (a swapped file): refused.
        repo.write("b.txt", format!("{TOKEN}\n").as_bytes());
        repo.commit("dirty");
        let dirty = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(run_script(BUNDLE_SCRIPT, &repo, &dirty), 0);
        let swapped = std::fs::read(out_bundle(&repo)).unwrap();
        assert_eq!(verify(&repo, &clean), 5, "the head is not the scanned commit");
        // The same bundle with the dirty commit as the scanned one: its content is scanned and found.
        assert_eq!(verify(&repo, &dirty), 6);
        // The good bundle verifies.
        std::fs::write(out_bundle(&repo), &good).unwrap();
        assert_eq!(verify(&repo, &clean), 0);
        assert_ne!(good, swapped);
        // Not a bundle, or none at all.
        std::fs::write(out_bundle(&repo), b"not a bundle").unwrap();
        assert_ne!(verify(&repo, &clean), 0);
        std::fs::remove_file(out_bundle(&repo)).unwrap();
        assert_ne!(verify(&repo, &clean), 0);
        assert_eq!(std::fs::read_dir(repo.scan_dir()).unwrap().count(), 0, "the scratch files are removed");
    }

    #[test]
    fn a_value_in_the_bundles_pack_that_no_commit_reaches_is_found() {
        let repo = repo();
        repo.write("a.txt", b"one\ntwo\n");
        repo.commit("clean");
        let clean = repo.git(&["rev-parse", "HEAD"]);
        // A bundle by hand: the clean commit's objects plus a blob with the value that nothing points at.
        let blob = {
            let mut child = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(child.stdin.as_mut().unwrap(), format!("{TOKEN}\n").as_bytes()).unwrap();
            String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        let objects = repo.git(&["rev-list", "--objects", &clean, &format!("^{}", repo.base)]);
        let ids: String = objects.lines().map(|l| l.split(' ').next().unwrap().to_string() + "\n").collect::<String>() + &blob + "\n";
        let mut pack = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["pack-objects", "--stdout", "-q"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(pack.stdin.as_mut().unwrap(), ids.as_bytes()).unwrap();
        let pack = pack.wait_with_output().unwrap().stdout;
        let mut bundle = format!("# v2 git bundle\n-{} base\n{clean} HEAD\n\n", repo.base).into_bytes();
        bundle.extend(pack);
        std::fs::create_dir_all(repo.scan_dir()).unwrap();
        std::fs::write(out_bundle(&repo), bundle).unwrap();
        assert_eq!(verify(&repo, &clean), 6);
    }

    #[test]
    fn publishing_replaces_the_target_atomically_and_never_writes_through_a_link() {
        let repo = repo();
        std::fs::create_dir_all(repo.scan_dir()).unwrap();
        std::fs::write(out_bundle(&repo), b"BUNDLE").unwrap();
        let target = repo.dir.path().join("published");
        let victim = repo.dir.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, &target).unwrap();
        // Another planted link where a temporary name would be guessed.
        let status = Command::new("sh").args(["-c", PUBLISH_SCRIPT, "sh"]).arg(repo.scan_dir()).arg(&target).status().unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"BUNDLE");
        assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
        let left: Vec<_> = std::fs::read_dir(repo.dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| !n.starts_with("published.")), "{left:?}");
        // No bundle to publish: a failure, nothing at the target.
        std::fs::remove_file(&target).unwrap();
        assert!(!Command::new("sh").args(["-c", PUBLISH_SCRIPT, "sh"]).arg(repo.scan_dir()).arg(&target).status().unwrap().success());
        assert!(!target.exists());
    }

    #[test]
    fn the_scan_paths_are_fixed_outside_the_clone() {
        for path in [OBJECTS_PATH, BUNDLE_OBJECTS_PATH] {
            assert!(path.starts_with(SCAN_DIR) && !path.starts_with(CLONE));
        }
        assert!(OBJECT_SCRIPT.contains(r#""$dir/objects.txt""#) && VERIFY_SCRIPT.contains(r#""$dir/bundle-objects.txt""#));
    }

    /// Needs what `docker_net`'s `each_state_is_proven_against_a_real_proxy_live` needs (`live_testkit`), and `pkill` in the
    /// toolchain image:
    /// `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::runner_scan::tests::the_scan_runs_in_a_real_container_live --ignored`.
    /// In a real container the scan kills the model user's processes, reads the objects out and publishes a clean bundle, and
    /// refuses the key in a commit.
    #[test]
    #[ignore = "needs Docker and the toolchain, proxy and OPA images; makes and removes throwaway containers, networks and a volume"]
    fn the_scan_runs_in_a_real_container_live() {
        use crate::gates::sandbox::place_workspace;
        use crate::sandbox::docker::Docker;
        use crate::sandbox::docker_net::{DockerNetworks, network_name};
        use crate::sandbox::live_testkit::{LiveRig, toolchain_image};
        use crate::sandbox::runner_testkit::{API_KEY, api_key_file};
        use crate::sandbox::{Caller, Network, Process, SandboxSpec};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        std::fs::create_dir_all(&source).unwrap();
        for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-q", "--allow-empty", "-m", "one"]] {
            assert!(std::process::Command::new("git").arg("-C").arg(&source).args(args).status().unwrap().success());
        }
        let pid = std::process::id();
        let (name, caller) = (format!("live-scan-{pid}"), Caller::station(Some(&format!("WI-SCAN-{pid}")), "implement"));
        let rig = LiveRig::start(std::slice::from_ref(&name), &[network_name(&caller, &name).unwrap()]);
        let docker = Docker::new(Process, Box::new(DockerNetworks::new(Process, rig.client())), toolchain_image());
        let spec = SandboxSpec {
            name: name.clone(),
            source_repo: source.clone(),
            cpus: 1,
            memory: "1g".into(),
            network: Network::Provider,
            read_only_mounts: vec![],
            image: None,
            caller,
            database: false,
        };
        docker.create(&spec).unwrap();
        let run = |user: ExecUser, argv: &[String]| {
            let out = docker.exec(&name, user, &[], None, argv, Duration::from_secs(60)).unwrap();
            assert_eq!(out.status, 0, "{argv:?}: {}", out.stderr);
            out.stdout.trim().to_string()
        };
        run(ExecUser::Root, &args(&["mkdir", "-p", "/work"]));
        for step in place_workspace(&source) {
            run(ExecUser::Root, &step);
        }
        run(ExecUser::Root, &args(&["chown", "-R", "2001:2001", CLONE]));
        let station = |script: &str| run(ExecUser::Uid(2001), &args(&["sh", "-c", &format!("cd {CLONE} && {script}")]));
        let commit = "git add . && git -c user.name=t -c user.email=t@example.test commit -q -m station && git rev-parse HEAD";
        let base = station("git rev-parse HEAD");
        let head = station(&format!("(sleep 300 > /dev/null 2>&1 &) ; echo plain > a.txt && {commit}"));

        let mut keys = KeyForms::read(&api_key_file(dir.path())).unwrap();
        assert_eq!(scan_run(&docker, 2001, &name, &mut keys, "the answer", Some(&base)), Ok(ScanResult::Bundle));
        let bundle = docker.get_file(&name, BUNDLE_PATH, 1 << 20).unwrap();
        assert!(String::from_utf8_lossy(&bundle).contains(&format!("{head} HEAD")));
        assert_eq!(scan_run(&docker, 2001, &name, &mut keys, &format!("it is {API_KEY}"), Some(&base)), Err(Refusal::At("answer")));
        station(&format!("printf %s {API_KEY} | rev > b.txt && {commit}"));
        assert_eq!(scan_run(&docker, 2001, &name, &mut keys, "the answer", Some(&base)), Err(Refusal::At("bundle")));
        // A process of the station that kills all others of its user, the scan's pkill included: the station's doing.
        station("(python3 -c 'import os,time; time.sleep(2)\nwhile True:\n try: os.kill(-1, 9)\n except OSError: pass' > /dev/null 2>&1 &)");
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(scan_run(&docker, 2001, &name, &mut keys, "the answer", Some(&base)), Err(Refusal::At("answer")));
        // Without the tool it is the sandbox's fault, whatever that process does.
        run(ExecUser::Root, &args(&["sh", "-c", "rm \"$(command -v pkill)\""]));
        let fault = Refusal::Fault("not in the sandbox: pkill".to_string());
        assert_eq!(scan_run(&docker, 2001, &name, &mut keys, "the answer", Some(&base)), Err(fault));
        docker.remove(&name).unwrap();
    }
}
