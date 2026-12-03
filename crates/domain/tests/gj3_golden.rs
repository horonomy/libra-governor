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
fn budget_boundary_and_classes() {
    let f = task_facts(&base());
    assert_eq!(f.on_budget, Some(false));
    assert_eq!(f.overrun_class, OverrunClass::Rational);

    // settled == P90 is within budget (<=), and a within-budget task has no overrun.
    let mut equal = base();
    equal.settled.value = Some(100);
    let f = task_facts(&equal);
    assert_eq!(f.on_budget, Some(true));
    assert_eq!(f.overrun_class, OverrunClass::None);

    // duration == duration P90 is on time (<=).
    let mut on_edge = base();
    on_edge.duration_ms = 20;
    assert_eq!(task_facts(&on_edge).on_time, Some(true));
    on_edge.duration_ms = 21;
    assert_eq!(task_facts(&on_edge).on_time, Some(false));
}

#[test]
fn unknown_or_mismatched_amounts_are_not_evaluable() {
    let mut unknown = base();
    unknown.settled.value = None;
    let f = task_facts(&unknown);
    assert_eq!(f.overrun_class, OverrunClass::NotEvaluable);
    assert_eq!(f.on_budget, None);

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
}

#[test]
fn mismatched_unit_with_both_values_known_is_not_evaluable() {
    let mut m = base();
    m.admission_p90.unit = AmountUnit::Tokens;
    let f = task_facts(&m);
    assert_eq!(f.on_budget, None);
    assert_eq!(f.overrun_class, OverrunClass::NotEvaluable);
}

#[test]
fn abandoned_is_avoidable_and_regret_false_does_not_force_avoidable() {
    let mut a = base();
    a.outcome_class = OutcomeClass::Abandoned;
    assert_eq!(task_facts(&a).overrun_class, OverrunClass::Avoidable);

    let mut r = base();
    r.post_hoc_regret = Some(false);
    assert_eq!(task_facts(&r).overrun_class, OverrunClass::Rational);
}

fn cohort_task(id: &str, revision: u64, outcome: OutcomeClass) -> CohortTask {
    CohortTask {
        installation_id: "inst".to_owned(),
        task_id: id.to_owned(),
        revision,
        outcome_class: outcome,
        facts: task_facts(&base()),
        coverage: Coverage {
            hooks: CoverageFlag::Covered,
            gateway: CoverageFlag::Unknown,
            codex: CoverageFlag::NotCovered,
        },
    }
}

fn finish_json(tasks: Vec<CohortTask>) -> Value {
    let mut agg = CohortAggregator::new();
    for t in tasks {
        agg.add_task(t);
    }
    serde_json::to_value(agg.finish()).expect("serialize")
}

#[test]
fn highest_revision_wins_regardless_of_arrival_order() {
    let ascending = finish_json(vec![
        cohort_task("t", 1, OutcomeClass::Failed),
        cohort_task("t", 2, OutcomeClass::Succeeded),
    ]);
    let descending = finish_json(vec![
        cohort_task("t", 2, OutcomeClass::Succeeded),
        cohort_task("t", 1, OutcomeClass::Failed),
    ]);
    assert_eq!(ascending, descending);
    assert_eq!(ascending["tasks_counted"], 1);
    assert_eq!(ascending["superseded_revisions_ignored"], 1);
    assert_eq!(ascending["outcomes"]["succeeded"], 1);
    assert_eq!(ascending["outcomes"]["failed"], 0);
}

#[test]
fn equal_revision_keeps_the_first_seen() {
    let j = finish_json(vec![
        cohort_task("t", 3, OutcomeClass::Failed),
        cohort_task("t", 3, OutcomeClass::Succeeded),
    ]);
    assert_eq!(j["tasks_counted"], 1);
    assert_eq!(j["outcomes"]["failed"], 1);
    assert_eq!(j["outcomes"]["succeeded"], 0);
}
