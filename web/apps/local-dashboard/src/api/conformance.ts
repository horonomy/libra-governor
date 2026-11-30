/*
 * Compile-time check that the hand-written zod types stay assignable to the
 * types generated from the OpenAPI contract. A divergence fails `typecheck`.
 */
import type { components } from "./generated/schema";
import type { AmountT, BudgetResponseT, MetricsResponseT, SyncResponseT, TaskListResponseT, TaskT } from "./schemas";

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
