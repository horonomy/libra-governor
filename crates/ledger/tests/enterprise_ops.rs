//! HORO-2570: the enterprise budget op journal (`enterprise_budget_ops`).
//!
//! Evidence class: ledger-level, `TestOwnedLive` -- every pool, hold and op is
//! created by the test with an injected clock; no authority is contacted.

use libra_governor_domain::{PoolId, PrincipalId, QuotaUnit, ReservationState};
use libra_governor_ledger::{
    backoff_delay, next_attempt_at, CapacitySource, EnterpriseOp, EnterpriseOpError,
    EnterpriseOpKind, EnterpriseOpState, EnterpriseReserveOutcome, LedgerStore,
    MeteredReserveOutcome, MeteredReserveRequest, MirrorBacklogItem, NewMirrorOp, OpDetail,
    OrphanExpiries, SettleWatermark, SharedPoolChargeRequest, SharedPoolReserveRequest,
    BACKOFF_CAP_SECS, EXPIRY_BASIS,
};
use std::sync::OnceLock;

use time::{Duration, OffsetDateTime};

const INSTALLATION: &str = "install-1";
const CAP: u64 = 10_000;
const TTL: u64 = 3600;

fn t(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs).unwrap()
}

fn pool_id() -> PoolId {
    PoolId("metered:local-budget/enterprise-ops".to_string())
}

fn owner() -> PrincipalId {
    PrincipalId("local-budget".to_string())
}

fn new_store() -> LedgerStore {
    let mut store = LedgerStore::open_in_memory().unwrap();
    store
        .ensure_pool(&pool_id(), &QuotaUnit::UsdCents, CAP, t(0))
        .unwrap();
    store
}

fn request<'a>(
    session: &'a str,
    amount: u64,
    key: &'a str,
    now: OffsetDateTime,
) -> MeteredReserveRequest<'a> {
    static POOL: OnceLock<PoolId> = OnceLock::new();
    static OWNER: OnceLock<PrincipalId> = OnceLock::new();
    MeteredReserveRequest {
        base: SharedPoolReserveRequest {
            pool_id: POOL.get_or_init(pool_id),
            principal_id: OWNER.get_or_init(owner),
            session_id: session,
            amount,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: key,
            now,
            ttl_secs: TTL,
            attribution: Default::default(),
        },
        session_cap: None,
        capacity_source: CapacitySource::LocalConfigured { cap: CAP },
    }
}

fn enterprise_reserve(
    store: &mut LedgerStore,
    session: &str,
    amount: u64,
    request_id: &str,
    now: OffsetDateTime,
) -> (libra_governor_domain::SharedPoolReservationId, EnterpriseOp) {
    match store
        .reserve_shared_with_enterprise_op(
            request(session, amount, request_id, now),
            None,
            INSTALLATION,
            request_id,
        )
        .unwrap()
    {
        EnterpriseReserveOutcome::Granted { reservation, op } => (reservation.id, *op),
        other => panic!("expected Granted, got {other:?}"),
    }
}

fn ack(store: &mut LedgerStore, request_id: &str, now: OffsetDateTime) -> EnterpriseOp {
    store
        .transition_enterprise_op(
            request_id,
            EnterpriseOpState::Acked,
            now,
            OpDetail::default(),
        )
        .unwrap()
}

fn backlog(store: &LedgerStore, now: OffsetDateTime) -> Vec<MirrorBacklogItem> {
    store
        .enterprise_mirror_backlog(INSTALLATION, now, 100)
        .unwrap()
}

fn charge(store: &mut LedgerStore, key: &str, amount: u64, now: OffsetDateTime) {
    store
        .charge_shared(SharedPoolChargeRequest {
            pool_id: &pool_id(),
            principal_id: &owner(),
            session_id: "sub",
            amount,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: key,
            now,
            attribution: Default::default(),
            capacity_source: CapacitySource::LocalConfigured { cap: CAP },
            usage_known: true,
        })
        .unwrap();
}

fn charge_ids(items: &[MirrorBacklogItem]) -> Vec<u64> {
    items
        .iter()
        .filter(|i| i.kind == EnterpriseOpKind::Charge)
        .map(|i| i.amount)
        .collect()
}

#[test]
fn reserve_journals_a_pending_op_in_the_same_transaction() {
    let mut store = new_store();
    let (id, op) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    assert_eq!(op.state, EnterpriseOpState::Pending);
    assert_eq!(op.kind, EnterpriseOpKind::Reserve);
    assert_eq!(op.reservation_id, Some(id));
    assert_eq!(op.amount, 1_000);
    assert_eq!(op.attempts, 0);
    assert_eq!(store.enterprise_op("req-1").unwrap(), Some(op.clone()));
    assert_eq!(store.enterprise_reserve_op_for(id).unwrap(), Some(op));
    assert_eq!(
        store.get_shared_reservation(id).unwrap().unwrap().state,
        ReservationState::Active
    );
}

#[test]
fn a_denied_local_reserve_journals_nothing() {
    let mut store = new_store();
    let outcome = store
        .reserve_shared_with_enterprise_op(
            request("s1", CAP + 1, "req-big", t(1)),
            None,
            INSTALLATION,
            "req-big",
        )
        .unwrap();
    assert!(matches!(
        outcome,
        EnterpriseReserveOutcome::NotGranted(MeteredReserveOutcome::Insufficient { .. })
    ));
    assert_eq!(store.enterprise_op("req-big").unwrap(), None);
}

#[test]
fn a_reused_request_id_rolls_back_the_new_grant() {
    let mut store = new_store();
    enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    let err = store
        .reserve_shared_with_enterprise_op(
            request("s2", 2_000, "other-key", t(2)),
            None,
            INSTALLATION,
            "req-1",
        )
        .unwrap_err();
    assert!(matches!(err, EnterpriseOpError::RequestIdConflict));
    let admission = store.pool_admission(&pool_id(), t(3)).unwrap().unwrap();
    assert_eq!(admission.active, 1_000, "the second grant must not survive");
}

#[test]
fn transitions_are_idempotent_and_final_states_never_regress() {
    let mut store = new_store();
    enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));

    let first = store
        .transition_enterprise_op(
            "req-1",
            EnterpriseOpState::Acked,
            t(2),
            OpDetail {
                error_code: None,
                authority_version: Some(7),
            },
        )
        .unwrap();
    assert_eq!(first.state, EnterpriseOpState::Acked);
    assert_eq!(first.authority_version, Some(7));
    assert_eq!(first.updated_at, t(2));

    // Replay with a later clock and an older version changes nothing.
    let replay = store
        .transition_enterprise_op(
            "req-1",
            EnterpriseOpState::Acked,
            t(9),
            OpDetail {
                error_code: None,
                authority_version: Some(3),
            },
        )
        .unwrap();
    assert_eq!(replay, first);

    for to in [
        EnterpriseOpState::Pending,
        EnterpriseOpState::InDoubt,
        EnterpriseOpState::Rejected,
        EnterpriseOpState::Resolved,
    ] {
        let err = store
            .transition_enterprise_op("req-1", to, t(10), OpDetail::default())
            .unwrap_err();
        assert!(
            matches!(err, EnterpriseOpError::IllegalTransition { from, to: got }
                if from == EnterpriseOpState::Acked && got == to),
            "acked -> {to:?} must be refused, got {err:?}"
        );
    }
    assert_eq!(store.enterprise_op("req-1").unwrap().unwrap(), first);

    assert!(matches!(
        store.transition_enterprise_op(
            "missing",
            EnterpriseOpState::Acked,
            t(1),
            OpDetail::default()
        ),
        Err(EnterpriseOpError::NotFound(_))
    ));
}

#[test]
fn the_authority_version_only_grows() {
    let mut store = new_store();
    let (id, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    ack(&mut store, "req-1", t(2));
    store.settle_shared(id, Some(500), t(3)).unwrap();
    store
        .ensure_enterprise_mirror_op(
            NewMirrorOp {
                request_id: "settle-1",
                installation_id: INSTALLATION,
                kind: EnterpriseOpKind::Settle,
                reservation_id: id,
                amount: 500,
                basis: None,
            },
            t(4),
        )
        .unwrap();
    store
        .transition_enterprise_op(
            "settle-1",
            EnterpriseOpState::InDoubt,
            t(5),
            OpDetail {
                error_code: Some("unavailable"),
                authority_version: Some(10),
            },
        )
        .unwrap();
    let acked = store
        .transition_enterprise_op(
            "settle-1",
            EnterpriseOpState::Acked,
            t(6),
            OpDetail {
                error_code: None,
                authority_version: Some(4),
            },
        )
        .unwrap();
    assert_eq!(acked.authority_version, Some(10));
    assert_eq!(acked.last_error_code.as_deref(), Some("unavailable"));
}

#[test]
fn legal_paths_for_reserve_and_mirror_ops() {
    let mut store = new_store();
    let (id, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    let go = |store: &mut LedgerStore, rid: &str, to| {
        store.transition_enterprise_op(rid, to, t(5), OpDetail::default())
    };

    // pending -> in_doubt -> resolved; an in-doubt reserve is never acked.
    go(&mut store, "req-1", EnterpriseOpState::InDoubt).unwrap();
    assert!(matches!(
        go(&mut store, "req-1", EnterpriseOpState::Acked),
        Err(EnterpriseOpError::IllegalTransition { .. })
    ));
    assert!(matches!(
        go(&mut store, "req-1", EnterpriseOpState::Rejected),
        Err(EnterpriseOpError::IllegalTransition { .. })
    ));
    go(&mut store, "req-1", EnterpriseOpState::Resolved).unwrap();
    assert!(matches!(
        go(&mut store, "req-1", EnterpriseOpState::InDoubt),
        Err(EnterpriseOpError::IllegalTransition { .. })
    ));

    // A mirror op may be acked or rejected from in_doubt, and rejected from pending.
    for (rid, kind, via_doubt, end) in [
        (
            "m-ack",
            EnterpriseOpKind::Charge,
            true,
            EnterpriseOpState::Acked,
        ),
        (
            "m-rej",
            EnterpriseOpKind::Release,
            true,
            EnterpriseOpState::Rejected,
        ),
        (
            "m-rej2",
            EnterpriseOpKind::Settle,
            false,
            EnterpriseOpState::Rejected,
        ),
    ] {
        store
            .ensure_enterprise_mirror_op(
                NewMirrorOp {
                    request_id: rid,
                    installation_id: INSTALLATION,
                    kind,
                    reservation_id: id,
                    amount: 1,
                    basis: None,
                },
                t(2),
            )
            .unwrap();
        if via_doubt {
            go(&mut store, rid, EnterpriseOpState::InDoubt).unwrap();
        }
        assert_eq!(go(&mut store, rid, end).unwrap().state, end);
    }
}

#[test]
fn mirror_op_journalling_is_idempotent_and_guarded() {
    let mut store = new_store();
    let (id, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    let new = NewMirrorOp {
        request_id: "settle-1",
        installation_id: INSTALLATION,
        kind: EnterpriseOpKind::Settle,
        reservation_id: id,
        amount: 400,
        basis: None,
    };
    let first = store.ensure_enterprise_mirror_op(new, t(2)).unwrap();
    assert_eq!(first.state, EnterpriseOpState::Pending);
    assert_eq!(store.ensure_enterprise_mirror_op(new, t(9)).unwrap(), first);

    let clash = NewMirrorOp {
        kind: EnterpriseOpKind::Release,
        ..new
    };
    assert!(matches!(
        store.ensure_enterprise_mirror_op(clash, t(3)),
        Err(EnterpriseOpError::RequestIdConflict)
    ));
    let reserve = NewMirrorOp {
        kind: EnterpriseOpKind::Reserve,
        request_id: "r2",
        ..new
    };
    assert!(matches!(
        store.ensure_enterprise_mirror_op(reserve, t(3)),
        Err(EnterpriseOpError::ReserveIsNotMirrored)
    ));
}

#[test]
fn start_up_recovery_releases_the_local_hold_exactly_once() {
    let mut store = new_store();
    let outcome = store
        .reserve_shared_with_enterprise_op(
            request("s1", 1_000, "req-1", t(1)),
            Some("prompt-1"),
            INSTALLATION,
            "req-1",
        )
        .unwrap();
    let EnterpriseReserveOutcome::Granted { reservation, .. } = outcome else {
        panic!("expected Granted");
    };
    let id = reservation.id;
    assert_eq!(
        store
            .hold_for_prompt(&owner(), "s1", "prompt-1")
            .unwrap()
            .unwrap(),
        id
    );
    // A second, already-acked hold must be left alone.
    let (acked_id, _) = enterprise_reserve(&mut store, "s2", 2_000, "req-2", t(2));
    ack(&mut store, "req-2", t(3));

    let recovered = store.recover_pending_enterprise_ops(t(10)).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].request_id, "req-1");
    assert_eq!(recovered[0].kind, EnterpriseOpKind::Reserve);
    assert!(recovered[0].released_local_hold);

    assert_eq!(
        store.enterprise_op("req-1").unwrap().unwrap().state,
        EnterpriseOpState::InDoubt
    );
    assert_eq!(
        store.get_shared_reservation(id).unwrap().unwrap().state,
        ReservationState::Released
    );
    assert_eq!(
        store.hold_for_prompt(&owner(), "s1", "prompt-1").unwrap(),
        None,
        "the host's retry of the prompt must not be refused as a replay"
    );
    assert_eq!(
        store
            .get_shared_reservation(acked_id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Active
    );
    let admission = store.pool_admission(&pool_id(), t(11)).unwrap().unwrap();
    assert_eq!(admission.active, 2_000, "only the acked hold stays counted");

    // Nothing is left to recover, and a repeat does not touch anything.
    assert!(store
        .recover_pending_enterprise_ops(t(20))
        .unwrap()
        .is_empty());
    assert_eq!(
        store.enterprise_op("req-1").unwrap().unwrap().updated_at,
        t(10)
    );
}

#[test]
fn backlog_lists_settled_and_released_holds_only_after_an_acked_reserve() {
    let mut store = new_store();
    let (settled, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-settled", t(1));
    let (released, _) = enterprise_reserve(&mut store, "s2", 800, "req-released", t(1));
    let (unacked, _) = enterprise_reserve(&mut store, "s3", 600, "req-unacked", t(1));
    ack(&mut store, "req-settled", t(2));
    ack(&mut store, "req-released", t(2));

    store.settle_shared(settled, Some(750), t(3)).unwrap();
    store.release_shared(released, t(3)).unwrap();
    store.settle_shared(unacked, Some(500), t(3)).unwrap();

    let items = backlog(&store, t(4));
    assert_eq!(items.len(), 2, "an unacked reserve is never mirrored");
    let settle = &items[0];
    assert_eq!(settle.kind, EnterpriseOpKind::Settle);
    assert_eq!(settle.reservation_id, settled);
    assert_eq!(settle.reserve_request_id.as_deref(), Some("req-settled"));
    assert_eq!(settle.amount, 750);
    assert_eq!(settle.usage_known, Some(true));
    assert_eq!(settle.op, None);
    let release = &items[1];
    assert_eq!(release.kind, EnterpriseOpKind::Release);
    assert_eq!(release.reservation_id, released);
    assert_eq!(release.amount, 800);

    // Once its mirror op is acked a row leaves the backlog.
    store
        .ensure_enterprise_mirror_op(
            NewMirrorOp {
                request_id: "settle-op",
                installation_id: INSTALLATION,
                kind: EnterpriseOpKind::Settle,
                reservation_id: settled,
                amount: 750,
                basis: None,
            },
            t(5),
        )
        .unwrap();
    assert_eq!(backlog(&store, t(5)).len(), 2, "pending op: still owed");
    ack(&mut store, "settle-op", t(6));
    let items = backlog(&store, t(7));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, EnterpriseOpKind::Release);
}

#[test]
fn an_expired_unsettled_hold_produces_no_op_until_it_is_settled_late() {
    let mut store = new_store();
    let (id, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    ack(&mut store, "req-1", t(2));

    let expired = store
        .expire_stale_shared_pool_reservations(t(1 + TTL as i64 + 1))
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].state, ReservationState::Expired);
    assert!(
        backlog(&store, t(2 * TTL as i64)).is_empty(),
        "the authority lapses an expired hold itself"
    );

    store
        .settle_shared(id, Some(300), t(2 * TTL as i64))
        .unwrap();
    let items = backlog(&store, t(2 * TTL as i64 + 1));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, EnterpriseOpKind::Settle);
    assert_eq!(items[0].amount, 300);
    assert_eq!(items[0].seq, Some(1));
    assert_eq!(items[0].basis, None);
}

#[test]
fn a_hold_released_by_recovery_is_never_mirrored_as_a_release() {
    let mut store = new_store();
    enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    store.recover_pending_enterprise_ops(t(2)).unwrap();
    assert!(backlog(&store, t(3)).is_empty());
}

#[test]
fn charges_booked_while_enterprise_mode_was_off_are_never_mirrored() {
    let mut store = new_store();
    charge(&mut store, "before-enrol", 111, t(5));

    // Not in force yet: nothing is tagged.
    assert_eq!(store.tag_enterprise_charges(INSTALLATION, t(6)).unwrap(), 0);
    store
        .set_enterprise_mode(INSTALLATION, true, t(10))
        .unwrap();
    charge(&mut store, "while-on", 222, t(20));
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(30)).unwrap(),
        1
    );
    // Repeat scans tag nothing again.
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(40)).unwrap(),
        0
    );

    assert_eq!(charge_ids(&backlog(&store, t(41))), vec![222]);
}

#[test]
fn a_disable_re_enable_cycle_drops_no_unmirrored_charge_and_adds_no_history() {
    let mut store = new_store();
    store
        .set_enterprise_mode(INSTALLATION, true, t(10))
        .unwrap();
    // Enabling again (a daemon restart) must not move the boundary.
    store
        .set_enterprise_mode(INSTALLATION, true, t(15))
        .unwrap();

    charge(&mut store, "on-1", 100, t(20));
    // Booked while on and never scanned before the switch-off.
    charge(&mut store, "on-unscanned", 150, t(25));
    assert_eq!(
        store
            .set_enterprise_mode(INSTALLATION, false, t(30))
            .unwrap(),
        2,
        "the disable scan tags what was booked while on"
    );

    charge(&mut store, "off-1", 999, t(40));
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(45)).unwrap(),
        0
    );
    store
        .set_enterprise_mode(INSTALLATION, true, t(50))
        .unwrap();
    charge(&mut store, "on-2", 200, t(60));
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(70)).unwrap(),
        1
    );

    let mut amounts = charge_ids(&backlog(&store, t(71)));
    amounts.sort_unstable();
    assert_eq!(amounts, vec![100, 150, 200]);
}

#[test]
fn a_charge_booked_in_the_same_second_as_the_boundary_is_not_lost() {
    let mut store = new_store();
    store
        .set_enterprise_mode(INSTALLATION, true, t(10))
        .unwrap();
    // Sub-second instants: RFC 3339 text drops a zero fraction, which breaks
    // a lexical comparison inside one second.
    charge(&mut store, "frac", 77, t(10) + Duration::milliseconds(500));
    charge(&mut store, "whole", 88, t(11));
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(12)).unwrap(),
        2
    );
}

#[test]
fn failures_back_off_exponentially_and_gate_the_backlog() {
    let mut store = new_store();
    store.set_enterprise_mode(INSTALLATION, true, t(0)).unwrap();
    charge(&mut store, "c1", 100, t(1));
    store.tag_enterprise_charges(INSTALLATION, t(2)).unwrap();
    let op_id = backlog(&store, t(3))[0].op.clone().unwrap().request_id;

    let failed = store
        .record_enterprise_op_failure(&op_id, "unavailable", t(100))
        .unwrap();
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.last_error_code.as_deref(), Some("unavailable"));
    assert_eq!(failed.next_attempt_at, Some(t(105)));
    assert_eq!(failed.state, EnterpriseOpState::Pending);
    assert!(backlog(&store, t(104)).is_empty(), "still backing off");
    assert_eq!(backlog(&store, t(105)).len(), 1);

    let again = store
        .record_enterprise_op_failure(&op_id, "unavailable", t(105))
        .unwrap();
    assert_eq!(again.attempts, 2);
    assert_eq!(again.next_attempt_at, Some(t(115)));

    ack(&mut store, &op_id, t(120));
    assert!(matches!(
        store.record_enterprise_op_failure(&op_id, "late", t(130)),
        Err(EnterpriseOpError::AlreadyFinal(EnterpriseOpState::Acked))
    ));
    assert!(backlog(&store, t(200)).is_empty());
}

#[test]
fn backoff_is_exponential_and_capped_at_fifteen_minutes() {
    let secs = |n| backoff_delay(n).whole_seconds();
    assert_eq!(secs(0), 0);
    assert_eq!(
        (1..=9).map(secs).collect::<Vec<_>>(),
        vec![5, 10, 20, 40, 80, 160, 320, 640, 900]
    );
    assert_eq!(BACKOFF_CAP_SECS, 900);
    assert_eq!(secs(10), 900);
    assert_eq!(secs(u32::MAX), 900);
    assert_eq!(next_attempt_at(t(0), 3), t(20));
    assert_eq!(next_attempt_at(t(0), 0), t(0));
}

#[test]
fn local_admission_arithmetic_is_identical_with_and_without_op_rows() {
    let mut plain = new_store();
    let mut journalled = new_store();

    let script = |store: &mut LedgerStore, with_ops: bool| {
        let mut ids = Vec::new();
        for (n, amount) in [3_000u64, 2_000, 1_500].into_iter().enumerate() {
            let key = format!("k{n}");
            let session = format!("s{n}");
            let id = if with_ops {
                let (id, _) = enterprise_reserve(store, &session, amount, &key, t(1));
                id
            } else {
                let MeteredReserveOutcome::Granted(h) = store
                    .reserve_shared_metered(request(&session, amount, &key, t(1)))
                    .unwrap()
                else {
                    panic!("expected Granted");
                };
                h.id
            };
            ids.push(id);
        }
        store.settle_shared(ids[0], Some(2_500), t(2)).unwrap();
        store.release_shared(ids[1], t(2)).unwrap();
        charge(store, "post-hoc", 400, t(3));
        store.pool_admission(&pool_id(), t(4)).unwrap().unwrap()
    };

    let a = script(&mut plain, false);
    let b = script(&mut journalled, true);
    assert_eq!(a, b);
    assert_eq!((a.settled, a.active), (2_900, 1_500));
}

// ---- expired-unsettled holds: superseded vs orphan -------------------------

const EXP: i64 = TTL as i64;

/// A hold for `session` that was acked and then expired unsettled.
fn expired_hold(
    store: &mut LedgerStore,
    session: &str,
    request_id: &str,
) -> libra_governor_domain::SharedPoolReservationId {
    let (id, _) = enterprise_reserve(store, session, 1_000, request_id, t(1));
    ack(store, request_id, t(2));
    let swept = store
        .expire_stale_shared_pool_reservations(t(EXP + 5))
        .unwrap();
    assert_eq!(swept.len(), 1);
    id
}

/// A later acked hold in `session`, settled with the given usage mark.
fn later_hold(
    store: &mut LedgerStore,
    session: &str,
    request_id: &str,
    measured: bool,
) -> libra_governor_domain::SharedPoolReservationId {
    let (id, _) = enterprise_reserve(store, session, 500, request_id, t(EXP + 10));
    ack(store, request_id, t(EXP + 11));
    store
        .settle_shared(id, measured.then_some(120), t(EXP + 20))
        .unwrap();
    id
}

fn journal_settle(
    store: &mut LedgerStore,
    request_id: &str,
    id: libra_governor_domain::SharedPoolReservationId,
    basis: Option<&str>,
) -> EnterpriseOp {
    journal_settle_amount(store, request_id, id, basis, 0)
}

fn journal_settle_amount(
    store: &mut LedgerStore,
    request_id: &str,
    id: libra_governor_domain::SharedPoolReservationId,
    basis: Option<&str>,
    amount: u64,
) -> EnterpriseOp {
    store
        .ensure_enterprise_mirror_op(
            NewMirrorOp {
                request_id,
                installation_id: INSTALLATION,
                kind: EnterpriseOpKind::Settle,
                reservation_id: id,
                amount,
                basis,
            },
            t(EXP + 30),
        )
        .unwrap()
}

fn expiry_items(store: &LedgerStore) -> Vec<MirrorBacklogItem> {
    backlog(store, t(EXP + 100))
        .into_iter()
        .filter(|i| i.basis == Some(EXPIRY_BASIS))
        .collect()
}

fn orphans(store: &LedgerStore) -> OrphanExpiries {
    store
        .enterprise_orphan_expiries(INSTALLATION, t(EXP + 101))
        .unwrap()
}

#[test]
fn an_expired_hold_is_superseded_once_a_later_lane_record_is_acked() {
    let mut store = new_store();
    let hold = expired_hold(&mut store, "s1", "req-h");
    let carrier = later_hold(&mut store, "s1", "req-c", true);

    // The carrier's own settle is not mirrored yet: wait, neither send nor orphan.
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 0);
    journal_settle(&mut store, "c-settle", carrier, None);
    assert!(
        expiry_items(&store).is_empty(),
        "pending carrier: not yet eligible"
    );
    assert_eq!(orphans(&store).count, 0);

    ack(&mut store, "c-settle", t(EXP + 40));
    let items = expiry_items(&store);
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.kind, EnterpriseOpKind::Settle);
    assert_eq!(item.reservation_id, hold);
    assert_eq!(item.reserve_request_id.as_deref(), Some("req-h"));
    assert_eq!((item.amount, item.usage_known), (0, Some(false)));
    assert_eq!(item.seq, Some(1));
    assert_eq!(orphans(&store).count, 0);

    // Journalling allocates seq 1, and the op leaves the backlog once acked.
    let op = journal_settle(&mut store, "h-expiry", hold, Some(EXPIRY_BASIS));
    assert_eq!((op.seq, op.basis.as_deref()), (Some(1), Some(EXPIRY_BASIS)));
    assert_eq!(expiry_items(&store).len(), 1, "pending: still owed");
    ack(&mut store, "h-expiry", t(EXP + 50));
    assert!(expiry_items(&store).is_empty());

    // A real settle arriving after expiry is the next seq and amends.
    store.settle_shared(hold, Some(300), t(EXP + 60)).unwrap();
    let late: Vec<_> = backlog(&store, t(EXP + 100))
        .into_iter()
        .filter(|i| i.reservation_id == hold)
        .collect();
    assert_eq!(late.len(), 1);
    assert_eq!(
        (late[0].seq, late[0].basis, late[0].amount),
        (Some(2), None, 300)
    );
    let op = journal_settle_amount(&mut store, "h-real", hold, None, 300);
    assert_eq!(op.seq, Some(2));
    // Journalling the same id again keeps its seq. Another id for the same
    // amount is a retry (same op), not a new seq.
    assert_eq!(
        journal_settle_amount(&mut store, "h-real", hold, None, 300).seq,
        Some(2)
    );
    assert_eq!(
        journal_settle_amount(&mut store, "h-retry", hold, None, 300).request_id,
        "h-real"
    );
    // Only an amend (acked, then a different amount) takes seq 3.
    ack(&mut store, "h-real", t(EXP + 70));
    assert_eq!(
        journal_settle_amount(&mut store, "h-third", hold, None, 350).seq,
        Some(3)
    );
}

#[test]
fn an_expired_hold_with_no_later_record_is_an_orphan_and_sends_nothing() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    assert!(backlog(&store, t(EXP + 100)).is_empty());
    assert_eq!(
        orphans(&store),
        OrphanExpiries {
            count: 1,
            oldest_age_secs: Some(100),
            amount: 1_000,
        }
    );
}

#[test]
fn a_later_record_from_a_different_lane_leaves_the_hold_an_orphan() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    let other = later_hold(&mut store, "s2", "req-c", true);
    journal_settle(&mut store, "c-settle", other, None);
    ack(&mut store, "c-settle", t(EXP + 40));
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_later_flat_unmeasured_record_leaves_the_hold_an_orphan() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    let flat = later_hold(&mut store, "s1", "req-c", false);
    journal_settle(&mut store, "c-settle", flat, None);
    ack(&mut store, "c-settle", t(EXP + 40));
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_rejected_carrier_leaves_the_hold_an_orphan() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    let carrier = later_hold(&mut store, "s1", "req-c", true);
    journal_settle(&mut store, "c-settle", carrier, None);
    store
        .transition_enterprise_op(
            "c-settle",
            EnterpriseOpState::Rejected,
            t(EXP + 40),
            OpDetail::default(),
        )
        .unwrap();
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_carrier_whose_window_starts_after_the_hold_does_not_supersede_it() {
    let mut store = new_store();
    let hold = expired_hold(&mut store, "s1", "req-h");
    // An earlier settled record of the lane (never mirrored) moved the lane
    // watermark past the expired hold's start, so the next window skips it.
    let (mid, _) = enterprise_reserve(&mut store, "s1", 100, "req-mid", t(EXP + 6));
    store
        .settle_shared_with_watermark(
            mid,
            Some(50),
            t(EXP + 8),
            Default::default(),
            Some(&SettleWatermark {
                at: Some(t(EXP + 7)),
                message_ids: vec![],
            }),
        )
        .unwrap();
    let carrier = later_hold(&mut store, "s1", "req-c", true);
    journal_settle(&mut store, "c-settle", carrier, None);
    ack(&mut store, "c-settle", t(EXP + 40));
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
    let _ = hold;
}

#[test]
fn a_tagged_charge_row_in_the_lane_can_supersede_an_expired_hold() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    store
        .set_enterprise_mode(INSTALLATION, true, t(EXP + 10))
        .unwrap();
    store
        .charge_shared(SharedPoolChargeRequest {
            pool_id: &pool_id(),
            principal_id: &owner(),
            session_id: "s1",
            amount: 90,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: "tail",
            now: t(EXP + 20),
            attribution: Default::default(),
            capacity_source: CapacitySource::LocalConfigured { cap: CAP },
            usage_known: true,
        })
        .unwrap();
    store
        .tag_enterprise_charges(INSTALLATION, t(EXP + 25))
        .unwrap();
    assert!(expiry_items(&store).is_empty(), "charge op still pending");
    let charge_op = backlog(&store, t(EXP + 30))
        .into_iter()
        .find(|i| i.kind == EnterpriseOpKind::Charge)
        .unwrap()
        .op
        .unwrap();
    ack(&mut store, &charge_op.request_id, t(EXP + 35));
    assert_eq!(expiry_items(&store).len(), 1);
}

#[test]
fn rows_never_enrolled_are_not_expiry_candidates() {
    let mut store = new_store();
    // Booked with no reserve op at all (enterprise mode off): never mirrored.
    let MeteredReserveOutcome::Granted(h) = store
        .reserve_shared_metered(request("s1", 700, "plain", t(1)))
        .unwrap()
    else {
        panic!("expected Granted");
    };
    store
        .expire_stale_shared_pool_reservations(t(EXP + 5))
        .unwrap();
    let _ = h;
    assert!(backlog(&store, t(EXP + 100)).is_empty());
    assert_eq!(orphans(&store), OrphanExpiries::default());
}

// ---- review fixes: window start, one op per key, charge tagging, listings --

fn other_pool() -> PoolId {
    PoolId("metered:other-budget/enterprise-ops".to_string())
}

/// Settles a hold in `pool` for session "s1" (never journalled) with a mark.
fn settle_unmirrored_with_mark(
    store: &mut LedgerStore,
    pool: &PoolId,
    key: &str,
    reserved_at: i64,
    settled_at: i64,
    mark: SettleWatermark,
) {
    let MeteredReserveOutcome::Granted(h) = store
        .reserve_shared_metered(MeteredReserveRequest {
            base: SharedPoolReserveRequest {
                pool_id: pool,
                principal_id: &owner(),
                session_id: "s1",
                amount: 100,
                unit: &QuotaUnit::UsdCents,
                idempotency_key: key,
                now: t(reserved_at),
                ttl_secs: TTL,
                attribution: Default::default(),
            },
            session_cap: None,
            capacity_source: CapacitySource::LocalConfigured { cap: CAP },
        })
        .unwrap()
    else {
        panic!("expected Granted");
    };
    store
        .settle_shared_with_watermark(
            h.id,
            Some(50),
            t(settled_at),
            Default::default(),
            Some(&mark),
        )
        .unwrap();
}

fn carrier_acked(store: &mut LedgerStore) {
    let carrier = later_hold(store, "s1", "req-c", true);
    journal_settle(store, "c-settle", carrier, None);
    ack(store, "c-settle", t(EXP + 40));
}

#[test]
fn an_id_only_mark_on_an_unmirrored_middle_row_leaves_the_hold_an_orphan() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    settle_unmirrored_with_mark(
        &mut store,
        &pool_id(),
        "mid",
        EXP + 6,
        EXP + 8,
        SettleWatermark {
            at: None,
            message_ids: vec!["m1".to_string()],
        },
    );
    carrier_acked(&mut store);
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_same_instant_middle_row_counts_toward_the_carriers_window() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    // Settles at the very instant the carrier does (t(EXP + 20)); their order
    // is unknowable, so the mark must be assumed to precede the carrier.
    settle_unmirrored_with_mark(
        &mut store,
        &pool_id(),
        "mid",
        EXP + 6,
        EXP + 20,
        SettleWatermark {
            at: Some(t(EXP + 7)),
            message_ids: vec![],
        },
    );
    carrier_acked(&mut store);
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_middle_row_in_another_pool_prefix_does_not_move_the_window() {
    let mut store = new_store();
    store
        .ensure_pool(&other_pool(), &QuotaUnit::UsdCents, CAP, t(0))
        .unwrap();
    expired_hold(&mut store, "s1", "req-h");
    settle_unmirrored_with_mark(
        &mut store,
        &other_pool(),
        "mid",
        EXP + 6,
        EXP + 8,
        SettleWatermark {
            at: Some(t(EXP + 7)),
            message_ids: vec![],
        },
    );
    carrier_acked(&mut store);
    assert_eq!(expiry_items(&store).len(), 1);
    assert_eq!(orphans(&store).count, 0);
}

fn release_hold(
    store: &mut LedgerStore,
    session: &str,
    rid: &str,
) -> libra_governor_domain::SharedPoolReservationId {
    let (id, _) = enterprise_reserve(store, session, 200, rid, t(EXP + 10));
    ack(store, rid, t(EXP + 11));
    store.release_shared(id, t(EXP + 12)).unwrap();
    id
}

fn mirror(
    store: &mut LedgerStore,
    rid: &str,
    kind: EnterpriseOpKind,
    id: libra_governor_domain::SharedPoolReservationId,
    amount: u64,
) -> Result<EnterpriseOp, EnterpriseOpError> {
    store.ensure_enterprise_mirror_op(
        NewMirrorOp {
            request_id: rid,
            installation_id: INSTALLATION,
            kind,
            reservation_id: id,
            amount,
            basis: None,
        },
        t(EXP + 30),
    )
}

#[test]
fn a_retried_release_with_a_fresh_request_id_is_the_same_single_op() {
    let mut store = new_store();
    let id = release_hold(&mut store, "s1", "req-1");
    let first = mirror(&mut store, "rel-1", EnterpriseOpKind::Release, id, 200).unwrap();
    let retry = mirror(&mut store, "rel-2", EnterpriseOpKind::Release, id, 200).unwrap();
    assert_eq!(retry, first);
    assert_eq!(store.enterprise_op("rel-2").unwrap(), None);
    // Still the same once acked.
    ack(&mut store, "rel-1", t(EXP + 40));
    assert_eq!(
        mirror(&mut store, "rel-3", EnterpriseOpKind::Release, id, 200)
            .unwrap()
            .request_id,
        "rel-1"
    );
}

#[test]
fn settle_takes_a_new_seq_only_as_an_amend_of_an_acked_settle() {
    let mut store = new_store();
    let (id, _) = enterprise_reserve(&mut store, "s1", 500, "req-1", t(1));
    ack(&mut store, "req-1", t(2));
    store.settle_shared(id, Some(150), t(3)).unwrap();

    let a = mirror(&mut store, "set-a", EnterpriseOpKind::Settle, id, 150).unwrap();
    assert_eq!(a.seq, Some(1));
    // Same amount, fresh id: the same op. A different amount while it is
    // unfinished is refused, not queued behind it.
    assert_eq!(
        mirror(&mut store, "set-b", EnterpriseOpKind::Settle, id, 150).unwrap(),
        a
    );
    assert!(matches!(
        mirror(&mut store, "set-c", EnterpriseOpKind::Settle, id, 200),
        Err(EnterpriseOpError::OpAmountConflict)
    ));
    // Replaying an id with another amount is an id conflict.
    assert!(matches!(
        mirror(&mut store, "set-a", EnterpriseOpKind::Settle, id, 151),
        Err(EnterpriseOpError::RequestIdConflict)
    ));

    ack(&mut store, "set-a", t(4));
    let amend = mirror(&mut store, "set-c", EnterpriseOpKind::Settle, id, 200).unwrap();
    assert_eq!((amend.request_id.as_str(), amend.seq), ("set-c", Some(2)));
    assert_eq!(
        mirror(&mut store, "set-d", EnterpriseOpKind::Settle, id, 200).unwrap(),
        amend
    );

    // The backlog lists the hold once, at the unfinished amend's seq.
    let items: Vec<_> = backlog(&store, t(5))
        .into_iter()
        .filter(|i| i.reservation_id == id)
        .collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].seq, Some(2));
}

#[test]
fn a_retried_charge_with_a_fresh_request_id_is_the_same_op_even_when_rejected() {
    let mut store = new_store();
    store.set_enterprise_mode(INSTALLATION, true, t(0)).unwrap();
    charge(&mut store, "c1", 100, t(1));
    assert_eq!(store.tag_enterprise_charges(INSTALLATION, t(2)).unwrap(), 1);
    let tagged = backlog(&store, t(3))[0].op.clone().unwrap();
    let id = tagged.reservation_id.unwrap();

    assert_eq!(
        mirror(&mut store, "fresh-1", EnterpriseOpKind::Charge, id, 100).unwrap(),
        tagged
    );
    assert_eq!(store.tag_enterprise_charges(INSTALLATION, t(4)).unwrap(), 0);

    store
        .transition_enterprise_op(
            &tagged.request_id,
            EnterpriseOpState::Rejected,
            t(5),
            OpDetail::default(),
        )
        .unwrap();
    let again = mirror(&mut store, "fresh-2", EnterpriseOpKind::Charge, id, 100).unwrap();
    assert_eq!(again.request_id, tagged.request_id);
    assert_eq!(again.state, EnterpriseOpState::Rejected);
    assert_eq!(store.enterprise_op("fresh-2").unwrap(), None);
    assert!(backlog(&store, t(6)).is_empty());
}

#[test]
fn a_charge_booked_with_an_earlier_created_at_than_the_boundary_is_still_tagged_once() {
    let mut store = new_store();
    charge(&mut store, "history", 10, t(500));
    store
        .set_enterprise_mode(INSTALLATION, true, t(100))
        .unwrap();
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(110)).unwrap(),
        0
    );
    // A non-monotonic clock: booked after the scan, stamped before it.
    charge(&mut store, "skewed", 20, t(5));
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(120)).unwrap(),
        1
    );
    assert_eq!(
        store.tag_enterprise_charges(INSTALLATION, t(130)).unwrap(),
        0
    );
    assert_eq!(charge_ids(&backlog(&store, t(131))), vec![20]);
}

#[test]
fn a_pending_expiry_settle_is_resolved_when_the_hold_is_settled_late() {
    let mut store = new_store();
    let hold = expired_hold(&mut store, "s1", "req-h");
    carrier_acked(&mut store);
    let op = journal_settle(&mut store, "h-expiry", hold, Some(EXPIRY_BASIS));
    assert_eq!(op.seq, Some(1));

    store.settle_shared(hold, Some(300), t(EXP + 60)).unwrap();
    assert!(expiry_items(&store).is_empty());
    assert_eq!(store.resolve_superseded_expiry_ops(t(EXP + 61)).unwrap(), 1);
    let resolved = store.enterprise_op("h-expiry").unwrap().unwrap();
    assert_eq!(resolved.state, EnterpriseOpState::Resolved);
    assert_eq!(store.resolve_superseded_expiry_ops(t(EXP + 62)).unwrap(), 0);

    let late: Vec<_> = backlog(&store, t(EXP + 100))
        .into_iter()
        .filter(|i| i.reservation_id == hold)
        .collect();
    assert_eq!(late.len(), 1);
    assert_eq!(
        (late[0].seq, late[0].basis, late[0].amount),
        (Some(2), None, 300)
    );
}

#[test]
fn unresolved_and_resolved_reserve_ops_can_be_rediscovered() {
    let mut store = new_store();
    enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    enterprise_reserve(&mut store, "s2", 500, "req-2", t(1));
    ack(&mut store, "req-2", t(2));
    store.recover_pending_enterprise_ops(t(3)).unwrap();

    let due_now = store
        .enterprise_unresolved_reserves(INSTALLATION, t(4))
        .unwrap();
    assert_eq!(due_now.len(), 1);
    assert_eq!(due_now[0].request_id, "req-1");
    assert_eq!(due_now[0].state, EnterpriseOpState::InDoubt);

    store
        .record_enterprise_op_failure("req-1", "unavailable", t(10))
        .unwrap();
    assert!(store
        .enterprise_unresolved_reserves(INSTALLATION, t(11))
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .enterprise_unresolved_reserves(INSTALLATION, t(15))
            .unwrap()
            .len(),
        1
    );

    store
        .transition_enterprise_op(
            "req-1",
            EnterpriseOpState::Resolved,
            t(16),
            OpDetail::default(),
        )
        .unwrap();
    assert!(store
        .enterprise_unresolved_reserves(INSTALLATION, t(20))
        .unwrap()
        .is_empty());
    let resolved = store
        .enterprise_reserve_ops_in_state(INSTALLATION, EnterpriseOpState::Resolved)
        .unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].request_id, "req-1");
}

#[test]
fn rejected_ops_stay_listed_and_are_never_retried() {
    let mut store = new_store();
    let hold = expired_hold(&mut store, "s1", "req-h");
    carrier_acked(&mut store);
    journal_settle(&mut store, "h-expiry", hold, Some(EXPIRY_BASIS));
    store
        .transition_enterprise_op(
            "h-expiry",
            EnterpriseOpState::Rejected,
            t(EXP + 50),
            OpDetail {
                error_code: Some("conflict"),
                authority_version: None,
            },
        )
        .unwrap();
    assert!(expiry_items(&store).is_empty());
    let rejected = store.enterprise_rejected_ops(INSTALLATION).unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].request_id, "h-expiry");
    assert_eq!(rejected[0].last_error_code.as_deref(), Some("conflict"));
}

#[test]
fn a_carriers_latest_settle_decides_whether_it_is_acked() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h");
    let carrier = later_hold(&mut store, "s1", "req-c", true);
    journal_settle_amount(&mut store, "c-settle", carrier, None, 120);
    ack(&mut store, "c-settle", t(EXP + 40));
    assert_eq!(expiry_items(&store).len(), 1);
    // An amend (seq 2) is now the carrier's latest op and is not acked yet.
    journal_settle_amount(&mut store, "c-amend", carrier, None, 130);
    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 0);
}

#[test]
fn a_large_backlog_of_one_kind_does_not_hide_the_others() {
    let mut store = new_store();
    let hold = expired_hold(&mut store, "s-exp", "req-h");
    let carrier = later_hold(&mut store, "s-exp", "req-c", true);
    journal_settle(&mut store, "c-settle", carrier, None);
    ack(&mut store, "c-settle", t(EXP + 40));
    for n in 0..12 {
        let (id, _) = enterprise_reserve(
            &mut store,
            &format!("m{n}"),
            10,
            &format!("req-m{n}"),
            t(EXP + 10),
        );
        ack(&mut store, &format!("req-m{n}"), t(EXP + 11));
        store.settle_shared(id, Some(5), t(EXP + 12)).unwrap();
    }
    release_hold(&mut store, "s-rel", "req-rel");
    store
        .set_enterprise_mode(INSTALLATION, true, t(EXP + 13))
        .unwrap();
    charge(&mut store, "tail", 70, t(EXP + 14));
    store
        .tag_enterprise_charges(INSTALLATION, t(EXP + 15))
        .unwrap();

    let items = store
        .enterprise_mirror_backlog(INSTALLATION, t(EXP + 100), 4)
        .unwrap();
    assert_eq!(items.len(), 4);
    assert!(items.iter().any(|i| i.kind == EnterpriseOpKind::Release));
    assert!(items.iter().any(|i| i.kind == EnterpriseOpKind::Charge));
    assert!(items
        .iter()
        .any(|i| i.basis == Some(EXPIRY_BASIS) && i.reservation_id == hold));
    assert!(items
        .iter()
        .any(|i| i.kind == EnterpriseOpKind::Settle && i.basis.is_none()));
    // Unlimited still returns everything.
    assert!(
        store
            .enterprise_mirror_backlog(INSTALLATION, t(EXP + 100), 100)
            .unwrap()
            .len()
            > 12
    );
}

#[test]
fn a_flat_hold_between_moves_the_carriers_window_past_the_expired_hold() {
    let mut store = new_store();
    expired_hold(&mut store, "s1", "req-h1");
    // H2 is admitted after H1 expired and settles flat: no mark, unmeasured,
    // so it is no carrier, but the lane window of the next record now starts
    // at its settle time and never counted H1's records.
    let (h2, _) = enterprise_reserve(&mut store, "s1", 300, "req-h2", t(EXP + 10));
    ack(&mut store, "req-h2", t(EXP + 11));
    store.settle_shared(h2, None, t(EXP + 20)).unwrap();
    let (c, _) = enterprise_reserve(&mut store, "s1", 400, "req-c", t(EXP + 30));
    ack(&mut store, "req-c", t(EXP + 31));
    store.settle_shared(c, Some(90), t(EXP + 40)).unwrap();
    journal_settle(&mut store, "c-settle", c, None);
    ack(&mut store, "c-settle", t(EXP + 45));

    assert!(expiry_items(&store).is_empty());
    assert_eq!(orphans(&store).count, 1);
}

#[test]
fn a_carrier_whose_window_starts_before_the_hold_still_supersedes_it() {
    let mut store = new_store();
    // An earlier settled turn hold, settled before the expired hold began,
    // starts the carrier's window at or before the hold's start.
    let MeteredReserveOutcome::Granted(h0) = store
        .reserve_shared_metered(request("s1", 100, "h0", t(0)))
        .unwrap()
    else {
        panic!("expected Granted");
    };
    store.settle_shared(h0.id, Some(40), t(0)).unwrap();
    expired_hold(&mut store, "s1", "req-h1");
    carrier_acked(&mut store);
    assert_eq!(expiry_items(&store).len(), 1);
    assert_eq!(orphans(&store).count, 0);
}

#[test]
fn abandoning_an_installation_resolves_only_its_owed_ops_and_is_idempotent() {
    let mut store = new_store();
    store.set_enterprise_mode(INSTALLATION, true, t(0)).unwrap();
    // Acked then settled: a settle owed, with no op journalled yet.
    let (settled, _) = enterprise_reserve(&mut store, "s1", 1_000, "req-1", t(1));
    ack(&mut store, "req-1", t(2));
    store.settle_shared(settled, Some(400), t(3)).unwrap();
    // Still pending: its answer was never known.
    enterprise_reserve(&mut store, "s2", 500, "req-2", t(4));
    // A post-hoc charge booked while the mode was on, not yet tagged.
    charge(&mut store, "k1", 250, t(5));
    // Another installation's pending reserve must stay untouched.
    store
        .reserve_shared_with_enterprise_op(
            request("s3", 300, "req-other", t(6)),
            None,
            "install-other",
            "req-other",
        )
        .unwrap();

    let owed = store.enterprise_owed_ops(INSTALLATION, t(10)).unwrap();
    assert_eq!(
        (owed.count, owed.amount),
        (2, 900),
        "the owed settle (400) and the pending reserve (500); the untagged charge joins at abandon"
    );

    let abandoned = store
        .abandon_enterprise_installation(INSTALLATION, t(10))
        .unwrap();
    // The reserve (500), the journalled settle (400) and the tagged charge (250).
    assert_eq!((abandoned.count, abandoned.amount), (3, 1_150));

    let reserve = store.enterprise_op("req-2").unwrap().unwrap();
    assert_eq!(reserve.state, EnterpriseOpState::Resolved);
    assert_eq!(reserve.last_error_code.as_deref(), Some("abandoned_clone"));
    assert_eq!(
        store.enterprise_op("req-other").unwrap().unwrap().state,
        EnterpriseOpState::Pending
    );
    assert_eq!(
        store.enterprise_op("req-1").unwrap().unwrap().state,
        EnterpriseOpState::Acked,
        "an op the authority already answered is left alone"
    );
    assert!(backlog(&store, t(10) + Duration::days(1)).is_empty());
    assert!(store
        .enterprise_mode_enabled_installations()
        .unwrap()
        .is_empty());

    let again = store
        .abandon_enterprise_installation(INSTALLATION, t(11))
        .unwrap();
    assert_eq!((again.count, again.amount), (0, 0));
}
