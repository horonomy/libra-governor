#!/usr/bin/env python3
"""Fault-injecting wrapper around the sample corporate-budget connector (HORO-2570 P11).

Libra launches this exactly as it launches any connector: one request frame on
stdin, one response frame on stdout. It runs the unmodified sample connector
in-process and, only when the journey's control file asks for it, misbehaves
the way a hostile or broken connector would. It adds nothing to the contract
and never touches the authority itself.

Usage: journey_connector.py --config connector.json --control control.json --log calls.jsonl

control.json: {"mode": <mode>, "ops": [<op>, ...], "delay_s": <float>, "token": <str>}
  none               forward untouched (default)
  slow_before        sleep delay_s BEFORE contacting the authority (reply never arrives in time)
  garbage            answer with non-JSON hostile bytes (ANSI + token), authority never contacted
  commit_then_garbage / commit_then_trailing / commit_then_nonzero
                     forward (the authority applies the op), then corrupt the answer
  die_after_commit   forward, then SIGKILL this process before answering
  hang_after_commit  forward, drop a marker file next to the control file, then sleep
Faults apply only to ops listed in "ops" (default: ["reserve"]), so recovery
(get, release) and mirroring (settle, charge) reach the authority unharmed.
"""
import argparse
import importlib.util
import json
import os
import signal
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def load_connector():
    spec = importlib.util.spec_from_file_location("sample_connector", os.path.join(HERE, "connector.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def read_control(path):
    try:
        with open(path, encoding="utf-8") as fh:
            control = json.load(fh)
        return control if isinstance(control, dict) else {}
    except (OSError, ValueError):
        return {}


def log_call(path, entry):
    line = json.dumps(entry, separators=(",", ":")) + "\n"
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(fd, line.encode())
    finally:
        os.close(fd)


def forward(conn, raw, config_path):
    try:
        return conn.run(raw, conn.load_config(config_path))
    except conn.Refusal as err:
        return conn.error_frame(err.code)
    except Exception:
        return conn.error_frame("internal")


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("--config", required=True)
    parser.add_argument("--control", required=True)
    parser.add_argument("--log", required=True)
    args = parser.parse_args(argv)
    raw = sys.stdin.buffer.read(16 * 1024 + 1)
    try:
        request = json.loads(raw)
    except ValueError:
        request = {}
    control = read_control(args.control)
    op = request.get("op")
    mode = control.get("mode", "none")
    faulty = mode != "none" and op in control.get("ops", ["reserve"])
    log_call(args.log, {
        "t": time.time(), "op": op, "rid": request.get("request_id"),
        "inst": request.get("installation_id"), "mode": mode if faulty else "none",
        "frame": raw.decode("utf-8", "replace"),
    })
    conn = load_connector()
    token = str(control.get("token", "HOSTILE-TOKEN"))
    if faulty and mode == "slow_before":
        time.sleep(float(control.get("delay_s", 6)))
    if faulty and mode == "garbage":
        sys.stdout.write("\x1b[31m%s\x1b[0m\x07{not-json" % token)
        sys.stdout.flush()
        return 0
    frame = forward(conn, raw, args.config)
    out = json.dumps(frame, separators=(",", ":")) + "\n"
    if faulty and mode == "die_after_commit":
        os.kill(os.getpid(), signal.SIGKILL)
    if faulty and mode == "hang_after_commit":
        marker = args.control + ".committed"
        with open(marker, "w", encoding="utf-8") as fh:
            json.dump({"pid": os.getpid(), "rid": request.get("request_id")}, fh)
        time.sleep(float(control.get("delay_s", 120)))
        return 0
    if faulty and mode == "commit_then_garbage":
        out = "\x1b]0;%s\x07\x1b[31m%s{" % (token, token)
    elif faulty and mode == "commit_then_trailing":
        out = out.rstrip("\n") + "\n" + token + "\n"
    sys.stdout.write(out)
    sys.stdout.flush()
    if faulty and mode == "commit_then_nonzero":
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
