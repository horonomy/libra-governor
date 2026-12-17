import type { ReactNode } from "react";
import { Card, Fact, FactList, Pill } from "./primitives";

/**
 * Shared task sections for the sync-0.2 `replan` and `admission` blocks
 * (ADR-0028 D10). Both blocks hold integers and closed enums only, so these
 * components render no free text, ids or amounts. Missing data is never 0.
 */

/** Shown when the Governor that produced the task did not report the block (schema 0.1 or absent). */
export const NOT_REPORTED = "not reported by this Governor version";
export const UNKNOWN = "unknown";

export const REPLAN_WORDING = {
  title: "Automatic replans",
  countNote: "count of automatic replans (not a timeline)",
  triggerNote:
    "Recorded replan events by trigger. This includes manual replans, so it need not add up to the automatic count.",
} as const;

export const ADMISSION_WORDING = {
  title: "Admission",
  initialPlanNote: "Verdict of the task's initial plan only.",
  cooperativeNote:
    "The admission limit is cooperative: it informs the host agent and does not stop it.",
  approvalRequired: "approval required",
  approvalDecisionNotRecorded: "approval decision: not recorded",
  deny: "deny",
  denyRan: "ran despite a cooperative deny",
} as const;

export type ReplanFinalState = "stable" | "replanned" | "escalated_awaiting_approval" | "unknown";

export interface ReplanTriggerCounts {
  possible_tool_loop: number;
  tool_call_count_exceeded: number;
  manual: number;
}

/** The sync-0.2 `replan` block. */
export interface ReplanBlock {
  count: number | null;
  by_trigger: ReplanTriggerCounts | null;
  final_state: ReplanFinalState;
}

export type AdmissionVerdict = "admit" | "approval_required" | "deny" | "not_evaluated" | "unknown";
export type ApprovalKind = "resource" | "time";
export type DenyKind =
  | "confidence_below_threshold"
  | "external_policy_rejected"
  | "resource_exceeds_hard_ceiling"
  | "resource_exceeds_turn_ceiling"
  | "time_exceeds_hard_ceiling";

/** The sync-0.2 `admission` block. */
export interface AdmissionBlock {
  verdict: AdmissionVerdict;
  approval_kinds: ApprovalKind[];
  deny_kinds: DenyKind[];
}

const FINAL_STATE: Record<ReplanFinalState, { text: string; tone: "ok" | "info" | "warn" | "neutral" }> = {
  stable: { text: "stable", tone: "ok" },
  replanned: { text: "replanned", tone: "info" },
  escalated_awaiting_approval: {
    text: "escalated at the replan budget (inferred from the budget; approval is not recorded)",
    tone: "warn",
  },
  unknown: { text: UNKNOWN, tone: "neutral" },
};

const TRIGGERS: ReadonlyArray<readonly [keyof ReplanTriggerCounts, string]> = [
  ["possible_tool_loop", "Possible tool loop"],
  ["tool_call_count_exceeded", "Tool call count exceeded"],
  ["manual", "Manual"],
];

const APPROVAL_KIND: Record<ApprovalKind, string> = { resource: "resource", time: "time" };

const DENY_KIND: Record<DenyKind, string> = {
  confidence_below_threshold: "confidence below threshold",
  external_policy_rejected: "external policy rejected",
  resource_exceeds_hard_ceiling: "resource is above the configured ceiling (advisory)",
  resource_exceeds_turn_ceiling: "resource is above the turn ceiling (advisory)",
  time_exceeds_hard_ceiling: "time is above the configured ceiling (advisory)",
};

const isCount = (n: unknown): n is number => typeof n === "number" && Number.isInteger(n) && n >= 0;

function lookup<T>(table: Record<string, T>, key: string): T | undefined {
  return Object.prototype.hasOwnProperty.call(table, key) ? table[key] : undefined;
}

function NotReported({ title, id }: { title: string; id: string }): ReactNode {
  return (
    <Card title={title} id={id}>
      <p className="lb-note" data-state="not-reported">
        {NOT_REPORTED}
      </p>
    </Card>
  );
}

export interface ReplanSectionProps {
  /** The task's `replan` block; absent or null for schema 0.1 or any Governor that did not report it. */
  replan?: ReplanBlock | null;
  id?: string;
}

/** Automatic replan facts of one task. A count, never a timeline; unknown is never 0. */
export function ReplanSection({ replan, id = "replan" }: ReplanSectionProps): ReactNode {
  if (!replan) return <NotReported title={REPLAN_WORDING.title} id={id} />;
  const state = lookup(FINAL_STATE, replan.final_state) ?? FINAL_STATE.unknown;
  const triggers = replan.by_trigger;
  const triggersKnown = triggers != null && TRIGGERS.every(([key]) => isCount(triggers[key]));
  return (
    <Card title={REPLAN_WORDING.title} id={id}>
      <FactList>
        <Fact label="Automatic replans">
          <span data-testid={`${id}-count`}>{isCount(replan.count) ? String(replan.count) : UNKNOWN}</span>
          <p className="lb-note">{REPLAN_WORDING.countNote}</p>
        </Fact>
        <Fact label="Final state">
          <Pill tone={state.tone}>{state.text}</Pill>
        </Fact>
        <Fact label="By trigger">
          {triggers && triggersKnown ? (
            <ul className="lb-plain-list">
              {TRIGGERS.map(([key, name]) => (
                <li key={key}>
                  {name}: {triggers[key]}
                </li>
              ))}
            </ul>
          ) : (
            UNKNOWN
          )}
          <p className="lb-note">{REPLAN_WORDING.triggerNote}</p>
        </Fact>
      </FactList>
    </Card>
  );
}

export interface AdmissionSectionProps {
  /** The task's `admission` block; absent or null for schema 0.1 or any Governor that did not report it. */
  admission?: AdmissionBlock | null;
  id?: string;
}

function KindList({ label, kinds, names }: { label: string; kinds: readonly string[]; names: Record<string, string> }): ReactNode {
  const shown = kinds.map((k) => lookup(names, k)).filter((n): n is string => n !== undefined);
  if (shown.length === 0) return null;
  return (
    <Fact label={label}>
      <ul className="lb-plain-list">
        {shown.map((n) => (
          <li key={n}>{n}</li>
        ))}
      </ul>
    </Fact>
  );
}

/** Admission verdict of the task's initial plan. Never implies an approval was given or that the task was stopped. */
export function AdmissionSection({ admission, id = "admission" }: AdmissionSectionProps): ReactNode {
  if (!admission) return <NotReported title={ADMISSION_WORDING.title} id={id} />;
  const verdict = admission.verdict;
  return (
    <Card title={ADMISSION_WORDING.title} id={id}>
      <FactList>
        <Fact label="Verdict">
          {verdict === "admit" && <Pill tone="ok">admit</Pill>}
          {verdict === "approval_required" && (
            <>
              <Pill tone="warn">{ADMISSION_WORDING.approvalRequired}</Pill>
              <p className="lb-note">{ADMISSION_WORDING.approvalDecisionNotRecorded}</p>
            </>
          )}
          {verdict === "deny" && (
            <>
              <Pill tone="warn">{ADMISSION_WORDING.deny}</Pill>
              <p className="lb-note">{ADMISSION_WORDING.denyRan}</p>
            </>
          )}
          {verdict === "not_evaluated" && <Pill tone="neutral">not evaluated</Pill>}
          {verdict !== "admit" &&
            verdict !== "approval_required" &&
            verdict !== "deny" &&
            verdict !== "not_evaluated" && <Pill tone="neutral">{UNKNOWN}</Pill>}
        </Fact>
        {verdict === "approval_required" && (
          <KindList label="Approval required for" kinds={admission.approval_kinds ?? []} names={APPROVAL_KIND} />
        )}
        {verdict === "deny" && <KindList label="Deny reasons" kinds={admission.deny_kinds ?? []} names={DENY_KIND} />}
      </FactList>
      <p className="lb-note">{ADMISSION_WORDING.initialPlanNote}</p>
      <p className="lb-note">{ADMISSION_WORDING.cooperativeNote}</p>
    </Card>
  );
}
