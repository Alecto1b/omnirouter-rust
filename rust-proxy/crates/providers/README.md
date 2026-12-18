# Native inference providers

These executors talk to the same private endpoints the Node.js OmniRoute uses for Kiro, native Codex and Antigravity. Using them with a consumer subscription may conflict with the vendor's terms. Operators are responsible for that decision.

| Provider | Upstream | Refresh |
| --- | --- | --- |
| Kiro | AWS EventStream from `runtime.us-east-1.kiro.dev`, falling back to `codewhisperer.us-east-1.amazonaws.com` on 401/403/404 or the two known 400 bodies. Up to `KIRO_429_MAX_ATTEMPTS` 429 retries, each with a fresh `Amz-Sdk-Invocation-Id`. Signed reasoning is replayed from an LRU and dropped after a signature 400. | AWS SSO OIDC for `builder-id` (with client registration), Kiro Social for `imported`. |
| Codex | HTTP Responses SSE at `chatgpt.com/backend-api/codex/responses`, with `chatgpt-account-id`, `CODEX_CLIENT_VERSION`, reasoning summaries, tool calls and usage. `codex.*` events are ignored. | Rotating refresh at `auth.openai.com/oauth/token`. |
| Antigravity | Cloud Code `v1internal:streamGenerateContent?alt=sse`, `daily-cloudcode-pa` then `cloudcode-pa`. Gemini schema sanitizing, `reasoning_effort`, `include_thoughts`, and `thoughtSignature` replay. | Google OAuth at `oauth2.googleapis.com/token`. |

The server refreshes a token five minutes before expiry and after a 401. Each connection uses a single-flight lock, and the new token is saved with a compare-and-set on the old one. Set `OMNIROUTE_TOKEN_REFRESH=off` when another process owns refresh, for example when testing against a copy of a live database.

`run_quota_guard` checks every active Kiro account each `KIRO_QUOTA_GUARD_INTERVAL_SECS` (default 120, `0` disables). It waits 1.5 s between accounts and deactivates an account when its credits are exhausted or the usage endpoint returns 402.

Tests use loopback fixtures only and never reach a vendor. Run them from rust-proxy/:

    cargo test -p omniroute-providers --locked --offline
    cargo clippy -p omniroute-providers --all-targets --locked --offline -- -D warnings
