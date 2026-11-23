//! Per-field checks that a success frame belongs to the approved binding
//! and is internally consistent (contract section 4). Every failure maps
//! to a wire [`ErrorCode`] via [`BindingError::classify`] so callers apply
//! the section 5 outcome table to a bad frame exactly as to an error
//! frame. A frame that fails here must not be used in any part.

use crate::registration::Binding;
use crate::wire::{
    Amount, Balance, DescribeResult, Envelope, ErrorCode, Frame, Op, ReserveResult,
    CONTRACT_VERSION,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindingError {
    #[error("contract_version {0:?} is not {CONTRACT_VERSION}")]
    ContractVersion(String),
    #[error("success frame must carry ok=true")]
    NotOk,
    #[error("response op {actual:?} does not match request op {expected:?}")]
    OpMismatch { expected: Op, actual: Op },
    #[error("request_id echo is missing, unexpected or different")]
    RequestIdMismatch,
    #[error("envelope.authority_id does not match the binding")]
    AuthorityMismatch,
    #[error("envelope.pool does not match the binding")]
    PoolMismatch,
    #[error("envelope.balance is required for this op")]
    BalanceMissing,
    #[error("describe responses must not carry envelope.balance")]
    BalanceUnexpected,
    #[error("balance identity does not hold: remaining != limit - spent_settled - spent_other - held_active")]
    BalanceIdentity,
    #[error("connector lacks required capability {0}")]
    MissingCapability(&'static str),
    #[error("binding.amount_basis is not among the authority's accepted bases")]
    BasisNotAccepted,
    #[error("reserve granted a different amount than requested")]
    PartialGrant,
}

impl BindingError {
    /// The wire error code this failure is treated as: a frame for another
    /// authority or pool is `wrong_pool`, a contract mismatch is
    /// `incompatible`, everything else is `invalid`.
    pub fn classify(&self) -> ErrorCode {
        match self {
            BindingError::ContractVersion(_) => ErrorCode::Incompatible,
            BindingError::AuthorityMismatch | BindingError::PoolMismatch => ErrorCode::WrongPool,
            _ => ErrorCode::Invalid,
        }
    }
}

/// The balance identity, computed in i128 so it cannot overflow.
fn check_balance_identity(balance: &Balance) -> Result<(), BindingError> {
    let spent = i128::from(balance.spent_settled.value())
        + i128::from(balance.spent_other.value())
        + i128::from(balance.held_active.value());
    if i128::from(balance.limit.value()) - spent == i128::from(balance.remaining.value()) {
        Ok(())
    } else {
        Err(BindingError::BalanceIdentity)
    }
}

fn verify_envelope(
    binding: &Binding,
    envelope: &Envelope,
    expect_balance: bool,
) -> Result<(), BindingError> {
    if envelope.authority_id != binding.authority_id {
        return Err(BindingError::AuthorityMismatch);
    }
    if envelope.pool != binding.pool {
        return Err(BindingError::PoolMismatch);
    }
    // `unit` is a single-variant enum on both sides, so a different unit
    // already failed to parse.
    match (&envelope.balance, expect_balance) {
        (Some(balance), true) => check_balance_identity(balance),
        (None, false) => Ok(()),
        (None, true) => Err(BindingError::BalanceMissing),
        (Some(_), false) => Err(BindingError::BalanceUnexpected),
    }
}

/// Verifies a success frame against the request that produced it.
/// `request_id` is the id the request carried, or `None` for `describe`
/// and `balance`, whose responses carry none. `describe` responses must
/// have no balance; every other op's must.
pub fn verify_frame<R>(
    binding: &Binding,
    op: Op,
    request_id: Option<&str>,
    frame: &Frame<R>,
) -> Result<(), BindingError> {
    if frame.contract_version != CONTRACT_VERSION {
        return Err(BindingError::ContractVersion(
            frame.contract_version.clone(),
        ));
    }
    if !frame.ok {
        return Err(BindingError::NotOk);
    }
    if frame.op != op {
        return Err(BindingError::OpMismatch {
            expected: op,
            actual: frame.op,
        });
    }
    if frame.request_id.as_ref().map(|id| id.as_str()) != request_id {
        return Err(BindingError::RequestIdMismatch);
    }
    verify_envelope(binding, &frame.envelope, op != Op::Describe)
}

/// Capability gate for approval-time `describe`: every capability must be
/// true (a gauge-only service belongs in quota observation) and the
/// binding's settle basis must be one the authority accepts.
pub fn verify_describe(
    binding: &Binding,
    frame: &Frame<DescribeResult>,
) -> Result<(), BindingError> {
    verify_frame(binding, Op::Describe, None, frame)?;
    let capabilities = &frame.result.capabilities;
    for (name, present) in [
        ("reserve", capabilities.reserve),
        ("settle", capabilities.settle),
        ("release", capabilities.release),
        ("charge", capabilities.charge),
        ("get", capabilities.get),
    ] {
        if !present {
            return Err(BindingError::MissingCapability(name));
        }
    }
    if !frame.result.accepted_bases.contains(&binding.amount_basis) {
        return Err(BindingError::BasisNotAccepted);
    }
    Ok(())
}

/// Partial grants are not accepted: a granted amount must equal the
/// requested one.
pub fn verify_grant(requested: &Amount, result: &ReserveResult) -> Result<(), BindingError> {
    match result {
        ReserveResult::Granted { amount, .. } if amount != requested => {
            Err(BindingError::PartialGrant)
        }
        _ => Ok(()),
    }
}
