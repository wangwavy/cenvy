# Sub-Project 5 Design Spec: `crates/runtime` (Rust)

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Deployable, `#![forbid(unsafe_code)]` Rust 2024 runtime wiring all four library crates (`paynow-qr`, `ledger-core`, `storage`, `telegram-bot`) into a transport-agnostic core (`--no-default-features` WASM/Cloudflare Workers-ready), a portable native Axum + SQLite single-binary server with built-in local `getUpdates` long-polling mode, and real-bank PayNow QR test-vector generation + deployment configs (`wrangler.toml`, `Dockerfile`, `.env.example`).

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Zero `unsafe` code (`#![forbid(unsafe_code)]`), zero panics in library code, MIT/Apache-2.0 dependencies only.
  * Transport-agnostic `RuntimeApp<E, A>` compiling cleanly with `--no-default-features` (no Axum/Tokio/SQLite dependencies) so it can be embedded directly in a `wasm32` Cloudflare Worker or any HTTP host.
  * Expose `POST /webhook` with constant-time validation of Telegram's `X-Telegram-Bot-Api-Secret-Token` header; return `401` on invalid/missing secret, `413` on bodies `> 1 MiB`, `400` on malformed JSON, `405` on non-POST, and `200 OK` on valid updates.
  * Expose `GET /health` returning `200 { "ok": true, "service": "cenvy", "db": "ok" }` (verifying DB connectivity with `SELECT 1`) or `503 { "ok": false, "service": "cenvy", "db": "error" }` on DB failure.
  * Execute scheduled Cron tick every 15 minutes (`*/15 * * * *`):
    * Runs billing generation when SGT clock >= `BILLING_HOUR_SGT` (default `9`, clamped `0..=23`).
    * Drains up to `CRON_BATCH_LIMIT` (default `20`, clamped `1..=25`) due `outbox_messages` per tick (`<= 35` total SQL + API subrequests — safely below Cloudflare Workers Free's 50-subrequest limit).
  * Provide a portable native **Axum 0.8 + Tokio + bundled SQLite** single binary (`cenvy`) with:
    * `cenvy serve`: runs migrations on startup, serves `GET /health` + `POST /webhook`, and runs an optional background 15-min scheduler.
    * `cenvy poll`: local `getUpdates` long-polling + background scheduler so `@CenvyBot` runs locally on Windows/macOS/Linux with zero HTTPS/ngrok setup.
    * `cenvy set-webhook <url>` & `cenvy set-commands`: registers webhook + bot command menu on Telegram.
    * `cenvy keygen`: generates OS-CSPRNG `PROXY_ENCRYPTION_KEY_B64` (32-byte base64) and `TELEGRAM_WEBHOOK_SECRET` (64-char hex).
    * `cenvy generate-test-qrs --mobile +65... [--out ./tmp-test-qrs]`: generates 4 bank-compatibility PayNow QR PNGs (`01-fixed-with-ref-and-expiry.png`, `02-fixed-with-ref-no-expiry.png`, `03-fixed-no-ref.png`, `04-editable-static.png`) for manual verification on DBS digibank, PayLah!, OCBC Digital, and UOB TMRW.
  * Ship $0/mo Cloudflare Workers Free `wrangler.toml` (`*/15 * * * *`, D1 binding, zero paid features) and a multi-stage `Dockerfile` for zero vendor lock-in.
* **Non-Goals:** Admin web dashboard / Mini App UI (Phase 2), GitHub Actions paid deployment secrets, Cloudflare Email Worker auto-matching (Phase 2).
* **Anti-Goals:** Leaking bot tokens, webhook secrets, encryption keys, or raw PayNow proxies in logs, `Debug` output, errors, or `wrangler.toml`; non-constant-time secret comparison; exceeding Workers Free's 50-subrequest budget.

## 2. Environment & Security Configuration
* Secrets (via `.env` locally, Docker env, or `wrangler secret put`; NEVER committed):
  * `TELEGRAM_BOT_TOKEN`
  * `TELEGRAM_WEBHOOK_SECRET` (32+ hex chars)
  * `PROXY_ENCRYPTION_KEY_B64` (32-byte random base64 AES-256-GCM key)
* Non-secret config (`wrangler.toml` vars / env defaults):
  * `BOT_USERNAME` (default `"CenvyBot"`)
  * `CRON_BATCH_LIMIT` (default `20`, clamped `1..=25`)
  * `BILLING_HOUR_SGT` (default `9`, clamped `0..=23`)
  * `CENVY_DB_PATH` (default `"cenvy.db"`, native only)
  * `CENVY_BIND_ADDR` (default `"0.0.0.0:8080"`, native only)
* `RuntimeConfig` implements custom `Debug` redacting `bot_token`, `webhook_secret`, and `proxy_encryption_key_b64`.
* Constant-time secret check iterates over `max(a.len(), b.len())` XORing bytes and mixing `a.len() ^ b.len()` with zero early exit, rejecting empty `expected_secret`.
