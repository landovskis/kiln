//! Where a station's prompt is read from.

use std::io::ErrorKind;
use std::path::Path;

/// The prompt `<name>.md`: the factory folder's own `agents/` file, or without one the shared folder's. A file that is
/// there and cannot be read is an error, never a reason to read the shared one.
pub(crate) fn read_prompt(factory_dir: &Path, agents_dir: Option<&Path>, name: &str) -> Result<String, String> {
    let file = format!("{name}.md");
    let own = factory_dir.join("agents").join(&file);
    match std::fs::read_to_string(&own) {
        Ok(text) => Ok(text),
        Err(e) => match agents_dir {
            Some(shared) if e.kind() == ErrorKind::NotFound => {
                let shared = shared.join(&file);
                std::fs::read_to_string(&shared).map_err(|e| format!("{} cannot be read: {e} (there is no {} either)", shared.display(), own.display()))
            }
            None if e.kind() == ErrorKind::NotFound => Err(format!("{} cannot be read: {e} (agents_dir is not set)", own.display())),
            _ => Err(format!("{} cannot be read: {e}", own.display())),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn folders() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (factory, shared) = (tmp.path().join("factory"), tmp.path().join("shared"));
        fs::create_dir_all(factory.join("agents")).unwrap();
        fs::create_dir_all(&shared).unwrap();
        (tmp, factory, shared)
    }

    #[test]
    fn the_shared_prompt_is_read_until_the_factory_folder_has_its_own() {
        let (_tmp, factory, shared) = folders();
        fs::write(shared.join("triage.md"), "shared").unwrap();
        assert_eq!(read_prompt(&factory, Some(&shared), "triage").unwrap(), "shared");
        fs::write(factory.join("agents/triage.md"), "own").unwrap();
        assert_eq!(read_prompt(&factory, Some(&shared), "triage").unwrap(), "own");
    }

    #[test]
    fn an_override_that_cannot_be_read_is_an_error_not_the_shared_prompt() {
        let (_tmp, factory, shared) = folders();
        fs::write(shared.join("triage.md"), "shared").unwrap();
        fs::write(factory.join("agents/triage.md"), [0xff, 0xfe]).unwrap();
        let e = read_prompt(&factory, Some(&shared), "triage").unwrap_err();
        assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
        fs::remove_file(factory.join("agents/triage.md")).unwrap();
        fs::create_dir(factory.join("agents/triage.md")).unwrap();
        assert!(read_prompt(&factory, Some(&shared), "triage").is_err());
    }

    #[test]
    fn a_prompt_in_neither_folder_names_both_paths() {
        let (_tmp, factory, shared) = folders();
        let e = read_prompt(&factory, Some(&shared), "triage").unwrap_err();
        assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
        assert!(e.contains(&shared.join("triage.md").display().to_string()), "{e}");
    }

    #[test]
    fn without_agents_dir_only_the_factory_folder_is_read() {
        let (_tmp, factory, shared) = folders();
        fs::write(shared.join("triage.md"), "shared").unwrap();
        let e = read_prompt(&factory, None, "triage").unwrap_err();
        assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
        assert!(e.contains("agents_dir is not set"), "{e}");
    }
}
