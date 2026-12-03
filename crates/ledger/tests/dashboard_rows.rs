//! `LedgerStore::dashboard_task_rows` reads existing tables only: order,
//! keyset paging, filters, and the open-task (no receipt) shape.

use libra_governor_domain::{
    CompletionContract, CompletionCriterion, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
    ResourceAmount, TaskIdentity,
};
use libra_governor_ledger::{DashboardTaskFilter, LedgerStore};
use time::OffsetDateTime;

fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_757_000_000 + secs).unwrap()
}

fn add_task(store: &mut LedgerStore, secs: i64, closed: bool) -> String {
    let task = TaskIdentity::new(None);
    let contract = CompletionContract::first(vec![CompletionCriterion::required("done")]);
    let plan = ExecutionPlan::new(task.id, contract.revision, None, at(secs));
    store.insert_task(&task, at(secs)).unwrap();
    store.insert_contract(task.id, &contract, at(secs)).unwrap();
    store.insert_plan(&plan).unwrap();
    if closed {
        let receipt = ExecutionReceipt::new(
            task.id,
            contract.revision,
            plan.id,
            7,
            vec![ResourceAmount::Tokens(1234)],
            ExecutionOutcome::Unknown,
            at(secs + 10),
        );
        store.insert_receipt(&receipt).unwrap();
    }
    task.id.to_string()
}

fn filter(limit: u32) -> DashboardTaskFilter {
    DashboardTaskFilter {
        limit,
        ..DashboardTaskFilter::default()
    }
}

#[test]
fn rows_are_newest_first_and_open_tasks_have_no_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite3");
    let mut store = LedgerStore::open(&path).unwrap();
    let old = add_task(&mut store, 0, true);
    let mid = add_task(&mut store, 100, false);
    let new = add_task(&mut store, 200, true);
    drop(store);

    let ro = LedgerStore::open_read_only(&path).unwrap();
    let rows = ro.dashboard_task_rows(&filter(10)).unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.task_id.clone()).collect();
    assert_eq!(ids, vec![new, mid.clone(), old]);
    assert!(rows[0].receipt.is_some());
    assert!(rows[1].receipt.is_none());
    assert_eq!(rows[0].receipt.as_ref().unwrap().actual_duration_secs, 7);
    assert!(rows.iter().all(|r| r.authoritative_outcome_kind.is_none()));
}

#[test]
fn keyset_paging_since_until_and_single_task_filters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite3");
    let mut store = LedgerStore::open(&path).unwrap();
    for i in 0..5 {
        add_task(&mut store, i * 100, true);
    }
    let first = store.dashboard_task_rows(&filter(2)).unwrap();
    assert_eq!(first.len(), 2);
    let last = first.last().unwrap();
    let next = store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 10,
            before: Some((last.created_at.clone(), last.task_id.clone())),
            ..DashboardTaskFilter::default()
        })
        .unwrap();
    assert_eq!(next.len(), 3);
    assert!(next.iter().all(|r| r.created_at < last.created_at));

    let all = store.dashboard_task_rows(&filter(10)).unwrap();
    let since = all[1].created_at.clone();
    let recent = store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 10,
            since: Some(since.clone()),
            ..DashboardTaskFilter::default()
        })
        .unwrap();
    assert_eq!(recent.len(), 2);
    let until = store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 10,
            until: Some(since),
            ..DashboardTaskFilter::default()
        })
        .unwrap();
    assert_eq!(until.len(), 3);
    let one = store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 10,
            task_id: Some(all[3].task_id.clone()),
            ..DashboardTaskFilter::default()
        })
        .unwrap();
    assert_eq!(one.len(), 1);
    assert!(store
        .dashboard_task_rows(&DashboardTaskFilter {
            limit: 10,
            task_id: Some("no-such-task".into()),
            ..DashboardTaskFilter::default()
        })
        .unwrap()
        .is_empty());
}

#[test]
fn last_activity_is_none_for_an_empty_ledger() {
    let store = LedgerStore::open_in_memory().unwrap();
    assert_eq!(store.dashboard_last_activity().unwrap(), None);
}
