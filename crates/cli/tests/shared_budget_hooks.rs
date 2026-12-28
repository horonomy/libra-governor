//! HORO-2215 (S6): the Claude Code hook runtime of the local monthly shared
//! budget (ADR-0026), driven through the real compiled `libra-governor`
//! binary.
//!
//! Evidence class: **TestOwnedLive** -- real hook processes against either a
//! real `libra-governor daemon run` or, where an exact daemon answer or a
//! stall must be forced, an in-test daemon speaking the real wire protocol.
//! No real Claude Code host is involved.
//!
//! The behaviour matrix (see `agent/budget_gate.rs`):
//!
//! | hook | budget file | daemon | result |
//! |---|---|---|---|
//! | UserPromptSubmit | absent | any | unchanged (no extra connection) |
//! | UserPromptSubmit | present | allowed / not_configured | unchanged (+ warning line) |
//! | UserPromptSubmit | present | denied / refused / unreachable | `{"decision":"block","reason":..}` |
//! | PreToolUse | absent | any | empty, daemon never contacted |
//! | PreToolUse | present | exhausted / denied | PreToolUse deny JSON |
//! | PreToolUse | present | else, stall, down | empty (allow) |

use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libra_governor_domain::{ExecutorKind, SharedPoolReservationId};
use libra_governor_protocol::{
    wire, Request, RequestEnvelope, Response, ResponseEnvelope, SharedBudgetCheckState,
    SharedBudgetDenyReason, SharedBudgetOutcome, SharedBudgetRefusal, SharedBudgetRequest,
    SoftLimitScope, SoftLimitWarning, PROTOCOL_VERSION,
};

mod support;

const LABEL: &str = "Libra-accounted USD, admission-bounded";
const HOLD: u64 = 1_000;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra-governor")
}

// ---------------------------------------------------------------------
// Running one hook process.
// ---------------------------------------------------------------------

struct Ran {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    elapsed: Duration,
}

impl Ran {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout not JSON: {e}\n{:?}", self.stdout))
    }
}

fn run_hook(sub: &[&str], state: &Path, payload: &str, env: &[(&str, &str)]) -> Ran {
    let mut command = Command::new(bin());
    command
        .args(sub)
        .env("LIBRA_GOVERNOR_STATE_DIR", state)
        .env_remove("LIBRA_GOVERNOR_NO_AUTOSPAWN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        command.env(k, v);
    }
    let start = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    Ran {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code(),
        elapsed: start.elapsed(),
    }
}

fn prompt_payload(session: &str, cwd: &Path) -> String {
    serde_json::json!({"session_id": session, "cwd": cwd, "prompt": "SECRET PROMPT TEXT"})
        .to_string()
}

fn prompt(state: &Path, session: &str, cwd: &Path, env: &[(&str, &str)]) -> Ran {
    run_hook(
        &["hook", "user-prompt-submit"],
        state,
        &prompt_payload(session, cwd),
        env,
    )
}

fn pre_tool(state: &Path, payload: serde_json::Value) -> Ran {
    run_hook(&["hook", "pre-tool-use"], state, &payload.to_string(), &[])
}

fn keys(value: &serde_json::Value) -> BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn write_budget(state: &Path, json: &str) {
    std::fs::write(state.join("shared-budget.json"), json).unwrap();
}

fn config(cap: u64, extra: &str) -> String {
    format!(
        r#"{{"schema_version":1,"monthly_cap_usd_cents":{cap},"time_zone":"UTC","turn_hold_usd_cents":{HOLD}{extra}}}"#
    )
}

fn repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("Cargo.toml"), "[package]\nname=\"x\"").unwrap();
    repo
}

/// Asserts the prompt hook's block output: exactly `{decision, reason}`.
fn assert_block(ran: &Ran) -> String {
    assert_eq!(ran.code, Some(0), "stderr: {}", ran.stderr);
    let v = ran.json();
    assert_eq!(keys(&v), set(&["decision", "reason"]), "{v}");
    assert_eq!(v["decision"], "block");
    let reason = v["reason"].as_str().unwrap().to_string();
    assert!(reason.contains(LABEL), "{reason}");
    assert!(!reason.contains("SECRET PROMPT TEXT"));
    reason
}

/// Asserts the PreToolUse deny output and returns its reason.
fn assert_deny(ran: &Ran) -> String {
    assert_eq!(ran.code, Some(0), "stderr: {}", ran.stderr);
    let v = ran.json();
    assert_eq!(keys(&v), set(&["hookSpecificOutput"]), "{v}");
    let inner = &v["hookSpecificOutput"];
    assert_eq!(
        keys(inner),
        set(&[
            "hookEventName",
            "permissionDecision",
            "permissionDecisionReason"
        ])
    );
    assert_eq!(inner["hookEventName"], "PreToolUse");
    assert_eq!(inner["permissionDecision"], "deny");
    let reason = inner["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reason.contains(LABEL), "{reason}");
    reason
}

fn assert_allow(ran: &Ran) {
    assert_eq!(ran.code, Some(0), "stderr: {}", ran.stderr);
    assert_eq!(ran.stdout, "", "an allowed tool call must print nothing");
}

/// The `additionalContext` of a prompt hook's normal output: asserts it is one envelope with
/// plain text inside, never a JSON document nested in it (HORO-3166, HORO-3133 LG02-T01).
fn outer_context(ran: &Ran) -> String {
    assert_eq!(ran.code, Some(0), "stderr: {}", ran.stderr);
    let v = ran.json();
    assert_eq!(keys(&v), set(&["hookSpecificOutput"]), "{v}");
    assert_eq!(
        keys(&v["hookSpecificOutput"]),
        set(&["hookEventName", "additionalContext"])
    );
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        serde_json::from_str::<serde_json::Value>(&text).is_err()
            && !text.contains("hookSpecificOutput"),
        "additionalContext must be plain text, not a nested JSON envelope: {text:?}"
    );
    text
}

// ---------------------------------------------------------------------
// In-test daemon: the real wire protocol, an exact scripted answer.
// ---------------------------------------------------------------------

/// What the scripted daemon does with one request.
enum Answer {
    Reply(Response),
    /// Reply stamped with another protocol version (a skewed daemon).
    ReplyVersioned(u32, Response),
    /// Accept, read the request, never answer (until the daemon is dropped).
    Stall,
    /// Send one byte every 150 ms for 3 s, never a full line.
    Trickle,
}

struct Fake {
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    fn start(state: &Path, handler: impl Fn(&Request) -> Answer + Send + 'static) -> Self {
        let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (reqs, halt) = (requests.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let mut held: Vec<UnixStream> = Vec::new();
            while !halt.load(Ordering::SeqCst) {
                let stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Ok(envelope) = wire::read_message::<_, RequestEnvelope>(BufReader::new(
                    stream.try_clone().unwrap(),
                )) else {
                    continue;
                };
                reqs.lock()
                    .unwrap()
                    .push(serde_json::to_value(&envelope.request).unwrap());
                match handler(&envelope.request) {
                    Answer::Reply(response) => {
                        let _ = wire::write_message(
                            &stream,
                            &ResponseEnvelope {
                                protocol_version: PROTOCOL_VERSION,
                                response,
                            },
                        );
                    }
                    Answer::ReplyVersioned(protocol_version, response) => {
                        let _ = wire::write_message(
                            &stream,
                            &ResponseEnvelope {
                                protocol_version,
                                response,
                            },
                        );
                    }
                    Answer::Stall => held.push(stream),
                    Answer::Trickle => {
                        std::thread::spawn(move || {
                            for _ in 0..20 {
                                if (&stream).write_all(b" ").is_err() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(150));
                            }
                        });
                    }
                }
            }
        });
        Self {
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<serde_json::Value> {
        self.requests.lock().unwrap().clone()
    }

    /// Kinds of recorded requests, e.g. `["shared_budget:admit", "preflight"]`.
    fn kinds(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| {
                let mut kind = r["type"]
                    .as_str()
                    .or_else(|| r["kind"].as_str())
                    .unwrap_or("?")
                    .to_string();
                if let Some(op) = r["shared_budget"]["op"].as_str() {
                    kind = format!("{kind}:{op}");
                }
                kind
            })
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn reply(outcome: SharedBudgetOutcome) -> Answer {
    Answer::Reply(Response::SharedBudget(Box::new(outcome)))
}

fn allowed(warnings: Vec<SoftLimitWarning>) -> SharedBudgetOutcome {
    SharedBudgetOutcome::Allowed {
        reservation_id: SharedPoolReservationId::new(),
        pool_id: "metered:local-budget/monthly-2027-01".into(),
        hold_usd_cents: HOLD,
        hold_reused: false,
        executor_kind: ExecutorKind::AgentAbsent,
        remaining_usd_cents: 4_000,
        period_end: "2027-02-01T00:00:00Z".into(),
        warnings,
        warnings_unavailable: false,
    }
}

fn denied(reason: SharedBudgetDenyReason) -> SharedBudgetOutcome {
    SharedBudgetOutcome::Denied {
        reason,
        remaining_usd_cents: Some(500),
        period_end: Some("2027-02-01T00:00:00Z".into()),
        detail: Some("time_zone is not an IANA zone".into()),
    }
}

fn err(message: &str) -> Answer {
    Answer::Reply(Response::Error {
        message: message.into(),
    })
}

// ---------------------------------------------------------------------
// A real daemon.
// ---------------------------------------------------------------------

struct Daemon {
    child: Option<Child>,
    _home: tempfile::TempDir,
}

impl Daemon {
    fn start(state: &Path) -> Self {
        let home = tempfile::tempdir().unwrap();
        let child = Command::new(bin())
            .args(["daemon", "run"])
            .env("LIBRA_GOVERNOR_STATE_DIR", state)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon run");
        let mut daemon = Self {
            child: Some(child),
            _home: home,
        };
        let sock = state.join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if status_ok(&sock) {
                return daemon;
            }
            let exited = daemon
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten());
            assert!(exited.is_none(), "daemon exited during startup: {exited:?}");
            assert!(Instant::now() < deadline, "daemon never answered");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn status_ok(sock: &Path) -> bool {
    let Ok(stream) = UnixStream::connect(sock) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let sent = wire::write_message(
        &stream,
        &RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request: Request::SharedBudget {
                shared_budget: SharedBudgetRequest::Status {},
            },
        },
    );
    sent.is_ok() && wire::read_message::<_, ResponseEnvelope>(BufReader::new(stream)).is_ok()
}

// =====================================================================
// (a) No budget file: nothing changes, nothing is contacted.
// =====================================================================

/// The exact text of the existing golden (`agent_contract.rs`), with the
/// task id and the wall-clock timing normalised.
const GOLDEN_PREFLIGHT: &str = "[libra-governor] Preflight complete (task <ID>, confidence: high, \
     recon: <T>s).\n\
     Draft Completion Contract (revision 1):\n  \
     - [required] Matches the user's stated request\n  \
     - [required] Relevant tests pass (cargo test)\n  \
     - [optional] Changes are scoped to the likely affected area(s): src/login.rs\n\
     Cost/time estimate: cold start — insufficient local history: no ExecutionReceipt rows \
     recorded yet (confidence: low). This preflight is advisory only.";

fn normalise(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    // `recon: N.NNs` -> `recon: <T>s`
    while let Some(i) = rest.find("recon: ") {
        out.push_str(&rest[..i + 7]);
        rest = &rest[i + 7..];
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if n > 0 && rest[n..].starts_with('s') {
            out.push_str("<T>s");
            rest = &rest[n + 1..];
        }
    }
    out.push_str(rest);
    // UUID -> <ID>
    let b: Vec<char> = out.chars().collect();
    let mut res = String::new();
    let mut i = 0;
    while i < b.len() {
        let shape = [8usize, 4, 4, 4, 12];
        let mut j = i;
        let mut ok = true;
        for (gi, g) in shape.iter().enumerate() {
            if j + g > b.len() || !b[j..j + g].iter().all(|c| c.is_ascii_hexdigit()) {
                ok = false;
                break;
            }
            j += g;
            if gi < 4 {
                if b.get(j) != Some(&'-') {
                    ok = false;
                    break;
                }
                j += 1;
            }
        }
        if ok {
            res.push_str("<ID>");
            i = j;
        } else {
            res.push(b[i]);
            i += 1;
        }
    }
    res
}

#[test]
fn no_budget_file_prompt_output_matches_the_pre_s6_golden_exactly() {
    let state = support::DaemonState::new();
    let repo = repo();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/login.rs"), "// login").unwrap();
    assert!(!state.path().join("shared-budget.json").exists());

    let payload = serde_json::json!({
        "session_id": "golden-session", "cwd": repo.path(), "prompt": "fix the login bug",
    })
    .to_string();
    let ran = run_hook(&["hook", "user-prompt-submit"], state.path(), &payload, &[]);

    let text = outer_context(&ran);
    assert_eq!(normalise(&text), GOLDEN_PREFLIGHT);
    assert!(ran.stdout.ends_with('\n') && ran.stdout.matches('\n').count() == 1);
    assert!(
        !ran.stdout.contains("decision"),
        "no-file output must never block"
    );
}

#[test]
fn no_budget_file_never_sends_a_shared_budget_request() {
    let state = tempfile::tempdir().unwrap();
    let fake = Fake::start(state.path(), |_| err("scripted"));
    let ran = prompt(state.path(), "s-nofile", repo().path(), &[]);
    // Today's behaviour: one Preflight connection, a fail-open notice.
    assert_eq!(
        fake.kinds(),
        vec!["preflight".to_string()],
        "{:?}",
        fake.requests()
    );
    assert!(outer_context(&ran).contains("preflight unavailable"));
}

#[test]
fn a_state_dir_that_is_not_a_directory_has_no_budget_file_so_everything_fails_open() {
    let parent = tempfile::tempdir().unwrap();
    let blocked = parent.path().join("blocked");
    std::fs::write(&blocked, "not a directory").unwrap();
    let ran = prompt(&blocked, "s-enotdir", parent.path(), &[]);
    assert!(!ran.stdout.contains("decision"), "{}", ran.stdout);
    assert_allow(&pre_tool(&blocked, tool_payload("s", None)));
}

#[test]
fn no_budget_file_post_tool_use_and_stop_print_nothing_and_exit_zero() {
    let state = support::DaemonState::new();
    for (sub, payload) in [
        (
            ["hook", "post-tool-use"],
            serde_json::json!({"session_id": "s", "tool_name": "Bash"}),
        ),
        (["hook", "stop"], serde_json::json!({"session_id": "s"})),
    ] {
        let ran = run_hook(&sub, state.path(), &payload.to_string(), &[]);
        assert_eq!(ran.code, Some(0));
        assert_eq!(ran.stdout, "", "{sub:?}");
    }
}

#[test]
fn no_budget_file_pre_tool_use_is_empty_and_never_connects() {
    let state = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let ran = pre_tool(
        state.path(),
        serde_json::json!({"session_id": "s", "tool_name": "Bash", "tool_input": {}}),
    );
    assert_allow(&ran);
    // A connection, even one the client closed straight away, would still be
    // sitting in the backlog.
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "PreToolUse contacted the daemon although no budget file exists"
    );
}

// =====================================================================
// (b) Prompt gate against a scripted daemon: every outcome row.
// =====================================================================

#[test]
fn prompt_denials_block_without_calling_preflight() {
    let cases: Vec<(SharedBudgetOutcome, &str)> = vec![
        (
            denied(SharedBudgetDenyReason::CapExhausted),
            "$5.00 remaining",
        ),
        (denied(SharedBudgetDenyReason::ConfigInvalid), "invalid"),
        (
            denied(SharedBudgetDenyReason::ClockAnomaly),
            "clock is already correct",
        ),
    ];
    for (outcome, needle) in cases {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let canned = outcome.clone();
        let fake = Fake::start(state.path(), move |_| reply(canned.clone()));
        let ran = prompt(state.path(), "s-denied", repo().path(), &[]);
        let reason = assert_block(&ran);
        assert!(reason.contains(needle), "{needle}: {reason}");
        assert_eq!(
            fake.kinds(),
            vec!["shared_budget:admit".to_string()],
            "a blocked prompt must not reach Preflight: {:?}",
            fake.requests()
        );
    }
}

#[test]
fn cap_exhausted_reason_names_remaining_and_period_end() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let _fake = Fake::start(state.path(), |_| {
        reply(denied(SharedBudgetDenyReason::CapExhausted))
    });
    let reason = assert_block(&prompt(state.path(), "s", repo().path(), &[]));
    assert!(reason.contains("$5.00 remaining"), "{reason}");
    // The fixture's zone is UTC, so the zone-local end reads +00:00 (UTC).
    assert!(
        reason.contains("2027-02-01T00:00:00+00:00 (UTC)"),
        "{reason}"
    );
    assert!(reason.contains("monthly_cap_usd_cents"), "{reason}");
    assert!(reason.contains("(cooperative)"), "{reason}");
}

#[test]
fn prompt_admit_carries_the_session_prompt_id_and_no_agent() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| reply(SharedBudgetOutcome::NotConfigured));
    let payload = serde_json::json!({
        "session_id": "s-ids", "cwd": repo().path(), "prompt": "x", "prompt_id": "pid-7",
        "agent_id": "ignored-for-admit",
    })
    .to_string();
    run_hook(&["hook", "user-prompt-submit"], state.path(), &payload, &[]);
    let admit = &fake.requests()[0]["shared_budget"];
    assert_eq!(admit["session_id"], "s-ids");
    assert_eq!(admit["prompt_id"], "pid-7");
    assert!(admit["agent_id"].is_null(), "{admit}");
}

#[test]
fn stop_finalize_carries_the_prompt_id_the_host_named() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| reply(SharedBudgetOutcome::NotConfigured));
    let payload = serde_json::json!({
        "session_id": "s-stop", "hook_event_name": "Stop", "prompt_id": "pid-7",
        "transcript_path": "/h/p/s-stop.jsonl", "stop_hook_active": false,
    })
    .to_string();
    run_hook(&["hook", "stop"], state.path(), &payload, &[]);
    let finalize = fake
        .requests()
        .into_iter()
        .find(|r| r["kind"] == "finalize")
        .expect("a Finalize was sent");
    assert_eq!(finalize["prompt_id"], "pid-7", "{finalize}");

    // A payload without one sends none (no id is invented).
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| reply(SharedBudgetOutcome::NotConfigured));
    let payload =
        serde_json::json!({"session_id": "s-stop", "hook_event_name": "Stop"}).to_string();
    run_hook(&["hook", "stop"], state.path(), &payload, &[]);
    let finalize = fake
        .requests()
        .into_iter()
        .find(|r| r["kind"] == "finalize")
        .expect("a Finalize was sent");
    assert!(finalize.get("prompt_id").is_none(), "{finalize}");
}

#[test]
fn not_configured_and_allowed_continue_to_preflight() {
    for outcome in [SharedBudgetOutcome::NotConfigured, allowed(vec![])] {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let fake = Fake::start(state.path(), move |req| match req {
            Request::SharedBudget { .. } => reply(outcome.clone()),
            _ => err("scripted"),
        });
        let ran = prompt(state.path(), "s-ok", repo().path(), &[]);
        assert_eq!(
            fake.kinds(),
            vec!["shared_budget:admit".to_string(), "preflight".to_string()]
        );
        let ctx = outer_context(&ran);
        assert!(!ran.stdout.contains("decision"));
        assert!(!ctx.contains("soft limit"), "{ctx}");
    }
}

#[test]
fn a_gateway_metered_answer_lets_the_prompt_continue_to_preflight() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, r#","enforcement":"gateway""#));
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(SharedBudgetOutcome::GatewayMetered {
            remaining_usd_cents: 4_000,
            period_end: "2027-02-01T00:00:00Z".into(),
        }),
        _ => err("scripted"),
    });
    let ran = prompt(state.path(), "s-gw", repo().path(), &[]);
    assert_eq!(
        fake.kinds(),
        vec!["shared_budget:admit".to_string(), "preflight".to_string()]
    );
    assert!(!ran.stdout.contains("decision"), "{}", ran.stdout);
}

#[test]
fn a_daemon_one_protocol_version_behind_blocks_admission_even_in_gateway_mode() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, r#","enforcement":"gateway""#));
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => Answer::ReplyVersioned(
            PROTOCOL_VERSION - 1,
            Response::SharedBudget(Box::new(SharedBudgetOutcome::NotConfigured)),
        ),
        _ => err("scripted"),
    });
    assert_block(&prompt(state.path(), "s-skew", repo().path(), &[]));
    assert!(
        !fake.kinds().contains(&"preflight".to_string()),
        "a skewed daemon must not let the prompt through: {:?}",
        fake.kinds()
    );
}

#[test]
fn an_older_daemon_rejecting_this_v25_request_blocks_admission_in_gateway_mode() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, r#","enforcement":"gateway""#));
    let fake = Fake::start(state.path(), |_| {
        err("protocol version mismatch: daemon speaks 24, client sent 25")
    });
    assert_block(&prompt(state.path(), "s-old-daemon", repo().path(), &[]));
    assert!(
        !fake.kinds().contains(&"preflight".to_string()),
        "{:?}",
        fake.kinds()
    );
}

#[test]
fn allowed_with_soft_limit_warns_in_one_short_line_and_never_blocks() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let warning = SoftLimitWarning {
        scope: SoftLimitScope::PerSession,
        session_id: "s-warn".into(),
        agent_id: None,
        used_plus_reserved_usd_cents: 1_000,
        threshold_usd_cents: 500,
    };
    let _fake = Fake::start(state.path(), move |req| match req {
        Request::SharedBudget { .. } => reply(allowed(vec![warning.clone()])),
        _ => err("scripted"),
    });
    let ran = prompt(state.path(), "s-warn", repo().path(), &[]);
    let ctx = outer_context(&ran);
    let last = ctx.lines().last().unwrap();
    assert_eq!(
        last,
        "[libra-governor] budget soft limit: per-session $10.00 of $5.00 (warn only; \
         Libra-accounted USD, admission-bounded)."
    );
    assert!(!ctx.contains("s-warn") && !ctx.contains("SECRET PROMPT TEXT"));
}

#[test]
fn an_unusable_daemon_answer_with_a_budget_file_blocks() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| {
        reply(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Available,
            remaining_usd_cents: 1,
            period_end: "x".into(),
        })
    });
    let reason = assert_block(&prompt(state.path(), "s", repo().path(), &[]));
    assert!(
        reason.contains("budget enforcement unavailable"),
        "{reason}"
    );
    assert_eq!(fake.kinds(), vec!["shared_budget:admit".to_string()]);
}

// =====================================================================
// (b) Daemon unreachable with / without a budget file.
// =====================================================================

#[test]
fn unreachable_daemon_with_a_budget_file_blocks_with_and_without_no_autospawn() {
    // NO_AUTOSPAWN: immediate.
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let ran = prompt(
        state.path(),
        "s-down",
        repo().path(),
        &[("LIBRA_GOVERNOR_NO_AUTOSPAWN", "1")],
    );
    let reason = assert_block(&ran);
    assert!(
        reason.contains("budget enforcement unavailable: daemon unreachable"),
        "{reason}"
    );
    assert!(ran.elapsed < Duration::from_secs(2), "{:?}", ran.elapsed);

    // Autospawn enabled, but the daemon cannot come up (its socket path is
    // occupied by a directory): the existing spawn attempt fails, then block.
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    std::fs::create_dir(state.path().join("daemon.sock")).unwrap();
    let ran = prompt(state.path(), "s-down2", repo().path(), &[]);
    let reason = assert_block(&ran);
    assert!(
        reason.contains("budget enforcement unavailable: daemon unreachable"),
        "{reason}"
    );
}

#[test]
fn a_daemon_that_never_answers_admit_is_unreachable_and_blocks_within_the_client_timeout() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let _fake = Fake::start(state.path(), |_| Answer::Stall);
    let ran = prompt(state.path(), "s-stall", repo().path(), &[]);
    let reason = assert_block(&ran);
    assert!(reason.contains("daemon unreachable"), "{reason}");
    assert!(
        ran.elapsed >= Duration::from_secs(4) && ran.elapsed < Duration::from_secs(12),
        "bounded by the existing 5 s client timeout, took {:?}",
        ran.elapsed
    );
}

#[test]
fn unreachable_daemon_without_a_budget_file_is_todays_fail_open() {
    let state = tempfile::tempdir().unwrap();
    let ran = prompt(
        state.path(),
        "s-open",
        repo().path(),
        &[("LIBRA_GOVERNOR_NO_AUTOSPAWN", "1")],
    );
    assert_eq!(
        outer_context(&ran),
        "[libra-governor] preflight unavailable: daemon unreachable. Proceeding without \
         governance."
    );
    assert!(!ran.stdout.contains("decision"));
}

// =====================================================================
// (b) Real daemon, real budget file.
// =====================================================================

#[test]
fn real_daemon_allows_then_exhausts_and_blocks_a_second_session() {
    let state = support::DaemonState::new();
    write_budget(state.path(), &config(1_500, ""));
    let _daemon = Daemon::start(state.path());
    let repo = repo();

    let first = prompt(state.path(), "real-A", repo.path(), &[]);
    let ctx = outer_context(&first);
    assert!(ctx.contains("Preflight complete"), "{ctx}");

    let second = prompt(state.path(), "real-B", repo.path(), &[]);
    let reason = assert_block(&second);
    assert!(reason.contains("$5.00 remaining"), "{reason}");
}

#[test]
fn real_daemon_over_a_soft_limit_appends_the_warning_and_still_allows() {
    let state = support::DaemonState::new();
    write_budget(
        state.path(),
        &config(50_000, r#","soft_limits":{"per_session_usd_cents":500}"#),
    );
    let _daemon = Daemon::start(state.path());
    let ran = prompt(state.path(), "real-soft", repo().path(), &[]);
    let ctx = outer_context(&ran);
    assert!(ctx.contains("Preflight complete"), "{ctx}");
    assert!(
        ctx.lines()
            .last()
            .unwrap()
            .starts_with("[libra-governor] budget soft limit: per-session $10.00 of $5.00"),
        "{ctx}"
    );
}

#[test]
fn real_daemon_with_an_invalid_file_blocks_and_fixing_it_unblocks() {
    let state = support::DaemonState::new();
    write_budget(state.path(), "{ this is not json");
    let _daemon = Daemon::start(state.path());
    let reason = assert_block(&prompt(state.path(), "real-bad", repo().path(), &[]));
    assert!(reason.contains("invalid"), "{reason}");

    write_budget(state.path(), &config(50_000, ""));
    let ctx = outer_context(&prompt(state.path(), "real-bad", repo().path(), &[]));
    assert!(ctx.contains("Preflight complete"), "{ctx}");
}

#[test]
fn real_daemon_without_a_file_matches_the_no_file_golden_shape() {
    let state = support::DaemonState::new();
    let _daemon = Daemon::start(state.path());
    let ran = prompt(state.path(), "real-nofile", repo().path(), &[]);
    let ctx = outer_context(&ran);
    assert!(
        ctx.starts_with("[libra-governor] Preflight complete"),
        "{ctx}"
    );
}

// =====================================================================
// (c) PreToolUse matrix.
// =====================================================================

fn tool_payload(session: &str, agent: Option<&str>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "session_id": session, "hook_event_name": "PreToolUse",
        "tool_name": "Bash", "tool_input": {"command": "echo SECRET"},
    });
    if let Some(a) = agent {
        v["agent_id"] = a.into();
    }
    v
}

#[test]
fn pre_tool_use_denies_only_exhausted_and_denied_answers() {
    let deny_cases: Vec<SharedBudgetOutcome> = vec![
        SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Exhausted,
            remaining_usd_cents: 500,
            period_end: "2027-02-01T00:00:00Z".into(),
        },
        denied(SharedBudgetDenyReason::CapExhausted),
        denied(SharedBudgetDenyReason::ConfigInvalid),
        denied(SharedBudgetDenyReason::ClockAnomaly),
    ];
    for outcome in deny_cases {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let fake = Fake::start(state.path(), move |_| reply(outcome.clone()));
        let reason = assert_deny(&pre_tool(state.path(), tool_payload("s", None)));
        assert!(!reason.contains("SECRET"));
        assert_eq!(fake.kinds(), vec!["shared_budget:check".to_string()]);
    }

    let allow_cases: Vec<Answer> = vec![
        reply(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Available,
            remaining_usd_cents: 5_000,
            period_end: "x".into(),
        }),
        reply(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Admitted,
            remaining_usd_cents: 5_000,
            period_end: "x".into(),
        }),
        reply(SharedBudgetOutcome::NotConfigured),
        reply(SharedBudgetOutcome::Refused {
            reason: SharedBudgetRefusal::EmptySessionId,
        }),
        reply(allowed(vec![])),
        err("scripted daemon error"),
    ];
    for answer in allow_cases {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let answer = Mutex::new(Some(answer));
        let _fake = Fake::start(state.path(), move |_| {
            answer.lock().unwrap().take().unwrap_or(Answer::Stall)
        });
        assert_allow(&pre_tool(state.path(), tool_payload("s", None)));
    }
}

#[test]
fn pre_tool_use_fails_open_on_a_stalled_daemon_within_the_500ms_budget() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let _fake = Fake::start(state.path(), |_| Answer::Stall);
    let ran = pre_tool(state.path(), tool_payload("s", None));
    assert_allow(&ran);
    assert!(
        ran.elapsed >= Duration::from_millis(400) && ran.elapsed < Duration::from_millis(2_500),
        "expected the hard ~500 ms bound, took {:?}",
        ran.elapsed
    );
}

#[test]
fn pre_tool_use_with_a_budget_file_and_no_daemon_allows_and_spawns_nothing() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let ran = pre_tool(state.path(), tool_payload("s", None));
    assert_allow(&ran);
    assert!(ran.elapsed < Duration::from_secs(2), "{:?}", ran.elapsed);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !state.path().join("daemon.sock").exists(),
        "a daemon was spawned"
    );
    assert!(
        !state.path().join("daemon.pid").exists(),
        "a daemon was spawned"
    );
}

#[test]
fn pre_tool_use_malformed_or_unrelated_payloads_allow_silently() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| {
        reply(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Exhausted,
            remaining_usd_cents: 0,
            period_end: "x".into(),
        })
    });
    for payload in [
        "not json",
        "[\"s\"]",
        r#"{"tool_name":"Bash"}"#,
        r#"{"session_id":"s","hook_event_name":"PostToolUse"}"#,
    ] {
        let ran = run_hook(&["hook", "pre-tool-use"], state.path(), payload, &[]);
        assert_allow(&ran);
    }
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
}

#[test]
fn pre_tool_use_subagent_events_carry_their_own_agent_id_and_never_an_invented_one() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| {
        reply(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Available,
            remaining_usd_cents: 1,
            period_end: "x".into(),
        })
    });
    pre_tool(state.path(), tool_payload("sess-1", Some("sub-9")));
    pre_tool(state.path(), tool_payload("sess-1", None));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0]["shared_budget"]["op"], "check");
    assert_eq!(reqs[0]["shared_budget"]["session_id"], "sess-1");
    assert_eq!(reqs[0]["shared_budget"]["agent_id"], "sub-9");
    assert!(
        reqs[1]["shared_budget"]["agent_id"].is_null(),
        "{}",
        reqs[1]
    );
}

// =====================================================================
// (d) Two concurrent sessions stay separate, end to end.
// =====================================================================

#[test]
fn two_concurrent_sessions_with_different_outcomes_stay_separate_end_to_end() {
    let state = support::DaemonState::new();
    // Fits exactly one 1_000-cent hold: one session is admitted, one refused.
    write_budget(state.path(), &config(1_500, ""));
    let _daemon = Daemon::start(state.path());
    let repo = repo();
    let path: PathBuf = state.path().to_path_buf();
    let cwd: PathBuf = repo.path().to_path_buf();

    let handles: Vec<_> = ["conc-A", "conc-B"]
        .into_iter()
        .map(|session| {
            let (p, c) = (path.clone(), cwd.clone());
            std::thread::spawn(move || (session, prompt(&p, session, &c, &[])))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    let blocked: Vec<_> = results
        .iter()
        .filter(|(_, r)| r.json().get("decision").is_some())
        .collect();
    let admitted: Vec<_> = results
        .iter()
        .filter(|(_, r)| r.json().get("decision").is_none())
        .collect();
    assert_eq!(blocked.len(), 1, "exactly one session must be refused");
    assert_eq!(admitted.len(), 1, "exactly one session must be admitted");
    assert_block(&blocked[0].1);
    assert!(outer_context(&admitted[0].1).contains("Preflight complete"));

    // Their tool calls follow their own session's outcome, not each other's.
    assert_allow(&pre_tool(state.path(), tool_payload(admitted[0].0, None)));
    assert_deny(&pre_tool(state.path(), tool_payload(blocked[0].0, None)));
}

// =====================================================================
// (e) Codex has no gate: its route is untouched.
// =====================================================================

#[test]
fn codex_prompt_hook_never_asks_the_shared_budget() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(denied(SharedBudgetDenyReason::CapExhausted)),
        _ => err("scripted"),
    });
    let ran = run_hook(
        &["codex-hook", "user-prompt-submit"],
        state.path(),
        &prompt_payload("codex-s", repo().path()),
        &[],
    );
    assert!(!ran.stdout.contains("decision"), "{}", ran.stdout);
    assert_eq!(fake.kinds(), vec!["preflight".to_string()]);
}

/// Drains a child's pipes so a failed assertion cannot leave it blocked.
#[allow(dead_code)]
fn drain(mut r: impl Read) -> String {
    let mut s = String::new();
    let _ = r.read_to_string(&mut s);
    s
}

// =====================================================================
// Review fixes: host-input refusals fail open, parent-path stat errors,
// retry only on stale-daemon errors, one overall PreToolUse deadline.
// =====================================================================

#[test]
fn unusable_session_ids_with_a_budget_file_never_block_and_send_no_admit() {
    for session in ["", "   ", "\t", "execution-owner-v1:forged"] {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let fake = Fake::start(state.path(), |_| {
            reply(denied(SharedBudgetDenyReason::CapExhausted))
        });
        let ran = prompt(state.path(), session, repo().path(), &[]);
        assert_eq!(ran.code, Some(0));
        assert!(
            !ran.stdout.contains("decision"),
            "{session:?}: {}",
            ran.stdout
        );
        assert!(outer_context(&ran).contains("preflight skipped"));
        assert!(
            fake.requests().is_empty(),
            "{session:?}: {:?}",
            fake.requests()
        );
    }
}

#[test]
fn a_daemon_refusal_of_host_input_fails_open_and_continues_to_preflight() {
    for refusal in [
        SharedBudgetRefusal::EmptySessionId,
        SharedBudgetRefusal::ReservedSessionScope,
        SharedBudgetRefusal::InvalidAgentId,
    ] {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        let fake = Fake::start(state.path(), move |req| match req {
            Request::SharedBudget { .. } => reply(SharedBudgetOutcome::Refused { reason: refusal }),
            _ => err("scripted"),
        });
        let ran = prompt(state.path(), "s-refused", repo().path(), &[]);
        assert!(
            !ran.stdout.contains("decision"),
            "{refusal:?}: {}",
            ran.stdout
        );
        assert_eq!(
            fake.kinds(),
            vec!["shared_budget:admit".to_string(), "preflight".to_string()]
        );
    }
}

#[test]
fn an_unsearchable_state_dir_is_not_a_budget_file_and_fails_open() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc_geteuid() } == 0 {
        eprintln!("skipped: running as root ignores directory permissions");
        return;
    }
    // The state dir sits under a parent that cannot be searched (EACCES on a
    // parent path component). The hook itself would chmod the state dir back
    // to 0700, so the unsearchable component must be above it.
    let parent = tempfile::tempdir().unwrap();
    let state = parent.path().join("state");
    std::fs::create_dir(&state).unwrap();
    write_budget(&state, &config(5_000, ""));
    std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let ran = prompt(
        &state,
        "s-eacces",
        repo().path(),
        &[("LIBRA_GOVERNOR_NO_AUTOSPAWN", "1")],
    );
    let tool = pre_tool(&state, tool_payload("s", None));
    std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!ran.stdout.contains("decision"), "{}", ran.stdout);
    assert_allow(&tool);
}

extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

#[test]
fn an_error_after_a_possible_commit_is_not_retried_so_no_second_hold() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| err("ledger busy after commit"));
    let reason = assert_block(&prompt(state.path(), "s-once", repo().path(), &[]));
    assert!(reason.contains("libra-governor daemon run"), "{reason}");
    assert_eq!(fake.kinds(), vec!["shared_budget:admit".to_string()]);
}

#[test]
fn a_stale_daemon_version_error_is_retried_once() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| {
        err("protocol version mismatch: daemon speaks 1, client sent 20")
    });
    assert_block(&prompt(state.path(), "s-stale", repo().path(), &[]));
    assert_eq!(fake.kinds().len(), 2, "{:?}", fake.kinds());
}

/// A daemon left over from the previous release. A daemon that sees a client of another
/// protocol version answers with `protocol version mismatch` before it handles the request
/// (`crates/daemon/src/server.rs`), but in an envelope stamped with ITS OWN version, then shuts
/// down when the client is newer. This one answers its first request that way and goes away,
/// removing its socket, so the next connection can start a current daemon.
struct OldDaemon {
    handle: Option<std::thread::JoinHandle<usize>>,
}

impl OldDaemon {
    fn start(state: &Path) -> Self {
        let socket = state.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut listener = Some(listener);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut served = 0;
            while served == 0 && Instant::now() < deadline {
                let Ok((stream, _)) = listener.as_ref().unwrap().accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let Ok(envelope) = wire::read_message::<_, RequestEnvelope>(BufReader::new(
                    stream.try_clone().unwrap(),
                )) else {
                    continue;
                };
                // Go away BEFORE answering: the client only retries after it has read the reply,
                // so by then nothing listens and no socket file is left for it to find. Answering
                // first left a window where the retry reached the dying listener, or where a late
                // `remove_file` unlinked the socket of the daemon the retry had just started.
                drop(listener.take());
                let _ = std::fs::remove_file(&socket);
                let old = PROTOCOL_VERSION - 1;
                let _ = wire::write_message(
                    &stream,
                    &ResponseEnvelope {
                        protocol_version: old,
                        response: Response::Error {
                            message: format!(
                                "protocol version mismatch: daemon speaks {old}, client sent {}",
                                envelope.protocol_version
                            ),
                        },
                    },
                );
                served += 1;
            }
            // Only the no-client path still holds the listener. On the served path the socket was
            // removed before the reply, and by now the hook may have started a new daemon that
            // owns the same path: removing it again here could unlink that daemon's socket.
            if let Some(listener) = listener.take() {
                drop(listener);
                let _ = std::fs::remove_file(&socket);
            }
            served
        });
        Self {
            handle: Some(handle),
        }
    }

    /// How many requests the old daemon answered before it went away.
    fn finish(mut self) -> usize {
        self.handle.take().unwrap().join().unwrap()
    }
}

/// HORO-3133 LG02-T02. After an upgrade the first prompt meets the previous release's daemon,
/// which answers once with a protocol-version error and goes away. The prompt must not be
/// blocked: the hook starts the current daemon, which admits it with exactly one hold.
#[test]
fn the_first_prompt_after_an_upgrade_is_admitted_by_the_new_daemon() {
    let state = support::DaemonState::new();
    // Room for one $10.00 hold of a $15.00 cap, so a second hold would show as less left.
    write_budget(state.path(), &config(1_500, ""));
    let old = OldDaemon::start(state.path());
    let repo = repo();

    let first = prompt(state.path(), "upgrade-A", repo.path(), &[]);
    assert_eq!(old.finish(), 1, "the old daemon answered one request");

    assert!(
        first.json().get("decision").is_none(),
        "the first prompt after the upgrade was blocked: {}",
        first.stdout
    );
    let ctx = outer_context(&first);
    assert!(ctx.contains("Preflight complete"), "{ctx}");
    assert!(
        status_ok(&state.path().join("daemon.sock")),
        "a current daemon is serving after the upgrade"
    );
    // Exactly one hold was taken: another session sees $5.00 left, not an overdrawn cap.
    let second = prompt(state.path(), "upgrade-B", repo.path(), &[]);
    let reason = assert_block(&second);
    assert!(reason.contains("$5.00 remaining"), "{reason}");
    state.stop();
}

#[test]
fn pre_tool_use_has_one_overall_deadline_even_against_a_trickling_daemon() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let _fake = Fake::start(state.path(), |_| Answer::Trickle);
    let ran = pre_tool(state.path(), tool_payload("s", None));
    assert_allow(&ran);
    assert!(
        ran.elapsed < Duration::from_millis(1_500),
        "total deadline exceeded: {:?}",
        ran.elapsed
    );
}

// =====================================================================
// (f) HORO-2283 (C3): Codex hooks behind the `shared-budget.codex` marker.
//
// Codex enforcement is OFF unless the marker file sits beside
// `shared-budget.json`. These tests pin both sides: without the marker the
// hook sends no `Admit` and no `SettleTurn` (recorded by the scripted
// daemon); with it the hook speaks the same gate as Claude Code, keyed by
// `provider:"codex"` and `prompt_id := turn_id`.
// =====================================================================

fn enrol(state: &Path) {
    std::fs::write(state.join("shared-budget.codex"), b"").unwrap();
}

fn codex_prompt_payload(session: &str, turn: Option<&str>, agent: Option<&str>) -> String {
    let mut v = serde_json::json!({
        "session_id": session, "cwd": repo().path(), "prompt": "SECRET PROMPT TEXT",
        "hook_event_name": "UserPromptSubmit",
    });
    if let Some(t) = turn {
        v["turn_id"] = t.into();
    }
    if let Some(a) = agent {
        v["agent_id"] = a.into();
    }
    v.to_string()
}

fn codex_prompt(
    state: &Path,
    session: &str,
    turn: Option<&str>,
    agent: Option<&str>,
    env: &[(&str, &str)],
) -> Ran {
    run_hook(
        &["codex-hook", "user-prompt-submit"],
        state,
        &codex_prompt_payload(session, turn, agent),
        env,
    )
}

fn codex_stop_payload(session: &str, turn: Option<&str>, agent: Option<&str>) -> String {
    let mut v = serde_json::json!({
        "session_id": session, "hook_event_name": "Stop", "model": "gpt-5-codex",
        "transcript_path": "/h/codex/rollout-1.jsonl", "stop_hook_active": false,
    });
    if let Some(t) = turn {
        v["turn_id"] = t.into();
    }
    if let Some(a) = agent {
        v["agent_id"] = a.into();
    }
    v.to_string()
}

fn codex_stop(state: &Path, payload: &str) -> Ran {
    run_hook(&["codex-hook", "stop"], state, payload, &[])
}

fn is_settle_turn(req: &Request) -> bool {
    matches!(
        req,
        Request::SharedBudget {
            shared_budget: SharedBudgetRequest::SettleTurn { .. }
        }
    )
}

fn settled() -> SharedBudgetOutcome {
    SharedBudgetOutcome::CodexTurnSettled {
        disposition: "settled".into(),
    }
}

fn daemon_log(state: &Path) -> String {
    std::fs::read_to_string(state.join("daemon.log")).unwrap_or_default()
}

#[test]
fn codex_without_the_marker_sends_no_admit_and_no_settle_turn() {
    // A budget file but no marker: the Codex route is exactly today's.
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(denied(SharedBudgetDenyReason::CapExhausted)),
        _ => err("scripted"),
    });
    let ran = codex_prompt(state.path(), "codex-s", Some("turn-1"), None, &[]);
    assert!(!ran.stdout.contains("decision"), "{}", ran.stdout);
    let stop = codex_stop(
        state.path(),
        &codex_stop_payload("codex-s", Some("turn-1"), None),
    );
    assert_eq!((stop.code, stop.stdout.as_str()), (Some(0), ""));
    assert_eq!(
        fake.kinds(),
        vec!["preflight".to_string(), "finalize".to_string()],
        "{:?}",
        fake.requests()
    );
}

#[test]
fn a_marker_without_a_budget_file_changes_nothing_for_codex() {
    let state = tempfile::tempdir().unwrap();
    enrol(state.path());
    let fake = Fake::start(state.path(), |_| err("scripted"));
    codex_prompt(state.path(), "codex-s", Some("turn-1"), None, &[]);
    codex_stop(
        state.path(),
        &codex_stop_payload("codex-s", Some("turn-1"), None),
    );
    assert_eq!(
        fake.kinds(),
        vec!["preflight".to_string(), "finalize".to_string()]
    );
}

#[test]
fn an_enrolled_codex_prompt_is_blocked_when_the_cap_is_exhausted() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |_| {
        reply(denied(SharedBudgetDenyReason::CapExhausted))
    });
    let ran = codex_prompt(state.path(), "codex-s", Some("turn-1"), None, &[]);
    let v = ran.json();
    assert_eq!(v["decision"], "block", "{v}");
    assert_block(&ran);
    assert_eq!(
        fake.kinds(),
        vec!["shared_budget:admit".to_string()],
        "a blocked prompt must not reach Preflight"
    );
    let admit = &fake.requests()[0]["shared_budget"];
    assert_eq!(admit["session_id"], "codex-s");
    assert_eq!(admit["prompt_id"], "turn-1");
    assert_eq!(admit["provider"], "codex");
    assert!(admit["agent_id"].is_null(), "{admit}");
}

#[test]
fn an_enrolled_codex_prompt_that_is_allowed_adds_context_and_the_soft_limit_warning() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let warning = SoftLimitWarning {
        scope: SoftLimitScope::PerSession,
        session_id: "codex-s".into(),
        agent_id: None,
        used_plus_reserved_usd_cents: 1_000,
        threshold_usd_cents: 500,
    };
    let fake = Fake::start(state.path(), move |req| match req {
        Request::SharedBudget { .. } => reply(allowed(vec![warning.clone()])),
        _ => err("scripted"),
    });
    let ran = codex_prompt(state.path(), "codex-s", Some("turn-1"), None, &[]);
    let ctx = outer_context(&ran);
    assert!(!ran.stdout.contains("\"decision\""), "{}", ran.stdout);
    assert_eq!(
        ctx.lines().last().unwrap(),
        "[libra-governor] budget soft limit: per-session $10.00 of $5.00 (warn only; \
         Libra-accounted USD, admission-bounded)."
    );
    assert_eq!(
        fake.kinds(),
        vec!["shared_budget:admit".to_string(), "preflight".to_string()]
    );
}

#[test]
fn an_enrolled_codex_prompt_blocks_when_the_daemon_is_unreachable() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let ran = codex_prompt(
        state.path(),
        "codex-s",
        Some("turn-1"),
        None,
        &[("LIBRA_GOVERNOR_NO_AUTOSPAWN", "1")],
    );
    let reason = assert_block(&ran);
    assert!(
        reason.contains("budget enforcement unavailable: daemon unreachable"),
        "{reason}"
    );
}

#[test]
fn an_enrolled_codex_subagent_prompt_is_not_admitted_and_is_logged() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(denied(SharedBudgetDenyReason::CapExhausted)),
        _ => err("scripted"),
    });
    let ran = codex_prompt(
        state.path(),
        "codex-s",
        Some("turn-1"),
        Some("agent-7"),
        &[],
    );
    assert!(!ran.stdout.contains("\"decision\""), "{}", ran.stdout);
    assert_eq!(fake.kinds(), vec!["preflight".to_string()]);
    let log = daemon_log(state.path());
    assert!(
        log.contains("subagent") && log.contains("not admitted"),
        "{log}"
    );
}

#[test]
fn owner_route_together_with_the_marker_blocks_with_an_explicit_reason() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |_| err("scripted"));
    let ran = codex_prompt(
        state.path(),
        "codex-s",
        Some("turn-1"),
        None,
        &[("LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER", "1")],
    );
    let reason = assert_block(&ran);
    assert!(
        reason.contains("LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER")
            && reason.contains("shared-budget.codex"),
        "{reason}"
    );
    assert!(fake.kinds().is_empty(), "{:?}", fake.requests());
}

#[test]
fn owner_route_without_the_marker_is_untouched() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    let fake = Fake::start(state.path(), |_| err("scripted"));
    let ran = codex_prompt(
        state.path(),
        "codex-s",
        Some("turn-1"),
        None,
        &[("LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER", "1")],
    );
    assert!(!ran.stdout.contains("\"decision\""), "{}", ran.stdout);
    assert!(
        fake.kinds().iter().all(|k| !k.starts_with("shared_budget")),
        "{:?}",
        fake.requests()
    );
}

#[test]
fn an_enrolled_codex_prompt_with_a_blank_or_reserved_session_is_skipped() {
    for session in ["", "   ", "execution-owner-v1:abc"] {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        enrol(state.path());
        let fake = Fake::start(state.path(), |_| {
            reply(denied(SharedBudgetDenyReason::CapExhausted))
        });
        let ran = codex_prompt(state.path(), session, Some("turn-1"), None, &[]);
        assert!(
            !ran.stdout.contains("\"decision\""),
            "{session:?}: {}",
            ran.stdout
        );
        assert!(
            fake.kinds().iter().all(|k| !k.starts_with("shared_budget")),
            "{session:?}: {:?}",
            fake.requests()
        );
    }
}

#[test]
fn an_enrolled_codex_prompt_without_a_turn_id_is_admitted_with_no_prompt_id() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(allowed(vec![])),
        _ => err("scripted"),
    });
    codex_prompt(state.path(), "codex-s", None, None, &[]);
    let admit = &fake.requests()[0]["shared_budget"];
    assert_eq!(admit["provider"], "codex");
    assert!(admit["prompt_id"].is_null(), "{admit}");
}

#[test]
fn the_marker_never_changes_the_claude_admit_bytes() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |_| reply(SharedBudgetOutcome::NotConfigured));
    prompt(state.path(), "claude-s", repo().path(), &[]);
    let admit = &fake.requests()[0]["shared_budget"];
    assert!(admit.get("provider").is_none(), "{admit}");
}

#[test]
fn an_enrolled_codex_stop_sends_settle_turn_before_finalize_and_prints_nothing() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |req| match req {
        Request::SharedBudget { .. } => reply(settled()),
        _ => err("scripted"),
    });
    let ran = codex_stop(
        state.path(),
        &codex_stop_payload("codex-s", Some("turn-1"), None),
    );
    assert_eq!(
        (ran.code, ran.stdout.as_str()),
        (Some(0), ""),
        "{}",
        ran.stderr
    );
    assert_eq!(
        fake.kinds(),
        vec![
            "shared_budget:settle_turn".to_string(),
            "finalize".to_string()
        ]
    );
    let settle = &fake.requests()[0]["shared_budget"];
    assert_eq!(settle["session_id"], "codex-s");
    assert_eq!(settle["turn_id"], "turn-1");
    assert_eq!(settle["transcript_path"], "/h/codex/rollout-1.jsonl");
    assert_eq!(settle["model"], "gpt-5-codex");
    assert!(settle.get("provider").is_none(), "{settle}");
}

#[test]
fn an_enrolled_codex_stop_never_blocks_or_prints_on_a_denial_or_error() {
    for answer in [
        reply(denied(SharedBudgetDenyReason::CapExhausted)),
        err("scripted"),
    ] {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        enrol(state.path());
        let slot = Mutex::new(Some(answer));
        let _fake = Fake::start(state.path(), move |req| {
            if is_settle_turn(req) {
                slot.lock().unwrap().take().unwrap_or_else(|| err("again"))
            } else {
                err("scripted")
            }
        });
        let ran = codex_stop(
            state.path(),
            &codex_stop_payload("codex-s", Some("turn-1"), None),
        );
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), ""));
        assert!(!ran.stderr.contains("decision"), "{}", ran.stderr);
    }
}

#[test]
fn an_enrolled_codex_stop_waits_at_most_five_seconds_for_settle_turn() {
    let state = tempfile::tempdir().unwrap();
    write_budget(state.path(), &config(5_000, ""));
    enrol(state.path());
    let fake = Fake::start(state.path(), |req| {
        if is_settle_turn(req) {
            Answer::Stall
        } else {
            err("scripted")
        }
    });
    let ran = codex_stop(
        state.path(),
        &codex_stop_payload("codex-s", Some("turn-1"), None),
    );
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), ""));
    assert!(
        ran.elapsed < Duration::from_secs(9),
        "a stalled SettleTurn must be bounded: {:?}",
        ran.elapsed
    );
    assert!(
        fake.kinds()
            .contains(&"shared_budget:settle_turn".to_string()),
        "the stalled request was sent: {:?}",
        fake.requests()
    );
    assert!(fake.kinds().contains(&"finalize".to_string()));
}

#[test]
fn an_enrolled_codex_stop_skips_settle_turn_for_subagents_missing_turns_and_bad_sessions() {
    let cases = [
        codex_stop_payload("codex-s", Some("turn-1"), Some("agent-7")),
        codex_stop_payload("codex-s", None, None),
        codex_stop_payload("   ", Some("turn-1"), None),
        codex_stop_payload("execution-owner-v1:abc", Some("turn-1"), None),
    ];
    for payload in cases {
        let state = tempfile::tempdir().unwrap();
        write_budget(state.path(), &config(5_000, ""));
        enrol(state.path());
        let fake = Fake::start(state.path(), |_| err("scripted"));
        let ran = codex_stop(state.path(), &payload);
        assert_eq!((ran.code, ran.stdout.as_str()), (Some(0), ""));
        assert!(
            fake.kinds().iter().all(|k| !k.starts_with("shared_budget")),
            "{payload}: {:?}",
            fake.requests()
        );
    }
}
