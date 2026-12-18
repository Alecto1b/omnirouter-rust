# Prompt Lanjutan Full Rewrite Backend OmniRoute ke Rust (PR #4 — Live Cutover Readiness)

Kita sedang melanjutkan rewrite backend OmniRoute dari Node.js ke Rust di repository `Alecto1b/omnirouter-rust` pada branch `feat-rust-backend-rewrite` (setelah PR #1, PR #2, dan PR #3 di-merge).

## Konteks Lingkungan Cloud Agent

- Kamu berjalan di sandbox cloud agent yang meng-clone repo `Alecto1b/omnirouter-rust` (branch `feat-rust-backend-rewrite`).
- Tidak ada akses ke file lokal mesin user (`/home/alecto/.omniroute/storage.sqlite`, `.env`, atau systemd). Seluruh referensi kode OmniRoute ada langsung di dalam repo ini (`open-sse/`, `src/lib/`, `src/app/`).
- Semua pengujian di cloud agent harus bersifat self-contained menggunakan temp SQLite DB dan mock HTTP/SSE server. Jangan pernah hardcode secret, API key, token, atau data akun asli.
- Jangan taruh `/` di nama branch baru dan jangan tambahkan AI attribution di commit message. Gunakan conventional commits.

## Tujuan PR #4

Menjadikan `omniroute-rust` siap diuji **menggantikan `omniroute.service` Node.js yang aktif di port `20128`** untuk pemakaian harian user (`kiro`, `codex`, dan `antigravity`), lengkap dengan unit systemd dan script switch + rollback yang aman.

## Yang Harus Dikerjakan

1. **Aktifkan Eksekutor Live untuk 3 Provider Aktif (`crates/providers/`)**:
   - Lepas pembatasan di `crates/providers/src/restricted.rs` untuk `kiro`, `codex`, dan `antigravity`, lalu hubungkan ke implementasi live masing-masing berdasarkan referensi TypeScript di `open-sse/` dan `src/lib/`:
     - **Kiro**: OpenAI -> Kiro request translation, AWS EventStream decoder (`crates/translator/src/kiro_eventstream.rs`), fallback endpoint `runtime.us-east-1.kiro.dev` -> `codewhisperer.us-east-1.amazonaws.com`, native 429 retry (`KIRO_429_MAX_ATTEMPTS`, `KIRO_429_MIN_DELAY_MS`, `KIRO_429_MAX_DELAY_MS`, fresh `Amz-Sdk-Invocation-Id`), thinking-history LRU (`kiro/thinking.rs` + fallback retry 400 tanpa thinking injection), dual OAuth refresh (AWS SSO OIDC `builder-id` + Kiro Social `imported`), dan aktifkan background task `run_quota_guard` (`KIRO_QUOTA_GUARD_INTERVAL_SECS`, jeda 1.5s antar akun, nonaktifkan akun saat kredit habis atau `402`).
     - **Codex**: OpenAI Chat <-> Codex HTTP Responses SSE (`CODEX_CLIENT_VERSION`, `chatgpt-account-id`, reasoning deltas, tool calls, usage, filter `codex.*`), dan rotating OAuth refresh (`auth.openai.com/oauth/token`) dengan singleflight lock + atomic compare-and-set ke SQLite.
     - **Antigravity**: OpenAI Chat <-> Cloud Code `v1internal:streamGenerateContent?alt=sse` (fallback `daily-cloudcode-pa.sandbox.googleapis.com` -> `cloudcode-pa.googleapis.com`), sanitasi JSON schema Gemini, dukungan `reasoning_effort` + `include_thoughts`, `thoughtSignature`, dan Google OAuth refresh (`oauth2.googleapis.com/token`).
2. **Kompatibilitas Client Lokal & Bind Address**:
   - Pastikan `POST /v1/chat/completions`, `POST /api/v1/chat/completions`, `GET /v1/models` (`?configuredOnly=true&prefix=alias` membaca `key_value` `customModels`/`syncedAvailableModels`), `GET /api/providers`, `GET /api/combos`, `GET /api/health`, dan `GET /api/monitoring/health` berfungsi penuh untuk client `pi` CLI dan `opencode` menggunakan `storage.sqlite` eksisting (WAL + enkripsi `enc:v1:`).
   - Dukung `RUST_PROXY_HOST=0.0.0.0` (atau default konfigurasi via `~/.omniroute/.env` / systemd override) jika diakses dari container Docker lokal.
3. **Siapkan Artefak Cutover & Rollback yang Aman (`rust-proxy/deploy/` & `rust-proxy/scripts/`)**:
   - Buat `rust-proxy/deploy/omniroute-rust.service` (systemd user unit untuk menjalankan binary release dengan `sd_notify` dan membaca `/home/alecto/.omniroute/.env`).
   - Buat `rust-proxy/scripts/omniroute-ui.sh` untuk menyalakan dashboard Next.js OmniRoute secara on-demand di port `20129` dengan `OMNIROUTE_DISABLE_BACKGROUND_SERVICES=1` (supaya tidak bentrok refresh token Codex).
   - Buat `rust-proxy/scripts/switch-to-rust.sh` (membackup `storage.sqlite` + unit systemd lama, menonaktifkan `kiro-quota-guard.timer`, dan mengarahkan `omniroute.service` ke binary Rust di `:20128`) serta `rust-proxy/scripts/rollback-to-node.sh` (mengembalikan `omniroute.service` + `kiro-quota-guard.timer` ke Node.js dalam 1 perintah).

## Verifikasi Wajib Sebelum Membuka PR

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`
- `cargo test --workspace --locked --offline` (semua unit & integration test termasuk E2E mock Kiro, Codex, dan Antigravity lulus)
- `cargo build --release --locked --offline`
- Sertakan panduan singkat langkah uji coba di mesin lokal user (`switch-to-rust.sh`, cek `pi` CLI + `bench-compare.py`, dan `rollback-to-node.sh`).
