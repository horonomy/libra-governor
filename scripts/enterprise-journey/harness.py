"""Black-box harness for the enterprise golden journey (HORO-2570 P11).

Everything here drives ONE prebuilt `libra-governor` binary through its real
operator surface (CLI subcommands, the daemon process, the hook entry points)
against the sample fictional authority in examples/corporate-budget-connector.
Nothing links against Libra crates and nothing touches the network beyond
127.0.0.1. No secret is read or printed: the only "token" is the sample
service's fictional fixture string.
"""
import datetime
import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SAMPLE = os.path.join(REPO, "examples", "corporate-budget-connector")
GUARANTEE = "admission-bounded-cooperative-authority-reserved"
REG_ID = "journey-reg"
MODEL = "journey-model"
# $100 per million tokens: one cent per 100 input tokens, so a transcript's
# priced amount is exactly tokens / 100 cents.
PRICING = {MODEL: {k: 100.0 for k in (
    "input_usd_per_mtok", "cache_creation_input_usd_per_mtok",
    "cache_read_input_usd_per_mtok", "output_usd_per_mtok")}}
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def find_python():
    for candidate in ("/opt/homebrew/bin/python3", "/usr/local/bin/python3",
                      "/Library/Developer/CommandLineTools/usr/bin/python3", "/usr/bin/python3"):
        if os.path.isfile(candidate):
            return candidate
    found = shutil.which("python3")
    if not found:
        raise RuntimeError("python3 is required")
    return found


def company_segment(line):
    """The `budget company ...` part of a statusline, so unrelated segments cannot add a WARN."""
    i = line.find("budget company")
    return line[i:] if i >= 0 else ""


def now_iso(delta_ms=0):
    t = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(milliseconds=delta_ms)
    return t.strftime("%Y-%m-%dT%H:%M:%S.") + "%03dZ" % (t.microsecond // 1000)


# --------------------------------------------------------------------------
# results


class Scenario:
    def __init__(self, sid, title):
        self.id, self.title = sid, title
        self.checks, self.commands, self.notes = [], [], []
        self.status, self.error = "NOT_RUN", None
        self.binary_sha_start = self.binary_sha_end = None

    def check(self, ok, desc, **evidence):
        self.checks.append({"desc": desc, "ok": bool(ok), "evidence": evidence})
        return bool(ok)

    def note(self, text):
        self.notes.append(text)

    def finish(self):
        if self.error is not None or any(not c["ok"] for c in self.checks):
            self.status = "FAIL"
        elif self.checks:
            self.status = "PASS"
        return self.status

    def as_dict(self):
        return {"id": self.id, "title": self.title, "status": self.status, "error": self.error,
                "binary_sha256_start": self.binary_sha_start, "binary_sha256_end": self.binary_sha_end,
                "checks": self.checks, "commands": self.commands, "notes": self.notes}


class Results:
    def __init__(self, binary):
        self.binary = binary
        self.scenarios = []
        self.started = time.time()
        self.sha_start = sha256_file(binary)

    def add(self, scenario):
        self.scenarios.append(scenario)

    def document(self):
        sha_end = sha256_file(self.binary)
        shas = {self.sha_start, sha_end}
        for s in self.scenarios:
            shas.update(x for x in (s.binary_sha_start, s.binary_sha_end) if x)
        counts = {k: sum(1 for s in self.scenarios if s.status == k) for k in ("PASS", "FAIL", "NOT_RUN")}
        return {
            "schema": "libra.enterprise-journey/1", "guarantee_label": GUARANTEE,
            "started_unix": self.started, "finished_unix": time.time(),
            "binary": {"path": self.binary, "sha256_start": self.sha_start, "sha256_end": sha_end,
                       "same_binary_for_every_scenario": len(shas) == 1},
            "summary": counts, "scenarios": [s.as_dict() for s in self.scenarios],
        }

    def human(self, doc):
        lines = ["Enterprise golden journey (%s)" % GUARANTEE,
                 "binary sha256 start %s" % doc["binary"]["sha256_start"],
                 "binary sha256 end   %s (same for every scenario: %s)" % (
                     doc["binary"]["sha256_end"], doc["binary"]["same_binary_for_every_scenario"]), ""]
        for s in doc["scenarios"]:
            lines.append("[%s] %s: %s" % (s["status"], s["id"], s["title"]))
            for c in s["checks"]:
                lines.append("    %s %s" % ("ok  " if c["ok"] else "FAIL", c["desc"]))
                if not c["ok"] or c["evidence"]:
                    lines.append("         evidence: %s" % json.dumps(c["evidence"], sort_keys=True)[:400])
            if s["error"]:
                lines.append("    ERROR: " + s["error"].strip().splitlines()[-1])
            for n in s["notes"]:
                lines.append("    note: " + n)
            lines.append("    commands: %d, exit codes: %s" % (
                len(s["commands"]), sorted({c["rc"] for c in s["commands"]}, key=lambda rc: (rc is None, rc or 0))))
        lines += ["", "summary: %s" % json.dumps(doc["summary"])]
        return "\n".join(lines) + "\n"


def run_scenario(results, sid, title, fn):
    scenario = Scenario(sid, title)
    scenario.binary_sha_start = sha256_file(results.binary)
    try:
        fn(scenario)
    except Exception:  # a crashed scenario is a FAIL with the traceback, never a pass
        scenario.error = traceback.format_exc()
    scenario.binary_sha_end = sha256_file(results.binary)
    scenario.check(scenario.binary_sha_start == scenario.binary_sha_end == results.sha_start,
                   "the same binary (sha256) served this scenario as the whole run",
                   sha256=scenario.binary_sha_end)
    scenario.finish()
    results.add(scenario)
    return scenario


# --------------------------------------------------------------------------
# world: one authority + N Libra installations


def wait_for(cond, timeout, interval=0.2):
    end = time.time() + timeout
    while True:
        value = cond()
        if value:
            return value
        if time.time() >= end:
            return None
        time.sleep(interval)


def http_json(url, body=None, timeout=5):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method="POST" if body is not None else "GET",
                                 headers={"Content-Type": "application/json"})
    with OPENER.open(req, timeout=timeout) as resp:
        return json.loads(resp.read())


class Node:
    """One Libra installation: its own state dir, daemon process and installation id."""

    def __init__(self, world, index):
        self.world, self.index = world, index
        self.state_dir = os.path.join(world.root, "n%d" % index)
        os.makedirs(self.state_dir, mode=0o700)
        self.home = os.path.join(world.root, "home%d" % index)
        os.makedirs(self.home, mode=0o700)
        self.cwd = os.path.join(world.root, "work%d" % index)
        os.makedirs(self.cwd, mode=0o700)
        self.proc = None
        self.hold = world.hold

    # -- process env and commands -----------------------------------------
    def env(self):
        return {"PATH": "/usr/bin:/bin", "HOME": self.home, "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
                "LIBRA_GOVERNOR_STATE_DIR": self.state_dir, "LIBRA_GOVERNOR_NO_AUTOSPAWN": "1"}

    def run(self, args, stdin=None, timeout=60):
        argv = [self.world.binary] + list(args)
        started = time.time()
        proc = subprocess.run(argv, input=stdin, capture_output=True, text=True, timeout=timeout,
                              env=self.env(), cwd=self.cwd)
        secs = round(time.time() - started, 3)
        entry = {"node": self.index, "cmd": "$BIN " + " ".join(args), "rc": proc.returncode, "secs": secs,
                 "stdout": proc.stdout[:300], "stderr": proc.stderr[:300]}
        self.world.record(entry)
        return proc.returncode, proc.stdout, proc.stderr, secs

    def cb(self, *args, **kw):
        return self.run(["corporate-budget"] + list(args), **kw)

    # -- config ------------------------------------------------------------
    def config_path(self):
        return os.path.join(self.state_dir, "shared-budget.json")

    def write_config(self, block=True, hold=None):
        doc = {"schema_version": 1, "monthly_cap_usd_cents": 50000, "time_zone": "UTC",
               "turn_hold_usd_cents": hold or self.hold, "pricing_overrides": PRICING}
        if block:
            doc["enterprise"] = {"registration_id": REG_ID}
        tmp = self.config_path() + ".tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as fh:
            json.dump(doc, fh)
        os.replace(tmp, self.config_path())

    def write_codex_marker(self, present=True):
        path = os.path.join(self.state_dir, "shared-budget.codex")
        if present:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
            os.close(fd)
        elif os.path.exists(path):
            os.remove(path)

    # -- registration flow (the real operator surface) ----------------------
    def register_args(self):
        w = self.world
        # -I -S: isolated, fast start-up (the connector call has a 1.5 s deadline)
        return ["register", "--registration-id", REG_ID, "--connector-id", "org.journey.connector",
                "--connector-version", "1.0.0", "--executable", w.python,
                "--arg", "-I", "--arg", "-S", "--arg", w.wrapper, "--arg", "--config", "--arg", w.connector_json,
                "--arg", "--control", "--arg", w.control_path, "--arg", "--log", "--arg", w.call_log,
                "--runtime-file", w.wrapper, "--runtime-file", w.connector_py,
                "--runtime-file", w.connector_json,
                "--authority-id", "acme-budget-api", "--pool-fingerprint", "acme-eng",
                "--pool-alias", "ai-coding-usd", "--amount-basis", "libra-list-price-equivalent-usd",
                "--endpoint-owner", "journey@example.invalid", "--consented-by", "journey-operator",
                "--consent-reference", "journey-run", "--lease-secs", str(w.lease),
                "--timeout-ms", "1500", "--max-staleness-secs", str(w.max_staleness)]

    def preview_fingerprint(self):
        rc, out, err, _ = self.cb("approve", REG_ID)
        fp = None
        for line in out.splitlines():
            if "measurement fingerprint:" in line:
                fp = line.split(":", 1)[1].strip()
        return rc, fp

    def onboard(self):
        """register + approve (preview, then --yes --expect). Raises on any unexpected exit."""
        rc, out, err, _ = self.cb(*self.register_args())
        if rc != 0:
            raise RuntimeError("register failed rc=%s %s" % (rc, err[:200]))
        self.approve()

    def approve(self):
        rc, fp = self.preview_fingerprint()
        if rc != 3 or not fp:
            raise RuntimeError("approve preview rc=%s fp=%s" % (rc, fp))
        rc, out, err, _ = self.cb("approve", REG_ID, "--yes", "--expect", fp)
        if rc != 0:
            raise RuntimeError("approve --yes failed rc=%s %s" % (rc, err[:200]))

    def installation_id(self):
        path = os.path.join(self.state_dir, "corporate-budget", "installation_id")
        try:
            with open(path, encoding="utf-8") as fh:
                return fh.read().strip()
        except OSError:
            ent = (self.status() or {}).get("enterprise") or {}
            return ent.get("installation_id")

    # -- daemon ------------------------------------------------------------
    def sock(self):
        return os.path.join(self.state_dir, "daemon.sock")

    def listening(self):
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(1)
        try:
            s.connect(self.sock())
            return True
        except OSError:
            return False
        finally:
            s.close()

    def start(self):
        out = open(os.path.join(self.state_dir, "daemon.stdio"), "ab")
        self.proc = subprocess.Popen([self.world.binary, "daemon", "run"], env=self.env(), cwd=self.cwd,
                                     stdout=out, stderr=out, stdin=subprocess.DEVNULL,
                                     start_new_session=True)
        self.world.record({"node": self.index, "cmd": "$BIN daemon run (background)", "rc": None, "secs": 0})
        if not wait_for(self.listening, 60):
            raise RuntimeError("daemon %d never listened" % self.index)

    def stop(self):
        rc, out, err, _ = self.run(["daemon", "stop"])
        if self.proc is not None:
            try:
                self.proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.kill()
        self.proc = None
        return rc

    def kill(self):
        if self.proc is not None:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except OSError:
                pass
            self.proc.wait()
            self.proc = None
            self.world.record({"node": self.index, "cmd": "SIGKILL daemon process group", "rc": None, "secs": 0})

    def restart(self):
        self.stop()
        self.start()

    # -- hooks (the entry points a Claude Code / Codex host would call) -----
    def hook(self, name, payload, codex=False, timeout=30):
        group = "codex-hook" if codex else "hook"
        rc, out, err, secs = self.run([group, name], stdin=json.dumps(payload), timeout=timeout)
        return rc, out, secs

    def admit(self, session, prompt_id=None, codex=False, turn_id=None):
        payload = {"session_id": session, "cwd": self.cwd, "prompt": "journey prompt",
                   "hook_event_name": "UserPromptSubmit"}
        if prompt_id:
            payload["prompt_id"] = prompt_id
        if codex:
            payload["turn_id"] = turn_id or "turn-1"
        rc, out, secs = self.hook("user-prompt-submit", payload, codex=codex)
        return classify_admit(rc, out, secs)

    def check_tool(self, session):
        rc, out, _ = self.hook("pre-tool-use", {"session_id": session, "tool_name": "Bash",
                                                "hook_event_name": "PreToolUse"})
        denied = False
        try:
            denied = json.loads(out)["hookSpecificOutput"]["permissionDecision"] == "deny"
        except (ValueError, KeyError, TypeError):
            pass
        return {"denied": denied, "rc": rc, "stdout": out.strip()[:300]}

    def stop_turn(self, session, transcript=None):
        payload = {"session_id": session, "model": MODEL, "hook_event_name": "Stop"}
        if transcript:
            payload["transcript_path"] = transcript
        return self.hook("stop", payload)

    def subagent_stop(self, session, path, agent_id):
        return self.hook("subagent-stop", {"session_id": session, "agent_id": agent_id,
                                           "agent_transcript_path": path,
                                           "hook_event_name": "SubagentStop"})

    def nudge(self):
        """A SessionEnd for an unused lane: a request that finishes work, so the daemon runs one
        bounded reconciler call after it (server.rs `reconcile_after`)."""
        return self.hook("session-end", {"session_id": "jrn-nudge", "hook_event_name": "SessionEnd",
                                         "transcript_path": self.world.empty_transcript})

    # -- reads ---------------------------------------------------------------
    def status(self):
        rc, out, err, _ = self.run(["shared-budget", "status", "--json"])
        try:
            return json.loads(out)
        except ValueError:
            return None

    def doctor(self):
        rc, out, err, _ = self.run(["doctor", "--json"])
        try:
            doc = json.loads(out)
        except ValueError:
            return {}, out
        return {f.get("id"): f.get("severity") for f in doc.get("findings", [])}, out

    def statusline(self):
        rc, out, err, _ = self.run(["statusline"], stdin=json.dumps({}))
        return out.strip()

    def local_amounts(self):
        st = self.status() or {}
        return st.get("amounts_usd_cents") or {}

    def write_transcript(self, session, cents, name="main"):
        path = os.path.join(self.cwd, "%s-%s.jsonl" % (session, name))
        usage = {"input_tokens": int(cents) * 100, "cache_creation_input_tokens": 0,
                 "cache_read_input_tokens": 0, "output_tokens": 0,
                 "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0}}
        base = {"sessionId": session, "isSidechain": False}
        lines = [dict(base, type="user", timestamp=now_iso(), message={"role": "user", "content": "x"}),
                 dict(base, type="assistant", timestamp=now_iso(2), apiBlockIndex=0,
                      message={"id": "msg_%s_%s" % (session, name), "model": MODEL, "role": "assistant",
                               "usage": usage})]
        with open(path, "w", encoding="utf-8") as fh:
            for line in lines:
                fh.write(json.dumps(line) + "\n")
        return path

    def write_subagent_transcript(self, session, cents, agent_id):
        path = os.path.join(self.cwd, "agent-%s.jsonl" % agent_id)
        usage = {"input_tokens": int(cents) * 100, "cache_creation_input_tokens": 0,
                 "cache_read_input_tokens": 0, "output_tokens": 0,
                 "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0}}
        base = {"sessionId": session, "isSidechain": True, "agentId": agent_id}
        lines = [dict(base, type="user", timestamp=now_iso(), message={"role": "user", "content": "sub"}),
                 dict(base, type="assistant", timestamp=now_iso(2), apiBlockIndex=0,
                      message={"id": "msg_sub_%s" % agent_id, "model": MODEL, "role": "assistant",
                               "usage": usage})]
        with open(path, "w", encoding="utf-8") as fh:
            for line in lines:
                fh.write(json.dumps(line) + "\n")
        return path


def classify_admit(rc, out, secs):
    text = out.strip()
    result = {"rc": rc, "secs": round(secs, 3), "stdout": text[:400], "kind": "admitted", "reason": None}
    parsed = True
    try:
        obj = json.loads(text.splitlines()[-1]) if text else {}
        if not isinstance(obj, dict):
            parsed = False
            obj = {}
    except ValueError:
        parsed = False
        obj = {}
    if obj.get("decision") == "block":
        reason = obj.get("reason", "")
        result["reason"] = reason
        for needle, kind in (("refused this prompt", "authority_denied"),
                             ("authority is unavailable", "authority_unavailable"),
                             ("budget file is invalid", "config_invalid"),
                             ("shared monthly budget exhausted", "cap_exhausted"),
                             ("daemon unreachable", "daemon_unreachable"),
                             ("unusable answer", "daemon_unusable")):
            if needle in reason:
                result["kind"] = kind
                break
        else:
            result["kind"] = "blocked_other"
    elif rc != 0 or not text or not parsed:
        result["kind"] = "hook_error"
    elif "preflight skipped" in text:
        # the hook's own best-effort fallback (unreadable or unwired payload): not an admission decision
        result["kind"] = "preflight_skipped"
    return result


class World:
    def __init__(self, scenario, name, binary, nodes=1, limit=50000, hold=3000, lease=3600, max_staleness=300):
        self.scenario, self.name, self.binary = scenario, name, binary
        self.hold, self.lease, self.max_staleness, self.limit = hold, lease, max_staleness, limit
        self.root = tempfile.mkdtemp(prefix="lge-", dir="/tmp")
        self.python = find_python()
        self.authority = None
        self.install = os.path.join(self.root, "install")
        os.makedirs(self.install, mode=0o700)
        self.wrapper = os.path.join(self.install, "journey_connector.py")
        self.connector_py = os.path.join(self.install, "connector.py")
        self.connector_json = os.path.join(self.install, "connector.json")
        self.control_path = os.path.join(self.root, "control.json")
        self.call_log = os.path.join(self.root, "calls.jsonl")
        self.token_file = os.path.join(self.install, "token")
        # SessionEnd without a transcript_path never reaches the daemon; an empty one books nothing
        # for a never-admitted lane and still triggers the post-request reconcile call.
        self.empty_transcript = os.path.join(self.root, "empty.jsonl")
        open(self.empty_transcript, "w").close()
        shutil.copyfile(os.path.join(HERE, "journey_connector.py"), self.wrapper)
        shutil.copyfile(os.path.join(SAMPLE, "connector.py"), self.connector_py)
        os.chmod(self.wrapper, 0o644)
        os.chmod(self.connector_py, 0o644)
        fd = os.open(self.token_file, os.O_WRONLY | os.O_CREAT, 0o600)
        with os.fdopen(fd, "w") as fh:
            fh.write("fictional-fixture-token-not-a-credential")
        self.set_control({"mode": "none"})
        self.state_file = os.path.join(self.root, "authority-state.json")
        self.start_authority()
        self.nodes = [Node(self, i) for i in range(nodes)]

    # -- bookkeeping ----------------------------------------------------------
    def record(self, entry):
        self.scenario.commands.append(entry)

    def set_control(self, control):
        tmp = self.control_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(control, fh)
        os.replace(tmp, self.control_path)

    # -- authority ---------------------------------------------------------------
    def start_authority(self):
        self.authority = subprocess.Popen(
            [sys.executable, os.path.join(SAMPLE, "fake_budget_service.py"), "--state-file", self.state_file,
             "--token-file", self.token_file, "--limit-cents", str(self.limit)],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
        line = self.authority.stdout.readline()
        self.port = json.loads(line)["port"]
        self.url = "http://127.0.0.1:%d" % self.port
        with open(self.connector_json, "w", encoding="utf-8") as fh:
            json.dump({"service_url": self.url, "token_file": self.token_file, "timeout_secs": 1.0,
                       "binding": {"authority_id": "acme-budget-api",
                                   "pool": {"account_fingerprint": "acme-eng",
                                            "pool_alias": "ai-coding-usd"}}}, fh)
        os.chmod(self.connector_json, 0o644)

    def fault(self, mode):
        return http_json(self.url + "/admin/fault", {"mode": mode})

    def advance(self, secs):
        return http_json(self.url + "/admin/advance", {"secs": secs})

    def balance(self):
        """The authority's own balance (it applies lapse before answering)."""
        return {k: int(v) for k, v in http_json(self.url + "/admin/state")["balance"].items()}

    def auth_state(self):
        for _ in range(20):
            try:
                with open(self.state_file, encoding="utf-8") as fh:
                    return json.load(fh)
            except (OSError, ValueError):
                time.sleep(0.05)
        raise RuntimeError("authority state unreadable")

    def holds(self, state=None, installation=None):
        out = {}
        for key, hold in self.auth_state()["holds"].items():
            inst, rid = key.split("|", 1)
            if (state is None or hold["state"] == state) and (installation is None or inst == installation):
                out[rid] = dict(hold, installation=inst)
        return out

    def charges(self):
        return self.auth_state()["charges"]

    def calls(self, op=None, rid=None, inst=None):
        entries = []
        try:
            with open(self.call_log, encoding="utf-8") as fh:
                for line in fh:
                    entry = json.loads(line)
                    if (op is None or entry["op"] == op) and (rid is None or entry["rid"] == rid) \
                            and (inst is None or entry["inst"] == inst):
                        entries.append(entry)
        except OSError:
            pass
        return entries

    def call_count(self):
        return len(self.calls())

    def ops_since(self, mark):
        return [c["op"] for c in self.calls()[mark:]]

    # -- drain ----------------------------------------------------------------------
    def drain(self, cond, timeout=240):
        """Wait for `cond` while nudging every running daemon's reconciler (one bounded call per
        nudge); the 60 s heartbeat and the circuit-breaker backoff apply as in production."""
        end = time.time() + timeout
        while time.time() < end:
            if cond():
                return True
            for node in self.nodes:
                if node.proc is not None:
                    node.nudge()
            time.sleep(2)
        return bool(cond())

    def close(self):
        for node in self.nodes:
            node.kill()
        if self.authority is not None:
            try:
                os.killpg(self.authority.pid, signal.SIGKILL)
            except OSError:
                pass
            self.authority.wait()
        shutil.rmtree(self.root, ignore_errors=True)

    def keep_auth_sampler(self, interval=0.02):
        return BalanceSampler(self, interval)


class BalanceSampler:
    """Polls the authority's own balance while a burst runs, to prove the pool is never oversubscribed."""

    def __init__(self, world, interval):
        self.world, self.interval = world, interval
        self.max_held = 0
        self.min_remaining = None
        self.samples = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        while not self._stop.is_set():
            try:
                b = self.world.balance()
                self.max_held = max(self.max_held, b["held_active"])
                self.min_remaining = b["remaining"] if self.min_remaining is None \
                    else min(self.min_remaining, b["remaining"])
                self.samples += 1
            except Exception:
                pass
            time.sleep(self.interval)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._stop.set()
        self._thread.join(timeout=5)


def key_paths(value, prefix=""):
    """Every key path of a JSON value (values ignored), for structural comparison."""
    paths = set()
    if isinstance(value, dict):
        for k, v in value.items():
            paths.add(prefix + "/" + k)
            paths |= key_paths(v, prefix + "/" + k)
    elif isinstance(value, list):
        for v in value:
            paths |= key_paths(v, prefix + "[]")
    return paths
