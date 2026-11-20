# Corporate-budget sample connector (HORO-2570)

A runnable reference for the `libra.corporate-budget/0.1` contract
([`docs/corporate-budget/contract.md`](../../docs/corporate-budget/contract.md),
[ADR-0027](../../docs/adr/0027-enterprise-budget-authority.md),
[schemas](../../schemas/corporate-budget/0.1/)). Style follows
[`examples/quota-observation-extension/`](../quota-observation-extension/), but
this is a separate capability: it is the budget **authority** connector, never a
read-only quota observer.

Python 3 standard library only. No `pip install`, no network except
`127.0.0.1`, no real credential anywhere. Core never builds or embeds it; Core
only measures digests of the files you install.

## Files

| File | Purpose |
|---|---|
| `connector.py` | The PRIVATE connector: one request frame on stdin, one response frame on stdout, exit 0. Implements `describe`, `balance`, `reserve`, `settle`, `release`, `charge`, `get` over loopback HTTP. |
| `fake_budget_service.py` | A controlled FAKE enterprise authority: one USD 500 pool (50000 cents), atomic reserve under a lock, idempotency on `(installation_id, op_class, request_id)`, holds, settle by `seq`, release, charge, `get`, request-id fencing, lapse, JSON state file, fault injection. |
| `registration.template.json` | Registration with an empty `approval` block. Approval is the operator's step. |
| `support.py`, `test_connector.py` | Stdlib test harness (including a small validator that checks every frame against the real JSON schemas) and the `unittest` suite. |

## What it is not

The service is a test double, not a budget system, and the connector is not a
template for a production credential flow. A real connector speaks its own
authority's API over TLS and reads its credential from its own store. This
sample refuses non-loopback URLs and only reads a fictional bearer token from a
file you create (mode 0600 enforced).

## Install

1. Copy `connector.py` and your `connector.json` to a stable, owner-only
   directory (for example `~/.local/libra-connector/`). `connector.json`:

   ```json
   {
     "service_url": "http://127.0.0.1:8765",
     "token_file": "/absolute/path/to/token",
     "timeout_secs": 1.0,
     "binding": {
       "authority_id": "acme-budget-api",
       "pool": {"account_fingerprint": "acme-eng", "pool_alias": "ai-coding-usd"}
     }
   }
   ```

   `token_file` holds the fictional token the fake service was started with,
   `chmod 600`. Libra passes no credential; this file is the connector's own.
2. Pick the interpreter by absolute path (the launch environment has no
   `PATH`): `command -v python3`.
3. Copy `registration.template.json`, set `transport.executable` to that
   interpreter and `transport.args` to `[<abs connector.py>, "--config", <abs
   connector.json>]`. `binding` must equal the connector config and the service,
   and `timeout_ms` must be `100..=1500`. `connector.py` is a runtime file of the
   interpreter launch; the approval step measures it. `register` clears the
   approval block, so its contents in the template do not matter.
4. Register and approve with the `corporate-budget` operator CLI once the CLI
   slice of HORO-2570 is available; approval measures the executable, manifest
   and launch-tuple digests and re-measures them before every invocation.

## Run the fake authority

```bash
printf 'fictional-fixture-token-not-a-credential' > token && chmod 600 token
python3 fake_budget_service.py --state-file ./budget-state.json --token-file ./token
# {"event": "listening", "host": "127.0.0.1", "port": 8765}
```

The listening line reports the chosen port; put it in `connector.json`. Restart
the service with the same `--state-file` and holds, settlements and fences are
retained (tested: balance, a granted hold, a settle replay, and a fence).

**Test-only trust model.** The `/admin/*` endpoints are always unauthenticated,
and without `--token-file` the `/v1/*` ops are unauthenticated too. Both rely
solely on the loopback bind (`127.0.0.1`, not configurable). Never expose this
service beyond a developer machine.

The connector never follows HTTP redirects and ignores proxy environment
variables, so the bearer token only ever goes to the configured loopback URL.
It also checks the authority's `result` and balance against the contract's
closed shapes (amounts canonical, at most `i64::MAX`) and returns an `invalid`
error frame instead of passing a malformed result through.

## Verify

Run the connector exactly as Libra would (empty environment, cwd `/`):

```bash
cd / && printf '%s\n' '{"contract_version":"libra.corporate-budget/0.1","op":"balance","installation_id":"7b0f2c1e-3a54-4d1b-9a8e-0c6d2f4e5a10","pool":{"account_fingerprint":"acme-eng","pool_alias":"ai-coding-usd"},"unit":"usd_cents"}' \
  | env -i LANG=C.UTF-8 LC_ALL=C.UTF-8 /abs/python3 /abs/connector.py --config /abs/connector.json
```

Expect one `ok: true` frame with `limit` `50000`. Run the whole suite from the
repository root:

```bash
python3 -m unittest discover -s examples/corporate-budget-connector -v
```

The suite fails (never skips) if `python3` is missing. It covers every op
against the schemas, idempotent replay, 64-way concurrent reserves that never
exceed the pool, settle under/over/amend/conflict, release and fencing, lapse,
charge window hints, unknown outcome recovered by `get`, service restart, and
a connector "upgrade" and rollback that is only a byte-different copy of
`connector.py` (a trailing comment) returning identical results against the same
authority state; it proves the connector holds no state, not a real version
migration, and the digest drift and reapproval steps are not exercised here.

### Fault injection

`POST /admin/fault {"mode": ...}` on the service, one of `none`,
`unauthenticated`, `not_authorized`, `wrong_pool`, `unavailable`, `internal`,
`stale`, `pool_closed`, `commit_then_unavailable` (applies the op, then answers
unavailable: the lost-reply case that is recovered with `get` then `release`).
`POST /admin/advance {"secs": N}` moves the service clock to lapse holds, and
`POST /admin/window` rolls the accounting window.

## Upgrade and rollback

The connector keeps no state; the authority owns everything. To upgrade, install
the new `connector.py` beside the old one, register the new revision, approve it
(new digests), and switch. To roll back, re-point the registration at the previous
files and re-approve: a replayed request id returns the original result, so
nothing is double-counted. Any change to the executable, config, args or binding
drifts the digests and fails closed until reapproval.
