import type { ReactNode } from "react";
import { Card, EmptyState, Fact, FactList, GuaranteeLabel, Money, Pill, StackedBar, guaranteeSlugFromStatus, formatAmount } from "@libra/ui";
import { useBudget } from "../../api/hooks";
import type { AmountT, BudgetResponseT } from "../../api/schemas";
import { describeFreshness, formatDuration, formatTime } from "../../lib/format";
import { ViewGate } from "../../layout/ViewGate";


const UNKNOWN_AMOUNT: AmountT = { value: null, unit: "usd_cents", basis: "unknown", source: "unknown" };

function seg(key: string, label: string, series: "settled" | "held" | "available", a: AmountT) {
  return { key, label, series: a.value === null ? ("unknown" as const) : series, value: a.value, display: formatAmount(a) };
}

function BudgetContent({ data }: { data: BudgetResponseT }): ReactNode {
  const status = data.status;
  if (!status) return null;

  if (status.state === "not_configured") {
    return (
      <EmptyState title="No shared budget configured">
        <p>Libra is not applying a monthly limit on this machine.</p>
        {status.how_to_enable ? <p data-passthrough>{status.how_to_enable}</p> : null}
      </EmptyState>
    );
  }

  const amounts = data.amounts;
  const cap = amounts?.monthly_cap ?? UNKNOWN_AMOUNT;
  const settled = amounts?.settled ?? UNKNOWN_AMOUNT;
  const held = amounts?.held ?? UNKNOWN_AMOUNT;
  const remaining = amounts?.remaining ?? UNKNOWN_AMOUNT;
  const overrun = status.amounts_usd_cents?.overrun === true;
  const fresh = describeFreshness(data.ledger_freshness);
  const slug = guaranteeSlugFromStatus(data.guarantee?.label ?? status.guarantee);
  const period = status.period;
  const periodText = period?.label ?? "unknown";

  return (
    <>
      {status.state === "daemon_unreachable" ? (
        <EmptyState title="Daemon not reachable">
          <p>
            The Libra daemon is not running, so live posture is unavailable. Amounts below, if any, come from configuration only.
          </p>
          {status.daemon_reason ? <p data-passthrough>{status.daemon_reason}</p> : null}
        </EmptyState>
      ) : null}
      <Card title="This period" id="period">
        <FactList>
          <Fact label="Period">{periodText}</Fact>
          {period?.start_utc ? <Fact label="Starts">{formatTime(period.start_utc)}</Fact> : null}
          {period?.end_utc ? <Fact label="Ends">{formatTime(period.end_utc)}</Fact> : null}
          <Fact label="Ledger freshness">
            <Pill tone={fresh.tone}>{fresh.text}</Pill>
          </Fact>
        </FactList>
      </Card>
      <Card title="Amounts" id="amounts">
        <FactList>
          <Fact label="Monthly budget (cooperative limit)">
            <Money amount={cap} />
          </Fact>
          <Fact label="Settled">
            <Money amount={settled} />
          </Fact>
          <Fact label="Held">
            <Money amount={held} />
          </Fact>
          <Fact label="Available">
            <Money amount={remaining} />
            {overrun ? (
              <>
                {" "}
                <Pill tone="danger">over the budget (advisory)</Pill>
              </>
            ) : null}
          </Fact>
        </FactList>
        <StackedBar
          title="Settled, held and available"
          segments={[
            seg("settled", "Settled", "settled", settled),
            seg("held", "Held", "held", held),
            seg("available", "Available", "available", remaining),
          ]}
        />
        {status.usd_meaning ? (
          <p className="meaning">
            What these dollars mean: <span data-passthrough>{status.usd_meaning}</span>
          </p>
        ) : null}
      </Card>
      <Card title="Guarantee" id="guarantee">
        <GuaranteeLabel slug={slug} reported={data.guarantee?.label ?? status.guarantee} />
        {data.guarantee?.pricing_version ? (
          <p>
            Pricing version: <code data-passthrough>{data.guarantee.pricing_version}</code>
          </p>
        ) : null}
      </Card>
      <Card title="Coverage" id="coverage">
        {status.not_covered && status.not_covered.length > 0 ? (
          <>
            <p>Not covered by this budget:</p>
            <ul>
              {status.not_covered.map((item) => (
                <li key={item} data-passthrough>
                  {item}
                </li>
              ))}
            </ul>
          </>
        ) : (
          <p>The server did not list any uncovered spend. Coverage beyond what Libra routes or hooks is not established.</p>
        )}
        <p className="muted">Live posture updated {formatDuration(data.live_cache_age_ms)} ago.</p>
      </Card>
    </>
  );
}

export function BudgetScreen(): ReactNode {
  const query = useBudget();
  return (
    <>
      <h1>Budget</h1>
      <ViewGate
        query={query}
        empty={{
          title: "No shared budget to show",
          body: "Either no shared budget is configured on this machine, or no activity has been recorded in this period.",
        }}
      >
        {(data) => <BudgetContent data={data} />}
      </ViewGate>
    </>
  );
}
