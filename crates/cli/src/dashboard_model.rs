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

use libra_governor_domain::gj3::{
    self, CohortAggregator, CohortTask, Coverage, CoverageFlag, OutcomeClass, TaskInputs,
};
use libra_governor_domain::{Estimate, ResourceAmount};
use libra_governor_ledger::{
    DashboardTaskFilter, DashboardTaskRow, LedgerError, LedgerStore, USAGE_BASIS_FRESH_DEDUP_V1,
};
use libra_governor_local_ui::{DashboardReadModel, MetricsQuery, ReadError, TaskListQuery};
use serde_json::{json, Map, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Live posture is cached at least this long (ADR-0028 D1).
const LIVE_CACHE_FLOOR: Duration = Duration::from_secs(2);
/// Page size used when scanning tasks for metrics or for a filtered list.
const SCAN_PAGE: u32 = 500;
const SYNC_SCHEMA_VERSION: &str = "libra.sync.task-record/0.1";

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
            Err(LedgerError::SchemaNotCurrent { .. }) => Ok(LedgerOpen::Unavailable(
                "the ledger schema is not current; run a writing command or the daemon once".into(),
            )),
            Err(_) => Ok(LedgerOpen::Unavailable(
                "the ledger could not be opened read-only".into(),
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

// ---- Amounts ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    UsdCents,
    Tokens,
}

impl Unit {
    fn name(self) -> &'static str {
        match self {
            Unit::UsdCents => "usd_cents",
            Unit::Tokens => "tokens",
        }
    }
    fn domain(self) -> gj3::AmountUnit {
        match self {
            Unit::UsdCents => gj3::AmountUnit::UsdCents,
            Unit::Tokens => gj3::AmountUnit::Tokens,
        }
    }
}

/// An amount as the contract shapes it. `value: None` forces basis `unknown`.
#[derive(Clone, Copy)]
struct Fig {
    value: Option<i64>,
    unit: Unit,
    basis: &'static str,
    source: &'static str,
}

impl Fig {
    fn unknown(unit: Unit) -> Self {
        Self {
            value: None,
            unit,
            basis: "unknown",
            source: "unknown",
        }
    }
    fn json(self) -> Value {
        let (basis, source) = match self.value {
            Some(_) => (self.basis, self.source),
            None => ("unknown", "unknown"),
        };
        json!({"value": self.value, "unit": self.unit.name(), "basis": basis, "source": source})
    }
    fn domain(self) -> gj3::Amount {
        gj3::Amount {
            value: self.value.and_then(|v| u64::try_from(v).ok()),
            unit: self.unit.domain(),
        }
    }
}

fn estimate_fig(amount: Option<&ResourceAmount>, basis: &'static str) -> Fig {
    match amount {
        Some(ResourceAmount::Tokens(n)) => Fig {
            value: i64::try_from(*n).ok(),
            unit: Unit::Tokens,
            basis,
            source: "estimator",
        },
        Some(ResourceAmount::UsdCents(c)) if *c >= 0 => Fig {
            value: Some(*c),
            unit: Unit::UsdCents,
            basis,
            source: "estimator",
        },
        // Quota percent has no unit in the contract's amount enum.
        _ => Fig::unknown(Unit::Tokens),
    }
}

// ---- Per-task mapping --------------------------------------------------------

struct TaskView {
    json: Value,
    closed: Option<ClosedFacts>,
}

struct ClosedFacts {
    outcome: OutcomeClass,
    facts: gj3::TaskFacts,
    coverage: Coverage,
}

fn outcome_of(row: &DashboardTaskRow) -> OutcomeClass {
    match row.authoritative_outcome_kind.as_deref() {
        Some("completed") => OutcomeClass::Succeeded,
        Some("failed") => OutcomeClass::Failed,
        Some("aborted") => OutcomeClass::Abandoned,
        _ => OutcomeClass::Unattested,
    }
}

fn outcome_name(o: OutcomeClass) -> &'static str {
    match o {
        OutcomeClass::Succeeded => "succeeded",
        OutcomeClass::Failed => "failed",
        OutcomeClass::Abandoned => "abandoned",
        OutcomeClass::Unattested => "unattested",
    }
}

fn flag_name(f: CoverageFlag) -> &'static str {
    match f {
        CoverageFlag::Covered => "covered",
        CoverageFlag::NotCovered => "not_covered",
        CoverageFlag::Unknown => "unknown",
    }
}

/// Only the capture source that wrote the receipt is `covered`; every other
/// source is `unknown` (the ledger does not record that it was absent).
fn coverage_of(provider: Option<&str>, has_receipt: bool) -> (Coverage, &'static str) {
    let mut c = Coverage {
        hooks: CoverageFlag::Unknown,
        gateway: CoverageFlag::Unknown,
        codex: CoverageFlag::Unknown,
    };
    if !has_receipt {
        return (c, "unknown");
    }
    match provider {
        Some("claude-code") => {
            c.hooks = CoverageFlag::Covered;
            (c, "hooks_transcript")
        }
        Some("codex") => {
            c.codex = CoverageFlag::Covered;
            (c, "codex")
        }
        _ => (c, "unknown"),
    }
}

fn parse_estimate(row: &DashboardTaskRow) -> Option<Estimate> {
    row.plan_estimate_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
}

fn task_view(row: &DashboardTaskRow) -> TaskView {
    let estimate = parse_estimate(row);
    let p50 = estimate_fig(
        estimate.as_ref().and_then(|e| e.resource_p50.as_ref()),
        "estimate_p50",
    );
    let p90 = estimate_fig(
        estimate.as_ref().and_then(|e| e.resource_p90.as_ref()),
        "estimate_p90",
    );
    let (coverage, token_source) = coverage_of(
        row.receipt.as_ref().and_then(|r| r.provider.as_deref()),
        row.receipt.is_some(),
    );
    let outcome = outcome_of(row);

    // Settled: only fresh-dedup token usage is comparable (migration 0019);
    // anything else is unknown, never rescaled and never 0.
    let settled = match &row.receipt {
        Some(r) if r.usage_basis.as_deref() == Some(USAGE_BASIS_FRESH_DEDUP_V1) => {
            let usage: Vec<ResourceAmount> =
                serde_json::from_str(&r.actual_usage_json).unwrap_or_default();
            let tokens: Vec<u64> = usage
                .iter()
                .filter_map(|a| match a {
                    ResourceAmount::Tokens(n) => Some(*n),
                    _ => None,
                })
                .collect();
            if tokens.is_empty() {
                Fig::unknown(p90.unit)
            } else {
                Fig {
                    value: i64::try_from(tokens.iter().fold(0u64, |a, n| a.saturating_add(*n)))
                        .ok(),
                    unit: Unit::Tokens,
                    basis: "tokens",
                    source: token_source,
                }
            }
        }
        _ => Fig::unknown(p90.unit),
    };
    // Per-task holds are not read from the ledger yet (gap).
    let held = Fig::unknown(settled.unit);

    let duration_ms = row.receipt.as_ref().map(|r| {
        u64::try_from(r.actual_duration_secs.max(0))
            .unwrap_or(0)
            .saturating_mul(1000)
    });
    let closed = row.receipt.as_ref().zip(duration_ms).map(|(_, d)| {
        let facts = gj3::task_facts(&TaskInputs {
            outcome_class: outcome,
            duration_ms: d,
            settled: settled.domain(),
            admission_p90: p90.domain(),
            duration_p90_ms: estimate
                .as_ref()
                .and_then(|e| e.duration_p90_secs)
                .map(|s| s.saturating_mul(1000)),
            // The ledger records no loop detection, post-hoc regret or
            // boundary crossing; they stay unknown (gap).
            loop_detected: false,
            post_hoc_regret: None,
            unauthorized_boundary_crossing: None,
        });
        ClosedFacts {
            outcome,
            facts,
            coverage,
        }
    });

    let gj3_json = closed.as_ref().map(|c| {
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
        "duration_ms": duration_ms,
        "outcome_class": outcome_name(outcome),
        "settled": settled.json(),
        "held": held.json(),
        "admission_p50": p50.json(),
        "admission_p90": p90.json(),
        // The ledger stores no per-task guarantee; never guess a stronger one.
        "guarantee": "unknown",
        "coverage": {
            "hooks": flag_name(coverage.hooks),
            "gateway": flag_name(coverage.gateway),
            "codex": flag_name(coverage.codex),
        },
        "ledger_freshness": Value::Null,
        "gj3": gj3_json,
    });
    TaskView { json, closed }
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
        Ok(rows
            .first()
            .map(|r| with(view("ok", None), json!({"task": task_view(r).json}))))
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
                // No sync client exists in this build, so no record can have
                // been dropped before delivery.
                "sync_gap_count": a.sync_gap_count,
            }),
        ))
    }

    fn sync_status(&self) -> Result<Value, ReadError> {
        // The metadata-sync client is a later lane (ADR-0028 D6); nothing is
        // enrolled, queued or sent by this build.
        Ok(with(
            view("ok", None),
            json!({
                "sync_state": "not_enrolled",
                "schema_version": SYNC_SCHEMA_VERSION,
                "field_set_digest": Value::Null,
                "approved_field_set_digest": Value::Null,
                "outbox_pending": 0,
                "sync_gap_count": 0,
                "pause_reason": Value::Null,
                "record_conflict": 0,
                "dead_lettered": {},
                "batch_conflict": 0,
                "pause_detail": Value::Null,
                "consecutive_failures": 0,
                "last_ack_at": Value::Null,
                "next_retry_at": Value::Null,
            }),
        ))
    }
}

fn budget_amounts(status: &Value) -> Value {
    let a = &status["amounts_usd_cents"];
    let fig = |key: &str, basis: &'static str| {
        Fig {
            value: a.get(key).and_then(Value::as_i64),
            unit: Unit::UsdCents,
            basis,
            source: "ledger",
        }
        .json()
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
        TaskIdentity,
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
    fn estimate_fig_never_invents_a_value() {
        assert!(estimate_fig(None, "estimate_p90").value.is_none());
        assert!(
            estimate_fig(Some(&ResourceAmount::QuotaPercent(5.0)), "estimate_p90")
                .value
                .is_none()
        );
        let f = estimate_fig(Some(&ResourceAmount::Tokens(7)), "estimate_p90").json();
        assert_eq!(f["basis"], "estimate_p90");
        assert_eq!(f["source"], "estimator");
    }
}
