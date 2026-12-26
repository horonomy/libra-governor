//! HORO-3139 LG01-T03 (e2e half): the REAL `libra-governor daemon run`
//! reads `config.json` from the state directory. A rejected file must be
//! logged and must not stop the daemon from serving, which is the wiring
//! `daemon_cmd::run` owns and the `config_file` unit tests cannot reach.
//!
//! Evidence class: TestOwnedLive (real daemon process, no real host).

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_rejected_config_json_is_logged_and_the_daemon_still_serves() {
    // Private parent: the state dir must not sit under a group/other-writable dir.
    let parent = tempfile::tempdir().unwrap();
    std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = tempfile::tempdir().unwrap();
    let state = parent.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        state.join("config.json"),
        r#"{"policy": {"preset": "no-such-preset"}}"#,
    )
    .unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_libra-governor"))
        .args(["daemon", "run"])
        .env("LIBRA_GOVERNOR_STATE_DIR", &state)
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    let log = state.join("daemon.log");
    let socket = state.join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    let outcome = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("config.json rejected") && socket.exists() {
            break Ok(text);
        }
        if Instant::now() >= deadline {
            break Err(text);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = daemon.kill();
    let _ = daemon.wait();

    let text = outcome.unwrap_or_else(|log| {
        panic!("daemon never logged the rejection and bound its socket; log: {log}")
    });
    assert!(
        text.contains("falling back to default policy"),
        "the log must say what the daemon runs with instead: {text}"
    );
}
