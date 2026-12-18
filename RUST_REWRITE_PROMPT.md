# Prompt Lanjutan Full Rewrite Backend OmniRoute ke Rust (PR #2 — Cloud Agent)

Kita sedang melakukan full rewrite seluruh backend OmniRoute dari Node.js dan Next.js ke Rust di repository `Alecto1b/omnirouter-rust` (fork dari `cheaper-inference/OmniRoute`) pada branch `feat-rust-backend-rewrite`, sambil mempertahankan frontend dan dashboard UI tetap dalam TypeScript agar pada akhirnya disajikan sebagai static bundle oleh Rust tanpa server Node.js sama sekali.

## Konteks Lingkungan Cloud Agent

- Kamu berjalan di sandbox cloud agent yang meng-clone repo `Alecto1b/omnirouter-rust` (branch `feat-rust-backend-rewrite`).
- Tidak ada akses ke file lokal mesin user (`/home/alecto/.omniroute/storage.sqlite`, `.env`, atau systemd). Seluruh referensi kode OmniRoute ada langsung di dalam repo ini (`open-sse/`, `src/lib/`, `src/app/`).
- Semua pengujian di cloud agent harus bersifat self-contained menggunakan unit test dan integration test dengan database SQLite sementara (temporary file/in-memory) serta mock HTTP/SSE server. Jangan pernah hardcode secret, API key, token, atau data akun asli.
- Jangan taruh `/` di nama branch dan jangan tambahkan AI attribution di commit message. Gunakan conventional commits.

## Kondisi Repo Saat Ini (Setelah Merge PR #1 `ecb692dd`)

PR #1 sudah di-merge ke `feat-rust-backend-rewrite`. Workspace `rust-proxy/` sudah terpecah rapi menjadi 6 crate (`core`, `storage`, `translator`, `providers`, `routing`, `server`), lolos `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, dan `cargo test --workspace` (22 tests), dan saat dites di mesin user memakai backup `storage.sqlite` hanya memakan **8,22 MB PSS / 10,76 MB RSS**.

### Temuan Kritis dari Smoke Test Lokal PR #1 (Wajib Diperbaiki di PR #2)
1. **Bug parser `.env` di `crates/core/src/config.rs`**: `dotenvy` gagal dan langsung membuat proses exit error saat membaca file `.env` asli user karena ada baris dengan nilai tanpa tanda kutip yang mengandung spasi, seperti `NODE_OPTIONS=--require /home/alecto/.omniroute/kiro-429-retry.cjs`. Ganti pembaca `.env` dengan parser per-baris yang aman (abaikan komentar `#` dan baris kosong, split pada `=` pertama, trim whitespace, hilangkan quote luar jika ada, tetap izinkan spasi di nilai tanpa quote, dan tidak error pada variable tak dikenal).
2. **`PendingPolicy` & Inference masih mengembalikan `503`**: `GET /v1/models` dan `POST /v1/chat/completions` masih mengembalikan `503` karena policy `ChatAdmission`, `crates/routing`, dan eksekutor provider live belum diimplementasikan.

## Target PR #2 (Menuju Inference End-to-End yang Bisa Dipakai Harian)

Fokus PR #2 adalah membuat `omniroute-rust` benar-benar bisa melayani traffic harian user dari `storage.sqlite` eksisting (sambil tetap menjaga kompatibilitas penuh dengan seluruh schema SQLite OmniRoute):

1. **Perbaiki `crates/core/src/config.rs`**:
   - Ganti `dotenvy` dengan parser `.env` per-baris yang toleran terhadap nilai berspasi tanpa tanda kutip (tambah unit test untuk kasus `NODE_OPTIONS=--require /path/with/file.cjs`).
2. **Lengkapi `crates/storage`**:
   - Query baca koneksi aktif (`provider_connections` beserta `provider_specific_data.clientSecret` terdekripsi), lookup API key lewat SHA-256 `api_keys.key_hash`, baca `key_value` (`customModels`, `syncedAvailableModels`, `modelAliases`), simpan token hasil refresh (`save_tokens`), `mark_rate_limited`, `set_active`, `record_usage`, dan `PRAGMA data_version`.
   - Jaga `busy_timeout=2000`, `cache_size=-4000`, `mmap_size=0` agar RAM tetap kecil.
3. **Lengkapi `crates/routing` & `ChatAdmission` di `crates/server`**:
   - Validasi Bearer token terhadap `api_keys.key_hash` jika `REQUIRE_API_KEY=true`.
   - Resolusi model (prefix `kr/`|`kiro/`, `cx/`|`codex/`, `agy/`|`antigravity/`, alias di `key_value`, dan fallback unprefixed).
   - Rotasi akun aktif (`is_active = 1`) dengan skip cooldown (`rate_limited_until`), singleflight lock per koneksi (`tokio::sync::Mutex`) untuk refresh token (wajib untuk Codex rotating refresh token), retry otomatis setelah 401 refresh, dan failover ke akun berikutnya pada 402/429.
4. **Lengkapi 3 Provider Aktif Utama di `crates/providers` & `crates/translator`** (mengacu ke `open-sse/` di repo ini):
   - **Kiro**: OpenAI -> Kiro request translation (role alternation, `<system-reminder>`, tool specs/calls, >10k tool relocation, deterministic `uuidv5` `conversationId`, thinking mode + `reasoning_effort`), integrasi `kiro/thinking.rs` (LRU 2.000 entri + fallback retry 400) dan `translator/kiro_eventstream.rs`, fallback endpoint `runtime.us-east-1.kiro.dev` -> `codewhisperer.us-east-1.amazonaws.com`, native 429 retry loop (`KIRO_429_MAX_ATTEMPTS`/`MIN_DELAY_MS`/`MAX_DELAY_MS` + fresh `Amz-Sdk-Invocation-Id`), dual OAuth refresh (AWS SSO OIDC `builder-id` + Kiro Social `imported`), dan `run_quota_guard` (interval `KIRO_QUOTA_GUARD_INTERVAL_SECS` 120s, spacing 1.5s antar akun, nonaktifkan akun saat kredit habis atau `402`).
   - **Codex**: OpenAI Chat <-> Codex HTTP Responses SSE (`response.output_text.delta`, reasoning deltas -> `reasoning_content`, tool calls, `response.completed` usage, filter `codex.*`, `CODEX_CLIENT_VERSION`, `chatgpt-account-id`), dan rotating OAuth refresh (`auth.openai.com/oauth/token`).
   - **Antigravity**: OpenAI Chat <-> Cloud Code `v1internal:streamGenerateContent?alt=sse` (fallback `daily-cloudcode-pa.sandbox.googleapis.com` -> `cloudcode-pa.googleapis.com`), sanitasi JSON schema Gemini, dukungan `reasoning_effort` + `include_thoughts`, `thoughtSignature`, dan Google OAuth refresh (`oauth2.googleapis.com/token`).
5. **Endpoint Server yang Harus Aktif di `crates/server`**:
   - `GET /api/health` & `GET /api/monitoring/health`
   - `GET /v1/models` (dukung `?configuredOnly=true&prefix=alias` dengan menggabungkan katalog provider + `key_value` `customModels`/`syncedAvailableModels`)
   - `POST /v1/chat/completions` & `POST /api/v1/chat/completions` (SSE streaming + non-stream JSON, tool calls, `reasoning_effort`, `include_thoughts`)
   - `GET /api/providers` (metadata ter-sanitasi: `id`, `provider`, `isActive`, `testStatus` — tanpa token/email/secret) & `GET /api/combos` (`{"combos":[]}`)

## Verifikasi Sebelum PR #2 Dibuka

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`
- `cargo test --workspace --locked --offline` (tambahkan test untuk `.env` parser berspasi, storage SQLite ops, routing failover + singleflight refresh, Kiro translator + 429 retry + quota guard, Codex SSE, Antigravity SSE + schema sanitizer)
- `cargo build --release --locked --offline`
- Smoke test binary dengan temp SQLite + mock upstream server, lalu laporkan hasil test dan checklist verifikasi lokal untuk user.
