//! The `kiln-workbench` program: serves the Kiln workbench.

/// Trunk builds every target of the package for wasm32; there is no program to run there, only the page.
#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    native::main()
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::{SystemTime, UNIX_EPOCH};

    use kiln_workbench::command::config::Config;
    use kiln_workbench::command::{bind_addr, build_app, handler};
    use kiln_workbench::server::serve::serve;

    const USAGE: &str = "usage: kiln-workbench --config <kiln-workbench.toml>";

    pub fn main() -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let [flag, file] = args.as_slice() else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        };
        if flag != "--config" {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        match run(PathBuf::from(file)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("kiln-workbench: {message}");
                ExitCode::FAILURE
            }
        }
    }

    fn run(file: PathBuf) -> Result<(), String> {
        let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {}", file.display(), e.kind()))?;
        let config = Config::parse(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        let now = Box::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0));
        let app = build_app(&config, now)?;
        let addr = bind_addr(&config);
        eprintln!("kiln-workbench listening on http://{}:{}/", addr.ip(), addr.port());
        serve(addr, handler(app, config.static_dir)).map_err(|e| e.to_string())
    }
}
