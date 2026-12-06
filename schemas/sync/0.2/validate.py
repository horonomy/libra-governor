#!/usr/bin/env python3
"""Local validation for schemas/sync/0.2 (ADR-0028 amendment D-10).

0.2 = 0.1 plus the closed `replan` and `admission` blocks. Checks: schemas are
valid 2020-12; examples and fixtures validate; every example/fixture is marked
synthetic; no excluded key appears anywhere; record_id is the documented UUID
v5; GJ3 facts recompute from the amounts; `admission` kinds are sorted (JSON
Schema cannot say so); the batch field_set_digest matches the schema and
differs from 0.1's; golden aggregates (replan and exception cohorts) match;
formats (uuid, date-time) are checked; negative cases (digest sensitivity,
amount combinations, sync_gap, and every new block: unknown enum, extra key,
string where an array of enums belongs, unsorted or duplicate kinds, verdict /
kinds mismatches, missing-data rules, 0.1/0.2 cross-rejection) are rejected.

Usage: python3 -I schemas/sync/0.2/validate.py [--print-digest]
Exit 0 on success, 1 on any failure. Requires the `jsonschema` package.
"""
import hashlib
import json
import re
import sys
from datetime import datetime
import uuid
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker
from referencing import Registry, Resource
from referencing.jsonschema import DRAFT202012

HERE = Path(__file__).resolve().parent
COHORTS = ("cohort-replan", "cohort-exceptions")
# The record-id namespace stays the 0.1 one on purpose: a record id names a task
# revision, not a schema version (see task-record.schema.json `record_id`).
NS = uuid.uuid5(uuid.NAMESPACE_URL, "https://horonomy.github.io/contracts/sync/0.1/record-id")
FORBIDDEN_KEYS = {
    "repo", "repository", "repo_key", "path", "cwd", "branch", "hostname", "host",
    "user", "username", "os_user", "prompt", "tool", "command", "secret", "token",
}


RFC3339 = re.compile(r"^\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$")
FORMATS = FormatChecker()


@FORMATS.checks("date-time")
def _is_date_time(value):
    # jsonschema's own date-time check needs an optional package; this one is
    # dependency-free and strict enough for contract examples.
    if not isinstance(value, str):
        return True  # formats constrain strings only; `type` handles the rest
    if not RFC3339.match(value):
        return False
    try:
        datetime.fromisoformat(value.replace("Z", "+00:00").replace("z", "+00:00"))
    except ValueError:
        return False
    return True


def load(name):
    return json.loads((HERE / name).read_text())


# Keywords that are cosmetic for the digest. Everything else (type, enum, const,
# pattern, maxLength, required, format, allOf, ...) is contract and is hashed.
COSMETIC_KEYWORDS = {"$id", "title", "description", "$comment"}
SCHEMA_MAP_KEYWORDS = {"properties", "$defs", "patternProperties", "dependentSchemas"}


def canonical_schema(node, names_are_keys=False):
    """Schema with cosmetic keywords and the top-level `synthetic` property removed.

    Inside a `properties`-style map the keys are names, not keywords, so a
    property that happens to be called `description` is never stripped.
    """
    if isinstance(node, dict):
        out = {}
        for k, v in node.items():
            if not names_are_keys and k in COSMETIC_KEYWORDS:
                continue
            out[k] = canonical_schema(v, names_are_keys=(not names_are_keys and k in SCHEMA_MAP_KEYWORDS))
        return out
    if isinstance(node, list):
        return [canonical_schema(v) for v in node]
    return node


def field_set_digest(record_schema):
    doc = canonical_schema(record_schema)
    doc.get("properties", {}).pop("synthetic", None)
    blob = json.dumps(doc, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


def gj3_facts(rec):
    s, p90 = rec["settled"]["value"], rec["admission_p90"]["value"]
    # Amounts in different units are never compared or coerced: a unit
    # mismatch is not evaluable (mirrors crates/domain/src/gj3.rs, HORO-2830).
    comparable = rec["settled"]["unit"] == rec["admission_p90"]["unit"]
    on_budget = None if not comparable or s is None or p90 is None else s <= p90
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


REPLAN_TRIGGERS = ("possible_tool_loop", "tool_call_count_exceeded", "manual")
REPLAN_STATES = ("stable", "replanned", "escalated_awaiting_approval", "unknown")
VERDICTS = ("admit", "approval_required", "deny", "not_evaluated", "unknown")
APPROVAL_KINDS = ("resource", "time")
DENY_KINDS = (
    "confidence_below_threshold",
    "external_policy_rejected",
    "resource_exceeds_hard_ceiling",
    "resource_exceeds_turn_ceiling",
    "time_exceeds_hard_ceiling",
)


def kinds_errors(rec):
    """Order rule JSON Schema cannot express: kinds are sorted ascending (and unique)."""
    out = []
    for key in ("approval_kinds", "deny_kinds"):
        kinds = rec["admission"][key]
        if kinds != sorted(set(kinds)):
            out.append(f"admission.{key} must be unique and sorted ascending: {kinds}")
    return out


def aggregate(batches):
    """Cohort aggregates over the highest revision per (installation, task).

    Unknown replan data is its own count and never enters a sum as 0.
    """
    latest = {}
    seen = 0
    for b in batches:
        for r in b["records"]:
            seen += 1
            k = (r["installation_id"], r["task_id"])
            if k not in latest or r["revision"] > latest[k]["revision"]:
                latest[k] = r
    recs = list(latest.values())
    rp = [r["replan"] for r in recs]
    known = [x for x in rp if x["count"] is not None]
    adm = [r["admission"] for r in recs]
    return {
        "synthetic": True,
        "tasks_counted": len(recs),
        "superseded_revisions_ignored": seen - len(recs),
        "outcomes": {o: sum(1 for r in recs if r["outcome_class"] == o)
                     for o in ("succeeded", "failed", "abandoned", "unattested")},
        "replan": {
            "tasks_with_data": len(known),
            "tasks_unknown": len(rp) - len(known),
            "tasks_with_automatic_replans": sum(1 for x in known if x["count"] > 0),
            "automatic_replans": sum(x["count"] for x in known),
            "by_trigger": {t: sum(x["by_trigger"][t] for x in known) for t in REPLAN_TRIGGERS},
            "final_state": {st: sum(1 for x in rp if x["final_state"] == st) for st in REPLAN_STATES},
        },
        "admission": {
            "verdict": {v: sum(1 for a in adm if a["verdict"] == v) for v in VERDICTS},
            "approval_kinds": {k: sum(1 for a in adm if k in a["approval_kinds"]) for k in APPROVAL_KINDS},
            "deny_kinds": {k: sum(1 for a in adm if k in a["deny_kinds"]) for k in DENY_KINDS},
        },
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


def negative_checks(record_schema, vrec, vbatch, rec, batch, errors, v1_schema_path):
    """Documented negative cases: each must be rejected / must change the digest."""
    import copy

    base = field_set_digest(record_schema)

    widened = copy.deepcopy(record_schema)
    widened["properties"]["member_alias"]["pattern"] = "^[A-Za-z0-9 ._@/-]{1,64}$"
    if field_set_digest(widened) == base:
        errors.append("negative: widening member_alias pattern did not change field_set_digest")
    for label, mutate in {
        "enum member": lambda d: d["properties"]["outcome_class"]["enum"].append("other"),
        "maxLength": lambda d: d["properties"]["pricing_version"].__setitem__("maxLength", 65),
        "type": lambda d: d["properties"]["revision"].__setitem__("type", "number"),
        "const": lambda d: d["properties"]["schema_version"].__setitem__("const", "x"),
    }.items():
        d = copy.deepcopy(record_schema)
        mutate(d)
        if field_set_digest(d) == base:
            errors.append(f"negative: {label} change did not change field_set_digest")
    cosmetic = copy.deepcopy(record_schema)
    cosmetic["description"] = "reworded"
    cosmetic["properties"]["synthetic"]["description"] = "reworded"
    if field_set_digest(cosmetic) != base:
        errors.append("negative: a description-only change altered field_set_digest")

    def rec_with(path, value):
        r = copy.deepcopy(rec)
        node = r
        for k in path[:-1]:
            node = node[k]
        node[path[-1]] = value
        return r

    for label, bad in {
        "tokens basis with usd_cents unit": rec_with(["settled", "basis"], "tokens"),
        "usd basis with tokens unit": rec_with(["settled", "unit"], "tokens"),
        "estimate basis from hooks source": rec_with(["admission_p90", "source"], "hooks_transcript"),
        "settled basis from estimator source": rec_with(["settled", "source"], "estimator"),
        "unknown basis with known source": rec_with(["settled", "basis"], "unknown"),
        "unknown guarantee slug": rec_with(["guarantee"], "hard_cap"),
        "bad uuid format": rec_with(["installation_id"], "not-a-uuid"),
        "bad date-time format": rec_with(["closed_at"], "yesterday"),
    }.items():
        if not list(vrec.iter_errors(bad)):
            errors.append(f"negative: record accepted: {label}")
    check_new_block_negatives(record_schema, vrec, rec, errors, v1_schema_path)
    for label, gap in {
        "count>0 with null since": {"count": 2, "since": None},
        "count 0 with since": {"count": 0, "since": "2026-11-10T09:30:00Z"},
    }.items():
        bad = copy.deepcopy(batch)
        bad["sync_gap"] = gap
        if not list(vbatch.iter_errors(bad)):
            errors.append(f"negative: batch accepted: {label}")


def check_new_block_negatives(record_schema, vrec, rec, errors, v1_schema_path):
    """The `replan` and `admission` blocks reject everything outside their closed shape."""
    import copy

    def mutated(fn):
        r = copy.deepcopy(rec)
        fn(r)
        return r

    def put(path, value):
        def go(r):
            node = r
            for k in path[:-1]:
                node = node[k]
            node[path[-1]] = value
        return go

    def drop(path):
        def go(r):
            node = r
            for k in path[:-1]:
                node = node[k]
            del node[path[-1]]
        return go

    def admit(**kw):
        def go(r):
            r["admission"].update(kw)
        return go

    def replan(**kw):
        def go(r):
            r["replan"].update(kw)
        return go

    schema_rejects = {
        "unknown admission verdict": put(["admission", "verdict"], "approved"),
        "verdict as a list": put(["admission", "verdict"], ["deny"]),
        "unknown approval kind": admit(verdict="approval_required", approval_kinds=["money"]),
        "unknown deny kind": admit(verdict="deny", deny_kinds=["blocked"]),
        "approval kinds as a string": admit(verdict="approval_required", approval_kinds="resource"),
        "deny kinds as a string": admit(verdict="deny", approval_kinds=[], deny_kinds="external_policy_rejected"),
        "duplicate approval kinds": admit(verdict="approval_required", approval_kinds=["resource", "resource"]),
        "duplicate deny kinds": admit(verdict="deny", approval_kinds=[], deny_kinds=["external_policy_rejected"] * 2),
        "approval_required without kinds": admit(verdict="approval_required", approval_kinds=[]),
        "deny without kinds": admit(verdict="deny", approval_kinds=[], deny_kinds=[]),
        "deny carrying approval kinds": admit(verdict="deny", approval_kinds=["time"], deny_kinds=["external_policy_rejected"]),
        "approval_required carrying deny kinds": admit(verdict="approval_required", approval_kinds=["time"], deny_kinds=["external_policy_rejected"]),
        "admit carrying kinds": admit(verdict="admit", approval_kinds=["time"]),
        "unknown verdict carrying kinds": admit(verdict="unknown", deny_kinds=["external_policy_rejected"]),
        "admission extra key": put(["admission", "detail"], "text"),
        "admission provider id": put(["admission", "provider_id"], "p"),
        "admission reason text": put(["admission", "reason"], "text"),
        "admission amount": put(["admission", "amount"], 5),
        "admission missing deny_kinds": drop(["admission", "deny_kinds"]),
        "admission missing entirely": drop(["admission"]),
        "replan missing entirely": drop(["replan"]),
        "replan extra key": put(["replan", "detail"], "text"),
        "replan timeline": put(["replan", "events"], []),
        "by_trigger extra key": put(["replan", "by_trigger", "other"], 1),
        "by_trigger missing key": drop(["replan", "by_trigger", "manual"]),
        "unknown final_state": replan(final_state="done"),
        "final_state as a number": replan(final_state=1),
        "negative count": replan(count=-1),
        "fractional count": replan(count=1.5),
        "count as a string": replan(count="1"),
        "negative trigger count": put(["replan", "by_trigger", "manual"], -1),
        "missing data reported as zero trigger counts": replan(count=None, final_state="unknown"),
        "null count with a known final_state": replan(count=None, by_trigger=None, final_state="stable"),
        "known count with unknown final_state": replan(final_state="unknown"),
        "known count with null by_trigger": replan(by_trigger=None),
        "record extra key": put(["replan_detail"], "text"),
    }
    for label, fn in schema_rejects.items():
        if not list(vrec.iter_errors(mutated(fn))):
            errors.append(f"negative: record accepted: {label}")
    for label, fn, kinds in (
        ("unsorted approval kinds", admit(verdict="approval_required", approval_kinds=["time", "resource"]), None),
        ("unsorted deny kinds", admit(verdict="deny", approval_kinds=[],
                                       deny_kinds=["time_exceeds_hard_ceiling", "external_policy_rejected"]), None),
    ):
        bad = mutated(fn)
        if list(vrec.iter_errors(bad)):
            errors.append(f"negative: {label} should pass the schema and fail the order check")
        if not kinds_errors(bad):
            errors.append(f"negative: {label} not flagged by the order check")
    # Cross-version rejection: neither schema accepts the other's record.
    v1 = json.loads(Path(v1_schema_path).read_text())
    if not list(Draft202012Validator(v1, format_checker=FORMATS).iter_errors(rec)):
        errors.append("negative: the 0.1 schema accepted a 0.2 record")
    old = copy.deepcopy(rec)
    del old["replan"], old["admission"]
    old["schema_version"] = "libra.sync.task-record/0.1"
    if not list(vrec.iter_errors(old)):
        errors.append("negative: the 0.2 schema accepted a 0.1 record")
    if field_set_digest(record_schema) == field_set_digest(v1):
        errors.append("negative: 0.2 and 0.1 share a field_set_digest")
    # Digest sensitivity of the new blocks.
    base = field_set_digest(record_schema)
    for label, change in {
        "admission verdict enum": lambda d: d["$defs"]["admission"]["properties"]["verdict"]["enum"].append("other"),
        "deny kind enum": lambda d: d["$defs"]["admission"]["properties"]["deny_kinds"]["items"]["enum"].append("other"),
        "replan final_state enum": lambda d: d["$defs"]["replan"]["properties"]["final_state"]["enum"].append("other"),
    }.items():
        d = copy.deepcopy(record_schema)
        change(d)
        if field_set_digest(d) == base:
            errors.append(f"negative: {label} change did not change field_set_digest")


def check_mixed_unit(vrec, errors):
    """GJ3 unit rule: mixed-unit amounts are not evaluable (Rust golden parity)."""
    import copy

    where = "fixtures/gj3-mixed-unit.json"
    rec = load(where)
    if rec.get("synthetic") is not True:
        errors.append(f"{where}: not marked synthetic: true")
    for e in vrec.iter_errors(rec):
        errors.append(f"{where}: {e.message}")
    if rec["settled"]["unit"] == rec["admission_p90"]["unit"] or None in (
        rec["settled"]["value"], rec["admission_p90"]["value"]
    ):
        errors.append(f"{where}: must carry two known amounts in different units")
    if gj3_facts(rec) != (None, True, "not_evaluable"):
        errors.append(f"{where}: mixed units must give (None, True, not_evaluable), got {gj3_facts(rec)}")
    g = rec["gj3"]
    if (g["on_budget"], g["on_time"], g["overrun_class"]) != (None, True, "not_evaluable"):
        errors.append(f"{where}: stored facts do not match the unit rule")
    # A producer that silently compares the raw numbers must not recompute equal.
    wrong = copy.deepcopy(rec)
    wrong["gj3"]["on_budget"], wrong["gj3"]["overrun_class"] = False, "unclassified"
    if (wrong["gj3"]["on_budget"], wrong["gj3"]["on_time"], wrong["gj3"]["overrun_class"]) == gj3_facts(wrong):
        errors.append("negative: coerced mixed-unit facts recompute as valid")
    # Same units still evaluate (guards against over-broad not_evaluable).
    same = copy.deepcopy(rec)
    same["admission_p90"]["unit"] = same["settled"]["unit"]
    if gj3_facts(same)[0] is not False:
        errors.append("same-unit amounts must still be evaluable")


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
    vrec = Draft202012Validator(record_schema, registry=reg, format_checker=FORMATS)
    vbatch = Draft202012Validator(batch_schema, registry=reg, format_checker=FORMATS)

    def check_record(rec, where):
        for e in vrec.iter_errors(rec):
            errors.append(f"{where}: {e.message}")
        want = str(uuid.uuid5(NS, f"{rec['installation_id']}:{rec['task_id']}:{rec['revision']}"))
        if rec.get("record_id") != want:
            errors.append(f"{where}: record_id is not the documented UUID v5")
        errors.extend(f"{where}: {m}" for m in kinds_errors(rec))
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
    cohorts = {name: load(f"fixtures/{name}.json") for name in COHORTS}
    for name, cohort in cohorts.items():
        check_common(cohort, f"fixtures/{name}.json")
        batches += [(f"fixtures/{name}.json#batch{i}", b) for i, b in enumerate(cohort["batches"])]
    for where, b in batches:
        for e in vbatch.iter_errors(b):
            errors.append(f"{where}: {e.message}")
        if b.get("field_set_digest") != digest:
            errors.append(f"{where}: field_set_digest != {digest}")
        check_common(b, where)
        for i, r in enumerate(b["records"]):
            check_record(r, f"{where}.records[{i}]")
    check_mixed_unit(vrec, errors)
    for name, cohort in cohorts.items():
        got = aggregate(cohort["batches"])
        want = load(f"fixtures/{name}.expected.json")
        if got != want:
            errors.append(f"golden aggregate mismatch ({name}):\n  got  " + json.dumps(got, sort_keys=True)
                          + "\n  want " + json.dumps(want, sort_keys=True))
    negative_checks(record_schema, vrec, vbatch, rec, load("examples/batch.json"), errors,
                    HERE.parent / "0.1" / "task-record.schema.json")
    for e in errors:
        print("FAIL", e, file=sys.stderr)
    print(f"field_set_digest {digest}")
    print("OK" if not errors else f"{len(errors)} failure(s)")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
