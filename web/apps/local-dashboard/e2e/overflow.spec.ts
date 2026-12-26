import { expect, test, type Page } from "@playwright/test";
import { mockApi } from "./helpers";
import { SYNTHETIC_TOKEN } from "../src/mocks/fixtures";

/**
 * Real layout checks (not axe, which does not see overflow): at every project viewport and colour scheme,
 * nothing may widen the document and every pill, link, button and select must sit inside the viewport.
 * Regression for the 557px-wide task page at 390px caused by a long single-line pill.
 */
const ESCALATED = "escalated at the replan budget (inferred from the budget; approval is not recorded)";
const TASKS = [1, 2, 3, 4, 5].map((n) => `/tasks/task-synthetic-${String(n).padStart(4, "0")}`);
const ROUTES = ["/budget", "/tasks", "/metrics", "/sync", ...TASKS];

interface Metrics {
  docScroll: number;
  bodyScroll: number;
  inner: number;
  outside: string[];
  clipped: string[];
}

async function measure(page: Page): Promise<Metrics> {
  return page.evaluate(() => {
    const inner = window.innerWidth;
    const outside: string[] = [];
    const clipped: string[] = [];
    const sel = ".lb-pill, .lb-chip, .lb-badge, nav a, main a, select, button:not(.skip), h1, h2, .lb-card";
    document.querySelectorAll<HTMLElement>(sel).forEach((el) => {
      const r = el.getBoundingClientRect();
      const label = `${el.tagName.toLowerCase()}.${el.className}:${(el.textContent ?? "").trim().slice(0, 40)}`;
      if (r.width > 0 && (r.right > inner + 0.5 || r.left < -0.5)) outside.push(`${label} [${Math.round(r.left)}..${Math.round(r.right)}]`);
      if (el.classList.contains("lb-pill") && el.scrollWidth > el.clientWidth + 1) clipped.push(label);
      const card = el.closest<HTMLElement>(".lb-card");
      if (card && el !== card && r.width > 0 && r.right > card.getBoundingClientRect().right + 0.5) outside.push(`${label} past its card`);
    });
    return { docScroll: document.documentElement.scrollWidth, bodyScroll: document.body.scrollWidth, inner, outside, clipped };
  });
}

function expectFits(m: Metrics, where: string): void {
  expect(m.docScroll, `${where}: document scrollWidth`).toBeLessThanOrEqual(m.inner);
  expect(m.bodyScroll, `${where}: body scrollWidth`).toBeLessThanOrEqual(m.inner);
  expect(m.outside, `${where}: elements outside the viewport or their card`).toEqual([]);
  expect(m.clipped, `${where}: pills whose text is clipped`).toEqual([]);
}

test.beforeEach(async ({ page }) => {
  await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { name: "Budget" })).toBeVisible();
});

for (const route of ROUTES) {
  test(`no horizontal overflow: ${route}`, async ({ page }) => {
    await page.evaluate((r) => (window.location.hash = `#${r}`), route);
    await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
    await expect(page.locator('[data-kind="loading"]')).toHaveCount(0);
    expectFits(await measure(page), route);
  });
}

test("escalated replan label: full text kept, wraps inside its pill, page does not widen", async ({ page }, info) => {
  await page.evaluate((r) => (window.location.hash = `#${r}`), TASKS[0]);
  const pill = page.locator(".lb-pill", { hasText: "escalated at the replan budget" });
  await expect(pill).toBeVisible();
  expect(((await pill.textContent()) ?? "").trim()).toBe(ESCALATED);
  expect(await pill.getAttribute("data-wrap")).toBe("long");
  expect(await pill.evaluate((el) => getComputedStyle(el).whiteSpace)).toBe("normal");
  expectFits(await measure(page), "escalated pill");
  // Kept under test-results/ for a human look at the wrapped pill; not a baseline comparison.
  await page.screenshot({ path: info.outputPath("escalated.png"), fullPage: true });
});

test("short pills keep the single-line rendering", async ({ page }) => {
  await page.evaluate((r) => (window.location.hash = `#${r}`), "/tasks");
  const pill = page.locator(".lb-pill").first();
  await expect(pill).toBeVisible();
  expect(await pill.getAttribute("data-wrap")).toBeNull();
  expect(await pill.evaluate((el) => getComputedStyle(el).whiteSpace)).toBe("nowrap");
});

// CSS stress: the rule must hold for any long label, including text with no break opportunity.
const STRESS = [
  "a long label with many ordinary words that keeps going well past one line of any phone sized card width " + ESCALATED,
  "x".repeat(160),
  "approval/required/for/resource/time/and/tool/calls/over/the/replan/budget/with/no/spaces/at/all/anywhere/in/it",
];
STRESS.forEach((label, i) => {
  test(`long label stress ${i + 1}: wraps, stays inside its card, text intact`, async ({ page }) => {
    await page.evaluate((r) => (window.location.hash = `#${r}`), TASKS[0]);
    await expect(page.locator(".lb-pill", { hasText: "escalated at the replan budget" })).toBeVisible();
    // Re-target by a marker attribute: the original text selector stops matching once the label is replaced.
    await page.locator(".lb-pill", { hasText: "escalated at the replan budget" }).evaluate((el, text) => {
      el.setAttribute("data-stress", "1");
      el.setAttribute("data-wrap", "long");
      el.textContent = text;
    }, label);
    const pill = page.locator("[data-stress]");
    expect(((await pill.textContent()) ?? "").trim()).toBe(label);
    expectFits(await measure(page), `stress ${i + 1}`);
  });
});
