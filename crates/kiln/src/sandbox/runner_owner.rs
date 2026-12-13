//! What the product owner leaves in its sandbox and what comes out of it. The scratch folder is made before the model runs (owned by
//! its user, mode 0700). When the model has answered and `runner_scan` has killed its processes and scanned its answer, root scans
//! the folder for the credential's values too, lists the regular files directly in it (a link, a subfolder or a device is never
//! followed or read), and reads out the plain `.png` ones, each within a size cap and with the picture's magic bytes. Nothing else
//! leaves: the host gets bytes as data and never runs them.

use std::time::Duration;

use crate::gates::sandbox::{MAX_FILE, MAX_TOTAL};
use crate::sandbox::runner_scan::{LIST_AFTER_PATH, LIST_PATH};
use crate::sandbox::{ExecUser, Sandbox, SandboxError};

/// The most pictures one judgment may return.
pub(crate) const MAX_FILES: usize = 40;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// Why the outputs were not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refused {
    Interrupted,
    /// A fixed phrase of where it stopped: never what was found.
    At(&'static str),
}

/// A folder name the sandbox can be given: absolute below `/tmp/`, plain characters, no `.` or `..` segment.
pub(crate) fn valid_dir(dir: &str) -> bool {
    let Some(rest) = dir.strip_prefix("/tmp/") else {
        return false;
    };
    dir.len() <= 100
        && !rest.is_empty()
        && rest.split('/').all(|seg| !matches!(seg, "" | "." | ".."))
        && dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

fn root(
    sandbox: &dyn Sandbox,
    name: &str,
    argv: &[&str],
    at: &'static str,
) -> Result<crate::sandbox::ExecOutput, Refused> {
    let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
    match sandbox.exec(name, ExecUser::Root, &[], None, &argv, STEP_TIMEOUT) {
        Ok(output) => Ok(output),
        Err(SandboxError::Interrupted) => Err(Refused::Interrupted),
        Err(_) => Err(Refused::At(at)),
    }
}

/// Makes the scratch folder, before the model runs: new, empty, owned by the model's user, closed to others.
pub(crate) fn make_dir(
    sandbox: &dyn Sandbox,
    name: &str,
    uid: u32,
    dir: &str,
) -> Result<(), Refused> {
    if !valid_dir(dir) {
        return Err(Refused::At("scratch folder name"));
    }
    let owner = format!("{uid}:{uid}");
    // `mkdir` without `-p`: a folder that is there already is not fresh.
    for (argv, at) in [
        (vec!["mkdir", "-m", "0700", "--", dir], "scratch folder"),
        (
            vec!["chown", "-h", &owner, "--", dir],
            "scratch folder owner",
        ),
    ] {
        if root(sandbox, name, &argv, at)?.status != 0 {
            return Err(Refused::At(at));
        }
    }
    Ok(())
}

/// An output's name: letters, digits, `-` and `.` only, ending `.png` (a picture) or `.cjs` (a script), starting with a letter or a
/// digit, no `..`.
pub(crate) fn plain_output(name: &str) -> bool {
    name.len() <= 64
        && [".png", ".cjs"].iter().any(|ext| {
            name.strip_suffix(ext).is_some_and(|stem| {
                stem.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && stem
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            })
        })
        && !name.contains("..")
}

/// The credential scan of the folder (after `runner_scan::scan_run` killed the model's processes and made the lists): any value
/// found, or a scan that could not run, refuses.
pub(crate) fn scan_dir(sandbox: &dyn Sandbox, name: &str, dir: &str) -> Result<(), Refused> {
    // grep: 0 a value was found, 1 none, anything else the scan itself failed. Only a clean 1 passes. `-r` follows no link below the folder.
    match root(
        sandbox,
        name,
        &[
            "grep",
            "-raFq",
            "-f",
            LIST_PATH,
            "-f",
            LIST_AFTER_PATH,
            "--",
            dir,
        ],
        "outputs",
    )?
    .status
    {
        1 => Ok(()),
        _ => Err(Refused::At("outputs")),
    }
}

/// The pictures of the folder, read out: only regular files directly in it with a plain `.png` name, others are left where they are.
pub(crate) fn take(
    sandbox: &dyn Sandbox,
    name: &str,
    dir: &str,
) -> Result<Vec<(String, Vec<u8>)>, Refused> {
    if !valid_dir(dir) {
        return Err(Refused::At("scratch folder name"));
    }
    scan_dir(sandbox, name, dir)?;
    let listed = root(
        sandbox,
        name,
        &[
            "find",
            dir,
            "-mindepth",
            "1",
            "-maxdepth",
            "1",
            "-type",
            "f",
        ],
        "listing",
    )?;
    if listed.status != 0 {
        return Err(Refused::At("listing"));
    }
    let prefix = format!("{dir}/");
    let mut names: Vec<&str> = listed
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix(prefix.as_str()))
        .filter(|n| plain_output(n))
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.len() > MAX_FILES {
        return Err(Refused::At("too many files"));
    }
    let (mut files, mut total) = (Vec::new(), 0u64);
    for file in names {
        let bytes = match sandbox.get_file(name, &format!("{prefix}{file}"), MAX_FILE) {
            Ok(bytes) => bytes,
            Err(SandboxError::Interrupted) => return Err(Refused::Interrupted),
            Err(_) => return Err(Refused::At("reading a file")),
        };
        total += bytes.len() as u64;
        if (file.ends_with(".png") && !bytes.starts_with(&PNG_MAGIC)) || total > MAX_TOTAL {
            return Err(Refused::At("a file that is not a picture within the caps"));
        }
        files.push((file.to_string(), bytes));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use kiln_core::accept_verdict::OWNER_SCHEMA;
    use kiln_core::provider::{Outcome, Station};

    use crate::config::GateSandboxConfig;
    use crate::sandbox::runner::{StationJob, StationRun, run_station};
    use crate::sandbox::runner_provision::{Provisioning, Role};
    use crate::sandbox::runner_testkit::{
        Call, Fake, NONE, WORKSPACE, cfg, done, job as base_job, key, new_store, reason, stream,
    };

    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const DIR: &str = "/tmp/owner-1";

    fn png(tail: &[u8]) -> Vec<u8> {
        [&PNG_MAGIC[..], tail].concat()
    }

    /// The reply text as a model would write it: its own spacing and key order.
    fn reply_text() -> String {
        format!(
            "{{ \"reason\":  \"the app did not start\",\n  \"verdict\": \"cannot-judge\", \"head\": \"{HEAD}\" }}"
        )
    }

    fn fake() -> Fake {
        let structured = format!(
            r#"{{"verdict":"cannot-judge","head":"{HEAD}","reason":"the app did not start"}}"#
        );
        let mut fake = Fake::answering(done(stream(&structured, "[]", false, &reply_text())));
        fake.find_stdout = format!(
            "{DIR}/b.png\n{DIR}/a.png\n{DIR}/notes.txt\n{DIR}/.hidden.png\n{DIR}/drive.cjs\n"
        );
        fake.files = vec![
            (format!("{DIR}/a.png"), png(b"a")),
            (format!("{DIR}/b.png"), png(b"b")),
            (format!("{DIR}/drive.cjs"), b"run()".to_vec()),
        ];
        fake
    }

    fn judge(fake: &Fake) -> StationRun {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("provision.sh"), b"#!/bin/bash\n").unwrap();
        let gate = GateSandboxConfig {
            cpus: 4,
            memory: "8g".into(),
            red_timeout_min: 30,
            green_timeout_min: 30,
            app_timeout_min: 30,
            provision_script: tmp.path().join("provision.sh"),
            tiles_dir: "/srv/tiles".into(),
            registries: vec!["index.crates.io".into()],
            template: None,
        };
        let (_db, store) = new_store();
        let issue = key();
        let job = StationJob {
            station: Station::ProductOwner,
            schema: Some(OWNER_SCHEMA),
            workspace: Some(Path::new(WORKSPACE)),
            provision: Some(Role::App),
            provisioning: Some(Provisioning {
                gate: &gate,
                main: Path::new("/srv/main"),
                port: 20007,
                out_dir: Some(DIR),
            }),
            ..base_job(&issue, NONE)
        };
        run_station(fake, &store, &cfg(), &job, &|| 100)
    }

    fn argvs(fake: &Fake, user: ExecUser) -> Vec<String> {
        fake.calls()
            .into_iter()
            .filter_map(|c| {
                if let Call::Exec { user: u, argv, .. } = c {
                    (u == user).then(|| argv.join(" "))
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn the_scratch_folder_is_made_before_the_model_runs_and_its_pictures_come_back_as_data() {
        let fake = fake();
        let run = judge(&fake);
        assert_eq!(run.outcome, Outcome::Succeeded, "{run:?}");
        // Only the plain .png and .cjs files directly in the folder, by name, in order.
        assert_eq!(
            run.files,
            [
                ("a.png".to_string(), png(b"a")),
                ("b.png".to_string(), png(b"b")),
                ("drive.cjs".to_string(), b"run()".to_vec())
            ]
        );
        let root = argvs(&fake, ExecUser::Root);
        let at = |what: &str| {
            root.iter()
                .position(|a| a.starts_with(what))
                .unwrap_or_else(|| panic!("no {what}: {root:#?}"))
        };
        let calls = fake.calls();
        let claude = calls.iter().position(|c| matches!(c, Call::Exec { user: ExecUser::Uid(_), argv, .. } if argv[0] == "timeout")).expect("the model ran");
        let made = calls.iter().position(|c| matches!(c, Call::Exec { argv, .. } if argv[0] == "mkdir" && argv.contains(&DIR.to_string()))).expect("made");
        assert!(made < claude, "the folder is made before the model runs");
        assert_eq!(root[at("mkdir -m 0700")], format!("mkdir -m 0700 -- {DIR}"));
        assert_eq!(
            root[at("chown -h 2001:2001 --")],
            format!("chown -h 2001:2001 -- {DIR}")
        );
        // The folder is scanned for the credential and listed AFTER the model ran, and every file is read after both.
        let scan = calls.iter().rposition(|c| matches!(c, Call::Exec { argv, .. } if argv[0] == "grep" && argv.contains(&DIR.to_string()))).expect("scanned");
        let list = calls
            .iter()
            .position(
                |c| matches!(c, Call::Exec { argv, .. } if argv[0] == "find" && argv[1] == DIR),
            )
            .expect("listed");
        let first_get = calls
            .iter()
            .position(|c| matches!(c, Call::Get { .. }))
            .expect("read");
        assert!(
            claude < scan && scan < list && list < first_get,
            "{claude} {scan} {list} {first_get}"
        );
        // Only the two pictures were read, by their full path, within the cap.
        let gets: Vec<&Call> = calls
            .iter()
            .filter(|c| matches!(c, Call::Get { .. }))
            .collect();
        assert_eq!(gets.len(), 3, "{gets:?}");
        assert!(gets.iter().all(|g| matches!(g, Call::Get { src, max, .. } if src.starts_with("/tmp/owner-1/") && *max == MAX_FILE)));
        // The listing never follows a link or enters a folder.
        assert!(
            root.iter()
                .any(|a| a == &format!("find {DIR} -mindepth 1 -maxdepth 1 -type f")),
            "{root:#?}"
        );
    }

    #[test]
    fn the_reply_is_the_models_own_text_unedited() {
        let run = judge(&fake());
        assert_eq!(run.reply.as_deref(), Some(reply_text().as_str()));
        // Any other station keeps no reply.
        let (_db, store) = new_store();
        let issue = key();
        let plain = Fake::answering(done(stream(
            crate::sandbox::runner_testkit::VALID,
            "[]",
            false,
            "ok",
        )));
        let run = run_station(&plain, &store, &cfg(), &base_job(&issue, NONE), &|| 1);
        assert!(run.reply.is_none() && run.files.is_empty());
    }

    #[test]
    fn a_credential_in_the_outputs_refuses_the_whole_run() {
        let fake = fake();
        // The answer's scan finds nothing, the folder's finds a value.
        fake.grep_script.borrow_mut().extend([1, 0]);
        let run = judge(&fake);
        assert!(
            reason(&run).starts_with("REFUSED credential scan: the outputs"),
            "{}",
            reason(&run)
        );
        assert!(run.files.is_empty() && run.reply.is_none() && run.result.is_none());
        assert!(
            !fake.calls().iter().any(|c| matches!(c, Call::Get { .. })),
            "nothing was read out"
        );
        // A scan that cannot run refuses as well.
        let fake = fake_with_scan_error();
        assert!(reason(&judge(&fake)).starts_with("REFUSED credential scan: the outputs"));
    }

    fn fake_with_scan_error() -> Fake {
        let fake = fake();
        fake.grep_script.borrow_mut().extend([1, 2]);
        fake
    }

    #[test]
    fn a_file_that_is_not_a_picture_or_is_a_failed_read_refuses_the_run() {
        let mut fake = fake();
        fake.files[0].1 = b"<html>not a picture".to_vec();
        assert!(reason(&judge(&fake)).contains("not a picture"));
        let mut fake = self::fake();
        fake.bundle = Err(SandboxError::Failed("gone".into()));
        fake.files.clear();
        assert!(reason(&judge(&fake)).contains("reading a file"));
        let mut fake = self::fake();
        fake.find_stdout = (0..=MAX_FILES)
            .map(|i| format!("{DIR}/{i}.png\n"))
            .collect();
        assert!(reason(&judge(&fake)).contains("too many files"));
    }

    #[test]
    fn folder_and_picture_names() {
        assert!(valid_dir("/tmp/owner-1") && valid_dir("/tmp/a/b.c"));
        for bad in [
            "/tmp",
            "/tmp/",
            "/etc/x",
            "/tmp/../etc",
            "/tmp/a//b",
            "/tmp/a b",
            "tmp/x",
            "/tmp/a\nb",
        ] {
            assert!(!valid_dir(bad), "{bad}");
        }
        for ok in ["a.png", "1-shot.en.png", "drive.cjs"] {
            assert!(plain_output(ok), "{ok}");
        }
        for bad in [
            ".png",
            "-a.png",
            "a..png",
            "a b.png",
            "a.PNG",
            "a.jpg",
            "a.sh",
            "a/b.png",
            &format!("{}.png", "a".repeat(70)),
        ] {
            assert!(!plain_output(bad), "{bad}");
        }
    }
}
