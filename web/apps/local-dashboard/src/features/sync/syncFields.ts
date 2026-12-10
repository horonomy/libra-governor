/**
 * Field names of one synced task record, mirroring
 * schemas/sync/0.2/task-record.schema.json `properties`. A test compares this
 * list with the schema file so it cannot drift silently.
 */
export const SYNC_RECORD_FIELDS: readonly string[] = [
  "schema_version",
  "synthetic",
  "installation_id",
  "record_id",
  "revision",
  "task_id",
  "pool_id",
  "started_at",
  "closed_at",
  "duration_ms",
  "outcome_class",
  "settled",
  "held",
  "admission_p50",
  "admission_p90",
  "duration_p90_ms",
  "gj3",
  "guarantee",
  "replan",
  "admission",
  "coverage",
  "pricing_version",
  "policy_fingerprint",
  "member_alias",
];

/** ADR-0028 "Authorization": what the sync never carries. */
export const NEVER_SYNCED: readonly string[] = [
  "prompts",
  "source code",
  "tool output",
  "secrets",
  "file paths",
  "repository names",
  "branch names",
  "hostnames",
  "OS user names",
  "state directory, session ids and agent ids shown on the Budget page",
];
