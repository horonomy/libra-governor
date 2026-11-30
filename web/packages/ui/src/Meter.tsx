import type { ReactNode } from "react";
import * as Progress from "@radix-ui/react-progress";
import * as VisuallyHidden from "@radix-ui/react-visually-hidden";

export interface MeterProps {
  label: string;
  /** 0..100 share, supplied by the caller from server amounts; null when it cannot be known. */
  percent: number | null;
}

/** Accessible progress meter on Radix. Null percent renders as "unknown", never an empty bar. */
export function Meter({ label, percent }: MeterProps): ReactNode {
  if (percent === null) {
    return (
      <p className="lb-meter-unknown">
        {label}: unknown
      </p>
    );
  }
  const clamped = Math.min(100, Math.max(0, percent));
  return (
    <div className="lb-meter">
      <Progress.Root className="lb-progress" value={clamped} max={100} aria-label={label}>
        <Progress.Indicator className="lb-progress-indicator" style={{ width: `${clamped}%` }} />
      </Progress.Root>
      <VisuallyHidden.Root>{`${label}: ${Math.round(clamped)} percent`}</VisuallyHidden.Root>
    </div>
  );
}
