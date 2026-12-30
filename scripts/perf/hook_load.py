#!/usr/bin/env python3
"""Drive the real libra-governor hook binaries against an ISOLATED state dir.

HORO-3169 evidence harness. Never point --state-dir at the live state dir (the script refuses).

Usage: seed an isolated state dir (a fresh ledger plus, for a realistic load, a COPY of real
`receipts` rows), then run the same command against each binary being compared, back to back:

    scripts/perf/hook_load.py --bin <libra-governor> --state-dir <isolated dir> \\
        --clients 8 --calls 25 --tag <label> --stop-daemon

It prints one JSON line: per-hook client latency (p50/p90/p99/max, non-zero exits, timeouts),
`drain_s_after_clients` (how long the daemon kept working after the hooks returned, since
ToolInvoked is fire-and-forget) and `daemon_cpu_s`. Compare the same host load for each binary.

Per client: one `hook user-prompt-submit` (Preflight), then --calls `hook post-tool-use`
(ToolInvoked), tool names rotated so no PossibleToolLoop streak forms. Every call is timed and
its exit status recorded. The daemon's CPU seconds are read from `ps` before and after.
"""
import argparse, json, os, statistics, subprocess, sys, tempfile, threading, time


def cpu_seconds(pid):
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    if not out:
        return None
    # [dd-]hh:mm:ss.xx or mm:ss.xx
    days = 0
    if "-" in out:
        d, out = out.split("-", 1)
        days = int(d)
    parts = [float(p) for p in out.split(":")]
    while len(parts) < 3:
        parts.insert(0, 0.0)
    return days * 86400 + parts[0] * 3600 + parts[1] * 60 + parts[2]


def pct(values, p):
    if not values:
        return None
    s = sorted(values)
    return s[min(len(s) - 1, int(round(p / 100.0 * (len(s) - 1))))]


def run_hook(binary, env, args, payload, timeout):
    t0 = time.monotonic()
    try:
        r = subprocess.run([binary] + args, input=payload.encode(), env=env,
                           capture_output=True, timeout=timeout)
        dt = time.monotonic() - t0
        return dt, r.returncode, r.stderr[-200:].decode(errors="replace")
    except subprocess.TimeoutExpired:
        return time.monotonic() - t0, "timeout", ""


def client(idx, args, env, results, lock):
    repo = tempfile.mkdtemp(prefix=f"p0-repo{idx}-")
    with open(os.path.join(repo, "Cargo.toml"), "w") as f:
        f.write('[package]\nname = "x"\nversion = "0.0.0"\n')
    session = f"p0-{args.tag}-{idx}-{os.getpid()}"
    rows = []
    dt, rc, err = run_hook(args.bin, env, ["hook", "user-prompt-submit"],
                           json.dumps({"session_id": session, "cwd": repo, "prompt": "fix the login bug"}),
                           args.timeout)
    rows.append(("preflight", dt, rc, err))
    tools = ["Read", "Edit", "Grep", "Glob", "Write", "Bash", "WebFetch"]
    for i in range(args.calls):
        dt, rc, err = run_hook(args.bin, env, ["hook", "post-tool-use"],
                               json.dumps({"session_id": session, "cwd": repo, "tool_name": tools[i % len(tools)]}),
                               args.timeout)
        rows.append(("post_tool_use", dt, rc, err))
    with lock:
        results.extend(rows)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--state-dir", required=True)
    ap.add_argument("--clients", type=int, default=1)
    ap.add_argument("--calls", type=int, default=20)
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--tag", default="run")
    ap.add_argument("--stop-daemon", action="store_true")
    args = ap.parse_args()
    if os.path.realpath(args.state_dir).startswith(os.path.realpath(os.path.expanduser("~/.local/state/libra-governor"))):
        sys.exit("refusing to run against the live state dir")

    home = tempfile.mkdtemp(prefix="p0-home-")
    env = dict(os.environ, LIBRA_GOVERNOR_STATE_DIR=args.state_dir, HOME=home)

    # Warm: start the daemon and let it open the ledger (excluded from the numbers).
    run_hook(args.bin, env, ["hook", "user-prompt-submit"],
             json.dumps({"session_id": "p0-warm", "cwd": home, "prompt": "warm"}), 120)
    pid = None
    try:
        pid = json.load(open(os.path.join(args.state_dir, "daemon.pid")))["pid"]
    except Exception:
        pass
    cpu0 = cpu_seconds(pid) if pid else None
    t0 = time.monotonic()

    results, lock, threads = [], threading.Lock(), []
    for i in range(args.clients):
        th = threading.Thread(target=client, args=(i, args, env, results, lock))
        th.start()
        threads.append(th)
    for th in threads:
        th.join()
    wall = time.monotonic() - t0
    # Hooks do not wait for ToolInvoked (fire-and-forget), so the daemon may still be draining a
    # backlog when the clients return. Wait until its CPU is flat for 2 s (max 180 s) and report
    # how long that took: that, plus total CPU seconds, is the real cost of the run.
    drain_t0 = time.monotonic()
    last, flat_since = cpu_seconds(pid) if pid else None, time.monotonic()
    while pid and time.monotonic() - drain_t0 < 180:
        time.sleep(0.5)
        cur = cpu_seconds(pid)
        if cur is None:
            break
        if cur - last > 0.02:
            last, flat_since = cur, time.monotonic()
        elif time.monotonic() - flat_since >= 2.0:
            break
    drain_s = (flat_since - drain_t0) if pid else 0.0
    cpu1 = last if pid else None

    summary = {"tag": args.tag, "bin": os.path.basename(args.bin), "clients": args.clients,
               "calls_per_client": args.calls, "wall_s": round(wall, 2), "drain_s_after_clients": round(max(0.0, drain_s), 2),
               "daemon_cpu_s": None if cpu0 is None or cpu1 is None else round(cpu1 - cpu0, 2),
               "load_avg": os.getloadavg()}
    for kind in ("preflight", "post_tool_use"):
        rs = [r for r in results if r[0] == kind]
        lat = [r[1] * 1000 for r in rs]
        summary[kind] = {
            "n": len(rs),
            "p50_ms": round(pct(lat, 50), 1) if lat else None,
            "p90_ms": round(pct(lat, 90), 1) if lat else None,
            "p99_ms": round(pct(lat, 99), 1) if lat else None,
            "max_ms": round(max(lat), 1) if lat else None,
            "nonzero_exit": sum(1 for r in rs if r[2] not in (0,)),
            "timeouts": sum(1 for r in rs if r[2] == "timeout"),
            "over_2s": sum(1 for x in lat if x > 2000),
        }
    # Daemon-side signal: client hang-ups the daemon logged during the run.
    try:
        log = open(os.path.join(args.state_dir, "daemon.log"), errors="replace").read()
        summary["daemon_log_broken_pipe_total"] = log.count("Broken pipe")
    except Exception:
        pass
    print(json.dumps(summary))
    if args.stop_daemon:
        subprocess.run([args.bin, "daemon", "stop"], env=env, capture_output=True)


if __name__ == "__main__":
    main()
