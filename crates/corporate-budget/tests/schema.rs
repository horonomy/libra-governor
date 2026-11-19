//! Self-check: the Rust types and `schemas/corporate-budget/0.1` agree.
//! Good documents satisfy both; documents that break the closed shape are
//! rejected by both.

mod common;

use common::*;
use corporate_budget::identity::{approve, measure_identity};
use corporate_budget::wire::{decode, Amount, Id, Pool, Request, RequestBody, ReserveResult};
use jsonschema::{Draft, Validator};
use serde_json::{json, Value};

type Mutation = (&'static str, Box<dyn Fn(&mut Value)>);

fn validator(name: &str) -> Validator {
    let path = format!(
        "{}/../../schemas/corporate-budget/0.1/{name}.schema.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let schema: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    jsonschema::options()
        .with_draft(Draft::Draft202012)
        .should_validate_formats(true)
        .should_ignore_unknown_formats(false)
        .offline()
        .build(&schema)
        .unwrap()
}

fn pool() -> Pool {
    serde_json::from_value(json!({"account_fingerprint": "example-eng",
                                  "pool_alias": "ai-coding-usd"}))
    .unwrap()
}

fn request(body: RequestBody) -> Value {
    serde_json::from_slice(
        &Request::new(INSTALLATION_ID, pool(), body)
            .encode()
            .unwrap(),
    )
    .unwrap()
}

fn every_request() -> Vec<Value> {
    let id = |s: &str| Id::new(s).unwrap();
    let amount = |s: &str| Amount::parse(s).unwrap();
    vec![
        request(RequestBody::Describe),
        request(RequestBody::Balance),
        request(RequestBody::Reserve {
            request_id: RESERVE_ID.into(),
            amount: amount("1000"),
            lease_secs: 7200,
            lane_ref: "a".repeat(64),
        }),
        request(RequestBody::Settle {
            request_id: RESERVE_ID.into(),
            seq: 1,
            actual: amount("0"),
            basis: id("local_expiry"),
            usage_known: false,
            pricing_version: id("p1"),
        }),
        request(RequestBody::Release {
            request_id: RESERVE_ID.into(),
        }),
        request(RequestBody::Charge {
            request_id: "7c9e6679-7425-40de-944b-e07fc1f90ae7".into(),
            amount: amount("250"),
            basis: id("libra-list-price-equivalent-usd"),
            usage_known: true,
            event_window_hint: Some(id("2026-11")),
        }),
        request(RequestBody::Get {
            request_id: RESERVE_ID.into(),
        }),
    ]
}

#[test]
fn every_encoded_request_satisfies_the_request_schema() {
    let schema = validator("request");
    for request in every_request() {
        assert!(schema.is_valid(&request), "{request}");
    }
}

#[test]
fn a_request_with_an_extra_field_or_zero_hold_breaks_the_schema() {
    let schema = validator("request");
    let mut extra = every_request()[2].clone();
    extra["surprise"] = json!(1);
    assert!(!schema.is_valid(&extra));
    let mut zero = every_request()[2].clone();
    zero["amount"] = json!("0");
    assert!(!schema.is_valid(&zero));
}

fn every_response() -> Vec<Value> {
    vec![
        describe(),
        balance(),
        reserve_granted(),
        reserve_denied(),
        settle(),
        release(),
        charge(),
        get_granted(),
        error("conflict"),
    ]
}

#[test]
fn every_response_fixture_satisfies_the_response_schema() {
    let schema = validator("response");
    for response in every_response() {
        assert!(schema.is_valid(&response), "{response}");
    }
}

#[test]
fn closed_shape_violations_are_rejected_by_schema_and_decoder() {
    let schema = validator("response");
    let mutations: Vec<Mutation> = vec![
        (
            "extra top-level field",
            Box::new(|v| v["surprise"] = json!(1)),
        ),
        (
            "extra envelope field",
            Box::new(|v| v["envelope"]["surprise"] = json!(1)),
        ),
        (
            "unknown window kind",
            Box::new(|v| v["envelope"]["window"]["kind"] = json!("weekly")),
        ),
        (
            "unknown scope kind",
            Box::new(|v| v["envelope"]["scope"]["kind"] = json!("galaxy")),
        ),
        (
            "non-canonical amount",
            Box::new(|v| v["envelope"]["balance"]["limit"] = json!("050000")),
        ),
        (
            "negative limit",
            Box::new(|v| v["envelope"]["balance"]["limit"] = json!("-1")),
        ),
        (
            "negative zero remaining",
            Box::new(|v| v["envelope"]["balance"]["remaining"] = json!("-0")),
        ),
        (
            "missing balance",
            Box::new(|v| {
                v["envelope"].as_object_mut().unwrap().remove("balance");
            }),
        ),
        (
            "zero granted amount",
            Box::new(|v| v["result"]["amount"] = json!("0")),
        ),
        (
            "unknown deny code",
            Box::new(|v| {
                v["result"] = json!({"decision": "denied", "code": "nope"});
            }),
        ),
    ];
    for (name, mutate) in mutations {
        let mut value = reserve_granted();
        mutate(&mut value);
        assert!(!schema.is_valid(&value), "schema accepted: {name}");
        // A missing balance decodes (the binding check refuses it); every
        // other violation must already fail to decode.
        let decodes = decode::<ReserveResult>(&bytes(&value)).is_ok();
        assert_eq!(
            decodes,
            name == "missing balance",
            "decoder disagrees: {name}"
        );
    }
}

#[test]
fn registrations_before_and_after_approval_satisfy_the_registration_schema() {
    let schema = validator("registration");
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("connector");
    std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
    let registration = registration(exe.to_str().unwrap());
    assert!(schema.is_valid(&serde_json::to_value(&registration).unwrap()));

    let measured = measure_identity(&registration).unwrap();
    let approved = approve(registration, measured).unwrap();
    assert!(schema.is_valid(&serde_json::to_value(&approved).unwrap()));
}

#[test]
fn registration_rule_violations_are_rejected_by_the_schema() {
    let schema = validator("registration");
    let base = registration_json("/opt/example/connector");
    let mutations: Vec<Mutation> = vec![
        (
            "timeout above cap",
            Box::new(|v| v["timeout_ms"] = json!(1501)),
        ),
        (
            "lease below hold ttl",
            Box::new(|v| v["binding"]["lease_secs"] = json!(3599)),
        ),
        (
            "wrong capability",
            Box::new(|v| v["capability"] = json!("quota_observation")),
        ),
        ("extra field", Box::new(|v| v["surprise"] = json!(true))),
        (
            "approved without digests",
            Box::new(|v| v["approval"]["approved"] = json!(true)),
        ),
        (
            "relative executable",
            Box::new(|v| v["transport"]["executable"] = json!("connector")),
        ),
    ];
    for (name, mutate) in mutations {
        let mut value = base.clone();
        mutate(&mut value);
        assert!(!schema.is_valid(&value), "schema accepted: {name}");
    }
}
