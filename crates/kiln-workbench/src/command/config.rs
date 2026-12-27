//! `kiln-gui.toml`: what the GUI server needs to find the store, the front end and the projects.

use std::path::PathBuf;

use serde::Deserialize;

/// The listener always binds this address; there is no key to change it.
pub const BIND_ADDRESS: [u8; 4] = [127, 0, 0, 1];

const DEFAULT_STALE_AFTER_SECS: i64 = 1800;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub db_path: PathBuf,
    /// No longer used: the store says which repositories there are.
    pub repo: Option<String>,
    pub port: u16,
    pub static_dir: PathBuf,
    pub hidden_token_file: Option<PathBuf>,
    #[serde(default = "default_stale_after_secs")]
    pub stale_after_secs: i64,
    #[serde(default)]
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    /// The project's id in the tracker. `linear_project_id`, its old name, is still read.
    #[serde(alias = "linear_project_id")]
    pub tracker_project_id: String,
    #[serde(default)]
    pub paused: bool,
}

fn default_stale_after_secs() -> i64 {
    DEFAULT_STALE_AFTER_SECS
}

impl Config {
    /// Parses and checks the file's text; the error names the offending key.
    pub fn parse(text: &str) -> Result<Config, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.message().to_string())?;
        if config.port == 0 {
            return Err("port must not be 0".to_string());
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
db_path = "/var/lib/kiln/kiln.db"
repo = "o/r"
port = 8788
static_dir = "/srv/gui"
hidden_token_file = "/etc/kiln/hidden-token"
stale_after_secs = 600

[[projects]]
name = "cityloom"
linear_project_id = "p1"
paused = true

[[projects]]
name = "site"
tracker_project_id = "p2"
"#;

    const MINIMAL: &str = "db_path = \"/d\"\nrepo = \"o/r\"\nport = 8788\nstatic_dir = \"/s\"\n";

    #[test]
    fn every_key_is_read() {
        let c = Config::parse(FULL).unwrap();
        assert_eq!(c.db_path, PathBuf::from("/var/lib/kiln/kiln.db"));
        assert_eq!(c.repo.as_deref(), Some("o/r"));
        assert_eq!(c.port, 8788);
        assert_eq!(c.static_dir, PathBuf::from("/srv/gui"));
        assert_eq!(c.hidden_token_file, Some(PathBuf::from("/etc/kiln/hidden-token")));
        assert_eq!(c.stale_after_secs, 600);
        assert_eq!(c.projects.len(), 2);
        assert_eq!(c.projects[0], Project { name: "cityloom".into(), tracker_project_id: "p1".into(), paused: true });
        assert!(!c.projects[1].paused);
    }

    #[test]
    fn optional_keys_default() {
        let c = Config::parse(MINIMAL).unwrap();
        assert_eq!(c.stale_after_secs, 1800);
        assert_eq!(c.hidden_token_file, None);
        assert!(c.projects.is_empty());
    }

    #[test]
    fn a_missing_required_key_is_an_error_naming_it() {
        for key in ["db_path", "port", "static_dir"] {
            let text: String = MINIMAL.lines().filter(|l| !l.starts_with(key)).map(|l| format!("{l}\n")).collect();
            let err = Config::parse(&text).unwrap_err();
            assert!(err.contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn an_unknown_key_is_an_error() {
        let err = Config::parse(&format!("{MINIMAL}colour = \"red\"\n")).unwrap_err();
        assert!(err.contains("colour"), "{err}");
        let err = Config::parse(&format!("{MINIMAL}[[projects]]\nname = \"a\"\ntracker_project_id = \"b\"\nteam = \"c\"\n")).unwrap_err();
        assert!(err.contains("team"), "{err}");
        // heavy_builds is not a config key.
        assert!(Config::parse(&format!("{MINIMAL}heavy_builds = 2\n")).is_err());
    }

    #[test]
    fn the_old_project_id_name_is_still_read_but_not_beside_the_new_one() {
        let c = Config::parse(FULL).unwrap();
        assert_eq!((c.projects[0].tracker_project_id.as_str(), c.projects[1].tracker_project_id.as_str()), ("p1", "p2"));
        let both = format!("{MINIMAL}[[projects]]\nname = \"a\"\ntracker_project_id = \"b\"\nlinear_project_id = \"b\"\n");
        let err = Config::parse(&both).unwrap_err();
        assert!(err.contains("tracker_project_id"), "{err}");
    }

    #[test]
    fn there_is_no_way_to_configure_a_non_loopback_address() {
        for line in ["bind = \"0.0.0.0\"", "bind = \"0.0.0.0:8788\"", "host = \"0.0.0.0\"", "address = \"::\""] {
            let err = Config::parse(&format!("{MINIMAL}{line}\n")).unwrap_err();
            assert!(err.contains("unknown field"), "{line}: {err}");
        }
        assert_eq!(BIND_ADDRESS, [127, 0, 0, 1]);
    }

    #[test]
    fn port_zero_and_out_of_range_ports_are_refused() {
        assert!(Config::parse(&MINIMAL.replace("8788", "0")).unwrap_err().contains("port"));
        assert!(Config::parse(&MINIMAL.replace("8788", "70000")).is_err());
    }

    #[test]
    fn old_keys_still_load_and_are_named() {
        let base = "db_path = \"/x.db\"\nport = 1\nstatic_dir = \"/s\"\n";
        let new = Config::parse(base).unwrap();
        assert_eq!(crate::command::ignored_keys(&new), None);
        let old = Config::parse(&format!("{base}repo = \"o/r\"\n[[projects]]\nname = \"a\"\ntracker_project_id = \"p\"\n")).unwrap();
        let said = crate::command::ignored_keys(&old).unwrap();
        assert!(said.contains("repo") && said.contains("projects"), "{said}");
    }
}
