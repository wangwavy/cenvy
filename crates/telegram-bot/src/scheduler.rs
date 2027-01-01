use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    CycleDebitRequest, CycleRef, MemberStatus, ReminderEvalInput, advance_cycle_date,
    build_cycle_debits, compute_member_balances, evaluate_reminders,
    sgt_date_and_hour_from_unix_secs,
};
use storage::{OutboxOutcome, PlanPatch, RecordCycleInput, SqlExecutor, UserRecord};

use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    MemberBalanceDisplay, ReminderMember, escape_html, format_billing_card, format_reminder_text,
    format_sgd,
};
use crate::setup_flow::callback_button;
use crate::telegram_api::{
    InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, ReplyMarkup,
    SendMessageRequest, TelegramApi,
};

const MIN_OUTBOX_BATCH: usize = 1;
const MAX_OUTBOX_BATCH: usize = 25;
const OUTBOX_LEASE_SECS: i64 = 120;
const BASE_BACKOFF_SECS: i64 = 60;
const MAX_BACKOFF_SECS: i64 = 3_600;
const RATE_LIMIT_ATTEMPT_MULTIPLIER: u32 = 3;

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

struct OwnedMemberBalance {
    user_id: String,
    display_name: String,
    username: Option<String>,
    balance_cents: i64,
    has_pending_claim: bool,
    has_ledger_activity: bool,
    is_paused: bool,
}

/// Executes an idempotent scheduled billing tick, polite reminder enqueue, and bounded outbox drain.
///
/// Phase A (expired setup session cleanup, due billing cycles, and escalating reminders) runs only
/// once the `Asia/Singapore` hour reaches `options.billing_hour_sgt`. Phase B (outbox drain) runs
/// on every tick with batch size clamped to `1..=25`, atomically leasing due rows and persisting
/// all outcomes and 403 DM-disable updates in a single `apply_outbox_outcomes_and_disable_dms` call.
pub async fn run_scheduled_tick<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    options: ScheduledTickOptions,
) -> Result<TickStats, BotError> {
    let (today_sgt, sgt_hour) = sgt_date_and_hour_from_unix_secs(ctx.now_unix_secs)?;
    let mut stats = TickStats::default();

    if sgt_hour >= options.billing_hour_sgt {
        ctx.repo.purge_expired_setup_sessions(ctx.now_iso).await?;
        let mut user_cache: BTreeMap<String, Option<UserRecord>> = BTreeMap::new();
        enqueue_due_cycles(ctx, today_sgt, &mut user_cache, &mut stats).await?;
        enqueue_due_reminders(ctx, today_sgt, &mut user_cache, &mut stats).await?;
    }

    drain_outbox(ctx, options, &mut stats).await?;
    Ok(stats)
}

async fn enqueue_due_cycles<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    today_sgt: ledger_core::CivilDate,
    user_cache: &mut BTreeMap<String, Option<UserRecord>>,
    stats: &mut TickStats,
) -> Result<(), BotError> {
    let due_plans = ctx.repo.list_due_active_plans(today_sgt).await?;

    for plan_rec in &due_plans {
        let due_date = plan_rec.plan.next_bill_date;
        let cycle_key = due_date.cycle_key();
        let next_bill_date =
            advance_cycle_date(plan_rec.plan.anchor_day, due_date, plan_rec.plan.cadence)?;
        let cycle_id = ctx.ids.next_id("cyc");
        let cycle_index = plan_rec.plan.cycle_count;

        let members = ctx.repo.list_plan_members(&plan_rec.plan.id).await?;
        let debits = build_cycle_debits(
            &CycleDebitRequest {
                plan: &plan_rec.plan,
                members: &members,
                cycle_id: &cycle_id,
                cycle_key: &cycle_key,
                cycle_index,
                created_at: ctx.now_iso,
            },
            |_| ctx.ids.next_id("led"),
        )?;

        if debits.is_empty() {
            // Fast-forward stale empty plans so joining months later never triggers a catch-up storm.
            if due_date < today_sgt {
                let mut advanced = due_date;
                while advanced < today_sgt {
                    advanced = advance_cycle_date(
                        plan_rec.plan.anchor_day,
                        advanced,
                        plan_rec.plan.cadence,
                    )?;
                }
                ctx.repo
                    .update_plan(
                        &plan_rec.plan.id,
                        &PlanPatch {
                            next_bill_date: Some(advanced),
                            ..PlanPatch::default()
                        },
                        ctx.now_iso,
                    )
                    .await?;
            }
            continue;
        }

        let billed_member_ids: Vec<String> =
            debits.iter().map(|d| d.member_user_id.clone()).collect();

        let created = ctx
            .repo
            .record_cycle_with_debits(&RecordCycleInput {
                cycle_id,
                plan_id: plan_rec.plan.id.clone(),
                cycle_key: cycle_key.clone(),
                due_date,
                total_cents: plan_rec.plan.total_cents,
                cycle_index,
                next_bill_date,
                debits,
                now_iso: ctx.now_iso.to_owned(),
            })
            .await?;

        if !created {
            continue;
        }
        stats.cycles_created += 1;

        log_plan_activity(
            ctx,
            &plan_rec.plan.id,
            "cycle_billed",
            None,
            None,
            i64::try_from(plan_rec.plan.total_cents).ok(),
            Some(cycle_key.clone()),
        )
        .await;

        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;
        let active_ledger_users: BTreeSet<&str> =
            entries.iter().map(|e| e.member_user_id.as_str()).collect();
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let pending_users: BTreeSet<&str> = pending_claims
            .iter()
            .map(|c| c.member_user_id.as_str())
            .collect();

        let owned_rows = build_member_display_rows(
            ctx,
            &members,
            &balances,
            &active_ledger_users,
            &pending_users,
            user_cache,
        )
        .await?;
        let display_rows: Vec<MemberBalanceDisplay<'_>> = owned_rows
            .iter()
            .map(|row| MemberBalanceDisplay {
                user_id: &row.user_id,
                display_name: &row.display_name,
                username: row.username.as_deref(),
                balance_cents: row.balance_cents,
                has_pending_claim: row.has_pending_claim,
                has_ledger_activity: row.has_ledger_activity,
                dm_enabled: false,
                is_paused: row.is_paused,
            })
            .collect();

        let text = format_billing_card(
            &plan_rec.plan.name,
            &cycle_key,
            plan_rec.plan.total_cents,
            &plan_rec.paynow_proxy_mask,
            &display_rows,
        );
        let kb = billing_card_keyboard(&plan_rec.plan.id, &plan_rec.plan.chat_id, ctx.bot_username);
        let payload_json = serialize_send_message(&plan_rec.plan.chat_id, text, kb)?;

        let dedupe_key = format!("bill:{}:{cycle_key}", plan_rec.plan.id);
        let outbox_id = ctx.ids.next_id("obx");
        ctx.repo
            .enqueue_outbox(
                &outbox_id,
                &dedupe_key,
                &plan_rec.plan.chat_id,
                "sendMessage",
                &payload_json,
                ctx.now_iso,
            )
            .await?;

        // Enqueue individual DM billing cards for DM-enabled non-host members with balance > 0.
        populate_user_cache(ctx, user_cache, &billed_member_ids).await?;

        for member_user_id in &billed_member_ids {
            if member_user_id == &plan_rec.plan.host_user_id
                || member_user_id == &plan_rec.plan.chat_id
            {
                continue;
            }
            let balance_cents = balances.get(member_user_id).copied().unwrap_or(0);
            if balance_cents <= 0 {
                continue;
            }
            let dm_enabled = user_cache
                .get(member_user_id)
                .and_then(|u| u.as_ref())
                .is_some_and(|u| u.dm_enabled);
            if !dm_enabled {
                continue;
            }

            enqueue_dm_billing_card(
                ctx,
                &plan_rec.plan.id,
                &plan_rec.plan.name,
                &plan_rec.paynow_proxy_mask,
                &cycle_key,
                member_user_id,
                balance_cents,
            )
            .await?;
        }
    }

    Ok(())
}

/// Enqueues a single per-member DM billing notice into `outbox_messages` using the canonical
/// `bill_dm:{plan_id}:{cycle_key}:{member_user_id}` dedupe key.
pub(crate) async fn enqueue_dm_billing_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    plan_name: &str,
    proxy_mask: &str,
    cycle_key: &str,
    member_user_id: &str,
    balance_cents: i64,
) -> Result<(), BotError> {
    let dm_kb = dm_billing_keyboard(plan_id);
    let escaped_plan_name = escape_html(plan_name);
    let escaped_cycle_key = escape_html(cycle_key);
    let escaped_mask = escape_html(proxy_mask);

    let dm_text = format!(
        "💳 <b>{escaped_plan_name}</b> (<code>{escaped_cycle_key}</code>)\n\
         Your share: <b>{}</b> • PayNow: <code>{escaped_mask}</code>\n\
         Tap below for your saveable PayNow QR.",
        format_sgd(balance_cents),
    );
    let dm_payload = serialize_send_message(member_user_id, dm_text, dm_kb)?;
    let dm_dedupe_key = format!("bill_dm:{plan_id}:{cycle_key}:{member_user_id}");
    let dm_outbox_id = ctx.ids.next_id("obx");
    ctx.repo
        .enqueue_outbox(
            &dm_outbox_id,
            &dm_dedupe_key,
            member_user_id,
            "sendMessage",
            &dm_payload,
            ctx.now_iso,
        )
        .await?;
    Ok(())
}

async fn enqueue_due_reminders<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    today_sgt: ledger_core::CivilDate,
    user_cache: &mut BTreeMap<String, Option<UserRecord>>,
    stats: &mut TickStats,
) -> Result<(), BotError> {
    let candidates = ctx
        .repo
        .list_reminder_candidate_plans_and_cycles(today_sgt)
        .await?;

    for (plan_rec, latest_cycle) in &candidates {
        if plan_rec.plan.reminder_days.is_empty() {
            continue;
        }
        if today_sgt < latest_cycle.due_date {
            continue;
        }
        let elapsed_days = latest_cycle.due_date.diff_days(today_sgt);
        if !plan_rec
            .plan
            .reminder_days
            .iter()
            .any(|&days| i64::from(days) <= elapsed_days)
        {
            continue;
        }

        let members = ctx.repo.list_plan_members(&plan_rec.plan.id).await?;
        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let sent_offsets = ctx
            .repo
            .list_sent_reminder_offsets(&latest_cycle.id)
            .await?;

        let actions = evaluate_reminders(&ReminderEvalInput {
            plan: &plan_rec.plan,
            latest_cycle: CycleRef {
                id: &latest_cycle.id,
                cycle_key: &latest_cycle.cycle_key,
                due_date: latest_cycle.due_date,
            },
            members: &members,
            balances: &balances,
            pending_claims: &pending_claims,
            sent_offsets: &sent_offsets,
            today_sgt,
        });

        let Some(first) = actions.first() else {
            continue;
        };
        let offset = first.offset_days;
        let tone = first.tone;

        let action_user_ids: Vec<String> = actions
            .iter()
            .map(|action| action.member_user_id.clone())
            .collect();
        populate_user_cache(ctx, user_cache, &action_user_ids).await?;
        let nicknames = ctx
            .repo
            .list_plan_member_nicknames(&plan_rec.plan.id)
            .await?;

        let mut member_users: Vec<Option<UserRecord>> = Vec::with_capacity(actions.len());
        let mut display_names: Vec<String> = Vec::with_capacity(actions.len());
        for action in &actions {
            let user = user_cache
                .get(&action.member_user_id)
                .cloned()
                .unwrap_or(None);
            let display_name = nicknames
                .get(&action.member_user_id)
                .cloned()
                .or_else(|| user.as_ref().map(|u| u.display_name.clone()))
                .unwrap_or_else(|| format!("User {}", action.member_user_id));
            display_names.push(display_name);
            member_users.push(user);
        }

        let reminder_members: Vec<ReminderMember<'_>> = actions
            .iter()
            .zip(display_names.iter().zip(member_users.iter()))
            .map(|(action, (name, user))| ReminderMember {
                user_id: &action.member_user_id,
                display_name: name,
                username: user.as_ref().and_then(|u| u.username.as_deref()),
                amount_owed_cents: action.amount_owed_cents,
            })
            .collect();

        let reminder_kb = reminder_keyboard(&plan_rec.plan.id);
        let is_group_plan = plan_rec.plan.chat_id.starts_with('-');
        if is_group_plan {
            let group_text = format_reminder_text(
                &plan_rec.plan.name,
                &latest_cycle.cycle_key,
                tone,
                &reminder_members,
                &plan_rec.paynow_proxy_mask,
            );
            let group_payload =
                serialize_send_message(&plan_rec.plan.chat_id, group_text, reminder_kb.clone())?;
            let sorted_member_ids: BTreeSet<&str> = actions
                .iter()
                .map(|action| action.member_user_id.as_str())
                .collect();
            let member_ids_key = sorted_member_ids.into_iter().collect::<Vec<_>>().join(",");
            let group_dedupe_key = format!(
                "rem:{}:{}:{offset}:{member_ids_key}",
                plan_rec.plan.id, latest_cycle.id
            );
            let group_outbox_id = ctx.ids.next_id("obx");
            ctx.repo
                .enqueue_outbox(
                    &group_outbox_id,
                    &group_dedupe_key,
                    &plan_rec.plan.chat_id,
                    "sendMessage",
                    &group_payload,
                    ctx.now_iso,
                )
                .await?;
        }

        let mut dm_enqueued = 0usize;
        let mut sent_log_entries: Vec<(&str, &str, &str, u16, &str)> =
            Vec::with_capacity(actions.len());
        for (action, (user, rm)) in actions
            .iter()
            .zip(member_users.iter().zip(reminder_members.iter()))
        {
            if user.as_ref().is_some_and(|u| u.dm_enabled) {
                let dm_text = format_reminder_text(
                    &plan_rec.plan.name,
                    &latest_cycle.cycle_key,
                    tone,
                    std::slice::from_ref(rm),
                    &plan_rec.paynow_proxy_mask,
                );
                let dm_payload =
                    serialize_send_message(&action.member_user_id, dm_text, reminder_kb.clone())?;
                let dm_dedupe_key = format!(
                    "rem_dm:{}:{}:{}:{offset}",
                    plan_rec.plan.id, latest_cycle.id, action.member_user_id
                );
                let dm_outbox_id = ctx.ids.next_id("obx");
                ctx.repo
                    .enqueue_outbox(
                        &dm_outbox_id,
                        &dm_dedupe_key,
                        &action.member_user_id,
                        "sendMessage",
                        &dm_payload,
                        ctx.now_iso,
                    )
                    .await?;
                dm_enqueued += 1;
            }

            sent_log_entries.push((
                &plan_rec.plan.id,
                &latest_cycle.id,
                &action.member_user_id,
                action.offset_days,
                ctx.now_iso,
            ));
        }

        ctx.repo
            .record_reminders_sent_batch(&sent_log_entries)
            .await?;
        stats.reminders_enqueued += sent_log_entries.len();

        if is_group_plan || dm_enqueued > 0 {
            let detail = if is_group_plan {
                let group_only = actions.len().saturating_sub(dm_enqueued);
                if group_only == 0 {
                    format!("auto · DM + group: {}", actions.len())
                } else if dm_enqueued == 0 {
                    format!("auto · group only: {}", actions.len())
                } else {
                    format!("auto · {dm_enqueued} DM, {group_only} group only")
                }
            } else {
                format!("auto · DM: {dm_enqueued}")
            };
            log_plan_activity(
                ctx,
                &plan_rec.plan.id,
                "reminder_sent",
                None,
                None,
                None,
                Some(detail),
            )
            .await;
        }
    }

    Ok(())
}

async fn drain_outbox<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    options: ScheduledTickOptions,
    stats: &mut TickStats,
) -> Result<(), BotError> {
    let batch_limit = options.max_batch.clamp(MIN_OUTBOX_BATCH, MAX_OUTBOX_BATCH);
    let lease_until_iso = ctx.iso_plus_secs(OUTBOX_LEASE_SECS);
    let due = ctx
        .repo
        .claim_due_outbox_with_lease(ctx.now_iso, &lease_until_iso, batch_limit)
        .await?;
    if due.is_empty() {
        return Ok(());
    }

    let mut outcomes = Vec::with_capacity(due.len());
    let mut dm_disable_ids = BTreeSet::new();
    for msg in due {
        let payload: serde_json::Value = match serde_json::from_str(&msg.payload_json) {
            Ok(value) => value,
            Err(err) => {
                outcomes.push(OutboxOutcome::Reschedule {
                    id: msg.id,
                    next_attempt_at: ctx.now_iso.to_owned(),
                    error: format!("invalid payload_json: {err}"),
                    mark_failed: true,
                });
                stats.outbox_failed += 1;
                continue;
            }
        };

        match ctx.api.raw_call(&msg.method, &payload).await {
            Ok(_) => {
                outcomes.push(OutboxOutcome::Sent {
                    id: msg.id,
                    now_iso: ctx.now_iso.to_owned(),
                });
                stats.outbox_sent += 1;
            }
            Err(err) if err.is_forbidden() && !msg.chat_id.starts_with('-') => {
                dm_disable_ids.insert(msg.chat_id);
                outcomes.push(OutboxOutcome::Reschedule {
                    id: msg.id,
                    next_attempt_at: ctx.now_iso.to_owned(),
                    error: err.to_string(),
                    mark_failed: true,
                });
                stats.outbox_failed += 1;
            }
            Err(err) => {
                let backoff_secs = if err.is_rate_limited() {
                    err.retry_after_sec
                        .map(|s| i64::try_from(s).unwrap_or(i64::MAX))
                        .unwrap_or_else(|| exponential_backoff_secs(msg.attempts))
                } else {
                    exponential_backoff_secs(msg.attempts)
                };
                let next_attempt_at = ctx.iso_plus_secs(backoff_secs);
                let effective_max_attempts = if err.is_rate_limited() {
                    options
                        .max_attempts
                        .saturating_mul(RATE_LIMIT_ATTEMPT_MULTIPLIER)
                } else {
                    options.max_attempts
                };
                let mark_failed = msg.attempts.saturating_add(1) >= effective_max_attempts;
                outcomes.push(OutboxOutcome::Reschedule {
                    id: msg.id,
                    next_attempt_at,
                    error: err.to_string(),
                    mark_failed,
                });
                if mark_failed {
                    stats.outbox_failed += 1;
                } else {
                    stats.outbox_retried += 1;
                }
            }
        }
    }

    let dm_disable_vec: Vec<String> = dm_disable_ids.into_iter().collect();
    ctx.repo
        .apply_outbox_outcomes_and_disable_dms(&outcomes, &dm_disable_vec, ctx.now_iso)
        .await?;
    Ok(())
}

async fn build_member_display_rows<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    members: &[ledger_core::PlanMember],
    balances: &BTreeMap<String, i64>,
    active_ledger_users: &BTreeSet<&str>,
    pending_users: &BTreeSet<&str>,
    user_cache: &mut BTreeMap<String, Option<UserRecord>>,
) -> Result<Vec<OwnedMemberBalance>, BotError> {
    let mut seen = BTreeSet::new();
    let mut user_ids = Vec::new();
    let mut paused_users = BTreeSet::new();
    for member in members {
        if member.status == MemberStatus::Paused {
            paused_users.insert(member.user_id.as_str());
        }
        if member.status != MemberStatus::Removed && seen.insert(member.user_id.clone()) {
            user_ids.push(member.user_id.clone());
        }
    }
    for (uid, &bal) in balances {
        if bal != 0 && seen.insert(uid.clone()) {
            user_ids.push(uid.clone());
        }
    }

    populate_user_cache(ctx, user_cache, &user_ids).await?;

    let mut rows = Vec::with_capacity(user_ids.len());
    for uid in user_ids {
        let user_rec = user_cache.get(&uid).and_then(|u| u.as_ref());
        let display_name = user_rec
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| format!("User {uid}"));
        let username = user_rec.and_then(|u| u.username.clone());
        let balance_cents = balances.get(&uid).copied().unwrap_or(0);
        let has_pending_claim = pending_users.contains(uid.as_str());
        let has_ledger_activity = active_ledger_users.contains(uid.as_str());
        let is_paused = paused_users.contains(uid.as_str());
        rows.push(OwnedMemberBalance {
            user_id: uid,
            display_name,
            username,
            balance_cents,
            has_pending_claim,
            has_ledger_activity,
            is_paused,
        });
    }

    Ok(rows)
}

async fn populate_user_cache<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cache: &mut BTreeMap<String, Option<UserRecord>>,
    user_ids: &[String],
) -> Result<(), BotError> {
    let missing: Vec<&str> = user_ids
        .iter()
        .map(String::as_str)
        .filter(|uid| !cache.contains_key(*uid))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    let fetched = ctx.repo.get_users_by_ids(&missing).await?;
    for uid in missing {
        cache.insert(uid.to_owned(), fetched.get(uid).cloned());
    }
    Ok(())
}

pub(crate) fn billing_card_keyboard(
    plan_id: &str,
    chat_id: &str,
    bot_username: &str,
) -> InlineKeyboardMarkup {
    if !chat_id.starts_with('-') {
        let mut row = Vec::new();
        if let Some(btn) = callback_button(
            "💳 Preview QR",
            &CallbackAction::Qr {
                plan_id: plan_id.to_owned(),
            },
        ) {
            row.push(btn);
        }
        if let Some(btn) = callback_button(
            "📊 My Plans",
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ) {
            row.push(btn);
        }
        return InlineKeyboardMarkup {
            inline_keyboard: if row.is_empty() {
                Vec::new()
            } else {
                vec![row]
            },
        };
    }

    let mut rows = dm_billing_keyboard(plan_id).inline_keyboard;
    rows.push(vec![InlineKeyboardButton::url(
        "🔔 DM Reminders",
        format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
    )]);

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn dm_billing_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    let mut action_row = Vec::new();
    if let Some(btn) = callback_button(
        "💳 My PayNow QR",
        &CallbackAction::Qr {
            plan_id: plan_id.to_owned(),
        },
    ) {
        action_row.push(btn);
    }
    if let Some(btn) = callback_button(
        "✅ I Paid",
        &CallbackAction::Paid {
            plan_id: plan_id.to_owned(),
        },
    ) {
        action_row.push(btn);
    }
    if !action_row.is_empty() {
        rows.push(action_row);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

pub(crate) fn reminder_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    let mut action_row = Vec::new();
    if let Some(btn) = callback_button(
        "💳 My PayNow QR",
        &CallbackAction::Qr {
            plan_id: plan_id.to_owned(),
        },
    ) {
        action_row.push(btn);
    }
    if let Some(btn) = callback_button(
        "✅ I Paid",
        &CallbackAction::Paid {
            plan_id: plan_id.to_owned(),
        },
    ) {
        action_row.push(btn);
    }
    if !action_row.is_empty() {
        rows.push(action_row);
    }

    if let Some(btn) = callback_button(
        "😴 Snooze 48h",
        &CallbackAction::Snooze {
            plan_id: plan_id.to_owned(),
        },
    ) {
        rows.push(vec![btn]);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn serialize_send_message(
    chat_id: &str,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> Result<String, BotError> {
    let req = SendMessageRequest {
        chat_id: Some(chat_id.to_owned()),
        text,
        parse_mode: Some("HTML"),
        reply_to_message_id: None,
        reply_markup: Some(ReplyMarkup::InlineKeyboard(keyboard)),
        ephemeral: None,
        link_preview_options: Some(LinkPreviewOptions::disabled()),
    };
    Ok(serde_json::to_string(&req)?)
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
