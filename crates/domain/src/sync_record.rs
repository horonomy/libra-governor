//! The metadata-sync task record (`SyncTaskRecordV1`), its identifiers and the
//! `field_set_digest` (ADR-0028 D6 and D10, `schemas/sync/0.2`). The type name
//! is the Rust type's first generation; it carries the wire schema 0.2.
//!
//! The record is a closed type: every struct is `deny_unknown_fields` and the
//! only way to build one is [`SyncTaskRecordV1::build`], which takes the
//! allowlisted facts and nothing else. There is no path from a prompt, source
//! text, tool output, file path, repository, branch, hostname or OS user to a
//! record field, because no such field exists. Identifiers that could be
//! guessed from local data are opaque (HMAC with an installation-local salt).
//!
//! This module is pure: no I/O, no clock, no randomness.

use std::collections::BTreeSet;

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::gj3::{self, Amount, AmountUnit, CoverageFlag, OutcomeClass, OverrunClass, TaskInputs};
use crate::policy::{Admission, ApprovalRequest, DenyReason};

/// `schema_version` of a record.
pub const RECORD_SCHEMA_VERSION: &str = "libra.sync.task-record/0.2";

/// `schema_version` of the delivery envelope that carries those records.
pub const BATCH_SCHEMA_VERSION: &str = "libra.sync.batch/0.2";

/// The record schema, embedded so the digest cannot drift from the contract.
pub const TASK_RECORD_SCHEMA_JSON: &str =
    include_str!("../../../schemas/sync/0.2/task-record.schema.json");

const RECORD_ID_NAMESPACE_NAME: &str = "https://horonomy.github.io/contracts/sync/0.1/record-id";

/// Keywords that are cosmetic at schema level (not part of the digest).
const COSMETIC_KEYWORDS: [&str; 4] = ["$id", "title", "description", "$comment"];
/// Keywords whose value maps names to schemas (their keys are names, not keywords).
const SCHEMA_MAP_KEYWORDS: [&str; 4] = [
    "properties",
    "$defs",
    "patternProperties",
    "dependentSchemas",
];

/// Why a record could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncRecordError {
    #[error("invalid sync record field `{0}`")]
    Invalid(&'static str),
}

// ---- Amounts ------------------------------------------------------------------

/// Basis of an amount. `provider_billed` is deliberately absent (ADR-0028 D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBasis {
    ListPriceEquivalentUsd,
    Tokens,
    ReservationHold,
    EstimateP50,
    EstimateP90,
    ProviderQuotaObservation,
    Unknown,
}

/// Capture source of an amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncSource {
    HooksTranscript,
    Gateway,
    Codex,
    Ledger,
    Estimator,
    QuotaSource,
    Unknown,
}

/// `{value, unit, basis, source}`; the combination rules of the schema are
/// enforced by [`SyncAmount::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncAmount {
    pub value: Option<u64>,
    pub unit: AmountUnit,
    pub basis: SyncBasis,
    pub source: SyncSource,
}

impl SyncAmount {
    /// An amount that cannot be established: null value, basis and source `unknown`.
    pub fn unknown(unit: AmountUnit) -> Self {
        Self {
            value: None,
            unit,
            basis: SyncBasis::Unknown,
            source: SyncSource::Unknown,
        }
    }

    /// Build an amount, applying the schema's combination rules.
    pub fn new(
        value: Option<u64>,
        unit: AmountUnit,
        basis: SyncBasis,
        source: SyncSource,
    ) -> Result<Self, SyncRecordError> {
        let bad = SyncRecordError::Invalid("amount");
        if (basis == SyncBasis::Unknown) != value.is_none() {
            return Err(bad);
        }
        let ok = match basis {
            SyncBasis::Unknown => source == SyncSource::Unknown,
            SyncBasis::Tokens => {
                unit == AmountUnit::Tokens
                    && !matches!(source, SyncSource::Estimator | SyncSource::QuotaSource)
            }
            SyncBasis::ListPriceEquivalentUsd => {
                unit == AmountUnit::UsdCents
                    && !matches!(source, SyncSource::Estimator | SyncSource::QuotaSource)
            }
            SyncBasis::ReservationHold => {
                !matches!(source, SyncSource::Estimator | SyncSource::QuotaSource)
            }
            SyncBasis::EstimateP50 | SyncBasis::EstimateP90 => source == SyncSource::Estimator,
            SyncBasis::ProviderQuotaObservation => source == SyncSource::QuotaSource,
        };
        if ok {
            Ok(Self {
                value,
                unit,
                basis,
                source,
            })
        } else {
            Err(bad)
        }
    }

    fn domain(self) -> Amount {
        Amount {
            value: self.value,
            unit: self.unit,
        }
    }
}

// ---- Replan and admission blocks (schema 0.2, ADR-0028 D10) -------------------

/// Closed final replanning state. Mirrors the status line's `ReplanState` and
/// adds `unknown`; never a timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncReplanFinalState {
    Stable,
    Replanned,
    EscalatedAwaitingApproval,
    Unknown,
}

/// Recorded replan events by closed trigger kind. Includes `manual`, so it need
/// not sum to the automatic `count`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncReplanByTrigger {
    pub possible_tool_loop: u64,
    pub tool_call_count_exceeded: u64,
    pub manual: u64,
}

/// Automatic-replanning facts: integers and closed enums only. Never the free
/// text `detail` of a replan or its reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncReplan {
    /// Number of AUTOMATIC replans; `None` (JSON null) when not established.
    pub count: Option<u64>,
    pub by_trigger: Option<SyncReplanByTrigger>,
    pub final_state: SyncReplanFinalState,
}

impl SyncReplan {
    /// Nothing established: `count` and `by_trigger` null, `final_state`
    /// `unknown`, together (the schema enforces the pairing). Never 0.
    pub fn unknown() -> Self {
        Self {
            count: None,
            by_trigger: None,
            final_state: SyncReplanFinalState::Unknown,
        }
    }

    /// Build from established ledger facts: `count` is the local
    /// `replan_state.auto_replan_count`, `by_trigger` the recorded events by
    /// trigger, `max_auto_replans` the running hysteresis budget. The final
    /// state follows the daemon's own mapping: a task at or over its budget is
    /// `escalated_awaiting_approval`, one with any automatic replan is
    /// `replanned`, otherwise `stable`. Facts that contradict each other (the
    /// automatic events do not add up to `count`) are `unknown`, not guessed.
    pub fn from_facts(count: u64, by_trigger: SyncReplanByTrigger, max_auto_replans: u32) -> Self {
        let automatic = by_trigger
            .possible_tool_loop
            .saturating_add(by_trigger.tool_call_count_exceeded);
        if automatic != count {
            return Self::unknown();
        }
        let final_state = if count >= u64::from(max_auto_replans) {
            SyncReplanFinalState::EscalatedAwaitingApproval
        } else if count > 0 {
            SyncReplanFinalState::Replanned
        } else {
            SyncReplanFinalState::Stable
        };
        Self {
            count: Some(count),
            by_trigger: Some(by_trigger),
            final_state,
        }
    }
}

/// Verdict of the task's INITIAL plan. `approval_required` means approval was
/// required, never that it was granted; `deny` means the task ran despite a
/// cooperative deny, never that it was blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncAdmissionVerdict {
    Admit,
    ApprovalRequired,
    Deny,
    NotEvaluated,
    Unknown,
}

/// Kind of approval an initial plan needed. Variants are declared in the order
/// of their wire names, so the derived `Ord` is the sorted-ascending order the
/// contract requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncApprovalKind {
    Resource,
    Time,
}

/// Why an initial plan was denied: variant names only, never the detail text
/// of `ExternalPolicyRejected`, a provider id or any amount. Declared in wire
/// name order (see [`SyncApprovalKind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncDenyKind {
    ConfidenceBelowThreshold,
    ExternalPolicyRejected,
    ResourceExceedsHardCeiling,
    ResourceExceedsTurnCeiling,
    TimeExceedsHardCeiling,
}

/// The admission block: a verdict and its unique, sorted kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncAdmission {
    pub verdict: SyncAdmissionVerdict,
    pub approval_kinds: Vec<SyncApprovalKind>,
    pub deny_kinds: Vec<SyncDenyKind>,
}

impl SyncAdmission {
    fn bare(verdict: SyncAdmissionVerdict) -> Self {
        Self {
            verdict,
            approval_kinds: Vec::new(),
            deny_kinds: Vec::new(),
        }
    }

    /// No verdict was produced for the initial plan.
    pub fn not_evaluated() -> Self {
        Self::bare(SyncAdmissionVerdict::NotEvaluated)
    }

    /// The verdict could not be established.
    pub fn unknown() -> Self {
        Self::bare(SyncAdmissionVerdict::Unknown)
    }

    /// Map a stored verdict to the closed block. An approval or deny verdict
    /// that lists no kind cannot satisfy the contract and is `unknown`.
    pub fn from_admission(admission: &Admission) -> Self {
        match admission {
            Admission::Admit => Self::bare(SyncAdmissionVerdict::Admit),
            Admission::ApprovalRequired(requests) => {
                let kinds: BTreeSet<SyncApprovalKind> = requests
                    .iter()
                    .map(|r| match r {
                        ApprovalRequest::Resource { .. } => SyncApprovalKind::Resource,
                        ApprovalRequest::Time { .. } => SyncApprovalKind::Time,
                    })
                    .collect();
                if kinds.is_empty() {
                    return Self::unknown();
                }
                Self {
                    verdict: SyncAdmissionVerdict::ApprovalRequired,
                    approval_kinds: kinds.into_iter().collect(),
                    deny_kinds: Vec::new(),
                }
            }
            Admission::Deny(reasons) => {
                let kinds: BTreeSet<SyncDenyKind> = reasons
                    .iter()
                    .map(|r| match r {
                        DenyReason::ResourceExceedsHardCeiling { .. } => {
                            SyncDenyKind::ResourceExceedsHardCeiling
                        }
                        DenyReason::TimeExceedsHardCeiling { .. } => {
                            SyncDenyKind::TimeExceedsHardCeiling
                        }
                        DenyReason::ConfidenceBelowThreshold { .. } => {
                            SyncDenyKind::ConfidenceBelowThreshold
                        }
                        DenyReason::ExternalPolicyRejected { .. } => {
                            SyncDenyKind::ExternalPolicyRejected
                        }
                        DenyReason::ResourceExceedsTurnCeiling { .. } => {
                            SyncDenyKind::ResourceExceedsTurnCeiling
                        }
                    })
                    .collect();
                if kinds.is_empty() {
                    return Self::unknown();
                }
                Self {
                    verdict: SyncAdmissionVerdict::Deny,
                    approval_kinds: Vec::new(),
                    deny_kinds: kinds.into_iter().collect(),
                }
            }
        }
    }
}

// ---- Record -------------------------------------------------------------------

/// Guarantee label slug in force (ADR-0028 D5 table). Cooperative admission is
/// never a hard cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncGuarantee {
    AdmissionBoundedCooperative,
    GatewayReservedModelledWorstCase,
    AdmissionBoundedCooperativeAuthorityReserved,
    None,
    Unknown,
}

/// Per-source coverage flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncCoverage {
    pub hooks: CoverageFlag,
    pub gateway: CoverageFlag,
    pub codex: CoverageFlag,
}

/// GJ3 v1 facts carried on a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncGj3 {
    pub definitions_version: Gj3DefinitionsV1,
    pub on_budget: Option<bool>,
    pub on_time: Option<bool>,
    pub overrun_class: OverrunClass,
    pub loop_detected: bool,
    pub post_hoc_regret: Option<bool>,
    pub unauthorized_boundary_crossing: Option<bool>,
}

/// The constant `gj3-v1`, as a type so a record cannot carry another value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gj3DefinitionsV1;

impl Serialize for Gj3DefinitionsV1 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(gj3::DEFINITIONS_VERSION)
    }
}

impl<'de> Deserialize<'de> for Gj3DefinitionsV1 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = String::deserialize(d)?;
        if v == gj3::DEFINITIONS_VERSION {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("unknown gj3 definitions_version"))
        }
    }
}

/// One closed task revision, metadata only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncTaskRecordV1 {
    pub schema_version: String,
    pub installation_id: Uuid,
    pub record_id: Uuid,
    pub revision: u64,
    pub task_id: String,
    pub pool_id: String,
    pub started_at: String,
    pub closed_at: String,
    pub duration_ms: u64,
    pub outcome_class: OutcomeClass,
    pub settled: SyncAmount,
    pub held: SyncAmount,
    pub admission_p50: SyncAmount,
    pub admission_p90: SyncAmount,
    pub duration_p90_ms: Option<u64>,
    pub gj3: SyncGj3,
    pub guarantee: SyncGuarantee,
    pub replan: SyncReplan,
    pub admission: SyncAdmission,
    pub coverage: SyncCoverage,
    pub pricing_version: String,
    pub policy_fingerprint: String,
    pub member_alias: Option<String>,
}

/// Everything a record is built from. Identifiers are already opaque; the
/// GJ3 facts are computed here, not supplied, so they cannot disagree with the
/// amounts (a receiver recomputes and rejects a mismatch).
#[derive(Debug, Clone)]
pub struct SyncRecordInputs {
    pub installation_id: Uuid,
    pub revision: u64,
    pub task_id_opaque: String,
    pub pool_id_opaque: String,
    pub started_at: String,
    pub closed_at: String,
    pub duration_ms: u64,
    pub outcome_class: OutcomeClass,
    pub settled: SyncAmount,
    pub held: SyncAmount,
    pub admission_p50: SyncAmount,
    pub admission_p90: SyncAmount,
    pub duration_p90_ms: Option<u64>,
    pub guarantee: SyncGuarantee,
    pub replan: SyncReplan,
    pub admission: SyncAdmission,
    pub coverage: SyncCoverage,
    pub pricing_version: String,
    pub policy_fingerprint: String,
    pub member_alias: Option<String>,
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn alias_ok(a: &str) -> bool {
    (1..=64).contains(&a.len())
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'-'))
}

impl SyncTaskRecordV1 {
    /// Build a record from allowlisted facts, checking every schema constraint.
    pub fn build(i: SyncRecordInputs) -> Result<Self, SyncRecordError> {
        if i.revision < 1 {
            return Err(SyncRecordError::Invalid("revision"));
        }
        if !is_hex(&i.task_id_opaque, 32) {
            return Err(SyncRecordError::Invalid("task_id"));
        }
        if !is_hex(&i.pool_id_opaque, 32) {
            return Err(SyncRecordError::Invalid("pool_id"));
        }
        if !is_hex(&i.policy_fingerprint, 64) {
            return Err(SyncRecordError::Invalid("policy_fingerprint"));
        }
        if i.pricing_version.is_empty() || i.pricing_version.len() > 64 {
            return Err(SyncRecordError::Invalid("pricing_version"));
        }
        if i.member_alias.as_deref().is_some_and(|a| !alias_ok(a)) {
            return Err(SyncRecordError::Invalid("member_alias"));
        }
        for (name, t) in [("started_at", &i.started_at), ("closed_at", &i.closed_at)] {
            if time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                .is_err()
            {
                return Err(SyncRecordError::Invalid(name));
            }
        }
        // The ledger records no loop detection, post-hoc regret or boundary
        // crossing; they stay unknown rather than guessed (same as the dashboard).
        let facts = gj3::task_facts(&TaskInputs {
            outcome_class: i.outcome_class,
            duration_ms: i.duration_ms,
            settled: i.settled.domain(),
            admission_p90: i.admission_p90.domain(),
            duration_p90_ms: i.duration_p90_ms,
            loop_detected: false,
            post_hoc_regret: None,
            unauthorized_boundary_crossing: None,
        });
        Ok(Self {
            schema_version: RECORD_SCHEMA_VERSION.to_string(),
            installation_id: i.installation_id,
            record_id: record_id(&i.installation_id, &i.task_id_opaque, i.revision),
            revision: i.revision,
            task_id: i.task_id_opaque,
            pool_id: i.pool_id_opaque,
            started_at: i.started_at,
            closed_at: i.closed_at,
            duration_ms: i.duration_ms,
            outcome_class: i.outcome_class,
            settled: i.settled,
            held: i.held,
            admission_p50: i.admission_p50,
            admission_p90: i.admission_p90,
            duration_p90_ms: i.duration_p90_ms,
            gj3: SyncGj3 {
                definitions_version: Gj3DefinitionsV1,
                on_budget: facts.on_budget,
                on_time: facts.on_time,
                overrun_class: facts.overrun_class,
                loop_detected: false,
                post_hoc_regret: None,
                unauthorized_boundary_crossing: None,
            },
            guarantee: i.guarantee,
            replan: i.replan,
            admission: i.admission,
            coverage: i.coverage,
            pricing_version: i.pricing_version,
            policy_fingerprint: i.policy_fingerprint,
            member_alias: i.member_alias,
        })
    }

    /// Canonical JSON bytes (sorted keys, no whitespace, UTF-8): the exact
    /// bytes stored in the outbox and sent, so a retry is byte-identical.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        // `canonical_json` sorts every object's keys explicitly.
        let v = serde_json::to_value(self).expect("a record always serializes");
        canonical_json(&v)
    }
}

// ---- Identifiers --------------------------------------------------------------

/// UUIDv5 namespace of `record_id`. It deliberately stays the 0.1 one in 0.2:
/// a record id names a task revision, not a schema version.
pub fn record_id_namespace() -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, RECORD_ID_NAMESPACE_NAME.as_bytes())
}

/// `record_id` = UUIDv5 of `"<installation_id>:<task_id>:<revision>"`, where
/// `task_id` is the opaque id that appears in the record (the receiver only
/// sees that one).
pub fn record_id(installation_id: &Uuid, task_id_opaque: &str, revision: u64) -> Uuid {
    let name = format!("{installation_id}:{task_id_opaque}:{revision}");
    Uuid::new_v5(&record_id_namespace(), name.as_bytes())
}

type HmacSha256 = Hmac<Sha256>;

fn hmac_bytes(salt: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac =
        <HmacSha256 as KeyInit>::new_from_slice(salt).expect("HMAC accepts a key of any length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// `opaque_id`: first 16 bytes of HMAC-SHA256(salt, local id), hex. Stable
/// within an installation and meaningless outside it.
pub fn opaque_id(salt: &[u8], local_id: &str) -> String {
    hex(&hmac_bytes(salt, local_id.as_bytes())[..16])
}

/// `policy_fingerprint`: HMAC-SHA256(salt, canonical policy bytes), full hex.
pub fn policy_fingerprint(salt: &[u8], canonical_policy: &[u8]) -> String {
    hex(&hmac_bytes(salt, canonical_policy))
}

// ---- Canonical JSON and the field-set digest ----------------------------------

/// Sorted keys, no insignificant whitespace, UTF-8 without ASCII escaping of
/// non-ASCII text. Matches Python
/// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)`
/// for the value types the schemas use (strings, integers, booleans, null).
///
/// Keys are sorted explicitly: serde_json's default map is already sorted, but
/// another workspace member enabling `preserve_order` would silently change the
/// digest and every record's bytes (feature unification is workspace-wide).
pub fn canonical_json(v: &Value) -> Vec<u8> {
    let mut sorted = v.clone();
    sorted.sort_all_objects();
    serde_json::to_vec(&sorted).expect("a Value always serializes")
}

/// The control plane's replay digest of a batch: SHA-256 (hex) of the
/// canonical JSON of the `records` array. `payloads` are stored record texts;
/// `None` when one is not valid JSON.
pub fn records_digest(payloads: &[String]) -> Option<String> {
    let records: Option<Vec<Value>> = payloads
        .iter()
        .map(|p| serde_json::from_str::<Value>(p).ok())
        .collect();
    Some(hex(&Sha256::digest(canonical_json(&Value::Array(
        records?,
    )))))
}

fn canonical_schema(node: &Value, names_are_keys: bool) -> Value {
    match node {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                if !names_are_keys && COSMETIC_KEYWORDS.contains(&k.as_str()) {
                    continue;
                }
                let child_names = !names_are_keys && SCHEMA_MAP_KEYWORDS.contains(&k.as_str());
                out.insert(k.clone(), canonical_schema(v, child_names));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|v| canonical_schema(v, false)).collect()),
        other => other.clone(),
    }
}

/// SHA-256 (hex) of the canonical form of a task-record schema. The same
/// algorithm as `canonical_schema`/`field_set_digest` in `validate.py`.
pub fn field_set_digest_of(schema: &Value) -> String {
    let mut doc = canonical_schema(schema, false);
    if let Some(Value::Object(props)) = doc.get_mut("properties") {
        props.remove("synthetic");
    }
    hex(&Sha256::digest(canonical_json(&doc)))
}

/// The digest of the embedded schema: what the operator approves.
pub fn field_set_digest() -> String {
    static DIGEST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIGEST
        .get_or_init(|| {
            let schema: Value = serde_json::from_str(TASK_RECORD_SCHEMA_JSON)
                .expect("embedded schema is valid JSON");
            field_set_digest_of(&schema)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const INSTALLATION: &str = "5b1c2d3e-4f50-4a61-8b72-93a4b5c6d7e8";

    fn inputs() -> SyncRecordInputs {
        let usd = |v, b, s| SyncAmount::new(Some(v), AmountUnit::UsdCents, b, s).unwrap();
        SyncRecordInputs {
            installation_id: INSTALLATION.parse().unwrap(),
            revision: 1,
            task_id_opaque: "2d0f5c9a276cf7fb7848a9503dfa52ae".into(),
            pool_id_opaque: "38f3cdf7a1193fb5250677d8e9702413".into(),
            started_at: "2026-11-10T09:00:00Z".into(),
            closed_at: "2026-11-10T09:10:00Z".into(),
            duration_ms: 100_000,
            outcome_class: OutcomeClass::Succeeded,
            settled: usd(
                1500,
                SyncBasis::ListPriceEquivalentUsd,
                SyncSource::HooksTranscript,
            ),
            held: usd(1000, SyncBasis::ReservationHold, SyncSource::Ledger),
            admission_p50: usd(500, SyncBasis::EstimateP50, SyncSource::Estimator),
            admission_p90: usd(1000, SyncBasis::EstimateP90, SyncSource::Estimator),
            duration_p90_ms: Some(120_000),
            guarantee: SyncGuarantee::AdmissionBoundedCooperative,
            replan: SyncReplan::from_facts(
                1,
                SyncReplanByTrigger {
                    possible_tool_loop: 1,
                    tool_call_count_exceeded: 0,
                    manual: 0,
                },
                3,
            ),
            admission: SyncAdmission {
                verdict: SyncAdmissionVerdict::ApprovalRequired,
                approval_kinds: vec![SyncApprovalKind::Resource],
                deny_kinds: vec![],
            },
            coverage: SyncCoverage {
                hooks: CoverageFlag::Covered,
                gateway: CoverageFlag::NotCovered,
                codex: CoverageFlag::NotCovered,
            },
            pricing_version: "synthetic-pricing-1".into(),
            policy_fingerprint: "f0b955da26c93d508fe17ceea491db7a5384dc7ae0b9639633866ea0d00d1169"
                .into(),
            member_alias: Some("synthetic-member-1".into()),
        }
    }

    fn schema() -> Value {
        serde_json::from_str(TASK_RECORD_SCHEMA_JSON).unwrap()
    }

    #[test]
    fn digest_matches_the_pinned_validate_py_value() {
        // `python3 -I schemas/sync/0.2/validate.py --print-digest`
        assert_eq!(
            field_set_digest(),
            "c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d"
        );
    }

    #[test]
    fn a_property_named_description_is_not_stripped_from_the_digest() {
        let mut s = schema();
        let base = field_set_digest_of(&s);
        s["properties"]["description"] = json!({"type": "string"});
        assert_ne!(field_set_digest_of(&s), base);
        s["description"] = json!("cosmetic");
        s["title"] = json!("cosmetic");
        let with_prop = field_set_digest_of(&s);
        s["description"] = json!("changed again");
        assert_eq!(field_set_digest_of(&s), with_prop);
    }

    #[test]
    fn canonical_bytes_and_digest_do_not_depend_on_input_key_order() {
        let a: Value =
            serde_json::from_str(r#"{"b":1,"a":{"z":null,"y":[{"q":1,"p":2}]}}"#).unwrap();
        let b: Value =
            serde_json::from_str(r#"{"a":{"y":[{"p":2,"q":1}],"z":null},"b":1}"#).unwrap();
        assert_eq!(canonical_json(&a), canonical_json(&b));
        // The schema digest is stable under a rebuilt-in-reverse-order schema.
        let schema = schema();
        let mut reversed = serde_json::Map::new();
        for (k, v) in schema.as_object().unwrap().iter().rev() {
            reversed.insert(k.clone(), v.clone());
        }
        assert_eq!(
            field_set_digest_of(&Value::Object(reversed)),
            field_set_digest()
        );
        assert_eq!(
            field_set_digest(),
            "c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d"
        );
    }

    #[test]
    fn records_digest_is_the_hash_of_the_canonical_records_array() {
        let a = vec![r#"{"b":1,"a":2}"#.to_string(), r#"{"c":3}"#.to_string()];
        let b = vec![r#"{"a":2,"b":1}"#.to_string(), r#"{"c":3}"#.to_string()];
        assert_eq!(records_digest(&a), records_digest(&b));
        assert_eq!(
            records_digest(&a).unwrap(),
            hex(&Sha256::digest(br#"[{"a":2,"b":1},{"c":3}]"#))
        );
        assert_ne!(records_digest(&a), records_digest(&a[..1]));
        assert_eq!(records_digest(&["{bad".to_string()]), None);
    }

    #[test]
    fn canonical_json_sorts_keys_and_keeps_non_ascii_raw() {
        let v = json!({"b": 1, "a": {"z": null, "y": "é"}});
        assert_eq!(
            String::from_utf8(canonical_json(&v)).unwrap(),
            "{\"a\":{\"y\":\"é\",\"z\":null},\"b\":1}"
        );
    }

    #[test]
    fn built_record_equals_the_published_example() {
        let mut example: Value = serde_json::from_str(include_str!(
            "../../../schemas/sync/0.2/examples/task-record.json"
        ))
        .unwrap();
        example.as_object_mut().unwrap().remove("synthetic");
        let built = serde_json::to_value(SyncTaskRecordV1::build(inputs()).unwrap()).unwrap();
        // The example's overrun class assumes an attested outcome and a known
        // boundary-crossing fact. The ledger records neither (they stay
        // unknown), so `build` yields `unclassified` and null instead.
        assert_eq!(built["gj3"]["overrun_class"], "unclassified");
        assert_eq!(built["gj3"]["unauthorized_boundary_crossing"], Value::Null);
        let mut expected = example;
        expected["gj3"]["overrun_class"] = json!("unclassified");
        expected["gj3"]["unauthorized_boundary_crossing"] = Value::Null;
        assert_eq!(built, expected);
    }

    #[test]
    fn built_record_validates_against_the_schema() {
        let validator = jsonschema::validator_for(&schema()).unwrap();
        let v = serde_json::to_value(SyncTaskRecordV1::build(inputs()).unwrap()).unwrap();
        assert!(validator.is_valid(&v), "{:?}", validator.validate(&v));
    }

    #[test]
    fn every_fixture_record_round_trips_through_the_closed_type() {
        let fixtures: [Value; 2] = [
            serde_json::from_str(include_str!(
                "../../../schemas/sync/0.2/fixtures/cohort-replan.json"
            ))
            .unwrap(),
            serde_json::from_str(include_str!(
                "../../../schemas/sync/0.2/fixtures/cohort-exceptions.json"
            ))
            .unwrap(),
        ];
        let validator = jsonschema::validator_for(&schema()).unwrap();
        let mut n = 0;
        for fixture in &fixtures {
            for batch in fixture["batches"].as_array().unwrap() {
                for rec in batch["records"].as_array().unwrap() {
                    let mut rec = rec.clone();
                    rec.as_object_mut().unwrap().remove("synthetic");
                    let typed: SyncTaskRecordV1 = serde_json::from_value(rec.clone()).unwrap();
                    assert_eq!(serde_json::to_value(&typed).unwrap(), rec);
                    assert!(validator.is_valid(&rec), "{:?}", validator.validate(&rec));
                    // The record_id in the fixture is the contract's UUIDv5.
                    assert_eq!(
                        typed.record_id,
                        record_id(&typed.installation_id, &typed.task_id, typed.revision)
                    );
                    n += 1;
                }
            }
        }
        assert!(n > 0);
    }

    #[test]
    fn the_embedded_digest_is_the_one_the_contract_files_record() {
        // The published 0.2 example batch and both cohort fixtures carry the
        // digest the contract names; the build must embed exactly that schema.
        let recorded = |text: &str| -> Vec<String> {
            let v: Value = serde_json::from_str(text).unwrap();
            let mut out = Vec::new();
            if let Some(d) = v["field_set_digest"].as_str() {
                out.push(d.to_string());
            }
            for b in v["batches"].as_array().into_iter().flatten() {
                out.push(b["field_set_digest"].as_str().unwrap().to_string());
            }
            out
        };
        let mut seen = recorded(include_str!(
            "../../../schemas/sync/0.2/examples/batch.json"
        ));
        seen.extend(recorded(include_str!(
            "../../../schemas/sync/0.2/fixtures/cohort-replan.json"
        )));
        seen.extend(recorded(include_str!(
            "../../../schemas/sync/0.2/fixtures/cohort-exceptions.json"
        )));
        assert!(seen.len() >= 3);
        let digest = field_set_digest();
        assert!(seen.iter().all(|d| *d == digest), "{seen:?}");
        // 0.2 differs from 0.1, so approving 0.1 never approves this build.
        assert_ne!(
            digest,
            "c2a9d3932b8904cfdc778e4b50341dd88bac231aba41bfc5739bb3d3912c3c40"
        );
        assert_eq!(RECORD_SCHEMA_VERSION, "libra.sync.task-record/0.2");
        assert_eq!(BATCH_SCHEMA_VERSION, "libra.sync.batch/0.2");
    }

    fn by(
        possible_tool_loop: u64,
        tool_call_count_exceeded: u64,
        manual: u64,
    ) -> SyncReplanByTrigger {
        SyncReplanByTrigger {
            possible_tool_loop,
            tool_call_count_exceeded,
            manual,
        }
    }

    #[test]
    fn replan_final_state_follows_the_budget_and_unknown_is_never_zero() {
        let r = SyncReplan::from_facts(0, by(0, 0, 0), 3);
        assert_eq!(r.count, Some(0));
        assert_eq!(r.final_state, SyncReplanFinalState::Stable);
        let r = SyncReplan::from_facts(2, by(1, 1, 0), 3);
        assert_eq!(r.final_state, SyncReplanFinalState::Replanned);
        let r = SyncReplan::from_facts(3, by(3, 0, 0), 3);
        assert_eq!(
            r.final_state,
            SyncReplanFinalState::EscalatedAwaitingApproval
        );
        // Manual events are listed but are not automatic replans.
        let r = SyncReplan::from_facts(0, by(0, 0, 2), 3);
        assert_eq!(r.count, Some(0));
        assert_eq!(r.by_trigger.unwrap().manual, 2);
        assert_eq!(r.final_state, SyncReplanFinalState::Stable);
        // Contradictory facts are unknown, all three parts together.
        let r = SyncReplan::from_facts(1, by(0, 0, 0), 3);
        assert_eq!(r, SyncReplan::unknown());
        let v = serde_json::to_value(SyncReplan::unknown()).unwrap();
        assert_eq!(
            v,
            json!({"count": null, "by_trigger": null, "final_state": "unknown"})
        );
    }

    #[test]
    fn admission_maps_to_closed_sorted_unique_kinds_without_text_or_amounts() {
        use crate::{Confidence, ResourceAmount};
        let resource = ApprovalRequest::Resource {
            projected: ResourceAmount::Tokens(9),
            target: ResourceAmount::Tokens(1),
            elastic_ceiling: None,
            hard_ceiling: ResourceAmount::Tokens(10),
        };
        let time = ApprovalRequest::Time {
            projected_secs: 9,
            target_secs: 1,
            elastic_ceiling_secs: None,
            hard_ceiling_secs: None,
        };
        let a = SyncAdmission::from_admission(&Admission::ApprovalRequired(vec![
            time.clone(),
            resource.clone(),
            time,
        ]));
        assert_eq!(a.verdict, SyncAdmissionVerdict::ApprovalRequired);
        assert_eq!(
            a.approval_kinds,
            vec![SyncApprovalKind::Resource, SyncApprovalKind::Time]
        );
        assert!(a.deny_kinds.is_empty());

        let secret = "SECRET-PROVIDER-ID-and-reason-text";
        let denied = SyncAdmission::from_admission(&Admission::Deny(vec![
            DenyReason::TimeExceedsHardCeiling {
                projected_secs: 123_456,
                hard_ceiling_secs: 7,
            },
            DenyReason::ExternalPolicyRejected {
                provider_id: secret.into(),
                reason: secret.into(),
            },
            DenyReason::ConfidenceBelowThreshold {
                actual: Confidence::Low,
                required: Confidence::High,
            },
            DenyReason::ExternalPolicyRejected {
                provider_id: "again".into(),
                reason: "again".into(),
            },
        ]));
        assert_eq!(denied.verdict, SyncAdmissionVerdict::Deny);
        assert_eq!(
            denied.deny_kinds,
            vec![
                SyncDenyKind::ConfidenceBelowThreshold,
                SyncDenyKind::ExternalPolicyRejected,
                SyncDenyKind::TimeExceedsHardCeiling,
            ]
        );
        assert!(denied.approval_kinds.is_empty());
        let wire = serde_json::to_string(&denied).unwrap();
        assert!(!wire.contains(secret) && !wire.contains("123456"), "{wire}");

        assert_eq!(
            SyncAdmission::from_admission(&Admission::Admit).verdict,
            SyncAdmissionVerdict::Admit
        );
        // A verdict that names no kind cannot meet the contract: unknown.
        assert_eq!(
            SyncAdmission::from_admission(&Admission::Deny(vec![])),
            SyncAdmission::unknown()
        );
        assert_eq!(
            SyncAdmission::from_admission(&Admission::ApprovalRequired(vec![])),
            SyncAdmission::unknown()
        );
    }

    #[test]
    fn the_derived_kind_order_is_the_sorted_wire_name_order() {
        let approval = [SyncApprovalKind::Resource, SyncApprovalKind::Time];
        let deny = [
            SyncDenyKind::ConfidenceBelowThreshold,
            SyncDenyKind::ExternalPolicyRejected,
            SyncDenyKind::ResourceExceedsHardCeiling,
            SyncDenyKind::ResourceExceedsTurnCeiling,
            SyncDenyKind::TimeExceedsHardCeiling,
        ];
        let names = |v: Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_string())
                .collect()
        };
        for names in [
            names(serde_json::to_value(approval).unwrap()),
            names(serde_json::to_value(deny).unwrap()),
        ] {
            let mut sorted = names.clone();
            sorted.sort();
            assert_eq!(names, sorted);
        }
        // Every variant is allowed by the embedded schema's closed enums.
        let defs = &schema()["$defs"]["admission"]["properties"];
        let allowed = |k: &str| -> Vec<String> { names(defs[k]["items"]["enum"].clone()) };
        assert_eq!(
            names(serde_json::to_value(approval).unwrap()),
            allowed("approval_kinds")
        );
        assert_eq!(
            names(serde_json::to_value(deny).unwrap()),
            allowed("deny_kinds")
        );
    }

    #[test]
    fn unknown_fields_cannot_be_deserialized_or_serialized() {
        let mut v = serde_json::to_value(SyncTaskRecordV1::build(inputs()).unwrap()).unwrap();
        for forbidden in [
            "prompt",
            "path",
            "repository",
            "branch",
            "hostname",
            "os_user",
        ] {
            v[forbidden] = json!("x");
            assert!(serde_json::from_value::<SyncTaskRecordV1>(v.clone()).is_err());
            v.as_object_mut().unwrap().remove(forbidden);
        }
        // The serialized key set is exactly the schema's property set.
        let keys: std::collections::BTreeSet<_> = v.as_object().unwrap().keys().cloned().collect();
        let schema_keys: std::collections::BTreeSet<_> = schema()["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| *k != "synthetic")
            .cloned()
            .collect();
        assert_eq!(keys, schema_keys);
    }

    #[test]
    fn a_record_never_carries_the_synthetic_marker() {
        let v = serde_json::to_value(SyncTaskRecordV1::build(inputs()).unwrap()).unwrap();
        assert!(v.get("synthetic").is_none());
    }

    #[test]
    fn invalid_inputs_are_refused() {
        let mut i = inputs();
        i.member_alias = Some("a/b".into());
        assert!(SyncTaskRecordV1::build(i).is_err());
        let mut i = inputs();
        i.task_id_opaque = "/home/user/project".into();
        assert!(SyncTaskRecordV1::build(i).is_err());
        let mut i = inputs();
        i.revision = 0;
        assert!(SyncTaskRecordV1::build(i).is_err());
        let mut i = inputs();
        i.policy_fingerprint = "abc".into();
        assert!(SyncTaskRecordV1::build(i).is_err());
        let mut i = inputs();
        i.closed_at = "yesterday".into();
        assert!(SyncTaskRecordV1::build(i).is_err());
    }

    #[test]
    fn amount_combination_rules_match_the_schema() {
        let u = AmountUnit::UsdCents;
        assert!(SyncAmount::new(Some(1), u, SyncBasis::Tokens, SyncSource::Ledger).is_err());
        assert!(SyncAmount::new(
            Some(1),
            AmountUnit::Tokens,
            SyncBasis::Tokens,
            SyncSource::Estimator
        )
        .is_err());
        assert!(SyncAmount::new(Some(1), u, SyncBasis::EstimateP90, SyncSource::Ledger).is_err());
        assert!(
            SyncAmount::new(Some(1), u, SyncBasis::Unknown, SyncSource::Unknown).is_err(),
            "unknown basis needs a null value"
        );
        assert!(SyncAmount::new(None, u, SyncBasis::Unknown, SyncSource::Ledger).is_err());
        assert!(SyncAmount::new(None, u, SyncBasis::EstimateP90, SyncSource::Estimator).is_err());
        assert_eq!(
            SyncAmount::unknown(u),
            SyncAmount::new(None, u, SyncBasis::Unknown, SyncSource::Unknown).unwrap()
        );
    }

    #[test]
    fn gj3_facts_are_computed_not_supplied() {
        let mut i = inputs();
        i.settled = SyncAmount::unknown(AmountUnit::UsdCents);
        let r = SyncTaskRecordV1::build(i).unwrap();
        assert_eq!(r.gj3.on_budget, None);
        assert_eq!(r.gj3.overrun_class, OverrunClass::NotEvaluable);
    }

    #[test]
    fn identifiers_are_deterministic_and_salted() {
        let (salt_a, salt_b) = (
            uuid::Uuid::new_v4().into_bytes(),
            uuid::Uuid::new_v4().into_bytes(),
        );
        assert_eq!(opaque_id(&salt_a, "task-1"), opaque_id(&salt_a, "task-1"));
        assert_ne!(opaque_id(&salt_a, "task-1"), opaque_id(&salt_b, "task-1"));
        assert!(is_hex(&opaque_id(&salt_a, "t"), 32));
        assert!(is_hex(&policy_fingerprint(&salt_a, b"{}"), 64));
        // Published example: record_id is the contract's UUIDv5.
        assert_eq!(
            record_id(
                &INSTALLATION.parse().unwrap(),
                "2d0f5c9a276cf7fb7848a9503dfa52ae",
                1
            )
            .to_string(),
            "727ffc20-3f8c-50b6-8897-c8b371328f89"
        );
    }

    #[test]
    fn canonical_bytes_are_stable() {
        let r = SyncTaskRecordV1::build(inputs()).unwrap();
        assert_eq!(r.canonical_bytes(), r.canonical_bytes());
        assert!(!r.canonical_bytes().contains(&b' '));
    }
}
