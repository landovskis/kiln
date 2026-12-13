//! The intake pass lock: one pass at a time. It is an OS `flock` on a file, so
//! the kernel frees it when the holder dies, `SIGKILL` included; nothing is
//! left behind to clean up.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The implement loop's lock sits beside the database, next to the intake and merge loops' own.
pub fn implement_lock_path(db_path: &Path) -> std::path::PathBuf {
    db_path.with_file_name("implement.lock")
}

/// The deploy loop's lock sits beside the database, next to the others.
pub fn deploy_lock_path(db_path: &Path) -> std::path::PathBuf {
    db_path.with_file_name("deploy.lock")
}

/// The daemon's lock sits beside the database: one daemon per database.
pub fn daemon_lock_path(db_path: &Path) -> std::path::PathBuf {
    db_path.with_file_name("daemon.lock")
}

/// Holds the lock while it lives; dropping it closes the file, which frees it.
pub struct PassLock {
    _file: File,
}

/// Takes the lock on `path`, creating the file (mode 0600) when it is missing.
/// `Ok(None)` means another process holds it, and only that: any other failure
/// (a missing directory, no permission) is an `Err`, never "someone else has it".
pub fn try_lock(path: &Path) -> Result<Option<PassLock>, String> {
    // std opens with O_CLOEXEC, so a child spawned during a pass (sbx, gh, git)
    // does not inherit the descriptor and cannot keep the lock after the pass dies.
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("the pass lock {} cannot be opened: {e}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(PassLock { _file: file }));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(format!(
            "the pass lock {} cannot be taken: {err}",
            path.display()
        ))
    }
}

/// For tests that take the lock again after it was dropped: whether it is free within two seconds.
///
/// A dropped lock is not always free at once. `flock` belongs to the open file description, and a thread of the
/// test process that forks to spawn a program (another test's `git`, `sh`, ...) hands the child a copy of every open
/// descriptor until its `exec` closes them (`O_CLOEXEC`). A lock dropped in that instant stays held by the child for
/// a moment, so a test that asserts "free" the instant after the drop fails now and then, whatever the code does.
#[cfg(test)]
pub fn is_free_soon(path: &Path) -> bool {
    for _ in 0..400 {
        if try_lock(path).unwrap().is_some() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    #[test]
    fn a_second_lock_on_the_same_file_is_none_while_the_first_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pass.lock");
        let first = try_lock(&path).unwrap();
        assert!(first.is_some());
        assert!(try_lock(&path).unwrap().is_none());
    }

    #[test]
    fn the_lock_is_free_after_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pass.lock");
        drop(try_lock(&path).unwrap().unwrap());
        assert!(is_free_soon(&path));
    }

    #[test]
    fn a_missing_directory_is_an_error_not_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let err = try_lock(&dir.path().join("nope").join("pass.lock"))
            .err()
            .unwrap();
        assert!(err.contains("cannot be opened"), "{err}");
        assert!(!dir.path().join("nope").exists());
    }

    #[test]
    fn the_lock_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pass.lock");
        let _lock = try_lock(&path).unwrap().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// Not a test of its own: the child the next test spawns. It takes the lock
    /// named by the environment, says so, and waits to be killed.
    #[test]
    fn lock_holder_child() {
        let Some(path) = std::env::var_os("KILN_TEST_LOCK_PATH") else {
            return;
        };
        let _lock = try_lock(Path::new(&path)).unwrap().unwrap();
        println!("LOCKED");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn a_killed_holder_frees_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pass.lock");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "shared::lock::tests::lock_holder_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("KILN_TEST_LOCK_PATH", &path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        // The harness prints its own "test … ... " prefix on the same line.
        while !lines
            .next()
            .expect("the holder ended before it locked")
            .unwrap()
            .ends_with("LOCKED")
        {}
        assert!(try_lock(&path).unwrap().is_none(), "the child holds it");
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
        child.wait().unwrap();
        assert!(try_lock(&path).unwrap().is_some(), "the kernel freed it");
    }

    #[test]
    fn the_implement_lock_sits_beside_the_database_and_is_not_another_loops() {
        let db = Path::new("/var/lib/kiln/kiln.db");
        assert_eq!(
            implement_lock_path(db),
            Path::new("/var/lib/kiln/implement.lock")
        );
        for other in ["intake.lock", "merge.lock"] {
            assert_ne!(implement_lock_path(db), db.with_file_name(other));
        }
    }

    #[test]
    fn the_deploy_lock_sits_beside_the_database_and_is_not_another_loops() {
        let db = Path::new("/var/lib/kiln/kiln.db");
        assert_eq!(deploy_lock_path(db), Path::new("/var/lib/kiln/deploy.lock"));
        for other in ["intake.lock", "merge.lock", "implement.lock"] {
            assert_ne!(deploy_lock_path(db), db.with_file_name(other));
        }
    }
}
