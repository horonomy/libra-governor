# libra.sync/0.1 (planned, not implemented)

Contract for the opt-in metadata sync described in
[ADR-0028](../../../docs/adr/0028-local-dashboard-and-metadata-sync.md).
No code reads or writes these schemas yet, and nothing is sent anywhere.

| File | Purpose |
|---|---|
| `task-record.schema.json` | One task revision; `additionalProperties: false` throughout |
| `batch.schema.json` | Delivery envelope (<= 100 records, field-set digest, `sync_gap`) |
| `examples/` | Valid samples, all `"synthetic": true` |
| `fixtures/` | Golden cohorts: synthetic records and the GJ3 aggregates they must produce |
| `validate.py` | Local check: schemas, examples, fixtures, digest, GJ3 recomputation, negative cases |

Never present in any record: repository, path, branch, hostname, OS user,
prompt, tool or command data, secrets. Every example and fixture is synthetic.

```sh
python3 -I schemas/sync/0.1/validate.py   # needs the `jsonschema` package; exit 0 = pass
```

## field_set_digest

`SHA-256` over the canonical JSON (UTF-8, keys sorted, no whitespace) of the
**whole** `task-record.schema.json`. Hashing the full schema means a change to
any enum, `pattern`, `maxLength`, `type`, `const`, `required` or `format`
changes the digest (for example widening the `member_alias` pattern), not only
adding or removing a field. Excluded, and only these: the cosmetic keywords
`$id`, `title`, `description`, `$comment`, and the `synthetic` fixture marker
property. The canonical form is sorted keys, no whitespace, arrays in schema
order (so `enum` order matters); exclusion applies to the listed keywords at
schema level only, so a property literally named `description` or `title`
inside `properties` is NOT stripped. `canonical_schema` in `validate.py` is the
reference implementation. `validate.py` pins this with negative checks. Print it with
`python3 -I schemas/sync/0.1/validate.py --print-digest`.

## Amount combinations

`basis: tokens` requires `unit: tokens`; `basis: list_price_equivalent_usd`
requires `unit: usd_cents`; `estimate_p50`/`estimate_p90` come only from source
`estimator`; `provider_quota_observation` only from `quota_source`;
`tokens`, `list_price_equivalent_usd` and `reservation_hold` never from those
two; `unknown` basis has a null value and source `unknown`.

## sync_gap

`sync_gap.count` is a per-batch delta (records lost since the previous
acknowledged batch), not a running total. `since` is non-null if and only if
`count > 0`.

`sync_gap` and `sent_at` may differ between retries of the SAME `batch_id`
because the control plane's replay digest covers only the `records` array.
`batch_id` is unique per exactly `(tenant, installation, batch_id)`. A `409`
means the stored digest for that triple differs from the records sent; the
client re-batches the same records under a FRESH `batch_id` after the first
`409` (safe: `record_id` dedup), counts `batch_conflict`, and pauses after 3
consecutive `409`s. A batch has 1..100 records; the client never sends an
empty batch. Rows dead-lettered for `rejected` or
`record_conflict` count toward the next `sync_gap` delta.

## synthetic

`synthetic: true` is a fixture/test-mode marker on the batch and on each
record. A real tenant rejects synthetic records per record and answers `422`
to an envelope with `synthetic: true`; a synthetic (test-mode) tenant rejects
non-synthetic records. A Governor in test mode must therefore send
`synthetic: true` on both the batch and its records.
