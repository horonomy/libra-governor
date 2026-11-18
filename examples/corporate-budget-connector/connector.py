#!/usr/bin/env python3
"""Sample PRIVATE corporate-budget connector, libra.corporate-budget/0.1 (HORO-2570).

One-shot stdio process: exactly one request frame on stdin, exactly one
response frame on stdout, exit code 0 (an authority refusal is an error frame,
not a non-zero exit). It translates each op to loopback HTTP calls against the
sample fake budget service. Python 3 standard library only.

Libra passes no credential: the bearer token is read from the file named by
`token_file` in this connector's own config (mode 0600 required). Nothing here
is a real integration; a production connector would speak its own authority's
API over TLS.

Usage: connector.py --config /path/to/connector.json
"""
import argparse
import json
import os
import re
import stat
import sys
import urllib.error
import urllib.request
from urllib.parse import urlparse

CONTRACT = "libra.corporate-budget/0.1"
MAX_REQUEST_BYTES = 16 * 1024
MAX_RESPONSE_BYTES = 64 * 1024
UUID = r"[0-9a-f-]{36}"
AMOUNT = re.compile(r"^(0|[1-9][0-9]{0,18})$")
POSITIVE = re.compile(r"^[1-9][0-9]{0,18}$")
HOLD_ID = re.compile("^%s:%s$" % (UUID, UUID))
CHARGE_ID = re.compile("^%s$" % UUID)
CODES = {"unavailable", "unauthenticated", "not_authorized", "wrong_pool", "conflict",
         "invalid", "incompatible", "internal"}
HTTP_CODES = {400: "invalid", 401: "unauthenticated", 403: "not_authorized",
              404: "wrong_pool", 409: "conflict", 503: "unavailable"}
LATER = {"unavailable", "internal"}

BASE = {"contract_version", "op", "installation_id", "pool", "unit"}


def _str(v):
    return isinstance(v, str) and 0 < len(v) <= 128


def _int(lo, hi):
    return lambda v: isinstance(v, int) and not isinstance(v, bool) and lo <= v <= hi


def _re(rx):
    return lambda v: isinstance(v, str) and rx.match(v) is not None


def _bool(v):
    return isinstance(v, bool)


# op -> (required extra fields, optional extra fields); each maps to a checker.
OPS = {
    "describe": ({}, {}),
    "balance": ({}, {}),
    "reserve": ({"request_id": _re(HOLD_ID), "amount": _re(POSITIVE),
                 "lease_secs": _int(3600, 2678400),
                 "lane_ref": _re(re.compile("^[0-9a-f]{64}$"))}, {}),
    "settle": ({"request_id": _re(HOLD_ID), "seq": _int(1, 2147483647),
                "actual": _re(AMOUNT), "usage_known": _bool, "basis": _str,
                "pricing_version": _str}, {}),
    "release": ({"request_id": _re(HOLD_ID)}, {}),
    "charge": ({"request_id": _re(CHARGE_ID), "amount": _re(AMOUNT),
                "usage_known": _bool, "basis": _str}, {"event_window_hint": _str}),
    "get": ({"request_id": _re(HOLD_ID)}, {}),
}


class Refusal(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


def error_frame(code):
    retry = "later" if code in LATER else "never"
    return {"contract_version": CONTRACT, "ok": False, "error": {"code": code, "retry": retry}}


def load_config(path):
    with open(path, encoding="utf-8") as fh:
        cfg = json.load(fh)
    url = urlparse(cfg["service_url"])
    if url.scheme != "http" or url.hostname not in ("127.0.0.1", "localhost"):
        raise Refusal("internal")  # the sample talks to a loopback fake only
    return cfg


def read_token(path):
    mode = stat.S_IMODE(os.stat(path).st_mode)
    if mode & 0o077:
        raise Refusal("unauthenticated")  # credential file must be owner-only
    with open(path, encoding="utf-8") as fh:
        return fh.read().strip()


def validate_request(raw, cfg):
    try:
        req = json.loads(raw)
    except ValueError:
        raise Refusal("invalid")
    if not isinstance(req, dict):
        raise Refusal("invalid")
    if req.get("contract_version") != CONTRACT:
        raise Refusal("incompatible")
    op = req.get("op")
    if op not in OPS:
        raise Refusal("invalid")
    required, optional = OPS[op]
    allowed = BASE | set(required) | set(optional)
    if set(req) - allowed or (BASE | set(required)) - set(req):
        raise Refusal("invalid")
    for name, check in {**required, **optional}.items():
        if name in req and not check(req[name]):
            raise Refusal("invalid")
    if not _re(re.compile("^%s$" % UUID))(req["installation_id"]) or req["unit"] != "usd_cents":
        raise Refusal("invalid")
    pool = req["pool"]
    if not isinstance(pool, dict) or set(pool) != {"account_fingerprint", "pool_alias"} \
            or not all(_str(v) for v in pool.values()):
        raise Refusal("invalid")
    if pool != cfg["binding"]["pool"]:
        raise Refusal("wrong_pool")
    return req


def call_service(cfg, token, req):
    body = {k: v for k, v in req.items() if k not in ("contract_version", "op")}
    http = urllib.request.Request(
        "%s/v1/%s" % (cfg["service_url"].rstrip("/"), req["op"]),
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", "Authorization": "Bearer " + token},
        method="POST")
    try:
        with urllib.request.urlopen(http, timeout=cfg.get("timeout_secs", 1.0)) as resp:
            data = resp.read(MAX_RESPONSE_BYTES + 1)
    except urllib.error.HTTPError as err:
        try:
            code = json.loads(err.read(4096)).get("error")
        except ValueError:
            code = None
        raise Refusal(code if code in CODES else HTTP_CODES.get(err.code, "internal"))
    except (urllib.error.URLError, OSError):
        raise Refusal("unavailable")  # refused, reset, or timed out: outcome unknown
    if len(data) > MAX_RESPONSE_BYTES:
        raise Refusal("internal")
    try:
        out = json.loads(data)
        return out["envelope"], out["result"]
    except (ValueError, KeyError, TypeError):
        raise Refusal("internal")


def check_envelope(cfg, envelope, op):
    b = cfg["binding"]
    if not isinstance(envelope, dict) or envelope.get("authority_id") != b["authority_id"]:
        raise Refusal("wrong_pool")
    if envelope.get("pool") != b["pool"] or envelope.get("unit") != "usd_cents":
        raise Refusal("wrong_pool")
    if (op != "describe") != ("balance" in envelope):
        raise Refusal("internal")


def run(raw, cfg):
    req = validate_request(raw, cfg)
    token = read_token(cfg["token_file"])
    envelope, result = call_service(cfg, token, req)
    check_envelope(cfg, envelope, req["op"])
    frame = {"contract_version": CONTRACT, "ok": True, "op": req["op"]}
    if "request_id" in req:
        frame["request_id"] = req["request_id"]
    frame.update(envelope=envelope, result=result)
    return frame


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--config", required=True)
    args = parser.parse_args(argv)
    try:
        raw = sys.stdin.buffer.read(MAX_REQUEST_BYTES + 1)
        if len(raw) > MAX_REQUEST_BYTES:
            raise Refusal("invalid")
        frame = run(raw, load_config(args.config))
    except Refusal as err:
        frame = error_frame(err.code)
    except Exception:  # never leak details or a traceback into the frame
        frame = error_frame("internal")
    out = json.dumps(frame, separators=(",", ":")) + "\n"
    if len(out.encode()) > MAX_RESPONSE_BYTES:
        out = json.dumps(error_frame("internal")) + "\n"
    sys.stdout.write(out)
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
