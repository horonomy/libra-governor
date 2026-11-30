import { setupWorker } from "msw/browser";
import { handlers, setScenario } from "./handlers";
import type { Scenario } from "./fixtures";
import { SYNTHETIC_TOKEN } from "./fixtures";

/** Dev-only (`pnpm dev:mock`). Never imported by the production build. */
export async function startMocks(): Promise<void> {
  window.__LIBRA_SYNTHETIC__ = true;
  try {
    const wanted = window.localStorage.getItem("libra.mock.scenario");
    if (wanted) setScenario(wanted as Scenario);
    if (!window.sessionStorage.getItem("libra.dashboard.token")) window.sessionStorage.setItem("libra.dashboard.token", SYNTHETIC_TOKEN);
  } catch {
    // storage unavailable: defaults apply
  }
  await worker.start({ onUnhandledRequest: "bypass", serviceWorker: { url: "/mockServiceWorker.js" } });
}

const worker = setupWorker(...handlers);
