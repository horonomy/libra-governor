import type { Page } from "@playwright/test";
import { responseFor, SYNTHETIC_TOKEN, type Scenario } from "../src/mocks/fixtures";

export interface Seen {
  auth: (string | undefined)[];
  urls: string[];
}

/**
 * Serves the SYNTHETIC fixtures for /api/v1 from Playwright routes, so the
 * production preview bundle is tested unchanged (no MSW inside it).
 */
export async function mockApi(page: Page, scenario: Scenario = "ok"): Promise<Seen> {
  const seen: Seen = { auth: [], urls: [] };
  await page.addInitScript(() => {
    (window as unknown as { __LIBRA_SYNTHETIC__: boolean }).__LIBRA_SYNTHETIC__ = true;
  });
  await page.route("**/api/v1/**", async (route) => {
    const url = new URL(route.request().url());
    seen.auth.push(route.request().headers()["authorization"]);
    seen.urls.push(url.pathname + url.search);
    const r = responseFor(scenario, url.pathname, url.search);
    await route.fulfill({ status: r.status, contentType: "application/json", body: JSON.stringify(r.body) });
  });
  return seen;
}

export const openWithToken = (page: Page, hash = ""): Promise<unknown> =>
  page.goto(`/#t=${SYNTHETIC_TOKEN}`).then(() => (hash ? page.evaluate((h) => (window.location.hash = h), hash) : undefined));
