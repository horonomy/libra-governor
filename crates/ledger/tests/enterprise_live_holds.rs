//! HORO-2570 P8: the read-only list of live acked holds that status uses to
//! count lease-lapsed lanes.

use libra_governor_domain::{PoolId, PrincipalId, QuotaUnit};
use libra_governor_ledger::{
    CapacitySource, EnterpriseOpState, EnterpriseReserveOutcome, LedgerStore,
    MeteredReserveRequest, OpDetail, SharedPoolReserveRequest,
};
use time::OffsetDateTime;

const INSTALLATION: &str = "install-1";
const TTL: u64 = 3600;

fn t(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs).unwrap()
}

fn reserve(store: &mut LedgerStore, session: &str, request_id: &str, now: OffsetDateTime) {
    let pool = PoolId("metered:local-budget/live-holds".to_string());
    let owner = PrincipalId("local-budget".to_string());
    let outcome = store
        .reserve_shared_with_enterprise_op(
            MeteredReserveRequest {
                base: SharedPoolReserveRequest {
                    pool_id: &pool,
                    principal_id: &owner,
                    session_id: session,
                    amount: 1_000,
                    unit: &QuotaUnit::UsdCents,
                    idempotency_key: request_id,
                    now,
                    ttl_secs: TTL,
                    attribution: Default::default(),
                },
                session_cap: None,
                capacity_source: CapacitySource::LocalConfigured { cap: 10_000 },
            },
            None,
            INSTALLATION,
            request_id,
        )
        .unwrap();
    assert!(matches!(outcome, EnterpriseReserveOutcome::Granted { .. }));
}

fn ack(store: &mut LedgerStore, request_id: &str, now: OffsetDateTime) {
    store
        .transition_enterprise_op(
            request_id,
            EnterpriseOpState::Acked,
            now,
            OpDetail::default(),
        )
        .unwrap();
}

#[test]
fn only_acked_unexpired_holds_of_this_installation_are_live() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    store
        .ensure_pool(
            &PoolId("metered:local-budget/live-holds".to_string()),
            &QuotaUnit::UsdCents,
            10_000,
            t(0),
        )
        .unwrap();
    reserve(&mut store, "acked", "req-acked", t(1));
    ack(&mut store, "req-acked", t(2));
    reserve(&mut store, "pending", "req-pending", t(1));
    reserve(&mut store, "expiring", "req-expiring", t(1));
    ack(&mut store, "req-expiring", t(2));

    assert_eq!(
        store
            .enterprise_live_acked_reserve_ids(INSTALLATION, t(10))
            .unwrap(),
        vec!["req-acked".to_string(), "req-expiring".to_string()]
    );
    assert!(store
        .enterprise_live_acked_reserve_ids("another", t(10))
        .unwrap()
        .is_empty());
    // Past the local expiry a hold is no longer live.
    assert!(store
        .enterprise_live_acked_reserve_ids(INSTALLATION, t(2 * TTL as i64))
        .unwrap()
        .is_empty());
}
