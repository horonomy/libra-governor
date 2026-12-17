//! `libra-governor sync ...` end to end against an isolated state directory.
//! No network: nothing here sends anything (delivery belongs to the daemon),
//! and the endpoint is never contacted. The credential used is a test value;
//! the tests still assert it is never printed.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const TOKEN: &str = "tok-test-9f8e7d6c5b4a";
const ENDPOINT: &str = "https://sync.example.test/private/base";
const INSTALLATION: &str = "5b1c2d3e-4f50-4a61-8b72-93a4b5c6d7e8";

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn sync(state: &Path, args: &[&str], stdin: Option<&str>) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_libra-governor"))
        .arg("sync")
        .args(args)
        .env("LIBRA_GOVERNOR_STATE_DIR", state)
        .env("HOME", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra-governor");
    {
        let mut pipe = child.stdin.take().expect("stdin");
        if let Some(text) = stdin {
            // A refusal (the cases under test) can exit before reading stdin, so the write may
            // hit a closed pipe; that is the expected race, any other write error is real.
            match pipe.write_all(text.as_bytes()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => panic!("write stdin: {e}"),
            }
        }
    }
    let out = child.wait_with_output().expect("wait");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn enroll(state: &Path) -> Run {
    sync(
        state,
        &[
            "enroll",
            "--endpoint",
            ENDPOINT,
            "--installation-id",
            INSTALLATION,
            "--credential-stdin",
        ],
        Some(&format!("{TOKEN}\n")),
    )
}

fn status_json(state: &Path) -> serde_json::Value {
    let r = sync(state, &["status", "--json"], None);
    assert_eq!(r.code, 0, "{}", r.stderr);
    serde_json::from_str(&r.stdout).expect("status json")
}

fn digest(state: &Path) -> String {
    let r = sync(state, &["preview", "--json"], None);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    v["field_set_digest"].as_str().unwrap().to_string()
}

fn assert_no_token(r: &Run) {
    assert!(!r.stdout.contains(TOKEN), "token on stdout");
    assert!(!r.stderr.contains(TOKEN), "token on stderr");
}

#[test]
fn a_fresh_install_reports_not_enrolled_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let v = status_json(&state);
    assert_eq!(v["sync_state"], "not_enrolled");
    assert_eq!(v["outbox_pending"], 0);
    assert_eq!(v["credential_present"], false);
    assert!(v["approved_field_set_digest"].is_null());
    assert!(
        !state.exists(),
        "status must not create the state directory"
    );
    let p = sync(&state, &["preview", "--json"], None);
    assert_eq!(p.code, 0);
    assert!(!state.exists());
}

#[test]
fn help_never_touches_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    for args in [
        &["--help"][..],
        &["enroll", "--help"],
        &["approve", "--help"],
        &["disable", "--help"],
    ] {
        let r = sync(&state, args, None);
        assert_eq!(r.code, 0, "{args:?}");
        assert!(r.stdout.contains("Metadata sync is OFF by default"));
    }
    assert!(!state.exists());
}

#[test]
fn the_full_lifecycle_never_prints_the_credential_and_never_queues_before_approval() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");

    let e = enroll(&state);
    assert_eq!(e.code, 0, "{}", e.stderr);
    assert_no_token(&e);
    let cred = state.join("sync").join("credential");
    assert_eq!(
        std::fs::metadata(&cred).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(state.join("sync"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let st = status_json(&state);
    assert_eq!(st["sync_state"], "enrolled_unapproved");
    assert_eq!(st["credential_present"], true);
    assert_eq!(st["endpoint_host"], "sync.example.test");
    assert_eq!(st["outbox_pending"], 0);
    // Host only: the path is not shown, nor any secret.
    let text = st.to_string();
    assert!(!text.contains("private/base") && !text.contains(TOKEN));
    assert!(!text.to_lowercase().contains("salt"));

    // Approve needs the exact digest of this build.
    let wrong = sync(&state, &["approve", "--expect", &"0".repeat(64)], None);
    assert_eq!(wrong.code, 1);
    assert_eq!(status_json(&state)["sync_state"], "enrolled_unapproved");
    let d = digest(&state);
    let ok = sync(&state, &["approve", "--expect", &d], None);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    let st = status_json(&state);
    assert_eq!(st["sync_state"], "active");
    assert_eq!(st["approved_field_set_digest"], d);
    assert_eq!(st["outbox_pending"], 0, "approval never uploads history");

    // Preview lists the field names and no record content.
    let p = sync(&state, &["preview", "--json"], None);
    let pv: serde_json::Value = serde_json::from_str(&p.stdout).unwrap();
    assert_eq!(pv["records"], serde_json::json!([]));
    assert!(pv["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "task_id"));
    for banned in ["prompt", "path", "repository", "branch", "hostname"] {
        assert!(!pv["fields"].as_array().unwrap().iter().any(|f| f == banned));
    }

    assert_eq!(sync(&state, &["pause"], None).code, 0);
    assert_eq!(status_json(&state)["sync_state"], "paused_by_operator");
    assert_eq!(status_json(&state)["pause_reason"], "operator");
    assert_eq!(sync(&state, &["resume"], None).code, 0);
    assert_eq!(status_json(&state)["sync_state"], "active");

    // Disable needs --yes, then clears state and removes the credential.
    assert_eq!(sync(&state, &["disable"], None).code, 2);
    assert!(cred.exists());
    let off = sync(&state, &["disable", "--yes"], None);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert!(!cred.exists());
    let st = status_json(&state);
    assert_eq!(st["sync_state"], "disabled");
    assert!(st["approved_field_set_digest"].is_null());
    assert_eq!(st["credential_present"], false);
}

#[test]
fn enrolling_twice_is_refused_and_keeps_the_first_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert_eq!(enroll(&state).code, 0);
    let cred = state.join("sync").join("credential");
    let before = std::fs::read_to_string(&cred).unwrap();
    let second = sync(
        &state,
        &[
            "enroll",
            "--endpoint",
            ENDPOINT,
            "--installation-id",
            INSTALLATION,
            "--credential-stdin",
        ],
        Some("tok-second-credential\n"),
    );
    assert_eq!(second.code, 1);
    assert_eq!(std::fs::read_to_string(&cred).unwrap(), before);
}

#[test]
fn enrol_refusals_store_no_credential_and_never_echo_the_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let base = [
        "enroll",
        "--endpoint",
        ENDPOINT,
        "--installation-id",
        INSTALLATION,
    ];
    let with = |extra: &[&str]| -> Vec<String> {
        base.iter()
            .chain(extra.iter())
            .map(|s| (*s).to_string())
            .collect()
    };
    let run = |args: Vec<String>, stdin: &str| {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        sync(&state, &refs, Some(stdin))
    };
    // The credential must come from stdin: the flag is mandatory.
    let r = run(with(&[]), &format!("{TOKEN}\n"));
    assert_eq!(r.code, 2);
    assert_no_token(&r);
    // Private network needs the explicit confirmation.
    let r = run(
        with(&["--credential-stdin", "--allow-private-network"]),
        &format!("{TOKEN}\n"),
    );
    assert_eq!(r.code, 2);
    assert_no_token(&r);
    // An unacceptable endpoint (plain http to a public host) is refused.
    let r = sync(
        &state,
        &[
            "enroll",
            "--endpoint",
            "http://sync.example.test",
            "--installation-id",
            INSTALLATION,
            "--credential-stdin",
        ],
        Some(&format!("{TOKEN}\n")),
    );
    assert_eq!(r.code, 1);
    assert_no_token(&r);
    assert!(!r.stderr.contains("http://sync.example.test"));
    // An over-long credential is refused without being echoed.
    let long = "x".repeat(2000);
    let r = run(with(&["--credential-stdin"]), &long);
    assert_eq!(r.code, 1);
    assert!(!r.stderr.contains("xxxxxxxx"));
    // No refusal stored a credential or enrolled anything. (The http refusal
    // comes from the ledger, so the state directory itself may exist by now.)
    assert!(!state.join("sync").join("credential").exists());
    assert_eq!(status_json(&state)["sync_state"], "not_enrolled");
}

#[test]
fn an_invalid_credential_is_refused_before_any_state_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let too_long = "x".repeat(513);
    for bad in ["has an inner space", too_long.as_str(), "caf\u{e9}"] {
        let r = sync(
            &state,
            &[
                "enroll",
                "--endpoint",
                ENDPOINT,
                "--installation-id",
                INSTALLATION,
                "--credential-stdin",
            ],
            Some(bad),
        );
        assert_eq!(r.code, 1, "{bad:?}");
        assert!(!r.stderr.contains("inner space") && !r.stderr.contains("xxxxxxxx"));
    }
    assert!(
        !state.exists(),
        "no ledger or state directory may be created"
    );
}

#[test]
fn transitions_before_enrolment_fail_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    for args in [&["pause"][..], &["resume"]] {
        let r = sync(&state, args, None);
        assert_eq!(r.code, 1, "{args:?}");
    }
    let r = sync(&state, &["approve", "--expect", &"a".repeat(64)], None);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("not enrolled"), "{}", r.stderr);
    // None of them creates a ledger or state directory on a fresh install.
    assert!(!state.exists());
    // Disable is idempotent: nothing to clear, nothing created.
    let r = sync(&state, &["disable", "--yes"], None);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(!state.exists());
}

#[test]
fn approve_passes_the_ledgers_own_refusal_through_and_warns_without_a_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert_eq!(enroll(&state).code, 0);
    // A wrong digest is refused with the ledger's message, not a blanket one.
    let wrong = sync(&state, &["approve", "--expect", &"0".repeat(64)], None);
    assert_eq!(wrong.code, 1);
    assert!(
        !wrong.stderr.contains("or sync is not enrolled"),
        "{}",
        wrong.stderr
    );
    // With the credential file gone, approval still succeeds but warns.
    std::fs::remove_file(state.join("sync").join("credential")).unwrap();
    let d = digest(&state);
    let ok = sync(&state, &["approve", "--expect", &d], None);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(ok.stderr.contains("warning"), "{}", ok.stderr);
    assert_eq!(status_json(&state)["sync_state"], "active");
}

#[test]
fn disable_that_cannot_remove_the_credential_keeps_the_enrolment() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert_eq!(enroll(&state).code, 0);
    let cred = state.join("sync").join("credential");
    // Replace the file with a non-empty directory: remove_file fails on it.
    std::fs::remove_file(&cred).unwrap();
    std::fs::create_dir_all(cred.join("blocker")).unwrap();
    let r = sync(&state, &["disable", "--yes"], None);
    assert_eq!(r.code, 1);
    assert!(!r.stdout.contains("sync disabled"), "{}", r.stdout);
    assert_eq!(status_json(&state)["sync_state"], "enrolled_unapproved");
}

#[test]
fn bad_arguments_are_usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    for args in [
        &[] as &[&str],
        &["frobnicate"],
        &["status", "--nope"],
        &["preview"],
        &["approve"],
        &["pause", "extra"],
    ] {
        let r = sync(&state, args, None);
        assert_eq!(r.code, 2, "{args:?}");
    }
}

// ---- operator CA bundle (`--ca-file`, ADR-0028 D11) ----

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../sync-client/tests/fixtures")
        .join(name);
    std::fs::read(path).expect("TEST-ONLY CA fixture")
}

fn enroll_with_ca(state: &Path, ca: &Path) -> Run {
    sync(
        state,
        &[
            "enroll",
            "--endpoint",
            ENDPOINT,
            "--installation-id",
            INSTALLATION,
            "--credential-stdin",
            "--ca-file",
            ca.to_str().unwrap(),
        ],
        Some(&format!("{TOKEN}\n")),
    )
}

#[test]
fn a_ca_bundle_is_stored_privately_shown_by_fingerprint_and_removed_by_disable() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let bundle = dir.path().join("bundle.pem");
    std::fs::write(
        &bundle,
        [fixture("test-ca-a.pem"), fixture("test-ca-b.pem")].concat(),
    )
    .unwrap();

    let e = enroll_with_ca(&state, &bundle);
    assert_eq!(e.code, 0, "{}", e.stderr);
    assert_no_token(&e);
    assert!(!e.stdout.contains("BEGIN CERTIFICATE"));
    let ca = state.join("sync").join("ca.pem");
    assert_eq!(
        std::fs::metadata(&ca).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let st = status_json(&state);
    assert_eq!(st["ca_pinned"], true);
    let fingerprints = st["ca_fingerprints"].as_array().unwrap();
    assert_eq!(fingerprints.len(), 2);
    for f in fingerprints {
        let f = f.as_str().unwrap();
        assert!(
            f.len() == 64 && f.bytes().all(|b| b.is_ascii_hexdigit()),
            "{f}"
        );
    }
    assert!(!st.to_string().contains("CERTIFICATE"));
    // The text form and the preview carry the same facts, never the PEM.
    let text = sync(&state, &["status"], None);
    assert!(
        text.stdout.contains("extra CA pinned:   true"),
        "{}",
        text.stdout
    );
    assert!(!text.stdout.contains("BEGIN"));
    let preview = sync(&state, &["preview", "--json"], None);
    let pv: serde_json::Value = serde_json::from_str(&preview.stdout).unwrap();
    assert_eq!(pv["ca_pinned"], true);
    assert_eq!(pv["ca_fingerprints"], st["ca_fingerprints"]);

    let off = sync(&state, &["disable", "--yes"], None);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert!(!ca.exists());
    let st = status_json(&state);
    assert_eq!(st["ca_pinned"], false);
    assert_eq!(st["ca_fingerprints"], serde_json::json!([]));
}

#[test]
fn enrolling_without_a_ca_file_pins_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert_eq!(status_json(&state)["ca_pinned"], false);
    assert_eq!(enroll(&state).code, 0);
    let st = status_json(&state);
    assert_eq!(st["ca_pinned"], false);
    assert!(!state.join("sync").join("ca.pem").exists());
}

#[test]
fn an_unacceptable_ca_file_is_refused_before_any_state_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let good = dir.path().join("good.pem");
    std::fs::write(&good, fixture("test-ca-a.pem")).unwrap();

    // A private-key labelled block, assembled here so no key marker is spelled
    // out in the repository; the body is not a key.
    let marker = format!("{} KEY", "PRIVATE");
    let key = format!("-----BEGIN {marker}-----\nAAAA\n-----END {marker}-----\n");
    let mut cases: Vec<(&str, std::path::PathBuf)> = Vec::new();
    for (name, bytes) in [
        ("key", key.clone().into_bytes()),
        (
            "certificate then key",
            [fixture("test-ca-a.pem"), key.into_bytes()].concat(),
        ),
        ("empty", Vec::new()),
        ("garbage", b"not a certificate".to_vec()),
        ("oversize", vec![b'x'; 64 * 1024 + 1]),
    ] {
        let path = dir.path().join(format!("{}.pem", name.replace(' ', "-")));
        std::fs::write(&path, bytes).unwrap();
        cases.push((name, path));
    }
    let link = dir.path().join("link.pem");
    std::os::unix::fs::symlink(&good, &link).unwrap();
    cases.push(("symlink", link));
    cases.push(("directory", dir.path().to_path_buf()));
    cases.push(("missing", dir.path().join("missing.pem")));

    for (name, path) in cases {
        let r = enroll_with_ca(&state, &path);
        assert_eq!(r.code, 1, "{name}: {}", r.stderr);
        assert_no_token(&r);
        assert!(!r.stderr.contains("AAAA"), "{name}");
        assert!(!state.exists(), "{name}: no state may be created");
    }
}
