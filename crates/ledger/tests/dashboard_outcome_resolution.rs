//! The dashboard/sync outcome resolves like receipt promotion (ADR-0017):
//! scoped to the latest receipt's contract revision, authoritative
//! disagreement is a conflict (no outcome), and an unverified claim never
//! counts. Never "most recent wins".

use libra_governor_domain::{
    CompletionContract, ExecutionOutcome, ExecutionPlan, ExecutionReceipt, PlanId, TaskId,
    TaskIdentity,
};
use libra_governor_ledger::{
    DashboardTaskFilter, DashboardTaskRow, LedgerStore, OutcomeSourceKind, OutcomeState,
};
use time::OffsetDateTime;

fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_757_000_000 + secs).unwrap()
}

/// A task with a revision-1 contract, plan and receipt.
fn closed_task(store: &mut LedgerStore) -> (TaskId, PlanId) {
    let task = TaskIdentity::new(None);
    let contract = CompletionContract::first(vec![]);
    store.insert_task(&task, at(0)).unwrap();
    store.insert_contract(task.id, &contract, at(0)).unwrap();
    let plan = ExecutionPlan::new(task.id, 1, None, at(0));
    store.insert_plan(&plan).unwrap();
    let receipt = ExecutionReceipt::new(
        task.id,
        1,
        plan.id,
        5,
        vec![],
        ExecutionOutcome::Unknown,
        at(10),
    );
    store.insert_receipt(&receipt).unwrap();
    (task.id, plan.id)
}

/// Replan the task: a revision-2 contract, plan and a later receipt.
fn replan_and_close(store: &mut LedgerStore, task_id: TaskId) {
    let v2 = CompletionContract::first(vec![]).next_revision(vec![]);
    store.insert_contract(task_id, &v2, at(20)).unwrap();
    let plan = ExecutionPlan::new(task_id, 2, None, at(20));
    store.insert_plan(&plan).unwrap();
    let receipt = ExecutionReceipt::new(
        task_id,
        2,
        plan.id,
        5,
        vec![],
        ExecutionOutcome::Unknown,
        at(30),
    );
    store.insert_receipt(&receipt).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn attest(
    store: &mut LedgerStore,
    task_id: TaskId,
    plan_id: PlanId,
    key: &str,
    source: &str,
    kind: &str,
    authoritative: bool,
    secs: i64,
) {
    store
        .record_outcome_attestation(
            key,
            task_id,
            Some(plan_id),
            source,
            Some(source),
            kind,
            "[]",
            key,
            authoritative,
            at(secs),
        )
        .unwrap();
}

fn row(store: &LedgerStore, task_id: TaskId) -> DashboardTaskRow {
    store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 1,
            task_id: Some(task_id.to_string()),
            ..DashboardTaskFilter::default()
        })
        .unwrap()
        .remove(0)
}

#[test]
fn a_single_authoritative_row_resolves_to_its_kind_with_its_source() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let (task_id, plan_id) = closed_task(&mut store);
    attest(
        &mut store,
        task_id,
        plan_id,
        "a1",
        "provider",
        "completed",
        true,
        40,
    );
    let r = row(&store, task_id);
    assert_eq!(r.authoritative_outcome_kind.as_deref(), Some("completed"));
    assert_eq!(r.outcome_provenance.state, OutcomeState::Attested);
    assert_eq!(
        r.outcome_provenance.source,
        Some(OutcomeSourceKind::Provider)
    );
}

#[test]
fn conflicting_authoritative_rows_are_unattested_not_most_recent() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let (task_id, plan_id) = closed_task(&mut store);
    attest(
        &mut store,
        task_id,
        plan_id,
        "a1",
        "provider",
        "completed",
        true,
        40,
    );
    attest(
        &mut store,
        task_id,
        plan_id,
        "a2",
        "governor_local",
        "failed",
        true,
        50,
    );
    let r = row(&store, task_id);
    assert_eq!(r.authoritative_outcome_kind, None);
    assert_eq!(r.outcome_provenance.state, OutcomeState::Conflict);
    assert_eq!(r.outcome_provenance.source, None);
}

#[test]
fn an_authoritative_row_for_an_older_revision_is_ignored() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let (task_id, old_plan) = closed_task(&mut store);
    replan_and_close(&mut store, task_id);
    attest(
        &mut store,
        task_id,
        old_plan,
        "a1",
        "provider",
        "completed",
        true,
        40,
    );
    let r = row(&store, task_id);
    assert_eq!(r.authoritative_outcome_kind, None);
    assert_eq!(r.outcome_provenance.state, OutcomeState::Unattested);
}

#[test]
fn an_unverified_row_is_never_authoritative() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let (task_id, plan_id) = closed_task(&mut store);
    attest(
        &mut store,
        task_id,
        plan_id,
        "u1",
        "unverified",
        "completed",
        false,
        40,
    );
    let r = row(&store, task_id);
    assert_eq!(r.authoritative_outcome_kind, None);
    assert_eq!(r.outcome_provenance.state, OutcomeState::Unattested);
    assert_eq!(r.outcome_provenance.source, None);
}

#[test]
fn an_agreeing_pair_of_authoritative_rows_is_attested() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let (task_id, plan_id) = closed_task(&mut store);
    attest(
        &mut store, task_id, plan_id, "a1", "provider", "failed", true, 40,
    );
    attest(
        &mut store,
        task_id,
        plan_id,
        "a2",
        "governor_local",
        "failed",
        true,
        50,
    );
    let r = row(&store, task_id);
    assert_eq!(r.authoritative_outcome_kind.as_deref(), Some("failed"));
    assert_eq!(r.outcome_provenance.state, OutcomeState::Attested);
}
