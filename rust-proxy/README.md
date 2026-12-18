# OmniRoute Rust backend (migration branch)

This workspace is a migration, not a production replacement for the TypeScript
backend. The top-level `omniroute-rust` package keeps the binary and library
entry points. Run commands from `rust-proxy/`:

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
| providers | Executor registry, original Kiro history cache, explicit OpenAI Chat-compatible transport |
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
dispatch requests or read a model catalog. The default router deliberately
returns HTTP 503 for Chat and the model listing until the full permission,
budget and routing policies exist. The integration test installs a *test-only*
admission policy; do not use it with a real database. The standalone transport
accepts a fixed deployment URL (HTTPS, except HTTP loopback), does not follow
redirects, and never copies upstream error bodies into client responses.

No schema migrations, production credential writes, active account selection,
token refresh, quota guard traffic, full auth/catalog parity, dashboard asset
serving or Node retirement are part of this increment. Never point a test at
production storage: opening an existing SQLite file requests WAL mode.
