# `crates/ledger-core` Implementation Plan (Rust)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a zero-runtime-dependency, `#![forbid(unsafe_code)]`, zero-I/O Rust domain engine (`ledger-core`) handling Asia/Singapore civil dates, integer-cent recurring & one-off splits, AI receipt math verification, append-only member ledgers (pay-ahead credits & arrears), 2-step payment claim state transitions, and polite escalating reminder evaluation.

**Architecture:** Six focused modules under `crates/ledger-core/src/`: `error.rs`, `calendar.rs` (`CivilDate`, SGT UTC+8 conversion, `anchor_day` clamping), `types.rs` (canonical domain models), `splitting.rs` (recurring + one-off + receipt verifier), `ledger.rs` (balances, cycle debits, claim transitions), and `reminders.rs` (deterministic escalation evaluator), re-exported from `lib.rs`.

**Tech Stack:** Rust 2024 edition (`rustc 1.100`), Cargo workspace, `#![forbid(unsafe_code)]`, zero runtime or dev dependencies (`[dependencies]` empty).

**Spec:** [docs/superpowers/specs/2027-01-01-ledger-core-design.md](../specs/2027-01-01-ledger-core-design.md)

## Global Constraints

- `#![forbid(unsafe_code)]` at crate root; zero runtime dependencies and zero dev dependencies in `crates/ledger-core/Cargo.toml`.
- Zero panics (`unwrap`/`expect` forbidden in library code); all arithmetic uses overflow-safe `checked_*` operations; all fallible inputs return `Result<_, LedgerError>`.
- Zero floating-point arithmetic anywhere in the crate; all money values are integer SGD cents (`u64` / `i64`).
- Deterministic pure functions: no `SystemTime::now()`, no `HashMap` iteration-order non-determinism (use `BTreeMap` / `BTreeSet` for deterministic ordering!).
- All calendar dates are explicit `Asia/Singapore` (UTC+8) `CivilDate` (`YYYY-MM-DD`).

## Review Focus

- **Leap-year & 31st-of-month clamping drift:** `anchor_day = 31` starting `2027-01-31` must bill `2027-02-28`, snap *back* to `2027-03-31`, and hit `2028-02-29` on a leap year — never permanently drifting to the 28th (pinned in Task 1).
- **Zero billable members (all non-host members paused/removed):** `compute_cycle_shares` and `build_cycle_debits` must return empty shares and `host_share_cents = total_cents` cleanly with zero division-by-zero panic (pinned in Task 2).
- **Pay-ahead credit absorbing multiple future cycles & `i64` overflow safety:** A member who prepaid S$21.00 (`-2100`) on a S$3.50/mo plan must remain `< 0` with zero reminders for 6 cycles; summing entries exceeding `i64::MAX` must return `Err(LedgerError::ArithmeticOverflow)` rather than wrapping/panicking (pinned in Task 3 & Task 4).
- **Non-host attempting to confirm or reject a payment claim (or transitioning a non-pending claim):** `transition_claim` must reject with `Err(LedgerError::Unauthorized)` / `Err(LedgerError::ClaimNotPending)` (pinned in Task 3).
- **Reminder spam while waiting on host confirmation or during snooze:** `evaluate_reminders` must skip any member with an open `Pending` claim or active snooze (`today_sgt < snoozed_until`), while still reminding `'removed'` members who still owe arrears (`balance > 0`) (pinned in Task 4).

---

### Task 1: Crate Scaffold, `LedgerError` & `Asia/Singapore` Civil Calendar Math

**Files:**
- Create: `crates/ledger-core/Cargo.toml`
- Create: `crates/ledger-core/src/error.rs`
- Create: `crates/ledger-core/src/calendar.rs`
- Create: `crates/ledger-core/src/lib.rs`
- Test: `crates/ledger-core/tests/calendar_tests.rs`

**Interfaces:**
- Consumes: none
- Produces:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum LedgerError {
      InvalidDate,
      InvalidAnchorDay,
      InvalidAmount,
      InvalidParticipants,
      DuplicatePendingClaim,
      ClaimNotPending,
      Unauthorized,
      ArithmeticOverflow,
  }
  #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
  pub struct CivilDate { year: u16, month: u8, day: u8 }
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Cadence { Monthly, Quarterly, Semiannual, Yearly }

  pub fn is_leap_year(year: u16) -> bool;
  pub fn days_in_month(year: u16, month: u8) -> Result<u8, LedgerError>;
  impl CivilDate {
      pub fn new(year: u16, month: u8, day: u8) -> Result<Self, LedgerError>;
      pub fn parse(s: &str) -> Result<Self, LedgerError>; // strict YYYY-MM-DD
      pub fn year(self) -> u16;
      pub fn month(self) -> u8;
      pub fn day(self) -> u8;
      pub fn cycle_key(self) -> String; // YYYY-MM
      pub fn add_days(self, days: i32) -> Result<Self, LedgerError>;
      pub fn diff_days(self, later: Self) -> i64; // later - self in days
  }
  // Display for CivilDate formats YYYY-MM-DD.
  pub fn sgt_date_and_hour_from_unix_secs(unix_secs: i64) -> Result<(CivilDate, u8), LedgerError>;
  pub fn advance_cycle_date(anchor_day: u8, current: CivilDate, cadence: Cadence) -> Result<CivilDate, LedgerError>;
  ```

- [ ] **Step 1: Create `crates/ledger-core/Cargo.toml` and failing `crates/ledger-core/tests/calendar_tests.rs`**

Assert `anchor_day = 31` (`2027-01-31 -> 2027-02-28 -> 2027-03-31`, `2028-01-31 -> 2028-02-29`, quarterly `2027-01-31 -> 2027-04-30`, yearly `2028-02-29 -> 2029-02-28`), `sgt_date_and_hour_from_unix_secs` around UTC midnight (`2027-01-01T16:30:00Z` -> `2027-01-02`, hour `0`; `2027-01-01T01:05:00Z` -> `2027-01-01`, hour `9`), `add_days`/`diff_days` across month/year/leap boundaries, and rejection of `2027-02-29`, `anchor_day = 0`, `anchor_day = 32`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledger-core --test calendar_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `error.rs`, `calendar.rs`, and `lib.rs`**

Use Howard Hinnant's civil-from-days / days-from-civil O(1) integer algorithm (exact across all Gregorian dates, zero loops, zero external crates), adding `+28_800` seconds (UTC+8) with `checked_add` for SGT conversion.

- [ ] **Step 4: Run tests & clippy to verify pass**

Run: `cargo test -p ledger-core && cargo clippy -p ledger-core --all-targets -- -D warnings`
Expected: PASS (0 warnings).

- [ ] **Step 5: Commit**

```bash
git add crates/ledger-core
git commit -m "feat(ledger-core): scaffold crate with LedgerError and SGT civil calendar math"
```

---

### Task 2: Domain Types, Integer-Cent Splitting (Recurring + One-Off) & AI Receipt Verifier

**Files:**
- Create: `crates/ledger-core/src/types.rs`
- Create: `crates/ledger-core/src/splitting.rs`
- Modify: `crates/ledger-core/src/lib.rs`
- Test: `crates/ledger-core/tests/splitting_tests.rs`

**Interfaces:**
- Consumes: `LedgerError`, `CivilDate`, `Cadence`
- Produces:
  - Canonical domain enums/structs in `types.rs`: `RoundingMode` (`HostSafeCeil`, `FairRotation`), `MemberStatus` (`Active`, `Paused`, `Removed`), `PlanStatus` (`Active`, `Paused`, `Archived`), `LedgerEntryKind` (`Debit`, `PaymentConfirmed`, `CreditPrepay`, `Adjustment`, `OneOffDebit`), `ClaimStatus` (`Pending`, `Confirmed`, `Rejected`, `Cancelled`), `ReminderTone` (`Gentle`, `Firm`, `Final`), `Plan`, `PlanMember`, `LedgerEntry`, `PaymentClaim`.
  - Splitting & receipt verifier in `splitting.rs`:
    ```rust
    pub struct CycleSplitInput<'a> {
        pub total_cents: u64,
        pub billable_member_ids: &'a [&'a str],
        pub host_participates: bool,
        pub rounding_mode: RoundingMode,
        pub cycle_index: u64,
    }
    pub struct CycleSplitResult {
        pub shares: BTreeMap<String, u64>,
        pub host_share_cents: u64,
        pub over_collection_cents: u64,
    }
    pub fn compute_cycle_shares(input: &CycleSplitInput<'_>) -> Result<CycleSplitResult, LedgerError>;

    pub struct OneOffParticipant<'a> {
        pub user_id: &'a str,
        pub exact_cents: Option<u64>,
    }
    pub struct OneOffSplitInput<'a> {
        pub total_cents: u64,
        pub payer_user_id: &'a str,
        pub participants: &'a [OneOffParticipant<'a>],
    }
    pub fn compute_one_off_split(input: &OneOffSplitInput<'_>) -> Result<BTreeMap<String, u64>, LedgerError>;

    pub struct ReceiptLineItem { pub name: String, pub qty: u32, pub line_total_cents: u64 }
    pub struct ExtractedReceipt {
        pub items: Vec<ReceiptLineItem>,
        pub service_charge_cents: u64,
        pub gst_cents: u64,
        pub discount_cents: u64,
        pub reported_total_cents: u64,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ReceiptVerification {
        Matched { computed_total_cents: u64 },
        Mismatch { computed_total_cents: u64, reported_total_cents: u64, delta_cents: i64 },
    }
    pub fn verify_receipt_totals(receipt: &ExtractedReceipt) -> Result<ReceiptVerification, LedgerError>;
    ```

- [ ] **Step 1: Write failing `crates/ledger-core/tests/splitting_tests.rs`**

Assert:
1. `HostSafeCeil`: Spotify Family `2098` cents / 6 seats (host + 5 members) → `350` each, `over_collection_cents == 2`.
2. `FairRotation`: `1000` cents / 3 seats (host + `b`, `a`) preserves exact sum `1000`, `over_collection_cents == 0`, rotates the `+1` cent fairly across `cycle_index = 0, 1, 2` so every seat gets the extra cent once every 3 cycles, independent of input order.
3. Zero billable members returns empty `shares`, `host_share_cents == total_cents`, `over_collection_cents == 0`.
4. `compute_one_off_split`: equal split (`1000` across host + a + b → a=334, b=334, host omitted), exact custom split, and error when custom shares exceed `total_cents`.
5. `verify_receipt_totals`: exact SG restaurant receipt (`items=5000, svc=500, gst=495, discount=0, reported=5995` → `Matched`), discount case, and blurry 10-cent discrepancy (`Mismatch { delta_cents: 10 }`).

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledger-core --test splitting_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `types.rs` and `splitting.rs` and export from `lib.rs`**

Deduplicate & sort `billable_member_ids` into a `BTreeSet` for deterministic ordering; use `checked_add`/`checked_sub`/`checked_mul` everywhere.

- [ ] **Step 4: Run tests & clippy to verify pass**

Run: `cargo test -p ledger-core && cargo clippy -p ledger-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ledger-core
git commit -m "feat(ledger-core): add domain types, integer-cent splitting, and receipt verifier"
```

---

### Task 3: Append-Only Ledger Balances, Cycle Debits & Claim State Machine

**Files:**
- Create: `crates/ledger-core/src/ledger.rs`
- Modify: `crates/ledger-core/src/lib.rs`
- Test: `crates/ledger-core/tests/ledger_tests.rs`

**Interfaces:**
- Consumes: `Plan`, `PlanMember`, `LedgerEntry`, `LedgerEntryKind`, `PaymentClaim`, `ClaimStatus`, `compute_cycle_shares`, `LedgerError`
- Produces:
  ```rust
  pub fn compute_member_balances(entries: &[LedgerEntry]) -> Result<BTreeMap<String, i64>, LedgerError>;
  pub struct CycleDebitRequest<'a> {
      pub plan: &'a Plan,
      pub members: &'a [PlanMember],
      pub cycle_id: &'a str,
      pub cycle_key: &'a str,
      pub cycle_index: u64,
      pub created_at: &'a str,
  }
  pub fn build_cycle_debits(req: &CycleDebitRequest<'_>, mut id_factory: impl FnMut(&str) -> String) -> Result<Vec<LedgerEntry>, LedgerError>;
  pub fn validate_new_claim(existing_claims: &[PaymentClaim], member_user_id: &str, amount_cents: u64) -> Result<(), LedgerError>;
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum ClaimAction { Confirm, Reject, Cancel }
  pub struct ClaimTransition {
      pub updated_claim: PaymentClaim,
      pub ledger_entry: Option<LedgerEntry>,
  }
  pub fn transition_claim(
      claim: &PaymentClaim,
      action: ClaimAction,
      actor_user_id: &str,
      host_user_id: &str,
      now_iso: &str,
      ledger_entry_id: String,
  ) -> Result<ClaimTransition, LedgerError>;
  ```

- [ ] **Step 1: Write failing `crates/ledger-core/tests/ledger_tests.rs`**

Assert:
1. `compute_member_balances`: prepayment `2100` minus `350` debit = `-1750` (in credit); two `350` debits = `700` (arrears); signed `Adjustment` adds cleanly; `i64::MAX` overflow returns `Err(LedgerError::ArithmeticOverflow)`.
2. `build_cycle_debits`: skips host and `Paused`/`Removed` members; produces deterministic member-ordered debits with `Debit` kind.
3. `validate_new_claim`: rejects `0` cents (`InvalidAmount`) and duplicate `Pending` claim (`DuplicatePendingClaim`); allows new claim after prior claim is `Confirmed`/`Rejected`/`Cancelled`.
4. `transition_claim`: blocks non-host `Confirm`/`Reject` (`Unauthorized`), blocks third-party `Cancel` (`Unauthorized`), blocks transitioning already-confirmed claim (`ClaimNotPending`), emits `PaymentConfirmed` entry on host `Confirm`, and emits `None` on host `Reject` or member/host `Cancel`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledger-core --test ledger_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `ledger.rs` and export from `lib.rs`**

Use `checked_add`/`checked_sub` for all balance accumulations; enforce `amount_cents <= i64::MAX as u64` before signed conversion.

- [ ] **Step 4: Run tests & clippy to verify pass**

Run: `cargo test -p ledger-core && cargo clippy -p ledger-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ledger-core
git commit -m "feat(ledger-core): implement append-only ledger balances, cycle debits, and claim transitions"
```

---

### Task 4: Polite Escalating Reminder Evaluator & Crate Polish

**Files:**
- Create: `crates/ledger-core/src/reminders.rs`
- Modify: `crates/ledger-core/src/lib.rs`
- Test: `crates/ledger-core/tests/reminder_tests.rs`

**Interfaces:**
- Consumes: `Plan`, `PlanMember`, `PaymentClaim`, `ClaimStatus`, `ReminderTone`, `CivilDate`
- Produces:
  ```rust
  pub struct CycleRef<'a> {
      pub id: &'a str,
      pub cycle_key: &'a str,
      pub due_date: CivilDate,
  }
  pub struct ReminderEvalInput<'a> {
      pub plan: &'a Plan,
      pub latest_cycle: CycleRef<'a>,
      pub members: &'a [PlanMember],
      pub balances: &'a BTreeMap<String, i64>,
      pub pending_claims: &'a [PaymentClaim],
      pub sent_offsets: &'a BTreeSet<(String, u16)>, // (member_user_id, offset_days) for latest_cycle
      pub today_sgt: CivilDate,
  }
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct ReminderAction {
      pub plan_id: String,
      pub cycle_id: String,
      pub member_user_id: String,
      pub offset_days: u16,
      pub tone: ReminderTone,
      pub amount_owed_cents: u64,
  }
  pub fn evaluate_reminders(input: &ReminderEvalInput<'_>) -> Vec<ReminderAction>;
  ```

- [ ] **Step 1: Write failing `crates/ledger-core/tests/reminder_tests.rs`**

Assert:
1. Skips settled (`0`), credited (`-700`), pending-claim, snoozed (`today < snoozed_until`), host, and already-sent-at-offset members.
2. Includes `Removed` or `Paused` members who still owe arrears (`balance > 0`).
3. Escalates tone accurately: `offset <= 3` -> `Gentle`, `4..=7` -> `Firm`, `> 7` -> `Final`.
4. Returns deterministic output sorted by `member_user_id` ascending, and returns empty when `today_sgt < due_date` or `plan.status != PlanStatus::Active` (wait: check paused plans — paused plans still collect existing arrears if explicitly passed, or skip? Spec: skip only `Archived` plans; test both `Active` and `Archived`).

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledger-core --test reminder_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `reminders.rs` and finalize `lib.rs` re-exports**

Sort `plan.reminder_days` descending to pick the highest due offset `<= elapsed_days`; check `sent_offsets.contains(&(member.user_id, offset))`; skip host, skip `Archived` plan, skip `balance <= 0`, skip pending claim, skip active snooze; sort output by `member_user_id`.

- [ ] **Step 4: Run full workspace tests, clippy, and fmt**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt --check`
Expected: PASS (0 warnings across both `paynow-qr` and `ledger-core`).

- [ ] **Step 5: Commit**

```bash
git add crates/ledger-core
git commit -m "feat(ledger-core): implement polite escalating reminder evaluator"
```
