import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const css = readFileSync(fileURLToPath(new URL("./tokens.css", import.meta.url)), "utf8");

function vars(block: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const m of block.matchAll(/--(lb-[a-z0-9-]+):\s*(#[0-9a-fA-F]{6});/g)) out[m[1]] = m[2];
  return out;
}

const lightBlock = css.slice(css.indexOf(":root {"), css.indexOf("@media"));
const darkBlock = css.slice(css.indexOf(':root[data-theme="dark"]'));
const light = vars(lightBlock);
const dark = vars(darkBlock);

function lum(hex: string): number {
  const c = [1, 3, 5]
    .map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
    .map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
}
function ratio(a: string, b: string): number {
  const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p);
  return (x + 0.05) / (y + 0.05);
}

const TEXT_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ["lb-text", "lb-surface"],
  ["lb-text", "lb-surface-raised"],
  ["lb-text-muted", "lb-surface"],
  ["lb-text-muted", "lb-surface-raised"],
  ["lb-accent", "lb-surface-raised"],
  ["lb-accent", "lb-surface"],
  ["lb-accent-contrast", "lb-accent"],
  ["lb-ok", "lb-ok-bg"],
  ["lb-warn", "lb-warn-bg"],
  ["lb-danger", "lb-danger-bg"],
  ["lb-info", "lb-info-bg"],
  ["lb-neutral", "lb-neutral-bg"],
  ["lb-text-muted", "lb-neutral-bg"],
];

describe.each([
  ["light", light],
  ["dark", dark],
] as const)("%s theme contrast", (_name, t) => {
  it.each(TEXT_PAIRS)("%s on %s is at least 4.5:1", (fg, bg) => {
    expect(t[fg], `${fg} defined`).toBeDefined();
    expect(t[bg], `${bg} defined`).toBeDefined();
    expect(ratio(t[fg], t[bg])).toBeGreaterThanOrEqual(4.5);
  });
  it.each(["lb-border", "lb-series-settled", "lb-series-held", "lb-series-available", "lb-series-unknown"])(
    "%s is at least 3:1 against the surfaces (non-text)",
    (name) => {
      expect(ratio(t[name], t["lb-surface-raised"])).toBeGreaterThanOrEqual(3);
      expect(ratio(t[name], t["lb-surface"])).toBeGreaterThanOrEqual(3);
    },
  );
});

it("defines the same tokens in light and dark", () => {
  for (const k of Object.keys(dark)) expect(light[k], k).toBeDefined();
});
