use ledger_core::ClaimStatus;
use serde::{Deserialize, Serialize};
use storage::SqlExecutor;

use crate::claims::host_confirm_keyboard;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{escape_html, format_sgd_u64, format_user_mention};
use crate::members::member_name;
use crate::outgoing::note_if_blocked;
use crate::prompts::{PromptMatch, match_prompt};
use crate::replies::{
    answer_callback, message_id_opt, send_force_reply_prompt, send_private_reply,
};
use crate::router::upsert_sender;
use crate::setup_flow::{SETUP_SESSION_TTL_SECS, setup_session_key};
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
    let Some(from) = &msg.from else {
        return Ok(false);
    };
    let chat_id = msg.chat.id;
    let is_private = msg.chat.chat_type == "private";
    let sess_key = setup_session_key(chat_id, from.id);

    let record = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?;
    let Some(record) = record.filter(|record| record.flow == FLOW_PROOF_UPLOAD) else {
        return Ok(false);
    };
    let problem = match match_prompt(msg, &record.state_json) {
        PromptMatch::Unrelated => return Ok(false),
        PromptMatch::OlderPrompt => {
            Some("That was for an older question. Tap 📸 Screenshot again.")
        }
        // Telegram cannot show a file as a photo, and the host should see it at once.
        PromptMatch::Answer if msg.photo.is_empty() => {
            Some("Please send it as a photo, not as a file.")
        }
        PromptMatch::Answer => None,
    };
    let Some(photo) = msg.photo.last().filter(|_| problem.is_none()) else {
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            problem.unwrap_or_default(),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };
    let Ok(session) = serde_json::from_str::<ProofUploadSession>(&record.state_json) else {
        let _ = ctx.repo.delete_setup_session(&sess_key).await;
        return Ok(false);
    };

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

    // Claim the upload session atomically first so a concurrent 2-photo album only forwards once.
    if !ctx.repo.delete_setup_session(&sess_key).await? {
        return Ok(true);
    }
    let attached = ctx
        .repo
        .attach_claim_proof(&session.claim_id, &caller_id, &photo.file_id)
        .await?;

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

    let member_mention = format_user_mention(
        &caller_id,
        &member_name(ctx, &plan_record.plan.id, &caller_id).await,
    );
    let caption = format!(
        "📸 Proof from {member_mention} for <b>{}</b> (<b>{}</b>)\n⚠️ Verify in your bank app — screenshots can be edited.",
        escape_html(&plan_record.plan.name),
        format_sgd_u64(claim.amount_cents),
    );
    let reply_markup = Some(ReplyMarkup::InlineKeyboard(host_confirm_keyboard(
        &claim.id,
        &plan_record.plan.id,
        false,
    )));

    let is_dm_plan = !plan_record.plan.chat_id.starts_with('-');
    let host = &plan_record.plan.host_user_id;
    let send_to = |chat_id: &str| SendPhotoFileIdRequest {
        chat_id: chat_id.to_owned(),
        photo_file_id: photo.file_id.clone(),
        caption: Some(caption.clone()),
        parse_mode: Some("HTML"),
        reply_markup: reply_markup.clone(),
        message_thread_id: None,
    };
    let mut delivered = false;
    let host_user = ctx.repo.get_user(host).await.ok().flatten();
    let host_erased = host_user
        .as_ref()
        .is_some_and(|u| crate::formatting::is_erased(&u.display_name));
    let host_gets_dms = host_user.as_ref().is_some_and(|u| u.dm_enabled);
    if !host_erased && (is_dm_plan || host_gets_dms) {
        let sent = ctx.api.send_photo_file_id(send_to(host)).await;
        note_if_blocked(ctx, host, sent.as_ref().err()).await;
        delivered = sent.is_ok();
    }
    // Only a screenshot the group has already seen may go to the group.
    if !delivered && chat_id.to_string() == plan_record.plan.chat_id {
        let mut request = send_to(&plan_record.plan.chat_id);
        request.message_thread_id = msg.topic_id();
        delivered = ctx.api.send_photo_file_id(request).await.is_ok();
    }

    let member_reply = if delivered {
        "📸 Screenshot sent to the host. They will verify in their bank app."
    } else {
        "📸 Screenshot saved, but I couldn't reach the host privately. Please show it to them yourself."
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
