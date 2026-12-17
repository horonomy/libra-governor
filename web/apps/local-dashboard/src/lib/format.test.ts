import { describe, expect, it } from "vitest";
import { formatDuration } from "./format";
import { OVERRUN_LABEL } from "./labels";

describe("formatDuration", () => {
  it("never shows a sub-second value as a millisecond measurement", () => {
    expect(formatDuration(0)).toBe("< 1 s");
    expect(formatDuration(999)).toBe("< 1 s");
  });

  it("renders whole seconds, minutes and hours", () => {
    expect(formatDuration(1000)).toBe("1 s");
    expect(formatDuration(250_000)).toBe("4 min 10 s");
    expect(formatDuration(3_660_000)).toBe("1 h 1 min");
  });

  it("keeps an unknown duration unknown", () => {
    expect(formatDuration(null)).toBe("unknown");
    expect(formatDuration(undefined)).toBe("unknown");
  });
});

describe("avoidable overrun wording", () => {
  it("states that this version records only failure or abandonment as evidence", () => {
    const text = OVERRUN_LABEL.avoidable.explain;
    expect(text).toMatch(/failed or abandoned/);
    expect(text).toMatch(/never set/);
  });
});
