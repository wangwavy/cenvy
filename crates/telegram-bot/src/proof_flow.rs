use ledger_core::ClaimStatus;
use serde::{Deserialize, Serialize};
use storage::SqlExecutor;

use crate::callbacks_handler::host_confirm_keyboard;
use crate::commands::send_private_reply;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{escape_html, format_sgd_u64, format_user_mention};
use crate::router::upsert_sender;
use crate::setup_flow::{
    SETUP_SESSION_TTL_SECS, answer_callback, matches_group_prompt, message_id_opt,
    send_force_reply_prompt, setup_session_key,
};
use crate::telegram_api::{
    ReplyMarkup, SendPhotoFileIdRequest, TelegramApi, TelegramCallbackQuery, TelegramMessage,
};

pub(crate) const FLOW_PROOF_UPLOAD: &str = "proof_upload";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProofUploadSession {
    pub claim_id: String,
    pub plan_id: String,
    #[serde(default)]
    pub prompt_message_id: Option<i64>,
}

/// Handles `CallbackAction::AttachProof` (`prf:<claim_id>`), prompting the claim owner for an optional screenshot.
pub async fn handle_attach_proof_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    };

    let (chat_id, is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };

    if !is_private && chat_id.to_string() != plan_record.plan.chat_id {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(());
    }

    answer_callback(ctx, &cq.id, "Reply with your screenshot.", false, answered).await?;

    let base_prompt = format!(
        "📸 Reply with your PayNow screenshot for <b>{}</b> (<b>{}</b>).\n<i>Optional — send /cancel to skip.</i>",
        escape_html(&plan_record.plan.name),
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
    let state_json = serde_json::to_string(&ProofUploadSession {
        claim_id: claim.id,
        plan_id: plan_record.plan.id,
        prompt_message_id: message_id_opt(&sent),
    })?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(&sess_key, FLOW_PROOF_UPLOAD, &state_json, &expires_at)
        .await?;

    Ok(())
}

/// Handles an incoming photo upload for an active `proof_upload` session.
///
/// Always warns the host to verify in their bank app and NEVER auto-credits the ledger.
pub async fn handle_proof_photo_upload<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    let (Some(from), Some(photo)) = (&msg.from, msg.photo.last()) else {
        return Ok(false);
    };

    let chat_id = msg.chat.id;
    let is_private = msg.chat.chat_type == "private";
    let sess_key = setup_session_key(chat_id, from.id);

    let Some(record) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await? else {
        return Ok(false);
    };
    if record.flow != FLOW_PROOF_UPLOAD {
        return Ok(false);
    }

    let session: ProofUploadSession = serde_json::from_str(&record.state_json)?;
    if !matches_group_prompt(msg, session.prompt_message_id) {
        return Ok(false);
    }

    upsert_sender(ctx, from).await?;

    let caller_id = from.id.to_string();
    let Some(claim) = ctx.repo.get_claim(&session.claim_id).await? else {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Claim is no longer pending.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    let Some(plan_record) = ctx.repo.get_plan(&claim.plan_id).await? else {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Claim is no longer pending.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    let attached = ctx
        .repo
        .attach_claim_proof(&session.claim_id, &caller_id, &photo.file_id)
        .await?;
    ctx.repo.delete_setup_session(&sess_key).await?;

    if !attached {
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Claim is no longer pending.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "proof_attached",
        Some(&caller_id),
        Some(&caller_id),
        i64::try_from(claim.amount_cents).ok(),
        None,
    )
    .await;

    let member_mention = format_user_mention(&caller_id, &from.display_name());
    let caption = format!(
        "📸 Proof from {member_mention} for <b>{}</b> (<b>{}</b>)\n⚠️ Verify in your bank app — screenshots can be edited.",
        escape_html(&plan_record.plan.name),
        format_sgd_u64(claim.amount_cents),
    );
    let reply_markup = Some(ReplyMarkup::InlineKeyboard(host_confirm_keyboard(
        &claim.id,
        &plan_record.plan.id,
    )));

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    let host_dm_enabled = matches!(
        ctx.repo.get_user(&plan_record.plan.host_user_id).await,
        Ok(Some(u)) if u.dm_enabled
    );

    let mut delivered = false;
    if is_dm_plan || host_dm_enabled {
        match ctx
            .api
            .send_photo_file_id(SendPhotoFileIdRequest {
                chat_id: plan_record.plan.host_user_id.clone(),
                photo_file_id: photo.file_id.clone(),
                caption: Some(caption.clone()),
                parse_mode: Some("HTML"),
                reply_markup: reply_markup.clone(),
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

    if !delivered && !is_dm_plan {
        let _ = ctx
            .api
            .send_photo_file_id(SendPhotoFileIdRequest {
                chat_id: plan_record.plan.chat_id.clone(),
                photo_file_id: photo.file_id.clone(),
                caption: Some(caption),
                parse_mode: Some("HTML"),
                reply_markup,
            })
            .await;
    }

    let member_reply = if is_dm_plan && !delivered {
        "📸 Screenshot saved, but couldn't DM the host."
    } else {
        "📸 Screenshot sent to the host. They will verify in their bank app."
    };

    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(from.id),
        member_reply,
        Some(msg.message_id),
        None,
        true,
    )
    .await?;

    Ok(true)
}

/// Cleans up an active `proof_upload` session if it belongs to `claim_id`.
pub(crate) async fn clear_proof_session_for_claim<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    user_id: i64,
    claim_id: &str,
) -> Result<(), BotError> {
    let sess_key = setup_session_key(chat_id, user_id);
    if let Some(sess) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?
        && sess.flow == FLOW_PROOF_UPLOAD
        && serde_json::from_str::<ProofUploadSession>(&sess.state_json)
            .is_ok_and(|s| s.claim_id == claim_id)
    {
        ctx.repo.delete_setup_session(&sess_key).await?;
    }
    Ok(())
}
