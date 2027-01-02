use std::collections::{BTreeMap, BTreeSet};

use crate::calendar::CivilDate;
use crate::types::{ClaimStatus, PaymentClaim, Plan, PlanMember, PlanStatus, ReminderTone};

/// Reference metadata for the latest billing cycle under reminder evaluation.
#[derive(Debug, Clone, Copy)]
pub struct CycleRef<'a> {
    pub id: &'a str,
    pub due_date: CivilDate,
}

/// Input parameters for evaluating polite escalating payment reminders for a plan.
#[derive(Debug, Clone, Copy)]
pub struct ReminderEvalInput<'a> {
    pub plan: &'a Plan,
    pub latest_cycle: CycleRef<'a>,
    pub members: &'a [PlanMember],
    pub balances: &'a BTreeMap<String, i64>,
    pub pending_claims: &'a [PaymentClaim],
    /// The day each current debt began. See [`crate::debts_since`].
    pub debts_since: &'a BTreeMap<String, CivilDate>,
    pub sent_offsets: &'a BTreeSet<(String, u16)>,
    pub today_sgt: CivilDate,
}

/// Scheduled reminder action to send to a single overdue plan member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderAction {
    pub plan_id: String,
    pub cycle_id: String,
    pub member_user_id: String,
    pub offset_days: u16,
    pub tone: ReminderTone,
    pub amount_owed_cents: u64,
}

/// Returns how firmly to word a reminder sent `offset` days after the bill.
pub fn tone_for_offset(offset: u16) -> ReminderTone {
    match offset {
        0..=3 => ReminderTone::Gentle,
        4..=7 => ReminderTone::Firm,
        _ => ReminderTone::Final,
    }
}

/// Returns the latest reminder day reached since `due_date`, if any.
pub fn due_reminder_offset(
    reminder_days: &[u16],
    due_date: CivilDate,
    today_sgt: CivilDate,
) -> Option<u16> {
    if today_sgt < due_date {
        return None;
    }
    let elapsed_days = due_date.diff_days(today_sgt);
    reminder_days
        .iter()
        .copied()
        .filter(|&days| i64::from(days) <= elapsed_days)
        .max()
}

/// Returns what a member still has to pay: their balance, less the payments they reported for this
/// plan that the host has not checked yet.
pub fn amount_due(
    plan_id: &str,
    user_id: &str,
    balance_cents: i64,
    pending_claims: &[PaymentClaim],
) -> i64 {
    pending_claims
        .iter()
        .filter(|claim| claim.plan_id == plan_id && claim.member_user_id == user_id)
        .filter(|claim| claim.status == ClaimStatus::Pending)
        .map(|claim| i64::try_from(claim.amount_cents).unwrap_or(i64::MAX))
        .fold(balance_cents, i64::saturating_sub)
}

/// Lists the members who still have to pay and may be reminded today, as `(user_id, cents)` by
/// user ID.
///
/// The host and snoozed members are left out. Paused and removed members stay in, because a debt
/// outlives the membership.
pub fn overdue_members<'a>(
    plan: &Plan,
    members: &'a [PlanMember],
    balances: &BTreeMap<String, i64>,
    pending_claims: &[PaymentClaim],
    today_sgt: CivilDate,
) -> Vec<(&'a str, u64)> {
    let mut members_by_id: BTreeMap<&str, &PlanMember> = BTreeMap::new();
    for member in members.iter().filter(|member| member.plan_id == plan.id) {
        members_by_id
            .entry(member.user_id.as_str())
            .or_insert(member);
    }

    let mut pending_by_user: BTreeMap<&str, u64> = BTreeMap::new();
    for claim in pending_claims {
        if claim.plan_id == plan.id && claim.status == ClaimStatus::Pending {
            let entry = pending_by_user
                .entry(claim.member_user_id.as_str())
                .or_insert(0);
            *entry = entry.saturating_add(claim.amount_cents);
        }
    }

    members_by_id
        .into_values()
        .filter(|member| member.user_id != plan.host_user_id)
        .filter(|member| {
            member
                .snoozed_until_sgt
                .is_none_or(|until| today_sgt >= until)
        })
        .filter_map(|member| {
            let user_id = member.user_id.as_str();
            let balance = balances.get(user_id).copied().unwrap_or(0);
            if balance <= 0 {
                return None;
            }
            let pending = pending_by_user.get(user_id).copied().unwrap_or(0);
            let pending_i64 = i64::try_from(pending).unwrap_or(i64::MAX);
            let due = balance.saturating_sub(pending_i64);
            let due = u64::try_from(due).ok().filter(|&cents| cents > 0)?;
            Some((user_id, due))
        })
        .collect()
}

/// Returns the reminder day one member is on: counted from the bill, or from the day their debt
/// began if that was later. Someone charged by hand today is not overdue since the last bill.
pub fn member_reminder_offset(
    reminder_days: &[u16],
    due_date: CivilDate,
    debt_since: Option<CivilDate>,
    today_sgt: CivilDate,
) -> Option<u16> {
    let start = debt_since.map_or(due_date, |since| since.max(due_date));
    due_reminder_offset(reminder_days, start, today_sgt)
}

/// Evaluates which overdue members should receive a reminder for the latest billing cycle.
///
/// # Preconditions
/// Callers must ensure `input.balances` is scoped to `input.plan.id` and `input.sent_offsets`
/// is scoped to `input.plan.id` / `input.latest_cycle.id`.
pub fn evaluate_reminders(input: &ReminderEvalInput<'_>) -> Vec<ReminderAction> {
    if input.plan.status == PlanStatus::Archived
        || due_reminder_offset(
            &input.plan.reminder_days,
            input.latest_cycle.due_date,
            input.today_sgt,
        )
        .is_none()
    {
        return Vec::new();
    }

    overdue_members(
        input.plan,
        input.members,
        input.balances,
        input.pending_claims,
        input.today_sgt,
    )
    .into_iter()
    .filter_map(|(user_id, amount_owed_cents)| {
        let offset_days = member_reminder_offset(
            &input.plan.reminder_days,
            input.latest_cycle.due_date,
            input.debts_since.get(user_id).copied(),
            input.today_sgt,
        )?;
        let key = (user_id.to_owned(), offset_days);
        // Treat any already-sent offset >= offset_days as sent so lowering reminder_days mid-cycle
        // never regresses to a lower-tier reminder.
        let already_sent = input
            .sent_offsets
            .range(&key..)
            .next()
            .is_some_and(|(uid, _)| uid == &key.0);
        (!already_sent).then(|| ReminderAction {
            plan_id: input.plan.id.clone(),
            cycle_id: input.latest_cycle.id.to_owned(),
            member_user_id: key.0,
            offset_days,
            tone: tone_for_offset(offset_days),
            amount_owed_cents,
        })
    })
    .collect()
}
