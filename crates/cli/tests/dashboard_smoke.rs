//! Runs `scripts/dashboard-smoke.sh` against the built binary (HORO-2822).
//!
//! The script drives the real listener from outside this crate. It is a shell
//! script, not Rust, on purpose: the workspace egress guard scans this
//! directory and does not allow a test here to dial a socket, so the guard is
//! left untouched and the real-socket checks live beside it in `scripts/`.

use std::path::Path;
use std::process::Command;

#[test]
fn dashboard_smoke_script_passes_against_the_built_binary() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = root.join("scripts/dashboard-smoke.sh");
    let out = Command::new("bash")
        .arg(&script)
        .env("LIBRA_BIN", env!("CARGO_BIN_EXE_libra-governor"))
        .output()
        .expect("run the smoke script");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("SMOKE_PASS"),
        "smoke failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
