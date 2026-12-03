import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { server } from "../test/setup";
import { apiGet, ApiError } from "./client";
import { Amount, BudgetResponse, MetaResponse } from "./schemas";
import { SYNTHETIC_TOKEN } from "../mocks/fixtures";
import { captureTokenFromFragment, getToken, resetTokenForTests } from "../auth/token";

describe("token handling (ADR-0028 D2)", () => {
  it("moves #t= into sessionStorage and strips it from the address bar", () => {
    window.history.replaceState(null, "", `/#t=${SYNTHETIC_TOKEN}`);
    expect(captureTokenFromFragment()).toBe(true);
    expect(window.location.hash).toBe("");
    expect(window.sessionStorage.getItem("libra.dashboard.token")).toBe(SYNTHETIC_TOKEN);
    expect(getToken()).toBe(SYNTHETIC_TOKEN);
  });

  it("reports false and keeps nothing when there is no fragment token", () => {
    resetTokenForTests();
    window.history.replaceState(null, "", "/#/tasks");
    expect(captureTokenFromFragment()).toBe(false);
    expect(getToken()).toBeNull();
  });

  it("sends Authorization: Bearer and never puts the token in the URL", async () => {
    window.history.replaceState(null, "", `/#t=${SYNTHETIC_TOKEN}`);
    captureTokenFromFragment();
    let seen: { auth: string | null; url: string } | undefined;
    server.use(
      http.get("*/api/v1/meta", ({ request }) => {
        seen = { auth: request.headers.get("authorization"), url: request.url };
        return HttpResponse.json({
          view_state: "ok",
          generated_at: "2026-11-30T09:00:00Z",
          contract: "libra.local-dashboard.v1",
          product_version: "x",
          read_only: true,
          features: { budget: true, tasks: true, metrics: true, sync_status: true },
        });
      }),
    );
    await apiGet("/api/v1/meta", MetaResponse);
    expect(seen?.auth).toBe(`Bearer ${SYNTHETIC_TOKEN}`);
    expect(seen?.url).not.toContain(SYNTHETIC_TOKEN);
  });

  it("does not call the server without a token", async () => {
    resetTokenForTests();
    await expect(apiGet("/api/v1/meta", MetaResponse)).rejects.toMatchObject({ kind: "unauthorized" });
  });
});

describe("fetch boundary", () => {
  it("rejects a provider_billed basis at parse time", () => {
    const bad = { value: 100, unit: "usd_cents", basis: "provider_billed", source: "ledger" };
    expect(Amount.safeParse(bad).success).toBe(false);
  });

  it("turns a contract-violating response into a parse error", async () => {
    window.history.replaceState(null, "", `/#t=${SYNTHETIC_TOKEN}`);
    captureTokenFromFragment();
    server.use(http.get("*/api/v1/budget", () => HttpResponse.json({ view_state: "ok" })));
    await expect(apiGet("/api/v1/budget", BudgetResponse)).rejects.toBeInstanceOf(ApiError);
    await expect(apiGet("/api/v1/budget", BudgetResponse)).rejects.toMatchObject({ kind: "parse" });
  });

  it("requires a reason for stale and unavailable views", () => {
    const base = { generated_at: "2026-11-30T09:00:00Z", contract: "libra.local-dashboard.v1", product_version: "x", read_only: true, features: { budget: true, tasks: true, metrics: true, sync_status: true } };
    expect(MetaResponse.safeParse({ ...base, view_state: "stale" }).success).toBe(false);
    expect(MetaResponse.safeParse({ ...base, view_state: "stale", reason: "old" }).success).toBe(true);
    expect(MetaResponse.safeParse({ ...base, view_state: "unavailable", reason: null }).success).toBe(false);
  });

  it("maps 401 to unauthorized", async () => {
    window.history.replaceState(null, "", `/#t=${SYNTHETIC_TOKEN}`);
    captureTokenFromFragment();
    server.use(http.get("*/api/v1/meta", () => HttpResponse.json({ error: "unauthorized", message: "no" }, { status: 401 })));
    await expect(apiGet("/api/v1/meta", MetaResponse)).rejects.toMatchObject({ kind: "unauthorized", status: 401 });
  });
});
