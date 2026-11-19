//! Envelope binding checks: each mismatch is named and classified.

mod common;

use common::*;
use corporate_budget::binding::{verify_describe, verify_frame, verify_grant, BindingError};
use corporate_budget::wire::{
    decode, Amount, BalanceResult, Decoded, DescribeResult, ErrorCode, Frame, Op, ReserveResult,
};
use serde_json::{json, Value};

fn binding() -> corporate_budget::registration::Binding {
    registration("/opt/example/connector").binding
}

fn reserve_frame(value: &Value) -> Frame<ReserveResult> {
    match decode(&bytes(value)).unwrap() {
        Decoded::Success(frame) => *frame,
        Decoded::Error(_) => panic!("expected a success frame"),
    }
}

fn check_reserve(value: &Value) -> Result<(), BindingError> {
    verify_frame(
        &binding(),
        Op::Reserve,
        Some(RESERVE_ID),
        &reserve_frame(value),
    )
}

#[test]
fn a_matching_frame_passes() {
    assert_eq!(check_reserve(&reserve_granted()), Ok(()));
}

#[test]
fn each_envelope_mismatch_is_named_and_classified() {
    let cases: [(&[&str], &str, ErrorCode); 3] = [
        (
            &["envelope", "authority_id"],
            "someone-else",
            ErrorCode::WrongPool,
        ),
        (
            &["envelope", "pool", "account_fingerprint"],
            "other-account",
            ErrorCode::WrongPool,
        ),
        (
            &["envelope", "pool", "pool_alias"],
            "other-pool",
            ErrorCode::WrongPool,
        ),
    ];
    for (path, bad, code) in cases {
        let mut value = reserve_granted();
        let mut node = &mut value;
        for key in &path[..path.len() - 1] {
            node = &mut node[*key];
        }
        node[path[path.len() - 1]] = json!(bad);
        let error = check_reserve(&value).unwrap_err();
        assert_eq!(error.classify(), code, "{path:?}");
    }
}

#[test]
fn echo_and_version_mismatches_are_classified() {
    let mut version = reserve_granted();
    version["contract_version"] = json!("libra.corporate-budget/0.2");
    let error = check_reserve(&version).unwrap_err();
    assert!(matches!(error, BindingError::ContractVersion(_)));
    assert_eq!(error.classify(), ErrorCode::Incompatible);

    let mut op = balance();
    op["op"] = json!("release");
    let Decoded::Success(frame) = decode::<BalanceResult>(&bytes(&op)).unwrap() else {
        panic!("expected a success frame");
    };
    assert!(matches!(
        verify_frame(&binding(), Op::Balance, None, &frame),
        Err(BindingError::OpMismatch { .. })
    ));

    let mut wrong_id = reserve_granted();
    wrong_id["request_id"] = json!("not-the-reserve-id");
    assert_eq!(
        check_reserve(&wrong_id),
        Err(BindingError::RequestIdMismatch)
    );

    let mut missing_id = reserve_granted();
    missing_id.as_object_mut().unwrap().remove("request_id");
    assert_eq!(
        check_reserve(&missing_id),
        Err(BindingError::RequestIdMismatch)
    );

    // `decode` routes `ok:false` to the error shape, so a success `Frame`
    // with `ok == false` can only be built by hand; `verify_frame` still
    // refuses it.
    let mut not_ok = reserve_frame(&reserve_granted());
    not_ok.ok = false;
    assert_eq!(
        verify_frame(&binding(), Op::Reserve, Some(RESERVE_ID), &not_ok),
        Err(BindingError::NotOk)
    );
    assert_eq!(BindingError::NotOk.classify(), ErrorCode::Invalid);
}

#[test]
fn a_balance_response_must_not_carry_a_request_id() {
    let Decoded::Success(frame) = decode::<BalanceResult>(&bytes(&balance())).unwrap() else {
        panic!("expected a success frame");
    };
    assert_eq!(verify_frame(&binding(), Op::Balance, None, &frame), Ok(()));
    assert_eq!(
        verify_frame(&binding(), Op::Balance, Some(RESERVE_ID), &frame),
        Err(BindingError::RequestIdMismatch)
    );
}

#[test]
fn the_balance_identity_is_enforced() {
    let mut value = reserve_granted();
    value["envelope"]["balance"]["remaining"] = json!("34501");
    assert_eq!(check_reserve(&value), Err(BindingError::BalanceIdentity));
}

#[test]
fn an_overrun_reports_a_negative_remaining() {
    let mut value = reserve_granted();
    value["envelope"]["balance"]["remaining"] = json!("-15500");
    value["envelope"]["balance"]["spent_settled"] = json!("62000");
    assert_eq!(check_reserve(&value), Ok(()));
}

#[test]
fn the_balance_identity_cannot_overflow() {
    let max = i64::MAX.to_string();
    let mut value = reserve_granted();
    value["envelope"]["balance"] = json!({
        "limit": max, "spent_settled": max, "held_active": max, "spent_other": "0",
        "remaining": format!("-{max}"), "version": "1"
    });
    assert_eq!(check_reserve(&value), Ok(()));
}

#[test]
fn balance_presence_follows_the_op() {
    let mut missing = reserve_granted();
    missing["envelope"]
        .as_object_mut()
        .unwrap()
        .remove("balance");
    assert_eq!(check_reserve(&missing), Err(BindingError::BalanceMissing));

    let mut value = describe();
    value["envelope"]["balance"] = reserve_granted()["envelope"]["balance"].clone();
    let Decoded::Success(frame) = decode::<DescribeResult>(&bytes(&value)).unwrap() else {
        panic!("expected a success frame");
    };
    assert_eq!(
        verify_describe(&binding(), &frame),
        Err(BindingError::BalanceUnexpected)
    );
}

fn describe_frame(value: &Value) -> Frame<DescribeResult> {
    match decode(&bytes(value)).unwrap() {
        Decoded::Success(frame) => *frame,
        Decoded::Error(_) => panic!("expected a success frame"),
    }
}

#[test]
fn a_complete_describe_passes_the_capability_gate() {
    assert_eq!(
        verify_describe(&binding(), &describe_frame(&describe())),
        Ok(())
    );
}

#[test]
fn every_missing_capability_blocks_the_admission_source() {
    for name in ["reserve", "settle", "release", "charge", "get"] {
        let mut value = describe();
        value["result"]["capabilities"][name] = json!(false);
        let error = verify_describe(&binding(), &describe_frame(&value)).unwrap_err();
        assert_eq!(error, BindingError::MissingCapability(name));
    }
}

#[test]
fn the_binding_basis_must_be_accepted_by_the_authority() {
    let mut value = describe();
    value["result"]["accepted_bases"] = json!(["billed-usd"]);
    assert_eq!(
        verify_describe(&binding(), &describe_frame(&value)),
        Err(BindingError::BasisNotAccepted)
    );
}

#[test]
fn a_partial_grant_is_refused() {
    let frame = reserve_frame(&reserve_granted());
    assert_eq!(
        verify_grant(&Amount::parse("1000").unwrap(), &frame.result),
        Ok(())
    );
    assert_eq!(
        verify_grant(&Amount::parse("1500").unwrap(), &frame.result),
        Err(BindingError::PartialGrant)
    );
    let denied = reserve_frame(&reserve_denied());
    assert_eq!(
        verify_grant(&Amount::parse("1500").unwrap(), &denied.result),
        Ok(())
    );
}
