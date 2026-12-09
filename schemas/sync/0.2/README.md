# libra.sync/0.2 (emitted by the Governor since slice G2)

0.1 plus two closed blocks, `replan` and `admission`
([ADR-0028](../../../docs/adr/0028-local-dashboard-and-metadata-sync.md) D10).
`schemas/sync/0.1/` is unchanged and is kept as the published contract of the
earlier version; this build embeds and sends 0.2 (digest pinned in
`crates/domain/src/sync_record.rs`, checked against the files here). An
installation approved under 0.1 pauses until the operator approves the new
digest (ADR-0028 D10).

| File | Purpose |
|---|---|
| `task-record.schema.json` | One task revision; `additionalProperties: false` throughout |
| `batch.schema.json` | Delivery envelope (`items.$ref` is relative, so it lives beside the record schema) |
| `examples/` | Valid samples, all `"synthetic": true` |
| `fixtures/` | `cohort-replan`, `cohort-exceptions` (synthetic) with hand-written expected aggregates, and the mixed-unit record |
| `validate.py` | Schemas, examples, fixtures, digest, GJ3 recomputation, kind order, golden aggregates, negative cases |

```sh
python3 -I schemas/sync/0.2/validate.py   # needs `jsonschema`; exit 0 = pass
python3 -I schemas/sync/0.2/validate.py --print-digest
```

The `field_set_digest` is computed exactly as in 0.1 (README there) over this
directory's `task-record.schema.json`; it differs from 0.1's.

## What is new

`replan` (counts and closed enums only):

- `count`: number of AUTOMATIC replans (local `replan_state.auto_replan_count`),
  integer >= 0 or `null`. Never a timeline.
- `by_trigger`: recorded replan events by closed trigger kind
  (`possible_tool_loop`, `tool_call_count_exceeded`, `manual`). It includes
  `manual`, so it need not sum to `count`.
- `final_state`: `stable`, `replanned`, `escalated_awaiting_approval`, `unknown`.
- When the ledger lacks the data, `count` and `by_trigger` are `null` and
  `final_state` is `unknown`, together. Unknown is never reported as 0
  (the schema enforces the pairing).

`admission` (the verdict of the task's INITIAL plan only):

- `verdict`: `admit`, `approval_required`, `deny`, `not_evaluated`, `unknown`.
  `approval_required` means approval was required, not that it was granted; the
  approval decision is not in the record. `deny` means the task ran despite a
  cooperative deny.
- `approval_kinds` (`resource`, `time`) and `deny_kinds`
  (`confidence_below_threshold`, `external_policy_rejected`,
  `resource_exceeds_hard_ceiling`, `resource_exceeds_turn_ceiling`,
  `time_exceeds_hard_ceiling`): variant names only, unique, **sorted
  ascending**. JSON Schema cannot express the order, so `validate.py` and the
  receiver check it. `approval_required` needs at least one approval kind,
  `deny` at least one deny kind, other verdicts carry none.

Never present: `detail`, `provider_id`, `reason`, projected, target or ceiling
amounts, the remaining estimate, event timestamps or any free text.

`record_id` keeps the 0.1 UUID v5 namespace on purpose: it names a task
revision, not a schema version.
