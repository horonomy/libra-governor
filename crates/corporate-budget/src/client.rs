//! Process client for the corporate budget authority connector
//! (contract sections 1, 4 and 5; HORO-2570 P4).
//!
//! This is the **only** caller of [`oneshot_runner::run_one_shot`] with a
//! corporate registration. Trust rests on the registration being loaded
//! from the authentic approval store (the approval digests inside it are
//! compared with disk, not independently attested), and on the connector
//! directory not being writable by the Libra principal or other users:
//! the executable is digested by path and then executed by path, so a
//! writable path leaves a swap window between the two. Before every spawn it re-validates the
//! registration and re-measures the approved identity from disk
//! ([`identity::verify_identity`]), caps the deadline at
//! [`MAX_TIMEOUT`], then decodes the single response frame and verifies it
//! against the approved binding ([`crate::binding`]). Every failure becomes
//! a typed [`CallError`] that says whether the authority may have applied
//! the op ([`Certainty::InDoubt`]) and whether it trips the shared
//! [`CircuitBreaker`]. Error values never carry connector payload or
//! stderr, only our own typed causes.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use oneshot_runner::RunError;
use serde::de::DeserializeOwned;

use crate::binding::{self, BindingError};
use crate::identity::{self, IdentityError};
use crate::registration::{Registration, RegistrationError};
use crate::trust::{self, TrustReason};
use crate::wire::{
    self, Amount, BalanceResult, ChargeResult, Decoded, DescribeResult, ErrorCode, Frame,
    GetResult, Id, Op, ReleaseResult, Request, RequestBody, ReserveResult, Retry, SettleResult,
    WireError, CONTRACT_VERSION,
};

/// Hard cap on one connector call, independent of the registration (which
/// validates the same bound): with the runner's two join graces it keeps one
/// call on an idle serial daemon under the client's 5 s timeout.
pub const MAX_TIMEOUT: Duration = Duration::from_millis(1_500);

/// The settle basis the contract reserves for a superseded expired hold.
pub const LOCAL_EXPIRY_BASIS: &str = "local_expiry";

/// First open interval after a failure; doubles per consecutive failure.
pub const BREAKER_BASE_OPEN: Duration = Duration::from_secs(30);
/// Backoff ceiling, matching the reconciler's 15 minute retry cap.
pub const BREAKER_MAX_OPEN: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open {
        until: Instant,
    },
    /// One probe call has been let through; its outcome decides the next
    /// state. Further calls are refused until it is recorded.
    HalfOpen,
}

/// Shared by admission and the reconciler. A plain value: time is injected
/// by the caller so every transition is unit-testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreaker {
    state: BreakerState,
    consecutive_failures: u32,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        CircuitBreaker {
            state: BreakerState::Closed,
            consecutive_failures: 0,
        }
    }
}

impl CircuitBreaker {
    /// Asks permission to spawn. `Err(remaining)` means do not spawn;
    /// `remaining` is zero while a half-open probe is in flight. An open
    /// breaker whose interval has elapsed becomes half-open and admits
    /// exactly one probe.
    pub fn check(&mut self, now: Instant) -> Result<(), Duration> {
        match self.state {
            BreakerState::Closed => Ok(()),
            BreakerState::HalfOpen => Err(Duration::ZERO),
            BreakerState::Open { until } => {
                if now >= until {
                    self.state = BreakerState::HalfOpen;
                    Ok(())
                } else {
                    Err(until - now)
                }
            }
        }
    }

    /// Read-only view of [`Self::check`]: would a call be allowed now?
    pub fn would_allow(&self, now: Instant) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::HalfOpen => false,
            BreakerState::Open { until } => now >= until,
        }
    }

    pub fn is_open(&self, now: Instant) -> bool {
        !self.would_allow(now)
    }

    pub fn record_success(&mut self) {
        self.state = BreakerState::Closed;
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let doublings = (self.consecutive_failures - 1).min(16);
        let open_for = BREAKER_BASE_OPEN
            .saturating_mul(1u32 << doublings)
            .min(BREAKER_MAX_OPEN);
        self.state = BreakerState::Open {
            until: now + open_for,
        };
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// Whether the authority may have applied the op (contract section 5
/// journal column: `in_doubt` versus a definite outcome).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Certainty {
    /// Nothing reached the authority, or it answered with a final refusal.
    Definite,
    /// The op may or may not have been applied; resolve with `get`.
    InDoubt,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    #[error("registration is invalid: {0}")]
    Registration(RegistrationError),
    #[error("approved identity check failed: {0}")]
    Identity(IdentityError),
    /// The connector path failed the permission check ([`crate::trust`]);
    /// carries the reason only, never a path.
    #[error("connector path is not trusted: {}", .0.as_str())]
    Untrusted(TrustReason),
    #[error("request could not be encoded: {0}")]
    Encode(WireError),
    #[error("circuit open, retry in {retry_in:?}")]
    CircuitOpen { retry_in: Duration },
    #[error("connector could not be spawned")]
    Spawn,
    #[error("connector call exceeded its deadline")]
    Timeout,
    #[error("connector exited non-zero or was signalled")]
    Exit,
    #[error("connector response exceeded the size cap")]
    Oversize,
    #[error("connector i/o failure")]
    Io,
    #[error("connector response was not exactly one valid frame")]
    Garbage,
    #[error("response failed the binding check: {0}")]
    Binding(BindingError),
    #[error("authority error {code:?} (retry {retry:?})")]
    Authority { code: ErrorCode, retry: Retry },
}

impl CallError {
    /// The wire code this failure is treated as in the section 5 table, if
    /// it has one.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            CallError::Authority { code, .. } => Some(*code),
            CallError::Binding(error) => Some(error.classify()),
            CallError::Timeout
            | CallError::Exit
            | CallError::Oversize
            | CallError::Io
            | CallError::Garbage
            | CallError::Spawn => Some(ErrorCode::Unavailable),
            CallError::Registration(_)
            | CallError::Identity(_)
            | CallError::Untrusted(_)
            | CallError::Encode(_)
            | CallError::CircuitOpen { .. } => None,
        }
    }

    pub fn certainty(&self) -> Certainty {
        match self {
            // Never sent: no process started or nothing was spawned.
            CallError::Registration(_)
            | CallError::Identity(_)
            | CallError::Untrusted(_)
            | CallError::Encode(_)
            | CallError::CircuitOpen { .. }
            | CallError::Spawn => Certainty::Definite,
            // `not_authorized` is a final refusal (journal `rejected`).
            CallError::Authority {
                code: ErrorCode::NotAuthorized,
                ..
            } => Certainty::Definite,
            CallError::Timeout
            | CallError::Exit
            | CallError::Oversize
            | CallError::Io
            | CallError::Garbage
            | CallError::Binding(_)
            | CallError::Authority { .. } => Certainty::InDoubt,
        }
    }

    pub fn is_in_doubt(&self) -> bool {
        self.certainty() == Certainty::InDoubt
    }

    /// Whether this failure opens (or re-opens) the circuit. The connector
    /// answering with `conflict` or `not_authorized` is healthy, so those
    /// keep it closed; local config/identity/encode failures never reached
    /// the connector at all.
    pub fn trips_breaker(&self) -> bool {
        match self {
            CallError::Registration(_)
            | CallError::Identity(_)
            | CallError::Untrusted(_)
            | CallError::Encode(_)
            | CallError::CircuitOpen { .. } => false,
            CallError::Authority { code, .. } => {
                !matches!(code, ErrorCode::Conflict | ErrorCode::NotAuthorized)
            }
            CallError::Spawn
            | CallError::Timeout
            | CallError::Exit
            | CallError::Oversize
            | CallError::Io
            | CallError::Garbage
            | CallError::Binding(_) => true,
        }
    }
}

fn op_of(body: &RequestBody) -> Op {
    match body {
        RequestBody::Describe => Op::Describe,
        RequestBody::Balance => Op::Balance,
        RequestBody::Reserve { .. } => Op::Reserve,
        RequestBody::Settle { .. } => Op::Settle,
        RequestBody::Release { .. } => Op::Release,
        RequestBody::Charge { .. } => Op::Charge,
        RequestBody::Get { .. } => Op::Get,
    }
}

fn request_id_of(body: &RequestBody) -> Option<String> {
    match body {
        RequestBody::Describe | RequestBody::Balance => None,
        RequestBody::Reserve { request_id, .. }
        | RequestBody::Settle { request_id, .. }
        | RequestBody::Release { request_id }
        | RequestBody::Charge { request_id, .. }
        | RequestBody::Get { request_id } => Some(request_id.clone()),
    }
}

fn classify_run_error(error: RunError) -> CallError {
    match error {
        RunError::Spawn(..) => CallError::Spawn,
        RunError::Timeout | RunError::Cancelled => CallError::Timeout,
        RunError::NonZeroExit(_) => CallError::Exit,
        RunError::ResponseTooLarge => CallError::Oversize,
        RunError::Io(_) => CallError::Io,
        RunError::RequestTooLarge(size) => CallError::Encode(WireError::RequestTooLarge(size)),
    }
}

/// Invokes one registered connector. One `Client` per registration; it owns
/// the breaker that admission and the reconciler share.
#[derive(Debug)]
pub struct Client {
    registration: Registration,
    installation_id: String,
    breaker: CircuitBreaker,
}

impl Client {
    pub fn new(registration: Registration, installation_id: impl Into<String>) -> Self {
        Client {
            registration,
            installation_id: installation_id.into(),
            breaker: CircuitBreaker::default(),
        }
    }

    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    pub fn breaker(&self) -> &CircuitBreaker {
        &self.breaker
    }

    /// The deadline one call gets: the registration's, never above the cap.
    pub fn effective_timeout(&self) -> Duration {
        Duration::from_millis(self.registration.timeout_ms).min(MAX_TIMEOUT)
    }

    fn spawn_and_decode<R: DeserializeOwned>(
        &self,
        request: &[u8],
        op: Op,
        request_id: Option<&str>,
    ) -> Result<Box<Frame<R>>, CallError> {
        let transport = &self.registration.transport;
        // No external cancellation in v0.0.5: the deadline is the bound.
        let cancel = AtomicBool::new(false);
        let bytes = oneshot_runner::run_one_shot(
            &transport.executable,
            &transport.args,
            request,
            self.effective_timeout(),
            &cancel,
        )
        .map_err(classify_run_error)?;
        match wire::decode::<R>(&bytes).map_err(|_| CallError::Garbage)? {
            Decoded::Success(frame) => {
                binding::verify_frame(&self.registration.binding, op, request_id, &frame)
                    .map_err(CallError::Binding)?;
                Ok(frame)
            }
            Decoded::Error(frame) => {
                if frame.contract_version != CONTRACT_VERSION {
                    return Err(CallError::Binding(BindingError::ContractVersion(
                        frame.contract_version,
                    )));
                }
                Err(CallError::Authority {
                    code: frame.error.code,
                    retry: frame.error.retry,
                })
            }
        }
    }

    /// `verify` is the op-specific check on a decoded success frame (grant
    /// completeness, capability gate). It runs before the breaker records
    /// the outcome so that a binding failure which section 5 says opens
    /// the circuit (a partial grant, a capability-gate failure) does.
    fn exchange<R: DeserializeOwned>(
        &mut self,
        body: RequestBody,
        verify: impl FnOnce(&Registration, &Frame<R>) -> Result<(), BindingError>,
    ) -> Result<Box<Frame<R>>, CallError> {
        let op = op_of(&body);
        let request_id = request_id_of(&body);
        self.registration
            .validate()
            .map_err(CallError::Registration)?;
        identity::verify_identity(&self.registration).map_err(CallError::Identity)?;
        // Before anything is encoded or spawned: a connector whose path an
        // untrusted user could rewrite is never run, even with unchanged digests.
        trust::check_registration(&self.registration)
            .map_err(|refusal| CallError::Untrusted(refusal.reason))?;
        let request = Request::new(
            self.installation_id.clone(),
            self.registration.binding.pool.clone(),
            body,
        )
        .encode()
        .map_err(CallError::Encode)?;
        self.breaker
            .check(Instant::now())
            .map_err(|retry_in| CallError::CircuitOpen { retry_in })?;

        let outcome = self
            .spawn_and_decode::<R>(&request, op, request_id.as_deref())
            .and_then(|frame| {
                verify(&self.registration, &frame).map_err(CallError::Binding)?;
                Ok(frame)
            });
        match &outcome {
            Err(error) if error.trips_breaker() => self.breaker.record_failure(Instant::now()),
            _ => self.breaker.record_success(),
        }
        outcome
    }

    /// Approval-time capability probe: also applies the capability gate.
    pub fn describe(&mut self) -> Result<Box<Frame<DescribeResult>>, CallError> {
        self.exchange::<DescribeResult>(RequestBody::Describe, |registration, frame| {
            binding::verify_describe(&registration.binding, frame)
        })
    }

    pub fn balance(&mut self) -> Result<Box<Frame<BalanceResult>>, CallError> {
        self.exchange(RequestBody::Balance, |_, _| Ok(()))
    }

    /// A partial grant is a [`BindingError::PartialGrant`] failure.
    pub fn reserve(
        &mut self,
        request_id: &str,
        amount: Amount,
        lane_ref: &str,
    ) -> Result<Box<Frame<ReserveResult>>, CallError> {
        let body = RequestBody::Reserve {
            request_id: request_id.to_owned(),
            amount: amount.clone(),
            lease_secs: self.registration.binding.lease_secs,
            lane_ref: lane_ref.to_owned(),
        };
        self.exchange::<ReserveResult>(body, |_, frame| {
            binding::verify_grant(&amount, &frame.result)
        })
    }

    pub fn settle(
        &mut self,
        request_id: &str,
        seq: u32,
        actual: Amount,
        usage_known: bool,
        pricing_version: Id,
    ) -> Result<Box<Frame<SettleResult>>, CallError> {
        self.exchange(
            RequestBody::Settle {
                request_id: request_id.to_owned(),
                seq,
                actual,
                basis: self.registration.binding.amount_basis.clone(),
                usage_known,
                pricing_version,
            },
            |_, _| Ok(()),
        )
    }

    /// The mirror of a superseded expired hold (contract section 9):
    /// `settle(actual = 0, usage_known = false, basis = "local_expiry")`.
    /// The basis is reserved by the contract and exempt from
    /// `accepted_bases`, so it is not the registration's `amount_basis`.
    pub fn settle_local_expiry(
        &mut self,
        request_id: &str,
        seq: u32,
        pricing_version: Id,
    ) -> Result<Box<Frame<SettleResult>>, CallError> {
        self.exchange(
            RequestBody::Settle {
                request_id: request_id.to_owned(),
                seq,
                actual: Amount::parse("0").expect("zero is a canonical amount"),
                basis: Id::new(LOCAL_EXPIRY_BASIS).expect("the reserved basis is a valid id"),
                usage_known: false,
                pricing_version,
            },
            |_, _| Ok(()),
        )
    }

    pub fn release(&mut self, request_id: &str) -> Result<Box<Frame<ReleaseResult>>, CallError> {
        self.exchange(
            RequestBody::Release {
                request_id: request_id.to_owned(),
            },
            |_, _| Ok(()),
        )
    }

    pub fn charge(
        &mut self,
        request_id: &str,
        amount: Amount,
        usage_known: bool,
        event_window_hint: Option<Id>,
    ) -> Result<Box<Frame<ChargeResult>>, CallError> {
        self.exchange(
            RequestBody::Charge {
                request_id: request_id.to_owned(),
                amount,
                basis: self.registration.binding.amount_basis.clone(),
                usage_known,
                event_window_hint,
            },
            |_, _| Ok(()),
        )
    }

    pub fn get(&mut self, request_id: &str) -> Result<Box<Frame<GetResult>>, CallError> {
        self.exchange(
            RequestBody::Get {
                request_id: request_id.to_owned(),
            },
            |_, _| Ok(()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn closed_breaker_allows_and_success_keeps_it_closed() {
        let now = Instant::now();
        let mut breaker = CircuitBreaker::default();
        assert!(breaker.check(now).is_ok());
        breaker.record_success();
        assert!(breaker.check(now).is_ok());
        assert_eq!(breaker.consecutive_failures(), 0);
    }

    #[test]
    fn failure_opens_for_the_base_interval_and_refuses_with_remaining_time() {
        let now = Instant::now();
        let mut breaker = CircuitBreaker::default();
        breaker.record_failure(now);
        assert!(breaker.is_open(now));
        assert_eq!(breaker.check(now + secs(10)), Err(secs(20)));
        assert!(!breaker.would_allow(now + secs(29)));
        assert!(breaker.would_allow(now + secs(30)));
    }

    #[test]
    fn elapsed_open_admits_exactly_one_half_open_probe() {
        let now = Instant::now();
        let mut breaker = CircuitBreaker::default();
        breaker.record_failure(now);
        assert!(breaker.check(now + secs(30)).is_ok());
        assert_eq!(breaker.check(now + secs(30)), Err(Duration::ZERO));
        assert!(breaker.is_open(now + secs(31)));
    }

    #[test]
    fn probe_success_closes_and_resets_the_count() {
        let now = Instant::now();
        let mut breaker = CircuitBreaker::default();
        breaker.record_failure(now);
        breaker.record_failure(now + secs(30));
        assert!(breaker.check(now + secs(120)).is_ok());
        breaker.record_success();
        assert!(breaker.check(now + secs(120)).is_ok());
        assert_eq!(breaker.consecutive_failures(), 0);
    }

    #[test]
    fn probe_failure_reopens_with_doubled_interval_up_to_the_cap() {
        let start = Instant::now();
        let mut breaker = CircuitBreaker::default();
        breaker.record_failure(start);
        assert!(breaker.check(start + secs(30)).is_ok());
        breaker.record_failure(start + secs(30));
        // Second consecutive failure: 60 s.
        assert!(!breaker.would_allow(start + secs(30 + 59)));
        assert!(breaker.would_allow(start + secs(30 + 60)));

        let mut capped = CircuitBreaker::default();
        for _ in 0..40 {
            capped.record_failure(start);
        }
        assert!(!capped.would_allow(start + BREAKER_MAX_OPEN - secs(1)));
        assert!(capped.would_allow(start + BREAKER_MAX_OPEN));
    }

    #[test]
    fn classification_matches_the_section_5_table() {
        let rejected = CallError::Authority {
            code: ErrorCode::NotAuthorized,
            retry: Retry::Never,
        };
        assert_eq!(rejected.certainty(), Certainty::Definite);
        assert!(!rejected.trips_breaker());

        let conflict = CallError::Authority {
            code: ErrorCode::Conflict,
            retry: Retry::Never,
        };
        assert!(conflict.is_in_doubt());
        assert!(!conflict.trips_breaker());

        for code in [
            ErrorCode::Unavailable,
            ErrorCode::Internal,
            ErrorCode::Unauthenticated,
            ErrorCode::WrongPool,
            ErrorCode::Invalid,
            ErrorCode::Incompatible,
        ] {
            let error = CallError::Authority {
                code,
                retry: Retry::Later,
            };
            assert!(error.is_in_doubt(), "{code:?}");
            assert!(error.trips_breaker(), "{code:?}");
        }

        for error in [
            CallError::Timeout,
            CallError::Exit,
            CallError::Oversize,
            CallError::Io,
            CallError::Garbage,
        ] {
            assert!(error.is_in_doubt() && error.trips_breaker(), "{error:?}");
        }

        // Nothing was sent: definite, and a failed spawn still opens.
        assert_eq!(CallError::Spawn.certainty(), Certainty::Definite);
        assert!(CallError::Spawn.trips_breaker());
        let open = CallError::CircuitOpen { retry_in: secs(1) };
        assert_eq!(open.certainty(), Certainty::Definite);
        assert!(!open.trips_breaker());
    }

    #[test]
    fn binding_failures_classify_to_wire_codes() {
        assert_eq!(
            CallError::Binding(BindingError::PoolMismatch).code(),
            Some(ErrorCode::WrongPool)
        );
        assert_eq!(
            CallError::Binding(BindingError::ContractVersion("x".into())).code(),
            Some(ErrorCode::Incompatible)
        );
        assert_eq!(
            CallError::Binding(BindingError::PartialGrant).code(),
            Some(ErrorCode::Invalid)
        );
    }
}
