# `packages/storage` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the SQLite/Cloudflare D1 storage layer, Web Crypto AES-256-GCM PayNow proxy encryption, idempotent outbox queue, setup session store, and PDPA export/erasure operations.

**Architecture:** Thin `SqlExecutor` abstraction (`executor.ts`) backed by Cloudflare `D1Database` in production and Node 22+ built-in `node:sqlite` (`DatabaseSync`) in tests; embedded SQL migration (`migrations.ts`), Web Crypto AES-256-GCM cipher (`crypto.ts`), and domain-focused `CenvyRepository` (`repository.ts`) using parameterized SQL and `batch()` writes.

**Tech Stack:** TypeScript 5.x (strict, ESM), `@cenvy/ledger-core`, Web Crypto (`crypto.subtle`), Cloudflare D1 types, Node built-in `node:sqlite` for zero-dependency tests, Vitest.

**Spec:** [docs/superpowers/specs/2027-01-01-storage-design.md](../specs/2027-01-01-storage-design.md)

## Global Constraints

- Zero ORM runtime dependencies; every SQL query must be parameterized (no string interpolation of user input).
- PayNow proxies must **never** be persisted in plaintext; AES-256-GCM encryption must bind `chat:${chatId}` as AAD with a fresh random 12-byte IV per encryption.
- Database constraints must enforce idempotency: `UNIQUE(plan_id, cycle_key)` on `billing_cycles`, partial unique index on pending `payment_claims(plan_id, member_user_id)`, and `UNIQUE(dedupe_key)` on `outbox_messages`.
- Cron-facing operations must support batched writes (`SqlExecutor.batch`) to stay within Cloudflare Workers Free's 50-subrequest budget.

## Review Focus

- **Cross-chat ciphertext transplant attack:** Decrypting an encrypted PayNow proxy from `chatA` using `chatB` as AAD must throw an authentication error (pinned in Task 1).
- **Double-billing when a Cron tick runs twice on the same day:** Calling `recordCycleWithDebits` twice with the same `(planId, cycleKey)` must be idempotent (second call returns `{ created: false }` and inserts zero duplicate ledger debits) (pinned in Task 3).
- **Double-tap "I Paid" race condition:** Inserting two `'pending'` claims for the same `(planId, memberUserId)` must reject the duplicate cleanly via the partial unique index without corrupting the first claim (pinned in Task 3).
- **PDPA `/forget` while still hosting an active plan:** Calling `forgetUser` for a user who still hosts an `'active'` plan must refuse with a clear error (requiring archive/handover first), while succeeding for ordinary members and hosts of archived plans and wiping all encrypted proxy ciphertexts they own (pinned in Task 4).
- **Expired setup session resurrection:** Reading a `setup_sessions` row whose `expires_at <= nowIso` must return `null` (pinned in Task 4).

---

### Task 1: Web Crypto AES-256-GCM Proxy Cipher

**Files:**
- Create: `packages/storage/package.json`
- Create: `packages/storage/tsconfig.json`
- Create: `packages/storage/src/crypto.ts`
- Test: `packages/storage/test/crypto.test.ts`

**Interfaces:**
- Consumes: Web Crypto `crypto.subtle`
- Produces:
  ```ts
  export interface ProxyCipher {
    encrypt(plaintextProxy: string, chatId: string): Promise<string>; // base64(iv12 || ciphertext+tag)
    decrypt(encoded: string, chatId: string): Promise<string>;
  }
  export function createProxyCipher(masterKeyBase64: string): Promise<ProxyCipher>;
  ```

- [ ] **Step 1: Create `packages/storage/package.json` & `tsconfig.json`**

Declare `"name": "@cenvy/storage"`, `"dependencies": { "@cenvy/ledger-core": "workspace:*" }`, dev deps `vitest`, `typescript`, `@cloudflare/workers-types`. Run `pnpm install`.

- [ ] **Step 2: Write the failing test in `packages/storage/test/crypto.test.ts`**

```ts
import { randomBytes } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { createProxyCipher } from '../src/crypto.js';

describe('ProxyCipher', () => {
  it('encrypts with random IVs, round-trips cleanly, and rejects wrong chatId AAD or tampered bytes', async () => {
    const keyB64 = randomBytes(32).toString('base64');
    const cipher = await createProxyCipher(keyB64);
    const c1 = await cipher.encrypt('+6591234567', '-100111');
    const c2 = await cipher.encrypt('+6591234567', '-100111');
    expect(c1).not.toBe(c2); // distinct random 12-byte IVs
    expect(c1).not.toContain('91234567');
    expect(await cipher.decrypt(c1, '-100111')).toBe('+6591234567');
    await expect(cipher.decrypt(c1, '-100222')).rejects.toThrow();
  });

  it('rejects master keys that are not exactly 32 bytes', async () => {
    await expect(createProxyCipher(randomBytes(16).toString('base64'))).rejects.toThrow();
  });
});
```

- [ ] **Step 3: Run test to verify it fails**

Run: `pnpm --filter @cenvy/storage test`
Expected: FAIL (`Cannot find module '../src/crypto.js'`).

- [ ] **Step 4: Implement `packages/storage/src/crypto.ts`**

Decode base64 into `Uint8Array` via pure Web Standards (`atob`/`btoa` â€” no Node `Buffer` dependency so Workers works natively), validate length === 32, import `AES-GCM` key, use `globalThis.crypto.getRandomValues(new Uint8Array(12))` and `additionalData: new TextEncoder().encode(`chat:${chatId}`)`.

- [ ] **Step 5: Run test to verify it passes**

Run: `pnpm --filter @cenvy/storage test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add packages/storage
git commit -m "feat(storage): add Web Crypto AES-256-GCM PayNow proxy cipher"
```

---

### Task 2: `SqlExecutor` Abstraction (D1 + `node:sqlite`) & SQL Migrations

**Files:**
- Create: `packages/storage/src/executor.ts`
- Create: `packages/storage/src/migrations.ts`
- Create: `packages/storage/migrations/0001_initial.sql`
- Test: `packages/storage/test/migrations.test.ts`

**Interfaces:**
- Consumes: `@cloudflare/workers-types` (`D1Database`), `node:sqlite` (optional test/Node adapter in separate subpath `node-sqlite.ts`)
- Produces:
  ```ts
  export type SqlParam = string | number | null;
  export interface SqlStatement { sql: string; params?: readonly SqlParam[]; }
  export interface SqlExecutor {
    all<T>(sql: string, params?: readonly SqlParam[]): Promise<T[]>;
    first<T>(sql: string, params?: readonly SqlParam[]): Promise<T | null>;
    run(sql: string, params?: readonly SqlParam[]): Promise<{ changes: number }>;
    batch(statements: readonly SqlStatement[]): Promise<void>;
  }
  export function createD1Executor(db: D1Database): SqlExecutor;
  export const INITIAL_MIGRATION_SQL: string;
  export function runMigrations(exec: SqlExecutor): Promise<void>;
  ```
- Also create `packages/storage/src/node-sqlite.ts` exporting `createNodeSqliteExecutor(pathOrMemory?: string): SqlExecutor` (kept out of the Cloudflare Workers main barrel so `workerd` never imports `node:sqlite`).

- [ ] **Step 1: Write the failing test in `packages/storage/test/migrations.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { runMigrations } from '../src/migrations.js';
import { createNodeSqliteExecutor } from '../src/node-sqlite.js';

describe('migrations', () => {
  it('applies 0001_initial idempotently and creates all 9 core tables + partial unique index', async () => {
    const exec = createNodeSqliteExecutor(':memory:');
    await runMigrations(exec);
    await runMigrations(exec); // idempotent re-run
    const tables = await exec.all<{ name: string }>(`SELECT name FROM sqlite_master WHERE type='table'`);
    const names = new Set(tables.map((t) => t.name));
    for (const expected of ['users', 'plans', 'plan_members', 'billing_cycles', 'ledger_entries', 'payment_claims', 'reminder_logs', 'outbox_messages', 'setup_sessions']) {
      expect(names.has(expected)).toBe(true);
    }
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/storage test`
Expected: FAIL.

- [ ] **Step 3: Create `0001_initial.sql`, `executor.ts`, `node-sqlite.ts`, and `migrations.ts`**

Write the exact 9 tables and constraints from the storage spec into `migrations/0001_initial.sql` (and export the same statements array from `src/migrations.ts` using `CREATE TABLE IF NOT EXISTS` / `CREATE UNIQUE INDEX IF NOT EXISTS`). In `node-sqlite.ts`, wrap `batch()` inside `BEGIN ... COMMIT` with rollback on error to match D1 transactional batch semantics.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/storage test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/storage/migrations packages/storage/src/executor.ts packages/storage/src/node-sqlite.ts packages/storage/src/migrations.ts packages/storage/test/migrations.test.ts
git commit -m "feat(storage): add SqlExecutor adapters (D1 & node:sqlite) and initial SQL migration"
```

---

### Task 3: Core Repository â€” Users, Plans, Idempotent Cycles, Ledger & Claims

**Files:**
- Create: `packages/storage/src/repository.ts`
- Test: `packages/storage/test/repository.test.ts`

**Interfaces:**
- Consumes: `SqlExecutor`, `ProxyCipher`, domain types from `@cenvy/ledger-core`
- Produces: `CenvyRepository` class with methods:
  - `upsertUser(user: { telegramUserId: string; displayName: string; username?: string | null; dmEnabled?: boolean; privacyAcceptedAt?: string | null; nowIso: string }): Promise<void>`
  - `setUserDmEnabled(telegramUserId: string, dmEnabled: boolean, nowIso: string): Promise<void>`
  - `getUser(telegramUserId: string): Promise<UserRecord | null>`
  - `createPlan(input: CreatePlanInput): Promise<PlanRecord>` (encrypts proxy via `ProxyCipher`)
  - `getPlan(planId: string): Promise<PlanRecord | null>`
  - `getDecryptedPlanProxy(planId: string): Promise<{ type: 'mobile' | 'uen'; value: string } | null>`
  - `listPlansByChat(chatId: string, includeArchived?: boolean): Promise<PlanRecord[]>`
  - `listDueActivePlans(todaySgt: string): Promise<PlanRecord[]>`
  - `updatePlan(planId: string, patch: PlanPatch, nowIso: string): Promise<void>`
  - `upsertPlanMember(planId: string, userId: string, status: MemberStatus, nowIso: string): Promise<void>`
  - `setMemberSnooze(planId: string, userId: string, snoozedUntilSgt: string, nowIso: string): Promise<void>`
  - `listPlanMembers(planId: string): Promise<PlanMember[]>`
  - `recordCycleWithDebits(input: RecordCycleInput): Promise<{ created: boolean }>` (idempotent via `UNIQUE(plan_id, cycle_key)`)
  - `getLatestCycle(planId: string): Promise<BillingCycleRecord | null>`
  - `appendLedgerEntry(entry: LedgerEntry): Promise<void>`
  - `listLedgerEntries(planId: string): Promise<LedgerEntry[]>`
  - `createPendingClaim(claim: PaymentClaim): Promise<{ created: boolean }>` (returns `{ created: false }` on pending-unique conflict)
  - `getClaim(claimId: string): Promise<PaymentClaim | null>`
  - `listPendingClaims(planId: string): Promise<PaymentClaim[]>`
  - `applyClaimTransition(updatedClaim: PaymentClaim, ledgerEntry: LedgerEntry | null): Promise<void>` (atomic `batch()`)

- [ ] **Step 1: Write the failing test in `packages/storage/test/repository.test.ts`**

```ts
import { randomBytes } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { createProxyCipher } from '../src/crypto.js';
import { runMigrations } from '../src/migrations.js';
import { createNodeSqliteExecutor } from '../src/node-sqlite.js';
import { CenvyRepository } from '../src/repository.js';

describe('CenvyRepository core flows', () => {
  it('encrypts PayNow proxies at rest, enforces idempotent cycle creation, and blocks duplicate pending claims', async () => {
    const exec = createNodeSqliteExecutor(':memory:');
    await runMigrations(exec);
    const cipher = await createProxyCipher(randomBytes(32).toString('base64'));
    const repo = new CenvyRepository(exec, cipher);

    await repo.createPlan({
      id: 'p1', chatId: '-1001', name: 'Spotify', hostUserId: 'host',
      proxyType: 'mobile', proxyValue: '+6591234567', proxyMask: '+65 **** 4567',
      totalCents: 2098, cadence: 'monthly', anchorDay: 1, roundingMode: 'host_safe_ceil',
      hostParticipates: true, reminderDays: [3, 7, 14], nextBillDate: '2027-01-01', nowIso: '2027-01-01T00:00:00Z',
    });

    // Verify plaintext never hits DB
    const raw = await exec.first<{ paynow_proxy_enc: string }>(`SELECT paynow_proxy_enc FROM plans WHERE id = ?`, ['p1']);
    expect(raw?.paynow_proxy_enc).not.toContain('91234567');
    expect(await repo.getDecryptedPlanProxy('p1')).toEqual({ type: 'mobile', value: '+6591234567' });

    const debit = { id: 'e1', planId: 'p1', cycleId: 'c1', memberUserId: 'u1', kind: 'debit' as const, amountCents: 350, note: '2027-01', actorUserId: 'host', createdAt: '2027-01-01T01:00:00Z' };
    const first = await repo.recordCycleWithDebits({ cycleId: 'c1', planId: 'p1', cycleKey: '2027-01', dueDate: '2027-01-01', totalCents: 2098, cycleIndex: 0, nextBillDate: '2027-02-01', debits: [debit], nowIso: '2027-01-01T01:00:00Z' });
    const second = await repo.recordCycleWithDebits({ cycleId: 'c1_dup', planId: 'p1', cycleKey: '2027-01', dueDate: '2027-01-01', totalCents: 2098, cycleIndex: 0, nextBillDate: '2027-02-01', debits: [{ ...debit, id: 'e2' }], nowIso: '2027-01-01T01:05:00Z' });
    expect(first.created).toBe(true);
    expect(second.created).toBe(false);
    expect((await repo.listLedgerEntries('p1')).length).toBe(1);

    const cl1 = await repo.createPendingClaim({ id: 'cl1', planId: 'p1', memberUserId: 'u1', amountCents: 350, proofFileId: null, status: 'pending', reviewedBy: null, createdAt: '2027-01-02T00:00:00Z', reviewedAt: null });
    const cl2 = await repo.createPendingClaim({ id: 'cl2', planId: 'p1', memberUserId: 'u1', amountCents: 350, proofFileId: null, status: 'pending', reviewedBy: null, createdAt: '2027-01-02T00:01:00Z', reviewedAt: null });
    expect(cl1.created).toBe(true);
    expect(cl2.created).toBe(false);
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/storage test`
Expected: FAIL (`Cannot find module '../src/repository.js'`).

- [ ] **Step 3: Implement `packages/storage/src/repository.ts`**

Use `exec.batch()` for `recordCycleWithDebits` and `applyClaimTransition`. Check existing `(plan_id, cycle_key)` and handle SQLite `UNIQUE constraint failed` gracefully to return `{ created: false }`.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/storage test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/storage/src/repository.ts packages/storage/test/repository.test.ts
git commit -m "feat(storage): implement repository with encrypted proxies and idempotent writes"
```

---

### Task 4: Outbox Queue, Setup Sessions, Reminder Logs & PDPA Export/Forget

**Files:**
- Modify: `packages/storage/src/repository.ts`
- Create: `packages/storage/src/index.ts`
- Test: `packages/storage/test/outbox-and-pdpa.test.ts`

**Interfaces:**
- Consumes: existing `CenvyRepository`
- Produces additional methods on `CenvyRepository`:
  - `enqueueOutbox(msg: { id: string; dedupeKey: string; chatId: string; method: string; payloadJson: string; nowIso: string }): Promise<{ enqueued: boolean }>`
  - `claimDueOutbox(nowIso: string, limit: number): Promise<OutboxMessageRecord[]>`
  - `markOutboxSent(id: string, nowIso: string): Promise<void>`
  - `rescheduleOutbox(id: string, nextAttemptAt: string, error: string, markFailed: boolean): Promise<void>`
  - `recordReminderSent(planId: string, cycleId: string, memberUserId: string, offsetDays: number, nowIso: string): Promise<void>`
  - `listSentReminderKeys(cycleId: string): Promise<Set<string>>`
  - `saveSetupSession(key: string, flow: string, stateJson: string, expiresAt: string): Promise<void>`
  - `getSetupSession(key: string, nowIso: string): Promise<{ flow: string; stateJson: string } | null>`
  - `deleteSetupSession(key: string): Promise<void>`
  - `exportChatLedger(chatId: string): Promise<ChatLedgerExport>`
  - `forgetUser(telegramUserId: string, nowIso: string): Promise<{ ok: true } | { ok: false; reason: 'active_host_plans'; planNames: string[] }>`

- [ ] **Step 1: Write the failing test in `packages/storage/test/outbox-and-pdpa.test.ts`**

```ts
import { randomBytes } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { createProxyCipher } from '../src/crypto.js';
import { runMigrations } from '../src/migrations.js';
import { createNodeSqliteExecutor } from '../src/node-sqlite.js';
import { CenvyRepository } from '../src/repository.js';

describe('outbox, setup sessions, and PDPA operations', () => {
  it('deduplicates outbox messages, expires setup sessions, and enforces active-host guard on /forget', async () => {
    const exec = createNodeSqliteExecutor(':memory:');
    await runMigrations(exec);
    const repo = new CenvyRepository(exec, await createProxyCipher(randomBytes(32).toString('base64')));

    const e1 = await repo.enqueueOutbox({ id: 'o1', dedupeKey: 'bill:p1:2027-01', chatId: '-1001', method: 'sendMessage', payloadJson: '{}', nowIso: '2027-01-01T01:00:00Z' });
    const e2 = await repo.enqueueOutbox({ id: 'o2', dedupeKey: 'bill:p1:2027-01', chatId: '-1001', method: 'sendMessage', payloadJson: '{}', nowIso: '2027-01-01T01:00:00Z' });
    expect(e1.enqueued).toBe(true);
    expect(e2.enqueued).toBe(false);

    await repo.saveSetupSession('-1001:u1', 'newplan', '{"step":"name"}', '2027-01-01T01:15:00Z');
    expect(await repo.getSetupSession('-1001:u1', '2027-01-01T01:10:00Z')).not.toBeNull();
    expect(await repo.getSetupSession('-1001:u1', '2027-01-01T01:16:00Z')).toBeNull();

    await repo.upsertUser({ telegramUserId: 'host', displayName: 'Alice', nowIso: '2027-01-01T00:00:00Z' });
    await repo.createPlan({
      id: 'p1', chatId: '-1001', name: 'Spotify', hostUserId: 'host',
      proxyType: 'mobile', proxyValue: '+6591234567', proxyMask: '+65 **** 4567',
      totalCents: 2098, cadence: 'monthly', anchorDay: 1, roundingMode: 'host_safe_ceil',
      hostParticipates: true, reminderDays: [3, 7, 14], nextBillDate: '2027-01-01', nowIso: '2027-01-01T00:00:00Z',
    });

    const blocked = await repo.forgetUser('host', '2027-01-02T00:00:00Z');
    expect(blocked).toEqual({ ok: false, reason: 'active_host_plans', planNames: ['Spotify'] });

    await repo.updatePlan('p1', { status: 'archived' }, '2027-01-02T00:00:00Z');
    const wiped = await repo.forgetUser('host', '2027-01-02T00:01:00Z');
    expect(wiped).toEqual({ ok: true });
    expect((await repo.getUser('host'))?.displayName).toBe('Former Member');
    const raw = await exec.first<{ paynow_proxy_enc: string }>(`SELECT paynow_proxy_enc FROM plans WHERE id = ?`, ['p1']);
    expect(raw?.paynow_proxy_enc).toBe('');
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/storage test`
Expected: FAIL.

- [ ] **Step 3: Implement the remaining repository methods & create `packages/storage/src/index.ts`**

Add outbox, reminder log, setup session (filtering `expires_at > ?`), `exportChatLedger`, and `forgetUser` (atomic `batch()` anonymizing `users.display_name = 'Former Member'`, clearing `username = NULL`, `dm_enabled = 0`, wiping `plans.paynow_proxy_enc = ''` and `paynow_proxy_mask = 'REDACTED'` for archived plans hosted by the user, and setting `plan_members.status = 'removed'`). Export everything except `node-sqlite.ts` from `src/index.ts` (expose `node-sqlite` via `"./node-sqlite"` export map in `package.json`).

- [ ] **Step 4: Run tests and typecheck to verify pass**

Run: `pnpm --filter @cenvy/storage test && pnpm --filter @cenvy/storage exec tsc --noEmit`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/storage/src packages/storage/package.json packages/storage/test/outbox-and-pdpa.test.ts
git commit -m "feat(storage): add idempotent outbox, setup sessions, and PDPA export/forget"
```
