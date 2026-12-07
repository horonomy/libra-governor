//! The sync status document, shared by `libra-governor sync status` and the
//! dashboard's `/api/v1/sync` so the two can never disagree. Read-only; it
//! contains counts, states and fixed reason codes, never record content, the
//! installation salt or the credential (`docs/api/libra-local-dashboard-v1.yaml`
//! `SyncResponse`).

use std::collections::BTreeMap;

use libra_governor_domain::sync_record;
use libra_governor_ledger::{LedgerError, LedgerStore, SyncStateRow};
use serde_json::{json, Map, Value};

/// `schema_version` of the records that would be sent.
pub const SCHEMA_VERSION: &str = sync_record::RECORD_SCHEMA_VERSION;

/// Split a stored pause reason (`reason` or `reason:detail`) into the
/// contract's `pause_reason` and `pause_detail`.
pub fn split_reason(stored: Option<&str>) -> (Option<String>, Option<String>) {
    match stored {
        None => (None, None),
        Some(s) => match s.split_once(':') {
            Some((reason, detail)) => (Some(reason.to_string()), Some(detail.to_string())),
            None => (Some(s.to_string()), None),
        },
    }
}

/// The `SyncResponse` fields of the dashboard contract.
pub fn contract_fields(
    st: &SyncStateRow,
    pending: u64,
    dead_lettered: &BTreeMap<String, u64>,
) -> Map<String, Value> {
    let (pause_reason, pause_detail) = split_reason(st.pause_reason.as_deref());
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_string(), v);
    };
    put("sync_state", json!(st.state.as_str()));
    put("schema_version", json!(SCHEMA_VERSION));
    // The digest of THIS build: what `sync approve --expect` must be given.
    put("field_set_digest", json!(sync_record::field_set_digest()));
    put("approved_field_set_digest", json!(st.approved_digest));
    put("outbox_pending", json!(pending));
    // Losses not yet reported to the control plane (already-reported deltas
    // are subtracted on ack; the local ledger keeps no cumulative total).
    put("sync_gap_count", json!(st.gap_count));
    put("pause_reason", json!(pause_reason));
    put("record_conflict", json!(st.record_conflict_count));
    put("dead_lettered", json!(dead_lettered));
    put("batch_conflict", json!(st.batch_conflict_count));
    put("pause_detail", json!(pause_detail));
    put("consecutive_failures", json!(st.consecutive_failures));
    put("last_ack_at", json!(st.last_ack_at));
    put("next_retry_at", json!(st.next_retry_at));
    // Defaults; `with_trust` fills the real values from the state directory.
    put("ca_pinned", json!(false));
    put("ca_fingerprints", json!([]));
    m
}

/// Add the operator trust-anchor fields (ADR-0028 D11): whether an extra CA
/// bundle is stored and usable, and the SHA-256 fingerprint (hex) of each
/// certificate in it. Never the PEM.
pub fn with_trust(doc: &mut Map<String, Value>, ledger_path: &std::path::Path) {
    let fingerprints = libra_governor_daemon::sync_tick::ca_fingerprints(ledger_path);
    doc.insert("ca_pinned".into(), json!(!fingerprints.is_empty()));
    doc.insert("ca_fingerprints".into(), json!(fingerprints));
}

/// Read the document from an open ledger.
pub fn load(store: &LedgerStore) -> Result<Map<String, Value>, LedgerError> {
    let st = store.sync_state()?;
    let pending = store.sync_outbox_pending()?;
    let dead = store.sync_dead_letter_counts()?;
    Ok(contract_fields(&st, pending, &dead))
}

/// The document for an installation that has no ledger yet: sync is off.
pub fn not_enrolled() -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in [
        ("sync_state", json!("not_enrolled")),
        ("schema_version", json!(SCHEMA_VERSION)),
        ("field_set_digest", json!(sync_record::field_set_digest())),
        ("approved_field_set_digest", Value::Null),
        ("outbox_pending", json!(0)),
        ("sync_gap_count", json!(0)),
        ("pause_reason", Value::Null),
        ("record_conflict", json!(0)),
        ("dead_lettered", json!({})),
        ("batch_conflict", json!(0)),
        ("pause_detail", Value::Null),
        ("consecutive_failures", json!(0)),
        ("last_ack_at", Value::Null),
        ("next_retry_at", Value::Null),
        ("ca_pinned", json!(false)),
        ("ca_fingerprints", json!([])),
    ] {
        m.insert(k.to_string(), v);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_reason_splits_into_reason_and_detail() {
        assert_eq!(split_reason(None), (None, None));
        assert_eq!(
            split_reason(Some("operator")),
            (Some("operator".into()), None)
        );
        assert_eq!(
            split_reason(Some("unexpected_response:records_count_invalid")),
            (
                Some("unexpected_response".into()),
                Some("records_count_invalid".into())
            )
        );
    }

    #[test]
    fn the_default_document_is_off_and_carries_the_build_digest() {
        let m = not_enrolled();
        assert_eq!(m["sync_state"], "not_enrolled");
        assert_eq!(m["outbox_pending"], 0);
        assert_eq!(m["field_set_digest"], sync_record::field_set_digest());
        assert!(m["approved_field_set_digest"].is_null());
    }

    #[test]
    fn a_fresh_ledger_reports_the_same_document_as_no_ledger() {
        let store = LedgerStore::open_in_memory().unwrap();
        assert_eq!(load(&store).unwrap(), not_enrolled());
    }

    #[test]
    fn the_document_has_no_secret_or_record_content_keys() {
        let store = LedgerStore::open_in_memory().unwrap();
        let text = serde_json::to_string(&load(&store).unwrap())
            .unwrap()
            .to_lowercase();
        for forbidden in ["salt", "credential", "token", "payload", "endpoint"] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
    }
}
