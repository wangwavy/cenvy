//! Payments: a member says they paid, and the host confirms it or not.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use futures_util::future::join_all;
use ledger_core::{
    ClaimAction, ClaimStatus, LedgerError, PaymentClaim, PlanStatus, compute_member_balances,
    transition_claim,
};
use serde::{Deserialize, Serialize};
use storage::{PlanRecord, SetupSessionRecord, SqlExecutor};

use crate::access::{
    ONLY_HOST_REVIEWS, claim_for_host, is_other_group, plan_for_host, why_not_a_payer,
};
use crate::billing::{message_json, private_pay_keyboard, refresh_cycle_summary_card};
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    clip_lines, escape_html, format_sgd, format_sgd_u64, format_user_mention,
    format_user_mention_with_username, is_erased, member_labels, parse_sgd_to_cents,
};
use crate::keyboard::label_with_name;
use crate::members::member_name;
use crate::outgoing::{
    CALLS_AT_ONCE, has_dms, note_if_blocked, send_dm, send_to_chat, send_to_plan_chat,
};
use crate::proof_flow::clear_proof_session_for_claim;
use crate::reach::GroupRoll;
use crate::replies::{
    answer_callback, dm_edit_message_id, edit_or_send, edit_or_send_private, message_id_opt,
    send_force_reply_prompt, send_html, send_private_reply, send_private_reply_for_callback,
};
use crate::setup_flow::{
    SETUP_SESSION_TTL_SECS, back_to_plan_button, callback_button, setup_session_key,
};
use crate::telegram_api::{
    InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery, TelegramMessage,
    TelegramUser,
};

pub(crate) const FLOW_CONFIRM_CUSTOM_AMT: &str = "confirm_custom_amt";

const MAX_PENDING_CLAIM_BUTTONS: usize = 20;
/// The host hears about the same waiting payment again at most this often, however many times the
/// member taps I Paid.
const TELL_HOST_AGAIN_SECS: i64 = 10 * 60;

/// What a tap on I Paid stands for.
pub(crate) enum PaidFor {
    /// Whatever they owe.
    Balance,
    /// The `cents` a message asked for. Once they are paid, `owed` cents are in total.
    Asked { cents: u64, owed: u64 },
    /// This many cents for bills that have not come yet.
    Early(u64),
}

/// Whether the host has heard about a payment.
enum HostTold {
    Yes,
    /// Telegram is having trouble, so the message waits in the queue.
    Soon,
    No,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfirmCustomAmtSession {
    claim_id: String,
    plan_id: String,
    #[serde(default)]
    prompt_message_id: Option<i64>,
}

/// Handles I Paid: saves a claim and tells the host.
///
/// A member has one waiting claim per plan. Paying more while it waits replaces it with one for the
/// whole amount, and another tap for the same money only reminds the host of it.
pub(crate) async fn handle_paid<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    paid_for: PaidFor,
    answered: &mut bool,
) -> Result<(), BotError> {
    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };

    // Claims first: one that is confirmed in between is then still waiting here, and not owed again.
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = match compute_member_balances(&entries) {
        Ok(b) => b,
        Err(err) => {
            let text = "Unable to compute your balance.";
            let _ = answer_callback(ctx, &cq.id, text, true, answered).await;
            return Err(err.into());
        }
    };
    let user_id = cq.from.id.to_string();
    if user_id == plan_record.plan.host_user_id {
        return answer_callback(ctx, &cq.id, "You host this plan.", true, answered).await;
    }
    let balance = balances.get(&user_id).copied().unwrap_or(0);
    let members = ctx.repo.list_plan_members(plan_id).await?;
    if let Some(text) = why_not_a_payer(cq, &plan_record.plan, &members, balance) {
        let text = if matches!(paid_for, PaidFor::Early(_))
            && members.iter().any(|m| m.user_id == user_id)
        {
            "You're no longer in this plan. Message the host if you already paid.".to_owned()
        } else {
            text
        };
        return answer_callback(ctx, &cq.id, &text, true, answered).await;
    }
    let balance = u64::try_from(balance).unwrap_or(0);
    let waiting = pending.iter().find(|claim| claim.member_user_id == user_id);

    let paid_cents = match paid_for {
        // An old QR can be for less than what is owed now. The claim is for what it asked for.
        PaidFor::Balance => {
            let caption = cq.message.as_ref().and_then(|m| m.caption.as_deref());
            let asked = caption.and_then(qr_caption_cents);
            asked.map_or(balance, |cents| cents.min(balance))
        }
        PaidFor::Asked { cents, owed } => {
            let waiting_cents = waiting.map_or(0, |claim| claim.amount_cents);
            owed.min(waiting_cents.saturating_add(cents)).min(balance)
        }
        PaidFor::Early(_) if plan_record.plan.status == PlanStatus::Archived => {
            return answer_callback(ctx, &cq.id, "This plan is archived.", true, answered).await;
        }
        PaidFor::Early(cents) => cents,
    };
    let is_early = matches!(paid_for, PaidFor::Early(_));
    if let Some(claim) = waiting
        && (is_early || paid_cents <= claim.amount_cents)
    {
        return show_waiting_claim(cq, ctx, &plan_record, claim, is_early, answered).await;
    }
    if paid_cents == 0 {
        let text = "Nothing to pay right now. Paying early? Tap PayNow QR, pay it, then tap I Paid under it.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    }

    let claim = PaymentClaim {
        id: ctx.ids.next_id("clm"),
        plan_id: plan_id.to_owned(),
        member_user_id: user_id.clone(),
        amount_cents: paid_cents,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: ctx.now_iso.to_owned(),
        reviewed_at: None,
    };
    let is_new = match waiting {
        Some(old) => ctx.repo.replace_pending_claim(old, &claim).await?,
        None => ctx.repo.create_pending_claim(&claim).await?,
    };
    if !is_new {
        let text = "That just changed. Please tap I Paid again.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    }

    let told = announce_claim(ctx, &plan_record, &claim).await?;
    log_plan_activity(
        ctx,
        plan_id,
        "claim_submitted",
        Some(&user_id),
        Some(&user_id),
        i64::try_from(paid_cents).ok(),
        None,
    )
    .await;

    let amount = format_sgd_u64(paid_cents);
    let plan_name = escape_html(&plan_record.plan.name);
    let (toast, text) = match told {
        HostTold::Yes => (
            "Sent. The host will confirm it.",
            format!(
                "⏳ Told the host you paid <b>{amount}</b> for <b>{plan_name}</b>.{}",
                if tapped_in(cq).1 {
                    " You can add a screenshot, but don't have to."
                } else {
                    ""
                }
            ),
        ),
        HostTold::Soon => (
            "Noted. I'll tell the host as soon as Telegram lets me.",
            format!(
                "⏳ Noted that you paid <b>{amount}</b> for <b>{plan_name}</b>. Telegram is slow right now, so the host hears about it a bit later."
            ),
        ),
        HostTold::No => (
            "Noted, but I can't reach the host. Please tell them yourself.",
            format!(
                "⏳ Noted that you paid <b>{amount}</b> for <b>{plan_name}</b>, but I can't reach the host. Please tell them yourself."
            ),
        ),
    };
    let is_alert = matches!(told, HostTold::No);
    answer_callback(ctx, &cq.id, toast, is_alert, answered).await?;
    show_claim_to_member(cq, ctx, &claim, &text).await;
    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    Ok(())
}

/// Answers I Paid for a payment the host has not checked yet, and reminds the host of it.
async fn show_waiting_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    claim: &PaymentClaim,
    is_early: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    let amount = format_sgd_u64(claim.amount_cents);
    let toast = if is_early {
        format!(
            "The host still has to confirm your {amount}. Tap I Paid here again once they have."
        )
    } else {
        format!("The host still has to confirm your {amount}.")
    };
    answer_callback(ctx, &cq.id, &toast, true, answered).await?;
    // Usually the host was told when the claim was made, but that may have gone wrong.
    if may_tell_host_again(ctx, claim).await? {
        let plan_name = escape_html(&plan_record.plan.name);
        let text = match announce_claim(ctx, plan_record, claim).await? {
            HostTold::Yes => format!(
                "⏳ The host still has to confirm <b>{amount}</b> for <b>{plan_name}</b>. I reminded them."
            ),
            HostTold::Soon => format!(
                "⏳ The host still has to confirm <b>{amount}</b> for <b>{plan_name}</b>. Telegram is slow right now, so I'll remind them shortly."
            ),
            HostTold::No => format!(
                "⏳ The host still has to confirm <b>{amount}</b> for <b>{plan_name}</b>, but I can't reach them. Please tell them yourself."
            ),
        };
        show_claim_to_member(cq, ctx, claim, &text).await;
    }
    Ok(())
}

/// Sends the member a note about their claim, with the buttons to add a screenshot or undo it.
async fn show_claim_to_member<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim: &PaymentClaim,
    text: &str,
) {
    let proof = CallbackAction::AttachProof {
        claim_id: claim.id.clone(),
    };
    let undo = CallbackAction::CancelClaim {
        claim_id: claim.id.clone(),
    };
    let (chat_id, is_private) = tapped_in(cq);
    let row = [
        // In a group, everyone would see the screenshot.
        callback_button("📸 Screenshot", &proof).filter(|_| is_private),
        callback_button("↩️ Undo I Paid", &undo),
    ];
    let keyboard = InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()]);
    // `answer_callback` already consumed `cq.id`, so pass `None` to target `receiver_user_id`.
    let _ = send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private,
        Some(cq.from.id),
        None,
        text,
        None,
        Some(ReplyMarkup::InlineKeyboard(keyboard)),
        true,
    )
    .await;
}

async fn may_tell_host_again<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    claim: &PaymentClaim,
) -> Result<bool, BotError> {
    let key = format!("claim_told:{}", claim.id);
    let until = ctx.iso_plus_secs(TELL_HOST_AGAIN_SECS);
    Ok(ctx
        .repo
        .claim_idempotency_key(&key, &until, ctx.now_iso)
        .await?)
}

/// The card that asks the host about one claim.
async fn claim_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    claim: &PaymentClaim,
) -> Result<(String, InlineKeyboardMarkup), BotError> {
    let plan = &plan_record.plan;
    let name = member_name(ctx, &plan.id, &claim.member_user_id).await;
    let text = format!(
        "💸 <b>{}</b>: {} says they paid <b>{}</b>.\nIs it in your bank app?",
        escape_html(&plan.name),
        format_user_mention(&claim.member_user_id, &name),
        format_sgd_u64(claim.amount_cents),
    );
    let others = ctx.repo.list_pending_claims(&plan.id).await?;
    let has_others = others.iter().any(|other| other.id != claim.id);
    Ok((text, host_confirm_keyboard(&claim.id, &plan.id, has_others)))
}

/// Writes the queued card about a claim. `None` if it no longer waits for the host, was moved to
/// another chat, or the host has erased their account.
pub(crate) async fn render_queued_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    chat_id: &str,
) -> Result<Option<String>, BotError> {
    let claim = ctx.repo.get_claim(claim_id).await?;
    let Some(claim) = claim.filter(|claim| claim.status == ClaimStatus::Pending) else {
        return Ok(None);
    };
    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        return Ok(None);
    };
    let plan = &plan_record.plan;
    if chat_id != plan.host_user_id && chat_id != plan.chat_id {
        return Ok(None);
    }
    if ctx
        .repo
        .get_user(&plan.host_user_id)
        .await?
        .is_some_and(|user| is_erased(&user.display_name))
    {
        return Ok(None);
    }
    let (text, keyboard) = claim_card(ctx, &plan_record, &claim).await?;
    message_json(chat_id, plan_record.topic_id, text, keyboard).map(Some)
}

/// Shows the host a claim: privately, or in the plan's group if they have no DMs.
async fn announce_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    claim: &PaymentClaim,
) -> Result<HostTold, BotError> {
    let plan = &plan_record.plan;
    let host = &plan.host_user_id;
    let (text, keyboard) = claim_card(ctx, plan_record, claim).await?;
    let user = ctx.repo.get_user(host).await?;
    let mut chats = Vec::new();
    // A private plan lives in the host's own chat, even if they have turned their DMs off.
    if !plan.chat_id.starts_with('-') || user.as_ref().is_some_and(|user| user.dm_enabled) {
        chats.push(host);
    }
    let roll = GroupRoll::load(ctx, &plan.chat_id).await?;
    if roll.is_some_and(|roll| !roll.has_left(host)) {
        chats.push(&plan.chat_id);
    }
    if user.is_some_and(|user| is_erased(&user.display_name)) {
        chats.clear();
    }

    let mut retry_in = None;
    for chat_id in chats {
        let (text, keyboard) = (text.clone(), Some(keyboard.clone()));
        let sent = if *chat_id == plan.chat_id {
            send_to_plan_chat(ctx, plan_record, text, keyboard).await
        } else {
            send_to_chat(ctx, chat_id, text, keyboard).await
        };
        if !chat_id.starts_with('-') {
            note_if_blocked(ctx, chat_id, sent.as_ref().err()).await;
        }
        match sent {
            Ok(_) => return told_host(ctx, claim).await,
            // It may well have arrived, and a second card would read as a second payment.
            Err(err) if err.is_delivery_unknown() => return told_host(ctx, claim).await,
            // On a transient error to the host's DM, queue a private retry rather than posting
            // the host's private claim card publicly in the group.
            Err(err) if err.is_temporary() => {
                retry_in = Some(chat_id);
                break;
            }
            Err(_) => {}
        }
    }
    let Some(chat_id) = retry_in else {
        return Ok(HostTold::No);
    };
    let (id, key) = (ctx.ids.next_id("obx"), format!("claim:{}", claim.id));
    let queued = ctx
        .repo
        .enqueue_outbox(&id, &key, chat_id, "sendMessage", "", ctx.now_iso)
        .await?;
    if !queued && !ctx.repo.is_message_waiting(&key).await? {
        // An earlier claim notification row already reached `sent`/`failed`; queue a fresh retry.
        let retry_key = format!("claim:{}:{}", claim.id, ctx.now_unix_secs);
        let retry_id = ctx.ids.next_id("obx");
        ctx.repo
            .enqueue_outbox(
                &retry_id,
                &retry_key,
                chat_id,
                "sendMessage",
                "",
                ctx.now_iso,
            )
            .await?;
    }
    Ok(HostTold::Soon)
}

async fn told_host<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    claim: &PaymentClaim,
) -> Result<HostTold, BotError> {
    may_tell_host_again(ctx, claim).await?;
    // An earlier try may have left the same card waiting.
    let key = format!("claim:{}", claim.id);
    ctx.repo.drop_waiting_message(&key).await?;
    Ok(HostTold::Yes)
}

/// Returns the chat a button was tapped in, and whether it is a private one.
fn tapped_in(cq: &TelegramCallbackQuery) -> (i64, bool) {
    cq.message.as_ref().map_or((cq.from.id, true), |m| {
        (m.chat.id, m.chat.chat_type == "private")
    })
}

/// Reads the amount from the first line of a QR caption, e.g. "Music (2027-01) — S$5.00".
fn qr_caption_cents(caption: &str) -> Option<u64> {
    let (_, amount) = caption.lines().next()?.rsplit_once(" — ")?;
    parse_sgd_to_cents(amount.trim().strip_prefix("S$")?).filter(|&cents| cents > 0)
}

/// Replaces the tapped message with a question for the host.
async fn ask_in_place<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> Result<(), BotError> {
    replace_tapped(ctx, cq, text, Some(keyboard)).await
}

/// Replaces the tapped message. One that only the person who tapped could see stays private.
/// All callers answer `cq` before calling this, so `callback_query_id` must be `None`.
async fn replace_tapped<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    text: String,
    keyboard: Option<InlineKeyboardMarkup>,
) -> Result<(), BotError> {
    let (chat_id, is_private) = tapped_in(cq);
    let message_id = cq.message.as_ref().map_or(0, |msg| msg.message_id);
    edit_or_send_private(
        ctx, chat_id, is_private, cq.from.id, None, message_id, text, keyboard,
    )
    .await?;
    Ok(())
}

/// Answers a tap on a claim that is no longer waiting, and takes the old buttons away.
async fn show_settled_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    claim: &PaymentClaim,
    answered: &mut bool,
) -> Result<(), BotError> {
    // Someone who pays more while a claim waits gets a new one for the whole amount.
    let pending = ctx.repo.list_pending_claims(&claim.plan_id).await?;
    let newer = pending
        .iter()
        .find(|newer| newer.member_user_id == claim.member_user_id)
        .filter(|_| claim.status == ClaimStatus::Cancelled);
    if let Some(newer) = newer {
        let text = "They paid more since, so the amount changed.";
        answer_callback(ctx, &cq.id, text, true, answered).await?;
        let (text, keyboard) = claim_card(ctx, plan_record, newer).await?;
        return ask_in_place(ctx, cq, text, keyboard).await;
    }

    let closed_by_host = claim.reviewed_by.as_ref() == Some(&plan_record.plan.host_user_id);
    let (sign, outcome) = match claim.status {
        ClaimStatus::Pending => ("⏳", "waiting"),
        ClaimStatus::Confirmed => ("✓", "already confirmed"),
        ClaimStatus::Rejected => ("✗", "marked not received"),
        ClaimStatus::Cancelled if closed_by_host => ("✓", "already marked as paid"),
        ClaimStatus::Cancelled => ("↩️", "undone by them"),
    };
    answer_callback(ctx, &cq.id, "Already processed.", false, answered).await?;
    // The list of waiting payments is about more than this claim, so it stays.
    let is_claim_card = |text: &str| !text.contains("Payments to Confirm");
    if let Some(msg) = &cq.message
        && msg.text.as_deref().is_some_and(is_claim_card)
    {
        let name = member_name(ctx, &claim.plan_id, &claim.member_user_id).await;
        let text = format!(
            "{sign} <b>{}</b>: <b>{}</b> from {} — {outcome}.",
            escape_html(&plan_record.plan.name),
            format_sgd_u64(claim.amount_cents),
            format_user_mention(&claim.member_user_id, &name),
        );
        let _ = replace_tapped(ctx, cq, text, None).await;
    }
    Ok(())
}

/// Asks the host to check their bank before a claim is confirmed.
pub(crate) async fn handle_confirm_claim_step1<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some((claim, plan_record)) = claim_for_host(cq, ctx, claim_id, answered).await? else {
        return Ok(());
    };
    if claim.status != ClaimStatus::Pending {
        return show_settled_claim(cq, ctx, &plan_record, &claim, answered).await;
    }

    let member_name = member_name(ctx, &claim.plan_id, &claim.member_user_id).await;
    let mut prompt_html = format!(
        "⚠️ <b>Verify in your bank app</b>\nDid you receive <b>{}</b> from {} for <b>{}</b>?",
        format_sgd_u64(claim.amount_cents),
        format_user_mention(&claim.member_user_id, &member_name),
        escape_html(&plan_record.plan.name),
    );
    let entries = ctx.repo.list_ledger_entries(&claim.plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance = balances.get(&claim.member_user_id).copied().unwrap_or(0);
    let owed = u64::try_from(balance).unwrap_or(0);
    if claim.amount_cents > owed {
        let _ = write!(
            prompt_html,
            "\n\nThey owe <b>{}</b> right now, so <b>{}</b> of it goes to later bills.",
            format_sgd_u64(owed),
            format_sgd_u64(claim.amount_cents - owed),
        );
    }
    let yes = CallbackAction::ConfirmClaimStep2 {
        claim_id: claim.id.clone(),
    };
    let other = CallbackAction::ConfirmClaimCustom {
        claim_id: claim.id.clone(),
    };
    let no = CallbackAction::RejectClaim { claim_id: claim.id };
    let back = CallbackAction::PendingClaims {
        plan_id: plan_record.plan.id.clone(),
    };
    let rows = [
        [
            callback_button("✅ Yes, I Got It", &yes),
            callback_button("✏️ Other Amount", &other),
        ],
        [
            callback_button("❌ Not Received", &no),
            callback_button("⬅️ Back", &back),
        ],
    ];
    let rows = rows.map(|row| row.into_iter().flatten().collect());

    let text = "Verify in your bank app first.";
    answer_callback(ctx, &cq.id, text, false, answered).await?;
    let keyboard = InlineKeyboardMarkup::new(rows.into());
    ask_in_place(ctx, cq, prompt_html, keyboard).await
}

pub(crate) async fn handle_confirm_claim_custom<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some((claim, plan_record)) = claim_for_host(cq, ctx, claim_id, answered).await? else {
        return Ok(());
    };
    if claim.status != ClaimStatus::Pending {
        return show_settled_claim(cq, ctx, &plan_record, &claim, answered).await;
    }

    let text = "Reply with the actual SGD amount.";
    answer_callback(ctx, &cq.id, text, false, answered).await?;

    let member_name = member_name(ctx, &claim.plan_id, &claim.member_user_id).await;
    let base_prompt = format!(
        "Reply with the actual SGD amount received from <b>{}</b> (claimed <b>{}</b> for <b>{}</b>).",
        escape_html(&member_name),
        format_sgd_u64(claim.amount_cents),
        escape_html(&plan_record.plan.name),
    );
    let (chat_id, is_private) = tapped_in(cq);
    let prompt = if is_private {
        base_prompt
    } else {
        let mention = format_user_mention(&cq.from.id.to_string(), &cq.from.display_name());
        format!("{mention}\n{base_prompt}")
    };

    let sent = send_force_reply_prompt(ctx, chat_id, &prompt, None).await?;
    save_confirm_custom_amt_session(
        ctx,
        &setup_session_key(chat_id, cq.from.id),
        &ConfirmCustomAmtSession {
            claim_id: claim.id,
            plan_id: plan_record.plan.id,
            prompt_message_id: message_id_opt(&sent),
        },
    )
    .await
}

/// Handles the host's reply with the amount that really arrived for a claim.
pub(crate) async fn handle_confirm_custom_amt_text_reply<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    record: &SetupSessionRecord,
    text: &str,
) -> Result<bool, BotError> {
    let Ok(mut session) = serde_json::from_str::<ConfirmCustomAmtSession>(&record.state_json)
    else {
        let _ = ctx.repo.delete_setup_session(session_key).await;
        return Ok(false);
    };
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();

    let claim = ctx.repo.get_claim(&session.claim_id).await?;
    let plan_record = match &claim {
        Some(claim) => ctx.repo.get_plan(&claim.plan_id).await?,
        None => None,
    };
    let (claim, plan_record) = match (claim, plan_record) {
        (Some(claim), Some(plan_record)) => (claim, plan_record),
        (claim, _) => {
            let text = if claim.is_none() {
                "Payment claim not found."
            } else {
                "Plan not found."
            };
            return end_custom_amount(ctx, msg, from, session_key, text).await;
        }
    };
    let host = &plan_record.plan.host_user_id;
    if *host != caller_id || (!is_private && plan_record.plan.chat_id != chat_id_str) {
        return end_custom_amount(ctx, msg, from, session_key, ONLY_HOST_REVIEWS).await;
    }
    if claim.status != ClaimStatus::Pending {
        return end_custom_amount(ctx, msg, from, session_key, "Already processed.").await;
    }

    let amount = parse_sgd_to_cents(text).and_then(|cents| i64::try_from(cents).ok());
    let Some(actual_cents) = amount else {
        let text = "Invalid SGD amount. Reply with a number like <code>5.50</code> (or /cancel).";
        let sent = send_force_reply_prompt(ctx, chat_id, text, Some(msg.message_id)).await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_confirm_custom_amt_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let mut transition = transition_claim(
        &claim,
        ClaimAction::Confirm,
        &caller_id,
        host,
        ctx.now_iso,
        ctx.ids.next_id("led"),
    )?;
    if let Some(entry) = transition.ledger_entry.as_mut() {
        entry.amount_cents = actual_cents;
        entry.note = Some("Confirmed (adjusted amount)".to_string());
    }
    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, transition.ledger_entry.as_ref())
        .await?;
    if !applied {
        return end_custom_amount(ctx, msg, from, session_key, "Already processed.").await;
    }
    ctx.repo.delete_setup_session(session_key).await?;

    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "claim_confirmed",
        Some(&caller_id),
        Some(&claim.member_user_id),
        Some(actual_cents),
        Some("adjusted".to_string()),
    )
    .await;

    let member_name = member_name(ctx, &claim.plan_id, &claim.member_user_id).await;
    let member_mention = format_user_mention(&claim.member_user_id, &member_name);
    let actual_str = format_sgd(actual_cents);
    let claimed_str = format_sgd_u64(claim.amount_cents);
    let escaped_plan = escape_html(&plan_record.plan.name);
    let confirmed_html = format!(
        "✓ Confirmed <b>{actual_str}</b> from {member_mention} ({escaped_plan}, adjusted from {claimed_str})."
    );
    let text = format!(
        "✅ Confirmed: <b>{actual_str}</b> for <b>{escaped_plan}</b> (adjusted from {claimed_str})."
    );
    let news = [(claim.member_user_id, text, None)];
    let untold = tell_members(ctx, &plan_record, &news, &confirmed_html, !is_private).await;
    let result = format!("{confirmed_html}{untold}");
    let reply_to = Some(msg.message_id);
    let _ = send_html(ctx, &chat_id_str, &result, reply_to, None).await;
    Ok(true)
}

/// Closes the question about the amount with a short explanation.
async fn end_custom_amount<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    text: &str,
) -> Result<bool, BotError> {
    ctx.repo.delete_setup_session(session_key).await?;
    send_private_reply(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        Some(from.id),
        text,
        Some(msg.message_id),
        None,
        true,
    )
    .await?;
    Ok(true)
}

async fn save_confirm_custom_amt_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &ConfirmCustomAmtSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(
            session_key,
            FLOW_CONFIRM_CUSTOM_AMT,
            &state_json,
            &expires_at,
        )
        .await?;
    Ok(())
}

/// Handles the member's Undo I Paid.
pub(crate) async fn handle_cancel_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    const NOT_FOUND: &str = "Payment claim not found.";
    const NOT_PENDING: &str = "Claim is no longer pending.";

    let caller_id = cq.from.id.to_string();
    let claim = ctx.repo.get_claim(claim_id).await?;
    let Some(claim) = claim.filter(|claim| claim.member_user_id == caller_id) else {
        return answer_callback(ctx, &cq.id, NOT_FOUND, true, answered).await;
    };
    if claim.status != ClaimStatus::Pending {
        return answer_callback(ctx, &cq.id, NOT_PENDING, true, answered).await;
    }
    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };
    if is_other_group(cq, &plan_record.plan) {
        return answer_callback(ctx, &cq.id, NOT_FOUND, true, answered).await;
    }

    let transition = transition_claim(
        &claim,
        ClaimAction::Cancel,
        &caller_id,
        &plan_record.plan.host_user_id,
        ctx.now_iso,
        String::new(),
    )?;
    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, None)
        .await?;
    if !applied {
        return answer_callback(ctx, &cq.id, NOT_PENDING, true, answered).await;
    }

    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "claim_cancelled",
        Some(&caller_id),
        Some(&claim.member_user_id),
        i64::try_from(claim.amount_cents).ok(),
        None,
    )
    .await;
    let text = "Undone. The host won't count it.";
    answer_callback(ctx, &cq.id, text, false, answered).await?;

    let (tap_chat_id, tap_is_private) = tapped_in(cq);
    let _ = clear_proof_session_for_claim(ctx, tap_chat_id, cq.from.id, claim_id).await;
    let updated_html = format!(
        "↩️ I Paid is undone (<b>{}</b> for <b>{}</b>).",
        format_sgd_u64(claim.amount_cents),
        escape_html(&plan_record.plan.name),
    );
    let _ = edit_or_send_private(
        ctx,
        tap_chat_id,
        tap_is_private,
        cq.from.id,
        None,
        // In a group this could be a message that everyone reads.
        cq.message
            .as_ref()
            .and_then(dm_edit_message_id)
            .unwrap_or(0),
        updated_html,
        open_plan_keyboard(&plan_record.plan.id),
    )
    .await;
    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    Ok(())
}

/// Lists the claims that wait for the host, one button each.
pub(crate) async fn handle_pending_claims<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    edit_message_id: Option<i64>,
    answered: &mut bool,
) -> Result<(), BotError> {
    let refusal = "Only the plan host can view pending claims.";
    let Some(plan_record) = plan_for_host(cq, ctx, plan_id, refusal, answered).await? else {
        return Ok(());
    };
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let (text, kb) = render_pending_claims(ctx, &plan_record, &pending).await?;

    let (tap_chat_id, tap_is_private) = tapped_in(cq);
    let replace_in_place = cq.message.as_ref().is_some_and(|m| {
        let prev_text = m.text.as_deref().unwrap_or("");
        (tap_is_private && prev_text.contains("Verify in your bank app"))
            || prev_text.contains("Payments to Confirm")
            || prev_text.contains("Pending Claims")
    });
    if let Some(mid) = edit_message_id.filter(|_| tap_is_private) {
        edit_or_send(ctx, &tap_chat_id.to_string(), mid, text, Some(kb)).await?;
    } else {
        // With message ID 0 there is nothing to edit, so the list comes as a new message.
        let edit_id = cq.message.as_ref().filter(|_| replace_in_place);
        edit_or_send_private(
            ctx,
            tap_chat_id,
            tap_is_private,
            cq.from.id,
            Some(&cq.id),
            edit_id.map_or(0, |m| m.message_id),
            text,
            Some(kb),
        )
        .await?;
    }
    answer_callback(ctx, &cq.id, "", false, answered).await
}

/// A waiting claim with the member's name, ready to show.
struct ClaimLine<'a> {
    claim: &'a PaymentClaim,
    name: String,
    mention: String,
}

async fn name_claims<'a, E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    claims: &'a [PaymentClaim],
) -> Result<Vec<ClaimLine<'a>>, BotError> {
    let uids: Vec<&str> = claims.iter().map(|c| c.member_user_id.as_str()).collect();
    let users = ctx.repo.get_users_by_ids(&uids).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
    let mut names = member_labels(&uids, &nicknames, &users);
    let lines = claims.iter().map(|claim| {
        let uid = &claim.member_user_id;
        // A member has one waiting claim per plan, so every name is taken once.
        let name = names.remove(uid).unwrap_or_default();
        let username = users.get(uid).and_then(|u| u.username.as_deref());
        let mention = format_user_mention_with_username(uid, &name, username);
        ClaimLine {
            claim,
            name,
            mention,
        }
    });
    Ok(lines.collect())
}

async fn render_pending_claims<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    pending: &[PaymentClaim],
) -> Result<(String, InlineKeyboardMarkup), BotError> {
    let plan_id = &plan_record.plan.id;
    let escaped_plan = escape_html(&plan_record.plan.name);
    let back_row = back_to_plan_button(plan_id).map(|btn| vec![btn]);
    if pending.is_empty() {
        let text = format!("No payments to confirm for <b>{escaped_plan}</b>.");
        let rows = back_row.into_iter().collect();
        return Ok((text, InlineKeyboardMarkup::new(rows)));
    }

    let mut text = format!(
        "<b>⏳ Payments to Confirm — {escaped_plan}</b> ({})\n\n",
        pending.len()
    );
    let mut rows = Vec::new();
    for (idx, line) in name_claims(ctx, plan_id, pending).await?.iter().enumerate() {
        let amt = format_sgd_u64(line.claim.amount_cents);
        let proof_badge = if line.claim.proof_file_id.is_some() {
            " · 📸 proof"
        } else {
            ""
        };
        let _ = writeln!(text, "• {}: <b>{amt}</b>{proof_badge}", line.mention);
        if idx < MAX_PENDING_CLAIM_BUTTONS {
            // Opens the check screen, which has the buttons for both answers.
            let check = callback_button(
                label_with_name("✅ ", &line.name, &format!(" ({amt})")),
                &CallbackAction::ConfirmClaim {
                    claim_id: line.claim.id.clone(),
                },
            );
            rows.extend(check.map(|btn| vec![btn]));
        }
    }
    text = clip_lines(&text);
    text.push_str("\nTap one to check it.");

    if pending.len() > 1 {
        let all = CallbackAction::BulkConfirm {
            plan_id: plan_id.clone(),
        };
        rows.extend(callback_button("✅ Confirm All", &all).map(|btn| vec![btn]));
    }
    rows.extend(back_row);
    Ok((text.trim_end().to_string(), InlineKeyboardMarkup::new(rows)))
}

/// Confirms or rejects one claim.
pub(crate) async fn handle_review_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    action: ClaimAction,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some((claim, plan_record)) = claim_for_host(cq, ctx, claim_id, answered).await? else {
        return Ok(());
    };
    let caller_id = cq.from.id.to_string();
    let transition = match transition_claim(
        &claim,
        action,
        &caller_id,
        &plan_record.plan.host_user_id,
        ctx.now_iso,
        ctx.ids.next_id("led"),
    ) {
        Ok(transition) => transition,
        Err(LedgerError::ClaimNotPending) => {
            return show_settled_claim(cq, ctx, &plan_record, &claim, answered).await;
        }
        Err(LedgerError::Unauthorized) => {
            return answer_callback(ctx, &cq.id, ONLY_HOST_REVIEWS, true, answered).await;
        }
        Err(err) => {
            let text = "Unable to process payment claim.";
            let _ = answer_callback(ctx, &cq.id, text, true, answered).await;
            return Err(err.into());
        }
    };
    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, transition.ledger_entry.as_ref())
        .await?;
    if !applied {
        return answer_callback(ctx, &cq.id, "Already processed.", false, answered).await;
    }

    let confirmed = action == ClaimAction::Confirm;
    let event = if confirmed {
        "claim_confirmed"
    } else {
        "claim_rejected"
    };
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        event,
        Some(&caller_id),
        Some(&claim.member_user_id),
        i64::try_from(claim.amount_cents).ok(),
        None,
    )
    .await;

    let name = member_name(ctx, &claim.plan_id, &claim.member_user_id).await;
    let mention = format_user_mention(&claim.member_user_id, &name);
    let amount = format_sgd_u64(claim.amount_cents);
    let plan_name = escape_html(&plan_record.plan.name);
    let (toast, result_html, member_text) = if confirmed {
        (
            format!("Confirmed {amount}!"),
            format!("✓ Confirmed <b>{amount}</b> from {mention} ({plan_name})."),
            format!("✅ Confirmed: <b>{amount}</b> for <b>{plan_name}</b>."),
        )
    } else {
        (
            "Marked not received.".to_string(),
            format!("✗ Marked not received — <b>{amount}</b> from {mention} ({plan_name})."),
            format!(
                "❌ The host hasn't received your <b>{amount}</b> for <b>{plan_name}</b>. Check your bank app, then pay or tap <b>I Paid</b> again."
            ),
        )
    };
    answer_callback(ctx, &cq.id, &toast, false, answered).await?;
    let keyboard = if confirmed {
        None
    } else {
        keyboard_to_pay_again(ctx, &claim).await?
    };
    let news = [(claim.member_user_id, member_text, keyboard)];
    finish_review(ctx, cq, &plan_record, &news, result_html).await;
    Ok(())
}

/// The ways to pay, for someone whose payment the host didn't receive.
async fn keyboard_to_pay_again<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    claim: &PaymentClaim,
) -> Result<Option<InlineKeyboardMarkup>, BotError> {
    let entries = ctx.repo.list_ledger_entries(&claim.plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let owed = balances.get(&claim.member_user_id).copied().unwrap_or(0);
    let claimed = i64::try_from(claim.amount_cents).unwrap_or(i64::MAX);
    let due = claimed.min(owed);
    Ok((due > 0).then(|| private_pay_keyboard(&claim.plan_id, due, due)))
}

/// Leads on from a message that ends something, back to the plan it was about.
fn open_plan_keyboard(plan_id: &str) -> Option<InlineKeyboardMarkup> {
    let open = CallbackAction::OpenPlan {
        plan_id: plan_id.to_owned(),
    };
    callback_button("📂 Open Plan", &open).map(|btn| InlineKeyboardMarkup::new(vec![vec![btn]]))
}

/// What the host does after one payment: the next one if more are waiting, or back to the plan.
async fn next_for_host<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
) -> Option<InlineKeyboardMarkup> {
    let waiting = ctx.repo.list_pending_claims(plan_id).await.ok()?.len();
    if waiting == 0 {
        return open_plan_keyboard(plan_id);
    }
    let next = CallbackAction::PendingClaims {
        plan_id: plan_id.to_owned(),
    };
    callback_button(format!("⏳ Payments to Confirm ({waiting})"), &next)
        .map(|btn| InlineKeyboardMarkup::new(vec![vec![btn]]))
}

/// Tells the members what came of a review, shows the result in place of its question, and
/// refreshes the billing card.
async fn finish_review<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    plan_record: &PlanRecord,
    news: &[News],
    result_html: String,
) {
    let (_, in_dm) = tapped_in(cq);
    // A message that only the host could see has no ID.
    let in_public = !in_dm && cq.message.as_ref().is_some_and(|msg| msg.message_id > 0);
    let untold = tell_members(ctx, plan_record, news, &result_html, in_public).await;
    let text = format!("{result_html}{untold}");
    let keyboard = if in_dm {
        next_for_host(ctx, &plan_record.plan.id).await
    } else {
        None
    };
    let _ = replace_tapped(ctx, cq, text, keyboard).await;
    let _ = refresh_cycle_summary_card(ctx, plan_record).await;
}

/// Who to tell something, what, and the buttons under it.
type News = (String, String, Option<InlineKeyboardMarkup>);

/// Tells members what came of their payment. Someone without DMs reads it in the plan's group,
/// where `group_html` is posted once unless it is there already. Returns what the host has to know
/// if that didn't reach everyone.
async fn tell_members<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    news: &[News],
    group_html: &str,
    shown_in_group: bool,
) -> String {
    let plan = &plan_record.plan;
    let is_host = |uid: &String| *uid == plan.host_user_id;
    let news: Vec<&News> = news.iter().filter(|(uid, ..)| !is_host(uid)).collect();
    let mut untold = 0;
    for some in news.chunks(CALLS_AT_ONCE) {
        let sends = some.iter().map(async |(user_id, text, keyboard)| {
            let (text, keyboard) = (text.clone(), keyboard.clone());
            has_dms(ctx, user_id).await && send_dm(ctx, user_id, text, keyboard).await.is_ok()
        });
        let told = join_all(sends).await;
        untold += told.into_iter().filter(|told| !told).count();
    }
    if untold == 0 || shown_in_group {
        return String::new();
    }
    if plan.chat_id.starts_with('-') {
        let text = group_html.to_owned();
        if send_to_plan_chat(ctx, plan_record, text, None)
            .await
            .is_ok()
        {
            return String::new();
        }
    }
    let who = match untold {
        1 if news.len() == 1 => "them".to_owned(),
        count => format!("{count} of them"),
    };
    format!("\n\n⚠️ I couldn't tell {who}, so please let them know.")
}

/// Fingerprints a set of claims, so that Yes, Confirm All only ever confirms the ones it listed.
fn claims_fingerprint(pending: &[PaymentClaim]) -> String {
    let mut claims: Vec<String> = pending
        .iter()
        .map(|claim| format!("{}={}", claim.id, claim.amount_cents))
        .collect();
    claims.sort_unstable();
    let claims = claims.join(",");
    let hash = claims.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{hash:08x}")
}

/// Asks the host to check every waiting payment before all of them are confirmed.
pub(crate) async fn handle_bulk_confirm_step1<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let host_plan = plan_for_host(cq, ctx, plan_id, ONLY_HOST_REVIEWS, answered).await?;
    let Some(plan_record) = host_plan else {
        return Ok(());
    };
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    if pending.is_empty() {
        return answer_callback(ctx, &cq.id, "No pending payments.", false, answered).await;
    }

    let count = pending.len();
    let noun = if count == 1 { "payment" } else { "payments" };
    let total = pending
        .iter()
        .fold(0_u64, |sum, claim| sum.saturating_add(claim.amount_cents));
    let mut list = String::new();
    for line in name_claims(ctx, plan_id, &pending).await? {
        let amount = format_sgd_u64(line.claim.amount_cents);
        let _ = writeln!(list, "• {}: <b>{amount}</b>", line.mention);
    }
    let prompt_html = format!(
        "⚠️ <b>Verify in your bank app</b>\nConfirm ALL <b>{count}</b> pending {noun} (<b>{}</b>) for <b>{}</b>?\n\n{}",
        format_sgd_u64(total),
        escape_html(&plan_record.plan.name),
        clip_lines(&list).trim_end(),
    );
    let yes = CallbackAction::BulkConfirmStep2 {
        plan_id: plan_id.to_owned(),
        claims: claims_fingerprint(&pending),
    };
    let back = CallbackAction::PendingClaims {
        plan_id: plan_id.to_owned(),
    };
    let row = [
        callback_button("✅ Yes, Confirm All", &yes),
        callback_button("⬅️ Back", &back),
    ];

    let text = "Verify in your bank app first.";
    answer_callback(ctx, &cq.id, text, false, answered).await?;
    let keyboard = InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()]);
    ask_in_place(ctx, cq, prompt_html, keyboard).await
}

/// Confirms every waiting payment, if they are still the ones the host was shown.
pub(crate) async fn handle_bulk_confirm_step2<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    claims: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let host_plan = plan_for_host(cq, ctx, plan_id, ONLY_HOST_REVIEWS, answered).await?;
    let Some(plan_record) = host_plan else {
        return Ok(());
    };
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    if !pending.is_empty() && claims != claims_fingerprint(&pending) {
        return handle_bulk_confirm_step1(cq, ctx, plan_id, answered).await;
    }

    let caller_id = cq.from.id.to_string();
    let mut confirmed: BTreeMap<String, u64> = BTreeMap::new();
    let mut failure = None;
    for claim in pending {
        let transition = transition_claim(
            &claim,
            ClaimAction::Confirm,
            &caller_id,
            &plan_record.plan.host_user_id,
            ctx.now_iso,
            ctx.ids.next_id("led"),
        );
        let applied = match transition {
            Ok(t) => ctx
                .repo
                .apply_claim_transition(&t.updated_claim, t.ledger_entry.as_ref())
                .await
                .map_err(BotError::from),
            Err(err) => Err(err.into()),
        };
        match applied {
            Ok(true) => {
                confirmed.insert(claim.member_user_id, claim.amount_cents);
            }
            Ok(false) => {}
            // Whatever was confirmed before this still has to be reported.
            Err(err) => failure = failure.or(Some(err)),
        }
    }
    let result = failure.map_or(Ok(()), Err);
    if confirmed.is_empty() {
        if result.is_ok() {
            answer_callback(ctx, &cq.id, "No pending payments.", false, answered).await?;
        }
        return result;
    }

    let count = confirmed.len();
    let total = confirmed
        .values()
        .fold(0_u64, |sum, &cents| sum.saturating_add(cents));
    log_plan_activity(
        ctx,
        plan_id,
        "bulk_confirmed",
        Some(&caller_id),
        None,
        i64::try_from(total).ok(),
        Some(count.to_string()),
    )
    .await;

    let noun = if count == 1 { "payment" } else { "payments" };
    let plan_name = escape_html(&plan_record.plan.name);
    let toast = format!("Confirmed {count} {noun}.");
    answer_callback(ctx, &cq.id, &toast, false, answered).await?;
    let result_html = format!(
        "✓ Confirmed {count} pending {noun} (<b>{}</b>) for <b>{plan_name}</b>.",
        format_sgd_u64(total),
    );
    let news: Vec<News> = confirmed
        .into_iter()
        .map(|(member_user_id, cents)| {
            let amount = format_sgd_u64(cents);
            let text = format!("✅ Confirmed: <b>{amount}</b> for <b>{plan_name}</b>.");
            (member_user_id, text, None)
        })
        .collect();
    finish_review(ctx, cq, &plan_record, &news, result_html).await;
    result
}

/// The buttons under a claim, with one for all of them if `has_others` are waiting too.
pub(crate) fn host_confirm_keyboard(
    claim_id: &str,
    plan_id: &str,
    has_others: bool,
) -> InlineKeyboardMarkup {
    let confirm = CallbackAction::ConfirmClaim {
        claim_id: claim_id.to_owned(),
    };
    let reject = CallbackAction::RejectClaim {
        claim_id: claim_id.to_owned(),
    };
    let all = CallbackAction::BulkConfirm {
        plan_id: plan_id.to_owned(),
    };
    let first_row = [
        callback_button("✅ Confirm", &confirm),
        callback_button("❌ Not Received", &reject),
    ];
    let mut rows = vec![first_row.into_iter().flatten().collect()];
    if has_others {
        rows.extend(callback_button("✅ Confirm All", &all).map(|btn| vec![btn]));
    }
    InlineKeyboardMarkup::new(rows)
}
