#!/usr/bin/env python3
"""Controlled FAKE enterprise budget service for the sample connector (HORO-2570).

A single-pool authority (default USD 500 = 50000 cents) that honours the
conformance obligations of docs/corporate-budget/contract.md section 7. It is
a test double, never a real budget system: loopback only, no real credential,
state in one JSON file so restarts and connector upgrade/rollback are testable.

Native API (the connector translates it to the stdio contract):
  POST /v1/<op>   body = request frame without contract_version/op;
                  200 {"envelope":..., "result":...} or HTTP error {"error": code}
  POST /admin/fault   {"mode": <fault>}      fault injection
  POST /admin/advance {"secs": N}            move the service clock forward
  POST /admin/window  {"id": s, "keep_previous_open": bool}
  GET  /admin/state                          balance and counters
"""
import argparse
import hashlib
import hmac
import json
import os
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FAULTS = {
    "none", "unauthenticated", "not_authorized", "wrong_pool", "unavailable",
    "internal", "stale", "commit_then_unavailable", "pool_closed",
}
ACCEPTED_BASES = ["libra-list-price-equivalent-usd"]
LOCAL_EXPIRY = "local_expiry"
FENCE_SECS = 2678400 + 3600
POSITIVE = re.compile(r"^[1-9][0-9]{0,18}\Z")
DECIMAL = re.compile(r"^(0|[1-9][0-9]{0,18})\Z")
STATUS_BY_CODE = {
    "unauthenticated": 401, "not_authorized": 403, "wrong_pool": 404,
    "conflict": 409, "invalid": 400, "unavailable": 503, "internal": 500,
}


class ApiError(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


def _ts(epoch):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))


def _amount(value, pattern=DECIMAL):
    if not isinstance(value, str) or not pattern.match(value):
        raise ApiError("invalid")
    return int(value)


class Authority:
    def __init__(self, state_path, limit_cents=50000, authority_id="acme-budget-api",
                 account_fingerprint="acme-eng", pool_alias="ai-coding-usd",
                 window_id="2026-11", max_hold=10000):
        self.state_path = state_path
        self.authority_id = authority_id
        self.pool = {"account_fingerprint": account_fingerprint, "pool_alias": pool_alias}
        self.max_hold = max_hold
        self.lock = threading.Lock()
        self.fault = "none"
        self.frozen = None
        if os.path.exists(state_path):
            with open(state_path, encoding="utf-8") as fh:
                self.s = json.load(fh)
        else:
            self.s = {
                "limit": limit_cents, "clock_offset": 0, "spent_other": 0,
                "window": {"id": window_id, "open": [window_id]},
                "versions": {window_id: 0}, "holds": {}, "idem": {},
                "charges": [], "fenced": {},
            }
            self._persist()

    # -- helpers (callers hold self.lock) ---------------------------------
    def now(self):
        return time.time() + self.s["clock_offset"]

    def _persist(self):
        tmp = self.state_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(self.s, fh)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, self.state_path)

    def _bump(self, wid):
        self.s["versions"][wid] = self.s["versions"].get(wid, 0) + 1
        return self.s["versions"][wid]

    def _lapse(self):
        now = self.now()
        for hold in self.s["holds"].values():
            if hold["state"] == "granted" and hold["lease_expires"] <= now:
                hold["state"] = "lapsed"
                self._bump(hold["window"])

    def _balance(self):
        wid = self.s["window"]["id"]
        holds = [h for h in self.s["holds"].values() if h["window"] == wid]
        settled = sum(h["final"] for h in holds if h["state"] == "settled")
        settled += sum(h["amount"] for h in holds if h["state"] == "lapsed")
        settled += sum(c["amount"] for c in self.s["charges"] if c["window"] == wid)
        held = sum(h["amount"] for h in holds if h["state"] == "granted")
        other = self.s["spent_other"]
        return {
            "limit": str(self.s["limit"]), "spent_settled": str(settled),
            "held_active": str(held), "spent_other": str(other),
            "remaining": str(self.s["limit"] - settled - other - held),
            "version": str(self.s["versions"].get(wid, 0)),
        }

    def _envelope(self, req, with_balance=True):
        pool = dict(self.pool)
        if self.fault == "wrong_pool":
            pool["pool_alias"] = "some-other-pool"
        env = {
            "authority_id": self.authority_id, "pool": pool,
            "scope": {"kind": "org", "id": "acme", "display": "Acme Engineering"},
            "principal": "inst-" + req["installation_id"][:8], "unit": "usd_cents",
            "window": {"id": self.s["window"]["id"], "kind": "calendar_month", "time_zone": "UTC"},
            "as_of": _ts(self.now()),
        }
        if with_balance:
            if self.fault == "stale" and self.frozen:
                env["balance"], env["as_of"] = self.frozen
            else:
                env["balance"] = self._balance()
        return env

    # -- ops --------------------------------------------------------------
    def _idem(self, req, op, fingerprint, compute):
        key = "%s|%s|%s" % (req["installation_id"], op, req["request_id"])
        seen = self.s["idem"].get(key)
        if seen is not None:
            if seen["fp"] != fingerprint:
                raise ApiError("conflict")
            return seen["result"]
        result = compute()
        self.s["idem"][key] = {"fp": fingerprint, "result": result}
        return result

    def _hold(self, req):
        return self.s["holds"].get("%s|%s" % (req["installation_id"], req["request_id"]))

    def _fence(self, rid):
        self.s["fenced"][rid] = self.now() + FENCE_SECS

    def op_describe(self, req):
        caps = {k: True for k in ("reserve", "settle", "release", "charge", "get")}
        return {"capabilities": caps, "accepted_bases": ACCEPTED_BASES,
                "max_hold": str(self.max_hold)}

    def op_balance(self, req):
        return {}

    def op_reserve(self, req):
        amount = _amount(req.get("amount"), POSITIVE)
        lease = req.get("lease_secs")
        if not isinstance(lease, int) or isinstance(lease, bool) or not 3600 <= lease <= 2678400:
            raise ApiError("invalid")
        rid = req["request_id"]
        fp = [amount, lease, req.get("lane_ref")]
        key = "%s|reserve|%s" % (req["installation_id"], rid)
        seen = self.s["idem"].get(key)
        if seen is not None:
            if seen["fp"] != fp:
                raise ApiError("conflict")
            return seen["result"]
        # Refusals that must not become the id's recorded outcome.
        if self.fault == "pool_closed":
            return {"decision": "denied", "code": "pool_closed"}
        if self.s["fenced"].get(rid, 0) > self.now():
            return {"decision": "denied", "code": "request_fenced"}
        wid = self.s["window"]["id"]
        hold_key = "%s|%s" % (req["installation_id"], rid)
        if amount > self.max_hold:
            result = {"decision": "denied", "code": "amount_too_large"}
        elif int(self._balance()["remaining"]) < amount:
            self.s["holds"][hold_key] = {"state": "denied", "amount": amount, "window": wid, "final": 0}
            result = {"decision": "denied", "code": "insufficient"}
        else:
            expires = self.now() + lease
            self.s["holds"][hold_key] = {"state": "granted", "amount": amount, "window": wid,
                                         "final": 0, "lease_expires": expires}
            self._bump(wid)
            ref = "hold-" + hashlib.sha1(hold_key.encode()).hexdigest()[:12]
            result = {"decision": "granted", "hold_ref": ref, "amount": str(amount),
                      "lease_expires_at": _ts(expires)}
        self.s["idem"][key] = {"fp": fp, "result": result}
        return result

    def op_settle(self, req):
        hold = self._hold(req)
        if hold is None or hold["state"] == "denied":
            raise ApiError("invalid")
        basis = req.get("basis")
        if basis != LOCAL_EXPIRY and basis not in ACCEPTED_BASES:
            raise ApiError("invalid")
        actual = _amount(req.get("actual"))
        seq = req.get("seq")
        if not isinstance(seq, int) or isinstance(seq, bool) or seq < 1:
            raise ApiError("invalid")
        wid = hold["window"]
        if hold["state"] == "released":
            return {"state": "already_final", "final": "0", "version": str(self.s["versions"][wid])}
        content = [actual, req.get("usage_known"), basis, req.get("pricing_version")]
        cur = hold.get("settle")
        if cur is None or seq > cur["seq"]:
            hold["settle"] = {"seq": seq, "content": content}
            hold["final"], hold["state"] = actual, "settled"
            self._bump(wid)
            return {"state": "settled", "final": str(actual), "version": str(self.s["versions"][wid])}
        version = str(self.s["versions"][wid])
        if seq == cur["seq"]:
            if cur["content"] != content:
                raise ApiError("conflict")
            return {"state": "settled", "final": str(cur["content"][0]), "version": version}
        return {"state": "already_final", "final": str(cur["content"][0]), "version": version}

    def op_release(self, req):
        def compute():
            hold = self._hold(req)
            if hold is None:
                self._fence(req["request_id"])
                return {"state": "unknown_request"}
            if hold["state"] in ("granted", "lapsed"):
                hold["state"] = "released"
                self._bump(hold["window"])
                return {"state": "released"}
            return {"state": "already_final"}
        return self._idem(req, "release", [], compute)

    def op_charge(self, req):
        amount = _amount(req.get("amount"))
        basis = req.get("basis")
        if not isinstance(basis, str) or not basis:
            raise ApiError("invalid")
        hint = req.get("event_window_hint")
        fp = [amount, req.get("usage_known"), basis, hint]

        def compute():
            wid = hint if hint in self.s["window"]["open"] else self.s["window"]["id"]
            self.s["charges"].append({"amount": amount, "window": wid})
            return {"state": "charged", "version": str(self._bump(wid)), "window_id": wid}
        return self._idem(req, "charge", fp, compute)

    def op_get(self, req):
        hold = self._hold(req)
        if hold is None:
            self._fence(req["request_id"])
            return {"state": "unknown"}
        state = hold["state"]
        if state == "granted":
            return {"state": "granted", "amount": str(hold["amount"])}
        if state == "settled":
            return {"state": "settled", "final": str(hold["final"])}
        return {"state": state}

    # -- dispatch ---------------------------------------------------------
    def handle(self, op, req, authorized):
        """Return (http_status, body)."""
        with self.lock:
            try:
                return self._handle(op, req, authorized)
            except ApiError as err:
                return STATUS_BY_CODE[err.code], {"error": err.code}

    def _handle(self, op, req, authorized):
        if op not in ("describe", "balance", "reserve", "settle", "release", "charge", "get"):
            raise ApiError("invalid")
        if not authorized or self.fault == "unauthenticated":
            raise ApiError("unauthenticated")
        if self.fault == "not_authorized":
            raise ApiError("not_authorized")
        if self.fault in ("unavailable", "internal"):
            raise ApiError(self.fault)
        if not isinstance(req.get("installation_id"), str) or req.get("unit") != "usd_cents":
            raise ApiError("invalid")
        if req.get("pool") != self.pool:
            raise ApiError("wrong_pool")
        if op in ("reserve", "settle", "release", "charge", "get") and not isinstance(req.get("request_id"), str):
            raise ApiError("invalid")
        self._lapse()
        result = getattr(self, "op_" + op)(req)
        self._persist()
        if self.fault == "commit_then_unavailable" and op not in ("describe", "balance"):
            raise ApiError("unavailable")
        return 200, {"envelope": self._envelope(req, op != "describe"), "result": result}

    def admin(self, path, body):
        with self.lock:
            if path == "/admin/fault":
                if body.get("mode") not in FAULTS:
                    return 400, {"error": "invalid"}
                self.fault = body["mode"]
                if self.fault == "stale":
                    self.frozen = (self._balance(), _ts(self.now() - 7200))
                return 200, {"fault": self.fault}
            if path == "/admin/advance":
                self.s["clock_offset"] += int(body["secs"])
                self._lapse()
                self._persist()
                return 200, {}
            if path == "/admin/window":
                old = self.s["window"]["open"] if body.get("keep_previous_open") else []
                self.s["window"] = {"id": body["id"], "open": old + [body["id"]]}
                self.s["versions"].setdefault(body["id"], 0)
                self._persist()
                return 200, {}
            if path == "/admin/state":
                self._lapse()
                return 200, {"balance": self._balance(), "holds": len(self.s["holds"]),
                             "charges": len(self.s["charges"])}
        return 404, {"error": "invalid"}


def make_handler(authority, token):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def _send(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def _body(self):
            length = int(self.headers.get("Content-Length") or 0)
            if length > 32768:
                raise ValueError("too large")
            raw = self.rfile.read(length) if length else b"{}"
            body = json.loads(raw)
            if not isinstance(body, dict):
                raise ValueError("not an object")
            return body

        def do_GET(self):
            if self.path == "/admin/state":
                self._send(*authority.admin(self.path, {}))
            else:
                self._send(404, {"error": "invalid"})

        def do_POST(self):
            try:
                body = self._body()
            except (ValueError, json.JSONDecodeError):
                return self._send(400, {"error": "invalid"})
            if self.path.startswith("/admin/"):
                return self._send(*authority.admin(self.path, body))
            if not self.path.startswith("/v1/"):
                return self._send(404, {"error": "invalid"})
            supplied = self.headers.get("Authorization", "")
            ok = token is None or hmac.compare_digest(supplied, "Bearer " + token)
            self._send(*authority.handle(self.path[4:], body, ok))
    return Handler


class _Server(ThreadingHTTPServer):
    request_queue_size = 128  # the default backlog of 5 resets bursts of concurrent callers
    daemon_threads = True


class FakeBudgetService:
    """Loopback-only server usable in-process (tests) or via main()."""

    def __init__(self, state_path, token=None, **authority_kwargs):
        self.authority = Authority(state_path, **authority_kwargs)
        self.httpd = _Server(("127.0.0.1", 0), make_handler(self.authority, token))
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)

    def start(self):
        self.thread.start()
        return self

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--state-file", required=True)
    parser.add_argument("--token-file", help="file holding the fictional bearer token")
    parser.add_argument("--limit-cents", type=int, default=50000)
    parser.add_argument("--fault", default="none", choices=sorted(FAULTS))
    args = parser.parse_args()
    token = None
    if args.token_file:
        with open(args.token_file, encoding="utf-8") as fh:
            token = fh.read().strip()
    svc = FakeBudgetService(args.state_file, token=token, limit_cents=args.limit_cents)
    svc.authority.admin("/admin/fault", {"mode": args.fault})
    print(json.dumps({"event": "listening", "host": "127.0.0.1", "port": svc.port}), flush=True)
    try:
        svc.httpd.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
