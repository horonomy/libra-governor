import type { ReactNode } from "react";

export type CoverageFlagValue = "covered" | "not_covered" | "unknown";

const FLAG_TEXT: Record<CoverageFlagValue, string> = {
  covered: "covered",
  not_covered: "not covered",
  unknown: "unknown",
};

const FLAG_MARK: Record<CoverageFlagValue, string> = { covered: "✓", not_covered: "✗", unknown: "?" };

export interface CoverageProps {
  hooks: CoverageFlagValue;
  gateway: CoverageFlagValue;
  codex: CoverageFlagValue;
}

const SOURCES: ReadonlyArray<readonly [keyof CoverageProps, string]> = [
  ["hooks", "Hooks"],
  ["gateway", "Gateway"],
  ["codex", "Codex"],
];

/** Per-source coverage flags. Text always carries the meaning; the mark is decoration. */
export function Coverage(props: CoverageProps): ReactNode {
  return (
    <ul className="lb-coverage" aria-label="Spend coverage by source">
      {SOURCES.map(([key, name]) => {
        const flag = props[key];
        return (
          <li key={key} className="lb-chip" data-flag={flag}>
            <span aria-hidden="true">{FLAG_MARK[flag]}</span> {name}: {FLAG_TEXT[flag]}
          </li>
        );
      })}
    </ul>
  );
}
