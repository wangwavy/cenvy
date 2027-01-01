# Sub-Project 2 Design Spec (Rust): `crates/ledger-core`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Pure, zero-I/O, zero-runtime-dependency, `#![forbid(unsafe_code)]` Rust domain crate governing Cenvy's shared subscription plans, Asia/Singapore (`UTC+8`) civil calendar math, integer-cent split rounding (recurring & one-off), deterministic AI receipt total verification, append-only member ledgers (with pay-ahead credit and arrears carry-over), 2-step payment claim state transitions, and polite escalating reminder evaluation.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * `#![forbid(unsafe_code)]`, empty `[dependencies]`, Rust 2024 edition, compiling cleanly for native x86_64/ARM64 and `wasm32-unknown-unknown`.
  * Express every monetary value in integer **SGD cents** (`u64` for strictly positive totals/shares/claims, `i64` for signed balances/adjustments) with overflow-checked arithmetic (`checked_add`, `checked_sub`, `checked_div`). Zero floating-point arithmetic.
  * Compute civil dates strictly in **`Asia/Singapore` (UTC+8)** via a lightweight `CivilDate { year: u16, month: u8, day: u8 }` value type with safe `anchor_day` clamping (`31` → `2027-02-28` → `2027-03-31`, `2028-02-29`).
  * Split recurring totals with two auditable rounding modes:
    * `RoundingMode::HostSafeCeil` (default): `total_cents.div_ceil(slot_count)` per non-host active member so the host is never short, reporting exact `over_collection_cents`.
    * `RoundingMode::FairRotation`: exact total preserved (`over_collection_cents == 0`); base `total_cents / slot_count` plus `+1` cent assigned to `total_cents % slot_count` slots rotated forward deterministically by `(slot_idx + slot_count - cycle_index % slot_count) % slot_count`.
  * Provide **Phase-2 seams** right in `ledger-core`:
    * `compute_one_off_split` (equal or exact custom amounts excluding payer).
    * `verify_receipt_totals` (deterministic Rust verifier checking `sum(items) + service_charge + gst - discount == total_cents` for future Vision LLM receipt extraction).
  * Maintain an **append-only ledger** per `(plan_id, member_user_id)` where `net_balance_cents = sum(debits) - sum(credits) + sum(adjustments)`:
    * `> 0` → owes that exact amount.
    * `== 0` → settled.
    * `< 0` → paid ahead (in credit; auto-covers future cycles with zero nagging).
  * Enforce **2-step payment claim lifecycle** (`Pending -> Confirmed | Rejected | Cancelled`) with host-only confirmation/rejection and member-or-host cancellation.
  * Evaluate **polite escalating reminders** deterministically (`Gentle` <= 3d, `Firm` <= 7d, `Final` > 7d), skipping members who are settled/credited, have an open `Pending` claim, are snoozed, or already received that offset reminder.
* **Non-Goals:** Database SQL, Telegram message formatting, PayNow QR rendering, wall-clock `SystemTime::now()` inside domain functions (callers always pass explicit UTC timestamps or `CivilDate`).
* **Anti-Goals:** Floating-point money math, panicking on overflow/invalid input/zero active members, mutating historical cycles, or letting a member self-confirm their own payment claim.

## 2. Public Rust API Surface (`crates/ledger-core/src/lib.rs`)
* `LedgerError` (`Copy`, `Display`, `Error`)
* Calendar (`src/calendar.rs`): `CivilDate`, `Cadence`, `days_in_month`, `is_leap_year`, `sgt_date_and_hour_from_unix_secs`, `CivilDate::parse`, `CivilDate::format`, `CivilDate::add_days`, `CivilDate::diff_days`, `CivilDate::cycle_key`, `advance_cycle_date`
* Domain Types (`src/types.rs`): `RoundingMode`, `MemberStatus`, `PlanStatus`, `LedgerEntryKind`, `ClaimStatus`, `ReminderTone`, `Plan`, `PlanMember`, `LedgerEntry`, `PaymentClaim`
* Splitting & Receipt Verification (`src/splitting.rs`): `CycleSplitInput`, `CycleSplitResult`, `compute_cycle_shares`, `OneOffParticipant`, `OneOffSplitInput`, `compute_one_off_split`, `ReceiptLineItem`, `ExtractedReceipt`, `ReceiptVerification`, `verify_receipt_totals`
* Ledger & Claims (`src/ledger.rs`): `compute_member_balances`, `CycleDebitSpec`, `build_cycle_debits`, `validate_new_claim`, `ClaimAction`, `ClaimTransition`, `transition_claim`
* Reminders (`src/reminders.rs`): `CycleRef`, `ReminderEvalInput`, `ReminderAction`, `evaluate_reminders`
