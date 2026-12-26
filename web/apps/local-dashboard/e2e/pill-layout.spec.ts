import { expect, test } from "@playwright/test";
import { mockApi } from "./helpers";
import { responseFor, SYNTHETIC_TOKEN } from "../src/mocks/fixtures";

/**
 * Pill shape, measured in a real browser. A short status pill must be one compact line at every width and
 * scheme: as tall as one line of its own text plus padding and border, and no taller than it is wide. This
 * catches a pill that a flex or grid parent stretches to the height of its row (it renders as an oval on a
 * phone when the Task cell wraps onto two lines). Wrapped long pills are covered by overflow.spec.ts.
 */
const ROUTES = ["/budget", "/tasks", "/metrics", "/sync", ...[1, 2, 3, 4, 5].map((n) => `/tasks/task-synthetic-${String(n).padStart(4, "0")}`)];

interface PillShape {
  text: string;
  width: number;
  height: number;
  expected: number;
  nowrap: boolean;
}

// The synthetic ids are short and never wrap. Real ledger ids are 36-character UUIDs that wrap onto two lines
// in the 390px card, which is what stretched the open badge. Serve the list with UUID-shaped ids.
const UUID_ID = "5e170000-0000-4000-8000-5e170000000a";

test.beforeEach(async ({ page }) => {
  await mockApi(page);
  await page.route(
    (url) => url.pathname === "/api/v1/tasks",
    async (route) => {
      const r = responseFor("ok", "/api/v1/tasks", new URL(route.request().url()).search);
      const body = JSON.stringify(r.body).replaceAll("task-synthetic-0005", UUID_ID);
      await route.fulfill({ status: r.status, contentType: "application/json", body });
    },
  );
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { name: "Budget" })).toBeVisible();
});

async function shortPills(page: import("@playwright/test").Page): Promise<PillShape[]> {
  return page.evaluate(() =>
    Array.from(document.querySelectorAll<HTMLElement>(".lb-pill:not([data-wrap])")).map((el) => {
      const r = el.getBoundingClientRect();
      const cs = getComputedStyle(el);
      const lh = cs.lineHeight === "normal" ? parseFloat(cs.fontSize) * 1.2 : parseFloat(cs.lineHeight);
      const extras = ["paddingTop", "paddingBottom", "borderTopWidth", "borderBottomWidth"].reduce((a, k) => a + parseFloat(cs[k as "paddingTop"]), 0);
      return { text: (el.textContent ?? "").trim(), width: r.width, height: r.height, expected: lh + extras, nowrap: cs.whiteSpace === "nowrap" };
    }),
  );
}

for (const route of ROUTES) {
  test(`short pills are single-line and compact: ${route}`, async ({ page }) => {
    await page.evaluate((r) => (window.location.hash = `#${r}`), route);
    await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
    await expect(page.locator('[data-kind="loading"]')).toHaveCount(0);
    const pills = await shortPills(page);
    if (route !== "/metrics") expect(pills.length, `${route}: expected at least one short pill`).toBeGreaterThan(0);
    for (const p of pills) {
      const where = `${route} pill "${p.text}" ${Math.round(p.width)}x${Math.round(p.height)}px, one line = ${p.expected.toFixed(1)}px`;
      expect(p.nowrap, where).toBe(true);
      expect(p.height, where).toBeLessThanOrEqual(p.expected + 1);
      expect(p.width, `${where}: taller than wide`).toBeGreaterThanOrEqual(p.height);
    }
  });
}

test("tasks list: the open badge beside a wrapped task id is a compact pill", async ({ page }) => {
  await page.evaluate((r) => (window.location.hash = `#${r}`), "/tasks");
  const open = page.locator(".lb-pill", { hasText: /^open$/ });
  await expect(open).toHaveCount(1);
  const outcome = page.locator("td[data-label=Outcome] .lb-pill").first();
  const [o, c] = await Promise.all([open.boundingBox(), outcome.boundingBox()]);
  expect(o && c, "both pills are laid out").toBeTruthy();
  expect(o!.height, `open ${Math.round(o!.width)}x${Math.round(o!.height)} vs outcome ${Math.round(c!.width)}x${Math.round(c!.height)}`).toBeLessThanOrEqual(c!.height + 1);
  expect(await open.textContent()).toBe("open");
});
