# `apps/worker` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Wire all four library sub-projects into a $0/month Cloudflare Workers + D1 + 15-minute Cron Trigger deployment runtime, a portable Node.js self-host/local server adapter, and a real-bank PayNow QR test-vector generator script.

**Architecture:** Thin runtime shell under `apps/worker/src/`: `security.ts` (constant-time webhook secret verifier), `worker.ts` (Cloudflare Workers `fetch` + `scheduled` handler wiring `D1Database` â†’ `CenvyRepository` â†’ `handleTelegramUpdate` / `runScheduledTick`), `node-server.ts` (portable Node HTTP + `node:sqlite` + interval runner with zero Cloudflare lock-in), `wrangler.toml` (Workers Free config with 1 Cron Trigger `*/15 * * * *`), and `scripts/generate-test-qrs.ts` for real DBS/OCBC/UOB/PayLah! device verification.

**Tech Stack:** TypeScript 5.x (strict, ESM), `@cenvy/paynow-qr`, `@cenvy/ledger-core`, `@cenvy/storage`, `@cenvy/telegram-bot`, Cloudflare Workers + D1 (`wrangler`), Node 22+ `node:http` & `node:sqlite`, Vitest.

**Spec:** [docs/superpowers/specs/2027-01-01-worker-runtime-design.md](../specs/2027-01-01-worker-runtime-design.md)

## Global Constraints

- Runs 100% on **Cloudflare Workers Free + D1 Free + 1 Cron Trigger** (`*/15 * * * *`); **no** Durable Objects, Queues, or Workflows in `wrangler.toml`.
- `POST /webhook` must verify `X-Telegram-Bot-Api-Secret-Token` in constant time and return `401` on missing/invalid token.
- Secrets (`TELEGRAM_BOT_TOKEN`, `TELEGRAM_WEBHOOK_SECRET`, `PROXY_ENCRYPTION_KEY_B64`) are never committed to `wrangler.toml` or logged.
- `CRON_BATCH_LIMIT` is clamped to `1..25` (default `20`) so every Cron tick stays safely below Workers Free's 50-subrequest limit.
- Zero GPL/AGPL dependencies across the entire monorepo.

## Review Focus

- **Webhook secret timing attack or missing header:** Missing, empty, shorter, or mismatched `X-Telegram-Bot-Api-Secret-Token` headers must return `401` using constant-time comparison and never invoke the update router (pinned in Task 1).
- **Malformed JSON body sent to `POST /webhook`:** Invalid JSON or non-object payload must return `400` cleanly without throwing an unhandled 500 exception (pinned in Task 2).
- **D1 outage on `GET /health`:** If `SELECT 1` fails, `/health` must return `503` with `{ ok: false }` instead of crashing or falsely reporting `200` (pinned in Task 2).
- **Cloudflare Workers subrequest budget regression:** A full Cron tick processing 20 due outbox messages must execute `<= 35` total `fetch` + SQL operations, proven by a counting test double (pinned in Task 2).
- **Portable Node self-host parity:** The Node adapter must run migrations on startup and serve `GET /health` and `POST /webhook` identically to the Cloudflare Worker (pinned in Task 3).

---

### Task 1: App Scaffold, `wrangler.toml` & Constant-Time Webhook Secret Verifier

**Files:**
- Create: `apps/worker/package.json`
- Create: `apps/worker/tsconfig.json`
- Create: `apps/worker/wrangler.toml`
- Create: `apps/worker/.dev.vars.example`
- Create: `apps/worker/src/security.ts`
- Test: `apps/worker/test/security.test.ts`

**Interfaces:**
- Consumes: Web Standards `TextEncoder`
- Produces:
  ```ts
  export function constantTimeEqual(a: string, b: string): boolean;
  export function verifyWebhookSecret(request: Request, expectedSecret: string): boolean;
  ```

- [ ] **Step 1: Create `apps/worker/package.json`, `tsconfig.json`, `wrangler.toml`, and `.dev.vars.example`**

In `wrangler.toml`, configure `name = "cenvy-bot"`, `main = "src/worker.ts"`, `compatibility_date = "2026-12-01"`, `[[d1_databases]]` binding `DB` with `migrations_dir = "../../packages/storage/migrations"`, `[triggers] crons = ["*/15 * * * *"]`, and `[vars]` (`BOT_USERNAME = "your_bot"`, `CRON_BATCH_LIMIT = "20"`, `BILLING_HOUR_SGT = "9"`). No Durable Objects, Queues, or secrets in `wrangler.toml`. Install dev deps (`vitest`, `typescript`, `wrangler`, `@cloudflare/workers-types`) with `pnpm install`.

- [ ] **Step 2: Write the failing test in `apps/worker/test/security.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { constantTimeEqual, verifyWebhookSecret } from '../src/security.js';

describe('webhook secret verification', () => {
  it('accepts exact header match and rejects missing, empty, or mismatched secrets', () => {
    expect(constantTimeEqual('abc123', 'abc123')).toBe(true);
    expect(constantTimeEqual('abc123', 'abc124')).toBe(false);
    expect(constantTimeEqual('abc', 'abcd')).toBe(false);

    const okReq = new Request('https://bot.test/webhook', { method: 'POST', headers: { 'X-Telegram-Bot-Api-Secret-Token': 'secret-xyz' } });
    const badReq = new Request('https://bot.test/webhook', { method: 'POST', headers: { 'X-Telegram-Bot-Api-Secret-Token': 'wrong' } });
    const noHdr = new Request('https://bot.test/webhook', { method: 'POST' });

    expect(verifyWebhookSecret(okReq, 'secret-xyz')).toBe(true);
    expect(verifyWebhookSecret(badReq, 'secret-xyz')).toBe(false);
    expect(verifyWebhookSecret(noHdr, 'secret-xyz')).toBe(false);
    expect(verifyWebhookSecret(okReq, '')).toBe(false);
  });
});
```

- [ ] **Step 3: Run test to verify it fails**

Run: `pnpm --filter @cenvy/worker test`
Expected: FAIL.

- [ ] **Step 4: Implement `apps/worker/src/security.ts`**

Encode both strings to UTF-8 `Uint8Array`, iterate over `Math.max(a.length, b.length)` XORing bytes (mixing length difference `a.length ^ b.length` into the accumulator without early exit), and reject empty `expectedSecret`.

- [ ] **Step 5: Run test to verify it passes**

Run: `pnpm --filter @cenvy/worker test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add apps/worker
git commit -m "feat(worker): scaffold Cloudflare Workers Free app and constant-time secret check"
```

---

### Task 2: Cloudflare Worker Entrypoint (`POST /webhook`, `GET /health`, `scheduled`) & Subrequest Budget Proof

**Files:**
- Create: `apps/worker/src/worker.ts`
- Test: `apps/worker/test/worker.test.ts`

**Interfaces:**
- Consumes: `verifyWebhookSecret`, `createD1Executor`, `createProxyCipher`, `CenvyRepository`, `createTelegramHttpClient`, `handleTelegramUpdate`, `runScheduledTick`
- Produces:
  ```ts
  export interface WorkerEnv {
    DB: D1Database;
    TELEGRAM_BOT_TOKEN: string;
    TELEGRAM_WEBHOOK_SECRET: string;
    PROXY_ENCRYPTION_KEY_B64: string;
    BOT_USERNAME: string;
    CRON_BATCH_LIMIT?: string;
    BILLING_HOUR_SGT?: string;
  }
  export function createWorkerHandler(depsOverride?: {
    createExecutor?: (env: WorkerEnv) => SqlExecutor;
    fetchImpl?: typeof fetch;
    now?: () => Date;
  }): {
    fetch(request: Request, env: WorkerEnv): Promise<Response>;
    scheduled(controller: { scheduledTime: number }, env: WorkerEnv): Promise<void>;
  };
  export default createWorkerHandler();
  ```

- [ ] **Step 1: Write the failing test in `apps/worker/test/worker.test.ts`**

Using a counting wrapper around `createNodeSqliteExecutor(':memory:')` + counting mock `fetch`:
1. `GET /health` returns `200 { ok: true, service: 'cenvy', db: 'ok' }`, and returns `503 { ok: false }` when `exec.first` throws.
2. `POST /webhook` returns `401` on invalid secret, `400` on invalid JSON, and `200` on valid `/start` update (verifying user row is created in SQLite).
3. `scheduled()` tick with 15 due outbox rows completes with `totalSqlCalls + totalFetchCalls <= 35` (proving Cloudflare Workers Free 50-subrequest budget compliance!).

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/worker test`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/worker/src/worker.ts`**

Parse `CRON_BATCH_LIMIT` clamped to `1..25` (default `20`) and `BILLING_HOUR_SGT` clamped to `0..23` (default `9`). Never log raw request bodies containing PayNow proxies; return `404` for unknown routes and `405` for non-POST `/webhook`.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/worker test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add apps/worker/src/worker.ts apps/worker/test/worker.test.ts
git commit -m "feat(worker): implement Cloudflare Worker HTTP/Cron handler with subrequest budget tests"
```

---

### Task 3: Portable Node Self-Host Server Adapter & Bank Compatibility QR Test Generator

**Files:**
- Create: `apps/worker/src/node-server.ts`
- Create: `apps/worker/scripts/generate-test-qrs.ts`
- Test: `apps/worker/test/node-server.test.ts`

**Interfaces:**
- Consumes: `createWorkerHandler`, `createNodeSqliteExecutor`, `runMigrations`, `generatePayNowQrPng`, `parsePayNowProxy`
- Produces:
  ```ts
  export interface NodeServerConfig {
    port: number;
    dbPath: string;
    botToken: string;
    webhookSecret: string;
    proxyKeyB64: string;
    botUsername: string;
    cronIntervalMs?: number; // default 15 * 60 * 1000; 0 disables background timer
  }
  export function startNodeServer(config: NodeServerConfig): Promise<{ port: number; close: () => Promise<void> }>;
  ```

- [ ] **Step 1: Write the failing test in `apps/worker/test/node-server.test.ts`**

```ts
import { randomBytes } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { startNodeServer } from '../src/node-server.js';

describe('Node self-host server adapter', () => {
  it('runs migrations on startup, serves GET /health, and enforces webhook secret on POST /webhook', async () => {
    const srv = await startNodeServer({
      port: 0,
      dbPath: ':memory:',
      botToken: 'test:token',
      webhookSecret: 'local-secret',
      proxyKeyB64: randomBytes(32).toString('base64'),
      botUsername: 'test_bot',
      cronIntervalMs: 0,
    });
    try {
      const h = await fetch(`http://127.0.0.1:${srv.port}/health`);
      expect(h.status).toBe(200);
      const unauth = await fetch(`http://127.0.0.1:${srv.port}/webhook`, { method: 'POST', body: '{}' });
      expect(unauth.status).toBe(401);
    } finally {
      await srv.close();
    }
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/worker test`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/worker/src/node-server.ts` and `apps/worker/scripts/generate-test-qrs.ts`**

In `node-server.ts`, wrap `node:http` requests into Web Standard `Request` objects and delegate directly to `createWorkerHandler`, ensuring 100% behavioral parity between Cloudflare Workers and Docker/VPS self-hosting.
In `scripts/generate-test-qrs.ts`, read a CLI mobile number (`--mobile +65...`) and write 4 PNG files into `./tmp-test-qrs/` (`01-fixed-with-ref-and-expiry.png`, `02-fixed-with-ref-no-expiry.png`, `03-fixed-no-ref.png`, `04-editable-static.png`) with a printed checklist for manual testing on DBS digibank, DBS PayLah!, OCBC Digital, and UOB TMRW.

- [ ] **Step 4: Run full monorepo test suite & typecheck**

Run: `pnpm -r test && pnpm -r exec tsc --noEmit`
Expected: PASS across all 5 sub-projects (`paynow-qr`, `ledger-core`, `storage`, `telegram-bot`, `worker`) with zero TypeScript errors.

- [ ] **Step 5: Commit**

```bash
git add apps/worker/src/node-server.ts apps/worker/scripts/generate-test-qrs.ts apps/worker/test/node-server.test.ts
git commit -m "feat(worker): add portable Node self-host adapter and real-bank PayNow QR test script"
```
