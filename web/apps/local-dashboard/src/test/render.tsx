import { render } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { AppRoutes } from "../App";
import { SYNTHETIC_TOKEN } from "../mocks/fixtures";
import { captureTokenFromFragment } from "../auth/token";

/** Renders the app at a route with a token present (set through the real fragment path). */
export function renderApp(route: string, opts: { token?: boolean } = {}) {
  if (opts.token !== false) {
    window.location.hash = `#t=${SYNTHETIC_TOKEN}`;
    captureTokenFromFragment();
  }
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[route]}>
        <AppRoutes />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}
