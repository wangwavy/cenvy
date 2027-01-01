use std::collections::{BTreeMap, BTreeSet};

use crate::calendar::CivilDate;
use crate::types::{ClaimStatus, PaymentClaim, Plan, PlanMember, PlanStatus, ReminderTone};

/// Reference metadata for the latest billing cycle under reminder evaluation.
#[derive(Debug, Clone, Copy)]
pub struct CycleRef<'a> {
    pub id: &'a str,
    pub cycle_key: &'a str,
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

fn tone_for_offset(offset: u16) -> ReminderTone {
    match offset {
        0..=3 => ReminderTone::Gentle,
        4..=7 => ReminderTone::Firm,
        _ => ReminderTone::Final,
    }
}

/// Evaluates which overdue members should receive a reminder for the latest billing cycle.
///
/// # Preconditions
/// Callers must ensure `input.balances` is scoped to `input.plan.id` and `input.sent_offsets`
/// is scoped to `input.plan.id` / `input.latest_cycle.id`.
pub fn evaluate_reminders(input: &ReminderEvalInput<'_>) -> Vec<ReminderAction> {
    if input.plan.status == PlanStatus::Archived
        || input.today_sgt < input.latest_cycle.due_date
        || input.plan.reminder_days.is_empty()
    {
        return Vec::new();
    }

    let elapsed_days = input.latest_cycle.due_date.diff_days(input.today_sgt);
    let Some(offset) = input
        .plan
        .reminder_days
        .iter()
        .copied()
        .filter(|&days| i64::from(days) <= elapsed_days)
        .max()
    else {
        return Vec::new();
    };

    let tone = tone_for_offset(offset);
    let pending_member_ids: BTreeSet<&str> = input
        .pending_claims
        .iter()
        .filter(|claim| claim.plan_id == input.plan.id && claim.status == ClaimStatus::Pending)
        .map(|claim| claim.member_user_id.as_str())
        .collect();

    let sent_offsets_ref: BTreeSet<(&str, u16)> = input
        .sent_offsets
        .iter()
        .map(|(user_id, days)| (user_id.as_str(), *days))
        .collect();

    let mut members_by_id: BTreeMap<&str, &PlanMember> = BTreeMap::new();
    for member in input
        .members
        .iter()
        .filter(|member| member.plan_id == input.plan.id)
    {
        members_by_id
            .entry(member.user_id.as_str())
            .or_insert(member);
    }

    let mut actions = Vec::new();
    for member in members_by_id.into_values() {
        if member.user_id == input.plan.host_user_id {
            continue;
        }

        let balance = input.balances.get(&member.user_id).copied().unwrap_or(0);
        if balance <= 0 {
            continue;
        }
        let Ok(amount_owed_cents) = u64::try_from(balance) else {
            continue;
        };

        if pending_member_ids.contains(member.user_id.as_str()) {
            continue;
        }

        if member
            .snoozed_until_sgt
            .is_some_and(|until| input.today_sgt < until)
        {
            continue;
        }

        if sent_offsets_ref.contains(&(member.user_id.as_str(), offset)) {
            continue;
        }

        actions.push(ReminderAction {
            plan_id: input.plan.id.clone(),
            cycle_id: input.latest_cycle.id.to_owned(),
            member_user_id: member.user_id.clone(),
            offset_days: offset,
            tone,
            amount_owed_cents,
        });
    }

    actions
}
