use ledger_core::{
    CivilDate, ClaimAction, ClaimStatus, LedgerError, MemberStatus, PaymentClaim, PlanStatus,
    compute_member_balances, transition_claim, validate_new_claim,
};
use paynow_qr::{PayNowPayloadOptions, PngOptions, generate_paynow_qr_png};
use storage::SqlExecutor;

use crate::callbacks::{CallbackAction, decode_callback};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{escape_html, format_sgd};
use crate::setup_flow::{callback_button, handle_edit_callback, handle_setup_callback};
use crate::telegram_api::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, EphemeralMessageParameters,
    InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup, SendMessageRequest, SendPhotoRequest,
    TelegramApi, TelegramCallbackQuery,
};

const MAX_PAYNOW_REF_LEN: usize = 25;
const QR_EXPIRY_DAYS: i32 = 14;
const SNOOZE_DAYS: i32 = 2;

/// Dispatches an incoming Telegram inline-keyboard callback query.
///
/// Guarantees that `answer_callback_query` is called on every path (including storage/API errors,
/// unauthorized taps, stale buttons, settled balances, and ephemeral QR delivery).
pub async fn handle_callback_query<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
) -> Result<(), BotError> {
    let mut answered = false;

    let Some(raw_data) = cq.data.as_deref() else {
        answer_callback(
            ctx,
            &cq.id,
            "This button is no longer valid.",
            true,
            &mut answered,
        )
        .await?;
        return Ok(());
    };

    let Some(action) = decode_callback(raw_data) else {
        answer_callback(
            ctx,
            &cq.id,
            "This button is no longer valid.",
            true,
            &mut answered,
        )
        .await?;
        return Ok(());
    };

    let res = match action {
        CallbackAction::Join { plan_id } => handle_join(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::Qr { plan_id } => handle_qr(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::Paid { plan_id } => handle_paid(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::ConfirmClaim { claim_id } => {
            handle_review_claim(cq, ctx, &claim_id, ClaimAction::Confirm, &mut answered).await
        }
        CallbackAction::RejectClaim { claim_id } => {
            handle_review_claim(cq, ctx, &claim_id, ClaimAction::Reject, &mut answered).await
        }
        CallbackAction::BulkConfirm { plan_id } => {
            handle_bulk_confirm(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::Snooze { plan_id } => handle_snooze(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::Setup { key, value } => {
            let r = handle_setup_callback(ctx, cq, &key, &value).await;
            if r.is_ok() || matches!(r, Err(BotError::Telegram(_))) {
                answered = true;
            }
            r
        }
        CallbackAction::Edit { plan_id, field } => {
            let r = handle_edit_callback(ctx, cq, &plan_id, &field).await;
            if r.is_ok() || matches!(r, Err(BotError::Telegram(_))) {
                answered = true;
            }
            r
        }
    };

    if res.is_err() && !answered {
        let _ = answer_callback(
            ctx,
            &cq.id,
            "Something went wrong. Please try again.",
            true,
            &mut answered,
        )
        .await;
    }

    res
}

async fn handle_join<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "That plan could not be found.", true, answered).await?;
        return Ok(());
    };

    if plan_record.plan.status == PlanStatus::Archived {
        answer_callback(ctx, &cq.id, "This plan has been archived.", true, answered).await?;
        return Ok(());
    }

    let user_id = cq.from.id.to_string();
    ctx.repo
        .upsert_plan_member(plan_id, &user_id, MemberStatus::Active, ctx.now_iso)
        .await?;

    answer_callback(
        ctx,
        &cq.id,
        &format!("Joined {}!", plan_record.plan.name),
        false,
        answered,
    )
    .await
}

async fn handle_qr<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "That plan could not be found.", true, answered).await?;
        return Ok(());
    };

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = match compute_member_balances(&entries) {
        Ok(b) => b,
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to compute your balance.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };

    let user_id = cq.from.id.to_string();
    let bal = balances.get(&user_id).copied().unwrap_or(0);

    if bal == 0 {
        answer_callback(ctx, &cq.id, "You're all settled!", true, answered).await?;
        return Ok(());
    }
    if bal < 0 {
        let credit = format_sgd_abs(bal);
        answer_callback(
            ctx,
            &cq.id,
            &format!("You're in credit ({credit}) — nothing to pay!"),
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let Ok(amount_cents) = u64::try_from(bal) else {
        answer_callback(
            ctx,
            &cq.id,
            "Unable to compute payment amount.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    if plan_record.paynow_proxy_mask == "REDACTED" {
        answer_callback(
            ctx,
            &cq.id,
            "This plan's PayNow details have been redacted.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let proxy = match ctx.repo.get_decrypted_plan_proxy(plan_id).await {
        Ok(Some(proxy)) => proxy,
        Ok(None) => {
            answer_callback(
                ctx,
                &cq.id,
                "This plan does not have an active PayNow proxy configured.",
                true,
                answered,
            )
            .await?;
            return Ok(());
        }
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to load PayNow details for this plan.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };

    let today_sgt = ctx.today_sgt();
    let reference = build_paynow_reference(&plan_record.plan.name, today_sgt);
    let expiry_date = match today_sgt.add_days(QR_EXPIRY_DAYS) {
        Ok(d) => d,
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to compute QR expiry date.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };
    let expiry_sgt = format!(
        "{:04}{:02}{:02}",
        expiry_date.year(),
        expiry_date.month(),
        expiry_date.day()
    );

    let qr = match generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(amount_cents),
            editable: false,
            expiry_sgt: Some(&expiry_sgt),
            merchant_name: Some(&plan_record.plan.name),
            reference: Some(&reference),
        },
        PngOptions::default(),
    ) {
        Ok(qr) => qr,
        Err(err) => {
            let _ =
                answer_callback(ctx, &cq.id, "Unable to generate PayNow QR.", true, answered).await;
            return Err(err.into());
        }
    };

    let amount_str = format_sgd(bal);
    let caption = format!(
        "<b>{}</b>\nAmount due: <b>{}</b>\nPayNow: <code>{}</code>\nRef: <code>{}</code>\n\nScan with your banking app, then tap <b>I've Paid</b>.",
        escape_html(&plan_record.plan.name),
        amount_str,
        escape_html(&plan_record.paynow_proxy_mask),
        escape_html(&reference),
    );
    let reply_markup = callback_button(
        format!("✅ I've Paid {amount_str}"),
        &CallbackAction::Paid {
            plan_id: plan_id.to_owned(),
        },
    )
    .map(|btn| {
        ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
            inline_keyboard: vec![vec![btn]],
        })
    });
    let filename = format!("paynow-{plan_id}.png");

    // Primary: Bot API 10.3 ephemeral private photo bound to this callback query.
    let ephemeral_res = ctx
        .api
        .send_photo(SendPhotoRequest {
            chat_id: None,
            photo_png: qr.png.clone(),
            filename: filename.clone(),
            caption: Some(caption.clone()),
            parse_mode: Some("HTML"),
            reply_markup: reply_markup.clone(),
            ephemeral: Some(EphemeralMessageParameters {
                callback_query_id: Some(cq.id.clone()),
                receiver_user_id: None,
                replace_callback_query_message: None,
            }),
        })
        .await;

    if ephemeral_res.is_ok() {
        answer_callback(ctx, &cq.id, "PayNow QR sent!", false, answered).await?;
        return Ok(());
    }

    // Fallback 1: Direct DM photo when caller previously opted in via `/start`.
    let dm_enabled = matches!(ctx.repo.get_user(&user_id).await, Ok(Some(u)) if u.dm_enabled);

    if dm_enabled {
        let dm_res = ctx
            .api
            .send_photo(SendPhotoRequest {
                chat_id: Some(user_id.clone()),
                photo_png: qr.png,
                filename,
                caption: Some(caption),
                parse_mode: Some("HTML"),
                reply_markup,
                ephemeral: None,
            })
            .await;

        if dm_res.is_ok() {
            answer_callback(ctx, &cq.id, "Sent your PayNow QR in DM!", false, answered).await?;
            return Ok(());
        }
    }

    // Fallback 2: Deep-link prompt in group (never leaking the member's balance publicly).
    answer_callback(
        ctx,
        &cq.id,
        "Tap the link in chat to receive your private PayNow QR in DM.",
        false,
        answered,
    )
    .await?;

    let target_chat_id = cq
        .message
        .as_ref()
        .map(|m| m.chat.id.to_string())
        .unwrap_or_else(|| plan_record.plan.chat_id.clone());
    let mention = format_user_mention(&user_id, &cq.from.display_name());
    let deeplink_url = format!("https://t.me/{}?start=qr_{plan_id}", ctx.bot_username);
    let kb = InlineKeyboardMarkup {
        inline_keyboard: vec![vec![InlineKeyboardButton::url(
            "💳 Get Private PayNow QR",
            deeplink_url,
        )]],
    };

    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(target_chat_id),
            text: format!(
                "{mention}, tap below to open a private DM and receive your PayNow QR for <b>{}</b>.",
                escape_html(&plan_record.plan.name)
            ),
            parse_mode: Some("HTML"),
            reply_to_message_id: None,
            reply_markup: Some(ReplyMarkup::InlineKeyboard(kb)),
            ephemeral: None,
        })
        .await?;

    Ok(())
}

async fn handle_paid<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "That plan could not be found.", true, answered).await?;
        return Ok(());
    };

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = match compute_member_balances(&entries) {
        Ok(b) => b,
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to compute your balance.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };

    let user_id = cq.from.id.to_string();
    let bal = balances.get(&user_id).copied().unwrap_or(0);
    if bal <= 0 {
        answer_callback(ctx, &cq.id, "You're already settled!", true, answered).await?;
        return Ok(());
    }

    let Ok(amount_cents) = u64::try_from(bal) else {
        answer_callback(
            ctx,
            &cq.id,
            "Unable to compute payment amount.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    let existing_pending = ctx.repo.list_pending_claims(plan_id).await?;
    match validate_new_claim(&existing_pending, &user_id, amount_cents) {
        Ok(()) => {}
        Err(LedgerError::DuplicatePendingClaim) => {
            answer_callback(
                ctx,
                &cq.id,
                "You already have a pending payment claim waiting for host confirmation.",
                true,
                answered,
            )
            .await?;
            return Ok(());
        }
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to submit payment claim.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    }

    let claim_id = ctx.ids.next_id("clm");
    let claim = PaymentClaim {
        id: claim_id.clone(),
        plan_id: plan_id.to_owned(),
        member_user_id: user_id.clone(),
        amount_cents,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: ctx.now_iso.to_owned(),
        reviewed_at: None,
    };

    let created = ctx.repo.create_pending_claim(&claim).await?;
    if !created {
        answer_callback(
            ctx,
            &cq.id,
            "You already have a pending payment claim waiting for host confirmation.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let amount_str = format_sgd(bal);
    let member_mention = format_user_mention(&user_id, &cq.from.display_name());
    let card_text = format!(
        "💸 <b>Payment Claim</b> — <b>{}</b>\n\
         {member_mention} reported paying <b>{amount_str}</b>.\n\
         Host: please confirm once received in your bank app.",
        escape_html(&plan_record.plan.name)
    );
    let card_kb = host_confirm_keyboard(&claim_id, plan_id, &amount_str);

    if let Err(err) = ctx
        .api
        .send_message(SendMessageRequest {
            chat_id: Some(plan_record.plan.chat_id.clone()),
            text: card_text.clone(),
            parse_mode: Some("HTML"),
            reply_to_message_id: None,
            reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb.clone())),
            ephemeral: None,
        })
        .await
    {
        if let Ok(cancel) = transition_claim(
            &claim,
            ClaimAction::Cancel,
            &user_id,
            &plan_record.plan.host_user_id,
            ctx.now_iso,
            String::new(),
        ) {
            let _ = ctx
                .repo
                .apply_claim_transition(&cancel.updated_claim, None)
                .await;
        }
        return Err(err.into());
    }

    // Best-effort host DM copy when the host has opted into DM notifications.
    if plan_record.plan.host_user_id != plan_record.plan.chat_id
        && let Ok(Some(host_user)) = ctx.repo.get_user(&plan_record.plan.host_user_id).await
        && host_user.dm_enabled
    {
        let _ = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.host_user_id.clone()),
                text: card_text,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb)),
                ephemeral: None,
            })
            .await;
    }

    answer_callback(
        ctx,
        &cq.id,
        "Payment claim submitted! Waiting for host confirmation.",
        false,
        answered,
    )
    .await
}

async fn handle_review_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    action: ClaimAction,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(claim) = ctx.repo.get_claim(claim_id).await? else {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    };

    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let caller_id = cq.from.id.to_string();
    if caller_id != plan_record.plan.host_user_id {
        answer_callback(
            ctx,
            &cq.id,
            "Only the plan host can confirm or reject payments.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let ledger_entry_id = match action {
        ClaimAction::Confirm => ctx.ids.next_id("led"),
        ClaimAction::Reject | ClaimAction::Cancel => String::new(),
    };

    let transition = match transition_claim(
        &claim,
        action,
        &caller_id,
        &plan_record.plan.host_user_id,
        ctx.now_iso,
        ledger_entry_id,
    ) {
        Ok(transition) => transition,
        Err(LedgerError::ClaimNotPending) => {
            answer_callback(ctx, &cq.id, "Already processed.", false, answered).await?;
            return Ok(());
        }
        Err(LedgerError::Unauthorized) => {
            answer_callback(
                ctx,
                &cq.id,
                "Only the plan host can confirm or reject payments.",
                true,
                answered,
            )
            .await?;
            return Ok(());
        }
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to process payment claim.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };

    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, transition.ledger_entry.as_ref())
        .await?;

    if !applied {
        answer_callback(ctx, &cq.id, "Already processed.", false, answered).await?;
        return Ok(());
    }

    let member_name = if let Ok(Some(u)) = ctx.repo.get_user(&claim.member_user_id).await {
        u.display_name
    } else {
        format!("User {}", claim.member_user_id)
    };
    let member_mention = format_user_mention(&claim.member_user_id, &member_name);
    let amount_str = format_sgd_u64(claim.amount_cents);
    let escaped_plan = escape_html(&plan_record.plan.name);

    let (toast, updated_html) = match action {
        ClaimAction::Confirm => (
            format!("Confirmed {amount_str}!"),
            format!(
                "✓ Confirmed — <b>{amount_str}</b> from {member_mention} for <b>{escaped_plan}</b>."
            ),
        ),
        ClaimAction::Reject | ClaimAction::Cancel => (
            "Marked not received.".to_string(),
            format!(
                "✗ Marked not received — <b>{amount_str}</b> claim from {member_mention} for <b>{escaped_plan}</b>."
            ),
        ),
    };

    answer_callback(ctx, &cq.id, &toast, false, answered).await?;

    if let Some(msg) = &cq.message {
        edit_or_send(ctx, &msg.chat.id.to_string(), msg.message_id, updated_html).await?;
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id),
                text: updated_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
    }

    Ok(())
}

async fn handle_bulk_confirm<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let caller_id = cq.from.id.to_string();
    if caller_id != plan_record.plan.host_user_id {
        answer_callback(
            ctx,
            &cq.id,
            "Only the plan host can confirm or reject payments.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let mut confirmed_count = 0usize;
    let mut total_confirmed_cents = 0u64;

    for claim in pending {
        let ledger_entry_id = ctx.ids.next_id("led");
        let transition = match transition_claim(
            &claim,
            ClaimAction::Confirm,
            &caller_id,
            &plan_record.plan.host_user_id,
            ctx.now_iso,
            ledger_entry_id,
        ) {
            Ok(t) => t,
            Err(LedgerError::ClaimNotPending) => continue,
            Err(err) => {
                let _ = answer_callback(
                    ctx,
                    &cq.id,
                    "Unable to confirm pending payments.",
                    true,
                    answered,
                )
                .await;
                return Err(err.into());
            }
        };

        if ctx
            .repo
            .apply_claim_transition(&transition.updated_claim, transition.ledger_entry.as_ref())
            .await?
        {
            confirmed_count += 1;
            total_confirmed_cents = total_confirmed_cents.saturating_add(claim.amount_cents);
        }
    }

    if confirmed_count == 0 {
        answer_callback(
            ctx,
            &cq.id,
            "No pending payments to confirm.",
            false,
            answered,
        )
        .await?;
        return Ok(());
    }

    let noun = if confirmed_count == 1 {
        "payment"
    } else {
        "payments"
    };
    let toast = format!("Confirmed {confirmed_count} pending {noun}.");
    let summary_html = format!(
        "✓ Confirmed {confirmed_count} pending {noun} (<b>{}</b>) for <b>{}</b>.",
        format_sgd_u64(total_confirmed_cents),
        escape_html(&plan_record.plan.name)
    );

    answer_callback(ctx, &cq.id, &toast, false, answered).await?;

    if let Some(msg) = &cq.message {
        edit_or_send(ctx, &msg.chat.id.to_string(), msg.message_id, summary_html).await?;
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id),
                text: summary_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
    }

    Ok(())
}

async fn handle_snooze<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(_plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "That plan could not be found.", true, answered).await?;
        return Ok(());
    };

    let snoozed_until = match ctx.today_sgt().add_days(SNOOZE_DAYS) {
        Ok(d) => d,
        Err(err) => {
            let _ =
                answer_callback(ctx, &cq.id, "Unable to snooze reminders.", true, answered).await;
            return Err(err.into());
        }
    };

    let user_id = cq.from.id.to_string();
    ctx.repo
        .set_member_snooze(plan_id, &user_id, snoozed_until, ctx.now_iso)
        .await?;

    answer_callback(
        ctx,
        &cq.id,
        "Reminders snoozed for 48 hours.",
        false,
        answered,
    )
    .await
}

fn host_confirm_keyboard(claim_id: &str, plan_id: &str, amount_str: &str) -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    if let Some(btn) = callback_button(
        format!("✓ Confirm {amount_str}"),
        &CallbackAction::ConfirmClaim {
            claim_id: claim_id.to_owned(),
        },
    ) {
        row1.push(btn);
    }
    if let Some(btn) = callback_button(
        "✗ Not Received",
        &CallbackAction::RejectClaim {
            claim_id: claim_id.to_owned(),
        },
    ) {
        row1.push(btn);
    }

    let mut rows = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    if let Some(btn) = callback_button(
        "✓✓ Bulk Confirm All Pending",
        &CallbackAction::BulkConfirm {
            plan_id: plan_id.to_owned(),
        },
    ) {
        rows.push(vec![btn]);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

/// Builds a `<= 25`-byte ASCII PayNow reference string `"{short_plan}-{YYYYMM}"`.
fn build_paynow_reference(plan_name: &str, today_sgt: CivilDate) -> String {
    let cycle_compact = today_sgt.cycle_key().replace('-', "");
    let max_prefix = MAX_PAYNOW_REF_LEN.saturating_sub(cycle_compact.len() + 1);
    let mut short_plan: String = plan_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(max_prefix)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if short_plan.is_empty() {
        short_plan.push_str("CENVY");
    }
    format!("{short_plan}-{cycle_compact}")
}

async fn answer_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    callback_query_id: &str,
    text: &str,
    show_alert: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    *answered = true;
    ctx.api
        .answer_callback_query(AnswerCallbackQueryRequest {
            callback_query_id: callback_query_id.to_owned(),
            text: Some(text.to_owned()),
            show_alert: Some(show_alert),
        })
        .await?;
    Ok(())
}

async fn edit_or_send<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    message_id: i64,
    text: String,
) -> Result<(), BotError> {
    let edit_res = ctx
        .api
        .edit_message_text(EditMessageTextRequest {
            chat_id: chat_id.to_owned(),
            message_id,
            text: text.clone(),
            parse_mode: Some("HTML"),
            reply_markup: None,
        })
        .await;

    if edit_res.is_err() {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id.to_owned()),
                text,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
    }

    Ok(())
}

fn format_user_mention(user_id: &str, display_name: &str) -> String {
    format!(
        r#"<a href="tg://user?id={}">{}</a>"#,
        escape_html(user_id),
        escape_html(display_name)
    )
}

fn format_sgd_u64(cents: u64) -> String {
    match i64::try_from(cents) {
        Ok(v) => format_sgd(v),
        Err(_) => {
            let dollars = cents / 100;
            let rem = cents % 100;
            format!("S${dollars}.{rem:02}")
        }
    }
}

fn format_sgd_abs(cents: i64) -> String {
    let abs_cents = i128::from(cents).abs();
    let dollars = abs_cents / 100;
    let rem = abs_cents % 100;
    format!("S${dollars}.{rem:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paynow_reference_stays_within_25_ascii_bytes() {
        let date = CivilDate::new(2026, 4, 15).expect("valid date");

        let standard = build_paynow_reference("Spotify Family", date);
        assert_eq!(standard, "SPOTIFYFAMILY-202604");
        assert!(standard.len() <= MAX_PAYNOW_REF_LEN);
        assert!(standard.is_ascii());

        let long_name =
            build_paynow_reference("Super Ultra Mega Family Streaming Bundle 2026", date);
        assert!(long_name.len() <= MAX_PAYNOW_REF_LEN);
        assert!(long_name.ends_with("-202604"));
        assert!(long_name.is_ascii());

        let non_ascii = build_paynow_reference("🎵家庭计划🎶", date);
        assert_eq!(non_ascii, "CENVY-202604");
        assert!(non_ascii.len() <= MAX_PAYNOW_REF_LEN);
    }
}
