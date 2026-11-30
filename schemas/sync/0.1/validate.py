#!/usr/bin/env python3
"""Local validation for schemas/sync/0.1 (planned contract, ADR-0028).

Checks: schemas are valid 2020-12; examples and fixtures validate; every
example/fixture is marked synthetic; no excluded key appears anywhere;
record_id is the documented UUID v5; GJ3 facts recompute from the amounts;
the batch field_set_digest matches the schema; golden aggregates match.

Usage: python3 -I schemas/sync/0.1/validate.py [--print-digest]
Exit 0 on success, 1 on any failure. Requires the `jsonschema` package.
"""
import hashlib
import json
import sys
import uuid
from pathlib import Path

from jsonschema import Draft202012Validator
from referencing import Registry, Resource
from referencing.jsonschema import DRAFT202012

HERE = Path(__file__).resolve().parent
NS = uuid.uuid5(uuid.NAMESPACE_URL, "https://horonomy.github.io/contracts/sync/0.1/record-id")
FORBIDDEN_KEYS = {
    "repo", "repository", "repo_key", "path", "cwd", "branch", "hostname", "host",
    "user", "username", "os_user", "prompt", "tool", "command", "secret", "token",
}


def load(name):
    return json.loads((HERE / name).read_text())


def field_paths(schema, node=None, prefix=""):
    """Sorted dotted property paths of the record schema, `synthetic` excluded."""
    node = schema if node is None else node
    if "$ref" in node:
        node = schema["$defs"][node["$ref"].rsplit("/", 1)[1]]
    out = []
    for key, sub in node.get("properties", {}).items():
        if not prefix and key == "synthetic":
            continue
        path = f"{prefix}{key}"
        out.append(path)
        out.extend(field_paths(schema, sub, path + "."))
    return out


def field_set_digest(record_schema):
    return hashlib.sha256("\n".join(sorted(field_paths(record_schema))).encode()).hexdigest()


def gj3_facts(rec):
    s, p90 = rec["settled"]["value"], rec["admission_p90"]["value"]
    on_budget = None if s is None or p90 is None else s <= p90
    dp90 = rec["duration_p90_ms"]
    on_time = None if dp90 is None else rec["duration_ms"] <= dp90
    g, oc = rec["gj3"], rec["outcome_class"]
    if on_budget is None:
        cls = "not_evaluable"
    elif on_budget:
        cls = "none"
    elif oc in ("failed", "abandoned") or g["loop_detected"] or g["post_hoc_regret"] is True:
        cls = "avoidable"
    elif oc == "succeeded" and g["unauthorized_boundary_crossing"] is False:
        cls = "rational"
    else:
        cls = "unclassified"
    return on_budget, on_time, cls


def aggregate(batches):
    latest = {}
    seen = 0
    for b in batches:
        for r in b["records"]:
            seen += 1
            k = (r["installation_id"], r["task_id"])
            if k not in latest or r["revision"] > latest[k]["revision"]:
                latest[k] = r
    recs = list(latest.values())

    def tri(vals):
        return {"met": vals.count(True), "not_met": vals.count(False), "not_evaluable": vals.count(None)}

    classes = [r["gj3"]["overrun_class"] for r in recs]
    cov = {c: {v: sum(1 for r in recs if r["coverage"][c] == v) for v in ("covered", "not_covered", "unknown")}
           for c in ("hooks", "gateway", "codex")}
    return {
        "synthetic": True,
        "definitions_version": "gj3-v1",
        "tasks_counted": len(recs),
        "superseded_revisions_ignored": seen - len(recs),
        "on_budget": tri([r["gj3"]["on_budget"] for r in recs]),
        "on_time": tri([r["gj3"]["on_time"] for r in recs]),
        "overruns": {
            "total": sum(classes.count(c) for c in ("rational", "avoidable", "unclassified")),
            "rational": classes.count("rational"),
            "avoidable": classes.count("avoidable"),
            "unclassified": classes.count("unclassified"),
            "not_evaluable": classes.count("not_evaluable"),
        },
        "outcomes": {o: sum(1 for r in recs if r["outcome_class"] == o)
                     for o in ("succeeded", "failed", "abandoned", "unattested")},
        "coverage": cov,
        "sync_gap_count": sum(b["sync_gap"]["count"] for b in batches),
    }


def walk_keys(node):
    if isinstance(node, dict):
        for k, v in node.items():
            yield k
            yield from walk_keys(v)
    elif isinstance(node, list):
        for v in node:
            yield from walk_keys(v)


def main():
    record_schema, batch_schema = load("task-record.schema.json"), load("batch.schema.json")
    digest = field_set_digest(record_schema)
    if "--print-digest" in sys.argv:
        print(digest)
        return 0
    errors = []
    for s in (record_schema, batch_schema):
        Draft202012Validator.check_schema(s)
    reg = Registry().with_resources([
        (record_schema["$id"], Resource.from_contents(record_schema, DRAFT202012)),
        ("task-record.schema.json", Resource.from_contents(record_schema, DRAFT202012)),
    ])
    vrec = Draft202012Validator(record_schema, registry=reg)
    vbatch = Draft202012Validator(batch_schema, registry=reg)

    def check_record(rec, where):
        for e in vrec.iter_errors(rec):
            errors.append(f"{where}: {e.message}")
        want = str(uuid.uuid5(NS, f"{rec['installation_id']}:{rec['task_id']}:{rec['revision']}"))
        if rec.get("record_id") != want:
            errors.append(f"{where}: record_id is not the documented UUID v5")
        ob, ot, cls = gj3_facts(rec)
        g = rec["gj3"]
        if (g["on_budget"], g["on_time"], g["overrun_class"]) != (ob, ot, cls):
            errors.append(f"{where}: gj3 facts do not recompute from amounts: stored "
                          f"{(g['on_budget'], g['on_time'], g['overrun_class'])} vs {(ob, ot, cls)}")

    def check_common(doc, where):
        if doc.get("synthetic") is not True:
            errors.append(f"{where}: not marked synthetic: true")
        bad = {k for k in walk_keys(doc) if k in FORBIDDEN_KEYS}
        if bad:
            errors.append(f"{where}: excluded keys present: {sorted(bad)}")

    check_common(rec := load("examples/task-record.json"), "examples/task-record.json")
    check_record(rec, "examples/task-record.json")
    batches = [("examples/batch.json", load("examples/batch.json"))]
    cohort = load("fixtures/cohort-basic.json")
    check_common(cohort, "fixtures/cohort-basic.json")
    batches += [(f"fixtures/cohort-basic.json#batch{i}", b) for i, b in enumerate(cohort["batches"])]
    for where, b in batches:
        for e in vbatch.iter_errors(b):
            errors.append(f"{where}: {e.message}")
        if b.get("field_set_digest") != digest:
            errors.append(f"{where}: field_set_digest != {digest}")
        check_common(b, where)
        for i, r in enumerate(b["records"]):
            check_record(r, f"{where}.records[{i}]")
    got = aggregate(cohort["batches"])
    want = load("fixtures/cohort-basic.expected.json")
    if got != want:
        errors.append("golden aggregate mismatch:\n  got  " + json.dumps(got, sort_keys=True)
                      + "\n  want " + json.dumps(want, sort_keys=True))
    for e in errors:
        print("FAIL", e, file=sys.stderr)
    print(f"field_set_digest {digest}")
    print("OK" if not errors else f"{len(errors)} failure(s)")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
