"""Dependency-free comparator policy tests. No services, real data or network."""
import argparse
from contextlib import closing
from dataclasses import replace
import json
import os
from pathlib import Path
import runpy
import sqlite3
import tempfile
import time
import unittest
from unittest import mock

bench = runpy.run_path(str(Path(__file__).with_name("bench-compare.py")))
Reply = bench["Reply"]
Samples = bench["Samples"]
contract = bench["contract"]
timestamp = "2026-12-18T00:00:00.000Z"
cache = frozenset({"no-store", "no-cache", "must-revalidate"})
health = Reply(200, "application/json", cache, json.dumps({"status": "ok", "timestamp": timestamp}).encode(), 0.14)


class ContractTests(unittest.TestCase):
    def test_success_contract_checks_http_json_and_cache(self):
        self.assertIsNone(contract("health", health))
        for invalid in (
            replace(health, status=503),
            replace(health, cache=frozenset()),
            replace(health, content_type="text/plain"),
            replace(health, body=b'{"status":"ok","timestamp":"not-a-timestamp"}'),
            replace(health, body=b'{"status":"ok","status":"ok","timestamp":"2026-12-18T00:00:00.000Z"}'),
            replace(health, body=b'{"status":"ok","timestamp":"2026-12-18T00:00:00.000Z","debug":{} }'),
            "timeout", "body-limit",
        ):
            with self.subTest(invalid=invalid):
                self.assertIsNotNone(contract("health", invalid))

    def test_ping_uses_nonnegative_number_and_head_is_headers_only(self):
        for value, valid in ((0, True), (1, True), (1.3, False), (True, False), (-1, False), ("0", False)):
            payload = json.dumps({"status": "ok", "timestamp": timestamp, "latencyMs": value})
            self.assertEqual(contract("ping", replace(health, body=payload.encode())) is None, valid)
        head = replace(health, body=b"", cache=frozenset())
        self.assertIsNone(contract("head", head))
        self.assertEqual(contract("head", replace(head, body=b"{}")), "head-body")

    def test_projections_never_return_arbitrary_names_or_bodies(self):
        fixture = replace(health, body=b'{"error":{"message":"FAKE-SECRET"},"PRIVATE-NAME":"PAYLOAD"}')
        projection = bench["public_projection"](fixture)
        self.assertEqual(projection["json_known_fields"], ["error"])
        self.assertEqual(projection["json_other_field_count"], 1)
        for hidden in ("FAKE-SECRET", "PRIVATE-NAME", "PAYLOAD"):
            self.assertNotIn(hidden, json.dumps(projection))

    def test_clean_child_env_ignores_ambient_profiles_and_auth(self):
        with mock.patch.dict(os.environ, {"HOME": "/not-our-home", "DATA_DIR": "/not-our-data",
                                          "API_KEY": "synthetic-sensitive-mark", "HTTPS_PROXY": "untrusted",
                                          "NODE_OPTIONS": "untrusted",
                                          "RUST_PROXY_ENABLE_GROQ": "true"}):
            env = bench["child_env"](Path("/tmp/new-profile"), 12345)
        self.assertEqual(env["HOME"], "/tmp/new-profile")
        self.assertEqual(env["OMNIROUTE_DB_PATH"], "/tmp/new-profile/storage.sqlite")
        self.assertEqual((env["PORT"], env["RUST_PROXY_PORT"]), ("12345", "12345"))
        self.assertTrue({"API_KEY", "HTTPS_PROXY", "NODE_OPTIONS"}.isdisjoint(env))
        self.assertEqual(env["RUST_PROXY_ENABLE_GROQ"], "false")

    def test_public_monitoring_retains_known_boolean_and_status_only(self):
        projection = bench["public_projection"](replace(health, body=b'{"status":"healthy","setupComplete":false}'))
        self.assertEqual(projection["body_status"], "healthy")
        self.assertIs(projection["setup_complete"], False)
        malformed = bench["public_projection"](replace(health, body=b'{"status":"not-public","setupComplete":"not-public"}'))
        self.assertNotIn("body_status", malformed)
        self.assertNotIn("setup_complete", malformed)

    def test_sqlite_fixture_has_only_empty_node_settings_table(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "fixture.sqlite"
            bench["seed_empty_rust_db"](path)
            self.assertEqual(path.stat().st_mode & 0o077, 0)
            with closing(sqlite3.connect(path)) as db:
                self.assertEqual(db.execute(
                    "SELECT name FROM sqlite_schema WHERE type='table'").fetchall(), [("key_value",)])
                fields = db.execute("PRAGMA table_info(key_value)").fetchall()
                self.assertEqual([(f[1], f[2], f[3], f[5]) for f in fields],
                                 [("namespace", "TEXT", 1, 1), ("key", "TEXT", 1, 2),
                                  ("value", "TEXT", 1, 0)])
                self.assertEqual(db.execute("SELECT * FROM key_value").fetchall(), [])
            with self.assertRaises(FileExistsError):
                bench["seed_empty_rust_db"](path)

    def test_revision_and_sample_bounds(self):
        with self.assertRaises(argparse.ArgumentTypeError):
            bench["commit_sha"]("b910dc9")
        with self.assertRaises(argparse.ArgumentTypeError):
            bench["bounded_int"](2, 6)("100")


class MeasurementTests(unittest.TestCase):
    def test_warmup_errors_rejection_and_percentile_never_yield_a_speedup(self):
        a, b = Samples([[]]), Samples([[]])
        add = lambda record, ms: record.record("health", replace(health, elapsed_ms=ms), False)
        self.assertTrue(a.record("health", replace(health, elapsed_ms=999), warm=True))
        for n in range(1, 21):
            self.assertTrue(add(a, n))
            self.assertTrue(add(b, n * 2))
        self.assertEqual(a.public(20)["p95_nearest_rank_ms"], 19)
        self.assertEqual(bench["ratio"](a, b, 20), 2.0)
        self.assertIsNone(bench["ratio"](a, None, 20))
        b.record("health", replace(health, status=503, elapsed_ms=0.001), warm=True)
        self.assertFalse(b.public(20)["complete"])
        self.assertNotIn("median_ms", b.public(20))
        self.assertIsNone(bench["ratio"](a, b, 20))
        a.record("health", replace(health, status=403, elapsed_ms=0.001), warm=False)
        self.assertEqual(a.count, 20)
        self.assertEqual(a.public(20)["rejected"], {"status-403": 1})
        self.assertIsNone(bench["ratio"](a, b, 20))

    def test_protected_head_is_an_observation_not_a_timing_or_failure(self):
        class Fake:
            def __init__(self, head=401, ready=True):
                self.head, self.ready = head, ready
            def query(self, verb, route):
                if verb == "HEAD":
                    return replace(health, status=self.head, body=b"")
                if route.endswith("/ping"):
                    return replace(health, status=200 if self.ready else 503, body=json.dumps({
                        "status": "ok", "timestamp": timestamp, "latencyMs": 0,
                    }).encode())
                return health

        args = argparse.Namespace(samples=5, warmup=1, rounds=2)
        measure = lambda **kwargs: bench["workload"](
            args, {"rust": Fake(**kwargs)}, time.monotonic() + 2)
        good = measure()
        self.assertTrue(bench["rust_latency_ready"](good))
        self.assertEqual(good["HEAD /v1/models"]["successful_timings"], {})
        self.assertEqual(good["HEAD /v1/models"]["preflight"]["rust"]["contract_error"], "status-401")
        self.assertFalse(bench["rust_latency_ready"](measure(head=503)))
        self.assertFalse(bench["rust_latency_ready"](measure(ready=False)))

    def test_failed_reference_preflight_is_never_timed_and_real_ratio_requires_all(self):
        class Fake:
            def __init__(self, fail):
                self.fail = fail
                self.calls = []
            def query(self, verb, route):
                self.calls.append((verb, route))
                if self.fail and route == "/api/health":
                    return replace(health, status=503)
                if route == "/api/health/ping":
                    return replace(health, body=json.dumps({
                        "status": "ok", "timestamp": timestamp, "latencyMs": 0,
                    }).encode())
                return replace(health, body=b"") if verb == "HEAD" else health

        args = argparse.Namespace(samples=5, warmup=1, rounds=2)
        a, b = Fake(False), Fake(True)
        out = bench["workload"](args, {"rust": a, "node": b}, time.monotonic() + 2)
        key = "node_median_ms_divided_by_rust_median_ms"
        self.assertEqual(len(out), 3)
        self.assertNotIn(key, out["GET /api/health"])
        self.assertEqual(b.calls.count(("GET", "/api/health")), 1)
        self.assertEqual(out["GET /api/health"]["successful_timings"]["rust"]["successful"], 10)
        self.assertEqual(out["HEAD /v1/models"][key], 1)
        self.assertTrue(out["HEAD /v1/models"]["successful_timings"]["node"]["complete"])


if __name__ == "__main__":
    unittest.main()
