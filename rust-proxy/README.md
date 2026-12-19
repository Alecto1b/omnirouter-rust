# OmniRoute Rust backend (migration branch)

This workspace can replace the Node.js `omniroute.service` on port 20128 for
the native Kiro, Codex and Antigravity providers. The dashboard still runs on
Node.js, on demand. The top-level `omniroute-rust` package keeps the binary
and library entry points. Run commands from `rust-proxy/`:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

| Crate | Responsibility in this increment |
| --- | --- |
| core | Configuration, domain/request/stream types, and upstream errors |
| storage | Open an **existing** SQLite file; WAL, busy timeout 2000 ms, -4000 page-cache KiB, mmap disabled; hash-only key identity lookup, key-value reads, data version and health ping; compatible field crypto |
| translator | AWS EventStream decoding and bounded, incremental SSE framing |
| providers | Native Kiro, Codex and Antigravity executors, Kiro quota guard, OpenAI Chat-compatible transport |
| routing | Resolve provider prefixes while preserving nested upstream model IDs |
| server | Axum router, liveness/readiness and an authorization-first chat handler |

**What to try:** `cargo test --locked -p omniroute-server --test gateway` uses a
temporary SQLite file and a loopback mock HTTP upstream. It exercises the actual
`POST /v1/chat/completions` handler in JSON and SSE modes. No real credentials,
external provider, local installation or dashboard session is needed. The
production binary exposes `GET /api/health`, `GET /api/health/ping`, a minimal
anonymous monitoring health response, and a cheap `HEAD /v1/models`.

**Policy boundary:** a SHA-256 key match identifies a non-banned, active,
non-revoked, unexpired key on compatible schemas. It is **not** permission to
dispatch requests or read a model catalog. Scopes, allowed models, blocked
models and allowed connections are enforced before dispatch. The integration
test installs a *test-only*
admission policy; do not use it with a real database. The standalone transport
accepts a fixed deployment URL (HTTPS, except HTTP loopback), does not follow
redirects, and never copies upstream error bodies into client responses.

## Cutover

The binary reads `RUST_PROXY_HOST` (default `127.0.0.1`, use `0.0.0.0` for
local Docker clients), `RUST_PROXY_PORT` (default 20128), `OMNIROUTE_DB_PATH`
and the same `~/.omniroute/.env` as Node.js. The default `fill-first` strategy
selects the first eligible account by priority. Requests fail over to the next account
on 401, 402, 403, 429 and 5xx. Tokens refresh five minutes before expiry
unless `OMNIROUTE_TOKEN_REFRESH=off`.

```sh
cargo build --release --locked --offline
scripts/switch-to-rust.sh     # backs up storage.sqlite and the units, stops kiro-quota-guard.timer
scripts/omniroute-ui.sh       # Node.js dashboard on :20129, background services off
scripts/rollback-to-node.sh   # restores the Node.js unit and the timer
```

`deploy/omniroute-rust.service` is the unit that `switch-to-rust.sh` installs
as `omniroute.service`. Values in `~/.omniroute/.env` override its defaults.
The binary serves the three native providers and optionally Groq. Clients using
combos such as `auto/*` or other providers still need Node.js.

## Reproducible comparison of the existing endpoints

Build the exact source revision you want to measure, not a binary from an
unknown checkout. The runner does **not** attach to running services, reuse
ports, copy a user backup, or load a user profile. Linux, Python 3.11+, SQLite
support in Python, and working unprivileged user/network namespaces
(`unshare`) are required. It refuses to benchmark on the host network.

```sh
cargo build --locked --release
python3 -I scripts/test_bench_compare.py -v
python3 -I scripts/bench-compare.py \
  --rust-bin target/release/omniroute-rust \
  --rust-commit "$(git rev-parse HEAD)" > bench-result.json
```

To run against the actual original on the **same machine**, build its matching
Node commit with the project's documented build command in a **separate clean
checkout**. Supply the path to the resulting Next.js standalone bundle
(directory containing `server.js` and `.next/BUILD_ID` with its runtime
dependencies), and that checkout's full commit SHA:

```sh
python3 -I scripts/bench-compare.py \
  --rust-bin target/release/omniroute-rust \
  --rust-commit "$(git rev-parse HEAD)" \
  --node-standalone "$CLEAN_NODE_STANDALONE" --node-commit "$NODE_COMMIT"
```

Use `--node-bin /path/to/node` if Node is not in a standard system location.
Do not supply a bundle containing `.env`, embedded credentials, existing
SQLite files, or a live account. The harness creates new temporary data and
HOME directories and starts both processes with a minimal environment and no
external network. Rust receives only an empty Node-shaped `key_value` table,
not account rows or client/provider keys. An empty profile reports
`setupComplete:false` on builds with the monitoring projection. Groq is
explicitly disabled for the benchmark. Revision labels are caller-supplied; the report additionally
hashes the executable and Node bundle entrypoint/build identity. Keep the
clean-checkout build log if you need to prove which source produced them.

The three timing candidates are **GET /api/health**, **GET /api/health/ping**,
and **HEAD /v1/models**. Each runtime must first pass the method, 200 status,
media/cache and response-shape checks for that particular endpoint. The runner
is anonymous with `REQUIRE_API_KEY=true`; an original Node middleware 401 on
HEAD disqualifies that comparison even if its direct handler returns 200. A JSON 401 from the protected Rust HEAD is likewise an untimed auth
observation, not a benchmark failure. Do not relax working production auth to
obtain a ratio. The harness warms each round, then makes serial fresh TCP
connections. Runtime order alternates deterministically by round and request
index when both runtimes qualify (not randomized). It compares warmed medians only after every warm-up and
sample succeeds on both. The reported p95 uses nearest rank. No throughput or
chat latency is inferred from these probes.

Monitoring, catalog GET, anonymous management routes and malformed chat
bodies are **untimed** contract observations. One fresh process start per
target and one Linux root-PID RSS/PSS snapshot are descriptive only, not
service-wide memory or startup speedup claims. The additional quoted/unquoted
dotenv check uses a harmless fixture in a separate Rust directory. Status,
bounded body size and known JSON field names are recorded without printing
response bodies. A Rust-only run is useful for regressions, not an
original-vs-Rust comparison.
