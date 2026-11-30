import type { ReactNode } from "react";
import { EmptyState, ErrorState, LoadingState, StaleBanner, UnavailableState } from "@libra/ui";
import { ApiError } from "../api/client";

interface ViewLike {
  view_state: "ok" | "empty" | "stale" | "unavailable";
  reason?: string | null;
}

export interface ViewGateProps<T extends ViewLike> {
  query: { data: T | undefined; error: unknown; isPending: boolean; isError: boolean };
  /** Shown when the view reports `empty`. */
  empty: { title: string; body: ReactNode };
  children: (data: T) => ReactNode;
}

export function errorText(error: unknown): { title: string; body: string } {
  if (error instanceof ApiError) {
    if (error.kind === "unauthorized")
      return {
        title: "Dashboard token missing or rejected",
        body: "Open the exact URL printed by libra-governor dashboard. The token is in the part after #t= and is valid for one run.",
      };
    if (error.kind === "parse") return { title: "Unexpected response", body: error.message };
    if (error.kind === "network") return { title: "Dashboard server unreachable", body: error.message };
    return { title: "Request failed", body: error.message };
  }
  return { title: "Request failed", body: "An unexpected error occurred." };
}

/**
 * Renders each view_state distinctly (ADR-0028): empty and unavailable never
 * look like data, stale keeps the data visible under a labelled banner.
 */
export function ViewGate<T extends ViewLike>({ query, empty, children }: ViewGateProps<T>): ReactNode {
  if (query.isPending) return <LoadingState />;
  if (query.isError || !query.data) {
    const e = errorText(query.error);
    return <ErrorState title={e.title}>{e.body}</ErrorState>;
  }
  const data = query.data;
  if (data.view_state === "unavailable")
    return (
      <UnavailableState title="Unavailable">
        <span data-passthrough>{data.reason}</span>
      </UnavailableState>
    );
  if (data.view_state === "empty") return <EmptyState title={empty.title}>{empty.body}</EmptyState>;
  return (
    <>
      {data.view_state === "stale" ? <StaleBanner reason={data.reason} /> : null}
      {children(data)}
    </>
  );
}
