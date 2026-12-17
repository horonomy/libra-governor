//! D5 (founder decision, 2026-12-17): loop detection, post-hoc regret and
//! an actual overrun are distinct signals. A loop or regret signal alone is
//! never an overrun; an overrun needs evidence that the applicable budget
//! was exceeded. Signals may coexist, and unknown stays unknown.

use libra_governor_domain::gj3::{
    task_facts, Amount, AmountUnit, OutcomeClass, OverrunClass, TaskInputs,
};

fn amt(v: Option<u64>) -> Amount {
    Amount {
        value: v,
        unit: AmountUnit::UsdCents,
    }
}

fn base(settled: Option<u64>, p90: Option<u64>) -> TaskInputs {
    TaskInputs {
        outcome_class: OutcomeClass::Succeeded,
        duration_ms: 1_000,
        settled: amt(settled),
        admission_p90: amt(p90),
        duration_p90_ms: Some(2_000),
        loop_detected: false,
        post_hoc_regret: None,
        unauthorized_boundary_crossing: Some(false),
    }
}

#[test]
fn loop_alone_within_budget_is_not_an_overrun() {
    let i = TaskInputs {
        loop_detected: true,
        ..base(Some(50), Some(100))
    };
    let f = task_facts(&i);
    assert_eq!(f.on_budget, Some(true));
    assert_eq!(f.overrun_class, OverrunClass::None);
}

#[test]
fn regret_alone_within_budget_is_not_an_overrun() {
    let i = TaskInputs {
        post_hoc_regret: Some(true),
        ..base(Some(100), Some(100))
    };
    assert_eq!(task_facts(&i).overrun_class, OverrunClass::None);
}

#[test]
fn loop_or_regret_with_unknown_budget_stays_not_evaluable() {
    for (l, r) in [(true, None), (false, Some(true)), (true, Some(true))] {
        let i = TaskInputs {
            loop_detected: l,
            post_hoc_regret: r,
            ..base(None, Some(100))
        };
        assert_eq!(task_facts(&i).overrun_class, OverrunClass::NotEvaluable);
    }
}

#[test]
fn signals_only_classify_an_overrun_that_the_budget_evidence_established() {
    let looped = TaskInputs {
        loop_detected: true,
        ..base(Some(150), Some(100))
    };
    assert_eq!(task_facts(&looped).overrun_class, OverrunClass::Avoidable);
    let regret = TaskInputs {
        post_hoc_regret: Some(true),
        ..base(Some(150), Some(100))
    };
    assert_eq!(task_facts(&regret).overrun_class, OverrunClass::Avoidable);
}

#[test]
fn signals_coexist_without_masking_each_other() {
    // Loop + regret + failure on an overrun: still one overrun, classed avoidable.
    let i = TaskInputs {
        outcome_class: OutcomeClass::Failed,
        loop_detected: true,
        post_hoc_regret: Some(true),
        ..base(Some(150), Some(100))
    };
    let f = task_facts(&i);
    assert_eq!(f.on_budget, Some(false));
    assert_eq!(f.overrun_class, OverrunClass::Avoidable);
}

#[test]
fn unknown_regret_is_not_treated_as_no_regret_or_regret() {
    let i = TaskInputs {
        post_hoc_regret: None,
        unauthorized_boundary_crossing: None,
        ..base(Some(150), Some(100))
    };
    assert_eq!(task_facts(&i).overrun_class, OverrunClass::Unclassified);
}

#[test]
fn being_late_is_not_a_cost_overrun() {
    let i = TaskInputs {
        duration_ms: 9_000,
        ..base(Some(50), Some(100))
    };
    let f = task_facts(&i);
    assert_eq!(f.on_time, Some(false));
    assert_eq!(f.overrun_class, OverrunClass::None);
}
