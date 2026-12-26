import type { ReactNode } from "react";
import { Card, Fact, FactList, Pill, RatioBar } from "@libra/ui";
import { useMetrics } from "../../api/hooks";
import type { MetricsResponseT } from "../../api/schemas";
import { OVERRUN_LABEL } from "../../lib/labels";
import { ViewGate } from "../../layout/ViewGate";


/** Always shows numerator and denominator; a zero denominator reads "no evaluable tasks", never a percentage. */
function RatioCard({ title, id, r }: { title: string; id: string; r: { met: number; not_met: number; not_evaluable: number } }): ReactNode {
  const denominator = r.met + r.not_met;
  return (
    <Card title={title} id={id}>
      <p className="big">
        {denominator === 0 ? "No evaluable tasks" : `${r.met} of ${denominator} met`}
      </p>
      <RatioBar title={title} met={r.met} notMet={r.not_met} notEvaluable={r.not_evaluable} />
      <p className="muted">
        Denominator = met ({r.met}) + not met ({r.not_met}). {r.not_evaluable} task{r.not_evaluable === 1 ? "" : "s"} excluded as not evaluable.
      </p>
    </Card>
  );
}

function MetricsContent({ m }: { m: MetricsResponseT }): ReactNode {
  const o = m.overruns;
  const classes = ["rational", "avoidable", "unclassified"] as const;
  return (
    <>
      <p className="muted">
        These measures are provisional (version {m.definitions_version}); their definitions may still change. {m.tasks_counted} task
        {m.tasks_counted === 1 ? "" : "s"} counted. An overrun is a task that settled above its admission P90 estimate; the overrun class says why.
      </p>
      <RatioCard title="On budget" id="on-budget" r={m.on_budget} />
      <RatioCard title="Duration within P90 (timing only)" id="on-time" r={m.on_time} />
      <Card title="Overruns" id="overruns">
        <p className="big">
          {o.total} overrun{o.total === 1 ? "" : "s"} in total
        </p>
        <FactList>
          {classes.map((c) => (
            <Fact key={c} label={OVERRUN_LABEL[c].name}>
              {o[c]} of {o.total}
              <br />
              <span className="muted">{OVERRUN_LABEL[c].explain}</span>
            </Fact>
          ))}
          <Fact label={OVERRUN_LABEL.not_evaluable.name}>
            {o.not_evaluable}
            <br />
            <span className="muted">Reported separately and not part of the total above. {OVERRUN_LABEL.not_evaluable.explain}</span>
          </Fact>
        </FactList>
        <p className="muted">
          Outcomes only count when something other than the agent itself confirms them, so on a single-user install most overruns stay
          unclassified. A large unclassified share is the honest result, not a fault.
        </p>
      </Card>
      <Card title="Outcomes" id="outcomes">
        <FactList>
          <Fact label="Succeeded">{m.outcomes.succeeded}</Fact>
          <Fact label="Failed">{m.outcomes.failed}</Fact>
          <Fact label="Abandoned">{m.outcomes.abandoned}</Fact>
          <Fact label="Outcome not attested">{m.outcomes.unattested}</Fact>
        </FactList>
      </Card>
      <Card title="Source coverage (tasks)" id="coverage">
        <table className="plain">
          <thead>
            <tr>
              <th scope="col">Source</th>
              <th scope="col">Covered</th>
              <th scope="col">Not covered</th>
              <th scope="col">Unknown</th>
            </tr>
          </thead>
          <tbody>
            {(["hooks", "gateway", "codex"] as const).map((k) => (
              <tr key={k}>
                <th scope="row">{k[0].toUpperCase() + k.slice(1)}</th>
                <td>{m.coverage[k].covered}</td>
                <td>{m.coverage[k].not_covered}</td>
                <td>{m.coverage[k].unknown}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </Card>
      <Card title="Delivery gaps" id="gap">
        {m.sync_gap_count > 0 ? (
          <p>
            <Pill tone="warn">unknown coverage</Pill> {m.sync_gap_count} record{m.sync_gap_count === 1 ? " was" : "s were"} dropped before delivery to the team
            endpoint. Those tasks are unknown upstream, not zero.
          </p>
        ) : (
          <p>No delivery gaps reported.</p>
        )}
      </Card>
    </>
  );
}

export function MetricsScreen(): ReactNode {
  const query = useMetrics();
  return (
    <>
      <h1>Metrics</h1>
      <ViewGate query={query} empty={{ title: "No closed tasks yet", body: "Metrics need at least one closed task." }}>
        {(m) => <MetricsContent m={m} />}
      </ViewGate>
    </>
  );
}
