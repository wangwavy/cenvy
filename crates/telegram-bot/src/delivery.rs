//! Sends the queued bills and reminders, and decides what happens to one that fails.

use std::collections::BTreeSet;

use storage::{OutboxMessageRecord, OutboxOutcome, SqlExecutor};

use crate::billing::{
    missed_bill_notice, render_billing_card, render_missed_bill_notice, render_private_bill,
};
use crate::claims::render_queued_claim;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{escape_html, month_label};
use crate::group_events::tell_hosts_group_is_closed;
use crate::members::member_name;
use crate::outgoing::tell_host;
use crate::remind::{QueuedReminder, render_queued_reminder};
use crate::scheduler::{ScheduledTickOptions, TickStats};
use crate::telegram_api::{TelegramApi, TelegramApiError};

const MIN_OUTBOX_BATCH: usize = 1;
const MAX_OUTBOX_BATCH: usize = 25;
/// Longer than a worst-case batch (25 sends at the 30-second client timeout), so a message that is
/// still being sent is never handed to another tick.
const OUTBOX_LEASE_SECS: i64 = 15 * 60;
/// Stand-in status for a queued message that cannot even be read back.
const INVALID_PAYLOAD: u16 = 1;
const BASE_BACKOFF_SECS: i64 = 60;
const MAX_BACKOFF_SECS: i64 = 3_600;
/// How long to keep trying while the network or Telegram itself is down. A bill has to arrive even
/// after a long outage, but a reminder from yesterday is of no use.
const BILL_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;
const REMINDER_MAX_AGE_SECS: i64 = 24 * 60 * 60;
/// How often a bill is sent when Telegram never says whether it arrived. Each try may be one more
/// copy in the chat.
const MAX_UNSURE_SENDS: u32 = 3;

/// What a queued message comes to at the moment it is sent.
pub(crate) enum Current {
    Send(String),
    /// More has to be found out first.
    Later,
    /// There is no reason to send it any more.
    Drop,
}

impl Current {
    fn send_or_drop(payload: Option<String>) -> Self {
        payload.map_or(Self::Drop, Self::Send)
    }
}

/// Sends the messages that are due, leasing them first and saving each outcome right after its
/// send, so that stopping at any point repeats one bill at most and never a reminder.
pub(crate) async fn drain_outbox<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    options: ScheduledTickOptions,
    stats: &mut TickStats,
    lookups_left: &mut usize,
) -> Result<(), BotError> {
    let batch_limit = options.max_batch.clamp(MIN_OUTBOX_BATCH, MAX_OUTBOX_BATCH);
    let lease_until_iso = ctx.iso_plus_secs(OUTBOX_LEASE_SECS);
    let mut due = ctx
        .repo
        .claim_due_outbox_with_lease(ctx.now_iso, &lease_until_iso, batch_limit)
        .await?;

    if due.is_empty() {
        return Ok(());
    }
    let mut closed_groups = ctx.repo.list_closed_groups().await?;
    let mut blocked = BTreeSet::new();
    let mut first_error = None;
    for idx in 0..due.len() {
        let msg = due[idx].clone();
        let payload = match current_payload(ctx, &msg, lookups_left).await {
            Ok(Current::Send(payload)) => payload,
            Ok(Current::Later) => {
                if is_too_old(ctx, &msg) {
                    stats.outbox_failed += 1;
                    save_outcome(
                        ctx,
                        OutboxOutcome::Reschedule {
                            id: msg.id.clone(),
                            next_attempt_at: ctx.iso_plus_secs(MAX_BACKOFF_SECS),
                            error: "expired while waiting for presence lookups".to_owned(),
                            unsure: false,
                            mark_failed: true,
                        },
                    )
                    .await?;
                } else {
                    // Delay briefly so deferred `missed:` rows don't head-of-line starve bills.
                    let later_at = ctx.iso_plus_secs(BASE_BACKOFF_SECS);
                    release_rest(ctx, &due[idx..=idx], &later_at).await?;
                }
                continue;
            }
            Ok(Current::Drop) => {
                let id = msg.id.clone();
                save_outcome(ctx, OutboxOutcome::Drop { id }).await?;
                continue;
            }
            Err(err) => {
                // One plan that can't be read must not hold up the others.
                let mark_failed = is_too_old(ctx, &msg);
                if mark_failed {
                    stats.outbox_failed += 1;
                } else {
                    stats.outbox_retried += 1;
                }
                let outcome = OutboxOutcome::Reschedule {
                    id: msg.id.clone(),
                    next_attempt_at: ctx.iso_plus_secs(MAX_BACKOFF_SECS),
                    error: err.to_string(),
                    unsure: false,
                    mark_failed,
                };
                save_outcome(ctx, outcome).await?;
                first_error = first_error.or(Some(err));
                continue;
            }
        };
        if is_reminder(&msg) {
            ctx.repo.close_before_sending(&msg.id).await?;
        }
        let parsed_payload = serde_json::from_str::<serde_json::Value>(&payload);
        let failed_topic_id = parsed_payload
            .as_ref()
            .ok()
            .and_then(|v| v["message_thread_id"].as_i64());
        let result = match parsed_payload {
            Ok(payload) => ctx.api.raw_call(&msg.method, &payload).await,
            Err(err) => Err(TelegramApiError {
                status_code: INVALID_PAYLOAD,
                description: format!("invalid payload_json: {err}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            }),
        };
        let err = match result {
            Ok(sent) => {
                stats.outbox_sent += 1;
                let mut outcomes = vec![OutboxOutcome::Sent {
                    id: msg.id.clone(),
                    now_iso: ctx.now_iso.to_owned(),
                }];
                outcomes.extend(billing_card_posted(&msg, &sent));
                if closed_groups.contains(&msg.chat_id) {
                    if let Err(err) = ctx
                        .repo
                        .set_group_closed(&msg.chat_id, false, ctx.now_iso)
                        .await
                    {
                        first_error = first_error.or(Some(err.into()));
                    } else {
                        closed_groups.remove(&msg.chat_id);
                    }
                }
                if let Err(err) = ctx
                    .repo
                    .apply_outbox_outcomes_and_disable_dms(&outcomes, &[], ctx.now_iso)
                    .await
                {
                    let _ = release_rest(ctx, &due[idx + 1..], ctx.now_iso).await;
                    return Err(err.into());
                }
                continue;
            }
            Err(err) => err,
        };

        // The plan's topic was deleted or closed. Send this to the group's main chat instead.
        if err.is_topic_gone() {
            match forget_topic(ctx, &msg.dedupe_key, failed_topic_id).await {
                Ok(true) => {
                    stats.outbox_retried += 1;
                    release_rest(ctx, &due[idx..=idx], ctx.now_iso).await?;
                    continue;
                }
                Ok(false) => {}
                Err(e) => first_error = first_error.or(Some(e)),
            }
        }

        // The group became a supergroup and the bot missed the notice. Move the plans over and
        // update remaining queued rows in this batch so they don't hit the old chat ID again.
        if let Some(new_chat_id) = err.migrate_to_chat_id {
            let new_chat_str = new_chat_id.to_string();
            if new_chat_str != msg.chat_id {
                stats.outbox_retried += 1;
                let outcome = OutboxOutcome::Release {
                    id: msg.id.clone(),
                    next_attempt_at: ctx.now_iso.to_owned(),
                };
                if let Err(e) = save_outcome(ctx, outcome).await {
                    let _ = release_rest(ctx, &due[idx + 1..], ctx.now_iso).await;
                    return Err(e);
                }
                match ctx
                    .repo
                    .migrate_chat(&msg.chat_id, &new_chat_str, ctx.now_iso)
                    .await
                {
                    Ok(_) => {
                        for later in &mut due[idx + 1..] {
                            if later.chat_id == msg.chat_id {
                                later.chat_id = new_chat_str.clone();
                            }
                        }
                    }
                    Err(e) => first_error = first_error.or(Some(e.into())),
                }
                continue;
            }
        }

        let user_blocked = err.is_person_gone() && !msg.chat_id.starts_with('-');
        let newly_blocked: Vec<String> = (user_blocked && blocked.insert(msg.chat_id.clone()))
            .then(|| msg.chat_id.clone())
            .into_iter()
            .collect();
        // A second copy of a reminder is worse than a missing one, so a send that may have gone
        // through is not repeated. A bill is, a few times, because nobody should miss it.
        let unsure = err.is_delivery_unknown();
        let may_have_arrived =
            unsure && (is_reminder(&msg) || msg.unsure.saturating_add(1) >= MAX_UNSURE_SENDS);
        // A bill for a group the bot was removed from waits for the host to add it back.
        let closed_group = is_closed_group(&msg, &err);
        if closed_group && let Err(e) = tell_hosts_group_is_closed(ctx, &msg.chat_id).await {
            first_error = first_error.or(Some(e));
        }
        let tried_enough = msg.attempts.saturating_add(1) >= options.max_attempts;
        let gave_up = if err.is_temporary() || (closed_group && !is_reminder(&msg)) {
            // After a long time switched off, a bill still gets its tries.
            is_too_old(ctx, &msg) && (tried_enough || is_reminder(&msg))
        } else {
            tried_enough
        };
        let mark_failed =
            user_blocked || may_have_arrived || err.status_code == INVALID_PAYLOAD || gave_up;
        if mark_failed {
            stats.outbox_failed += 1;
            if !may_have_arrived || !is_reminder(&msg) {
                log_failed_delivery(ctx, &msg.dedupe_key).await;
            }
            if user_blocked {
                if let Err(e) = queue_missed_bill_notice(ctx, &msg.dedupe_key).await {
                    first_error = first_error.or(Some(e));
                }
            } else if !closed_group
                && let Err(e) = tell_host_of_lost_bill(ctx, &msg.dedupe_key, may_have_arrived).await
            {
                first_error = first_error.or(Some(e));
            }
        } else {
            stats.outbox_retried += 1;
        }
        let retry_in = err
            .retry_after_sec
            .filter(|_| err.is_rate_limited())
            .map_or_else(
                || exponential_backoff_secs(msg.attempts),
                |secs| i64::try_from(secs).unwrap_or(i64::MAX),
            );
        let retry_at = ctx.iso_plus_secs(retry_in);
        let outcome = OutboxOutcome::Reschedule {
            id: msg.id.clone(),
            next_attempt_at: retry_at.clone(),
            error: err.to_string(),
            unsure,
            mark_failed,
        };
        if let Err(e) = ctx
            .repo
            .apply_outbox_outcomes_and_disable_dms(&[outcome], &newly_blocked, ctx.now_iso)
            .await
        {
            let _ = release_rest(ctx, &due[idx + 1..], ctx.now_iso).await;
            return Err(e.into());
        }

        // Telegram asked for a pause, or cannot be reached at all. The others would fare the same.
        if err.is_rate_limited() || err.is_unreachable() {
            let rest = &due[idx + 1..];
            stats.outbox_retried += rest.len();
            release_rest(ctx, rest, &retry_at).await?;
            break;
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Returns whether a group refused a message because the bot is not in it or may not write there.
fn is_closed_group(msg: &OutboxMessageRecord, err: &TelegramApiError) -> bool {
    const REASONS: [&str; 6] = [
        "not enough rights",
        "have no rights",
        "need administrator rights",
        "chat_write_forbidden",
        "chat not found",
        "topic_closed",
    ];
    let refused = err.is_forbidden() || err.is_refused_for(&REASONS);
    refused && msg.chat_id.starts_with('-')
}

/// Sends a plan's messages to the group's main chat from now on. Returns `false` if they already
/// went there.
async fn forget_topic<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dedupe_key: &str,
    failed_topic_id: Option<i64>,
) -> Result<bool, BotError> {
    let mut parts = dedupe_key.split(':');
    let (Some(prefix), Some(id)) = (parts.next(), parts.next()) else {
        return Ok(false);
    };
    let plan_id = if prefix == "claim" {
        let Some(claim) = ctx.repo.get_claim(id).await? else {
            return Ok(false);
        };
        claim.plan_id
    } else {
        id.to_owned()
    };
    let plan = ctx.repo.get_plan(&plan_id).await?;
    let Some(stored_topic) = plan.and_then(|rec| rec.topic_id) else {
        return Ok(false);
    };
    if let Some(failed) = failed_topic_id {
        if stored_topic != failed {
            return Ok(true);
        }
        ctx.repo.leave_plan_topic(&plan_id, failed).await?;
    } else {
        ctx.repo.set_plan_topic(&plan_id, None).await?;
    }
    Ok(true)
}

/// After a private bill came back because its member can't be reached there, sees to it that the
/// host hears about it. The notice leaves out anyone who sees the bill in the group.
async fn queue_missed_bill_notice<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dedupe_key: &str,
) -> Result<(), BotError> {
    let parts: Vec<&str> = dedupe_key.split(':').collect();
    let ["bill_dm", plan_id, cycle_key, user_id] = parts[..] else {
        return Ok(());
    };
    let Some(plan_rec) = ctx.repo.get_plan(plan_id).await? else {
        return Ok(());
    };
    let Some(mut notice) = missed_bill_notice(ctx, &plan_rec.plan, cycle_key).await else {
        return Ok(());
    };
    // A combined notice for the whole cycle that is still waiting will name this person too.
    // Match exact key so a per-user `missed:{plan}:{cycle}:{other_user}` row doesn't suppress us.
    if ctx
        .repo
        .is_exact_message_waiting(&notice.dedupe_key)
        .await?
    {
        return Ok(());
    }
    notice.dedupe_key = format!("{}:{user_id}", notice.dedupe_key);
    ctx.repo
        .record_reminders(&[], &[notice], ctx.now_iso)
        .await?;
    Ok(())
}

/// Tells the host about a bill that is not tried again: Telegram refused it, or never said whether
/// it arrived.
async fn tell_host_of_lost_bill<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dedupe_key: &str,
    may_have_arrived: bool,
) -> Result<(), BotError> {
    let parts: Vec<&str> = dedupe_key.split(':').collect();
    let (plan_id, cycle_key, member) = match parts[..] {
        ["bill", plan_id, cycle_key] => (plan_id, cycle_key, None),
        ["bill_dm", plan_id, cycle_key, user_id] => (plan_id, cycle_key, Some(user_id)),
        _ => return Ok(()),
    };
    let Some(plan_rec) = ctx.repo.get_plan(plan_id).await? else {
        return Ok(());
    };
    let in_group = plan_rec.plan.chat_id.starts_with('-');
    let whom = match member {
        // The group has the same bill.
        Some(_) if in_group => return Ok(()),
        Some(user_id) => escape_html(&member_name(ctx, plan_id, user_id).await),
        None if in_group => "the group".to_owned(),
        None => "you".to_owned(),
    };
    let bill = format!(
        "the {} bill for <b>{}</b>",
        month_label(cycle_key),
        escape_html(&plan_rec.plan.name)
    );
    let text = if may_have_arrived {
        format!("⚠️ Telegram never confirmed that {bill} reached {whom}. Please check that it did.")
    } else {
        format!("⚠️ Telegram didn't accept {bill} for {whom}. Use 🔔 Remind to ask for the money.")
    };
    tell_host(ctx, &plan_rec, text).await;
    Ok(())
}

async fn save_outcome<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    outcome: OutboxOutcome,
) -> Result<(), BotError> {
    ctx.repo
        .apply_outbox_outcomes_and_disable_dms(&[outcome], &[], ctx.now_iso)
        .await?;
    Ok(())
}

/// Puts leased messages that were not tried back in the queue.
async fn release_rest<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    rest: &[OutboxMessageRecord],
    next_attempt_at: &str,
) -> Result<(), BotError> {
    let outcomes: Vec<OutboxOutcome> = rest
        .iter()
        .map(|msg| OutboxOutcome::Release {
            id: msg.id.clone(),
            next_attempt_at: next_attempt_at.to_owned(),
        })
        .collect();
    ctx.repo
        .apply_outbox_outcomes_and_disable_dms(&outcomes, &[], ctx.now_iso)
        .await?;
    Ok(())
}

/// Writes a queued message from the current data, because payments, names and even the whole debt
/// may have changed since it was queued.
async fn current_payload<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &OutboxMessageRecord,
    lookups_left: &mut usize,
) -> Result<Current, BotError> {
    let parts: Vec<&str> = msg.dedupe_key.split(':').collect();
    let payload = match parts[..] {
        ["bill", plan_id, cycle_key] => {
            render_billing_card(ctx, plan_id, cycle_key, &msg.chat_id).await?
        }
        ["bill_dm", plan_id, cycle_key, user_id] => {
            render_private_bill(ctx, plan_id, cycle_key, user_id).await?
        }
        // Reminders queued by an older version have no date at the end.
        ["rem", plan_id, cycle_id, offset, user_ids, ..] => {
            let reminder = QueuedReminder {
                cycle_id,
                offset,
                user_ids: user_ids.split(',').collect(),
                chat_id: &msg.chat_id,
                queued_at: &msg.created_at,
                is_group: true,
            };
            render_queued_reminder(ctx, plan_id, reminder).await?
        }
        ["rem_dm", plan_id, cycle_id, user_id, offset, ..] => {
            let reminder = QueuedReminder {
                cycle_id,
                offset,
                user_ids: vec![user_id],
                chat_id: user_id,
                queued_at: &msg.created_at,
                is_group: false,
            };
            render_queued_reminder(ctx, plan_id, reminder).await?
        }
        ["missed", plan_id, cycle_key] => {
            return render_missed_bill_notice(ctx, plan_id, cycle_key, None, lookups_left).await;
        }
        ["missed", plan_id, cycle_key, user_id] => {
            let only = Some(user_id);
            return render_missed_bill_notice(ctx, plan_id, cycle_key, only, lookups_left).await;
        }
        ["claim", claim_id, ..] => render_queued_claim(ctx, claim_id, &msg.chat_id).await?,
        _ => Some(msg.payload_json.clone()),
    };
    Ok(Current::send_or_drop(payload))
}

fn is_reminder(msg: &OutboxMessageRecord) -> bool {
    msg.dedupe_key.starts_with("rem")
}

fn is_too_old<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &OutboxMessageRecord,
) -> bool {
    let max_age = if is_reminder(msg) {
        REMINDER_MAX_AGE_SECS
    } else {
        BILL_MAX_AGE_SECS
    };
    msg.created_at <= ctx.iso_plus_secs(-max_age)
}

/// Recognizes a delivered group billing card, so later payments can update that message.
fn billing_card_posted(
    msg: &OutboxMessageRecord,
    sent: &serde_json::Value,
) -> Option<OutboxOutcome> {
    let (plan_id, cycle_key) = msg.dedupe_key.strip_prefix("bill:")?.split_once(':')?;
    let message_id = sent["message_id"]
        .as_i64()
        .filter(|&id| id > 0 && msg.chat_id.starts_with('-'))?;
    Some(OutboxOutcome::BillingCardPosted {
        plan_id: plan_id.to_owned(),
        cycle_key: cycle_key.to_owned(),
        message_id,
    })
}

/// Notes a bill or reminder that was given up on in the plan's activity log.
async fn log_failed_delivery<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dedupe_key: &str,
) {
    let parts: Vec<&str> = dedupe_key.split(':').collect();
    let (event, plan_id, member) = match parts[..] {
        ["bill", plan_id, ..] => ("bill_failed", plan_id, None),
        ["bill_dm", plan_id, _, member, ..] => ("bill_failed", plan_id, Some(member)),
        ["rem", plan_id, ..] => ("reminder_failed", plan_id, None),
        ["rem_dm", plan_id, _, member, ..] => ("reminder_failed", plan_id, Some(member)),
        _ => return,
    };
    log_plan_activity(ctx, plan_id, event, None, member, None, None).await;
}

fn exponential_backoff_secs(attempts: u32) -> i64 {
    let shift = attempts.min(6);
    BASE_BACKOFF_SECS
        .saturating_mul(1_i64 << shift)
        .min(MAX_BACKOFF_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_backoff_doubles_and_caps_at_one_hour() {
        assert_eq!(exponential_backoff_secs(0), 60);
        assert_eq!(exponential_backoff_secs(1), 120);
        assert_eq!(exponential_backoff_secs(2), 240);
        assert_eq!(exponential_backoff_secs(3), 480);
        assert_eq!(exponential_backoff_secs(4), 960);
        assert_eq!(exponential_backoff_secs(5), 1_920);
        assert_eq!(exponential_backoff_secs(6), 3_600);
        assert_eq!(exponential_backoff_secs(10), 3_600);
        assert_eq!(exponential_backoff_secs(u32::MAX), 3_600);
    }
}
