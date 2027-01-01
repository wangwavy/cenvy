use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use ledger_core::{
    CivilDate, ClaimAction, ClaimStatus, LedgerEntryKind, LedgerError, MemberStatus, PaymentClaim,
    PlanMember, PlanStatus, ReminderTone, compute_member_balances, preview_member_share_cents,
    transition_claim, validate_new_claim,
};
use paynow_qr::{PayNowPayloadOptions, PayNowProxy, PngOptions, generate_paynow_qr_png};
use serde::{Deserialize, Serialize};
use storage::{
    ActivityLogRecord, MAX_ACTIVITY_LOGS_PER_PLAN, PlanRecord, SetupSessionRecord, SqlExecutor,
};

use crate::callbacks::{CallbackAction, decode_callback};
use crate::commands::{
    BillNowOutcome, cancel_setup_for_user, check_unfilled_seats_warning, execute_billnow_for_plan,
    invite_keyboard, refresh_cycle_summary_card, send_editplan_view, send_help_view,
    send_private_reply, send_private_reply_for_callback, send_status_view,
};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::edit_flow::handle_edit_callback_with_answered;
use crate::formatting::{
    ReminderMember, escape_html, format_reminder_text, format_sgd, format_sgd_abs, format_sgd_u64,
    format_sgt_timestamp_from_iso, format_short_month_year, format_user_mention,
    format_user_mention_with_username, parse_sgd_to_cents, truncate_label,
};
use crate::members::{handle_leave_plan_callback, handle_member_action_callback};
use crate::proof_flow::{clear_proof_session_for_claim, handle_attach_proof_callback};
use crate::router::upsert_sender;
use crate::scheduler::reminder_keyboard;
use crate::setup_flow::{
    SETUP_SESSION_TTL_SECS, callback_button, dm_edit_message_id, edit_or_send,
    edit_or_send_private, handle_setup_callback_with_answered, matches_group_prompt,
    message_id_opt, send_force_reply_prompt, setup_session_key, start_new_plan_for_user,
};
use crate::telegram_api::{
    AnswerCallbackQueryRequest, EphemeralMessageParameters, InlineKeyboardButton,
    InlineKeyboardMarkup, LinkPreviewOptions, ReplyMarkup, SendMessageRequest, SendPhotoRequest,
    TelegramApi, TelegramCallbackQuery, TelegramMessage, TelegramUser,
};

pub(crate) const FLOW_CONFIRM_CUSTOM_AMT: &str = "confirm_custom_amt";

const MAX_PENDING_CLAIM_BUTTONS: usize = 20;
const MAX_ACTIVITY_DISPLAY_EVENTS: usize = 15;
const MAX_ACTIVITY_HTML_CHARS: usize = 3_800;
const MAX_CALLBACK_ALERT_CHARS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfirmCustomAmtSession {
    claim_id: String,
    plan_id: String,
    #[serde(default)]
    prompt_message_id: Option<i64>,
}

const MAX_PAYNOW_REF_LEN: usize = 25;
const MAX_PAYNOW_PAYER_LEN: usize = 8;
const MAX_PAYNOW_AMOUNT_CENTS: u64 = 99_999_999;
const QR_EXPIRY_DAYS: i32 = 14;
const SNOOZE_DAYS: i32 = 2;
const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Generated PayNow QR image, caption, filename, and inline keyboard shared by group & DM flows.
pub(crate) struct MemberQrArtifact {
    pub photo_png: Vec<u8>,
    pub filename: String,
    pub caption: String,
    pub reply_markup: Option<ReplyMarkup>,
    #[cfg(test)]
    pub payload: String,
}

/// Outcome of preparing a member's PayNow QR for a plan.
pub(crate) enum MemberQrOutcome {
    Ready(MemberQrArtifact),
    Message(String),
}

/// Builds a PayNow QR PNG, standardized caption, and optional action keyboard.
///
/// - When `balance_cents > 0 && multiplier.is_none()`: locked-amount QR with 14-day expiry and `[ ✅ I Paid {amt} ]`.
/// - When `balance_cents <= 0` or `multiplier.is_some()`: computes `preview_member_share_cents`:
///   - If `Some(share)`: locked-amount QR (`editable: false`) for `share * mult` with 14-day expiry,
///     plus `[ 2× (S$...) ]` / `[ 3× (S$...) ]` top-up buttons for non-host single-cycle previews.
///   - If `None`: falls back to an editable-amount QR (`editable: true`, no expiry) when `multiplier.is_none()`,
///     or returns `LedgerError::InvalidAmount` if a multiplier was requested without a known share.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_member_qr_artifact(
    plan_record: &PlanRecord,
    members: &[PlanMember],
    proxy: &PayNowProxy,
    balance_cents: i64,
    caller_user_id: &str,
    payer_display_name: Option<&str>,
    today_sgt: CivilDate,
    cycle_key: Option<&str>,
    multiplier: Option<u8>,
) -> Result<MemberQrArtifact, BotError> {
    let escaped_name = escape_html(&plan_record.plan.name);
    let escaped_mask = escape_html(&plan_record.paynow_proxy_mask);
    let is_host = caller_user_id == plan_record.plan.host_user_id;
    let payer_for_ref = (!is_host).then_some(payer_display_name).flatten();

    if balance_cents > 0 && multiplier.is_none() {
        let amount_cents = u64::try_from(balance_cents)
            .ok()
            .filter(|&v| v <= MAX_PAYNOW_AMOUNT_CENTS)
            .ok_or(LedgerError::InvalidAmount)?;
        let reference = build_paynow_reference(&plan_record.plan.name, today_sgt, payer_for_ref);
        let expiry_date = today_sgt.add_days(QR_EXPIRY_DAYS)?;
        let expiry_sgt = format!(
            "{:04}{:02}{:02}",
            expiry_date.year(),
            expiry_date.month(),
            expiry_date.day()
        );

        let qr = generate_paynow_qr_png(
            &PayNowPayloadOptions {
                proxy,
                amount_cents: Some(amount_cents),
                editable: false,
                expiry_sgt: Some(&expiry_sgt),
                merchant_name: Some(&plan_record.plan.name),
                reference: Some(&reference),
            },
            PngOptions::default(),
        )?;

        let amount_str = format_sgd(balance_cents);
        let header = match cycle_key {
            Some(ck) => format!(
                "<b>{escaped_name}</b> (<code>{}</code>) — <b>{amount_str}</b>",
                escape_html(ck)
            ),
            None => format!("<b>{escaped_name}</b> — <b>{amount_str}</b>"),
        };
        let caption = format!(
            "{header}\nPayNow: <code>{escaped_mask}</code> • Ref: <code>{}</code>\nSave to gallery or scan, then tap <b>I Paid</b>.",
            escape_html(&reference),
        );
        let reply_markup = callback_button(
            format!("✅ I Paid {amount_str}"),
            &CallbackAction::Paid {
                plan_id: plan_record.plan.id.clone(),
            },
        )
        .map(|btn| {
            ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
                inline_keyboard: vec![vec![btn]],
            })
        });

        Ok(MemberQrArtifact {
            photo_png: qr.png,
            filename: format!("paynow-{}.png", plan_record.plan.id),
            caption,
            reply_markup,
            #[cfg(test)]
            payload: qr.payload,
        })
    } else if let Some(share) = preview_member_share_cents(&plan_record.plan, members) {
        let mult = u64::from(multiplier.unwrap_or(1));
        if mult == 0 {
            return Err(LedgerError::InvalidAmount.into());
        }
        let target_cents = share
            .checked_mul(mult)
            .filter(|&v| (1..=MAX_PAYNOW_AMOUNT_CENTS).contains(&v))
            .ok_or(LedgerError::InvalidAmount)?;

        let reference = build_paynow_reference(&plan_record.plan.name, today_sgt, payer_for_ref);
        let expiry_date = today_sgt.add_days(QR_EXPIRY_DAYS)?;
        let expiry_sgt = format!(
            "{:04}{:02}{:02}",
            expiry_date.year(),
            expiry_date.month(),
            expiry_date.day()
        );

        let qr = generate_paynow_qr_png(
            &PayNowPayloadOptions {
                proxy,
                amount_cents: Some(target_cents),
                editable: false,
                expiry_sgt: Some(&expiry_sgt),
                merchant_name: Some(&plan_record.plan.name),
                reference: Some(&reference),
            },
            PngOptions::default(),
        )?;

        let amount_str = format_sgd_u64(target_cents);
        let escaped_ref = escape_html(&reference);
        let caption = if let Some(m) = multiplier {
            format!(
                "<b>{escaped_name}</b> — {m}× Share: <b>{amount_str}</b> (locked)\n\
                 PayNow: <code>{escaped_mask}</code> • Ref: <code>{escaped_ref}</code>\n\
                 Locked for {m} cycles."
            )
        } else if is_host {
            format!(
                "<b>{escaped_name}</b> — Host Preview (<b>{amount_str}</b>/person)\n\
                 PayNow: <code>{escaped_mask}</code> • Ref: <code>{escaped_ref}</code>\n\
                 Locked to 1 share. Save or forward to friends."
            )
        } else if balance_cents < 0 {
            let credit = format_sgd_abs(balance_cents);
            format!(
                "<b>{escaped_name}</b> — Credit: <b>{credit}</b>\n\
                 1-cycle share: <b>{amount_str}</b> (locked) • Ref: <code>{escaped_ref}</code>\n\
                 Paid ahead. Tap below to top up 2× or 3×."
            )
        } else {
            format!(
                "<b>{escaped_name}</b> — Share: <b>{amount_str}</b> (locked)\n\
                 PayNow: <code>{escaped_mask}</code> • Ref: <code>{escaped_ref}</code>\n\
                 No bill due yet. Save to pay early or pick 2×/3× below."
            )
        };

        let reply_markup = if !is_host && multiplier.is_none() {
            let mut topup_row = Vec::new();
            for m in [2u8, 3u8] {
                if let Some(m_cents) = share
                    .checked_mul(u64::from(m))
                    .filter(|&v| v <= MAX_PAYNOW_AMOUNT_CENTS)
                    && let Some(btn) = callback_button(
                        format!("{m}× ({})", format_sgd_u64(m_cents)),
                        &CallbackAction::QrMultiple {
                            plan_id: plan_record.plan.id.clone(),
                            mult: m,
                        },
                    )
                {
                    topup_row.push(btn);
                }
            }
            (!topup_row.is_empty()).then_some(ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
                inline_keyboard: vec![topup_row],
            }))
        } else {
            None
        };

        Ok(MemberQrArtifact {
            photo_png: qr.png,
            filename: format!("paynow-{}.png", plan_record.plan.id),
            caption,
            reply_markup,
            #[cfg(test)]
            payload: qr.payload,
        })
    } else if multiplier.is_some() {
        Err(LedgerError::InvalidAmount.into())
    } else {
        let reference = build_paynow_reference(&plan_record.plan.name, today_sgt, payer_for_ref);
        let qr = generate_paynow_qr_png(
            &PayNowPayloadOptions {
                proxy,
                amount_cents: None,
                editable: true,
                expiry_sgt: None,
                merchant_name: Some(&plan_record.plan.name),
                reference: Some(&reference),
            },
            PngOptions::default(),
        )?;

        let escaped_ref = escape_html(&reference);
        let caption = if is_host {
            format!(
                "<b>{escaped_name}</b> — Host Preview QR\n\
                 PayNow: <code>{escaped_mask}</code> (editable amount) • Ref: <code>{escaped_ref}</code>\n\
                 No share set yet — add members or set Split Seats to lock the amount."
            )
        } else if balance_cents < 0 {
            let credit = format_sgd_abs(balance_cents);
            format!(
                "<b>{escaped_name}</b> — Credit: <b>{credit}</b>\n\
                 PayNow: <code>{escaped_mask}</code> (editable amount) • Ref: <code>{escaped_ref}</code>\n\
                 No share set yet — add members or set Split Seats to lock the amount."
            )
        } else {
            format!(
                "<b>{escaped_name}</b> — Balance: <b>S$0.00</b>\n\
                 PayNow: <code>{escaped_mask}</code> (editable amount) • Ref: <code>{escaped_ref}</code>\n\
                 No share set yet — add members or set Split Seats to lock the amount."
            )
        };

        Ok(MemberQrArtifact {
            photo_png: qr.png,
            filename: format!("paynow-{}.png", plan_record.plan.id),
            caption,
            reply_markup: None,
            #[cfg(test)]
            payload: qr.payload,
        })
    }
}

/// Validates redaction state, loads the plan's PayNow proxy, and builds a QR artifact.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_member_qr<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    members: &[PlanMember],
    balance_cents: i64,
    caller_user_id: &str,
    payer_display_name: Option<&str>,
    multiplier: Option<u8>,
) -> Result<MemberQrOutcome, BotError> {
    if plan_record.paynow_proxy_mask == "REDACTED" {
        return Ok(MemberQrOutcome::Message(
            "This plan's PayNow details have been redacted.".to_string(),
        ));
    }

    if multiplier.is_some() && preview_member_share_cents(&plan_record.plan, members).is_none() {
        return Ok(MemberQrOutcome::Message(
            "No per-person share set yet — add members or set Split Seats first.".to_string(),
        ));
    }

    let Some(proxy) = ctx
        .repo
        .get_decrypted_plan_proxy(&plan_record.plan.id)
        .await?
    else {
        return Ok(MemberQrOutcome::Message(
            "No PayNow details configured for this plan.".to_string(),
        ));
    };

    let artifact = build_member_qr_artifact(
        plan_record,
        members,
        &proxy,
        balance_cents,
        caller_user_id,
        payer_display_name,
        ctx.today_sgt(),
        None,
        multiplier,
    )?;
    Ok(MemberQrOutcome::Ready(artifact))
}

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
        CallbackAction::Qr { plan_id } => handle_qr(cq, ctx, &plan_id, None, &mut answered).await,
        CallbackAction::QrMultiple { plan_id, mult } => {
            handle_qr(cq, ctx, &plan_id, Some(mult), &mut answered).await
        }
        CallbackAction::Paid { plan_id } => handle_paid(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::ConfirmClaim { claim_id } => {
            handle_confirm_claim_step1(cq, ctx, &claim_id, &mut answered).await
        }
        CallbackAction::ConfirmClaimStep2 { claim_id } => {
            handle_review_claim(cq, ctx, &claim_id, ClaimAction::Confirm, &mut answered).await
        }
        CallbackAction::ConfirmClaimCustom { claim_id } => {
            handle_confirm_claim_custom(cq, ctx, &claim_id, &mut answered).await
        }
        CallbackAction::RejectClaim { claim_id } => {
            handle_review_claim(cq, ctx, &claim_id, ClaimAction::Reject, &mut answered).await
        }
        CallbackAction::CancelClaim { claim_id } => {
            handle_cancel_claim(cq, ctx, &claim_id, &mut answered).await
        }
        CallbackAction::AttachProof { claim_id } => {
            handle_attach_proof_callback(cq, ctx, &claim_id, &mut answered).await
        }
        CallbackAction::BulkConfirm { plan_id } => {
            handle_bulk_confirm_step1(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::BulkConfirmStep2 { plan_id } => {
            handle_bulk_confirm_step2(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::PendingClaims { plan_id } => {
            let edit_mid = cq.message.as_ref().and_then(dm_edit_message_id);
            handle_pending_claims(cq, ctx, &plan_id, edit_mid, &mut answered).await
        }
        CallbackAction::MemberAction {
            plan_id,
            action,
            user_id,
        } => {
            handle_member_action_callback(cq, ctx, &plan_id, &action, &user_id, &mut answered).await
        }
        CallbackAction::LeavePlan { plan_id } => {
            handle_leave_plan_callback(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::Snooze { plan_id } => handle_snooze(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::Setup { key, value } => {
            handle_setup_callback_with_answered(ctx, cq, &key, &value, &mut answered).await
        }
        CallbackAction::Edit { plan_id, field } => {
            handle_edit_callback_with_answered(ctx, cq, &plan_id, &field, &mut answered).await
        }
        CallbackAction::Nav { target } => handle_nav(cq, ctx, &target, &mut answered).await,
        CallbackAction::BillNow { plan_id } => {
            handle_billnow_callback(cq, ctx, &plan_id, false, &mut answered).await
        }
        CallbackAction::BillNowConfirm { plan_id } => {
            handle_billnow_callback(cq, ctx, &plan_id, true, &mut answered).await
        }
        CallbackAction::History { plan_id } => {
            let edit_mid = cq.message.as_ref().and_then(dm_edit_message_id);
            handle_history_callback(cq, ctx, &plan_id, edit_mid, &mut answered).await
        }
        CallbackAction::RemindNow { plan_id } => {
            handle_remind_now_callback(cq, ctx, &plan_id, &mut answered).await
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
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    if cq
        .message
        .as_ref()
        .map(|m| m.chat.id.to_string())
        .as_deref()
        != Some(plan_record.plan.chat_id.as_str())
    {
        answer_callback(
            ctx,
            &cq.id,
            "Join from the plan's group chat.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived {
        answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    let user_id = cq.from.id.to_string();
    if user_id == plan_record.plan.host_user_id {
        answer_callback(ctx, &cq.id, "You host this plan.", false, answered).await?;
        return Ok(());
    }

    ctx.repo
        .upsert_plan_member(plan_id, &user_id, MemberStatus::Active, ctx.now_iso)
        .await?;
    log_plan_activity(
        ctx,
        plan_id,
        "member_joined",
        Some(&user_id),
        Some(&user_id),
        None,
        None,
    )
    .await;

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
    multiplier: Option<u8>,
    answered: &mut bool,
) -> Result<(), BotError> {
    if let Some(m) = multiplier
        && !(2..=12).contains(&m)
    {
        answer_callback(
            ctx,
            &cq.id,
            "This button is no longer valid.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    let members = ctx.repo.list_plan_members(plan_id).await?;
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
    let in_plan_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.id.to_string() == plan_record.plan.chat_id
            && plan_record.plan.chat_id.starts_with('-')
    });
    let is_removed = members
        .iter()
        .any(|m| m.user_id == user_id && m.status == MemberStatus::Removed);
    let is_authorized = user_id == plan_record.plan.host_user_id
        || members
            .iter()
            .any(|m| m.user_id == user_id && m.status != MemberStatus::Removed)
        || bal != 0
        || (in_plan_group && !is_removed);
    if !is_authorized {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived && (bal <= 0 || multiplier.is_some()) {
        answer_callback(ctx, &cq.id, "This plan is archived.", true, answered).await?;
        return Ok(());
    }

    let payer_name = cq.from.display_name();
    let artifact = match prepare_member_qr(
        ctx,
        &plan_record,
        &members,
        bal,
        &user_id,
        Some(payer_name.as_str()),
        multiplier,
    )
    .await
    {
        Ok(MemberQrOutcome::Ready(artifact)) => artifact,
        Ok(MemberQrOutcome::Message(message)) => {
            answer_callback(ctx, &cq.id, &message, true, answered).await?;
            return Ok(());
        }
        Err(err) => {
            let _ =
                answer_callback(ctx, &cq.id, "Unable to generate PayNow QR.", true, answered).await;
            return Err(err);
        }
    };

    let tapped_in_dm = cq
        .message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type == "private");

    // In private DM: always send a normal (non-ephemeral) photo so the user can Save to Gallery.
    if tapped_in_dm {
        ctx.api
            .send_photo(SendPhotoRequest {
                chat_id: Some(user_id),
                photo_png: artifact.photo_png,
                filename: artifact.filename,
                caption: Some(artifact.caption),
                parse_mode: Some("HTML"),
                reply_markup: artifact.reply_markup,
                ephemeral: None,
            })
            .await?;
        answer_callback(ctx, &cq.id, "PayNow QR sent!", false, answered).await?;
        return Ok(());
    }

    // In a group chat: ALWAYS try ephemeral private photo right inside the group FIRST
    // (even when dm_enabled == true) so the user doesn't get bounced out of the group!
    let ephemeral_res = ctx
        .api
        .send_photo(SendPhotoRequest {
            chat_id: None,
            photo_png: artifact.photo_png.clone(),
            filename: artifact.filename.clone(),
            caption: Some(artifact.caption.clone()),
            parse_mode: Some("HTML"),
            reply_markup: artifact.reply_markup.clone(),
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

    // Fallback 1 (if ephemeral photo failed): send saveable private DM photo if dm_enabled == true.
    let dm_enabled = matches!(ctx.repo.get_user(&user_id).await, Ok(Some(u)) if u.dm_enabled);
    if dm_enabled {
        let dm_res = ctx
            .api
            .send_photo(SendPhotoRequest {
                chat_id: Some(user_id.clone()),
                photo_png: artifact.photo_png,
                filename: artifact.filename,
                caption: Some(artifact.caption),
                parse_mode: Some("HTML"),
                reply_markup: artifact.reply_markup,
                ephemeral: None,
            })
            .await;

        match dm_res {
            Ok(_) => {
                answer_callback(
                    ctx,
                    &cq.id,
                    "Sent PayNow QR to your DM (tap Save to Gallery)!",
                    false,
                    answered,
                )
                .await?;
                return Ok(());
            }
            Err(err) if err.is_forbidden() => {
                let _ = ctx
                    .repo
                    .set_user_dm_enabled(&user_id, false, ctx.now_iso)
                    .await;
            }
            Err(_) => {}
        }
    }

    // Final fallback: Deep-link prompt in group (never leaking the member's balance publicly).
    answer_callback(
        ctx,
        &cq.id,
        "Tap the link in chat to get your QR in DM.",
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
            "💳 Get PayNow QR",
            deeplink_url,
        )]],
    };

    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(target_chat_id),
            text: format!(
                "{mention}, tap below to get your PayNow QR in DM for <b>{}</b>.",
                escape_html(&plan_record.plan.name)
            ),
            parse_mode: Some("HTML"),
            reply_to_message_id: None,
            reply_markup: Some(ReplyMarkup::InlineKeyboard(kb)),
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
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
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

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
        let msg = if !plan_record.plan.chat_id.starts_with('-') {
            "No bill due yet. Ask the host to run /billnow."
        } else {
            "No bill due yet. Ask the host to run /billnow or /credit."
        };
        answer_callback(ctx, &cq.id, msg, true, answered).await?;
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
                "You already have a pending claim.",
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
            "You already have a pending claim.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let amount_str = format_sgd(bal);
    let member_mention = format_user_mention(&user_id, &cq.from.display_name());
    let card_text = format!(
        "💸 <b>{}</b>: {member_mention} paid <b>{amount_str}</b>\nHost: confirm once received.",
        escape_html(&plan_record.plan.name)
    );
    let card_kb = host_confirm_keyboard(&claim_id, plan_id);

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    let tapped_in_dm = cq
        .message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type == "private");

    let send_result = if is_dm_plan {
        let res = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.host_user_id.clone()),
                text: card_text.clone(),
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb.clone())),
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await;
        if let Err(ref err) = res
            && err.is_forbidden()
        {
            let _ = ctx
                .repo
                .set_user_dm_enabled(&plan_record.plan.host_user_id, false, ctx.now_iso)
                .await;
        }
        res.map(|_| ())
    } else if tapped_in_dm {
        let host_dm_enabled = matches!(
            ctx.repo.get_user(&plan_record.plan.host_user_id).await,
            Ok(Some(u)) if u.dm_enabled
        );
        let mut delivered = false;
        if host_dm_enabled {
            match ctx
                .api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.host_user_id.clone()),
                    text: card_text.clone(),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb.clone())),
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await
            {
                Ok(_) => delivered = true,
                Err(err) => {
                    if err.is_forbidden() {
                        let _ = ctx
                            .repo
                            .set_user_dm_enabled(&plan_record.plan.host_user_id, false, ctx.now_iso)
                            .await;
                    }
                }
            }
        }
        if delivered {
            Ok(())
        } else {
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.chat_id.clone()),
                    text: card_text.clone(),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb.clone())),
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await
                .map(|_| ())
        }
    } else {
        let res = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: card_text.clone(),
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb.clone())),
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await
            .map(|_| ());
        if res.is_ok()
            && plan_record.plan.host_user_id != plan_record.plan.chat_id
            && let Ok(Some(host_user)) = ctx.repo.get_user(&plan_record.plan.host_user_id).await
            && host_user.dm_enabled
            && let Err(err) = ctx
                .api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.host_user_id.clone()),
                    text: card_text,
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb)),
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await
            && err.is_forbidden()
        {
            let _ = ctx
                .repo
                .set_user_dm_enabled(&plan_record.plan.host_user_id, false, ctx.now_iso)
                .await;
        }
        res
    };

    if let Err(err) = send_result {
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

    log_plan_activity(
        ctx,
        plan_id,
        "claim_submitted",
        Some(&user_id),
        Some(&user_id),
        Some(bal),
        None,
    )
    .await;

    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    let mut followup_row = Vec::new();
    if let Some(btn) = callback_button(
        "📸 Attach Screenshot (optional)",
        &CallbackAction::AttachProof {
            claim_id: claim_id.clone(),
        },
    ) {
        followup_row.push(btn);
    }
    if let Some(btn) = callback_button(
        "↩️ Cancel Claim",
        &CallbackAction::CancelClaim {
            claim_id: claim_id.clone(),
        },
    ) {
        followup_row.push(btn);
    }
    let followup_kb = (!followup_row.is_empty()).then(|| {
        ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
            inline_keyboard: vec![followup_row],
        })
    });
    let followup_text = format!(
        "⏳ Payment claim sent (<b>{amount_str}</b>) for <b>{}</b>.\nScreenshot is optional.",
        escape_html(&plan_record.plan.name),
    );
    let _ = send_private_reply_for_callback(
        ctx,
        tap_chat_id,
        tap_is_private,
        Some(cq.from.id),
        Some(&cq.id),
        &followup_text,
        None,
        followup_kb,
        true,
    )
    .await;

    answer_callback(
        ctx,
        &cq.id,
        "Claim sent — waiting for host.",
        false,
        answered,
    )
    .await
}

async fn handle_confirm_claim_step1<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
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

    if claim.status != ClaimStatus::Pending {
        answer_callback(ctx, &cq.id, "Already processed.", false, answered).await?;
        return Ok(());
    }

    let member_name = ctx
        .repo
        .get_user(&claim.member_user_id)
        .await
        .ok()
        .flatten()
        .map(|u| u.display_name)
        .unwrap_or_else(|| format!("User {}", claim.member_user_id));
    let member_mention = format_user_mention(&claim.member_user_id, &member_name);
    let amount_str = format_sgd_u64(claim.amount_cents);
    let escaped_plan = escape_html(&plan_record.plan.name);

    let prompt_html = format!(
        "⚠️ <b>Verify in your bank app</b>\nDid you receive <b>{amount_str}</b> from {member_mention} for <b>{escaped_plan}</b>?"
    );

    let mut row1 = Vec::new();
    if let Some(btn) = callback_button(
        "✅ Yes, Received in Bank",
        &CallbackAction::ConfirmClaimStep2 {
            claim_id: claim.id.clone(),
        },
    ) {
        row1.push(btn);
    }
    if let Some(btn) = callback_button(
        "✏️ Different Amt",
        &CallbackAction::ConfirmClaimCustom {
            claim_id: claim.id.clone(),
        },
    ) {
        row1.push(btn);
    }

    let mut row2 = Vec::new();
    if let Some(btn) = callback_button(
        "✗ Not Received",
        &CallbackAction::RejectClaim {
            claim_id: claim.id.clone(),
        },
    ) {
        row2.push(btn);
    }
    if let Some(btn) = callback_button(
        "↩️ Back",
        &CallbackAction::PendingClaims {
            plan_id: plan_record.plan.id.clone(),
        },
    ) {
        row2.push(btn);
    }

    let mut rows = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    if !row2.is_empty() {
        rows.push(row2);
    }
    let kb = InlineKeyboardMarkup {
        inline_keyboard: rows,
    };

    answer_callback(
        ctx,
        &cq.id,
        "Verify in your bank app first.",
        false,
        answered,
    )
    .await?;

    if let Some(msg) = &cq.message {
        edit_or_send(
            ctx,
            &msg.chat.id.to_string(),
            msg.message_id,
            prompt_html,
            Some(kb),
        )
        .await?;
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: prompt_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: Some(ReplyMarkup::InlineKeyboard(kb)),
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
    }

    Ok(())
}

async fn handle_confirm_claim_custom<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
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

    if claim.status != ClaimStatus::Pending {
        answer_callback(ctx, &cq.id, "Already processed.", false, answered).await?;
        return Ok(());
    }

    let member_name = ctx
        .repo
        .get_user(&claim.member_user_id)
        .await
        .ok()
        .flatten()
        .map(|u| u.display_name)
        .unwrap_or_else(|| format!("User {}", claim.member_user_id));

    let (chat_id, is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };

    answer_callback(
        ctx,
        &cq.id,
        "Reply with the actual SGD amount.",
        false,
        answered,
    )
    .await?;

    let base_prompt = format!(
        "Reply with the actual SGD amount received from <b>{}</b> (claimed <b>{}</b>).",
        escape_html(&member_name),
        format_sgd_u64(claim.amount_cents),
    );
    let prompt = if is_private {
        base_prompt
    } else {
        let mention = format_user_mention(&caller_id, &cq.from.display_name());
        format!("{mention}\n{base_prompt}")
    };

    let sent = send_force_reply_prompt(ctx, chat_id, &prompt, None).await?;
    let sess_key = setup_session_key(chat_id, cq.from.id);
    save_confirm_custom_amt_session(
        ctx,
        &sess_key,
        &ConfirmCustomAmtSession {
            claim_id: claim.id,
            plan_id: plan_record.plan.id,
            prompt_message_id: message_id_opt(&sent),
        },
    )
    .await?;

    Ok(())
}

/// Handles a host's text reply specifying the actual SGD amount received for a pending claim.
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
    let mut session: ConfirmCustomAmtSession = serde_json::from_str(&record.state_json)?;
    if !matches_group_prompt(msg, session.prompt_message_id) {
        return Ok(false);
    }

    upsert_sender(ctx, from).await?;

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();

    let Some(claim) = ctx.repo.get_claim(&session.claim_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Payment claim not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Plan not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Only the plan host can confirm or reject payments.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    if claim.status != ClaimStatus::Pending {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Already processed.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let Some(actual_cents) = parse_sgd_to_cents(text) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Invalid SGD amount. Reply with a number like <code>5.50</code> (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_confirm_custom_amt_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let Ok(actual_i64) = i64::try_from(actual_cents) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Amount is too large. Reply with a valid SGD amount (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_confirm_custom_amt_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let mut transition = match transition_claim(
        &claim,
        ClaimAction::Confirm,
        &caller_id,
        &plan_record.plan.host_user_id,
        ctx.now_iso,
        ctx.ids.next_id("led"),
    ) {
        Ok(t) => t,
        Err(LedgerError::ClaimNotPending) => {
            ctx.repo.delete_setup_session(session_key).await?;
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(from.id),
                "Already processed.",
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(true);
        }
        Err(err) => return Err(err.into()),
    };

    if let Some(entry) = transition.ledger_entry.as_mut() {
        entry.amount_cents = actual_i64;
        entry.note = Some("Confirmed (adjusted amount)".to_string());
    }

    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, transition.ledger_entry.as_ref())
        .await?;
    ctx.repo.delete_setup_session(session_key).await?;

    if !applied {
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Already processed.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "claim_confirmed",
        Some(&caller_id),
        Some(&claim.member_user_id),
        Some(actual_i64),
        Some("adjusted".to_string()),
    )
    .await;

    let member_user = ctx
        .repo
        .get_user(&claim.member_user_id)
        .await
        .ok()
        .flatten();
    let member_name = member_user
        .as_ref()
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| format!("User {}", claim.member_user_id));
    let member_dm_enabled = member_user.as_ref().is_some_and(|u| u.dm_enabled);
    let member_mention = format_user_mention(&claim.member_user_id, &member_name);
    let actual_str = format_sgd(actual_i64);
    let claimed_str = format_sgd_u64(claim.amount_cents);
    let escaped_plan = escape_html(&plan_record.plan.name);

    let confirmed_html = format!(
        "✓ Confirmed <b>{actual_str}</b> from {member_mention} ({escaped_plan}, adjusted from {claimed_str})."
    );

    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id_str),
            text: confirmed_html.clone(),
            parse_mode: Some("HTML"),
            reply_to_message_id: Some(msg.message_id),
            reply_markup: None,
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await?;

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    if !is_dm_plan && is_private {
        let _ = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: confirmed_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await;
    }

    if member_dm_enabled && claim.member_user_id != plan_record.plan.host_user_id {
        let member_dm_text = format!(
            "✅ Confirmed: <b>{actual_str}</b> for <b>{escaped_plan}</b> (adjusted from {claimed_str})."
        );
        notify_member_dm_best_effort(ctx, &claim.member_user_id, member_dm_text).await;
    }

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

async fn handle_cancel_claim<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(claim) = ctx.repo.get_claim(claim_id).await? else {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    };

    let caller_id = cq.from.id.to_string();
    if claim.member_user_id != caller_id {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    }

    if claim.status != ClaimStatus::Pending {
        answer_callback(ctx, &cq.id, "Claim is no longer pending.", true, answered).await?;
        return Ok(());
    }

    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    }

    let transition = match transition_claim(
        &claim,
        ClaimAction::Cancel,
        &caller_id,
        &plan_record.plan.host_user_id,
        ctx.now_iso,
        String::new(),
    ) {
        Ok(t) => t,
        Err(LedgerError::ClaimNotPending) => {
            answer_callback(ctx, &cq.id, "Claim is no longer pending.", true, answered).await?;
            return Ok(());
        }
        Err(LedgerError::Unauthorized) => {
            answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };

    let applied = ctx
        .repo
        .apply_claim_transition(&transition.updated_claim, None)
        .await?;
    if !applied {
        answer_callback(ctx, &cq.id, "Claim is no longer pending.", true, answered).await?;
        return Ok(());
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

    let (tap_chat_id, tap_is_private, tap_msg_id) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private", m.message_id),
        None => (cq.from.id, true, 0),
    };
    let _ = clear_proof_session_for_claim(ctx, tap_chat_id, cq.from.id, claim_id).await;

    let updated_html = format!(
        "↩️ Payment claim cancelled (<b>{}</b> for <b>{}</b>).",
        format_sgd_u64(claim.amount_cents),
        escape_html(&plan_record.plan.name),
    );
    let _ = edit_or_send_private(
        ctx,
        tap_chat_id,
        tap_is_private,
        cq.from.id,
        Some(&cq.id),
        tap_msg_id,
        updated_html,
        None,
    )
    .await;

    answer_callback(ctx, &cq.id, "Payment claim cancelled.", false, answered).await
}

async fn handle_pending_claims<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    edit_message_id: Option<i64>,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let caller_id = cq.from.id.to_string();
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
        answer_callback(
            ctx,
            &cq.id,
            "Only the plan host can view pending claims.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    let escaped_plan = escape_html(&plan_record.plan.name);

    let (text, kb) = if pending.is_empty() {
        let mut rows = Vec::new();
        if let Some(btn) = callback_button(
            "📊 My Plans",
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ) {
            rows.push(vec![btn]);
        }
        (
            format!("No pending claims for <b>{escaped_plan}</b>."),
            InlineKeyboardMarkup {
                inline_keyboard: rows,
            },
        )
    } else {
        let uid_refs: Vec<&str> = pending.iter().map(|c| c.member_user_id.as_str()).collect();
        let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;
        let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;

        let mut text = format!(
            "<b>⏳ Pending Claims — {escaped_plan}</b> ({})\n\n",
            pending.len()
        );
        let mut rows = Vec::new();

        for (idx, claim) in pending.iter().enumerate() {
            let user_rec = users_by_id.get(&claim.member_user_id);
            let name = nicknames
                .get(&claim.member_user_id)
                .cloned()
                .or_else(|| user_rec.map(|u| u.display_name.clone()))
                .unwrap_or_else(|| format!("User {}", claim.member_user_id));
            let mention = format_user_mention_with_username(
                &claim.member_user_id,
                &name,
                user_rec.and_then(|u| u.username.as_deref()),
            );
            let amt = format_sgd_u64(claim.amount_cents);
            let proof_badge = if claim.proof_file_id.is_some() {
                " · 📸 proof"
            } else {
                ""
            };
            let _ = writeln!(text, "• {mention}: <b>{amt}</b>{proof_badge}");

            if idx < MAX_PENDING_CLAIM_BUTTONS {
                let short_name = truncate_label(&name, 14);
                let mut row = Vec::new();
                if let Some(btn) = callback_button(
                    format!("✓ {short_name} ({amt})"),
                    &CallbackAction::ConfirmClaim {
                        claim_id: claim.id.clone(),
                    },
                ) {
                    row.push(btn);
                }
                if let Some(btn) = callback_button(
                    "✗",
                    &CallbackAction::RejectClaim {
                        claim_id: claim.id.clone(),
                    },
                ) {
                    row.push(btn);
                }
                if !row.is_empty() {
                    rows.push(row);
                }
            }
        }

        if pending.len() > 1
            && let Some(btn) = callback_button(
                "✓✓ Confirm All",
                &CallbackAction::BulkConfirm {
                    plan_id: plan_record.plan.id.clone(),
                },
            )
        {
            rows.push(vec![btn]);
        }

        if let Some(btn) = callback_button(
            "📊 My Plans",
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ) {
            rows.push(vec![btn]);
        }

        (
            text.trim_end().to_string(),
            InlineKeyboardMarkup {
                inline_keyboard: rows,
            },
        )
    };

    let (tap_chat_id, tap_is_private, tap_msg_id, replace_in_place) = match &cq.message {
        Some(m) => {
            let is_priv = m.chat.chat_type == "private";
            let prev_text = m.text.as_deref().unwrap_or("");
            let can_replace = (is_priv && prev_text.contains("Verify in your bank app"))
                || prev_text.contains("Pending Claims");
            (m.chat.id, is_priv, m.message_id, can_replace)
        }
        None => (cq.from.id, true, 0, false),
    };

    if let Some(mid) = edit_message_id.filter(|_| tap_is_private) {
        edit_or_send(ctx, &tap_chat_id.to_string(), mid, text, Some(kb)).await?;
    } else if replace_in_place {
        edit_or_send_private(
            ctx,
            tap_chat_id,
            tap_is_private,
            cq.from.id,
            Some(&cq.id),
            tap_msg_id,
            text,
            Some(kb),
        )
        .await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            tap_chat_id,
            tap_is_private,
            Some(cq.from.id),
            Some(&cq.id),
            &text,
            None,
            Some(ReplyMarkup::InlineKeyboard(kb)),
            true,
        )
        .await?;
    }

    answer_callback(ctx, &cq.id, "Pending claims", false, answered).await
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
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

    let review_event = match action {
        ClaimAction::Confirm => "claim_confirmed",
        ClaimAction::Reject => "claim_rejected",
        ClaimAction::Cancel => "claim_cancelled",
    };
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        review_event,
        Some(&caller_id),
        Some(&claim.member_user_id),
        i64::try_from(claim.amount_cents).ok(),
        None,
    )
    .await;

    let member_user = ctx
        .repo
        .get_user(&claim.member_user_id)
        .await
        .ok()
        .flatten();
    let member_name = member_user
        .as_ref()
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| format!("User {}", claim.member_user_id));
    let member_dm_enabled = member_user.as_ref().is_some_and(|u| u.dm_enabled);
    let member_mention = format_user_mention(&claim.member_user_id, &member_name);
    let amount_str = format_sgd_u64(claim.amount_cents);
    let escaped_plan = escape_html(&plan_record.plan.name);

    let (toast, updated_html, member_dm_text) = match action {
        ClaimAction::Confirm => (
            format!("Confirmed {amount_str}!"),
            format!("✓ Confirmed <b>{amount_str}</b> from {member_mention} ({escaped_plan})."),
            format!("✅ Confirmed: <b>{amount_str}</b> for <b>{escaped_plan}</b>."),
        ),
        ClaimAction::Reject | ClaimAction::Cancel => (
            "Marked not received.".to_string(),
            format!(
                "✗ Marked not received — <b>{amount_str}</b> from {member_mention} ({escaped_plan})."
            ),
            format!(
                "❌ Host marked <b>{amount_str}</b> for <b>{escaped_plan}</b> as not received. Please check with them."
            ),
        ),
    };

    answer_callback(ctx, &cq.id, &toast, false, answered).await?;

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    let reviewed_in_dm = cq
        .message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type == "private");

    if let Some(msg) = &cq.message {
        edit_or_send(
            ctx,
            &msg.chat.id.to_string(),
            msg.message_id,
            updated_html.clone(),
            None,
        )
        .await?;
        if !is_dm_plan && reviewed_in_dm {
            let _ = ctx
                .api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.chat_id.clone()),
                    text: updated_html,
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: None,
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await;
        }
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: updated_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
    }

    if action == ClaimAction::Confirm {
        let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    }

    if (is_dm_plan || reviewed_in_dm)
        && member_dm_enabled
        && claim.member_user_id != plan_record.plan.host_user_id
    {
        notify_member_dm_best_effort(ctx, &claim.member_user_id, member_dm_text).await;
    }

    Ok(())
}

async fn handle_bulk_confirm_step1<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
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
    if pending.is_empty() {
        answer_callback(ctx, &cq.id, "No pending payments.", false, answered).await?;
        return Ok(());
    }

    let count = pending.len();
    let total_cents = pending
        .iter()
        .fold(0u64, |acc, c| acc.saturating_add(c.amount_cents));
    let noun = if count == 1 { "payment" } else { "payments" };
    let prompt_html = format!(
        "⚠️ <b>Verify in your bank app</b>\nConfirm ALL <b>{count}</b> pending {noun} (<b>{}</b>) for <b>{}</b>?",
        format_sgd_u64(total_cents),
        escape_html(&plan_record.plan.name),
    );

    let mut row = Vec::new();
    if let Some(btn) = callback_button(
        "✅ Yes, Confirm All",
        &CallbackAction::BulkConfirmStep2 {
            plan_id: plan_record.plan.id.clone(),
        },
    ) {
        row.push(btn);
    }
    if let Some(btn) = callback_button(
        "↩️ Back",
        &CallbackAction::PendingClaims {
            plan_id: plan_record.plan.id.clone(),
        },
    ) {
        row.push(btn);
    }
    let kb = InlineKeyboardMarkup {
        inline_keyboard: if row.is_empty() {
            Vec::new()
        } else {
            vec![row]
        },
    };

    answer_callback(
        ctx,
        &cq.id,
        "Verify in your bank app first.",
        false,
        answered,
    )
    .await?;

    if let Some(msg) = &cq.message {
        edit_or_send(
            ctx,
            &msg.chat.id.to_string(),
            msg.message_id,
            prompt_html,
            Some(kb),
        )
        .await?;
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: prompt_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: Some(ReplyMarkup::InlineKeyboard(kb)),
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
    }

    Ok(())
}

async fn handle_bulk_confirm_step2<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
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
    let mut confirmed_claims: Vec<(String, u64)> = Vec::new();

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
            confirmed_claims.push((claim.member_user_id, claim.amount_cents));
        }
    }

    if confirmed_count == 0 {
        answer_callback(ctx, &cq.id, "No pending payments.", false, answered).await?;
        return Ok(());
    }

    log_plan_activity(
        ctx,
        plan_id,
        "bulk_confirmed",
        Some(&caller_id),
        None,
        i64::try_from(total_confirmed_cents).ok(),
        Some(confirmed_count.to_string()),
    )
    .await;

    let noun = if confirmed_count == 1 {
        "payment"
    } else {
        "payments"
    };
    let escaped_plan = escape_html(&plan_record.plan.name);
    let toast = format!("Confirmed {confirmed_count} {noun}.");
    let summary_html = format!(
        "✓ Confirmed {confirmed_count} pending {noun} (<b>{}</b>) for <b>{escaped_plan}</b>.",
        format_sgd_u64(total_confirmed_cents),
    );

    answer_callback(ctx, &cq.id, &toast, false, answered).await?;

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    let reviewed_in_dm = cq
        .message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type == "private");

    if let Some(msg) = &cq.message {
        edit_or_send(
            ctx,
            &msg.chat.id.to_string(),
            msg.message_id,
            summary_html.clone(),
            None,
        )
        .await?;
        if !is_dm_plan && reviewed_in_dm {
            let _ = ctx
                .api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.chat_id.clone()),
                    text: summary_html,
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: None,
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await;
        }
    } else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.chat_id.clone()),
                text: summary_html,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
    }

    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;

    if is_dm_plan || reviewed_in_dm {
        let uid_refs: Vec<&str> = confirmed_claims
            .iter()
            .filter(|(uid, _)| uid != &plan_record.plan.host_user_id)
            .map(|(uid, _)| uid.as_str())
            .collect();
        let users_by_id = if uid_refs.is_empty() {
            BTreeMap::new()
        } else {
            ctx.repo
                .get_users_by_ids(&uid_refs)
                .await
                .unwrap_or_default()
        };

        for (member_user_id, amount_cents) in confirmed_claims {
            if member_user_id != plan_record.plan.host_user_id
                && users_by_id
                    .get(&member_user_id)
                    .is_some_and(|u| u.dm_enabled)
            {
                let text = format!(
                    "✅ Confirmed: <b>{}</b> for <b>{escaped_plan}</b>.",
                    format_sgd_u64(amount_cents)
                );
                notify_member_dm_best_effort(ctx, &member_user_id, text).await;
            }
        }
    }

    Ok(())
}

async fn handle_snooze<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived {
        answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    let snoozed_until = match ctx.today_sgt().add_days(SNOOZE_DAYS) {
        Ok(d) => d,
        Err(err) => {
            let _ =
                answer_callback(ctx, &cq.id, "Unable to snooze reminders.", true, answered).await;
            return Err(err.into());
        }
    };

    let user_id = cq.from.id.to_string();
    let updated = ctx
        .repo
        .set_member_snooze_if_active(plan_id, &user_id, snoozed_until, ctx.now_iso)
        .await?;

    if !updated {
        answer_callback(ctx, &cq.id, "Join this plan first.", true, answered).await?;
        return Ok(());
    }

    answer_callback(ctx, &cq.id, "Snoozed for 48 hours.", false, answered).await
}

async fn handle_nav<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    target: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &cq.message else {
        answer_callback(ctx, &cq.id, "Message no longer available.", true, answered).await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let is_private = msg.chat.chat_type == "private";
    let edit_mid = dm_edit_message_id(msg);

    match target {
        "new" => {
            start_new_plan_for_user(
                ctx,
                chat_id,
                is_private,
                msg.chat.title.as_deref(),
                &cq.from,
                None,
            )
            .await?;
            answer_callback(ctx, &cq.id, "Starting new plan...", false, answered).await
        }
        "status" => {
            send_status_view(
                ctx,
                chat_id,
                is_private,
                msg.chat.title.as_deref(),
                Some(cq.from.id),
                None,
                Some(&cq.id),
                edit_mid,
            )
            .await?;
            answer_callback(ctx, &cq.id, "Loading plans...", false, answered).await
        }
        "help" => {
            send_help_view(
                ctx,
                chat_id,
                is_private,
                Some(cq.from.id),
                None,
                Some(&cq.id),
                edit_mid,
            )
            .await?;
            answer_callback(ctx, &cq.id, "Help", false, answered).await
        }
        "edit" => {
            send_editplan_view(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                None,
                Some(&cq.id),
                edit_mid,
            )
            .await?;
            answer_callback(ctx, &cq.id, "Edit plan", false, answered).await
        }
        "cancel" => {
            cancel_setup_for_user(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                None,
                Some(&cq.id),
                true,
            )
            .await?;
            answer_callback(ctx, &cq.id, "Setup cancelled.", false, answered).await
        }
        _ => answer_callback(ctx, &cq.id, "Unknown action.", true, answered).await,
    }
}

async fn handle_billnow_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    force_confirm: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };

    if cq.from.id.to_string() != plan_record.plan.host_user_id
        || (!tap_is_private && plan_record.plan.chat_id != tap_chat_id.to_string())
    {
        answer_callback(ctx, &cq.id, "Only the host can bill.", true, answered).await?;
        return Ok(());
    }

    if plan_record.plan.status != PlanStatus::Active {
        answer_callback(ctx, &cq.id, "Plan must be active to bill.", true, answered).await?;
        return Ok(());
    }

    if !force_confirm
        && let Some((warn_text, warn_kb)) = check_unfilled_seats_warning(ctx, &plan_record).await?
    {
        send_private_reply_for_callback(
            ctx,
            tap_chat_id,
            tap_is_private,
            Some(cq.from.id),
            Some(&cq.id),
            &warn_text,
            None,
            Some(ReplyMarkup::InlineKeyboard(warn_kb)),
            true,
        )
        .await?;
        answer_callback(
            ctx,
            &cq.id,
            "Seats unfilled — confirm to bill.",
            false,
            answered,
        )
        .await?;
        return Ok(());
    }

    match execute_billnow_for_plan(ctx, &plan_record, None).await? {
        BillNowOutcome::NoMembers => {
            let kb = invite_keyboard(
                ctx.bot_username,
                &plan_record.plan.id,
                &plan_record.plan.name,
            );
            send_private_reply_for_callback(
                ctx,
                tap_chat_id,
                tap_is_private,
                Some(cq.from.id),
                Some(&cq.id),
                &format!(
                    "No members joined <b>{}</b> yet. Invite friends first:",
                    escape_html(&plan_record.plan.name),
                ),
                None,
                Some(ReplyMarkup::InlineKeyboard(kb)),
                true,
            )
            .await?;
            answer_callback(ctx, &cq.id, "No members joined yet.", false, answered).await?;
        }
        BillNowOutcome::AlreadyBilled { cycle_key } => {
            answer_callback(
                ctx,
                &cq.id,
                &format!("Already billed for {cycle_key}."),
                true,
                answered,
            )
            .await?;
        }
        BillNowOutcome::Billed { cycle_key } => {
            answer_callback(
                ctx,
                &cq.id,
                &format!("Billed for {cycle_key}!"),
                false,
                answered,
            )
            .await?;
        }
    }

    Ok(())
}

async fn handle_history_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    edit_message_id: Option<i64>,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    let members = ctx.repo.list_plan_members(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;

    let user_id = cq.from.id.to_string();
    let bal = balances.get(&user_id).copied().unwrap_or(0);
    let in_plan_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.id.to_string() == plan_record.plan.chat_id
            && plan_record.plan.chat_id.starts_with('-')
    });
    let is_removed = members
        .iter()
        .any(|m| m.user_id == user_id && m.status == MemberStatus::Removed);
    let is_authorized = user_id == plan_record.plan.host_user_id
        || members
            .iter()
            .any(|m| m.user_id == user_id && m.status != MemberStatus::Removed)
        || bal != 0
        || (in_plan_group && !is_removed);

    if !is_authorized {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    let is_host = user_id == plan_record.plan.host_user_id;
    let is_dm_plan_non_host = !plan_record.plan.chat_id.starts_with('-') && !is_host;
    let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;

    let fetch_limit = if is_dm_plan_non_host {
        MAX_ACTIVITY_LOGS_PER_PLAN
    } else {
        MAX_ACTIVITY_DISPLAY_EVENTS
    };
    let raw_activity = ctx.repo.list_recent_activity(plan_id, fetch_limit).await?;

    let header = format!(
        "<b>📜 Recent Activity — {}</b>",
        escape_html(&plan_record.plan.name)
    );

    let rendered_text = if !raw_activity.is_empty() {
        let visible: Vec<ActivityLogRecord> = if is_dm_plan_non_host {
            raw_activity
                .into_iter()
                .filter(|row| {
                    row.target_user_id.as_deref() == Some(user_id.as_str())
                        || row.actor_user_id.as_deref() == Some(user_id.as_str())
                        || matches!(
                            row.event_type.as_str(),
                            "plan_created"
                                | "cycle_billed"
                                | "plan_paused"
                                | "plan_resumed"
                                | "bill_skipped"
                                | "bill_rewound"
                        )
                })
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        } else {
            raw_activity
                .into_iter()
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        };

        let mut uid_set: BTreeSet<&str> = BTreeSet::new();
        for row in &visible {
            if let Some(uid) = row.actor_user_id.as_deref() {
                uid_set.insert(uid);
            }
            if let Some(uid) = row.target_user_id.as_deref() {
                uid_set.insert(uid);
            }
        }
        let uid_refs: Vec<&str> = uid_set.into_iter().collect();
        let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

        if visible.is_empty() {
            format!("{header}\nNo activity yet.")
        } else {
            let mut body_lines = Vec::with_capacity(visible.len());
            let mut total_chars = header.chars().count();
            // Reserve space for the cut-off footer so final HTML stays <= MAX_ACTIVITY_HTML_CHARS.
            let footer_reserve = 64usize;
            for row in &visible {
                let line = format_activity_log_line(row, &users_by_id, &nicknames);
                let line_chars = line.chars().count() + 1;
                if total_chars + line_chars + footer_reserve > MAX_ACTIVITY_HTML_CHARS
                    && !body_lines.is_empty()
                {
                    break;
                }
                total_chars += line_chars;
                body_lines.push(line);
            }
            let shown = body_lines.len();
            format!(
                "{header}\n{}\n\n<i>Showing latest {shown} events (SGT · capped at {MAX_ACTIVITY_LOGS_PER_PLAN})</i>",
                body_lines.join("\n"),
            )
        }
    } else {
        // Legacy pre-0004 fallback: render latest 15 ledger_entries with SGT timestamps & nicknames.
        let recent: Vec<_> = if is_dm_plan_non_host {
            entries
                .into_iter()
                .rev()
                .filter(|entry| entry.member_user_id == user_id)
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        } else {
            entries
                .into_iter()
                .rev()
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        };

        let uid_refs: Vec<&str> = recent.iter().map(|e| e.member_user_id.as_str()).collect();
        let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

        if recent.is_empty() {
            format!("{header}\nNo activity yet.")
        } else {
            let mut body_lines = Vec::with_capacity(recent.len());
            let mut total_chars = header.chars().count();
            let footer_reserve = 64usize;
            for entry in &recent {
                let ts = format_sgt_timestamp_from_iso(&entry.created_at);
                let name = nicknames
                    .get(&entry.member_user_id)
                    .cloned()
                    .or_else(|| {
                        users_by_id
                            .get(&entry.member_user_id)
                            .map(|u| u.display_name.clone())
                    })
                    .unwrap_or_else(|| format!("User {}", entry.member_user_id));
                let kind = match entry.kind {
                    LedgerEntryKind::Debit => "billed",
                    LedgerEntryKind::OneOffDebit => "one-off",
                    LedgerEntryKind::PaymentConfirmed => "paid",
                    LedgerEntryKind::CreditPrepay => "credited",
                    LedgerEntryKind::Adjustment => "adjusted",
                };
                let line = format!(
                    "• <code>{}</code> {}: {kind} <b>{}</b>",
                    escape_html(&ts),
                    escape_html(&name),
                    format_sgd(entry.amount_cents),
                );
                let line_chars = line.chars().count() + 1;
                if total_chars + line_chars + footer_reserve > MAX_ACTIVITY_HTML_CHARS
                    && !body_lines.is_empty()
                {
                    break;
                }
                total_chars += line_chars;
                body_lines.push(line);
            }
            let shown = body_lines.len();
            format!(
                "{header}\n{}\n\n<i>Showing latest {shown} events (SGT · capped at {MAX_ACTIVITY_LOGS_PER_PLAN})</i>",
                body_lines.join("\n"),
            )
        }
    };

    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    let mut nav_row = Vec::with_capacity(2);
    if is_host
        && let Some(btn) = callback_button(
            "⬅️ Manage",
            &CallbackAction::Edit {
                plan_id: plan_id.to_owned(),
                field: "menu".to_string(),
            },
        )
    {
        nav_row.push(btn);
    }
    if let Some(btn) = callback_button(
        "📊 My Plans",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        nav_row.push(btn);
    }
    let back_kb = (!nav_row.is_empty()).then_some(InlineKeyboardMarkup {
        inline_keyboard: vec![nav_row],
    });
    if let Some(mid) = edit_message_id.filter(|_| tap_is_private) {
        edit_or_send(ctx, &tap_chat_id.to_string(), mid, rendered_text, back_kb).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            tap_chat_id,
            tap_is_private,
            Some(cq.from.id),
            Some(&cq.id),
            &rendered_text,
            None,
            back_kb.map(ReplyMarkup::InlineKeyboard),
            true,
        )
        .await?;
    }
    answer_callback(ctx, &cq.id, "Recent activity", false, answered).await
}

fn format_activity_log_line(
    row: &ActivityLogRecord,
    users_by_id: &BTreeMap<String, storage::UserRecord>,
    nicknames: &BTreeMap<String, String>,
) -> String {
    let ts = escape_html(&format_sgt_timestamp_from_iso(&row.created_at));
    let resolve = |uid: Option<&str>| -> String {
        let Some(id) = uid else {
            return "Member".to_string();
        };
        let raw = nicknames
            .get(id)
            .map(String::as_str)
            .or_else(|| users_by_id.get(id).map(|u| u.display_name.as_str()));
        match raw {
            Some(name) => escape_html(name),
            None => escape_html(&format!("User {id}")),
        }
    };
    let target = || resolve(row.target_user_id.as_deref());
    let amt = row.amount_cents.map(format_sgd);
    let detail = row.detail.as_deref().map(escape_html);

    let body = match row.event_type.as_str() {
        "plan_created" => match amt {
            Some(a) => format!("✨ Plan created (<b>{a}</b>)"),
            None => "✨ Plan created".to_string(),
        },
        "plan_edited" => match (detail, amt) {
            (Some(d), Some(a)) => format!("✏️ Edited {d} (<b>{a}</b>)"),
            (Some(d), None) => format!("✏️ Edited {d}"),
            (None, Some(a)) => format!("✏️ Plan edited (<b>{a}</b>)"),
            (None, None) => "✏️ Plan edited".to_string(),
        },
        "plan_paused" => "⏸ Plan paused".to_string(),
        "plan_resumed" => "▶️ Plan resumed".to_string(),
        "plan_archived" => "🗄 Plan archived".to_string(),
        "bill_skipped" => match detail {
            Some(d) => format!("⏭ Skipped bill ({d})"),
            None => "⏭ Skipped bill".to_string(),
        },
        "bill_rewound" => match detail {
            Some(d) => format!("⏮ Rewound bill ({d})"),
            None => "⏮ Rewound bill".to_string(),
        },
        "member_joined" => format!("🙋 {} joined", target()),
        "member_added" => format!("👥 Added {}", target()),
        "member_paused" => format!("⏸ Paused {}", target()),
        "member_resumed" => format!("▶️ Resumed {}", target()),
        "member_removed" => format!("❌ Removed {}", target()),
        "member_left" => format!("🚪 {} left", target()),
        "nickname_set" => {
            if row.detail.as_deref() == Some("cleared") {
                format!("🏷 Cleared nickname for {}", target())
            } else {
                format!("🏷 Updated nickname for {}", target())
            }
        }
        "cycle_billed" => match (detail, amt) {
            (Some(d), Some(a)) => format!("🧾 Billed {d} (<b>{a}</b>)"),
            (Some(d), None) => format!("🧾 Billed {d}"),
            (None, Some(a)) => format!("🧾 Billed (<b>{a}</b>)"),
            (None, None) => "🧾 Billed cycle".to_string(),
        },
        "marked_paid" => match amt {
            Some(a) => format!("✅ Marked {} paid <b>{a}</b>", target()),
            None => format!("✅ Marked {} paid", target()),
        },
        "credited" => match amt {
            Some(a) => format!("💳 Credited {} <b>{a}</b>", target()),
            None => format!("💳 Credited {}", target()),
        },
        "charged" => match amt {
            Some(a) => format!("➕ Charged {} <b>{a}</b>", target()),
            None => format!("➕ Charged {}", target()),
        },
        "proof_attached" => format!("📸 {} attached proof", target()),
        "claim_submitted" => match amt {
            Some(a) => format!("💸 {} claimed <b>{a}</b>", target()),
            None => format!("💸 {} submitted claim", target()),
        },
        "claim_cancelled" => match amt {
            Some(a) => format!("↩️ {} cancelled claim (<b>{a}</b>)", target()),
            None => format!("↩️ {} cancelled claim", target()),
        },
        "claim_confirmed" => {
            let suffix = if row.detail.as_deref() == Some("adjusted") {
                " (adjusted)"
            } else {
                ""
            };
            match amt {
                Some(a) => format!("✅ {} paid <b>{a}</b>{suffix}", target()),
                None => format!("✅ {} paid{suffix}", target()),
            }
        }
        "claim_rejected" => match amt {
            Some(a) => format!("✗ Rejected {} (<b>{a}</b>)", target()),
            None => format!("✗ Rejected {}", target()),
        },
        "bulk_confirmed" => {
            let count_str = row.detail.as_deref().unwrap_or("multiple");
            let noun = if count_str == "1" {
                "payment"
            } else {
                "payments"
            };
            match amt {
                Some(a) => format!(
                    "✓✓ Confirmed {} {noun} (<b>{a}</b>)",
                    escape_html(count_str)
                ),
                None => format!("✓✓ Confirmed {} {noun}", escape_html(count_str)),
            }
        }
        "reminder_sent" => match detail {
            Some(d) => format!("🔔 Reminded ({d})"),
            None => "🔔 Reminded".to_string(),
        },
        other => escape_html(other),
    };

    format!("• <code>{ts}</code> {body}")
}

async fn handle_remind_now_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if caller_id != plan_record.plan.host_user_id || cross_group {
        answer_callback(
            ctx,
            &cq.id,
            "Only the host can send reminders.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived {
        answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    let latest_cycle = ctx.repo.get_latest_cycle(plan_id).await?;
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let pending_claims = ctx.repo.list_pending_claims(plan_id).await?;
    let pending_users: BTreeSet<&str> = pending_claims
        .iter()
        .map(|c| c.member_user_id.as_str())
        .collect();
    let today_sgt = ctx.today_sgt();

    let mut eligible: Vec<(String, u64)> = Vec::new();
    for member in &members {
        if member.status != MemberStatus::Active || member.user_id == plan_record.plan.host_user_id
        {
            continue;
        }
        if pending_users.contains(member.user_id.as_str()) {
            continue;
        }
        if !member.snoozed_until_sgt.is_none_or(|d| d <= today_sgt) {
            continue;
        }
        let bal = balances.get(&member.user_id).copied().unwrap_or(0);
        if bal > 0
            && let Ok(owed) = u64::try_from(bal)
        {
            eligible.push((member.user_id.clone(), owed));
        }
    }

    if eligible.is_empty() {
        answer_callback(
            ctx,
            &cq.id,
            "Everyone is settled, pending, or snoozed.",
            false,
            answered,
        )
        .await?;
        return Ok(());
    }

    let uid_refs: Vec<&str> = eligible.iter().map(|(uid, _)| uid.as_str()).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
    let display_names: Vec<String> = eligible
        .iter()
        .map(|(uid, _)| {
            nicknames
                .get(uid)
                .cloned()
                .or_else(|| users_by_id.get(uid).map(|u| u.display_name.clone()))
                .unwrap_or_else(|| format!("User {uid}"))
        })
        .collect();

    let reminder_members: Vec<ReminderMember<'_>> = eligible
        .iter()
        .zip(display_names.iter())
        .map(|((uid, owed), name)| ReminderMember {
            user_id: uid,
            display_name: name,
            username: users_by_id.get(uid).and_then(|u| u.username.as_deref()),
            amount_owed_cents: *owed,
        })
        .collect();

    let fallback_cycle = format_short_month_year(today_sgt);
    let cycle_key = latest_cycle
        .as_ref()
        .map(|c| c.cycle_key.as_str())
        .unwrap_or(&fallback_cycle);
    let kb = reminder_keyboard(plan_id);
    let is_group_plan = plan_record.plan.chat_id.starts_with('-');

    if is_group_plan {
        let mut in_group_members = Vec::new();
        let mut in_group_ids: BTreeSet<&str> = BTreeSet::new();
        for &rm in &reminder_members {
            if is_user_in_group_chat(ctx, &plan_record.plan.chat_id, rm.user_id).await {
                in_group_ids.insert(rm.user_id);
                in_group_members.push(rm);
            }
        }

        if !in_group_members.is_empty() {
            let group_text = format_reminder_text(
                &plan_record.plan.name,
                cycle_key,
                ReminderTone::Gentle,
                &in_group_members,
                &plan_record.paynow_proxy_mask,
            );
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(plan_record.plan.chat_id.clone()),
                    text: group_text,
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(kb.clone())),
                    ephemeral: None,
                    link_preview_options: Some(LinkPreviewOptions::disabled()),
                })
                .await?;
        }

        let mut in_group_dm_sent = 0usize;
        let mut dm_only_dm_sent = 0usize;
        let mut unreachable_names: Vec<&str> = Vec::new();

        for rm in &reminder_members {
            let is_in_group = in_group_ids.contains(rm.user_id);
            let mut delivered_dm = false;
            if users_by_id.get(rm.user_id).is_some_and(|u| u.dm_enabled) {
                let dm_text = format_reminder_text(
                    &plan_record.plan.name,
                    cycle_key,
                    ReminderTone::Gentle,
                    std::slice::from_ref(rm),
                    &plan_record.paynow_proxy_mask,
                );
                match ctx
                    .api
                    .send_message(SendMessageRequest {
                        chat_id: Some(rm.user_id.to_owned()),
                        text: dm_text,
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: Some(ReplyMarkup::InlineKeyboard(kb.clone())),
                        ephemeral: None,
                        link_preview_options: Some(LinkPreviewOptions::disabled()),
                    })
                    .await
                {
                    Ok(_) => delivered_dm = true,
                    Err(err) if err.is_forbidden() => {
                        let _ = ctx
                            .repo
                            .set_user_dm_enabled(rm.user_id, false, ctx.now_iso)
                            .await;
                    }
                    Err(_) => {}
                }
            }

            if delivered_dm {
                if is_in_group {
                    in_group_dm_sent += 1;
                } else {
                    dm_only_dm_sent += 1;
                }
            } else if !is_in_group {
                unreachable_names.push(rm.display_name);
            }
        }

        let group_count = in_group_members.len();
        let dm_sent = in_group_dm_sent + dm_only_dm_sent;
        let group_only_count = group_count.saturating_sub(in_group_dm_sent);
        let unreach = unreachable_names.len();
        let total = reminder_members.len();

        if group_count == 0 && dm_sent == 0 {
            let names = format_short_name_list(&unreachable_names);
            let alert = truncate_label(
                &format!(
                    "⚠️ Can't reach {names} — not in the group and hasn't started @CenvyBot yet. Share the invite link first."
                ),
                MAX_CALLBACK_ALERT_CHARS,
            );
            answer_callback(ctx, &cq.id, &alert, true, answered).await?;
        } else if group_count == 0 && unreach == 0 {
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(format!("DM only: {dm_sent}")),
            )
            .await;
            answer_callback(
                ctx,
                &cq.id,
                &format!("🔔 Sent DM reminder to {dm_sent} member(s)."),
                false,
                answered,
            )
            .await?;
        } else if unreach > 0 {
            let mut detail_parts = Vec::new();
            if group_count > 0 {
                detail_parts.push(format!("group: {group_count}"));
            }
            if dm_sent > 0 {
                detail_parts.push(format!("DM: {dm_sent}"));
            }
            detail_parts.push(format!("unreachable: {unreach}"));
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(detail_parts.join(", ")),
            )
            .await;

            let names = format_short_name_list(&unreachable_names);
            let reached = total.saturating_sub(unreach);
            let alert = if group_count > 0 {
                format!(
                    "🔔 Reminded {reached} ({group_count} in group, {dm_sent} via DM). ⚠️ Can't reach {names} — not in group or Bot DM."
                )
            } else {
                format!(
                    "🔔 Sent DM to {dm_sent} member(s). ⚠️ Can't reach {names} — not in group or Bot DM."
                )
            };
            answer_callback(
                ctx,
                &cq.id,
                &truncate_label(&alert, MAX_CALLBACK_ALERT_CHARS),
                true,
                answered,
            )
            .await?;
        } else if group_only_count == 0 {
            let detail = if dm_only_dm_sent == 0 {
                format!("DM + group: {total}")
            } else {
                format!("DM + group: {group_count}, DM only: {dm_only_dm_sent}")
            };
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(detail),
            )
            .await;
            answer_callback(
                ctx,
                &cq.id,
                &format!("🔔 Reminded {total} member(s) (group + DM)."),
                false,
                answered,
            )
            .await?;
        } else if dm_sent == 0 {
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(format!("group only: {group_count}")),
            )
            .await;
            let alert = truncate_label(
                &format!(
                    "🔔 Posted in group for {group_count} member(s). ⚠️ Not in Bot DM yet — share invite link if outside group."
                ),
                MAX_CALLBACK_ALERT_CHARS,
            );
            answer_callback(ctx, &cq.id, &alert, true, answered).await?;
        } else {
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(format!("{dm_sent} DM, {group_only_count} group only")),
            )
            .await;
            let alert = truncate_label(
                &format!(
                    "🔔 Reminded {total}: {dm_sent} via DM + group, {group_only_count} in group only (⚠️ not in DM)."
                ),
                MAX_CALLBACK_ALERT_CHARS,
            );
            answer_callback(ctx, &cq.id, &alert, true, answered).await?;
        }
    } else {
        let mut dm_sent = 0usize;
        let mut unregistered_names: Vec<&str> = Vec::new();
        for rm in &reminder_members {
            let mut delivered = false;
            if users_by_id.get(rm.user_id).is_some_and(|u| u.dm_enabled) {
                let dm_text = format_reminder_text(
                    &plan_record.plan.name,
                    cycle_key,
                    ReminderTone::Gentle,
                    std::slice::from_ref(rm),
                    &plan_record.paynow_proxy_mask,
                );
                match ctx
                    .api
                    .send_message(SendMessageRequest {
                        chat_id: Some(rm.user_id.to_owned()),
                        text: dm_text,
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: Some(ReplyMarkup::InlineKeyboard(kb.clone())),
                        ephemeral: None,
                        link_preview_options: Some(LinkPreviewOptions::disabled()),
                    })
                    .await
                {
                    Ok(_) => delivered = true,
                    Err(err) if err.is_forbidden() => {
                        let _ = ctx
                            .repo
                            .set_user_dm_enabled(rm.user_id, false, ctx.now_iso)
                            .await;
                    }
                    Err(_) => {}
                }
            }
            if delivered {
                dm_sent += 1;
            } else {
                unregistered_names.push(rm.display_name);
            }
        }

        if dm_sent == 0 {
            let names = format_short_name_list(&unregistered_names);
            let alert = truncate_label(
                &format!(
                    "⚠️ Couldn't DM {names} — not registered with @CenvyBot yet. Share the invite link first."
                ),
                MAX_CALLBACK_ALERT_CHARS,
            );
            answer_callback(ctx, &cq.id, &alert, true, answered).await?;
        } else if !unregistered_names.is_empty() {
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(format!(
                    "DM: {dm_sent}, not registered: {}",
                    unregistered_names.len()
                )),
            )
            .await;
            let names = format_short_name_list(&unregistered_names);
            let alert = truncate_label(
                &format!(
                    "🔔 Sent DM to {dm_sent} member(s). ⚠️ {names} not registered with @CenvyBot yet."
                ),
                MAX_CALLBACK_ALERT_CHARS,
            );
            answer_callback(ctx, &cq.id, &alert, true, answered).await?;
        } else {
            log_plan_activity(
                ctx,
                plan_id,
                "reminder_sent",
                Some(&caller_id),
                None,
                None,
                Some(format!("DM: {dm_sent}")),
            )
            .await;
            answer_callback(
                ctx,
                &cq.id,
                &format!("🔔 Sent DM reminder to {dm_sent} member(s)."),
                false,
                answered,
            )
            .await?;
        }
    }

    Ok(())
}

async fn is_user_in_group_chat<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    user_id: &str,
) -> bool {
    let Ok(uid) = user_id.parse::<i64>() else {
        return false;
    };
    match ctx
        .api
        .raw_call(
            "getChatMember",
            &serde_json::json!({
                "chat_id": chat_id,
                "user_id": uid,
            }),
        )
        .await
    {
        Ok(val) => match val.get("status").and_then(serde_json::Value::as_str) {
            Some("left" | "kicked") => false,
            Some("creator" | "administrator" | "member" | "restricted") | None => true,
            Some(_) => true,
        },
        Err(err) if err.status_code == 400 => false,
        Err(_) => true,
    }
}

fn format_short_name_list(names: &[&str]) -> String {
    match names {
        [] => "member".to_string(),
        [a] => truncate_label(a, 24),
        [a, b] => format!("{}, {}", truncate_label(a, 20), truncate_label(b, 20)),
        [a, b, rest @ ..] => format!(
            "{}, {} +{} more",
            truncate_label(a, 18),
            truncate_label(b, 18),
            rest.len()
        ),
    }
}

pub(crate) fn host_confirm_keyboard(claim_id: &str, plan_id: &str) -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    if let Some(btn) = callback_button(
        "✓ Confirm",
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
        "✓✓ Confirm All",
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

/// Builds a `<= 25`-byte ASCII PayNow reference string using only `[A-Za-z0-9-]`.
///
/// Format: `{PlanShort}-{MonYY}-{PayerShort}` when `payer_name` contains ASCII alphanumerics,
/// or `{PlanShort}-{MonYY}` for host previews or non-ASCII payer names.
pub fn build_paynow_reference(
    plan_name: &str,
    today_sgt: CivilDate,
    payer_name: Option<&str>,
) -> String {
    let month_idx = usize::from(today_sgt.month().saturating_sub(1)).min(11);
    let mon = MONTH_ABBREVS[month_idx];
    let yy = today_sgt.year().rem_euclid(100);
    let mon_yy = format!("{mon}{yy:02}");

    let payer_short: String = payer_name
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(MAX_PAYNOW_PAYER_LEN)
        .collect();

    let suffix_len = if payer_short.is_empty() {
        1 + mon_yy.len()
    } else {
        1 + mon_yy.len() + 1 + payer_short.len()
    };
    let max_plan_len = MAX_PAYNOW_REF_LEN.saturating_sub(suffix_len);

    let mut plan_short: String = plan_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(max_plan_len)
        .collect();
    if plan_short.is_empty() {
        plan_short.push_str("CENVY");
    }

    if payer_short.is_empty() {
        format!("{plan_short}-{mon_yy}")
    } else {
        format!("{plan_short}-{mon_yy}-{payer_short}")
    }
}

pub(crate) async fn notify_member_dm_best_effort<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    member_user_id: &str,
    text: String,
) {
    if let Err(err) = ctx
        .api
        .send_message(SendMessageRequest {
            chat_id: Some(member_user_id.to_owned()),
            text,
            parse_mode: Some("HTML"),
            reply_to_message_id: None,
            reply_markup: None,
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await
        && err.is_forbidden()
    {
        let _ = ctx
            .repo
            .set_user_dm_enabled(member_user_id, false, ctx.now_iso)
            .await;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ledger_core::{Cadence, Plan, RoundingMode};

    #[test]
    fn paynow_reference_stays_within_25_ascii_bytes() {
        let date = CivilDate::new(2026, 4, 15).expect("valid date");

        let standard = build_paynow_reference("Spotify Family", date, Some("Alice"));
        assert_eq!(standard, "SpotifyFamily-Apr26-Alice");
        assert!(standard.len() <= MAX_PAYNOW_REF_LEN);
        assert!(standard.is_ascii());

        let host_only = build_paynow_reference("Spotify Family", date, None);
        assert_eq!(host_only, "SpotifyFamily-Apr26");
        assert!(host_only.len() <= MAX_PAYNOW_REF_LEN);

        let long_name = build_paynow_reference(
            "Super Ultra Mega Family Streaming Bundle 2026",
            date,
            Some("Bartholomew"),
        );
        assert_eq!(long_name, "SuperUltra-Apr26-Bartholo");
        assert_eq!(long_name.len(), MAX_PAYNOW_REF_LEN);

        let non_ascii = build_paynow_reference("🎵家庭计划🎶", date, Some("小明"));
        assert_eq!(non_ascii, "CENVY-Apr26");
        assert!(non_ascii.len() <= MAX_PAYNOW_REF_LEN);
    }

    #[test]
    fn build_member_qr_artifact_payload_locks_prebill_share_and_embeds_ref() {
        let date = CivilDate::new(2026, 4, 1).expect("valid date");
        let proxy = PayNowProxy::parse("+6591234567").expect("valid proxy");
        let mut plan_record = PlanRecord {
            plan: Plan {
                id: "pln-1".to_string(),
                chat_id: "-1001".to_string(),
                name: "Spotify Family".to_string(),
                host_user_id: "10".to_string(),
                total_cents: 1500,
                cadence: Cadence::Monthly,
                anchor_day: 1,
                rounding_mode: RoundingMode::HostSafeCeil,
                host_participates: true,
                split_seats: Some(3),
                reminder_days: vec![3, 7, 10],
                next_bill_date: date,
                cycle_count: 0,
                status: PlanStatus::Active,
            },
            chat_title: Some("Flatmates".to_string()),
            paynow_proxy_type: paynow_qr::ProxyKind::Mobile,
            paynow_proxy_mask: "+65 **** 4567".to_string(),
        };

        let locked = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            0,
            "20",
            Some("Alice"),
            date,
            None,
            None,
        )
        .expect("locked pre-bill artifact");
        assert!(locked.payload.contains("03010"), "must set editable=0");
        assert!(locked.payload.contains("54045.00"), "must lock 5.00");
        assert!(
            locked.payload.contains("62290125SpotifyFamily-Apr26-Alice"),
            "payload missing ref TLV: {}",
            locked.payload
        );

        let mult_2x = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            0,
            "20",
            Some("Alice"),
            date,
            None,
            Some(2),
        )
        .expect("locked 2x artifact");
        assert!(mult_2x.payload.contains("03010"));
        assert!(mult_2x.payload.contains("540510.00"));

        // Host preview omits payer name from reference
        let host = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            0,
            "10",
            Some("HostName"),
            date,
            None,
            None,
        )
        .expect("host locked preview");
        assert!(host.payload.contains("03010"));
        assert!(host.payload.contains("62230119SpotifyFamily-Apr26"));

        // Fallback to editable=1 when split_seats is None and 0 billable members
        plan_record.plan.split_seats = None;
        let editable = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            0,
            "20",
            Some("Alice"),
            date,
            None,
            None,
        )
        .expect("editable fallback");
        assert!(editable.payload.contains("03011"), "must set editable=1");
        assert!(editable.payload.contains("SpotifyFamily-Apr26-Alice"));
    }
}
