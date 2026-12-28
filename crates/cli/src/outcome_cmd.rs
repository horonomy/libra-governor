//! `libra-governor outcome record` — pushes an outcome attestation for a
//! task over the daemon's existing Unix socket (HORO-1174).
//!
//! Reads one JSON object from stdin, same convention as every `hook`
//! subcommand (see `crates/cli/src/hook.rs` module docs): a stdin/stdout
//! contract, not flags, and no independent policy logic — this command is
//! a thin, deterministic translation from a JSON payload to
//! `Request::RecordOutcome`. This is the CLI entry point
//! `examples/local-providers/report_outcome.sh` drives; an external
//! Outcome Provider is expected to shell out to
//! `libra-governor outcome record` rather than speak the wire protocol
//! directly.
//!
//! Exit status is the provider's whole contract: `0` when the outcome was recorded or is an
//! identical replay of one already recorded; `1`, with the reason on stderr and the daemon's
//! state still printed on stdout, when the daemon refused it (no such task, no such plan for
//! the task, or an idempotency key already used with different content) or could not be
//! reached. A refusal writes nothing (HORO-3168).

use libra_governor_domain::{ExecutionOutcome, PlanId, TaskId};
use libra_governor_protocol::{OutcomeRecordedOutcome, Request, Response};
use serde::Deserialize;

use crate::client;

/// The stdin JSON shape this command accepts.
#[derive(Debug, Deserialize)]
struct OutcomeInput {
    task_id: TaskId,
    #[serde(default)]
    plan_id: Option<PlanId>,
    source_id: String,
    idempotency_key: String,
    outcome: ExecutionOutcome,
}

pub fn run() {
    let mut raw = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw) {
        eprintln!("libra-governor outcome record: could not read stdin: {e}");
        std::process::exit(1);
    }

    let input: OutcomeInput = match serde_json::from_str(&raw) {
        Ok(input) => input,
        Err(e) => {
            eprintln!("libra-governor outcome record: malformed JSON on stdin: {e}");
            std::process::exit(1);
        }
    };

    let socket_path = match libra_governor_daemon::paths::socket_path() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("libra-governor outcome record: could not resolve state dir: {e}");
            std::process::exit(1);
        }
    };

    let stream = match client::ensure_daemon_connection(&socket_path) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("libra-governor outcome record: daemon unavailable: {e}");
            std::process::exit(1);
        }
    };

    let request = Request::RecordOutcome {
        task_id: input.task_id,
        plan_id: input.plan_id,
        source_id: input.source_id,
        idempotency_key: input.idempotency_key,
        outcome: input.outcome,
        // The manual CLI stays non-authoritative-only evidence/diagnostics
        // (HORO-1727 Decision 3) — it has no secret to sign with, so this
        // is never anything but `None`.
        signed_claim: None,
    };

    match client::roundtrip(&stream, request) {
        Ok(Response::OutcomeRecorded(outcome)) => {
            print_result(&outcome);
            if let Some(reason) = refusal_reason(&outcome) {
                eprintln!("libra-governor outcome record: {reason}");
                std::process::exit(1);
            }
        }
        Ok(other) => {
            eprintln!("libra-governor outcome record: unexpected daemon response: {other:?}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("libra-governor outcome record: request failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Why the daemon refused the outcome, or `None` when it was recorded or is a safe replay of
/// what was already recorded. The caller is an external provider that reads the exit status, so
/// every refusal (nothing written) must be a failure (HORO-3168): only `NoSuchTask` used to be.
fn refusal_reason(outcome: &OutcomeRecordedOutcome) -> Option<&'static str> {
    match outcome {
        OutcomeRecordedOutcome::Recorded(_) | OutcomeRecordedOutcome::Duplicate => None,
        OutcomeRecordedOutcome::NoSuchTask => Some("refused: no such task; nothing was recorded"),
        OutcomeRecordedOutcome::NoSuchPlan => {
            Some("refused: plan_id does not name a plan of this task; nothing was recorded")
        }
        OutcomeRecordedOutcome::IdempotencyKeyReused => Some(
            "refused: this idempotency_key was already recorded with different content; \
             a correction needs a new idempotency_key; nothing was recorded",
        ),
    }
}

fn print_result(outcome: &OutcomeRecordedOutcome) {
    match serde_json::to_string(outcome) {
        Ok(json) => println!("{json}"),
        Err(_) => println!("{outcome:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recorded_outcome_or_an_identical_replay_is_not_a_refusal() {
        assert!(refusal_reason(&OutcomeRecordedOutcome::Duplicate).is_none());
        for refused in [
            OutcomeRecordedOutcome::NoSuchTask,
            OutcomeRecordedOutcome::NoSuchPlan,
            OutcomeRecordedOutcome::IdempotencyKeyReused,
        ] {
            let reason = refusal_reason(&refused).expect("a refusal must have a reason");
            assert!(reason.contains("nothing was recorded"), "{reason}");
        }
    }

    #[test]
    fn outcome_input_deserializes_a_real_provider_shape() {
        let json = format!(
            r#"{{
                "task_id": "{}",
                "source_id": "example-provider",
                "idempotency_key": "ci-run-42",
                "outcome": {{"kind": "completed", "evidence": ["https://ci.example.com/runs/42"]}}
            }}"#,
            TaskId::new()
        );
        let input: OutcomeInput = serde_json::from_str(&json).unwrap();
        assert_eq!(input.source_id, "example-provider");
        assert!(input.plan_id.is_none());
        assert!(matches!(input.outcome, ExecutionOutcome::Completed { .. }));
    }
}
