import type { ReactNode } from "react";
import { HashRouter, Navigate, Route, Routes } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { EmptyState } from "@libra/ui";
import { Layout } from "./layout/Layout";
import { BudgetScreen } from "./features/budget/BudgetScreen";
import { TasksScreen } from "./features/tasks/TasksScreen";
import { TaskDetailScreen } from "./features/tasks/TaskDetailScreen";
import { MetricsScreen } from "./features/metrics/MetricsScreen";
import { SyncScreen } from "./features/sync/SyncScreen";

export function makeQueryClient(): QueryClient {
  return new QueryClient({ defaultOptions: { queries: { staleTime: 2_000, refetchOnWindowFocus: false } } });
}

export function AppRoutes(): ReactNode {
  return (
    <Routes>
      <Route element={<Layout />}>
        <Route index element={<Navigate to="/budget" replace />} />
        <Route path="budget" element={<BudgetScreen />} />
        <Route path="tasks" element={<TasksScreen />} />
        <Route path="tasks/:id" element={<TaskDetailScreen />} />
        <Route path="metrics" element={<MetricsScreen />} />
        <Route path="sync" element={<SyncScreen />} />
        <Route path="*" element={<EmptyState title="Page not found">There is no such page in this dashboard.</EmptyState>} />
      </Route>
    </Routes>
  );
}

/**
 * HashRouter on purpose: the local server serves only `/`, `/index.html` and
 * `/assets/*` (OpenAPI), so a path-based route would 404 on reload. The token
 * fragment is consumed and stripped before this mounts (main.tsx).
 */
export function App({ client }: { client?: QueryClient }): ReactNode {
  const qc = client ?? makeQueryClient();
  return (
    <QueryClientProvider client={qc}>
      <HashRouter>
        <AppRoutes />
      </HashRouter>
    </QueryClientProvider>
  );
}
