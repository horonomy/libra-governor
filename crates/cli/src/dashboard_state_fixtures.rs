//! Controlled SYNTHETIC ledgers for the local dashboard's states (HORO-2936).
//!
//! Test-only. Builds throwaway state directories through the real ledger
//! write APIs so the real `libra-governor dashboard` can be pointed at them
//! (`LIBRA_GOVERNOR_STATE_DIR=<dir>/full`, ...) and screenshotted. Everything
//! here is invented: task ids are `5e17...` slots, no prompt, path or tool
//! output exists anywhere, and none of it is evidence about a real provider.
//!
//! The authoritative outcome rows use the public
//! `LedgerStore::record_outcome_attestation` exactly as the ledger's own
//! outcome-resolution tests do; production code gains no authoritative writer.
//!
//! This lives in the binary crate (a `#[cfg(test)]` module) because the read
//! model (`LedgerReadModel`) is not reachable from `crates/cli/tests/`.

use std::path::{Path, PathBuf};

use libra_governor_domain::{
    Admission, ApprovalRequest, CompletionContract, CompletionCriterion, Confidence, DenyReason,
    Estimate, ExecutionOutcome, ExecutionPlan, ExecutionReceipt, RemainingEstimate, ReplanId,
    ReplanReason, ReplanRecord, ReplanTriggerKind, ResourceAmount, TaskId, TaskIdentity,
};
use libra_governor_ledger::LedgerStore;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// Fixture set names; each becomes a state directory under the output root.
const SETS: [&str; 3] = ["full", "stale", "empty"];

/// Synthetic task id for a slot: recognisable, stable across runs.
fn task_id(slot: u128) -> TaskId {
    TaskId(Uuid::from_u128(
        0x5e17_0000_0000_4000_8000_5e17_0000_0000 + slot,
    ))
}

fn at(base: OffsetDateTime, minute: i64) -> OffsetDateTime {
    base + Duration::minutes(minute)
}

/// Estimate quantiles: resource P50 and P90 (tokens) and duration P90 (secs).
#[derive(Clone, Copy)]
struct Est {
    p50: u64,
    p90: u64,
    duration_p90_secs: u64,
}

fn estimate(e: Est) -> Estimate {
    Estimate {
        duration_p90_secs: Some(e.duration_p90_secs),
        resource_p50: Some(ResourceAmount::Tokens(e.p50)),
        resource_p90: Some(ResourceAmount::Tokens(e.p90)),
        confidence: Confidence::Medium,
        sample_count: 12,
        cold_start: false,
        reason: None,
        ..Estimate::cold_start()
    }
}

struct Seeded {
    identity: TaskIdentity,
    plan: ExecutionPlan,
    contract: CompletionContract,
}

/// A task with a contract and a plan (optional estimate and admission verdict).
fn seed(
    store: &mut LedgerStore,
    base: OffsetDateTime,
    slot: u128,
    minute: i64,
    est: Option<Est>,
    admission: Option<&Admission>,
) -> Seeded {
    let identity = TaskIdentity {
        id: task_id(slot),
        external_ref: None,
    };
    let when = at(base, minute);
    store.insert_task(&identity, when).unwrap();
    let contract = CompletionContract::first(vec![CompletionCriterion::required(
        "synthetic fixture criterion",
    )]);
    store.insert_contract(identity.id, &contract, when).unwrap();
    let mut plan = ExecutionPlan::new(identity.id, contract.revision, None, when);
    if let Some(e) = est {
        plan = plan.with_estimate(estimate(e));
    }
    store.insert_plan(&plan).unwrap();
    if let Some(a) = admission {
        store.set_plan_admission(plan.id, a).unwrap();
    }
    Seeded {
        identity,
        plan,
        contract,
    }
}

/// Close the task with a receipt written by the (synthetic) claude-code source.
fn close(
    store: &mut LedgerStore,
    s: &Seeded,
    base: OffsetDateTime,
    minute: i64,
    duration_secs: u64,
    usage: Vec<ResourceAmount>,
) {
    let receipt = ExecutionReceipt::new(
        s.identity.id,
        s.contract.revision,
        s.plan.id,
        duration_secs,
        usage,
        ExecutionOutcome::Unknown,
        at(base, minute),
    )
    .with_provider(Some("claude-code".into()));
    store.insert_receipt(&receipt).unwrap();
}

/// One outcome attestation row through the public ledger API.
#[allow(clippy::too_many_arguments)]
fn attest(
    store: &mut LedgerStore,
    s: &Seeded,
    base: OffsetDateTime,
    minute: i64,
    key: &str,
    source: &str,
    kind: &str,
    authoritative: bool,
) {
    store
        .record_outcome_attestation(
            key,
            s.identity.id,
            Some(s.plan.id),
            source,
            Some(source),
            kind,
            "[]",
            key,
            authoritative,
            at(base, minute),
        )
        .unwrap();
}

/// One recorded replan event. `counted` also bumps the automatic counter, as
/// the daemon does for automatic triggers; a manual replan is not counted.
fn replan(
    store: &mut LedgerStore,
    s: &Seeded,
    base: OffsetDateTime,
    minute: i64,
    trigger: ReplanTriggerKind,
    counted: bool,
) {
    let when = at(base, minute);
    store
        .insert_replan_event(&ReplanRecord {
            id: ReplanId::new(),
            task_id: s.identity.id,
            prior_plan_id: s.plan.id,
            new_plan_id: s.plan.id,
            reason: ReplanReason::new(trigger, "synthetic fixture"),
            remaining_estimate: RemainingEstimate::from_bucketed(Estimate::cold_start()),
            created_at: when,
        })
        .unwrap();
    if counted {
        store
            .record_replan_for_task(s.identity.id, when, 10)
            .unwrap();
    }
}

fn open(dir: &Path) -> LedgerStore {
    std::fs::create_dir_all(dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    LedgerStore::open(dir.join("ledger.sqlite3")).unwrap()
}

fn now_secs() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(OffsetDateTime::now_utc().unix_timestamp()).unwrap()
}

const EST_NORMAL: Est = Est {
    p50: 6_000,
    p90: 10_000,
    duration_p90_secs: 600,
};
const EST_SMALL: Est = Est {
    p50: 3_000,
    p90: 5_000,
    duration_p90_secs: 300,
};

/// Slots of the `full` set, so the checks and the doc name the same tasks.
mod slot {
    pub const KNOWN_WITHIN_BUDGET: u128 = 1;
    pub const UNKNOWN_AMOUNTS: u128 = 2;
    pub const REPLANNED: u128 = 3;
    pub const REPLAN_ESCALATED: u128 = 4;
    pub const REPLAN_DISAGREES: u128 = 5;
    pub const DENY_RAN: u128 = 6;
    pub const APPROVAL_REQUIRED: u128 = 7;
    pub const OUTCOME_CONFLICT: u128 = 8;
    pub const NO_PLAN: u128 = 9;
    pub const OPEN_WITH_PLAN: u128 = 10;
}

/// The populated ledger: every state the dashboard can render for tasks.
fn build_full(dir: &Path) {
    let mut st = open(dir);
    let base = now_secs() - Duration::hours(3);

    // Settled and estimate known, within budget, admitted, never replanned,
    // outcome attested by an authoritative provider row.
    let s = seed(
        &mut st,
        base,
        slot::KNOWN_WITHIN_BUDGET,
        0,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
    close(
        &mut st,
        &s,
        base,
        5,
        300,
        vec![ResourceAmount::Tokens(4_000)],
    );
    attest(
        &mut st,
        &s,
        base,
        6,
        "syn-a1",
        "provider",
        "completed",
        true,
    );

    // Settled and estimate unknown: no estimate, no stored verdict, and usage
    // without a token figure. Not evaluable; unattested.
    let s = seed(&mut st, base, slot::UNKNOWN_AMOUNTS, 10, None, None);
    close(
        &mut st,
        &s,
        base,
        15,
        90,
        vec![ResourceAmount::UsdCents(120)],
    );

    // Replanned by trigger: one loop and one count-exceeded (counted), plus a
    // manual replan that is recorded but not counted.
    let s = seed(
        &mut st,
        base,
        slot::REPLANNED,
        20,
        Some(Est {
            p50: 8_000,
            p90: 12_000,
            duration_p90_secs: 900,
        }),
        Some(&Admission::Admit),
    );
    replan(
        &mut st,
        &s,
        base,
        21,
        ReplanTriggerKind::PossibleToolLoop,
        true,
    );
    replan(
        &mut st,
        &s,
        base,
        22,
        ReplanTriggerKind::ToolCallCountExceeded,
        true,
    );
    replan(&mut st, &s, base, 23, ReplanTriggerKind::Manual, false);
    close(
        &mut st,
        &s,
        base,
        28,
        500,
        vec![ResourceAmount::Tokens(9_000)],
    );
    attest(
        &mut st,
        &s,
        base,
        29,
        "syn-b1",
        "governor_local",
        "completed",
        true,
    );

    // Replans at the budget (3 of 3): escalated, awaiting approval.
    let s = seed(
        &mut st,
        base,
        slot::REPLAN_ESCALATED,
        30,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
    for m in 31..34 {
        replan(
            &mut st,
            &s,
            base,
            m,
            ReplanTriggerKind::PossibleToolLoop,
            true,
        );
    }
    close(
        &mut st,
        &s,
        base,
        38,
        400,
        vec![ResourceAmount::Tokens(7_000)],
    );
    attest(&mut st, &s, base, 39, "syn-c1", "provider", "failed", true);

    // The automatic counter says 2 but no event was recorded: the two facts
    // disagree, so replan is unknown, never 0.
    let s = seed(
        &mut st,
        base,
        slot::REPLAN_DISAGREES,
        40,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
    for m in 41..43 {
        st.record_replan_for_task(s.identity.id, at(base, m), 10)
            .unwrap();
    }
    close(
        &mut st,
        &s,
        base,
        45,
        200,
        vec![ResourceAmount::Tokens(5_000)],
    );

    // Cooperative deny, task ran anyway, over its P90, authoritative failure:
    // an avoidable overrun.
    let deny = Admission::Deny(vec![DenyReason::ResourceExceedsHardCeiling {
        projected: ResourceAmount::Tokens(6_000),
        hard_ceiling: ResourceAmount::Tokens(5_000),
    }]);
    let s = seed(
        &mut st,
        base,
        slot::DENY_RAN,
        50,
        Some(EST_SMALL),
        Some(&deny),
    );
    close(
        &mut st,
        &s,
        base,
        55,
        200,
        vec![ResourceAmount::Tokens(6_500)],
    );
    attest(
        &mut st,
        &s,
        base,
        56,
        "syn-d1",
        "governor_local",
        "failed",
        true,
    );

    // Approval required (the decision is not recorded), over P90 and over its
    // time P90, with only an unverified claim: unattested, unclassified overrun.
    let approval = Admission::ApprovalRequired(vec![
        ApprovalRequest::Resource {
            projected: ResourceAmount::Tokens(5_500),
            target: ResourceAmount::Tokens(4_000),
            elastic_ceiling: Some(ResourceAmount::Tokens(5_000)),
            hard_ceiling: ResourceAmount::Tokens(8_000),
        },
        ApprovalRequest::Time {
            projected_secs: 400,
            target_secs: 300,
            elastic_ceiling_secs: None,
            hard_ceiling_secs: Some(600),
        },
    ]);
    let s = seed(
        &mut st,
        base,
        slot::APPROVAL_REQUIRED,
        60,
        Some(EST_SMALL),
        Some(&approval),
    );
    close(
        &mut st,
        &s,
        base,
        67,
        400,
        vec![ResourceAmount::Tokens(5_600)],
    );
    attest(
        &mut st,
        &s,
        base,
        68,
        "syn-e1",
        "unverified",
        "completed",
        false,
    );

    // Two authoritative rows that disagree: conflict, no outcome.
    let s = seed(
        &mut st,
        base,
        slot::OUTCOME_CONFLICT,
        70,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
    close(
        &mut st,
        &s,
        base,
        75,
        250,
        vec![ResourceAmount::Tokens(4_500)],
    );
    attest(
        &mut st,
        &s,
        base,
        76,
        "syn-f1",
        "provider",
        "completed",
        true,
    );
    attest(
        &mut st,
        &s,
        base,
        77,
        "syn-f2",
        "governor_local",
        "failed",
        true,
    );

    // A task with no plan: admission unknown. Open (no receipt).
    let id = TaskIdentity {
        id: task_id(slot::NO_PLAN),
        external_ref: None,
    };
    st.insert_task(&id, at(base, 80)).unwrap();
    st.insert_contract(
        id.id,
        &CompletionContract::first(vec![CompletionCriterion::required(
            "synthetic fixture criterion",
        )]),
        at(base, 80),
    )
    .unwrap();

    // An admitted task still open.
    seed(
        &mut st,
        base,
        slot::OPEN_WITH_PLAN,
        90,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
}

/// A ledger whose last activity is old: two closed tasks 45 days back. The
/// live budget is not part of a ledger, so it stays whatever the daemon
/// reports (unavailable when no daemon runs), and freshness is never reported.
fn build_stale(dir: &Path) {
    let mut st = open(dir);
    let base = now_secs() - Duration::days(45);
    let s = seed(
        &mut st,
        base,
        slot::KNOWN_WITHIN_BUDGET,
        0,
        Some(EST_NORMAL),
        Some(&Admission::Admit),
    );
    close(
        &mut st,
        &s,
        base,
        5,
        300,
        vec![ResourceAmount::Tokens(4_000)],
    );
    let s = seed(&mut st, base, slot::UNKNOWN_AMOUNTS, 10, None, None);
    close(
        &mut st,
        &s,
        base,
        15,
        90,
        vec![ResourceAmount::UsdCents(120)],
    );
}

/// A current-schema ledger with no task at all.
fn build_empty(dir: &Path) {
    drop(open(dir));
}

/// Write every set under `out`, one complete state directory each.
fn write_all(out: &Path) -> Vec<PathBuf> {
    type Builder = (&'static str, fn(&Path));
    let builders: [Builder; 3] = [
        (SETS[0], build_full),
        (SETS[1], build_stale),
        (SETS[2], build_empty),
    ];
    builders
        .iter()
        .map(|(name, build)| {
            let dir = out.join(name);
            build(&dir);
            dir
        })
        .collect()
}

/// Generates the fixtures for the screenshots. Pass a SHORT absolute
/// directory (the daemon socket path inside a state directory has a hard
/// length limit): `LIBRA_FIXTURE_OUT_DIR=/tmp/lgfx-out cargo test -p
/// libra-governor-cli --bin libra-governor dashboard_state_fixtures -- --ignored`.
#[test]
#[ignore = "writes a synthetic ledger for the dashboard screenshots; run explicitly"]
fn write_synthetic_dashboard_state_fixtures() {
    let out = std::env::var_os("LIBRA_FIXTURE_OUT_DIR")
        .map(PathBuf::from)
        .expect("set LIBRA_FIXTURE_OUT_DIR to a short absolute directory");
    assert!(out.is_absolute(), "LIBRA_FIXTURE_OUT_DIR must be absolute");
    let dirs = write_all(&out);
    for d in dirs {
        println!("synthetic dashboard fixture: {}", d.display());
    }
}

#[cfg(test)]
mod checks {
    use super::*;
    use crate::dashboard_model::LedgerReadModel;
    use libra_governor_local_ui::{DashboardReadModel, MetricsQuery, TaskListQuery};
    use serde_json::{json, Value};

    fn model(dir: &Path) -> LedgerReadModel {
        LedgerReadModel::new(
            Some(dir.join("ledger.sqlite3")),
            Box::new(|| json!({"state": "daemon_unreachable"})),
        )
    }

    fn page(m: &LedgerReadModel) -> Value {
        m.list_tasks(&TaskListQuery {
            limit: 50,
            cursor: None,
            since: None,
            outcome_class: None,
        })
        .unwrap()
    }

    fn detail(m: &LedgerReadModel, slot: u128) -> Value {
        m.task(&task_id(slot).to_string()).unwrap().unwrap()["task"].clone()
    }

    #[test]
    fn the_full_set_renders_every_amount_replan_admission_overrun_and_outcome_state() {
        let root = tempfile::tempdir().unwrap();
        write_all(root.path());
        let m = model(&root.path().join("full"));

        let list = page(&m);
        assert_eq!(list["view_state"], "ok");
        assert_eq!(list["tasks"].as_array().unwrap().len(), 10);

        // (a) amounts known and unknown.
        let t = detail(&m, slot::KNOWN_WITHIN_BUDGET);
        assert_eq!(t["settled"]["value"], 4_000);
        assert_eq!(t["settled"]["basis"], "tokens");
        assert_eq!(t["admission_p90"]["value"], 10_000);
        assert_eq!(t["admission_p50"]["value"], 6_000);
        assert_eq!(t["gj3"]["overrun_class"], "none");
        assert_eq!(t["gj3"]["on_budget"], true);
        let t = detail(&m, slot::UNKNOWN_AMOUNTS);
        assert!(t["settled"]["value"].is_null());
        assert_eq!(t["settled"]["basis"], "unknown");
        assert!(t["admission_p90"]["value"].is_null());
        assert_eq!(t["gj3"]["overrun_class"], "not_evaluable");

        // (b) replans.
        let t = detail(&m, slot::KNOWN_WITHIN_BUDGET);
        assert_eq!(t["replan"]["count"], 0);
        assert_eq!(t["replan"]["final_state"], "stable");
        let t = detail(&m, slot::REPLANNED);
        assert_eq!(t["replan"]["count"], 2);
        assert_eq!(t["replan"]["final_state"], "replanned");
        assert_eq!(t["replan"]["by_trigger"]["possible_tool_loop"], 1);
        assert_eq!(t["replan"]["by_trigger"]["tool_call_count_exceeded"], 1);
        assert_eq!(t["replan"]["by_trigger"]["manual"], 1);
        let t = detail(&m, slot::REPLAN_ESCALATED);
        assert_eq!(t["replan"]["count"], 3);
        assert_eq!(t["replan"]["final_state"], "escalated_awaiting_approval");
        let t = detail(&m, slot::REPLAN_DISAGREES);
        assert!(t["replan"]["count"].is_null());
        assert_eq!(t["replan"]["final_state"], "unknown");

        // (c) admission verdicts.
        assert_eq!(
            detail(&m, slot::KNOWN_WITHIN_BUDGET)["admission"]["verdict"],
            "admit"
        );
        let t = detail(&m, slot::DENY_RAN);
        assert_eq!(t["admission"]["verdict"], "deny");
        assert_eq!(t["admission"]["deny_kinds"].as_array().unwrap().len(), 1);
        let t = detail(&m, slot::APPROVAL_REQUIRED);
        assert_eq!(t["admission"]["verdict"], "approval_required");
        assert_eq!(
            t["admission"]["approval_kinds"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            detail(&m, slot::UNKNOWN_AMOUNTS)["admission"]["verdict"],
            "not_evaluated"
        );
        assert_eq!(detail(&m, slot::NO_PLAN)["admission"]["verdict"], "unknown");

        // (d) overruns and outcome provenance.
        assert_eq!(
            detail(&m, slot::DENY_RAN)["gj3"]["overrun_class"],
            "avoidable"
        );
        assert_eq!(detail(&m, slot::DENY_RAN)["gj3"]["on_budget"], false);
        assert_eq!(
            detail(&m, slot::APPROVAL_REQUIRED)["gj3"]["overrun_class"],
            "unclassified"
        );
        let t = detail(&m, slot::KNOWN_WITHIN_BUDGET);
        assert_eq!(t["outcome_class"], "succeeded");
        assert_eq!(
            t["outcome_provenance"],
            json!({"state": "attested", "source": "provider"})
        );
        let t = detail(&m, slot::REPLANNED);
        assert_eq!(
            t["outcome_provenance"],
            json!({"state": "attested", "source": "governor_local"})
        );
        let t = detail(&m, slot::APPROVAL_REQUIRED);
        assert_eq!(t["outcome_class"], "unattested");
        assert_eq!(
            t["outcome_provenance"],
            json!({"state": "unattested", "source": null})
        );
        let t = detail(&m, slot::OUTCOME_CONFLICT);
        assert_eq!(t["outcome_class"], "unattested");
        assert_eq!(
            t["outcome_provenance"],
            json!({"state": "conflict", "source": null})
        );

        // Open tasks have no closed facts.
        assert_eq!(detail(&m, slot::NO_PLAN)["state"], "open");
        assert_eq!(detail(&m, slot::OPEN_WITH_PLAN)["state"], "open");

        // Cohort view: eight closed tasks, one not evaluable.
        let metrics = m.metrics(&MetricsQuery::default()).unwrap();
        assert_eq!(metrics["view_state"], "ok");
        assert_eq!(metrics["tasks_counted"], 8);
        assert_eq!(metrics["overruns"]["avoidable"], 1);
        assert_eq!(metrics["overruns"]["unclassified"], 1);
        assert_eq!(metrics["overruns"]["not_evaluable"], 1);
        assert_eq!(metrics["on_budget"]["not_evaluable"], 1);
        assert_eq!(metrics["on_budget"]["not_met"], 2);
        assert_eq!(metrics["on_budget"]["met"], 5);
    }

    #[test]
    fn the_stale_set_has_only_old_activity_and_no_reported_freshness() {
        let root = tempfile::tempdir().unwrap();
        write_all(root.path());
        let m = model(&root.path().join("stale"));
        let list = page(&m);
        let tasks = list["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        let cutoff = (OffsetDateTime::now_utc() - Duration::days(30))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        for t in tasks {
            assert!(t["started_at"].as_str().unwrap() < cutoff.as_str());
            assert!(t["ledger_freshness"].is_null());
        }
        let budget = m.budget().unwrap();
        assert_eq!(budget["view_state"], "unavailable");
        assert!(budget["ledger_freshness"].is_null());
    }

    #[test]
    fn the_empty_set_is_a_real_ledger_with_no_task() {
        let root = tempfile::tempdir().unwrap();
        write_all(root.path());
        let dir = root.path().join("empty");
        assert!(dir.join("ledger.sqlite3").exists());
        let m = model(&dir);
        let list = page(&m);
        assert_eq!(list["view_state"], "empty");
        assert_eq!(list["tasks"].as_array().unwrap().len(), 0);
        let metrics = m.metrics(&MetricsQuery::default()).unwrap();
        assert_eq!(metrics["view_state"], "empty");
        assert_eq!(metrics["tasks_counted"], 0);
    }
}
