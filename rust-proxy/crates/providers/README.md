# Inference provider boundaries

Do not point a third-party proxy at a consumer subscription’s private service endpoint or present its native OAuth credentials as an API key. Kiro is accessible via supported native/ACP workflows, not a general-purpose inference proxy. This workspace has no verified vendor-supported use of the Antigravity IDE or native Codex subscription endpoints for this router either.

**Runtime:** the Kiro, Antigravity IDE and native Codex constructors hold no client, URL, or credential. Inference and refresh return a non-retryable HTTP 501. The Kiro startup task does not probe remote quotas, spend credits, or change any account. A configured catalog entry is not proof of an enabled transport. Use a separately configured and documented provider API for production.

**Tests only:** local protocol fixtures are compiled under Rust’s test configuration; constructors accept only numeric loopback origins with an explicit port. They exercise the same chat response types as the server, not live vendor accounts:

| Fixture | Behaviors covered |
| --- | --- |
| HTTP Responses | Upstream always streams; chat text, function arguments, terminal/usage-only chunks, opt-in public summaries and single-use rotating refresh grants. |
| Cloud Code | Project-bound envelope, schema coercion, native function calls, safety stop, late usage, and same-client Google-style refresh. |
| Kiro | Fragmented AWS EventStream and CRC, public response continuity scoped by caller/account/model, redaction of private parts, bounded 429 backoff, and trusted quota decisions. |

Only public text, tool data and deliberately returned public summaries enter output. Private reasoning and native signatures are neither replayed nor exposed. In the Kiro fixture, a definitive 402 or unambiguous exhausted allowance is distinguished from a transient failure, an available trial, or enabled overage. The fixture never disables a real account. Waiting beyond a retry budget returns the provider’s Retry-After instead of retrying early.

Run from rust-proxy/:

    cargo test -p omniroute-providers --locked --offline
    cargo clippy -p omniroute-providers --all-targets --locked --offline -- -D warnings

The zero-egress regression uses an intercepting loopback proxy to confirm that all three public constructors and the startup quota task send no requests, even when given invented active credentials. Passing these checks is not a claim of live vendor parity or OAuth entitlement.
