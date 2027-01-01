# `crates/telegram-bot` Implementation Plan (Rust)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the clean-room, `#![forbid(unsafe_code)]` Rust Telegram Bot API 10.5 application crate (`telegram-bot`) for `@CenvyBot`, covering commands, Privacy-Mode-ON `/newplan` setup, private-in-group ephemeral PayNow QR delivery, 2-step settlement confirmation, polite escalating Cron billing & outbox draining, and the Phase-2 `ReceiptVisionProvider` seam.

**Architecture:** Seven focused modules under `crates/telegram-bot/src/`: `telegram_api.rs` (Bot API 10.5 types, `TelegramApi` trait, optional `ReqwestTelegramClient`), `callbacks.rs` (strict `<= 64`-byte codec), `formatting.rs` (HTML escaping, SGD formatter, billing/status/reminder cards), `vision.rs` (`ReceiptVisionProvider` seam), `setup_flow.rs` + `commands.rs` (commands & guided setup), `callbacks_handler.rs` + `router.rs` (ephemeral QR, 2-step settle, top-level update router), and `scheduler.rs` (Cron billing + batched outbox drainer).

**Tech Stack:** Rust 2024, `paynow-qr`, `ledger-core`, `storage`, `serde`, `serde_json`, optional `reqwest` (0.12, `rustls-tls`, `multipart`, `json`, feature `http-client`). All MIT/Apache-2.0.

**Spec:** [docs/superpowers/specs/2027-01-01-telegram-bot-design.md](../specs/2027-01-01-telegram-bot-design.md)

## Global Constraints

- `#![forbid(unsafe_code)]`; zero panics in library code; MIT/Apache-2.0 dependencies only.
- Must compile cleanly both with `default` (`http-client`) AND with `--no-default-features` (for `wasm32` Cloudflare Workers!).
- Every `callback_data` string must be `<= 64` UTF-8 bytes (enforced by `encode_callback`).
- Raw PayNow proxies must NEVER appear in chat text, captions, logs, callback data, or errors; `/newplan` must attempt `deleteMessage` immediately after host enters their proxy.
- Every `CallbackQuery` must be answered via `answer_callback_query` even on errors or unauthorized taps.
- All user-controlled text in `parse_mode: "HTML"` messages must pass through `escape_html`.
- Outbox drainer enforces `max_batch` (`1..=25`, default `20`), applies outcomes in a single `apply_outbox_outcomes` batch, backs off on `429 retry_after`, and sets `dm_enabled = false` on permanent `403` DM errors.

## Review Focus

- **Ephemeral `sendPhoto` fails on older client / chat restriction:** Must gracefully fall back to DM `sendPhoto` (when `dm_enabled`) or send a deep-link button `https://t.me/<bot>?start=qr_<plan_id>`, never crashing or leaking private balances publicly (pinned in Task 3).
- **Non-host clicking `✓ Confirm`, `✗ Reject`, or `Bulk Confirm`, or double-tap race:** Must reject non-host with `show_alert: true` and zero ledger entry; racing second confirm sees `apply_claim_transition == Ok(false)` and does not double-notify (pinned in Task 3).
- **Settled or credited member (`<= 0` cents) clicking "My PayNow QR":** Must NOT generate a 0-cent QR; replies with friendly settled/credit message (pinned in Task 3).
- **User blocked bot in DM (`403 Forbidden`) during scheduled outbox drain:** Must flip `dm_enabled = false` and mark outbox row `'failed'` without infinite retries (pinned in Task 4).
- **HTML injection via plan names or Telegram display names (`<script>`, `&`, `<`):** All HTML messages escape user-supplied strings so Telegram never returns `400 Bad Request` (pinned in Task 1 & Task 2).

---

### Task 1: Crate Scaffold, Bot API 10.5 Client/Trait, 64-Byte Callback Codec, Formatting & Vision Seam

**Files:**
- Create: `crates/telegram-bot/Cargo.toml`
- Create: `crates/telegram-bot/src/telegram_api.rs`
- Create: `crates/telegram-bot/src/callbacks.rs`
- Create: `crates/telegram-bot/src/formatting.rs`
- Create: `crates/telegram-bot/src/vision.rs`
- Create: `crates/telegram-bot/src/lib.rs`
- Test: `crates/telegram-bot/tests/callbacks_and_formatting_tests.rs`

- [ ] **Step 1: Create `Cargo.toml` and failing `tests/callbacks_and_formatting_tests.rs`**
- [ ] **Step 2: Verify RED (`cargo test -p telegram-bot --test callbacks_and_formatting_tests`)**
- [ ] **Step 3: Implement `telegram_api.rs`, `callbacks.rs`, `formatting.rs`, `vision.rs`, `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p telegram-bot`, `cargo check -p telegram-bot --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(telegram-bot): scaffold Bot API 10.5 client, 64-byte callbacks, formatting, and vision seam`)**

---

### Task 2: Commands & Privacy-Mode-ON `/newplan` Guided Setup Flow

**Files:**
- Create: `crates/telegram-bot/src/context.rs`
- Create: `crates/telegram-bot/src/setup_flow.rs`
- Create: `crates/telegram-bot/src/commands.rs`
- Modify: `crates/telegram-bot/src/lib.rs`
- Test: `crates/telegram-bot/tests/commands_and_setup_tests.rs`

- [ ] **Step 1: Write failing `tests/commands_and_setup_tests.rs`** (mock `TelegramApi` + real in-memory `SqliteExecutor` `CenvyRepository` testing `/start` DM + deep links `dm_` & `qr_`, full `/newplan` multi-step setup + proxy `deleteMessage` + zero raw phone leakage, `/status`, `/credit`, `/editplan`, `/snooze`, `/export` CSV document, `/forget`, `/cancel`, `/help`).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `context.rs`, `setup_flow.rs`, `commands.rs` and export from `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p telegram-bot`, `--no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(telegram-bot): implement commands and Privacy-Mode-safe /newplan flow`)**

---

### Task 3: Ephemeral PayNow QR Delivery, 2-Step Settlement & Update Router

**Files:**
- Create: `crates/telegram-bot/src/callbacks_handler.rs`
- Create: `crates/telegram-bot/src/router.rs`
- Modify: `crates/telegram-bot/src/lib.rs`
- Test: `crates/telegram-bot/tests/settlement_and_qr_tests.rs`

- [ ] **Step 1: Write failing `tests/settlement_and_qr_tests.rs`** (real `paynow-qr` PNG generation + real `SqliteExecutor` + mock `TelegramApi` testing ephemeral `sendPhoto` QR, fallback to DM / deep-link when ephemeral fails, settled/credited member skipping QR, `paid` → host `ok`/`no`/`bulk`, non-host alert rejection, racing double-confirm guard, `join`, `snz`).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `callbacks_handler.rs`, `router.rs`, and export `handle_telegram_update` in `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p telegram-bot`, `--no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(telegram-bot): add ephemeral PayNow QR flow, 2-step settlement, and update router`)**

---

### Task 4: Scheduled Billing & Polite Escalating Reminder Outbox Coordinator

**Files:**
- Create: `crates/telegram-bot/src/scheduler.rs`
- Modify: `crates/telegram-bot/src/lib.rs`
- Test: `crates/telegram-bot/tests/scheduler_tests.rs`

- [ ] **Step 1: Write failing `tests/scheduler_tests.rs`** (testing pre-09:00 SGT skip, 09:00 SGT idempotent billing + group summary enqueue, Day +3/+7/+14 grouped reminders skipping paid/pending/snoozed, `max_batch` cap, `429 retry_after` backoff, `403` DM auto-disable, and single-batch outcome persistence).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `scheduler.rs` and export `run_scheduled_tick`, `ScheduledTickOptions`, `TickStats` in `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test --workspace`, `cargo check -p telegram-bot --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(telegram-bot): add idempotent billing scheduler and batched outbox drainer`)**
