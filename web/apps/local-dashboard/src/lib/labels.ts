import type { components } from "../api/generated/schema";

type S = components["schemas"];

/** Records keyed by the generated enums, so a missing or extra key fails typecheck. */
export const OUTCOME_LABEL: Record<S["OutcomeClass"], string> = {
  succeeded: "Succeeded",
  failed: "Failed",
  abandoned: "Abandoned",
  unattested: "Outcome not attested",
};

/** How an outcome was resolved; closed enums, so a missing or extra key fails typecheck. */
export const PROVENANCE_LABEL: Record<S["TaskOutcomeProvenance"]["state"], string> = {
  attested: "Attested by an authoritative source",
  unattested: "No authoritative attestation (unverified claims do not count)",
  conflict: "Attestations disagree, so the outcome is shown as unknown",
};

export const OUTCOME_SOURCE_LABEL: Record<NonNullable<S["TaskOutcomeProvenance"]["source"]>, string> = {
  provider: "an outcome provider",
  governor_local: "this Governor",
};

export const OVERRUN_LABEL: Record<S["TaskGj3"]["overrun_class"], { name: string; explain: string }> = {
  none: { name: "No overrun", explain: "Settled at or under the admission P90." },
  rational: { name: "Rational overrun", explain: "Over the P90 on a successful outcome with no unauthorised boundary crossing." },
  avoidable: { name: "Avoidable overrun", explain:
      "Over the P90 and either failed or abandoned, or flagged by loop detection or post-hoc regret. This version records only failure or abandonment as evidence: loop detection and post-hoc regret are never set, so they cannot raise it.",
  },
  unclassified: {
    name: "Unclassified overrun",
    explain: "Over the P90, but the outcome is not confirmed or fits no class. Most overruns land here on a single-user install.",
  },
  not_evaluable: {
    name: "Not evaluable",
    explain: "The settled amount or the admission P90 is unknown, so an overrun cannot be decided.",
  },
};
