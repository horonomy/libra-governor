//! The batch envelope (`schemas/sync/0.2/batch.schema.json`) and the replay
//! digest the control plane compares (`sha256(canonical_json(records))`).

use libra_governor_domain::sync_record::{
    canonical_json, records_digest as digest_of, BATCH_SCHEMA_VERSION,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// A batch holds 1..=100 records (schema, control plane, ADR).
pub const MAX_BATCH_RECORDS: usize = 100;

/// Largest `sync_gap.count` the control plane accepts (int32).
const MAX_GAP_COUNT: u64 = i32::MAX as u64;

/// Slack reserved for the envelope fields when sizing a batch to the cap.
const ENVELOPE_OVERHEAD_BYTES: usize = 1024;

/// Why an envelope could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("a batch needs 1 to 100 records")]
    RecordCount,
    #[error("a stored record payload is not valid JSON")]
    BadPayload,
    #[error("sync_gap since must be set if and only if count is above zero")]
    GapInvariant,
}

/// Inputs of one send attempt. `records` are the outbox payloads exactly as
/// stored (canonical JSON text), so a retry is byte-identical.
#[derive(Debug, Clone)]
pub struct EnvelopeInput<'a> {
    pub installation_id: Uuid,
    pub batch_id: Uuid,
    pub sent_at: &'a str,
    pub field_set_digest: &'a str,
    pub records: &'a [String],
    pub gap_count: u64,
    pub gap_since: Option<&'a str>,
}

/// The wire body and the digest of its `records` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltBatch {
    pub body: Vec<u8>,
    pub records_digest: String,
}

/// Build the canonical-JSON batch body. `sent_at` and `sync_gap` may differ
/// between retries of one `batch_id`: the replay digest covers `records` only.
pub fn build_batch(input: &EnvelopeInput<'_>) -> Result<BuiltBatch, EnvelopeError> {
    if input.records.is_empty() || input.records.len() > MAX_BATCH_RECORDS {
        return Err(EnvelopeError::RecordCount);
    }
    if (input.gap_count > 0) != input.gap_since.is_some() {
        return Err(EnvelopeError::GapInvariant);
    }
    let records: Vec<Value> = input
        .records
        .iter()
        .map(|p| serde_json::from_str::<Value>(p).map_err(|_| EnvelopeError::BadPayload))
        .collect::<Result<_, _>>()?;
    let records = Value::Array(records);
    let records_digest = digest_of(input.records).ok_or(EnvelopeError::BadPayload)?;
    let envelope = json!({
        "schema_version": BATCH_SCHEMA_VERSION,
        "installation_id": input.installation_id.to_string(),
        "batch_id": input.batch_id.to_string(),
        "sent_at": input.sent_at,
        "field_set_digest": input.field_set_digest,
        "records": records,
        // The control plane rejects a count above int32; the delta is a
        // coverage warning, so clamping loses nothing a reader could use.
        "sync_gap": {"count": input.gap_count.min(MAX_GAP_COUNT), "since": input.gap_since},
    });
    Ok(BuiltBatch {
        body: canonical_json(&envelope),
        records_digest,
    })
}

/// How many of the oldest `records` fit one request under `cap_bytes`
/// (at most [`MAX_BATCH_RECORDS`]). Zero means even one does not fit.
pub fn fit_record_count(records: &[String], cap_bytes: usize) -> usize {
    let budget = cap_bytes.saturating_sub(ENVELOPE_OVERHEAD_BYTES);
    let mut used = 0usize;
    let mut n = 0usize;
    for r in records.iter().take(MAX_BATCH_RECORDS) {
        used = used.saturating_add(r.len() + 1);
        if used > budget {
            break;
        }
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    const REC: &str = r#"{"b":1,"a":{"y":2,"x":3}}"#;

    fn input<'a>(records: &'a [String], gap: (u64, Option<&'a str>)) -> EnvelopeInput<'a> {
        EnvelopeInput {
            installation_id: Uuid::nil(),
            batch_id: Uuid::from_u128(1),
            sent_at: "2026-12-04T00:00:00Z",
            field_set_digest: "d".repeat(64).leak(),
            records,
            gap_count: gap.0,
            gap_since: gap.1,
        }
    }

    #[test]
    fn the_body_is_canonical_and_carries_the_envelope_fields() {
        let recs = vec![REC.to_string()];
        let b = build_batch(&input(&recs, (0, None))).unwrap();
        let v: Value = serde_json::from_slice(&b.body).unwrap();
        assert_eq!(v["schema_version"], "libra.sync.batch/0.2");
        assert_eq!(v["sync_gap"]["count"], 0);
        assert!(v["sync_gap"]["since"].is_null());
        assert!(
            v.get("synthetic").is_none(),
            "the Governor never sends synthetic"
        );
        // Compact, sorted: re-serializing the parsed value is byte-identical.
        assert_eq!(b.body, canonical_json(&v));
        assert!(!b.body.contains(&b' '));
    }

    #[test]
    fn the_records_digest_covers_records_only() {
        let recs = vec![REC.to_string(), REC.replace('1', "2")];
        let a = build_batch(&input(&recs, (0, None))).unwrap();
        let mut other = input(&recs, (3, Some("2026-12-04T00:00:00Z")));
        other.sent_at = "2026-12-05T00:00:00Z";
        let b = build_batch(&other).unwrap();
        assert_ne!(a.body, b.body);
        assert_eq!(a.records_digest, b.records_digest);
        let changed = vec![REC.to_string(), REC.replace('1', "9")];
        let c = build_batch(&input(&changed, (0, None))).unwrap();
        assert_ne!(a.records_digest, c.records_digest);
    }

    #[test]
    fn a_retry_with_the_same_inputs_is_byte_identical() {
        let recs = vec![REC.to_string()];
        assert_eq!(
            build_batch(&input(&recs, (0, None))).unwrap(),
            build_batch(&input(&recs, (0, None))).unwrap()
        );
    }

    #[test]
    fn an_enormous_gap_is_clamped_to_the_control_planes_int32_limit() {
        let recs = vec![REC.to_string()];
        let b = build_batch(&input(&recs, (u64::MAX, Some("2026-12-04T00:00:00Z")))).unwrap();
        let v: Value = serde_json::from_slice(&b.body).unwrap();
        assert_eq!(v["sync_gap"]["count"], i32::MAX);
    }

    #[test]
    fn record_count_and_gap_invariants_are_enforced() {
        let none: Vec<String> = vec![];
        assert_eq!(
            build_batch(&input(&none, (0, None))).unwrap_err(),
            EnvelopeError::RecordCount
        );
        let many = vec![REC.to_string(); 101];
        assert_eq!(
            build_batch(&input(&many, (0, None))).unwrap_err(),
            EnvelopeError::RecordCount
        );
        let hundred = vec![REC.to_string(); 100];
        assert!(build_batch(&input(&hundred, (0, None))).is_ok());
        let one = vec![REC.to_string()];
        assert_eq!(
            build_batch(&input(&one, (2, None))).unwrap_err(),
            EnvelopeError::GapInvariant
        );
        assert_eq!(
            build_batch(&input(&one, (0, Some("2026-12-04T00:00:00Z")))).unwrap_err(),
            EnvelopeError::GapInvariant
        );
        let bad = vec!["{not json".to_string()];
        assert_eq!(
            build_batch(&input(&bad, (0, None))).unwrap_err(),
            EnvelopeError::BadPayload
        );
    }

    #[test]
    fn fit_record_count_respects_the_byte_cap_and_the_record_cap() {
        let rec = "x".repeat(1000);
        let recs = vec![rec; 150];
        assert_eq!(fit_record_count(&recs, 512 * 1024), 100);
        let n = fit_record_count(&recs, 10 * 1024);
        assert!(n > 0 && n < 10, "{n}");
        assert_eq!(fit_record_count(&recs, 500), 0);
        assert_eq!(fit_record_count(&[], 512 * 1024), 0);
    }
}
