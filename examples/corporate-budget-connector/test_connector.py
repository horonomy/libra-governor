"""Connector + fake service conformance tests (loopback only, stdlib only).

Run: python3 -m unittest discover -s examples/corporate-budget-connector -v
"""
import calendar
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

import support
from fake_budget_service import FakeBudgetService
from support import BASIS, INSTALLATION, POOL, Harness, schema_errors


class Base(unittest.TestCase):
    service_kw = {}

    def setUp(self):
        self.h = Harness(FakeBudgetService, **self.service_kw)
        self.addCleanup(self.h.close)

    def assertErr(self, resp, code, retry):
        self.assertFalse(resp["ok"], resp)
        self.assertEqual(resp["error"], {"code": code, "retry": retry})


class Environment(unittest.TestCase):
    def test_python3_is_required_and_present(self):
        # A missing python3 must fail the suite, never skip it.
        self.assertIsNotNone(shutil.which("python3"))

    def test_registration_template_matches_schema_and_service(self):
        path = os.path.join(support.HERE, "registration.template.json")
        with open(path, encoding="utf-8") as fh:
            reg = json.load(fh)
        self.assertEqual(schema_errors(reg, "registration.schema.json"), [])
        self.assertEqual(reg["binding"]["pool"], POOL)
        self.assertEqual(reg["binding"]["authority_id"], "acme-budget-api")
        self.assertFalse(reg["approval"]["approved"])

    def test_request_validator_rejects_malformed_frames(self):
        # Guards the test oracle itself: the validator must actually reject.
        h = Harness(FakeBudgetService)
        self.addCleanup(h.close)
        bad = h.frame("reserve", request_id="x", amount="0", lease_secs=1, lane_ref="z")
        self.assertTrue(schema_errors(bad, "request.schema.json"))


class OracleSelfCheck(unittest.TestCase):
    def test_validator_checks_date_time_and_rejects_unknown_keywords(self):
        root = {"type": "string", "format": "date-time"}
        self.assertEqual(support.validate("2026-11-18T10:00:00Z", root, root), [])
        self.assertTrue(support.validate("yesterday", root, root))
        bad = {"type": "string", "contains": {}}
        with self.assertRaises(NotImplementedError):
            support.validate("x", bad, bad)


class Conformance(Base):
    def test_describe(self):
        r = self.h.call(self.h.frame("describe"))
        self.assertTrue(all(r["result"]["capabilities"].values()))
        self.assertIn(BASIS, r["result"]["accepted_bases"])
        self.assertNotIn("balance", r["envelope"])
        self.assertNotIn("request_id", r)

    def test_balance_identity_and_initial_pool(self):
        b = self.h.balance()
        self.assertEqual((b["limit"], b["remaining"], b["held_active"]), ("50000", "50000", "0"))

    def test_every_op_round_trip(self):
        h = self.h
        r, rid = h.reserve("1200")
        self.assertEqual(r["result"]["decision"], "granted")
        self.assertEqual(r["request_id"], rid)
        self.assertEqual(r["envelope"]["balance"]["held_active"], "1200")
        g = h.call(h.frame("get", request_id=rid))
        self.assertEqual(g["result"], {"state": "granted", "amount": "1200"})
        s = h.settle(rid, "900")
        self.assertEqual(s["result"]["state"], "settled")
        self.assertEqual(s["result"]["final"], "900")
        self.assertEqual(s["envelope"]["balance"]["spent_settled"], "900")
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"],
                         {"state": "settled", "final": "900"})
        cid = "3f6c1a52-9d0e-4b7a-8c11-5e2d7a9b0c44"
        c = h.call(h.frame("charge", request_id=cid, amount="250", usage_known=True, basis=BASIS))
        self.assertEqual(c["result"]["state"], "charged")
        self.assertEqual(c["envelope"]["balance"]["spent_settled"], "1150")
        r2, rid2 = h.reserve("300")
        rel = h.call(h.frame("release", request_id=rid2))
        self.assertEqual(rel["result"], {"state": "released"})
        self.assertEqual(rel["envelope"]["balance"]["held_active"], "0")

    def test_balance_version_is_monotonic(self):
        v0 = int(self.h.balance()["version"])
        self.h.reserve("100")
        self.assertGreater(int(self.h.balance()["version"]), v0)

    def test_denials(self):
        r, _ = self.h.reserve("10001")
        self.assertEqual(r["result"], {"decision": "denied", "code": "amount_too_large"})


class Idempotency(Base):
    def test_reserve_replay_returns_same_result_without_second_hold(self):
        r1, rid = self.h.reserve("1000")
        r2, _ = self.h.reserve("1000", rid=rid)
        self.assertEqual(r1["result"], r2["result"])
        self.assertEqual(self.h.balance()["held_active"], "1000")

    def test_reserve_replay_with_different_content_is_conflict(self):
        _, rid = self.h.reserve("1000")
        r, _ = self.h.reserve("2000", rid=rid)
        self.assertErr(r, "conflict", "never")

    def test_charge_replay_and_conflict(self):
        h, cid = self.h, "11111111-1111-4111-8111-111111111111"
        f = h.frame("charge", request_id=cid, amount="500", usage_known=True, basis=BASIS)
        first, second = h.call(f), h.call(f)
        self.assertEqual(first["result"], second["result"])
        self.assertEqual(h.balance()["spent_settled"], "500")
        f["amount"] = "501"
        self.assertErr(h.call(f), "conflict", "never")

    def test_release_replay_returns_original(self):
        h = self.h
        _, rid = h.reserve("100")
        a = h.call(h.frame("release", request_id=rid))
        b = h.call(h.frame("release", request_id=rid))
        self.assertEqual((a["result"], b["result"]), ({"state": "released"},) * 2)

    def test_same_request_id_is_independent_across_op_classes(self):
        _, rid = self.h.reserve("100")
        self.assertEqual(self.h.settle(rid, "50")["result"]["state"], "settled")

    def test_replay_denied_decision_is_stable_after_capacity_returns(self):
        h = Harness(FakeBudgetService, limit_cents=1000)
        self.addCleanup(h.close)
        a, held = h.reserve("1000")
        d1, rid = h.reserve("500")
        self.assertEqual(d1["result"]["code"], "insufficient")
        h.call(h.frame("release", request_id=held))
        d2, _ = h.reserve("500", rid=rid)
        self.assertEqual(d2["result"], d1["result"])


class Concurrency(Base):
    def test_64_concurrent_reserves_never_exceed_the_pool(self):
        results, lock = [], threading.Lock()

        def worker():
            r, _ = self.h.reserve("1000")
            with lock:
                results.append(r["result"])

        threads = [threading.Thread(target=worker) for _ in range(64)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        granted = [r for r in results if r["decision"] == "granted"]
        denied = [r for r in results if r["decision"] == "denied"]
        self.assertEqual(len(results), 64)
        self.assertEqual((len(granted), len(denied)), (50, 14))
        self.assertTrue(all(r["code"] == "insufficient" for r in denied))
        b = self.h.balance()
        self.assertEqual((b["held_active"], b["remaining"]), ("50000", "0"))


class Settlement(Base):
    def test_settle_under_releases_the_difference(self):
        _, rid = self.h.reserve("1000")
        self.h.settle(rid, "300")
        b = self.h.balance()
        self.assertEqual((b["spent_settled"], b["held_active"], b["remaining"]), ("300", "0", "49700"))

    def test_settle_over_is_recorded_as_overrun_and_blocks_later_reserves(self):
        h = Harness(FakeBudgetService, limit_cents=2000)
        self.addCleanup(h.close)
        _, rid = h.reserve("1000")
        s = h.settle(rid, "2500")
        self.assertEqual(s["result"]["final"], "2500")
        self.assertEqual(s["envelope"]["balance"]["remaining"], "-500")
        r, _ = h.reserve("1")
        self.assertEqual(r["result"]["code"], "insufficient")

    def test_seq_amend_replay_conflict_and_lower_seq(self):
        h = self.h
        _, rid = h.reserve("1000")
        self.assertEqual(h.settle(rid, "400", seq=1)["result"]["final"], "400")
        self.assertEqual(h.settle(rid, "400", seq=1)["result"]["state"], "settled")
        self.assertErr(h.settle(rid, "401", seq=1), "conflict", "never")
        self.assertErr(h.settle(rid, "400", seq=1, usage_known=False), "conflict", "never")
        self.assertErr(h.settle(rid, "400", seq=1, pricing="p-other"), "conflict", "never")
        amended = h.settle(rid, "700", seq=2)
        self.assertEqual((amended["result"]["state"], amended["result"]["final"]), ("settled", "700"))
        stale = h.settle(rid, "400", seq=1)
        self.assertEqual((stale["result"]["state"], stale["result"]["final"]), ("already_final", "700"))
        self.assertEqual(h.balance()["spent_settled"], "700")

    def test_local_expiry_basis_is_always_accepted_and_unknown_basis_is_not(self):
        h = self.h
        _, rid = h.reserve("1000")
        self.assertEqual(h.settle(rid, "0", basis="local_expiry", usage_known=False)
                         ["result"]["state"], "settled")
        _, rid2 = h.reserve("1000")
        self.assertErr(h.settle(rid2, "0", basis="made-up"), "invalid", "never")

    def test_settle_of_unknown_hold_is_invalid(self):
        self.assertErr(self.h.settle(self.h.reserve_id(), "1"), "invalid", "never")


class ReleaseFenceAndLapse(Base):
    def test_release_after_settle_and_settle_after_release_are_already_final(self):
        h = self.h
        _, a = h.reserve("1000")
        h.settle(a, "100")
        self.assertEqual(h.call(h.frame("release", request_id=a))["result"], {"state": "already_final"})
        _, b = h.reserve("1000")
        h.call(h.frame("release", request_id=b))
        s = h.settle(b, "900")
        self.assertEqual((s["result"]["state"], s["result"]["final"]), ("already_final", "0"))
        self.assertEqual(h.balance()["spent_settled"], "100")

    def test_release_unknown_request_fences_a_late_reserve(self):
        h = self.h
        rid = h.reserve_id()
        self.assertEqual(h.call(h.frame("release", request_id=rid))["result"],
                         {"state": "unknown_request"})
        late, _ = h.reserve("1000", rid=rid)
        self.assertEqual(late["result"], {"decision": "denied", "code": "request_fenced"})
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"], {"state": "unknown"})
        self.assertEqual(h.balance()["held_active"], "0")

    def test_get_unknown_fences_a_late_reserve(self):
        h = self.h
        rid = h.reserve_id()
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"], {"state": "unknown"})
        late, _ = h.reserve("1000", rid=rid)
        self.assertEqual(late["result"]["code"], "request_fenced")

    def test_lapse_charges_full_hold_then_settle_replaces_it(self):
        h = self.h
        _, rid = h.reserve("1000")
        h.admin("/admin/advance", {"secs": 7201})
        b = h.balance()
        self.assertEqual((b["spent_settled"], b["held_active"]), ("1000", "0"))
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"], {"state": "lapsed"})
        h.settle(rid, "250")
        self.assertEqual(h.balance()["spent_settled"], "250")

    def test_release_of_lapsed_hold_refunds_the_provisional_charge(self):
        h = self.h
        _, rid = h.reserve("1000")
        h.admin("/admin/advance", {"secs": 7201})
        self.assertEqual(h.call(h.frame("release", request_id=rid))["result"], {"state": "released"})
        self.assertEqual(h.balance()["spent_settled"], "0")


class Charge(Base):
    def test_charge_is_never_refused_for_capacity(self):
        h = Harness(FakeBudgetService, limit_cents=100)
        self.addCleanup(h.close)
        c = h.call(h.frame("charge", request_id="22222222-2222-4222-8222-222222222222",
                           amount="5000", usage_known=False, basis=BASIS))
        self.assertEqual(c["result"]["state"], "charged")
        self.assertEqual(c["envelope"]["balance"]["remaining"], "-4900")

    def test_hinted_charge_after_window_roll_is_attributed_to_the_open_old_window(self):
        h = self.h
        h.admin("/admin/window", {"id": "2026-12", "keep_previous_open": True})
        f = h.frame("charge", request_id="33333333-3333-4333-8333-333333333333",
                    amount="700", usage_known=True, basis=BASIS, event_window_hint="2026-11")
        c = h.call(f)
        self.assertEqual(c["result"]["window_id"], "2026-11")
        self.assertEqual(c["envelope"]["window"]["id"], "2026-12")
        self.assertEqual(c["envelope"]["balance"]["spent_settled"], "0")

    def test_hint_for_a_closed_window_falls_back_to_current(self):
        h = self.h
        h.admin("/admin/window", {"id": "2026-12"})
        f = h.frame("charge", request_id="44444444-4444-4444-8444-444444444444",
                    amount="700", usage_known=True, basis=BASIS, event_window_hint="2026-11")
        self.assertEqual(h.call(f)["result"]["window_id"], "2026-12")
        self.assertEqual(h.balance()["spent_settled"], "700")


class UnknownOutcome(Base):
    def test_lost_reserve_reply_is_recovered_by_get_then_release(self):
        h = self.h
        h.admin("/admin/fault", {"mode": "commit_then_unavailable"})
        r, rid = h.reserve("1000")
        self.assertErr(r, "unavailable", "later")
        h.admin("/admin/fault", {"mode": "none"})
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"],
                         {"state": "granted", "amount": "1000"})
        self.assertEqual(h.call(h.frame("release", request_id=rid))["result"], {"state": "released"})
        self.assertEqual(h.balance()["held_active"], "0")

    def test_reserve_that_never_arrived_is_unknown_and_gets_fenced(self):
        h = self.h
        h.admin("/admin/fault", {"mode": "unavailable"})
        r, rid = h.reserve("1000")
        self.assertErr(r, "unavailable", "later")
        h.admin("/admin/fault", {"mode": "none"})
        self.assertEqual(h.call(h.frame("get", request_id=rid))["result"], {"state": "unknown"})
        late, _ = h.reserve("1000", rid=rid)
        self.assertEqual(late["result"]["code"], "request_fenced")


class Rejections(Base):
    def test_wrong_pool_request_is_rejected_before_any_service_call(self):
        f = self.h.frame("balance")
        f["pool"] = {"account_fingerprint": "acme-eng", "pool_alias": "another"}
        self.assertErr(self.h.call(f), "wrong_pool", "never")

    def test_service_side_wrong_pool_is_rejected(self):
        # Connector binding differs from the service's pool: the service says wrong_pool.
        with open(self.h.config, encoding="utf-8") as fh:
            cfg = json.load(fh)
        cfg["binding"]["pool"] = {"account_fingerprint": "x", "pool_alias": "y"}
        alt = os.path.join(self.h.tmp, "alt.json")
        with open(alt, "w", encoding="utf-8") as fh:
            json.dump(cfg, fh)
        f = self.h.frame("balance")
        f["pool"] = cfg["binding"]["pool"]
        self.assertErr(self.h.call(f, config=alt), "wrong_pool", "never")

    def test_malformed_and_incompatible_and_oversize_requests(self):
        h = self.h
        for data, code in [(b"not json", "invalid"), (b"[]", "invalid"),
                           (json.dumps(dict(h.frame("balance"), extra=1)).encode(), "invalid"),
                           (json.dumps(dict(h.frame("balance"), op="nope")).encode(), "invalid"),
                           (json.dumps(dict(h.frame("balance"),
                                            contract_version="libra.corporate-budget/9")).encode(),
                            "incompatible"),
                           (b"x" * 17000, "invalid")]:
            rc, out = h.raw(data)
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(out)["error"]["code"], code)
            self.assertEqual(schema_errors(json.loads(out), "response.schema.json"), [])

    def test_credential_file_must_be_owner_only(self):
        os.chmod(self.h.token_file, 0o644)
        self.assertErr(self.h.call(self.h.frame("balance")), "unauthenticated", "never")

    def test_service_down_is_unavailable_later(self):
        self.h.stop_service()
        self.assertErr(self.h.call(self.h.frame("balance")), "unavailable", "later")


class FaultModes(Base):
    def fault(self, mode):
        self.h.admin("/admin/fault", {"mode": mode})

    def test_error_faults(self):
        for mode, code, retry in [("unauthenticated", "unauthenticated", "never"),
                                  ("not_authorized", "not_authorized", "never"),
                                  ("unavailable", "unavailable", "later"),
                                  ("internal", "internal", "later"),
                                  ("wrong_pool", "wrong_pool", "never")]:
            with self.subTest(mode=mode):
                self.fault(mode)
                self.assertErr(self.h.call(self.h.frame("balance")), code, retry)

    def test_pool_closed_denies_reserve(self):
        self.fault("pool_closed")
        r, _ = self.h.reserve("100")
        self.assertEqual(r["result"], {"decision": "denied", "code": "pool_closed"})

    def test_stale_fault_serves_old_as_of_and_balance_without_blocking_ops(self):
        self.h.reserve("1000")
        self.fault("stale")
        self.h.reserve("1000")
        env = self.h.call(self.h.frame("balance"))["envelope"]
        self.assertEqual(env["balance"]["held_active"], "1000")
        age = time.time() - calendar.timegm(time.strptime(env["as_of"], "%Y-%m-%dT%H:%M:%SZ"))
        self.assertGreater(age, 3600)
        self.fault("none")
        self.assertEqual(self.h.balance()["held_active"], "2000")

    def test_wrong_token_is_unauthenticated(self):
        h = Harness(FakeBudgetService, service_token="a-different-fictional-token")
        self.addCleanup(h.close)
        self.assertErr(h.call(h.frame("balance")), "unauthenticated", "never")


class RedirectingServer:
    """Loopback 'service' that 302s to a sink; the sink records every request it gets."""

    def __init__(self):
        sink_hits = self.sink_hits = []

        class Sink(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                sink_hits.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

        self.sink = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Sink)
        target = "http://127.0.0.1:%d/v1/balance" % self.sink.server_address[1]

        class Redirector(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers.get("Content-Length") or 0))
                self.send_response(302)
                self.send_header("Location", target)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.redirector = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Redirector)
        self.port = self.redirector.server_address[1]
        self.servers = [self.sink, self.redirector]
        self.threads = [threading.Thread(target=x.serve_forever, kwargs={"poll_interval": 0.02},
                                         daemon=True) for x in self.servers]
        for t in self.threads:
            t.start()

    def close(self):
        for x in self.servers:
            x.shutdown()
            x.server_close()


class Hardening(Base):
    def redirect_config(self):
        rs = RedirectingServer()
        self.addCleanup(rs.close)
        with open(self.h.config, encoding="utf-8") as fh:
            cfg = json.load(fh)
        cfg["service_url"] = "http://127.0.0.1:%d" % rs.port
        path = os.path.join(self.h.tmp, "redirect.json")
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(cfg, fh)
        return rs, path

    def test_redirect_is_not_followed_and_token_never_reaches_the_target(self):
        rs, cfg = self.redirect_config()
        self.assertErr(self.h.call(self.h.frame("balance"), config=cfg), "unavailable", "later")
        self.assertEqual(rs.sink_hits, [])

    def test_env_proxy_is_ignored(self):
        # A proxy that would capture the request must never be contacted.
        rs = RedirectingServer()
        self.addCleanup(rs.close)
        env = {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
               "http_proxy": "http://127.0.0.1:%d" % rs.port,
               "HTTP_PROXY": "http://127.0.0.1:%d" % rs.port}
        import subprocess as sp
        proc = sp.run([sys.executable, support.CONNECTOR, "--config", self.h.config],
                      input=json.dumps(self.h.frame("balance")).encode(),
                      capture_output=True, cwd="/", env=env, timeout=30)
        self.assertTrue(json.loads(proc.stdout)["ok"])
        self.assertEqual(rs.sink_hits, [])

    def test_token_never_appears_in_stdout_or_stderr(self):
        h = self.h
        _, redirect_cfg = self.redirect_config()
        outputs = []

        def capture(frame, **kw):
            h.call(frame, **kw)
            outputs.append((h.last.stdout, h.last.stderr))

        capture(h.frame("balance"))                       # success
        capture(h.frame("balance"), config=redirect_cfg)  # redirect
        h.admin("/admin/fault", {"mode": "unauthenticated"})
        capture(h.frame("balance"))                       # authority rejection
        h.admin("/admin/fault", {"mode": "none"})
        os.chmod(h.token_file, 0o644)
        capture(h.frame("balance"))                       # owner-only failure
        os.chmod(h.token_file, 0o600)
        h.stop_service()
        capture(h.frame("balance"))                       # unavailable
        self.assertEqual(len(outputs), 5)
        for out, err in outputs:
            self.assertNotIn(support.FICTIONAL_TOKEN.encode(), out)
            self.assertNotIn(support.FICTIONAL_TOKEN.encode(), err)

    def test_out_of_range_amount_is_invalid_at_the_connector(self):
        r = self.h.call(self.h.frame("charge", request_id="55555555-5555-4555-8555-555555555555",
                                     amount="9999999999999999999", usage_known=True, basis=BASIS))
        self.assertErr(r, "invalid", "never")
        self.assertEqual(self.h.admin("/admin/state")["charges"], 0)

    def test_authority_result_that_breaks_the_closed_shape_is_not_passed_through(self):
        h = self.h
        big = "9223372036854775807"  # i64::MAX is a valid amount; two of them overflow the balance
        ok = h.call(h.frame("charge", request_id="66666666-6666-4666-8666-666666666666",
                            amount=big, usage_known=True, basis=BASIS))
        self.assertTrue(ok["ok"])
        bad = h.call(h.frame("charge", request_id="77777777-7777-4777-8777-777777777777",
                             amount=big, usage_known=True, basis=BASIS))
        self.assertErr(bad, "invalid", "never")

    def test_service_rejects_missing_request_id_instead_of_crashing(self):
        for op in ("charge", "reserve", "settle", "release", "get"):
            body = {"installation_id": INSTALLATION, "pool": POOL, "unit": "usd_cents"}
            req = urllib.request.Request(
                "http://127.0.0.1:%d/v1/%s" % (self.h.service.port, op),
                data=json.dumps(body).encode(), method="POST",
                headers={"Authorization": "Bearer " + support.FICTIONAL_TOKEN})
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                urllib.request.urlopen(req, timeout=5)
            self.assertEqual(ctx.exception.code, 400, op)
            ctx.exception.close()


class StandaloneService(unittest.TestCase):
    def test_service_runs_as_a_process_on_loopback(self):
        tmp = tempfile.mkdtemp(prefix="corp-budget-")
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        proc = subprocess.Popen(
            [sys.executable, os.path.join(support.HERE, "fake_budget_service.py"),
             "--state-file", os.path.join(tmp, "s.json")],
            stdout=subprocess.PIPE, cwd="/")
        self.addCleanup(proc.stdout.close)
        self.addCleanup(proc.wait)
        self.addCleanup(proc.terminate)
        listening = json.loads(proc.stdout.readline())
        self.assertEqual(listening["host"], "127.0.0.1")
        url = "http://127.0.0.1:%d/admin/state" % listening["port"]
        with urllib.request.urlopen(url, timeout=5) as resp:
            self.assertEqual(json.loads(resp.read())["balance"]["limit"], "50000")


class Persistence(Base):
    def test_state_survives_service_restart(self):
        h = self.h
        _, rid = h.reserve("1000")
        h.settle(rid, "600")
        _, held = h.reserve("400")
        before = h.balance()
        h.stop_service()
        h.start_service()
        after = h.balance()
        self.assertEqual({k: v for k, v in before.items() if k != "version"},
                         {k: v for k, v in after.items() if k != "version"})
        self.assertEqual(h.call(h.frame("get", request_id=held))["result"],
                         {"state": "granted", "amount": "400"})
        self.assertEqual(h.settle(rid, "600")["result"]["state"], "settled")

    def test_fence_survives_service_restart(self):
        h = self.h
        rid = h.reserve_id()
        h.call(h.frame("get", request_id=rid))
        h.stop_service()
        h.start_service()
        late, _ = h.reserve("1000", rid=rid)
        self.assertEqual(late["result"]["code"], "request_fenced")

    def test_connector_upgrade_and_rollback_do_not_change_authority_state(self):
        h = self.h
        _, rid = h.reserve("1000")
        v2 = os.path.join(h.tmp, "connector-v2.py")
        shutil.copy(h.connector, v2)
        with open(v2, "a", encoding="utf-8") as fh:
            fh.write("\n# v2 build\n")
        f = h.frame("get", request_id=rid)
        a = h.call(f)
        b = h.call(f, connector=v2)
        c = h.call(f)  # rollback to the original
        self.assertEqual(a["result"], b["result"])
        self.assertEqual(a["result"], c["result"])
        self.assertEqual(h.call(h.frame("get", request_id=rid), connector=v2)["result"]["amount"], "1000")


class IdentifierShapeTests(unittest.TestCase):
    """The sample is a reference for real connectors: shapes must be exact."""

    def test_a_trailing_newline_or_a_non_uuid_is_not_accepted(self):
        import connector
        import fake_budget_service as fake

        good = "0123abcd-0000-4000-8000-0123456789ab"
        self.assertIsNotNone(connector.CHARGE_ID.match(good))
        self.assertIsNotNone(connector.HOLD_ID.match(good + ":" + good))
        for bad in (good + "\n", "-" * 36, "g" * 8 + good[8:]):
            self.assertIsNone(connector.CHARGE_ID.match(bad), repr(bad))
        self.assertIsNone(connector.HOLD_ID.match(good + ":" + good + "\n"))
        for rx in (connector.AMOUNT, connector.POSITIVE, fake.POSITIVE, fake.DECIMAL):
            self.assertIsNone(rx.match("1000\n"))
            self.assertIsNotNone(rx.match("1000"))


if __name__ == "__main__":
    unittest.main()
