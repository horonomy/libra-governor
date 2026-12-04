//! HORO-2570 criterion 9: with no `enterprise` block the local path has the
//! same ledger EFFECTS as the base release.
//!
//! One scripted local-path sequence (create pool, grant, settle, release,
//! charge, an idempotent replay and a capacity denial) runs against a fresh
//! ledger. Every table that exists at the base (`42537c4`, v0.0.4 plus the
//! v0.0.5 work before this feature) is then dumped and compared with the dump
//! captured on that base. Reservation ids are random, so UUIDs are masked.
//!
//! What it compares, and what it does not: effects, not file bytes. The file
//! differs after migration 25 adds the additive `enterprise_*` tables, and
//! `schema_migrations` records one more version; both are excluded by name.
//! A column added to a pre-existing table, or a changed value in one, fails
//! this test. Run `capture` (ignored) on the base to regenerate the golden:
//! `cargo test -p libra-governor-ledger --test local_ledger_effects_golden
//! capture -- --ignored --nocapture`.

use libra_governor_domain::{PoolId, PrincipalId, QuotaUnit, SharedPoolReservationId};
use libra_governor_ledger::{
    CapacitySource, ExecutorAttribution, LedgerStore, MeteredReserveOutcome, MeteredReserveRequest,
    SharedPoolChargeRequest, SharedPoolReserveRequest,
};
use time::OffsetDateTime;

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
}

fn pool() -> PoolId {
    PoolId("metered:acme/local".to_string())
}

fn owner() -> PrincipalId {
    PrincipalId("acme".to_string())
}

fn reserve(
    store: &mut LedgerStore,
    session: &str,
    amount: u64,
    key: &str,
) -> MeteredReserveOutcome {
    store
        .reserve_shared_metered(MeteredReserveRequest {
            base: SharedPoolReserveRequest {
                pool_id: &pool(),
                principal_id: &owner(),
                session_id: session,
                amount,
                unit: &QuotaUnit::UsdCents,
                idempotency_key: key,
                now: now(),
                ttl_secs: 3600,
                attribution: ExecutorAttribution::default(),
            },
            session_cap: None,
            capacity_source: CapacitySource::LocalConfigured { cap: 10_000 },
        })
        .unwrap()
}

fn granted(outcome: MeteredReserveOutcome) -> SharedPoolReservationId {
    match outcome {
        MeteredReserveOutcome::Granted(r) => r.id,
        other => panic!("expected Granted, got {other:?}"),
    }
}

fn charge(store: &mut LedgerStore, session: &str, amount: u64, key: &str) {
    store
        .charge_shared(SharedPoolChargeRequest {
            pool_id: &pool(),
            principal_id: &owner(),
            session_id: session,
            amount,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: key,
            now: now(),
            attribution: ExecutorAttribution::default(),
            capacity_source: CapacitySource::LocalConfigured { cap: 10_000 },
            usage_known: true,
        })
        .unwrap();
}

fn mask_uuids(text: &str) -> String {
    let bytes: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if i + 36 <= bytes.len() && is_uuid(&bytes[i..i + 36]) {
            out.push_str("<uuid>");
            i += 36;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn is_uuid(window: &[char]) -> bool {
    window.iter().enumerate().all(|(i, c)| match i {
        8 | 13 | 18 | 23 => *c == '-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Every pre-existing table, every column, every row, UUIDs masked, sorted.
fn dump(path: &std::path::Path) -> String {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .filter(|name| {
            !name.starts_with("enterprise_")
                && !name.starts_with("sync_")
                && name != "schema_migrations"
        })
        .collect();
    tables.sort();
    let mut lines = Vec::new();
    for table in tables {
        let columns: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        lines.push(format!("# {table}({})", columns.join(",")));
        let select = columns
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let mut rows: Vec<String> = conn
            .prepare(&format!("SELECT {select} FROM {table}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|r| mask_uuids(&r.unwrap()))
            .collect();
        rows.sort();
        lines.extend(rows);
    }
    lines.join("\n")
}

fn scripted_effects() -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite3");
    let mut store = LedgerStore::open(&path).unwrap();
    store
        .ensure_pool(&pool(), &QuotaUnit::UsdCents, 10_000, now())
        .unwrap();
    let first = granted(reserve(&mut store, "s1", 1_000, "k1"));
    let second = granted(reserve(&mut store, "s2", 2_000, "k2"));
    // An idempotent replay of k1 must not create a second hold.
    let _ = reserve(&mut store, "s1", 1_000, "k1");
    store.settle_shared(first, Some(400), now()).unwrap();
    store.release_shared(second, now()).unwrap();
    charge(&mut store, "s3", 250, "c1");
    charge(&mut store, "s3", 250, "c1");
    // Refused for capacity: nothing is held.
    let _ = reserve(&mut store, "s4", 1_000_000, "k3");
    drop(store);
    dump(&path)
}

/// Captured on the base `42537c4` (see the header).
const BASE_EFFECTS: &str = r####"# business_context(id,task_id,plan_id,provider_id,schema_version,priority,deadline,cost_center,advisory_criteria_json,external_refs_json,applied,received_at)
# contract_criteria(task_id,revision,ordinal,description,required)
# contracts(task_id,revision,created_at)
# events(id,task_id,occurred_at,payload_json)
# execution_lanes(lane,current_turn,exact_context)
# execution_replays(lane,operation,native_ref,turn,target_json)
# execution_turns(lane,turn,exact_identity,identity_json,task_id,initial_plan_id,state)
# gateway_requests(id,task_id,session_id,route,model,tier,decision,decision_detail_json,reservation_id,reserved_amount,settled_amount,resource_kind,usage_known,input_tokens,cache_creation_input_tokens,cache_read_input_tokens,output_tokens,max_tokens,bound_violated,pricing_version,upstream_status,terminal_state,created_at,closed_at)
# outcome_attestations(id,task_id,plan_id,source,source_id,outcome_kind,evidence_json,idempotency_key,authoritative,attested_at,contract_revision)
# plans(id,task_id,contract_revision,recon_snapshot_ref,created_at,estimate_json,task_features_json,replaces_plan_id,replan_reason_json,admission_json,dogfood_event_id,dogfood_origin_profile,dogfood_ingested_at)
# quota_pools(pool_id,unit_json,capacity,schema_version,created_at,updated_at)
'metered:acme/local'|'{"unit":"usd_cents"}'|10000|'shared-pool-reservation-v1'|'2027-01-15T08:00:00Z'|'2027-01-15T08:00:00Z'
# receipts(task_id,plan_id,contract_revision,actual_duration_secs,actual_usage_json,outcome_json,recorded_at,tool_call_count,model,provider,task_features_json,reservation_evidence_json,dogfood_event_id,dogfood_origin_profile,dogfood_ingested_at,regime_json,usage_basis)
# replan_events(id,task_id,prior_plan_id,new_plan_id,trigger,detail,remaining_estimate_json,created_at)
# replan_state(task_id,auto_replan_count,last_replan_at,tool_call_count_at_last_replan)
# reservations(id,task_id,session_id,plan_id,class,resource_kind,amount,drawn_from_reserve,state,settled_amount,usage_known,idempotency_key,created_at,expires_at,settled_at,released_at,account_id,grants_account_id,lease_kind,settled_after_expiry,legacy_pre_0011)
# resource_accounts(account_id,level,parent_account_id,resource_kind,natural_key,task_id,granted_capacity,protected_reserve,funding_lease_id,authority_source,enforcement_scope,provider_lineage_status,execution_dimension_key_json,provenance,account_schema_version,state,created_at,updated_at,closed_at)
# session_preflights(session_id,plan_id,task_id,status,created_at)
# session_tasks(session_id,task_id,created_at)
# shadow_runtime_decisions(decision_id,task_id,plan_id,session_id,proposal_kind,decision_json,decision_schema_version,elapsed_secs,tool_calls_total,decided_at,policy_json,pins_json)
# shared_charge_floor(principal_id,key_prefix,total)
# shared_hold_prompts(principal_id,session_id,prompt_id,reservation_id)
# shared_pool_provider_snapshots(pool_id,observed_at,valid_until,disclosed,used_value,declared_limit,confidence,updated_at)
# shared_pool_reservations(id,pool_id,principal_id,session_id,amount,state,settled_amount,usage_known,idempotency_key,created_at,expires_at,settled_at,released_at,schema_version,agent_id,executor_kind,charge_source,is_charge,watermark_ts,watermark_message_ids)
'<uuid>'|'metered:acme/local'|'acme'|'s1'|1000|'settled'|400|1|'k1'|'2027-01-15T08:00:00Z'|'2027-01-15T09:00:00Z'|'2027-01-15T08:00:00Z'|NULL|'shared-pool-reservation-v1'|NULL|NULL|NULL|0|NULL|NULL
'<uuid>'|'metered:acme/local'|'acme'|'s2'|2000|'released'|NULL|NULL|'k2'|'2027-01-15T08:00:00Z'|'2027-01-15T09:00:00Z'|NULL|'2027-01-15T08:00:00Z'|'shared-pool-reservation-v1'|NULL|NULL|NULL|0|NULL|NULL
'<uuid>'|'metered:acme/local'|'acme'|'s3'|250|'settled'|250|1|'c1'|'2027-01-15T08:00:00Z'|'2027-01-15T08:00:00Z'|'2027-01-15T08:00:00Z'|NULL|'shared-pool-reservation-v1'|NULL|NULL|NULL|1|NULL|NULL
# shared_retention_horizon(pool_prefix,pool_id)
# task_budget_renewals(id,task_id,amount,authority_json,contract_revision,reason,idempotency_key,settled_at_grant,active_at_grant,effective_before,effective_after,quota_status_json,schema_version,granted_at)
# task_budgets(task_id,resource_kind,hard_limit,initial_completion_reserve,completion_reserve,completion_reserve_basis,policy_json,policy_schema_version,reservation_schema_version,created_at,updated_at,lifetime_bounded)
# tasks(task_id,external_ref_kind,external_ref_value,created_at,last_event_at)
# tool_call_counts(session_id,count,last_tool_name,last_tool_at,same_tool_streak)
# webhook_deliveries(event_id,event_kind,dedupe_key,task_id,payload_json,state,attempts,next_attempt_at,last_status,last_error,created_at,delivered_at)"####;

#[test]
#[ignore = "regenerates the golden; run on the base, paste into BASE_EFFECTS"]
fn capture() {
    println!("---BEGIN---\n{}\n---END---", scripted_effects());
}

#[test]
fn the_local_ledger_effects_are_unchanged_without_an_enterprise_block() {
    assert!(
        !BASE_EFFECTS.is_empty(),
        "the base capture is missing: run `capture` on 42537c4 and paste it in"
    );
    assert_eq!(scripted_effects(), BASE_EFFECTS);
}
