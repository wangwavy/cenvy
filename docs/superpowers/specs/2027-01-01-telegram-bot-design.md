# Sub-Project 4 Design Spec: `packages/telegram-bot`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Transport-agnostic Telegram Bot API 10.5 application layer implementing group & DM commands, guided setup sessions (Privacy Mode ON), private-in-group ephemeral PayNow QR delivery, 2-step settlement confirmation, polite reminder copy, and cron billing orchestration.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Use raw Web Standards `fetch()` + `FormData` against Telegram Bot API 10.5 (zero heavy Node-only bot frameworks; trivially mockable in tests; native support for new Bot API 10.2â€“10.5 fields like `ephemeral_message_parameters`).
  * Work with **Telegram Privacy Mode ON** (all interactive setup steps use inline buttons + `ForceReply` prompts so the bot never snoops on normal group chatter).
  * Deliver per-member locked-amount PayNow QRs **privately inside the group** via Bot API 10.2/10.3 `sendPhoto` with `ephemeral_message_parameters: { callback_query_id }` when a member taps **"My PayNow QR"**, with automatic fallback (1. try ephemeral photo in group â†’ 2. if Telegram returns error, try DM if `dm_enabled` â†’ 3. prompt deep-link button `t.me/<bot>?start=qr_<planId>`).
  * Protect host privacy: when host enters their PayNow mobile during `/newplan`, attempt `deleteMessage` on that message immediately, warn if bot lacks delete permission, and show only the masked proxy (`+65 **** 5678`) in all captions and summaries.
  * Keep every `callback_data` payload **<= 64 UTF-8 bytes** with structured compact codes.
  * Provide a **Cron Billing & Reminder Coordinator** that computes due cycles and overdue reminders via `ledger-core` and writes idempotent `outbox_messages` rows (plus drains <=20 rows per tick respecting `429 retry_after`).
* **Non-Goals:** Telegram Mini App frontend (Phase 2), receipt OCR (Phase 2), bank email parsing (Phase 2), voice notes.
* **Anti-Goals:** Spamming group chats with 6 separate QR photos every month, exposing raw phone numbers in public chat text, or letting non-hosts confirm payments for a plan they don't own.

## 2. Approaches Considered
1. **Use `grammY` / `telegraf` framework** â€” Mature, but adds abstraction over brand-new Bot API 10.2â€“10.5 `ephemeral_message_parameters` and pulls extra bundle size.
2. **Thin, strictly-typed clean-room Telegram Bot API 10.5 client + pure update router** *(Recommended & Selected)* â€” ~150 lines of clean `fetch()` code, first-class support for `ephemeral_message_parameters`, zero third-party runtime dependencies, trivial deterministic test doubles (mock `TelegramApi` interface), and 100% clean IP.

## 3. Command & Interaction Flows

### Commands
* `/start [payload]` â€” In DM: marks `dm_enabled = 1`, shows PDPA privacy notice; if deep-linked (`dm_<chatId>` or `qr_<planId>`), confirms DM reminders or sends the requested PayNow QR photo directly. In group: shows concise quick-start guide.
* `/newplan` (in group) â€” Guided multi-step session stored in `setup_sessions` (15-min TTL, owned by initiating user):
  1. Plan name (e.g., `Spotify Family`)
  2. Total SGD amount (e.g., `20.98`)
  3. Billing cadence (inline buttons: Monthly / Quarterly / Half-Yearly / Yearly)
  4. Billing day (1â€“31; warns that 29â€“31 clamps on short months)
  5. Host PayNow proxy (mobile `+65...` or UEN; bot tries to delete message immediately; recommends DM setup if chat is large)
  6. Members join via **"Join Plan"** button on a group card (self-opt-in solves Telegram's lack of a "list all group members" API!) + Host taps **"Finish Setup"** (chooses whether Host shares a seat & rounding mode).
* `/status` â€” Shows net running balances for all active plans in the group (who owes, who's settled, who's in credit, pending claims) with inline buttons: **"My PayNow QR"**, **"I Paid"**, **"Enable DM Reminders"** (deep link).
* `/editplan` (host only) â€” Update total price, cadence, billing day, PayNow proxy, pause/resume plan, or remove/pause a member (changes apply to future cycles only).
* `/credit <amount>` (host replies to a member's message or picks from member buttons) â€” Records an upfront prepayment or manual adjustment (e.g., friend paid S$21.00 for 6 months).
* `/snooze` (or inline button on reminder) â€” Member snoozes reminders for 48 hours.
* `/export` (host/member) â€” Sends a JSON/CSV summary document of the group's ledger.
* `/forget` â€” Deletes caller's encrypted PayNow proxies (blocks only if caller owns an active plan without handing it over first, offering archive option) and anonymizes their display name.
* `/cancel` â€” Abandons any active setup session.

### Inline Button Callback Protocol (`<= 64` bytes UTF-8)
* `join:<planId>` â€” Member joins a plan during/after setup.
* `qr:<planId>` â€” Sends private ephemeral PayNow QR photo for caller's exact net balance owed (`> 0`); if `<= 0`, responds ephemerally *"You're all settled! (Credit: S$X.XX)"*.
* `paid:<planId>` â€” Creates a `'pending'` `PaymentClaim` for caller's net balance and posts/DMs a 1-tap host confirmation card (`âœ“ Confirm` / `âœ— Not Received`).
* `ok:<claimId>` â€” Host-only: confirms claim, credits ledger, edits card to `âœ“ Confirmed`, notifies member.
* `no:<claimId>` â€” Host-only: rejects claim, re-enables reminders, notifies member.
* `bulk:<planId>` â€” Host-only: confirms all currently pending claims for that plan in one tap.
* `snz:<planId>` â€” Member snoozes reminders for 48 hours (in SGT).

### Polite Reminder Tone Escalation
* **Day 0 (Billing Day):** Neutral monthly group summary card with buttons (`My PayNow QR`, `I Paid`, `DM Reminders`).
* **Day +3 (`gentle`):** Friendly ping tagging only unpaid members without a pending claim (`"Friendly nudge for <Plan> â€” tap My PayNow QR whenever you're free"` + `Snooze 48h`).
* **Day +7 (`firm`):** Clear follow-up listing exact net balances owed.
* **Day +14 (`final`):** Final cycle reminder noting arrears will carry into next month's QR automatically.

## 4. Public API Surface
* `TelegramApi` interface + `createTelegramHttpClient(token: string, fetchImpl?: typeof fetch)`
* `encodeCallback` / `decodeCallback` (strict 64-byte guard)
* `handleTelegramUpdate(update: TelegramUpdate, deps: BotDeps): Promise<void>`
* `runScheduledTick(nowUtc: Date, deps: BotDeps): Promise<TickStats>` (generates due cycles + reminders into outbox, then drains up to `maxBatch = 20` pending outbox items)
