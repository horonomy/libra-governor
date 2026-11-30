import { screen, waitFor, within } from "@testing-library/react";
import { axe } from "vitest-axe";
import * as matchers from "vitest-axe/matchers";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { setScenario } from "../mocks/handlers";
import { renderApp } from "../test/render";
import { SYNC_RECORD_FIELDS } from "./sync/syncFields";

expect.extend(matchers);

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
    await waitFor(() => expect(screen.queryByRole("status", { name: "" , busy: true })).toBeNull());
    await screen.findByRole("heading", { level: 1 });
    await waitFor(() => expect(container.querySelector('[data-kind="loading"]')).toBeNull());
    expect(ownText(container)).not.toMatch(/\bbill(ed|ing|s)?\b/i);
  });

  it.each(ROUTES)("%s has no axe violations", async (route) => {
    const { container } = renderApp(route);
    await waitFor(() => expect(container.querySelector('[data-kind="loading"]')).toBeNull());
    await screen.findByRole("heading", { level: 1 });
    expect(await axe(container)).toHaveNoViolations();
  });
});

describe("Budget", () => {
  it("shows cap, settled, held, available with basis, a cooperative label and freshness", async () => {
    renderApp("/budget");
    const amounts = await screen.findByRole("region", { name: "Amounts" });
    for (const label of ["Monthly cap", "Settled", "Held", "Available"]) expect(within(amounts).getByText(label)).toBeInTheDocument();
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
    expect(within(est).getByText("Estimate P90 at admission")).toBeInTheDocument();
    expect(within(est).getByText("$27.50")).toBeInTheDocument();
    const gj3 = screen.getByRole("region", { name: /GJ3 facts/ });
    expect(within(gj3).getByText("Unclassified overrun")).toBeInTheDocument();
    expect(within(gj3).getByText("not evaluable")).toBeInTheDocument();
  });

  it("task detail says admission, replan and receipt detail is not provided", async () => {
    renderApp("/tasks/task-synthetic-0001");
    expect(await screen.findByText(/are not part of the libra.local-dashboard.v1 task view/)).toBeInTheDocument();
  });

  it("a missing task is an error, not an empty page", async () => {
    renderApp("/tasks/nope");
    expect(await screen.findByText("Request failed")).toBeInTheDocument();
  });
});

describe("Metrics", () => {
  it("shows numerators and denominators and always lists the unclassified bucket", async () => {
    renderApp("/metrics");
    expect(await screen.findByText("0 of 3 met")).toBeInTheDocument();
    expect(screen.getByText("2 of 3 met")).toBeInTheDocument();
    const overruns = screen.getByRole("region", { name: "Overruns" });
    expect(within(overruns).getByText("Unclassified overrun")).toBeInTheDocument();
    expect(within(overruns).getByText("1 of 3", { exact: false, selector: "dd" })).toBeTruthy();
    expect(within(overruns).getAllByText(/not evaluable/i).length).toBeGreaterThan(0);
    expect(screen.getByText(/1 task excluded as not evaluable/)).toBeInTheDocument();
  });

  it("a zero denominator reads as no evaluable tasks, never 0%", async () => {
    setScenario("empty");
    renderApp("/metrics");
    expect(await screen.findByText("No closed tasks yet")).toBeInTheDocument();
  });

  it("labels the definitions as v1 with unconfirmed wording", async () => {
    renderApp("/metrics");
    expect(await screen.findByText(/Definitions gj3-v1: wording is unconfirmed/)).toBeInTheDocument();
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

  it("the field list matches schemas/sync/0.1/task-record.schema.json", () => {
    const path = fileURLToPath(new URL("../../../../../schemas/sync/0.1/task-record.schema.json", import.meta.url));
    const schema = JSON.parse(readFileSync(path, "utf8")) as { properties: Record<string, unknown> };
    expect([...SYNC_RECORD_FIELDS].sort()).toEqual(Object.keys(schema.properties).sort());
  });
});
