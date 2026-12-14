//! `libra-governor outcome attest` — the operator's authoritative outcome
//! attestation (ADR-0019 §1 "Authentication, in both directions",
//! HORO-2904 PR-3). Exists only under the non-default `trusted-principal`
//! feature; a default build has no such subcommand and `main` answers
//! the argv with its unknown-subcommand exit.
//!
//! Intended invocation, by the human operator only:
//! `sudo -u libra-provider /usr/local/libexec/libra-governor/libra-governor outcome attest`
//! with one JSON object on stdin. The shape is `outcome record`'s minus
//! `source_id`: the provider identity is the pinned config's, never the
//! caller's, so a `source_id` (or any unknown key) is rejected rather
//! than silently ignored.
//!
//! Before writing a byte this command checks that it is itself running as
//! the pinned provider UID from a root/provider-owned executable path, and
//! `connect_verified` checks the server's kernel-attested UID is the
//! provider's. It never spawns a daemon and never reads an env-derived
//! path. It exits 0 only when the daemon answers `Recorded` with the
//! authoritative flag set; anything else is non-zero, so a failed
//! attestation is never silent.

use std::time::Duration;

use libra_governor_daemon::trusted_principal::startup::check_path_chain;
use libra_governor_domain::{ExecutionOutcome, PlanId, TaskId};
use libra_governor_protocol::{OutcomeRecordedOutcome, Request, Response};
use serde::Deserialize;

use crate::{client, trusted_client};

const IO_BUDGET: Duration = Duration::from_secs(10);

/// The stdin JSON shape this command accepts.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttestInput {
    task_id: TaskId,
    #[serde(default)]
    plan_id: Option<PlanId>,
    idempotency_key: String,
    outcome: ExecutionOutcome,
}

/// Returns the process exit code.
pub fn run() -> i32 {
    let mut raw = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw) {
        eprintln!("libra-governor outcome attest: could not read stdin: {e}");
        return 1;
    }
    let input: AttestInput = match serde_json::from_str(&raw) {
        Ok(input) => input,
        Err(e) => {
            eprintln!("libra-governor outcome attest: malformed JSON on stdin: {e}");
            return 1;
        }
    };

    let endpoint = match trusted_client::pinned_endpoint() {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            eprintln!(
                "libra-governor outcome attest: no pinned trusted-principal configuration is \
                 installed on this host; refusing to attest"
            );
            return 1;
        }
        Err(e) => {
            eprintln!("libra-governor outcome attest: {e}");
            return 1;
        }
    };

    if rustix::process::getuid().as_raw() != endpoint.provider_uid()
        || rustix::process::geteuid().as_raw() != endpoint.provider_uid()
    {
        eprintln!(
            "libra-governor outcome attest: must run as the configured provider user \
             (use `sudo -u <provider> <absolute libexec path> outcome attest`)"
        );
        return 1;
    }

    let exe_ok = std::env::current_exe()
        .ok()
        .is_some_and(|exe| check_path_chain(&exe, &[0, endpoint.provider_uid()]).is_ok());
    if !exe_ok {
        eprintln!(
            "libra-governor outcome attest: this executable's path is not root- or \
             provider-owned and non-writable by others; refusing to attest"
        );
        return 1;
    }

    let stream = match trusted_client::connect_verified(&endpoint, IO_BUDGET) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("libra-governor outcome attest: {e}");
            return 1;
        }
    };

    let request = Request::AttestOutcome {
        task_id: input.task_id,
        plan_id: input.plan_id,
        idempotency_key: input.idempotency_key,
        outcome: input.outcome,
    };
    match client::roundtrip(&stream, request) {
        Ok(Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(result)))
            if result.authoritative =>
        {
            match serde_json::to_string(&OutcomeRecordedOutcome::Recorded(result)) {
                Ok(json) => println!("{json}"),
                Err(_) => println!("recorded (authoritative)"),
            }
            0
        }
        Ok(Response::OutcomeRecorded(other)) => {
            eprintln!(
                "libra-governor outcome attest: not recorded as authoritative: {}",
                serde_json::to_string(&other).unwrap_or_else(|_| format!("{other:?}"))
            );
            1
        }
        Ok(other) => {
            eprintln!("libra-governor outcome attest: unexpected daemon response: {other:?}");
            1
        }
        Err(e) => {
            eprintln!("libra-governor outcome attest: request failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_json(extra: &str) -> String {
        format!(
            r#"{{
                "task_id": "{}",
                "idempotency_key": "operator-attest-1",
                "outcome": {{"kind": "completed", "evidence": ["https://ci.example.com/runs/42"]}}
                {extra}
            }}"#,
            TaskId::new()
        )
    }

    #[test]
    fn attest_input_deserializes_the_record_shape_without_source_id() {
        let input: AttestInput = serde_json::from_str(&base_json("")).unwrap();
        assert_eq!(input.idempotency_key, "operator-attest-1");
        assert!(input.plan_id.is_none());
        assert!(matches!(input.outcome, ExecutionOutcome::Completed { .. }));
    }

    #[test]
    fn attest_input_rejects_a_caller_supplied_source_id() {
        let result: Result<AttestInput, _> =
            serde_json::from_str(&base_json(r#", "source_id": "operator:lg-provider""#));
        assert!(result.is_err());
    }
}
