# OmniRoute Node contract baseline for the Rust rewrite

## What is pinned

| Role | Repository and commit | Version |
| --- | --- | --- |
| Fair Node reference | [Node source co-located with the Rust target](https://github.com/Alecto1b/omnirouter-rust/tree/9c4f3c27eb1b4f81ef5a59593799097f84f5650d), inherited from [upstream `9ecddd15`](https://github.com/cheaper-inference/OmniRoute/commit/9ecddd15a18bc3e8ecb2db0c045f083956bace10) | 3.8.52 |
| Rust target audited | [`feat-rust-backend-rewrite` snapshot `9c4f3c27`](https://github.com/Alecto1b/omnirouter-rust/commit/9c4f3c27eb1b4f81ef5a59593799097f84f5650d) | phase-one source, not a parity release |
| Upstream upgrade target, not the benchmark baseline | [`release/v3.8.56` snapshot `dec10ad4`](https://github.com/cheaper-inference/OmniRoute/commit/dec10ad4cfa5b2b2e75901c14822fa33461b8806) | 3.8.56 |

The [exact fork comparison](https://github.com/cheaper-inference/OmniRoute/compare/dec10ad4cfa5b2b2e75901c14822fa33461b8806...Alecto1b:9c4f3c27eb1b4f81ef5a59593799097f84f5650d)
reports merge base `9ecddd15a18bc3e8ecb2db0c045f083956bace10`, eight fork-side commits, and
13,488 upstream-side commits. The fork-side paths are `rust-proxy/**` and one rewrite plan, not
changes to the Node handlers. The two base revisions therefore are **not** interchangeable.
At the sampled upstream tip the main probe/auth-status handler files are byte-for-byte identical
but middleware and routing config are not; [monitoring](https://github.com/cheaper-inference/OmniRoute/blob/dec10ad4cfa5b2b2e75901c14822fa33461b8806/src/app/api/monitoring/health/route.ts)
adds an authenticated provider-pool view, and [models](https://github.com/cheaper-inference/OmniRoute/tree/dec10ad4cfa5b2b2e75901c14822fa33461b8806/src/app/api/v1/models)
adds discovery filters, query and health routes, and response metadata. Porting those is separate
from matching the fork.

## Parity gates

The left column below is the pinned Node contract. The Rust column is a **source reading**
of the [router](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/rust-proxy/crates/server/src/lib.rs),
[health handlers](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/rust-proxy/crates/server/src/health.rs),
[error mapping](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/rust-proxy/crates/server/src/error.rs),
and [Axum fixture expectations](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/rust-proxy/crates/server/tests/gateway.rs).
It does not assert results from running that exact Rust server.

| Node endpoint and expected fixture response | Rust 9c4f3c27 | Can time as equivalent? |
| --- | --- | --- |
| [`GET /api/health`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/health/route.ts): public 200 JSON, **exactly** `status:"ok"` and an ISO UTC `timestamp`; `Cache-Control: no-store, no-cache, must-revalidate`; no DB or instance details. | Same nominal handler contract. | Yes, if full HTTP preflight passes (probe capacity only). |
| [`GET /api/health/ping`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/health/ping/route.ts): public 200 with those two fields plus a nonnegative integer `latencyMs`. Probe failure yields 503 with exactly `{status:"error",error:"db_query_failed"}` or `"ping_failed"` on thrown error. | Same nominal success envelope/header; branches distinguish false/query failure and raised/storage error. Failure injection needs separate tests. | 200 case only, same isolated controllable DB state after warmup. Time client elapsed, not the implementation's JSON `latencyMs`. |
| [`GET/HEAD /healthz`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/healthz/route.ts), [`/readyz`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/readyz/route.ts): lifecycle readiness, 200 `ok\n` or 503 `starting\n` / `stopping\n`. [`/livez`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/livez/route.ts): liveness always 200 `ok\n`. All plain text, no-store, HEAD bodyless with GET Content-Length. | No corresponding routes. `/api/health` is not an equivalent readiness response. | No. |
| [`GET /api/monitoring/health`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/monitoring/health/route.ts): empty healthy fixture still gives anonymous `{status:"healthy",setupComplete:boolean}`. Authorized view includes system, connections, breakers, quota/session/admission/WAL metrics; results share a 30-second snapshot cache, not access rights. | Static `{status:"ok"}` regardless of monitoring state/management role. | No: different schema and work. |
| [`HEAD /v1/models`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/v1/models/route.ts): handler 200, application/json, zero body, no catalog build. [Client API policy](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/server/authz/policies/clientApi.ts) can deny before that handler. Handler OPTIONS advertises `GET, HEAD, OPTIONS`. | Unconditional 200 HEAD at `/v1/models` only; no explicit OPTIONS or `/api/v1/models` alias. | Probe only, characterise policy differences separately. Do not use 200 HEAD as proof model enumeration is available. |
| [`GET /v1/models`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/v1/models/catalogResponse.ts): authorized JSON `{object:"list",data:[...]}`, model visibility/order, optional cursor metadata, complete Content-Length, specialized client metadata. | 503 pending production policy. No model discovery, per-key catalog or paging flows in the current router. | No. A faster 503 isn't a faster catalog. |
| [`GET /api/auth/status`](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/auth/status/route.ts): 200 `{"authenticated":false}` without a valid dashboard session, true only after verification. [Model endpoint auth](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/app/api/v1/models/catalogRequest.ts): handler denial 401 `error.type/error.code:"invalid_api_key"` and the corresponding message. Outer policy denial instead uses code `AUTH_002` with [correlation_id](https://github.com/Alecto1b/omnirouter-rust/blob/9c4f3c27eb1b4f81ef5a59593799097f84f5650d/src/server/authz/pipeline.ts). | No dashboard auth-status route; phase-one structured errors use a numeric HTTP code and distinct type values. | No. Pin client-visible status, type, code, and layer in tests before claiming error parity. |

## Repeat the original-handler tests

From a trusted checkout of this revision plus the test file, with the supported Node version:

```sh
node --experimental-vm-modules --test rust-proxy/scripts/node-reference-contract.test.mjs
```

Runs the real TypeScript handler code without Next or npm dependencies installed. Explicit mocks replace
Next response/cookies, database calls, session verification and background diagnostics. Tests cover the
three lifecycle phases, healthy and two failed DB probe responses, public vs authorized monitoring and cache
separation, session-state shapes, HEAD/OPTIONS and HEAD policy, catalog auth failures and successful format,
pagination, and large UTF-8 response length. Tests for catalog formatting feed preselected models; no claim
is made about catalog DB assembly or full HTTP middleware. Do not time this test command as a benchmark.

## Full HTTP benchmark preflight

1. Use two clean local release-style builds from the pinned source/artifact SHAs, sequential under the
   same machine resource constraints. No copied profile, credentials, app environment file or real provider.
   Use fresh synthetic data for both and restrict listeners and traffic to loopback; turn off periodic
   external work. Do not use the older host-specific comparison script.
2. Verify method/status, content type, privacy-safe schema and required response headers on **every**
   accepted workload before comparing. Ignore actual clock/timer values, not their existence or type.
   Track rejects/timeouts separately; never count failures in successful throughput. Skip any workload
   that has no functional match or whose policy precondition differs.
3. Start with the two public probes. Separate cold startup, warm serial latency and concurrent load;
   keep connection reuse, warmup, duration and concurrency fixed. Record counts, p50/p95/p99,
   throughput, process-tree RSS, errors, and the exact Node/Rust artifact versions.
4. Add models, management, and JSON/SSE inference only after matching behavior is available, with one
   identical synthetic catalog and loopback upstream for both implementations. TTFB/first streamed token,
   complete terminal frame, and whole-response latency are different measurements.

The no-dependency unit run does not supply those HTTP performance numbers. This snapshot's cloud
checkout has no built standalone Node server or install tree. Starting the production entry point
requires the pinned dependencies/artifact; skipping that build is not a passing end-to-end check.
