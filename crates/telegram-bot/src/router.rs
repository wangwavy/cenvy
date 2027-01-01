use storage::SqlExecutor;

use crate::callbacks_handler::handle_callback_query;
use crate::commands::{handle_command, is_recognized_command};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::members::handle_users_shared;
use crate::proof_flow::handle_proof_photo_upload;
use crate::setup_flow::handle_setup_text_reply;
use crate::telegram_api::{AnswerCallbackQueryRequest, TelegramApi, TelegramUpdate, TelegramUser};

/// Top-level Telegram update router for webhook and polling runtimes.
///
/// Upserts callback query senders (preserving any existing DM opt-in) before dispatching callback
/// handlers. Message senders are NOT upserted unconditionally (PDPA data minimization): only
/// recognized non-`/forget` commands and verified active setup-flow replies persist user metadata.
pub async fn handle_telegram_update<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    update: &TelegramUpdate,
    ctx: &BotContext<'_, E, A, I>,
) -> Result<(), BotError> {
    if let Some(cq) = &update.callback_query {
        if let Err(err) = upsert_sender(ctx, &cq.from).await {
            let _ = ctx
                .api
                .answer_callback_query(AnswerCallbackQueryRequest {
                    callback_query_id: cq.id.clone(),
                    text: Some("Something went wrong. Please try again.".to_string()),
                    show_alert: Some(true),
                })
                .await;
            return Err(err);
        }
        if let Some(msg) = &cq.message
            && msg.chat.chat_type != "private"
            && let Some(title) = msg.chat.title.as_deref()
        {
            let _ = ctx
                .repo
                .backfill_chat_title(&msg.chat.id.to_string(), title, ctx.now_iso)
                .await;
        }
        handle_callback_query(cq, ctx).await?;
        return Ok(());
    }

    if let Some(msg) = &update.message {
        if let Some(shared) = &msg.users_shared {
            handle_users_shared(ctx, msg, shared).await?;
            return Ok(());
        }

        if !msg.photo.is_empty() && handle_proof_photo_upload(ctx, msg).await? {
            return Ok(());
        }

        let is_command = msg
            .text
            .as_deref()
            .map(str::trim)
            .is_some_and(|text| text.starts_with('/'));

        if is_command {
            if msg.chat.chat_type != "private"
                && let Some(title) = msg.chat.title.as_deref()
                && msg
                    .text
                    .as_deref()
                    .is_some_and(|t| is_recognized_command(t, ctx.bot_username))
            {
                let _ = ctx
                    .repo
                    .backfill_chat_title(&msg.chat.id.to_string(), title, ctx.now_iso)
                    .await;
            }
            handle_command(ctx, msg).await?;
        } else {
            handle_setup_text_reply(ctx, msg).await?;
        }
    }

    Ok(())
}

pub(crate) async fn upsert_sender<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user: &TelegramUser,
) -> Result<(), BotError> {
    let user_id = user.id.to_string();
    ctx.repo
        .upsert_user(
            &user_id,
            &user.display_name(),
            user.username.as_deref(),
            None,
            None,
            ctx.now_iso,
        )
        .await?;
    Ok(())
}
