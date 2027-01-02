//! Dispatches taps on inline buttons, and handles the small ones itself.

use ledger_core::{ClaimAction, PlanStatus};
use storage::SqlExecutor;

use crate::access::is_other_group;
use crate::callbacks::{CallbackAction, decode_callback};
use crate::claims::{
    PaidFor, handle_bulk_confirm_step1, handle_bulk_confirm_step2, handle_cancel_claim,
    handle_confirm_claim_custom, handle_confirm_claim_step1, handle_paid, handle_pending_claims,
    handle_review_claim,
};
use crate::commands::{SNOOZE_DAYS, send_editplan_view, send_help_view};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::edit_flow::handle_edit_callback;
use crate::formatting::{escape_html, format_short_date, truncate_label};
use crate::history::handle_history_callback;
use crate::members::{
    Enrolled, enroll_member, handle_leave_plan_callback, handle_member_action_callback,
    not_allowed_back,
};
use crate::move_plan::handle_move_here_callback;
use crate::new_plan::{handle_setup_callback, refresh_plan_card, start_new_plan_for_user};
use crate::outgoing::{has_dms, tell_host};
use crate::personal_data::erase_user;
use crate::proof_flow::handle_attach_proof_callback;
use crate::qr::handle_qr;
use crate::remind::handle_remind_now_callback;
use crate::replies::{answer_callback, dm_edit_message_id, edit_or_send_private};
use crate::status::{send_member_more_view, send_status_view};
use crate::telegram_api::{TelegramApi, TelegramCallbackQuery};

pub(crate) const MAX_CALLBACK_ALERT_CHARS: usize = 200;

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
        CallbackAction::Paid { plan_id } => {
            handle_paid(cq, ctx, &plan_id, PaidFor::Balance, &mut answered).await
        }
        CallbackAction::PaidUpTo {
            plan_id,
            cents,
            owed,
        } => {
            let asked = PaidFor::Asked { cents, owed };
            handle_paid(cq, ctx, &plan_id, asked, &mut answered).await
        }
        CallbackAction::PaidEarly { plan_id, cents } => {
            handle_paid(cq, ctx, &plan_id, PaidFor::Early(cents), &mut answered).await
        }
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
        CallbackAction::BulkConfirmStep2 { plan_id, claims } => {
            handle_bulk_confirm_step2(cq, ctx, &plan_id, &claims, &mut answered).await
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
            handle_leave_plan_callback(cq, ctx, &plan_id, false, &mut answered).await
        }
        CallbackAction::LeavePlanConfirm { plan_id } => {
            handle_leave_plan_callback(cq, ctx, &plan_id, true, &mut answered).await
        }
        CallbackAction::MoveHere { plan_id } => {
            handle_move_here_callback(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::Snooze { plan_id } => handle_snooze(cq, ctx, &plan_id, &mut answered).await,
        CallbackAction::Setup { key, value } => {
            handle_setup_callback(ctx, cq, &key, &value, &mut answered).await
        }
        CallbackAction::Edit { plan_id, field } => {
            handle_edit_callback(ctx, cq, &plan_id, &field, &mut answered).await
        }
        CallbackAction::Nav { target } => handle_nav(cq, ctx, &target, &mut answered).await,
        CallbackAction::OpenPlan { plan_id } => {
            handle_open_plan(cq, ctx, &plan_id, &mut answered).await
        }
        CallbackAction::RetiredBillNow => {
            let text = "Bill Now is gone, so nobody was charged. Bills go out by themselves on the bill day.";
            answer_callback(ctx, &cq.id, text, true, &mut answered).await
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

    let name = &plan_record.plan.name;
    let enrolled = enroll_member(ctx, plan_id, &user_id, &user_id).await?;
    let is_new = enrolled == Enrolled::Joined;
    let mut toast = match enrolled {
        Enrolled::Joined => format!("Joined {name}!"),
        Enrolled::Already => format!("You're already in {name}."),
        Enrolled::NotAllowed => {
            let text = truncate_label(&not_allowed_back(name), MAX_CALLBACK_ALERT_CHARS);
            return answer_callback(ctx, &cq.id, &text, true, answered).await;
        }
    };
    if !has_dms(ctx, &user_id).await {
        toast.push_str(" Tap Get DMs to get your bills privately too.");
    }
    answer_callback(ctx, &cq.id, &toast, false, answered).await?;
    if is_new {
        let who = escape_html(&cq.from.display_name());
        let text = format!("🙋 <b>{who}</b> joined <b>{}</b>.", escape_html(name));
        tell_host(ctx, &plan_record, text).await;
        if let Some(msg) = &cq.message {
            refresh_plan_card(ctx, &plan_record, msg).await;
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
    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };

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
    if user_id == plan_record.plan.host_user_id {
        return answer_callback(ctx, &cq.id, "You host this plan.", true, answered).await;
    }
    let updated = ctx
        .repo
        .set_member_snooze(plan_id, &user_id, snoozed_until, ctx.now_iso)
        .await?;

    if !updated {
        answer_callback(ctx, &cq.id, "Join this plan first.", true, answered).await?;
        return Ok(());
    }

    let text = format!("No reminders until {}.", format_short_date(snoozed_until));
    answer_callback(ctx, &cq.id, &text, false, answered).await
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
                None,
            )
            .await?;
            answer_callback(ctx, &cq.id, "", false, answered).await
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
            answer_callback(ctx, &cq.id, "", false, answered).await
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
            answer_callback(ctx, &cq.id, "", false, answered).await
        }
        // The Stop button of a setup from before the last update, which can't be finished any more.
        "cancel" => {
            let text = "That setup is over. Send /newplan to start one.";
            answer_callback(ctx, &cq.id, text, true, answered).await
        }
        target if let Some(plan_id) = target.strip_prefix("more_") => {
            if plan_id.is_empty() {
                answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await
            } else {
                send_member_more_view(cq, ctx, plan_id, edit_mid, answered).await
            }
        }
        target if target == "forget" || target.starts_with("forget_") => {
            if let Some(owner) = target.strip_prefix("forget_") {
                if owner != cq.from.id.to_string() {
                    let msg = "Only the person who ran /forget can tap that button.";
                    return answer_callback(ctx, &cq.id, msg, true, answered).await;
                }
            } else if !is_private {
                let msg = "Run /forget yourself to confirm erasing your data.";
                return answer_callback(ctx, &cq.id, msg, true, answered).await;
            }
            let (text, follow_up) = erase_user(ctx, cq.from.id, is_private).await?;
            // Answer the user first so large host/card fan-outs cannot exhaust the callback window
            // or Workers subrequest budget before confirming erasure.
            answer_callback(ctx, &cq.id, "", false, answered).await?;
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                None,
                edit_mid.unwrap_or(0),
                text,
                None,
            )
            .await?;
            if let Some(follow_up) = follow_up {
                follow_up.run(ctx).await;
            }
            Ok(())
        }
        _ => answer_callback(ctx, &cq.id, "Unknown action.", true, answered).await,
    }
}

/// Shows one plan's own screen. In a group, only that group's plans can be opened.
async fn handle_open_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &cq.message else {
        return answer_callback(ctx, &cq.id, "Message no longer available.", true, answered).await;
    };
    send_status_view(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        msg.chat.title.as_deref(),
        Some(cq.from.id),
        None,
        Some(&cq.id),
        dm_edit_message_id(msg),
        Some(plan_id),
    )
    .await?;
    answer_callback(ctx, &cq.id, "", false, answered).await
}
