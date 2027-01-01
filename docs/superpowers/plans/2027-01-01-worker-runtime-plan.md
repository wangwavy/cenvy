# `crates/runtime` Implementation Plan (Rust)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Wire all four library crates (`paynow-qr`, `ledger-core`, `storage`, `telegram-bot`) into a `#![forbid(unsafe_code)]` Rust 2024 runtime (`crates/runtime`) with a `--no-default-features` WASM/Cloudflare-ready core, a portable native Axum + SQLite single-binary server + local long-polling mode, a real-bank PayNow QR test-vector CLI, and Cloudflare Workers Free / Docker deployment configs.

**Architecture:** Focused modules under `crates/runtime/src/`: `error.rs`, `security.rs` (constant-time webhook secret verifier), `config.rs` (redacted `RuntimeConfig`, env loader, CSPRNG `keygen`), `id_gen.rs` (`SystemIdGenerator`), `app.rs` (transport-agnostic `RuntimeApp<E, A>` handling `/health`, `/webhook`, and `scheduled`), plus `native-server`-gated `server.rs` (Axum HTTP + background 15-min Tokio scheduler), `polling.rs` (`getUpdates` local runner + `setWebhook`/`setMyCommands`), `test_qrs.rs` (4 bank test PNGs), `env_file.rs` (zero-dep `.env` parser), and `src/bin/cenvy.rs`.

**Tech Stack:** Rust 2024, `paynow-qr`, `ledger-core`, `storage`, `telegram-bot`, `serde`, `serde_json`, `base64`, `getrandom`, optional `axum` (0.8) + `tokio` (1). All MIT/Apache-2.0.

**Spec:** [docs/superpowers/specs/2027-01-01-worker-runtime-design.md](../specs/2027-01-01-worker-runtime-design.md)

## Global Constraints

- `#![forbid(unsafe_code)]`; zero panics in library code; MIT/Apache-2.0 dependencies only.
- Must compile and pass tests cleanly BOTH with default features (`native-server`) AND with `--no-default-features` (for `wasm32` Cloudflare Workers!).
- `POST /webhook` must verify `X-Telegram-Bot-Api-Secret-Token` in constant time, reject missing/invalid secrets with `401` before parsing JSON or touching the update router, reject bodies `> 1 MiB` with `413`, and reject malformed JSON with `400`.
- Secrets (`TELEGRAM_BOT_TOKEN`, `TELEGRAM_WEBHOOK_SECRET`, `PROXY_ENCRYPTION_KEY_B64`) are NEVER logged, printed in `Debug`/errors, or committed to `wrangler.toml`.
- `CRON_BATCH_LIMIT` is clamped to `1..=25` (default `20`), and a full 20-message Cron tick must execute `<= 35` total SQL + API subrequests.
- `wrangler.toml` targets 100% Cloudflare Workers Free + D1 Free + 1 Cron Trigger (`*/15 * * * *`) with zero Durable Objects, Queues, or Workflows.

## Review Focus

- **Webhook secret timing / empty / length mismatch:** Missing, empty, shorter, or mismatched `X-Telegram-Bot-Api-Secret-Token` headers must return `401` in constant time and never invoke `handle_telegram_update` (pinned in Task 1).
- **Malformed JSON or oversized body on `POST /webhook`:** Must return `400` / `413` cleanly without panicking or echoing raw request body (pinned in Task 1 & Task 2).
- **DB outage on `GET /health`:** Must return `503` with `{ "ok": false, "service": "cenvy", "db": "error" }` (pinned in Task 1).
- **Cloudflare Workers 50-subrequest budget proof:** A 20-message scheduled outbox drain must complete in `<= 35` total SQL + API calls, proven by counting doubles (pinned in Task 1).
- **Portable native Axum parity & local polling:** Native server runs migrations on startup, enforces `401`/`400`/`405`/`404`/`200`, and `polling` advances offsets cleanly (pinned in Task 2).

---

### Task 1: Crate Scaffold, Constant-Time Security, Config, ID Generator & `RuntimeApp` (+ Subrequest Budget Proof)

**Files:**
- Create: `crates/runtime/Cargo.toml`
- Create: `crates/runtime/src/error.rs`
- Create: `crates/runtime/src/security.rs`
- Create: `crates/runtime/src/config.rs`
- Create: `crates/runtime/src/id_gen.rs`
- Create: `crates/runtime/src/app.rs`
- Create: `crates/runtime/src/lib.rs`
- Test: `crates/runtime/tests/app_and_security_tests.rs`

- [ ] **Step 1: Create `Cargo.toml` and failing `tests/app_and_security_tests.rs`**
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `error.rs`, `security.rs`, `config.rs`, `id_gen.rs`, `app.rs`, `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p runtime`, `cargo test -p runtime --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(runtime): scaffold transport-agnostic RuntimeApp, constant-time security, and subrequest budget tests`)**

---

### Task 2: Portable Native Axum HTTP Server, Background Scheduler & Local `getUpdates` Polling Mode

**Files:**
- Create: `crates/runtime/src/server.rs`
- Create: `crates/runtime/src/polling.rs`
- Modify: `crates/runtime/src/lib.rs`
- Test: `crates/runtime/tests/server_and_polling_tests.rs`

- [ ] **Step 1: Write failing `tests/server_and_polling_tests.rs`** (real ephemeral Axum server + `reqwest` HTTP assertions + mock `TelegramApi` polling/command/webhook registration tests).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `server.rs` and `polling.rs` (gated `#[cfg(feature = "native-server")]`) and export from `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p runtime`, `cargo test -p runtime --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(runtime): add portable Axum HTTP server, background scheduler, and local polling mode`)**

---

### Task 3: Single-Binary `cenvy` CLI, Bank PayNow QR Test Generator & Cloudflare/Docker Deployment Configs

**Files:**
- Create: `crates/runtime/src/env_file.rs`
- Create: `crates/runtime/src/test_qrs.rs`
- Create: `crates/runtime/src/bin/cenvy.rs`
- Modify: `crates/runtime/src/lib.rs`
- Create: `crates/runtime/wrangler.toml`
- Create: `crates/runtime/.dev.vars.example`
- Create: `.env.example`
- Create: `Dockerfile`
- Test: `crates/runtime/tests/cli_and_test_qrs_tests.rs`

- [ ] **Step 1: Write failing `tests/cli_and_test_qrs_tests.rs`** (real 4-PNG bank test-vector generation + PNG/payload verification, `.env` parser edge cases, `keygen` verification with `ProxyCipher::from_base64`, `cenvy --help` and `cenvy keygen` CLI smoke tests).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `env_file.rs`, `test_qrs.rs`, `src/bin/cenvy.rs`, `wrangler.toml`, `.dev.vars.example`, `.env.example`, `Dockerfile`**
- [ ] **Step 4: Verify GREEN (`cargo test --workspace`, `cargo test -p runtime --no-default-features`, clippy both profiles, fmt)**
- [ ] **Step 5: Commit (`feat(runtime): add cenvy CLI, bank PayNow QR test generator, and Workers/Docker configs`)**
