//! Fictional fixtures shared by the integration tests. Nothing here is a
//! real credential, host or authority.
#![allow(dead_code)]

use corporate_budget::registration::Registration;
use serde_json::{json, Value};

pub const INSTALLATION_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
pub const RESERVE_ID: &str =
    "0f8fad5b-d9cb-469f-a165-70867728950e:7c9e6679-7425-40de-944b-e07fc1f90ae7";

pub fn registration_json(executable: &str) -> Value {
    json!({
        "capability": "corporate_budget_authority",
        "contract_version": "libra.corporate-budget/0.1",
        "registration_id": "acme-ai-budget",
        "connector_id": "com.example.budget-connector",
        "connector_version": "1.2.0",
        "enabled": true,
        "transport": {
            "kind": "oneshot_stdio",
            "executable": executable,
            "args": ["--config", "/opt/example/connector.toml"],
            "environment": {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
        },
        "timeout_ms": 1500,
        "binding": {
            "authority_id": "example-budget-api",
            "pool": {"account_fingerprint": "example-eng", "pool_alias": "ai-coding-usd"},
            "unit": "usd_cents",
            "amount_basis": "libra-list-price-equivalent-usd",
            "max_staleness_secs": 300,
            "lease_secs": 7200
        },
        "trust_mode": "budget_authority",
        "approval": {
            "approved": false,
            "revision": "1",
            "executable_sha256": "",
            "manifest_sha256": "",
            "launch_tuple_sha256": "",
            "runtime_files": [],
            "endpoint_owner": "Example FinOps",
            "consent": {"consented_by": "operator", "recorded_at_reference": "ticket-1"}
        }
    })
}

pub fn registration(executable: &str) -> Registration {
    serde_json::from_value(registration_json(executable)).unwrap()
}

pub fn envelope(with_balance: bool) -> Value {
    let mut envelope = json!({
        "authority_id": "example-budget-api",
        "pool": {"account_fingerprint": "example-eng", "pool_alias": "ai-coding-usd"},
        "scope": {"kind": "team", "id": "eng", "display": "Engineering"},
        "principal": "installation-a",
        "unit": "usd_cents",
        "window": {"id": "2026-11", "kind": "calendar_month",
                   "start": "2026-11-01T00:00:00Z", "end": "2026-12-01T00:00:00Z",
                   "time_zone": "UTC"},
        "as_of": "2026-11-16T12:00:00Z"
    });
    if with_balance {
        envelope["balance"] = json!({
            "limit": "50000", "spent_settled": "12000", "held_active": "3000",
            "spent_other": "500", "remaining": "34500", "version": "812"
        });
    }
    envelope
}

fn frame(op: &str, request_id: Option<&str>, with_balance: bool, result: Value) -> Value {
    let mut frame = json!({
        "contract_version": "libra.corporate-budget/0.1",
        "ok": true,
        "op": op,
        "envelope": envelope(with_balance),
        "result": result
    });
    if let Some(id) = request_id {
        frame["request_id"] = json!(id);
    }
    frame
}

pub fn reserve_granted() -> Value {
    frame(
        "reserve",
        Some(RESERVE_ID),
        true,
        json!({"decision": "granted", "hold_ref": "h-1", "amount": "1000",
               "lease_expires_at": "2026-11-16T14:00:00Z"}),
    )
}

pub fn reserve_denied() -> Value {
    frame(
        "reserve",
        Some(RESERVE_ID),
        true,
        json!({"decision": "denied", "code": "request_fenced"}),
    )
}

pub fn describe() -> Value {
    frame(
        "describe",
        None,
        false,
        json!({"capabilities": {"reserve": true, "settle": true, "release": true,
                                "charge": true, "get": true},
               "accepted_bases": ["libra-list-price-equivalent-usd"],
               "max_hold": "100000"}),
    )
}

pub fn balance() -> Value {
    frame("balance", None, true, json!({}))
}

pub fn settle() -> Value {
    frame(
        "settle",
        Some(RESERVE_ID),
        true,
        json!({"state": "settled", "final": "900", "version": "813"}),
    )
}

pub fn release() -> Value {
    frame(
        "release",
        Some(RESERVE_ID),
        true,
        json!({"state": "unknown_request"}),
    )
}

pub fn charge() -> Value {
    frame(
        "charge",
        Some("7c9e6679-7425-40de-944b-e07fc1f90ae7"),
        true,
        json!({"state": "charged", "version": "814", "window_id": "2026-11"}),
    )
}

pub fn get_granted() -> Value {
    frame(
        "get",
        Some(RESERVE_ID),
        true,
        json!({"state": "granted", "amount": "1000"}),
    )
}

pub fn error(code: &str) -> Value {
    json!({"contract_version": "libra.corporate-budget/0.1", "ok": false,
           "error": {"code": code, "retry": "later"}})
}

pub fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}
