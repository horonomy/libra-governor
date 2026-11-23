#!/usr/bin/env python3
"""Run the enterprise golden journey against ONE prebuilt libra-governor binary.

usage: journey.py --binary <path> --out <results.json> [--only S1,S2,...]

Writes one machine-readable JSON file and a human summary (<out>.txt, also
printed). Exit 0 only if every scenario that ran is PASS and none is NOT_RUN.
"""
import argparse
import json
import os
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from harness import Results, Scenario, run_scenario  # noqa: E402
from scenarios import SCENARIOS  # noqa: E402


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--only", default="")
    args = parser.parse_args()
    binary = os.path.realpath(args.binary)
    if not os.access(binary, os.X_OK):
        print("binary is not executable: %s" % binary, file=sys.stderr)
        return 2
    wanted = {s for s in args.only.split(",") if s}
    results = Results(binary)
    for sid, title, fn in SCENARIOS:
        if wanted and sid not in wanted:
            skipped = Scenario(sid, title)
            skipped.note("not selected (--only)")
            results.add(skipped)
            continue
        print("running %s: %s" % (sid, title), file=sys.stderr, flush=True)
        run_scenario(results, sid, title, lambda sc, fn=fn: fn(sc, binary))
        print("  -> %s" % results.scenarios[-1].status, file=sys.stderr, flush=True)
    doc = results.document()
    with open(args.out, "w", encoding="utf-8") as fh:
        json.dump(doc, fh, indent=2)
    human = results.human(doc)
    with open(args.out + ".txt", "w", encoding="utf-8") as fh:
        fh.write(human)
    sys.stdout.write(human)
    clean = doc["summary"]["FAIL"] == 0 and doc["summary"]["NOT_RUN"] == 0 \
        and doc["binary"]["same_binary_for_every_scenario"]
    return 0 if clean else 1


if __name__ == "__main__":
    sys.exit(main())
