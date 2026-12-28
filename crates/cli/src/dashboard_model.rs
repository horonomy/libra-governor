//! The local dashboard's read model (HORO-2822, ADR-0028 D1/D5/D8).
//!
//! Thin by design: budget figures come from the existing
//! `shared_budget_view` machinery unchanged, task facts from the ledger's
//! read-only rows through `libra_governor_domain::gj3`. This module holds no
//! policy and no arithmetic of its own beyond unit mapping; the front end
//! never recomputes economics.
//!
//! Honesty rules applied here (see the OpenAPI contract):
//! - every amount is `{value, unit, basis, source}`; a value that cannot be
//!   established is `null` with basis `unknown`, never `0`;
//! - cooperative admission is never described as a hard cap: the guarantee
//!   string is passed through from the status document, and the per-task
//!   slug stays `unknown` because the ledger records no per-task guarantee;
//! - nothing prompt, source or tool-output related is read: only the
//!   ledger's metadata columns are queried.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use libra_governor_domain::gj3::{self, CohortAggregator, CohortTask, CoverageFlag, OutcomeClass};
use libra_governor_domain::sync_record::SyncAmount;
use libra_governor_domain::ReplanHysteresisConfig;
use libra_governor_ledger::{
    task_facts_view, ClosedTaskFacts, DashboardTaskFilter, DashboardTaskRow, LedgerError,
    LedgerStore, OutcomeProvenance, OutcomeSourceKind, OutcomeState,
};
use libra_governor_local_ui::{DashboardReadModel, MetricsQuery, ReadError, TaskListQuery};
use serde_json::{json, Map, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Live posture is cached at least this long (ADR-0028 D1).
const LIVE_CACHE_FLOOR: Duration = Duration::from_secs(2);
/// Page size used when scanning tasks for metrics or for a filtered list.
const SCAN_PAGE: u32 = 500;

/// Where the live budget document comes from. The real source asks the
/// daemon read-only; tests inject a fixed document.
pub type BudgetSource = Box<dyn Fn() -> Value + Send + Sync>;

pub struct LedgerReadModel {
    ledger_path: Option<PathBuf>,
    budget_source: BudgetSource,
    cache: Mutex<Option<(Instant, Value)>>,
}

impl LedgerReadModel {
    pub fn new(ledger_path: Option<PathBuf>, budget_source: BudgetSource) -> Self {
        Self {
            ledger_path,
            budget_source,
            cache: Mutex::new(None),
        }
    }

    /// The real model: ledger from the resolved state directory, budget from
    /// `shared_budget_view` (never spawns the daemon, never writes).
    pub fn live() -> Self {
        let source: BudgetSource = Box::new(|| {
            let state_dir = crate::shared_budget_view::state_dir();
            let posture =
                crate::shared_budget_view::collect(crate::shared_budget_view::REPORT_BUDGET);
            crate::shared_budget_view::render_json(&posture, state_dir.as_deref())
        });
        Self::new(libra_governor_daemon::paths::ledger_path().ok(), source)
    }

    fn open_ledger(&self) -> Result<LedgerOpen, ReadError> {
        let Some(path) = &self.ledger_path else {
            return Ok(LedgerOpen::Unavailable(
                "the state directory could not be resolved".into(),
            ));
        };
        if !path.exists() {
            return Ok(LedgerOpen::Missing);
        }
        match LedgerStore::open_read_only(path) {
            Ok(store) => Ok(LedgerOpen::Ready(store)),
            // `open_read_only` reads a missing or unreadable `schema_migrations`
            // table as version 0, so version 0 means "not a readable Libra
            // ledger", never "an old schema that a migration would fix".
            Err(LedgerError::SchemaNotCurrent { found: 0, .. }) => Ok(LedgerOpen::Unavailable(
                "the ledger could not be read: it is empty, damaged or not a Libra ledger \
                 (the dashboard never changes it)"
                    .into(),
            )),
            Err(LedgerError::SchemaNotCurrent { found, expected }) if found < expected => {
                Ok(LedgerOpen::Unavailable(format!(
                    "the ledger uses an older schema (version {found}, this build expects \
                     {expected}); run a writing command or the daemon once to migrate it"
                )))
            }
            Err(LedgerError::SchemaNotCurrent { found, expected }) => {
                Ok(LedgerOpen::Unavailable(format!(
                    "the ledger was written by a newer Libra (schema version {found}, this \
                     build expects {expected}); use the newer Libra to read it"
                )))
            }
            Err(_) => Ok(LedgerOpen::Unavailable(
                "the ledger could not be opened read-only: it may be damaged, unreadable or \
                 locked (the dashboard never changes it)"
                    .into(),
            )),
        }
    }

    fn live_budget(&self) -> (Value, u64) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, doc)) = guard.as_ref() {
            let age = at.elapsed();
            if age < LIVE_CACHE_FLOOR {
                return (doc.clone(), millis(age));
            }
        }
        let doc = (self.budget_source)();
        *guard = Some((Instant::now(), doc.clone()));
        (doc, 0)
    }
}

enum LedgerOpen {
    Ready(LedgerStore),
    Missing,
    Unavailable(String),
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn view(state: &str, reason: Option<&str>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("view_state".into(), json!(state));
    m.insert("reason".into(), json!(reason));
    m.insert("generated_at".into(), json!(now_rfc3339()));
    m
}

fn with(mut base: Map<String, Value>, extra: Value) -> Value {
    if let Value::Object(e) = extra {
        base.extend(e);
    }
    Value::Object(base)
}

// ---- Per-task mapping --------------------------------------------------------
//
// The amounts, coverage and GJ3 facts come from the ledger's shared derivation
// (`task_facts_view`), the same one the metadata-sync record uses, so the
// dashboard and the sync can never disagree about a task.

struct TaskView {
    json: Value,
    closed: Option<ClosedTaskFacts>,
}

fn outcome_name(o: OutcomeClass) -> &'static str {
    match o {
        OutcomeClass::Succeeded => "succeeded",
        OutcomeClass::Failed => "failed",
        OutcomeClass::Abandoned => "abandoned",
        OutcomeClass::Unattested => "unattested",
    }
}

/// Closed-enum provenance of the resolved outcome. Detail view only and never
/// part of the sync record.
fn provenance_json(p: OutcomeProvenance) -> Value {
    let state = match p.state {
        OutcomeState::Attested => "attested",
        OutcomeState::Unattested => "unattested",
        OutcomeState::Conflict => "conflict",
    };
    let source = p.source.map(|s| match s {
        OutcomeSourceKind::Provider => "provider",
        OutcomeSourceKind::GovernorLocal => "governor_local",
    });
    json!({"state": state, "source": source})
}

fn flag_name(f: CoverageFlag) -> &'static str {
    match f {
        CoverageFlag::Covered => "covered",
        CoverageFlag::NotCovered => "not_covered",
        CoverageFlag::Unknown => "unknown",
    }
}

fn amount_json(a: SyncAmount) -> Value {
    serde_json::to_value(a).unwrap_or(Value::Null)
}

fn task_view(row: &DashboardTaskRow) -> TaskView {
    let v = task_facts_view(row);
    let gj3_json = v.closed.as_ref().map(|c| {
        json!({
            "definitions_version": gj3::DEFINITIONS_VERSION,
            "on_budget": c.facts.on_budget,
            "on_time": c.facts.on_time,
            "overrun_class": serde_json::to_value(c.facts.overrun_class).unwrap_or(Value::Null),
        })
    });

    let json = json!({
        "task_id": row.task_id,
        "state": if row.receipt.is_some() { "closed" } else { "open" },
        "started_at": row.created_at,
        "closed_at": row.receipt.as_ref().map(|r| r.recorded_at.clone()),
        "duration_ms": v.closed.as_ref().map(|c| c.duration_ms),
        "outcome_class": outcome_name(v.outcome),
        "settled": amount_json(v.settled),
        "held": amount_json(v.held),
        "admission_p50": amount_json(v.admission_p50),
        "admission_p90": amount_json(v.admission_p90),
        // The ledger stores no per-task guarantee; never guess a stronger one.
        "guarantee": "unknown",
        "coverage": {
            "hooks": flag_name(v.coverage.hooks),
            "gateway": flag_name(v.coverage.gateway),
            "codex": flag_name(v.coverage.codex),
        },
        "ledger_freshness": Value::Null,
        "gj3": gj3_json,
    });
    TaskView {
        json,
        closed: v.closed,
    }
}

// ---- Cursor and time parsing ---------------------------------------------------

fn bad(msg: &str) -> ReadError {
    ReadError::BadRequest(msg.to_string())
}

fn encode_cursor(created_at: &str, task_id: &str) -> String {
    format!("{created_at}~{task_id}")
}

fn decode_cursor(c: &str) -> Result<(String, String), ReadError> {
    let ok = c.is_ascii() && !c.chars().any(char::is_control);
    match c.split_once('~') {
        Some((a, b)) if ok && !a.is_empty() && !b.is_empty() && !b.contains('~') => {
            Ok((a.to_string(), b.to_string()))
        }
        _ => Err(bad("cursor is not valid")),
    }
}

fn parse_instant(s: &str, what: &str) -> Result<String, ReadError> {
    OffsetDateTime::parse(s, &Rfc3339)
        .map_err(|_| ReadError::BadRequest(format!("{what} must be an RFC 3339 date-time")))?
        .to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| bad("timestamp could not be normalised"))
}

fn internal<E: std::fmt::Display>(e: E) -> ReadError {
    ReadError::Internal(e.to_string())
}

// ---- The trait -----------------------------------------------------------------

impl DashboardReadModel for LedgerReadModel {
    fn meta(&self) -> Result<Value, ReadError> {
        Ok(with(
            view("ok", None),
            json!({
                "product_version": env!("CARGO_PKG_VERSION"),
                "features": {"budget": true, "tasks": true, "metrics": true, "sync_status": true},
            }),
        ))
    }

    fn budget(&self) -> Result<Value, ReadError> {
        let (status, cache_age_ms) = self.live_budget();
        let state = status.get("state").and_then(Value::as_str).unwrap_or("");
        let (view_state, reason) = match state {
            "reported" => ("ok", None),
            "not_configured" => ("empty", Some("no shared budget is configured")),
            "daemon_unreachable" => ("unavailable", Some("the daemon did not answer")),
            _ => ("unavailable", Some("the budget status could not be read")),
        };
        let guarantee = match (
            status.get("guarantee").and_then(Value::as_str),
            status.get("usd_meaning"),
            status.get("pricing_version"),
        ) {
            (Some(label), Some(meaning), Some(pricing)) => Some(json!({
                "label": label,
                "usd_meaning": meaning,
                "pricing_version": pricing,
                "not_covered": status.get("not_covered").cloned().unwrap_or(json!([])),
            })),
            _ => None,
        };
        let amounts = (state == "reported").then(|| budget_amounts(&status));
        let mut body = json!({
            "status": status,
            "guarantee": guarantee,
            // ADR-0022 freshness is observed by the daemon per task budget; the
            // status document does not carry it, so it is unknown here.
            "ledger_freshness": Value::Null,
            "live_cache_age_ms": cache_age_ms,
        });
        if let (Some(a), Value::Object(o)) = (amounts, &mut body) {
            o.insert("amounts".into(), a);
        }
        Ok(with(view(view_state, reason), body))
    }

    fn list_tasks(&self, q: &TaskListQuery) -> Result<Value, ReadError> {
        let wanted = match q.outcome_class.as_deref() {
            None => None,
            Some(s @ ("succeeded" | "failed" | "abandoned" | "unattested")) => Some(s),
            Some(_) => return Err(bad("outcome_class is not a known value")),
        };
        let since = q
            .since
            .as_deref()
            .map(|s| parse_instant(s, "since"))
            .transpose()?;
        let mut before = q.cursor.as_deref().map(decode_cursor).transpose()?;
        let store = match self.open_ledger()? {
            LedgerOpen::Ready(s) => s,
            other => return Ok(empty_page(other, "tasks")),
        };
        let limit = q.limit as usize;
        let mut tasks: Vec<(String, String, Value)> = Vec::new();
        let mut more = false;
        'scan: loop {
            let rows = store
                .dashboard_task_rows(&DashboardTaskFilter {
                    limit: SCAN_PAGE,
                    before: before.clone(),
                    since: since.clone(),
                    until: None,
                    task_id: None,
                })
                .map_err(internal)?;
            let exhausted = rows.len() < SCAN_PAGE as usize;
            for row in &rows {
                before = Some((row.created_at.clone(), row.task_id.clone()));
                let v = task_view(row);
                if wanted.is_some_and(|w| v.json["outcome_class"] != w) {
                    continue;
                }
                if tasks.len() == limit {
                    more = true;
                    break 'scan;
                }
                tasks.push((row.created_at.clone(), row.task_id.clone(), v.json));
            }
            if exhausted {
                break;
            }
        }
        let next_cursor = more
            .then(|| tasks.last().map(|(c, i, _)| encode_cursor(c, i)))
            .flatten();
        let state = if tasks.is_empty() && q.cursor.is_none() {
            view("empty", None)
        } else {
            view("ok", None)
        };
        Ok(with(
            state,
            json!({
                "tasks": tasks.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
                "next_cursor": next_cursor,
            }),
        ))
    }

    fn task(&self, id: &str) -> Result<Option<Value>, ReadError> {
        let store = match self.open_ledger()? {
            LedgerOpen::Ready(s) => s,
            LedgerOpen::Missing => return Ok(None),
            LedgerOpen::Unavailable(reason) => {
                return Err(ReadError::Internal(reason));
            }
        };
        let rows = store
            .dashboard_task_rows(&DashboardTaskFilter {
                limit: 1,
                task_id: Some(id.to_string()),
                ..DashboardTaskFilter::default()
            })
            .map_err(internal)?;
        Ok(rows.first().map(|r| {
            let mut task = task_view(r).json;
            // Detail only: the list stays light. Same derivation as the sync
            // record; the budget is the daemon's default, the only one the
            // `daemon` command runs with.
            let (replan, admission) = store.task_replan_admission_facts(
                &r.task_id,
                Some(ReplanHysteresisConfig::default().max_auto_replans),
            );
            if let Value::Object(m) = &mut task {
                m.insert(
                    "replan".into(),
                    serde_json::to_value(replan).unwrap_or(Value::Null),
                );
                m.insert(
                    "admission".into(),
                    serde_json::to_value(admission).unwrap_or(Value::Null),
                );
                m.insert(
                    "outcome_provenance".into(),
                    provenance_json(r.outcome_provenance),
                );
            }
            with(view("ok", None), json!({"task": task}))
        }))
    }

    fn metrics(&self, q: &MetricsQuery) -> Result<Value, ReadError> {
        let since = q
            .since
            .as_deref()
            .map(|s| parse_instant(s, "since"))
            .transpose()?;
        let until = q
            .until
            .as_deref()
            .map(|s| parse_instant(s, "until"))
            .transpose()?;
        let store = match self.open_ledger()? {
            LedgerOpen::Ready(s) => s,
            other => return Ok(empty_metrics(other)),
        };
        let mut agg = CohortAggregator::new();
        let mut open = 0u64;
        let mut before: Option<(String, String)> = None;
        loop {
            let rows = store
                .dashboard_task_rows(&DashboardTaskFilter {
                    limit: SCAN_PAGE,
                    before: before.clone(),
                    since: since.clone(),
                    until: until.clone(),
                    task_id: None,
                })
                .map_err(internal)?;
            let exhausted = rows.len() < SCAN_PAGE as usize;
            for row in &rows {
                before = Some((row.created_at.clone(), row.task_id.clone()));
                match task_view(row).closed {
                    Some(c) => agg.add_task(CohortTask {
                        installation_id: "local".into(),
                        task_id: row.task_id.clone(),
                        revision: 1,
                        outcome_class: c.outcome,
                        facts: c.facts,
                        coverage: c.coverage,
                    }),
                    None => open += 1,
                }
            }
            if exhausted {
                break;
            }
        }
        let a = agg.finish();
        let state = if a.tasks_counted == 0 {
            view(
                "empty",
                Some(if open > 0 {
                    "no closed task in range yet"
                } else {
                    "no task recorded in range"
                }),
            )
        } else {
            view("ok", None)
        };
        let ratio = |r: &gj3::RatioCounts| json!({"met": r.met, "not_met": r.not_met, "not_evaluable": r.not_evaluable});
        let cov = |c: &gj3::CoverageCounts| json!({"covered": c.covered, "not_covered": c.not_covered, "unknown": c.unknown});
        Ok(with(
            state,
            json!({
                "definitions_version": gj3::DEFINITIONS_VERSION,
                "definitions_status": "v1_wording_unconfirmed",
                "tasks_counted": a.tasks_counted,
                "on_budget": ratio(&a.on_budget),
                "on_time": ratio(&a.on_time),
                "overruns": {
                    "total": a.overruns.total, "rational": a.overruns.rational,
                    "avoidable": a.overruns.avoidable, "unclassified": a.overruns.unclassified,
                    "not_evaluable": a.overruns.not_evaluable,
                },
                "outcomes": {
                    "succeeded": a.outcomes.succeeded, "failed": a.outcomes.failed,
                    "abandoned": a.outcomes.abandoned, "unattested": a.outcomes.unattested,
                },
                "coverage": {
                    "hooks": cov(&a.coverage.hooks),
                    "gateway": cov(&a.coverage.gateway),
                    "codex": cov(&a.coverage.codex),
                },
                // This local aggregation is never fed sync batches, so the count
                // is 0 here; the ledger's own gap count is in the `sync` status.
                "sync_gap_count": a.sync_gap_count,
            }),
        ))
    }

    fn sync_status(&self) -> Result<Value, ReadError> {
        // The same document `libra-governor sync status` prints: states,
        // counts and fixed reason codes only (never record content, the salt
        // or the credential). Read-only; the dashboard cannot enrol, pause or
        // send.
        let (state, doc) = match self.open_ledger()? {
            LedgerOpen::Ready(store) => match crate::sync_view::load(&store) {
                Ok(doc) => (view("ok", None), doc),
                Err(_) => (
                    view("unavailable", Some("the sync state could not be read")),
                    crate::sync_view::not_enrolled(),
                ),
            },
            // No ledger yet: sync is off.
            LedgerOpen::Missing => (view("ok", None), crate::sync_view::not_enrolled()),
            LedgerOpen::Unavailable(reason) => (
                view("unavailable", Some(&reason)),
                crate::sync_view::not_enrolled(),
            ),
        };
        let mut doc = doc;
        if let Some(path) = &self.ledger_path {
            crate::sync_view::with_trust(&mut doc, path);
        }
        Ok(with(state, Value::Object(doc)))
    }
}

fn budget_amounts(status: &Value) -> Value {
    let a = &status["amounts_usd_cents"];
    // Signed pass-through: `remaining` is `cap - used - reserved` and is
    // negative when the budget is overdrawn. That is real information, so it is
    // shown, not hidden (the contract's `value` has no minimum). Only the sync
    // record path, whose amounts are unsigned, drops a negative value.
    let fig = |key: &str, basis: &'static str| match a.get(key).and_then(Value::as_i64) {
        Some(v) => json!({"value": v, "unit": "usd_cents", "basis": basis, "source": "ledger"}),
        None => {
            json!({"value": null, "unit": "usd_cents", "basis": "unknown", "source": "unknown"})
        }
    };
    json!({
        "monthly_cap": fig("monthly_cap", "list_price_equivalent_usd"),
        "settled": fig("settled", "list_price_equivalent_usd"),
        "held": fig("held", "reservation_hold"),
        "remaining": fig("remaining", "list_price_equivalent_usd"),
    })
}

fn empty_page(open: LedgerOpen, _what: &str) -> Value {
    let state = match open {
        LedgerOpen::Missing => view("empty", Some("no ledger exists yet")),
        LedgerOpen::Unavailable(r) => view("unavailable", Some(&r)),
        LedgerOpen::Ready(_) => view("ok", None),
    };
    with(state, json!({"tasks": [], "next_cursor": Value::Null}))
}

fn empty_metrics(open: LedgerOpen) -> Value {
    let state = match open {
        LedgerOpen::Missing => view("empty", Some("no ledger exists yet")),
        LedgerOpen::Unavailable(r) => view("unavailable", Some(&r)),
        LedgerOpen::Ready(_) => view("ok", None),
    };
    let zero_ratio = json!({"met": 0, "not_met": 0, "not_evaluable": 0});
    let zero_cov = json!({"covered": 0, "not_covered": 0, "unknown": 0});
    with(
        state,
        json!({
            "definitions_version": gj3::DEFINITIONS_VERSION,
            "definitions_status": "v1_wording_unconfirmed",
            "tasks_counted": 0,
            "on_budget": zero_ratio, "on_time": zero_ratio,
            "overruns": {"total": 0, "rational": 0, "avoidable": 0, "unclassified": 0, "not_evaluable": 0},
            "outcomes": {"succeeded": 0, "failed": 0, "abandoned": 0, "unattested": 0},
            "coverage": {"hooks": zero_cov, "gateway": zero_cov, "codex": zero_cov},
            "sync_gap_count": 0,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use libra_governor_domain::{
        CompletionContract, CompletionCriterion, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
        ResourceAmount, TaskIdentity,
    };

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_757_000_000 + secs).unwrap()
    }

    fn model_with(path: Option<PathBuf>, status: Value) -> LedgerReadModel {
        LedgerReadModel::new(path, Box::new(move || status.clone()))
    }

    fn ledger_with_tasks() -> (tempfile::TempDir, PathBuf, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite3");
        let mut store = LedgerStore::open(&path).unwrap();
        let mut ids = Vec::new();
        for (secs, closed) in [(0, true), (100, false)] {
            let task = TaskIdentity::new(None);
            let contract = CompletionContract::first(vec![CompletionCriterion::required("done")]);
            let plan = ExecutionPlan::new(task.id, contract.revision, None, at(secs));
            store.insert_task(&task, at(secs)).unwrap();
            store.insert_contract(task.id, &contract, at(secs)).unwrap();
            store.insert_plan(&plan).unwrap();
            if closed {
                let mut r = ExecutionReceipt::new(
                    task.id,
                    contract.revision,
                    plan.id,
                    9,
                    vec![ResourceAmount::Tokens(500)],
                    ExecutionOutcome::Unknown,
                    at(secs + 9),
                );
                r.provider = Some("claude-code".into());
                store.insert_receipt(&r).unwrap();
            }
            ids.push(task.id.to_string());
        }
        (dir, path, ids[0].clone(), ids[1].clone())
    }

    fn reported_status() -> Value {
        json!({
            "schema": "libra.shared-budget-status.v1",
            "state": "reported",
            "guarantee": "admission-bounded (cooperative)",
            "usd_meaning": "Libra-accounted list-price-equivalent USD",
            "pricing_version": "p1",
            "not_covered": ["x"],
            "amounts_usd_cents": {"monthly_cap": 20000, "settled": 150, "held": 40, "remaining": 19810, "overrun": false},
        })
    }

    #[test]
    fn budget_passes_the_status_through_and_labels_every_amount() {
        let m = model_with(None, reported_status());
        let b = m.budget().unwrap();
        assert_eq!(b["view_state"], "ok");
        assert_eq!(b["status"]["guarantee"], "admission-bounded (cooperative)");
        assert_eq!(b["guarantee"]["label"], "admission-bounded (cooperative)");
        assert_eq!(
            b["amounts"]["settled"]["basis"],
            "list_price_equivalent_usd"
        );
        assert_eq!(b["amounts"]["held"]["basis"], "reservation_hold");
        assert_eq!(b["amounts"]["held"]["value"], 40);
        assert!(b["ledger_freshness"].is_null());
        assert!(!b.to_string().contains("provider_billed"));
        assert!(!b.to_string().to_lowercase().contains("hard cap"));
    }

    #[test]
    fn unreachable_and_unconfigured_budgets_are_distinct_states_with_no_amounts() {
        let m = model_with(
            None,
            json!({"state": "daemon_unreachable", "guarantee": "admission-bounded (cooperative)",
                   "usd_meaning": "u", "pricing_version": "p", "not_covered": []}),
        );
        let b = m.budget().unwrap();
        assert_eq!(b["view_state"], "unavailable");
        assert!(b["reason"].as_str().unwrap().len() > 3);
        assert!(b.get("amounts").is_none());
        let m = model_with(None, json!({"state": "not_configured"}));
        let b = m.budget().unwrap();
        assert_eq!(b["view_state"], "empty");
        assert!(b["guarantee"].is_null());
    }

    #[test]
    fn live_posture_is_cached_for_at_least_two_seconds() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = std::sync::Arc::clone(&calls);
        let m = LedgerReadModel::new(
            None,
            Box::new(move || {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                reported_status()
            }),
        );
        m.budget().unwrap();
        let second = m.budget().unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(second["live_cache_age_ms"].as_u64().unwrap() < 2000);
    }

    #[test]
    fn closed_task_reports_tokens_with_basis_and_unknowns_stay_null() {
        let (_d, path, closed_id, open_id) = ledger_with_tasks();
        let m = model_with(Some(path), json!({}));
        let page = m
            .list_tasks(&TaskListQuery {
                limit: 50,
                cursor: None,
                since: None,
                outcome_class: None,
            })
            .unwrap();
        assert_eq!(page["view_state"], "ok");
        let tasks = page["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0]["task_id"], open_id);
        assert_eq!(tasks[0]["state"], "open");
        assert!(tasks[0]["gj3"].is_null());
        assert!(tasks[0]["settled"]["value"].is_null());
        assert_eq!(tasks[0]["settled"]["basis"], "unknown");
        let closed = &tasks[1];
        assert_eq!(closed["task_id"], closed_id);
        assert_eq!(closed["state"], "closed");
        assert_eq!(closed["duration_ms"], 9000);
        assert_eq!(closed["outcome_class"], "unattested");
        assert_eq!(closed["settled"]["value"], 500);
        assert_eq!(closed["settled"]["unit"], "tokens");
        assert_eq!(closed["settled"]["basis"], "tokens");
        assert_eq!(closed["settled"]["source"], "hooks_transcript");
        // No estimate was recorded: the admission P90 is unknown, not 0.
        assert!(closed["admission_p90"]["value"].is_null());
        assert_eq!(closed["admission_p90"]["basis"], "unknown");
        assert_eq!(closed["held"]["basis"], "unknown");
        assert_eq!(closed["guarantee"], "unknown");
        assert_eq!(closed["coverage"]["hooks"], "covered");
        assert_eq!(closed["coverage"]["codex"], "unknown");
        assert_eq!(closed["gj3"]["definitions_version"], "gj3-v1");
        assert!(closed["gj3"]["on_budget"].is_null());
        assert_eq!(closed["gj3"]["overrun_class"], "not_evaluable");
    }

    #[test]
    fn outcome_provenance_is_detail_only_closed_enums() {
        let (_d, path, closed_id, _open) = ledger_with_tasks();
        let m = model_with(Some(path), json!({}));
        let page = m
            .list_tasks(&TaskListQuery {
                limit: 50,
                cursor: None,
                since: None,
                outcome_class: None,
            })
            .unwrap();
        assert!(page["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t.get("outcome_provenance").is_none()));
        let detail = m.task(&closed_id).unwrap().unwrap();
        assert_eq!(
            detail["task"]["outcome_provenance"],
            json!({"state": "unattested", "source": null})
        );
        assert_eq!(detail["task"]["outcome_class"], "unattested");
    }

    #[test]
    fn detail_404s_for_an_unknown_task_and_paging_follows_the_cursor() {
        let (_d, path, closed_id, _open) = ledger_with_tasks();
        let m = model_with(Some(path), json!({}));
        assert!(m.task("nope").unwrap().is_none());
        let one = m.task(&closed_id).unwrap().unwrap();
        assert_eq!(one["task"]["task_id"], closed_id);
        let first = m
            .list_tasks(&TaskListQuery {
                limit: 1,
                cursor: None,
                since: None,
                outcome_class: None,
            })
            .unwrap();
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let second = m
            .list_tasks(&TaskListQuery {
                limit: 1,
                cursor: Some(cursor),
                since: None,
                outcome_class: None,
            })
            .unwrap();
        assert_eq!(second["tasks"][0]["task_id"], closed_id);
        assert!(second["next_cursor"].is_null());
        let bad = m.list_tasks(&TaskListQuery {
            limit: 1,
            cursor: Some("garbage".into()),
            since: None,
            outcome_class: None,
        });
        assert!(matches!(bad, Err(ReadError::BadRequest(_))));
        let bad = m.list_tasks(&TaskListQuery {
            limit: 1,
            cursor: None,
            since: Some("yesterday".into()),
            outcome_class: None,
        });
        assert!(matches!(bad, Err(ReadError::BadRequest(_))));
    }

    #[test]
    fn detail_carries_replan_and_admission_facts_but_the_list_does_not() {
        let (_d, path, closed_id, open_id) = ledger_with_tasks();
        let m = model_with(Some(path.clone()), json!({}));
        // No stored verdict and no replan row: a known zero, not an unknown.
        let one = m.task(&closed_id).unwrap().unwrap();
        assert_eq!(one["task"]["replan"]["count"], 0);
        assert_eq!(one["task"]["replan"]["final_state"], "stable");
        assert_eq!(one["task"]["admission"]["verdict"], "not_evaluated");
        assert_eq!(one["task"]["admission"]["approval_kinds"], json!([]));
        // A replan counter with no recorded event contradicts itself: unknown, never 0.
        let mut store = LedgerStore::open(&path).unwrap();
        let open_task = libra_governor_domain::TaskId(uuid::Uuid::parse_str(&open_id).unwrap());
        store.record_replan_for_task(open_task, at(150), 4).unwrap();
        let detail = m.task(&open_id).unwrap().unwrap();
        assert!(detail["task"]["replan"]["count"].is_null());
        assert!(detail["task"]["replan"]["by_trigger"].is_null());
        assert_eq!(detail["task"]["replan"]["final_state"], "unknown");
        let page = m
            .list_tasks(&TaskListQuery {
                limit: 50,
                cursor: None,
                since: None,
                outcome_class: None,
            })
            .unwrap();
        for t in page["tasks"].as_array().unwrap() {
            assert!(t.get("replan").is_none() && t.get("admission").is_none());
        }
    }

    #[test]
    fn metrics_count_closed_tasks_and_report_not_evaluable_separately() {
        let (_d, path, _c, _o) = ledger_with_tasks();
        let m = model_with(Some(path), json!({}));
        let r = m.metrics(&MetricsQuery::default()).unwrap();
        assert_eq!(r["tasks_counted"], 1);
        assert_eq!(r["on_budget"]["not_evaluable"], 1);
        assert_eq!(r["on_budget"]["met"], 0);
        assert_eq!(r["overruns"]["not_evaluable"], 1);
        assert_eq!(r["outcomes"]["unattested"], 1);
        assert_eq!(r["coverage"]["hooks"]["covered"], 1);
        assert_eq!(r["definitions_status"], "v1_wording_unconfirmed");
    }

    #[test]
    fn a_missing_ledger_is_empty_not_an_error_and_sync_is_not_enrolled() {
        let dir = tempfile::tempdir().unwrap();
        let m = model_with(Some(dir.path().join("none.sqlite3")), json!({}));
        let page = m
            .list_tasks(&TaskListQuery {
                limit: 5,
                cursor: None,
                since: None,
                outcome_class: None,
            })
            .unwrap();
        assert_eq!(page["view_state"], "empty");
        assert_eq!(
            m.metrics(&MetricsQuery::default()).unwrap()["view_state"],
            "empty"
        );
        assert!(m.task("x").unwrap().is_none());
        let s = m.sync_status().unwrap();
        assert_eq!(s["sync_state"], "not_enrolled");
        assert_eq!(s["outbox_pending"], 0);
    }

    #[test]
    fn an_unreadable_ledger_is_unavailable_with_advice_that_fits_an_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.sqlite3");
        std::fs::write(&empty, b"").unwrap();
        let junk = dir.path().join("junk.sqlite3");
        std::fs::write(&junk, b"this is not a sqlite database at all, just text").unwrap();
        for path in [empty, junk] {
            let m = model_with(Some(path), json!({}));
            let page = m
                .list_tasks(&TaskListQuery {
                    limit: 5,
                    cursor: None,
                    since: None,
                    outcome_class: None,
                })
                .unwrap();
            assert_eq!(page["view_state"], "unavailable");
            let reason = page["reason"].as_str().unwrap();
            assert!(!reason.contains("not current"), "{reason}");
            assert!(
                !reason.contains("run a writing command"),
                "running a writer cannot repair an unreadable ledger: {reason}"
            );
            assert!(reason.contains("ledger"), "{reason}");
        }
    }

    #[test]
    fn a_negative_remaining_renders_as_the_signed_overdrawn_figure() {
        let status = json!({"amounts_usd_cents": {
            "monthly_cap": 1000, "settled": 1100, "held": 20, "remaining": -120}});
        let a = budget_amounts(&status);
        assert_eq!(a["remaining"]["value"], -120);
        assert_eq!(a["remaining"]["unit"], "usd_cents");
        assert_eq!(a["remaining"]["basis"], "list_price_equivalent_usd");
        assert_eq!(a["remaining"]["source"], "ledger");
        assert_eq!(a["held"]["basis"], "reservation_hold");
        assert_eq!(a["monthly_cap"]["value"], 1000);
    }

    #[test]
    fn a_missing_budget_amount_is_unknown_not_zero() {
        let a = budget_amounts(&json!({"amounts_usd_cents": {"monthly_cap": 1000}}));
        assert_eq!(a["monthly_cap"]["value"], 1000);
        for k in ["settled", "held", "remaining"] {
            assert!(a[k]["value"].is_null(), "{k}");
            assert_eq!(a[k]["basis"], "unknown");
            assert_eq!(a[k]["source"], "unknown");
        }
    }

    /// A fresh random 32-byte salt, as a real enrolment draws one.
    fn random_salt() -> [u8; 32] {
        let (first, second) = (
            uuid::Uuid::new_v4().into_bytes(),
            uuid::Uuid::new_v4().into_bytes(),
        );
        std::array::from_fn(|i| if i < 16 { first[i] } else { second[i - 16] })
    }

    #[test]
    fn the_sync_page_shows_the_real_state_without_secrets() {
        use libra_governor_ledger::SyncApproval;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite3");
        let mut store = LedgerStore::open(&path).unwrap();
        store
            .sync_enroll(
                uuid::Uuid::new_v4(),
                random_salt(),
                "https://sync.example.test/private/path",
                false,
            )
            .unwrap();
        let m = model_with(Some(path.clone()), json!({}));
        let enrolled = m.sync_status().unwrap();
        assert_eq!(enrolled["sync_state"], "enrolled_unapproved");
        assert_eq!(enrolled["outbox_pending"], 0);
        let digest = libra_governor_domain::sync_record::field_set_digest();
        assert_eq!(enrolled["field_set_digest"], digest);
        store
            .sync_approve(
                &digest,
                &SyncApproval {
                    local_pool_id: "metered:local-budget/monthly".into(),
                    canonical_policy: b"{}".to_vec(),
                    member_alias: None,
                    pricing_version: "p".into(),
                },
            )
            .unwrap();
        store
            .sync_pause_delivery("unexpected_response:records_count_invalid")
            .unwrap();
        drop(store);
        let paused = m.sync_status().unwrap();
        assert_eq!(paused["sync_state"], "paused_delivery");
        assert_eq!(paused["approved_field_set_digest"], digest);
        assert_eq!(paused["pause_reason"], "unexpected_response");
        assert_eq!(paused["pause_detail"], "records_count_invalid");
        // Counts and codes only: no endpoint, salt or credential anywhere.
        let text = paused.to_string().to_lowercase();
        for forbidden in ["sync.example.test", "private/path", "salt", "credential"] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
    }
    /// HORO-3140 LG03-T01: the real `/api/v1/sync` document for each of the seven sync states,
    /// built from a real ledger, is pinned in `web/apps/local-dashboard/src/api/fixtures/sync/`.
    /// The web tests parse the very same files with the real zod schema, so a Rust change to a
    /// state or a field name that the front end does not follow fails one side or the other.
    /// `LIBRA_UPDATE_FIXTURES=1 cargo test -p libra-governor-cli sync_fixtures` rewrites them.
    #[test]
    fn sync_fixtures_match_the_real_document_for_every_sync_state() {
        use libra_governor_ledger::SyncApproval;
        use std::path::Path;

        fn enroll(store: &mut LedgerStore) {
            // A fresh random salt, as a real enrolment has: the salt never reaches the document
            // (the fixtures hold no salt), so nothing here needs a constant.
            let (first, second) = (
                uuid::Uuid::new_v4().into_bytes(),
                uuid::Uuid::new_v4().into_bytes(),
            );
            let salt: [u8; 32] =
                std::array::from_fn(|i| if i < 16 { first[i] } else { second[i - 16] });
            store
                .sync_enroll(
                    uuid::Uuid::from_u128(7),
                    salt,
                    "https://sync.example.test/x",
                    false,
                )
                .unwrap();
        }

        fn approve(store: &mut LedgerStore) {
            enroll(store);
            let digest = libra_governor_domain::sync_record::field_set_digest();
            let approval = SyncApproval {
                local_pool_id: "metered:local-budget/monthly".into(),
                canonical_policy: b"{}".to_vec(),
                member_alias: None,
                pricing_version: "p".into(),
            };
            store.sync_approve(&digest, &approval).unwrap();
        }

        /// Drives a real ledger into `state` through its public transitions.
        fn drive_into(state: &str, store: &mut LedgerStore, path: &Path) {
            match state {
                "not_enrolled" => {}
                "enrolled_unapproved" => enroll(store),
                "active" => approve(store),
                "paused_by_operator" => {
                    approve(store);
                    store.sync_pause().unwrap();
                }
                "paused_schema_change" => {
                    approve(store);
                    // Approved under another build's digest, as an older install would be.
                    rusqlite::Connection::open(path)
                        .unwrap()
                        .execute(
                            "UPDATE sync_state SET approved_digest = ?1",
                            ["0".repeat(64)],
                        )
                        .unwrap();
                    assert!(store.sync_pause_if_schema_changed().unwrap());
                }
                "paused_delivery" => {
                    approve(store);
                    store.sync_pause_delivery("batch_conflict").unwrap();
                }
                "disabled" => {
                    approve(store);
                    store.sync_disable().unwrap();
                }
                other => panic!("no setup for sync state {other}"),
            }
        }

        let states = [
            "not_enrolled",
            "enrolled_unapproved",
            "active",
            "paused_by_operator",
            "paused_schema_change",
            "paused_delivery",
            "disabled",
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/apps/local-dashboard/src/api/fixtures/sync");
        let update = std::env::var_os("LIBRA_UPDATE_FIXTURES").is_some();
        if update {
            std::fs::create_dir_all(&dir).unwrap();
        }
        for name in states {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("ledger.sqlite3");
            let mut store = LedgerStore::open(&path).unwrap();
            drive_into(name, &mut store, &path);
            drop(store);
            let mut doc = model_with(Some(path), json!({})).sync_status().unwrap();
            assert_eq!(doc["sync_state"], name, "setup produced the wrong state");
            // Only the clock differs between runs; everything else is the real document.
            doc["generated_at"] = json!("2026-01-01T00:00:00Z");
            let text = format!("{}\n", serde_json::to_string_pretty(&doc).unwrap());
            let file = dir.join(format!("{name}.json"));
            if update {
                std::fs::write(&file, &text).unwrap();
            }
            let committed = std::fs::read_to_string(&file).unwrap_or_else(|e| {
                panic!("{}: {e}; run with LIBRA_UPDATE_FIXTURES=1", file.display())
            });
            assert_eq!(
                committed, text,
                "{name}.json differs from the real document; rerun with LIBRA_UPDATE_FIXTURES=1 and \
                 check the web tests"
            );
        }
    }
}
