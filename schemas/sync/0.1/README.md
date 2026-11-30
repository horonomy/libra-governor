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
| `validate.py` | Local check: schemas, examples, fixtures, digest, GJ3 recomputation |

Never present in any record: repository, path, branch, hostname, OS user,
prompt, tool or command data, secrets. Every example and fixture is synthetic.

```sh
python3 -I schemas/sync/0.1/validate.py   # needs the `jsonschema` package; exit 0 = pass
```
