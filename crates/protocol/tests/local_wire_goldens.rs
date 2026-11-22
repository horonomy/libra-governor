//! R11(b), HORO-2570: for these sample messages, with no `enterprise` block,
//! the local shared-budget wire is byte-identical to v0.0.4/main (`42537c4`).
//! The samples cover requests, outcomes and a populated status; they do not
//! enumerate every variant, so this pins what it names and nothing more.
//!
//! Each input is a v24-shaped message. It must still parse, and re-serialise
//! to exactly the expected bytes, which were captured by running the same
//! round trip on `42537c4` (see `CAPTURE` below and the acceptance matrix).
//! A new field emitted on the local path, a renamed tag or a reordered field
//! fails here. Ledger effects of the local path are covered separately.

use libra_governor_protocol::{SharedBudgetOutcome, SharedBudgetRequest, SharedBudgetStatus};

const NIL: &str = "00000000-0000-0000-0000-000000000000";

fn request_inputs() -> Vec<(&'static str, String)> {
    vec![
        (
            "admit",
            r#"{"op":"admit","session_id":"s","agent_id":null,"prompt_id":"p"}"#.into(),
        ),
        (
            "check",
            r#"{"op":"check","session_id":"s","agent_id":"a"}"#.into(),
        ),
        (
            "charge_agent",
            r#"{"op":"charge_agent","session_id":"s","agent_id":null,"amount_usd_cents":5,"idempotency_key":"k","charge_source":"subagent_transcript","event_time":null}"#.into(),
        ),
    ]
}

fn outcome_inputs() -> Vec<(&'static str, String)> {
    vec![
        ("not_configured", r#"{"outcome":"not_configured"}"#.into()),
        (
            "allowed",
            format!(
                r#"{{"outcome":"allowed","reservation_id":"{NIL}","pool_id":"monthly-2026-11","hold_usd_cents":100,"hold_reused":false,"executor_kind":"agent_absent","remaining_usd_cents":900,"period_end":"2026-12-01T00:00:00Z","warnings":[],"warnings_unavailable":false}}"#
            ),
        ),
        (
            "denied_cap_exhausted",
            r#"{"outcome":"denied","reason":"cap_exhausted","remaining_usd_cents":3,"period_end":"2026-12-01T00:00:00Z","detail":null}"#.into(),
        ),
        (
            "allowed_with_warning",
            format!(
                r#"{{"outcome":"allowed","reservation_id":"{NIL}","pool_id":"monthly-2026-11","hold_usd_cents":100,"hold_reused":true,"executor_kind":"agent","remaining_usd_cents":-5,"period_end":"2026-12-01T00:00:00Z","warnings":[{{"scope":"per_agent","session_id":"s","agent_id":"a","used_plus_reserved_usd_cents":900,"threshold_usd_cents":800}}],"warnings_unavailable":true}}"#
            ),
        ),
        (
            "denied_config_invalid",
            r#"{"outcome":"denied","reason":"config_invalid","remaining_usd_cents":null,"period_end":null,"detail":"bad"}"#.into(),
        ),
        (
            "denied_clock_anomaly",
            r#"{"outcome":"denied","reason":"clock_anomaly","remaining_usd_cents":null,"period_end":null,"detail":null}"#.into(),
        ),
        (
            "denied_gateway_unavailable",
            r#"{"outcome":"denied","reason":"gateway_unavailable","remaining_usd_cents":1,"period_end":"2026-12-01T00:00:00Z","detail":null}"#.into(),
        ),
        (
            "charged",
            format!(
                r#"{{"outcome":"charged","reservation_id":"{NIL}","pool_id":"monthly-2026-11","amount_usd_cents":5,"already_charged":false,"executor_kind":"unattributed","remaining_usd_cents":895,"overrun_usd_cents":0,"capacity_known":true,"event_time_clamped":false}}"#
            ),
        ),
        (
            "refused",
            r#"{"outcome":"refused","reason":"empty_session_id"}"#.into(),
        ),
        (
            "checked",
            r#"{"outcome":"checked","state":"available","remaining_usd_cents":900,"period_end":"2026-12-01T00:00:00Z"}"#.into(),
        ),
    ]
}

fn populated_status_input() -> String {
    r#"{"basis":"b","guarantee":"g","scope":"s","config_state":"valid","config_invalid_reason":null,"config_drift":"changed","config_changed_since_start":true,"config_path":"/p","config_permissions_note":"n","config":{"monthly_cap_usd_cents":1000,"time_zone":"UTC","turn_hold_usd_cents":10,"soft_limit_per_session_usd_cents":500,"soft_limit_per_agent_usd_cents":null,"subagent_unmeasured_charge_usd_cents":7,"pricing_override_count":2},"clock_anomaly":false,"future_pool_detected":null,"period":{"pool_id":"monthly-2026-11","start":"2026-11-01T00:00:00Z","end":"2026-12-01T00:00:00Z"},"pool_exists":true,"capacity_known":true,"used_usd_cents":40,"reserved_usd_cents":10,"remaining_usd_cents":950,"executors":[{"session_id":"s","agent_id":"a","executor_kind":"agent","used_usd_cents":40,"reserved_usd_cents":10}],"warnings":[{"scope":"per_session","session_id":"s","agent_id":null,"used_plus_reserved_usd_cents":50,"threshold_usd_cents":40}],"unpriced_models":["m"],"enforcement":"hooks"}"#.into()
}

fn status_input() -> String {
    r#"{"basis":"b","guarantee":"g","scope":"s","config_state":"valid","config_invalid_reason":null,"config_drift":"none","config_changed_since_start":false,"config_path":null,"config_permissions_note":null,"config":null,"clock_anomaly":false,"future_pool_detected":null,"period":null,"pool_exists":false,"capacity_known":true,"used_usd_cents":0,"reserved_usd_cents":0,"remaining_usd_cents":null,"executors":[],"warnings":[]}"#.into()
}

fn roundtrip_all() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, input) in request_inputs() {
        let v: SharedBudgetRequest = serde_json::from_str(&input).unwrap();
        out.push((
            format!("request.{name}"),
            serde_json::to_string(&v).unwrap(),
        ));
    }
    for (name, input) in outcome_inputs() {
        let v: SharedBudgetOutcome = serde_json::from_str(&input).unwrap();
        out.push((
            format!("outcome.{name}"),
            serde_json::to_string(&v).unwrap(),
        ));
    }
    let v: SharedBudgetStatus = serde_json::from_str(&status_input()).unwrap();
    out.push(("status".into(), serde_json::to_string(&v).unwrap()));
    let v: SharedBudgetStatus = serde_json::from_str(&populated_status_input()).unwrap();
    out.push((
        "status_populated".into(),
        serde_json::to_string(&v).unwrap(),
    ));
    out
}

/// Bytes captured by running this round trip on 42537c4 (v0.0.4 main), before
/// any HORO-2570 change; they are identical on the integration head.
const BASE_BYTES: &[(&str, &str)] = &[
    (
        "request.admit",
        r#"{"op":"admit","session_id":"s","agent_id":null,"prompt_id":"p"}"#,
    ),
    (
        "request.check",
        r#"{"op":"check","session_id":"s","agent_id":"a"}"#,
    ),
    (
        "request.charge_agent",
        r#"{"op":"charge_agent","session_id":"s","agent_id":null,"amount_usd_cents":5,"idempotency_key":"k","charge_source":"subagent_transcript","event_time":null}"#,
    ),
    ("outcome.not_configured", r#"{"outcome":"not_configured"}"#),
    (
        "outcome.allowed",
        r#"{"outcome":"allowed","reservation_id":"00000000-0000-0000-0000-000000000000","pool_id":"monthly-2026-11","hold_usd_cents":100,"hold_reused":false,"executor_kind":"agent_absent","remaining_usd_cents":900,"period_end":"2026-12-01T00:00:00Z","warnings":[],"warnings_unavailable":false}"#,
    ),
    (
        "outcome.denied_cap_exhausted",
        r#"{"outcome":"denied","reason":"cap_exhausted","remaining_usd_cents":3,"period_end":"2026-12-01T00:00:00Z","detail":null}"#,
    ),
    (
        "outcome.allowed_with_warning",
        r#"{"outcome":"allowed","reservation_id":"00000000-0000-0000-0000-000000000000","pool_id":"monthly-2026-11","hold_usd_cents":100,"hold_reused":true,"executor_kind":"agent","remaining_usd_cents":-5,"period_end":"2026-12-01T00:00:00Z","warnings":[{"scope":"per_agent","session_id":"s","agent_id":"a","used_plus_reserved_usd_cents":900,"threshold_usd_cents":800}],"warnings_unavailable":true}"#,
    ),
    (
        "outcome.denied_config_invalid",
        r#"{"outcome":"denied","reason":"config_invalid","remaining_usd_cents":null,"period_end":null,"detail":"bad"}"#,
    ),
    (
        "outcome.denied_clock_anomaly",
        r#"{"outcome":"denied","reason":"clock_anomaly","remaining_usd_cents":null,"period_end":null,"detail":null}"#,
    ),
    (
        "outcome.denied_gateway_unavailable",
        r#"{"outcome":"denied","reason":"gateway_unavailable","remaining_usd_cents":1,"period_end":"2026-12-01T00:00:00Z","detail":null}"#,
    ),
    (
        "outcome.charged",
        r#"{"outcome":"charged","reservation_id":"00000000-0000-0000-0000-000000000000","pool_id":"monthly-2026-11","amount_usd_cents":5,"already_charged":false,"executor_kind":"unattributed","remaining_usd_cents":895,"overrun_usd_cents":0,"capacity_known":true,"event_time_clamped":false}"#,
    ),
    (
        "outcome.refused",
        r#"{"outcome":"refused","reason":"empty_session_id"}"#,
    ),
    (
        "outcome.checked",
        r#"{"outcome":"checked","state":"available","remaining_usd_cents":900,"period_end":"2026-12-01T00:00:00Z"}"#,
    ),
    (
        "status",
        r#"{"basis":"b","guarantee":"g","scope":"s","config_state":"valid","config_invalid_reason":null,"config_drift":"none","config_changed_since_start":false,"config_path":null,"config_permissions_note":null,"config":null,"clock_anomaly":false,"future_pool_detected":null,"period":null,"pool_exists":false,"capacity_known":true,"used_usd_cents":0,"reserved_usd_cents":0,"remaining_usd_cents":null,"executors":[],"warnings":[],"unpriced_models":[],"transcript_binding_mismatches":0,"transcript_unverified":0,"unmeasured_settlements":0,"unmeasured_charges":0,"id_less_records":0,"foreign_lines":0,"sweep_deferred_files":0,"future_timestamp_settlements":0,"enforcement":"hooks","gateway_in_flight":0,"truncated_settles":0,"input_bound_violations":0,"unrouted_sessions":0,"orphans_booked":0}"#,
    ),
    (
        "status_populated",
        r#"{"basis":"b","guarantee":"g","scope":"s","config_state":"valid","config_invalid_reason":null,"config_drift":"changed","config_changed_since_start":true,"config_path":"/p","config_permissions_note":"n","config":{"monthly_cap_usd_cents":1000,"time_zone":"UTC","turn_hold_usd_cents":10,"soft_limit_per_session_usd_cents":500,"soft_limit_per_agent_usd_cents":null,"subagent_unmeasured_charge_usd_cents":7,"pricing_override_count":2},"clock_anomaly":false,"future_pool_detected":null,"period":{"pool_id":"monthly-2026-11","start":"2026-11-01T00:00:00Z","end":"2026-12-01T00:00:00Z"},"pool_exists":true,"capacity_known":true,"used_usd_cents":40,"reserved_usd_cents":10,"remaining_usd_cents":950,"executors":[{"session_id":"s","agent_id":"a","executor_kind":"agent","used_usd_cents":40,"reserved_usd_cents":10}],"warnings":[{"scope":"per_session","session_id":"s","agent_id":null,"used_plus_reserved_usd_cents":50,"threshold_usd_cents":40}],"unpriced_models":["m"],"transcript_binding_mismatches":0,"transcript_unverified":0,"unmeasured_settlements":0,"unmeasured_charges":0,"id_less_records":0,"foreign_lines":0,"sweep_deferred_files":0,"future_timestamp_settlements":0,"enforcement":"hooks","gateway_in_flight":0,"truncated_settles":0,"input_bound_violations":0,"unrouted_sessions":0,"orphans_booked":0}"#,
    ),
];

#[test]
fn the_local_wire_is_byte_identical_to_main_without_an_enterprise_block() {
    let now = roundtrip_all();
    assert_eq!(now.len(), BASE_BYTES.len());
    for ((name, bytes), (want_name, want)) in now.iter().zip(BASE_BYTES) {
        assert_eq!(name, want_name);
        assert_eq!(bytes, want, "{name}: the local wire bytes changed");
    }
}

/// CAPTURE: `cargo test -p libra-governor-protocol --test local_wire_goldens
/// capture -- --ignored --nocapture` prints the current bytes.
#[test]
#[ignore]
fn capture() {
    for (name, bytes) in roundtrip_all() {
        println!("GOLDEN {name} {bytes}");
    }
}
