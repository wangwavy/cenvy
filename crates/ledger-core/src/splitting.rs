use std::collections::BTreeMap;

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
