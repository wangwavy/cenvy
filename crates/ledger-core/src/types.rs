use crate::calendar::{Cadence, CivilDate};

/// Rounding strategy applied when splitting recurring cycle totals across slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    HostSafeCeil,
    FairRotation,
}

/// Participation status of a member within a recurring plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberStatus {
    Active,
    Paused,
    Removed,
}

/// Lifecycle state of a recurring splitting plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Active,
    Paused,
    Archived,
}

/// Category of an append-only ledger entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerEntryKind {
    Debit,
    PaymentConfirmed,
    CreditPrepay,
    Adjustment,
    OneOffDebit,
}

/// Review status of a member's payment claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimStatus {
    Pending,
    Confirmed,
    Rejected,
    Cancelled,
}

/// Escalation tone for scheduled payment reminders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderTone {
    Gentle,
    Firm,
    Final,
}

/// Recurring subscription or bill-splitting plan configuration and schedule state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub id: String,
    pub chat_id: String,
    pub name: String,
    pub host_user_id: String,
    pub total_cents: u64,
    pub cadence: Cadence,
    pub anchor_day: u8,
    pub rounding_mode: RoundingMode,
    pub host_participates: bool,
    pub split_seats: Option<u32>,
    pub reminder_days: Vec<u16>,
    pub next_bill_date: CivilDate,
    pub cycle_count: u64,
    pub status: PlanStatus,
}

/// Member enrollment and reminder snooze state for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanMember {
    pub plan_id: String,
    pub user_id: String,
    pub status: MemberStatus,
    pub snoozed_until_sgt: Option<CivilDate>,
}

/// Immutable ledger journal record for member debits, payments, prepayments, and adjustments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub id: String,
    pub plan_id: String,
    pub cycle_id: Option<String>,
    pub member_user_id: String,
    pub kind: LedgerEntryKind,
    /// Positive for Debit/OneOffDebit/PaymentConfirmed/CreditPrepay; signed non-zero for Adjustment.
    pub amount_cents: i64,
    pub note: Option<String>,
    pub actor_user_id: String,
    pub created_at: String,
}

/// Member-submitted claim of payment awaiting or having completed host review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentClaim {
    pub id: String,
    pub plan_id: String,
    pub member_user_id: String,
    pub amount_cents: u64,
    pub proof_file_id: Option<String>,
    pub status: ClaimStatus,
    pub reviewed_by: Option<String>,
    pub created_at: String,
    pub reviewed_at: Option<String>,
}
