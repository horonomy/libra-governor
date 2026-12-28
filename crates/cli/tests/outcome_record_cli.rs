//! `libra-governor outcome record` at the command level (HORO-3133 LG02-T06).
//!
//! An external Outcome Provider shells out to this command
//! (`examples/local-providers/report_outcome.sh`), so its exit status is the whole contract:
//! a provider whose outcome was refused must not believe it was recorded. The daemon says what
//! happened in `OutcomeRecordedOutcome`; this drives the real binary against a real daemon and
//! checks the exit status, the reason on stderr and what actually reached the ledger.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Once;

mod support;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra-governor")
}

fn warm_up_binary() {
    static WARM_UP: Once = Once::new();
    WARM_UP.call_once(|| {
        let _ = Command::new(bin())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

fn run(args: &[&str], state: &Path, stdin: &str) -> Output {
    warm_up_binary();
    let mut child = Command::new(bin())
        .args(args)
        .env("LIBRA_GOVERNOR_STATE_DIR", state)
        .env_remove("LIBRA_GOVERNOR_NO_AUTOSPAWN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// Starts a real task through the prompt hook and finishes it through the stop hook, and returns
/// its id.
fn finished_task(state: &Path, repo: &Path) -> String {
    let prompt = serde_json::json!({
        "session_id": "outcome-cli-session",
        "cwd": repo,
        "prompt": "fix the login bug",
    })
    .to_string();
    let output = run(&["hook", "user-prompt-submit"], state, &prompt);
    assert!(output.status.success(), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let context = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let task_id = context
        .split("(task ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .unwrap_or_else(|| panic!("no task id in the preflight context: {context:?}"))
        .to_string();

    let stop = serde_json::json!({"session_id": "outcome-cli-session", "cwd": repo}).to_string();
    let stopped = run(&["hook", "stop"], state, &stop);
    assert!(stopped.status.success(), "{stopped:?}");
    task_id
}

fn record(state: &Path, payload: serde_json::Value) -> Output {
    run(&["outcome", "record"], state, &payload.to_string())
}

fn stdout_state(output: &Output) -> String {
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("stdout was not JSON ({e}): {output:?}"));
    value["state"].as_str().unwrap().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn recorded_rows(state: &Path, task_id: &str) -> i64 {
    let ledger = rusqlite::Connection::open_with_flags(
        state.join("ledger.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    ledger
        .query_row(
            "SELECT COUNT(*) FROM outcome_attestations WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap()
}

const NO_SUCH_UUID: &str = "00000000-0000-4000-8000-000000000001";

#[test]
fn every_refused_outcome_exits_nonzero_with_a_reason_and_only_one_result_is_recorded() {
    let state = support::DaemonState::new();
    let repo = tempfile::tempdir().unwrap();
    let task_id = finished_task(state.path(), repo.path());
    let outcome = |evidence: &str| serde_json::json!({"kind": "completed", "evidence": [evidence]});

    // 1. A normal outcome is recorded.
    let first = record(
        state.path(),
        serde_json::json!({
            "task_id": task_id, "source_id": "provider-a",
            "idempotency_key": "key-1", "outcome": outcome("https://ci.example.test/1"),
        }),
    );
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    assert_eq!(stdout_state(&first), "recorded");

    // 2. The identical resend is a safe replay, not an error.
    let replay = record(
        state.path(),
        serde_json::json!({
            "task_id": task_id, "source_id": "provider-a",
            "idempotency_key": "key-1", "outcome": outcome("https://ci.example.test/1"),
        }),
    );
    assert_eq!(replay.status.code(), Some(0), "{replay:?}");
    assert_eq!(stdout_state(&replay), "duplicate");

    // 3. The same key with different content is refused: not recorded, so not success.
    let reused = record(
        state.path(),
        serde_json::json!({
            "task_id": task_id, "source_id": "provider-a",
            "idempotency_key": "key-1", "outcome": outcome("https://ci.example.test/OTHER"),
        }),
    );
    assert_eq!(stdout_state(&reused), "idempotency_key_reused");
    assert_eq!(reused.status.code(), Some(1), "{reused:?}");
    assert!(
        stderr(&reused).contains("idempotency_key") && stderr(&reused).contains("nothing"),
        "the refusal must say why: {}",
        stderr(&reused)
    );

    // 4. A plan that is not this task's is refused.
    let no_plan = record(
        state.path(),
        serde_json::json!({
            "task_id": task_id, "plan_id": NO_SUCH_UUID, "source_id": "provider-a",
            "idempotency_key": "key-2", "outcome": outcome("https://ci.example.test/2"),
        }),
    );
    assert_eq!(stdout_state(&no_plan), "no_such_plan");
    assert_eq!(no_plan.status.code(), Some(1), "{no_plan:?}");
    assert!(
        stderr(&no_plan).contains("plan"),
        "the refusal must say why: {}",
        stderr(&no_plan)
    );

    // 5. A task that does not exist is refused.
    let no_task = record(
        state.path(),
        serde_json::json!({
            "task_id": NO_SUCH_UUID, "source_id": "provider-a",
            "idempotency_key": "key-3", "outcome": outcome("https://ci.example.test/3"),
        }),
    );
    assert_eq!(stdout_state(&no_task), "no_such_task");
    assert_eq!(no_task.status.code(), Some(1), "{no_task:?}");
    assert!(
        stderr(&no_task).contains("task"),
        "the refusal must say why: {}",
        stderr(&no_task)
    );

    // Only the first outcome reached the ledger: the replay and the three refusals wrote nothing.
    assert_eq!(recorded_rows(state.path(), &task_id), 1);
    state.stop();
}
