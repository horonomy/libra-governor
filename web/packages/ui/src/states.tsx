import type { ReactNode } from "react";

interface StateProps {
  title: string;
  children?: ReactNode;
  action?: ReactNode;
}

function Box({ kind, role, title, children, action }: StateProps & { kind: string; role?: "status" | "alert" }) {
  return (
    <section className="lb-state" data-kind={kind} role={role} aria-live={role === "alert" ? "assertive" : "polite"}>
      <h2 className="lb-state-title">{title}</h2>
      {children ? <div className="lb-state-body">{children}</div> : null}
      {action ? <div className="lb-state-action">{action}</div> : null}
    </section>
  );
}

/** Nothing has been recorded yet. Not an error and not zero. */
export const EmptyState = (p: StateProps): ReactNode => <Box kind="empty" role="status" {...p} />;

export function LoadingState({ label = "Loading" }: { label?: string }): ReactNode {
  return (
    <div className="lb-state" data-kind="loading" role="status" aria-busy="true">
      <span className="lb-spinner" aria-hidden="true" />
      <span>{label}…</span>
    </div>
  );
}

/** The request or response failed. */
export const ErrorState = (p: StateProps): ReactNode => <Box kind="error" role="alert" {...p} />;

/** The source could not be read; `reason` says why. */
export const UnavailableState = (p: StateProps): ReactNode => <Box kind="unavailable" role="alert" {...p} />;

/** Data is present but past its freshness limit. The data stays visible below. */
export function StaleBanner({ reason, children }: { reason?: string | null; children?: ReactNode }): ReactNode {
  return (
    <div className="lb-banner" data-kind="stale" role="status">
      <strong>Stale.</strong> {reason ?? "This data is past its freshness limit."}
      {children}
    </div>
  );
}

/** Marks fixture data so it can never be mistaken for a real installation. */
export function SyntheticBanner(): ReactNode {
  return (
    <div className="lb-banner" data-kind="synthetic" role="note">
      <strong>SYNTHETIC DATA.</strong> These numbers are fixtures, not a real installation.
    </div>
  );
}
