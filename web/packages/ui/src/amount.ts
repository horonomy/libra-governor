/** Mirrors the closed `Amount` schema of docs/api/libra-local-dashboard-v1.yaml. */
export type AmountUnit = "usd_cents" | "tokens";

export type AmountBasis =
  | "list_price_equivalent_usd"
  | "tokens"
  | "reservation_hold"
  | "estimate_p50"
  | "estimate_p90"
  | "provider_quota_observation"
  | "unknown";

export interface AmountLike {
  value: number | null;
  unit: AmountUnit;
  basis: AmountBasis;
  source: string;
}

/**
 * What each basis means, in the words shown to the user. There is deliberately
 * no entry for `provider_billed`: ADR-0028 D5 reserves it, no component
 * produces it, and an unrecognised basis renders as unknown.
 */
export const BASIS_LABELS: Readonly<Record<AmountBasis, { short: string; long: string }>> = {
  list_price_equivalent_usd: {
    short: "list-price equivalent",
    long: "Libra-accounted USD at the pinned list prices. It is not a provider invoice.",
  },
  tokens: { short: "tokens", long: "Token count as reported by the host." },
  reservation_hold: {
    short: "held, not spent",
    long: "An admitted reservation. It is set aside, not spent.",
  },
  estimate_p50: { short: "estimate P50", long: "Estimator median. An estimate, not an observation." },
  estimate_p90: { short: "estimate P90", long: "Estimator 90th percentile. An estimate, not an observation." },
  provider_quota_observation: {
    short: "quota reading",
    long: "A reading from a provider quota source.",
  },
  unknown: { short: "unknown", long: "The source of this number could not be established." },
};

export function isKnownBasis(basis: string): basis is AmountBasis {
  return Object.prototype.hasOwnProperty.call(BASIS_LABELS, basis);
}

const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const count = new Intl.NumberFormat("en-US");

/**
 * Format an amount value. Null, a non-finite number, or an `unknown`/unrecognised
 * basis all render the word "unknown", never 0 (ADR-0028 honesty rules).
 */
export function formatAmount(amount: {
  value: number | null;
  unit: AmountUnit;
  basis: string;
}): string {
  if (amount.value === null || !Number.isFinite(amount.value)) return "unknown";
  if (!isKnownBasis(amount.basis) || amount.basis === "unknown") return "unknown";
  if (amount.unit === "usd_cents") return usd.format(amount.value / 100);
  return `${count.format(amount.value)} tokens`;
}
