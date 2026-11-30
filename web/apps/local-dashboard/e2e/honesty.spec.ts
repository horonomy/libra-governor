import { expect, test } from "@playwright/test";
import { mockApi } from "./helpers";
import { SYNTHETIC_TOKEN } from "../src/mocks/fixtures";

test("token: stripped from the address bar, kept in sessionStorage, sent as Bearer, never in a URL", async ({ page }) => {
  const seen = await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { name: "Budget" })).toBeVisible();
  expect(page.url()).not.toContain(SYNTHETIC_TOKEN);
  expect(page.url()).not.toContain("t=");
  expect(await page.evaluate(() => window.sessionStorage.getItem("libra.dashboard.token"))).toBe(SYNTHETIC_TOKEN);
  expect(seen.auth.length).toBeGreaterThan(0);
  for (const a of seen.auth) expect(a).toBe(`Bearer ${SYNTHETIC_TOKEN}`);
  for (const u of seen.urls) expect(u).not.toContain(SYNTHETIC_TOKEN);
});

test("no token: explains how to open the dashboard and makes no API call", async ({ page }) => {
  const seen = await mockApi(page);
  await page.goto("/");
  await expect(page.getByText("Dashboard token missing or rejected")).toBeVisible();
  expect(seen.urls).toEqual([]);
});

test("honesty: never says bill, shows unknown not zero, qualified wording, unclassified bucket", async ({ page }) => {
  await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { name: "Budget" })).toBeVisible();
  for (const route of ["/budget", "/tasks", "/tasks/task-synthetic-0002", "/metrics", "/sync"]) {
    await page.evaluate((r) => (window.location.hash = `#${r}`), route);
    await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
    await expect(page.locator('[data-kind="loading"]')).toHaveCount(0);
    const text = await page.evaluate(() => {
      const clone = document.body.cloneNode(true) as HTMLElement;
      clone.querySelectorAll("[data-passthrough]").forEach((n) => n.remove());
      return clone.textContent ?? "";
    });
    expect(text, route).not.toMatch(/\bbill(ed|ing|s)?\b/i);
    expect(text, route).not.toMatch(/hard cap/i);
  }
  await page.evaluate(() => (window.location.hash = "#/tasks/task-synthetic-0002"));
  await expect(page.getByRole("region", { name: "Estimate versus actual" }).getByText("unknown").first()).toBeVisible();
  await page.evaluate(() => (window.location.hash = "#/metrics"));
  await expect(page.getByText("Unclassified overrun")).toBeVisible();
});

test("responsive: on a phone the task table collapses to labelled cards", async ({ page }, info) => {
  test.skip(info.project.name !== "phone", "phone only");
  await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await page.evaluate(() => (window.location.hash = "#/tasks"));
  const cell = page.locator('td[data-label="Started"]').first();
  await expect(cell).toBeVisible();
  expect(await page.evaluate(() => getComputedStyle(document.querySelector("td")!).display)).toBe("flex");
});

test("skip link keeps the page and moves focus to main", async ({ page }) => {
  await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { level: 1, name: "Budget" })).toBeVisible();
  const skip = page.getByRole("button", { name: "Skip to content" });
  await skip.focus();
  await expect(skip).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("heading", { level: 1, name: "Budget" })).toBeVisible();
  await expect(page.getByText("Page not found")).toHaveCount(0);
  expect(await page.evaluate(() => document.activeElement?.id)).toBe("main");
});

test("route change moves focus to the heading and sets the title", async ({ page }) => {
  await mockApi(page);
  await page.goto(`/#t=${SYNTHETIC_TOKEN}`);
  await expect(page.getByRole("heading", { level: 1, name: "Budget" })).toBeVisible();
  await page.getByRole("link", { name: "Metrics" }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Metrics" })).toBeFocused();
  await expect(page).toHaveTitle("Metrics · Libra Governor");
});
