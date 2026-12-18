#!/usr/bin/env python3
"""Compare startup, memory footprint, HTTP latency, and endpoint parity
between live Node.js OmniRoute (:20128) and omniroute-rust (:20138)."""

import json
import os
import statistics
import subprocess
import time
import urllib.error
import urllib.request

RUST_BIN = os.environ.get(
    "RUST_BIN",
    "/home/alecto/Projects/omnirouter-rust/rust-proxy/target/release/omniroute-rust",
)
BACKUP_DB = os.environ.get(
    "BACKUP_DB",
    "/home/alecto/.omniroute/backups/storage.sqlite.bak-20261218",
)
NODE_BASE = "http://127.0.0.1:20128"
RUST_BASE = "http://127.0.0.1:20138"


def http_get(url: str, timeout: float = 5.0) -> tuple[int, str]:
    req = urllib.request.Request(url, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


def http_post_json(url: str, payload: dict, timeout: float = 5.0) -> tuple[int, str]:
    body = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


def measure_latency(url: str, n: int = 100) -> dict:
    # Warmup
    for _ in range(5):
        http_get(url)
    samples_ms = []
    ok = 0
    for _ in range(n):
        t0 = time.perf_counter()
        status, _ = http_get(url)
        dt = (time.perf_counter() - t0) * 1000.0
        samples_ms.append(dt)
        if status == 200:
            ok += 1
    samples_ms.sort()
    p50 = samples_ms[len(samples_ms) // 2]
    p95 = samples_ms[int(len(samples_ms) * 0.95)]
    avg = statistics.mean(samples_ms)
    return {"ok": ok, "n": n, "avg_ms": avg, "p50_ms": p50, "p95_ms": p95}


def read_proc_mem(pid: int) -> dict:
    smaps = {}
    with open(f"/proc/{pid}/smaps_rollup") as f:
        for line in f:
            if ":" in line:
                k, v = line.split(":", 1)
                parts = v.strip().split()
                if parts:
                    smaps[k] = int(parts[0])
    return {
        "pss_mb": smaps.get("Pss", 0) / 1024.0,
        "rss_mb": smaps.get("Rss", 0) / 1024.0,
        "swap_pss_mb": smaps.get("SwapPss", 0) / 1024.0,
    }


def read_node_cgroup_mem() -> dict:
    cg = "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/omniroute.service"
    pids = [int(p) for p in open(f"{cg}/cgroup.procs").read().split()]
    pss = sum(read_proc_mem(p)["pss_mb"] for p in pids)
    rss = sum(read_proc_mem(p)["rss_mb"] for p in pids)
    swap = int(open(f"{cg}/memory.swap.current").read().strip()) / 1048576.0
    return {"pids": len(pids), "pss_mb": pss, "rss_mb": rss, "swap_mb": swap}


def main() -> None:
    env = os.environ.copy()
    env["RUST_PROXY_HOST"] = "127.0.0.1"
    env["RUST_PROXY_PORT"] = "20138"
    env["OMNIROUTE_DB_PATH"] = BACKUP_DB

    t_start = time.perf_counter()
    proc = subprocess.Popen(
        [RUST_BIN],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    try:
        startup_ms = None
        for _ in range(100):
            try:
                st, _ = http_get(f"{RUST_BASE}/api/health", timeout=0.5)
                if st == 200:
                    startup_ms = (time.perf_counter() - t_start) * 1000.0
                    break
            except Exception:
                time.sleep(0.02)
        if startup_ms is None:
            raise RuntimeError("omniroute-rust failed to become healthy on :20138")

        print("=== 1. STARTUP & MEMORY ===")
        node_mem = read_node_cgroup_mem()
        rust_mem = read_proc_mem(proc.pid)
        print(
            f"Node.js omniroute.service: {node_mem['pids']} procs | "
            f"PSS={node_mem['pss_mb']:.1f} MB | RSS={node_mem['rss_mb']:.1f} MB | zram={node_mem['swap_mb']:.1f} MB"
        )
        print(
            f"Rust omniroute-rust      : 1 proc  | "
            f"PSS={rust_mem['pss_mb']:.1f} MB | RSS={rust_mem['rss_mb']:.1f} MB | zram={rust_mem['swap_pss_mb']:.1f} MB | "
            f"startup={startup_ms:.1f} ms"
        )

        print("\n=== 2. HTTP LATENCY (100 sequential requests on /api/monitoring/health) ===")
        node_lat = measure_latency(f"{NODE_BASE}/api/monitoring/health", 100)
        rust_lat = measure_latency(f"{RUST_BASE}/api/monitoring/health", 100)
        print(
            f"Node.js (:20128): ok={node_lat['ok']}/{node_lat['n']} | "
            f"avg={node_lat['avg_ms']:.2f} ms | p50={node_lat['p50_ms']:.2f} ms | p95={node_lat['p95_ms']:.2f} ms"
        )
        print(
            f"Rust    (:20138): ok={rust_lat['ok']}/{rust_lat['n']} | "
            f"avg={rust_lat['avg_ms']:.2f} ms | p50={rust_lat['p50_ms']:.2f} ms | p95={rust_lat['p95_ms']:.2f} ms"
        )
        if rust_lat["avg_ms"] > 0:
            print(f"Speedup (avg): {node_lat['avg_ms'] / rust_lat['avg_ms']:.1f}x faster")

        print("\n=== 3. ENDPOINT PARITY CHECK ===")
        for path in ["/api/health", "/api/monitoring/health", "/v1/models"]:
            ns, nb = http_get(f"{NODE_BASE}{path}")
            rs, rb = http_get(f"{RUST_BASE}{path}")
            print(f"GET {path}")
            print(f"  Node: HTTP {ns} | {nb[:120]}")
            print(f"  Rust: HTTP {rs} | {rb[:120]}")

        ns, nb = http_post_json(
            f"{NODE_BASE}/v1/chat/completions",
            {"model": "invalid-check-only", "messages": [{"role": "user", "content": "hi"}]},
        )
        rs, rb = http_post_json(
            f"{RUST_BASE}/v1/chat/completions",
            {"model": "invalid-check-only", "messages": [{"role": "user", "content": "hi"}]},
        )
        print("POST /v1/chat/completions (smoke)")
        print(f"  Node: HTTP {ns} | {nb[:120]}")
        print(f"  Rust: HTTP {rs} | {rb[:120]}")
    finally:
        proc.terminate()
        proc.communicate(timeout=5)


if __name__ == "__main__":
    main()
