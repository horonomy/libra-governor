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

export interface RangeMark {
  key: string;
  name: string;
  kind: "estimate_p50" | "estimate_p90" | "actual";
  /** Numeric position on the shared axis; null when the amount is unknown. */
  value: number | null;
  /** Text formatted from the mark's OWN amount (unit and basis), e.g. "$9.00" or "unknown". */
  text: string;
}

export interface RangeBarProps {
  title: string;
  marks: RangeMark[];
  /** True only when every known mark has the same unit, so one axis is honest. Otherwise values are listed separately. */
  axis: boolean;
}

/**
 * Places marks on one axis when they are comparable; otherwise only lists them.
 * Unknown marks are listed as "unknown" and never drawn, and never hide the others.
 */
export function RangeBar({ title, marks, axis }: RangeBarProps): ReactNode {
  const known = marks.filter((m): m is RangeMark & { value: number } => m.value !== null);
  const max = known.length > 0 ? Math.max(...known.map((m) => m.value), 1) : 1;
  const pct = (n: number) => Math.min(100, Math.max(0, (n / max) * 100));
  return (
    <figure className="lb-chart">
      <figcaption className="lb-chart-title">{title}</figcaption>
      {axis && known.length > 0 ? (
        <div className="lb-range" aria-hidden="true">
          {marks.map((m, i) => {
            if (m.value === null) return null;
            const p = pct(m.value);
            return (
              <span key={m.key}>
                <span className="lb-range-mark" data-kind={m.kind} style={{ left: `${p}%` }} />
                <span
                  className="lb-range-label"
                  data-align={p > 80 ? "end" : p < 20 ? "start" : "mid"}
                  style={{ left: `${p}%`, top: `${1.5 + i * 1.1}rem` }}
                >
                  {m.name}
                </span>
              </span>
            );
          })}
        </div>
      ) : (
        <p className="lb-range-note">These values use different units, so they are listed rather than drawn on one axis.</p>
      )}
      <ul className="lb-legend">
        {marks.map((m) => (
          <li key={m.key}>
            <span className="lb-key" data-kind={m.kind} aria-hidden="true" /> {m.name}: {m.text}
          </li>
        ))}
      </ul>
    </figure>
  );
}
