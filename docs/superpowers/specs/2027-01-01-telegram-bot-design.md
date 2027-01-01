# Sub-Project 4 Design Spec (Rust): `crates/telegram-bot`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Transport-agnostic, `#![forbid(unsafe_code)]` Rust Telegram Bot API 10.5 application layer for **Cenvy** (`@CenvyBot`), implementing Privacy-Mode-ON guided setup, private-in-group ephemeral PayNow QR delivery with graceful fallback, 2-step host confirmation, PDPA `/export` & `/forget`, subrequest-bounded scheduled billing & polite chasing, and the Phase-2 `ReceiptVisionProvider` seam.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Zero heavy Telegram bot frameworks; clean typed `TelegramApi` trait (cfg-split `Send + Sync` native / `?Send` `wasm32`, matching `SqlExecutor`) + optional `ReqwestTelegramClient` behind `feature = "http-client"`.
  * Native Bot API 10.2–10.5 `ephemeral_message_parameters` support on `sendPhoto` & `sendMessage`.
  * Privacy Mode stays **ON**: guided `/newplan` uses inline buttons + `force_reply` prompts stored in `setup_sessions` (15-min TTL).
  * Strict `<= 64`-byte UTF-8 `callback_data` codec (`join`, `qr`, `paid`, `ok`, `no`, `bulk`, `snz`, `st`, `ed`, `nav`, `bill`).
  * Zero raw PayNow proxies in group text, logs, errors, or callback payloads; attempt `deleteMessage` immediately after host enters proxy during `/newplan`.
  * Batched Cron billing & reminder outbox drainer (`<= 25` sends/tick, atomic `claim_due_outbox_with_lease`, single `apply_outbox_outcomes_and_disable_dms` batch, `429 retry_after` backoff with 3x retry headroom, `403` DM auto-disable).
  * Phase-2 `ReceiptVisionProvider` trait accepting raw image bytes and returning `ledger_core::ExtractedReceipt` so Vision LLM receipt parsing plugs straight into `verify_receipt_totals`.
* **Non-Goals:** HTTP server/routing (lives in SP5 `crates/runtime`), Telegram Mini App UI (Phase 2).
* **Anti-Goals:** Spamming groups with per-member QR photos, letting non-hosts confirm/reject/bulk-confirm claims, generating locked-amount 0-cent QRs (settled `S$0.00` balances and host previews intentionally generate editable-amount PayNow QRs without `I Paid` buttons), or leaving `CallbackQuery` unanswered.

## 2. Public Rust API Surface (`crates/telegram-bot/src/lib.rs`)
* `TelegramApi`, `TelegramApiError`, `AnswerCallbackQueryRequest`, `CopyTextButton`, `EditMessageTextRequest`, `EphemeralMessageParameters`, `ForceReply`, `InlineKeyboardButton`, `InlineKeyboardMarkup`, `ReplyMarkup`, `SendDocumentRequest`, `SendMessageRequest`, `SendPhotoRequest`, `TelegramCallbackQuery`, `TelegramChat`, `TelegramMessage`, `TelegramPhotoSize`, `TelegramUpdate`, `TelegramUser`, `percent_encode_url_component`, `telegram_share_url`
* `#[cfg(feature = "http-client")] ReqwestTelegramClient`
* `CallbackAction`, `encode_callback`, `decode_callback`
* `MemberBalanceDisplay`, `PlanStatusSummary`, `ReminderMember`, `escape_html`, `format_billing_card`, `format_reminder_text`, `format_sgd`, `format_status_text`, `parse_sgd_to_cents`
* `ReceiptVisionProvider`, `VisionError` (Phase-2 AI receipt seam)
* `BotContext<'a, E, A, I>`, `BotError`, `IdGenerator`, `handle_telegram_update`, `handle_command`, `parse_command`, `handle_callback_query`
* `SETUP_SESSION_TTL_SECS`, `setup_session_key`, `start_new_plan_flow`, `handle_setup_text_reply`, `handle_setup_callback`, `handle_edit_callback`
* `ScheduledTickOptions`, `TickStats`, `run_scheduled_tick`
