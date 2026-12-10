/** Mirrors the `GuaranteeSlug` enum shared with schemas/sync/0.2. */
export type GuaranteeSlug =
  | "admission_bounded_cooperative"
  | "gateway_reserved_modelled_worst_case"
  | "admission_bounded_cooperative_authority_reserved"
  | "none"
  | "unknown";

export interface GuaranteeInfo {
  /** Text shown to the user. */
  label: string;
  /** One sentence on what the guarantee does and does not cover. */
  detail: string;
  /** True only for the gateway slug; the only one allowed hard-cap wording. */
  hardCapWording: boolean;
}

/**
 * The single slug -> label table (ADR-0026 / ADR-0028 D5). Hard-cap wording
 * appears in exactly one row and always with both required qualifiers,
 * "modelled worst case" and "gateway-routed". Cooperative rows never say it.
 */
export const GUARANTEE_TABLE: Readonly<Record<GuaranteeSlug, GuaranteeInfo>> = {
  admission_bounded_cooperative: {
    label: "Admission-bounded (cooperative)",
    detail: "Libra checks the budget before admitting work. Spend that does not pass through Libra is not limited.",
    hardCapWording: false,
  },
  gateway_reserved_modelled_worst_case: {
    label: "Hard cap: modelled worst case, gateway-routed traffic only",
    detail: "Holds are sized to a modelled worst case and enforced only for traffic routed through the Libra gateway.",
    hardCapWording: true,
  },
  admission_bounded_cooperative_authority_reserved: {
    label: "Admission-bounded (cooperative), authority-reserved",
    detail: "Cooperative admission with an operator-registered budget authority. The limit is checked when work is admitted, not enforced on spend.",
    hardCapWording: false,
  },
  none: {
    label: "No shared budget configured",
    detail: "No limit is being applied.",
    hardCapWording: false,
  },
  unknown: {
    label: "Guarantee unknown",
    detail: "The guarantee in force could not be established.",
    hardCapWording: false,
  },
};

const STATUS_STRING_TO_SLUG: Readonly<Record<string, GuaranteeSlug>> = {
  "admission-bounded-cooperative": "admission_bounded_cooperative",
  // The real hooks-mode status string: `GUARANTEE_LABEL` in crates/cli/src/shared_budget_view.rs, emitted by render_json.
  "admission-bounded (cooperative)": "admission_bounded_cooperative",
  "gateway-reserved-modelled-worst-case": "gateway_reserved_modelled_worst_case",
  "admission-bounded-cooperative-authority-reserved": "admission_bounded_cooperative_authority_reserved",
};

/**
 * Map a `libra.shared-budget-status.v1` `guarantee` string to a slug.
 * Anything unrecognised is `unknown`, never a stronger slug.
 */
export function guaranteeSlugFromStatus(status: string | null | undefined): GuaranteeSlug {
  if (!status) return "unknown";
  return STATUS_STRING_TO_SLUG[status] ?? "unknown";
}

/** Look up a slug defensively: an unknown slug string renders as unknown. */
export function guaranteeInfo(slug: string): GuaranteeInfo {
  return Object.prototype.hasOwnProperty.call(GUARANTEE_TABLE, slug)
    ? GUARANTEE_TABLE[slug as GuaranteeSlug]
    : GUARANTEE_TABLE.unknown;
}
