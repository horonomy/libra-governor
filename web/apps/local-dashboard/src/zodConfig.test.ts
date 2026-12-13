import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { z } from "zod";
import "./api/schemas";

describe("zod runs without eval (the served CSP forbids it)", () => {
  it("is jitless once the schemas module is loaded, whatever imported it first", () => {
    expect(z.config().jitless).toBe(true);
  });

  it("is imported structurally by the schemas module and first by main.tsx", () => {
    const schemas = readFileSync(join(import.meta.dirname, "api/schemas.ts"), "utf8");
    expect(schemas).toContain('import "../zodConfig";');
    const main = readFileSync(join(import.meta.dirname, "main.tsx"), "utf8");
    expect(main.trimStart().startsWith('import "./zodConfig";')).toBe(true);
  });
});
