/*
 * Runtime schemas for docs/api/libra-local-dashboard-v1.yaml, parsed at the
 * fetch boundary (src/api/client.ts).
 *
 * Why hand-written zod beside openapi-typescript instead of orval: the contract
 * is OpenAPI 3.1 with `type: [integer, "null"]`, `const`, `oneOf` over
 * single-key objects and `allOf` + `if/then`. openapi-typescript renders all of
 * that faithfully as types; orval's zod output for 3.1 unions and conditional
 * `required` is lossy, and a generated client would also fetch without our
 * bearer/zod boundary. So: types are generated and drift-checked
 * (`pnpm openapi:check`), zod is written by hand and pinned to those generated
 * types in conformance.ts, which fails typecheck if the two diverge.
 */
import "../zodConfig";
import { z } from "zod";

export const ViewState = z.enum(["ok", "empty", "stale", "unavailable"]);

/** JSON numbers above 2**53-1 are not exact; they fail the parse instead of being shown. */
const safeInt = z.number().int().min(-Number.MAX_SAFE_INTEGER).max(Number.MAX_SAFE_INTEGER);

const viewShape = {
  view_state: ViewState,
  reason: z.string().max(300).nullish(),
  generated_at: z.string(),
};

/** `stale` and `unavailable` views must say why (contract: `reason` required). */
function requireReason(v: { view_state?: unknown; reason?: unknown }, ctx: z.RefinementCtx): void {
  if ((v.view_state === "stale" || v.view_state === "unavailable") && !v.reason) {
    ctx.addIssue({ code: "custom", path: ["reason"], message: "reason is required when view_state is stale or unavailable" });
  }
}

function view<T extends z.ZodRawShape>(shape: T) {
  return z.looseObject({ ...viewShape, ...shape }).superRefine(requireReason);
}

/**
 * `provider_billed` is deliberately absent from `basis`: ADR-0028 reserves it,
 * and a response carrying it fails the parse instead of being displayed.
 */
export const Amount = z.strictObject({
  value: safeInt.nullable(),
  unit: z.enum(["usd_cents", "tokens"]),
  basis: z.enum([
    "list_price_equivalent_usd",
    "tokens",
    "reservation_hold",
    "estimate_p50",
    "estimate_p90",
    "provider_quota_observation",
    "unknown",
  ]),
  source: z.enum(["hooks_transcript", "gateway", "codex", "ledger", "estimator", "quota_source", "unknown"]),
});

const AgeSecs = z.strictObject({ age_secs: safeInt.min(0) });
export const LedgerFreshness = z.union([
  z.strictObject({ fresh: AgeSecs }),
  z.strictObject({ stale: AgeSecs }),
  z.strictObject({ unknown: z.strictObject({ reason: z.enum(["no_timestamp", "timestamp_in_future"]) }) }),
]);

export const Guarantee = z.strictObject({
  label: z.string(),
  usd_meaning: z.string(),
  pricing_version: z.string(),
  not_covered: z.array(z.string()).optional(),
});

export const GuaranteeSlug = z.enum([
  "admission_bounded_cooperative",
  "gateway_reserved_modelled_worst_case",
  "admission_bounded_cooperative_authority_reserved",
  "none",
  "unknown",
]);
export const OutcomeClass = z.enum(["succeeded", "failed", "abandoned", "unattested"]);
export const CoverageFlag = z.enum(["covered", "not_covered", "unknown"]);
export const Coverage = z.strictObject({ hooks: CoverageFlag, gateway: CoverageFlag, codex: CoverageFlag });

/** The `libra.shared-budget-status.v1` document: only the discriminators are pinned, the rest is preserved. */
export const SharedBudgetStatus = z.looseObject({
  schema: z.literal("libra.shared-budget-status.v1"),
  state: z.enum(["not_configured", "daemon_unreachable", "reported"]),
  guarantee: z.string(),
  usd_meaning: z.string().optional(),
  pricing_version: z.string().optional(),
  not_covered: z.array(z.string()).optional(),
  how_to_enable: z.string().optional(),
  daemon_reason: z.string().optional(),
  period: z.looseObject({ label: z.string().optional(), start_utc: z.string().optional(), end_utc: z.string().optional() }).nullish(),
  amounts_usd_cents: z.looseObject({ overrun: z.boolean().optional() }).optional(),
});

export const MetaResponse = view({
  contract: z.literal("libra.local-dashboard.v1"),
  product_version: z.string(),
  read_only: z.literal(true),
  idle_exit_secs: safeInt.optional(),
  features: z.strictObject({
    budget: z.boolean(),
    tasks: z.boolean(),
    metrics: z.boolean(),
    sync_status: z.boolean(),
  }),
});

export const BudgetResponse = view({
  status: SharedBudgetStatus.nullable(),
  guarantee: Guarantee.nullable(),
  ledger_freshness: LedgerFreshness.nullable(),
  live_cache_age_ms: safeInt.min(0),
  amounts: z
    .strictObject({
      monthly_cap: Amount.optional(),
      settled: Amount.optional(),
      held: Amount.optional(),
      remaining: Amount.optional(),
    })
    .optional(),
});

export const TaskGj3 = z.strictObject({
  definitions_version: z.literal("gj3-v1"),
  on_budget: z.boolean().nullable(),
  on_time: z.boolean().nullable(),
  overrun_class: z.enum(["none", "rational", "avoidable", "unclassified", "not_evaluable"]),
});

export const TaskReplan = z.strictObject({
  count: safeInt.min(0).nullable(),
  by_trigger: z
    .strictObject({
      possible_tool_loop: safeInt.min(0),
      tool_call_count_exceeded: safeInt.min(0),
      manual: safeInt.min(0),
    })
    .nullable(),
  final_state: z.enum(["stable", "replanned", "escalated_awaiting_approval", "unknown"]),
});

export const TaskAdmission = z.strictObject({
  verdict: z.enum(["admit", "approval_required", "deny", "not_evaluated", "unknown"]),
  approval_kinds: z.array(z.enum(["resource", "time"])),
  deny_kinds: z.array(
    z.enum([
      "confidence_below_threshold",
      "external_policy_rejected",
      "resource_exceeds_hard_ceiling",
      "resource_exceeds_turn_ceiling",
      "time_exceeds_hard_ceiling",
    ]),
  ),
});

export const TaskOutcomeProvenance = z.strictObject({
  state: z.enum(["attested", "unattested", "conflict"]),
  source: z.enum(["provider", "governor_local"]).nullable(),
});

export const Task = z.strictObject({
  task_id: z.string(),
  state: z.enum(["open", "closed"]),
  started_at: z.string(),
  closed_at: z.string().nullish(),
  duration_ms: safeInt.min(0).nullish(),
  outcome_class: OutcomeClass,
  settled: Amount,
  held: Amount,
  admission_p50: Amount.optional(),
  admission_p90: Amount,
  guarantee: GuaranteeSlug,
  coverage: Coverage,
  ledger_freshness: LedgerFreshness.nullish(),
  gj3: TaskGj3.nullish(),
  replan: TaskReplan.nullish(),
  admission: TaskAdmission.nullish(),
  outcome_provenance: TaskOutcomeProvenance.optional(),
});

export const TaskListResponse = view({
  tasks: z.array(Task).max(200),
  next_cursor: z.string().nullable(),
});

export const TaskResponse = view({ task: Task });

const Ratio = z.strictObject({
  met: safeInt.min(0),
  not_met: safeInt.min(0),
  not_evaluable: safeInt.min(0),
});
const CoverageCounts = z.strictObject({
  covered: safeInt.min(0),
  not_covered: safeInt.min(0),
  unknown: safeInt.min(0),
});
const count = safeInt.min(0);

export const MetricsResponse = view({
  definitions_version: z.literal("gj3-v1"),
  definitions_status: z.literal("v1_wording_unconfirmed"),
  tasks_counted: count,
  on_budget: Ratio,
  on_time: Ratio,
  overruns: z.strictObject({
    total: count,
    rational: count,
    avoidable: count,
    unclassified: count,
    not_evaluable: count,
  }),
  outcomes: z.strictObject({ succeeded: count, failed: count, abandoned: count, unattested: count }),
  coverage: z.strictObject({ hooks: CoverageCounts, gateway: CoverageCounts, codex: CoverageCounts }),
  sync_gap_count: count,
});

const Digest = z.string().regex(/^[0-9a-f]{64}$/);

export const SyncState = z.enum([
  "not_enrolled",
  "enrolled_unapproved",
  "active",
  "paused_by_operator",
  "paused_schema_change",
  "paused_delivery",
  "disabled",
]);

export const PauseReason = z.enum([
  "operator",
  "schema_changed",
  "schema_version_unsupported",
  "field_set_digest_rejected",
  "credential_rejected",
  "installation_mismatch",
  "batch_conflict",
  "destination_refused",
  "redirect_refused",
  "unexpected_response",
]);

export const SyncResponse = view({
  sync_state: SyncState,
  schema_version: z.literal("libra.sync.task-record/0.2"),
  field_set_digest: Digest.nullish(),
  approved_field_set_digest: Digest.nullish(),
  outbox_pending: count,
  sync_gap_count: count,
  pause_reason: PauseReason.nullish(),
  record_conflict: count.optional(),
  dead_lettered: z.record(z.string(), count).optional(),
  batch_conflict: count.optional(),
  pause_detail: z.string().max(128).nullish(),
  consecutive_failures: count.optional(),
  last_ack_at: z.string().nullish(),
  next_retry_at: z.string().nullish(),
});

export const Problem = z.strictObject({
  error: z.enum([
    "unauthorized",
    "forbidden_origin",
    "host_not_allowed",
    "method_not_allowed",
    "not_found",
    "bad_request",
    "header_too_large",
    "timeout",
    "busy",
    "internal",
  ]),
  message: z.string().max(300),
});

export type AmountT = z.infer<typeof Amount>;
export type LedgerFreshnessT = z.infer<typeof LedgerFreshness>;
export type TaskT = z.infer<typeof Task>;
export type MetaResponseT = z.infer<typeof MetaResponse>;
export type BudgetResponseT = z.infer<typeof BudgetResponse>;
export type TaskListResponseT = z.infer<typeof TaskListResponse>;
export type TaskResponseT = z.infer<typeof TaskResponse>;
export type MetricsResponseT = z.infer<typeof MetricsResponse>;
export type SyncResponseT = z.infer<typeof SyncResponse>;
export type ProblemT = z.infer<typeof Problem>;
export type ViewStateT = z.infer<typeof ViewState>;
