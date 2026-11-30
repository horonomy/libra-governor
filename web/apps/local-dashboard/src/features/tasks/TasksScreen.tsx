import { useState, type ReactNode } from "react";
import { Link } from "react-router";
import { EmptyState, ErrorState, LoadingState, Money, Pill, StaleBanner, UnavailableState } from "@libra/ui";
import { useTasks } from "../../api/hooks";
import { ApiError } from "../../api/client";
import { formatDuration, formatTime } from "../../lib/format";
import { OUTCOME_LABEL } from "../../lib/labels";

const FILTERS = ["all", "succeeded", "failed", "abandoned", "unattested"] as const;

export function OutcomePill({ outcome }: { outcome: string }): ReactNode {
  const tone = outcome === "succeeded" ? "ok" : outcome === "failed" ? "danger" : outcome === "abandoned" ? "warn" : "neutral";
  return <Pill tone={tone}>{OUTCOME_LABEL[outcome] ?? "Outcome unknown"}</Pill>;
}

export function TasksScreen(): ReactNode {
  const [filter, setFilter] = useState<(typeof FILTERS)[number]>("all");
  const query = useTasks(filter === "all" ? undefined : filter);

  let body: ReactNode;
  if (query.isPending) body = <LoadingState />;
  else if (query.isError) {
    const unauthorized = query.error instanceof ApiError && query.error.kind === "unauthorized";
    body = (
      <ErrorState title={unauthorized ? "Dashboard token missing or rejected" : "Could not load tasks"}>
        {unauthorized ? "Open the exact URL printed by libra-governor dashboard." : "The server response could not be used."}
      </ErrorState>
    );
  } else {
    const pages = query.data.pages;
    const first = pages[0];
    const tasks = pages.flatMap((p) => p.tasks);
    if (first.view_state === "unavailable") {
      body = (
        <UnavailableState title="Unavailable">
          <span data-passthrough>{first.reason}</span>
        </UnavailableState>
      );
    } else if (first.view_state === "empty" || tasks.length === 0) {
      body = (
        <EmptyState title={filter === "all" ? "No tasks recorded yet" : "No tasks with this outcome"}>
          Tasks appear here after Libra admits and closes work on this machine.
        </EmptyState>
      );
    } else {
      body = (
        <>
          {first.view_state === "stale" ? <StaleBanner reason={first.reason} /> : null}
          <table className="tasks-table">
            <caption className="sr-only">Tasks, newest first</caption>
            <thead>
              <tr>
                <th scope="col">Task</th>
                <th scope="col">Started</th>
                <th scope="col">Outcome</th>
                <th scope="col">Settled</th>
                <th scope="col">Admission P90</th>
                <th scope="col">Duration</th>
              </tr>
            </thead>
            <tbody>
              {tasks.map((t) => (
                <tr key={t.task_id}>
                  <td data-label="Task">
                    <Link to={`/tasks/${encodeURIComponent(t.task_id)}`}>{t.task_id}</Link>
                    {t.state === "open" ? <> <Pill tone="info">open</Pill></> : null}
                  </td>
                  <td data-label="Started">{formatTime(t.started_at)}</td>
                  <td data-label="Outcome">
                    <OutcomePill outcome={t.outcome_class} />
                  </td>
                  <td data-label="Settled">
                    <Money amount={t.settled} />
                  </td>
                  <td data-label="Admission P90">
                    <Money amount={t.admission_p90} />
                  </td>
                  <td data-label="Duration">{formatDuration(t.duration_ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {query.hasNextPage ? (
            <button type="button" className="btn" onClick={() => void query.fetchNextPage()} disabled={query.isFetchingNextPage}>
              {query.isFetchingNextPage ? "Loading…" : "Load more"}
            </button>
          ) : null}
        </>
      );
    }
  }

  return (
    <>
      <h1>Tasks</h1>
      <label className="field">
        Outcome
        <select value={filter} onChange={(e) => setFilter(e.target.value as (typeof FILTERS)[number])}>
          {FILTERS.map((f) => (
            <option key={f} value={f}>
              {f === "all" ? "All outcomes" : OUTCOME_LABEL[f]}
            </option>
          ))}
        </select>
      </label>
      {body}
    </>
  );
}
