#!/usr/bin/env python3
"""Benchmark new, account-free processes on an isolated Linux loopback network."""

import argparse
from collections import Counter
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass, field
from datetime import datetime
import fcntl
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import time

LOOPBACK = "127.0.0.1"
MAX_BODY = 1 << 20
REQUEST_TIMEOUT = 2.0
NO_CACHE = {"no-store", "no-cache", "must-revalidate"}
KNOWN_FIELDS = {"status", "timestamp", "latencyMs", "setupComplete", "object", "data", "error",
                "combos", "providers", "providerConnections", "type", "message", "code"}

# Only successful, verified contracts can enter a latency distribution.
COMPARABLE = (
    ("GET", "/api/health", "health"),
    ("GET", "/api/health/ping", "ping"),
    ("HEAD", "/v1/models", "head"),
)
PROBES = (
    ("GET", "/api/monitoring/health", "anonymous setup/health projection, not timed"),
    ("GET", "/v1/models?configuredOnly=true&prefix=alias", "catalog and authorization not equivalent"),
    ("POST", "/v1/chat/completions", "malformed request (no model, no credentials)"),
    ("GET", "/api/providers", "anonymous management"),
    ("GET", "/api/combos", "anonymous management"),
    ("GET", "/api/auth/status", "dashboard session probe"),
    ("GET", "/api/v1/models", "API catalog alias"),
    ("OPTIONS", "/v1/models", "CORS capability"),
    ("GET", "/livez", "lifecycle"),
    ("GET", "/readyz", "lifecycle"),
    ("GET", "/healthz", "lifecycle"),
)


def bounded_int(lo, hi):
    def parse(value):
        n = int(value)
        if not lo <= n <= hi:
            raise argparse.ArgumentTypeError(f"expected {lo}..{hi}")
        return n
    return parse


def commit_sha(value):
    if re.fullmatch("[0-9a-f]{40}", value) is None:
        raise argparse.ArgumentTypeError("expected a full lowercase commit SHA")
    return value


def options(argv):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--rust-bin", type=Path, required=True, help="clean, optimized binary")
    p.add_argument("--rust-commit", type=commit_sha, required=True)
    p.add_argument("--node-standalone", type=Path, help="clean Next.js standalone artifact with server.js")
    p.add_argument("--node-commit", type=commit_sha)
    p.add_argument("--node-bin", type=Path, help="optional Node executable; defaults to a system install")
    p.add_argument("--rounds", type=bounded_int(2, 6), default=3)
    p.add_argument("--samples", type=bounded_int(5, 150), default=60,
                   help="serial samples per eligible endpoint and runtime in each round")
    p.add_argument("--warmup", type=bounded_int(1, 15), default=5, help="per round, excluded")
    p.add_argument("--startup-seconds", type=bounded_int(3, 45), default=15)
    p.add_argument("--outer-netns", help=argparse.SUPPRESS)
    args = p.parse_args(argv)
    if bool(args.node_standalone) != bool(args.node_commit):
        p.error("--node-standalone and --node-commit must be supplied together")
    return args


def network_boundary(args, arguments):
    """Run both servers and the client with only private lo and no ambient sockets."""
    if platform.system() != "Linux":
        raise RuntimeError("benchmark requires a Linux loopback-only network namespace")
    current = os.readlink("/proc/self/ns/net")
    if args.outer_netns is None:
        unshare = shutil.which("unshare", path="/usr/bin:/bin")
        if unshare is None:
            raise RuntimeError("unshare is required; refusing to use the host network")
        clean_env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8"}
        os.execve(unshare, [unshare, "--user", "--map-root-user", "--net", "--",
                            sys.executable, "-I", str(Path(__file__).resolve()),
                            "--outer-netns", current, *arguments], clean_env)
    devs = [line.split(":", 1)[0].strip()
            for line in Path("/proc/net/dev").read_text().splitlines()[2:]]
    routes = Path("/proc/net/route").read_text().splitlines()[1:]
    if current == args.outer_netns or devs != ["lo"] or any(
            row.split()[0] != "lo" for row in routes if row.strip()):
        raise RuntimeError("could not verify a private, loopback-only network")
    # IFF_UP on lo in our new namespace (does not change the host interface).
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        request = struct.pack("16sH14x", b"lo", 0)
        _, flags = struct.unpack("16sH14x", fcntl.ioctl(sock, 0x8913, request))
        if not flags & 1:
            fcntl.ioctl(sock, 0x8914, struct.pack("16sH14x", b"lo", flags | 1))
    return {"network": "fresh Linux namespace, loopback only", "interface_count": len(devs)}


@dataclass(frozen=True)
class Reply:
    status: int
    content_type: str
    cache: frozenset
    body: bytes
    elapsed_ms: float


def alarm_expired(_signum, _frame):
    raise TimeoutError("HTTP deadline")


@contextmanager
def http_deadline():
    # The socket timeout is an idle timeout; the signal enforces a total deadline.
    old = signal.signal(signal.SIGALRM, alarm_expired)
    signal.setitimer(signal.ITIMER_REAL, REQUEST_TIMEOUT)
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, old)


def request(port, method, address):
    if not address.startswith("/") or address.startswith("//"):
        raise ValueError("request must use a local absolute path")
    conn = http.client.HTTPConnection(LOOPBACK, port, timeout=REQUEST_TIMEOUT)
    headers = {"Accept": "application/json", "Accept-Encoding": "identity", "Connection": "close"}
    payload = None
    if method == "POST":
        headers["Content-Type"] = "application/json"
        payload = b"{}"  # Non-dispatchable: no model and no credentials.
    try:
        with http_deadline():
            start = time.perf_counter_ns()
            conn.request(method, address, body=payload, headers=headers)
            raw = conn.getresponse()
            body = raw.read(MAX_BODY + 1)
            elapsed = (time.perf_counter_ns() - start) / 1_000_000
            if len(body) > MAX_BODY:
                return "body-limit"
            mime = raw.getheader("Content-Type", "").partition(";")[0].strip().lower()
            cache = frozenset(part.strip().lower()
                              for part in raw.getheader("Cache-Control", "").split(",") if part.strip())
            return Reply(raw.status, mime, cache, body, elapsed)
    except TimeoutError:
        return "timeout"
    except (http.client.HTTPException, OSError):
        return "http-io"
    finally:
        conn.close()


def unique_keys(items):
    value = dict(items)
    if len(value) != len(items):
        raise ValueError("duplicate JSON keys")
    return value


def json_object(reply):
    try:
        value = json.loads(reply.body, object_pairs_hook=unique_keys)
    except (ValueError, RecursionError):
        return None
    return value if isinstance(value, dict) else None


def valid_timestamp(value):
    if not isinstance(value, str) or not re.fullmatch(
            r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z", value):
        return False
    try:
        datetime.fromisoformat(value[:-1] + "+00:00")
        return True
    except ValueError:
        return False


def contract(kind, reply):
    if not isinstance(reply, Reply):
        return reply
    if reply.status != 200:
        return f"status-{reply.status}"
    if reply.content_type != "application/json":
        return "non-json-content-type"
    if kind == "head":
        return None if not reply.body else "head-body"
    payload = json_object(reply)
    fields = {"status", "timestamp", "latencyMs"} if kind == "ping" else {"status", "timestamp"}
    if payload is None or set(payload) != fields or payload["status"] != "ok":
        return "schema"
    if reply.cache != NO_CACHE or not valid_timestamp(payload["timestamp"]):
        return "headers-or-timestamp"
    if kind == "ping":
        value = payload["latencyMs"]
        if type(value) is not int or value < 0:
            return "invalid-latency-field"
    return None


def public_projection(reply):
    """Never emit upstream bodies, arbitrary field names, URLs or message strings."""
    if not isinstance(reply, Reply):
        return {"observation_error": reply}
    mime = (reply.content_type if reply.content_type in ("application/json", "text/plain", "text/html")
            else ("other" if reply.content_type else None))
    result = {"status": reply.status, "content_type": mime, "body_bytes": len(reply.body)}
    obj = json_object(reply) if mime == "application/json" else None
    if obj is not None:
        result["json_known_fields"] = sorted(obj.keys() & KNOWN_FIELDS)
        result["json_other_field_count"] = len(obj.keys() - KNOWN_FIELDS)
        state = obj.get("status")
        result["body_status_ok"] = state in ("ok", "healthy")
        if state in ("ok", "healthy", "degraded", "unhealthy"):
            result["body_status"] = state
        if isinstance(obj.get("setupComplete"), bool):
            result["setup_complete"] = obj["setupComplete"]
    return result


@dataclass
class Samples:
    rounds: list = field(default_factory=list)
    misses: Counter = field(default_factory=Counter)
    warmup_misses: Counter = field(default_factory=Counter)

    @property
    def count(self):
        return sum(map(len, self.rounds))

    def record(self, kind, reply, warm):
        invalid = contract(kind, reply)
        if invalid is not None:
            (self.warmup_misses if warm else self.misses)[invalid] += 1
        elif not warm:
            self.rounds[-1].append(reply.elapsed_ms)
        return invalid is None

    def qualifies(self, expected):
        return self.count == expected and not self.misses and not self.warmup_misses

    def public(self, expected):
        numbers = sorted(value for run in self.rounds for value in run)
        result = {"expected": expected, "successful": self.count, "rejected": dict(self.misses),
                  "complete": self.qualifies(expected),
                  "warmup_rejected": dict(self.warmup_misses)}
        if self.qualifies(expected) and numbers:
            result.update(mean_ms=round(statistics.fmean(numbers), 4),
                          median_ms=round(statistics.median(numbers), 4),
                          p95_nearest_rank_ms=round(numbers[math.ceil(0.95 * len(numbers)) - 1], 4),
                          round_medians_ms=[round(statistics.median(r), 4) if r else None
                                            for r in self.rounds])
        return result


def ratio(rust, node, expected):
    if node is None or not rust.qualifies(expected) or not node.qualifies(expected):
        return None
    r = statistics.median([x for run in rust.rounds for x in run])
    n = statistics.median([x for run in node.rounds for x in run])
    return round(n / r, 4) if r > 0 else None


def choose_port():
    with socket.socket() as s:
        s.bind((LOOPBACK, 0))
        return s.getsockname()[1]


def child_env(home, port):
    return {"PATH": "/usr/bin:/bin", "HOME": str(home), "TMPDIR": str(home),
            "XDG_CONFIG_HOME": str(home / "config"), "XDG_CACHE_HOME": str(home / "cache"),
            "XDG_DATA_HOME": str(home / "data"), "DATA_DIR": str(home),
            "OMNIROUTE_DB_PATH": str(home / "storage.sqlite"),
            "PORT": str(port), "HOSTNAME": LOOPBACK, "RUST_PROXY_HOST": LOOPBACK,
            "RUST_PROXY_PORT": str(port), "REQUIRE_API_KEY": "true", "RUST_LOG": "error",
            "RUST_PROXY_ENABLE_GROQ": "false", "NODE_ENV": "production", "NEXT_TELEMETRY_DISABLED": "1", "LC_ALL": "C.UTF-8"}


def seed_empty_rust_db(path):
    # Match the Node key_value schema read by monitoring and the anonymous
    # auth feature flag. Do not create any keys, accounts or settings rows.
    path.touch(mode=0o600, exist_ok=False)
    with closing(sqlite3.connect(path)) as db:
        db.execute("""CREATE TABLE key_value (
            namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
            PRIMARY KEY(namespace, key))""")
        db.commit()


class Target:
    def __init__(self, name, command, home, startup_seconds):
        self.name, self.command, self.home = name, command, home
        self.startup_seconds = startup_seconds
        self.proc, self.port, self.startup_ms = None, None, None
        self.availability = "not-started"
        self.last_liveness = None

    def launch(self, env_line=None):
        self.home.mkdir(mode=0o700)
        if self.name == "rust":
            seed_empty_rust_db(self.home / "storage.sqlite")
        if env_line is not None:
            (self.home / ".env").write_text(env_line + "\n", encoding="utf-8")
        self.port = choose_port()
        started = time.monotonic()
        self.proc = subprocess.Popen(self.command, cwd=self.home, env=child_env(self.home, self.port),
                                     start_new_session=True, close_fds=True, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = started + self.startup_seconds
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                self.availability = f"exited-{self.proc.returncode}"
                return
            check = self.query("GET", "/api/health")
            if isinstance(check, Reply):
                self.last_liveness = public_projection(check)
            if contract("health", check) is None:
                self.startup_ms = round((time.monotonic() - started) * 1000, 3)
                self.availability = "ready"
                return
            time.sleep(0.02)
        self.availability = ("responded-with-different-liveness" if self.last_liveness
                             else "startup-deadline")

    def query(self, verb, route):
        if self.proc is None or self.proc.poll() is not None:
            return "process-exited"
        return request(self.port, verb, route)

    def summary(self):
        result = {"availability": self.availability, "startup_probe_ms": self.startup_ms}
        if self.last_liveness is not None:
            result["last_liveness"] = self.last_liveness
        if self.proc is not None and self.proc.poll() is None:
            try:
                source = Path(f"/proc/{self.proc.pid}/smaps_rollup").read_text()
                values = {k.lower() + "_kib": int(v) for k, v in re.findall(
                    r"^(Rss|Pss):\s+(\d+) kB$", source, flags=re.M)}
                if set(values) == {"rss_kib", "pss_kib"}:
                    result["idle_root_pid_memory"] = values
            except OSError:
                pass
        return result

    def stop(self):
        if self.proc is None or self.proc.poll() is not None:
            return
        # Only the process group we own, never a pre-existing instance's PID.
        try:
            os.killpg(self.proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            self.proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.proc.wait(timeout=2)


def artifact_sha256(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def node_command(args):
    if args.node_standalone is None:
        return None, {"availability": "standalone-not-supplied"}
    home = args.node_standalone.resolve()
    if not (home / ".next/BUILD_ID").is_file() or not (home / "server.js").is_file():
        raise RuntimeError("reference must be a pre-built standalone Node artifact")
    # Standalone Next changes cwd to its bundle directory. Refuse project env and storage.
    if any(p.name.startswith(".env") or p.suffix in {".sqlite", ".db"} for p in home.iterdir()):
        raise RuntimeError("reference artifact must not contain dotenv files or database files")
    node = str(args.node_bin.resolve()) if args.node_bin else shutil.which(
        "node", path="/usr/local/bin:/usr/bin:/bin")
    if node is None or not Path(node).is_file() or not os.access(node, os.X_OK):
        raise RuntimeError("Node executable not found; supply --node-bin")
    return [node, str(home / "server.js")], {
        "source_commit_supplied": args.node_commit,
        "entrypoint_sha256": artifact_sha256(home / "server.js"),
        "build_id_sha256": artifact_sha256(home / ".next/BUILD_ID"),
    }


def workload(args, targets, deadline):
    out = {}
    expected = args.samples * args.rounds
    for verb, route, kind in COMPARABLE:
        initial = {name: target.query(verb, route) for name, target in targets.items()}
        valid = {name: Samples() for name, reply in initial.items() if contract(kind, reply) is None}
        case = {"preflight": {name: {"observed": public_projection(reply),
                                     "contract_error": contract(kind, reply)}
                              for name, reply in initial.items()}}
        active = list(valid)
        stopped = False
        for run in range(args.rounds):
            for sample in active:
                valid[sample].rounds.append([])
            for index in range(args.warmup + args.samples):
                if time.monotonic() >= deadline:
                    stopped = True
                    break
                succeeded = True
                for name in (active if (run + index) % 2 == 0 else active[::-1]):
                    succeeded = valid[name].record(
                        kind, targets[name].query(verb, route), warm=index < args.warmup
                    ) and succeeded
                if not succeeded:  # An invalid warm-up or sample invalidates comparison.
                    stopped = True
                    break
            if stopped:
                break
        case["successful_timings"] = {name: s.public(expected) for name, s in valid.items()}
        both = ratio(valid["rust"], valid.get("node"), expected) if "rust" in valid else None
        if both is not None:
            case["node_median_ms_divided_by_rust_median_ms"] = both
            case["interpretation"] = "matched success contract on this probe only"
        else:
            case["interpretation"] = "no speedup computed; missing reference or incomplete contract"
        out[f"{verb} {route}"] = case
    return out


def rust_latency_ready(results):
    # The two unauthenticated health endpoints are mandatory. HEAD can be
    # intentionally protected; a correct 401 is observed but never timed.
    for name, case in results.items():
        if case["successful_timings"].get("rust", {}).get("complete"):
            continue
        seen = case["preflight"]["rust"]["observed"]
        if name == "HEAD /v1/models" and (
                seen.get("status"), seen.get("content_type"), seen.get("body_bytes")
        ) == (401, "application/json", 0):
            continue
        return False
    return True


def main(argv=None):
    arguments = list(sys.argv[1:] if argv is None else argv)
    args = options(arguments)
    isolation = network_boundary(args, arguments)
    rust_bin = args.rust_bin.resolve()
    if not rust_bin.is_file() or not os.access(rust_bin, os.X_OK):
        raise RuntimeError("a local executable built from the supplied Rust commit is required")
    node, node_evidence = node_command(args)
    report = {"method": {"rounds": args.rounds, "samples_per_round": args.samples,
                        "warmup_per_round": args.warmup,
                        "clients": "one in-flight; fresh TCP; deterministic alternation by round and request",
                        "time_unit": "milliseconds, connect through full response read",
                        "startup": "one new-process observation per target, health polled every 20ms",
                        "memory": "snapshot of the root PID only; not a service tree or parity metric",
                        "machine": {"system": platform.system(), "arch": platform.machine(),
                                    "logical_cpus_available": len(os.sched_getaffinity(0))},
                        **isolation},
              "rust": {"source_commit_supplied": args.rust_commit, "binary_sha256": artifact_sha256(rust_bin)},
              "node": node_evidence}
    with tempfile.TemporaryDirectory(prefix="omni-bench-", dir="/tmp") as tmp, ExitStack() as cleanup:
        root = Path(tmp)
        rust = Target("rust", [str(rust_bin)], root / "rust", args.startup_seconds)
        cleanup.callback(rust.stop)
        rust.launch()
        if rust.availability != "ready":
            report["rust"].update(rust.summary())
            print(json.dumps(report, indent=2, allow_nan=False))
            return 2
        targets = {"rust": rust}
        original = None
        if node is not None:
            original = Target("node", node, root / "node", args.startup_seconds)
            cleanup.callback(original.stop)
            original.launch()
            if original.availability in {"ready", "responded-with-different-liveness"}:
                targets["node"] = original
        report["latency"] = workload(args, targets, time.monotonic() + 90)
        report["rust"].update(rust.summary())
        if original is not None:
            report["node"].update(original.summary())
        report["comparison"] = ("no-reference-runtime" if "node" not in targets else
                                "at-least-one-matched-workload" if any(
                                    "node_median_ms_divided_by_rust_median_ms" in case
                                    for case in report["latency"].values()) else "no-matched-workloads")
        report["untimed_probes"] = {
            f"{verb} {route}": {"scope": reason, **{
                name: public_projection(target.query(verb, route)) for name, target in targets.items()}}
            for verb, route, reason in PROBES
        }
        # Re-create the startup cases in new fixture directories. The fake
        # NODE_OPTIONS line is parsed by Rust only; never passed to Node.
        report["synthetic_rust_dotenv"] = {}
        for label, line in (
            ("quoted_space", 'BENCH_UNUSED="alpha beta"'),
            ("unquoted_node_options", "NODE_OPTIONS=--require /fixture/unused.cjs"),
            ("numeric_with_comment_line", "# fixture comment\nKIRO_QUOTA_GUARD_INTERVAL_SECS=120"),
            ("numeric_with_inline_comment", "KIRO_QUOTA_GUARD_INTERVAL_SECS=120 # fixture comment"),
        ):
            with ExitStack() as probe:
                check = Target("rust", [str(rust_bin)], root / f"dotenv-{label}", args.startup_seconds)
                probe.callback(check.stop)
                check.launch(line)
                report["synthetic_rust_dotenv"][label] = check.availability
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if rust_latency_ready(report["latency"]) else 3


def terminate(_signum, _frame):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("Benchmark interrupted", file=sys.stderr)
        sys.exit(130)
    except (RuntimeError, OSError, ValueError) as exc:
        # System file paths and service output are not part of the benchmark.
        message = str(exc) if isinstance(exc, RuntimeError) else type(exc).__name__
        print(f"Benchmark preflight failed: {message}", file=sys.stderr)
        sys.exit(2)
