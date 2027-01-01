# `packages/ledger-core` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the zero-I/O TypeScript domain engine handling Asia/Singapore civil dates, integer-cent split rounding (recurring & one-off), append-only member ledgers with pay-ahead credit and arrears carry-over, 2-step payment claim transitions, and polite escalating reminder evaluation.

**Architecture:** Five focused modules under `packages/ledger-core/src/`: `types.ts` (all canonical domain types shared across the repo), `calendar.ts` (SGT civil date & `anchorDay` clamping), `splitting.ts` (recurring + one-off cent math), `ledger.ts` (balance summation, cycle debits, claim state transitions), and `reminders.ts` (deterministic escalation evaluator), exported from `index.ts`.

**Tech Stack:** TypeScript 5.x (strict, ESM, ES2022), Vitest. Zero runtime dependencies.

**Spec:** [docs/superpowers/specs/2027-01-01-ledger-core-design.md](../specs/2027-01-01-ledger-core-design.md)

## Global Constraints

- Zero runtime dependencies; zero I/O; zero wall-clock `Date.now()` inside domain functions (callers always pass explicit `todaySgt` / `nowIso`).
- All money amounts are safe integers in SGD cents (`Number.isSafeInteger`).
- All dates are explicit `YYYY-MM-DD` civil dates in `Asia/Singapore` (UTC+8).
- Historical billing cycles are immutable; plan rate/member changes apply only to newly generated cycles.

## Review Focus

- **Leap-year & 31st-of-month clamping drift:** A plan anchored to `anchorDay = 31` starting `2027-01-31` must bill `2027-02-28`, snap *back* to `2027-03-31`, and hit `2028-02-29` on a leap year â€” never permanently drifting to the 28th (pinned in Task 1).
- **Zero billable members (all non-host members paused/removed):** Cycle generation when no non-host members are active must emit 0 debits cleanly instead of dividing by zero (`Infinity`/`NaN`) (pinned in Task 2).
- **Pay-ahead credit absorbing multiple future cycles:** A member who prepaid S$21.00 (`-2100` balance) on a S$3.50/mo plan must show `balanceCents < 0` and receive **zero** reminders for the next 6 cycles until credit is exhausted (pinned in Task 3 & Task 4).
- **Non-host attempting to confirm their own payment claim:** `transitionClaim(..., 'confirm', memberId, hostId)` must reject with an authorization error so friends cannot self-confirm (pinned in Task 3).
- **Reminder spam while waiting on host confirmation:** If a member tapped "I Paid" (`status === 'pending'`), `evaluateReminders` must skip them even past Day +7/+14 so the bot never nags a friend who already paid (pinned in Task 4).

---

### Task 1: Domain Types & `Asia/Singapore` Civil Calendar Math

**Files:**
- Create: `packages/ledger-core/package.json`
- Create: `packages/ledger-core/tsconfig.json`
- Create: `packages/ledger-core/src/types.ts`
- Create: `packages/ledger-core/src/calendar.ts`
- Test: `packages/ledger-core/test/calendar.test.ts`

**Interfaces:**
- Consumes: none
- Produces:
  ```ts
  export type Cadence = 'monthly' | 'quarterly' | 'semiannual' | 'yearly';
  export type RoundingMode = 'host_safe_ceil' | 'fair_rotation';
  export type MemberStatus = 'active' | 'paused' | 'removed';
  export type PlanStatus = 'active' | 'paused' | 'archived';
  export type LedgerEntryKind = 'debit' | 'payment_confirmed' | 'credit_prepay' | 'adjustment' | 'one_off_debit';
  export type ClaimStatus = 'pending' | 'confirmed' | 'rejected' | 'cancelled';
  export type ReminderTone = 'gentle' | 'firm' | 'final';

  export interface Plan {
    readonly id: string;
    readonly chatId: string;
    readonly name: string;
    readonly hostUserId: string;
    readonly totalCents: number;
    readonly cadence: Cadence;
    readonly anchorDay: number; // 1..31
    readonly roundingMode: RoundingMode;
    readonly hostParticipates: boolean;
    readonly reminderDays: readonly number[];
    readonly nextBillDate: string; // YYYY-MM-DD SGT
    readonly cycleCount: number;
    readonly status: PlanStatus;
  }
  export interface PlanMember {
    readonly planId: string;
    readonly userId: string;
    readonly status: MemberStatus;
    readonly snoozedUntilSgt: string | null;
  }
  export interface LedgerEntry {
    readonly id: string;
    readonly planId: string;
    readonly cycleId: string | null;
    readonly memberUserId: string;
    readonly kind: LedgerEntryKind;
    readonly amountCents: number; // >0 for debit/payment/credit; signed for adjustment
    readonly note: string | null;
    readonly actorUserId: string;
    readonly createdAt: string;
  }
  export interface PaymentClaim {
    readonly id: string;
    readonly planId: string;
    readonly memberUserId: string;
    readonly amountCents: number;
    readonly proofFileId: string | null;
    readonly status: ClaimStatus;
    readonly reviewedBy: string | null;
    readonly createdAt: string;
    readonly reviewedAt: string | null;
  }

  export function daysInMonth(year: number, month: number): number;
  export function parseCivilDate(dateStr: string): { year: number; month: number; day: number };
  export function formatCivilDate(year: number, month: number, day: number): string;
  export function toSgtCivilDate(utcDate: Date): string;
  export function toSgtHour(utcDate: Date): number;
  export function addCivilDays(dateStr: string, days: number): string;
  export function diffCivilDays(fromDate: string, toDate: string): number;
  export function cycleKeyFromDate(dateStr: string): string; // 'YYYY-MM'
  export function advanceCycleDate(anchorDay: number, currentDateStr: string, cadence: Cadence): string;
  ```

- [ ] **Step 1: Create `packages/ledger-core/package.json` & `tsconfig.json`**

Set `"name": "@cenvy/ledger-core"`, `"dependencies": {}`, `"devDependencies": { "vitest": "^3.0.0", "typescript": "^5.7.0" }`, extending `../../tsconfig.base.json`.

- [ ] **Step 2: Write the failing test in `packages/ledger-core/test/calendar.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { addCivilDays, advanceCycleDate, diffCivilDays, parseCivilDate, toSgtCivilDate, toSgtHour } from '../src/calendar.js';

describe('calendar', () => {
  it('clamps anchorDay 31 on Feb and snaps back on March, including leap years', () => {
    expect(advanceCycleDate(31, '2027-01-31', 'monthly')).toBe('2027-02-28');
    expect(advanceCycleDate(31, '2027-02-28', 'monthly')).toBe('2027-03-31');
    expect(advanceCycleDate(31, '2028-01-31', 'monthly')).toBe('2028-02-29');
    expect(advanceCycleDate(31, '2027-01-31', 'quarterly')).toBe('2027-04-30');
    expect(advanceCycleDate(29, '2028-02-29', 'yearly')).toBe('2029-02-28');
  });

  it('converts UTC instants near midnight to Asia/Singapore (UTC+8) civil date and hour', () => {
    expect(toSgtCivilDate(new Date('2027-01-01T16:30:00Z'))).toBe('2027-01-02');
    expect(toSgtHour(new Date('2027-01-01T01:05:00Z'))).toBe(9);
  });

  it('computes exact civil day differences and additions, rejecting impossible dates', () => {
    expect(diffCivilDays('2027-01-31', '2027-02-03')).toBe(3);
    expect(addCivilDays('2027-01-30', 2)).toBe('2027-02-01');
    expect(() => parseCivilDate('2027-02-29')).toThrow();
  });
});
```

- [ ] **Step 3: Run test to verify it fails**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: FAIL (`Cannot find module '../src/calendar.js'`).

- [ ] **Step 4: Implement `packages/ledger-core/src/types.ts` and `packages/ledger-core/src/calendar.ts`**

Use fixed UTC+8 offset (`8 * 3600 * 1000` ms â€” Singapore observes no DST since 1982) for `toSgtCivilDate`/`toSgtHour`, and `Date.UTC(y, m - 1, d)` strictly for integer day arithmetic.

- [ ] **Step 5: Run test to verify it passes**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add packages/ledger-core
git commit -m "feat(ledger-core): add domain types and SGT civil calendar math"
```

---

### Task 2: Integer-Cent Split Engine (Recurring & One-Off Extension Seam)

**Files:**
- Create: `packages/ledger-core/src/splitting.ts`
- Test: `packages/ledger-core/test/splitting.test.ts`

**Interfaces:**
- Consumes: `RoundingMode` from `./types.js`
- Produces:
  ```ts
  export interface CycleSplitInput {
    totalCents: number;
    billableMemberIds: readonly string[]; // non-host active members
    hostParticipates: boolean;
    roundingMode: RoundingMode;
    cycleIndex: number; // 0-based, drives fair_rotation
  }
  export interface CycleSplitResult {
    readonly shares: ReadonlyMap<string, number>; // memberId -> integer cents
    readonly hostShareCents: number;
    readonly overCollectionCents: number; // >= 0 (0 in fair_rotation)
  }
  export function computeCycleShares(input: CycleSplitInput): CycleSplitResult;

  export interface OneOffSplitInput {
    totalCents: number;
    payerUserId: string;
    participants: readonly { userId: string; exactCents?: number }[]; // all equal if exactCents omitted
  }
  export function computeOneOffSplit(input: OneOffSplitInput): ReadonlyMap<string, number>;
  ```

- [ ] **Step 1: Write the failing test in `packages/ledger-core/test/splitting.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { computeCycleShares, computeOneOffSplit } from '../src/splitting.js';

describe('computeCycleShares', () => {
  it('rounds up per member in host_safe_ceil and reports exact over-collection', () => {
    // Spotify Family SG S$20.98 / 6 seats = 349.666... -> 350 cents each
    const res = computeCycleShares({
      totalCents: 2098,
      billableMemberIds: ['u5', 'u1', 'u3', 'u2', 'u4'],
      hostParticipates: true,
      roundingMode: 'host_safe_ceil',
      cycleIndex: 0,
    });
    expect(res.shares.size).toBe(5);
    for (const v of res.shares.values()) expect(v).toBe(350);
    expect(res.overCollectionCents).toBe(2); // 350*6 - 2098 = 2 cents
  });

  it('preserves exact total and rotates extra cents across cycles in fair_rotation', () => {
    // 1000 cents / 3 seats (host + a + b) = 333 base + 1 remainder
    const c0 = computeCycleShares({ totalCents: 1000, billableMemberIds: ['b', 'a'], hostParticipates: true, roundingMode: 'fair_rotation', cycleIndex: 0 });
    const c1 = computeCycleShares({ totalCents: 1000, billableMemberIds: ['b', 'a'], hostParticipates: true, roundingMode: 'fair_rotation', cycleIndex: 1 });
    expect(c0.overCollectionCents).toBe(0);
    expect((c0.shares.get('a') ?? 0) + (c0.shares.get('b') ?? 0) + c0.hostShareCents).toBe(1000);
    expect(c0.shares.get('a')).not.toBe(c1.shares.get('a'));
  });

  it('returns empty shares safely when no billable members are active', () => {
    const res = computeCycleShares({ totalCents: 2098, billableMemberIds: [], hostParticipates: true, roundingMode: 'host_safe_ceil', cycleIndex: 0 });
    expect(res.shares.size).toBe(0);
    expect(res.hostShareCents).toBe(2098);
  });
});

describe('computeOneOffSplit', () => {
  it('supports equal and exact custom one-off splits excluding the payer', () => {
    const eq = computeOneOffSplit({ totalCents: 1000, payerUserId: 'host', participants: [{ userId: 'host' }, { userId: 'a' }, { userId: 'b' }] });
    expect(eq.get('a')).toBe(334);
    expect(eq.get('b')).toBe(334);
    expect(eq.has('host')).toBe(false);
    expect(() => computeOneOffSplit({ totalCents: 1000, payerUserId: 'host', participants: [{ userId: 'a', exactCents: 1200 }] })).toThrow();
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: FAIL (`Cannot find module '../src/splitting.js'`).

- [ ] **Step 3: Implement `computeCycleShares` and `computeOneOffSplit` in `packages/ledger-core/src/splitting.ts`**

Validate integer cents (`totalCents > 0`), deduplicate & lexicographically sort `billableMemberIds`, handle `billableMemberIds.length === 0` safely. In `fair_rotation`, treat slots as `[...(hostParticipates ? ['__HOST__'] : []), ...sortedMembers]` and add `+1` cent to slots at indices `(cycleIndex + k) % slotCount` for `k = 0..remainder-1`.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/ledger-core/src/splitting.ts packages/ledger-core/test/splitting.test.ts
git commit -m "feat(ledger-core): implement integer-cent recurring and one-off split engine"
```

---

### Task 3: Append-Only Ledger Balances, Cycle Debits & Claim Transitions

**Files:**
- Create: `packages/ledger-core/src/ledger.ts`
- Test: `packages/ledger-core/test/ledger.test.ts`

**Interfaces:**
- Consumes: `Plan`, `PlanMember`, `LedgerEntry`, `PaymentClaim`, `computeCycleShares`
- Produces:
  ```ts
  export function computeMemberBalances(entries: readonly LedgerEntry[]): Map<string, number>;
  export function buildCycleDebits(params: {
    plan: Plan;
    members: readonly PlanMember[];
    cycleId: string;
    cycleKey: string;
    cycleIndex: number;
    createdAt: string;
    idFactory: (memberUserId: string) => string;
  }): LedgerEntry[];
  export function assertCanCreateClaim(existingClaims: readonly PaymentClaim[], memberUserId: string, amountCents: number): void;
  export function transitionClaim(params: {
    claim: PaymentClaim;
    action: 'confirm' | 'reject' | 'cancel';
    actorUserId: string;
    hostUserId: string;
    nowIso: string;
    ledgerEntryId: string;
  }): { updatedClaim: PaymentClaim; ledgerEntry: LedgerEntry | null };
  ```

- [ ] **Step 1: Write the failing test in `packages/ledger-core/test/ledger.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { assertCanCreateClaim, buildCycleDebits, computeMemberBalances, transitionClaim } from '../src/ledger.js';
import type { LedgerEntry, PaymentClaim, Plan } from '../src/types.js';

const basePlan: Plan = {
  id: 'p1', chatId: '-1001', name: 'Spotify', hostUserId: 'host', totalCents: 2098,
  cadence: 'monthly', anchorDay: 1, roundingMode: 'host_safe_ceil', hostParticipates: true,
  reminderDays: [3, 7, 14], nextBillDate: '2027-01-01', cycleCount: 0, status: 'active',
};

describe('ledger balances and credits', () => {
  it('nets debits against confirmed payments, prepayments, and signed adjustments', () => {
    const entries: LedgerEntry[] = [
      { id: '1', planId: 'p1', cycleId: null, memberUserId: 'a', kind: 'credit_prepay', amountCents: 2100, note: '6mo', actorUserId: 'host', createdAt: '2027-01-01T00:00:00Z' },
      { id: '2', planId: 'p1', cycleId: 'c1', memberUserId: 'a', kind: 'debit', amountCents: 350, note: '2027-01', actorUserId: 'host', createdAt: '2027-01-01T01:00:00Z' },
      { id: '3', planId: 'p1', cycleId: 'c1', memberUserId: 'b', kind: 'debit', amountCents: 350, note: '2027-01', actorUserId: 'host', createdAt: '2027-01-01T01:00:00Z' },
      { id: '4', planId: 'p1', cycleId: 'c2', memberUserId: 'b', kind: 'debit', amountCents: 350, note: '2027-02', actorUserId: 'host', createdAt: '2027-02-01T01:00:00Z' },
    ];
    const balances = computeMemberBalances(entries);
    expect(balances.get('a')).toBe(-1750); // still in credit
    expect(balances.get('b')).toBe(700);   // 2 months arrears
  });

  it('excludes paused/removed members and host when building cycle debits', () => {
    const debits = buildCycleDebits({
      plan: basePlan,
      members: [
        { planId: 'p1', userId: 'host', status: 'active', snoozedUntilSgt: null },
        { planId: 'p1', userId: 'a', status: 'active', snoozedUntilSgt: null },
        { planId: 'p1', userId: 'b', status: 'paused', snoozedUntilSgt: null },
      ],
      cycleId: 'c1', cycleKey: '2027-01', cycleIndex: 0, createdAt: '2027-01-01T01:00:00Z',
      idFactory: (u) => `e_${u}`,
    });
    expect(debits.map((d) => d.memberUserId)).toEqual(['a']);
    expect(debits[0]?.amountCents).toBe(1049); // 2098 / 2 (host + a)
  });
});

describe('claim transitions', () => {
  const pending: PaymentClaim = {
    id: 'cl1', planId: 'p1', memberUserId: 'a', amountCents: 350,
    proofFileId: null, status: 'pending', reviewedBy: null,
    createdAt: '2027-01-02T00:00:00Z', reviewedAt: null,
  };

  it('blocks duplicate pending claims and blocks non-host confirmation', () => {
    expect(() => assertCanCreateClaim([pending], 'a', 350)).toThrow();
    expect(() => transitionClaim({ claim: pending, action: 'confirm', actorUserId: 'a', hostUserId: 'host', nowIso: '2027-01-02T01:00:00Z', ledgerEntryId: 'le1' })).toThrow();
  });

  it('emits a payment_confirmed ledger entry on host confirm and none on reject/cancel', () => {
    const ok = transitionClaim({ claim: pending, action: 'confirm', actorUserId: 'host', hostUserId: 'host', nowIso: '2027-01-02T01:00:00Z', ledgerEntryId: 'le1' });
    expect(ok.updatedClaim.status).toBe('confirmed');
    expect(ok.ledgerEntry?.kind).toBe('payment_confirmed');
    expect(ok.ledgerEntry?.amountCents).toBe(350);

    const cancelled = transitionClaim({ claim: pending, action: 'cancel', actorUserId: 'a', hostUserId: 'host', nowIso: '2027-01-02T01:00:00Z', ledgerEntryId: 'le2' });
    expect(cancelled.updatedClaim.status).toBe('cancelled');
    expect(cancelled.ledgerEntry).toBeNull();
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: FAIL (`Cannot find module '../src/ledger.js'`).

- [ ] **Step 3: Implement `packages/ledger-core/src/ledger.ts`**

Sum `'debit'` and `'one_off_debit'` positively, `'payment_confirmed'` and `'credit_prepay'` negatively, and `'adjustment'` by its signed `amountCents`. Enforce `claim.status === 'pending'`, host-only `'confirm'`/`'reject'`, and member-or-host `'cancel'`.

- [ ] **Step 4: Run test to verify it passes**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add packages/ledger-core/src/ledger.ts packages/ledger-core/test/ledger.test.ts
git commit -m "feat(ledger-core): implement append-only balances, cycle debits, and claim transitions"
```

---

### Task 4: Polite Escalating Reminder Evaluator & Public Barrel

**Files:**
- Create: `packages/ledger-core/src/reminders.ts`
- Create: `packages/ledger-core/src/index.ts`
- Test: `packages/ledger-core/test/reminders.test.ts`

**Interfaces:**
- Consumes: `Plan`, `PlanMember`, `PaymentClaim`, `ReminderTone`, `diffCivilDays`
- Produces:
  ```ts
  export interface ReminderEvalInput {
    plan: Plan;
    latestCycle: { id: string; cycleKey: string; dueDate: string };
    members: readonly PlanMember[];
    balances: ReadonlyMap<string, number>;
    pendingClaims: readonly PaymentClaim[];
    sentOffsets: ReadonlySet<string>; // `${cycleId}:${memberUserId}:${offsetDays}`
    todaySgt: string; // YYYY-MM-DD
  }
  export interface ReminderAction {
    readonly planId: string;
    readonly cycleId: string;
    readonly memberUserId: string;
    readonly offsetDays: number;
    readonly tone: ReminderTone;
    readonly amountOwedCents: number;
  }
  export function evaluateReminders(input: ReminderEvalInput): ReminderAction[];
  ```

- [ ] **Step 1: Write the failing test in `packages/ledger-core/test/reminders.test.ts`**

```ts
import { describe, expect, it } from 'vitest';
import { evaluateReminders } from '../src/reminders.js';
import type { Plan } from '../src/types.js';

const plan: Plan = {
  id: 'p1', chatId: '-1001', name: 'Spotify', hostUserId: 'host', totalCents: 2098,
  cadence: 'monthly', anchorDay: 1, roundingMode: 'host_safe_ceil', hostParticipates: true,
  reminderDays: [3, 7, 14], nextBillDate: '2027-02-01', cycleCount: 1, status: 'active',
};

describe('evaluateReminders', () => {
  it('skips settled, credited, snoozed, pending-claim, and already-reminded members; escalates tone cleanly', () => {
    const actions = evaluateReminders({
      plan,
      latestCycle: { id: 'c1', cycleKey: '2027-01', dueDate: '2027-01-01' },
      members: [
        { planId: 'p1', userId: 'owes_d7', status: 'active', snoozedUntilSgt: null },
        { planId: 'p1', userId: 'in_credit', status: 'active', snoozedUntilSgt: null },
        { planId: 'p1', userId: 'pending_claim', status: 'active', snoozedUntilSgt: null },
        { planId: 'p1', userId: 'snoozed', status: 'active', snoozedUntilSgt: '2027-01-10' },
        { planId: 'p1', userId: 'removed_owes', status: 'removed', snoozedUntilSgt: null },
      ],
      balances: new Map([['owes_d7', 350], ['in_credit', -700], ['pending_claim', 350], ['snoozed', 350], ['removed_owes', 700]]),
      pendingClaims: [{ id: 'cl1', planId: 'p1', memberUserId: 'pending_claim', amountCents: 350, proofFileId: null, status: 'pending', reviewedBy: null, createdAt: '2027-01-02T00:00:00Z', reviewedAt: null }],
      sentOffsets: new Set(['c1:owes_d7:3']),
      todaySgt: '2027-01-08', // Day +7
    });
    expect(actions).toEqual([
      { planId: 'p1', cycleId: 'c1', memberUserId: 'owes_d7', offsetDays: 7, tone: 'firm', amountOwedCents: 350 },
      { planId: 'p1', cycleId: 'c1', memberUserId: 'removed_owes', offsetDays: 7, tone: 'firm', amountOwedCents: 700 },
    ]);
  });
});
```

- [ ] **Step 2: Run test to verify it fails**

Run: `pnpm --filter @cenvy/ledger-core test`
Expected: FAIL (`Cannot find module '../src/reminders.js'`).

- [ ] **Step 3: Implement `packages/ledger-core/src/reminders.ts` and `packages/ledger-core/src/index.ts`**

Sort `plan.reminderDays` descending, pick the highest `offset <= elapsedDays`, skip if `sentOffsets.has(`${cycleId}:${userId}:${offset}`)`, skip if `balance <= 0`, skip if pending claim exists, skip if `snoozedUntilSgt && todaySgt < snoozedUntilSgt`. Map `offset <= 3` â†’ `'gentle'`, `<= 7` â†’ `'firm'`, `> 7` â†’ `'final'`. Export all modules from `src/index.ts`.

- [ ] **Step 4: Run tests and typecheck to verify pass**

Run: `pnpm --filter @cenvy/ledger-core test && pnpm --filter @cenvy/ledger-core exec tsc --noEmit`
Expected: PASS (all tests green, zero TS errors).

- [ ] **Step 5: Commit**

```bash
git add packages/ledger-core/src/reminders.ts packages/ledger-core/src/index.ts packages/ledger-core/test/reminders.test.ts
git commit -m "feat(ledger-core): add polite escalating reminder evaluator and exports"
```
