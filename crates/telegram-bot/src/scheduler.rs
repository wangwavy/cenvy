//! The regular tick: bills what is due, queues reminders, then sends what is queued.

use std::collections::BTreeMap;

use ledger_core::{
    CivilDate, CycleRef, LedgerEntry, PlanStatus, ReminderAction, ReminderEvalInput,
    advance_cycle_date, compute_member_balances, debts_since, due_reminder_offset,
    evaluate_reminders, sgt_date_and_hour_from_unix_secs, sgt_date_from_utc_rfc3339,
};
use storage::{BillingCycleRecord, PlanRecord, QueuedMessage, ReminderLogEntry, SqlExecutor};

use crate::billing::{ChargeOutcome, charge_cycle, missed_bill_notice};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::delivery::drain_outbox;
use crate::reach::GroupRoll;
use crate::remind::{
    ReminderTarget, load_reminder_targets, newest_billed_month, reached_detail,
    release_reminder_cooldown, start_reminder_cooldown,
};
use crate::telegram_api::TelegramApi;

/// Group membership checks per tick. The rest wait for the next tick, so a large group cannot hold
/// up the bills behind it.
const MAX_MEMBER_LOOKUPS: usize = 25;
/// How long finished messages and old reminder records are kept.
const KEEP_HISTORY_SECS: i64 = 90 * 24 * 60 * 60;

/// Options controlling a single scheduled billing, reminder, and outbox drain tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTickOptions {
    pub billing_hour_sgt: u8,
    pub max_batch: usize,
    pub max_attempts: u32,
}

impl Default for ScheduledTickOptions {
    fn default() -> Self {
        Self {
            billing_hour_sgt: 9,
            max_batch: 20,
            max_attempts: 5,
        }
    }
}

/// Summary counters produced by [`run_scheduled_tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickStats {
    pub cycles_created: usize,
    pub reminders_enqueued: usize,
    pub outbox_sent: usize,
    pub outbox_retried: usize,
    pub outbox_failed: usize,
}

/// Executes an idempotent scheduled billing tick, polite reminder enqueue, and bounded outbox drain.
///
/// Phase A (expired setup session cleanup, due billing cycles, and escalating reminders) runs only
/// once the `Asia/Singapore` hour reaches `options.billing_hour_sgt`. Phase B (outbox drain) runs
/// on every tick with batch size clamped to `1..=25`.
///
/// A plan that fails is skipped so it cannot hold up the others. The first such error is returned
/// once everything else, including the drain, is done.
pub async fn run_scheduled_tick<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    options: ScheduledTickOptions,
) -> Result<TickStats, BotError> {
    let (today_sgt, sgt_hour) = sgt_date_and_hour_from_unix_secs(ctx.now_unix_secs)?;
    let mut stats = TickStats::default();
    let mut first_error = None;
    // Bound presence lookups to options.max_batch (capped at MAX_MEMBER_LOOKUPS) so Workers
    // invocations (max_batch = 12..=15) stay strictly within the 50-subrequest budget.
    let lookup_cap = options.max_batch.clamp(1, MAX_MEMBER_LOOKUPS);
    let mut lookups_left = lookup_cap;

    if sgt_hour >= options.billing_hour_sgt {
        let old_iso = ctx.iso_plus_secs(-KEEP_HISTORY_SECS);
        let purged = ctx.repo.purge_expired(ctx.now_iso, &old_iso).await;
        first_error = purged.err().map(BotError::from);

        match ctx.repo.list_due_active_plans(today_sgt).await {
            Ok(plans) => {
                for plan_rec in plans {
                    let billed = match plan_rec {
                        Ok(plan_rec) => bill_due_plan(ctx, &plan_rec, today_sgt).await,
                        Err(err) => Err(err.into()),
                    };
                    match billed {
                        Ok(billed) => stats.cycles_created += usize::from(billed),
                        Err(err) => first_error = first_error.or(Some(err)),
                    }
                }
            }
            Err(err) => first_error = first_error.or(Some(err.into())),
        }

        let candidates = ctx
            .repo
            .list_reminder_candidate_plans_and_cycles(today_sgt)
            .await;
        match candidates {
            Ok(candidates) => {
                for candidate in candidates {
                    let reminded = match candidate {
                        Ok((plan_rec, cycle)) => {
                            remind_plan(
                                ctx,
                                &plan_rec,
                                &cycle,
                                today_sgt,
                                &mut lookups_left,
                                lookup_cap,
                            )
                            .await
                        }
                        Err(err) => Err(err.into()),
                    };
                    match reminded {
                        Ok(reminded) => stats.reminders_enqueued += reminded,
                        Err(err) => first_error = first_error.or(Some(err)),
                    }
                }
            }
            Err(err) => first_error = first_error.or(Some(err.into())),
        }
    }

    let drained = drain_outbox(ctx, options, &mut stats, &mut lookups_left).await;
    first_error.or(drained.err()).map_or(Ok(stats), Err)
}

/// Most bills sent at once for a plan that was forgotten while the bot was off.
const MAX_CATCH_UP_BILLS: usize = 120;

/// Bills what a plan should have billed on earlier days, and returns the plan as it is then.
///
/// The bot may have been off. A change the host makes before the next tick is meant for the bills
/// that follow, so it must not touch or drop these.
pub(crate) async fn catch_up<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    mut record: PlanRecord,
) -> Result<PlanRecord, BotError> {
    let today = ctx.today_sgt();
    for _ in 0..MAX_CATCH_UP_BILLS {
        let due_date = record.plan.next_bill_date;
        if record.plan.status != PlanStatus::Active || due_date >= today {
            break;
        }
        bill_due_plan(ctx, &record, today).await?;
        let Some(updated) = ctx.repo.get_plan(&record.plan.id).await? else {
            break;
        };
        record = updated;
        if record.plan.next_bill_date == due_date {
            break;
        }
    }
    Ok(record)
}

/// Bills one due plan and queues its cards. Returns whether a new cycle was created.
async fn bill_due_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
    today_sgt: CivilDate,
) -> Result<bool, BotError> {
    let plan = &plan_rec.plan;
    let due_date = plan.next_bill_date;
    let following = |date| advance_cycle_date(plan.anchor_day, date, plan.cadence);

    let mut next = due_date;
    match charge_cycle(ctx, &plan.id, due_date, following(due_date)?).await? {
        ChargeOutcome::Charged => return Ok(true),
        // The host changed something at this very moment. The next tick bills the new details.
        ChargeOutcome::Changed => return Ok(false),
        ChargeOutcome::NoMembers => {
            // Skip the past so that joining months later never brings a pile of old bills.
            while next < today_sgt {
                next = following(next)?;
            }
        }
        ChargeOutcome::AlreadyBilled => {
            // This month was already billed (the date can be moved back by hand), so step past it. Leaving the date
            // in place would hit the same duplicate on every tick and never bill again.
            let billed = ctx.repo.list_billed_cycle_keys(&plan.id).await?;
            while billed.contains(&next.cycle_key()) {
                next = following(next)?;
            }
        }
    }
    if next != due_date {
        ctx.repo
            .move_next_bill_date(&plan.id, due_date, next, ctx.now_iso)
            .await?;
    }
    Ok(false)
}

/// Works out which reminders a plan still has to send today, and the debts they are about.
async fn reminders_due<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
    cycle: &BillingCycleRecord,
    today_sgt: CivilDate,
) -> Result<(Vec<ReminderAction>, Vec<LedgerEntry>), BotError> {
    let plan = &plan_rec.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let pending_claims = ctx.repo.list_pending_claims(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    let debts_since = debts_since(&entries)?;
    // A reminder about an older debt says nothing about one that began after it.
    let mut sent = ctx.repo.list_sent_reminder_offsets(&cycle.id).await?;
    sent.retain(|(uid, _), sent_at| {
        let sent_on = sgt_date_from_utc_rfc3339(sent_at).ok();
        debts_since
            .get(uid)
            .is_none_or(|&since| sent_on.is_none_or(|on| on >= since))
    });
    let actions = evaluate_reminders(&ReminderEvalInput {
        plan,
        latest_cycle: CycleRef {
            id: &cycle.id,
            due_date: cycle.due_date,
        },
        members: &members,
        balances: &compute_member_balances(&entries)?,
        pending_claims: &pending_claims,
        debts_since: &debts_since,
        sent_offsets: &sent.into_keys().collect(),
        today_sgt,
    });
    Ok((actions, entries))
}

/// Queues the reminders due today for one plan. Returns how many members they cover.
async fn remind_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
    cycle: &BillingCycleRecord,
    today_sgt: CivilDate,
    lookups_left: &mut usize,
    lookup_cap: usize,
) -> Result<usize, BotError> {
    let plan = &plan_rec.plan;
    if due_reminder_offset(&plan.reminder_days, cycle.due_date, today_sgt).is_none() {
        return Ok(0);
    }
    let (mut actions, mut entries) = reminders_due(ctx, plan_rec, cycle, today_sgt).await?;
    if actions.is_empty() {
        return Ok(0);
    }
    // A plan that doesn't fit in this tick waits whole for the next one, so its people get one
    // round of reminders and not two.
    let mut roll = GroupRoll::load(ctx, &plan.chat_id).await?;
    if let Some(roll) = &mut roll {
        roll.try_closed_group_again(ctx);
        let unknown: Vec<&str> = actions
            .iter()
            .map(|action| action.member_user_id.as_str())
            .filter(|uid| roll.known(ctx, uid).is_none())
            .collect();
        if *lookups_left < unknown.len() && *lookups_left < lookup_cap {
            return Ok(0);
        }
        roll.check_all(ctx, &unknown, lookups_left).await;
        // Somebody may have paid while Telegram was being asked.
        if !unknown.is_empty() {
            (actions, entries) = reminders_due(ctx, plan_rec, cycle, today_sgt).await?;
        }
    }
    // The host may have just used the Remind button. Anyone it missed is picked up next time.
    if actions.is_empty() || !start_reminder_cooldown(ctx, &plan.id).await? {
        return Ok(0);
    }

    let owed: Vec<(&str, u64)> = actions
        .iter()
        .map(|a| (a.member_user_id.as_str(), a.amount_owed_cents))
        .collect();
    let targets = load_reminder_targets(ctx, &plan.id, &owed).await?;
    let is_group_plan = plan.chat_id.starts_with('-');

    // People whose debts began on different days are on different reminders.
    let mut anyone_missed = false;
    let mut rounds: BTreeMap<(u16, String), Vec<(&ReminderTarget, bool)>> = BTreeMap::new();
    for (action, target) in actions.iter().zip(&targets) {
        let in_group = match &roll {
            None => false,
            Some(roll) => match roll.known(ctx, &target.user_id) {
                Some(found) => found.may_be_in(),
                // A very large plan. Everyone left out here is still due once the cooldown ends.
                None => continue,
            },
        };
        if in_group || target.dm_enabled {
            let month = newest_billed_month(&entries, &target.user_id, &cycle.cycle_key);
            rounds
                .entry((action.offset_days, month.to_owned()))
                .or_default()
                .push((target, in_group));
        } else {
            anyone_missed = true;
        }
    }

    let mut messages = Vec::new();
    if anyone_missed {
        messages.extend(missed_bill_notice(ctx, plan, &cycle.cycle_key).await);
    }
    let mut logs = Vec::new();
    let (mut group_count, mut dm_count, mut both) = (0, 0, 0);
    for ((offset, _), members) in &rounds {
        // The text is written when it is sent, from what is true by then.
        let mut queue = |dedupe_key: String, chat_id: &str| {
            messages.push(QueuedMessage {
                id: ctx.ids.next_id("obx"),
                dedupe_key,
                chat_id: chat_id.to_owned(),
                method: "sendMessage".to_owned(),
                payload_json: String::new(),
                next_attempt_at: ctx.now_iso.to_owned(),
            });
        };

        let in_group: Vec<&str> = members
            .iter()
            .filter(|(_, in_group)| *in_group)
            .map(|(target, _)| target.user_id.as_str())
            .collect();
        if !in_group.is_empty() {
            let ids = in_group.join(",");
            let key = format!("rem:{}:{}:{offset}:{ids}:{today_sgt}", plan.id, cycle.id);
            queue(key, &plan.chat_id);
        }
        for &(target, in_group) in members {
            let uid = &target.user_id;
            if target.dm_enabled {
                let key = format!("rem_dm:{}:{}:{uid}:{offset}:{today_sgt}", plan.id, cycle.id);
                queue(key, uid);
            }
            group_count += usize::from(in_group);
            dm_count += usize::from(target.dm_enabled);
            both += usize::from(in_group && target.dm_enabled);
            logs.push(ReminderLogEntry {
                plan_id: plan.id.clone(),
                cycle_id: cycle.id.clone(),
                member_user_id: uid.clone(),
                offset_days: *offset,
            });
        }
    }
    // Someone who could not be reached at all stays due, so they are reminded once they join the
    // group or start the bot.
    if !messages.is_empty() {
        ctx.repo
            .record_reminders(&logs, &messages, ctx.now_iso)
            .await?;
    }
    if logs.is_empty() {
        release_reminder_cooldown(ctx, &plan.id).await?;
        return Ok(0);
    }

    let detail = if is_group_plan {
        reached_detail(group_count, dm_count, both)
    } else {
        format!("DM: {dm_count}")
    };
    log_plan_activity(
        ctx,
        &plan.id,
        "reminder_sent",
        None,
        None,
        None,
        Some(format!("auto · {detail}")),
    )
    .await;
    Ok(logs.len())
}
