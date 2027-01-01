# `packages/telegram-bot` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the transport-agnostic Telegram Bot API 10.5 application layer delivering guided plan setup (with Privacy Mode ON), private-in-group ephemeral PayNow QR photos, 2-step payment confirmation, `/credit` / `/editplan` / `/export` / `/forget`, and idempotent Cron billing & reminder outbox orchestration.

**Architecture:** Five modules under `packages/telegram-bot/src/`: `telegram-api.ts` (thin typed `fetch()` client supporting Bot API 10.2â€“10.5 `ephemeral_message_parameters`), `callbacks.ts` (strict `<= 64`-byte callback codec), `formatting.ts` (polite reminder copy, SGD formatter, HTML escaping), `handlers.ts` (update router for commands, setup replies, and inline button callbacks), and `scheduler.ts` (due-cycle generation + reminder enqueue + rate-limit-aware outbox drainer).

**Tech Stack:** TypeScript 5.x (strict, ESM), `@cenvy/paynow-qr`, `@cenvy/ledger-core`, `@cenvy/storage`, Web Standards `fetch` & `FormData`, Vitest. Zero external bot frameworks.

**Spec:** [docs/superpowers/specs/2027-01-01-telegram-bot-design.md](../specs/2027-01-01-telegram-bot-design.md)

## Global Constraints

- Zero third-party runtime dependencies beyond workspace packages (`@cenvy/paynow-qr`, `@cenvy/ledger-core`, `@cenvy/storage`).
- Every `callback_data` string must be **<= 64 UTF-8 bytes** (enforced by `encodeCallback`).
- Telegram **Privacy Mode stays ON**: interactive setup uses inline buttons + `ForceReply` replies, never assuming the bot sees unaddressed group chat messages.
- Raw PayNow mobile numbers must **never** be sent in group text captions, logs, or callback payloads; attempt `deleteMessage` immediately after host submits their proxy during `/newplan`.
- Every `CallbackQuery` must be answered via `answerCallbackQuery` even when sending an ephemeral photo or rejecting unauthorized taps.
- Outbox drainer respects `maxBatch` (default `20`), backs off on Telegram `429 retry_after`, and disables `dm_enabled` on permanent `403` DM blocks.

## Review Focus

- **Ephemeral `sendPhoto` rejected by Telegram or older client:** If `sendPhoto` with `ephemeral_message_parameters` fails, the bot must gracefully fall back to DM (when `dm_enabled === true`) or reply with a deep-link button (`https://t.me/<bot>?start=qr_<planId>`) rather than crashing or posting the user's private balance publicly (pinned in Task 3).
- **Non-host clicking `âœ“ Confirm` / `âœ— Reject` / `Bulk Confirm`:** Must reject with an alert (`show_alert: true`) and emit zero ledger entries (pinned in Task 3).
- **Member in credit or settled clicking "My PayNow QR":** Must NOT generate a zero-amount QR; must reply with a friendly *"You're all settled!"* (showing credit if `< 0`) (pinned in Task 3).
- **User blocked bot in DM (`403 Forbidden`) during scheduled reminder drain:** Outbox drainer must flip `dm_enabled = 0` for that user and re-route or mark cleanly instead of retrying forever (pinned in Task 4).
- **HTML injection via plan names or Telegram display names (`<script>`, `&`, `<`):** All user-controlled text embedded in `parse_mode: 'HTML'` messages must pass through `escapeHtml` so malformed tags never cause Telegram `400 Bad Request` (pinned in Task 1 & Task 2).

---

### Task 1: Telegram Bot API 10.5 Client, Callback Codec & Formatting

**Files:**
- Create: `packages/telegram-bot/package.json`
- Create: `packages/telegram-bot/tsconfig.json`
- Create: `packages/telegram-bot/src/telegram-api.ts`
- Create: `packages/telegram-bot/src/callbacks.ts`
- Create: `packages/telegram-bot/src/formatting.ts`
- Test: `packages/telegram-bot/test/callbacks-and-formatting.test.ts`

**Interfaces:**
- Consumes: `ReminderTone` from `@cenvy/ledger-core`
- Produces:
  ```ts
  export interface EphemeralParams {
    receiver_user_id?: number;
    callback_query_id?: string;
    replace_callback_query_message?: boolean;
  }
  export interface TelegramApiError extends Error {
    readonly statusCode: number;
    readonly retryAfterSec?: number;
  }
  export interface TelegramApi {
    sendMessage(params: { chat_id: string | number; text: string; parse_mode?: 'HTML'; reply_markup?: unknown; ephemeral_message_parameters?: EphemeralParams }): Promise<{ message_id: number }>;
    sendPhoto(params: { chat_id?: string | number; photo: Uint8Array; filename?: string; caption?: string; parse_mode?: 'HTML'; reply_markup?: unknown; ephemeral_message_parameters?: EphemeralParams }): Promise<{ message_id: number }>;
    sendDocument(params: { chat_id: string | number; document: Uint8Array; filename: string; caption?: string }): Promise<{ message_id: number }>;
    editMessageText(params: { chat_id: string | number; message_id: number; text: string; parse_mode?: 'HTML'; reply_markup?: unknown }): Promise<void>;
    answerCallbackQuery(params: { callback_query_id: string; text?: string; show_alert?: boolean }): Promise<void>;
    deleteMessage(params: { chat_id: string | number; message_id: number }): Promise<void>;
    rawCall(method: string, payload: Record<string, unknown>): Promise<unknown>;
  }
  export function createTelegramHttpClient(token: string, fetchImpl?: typeof fetch): TelegramApi;

  export type CallbackAction =
    | { kind: 'join'; planId: string }
    | { kind: 'qr'; planId: string }
    | { kind: 'paid'; planId: string }
    | { kind: 'ok'; claimId: string }
    | { kind: 'no'; claimId: string }
    | { kind: 'bulk'; planId: string }
    | { kind: 'snz'; planId: string }
    | { kind: 'setup'; key: string; value: string };
  export function encodeCallback(action: CallbackAction): string;
  export function decodeCallback(data: string): CallbackAction | null;

  export function escapeHtml(s: string): string;
  export function formatSgd(cents: number): string; // e.g. 350 -> 'S$3.50', -700 -> '-S$7.00'
  export function formatReminderText(params: { planName: string; tone: ReminderTone; mentions: readonly { userId: string; name: string; owesCents: number }[]; proxyMask: string }): string;
  ```

- [ ] **Step 1: Create `packages/telegram-bot/package.json` & `tsconfig.json`**

Declare `"name": "@cenvy/telegram-bot"`, workspace deps on `@cenvy/paynow-qr`, `@cenvy/ledger-core`, `@cenvy/storage`, dev deps `vitest`, `typescript`. Run `pnpm install`.

- [ ] **Step 2: Write the failing test in `packages/telegram-bot/test/callbacks-and-formatting.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { decodeCallback, encodeCallback } from '../src/callbacks.js';
import { escapeHtml, formatReminderText, formatSgd } from '../src/formatting.js';

describe('callbacks', () => {
  it('round-trips every callback kind and enforces the 64-byte Telegram UTF-8 limit', () => {
    const actions = [
      { kind: 'qr' as const, planId: 'p_01JZX9K3M4N5' },
      { kind: 'paid' as const, planId: 'p_01JZX9K3M4N5' },
      { kind: 'ok' as const, claimId: 'cl_01JZX9K3M4N5' },
      { kind: 'setup' as const, key: 'cad', value: 'monthly' },
    ];
    for (const a of actions) {
      const encoded = encodeCallback(a);
      expect(new TextEncoder().encode(encoded).length).toBeLessThanOrEqual(64);
      expect(decodeCallback(encoded)).toEqual(a);
    }
    expect(() => encodeCallback({ kind: 'qr', planId: 'x'.repeat(70) })).toThrow();
  });
});

describe('formatting', () => {
  it('escapes HTML special characters and formats integer cents cleanly', () => {
    expect(escapeHtml('<Spotify & "Friends">')).toBe('&lt;Spotify &amp; &quot;Friends&quot;&gt;');
    expect(formatSgd(350)).toBe('S$3.50');
    expect(formatSgd(-705)).toBe('-S$7.05');
    const msg = formatReminderText({
      planName: 'Spotify <Fam>',
      tone: 'gentle',
      mentions: [{ userId: '42', name: 'Alice & Co', owesCents: 350 }],
      proxyMask: '+65 **** 4567',
    });
    expect(msg).toContain('Spotify &lt;Fam&gt;');
    expect(msg).toContain('tg://user?id=42');
    expect(msg).toContain('S$3.50');
  });
});
```

- [ ] **Step 3: Run test to verify it fails**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: FAIL.

- [ ] **Step 4: Implement `telegram-api.ts`, `callbacks.ts`, and `formatting.ts`**

In `telegram-api.ts`, serialize `sendPhoto` & `sendDocument` with standard Web `FormData` + `Blob([new Uint8Array(bytes)])` and JSON-stringified `ephemeral_message_parameters` / `reply_markup`; parse Telegram error responses (`{ ok: false, error_code, description, parameters: { retry_after } }`) into `TelegramApiError`.

- [ ] **Step 5: Run test to verify it passes**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add packages/telegram-bot
git commit -m "feat(telegram-bot): add Bot API 10.5 client, 64-byte callback codec, and HTML formatting"
```

---

### Task 2: Command Handlers & Guided `/newplan` Setup Flow (Privacy Mode ON)

**Files:**
- Create: `packages/telegram-bot/src/types.ts` (minimal `TelegramUpdate` + `BotDeps`)
- Create: `packages/telegram-bot/src/setup-flow.ts`
- Create: `packages/telegram-bot/src/commands.ts`
- Test: `packages/telegram-bot/test/commands-and-setup.test.ts`

**Interfaces:**
- Consumes: `TelegramApi`, `CenvyRepository`, `parsePayNowProxy`, `maskPayNowProxy`, `computeMemberBalances`, `encodeCallback`, `escapeHtml`, `formatSgd`
- Produces:
  ```ts
  export interface BotDeps {
    readonly api: TelegramApi;
    readonly repo: CenvyRepository;
    readonly botUsername: string;
    readonly now: () => Date;
    readonly idGen: () => string;
  }
  export function handleCommandMessage(msg: TelegramMessage, deps: BotDeps): Promise<void>;
  export function handleSetupReply(msg: TelegramMessage, deps: BotDeps): Promise<boolean>;
  export function handleSetupCallback(cq: TelegramCallbackQuery, action: Extract<CallbackAction, { kind: 'setup' }>, deps: BotDeps): Promise<void>;
  ```

- [ ] **Step 1: Write the failing test in `packages/telegram-bot/test/commands-and-setup.test.ts`**

Write an in-memory `createMockTelegramApi()` recording all outgoing calls, paired with real `node:sqlite` `CenvyRepository`. Assert:
1. `/start` in DM marks `dm_enabled = 1` and includes the PDPA privacy notice.
2. `/newplan` walks through `name` â†’ `total` (`20.98`) â†’ `cadence` (`monthly`) â†’ `anchorDay` (`1`) â†’ `proxy` (`+6591234567`) â†’ calls `deleteMessage` on the proxy message, never echoes `91234567` in any sent message, persists the encrypted plan in D1/SQLite, and posts a group card with a `"Join Plan"` button.
3. `/credit 21.00` by host on a replied member message appends a `credit_prepay` entry of `2100` cents; non-host `/credit` is rejected.
4. `/status`, `/editplan`, `/export` (calls `sendDocument` with JSON ledger), and `/forget` work end-to-end.

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: FAIL.

- [ ] **Step 3: Implement `types.ts`, `setup-flow.ts`, and `commands.ts`**

Store setup session state under key `${chatId}:${userId}` with 15-minute TTL (`setup_sessions`). Each text prompt uses `{ force_reply: true, selective: true }` so Privacy Mode stays ON. Wrap `deleteMessage` on the proxy message in `try/catch` (if bot lacks admin delete right, append a one-line warning advising the host to delete their phone-number message). Strip `@botUsername` suffix from group commands (`/status@mybot` â†’ `/status`).

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/telegram-bot/src/types.ts packages/telegram-bot/src/setup-flow.ts packages/telegram-bot/src/commands.ts packages/telegram-bot/test/commands-and-setup.test.ts
git commit -m "feat(telegram-bot): implement commands and Privacy-Mode-safe /newplan flow"
```

---

### Task 3: Ephemeral PayNow QR Button, 2-Step Settlement & Update Router

**Files:**
- Create: `packages/telegram-bot/src/callbacks-handler.ts`
- Create: `packages/telegram-bot/src/router.ts`
- Test: `packages/telegram-bot/test/settlement-and-qr.test.ts`

**Interfaces:**
- Consumes: `generatePayNowQrPng`, `transitionClaim`, `assertCanCreateClaim`, `computeMemberBalances`, `addCivilDays`, `toSgtCivilDate`, `BotDeps`
- Produces:
  ```ts
  export function handleTelegramUpdate(update: TelegramUpdate, deps: BotDeps): Promise<void>;
  ```

- [ ] **Step 1: Write the failing test in `packages/telegram-bot/test/settlement-and-qr.test.ts`**

Test with real `node:sqlite` + real `generatePayNowQrPng` + mock `TelegramApi`:
1. Member owing `350` cents taps `qr:<planId>` â†’ calls `sendPhoto` with `ephemeral_message_parameters: { callback_query_id }`, valid PNG bytes (`0x89, 0x50, 0x4E, 0x47`), caption containing `S$3.50` and `+65 **** 4567` (never raw phone number), and answers callback query.
2. When ephemeral `sendPhoto` throws a mocked `400` error â†’ falls back to DM `sendPhoto` if `dm_enabled === true`, or sends a deep-link button `https://t.me/<bot>?start=qr_<planId>` if `dm_enabled === false`.
3. Settled/credited member (`<= 0` cents) tapping `qr:<planId>` â†’ sends no QR photo, replies with `"all settled"`.
4. Member taps `paid:<planId>` â†’ creates pending claim; non-host tapping `ok:<claimId>` is rejected with `show_alert: true` and zero ledger entry; host tapping `ok:<claimId>` credits `350` cents and updates balance to `0`.
5. Host tapping `bulk:<planId>` confirms all pending claims atomically.
6. Member tapping `snz:<planId>` sets `snoozedUntilSgt = todaySgt + 2 days`.

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: FAIL.

- [ ] **Step 3: Implement `callbacks-handler.ts` and `router.ts`**

Always call `answerCallbackQuery` in a `finally`/explicit branch. Compute expiry date as `addCivilDays(todaySgt, 14).replaceAll('-', '')` for PayNow QR `Tag 26/04` and compact reference `<PLANSHORT>-<YYYYMM>`. Enforce host-only authorization for `ok`, `no`, and `bulk`.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/telegram-bot/src/callbacks-handler.ts packages/telegram-bot/src/router.ts packages/telegram-bot/test/settlement-and-qr.test.ts
git commit -m "feat(telegram-bot): add ephemeral PayNow QR delivery, 2-step settlement, and router"
```

---

### Task 4: Scheduled Billing & Polite Reminder Outbox Coordinator

**Files:**
- Create: `packages/telegram-bot/src/scheduler.ts`
- Create: `packages/telegram-bot/src/index.ts`
- Test: `packages/telegram-bot/test/scheduler.test.ts`

**Interfaces:**
- Consumes: `advanceCycleDate`, `buildCycleDebits`, `computeMemberBalances`, `cycleKeyFromDate`, `evaluateReminders`, `toSgtCivilDate`, `toSgtHour`, `CenvyRepository`, `TelegramApi`
- Produces:
  ```ts
  export interface ScheduledTickOptions {
    billingHourSgt?: number; // default 9
    maxBatch?: number;       // default 20 (stays safely under CF Workers 50-subrequest limit)
  }
  export interface TickStats {
    readonly cyclesCreated: number;
    readonly remindersEnqueued: number;
    readonly outboxSent: number;
    readonly outboxRetried: number;
    readonly outboxFailed: number;
  }
  export function runScheduledTick(nowUtc: Date, deps: BotDeps, options?: ScheduledTickOptions): Promise<TickStats>;
  ```

- [ ] **Step 1: Write the failing test in `packages/telegram-bot/test/scheduler.test.ts`**

Test with real `node:sqlite` + mock `TelegramApi`:
1. Before 09:00 SGT (`00:45 UTC`), due plans are not yet billed; at `01:00 UTC` (09:00 SGT), due plan creates cycle `2027-01`, debits active non-host members, advances `nextBillDate` to `2027-02-01`, enqueues 1 group billing card, and drains it in the same tick.
2. Re-running `runScheduledTick` 15 minutes later (`01:15 UTC`) is a complete no-op (`cyclesCreated: 0, outboxSent: 0`).
3. On Day +3 (`2027-01-04 09:00 SGT`), unpaid members without pending claims get 1 `gentle` reminder; members who already paid or tapped "I Paid" are excluded.
4. When `TelegramApi.rawCall` throws `429` with `retryAfterSec: 12`, outbox row is rescheduled (`attempts += 1`, `nextAttemptAt = now + 12s`, `status = 'pending'`).
5. When a DM send throws `403`, `users.dm_enabled` is flipped to `0` and outbox row is marked `'failed'` without infinite retry loops.
6. `maxBatch: 2` drains strictly 2 messages per tick, leaving the rest `'pending'` for the next tick.

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/telegram-bot test`
Expected: FAIL.

- [ ] **Step 3: Implement `packages/telegram-bot/src/scheduler.ts` and `packages/telegram-bot/src/index.ts`**

Group reminder actions by `(planId, cycleId, offsetDays)` into **1 group message per plan/offset** (instead of spamming 1 message per member) â€” and enqueue optional DMs only for members with `dmEnabled === true`. Respect `maxBatch` (clamped `1..25`). Export public API from `src/index.ts`.

- [ ] **Step 4: Run tests and typecheck to verify pass**

Run: `pnpm --filter @cenvy/telegram-bot test && pnpm --filter @cenvy/telegram-bot exec tsc --noEmit`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/telegram-bot/src/scheduler.ts packages/telegram-bot/src/index.ts packages/telegram-bot/test/scheduler.test.ts
git commit -m "feat(telegram-bot): add idempotent billing scheduler and subrequest-bounded outbox drainer"
```
