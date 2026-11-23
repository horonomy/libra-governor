"""Fictional corporate-budget authority used ONLY by tests/enterprise_admission.rs.

argv[1] = state file, argv[2] = control file (both JSON). One invocation is
one op of the libra.corporate-budget/0.1 stdio contract. State is serialised
by an exclusive flock, so concurrent installations see one atomic authority.
Nothing here is a real credential, host or service.

Control file (optional) `{"mode": ...}`:
  ok                  normal
  unavailable         answer an `unavailable` error frame, apply nothing
  apply_then_crash    reserve is applied, then exit 1 without a frame
  crash_before_apply  reserve exits 1 before applying anything
  wrong_pool          every envelope names another pool
  garbage             stdout is not JSON, exit 0
  trailing            a valid frame followed by more output, exit 0
  oversize            a valid frame larger than the 64 KiB response cap
  echo_mismatch       the frame echoes a different request id
  (a slow answer is `delay_ms` above the client deadline)
Also `{"lapse": true}`: `get` reports a granted hold as `lapsed`, and
`{"delay_ms": N}`: every op sleeps N ms before it is handled.
"""
import fcntl
import json
import os
import sys
import time

STATE, CONTROL = sys.argv[1], sys.argv[2]
VERSION = "libra.corporate-budget/0.1"
POOL = {"account_fingerprint": "example-eng", "pool_alias": "ai-coding-usd"}
WINDOW = {
    "id": "2026-11",
    "kind": "calendar_month",
    "start": "2026-11-01T00:00:00Z",
    "end": "2026-12-01T00:00:00Z",
    "time_zone": "UTC",
}


def load(path, default):
    try:
        with open(path) as handle:
            return json.load(handle)
    except FileNotFoundError:
        return default


def save(state):
    tmp = STATE + ".tmp"
    with open(tmp, "w") as handle:
        json.dump(state, handle)
    os.replace(tmp, STATE)


def held(state):
    return sum(h["amount"] for h in state["holds"].values() if h["state"] == "granted")


def envelope(state, mode):
    pool = dict(POOL)
    if mode == "wrong_pool":
        pool["pool_alias"] = "someone-elses-pool"
    held_active = held(state)
    remaining = (
        state["limit"] - state["spent_settled"] - state["spent_other"] - held_active
    )
    return {
        "authority_id": "example-budget-api",
        "pool": pool,
        "scope": {"kind": "team", "id": "eng", "display": "Engineering"},
        "principal": "installation-a",
        "unit": "usd_cents",
        "window": WINDOW,
        "balance": {
            "limit": str(state["limit"]),
            "spent_settled": str(state["spent_settled"]),
            "held_active": str(held_active),
            "spent_other": str(state["spent_other"]),
            "remaining": str(remaining),
            "version": str(state["version"]),
        },
        "as_of": "2026-11-16T12:00:00Z",
    }


def reply(state, mode, op, request_id, result):
    frame = {
        "contract_version": VERSION,
        "ok": True,
        "op": op,
        "envelope": envelope(state, mode),
        "result": result,
    }
    if request_id is not None:
        frame["request_id"] = request_id
    if mode == "echo_mismatch" and request_id is not None:
        frame["request_id"] = "not-" + request_id
    if mode == "garbage":
        sys.stdout.write("this is not a frame")
        return
    if mode == "oversize":
        frame["pad"] = "x" * (80 * 1024)
    text = json.dumps(frame)
    if mode == "trailing":
        text += '{"second":"frame"}'
    sys.stdout.write(text)


def error(code, retry="later"):
    sys.stdout.write(
        json.dumps(
            {
                "contract_version": VERSION,
                "ok": False,
                "error": {"code": code, "retry": retry},
            }
        )
    )


def handle(request, state, mode, control):
    if control.get("delay_ms"):
        time.sleep(control["delay_ms"] / 1000.0)
    op = request["op"]
    rid = request.get("request_id")
    state["calls"][op] = state["calls"].get(op, 0) + 1
    state["log"].append([op, rid])
    if mode.startswith("error:"):
        # error:<code>:<retry>, e.g. error:conflict:never (contract section 5).
        _, code, retry = mode.split(":")
        save(state)
        return error(code, retry)
    if mode == "unavailable":
        save(state)
        return error("unavailable")
    holds = state["holds"]
    if op == "balance":
        save(state)
        return reply(state, mode, op, None, {})
    if op == "reserve":
        if mode == "crash_before_apply":
            save(state)
            sys.exit(1)
        amount = int(request["amount"])
        if mode.startswith("deny:"):
            # deny:<code>: a denial the authority answers, nothing held.
            save(state)
            return reply(
                state, mode, op, rid, {"decision": "denied", "code": mode.split(":", 1)[1]}
            )
        if mode == "partial_grant":
            # Applies a hold smaller than asked and says so: Libra must not trust it.
            state["version"] += 1
            holds[rid] = {
                "state": "granted",
                "amount": amount - 1,
                "n": state["version"],
                "seq": 0,
                "final": 0,
            }
            save(state)
            return reply(
                state,
                mode,
                op,
                rid,
                {
                    "decision": "granted",
                    "hold_ref": "hold-" + str(state["version"]),
                    "amount": str(amount - 1),
                    "lease_expires_at": "2026-11-16T14:00:00Z",
                },
            )
        if rid in state["fenced"]:
            result = {"decision": "denied", "code": "request_fenced"}
        elif rid in holds:
            prior = holds[rid]
            result = (
                {"decision": "denied", "code": "insufficient"}
                if prior["state"] == "denied"
                else {
                    "decision": "granted",
                    "hold_ref": "hold-" + str(prior["n"]),
                    "amount": str(prior["amount"]),
                    "lease_expires_at": "2026-11-16T14:00:00Z",
                }
            )
        else:
            remaining = (
                state["limit"] - state["spent_settled"] - state["spent_other"] - held(state)
            )
            if amount > remaining:
                holds[rid] = {"state": "denied", "amount": amount, "n": 0}
                result = {"decision": "denied", "code": "insufficient"}
            else:
                state["version"] += 1
                holds[rid] = {
                    "state": "granted",
                    "amount": amount,
                    "n": state["version"],
                    "seq": 0,
                    "final": 0,
                }
                result = {
                    "decision": "granted",
                    "hold_ref": "hold-" + str(state["version"]),
                    "amount": str(amount),
                    "lease_expires_at": "2026-11-16T14:00:00Z",
                }
        save(state)
        if mode == "apply_then_crash":
            sys.exit(1)
        return reply(state, mode, op, rid, result)
    if op == "settle":
        hold = holds.get(rid)
        if hold is None or hold["state"] == "denied":
            save(state)
            return error("invalid", "never")
        actual = int(request["actual"])
        seq = int(request["seq"])
        # What the daemon actually sent, so a test can hold it to the contract.
        hold.setdefault("settles", []).append(
            {
                "seq": seq,
                "actual": actual,
                "basis": request.get("basis"),
                "usage_known": request.get("usage_known"),
            }
        )
        if hold["state"] == "released":
            result = {"state": "already_final", "final": "0", "version": str(state["version"])}
        elif hold["state"] == "granted":
            state["version"] += 1
            hold.update(state="settled", seq=seq, final=actual)
            state["spent_settled"] += actual
            result = {"state": "settled", "final": str(actual), "version": str(state["version"])}
        elif seq > hold["seq"]:
            state["version"] += 1
            state["spent_settled"] += actual - hold["final"]
            hold.update(seq=seq, final=actual)
            result = {"state": "settled", "final": str(actual), "version": str(state["version"])}
        elif seq == hold["seq"]:
            result = {"state": "settled", "final": str(hold["final"]), "version": str(state["version"])}
        else:
            result = {"state": "already_final", "final": str(hold["final"]), "version": str(state["version"])}
        save(state)
        return reply(state, mode, op, rid, result)
    if op == "release":
        hold = holds.get(rid)
        if hold is None:
            state["fenced"].append(rid)
            result = {"state": "unknown_request"}
        elif hold["state"] == "granted":
            state["version"] += 1
            hold["state"] = "released"
            result = {"state": "released"}
        else:
            result = {"state": "already_final"}
        save(state)
        return reply(state, mode, op, rid, result)
    if op == "get":
        hold = holds.get(rid)
        if hold is None:
            state["fenced"].append(rid)
            result = {"state": "unknown"}
        elif hold["state"] == "granted" and control.get("lapse"):
            result = {"state": "lapsed"}
        elif hold["state"] == "granted":
            result = {"state": "granted", "amount": str(hold["amount"])}
        elif hold["state"] == "settled":
            result = {"state": "settled", "final": str(hold["final"])}
        else:
            result = {"state": hold["state"]}
        save(state)
        return reply(state, mode, op, rid, result)
    if op == "charge":
        if rid not in state["charges"]:
            state["version"] += 1
            state["charges"][rid] = int(request["amount"])
            state["spent_settled"] += int(request["amount"])
        save(state)
        return reply(
            state,
            mode,
            op,
            rid,
            {"state": "charged", "version": str(state["version"]), "window_id": WINDOW["id"]},
        )
    save(state)
    return error("invalid", "never")


def main():
    request = json.load(sys.stdin)
    lock = open(STATE + ".lock", "a+")
    fcntl.flock(lock, fcntl.LOCK_EX)
    state = load(
        STATE,
        {
            "limit": 50000,
            "spent_settled": 0,
            "spent_other": 0,
            "version": 1,
            "holds": {},
            "fenced": [],
            "charges": {},
            "calls": {},
            "log": [],
        },
    )
    control = load(CONTROL, {})
    handle(request, state, control.get("mode", "ok"), control)


main()
