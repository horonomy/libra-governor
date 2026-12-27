/*
 * Compile-time check that the hand-written zod types stay assignable to the
 * types generated from the OpenAPI contract. A divergence fails `typecheck`.
 */
import type { components } from "./generated/schema";
import { BASIS_LABELS, GUARANTEE_TABLE } from "@libra/ui";
import { OUTCOME_LABEL, OVERRUN_LABEL } from "../lib/labels";
import type { z } from "zod";
import type {
  AmountT,
  BudgetResponseT,
  CoverageFlag,
  LedgerFreshnessT,
  MetricsResponseT,
  PauseReason,
  Problem,
  SharedBudgetStatus,
  SyncResponseT,
  SyncState,
  TaskAdmission,
  TaskListResponseT,
  TaskOutcomeProvenance,
  TaskReplan,
  TaskT,
  ViewState,
} from "./schemas";

type S = components["schemas"];
type Assignable<From, To> = [From] extends [To] ? true : never;

export const conformance: [
  Assignable<AmountT, S["Amount"]>,
  Assignable<TaskT, S["Task"]>,
  Assignable<TaskListResponseT, S["TaskListResponse"]>,
  Assignable<MetricsResponseT, S["MetricsResponse"]>,
  Assignable<SyncResponseT, S["SyncResponse"]>,
  Assignable<BudgetResponseT, S["BudgetResponse"]>,
] = [true, true, true, true, true, true];

/** The label tables must cover exactly the OpenAPI enums: a missing or extra key fails typecheck. */
type Same<A, B> = [A] extends [B] ? ([B] extends [A] ? true : never) : never;
export const labelTablesAreExhaustive: [
  Same<keyof typeof BASIS_LABELS, S["Amount"]["basis"]>,
  Same<keyof typeof GUARANTEE_TABLE, S["GuaranteeSlug"]>,
  Same<keyof typeof OUTCOME_LABEL, S["OutcomeClass"]>,
  Same<keyof typeof OVERRUN_LABEL, S["TaskGj3"]["overrun_class"]>,
] = [true, true, true, true];

/**
 * The enums the screens branch on must match the OpenAPI enums in BOTH directions: the one-way
 * `Assignable` checks above accept a zod enum that is missing a server value (a real response
 * with that value would then fail to parse), so a missing or an extra value fails typecheck here.
 */
export const enumsMatchBothWays: [
  Same<z.infer<typeof SyncState>, S["SyncResponse"]["sync_state"]>,
  Same<z.infer<typeof PauseReason>, NonNullable<S["SyncResponse"]["pause_reason"]>>,
  Same<z.infer<typeof ViewState>, S["ViewState"]>,
] = [true, true, true];

/**
 * The remaining enums the screens branch on, same both-ways rule. `Problem.error` matters most: a
 * server error code missing from the zod list would turn that error into "Unexpected response".
 */
type UnknownFreshness = Extract<LedgerFreshnessT, { unknown: unknown }>["unknown"];
export const otherEnumsMatchBothWays: [
  Same<z.infer<typeof Problem>["error"], S["Problem"]["error"]>,
  Same<AmountT["unit"], S["Amount"]["unit"]>,
  Same<AmountT["source"], S["Amount"]["source"]>,
  Same<z.infer<typeof CoverageFlag>, S["CoverageFlag"]>,
  Same<TaskT["state"], S["Task"]["state"]>,
  Same<z.infer<typeof TaskReplan>["final_state"], S["TaskReplan"]["final_state"]>,
  Same<z.infer<typeof TaskAdmission>["verdict"], S["TaskAdmission"]["verdict"]>,
  Same<z.infer<typeof TaskAdmission>["approval_kinds"][number], S["TaskAdmission"]["approval_kinds"][number]>,
  Same<z.infer<typeof TaskAdmission>["deny_kinds"][number], S["TaskAdmission"]["deny_kinds"][number]>,
  Same<z.infer<typeof TaskOutcomeProvenance>["state"], S["TaskOutcomeProvenance"]["state"]>,
  Same<NonNullable<z.infer<typeof TaskOutcomeProvenance>["source"]>, NonNullable<S["TaskOutcomeProvenance"]["source"]>>,
  Same<UnknownFreshness["reason"], Extract<S["LedgerFreshness"], { unknown: unknown }>["unknown"]["reason"]>,
  Same<z.infer<typeof SharedBudgetStatus>["state"], S["SharedBudgetStatusV1"]["state"]>,
] = [true, true, true, true, true, true, true, true, true, true, true, true, true];
