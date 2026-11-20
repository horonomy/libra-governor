//! Wire types for `libra.corporate-budget/0.1`. Every response struct is
//! `deny_unknown_fields` so a drifted connector fails loudly. This module
//! checks wire *shape* only; whether a frame belongs to the approved
//! binding is [`crate::binding`]'s job.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

pub const CONTRACT_VERSION: &str = "libra.corporate-budget/0.1";

const MAX_ID_CHARS: usize = 128;
const MAX_DISPLAY_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("response frame is not a single JSON document: {0}")]
    Frame(String),
    #[error("response frame does not match the contract schema: {0}")]
    Shape(String),
    #[error("request frame of {0} bytes exceeds the {max}-byte cap", max = oneshot_runner::MAX_REQUEST_BYTES)]
    RequestTooLarge(usize),
    #[error("a reserve amount must be positive")]
    ZeroHold,
    #[error("request field `{0}` violates the request schema")]
    InvalidRequest(&'static str),
}

fn shape(error: impl fmt::Display) -> WireError {
    WireError::Shape(error.to_string())
}

/// A non-empty identifier of at most 128 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);

impl Id {
    pub fn new(raw: impl Into<String>) -> Result<Self, String> {
        let raw = raw.into();
        if raw.is_empty() || raw.chars().count() > MAX_ID_CHARS {
            return Err(format!("id must be 1..={MAX_ID_CHARS} characters"));
        }
        Ok(Id(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Id {
    type Error = String;
    fn try_from(raw: String) -> Result<Self, String> {
        Id::new(raw)
    }
}

impl From<Id> for String {
    fn from(id: Id) -> String {
        id.0
    }
}

/// An RFC 3339 timestamp of at most 64 characters, kept verbatim. Display
/// only: freshness always uses the local receipt time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Timestamp(String);

impl Timestamp {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Timestamp {
    type Error = String;
    fn try_from(raw: String) -> Result<Self, String> {
        if raw.chars().count() > 64 || OffsetDateTime::parse(&raw, &Rfc3339).is_err() {
            return Err("timestamp must be RFC 3339, at most 64 characters".into());
        }
        Ok(Timestamp(raw))
    }
}

impl From<Timestamp> for String {
    fn from(timestamp: Timestamp) -> String {
        timestamp.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AmountError {
    #[error("amount is empty")]
    Empty,
    #[error("amount is not a canonical decimal string")]
    NotDecimal,
    #[error("amount has a leading zero")]
    LeadingZero,
    #[error("amount is outside the i64 range")]
    OutOfRange,
}

fn check_digits(digits: &str) -> Result<(), AmountError> {
    if digits.is_empty() {
        return Err(AmountError::Empty);
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AmountError::NotDecimal);
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return Err(AmountError::LeadingZero);
    }
    Ok(())
}

/// A canonical unsigned decimal string (`0` or `[1-9][0-9]*`) no larger
/// than `i64::MAX`. The schema pattern only bounds the digit count; the
/// range is enforced here and nothing is ever clamped or rounded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Amount {
    canonical: String,
    value: i64,
}

impl Amount {
    pub fn parse(raw: &str) -> Result<Self, AmountError> {
        check_digits(raw)?;
        let value = raw.parse().map_err(|_| AmountError::OutOfRange)?;
        Ok(Amount {
            canonical: raw.to_owned(),
            value,
        })
    }

    pub fn value(&self) -> i64 {
        self.value
    }

    pub fn as_str(&self) -> &str {
        &self.canonical
    }
}

impl TryFrom<String> for Amount {
    type Error = AmountError;
    fn try_from(raw: String) -> Result<Self, AmountError> {
        Amount::parse(&raw)
    }
}

impl From<Amount> for String {
    fn from(amount: Amount) -> String {
        amount.canonical
    }
}

/// Like [`Amount`] but may carry one leading `-` (an overrun). `-0` is not
/// canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SignedAmount {
    canonical: String,
    value: i64,
}

impl SignedAmount {
    pub fn parse(raw: &str) -> Result<Self, AmountError> {
        check_digits(raw.strip_prefix('-').unwrap_or(raw))?;
        if raw == "-0" {
            return Err(AmountError::LeadingZero);
        }
        let value = raw.parse().map_err(|_| AmountError::OutOfRange)?;
        Ok(SignedAmount {
            canonical: raw.to_owned(),
            value,
        })
    }

    pub fn value(&self) -> i64 {
        self.value
    }

    pub fn as_str(&self) -> &str {
        &self.canonical
    }
}

impl TryFrom<String> for SignedAmount {
    type Error = AmountError;
    fn try_from(raw: String) -> Result<Self, AmountError> {
        SignedAmount::parse(&raw)
    }
}

impl From<SignedAmount> for String {
    fn from(amount: SignedAmount) -> String {
        amount.canonical
    }
}

fn positive_amount<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Amount, D::Error> {
    let amount = Amount::deserialize(deserializer)?;
    if amount.value() == 0 {
        return Err(serde::de::Error::custom("amount must be positive"));
    }
    Ok(amount)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    UsdCents,
}

/// Pool identity: `account_fingerprint` and `pool_alias` only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub account_fingerprint: Id,
    pub pool_alias: Id,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Describe,
    Balance,
    Reserve,
    Settle,
    Release,
    Charge,
    Get,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unavailable,
    Unauthenticated,
    NotAuthorized,
    WrongPool,
    Conflict,
    Invalid,
    Incompatible,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    Never,
    Later,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Org,
    Team,
    Project,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    CalendarMonth,
    Fixed,
    Rolling,
    Opaque,
}

fn bounded_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.chars().count() > MAX_DISPLAY_CHARS {
        return Err(serde::de::Error::custom("text exceeds 64 characters"));
    }
    Ok(text)
}

fn bounded_text_opt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    if text
        .as_deref()
        .is_some_and(|t| t.chars().count() > MAX_DISPLAY_CHARS)
    {
        return Err(serde::de::Error::custom("text exceeds 64 characters"));
    }
    Ok(text)
}

/// Authority-declared scope. Untrusted display text: callers sanitize
/// before printing (contract section 4).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub kind: ScopeKind,
    pub id: Id,
    #[serde(deserialize_with = "bounded_text")]
    pub display: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub id: Id,
    pub kind: WindowKind,
    #[serde(default)]
    pub start: Option<Timestamp>,
    #[serde(default)]
    pub end: Option<Timestamp>,
    #[serde(default, deserialize_with = "bounded_text_opt")]
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Balance {
    pub limit: Amount,
    pub spent_settled: Amount,
    pub held_active: Amount,
    pub spent_other: Amount,
    pub remaining: SignedAmount,
    pub version: Amount,
}

/// The envelope every success frame carries. `balance` is absent only in
/// a `describe` response; [`crate::binding`] enforces which.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub authority_id: Id,
    pub pool: Pool,
    pub scope: Scope,
    pub principal: Id,
    pub unit: Unit,
    pub window: Window,
    #[serde(default)]
    pub balance: Option<Balance>,
    pub as_of: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub reserve: bool,
    pub settle: bool,
    pub release: bool,
    pub charge: bool,
    pub get: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescribeResult {
    pub capabilities: Capabilities,
    pub accepted_bases: Vec<Id>,
    pub max_hold: Amount,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceResult {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenyCode {
    Insufficient,
    NotAuthorized,
    PoolClosed,
    AmountTooLarge,
    RequestFenced,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReserveResult {
    Granted {
        hold_ref: Id,
        #[serde(deserialize_with = "positive_amount")]
        amount: Amount,
        lease_expires_at: Timestamp,
    },
    Denied {
        code: DenyCode,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleState {
    Settled,
    AlreadyFinal,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettleResult {
    pub state: SettleState,
    #[serde(rename = "final")]
    pub final_amount: Amount,
    pub version: Amount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseState {
    Released,
    AlreadyFinal,
    UnknownRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseResult {
    pub state: ReleaseState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeState {
    Charged,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChargeResult {
    pub state: ChargeState,
    pub version: Amount,
    pub window_id: Id,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldState {
    Unknown,
    Granted,
    Denied,
    Settled,
    Released,
    Lapsed,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGetResult {
    state: HoldState,
    amount: Option<Amount>,
    #[serde(rename = "final")]
    final_amount: Option<Amount>,
}

/// `get` result: `amount` is present for `granted`, `final` for `settled`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawGetResult")]
pub struct GetResult {
    pub state: HoldState,
    pub amount: Option<Amount>,
    pub final_amount: Option<Amount>,
}

impl TryFrom<RawGetResult> for GetResult {
    type Error = String;
    fn try_from(raw: RawGetResult) -> Result<Self, String> {
        if raw.state == HoldState::Granted && raw.amount.is_none() {
            return Err("granted state requires amount".into());
        }
        if raw.state == HoldState::Settled && raw.final_amount.is_none() {
            return Err("settled state requires final".into());
        }
        Ok(GetResult {
            state: raw.state,
            amount: raw.amount,
            final_amount: raw.final_amount,
        })
    }
}

/// A success frame whose `result` type depends on the op that was sent.
/// `contract_version`, `ok`, `op` and `request_id` are checked against the
/// request by [`crate::binding::verify_frame`], not here.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame<R> {
    pub contract_version: String,
    pub ok: bool,
    pub op: Op,
    #[serde(default)]
    pub request_id: Option<Id>,
    pub envelope: Envelope,
    pub result: R,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub retry: Retry,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorFrame {
    pub contract_version: String,
    pub ok: bool,
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded<R> {
    Success(Box<Frame<R>>),
    Error(ErrorFrame),
}

/// Decodes exactly one response frame (single JSON document, optional
/// trailing newline) as either a typed success frame for the op that was
/// sent or an error frame.
pub fn decode<R: DeserializeOwned>(bytes: &[u8]) -> Result<Decoded<R>, WireError> {
    let value: Value =
        oneshot_runner::parse_single_frame(bytes).map_err(|e| WireError::Frame(e.to_string()))?;
    match value.get("ok").and_then(Value::as_bool) {
        Some(true) => serde_json::from_value(value)
            .map(|frame| Decoded::Success(Box::new(frame)))
            .map_err(shape),
        Some(false) => serde_json::from_value(value)
            .map(Decoded::Error)
            .map_err(shape),
        None => Err(WireError::Shape("`ok` must be a boolean".into())),
    }
}

/// The op-specific part of a request frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RequestBody {
    Describe,
    Balance,
    Reserve {
        request_id: String,
        amount: Amount,
        lease_secs: u64,
        lane_ref: String,
    },
    Settle {
        request_id: String,
        seq: u32,
        actual: Amount,
        basis: Id,
        usage_known: bool,
        pricing_version: Id,
    },
    Release {
        request_id: String,
    },
    Charge {
        request_id: String,
        amount: Amount,
        basis: Id,
        usage_known: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        event_window_hint: Option<Id>,
    },
    Get {
        request_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Request {
    pub contract_version: &'static str,
    pub installation_id: String,
    pub pool: Pool,
    pub unit: Unit,
    #[serde(flatten)]
    pub body: RequestBody,
}

impl Request {
    pub fn new(installation_id: impl Into<String>, pool: Pool, body: RequestBody) -> Self {
        Request {
            contract_version: CONTRACT_VERSION,
            installation_id: installation_id.into(),
            pool,
            unit: Unit::UsdCents,
            body,
        }
    }

    /// Serializes the frame, refusing one the connector must not receive:
    /// the outgoing side is held to `request.schema.json` as strictly as the
    /// incoming side is held to the response schema.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        if matches!(&self.body, RequestBody::Reserve { amount, .. } if amount.value() == 0) {
            return Err(WireError::ZeroHold);
        }
        self.check_fields()?;
        let bytes = serde_json::to_vec(self).map_err(shape)?;
        if bytes.len() > oneshot_runner::MAX_REQUEST_BYTES {
            return Err(WireError::RequestTooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    fn check_fields(&self) -> Result<(), WireError> {
        fn uuid_like(value: &str) -> bool {
            value.len() == 36
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        }
        fn reserve_id(value: &str) -> bool {
            value
                .split_once(':')
                .is_some_and(|(a, b)| uuid_like(a) && uuid_like(b))
        }
        if !uuid_like(&self.installation_id) {
            return Err(WireError::InvalidRequest("installation_id"));
        }
        let ok = |good: bool, field: &'static str| {
            if good {
                Ok(())
            } else {
                Err(WireError::InvalidRequest(field))
            }
        };
        match &self.body {
            RequestBody::Describe | RequestBody::Balance => Ok(()),
            RequestBody::Reserve {
                request_id,
                lease_secs,
                lane_ref,
                ..
            } => {
                ok(reserve_id(request_id), "request_id")?;
                ok((3600..=2_678_400).contains(lease_secs), "lease_secs")?;
                ok(
                    lane_ref.len() == 64
                        && lane_ref
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "lane_ref",
                )
            }
            RequestBody::Settle {
                request_id, seq, ..
            } => {
                ok(reserve_id(request_id), "request_id")?;
                ok((1..=i32::MAX as u32).contains(seq), "seq")
            }
            RequestBody::Release { request_id } | RequestBody::Get { request_id } => {
                ok(reserve_id(request_id), "request_id")
            }
            RequestBody::Charge { request_id, .. } => ok(uuid_like(request_id), "request_id"),
        }
    }
}
