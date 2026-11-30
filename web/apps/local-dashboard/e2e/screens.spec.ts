import { expect, test } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";
import { mockApi } from "./helpers";
import { SYNTHETIC_TOKEN, type Scenario } from "../src/mocks/fixtures";

interface Shot {
  name: string;
  scenario: Scenario;
  route: string;
  ready: string;
}

const SHOTS: Shot[] = [
  { name: "budget", scenario: "ok", route: "/budget", ready: "Amounts" },
  { name: "budget-gateway", scenario: "gateway", route: "/budget", ready: "Guarantee" },
  { name: "budget-unconfigured", scenario: "unconfigured", route: "/budget", ready: "No shared budget configured" },
  { name: "budget-stale", scenario: "stale", route: "/budget", ready: "Amounts" },
  { name: "budget-unavailable", scenario: "unavailable", route: "/budget", ready: "Unavailable" },
  { name: "tasks", scenario: "ok", route: "/tasks", ready: "Tasks" },
  { name: "task-detail", scenario: "ok", route: "/tasks/task-synthetic-0003", ready: "Estimate versus actual" },
  { name: "metrics", scenario: "ok", route: "/metrics", ready: "On budget" },
  { name: "sync", scenario: "ok", route: "/sync", ready: "What would leave this machine" },
];

for (const s of SHOTS) {
  test(`${s.name}: renders, labelled SYNTHETIC, accessible, matches baseline`, async ({ page }, info) => {
    // Dark scheme is covered for the budget and metrics screens only.
    test.skip(info.project.name.endsWith("-dark") && !["budget", "metrics"].includes(s.name), "dark: budget and metrics only");
    await mockApi(page, s.scenario);
    await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
    await page.evaluate((r) => (window.location.hash = `#${r}`), s.route);
    await expect(page.getByText(s.ready, { exact: false }).first()).toBeVisible();
    await expect(page.getByText("SYNTHETIC DATA.")).toBeVisible();
    // No horizontal page scroll at any viewport.
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    const results = await new AxeBuilder({ page }).analyze();
    expect(results.violations).toEqual([]);
    await expect(page).toHaveScreenshot(`${s.name}.png`, { fullPage: true });
  });
}
