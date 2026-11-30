import type { ReactNode } from "react";

export interface Segment {
  key: string;
  label: string;
  /** Non-negative magnitude; null means unknown and renders as a hatched, labelled segment. */
  value: number | null;
  series: "settled" | "held" | "available" | "unknown";
  /** Text shown in the legend, already formatted by the caller (Money text). */
  display: string;
}

export interface StackedBarProps {
  title: string;
  segments: Segment[];
}

/**
 * Horizontal stacked bar. It plots only what it is given; callers pass
 * server-supplied amounts, so nothing here recomputes economics. Unknown
 * segments take no width and are named in the legend as unknown.
 */
export function StackedBar({ title, segments }: StackedBarProps): ReactNode {
  const total = segments.reduce((sum, s) => sum + (s.value !== null && s.value > 0 ? s.value : 0), 0);
  return (
    <figure className="lb-chart">
      <figcaption className="lb-chart-title">{title}</figcaption>
      <div className="lb-stack" role="img" aria-label={`${title}: ${segments.map((s) => `${s.label} ${s.display}`).join(", ")}`}>
        {total > 0
          ? segments.map((s) =>
              s.value !== null && s.value > 0 ? (
                <span
                  key={s.key}
                  className="lb-stack-seg"
                  data-series={s.series}
                  style={{ flexGrow: s.value }}
                />
              ) : null,
            )
          : <span className="lb-stack-seg" data-series="unknown" style={{ flexGrow: 1 }} />}
      </div>
      <ul className="lb-legend">
        {segments.map((s) => (
          <li key={s.key}>
            <span className="lb-swatch" data-series={s.series} aria-hidden="true" /> {s.label}: {s.display}
          </li>
        ))}
      </ul>
    </figure>
  );
}

export interface RatioBarProps {
  title: string;
  met: number;
  notMet: number;
  notEvaluable: number;
}

/** Met / not met split. The denominator is met + not met; not-evaluable stays separate. */
export function RatioBar({ title, met, notMet, notEvaluable }: RatioBarProps): ReactNode {
  const denominator = met + notMet;
  return (
    <figure className="lb-chart">
      <figcaption className="lb-chart-title">{title}</figcaption>
      <div
        className="lb-stack"
        role="img"
        aria-label={`${title}: ${met} of ${denominator} met, ${notEvaluable} not evaluable`}
      >
        {denominator > 0 ? (
          <>
            <span className="lb-stack-seg" data-series="available" style={{ flexGrow: met }} />
            <span className="lb-stack-seg" data-series="held" style={{ flexGrow: notMet }} />
          </>
        ) : (
          <span className="lb-stack-seg" data-series="unknown" style={{ flexGrow: 1 }} />
        )}
      </div>
    </figure>
  );
}

export interface RangeBarProps {
  title: string;
  p50: number | null;
  p90: number | null;
  actual: number | null;
  format: (n: number) => string;
}

/** Places an actual value against the P50 and P90 estimates on one axis. Unknown values are listed, not drawn. */
export function RangeBar({ title, p50, p90, actual, format }: RangeBarProps): ReactNode {
  const known = [p50, p90, actual].filter((n): n is number => n !== null);
  const max = known.length > 0 ? Math.max(...known, 1) : 1;
  const pos = (n: number) => `${Math.min(100, Math.max(0, (n / max) * 100))}%`;
  const marks: ReadonlyArray<readonly [string, number | null, string]> = [
    ["P50", p50, "estimate_p50"],
    ["P90", p90, "estimate_p90"],
    ["Actual", actual, "actual"],
  ];
  return (
    <figure className="lb-chart">
      <figcaption className="lb-chart-title">{title}</figcaption>
      <div className="lb-range" aria-hidden="true">
        {marks.map(([name, v, kind]) =>
          v === null ? null : <span key={name} className="lb-range-mark" data-kind={kind} style={{ left: pos(v) }} />,
        )}
      </div>
      <ul className="lb-legend">
        {marks.map(([name, v]) => (
          <li key={name}>
            {name}: {v === null ? "unknown" : format(v)}
          </li>
        ))}
      </ul>
    </figure>
  );
}
