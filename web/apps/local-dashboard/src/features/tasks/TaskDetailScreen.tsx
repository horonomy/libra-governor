import type { ReactNode } from "react";
import { Link, useParams } from "react-router";
import { AdmissionSection, Card, Coverage, Fact, FactList, GuaranteeLabel, Money, Pill, RangeBar, ReplanSection, formatAmount, type RangeMark } from "@libra/ui";
import { useTask } from "../../api/hooks";
import type { AmountT, TaskT } from "../../api/schemas";
import { describeFreshness, formatDuration, formatTime, triState } from "../../lib/format";
import { OUTCOME_SOURCE_LABEL, OVERRUN_LABEL, PROVENANCE_LABEL } from "../../lib/labels";
import { ViewGate } from "../../layout/ViewGate";
import { OutcomePill } from "./TasksScreen";

function provenanceText(task: TaskT): string {
  const p = task.outcome_provenance;
  if (!p) return "not reported by this Governor version";
  const label = PROVENANCE_LABEL[p.state];
  return p.state === "attested" && p.source ? `${label}: ${OUTCOME_SOURCE_LABEL[p.source]}` : label;
}

function TaskContent({ task }: { task: TaskT }): ReactNode {
  const fresh = describeFreshness(task.ledger_freshness);
  const gj3 = task.gj3;
  const overrun = gj3 ? OVERRUN_LABEL[gj3.overrun_class] : undefined;
  const p50 = task.admission_p50;
  const amountMarks: ReadonlyArray<readonly [string, string, RangeMark["kind"], AmountT | undefined]> = [
    ["p50", "P50", "estimate_p50", p50],
    ["p90", "P90", "estimate_p90", task.admission_p90],
    ["settled", "Settled", "actual", task.settled],
  ];
  // Each mark is formatted from its own amount; one axis is drawn only when all known marks share a unit.
  const marks: RangeMark[] = amountMarks.map(([key, name, kind, a]) => ({
    key,
    name,
    kind,
    value: a?.value ?? null,
    text: a ? formatAmount(a) : "not reported",
  }));
  const knownUnits = new Set(amountMarks.filter(([, , , a]) => a && a.value !== null).map(([, , , a]) => a!.unit));
  const comparable = knownUnits.size <= 1;
  return (
    <>
      <Card title="Summary" id="summary">
        <FactList>
          <Fact label="State">{task.state === "open" ? "Open" : "Closed"}</Fact>
          <Fact label="Outcome">
            <OutcomePill outcome={task.outcome_class} />
          </Fact>
          <Fact label="Outcome source">{provenanceText(task)}</Fact>
          <Fact label="Started">{formatTime(task.started_at)}</Fact>
          <Fact label="Closed">{task.closed_at ? formatTime(task.closed_at) : task.state === "open" ? "still open" : "unknown"}</Fact>
          <Fact label="Duration">
            {formatDuration(task.duration_ms)}
            <p className="lb-note">recorded in whole seconds</p>
          </Fact>
          <Fact label="Ledger freshness">
            <Pill tone={fresh.tone}>{fresh.text}</Pill>
          </Fact>
        </FactList>
      </Card>
      <Card title="Estimate versus actual" id="estimate">
        <FactList>
          <Fact label="Estimate P50">{p50 ? <Money amount={p50} /> : "not reported"}</Fact>
          <Fact label="Estimate P90 at admission (9 in 10 similar tasks stay under it)">
            <Money amount={task.admission_p90} />
          </Fact>
          <Fact label="Settled (actual)">
            <Money amount={task.settled} />
          </Fact>
          <Fact label="Held">
            <Money amount={task.held} />
          </Fact>
        </FactList>
        <RangeBar title="P50, P90 and settled" marks={marks} axis={comparable} />
      </Card>
      <Card title="GJ3 facts (definitions gj3-v1)" id="gj3">
        {gj3 ? (
          <FactList>
            <Fact label="On budget">{triState(gj3.on_budget, "Yes: settled within the admission P90", "No: settled above the admission P90")}</Fact>
            <Fact label="Duration vs P90 (timing only)">{triState(gj3.on_time, "Within the P90 duration", "Slower than the P90 duration")}</Fact>
            <Fact label="Overrun class">
              <strong>{overrun?.name ?? "unknown"}</strong>
              <br />
              <span className="muted">{overrun?.explain}</span>
            </Fact>
          </FactList>
        ) : (
          <p>No GJ3 facts reported for this task. They are unknown, not zero.</p>
        )}
        <p className="muted">These measures are provisional (version gj3-v1); their definitions may still change. The overrun class says why a task went over its estimate.</p>
      </Card>
      <Card title="Guarantee and coverage" id="guarantee">
        <GuaranteeLabel slug={task.guarantee} />
        <Coverage hooks={task.coverage.hooks} gateway={task.coverage.gateway} codex={task.coverage.codex} />
      </Card>
      <ReplanSection replan={task.replan} />
      <AdmissionSection admission={task.admission} />
      <p className="muted">Receipt detail is not part of the libra.local-dashboard.v1 task view, so this page does not show it.</p>
    </>
  );
}

export function TaskDetailScreen(): ReactNode {
  const { id = "" } = useParams();
  const query = useTask(id);
  return (
    <>
      <p>
        <Link to="/tasks">Back to tasks</Link>
      </p>
      <h1>Task {id}</h1>
      <ViewGate query={query} empty={{ title: "Nothing recorded for this task", body: "The ledger has no data for this task yet." }}>
        {(data) => <TaskContent task={data.task} />}
      </ViewGate>
    </>
  );
}
