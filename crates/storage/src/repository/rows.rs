//! Reads rows into types and writes types into columns.

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    Plan, PlanMember, PlanStatus, RoundingMode,
};
use paynow_qr::ProxyKind;

use super::{
    ActivityLogRecord, BillingCycleRecord, ExportedLedgerRow, OutboxMessageRecord, PlanRecord,
    SetupSessionRecord, UserRecord,
};
use crate::error::StorageError;
use crate::executor::{SqlRow, SqlValue};

pub(super) fn parse_user_row(row: &SqlRow) -> Result<UserRecord, StorageError> {
    Ok(UserRecord {
        telegram_user_id: row.get_str(0)?.to_owned(),
        display_name: row.get_str(1)?.to_owned(),
        username: row.get_opt_str(2)?.map(str::to_owned),
        dm_enabled: i64_to_bool(row.get_i64(3)?, "dm_enabled")?,
        privacy_accepted_at: row.get_opt_str(4)?.map(str::to_owned),
    })
}

pub(super) fn parse_plan_row(row: &SqlRow) -> Result<PlanRecord, StorageError> {
    let reminder_days_raw = row.get_str(11)?;
    let reminder_days: Vec<u16> = serde_json::from_str(reminder_days_raw)
        .map_err(|err| StorageError::InvalidData(format!("invalid reminder_days_json: {err}")))?;
    let split_seats = match row.get_opt_i64(16)? {
        Some(v) => {
            let seats = i64_to_u32(v, "split_seats")?;
            if seats == 0 {
                return Err(StorageError::InvalidData(
                    "plan split_seats must be at least 1".into(),
                ));
            }
            Some(seats)
        }
        None => None,
    };

    Ok(PlanRecord {
        plan: Plan {
            id: row.get_str(0)?.to_owned(),
            chat_id: row.get_str(1)?.to_owned(),
            name: row.get_str(2)?.to_owned(),
            host_user_id: row.get_str(3)?.to_owned(),
            total_cents: i64_to_u64(row.get_i64(6)?, "total_cents")?,
            cadence: parse_cadence(row.get_str(7)?)?,
            anchor_day: i64_to_u8(row.get_i64(8)?, "anchor_day")?,
            rounding_mode: parse_rounding_mode(row.get_str(9)?)?,
            host_participates: i64_to_bool(row.get_i64(10)?, "host_participates")?,
            split_seats,
            reminder_days,
            next_bill_date: parse_civil_date(row.get_str(12)?, "next_bill_date")?,
            cycle_count: i64_to_u64(row.get_i64(13)?, "cycle_count")?,
            status: parse_plan_status(row.get_str(14)?)?,
        },
        chat_title: row.get_opt_str(15)?.and_then(normalize_non_empty),
        paynow_proxy_type: parse_proxy_kind(row.get_str(4)?)?,
        paynow_proxy_mask: row.get_str(5)?.to_owned(),
        last_billed_date: row
            .get_opt_str(17)?
            .map(|s| parse_civil_date(s, "last_billed_date"))
            .transpose()?,
        topic_id: row.get_opt_i64(18)?,
        skipped_until: row
            .get_opt_str(19)?
            .map(|s| parse_civil_date(s, "skipped_until"))
            .transpose()?,
    })
}

pub(super) fn parse_plan_member_row(row: &SqlRow) -> Result<PlanMember, StorageError> {
    let snoozed_until_sgt = match row.get_opt_str(3)? {
        Some(s) => Some(parse_civil_date(s, "snoozed_until")?),
        None => None,
    };

    Ok(PlanMember {
        plan_id: row.get_str(0)?.to_owned(),
        user_id: row.get_str(1)?.to_owned(),
        status: parse_member_status(row.get_str(2)?)?,
        snoozed_until_sgt,
    })
}

pub(super) fn parse_billing_cycle_row(row: &SqlRow) -> Result<BillingCycleRecord, StorageError> {
    parse_billing_cycle_row_at(row, 0)
}

pub(super) fn parse_billing_cycle_row_at(
    row: &SqlRow,
    offset: usize,
) -> Result<BillingCycleRecord, StorageError> {
    Ok(BillingCycleRecord {
        id: row.get_str(offset)?.to_owned(),
        plan_id: row.get_str(offset + 1)?.to_owned(),
        cycle_key: row.get_str(offset + 2)?.to_owned(),
        due_date: parse_civil_date(row.get_str(offset + 3)?, "due_date")?,
        total_cents: i64_to_u64(row.get_i64(offset + 4)?, "total_cents")?,
        cycle_index: i64_to_u64(row.get_i64(offset + 5)?, "cycle_index")?,
        summary_message_id: row.get_opt_i64(offset + 6)?,
    })
}

pub(super) fn parse_ledger_entry_row(row: &SqlRow) -> Result<LedgerEntry, StorageError> {
    Ok(LedgerEntry {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        cycle_id: row.get_opt_str(2)?.map(str::to_owned),
        member_user_id: row.get_str(3)?.to_owned(),
        kind: parse_ledger_entry_kind(row.get_str(4)?)?,
        amount_cents: row.get_i64(5)?,
        note: row.get_opt_str(6)?.map(str::to_owned),
        actor_user_id: row.get_str(7)?.to_owned(),
        created_at: row.get_str(8)?.to_owned(),
    })
}

pub(super) fn parse_claim_row(row: &SqlRow) -> Result<PaymentClaim, StorageError> {
    Ok(PaymentClaim {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        member_user_id: row.get_str(2)?.to_owned(),
        amount_cents: i64_to_u64(row.get_i64(3)?, "amount_cents")?,
        proof_file_id: row.get_opt_str(4)?.map(str::to_owned),
        status: parse_claim_status(row.get_str(5)?)?,
        reviewed_by: row.get_opt_str(6)?.map(str::to_owned),
        created_at: row.get_str(7)?.to_owned(),
        reviewed_at: row.get_opt_str(8)?.map(str::to_owned),
    })
}

pub(super) fn parse_outbox_row(row: &SqlRow) -> Result<OutboxMessageRecord, StorageError> {
    Ok(OutboxMessageRecord {
        id: row.get_str(0)?.to_owned(),
        dedupe_key: row.get_str(1)?.to_owned(),
        chat_id: row.get_str(2)?.to_owned(),
        method: row.get_str(3)?.to_owned(),
        payload_json: row.get_str(4)?.to_owned(),
        status: row.get_str(5)?.to_owned(),
        attempts: i64_to_u32(row.get_i64(6)?, "attempts")?,
        next_attempt_at: row.get_str(7)?.to_owned(),
        last_error: row.get_opt_str(8)?.map(str::to_owned),
        created_at: row.get_str(9)?.to_owned(),
        unsure: i64_to_u32(row.get_i64(10)?, "unsure")?,
    })
}

pub(super) fn parse_setup_session_row(row: &SqlRow) -> Result<SetupSessionRecord, StorageError> {
    Ok(SetupSessionRecord {
        key: row.get_str(0)?.to_owned(),
        flow: row.get_str(1)?.to_owned(),
        state_json: row.get_str(2)?.to_owned(),
        expires_at: row.get_str(3)?.to_owned(),
    })
}

pub(super) fn parse_activity_log_row(row: &SqlRow) -> Result<ActivityLogRecord, StorageError> {
    Ok(ActivityLogRecord {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        event_type: row.get_str(2)?.to_owned(),
        actor_user_id: row.get_opt_str(3)?.map(str::to_owned),
        target_user_id: row.get_opt_str(4)?.map(str::to_owned),
        amount_cents: row.get_opt_i64(5)?,
        detail: row.get_opt_str(6)?.map(str::to_owned),
        created_at: row.get_str(7)?.to_owned(),
    })
}

pub(super) fn parse_exported_ledger_row(row: &SqlRow) -> Result<ExportedLedgerRow, StorageError> {
    Ok(ExportedLedgerRow {
        plan_id: row.get_str(0)?.to_owned(),
        plan_name: row.get_str(1)?.to_owned(),
        proxy_mask: row.get_str(2)?.to_owned(),
        entry_id: row.get_str(3)?.to_owned(),
        cycle_id: row.get_opt_str(4)?.map(str::to_owned),
        member_user_id: row.get_str(5)?.to_owned(),
        kind: row.get_str(6)?.to_owned(),
        amount_cents: row.get_i64(7)?,
        note: row.get_opt_str(8)?.map(str::to_owned),
        created_at: row.get_str(9)?.to_owned(),
    })
}

pub(super) fn bool_to_i64(v: bool) -> i64 {
    i64::from(v)
}

pub(super) fn i64_to_bool(v: i64, field: &str) -> Result<bool, StorageError> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(StorageError::InvalidData(format!(
            "invalid boolean value {other} for {field}"
        ))),
    }
}

pub(super) fn u64_to_i64(v: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} overflows signed 64-bit integer")))
}

pub(super) fn i64_to_u64(v: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} must be non-negative (got {v})")))
}

pub(super) fn i64_to_u8(v: i64, field: &str) -> Result<u8, StorageError> {
    u8::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u8 range (got {v})")))
}

pub(super) fn i64_to_u16(v: i64, field: &str) -> Result<u16, StorageError> {
    u16::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u16 range (got {v})")))
}

pub(super) fn i64_to_u32(v: i64, field: &str) -> Result<u32, StorageError> {
    u32::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u32 range (got {v})")))
}

pub(super) fn opt_str_value(val: Option<&str>) -> SqlValue {
    match val {
        Some(s) => SqlValue::Text(s.to_owned()),
        None => SqlValue::Null,
    }
}

pub(super) fn opt_date_value(date: Option<CivilDate>) -> SqlValue {
    date.map_or(SqlValue::Null, |date| SqlValue::Text(date.to_string()))
}

pub(super) fn normalize_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(super) fn parse_civil_date(s: &str, field: &str) -> Result<CivilDate, StorageError> {
    CivilDate::parse(s)
        .map_err(|_| StorageError::InvalidData(format!("invalid CivilDate for {field}: {s}")))
}

pub(super) fn proxy_kind_to_str(kind: ProxyKind) -> &'static str {
    match kind {
        ProxyKind::Mobile => "mobile",
        ProxyKind::Uen => "uen",
    }
}

pub(super) fn parse_proxy_kind(s: &str) -> Result<ProxyKind, StorageError> {
    match s {
        "mobile" => Ok(ProxyKind::Mobile),
        "uen" => Ok(ProxyKind::Uen),
        other => Err(StorageError::InvalidData(format!(
            "invalid paynow_proxy_type: {other}"
        ))),
    }
}

pub(super) fn cadence_to_str(cadence: Cadence) -> &'static str {
    match cadence {
        Cadence::Monthly => "monthly",
        Cadence::Quarterly => "quarterly",
        Cadence::Semiannual => "semiannual",
        Cadence::Yearly => "yearly",
    }
}

pub(super) fn parse_cadence(s: &str) -> Result<Cadence, StorageError> {
    match s {
        "monthly" => Ok(Cadence::Monthly),
        "quarterly" => Ok(Cadence::Quarterly),
        "semiannual" => Ok(Cadence::Semiannual),
        "yearly" => Ok(Cadence::Yearly),
        other => Err(StorageError::InvalidData(format!(
            "invalid cadence: {other}"
        ))),
    }
}

pub(super) fn rounding_mode_to_str(mode: RoundingMode) -> &'static str {
    match mode {
        RoundingMode::HostSafeCeil => "host_safe_ceil",
        RoundingMode::FairRotation => "fair_rotation",
    }
}

pub(super) fn parse_rounding_mode(s: &str) -> Result<RoundingMode, StorageError> {
    match s {
        "host_safe_ceil" => Ok(RoundingMode::HostSafeCeil),
        "fair_rotation" => Ok(RoundingMode::FairRotation),
        other => Err(StorageError::InvalidData(format!(
            "invalid rounding_mode: {other}"
        ))),
    }
}

pub(super) fn plan_status_to_str(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Active => "active",
        PlanStatus::Paused => "paused",
        PlanStatus::Archived => "archived",
    }
}

pub(super) fn parse_plan_status(s: &str) -> Result<PlanStatus, StorageError> {
    match s {
        "active" => Ok(PlanStatus::Active),
        "paused" => Ok(PlanStatus::Paused),
        "archived" => Ok(PlanStatus::Archived),
        other => Err(StorageError::InvalidData(format!(
            "invalid plan status: {other}"
        ))),
    }
}

pub(super) fn member_status_to_str(status: MemberStatus) -> &'static str {
    match status {
        MemberStatus::Active => "active",
        MemberStatus::Paused => "paused",
        MemberStatus::Removed => "removed",
    }
}

pub(super) fn parse_member_status(s: &str) -> Result<MemberStatus, StorageError> {
    match s {
        "active" => Ok(MemberStatus::Active),
        "paused" => Ok(MemberStatus::Paused),
        "removed" => Ok(MemberStatus::Removed),
        other => Err(StorageError::InvalidData(format!(
            "invalid member status: {other}"
        ))),
    }
}

pub(super) fn ledger_entry_kind_to_str(kind: LedgerEntryKind) -> &'static str {
    match kind {
        LedgerEntryKind::Debit => "debit",
        LedgerEntryKind::PaymentConfirmed => "payment_confirmed",
        LedgerEntryKind::CreditPrepay => "credit_prepay",
        LedgerEntryKind::Adjustment => "adjustment",
        LedgerEntryKind::OneOffDebit => "one_off_debit",
    }
}

pub(super) fn parse_ledger_entry_kind(s: &str) -> Result<LedgerEntryKind, StorageError> {
    match s {
        "debit" => Ok(LedgerEntryKind::Debit),
        "payment_confirmed" => Ok(LedgerEntryKind::PaymentConfirmed),
        "credit_prepay" => Ok(LedgerEntryKind::CreditPrepay),
        "adjustment" => Ok(LedgerEntryKind::Adjustment),
        "one_off_debit" => Ok(LedgerEntryKind::OneOffDebit),
        other => Err(StorageError::InvalidData(format!(
            "invalid ledger entry kind: {other}"
        ))),
    }
}

pub(super) fn claim_status_to_str(status: ClaimStatus) -> &'static str {
    match status {
        ClaimStatus::Pending => "pending",
        ClaimStatus::Confirmed => "confirmed",
        ClaimStatus::Rejected => "rejected",
        ClaimStatus::Cancelled => "cancelled",
    }
}

pub(super) fn parse_claim_status(s: &str) -> Result<ClaimStatus, StorageError> {
    match s {
        "pending" => Ok(ClaimStatus::Pending),
        "confirmed" => Ok(ClaimStatus::Confirmed),
        "rejected" => Ok(ClaimStatus::Rejected),
        "cancelled" => Ok(ClaimStatus::Cancelled),
        other => Err(StorageError::InvalidData(format!(
            "invalid claim status: {other}"
        ))),
    }
}
