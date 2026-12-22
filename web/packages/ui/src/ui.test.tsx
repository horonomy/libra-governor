import { render, screen } from "@testing-library/react";
import { axe } from "vitest-axe";
import { describe, expect, it } from "vitest";
import {
  BasisBadge,
  Coverage,
  EmptyState,
  ErrorState,
  GUARANTEE_TABLE,
  GuaranteeLabel,
  LONG_PILL_CHARS,
  LoadingState,
  Meter,
  Pill,
  Money,
  RangeBar,
  StackedBar,
  StaleBanner,
  UnavailableState,
  formatAmount,
  guaranteeInfo,
  guaranteeSlugFromStatus,
  type GuaranteeSlug,
} from "./index";

describe("Money", () => {
  it("renders list-price-equivalent USD with its basis and never calls it a bill", () => {
    const { container } = render(
      <Money amount={{ value: 12840, unit: "usd_cents", basis: "list_price_equivalent_usd", source: "ledger" }} />,
    );
    expect(container).toHaveTextContent("$128.40");
    expect(container).toHaveTextContent("list-price equivalent");
    expect(container.textContent).not.toMatch(/\bbill/i);
  });

  it("renders null as the word unknown, never 0", () => {
    const { container } = render(<Money amount={{ value: null, unit: "usd_cents", basis: "unknown", source: "unknown" }} />);
    expect(container).toHaveTextContent("unknown");
    expect(container.textContent).not.toMatch(/\$0|\b0\b/);
  });

  it("renders unknown even if a value is present under an unknown basis", () => {
    expect(formatAmount({ value: 5, unit: "usd_cents", basis: "unknown" })).toBe("unknown");
  });

  it("treats an unrecognised basis such as provider_billed as unknown", () => {
    expect(formatAmount({ value: 500, unit: "usd_cents", basis: "provider_billed" })).toBe("unknown");
    render(<BasisBadge basis="provider_billed" />);
    expect(screen.getByText("unknown")).toBeInTheDocument();
  });

  it("formats tokens", () => {
    expect(formatAmount({ value: 12000, unit: "tokens", basis: "tokens" })).toBe("12,000 tokens");
  });

  it("keeps a real zero as $0.00", () => {
    expect(formatAmount({ value: 0, unit: "usd_cents", basis: "reservation_hold" })).toBe("$0.00");
  });
});

describe("guarantee table", () => {
  const slugs = Object.keys(GUARANTEE_TABLE) as GuaranteeSlug[];

  it("uses hard-cap wording only for the gateway slug, with both qualifiers", () => {
    for (const slug of slugs) {
      const text = `${GUARANTEE_TABLE[slug].label} ${GUARANTEE_TABLE[slug].detail}`;
      if (slug === "gateway_reserved_modelled_worst_case") {
        expect(text).toMatch(/hard cap/i);
        expect(text).toMatch(/modelled worst case/i);
        expect(text).toMatch(/gateway-routed/i);
      } else {
        expect(text, slug).not.toMatch(/hard cap/i);
      }
    }
  });

  it("maps status strings 1:1 and anything else to unknown", () => {
    expect(guaranteeSlugFromStatus("admission-bounded-cooperative")).toBe("admission_bounded_cooperative");
    expect(guaranteeSlugFromStatus("admission-bounded (cooperative)")).toBe("admission_bounded_cooperative");
    expect(guaranteeSlugFromStatus("gateway-reserved-modelled-worst-case")).toBe("gateway_reserved_modelled_worst_case");
    expect(guaranteeSlugFromStatus("admission-bounded-cooperative-authority-reserved")).toBe(
      "admission_bounded_cooperative_authority_reserved",
    );
    expect(guaranteeSlugFromStatus("hard-cap")).toBe("unknown");
    expect(guaranteeSlugFromStatus(null)).toBe("unknown");
  });

  it("renders an unrecognised slug as unknown, not as a stronger label", () => {
    expect(guaranteeInfo("hard_cap").label).toBe(GUARANTEE_TABLE.unknown.label);
    render(<GuaranteeLabel slug="something_new" />);
    expect(screen.getByText("Guarantee unknown")).toBeInTheDocument();
  });

  it("shows the reported string verbatim as passthrough", () => {
    render(<GuaranteeLabel slug="admission_bounded_cooperative" reported="admission-bounded-cooperative" />);
    expect(screen.getByText("admission-bounded-cooperative")).toHaveAttribute("data-passthrough");
  });
});

describe("RangeBar", () => {
  const marks = [
    { key: "p50", name: "P50", kind: "estimate_p50" as const, value: 900, text: "$9.00" },
    { key: "p90", name: "P90", kind: "estimate_p90" as const, value: 1500, text: "$15.00" },
    { key: "s", name: "Settled", kind: "actual" as const, value: null, text: "unknown" },
  ];

  it("keeps P50 and P90 visible when settled is unknown, and says unknown", () => {
    const { container } = render(<RangeBar title="r" axis marks={marks} />);
    expect(container).toHaveTextContent("P50: $9.00");
    expect(container).toHaveTextContent("P90: $15.00");
    expect(container).toHaveTextContent("Settled: unknown");
    expect(container.querySelectorAll(".lb-range-mark")).toHaveLength(2);
  });

  it("draws no axis when the units differ and lists each value in its own format", () => {
    const { container } = render(
      <RangeBar title="r" axis={false} marks={[marks[0], { key: "s", name: "Settled", kind: "actual", value: 4000, text: "4,000 tokens" }]} />,
    );
    expect(container.querySelector(".lb-range")).toBeNull();
    expect(container).toHaveTextContent("Settled: 4,000 tokens");
    expect(container).toHaveTextContent("different units");
  });
});

describe("accessibility (axe)", () => {
  it("has no violations across the primitives", async () => {
    const { container } = render(
      <main>
        <h1>Primitives</h1>
        <Money amount={{ value: 100, unit: "usd_cents", basis: "estimate_p90", source: "estimator" }} showSource />
        <GuaranteeLabel slug="gateway_reserved_modelled_worst_case" reported="gateway-reserved-modelled-worst-case" />
        <Coverage hooks="covered" gateway="not_covered" codex="unknown" />
        <Meter label="Used" percent={40} />
        <Meter label="Unknown share" percent={null} />
        <StackedBar
          title="Split"
          segments={[
            { key: "a", label: "Settled", value: 3, series: "settled", display: "$3.00" },
            { key: "b", label: "Held", value: null, series: "unknown", display: "unknown" },
          ]}
        />
        <RangeBar
          title="Range"
          axis
          marks={[
            { key: "p50", name: "P50", kind: "estimate_p50", value: 100, text: "$1.00" },
            { key: "p90", name: "P90", kind: "estimate_p90", value: 200, text: "$2.00" },
            { key: "s", name: "Settled", kind: "actual", value: null, text: "unknown" },
          ]}
        />
        <EmptyState title="Nothing yet">Body</EmptyState>
        <ErrorState title="Failed">Body</ErrorState>
        <UnavailableState title="Unavailable">Why</UnavailableState>
        <LoadingState />
        <StaleBanner reason="old" />
      </main>,
    );
    expect((await axe(container)).violations).toEqual([]);
  });
});

describe("Pill", () => {
  it("keeps a short label on the single-line pill", () => {
    render(<Pill tone="ok">stable</Pill>);
    expect(screen.getByText("stable")).not.toHaveAttribute("data-wrap");
  });

  it("marks a long text label as wrappable and keeps its full text", () => {
    const text = "escalated at the replan budget (inferred from the budget; approval is not recorded)";
    render(<Pill tone="warn">{text}</Pill>);
    const pill = screen.getByText(text);
    expect(text.length).toBeGreaterThan(LONG_PILL_CHARS);
    expect(pill).toHaveAttribute("data-wrap", "long");
    expect(pill.textContent).toBe(text);
  });

  it("treats a label of exactly the threshold length as short", () => {
    render(<Pill tone="neutral">{"y".repeat(LONG_PILL_CHARS)}</Pill>);
    expect(screen.getByText("y".repeat(LONG_PILL_CHARS))).not.toHaveAttribute("data-wrap");
  });
});
