//! Closed-schema, quantity and framing behaviour of the wire types.

mod common;

use common::*;
use corporate_budget::wire::{
    decode, Amount, AmountError, Decoded, DescribeResult, ErrorCode, GetResult, Id, Pool, Request,
    RequestBody, ReserveResult, SignedAmount, WireError,
};
use serde_json::{json, Value};

fn rejected(value: &Value) -> bool {
    matches!(
        decode::<ReserveResult>(&bytes(value)),
        Err(WireError::Shape(_))
    )
}

#[test]
fn a_granted_reserve_frame_decodes() {
    let Decoded::Success(frame) = decode::<ReserveResult>(&bytes(&reserve_granted())).unwrap()
    else {
        panic!("expected a success frame");
    };
    assert!(matches!(frame.result, ReserveResult::Granted { .. }));
    assert_eq!(frame.envelope.balance.unwrap().remaining.value(), 34_500);
}

#[test]
fn an_error_frame_decodes_to_its_code() {
    let Decoded::Error(frame) = decode::<ReserveResult>(&bytes(&error("wrong_pool"))).unwrap()
    else {
        panic!("expected an error frame");
    };
    assert_eq!(frame.error.code, ErrorCode::WrongPool);
}

#[test]
fn unknown_fields_are_rejected_at_every_level() {
    for path in [
        vec![],
        vec!["envelope"],
        vec!["envelope", "pool"],
        vec!["envelope", "scope"],
        vec!["envelope", "window"],
        vec!["envelope", "balance"],
        vec!["result"],
    ] {
        let mut value = reserve_granted();
        let mut node = &mut value;
        for key in &path {
            node = &mut node[*key];
        }
        node["surprise"] = json!(1);
        assert!(rejected(&value), "unknown field accepted at {path:?}");
    }
    let mut error_frame = error("internal");
    error_frame["error"]["surprise"] = json!(1);
    assert!(decode::<ReserveResult>(&bytes(&error_frame)).is_err());
}

#[test]
fn unknown_enum_values_are_rejected() {
    let mutations: [(&[&str], &str); 4] = [
        (&["envelope", "scope", "kind"], "galaxy"),
        (&["envelope", "window", "kind"], "weekly"),
        (&["envelope", "unit"], "tokens"),
        (&["result", "decision"], "maybe"),
    ];
    for (path, bad) in mutations {
        let mut value = reserve_granted();
        let mut node = &mut value;
        for key in &path[..path.len() - 1] {
            node = &mut node[*key];
        }
        node[path[path.len() - 1]] = json!(bad);
        assert!(rejected(&value), "unknown enum accepted at {path:?}");
    }
    assert!(decode::<ReserveResult>(&bytes(&error("bogus"))).is_err());
    assert!(rejected(&reserve_denied_with("nope")));
}

fn reserve_denied_with(code: &str) -> Value {
    let mut value = reserve_denied();
    value["result"]["code"] = json!(code);
    value
}

#[test]
fn a_zero_or_missing_granted_amount_is_rejected() {
    let mut zero = reserve_granted();
    zero["result"]["amount"] = json!("0");
    assert!(rejected(&zero));
    let mut missing = reserve_granted();
    missing["result"].as_object_mut().unwrap().remove("amount");
    assert!(rejected(&missing));
}

#[test]
fn a_frame_without_a_boolean_ok_is_rejected() {
    let mut value = reserve_granted();
    value["ok"] = json!("yes");
    assert!(matches!(
        decode::<ReserveResult>(&bytes(&value)),
        Err(WireError::Shape(_))
    ));
}

#[test]
fn extra_output_after_the_frame_is_a_framing_error() {
    let mut raw = bytes(&reserve_granted());
    raw.extend_from_slice(b"\n{}");
    assert!(matches!(
        decode::<ReserveResult>(&raw),
        Err(WireError::Frame(_))
    ));
    let mut newline = bytes(&reserve_granted());
    newline.push(b'\n');
    assert!(decode::<ReserveResult>(&newline).is_ok());
}

#[test]
fn amounts_are_canonical_and_bounded_by_i64_max() {
    assert_eq!(Amount::parse("0").unwrap().value(), 0);
    assert_eq!(
        Amount::parse("9223372036854775807").unwrap().value(),
        i64::MAX
    );
    for (raw, error) in [
        ("", AmountError::Empty),
        ("01", AmountError::LeadingZero),
        ("-1", AmountError::NotDecimal),
        ("1.5", AmountError::NotDecimal),
        ("1e3", AmountError::NotDecimal),
        (" 1", AmountError::NotDecimal),
        ("9223372036854775808", AmountError::OutOfRange),
        ("99999999999999999999", AmountError::OutOfRange),
    ] {
        assert_eq!(Amount::parse(raw), Err(error), "{raw:?}");
    }
}

#[test]
fn only_a_signed_amount_may_be_negative() {
    assert_eq!(SignedAmount::parse("-123").unwrap().value(), -123);
    assert_eq!(SignedAmount::parse("0").unwrap().value(), 0);
    for raw in [
        "-0",
        "--1",
        "-",
        "-01",
        "+1",
        "9223372036854775808",
        "-9223372036854775809",
    ] {
        assert!(SignedAmount::parse(raw).is_err(), "{raw:?}");
    }
}

#[test]
fn a_get_result_requires_the_fields_its_state_implies() {
    for body in [json!({"state": "granted"}), json!({"state": "settled"})] {
        assert!(serde_json::from_value::<GetResult>(body).is_err());
    }
    let settled = serde_json::from_value::<GetResult>(json!({"state": "settled", "final": "9"}));
    assert_eq!(settled.unwrap().final_amount.unwrap().value(), 9);
    assert!(serde_json::from_value::<GetResult>(json!({"state": "unknown"})).is_ok());
}

#[test]
fn describe_text_and_id_limits_are_enforced() {
    let mut value = describe();
    value["envelope"]["scope"]["display"] = json!("x".repeat(65));
    assert!(matches!(
        decode::<DescribeResult>(&bytes(&value)),
        Err(WireError::Shape(_))
    ));
    assert!(Id::new("x".repeat(128)).is_ok());
    assert!(Id::new("x".repeat(129)).is_err());
    assert!(Id::new("").is_err());
}

fn pool() -> Pool {
    serde_json::from_value(json!({"account_fingerprint": "a", "pool_alias": "b"})).unwrap()
}

#[test]
fn a_zero_hold_is_never_sent() {
    let body = RequestBody::Reserve {
        request_id: RESERVE_ID.into(),
        amount: Amount::parse("0").unwrap(),
        lease_secs: 7200,
        lane_ref: "0".repeat(64),
    };
    assert_eq!(
        Request::new(INSTALLATION_ID, pool(), body).encode(),
        Err(WireError::ZeroHold)
    );
}

#[test]
fn the_largest_schema_valid_request_fits_the_frame_cap_with_room_to_spare() {
    // Every outgoing field is bounded by the request schema, so the size cap in
    // `encode` is defence in depth that no valid request can reach. Pin that
    // invariant: the biggest valid settle (128-char ids, i64::MAX amount) must
    // stay far below the one-shot runner's request cap.
    let long = "a".repeat(128);
    let big_pool: Pool =
        serde_json::from_value(json!({"account_fingerprint": long, "pool_alias": long})).unwrap();
    let body = RequestBody::Settle {
        request_id: RESERVE_ID.into(),
        seq: i32::MAX as u32,
        actual: Amount::parse(&i64::MAX.to_string()).unwrap(),
        basis: Id::new(&long).unwrap(),
        usage_known: true,
        pricing_version: Id::new(&long).unwrap(),
    };
    let bytes = Request::new(INSTALLATION_ID, big_pool, body)
        .encode()
        .unwrap();
    assert!(bytes.len() < oneshot_runner::MAX_REQUEST_BYTES / 4);
}

#[test]
fn a_settle_request_serializes_the_contract_field_names() {
    let body = RequestBody::Settle {
        request_id: RESERVE_ID.into(),
        seq: 1,
        actual: Amount::parse("900").unwrap(),
        basis: Id::new("local_expiry").unwrap(),
        usage_known: false,
        pricing_version: Id::new("p1").unwrap(),
    };
    let value: Value = serde_json::from_slice(
        &Request::new(INSTALLATION_ID, pool(), body)
            .encode()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(value["op"], "settle");
    assert_eq!(value["seq"], 1);
    assert_eq!(value["actual"], "900");
    assert_eq!(value["unit"], "usd_cents");
    assert_eq!(value["contract_version"], "libra.corporate-budget/0.1");
}

fn reserve_body(request_id: &str, lease_secs: u64, lane_ref: &str) -> RequestBody {
    RequestBody::Reserve {
        request_id: request_id.into(),
        amount: Amount::parse("1000").unwrap(),
        lease_secs,
        lane_ref: lane_ref.into(),
    }
}

#[test]
fn outgoing_fields_outside_the_request_schema_are_never_sent() {
    let lane = "0".repeat(64);
    let cases = [
        (reserve_body("not-an-id", 7200, &lane), "request_id"),
        (reserve_body(RESERVE_ID, 1, &lane), "lease_secs"),
        (reserve_body(RESERVE_ID, 2_678_401, &lane), "lease_secs"),
        (reserve_body(RESERVE_ID, 7200, "short"), "lane_ref"),
        (
            RequestBody::Settle {
                request_id: RESERVE_ID.into(),
                seq: 0,
                actual: Amount::parse("1").unwrap(),
                basis: Id::new("b").unwrap(),
                usage_known: true,
                pricing_version: Id::new("v5").unwrap(),
            },
            "seq",
        ),
        (
            RequestBody::Settle {
                request_id: RESERVE_ID.into(),
                seq: 2_147_483_648,
                actual: Amount::parse("1").unwrap(),
                basis: Id::new("b").unwrap(),
                usage_known: true,
                pricing_version: Id::new("v5").unwrap(),
            },
            "seq",
        ),
        (
            RequestBody::Release {
                request_id: "x".into(),
            },
            "request_id",
        ),
    ];
    for (body, field) in cases {
        assert_eq!(
            Request::new(INSTALLATION_ID, pool(), body).encode(),
            Err(WireError::InvalidRequest(field)),
            "{field}"
        );
    }
    assert_eq!(
        Request::new("not-a-uuid", pool(), RequestBody::Describe).encode(),
        Err(WireError::InvalidRequest("installation_id"))
    );
    assert!(Request::new(
        INSTALLATION_ID,
        pool(),
        reserve_body(RESERVE_ID, 7200, &lane)
    )
    .encode()
    .is_ok());
}
