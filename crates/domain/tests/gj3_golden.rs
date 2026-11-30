//! GJ3 v1 conformance: per-task facts recompute from the fixture amounts and
//! the cohort aggregate equals the hand-derived golden file exactly.

use libra_governor_domain::gj3::{
    task_facts, Amount, AmountUnit, CohortAggregator, CohortTask, Coverage, CoverageFlag,
    OutcomeClass, OverrunClass, TaskInputs,
};
use serde_json::Value;

const COHORT: &str = include_str!("../../../schemas/sync/0.1/fixtures/cohort-basic.json");
const EXPECTED: &str =
    include_str!("../../../schemas/sync/0.1/fixtures/cohort-basic.expected.json");

fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).expect("fixture value parses")
}

fn amount(v: &Value) -> Amount {
    Amount {
        value: v["value"].as_u64(),
        unit: parse(&v["unit"]),
    }
}

fn flag(v: &Value) -> CoverageFlag {
    parse(v)
}

fn inputs(r: &Value) -> TaskInputs {
    let g = &r["gj3"];
    TaskInputs {
        outcome_class: parse(&r["outcome_class"]),
        duration_ms: r["duration_ms"].as_u64().expect("duration_ms"),
        settled: amount(&r["settled"]),
        admission_p90: amount(&r["admission_p90"]),
        duration_p90_ms: r["duration_p90_ms"].as_u64(),
        loop_detected: g["loop_detected"].as_bool().expect("loop_detected"),
        post_hoc_regret: g["post_hoc_regret"].as_bool(),
        unauthorized_boundary_crossing: g["unauthorized_boundary_crossing"].as_bool(),
    }
}

#[test]
fn per_task_facts_match_stored_fixture_facts() {
    let doc: Value = serde_json::from_str(COHORT).expect("cohort json");
    let mut n = 0;
    for b in doc["batches"].as_array().expect("batches") {
        for r in b["records"].as_array().expect("records") {
            let f = task_facts(&inputs(r));
            let g = &r["gj3"];
            assert_eq!(f.on_budget, g["on_budget"].as_bool(), "{}", r["task_id"]);
            assert_eq!(f.on_time, g["on_time"].as_bool(), "{}", r["task_id"]);
            let want: OverrunClass = parse(&g["overrun_class"]);
            assert_eq!(f.overrun_class, want, "{}", r["task_id"]);
            n += 1;
        }
    }
    assert!(n > 0);
}

#[test]
fn cohort_aggregate_equals_golden_exactly() {
    let doc: Value = serde_json::from_str(COHORT).expect("cohort json");
    let mut agg = CohortAggregator::new();
    for b in doc["batches"].as_array().expect("batches") {
        agg.add_sync_gap(b["sync_gap"]["count"].as_u64().expect("gap count"));
        for r in b["records"].as_array().expect("records") {
            agg.add_task(CohortTask {
                installation_id: r["installation_id"].as_str().expect("inst").to_owned(),
                task_id: r["task_id"].as_str().expect("task").to_owned(),
                revision: r["revision"].as_u64().expect("revision"),
                outcome_class: parse(&r["outcome_class"]),
                facts: task_facts(&inputs(r)),
                coverage: Coverage {
                    hooks: flag(&r["coverage"]["hooks"]),
                    gateway: flag(&r["coverage"]["gateway"]),
                    codex: flag(&r["coverage"]["codex"]),
                },
            });
        }
    }
    let mut got = serde_json::to_value(agg.finish()).expect("serialize");
    got["synthetic"] = Value::Bool(true); // fixture-only marker
    let want: Value = serde_json::from_str(EXPECTED).expect("expected json");
    assert_eq!(got, want);
}

fn base() -> TaskInputs {
    let usd = |v| Amount {
        value: v,
        unit: AmountUnit::UsdCents,
    };
    TaskInputs {
        outcome_class: OutcomeClass::Succeeded,
        duration_ms: 10,
        settled: usd(Some(200)),
        admission_p90: usd(Some(100)),
        duration_p90_ms: Some(20),
        loop_detected: false,
        post_hoc_regret: None,
        unauthorized_boundary_crossing: Some(false),
    }
}

#[test]
fn overrun_amount_and_p90_hit() {
    let f = task_facts(&base());
    assert_eq!(f.overrun_amount, Some(100));
    assert_eq!(f.p90_hit, Some(false));
    assert_eq!(f.overrun_class, OverrunClass::Rational);

    let mut within = base();
    within.settled.value = Some(100);
    let f = task_facts(&within);
    assert_eq!(f.overrun_amount, Some(0));
    assert_eq!(f.p90_hit, Some(true));
    assert_eq!(f.overrun_class, OverrunClass::None);
}

#[test]
fn unknown_or_mismatched_amounts_are_not_evaluable() {
    let mut unknown = base();
    unknown.settled.value = None;
    let f = task_facts(&unknown);
    assert_eq!(f.overrun_class, OverrunClass::NotEvaluable);
    assert_eq!(f.on_budget, None);
    assert_eq!(f.overrun_amount, None);

    let mut mismatch = base();
    mismatch.settled.unit = AmountUnit::Tokens;
    assert_eq!(
        task_facts(&mismatch).overrun_class,
        OverrunClass::NotEvaluable
    );
}

#[test]
fn unattested_or_unknown_crossing_overrun_is_unclassified() {
    let mut a = base();
    a.outcome_class = OutcomeClass::Unattested;
    assert_eq!(task_facts(&a).overrun_class, OverrunClass::Unclassified);

    let mut b = base();
    b.unauthorized_boundary_crossing = None;
    assert_eq!(task_facts(&b).overrun_class, OverrunClass::Unclassified);
}

#[test]
fn failure_loop_or_regret_makes_overrun_avoidable() {
    let mut f = base();
    f.outcome_class = OutcomeClass::Failed;
    assert_eq!(task_facts(&f).overrun_class, OverrunClass::Avoidable);

    let mut l = base();
    l.loop_detected = true;
    assert_eq!(task_facts(&l).overrun_class, OverrunClass::Avoidable);

    let mut r = base();
    r.post_hoc_regret = Some(true);
    assert_eq!(task_facts(&r).overrun_class, OverrunClass::Avoidable);
}

#[test]
fn missing_duration_p90_is_not_evaluable_for_time_only() {
    let mut t = base();
    t.duration_p90_ms = None;
    let f = task_facts(&t);
    assert_eq!(f.on_time, None);
    assert_eq!(f.overrun_class, OverrunClass::Rational);
    assert_eq!(f.p90_hit, Some(false)); // budget known-missed
}
