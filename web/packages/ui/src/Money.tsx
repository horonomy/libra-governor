import type { ReactNode } from "react";
import * as Tooltip from "@radix-ui/react-tooltip";
import { BASIS_LABELS, formatAmount, isKnownBasis, type AmountLike } from "./amount";

export interface BasisBadgeProps {
  basis: string;
}

/** Says what a number is. Always shown beside an amount; never dropped for convenience. */
export function BasisBadge({ basis }: BasisBadgeProps): ReactNode {
  const known = isKnownBasis(basis);
  const info = BASIS_LABELS[known ? basis : "unknown"];
  return (
    <Tooltip.Provider delayDuration={200}>
      <Tooltip.Root>
        <Tooltip.Trigger asChild>
          <button type="button" className="lb-badge" data-basis={known ? basis : "unknown"}>
            {info.short}
          </button>
        </Tooltip.Trigger>
        <Tooltip.Portal>
          <Tooltip.Content className="lb-tooltip" sideOffset={4}>
            {info.long}
            <Tooltip.Arrow className="lb-tooltip-arrow" />
          </Tooltip.Content>
        </Tooltip.Portal>
      </Tooltip.Root>
    </Tooltip.Provider>
  );
}

export interface MoneyProps {
  amount: AmountLike;
  /** Hide the source line when space is tight; the basis badge is never hidden. */
  showSource?: boolean;
}

/**
 * Renders `{value, unit, basis, source}`. A null or unrecognised value is the
 * word "unknown", never 0. List-price-equivalent USD is never called a bill.
 */
export function Money({ amount, showSource = false }: MoneyProps): ReactNode {
  const text = formatAmount(amount);
  const unknown = text === "unknown";
  return (
    <span className="lb-money" data-unknown={unknown || undefined}>
      <span className="lb-money-value">{text}</span>
      <BasisBadge basis={amount.basis} />
      {showSource ? <span className="lb-money-source">source: {amount.source}</span> : null}
    </span>
  );
}
