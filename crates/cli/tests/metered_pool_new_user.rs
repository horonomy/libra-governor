//! HORO-3133 LG02-T05, the part that can be asserted today: what a brand-new
//! user sees when they follow `--help` into `metered-pool`.
//!
//! No production feed creates a metered pool (ADR-0023, enforced by
//! `crates/daemon/tests/metered_pool_no_production_feed.rs`), so on an empty
//! state directory every request is refused. Without a marker that looks
//! like a user mistake. These tests pin that the help and the refusal both say
//! the feature is not open yet, and that stdout stays the one-JSON-line
//! contract scripts rely on.
//!
//! The other half of T05 (a CLI-only create/reserve/settle/status journey once
//! the feature opens) cannot be written until a way to create a pool exists.

use std::process::{Command, Output, Stdio};

mod support;

const MARKER: &str = "not open yet";

fn run(state: &support::DaemonState, home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_libra-governor"))
        .args(args)
        .env("LIBRA_GOVERNOR_STATE_DIR", state.path())
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .expect("spawn libra-governor")
}

fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_lowercase()
}

#[test]
fn a_new_user_is_told_the_metered_pool_is_not_open_yet() {
    let state = support::DaemonState::new();
    let home = tempfile::tempdir().expect("home");

    // The top-level help that lists the command carries the marker.
    let help = run(&state, home.path(), &["--help"]);
    assert!(
        text(&help).contains(MARKER),
        "top-level help must mark metered-pool as not open yet"
    );

    // So does the command's own usage.
    let usage = run(&state, home.path(), &["metered-pool"]);
    assert_eq!(
        usage.status.code(),
        Some(2),
        "no subcommand is a usage error"
    );
    assert!(
        text(&usage).contains(MARKER),
        "metered-pool usage must say it is not open yet: {}",
        text(&usage)
    );

    // Following the help on an empty state dir: reserve is refused (exit 3),
    // stdout is still exactly one JSON line, and stderr explains why.
    let reserve = run(
        &state,
        home.path(),
        &[
            "metered-pool",
            "reserve",
            "--owner",
            "me",
            "--pool",
            "p",
            "--unit",
            "usd_cents",
            "--amount",
            "100",
            "--session",
            "s1",
            "--key",
            "k1",
        ],
    );
    assert_eq!(reserve.status.code(), Some(3), "{}", text(&reserve));
    let stdout = String::from_utf8_lossy(&reserve.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "stdout must stay one JSON line: {stdout}"
    );
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(outcome["outcome"], "refused");
    assert!(
        String::from_utf8_lossy(&reserve.stderr)
            .to_lowercase()
            .contains(MARKER),
        "a refusal must say the feature is not open yet on stderr: {}",
        String::from_utf8_lossy(&reserve.stderr)
    );

    // status (the daemon is up now) behaves the same way.
    let status = run(
        &state,
        home.path(),
        &["metered-pool", "status", "--owner", "me", "--pool", "p"],
    );
    assert_eq!(status.status.code(), Some(3), "{}", text(&status));
    assert!(
        String::from_utf8_lossy(&status.stderr)
            .to_lowercase()
            .contains(MARKER),
        "status refusal must say not open yet: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}
