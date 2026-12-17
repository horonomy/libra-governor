import { render, screen } from "@testing-library/react";
import { axe } from "vitest-axe";
import { describe, expect, it } from "vitest";
import {
  ADMISSION_WORDING,
  AdmissionSection,
  NOT_REPORTED,
  REPLAN_WORDING,
  ReplanSection,
  type AdmissionBlock,
  type ReplanBlock,
} from "./index";

const FORBIDDEN = [/\bbill/i, /hard cap/i, /blocked/i, /approved/i, /granted/i];

function expectHonest(text: string): void {
  for (const re of FORBIDDEN) expect(text).not.toMatch(re);
}

describe("ReplanSection", () => {
  const block: ReplanBlock = {
    count: 2,
    by_trigger: { possible_tool_loop: 1, tool_call_count_exceeded: 0, manual: 1 },
    final_state: "replanned",
  };

  it("states that the count is not a timeline and lists triggers", () => {
    const { container } = render(<ReplanSection replan={block} />);
    expect(screen.getByTestId("replan-count")).toHaveTextContent("2");
    expect(container).toHaveTextContent("count of automatic replans (not a timeline)");
    expect(container).toHaveTextContent("Possible tool loop: 1");
    expect(container).toHaveTextContent("Tool call count exceeded: 0");
    expect(container).toHaveTextContent("Manual: 1");
    expect(container).toHaveTextContent("replanned");
    expect(REPLAN_WORDING.countNote).toBe("count of automatic replans (not a timeline)");
    expectHonest(container.textContent ?? "");
  });

  it("renders a known zero as 0", () => {
    render(
      <ReplanSection
        replan={{ count: 0, by_trigger: { possible_tool_loop: 0, tool_call_count_exceeded: 0, manual: 0 }, final_state: "stable" }}
      />,
    );
    expect(screen.getByTestId("replan-count")).toHaveTextContent(/^0$/);
  });

  it.each([undefined, null])("says not reported by this Governor version for a missing block (%s), never 0", (missing) => {
    const { container } = render(<ReplanSection replan={missing} />);
    expect(container).toHaveTextContent(NOT_REPORTED);
    expect(NOT_REPORTED).toBe("not reported by this Governor version");
    expect(container.textContent).not.toMatch(/\b0\b/);
  });

  it("renders an unknown block as unknown, never 0", () => {
    const { container } = render(<ReplanSection replan={{ count: null, by_trigger: null, final_state: "unknown" }} />);
    expect(screen.getByTestId("replan-count")).toHaveTextContent(/^unknown$/);
    expect(container.textContent).not.toMatch(/\b0\b/);
    expect(container).not.toHaveTextContent(NOT_REPORTED);
  });

  it("treats an unrecognised final state or malformed count as unknown", () => {
    const bad = { count: -1, by_trigger: null, final_state: "something_new" } as unknown as ReplanBlock;
    const { container } = render(<ReplanSection replan={bad} />);
    expect(screen.getByTestId("replan-count")).toHaveTextContent(/^unknown$/);
    expect(container).toHaveTextContent("unknown");
  });

  it("marks escalation as inferred", () => {
    const { container } = render(<ReplanSection replan={{ ...block, final_state: "escalated_awaiting_approval" }} />);
    expect(container).toHaveTextContent("inferred from the budget; approval is not recorded");
  });
});

describe("AdmissionSection", () => {
  const base: AdmissionBlock = { verdict: "admit", approval_kinds: [], deny_kinds: [] };

  it("admit shows the verdict and the cooperative note, with no hard cap or blocking language", () => {
    const { container } = render(<AdmissionSection admission={base} />);
    expect(container).toHaveTextContent("admit");
    expect(container).toHaveTextContent(ADMISSION_WORDING.cooperativeNote);
    expect(container).toHaveTextContent("initial plan");
    expectHonest(container.textContent ?? "");
  });

  it("approval_required says the approval decision is not recorded and never implies it was given", () => {
    const { container } = render(
      <AdmissionSection admission={{ verdict: "approval_required", approval_kinds: ["resource", "time"], deny_kinds: [] }} />,
    );
    expect(container).toHaveTextContent("approval decision: not recorded");
    expect(container).toHaveTextContent("approval required");
    expect(container).toHaveTextContent("resource");
    expect(container).toHaveTextContent("time");
    expectHonest(container.textContent ?? "");
  });

  it("deny says the task ran despite a cooperative deny and lists closed reasons", () => {
    const { container } = render(
      <AdmissionSection
        admission={{ verdict: "deny", approval_kinds: [], deny_kinds: ["confidence_below_threshold", "external_policy_rejected"] }}
      />,
    );
    expect(container).toHaveTextContent("ran despite a cooperative deny");
    expect(container).toHaveTextContent("confidence below threshold");
    expect(container).toHaveTextContent("external policy rejected");
    expectHonest(container.textContent ?? "");
  });

  it("not_evaluated and unknown stay distinct and never read as admit", () => {
    const { container, rerender } = render(<AdmissionSection admission={{ ...base, verdict: "not_evaluated" }} />);
    expect(container).toHaveTextContent("not evaluated");
    rerender(<AdmissionSection admission={{ ...base, verdict: "unknown" }} />);
    expect(container).toHaveTextContent("unknown");
    expect(container).not.toHaveTextContent("admit");
    rerender(<AdmissionSection admission={{ ...base, verdict: "something_new" as AdmissionBlock["verdict"] }} />);
    expect(container).toHaveTextContent("unknown");
  });

  it.each([undefined, null])("says not reported by this Governor version for a missing block (%s)", (missing) => {
    const { container } = render(<AdmissionSection admission={missing} />);
    expect(container).toHaveTextContent(NOT_REPORTED);
  });
});

describe("cooperative deny wording", () => {
  it("never calls a ceiling 'hard' on a deny card", () => {
    const { container } = render(
      <AdmissionSection
        admission={{
          verdict: "deny",
          approval_kinds: [],
          deny_kinds: ["resource_exceeds_hard_ceiling", "time_exceeds_hard_ceiling", "resource_exceeds_turn_ceiling"],
        }}
      />,
    );
    expect(container.textContent ?? "").not.toMatch(/\bhard\b/i);
    expect(container).toHaveTextContent("above the configured ceiling (advisory)");
  });
});

describe("accessibility (axe)", () => {
  // One document per case: a page renders each section once, and two sections with the
  // same accessible name in one document trip axe's landmark-unique rule.
  it("has no violations with data", async () => {
    const { container } = render(
      <main>
        <h1>Task</h1>
        <ReplanSection replan={{ count: 1, by_trigger: { possible_tool_loop: 1, tool_call_count_exceeded: 0, manual: 0 }, final_state: "replanned" }} />
        <AdmissionSection admission={{ verdict: "deny", approval_kinds: [], deny_kinds: ["time_exceeds_hard_ceiling"] }} />
      </main>,
    );
    expect((await axe(container)).violations).toEqual([]);
  });

  it("has no violations when the Governor version did not report", async () => {
    const { container } = render(
      <main>
        <h1>Task</h1>
        <ReplanSection replan={null} />
        <AdmissionSection admission={undefined} />
      </main>,
    );
    expect((await axe(container)).violations).toEqual([]);
  });
});
