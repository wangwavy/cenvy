use std::collections::{BTreeMap, BTreeSet};

use crate::error::LedgerError;
use crate::types::RoundingMode;

/// Input parameters for splitting a single recurring billing cycle.
#[derive(Debug, Clone, Copy)]
pub struct CycleSplitInput<'a> {
    pub total_cents: u64,
    pub billable_member_ids: &'a [&'a str],
    pub host_participates: bool,
    pub rounding_mode: RoundingMode,
    pub cycle_index: u64,
    pub split_seats: Option<u32>,
}

/// Deterministic integer-cent split result for a recurring billing cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleSplitResult {
    pub shares: BTreeMap<String, u64>,
    pub host_share_cents: u64,
    pub over_collection_cents: u64,
}

/// Participant specification for a one-off bill split.
#[derive(Debug, Clone, Copy)]
pub struct OneOffParticipant<'a> {
    pub user_id: &'a str,
    pub exact_cents: Option<u64>,
}

/// Input parameters for computing a one-off expense split.
#[derive(Debug, Clone, Copy)]
pub struct OneOffSplitInput<'a> {
    pub total_cents: u64,
    pub payer_user_id: &'a str,
    pub participants: &'a [OneOffParticipant<'a>],
}

/// Single line item extracted from a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptLineItem {
    pub name: String,
    pub qty: u32,
    pub line_total_cents: u64,
}

/// Structured receipt breakdown extracted for arithmetic verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedReceipt {
    pub items: Vec<ReceiptLineItem>,
    pub service_charge_cents: u64,
    pub gst_cents: u64,
    pub discount_cents: u64,
    pub reported_total_cents: u64,
}

/// Outcome of comparing computed receipt totals against the reported receipt total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptVerification {
    Matched {
        computed_total_cents: u64,
    },
    Mismatch {
        computed_total_cents: u64,
        reported_total_cents: u64,
        delta_cents: i64,
    },
}

pub(crate) fn fair_rotation_slot_share(
    total_cents: u64,
    slot_count: u64,
    cycle_index: u64,
    slot_idx: u64,
) -> Result<u64, LedgerError> {
    let base = total_cents / slot_count;
    let rem = total_cents % slot_count;
    let shift = cycle_index % slot_count;
    // Equivalent to (slot_idx + slot_count - shift) % slot_count without overflow.
    let rotated = if slot_idx >= shift {
        slot_idx - shift
    } else {
        slot_idx
            .checked_add(slot_count - shift)
            .ok_or(LedgerError::ArithmeticOverflow)?
    };
    if rotated < rem {
        base.checked_add(1).ok_or(LedgerError::ArithmeticOverflow)
    } else {
        Ok(base)
    }
}

/// Splits a recurring cycle's `total_cents` across unique sorted billable members and optionally the host.
pub fn compute_cycle_shares(input: &CycleSplitInput<'_>) -> Result<CycleSplitResult, LedgerError> {
    if input.total_cents == 0 {
        return Err(LedgerError::InvalidAmount);
    }
    if input.split_seats == Some(0) {
        return Err(LedgerError::InvalidParticipants);
    }

    let mut unique_members: Vec<&str> = Vec::with_capacity(input.billable_member_ids.len());
    for &member_id in input.billable_member_ids {
        if member_id.trim().is_empty() {
            return Err(LedgerError::InvalidParticipants);
        }
        unique_members.push(member_id);
    }
    unique_members.sort_unstable();
    unique_members.dedup();

    if unique_members.is_empty() {
        return Ok(CycleSplitResult {
            shares: BTreeMap::new(),
            host_share_cents: input.total_cents,
            over_collection_cents: 0,
        });
    }

    let member_count =
        u64::try_from(unique_members.len()).map_err(|_| LedgerError::ArithmeticOverflow)?;
    let active_slots = member_count
        .checked_add(u64::from(input.host_participates))
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let slot_count = active_slots.max(u64::from(input.split_seats.unwrap_or(0)));

    match input.rounding_mode {
        RoundingMode::HostSafeCeil => {
            let per_slot = input.total_cents.div_ceil(slot_count);
            let total_collected = per_slot
                .checked_mul(slot_count)
                .ok_or(LedgerError::ArithmeticOverflow)?;
            let over_collection_cents = total_collected
                .checked_sub(input.total_cents)
                .ok_or(LedgerError::ArithmeticOverflow)?;

            let mut shares = BTreeMap::new();
            for member_id in unique_members {
                shares.insert(member_id.to_string(), per_slot);
            }
            let host_share_cents = if input.host_participates { per_slot } else { 0 };

            Ok(CycleSplitResult {
                shares,
                host_share_cents,
                over_collection_cents,
            })
        }
        RoundingMode::FairRotation => {
            let host_share_cents = if input.host_participates {
                fair_rotation_slot_share(input.total_cents, slot_count, input.cycle_index, 0)?
            } else {
                0
            };

            let member_slot_offset = u64::from(input.host_participates);
            let mut shares = BTreeMap::new();
            for (idx, member_id) in unique_members.into_iter().enumerate() {
                let idx_u64 = u64::try_from(idx).map_err(|_| LedgerError::ArithmeticOverflow)?;
                let slot_idx = idx_u64
                    .checked_add(member_slot_offset)
                    .ok_or(LedgerError::ArithmeticOverflow)?;
                shares.insert(
                    member_id.to_string(),
                    fair_rotation_slot_share(
                        input.total_cents,
                        slot_count,
                        input.cycle_index,
                        slot_idx,
                    )?,
                );
            }

            Ok(CycleSplitResult {
                shares,
                host_share_cents,
                over_collection_cents: 0,
            })
        }
    }
}

/// Computes per-participant owed amounts (excluding the payer) for a one-off expense.
pub fn compute_one_off_split(
    input: &OneOffSplitInput<'_>,
) -> Result<BTreeMap<String, u64>, LedgerError> {
    if input.total_cents == 0 {
        return Err(LedgerError::InvalidAmount);
    }
    if input.payer_user_id.trim().is_empty() || input.participants.is_empty() {
        return Err(LedgerError::InvalidParticipants);
    }

    let mut seen_ids = BTreeSet::new();
    let mut has_some = false;
    let mut has_none = false;

    for participant in input.participants {
        if participant.user_id.trim().is_empty() || !seen_ids.insert(participant.user_id) {
            return Err(LedgerError::InvalidParticipants);
        }
        match participant.exact_cents {
            Some(_) => has_some = true,
            None => has_none = true,
        }
    }

    if has_some && has_none {
        return Err(LedgerError::InvalidParticipants);
    }

    let mut owes = BTreeMap::new();
    if has_none {
        let count =
            u64::try_from(input.participants.len()).map_err(|_| LedgerError::ArithmeticOverflow)?;
        let per = input.total_cents.div_ceil(count);
        let _ = per
            .checked_mul(count)
            .ok_or(LedgerError::ArithmeticOverflow)?;
        for participant in input.participants {
            if participant.user_id != input.payer_user_id {
                owes.insert(participant.user_id.to_string(), per);
            }
        }
        return Ok(owes);
    }

    let mut exact_sum: u64 = 0;
    for participant in input.participants {
        if let Some(cents) = participant.exact_cents {
            exact_sum = exact_sum
                .checked_add(cents)
                .ok_or(LedgerError::ArithmeticOverflow)?;
        }
    }
    if exact_sum > input.total_cents {
        return Err(LedgerError::InvalidAmount);
    }

    for participant in input.participants {
        if let Some(cents) = participant.exact_cents
            && participant.user_id != input.payer_user_id
            && cents > 0
        {
            owes.insert(participant.user_id.to_string(), cents);
        }
    }

    Ok(owes)
}

/// Recomputes a receipt's net total from line items, charges, and discount, and compares it against the reported total.
pub fn verify_receipt_totals(
    receipt: &ExtractedReceipt,
) -> Result<ReceiptVerification, LedgerError> {
    let mut gross: u64 = 0;
    for item in &receipt.items {
        gross = gross
            .checked_add(item.line_total_cents)
            .ok_or(LedgerError::ArithmeticOverflow)?;
    }
    gross = gross
        .checked_add(receipt.service_charge_cents)
        .ok_or(LedgerError::ArithmeticOverflow)?;
    gross = gross
        .checked_add(receipt.gst_cents)
        .ok_or(LedgerError::ArithmeticOverflow)?;

    let computed_total_cents = gross
        .checked_sub(receipt.discount_cents)
        .ok_or(LedgerError::InvalidAmount)?;

    if computed_total_cents == receipt.reported_total_cents {
        return Ok(ReceiptVerification::Matched {
            computed_total_cents,
        });
    }

    let delta_i128 = i128::from(computed_total_cents) - i128::from(receipt.reported_total_cents);
    let delta_cents = i64::try_from(delta_i128).map_err(|_| LedgerError::ArithmeticOverflow)?;

    Ok(ReceiptVerification::Mismatch {
        computed_total_cents,
        reported_total_cents: receipt.reported_total_cents,
        delta_cents,
    })
}
