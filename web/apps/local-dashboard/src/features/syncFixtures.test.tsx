/**
 * HORO-3140 LG03-T01: the real `/api/v1/sync` documents the Rust dashboard model produces for each
 * sync state (written by `sync_fixtures_match_the_real_document_for_every_sync_state` in
 * crates/cli/src/dashboard_model.rs) must parse with the real zod schema and render the Sync page.
 */
import { screen } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { SyncResponse, SyncState } from "../api/schemas";
import { renderApp } from "../test/render";
import { server } from "../test/setup";

const DIR = resolve(import.meta.dirname, "../api/fixtures/sync");
const files = readdirSync(DIR).filter((f) => f.endsWith(".json")).sort();
const load = (file: string): Record<string, unknown> => JSON.parse(readFileSync(resolve(DIR, file), "utf8"));

describe("Rust-generated sync fixtures", () => {
  it("cover exactly the sync states the contract lists", () => {
    expect(files.map((f) => f.replace(/\.json$/, "")).sort()).toEqual([...SyncState.options].sort());
  });

  it.each(files)("%s parses with the real zod schema and names its own state", (file) => {
    const doc = load(file);
    const parsed = SyncResponse.safeParse(doc);
    expect(parsed.success, parsed.success ? "" : JSON.stringify(parsed.error.issues)).toBe(true);
    expect(doc.sync_state).toBe(file.replace(/\.json$/, ""));
  });

  it.each(files)("%s renders the Sync page, with its pause reason when there is one", async (file) => {
    const doc = load(file);
    server.use(http.get("*/api/v1/sync", () => HttpResponse.json(doc)));
    renderApp("/sync");
    expect(await screen.findByText("Records waiting to send")).toBeInTheDocument();
    expect(screen.queryByText("Unexpected response")).not.toBeInTheDocument();
    if (typeof doc.pause_reason === "string") {
      expect(screen.getByText(doc.pause_reason.replaceAll("_", " "))).toBeInTheDocument();
    }
  });
});
