"""The nine enterprise journey scenarios (HORO-2570 P11, S9 = R11(f) latency). Each check can fail; a scenario that
cannot establish its precondition fails rather than passing vacuously."""
import json
import os
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor

from harness import (GUARANTEE, REG_ID, World, company_segment, key_paths, wait_for)

POOL = 50000
HOLD = 3000
DEAD_END = "journey-hostile-token-7f3a"


def ent(node):
    """The enterprise status object; a `busy` read (an admission held the runtime) is retried."""
    e = {}
    for _ in range(5):
        e = (node.status() or {}).get("enterprise") or {}
        if e.get("connector_state") != "busy":
            break
        time.sleep(0.5)
    return e


def sequence_ok(ops):
    """One reserve, first; a get before the one release; the reserve is never replayed."""
    return (bool(ops) and ops[0] == "reserve" and ops.count("reserve") == 1 and ops.count("release") == 1
            and "get" in ops and ops.index("get") < ops.index("release"))


def s1_pool_and_approvals(sc, binary):
    w = World(sc, "s1", binary, nodes=1, hold=HOLD)
    try:
        n = w.nodes[0]
        n.write_config()
        bal = w.balance()
        sc.check(bal["limit"] == POOL and bal["remaining"] == POOL,
                 "fictional USD 500 pool (50000 cents) is untouched at the authority", balance=bal)
        rc, out, err, _ = n.cb(*n.register_args())
        sc.check(rc == 0 and "registered" in out, "register exits 0 and says unapproved", rc=rc, out=out.strip()[:120])
        rc, fp = n.preview_fingerprint()
        sc.check(rc == 3 and fp and len(fp) == 32,
                 "approve without --yes previews the measurement and exits 3 (nothing written)", rc=rc, fingerprint=fp)
        rc, out, err, _ = n.cb("approve", REG_ID, "--yes", "--expect", "0" * 32)
        sc.check(rc != 0 and "identity_changed_since_preview" in err,
                 "approve --yes with a wrong --expect fingerprint is refused", rc=rc, err=err.strip()[:160])
        mark = w.call_count()
        rc, out, err, _ = n.cb("approve", REG_ID, "--yes", "--expect", fp)
        sc.check(rc == 0 and "approved" in out, "approve --yes --expect <measured fingerprint> approves", rc=rc)
        mark = w.call_count()
        rc, out, err, _ = n.cb("test", REG_ID, "--json")
        ops = w.ops_since(mark)
        sc.check(rc == 0 and sorted(set(ops)) == ["balance", "describe"],
                 "`test` reaches the authority with describe and balance only (no reserve/settle/release/charge)",
                 rc=rc, ops=ops)
        n.start()
        r = n.admit("jrn-s1-a")
        sc.check(r["kind"] == "admitted", "an admit under the approved registration is granted", result=r["kind"])
        holds = w.holds(state="granted")
        sc.check(len(holds) == 1 and next(iter(holds.values()))["amount"] == HOLD,
                 "the authority holds exactly one USD 30 hold for it", holds=len(holds))
        e = ent(n)
        sc.check(e.get("guarantee") == GUARANTEE and e.get("connector_state") == "ready"
                 and e.get("freshness") == "fresh" and (e.get("balance") or {}).get("limit") == POOL,
                 "status --json shows the enterprise object with the guarantee label, ready connector, fresh authority balance",
                 enterprise={k: e.get(k) for k in ("guarantee", "connector_state", "freshness")})
    finally:
        w.close()


def s2_two_daemons_shared_pool(sc, binary):
    w = World(sc, "s2", binary, nodes=2, hold=HOLD)
    try:
        for n in w.nodes:
            n.write_config()
            n.onboard()
            n.start()
        ids = [n.installation_id() for n in w.nodes]
        sc.check(len(set(ids)) == 2 and all(ids), "two daemons run with two distinct installation ids", ids=ids)
        total, expect = 64, POOL // HOLD
        sessions = [("jrn-s2-%02d" % i, w.nodes[i % 2]) for i in range(total)]
        # 6 in flight per daemon: the accept loop is serial and a hook gives up after 5 s.
        with w.keep_auth_sampler() as sampler, ThreadPoolExecutor(max_workers=12) as pool:
            outcomes = list(pool.map(lambda sn: (sn[0], sn[1].index, sn[1].admit(sn[0])), sessions))
        kinds = {}
        for _, _, r in outcomes:
            kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
        admitted = [(s, i) for s, i, r in outcomes if r["kind"] == "admitted"]
        sc.check(len(admitted) == expect, "exactly floor(pool/hold) = %d admits across both daemons" % expect,
                 admitted=len(admitted), outcomes=kinds)
        sc.check(kinds.get("authority_denied", 0) == total - expect and sum(kinds.values()) == total,
                 "every other admit is denied authority_denied (none unavailable, none admitted locally)",
                 outcomes=kinds)
        granted, denied = w.holds(state="granted"), w.holds(state="denied")
        sc.check(len(granted) == expect and sum(h["amount"] for h in granted.values()) == expect * HOLD
                 and len(denied) == total - expect,
                 "the authority ledger has %d granted holds and %d insufficient denials" % (expect, total - expect),
                 granted=len(granted), denied=len(denied))
        sc.check(sampler.samples > 5 and sampler.max_held <= POOL and (sampler.min_remaining or 0) >= 0,
                 "the authority-side held total never exceeded USD 500 during the burst",
                 max_held=sampler.max_held, min_remaining=sampler.min_remaining, samples=sampler.samples)
        bal = w.balance()
        sc.check(bal["held_active"] == expect * HOLD and bal["remaining"] == POOL - expect * HOLD,
                 "authority balance equals the granted holds (no hold lost)", balance=bal)
        per = []
        for n, inst in zip(w.nodes, ids):
            mine = sum(1 for _, i in admitted if i == n.index)
            auth = len(w.holds(state="granted", installation=inst))
            local = n.local_amounts().get("held")
            per.append({"node": n.index, "admitted": mine, "authority_holds": auth, "status_held": local})
            sc.check(mine == auth and local == mine * HOLD and ent(n).get("unresolved_reserves") == 0,
                     "daemon %d status (held, no unresolved reserves) matches its authority-side holds" % n.index,
                     **per[-1])
    finally:
        w.close()


def s3_settle_charge_overrun(sc, binary):
    w = World(sc, "s3", binary, nodes=1, hold=2000)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        inst = n.installation_id()
        # settle at a measured amount below the hold
        assert n.admit("jrn-s3-a")["kind"] == "admitted"
        rid_a = next(iter(w.holds(state="granted")))
        n.stop_turn("jrn-s3-a", n.write_transcript("jrn-s3-a", 700))
        ok = w.drain(lambda: w.holds().get(rid_a, {}).get("state") == "settled", 240)
        hold_a = w.holds().get(rid_a, {})
        sc.check(ok and hold_a.get("final") == 700,
                 "a measured settle (700 < hold 2000) reaches the authority with the measured amount",
                 hold=hold_a)
        settles = w.calls("settle", rid_a)
        sc.check(len(settles) >= 1 and all(json.loads(c["frame"])["seq"] == 1 for c in settles),
                 "settle was sent with seq=1 (connector calls: %d)" % len(settles), calls=len(settles))
        # a charge row: SubagentStop on a live lane
        assert n.admit("jrn-s3-b")["kind"] == "admitted"
        n.subagent_stop("jrn-s3-b", n.write_subagent_transcript("jrn-s3-b", 500, "a1"), "a1")
        ok = w.drain(lambda: len(w.charges()) >= 1, 240)
        sc.check(ok and [c["amount"] for c in w.charges()] == [500],
                 "a subagent charge (500) reaches the authority exactly once", charges=w.charges())
        # authority-side idempotent replay of the exact frames Libra sent (conformance probe, not Libra)
        before = (w.holds().get(rid_a), list(w.charges()))
        replay = []
        for entry in (settles[-1], w.calls("charge")[-1]):
            proc = subprocess.run([w.python, w.wrapper, "--config", w.connector_json,
                                   "--control", w.control_path, "--log", w.call_log + ".probe"],
                                  input=entry["frame"].encode(), capture_output=True, cwd="/",
                                  env={"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}, timeout=30)
            replay.append(json.loads(proc.stdout)["ok"])
        sc.check(all(replay) and (w.holds().get(rid_a), list(w.charges())) == before,
                 "replaying the settle and charge frames is a no-op at the authority (idempotent)",
                 replay=replay)
        sent_before = (len(w.calls("settle")), len(w.calls("charge")))
        n.restart()
        w.drain(lambda: not ent(n).get("mirror_backlog") and not ent(n).get("unresolved_reserves"), 120)
        sent_after = (len(w.calls("settle")), len(w.calls("charge")))
        sc.check(w.holds().get(rid_a, {}).get("final") == 700 and [c["amount"] for c in w.charges()] == [500]
                 and ent(n).get("rejected_ops") == 0 and sent_after == sent_before,
                 "a daemon restart re-mirrors nothing twice: no settle or charge is re-sent (the authority is "
                 "idempotent, so call counts, not its state, prove it), one charge, no rejected ops",
                 rejected=ent(n).get("rejected_ops"), sent_before=sent_before, sent_after=sent_after)
        sc.note("release mirror: Libra sends `release` only for a hold proved never started (in-doubt recovery); "
                "no operator-surface path releases an acked hold, so it is proved in scenario S4. "
                "seq amend needs a post-expiry settle, which needs the local TTL to elapse: NOT_RUN.")
    finally:
        w.close()
    # over-settle against a pool too small to absorb it
    w = World(sc, "s3b", binary, nodes=1, hold=2000, limit=3000)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        assert n.admit("jrn-s3-o1")["kind"] == "admitted"
        rid = next(iter(w.holds(state="granted")))
        n.stop_turn("jrn-s3-o1", n.write_transcript("jrn-s3-o1", 3500))
        ok = w.drain(lambda: w.holds().get(rid, {}).get("state") == "settled", 240)
        sc.check(ok and w.holds()[rid]["final"] == 3500,
                 "over-settle (actual 3500 > hold 2000) is recorded unclamped at the authority (contract: overrun, never clamped)",
                 hold=w.holds().get(rid))
        bal = w.balance()
        sc.check(bal["remaining"] == 3000 - 3500, "the authority's remaining goes negative (-500)", balance=bal)
        r = n.admit("jrn-s3-o2")
        sc.check(r["kind"] == "authority_denied", "a later admit is denied by the authority", result=r["kind"])
        rem = (ent(n).get("balance") or {}).get("remaining")
        sc.check(rem is not None and rem < 0, "status shows the authority's negative remaining", remaining=rem)
    finally:
        w.close()


def s4_crash_mid_reserve(sc, binary):
    w = World(sc, "s4", binary, nodes=1, hold=HOLD)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        inst = n.installation_id()
        # connector SIGKILLed after the authority applied the reserve and before it answered
        w.set_control({"mode": "die_after_commit", "ops": ["reserve"]})
        r = n.admit("jrn-s4-conn")
        w.set_control({"mode": "none"})
        granted = w.holds(state="granted")
        sc.check(r["kind"] == "authority_unavailable" and len(granted) == 1,
                 "connector killed mid-reserve: the prompt is denied and the authority holds an orphan grant",
                 result=r["kind"], granted=len(granted))
        rid = next(iter(granted)) if granted else None
        sc.check(ent(n).get("breaker_open") is True and ent(n).get("unresolved_reserves") == 1,
                 "status reports the open breaker and one unresolved reserve", enterprise={
                     k: ent(n).get(k) for k in ("breaker_open", "unresolved_reserves")})
        ok = w.drain(lambda: w.holds().get(rid, {}).get("state") == "released", 300)
        ops = [c["op"] for c in w.calls(rid=rid)]
        sc.check(ok and sequence_ok(ops),
                 "recovery is get then release; the reserve is never replayed", ops=ops)
        sc.check(w.balance()["held_active"] == 0 and ent(n).get("unresolved_reserves") == 0,
                 "authority held total returned to the truth (0) and nothing is unresolved", balance=w.balance())
        # daemon SIGKILLed after the authority applied the reserve and before the connector answered
        marker = w.control_path + ".committed"
        seen = in_flight = False
        box, info = {}, {}
        for attempt in range(3):
            if os.path.exists(marker):
                os.remove(marker)
            w.set_control({"mode": "hang_after_commit", "ops": ["reserve"], "delay_s": 120})
            box = {}
            t = threading.Thread(target=lambda a=attempt: box.update(r=n.admit("jrn-s4-d%d" % a)))
            t.start()
            seen = bool(wait_for(lambda: os.path.exists(marker), 20, 0.01))
            in_flight = t.is_alive()
            if seen and in_flight:
                n.kill()
            t.join(timeout=30)
            try:
                with open(marker, encoding="utf-8") as fh:
                    info = json.load(fh)
                os.kill(info["pid"], 9)
            except (OSError, ValueError, KeyError):
                pass
            if seen and in_flight:
                break
            # the daemon's own 1.5 s deadline won the race: retry on a fresh lane
        sc.check(seen and in_flight, "the daemon was killed while the reserve was in flight (before any answer)",
                 attempt=attempt, hook=box.get("r", {}).get("kind"))
        w.set_control({"mode": "none"})
        rid2 = info.get("rid")
        sc.check(w.holds().get(rid2, {}).get("state") == "granted", "the authority granted that hold before the crash",
                 state=w.holds().get(rid2, {}).get("state"))
        n.start()
        sc.check(n.local_amounts().get("held") == 0,
                 "after restart the unknown-outcome reserve's local hold is released before any new admit",
                 amounts=n.local_amounts())
        ok = w.drain(lambda: w.holds().get(rid2, {}).get("state") == "released", 300)
        ops = [c["op"] for c in w.calls(rid=rid2)]
        sc.check(ok and sequence_ok(ops),
                 "after the daemon crash the reserve is likewise recovered by get then release, never replayed", ops=ops)
        w.drain(lambda: w.balance()["held_active"] == 0, 300)
        sc.check(w.balance()["held_active"] == 0, "authority held total is 0 again", balance=w.balance())
    finally:
        w.close()


def s5_lease_lapse(sc, binary):
    w = World(sc, "s5", binary, nodes=1, hold=HOLD)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        assert n.admit("jrn-s5-a", prompt_id="p1")["kind"] == "admitted"
        rid1 = next(iter(w.holds(state="granted")))
        w.advance(3700)
        bal = w.balance()
        sc.check(bal["spent_settled"] == HOLD and bal["held_active"] == 0
                 and w.holds()[rid1]["state"] == "lapsed",
                 "past the lease the authority lapses the hold into a provisional charge (counted once, not released)",
                 balance=bal)
        chk = n.check_tool("jrn-s5-a")
        sc.check(chk["rc"] == 0 and not chk["denied"],
                 "a mid-turn PreToolUse on the lapsed hold is still admitted (hook exits 0, no deny)", check=chk)
        n.stop_turn("jrn-s5-a")
        ok = w.drain(lambda: w.holds().get(rid1, {}).get("state") == "settled", 240)
        bal = w.balance()
        sc.check(ok and bal["spent_settled"] == HOLD and bal["held_active"] == 0
                 and not w.calls("release", rid1),
                 "the late settle replaces the provisional charge: spend still HOLD once (no double count), never released",
                 balance=bal, release_calls=len(w.calls("release", rid1)))
        # a lapsed lease never authorizes a new turn
        assert n.admit("jrn-s5-b", prompt_id="p1")["kind"] == "admitted"
        rid2 = [r for r, h in w.holds(state="granted").items()][0]
        w.advance(3700)
        n.restart()
        before = len(w.calls("reserve"))
        r = n.admit("jrn-s5-b", prompt_id="p2")
        holds = w.holds()
        granted = w.holds(state="granted")
        bal = w.balance()
        sc.check(r["kind"] == "admitted" and len(w.calls("reserve")) == before + 1 and len(granted) == 1
                 and rid2 not in granted and holds[rid2]["state"] == "lapsed",
                 "a new turn after the lease lapsed takes a fresh reserve with a new request id; the old hold stays lapsed",
                 result=r["kind"], new_reserves=len(w.calls("reserve")) - before)
        w.drain(lambda: False, 15)  # let the reconciler run a few passes; nothing may be released or re-counted
        bal = w.balance()
        sc.check(bal["spent_settled"] + bal["held_active"] == 3 * HOLD and not w.calls("release", rid2),
                 "total counted is exactly 3 holds (settled L1, lapsed L2, live L2'): nothing double counted or freed",
                 balance=bal)
    finally:
        w.close()


def s6_fail_closed(sc, binary):
    w = World(sc, "s6", binary, nodes=1, hold=HOLD, max_staleness=4)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        chk = n.check_tool("jrn-s6-nohold")
        sc.check(chk["denied"], "PreToolUse on a lane with no acknowledged hold is denied even with a healthy authority",
                 check=chk)
        r = n.admit("jrn-s6-ok")
        healthy_line = company_segment(n.statusline())
        sc.check(r["kind"] == "admitted" and healthy_line and "WARN" not in healthy_line,
                 "healthy baseline: admitted, statusline shows the company figure with no WARN",
                 statusline=healthy_line)
        time.sleep(6)
        e = ent(n)
        sc.check(e.get("freshness") == "stale" and "stale" in company_segment(n.statusline()),
                 "an authority balance older than max_staleness_secs is shown stale, never as fresh",
                 freshness=e.get("freshness"))
        w.fault("stale")
        r = n.admit("jrn-s6-stale")
        w.fault("none")
        sc.check(r["kind"] == "admitted", "a stale authority balance gates nothing at reserve (the authority decides)",
                 result=r["kind"])
        cases = [
            ("not_authorized", lambda: w.fault("not_authorized"), "authority_denied", False),
            ("pool_closed", lambda: w.fault("pool_closed"), "authority_denied", False),
            ("wrong_pool", lambda: w.fault("wrong_pool"), "authority_unavailable", True),
            ("unauthenticated", lambda: w.fault("unauthenticated"), "authority_unavailable", True),
            ("unavailable", lambda: w.fault("unavailable"), "authority_unavailable", True),
            ("internal", lambda: w.fault("internal"), "authority_unavailable", True),
            ("slow_authority_connector", lambda: w.set_control({"mode": "slow_before", "delay_s": 6}),
             "authority_unavailable", True),
            ("garbage_connector_output", lambda: w.set_control({"mode": "garbage", "token": DEAD_END}),
             "authority_unavailable", True),
            ("trailing_connector_output", lambda: w.set_control({"mode": "commit_then_trailing", "token": DEAD_END}),
             "authority_unavailable", True),
            ("garbage_after_commit", lambda: w.set_control({"mode": "commit_then_garbage", "token": DEAD_END}),
             "authority_unavailable", True),
            ("connector_nonzero_exit", lambda: w.set_control({"mode": "commit_then_nonzero"}),
             "authority_unavailable", True),
        ]
        leaked = []
        for i, (name, inject, want_kind, want_breaker) in enumerate(cases):
            n.restart()  # a fresh breaker per case (the open/close contract has its own check below)
            inject()
            mark = w.call_count()
            r = n.admit("jrn-s6-c%d" % i)
            reserves = [c for c in w.calls()[mark:] if c["op"] == "reserve"]
            e = ent(n)
            sc.check(r["kind"] == want_kind and len(reserves) == 1 and bool(e) and bool(e.get("breaker_open")) == want_breaker,
                     "%s: fails closed as %s (no local-only admit), one connector call, breaker_open=%s"
                     % (name, want_kind, want_breaker),
                     result=r["kind"], reserve_calls=len(reserves), breaker_open=e.get("breaker_open"),
                     secs=r["secs"])
            if name.startswith("slow"):
                sc.check(r["secs"] < 5.5, "slow authority is cut off by the connector deadline, not waited out",
                         secs=r["secs"])
            doctor, doctor_raw = n.doctor()
            line = company_segment(n.statusline())
            if want_breaker:
                sc.check(doctor.get("enterprise_breaker") not in (None, "ok") and "WARN" in line,
                         "%s: doctor and the statusline tell the truth (breaker finding, WARN)" % name,
                         doctor_breaker=doctor.get("enterprise_breaker"), statusline=line)
            blob = " ".join([r["stdout"], doctor_raw, line, json.dumps(n.status())])
            if DEAD_END in blob or "\x1b" in blob or "\\u001b" in blob or "\\x1b" in blob:
                leaked.append(name)
            w.fault("none")
            w.set_control({"mode": "none"})
        sc.check(not leaked, "hostile connector bytes (token, ANSI) never reach status, doctor, statusline or the block reason",
                 leaked=leaked)
        # breaker open then close (contract section 5: 30 s with backoff, shared by admission and reconciler)
        n.restart()
        w.fault("unavailable")
        n.admit("jrn-s6-b1")
        e = ent(n)
        mark = w.call_count()
        r2 = n.admit("jrn-s6-b2")
        sc.check(e.get("breaker_open") is True and (e.get("consecutive_failures") or 0) >= 1
                 and r2["kind"] == "authority_unavailable" and w.call_count() == mark,
                 "breaker open: the next admit is denied without spawning a connector",
                 breaker_open=e.get("breaker_open"), new_calls=w.call_count() - mark)
        line = company_segment(n.statusline())
        sc.check("breaker open" in line and "WARN" in line, "statusline degrades while the breaker is open",
                 statusline=line)
        w.fault("none")
        closed = wait_for(lambda: n.admit("jrn-s6-b3")["kind"] == "admitted", 180, 3)
        e = ent(n)
        sc.check(closed and e.get("breaker_open") is False,
                 "after the cool-down and recovery the breaker closes and admission resumes",
                 breaker_open=e.get("breaker_open"))
        # every orphan grant created by the commit-then-failure cases is recovered
        n.restart()
        admitted_lanes = len([1 for h in w.holds(state="granted").values()])
        w.drain(lambda: ent(n).get("unresolved_reserves") == 0, 300)
        sc.check(ent(n).get("unresolved_reserves") == 0,
                 "all in-doubt reserves from the fault cases are recovered (rejected denials stay journalled)",
                 unresolved=ent(n).get("unresolved_reserves"), rejected=ent(n).get("rejected_ops"), granted_before=admitted_lanes,
                 granted_after=len(w.holds(state="granted")))
    finally:
        w.close()


def s7_block_removal_and_rotation(sc, binary):
    w = World(sc, "s7", binary, nodes=1, hold=HOLD)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        assert n.admit("jrn-s7-1")["kind"] == "admitted"
        # registration drift: disable, enable (approval is cleared), approve again
        mark = w.call_count()
        rc, *_ = n.cb("disable", REG_ID)
        r = n.admit("jrn-s7-dis")
        sc.check(rc == 0 and r["kind"] == "config_invalid" and w.call_count() == mark,
                 "a disabled registration denies config_invalid and never contacts the authority", result=r["kind"])
        rc, *_ = n.cb("enable", REG_ID)
        r = n.admit("jrn-s7-en")
        sc.check(rc == 0 and r["kind"] == "config_invalid",
                 "enable alone does not restore admission (approval was cleared)", result=r["kind"])
        n.approve()
        r = n.admit("jrn-s7-re")
        sc.check(r["kind"] == "admitted", "approving again restores admission", result=r["kind"])
        # block removal and re-add
        mark = len(w.calls("reserve"))
        n.write_config(block=False)
        r = n.admit("jrn-s7-nob")
        st = n.status() or {}
        sc.check(r["kind"] == "admitted" and len(w.calls("reserve")) == mark and "enterprise" not in st,
                 "with the block removed the local path admits, the authority is not contacted, status has no enterprise key",
                 result=r["kind"], enterprise_key="enterprise" in st)
        doctor, _ = n.doctor()
        sc.note("doctor with the block removed: %s" % {k: v for k, v in doctor.items() if "enterprise" in (k or "")})
        n.write_config(block=True)
        r = n.admit("jrn-s7-back")
        sc.check(r["kind"] == "admitted" and len(w.calls("reserve")) == mark + 1 and ent(n),
                 "re-adding the block puts the authority back in the path", result=r["kind"])
        # installation id rotation: refused while a hold is active, allowed after it drains
        old_id = n.installation_id()
        n.stop()
        rc, out, err, _ = n.cb("rotate-installation-id")
        sc.check(rc != 0 and "rotate_refused_undrained" in err and n.installation_id() == old_id,
                 "rotation is refused while an enterprise hold is active and the id is unchanged",
                 rc=rc, err=err.strip()[:160])
        n.start()
        for lane in ("jrn-s7-1", "jrn-s7-re", "jrn-s7-back"):
            n.stop_turn(lane)
        w.drain(lambda: not w.holds(state="granted"), 240)
        n.stop()
        rc, out, err, _ = n.cb("rotate-installation-id")
        new_id = n.installation_id()
        sc.check(rc == 0 and new_id and new_id != old_id, "after the holds settle, rotation is allowed and the id changes",
                 rc=rc, out=out.strip()[:120], changed=new_id != old_id)
        sc.check(all(h["installation"] == old_id for h in w.holds().values())
                 and not w.holds(state="granted"),
                 "everything owed under the old id was mirrored before it rotated (no hold left granted)",
                 states=sorted({h["state"] for h in w.holds().values()}))
        n.start()
        assert n.admit("jrn-s7-new")["kind"] == "admitted"
        rids = [c["inst"] for c in w.calls("reserve")]
        sc.check(rids[-1] == new_id and ent(n).get("installation_id") == new_id,
                 "the next reserve is sent under the new installation id", last=rids[-1], new=new_id)
    finally:
        w.close()


def s8_upgrade_rollback_local_regression(sc, binary):
    w = World(sc, "s8", binary, nodes=2, hold=HOLD)
    p = None
    try:
        n, pure = w.nodes
        n.write_config()
        n.onboard()
        n.start()
        mark = len(w.calls())
        assert n.admit("jrn-s8-e1")["kind"] == "admitted"
        sc.check(len(w.calls("reserve")) == 1 and "enterprise" in (n.status() or {}),
                 "with the block: admit goes through the authority and status has the enterprise object")
        # Codex lane: the authority is never contacted (R5), with and without the enrolment marker
        codex_modes = []
        for marker in (False, True):
            n.write_codex_marker(marker)
            before = len(w.calls())
            r = n.admit("jrn-s8-cx-%d" % marker, codex=True, turn_id="t-%d" % marker)
            codex_modes.append({"marker": marker, "kind": r["kind"], "authority_calls": len(w.calls()) - before})
        n.write_codex_marker(False)
        sc.check(all(m["authority_calls"] == 0 and m["kind"] == "admitted" for m in codex_modes),
                 "a Codex lane admit never contacts the authority (with and without the codex marker)",
                 codex=codex_modes)
        # rollback: stop, remove only the block, restart
        n.stop()
        n.write_config(block=False)
        n.start()
        before = len(w.calls())
        r = n.admit("jrn-s8-local")
        st_rolled = n.status() or {}
        sc.check(r["kind"] == "admitted" and len(w.calls()) == before and not [k for k in key_paths(st_rolled) if "enterprise" in k],
                 "rollback (block removed, same binary): admits locally, ignores the connector, status JSON has no enterprise key",
                 result=r["kind"], calls=len(w.calls()) - before)
        # the same sequence on a pristine local-only install (never registered): structurally identical
        pure.write_config(block=False)
        pure.start()
        assert pure.admit("jrn-s8-local")["kind"] == "admitted"
        st_pure = pure.status() or {}
        a, b = key_paths(st_rolled), key_paths(st_pure)
        sc.check(a == b and not [k for k in a if "enterprise" in k],
                 "rolled-back status JSON has exactly the key structure of a never-enterprise local install",
                 only_rolled=sorted(a - b)[:5], only_pure=sorted(b - a)[:5])
        sc.note("local amounts after rollback: %s; pristine: %s" % (n.local_amounts(), pure.local_amounts()))
        sc.check(len(w.calls()) == before, "the pristine local install and the rolled-back one never touched the connector",
                 new_calls=len(w.calls()) - before)
        # upgrade again: add the block back, restart
        n.stop()
        n.write_config(block=True)
        n.start()
        before = len(w.calls("reserve"))
        r = n.admit("jrn-s8-again")
        sc.check(r["kind"] == "admitted" and len(w.calls("reserve")) == before + 1 and ent(n).get("connector_state") == "ready",
                 "upgrade again (block re-added, same binary): the authority is back in the path", result=r["kind"])
    finally:
        w.close()


def s9_admit_latency(sc, binary):
    """R11(f): Admit latency on this machine through a real daemon and the one-shot connector, one
    admit at a time. Recorded as evidence, never as a pass threshold; the checks only prove the
    sample is real (every admit granted by the authority, one reserve each)."""
    import platform
    import statistics

    w = World(sc, "s9", binary, nodes=1, hold=10)
    try:
        n = w.nodes[0]
        n.write_config()
        n.onboard()
        n.start()
        total = 100
        lat = []
        kinds = {}
        for i in range(total):
            t0 = time.perf_counter()
            r = n.admit("jrn-s9-%03d" % i)
            lat.append((time.perf_counter() - t0) * 1000.0)
            kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
        lat.sort()
        pct = lambda q: lat[min(len(lat) - 1, int(round(q * (len(lat) - 1))))]
        stats = {"n": total, "p50_ms": round(pct(0.50), 1), "p95_ms": round(pct(0.95), 1),
                 "max_ms": round(lat[-1], 1), "mean_ms": round(statistics.mean(lat), 1),
                 "host": platform.platform(), "machine": platform.machine(),
                 "connector": "python fake authority via the one-shot stdio runner (loopback, no network)"}
        sc.check(kinds.get("admitted") == total, "all %d sequential admits were granted by the authority" % total,
                 outcomes=kinds)
        reserves = len(w.calls("reserve"))
        sc.check(reserves == total, "the authority saw exactly one reserve per admit", reserves=reserves)
        sc.note("Admit latency, evidence only (no threshold): %s" % json.dumps(stats))
        sc.check(True, "latency recorded: p50 %.1f ms, p95 %.1f ms over %d admits" % (stats["p50_ms"], stats["p95_ms"], total),
                 **stats)
    finally:
        w.close()


SCENARIOS = [
    ("S1", "Pool and approvals: register, measured approve, test = describe+balance only", s1_pool_and_approvals),
    ("S2", "Two daemons share one USD 500 pool under 64 concurrent admits", s2_two_daemons_shared_pool),
    ("S3", "Settle, charge and over-settle reach the authority exactly once", s3_settle_charge_overrun),
    ("S4", "Crash mid-reserve (connector, then daemon): get then release, never replay", s4_crash_mid_reserve),
    ("S5", "Lease lapse: carried not released, spend counted once", s5_lease_lapse),
    ("S6", "Fail closed on every authority and connector fault; breaker, status, doctor, statusline", s6_fail_closed),
    ("S7", "Block removal and re-add; installation id rotation refused then allowed", s7_block_removal_and_rotation),
    ("S8", "Upgrade/rollback on the same binary; local path and Codex lane unaffected", s8_upgrade_rollback_local_regression),
    ("S9", "Admit latency on this machine (evidence, no threshold)", s9_admit_latency),
]
