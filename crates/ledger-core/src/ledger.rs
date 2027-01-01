use std::collections::{BTreeMap, BTreeSet};

use crate::error::LedgerError;
use crate::splitting::{CycleSplitInput, compute_cycle_shares, fair_rotation_slot_share};
use crate::types::{
    ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim, Plan, PlanMember,
    PlanStatus, RoundingMode,
};

/// Input parameters for generating a recurring cycle's member debit entries.
#[derive(Debug, Clone, Copy)]
pub struct CycleDebitRequest<'a> {
    pub plan: &'a Plan,
    pub members: &'a [PlanMember],
    pub cycle_id: &'a str,
    pub cycle_key: &'a str,
    pub cycle_index: u64,
    pub created_at: &'a str,
}

/// Spec-compatible alias for [`CycleDebitRequest`].
pub type CycleDebitSpec<'a> = CycleDebitRequest<'a>;

/// Host or member action applied to a pending payment claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimAction {
    Confirm,
    Reject,
    Cancel,
}

/// Result of transitioning a payment claim, including any emitted ledger entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimTransition {
    pub updated_claim: PaymentClaim,
    pub ledger_entry: Option<LedgerEntry>,
}

/// Computes deterministic per-member net balances from an append-only ledger journal.
///
/// Positive balances indicate arrears owed by the member; negative balances indicate credit.
/// Callers are expected to pass ledger entries scoped to a single plan.
pub fn compute_member_balances(
    entries: &[LedgerEntry],
) -> Result<BTreeMap<String, i64>, LedgerError> {
    let mut balances: BTreeMap<String, i64> = BTreeMap::new();

    for entry in entries {
        let apply_delta = |current: i64| -> Result<i64, LedgerError> {
            match entry.kind {
                LedgerEntryKind::Debit | LedgerEntryKind::OneOffDebit => {
                    if entry.amount_cents <= 0 {
                        return Err(LedgerError::InvalidAmount);
                    }
                    current
                        .checked_add(entry.amount_cents)
                        .ok_or(LedgerError::ArithmeticOverflow)
                }
                LedgerEntryKind::PaymentConfirmed | LedgerEntryKind::CreditPrepay => {
                    if entry.amount_cents <= 0 {
                        return Err(LedgerError::InvalidAmount);
                    }
                    current
                        .checked_sub(entry.amount_cents)
                        .ok_or(LedgerError::ArithmeticOverflow)
                }
                LedgerEntryKind::Adjustment => {
                    if entry.amount_cents == 0 {
                        return Err(LedgerError::InvalidAmount);
                    }
                    current
                        .checked_add(entry.amount_cents)
                        .ok_or(LedgerError::ArithmeticOverflow)
                }
            }
        };

        match balances.get_mut(&entry.member_user_id) {
            Some(slot) => *slot = apply_delta(*slot)?,
            None => {
                let updated = apply_delta(0)?;
                balances.insert(entry.member_user_id.clone(), updated);
            }
        }
    }

    Ok(balances)
}

/// Builds deterministic cycle debit ledger entries for active non-host members of a plan.
pub fn build_cycle_debits(
    req: &CycleDebitRequest<'_>,
    mut id_factory: impl FnMut(&str) -> String,
) -> Result<Vec<LedgerEntry>, LedgerError> {
    if req.plan.status != PlanStatus::Active {
        return Ok(Vec::new());
    }

    let billable_member_ids: Vec<&str> = req
        .members
        .iter()
        .filter(|member| {
            member.plan_id == req.plan.id
                && member.status == MemberStatus::Active
                && member.user_id != req.plan.host_user_id
        })
        .map(|member| member.user_id.as_str())
        .collect();

    let split = compute_cycle_shares(&CycleSplitInput {
        total_cents: req.plan.total_cents,
        billable_member_ids: &billable_member_ids,
        host_participates: req.plan.host_participates,
        rounding_mode: req.plan.rounding_mode,
        cycle_index: req.cycle_index,
        split_seats: req.plan.split_seats,
    })?;

    let mut debits = Vec::with_capacity(split.shares.len());
    for (user_id, share) in split.shares {
        if share == 0 {
            continue;
        }
        let amount_cents = i64::try_from(share).map_err(|_| LedgerError::ArithmeticOverflow)?;
        debits.push(LedgerEntry {
            id: id_factory(&user_id),
            plan_id: req.plan.id.clone(),
            cycle_id: Some(req.cycle_id.to_owned()),
            member_user_id: user_id,
            kind: LedgerEntryKind::Debit,
            amount_cents,
            note: Some(req.cycle_key.to_owned()),
            actor_user_id: req.plan.host_user_id.clone(),
            created_at: req.created_at.to_owned(),
        });
    }

    Ok(debits)
}

/// Estimates the per-member share in cents for `plan` given its current `members`,
/// returning `None` when the plan has zero amount, invalid seats, or no billable slots.
pub fn preview_member_share_cents(plan: &Plan, members: &[PlanMember]) -> Option<u64> {
    if plan.total_cents == 0 || plan.split_seats == Some(0) {
        return None;
    }

    let unique_billable: BTreeSet<&str> = members
        .iter()
        .filter(|m| {
            m.plan_id == plan.id
                && m.status == MemberStatus::Active
                && m.user_id != plan.host_user_id
        })
        .map(|m| m.user_id.as_str())
        .collect();
    let billable_count = u64::try_from(unique_billable.len()).ok()?;

    if plan.split_seats.is_none() && billable_count == 0 {
        return None;
    }

    let active_slots = billable_count.checked_add(u64::from(plan.host_participates))?;
    let slot_count = active_slots.max(u64::from(plan.split_seats.unwrap_or(0)));
    if slot_count == 0 {
        return None;
    }

    match plan.rounding_mode {
        RoundingMode::HostSafeCeil => Some(plan.total_cents.div_ceil(slot_count)),
        RoundingMode::FairRotation => {
            let slot_idx = u64::from(plan.host_participates) % slot_count;
            fair_rotation_slot_share(plan.total_cents, slot_count, plan.cycle_count, slot_idx).ok()
        }
    }
}

/// Validates that a new payment claim has a non-blank member ID, a positive `i64`-representable
/// amount, and no pending duplicate.
///
/// Callers are expected to pass existing claims scoped to a single plan.
pub fn validate_new_claim(
    existing_claims: &[PaymentClaim],
    member_user_id: &str,
    amount_cents: u64,
) -> Result<(), LedgerError> {
    if member_user_id.trim().is_empty() {
        return Err(LedgerError::InvalidMember);
    }
    if amount_cents == 0 || i64::try_from(amount_cents).is_err() {
        return Err(LedgerError::InvalidAmount);
    }

    let has_pending = existing_claims.iter().any(|claim| {
        claim.member_user_id == member_user_id && claim.status == ClaimStatus::Pending
    });
    if has_pending {
        return Err(LedgerError::DuplicatePendingClaim);
    }

    Ok(())
}

/// Applies an authorized state transition to a pending payment claim, emitting a payment entry on confirmation.
pub fn transition_claim(
    claim: &PaymentClaim,
    action: ClaimAction,
    actor_user_id: &str,
    host_user_id: &str,
    now_iso: &str,
    ledger_entry_id: String,
) -> Result<ClaimTransition, LedgerError> {
    if claim.status != ClaimStatus::Pending {
        return Err(LedgerError::ClaimNotPending);
    }
    if actor_user_id.trim().is_empty() || host_user_id.trim().is_empty() {
        return Err(LedgerError::Unauthorized);
    }

    let is_authorized = match action {
        ClaimAction::Confirm | ClaimAction::Reject => {
            actor_user_id == host_user_id && actor_user_id != claim.member_user_id
        }
        ClaimAction::Cancel => {
            actor_user_id == host_user_id || actor_user_id == claim.member_user_id
        }
    };
    if !is_authorized {
        return Err(LedgerError::Unauthorized);
    }

    let (next_status, ledger_entry) = match action {
        ClaimAction::Confirm => {
            if claim.amount_cents == 0 {
                return Err(LedgerError::InvalidAmount);
            }
            let amount_cents =
                i64::try_from(claim.amount_cents).map_err(|_| LedgerError::InvalidAmount)?;
            let entry = LedgerEntry {
                id: ledger_entry_id,
                plan_id: claim.plan_id.clone(),
                cycle_id: None,
                member_user_id: claim.member_user_id.clone(),
                kind: LedgerEntryKind::PaymentConfirmed,
                amount_cents,
                note: Some(format!("claim:{}", claim.id)),
                actor_user_id: host_user_id.to_owned(),
                created_at: now_iso.to_owned(),
            };
            (ClaimStatus::Confirmed, Some(entry))
        }
        ClaimAction::Reject => (ClaimStatus::Rejected, None),
        ClaimAction::Cancel => (ClaimStatus::Cancelled, None),
    };

    let mut updated_claim = claim.clone();
    updated_claim.status = next_status;
    updated_claim.reviewed_by = Some(actor_user_id.to_owned());
    updated_claim.reviewed_at = Some(now_iso.to_owned());

    Ok(ClaimTransition {
        updated_claim,
        ledger_entry,
    })
}
