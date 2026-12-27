import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { axe } from "vitest-axe";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { setScenario } from "../mocks/handlers";
import { responseFor, TASKS } from "../mocks/fixtures";
import { server } from "../test/setup";
import { renderApp } from "../test/render";
import { SYNC_RECORD_FIELDS } from "./sync/syncFields";

/** Text of the page without passthrough strings (server-supplied wording is shown verbatim and may legitimately mention a provider bill). */
function ownText(container: HTMLElement): string {
  const clone = container.cloneNode(true) as HTMLElement;
  clone.querySelectorAll("[data-passthrough]").forEach((n) => n.remove());
  return clone.textContent ?? "";
}

const ROUTES = ["/budget", "/tasks", "/tasks/task-synthetic-0004", "/metrics", "/sync"];

describe("ADR-0028 honesty rules, every screen", () => {
  it.each(ROUTES)("%s never labels list-price USD as a bill", async (route) => {
    const { container } = renderApp(route);
    await screen.findByRole("heading", { level: 1 });
    await waitFor(() => expect(container.querySelector('[data-kind="loading"]')).toBeNull());
    expect(ownText(container)).not.toMatch(/\bbill(ed|ing|s)?\b/i);
  });

  it.each(ROUTES)("%s has no axe violations", async (route) => {
    const { container } = renderApp(route);
    await waitFor(() => expect(container.querySelector('[data-kind="loading"]')).toBeNull());
    await screen.findByRole("heading", { level: 1 });
    expect((await axe(container)).violations).toEqual([]);
  });
});

describe("Budget", () => {
  it("shows cap, settled, held, available with basis, a cooperative label and freshness", async () => {
    renderApp("/budget");
    const amounts = await screen.findByRole("region", { name: "Amounts" });
    for (const label of ["Monthly budget (cooperative limit)", "Settled", "Held", "Available"]) expect(within(amounts).getByText(label)).toBeInTheDocument();
    expect(within(amounts).getByText("$200.00")).toBeInTheDocument();
    expect(within(amounts).getByText("held, not spent")).toBeInTheDocument();
    const g = screen.getByRole("region", { name: "Guarantee" });
    expect(within(g).getByText("Admission-bounded (cooperative)")).toBeInTheDocument();
    expect(g.textContent).not.toMatch(/hard cap/i);
    expect(screen.getByText(/Fresh, last update 42 s ago/)).toBeInTheDocument();
    expect(screen.getByText("November 2026")).toBeInTheDocument();
  });

  it("uses hard-cap wording only with both qualifiers for the gateway label", async () => {
    setScenario("gateway");
    renderApp("/budget");
    const g = await screen.findByRole("region", { name: "Guarantee" });
    expect(g.textContent).toMatch(/hard cap/i);
    expect(g.textContent).toMatch(/modelled worst case/i);
    expect(g.textContent).toMatch(/gateway-routed/i);
  });

  it("renders an explicit unconfigured state", async () => {
    setScenario("unconfigured");
    renderApp("/budget");
    expect(await screen.findByText("No shared budget configured")).toBeInTheDocument();
  });

  it("labels a stale view and keeps its data", async () => {
    setScenario("stale");
    renderApp("/budget");
    expect(await screen.findByText(/Stale\./)).toBeInTheDocument();
    expect(screen.getByRole("region", { name: "Amounts" })).toBeInTheDocument();
  });

  it("labels an unavailable view and shows its reason", async () => {
    setScenario("unavailable");
    renderApp("/budget");
    expect(await screen.findByText("Unavailable")).toBeInTheDocument();
    expect(screen.getByText(/daemon is not running/)).toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Amounts" })).toBeNull();
  });

  it("explains a missing token instead of showing data", async () => {
    renderApp("/budget", { token: false });
    expect(await screen.findByText("Dashboard token missing or rejected")).toBeInTheDocument();
  });

  it("shows an unauthorized response from the server", async () => {
    setScenario("unauthorized");
    renderApp("/budget");
    expect(await screen.findByText("Dashboard token missing or rejected")).toBeInTheDocument();
  });
});

describe("Tasks", () => {
  it("lists tasks and shows an unknown settled amount as the word unknown, not zero", async () => {
    renderApp("/tasks");
    const row = (await screen.findByRole("link", { name: "task-synthetic-0002" })).closest("tr")!;
    const settled = within(row).getAllByText("unknown");
    expect(settled.length).toBeGreaterThan(0);
    expect(row.textContent).not.toMatch(/\$0\.00/);
  });

  it("shows unattested outcomes as not attested", async () => {
    renderApp("/tasks");
    expect((await screen.findAllByText("Outcome not attested")).length).toBeGreaterThan(0);
  });

  it("renders the empty state", async () => {
    setScenario("empty");
    renderApp("/tasks");
    expect(await screen.findByText("No tasks recorded yet")).toBeInTheDocument();
  });

  it("task detail shows estimate versus actual, GJ3 facts and the unclassified bucket", async () => {
    renderApp("/tasks/task-synthetic-0003");
    const est = await screen.findByRole("region", { name: "Estimate versus actual" });
    expect(within(est).getByText("Estimate P50")).toBeInTheDocument();
    expect(within(est).getByText(/Estimate P90 at admission/)).toBeInTheDocument();
    expect(within(est).getByText("$27.50")).toBeInTheDocument();
    const gj3 = screen.getByRole("region", { name: /GJ3 facts/ });
    expect(within(gj3).getByText("Unclassified overrun")).toBeInTheDocument();
    expect(within(gj3).getByText("not evaluable")).toBeInTheDocument();
  });

  it("task detail renders the shared replan and admission sections with the cooperative wording", async () => {
    renderApp("/tasks/task-synthetic-0001");
    const replan = await screen.findByRole("region", { name: "Automatic replans" });
    expect(within(replan).getByText("count of automatic replans (not a timeline)")).toBeInTheDocument();
    expect(within(replan).getByTestId("replan-count")).toHaveTextContent("3");
    const admission = screen.getByRole("region", { name: "Admission" });
    expect(within(admission).getByText("ran despite a cooperative deny")).toBeInTheDocument();
    expect(within(admission).getByText("Verdict of the task's initial plan only.")).toBeInTheDocument();
  });

  it("task detail shows an unreported replan count as unknown, never 0", async () => {
    renderApp("/tasks/task-synthetic-0002");
    const replan = await screen.findByRole("region", { name: "Automatic replans" });
    expect(within(replan).getByTestId("replan-count")).toHaveTextContent("unknown");
  });

  it("task detail says so when the Governor reports no replan or admission block", async () => {
    renderApp("/tasks/task-synthetic-0003");
    const replan = await screen.findByRole("region", { name: "Automatic replans" });
    expect(within(replan).getByText(/not reported by this Governor version/)).toBeInTheDocument();
    const admission = screen.getByRole("region", { name: "Admission" });
    expect(within(admission).getByText(/not reported by this Governor version/)).toBeInTheDocument();
  });

  it("task detail says where an attested outcome came from", async () => {
    renderApp("/tasks/task-synthetic-0004");
    const summary = await screen.findByRole("region", { name: "Summary" });
    expect(within(summary).getByText("Attested by an authoritative source: an outcome provider")).toBeInTheDocument();
  });

  it("task detail says attestations disagree and never presents a conflict as an outcome", async () => {
    renderApp("/tasks/task-synthetic-0003");
    const summary = await screen.findByRole("region", { name: "Summary" });
    expect(within(summary).getByText("Attestations disagree, so the outcome is shown as unknown")).toBeInTheDocument();
    expect(within(summary).getByText("Outcome not attested")).toBeInTheDocument();
  });

  it("task detail says an unattested outcome has no authoritative attestation", async () => {
    renderApp("/tasks/task-synthetic-0005");
    const summary = await screen.findByRole("region", { name: "Summary" });
    expect(within(summary).getByText("No authoritative attestation (unverified claims do not count)")).toBeInTheDocument();
  });

  it("a missing task is an error, not an empty page", async () => {
    renderApp("/tasks/nope");
    expect(await screen.findByText("Request failed")).toBeInTheDocument();
  });
});

describe("Timing wording (founder decision D-1: a duration-vs-P90 observation is timing, never an outcome or an on-time success)", () => {
  it("metrics labels the duration ratio as timing only and never says on time", async () => {
    const { container } = renderApp("/metrics");
    const card = await screen.findByRole("region", { name: "Duration within P90 (timing only)" });
    expect(card).toBeInTheDocument();
    expect(ownText(container)).not.toMatch(/\bon[- ]time\b/i);
  });

  it("task detail words the duration comparison as timing, not success", async () => {
    const { container } = renderApp("/tasks/task-synthetic-0004");
    await screen.findByText("Duration vs P90 (timing only)");
    const text = ownText(container);
    expect(text).not.toMatch(/\bon[- ]time\b/i);
    expect(text).not.toMatch(/Yes: within the P90 duration/);
    expect(text).toMatch(/Within the P90 duration/);
  });
});

describe("Metrics", () => {
  it("shows numerators and denominators and always lists the unclassified bucket", async () => {
    renderApp("/metrics");
    expect(await screen.findByText("0 of 3 met")).toBeInTheDocument();
    expect(screen.getByText("2 of 3 met")).toBeInTheDocument();
    const overruns = screen.getByRole("region", { name: "Overruns" });
    expect(within(overruns).getByText("Unclassified overrun")).toBeInTheDocument();
    expect(overruns.textContent).toMatch(/Unclassified overrun\s*1 of 3/);
    expect(within(overruns).getAllByText(/not evaluable/i).length).toBeGreaterThan(0);
    expect(screen.getAllByText(/1 task excluded as not evaluable/)).toHaveLength(2);
  });

  it("a zero denominator reads as no evaluable tasks, never 0%", async () => {
    setScenario("empty");
    renderApp("/metrics");
    expect(await screen.findByText("No closed tasks yet")).toBeInTheDocument();
  });

  it("labels the definitions as v1 with unconfirmed wording", async () => {
    renderApp("/metrics");
    expect(await screen.findByText(/provisional \(version gj3-v1\)/)).toBeInTheDocument();
  });
});

describe("Sync", () => {
  it("states that nothing leaves the machine when not enrolled", async () => {
    renderApp("/sync");
    expect(await screen.findByText("Not enrolled")).toBeInTheDocument();
    expect(screen.getByText(/Nothing is queued and nothing leaves this machine/)).toBeInTheDocument();
  });

  it("lists exactly the contract's record fields and what is never synced", async () => {
    renderApp("/sync");
    const list = await screen.findByRole("list", { name: "Synced record fields" });
    expect(within(list).getAllByRole("listitem")).toHaveLength(SYNC_RECORD_FIELDS.length);
    expect(screen.getByText("prompts")).toBeInTheDocument();
    expect(screen.getByText("libra-governor sync preview --json")).toBeInTheDocument();
  });

  it("shows pause reason, conflicts and gaps from the server", async () => {
    setScenario("stale");
    renderApp("/sync");
    expect(await screen.findByText("Paused: schema changed")).toBeInTheDocument();
    expect(screen.getByText(/integrity warning/)).toBeInTheDocument();
    expect(screen.getByText(/coverage unknown for these tasks/)).toBeInTheDocument();
  });

  it("the field list matches schemas/sync/0.2/task-record.schema.json", () => {
    const path = resolve(import.meta.dirname, "../../../../../schemas/sync/0.2/task-record.schema.json");
    const schema = JSON.parse(readFileSync(path, "utf8")) as { properties: Record<string, unknown> };
    expect([...SYNC_RECORD_FIELDS].sort()).toEqual(Object.keys(schema.properties).sort());
  });
});

describe("Layout and navigation", () => {
  it("skip link moves focus to main and does not change the route", async () => {
    renderApp("/budget");
    await screen.findByRole("heading", { level: 1, name: "Budget" });
    fireEvent.click(screen.getByRole("button", { name: "Skip to content" }));
    expect(document.activeElement).toBe(document.getElementById("main"));
    expect(screen.getByRole("heading", { level: 1, name: "Budget" })).toBeInTheDocument();
    expect(screen.queryByText("Page not found")).toBeNull();
  });

  it("moves focus to the page heading and sets the document title on route change", async () => {
    renderApp("/budget");
    await screen.findByRole("heading", { level: 1, name: "Budget" });
    expect(document.title).toBe("Budget · Libra Governor");
    fireEvent.click(screen.getByRole("link", { name: "Tasks" }));
    const h1 = await screen.findByRole("heading", { level: 1, name: "Tasks" });
    await waitFor(() => expect(document.activeElement).toBe(h1));
    expect(document.title).toBe("Tasks · Libra Governor");
  });

  it("does not show SYNTHETIC DATA unless the mock layer announced it", async () => {
    delete window.__LIBRA_SYNTHETIC__;
    const { unmount } = renderApp("/budget");
    await screen.findByRole("heading", { level: 1, name: "Budget" });
    expect(screen.queryByText(/SYNTHETIC DATA/)).toBeNull();
    unmount();
    window.__LIBRA_SYNTHETIC__ = true;
    try {
      renderApp("/budget");
      expect(await screen.findByText(/SYNTHETIC DATA/)).toBeInTheDocument();
    } finally {
      delete window.__LIBRA_SYNTHETIC__;
    }
  });
});

describe("Task detail range", () => {
  it("shows P50 and P90 when settled is unknown", async () => {
    renderApp("/tasks/task-synthetic-0002");
    const est = await screen.findByRole("region", { name: "Estimate versus actual" });
    expect(est.textContent).toContain("P50: $5.00");
    expect(est.textContent).toContain("P90: $8.00");
    expect(est.textContent).toContain("Settled: unknown");
  });

  it("lists values separately instead of one axis when units differ", async () => {
    const task = { ...TASKS[1], settled: { value: 4000, unit: "tokens", basis: "tokens", source: "hooks_transcript" } };
    server.use(
      http.get("*/api/v1/tasks/:id", () =>
        HttpResponse.json({ view_state: "ok", reason: null, generated_at: "2026-11-30T09:00:00Z", task }),
      ),
    );
    renderApp("/tasks/task-synthetic-0004");
    const est = await screen.findByRole("region", { name: "Estimate versus actual" });
    expect(est.textContent).toContain("different units");
    expect(est.textContent).toContain("Settled: 4,000 tokens");
    expect(est.textContent).toContain("P90: $19.00");
  });
});

describe("Sync optional counters", () => {
  it("renders absent counters as not reported, never 0", async () => {
    const full = responseFor("ok", "/api/v1/sync").body as Record<string, unknown>;
    const { batch_conflict: _b, record_conflict: _r, consecutive_failures: _c, dead_lettered: _d, ...rest } = full;
    void [_b, _r, _c, _d];
    server.use(http.get("*/api/v1/sync", () => HttpResponse.json(rest)));
    renderApp("/sync");
    await screen.findByText("Not enrolled");
    for (const label of ["Batch conflicts", "Record conflicts", "Consecutive failures"]) {
      const dd = screen.getByText(label).nextElementSibling;
      expect(dd).toHaveTextContent("not reported");
    }
    expect(screen.getByText(/Dead-lettered record counts: not reported/)).toBeInTheDocument();
  });
});

describe("Errors and bounds", () => {
  it("the task list shows the server's error text like other screens", async () => {
    setScenario("error");
    renderApp("/tasks");
    // A 5xx is retried once (1 s back-off) before the error view appears.
    expect(await screen.findByText("Request failed", {}, { timeout: 4000 })).toBeInTheDocument();
    expect(screen.getByText("Internal error.")).toBeInTheDocument();
  });

  it("an integer above 2**53-1 becomes the unexpected-response view, not a number", async () => {
    const ok = responseFor("ok", "/api/v1/budget").body as { amounts: Record<string, unknown> };
    const bad = { ...ok, amounts: { ...ok.amounts, settled: { value: 2 ** 53, unit: "usd_cents", basis: "list_price_equivalent_usd", source: "ledger" } } };
    server.use(http.get("*/api/v1/budget", () => HttpResponse.json(bad)));
    renderApp("/budget");
    expect(await screen.findByText("Unexpected response")).toBeInTheDocument();
  });

  it("a paused_delivery sync response parses and shows its pause reason (HORO-3140 LG03-T01)", async () => {
    const ok = responseFor("ok", "/api/v1/sync").body as Record<string, unknown>;
    const paused = { ...ok, sync_state: "paused_delivery", pause_reason: "batch_conflict", pause_detail: null };
    server.use(http.get("*/api/v1/sync", () => HttpResponse.json(paused)));
    renderApp("/sync");
    expect(await screen.findByText("Paused: delivery stopped")).toBeInTheDocument();
    expect(screen.getByText("batch conflict")).toBeInTheDocument();
    expect(screen.queryByText("Unexpected response")).not.toBeInTheDocument();
  });

  it("budget shows a plain-language update age", async () => {
    renderApp("/budget");
    expect(await screen.findByText("Live posture updated 2 s ago.")).toBeInTheDocument();
  });

  it("keeps internal jargon out of the page body", async () => {
    for (const route of ["/budget", "/tasks", "/tasks/task-synthetic-0004", "/metrics", "/sync"]) {
      const { container, unmount } = renderApp(route);
      await waitFor(() => expect(container.querySelector('[data-kind="loading"]')).toBeNull());
      await screen.findByRole("heading", { level: 1 });
      expect(ownText(container), route).not.toMatch(/founder|ADR-\d|\bD8\b/i);
      unmount();
    }
  });
});
