import { render, screen } from "@testing-library/react";
import { axe } from "vitest-axe";
import * as matchers from "vitest-axe/matchers";
import { describe, expect, it } from "vitest";
import {
  BasisBadge,
  Coverage,
  EmptyState,
  ErrorState,
  GUARANTEE_TABLE,
  GuaranteeLabel,
  LoadingState,
  Meter,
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

expect.extend(matchers);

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
        <RangeBar title="Range" p50={100} p90={200} actual={null} format={(n) => `$${n / 100}`} />
        <EmptyState title="Nothing yet">Body</EmptyState>
        <ErrorState title="Failed">Body</ErrorState>
        <UnavailableState title="Unavailable">Why</UnavailableState>
        <LoadingState />
        <StaleBanner reason="old" />
      </main>,
    );
    expect(await axe(container)).toHaveNoViolations();
  });
});
