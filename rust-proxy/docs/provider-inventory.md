# Provider coverage: count transports, not cards

Reference: Node v3.8.52 at `9ecddd15a18bc3e8ecb2db0c045f083956bace10`. At Rust fork `9c4f3c27eb1b4f81ef5a59593799097f84f5650d`, these Git trees match the reference exactly: `open-sse` (0012ddba), `src/shared/constants` (de59633c), and `tests/unit` (3b809bb1). Counts below describe these commits, not later upstream releases, live provider uptime, or a passing full-stack compatibility test.

| Distinct question | Result | Source |
|---|---:|---|
| How many dashboard provider IDs? | 372 | The ten maps in `src/shared/constants/providers.ts::_PROVIDER_SECTIONS` |
| How many of those cards have the `llm` service tag? | 312 | The merged cards' `serviceKinds` |
| How many primary SSE registry IDs? | 289 | `open-sse/config/providers/index.ts::REGISTRY`; `providerRegistry.ts::getRegisteredProviders` returns its keys |
| How many primary IDs also have a card tagged `llm`? | 282 | Exact ID join, not alias matching |
| How many named lazy dispatch slots? | 141 names | `open-sse/executors/index.ts::lazyExecutors`, including aliases |
| How many primary IDs have an exact lazy-dispatch slot? | 80; 209 do not | Same ID on both sides. E.g. `nlpcloud` declares `executor: default` yet has specialized runtime dispatch |
| How many primary IDs suggest a shared bearer-key Chat adapter? | 176 candidates | `format: openai` + `authType: apikey` + `authHeader: bearer` + LLM card + no exact lazy slot |

These sets overlap. Do not sum them. Seven of the 289 have a card **without** an LLM tag: deepai, haiper, ideogram, kie, leonardo, udio, veoaifree-web. Search, cloud-agent tasks, audio/image/video, system routes and admin cards are not all chat endpoints. Among the 141 dispatch names are aliases and real adapters outside the primary registry (for example Azure OpenAI). For `jules` the chat dispatcher explicitly rejects the request by design; it is a task service. The source also guards 20 search IDs for the search endpoint, and separately guards retired names (e.g. `gemini-cli`, `qwen-web` and `felo-web`). A dashboard “deprecated” notice, notably Kiro's, is not the 410 retirement guard.

## Families on the primary Node registry

| Declared format | Count |
|---|---:|
| openai | 265 |
| claude | 10 |
| openai-responses | 4 |
| gemini | 3 |
| antigravity, cursor | 2 each |
| kiro, clova, custom | 1 each |

Auth declarations: 248 apikey, 23 oauth, 10 optional, 8 none. These labels describe upstream configuration, not necessarily the visible connect flow. An OpenAI label is not evidence that a raw Chat Completions passthrough works. Examples: xAI has dedicated dispatch and an alternate Responses path, and Ideogram has an OpenAI label but is not an LLM card. Anthropic Messages, Gemini and Codex Responses need their own body and stream translation. Kiro and Antigravity are named native protocol adapters.

## Rust baseline and next slice

At the specified public Rust commit, `rust-proxy/src/main.rs` registers Kiro, Codex, Antigravity; their execute/refresh bodies return “not yet implemented.” The fourth `ProviderKind` is generic OpenAI-compatible; it has a fixed-endpoint transport in `crates/providers/src/compatible.rs`, but the binary does not register it and its model list is empty. `crates/server/src/lib.rs::router` selects `PendingPolicy`. This is different from new local commits or mock fixtures, and none of these observations imply live parity.

**Next: Groq via the official bearer-key API.** Start with an explicit provider profile and trusted endpoint, rather than claiming all 176. Its fixtures expose a real difference from generic Rust passthrough: drop unsupported log-probability fields and message names; normalize requested effort only on the correct model; preserve tool linkage on the forwarded body. The original reference tests `tests/unit/groq-field-strip-wiring.test.ts` and `tests/unit/thinking-budget-groq-12134.test.ts` also distinguish `groq/compound` (no reasoning effort) from `openai/gpt-oss-20b` (keep supported effort). The three fixtures accompanying this inventory exercise the real Node field-strip helper offline; they do not test a Rust Groq adapter or call the service. Compare them against the Rust mock upstream before advertising Groq. Also verify non-stream JSON, fragmented SSE with normal termination, per-model catalog and error handling, and fail-closed handling for unconfigured providers. Cerebras is another bounded bearer-key fixture target; Anthropic Messages and Google Gemini need separate translation suites.

## Reproduce

In a complete checkout, with the project dev dependencies (including TypeScript) and Node 24, from repository root:

```sh
node rust-proxy/scripts/provider-inventory.cjs .
node rust-proxy/scripts/provider-inventory.cjs . --json > provider-coverage.json
node --test rust-proxy/scripts/provider-inventory.test.cjs rust-proxy/scripts/groq-request-contract.test.cjs
```

Inventory only parses the source AST: no provider imports, secrets, account DB, or upstream requests. The separate Groq source-oracle test runs the pure Node field sanitizer on synthetic requests. The JSON contains every registry row, specialty-dispatch name, card, and candidate ID; the new scripts do not modify eligibility or stand up an inference route.
