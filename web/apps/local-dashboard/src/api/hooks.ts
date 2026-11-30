import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { apiGet, ApiError } from "./client";
import {
  BudgetResponse,
  MetaResponse,
  MetricsResponse,
  SyncResponse,
  TaskListResponse,
  TaskResponse,
} from "./schemas";

const REFRESH_MS = 10_000;

/** Retry once, and only when the failure can fix itself: a network error or a 5xx. 401, 404 and contract violations never do. */
function retry(failureCount: number, error: unknown): boolean {
  if (!(error instanceof ApiError)) return false;
  const transient = error.kind === "network" || (error.kind === "http" && (error.status ?? 0) >= 500);
  return transient && failureCount < 1;
}

export const useMeta = () =>
  useQuery({ queryKey: ["meta"], queryFn: ({ signal }) => apiGet("/api/v1/meta", MetaResponse, { signal }), retry });

export const useBudget = () =>
  useQuery({
    queryKey: ["budget"],
    queryFn: ({ signal }) => apiGet("/api/v1/budget", BudgetResponse, { signal }),
    refetchInterval: REFRESH_MS,
    retry,
  });

export const useTasks = (outcomeClass: string | undefined) =>
  useInfiniteQuery({
    queryKey: ["tasks", outcomeClass ?? "all"],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ signal, pageParam }) =>
      apiGet("/api/v1/tasks", TaskListResponse, {
        signal,
        params: { limit: 50, cursor: pageParam, outcome_class: outcomeClass },
      }),
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    retry,
  });

export const useTask = (id: string) =>
  useQuery({
    queryKey: ["task", id],
    queryFn: ({ signal }) => apiGet(`/api/v1/tasks/${encodeURIComponent(id)}`, TaskResponse, { signal }),
    retry,
  });

export const useMetrics = () =>
  useQuery({
    queryKey: ["metrics"],
    queryFn: ({ signal }) => apiGet("/api/v1/metrics", MetricsResponse, { signal }),
    refetchInterval: REFRESH_MS,
    retry,
  });

export const useSync = () =>
  useQuery({
    queryKey: ["sync"],
    queryFn: ({ signal }) => apiGet("/api/v1/sync", SyncResponse, { signal }),
    refetchInterval: REFRESH_MS,
    retry,
  });
