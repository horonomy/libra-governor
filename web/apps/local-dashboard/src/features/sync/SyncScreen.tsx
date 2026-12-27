import type { ReactNode } from "react";
import { Card, Fact, FactList, Pill } from "@libra/ui";
import { useSync } from "../../api/hooks";
import type { SyncResponseT } from "../../api/schemas";
import { formatTime } from "../../lib/format";
import { ViewGate } from "../../layout/ViewGate";
import { NEVER_SYNCED, SYNC_RECORD_FIELDS } from "./syncFields";

const STATE_TEXT: Record<SyncResponseT["sync_state"], { label: string; tone: "ok" | "warn" | "neutral" | "info"; explain: string }> = {
  not_enrolled: { label: "Not enrolled", tone: "neutral", explain: "Sync is off. Nothing is queued and nothing leaves this machine." },
  enrolled_unapproved: { label: "Enrolled, not approved", tone: "info", explain: "An operator enrolled an endpoint but has not approved the field set. Nothing is queued or sent." },
  active: { label: "Active", tone: "ok", explain: "Tasks closed after approval are queued and sent in batches." },
  paused_by_operator: { label: "Paused by operator", tone: "warn", explain: "No new records are queued. Tasks closed meanwhile are counted as gaps." },
  paused_schema_change: { label: "Paused: schema changed", tone: "warn", explain: "The field set changed since approval. Re-approval is needed before anything is sent." },
  paused_delivery: { label: "Paused: delivery stopped", tone: "warn", explain: "Delivery stopped; the reason is shown below. Nothing is sent until the operator fixes the cause and resumes sync." },
  disabled: { label: "Disabled", tone: "neutral", explain: "Sync is disabled and the outbox was cleared." },
};

function SyncContent({ s }: { s: SyncResponseT }): ReactNode {
  const st = STATE_TEXT[s.sync_state];
  const dead = Object.entries(s.dead_lettered ?? {});
  return (
    <>
      <Card title="State" id="state">
        <p>
          <Pill tone={st.tone}>{st.label}</Pill>
        </p>
        <p>{st.explain}</p>
        {s.pause_reason ? (
          <p>
            Paused because: <strong>{s.pause_reason.replaceAll("_", " ")}</strong>
            {s.pause_detail ? (
              <>
                {" "}
                (<span data-passthrough>{s.pause_detail}</span>)
              </>
            ) : null}
          </p>
        ) : null}
        <FactList>
          <Fact label="Records waiting to send">{s.outbox_pending}</Fact>
          <Fact label="Records dropped before delivery">
            {s.sync_gap_count}
            {s.sync_gap_count > 0 ? <span className="muted"> (coverage unknown for these tasks)</span> : null}
          </Fact>
          <Fact label="Consecutive failures">{s.consecutive_failures ?? "not reported"}</Fact>
          <Fact label="Last acknowledged">{s.last_ack_at ? formatTime(s.last_ack_at) : "never"}</Fact>
          <Fact label="Next retry">{s.next_retry_at ? formatTime(s.next_retry_at) : "none scheduled"}</Fact>
          <Fact label="Batch conflicts">{s.batch_conflict ?? "not reported"}</Fact>
          <Fact label="Record conflicts">{s.record_conflict ?? "not reported"}</Fact>
        </FactList>
        {(s.record_conflict ?? 0) > 0 ? (
          <p role="alert">
            <Pill tone="danger">integrity warning</Pill> {s.record_conflict} record{s.record_conflict === 1 ? "" : "s"} conflicted with a
            different version already stored and were set aside, not retried.
          </p>
        ) : null}
        {s.dead_lettered === undefined ? (
          <p className="muted">Dead-lettered record counts: not reported.</p>
        ) : null}
        {dead.length > 0 ? (
          <>
            <h3>Dead-lettered records by reason</h3>
            <ul>
              {dead.map(([reason, n]) => (
                <li key={reason}>
                  {reason.replaceAll("_", " ")}: {n}
                </li>
              ))}
            </ul>
          </>
        ) : null}
      </Card>
      <Card title="Approved field set" id="digest">
        <FactList>
          <Fact label="Current field-set digest">
            <code data-passthrough>{s.field_set_digest ?? "none"}</code>
          </Fact>
          <Fact label="Approved digest">
            <code data-passthrough>{s.approved_field_set_digest ?? "none approved"}</code>
          </Fact>
        </FactList>
      </Card>
      <Card title="What would leave this machine" id="preview">
        <p>
          A synced record carries only these {SYNC_RECORD_FIELDS.length} fields ({s.schema_version}). This is the field list of the contract, not the
          queued records: the dashboard API never returns record content.
        </p>
        <ul className="fields" aria-label="Synced record fields">
          {SYNC_RECORD_FIELDS.map((f) => (
            <li key={f}>
              <code>{f}</code>
            </li>
          ))}
        </ul>
        <p>To see the exact batch that would be sent, run:</p>
        <p>
          <code>libra-governor sync preview --json</code>
        </p>
        <h3>Never synced</h3>
        <ul>
          {NEVER_SYNCED.map((n) => (
            <li key={n}>{n}</li>
          ))}
        </ul>
        <p className="muted">This page is read-only. Enrolling, approving, pausing and disabling happen on the command line.</p>
      </Card>
    </>
  );
}

export function SyncScreen(): ReactNode {
  const query = useSync();
  return (
    <>
      <h1>Sync</h1>
      <ViewGate query={query} empty={{ title: "No sync state", body: "Nothing to report." }}>
        {(s) => <SyncContent s={s} />}
      </ViewGate>
    </>
  );
}
