# Rust inference and metadata: supported surface

Reference: the co-located Node v3.8.52 source at `9ecddd15`, before the fork's Rust-only changes. This is an incremental backend, not a production replacement for the complete dashboard or for all OmniRoute providers.

| Path | Implemented | Boundaries |
| --- | --- | --- |
| GET `/api/health` | Liveness only: `{"status":"ok","timestamp":"…"}` | It remains 200 independently of setup. |
| GET `/api/monitoring/health` | Anonymous: `status` and the persisted `settings/setupComplete` boolean; read failure is `degraded`. Management: also timestamp, process uptime, connection count. | Does not fabricate Node memory, breaker, quota monitor or session diagnostics. |
| GET/HEAD `/v1/models`, `/api/v1/models` | Stored static/synced/custom IDs, alias/canonical/dual prefixes, configuredOnly, filtering by eligible accounts, key/gateway visibility restrictions, pagination. Required auth is enforced even on HEAD. | The binary registers Kiro, Codex, Antigravity and optionally Groq. Discovery, effort variants, metadata and ordering can differ from Node. |
| POST `/v1/chat/completions`, `/api/v1/chat/completions` | Auth before JSON extraction, 400 for unknown model after admission, real JSON or incremental SSE; never retry a stream already delivered. | OpenAI chat schema only. Not every Node content part, extension, completion accounting or router policy is implemented. |
| GET `/api/providers`, `/api/combos` | Management-scoped, header-only key. No URL key/trusted-header shortcut. Provider projection omits names, e-mail, tokens, upstream metadata and raw errors. Both endpoints return the list and total. | Dashboard cookies, CLI identities and reveal mode are not supported. Combos expose safe targets and explicit context overrides; derived/nested context resolution is not complete. |

## What can run

- **Groq using a normal Groq API key**: the operator can set `RUST_PROXY_ENABLE_GROQ=true`. A pre-existing, active Node `provider_connections` row must have provider `groq`, auth type `apikey`, and a nonempty `api_key`. This adapter always sends to `https://api.groq.com/openai/v1/chat/completions`, never follows redirects, uses no refresh token, and does not accept endpoint overrides from requests or accounts. It drops unsupported logprob options and message names, and omits reasoning effort on the two static non-reasoning models. Unknown extensions fail before sending. See the [official OpenAI compatibility reference](https://console.groq.com/docs/openai); a valid live call may incur usage. Production credentials were not used for tests.
- **Native Kiro, Codex and Antigravity** use the transports described in `crates/providers/README.md`. Codex uses a dedicated HTTP/1.1 pool. A streamed request waiting for dispatch receives an empty chat chunk after one second and every 1.5 seconds until dispatch finishes. Errors after that first frame carry their status in the SSE error object. Combos (`auto/*`) and session affinity still need work.
- The gateway writes per-attempt usage to `usage_history` for JSON and completed streams with usage, even when the client hides streaming usage. It also records upstream errors. Client disconnects can interrupt accounting. The entry includes token counts, status, timing, model, provider, connection and key IDs, and the route when the schema supports it. Quota counters, cost attribution and account labels still differ from Node.
- `RUST_PROXY_ENABLE_GROQ` defaults to **false**. The binary rejects an externally bound enabled gateway without `REQUIRE_API_KEY=true`. Prefer the default loopback bind. Enabling a transport or supplying an API key never overrides route/key policy.
- The client authentication gate recognizes the migrated `api_keys.key_hash`, active state, expiry and revocation. `feature_flags.REQUIRE_API_KEY` can tighten the environment setting without a restart. Existing restricted keys never degrade to anonymous just because another key could. The original's admin cookie, machine token and broader management scopes are not forged. Restrictions that cannot yet be enforced (e.g. metered budgets, token caps, access schedules, IP allowlists, content redaction or configured proxies) are rejected rather than ignored.
- The default `fill-first` strategy selects the first eligible account by priority, breaking ties by most recent update. A provider override takes precedence over the global setting. Other strategies currently rotate the highest-priority group. The gateway skips banned, expired and credit-exhausted accounts. A per-account lock serializes refresh in one process and an atomic compare-and-set guards against stale writers. Missing rotated refresh tokens preserve the old token. Persistence requires a configured field cipher. A pre-stream 401 allows one refresh retry when enabled. A final 402 or 429 parks the affected account and allows another eligible account to serve the request. If all attempts hit limits, the gateway persists a provider cooldown. An explicit entry in `domain_fallback_chains` can route once to another registered native service supporting that model after the gateway rechecks authorization. Failover ends when dispatch returns a stream.

## Reproduce

On Linux with Python 3.11+ and OpenSSL 3, run `python3 scripts/bench-native.py /path/to/backup` after building the release binary. The runner creates a private temporary SQLite copy, disables existing connections there and inserts synthetic fixtures. It starts Rust on loopback port 20138 with a local TLS proxy, refresh disabled and the quota guard off. Header arrival approximates time to first byte. Text gaps are measured per stream, then summarized by median. The fixture waits two milliseconds between events. Its duration excludes connection setup, client processing and gateway work.

The last five batches each send 100 sequential short Codex JSON requests. Each batch reports mean wall and Rust CPU time per request, RSS and PSS snapshots in MiB, and new upstream TLS connections. The usage row delta covers the entire run. For a local comparison, run the same script with release builds in A, B, B, A order. Keep the backup, host and fixture unchanged.

From this directory, using the locked dependencies (pre-fetched when offline):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --locked --offline
cargo build --release --locked --offline
```

Gateway tests seed a temporary SQLite file with a synthetic, migration-shaped schema. They exercise the standard router's two chat aliases against numeric loopback HTTP/SSE, required auth before malformed input, keyless and scoped policies, management redaction, an eight-way refresh race, encrypted/token-preserving CAS, quota rejection, and bounded independently configured fallback. Groq tests use a local mock and verify its fixed production origin separately. No external inference or OAuth request is needed.

For comparative latency, follow the safe runner instructions in [README.md](README.md). Use an independently built original Node standalone at the pinned reference and a fresh release binary from this branch. A one-sided measurement, status match or mocked unit test is **not** proof of end-to-end Node parity or a speedup.
