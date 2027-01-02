//! Charging a billing cycle and the cards that announce it.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    CivilDate, CycleDebitRequest, LedgerEntry, LedgerEntryKind, MemberStatus, Plan, PlanMember,
    PlanStatus, amount_due, build_cycle_debits, compute_member_balances, overdue_members,
};
use storage::{PlanRecord, QueuedMessage, RecordCycleInput, RecordCycleOutcome, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::commands::invite_button_row;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::delivery::Current;
use crate::formatting::{
    MemberBalanceDisplay, balance_summary, clip_lines, escape_html, format_billing_card,
    format_sgd, member_labels, month_label,
};
use crate::members::UNDONE_PAYMENT_NOTE;
use crate::outgoing::{has_dms, send_dm};
use crate::reach::GroupRoll;
use crate::remind::load_reminder_targets;
use crate::setup_flow::callback_button;
use crate::status::OwnedMemberDisplay;
use crate::telegram_api::{
    EditMessageTextRequest, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions,
    ReplyMarkup, SendMessageRequest, TelegramApi,
};

/// The group billing card for a plan, as it stands now.
struct BillingCard {
    text: String,
    keyboard: InlineKeyboardMarkup,
}

/// Builds the billing card from the plan's ledger.
async fn build_billing_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
    (cycle_key, total_cents): (&str, u64),
    members: &[PlanMember],
    entries: &[LedgerEntry],
) -> Result<BillingCard, BotError> {
    let plan = &plan_rec.plan;
    let balances = compute_member_balances(entries)?;
    let in_ledger: BTreeSet<&str> = entries.iter().map(|e| e.member_user_id.as_str()).collect();
    let pending_claims = ctx.repo.list_pending_claims(&plan.id).await?;
    let said_paid: BTreeMap<&str, u64> = pending_claims
        .iter()
        .map(|claim| (claim.member_user_id.as_str(), claim.amount_cents))
        .collect();

    // Current members in joining order, then anyone else who still has a balance.
    let mut seen = BTreeSet::new();
    let user_ids: Vec<&str> = members
        .iter()
        .filter(|m| m.status != MemberStatus::Removed)
        .map(|m| m.user_id.as_str())
        .chain(
            balances
                .iter()
                .filter(|&(_, &cents)| cents != 0)
                .map(|(uid, _)| uid.as_str()),
        )
        .filter(|uid| seen.insert(*uid))
        .collect();
    let users = ctx.repo.get_users_by_ids(&user_ids).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(&plan.id).await?;
    let mut names = member_labels(&user_ids, &nicknames, &users);

    let paused_users: BTreeSet<&str> = members
        .iter()
        .filter(|m| m.status == MemberStatus::Paused)
        .map(|m| m.user_id.as_str())
        .collect();
    let rows: Vec<OwnedMemberDisplay> = user_ids
        .iter()
        .map(|&uid| {
            let user = users.get(uid);
            OwnedMemberDisplay {
                user_id: uid.to_owned(),
                display_name: names.remove(uid).unwrap_or_default(),
                username: user.and_then(|u| u.username.clone()),
                balance_cents: balances.get(uid).copied().unwrap_or(0),
                said_paid_cents: said_paid.get(uid).copied().unwrap_or(0),
                has_ledger_activity: in_ledger.contains(uid),
                is_unreachable: false,
                is_paused: paused_users.contains(uid),
            }
        })
        .collect();
    let display_rows: Vec<MemberBalanceDisplay<'_>> =
        rows.iter().map(OwnedMemberDisplay::as_row).collect();
    let text = format_billing_card(
        &plan.name,
        cycle_key,
        total_cents,
        &plan_rec.paynow_proxy_mask,
        &display_rows,
        &plan.host_user_id,
    );

    Ok(BillingCard {
        text,
        keyboard: billing_card_keyboard(&plan.id, &plan.chat_id, ctx.bot_username),
    })
}

/// Best-effort edits a group plan's latest billing summary card (`summary_message_id`) so live
/// balances and pending badges stay current after payments are confirmed.
pub(crate) async fn refresh_cycle_summary_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
) -> Result<(), BotError> {
    let plan = &plan_rec.plan;
    if !plan.chat_id.starts_with('-') {
        return Ok(());
    }
    let Some(cycle) = ctx.repo.get_latest_cycle(&plan.id).await? else {
        return Ok(());
    };
    let Some(message_id) = cycle.summary_message_id.filter(|&id| id > 0) else {
        return Ok(());
    };

    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    // The price can have changed since this bill.
    let bill = (cycle.cycle_key.as_str(), cycle.total_cents);
    let card = build_billing_card(ctx, plan_rec, bill, &members, &entries).await?;
    let _ = ctx
        .api
        .edit_message_text(EditMessageTextRequest {
            chat_id: plan.chat_id.clone(),
            message_id,
            text: card.text,
            parse_mode: Some("HTML"),
            reply_markup: Some(card.keyboard),
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await;
    Ok(())
}

/// Writes a queued billing card from the current data. `None` if the plan is gone.
pub(crate) async fn render_billing_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    cycle_key: &str,
    chat_id: &str,
) -> Result<Option<String>, BotError> {
    let Some(plan_rec) = ctx.repo.get_plan(plan_id).await? else {
        return Ok(None);
    };
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let cycle = ctx.repo.get_latest_cycle(plan_id).await?;
    let cycle = cycle.filter(|cycle| cycle.cycle_key == cycle_key);
    let total_cents = cycle.map_or(plan_rec.plan.total_cents, |cycle| cycle.total_cents);
    let bill = (cycle_key, total_cents);
    let card = build_billing_card(ctx, &plan_rec, bill, &members, &entries).await?;
    message_json(chat_id, plan_rec.topic_id, card.text, card.keyboard).map(Some)
}

/// Writes a queued private bill. `None` if the member has paid, or says they have.
pub(crate) async fn render_private_bill<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    cycle_key: &str,
    user_id: &str,
) -> Result<Option<String>, BotError> {
    let Some(plan_rec) = ctx.repo.get_plan(plan_id).await? else {
        return Ok(None);
    };
    // Claims first: one that is confirmed in between is then counted as waiting, and not as owed.
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance_cents = balances.get(user_id).copied().unwrap_or(0);
    let due_cents = amount_due(plan_id, user_id, balance_cents, &pending);
    if due_cents <= 0 {
        return Ok(None);
    }
    let text = private_bill_text(&plan_rec, cycle_key, user_id, due_cents, &entries);
    let keyboard = private_pay_keyboard(plan_id, due_cents, balance_cents);
    message_json(user_id, None, text, keyboard).map(Some)
}

pub(crate) enum ChargeOutcome {
    NoMembers,
    AlreadyBilled,
    /// Nothing was charged, because the plan changed while the bill was being prepared.
    Changed,
    Charged,
}

/// Lists the charges the host already made by hand for the next bill.
pub(crate) fn charges_ahead<'a>(plan: &Plan, entries: &'a [LedgerEntry]) -> Vec<&'a LedgerEntry> {
    let same_bill = plan.cadence.same_bill_keys(plan.next_bill_date);
    entries
        .iter()
        .filter(|e| e.kind == LedgerEntryKind::Debit && e.cycle_id.is_none())
        .filter(|e| e.note.as_ref().is_some_and(|key| same_bill.contains(key)))
        .collect()
}

/// Charges the cycle that is due on `due_date`, and queues the group card and a private bill for
/// each member who owes and gets DMs. The charge and the queue are saved together, so neither can
/// exist alone. The messages themselves are written when they are sent.
pub(crate) async fn charge_cycle<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    due_date: CivilDate,
    next_bill_date: CivilDate,
) -> Result<ChargeOutcome, BotError> {
    // Taken before anything else is read, so that a tap in between is noticed when saving.
    let Some(snapshot) = ctx.repo.billing_snapshot(plan_id).await? else {
        return Ok(ChargeOutcome::Changed);
    };
    let plan_rec = ctx.repo.get_plan(plan_id).await?;
    let is_due = |plan: &Plan| plan.status == PlanStatus::Active && plan.next_bill_date == due_date;
    let Some(plan_rec) = plan_rec.filter(|rec| is_due(&rec.plan)) else {
        return Ok(ChargeOutcome::Changed);
    };
    let plan = &plan_rec.plan;
    let cycle_key = due_date.cycle_key();
    let cycle_id = ctx.ids.next_id("cyc");
    let cycle_index = plan.cycle_count;

    let members = ctx.repo.list_plan_members(plan_id).await?;
    let mut debits = build_cycle_debits(
        &CycleDebitRequest {
            plan,
            members: &members,
            cycle_id: &cycle_id,
            cycle_key: &cycle_key,
            cycle_index,
            created_at: ctx.now_iso,
        },
        |_| ctx.ids.next_id("led"),
    )?;
    if debits.is_empty() {
        return Ok(ChargeOutcome::NoMembers);
    }
    // The host may have charged some people for this month already.
    let mut entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let charged_ahead = charges_ahead(plan, &entries);
    debits.retain(|debit| {
        let charged = |e: &&LedgerEntry| e.member_user_id == debit.member_user_id;
        !charged_ahead.iter().any(charged)
    });
    let charged_ahead_ids = charged_ahead.iter().map(|e| e.id.clone()).collect();
    entries.extend_from_slice(&debits);

    let queue = |dedupe_key: String, chat_id: &str| QueuedMessage {
        id: ctx.ids.next_id("obx"),
        dedupe_key,
        chat_id: chat_id.to_owned(),
        method: "sendMessage".to_owned(),
        payload_json: String::new(),
        next_attempt_at: ctx.now_iso.to_owned(),
    };
    let mut messages = Vec::new();
    // With nobody new to bill, the month is only marked as billed and nothing is sent.
    if !debits.is_empty() {
        messages.push(queue(format!("bill:{plan_id}:{cycle_key}"), &plan.chat_id));
    }
    let balances = compute_member_balances(&entries)?;
    let billed: Vec<&str> = debits
        .iter()
        .map(|debit| debit.member_user_id.as_str())
        .filter(|&uid| uid != plan.host_user_id && uid != plan.chat_id)
        .filter(|&uid| balances.get(uid).is_some_and(|&cents| cents > 0))
        .collect();
    let users = ctx.repo.get_users_by_ids(&billed).await?;
    let gets_dms = |uid: &str| users.get(uid).is_some_and(|user| user.dm_enabled);
    for uid in billed.iter().filter(|uid| gets_dms(uid)) {
        messages.push(queue(format!("bill_dm:{plan_id}:{cycle_key}:{uid}"), uid));
    }
    if !billed.iter().all(|uid| gets_dms(uid)) {
        messages.extend(missed_bill_notice(ctx, plan, &cycle_key).await);
    }

    let outcome = ctx
        .repo
        .record_cycle_with_messages(
            &RecordCycleInput {
                cycle_id,
                plan_id: plan_id.to_owned(),
                cycle_key: cycle_key.clone(),
                due_date,
                total_cents: plan.total_cents,
                cycle_index,
                next_bill_date,
                debits,
                snapshot,
                charged_ahead_ids,
                now_iso: ctx.now_iso.to_owned(),
            },
            &messages,
        )
        .await?;
    match outcome {
        RecordCycleOutcome::Recorded => {}
        RecordCycleOutcome::AlreadyBilled => return Ok(ChargeOutcome::AlreadyBilled),
        RecordCycleOutcome::Changed => return Ok(ChargeOutcome::Changed),
    }

    log_plan_activity(
        ctx,
        plan_id,
        "cycle_billed",
        None,
        None,
        i64::try_from(plan.total_cents).ok(),
        Some(cycle_key),
    )
    .await;

    Ok(ChargeOutcome::Charged)
}

/// Queues a word to the host about people who owe for a bill and can't be reached, once per bill.
/// Who that is gets looked up when it is sent. `None` if the host has no DMs.
pub(crate) async fn missed_bill_notice<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
    cycle_key: &str,
) -> Option<QueuedMessage> {
    has_dms(ctx, &plan.host_user_id)
        .await
        .then(|| QueuedMessage {
            id: ctx.ids.next_id("obx"),
            dedupe_key: format!("missed:{}:{cycle_key}", plan.id),
            chat_id: plan.host_user_id.clone(),
            method: "sendMessage".to_owned(),
            payload_json: String::new(),
            next_attempt_at: ctx.now_iso.to_owned(),
        })
}

/// Writes the notice from [`missed_bill_notice`], about everyone or `only` about one person.
pub(crate) async fn render_missed_bill_notice<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    cycle_key: &str,
    only: Option<&str>,
    lookups_left: &mut usize,
) -> Result<Current, BotError> {
    let plan_rec = ctx.repo.get_plan(plan_id).await?;
    let is_open = |plan: &Plan| plan.status != PlanStatus::Archived;
    let Some(plan_rec) = plan_rec.filter(|rec| is_open(&rec.plan)) else {
        return Ok(Current::Drop);
    };
    let plan = &plan_rec.plan;
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let balances = compute_member_balances(&ctx.repo.list_ledger_entries(plan_id).await?)?;
    let mut owed = overdue_members(plan, &members, &balances, &pending, ctx.today_sgt());
    owed.retain(|(uid, _)| only.is_none_or(|only| *uid == only));

    let targets = load_reminder_targets(ctx, plan_id, &owed).await?;
    let mut roll = GroupRoll::load(ctx, &plan.chat_id).await?;
    let non_dm_targets: Vec<_> = targets.iter().filter(|target| !target.dm_enabled).collect();
    if let Some(roll) = &mut roll {
        let ids: Vec<&str> = non_dm_targets.iter().map(|t| t.user_id.as_str()).collect();
        if !roll.check_all(ctx, &ids, lookups_left).await {
            // The answers so far are saved, so the next round gets further.
            return Ok(Current::Later);
        }
    }
    let mut missed = Vec::new();
    for target in non_dm_targets {
        let may_see_group = match &roll {
            None => false,
            Some(roll) => roll
                .known(ctx, &target.user_id)
                .is_some_and(|found| found.may_be_in()),
        };
        if !may_see_group {
            let name = escape_html(target.as_member().display_name);
            missed.push(format!("• <b>{name}</b>"));
        }
    }
    if missed.is_empty() {
        return Ok(Current::Drop);
    }

    let why = if plan.chat_id.starts_with('-') {
        "They have no DMs with me, and I can't see them in the group."
    } else {
        "They have no DMs with me."
    };
    let clipped_missed = clip_lines(&missed.join("\n"));
    let text = format!(
        "⚠️ I couldn't send the {} bill for <b>{}</b> to:\n{}\n\n{why} Send them your invite. Once they open it, I can reach them.",
        month_label(cycle_key),
        escape_html(&plan.name),
        clipped_missed.trim_end(),
    );
    let mut rows = vec![invite_button_row(
        ctx.bot_username,
        &plan.id,
        &plan.name,
        "📋 Copy Invite",
        "📤 Send Invite",
    )];
    let members = CallbackAction::MemberAction {
        plan_id: plan.id.clone(),
        action: "list".to_owned(),
        user_id: "0".to_owned(),
    };
    rows.extend(callback_button("👥 Members", &members).map(|button| vec![button]));
    let keyboard = InlineKeyboardMarkup::new(rows);
    message_json(&plan.host_user_id, None, text, keyboard).map(Current::Send)
}

fn private_bill_text(
    plan_rec: &PlanRecord,
    cycle_key: &str,
    user_id: &str,
    due_cents: i64,
    entries: &[LedgerEntry],
) -> String {
    let share: i64 = entries
        .iter()
        .filter(|e| e.member_user_id == user_id && e.kind == LedgerEntryKind::Debit)
        .filter(|e| e.note.as_deref() == Some(cycle_key))
        .map(|e| e.amount_cents)
        .sum();
    let (label, rest) = match due_cents.cmp(&share) {
        Ordering::Equal => ("Your share", ""),
        Ordering::Greater => ("You owe", " with earlier bills"),
        Ordering::Less => ("You owe", " after what you paid before"),
    };
    format!(
        "💳 <b>{}</b> · {}\n\
         {label}: <b>{}</b>{rest} • PayNow: <code>{}</code>\n\
         Tap <b>My PayNow QR</b>, pay it, then tap <b>I Paid</b>.",
        escape_html(&plan_rec.plan.name),
        month_label(cycle_key),
        format_sgd(due_cents),
        escape_html(&plan_rec.paynow_proxy_mask),
    )
}

/// Tells a member by DM about money the host logged by hand: a payment, or a charge, which for a
/// bill says which month. Returns the sentence that tells the host whether it arrived.
pub(crate) async fn tell_member_of_entry<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_rec: &PlanRecord,
    entry: &LedgerEntry,
) -> Result<&'static str, BotError> {
    const NOT_TOLD: &str = "They have no DMs, so let them know.";
    let user_id = &entry.member_user_id;
    if !has_dms(ctx, user_id).await {
        return Ok(NOT_TOLD);
    }
    let plan = &plan_rec.plan;
    let pending = ctx.repo.list_pending_claims(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance_cents = balances.get(user_id).copied().unwrap_or(0);
    let due_cents = amount_due(&plan.id, user_id, balance_cents, &pending);
    let amount = format_sgd(entry.amount_cents);
    let name = escape_html(&plan.name);
    let summary = balance_summary(balance_cents);
    let text = match (entry.kind, entry.note.as_deref()) {
        (LedgerEntryKind::CreditPrepay, _) => {
            format!("💵 Your host logged <b>{amount}</b> from you for <b>{name}</b> ({summary}).")
        }
        (_, Some(UNDONE_PAYMENT_NOTE)) => {
            format!(
                "↩️ Your host took back the <b>{amount}</b> they had marked as paid for <b>{name}</b> ({summary})."
            )
        }
        (LedgerEntryKind::Debit, Some(month)) if due_cents > 0 => {
            private_bill_text(plan_rec, month, user_id, due_cents, &entries)
        }
        _ => format!("➕ Your host charged you <b>{amount}</b> for <b>{name}</b> ({summary})."),
    };
    let keyboard =
        (due_cents > 0).then(|| private_pay_keyboard(&plan.id, due_cents, balance_cents));
    Ok(match send_dm(ctx, user_id, text, keyboard).await {
        Ok(()) => "They got a DM.",
        Err(err) if err.is_person_gone() => NOT_TOLD,
        Err(_) => "Telegram didn't confirm their DM, so check they know.",
    })
}

/// Serializes a `sendMessage` payload for the outbox.
pub(crate) fn message_json(
    chat_id: &str,
    topic_id: Option<i64>,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> Result<String, BotError> {
    Ok(serde_json::to_string(&SendMessageRequest {
        reply_markup: Some(ReplyMarkup::InlineKeyboard(keyboard)),
        // A private chat has no topics.
        message_thread_id: topic_id.filter(|_| chat_id.starts_with('-')),
        ..SendMessageRequest::html(chat_id, text)
    })?)
}

pub(crate) fn billing_card_keyboard(
    plan_id: &str,
    chat_id: &str,
    bot_username: &str,
) -> InlineKeyboardMarkup {
    if !chat_id.starts_with('-') {
        let mut row = Vec::new();
        row.extend(callback_button(
            "💳 Show QR",
            &CallbackAction::Qr {
                plan_id: plan_id.to_owned(),
            },
        ));
        row.extend(callback_button(
            "📊 My Plans",
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ));
        return InlineKeyboardMarkup::new(if row.is_empty() {
            Vec::new()
        } else {
            vec![row]
        });
    }

    let mut rows = pay_keyboard(plan_id).inline_keyboard;
    rows.push(vec![InlineKeyboardButton::url(
        "🔔 Get DMs",
        format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
    )]);

    InlineKeyboardMarkup::new(rows)
}

/// The ways to pay, under a message that several people read.
pub(crate) fn pay_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let paid = CallbackAction::Paid {
        plan_id: plan_id.to_owned(),
    };
    qr_and_paid_buttons(plan_id, &paid)
}

/// The ways to pay, under a message that asks one person for `due_cents`. I Paid there is about
/// that amount, also when newer bills have come since. `balance_cents` is what they owe with the
/// payments the host still has to check.
pub(crate) fn private_pay_keyboard(
    plan_id: &str,
    due_cents: i64,
    balance_cents: i64,
) -> InlineKeyboardMarkup {
    let paid = CallbackAction::PaidUpTo {
        plan_id: plan_id.to_owned(),
        cents: due_cents.unsigned_abs(),
        owed: balance_cents.unsigned_abs(),
    };
    let paid = if crate::callbacks::encode_callback(&paid).is_ok() {
        paid
    } else {
        CallbackAction::Paid {
            plan_id: plan_id.to_owned(),
        }
    };
    qr_and_paid_buttons(plan_id, &paid)
}

fn qr_and_paid_buttons(plan_id: &str, paid: &CallbackAction) -> InlineKeyboardMarkup {
    let qr = CallbackAction::Qr {
        plan_id: plan_id.to_owned(),
    };
    let row = [
        callback_button("💳 My PayNow QR", &qr),
        callback_button("✅ I Paid", paid),
    ];
    InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()])
}
