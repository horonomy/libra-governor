/*
 * SYNTHETIC fixtures. Nothing here describes a real installation: ids, dates
 * and amounts are invented to exercise every state of
 * docs/api/libra-local-dashboard-v1.yaml. The UI labels the data SYNTHETIC
 * whenever the mock layer is installed.
 */
import type {
  AmountT,
  BudgetResponseT,
  MetaResponseT,
  MetricsResponseT,
  SyncResponseT,
  TaskListResponseT,
  TaskT,
} from "../api/schemas";

export const SYNTHETIC_TOKEN = "SYNTHETIC-TEST-TOKEN";
const NOW = "2026-11-30T09:00:00Z";

export type Scenario = "ok" | "gateway" | "unconfigured" | "stale" | "unavailable" | "empty" | "unauthorized" | "error";

export interface MockResponse {
  status: number;
  body: unknown;
}

const usd = (value: number | null, basis: AmountT["basis"] = "list_price_equivalent_usd", source: AmountT["source"] = "ledger"): AmountT =>
  value === null ? { value: null, unit: "usd_cents", basis: "unknown", source: "unknown" } : { value, unit: "usd_cents", basis, source };

const NOT_COVERED = [
  "spend by tools that do not pass through Libra hooks",
  "provider-side usage outside this machine",
];

function status(state: "reported" | "not_configured" | "daemon_unreachable", guarantee = "admission-bounded (cooperative)") {
  const base = {
    schema: "libra.shared-budget-status.v1" as const,
    state,
    guarantee,
    usd_meaning: "Libra-accounted, list-price-equivalent USD at the pinned pricing version.",
    pricing_version: "2026-11-synthetic",
    not_covered: NOT_COVERED,
    state_dir: "/synthetic/state",
  };
  if (state === "not_configured") return { ...base, how_to_enable: "Run libra-governor shared-budget configure to set a monthly cap." };
  if (state === "daemon_unreachable") return { ...base, daemon_reason: "connection refused on the daemon socket" };
  return {
    ...base,
    period: { label: "November 2026", start_utc: "2026-11-01T00:00:00Z", end_utc: "2026-12-01T00:00:00Z" },
    amounts_usd_cents: { monthly_cap: 20000, settled: 12840, held: 1500, remaining: 5660, overrun: false },
  };
}

const view = (state: "ok" | "empty" | "stale" | "unavailable", reason: string | null = null) => ({
  view_state: state,
  reason,
  generated_at: NOW,
});

const budgetOk: BudgetResponseT = {
  ...view("ok"),
  status: status("reported"),
  guarantee: {
    label: "admission-bounded (cooperative)",
    usd_meaning: "Libra-accounted, list-price-equivalent USD at the pinned pricing version.",
    pricing_version: "2026-11-synthetic",
    not_covered: NOT_COVERED,
  },
  ledger_freshness: { fresh: { age_secs: 42 } },
  live_cache_age_ms: 2400,
  amounts: { monthly_cap: usd(20000), settled: usd(12840), held: usd(1500, "reservation_hold"), remaining: usd(5660) },
};

const AGENTS = { hooks: "covered", gateway: "not_covered", codex: "unknown" } as const;

export const TASKS: TaskT[] = [
  {
    task_id: "task-synthetic-0005",
    state: "open",
    started_at: "2026-11-30T08:41:00Z",
    closed_at: null,
    duration_ms: null,
    outcome_class: "unattested",
    settled: usd(310),
    held: usd(900, "reservation_hold"),
    admission_p50: usd(700, "estimate_p50", "estimator"),
    admission_p90: usd(1400, "estimate_p90", "estimator"),
    guarantee: "admission_bounded_cooperative",
    coverage: AGENTS,
    ledger_freshness: { fresh: { age_secs: 42 } },
    gj3: null,
    outcome_provenance: { state: "unattested", source: null },
  },
  {
    task_id: "task-synthetic-0004",
    state: "closed",
    started_at: "2026-11-29T15:02:00Z",
    closed_at: "2026-11-29T15:49:00Z",
    duration_ms: 2820000,
    outcome_class: "succeeded",
    settled: usd(2300),
    held: usd(0, "reservation_hold"),
    admission_p50: usd(1200, "estimate_p50", "estimator"),
    admission_p90: usd(1900, "estimate_p90", "estimator"),
    guarantee: "gateway_reserved_modelled_worst_case",
    coverage: { hooks: "covered", gateway: "covered", codex: "not_covered" },
    ledger_freshness: { fresh: { age_secs: 600 } },
    gj3: { definitions_version: "gj3-v1", on_budget: false, on_time: true, overrun_class: "rational" },
    replan: { count: 2, by_trigger: { possible_tool_loop: 1, tool_call_count_exceeded: 1, manual: 1 }, final_state: "replanned" },
    admission: { verdict: "approval_required", approval_kinds: ["resource", "time"], deny_kinds: [] },
    outcome_provenance: { state: "attested", source: "provider" },
  },
  {
    task_id: "task-synthetic-0003",
    state: "closed",
    started_at: "2026-11-28T10:00:00Z",
    closed_at: "2026-11-28T10:20:00Z",
    duration_ms: 1200000,
    outcome_class: "unattested",
    settled: usd(2750),
    held: usd(0, "reservation_hold"),
    admission_p50: usd(900, "estimate_p50", "estimator"),
    admission_p90: usd(1500, "estimate_p90", "estimator"),
    guarantee: "admission_bounded_cooperative",
    coverage: AGENTS,
    ledger_freshness: { stale: { age_secs: 90000 } },
    gj3: { definitions_version: "gj3-v1", on_budget: false, on_time: null, overrun_class: "unclassified" },
    outcome_provenance: { state: "conflict", source: null },
  },
  {
    task_id: "task-synthetic-0002",
    state: "closed",
    started_at: "2026-11-27T09:00:00Z",
    closed_at: "2026-11-27T09:12:00Z",
    duration_ms: 720000,
    outcome_class: "failed",
    settled: usd(null),
    held: usd(0, "reservation_hold"),
    admission_p50: usd(500, "estimate_p50", "estimator"),
    admission_p90: usd(800, "estimate_p90", "estimator"),
    guarantee: "unknown",
    coverage: { hooks: "unknown", gateway: "unknown", codex: "unknown" },
    ledger_freshness: { unknown: { reason: "no_timestamp" } },
    gj3: { definitions_version: "gj3-v1", on_budget: null, on_time: true, overrun_class: "not_evaluable" },
    replan: { count: null, by_trigger: null, final_state: "unknown" },
    admission: { verdict: "unknown", approval_kinds: [], deny_kinds: [] },
    outcome_provenance: { state: "attested", source: "governor_local" },
  },
  {
    task_id: "task-synthetic-0001",
    state: "closed",
    started_at: "2026-11-26T13:30:00Z",
    closed_at: "2026-11-26T13:41:00Z",
    duration_ms: 660000,
    outcome_class: "abandoned",
    settled: usd(1900),
    held: usd(0, "reservation_hold"),
    admission_p50: usd(600, "estimate_p50", "estimator"),
    admission_p90: usd(1000, "estimate_p90", "estimator"),
    guarantee: "admission_bounded_cooperative_authority_reserved",
    coverage: AGENTS,
    ledger_freshness: { fresh: { age_secs: 300 } },
    gj3: { definitions_version: "gj3-v1", on_budget: false, on_time: false, overrun_class: "avoidable" },
    replan: { count: 3, by_trigger: { possible_tool_loop: 3, tool_call_count_exceeded: 0, manual: 0 }, final_state: "escalated_awaiting_approval" },
    admission: { verdict: "deny", approval_kinds: [], deny_kinds: ["confidence_below_threshold", "resource_exceeds_hard_ceiling"] },
    outcome_provenance: { state: "attested", source: "provider" },
  },
];

const metricsOk: MetricsResponseT = {
  ...view("ok"),
  definitions_version: "gj3-v1",
  definitions_status: "v1_wording_unconfirmed",
  tasks_counted: 5,
  on_budget: { met: 0, not_met: 3, not_evaluable: 1 },
  on_time: { met: 2, not_met: 1, not_evaluable: 1 },
  overruns: { total: 3, rational: 1, avoidable: 1, unclassified: 1, not_evaluable: 1 },
  outcomes: { succeeded: 1, failed: 1, abandoned: 1, unattested: 2 },
  coverage: {
    hooks: { covered: 3, not_covered: 0, unknown: 1 },
    gateway: { covered: 1, not_covered: 3, unknown: 0 },
    codex: { covered: 0, not_covered: 1, unknown: 3 },
  },
  sync_gap_count: 0,
};

const digest = "9f2c6a1e4b7d03c85a1f6e2d9b4c7a0e3f5d8b1c6a2e9f4d7b0c3a5e8f1d6b2c";
const syncOk: SyncResponseT = {
  ...view("ok"),
  sync_state: "not_enrolled",
  schema_version: "libra.sync.task-record/0.2",
  field_set_digest: digest,
  approved_field_set_digest: null,
  outbox_pending: 0,
  sync_gap_count: 0,
  pause_reason: null,
  record_conflict: 0,
  dead_lettered: {},
  batch_conflict: 0,
  pause_detail: null,
  consecutive_failures: 0,
  last_ack_at: null,
  next_retry_at: null,
};

const meta: MetaResponseT = {
  ...view("ok"),
  contract: "libra.local-dashboard.v1",
  product_version: "0.0.6-synthetic",
  read_only: true,
  idle_exit_secs: 1800,
  features: { budget: true, tasks: true, metrics: true, sync_status: true },
};

function taskList(scn: Scenario, outcome?: string | null): MockResponse {
  const base = scn === "empty" || scn === "unconfigured" ? [] : TASKS;
  const tasks = outcome ? base.filter((t) => t.outcome_class === outcome) : base;
  const v = scn === "unavailable" ? view("unavailable", "ledger could not be opened read-only") : scn === "stale" ? view("stale", "The ledger has not been updated for 25 hours.") : base.length === 0 ? view("empty") : view("ok");
  const body: TaskListResponseT = { ...v, tasks: scn === "unavailable" ? [] : tasks, next_cursor: null };
  return { status: 200, body };
}

export function responseFor(scn: Scenario, path: string, search = ""): MockResponse {
  if (scn === "unauthorized") return { status: 401, body: { error: "unauthorized", message: "Missing or invalid bearer token." } };
  if (scn === "error") return { status: 500, body: { error: "internal", message: "Internal error." } };
  const params = new URLSearchParams(search);
  if (path === "/api/v1/meta") return { status: 200, body: meta };
  if (path === "/api/v1/budget") {
    switch (scn) {
      case "unconfigured":
        return { status: 200, body: { ...budgetOk, status: status("not_configured", "none"), guarantee: null, ledger_freshness: null, amounts: undefined } };
      case "unavailable":
        return {
          status: 200,
          body: { ...view("unavailable", "The Libra daemon is not running; live posture cannot be read."), status: status("daemon_unreachable"), guarantee: null, ledger_freshness: null, live_cache_age_ms: 0 },
        };
      case "stale":
        return {
          status: 200,
          body: { ...budgetOk, ...view("stale", "The ledger has not been updated for 25 hours."), ledger_freshness: { stale: { age_secs: 90000 } } },
        };
      case "gateway":
        return {
          status: 200,
          body: {
            ...budgetOk,
            status: status("reported", "gateway-reserved-modelled-worst-case"),
            guarantee: { ...budgetOk.guarantee!, label: "gateway-reserved-modelled-worst-case" },
          },
        };
      case "empty":
        return { status: 200, body: { ...budgetOk, ...view("empty"), amounts: undefined } };
      default:
        return { status: 200, body: budgetOk };
    }
  }
  if (path === "/api/v1/tasks") return taskList(scn, params.get("outcome_class"));
  const m = /^\/api\/v1\/tasks\/(.+)$/.exec(path);
  if (m) {
    const id = decodeURIComponent(m[1]);
    const task = TASKS.find((t) => t.task_id === id);
    if (!task) return { status: 404, body: { error: "not_found", message: "No such task." } };
    return { status: 200, body: { ...(scn === "stale" ? view("stale", "The ledger has not been updated for 25 hours.") : view("ok")), task } };
  }
  if (path === "/api/v1/metrics") {
    if (scn === "empty" || scn === "unconfigured") return { status: 200, body: { ...metricsOk, ...view("empty"), tasks_counted: 0, on_budget: { met: 0, not_met: 0, not_evaluable: 0 }, on_time: { met: 0, not_met: 0, not_evaluable: 0 } } };
    if (scn === "unavailable") return { status: 200, body: { ...metricsOk, ...view("unavailable", "ledger could not be opened read-only") } };
    if (scn === "stale") return { status: 200, body: { ...metricsOk, ...view("stale", "The ledger has not been updated for 25 hours.") } };
    return { status: 200, body: metricsOk };
  }
  if (path === "/api/v1/sync") {
    if (scn === "stale") {
      return {
        status: 200,
        body: {
          ...syncOk,
          sync_state: "paused_schema_change",
          approved_field_set_digest: "0000000000000000000000000000000000000000000000000000000000000000",
          pause_reason: "schema_changed",
          outbox_pending: 7,
          sync_gap_count: 2,
          record_conflict: 1,
          dead_lettered: { record_conflict: 1, schema_changed: 2 },
          consecutive_failures: 3,
        },
      };
    }
    return { status: 200, body: syncOk };
  }
  return { status: 404, body: { error: "not_found", message: "No such route." } };
}
