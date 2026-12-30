//! The workbench's part of `kiln.toml`: what the server needs to find the store and the front end.

use std::path::PathBuf;

use serde::Deserialize;

/// The listener always binds this address; there is no key to change it.
pub const BIND_ADDRESS: [u8; 4] = [127, 0, 0, 1];

const DEFAULT_STALE_AFTER_SECS: i64 = 1800;

/// `db_path` of the file's top level, which `kiln-runtime` reads too, and the `[workbench]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub db_path: PathBuf,
    pub port: u16,
    pub static_dir: PathBuf,
    pub hidden_token_file: Option<PathBuf>,
    pub stale_after_secs: i64,
}

/// The whole file; every other top-level key is `kiln-runtime`'s and is ignored here.
#[derive(Deserialize)]
struct File {
    db_path: PathBuf,
    workbench: Option<Section>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    port: u16,
    static_dir: PathBuf,
    hidden_token_file: Option<PathBuf>,
    #[serde(default = "default_stale_after_secs")]
    stale_after_secs: i64,
}

fn default_stale_after_secs() -> i64 {
    DEFAULT_STALE_AFTER_SECS
}

impl Config {
    /// Parses and checks the text of `kiln.toml`; the error names the offending key, and a parse error shows its line.
    pub fn parse(text: &str) -> Result<Config, String> {
        let File { db_path, workbench } = toml::from_str(text).map_err(|e| e.to_string())?;
        let Some(Section { port, static_dir, hidden_token_file, stale_after_secs }) = workbench else {
            return Err("kiln.toml has no [workbench] table: put port and static_dir there".to_string());
        };
        if port == 0 {
            return Err("port must not be 0".to_string());
        }
        Ok(Config { db_path, port, static_dir, hidden_token_file, stale_after_secs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = "db_path = \"/d\"\n[workbench]\nport = 8788\nstatic_dir = \"/s\"\n";

    #[test]
    fn reads_its_table_and_ignores_the_runtime() {
        let c = Config::parse(&format!("{MINIMAL}\n[daemon]\nanything = 1\n[[products]]\nname = \"A\"\n")).unwrap();
        assert_eq!((c.db_path, c.port, c.stale_after_secs), (PathBuf::from("/d"), 8788, 1800));
        assert_eq!(c.static_dir, PathBuf::from("/s"));
        assert_eq!(c.hidden_token_file, None);
    }

    #[test]
    fn the_optional_keys_are_read() {
        let c = Config::parse(&format!("{MINIMAL}hidden_token_file = \"/etc/kiln/hidden-token\"\nstale_after_secs = 600\n")).unwrap();
        assert_eq!((c.hidden_token_file, c.stale_after_secs), (Some(PathBuf::from("/etc/kiln/hidden-token")), 600));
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
    fn an_unknown_key_of_the_table_is_refused() {
        for key in ["bind = \"0.0.0.0\"", "repo = \"o/r\"", "nope = 1"] {
            let err = Config::parse(&format!("{MINIMAL}{key}\n")).unwrap_err();
            assert!(err.contains(key.split(' ').next().unwrap()), "{err}");
        }
    }

    #[test]
    fn the_old_flat_file_says_where_the_keys_go() {
        let err = Config::parse("db_path = \"/d\"\nport = 8788\nstatic_dir = \"/s\"\n").unwrap_err();
        assert!(err.contains("[workbench]"), "{err}");
    }

    #[test]
    fn a_parse_error_points_at_its_line() {
        for bad in ["nope = 1", "port = "] {
            let err = Config::parse(&format!("{MINIMAL}{bad}\n")).unwrap_err();
            assert!(err.contains("line 5"), "{bad}: {err}");
        }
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
}
