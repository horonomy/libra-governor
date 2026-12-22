import type { ReactNode } from "react";

export function Card({ title, children, id }: { title: string; children: ReactNode; id?: string }): ReactNode {
  const headingId = id ? `${id}-h` : undefined;
  return (
    <section className="lb-card" aria-labelledby={headingId}>
      <h2 id={headingId} className="lb-card-title">
        {title}
      </h2>
      {children}
    </section>
  );
}

/** Label/value pair for definition lists; the value may be any node (Money, text). */
export function Fact({ label, children }: { label: string; children: ReactNode }): ReactNode {
  return (
    <div className="lb-fact">
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}

export function FactList({ children }: { children: ReactNode }): ReactNode {
  return <dl className="lb-facts">{children}</dl>;
}

/**
 * Labels longer than this may not fit one line on a phone-width card, so the pill is allowed to wrap.
 * Shorter labels keep the single-line pill. 32 characters is about 210px at the pill font size, which
 * fits the narrowest supported card (390px viewport) with room to spare.
 */
export const LONG_PILL_CHARS = 32;

/**
 * Status pill; meaning is always in the text, colour only reinforces it. A long text label wraps inside
 * the pill (full text kept, never truncated) instead of widening the page.
 */
export function Pill({
  tone,
  children,
}: {
  tone: "ok" | "warn" | "danger" | "info" | "neutral";
  children: ReactNode;
}): ReactNode {
  const long = typeof children === "string" && children.length > LONG_PILL_CHARS;
  return (
    <span className="lb-pill" data-tone={tone} data-wrap={long ? "long" : undefined}>
      {children}
    </span>
  );
}
