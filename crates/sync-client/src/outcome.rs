//! Classification of one delivery attempt (ADR-0028 D9 table, control-plane
//! `docs/api/ingest.md`). Pure: takes a status, headers and body and returns
//! what the outbox must do. No variant carries record content or a credential.

use std::time::Duration;

use serde_json::Value;

/// Server status of one record inside a `200` batch response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStatus {
    Accepted,
    Duplicate,
    Rejected,
    Conflict,
}

/// One record's result. `reason` is a sanitized fixed code, never input text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordResult {
    pub index: usize,
    pub record_id: Option<String>,
    pub status: RecordStatus,
    pub reason: Option<String>,
}

/// Why delivery must pause until the operator acts (state `paused_delivery`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseReason {
    CredentialRejected,
    InstallationMismatch,
    SchemaVersionUnsupported,
    FieldSetDigestRejected,
    /// Any other `422`, other `4xx`, or a malformed `200`. The server's fixed
    /// code (sanitized) is the detail.
    UnexpectedResponse(String),
    RedirectRefused,
    DestinationRefused,
    BatchConflict,
}

impl PauseReason {
    /// The `sync_state.pause_reason` text.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CredentialRejected => "credential_rejected",
            Self::InstallationMismatch => "installation_mismatch",
            Self::SchemaVersionUnsupported => "schema_version_unsupported",
            Self::FieldSetDigestRejected => "field_set_digest_rejected",
            Self::UnexpectedResponse(_) => "unexpected_response",
            Self::RedirectRefused => "redirect_refused",
            Self::DestinationRefused => "destination_refused",
            Self::BatchConflict => "batch_conflict",
        }
    }
}

/// Why an attempt is retried with backoff (never pauses on its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    NetworkUnreachable,
    Timeout,
    /// `429`.
    RateLimited,
    /// `5xx`, including `500 ingest_failed` and `503 ingest_busy` (D-4).
    ServerError,
}

impl RetryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NetworkUnreachable => "network_unreachable",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
        }
    }
}

/// What one attempt means for the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOutcome {
    /// `200`: a result per record, validated against the sent batch.
    Results(Vec<RecordResult>),
    /// `409`: the same `batch_id` was stored with different records. Re-batch
    /// under a fresh `batch_id`; pause after three in a row.
    BatchConflict,
    /// Keep the rows and try again after the backoff.
    Retry {
        reason: RetryReason,
        retry_after: Option<Duration>,
        /// The server's fixed detail code, when it sent one.
        detail: Option<String>,
    },
    /// Keep the rows and stop delivering until the operator resumes.
    Pause(PauseReason),
}

/// What was sent, so a `200` can be checked against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentBatch {
    pub batch_id: String,
    pub record_count: usize,
}

/// A fixed server code: lower-case ASCII, digits and `_`, at most 64 bytes.
/// Anything else (which could carry input text) becomes `invalid_code`.
pub(crate) fn fixed_code(raw: &str) -> String {
    let ok = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        raw.to_string()
    } else {
        "invalid_code".to_string()
    }
}

fn detail_code(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("detail")?.as_str().map(fixed_code)
}

fn unexpected(detail: impl Into<String>) -> BatchOutcome {
    BatchOutcome::Pause(PauseReason::UnexpectedResponse(detail.into()))
}

fn parse_status(s: &str) -> Option<RecordStatus> {
    match s {
        "accepted" => Some(RecordStatus::Accepted),
        "duplicate" => Some(RecordStatus::Duplicate),
        "rejected" => Some(RecordStatus::Rejected),
        "conflict" => Some(RecordStatus::Conflict),
        _ => None,
    }
}

fn parse_results(body: &[u8], sent: &SentBatch) -> Option<Vec<RecordResult>> {
    let v: Value = serde_json::from_slice(body).ok()?;
    if v.get("batch_id")?.as_str()? != sent.batch_id {
        return None;
    }
    let items = v.get("results")?.as_array()?;
    if items.len() != sent.record_count {
        return None;
    }
    let mut seen = vec![false; sent.record_count];
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let index = usize::try_from(item.get("index")?.as_u64()?).ok()?;
        if index >= sent.record_count || std::mem::replace(&mut seen[index], true) {
            return None;
        }
        // A present record_id must be a canonical UUID; anything else (which
        // could carry arbitrary text) makes the whole response malformed.
        let record_id = match item.get("record_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_canonical_uuid(s) => Some(s.clone()),
            Some(_) => return None,
        };
        out.push(RecordResult {
            index,
            record_id,
            status: parse_status(item.get("status")?.as_str()?)?,
            reason: item.get("reason").and_then(Value::as_str).map(fixed_code),
        });
    }
    out.sort_by_key(|r| r.index);
    Some(out)
}

fn is_canonical_uuid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|u| u.hyphenated().to_string() == s)
}

fn parse_retry_after(raw: Option<&str>) -> Option<Duration> {
    let secs: u64 = raw?.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// Map one HTTP response to an outcome.
pub fn classify_response(
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
    sent: &SentBatch,
) -> BatchOutcome {
    match status {
        200 => match parse_results(body, sent) {
            Some(results) => BatchOutcome::Results(results),
            None => unexpected("malformed_ok_response"),
        },
        409 => BatchOutcome::BatchConflict,
        401 => BatchOutcome::Pause(PauseReason::CredentialRejected),
        403 => BatchOutcome::Pause(PauseReason::InstallationMismatch),
        422 => match detail_code(body).as_deref() {
            Some("schema_version_unsupported") => {
                BatchOutcome::Pause(PauseReason::SchemaVersionUnsupported)
            }
            Some("field_set_digest_rejected") => {
                BatchOutcome::Pause(PauseReason::FieldSetDigestRejected)
            }
            Some(other) => unexpected(other),
            None => unexpected("unknown_422"),
        },
        429 | 500..=599 => BatchOutcome::Retry {
            reason: if status == 429 {
                RetryReason::RateLimited
            } else {
                RetryReason::ServerError
            },
            retry_after: parse_retry_after(retry_after),
            detail: detail_code(body),
        },
        300..=399 => BatchOutcome::Pause(PauseReason::RedirectRefused),
        _ => unexpected(format!("http_{status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(n: usize) -> SentBatch {
        SentBatch {
            batch_id: "b-1".into(),
            record_count: n,
        }
    }

    fn ok_body(statuses: &[&str]) -> Vec<u8> {
        let results: Vec<Value> = statuses
            .iter()
            .enumerate()
            .map(|(i, s)| {
                serde_json::json!({"index": i, "record_id": format!("00000000-0000-4000-8000-00000000000{i}"), "status": s,
                    "reason": if *s == "rejected" { Some("gj3_mismatch") } else { None }})
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({"batch_id": "b-1", "results": results})).unwrap()
    }

    #[test]
    fn a_200_maps_each_record_status() {
        let out = classify_response(
            200,
            None,
            &ok_body(&["accepted", "duplicate", "rejected", "conflict"]),
            &sent(4),
        );
        let BatchOutcome::Results(r) = out else {
            panic!("{out:?}")
        };
        let statuses: Vec<_> = r.iter().map(|x| x.status).collect();
        assert_eq!(
            statuses,
            [
                RecordStatus::Accepted,
                RecordStatus::Duplicate,
                RecordStatus::Rejected,
                RecordStatus::Conflict
            ]
        );
        assert_eq!(r[2].reason.as_deref(), Some("gj3_mismatch"));
    }

    #[test]
    fn a_malformed_200_pauses_instead_of_acking() {
        let cases: Vec<Vec<u8>> = vec![
            b"not json".to_vec(),
            ok_body(&["accepted"]),                       // wrong count for 2
            br#"{"batch_id":"other","results":[]}"#.to_vec(),
            br#"{"batch_id":"b-1","results":[{"index":0,"status":"accepted"},{"index":0,"status":"accepted"}]}"#.to_vec(),
            br#"{"batch_id":"b-1","results":[{"index":0,"status":"accepted"},{"index":5,"status":"accepted"}]}"#.to_vec(),
            br#"{"batch_id":"b-1","results":[{"index":0,"status":"stored"},{"index":1,"status":"accepted"}]}"#.to_vec(),
        ];
        for body in cases {
            let out = classify_response(200, None, &body, &sent(2));
            assert_eq!(
                out,
                BatchOutcome::Pause(PauseReason::UnexpectedResponse(
                    "malformed_ok_response".into()
                )),
                "{}",
                String::from_utf8_lossy(&body)
            );
        }
    }

    #[test]
    fn a_non_uuid_record_id_makes_the_response_malformed() {
        let ok = br#"{"batch_id":"b-1","results":[{"index":0,"record_id":"727ffc20-3f8c-50b6-8897-c8b371328f89","status":"accepted"}]}"#;
        assert!(matches!(
            classify_response(200, None, ok, &sent(1)),
            BatchOutcome::Results(_)
        ));
        for bad in [
            r#""not-a-uuid""#,
            r#""727FFC20-3F8C-50B6-8897-C8B371328F89""#,
            r#""secret-token-value""#,
            "5",
            r#"{"x":1}"#,
        ] {
            let body = format!(
                r#"{{"batch_id":"b-1","results":[{{"index":0,"record_id":{bad},"status":"accepted"}}]}}"#
            );
            assert_eq!(
                classify_response(200, None, body.as_bytes(), &sent(1)),
                BatchOutcome::Pause(PauseReason::UnexpectedResponse(
                    "malformed_ok_response".into()
                )),
                "{bad}"
            );
        }
    }

    #[test]
    fn results_are_returned_in_index_order() {
        let body = br#"{"batch_id":"b-1","results":[{"index":1,"status":"duplicate"},{"index":0,"status":"accepted"}]}"#;
        let BatchOutcome::Results(r) = classify_response(200, None, body, &sent(2)) else {
            panic!()
        };
        assert_eq!((r[0].index, r[1].index), (0, 1));
    }

    #[test]
    fn the_batch_level_codes_map_per_the_d9_table() {
        let s = sent(1);
        assert_eq!(
            classify_response(409, None, b"", &s),
            BatchOutcome::BatchConflict
        );
        assert_eq!(
            classify_response(401, None, b"", &s),
            BatchOutcome::Pause(PauseReason::CredentialRejected)
        );
        assert_eq!(
            classify_response(403, None, b"", &s),
            BatchOutcome::Pause(PauseReason::InstallationMismatch)
        );
        assert_eq!(
            classify_response(302, None, b"", &s),
            BatchOutcome::Pause(PauseReason::RedirectRefused)
        );
        assert_eq!(
            classify_response(404, None, b"", &s),
            BatchOutcome::Pause(PauseReason::UnexpectedResponse("http_404".into()))
        );
    }

    #[test]
    fn a_422_pauses_with_the_servers_fixed_code() {
        let s = sent(1);
        let body = |d: &str| format!(r#"{{"detail":"{d}"}}"#).into_bytes();
        assert_eq!(
            classify_response(422, None, &body("schema_version_unsupported"), &s),
            BatchOutcome::Pause(PauseReason::SchemaVersionUnsupported)
        );
        assert_eq!(
            classify_response(422, None, &body("field_set_digest_rejected"), &s),
            BatchOutcome::Pause(PauseReason::FieldSetDigestRejected)
        );
        assert_eq!(
            classify_response(422, None, &body("records_count_invalid"), &s),
            BatchOutcome::Pause(PauseReason::UnexpectedResponse(
                "records_count_invalid".into()
            ))
        );
        // A detail that could carry input text is replaced, never echoed.
        assert_eq!(
            classify_response(422, None, &body("Bad Value: secret-token"), &s),
            BatchOutcome::Pause(PauseReason::UnexpectedResponse("invalid_code".into()))
        );
        assert_eq!(
            classify_response(422, None, br#"{"detail":[{"msg":"x"}]}"#, &s),
            BatchOutcome::Pause(PauseReason::UnexpectedResponse("unknown_422".into()))
        );
    }

    #[test]
    fn rate_limit_and_server_errors_back_off_and_never_pause() {
        let s = sent(1);
        for code in [429u16, 500, 502, 503, 599] {
            let out = classify_response(code, Some("30"), br#"{"detail":"ingest_busy"}"#, &s);
            let BatchOutcome::Retry {
                reason,
                retry_after,
                detail,
            } = out
            else {
                panic!("{code}: {out:?}")
            };
            assert_eq!(
                reason,
                if code == 429 {
                    RetryReason::RateLimited
                } else {
                    RetryReason::ServerError
                }
            );
            assert_eq!(retry_after, Some(Duration::from_secs(30)));
            assert_eq!(detail.as_deref(), Some("ingest_busy"));
        }
        // An unparseable Retry-After is ignored.
        let BatchOutcome::Retry { retry_after, .. } =
            classify_response(503, Some("Wed, 21 Oct 2026"), b"", &s)
        else {
            panic!()
        };
        assert_eq!(retry_after, None);
    }

    #[test]
    fn pause_reason_texts_are_the_state_vocabulary() {
        assert_eq!(
            PauseReason::CredentialRejected.as_str(),
            "credential_rejected"
        );
        assert_eq!(
            PauseReason::InstallationMismatch.as_str(),
            "installation_mismatch"
        );
        assert_eq!(PauseReason::BatchConflict.as_str(), "batch_conflict");
        assert_eq!(
            PauseReason::DestinationRefused.as_str(),
            "destination_refused"
        );
        assert_eq!(PauseReason::RedirectRefused.as_str(), "redirect_refused");
        assert_eq!(
            PauseReason::UnexpectedResponse("x".into()).as_str(),
            "unexpected_response"
        );
        assert_eq!(
            RetryReason::NetworkUnreachable.as_str(),
            "network_unreachable"
        );
    }
}
