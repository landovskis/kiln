//! Live check of the toolchain image every gate and station container runs. Needs Docker and the image, so it is
//! ignored by default: `cargo test -p kiln-runtime --test live_image -- --ignored`. It fails, not skips, without Docker.

use std::process::Command;

const IMAGE: &str = "kiln-toolchain:2";

fn image() -> String {
    std::env::var("KILN_TEST_IMAGE").unwrap_or_else(|_| IMAGE.to_string())
}

fn in_image(script: &str) -> (bool, String) {
    let out = Command::new("docker")
        .args(["run", "--rm", "--user", "2001", "--entrypoint", "sh", &image(), "-c", script])
        .output()
        .expect("docker must be installed to run this test");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[test]
#[ignore = "needs Docker and the built kiln-toolchain:2 image"]
fn the_toolchain_image_has_the_tools_and_no_database_server() {
    let tools = "rustc cargo rustdoc rustfmt cargo-clippy just wasm-bindgen cargo-mutants psql claude node npm npx git python3 curl pkill pgrep getent";
    let servers = "postgres pg_ctl initdb";
    let (ok, text) = in_image(&format!(
        "for t in {tools}; do command -v $t >/dev/null || echo \"missing: $t\"; done; \
         for t in {servers}; do ! command -v $t >/dev/null || echo \"present: $t\"; done; \
         rustdoc --version >/dev/null || echo 'rustdoc cannot start'; echo done"
    ));
    assert!(ok, "docker run failed: {text}");
    assert_eq!(text.trim(), "done", "image problems:\n{text}");
}
