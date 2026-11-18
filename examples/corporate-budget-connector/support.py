"""Test helpers: a stdlib validator for the contract's JSON schemas and a
harness that runs connector.py against the fake service over loopback."""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
SCHEMA_DIR = os.path.join(HERE, "..", "..", "schemas", "corporate-budget", "0.1")
CONNECTOR = os.path.join(HERE, "connector.py")
INSTALLATION = "7b0f2c1e-3a54-4d1b-9a8e-0c6d2f4e5a10"
POOL = {"account_fingerprint": "acme-eng", "pool_alias": "ai-coding-usd"}
BASIS = "libra-list-price-equivalent-usd"
FICTIONAL_TOKEN = "fictional-fixture-token-not-a-credential"


def load_schema(name):
    with open(os.path.join(SCHEMA_DIR, name), encoding="utf-8") as fh:
        return json.load(fh)


SUPPORTED = {"$ref", "type", "const", "enum", "pattern", "minLength", "maxLength", "minimum",
             "maximum", "maxItems", "items", "properties", "required", "additionalProperties",
             "allOf", "if", "then", "oneOf", "format"}
ANNOTATIONS = {"$schema", "$id", "title", "description", "$defs"}
FORMATS = {
    "date-time": re.compile(r"^\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$"),
    "uuid": re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"),
}


def validate(value, schema, root, path="$"):
    """Return a list of violations. Raises on any schema keyword it does not implement,
    so a schema change can never be silently skipped."""
    unsupported = set(schema) - SUPPORTED - ANNOTATIONS
    if unsupported:
        raise NotImplementedError("unsupported schema keywords %s at %s" % (sorted(unsupported), path))
    if "$ref" in schema:
        node = root
        for part in schema["$ref"].lstrip("#/").split("/"):
            node = node[part]
        return validate(value, node, root, path)
    errs = []
    types = {"object": dict, "string": str, "array": list, "boolean": bool}
    t = schema.get("type")
    if t == "integer":
        if not isinstance(value, int) or isinstance(value, bool):
            return ["%s: not an integer" % path]
    elif t and not isinstance(value, types[t]):
        return ["%s: not a %s" % (path, t)]
    if "const" in schema and value != schema["const"]:
        errs.append("%s: != %r" % (path, schema["const"]))
    if "enum" in schema and value not in schema["enum"]:
        errs.append("%s: %r not in enum" % (path, value))
    if isinstance(value, str):
        if "format" in schema:
            if schema["format"] not in FORMATS:
                raise NotImplementedError("unsupported format " + schema["format"])
            if not FORMATS[schema["format"]].match(value):
                errs.append("%s: %r is not %s" % (path, value, schema["format"]))
        if "pattern" in schema and not re.search(schema["pattern"], value):
            errs.append("%s: %r fails pattern" % (path, value))
        if len(value) > schema.get("maxLength", 1 << 30) or len(value) < schema.get("minLength", 0):
            errs.append("%s: bad length" % path)
    if isinstance(value, int) and not isinstance(value, bool):
        if value < schema.get("minimum", value) or value > schema.get("maximum", value):
            errs.append("%s: out of range" % path)
    if isinstance(value, list):
        if len(value) > schema.get("maxItems", 1 << 30):
            errs.append("%s: too many items" % path)
        for i, item in enumerate(value):
            errs += validate(item, schema.get("items", {}), root, "%s[%d]" % (path, i))
    if isinstance(value, dict):
        props = schema.get("properties", {})
        errs += ["%s: missing %s" % (path, k) for k in schema.get("required", []) if k not in value]
        if schema.get("additionalProperties") is False:
            errs += ["%s: unexpected %s" % (path, k) for k in value if k not in props]
        for k, sub in props.items():
            if k in value:
                errs += validate(value[k], sub, root, "%s.%s" % (path, k))
    for sub in schema.get("allOf", []):
        errs += validate(value, sub, root, path)
    if "if" in schema and not validate(value, schema["if"], root, path):
        errs += validate(value, schema.get("then", {}), root, path)
    if "oneOf" in schema:
        ok = [s for s in schema["oneOf"] if not validate(value, s, root, path)]
        if len(ok) != 1:
            errs.append("%s: matches %d oneOf branches" % (path, len(ok)))
    return errs


def schema_errors(value, name):
    root = load_schema(name)
    return validate(value, root, root)


class Harness:
    """A fake service plus a connector config, in a private temp dir."""

    def __init__(self, service_cls, connector=CONNECTOR, service_token=FICTIONAL_TOKEN, **kw):
        self.tmp = tempfile.mkdtemp(prefix="corp-budget-")
        self.state = os.path.join(self.tmp, "state.json")
        self.token_file = os.path.join(self.tmp, "token")
        with open(os.open(self.token_file, os.O_WRONLY | os.O_CREAT, 0o600), "w") as fh:
            fh.write(FICTIONAL_TOKEN)
        self.service_cls, self.service_token, self.kw = service_cls, service_token, kw
        self.connector = connector
        self.start_service()

    def start_service(self):
        self.service = self.service_cls(self.state, token=self.service_token, **self.kw).start()
        self.config = os.path.join(self.tmp, "connector.json")
        with open(self.config, "w", encoding="utf-8") as fh:
            json.dump({"service_url": "http://127.0.0.1:%d" % self.service.port,
                       "token_file": self.token_file, "timeout_secs": 10.0,
                       "binding": {"authority_id": "acme-budget-api", "pool": POOL}}, fh)

    def stop_service(self):
        self.service.stop()

    def close(self):
        try:
            self.service.stop()
        finally:
            shutil.rmtree(self.tmp, ignore_errors=True)

    def frame(self, op, **fields):
        return dict(contract_version="libra.corporate-budget/0.1", op=op,
                    installation_id=INSTALLATION, pool=POOL, unit="usd_cents", **fields)

    def raw(self, data, config=None, connector=None):
        """Run the connector exactly as Libra would; return (exit code, stdout text)."""
        proc = self.last = subprocess.run(
            [sys.executable, connector or self.connector, "--config", config or self.config],
            input=data, capture_output=True, cwd="/", timeout=30,
            env={"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"})
        return proc.returncode, proc.stdout.decode()

    def call(self, frame, **kw):
        """Send a frame; assert the one-line, exit-0 contract and schema validity."""
        req_errs = schema_errors(frame, "request.schema.json")
        assert not req_errs, req_errs
        code, out = self.raw(json.dumps(frame).encode(), **kw)
        assert code == 0, "exit %s" % code
        assert out.endswith("\n") and out.count("\n") == 1, repr(out)
        resp = json.loads(out)
        errs = schema_errors(resp, "response.schema.json")
        assert not errs, errs
        return resp

    def admin(self, path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request("http://127.0.0.1:%d%s" % (self.service.port, path),
                                     data=data, method="POST" if data else "GET")
        with urllib.request.urlopen(req, timeout=5) as resp:
            return json.loads(resp.read())

    def reserve_id(self):
        return "%s:%s" % (INSTALLATION, uuid.uuid4())

    def reserve(self, amount="1000", rid=None, **kw):
        rid = rid or self.reserve_id()
        return self.call(self.frame("reserve", request_id=rid, amount=amount,
                                    lease_secs=7200, lane_ref="a" * 64), **kw), rid

    def settle(self, rid, actual, seq=1, basis=BASIS, usage_known=True, pricing="p-2026-11"):
        return self.call(self.frame("settle", request_id=rid, seq=seq, actual=actual,
                                    usage_known=usage_known, basis=basis, pricing_version=pricing))

    def balance(self):
        return self.call(self.frame("balance"))["envelope"]["balance"]
