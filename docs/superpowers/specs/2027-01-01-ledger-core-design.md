# Sub-Project 2 Design Spec: `packages/ledger-core`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Pure, zero-I/O TypeScript domain engine governing shared subscription plans, SGT calendar math, integer-cent split rounding, append-only member ledgers (with pay-ahead credit and arrears carry-over), 2-step payment claim state transitions, polite reminder scheduling, and a clean Phase-2 seam for one-off bill splits.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Express every money value as an integer in **SGD cents** (`number`, validated with `Number.isSafeInteger`).
  * Compute civil dates strictly in **Asia/Singapore (`YYYY-MM-DD`)** with month-end `anchorDay` clamping (e.g., `anchorDay = 31` â†’ `2027-01-31`, `2027-02-28`, `2027-03-31`, `2028-02-29`).
  * Split totals cleanly across active members with two explicit, auditable rounding modes:
    * `host_safe_ceil` (default): `Math.ceil(totalCents / n)` per non-host member so the host is never underpaid; tracks exact over-collection cents transparently.
    * `fair_rotation`: exact sum equals `totalCents`; base `Math.floor(totalCents / n)` plus +1 cent assigned to `totalCents % n` members rotated deterministically by `(cycleIndex + memberIndex) % n`.
  * Maintain an **append-only ledger** per `(planId, memberId)` where net balance = `sum(debits) - sum(confirmedCredits)`:
    * `balanceCents > 0` â†’ member **owes** that exact amount (QR encodes this net balance!).
    * `balanceCents === 0` â†’ **settled**.
    * `balanceCents < 0` â†’ member is **in credit** (paid ahead; automatically covers future cycles with zero nagging until balance turns positive).
  * Drive **polite escalating reminders** (pure function of ledger state + pending claims + snooze timestamps + SGT date) so reminder logic is 100% deterministic and unit-testable without clocks or databases.
  * Support **versioned plan changes** (price change, cadence change, member add/remove/pause) taking effect strictly on future cycles without altering historical cycles.
  * Support **one-off split calculation** (`computeOneOffSplit`) sharing the same `LedgerEntry` primitive so Phase 2 requires zero core rewrite.
* **Non-Goals:** Database SQL, Telegram message formatting, PayNow QR rendering, currency conversion (SGD-only in v1; `currency: 'SGD'` field reserved for later).
* **Anti-Goals:** Floating-point dollar math (`20.98 / 6 = 3.496666...`), mutating historical cycle records on price edits, or double-billing a cycle when a cron retries.

## 2. Approaches Considered
1. **Monthly boolean paid/unpaid checklist table** â€” Simple, but completely breaks when a friend pays 6 months upfront, overpays by $0.50, or falls 2 months behind.
2. **Append-only integer-cent ledger + pure domain state machine** *(Recommended & Selected)* â€” Every debit, prepayment credit, confirmed payment, and adjustment is an immutable entry; current balance is a pure sum. Handles pay-ahead, arrears, partial payments, price hikes, and future one-off splits seamlessly.

## 3. Core Domain Rules

### A. Calendar & Cadence (`Asia/Singapore` Civil Dates)
* Civil date format: `YYYY-MM-DD` validated strictly against real calendar days (leap years included).
* Cadences: `'monthly'` (+1 month), `'quarterly'` (+3 months), `'semiannual'` (+6 months), `'yearly'` (+12 months).
* `advanceCycleDate(anchorDay: 1..31, currentYm: 'YYYY-MM', cadence)`: advances month count, clamps day to `daysInMonth(targetYear, targetMonth)`, returns next `YYYY-MM-DD`.
* Cycle key: `YYYY-MM` (unique per plan â†’ guarantees idempotent billing even if cron fires multiple times).

### B. Billing & Split Math
* `Plan` tracks: `id`, `chatId`, `name`, `hostUserId`, `totalCents`, `cadence`, `anchorDay`, `roundingMode`, `hostParticipates: boolean` (true for Spotify Family where host uses 1 of 6 seats; false if host only pays on behalf of friends), `status: 'active' | 'paused' | 'archived'`.
* Active members in a cycle: members with `status === 'active'` as of cycle generation (`'paused'` and `'removed'` members are skipped, though their existing unpaid balance remains collectible!).
* Share calculation:
  * Divisor `slotCount = activeNonHostMembers.length + (hostParticipates ? 1 : 0)`.
  * Host is never billed a collectible debit against themselves; only non-host active members receive `debit` entries.
  * For `fair_rotation`, non-host members sorted deterministically by `userId` ascending; remainder slots rotate by `cycleIndex`.

### C. Payment Claim & Settlement Lifecycle
* States of a `PaymentClaim`: `'pending' -> 'confirmed' | 'rejected' | 'cancelled'`.
* Only one active `'pending'` claim per `(planId, memberId)` at a time (prevents duplicate taps/spam).
* Confirming a claim emits an immutable `LedgerEntry` (`kind: 'payment_confirmed'`, `amountCents: claim.amountCents`).
* Rejecting or cancelling a claim emits no ledger entry and re-enables reminders.
* Host can also record direct credits (`/credit @friend 21.00`) emitting `kind: 'credit_prepay'` (handles upfront lump sums without a claim step).

### D. Polite Escalating Reminder Engine
* Default reminder offsets from billing date: `[3, 7, 14]` days (configurable per plan).
* Pure function `evaluateReminders(input)` returns exact reminder actions to enqueue for `todaySgt`:
  * Skip member if `netBalanceCents <= 0` (settled or in credit).
  * Skip member if member has an open `'pending'` claim (waiting on host, not the friend!).
  * Skip member if `snoozedUntilSgt && todaySgt < snoozedUntilSgt`.
  * Pick highest due offset `d` in `reminderDays` where `daysSince(cycleDueDate, todaySgt) >= d` and reminder `(cycleId, memberId, d)` has not been sent yet.
  * Escalation tone levels: `offset <= 3` â†’ `'gentle'`, `offset <= 7` â†’ `'firm'`, `offset > 7` â†’ `'final'`.

## 4. Public API Surface
* `parseCivilDate`, `formatCivilDate`, `daysInMonth`, `advanceCycleDate`, `diffCivilDays`, `toSgtCivilDate(utcDate: Date)`
* `computeCycleShares(params: SplitParams): CycleShareResult`
* `computeOneOffSplit(params: OneOffSplitParams): OneOffSplitResult`
* `computeMemberBalances(entries: readonly LedgerEntry[]): Map<string, number>`
* `createCycleDebits(plan: Plan, members: readonly PlanMember[], cycleKey: string, dueDateSgt: string, cycleIndex: number): LedgerEntry[]`
* `canCreateClaim(existingClaims: readonly PaymentClaim[], memberId: string, amountCents: number): ValidationResult`
* `transitionClaim(claim: PaymentClaim, action: 'confirm' | 'reject' | 'cancel', actorUserId: string, hostUserId: string, nowIso: string): ClaimTransitionResult`
* `evaluateReminders(input: ReminderEvalInput): ReminderAction[]`
