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

/** Status pill; meaning is always in the text, colour only reinforces it. */
export function Pill({
  tone,
  children,
}: {
  tone: "ok" | "warn" | "danger" | "info" | "neutral";
  children: ReactNode;
}): ReactNode {
  return (
    <span className="lb-pill" data-tone={tone}>
      {children}
    </span>
  );
}
